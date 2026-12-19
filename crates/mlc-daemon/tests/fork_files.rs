//! GUI port, end to end: forking a conversation (`ForkRoom`) and reading the
//! project's files (`ListFiles`, `ReadFile`, `Outline`) through `mlc-client`.
//! Agents use the `custom:mock` echo provider, plus a recording chat backend,
//! a scripted one that asks for permission, and a fake external-loop
//! (Claude Code style) backend that records what it is sent.

use futures::StreamExt;
use futures::stream::BoxStream;
use mlc_client::{Client, ClientError};
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_llm::mock::ScriptedChat;
use mlc_llm::{AgentBackend, AgentEvent, AgentSession, AgentSessionConfig, Backend, ChatEvent, Content, LlmResult, StopReason};
use mlc_protocol::*;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::broadcast;

const WAIT: Duration = Duration::from_secs(30);

/// One MLC_HOME per test binary; each test gets its own data dir + socket in it.
fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcfork").tempdir().unwrap().keep();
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
        cfg.chordinator = false;
        cfg
    }

    async fn start(&self, extra: Vec<Backend>) -> (DaemonHandle, Client) {
        let d = Daemon::start(self.config(extra)).await.expect("daemon starts");
        let c = Client::connect(d.socket_path(), "fork").await.expect("client connects");
        c.call(Request::Subscribe { category: None }).await.unwrap();
        (d, c)
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// An echo backend under its own provider id that records its requests.
fn recording(provider: &str) -> (Arc<ScriptedChat>, Backend) {
    let mut s = ScriptedChat::echo();
    s.provider = ProviderId::Custom(provider.into());
    let s = Arc::new(s);
    (s.clone(), Backend::Chat(s))
}

/// `custom:asker`: runs a command the policy asks about, then says "ran it".
fn asker() -> Backend {
    let tool = vec![
        ChatEvent::ToolCall { call_id: "b1".into(), name: "bash".into(), arguments: json!({"command": "frobnicate-xyz --now"}).to_string() },
        ChatEvent::Done { stop: StopReason::ToolUse },
    ];
    let say = vec![ChatEvent::TextDelta { text: "ran it".into() }, ChatEvent::Done { stop: StopReason::EndTurn }];
    let mut s = ScriptedChat::new(vec![tool, say]);
    s.provider = ProviderId::Custom("asker".into());
    Backend::Chat(Arc::new(s))
}

/// `custom:ext`: an external-loop backend (like Claude Code) that answers
/// "ok", records every text it is sent and, like Claude Code editing files,
/// writes `turns.txt` in its working copy each turn (so every turn ends with
/// an auto-commit).
struct ExtBackend {
    sent: Arc<parking_lot::Mutex<Vec<String>>>,
}

struct ExtSession {
    sent: Arc<parking_lot::Mutex<Vec<String>>>,
    cwd: PathBuf,
}

#[async_trait::async_trait]
impl AgentSession for ExtSession {
    async fn send(&self, text: String) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> {
        let n = {
            let mut sent = self.sent.lock();
            sent.push(text);
            sent.len()
        };
        let _ = std::fs::write(self.cwd.join("turns.txt"), format!("turn {n}\n"));
        let evs = vec![
            AgentEvent::SessionStarted { session_id: "sess-ext".into() },
            AgentEvent::TextDelta { text: "ok".into() },
            AgentEvent::TurnDone { error: None },
        ];
        Ok(futures::stream::iter(evs.into_iter().map(Ok)).boxed())
    }
    async fn interrupt(&self) -> LlmResult<()> { Ok(()) }
    async fn shutdown(&self) -> LlmResult<()> { Ok(()) }
}

#[async_trait::async_trait]
impl AgentBackend for ExtBackend {
    fn provider(&self) -> ProviderId { ProviderId::Custom("ext".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(vec![]) }
    async fn start(&self, cfg: AgentSessionConfig) -> LlmResult<Box<dyn AgentSession>> {
        Ok(Box::new(ExtSession { sent: self.sent.clone(), cwd: cfg.cwd }))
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

fn code(e: &ClientError) -> ErrorCode {
    match e {
        ClientError::Rpc(r) => r.code,
        other => panic!("not an RPC error: {other}"),
    }
}

async fn create_category(c: &Client, env: &TestEnv) -> Category {
    match c.call(Request::CreateCategory { name: "demo".into(), root: env.project.clone() }).await.unwrap() {
        Response::Category(cat) => cat,
        other => panic!("{other:?}"),
    }
}

async fn create_channel(c: &Client, cat: CategoryId, name: &str, kind: ChannelKind) -> Channel {
    match c.call(Request::CreateChannel { category: cat, name: name.into(), kind, topic: None }).await.unwrap() {
        Response::Channel(ch) => ch,
        other => panic!("{other:?}"),
    }
}

async fn spawn_at(c: &Client, cat: CategoryId, spec: AgentSpec, placement: AgentPlacement) -> AgentInfo {
    match c.call(Request::SpawnAgent { category: cat, spec, placement, initial_prompt: None }).await.unwrap() {
        Response::Agent(a) => a,
        other => panic!("{other:?}"),
    }
}

async fn spawn(c: &Client, cat: CategoryId, spec: AgentSpec) -> AgentInfo { spawn_at(c, cat, spec, AgentPlacement::NewChannel).await }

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

async fn agents(c: &Client, cat: CategoryId) -> Vec<AgentInfo> {
    match c.call(Request::ListAgents { category: Some(cat) }).await.unwrap() {
        Response::Agents(a) => a,
        other => panic!("{other:?}"),
    }
}

/// The branch of agent `id`.
async fn f_branch(c: &Client, cat: CategoryId, id: AgentId) -> String {
    agents(c, cat).await.into_iter().find(|a| a.id == id).expect("listed").branch
}

async fn paths(c: &Client, cat: CategoryId, branch: Option<&str>) -> Vec<String> {
    c.list_files(cat, branch.map(str::to_string)).await.unwrap().into_iter().map(|f| f.path).collect()
}

/// Every text the backend was sent in its latest request.
fn last_request_texts(rec: &ScriptedChat) -> Vec<String> {
    let reqs = rec.requests.lock().unwrap();
    let req = reqs.last().expect("a request");
    req.turns
        .iter()
        .flat_map(|t| t.content.iter())
        .filter_map(|c| match c {
            Content::Text { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fork_a_channel_with_its_agent() {
    let env = TestEnv::new();
    let (rec, backend) = recording("rec");
    let (daemon, c) = env.start(vec![backend]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("alpha", "custom:rec")).await;

    // Two turns, each leaving a file that is committed at the end of the turn.
    std::fs::write(a.workdir.join("one.txt"), "1\n").unwrap();
    send(&c, a.room, "first").await;
    wait_for(&mut events, "the first answer", turn_end(a.room)).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    std::fs::write(a.workdir.join("two.txt"), "2\n").unwrap();
    send(&c, a.room, "second").await;
    wait_for(&mut events, "the second answer", turn_end(a.room)).await;
    let source = history(&c, a.room).await;
    assert_eq!(source.len(), 4, "{source:#?}");
    let reply1 = &source[1];
    assert_eq!(reply1.author, Author::Agent(a.id));
    assert!(reply1.parts.iter().any(|p| matches!(p, Part::Commit { .. })), "the first turn committed: {reply1:#?}");

    // Fork through the first answer.
    let f = c.fork_room(a.room, Some(reply1.id), None, true, None).await.unwrap();
    assert_eq!(f.copied, 2);
    let [(orig, copy_id)] = f.agents[..] else { panic!("{:?}", f.agents) };
    assert_eq!(orig, a.id);
    let Response::Channels(chs) = c.call(Request::ListChannels { category: cat.id }).await.unwrap() else { panic!() };
    let ch = chs.iter().find(|ch| ch.id == f.room.channel).expect("the fork is a new channel");
    assert_eq!((ch.name.as_str(), ch.topic.as_deref(), ch.kind), ("alpha-fork", Some("From #alpha"), ChannelKind::Text));
    assert_eq!(f.room.thread, None);
    wait_for(&mut events, "the new channel", |e| matches!(e, Event::ChannelUpserted(x) if x.id == f.room.channel)).await;
    wait_for(&mut events, "the copied answer", |e| matches!(e, Event::MessageCreated(m) if m.room == f.room && m.author == Author::Agent(copy_id))).await;

    // The copy: same spec, a unique name, its own branch, living in the fork.
    let copy = agents(&c, cat.id).await.into_iter().find(|x| x.id == copy_id).expect("listed");
    assert_eq!(copy.spec.name, "alpha-copy");
    assert_eq!((copy.spec.provider.clone(), copy.spec.model.as_str(), copy.room), (a.spec.provider.clone(), "mock", f.room));
    assert_ne!(copy.branch, a.branch);
    assert_ne!(copy.workdir, a.workdir);

    // Messages: new ids, authors remapped, the commit card kept; then a notice.
    let h = history(&c, f.room).await;
    assert_eq!(h.len(), 3, "{h:#?}");
    assert_eq!((h[0].author, h[0].text().as_str()), (Author::Human, "first"));
    assert_eq!(h[1].author, Author::Agent(copy_id));
    assert_eq!(h[1].text(), reply1.text());
    assert_eq!(h[1].created_ms, reply1.created_ms);
    assert!(h[1].parts.iter().any(|p| matches!(p, Part::Commit { .. })));
    assert!(h.iter().all(|m| source.iter().all(|s| s.id != m.id)), "new ids");
    assert_eq!(h[2].author, Author::System);
    assert!(h[2].text().starts_with("Forked from #alpha: 2 messages copied. @alpha-copy is a copy of @alpha."), "{}", h[2].text());

    // The copy's branch starts where the original's stood at that point.
    let main = paths(&c, cat.id, None).await;
    assert!(main.contains(&"src/lib.rs".to_string()) && !main.contains(&"one.txt".to_string()), "{main:?}");
    let orig_files = paths(&c, cat.id, Some(&a.branch)).await;
    assert!(orig_files.contains(&"one.txt".to_string()) && orig_files.contains(&"two.txt".to_string()), "{orig_files:?}");
    let copy_files = paths(&c, cat.id, Some(&copy.branch)).await;
    assert!(copy_files.contains(&"one.txt".to_string()) && !copy_files.contains(&"two.txt".to_string()), "{copy_files:?}");
    assert!(copy.workdir.join("one.txt").exists() && !copy.workdir.join("two.txt").exists());

    // Its first turn sees the copied conversation, not what came after.
    send(&c, f.room, "third").await;
    wait_for(&mut events, "the copy's answer", turn_end(f.room)).await;
    let texts = last_request_texts(&rec);
    assert!(texts.iter().any(|t| t.contains("first")), "{texts:#?}");
    assert!(texts.iter().any(|t| t.contains("third")), "{texts:#?}");
    assert!(!texts.iter().any(|t| t.contains("second")), "{texts:#?}");

    // The whole room again: the next free names, and the head of the branch.
    let g = c.fork_room(a.room, None, None, true, None).await.unwrap();
    assert_eq!(g.copied, 4);
    let copy2 = agents(&c, cat.id).await.into_iter().find(|x| x.id == g.agents[0].1).unwrap();
    assert_eq!(copy2.spec.name, "alpha-copy-2");
    let Response::Channels(chs) = c.call(Request::ListChannels { category: cat.id }).await.unwrap() else { panic!() };
    assert_eq!(chs.iter().find(|ch| ch.id == g.room.channel).map(|ch| ch.name.as_str()), Some("alpha-fork-2"));
    let files = paths(&c, cat.id, Some(&copy2.branch)).await;
    assert!(files.contains(&"two.txt".to_string()), "{files:?}");

    // Without agents: messages only, authors left as they were.
    let n = agents(&c, cat.id).await.len();
    let k = c.fork_room(a.room, None, None, false, Some(a.id)).await.unwrap();
    assert!(k.agents.is_empty());
    assert_eq!(agents(&c, cat.id).await.len(), n);
    assert_eq!(history(&c, k.room).await[1].author, Author::Agent(a.id));
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fork_a_post_and_refusals() {
    let env = TestEnv::new();
    let (daemon, c) = env.start(vec![]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let forum = create_channel(&c, cat.id, "tasks", ChannelKind::Forum).await;
    let Response::Thread(th) =
        c.call(Request::CreateThread { forum: forum.id, title: "Fix the pager".into(), tags: vec!["bug".into()] }).await.unwrap()
    else {
        panic!()
    };
    let room = Room::thread(forum.id, th.id);
    let a = spawn_at(&c, cat.id, spec("pager", "custom:mock"), AgentPlacement::Existing { room }).await;
    let b = spawn_at(&c, cat.id, spec("helper", "custom:mock"), AgentPlacement::Existing { room }).await;
    let hello = send(&c, room, "@pager hello").await;
    wait_for(&mut events, "the answer", turn_end(room)).await;

    // A post forks into a new post of the same forum, tags included.
    let f = c.fork_room(room, None, None, true, None).await.unwrap();
    let t = f.room.thread.expect("a post");
    assert_eq!(f.room.channel, forum.id);
    let Response::Threads(ts) = c.call(Request::ListThreads { forum: forum.id }).await.unwrap() else { panic!() };
    let fork = ts.iter().find(|x| x.id == t).expect("listed");
    assert_eq!((fork.title.as_str(), fork.tags.clone()), ("Fix the pager (fork)", vec!["bug".to_string()]));
    assert_eq!(f.agents.len(), 2);
    let all = agents(&c, cat.id).await;
    let mut copies: Vec<&str> = all.iter().filter(|x| x.room == f.room).map(|x| x.spec.name.as_str()).collect();
    copies.sort();
    assert_eq!(copies, ["helper-copy", "pager-copy"]);
    assert_eq!(f.agents.iter().map(|(o, _)| *o).collect::<Vec<_>>(), [a.id, b.id]);

    // Refusals, before anything is created.
    let channels = |c: Client| async move {
        let Response::Channels(v) = c.call(Request::ListChannels { category: cat.id }).await.unwrap() else { panic!() };
        v.len()
    };
    let before = (channels(c.clone()).await, agents(&c, cat.id).await.len());
    let err = c.fork_room(room, None, Some(room), true, None).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::BadRequest, "{err}");
    let err = c.fork_room(room, None, Some(f.room), true, None).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::Conflict, "the destination is not empty: {err}");
    let err = c.fork_room(room, None, Some(Room::channel(forum.id)), true, None).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::BadRequest, "a bare forum is no room: {err}");
    let err = c.fork_room(room, Some(MessageId::new()), None, true, None).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::NotFound, "{err}");
    let other = spawn(&c, cat.id, spec("elsewhere", "custom:mock")).await;
    let err = c.fork_room(room, None, None, true, Some(other.id)).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::NotFound, "{err}");
    let err = c.fork_room(Room::channel(ChannelId::new()), None, None, true, None).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::NotFound, "{err}");
    assert_eq!((channels(c.clone()).await, agents(&c, cat.id).await.len()), (before.0 + 1, before.1 + 1), "only `elsewhere` was added");

    // Into an empty room, one agent only, up to the first message.
    let empty = create_channel(&c, cat.id, "scratch", ChannelKind::Text).await;
    let into = Room::channel(empty.id);
    let g = c.fork_room(room, Some(hello.id), Some(into), true, Some(a.id)).await.unwrap();
    assert_eq!((g.room, g.copied, g.agents.len()), (into, 1, 1));
    let copy = agents(&c, cat.id).await.into_iter().find(|x| x.id == g.agents[0].1).unwrap();
    assert_eq!((copy.spec.name.as_str(), copy.room), ("pager-copy-2", into));
    let h = history(&c, into).await;
    assert_eq!(h.len(), 2, "the message and the notice: {h:#?}");
    assert_eq!(h[0].text(), "@pager hello");
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fork_drops_open_questions() {
    let env = TestEnv::new();
    let (daemon, c) = env.start(vec![asker()]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("runner", "custom:asker")).await;
    send(&c, a.room, "run it").await;
    let Event::PermissionRequested(req) = wait_for(&mut events, "the ask", |e| matches!(e, Event::PermissionRequested(_))).await else { unreachable!() };

    let f = c.fork_room(a.room, None, None, false, None).await.unwrap();
    assert_eq!(f.copied, 2);
    let h = history(&c, f.room).await;
    let reply = &h[1];
    assert_eq!(reply.status, MessageStatus::Complete, "a streaming message is copied as complete");
    assert!(reply.parts.iter().any(|p| matches!(p, Part::ToolCall { .. })), "{reply:#?}");
    assert!(!reply.parts.iter().any(|p| matches!(p, Part::Permission { .. })), "the open question is not copied: {reply:#?}");
    // The original still asks.
    let orig = history(&c, a.room).await;
    assert!(orig[1].parts.iter().any(|p| matches!(p, Part::Permission { request } if request.id == req.id)));
    c.call_ok(Request::ResolvePermission { id: req.id, allow: false, scope: PermissionScope::Once, reason: None }).await.unwrap();
    wait_for(&mut events, "the end of the turn", turn_end(a.room)).await;
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_external_copy_is_told_the_conversation() {
    let env = TestEnv::new();
    let sent: Arc<parking_lot::Mutex<Vec<String>>> = Default::default();
    let ext = Backend::Agent(Arc::new(ExtBackend { sent: sent.clone() }));
    let (daemon, c) = env.start(vec![ext]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("ext", "custom:ext")).await;
    send(&c, a.room, "the first request").await;
    wait_for(&mut events, "the answer", turn_end(a.room)).await;
    assert_eq!(sent.lock().len(), 1);

    let f = c.fork_room(a.room, None, None, true, None).await.unwrap();
    let copy = f.agents[0].1;
    let key = format!("fork.context.{copy}");
    assert!(daemon.store().get_setting(&key).unwrap().is_some(), "owed until it is handed over");

    // The copy's first message carries the copied conversation once.
    send(&c, f.room, "go on").await;
    wait_for(&mut events, "the copy's answer", turn_end(f.room)).await;
    let first = sent.lock().last().cloned().unwrap();
    assert!(first.contains("<malachite-context>") && first.contains("</malachite-context>"), "{first}");
    assert!(first.contains("forked from #ext") && first.contains("You are @ext-copy, a copy of @ext"), "{first}");
    assert!(first.contains("[person] the first request") && first.contains("[you] ok"), "{first}");
    assert!(first.contains("go on"), "{first}");
    // The request comes before the fork context, so it is the turn's task and
    // commit summary (the actor reads the first line of the input).
    assert!(first.find("go on").unwrap() < first.find("forked from #ext").unwrap(), "{first}");
    let commits: Vec<String> = history(&c, f.room)
        .await
        .iter()
        .filter(|m| m.author == Author::Agent(copy))
        .flat_map(|m| m.parts.iter())
        .filter_map(|p| match p {
            Part::Commit { summary, .. } => Some(summary.clone()),
            _ => None,
        })
        .collect();
    assert!(commits.iter().any(|s| s == "go on"), "{commits:?}");
    assert!(commits.iter().all(|s| !s.contains("malachite-context")), "{commits:?}");
    let Response::Log(log) = c.call(Request::Log { category: cat.id, branch: Some(f_branch(&c, cat.id, copy).await), limit: 1 }).await.unwrap() else { panic!() };
    assert!(log[0].message.starts_with("go on\n"), "{:?}", log[0].message);
    assert!(daemon.store().get_setting(&key).unwrap().is_none());
    send(&c, f.room, "and again").await;
    wait_for(&mut events, "the next answer", turn_end(f.room)).await;
    let next = sent.lock().last().cloned().unwrap();
    assert!(next.contains("and again") && !next.contains("<malachite-context>"), "{next}");
    // The original never gets it.
    send(&c, a.room, "still there?").await;
    wait_for(&mut events, "the original's answer", turn_end(a.room)).await;
    assert!(!sent.lock().last().unwrap().contains("<malachite-context>"));

    // Removing a copy that never spoke drops what it was owed.
    let g = c.fork_room(a.room, None, None, true, None).await.unwrap();
    let key2 = format!("fork.context.{}", g.agents[0].1);
    assert!(daemon.store().get_setting(&key2).unwrap().is_some());
    c.call_ok(Request::RemoveAgent { id: g.agents[0].1 }).await.unwrap();
    assert!(daemon.store().get_setting(&key2).unwrap().is_none());
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn project_files() {
    let env = TestEnv::new();
    let p = &env.project;
    std::fs::create_dir_all(p.join(".aws")).unwrap();
    std::fs::write(p.join(".aws/credentials"), "[default]\nkey = secret\n").unwrap();
    std::fs::write(p.join("bin.dat"), [0u8, 1, 2, 3, 0, 9]).unwrap();
    std::fs::write(p.join("big.txt"), "y".repeat(3000)).unwrap();
    std::fs::write(p.join(".gitignore"), "ignored.txt\n").unwrap();
    std::fs::write(p.join("ignored.txt"), "nope\n").unwrap();
    let (daemon, c) = env.start(vec![]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;

    // main: sorted, sizes, no ignored files, no credential locations.
    let files = c.list_files(cat.id, None).await.unwrap();
    let names: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(names, [".gitignore", "big.txt", "bin.dat", "src/lib.rs"]);
    let size = |p: &str| files.iter().find(|f| f.path == p).unwrap().size;
    assert_eq!((size("big.txt"), size("bin.dat"), size("src/lib.rs")), (Some(3000), Some(6), Some(30)));
    assert_eq!(c.list_files(cat.id, Some("main".into())).await.unwrap(), files);

    // Reads: text, binary, cut, refusals.
    let f = c.read_file(cat.id, "./src//lib.rs", None, None).await.unwrap();
    assert_eq!((f.path.as_str(), f.text.as_deref(), f.size, f.truncated, f.branch.clone()), ("src/lib.rs", Some("pub fn answer() -> u32 { 42 }\n"), 30, false, None));
    let f = c.read_file(cat.id, "bin.dat", None, None).await.unwrap();
    assert_eq!((f.text, f.size), (None, 6));
    let f = c.read_file(cat.id, "big.txt", None, Some(100)).await.unwrap();
    assert_eq!((f.text.as_ref().map(|t| t.len()), f.size, f.truncated), (Some(100), 3000, true));
    let f = c.read_file(cat.id, "big.txt", None, Some(0)).await.unwrap();
    assert!(!f.truncated && f.text.unwrap().len() == 3000, "0 means the default cap");
    for bad in ["../outside", "/etc/passwd", "", "src/../../x"] {
        let err = c.read_file(cat.id, bad, None, None).await.unwrap_err();
        assert_eq!(code(&err), ErrorCode::BadRequest, "{bad}: {err}");
    }
    let err = c.read_file(cat.id, ".aws/credentials", None, None).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::PermissionDenied, "{err}");
    let err = c.read_file(cat.id, "ignored.txt", None, None).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::NotFound, "{err}");
    let err = c.read_file(cat.id, "docs/tree.md", None, None).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::NotFound, "{err}");
    assert!(err.to_string().contains("docs/tree.md"), "names the path: {err}");
    let err = c.read_file(cat.id, "src", None, None).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::NotFound, "a folder is not a file: {err}");

    // An agent's branch.
    let a = spawn(&c, cat.id, spec("writer", "custom:mock")).await;
    std::fs::write(a.workdir.join("src/new.rs"), "pub struct New;\n").unwrap();
    send(&c, a.room, "add it").await;
    wait_for(&mut events, "the answer", turn_end(a.room)).await;
    assert!(paths(&c, cat.id, Some(&a.branch)).await.contains(&"src/new.rs".to_string()));
    assert!(!paths(&c, cat.id, None).await.contains(&"src/new.rs".to_string()));
    let f = c.read_file(cat.id, "src/new.rs", Some(a.branch.clone()), None).await.unwrap();
    assert_eq!((f.text.as_deref(), f.branch.as_deref()), (Some("pub struct New;\n"), Some(a.branch.as_str())));
    let err = c.read_file(cat.id, "src/new.rs", None, None).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::NotFound, "not on main: {err}");
    let err = c.list_files(cat.id, Some("agent/nobody".into())).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::NotFound, "{err}");
    let err = c.read_file(cat.id, "src/lib.rs", Some("agent/nobody".into()), None).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::NotFound, "{err}");
    let err = c.list_files(CategoryId::new(), None).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::NotFound, "{err}");

    // Outline: from the code index of the project.
    let refreshed = |e: &Event| matches!(e, Event::IndexUpdated { category, .. } if *category == cat.id);
    let mut tries = 0;
    let symbols = loop {
        match c.outline(cat.id, "src/lib.rs").await {
            Ok(s) if !s.is_empty() => break s,
            _ if tries < 50 => {
                tries += 1;
                let _ = tokio::time::timeout(Duration::from_millis(200), wait_for(&mut events, "the index", refreshed)).await;
            }
            other => panic!("no outline: {other:?}"),
        }
    };
    assert!(symbols.iter().any(|s| s.name == "answer" && s.path == "src/lib.rs" && s.line == 1), "{symbols:#?}");
    let err = c.outline(cat.id, ".aws/credentials").await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::PermissionDenied, "{err}");
    let err = c.outline(cat.id, "../x").await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::BadRequest, "{err}");
    let err = c.outline(cat.id, "missing.rs").await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::NotFound, "{err}");
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fork_that_cannot_copy_its_agents_leaves_nothing() {
    let env = TestEnv::new();
    let mut slow = ScriptedChat::echo().with_delay(Duration::from_secs(2));
    slow.provider = ProviderId::Custom("slow".into());
    let (daemon, c) = env.start(vec![Backend::Chat(Arc::new(slow))]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("alpha", "custom:mock")).await;
    send(&c, a.room, "hello").await;
    wait_for(&mut events, "the answer", turn_end(a.room)).await;
    // One agent online at most, and a busy one holds the place.
    c.call(Request::SetSetting { key: mlc_protocol::lifecycle::MAX_ONLINE_SETTING.into(), value: json!(1) }).await.unwrap();
    let s = spawn(&c, cat.id, spec("slowpoke", "custom:slow")).await;
    send(&c, s.room, "take your time").await;
    wait_for(&mut events, "the busy agent", |e| matches!(e, Event::AgentUpserted(x) if x.id == s.id && x.state.lifecycle() == mlc_protocol::lifecycle::Lifecycle::Busy)).await;

    let Response::Channels(before) = c.call(Request::ListChannels { category: cat.id }).await.unwrap() else { panic!() };
    let agents_before = agents(&c, cat.id).await.len();
    let Response::Branches(branches_before) = c.call(Request::Branches { category: cat.id }).await.unwrap() else { panic!() };
    let err = c.fork_room(a.room, None, None, true, None).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::Conflict, "{err}");
    // The room it had made is deleted again.
    let ev = wait_for(&mut events, "the fork's room going away", |e| matches!(e, Event::ChannelDeleted { .. })).await;
    let Event::ChannelDeleted { id, .. } = ev else { unreachable!() };
    assert!(before.iter().all(|ch| ch.id != id));
    let Response::Channels(after) = c.call(Request::ListChannels { category: cat.id }).await.unwrap() else { panic!() };
    assert_eq!(after.len(), before.len(), "{after:#?}");
    assert_eq!(agents(&c, cat.id).await.len(), agents_before);
    let Response::Branches(branches_after) = c.call(Request::Branches { category: cat.id }).await.unwrap() else { panic!() };
    assert_eq!(branches_after.len(), branches_before.len());
    // Without agents it works.
    let f = c.fork_room(a.room, None, None, false, None).await.unwrap();
    assert_eq!(f.copied as usize, history(&c, a.room).await.len(), "every message (the notice that alpha went offline too)");
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fork_into_another_project() {
    let env = TestEnv::new();
    let (daemon, c) = env.start(vec![]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("alpha", "custom:mock")).await;
    std::fs::write(a.workdir.join("work.txt"), "w\n").unwrap();
    send(&c, a.room, "hello").await;
    wait_for(&mut events, "the answer", turn_end(a.room)).await;
    assert!(history(&c, a.room).await[1].parts.iter().any(|p| matches!(p, Part::Commit { .. })));

    // A second project (another root), with an empty channel to fork into.
    let root2 = env.dir.join("proj2");
    std::fs::create_dir_all(&root2).unwrap();
    std::fs::write(root2.join("README.md"), "two\n").unwrap();
    let Response::Category(cat2) = c.call(Request::CreateCategory { name: "clone".into(), root: root2 }).await.unwrap() else { panic!() };
    let ch = create_channel(&c, cat2.id, "alpha", ChannelKind::Text).await;
    let into = Room::channel(ch.id);
    let f = c.fork_room(a.room, None, Some(into), true, None).await.unwrap();
    assert_eq!((f.room, f.copied), (into, 2));
    let copy = agents(&c, cat2.id).await.into_iter().find(|x| x.id == f.agents[0].1).expect("in the other project");
    assert_eq!((copy.spec.name.as_str(), copy.category, copy.room), ("alpha", cat2.id, into), "the name is free there");
    // Its branch starts from that project's main; commit cards of the source are dropped.
    let files = paths(&c, cat2.id, Some(&copy.branch)).await;
    assert_eq!(files, ["README.md"]);
    let h = history(&c, into).await;
    assert!(h.iter().all(|m| m.category == cat2.id && !m.parts.iter().any(|p| matches!(p, Part::Commit { .. }))), "{h:#?}");
    assert_eq!(h[1].author, Author::Agent(copy.id));
    assert!(h[2].text().starts_with("Forked from #alpha in demo: 2 messages copied. @alpha is a copy of @alpha of demo."), "{}", h[2].text());
    assert!(h[2].text().contains("from this project's main"));
    daemon.shutdown().await;
}
