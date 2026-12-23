//! Persistent agents, end to end (docs/specs/agentic-ui.md, Part 1):
//! `/agent on|off|status`, busy agents that need confirmation, the online cap
//! (LRU over idle agents, never a busy one), the error state and its retry,
//! and online agents coming back after a restart. Agents use the `custom:mock`
//! echo provider plus slow and flaky test backends.

use futures::stream::BoxStream;
use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_llm::mock::ScriptedChat;
use mlc_llm::*;
use mlc_protocol::lifecycle::{Lifecycle, MAX_ONLINE_SETTING};
use mlc_protocol::*;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::broadcast;

const WAIT: Duration = Duration::from_secs(30);

/// One MLC_HOME per test binary; each test gets its own data dir + socket in it.
fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlclife").tempdir().unwrap().keep();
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
        cfg.checkpoint_interval = Duration::from_millis(200);
        cfg.claude_binary = Some(self.dir.join("no-claude-here"));
        cfg
    }

    async fn start(&self, extra: Vec<Backend>) -> (DaemonHandle, Client) {
        let d = Daemon::start(self.config(extra)).await.expect("daemon starts");
        let c = Client::connect(d.socket_path(), "lifecycle").await.expect("client connects");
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

/// `custom:flaky`: the first request fails, later ones echo.
struct Flaky {
    calls: AtomicUsize,
    echo: ScriptedChat,
}

#[async_trait::async_trait]
impl ChatBackend for Flaky {
    fn provider(&self) -> ProviderId { ProviderId::Custom("flaky".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { self.echo.models().await }
    async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(LlmError::Other("upstream unavailable (test)".into()));
        }
        self.echo.stream(req).await
    }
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

async fn spawn(c: &Client, cat: CategoryId, spec: AgentSpec) -> AgentInfo {
    match c.call(Request::SpawnAgent { category: cat, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() {
        Response::Agent(a) => a,
        other => panic!("{other:?}"),
    }
}

/// `/agent status` of the spawned agents (the built-in `@chordinator` every
/// project has is left out; tests/mentions.rs covers it).
async fn status(c: &Client, cat: CategoryId) -> Vec<AgentStatusEntry> {
    match c.call(Request::AgentStatus { category: Some(cat) }).await.unwrap() {
        Response::AgentStatuses(v) => v.into_iter().filter(|e| !e.builtin).collect(),
        other => panic!("{other:?}"),
    }
}

async fn lifecycle_of(c: &Client, cat: CategoryId, id: AgentId) -> Lifecycle {
    status(c, cat).await.into_iter().find(|e| e.agent.id == id).expect("listed").lifecycle
}

async fn on(c: &Client, agent: AgentRef, deliver: Option<MessageId>) -> AgentSwitch {
    match c.call(Request::AgentOn { agent, deliver }).await.unwrap() {
        Response::AgentSwitched(s) => s,
        other => panic!("{other:?}"),
    }
}

async fn off(c: &Client, agent: AgentRef, confirm_busy: bool) -> AgentSwitch {
    match c.call(Request::AgentOff { agent, confirm_busy }).await.unwrap() {
        Response::AgentSwitched(s) => s,
        other => panic!("{other:?}"),
    }
}

async fn send(c: &Client, room: Room, text: &str) -> Message {
    match c.call(Request::SendMessage { room, text: text.into() }).await.unwrap() {
        Response::Message(m) => m,
        other => panic!("{other:?}"),
    }
}

async fn history(c: &Client, room: Room) -> Vec<Message> {
    match c.call(Request::History { room, before: None, limit: 100 }).await.unwrap() {
        Response::Messages(m) => m,
        other => panic!("{other:?}"),
    }
}

async fn set_cap(c: &Client, n: u64) {
    c.call(Request::SetSetting { key: MAX_ONLINE_SETTING.into(), value: serde_json::json!(n) }).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn on_off_and_status() {
    let env = TestEnv::new();
    let (daemon, c) = env.start(vec![]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("Fix Flaky", "custom:mock")).await;
    let by_name = AgentRef::Name { category: cat.id, name: "@fix-flaky".into() };

    let st = status(&c, cat.id).await;
    assert_eq!(st.len(), 1);
    assert_eq!(st[0].lifecycle, Lifecycle::OnlineIdle);
    assert!(st[0].resident && !st[0].builtin && st[0].current_task.is_none() && st[0].last_active_ms > 0, "{st:?}");

    // Already online: unchanged. Off: offline, record kept.
    assert_eq!(on(&c, by_name.clone(), None).await.outcome, SwitchOutcome::Unchanged);
    let sw = off(&c, by_name.clone(), false).await;
    assert_eq!(sw.outcome, SwitchOutcome::Done { evicted: vec![] });
    assert_eq!(sw.status.lifecycle, Lifecycle::Offline);
    assert_eq!(sw.status.agent.state, AgentState::Stopped);
    assert_eq!(off(&c, by_name.clone(), false).await.outcome, SwitchOutcome::Unchanged);
    assert!(a.workdir.is_dir(), "the working copy stays");

    // A message to an offline agent is kept, gets a notice, and no turn.
    let m = send(&c, a.room, "@fix-flaky please check the pager").await;
    let ev = wait_for(&mut events, "the offline notice", |e| matches!(e, Event::MessageCreated(m) if m.room == a.room && m.author == Author::System)).await;
    let Event::MessageCreated(notice) = ev else { unreachable!() };
    assert!(notice.text().contains("offline") && notice.text().contains("/agent on @fix-flaky"), "{}", notice.text());
    assert!(history(&c, a.room).await.iter().all(|m| !matches!(m.author, Author::Agent(_))));

    // On, delivering that message (mention tokens taken out).
    let sw = on(&c, by_name.clone(), Some(m.id)).await;
    assert_eq!(sw.outcome, SwitchOutcome::Done { evicted: vec![] });
    assert_eq!(sw.status.lifecycle, Lifecycle::OnlineIdle);
    wait_for(&mut events, "the delivered message's answer", turn_end(a.room)).await;
    let last = history(&c, a.room).await.pop().unwrap();
    assert_eq!(last.author, Author::Agent(a.id));
    assert_eq!(last.text().trim(), "echo: please check the pager");

    // Unknown names and ids are errors, not silent no-ops.
    let err = c.call(Request::AgentOn { agent: AgentRef::Name { category: cat.id, name: "nobody".into() }, deliver: None }).await.unwrap_err();
    assert!(err.to_string().contains("no agent named @nobody"), "{err}");
    assert!(c.call(Request::AgentOff { agent: AgentId::new().into(), confirm_busy: false }).await.is_err());
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn off_a_busy_agent_needs_confirmation() {
    let env = TestEnv::new();
    let (daemon, c) = env.start(vec![slow(Duration::from_secs(5))]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("slowpoke", "custom:slow")).await;
    send(&c, a.room, "refactor the pager\nwith details").await;
    wait_for(&mut events, "busy", busy(a.id)).await;

    let row = status(&c, cat.id).await.pop().unwrap();
    assert_eq!(row.lifecycle, Lifecycle::Busy);
    assert_eq!(row.current_task.as_deref(), Some("refactor the pager"));

    let sw = off(&c, a.id.into(), false).await;
    let SwitchOutcome::NeedsConfirm { reason } = &sw.outcome else { panic!("{sw:?}") };
    assert!(reason.contains("busy") && reason.contains("refactor the pager"), "{reason}");
    assert_eq!(lifecycle_of(&c, cat.id, a.id).await, Lifecycle::Busy, "nothing changed");

    let sw = off(&c, a.id.into(), true).await;
    assert_eq!(sw.outcome, SwitchOutcome::Done { evicted: vec![] });
    let ev = wait_for(&mut events, "the cancelled turn", turn_end(a.room)).await;
    assert!(matches!(ev, Event::MessageFinished { status: MessageStatus::Cancelled, .. }), "{ev:?}");
    assert_eq!(lifecycle_of(&c, cat.id, a.id).await, Lifecycle::Offline);
    let stored = daemon.store().get_agent(a.id).unwrap().unwrap();
    assert_eq!(stored.state, AgentState::Stopped, "a clean offline record");
    assert!(history(&c, a.room).await.iter().all(|m| m.status != MessageStatus::Streaming));

    // StopAgent (the older request) is the confirmed off.
    assert_eq!(on(&c, a.id.into(), None).await.outcome, SwitchOutcome::Done { evicted: vec![] });
    c.call_ok(Request::StopAgent { id: a.id }).await.unwrap();
    assert_eq!(lifecycle_of(&c, cat.id, a.id).await, Lifecycle::Offline);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn online_cap_evicts_the_least_recently_active_idle_agent_never_a_busy_one() {
    let env = TestEnv::new();
    let (daemon, c) = env.start(vec![slow(Duration::from_secs(10))]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    assert!(c.call(Request::SetSetting { key: MAX_ONLINE_SETTING.into(), value: serde_json::json!(0) }).await.is_err());
    set_cap(&c, 2).await;

    // A: busy and the least recently active. B: idle, active after A.
    let a = spawn(&c, cat.id, spec("alpha", "custom:slow")).await;
    let b = spawn(&c, cat.id, spec("bravo", "custom:mock")).await;
    send(&c, a.room, "long job").await;
    wait_for(&mut events, "alpha busy", busy(a.id)).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    send(&c, b.room, "quick one").await;
    wait_for(&mut events, "bravo's answer", turn_end(b.room)).await;

    // C comes online: B (idle) is evicted, not A (busy, but least recent).
    let cc = spawn(&c, cat.id, spec("charlie", "custom:mock")).await;
    assert_eq!(lifecycle_of(&c, cat.id, a.id).await, Lifecycle::Busy);
    assert_eq!(lifecycle_of(&c, cat.id, b.id).await, Lifecycle::Offline);
    assert_eq!(lifecycle_of(&c, cat.id, cc.id).await, Lifecycle::OnlineIdle);
    let notice = history(&c, b.room).await.into_iter().rfind(|m| m.author == Author::System).expect("eviction notice");
    assert!(notice.text().contains("limit of 2") && notice.text().contains("/agent on @bravo"), "{}", notice.text());

    // B back on: C is now the least recently active idle agent.
    let sw = on(&c, b.id.into(), None).await;
    assert_eq!(sw.outcome, SwitchOutcome::Done { evicted: vec![cc.id] });
    assert_eq!(lifecycle_of(&c, cat.id, cc.id).await, Lifecycle::Offline);

    // Lowering the cap evicts idle agents only.
    set_cap(&c, 1).await;
    assert_eq!(lifecycle_of(&c, cat.id, b.id).await, Lifecycle::Offline);
    assert_eq!(lifecycle_of(&c, cat.id, a.id).await, Lifecycle::Busy);

    // Only a busy agent is online and the cap is full: refused, nothing changes.
    let sw = on(&c, cc.id.into(), None).await;
    let SwitchOutcome::Refused { reason } = &sw.outcome else { panic!("{sw:?}") };
    assert!(reason.contains("busy") && reason.contains(MAX_ONLINE_SETTING), "{reason}");
    assert_eq!(lifecycle_of(&c, cat.id, cc.id).await, Lifecycle::Offline);
    assert_eq!(lifecycle_of(&c, cat.id, a.id).await, Lifecycle::Busy);
    let err = c.call(Request::SpawnAgent { category: cat.id, spec: spec("delta", "custom:mock"), placement: AgentPlacement::NewChannel, initial_prompt: None }).await;
    assert!(err.is_err(), "spawning over a cap full of busy agents is refused: {err:?}");

    off(&c, a.id.into(), true).await;
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_error_is_a_state_and_the_next_message_retries() {
    let env = TestEnv::new();
    let flaky = Backend::Chat(Arc::new(Flaky { calls: AtomicUsize::new(0), echo: ScriptedChat::echo() }));
    let (daemon, c) = env.start(vec![flaky]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("wobbly", "custom:flaky")).await;

    send(&c, a.room, "first").await;
    let ev = wait_for(&mut events, "the failed turn", turn_end(a.room)).await;
    assert!(matches!(ev, Event::MessageFinished { status: MessageStatus::Failed { .. }, .. }), "{ev:?}");
    let row = status(&c, cat.id).await.pop().unwrap();
    assert_eq!(row.lifecycle, Lifecycle::Error, "an error is not offline: {row:?}");
    assert!(matches!(row.agent.state, AgentState::Failed { .. }));

    // The next message is the retry: nobody has to turn it on first, and no notice says so.
    send(&c, a.room, "second").await;
    let ev = wait_for(&mut events, "the answer of the retry", turn_end(a.room)).await;
    assert!(matches!(ev, Event::MessageFinished { status: MessageStatus::Complete, .. }), "{ev:?}");
    let said = history(&c, a.room).await;
    assert!(said.last().unwrap().text().contains("echo: second") && said.iter().all(|m| m.author != Author::System), "{said:?}");
    assert_eq!(lifecycle_of(&c, cat.id, a.id).await, Lifecycle::OnlineIdle);

    // A provider that is gone: the agent goes to error, not offline.
    off(&c, a.id.into(), false).await;
    daemon.shutdown().await;
    drop(c);
    let (daemon, c) = env.start(vec![]).await;
    let err = c.call(Request::AgentOn { agent: a.id.into(), deliver: None }).await.unwrap_err();
    assert!(err.to_string().contains("not available"), "{err}");
    assert_eq!(lifecycle_of(&c, cat.id, a.id).await, Lifecycle::Error);
    daemon.shutdown().await;
}

/// Ruling: no message is lost in a failed agent's room. mlcd restarted since the failure, so its actor is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_brings_an_agent_in_error_back_after_a_restart_or_waits_and_says_why() {
    let env = TestEnv::new();
    let gone = |env: &TestEnv, id: AgentId| {
        let store = mlc_store::Store::open(env.dir.join("h").join("malachite.db")).unwrap();
        store.update_agent(id, |x| x.state = AgentState::Failed { error: "boom".into() }).unwrap();
    };
    let calm = || Backend::Chat(Arc::new(Flaky { calls: AtomicUsize::new(1), echo: ScriptedChat::echo() }));
    let (daemon, c) = env.start(vec![calm()]).await;
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("wobbly", "custom:flaky")).await;
    daemon.shutdown().await;
    drop(c);
    gone(&env, a.id);

    let (daemon, c) = env.start(vec![calm()]).await;
    let mut events = c.events();
    assert_eq!(lifecycle_of(&c, cat.id, a.id).await, Lifecycle::Error);
    send(&c, a.room, "first").await;
    wait_for(&mut events, "the answer", turn_end(a.room)).await;
    assert!(history(&c, a.room).await.last().unwrap().text().contains("echo: first"));
    daemon.shutdown().await;
    drop(c);
    gone(&env, a.id);

    // The cause is still there (its provider is not): the room is told, and the message waits, also over a restart.
    let (daemon, c) = env.start(vec![]).await;
    let mut events = c.events();
    send(&c, a.room, "second").await;
    let ev = wait_for(&mut events, "the notice", |e| matches!(e, Event::MessageCreated(m) if m.room == a.room && m.author == Author::System)).await;
    let Event::MessageCreated(notice) = ev else { unreachable!() };
    assert!(notice.text().contains("not available") && notice.text().contains("The message is kept"), "{}", notice.text());
    daemon.shutdown().await;
    drop(c);

    let (daemon, c) = env.start(vec![calm()]).await;
    let mut events = c.events();
    send(&c, a.room, "third").await;
    for _ in 0..2 {
        wait_for(&mut events, "both answers", turn_end(a.room)).await;
    }
    let said: Vec<String> = history(&c, a.room).await.iter().filter(|m| m.author == Author::Agent(a.id)).map(|m| m.text()).collect();
    assert!(said.len() == 3 && said[1].contains("echo: second") && said[2].contains("echo: third"), "each once, in order: {said:?}");
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_brings_online_agents_back_within_the_cap() {
    let env = TestEnv::new();
    let (daemon, c) = env.start(vec![]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("alpha", "custom:mock")).await;
    let b = spawn(&c, cat.id, spec("bravo", "custom:mock")).await;
    let d = spawn(&c, cat.id, spec("delta", "custom:mock")).await;
    let e = spawn(&c, cat.id, spec("echo", "custom:mock")).await;
    off(&c, b.id.into(), false).await;
    // D is the most recently active.
    send(&c, d.room, "hello").await;
    wait_for(&mut events, "delta's answer", turn_end(d.room)).await;
    daemon.shutdown().await;
    drop(c);

    // Online agents come back online; offline ones stay offline.
    let (daemon, c) = env.start(vec![]).await;
    let mut events = c.events();
    let st = status(&c, cat.id).await;
    let lc = |id: AgentId| st.iter().find(|r| r.agent.id == id).unwrap().lifecycle;
    assert_eq!((lc(a.id), lc(b.id), lc(d.id), lc(e.id)), (Lifecycle::OnlineIdle, Lifecycle::Offline, Lifecycle::OnlineIdle, Lifecycle::OnlineIdle));
    send(&c, a.room, "still there?").await;
    wait_for(&mut events, "an answer after the restart", turn_end(a.room)).await;
    assert!(history(&c, a.room).await.last().unwrap().text().contains("echo: still there?"));
    daemon.shutdown().await;
    drop(c);

    // A lower cap (edited while mlcd was down) keeps the most recently active;
    // an agent in error stays in error.
    {
        let store = mlc_store::Store::open(env.dir.join("h").join("malachite.db")).unwrap();
        store.set_setting(MAX_ONLINE_SETTING, &serde_json::json!(1)).unwrap();
        store.update_agent(e.id, |x| x.state = AgentState::Failed { error: "boom".into() }).unwrap();
    }
    let (daemon, c) = env.start(vec![]).await;
    let st = status(&c, cat.id).await;
    let lc = |id: AgentId| st.iter().find(|r| r.agent.id == id).unwrap().lifecycle;
    assert_eq!(lc(a.id), Lifecycle::OnlineIdle, "the most recently active comes back (it answered last)");
    assert_eq!(lc(d.id), Lifecycle::Offline, "less recently active: stays offline");
    assert_eq!(lc(b.id), Lifecycle::Offline);
    assert_eq!(lc(e.id), Lifecycle::Error);
    assert_eq!(st[0].agent.id, a.id, "online first: {st:?}");
    daemon.shutdown().await;
}

#[tokio::test]
async fn an_agent_a_restart_cut_off_mid_turn_continues_by_itself() {
    let env = TestEnv::new();
    let (daemon, c) = env.start(vec![]).await;
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("alpha", "custom:mock")).await;
    let b = spawn(&c, cat.id, spec("bravo", "custom:mock")).await;
    daemon.shutdown().await;
    drop(c);
    // As the stop notes it: alpha was mid-turn, bravo idle.
    {
        let store = mlc_store::Store::open(env.dir.join("h").join("malachite.db")).unwrap();
        store.set_setting("restart.cut_short", &serde_json::json!([a.id])).unwrap();
    }
    let (daemon, c) = env.start(vec![]).await;
    // The continue line goes out while the daemon starts, before this client listens: poll the room.
    let mut h = Vec::new();
    for _ in 0..100 {
        h = history(&c, a.room).await;
        if h.iter().any(|m| m.text().contains("Malachite restarted") && m.author == Author::Agent(a.id)) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(h.iter().any(|m| m.text().contains("Malachite restarted") && m.author == Author::Agent(a.id)), "alpha answered the continue line: {h:?}");
    assert!(h.iter().any(|m| m.author == Author::System && m.text().contains("Malachite restarted while you were working")), "{h:?}");
    assert!(!history(&c, b.room).await.iter().any(|m| m.text().contains("Malachite restarted")));
    daemon.shutdown().await;
    drop(c);
    // Once only: the note is gone after it was acted on.
    let store = mlc_store::Store::open(env.dir.join("h").join("malachite.db")).unwrap();
    assert_eq!(store.get_setting("restart.cut_short").unwrap(), None);
}
