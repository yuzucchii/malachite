//! Per-agent filtering proxy between the sandboxed Claude Code process tree
//! and the daemon.
//!
//! The `claude` process (and therefore its Bash tool and the `mlc mcp` bridge
//! it spawns) runs under Seatbelt with the daemon's control socket denied: a
//! command run by the agent could otherwise connect to it and, for example,
//! resolve its own permission requests. The MCP bridge instead connects to a
//! [`BridgeProxy`] socket that forwards only what the bridge needs —
//! `Hello`, and `ListTools` / `InvokeTool` / `AuthorizeTool` for *this* agent —
//! and answers everything else with `PermissionDenied`.

use mlc_protocol::rpc::{ClientFrame, ErrorCode, Request, RpcError, ServerFrame};
use mlc_protocol::wire;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;

/// Where the folder with the socket is found in the sandbox of Linux, which does not show the `/tmp` it lies in.
#[cfg(target_os = "linux")]
pub const BRIDGE_INSIDE: &str = "/run/malachite/bridge";

/// Is `request` something the MCP bridge of `agent_id` may send to the daemon?
pub fn bridge_request_allowed(request: &Request, agent_id: &str) -> bool {
    let Ok(me) = agent_id.parse::<mlc_protocol::AgentId>() else { return matches!(request, Request::Hello { .. }) };
    let own = |a: &mlc_protocol::AgentId| *a == me;
    match request {
        Request::Hello { .. } => true,
        Request::ListTools { agent } => own(agent),
        Request::InvokeTool { agent, .. } => own(agent),
        Request::AuthorizeTool { agent, .. } => own(agent),
        _ => false,
    }
}

/// A listening proxy socket in a private (0700) directory. Dropping it stops
/// the proxy and removes the socket and the directory.
pub struct BridgeProxy {
    dir: PathBuf,
    socket: PathBuf,
    task: tokio::task::JoinHandle<()>,
}

impl std::fmt::Debug for BridgeProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BridgeProxy").field("socket", &self.socket).finish()
    }
}

static SEQ: AtomicU64 = AtomicU64::new(0);

/// A fresh private directory for proxy sockets (short path: `sun_path` holds 104 bytes).
fn private_dir() -> std::io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let base = if Path::new("/private/tmp").is_dir() { PathBuf::from("/private/tmp") } else { std::env::temp_dir() };
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    for _ in 0..16 {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("mlc-cc-{}-{n}-{nanos:x}", std::process::id()));
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("could not create a private directory for the MCP bridge proxy"))
}

impl BridgeProxy {
    /// Listen on a new private socket, forwarding allowed requests of
    /// `agent_id` to `daemon_socket`.
    pub fn start(daemon_socket: PathBuf, agent_id: String) -> std::io::Result<BridgeProxy> {
        let dir = private_dir()?;
        let socket = dir.join("b.sock");
        let listener = match UnixListener::bind(&socket) {
            Ok(l) => l,
            Err(e) => {
                let _ = std::fs::remove_dir(&dir);
                return Err(e);
            }
        };
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { break };
                let daemon = daemon_socket.clone();
                let agent = agent_id.clone();
                tokio::spawn(async move {
                    if let Err(e) = serve_conn(stream, &daemon, &agent).await {
                        tracing::debug!(target: "mlc_claude_code", "bridge proxy connection ended: {e}");
                    }
                });
            }
        });
        Ok(BridgeProxy { dir, socket, task })
    }

    /// The socket the MCP bridge should connect to.
    pub fn socket_path(&self) -> &Path { &self.socket }

    /// The same socket as a sandboxed `claude` sees it.
    pub fn socket_path_inside(&self) -> PathBuf {
        #[cfg(target_os = "linux")]
        return Path::new(BRIDGE_INSIDE).join("b.sock");
        #[cfg(not(target_os = "linux"))]
        self.socket.clone()
    }

    /// The private directory holding the socket.
    pub fn dir(&self) -> &Path { &self.dir }
}

impl Drop for BridgeProxy {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.socket);
        let _ = std::fs::remove_dir(&self.dir);
    }
}

async fn serve_conn(client: UnixStream, daemon: &Path, agent_id: &str) -> anyhow::Result<()> {
    let upstream = UnixStream::connect(daemon).await?;
    let (mut crd, mut cwr) = client.into_split();
    let (mut urd, mut uwr) = upstream.into_split();
    let (tx, mut rx) = mpsc::unbounded_channel::<ServerFrame>();

    let writer = tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if wire::write_frame(&mut cwr, &frame).await.is_err() {
                break;
            }
        }
    });
    let tx_up = tx.clone();
    let reader = tokio::spawn(async move {
        // Only responses go back: the bridge never subscribes to events.
        while let Ok(Some(frame)) = wire::read_frame::<_, ServerFrame>(&mut urd).await {
            if matches!(frame, ServerFrame::Response { .. }) && tx_up.send(frame).is_err() {
                break;
            }
        }
    });

    let result = async {
        while let Some(frame) = wire::read_frame::<_, ClientFrame>(&mut crd).await? {
            if bridge_request_allowed(&frame.request, agent_id) {
                wire::write_frame(&mut uwr, &frame).await?;
            } else {
                tracing::warn!(target: "mlc_claude_code", agent = agent_id, "bridge proxy refused a request: {:?}", std::mem::discriminant(&frame.request));
                let err = RpcError::new(ErrorCode::PermissionDenied, "not available to the Claude Code MCP bridge");
                let _ = tx.send(ServerFrame::Response { id: frame.id, result: Err(err) });
            }
        }
        anyhow::Ok(())
    }
    .await;
    reader.abort();
    drop(tx);
    let _ = writer.await;
    result
}
