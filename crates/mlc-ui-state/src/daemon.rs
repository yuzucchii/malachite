//! [`DaemonSource`]: a [`DataSource`] backed by a real `mlcd` over
//! `mlc-client`.
//!
//! One dedicated std thread owns a Tokio runtime. A supervisor task on it
//! connects, subscribes to all events, forwards them to every
//! [`DataSource::events`] receiver, pings the daemon to detect dead
//! connections and reconnects with backoff. Requests are spawned onto that
//! runtime and answered through a `futures` oneshot so the returned futures can
//! be awaited from any executor (GPUI's included).
//!
//! **sub-zero first.** Malachite refuses to run without its init system: every
//! connection attempt first checks that sub-zero is installed (LaunchAgent,
//! systemd service) and answering. If not, the [`SubzeroMissing`] explanation becomes
//! the `Disconnected` error the UI shows. The UI never spawns `mlcd` itself:
//! when mlcd does not answer (and `autostart` is on) it asks sub-zero to enable
//! or restart the `mlcd` daemon, then keeps the usual reconnect loop.

use crate::source::{BoxFuture, ConnectionState, DataSource, SourceEvent, Subscribers};
use futures::FutureExt;
use futures::channel::{mpsc, oneshot};
use mlc_client::subzero::{SubzeroMissing, SzClient, inproc_mode, require_at};
use mlc_client::{Client, ClientError};
use mlc_protocol::subzero::{SzRequest, SzResponse};
use mlc_protocol::{BuildInfo, Event, Request, Response};
use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, watch};

/// Options for [`DaemonSource::with_options`].
#[derive(Clone, Debug)]
pub struct DaemonOptions {
    /// Socket to connect to. Default: `mlc_protocol::paths::socket_path()`.
    pub socket: PathBuf,
    /// Name sent in `Hello`.
    pub client_name: String,
    /// When mlcd does not answer, ask sub-zero to enable / restart its `mlcd` daemon.
    pub autostart: bool,
    /// sub-zero socket. Default: `mlc_protocol::paths::subzero_socket()`.
    pub subzero_socket: PathBuf,
    /// The LaunchAgent plist (on Linux the systemd unit) whose presence means "sub-zero is installed".
    /// Default: `mlc_protocol::paths::service_file()`. Not required in
    /// `MLC_SUBZERO=inproc` test mode (only honoured with `MLC_HOME` set).
    pub launch_agent_plist: PathBuf,
    /// Use an in-process sub-zero: the plist is not required. Default: [`inproc_mode`] (`MLC_SUBZERO=inproc` with
    /// `MLC_HOME` set). Tests that check the refusal set it to `false`, so they pass whatever the environment says.
    pub inproc_subzero: bool,
    /// How long each attempt waits for sub-zero's socket (launchd may still be starting it).
    pub subzero_wait: Duration,
    /// How long a request waits for a connection before failing.
    pub connect_wait: Duration,
    /// Interval of liveness pings.
    pub ping_interval: Duration,
    /// A ping not answered within this is a dead connection.
    pub ping_timeout: Duration,
    /// Max delay between reconnect attempts.
    pub max_backoff: Duration,
}

impl Default for DaemonOptions {
    fn default() -> Self {
        Self {
            socket: mlc_protocol::paths::socket_path(),
            client_name: "malachite-ui".into(),
            autostart: true,
            subzero_socket: mlc_protocol::paths::subzero_socket(),
            launch_agent_plist: mlc_protocol::paths::service_file(),
            inproc_subzero: inproc_mode(),
            subzero_wait: Duration::from_secs(5),
            connect_wait: Duration::from_secs(15),
            ping_interval: Duration::from_secs(3),
            ping_timeout: Duration::from_secs(5),
            max_backoff: Duration::from_secs(5),
        }
    }
}

struct Shared {
    opts: DaemonOptions,
    subscribers: Subscribers,
    state: Mutex<ConnectionState>,
    conn: watch::Sender<Option<Client>>,
    handle: tokio::runtime::Handle,
}

impl Shared {
    fn set_state(&self, state: ConnectionState) {
        {
            let mut cur = self.state.lock();
            if *cur == state { return; }
            *cur = state.clone();
        }
        self.subscribers.send(SourceEvent::Connection(state));
    }
}

