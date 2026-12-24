//! End-to-end: start the daemon in-process on a temp data dir + socket and
//! drive it through `mlc_client`, like the CLI and the UI do.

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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn category_channels_index_policy_and_mock_agent() {
    let env = TestEnv::new();
    let (daemon, c) = env.start(vec![]).await;
    let mut events = c.events();

    let cat = create_category(&c, &env).await;
    assert_eq!(cat.root, env.project.canonicalize().unwrap());
    let Response::Categories(cats) = c.call(Request::ListCategories).await.unwrap() else { panic!() };
    assert_eq!(cats.len(), 1);

    // channels, forum, thread
    let Response::Channel(forum) = c
        .call(Request::CreateChannel { category: cat.id, name: "tasks".into(), kind: ChannelKind::Forum, topic: None })
        .await
        .unwrap()
    else {
        panic!()
    };
    let Response::Thread(th) =
        c.call(Request::CreateThread { forum: forum.id, title: "fix bug".into(), tags: vec!["bug".into()] }).await.unwrap()
    else {
        panic!()
    };
    let Response::Channels(chs) = c.call(Request::ListChannels { category: cat.id }).await.unwrap() else { panic!() };
    let names: Vec<_> = chs.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["general", "tasks"]);
    let Response::Threads(ths) = c.call(Request::ListThreads { forum: forum.id }).await.unwrap() else { panic!() };
    assert_eq!(ths[0].id, th.id);
    // A forum itself is not a room.
    assert!(c.call(Request::SendMessage { room: Room::channel(forum.id), text: "x".into() }).await.is_err());

    // index
    let Response::IndexStats(stats) = c.call(Request::Reindex { category: cat.id }).await.unwrap() else { panic!() };
    assert!(stats.files >= 2, "{stats:?}");
    let Response::Symbols(hits) =
        c.call(Request::SearchSymbols { category: cat.id, query: "parse_config".into(), limit: 10 }).await.unwrap()
    else {
        panic!()
    };
    assert!(hits.iter().any(|h| h.name == "parse_config" && h.path == "src/lib.rs"), "{hits:?}");
    let Response::RepoMap { text, tokens } =
        c.call(Request::RepoMap { category: cat.id, budget_tokens: 1000, focus: Some("config".into()) }).await.unwrap()
    else {
        panic!()
    };
    assert!(text.contains("parse_config") && tokens > 0 && tokens <= 1000, "{text}");
    let Response::GrepHits(g) = c.call(Request::Grep { category: cat.id, pattern: "Config \\{".into(), limit: 10 }).await.unwrap()
    else {
        panic!()
    };
    assert!(!g.is_empty());

    // policy dry-run
    let Response::Decision(d) = c.call(Request::CheckCommand { category: cat.id, command: "rm -rf src".into() }).await.unwrap() else {
        panic!()
    };
    assert!(matches!(d, PolicyDecision::Deny { .. }), "{d:?}");
    let Response::Decision(d) = c.call(Request::CheckCommand { category: cat.id, command: "cargo test".into() }).await.unwrap() else {
        panic!()
    };
    assert_eq!(d, PolicyDecision::Allow);

    // mock agent: streamed reply + persisted history
    let agent = spawn(&c, cat.id, spec("Echo Bot", "custom:mock"), AgentPlacement::NewChannel).await;
    assert_eq!(agent.state, AgentState::Idle);
    assert!(agent.branch.starts_with("agent/echo-bot-"), "{}", agent.branch);
    assert_eq!(agent.spec.model, "mock");
    assert!(agent.workdir.join("src/lib.rs").exists(), "workdir materialized");
    // Its files are clones of entries in the data dir's shared cache.
    let fp = mlc_vcs::ObjectId::compute(mlc_vcs::ObjectKind::Blob, b"# demo\n").to_hex();
    assert!(env.dir.join("h/cache/fp").join(&fp[..2]).join(&fp).is_file(), "shared working-copy cache");
    let room = agent.room;
    let Response::Message(sent) = c.call(Request::SendMessage { room, text: "hello there".into() }).await.unwrap() else { panic!() };
    assert_eq!(sent.author, Author::Human);
    let mut saw_delta = false;
    wait_for(&mut events, "agent reply", |e| {
        if matches!(e, Event::MessageDelta { room: r, .. } if *r == room) {
            saw_delta = true;
        }
        matches!(e, Event::MessageFinished { room: r, status: MessageStatus::Complete, .. } if *r == room)
    })
    .await;
    assert!(saw_delta, "streamed deltas");
    let msgs = history(&c, room).await;
    assert_eq!(msgs.len(), 2, "{msgs:#?}");
    assert_eq!(msgs[0].text(), "hello there");
    assert_eq!(msgs[1].author, Author::Agent(agent.id));
    assert_eq!(msgs[1].status, MessageStatus::Complete);
    assert!(msgs[1].text().contains("echo: hello there"), "{:?}", msgs[1]);
    // and in the store itself (not only the live overlay)
    let stored = daemon.store().get_message(msgs[1].id).unwrap().unwrap();
    assert_eq!(stored.status, MessageStatus::Complete);

    // tools for the MCP bridge
    let Response::Tools(tools) = c.call(Request::ListTools { agent: agent.id }).await.unwrap() else { panic!() };
    // Everything except `delegate` (offered only when a subscription CLI is installed: none in tests) and, without a
    // Brave or Firecrawl key, `web_search`. `web_fetch` is always offered: with no key it is a guarded plain GET
    // (spec providers.md §8). A key exported in the developer's environment turns `web_search` on, so the test
    // follows what the daemon says instead of assuming a clean environment.
    assert!(tools.iter().any(|t| t.name == "web_fetch"));
    let search = tools.iter().any(|t| t.name == "web_search");
    // `goal_done` only while the agent has a goal (autonomy.md §3.3): none here. The workflow tools only on Pragma.
    let workflow = ["run_workflow", "steer_workflow", "workflow_status", "cancel_workflow"];
    assert!(workflow.iter().all(|t| mlc_agent::ALL_TOOLS.contains(t)));
    assert!(!tools.iter().any(|t| workflow.contains(&t.name.as_str())));
    // The language server tools only in a Rust or Swift project.
    assert_eq!(tools.len(), mlc_agent::ALL_TOOLS.len() - 1 - usize::from(!search) - 1 - workflow.len() - mlc_agent::LSP_TOOLS.len());
    assert!(!tools.iter().any(|t| t.name == "goal_done"));
    assert!(!tools.iter().any(|t| t.name == "delegate"));
    assert!(tools.iter().any(|t| t.name == "finish_task"));
    let Response::ToolOutput(out) = c
        .call(Request::InvokeTool { agent: agent.id, name: "search_symbols".into(), input: json!({"query": "parse_config"}) })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(!out.is_error && out.output.contains("src/lib.rs"), "{out:?}");
    let Response::ToolOutput(out) =
        c.call(Request::InvokeTool { agent: agent.id, name: "vcs_status".into(), input: json!({}) }).await.unwrap()
    else {
        panic!()
    };
    assert!(out.output.contains("Clean"), "{out:?}");

    // VCS
    let Response::Branches(b) = c.call(Request::Branches { category: cat.id }).await.unwrap() else { panic!() };
    assert!(b.iter().any(|b| b.name == "main") && b.iter().any(|b| b.name == agent.branch && b.owner == Some(agent.id)), "{b:?}");
    let Response::Log(log) = c.call(Request::Log { category: cat.id, branch: None, limit: 10 }).await.unwrap() else { panic!() };
    assert_eq!(log.len(), 1, "import commit");

    // models + auth
    let Response::Models(models) = c.call(Request::ListModels { provider: Some("custom:mock".parse().unwrap()) }).await.unwrap()
    else {
        panic!()
    };
    assert_eq!(models[0].id, "mock");
    let Response::AuthStatus(st) = c.call(Request::AuthStatus).await.unwrap() else { panic!() };
    assert!(st.iter().any(|s| s.provider == ProviderId::OpenAi && s.state == AuthState::SignedOut), "{st:?}");
    assert!(st.iter().any(|s| s.provider == ProviderId::ClaudeCode));
    assert!(c.call(Request::Login { provider: ProviderId::ClaudeCode }).await.is_err());

    // settings
    c.call_ok(Request::SetSetting { key: "ui.layout".into(), value: json!({"a": 1}) }).await.unwrap();
    let Response::Setting(v) = c.call(Request::GetSetting { key: "ui.layout".into() }).await.unwrap() else { panic!() };
    assert_eq!(v, Some(json!({"a": 1})));

    // permission mode + stop
    c.call_ok(Request::SetPermissionMode { agent: agent.id, mode: PermissionMode::ReadOnly }).await.unwrap();
    wait_for(&mut events, "mode change", |e| {
        matches!(e, Event::AgentUpserted(a) if a.id == agent.id && a.spec.permission_mode == PermissionMode::ReadOnly)
    })
    .await;
    c.call_ok(Request::StopAgent { id: agent.id }).await.unwrap();
    let Response::Agents(agents) = c.call(Request::ListAgents { category: Some(cat.id) }).await.unwrap() else { panic!() };
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].state, AgentState::Stopped);
    assert_eq!(agents[0].spec.permission_mode, PermissionMode::ReadOnly);

    // deleting the channel removes the agent
    c.call_ok(Request::DeleteChannel { id: room.channel }).await.unwrap();
    wait_for(&mut events, "agent removed", |e| matches!(e, Event::AgentRemoved { id, .. } if *id == agent.id)).await;
    let Response::Agents(agents) = c.call(Request::ListAgents { category: Some(cat.id) }).await.unwrap() else { panic!() };
    assert!(agents.is_empty());

    c.call_ok(Request::DeleteCategory { id: cat.id }).await.unwrap();
    let Response::Categories(cats) = c.call(Request::ListCategories).await.unwrap() else { panic!() };
    assert!(cats.is_empty());

    c.call_ok(Request::Shutdown).await.unwrap();
    tokio::time::timeout(WAIT, daemon.wait()).await.expect("daemon stops on Shutdown");
    assert!(!daemon.socket_path().exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scripted_agent_writes_file_and_commits() {
    let env = TestEnv::new();
    let backend = scripted(vec![
        tool("c1", "write_file", json!({"path": "notes/hello.txt", "content": "hi\n"})),
        tool("c2", "commit", json!({"message": "Add hello note"})),
        say("All done."),
    ]);
    let (daemon, c) = env.start(vec![backend]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let Response::Channel(forum) = c
        .call(Request::CreateChannel { category: cat.id, name: "tasks".into(), kind: ChannelKind::Forum, topic: None })
        .await
        .unwrap()
    else {
        panic!()
    };
    let mut sp = spec("writer", "custom:scripted");
    sp.model = "mock".into();
    let agent = spawn(&c, cat.id, sp, AgentPlacement::NewForumThread { forum: forum.id, title: "write a note".into() }).await;
    assert!(agent.room.thread.is_some());
    let Response::Threads(ths) = c.call(Request::ListThreads { forum: forum.id }).await.unwrap() else { panic!() };
    assert_eq!(ths.len(), 1);
    assert_eq!(ths[0].title, "write a note");

    c.call(Request::SendMessage { room: agent.room, text: "please write a note".into() }).await.unwrap();
    let committed = wait_for(&mut events, "commit", |e| matches!(e, Event::Committed { .. })).await;
    let Event::Committed { changeset, .. } = committed else { unreachable!() };
    assert_eq!(changeset.message, "Add hello note");
    assert_eq!(changeset.author, Author::Agent(agent.id));
    wait_for(&mut events, "turn end", agent_finished(agent.room)).await;

    assert_eq!(std::fs::read_to_string(agent.workdir.join("notes/hello.txt")).unwrap(), "hi\n");
    let Response::Log(log) = c.call(Request::Log { category: cat.id, branch: Some(agent.branch.clone()), limit: 10 }).await.unwrap() else {
        panic!()
    };
    assert_eq!(log[0].message, "Add hello note", "{log:#?}");
    let Response::Diff(diff) = c.call(Request::Diff { category: cat.id, changeset: log[0].id }).await.unwrap() else { panic!() };
    assert!(diff.iter().any(|f| f.path == "notes/hello.txt" && f.kind == FileChangeKind::Added), "{diff:?}");

    // the message shows the tool calls and the final text
    let msgs = history(&c, agent.room).await;
    let reply = msgs.last().unwrap();
    assert!(reply.parts.iter().any(|p| matches!(p, Part::ToolCall { name, .. } if name == "write_file")), "{reply:#?}");
    assert!(reply.text().contains("All done."));

    // merge into main
    let Response::Merged { conflicts, .. } =
        c.call(Request::Merge { category: cat.id, branch: agent.branch.clone(), into: None }).await.unwrap()
    else {
        panic!()
    };
    assert!(conflicts.is_empty());
    let Response::Log(main_log) = c.call(Request::Log { category: cat.id, branch: None, limit: 10 }).await.unwrap() else { panic!() };
    assert!(main_log.len() >= 2);
    let head = main_log[0].id;
    let Response::Branches(b) = c.call(Request::Branches { category: cat.id }).await.unwrap() else { panic!() };
    assert_eq!(b.iter().find(|b| b.name == "main").unwrap().head, head);

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bash_permission_ask_and_resolve() {
    let env = TestEnv::new();
    let backend = scripted(vec![tool("b1", "bash", json!({"command": "frobnicate-xyz --now"})), say("ran it")]);
    let (daemon, c) = env.start(vec![backend]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let mut sp = spec("runner", "custom:scripted");
    sp.model = "mock".into();
    let agent = spawn(&c, cat.id, sp, AgentPlacement::NewChannel).await;

    c.call(Request::SendMessage { room: agent.room, text: "run it".into() }).await.unwrap();
    let ev = wait_for(&mut events, "permission request", |e| matches!(e, Event::PermissionRequested(_))).await;
    let Event::PermissionRequested(req) = ev else { unreachable!() };
    assert_eq!(req.agent, agent.id);
    assert!(matches!(&req.subject, PermissionSubject::Command { command, .. } if command == "frobnicate-xyz --now"));
    let Response::Permissions(p) = c.call(Request::ListPermissions { category: Some(cat.id) }).await.unwrap() else { panic!() };
    assert_eq!(p.len(), 1);
    let Response::Agents(a) = c.call(Request::ListAgents { category: Some(cat.id) }).await.unwrap() else { panic!() };
    assert!(matches!(a[0].state, AgentState::AwaitingPermission { request } if request == req.id), "{:?}", a[0].state);

    c.call_ok(Request::ResolvePermission { id: req.id, allow: true, scope: PermissionScope::Category, reason: None }).await.unwrap();
    wait_for(&mut events, "resolution", |e| matches!(e, Event::PermissionResolved(p) if p.id == req.id)).await;
    wait_for(&mut events, "turn end", agent_finished(agent.room)).await;

    let msgs = history(&c, agent.room).await;
    let reply = msgs.last().unwrap();
    assert!(reply.parts.iter().any(|p| matches!(p, Part::ToolResult { .. })), "{reply:#?}");
    assert!(
        reply.parts.iter().any(|p| matches!(p, Part::Permission { request } if request.resolution == PermissionResolution::Allowed { scope: PermissionScope::Category })),
        "{reply:#?}"
    );
    let Response::Permissions(p) = c.call(Request::ListPermissions { category: None }).await.unwrap() else { panic!() };
    assert!(p.is_empty());
    // the category approval is persisted and applies to everyone in the category
    assert!(daemon.store().list_approvals().unwrap().iter().any(|a| a.scope == PermissionScope::Category));
    let Response::Decision(d) =
        c.call(Request::CheckCommand { category: cat.id, command: "frobnicate-xyz --now".into() }).await.unwrap()
    else {
        panic!()
    };
    assert_eq!(d, PolicyDecision::Allow);
    // resolving twice is a conflict
    assert!(c.call(Request::ResolvePermission { id: req.id, allow: false, scope: PermissionScope::Once, reason: None }).await.is_err());

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn authorize_tool_bridge() {
    let env = TestEnv::new();
    let (daemon, c) = env.start(vec![]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let agent = spawn(&c, cat.id, spec("cc", "custom:mock"), AgentPlacement::NewChannel).await;

    let auth = |name: &str, input: serde_json::Value| Request::AuthorizeTool { agent: agent.id, name: name.into(), input };
    let Response::Authorization { allow, message, .. } = c.call(auth("Bash", json!({"command": "rm -rf src"}))).await.unwrap() else {
        panic!()
    };
    let message = message.unwrap();
    assert!(!allow && message.starts_with("`rm` is blocked here. Instead:") && message.contains("mcp__malachite__delete_file"), "{message}");
    let Response::Authorization { allow, updated_input, .. } =
        c.call(auth("Bash", json!({"command": "cargo build"}))).await.unwrap()
    else {
        panic!()
    };
    assert!(allow);
    assert_eq!(updated_input, Some(json!({"command": "cargo build"})));
    let Response::Authorization { allow, .. } = c.call(auth("Edit", json!({"file_path": "src/lib.rs"}))).await.unwrap() else { panic!() };
    assert!(allow);
    let Response::Authorization { allow, .. } = c.call(auth("mcp__malachite__grep", json!({}))).await.unwrap() else { panic!() };
    assert!(allow);

    // Unknown tool → asks; deny it.
    let c2 = c.clone();
    let req = auth("WebFetch", json!({"url": "https://example.com"}));
    let pending = tokio::spawn(async move { c2.call(req).await });
    let Event::PermissionRequested(p) = wait_for(&mut events, "ask", |e| matches!(e, Event::PermissionRequested(_))).await else {
        unreachable!()
    };
    c.call_ok(Request::ResolvePermission { id: p.id, allow: false, scope: PermissionScope::Once, reason: Some("no web".into()) })
        .await
        .unwrap();
    let Response::Authorization { allow, message, .. } = pending.await.unwrap().unwrap() else { panic!() };
    assert!(!allow && message.unwrap().contains("no web"));

    // The owner said no to this exact request: asked again it is answered at once, with no new card (anti-loop,
    // docs/specs/skills.md section 7). Speaking to the agent (here: bringing it online again) forgets the denial.
    let Response::Authorization { allow, message, .. } =
        tokio::time::timeout(Duration::from_secs(5), c.call(auth("WebFetch", json!({"url": "https://example.com"})))).await.unwrap().unwrap()
    else {
        panic!()
    };
    assert!(!allow && message.as_deref().is_some_and(|m| m.starts_with("DENIED:") && m.contains("no web")), "{message:?}");
    c.call(Request::AgentOn { agent: AgentRef::Id { id: agent.id }, deliver: None }).await.unwrap();

    // Ask again; allow for the agent → later calls pass without asking.
    let c2 = c.clone();
    let req = auth("WebFetch", json!({"url": "https://example.com"}));
    let pending = tokio::spawn(async move { c2.call(req).await });
    let Event::PermissionRequested(p) = wait_for(&mut events, "ask", |e| matches!(e, Event::PermissionRequested(_))).await else {
        unreachable!()
    };
    c.call_ok(Request::ResolvePermission { id: p.id, allow: true, scope: PermissionScope::Agent, reason: None }).await.unwrap();
    let Response::Authorization { allow, .. } = pending.await.unwrap().unwrap() else { panic!() };
    assert!(allow);
    let Response::Authorization { allow, .. } =
        tokio::time::timeout(Duration::from_secs(5), c.call(auth("WebFetch", json!({"url": "https://x"})))).await.unwrap().unwrap()
    else {
        panic!()
    };
    assert!(allow);

    // Claude Code's own web search needs no card (docs/specs/capabilities.md §8).
    let Response::Authorization { allow, .. } = c.call(auth("WebSearch", json!({"query": "x"}))).await.unwrap() else { panic!() };
    assert!(allow);

    // A client that disconnects while waiting expires its request.
    let c3 = Client::connect(daemon.socket_path(), "bridge").await.unwrap();
    let req = auth("SomeNewClaudeTool", json!({"query": "x"}));
    let c3b = c3.clone();
    let task = tokio::spawn(async move { c3b.call(req).await });
    let Event::PermissionRequested(p) = wait_for(&mut events, "ask", |e| matches!(e, Event::PermissionRequested(_))).await else {
        unreachable!()
    };
    task.abort();
    drop(c3);
    let Event::PermissionResolved(r) =
        wait_for(&mut events, "expiry", |e| matches!(e, Event::PermissionResolved(r) if r.id == p.id)).await
    else {
        unreachable!()
    };
    assert!(matches!(r.resolution, PermissionResolution::Denied { .. }));

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_recovers_state() {
    let env = TestEnv::new();
    let (daemon, c) = env.start(vec![]).await;
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let live = spawn(&c, cat.id, spec("keeper", "custom:mock"), AgentPlacement::NewChannel).await;
    let stopped = spawn(&c, cat.id, spec("quitter", "custom:mock"), AgentPlacement::NewChannel).await;
    c.call(Request::SendMessage { room: live.room, text: "first".into() }).await.unwrap();
    wait_for(&mut events, "reply", agent_finished(live.room)).await;
    c.call_ok(Request::StopAgent { id: stopped.id }).await.unwrap();

    // Category-wide approval through the AuthorizeTool bridge.
    let c2 = c.clone();
    let req = Request::AuthorizeTool { agent: live.id, name: "WebFetch".into(), input: json!({}) };
    let pending = tokio::spawn(async move { c2.call(req).await });
    let Event::PermissionRequested(p) = wait_for(&mut events, "ask", |e| matches!(e, Event::PermissionRequested(_))).await else {
        unreachable!()
    };
    c.call_ok(Request::ResolvePermission { id: p.id, allow: true, scope: PermissionScope::Category, reason: None }).await.unwrap();
    pending.await.unwrap().unwrap();

    // A second daemon cannot take the same socket.
    assert!(Daemon::start(env.config(vec![])).await.is_err());

    daemon.shutdown().await;
    drop(c);

    let (daemon, c) = env.start(vec![]).await;
    let mut events = c.events();
    let Response::Categories(cats) = c.call(Request::ListCategories).await.unwrap() else { panic!() };
    assert_eq!(cats.len(), 1);
    let Response::Agents(agents) = c.call(Request::ListAgents { category: Some(cat.id) }).await.unwrap() else { panic!() };
    let get = |id| agents.iter().find(|a| a.id == id).unwrap().clone();
    assert_eq!(get(live.id).state, AgentState::Idle);
    assert_eq!(get(stopped.id).state, AgentState::Stopped);
    assert_eq!(get(live.id).room, live.room);

    let msgs = history(&c, live.room).await;
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[1].status, MessageStatus::Complete);

    // the restored agent still answers
    c.call(Request::SendMessage { room: live.room, text: "second".into() }).await.unwrap();
    wait_for(&mut events, "reply after restart", agent_finished(live.room)).await;
    let msgs = history(&c, live.room).await;
    assert!(msgs.last().unwrap().text().contains("echo: second"), "{msgs:#?}");

    // approvals were reloaded
    let Response::Authorization { allow, .. } = tokio::time::timeout(
        Duration::from_secs(5),
        c.call(Request::AuthorizeTool { agent: live.id, name: "WebFetch".into(), input: json!({}) }),
    )
    .await
    .unwrap()
    .unwrap() else {
        panic!()
    };
    assert!(allow);

    // the index of the category is back
    c.call(Request::Reindex { category: cat.id }).await.unwrap();
    let Response::Symbols(hits) = c.call(Request::SearchSymbols { category: cat.id, query: "Config".into(), limit: 5 }).await.unwrap()
    else {
        panic!()
    };
    assert!(!hits.is_empty());

    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sandboxed_bash_writes_inside_workdir() {
    if !mlc_policy::sandbox::sandbox_available() {
        eprintln!("sandbox-exec unavailable; skipping");
        return;
    }
    let env = TestEnv::new();
    let backend = scripted(vec![tool("s1", "bash", json!({"command": "echo sandboxed > out.txt && cat out.txt"})), say("ok")]);
    let mut cfg = env.config(vec![backend]);
    cfg.sandbox = true;
    let daemon = Daemon::start(cfg).await.unwrap();
    let c = Client::connect(daemon.socket_path(), "e2e").await.unwrap();
    c.call(Request::Subscribe { category: None }).await.unwrap();
    let mut events = c.events();
    let cat = create_category(&c, &env).await;
    let mut sp = spec("sbx", "custom:scripted");
    sp.model = "mock".into();
    let agent = spawn(&c, cat.id, sp, AgentPlacement::NewChannel).await;
    c.call(Request::SendMessage { room: agent.room, text: "go".into() }).await.unwrap();
    wait_for(&mut events, "turn end", agent_finished(agent.room)).await;
    let msgs = history(&c, agent.room).await;
    let result = msgs
        .last()
        .unwrap()
        .parts
        .iter()
        .find_map(|p| match p {
            Part::ToolResult { output, is_error, .. } => Some((output.clone(), *is_error)),
            _ => None,
        })
        .expect("tool result");
    if result.1 && result.0.contains("sandbox_apply") {
        eprintln!("nested sandboxing is not permitted here; skipping: {}", result.0);
    } else {
        assert!(!result.1, "{}", result.0);
        assert!(result.0.contains("sandboxed"), "{}", result.0);
        assert_eq!(std::fs::read_to_string(agent.workdir.join("out.txt")).unwrap(), "sandboxed\n");
    }
    daemon.shutdown().await;
}
