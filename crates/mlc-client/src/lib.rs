//! # mlc-client
//!
//! ```no_run
//! # async fn demo() -> Result<(), mlc_client::ClientError> {
//! use mlc_protocol::*;
//! let client = mlc_client::Client::connect_default("mlc-cli").await?;
//! let mut events = client.events();               // broadcast receiver
//! client.call(Request::Subscribe { category: None }).await?;
//! if let Response::Categories(cats) = client.call(Request::ListCategories).await? { /* … */ }
//! # Ok(()) }
//! ```
//!
//! A `Client` is cheap to clone. Requests are multiplexed over one
//! connection; responses are matched by id; events fan out through a
//! `tokio::sync::broadcast` channel (slow receivers get `Lagged`).
//!
//! Must be used from inside a Tokio runtime. GPUI code should own a
//! dedicated Tokio runtime thread and bridge with channels (see mlc-ui-state).

pub mod subzero;
// Typed helpers for the agentic-UI requests (additive).
mod agentic;
// Typed helpers for the GUI-port forks and project files (additive).
mod port;
// Typed helpers for skills, plans and media (additive).
mod skills;
// Typed helpers for capabilities per model (additive).
mod capabilities;
// Typed helpers for usage: limits, spend, holds and caps (additive).
mod usage;
pub use usage::USAGE_TOO_OLD;
// The Linux mlcd runs in on Windows.
#[cfg(any(windows, all(test, unix)))]
pub mod linux;

