//! A request with a picture that a restart of mlcd or a usage hold interrupts goes on with that picture, and "make it
//! bluer" has the picture it is about, through the real daemon: its store, its attachments, its notices
//! (docs/specs/skills.md section 11). `mlc-agent/tests/unfinished.rs` covers every interruption.

use futures::StreamExt;
use futures::stream::BoxStream;
use mlc_client::Client;
use mlc_daemon::usage::testing;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_llm::{Backend, ChatBackend, ChatEvent, ChatRequest, Content, LlmError, LlmResult, StopReason, Turn};
use mlc_protocol::*;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

const TEXT: &str = "use the reference: only the body and the kimono";

enum Reply {
    Refuse(LlmError),
    Hang,
}

/// `custom:<name>`: one model that reads images. The painter makes a picture per answer and has no tools.
struct Model {
    name: &'static str,
    paints: bool,
    replies: parking_lot::Mutex<VecDeque<Reply>>,
    seen: parking_lot::Mutex<Vec<Vec<Turn>>>,
}

#[async_trait::async_trait]
impl ChatBackend for Model {
    fn provider(&self) -> ProviderId { ProviderId::Custom(self.name.into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> {
        let list = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let caps = ModelCaps { tools: Some(!self.paints), vision: true, input_modalities: list(&["text", "image"]), output_modalities: list(if self.paints { &["text", "image"] } else { &["text"] }), ..Default::default() };
        Ok(vec![ModelInfo { provider: self.provider(), id: "one".into(), display_name: "One".into(), context_window: 64_000, supports_reasoning: false, caps }])
    }
    async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
        let n = {
            let mut seen = self.seen.lock();
            seen.push(req.turns);
            seen.len()
        };
        let mut out = vec![Ok(ChatEvent::TextDelta { text: format!("answer {n}") })];
        match self.replies.lock().pop_front() {
            Some(Reply::Refuse(e)) => return Err(e),
            Some(Reply::Hang) => return Ok(futures::stream::iter(out).chain(futures::stream::pending()).boxed()),
            None => {}
        }
        if self.paints {
            out.push(Ok(ChatEvent::Media { mime: "image/png".into(), name: Some("image-1.png".into()), data: png(n as u32) }));
        }
        out.push(Ok(ChatEvent::Done { stop: StopReason::EndTurn }));
        Ok(futures::stream::iter(out).boxed())
    }
}

/// A PNG header `w` wide (small enough to go to the model as it is).
fn png(w: u32) -> Vec<u8> {
    let mut v = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    v.extend(w.to_be_bytes());
    v.extend(b"\0\0\0\x01\x08\x02\0\0\0\0\0\0\0");
    v
}

struct Env {
    dir: PathBuf,
    models: Vec<Arc<Model>>,
}

impl Env {
    async fn start(&self) -> (DaemonHandle, Client) {
        let mut cfg = DaemonConfig::with_data_dir(self.dir.join("h"));
        cfg.extra_backends = self.models.iter().map(|m| Backend::Chat(m.clone())).collect();
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.chordinator = false;
        cfg.claude_binary = Some(self.dir.join("no-claude-here"));
        let d = Daemon::start(cfg).await.expect("daemon starts");
        let c = Client::connect(d.socket_path(), "unfinished").await.unwrap();
        (d, c)
    }
}

impl Model {
    /// The turns of request number `n` (from 1), when it came.
    async fn asked(&self, n: usize) -> Vec<Turn> {
        for _ in 0..600 {
            if let Some(t) = self.seen.lock().get(n - 1) { return t.clone(); }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("{}: request {n} did not come: {:?}", self.name, self.seen.lock());
    }
}

/// Name and width of the pictures.
fn pictures(turns: &[Turn]) -> Vec<(String, u32)> {
    turns.iter().flat_map(|t| &t.content).filter_map(|c| if let Content::Media(m) = c { Some((m.name.clone(), u32::from_be_bytes(m.data.as_bytes()[16..20].try_into().unwrap()))) } else { None }).collect()
}
fn words(turns: &[Turn]) -> String { turns.iter().flat_map(|t| &t.content).filter_map(|c| if let Content::Text { text } = c { Some(text.as_str()) } else { None }).collect::<Vec<_>>().join("\n") }

async fn wait_room(c: &Client, room: Room, what: &str, f: impl Fn(&[Message]) -> bool) {
    for _ in 0..600 {
        if let Response::Messages(m) = c.call(Request::History { room, before: None, limit: 200 }).await.unwrap()
            && f(&m)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}
/// `text` is in an answer that ended.
async fn answered(c: &Client, a: &AgentInfo, text: &str) {
    wait_room(c, a.room, text, |m| m.iter().any(|m| m.author == Author::Agent(a.id) && m.status == MessageStatus::Complete && m.text().contains(text))).await;
}

async fn post(c: &Client, category: CategoryId, room: Room, text: &str, picture: Option<(&str, u32)>) {
    let mut attachments = vec![];
    if let Some((name, w)) = picture {
        attachments.push(c.add_attachment(category, AttachmentSource::Bytes { name: name.into(), data: png(w) }).await.unwrap().id);
    }
    c.call(Request::PostMessage { room, text: text.into(), attachments }).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reference_survives_restarts_and_holds_and_bluer_has_its_picture() {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    let home = HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcunfin").tempdir().unwrap().keep();
        // SAFETY: set once, before any daemon starts, in this test binary only.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
        dir.canonicalize().unwrap()
    });
    let project = home.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("README.md"), "# demo\n").unwrap();
    let model = |name, paints| Arc::new(Model { name, paints, replies: Default::default(), seen: Default::default() });
    let env = Env { dir: home.clone(), models: vec![model("painter", true), model("worker", false)] };

