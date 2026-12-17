//! `mlc mcp --agent <id>`: the MCP stdio bridge that `claude` spawns for a
//! Claude Code agent. It must never linger, so it ends on the first of:
//!
//! * stdin EOF (requests already in flight get [`DRAIN_GRACE`] to finish);
//! * its parent process going away (checked every [`PARENT_POLL`]: our parent
//!   pid changes when we are reparented);
//! * the mlcd connection closing;
//! * `--for`, when given.

use crate::lifetime::{Clock, human};
use anyhow::{Context, Result};
use mlc_claude_code::mcp::{DaemonTools, serve};
use mlc_client::Client;
use mlc_protocol::AgentId;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, BufReader, ReadBuf};
use tokio::sync::oneshot;

/// How often we check that our parent is still there.
pub const PARENT_POLL: Duration = Duration::from_secs(1);
/// After stdin EOF, how long in-flight requests may still take.
pub const DRAIN_GRACE: Duration = Duration::from_secs(5);
/// Connecting to mlcd.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Why the bridge stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum End {
    /// stdin closed and every request was answered.
    Eof,
    /// stdin closed; requests still in flight after the grace were dropped.
    EofDrainCut,
    /// Our parent process exited.
    ParentGone,
    /// mlcd closed the connection.
    DaemonClosed,
    /// `--for` elapsed.
    ForElapsed,
}

impl End {
    pub fn exit_code(&self) -> i32 {
        match self {
            End::Eof | End::EofDrainCut | End::ParentGone | End::ForElapsed => 0,
            End::DaemonClosed => 1,
        }
    }
}

pub async fn run(socket: &Path, agent: AgentId, clock: &Clock) -> Result<i32> {
    let parent = current_ppid();
    let client = tokio::time::timeout(CONNECT_TIMEOUT, Client::connect(socket, "mlc-mcp"))
        .await
        .map_err(|_| {
            anyhow::anyhow!(
                "mlcd did not answer on {} within {}",
                socket.display(),
                human(CONNECT_TIMEOUT)
            )
        })?
        .context("mlc mcp")?;
    let (eof_tx, eof_rx) = oneshot::channel();
    let stdin = BufReader::new(EofSignal {
        inner: tokio::io::stdin(),
        tx: Some(eof_tx),
    });
    let handler = Arc::new(DaemonTools {
        client: client.clone(),
        agent,
    });
    let end = tether(
        serve(handler, stdin, tokio::io::stdout()),
        eof_rx,
        parent,
        &client,
        clock.for_(),
    )
    .await?;
    let note = match &end {
        End::Eof => None,
        End::EofDrainCut => Some(format!(
            "stdin closed; dropped requests still running after {}",
            human(DRAIN_GRACE)
        )),
        End::ParentGone => Some(format!("parent process {parent} exited")),
        End::DaemonClosed => Some("the connection to mlcd closed".to_string()),
        End::ForElapsed => clock.for_().map(|f| format!("--for {} is up", human(f))),
    };
    if let Some(n) = note {
        eprintln!("mlc mcp: {n}; stopping");
    }
    Ok(end.exit_code())
}

/// Drive `serve` until it ends or one of the tethers fires.
async fn tether<F>(
    serve: F,
    eof: oneshot::Receiver<()>,
    parent: i32,
    client: &Client,
    for_: Option<Duration>,
) -> Result<End>
where
    F: std::future::Future<Output = anyhow::Result<()>>,
{
    let drain_cut = async {
        // A dropped sender (stdin reader gone) counts as EOF too.
        let _ = eof.await;
        tokio::time::sleep(DRAIN_GRACE).await;
    };
    let for_elapsed = async {
        match for_ {
            Some(f) => tokio::time::sleep(f).await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        r = serve => r.map(|()| End::Eof),
        _ = drain_cut => Ok(End::EofDrainCut),
        _ = parent_gone(parent) => Ok(End::ParentGone),
        _ = client.closed() => Ok(End::DaemonClosed),
        _ = for_elapsed => Ok(End::ForElapsed),
    }
}

fn current_ppid() -> i32 {
    // SAFETY: getppid has no preconditions and cannot fail.
    unsafe { libc::getppid() }
}

/// Resolves once our parent is gone: we were reparented (our ppid changed,
/// usually to launchd's 1) or the parent pid no longer exists.
pub async fn parent_gone(parent: i32) {
    if parent <= 1 {
        // Started by launchd/init directly: nothing to watch.
        return std::future::pending().await;
    }
    loop {
        tokio::time::sleep(PARENT_POLL).await;
        if current_ppid() != parent || !pid_alive(parent) {
            return;
        }
    }
}

fn pid_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks for existence/permission, it sends nothing.
    let r = unsafe { libc::kill(pid, 0) };
    r == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// An `AsyncRead` that reports EOF (or a read error) once on `tx`.
struct EofSignal<R> {
    inner: R,
    tx: Option<oneshot::Sender<()>>,
}

impl<R: AsyncRead + Unpin> AsyncRead for EofSignal<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let wanted = buf.remaining() > 0;
        let r = Pin::new(&mut self.inner).poll_read(cx, buf);
        let ended = match &r {
            Poll::Ready(Ok(())) => wanted && buf.filled().len() == before,
            Poll::Ready(Err(_)) => true,
            Poll::Pending => false,
        };
        if ended && let Some(tx) = self.tx.take() {
            let _ = tx.send(());
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncBufReadExt;

    #[tokio::test]
    async fn eof_is_signalled_once() {
        let (tx, mut rx) = oneshot::channel();
        let mut r = BufReader::new(EofSignal {
            inner: &b"a\nb\n"[..],
            tx: Some(tx),
        });
        let mut line = String::new();
        r.read_line(&mut line).await.unwrap();
        assert_eq!(line, "a\n");
        assert!(rx.try_recv().is_err(), "not at EOF yet");
        line.clear();
        r.read_line(&mut line).await.unwrap();
        line.clear();
        assert_eq!(r.read_line(&mut line).await.unwrap(), 0);
        assert!(rx.try_recv().is_ok());
    }

    #[test]
    fn own_parent_is_alive() {
        let p = current_ppid();
        assert!(p > 0);
        assert!(pid_alive(p));
        assert!(pid_alive(std::process::id() as i32));
    }
}
