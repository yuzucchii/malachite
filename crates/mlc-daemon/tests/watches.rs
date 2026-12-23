//! Goals, nudges and the coordinator's subscriptions end to end (docs/specs/autonomy.md §2, §3, §8.1). The worker is
//! an external-loop backend that records what it is sent and answers each message at once, so every nudge it gets is
//! visible. Time is moved with the usage clock (`mlc_daemon::usage::testing`) and the evaluator is run with
//! `mlc_daemon::watch::testing::tick`, never by waiting.

use futures::StreamExt;
use futures::stream::BoxStream;
use mlc_client::Client;
use mlc_daemon::usage::testing as clock;
use mlc_daemon::watch::testing as watches;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_llm::{AgentBackend, AgentEvent, AgentSession, AgentSessionConfig, Backend, LlmResult};
use mlc_protocol::usage::HoldReason;
use mlc_protocol::watch::{text, Watch, WatchKind, WatchState, WatchTie};
use mlc_protocol::*;
use parking_lot::Mutex;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(30);
const MIN: i64 = 60_000;

fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcwatch").tempdir().unwrap().keep();
        // SAFETY: set once, before any daemon starts, in this test binary only.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
        dir.canonicalize().unwrap()
    })
}

/// What the worker is sent, and what it answers.
#[derive(Clone, Default)]
struct Worker {
    sent: Arc<Mutex<Vec<String>>>,
    reply: Arc<Mutex<String>>,
    /// Set: every turn ends with this error (a provider refusing the agent).
    fail: Arc<Mutex<Option<String>>>,
}

impl Worker {
    fn sent(&self) -> Vec<String> { self.sent.lock().clone() }
    fn count(&self) -> usize { self.sent.lock().len() }
    fn long_replies(&self) { *self.reply.lock() = "Progress: ".to_string() + &"wrote another part of the module and checked it. ".repeat(8); }
}

struct Ext(Worker);
struct ExtSession(Worker);

#[async_trait::async_trait]
impl AgentSession for ExtSession {
    async fn send(&self, text: String) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> {
        self.0.sent.lock().push(text);
        let reply = self.0.reply.lock().clone();
        let reply = if reply.is_empty() { "ok".to_string() } else { reply };
        let evs = match self.0.fail.lock().clone() {
            Some(e) => vec![AgentEvent::SessionStarted { session_id: "sess-w".into() }, AgentEvent::TurnDone { error: Some(e) }],
            None => vec![AgentEvent::SessionStarted { session_id: "sess-w".into() }, AgentEvent::TextDelta { text: reply }, AgentEvent::TurnDone { error: None }],
        };
        Ok(futures::stream::iter(evs.into_iter().map(Ok)).boxed())
    }
    async fn interrupt(&self) -> LlmResult<()> { Ok(()) }
    async fn shutdown(&self) -> LlmResult<()> { Ok(()) }
}

