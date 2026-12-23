//! Room and agent management (GUI port, `mlc_protocol::manage`), end to end:
//! renaming and deleting forum posts, deleting one message (streaming ones
//! included), clearing a conversation (the agent's next turn starts from
//! nothing), editing an agent (restarted on the new spec) and removing one.
//! Agents use the `custom:mock` echo provider plus recording, slow and
//! scripted test backends.

use futures::StreamExt;
use futures::stream::BoxStream;
use mlc_client::{Client, ClientError};
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_llm::mock::ScriptedChat;
use mlc_llm::{AgentBackend, AgentEvent, AgentSession, AgentSessionConfig, Backend, ChatEvent, Content, LlmResult, StopReason};
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::manage::AgentPatch;
use mlc_protocol::*;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::broadcast;

const WAIT: Duration = Duration::from_secs(30);

/// One MLC_HOME per test binary; each test gets its own data dir + socket in it.
fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcmanage").tempdir().unwrap().keep();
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

    fn config(&self, extra: Vec<Backend>, chordinator: bool) -> DaemonConfig {
        let mut cfg = DaemonConfig::with_data_dir(self.dir.join("h"));
        cfg.extra_backends = extra;
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.checkpoint_interval = Duration::from_millis(200);
        cfg.claude_binary = Some(self.dir.join("no-claude-here"));
        cfg.chordinator = chordinator;
        cfg
    }

    async fn start_with(&self, extra: Vec<Backend>, chordinator: bool) -> (DaemonHandle, Client) {
        self.start_cfg(self.config(extra, chordinator)).await
    }

    async fn start_cfg(&self, cfg: DaemonConfig) -> (DaemonHandle, Client) {
        let d = Daemon::start(cfg).await.expect("daemon starts");
        let c = Client::connect(d.socket_path(), "manage").await.expect("client connects");
        c.call(Request::Subscribe { category: None }).await.unwrap();
        (d, c)
    }

    async fn start(&self, extra: Vec<Backend>) -> (DaemonHandle, Client) { self.start_with(extra, false).await }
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

