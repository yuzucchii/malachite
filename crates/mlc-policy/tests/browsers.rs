//! A real headless Chromium under the real generated profile (`mlc_policy::browsers`): a page served from
//! localhost in the same command, WebGL, a PNG screenshot in the workdir. Skipped (with the reason printed) where
//! Seatbelt, python3 or a Playwright headless shell (`~/Library/Caches/ms-playwright`) is missing.

mod common;

use mlc_policy::browsers;
use mlc_policy::sandbox::{self, sandbox_available, ExecRequest};
use std::path::{Path, PathBuf};
use std::time::Duration;

const PAGE: &str = r#"<!doctype html><html><body style="margin:0;background:#202020">
<canvas id="c" width="320" height="200"></canvas>
<script>
const gl = document.getElementById('c').getContext('webgl2') || document.getElementById('c').getContext('webgl');
if (gl) { gl.clearColor(0.1, 0.8, 0.3, 1); gl.clear(gl.COLOR_BUFFER_BIT); }
document.title = gl ? 'WEBGL-OK ' + gl.getParameter(gl.RENDERER) : 'NO-WEBGL';
</script></body></html>"#;

/// Workdir and private state under target/tmp (outside every writable root of the profile).
fn dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
    common::env();
    let base = tempfile::Builder::new().prefix("mlc-policy-br-").tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let (work, state) = (base.path().join("work"), base.path().join("state"));
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    (base, work, state)
}

fn request(command: String, work: &Path, state: &Path) -> ExecRequest {
    let mut req = ExecRequest::new(command, work).timeout(Duration::from_secs(60));
    req.state_dir = Some(state.to_path_buf());
    req
}

fn free_port() -> u16 { std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port() }

/// The reason to skip, if any.
fn missing(state: &Path) -> Option<String> {
    if !sandbox_available() {
        return Some("sandbox-exec is not available".into());
    }
    if !Path::new("/usr/bin/python3").exists() {
        return Some("no /usr/bin/python3 to serve the page".into());
    }
    browsers::prepare(state);
    if browsers::newest_headless_shell(&browsers::private_registry(state)).is_none() {
        return Some(format!("no Playwright headless shell in {:?}", browsers::owner_registry()));
    }
    None
}

/// PNG width and height from the IHDR chunk.
fn png_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let be = |b: &[u8]| u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
    Some((be(&bytes[16..20]), be(&bytes[20..24])))
}

/// The pattern agents are told to use: dev server and browser in one command; the server (its output still on the
/// command's pipes) goes with the command's process group.
#[tokio::test]
async fn headless_chromium_screenshots_a_localhost_webgl_page() {
    let (_b, work, state) = dirs();
    if let Some(why) = missing(&state) {
        eprintln!("skipping: {why}");
        return;
    }
    std::fs::write(work.join("index.html"), PAGE).unwrap();
    let port = free_port();
    let url = format!("http://127.0.0.1:{port}/index.html");
    let cmd = format!(
        "/usr/bin/python3 -m http.server {port} --bind 127.0.0.1 & \
         for i in $(seq 100); do curl -fs -o /dev/null {url} && break; sleep 0.05; done; \
         command -v chrome-headless-shell; \
         chrome-headless-shell --window-size=320,200 --screenshot=\"$PWD/shot.png\" {url} 2>/dev/null; \
         \"$CHROME_PATH\" --virtual-time-budget=1000 --dump-dom {url} 2>/dev/null | grep -o '<title>.*</title>'"
    );
    for network in [false, true] {
        let _ = std::fs::remove_file(work.join("shot.png"));
        let out = sandbox::exec(request(cmd.clone(), &work, &state).network(network)).await.unwrap();
        assert!(!out.timed_out, "{out:?}");
        assert!(out.stdout.contains(&browsers::launcher(&state).to_string_lossy().into_owned()), "launcher on PATH: {out:?}");
        assert!(out.stdout.contains("<title>WEBGL-OK"), "network={network}: {out:?}");
        let png = std::fs::read(work.join("shot.png")).unwrap_or_default();
        assert_eq!(png_size(&png), Some((320, 200)), "network={network}: {out:?}");
        eprintln!("network={network}: {:?}, {}", out.duration, out.stdout.lines().last().unwrap_or_default());
    }
}

/// Without the launcher's `--no-sandbox` Chromium cannot start inside the profile (its own Seatbelt fails): this is
/// why the launcher exists. With it, the same binary starts.
#[tokio::test]
async fn nested_chromium_sandbox_needs_no_sandbox() {
    let (_b, work, state) = dirs();
    if let Some(why) = missing(&state) {
        eprintln!("skipping: {why}");
        return;
    }
    let exe = browsers::newest_headless_shell(&browsers::private_registry(&state)).unwrap();
    let exe = mlc_policy::sh_quote(&exe.to_string_lossy());
    let cmd = format!("{exe} --dump-dom 'data:text/html,<title>up</title>' 2>&1; echo \"exit=$?\"");
    let out = sandbox::exec(request(cmd, &work, &state)).await.unwrap();
    assert!(!out.stdout.contains("<title>up</title>"), "Chromium's own sandbox started inside Seatbelt after all: {out:?}");
    let out = sandbox::exec(request("chrome-headless-shell --dump-dom 'data:text/html,<title>up</title>'".into(), &work, &state))
        .await
        .unwrap();
    assert!(out.stdout.contains("<title>up</title>"), "{out:?}");
}

/// The owner's browsers are linked into the private registry, but stay read-only through the links; the links
/// themselves are the sandbox's to replace.
#[tokio::test]
async fn seeded_browsers_stay_read_only() {
    if !sandbox_available() {
        eprintln!("skipping: sandbox-exec is not available");
        return;
    }
    let (b, work, state) = dirs();
    let owner = b.path().join("owner");
    let shell = owner.join("chromium_headless_shell-1").join("chrome-headless-shell-mac-arm64");
    std::fs::create_dir_all(&shell).unwrap();
    std::fs::write(shell.join("chrome-headless-shell"), "#!/bin/sh\n").unwrap();
    std::fs::write(owner.join("chromium_headless_shell-1").join("INSTALLATION_COMPLETE"), "").unwrap();
    let private = browsers::private_registry(&state);
    browsers::seed(&owner, &private).unwrap();
    assert!(private.join("chromium_headless_shell-1").join("INSTALLATION_COMPLETE").is_file());

    let cmd = "echo pwned > \"$PLAYWRIGHT_BROWSERS_PATH/chromium_headless_shell-1/chrome-headless-shell-mac-arm64/chrome-headless-shell\"; \
               touch \"$PLAYWRIGHT_BROWSERS_PATH/chromium_headless_shell-1/new\"; \
               mv \"$PLAYWRIGHT_BROWSERS_PATH/chromium_headless_shell-1\" \"$PLAYWRIGHT_BROWSERS_PATH/moved\" && echo moved";
    let out = sandbox::exec(request(cmd.into(), &work, &state)).await.unwrap();
    assert_eq!(std::fs::read_to_string(shell.join("chrome-headless-shell")).unwrap(), "#!/bin/sh\n", "{out:?}");
    assert!(!owner.join("chromium_headless_shell-1").join("new").exists(), "{out:?}");
    assert!(out.stdout.contains("moved"), "the link is private: {out:?}");
    assert!(owner.join("chromium_headless_shell-1").is_dir());
}
