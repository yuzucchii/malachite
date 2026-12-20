//! Background removal with Apple Vision (`perceive::cutout`) against the real `osascript` and Vision, inside the
//! daemon's narrow sandbox. Fixtures are PNGs made from bytes (shapes Vision is known to find). A Mac without
//! `osascript` or Vision (macOS before 14) says so and passes. Vision's boxes move by a pixel between runs, so the
//! assertions are loose: alpha at chosen points, subject counts, boxes within a few pixels. No network.

use mlc_daemon::perceive::cutout::{self, CutOptions, CutoutError, Cutout};
use mlc_daemon::perceive::Runner;
use mlc_protocol::media::{Region, SubjectPick};
use mlc_protocol::subzero::{ProcOwner, Spawned};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const OSA: &str = "/usr/bin/osascript";

/// One MLC_HOME per test binary (sub-zero in-process mode); every spawn reported is recorded.
fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlccutout").tempdir().unwrap().keep();
        // SAFETY: set once, before anything runs, in this test binary only.
        unsafe {
            std::env::set_var("MLC_HOME", &dir);
            std::env::set_var("MLC_SUBZERO", "inproc");
        }
        mlc_protocol::subzero::set_spawn_reporter(Some(Arc::new(|s: Spawned| spawned().lock().unwrap().push(s))));
        dir.canonicalize().unwrap()
    })
}

fn spawned() -> &'static Mutex<Vec<Spawned>> {
    static S: OnceLock<Mutex<Vec<Spawned>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(Vec::new()))
}

/// A sandboxed runner with its own scratch root, the daemon's secrets denied.
fn runner() -> Runner {
    let base = tempfile::Builder::new().prefix("r").tempdir_in(home()).unwrap().keep();
    let mut r = Runner::new(base.join("perceive/tmp"));
    r.state_dir = Some(home().join("sandbox"));
    r.secret_paths = vec![base.join("auth"), base.join("malachite.db")];
    r.deny_unix_sockets = vec![base.join("mlcd.sock")];
    r
}

/// Whether this Mac can cut at all; says why not when it cannot.
async fn vision() -> bool {
    home();
    if !Path::new(OSA).exists() {
        eprintln!("skipped: {OSA} is missing on this machine");
        return false;
    }
    match cutout::cut(&runner(), &disc(), "disc.png", &CutOptions::default()).await {
        Err(CutoutError::Unavailable(m)) => {
            eprintln!("skipped: {m}");
            false
        }
        _ => true,
    }
}

