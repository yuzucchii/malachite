//! Builds of agents on the disk (docs/specs/build-store.md): packed at rest, there again when a command or a file tool
//! needs them, never touched while something uses them, deleted only when the owner chose that, and gone with the agent.
//!
//! One test function: `MLC_HOME` is process-wide.

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use futures::stream::BoxStream;
use mlc_llm::{Backend, ChatBackend, ChatEvent, ChatRequest, LlmResult, StopReason};
use mlc_protocol::buildstore::*;
use mlc_protocol::*;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;

const WAIT: Duration = Duration::from_secs(60);

/// What the agent "builds": a target dir with 12 MB, parts that only speed up, an executable, and packages of a web part.
const BUILD: &str = r#"
set -e
T="$CARGO_TARGET_DIR/debug"
mkdir -p "$T/deps" "$T/incremental" web/node_modules/left-pad
if [ -f "$T/deps/lib.rlib" ]; then
  echo "nothing to do"
else
  echo "compiling"
  head -c 12000000 /dev/urandom > "$T/deps/lib.rlib"
  echo state > "$T/incremental/state"
  printf '#!/bin/sh\necho built\n' > "$T/app"
  chmod +x "$T/app"
fi
if [ ! -f web/node_modules/left-pad/index.js ]; then
  head -c 9000000 /dev/urandom > web/node_modules/left-pad/big.bin
  echo "module.exports = 1" > web/node_modules/left-pad/index.js
fi
"$T/app"
"#;

/// A tool nobody wrote a preset for.
const KC: &str = r#"
mkdir -p kout
[ -f kout/big.kx ] || head -c 9000000 /dev/urandom > kout/big.kx
date > kout/state
[ -f kout/app ] || { printf '#!/bin/sh\n' > kout/app; chmod +x kout/app; }
"#;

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
    cat: Category,
    agent: AgentInfo,
}

async fn start(dir: &Path, chat: &Arc<Script>) -> (DaemonHandle, Client) {
    let mut cfg = DaemonConfig::with_data_dir(dir.join("h"));
    cfg.extra_backends = vec![Backend::Chat(chat.clone())];
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = mlc_policy::sandbox::sandbox_available();
    cfg.allow_network = false;
    cfg.subzero = false;
    cfg.claude_binary = Some(dir.join("no-claude-here"));
    let d = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(d.socket_path(), "builds").await.expect("client connects");
    c.call(Request::Subscribe { category: None }).await.unwrap();
    (d, c)
}

impl Rig {
    /// The agent runs these tools, one after the other, and answers. The outputs come back.
    async fn turn(&self, tools: &[(&str, Value)]) -> Vec<String> {
        {
            let mut s = self.chat.0.lock().unwrap();
            for (i, (name, args)) in tools.iter().enumerate() {
                s.push_back(vec![ChatEvent::ToolCall { call_id: format!("c{i}"), name: name.to_string(), arguments: args.to_string() }, ChatEvent::Done { stop: StopReason::ToolUse }]);
            }
        }
        let before = self.outputs().await.len();
        let mut events = self.c.events();
        self.c.call(Request::SendMessage { room: self.agent.room, text: "go on".into() }).await.unwrap();
        wait_for(&mut events, |e| matches!(e, Event::MessageFinished { room, .. } if *room == self.agent.room)).await;
        self.idle().await;
        let mut all = self.outputs().await;
        let new = all.split_off(before);
        assert_eq!(new.len(), tools.len(), "{new:?}");
        new
    }