/// `custom:slow`: echoes, but each event takes `delay` (a turn stays busy).
fn slow(delay: Duration) -> Backend {
    let mut s = ScriptedChat::echo().with_delay(delay);
    s.provider = ProviderId::Custom("slow".into());
    Backend::Chat(Arc::new(s))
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

/// `custom:stubborn`: an external-loop backend (like Claude Code) that
/// answers "ok" at once, but whose session takes `linger_ms` to shut down
/// (an actor slow to stop).
struct Stubborn {
    linger_ms: Arc<AtomicU64>,
}

struct StubbornSession {
    linger_ms: Arc<AtomicU64>,
}

#[async_trait::async_trait]
impl AgentSession for StubbornSession {
    async fn send(&self, _text: String) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> {
        let evs = vec![AgentEvent::TextDelta { text: "ok".into() }, AgentEvent::TurnDone { error: None }];
        Ok(futures::stream::iter(evs.into_iter().map(Ok)).boxed())
    }
    async fn interrupt(&self) -> LlmResult<()> { Ok(()) }
    async fn shutdown(&self) -> LlmResult<()> {
        tokio::time::sleep(Duration::from_millis(self.linger_ms.load(Ordering::SeqCst))).await;
        Ok(())
    }
}

#[async_trait::async_trait]
impl AgentBackend for Stubborn {
    fn provider(&self) -> ProviderId { ProviderId::Custom("stubborn".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(vec![]) }
    async fn start(&self, _cfg: AgentSessionConfig) -> LlmResult<Box<dyn AgentSession>> {
        Ok(Box::new(StubbornSession { linger_ms: self.linger_ms.clone() }))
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

/// Every event up to and including the first one matching `end`.
async fn until(rx: &mut broadcast::Receiver<Event>, what: &str, mut end: impl FnMut(&Event) -> bool) -> Vec<Event> {
    let mut seen = Vec::new();
    wait_for(rx, what, |e| {
        seen.push(e.clone());
        end(e)
    })
    .await;
    seen
}

fn turn_end(room: Room) -> impl FnMut(&Event) -> bool { move |e| matches!(e, Event::MessageFinished { room: r, .. } if *r == room) }

fn busy(id: AgentId) -> impl FnMut(&Event) -> bool {
    move |e| matches!(e, Event::AgentUpserted(a) if a.id == id && a.state.lifecycle() == Lifecycle::Busy)
}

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

async fn create_forum(c: &Client, cat: CategoryId) -> Channel {
    match c.call(Request::CreateChannel { category: cat, name: "tasks".into(), kind: ChannelKind::Forum, topic: None }).await.unwrap() {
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

async fn lifecycle_of(c: &Client, cat: CategoryId, id: AgentId) -> Lifecycle {
    match c.call(Request::AgentStatus { category: Some(cat) }).await.unwrap() {
        Response::AgentStatuses(v) => v.into_iter().find(|e| e.agent.id == id).expect("listed").lifecycle,
        other => panic!("{other:?}"),
    }
}

async fn branches(c: &Client, cat: CategoryId) -> Vec<String> {
    match c.call(Request::Branches { category: cat }).await.unwrap() {
        Response::Branches(b) => b.into_iter().map(|b| b.name).collect(),
        other => panic!("{other:?}"),
    }
}

async fn update(c: &Client, id: AgentId, patch: AgentPatch) -> Result<AgentInfo, ClientError> {
    match c.call(Request::UpdateAgent { id, patch }).await? {
        Response::Agent(a) => Ok(a),
        other => panic!("{other:?}"),
    }
}

/// Every text the backend was sent in its latest request.
fn last_request_texts(rec: &ScriptedChat) -> (String, Vec<String>) {
    let reqs = rec.requests.lock().unwrap();
    let req = reqs.last().expect("a request");
    let texts = req
        .turns
        .iter()
        .flat_map(|t| t.content.iter())
        .filter_map(|c| match c {
            Content::Text { text } => Some(text.clone()),
            Content::ToolResult { output, .. } => Some(output.clone()),
            _ => None,
        })
        .collect();
    (req.model.clone(), texts)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rename_and_delete_a_post() {
    let env = TestEnv::new();
    let (daemon, c) = env.start(vec![]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let forum = create_forum(&c, cat.id).await;
    let a = spawn_at(&c, cat.id, spec("pager", "custom:mock"), AgentPlacement::NewForumThread { forum: forum.id, title: "Fix the pager".into() }).await;
    let th = a.room.thread.expect("lives in a post");
    let other = spawn(&c, cat.id, spec("bystander", "custom:mock")).await;

    // Rename: trimmed, never empty, unknown posts are not found.
    let err = c.call(Request::RenameThread { id: th, title: "   ".into() }).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::BadRequest, "{err}");
    let Response::Thread(t) = c.call(Request::RenameThread { id: th, title: "  Pager fixed ".into() }).await.unwrap() else { panic!() };
    assert_eq!(t.title, "Pager fixed");
    wait_for(&mut events, "the renamed post", |e| matches!(e, Event::ThreadUpserted(t) if t.id == th && t.title == "Pager fixed")).await;
    assert_eq!(daemon.store().get_thread(th).unwrap().unwrap().title, "Pager fixed");
    let err = c.call(Request::RenameThread { id: ThreadId::new(), title: "x".into() }).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::NotFound, "{err}");

    // A conversation in the post, and work left uncommitted in the working copy.
    send(&c, a.room, "hello").await;
    wait_for(&mut events, "the answer", turn_end(a.room)).await;
    std::fs::write(a.workdir.join("NOTES.md"), "half done\n").unwrap();

    c.call_ok(Request::DeleteThread { id: th }).await.unwrap();
    let seen = until(&mut events, "the deleted post", |e| matches!(e, Event::ThreadDeleted { id, .. } if *id == th)).await;
    let removed = seen.iter().position(|e| matches!(e, Event::AgentRemoved { id, .. } if *id == a.id)).expect("its agent is removed first");
    assert!(removed < seen.len() - 1);
    assert!(matches!(seen.last(), Some(Event::ThreadDeleted { forum: f, category, .. }) if *f == forum.id && *category == cat.id), "{:?}", seen.last());

    let left = agents(&c, cat.id).await;
    assert!(left.iter().all(|x| x.id != a.id) && left.iter().any(|x| x.id == other.id), "{left:?}");
    assert!(daemon.store().get_thread(th).unwrap().is_none());
    assert_eq!(daemon.store().message_count(a.room).unwrap(), 0);
    assert!(!a.workdir.exists(), "the working copy is removed");
    // The branch stays, with what was left uncommitted saved on it.
    assert!(branches(&c, cat.id).await.contains(&a.branch));
    let Response::Log(log) = c.call(Request::Log { category: cat.id, branch: Some(a.branch.clone()), limit: 10 }).await.unwrap() else { panic!() };
    assert!(log[0].message.contains("Uncommitted work of pager"), "{log:#?}");

    let err = c.call(Request::DeleteThread { id: th }).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::NotFound, "{err}");
    // The other agent is untouched.
    assert_eq!(lifecycle_of(&c, cat.id, other.id).await, Lifecycle::OnlineIdle);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delete_a_message() {
    let env = TestEnv::new();
    let (daemon, c) = env.start(vec![slow(Duration::from_secs(3))]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("echoer", "custom:mock")).await;

    // A finished message.
    let m = send(&c, a.room, "hello").await;
    wait_for(&mut events, "the answer", turn_end(a.room)).await;
    c.call_ok(Request::DeleteMessage { id: m.id }).await.unwrap();
    wait_for(&mut events, "the deletion", |e| matches!(e, Event::MessageDeleted { id, room, category } if *id == m.id && *room == a.room && *category == cat.id)).await;
    let h = history(&c, a.room).await;
    assert!(h.iter().all(|x| x.id != m.id) && h.iter().any(|x| x.author == Author::Agent(a.id)), "only that message goes: {h:#?}");
    let err = c.call(Request::DeleteMessage { id: m.id }).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::NotFound, "{err}");

    // A message still streaming: its turn is cancelled, then it is deleted for good.
    let s = spawn(&c, cat.id, spec("slowpoke", "custom:slow")).await;
    send(&c, s.room, "take your time").await;
    let ev = wait_for(&mut events, "the streaming reply", |e| matches!(e, Event::MessageCreated(m) if m.room == s.room && m.author == Author::Agent(s.id))).await;
    let Event::MessageCreated(reply) = ev else { unreachable!() };
    c.call_ok(Request::DeleteMessage { id: reply.id }).await.unwrap();
    let seen = until(&mut events, "the deleted reply", |e| matches!(e, Event::MessageDeleted { id, .. } if *id == reply.id)).await;
    assert!(
        seen.iter().any(|e| matches!(e, Event::MessageFinished { id, status: MessageStatus::Cancelled, .. } if *id == reply.id)),
        "cancelled before it is deleted: {seen:#?}"
    );
    // Not written back by a checkpoint or a late finish.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(daemon.store().get_message(reply.id).unwrap().is_none());
    assert!(history(&c, s.room).await.iter().all(|x| x.id != reply.id));
    assert_eq!(lifecycle_of(&c, cat.id, s.id).await, Lifecycle::OnlineIdle, "the agent goes on");
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_a_message_denies_its_permission_card() {
    let env = TestEnv::new();
    let (daemon, c) = env.start(vec![asker()]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("runner", "custom:asker")).await;
    send(&c, a.room, "run it").await;
    let Event::PermissionRequested(req) = wait_for(&mut events, "the ask", |e| matches!(e, Event::PermissionRequested(_))).await else { unreachable!() };
    let reply = history(&c, a.room)
        .await
        .into_iter()
        .find(|m| m.parts.iter().any(|p| matches!(p, Part::Permission { request } if request.id == req.id)))
        .expect("the card is in the reply");

    c.call_ok(Request::DeleteMessage { id: reply.id }).await.unwrap();
    let seen = until(&mut events, "the deleted reply", |e| matches!(e, Event::MessageDeleted { id, .. } if *id == reply.id)).await;
    let resolved = seen.iter().find_map(|e| match e {
        Event::PermissionResolved(p) if p.id == req.id => Some(p.resolution.clone()),
        _ => None,
    });
    assert!(matches!(&resolved, Some(PermissionResolution::Denied { reason: Some(r) }) if r.contains("deleted")), "{resolved:?}");
    let Response::Permissions(p) = c.call(Request::ListPermissions { category: Some(cat.id) }).await.unwrap() else { panic!() };
    assert!(p.is_empty(), "{p:?}");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(daemon.store().get_message(reply.id).unwrap().is_none());
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clearing_a_room_starts_the_conversation_over() {
    let env = TestEnv::new();
    let (rec, backend) = recording("rec");
    let (daemon, c) = env.start(vec![backend, slow(Duration::from_secs(3))]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("keeper", "custom:rec")).await;
    let other = spawn(&c, cat.id, spec("neighbour", "custom:mock")).await;
    send(&c, other.room, "stay").await;
    wait_for(&mut events, "the neighbour's answer", turn_end(other.room)).await;

    send(&c, a.room, "remember the word pineapple").await;
    wait_for(&mut events, "the answer", turn_end(a.room)).await;
    send(&c, a.room, "and the word mango").await;
    wait_for(&mut events, "the second answer", turn_end(a.room)).await;
    let (_, texts) = last_request_texts(&rec);
    assert!(texts.iter().any(|t| t.contains("pineapple")), "the history is sent before the clear: {texts:?}");
    daemon.store().set_backend_session(a.id, Some("session-1")).unwrap();

    c.call_ok(Request::ClearRoom { room: a.room }).await.unwrap();
    wait_for(&mut events, "the cleared room", |e| matches!(e, Event::RoomCleared { room, category } if *room == a.room && *category == cat.id)).await;
    assert!(history(&c, a.room).await.is_empty());
    assert_eq!(daemon.store().backend_session(a.id).unwrap(), None, "the backend session starts over");
    assert_eq!(lifecycle_of(&c, cat.id, a.id).await, Lifecycle::OnlineIdle, "back online");
    assert_eq!(history(&c, other.room).await.len(), 2, "other rooms keep theirs");

    send(&c, a.room, "what was the word?").await;
    wait_for(&mut events, "the answer after the clear", turn_end(a.room)).await;
    let (_, texts) = last_request_texts(&rec);
    assert!(texts.iter().all(|t| !t.contains("pineapple") && !t.contains("mango")), "the next turn starts empty: {texts:?}");
    assert!(texts.iter().any(|t| t.contains("what was the word?")));
    assert_eq!(history(&c, a.room).await.len(), 2);

    // A busy agent: its turn is cancelled, the room cleared, the agent back online.
    let s = spawn(&c, cat.id, spec("slowpoke", "custom:slow")).await;
    send(&c, s.room, "long job").await;
    wait_for(&mut events, "busy", busy(s.id)).await;
    c.call_ok(Request::ClearRoom { room: s.room }).await.unwrap();
    wait_for(&mut events, "the cleared room", |e| matches!(e, Event::RoomCleared { room, .. } if *room == s.room)).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(history(&c, s.room).await.is_empty(), "nothing written back");
    assert_eq!(daemon.store().message_count(s.room).unwrap(), 0);
    assert_eq!(lifecycle_of(&c, cat.id, s.id).await, Lifecycle::OnlineIdle);

    // An offline agent's room: cleared, the agent stays offline.
    c.call_ok(Request::StopAgent { id: other.id }).await.unwrap();
    c.call_ok(Request::ClearRoom { room: other.room }).await.unwrap();
    assert!(history(&c, other.room).await.is_empty());
    assert_eq!(lifecycle_of(&c, cat.id, other.id).await, Lifecycle::Offline);
    let err = c.call(Request::ClearRoom { room: Room::channel(ChannelId::new()) }).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::NotFound, "{err}");
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clearing_a_room_denies_pending_permissions() {
    let env = TestEnv::new();
    let (daemon, c) = env.start(vec![asker()]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("runner", "custom:asker")).await;
    send(&c, a.room, "run it").await;
    let Event::PermissionRequested(req) = wait_for(&mut events, "the ask", |e| matches!(e, Event::PermissionRequested(_))).await else { unreachable!() };

    c.call_ok(Request::ClearRoom { room: a.room }).await.unwrap();
    let seen = until(&mut events, "the cleared room", |e| matches!(e, Event::RoomCleared { room, .. } if *room == a.room)).await;
    assert!(
        seen.iter().any(|e| matches!(e, Event::PermissionResolved(p) if p.id == req.id && matches!(&p.resolution, PermissionResolution::Denied { reason: Some(r) } if r.contains("cleared")))),
        "{seen:#?}"
    );
    let Response::Permissions(p) = c.call(Request::ListPermissions { category: Some(cat.id) }).await.unwrap() else { panic!() };
    assert!(p.is_empty(), "{p:?}");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(history(&c, a.room).await.is_empty());
    assert_eq!(lifecycle_of(&c, cat.id, a.id).await, Lifecycle::OnlineIdle);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn update_an_agent() {
    let env = TestEnv::new();
    let (rec, backend) = recording("rec");
    let (other_rec, other_backend) = recording("other");
    let (daemon, c) = env.start(vec![backend, other_backend, slow(Duration::from_secs(5))]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("alpha", "custom:rec")).await;
    let b = spawn(&c, cat.id, spec("Bravo", "custom:mock")).await;

    // Nothing to change: the agent as it is.
    let same = update(&c, a.id, AgentPatch::default()).await.unwrap();
    assert_eq!(same.spec, a.spec);
    let same = update(&c, a.id, AgentPatch { name: Some(" alpha ".into()), model: Some("mock".into()), ..Default::default() }).await.unwrap();
    assert_eq!(same.spec, a.spec);

    // Refused: empty, taken (by handle) or built-in names, unknown providers.
    let err = update(&c, a.id, AgentPatch { name: Some("  ".into()), ..Default::default() }).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::BadRequest, "{err}");
    let err = update(&c, a.id, AgentPatch { name: Some("bravo".into()), ..Default::default() }).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::Conflict, "{err}");
    assert!(err.to_string().contains("@bravo"), "{err}");
    let err = update(&c, a.id, AgentPatch { name: Some("Chordinator".into()), ..Default::default() }).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::BadRequest, "{err}");
    let err = update(&c, a.id, AgentPatch { provider: Some(ProviderId::Custom("nope".into())), ..Default::default() }).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::BadRequest, "{err}");
    assert!(err.to_string().contains("not available"), "{err}");
    let err = update(&c, AgentId::new(), AgentPatch { model: Some("x".into()), ..Default::default() }).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::NotFound, "{err}");
    // Another spelling of the same handle is not a clash.
    let b2 = update(&c, b.id, AgentPatch { name: Some("bravo".into()), ..Default::default() }).await.unwrap();
    assert_eq!(b2.spec.name, "bravo");

    // Name, model and effort: restarted on the new spec, with a notice.
    let up = update(
        &c,
        a.id,
        AgentPatch { name: Some("Alpha Two".into()), model: Some("big".into()), reasoning_effort: Some(Some("high".into())), ..Default::default() },
    )
    .await
    .unwrap();
    assert_eq!((up.spec.name.as_str(), up.spec.model.as_str(), up.spec.reasoning_effort.as_deref()), ("Alpha Two", "big", Some("high")));
    assert_eq!(up.state, AgentState::Idle, "online again: {:?}", up.state);
    assert_eq!((up.room, up.branch.clone(), up.workdir.clone()), (a.room, a.branch.clone(), a.workdir.clone()), "same room, branch and working copy");
    let ev = wait_for(&mut events, "the notice", |e| matches!(e, Event::MessageCreated(m) if m.room == a.room && m.author == Author::System)).await;
    let Event::MessageCreated(notice) = ev else { unreachable!() };
    assert!(notice.text().contains("@alpha-two") && notice.text().contains("custom:rec/big") && notice.text().contains("high"), "{}", notice.text());
    assert_eq!(daemon.store().get_agent(a.id).unwrap().unwrap().spec.name, "Alpha Two");
    send(&c, a.room, "@alpha-two hi").await;
    wait_for(&mut events, "the answer", turn_end(a.room)).await;
    {
        let reqs = rec.requests.lock().unwrap();
        let last = reqs.last().unwrap();
        assert_eq!((last.model.as_str(), last.reasoning_effort.as_deref()), ("big", Some("high")));
    }

    // Clearing the effort; an empty model is the provider's default.
    let up = update(&c, a.id, AgentPatch { model: Some(String::new()), reasoning_effort: Some(None), ..Default::default() }).await.unwrap();
    assert_eq!((up.spec.model.as_str(), up.spec.reasoning_effort.clone()), ("mock", None));

    // Another provider: its default model, and the backend session starts over.
    daemon.store().set_backend_session(a.id, Some("session-1")).unwrap();
    let up = update(&c, a.id, AgentPatch { provider: Some(ProviderId::Custom("other".into())), ..Default::default() }).await.unwrap();
    assert_eq!((up.spec.provider.to_string().as_str(), up.spec.model.as_str()), ("custom:other", "mock"));
    assert_eq!(daemon.store().backend_session(a.id).unwrap(), None);
    send(&c, a.room, "still there?").await;
    wait_for(&mut events, "the answer from the other provider", turn_end(a.room)).await;
    assert!(!other_rec.requests.lock().unwrap().is_empty(), "the new provider answers");
    assert_eq!(lifecycle_of(&c, cat.id, a.id).await, Lifecycle::OnlineIdle);

    // Busy: refused, nothing changes.
    let s = spawn(&c, cat.id, spec("slowpoke", "custom:slow")).await;
    send(&c, s.room, "long job").await;
    wait_for(&mut events, "busy", busy(s.id)).await;
    let err = update(&c, s.id, AgentPatch { model: Some("big".into()), ..Default::default() }).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::Conflict, "{err}");
    assert!(err.to_string().contains("busy"), "{err}");
    assert_eq!(daemon.store().get_agent(s.id).unwrap().unwrap().spec.model, "mock");
    assert_eq!(lifecycle_of(&c, cat.id, s.id).await, Lifecycle::Busy, "its turn goes on");

    // Offline: updated, stays offline.
    c.call_ok(Request::StopAgent { id: b.id }).await.unwrap();
    let up = update(&c, b.id, AgentPatch { model: Some("tiny".into()), ..Default::default() }).await.unwrap();
    assert_eq!((up.spec.model.as_str(), up.state.clone()), ("tiny", AgentState::Stopped));
    wait_for(&mut events, "the offline update", |e| matches!(e, Event::AgentUpserted(x) if x.id == b.id && x.spec.model == "tiny")).await;
    assert_eq!(lifecycle_of(&c, cat.id, b.id).await, Lifecycle::Offline);

    c.call_ok(Request::StopAgent { id: s.id }).await.unwrap();
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remove_an_agent() {
    let env = TestEnv::new();
    let (daemon, c) = env.start(vec![asker()]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("runner", "custom:asker")).await;
    send(&c, a.room, "run it").await;
    let Event::PermissionRequested(req) = wait_for(&mut events, "the ask", |e| matches!(e, Event::PermissionRequested(_))).await else { unreachable!() };

    c.call_ok(Request::RemoveAgent { id: a.id }).await.unwrap();
    let seen = until(&mut events, "the removal", |e| matches!(e, Event::AgentRemoved { id, .. } if *id == a.id)).await;
    assert!(
        seen.iter().any(|e| matches!(e, Event::PermissionResolved(p) if p.id == req.id && matches!(&p.resolution, PermissionResolution::Denied { reason: Some(r) } if r.contains("removed")))),
        "{seen:#?}"
    );
    assert!(agents(&c, cat.id).await.iter().all(|x| x.id != a.id));
    assert!(daemon.store().get_agent(a.id).unwrap().is_none());
    assert!(!a.workdir.exists(), "the working copy is removed");
    assert!(branches(&c, cat.id).await.contains(&a.branch), "the branch stays");
    let h = history(&c, a.room).await;
    assert!(h.iter().any(|m| m.text().contains("run it")), "its room and messages stay: {h:#?}");
    assert!(h.iter().all(|m| m.status != MessageStatus::Streaming), "{h:#?}");
    let Response::Permissions(p) = c.call(Request::ListPermissions { category: Some(cat.id) }).await.unwrap() else { panic!() };
    assert!(p.is_empty(), "{p:?}");

    let err = c.call(Request::RemoveAgent { id: a.id }).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::NotFound, "{err}");
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_coordinator_stays() {
    let env = TestEnv::new();
    let (daemon, c) = env.start_with(vec![], true).await;
    let cat = create_category(&c, &env).await;
    let chord = agents(&c, cat.id).await.into_iter().find(|a| a.spec.name.eq_ignore_ascii_case("chordinator")).expect("every project has one");

    let err = update(&c, chord.id, AgentPatch { name: Some("boss".into()), ..Default::default() }).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::Conflict, "{err}");
    assert!(err.to_string().contains("renamed"), "{err}");
    let err = c.call(Request::RemoveAgent { id: chord.id }).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::Conflict, "{err}");
    assert!(daemon.store().get_agent(chord.id).unwrap().is_some());

    // Its room can be cleared; it comes back online.
    send(&c, chord.room, "just a note").await;
    c.call_ok(Request::ClearRoom { room: chord.room }).await.unwrap();
    assert!(history(&c, chord.room).await.iter().all(|m| !m.text().contains("just a note")));
    assert_eq!(lifecycle_of(&c, cat.id, chord.id).await, Lifecycle::OnlineIdle);
    daemon.shutdown().await;
}

async fn tool(c: &Client, agent: AgentId, name: &str, input: serde_json::Value) -> ToolOutput {
    match c.call(Request::InvokeTool { agent, name: name.into(), input }).await.unwrap() {
        Response::ToolOutput(o) => o,
        other => panic!("{other:?}"),
    }
}

async fn general(c: &Client, cat: CategoryId) -> Room {
    match c.call(Request::ListChannels { category: cat }).await.unwrap() {
        Response::Channels(chs) => Room::channel(chs.iter().find(|c| c.name == "general").expect("#general").id),
        other => panic!("{other:?}"),
    }
}

/// `RemoveAgent` waits for an actor slower to stop than the plain stop
/// timeout; one that outlives even that wait can't bring its record back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_an_agent_slow_to_stop() {
    let env = TestEnv::new();
    let linger = Arc::new(AtomicU64::new(0));
    let mut cfg = env.config(vec![Backend::Agent(Arc::new(Stubborn { linger_ms: linger.clone() }))], false);
    // Removals wait up to four times as long: 1.2 s.
    cfg.stop_timeout = Duration::from_millis(300);
    let (daemon, c) = env.start_cfg(cfg).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;

    // Slower than the stop timeout, within the removal's wait: the actor ends first.
    let a = spawn(&c, cat.id, spec("slowpoke", "custom:stubborn")).await;
    send(&c, a.room, "hi").await;
    wait_for(&mut events, "the answer", turn_end(a.room)).await;
    linger.store(500, Ordering::SeqCst);
    c.call_ok(Request::RemoveAgent { id: a.id }).await.unwrap();
    let seen = until(&mut events, "the removal", |e| matches!(e, Event::AgentRemoved { id, .. } if *id == a.id)).await;
    assert!(
        seen.iter().any(|e| matches!(e, Event::AgentUpserted(x) if x.id == a.id && x.state == AgentState::Stopped)),
        "the actor ended before its record went: {seen:#?}"
    );

    // Slower than that: removed anyway, and its late end changes nothing.
    let b = spawn(&c, cat.id, spec("glacier", "custom:stubborn")).await;
    send(&c, b.room, "hi").await;
    wait_for(&mut events, "the answer", turn_end(b.room)).await;
    linger.store(2_500, Ordering::SeqCst);
    c.call_ok(Request::RemoveAgent { id: b.id }).await.unwrap();
    wait_for(&mut events, "the removal", |e| matches!(e, Event::AgentRemoved { id, .. } if *id == b.id)).await;
    assert!(daemon.store().get_agent(b.id).unwrap().is_none());
    let late = tokio::time::timeout(
        Duration::from_millis(3_000),
        wait_for(&mut events, "a late upsert", |e| matches!(e, Event::AgentUpserted(x) if x.id == b.id)),
    )
    .await;
    assert!(late.is_err(), "no AgentUpserted after AgentRemoved: {late:?}");
    assert!(daemon.store().get_agent(b.id).unwrap().is_none(), "the record stays deleted");
    assert!(agents(&c, cat.id).await.iter().all(|x| x.id != a.id && x.id != b.id));
    daemon.shutdown().await;
}

