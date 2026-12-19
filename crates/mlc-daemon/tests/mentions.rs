//! Mentions, the routing rule and the built-in Chordinator, end to end
//! (docs/specs/agentic-ui.md, Parts 2–3): `@name` routing (one, several,
//! offline, unknown), unaddressed messages per `$MLC_HOME/routing.toml`, the
//! `@chordinator` every project has (on boot, after a restart, can't be turned
//! off), its hand-off (`assign_task`, only after `memory_search`), the
//! one-delivery-per-agent rule when a worker and the Chordinator are named
//! together, and the no-index guard on the Chordinator's path.
//!
//! Workers and the Chordinator use recording test backends so each test can
//! count exactly what every agent was sent.

use futures::stream::BoxStream;
use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_llm::*;
use mlc_protocol::lifecycle::{CHORDINATOR, DEFAULT_PROVIDER_SETTING, Lifecycle};
use mlc_protocol::mention::{MentionOutcome, PostResult};
use mlc_protocol::routing::RouteOutcome;
use mlc_protocol::*;
use serde_json::json;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::broadcast;

const WAIT: Duration = Duration::from_secs(30);

/// One MLC_HOME per test binary; each test gets its own data dir + socket in it.
fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcment").tempdir().unwrap().keep();
        // SAFETY: set once, before any daemon starts, in this test binary only.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
        dir.canonicalize().unwrap()
    })
}

/// A test provider that records every request. It plays queued scripts in
/// order, then echoes the last user text.
struct Recorder {
    provider: ProviderId,
    scripts: Mutex<VecDeque<Vec<ChatEvent>>>,
    requests: Mutex<Vec<ChatRequest>>,
    /// The request with this number (1-based) waits for the gate first.
    hold: Mutex<Option<(usize, Arc<tokio::sync::Notify>)>>,
    /// The next this many requests fail (HTTP 400).
    fail: Mutex<u32>,
}

impl Recorder {
    fn new(name: &str) -> Arc<Self> {
        Arc::new(Self {
            provider: ProviderId::Custom(name.into()),
            scripts: Mutex::new(VecDeque::new()),
            requests: Mutex::new(Vec::new()),
            hold: Mutex::new(None),
            fail: Mutex::new(0),
        })
    }
    /// Request number `n` (1-based) waits until the returned gate is opened
    /// (a slow model: the agent stays busy meanwhile).
    fn hold_request(&self, n: usize) -> Arc<tokio::sync::Notify> {
        let gate = Arc::new(tokio::sync::Notify::new());
        *self.hold.lock().unwrap() = Some((n, gate.clone()));
        gate
    }
    fn fail_next(&self, n: u32) { *self.fail.lock().unwrap() = n; }
    fn backend(self: &Arc<Self>) -> Backend { Backend::Chat(self.clone()) }
    fn script(&self, s: Vec<ChatEvent>) { self.scripts.lock().unwrap().push_back(s); }
    fn requests(&self) -> Vec<ChatRequest> { self.requests.lock().unwrap().clone() }
    /// Last user text of each request.
    fn inputs(&self) -> Vec<String> { self.requests().iter().map(last_user_text).collect() }
}

