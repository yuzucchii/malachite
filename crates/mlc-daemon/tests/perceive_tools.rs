//! The perception primitives (docs/specs/capabilities.md §5) against the real macOS tools: PDFKit through
//! `osascript`, `sips`, `afconvert`/`afinfo`, `textutil` and (when installed) `ffmpeg`. Fixtures are made at run time
//! (PDF, PNG and WAV from bytes; HEIC, M4A, DOCX by the tools themselves). A test whose tool is missing says so and
//! passes. Tools run sandboxed, as in the daemon, unless a test says otherwise. No network.

use mlc_daemon::perceive::{audio, image, office, pdf, Ffmpeg, PerceiveError, Runner, MAX_INPUT_IMAGE_BYTES, MAX_INPUT_IMAGE_EDGE, MAX_INPUT_IMAGE_PIXELS};
use mlc_protocol::subzero::{ProcOwner, Spawned};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// One MLC_HOME per test binary (sub-zero in-process mode); every spawn reported is recorded.
fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcperceive").tempdir().unwrap().keep();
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

/// A folder for fixtures.
fn fixtures() -> PathBuf { tempfile::Builder::new().prefix("f").tempdir_in(home()).unwrap().keep() }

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
const AFCONVERT: &str = "/usr/bin/afconvert";
const TEXTUTIL: &str = "/usr/bin/textutil";

/// Make a fixture with a tool: tagged, own process group and reported, like every spawn (`mlc_policy::exec`).
async fn tool(words: &[&str], dir: &Path) {
    let mut req = mlc_policy::ExecRequest::new(mlc_policy::sh_join(words), dir).timeout(std::time::Duration::from_secs(60));
    req.sandboxed = false;
    req.env.push(("PATH".into(), "/usr/bin:/bin".into()));
    let out = mlc_policy::exec(req).await.unwrap();
    assert_eq!(out.exit_code, 0, "{words:?}: {}", out.stderr);
}

fn ffmpeg() -> Option<&'static str> { ["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg"].into_iter().find(|p| Path::new(p).exists()) }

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