    let (mut d, mut c) = env.start().await;
    let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root: project }).await.unwrap() else { panic!() };
    let Response::Channel(general) = c.call(Request::CreateChannel { category: cat.id, name: "lobby".into(), kind: ChannelKind::Text, topic: None }).await.unwrap() else { panic!() };
    for m in env.models.clone() {
        let spec = AgentSpec { name: format!("the-{}", m.name), provider: m.provider(), model: "one".into(), system_prompt: None, permission_mode: PermissionMode::WorkspaceWrite, reasoning_effort: None, tuning: Default::default() };
        let Response::Agent(a) = c.call(Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() else { panic!() };
        let restart = async |d: DaemonHandle, c: Client| {
            drop(c);
            d.shutdown().await;
            drop(d);
            env.start().await
        };

        // Cut by a restart in the middle of the turn.
        m.replies.lock().push_back(Reply::Hang);
        post(&c, cat.id, a.room, TEXT, Some(("ref.png", 101))).await;
        assert_eq!(pictures(&m.asked(1).await), [("ref.png".into(), 101)]);
        (d, c) = restart(d, c).await;
        let turns = m.asked(2).await;
        assert_eq!(pictures(&turns), [("ref.png".into(), 101)], "{}: {turns:?}", m.name);
        assert!(words(&turns).contains(TEXT) && words(&turns).contains("Malachite restarted while you were working"), "{turns:?}");
        assert!(!m.paints || turns.len() == 1, "{turns:?}");
        answered(&c, &a, "answer 2").await;

        // Finished: only the painter gets a picture now, its own (as wide as the number of its answer), also after a restart.
        (d, c) = restart(d, c).await;
        post(&c, cat.id, a.room, "make it bluer", None).await;
        let turns = m.asked(3).await;
        assert_eq!(pictures(&turns), if m.paints { vec![("image-1.png".to_string(), 2)] } else { vec![] }, "{}: {turns:?}", m.name);
        assert_eq!(words(&turns[turns.len() - 1..]).contains("[Attached: image-1.png, the last picture you made here."), m.paints);
        answered(&c, &a, "answer 3").await;

        // Mentioned in another room, held at a limit, mlcd restarts, the limit resets.
        m.replies.lock().push_back(Reply::Refuse(LlmError::RateLimited { message: "limit".into(), retry_after_ms: Some(3 * 3_600_000) }));
        post(&c, cat.id, Room::channel(general.id), &format!("@the-{} now with this one", m.name), Some(("second.png", 102))).await;
        assert_eq!(pictures(&m.asked(4).await), [("second.png".into(), 102)]);
        answered(&c, &a, "Paused: ").await;
        (d, c) = restart(d, c).await;
        testing::advance_clock(&d, 4 * 3_600_000);
        let turns = m.asked(5).await;
        assert_eq!(pictures(&turns), [("second.png".into(), 102)], "{}: {turns:?}", m.name);
        assert!(words(&turns).contains("now with this one") && words(&turns).contains("The limit reset; continuing."), "{turns:?}");
        answered(&c, &a, "answer 5").await;

        // A cleared room is a new start.
        c.call(Request::ClearRoom { room: a.room }).await.unwrap();
        post(&c, cat.id, a.room, "make it bluer", None).await;
        assert!(pictures(&m.asked(6).await).is_empty());
        answered(&c, &a, "answer 6").await;
    }
    drop(c);
    d.shutdown().await;
}