/// Signals the runtime thread to stop when the last `DaemonSource` clone drops.
struct ShutdownGuard {
    tx: watch::Sender<bool>,
}

impl Drop for ShutdownGuard {
    fn drop(&mut self) { self.tx.send_replace(true); }
}

/// Data source talking to `mlcd`. Cheap to clone.
#[derive(Clone)]
pub struct DaemonSource {
    shared: Arc<Shared>,
    _guard: Arc<ShutdownGuard>,
}

impl DaemonSource {
    /// Start with default options (default sockets, autostart through sub-zero on).
    pub fn start() -> std::io::Result<DaemonSource> { Self::with_options(DaemonOptions::default()) }

    /// Start the runtime thread and begin connecting in the background.
    pub fn with_options(opts: DaemonOptions) -> std::io::Result<DaemonSource> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("mlc-ui-tokio")
            .enable_all()
            .build()?;
        let (conn, _) = watch::channel(None);
        let shared = Arc::new(Shared {
            opts,
            subscribers: Subscribers::default(),
            state: Mutex::new(ConnectionState::Connecting),
            conn,
            handle: rt.handle().clone(),
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let sup = shared.clone();
        std::thread::Builder::new().name("mlc-ui-daemon".into()).spawn(move || {
            rt.block_on(supervise(sup, shutdown_rx));
            rt.shutdown_timeout(Duration::from_millis(200));
        })?;
        Ok(DaemonSource { shared, _guard: Arc::new(ShutdownGuard { tx: shutdown_tx }) })
    }

    /// Socket this source connects to.
    pub fn socket(&self) -> &Path { &self.shared.opts.socket }
}

impl DataSource for DaemonSource {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        let (tx, rx) = oneshot::channel();
        let mut conn_rx = self.shared.conn.subscribe();
        let wait = self.shared.opts.connect_wait;
        let shared = self.shared.clone();
        self.shared.handle.spawn(async move {
            let result = async {
                let client = match tokio::time::timeout(wait, conn_rx.wait_for(|c| c.is_some())).await {
                    Ok(Ok(c)) => c.clone().expect("checked by wait_for"),
                    Ok(Err(_)) => return Err("data source shut down".to_string()),
                    Err(_) => {
                        return Err(match shared.state.lock().clone() {
                            ConnectionState::Disconnected { error } => format!("not connected to mlcd: {error}"),
                            _ => "not connected to mlcd (timed out waiting for the daemon)".to_string(),
                        });
                    }
                };
                tokio::select! {
                    r = client.call(request) => r.map_err(|e| e.to_string()),
                    _ = conn_rx.changed() => Err("connection to mlcd lost".to_string()),
                }
            }
            .await;
            drop(shared);
            let _ = tx.send(result);
        });
        async move { rx.await.unwrap_or_else(|_| Err("data source shut down".to_string())) }.boxed()
    }

    fn events(&self) -> mpsc::UnboundedReceiver<SourceEvent> {
        // Hold the state lock so no transition slips between reading and subscribing.
        let state = self.shared.state.lock();
        self.shared.subscribers.subscribe(state.clone())
    }

    fn connection_state(&self) -> ConnectionState { self.shared.state.lock().clone() }

    fn name(&self) -> &'static str { "daemon" }

    fn daemon_build(&self) -> Option<BuildInfo> { self.shared.conn.borrow().as_ref().and_then(|c| c.daemon_build()) }
}

async fn supervise(shared: Arc<Shared>, mut shutdown: watch::Receiver<bool>) {
    let min_backoff = Duration::from_millis(250);
    let mut backoff = min_backoff;
    let mut last_start: Option<Instant> = None;
    loop {
        if *shutdown.borrow() { break; }
        let attempt = tokio::select! {
            r = connect(&shared, &mut last_start) => r,
            _ = shutdown.changed() => break,
        };
        let error = match attempt {
            Ok(client) => {
                let connected = Instant::now();
                let err = run_connection(&shared, client, &mut shutdown).await;
                // Only a connection that lasted resets the backoff: one that is
                // dropped right away (a daemon that rejects us) must not turn
                // into a 250 ms reconnect loop.
                if connected.elapsed() >= Duration::from_secs(10) {
                    backoff = min_backoff;
                }
                shared.conn.send_replace(None);
                err
            }
            Err(e) => e,
        };
        if *shutdown.borrow() { break; }
        tracing::debug!("mlc-ui: daemon connection: {error}");
        shared.set_state(ConnectionState::Disconnected { error });
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = shutdown.changed() => {}
        }
        backoff = (backoff * 2).min(shared.opts.max_backoff.max(min_backoff));
    }
    shared.conn.send_replace(None);
}