fn last_user_text(req: &ChatRequest) -> String {
    req.turns
        .iter()
        .rev()
        .find(|t| t.role == Role::User)
        .map(|t| {
            t.content
                .iter()
                .filter_map(|c| match c {
                    Content::Text { text } => Some(text.clone()),
                    Content::ToolResult { output, .. } => Some(output.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

#[async_trait::async_trait]
impl ChatBackend for Recorder {
    fn provider(&self) -> ProviderId { self.provider.clone() }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> {
        Ok(vec![ModelInfo { provider: self.provider.clone(), id: "mock".into(), display_name: "Mock".into(), context_window: 128_000, supports_reasoning: false, caps: Default::default() }])
    }
    async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
        let n = {
            let mut r = self.requests.lock().unwrap();
            r.push(req.clone());
            r.len()
        };
        {
            let mut fail = self.fail.lock().unwrap();
            if *fail > 0 {
                *fail -= 1;
                return Err(LlmError::Http { status: 400, body: "bad request".into() });
            }
        }
        let gate = {
            let mut hold = self.hold.lock().unwrap();
            match hold.take() {
                Some((at, gate)) if at == n => Some(gate),
                other => {
                    *hold = other;
                    None
                }
            }
        };
        if let Some(gate) = gate {
            gate.notified().await;
        }
        let events = self.scripts.lock().unwrap().pop_front().unwrap_or_else(|| {
            vec![ChatEvent::TextDelta { text: format!("echo: {}", last_user_text(&req)) }, ChatEvent::Done { stop: StopReason::EndTurn }]
        });
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

fn tool_call(id: &str, name: &str, args: serde_json::Value) -> Vec<ChatEvent> {
    vec![ChatEvent::ToolCall { call_id: id.into(), name: name.into(), arguments: args.to_string() }, ChatEvent::Done { stop: StopReason::ToolUse }]
}

fn say(text: &str) -> Vec<ChatEvent> { vec![ChatEvent::TextDelta { text: text.into() }, ChatEvent::Done { stop: StopReason::EndTurn }] }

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

    fn data_dir(&self) -> PathBuf { self.dir.join("h") }

    async fn start(&self, extra: Vec<Backend>) -> (DaemonHandle, Client) { self.start_with(extra, true).await }

    async fn start_with(&self, extra: Vec<Backend>, chordinator: bool) -> (DaemonHandle, Client) {
        let mut cfg = DaemonConfig::with_data_dir(self.data_dir());
        cfg.chordinator = chordinator;
        cfg.extra_backends = extra;
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.claude_binary = Some(self.dir.join("no-claude-here"));
        let d = Daemon::start(cfg).await.expect("daemon starts");
        let c = Client::connect(d.socket_path(), "mentions").await.expect("client connects");
        c.call(Request::Subscribe { category: None }).await.unwrap();
        (d, c)
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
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

/// Wait until nothing more happens for a moment (no late extra deliveries).
async fn settle() { tokio::time::sleep(Duration::from_millis(300)).await; }

/// Poll until `f` holds.
async fn until(what: &str, f: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while !f() {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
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

async fn agents(c: &Client, cat: CategoryId) -> Vec<AgentInfo> {
    match c.call(Request::ListAgents { category: Some(cat) }).await.unwrap() {
        Response::Agents(a) => a,
        other => panic!("{other:?}"),
    }
}

async fn status(c: &Client, cat: CategoryId) -> Vec<lifecycle::AgentStatusEntry> {
    match c.call(Request::AgentStatus { category: Some(cat) }).await.unwrap() {
        Response::AgentStatuses(v) => v,
        other => panic!("{other:?}"),
    }
}

fn chordinator(list: &[AgentInfo]) -> AgentInfo {
    let found: Vec<&AgentInfo> = list.iter().filter(|a| a.spec.name == CHORDINATOR).collect();
    assert_eq!(found.len(), 1, "exactly one @chordinator: {list:#?}");
    found[0].clone()
}

async fn general(c: &Client, cat: CategoryId) -> Room {
    match c.call(Request::ListChannels { category: cat }).await.unwrap() {
        Response::Channels(chs) => Room::channel(chs.iter().find(|c| c.name == "general").expect("#general").id),
        other => panic!("{other:?}"),
    }
}

async fn post(c: &Client, room: Room, text: &str) -> PostResult {
    match c.call(Request::PostMessage { room, text: text.into(), attachments: vec![] }).await.unwrap() {
        Response::Posted(p) => p,
        other => panic!("{other:?}"),
    }
}

async fn on(c: &Client, agent: AgentId, deliver: Option<MessageId>) -> lifecycle::AgentSwitch {
    match c.call(Request::AgentOn { agent: AgentRef::Id { id: agent }, deliver }).await.unwrap() {
        Response::AgentSwitched(s) => s,
        other => panic!("{other:?}"),
    }
}

async fn off(c: &Client, agent: AgentRef) -> lifecycle::AgentSwitch {
    match c.call(Request::AgentOff { agent, confirm_busy: true }).await.unwrap() {
        Response::AgentSwitched(s) => s,
        other => panic!("{other:?}"),
    }
}

async fn history(c: &Client, room: Room) -> Vec<Message> {
    match c.call(Request::History { room, before: None, limit: 200 }).await.unwrap() {
        Response::Messages(m) => m,
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_project_has_a_chordinator_that_cannot_be_turned_off() {
    let env = TestEnv::new();
    let (daemon, c) = env.start(vec![]).await;
    // Defaults are written on start.
    let routing = env.data_dir().join("routing.toml");
    let prompt = env.data_dir().join("agents/chordinator.md");
    assert!(std::fs::read_to_string(&routing).unwrap().contains("to_chordinator = true"));
    assert!(std::fs::read_to_string(&prompt).unwrap().contains("assign_task"));

    let cat = create_category(&c, &env).await;
    let list = agents(&c, cat.id).await;
    let ch = chordinator(&list);
    assert_eq!(ch.spec.provider, ProviderId::Custom("mock".into()), "no account, no claude: the mock provider");
    assert_eq!(ch.spec.permission_mode, PermissionMode::ReadOnly);
    let Response::Channels(chs) = c.call(Request::ListChannels { category: cat.id }).await.unwrap() else { panic!() };
    assert!(chs.iter().any(|c| c.name == "chordinator" && Room::channel(c.id) == ch.room), "{chs:#?}");
    let st = status(&c, cat.id).await;
    let row = st.iter().find(|r| r.agent.id == ch.id).unwrap();
    assert!(row.builtin && row.lifecycle == Lifecycle::OnlineIdle, "{row:?}");

    // It can't be turned off, by id or by name; nobody else can take the name.
    for r in [AgentRef::Id { id: ch.id }, AgentRef::Name { category: cat.id, name: "@Chordinator".into() }] {
        let sw = off(&c, r).await;
        let lifecycle::SwitchOutcome::Refused { reason } = &sw.outcome else { panic!("{sw:?}") };
        assert!(reason.contains("can't be turned off"), "{reason}");
    }
    let err = c
        .call(Request::SpawnAgent { category: cat.id, spec: spec("Chordinator", "custom:mock"), placement: AgentPlacement::NewChannel, initial_prompt: None })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("built in"), "{err}");
    // Its channel can't be deleted (that would remove it until the next start).
    let err = c.call(Request::DeleteChannel { id: ch.room.channel }).await.unwrap_err();
    assert!(err.to_string().contains("can't be deleted"), "{err}");
    assert_eq!(chordinator(&agents(&c, cat.id).await).id, ch.id);
    // Mention autocomplete lists it whatever is typed.
    let st = status(&c, cat.id).await;
    let hits = mention::suggest(&st, "zz");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].agent.id, ch.id);

    // Owner edits survive a restart; the project still has exactly one, online.
    std::fs::write(&routing, "[requests]\nto_chordinator = false\n").unwrap();
    std::fs::write(&prompt, "You are my coordinator.\n").unwrap();
    daemon.shutdown().await;
    drop(c);
    let (daemon, c) = env.start(vec![]).await;
    assert_eq!(std::fs::read_to_string(&routing).unwrap(), "[requests]\nto_chordinator = false\n");
    assert_eq!(std::fs::read_to_string(&prompt).unwrap(), "You are my coordinator.\n");
    let again = chordinator(&agents(&c, cat.id).await);
    assert_eq!(again.id, ch.id);
    let st = status(&c, cat.id).await;
    assert_eq!(st.iter().find(|r| r.agent.id == ch.id).unwrap().lifecycle, Lifecycle::OnlineIdle);
    // With to_chordinator = false a request stays chat.
    let g = general(&c, cat.id).await;
    assert_eq!(post(&c, g, "fix the login bug").await.route, RouteOutcome::Chat);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mentions_reach_each_named_agent_once() {
    let env = TestEnv::new();
    let (alice_b, bob_b) = (Recorder::new("alice"), Recorder::new("bob"));
    let (daemon, c) = env.start(vec![alice_b.backend(), bob_b.backend()]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let alice = spawn(&c, cat.id, spec("Alice", "custom:alice")).await;
    let bob = spawn(&c, cat.id, spec("bob", "custom:bob")).await;
    let g = general(&c, cat.id).await;

    // One mention.
    let p = post(&c, g, "@alice what does answer() return?").await;
    assert_eq!(p.route, RouteOutcome::Addressed);
    assert_eq!(p.mentions, [MentionOutcome::Routed { agent: alice.id, name: "Alice".into() }]);
    wait_for(&mut events, "alice answers", turn_end(alice.room)).await;
    let inputs = alice_b.inputs();
    assert_eq!(inputs.len(), 1);
    assert!(inputs[0].contains("The person mentioned you in #general") && inputs[0].ends_with("what does answer() return?"), "{}", inputs[0]);
    assert!(!inputs[0].contains("@alice"));

    // Several mentions (one of them twice): each gets it once.
    let p = post(&c, g, "@alice @bob @Alice compare notes on the pager").await;
    assert_eq!(p.mentions.len(), 2, "one outcome per name: {:?}", p.mentions);
    assert!(p.mentions.iter().all(|m| matches!(m, MentionOutcome::Routed { .. })), "{:?}", p.mentions);
    wait_for(&mut events, "bob answers", turn_end(bob.room)).await;
    settle().await;
    assert_eq!(alice_b.requests().len(), 2);
    assert_eq!(bob_b.requests().len(), 1);
    assert!(bob_b.inputs()[0].contains("Also mentioned: @alice."), "{}", bob_b.inputs()[0]);

    // Unknown: an inline error, the message stays.
    let p = post(&c, g, "@nobody please help").await;
    let [MentionOutcome::Unknown { name, error }] = p.mentions.as_slice() else { panic!("{:?}", p.mentions) };
    assert_eq!(name, "nobody");
    assert!(error.contains("No agent called @nobody"), "{error}");
    assert!(history(&c, g).await.iter().any(|m| m.id == p.message.id));

    // Offline: not delivered, message kept, "Bring online" delivers it once.
    off(&c, AgentRef::Id { id: bob.id }).await;
    let p = post(&c, g, "@bob are you there?").await;
    let [MentionOutcome::Offline { agent, lifecycle, .. }] = p.mentions.as_slice() else { panic!("{:?}", p.mentions) };
    assert_eq!((*agent, *lifecycle), (bob.id, Lifecycle::Offline));
    assert!(history(&c, g).await.iter().any(|m| m.id == p.message.id));
    settle().await;
    assert_eq!(bob_b.requests().len(), 1, "an offline agent gets nothing");
    on(&c, bob.id, Some(p.message.id)).await;
    wait_for(&mut events, "bob answers after Bring online", turn_end(bob.room)).await;
    assert!(bob_b.inputs()[1].ends_with("are you there?"), "{:?}", bob_b.inputs());
    // Asking again (already online) does not deliver it a second time.
    on(&c, bob.id, Some(p.message.id)).await;
    settle().await;
    assert_eq!(bob_b.requests().len(), 2);

    // The old SendMessage path also routes mentions, and says what reached nobody.
    off(&c, AgentRef::Id { id: bob.id }).await;
    c.call(Request::SendMessage { room: g, text: "@bob ping".into() }).await.unwrap();
    let notice = wait_for(&mut events, "offline notice", |e| matches!(e, Event::MessageCreated(m) if m.author == Author::System && m.room == g)).await;
    let Event::MessageCreated(m) = notice else { unreachable!() };
    assert!(m.text().contains("bob is offline and did not get this message"), "{}", m.text());

    // A fired agent cannot be brought online (`/agent on` is refused): the notice says how to take it back.
    c.call(Request::FireAgent { agent: bob.id, reason: None }).await.unwrap();
    c.call(Request::SendMessage { room: g, text: "@bob ping again".into() }).await.unwrap();
    let notice = wait_for(&mut events, "let-go notice", |e| {
        matches!(e, Event::MessageCreated(m) if m.author == Author::System && m.room == g && m.text().contains("did not get this message") && !m.text().contains("offline"))
    })
    .await;
    let Event::MessageCreated(m) = notice else { unreachable!() };
    assert!(m.text().contains("bob was let go") && m.text().contains("mlc agent rehire @bob"), "{}", m.text());
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unaddressed_messages_follow_routing_toml() {
    let env = TestEnv::new();
    let alice_b = Recorder::new("alice");
    let (daemon, c) = env.start(vec![alice_b.backend()]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let ch = chordinator(&agents(&c, cat.id).await);
    let alice = spawn(&c, cat.id, spec("alice", "custom:alice")).await;
    let g = general(&c, cat.id).await;

    // A request → the Chordinator (mock echo, answering in its own room).
    let p = post(&c, g, "Please fix the flaky parser test").await;
    assert_eq!(p.route, RouteOutcome::Chordinator { agent: ch.id });
    assert!(p.mentions.is_empty());
    wait_for(&mut events, "chordinator answers", turn_end(ch.room)).await;
    // Plain chat stays chat.
    assert_eq!(post(&c, g, "nice weather today").await.route, RouteOutcome::Chat);
    assert_eq!(post(&c, g, "what does the parser do?").await.route, RouteOutcome::Chat);
    // In an agent's own room, it gets everything.
    assert_eq!(post(&c, alice.room, "nice weather today").await.route, RouteOutcome::DefaultAgent { agent: alice.id, name: "alice".into() });
    wait_for(&mut events, "alice answers", turn_end(alice.room)).await;

    // A default agent for #general, read on the next message (no restart).
    let routing = env.data_dir().join("routing.toml");
    std::fs::write(&routing, "[[default_agent]]\nchannel = \"#general\"\nagent = \"@alice\"\n").unwrap();
    assert_eq!(post(&c, g, "nice weather today").await.route, RouteOutcome::DefaultAgent { agent: alice.id, name: "alice".into() });
    wait_for(&mut events, "alice answers in her room", turn_end(alice.room)).await;
    assert!(alice_b.inputs()[1].contains("routing rule sent it to you"), "{}", alice_b.inputs()[1]);
    // Offline default agent: shown, not delivered.
    off(&c, AgentRef::Id { id: alice.id }).await;
    let RouteOutcome::Unavailable { reason } = post(&c, g, "fix it").await.route else { panic!() };
    assert!(reason.contains("alice is offline"), "{reason}");
    // A broken file: said, and messages stay chat.
    std::fs::write(&routing, "[[default_agent]\n").unwrap();
    let RouteOutcome::Unavailable { reason } = post(&c, g, "fix it").await.route else { panic!() };
    assert!(reason.contains("routing.toml"), "{reason}");
    settle().await;
    assert_eq!(alice_b.requests().len(), 2);
    daemon.shutdown().await;
}

/// The scripted Chordinator: `custom:coord`, made the default provider
/// before the project exists.
async fn with_coordinator(c: &Client) {
    c.call(Request::SetSetting { key: DEFAULT_PROVIDER_SETTING.into(), value: json!("custom:coord") }).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_and_the_chordinator_named_together_never_double_dispatch() {
    let env = TestEnv::new();
    let (alice_b, coord) = (Recorder::new("alice"), Recorder::new("coord"));
    let (daemon, c) = env.start(vec![alice_b.backend(), coord.backend()]).await;
    let mut events = c.events();
    with_coordinator(&c).await;
    let cat = create_category(&c, &env).await;
    let ch = chordinator(&agents(&c, cat.id).await);
    assert_eq!(ch.spec.provider, ProviderId::Custom("coord".into()));
    let alice = spawn(&c, cat.id, spec("alice", "custom:alice")).await;
    let g = general(&c, cat.id).await;

    // The Chordinator tries to hand the message to alice anyway.
    coord.script(tool_call("c1", "memory_search", json!({ "queries": ["parser"] })));
    coord.script(tool_call("c2", "assign_task", json!({ "agent": "@alice", "task": "Fix the parser.", "memory": [] })));
    coord.script(say("alice has it."));
    let p = post(&c, g, "@chordinator @alice fix the parser").await;
    assert_eq!(p.mentions.len(), 2);
    // Both turns run concurrently and may end in either order: wait for both at once.
    let (mut ch_end, mut alice_end) = (turn_end(ch.room), turn_end(alice.room));
    let (mut ch_done, mut alice_done) = (false, false);
    wait_for(&mut events, "chordinator and alice done", |e| {
        ch_done |= ch_end(e);
        alice_done |= alice_end(e);
        ch_done && alice_done
    })
    .await;
    settle().await;

    // alice: exactly one delivery, as the addressee.
    let a = alice_b.inputs();
    assert_eq!(a.len(), 1, "{a:#?}");
    assert!(a[0].contains("The person mentioned you") && a[0].ends_with("fix the parser"), "{}", a[0]);
    // The Chordinator: told to coordinate only; its hand-off was refused.
    let r = coord.inputs();
    assert_eq!(r.len(), 3, "{r:#?}");
    assert!(r[0].contains("coordinate only") && r[0].contains("together with @alice"), "{}", r[0]);
    assert!(r[2].contains("already has this message"), "{}", r[2]);
    // No hand-off message in alice's room.
    assert!(history(&c, alice.room).await.iter().all(|m| m.author != Author::Agent(ch.id)));
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_chordinator_hands_over_only_after_searching_memory() {
    let env = TestEnv::new();
    let (alice_b, coord) = (Recorder::new("alice"), Recorder::new("coord"));
    let (daemon, c) = env.start(vec![alice_b.backend(), coord.backend()]).await;
    let mut events = c.events();
    with_coordinator(&c).await;
    let cat = create_category(&c, &env).await;
    let ch = chordinator(&agents(&c, cat.id).await);
    let alice = spawn(&c, cat.id, spec("alice", "custom:alice")).await;
    let g = general(&c, cat.id).await;
    let Response::MemoryRecord(rec) = c
        .call(Request::MemoryWrite {
            record: NewMemory {
                category: Some(cat.id),
                kind: MemoryKind::Decision,
                title: "Parser errors".into(),
                body: "The parser reports the first error only.".into(),
                tags: vec!["parser".into()],
                ..Default::default()
            },
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let mem = format!("{:?}", rec.id);

    coord.script(tool_call("c1", "assign_task", json!({ "agent": "@alice", "task": "Fix the parser.", "memory": [] })));
    coord.script(tool_call("c2", "memory_search", json!({ "queries": ["parser errors"] })));
    coord.script(tool_call("c3", "assign_task", json!({ "agent": "@alice", "task": "Fix the flaky parser test.", "memory": [mem] })));
    coord.script(say("Handed to @alice."));
    let p = post(&c, g, "Fix the flaky parser test").await;
    assert_eq!(p.route, RouteOutcome::Chordinator { agent: ch.id });
    wait_for(&mut events, "alice works", turn_end(alice.room)).await;
    settle().await;

    let r = coord.inputs();
    assert_eq!(r.len(), 4, "{r:#?}");
    assert!(r[0].contains("routing rule sent it to you"), "{}", r[0]);
    assert!(r[1].contains("search memory first"), "{}", r[1]);
    assert!(r[3].contains("Handed to @alice"), "{}", r[3]);
    // No-index guard: no repo map in the Chordinator's prompt or its reply.
    let first = &coord.requests()[0];
    assert!(!first.system.contains("Repository map") && !first.system.contains("fn answer"), "{}", first.system);
    for m in history(&c, ch.room).await {
        assert!(!m.parts.iter().any(|p| matches!(p, Part::ContextInjected { .. })), "{m:?}");
    }

    // alice: one delivery, handed over with the memory id; the hand-off is in her room.
    let a = alice_b.inputs();
    assert_eq!(a.len(), 1, "{a:#?}");
    assert!(a[0].contains(&format!("Handed over to you by agent {}", ch.id)) && a[0].contains(&format!("Relevant memory: {mem}")), "{}", a[0]);
    assert!(a[0].ends_with("Fix the flaky parser test."), "{}", a[0]);
    let hist = history(&c, alice.room).await;
    let handoff = hist.iter().find(|m| m.author == Author::Agent(ch.id)).expect("hand-off message");
    assert!(handoff.text().contains(&format!("Memory: {mem}")), "{}", handoff.text());
    daemon.shutdown().await;
}

// ───────────────────────────── review fixes ─────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_at_word_that_names_no_agent_still_reaches_the_room_agent() {
    let env = TestEnv::new();
    let alice_b = Recorder::new("alice");
    let (daemon, c) = env.start(vec![alice_b.backend()]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let ch = chordinator(&agents(&c, cat.id).await);
    let alice = spawn(&c, cat.id, spec("alice", "custom:alice")).await;
    let g = general(&c, cat.id).await;

    // In alice's own room: `@types` is no agent, so the message is not
    // addressed; alice gets it, as written.
    let text = "bump @types/node to v22 and rerun the build";
    let p = post(&c, alice.room, text).await;
    let [MentionOutcome::Unknown { name, .. }] = p.mentions.as_slice() else { panic!("{:?}", p.mentions) };
    assert_eq!(name, "types");
    assert_eq!(p.route, RouteOutcome::DefaultAgent { agent: alice.id, name: "alice".into() });
    wait_for(&mut events, "alice answers", turn_end(alice.room)).await;
    assert_eq!(alice_b.inputs(), [text.to_string()]);

    // Elsewhere the rule applies as for any message: a request → @chordinator.
    let p = post(&c, g, "@here fix the login bug").await;
    assert!(matches!(p.mentions.as_slice(), [MentionOutcome::Unknown { .. }]), "{:?}", p.mentions);
    assert_eq!(p.route, RouteOutcome::Chordinator { agent: ch.id });
    // A mention of a real agent still addresses only that agent.
    let p = post(&c, alice.room, "@chordinator who is busy?").await;
    assert_eq!(p.route, RouteOutcome::Addressed);
    settle().await;
    assert_eq!(alice_b.requests().len(), 1);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_message_dropped_by_off_is_delivered_by_bring_online() {
    let env = TestEnv::new();
    let alice_b = Recorder::new("alice");
    let (daemon, c) = env.start(vec![alice_b.backend()]).await;
    let cat = create_category(&c, &env).await;
    let alice = spawn(&c, cat.id, spec("alice", "custom:alice")).await;
    let g = general(&c, cat.id).await;

    // alice is busy with a slow turn; the second message waits in her queue.
    let _gate = alice_b.hold_request(1);
    post(&c, g, "@alice task one").await;
    until("alice starts task one", || alice_b.requests().len() == 1).await;
    let two = post(&c, g, "@alice task two").await;
    assert_eq!(two.mentions, [MentionOutcome::Routed { agent: alice.id, name: "alice".into() }]);
    // Turned off (confirmed): the running turn is cancelled, task two never ran.
    let sw = off(&c, AgentRef::Id { id: alice.id }).await;
    assert!(matches!(sw.outcome, lifecycle::SwitchOutcome::Done { .. }), "{sw:?}");
    settle().await;
    assert_eq!(alice_b.requests().len(), 1);

    // "Bring online" with task two delivers it.
    on(&c, alice.id, Some(two.message.id)).await;
    until("alice does task two", || alice_b.requests().len() == 2).await;
    let inputs = alice_b.inputs();
    assert_eq!(inputs.len(), 2, "{inputs:#?}");
    assert!(inputs[1].ends_with("task two"), "{}", inputs[1]);
    // Once a turn took it, it is not delivered again.
    on(&c, alice.id, Some(two.message.id)).await;
    settle().await;
    assert_eq!(alice_b.requests().len(), 2);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_chordinator_coordinates_only_when_a_worker_got_the_message() {
    let env = TestEnv::new();
    let (bob_b, coord) = (Recorder::new("bob"), Recorder::new("coord"));
    let (daemon, c) = env.start(vec![bob_b.backend(), coord.backend()]).await;
    let mut events = c.events();
    with_coordinator(&c).await;
    let cat = create_category(&c, &env).await;
    let ch = chordinator(&agents(&c, cat.id).await);
    let bob = spawn(&c, cat.id, spec("bob", "custom:bob")).await;
    off(&c, AgentRef::Id { id: bob.id }).await;
    let g = general(&c, cat.id).await;

    let p = post(&c, g, "@chordinator @bob fix the parser").await;
    assert_eq!(p.mentions[0], MentionOutcome::Routed { agent: ch.id, name: CHORDINATOR.into() });
    assert!(matches!(p.mentions[1], MentionOutcome::Offline { agent, .. } if agent == bob.id), "{:?}", p.mentions);
    wait_for(&mut events, "chordinator answers", turn_end(ch.room)).await;
    // bob never got it, so the Chordinator is addressed, not told to stand back.
    let r = coord.inputs();
    assert_eq!(r.len(), 1, "{r:#?}");
    assert!(!r[0].contains("coordinate only") && r[0].contains("The person mentioned you") && r[0].contains("Also mentioned: @bob"), "{}", r[0]);
    assert!(bob_b.requests().is_empty());
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_chordinator_takes_the_next_message_after_a_failed_turn() {
    let env = TestEnv::new();
    let coord = Recorder::new("coord");
    let (daemon, c) = env.start(vec![coord.backend()]).await;
    let mut events = c.events();
    with_coordinator(&c).await;
    let cat = create_category(&c, &env).await;
    let ch = chordinator(&agents(&c, cat.id).await);
    let g = general(&c, cat.id).await;

    coord.fail_next(1);
    assert_eq!(post(&c, g, "Please fix the flaky parser test").await.route, RouteOutcome::Chordinator { agent: ch.id });
    wait_for(&mut events, "the failed turn", turn_end(ch.room)).await;
    let deadline = tokio::time::Instant::now() + WAIT;
    while !status(&c, cat.id).await.iter().any(|r| r.agent.id == ch.id && r.lifecycle == Lifecycle::Error) {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for the error state");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The next request (and a mention) reach it: that turn is the retry.
    assert_eq!(post(&c, g, "Please fix the parser").await.route, RouteOutcome::Chordinator { agent: ch.id });
    wait_for(&mut events, "the retry", turn_end(ch.room)).await;
    let p = post(&c, g, "@chordinator who is busy?").await;
    assert_eq!(p.mentions, [MentionOutcome::Routed { agent: ch.id, name: CHORDINATOR.into() }]);
    wait_for(&mut events, "the mention", turn_end(ch.room)).await;
    assert_eq!(coord.requests().len(), 3);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_hand_offs_of_one_message_reach_the_worker_once() {
    let env = TestEnv::new();
    let (alice_b, coord) = (Recorder::new("alice"), Recorder::new("coord"));
    let (daemon, c) = env.start(vec![alice_b.backend(), coord.backend()]).await;
    let mut events = c.events();
    with_coordinator(&c).await;
    let cat = create_category(&c, &env).await;
    let ch = chordinator(&agents(&c, cat.id).await);
    let alice = spawn(&c, cat.id, spec("alice", "custom:alice")).await;
    let g = general(&c, cat.id).await;

    // The Chordinator searches memory, then (as Claude Code may) makes two
    // assign_task calls at once while its turn is still open.
    coord.script(tool_call("c1", "memory_search", json!({ "queries": ["parser"] })));
    let gate = coord.hold_request(2);
    assert_eq!(post(&c, g, "Fix the flaky parser test").await.route, RouteOutcome::Chordinator { agent: ch.id });
    until("the memory search", || coord.requests().len() == 2).await;
    let assign = || Request::InvokeTool {
        agent: ch.id,
        name: "assign_task".into(),
        input: json!({ "agent": "@alice", "task": "Fix the flaky parser test.", "memory": [] }),
    };
    let (a, b) = tokio::join!(c.call(assign()), c.call(assign()));
    let outs: Vec<ToolOutput> = [a, b]
        .into_iter()
        .map(|r| match r.unwrap() {
            Response::ToolOutput(o) => o,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(outs.iter().filter(|o| o.output.contains("Handed to @alice")).count(), 1, "{outs:#?}");
    assert!(outs.iter().any(|o| o.output.contains("already has this message")), "{outs:#?}");
    gate.notify_one();
    wait_for(&mut events, "alice works", turn_end(alice.room)).await;
    settle().await;
    assert_eq!(alice_b.requests().len(), 1);
    assert_eq!(history(&c, alice.room).await.iter().filter(|m| m.author == Author::Agent(ch.id)).count(), 1);
    daemon.shutdown().await;
}

/// Deleting a message does not erase whom it reached: the Chordinator's turn
/// still answering it can't hand it to a worker that already has it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deleted_message_is_not_handed_over_again() {
    let env = TestEnv::new();
    let (alice_b, coord) = (Recorder::new("alice"), Recorder::new("coord"));
    let (daemon, c) = env.start(vec![alice_b.backend(), coord.backend()]).await;
    let mut events = c.events();
    with_coordinator(&c).await;
    let cat = create_category(&c, &env).await;
    let ch = chordinator(&agents(&c, cat.id).await);
    let alice = spawn(&c, cat.id, spec("alice", "custom:alice")).await;
    let g = general(&c, cat.id).await;

    // alice gets the message through the mention, the Chordinator to coordinate.
    coord.script(tool_call("c1", "memory_search", json!({ "queries": ["login"] })));
    let gate = coord.hold_request(2);
    let p = post(&c, g, "@chordinator @alice fix the login bug").await;
    assert_eq!(p.mentions.len(), 2);
    until("the memory search", || coord.requests().len() == 2).await;
    wait_for(&mut events, "alice works", turn_end(alice.room)).await;
    // The person deletes it while the Chordinator's turn still runs.
    c.call_ok(Request::DeleteMessage { id: p.message.id }).await.unwrap();
    let Response::ToolOutput(o) = c
        .call(Request::InvokeTool {
            agent: ch.id,
            name: "assign_task".into(),
            input: json!({ "agent": "@alice", "task": "Fix the login bug.", "memory": [] }),
        })
        .await
        .unwrap()
    else {
        panic!("a tool output")
    };
    assert!(o.output.contains("already has this message"), "{o:#?}");
    gate.notify_one();
    wait_for(&mut events, "the Chordinator done", turn_end(ch.room)).await;
    settle().await;
    assert_eq!(alice_b.requests().len(), 1, "alice got it once");
    assert!(history(&c, alice.room).await.iter().all(|m| m.author != Author::Agent(ch.id)), "no hand-off");
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_agent_called_chordinator_is_renamed_aside() {
    let env = TestEnv::new();
    // A project from before the name was reserved, with a user agent that
    // ends up called "Chordinator".
    let (daemon, c) = env.start_with(vec![], false).await;
    let cat = create_category(&c, &env).await;
    let legacy = spawn(&c, cat.id, spec("legacy", "custom:mock")).await;
    daemon.shutdown().await;
    drop(c);
    {
        let store = mlc_store::Store::open(env.data_dir().join("malachite.db")).unwrap();
        store.update_agent(legacy.id, |a| a.spec.name = "Chordinator".into()).unwrap();
    }

    let (daemon, c) = env.start(vec![]).await;
    let list = agents(&c, cat.id).await;
    let ch = chordinator(&list);
    assert_ne!(ch.id, legacy.id, "the user agent is not taken over");
    assert_eq!(ch.spec.permission_mode, PermissionMode::ReadOnly);
    let old = list.iter().find(|a| a.id == legacy.id).unwrap();
    assert_eq!(old.spec.name, "Chordinator-2");
    assert_eq!(old.spec.permission_mode, PermissionMode::WorkspaceWrite);
    assert!(history(&c, old.room).await.iter().any(|m| m.author == Author::System && m.text().contains("@chordinator-2")));
    let p = post(&c, general(&c, cat.id).await, "@chordinator who is busy?").await;
    assert_eq!(p.mentions, [MentionOutcome::Routed { agent: ch.id, name: CHORDINATOR.into() }]);
    daemon.shutdown().await;
    drop(c);

    // Recognised by its record on the next start: nothing changes.
    let (daemon, c) = env.start(vec![]).await;
    let again = agents(&c, cat.id).await;
    assert_eq!(chordinator(&again).id, ch.id);
    assert_eq!(again.iter().find(|a| a.id == legacy.id).unwrap().spec.name, "Chordinator-2");
    assert_eq!(again.len(), 2);
    daemon.shutdown().await;
}
