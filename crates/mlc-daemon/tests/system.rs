//! The built-in "Malachite" system category: created once (idempotent across
//! restarts and renames), `#ui` channel, live KDL widgets materialized from
//! `main`, the system prompt section, and `stage_ui_build` without sub-zero.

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

/// One MLC_HOME per test binary; each test gets its own data dir inside it.
/// The system category is only created for the default data dir unless
/// `MLC_SYSTEM_CATEGORY=1`, which this binary sets.
fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcsys").tempdir().unwrap().keep();
        // SAFETY: set once, before any daemon starts, in this test binary only.
        unsafe {
            std::env::set_var("MLC_HOME", &dir);
            std::env::set_var("MLC_SYSTEM_CATEGORY", "1");
        }
        dir.canonicalize().unwrap()
    })
}

struct TestEnv {
    dir: PathBuf,
}

impl TestEnv {
    fn new() -> Self { Self { dir: tempfile::Builder::new().prefix("t").tempdir_in(home()).unwrap().keep() } }

    fn data_dir(&self) -> PathBuf { self.dir.join("h") }

    fn config(&self, extra: Vec<Backend>) -> DaemonConfig {
        let mut cfg = DaemonConfig::with_data_dir(self.data_dir());
        cfg.extra_backends = extra;
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.restore_agents = false;
        cfg.checkpoint_interval = Duration::from_millis(200);
        cfg.claude_binary = Some(self.dir.join("no-claude-here"));
        // The built-in @chordinator is covered by tests/mentions.rs; these count agents and channels.
        cfg.chordinator = false;
        cfg
    }