/// An actor that does not stop in time never gets a second one beside it:
/// `UpdateAgent` changes nothing, `ClearRoom` leaves the agent offline.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_slow_to_stop_never_runs_twice() {
    let env = TestEnv::new();
    let linger = Arc::new(AtomicU64::new(0));
    let mut cfg = env.config(vec![Backend::Agent(Arc::new(Stubborn { linger_ms: linger.clone() }))], false);
    cfg.stop_timeout = Duration::from_millis(300);
    let (daemon, c) = env.start_cfg(cfg).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let a = spawn(&c, cat.id, spec("slowpoke", "custom:stubborn")).await;
    send(&c, a.room, "hi").await;
    wait_for(&mut events, "the answer", turn_end(a.room)).await;
    let stopped = |id: AgentId| move |e: &Event| matches!(e, Event::AgentUpserted(x) if x.id == id && x.state == AgentState::Stopped);

    // UpdateAgent: refused, the record untouched (the old actor still writes it).
    linger.store(2_500, Ordering::SeqCst);
    let err = update(&c, a.id, AgentPatch { name: Some("renamed".into()), ..Default::default() }).await.unwrap_err();
    assert_eq!(code(&err), ErrorCode::Unavailable, "{err}");
    assert!(err.to_string().contains("did not stop in time"), "{err}");
    assert_eq!(daemon.store().get_agent(a.id).unwrap().unwrap().spec.name, "slowpoke");
    assert_eq!(lifecycle_of(&c, cat.id, a.id).await, Lifecycle::Offline);
    wait_for(&mut events, "the old actor's end", stopped(a.id)).await;
    assert_eq!(daemon.store().get_agent(a.id).unwrap().unwrap().spec.name, "slowpoke");
    // Once it has ended, the change goes through (offline: nothing restarts).
    let u = update(&c, a.id, AgentPatch { name: Some("renamed".into()), ..Default::default() }).await.unwrap();
    assert_eq!(u.spec.name, "renamed");
    assert_eq!(lifecycle_of(&c, cat.id, a.id).await, Lifecycle::Offline);

    // ClearRoom: cleared, but the agent is not started beside its old actor.
    linger.store(0, Ordering::SeqCst);
    c.call(Request::AgentOn { agent: AgentRef::Id { id: a.id }, deliver: None }).await.unwrap();
    send(&c, a.room, "hi again").await;
    wait_for(&mut events, "the answer", turn_end(a.room)).await;
    linger.store(2_500, Ordering::SeqCst);
    c.call_ok(Request::ClearRoom { room: a.room }).await.unwrap();
    let h = history(&c, a.room).await;
    assert_eq!(h.len(), 1, "{h:#?}");
    assert!(h[0].author == Author::System && h[0].text().contains("did not stop in time"), "{}", h[0].text());
    assert_eq!(lifecycle_of(&c, cat.id, a.id).await, Lifecycle::Offline);
    wait_for(&mut events, "the old actor's end", stopped(a.id)).await;
    assert_eq!(lifecycle_of(&c, cat.id, a.id).await, Lifecycle::Offline, "still nothing started");
    daemon.shutdown().await;
}

