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
        "sub-zero (Malachite's init system) is not installed.\n  Install it once with:  mlc subzero install\n  (writes {plist})"
    )]
    NotInstalled { plist: PathBuf },
    #[error("sub-zero is installed but not answering on {socket}: {reason}\n  Check `launchctl print gui/$(id -u)/{label}` and {log}")]
    NotRunning { socket: PathBuf, reason: String, label: &'static str, log: PathBuf },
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
/// `wait` for the socket (launchd may still be starting it).
pub async fn require(client_name: &str, wait: std::time::Duration) -> std::result::Result<SzClient, SubzeroMissing> {
    let socket = mlc_protocol::paths::subzero_socket();
    if !inproc_mode() && !launch_agent_installed() {
        return Err(SubzeroMissing::NotInstalled { plist: mlc_protocol::paths::launch_agent_plist() });
    }
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        match SzClient::connect(&socket, client_name).await {
            Ok(c) => return Ok(c),
            Err(e) if tokio::time::Instant::now() >= deadline => {
                return Err(SubzeroMissing::NotRunning {
                    socket,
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