    async fn start(&self, extra: Vec<Backend>) -> (DaemonHandle, Client) {
        let d = tokio::time::timeout(WAIT, Daemon::start(self.config(extra))).await.expect("start in time").expect("daemon starts");
        let c = Client::connect(d.socket_path(), "system-test").await.expect("client connects");
        c.call(Request::Subscribe { category: None }).await.unwrap();
        (d, c)
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn stop(d: DaemonHandle) {
    tokio::time::timeout(WAIT, d.shutdown()).await.expect("daemon shuts down in time");
}

async fn categories(c: &Client) -> Vec<Category> {
    let Response::Categories(cats) = c.call(Request::ListCategories).await.unwrap() else { panic!() };
    cats
}

async fn channels(c: &Client, category: CategoryId) -> Vec<Channel> {
    let Response::Channels(chs) = c.call(Request::ListChannels { category }).await.unwrap() else { panic!() };
    chs
}

async fn setting(c: &Client, key: &str) -> Option<serde_json::Value> {
    let Response::Setting(v) = c.call(Request::GetSetting { key: key.into() }).await.unwrap() else { panic!() };
    v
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

/// Poll until `f` holds (the widget sync runs in the background).
async fn eventually(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while !f() {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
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

fn system_category(cats: &[Category]) -> Category {
    let sys: Vec<_> = cats.iter().filter(|c| c.root.ends_with("ui/system-root")).collect();
    assert_eq!(sys.len(), 1, "exactly one system category: {cats:#?}");
    sys[0].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn system_category_is_created_once_and_survives_restarts_and_renames() {
    let env = TestEnv::new();
    // A widget already in the root is imported into `main` and goes live on start.
    let root = env.data_dir().join("ui/system-root");
    std::fs::create_dir_all(root.join("widgets")).unwrap();
    std::fs::write(root.join("widgets/hello.kdl"), "text \"hello\"\n").unwrap();

    let (d, c) = env.start(vec![]).await;
    let data_dir = d.data_dir().to_path_buf();
    let cats = categories(&c).await;
    assert_eq!(cats.len(), 1, "{cats:#?}");
    let sys = system_category(&cats);
    assert_eq!(sys.name, "Malachite");
    assert_eq!(sys.root, data_dir.join("ui/system-root"));
    assert!(sys.root.join("README.md").is_file() && sys.root.join(mlc_agent::prompt::SYSTEM_MARKER).is_file());
    let readme = std::fs::read_to_string(sys.root.join("README.md")).unwrap();
    assert!(readme.contains("widgets/<name>.kdl"), "{readme}");
    assert_eq!(setting(&c, "system.category").await, Some(serde_json::to_value(sys.id).unwrap()));

    let chs = channels(&c, sys.id).await;
    assert_eq!(chs.len(), 1, "only #ui (no #general): {chs:#?}");
    assert_eq!(chs[0].name, "ui");
    assert_eq!(chs[0].kind, ChannelKind::Text);
    assert_eq!(chs[0].topic.as_deref(), Some("Ask for new widgets or UI changes; a task agent builds them"));
    let ui_id = chs[0].id;

    let live = data_dir.join("ui/widgets");
    eventually("hello.kdl materialized on start", || live.join("hello.kdl").is_file()).await;
    assert_eq!(std::fs::read_to_string(live.join("hello.kdl")).unwrap(), "text \"hello\"\n");

    // rename both; a restart must not create duplicates
    c.call(Request::RenameCategory { id: sys.id, name: "My UI".into() }).await.unwrap();
    c.call(Request::RenameChannel { id: ui_id, name: "widgets".into() }).await.unwrap();
    stop(d).await;

    let (d, c) = env.start(vec![]).await;
    let cats = categories(&c).await;
    assert_eq!(cats.len(), 1, "{cats:#?}");
    assert_eq!(cats[0].id, sys.id);
    assert_eq!(cats[0].name, "My UI");
    let chs = channels(&c, sys.id).await;
    assert_eq!(chs.iter().map(|c| c.id).collect::<Vec<_>>(), vec![ui_id], "{chs:#?}");
    stop(d).await;

    // a third start is still a no-op
    let (d, c) = env.start(vec![]).await;
    assert_eq!(categories(&c).await.len(), 1);
    assert_eq!(channels(&c, sys.id).await.len(), 1);
    stop(d).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn widgets_follow_main_after_merges() {
    let env = TestEnv::new();
    let mut chat = ScriptedChat::new(vec![
        tool("c1", "write_file", json!({"path": "widgets/clock.kdl", "content": "row { text \"12:00\" }\n"})),
        tool("c2", "write_file", json!({"path": "widgets/sub/ignored.kdl", "content": "x\n"})),
        tool("c3", "commit", json!({"message": "Add clock widget"})),
        tool("c4", "stage_ui_build", json!({"binary": "README.md"})),
        say("Done."),
        tool("d1", "delete_file", json!({"path": "widgets/clock.kdl"})),
        tool("d2", "commit", json!({"message": "Remove clock widget"})),
        say("Removed."),
    ]);
    chat.provider = ProviderId::Custom("scripted".into());
    let chat = Arc::new(chat);
    let (d, c) = env.start(vec![Backend::Chat(chat.clone())]).await;
    let mut events = c.events();
    let sys = system_category(&categories(&c).await);
    let ui = channels(&c, sys.id).await.into_iter().find(|c| c.name == "ui").unwrap();
    let live = d.data_dir().join("ui/widgets");

    let spec = AgentSpec {
        name: "widget-builder".into(),
        provider: "custom:scripted".parse().unwrap(),
        model: "mock".into(),
        system_prompt: None,
        permission_mode: PermissionMode::WorkspaceWrite,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    let Response::Agent(agent) = c
        .call(Request::SpawnAgent {
            category: sys.id,
            spec,
            placement: AgentPlacement::Existing { room: Room::channel(ui.id) },
            initial_prompt: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(agent.workdir.join(mlc_agent::prompt::SYSTEM_MARKER).is_file(), "the marker reaches agent workspaces");

    c.call(Request::SendMessage { room: agent.room, text: "add a clock widget".into() }).await.unwrap();
    wait_for(&mut events, "commit", |e| matches!(e, Event::Committed { category, .. } if *category == sys.id)).await;
    wait_for(&mut events, "turn end", |e| matches!(e, Event::MessageFinished { room, .. } if *room == agent.room)).await;
    assert!(!live.join("clock.kdl").exists(), "not live before the merge");

    // the system category section is in the agent's prompt
    let system = chat.requests.lock().unwrap()[0].system.clone();
    assert!(system.contains("widgets/<name>.kdl") && system.contains("stage_ui_build"), "{system}");
    // stage_ui_build reached the daemon env, which rejects a non-executable file
    let Response::Messages(msgs) = c.call(Request::History { room: agent.room, before: None, limit: 50 }).await.unwrap() else { panic!() };
    let staged = msgs
        .iter()
        .flat_map(|m| m.parts.iter())
        .find_map(|p| match p {
            Part::ToolResult { output, is_error, .. } if output.contains("not executable") => Some(*is_error),
            _ => None,
        });
    assert_eq!(staged, Some(true), "{msgs:#?}");

    let Response::Merged { conflicts, .. } =
        c.call(Request::Merge { category: sys.id, branch: agent.branch.clone(), into: None }).await.unwrap()
    else {
        panic!()
    };
    assert!(conflicts.is_empty());
    eventually("clock.kdl materialized after the merge", || live.join("clock.kdl").is_file()).await;
    assert_eq!(std::fs::read_to_string(live.join("clock.kdl")).unwrap(), "row { text \"12:00\" }\n");
    assert!(!live.join("ignored.kdl").exists() && !live.join("sub").exists(), "only widgets/*.kdl");

    // removing it from main removes the live widget
    c.call(Request::SendMessage { room: agent.room, text: "remove it".into() }).await.unwrap();
    wait_for(&mut events, "second commit", |e| matches!(e, Event::Committed { changeset, .. } if changeset.message == "Remove clock widget")).await;
    wait_for(&mut events, "turn end", |e| matches!(e, Event::MessageFinished { room, .. } if *room == agent.room)).await;
    c.call(Request::Merge { category: sys.id, branch: agent.branch.clone(), into: None }).await.unwrap();
    eventually("clock.kdl removed after the merge", || !live.join("clock.kdl").exists()).await;

    // stage_ui_build through the daemon env: path checks, then the sub-zero proxy
    let invoke = |binary: String| {
        let c = &c;
        async move {
            let r = c.call(Request::InvokeTool { agent: agent.id, name: "stage_ui_build".into(), input: json!({"binary": binary, "note": "test"}) });
            let Response::ToolOutput(out) = r.await.unwrap() else { panic!() };
            out
        }
    };
    let out = invoke("/etc/hosts".into()).await;
    assert!(out.is_error && out.output.contains("outside your workspace"), "{}", out.output);
    let bin = agent.workdir.join("target/debug/malachite-ui");
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    std::fs::write(&bin, "#!/bin/sh\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    // No sub-zero runs in this test: the request passes the checks and fails at the proxy.
    let out = invoke("target/debug/malachite-ui".into()).await;
    assert!(out.is_error, "{}", out.output);
    assert!(!out.output.contains("outside") && !out.output.contains("not executable"), "{}", out.output);

    c.call_ok(Request::StopAgent { id: agent.id }).await.unwrap();
    stop(d).await;
}
