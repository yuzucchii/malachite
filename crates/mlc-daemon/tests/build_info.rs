//! Daemon identity and quiesce (docs/specs/updates.md §3.4, §7.3), end to end on in-process daemons:
//!
//! * `Hello` carries mlcd's `BuildInfo` (every daemon capability, its store schema); a client that sends
//!   its own build, or none at all (an old client), is served either way.
//! * `Quiesce` answers at once on an idle daemon, waits for a busy agent and reports who is still busy at
//!   the deadline; while quiesced every request that starts new work is refused with `Unavailable`, reads
//!   and the control requests keep working; `Resume` undoes it; a new daemon starts un-quiesced.
//! * A fired schedule run is held back (not posted, not acknowledged) while quiesced.

#[cfg(target_os = "macos")] // an in-process sub-zero
mod schedules_common;

use mlc_client::{Client, ClientError};
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_llm::Backend;
use mlc_llm::mock::ScriptedChat;
use mlc_protocol::build::{self, caps};
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::*;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

const WAIT: Duration = Duration::from_secs(30);

/// One MLC_HOME per test binary; each test gets its own data dir + socket in it.
fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcbuildinfo").tempdir().unwrap().keep();
        // SAFETY: set once, before any daemon starts, in this test binary only.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
        dir.canonicalize().unwrap()
    })
}

struct TestEnv {
    dir: PathBuf,
    project: PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let dir = tempfile::Builder::new().prefix("t").tempdir_in(home()).unwrap().keep();
        let project = dir.join("proj");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(project.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
        Self { dir, project }
    }

    fn config(&self, extra: Vec<Backend>) -> DaemonConfig {
        let mut cfg = DaemonConfig::with_data_dir(self.dir.join("h"));
        cfg.extra_backends = extra;
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.chordinator = false;
        cfg.checkpoint_interval = Duration::from_millis(200);
        cfg.claude_binary = Some(self.dir.join("no-claude-here"));
        cfg
    }