/// Deleting an agent never deletes work that could not be committed (here:
/// its working copy waits on a pending merge). The files are moved to
/// `kept/` in the project's data dir and a notice says where.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn work_that_cannot_be_saved_is_kept() {
    let env = TestEnv::new();
    let (daemon, c) = env.start(vec![]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let forum = create_forum(&c, cat.id).await;
    let bob = spawn(&c, cat.id, spec("bob", "custom:mock")).await;
    let ann = spawn(&c, cat.id, spec("ann", "custom:mock")).await;
    let cid = spawn_at(&c, cat.id, spec("cid", "custom:mock"), AgentPlacement::NewForumThread { forum: forum.id, title: "Notes".into() }).await;
    let dee = spawn(&c, cat.id, spec("dee", "custom:mock")).await;

    // Bob's note reaches main, and main reaches the others' branches behind their backs.
    tool(&c, bob.id, "write_file", json!({"path": "notes.txt", "content": "bob\n"})).await;
    assert!(!tool(&c, bob.id, "commit", json!({"message": "Bob's note"})).await.is_error);
    c.call(Request::Merge { category: cat.id, branch: bob.branch.clone(), into: None }).await.unwrap();
    for x in [&ann, &cid, &dee] {
        // Its own note is already written, so its working copy does not follow the merge at once.
        tool(&c, x.id, "write_file", json!({"path": "notes.txt", "content": format!("{}\n", x.spec.name)})).await;
        c.call(Request::Merge { category: cat.id, branch: "main".into(), into: Some(x.branch.clone()) }).await.unwrap();
        // Its note races its branch: the commit waits on a merge decision.
        let o = tool(&c, x.id, "commit", json!({"message": "my note"})).await;
        // Its turn on the merge notice may have reached the decision first; either way a merge waits.
        assert!(!o.is_error || o.output.contains("waiting for a merge decision"), "{o:?}");
        wait_for(&mut events, "the merge that waits", |e| matches!(e, Event::MergePending { merge, .. } if merge.into == x.branch)).await;
        wait_for(&mut events, "its turn on the notice", turn_end(x.room)).await;
        // More work while it waits: commits are refused now.
        tool(&c, x.id, "write_file", json!({"path": "draft.txt", "content": "half done\n"})).await;
        let o = tool(&c, x.id, "commit", json!({"message": "more"})).await;
        assert!(o.is_error, "{o:?}");
    }
    // What was installed in them is compressed.
    let installed = "a line of a package\n".repeat(600_000);
    let packages = |x: &AgentInfo| x.workdir.join("node_modules/pkg/index.js");
    for x in [&ann, &cid, &dee] {
        std::fs::write(x.workdir.join(".gitignore"), "node_modules/\n").unwrap();
        std::fs::write(x.workdir.join("package.json"), "{}").unwrap();
        std::fs::create_dir_all(packages(x).parent().unwrap()).unwrap();
        std::fs::write(packages(x), &installed).unwrap();
    }
    let compress = mlc_protocol::buildstore::BuildsRequest::Compress { agent: None };
    let said = c.call(Request::Builds(compress)).await.unwrap();
    assert!(![&ann, &cid, &dee].iter().any(|x| packages(x).exists()), "{said:?}");
    let kept_dir = daemon.data_dir().join("categories").join(cat.id.to_string()).join("kept");
    let kept_of = |name: &str| -> Vec<PathBuf> {
        let prefix = format!("{name}-");
        std::fs::read_dir(&kept_dir)
            .map(|d| d.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.file_name().unwrap().to_string_lossy().starts_with(&prefix)).collect())
            .unwrap_or_default()
    };
    let read = |p: PathBuf| std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));

    // RemoveAgent: the files are moved aside, and its room (which stays) says where.
    c.call_ok(Request::RemoveAgent { id: ann.id }).await.unwrap();
    assert!(daemon.store().get_agent(ann.id).unwrap().is_none());
    assert!(!ann.workdir.exists());
    let kept = kept_of("ann");
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(read(kept[0].join("notes.txt")), "ann\n");
    assert_eq!(read(kept[0].join("draft.txt")), "half done\n");
    assert!(read(kept[0].join("node_modules/pkg/index.js")) == installed, "what was compressed is kept too");
    let notice = history(&c, ann.room).await.into_iter().rev().find(|m| m.author == Author::System).expect("a notice");
    let text = notice.text();
    assert!(text.contains("@ann") && text.contains("could not be saved") && text.contains("waiting for a merge decision"), "{text}");
    assert!(text.contains(&kept[0].display().to_string()), "{text}");

    // DeleteThread: the post is gone, so #general says it.
    let general = general(&c, cat.id).await;
    c.call_ok(Request::DeleteThread { id: cid.room.thread.expect("a post") }).await.unwrap();
    assert!(!cid.workdir.exists());
    let kept = kept_of("cid");
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(read(kept[0].join("notes.txt")), "cid\n");
    assert_eq!(read(kept[0].join("draft.txt")), "half done\n");
    let notice = history(&c, general).await.into_iter().rev().find(|m| m.author == Author::System).expect("a notice in #general");
    let text = notice.text();
    assert!(text.contains("@cid") && text.contains("could not be saved") && text.contains(&kept[0].display().to_string()), "{text}");

    // Dee's compressed folder cannot be read just now: everything of hers stays where it is, and one command brings it back.
    let builds = async |what| match c.call(Request::Builds(what)).await.unwrap() {
        Response::Builds(b) => b,
        other => panic!("{other:?}"),
    };
    use mlc_protocol::buildstore::BuildsRequest;
    assert!(!packages(&dee).exists());
    let pieces = daemon.data_dir().join("builds/pieces");
    let mode = |m| std::fs::read_dir(&pieces).unwrap().for_each(|e| std::fs::set_permissions(e.unwrap().path(), std::os::unix::fs::PermissionsExt::from_mode(m)).unwrap());
    mode(0o000);
    c.call_ok(Request::RemoveAgent { id: dee.id }).await.unwrap();
    mode(0o644);
    let text = history(&c, dee.room).await.into_iter().rev().find(|m| m.author == Author::System).expect("a notice").text();
    assert!(text.contains(&format!("`mlc storage builds restore '{}'`", dee.workdir.display())), "{text}");
    let st = builds(BuildsRequest::Status).await;
    assert!(st.builds.iter().any(|b| b.agent == dee.id && b.agent_name == "a removed agent"), "{st:?}");
    let st = builds(BuildsRequest::Restore { agent: None, folder: None }).await;
    assert!(st.kept.is_empty() && read(packages(&dee)) == installed, "{:?}", st.kept);

    // Work that could be saved is still committed and its working copy removed.
    std::fs::write(bob.workdir.join("more.txt"), "more\n").unwrap();
    c.call_ok(Request::RemoveAgent { id: bob.id }).await.unwrap();
    assert!(!bob.workdir.exists() && kept_of("bob").is_empty());
    daemon.shutdown().await;
}
