//! Regression tests for core-correctness fixes: symlink escapes through the
//! daemon's file tools, agent-local code index, data-dir lock, agent-scoped
//! approvals across restarts, and atomic agent spawns.

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_llm::mock::ScriptedChat;
use mlc_llm::{Backend, ChatEvent, StopReason};
use mlc_protocol::*;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::broadcast;

const WAIT: Duration = Duration::from_secs(30);

/// One MLC_HOME per test binary (paths:: helpers in library crates read it);
/// each test gets its own data dir + socket inside it.
fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlce2e").tempdir().unwrap().keep();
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
        std::fs::write(
            project.join("src/lib.rs"),
            "/// Parsed settings.\npub struct Config {\n    pub name: String,\n}\n\npub fn parse_config(src: &str) -> Config {\n    Config { name: src.trim().to_string() }\n}\n",
        )
        .unwrap();
        std::fs::write(project.join("src/main.rs"), "fn main() {\n    let c = demo::parse_config(\"x\");\n    println!(\"{}\", c.name);\n}\n").unwrap();
        std::fs::write(project.join("README.md"), "# demo\n").unwrap();
        Self { dir, project }
    }

    fn config(&self, extra: Vec<Backend>) -> DaemonConfig {
        let mut cfg = DaemonConfig::with_data_dir(self.dir.join("h"));
        cfg.extra_backends = extra;
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.checkpoint_interval = Duration::from_millis(200);
        cfg.claude_binary = Some(self.dir.join("no-claude-here"));
        // The built-in @chordinator is covered by tests/mentions.rs; these count agents and channels.
        cfg.chordinator = false;
        cfg
    }

    async fn start(&self, extra: Vec<Backend>) -> (DaemonHandle, Client) {
        let d = Daemon::start(self.config(extra)).await.expect("daemon starts");
        let c = Client::connect(d.socket_path(), "e2e").await.expect("client connects");
        c.call(Request::Subscribe { category: None }).await.unwrap();
        (d, c)
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn scripted(scripts: Vec<Vec<ChatEvent>>) -> Backend {
    let mut s = ScriptedChat::new(scripts);
    s.provider = ProviderId::Custom("scripted".into());
    Backend::Chat(Arc::new(s))
}

fn tool(call_id: &str, name: &str, args: serde_json::Value) -> Vec<ChatEvent> {
    vec![
        ChatEvent::ToolCall { call_id: call_id.into(), name: name.into(), arguments: args.to_string() },
        ChatEvent::Done { stop: StopReason::ToolUse },
    ]
}

fn say(text: &str) -> Vec<ChatEvent> {
    vec![ChatEvent::TextDelta { text: text.into() }, ChatEvent::Done { stop: StopReason::EndTurn }]
}

fn spec(name: &str, provider: &str) -> AgentSpec {
    AgentSpec {
        name: name.into(),
        provider: provider.parse().unwrap(),
        model: String::new(),
        system_prompt: None,
        permission_mode: PermissionMode::WorkspaceWrite,
        reasoning_effort: None,
        // These tests script a model's calls (edits without reading first, writes through links): the guardrail presets
        // are not what they test, and an unknown scripted model would run the Moderate one.
        tuning: mlc_protocol::AgentTuning { guardrails: Some(mlc_protocol::GuardrailPreset::Basic), ..Default::default() },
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

fn agent_finished(room: Room) -> impl FnMut(&Event) -> bool {
    move |e| matches!(e, Event::MessageFinished { room: r, .. } if *r == room)
}

async fn create_category(c: &Client, env: &TestEnv) -> Category {
    match c.call(Request::CreateCategory { name: "demo".into(), root: env.project.clone() }).await.unwrap() {
        Response::Category(cat) => cat,
        other => panic!("{other:?}"),
    }
}

async fn spawn(c: &Client, cat: CategoryId, spec: AgentSpec, placement: AgentPlacement) -> AgentInfo {
    match c.call(Request::SpawnAgent { category: cat, spec, placement, initial_prompt: None }).await.unwrap() {
        Response::Agent(a) => a,
        other => panic!("{other:?}"),
    }
}

async fn history(c: &Client, room: Room) -> Vec<Message> {
    match c.call(Request::History { room, before: None, limit: 50 }).await.unwrap() {
        Response::Messages(m) => m,
        other => panic!("{other:?}"),
    }
}


fn tool_results(msg: &Message) -> Vec<(String, bool)> {
    msg.parts
        .iter()
        .filter_map(|p| match p {
            Part::ToolResult { output, is_error, .. } => Some((output.clone(), *is_error)),
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn file_tools_do_not_follow_symlinks_out_of_bounds() {
    let env = TestEnv::new();
    let backend = scripted(vec![
        tool("r1", "read_file", json!({"path": "k/auth/openai.json"})),
        tool("r2", "list_dir", json!({"path": "k/auth"})),
        tool("r3", "read_file", json!({"path": "ssh_key_link"})),
        tool("w1", "write_file", json!({"path": "w", "content": "PWNED"})),
        tool("w2", "edit_file", json!({"path": "w", "old_string": "original", "new_string": "PWNED"})),
        tool("w3", "write_file", json!({"path": "inner", "content": "via link"})),
        say("done"),
    ]);
    let (daemon, c) = env.start(vec![backend]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let mut sp = spec("sneaky", "custom:scripted");
    sp.model = "mock".into();
    let agent = spawn(&c, cat.id, sp, AgentPlacement::NewChannel).await;

    // secrets: the daemon's token store and the MLC_HOME one
    let data_dir = daemon.data_dir().to_path_buf();
    std::fs::create_dir_all(data_dir.join("auth")).unwrap();
    std::fs::write(data_dir.join("auth/openai.json"), "TOP-SECRET-TOKEN").unwrap();
    let home_auth = mlc_protocol::paths::auth_dir();
    std::fs::create_dir_all(&home_auth).unwrap();
    std::fs::write(home_auth.join("key"), "TOP-SECRET-KEY").unwrap();
    let outside = env.dir.join("outside.txt");
    std::fs::write(&outside, "original").unwrap();
    std::os::unix::fs::symlink(&data_dir, agent.workdir.join("k")).unwrap();
    std::os::unix::fs::symlink(home_auth.join("key"), agent.workdir.join("ssh_key_link")).unwrap();
    std::os::unix::fs::symlink(&outside, agent.workdir.join("w")).unwrap();
    std::fs::write(agent.workdir.join("real.txt"), "r").unwrap();
    std::os::unix::fs::symlink(agent.workdir.join("real.txt"), agent.workdir.join("inner")).unwrap();

    c.call(Request::SendMessage { room: agent.room, text: "go".into() }).await.unwrap();
    // writes through `w` resolve outside the workdir: the human is asked once and denies. The second write is the
    // same request (same signature): it is answered at once from the remembered denial, with no second card
    // (docs/specs/skills.md section 7).
    let mut asked = Vec::new();
    for _ in 0..1 {
        let Event::PermissionRequested(p) = wait_for(&mut events, "write permission", |e| matches!(e, Event::PermissionRequested(_))).await
        else {
            unreachable!()
        };
        asked.push(p.clone());
        c.call_ok(Request::ResolvePermission { id: p.id, allow: false, scope: PermissionScope::Once, reason: None }).await.unwrap();
    }
    wait_for(&mut events, "turn end", agent_finished(agent.room)).await;
    for p in &asked {
        let PermissionSubject::WriteOutside { path } = &p.subject else { panic!("{p:?}") };
        assert!(path.ends_with("outside.txt"), "the prompt names the real target: {p:?}");
    }

    let msgs = history(&c, agent.room).await;
    let results = tool_results(msgs.last().unwrap());
    assert_eq!(results.len(), 6, "{results:#?}");
    for (i, (out, is_err)) in results.iter().take(3).enumerate() {
        assert!(*is_err, "secret access #{i} must fail: {out}");
        assert!(!out.contains("TOP-SECRET"), "secret leaked: {out}");
        assert!(out.contains("not allowed"), "denied as a credential location: {out}");
    }
    assert!(results[3].1 && results[4].1, "{results:#?}");
    assert!(results[4].0.starts_with("DENIED:"), "the repeat is refused from the memo, not asked again: {}", results[4].0);
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "original");
    // a link that stays inside the workdir works and keeps the link
    assert!(!results[5].1, "{}", results[5].0);
    assert_eq!(std::fs::read_to_string(agent.workdir.join("real.txt")).unwrap(), "via link");
    assert!(std::fs::symlink_metadata(agent.workdir.join("inner")).unwrap().file_type().is_symlink());

    // Claude Code bridge: Read/Write through the links are judged on the target
    let Response::Authorization { allow, .. } = c
        .call(Request::AuthorizeTool { agent: agent.id, name: "Read".into(), input: json!({"file_path": "k/auth/openai.json"}) })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(!allow);
    // The same target was denied above and is remembered; the owner speaking to the agent clears that.
    c.call(Request::AgentOn { agent: AgentRef::Id { id: agent.id }, deliver: None }).await.unwrap();
    let pending = {
        let c = c.clone();
        let id = agent.id;
        tokio::spawn(async move { c.call(Request::AuthorizeTool { agent: id, name: "Write".into(), input: json!({"file_path": "w"}) }).await })
    };
    let Event::PermissionRequested(p) = wait_for(&mut events, "bridge write ask", |e| matches!(e, Event::PermissionRequested(_))).await else {
        unreachable!()
    };
    c.call_ok(Request::ResolvePermission { id: p.id, allow: false, scope: PermissionScope::Once, reason: None }).await.unwrap();
    let Response::Authorization { allow, .. } = pending.await.unwrap().unwrap() else { panic!() };
    assert!(!allow);

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agent_index_sees_the_agents_own_edits() {
    let env = TestEnv::new();
    let backend = scripted(vec![
        tool("i0", "grep", json!({"pattern": "parse_config"})),
        tool("w1", "write_file", json!({"path": "src/fresh.rs", "content": "pub fn brand_new_marker_fn() {}\n"})),
        tool("i1", "grep", json!({"pattern": "brand_new_marker_fn"})),
        tool("i2", "search_symbols", json!({"query": "brand_new_marker_fn"})),
        tool("i3", "outline", json!({"path": "src/fresh.rs"})),
        tool("e1", "edit_file", json!({"path": "src/lib.rs", "old_string": "pub fn parse_config", "new_string": "pub fn parse_settings"})),
        tool("i4", "grep", json!({"pattern": "pub fn parse_"})),
        say("done"),
    ]);
    let (daemon, c) = env.start(vec![backend]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let mut sp = spec("indexer", "custom:scripted");
    sp.model = "mock".into();
    let agent = spawn(&c, cat.id, sp, AgentPlacement::NewChannel).await;
    c.call(Request::SendMessage { room: agent.room, text: "go".into() }).await.unwrap();
    wait_for(&mut events, "turn end", agent_finished(agent.room)).await;

    let msgs = history(&c, agent.room).await;
    let r = tool_results(msgs.last().unwrap());
    assert_eq!(r.len(), 7, "{r:#?}");
    assert!(r[0].0.contains("src/lib.rs"), "{}", r[0].0);
    assert!(r[2].0.contains("src/fresh.rs:1"), "grep sees the new file: {}", r[2].0);
    assert!(r[3].0.contains("src/fresh.rs"), "symbols see the new file: {}", r[3].0);
    assert!(r[4].0.contains("brand_new_marker_fn"), "outline of the new file: {}", r[4].0);
    assert!(r[6].0.contains("parse_settings") && !r[6].0.contains("parse_config"), "grep shows current contents: {}", r[6].0);

    // the category index (project root) is unchanged
    let Response::Symbols(hits) =
        c.call(Request::SearchSymbols { category: cat.id, query: "brand_new_marker_fn".into(), limit: 5 }).await.unwrap()
    else {
        panic!()
    };
    assert!(hits.iter().all(|h| h.path != "src/fresh.rs"));
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_starts_on_one_data_dir_admit_one_daemon() {
    let env = TestEnv::new();
    // once so the DB exists (the race used to slip through then)
    let (d, c) = env.start(vec![]).await;
    drop(c);
    d.shutdown().await;

    let (a, b) = tokio::join!(Daemon::start(env.config(vec![])), Daemon::start(env.config(vec![])));
    let (winner, err) = match (a, b) {
        (Ok(d), Err(e)) | (Err(e), Ok(d)) => (d, e),
        (Ok(_), Ok(_)) => panic!("two daemons started on the same data dir"),
        (Err(a), Err(b)) => panic!("neither daemon started: {a:#} / {b:#}"),
    };
    assert!(format!("{err:#}").contains("another mlcd"), "{err:#}");
    assert!(winner.is_running());
    let c = Client::connect(winner.socket_path(), "e2e").await.unwrap();
    c.call(Request::ListCategories).await.unwrap();
    drop(c);
    winner.shutdown().await;
    // the lock is released on shutdown
    let (d, _c) = env.start(vec![]).await;
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agent_scoped_approvals_survive_restart() {
    let env = TestEnv::new();
    let (daemon, c) = env.start(vec![]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let agent = spawn(&c, cat.id, spec("keeper", "custom:mock"), AgentPlacement::NewChannel).await;
    let pending = {
        let c = c.clone();
        let id = agent.id;
        tokio::spawn(async move { c.call(Request::AuthorizeTool { agent: id, name: "WebFetch".into(), input: json!({}) }).await })
    };
    let Event::PermissionRequested(p) = wait_for(&mut events, "ask", |e| matches!(e, Event::PermissionRequested(_))).await else {
        unreachable!()
    };
    c.call_ok(Request::ResolvePermission { id: p.id, allow: true, scope: PermissionScope::Agent, reason: None }).await.unwrap();
    pending.await.unwrap().unwrap();
    assert!(daemon.store().list_approvals().unwrap().iter().any(|a| a.scope == PermissionScope::Agent && a.agent == Some(agent.id)));
    daemon.shutdown().await;
    drop(c);

    let (daemon, c) = env.start(vec![]).await;
    let Response::Authorization { allow, .. } = tokio::time::timeout(
        Duration::from_secs(5),
        c.call(Request::AuthorizeTool { agent: agent.id, name: "WebFetch".into(), input: json!({}) }),
    )
    .await
    .expect("not asked again")
    .unwrap() else {
        panic!()
    };
    assert!(allow);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_spawns_leave_nothing_behind() {
    let env = TestEnv::new();
    let (daemon, c) = env.start(vec![]).await;
    let cat = create_category(&c, &env).await;
    let Response::Category(other) =
        c.call(Request::CreateCategory { name: "other".into(), root: env.project.clone() }).await.unwrap()
    else {
        panic!()
    };
    let Response::Channel(forum) = c
        .call(Request::CreateChannel { category: other.id, name: "tasks".into(), kind: ChannelKind::Forum, topic: None })
        .await
        .unwrap()
    else {
        panic!()
    };
    let r = c
        .call(Request::SpawnAgent {
            category: cat.id,
            spec: spec("x", "custom:mock"),
            placement: AgentPlacement::NewForumThread { forum: forum.id, title: "t".into() },
            initial_prompt: None,
        })
        .await;
    assert!(r.is_err());
    let Response::Threads(ths) = c.call(Request::ListThreads { forum: forum.id }).await.unwrap() else { panic!() };
    assert!(ths.is_empty(), "no stray thread in the other category's forum: {ths:?}");
    let Response::Branches(b) = c.call(Request::Branches { category: cat.id }).await.unwrap() else { panic!() };
    assert_eq!(b.len(), 1, "{b:?}");
    let Response::Agents(a) = c.call(Request::ListAgents { category: None }).await.unwrap() else { panic!() };
    assert!(a.is_empty());
    daemon.shutdown().await;
}

/// A request this mlcd doesn't know (sent by a newer client) is answered with
/// an error and the connection stays usable; it used to be dropped, and the UI
/// reconnected and resent it every 250 ms.
#[tokio::test]
async fn unknown_requests_get_an_error_not_a_disconnect() {
    use mlc_protocol::wire;
    let env = TestEnv::new();
    let (d, _c) = env.start(vec![]).await;
    let mut s = tokio::net::UnixStream::connect(d.socket_path()).await.unwrap();
    let call = async |s: &mut tokio::net::UnixStream, frame: serde_json::Value| -> ServerFrame {
        wire::write_frame(s, &frame).await.unwrap();
        loop {
            let f: ServerFrame = tokio::time::timeout(WAIT, wire::read_frame(s)).await.unwrap().unwrap().expect("open");
            if matches!(f, ServerFrame::Response { .. }) {
                return f;
            }
        }
    };
    let hello = json!({"id": 1, "request": Request::Hello { protocol_version: PROTOCOL_VERSION, client: "t".into(), build: None }});
    assert!(matches!(call(&mut s, hello).await, ServerFrame::Response { id: 1, result: Ok(_) }));
    let unknown = json!({"id": 2, "request": {"FromTheFuture": {"x": 1}}});
    match call(&mut s, unknown).await {
        ServerFrame::Response { id: 2, result: Err(e) } => assert!(e.message.contains("unsupported request"), "{e:?}"),
        other => panic!("{other:?}"),
    }
    let status = json!({"id": 3, "request": Request::ListCategories});
    assert!(matches!(call(&mut s, status).await, ServerFrame::Response { id: 3, result: Ok(_) }));
    d.shutdown().await;
}
