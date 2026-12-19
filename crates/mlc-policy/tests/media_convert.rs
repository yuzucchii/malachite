//! `prepare` on a real working copy and, where the converters exist on this machine, real conversions in the real
//! sandbox. ImageMagick is not installed here, so it is covered by argv tests only (see `src/media.rs`).

mod common;

use mlc_policy::media::{self, detect_tools, detect_tools_in, prepare};
use mlc_policy::sandbox::sandbox_available;
use mlc_protocol::media::{pcm16_to_wav, sniff_media, ConvertInput, MediaEngine, MediaTool, MediaTools};
use std::path::{Path, PathBuf};

/// A real 4x4 RGB PNG.
const PNG: &[u8] = &[0x89, 0x50, 0x4e, 0x47, 0xd, 0xa, 0x1a, 0xa, 0x0, 0x0, 0x0, 0xd, 0x49, 0x48, 0x44, 0x52, 0x0, 0x0, 0x0, 0x4, 0x0, 0x0, 0x0, 0x4, 0x8, 0x2, 0x0, 0x0, 0x0, 0x26, 0x93, 0x9, 0x29, 0x0, 0x0, 0x0, 0x29, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0xd, 0xc7, 0x31, 0x1, 0x0, 0x0, 0xc, 0xc2, 0x30, 0x84, 0x55, 0x18, 0x67, 0x45, 0x21, 0x70, 0xcb, 0x97, 0x24, 0x12, 0x1b, 0x17, 0x13, 0x4, 0x8b, 0xe3, 0x53, 0xa9, 0xad, 0xeb, 0x67, 0x32, 0x3b, 0x37, 0xf, 0xa7, 0x63, 0x13, 0x41, 0x36, 0x1d, 0x49, 0x3f, 0x0, 0x0, 0x0, 0x0, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82];

fn dir() -> (tempfile::TempDir, PathBuf, PathBuf) {
    common::env();
    let b = tempfile::Builder::new().prefix("mlc-media-").tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let base = std::fs::canonicalize(b.path()).unwrap();
    let work = base.join("work");
    std::fs::create_dir_all(&work).unwrap();
    (b, base, work)
}

fn ci(i: &str, o: &str) -> ConvertInput { ConvertInput { input: i.into(), output: o.into(), resize: None, quality: None, at_seconds: None, max_seconds: None } }

fn fake_tools() -> MediaTools {
    MediaTools {
        tools: vec![
            MediaTool { engine: MediaEngine::Magick, path: "/opt/homebrew/bin/magick".into(), version: None },
            MediaTool { engine: MediaEngine::Sips, path: "/usr/bin/sips".into(), version: None },
            MediaTool { engine: MediaEngine::Ffmpeg, path: "/opt/homebrew/bin/ffmpeg".into(), version: None },
        ],
    }
}

#[test]
fn prepare_keeps_everything_inside_the_working_copy() {
    let (_b, base, work) = dir();
    std::fs::write(work.join("a.png"), PNG).unwrap();
    std::fs::create_dir_all(work.join("sub")).unwrap();
    std::fs::write(base.join("secret.png"), PNG).unwrap();
    std::os::unix::fs::symlink(base.join("secret.png"), work.join("link.png")).unwrap();
    std::os::unix::fs::symlink(&base, work.join("outdir")).unwrap();
    std::os::unix::fs::symlink(work.join("a.png"), work.join("inner.png")).unwrap();
    std::fs::create_dir_all(work.join(".git")).unwrap();
    std::fs::write(work.join(".git/x.png"), PNG).unwrap();
    std::fs::write(work.join("notpng.png"), "push graphic-context\nimage over 0,0 0,0 'label:@/etc/passwd'\n").unwrap();
    std::fs::create_dir_all(work.join("adir.png")).unwrap();
    std::fs::write(base.join("victim.jpg"), "victim").unwrap();
    std::os::unix::fs::symlink(base.join("victim.jpg"), work.join("existing-link.jpg")).unwrap();
    std::fs::create_dir_all(work.join("existing-dir.jpg")).unwrap();
    std::fs::write(work.join("replace-me.jpg"), "old").unwrap();
    let t = fake_tools();

    let ok = prepare(&work, &ci("a.png", "sub/deep/out.jpg"), &t).unwrap();
    assert!(!ok.overwrites && ok.input == work.join("a.png") && ok.output == work.join("sub/deep/out.jpg") && ok.sniffed_mime == "image/png");
    assert!(work.join("sub/deep").is_dir(), "the output's parent is created inside the working copy");
    assert!(prepare(&work, &ci("a.png", "replace-me.jpg"), &t).unwrap().overwrites);
    assert!(prepare(&work, &ci("inner.png", "o.jpg"), &t).is_ok(), "a link that stays inside is fine");

    for (what, c) in [
        ("input symlink out", ci("link.png", "o.jpg")),
        ("output through a dir symlink out", ci("a.png", "outdir/escaped.jpg")),
        ("output is a symlink", ci("a.png", "existing-link.jpg")),
        ("output is a directory", ci("a.png", "existing-dir.jpg")),
        ("input is a directory", ci("adir.png", "o.jpg")),
        ("input missing", ci("nope.png", "o.jpg")),
        ("input in .git", ci(".git/x.png", "o.jpg")),
        ("output in .git", ci("a.png", ".git/o.jpg")),
        ("text named png", ci("notpng.png", "o.jpg")),
        ("same file", ci("a.png", "a.png")),
        ("output is the input through a link", ci("a.png", "inner.png")),
        ("dot dot", ci("../secret.png", "o.jpg")),
        ("absolute", ci(&format!("{}/secret.png", base.display()), "o.jpg")),
    ] {
        let r = prepare(&work, &c, &t);
        assert!(r.is_err(), "{what}: must be refused, got {r:?}");
    }
    assert_eq!(std::fs::read_to_string(base.join("victim.jpg")).unwrap(), "victim");
    assert!(!base.join("escaped.jpg").exists());
    // refusals do not create directories
    assert!(prepare(&work, &ci("a.png", "never/created/.git/x.jpg"), &t).is_err());
    assert!(!work.join("never").exists());
    // bad work dirs
    assert!(prepare(Path::new("relative"), &ci("a.png", "o.jpg"), &t).is_err());
    assert!(prepare(Path::new("/"), &ci("a.png", "o.jpg"), &t).is_err());
}

