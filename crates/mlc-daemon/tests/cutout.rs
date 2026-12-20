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