#[async_trait::async_trait]
impl AgentBackend for Ext {
    fn provider(&self) -> ProviderId { ProviderId::Custom("ext".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(vec![]) }
    async fn start(&self, _cfg: AgentSessionConfig) -> LlmResult<Box<dyn AgentSession>> { Ok(Box::new(ExtSession(self.0.clone()))) }
}

/// A chat-loop worker (`custom:chat`): answers "ok", or refuses every request while `fail` is set.
struct RefusingChat(Worker);

#[async_trait::async_trait]
impl mlc_llm::ChatBackend for RefusingChat {
    fn provider(&self) -> ProviderId { ProviderId::Custom("chat".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(mlc_llm::mock::mock_models(&self.provider())) }
    async fn stream(&self, req: mlc_llm::ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<mlc_llm::ChatEvent>>> {
        self.0.sent.lock().push(format!("{:?}", req.turns.last()));
        if let Some(e) = self.0.fail.lock().clone() {
            return Err(mlc_llm::LlmError::Http { status: 403, body: e });
        }
        let evs = vec![Ok(mlc_llm::ChatEvent::TextDelta { text: "ok".into() }), Ok(mlc_llm::ChatEvent::Done { stop: mlc_llm::StopReason::EndTurn })];
        Ok(futures::stream::iter(evs).boxed())
    }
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

    async fn start(&self, w: &Worker, chordinator: bool) -> (DaemonHandle, Client) {
        let mut cfg = DaemonConfig::with_data_dir(self.dir.join("h"));
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.chordinator = chordinator;
        cfg.checkpoint_interval = Duration::from_millis(200);
        cfg.claude_binary = Some(self.dir.join("no-claude-here"));
        cfg.extra_backends = vec![Backend::Agent(Arc::new(Ext(w.clone()))), Backend::Chat(Arc::new(RefusingChat(w.clone())))];
        let d = Daemon::start(cfg).await.expect("daemon starts");
        let c = Client::connect(d.socket_path(), "watch-test").await.expect("client connects");
        c.call(Request::Subscribe { category: None }).await.unwrap();
        (d, c)
    }

    async fn category(&self, c: &Client) -> CategoryId {
        match c.call(Request::CreateCategory { name: "demo".into(), root: self.project.clone() }).await.unwrap() {
            Response::Category(cat) => cat.id,
            other => panic!("{other:?}"),
        }
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
}

async fn spawn(c: &Client, category: CategoryId, name: &str) -> AgentInfo { spawn_on(c, category, name, "ext", "ext").await }

async fn spawn_on(c: &Client, category: CategoryId, name: &str, provider: &str, model: &str) -> AgentInfo {
    let spec = AgentSpec {
        name: name.into(),
        provider: ProviderId::Custom(provider.into()),
        model: model.into(),
        system_prompt: None,
        permission_mode: PermissionMode::WorkspaceWrite,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    match c.call(Request::SpawnAgent { category, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() {
        Response::Agent(a) => a,
        other => panic!("{other:?}"),
    }
}

async fn agents(c: &Client) -> Vec<AgentInfo> {
    match c.call(Request::ListAgents { category: None }).await.unwrap() {
        Response::Agents(list) => list,
        other => panic!("{other:?}"),
    }
}

async fn coordinator(c: &Client, cat: CategoryId) -> AgentInfo {
    let end = Instant::now() + WAIT;
    loop {
        if let Some(a) = agents(c).await.into_iter().find(|a| a.category == cat && a.spec.name == "chordinator") {
            return a;
        }
        assert!(Instant::now() < end, "no @chordinator");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn history(c: &Client, room: Room) -> Vec<Message> {
    match c.call(Request::History { room, before: None, limit: 500 }).await.unwrap() {
        Response::Messages(m) => m,
        other => panic!("{other:?}"),
    }
}

fn notices(msgs: &[Message]) -> Vec<String> { msgs.iter().filter(|m| m.author == Author::System).map(|m| m.text()).collect() }

async fn wait_room(c: &Client, room: Room, what: &str, f: impl Fn(&[Message]) -> bool) -> Vec<Message> {
    let end = Instant::now() + WAIT;
    loop {
        let msgs = history(c, room).await;
        if f(&msgs) {
            return msgs;
        }
        if Instant::now() > end {
            let seen: Vec<(String, String)> = msgs.iter().map(|m| (format!("{:?}", m.author), m.text())).collect();
            panic!("timed out waiting for {what}: {seen:#?}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn list(c: &Client, agent: AgentId) -> Vec<Watch> {
    match c.call(Request::WatchList { category: None, agent: Some(agent.into()) }).await.unwrap() {
        Response::Watches(w) => w,
        other => panic!("{other:?}"),
    }
}

async fn goal_of(c: &Client, agent: AgentId) -> Watch { list(c, agent).await.into_iter().find(|w| w.kind == WatchKind::Goal).expect("a goal") }

async fn set_goal(c: &Client, agent: AgentId, goal: &str) -> Watch {
    match c.call(Request::GoalSet { agent: agent.into(), text: goal.into(), until: None }).await.unwrap() {
        Response::Watch(w) => w,
        other => panic!("{other:?}"),
    }
}

/// Wait until the worker was sent `n` messages.
async fn wait_sent(w: &Worker, n: usize, what: &str) {
    let end = Instant::now() + WAIT;
    while w.count() < n {
        assert!(Instant::now() < end, "timed out waiting for {what}: sent {:#?}", w.sent());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Wait until the agent is idle with nothing queued, and the evaluator saw it.
async fn wait_idle(c: &Client, agent: AgentId) {
    let end = Instant::now() + WAIT;
    loop {
        let a = agents(c).await.into_iter().find(|a| a.id == agent).expect("listed");
        if matches!(a.state, AgentState::Idle) {
            break;
        }
        assert!(Instant::now() < end, "{agent:?} never went idle: {:?}", a.state);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
}

/// The cooldown is over: move the clock a minute on and run the evaluator. True if a new message reached the worker.
async fn next_minute(d: &DaemonHandle, c: &Client, w: &Worker, agent: AgentId) -> bool {
    wait_idle(c, agent).await;
    let before = w.count();
    clock::advance_clock(d, MIN + 1_000);
    watches::tick(d).await;
    let end = Instant::now() + Duration::from_secs(2);
    while Instant::now() < end {
        if w.count() > before {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

async fn tool(c: &Client, agent: AgentId, name: &str, input: serde_json::Value) -> String {
    match c.call(Request::InvokeTool { agent, name: name.into(), input }).await {
        Ok(Response::ToolOutput(o)) if o.is_error => format!("error: {}", o.output),
        Ok(Response::ToolOutput(o)) => o.output,
        Ok(other) => format!("{other:?}"),
        Err(e) => panic!("{name}: {e}"),
    }
}

/// Every kind of agent (`custom:ext` runs a CLI like Claude Code, `custom:chat` the chat loop) takes the next message
/// after a failed turn, of the owner or of another agent. The cause is still there: it fails again and says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_agent_takes_the_next_message_whatever_runs_it() {
    for provider in ["ext", "chat"] {
        let env = TestEnv::new();
        let w = Worker::default();
        let (daemon, c) = env.start(&w, false).await;
        let cat = env.category(&c).await;
        let (a, b) = (spawn_on(&c, cat, "wobbly", provider, provider).await, spawn_on(&c, cat, "friend", "chat", "chat").await);
        let failures = |msgs: &[Message]| msgs.iter().filter(|m| m.author == Author::Agent(a.id) && matches!(m.status, MessageStatus::Failed { .. })).count();
        *w.fail.lock() = Some("the model is overloaded with rubbish".into());
        for n in 1..=2 {
            c.call(Request::PostMessage { room: a.room, text: format!("try {n}"), attachments: vec![] }).await.unwrap();
            let said = wait_room(&c, a.room, "the failure", |m| failures(m) == n).await;
            assert_eq!(notices(&said), Vec::<String>::new(), "{provider}");
        }
        *w.fail.lock() = None;
        tool(&c, b.id, "post_message", serde_json::json!({ "channel": "wobbly", "text": "Are you back?" })).await;
        wait_room(&c, a.room, "the answer to the other agent", |m| m.last().is_some_and(|m| m.author == Author::Agent(a.id) && m.text() == "ok")).await;
        assert!(w.sent().last().unwrap().contains("Are you back?"), "{provider}: {:?}", w.sent());
        daemon.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_goal_nudges_its_idle_agent_until_goal_done() {
    let env = TestEnv::new();
    let w = Worker::default();
    let (d, c) = env.start(&w, true).await;
    let cat = env.category(&c).await;
    let ch = coordinator(&c, cat).await;
    let kit = spawn(&c, cat, "kitsune").await;

    let goal = set_goal(&c, kit.id, "the rig moves at 60 fps").await;
    assert_eq!((goal.kind, goal.state.clone()), (WatchKind::Goal, WatchState::Active));
    wait_sent(&w, 1, "the goal").await;
    assert!(w.sent()[0].ends_with(&text::goal_set("the rig moves at 60 fps")), "{:#?}", w.sent());
    // Idle before the goal is met: a nudge within seconds, from @chordinator, in the worker's room.
    let t = Instant::now();
    wait_sent(&w, 2, "the first nudge").await;
    assert!(t.elapsed() < Duration::from_secs(6), "took {:?}", t.elapsed());
    assert!(w.sent()[1].ends_with(&text::idle("the rig moves at 60 fps")), "{:#?}", w.sent());
    let msgs = history(&c, kit.room).await;
    let nudge = msgs.iter().find(|m| m.text() == text::idle("the rig moves at 60 fps")).expect("the nudge is in the room");
    assert_eq!(nudge.author, Author::Agent(ch.id));
    // Not again within the cooldown.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(w.count(), 2, "{:#?}", w.sent());

    // A step finished: "Step done" at the next idle moment.
    wait_idle(&c, kit.id).await;
    tool(&c, kit.id, "post_message", json!({"text": "**Task finished.** the face layers"})).await;
    assert!(next_minute(&d, &c, &w, kit.id).await, "a nudge after the cooldown");
    assert!(w.sent().last().unwrap().ends_with(&text::step_done("the rig moves at 60 fps")), "{:#?}", w.sent());

    // goal_done closes it; no more nudges.
    let r = tool(&c, kit.id, "goal_done", json!({"evidence": "the profiler shows 61 fps"})).await;
    assert!(!r.to_lowercase().contains("error"), "{r}");
    let g = goal_of(&c, kit.id).await;
    assert!(matches!(&g.state, WatchState::Met { evidence } if evidence.contains("61 fps")), "{:?}", g.state);
    wait_room(&c, kit.room, "the goal-met post", |m| m.iter().any(|m| m.author == Author::Agent(kit.id) && m.text().starts_with("**Goal met.**"))).await;
    let n = w.count();
    assert!(!next_minute(&d, &c, &w, kit.id).await, "a met goal does not nudge: {:#?}", w.sent());
    assert_eq!(w.count(), n);
    drop(c);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_progress_tells_the_coordinator_after_3_nudges_and_pauses_after_6() {
    let env = TestEnv::new();
    let w = Worker::default();
    let (d, c) = env.start(&w, true).await;
    let cat = env.category(&c).await;
    let ch = coordinator(&c, cat).await;
    let kit = spawn(&c, cat, "kitsune").await;
    set_goal(&c, kit.id, "ship the rig").await;
    wait_sent(&w, 2, "the first nudge").await;
    let mut nudges = 1;
    for _ in 0..10 {
        if !next_minute(&d, &c, &w, kit.id).await {
            break;
        }
        nudges += 1;
    }
    assert_eq!(nudges, 6, "six nudges without progress, then the pause: {:#?}", w.sent());
    let g = goal_of(&c, kit.id).await;
    assert_eq!(g.state, WatchState::Paused { why: text::no_progress_why(6) });
    // The owner is told in the agent's room.
    wait_room(&c, kit.room, "the owner's notice", |m| notices(m).contains(&text::paused_no_progress("kitsune", 6))).await;
    // The coordinator got one digest with the third-nudge line (merged with the pause line or not).
    clock::advance_clock(&d, MIN);
    watches::tick(&d).await;
    let msgs = wait_room(&c, ch.room, "the digest", |m| notices(m).iter().any(|t| t.contains("made no progress after 3 nudges"))).await;
    let digests: Vec<String> = notices(&msgs).into_iter().filter(|t| t.starts_with("Since ")).collect();
    assert!(digests.iter().all(|t| t.contains("@kitsune")), "{digests:#?}");
    // Resumed by the owner: it starts again with no stalls.
    let g = match c.call(Request::WatchResume { id: g.id }).await.unwrap() {
        Response::Watch(g) => g,
        other => panic!("{other:?}"),
    };
    assert_eq!((g.state, g.stalls), (WatchState::Active, 0));
    drop(c);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn twenty_nudges_an_hour_then_the_watches_pause_until_the_hour_is_over() {
    let env = TestEnv::new();
    let w = Worker::default();
    w.long_replies();
    let (d, c) = env.start(&w, false).await;
    let cat = env.category(&c).await;
    let kit = spawn(&c, cat, "kitsune").await;
    set_goal(&c, kit.id, "ship the rig").await;
    wait_sent(&w, 2, "the first nudge").await;
    let mut nudges = 1;
    for _ in 0..25 {
        if !next_minute(&d, &c, &w, kit.id).await {
            break;
        }
        nudges += 1;
    }
    assert_eq!(nudges, 20, "progress every time, so only the cap stops it: {:?}", goal_of(&c, kit.id).await.state);
    let g = goal_of(&c, kit.id).await;
    assert!(matches!(&g.state, WatchState::Paused { why } if why.contains("20 nudges")), "{:?}", g.state);
    wait_room(&c, kit.room, "the cap notice", |m| notices(m).contains(&text::capped("kitsune"))).await;
    // An hour later it runs again.
    clock::advance_clock(&d, 60 * MIN);
    watches::tick(&d).await;
    assert_eq!(goal_of(&c, kit.id).await.state, WatchState::Active);
    drop(c);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pending_card_gets_the_waiting_text_once() {
    let env = TestEnv::new();
    let w = Worker::default();
    let (d, c) = env.start(&w, false).await;
    let cat = env.category(&c).await;
    let kit = spawn(&c, cat, "kitsune").await;
    let r = tool(&c, kit.id, "submit_plan", json!({"goal": "Redo the face cuts", "steps": [{"what": "cut the layers again"}]})).await;
    assert!(r.contains("HELD"), "{r}");
    set_goal(&c, kit.id, "ship the rig").await;
    wait_sent(&w, 2, "the waiting text").await;
    assert!(w.sent()[1].contains("You are still waiting for the owner on: *Plan: Redo the face cuts*"), "{:#?}", w.sent());
    // More idle moments: nothing more while the same card waits.
    for _ in 0..3 {
        assert!(!next_minute(&d, &c, &w, kit.id).await, "{:#?}", w.sent());
    }
    c.call(Request::SendMessage { room: kit.room, text: "how is it going?".into() }).await.unwrap();
    wait_sent(&w, 3, "the owner's message").await;
    assert!(!next_minute(&d, &c, &w, kit.id).await, "{:#?}", w.sent());
    assert_eq!(w.sent().iter().filter(|s| s.contains("You are still waiting")).count(), 1);
    drop(c);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_timed_nudge_checks_in_every_10_minutes_until_turned_off() {
    let env = TestEnv::new();
    let w = Worker::default();
    let (d, c) = env.start(&w, false).await;
    let cat = env.category(&c).await;
    let kit = spawn(&c, cat, "kitsune").await;
    // Too often and one-time timetables are refused.
    assert!(c.call(Request::NudgeSet { agent: kit.id.into(), every: Some("every 2 minutes".into()), message: None }).await.is_err());
    let n = match c.call(Request::NudgeSet { agent: kit.id.into(), every: None, message: Some("Status?".into()) }).await.unwrap() {
        Response::Watch(n) => n,
        other => panic!("{other:?}"),
    };
    assert_eq!(n.kind, WatchKind::Nudge);
    watches::tick(&d).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(w.count(), 0, "not before its time");
    clock::advance_clock(&d, 10 * MIN + 1_000);
    watches::tick(&d).await;
    wait_sent(&w, 1, "the check-in").await;
    assert!(w.sent()[0].ends_with("\nStatus?"), "{:#?}", w.sent());
    clock::advance_clock(&d, 5 * MIN);
    watches::tick(&d).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(w.count(), 1, "five minutes is too early");
    clock::advance_clock(&d, 5 * MIN + 1_000);
    watches::tick(&d).await;
    wait_sent(&w, 2, "the second check-in").await;
    c.call(Request::NudgeOff { agent: kit.id.into() }).await.unwrap();
    assert!(list(&c, kit.id).await.is_empty());
    clock::advance_clock(&d, 11 * MIN);
    watches::tick(&d).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(w.count(), 2);
    drop(c);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn out_of_credit_parks_the_goal_without_repeating() {
    let env = TestEnv::new();
    let w = Worker::default();
    let (d, c) = env.start(&w, false).await;
    let cat = env.category(&c).await;
    let kit = spawn(&c, cat, "kitsune").await;
    set_goal(&c, kit.id, "ship the rig").await;
    wait_sent(&w, 2, "the first nudge").await;
    wait_idle(&c, kit.id).await;
    let until = clock::now(&d) + 5 * 60 * 60_000;
    clock::limit_reached(&d, kit.id, Some(until), Some("5-hour"), HoldReason::LimitReached).await;
    let end = Instant::now() + WAIT;
    while !matches!(goal_of(&c, kit.id).await.state, WatchState::Paused { .. }) {
        assert!(Instant::now() < end, "the goal never paused");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let n = w.count();
    for _ in 0..3 {
        clock::advance_clock(&d, MIN + 1_000);
        watches::tick(&d).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(w.count(), n, "a held agent is not nudged: {:#?}", w.sent());
    let msgs = history(&c, kit.room).await;
    let stopped: Vec<String> = notices(&msgs).into_iter().filter(|t| t.starts_with("@kitsune stopped: ")).collect();
    assert_eq!(stopped.len(), 1, "told once: {stopped:#?}");
    drop(c);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn watches_survive_a_restart_and_go_with_their_agent() {
    let env = TestEnv::new();
    let w = Worker::default();
    let (d, c) = env.start(&w, false).await;
    let cat = env.category(&c).await;
    let kit = spawn(&c, cat, "kitsune").await;
    let g = set_goal(&c, kit.id, "ship the rig").await;
    drop(c);
    d.shutdown().await;
    drop(d);

    let (d, c) = env.start(&w, false).await;
    let again = goal_of(&c, kit.id).await;
    assert_eq!((again.id, again.goal.as_deref()), (g.id, Some("ship the rig")));
    c.call(Request::RemoveAgent { id: kit.id }).await.unwrap();
    match c.call(Request::WatchList { category: Some(cat), agent: None }).await.unwrap() {
        Response::Watches(ws) => assert!(ws.is_empty(), "{ws:#?}"),
        other => panic!("{other:?}"),
    }
    drop(c);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn assigning_subscribes_the_coordinator_and_events_merge_into_one_digest() {
    let env = TestEnv::new();
    let w = Worker::default();
    let (d, c) = env.start(&w, true).await;
    let cat = env.category(&c).await;
    let ch = coordinator(&c, cat).await;
    let a = spawn(&c, cat, "layers").await;
    let b = spawn(&c, cat, "rigger").await;
    tool(&c, ch.id, "memory_search", json!({"queries": ["face layers", "rig"]})).await;
    for (agent, task) in [("layers", "cut the face layers"), ("rigger", "rig the face")] {
        let r = tool(&c, ch.id, "assign_task", json!({"agent": agent, "task": task, "memory": []})).await;
        assert!(r.contains("You are told when it finishes or gets stuck"), "{r}");
    }
    let subs = list(&c, a.id).await;
    assert!(!subs.is_empty() && subs.iter().all(|s| s.kind == WatchKind::Subscription && matches!(s.tied_to, Some(WatchTie::Task { .. }))), "{subs:#?}");
    // The coordinator sees them in its list, in plain English.
    let listed = tool(&c, ch.id, "watch_list", json!({})).await;
    assert!(listed.contains("@layers") && listed.contains("@rigger"), "{listed}");

    wait_idle(&c, a.id).await;
    wait_idle(&c, b.id).await;
    tool(&c, a.id, "post_message", json!({"text": "**Task finished.** face layers cut"})).await;
    tool(&c, b.id, "post_message", json!({"text": "**Task finished.** face rigged"})).await;
    // Finishing ends the task's subscriptions.
    let end = Instant::now() + WAIT;
    while !list(&c, a.id).await.is_empty() || !list(&c, b.id).await.is_empty() {
        assert!(Instant::now() < end, "the task subscriptions never ended: {:#?}", list(&c, a.id).await);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let before = notices(&history(&c, ch.room).await).into_iter().filter(|t| t.starts_with("Since ")).count();
    assert_eq!(before, 0, "the digest waits for its window");
    clock::advance_clock(&d, 21_000);
    watches::tick(&d).await;
    let msgs = wait_room(&c, ch.room, "the digest", |m| notices(m).iter().any(|t| t.starts_with("Since "))).await;
    let digests: Vec<String> = notices(&msgs).into_iter().filter(|t| t.starts_with("Since ")).collect();
    assert_eq!(digests.len(), 1, "{digests:#?}");
    assert!(digests[0].contains("@layers") && digests[0].contains("@rigger") && digests[0].contains("; "), "{}", digests[0]);
    drop(c);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_refused_for_good_pauses_the_goal_until_the_agent_runs_again() {
    let env = TestEnv::new();
    let w = Worker::default();
    let (d, c) = env.start(&w, false).await;
    let cat = env.category(&c).await;
    let kit = spawn(&c, cat, "kitsune").await;
    *w.fail.lock() = Some("http 403: OpenRouter has restricted this account from closed-weight models".into());
    set_goal(&c, kit.id, "ship the rig").await;
    let end = Instant::now() + WAIT;
    while !matches!(goal_of(&c, kit.id).await.state, WatchState::Paused { .. }) {
        assert!(Instant::now() < end, "the goal never paused: {:?}", goal_of(&c, kit.id).await.state);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // No nudges into the same refusal.
    let n = w.count();
    for _ in 0..3 {
        clock::advance_clock(&d, MIN + 1_000);
        watches::tick(&d).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(w.count(), n, "a refused agent is not nudged: {:#?}", w.sent());
    // The owner fixed it (another model, a key) and turns it back on: the goal resumes.
    *w.fail.lock() = None;
    c.call(Request::AgentOn { agent: kit.id.into(), deliver: None }).await.unwrap();
    let end = Instant::now() + WAIT;
    while goal_of(&c, kit.id).await.state != WatchState::Active {
        assert!(Instant::now() < end, "the goal never resumed: {:?} agent {:?}", goal_of(&c, kit.id).await.state, agents(&c).await.iter().find(|a| a.id == kit.id).map(|a| a.state.clone()));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(c);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_chat_agent_is_not_nudged_and_turning_it_back_on_resumes_the_goal() {
    let env = TestEnv::new();
    let w = Worker::default();
    let (d, c) = env.start(&w, false).await;
    let cat = env.category(&c).await;
    let model = match c.call(Request::ListModels { provider: Some(ProviderId::Custom("chat".into())) }).await {
        Ok(Response::Models(m)) => m.first().map(|m| m.id.clone()).unwrap_or_else(|| "mock-1".into()),
        _ => "mock-1".into(),
    };
    let kit = spawn_on(&c, cat, "kitsune", "chat", &model).await;
    *w.fail.lock() = Some("OpenRouter has restricted this account from closed-weight models".into());
    set_goal(&c, kit.id, "ship the rig").await;
    let end = Instant::now() + WAIT;
    while !matches!(goal_of(&c, kit.id).await.state, WatchState::Paused { .. }) {
        assert!(Instant::now() < end, "the goal never paused: {:?}", goal_of(&c, kit.id).await.state);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Failed, it is not nudged into the same refusal.
    let n = w.count();
    for _ in 0..3 {
        clock::advance_clock(&d, MIN + 1_000);
        watches::tick(&d).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(w.count(), n, "not nudged: {:#?}", w.sent());
    // The refusal is gone (another key, credit) and the owner turns it back on: the goal resumes.
    *w.fail.lock() = None;
    c.call(Request::AgentOn { agent: kit.id.into(), deliver: None }).await.unwrap();
    let end = Instant::now() + WAIT;
    while goal_of(&c, kit.id).await.state != WatchState::Active {
        assert!(Instant::now() < end, "the goal never resumed: {:?}", goal_of(&c, kit.id).await.state);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(c);
    d.shutdown().await;
}