/// Name of mlcd's sub-zero daemon (`daemons/mlcd.bash`).
const MLCD_DAEMON: &str = "mlcd";
/// Don't ask sub-zero to (re)start mlcd more often than this.
const START_INTERVAL: Duration = Duration::from_secs(30);

/// The text shown when sub-zero is missing.
fn refusal(e: &SubzeroMissing) -> String { format!("Malachite refuses to run without sub-zero.\n{e}") }

/// Connect to sub-zero or explain why Malachite refuses to run.
async fn require_subzero(opts: &DaemonOptions) -> Result<SzClient, SubzeroMissing> {
    let (socket, service) = (&opts.subzero_socket, &opts.launch_agent_plist);
    require_at(&opts.client_name, opts.subzero_wait, socket, service, opts.inproc_subzero).await
}

/// One sub-zero request with a deadline.
async fn sz_call(sz: &SzClient, request: SzRequest) -> Result<SzResponse, String> {
    match tokio::time::timeout(Duration::from_secs(10), sz.call(request)).await {
        Ok(r) => r.map_err(|e| format!("sub-zero: {e}")),
        Err(_) => Err("sub-zero did not answer".into()),
    }
}

/// Ask sub-zero to get mlcd running: enable its daemon if disabled, restart it
/// if enabled but not running (a running one is just starting up).
async fn start_mlcd(sz: &SzClient) -> Result<(), String> {
    let daemon = match sz_call(sz, SzRequest::ListDaemons).await? {
        SzResponse::Daemons(v) => v.into_iter().find(|d| d.name == MLCD_DAEMON),
        other => return Err(format!("unexpected sub-zero answer: {other:?}")),
    };
    match daemon {
        None => Err(format!(
            "sub-zero has no `{MLCD_DAEMON}` daemon ({}); reinstall with `mlc subzero install`",
            mlc_protocol::paths::daemons_dir().join("mlcd.bash").display()
        )),
        Some(d) if !d.enabled => {
            tracing::info!("mlc-ui: asking sub-zero to enable mlcd");
            sz_call(sz, SzRequest::EnableDaemon { name: MLCD_DAEMON.into() }).await.map(drop)
        }
        Some(d) if d.running.is_none() => {
            tracing::info!("mlc-ui: asking sub-zero to restart mlcd");
            sz_call(sz, SzRequest::RestartDaemon { name: MLCD_DAEMON.into() }).await.map(drop)
        }
        Some(_) => Ok(()),
    }
}

/// On Windows mlcd is in a Linux of its own. Before the first connection that Linux is made ready, and after that it is
/// kept running, so the agents go on when the window is closed. `last_start` is set once that was done.
#[cfg(windows)]
async fn connect_linux(shared: &Shared, last_start: &mut Option<Instant>) -> Result<Client, String> {
    let opts = &shared.opts;
    let linux = mlc_client::linux::Linux::default();
    if last_start.is_none() {
        let app = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)).unwrap_or_default();
        let step = |text: &str| shared.set_state(ConnectionState::Disconnected { error: text.to_owned() });
        linux.prepare(&app, step).await.map_err(|e| e.to_string())?;
        linux.keep_running().map_err(|e| format!("cannot start Malachite's Linux: {e}"))?;
        linux.learn_folders().await;
        *last_start = Some(Instant::now());
    }
    Client::connect_as(&opts.socket, &opts.client_name, Some(mlc_protocol::build::current("malachite-ui"))).await.map_err(|e| {
        // The next attempt looks at everything again: the Linux may have been stopped.
        if last_start.is_some_and(|t| t.elapsed() > START_INTERVAL) {
            *last_start = None;
        }
        format!("mlcd does not answer in Malachite's Linux yet: {e}")
    })
}

