//! Client for the sub-zero init system socket ([`mlc_protocol::paths::subzero_socket`]).
//!
//! Same shape as [`crate::Client`]: cheap to clone, requests multiplexed over
//! one connection, events fanned out through a broadcast channel.

use mlc_protocol::subzero::*;
#[cfg(unix)]
use mlc_protocol::wire;
use mlc_protocol::RpcError;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::{ClientError, Result};

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<std::result::Result<SzResponse, RpcError>>>>>;

/// Why Malachite refuses to run without sub-zero.
#[derive(Debug, thiserror::Error)]
pub enum SubzeroMissing {
    #[error(
        "sub-zero (Malachite's init system) is not installed.\n  Install it once with:  mlc subzero install\n  (writes {plist}){BY_HAND}"
    )]
    NotInstalled { plist: PathBuf },
    #[error("sub-zero is installed but not answering on {socket}: {reason}\n  Check `{hint}` and {log}", hint = service_hint(label))]
    NotRunning { socket: PathBuf, reason: String, label: &'static str, log: PathBuf },
}

/// Not every Linux has systemd.
const BY_HAND: &str = if cfg!(target_os = "linux") { "\n  Without systemd: start `subzero run` and leave it running." } else { "" };

/// The command that says how the system sees sub-zero.
fn service_hint(label: &str) -> String {
    #[cfg(target_os = "linux")]
    if let Some(kind) = mlc_protocol::service::installed() {
        return kind.status_command().into();
    }
    if cfg!(target_os = "linux") { "mlc subzero status".into() } else { format!("launchctl print gui/$(id -u)/{label}") }
}

/// True when tests asked for an in-process sub-zero (`MLC_SUBZERO=inproc` with `MLC_HOME` set).
pub fn inproc_mode() -> bool {
    std::env::var(ENV_MODE).is_ok_and(|v| v == "inproc") && std::env::var_os("MLC_HOME").is_some()
}

/// Is the LaunchAgent plist present?
pub fn launch_agent_installed() -> bool {
    mlc_protocol::paths::launch_agent_plist().is_file()
}

/// Connect to sub-zero or explain why Malachite refuses to run. Waits up to
/// `wait` for the socket (launchd or systemd may still be starting it).
pub async fn require(client_name: &str, wait: std::time::Duration) -> std::result::Result<SzClient, SubzeroMissing> {
    require_at(client_name, wait, &mlc_protocol::paths::subzero_socket(), &mlc_protocol::paths::service_file(), inproc_mode()).await
}

/// [`require`] with the places given: `service_file` is there when sub-zero is installed; an `inproc` one needs none.
///
/// On Linux a sub-zero that nothing installed counts too if it answers: without systemd a person starts `subzero run`.
pub async fn require_at(
    client_name: &str,
    wait: std::time::Duration,
    socket: &Path,
    service_file: &Path,
    inproc: bool,
) -> std::result::Result<SzClient, SubzeroMissing> {
    let installed = inproc || service_file.is_file();
    let missing = || SubzeroMissing::NotInstalled { plist: service_file.to_path_buf() };
    if !installed && !cfg!(target_os = "linux") {
        return Err(missing());
    }
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        match SzClient::connect(socket, client_name).await {
            Ok(c) => return Ok(c),
            // Nothing is going to start it: waiting would not help.
            Err(ClientError::ConnectSubzero { .. }) if !installed => return Err(missing()),
            Err(e) if tokio::time::Instant::now() >= deadline => {
                return Err(SubzeroMissing::NotRunning {
                    socket: socket.to_path_buf(),
                    reason: e.to_string(),
                    label: LAUNCHD_LABEL,
                    log: mlc_protocol::paths::subzero_dir().join("subzero.log"),
                });
            }
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
        }
    }
}

#[derive(Clone)]
pub struct SzClient {
    inner: Arc<Inner>,
}

struct Inner {
    next_id: AtomicU64,
    pending: Pending,
    out: mpsc::UnboundedSender<SzClientFrame>,
    events: broadcast::Sender<SzEvent>,
    closed: watch::Sender<bool>,
}

