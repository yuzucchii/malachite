//! Compressed builds that other agents of the project use (docs/specs/build-store.md §3): whoever names a path in one, or has
//! a link to it, finds it there; and one command brings everything back.
//!
//! One test function: `MLC_HOME` is process-wide.

use futures::stream::BoxStream;
use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_llm::{Backend, ChatBackend, ChatEvent, ChatRequest, LlmResult, StopReason};
use mlc_protocol::buildstore::*;
use mlc_protocol::*;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const HOUR: u64 = 3_600_000;
const WAIT: Duration = Duration::from_secs(60);

/// Answers with the turns it was given, one after the other.
#[derive(Default)]
struct Script(Mutex<VecDeque<Vec<ChatEvent>>>);

#[async_trait::async_trait]
impl ChatBackend for Script {
    fn provider(&self) -> ProviderId { ProviderId::Custom("scripted".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(mlc_llm::mock::mock_models(&self.provider())) }
    async fn stream(&self, _: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
        let done = || vec![ChatEvent::TextDelta { text: "done".into() }, ChatEvent::Done { stop: StopReason::EndTurn }];
        let next = self.0.lock().unwrap().pop_front().unwrap_or_else(done);
        Ok(Box::pin(futures::stream::iter(next.into_iter().map(Ok))))
    }
}

struct Rig {
    daemon: DaemonHandle,
    c: Client,
    chat: Arc<Script>,
    host: AgentInfo,
    guest: AgentInfo,
}

async fn start(dir: &Path, chat: &Arc<Script>) -> (DaemonHandle, Client) {
    let mut cfg = DaemonConfig::with_data_dir(dir.join("h"));
    cfg.extra_backends = vec![Backend::Chat(chat.clone())];
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = mlc_policy::sandbox::there_for_a_test();
    cfg.allow_network = false;
    cfg.subzero = false;
    cfg.claude_binary = Some(dir.join("no-claude-here"));
    let d = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(d.socket_path(), "builds").await.expect("client connects");
    // Without a sandbox a command that makes a link is a question; it is not what this is about.
    if !mlc_policy::sandbox::there_for_a_test() {
        let owner = Client::connect(d.socket_path(), "owner").await.expect("client connects");
        let mut events = d.subscribe();
        tokio::spawn(async move {
            while let Ok(e) = events.recv().await {
                if let Event::PermissionRequested(p) = e {
                    _ = owner.call(Request::ResolvePermission { id: p.id, allow: true, scope: PermissionScope::Once, reason: None }).await;
                }
            }
        });
    }
    (d, c)
}

async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let end = tokio::time::Instant::now() + WAIT;
    while !f() {
        assert!(tokio::time::Instant::now() < end, "never: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

impl Rig {
    async fn tool(&self, name: &str, input: Value) -> String {
        let r = tokio::time::timeout(WAIT, self.c.call(Request::InvokeTool { agent: self.guest.id, name: name.into(), input })).await;
        let Response::ToolOutput(out) = r.expect("no question is asked").unwrap() else { panic!() };
        out.output
    }
    async fn bash(&self, command: &str) -> String { self.tool("bash", json!({"command": command})).await }
    async fn may(&self, name: &str, input: Value) {
        let r = tokio::time::timeout(WAIT, self.c.call(Request::AuthorizeTool { agent: self.guest.id, name: name.into(), input })).await;
        let Response::Authorization { allow, message, .. } = r.expect("no question is asked").unwrap() else { panic!() };
        assert!(allow, "{message:?}");
    }
    async fn ask(&self, what: BuildsRequest) -> BuildsStatus {
        let Response::Builds(s) = self.c.call(Request::Builds(what)).await.unwrap() else { panic!() };
        s
    }
    async fn set(&self, key: &str, value: Value) { self.c.call_ok(Request::SetSetting { key: key.into(), value }).await.unwrap(); }
    fn packages(&self) -> PathBuf { self.host.workdir.join("web/node_modules") }
    async fn compress(&self) {
        let st = self.ask(BuildsRequest::Compress { agent: None }).await;
        assert!(!self.packages().exists(), "{st:?}");
    }
    async fn restarted(self, dir: &Path) -> Rig {
        self.daemon.shutdown().await;
        let (daemon, c) = start(dir, &self.chat).await;
        Rig { daemon, c, ..self }
    }
    /// They were last active so many hours ago; mlcd reads that when it starts.
    async fn rested(self, dir: &Path, host: u64, guest: u64) -> Rig {
        for (a, hours) in [(&self.host, host), (&self.guest, guest)] {
            let then = now_ms() - hours * HOUR;
            self.daemon.store().update_agent(a.id, |a| a.created_ms = then).unwrap();
            self.daemon.store().set_agent_active(a.id, then).unwrap();
        }
        self.restarted(dir).await
    }
}

#[test]
fn builds_are_there_for_every_agent_that_uses_them() {
    // Not in `/tmp` on Linux: of that a command sees only its own.
    let at = if cfg!(target_os = "linux") { PathBuf::from(env!("CARGO_TARGET_TMPDIR")) } else { std::env::temp_dir() };
    let home = tempfile::Builder::new().prefix("mlcshared").tempdir_in(at).unwrap();
    // SAFETY: nothing else runs yet.
    unsafe { std::env::set_var("MLC_HOME", home.path()) };
    let run = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap();
    run.block_on(scenario(home.path()));
}

async fn scenario(dir: &Path) {
    let project = dir.join("proj");
    for (p, text) in [
        ("web/package.json", "{}"),
        (".gitignore", "node_modules\n/mods\n/setup.sh\n/uses.sh\n"),
        // Named by its own path only: what it needs lies beside it.
        ("web/run.sh", "cat \"$(dirname \"$0\")/node_modules/left-pad/index.js\"\n"),
    ] {
        std::fs::create_dir_all(project.join(p).parent().unwrap()).unwrap();
        std::fs::write(project.join(p), text).unwrap();
    }
    let chat = Arc::new(Script::default());
    let (daemon, c) = start(dir, &chat).await;
    let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root: project.clone() }).await.unwrap() else { panic!() };
    let spawn = async |name: &str| {
        let spec = AgentSpec {
            name: name.into(),
            provider: "custom:scripted".parse().unwrap(),
            model: "mock".into(),
            system_prompt: None,
            permission_mode: PermissionMode::FullAuto,
            reasoning_effort: None,
            tuning: Default::default(),
        };
        let Response::Agent(a) = c.call(Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() else { panic!() };
        a
    };
    let (host, guest) = (spawn("host").await, spawn("guest").await);
    let mut r = Rig { daemon, c, chat, host, guest };
    let packages = r.packages();
    std::fs::create_dir_all(packages.join("left-pad")).unwrap();
    std::fs::write(packages.join("left-pad/big.js"), "a line of a package\n".repeat(600_000)).unwrap();
    std::fs::write(packages.join("left-pad/index.js"), "module.exports = 1\n").unwrap();
    let (web, id) = (r.host.workdir.join("web").display().to_string(), r.host.id.to_string());
    let index = format!("{web}/node_modules/left-pad/index.js");
    let mine = r.guest.workdir.clone();

    // ── by a path: a file, the folder it is in, a program that lies beside it, a program that says the path itself ──
    for (command, says) in [
        (format!("cat '{index}'"), "module.exports = 1"),
        (format!("cat ../{id}/web/node_modules/left-pad/index.js"), "module.exports = 1"),
        (format!("cd ../{id} && cat web/node_modules/left-pad/index.js"), "module.exports = 1"),
        (format!("ls '{web}'"), "node_modules"),
        ("ls ../*/web".to_string(), "node_modules"),
        (format!("sh '{web}/run.sh'"), "module.exports = 1"),
        (format!("D=..; sh -c \"wc -l < $D/{id}/web/node_modules/left-pad/index.js\""), "1"),
    ] {
        r.compress().await;
        let out = r.bash(&command).await;
        assert!(out.contains(says) && packages.exists(), "{command}: {out}");
    }
    r.compress().await;
    let out = r.tool("run_code", json!({"title": "t", "language": "perl", "code": format!("open(my $f, '<', '{index}') or die $!; print <$f>;")})).await;
    assert!(out.contains("module.exports = 1"), "{out}");
    // What has nothing to do with it leaves it as it is.
    r.compress().await;
    r.bash("ls && cat web/package.json && sh -c 'echo x'").await;
    r.bash(&format!("cat '{web}/package.json'")).await;
    assert!(!packages.exists());

    // ── by a file tool ──
    assert!(r.tool("list_dir", json!({"path": web})).await.starts_with("node_modules/"), "a list says that it is there");
    assert!(!packages.exists());
    let out = r.tool("read_file", json!({"path": index})).await;
    assert!(out.contains("module.exports = 1"), "{out}");
    for (name, input) in [("Read", json!({"file_path": index})), ("Glob", json!({"path": web, "pattern": "node_modules/*/*.js"})), ("Bash", json!({"command": format!("node '{web}/x.js'")}))] {
        r.compress().await;
        r.may(name, input).await;
        assert!(packages.exists(), "{name}");
    }
    // Claude Code runs the command itself: until that has begun and ended, nothing is taken from it.
    let used = |st: &BuildsStatus| st.kept.iter().any(|k| k == "The node build of host stays as it is: guest is at work and uses it.");
    assert!(used(&r.ask(BuildsRequest::Compress { agent: None }).await) && packages.exists());
    let end = tokio::time::Instant::now() + WAIT;
    while used(&r.ask(BuildsRequest::Compress { agent: None }).await) {
        assert!(tokio::time::Instant::now() < end);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    r.bash(&format!("cat '{index}'")).await;

    // ── a link that is made while it is compressed, and one that was there before ──
    r.compress().await;
    let out = r.bash(&format!("ln -s ../{id}/web/node_modules mods && cat mods/left-pad/index.js")).await;
    assert!(out.contains("module.exports = 1"), "{out}");
    std::fs::write(mine.join("uses.sh"), "cat mods/left-pad/index.js\n").unwrap();
    for restart in [false, true] {
        for command in ["cat mods/left-pad/index.js", "ls mods/left-pad", "sh uses.sh"] {
            r.compress().await;
            if restart {
                r = r.restarted(dir).await;
            }
            let out = r.bash(command).await;
            assert!(out.contains("index.js") || out.contains("module.exports = 1"), "{command}: {out}");
            assert!(packages.exists());
        }
        r.compress().await;
        let out = r.tool("read_file", json!({"path": "mods/left-pad/index.js"})).await;
        assert!(out.contains("module.exports = 1"), "{out}");
    }

    // ── while an agent with a link to it works, it stays ──
    // (Only the link says so: since the restart it did not come for it.)
    r.bash("sh uses.sh").await;
    r = r.restarted(dir).await;
    let call = ChatEvent::ToolCall { call_id: "c".into(), name: "bash".into(), arguments: json!({"command": "touch working && sleep 4"}).to_string() };
    r.chat.0.lock().unwrap().push_back(vec![call, ChatEvent::Done { stop: StopReason::ToolUse }]);
    r.c.call(Request::SendMessage { room: r.guest.room, text: "go on".into() }).await.unwrap();
    wait_until("the guest works", || mine.join("working").exists()).await;
    let st = r.ask(BuildsRequest::Compress { agent: None }).await;
    assert!(packages.exists() && used(&st), "{st:?}");
    let st = r.ask(BuildsRequest::Delete { agents: vec![r.host.id] }).await;
    assert!(packages.exists() && st.kept.iter().any(|k| k.contains("guest is at work and uses it")), "{st:?}");

    // ── and it was used when the one with the link was last active: an hour after both, it is compressed ──
    wait_until("the guest rests", || matches!(r.daemon.store().get_agent(r.guest.id).unwrap().unwrap().state, AgentState::Idle | AgentState::Finished { .. })).await;
    r = r.rested(dir, 3, 0).await;
    r.set(DELETE_AFTER_SETTING, json!(300)).await;
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert!(packages.exists(), "the guest was active just now");
    r = r.rested(dir, 3, 3).await;
    r.set(DELETE_AFTER_SETTING, Value::Null).await;
    wait_until("it is compressed", || !packages.exists()).await;

    // ── one command for the owner: a folder, the one around it, or everything; and it stays then ──
    r.set(LEVEL_SETTING, json!("small")).await;
    r.compress().await;
    let st = r.ask(BuildsRequest::Restore { agent: Some(r.host.id), folder: None }).await;
    assert!(packages.exists() && st.kept.is_empty(), "{st:?}");
    let restore = |folder: Option<PathBuf>| BuildsRequest::Restore { agent: None, folder };
    for folder in [Some(packages.join("left-pad")), Some(r.host.workdir.clone()), Some(mine.join("mods")), None] {
        r.compress().await;
        let st = r.ask(restore(folder.clone())).await;
        assert!(packages.join("left-pad/index.js").exists() && st.kept.is_empty(), "{folder:?}: {st:?}");
    }
    r.set(DELETE_AFTER_SETTING, json!(300)).await;
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert!(packages.exists(), "\"small\" does not take it away again at once");
    let st = r.ask(restore(Some(mine.join("nothing")))).await;
    assert!(st.kept[0].starts_with("Nothing at ") && st.kept[0].ends_with(" is compressed."), "{st:?}");
    r.daemon.shutdown().await;
}