use mlc_protocol::wire::{self, WireError};
use mlc_protocol::*;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("cannot connect to mlcd at {path}: {source} (is the daemon running? try `mlc daemon`)")]
    Connect { path: PathBuf, source: std::io::Error },
    #[error("cannot connect to sub-zero at {path}: {source}")]
    ConnectSubzero { path: PathBuf, source: std::io::Error },
    #[error("wire: {0}")]
    Wire(#[from] WireError),
    #[error(transparent)]
    Rpc(#[from] RpcError),
    #[error("connection closed")]
    Closed,
    #[error("protocol version mismatch: daemon {daemon}, client {client}")]
    Version { daemon: u32, client: u32 },
    #[error("unexpected response: {0:?}")]
    Unexpected(Box<Response>),
}

pub type Result<T> = std::result::Result<T, ClientError>;

/// What one read takes from the connection at most.
const READ_BUFFER: usize = 64 * 1024;

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<std::result::Result<Response, RpcError>>>>>;

#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

struct Inner {
    next_id: AtomicU64,
    pending: Pending,
    out: mpsc::UnboundedSender<ClientFrame>,
    events: broadcast::Sender<Event>,
    /// Set (while holding the `pending` lock) once the reader task has ended:
    /// nothing can answer requests any more.
    closed: watch::Sender<bool>,
    /// The daemon's identity from the `Hello` answer; `None` for a daemon that predates the handshake
    /// (docs/specs/updates.md §3.4).
    daemon_build: Mutex<Option<BuildInfo>>,
    /// The Linux mlcd runs in: paths of attachments are in there, not here.
    #[cfg(windows)]
    linux: std::sync::OnceLock<linux::Linux>,
}

impl Client {
    /// Connect to the default socket ([`mlc_protocol::paths::socket_path`]).
    pub async fn connect_default(client_name: &str) -> Result<Client> {
        Self::connect(&mlc_protocol::paths::socket_path(), client_name).await
    }

    /// Connect and perform the `Hello` handshake.
    pub async fn connect(path: &Path, client_name: &str) -> Result<Client> {
        Self::connect_as(path, client_name, None).await
    }

    /// [`Client::connect`], announcing this client's own build (`mlc_protocol::build::current(..)`) so the
    /// daemon knows who it talks to.
    #[cfg(unix)]
    pub async fn connect_as(path: &Path, client_name: &str, build: Option<BuildInfo>) -> Result<Client> {
        let stream = UnixStream::connect(path)
            .await
            .map_err(|source| ClientError::Connect { path: path.to_path_buf(), source })?;
        Self::from_stream_as(stream, client_name, build).await
    }

    /// On Windows mlcd runs in a WSL distribution of its own ([`linux`]), and this reaches its socket there. The path is
    /// not used; `MLC_WSL_DISTRO` and `MLC_WSL_SOCKET` name others than `Malachite` and `/data/mlcd.sock`. Windows
    /// starts the distribution, and that starts mlcd.
    #[cfg(windows)]
    pub async fn connect_as(_path: &Path, client_name: &str, build: Option<BuildInfo>) -> Result<Client> {
        use std::process::Stdio;
        let linux = linux::Linux::default();
        let socket = std::env::var("MLC_WSL_SOCKET").unwrap_or_else(|_| format!("{}/mlcd.sock", linux::HOME));
        let path = PathBuf::from(format!("{}:{socket}", linux.distro));
        let mut child = linux
            .command("socat")
            .args(["STDIO", &format!("UNIX-CONNECT:{socket}")])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|source| ClientError::Connect { path: path.clone(), source })?;
        let rd = child.stdout.take().expect("piped");
        let wr = child.stdin.take().expect("piped");
        tokio::spawn(async move {
            let _ = child.wait().await;
        });
        let client = Self::from_io_as(rd, wr, client_name, build).await?;
        let _ = client.inner.linux.set(linux);
        Ok(client)
    }

    #[cfg(unix)]
    pub async fn from_stream(stream: UnixStream, client_name: &str) -> Result<Client> {
        Self::from_stream_as(stream, client_name, None).await
    }

    /// The daemon's identity from the handshake (`None`: it predates `BuildInfo`).
    pub fn daemon_build(&self) -> Option<BuildInfo> {
        self.inner.daemon_build.lock().clone()
    }

    #[cfg(unix)]
    pub async fn from_stream_as(stream: UnixStream, client_name: &str, build: Option<BuildInfo>) -> Result<Client> {
        let (rd, wr) = stream.into_split();
        Self::from_io_as(rd, wr, client_name, build).await
    }

    pub async fn from_io_as(
        rd: impl tokio::io::AsyncRead + Unpin + Send + 'static,
        mut wr: impl tokio::io::AsyncWrite + Unpin + Send + 'static,
        client_name: &str,
        build: Option<BuildInfo>,
    ) -> Result<Client> {
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<ClientFrame>();
        let (ev_tx, _) = broadcast::channel(4096);
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let (closed_tx, _) = watch::channel(false);

        // writer task
        tokio::spawn(async move {
            while let Some(frame) = out_rx.recv().await {
                if let Err(e) = wire::write_frame(&mut wr, &frame).await {
                    tracing::warn!("mlc-client write failed: {e}");
                    break;
                }
            }
        });

        // reader task. Buffered: a frame is two reads (its length, then it), and on Windows, where mlcd is behind a
        // pipe, each read is a trip through the thread pool. While an agent writes there is a frame per word.
        let mut rd = tokio::io::BufReader::with_capacity(READ_BUFFER, rd);
        let pending_r = pending.clone();
        let ev_tx_r = ev_tx.clone();
        let closed_r = closed_tx.clone();
        tokio::spawn(async move {
            loop {
                match wire::read_frame::<_, ServerFrame>(&mut rd).await {
                    Ok(Some(ServerFrame::Response { id, result })) => {
                        if let Some(tx) = pending_r.lock().remove(&id) {
                            let _ = tx.send(result);
                        }
                    }
                    Ok(Some(ServerFrame::Event { event })) => {
                        let _ = ev_tx_r.send(event);
                    }
                    Ok(None) => break,
                    Err(e) => {
                        tracing::warn!("mlc-client read failed: {e}");
                        break;
                    }
                }
            }
            // Fail every outstanding request, and (under the same lock) refuse
            // new ones so none can be left waiting forever.
            let mut pending = pending_r.lock();
            closed_r.send_replace(true);
            pending.clear();
        });

        let client = Client {
            inner: Arc::new(Inner {
                next_id: AtomicU64::new(1),
                pending,
                out: out_tx,
                events: ev_tx,
                closed: closed_tx,
                daemon_build: Mutex::new(None),
                #[cfg(windows)]
                linux: Default::default(),
            }),
        };
        match client.call(Request::Hello { protocol_version: PROTOCOL_VERSION, client: client_name.to_string(), build }).await? {
            Response::Hello { protocol_version, build, .. } if protocol_version == PROTOCOL_VERSION => {
                *client.inner.daemon_build.lock() = build;
                Ok(client)
            }
            Response::Hello { protocol_version, .. } => Err(ClientError::Version { daemon: protocol_version, client: PROTOCOL_VERSION }),
            other => Err(ClientError::Unexpected(Box::new(other))),
        }
    }

    /// Send a request and await its response. The path of an attachment is one of this computer, also when mlcd runs in
    /// a Linux of its own (Windows), and so is the folder of a new project.
    #[cfg(windows)]
    pub async fn call(&self, request: Request) -> Result<Response> {
        let Some(linux) = self.inner.linux.get() else { return self.send(request).await };
        match request {
            Request::AddAttachment { category, source: AttachmentSource::Path { path } } => {
                let max = match self.send(Request::GetSetting { key: attachment::MAX_BYTES_SETTING.into() }).await {
                    Ok(Response::Setting(Some(v))) => v.as_u64().filter(|n| *n > 0),
                    _ => None,
                };
                linux::may_attach(&path, std::env::home_dir().as_deref(), max.unwrap_or(attachment::DEFAULT_MAX_BYTES))?;
                let placed = linux.put(&path).await.map_err(|e| RpcError::internal(format!("can't attach {}: {e}", path.display())))?;
                self.send(Request::AddAttachment { category, source: AttachmentSource::Path { path: placed.path.clone().into() } }).await
            }
            Request::CreateCategory { name, root } => {
                let root = linux::in_linux(&root).unwrap_or(root);
                self.send(Request::CreateCategory { name, root }).await
            }
            Request::ReadAttachment { .. } => match self.send(request).await? {
                Response::AttachmentFile { path, size } => {
                    let dir = std::env::temp_dir().join("malachite").join("attachments");
                    let path = linux.fetch(&path, size, &dir).await.map_err(|e| RpcError::internal(format!("can't get the file: {e}")))?;
                    Ok(Response::AttachmentFile { path, size })
                }
                other => Ok(other),
            },
            other => self.send(other).await,
        }
    }

    /// Send a request and await its response.
    #[cfg(not(windows))]
    pub async fn call(&self, request: Request) -> Result<Response> { self.send(request).await }

    async fn send(&self, request: Request) -> Result<Response> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.inner.pending.lock();
            if *self.inner.closed.borrow() {
                return Err(ClientError::Closed);
            }
            pending.insert(id, tx);
        }
        if self.inner.out.send(ClientFrame { id, request }).is_err() {
            self.inner.pending.lock().remove(&id);
            return Err(ClientError::Closed);
        }
        match rx.await {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(e)) => Err(ClientError::Rpc(e)),
            Err(_) => Err(ClientError::Closed),
        }
    }

    /// Like [`call`](Self::call) but maps `Response::Ok` → `()` and errors on anything else.
    pub async fn call_ok(&self, request: Request) -> Result<()> {
        match self.call(request).await? {
            Response::Ok => Ok(()),
            other => Err(ClientError::Unexpected(Box::new(other))),
        }
    }

    /// New receiver for server-pushed events (only those of subscribed categories).
    pub fn events(&self) -> broadcast::Receiver<Event> {
        self.inner.events.subscribe()
    }

    /// True while the connection is usable (reader and writer both alive).
    pub fn is_connected(&self) -> bool {
        !self.inner.out.is_closed() && !*self.inner.closed.borrow()
    }

    /// Resolves once the connection is gone (the daemon closed it or a read
    /// failed). After that every [`call`](Self::call) fails with
    /// [`ClientError::Closed`].
    pub async fn closed(&self) {
        let mut rx = self.inner.closed.subscribe();
        let _ = rx.wait_for(|c| *c).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Fake daemon: answers `Hello`, then `answer` more requests, then hangs up.
    async fn fake_daemon(stream: UnixStream, answer: usize) {
        let (mut rd, mut wr) = stream.into_split();
        for _ in 0..=answer {
            let Ok(Some(frame)) = wire::read_frame::<_, ClientFrame>(&mut rd).await else { return };
            let result = match frame.request {
                Request::Hello { .. } => Ok(Response::Hello { protocol_version: PROTOCOL_VERSION, daemon_version: "test".into(), build: None }),
                _ => Ok(Response::Ok),
            };
            wire::write_frame(&mut wr, &ServerFrame::Response { id: frame.id, result }).await.unwrap();
        }
    }

    #[tokio::test]
    async fn requests_fail_fast_once_the_daemon_hangs_up() {
        let (a, b) = UnixStream::pair().unwrap();
        let server = tokio::spawn(fake_daemon(b, 1));
        let client = Client::from_stream(a, "test").await.unwrap();
        assert!(client.is_connected());
        client.call_ok(Request::ListCategories).await.unwrap();
        server.await.unwrap();

        tokio::time::timeout(Duration::from_secs(5), client.closed()).await.expect("closed() resolves");
        assert!(!client.is_connected());
        let r = tokio::time::timeout(Duration::from_secs(5), client.call(Request::ListCategories)).await;
        assert!(matches!(r, Ok(Err(ClientError::Closed))), "{r:?}");
    }

    /// The connection, counting the reads that brought something.
    struct Counted<R>(R, Arc<AtomicU64>);

    impl<R: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for Counted<R> {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            let r = std::pin::Pin::new(&mut self.0).poll_read(cx, buf);
            if r.is_ready() {
                self.1.fetch_add(1, Ordering::Relaxed);
            }
            r
        }
    }

    #[tokio::test]
    async fn a_burst_of_events_takes_few_reads() {
        const EVENTS: usize = 1000;
        let (a, b) = UnixStream::pair().unwrap();
        let server = tokio::spawn(async move {
            let (mut rd, mut wr) = b.into_split();
            let Ok(Some(hello)) = wire::read_frame::<_, ClientFrame>(&mut rd).await else { panic!("no hello") };
            let hi = Response::Hello { protocol_version: PROTOCOL_VERSION, daemon_version: "test".into(), build: None };
            wire::write_frame(&mut wr, &ServerFrame::Response { id: hello.id, result: Ok(hi) }).await.unwrap();
            // Asked for once the receiver is there.
            let Ok(Some(go)) = wire::read_frame::<_, ClientFrame>(&mut rd).await else { panic!("no request") };
            let mut burst = Vec::new();
            for i in 0..EVENTS {
                burst.extend(wire::encode(&ServerFrame::Event { event: Event::SettingChanged { key: format!("k{i}") } }).unwrap());
            }
            burst.extend(wire::encode(&ServerFrame::Response { id: go.id, result: Ok(Response::Ok) }).unwrap());
            tokio::io::AsyncWriteExt::write_all(&mut wr, &burst).await.unwrap();
        });
        let reads = Arc::new(AtomicU64::new(0));
        let (rd, wr) = a.into_split();
        let client = Client::from_io_as(Counted(rd, reads.clone()), wr, "test", None).await.unwrap();
        let mut events = client.events();
        client.call_ok(Request::ListCategories).await.unwrap();
        for i in 0..EVENTS {
            assert!(matches!(events.recv().await.unwrap(), Event::SettingChanged { key } if key == format!("k{i}")));
        }
        server.await.unwrap();
        let n = reads.load(Ordering::Relaxed);
        println!("PERF {EVENTS} events: reads={n}");
        assert!(n < EVENTS as u64 / 10, "{n} reads");
    }

    #[tokio::test]
    async fn rpc_error_display_is_not_repeated_by_source() {
        let e = ClientError::Rpc(RpcError::bad_request("nope"));
        let shown = e.to_string();
        assert!(shown.contains("nope"));
        // `transparent`: the inner error is not reported again as a source.
        assert!(std::error::Error::source(&e).is_none());
    }
}
