//! `send_files`, end to end (docs/specs/agentic-ui.md, "Files between agents"): an agent hands files and folders to any
//! agent of its project, whatever that one is doing, and never anything that is not its own.

use futures::stream::BoxStream;
use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_llm::*;
use mlc_protocol::*;
use parking_lot::Mutex;
use serde_json::json;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(30);
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x20\0\0\0\x10\x08\x02\0\0\0\0\0\0\0";

fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcsend").tempdir().unwrap().keep();
        // SAFETY: set once, before any daemon starts, in this test binary only.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
        dir.canonicalize().unwrap()
    })
}

/// `custom:painter`: makes one image per request, reads images, calls no tools. Keeps what it was given.
#[derive(Clone, Default)]
struct Painter(Arc<Mutex<Vec<ChatRequest>>>);

#[async_trait::async_trait]
impl ChatBackend for Painter {
    fn provider(&self) -> ProviderId { ProviderId::Custom("painter".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> {
        let caps = ModelCaps { tools: Some(false), vision: true, input_modalities: vec!["text".into(), "image".into()], output_modalities: vec!["image".into()], ..Default::default() };
        Ok(vec![ModelInfo { provider: self.provider(), id: "pic".into(), display_name: "Pic".into(), context_window: 32_000, supports_reasoning: false, caps }])
    }
    async fn stream(&self, r: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
        self.0.lock().push(r);
        let evs = vec![Ok(ChatEvent::Media { mime: "image/png".into(), name: None, data: PNG.to_vec() }), Ok(ChatEvent::Done { stop: StopReason::EndTurn })];
        Ok(Box::pin(futures::stream::iter(evs)))
    }
}

struct Env {
    dir: PathBuf,
    daemon: DaemonHandle,
    c: Client,
    painter: Painter,
}

impl Env {
    async fn new() -> Env { Self::open(tempfile::Builder::new().prefix("t").tempdir_in(home()).unwrap().keep()).await }

    async fn open(dir: PathBuf) -> Env {
        let painter = Painter::default();
        let mut cfg = DaemonConfig::with_data_dir(dir.join("h"));
        cfg.extra_backends = vec![Backend::Chat(Arc::new(painter.clone()))];
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.claude_binary = Some(dir.join("no-claude-here"));
        let daemon = Daemon::start(cfg).await.expect("daemon starts");
        let c = Client::connect(daemon.socket_path(), "send-files").await.expect("client connects");
        Env { dir, daemon, c, painter }
    }

    async fn restart(self) -> Env {
        let dir = self.dir.clone();
        self.daemon.shutdown().await;
        drop(self.c);
        Self::open(dir).await
    }

    async fn project(&self, name: &str) -> CategoryId {
        let root = self.dir.join(name);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
        match self.c.call(Request::CreateCategory { name: name.into(), root }).await.unwrap() {
            Response::Category(c) => c.id,
            other => panic!("{other:?}"),
        }
    }

    async fn agent(&self, category: CategoryId, name: &str, provider: &str, model: &str) -> AgentInfo {
        let spec = AgentSpec { name: name.into(), provider: provider.parse().unwrap(), model: model.into(), system_prompt: None, permission_mode: PermissionMode::WorkspaceWrite, reasoning_effort: None, tuning: Default::default() };
        match self.c.call(Request::SpawnAgent { category, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() {
            Response::Agent(a) => a,
            other => panic!("{other:?}"),
        }
    }

    async fn tool(&self, agent: &AgentInfo, name: &str, input: serde_json::Value) -> ToolOutput {
        match self.c.call(Request::InvokeTool { agent: agent.id, name: name.into(), input }).await.unwrap() {
            Response::ToolOutput(o) => o,
            other => panic!("{other:?}"),
        }
    }

    async fn send(&self, from: &AgentInfo, to: &str, paths: &[&str], text: &str) -> ToolOutput { self.tool(from, "send_files", json!({ "to": to, "paths": paths, "text": text })).await }

    async fn history(&self, room: Room) -> Vec<Message> {
        match self.c.call(Request::History { room, before: None, limit: 100 }).await.unwrap() {
            Response::Messages(m) => m,
            other => panic!("{other:?}"),
        }
    }

    /// The room of `agent` once the agent answered `n` times.
    async fn answered(&self, agent: &AgentInfo, n: usize) -> Vec<Message> {
        let started = std::time::Instant::now();
        loop {
            let said = self.history(agent.room).await;
            if said.iter().filter(|m| m.author == Author::Agent(agent.id) && m.status == MessageStatus::Complete).count() >= n {
                return said;
            }
            assert!(started.elapsed() < WAIT, "timed out waiting for the answer: {said:#?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

fn sent(msgs: &[Message]) -> Vec<SentFiles> { msgs.iter().flat_map(|m| &m.parts).filter_map(|p| if let Part::FilesSent { sent } = p { Some(sent.clone()) } else { None }).collect() }

fn tree(dir: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            if e.file_type().unwrap().is_dir() { walk(root, &e.path(), out) } else { out.push(e.path().strip_prefix(root).unwrap().display().to_string()) }
        }
    }
    let mut out = vec![];
    walk(dir, dir, &mut out);
    out.sort();
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_folder_and_a_file_arrive_as_the_receivers_own_copies_and_both_chats_say_so() {
    let env = Env::new().await;
    let cat = env.project("demo").await;
    let rigger = env.agent(cat, "rigger", "custom:mock", "mock").await;
    let painter = env.agent(cat, "sculptor", "custom:mock", "mock").await;
    let w = &rigger.workdir;
    std::fs::create_dir_all(w.join("rig/.git")).unwrap();
    std::fs::create_dir_all(w.join("rig/parts")).unwrap();
    std::fs::create_dir_all(w.join("rig/.ssh")).unwrap();
    std::fs::write(w.join("rig/.ssh/id"), "x").unwrap();
    std::fs::create_dir_all(w.join("other")).unwrap();
    std::fs::write(w.join("rig/.git/config"), "x").unwrap();
    std::fs::write(w.join("rig/parts/ear.bin"), vec![7u8; 300_000]).unwrap();
    std::fs::write(w.join("rig/build.sh"), "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(w.join("rig/build.sh"), std::fs::Permissions::from_mode(0o555)).unwrap();
    std::fs::write(w.join("notes.md"), "one").unwrap();
    std::fs::write(w.join("other/Notes.md"), "two").unwrap();
    // Links: to a file of its own (goes as that file), out of the working copy and to a folder (both stay behind).
    symlink("parts/ear.bin", w.join("rig/ear-link.bin")).unwrap();
    symlink("/etc/hosts", w.join("rig/hosts")).unwrap();
    symlink("..", w.join("rig/up")).unwrap();

    let out = env.send(&rigger, "@Sculptor", &["rig", "notes.md", "other/Notes.md"], "The rig, round ears.").await;
    assert!(!out.is_error, "{}", out.output);
    assert!(out.output.contains("Sent 5 files to @sculptor") && out.output.contains("rig/hosts (outside") && out.output.contains("rig/up (") && out.output.contains("rig/.ssh (a credential location)"), "{}", out.output);

    let said = env.answered(&painter, 1).await;
    let got = sent(&said).remove(0);
    assert_eq!(got.line(), "rigger sent 5 files to sculptor");
    assert!(got.dir.starts_with(env.dir.canonicalize().unwrap()) && got.dir.to_string_lossy().contains(&painter.id.to_string()), "{got:?}");
    assert_eq!(tree(&got.dir), ["Notes-2.md", "notes.md", "rig/build.sh", "rig/ear-link.bin", "rig/parts/ear.bin"]);
    let msg = said.iter().find(|m| m.author == Author::Agent(rigger.id)).unwrap();
    assert_eq!(msg.text(), "The rig, round ears.");
    // The receiver was told who sent them and where they are (the mock says back what it got), and can read them.
    let heard = said.iter().rfind(|m| m.author == Author::Agent(painter.id)).unwrap().text();
    assert!(heard.contains("The rig, round ears.") && heard.contains("@rigger sent you 5 files") && heard.contains(&*got.dir.to_string_lossy()), "{heard}");
    let read = env.tool(&painter, "read_file", json!({ "path": got.dir.join("Notes-2.md") })).await;
    assert!(!read.is_error && read.output.contains("two"), "{}", read.output);
    // Whoever reads that room sees where they are.
    let read = env.tool(&painter, "read_channel", json!({ "channel": "sculptor" })).await;
    assert!(read.output.contains(&format!("[rigger sent 5 files to sculptor, in {}: ", got.dir.display())), "{}", read.output);
    // The sender's chat has the same line.
    assert_eq!(sent(&env.history(rigger.room).await).iter().map(SentFiles::line).collect::<Vec<_>>(), ["rigger sent 5 files to sculptor"]);

    // Copies: what either side does later is its own affair. A program stays one, and the receiver may write to it.
    std::fs::write(w.join("notes.md"), "changed").unwrap();
    assert_eq!(std::fs::read(got.dir.join("notes.md")).unwrap(), b"one");
    assert_eq!(std::fs::read(got.dir.join("rig/ear-link.bin")).unwrap(), vec![7u8; 300_000]);
    assert_eq!(std::fs::metadata(got.dir.join("rig/build.sh")).unwrap().permissions().mode() & 0o777, 0o700);
    // It passes one on from its inbox: nothing was committed anywhere.
    let back = env.send(&painter, "rigger", &[&got.dir.join("Notes-2.md").to_string_lossy()], "Yours again.").await;
    assert!(!back.is_error, "{}", back.output);
    let back = sent(&env.answered(&rigger, 2).await).pop().unwrap();
    assert_eq!((std::fs::read_to_string(back.target()).unwrap().as_str(), back.files), ("two", 1));

    // The folder goes with the agent.
    env.c.call(Request::RemoveAgent { id: painter.id }).await.unwrap();
    assert!(!got.dir.exists());
    env.daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_is_not_the_senders_own_and_who_is_not_of_its_project_is_refused() {
    let env = Env::new().await;
    let (cat, far) = (env.project("demo").await, env.project("far").await);
    let a = env.agent(cat, "ann", "custom:mock", "mock").await;
    let b = env.agent(cat, "bob", "custom:mock", "mock").await;
    let c = env.agent(far, "cleo", "custom:mock", "mock").await;
    std::fs::write(a.workdir.join("a.txt"), "a").unwrap();
    std::fs::write(b.workdir.join("b.txt"), "b").unwrap();
    std::fs::create_dir_all(a.workdir.join(".git")).unwrap();
    std::fs::write(a.workdir.join(".git/config"), "x").unwrap();
    std::fs::create_dir_all(a.workdir.join(".ssh")).unwrap();
    std::fs::write(a.workdir.join(".ssh/id"), "x").unwrap();
    std::fs::create_dir_all(a.workdir.join("empty")).unwrap();
    symlink("/etc", a.workdir.join("etc")).unwrap();
    symlink(&b.workdir, a.workdir.join("bobs")).unwrap();
    let bobs = b.workdir.join("b.txt").to_string_lossy().into_owned();
    let db = env.dir.join("h/malachite.db").to_string_lossy().into_owned();
    for (to, path, why) in [
        ("@cleo", "a.txt", "no agent @cleo in your project"),
        ("@ann", "a.txt", "that is you"),
        ("@", "a.txt", "`to` names the agent"),
        ("@bob", "/etc/hosts", "outside"),
        ("@bob", "etc/hosts", "outside"),
        ("@bob", "etc", "outside"),
        ("@bob", "bobs/b.txt", "outside"),
        ("@bob", &bobs, "outside"),
        ("@bob", &db, "outside"),
        ("@bob", "../../malachite.db", "outside"),
        ("@bob", ".git/config", "inside .git"),
        ("@bob", ".ssh/id", "a credential location"),
        ("@bob", "gone.txt", "does not exist"),
        ("@bob", "empty", "no file to send"),
        ("@bob", " ", "a path is empty"),
    ] {
        let out = env.send(&a, to, &["a.txt", path], "Look.").await;
        // (An empty folder beside a file is no mistake.)
        let out = if path == "empty" { env.send(&a, to, &[path], "Look.").await } else { out };
        assert!(out.is_error && out.output.contains(why), "{to} {path}: {}", out.output);
    }
    assert!(sent(&env.history(c.room).await).is_empty());
    // One transfer went through (the file beside the empty folder); a refused one leaves nothing behind.
    let inbox = env.dir.join("h/categories").join(cat.to_string()).join("inbox").join(b.id.to_string());
    assert_eq!(std::fs::read_dir(inbox).unwrap().count(), 1);
    assert_eq!(sent(&env.answered(&b, 1).await).len(), 1);
    // Six in two minutes to one agent, as with posts.
    for _ in 0..5 {
        assert!(!env.send(&a, "bob", &["a.txt"], "Again.").await.is_error);
    }
    let out = env.send(&a, "bob", &["a.txt"], "Again.").await;
    assert!(out.is_error && out.output.contains("too many messages to @bob"), "{}", out.output);
    env.daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_that_is_off_or_failed_finds_them_when_it_goes_on() {
    let env = Env::new().await;
    let cat = env.project("demo").await;
    let a = env.agent(cat, "ann", "custom:mock", "mock").await;
    let b = env.agent(cat, "bob", "custom:mock", "mock").await;
    std::fs::write(a.workdir.join("a.txt"), "a").unwrap();
    env.c.call(Request::AgentOff { agent: b.id.into(), confirm_busy: true }).await.unwrap();
    // (One path as a plain string is understood.)
    let out = env.tool(&a, "send_files", json!({ "to": "bob", "paths": "a.txt", "text": "For later." })).await;
    assert!(!out.is_error && out.output.contains("It is off"), "{}", out.output);
    // Also when mlcd was restarted in between.
    let env = env.restart().await;
    let state = async |env: &Env| match env.c.call(Request::ListAgents { category: Some(cat) }).await.unwrap() {
        Response::Agents(all) => all.into_iter().find(|x| x.id == b.id).unwrap().state,
        other => panic!("{other:?}"),
    };
    assert_eq!(state(&env).await, AgentState::Stopped, "files turn nobody on");
    env.c.call(Request::AgentOn { agent: b.id.into(), deliver: None }).await.unwrap();
    let said = env.answered(&b, 1).await;
    let heard = said.last().unwrap().text();
    assert!(heard.contains("For later.") && heard.contains(&*sent(&said)[0].dir.to_string_lossy()), "{heard}");

    // In error, and mlcd restarted since: the files bring it back.
    let dir = env.dir.clone();
    env.daemon.shutdown().await;
    drop(env.c);
    mlc_store::Store::open(dir.join("h/malachite.db")).unwrap().update_agent(b.id, |x| x.state = AgentState::Failed { error: "boom".into() }).unwrap();
    let env = Env::open(dir).await;
    assert!(!env.send(&a, "bob", &["a.txt"], "Wake up.").await.is_error);
    let heard = env.answered(&b, 2).await.last().unwrap().text();
    assert!(heard.contains("Wake up.") && heard.contains("@ann sent you 1 file"), "{heard}");

    // While mlcd holds still for an update no turn begins: they are told at `Resume`.
    env.c.call(Request::Quiesce { deadline_ms: 5_000 }).await.unwrap();
    assert!(!env.send(&a, "bob", &["a.txt"], "After the update.").await.is_error);
    env.c.call(Request::Resume).await.unwrap();
    let heard = env.answered(&b, 3).await.last().unwrap().text();
    assert!(heard.contains("After the update."), "{heard}");
    env.daemon.shutdown().await;
}

/// The owner's case: a rigger hands a picture to an image agent it did not start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_image_agent_sees_the_pictures_it_is_sent() {
    let env = Env::new().await;
    let cat = env.project("demo").await;
    let rigger = env.agent(cat, "rigger", "custom:mock", "mock").await;
    let painter = env.agent(cat, "painter", "custom:painter", "pic").await;
    std::fs::write(rigger.workdir.join("pose.png"), PNG).unwrap();
    let out = env.send(&rigger, "painter", &["pose.png"], "Paint her in this pose.").await;
    assert!(!out.is_error, "{}", out.output);
    let said = env.answered(&painter, 1).await;
    let asked = env.painter.0.lock().last().unwrap().turns.last().unwrap().clone();
    let seen: Vec<String> = asked.content.iter().filter_map(|c| if let Content::Media(m) = c { Some(m.name.clone()) } else { None }).collect();
    assert_eq!(seen, ["pose.png"]);
    assert!(format!("{asked:?}").contains("Paint her in this pose."), "{asked:?}");
    // One line, no second copy of the picture beside it; the sender's line does not carry it.
    let msg = said.iter().find(|m| m.author == Author::Agent(rigger.id)).unwrap();
    assert!(msg.parts.iter().all(|p| !matches!(p, Part::Attachment { .. })), "{msg:?}");
    assert!(sent(&env.history(rigger.room).await)[0].attachments.is_empty());
    // It opens no folders, so it takes no more than one request may bring.
    std::fs::create_dir_all(rigger.workdir.join("many")).unwrap();
    for n in 0..9 {
        std::fs::write(rigger.workdir.join(format!("many/{n}.png")), PNG).unwrap();
    }
    let out = env.send(&rigger, "painter", &["many"], "All of them.").await;
    assert!(out.is_error && out.output.contains("at most 8 files"), "{}", out.output);
    env.daemon.shutdown().await;
}