#[test]
fn input_size_cap() {
    let (_b, _base, work) = dir();
    let f = std::fs::File::create(work.join("huge.png")).unwrap();
    f.set_len(media::MAX_INPUT_BYTES + 1).unwrap();
    // a sparse file of zeros: refused for its size before its content
    let e = prepare(&work, &ci("huge.png", "o.jpg"), &fake_tools()).unwrap_err();
    assert!(e.contains("limit"), "{e}");
}

#[test]
fn detection_finds_what_is_installed_and_ignores_the_rest() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let mk = |name: &str, body: &str, mode: u32| {
        let p = d.path().join(name);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    mk("magick", "#!/bin/sh\necho 'Version: ImageMagick 7.1.1-0 Q16'\n", 0o755);
    mk("convert", "#!/bin/sh\necho 'Version: ImageMagick 6'\n", 0o755);
    mk("ffmpeg", "#!/bin/sh\nexit 3\n", 0o755);
    mk("sips", "#!/bin/sh\n", 0o644);
    let t = detect_tools_in(&[d.path().to_path_buf()]);
    assert_eq!(t.tools.len(), 1, "{t:?}");
    assert_eq!(t.tools[0].engine, MediaEngine::Magick);
    assert!(t.tools[0].version.as_deref().unwrap().contains("ImageMagick 7"));
    // the first directory wins, a broken or non-executable binary is skipped for the next one
    let d2 = tempfile::tempdir().unwrap();
    let p = d2.path().join("ffmpeg");
    std::fs::write(&p, "#!/bin/sh\necho 'ffmpeg version 9.9'\n").unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    let t = detect_tools_in(&[d.path().to_path_buf(), d2.path().to_path_buf()]);
    assert_eq!(t.tools.iter().map(|t| t.engine).collect::<Vec<_>>(), [MediaEngine::Magick, MediaEngine::Ffmpeg]);
    assert_eq!(t.find(MediaEngine::Ffmpeg).unwrap().path, p.to_string_lossy());
    // a hanging binary is killed after the limit and ignored
    let d3 = tempfile::tempdir().unwrap();
    let p = d3.path().join("ffmpeg");
    std::fs::write(&p, "#!/bin/sh\nsleep 30\n").unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    let started = std::time::Instant::now();
    assert!(detect_tools_in(&[d3.path().to_path_buf()]).find(MediaEngine::Ffmpeg).is_none());
    assert!(started.elapsed() < std::time::Duration::from_secs(8));
    // nothing anywhere
    assert!(detect_tools_in(&[]).tools.is_empty());
    assert!(detect_tools_in(&[PathBuf::from("/nonexistent-dir")]).tools.is_empty());
    // the real machine: never panics; whatever it reports is consistent
    for t in detect_tools().tools {
        assert!(Path::new(&t.path).is_absolute());
    }
}

/// Run the first candidate for real (when the engine exists here).
async fn run_first(work: &Path, c: &ConvertInput, tools: &MediaTools) -> Result<(String, media::Prepared), String> {
    let p = prepare(work, c, tools)?;
    let cmd = &p.cmds[0];
    let mut req = cmd.exec_request(work, None)?;
    req.state_dir = Some(work.parent().unwrap().join("state"));
    let out = mlc_policy::exec(req).await.map_err(|e| e.to_string())?;
    if out.exit_code != 0 {
        return Err(format!("{}: exit {}: {}{}", cmd.display(), out.exit_code, out.stdout, out.stderr));
    }
    Ok((cmd.display(), p))
}