/// A PNG (8-bit RGB, or RGBA with `alpha`) with stored (uncompressed) deflate blocks: its size is predictable.
fn png(w: u32, h: u32, alpha: bool, px: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
    let mut raw = Vec::with_capacity((h * (1 + w * 4)) as usize);
    for y in 0..h {
        raw.push(0);
        for x in 0..w {
            let p = px(x, y);
            raw.extend(if alpha { &p[..] } else { &p[..3] });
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
    ihdr.extend([8, if alpha { 6 } else { 2 }, 0, 0, 0]);
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    out.extend(chunk(b"IHDR", &ihdr));
    out.extend(chunk(b"IDAT", &z));
    out.extend(chunk(b"IEND", b""));
    out
}

fn gradient(x: u32, y: u32) -> [u8; 4] { [(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8, 255] }

/// Pseudo-random pixels (compress badly, like a photo's noise).
fn noise(x: u32, y: u32) -> [u8; 4] {
    let mut v = (x as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (y as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    v ^= v >> 29;
    v = v.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    v ^= v >> 32;
    let b = v.to_le_bytes();
    [b[0], b[1], b[2], 255]
}

/// A 1×1 GIF, and the same with a second frame (an animation).
fn gif(frames: usize) -> Vec<u8> {
    let mut g = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\xff\xff\xff\x00\x00\x00".to_vec();
    for _ in 0..frames {
        g.extend([0x21, 0xF9, 0x04, 0x00, 0x0A, 0x00, 0x00, 0x00]);
        g.extend([0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0x00, 0x02, 0x02, 0x44, 0x01, 0x00]);
    }
    g.push(0x3B);
    g
}

fn tone(seconds: f64, rate: u32) -> Vec<u8> {
    let n = (seconds * rate as f64) as usize;
    let mut pcm = Vec::with_capacity(n * 2);
    for i in 0..n {
        let v = ((i as f64 * 440.0 * std::f64::consts::TAU / rate as f64).sin() * 8000.0) as i16;
        pcm.extend(v.to_le_bytes());
    }
    mlc_protocol::media::pcm16_to_wav(&pcm, rate, 1)
}

fn input_error(e: &PerceiveError, has: &str) {
    match e {
        PerceiveError::Input(m) => assert!(m.contains(has), "{m:?} lacks {has:?}"),
        other => panic!("expected an input error with {has:?}, got {other:?}"),
    }
}

// ───────────────────────────────────── PDF ───────────────────────────────────

#[tokio::test]
async fn pdf_text_comes_page_by_page_inside_the_sandbox() {
    home();
    if missing(&[OSA]) {
        return;
    }
    let f = fixtures();
    let p = f.join("two pages.pdf");
    std::fs::write(&p, pdf_bytes(&["Hello page one from Malachite", "Second page (with caf\\351)"])).unwrap();
    let run = runner();
    assert_eq!(pdf::page_count(&run, &p).await.unwrap(), 2);

    let t = pdf::pdf_text(&run, &p, None, 30_000).await.unwrap();
    assert_eq!(t.page_count, 2);
    assert_eq!(t.pages.len(), 2);
    assert_eq!(t.pages[0], (1, "Hello page one from Malachite".to_string()));
    assert_eq!(t.pages[1].0, 2);
    assert!(t.pages[1].1.starts_with("Second page (with caf"), "{:?}", t.pages[1]);
    assert!(!t.truncated && !t.is_scanned());
    let joined = t.joined();
    assert!(joined.starts_with("--- page 1 ---\nHello page one") && joined.contains("\n--- page 2 ---\nSecond page"), "{joined}");

    // A range: the end is clamped to the document; a start past it is refused with the page count.
    let t = pdf::pdf_text(&run, &p, Some((2, 9)), 30_000).await.unwrap();
    assert_eq!(t.pages.iter().map(|(n, _)| *n).collect::<Vec<_>>(), vec![2]);
    input_error(&pdf::pdf_text(&run, &p, Some((3, 4)), 30_000).await.unwrap_err(), "has 2 pages; page 3 does not exist");
    input_error(&pdf::pdf_text(&run, &p, Some((0, 1)), 30_000).await.unwrap_err(), "counting from 1");
    input_error(&pdf::pdf_text(&run, &p, Some((2, 1)), 30_000).await.unwrap_err(), "not a page range");

    // The character cap stops reading and says so.
    let t = pdf::pdf_text(&run, &p, None, 10).await.unwrap();
    assert!(t.truncated);
    assert_eq!(t.pages, vec![(1, "Hello page".to_string())]);

    // Nothing is left in the scratch root.
    assert_eq!(std::fs::read_dir(&run.scratch).unwrap().count(), 0);
}

#[tokio::test]
async fn scanned_pages_are_drawn_inside_the_image_limits() {
    home();
    if missing(&[OSA]) {
        return;
    }
    let f = fixtures();
    let p = f.join("scan.pdf");
    std::fs::write(&p, pdf_bytes(&["", "", "x"])).unwrap();
    let run = runner();
    let t = pdf::pdf_text(&run, &p, None, 30_000).await.unwrap();
    assert!(t.is_scanned(), "{t:?}");
    assert!(!pdf::is_scanned(&[]));

    let pages = pdf::render_pages(&run, &p, (1, 2), 1568).await.unwrap();
    assert_eq!(pages.iter().map(|(n, _)| *n).collect::<Vec<_>>(), vec![1, 2]);
    for (_, img) in &pages {
        assert_eq!(img.mime, "image/png");
        assert!(img.width <= MAX_INPUT_IMAGE_EDGE && img.height <= MAX_INPUT_IMAGE_EDGE);
        assert!(img.width as u64 * img.height as u64 <= MAX_INPUT_IMAGE_PIXELS);
        assert!(img.data.len() <= MAX_INPUT_IMAGE_BYTES);
        // A letter page keeps its shape and uses most of the pixel budget.
        assert!(img.height > img.width && img.width as u64 * img.height as u64 > 1_000_000, "{img:?}");
        assert_eq!(image::dims(&img.data), Some((img.width, img.height)));
    }
    // A small edge, a range past the end (clamped) and the per-call page cap.
    let small = pdf::render_pages(&run, &p, (3, 50), 300).await.unwrap();
    assert_eq!(small.len(), 1);
    assert!(small[0].1.width.max(small[0].1.height) <= 300, "{:?}", small[0].1);
    input_error(&pdf::render_pages(&run, &p, (4, 5), 800).await.unwrap_err(), "has 3 pages");
    let many = f.join("many.pdf");
    std::fs::write(&many, pdf_bytes(&[""; 12])).unwrap();
    assert_eq!(pdf::render_pages(&run, &many, (1, 12), 256).await.unwrap().len(), pdf::MAX_RENDER_PAGES as usize);
}

#[tokio::test]
async fn bad_pdfs_get_plain_answers() {
    home();
    if missing(&[OSA]) {
        return;
    }
    let f = fixtures();
    let run = runner();
    let text = f.join("notes.pdf");
    std::fs::write(&text, "just some text, not a PDF").unwrap();
    input_error(&pdf::page_count(&run, &text).await.unwrap_err(), "notes.pdf is not a PDF");
    let broken = f.join("broken.pdf");
    std::fs::write(&broken, "%PDF-1.4\nthis is not really a pdf\n").unwrap();
    input_error(&pdf::pdf_text(&run, &broken, None, 100).await.unwrap_err(), "broken.pdf could not be opened as a PDF");
    input_error(&pdf::page_count(&run, &f.join("gone.pdf")).await.unwrap_err(), "gone.pdf does not exist");
    input_error(&pdf::page_count(&run, &f).await.unwrap_err(), "is not a regular file");
    let empty = f.join("empty.pdf");
    std::fs::write(&empty, "").unwrap();
    input_error(&pdf::page_count(&run, &empty).await.unwrap_err(), "empty.pdf is empty");

    // A password-protected copy, made by PDFKit itself.
    let plain = f.join("plain.pdf");
    std::fs::write(&plain, pdf_bytes(&["secret text"])).unwrap();
    let locked = f.join("locked.pdf");
    let script = "ObjC.import('PDFKit'); function run(a) { var d = $.PDFDocument.alloc.initWithURL($.NSURL.fileURLWithPath(a[0])); \
        var o = $.NSMutableDictionary.alloc.init; o.setObjectForKey($('pw'), $.PDFDocumentUserPasswordOption); \
        o.setObjectForKey($('owner'), $.PDFDocumentOwnerPasswordOption); return d.writeToFileWithOptions(a[1], o); }";
    tool(&[OSA, "-l", "JavaScript", "-e", script, plain.to_str().unwrap(), locked.to_str().unwrap()], &f).await;
    input_error(&pdf::pdf_text(&run, &locked, None, 100).await.unwrap_err(), "locked.pdf is password-protected");
}

#[tokio::test]
async fn pdfkit_also_runs_with_the_sandbox_off_and_is_reported() {
    home();
    if missing(&[OSA]) {
        return;
    }
    let f = fixtures();
    let p = f.join("one.pdf");
    std::fs::write(&p, pdf_bytes(&["Unsandboxed"])).unwrap();
    let agent = mlc_protocol::AgentId::new();
    let mut run = runner().owner(ProcOwner::Agent(agent));
    run.sandboxed = false;
    let t = pdf::pdf_text(&run, &p, None, 1000).await.unwrap();
    assert_eq!(t.pages, vec![(1, "Unsandboxed".to_string())]);
    // The run was reported to sub-zero for the agent, bounded by its deadline.
    let s = spawned().lock().unwrap().iter().find(|s| s.owner == ProcOwner::Agent(agent)).cloned().expect("the run was reported");
    assert!(s.deadline_ms.is_some() && s.pid > 0, "{s:?}");

    // Out of time: the tool is named.
    run.timeout = std::time::Duration::from_millis(1);
    match pdf::page_count(&run, &p).await.unwrap_err() {
        PerceiveError::Failed { tool, message } => assert!(tool == "osascript" && message.contains("did not finish"), "{message}"),
        other => panic!("{other:?}"),
    }
}

// ──────────────────────────────────── images ─────────────────────────────────

#[tokio::test]
async fn png_and_jpeg_inside_the_limits_go_as_they_are() {
    home();
    let run = runner();
    let small = png(64, 48, false, gradient);
    let img = image::prepare_image(&run, small.clone(), "shot.png").await.unwrap();
    assert_eq!((img.mime.as_str(), img.width, img.height, img.note.as_deref()), ("image/png", 64, 48, None));
    assert_eq!(img.data, small, "byte for byte");
    // No tool ran: no scratch folder was even made.
    assert!(!run.scratch.exists());

    if missing(&[SIPS]) {
        return;
    }
    let f = fixtures();
    std::fs::write(f.join("in.png"), &small).unwrap();
    tool(&[SIPS, "-s", "format", "jpeg", "in.png", "--out", "photo.jpg"], &f).await;
    let jpg = std::fs::read(f.join("photo.jpg")).unwrap();
    let img = image::prepare_image(&run, jpg.clone(), "photo.jpg").await.unwrap();
    assert_eq!((img.mime.as_str(), img.width, img.height), ("image/jpeg", 64, 48));
    assert_eq!(img.data, jpg);
}

#[tokio::test]
async fn large_images_shrink_to_fit_and_keep_their_shape() {
    home();
    if missing(&[SIPS]) {
        return;
    }
    let run = runner();
    let big = png(2000, 1500, false, gradient);
    let img = image::prepare_image(&run, big, "screen.png").await.unwrap();
    assert_eq!(img.mime, "image/png", "a screenshot stays lossless");
    assert_eq!((img.width, img.height), image::fit(2000, 1500));
    assert!(img.width as u64 * img.height as u64 <= MAX_INPUT_IMAGE_PIXELS && img.data.len() <= MAX_INPUT_IMAGE_BYTES);
    assert_eq!(img.note.as_deref(), Some(format!("resized from 2000×1500 to {}×{}", img.width, img.height).as_str()));
    // A wide strip is held by the edge limit.
    let strip = image::prepare_image(&run, png(3000, 40, false, gradient), "strip.png").await.unwrap();
    assert_eq!((strip.width, strip.height), (1568, 20));

    // Inside the size limits but too heavy as stored: a fresh PNG fits when it can (opaque noise drops its alpha)…
    let heavy = png(1500, 700, true, noise);
    assert!(heavy.len() > MAX_INPUT_IMAGE_BYTES);
    let img = image::prepare_image(&run, heavy, "opaque.png").await.unwrap();
    assert_eq!((img.mime.as_str(), img.width, img.height), ("image/png", 1500, 700));
    assert!(img.data.len() <= MAX_INPUT_IMAGE_BYTES);
    assert_eq!(img.note.as_deref(), Some("re-encoded as PNG to fit 3.75 MB"));
    // …and JPEG when even that is too heavy (noise in every channel), same size.
    let heavier = png(1500, 700, true, |x, y| {
        let mut p = noise(x, y);
        p[3] = noise(y, x)[0];
        p
    });
    let img = image::prepare_image(&run, heavier, "noise.png").await.unwrap();
    assert_eq!((img.mime.as_str(), img.width, img.height), ("image/jpeg", 1500, 700));
    assert!(img.data.len() <= MAX_INPUT_IMAGE_BYTES);
    assert_eq!(img.note.as_deref(), Some("converted from PNG to JPEG"));
    assert_eq!(std::fs::read_dir(&run.scratch).unwrap().count(), 0, "scratch folders are removed");
}

#[tokio::test]
async fn other_formats_become_png_or_jpeg() {
    home();
    if missing(&[SIPS]) {
        return;
    }
    let run = runner();
    let img = image::prepare_image(&run, gif(1), "dot.gif").await.unwrap();
    assert_eq!((img.mime.as_str(), img.width, img.height, img.note.as_deref()), ("image/png", 1, 1, Some("converted from GIF")));
    let img = image::prepare_image(&run, gif(2), "anim.gif").await.unwrap();
    assert_eq!(img.note.as_deref(), Some("converted from GIF (first frame of an animation)"));

    // HEIC (a photo) becomes JPEG; TIFF and BMP (no shape known in advance for TIFF) become PNG.
    let f = fixtures();
    std::fs::write(f.join("in.png"), png(320, 200, false, gradient)).unwrap();
    for (fmt, out) in [("heic", "p.heic"), ("tiff", "p.tiff"), ("bmp", "p.bmp")] {
        tool(&[SIPS, "-s", "format", fmt, "in.png", "--out", out], &f).await;
    }
    let heic = image::prepare_image(&run, std::fs::read(f.join("p.heic")).unwrap(), "IMG_0001.HEIC").await.unwrap();
    assert_eq!((heic.mime.as_str(), heic.width, heic.height, heic.note.as_deref()), ("image/jpeg", 320, 200, Some("converted from HEIC")));
    let tiff = image::prepare_image(&run, std::fs::read(f.join("p.tiff")).unwrap(), "scan.tiff").await.unwrap();
    assert_eq!((tiff.mime.as_str(), tiff.width, tiff.height), ("image/png", 320, 200));
    let bmp = image::prepare_image(&run, std::fs::read(f.join("p.bmp")).unwrap(), "p.bmp").await.unwrap();
    assert_eq!((bmp.mime.as_str(), bmp.width, bmp.height, bmp.note.as_deref()), ("image/png", 320, 200, Some("converted from BMP")));
}

#[tokio::test]
async fn what_is_not_an_image_is_refused_by_its_content() {
    home();
    let run = runner();
    input_error(&image::prepare_image(&run, Vec::new(), "x.png").await.unwrap_err(), "x.png is empty");
    input_error(&image::prepare_image(&run, b"hello there".to_vec(), "fake.png").await.unwrap_err(), "fake.png is not an image Malachite can read");
    input_error(&image::prepare_image(&run, b"<svg xmlns='http://www.w3.org/2000/svg'/>".to_vec(), "logo.svg").await.unwrap_err(), "SVG drawing");
    input_error(&image::prepare_image(&run, pdf_bytes(&["x"]), "doc.png").await.unwrap_err(), "not an image");
    input_error(&image::prepare_image(&run, tone(0.1, 8000), "a.png").await.unwrap_err(), "is audio/wav, not an image");
    input_error(&image::prepare_image(&run, vec![0u8; image::MAX_IMAGE_INPUT_BYTES + 1], "huge.png").await.unwrap_err(), "Malachite prepares images up to 64 MB");
}

// ──────────────────────────────────── audio ──────────────────────────────────

#[tokio::test]
async fn short_wav_goes_as_it_is_and_long_audio_is_refused() {
    home();
    let run = runner();
    let wav = tone(1.5, 16000);
    let a = audio::prepare_audio(&run, wav.clone(), "voice.wav").await.unwrap();
    assert_eq!((a.mime.as_str(), a.note.as_deref()), ("audio/wav", None));
    assert!((a.seconds - 1.5).abs() < 0.01, "{a:?}");
    assert_eq!(a.data, wav);
    assert!(!run.scratch.exists(), "no tool ran");

    // 421 seconds of a 1 kHz recording: refused from the header, before any tool.
    let long = mlc_protocol::media::pcm16_to_wav(&vec![0u8; 2 * 1000 * 421], 1000, 1);
    let e = audio::prepare_audio(&run, long, "meeting.wav").await.unwrap_err();
    input_error(&e, "meeting.wav is 7:01 long; audio up to 7:00 (420 s) can be heard");
    input_error(&e, "convert_media with max_seconds 420");

    input_error(&audio::prepare_audio(&run, Vec::new(), "a.wav").await.unwrap_err(), "a.wav is empty");
    input_error(&audio::prepare_audio(&run, b"just text".to_vec(), "song.mp3").await.unwrap_err(), "song.mp3 is not audio");
    input_error(&audio::prepare_audio(&run, png(4, 4, false, gradient), "song.mp3").await.unwrap_err(), "is not audio");
}

#[tokio::test]
async fn other_audio_becomes_16_khz_mono_wav() {
    home();
    if missing(&[AFCONVERT, "/usr/bin/afinfo"]) {
        return;
    }
    let run = runner();
    // Float samples at 44.1 kHz stereo: converted.
    let f = fixtures();
    std::fs::write(f.join("tone.wav"), tone(2.0, 22050)).unwrap();
    tool(&[AFCONVERT, "-f", "WAVE", "-d", "LEF32@44100", "-c", "2", "tone.wav", "float.wav"], &f).await;
    let a = audio::prepare_audio(&run, std::fs::read(f.join("float.wav")).unwrap(), "float.wav").await.unwrap();
    assert_eq!(a.mime, "audio/wav");
    assert_eq!(a.note.as_deref(), Some("converted from WAV to 16 kHz mono WAV with afconvert"));
    assert!((a.seconds - 2.0).abs() < 0.05, "{a:?}");
    let info = audio::wav_info(&a.data).unwrap();
    assert!(info.is_plain_pcm16() && info.channels == 1 && info.sample_rate == 16000, "{info:?}");

    // M4A (AAC), as a phone records it.
    tool(&[AFCONVERT, "-f", "m4af", "-d", "aac", "tone.wav", "memo.m4a"], &f).await;
    let a = audio::prepare_audio(&run, std::fs::read(f.join("memo.m4a")).unwrap(), "memo.m4a").await.unwrap();
    assert_eq!(a.note.as_deref(), Some("converted from M4A to 16 kHz mono WAV with afconvert"));
    assert!((a.seconds - 2.0).abs() < 0.1, "{a:?}");

    // A long M4A is refused by its length (afinfo) before it is converted.
    std::fs::write(f.join("long.wav"), mlc_protocol::media::pcm16_to_wav(&vec![0u8; 2 * 8000 * 430], 8000, 1)).unwrap();
    tool(&[AFCONVERT, "-f", "m4af", "-d", "aac", "long.wav", "long.m4a"], &f).await;
    input_error(&audio::prepare_audio(&run, std::fs::read(f.join("long.m4a")).unwrap(), "long.m4a").await.unwrap_err(), "long.m4a is 7:10 long");
    assert_eq!(std::fs::read_dir(&run.scratch).unwrap().count(), 0);
}

#[tokio::test]
async fn ffmpeg_reads_what_afconvert_cannot() {
    home();
    let Some(ff) = ffmpeg() else {
        eprintln!("skipped: ffmpeg is not installed");
        return;
    };
    if missing(&[AFCONVERT, "/usr/bin/afinfo"]) {
        return;
    }
    let f = fixtures();
    std::fs::write(f.join("tone.wav"), tone(1.0, 16000)).unwrap();
    let common = ["-hide_banner", "-nostdin", "-loglevel", "error", "-i", "tone.wav"];
    let mut mp3 = vec![ff];
    mp3.extend(common);
    mp3.extend(["-c:a", "libmp3lame", "-b:a", "64k", "tone.mp3"]);
    tool(&mp3, &f).await;
    let mut webm = vec![ff];
    webm.extend(common);
    webm.extend(["-c:a", "libopus", "-f", "webm", "tone.webm"]);
    tool(&webm, &f).await;

    let mut run = runner();
    run.ffmpeg = Ffmpeg::At(PathBuf::from(ff));
    // MP3 goes as it is, its length from afinfo.
    let mp3 = std::fs::read(f.join("tone.mp3")).unwrap();
    let a = audio::prepare_audio(&run, mp3.clone(), "tone.mp3").await.unwrap();
    assert_eq!((a.mime.as_str(), a.note.as_deref()), ("audio/mpeg", None));
    assert!((a.seconds - 1.0).abs() < 0.2, "{a:?}");
    assert_eq!(a.data, mp3);
    // WebM: afconvert cannot read it, ffmpeg can.
    let webm = std::fs::read(f.join("tone.webm")).unwrap();
    let a = audio::prepare_audio(&run, webm.clone(), "tone.webm").await.unwrap();
    assert_eq!(a.note.as_deref(), Some("converted from WebM to 16 kHz mono WAV with ffmpeg"));
    assert!((a.seconds - 1.0).abs() < 0.1, "{a:?}");
    // Without ffmpeg the answer says how to get it.
    run.ffmpeg = Ffmpeg::Off;
    match audio::prepare_audio(&run, webm, "tone.webm").await.unwrap_err() {
        PerceiveError::Failed { tool, message } => {
            assert_eq!(tool, "afconvert");
            assert!(message.contains("cannot read tone.webm (WebM)") && message.contains("brew install ffmpeg"), "{message}");
        }
        other => panic!("{other:?}"),
    }
}

// ─────────────────────────────────── documents ───────────────────────────────

#[tokio::test]
async fn documents_become_text() {
    home();
    if missing(&[TEXTUTIL]) {
        return;
    }
    let run = runner();
    let f = fixtures();
    let rtf = f.join("letter.rtf");
    std::fs::write(&rtf, "{\\rtf1\\ansi{\\fonttbl\\f0 Helvetica;}\\f0 Dear owner,\\par {\\b the report} is ready.\\par}").unwrap();
    let t = office::office_text(&run, &rtf, 10_000).await.unwrap();
    assert_eq!((t.text.as_str(), t.truncated, t.format), ("Dear owner,\nthe report is ready.\n", false, "rtf"));

    // HTML that names no character set is read as UTF-8; nothing is loaded.
    let html = f.join("page.html");
    std::fs::write(&html, "<html><body><h1>Title</h1><p>Hello caf\u{e9} world</p><img src=\"http://127.0.0.1:9/x.png\"></body></html>").unwrap();
    let t = office::office_text(&run, &html, 10_000).await.unwrap();
    assert!(t.text.contains("Title") && t.text.contains("Hello caf\u{e9} world"), "{:?}", t.text);
    assert_eq!(t.format, "html");

    // A Word file, made by textutil itself.
    tool(&[TEXTUTIL, "-convert", "docx", "-noload", "-inputencoding", "UTF-8", "page.html", "-output", "report.docx"], &f).await;
    let docx = f.join("report.docx");
    let t = office::office_text(&run, &docx, 10_000).await.unwrap();
    assert!(t.text.contains("Hello caf\u{e9} world") && t.format == "docx", "{t:?}");
    // The cap holds and says so.
    let t = office::office_text(&run, &docx, 5).await.unwrap();
    assert_eq!((t.text.as_str(), t.truncated), ("Title", true));

    // An RTFD package (a folder).
    tool(&[TEXTUTIL, "-convert", "rtfd", "letter.rtf", "-output", "letter.rtfd"], &f).await;
    let t = office::office_text(&run, &f.join("letter.rtfd"), 10_000).await.unwrap();
    assert!(t.text.contains("the report is ready"), "{t:?}");
    assert_eq!(std::fs::read_dir(&run.scratch).unwrap().count(), 0);
}

#[tokio::test]
async fn documents_that_are_not_what_they_claim_are_refused() {
    home();
    if missing(&[TEXTUTIL]) {
        return;
    }
    let run = runner();
    let f = fixtures();
    let fake = f.join("fake.docx");
    std::fs::write(&fake, pdf_bytes(&["x"])).unwrap();
    input_error(&office::office_text(&run, &fake, 100).await.unwrap_err(), "fake.docx is not really a .docx file");
    let pages = f.join("deck.pages");
    std::fs::write(&pages, "PK\x03\x04").unwrap();
    input_error(&office::office_text(&run, &pages, 100).await.unwrap_err(), "not a document textutil reads here");
    input_error(&office::office_text(&run, &f.join("gone.docx"), 100).await.unwrap_err(), "gone.docx does not exist");
    let broken = f.join("broken.docx");
    std::fs::write(&broken, b"PK\x03\x04 not really a zip").unwrap();
    match office::office_text(&run, &broken, 100).await.unwrap_err() {
        PerceiveError::Failed { tool, message } => assert!(tool == "textutil" && message.starts_with("it could not read broken.docx"), "{message}"),
        other => panic!("{other:?}"),
    }
    let dir = f.join("notes.rtfd");
    std::fs::create_dir_all(&dir).unwrap();
    input_error(&office::office_text(&run, &dir, 100).await.unwrap_err(), "is not an RTFD package");
}