    async fn start(&self, extra: Vec<Backend>) -> (DaemonHandle, Client) {
        let d = Daemon::start(self.config(extra)).await.expect("daemon starts");
        let c = Client::connect(d.socket_path(), "build-info").await.expect("client connects");
        c.call(Request::Subscribe { category: None }).await.unwrap();
        (d, c)
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// `custom:slow`: echoes, but each event takes `delay` (a turn stays busy).
fn slow(delay: Duration) -> Backend {
    let mut s = ScriptedChat::echo().with_delay(delay);
    s.provider = ProviderId::Custom("slow".into());
    Backend::Chat(Arc::new(s))
}

fn spec(name: &str, provider: &str) -> AgentSpec {
    AgentSpec {
        name: name.into(),
        provider: provider.parse().unwrap(),
        model: "mock".into(),
        system_prompt: None,
        permission_mode: PermissionMode::WorkspaceWrite,
        reasoning_effort: None,
        tuning: Default::default(),
    }
}

async fn wait_for(rx: &mut broadcast::Receiver<Event>, what: &str, mut f: impl FnMut(&Event) -> bool) -> Event {
    let fut = async {
        loop {
            match rx.recv().await {
                Ok(ev) if f(&ev) => return ev,
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("event stream closed: {e}"),
            }
        }
    };
    tokio::time::timeout(WAIT, fut).await.unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

fn turn_end(room: Room) -> impl FnMut(&Event) -> bool { move |e| matches!(e, Event::MessageFinished { room: r, .. } if *r == room) }

fn busy(id: AgentId) -> impl FnMut(&Event) -> bool {
    move |e| matches!(e, Event::AgentUpserted(a) if a.id == id && a.state.lifecycle() == Lifecycle::Busy)
}

async fn create_category(c: &Client, env: &TestEnv) -> Category {
    match c.call(Request::CreateCategory { name: "demo".into(), root: env.project.clone() }).await.unwrap() {
        Response::Category(cat) => cat,
        other => panic!("{other:?}"),
    }
}

async fn spawn_in(c: &Client, cat: CategoryId, spec: AgentSpec, placement: AgentPlacement) -> AgentInfo {
    match c.call(Request::SpawnAgent { category: cat, spec, placement, initial_prompt: None }).await.unwrap() {
        Response::Agent(a) => a,
        other => panic!("{other:?}"),
    }
}

async fn spawn(c: &Client, cat: CategoryId, spec: AgentSpec) -> AgentInfo { spawn_in(c, cat, spec, AgentPlacement::NewChannel).await }

async fn send(c: &Client, room: Room, text: &str) -> Result<Message, ClientError> {
    match c.call(Request::SendMessage { room, text: text.into() }).await? {
        Response::Message(m) => Ok(m),
        other => panic!("{other:?}"),
    }
}

async fn history(c: &Client, room: Room) -> Vec<Message> {
    match c.call(Request::History { room, before: None, limit: 100 }).await.unwrap() {
        Response::Messages(m) => m,
        other => panic!("{other:?}"),
    }
}

async fn quiesce(c: &Client, deadline_ms: u64) -> (u32, u64) {
    match c.call(Request::Quiesce { deadline_ms }).await.unwrap() {
        Response::Quiesced { busy_agents, waited_ms } => (busy_agents, waited_ms),
        other => panic!("{other:?}"),
    }
}

fn code_of(e: ClientError) -> (ErrorCode, String) {
    match e {
        ClientError::Rpc(r) => (r.code, r.message),
        other => panic!("not an RPC error: {other:?}"),
    }
}

/// The refusal every new-work request gets while quiesced.
fn assert_refused(r: Result<impl std::fmt::Debug, ClientError>, what: &str) {
    match r {
        Ok(v) => panic!("{what} was accepted while quiesced: {v:?}"),
        Err(e) => {
            let (code, message) = code_of(e);
            assert_eq!(code, ErrorCode::Unavailable, "{what}: {message}");
            assert_eq!(message, "mlcd is restarting for an update", "{what}");
        }
    }
}

// ───────────────────────────── Hello ─────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hello_carries_the_daemons_build_info() {
    let env = TestEnv::new();
    let d = Daemon::start(env.config(vec![])).await.unwrap();
    // A GUI announces its own build; the daemon answers with its own either way.
    let ui = build::current("malachite-ui");
    let c = Client::connect_as(d.socket_path(), "ui-test", Some(ui.clone())).await.unwrap();
    let b = c.daemon_build().expect("mlcd reports its build");
    assert_eq!(b.product, "malachite");
    assert_eq!(b.component, "mlcd");
    assert_eq!(b.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(b.api, build::API_LEVEL);
    assert_eq!(b.min_peer_api, build::MIN_PEER_API);
    assert_eq!(b.store_schema, mlc_store::SCHEMA_VERSION);
    for cap in caps::DAEMON {
        assert!(b.provides(cap), "mlcd does not provide {cap}: {:?}", b.caps);
    }
    assert_eq!(b.caps.len(), caps::DAEMON.len());
    // What the GUI wants is provided: nothing to warn about.
    assert_eq!(build::compat(&ui, &b), build::Compat::Ok);
    drop(c);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_without_a_build_is_served_like_any_other() {
    let env = TestEnv::new();
    let d = Daemon::start(env.config(vec![])).await.unwrap();
    // The library client without a build ...
    let c = Client::connect(d.socket_path(), "plain").await.unwrap();
    assert!(c.daemon_build().is_some(), "the daemon answers with its build whether or not the client sent one");
    assert!(matches!(c.call(Request::ListCategories).await.unwrap(), Response::Categories(_)));
    drop(c);

    // ... and an old client on the raw wire: its Hello has no `build` field at all.
    let mut frame = serde_json::to_value(ClientFrame {
        id: 1,
        request: Request::Hello { protocol_version: PROTOCOL_VERSION, client: "old-client".into(), build: None },
    })
    .unwrap();
    fn strip_build(v: &mut serde_json::Value) {
        match v {
            serde_json::Value::Object(m) => {
                m.remove("build");
                m.values_mut().for_each(strip_build);
            }
            serde_json::Value::Array(a) => a.iter_mut().for_each(strip_build),
            _ => {}
        }
    }
    strip_build(&mut frame);
    assert!(!frame.to_string().contains("\"build\""), "{frame}");
    let mut stream = tokio::net::UnixStream::connect(d.socket_path()).await.unwrap();
    wire::write_frame(&mut stream, &frame).await.unwrap();
    let answer: Option<ServerFrame> = wire::read_frame(&mut stream).await.unwrap();
    match answer {
        Some(ServerFrame::Response { id: 1, result: Ok(Response::Hello { protocol_version, daemon_version, build }) }) => {
            assert_eq!(protocol_version, PROTOCOL_VERSION);
            assert!(!daemon_version.is_empty());
            assert_eq!(build.expect("build").component, "mlcd");
        }
        other => panic!("{other:?}"),
    }
    d.shutdown().await;
}

// ───────────────────────────── Quiesce ─────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_idle_daemon_quiesces_at_once() {
    let env = TestEnv::new();
    let (d, c) = env.start(vec![]).await;
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("Idle One", "custom:mock")).await;
    let t = Instant::now();
    let (busy_agents, waited_ms) = quiesce(&c, 60_000).await;
    assert_eq!(busy_agents, 0);
    assert!(waited_ms < 1_000 && t.elapsed() < Duration::from_secs(2), "{waited_ms} ms");
    assert_refused(send(&c, a.room, "hello").await, "SendMessage");
    // An absurd deadline is capped, not an overflow; still immediate when idle.
    let (busy_agents, _) = quiesce(&c, u64::MAX).await;
    assert_eq!(busy_agents, 0);
    // Zero: do not wait at all.
    let (busy_agents, waited_ms) = quiesce(&c, 0).await;
    assert_eq!((busy_agents, waited_ms < 1_000), (0, true));
    c.call(Request::Resume).await.unwrap();
    send(&c, a.room, "hello again").await.expect("sending works after Resume");
    drop(c);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_busy_agent_is_waited_for_and_reported_at_the_deadline() {
    let env = TestEnv::new();
    let (d, c) = env.start(vec![slow(Duration::from_secs(4))]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("Slowpoke", "custom:slow")).await;
    send(&c, a.room, "take your time").await.unwrap();
    wait_for(&mut events, "the turn to start", busy(a.id)).await;

    // The deadline passes while the turn still runs: one busy agent, and we waited about that long.
    let t = Instant::now();
    let (busy_agents, waited_ms) = quiesce(&c, 600).await;
    assert_eq!(busy_agents, 1);
    assert!((500..3_000).contains(&waited_ms), "waited {waited_ms} ms");
    assert!(t.elapsed() < Duration::from_secs(3));

    // Quiesced: everything that would start new work is refused with the one sentence ...
    assert_refused(send(&c, a.room, "one more").await, "SendMessage");
    assert_refused(
        c.call(Request::PostMessage { room: a.room, text: "@slowpoke and this".into(), attachments: vec![] }).await,
        "PostMessage",
    );
    assert_refused(
        c.call(Request::SpawnAgent {
            category: cat.id,
            spec: spec("Newcomer", "custom:mock"),
            placement: AgentPlacement::NewChannel,
            initial_prompt: Some("start right away".into()),
        })
        .await,
        "SpawnAgent with an initial prompt",
    );
    // ... and nothing was created or stored by the refused requests.
    let agents = match c.call(Request::ListAgents { category: Some(cat.id) }).await.unwrap() {
        Response::Agents(a) => a,
        other => panic!("{other:?}"),
    };
    assert_eq!(agents.len(), 1, "{agents:?}");
    assert!(!history(&c, a.room).await.iter().any(|m| m.text().contains("one more") || m.text().contains("and this")));

    // Reads, control requests and new connections still work.
    assert!(matches!(c.call(Request::ListCategories).await.unwrap(), Response::Categories(_)));
    assert!(matches!(c.call(Request::ListChannels { category: cat.id }).await.unwrap(), Response::Channels(_)));
    assert!(matches!(c.call(Request::AgentStatus { category: Some(cat.id) }).await.unwrap(), Response::AgentStatuses(_)));
    assert!(matches!(c.call(Request::GetSetting { key: "x".into() }).await.unwrap(), Response::Setting(None)));
    c.call(Request::Subscribe { category: None }).await.unwrap();
    let fresh = Client::connect(d.socket_path(), "second").await.expect("Hello is never refused");
    assert!(fresh.daemon_build().is_some());
    // A spawn without a prompt starts no turn: allowed.
    spawn(&c, cat.id, spec("Quiet", "custom:mock")).await;

    // The turn that was running finishes normally; a second quiesce now sees nobody busy.
    wait_for(&mut events, "the running turn to end", turn_end(a.room)).await;
    let (busy_agents, _) = quiesce(&c, 5_000).await;
    assert_eq!(busy_agents, 0);
    assert_refused(send(&c, a.room, "still refused").await, "SendMessage after the turn ended");

    // Resume restores everything.
    assert!(matches!(c.call(Request::Resume).await.unwrap(), Response::Ok));
    send(&c, a.room, "back to normal").await.expect("sending works after Resume");
    wait_for(&mut events, "the next turn to end", turn_end(a.room)).await;
    // Resume on a daemon that is not quiesced is fine too.
    assert!(matches!(c.call(Request::Resume).await.unwrap(), Response::Ok));
    drop((c, fresh));
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_wait_ends_as_soon_as_the_agent_is_done() {
    let env = TestEnv::new();
    let (d, c) = env.start(vec![slow(Duration::from_millis(300))]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("Short Turn", "custom:slow")).await;
    send(&c, a.room, "quick one").await.unwrap();
    wait_for(&mut events, "the turn to start", busy(a.id)).await;
    let t = Instant::now();
    let (busy_agents, waited_ms) = quiesce(&c, 60_000).await;
    assert_eq!(busy_agents, 0, "the agent finished inside the deadline");
    assert!(t.elapsed() < Duration::from_secs(20) && waited_ms < 20_000, "waited {waited_ms} ms");
    assert!(history(&c, a.room).await.iter().any(|m| m.author == Author::Agent(a.id)), "its answer was kept");
    drop(c);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resume_ends_a_wait_in_progress() {
    let env = TestEnv::new();
    let (d, c) = env.start(vec![slow(Duration::from_millis(1500))]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("Marathon", "custom:slow")).await;
    send(&c, a.room, "go").await.unwrap();
    wait_for(&mut events, "the turn to start", busy(a.id)).await;
    let waiter = {
        let c = c.clone();
        tokio::spawn(async move { quiesce(&c, 600_000).await })
    };
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!waiter.is_finished(), "still waiting for the busy agent");
    c.call(Request::Resume).await.unwrap();
    let (busy_agents, _) = tokio::time::timeout(Duration::from_secs(5), waiter).await.expect("the wait ended").unwrap();
    assert_eq!(busy_agents, 1);
    send(&c, a.room, "queued after resume").await.expect("accepted again");
    drop(c);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_daemon_starts_unquiesced() {
    let env = TestEnv::new();
    let (d, c) = env.start(vec![]).await;
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("Survivor", "custom:mock")).await;
    quiesce(&c, 1_000).await;
    assert_refused(send(&c, a.room, "refused").await, "SendMessage");
    // Shutdown is never refused: it is how the restart happens.
    c.call(Request::Shutdown).await.unwrap();
    tokio::time::timeout(WAIT, d.wait()).await.expect("the daemon stopped");
    drop(c);
    drop(d);

    // The same data dir, a new process: nothing is remembered.
    let (d2, c2) = env.start(vec![]).await;
    let cats = match c2.call(Request::ListCategories).await.unwrap() {
        Response::Categories(v) => v,
        other => panic!("{other:?}"),
    };
    let room = Room::channel(match c2.call(Request::ListChannels { category: cats[0].id }).await.unwrap() {
        Response::Channels(v) => v.into_iter().find(|ch| ch.kind == ChannelKind::Text).expect("a channel").id,
        other => panic!("{other:?}"),
    });
    send(&c2, room, "hello from the new daemon").await.expect("a new mlcd is not quiesced");
    drop(c2);
    d2.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bringing_an_agent_online_with_a_message_is_refused_but_plain_on_is_not() {
    let env = TestEnv::new();
    let (d, c) = env.start(vec![]).await;
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("Sleeper", "custom:mock")).await;
    let by = AgentRef::Id { id: a.id };
    c.call(Request::AgentOff { agent: by.clone(), confirm_busy: true }).await.unwrap();
    let m = send(&c, a.room, "plain chat while it is off").await.unwrap();
    quiesce(&c, 1_000).await;
    assert_refused(c.call(Request::AgentOn { agent: by.clone(), deliver: Some(m.id) }).await, "AgentOn with a delivery");
    // Without a message nothing starts a turn.
    assert!(matches!(c.call(Request::AgentOn { agent: by, deliver: None }).await.unwrap(), Response::AgentSwitched(_)));
    drop(c);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agents_do_not_wake_each_other_while_quiesced() {
    let env = TestEnv::new();
    let (d, c) = env.start(vec![]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("Alice", "custom:mock")).await;
    let b = spawn_in(&c, cat.id, spec("Bob", "custom:mock"), AgentPlacement::Existing { room: a.room }).await;
    let tool = |text: &'static str| {
        let c = c.clone();
        async move {
            match c
                .call(Request::InvokeTool { agent: a.id, name: "post_message".into(), input: json!({ "text": text }) })
                .await
                .unwrap()
            {
                Response::ToolOutput(o) => o,
                other => panic!("{other:?}"),
            }
        }
    };
    let bob_spoke = |msgs: &[Message]| msgs.iter().any(|m| m.author == Author::Agent(b.id));

    // Baseline: Alice's post wakes Bob, who answers in the room.
    tool("hello Bob (before)").await;
    wait_for(&mut events, "Bob to answer", turn_end(a.room)).await;
    assert!(bob_spoke(&history(&c, a.room).await));

    // Quiesced: the message is kept, but Bob gets no turn out of it.
    let before = history(&c, a.room).await.len();
    quiesce(&c, 2_000).await;
    tool("hello Bob (during)").await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    let after = history(&c, a.room).await;
    assert_eq!(after.len(), before + 1, "only Alice's own post was added: {:?}", after.iter().map(|m| m.text()).collect::<Vec<_>>());
    assert!(after.last().is_some_and(|m| m.text().contains("(during)")));
    drop(c);
    d.shutdown().await;
}

// ───────────────────────────── schedules ─────────────────────────────

/// A fired schedule run is neither posted nor acknowledged while quiesced; after `Resume` the next
/// connection (or drain) delivers it, so nothing is lost.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fired_runs_wait_in_the_outbox_while_quiesced() {
    use mlc_protocol::schedule::*;
    use schedules_common::*;
    let mut env = Env::new(home()).await;
    let (d, c, _events) = env.start_daemon().await;
    let cat = env.project(&c, "held").await;
    let ops = channel(&c, cat.id, "ops", ChannelKind::Text).await;
    c.schedule_add(new_schedule("* * * * *", "echo held-run", ScheduleTarget::Channel { channel: ops.id }, "held")).await.unwrap();

    quiesce(&c, 1_000).await;
    env.clock.set(at(10, 1));
    // sub-zero ran it and keeps it: mlcd did not take it.
    let end = tokio::time::Instant::now() + WAIT;
    while env.undelivered().await.is_empty() {
        assert!(tokio::time::Instant::now() < end, "the run never fired");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(env.undelivered().await.len(), 1, "not acknowledged while quiesced");
    assert!(!history(&c, Room::channel(ops.id)).await.iter().any(|m| m.text().contains("held-run")), "not posted while quiesced");

    // The restart: a new mlcd on the same data dir drains the outbox and posts it.
    drop(c);
    d.shutdown().await;
    let (d2, c2, _events2) = env.start_daemon().await;
    // The drain happens while mlcd links to sub-zero, possibly before this client subscribed: look at the room.
    let end = tokio::time::Instant::now() + WAIT;
    let posted = loop {
        let found = history(&c2, Room::channel(ops.id)).await.into_iter().find(|m| m.text().contains("held-run"));
        if let Some(m) = found {
            break m;
        }
        assert!(tokio::time::Instant::now() < end, "the new mlcd never posted the held run");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(posted.author, Author::System);
    env.wait_acknowledged().await;
    drop(c2);
    d2.shutdown().await;
    env.shutdown_subzero().await;
}

// ───────────────────────────── the mlcd binary ─────────────────────────────

/// Run `bin args` with a throw-away environment (nothing of the real data dir or sockets) and wait for it.
/// A hang is a failure: the child is killed after `LIMIT`.
fn run_bin(bin: &str, args: &[&str], home: &Path) -> (std::process::ExitStatus, String, String, Duration) {
    use std::io::Read;
    const LIMIT: Duration = Duration::from_secs(10);
    let mut child = std::process::Command::new(bin)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("MLC_HOME", home)
        .env("MLC_SOCKET", home.join("never.sock"))
        .env("MLC_NO_AUTOSTART", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn the binary");
    let started = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if started.elapsed() > LIMIT {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{bin} {args:?} did not exit within {LIMIT:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let elapsed = started.elapsed();
    let (mut out, mut err) = (String::new(), String::new());
    child.stdout.take().unwrap().read_to_string(&mut out).unwrap();
    child.stderr.take().unwrap().read_to_string(&mut err).unwrap();
    (status, out, err, elapsed)
}

#[test]
fn mlcd_prints_its_build_info_and_touches_nothing() {
    let bin = env!("CARGO_BIN_EXE_mlcd");
    // A data dir that does not exist: the flags must not create it, a socket or a log.
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("not-yet");
    let (status, out, err, took) = run_bin(bin, &["--build-info"], &home);
    assert!(status.success(), "{status:?}: {err}");
    assert!(took < Duration::from_secs(5), "{took:?}");
    let info: BuildInfo = serde_json::from_str(&out).unwrap_or_else(|e| panic!("not a BuildInfo ({e}): {out}"));
    assert!(out.contains('\n') && out.trim_start().starts_with("{\n"), "pretty JSON: {out}");
    assert_eq!((info.product.as_str(), info.component.as_str()), ("malachite", "mlcd"));
    assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(info.store_schema, mlc_store::SCHEMA_VERSION);
    for cap in caps::DAEMON {
        assert!(info.provides(cap), "{cap}");
    }
    assert!(!home.exists(), "--build-info created the data dir");
    assert!(err.is_empty(), "nothing on stderr: {err}");

    // The same identity can be read from the file without running it (the blob survives the link).
    let embedded = build::read_embedded(Path::new(bin)).expect("the binary embeds its identity");
    assert_eq!(
        (embedded.component.as_str(), embedded.version.as_str(), embedded.commit.as_str(), embedded.channel.as_str()),
        (info.component.as_str(), info.version.as_str(), info.commit.as_str(), info.channel.as_str())
    );
    assert_eq!((embedded.api, embedded.min_peer_api), (info.api, info.min_peer_api));
    assert!(embedded.caps.is_empty(), "the blob carries no caps");

    // `--version`: one line, wherever it stands among the arguments.
    for args in [&["--version"][..], &["--socket", "/nowhere.sock", "--version"], &["-V"]] {
        let (status, out, _, _) = run_bin(bin, args, &home);
        assert!(status.success());
        assert_eq!(out, format!("mlcd {} ({})\n", info.version, info.commit), "{args:?}");
    }
    assert!(!home.exists());
}

#[test]
fn mlcd_keeps_its_other_argument_handling() {
    let bin = env!("CARGO_BIN_EXE_mlcd");
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("h");
    let (status, out, _, _) = run_bin(bin, &["--help"], &home);
    assert!(status.success() && out.contains("--socket") && out.contains("--no-sandbox"), "{out}");
    let (status, _, err, _) = run_bin(bin, &["--no-such-flag"], &home);
    assert_eq!(status.code(), Some(2), "{err}");
    assert!(!home.exists());
}
