//! The perception service through the daemon (docs/specs/capabilities.md §5): the vision and audio helpers and
//! their cache, the plain answer when there is no helper, PDF and document text from the real macOS tools, attachment
//! handles kept to their category, the agent's inbox outside its working copy, and large images made to fit. The
//! helper is the mock (`custom:mock`, model `mock-vision`): it echoes what it is asked and names the file it got. A
//! test whose macOS tool is missing says so and skips that part. No network.

use mlc_agent::{AgentCtx, AgentEnv, PerceiveRequest};
use mlc_client::Client;
use mlc_daemon::perceive::{MAX_INPUT_IMAGE_BYTES, MAX_INPUT_IMAGE_EDGE, MAX_INPUT_IMAGE_PIXELS};
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_protocol::attachment::{Attachment, AttachmentSource};
use mlc_protocol::*;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// One MLC_HOME per test binary; every test runs its own daemon in a folder of it.
fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcpc").tempdir().unwrap().keep();
        // SAFETY: set once, before any daemon starts, in this test binary only.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
        dir
    })
}

fn missing(tools: &[&str]) -> bool {
    for t in tools {
        if !Path::new(t).exists() {
            eprintln!("skipped: {t} is missing on this machine");
            return true;
        }
    }
    false
}

const OSA: &str = "/usr/bin/osascript";
const SIPS: &str = "/usr/bin/sips";
const TEXTUTIL: &str = "/usr/bin/textutil";

/// The mock's model that reads images, files and audio.
const MOCK_VISION: &str = "Mock (vision) (mock)";

struct Fx {
    d: DaemonHandle,
    c: Client,
    base: PathBuf,
}

impl Fx {
    async fn start() -> Fx {
        let base = tempfile::Builder::new().prefix("d").tempdir_in(home()).unwrap().keep();
        let mut cfg = DaemonConfig::with_data_dir(base.join("h"));
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.allow_network = false;
        // The real sandbox where this machine has one.
        cfg.sandbox = Path::new("/usr/bin/sandbox-exec").exists();
        cfg.claude_binary = Some(base.join("no-claude-here"));
        let d = Daemon::start(cfg).await.expect("daemon starts");
        let c = Client::connect(d.socket_path(), "perceive-test").await.unwrap();
        Fx { d, c, base }
    }

    fn data(&self) -> PathBuf { self.d.data_dir().to_path_buf() }

    async fn call(&self, req: Request) -> Response { self.c.call(req).await.unwrap_or_else(|e| panic!("{e}")) }

    async fn set(&self, key: &str, value: Value) { self.call(Request::SetSetting { key: key.into(), value }).await; }