// ─────────────────────────────────── fixtures ────────────────────────────────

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
fn png(w: u32, h: u32, px: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
    let mut raw = Vec::with_capacity((h * (1 + w * 3)) as usize);
    for y in 0..h {
        raw.push(0);
        for x in 0..w {
            raw.extend(px(x, y));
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

const WHITE: [u8; 3] = [255, 255, 255];
const RED: [u8; 3] = [217, 26, 26];
const BLUE: [u8; 3] = [26, 51, 217];
const YELLOW: [u8; 3] = [240, 210, 20];

/// Inside a disc whose bounding square starts at (x0, y0) with side `d`.
fn in_disc(x: u32, y: u32, x0: u32, y0: u32, d: u32) -> bool {
    let r = d as f64 / 2.0;
    let (dx, dy) = (x as f64 + 0.5 - (x0 as f64 + r), y as f64 + 0.5 - (y0 as f64 + r));
    dx * dx + dy * dy <= r * r
}

fn in_rect(x: u32, y: u32, x0: u32, y0: u32, w: u32, h: u32) -> bool { x >= x0 && x < x0 + w && y >= y0 && y < y0 + h }

/// 400x300 white, a red disc at 140,90 of size 120.
fn disc() -> Vec<u8> { png(400, 300, |x, y| if in_disc(x, y, 140, 90, 120) { RED } else { WHITE }) }

/// 600x300 white, a red disc at 60,90 of size 120 and a blue rectangle at 380,60 of 140x180.
fn two() -> Vec<u8> {
    png(600, 300, |x, y| {
        if in_disc(x, y, 60, 90, 120) {
            RED
        } else if in_rect(x, y, 380, 60, 140, 180) {
            BLUE
        } else {
            WHITE
        }
    })
}

/// Pseudo-random pixels in 3 px blocks.
fn noise(x: u32, y: u32) -> [u8; 3] {
    let (x, y) = (x / 3, y / 3);
    let mut v = (x as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (y as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    v ^= v >> 29;
    v = v.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    v ^= v >> 32;
    let b = v.to_le_bytes();
    [b[0], b[1], b[2]]
}

/// The alpha of `png` at each point, and its size, read by AppKit (no PNG decoder in this crate).
async fn alpha_at(png: &[u8], points: &[(u32, u32)]) -> (u32, u32, Vec<u8>) {
    let dir = tempfile::Builder::new().prefix("probe").tempdir_in(home()).unwrap();
    let p = dir.path().join("p.png");
    std::fs::write(&p, png).unwrap();
    let script = "ObjC.import('AppKit'); function run(a) { var r = $.NSBitmapImageRep.imageRepWithContentsOfFile(a[0]); \
        var out = [Number(r.pixelsWide), Number(r.pixelsHigh)]; for (var i = 1; i < a.length; i += 2) \
        out.push(Math.round(255 * Number(r.colorAtXY(parseInt(a[i], 10), parseInt(a[i + 1], 10)).alphaComponent))); return out.join(','); }";
    let mut words: Vec<String> = [OSA, "-l", "JavaScript", "-e", script, p.to_str().unwrap()].iter().map(|s| s.to_string()).collect();
    for (x, y) in points {
        words.push(x.to_string());
        words.push(y.to_string());
    }
    let mut req = mlc_policy::ExecRequest::new(mlc_policy::sh_join(&words), dir.path()).timeout(std::time::Duration::from_secs(60));
    req.sandboxed = false;
    req.env.push(("PATH".into(), "/usr/bin:/bin".into()));
    let out = mlc_policy::exec(req).await.unwrap();
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let v: Vec<u32> = out.stdout.trim().split(',').map(|s| s.parse().unwrap()).collect();
    (v[0], v[1], v[2..].iter().map(|&a| a as u8).collect())
}

fn near(got: u32, want: u32, slack: u32) -> bool { got.abs_diff(want) <= slack }

fn input_error(e: &CutoutError, has: &str) {
    match e {
        CutoutError::Input(m) => assert!(m.contains(has), "{m:?} lacks {has:?}"),
        other => panic!("expected an input error with {has:?}, got {other:?}"),
    }
}

/// One disc found and cut: transparent corner, opaque centre, a box about 139,89 122x122.
async fn assert_one_disc(c: &Cutout) {
    assert_eq!((c.width, c.height), (400, 300));
    assert_eq!(c.subjects.len(), 1, "{:?}", c.subjects);
    let s = c.subjects[0];
    assert!(near(s.x, 139, 6) && near(s.y, 89, 6) && near(s.w, 122, 10) && near(s.h, 122, 10), "{s:?}");
    assert_eq!(c.kept_subjects, vec![1]);
    assert_eq!(c.pieces.len(), 1);
    let p = &c.pieces[0];
    assert_eq!((p.subject, p.x, p.y, p.w, p.h), (0, 0, 0, 400, 300));
    assert!(p.png.starts_with(b"\x89PNG\r\n\x1a\n"));
    let (w, h, a) = alpha_at(&p.png, &[(5, 5), (200, 150), (395, 295)]).await;
    assert_eq!((w, h), (400, 300));
    assert_eq!(a, vec![0, 255, 0], "corner, centre, corner");
    let kept = c.kept(None);
    assert!(kept > 0.05 && kept < 0.2, "{kept}");
}

// ─────────────────────────────────── tests ───────────────────────────────────

#[tokio::test]
async fn a_disc_on_white_is_cut_out_inside_the_sandbox() {
    if !vision().await {
        return;
    }
    let run = runner();
    let c = cutout::cut(&run, &disc(), "disc.png", &CutOptions::default()).await.unwrap();
    assert_one_disc(&c).await;
    // Nothing is left in the scratch root.
    assert_eq!(std::fs::read_dir(&run.scratch).unwrap().count(), 0);

    // Cropped: the output is just the disc, placed where it was.
    let c = cutout::cut(&run, &disc(), "disc.png", &CutOptions { crop: true, ..Default::default() }).await.unwrap();
    let p = &c.pieces[0];
    assert!(near(p.x, 139, 8) && near(p.y, 89, 8) && p.w < 160 && p.h < 160 && p.w >= 120, "{p:?}");
    let (w, h, a) = alpha_at(&p.png, &[(p.w / 2, p.h / 2)]).await;
    assert_eq!((w, h, a), (p.w, p.h, vec![255]));

    // From a file too.
    let dir = tempfile::Builder::new().prefix("f").tempdir_in(home()).unwrap();
    let f = dir.path().join("disc.png");
    std::fs::write(&f, disc()).unwrap();
    assert_one_disc(&cutout::cut_file(&run, &f, &CutOptions::default()).await.unwrap()).await;
}

#[tokio::test]
async fn a_disc_on_noise_is_still_found() {
    if !vision().await {
        return;
    }
    let busy = png(400, 300, |x, y| if in_disc(x, y, 140, 90, 120) { YELLOW } else { noise(x, y) });
    match cutout::cut(&runner(), &busy, "busy.png", &CutOptions::default()).await {
        Ok(c) => {
            assert!(!c.subjects.is_empty());
            let (_, _, a) = alpha_at(&c.pieces[0].png, &[(200, 150)]).await;
            assert_eq!(a, vec![255], "the disc's centre is kept: {:?}", c.subjects);
        }
        // Vision may see only noise on another OS version; the answer is then plain.
        Err(e) => input_error(&e, "found no subject"),
    }
}

#[tokio::test]
async fn subjects_are_numbered_and_picked() {
    if !vision().await {
        return;
    }
    let run = runner();
    let c = cutout::cut(&run, &two(), "two.png", &CutOptions::default()).await.unwrap();
    assert_eq!(c.subjects.len(), 2, "{:?}", c.subjects);
    // One row: left to right.
    assert!(c.subjects[0].x < 200 && c.subjects[1].x > 350, "{:?}", c.subjects);
    let (_, _, a) = alpha_at(&c.pieces[0].png, &[(120, 150), (450, 150), (5, 5)]).await;
    assert_eq!(a, vec![255, 255, 0]);

    // The largest is the rectangle.
    let c = cutout::cut(&run, &two(), "two.png", &CutOptions { pick: SubjectPick::Largest, ..Default::default() }).await.unwrap();
    assert_eq!(c.kept_subjects, vec![2]);
    let (_, _, a) = alpha_at(&c.pieces[0].png, &[(120, 150), (450, 150)]).await;
    assert_eq!(a, vec![0, 255], "only the rectangle is kept");

    // Each: one cropped PNG per subject, with where it sits.
    let c = cutout::cut(&run, &two(), "two.png", &CutOptions { pick: SubjectPick::Each, ..Default::default() }).await.unwrap();
    assert_eq!(c.pieces.iter().map(|p| p.subject).collect::<Vec<_>>(), vec![1, 2]);
    let (d, r) = (&c.pieces[0], &c.pieces[1]);
    assert!(near(d.x, 60, 8) && near(d.y, 90, 8) && d.w < 160, "{d:?}");
    assert!(near(r.x, 380, 8) && near(r.y, 60, 8) && r.w < 180, "{r:?}");
    for p in &c.pieces {
        let (w, h, a) = alpha_at(&p.png, &[(p.w / 2, p.h / 2)]).await;
        assert_eq!((w, h, a), (p.w, p.h, vec![255]));
    }

    // Numbers: one that exists, and one that does not (the answer lists what there is).
    let c = cutout::cut(&run, &two(), "two.png", &CutOptions { pick: SubjectPick::Numbers(vec![1]), ..Default::default() }).await.unwrap();
    assert_eq!(c.kept_subjects, vec![1]);
    let e = cutout::cut(&run, &two(), "two.png", &CutOptions { pick: SubjectPick::Numbers(vec![3]), ..Default::default() }).await.unwrap_err();
    input_error(&e, "two.png has 2 subjects (1: ");
    input_error(&e, "Pick numbers from 1 to 2");
}

#[tokio::test]
async fn stacked_subjects_are_numbered_top_to_bottom() {
    if !vision().await {
        return;
    }
    // A disc top right, a rectangle bottom left: reading order puts the disc first although it is further right.
    let img = png(300, 600, |x, y| {
        if in_disc(x, y, 160, 40, 120) {
            RED
        } else if in_rect(x, y, 20, 330, 140, 200) {
            BLUE
        } else {
            WHITE
        }
    });
    let c = cutout::cut(&runner(), &img, "stack.png", &CutOptions::default()).await.unwrap();
    if c.subjects.len() != 2 {
        eprintln!("Vision found {} subjects here; ordering not checked", c.subjects.len());
        return;
    }
    assert!(c.subjects[0].y < 200 && c.subjects[1].y > 300, "{:?}", c.subjects);
}

#[tokio::test]
async fn blank_images_have_no_subject_and_make_no_file() {
    if !vision().await {
        return;
    }
    let run = runner();
    let white = png(300, 200, |_, _| WHITE);
    input_error(&cutout::cut(&run, &white, "white.png", &CutOptions::default()).await.unwrap_err(), "Vision found no subject in white.png");
    let grad = png(300, 200, |x, y| [(x % 256) as u8, (y % 256) as u8, 128]);
    match cutout::cut(&run, &grad, "gradient.png", &CutOptions::default()).await {
        Err(e) => input_error(&e, "found no subject"),
        Ok(c) => eprintln!("Vision found something in a gradient: {:?}", c.subjects),
    }
    assert_eq!(std::fs::read_dir(&run.scratch).unwrap().count(), 0);
}

#[tokio::test]
async fn what_is_not_an_image_is_refused_before_vision_runs() {
    home();
    let run = runner();
    // These are refused by content, so they pass on any Mac.
    input_error(&cutout::cut(&run, b"just some text", "notes.png", &CutOptions::default()).await.unwrap_err(), "notes.png is not an image");
    input_error(&cutout::cut(&run, b"%PDF-1.4\n%...", "doc.png", &CutOptions::default()).await.unwrap_err(), "doc.png is not an image");
    input_error(&cutout::cut(&run, b"", "empty.png", &CutOptions::default()).await.unwrap_err(), "empty.png is empty");
    let small = CutOptions { region: Some(Region { x: 0, y: 0, w: 8, h: 100 }), ..Default::default() };
    input_error(&cutout::cut(&run, &disc(), "disc.png", &small).await.unwrap_err(), "at least 16 x 16");
    let missing = home().join("nope.png");
    input_error(&cutout::cut_file(&run, &missing, &CutOptions::default()).await.unwrap_err(), "does not exist");
    if !vision().await {
        return;
    }
    // A PNG signature on a broken body: macOS cannot read it.
    let mut broken = disc();
    broken.truncate(40);
    let e = cutout::cut(&run, &broken, "broken.png", &CutOptions::default()).await.unwrap_err();
    assert!(matches!(&e, CutoutError::Input(m) | CutoutError::Failed(m) if m.contains("broken.png") || m.contains("Vision")), "{e:?}");
}

#[tokio::test]
async fn a_region_works_on_one_part_of_the_image() {
    if !vision().await {
        return;
    }
    let run = runner();
    let outside = CutOptions { region: Some(Region { x: 500, y: 0, w: 200, h: 100 }), ..Default::default() };
    let e = cutout::cut(&run, &two(), "two.png", &outside).await.unwrap_err();
    input_error(&e, "does not fit inside two.png, which is 600 x 300 pixels");

    // Around the disc only (a lone rectangle is not a subject to Vision): one subject, placed in the whole image,
    // the output the region's size.
    let r = Region { x: 40, y: 70, w: 200, h: 160 };
    let c = cutout::cut(&run, &two(), "two.png", &CutOptions { region: Some(r), ..Default::default() }).await.unwrap();
    assert_eq!((c.width, c.height), (600, 300), "the whole image's size");
    assert_eq!(c.subjects.len(), 1, "{:?}", c.subjects);
    assert!(near(c.subjects[0].x, 60, 8) && near(c.subjects[0].y, 90, 8), "{:?}", c.subjects);
    let p = &c.pieces[0];
    assert_eq!((p.x, p.y, p.w, p.h), (40, 70, 200, 160));
    let (w, h, a) = alpha_at(&p.png, &[(80, 80), (3, 3)]).await;
    assert_eq!((w, h, a), (200, 160, vec![255, 0]));
    let kept = c.kept(Some(r));
    assert!(kept > 0.02 && kept < 0.1, "{kept}");
}

#[tokio::test]
async fn images_over_the_pixel_cap_are_refused() {
    if !vision().await {
        return;
    }
    let opts = CutOptions { max_pixels: 100_000, ..Default::default() };
    let e = cutout::cut(&runner(), &disc(), "disc.png", &opts).await.unwrap_err();
    input_error(&e, "disc.png is 400 x 300 pixels");
    input_error(&e, "Make it smaller first");
}

#[tokio::test]
async fn it_also_runs_with_the_sandbox_off_and_is_reported() {
    if !vision().await {
        return;
    }
    let agent = mlc_protocol::AgentId::new();
    let mut run = runner().owner(ProcOwner::Agent(agent));
    run.sandboxed = false;
    let c = cutout::cut(&run, &disc(), "disc.png", &CutOptions::default()).await.unwrap();
    assert_one_disc(&c).await;
    let s = spawned().lock().unwrap().iter().find(|s| s.owner == ProcOwner::Agent(agent)).cloned().expect("the run was reported");
    assert!(s.deadline_ms.is_some() && s.pid > 0, "{s:?}");
}

#[tokio::test]
async fn a_cut_that_runs_too_long_says_how_to_make_it_smaller() {
    if !vision().await {
        return;
    }
    let mut run = runner();
    run.timeout = std::time::Duration::from_millis(30);
    let e = cutout::cut(&run, &disc(), "disc.png", &CutOptions::default()).await.unwrap_err();
    input_error(&e, "Background removal of disc.png took longer than 30 ms and was stopped.");
    input_error(&e, "Give a region");
    assert!(cutout::CUTOUT_TIMEOUT.as_secs() >= 120 && cutout::MAX_PNG_BYTES >= 200 * 1024 * 1024);
}

#[tokio::test]
async fn cuts_run_one_at_a_time_and_all_finish() {
    if !vision().await {
        return;
    }
    let (run, img, opts) = (runner(), disc(), CutOptions::default());
    let (a, b, c) = tokio::join!(cutout::cut(&run, &img, "a.png", &opts), cutout::cut(&run, &img, "b.png", &opts), cutout::cut(&run, &img, "c.png", &opts));
    for r in [a, b, c] {
        assert_eq!(r.unwrap().subjects.len(), 1);
    }
}

// ──────────────────────────── the tool, through the daemon ───────────────────

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_protocol::*;
use serde_json::json;

/// `custom:painter` lists `pic-image`, a model that makes images: every answer is a line of text and [`disc`] (opaque).
struct Painter;

#[async_trait::async_trait]
impl mlc_llm::ChatBackend for Painter {
    fn provider(&self) -> ProviderId { ProviderId::Custom("painter".into()) }
    async fn models(&self) -> mlc_llm::LlmResult<Vec<ModelInfo>> {
        let mut pic = ModelInfo { provider: self.provider(), id: "pic-image".into(), display_name: "Pic".into(), context_window: 32_000, supports_reasoning: false, caps: Default::default() };
        pic.caps.tools = Some(false);
        pic.caps.input_modalities = vec!["text".into()];
        pic.caps.output_modalities = vec!["image".into(), "text".into()];
        Ok(vec![pic])
    }
    async fn stream(&self, _r: mlc_llm::ChatRequest) -> mlc_llm::LlmResult<futures::stream::BoxStream<'static, mlc_llm::LlmResult<mlc_llm::ChatEvent>>> {
        use mlc_llm::ChatEvent as E;
        let events = vec![
            Ok(E::TextDelta { text: "A red disc on white.".into() }),
            Ok(E::Media { mime: "image/png".into(), name: None, data: disc() }),
            Ok(E::Done { stop: mlc_llm::StopReason::EndTurn }),
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

struct Env {
    _dir: tempfile::TempDir,
    daemon: DaemonHandle,
    c: Client,
    category: CategoryId,
}

async fn daemon() -> Env {
    let dir = tempfile::Builder::new().prefix("d").tempdir_in(home()).unwrap();
    let project = dir.path().join("proj");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("notes.txt"), "base\n").unwrap();
    let mut cfg = DaemonConfig::with_data_dir(dir.path().join("h"));
    cfg.extra_backends = vec![mlc_llm::Backend::Chat(Arc::new(Painter))];
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.allow_network = false;
    // No link to sub-zero: its spawn reporter would replace this binary's (it_also_runs_with_the_sandbox_off...).
    cfg.subzero = false;
    cfg.sandbox = Path::new("/usr/bin/sandbox-exec").exists();
    cfg.claude_binary = Some(dir.path().join("no-claude-here"));
    let daemon = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(daemon.socket_path(), "cutout").await.unwrap();
    let Response::Category(cat) = c.call(Request::CreateCategory { name: "cut".into(), root: project }).await.unwrap() else { panic!() };
    Env { _dir: dir, daemon, c, category: cat.id }
}

impl Env {
    async fn agent(&self, name: &str, mode: PermissionMode) -> AgentInfo {
        let spec = AgentSpec { name: name.into(), provider: ProviderId::Custom("mock".into()), model: String::new(), system_prompt: None, permission_mode: mode, reasoning_effort: None, tuning: Default::default() };
        let r = self.c.call(Request::SpawnAgent { category: self.category, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap();
        let Response::Agent(a) = r else { panic!("{r:?}") };
        a
    }

    /// The tool's answer; a refusal before the tool runs is an `Err`.
    async fn tool(&self, agent: AgentId, name: &str, input: serde_json::Value) -> Result<ToolOutput, String> {
        match self.c.call(Request::InvokeTool { agent, name: name.into(), input }).await {
            Ok(Response::ToolOutput(o)) => Ok(o),
            Ok(other) => panic!("{other:?}"),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// Refused one way or another, with `has` in the words.
fn refused(r: &Result<ToolOutput, String>, has: &str) {
    match r {
        Ok(o) => assert!(o.is_error && o.output.contains(has), "{has:?}: {o:?}"),
        Err(e) => assert!(e.contains(has), "{has:?}: {e}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unsafe_inputs_and_outputs_are_refused_before_vision_runs() {
    home();
    let env = daemon().await;
    let ann = env.agent("Ann", PermissionMode::WorkspaceWrite).await;
    let work = env.daemon.workdir(env.category, ann.id);
    std::fs::write(work.join("disc.png"), disc()).unwrap();
    let outside = tempfile::Builder::new().prefix("out").tempdir_in(home()).unwrap();
    std::fs::write(outside.path().join("o.png"), disc()).unwrap();
    std::os::unix::fs::symlink(outside.path().join("o.png"), work.join("link.png")).unwrap();
    std::os::unix::fs::symlink(outside.path().join("target.png"), work.join("out-link.png")).unwrap();
    std::os::unix::fs::symlink(outside.path(), work.join("away")).unwrap();
    // A link to the daemon's credential folder.
    let auth = env._dir.path().join("h/auth");
    std::fs::create_dir_all(&auth).unwrap();
    std::fs::write(auth.join("k.png"), disc()).unwrap();
    std::os::unix::fs::symlink(auth.join("k.png"), work.join("key.png")).unwrap();

    let cut = |input: &str, output: &str| json!({"input": input, "output": output});
    for (args, has) in [
        (cut("link.png", "a.png"), "outside your working copy"),
        (cut("../x.png", "a.png"), "outside your workspace"),
        (cut(outside.path().join("o.png").to_str().unwrap(), "a.png"), "outside your workspace"),
        (cut("key.png", "a.png"), "key.png is"),
        (cut("disc.png", "out-link.png"), "symbolic link"),
        (cut("disc.png", "away/a.png"), "outside your working copy"),
        (cut("missing.png", "a.png"), "does not exist"),
        (cut("notes.txt", "a.png"), "notes.txt"),
    ] {
        let r = env.tool(ann.id, "remove_background", args.clone()).await;
        refused(&r, has);
    }
    assert!(!outside.path().join("target.png").exists() && !outside.path().join("a.png").exists());
    assert!(!work.join("a.png").exists());

    // Read-only agents write nothing.
    let ro = env.agent("Reader", PermissionMode::ReadOnly).await;
    let rwork = env.daemon.workdir(env.category, ro.id);
    std::fs::write(rwork.join("disc.png"), disc()).unwrap();
    let r = env.tool(ro.id, "remove_background", cut("disc.png", "cut.png")).await;
    match &r {
        Ok(o) => assert!(o.is_error && o.output.contains("read-only"), "{o:?}"),
        Err(e) => assert!(e.contains("not available"), "{e}"),
    }
    assert!(!rwork.join("cut.png").exists());
    env.daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_cut_lands_in_the_working_copy_and_in_the_chat() {
    if !vision().await {
        return;
    }
    let env = daemon().await;
    let ann = env.agent("Ann", PermissionMode::WorkspaceWrite).await;
    let work = env.daemon.workdir(env.category, ann.id);
    std::fs::create_dir_all(work.join("art")).unwrap();
    std::fs::write(work.join("art/sheet.png"), two()).unwrap();
    let mut events = env.daemon.subscribe();

    let o = env.tool(ann.id, "remove_background", json!({"input": "art/sheet.png", "output": "cut/disc.png", "subjects": "1", "crop": true})).await.unwrap();
    assert!(!o.is_error, "{o:?}");
    assert!(o.output.contains("Cut out of art/sheet.png (transparent PNG):\n- cut/disc.png (kept subjects, "), "{}", o.output);
    assert!(o.output.contains("place its top-left at") && o.output.contains("Subjects found, in reading order: 1: "), "{}", o.output);
    let png = std::fs::read(work.join("cut/disc.png")).unwrap();
    let (w, h, a) = alpha_at(&png, &[(0, 0), (60, 60)]).await;
    assert!(near(w, 122, 20) && near(h, 122, 20), "cropped to the disc: {w}x{h}");
    assert_eq!(a, vec![0, 255], "corner, centre");
    let msg = loop {
        match tokio::time::timeout(std::time::Duration::from_secs(10), events.recv()).await.expect("the cut is posted").unwrap() {
            Event::MessageCreated(m) if m.author == Author::Agent(ann.id) && m.parts.iter().any(|p| matches!(p, Part::Attachment { .. })) => break m,
            _ => {}
        }
    };
    assert!(msg.parts.iter().any(|p| matches!(p, Part::Attachment { attachment } if attachment.mime == "image/png" && attachment.name == "disc.png")), "{:?}", msg.parts);

    // `each`: one file per subject, named after it; the input PNG may be replaced by its own cut.
    let o = env.tool(ann.id, "remove_background", json!({"input": "art/sheet.png", "output": "art/sheet.png", "subjects": "each"})).await.unwrap();
    assert!(!o.is_error, "{o:?}");
    for n in [1, 2] {
        assert!(std::fs::read(work.join(format!("art/sheet-{n}.png"))).unwrap().starts_with(b"\x89PNG"), "{n}");
    }
    assert_eq!(std::fs::read(work.join("art/sheet.png")).unwrap(), two(), "each leaves the input as it was");
    let o = env.tool(ann.id, "remove_background", json!({"input": "art/sheet.png", "output": "art/sheet.png", "subjects": "largest"})).await.unwrap();
    assert!(!o.is_error, "{o:?}");
    assert_ne!(std::fs::read(work.join("art/sheet.png")).unwrap(), two(), "replaced by its cut");
    env.daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_image_childs_answer_is_cut_and_the_original_kept() {
    if !vision().await {
        return;
    }
    let env = daemon().await;
    let ann = env.agent("Ann", PermissionMode::WorkspaceWrite).await;
    let work = env.daemon.workdir(env.category, ann.id);
    let args = json!({"task": "A red disc.", "name": "pix", "model": "custom:painter:pic-image", "save_as": "art/disc.png", "remove_background": true, "wait": true});
    let o = env.tool(ann.id, "spawn_agent", args).await.unwrap();
    assert!(!o.is_error, "{o:?}");
    assert!(o.output.contains("art/disc.png") && o.output.contains("has transparency") && o.output.contains("the uncut original is art/disc-raw.png"), "{}", o.output);
    assert_eq!(std::fs::read(work.join("art/disc-raw.png")).unwrap(), disc(), "the model's bytes, kept");
    let (w, h, a) = alpha_at(&std::fs::read(work.join("art/disc.png")).unwrap(), &[(5, 5), (200, 150)]).await;
    assert_eq!((w, h, a), (400, 300, vec![0, 255]));

    // The next request to the same child is cut too, under its own names.
    let o = env.tool(ann.id, "ask_child", json!({"agent": "@pix", "text": "Again.", "save_as": "art/disc.png", "remove_background": true})).await.unwrap();
    assert!(!o.is_error, "{o:?}");
    assert!(o.output.contains("- art/disc-2.png (PNG 400x300, transparent, ") && o.output.contains("uncut: art/disc-2-raw.png"), "{}", o.output);
    assert!(work.join("art/disc-2.png").exists());
    // The report shows the cut, not the opaque original: its attachment is the transparent PNG on disk.
    let Response::Messages(msgs) = env.c.call(Request::History { room: ann.room, before: None, limit: 50 }).await.unwrap() else { panic!() };
    let report = msgs.iter().rev().find(|m| m.text().contains("Prompt: Again.")).expect("the report in Ann's room");
    let shown: Vec<&Attachment> = report.parts.iter().filter_map(|p| if let Part::Attachment { attachment } = p { Some(attachment) } else { None }).collect();
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert_eq!((shown[0].name.as_str(), shown[0].mime.as_str()), ("disc-2.png", "image/png"));
    assert_eq!(shown[0].size, std::fs::metadata(work.join("art/disc-2.png")).unwrap().len(), "the cut's bytes");
    env.daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_checks_every_file_first_and_names_what_it_replaced_or_left() {
    if !vision().await {
        return;
    }
    let env = daemon().await;
    let ann = env.agent("Ann", PermissionMode::WorkspaceWrite).await;
    let work = env.daemon.workdir(env.category, ann.id);
    std::fs::create_dir_all(work.join("art/out-2.png")).unwrap();
    std::fs::write(work.join("art/sheet.png"), two()).unwrap();
    let each = json!({"input": "art/sheet.png", "output": "art/out.png", "subjects": "each"});

    // The second subject's place is a folder: nothing at all is written.
    let r = env.tool(ann.id, "remove_background", each.clone()).await;
    refused(&r, "art/out-2.png exists and is not a file");
    assert!(!work.join("art/out-1.png").exists(), "the first piece was not written either");

    // An old piece is replaced and said so; a piece of an earlier cut this one did not make is named.
    std::fs::remove_dir(work.join("art/out-2.png")).unwrap();
    std::fs::write(work.join("art/out-1.png"), b"old").unwrap();
    std::fs::write(work.join("art/out-7.png"), b"old").unwrap();
    let o = env.tool(ann.id, "remove_background", each).await.unwrap();
    assert!(!o.is_error, "{o:?}");
    assert!(o.output.contains("art/out-1.png replaced an existing file"), "{}", o.output);
    assert!(!o.output.contains("art/out-2.png replaced"), "{}", o.output);
    assert!(o.output.contains("left from an earlier cut, not written now: art/out-7.png."), "{}", o.output);
    assert!(std::fs::read(work.join("art/out-1.png")).unwrap().starts_with(b"\x89PNG"));

    // A single output over another file says so too.
    let o = env.tool(ann.id, "remove_background", json!({"input": "art/sheet.png", "output": "art/out-7.png", "subjects": "1"})).await.unwrap();
    assert!(!o.is_error && o.output.contains("art/out-7.png replaced an existing file"), "{}", o.output);
    let o = env.tool(ann.id, "remove_background", json!({"input": "art/sheet.png", "output": "art/new.png", "subjects": "1"})).await.unwrap();
    assert!(!o.is_error && !o.output.contains("replaced"), "{}", o.output);
    env.daemon.shutdown().await;
}
