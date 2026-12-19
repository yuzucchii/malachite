//! Unix-socket server: `SzClientFrame` in, `SzServerFrame` out (mlc-protocol
//! wire framing). One task per connection; `Hello` first; `Subscribe` turns on
//! event push. Socket mode 0600; a stale socket is replaced, a live one refused.
//!
//! Requests on one connection are handled concurrently (each in its own task),
//! so a slow request (UI restart) does not hold up `Status`. A request keeps running when its connection goes
//! away: `ActivateRelease` is usually sent by mlcd, which the activation itself restarts, and the activation must
//! finish (or roll back) without its caller. Events go through
//! a bounded per-connection queue: when a client does not keep up, events are
//! dropped for it (responses never are).

use crate::supervisor::Shared;
use anyhow::{bail, Context};
use mlc_protocol::subzero::*;
use mlc_protocol::wire;
use mlc_protocol::RpcError;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc};

/// Outgoing frames queued per connection.
const OUT_QUEUE: usize = 512;

/// Bind `path` (mode 0600). A socket nobody answers on is replaced; a live
/// one means another sub-zero is running: refuse. Returns the listener and
/// the socket's inode (so shutdown only removes our own file).
pub(crate) fn bind(path: &Path) -> anyhow::Result<(UnixListener, u64)> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    if std::fs::symlink_metadata(path).is_ok() {
        if std::os::unix::net::UnixStream::connect(path).is_ok() {
            bail!("another sub-zero is already running on {}", path.display());
        }
        tracing::info!(socket = %path.display(), "replacing a stale socket");
        std::fs::remove_file(path).with_context(|| format!("removing stale socket {}", path.display()))?;
    }
    let std_listener =
        std::os::unix::net::UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("chmod 0600 {}", path.display()))?;
    let ino = std::fs::symlink_metadata(path).map(|m| m.ino()).unwrap_or(0);
    std_listener.set_nonblocking(true)?;
    Ok((UnixListener::from_std(std_listener)?, ino))
}

pub(crate) async fn accept_loop(shared: Arc<Shared>, listener: UnixListener) {
    let mut done = shared.done.subscribe();
    loop {
        tokio::select! {
            r = listener.accept() => match r {
                Ok((stream, _)) => { tokio::spawn(connection(shared.clone(), stream)); }
                Err(e) => {
                    tracing::warn!("accept: {e}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            },
            _ = async { let _ = done.wait_for(|d| *d).await; } => break,
        }
    }
}

async fn connection(shared: Arc<Shared>, stream: UnixStream) {
    let (mut rd, mut wr) = stream.into_split();
    let (tx, mut out_rx) = mpsc::channel::<SzServerFrame>(OUT_QUEUE);
    let writer = tokio::spawn(async move {
        while let Some(f) = out_rx.recv().await {
            if let Err(e) = wire::write_frame(&mut wr, &f).await {
                tracing::debug!("sub-zero client write: {e}");
                break;
            }
        }
    });
    let mut done = shared.done.subscribe();
    let mut client: Option<String> = None;
    let mut events: Option<tokio::task::JoinHandle<()>> = None;

    loop {
        let frame = tokio::select! {
            r = wire::read_frame::<_, SzClientFrame>(&mut rd) => r,
            _ = async { let _ = done.wait_for(|d| *d).await; } => break,
        };
        let SzClientFrame { id, request } = match frame {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                tracing::debug!("sub-zero client read: {e}");
                break;
            }
        };
        if client.is_none() {
            match request {
                SzRequest::Hello { protocol_version, client: name } => {
                    if protocol_version != SUBZERO_PROTOCOL_VERSION {
                        tracing::warn!(client = %name, protocol_version, "client speaks another sub-zero protocol version");
                    }
                    tracing::debug!(client = %name, "sub-zero client connected");
                    client = Some(name);
                    let hello = SzResponse::Hello {
                        protocol_version: SUBZERO_PROTOCOL_VERSION,
                        version: env!("CARGO_PKG_VERSION").to_string(),
                        build: Some(mlc_protocol::build::current("subzero")),
                    };
                    if tx.send(SzServerFrame::Response { id, result: Ok(hello) }).await.is_err() {
                        break;
                    }
                }
                _ => {
                    let err = RpcError::bad_request("send Hello first");
                    let _ = tx.send(SzServerFrame::Response { id, result: Err(err) }).await;
                    break;
                }
            }
            continue;
        }
        match request {
            SzRequest::Subscribe => {
                if events.is_none() {
                    events = Some(tokio::spawn(forward_events(shared.events.subscribe(), tx.clone())));
                }
                if tx.send(SzServerFrame::Response { id, result: Ok(SzResponse::Ok) }).await.is_err() {
                    break;
                }
            }
            request => {
                let shared = shared.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    let result = shared.request(request).await;
                    let _ = tx.send(SzServerFrame::Response { id, result }).await;
                });
            }
        }
    }
    if let Some(e) = events {
        e.abort();
    }
    drop(tx);
    // Pending request tasks hold sender clones; the writer ends when they finish.
    let _ = tokio::time::timeout(Duration::from_secs(5), writer).await;
    if let Some(name) = client {
        tracing::debug!(client = %name, "sub-zero client disconnected");
    }
}

async fn forward_events(mut rx: broadcast::Receiver<SzEvent>, tx: mpsc::Sender<SzServerFrame>) {
    loop {
        match rx.recv().await {
            Ok(event) => match tx.try_send(SzServerFrame::Event { event }) {
                Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                Err(mpsc::error::TrySendError::Closed(_)) => break,
            },
            Err(broadcast::error::RecvError::Lagged(n)) => tracing::debug!("sub-zero subscriber lagged by {n} events"),
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}
