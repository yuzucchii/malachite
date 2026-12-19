//! `malachite` and `malachite-ui` answer `--build-info` / `--version` (docs/specs/updates.md §3.5) without a
//! window, a socket or sub-zero, and embed the same identity in the binary file.
//!
//! `MLC_UI_MOCK=1` is set for every run: it is what would make these binaries open a window, so a flag that
//! were handled too late would hang here (and be killed) instead of printing.

use mlc_protocol::BuildInfo;
use mlc_protocol::build::{self, caps};
use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};

/// A fresh directory under the system temp dir, removed on drop (this crate has no `tempfile`).
struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new() -> Self {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("mlc-build-info-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn path(&self) -> &Path { &self.0 }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Run `bin args` with a throw-away environment (nothing of the real data dir or sockets) and wait for it.
/// A hang is a failure: the child is killed after `LIMIT`.
fn run_bin(bin: &str, args: &[&str], home: &Path) -> (std::process::ExitStatus, String, String, Duration) {
    const LIMIT: Duration = Duration::from_secs(10);
    let mut child = std::process::Command::new(bin)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("MLC_HOME", home)
        .env("MLC_SOCKET", home.join("never.sock"))
        .env("MLC_NO_AUTOSTART", "1")
        .env("MLC_UI_MOCK", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn the binary");
    let started = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if started.elapsed() > LIMIT {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{bin} {args:?} did not exit within {LIMIT:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let elapsed = started.elapsed();
    let (mut out, mut err) = (String::new(), String::new());
    child.stdout.take().unwrap().read_to_string(&mut out).unwrap();
    child.stderr.take().unwrap().read_to_string(&mut err).unwrap();
    (status, out, err, elapsed)
}

/// `--build-info` and `--version` of `bin`, and the identity read from the file itself.
fn check_identity(bin: &str, component: &str, extra: impl FnOnce(&BuildInfo)) {
    let tmp = Scratch::new();
    // A data dir that does not exist: the flags must not create it, a socket or a log.
    let home = tmp.path().join("not-yet");
    let (status, out, err, took) = run_bin(bin, &["--build-info"], &home);
    assert!(status.success(), "{status:?}: {err}");
    assert!(took < Duration::from_secs(5), "{took:?}");
    let info: BuildInfo = serde_json::from_str(&out).unwrap_or_else(|e| panic!("not a BuildInfo ({e}): {out}"));
    assert!(out.trim_start().starts_with("{\n"), "pretty JSON: {out}");
    assert_eq!((info.product.as_str(), info.component.as_str()), ("malachite", component));
    assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
    assert_eq!((info.api, info.min_peer_api), (build::API_LEVEL, build::MIN_PEER_API));
    extra(&info);
    assert!(err.is_empty(), "nothing on stderr: {err}");

    // The blob survives the link: the same identity can be read from the file without running it.
    let embedded = build::read_embedded(Path::new(bin)).expect("the binary embeds its identity");
    assert_eq!(
        (embedded.product.as_str(), embedded.component.as_str(), embedded.version.as_str(), embedded.commit.as_str(), embedded.channel.as_str()),
        (info.product.as_str(), info.component.as_str(), info.version.as_str(), info.commit.as_str(), info.channel.as_str())
    );
    assert_eq!((embedded.api, embedded.min_peer_api), (info.api, info.min_peer_api));

    // `--version`: one line, wherever it stands among the arguments.
    for args in [&["--version"][..], &["--socket", "/nowhere.sock", "--version"], &["-V"]] {
        let (status, out, _, _) = run_bin(bin, args, &home);
        assert!(status.success(), "{args:?}");
        assert_eq!(out, format!("{component} {} ({})\n", info.version, info.commit), "{args:?}");
    }
    assert!(!home.exists(), "the identity flags created the data dir");
}

fn wants_the_gui_list(info: &BuildInfo) {
    assert_eq!(info.store_schema, 0);
    assert!(info.caps.is_empty());
    let want: Vec<String> = caps::UI_WANTS.iter().map(|c| c.to_string()).collect();
    assert_eq!(info.wants, want);
}

#[test]
fn malachite_ui_says_who_it_is() {
    check_identity(env!("CARGO_BIN_EXE_malachite-ui"), "malachite-ui", wants_the_gui_list);
}

#[test]
fn the_launcher_says_who_it_is() {
    check_identity(env!("CARGO_BIN_EXE_malachite"), "malachite", wants_the_gui_list);
}

#[test]
fn bad_arguments_still_fail_before_any_window() {
    let tmp = Scratch::new();
    let home = tmp.path().join("h");
    for bin in [env!("CARGO_BIN_EXE_malachite-ui"), env!("CARGO_BIN_EXE_malachite")] {
        let (status, _, err, _) = run_bin(bin, &["--no-such-flag"], &home);
        assert_eq!(status.code(), Some(2), "{bin}: {err}");
    }
    assert!(!home.exists());
}

#[test]
fn the_two_binaries_have_different_components() {
    let ui = build::read_embedded(Path::new(env!("CARGO_BIN_EXE_malachite-ui"))).unwrap();
    let launcher = build::read_embedded(Path::new(env!("CARGO_BIN_EXE_malachite"))).unwrap();
    assert_eq!((ui.component.as_str(), launcher.component.as_str()), ("malachite-ui", "malachite"));
}