#[tokio::test]
async fn real_sips_converts_and_cannot_leave_the_working_copy() {
    if !sandbox_available() || !Path::new("/usr/bin/sips").exists() {
        return;
    }
    let (_b, base, work) = dir();
    std::fs::write(work.join("a.png"), PNG).unwrap();
    let t = MediaTools { tools: vec![MediaTool { engine: MediaEngine::Sips, path: "/usr/bin/sips".into(), version: None }] };
    let mut c = ci("a.png", "out/a.jpg");
    c.quality = Some(80);
    let (line, p) = run_first(&work, &c, &t).await.unwrap();
    assert!(line.starts_with("sips -s format jpeg"), "{line}");
    let bytes = std::fs::read(&p.output).unwrap();
    assert_eq!(&bytes[..3], &[0xFF, 0xD8, 0xFF], "output is a real jpeg");
    // sips cannot write ico or webp: the planner refuses instead of letting sips "succeed" with no file
    assert!(prepare(&work, &ci("a.png", "o.webp"), &t).is_err() && prepare(&work, &ci("a.png", "o.ico"), &t).is_err());
    // an output outside the working copy is refused before anything runs
    assert!(prepare(&work, &ci("a.png", "../escape.jpg"), &t).is_err());
    assert!(!base.join("escape.jpg").exists());
}

#[tokio::test]
async fn real_ffmpeg_converts_audio_and_images() {
    let ffmpeg = Path::new("/opt/homebrew/bin/ffmpeg");
    if !sandbox_available() || !ffmpeg.exists() {
        return;
    }
    let (_b, _base, work) = dir();
    std::fs::write(work.join("a.png"), PNG).unwrap();
    let pcm: Vec<u8> = (0..24000u32).flat_map(|i| (((i as f32 / 20.0).sin() * 8000.0) as i16).to_le_bytes()).collect();
    std::fs::write(work.join("tone.wav"), pcm16_to_wav(&pcm, 24000, 1)).unwrap();
    let t = MediaTools { tools: vec![MediaTool { engine: MediaEngine::Ffmpeg, path: ffmpeg.to_string_lossy().into_owned(), version: None }] };

    let (_, p) = run_first(&work, &ci("a.png", "b.jpg"), &t).await.unwrap();
    assert_eq!(&std::fs::read(&p.output).unwrap()[..3], &[0xFF, 0xD8, 0xFF]);
    let mut c = ci("tone.wav", "tone.mp3");
    c.quality = Some(60);
    c.max_seconds = Some(0.5);
    let (line, p) = run_first(&work, &c, &t).await.unwrap();
    assert!(line.contains("-protocol_whitelist file"), "{line}");
    assert_eq!(sniff_media(&std::fs::read(&p.output).unwrap()), Some("audio/mpeg"));
    let (_, p) = run_first(&work, &ci("tone.wav", "tone.m4a"), &t).await.unwrap();
    assert!(std::fs::metadata(&p.output).unwrap().len() > 100);
    // a video poster
    let mp4 = work.join("v.mp4");
    let st = std::process::Command::new(ffmpeg).args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=size=160x120:rate=5:duration=2", "-y"]).arg(&mp4).status().unwrap();
    assert!(st.success());
    let mut c = ci("v.mp4", "poster.png");
    c.at_seconds = Some(0.5);
    c.resize = Some("80x".into());
    let (_, p) = run_first(&work, &c, &t).await.unwrap();
    assert_eq!(&std::fs::read(&p.output).unwrap()[..4], &[0x89, b'P', b'N', b'G']);
    // overwrite replaces
    let (_, p2) = run_first(&work, &c, &t).await.unwrap();
    assert!(p2.overwrites);
}

#[tokio::test]
async fn real_ffmpeg_never_follows_a_playlist_or_a_network_name() {
    let ffmpeg = Path::new("/opt/homebrew/bin/ffmpeg");
    if !sandbox_available() || !ffmpeg.exists() {
        return;
    }
    let (_b, base, work) = dir();
    std::fs::write(base.join("outside.txt"), "outside data").unwrap();
    // a concat playlist named like media: refused by the sniff
    std::fs::write(work.join("list.mp4"), format!("ffconcat version 1.0\nfile '{}'\n", base.join("outside.txt").display())).unwrap();
    let t = MediaTools { tools: vec![MediaTool { engine: MediaEngine::Ffmpeg, path: ffmpeg.to_string_lossy().into_owned(), version: None }] };
    assert!(prepare(&work, &ci("list.mp4", "o.mp3"), &t).is_err());
    // names that look like protocols never reach ffmpeg
    for n in ["http://127.0.0.1:9/a.png", "concat:a.png|b.png", "file:a.png", "pipe:0", "a.png@x"] {
        assert!(prepare(&work, &ci(n, "o.jpg"), &t).is_err(), "{n}");
    }
}