impl SzClient {
    pub async fn connect_default(client_name: &str) -> Result<SzClient> {
        Self::connect(&mlc_protocol::paths::subzero_socket(), client_name).await
    }

    #[cfg(windows)]
    pub async fn connect(path: &Path, _client_name: &str) -> Result<SzClient> {
        Err(ClientError::Connect { path: path.to_path_buf(), source: std::io::Error::new(std::io::ErrorKind::Unsupported, "no sub-zero on Windows") })
    }

    #[cfg(unix)]
    pub async fn connect(path: &Path, client_name: &str) -> Result<SzClient> {
        let stream = UnixStream::connect(path)
            .await
            .map_err(|source| ClientError::ConnectSubzero { path: path.to_path_buf(), source })?;
        Self::from_stream(stream, client_name).await
    }

    #[cfg(unix)]
    pub async fn from_stream(stream: UnixStream, client_name: &str) -> Result<SzClient> {
        let (mut rd, mut wr) = stream.into_split();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<SzClientFrame>();
        let (ev_tx, _) = broadcast::channel(1024);
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let (closed_tx, _) = watch::channel(false);

        tokio::spawn(async move {
            while let Some(frame) = out_rx.recv().await {
                if wire::write_frame(&mut wr, &frame).await.is_err() {
                    break;
                }
            }
        });
        let pending_r = pending.clone();
        let ev_tx_r = ev_tx.clone();
        let closed_r = closed_tx.clone();
        tokio::spawn(async move {
            loop {
                match wire::read_frame::<_, SzServerFrame>(&mut rd).await {
                    Ok(Some(SzServerFrame::Response { id, result })) => {
                        if let Some(tx) = pending_r.lock().remove(&id) {
                            let _ = tx.send(result);
                        }
                    }
                    Ok(Some(SzServerFrame::Event { event })) => {
                        let _ = ev_tx_r.send(event);
                    }
                    Ok(None) | Err(_) => break,
                }
            }
            let mut pending = pending_r.lock();
            closed_r.send_replace(true);
            pending.clear();
        });

        let client = SzClient {
            inner: Arc::new(Inner { next_id: AtomicU64::new(1), pending, out: out_tx, events: ev_tx, closed: closed_tx }),
        };
        match client
            .call(SzRequest::Hello { protocol_version: SUBZERO_PROTOCOL_VERSION, client: client_name.to_string() })
            .await?
        {
            SzResponse::Hello { protocol_version, .. } if protocol_version == SUBZERO_PROTOCOL_VERSION => Ok(client),
            SzResponse::Hello { protocol_version, .. } => {
                Err(ClientError::Version { daemon: protocol_version, client: SUBZERO_PROTOCOL_VERSION })
            }
            other => Err(ClientError::Rpc(RpcError::internal(format!("unexpected hello answer: {other:?}")))),
        }
    }

    pub async fn call(&self, request: SzRequest) -> Result<SzResponse> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.inner.pending.lock();
            if *self.inner.closed.borrow() {
                return Err(ClientError::Closed);
            }
            pending.insert(id, tx);
        }
        if self.inner.out.send(SzClientFrame { id, request }).is_err() {
            self.inner.pending.lock().remove(&id);
            return Err(ClientError::Closed);
        }
        match rx.await {
            Ok(Ok(r)) => Ok(r),
            Ok(Err(e)) => Err(ClientError::Rpc(e)),
            Err(_) => Err(ClientError::Closed),
        }
    }

    /// Events (only after [`SzRequest::Subscribe`]).
    pub fn events(&self) -> broadcast::Receiver<SzEvent> { self.inner.events.subscribe() }

    pub fn is_connected(&self) -> bool { !self.inner.out.is_closed() && !*self.inner.closed.borrow() }

    pub async fn closed(&self) {
        let mut rx = self.inner.closed.subscribe();
        let _ = rx.wait_for(|c| *c).await;
    }
}