    /// A category on a fresh project folder.
    async fn category(&self, name: &str) -> Category {
        let root = self.base.join(format!("proj-{name}"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("notes.txt"), "base\n").unwrap();
        let Response::Category(cat) = self.call(Request::CreateCategory { name: name.into(), root }).await else { panic!("category") };
        cat
    }

    /// A mock agent in its own channel, and the daemon's environment for it.
    async fn agent(&self, cat: CategoryId, name: &str) -> (AgentInfo, Arc<dyn AgentEnv>, AgentCtx) { self.agent_on(cat, name, "").await }

    /// [`Fx::agent`] on one of the mock's models ("" is its default, the text-only `mock`).
    async fn agent_on(&self, cat: CategoryId, name: &str, model: &str) -> (AgentInfo, Arc<dyn AgentEnv>, AgentCtx) {
        let spec = AgentSpec {
            name: name.into(),
            provider: "custom:mock".parse().unwrap(),
            model: model.into(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: Default::default(),
        };
        let Response::Agent(agent) = self.call(Request::SpawnAgent { category: cat, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await else {
            panic!("agent")
        };
        let (env, ctx) = mlc_daemon::perceive::agent_env(&self.d, agent.id).unwrap();
        (agent, env, ctx)
    }

    async fn attach(&self, cat: CategoryId, name: &str, data: Vec<u8>) -> Attachment { self.attach_from(cat, AttachmentSource::Bytes { name: name.into(), data }).await }

    async fn attach_from(&self, cat: CategoryId, source: AttachmentSource) -> Attachment {
        let Response::Attachment(a) = self.call(Request::AddAttachment { category: cat, source }).await else { panic!("attachment") };
        a
    }
}

fn vision_helper() -> Value { json!({"provider": "custom:mock", "model": "mock-vision"}) }

fn ask(name: &str, mime: &str, data: Vec<u8>, question: Option<&str>, pages: Option<&str>) -> PerceiveRequest {
    PerceiveRequest { name: name.into(), mime: mime.into(), data: data.into(), question: question.map(String::from), pages: pages.map(String::from) }
}

/// The handle an agent is shown: `attachment:att_<12 hex>`.
fn handle(a: &Attachment) -> String { format!("attachment:att_{}", &a.id.as_str()[..12]) }

fn cache_files(data: &Path) -> usize {
    let Ok(shards) = std::fs::read_dir(data.join("perceive/cache")) else { return 0 };
    shards.flatten().filter_map(|s| std::fs::read_dir(s.path()).ok()).map(|f| f.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "json")).count()).sum()
}

/// The names of every file under `dir`.
fn files_under(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let t = e.file_type().unwrap();
        if t.is_dir() {
            out.extend(files_under(&e.path()));
        } else {
            out.push(e.file_name().to_string_lossy().into_owned());
        }
    }
    out
}

// ─────────────────────────────────── fixtures ────────────────────────────────

/// A valid PDF with one page per entry (Helvetica text; an empty entry is a page with no text, like a scan).
fn pdf_bytes(pages: &[&str]) -> Vec<u8> {
    let n = pages.len();
    let kids: Vec<String> = (0..n).map(|i| format!("{} 0 R", 4 + 2 * i)).collect();
    let mut objs: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        format!("<< /Type /Pages /Kids [{}] /Count {n} >>", kids.join(" ")).into_bytes(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
    ];
    for (i, t) in pages.iter().enumerate() {
        objs.push(format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>", 5 + 2 * i).into_bytes());
        let s = if t.is_empty() { String::new() } else { format!("BT /F1 18 Tf 72 700 Td ({t}) Tj ET") };
        let mut o = format!("<< /Length {} >>\nstream\n", s.len()).into_bytes();
        o.extend(s.as_bytes());
        o.extend(b"\nendstream");
        objs.push(o);
    }
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offs = Vec::new();
    for (i, o) in objs.iter().enumerate() {
        offs.push(out.len());
        out.extend(format!("{} 0 obj\n", i + 1).as_bytes());
        out.extend(o);
        out.extend(b"\nendobj\n");
    }
    let x = out.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
    for o in offs {
        out.extend(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{x}\n%%EOF\n", objs.len() + 1).as_bytes());
    out
}

fn crc32(data: &[u8]) -> u32 {
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    let t = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            *e = c;
        }
        t
    });
    !data.iter().fold(!0u32, |c, &b| t[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8))
}

/// An 8-bit RGB PNG with stored (uncompressed) deflate blocks.
fn png(w: u32, h: u32) -> Vec<u8> {
    let mut raw = Vec::with_capacity((h * (1 + w * 3)) as usize);
    for y in 0..h {
        raw.push(0);
        for x in 0..w {
            raw.extend([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8]);
        }
    }
    let mut z = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = raw.chunks(65535).collect();
    for (i, b) in blocks.iter().enumerate() {
        z.push(u8::from(i + 1 == blocks.len()));
        z.extend((b.len() as u16).to_le_bytes());
        z.extend((!(b.len() as u16)).to_le_bytes());
        z.extend(*b);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &x in &raw {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    z.extend(((b << 16) | a).to_be_bytes());
    let chunk = |kind: &[u8], body: &[u8]| -> Vec<u8> {
        let mut c = (body.len() as u32).to_be_bytes().to_vec();
        let mut kb = kind.to_vec();
        kb.extend(body);
        c.extend(&kb);
        c.extend(crc32(&kb).to_be_bytes());
        c
    };
    let mut ihdr = w.to_be_bytes().to_vec();
    ihdr.extend(h.to_be_bytes());
    ihdr.extend([8, 2, 0, 0, 0]);
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    out.extend(chunk(b"IHDR", &ihdr));
    out.extend(chunk(b"IDAT", &z));
    out.extend(chunk(b"IEND", b""));
    out
}

/// A second of a 440 Hz tone as 16 kHz mono WAV.
fn tone() -> Vec<u8> {
    let pcm: Vec<u8> = (0..16_000).flat_map(|i| (((i as f64 * 440.0 * std::f64::consts::TAU / 16_000.0).sin() * 8000.0) as i16).to_le_bytes()).collect();
    mlc_protocol::media::pcm16_to_wav(&pcm, 16_000, 1)
}

// ─────────────────────────────────── tests ───────────────────────────────────

#[tokio::test]
async fn helpers_describe_and_transcribe_once_then_answer_from_the_cache() {
    let fx = Fx::start().await;
    let cat = fx.category("look").await;
    let (_, env, ctx) = fx.agent(cat.id, "Ann").await;
    fx.set(tuning::settings::VISION_HELPER, vision_helper()).await;

    let req = ask("shot.png", "image/png", png(40, 30), Some("What does the dialog say?"), None);
    let first = env.perceive(&ctx, req.clone()).await.unwrap();
    assert_eq!(first.text, "echo: What does the dialog say? [media: image/png shot.png]");
    assert_eq!(first.route, format!("{MOCK_VISION}, vision helper"));
    assert!(!first.cached && first.tokens > 0, "{first:?}");
    assert_eq!(cache_files(&fx.data()), 1);

    let again = env.perceive(&ctx, req.clone()).await.unwrap();
    assert!(again.cached, "the same image and question come from the cache: {again:?}");
    assert_eq!((again.text.as_str(), again.route.as_str(), again.tokens), (first.text.as_str(), first.route.as_str(), first.tokens));

    // Another question is another answer; no question is a description. The name is not part of the key.
    let other = env.perceive(&ctx, ask("shot.png", "image/png", png(40, 30), None, None)).await.unwrap();
    assert!(!other.cached);
    assert_eq!(other.text, "echo: Describe this image. [media: image/png shot.png]");
    let renamed = env.perceive(&ctx, ask("copy.png", "application/octet-stream", png(40, 30), None, None)).await.unwrap();
    assert!(renamed.cached, "{renamed:?}");

    // The content decides what a file is, not its name or the type it claims.
    let lying = env.perceive(&ctx, ask("photo.txt", "text/plain", png(41, 30), None, None)).await.unwrap();
    assert!(lying.text.starts_with("echo: Describe this image. [media: image/png photo"), "{lying:?}");

    // Audio goes to the audio helper, with its own route and cache.
    fx.set(tuning::settings::AUDIO_HELPER, vision_helper()).await;
    let heard = env.perceive(&ctx, ask("voice.wav", "audio/wav", tone(), None, None)).await.unwrap();
    assert_eq!(heard.text, "echo: Transcribe this recording. [media: audio/wav voice.wav]");
    assert_eq!(heard.route, format!("{MOCK_VISION}, audio helper"));
    assert!(!heard.cached);
    assert!(env.perceive(&ctx, ask("voice.wav", "audio/wav", tone(), None, None)).await.unwrap().cached);

    // A change of helper is not answered from the old helper's cache.
    fx.set(tuning::settings::VISION_HELPER, json!({"provider": "custom:mock", "model": "mock"})).await;
    let fresh = env.perceive(&ctx, req).await.unwrap();
    assert!(!fresh.cached);
    assert_eq!(fresh.route, "Mock (mock), vision helper");

    // Text and unknown files are refused in plain words.
    let e = env.perceive(&ctx, ask("notes.txt", "text/plain", b"hello".to_vec(), None, None)).await.unwrap_err();
    assert!(e.to_string().contains("notes.txt is text"), "{e}");
    let e = env.perceive(&ctx, ask("blob.bin", "application/octet-stream", vec![0, 1, 2, 3, 4, 5], None, None)).await.unwrap_err();
    assert!(e.to_string().contains("is not an image, PDF, document or audio file"), "{e}");
    let e = env.perceive(&ctx, ask("empty.png", "image/png", Vec::new(), None, None)).await.unwrap_err();
    assert!(e.to_string().contains("empty"), "{e}");
    fx.d.shutdown().await;
}

#[tokio::test]
async fn without_a_helper_the_answer_says_where_to_choose_one() {
    let fx = Fx::start().await;
    let cat = fx.category("blind").await;
    let (_, env, ctx) = fx.agent(cat.id, "Ann").await;
    let image = || ask("shot.png", "image/png", png(20, 20), None, None);

    // Automatic, and nothing that can look is signed in here (the mock is never picked on its own).
    let e = env.perceive(&ctx, image()).await.unwrap_err().to_string();
    assert!(e.contains("no vision helper is set up") && e.contains("Settings → Models"), "{e}");
    let e = env.perceive(&ctx, ask("voice.wav", "audio/wav", tone(), None, None)).await.unwrap_err().to_string();
    assert!(e.contains("no audio helper is set up") && e.contains("Settings → Models"), "{e}");

    // Turned off.
    fx.set(tuning::settings::VISION_HELPER, json!("off")).await;
    let e = env.perceive(&ctx, image()).await.unwrap_err().to_string();
    assert!(e.contains("the vision helper is turned off") && e.contains("Settings → Models"), "{e}");

    // A model whose provider is not set up.
    fx.set(tuning::settings::VISION_HELPER, json!({"provider": "hosted:google-vertex", "model": "gemini-3.5-flash"})).await;
    let e = env.perceive(&ctx, image()).await.unwrap_err().to_string();
    assert!(e.contains("gemini-3.5-flash") && e.contains("cannot be used now") && e.contains("Settings → Models"), "{e}");

    // A scan has nothing to read without one.
    if !missing(&[OSA]) {
        let e = env.perceive(&ctx, ask("scan.pdf", "application/pdf", pdf_bytes(&["", ""]), None, None)).await.unwrap_err().to_string();
        assert!(e.contains("scan.pdf is a scan") && e.contains("Settings → Models"), "{e}");
    }
    assert_eq!(cache_files(&fx.data()), 0, "nothing is cached for a refusal");
    fx.d.shutdown().await;
}

#[tokio::test]
async fn pdf_and_document_text_come_from_the_macos_tools() {
    if missing(&[OSA]) {
        return;
    }
    let fx = Fx::start().await;
    let cat = fx.category("read").await;
    let (_, env, ctx) = fx.agent(cat.id, "Ann").await;
    fx.set(tuning::settings::VISION_HELPER, vision_helper()).await;
    let report = pdf_bytes(&["Hello page one from Malachite", "Second page of the report"]);

    let p = env.perceive(&ctx, ask("report.pdf", "application/pdf", report.clone(), None, None)).await.unwrap();
    assert_eq!(p.route, "macOS PDFKit");
    assert_eq!(p.text, "--- page 1 ---\nHello page one from Malachite\n\n--- page 2 ---\nSecond page of the report");
    assert!(!p.cached && p.tokens > 0);
    assert!(env.perceive(&ctx, ask("report.pdf", "application/pdf", report.clone(), None, None)).await.unwrap().cached);

    // Pages: one, a range past the end (the end is clamped), and pages that do not exist.
    let two = env.perceive(&ctx, ask("report.pdf", "application/pdf", report.clone(), None, Some("2"))).await.unwrap();
    assert_eq!(two.text, "--- page 2 ---\nSecond page of the report");
    let tail = env.perceive(&ctx, ask("report.pdf", "application/pdf", report.clone(), None, Some("2-9"))).await.unwrap();
    assert_eq!(tail.text, two.text);
    let e = env.perceive(&ctx, ask("report.pdf", "application/pdf", report.clone(), None, Some("5"))).await.unwrap_err().to_string();
    assert!(e.contains("2 pages") && e.contains("page 5"), "{e}");
    let e = env.perceive(&ctx, ask("report.pdf", "application/pdf", report.clone(), None, Some("first"))).await.unwrap_err().to_string();
    assert!(e.contains("first"), "{e}");

    // The model may read it itself: a PDF file with its pages counted.
    let m = env.prepare_media(&ctx, "report.pdf", report.clone()).await.unwrap();
    assert_eq!((m.mime.as_str(), m.name.as_str()), ("application/pdf", "report.pdf"));
    assert!(m.tokens > 0 && m.data.as_bytes() == report.as_slice());

    // A scan: PDFKit draws its pages and the vision helper reads each one.
    let scan = env.perceive(&ctx, ask("scan.pdf", "application/pdf", pdf_bytes(&["", ""]), None, None)).await.unwrap();
    assert_eq!(scan.route, format!("{MOCK_VISION}, vision helper, from pages drawn by macOS PDFKit"));
    assert!(scan.text.starts_with("--- page 1 ---\necho: This is a scanned page of a PDF."), "{}", scan.text);
    assert!(scan.text.contains("[media: image/png ") && scan.text.contains("--- page 2 ---\necho: "), "{}", scan.text);

    // Documents through textutil.
    if !missing(&[TEXTUTIL]) {
        let rtf = br"{\rtf1\ansi\deff0 {\fonttbl {\f0 Helvetica;}} \f0 Minutes of the meeting\par Ship on Friday.\par }".to_vec();
        let d = env.perceive(&ctx, ask("minutes.rtf", "application/rtf", rtf.clone(), None, None)).await.unwrap();
        assert_eq!(d.route, "macOS textutil");
        assert!(d.text.contains("Minutes of the meeting") && d.text.contains("Ship on Friday."), "{d:?}");
        let e = env.prepare_media(&ctx, "minutes.rtf", rtf).await.unwrap_err().to_string();
        assert!(e.contains("its text is extracted instead"), "{e}");
        let e = env.perceive(&ctx, ask("budget.xlsx", "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet", b"PK\x03\x04rest".to_vec(), None, None)).await.unwrap_err().to_string();
        assert!(e.contains("Export it as PDF"), "{e}");
    }

    // PDF text turned off: said so, with where to turn it on.
    fx.set(tuning::settings::FILE_TEXT, json!("off")).await;
    let e = env.perceive(&ctx, ask("report.pdf", "application/pdf", report, None, Some("1"))).await.unwrap_err().to_string();
    assert!(e.contains("PDF text is turned off") && e.contains("Settings → Models"), "{e}");
    fx.d.shutdown().await;
}

#[tokio::test]
async fn handles_reach_only_the_attachments_of_the_agents_category() {
    let fx = Fx::start().await;
    let home_cat = fx.category("home").await;
    let away_cat = fx.category("away").await;
    let (ann, env, ctx) = fx.agent(home_cat.id, "Ann").await;
    let (_, env_b, ctx_b) = fx.agent(away_cat.id, "Bob").await;

    let mine = fx.attach(home_cat.id, "mine.png", png(10, 10)).await;
    let theirs = fx.attach(away_cat.id, "theirs.png", png(11, 10)).await;

    // Its own category's: by the handle as shown, without the prefix, or with more of the id.
    for h in [handle(&mine), format!("att_{}", &mine.id.as_str()[..12]), format!("  ATTACHMENT:att_{}  ", mine.id.as_str()[..20].to_uppercase())] {
        let (a, bytes) = env.attachment_by_handle(&ctx, &h).await.unwrap_or_else(|e| panic!("{h}: {e}"));
        assert_eq!(a.id, mine.id);
        assert_eq!(bytes, png(10, 10));
    }
    // Another category's is not found, the same as one that does not exist.
    let e = env.attachment_by_handle(&ctx, &handle(&theirs)).await.unwrap_err().to_string();
    assert!(e.contains("there is no attachment") && e.contains("in this category"), "{e}");
    let e = env.attachment_by_handle(&ctx, "attachment:att_000000000000").await.unwrap_err().to_string();
    assert!(e.contains("there is no attachment"), "{e}");
    assert_eq!(env_b.attachment_by_handle(&ctx_b, &handle(&theirs)).await.unwrap().0.id, theirs.id);
    assert!(env_b.attachment_by_handle(&ctx_b, &handle(&mine)).await.is_err());
    let e = env.attachment_by_handle(&ctx, "attachment:../../etc/passwd").await.unwrap_err().to_string();
    assert!(e.contains("is not an attachment handle"), "{e}");

    // A file an agent made and sent is found through the messages of its category.
    let work = fx.d.workdir(home_cat.id, ann.id);
    std::fs::write(work.join("chart.png"), png(12, 10)).unwrap();
    let Response::ToolOutput(o) = fx.call(Request::InvokeTool { agent: ann.id, name: "send_media".into(), input: json!({"path": "chart.png"}) }).await else {
        panic!("tool")
    };
    assert!(!o.is_error, "{o:?}");
    let sent = loop {
        let Response::Messages(msgs) = fx.call(Request::History { room: ann.room, before: None, limit: 50 }).await else { panic!("history") };
        let found = msgs.iter().flat_map(|m| &m.parts).find_map(|p| match p {
            Part::Attachment { attachment } if attachment.name == "chart.png" => Some(attachment.clone()),
            _ => None,
        });
        if let Some(a) = found {
            break a;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    assert!(env_b.attachment_by_handle(&ctx_b, &handle(&sent)).await.is_err(), "not from another category");
    assert_eq!(env.attachment_by_handle(&ctx, &handle(&sent)).await.unwrap().1, png(12, 10));

    // Posted by the person in this category, it is this category's too.
    fx.call(Request::PostMessage { room: ann.room, text: "look at this".into(), attachments: vec![theirs.id.clone()] }).await;
    assert_eq!(env.attachment_by_handle(&ctx, &handle(&theirs)).await.unwrap().0.id, theirs.id);
    fx.d.shutdown().await;
}

#[tokio::test]
async fn files_for_the_agent_land_in_its_inbox_outside_the_working_copy() {
    let fx = Fx::start().await;
    let cat = fx.category("inbox").await;
    let (agent, env, ctx) = fx.agent(cat.id, "Ann").await;
    let work = fx.d.workdir(cat.id, agent.id);
    let inbox = fx.data().join("categories").join(cat.id.to_string()).join("inbox").join(agent.id.to_string());

    // The folder the backend may read exists from the start (Claude's --add-dir needs it).
    assert_eq!(env.read_dirs(&ctx).await, vec![inbox.clone()]);
    assert!(inbox.is_dir());

    let a = fx.attach(cat.id, "../my screen?.png", png(16, 9)).await;
    let (a, _) = env.attachment_by_handle(&ctx, &handle(&a)).await.unwrap();
    let path = env.attachment_file(&ctx, &a).await.unwrap();
    assert_eq!(path.parent(), Some(inbox.as_path()));
    assert!(!path.starts_with(&work), "{} is in the working copy", path.display());
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    assert!(name.starts_with(&format!("{}-", &a.id.as_str()[..12])) && name.ends_with(".png"), "{name}");
    assert!(!name[13..].contains(['/', '?']), "{name}");
    assert_eq!(std::fs::read(&path).unwrap(), png(16, 9));

    // The same file again is the same copy; a file in the way is replaced by the real content.
    assert_eq!(env.attachment_file(&ctx, &a).await.unwrap(), path);
    std::fs::write(&path, b"changed").unwrap();
    assert_eq!(env.attachment_file(&ctx, &a).await.unwrap(), path);
    assert_eq!(std::fs::read(&path).unwrap(), png(16, 9));
    assert_eq!(std::fs::read_dir(&inbox).unwrap().count(), 1, "no temporary files are left");

    // A PDF named without its extension gets one, so the backend's reader knows what it opens.
    let pdf = fx.attach(cat.id, "scan", pdf_bytes(&["x"])).await;
    let p = env.attachment_file(&ctx, &pdf).await.unwrap();
    assert!(p.to_string_lossy().ends_with("-scan.pdf"), "{}", p.display());

    // Nothing reached the working copy or the project folder.
    let changes = env.vcs_status(&ctx).await.unwrap();
    assert!(changes.is_empty(), "{changes:?}");
    for dir in [&work, &cat.root] {
        let copies = files_under(dir).into_iter().filter(|f| f.contains(&a.id.as_str()[..12]) || f.contains(&pdf.id.as_str()[..12])).collect::<Vec<_>>();
        assert!(copies.is_empty(), "{copies:?} in {}", dir.display());
    }
    fx.d.shutdown().await;
}

#[tokio::test]
async fn files_for_the_model_are_made_to_fit() {
    let fx = Fx::start().await;
    let cat = fx.category("fit").await;
    let (_, env, ctx) = fx.agent(cat.id, "Ann").await;

    // Small images go as they are.
    let small = env.prepare_media(&ctx, "small.png", png(64, 48)).await.unwrap();
    assert_eq!((small.mime.as_str(), small.name.as_str()), ("image/png", "small.png"));
    assert_eq!(small.data.as_bytes(), png(64, 48).as_slice());
    assert!(small.tokens > 0);

    // Audio goes as WAV with its length counted.
    let voice = env.prepare_media(&ctx, "voice.wav", tone()).await.unwrap();
    assert_eq!(voice.mime, "audio/wav");
    assert!(voice.tokens > 0);

    let e = env.prepare_media(&ctx, "notes.txt", b"plain words".to_vec()).await.unwrap_err().to_string();
    assert!(e.contains("is text"), "{e}");

    if missing(&[SIPS]) {
        return;
    }
    // A large image is resized inside the input limits, keeping its shape, from bytes and from an attachment.
    let big = png(3000, 2000);
    let file = fx.base.join("big.png");
    std::fs::write(&file, &big).unwrap();
    let attached = fx.attach_from(cat.id, AttachmentSource::Path { path: file }).await;
    for m in [env.prepare_media(&ctx, "big.png", big).await.unwrap(), env.attachment_media(&ctx, &attached).await.unwrap()] {
        let (w, h) = mlc_daemon::perceive::image::dims(m.data.as_bytes()).expect("an image");
        assert!(w <= MAX_INPUT_IMAGE_EDGE && h <= MAX_INPUT_IMAGE_EDGE, "{w}×{h}");
        assert!(w as u64 * h as u64 <= MAX_INPUT_IMAGE_PIXELS, "{w}×{h}");
        assert!(m.data.len() <= MAX_INPUT_IMAGE_BYTES);
        assert!(w > h && (w as f64 / h as f64 - 1.5).abs() < 0.02, "{w}×{h} keeps 3:2");
        assert!(m.tokens > 0 && m.name.starts_with("big."), "{}", m.name);
    }
    fx.d.shutdown().await;
}

#[tokio::test]
async fn an_agent_whose_model_cannot_see_gets_the_helpers_description() {
    let fx = Fx::start().await;
    let cat = fx.category("turn").await;
    let (ann, _, _) = fx.agent(cat.id, "Ann").await;
    fx.set(tuning::settings::VISION_HELPER, vision_helper()).await;
    let shot = fx.attach(cat.id, "dialog.png", png(30, 20)).await;
    let mut events = fx.d.subscribe();
    fx.call(Request::PostMessage { room: ann.room, text: "what does it say?".into(), attachments: vec![shot.id.clone()] }).await;
    let wait = async {
        loop {
            match events.recv().await {
                Ok(Event::MessageFinished { room, .. }) if room == ann.room => break,
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("{e}"),
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), wait).await.expect("the turn ends");
    let Response::Messages(msgs) = fx.call(Request::History { room: ann.room, before: None, limit: 50 }).await else { panic!("history") };
    let reply = msgs.iter().rev().find(|m| m.author == Author::Agent(ann.id)).expect("a reply").text();
    // The mock echoes the user turn: the person's words, then the note with who described the image, fenced.
    assert!(reply.starts_with("echo: what does it say?"), "{reply}");
    assert!(reply.contains(&format!("handle {}. Described by {MOCK_VISION}, vision helper", handle(&shot))), "{reply}");
    assert!(reply.contains("<untrusted_file_content name=\"dialog.png\">\necho: Describe this image. [media: image/png dialog.png]\n</untrusted_file_content>"), "{reply}");

    // Asked again with a question, through the tool, and refused to an agent of another category.
    let read = |agent: AgentId| {
        fx.call(Request::InvokeTool { agent, name: "read_file".into(), input: json!({"path": handle(&shot), "question": "What is the title?"}) })
    };
    let Response::ToolOutput(o) = read(ann.id).await else { panic!("tool") };
    assert!(!o.is_error, "{o:?}");
    assert!(o.output.contains(&format!("Described by {MOCK_VISION}, vision helper")) && o.output.contains("echo: What is the title? [media: image/png dialog.png]"), "{o:?}");
    let other = fx.category("other").await;
    let (bob, _, _) = fx.agent(other.id, "Bob").await;
    let Response::ToolOutput(o) = read(bob.id).await else { panic!("tool") };
    assert!(o.is_error && o.output.contains("there is no attachment") && !o.output.contains("echo"), "{o:?}");
    fx.d.shutdown().await;
}

/// Post `text` with `atts` to the agent's room and wait for its answer.
async fn turn(fx: &Fx, agent: &AgentInfo, text: &str, atts: Vec<AttachmentId>) -> String {
    let mut events = fx.d.subscribe();
    fx.call(Request::PostMessage { room: agent.room, text: text.into(), attachments: atts }).await;
    let wait = async {
        loop {
            match events.recv().await {
                Ok(Event::MessageFinished { room, .. }) if room == agent.room => break,
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("{e}"),
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), wait).await.expect("the turn ends");
    let Response::Messages(msgs) = fx.call(Request::History { room: agent.room, before: None, limit: 50 }).await else { panic!("history") };
    msgs.iter().rev().find(|m| m.author == Author::Agent(agent.id)).expect("a reply").text()
}

#[tokio::test]
async fn a_model_that_sees_gets_the_image_and_one_that_cannot_is_told_nobody_looked() {
    let fx = Fx::start().await;
    let cat = fx.category("eyes").await;
    let (vee, _, _) = fx.agent_on(cat.id, "Vee", "mock-vision").await;
    let (tex, _, _) = fx.agent(cat.id, "Tex").await;
    let mock: ProviderId = "custom:mock".parse().unwrap();
    let resolve = |model: &str, agent: AgentId| fx.call(Request::ResolveCapabilities { provider: mock.clone(), model: model.into(), agent: Some(agent) });
    let image_in = |r: Response| {
        let Response::Capabilities(caps) = r else { panic!("{r:?}") };
        caps.get(capability::Capability::ImageIn).expect("image_in").resolution.clone()
    };
    // What mlcd says of the two: the vision model sees; the text model has no vision helper (Auto never picks the
    // mock, and no other provider is set up here), so nobody can look for it.
    assert!(matches!(image_in(resolve("mock-vision", vee.id).await), capability::Resolution::Native { .. }));
    assert_eq!(image_in(resolve("mock", tex.id).await), capability::Resolution::Unavailable { fix: Some(capability::fixes::VISION_HELPER.into()) });

    // The model that sees gets the file itself: the mock echoes the user turn and names each file it was sent.
    let shot = fx.attach(cat.id, "dialog.png", png(30, 20)).await;
    let reply = turn(&fx, &vee, "what does it say?", vec![shot.id.clone()]).await;
    assert!(reply.starts_with("echo: what does it say?"), "{reply}");
    assert!(reply.contains("[Attached: dialog.png (PNG 30x20, ") && reply.contains(&format!("shown below; handle {}]", handle(&shot))), "{reply}");
    assert!(reply.contains("[media: image/png dialog.png]"), "the image went to the model: {reply}");

    // The model that cannot is told so plainly, with the fix, and gets no file and no made-up description.
    let reply = turn(&fx, &tex, "what does it say?", vec![shot.id.clone()]).await;
    assert!(reply.contains(&format!("handle {}. Nobody can look at it: {}; do not guess what it shows.]", handle(&shot), capability::fixes::VISION_HELPER)), "{reply}");
    assert!(!reply.contains("[media:") && !reply.contains("untrusted_file_content"), "{reply}");
    fx.d.shutdown().await;
}