    async fn idle(&self) {
        let end = tokio::time::Instant::now() + WAIT;
        loop {
            let Response::Agents(all) = self.c.call(Request::ListAgents { category: Some(self.cat.id) }).await.unwrap() else { panic!() };
            let state = &all.iter().find(|a| a.id == self.agent.id).expect("the agent").state;
            if matches!(state, AgentState::Idle | AgentState::Finished { .. }) {
                return;
            }
            assert!(tokio::time::Instant::now() < end, "still {state:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn bash(&self, command: &str) -> String { self.turn(&[("bash", json!({"command": command}))]).await.remove(0) }

    async fn outputs(&self) -> Vec<String> {
        let Response::Messages(m) = self.c.call(Request::History { room: self.agent.room, before: None, limit: 500 }).await.unwrap() else { panic!() };
        m.iter()
            .flat_map(|m| m.parts.iter())
            .filter_map(|p| match p {
                Part::ToolResult { output, .. } => Some(output.clone()),
                _ => None,
            })
            .collect()
    }

    async fn ask(&self, what: BuildsRequest) -> BuildsStatus {
        match self.c.call(Request::Builds(what)).await.unwrap() {
            Response::Builds(s) => s,
            other => panic!("{other:?}"),
        }
    }

    async fn languages(&self, what: LanguagesRequest) -> Languages {
        match self.c.call(Request::Languages(what)).await.unwrap() {
            Response::Languages(l) => l,
            other => panic!("{other:?}"),
        }
    }

    /// The name and the state of the build in `kout`.
    async fn kout(&self) -> Option<(String, BuildState)> { self.ask(BuildsRequest::Status).await.builds.into_iter().find(|b| b.path.ends_with("kout")).map(|b| (b.language, b.state)) }

    /// How often its room was told that a compressed build is gone.
    async fn gone(&self) -> usize {
        let Response::Messages(m) = self.c.call(Request::History { room: self.agent.room, before: None, limit: 500 }).await.unwrap() else { panic!() };
        // Packages, and what has finished programs in it.
        let lines = ["was damaged and could not be restored, so it is built again; packages in it are installed again. No work is lost.", "was damaged on the disk"];
        m.iter().filter(|m| m.author == Author::System && lines.iter().any(|l| m.text().contains(l))).count()
    }

    async fn set(&self, key: &str, value: Value) { self.c.call_ok(Request::SetSetting { key: key.into(), value }).await.unwrap(); }

    fn target(&self) -> PathBuf { self.daemon.data_dir().join("categories").join(self.cat.id.to_string()).join("target").join(self.agent.id.to_string()) }
    fn packages(&self) -> PathBuf { self.daemon.workdir(self.cat.id, self.agent.id).join("web/node_modules") }
}

fn packed(st: &BuildsStatus) -> Vec<&str> { st.builds.iter().filter(|b| b.state == BuildState::Compressed).map(|b| b.language.as_str()).collect() }

async fn wait_for(rx: &mut broadcast::Receiver<Event>, mut f: impl FnMut(&Event) -> bool) {
    let fut = async {
        loop {
            match rx.recv().await {
                Ok(ev) if f(&ev) => return,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("event stream closed: {e}"),
            }
        }
    };
    tokio::time::timeout(WAIT, fut).await.expect("in time");
}

async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let end = tokio::time::Instant::now() + WAIT;
    while !f() {
        assert!(tokio::time::Instant::now() < end, "timed out waiting until {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[test]
fn builds_take_little_space_and_are_there_when_needed() {
    let home = tempfile::Builder::new().prefix("mlcbuilds").tempdir().unwrap();
    // SAFETY: the only test of this binary; set before any daemon starts.
    unsafe { std::env::set_var("MLC_HOME", home.path()) };
    let dir = home.path().canonicalize().unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap();
    rt.block_on(scenario(&dir));
    rt.shutdown_timeout(Duration::from_secs(10));
}

async fn scenario(dir: &Path) {
    let project = dir.join("proj");
    for (p, text) in [
        ("build.sh", BUILD),
        ("kc.sh", KC),
        ("Cargo.toml", "[package]\n"),
        ("web/package.json", "{}"),
        (".gitignore", "/web/node_modules/\n/kout/\n/py/build/\n/.venv/\n"),
        ("skills/pads/SKILL.md", "---\nname: pads\ndescription: Lists the packages\n---\n# Pads\nRun the count command.\n"),
        ("skills/pads/scripts/count.sh", "#!/bin/sh\n# List the packages\nls web/node_modules\n"),
        ("py/setup.py", "from setuptools import setup\n"),
        // Not a build, whatever it is called: the project has it.
        ("lib/package.json", "{}"),
        ("lib/node_modules/ours/index.js", "module.exports = 'ours'\n"),
    ] {
        std::fs::create_dir_all(project.join(p).parent().unwrap()).unwrap();
        std::fs::write(project.join(p), text).unwrap();
    }
    let chat = Arc::new(Script::default());
    let (daemon, c) = start(dir, &chat).await;
    let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root: project.clone() }).await.unwrap() else { panic!() };
    let spec = AgentSpec {
        name: "worker".into(),
        provider: "custom:scripted".parse().unwrap(),
        model: "mock".into(),
        system_prompt: None,
        permission_mode: PermissionMode::FullAuto,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    let spawn = Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None };
    let Response::Agent(agent) = c.call(spawn).await.unwrap() else { panic!() };
    let mut r = Rig { daemon, c, chat, cat, agent };

    // ── what there is ──
    let out = r.bash("sh build.sh").await;
    assert!(out.contains("compiling"), "{out}");
    // What it built runs by its path without a question, as mlcd set that variable; an answer would be waited for here.
    let out = r.bash("$CARGO_TARGET_DIR/debug/app && T=\"$CARGO_TARGET_DIR/debug\" && $T/app | cat").await;
    assert!(out.contains("built\nbuilt"), "{out}");
    // Claude Code runs its commands itself, with the same folder.
    let claude = |command: &str| r.c.call(Request::AuthorizeTool { agent: r.agent.id, name: "Bash".into(), input: json!({"command": command}) });
    let Response::Authorization { allow, .. } = tokio::time::timeout(WAIT, claude("$CARGO_TARGET_DIR/debug/app")).await.expect("no question").unwrap() else { panic!() };
    assert!(allow);
    let Response::Authorization { allow, message, .. } = claude("$CARGO_TARGET_DIR/debug/rm x").await.unwrap() else { panic!() };
    assert!(!allow && message.is_some_and(|m| m.contains("rm")), "a lock is a lock under any path");
    let st = r.ask(BuildsRequest::Status).await;
    let found: Vec<(&str, BuildState)> = st.builds.iter().map(|b| (b.language.as_str(), b.state)).collect();
    assert_eq!(found, [("rust", BuildState::Plain), ("node", BuildState::Plain)], "and not lib/node_modules, which the project has");
    assert_eq!((st.compressed_from, st.compressed_to), (0, 0));

    // Before a level is chosen: what each would take.
    let e = r.ask(BuildsRequest::Estimate).await.estimate.expect("an estimate");
    assert!(e.bytes[0] >= 21_000_000 && e.bytes[3] < 100_000 && e.sampled > 0, "{e:?}");

    // A finished program stays with "Smallest", compressed like any build: that is what its line says.
    let program = r.target().join("debug/large");
    std::fs::write(&program, "the same line again\n".repeat(2_000_000)).unwrap();
    std::fs::set_permissions(&program, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let e = r.ask(BuildsRequest::Estimate).await.estimate.expect("an estimate");
    assert!((1..25_000_000).contains(&e.bytes[3]), "{e:?}");
    std::fs::remove_file(&program).unwrap();

    // ── packed at rest; not before its time ──
    r.set(LEVEL_SETTING, json!("balanced")).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(r.target().join("debug/app").exists(), "an hour has not passed");

    // A program that works in the agent's folder keeps them (a server the owner started there).
    let mut server = std::process::Command::new("sleep").arg("600").current_dir(r.packages()).spawn().unwrap();
    let st = r.ask(BuildsRequest::Compress { agent: None }).await;
    let _ = server.kill();
    let _ = server.wait();
    assert!(packed(&st).is_empty(), "in use: {st:?}");
    assert_eq!(st.kept.len(), 2, "and it is said: {st:?}");

    let st = r.ask(BuildsRequest::Compress { agent: None }).await;
    assert_eq!(packed(&st), ["rust", "node"], "{st:?}");
    assert!(!r.target().exists() && !r.packages().exists());
    assert!(st.compressed_from >= 21_000_000 && st.compressed_to > 0, "{st:?}");
    // The version history sees no difference.
    let ws = r.c.call(Request::InvokeTool { agent: r.agent.id, name: "vcs_status".into(), input: json!({}) }).await.unwrap();
    assert!(!format!("{ws:?}").contains("node_modules"), "{ws:?}");

    // ── a command that needs no build leaves them packed ──
    let out = r.bash("ls lib && cat Cargo.toml").await;
    assert!(out.contains("package.json"), "{out}");
    // A list says what is there, compressed or not.
    let out = r.turn(&[("list_dir", json!({"path": "web"}))]).await.remove(0);
    assert!(out.starts_with("node_modules/\npackage.json"), "{out}");
    assert_eq!(packed(&r.ask(BuildsRequest::Status).await).len(), 2);
    let out = r.bash("ls web").await;
    assert!(out.contains("node_modules"), "{out}");
    assert_eq!(packed(&r.ask(BuildsRequest::Status).await), ["rust"], "only the one that is shown");

    // ── the next one that may need them finds everything, and does nothing again ──
    let out = r.bash("sh build.sh").await;
    assert!(out.contains("nothing to do") && out.contains("built"), "{out}");
    assert!(packed(&r.ask(BuildsRequest::Status).await).is_empty());

    // ── a file tool that reaches into a packed folder ──
    r.ask(BuildsRequest::Compress { agent: Some(r.agent.id) }).await;
    assert!(!r.packages().exists());
    let out = r.turn(&[("read_file", json!({"path": "web/node_modules/left-pad/index.js"}))]).await.remove(0);
    assert!(out.contains("module.exports = 1"), "{out}");
    assert!(r.packages().exists() && !r.target().join("debug").exists(), "only the folder it looked into");
    std::fs::write(r.packages().join("left-pad/a.png"), b"\x89PNG\r\n\x1a\n and so on").unwrap();
    let plan = json!({"skill": "pads", "goal": "see the packages", "steps": [{"what": "run count", "tools": ["skill_run:count"]}]});
    let out = r.turn(&[("skill_install", json!({"source": "skills/pads"})), ("skill_load", json!({"name": "pads"})), ("submit_plan", plan)]).await;
    assert!(out[2].contains("loaded"), "{out:?}");
    let picture = "web/node_modules/left-pad/a.png";
    for (tool, input, says) in [
        ("send_media", json!({"path": picture}), "Sent a.png"),
        // What they make of these bytes is not the question, only that they found them.
        ("convert_media", json!({"input": picture, "output": "a.jpg"}), ""),
        ("remove_background", json!({"input": picture, "output": "cut.png"}), ""),
        ("spawn_agent", json!({"task": "look at it", "files": [picture, "not-there.png"]}), "not-there.png"),
        ("skill_run", json!({"skill": "pads", "command": "count"}), "left-pad"),
    ] {
        r.ask(BuildsRequest::Compress { agent: Some(r.agent.id) }).await;
        assert!(!r.packages().exists());
        let out = r.turn(&[(tool, input)]).await.remove(0);
        assert!(r.packages().exists() && out.contains(says), "{tool}: {out}");
    }

    // ── files go to another agent out of a compressed folder, by its name or with the folder it is in ──
    let spec = AgentSpec { name: "taker".into(), ..r.agent.spec.clone() };
    let Response::Agent(taker) = r.c.call(Request::SpawnAgent { category: r.cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() else { panic!() };
    for path in [picture, "web"] {
        r.ask(BuildsRequest::Compress { agent: Some(r.agent.id) }).await;
        assert!(!r.packages().exists());
        let out = r.turn(&[("send_files", json!({"to": "taker", "paths": [path], "text": "look"}))]).await.remove(0);
        assert!(out.starts_with("Sent ") && r.packages().join("left-pad/a.png").exists(), "{out}");
    }
    r.c.call(Request::RemoveAgent { id: taker.id }).await.unwrap();

    // ── somebody writes into the place of a compressed folder: that stays, and the rest comes back to it, also after a restart ──
    r.ask(BuildsRequest::Compress { agent: Some(r.agent.id) }).await;
    let theirs = r.packages().join("left-pad/theirs.txt");
    std::fs::create_dir_all(theirs.parent().unwrap()).unwrap();
    std::fs::write(&theirs, "theirs").unwrap();
    r.daemon.shutdown().await;
    let (daemon, c) = start(dir, &r.chat).await;
    (r.daemon, r.c) = (daemon, c);
    assert!(!r.packages().join("left-pad/a.png").exists());
    let out = r.bash("sh build.sh && cat web/node_modules/left-pad/theirs.txt").await;
    assert!(out.contains("nothing to do") && out.contains("theirs") && r.packages().join("left-pad/a.png").exists(), "{out}");
    std::fs::remove_file(&theirs).unwrap();

    // ── the project's own Python is used though it is compressed; and nothing would bring back what only speeds it up ──
    let venv = r.daemon.workdir(r.cat.id, r.agent.id).join(".venv");
    r.bash("mkdir -p .venv/bin .venv/lib/__pycache__ && echo 'home = /usr/bin' > .venv/pyvenv.cfg && printf '#!/bin/sh\\necho its own python\\n' > .venv/bin/python && chmod +x .venv/bin/python && head -c 9000000 /dev/urandom > .venv/lib/x.so && echo x > .venv/lib/__pycache__/x.pyc").await;
    r.set(LEVEL_SETTING, json!("small")).await;
    r.ask(BuildsRequest::Compress { agent: Some(r.agent.id) }).await;
    assert!(!venv.exists());
    let out = r.turn(&[("run_code", json!({"title": "t", "language": "python", "code": "print('another python')"}))]).await.remove(0);
    assert!(out.contains("its own python"), "{out}");
    assert!(venv.join("lib/__pycache__/x.pyc").exists());
    r.set(LEVEL_SETTING, Value::Null).await;
    std::fs::remove_dir_all(&venv).unwrap();

    // ── Claude Code runs its tools itself: they are there when it is told that it may ──
    r.ask(BuildsRequest::Compress { agent: None }).await;
    let may = |name: &str, input: Value| r.c.call(Request::AuthorizeTool { agent: r.agent.id, name: name.into(), input });
    may("Bash", json!({"command": "cat Cargo.toml"})).await.unwrap();
    assert!(!r.target().exists() && !r.packages().exists());
    may("Read", json!({"file_path": "web/node_modules/left-pad/index.js"})).await.unwrap();
    assert!(!r.target().exists() && r.packages().exists());
    r.ask(BuildsRequest::Compress { agent: None }).await;
    may("Glob", json!({"pattern": "**/*.png"})).await.unwrap();
    assert!(!r.packages().exists(), "who looks for every picture does not mean the packages");
    may("Glob", json!({"pattern": "web/node_modules/left-pad/*.png"})).await.unwrap();
    assert!(!r.target().exists() && r.packages().exists());
    r.ask(BuildsRequest::Compress { agent: None }).await;
    may("LS", json!({"path": r.packages().parent().unwrap()})).await.unwrap();
    assert!(!r.target().exists() && r.packages().exists());
    may("Bash", json!({"command": "sh build.sh"})).await.unwrap();
    assert!(r.target().join("debug/app").exists());

    // ── an agent at work keeps its builds, and it is said ──
    let (out, ()) = tokio::join!(r.bash("sh build.sh && touch working && sleep 3"), async {
        let working = r.daemon.workdir(r.cat.id, r.agent.id).join("working");
        wait_until("the agent works", || working.exists()).await;
        let st = r.ask(BuildsRequest::Compress { agent: None }).await;
        assert!(packed(&st).is_empty() && st.kept == ["worker is at work: its builds are compressed when it rests."], "{st:?}");
        let of_one = r.c.call(Request::Builds(BuildsRequest::Compress { agent: Some(r.agent.id) })).await;
        assert!(of_one.is_err());
        assert!(r.c.call(Request::Builds(BuildsRequest::Delete { agents: vec![r.agent.id] })).await.is_err());
        assert!(r.target().join("debug/app").exists() && r.packages().exists());
    });
    assert!(out.contains("nothing to do"), "{out}");

    // ── a restart keeps them packed, and they come back after it ──
    r.ask(BuildsRequest::Compress { agent: None }).await;
    r.daemon.shutdown().await;
    let (daemon, c) = start(dir, &r.chat).await;
    (r.daemon, r.c) = (daemon, c);
    assert_eq!(packed(&r.ask(BuildsRequest::Status).await).len(), 2);
    let out = r.bash("sh build.sh").await;
    assert!(out.contains("nothing to do"), "{out}");

    // ── a pack that cannot be read just now is no damaged one: nothing runs without it, and nothing is lost ──
    r.ask(BuildsRequest::Compress { agent: None }).await;
    let pieces = r.daemon.data_dir().join("builds/pieces");
    let mode = |m| std::fs::read_dir(&pieces).unwrap().for_each(|e| std::fs::set_permissions(e.unwrap().path(), std::fs::Permissions::from_mode(m)).unwrap());
    mode(0o000);
    let out = r.bash("sh build.sh").await;
    assert!(out.contains("could not be restored just now") && out.contains("Nothing was run") && !out.contains("compiling"), "{out}");
    assert_eq!(packed(&r.ask(BuildsRequest::Status).await).len(), 2);
    mode(0o644);
    let out = r.bash("sh build.sh").await;
    assert!(out.contains("nothing to do"), "{out}");

    // ── a damaged index: what is lost is said, and builds are compressed again ──
    r.ask(BuildsRequest::Compress { agent: None }).await;
    let Rig { daemon, c, chat, cat, agent } = r;
    daemon.shutdown().await;
    drop((daemon, c));
    // Closed, the index is one file.
    let index = dir.join("h/builds/index.db");
    wait_until("the store is closed", || !dir.join("h/builds/index.db-wal").exists()).await;
    std::fs::write(&index, vec![0xa5; index.metadata().unwrap().len() as usize]).unwrap();
    let (daemon, c) = start(dir, &chat).await;
    let r = Rig { daemon, c, chat, cat, agent };
    assert_eq!(r.gone().await, 2);
    assert!(r.ask(BuildsRequest::Status).await.builds.is_empty());
    let out = r.bash("sh build.sh").await;
    assert!(out.contains("compiling"), "{out}");

    // ── a damaged pack: one plain line, and the build is made again ──
    r.ask(BuildsRequest::Compress { agent: None }).await;
    for e in std::fs::read_dir(r.daemon.data_dir().join("builds/pieces")).unwrap() {
        std::fs::write(e.unwrap().path(), "nothing of it is left").unwrap();
    }
    let out = r.bash("sh build.sh").await;
    assert!(out.contains("compiling"), "{out}");
    assert_eq!(r.gone().await, 4);

    // ── a setuptools build is never deleted, compressed or not: an editable install may point to it ──
    let py = r.daemon.workdir(r.cat.id, r.agent.id).join("py/build");
    r.bash("mkdir -p py/build/lib && head -c 9000000 /dev/urandom > py/build/lib/x.bin").await;
    assert!(packed(&r.ask(BuildsRequest::Compress { agent: None }).await).contains(&"python"));
    let st = r.ask(BuildsRequest::Delete { agents: vec![r.agent.id] }).await;
    assert_eq!((packed(&st), st.kept.len()), (vec!["python"], 0), "{st:?}");
    r.bash("sh build.sh").await;
    assert!(py.join("lib/x.bin").exists());
    std::fs::remove_dir_all(&py).unwrap();

    // ── one that cannot be moved away is tried once, and not again before its agent used it ──
    r.bash("sh build.sh").await;
    let web = r.packages().parent().unwrap().to_path_buf();
    let mode = |m| std::fs::set_permissions(&web, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o555);
    let stamp = || std::fs::metadata(r.daemon.data_dir().join("builds/index.db-wal")).unwrap().modified().unwrap();
    r.set(COMPRESS_AFTER_SETTING, json!(0)).await;
    let target = r.target();
    wait_until("the other one is compressed", || !target.exists()).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(r.packages().exists());
    let before = stamp();
    r.set(DELETE_AFTER_SETTING, json!(300)).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(stamp(), before, "it was not read again");
    let st = r.ask(BuildsRequest::Delete { agents: vec![r.agent.id] }).await;
    assert!(st.kept.len() == 1 && st.kept[0].starts_with("The node build of worker was not deleted: ") && r.packages().exists(), "{st:?}");
    mode(0o755);
    r.set(DELETE_AFTER_SETTING, Value::Null).await;
    r.set(LEVEL_SETTING, json!("balanced")).await;
    r.set(COMPRESS_AFTER_SETTING, Value::Null).await;
    r.bash("sh build.sh").await;

    // ── finishing a task keeps a build (it was deleted before there was a store); "small" packs it then ──
    r.turn(&[("finish_task", json!({"summary": "Built it."}))]).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(r.target().join("debug/deps/lib.rlib").exists());
    r.set(LEVEL_SETTING, json!("small")).await;
    let (target, packages) = (r.target(), r.packages());
    wait_until("both are packed", || !target.exists() && !packages.exists()).await;
    let out = r.bash("ls \"$CARGO_TARGET_DIR/debug\"").await;
    assert!(out.contains("app") && !out.contains("incremental"), "without what only speeds up: {out}");

    // ── "smallest" deletes when the agent stops, and only then; the finished result stays ──
    r.set(LEVEL_SETTING, json!("smallest")).await;
    r.set(COMPRESS_AFTER_SETTING, json!(60)).await;
    r.bash("sh build.sh").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(target.join("debug/deps/lib.rlib").exists(), "between two turns nothing is deleted: {:?}", r.ask(BuildsRequest::Status).await);
    r.turn(&[("finish_task", json!({"summary": "Built it."}))]).await;
    wait_until("the build is deleted", || !target.join("debug/deps").exists() && !packages.exists()).await;
    assert!(target.join("debug/app").exists());
    let project_has = r.daemon.workdir(r.cat.id, r.agent.id).join("lib/node_modules/ours/index.js");
    assert!(project_has.exists(), "nothing of the project goes");

    // ── a limit deletes the oldest at rest ──
    r.set(LEVEL_SETTING, json!("fastest")).await;
    r.bash("sh build.sh").await;
    r.set(LIMIT_SETTING, json!(1)).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(target.join("debug/deps/lib.rlib").exists(), "21 MB are below 1 GB");
    assert!(r.c.call(Request::SetSetting { key: LIMIT_SETTING.into(), value: json!(0) }).await.is_err());

    // ── what no preset knows is learned: packed when the same command writes it again, deleted when it also came back ──
    r.set(LIMIT_SETTING, Value::Null).await;
    let kout = r.daemon.workdir(r.cat.id, r.agent.id).join("kout");
    let file = r.daemon.data_dir().join("languages/learned-kc.toml");
    let text = || std::fs::read_to_string(&file).unwrap_or_default();
    let delete = BuildsRequest::Delete { agents: vec![r.agent.id] };
    r.bash("sh kc.sh").await;
    assert_eq!(r.kout().await, None, "once is not enough");
    r.bash("sh kc.sh").await;
    assert_eq!(r.kout().await, Some(("learned-kc".into(), BuildState::Plain)));
    assert!(text().contains("`sh kc.sh` writes it") && !text().contains("again ="), "{}", text());
    r.ask(delete.clone()).await;
    assert!(kout.join("big.kx").exists(), "nobody saw it come back");
    r.ask(BuildsRequest::Compress { agent: None }).await;
    assert!(!kout.exists());
    r.bash("sh kc.sh").await;
    assert!(kout.join("big.kx").exists() && !text().contains("again ="), "restoring it is no coming back: {}", text());
    std::fs::remove_dir_all(&kout).unwrap();
    r.bash("sh kc.sh").await;
    r.kout().await;
    assert!(text().contains("again = \"sh kc.sh makes it again\""), "{}", text());
    // Something of the agent's own is in this one: it stays.
    r.turn(&[("write_file", json!({"path": "kout/notes.md", "content": "what I found out"}))]).await;
    r.ask(delete.clone()).await;
    assert!(kout.join("notes.md").exists() && kout.join("big.kx").exists());
    // Without it, everything but the finished program goes, also from one that was compressed meanwhile.
    std::fs::remove_dir_all(&kout).unwrap();
    r.bash("sh kc.sh").await;
    r.ask(BuildsRequest::Compress { agent: None }).await;
    r.ask(BuildsRequest::Restore { agent: Some(r.agent.id), folder: None }).await;
    let st = r.ask(delete.clone()).await;
    assert!(!kout.join("big.kx").exists() && kout.join("app").exists(), "{st:?}");
    r.bash("sh kc.sh").await;
    // A file Claude Code writes counts too, though it runs its tools itself.
    let may = |name: &str, input: Value| r.c.call(Request::AuthorizeTool { agent: r.agent.id, name: name.into(), input });
    may("Write", json!({"file_path": "kout/state", "content": "mine"})).await.unwrap();
    r.ask(delete.clone()).await;
    assert!(kout.join("big.kx").exists());
    std::fs::remove_dir_all(&kout).unwrap();

    // ── what is known about languages: the owner's file holds at once, and its settings are in every command ──
    let preset = "name = \"kc\"\ntitle = \"Klingon\"\nproject = [\"kc.sh\"]\n[[folder]]\npath = \"kout\"\nis = \"build\"\nagain = \"sh kc.sh\"\n[[setting]]\nname = \"KC_FRUGAL\"\nvalue = \"yes\"\nwhy = \"smaller\"\n";
    let refused = r.c.call(Request::Languages(LanguagesRequest::Add { text: preset.into(), agent: Some(r.agent.id) })).await;
    assert!(format!("{refused:?}").contains("tell the owner"), "{refused:?}");
    // What is known holds for the builds of every agent.
    for theirs in ["name = \"rust\"\ntitle = \"Rust\"\n", "name = \"mine\"\ntitle = \"M\"\nproject = [\"Cargo.toml\"]\n[[folder]]\npath = \"target\"\nis = \"result\"\n"] {
        let refused = r.c.call(Request::Languages(LanguagesRequest::Add { text: theirs.into(), agent: Some(r.agent.id) })).await;
        assert!(format!("{refused:?}").contains("only the owner changes it"), "{refused:?}");
    }
    assert!(!r.languages(LanguagesRequest::Show { name: "rust".into() }).await.languages[0].folders.is_empty());
    r.languages(LanguagesRequest::Add { text: preset.into(), agent: None }).await;
    let out = r.bash("sh kc.sh; echo \"frugal: $KC_FRUGAL\"; echo \"shared: $COURSIER_CACHE\"").await;
    assert!(out.contains("frugal: yes"), "{out}");
    assert_eq!(out.contains("sandbox/cache/coursier"), mlc_policy::sandbox::sandbox_available(), "{out}");
    assert_eq!(r.kout().await, Some(("kc".into(), BuildState::Plain)));
    let found = r.languages(LanguagesRequest::Check { text: preset.into(), folder: Some(kout.parent().unwrap().into()), agent: None }).await;
    assert_eq!(found.found.iter().map(|f| (f.path.as_str(), f.is.as_str())).collect::<Vec<_>>(), [("kout", "build")]);
    let elsewhere = LanguagesRequest::Check { text: "name = \"x\"\ntitle = \"X\"\n".into(), folder: Some(dir.into()), agent: Some(r.agent.id) };
    assert!(format!("{:?}", r.c.call(Request::Languages(elsewhere)).await).contains("not in your working copy"));
    assert_eq!(r.languages(LanguagesRequest::Show { name: "klingon".into() }).await.text.as_deref(), Some(preset));
    assert!(r.c.call(Request::Languages(LanguagesRequest::Remove { name: "rust".into() })).await.is_err(), "it comes with Malachite");
    r.languages(LanguagesRequest::Remove { name: "kc".into() }).await;
    let all = r.languages(LanguagesRequest::List { measure: false }).await;
    assert!(all.problems.is_empty() && !all.languages.iter().any(|l| l.name == "kc") && all.languages.iter().any(|l| l.name == "rust"));

    // ── the owner deletes them; and an agent that goes takes its packs along ──
    let st = r.ask(BuildsRequest::Delete { agents: vec![r.agent.id] }).await;
    assert!(!packages.exists() && target.join("debug/app").exists(), "{st:?}");
    r.bash("sh build.sh").await;
    assert_eq!(packed(&r.ask(BuildsRequest::Compress { agent: None }).await).len(), 2);
    r.c.call(Request::RemoveAgent { id: r.agent.id }).await.unwrap();
    let st = r.ask(BuildsRequest::Status).await;
    assert_eq!((st.builds.len(), st.compressed_from, st.compressed_to), (0, 0, 0));
    // The project is deleted with what was learned in it.
    assert!(file.exists());
    r.c.call(Request::DeleteCategory { id: r.cat.id }).await.unwrap();
    assert!(!file.exists());
    r.daemon.shutdown().await;
}