async fn connect(shared: &Shared, last_start: &mut Option<Instant>) -> Result<Client, String> {
    #[cfg(windows)]
    return connect_linux(shared, last_start).await;
    #[cfg(not(windows))]
    connect_here(shared, last_start).await
}

#[cfg_attr(windows, allow(dead_code))]
async fn connect_here(shared: &Shared, last_start: &mut Option<Instant>) -> Result<Client, String> {
    let opts = &shared.opts;
    // Checked on every attempt; the sub-zero connection is released right after.
    let sz = require_subzero(opts).await.map_err(|e| refusal(&e))?;
    match Client::connect_as(&opts.socket, &opts.client_name, Some(mlc_protocol::build::current("malachite-ui"))).await {
        Ok(c) => Ok(c),
        Err(ClientError::Connect { source, .. }) if opts.autostart => {
            if last_start.is_some_and(|t| t.elapsed() < START_INTERVAL) {
                return Err(format!("mlcd is not running ({source}); waiting for sub-zero to start it"));
            }
            *last_start = Some(Instant::now());
            start_mlcd(&sz).await.map_err(|e| format!("mlcd is not running ({source}) and {e}"))?;
            drop(sz);
            let mut last = String::new();
            for _ in 0..60 {
                tokio::time::sleep(Duration::from_millis(100)).await;
                match Client::connect_as(&opts.socket, &opts.client_name, Some(mlc_protocol::build::current("malachite-ui"))).await {
                    Ok(c) => return Ok(c),
                    Err(e) => last = e.to_string(),
                }
            }
            Err(format!("asked sub-zero to start mlcd but could not connect yet: {last}"))
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Runs one live connection until it fails; returns the reason.
async fn run_connection(shared: &Shared, client: Client, shutdown: &mut watch::Receiver<bool>) -> String {
    // Take the receiver before subscribing so no event is missed.
    let mut events = client.events();
    if let Err(e) = client.call(Request::Subscribe { category: None }).await {
        return format!("subscribe failed: {e}");
    }
    shared.conn.send_replace(Some(client.clone()));
    shared.set_state(ConnectionState::Connected);
    let mut ping = tokio::time::interval(shared.opts.ping_interval);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping.tick().await; // first tick is immediate
    let closed = client.closed();
    tokio::pin!(closed);
    loop {
        tokio::select! {
            _ = &mut closed => return "connection closed by mlcd".into(),
            ev = events.recv() => match ev {
                Ok(ev) => shared.subscribers.event(ev),
                Err(broadcast::error::RecvError::Lagged(n)) => shared.subscribers.event(Event::Lagged { skipped: n }),
                Err(broadcast::error::RecvError::Closed) => return "event stream closed".into(),
            },
            _ = ping.tick() => {
                if let Err(e) = probe(&client, shared.opts.ping_timeout).await {
                    return e;
                }
            }
            _ = shutdown.changed() => return "shutting down".into(),
        }
    }
}

/// One liveness probe. Any RPC answer (even an error) proves the daemon is alive.
async fn probe(client: &Client, timeout: Duration) -> Result<(), String> {
    if !client.is_connected() {
        return Err("connection closed".into());
    }
    // A request sent after the reader died never resolves, so also watch the writer.
    let call = client.call(Request::GetSetting { key: "ui.ping".into() });
    tokio::pin!(call);
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            r = &mut call => return match r {
                Ok(_) | Err(ClientError::Rpc(_)) => Ok(()),
                Err(e) => Err(format!("connection lost: {e}")),
            },
            _ = &mut deadline => return Err("daemon stopped responding".into()),
            _ = tokio::time::sleep(Duration::from_millis(100)) => {
                if !client.is_connected() {
                    return Err("connection closed".into());
                }
            }
        }
    }
}

/// Locate `mlcd`: explicit path, then next to the current executable, then `$PATH`.
/// Diagnostics only: the UI never spawns `mlcd`; sub-zero runs it as a daemon.
pub fn find_mlcd(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return p.is_file().then(|| p.to_path_buf());
    }
    if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) {
        let p = dir.join("mlcd");
        if p.is_file() { return Some(p); }
        // `cargo test` binaries live in target/<profile>/deps.
        if let Some(p) = dir.parent().map(|d| d.join("mlcd")).filter(|p| p.is_file()) { return Some(p); }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join("mlcd")).find(|p| p.is_file())
}
