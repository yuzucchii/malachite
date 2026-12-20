//! `subzero --build-info` / `--version` (docs/specs/updates.md §3.5): the identity is answered before anything is
//! initialised, and it is also readable from the binary file without running it.

use mlc_protocol::BuildInfo;
use mlc_protocol::build;
use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};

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
    let tmp = tempfile::tempdir().unwrap();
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

#[test]
fn subzero_says_who_it_is() {
    check_identity(env!("CARGO_BIN_EXE_subzero"), "subzero", |info| {
        assert_eq!(info.store_schema, 0);
        assert_eq!(info.caps, mlc_protocol::build::caps::SUBZERO, "sub-zero advertises what it provides (schedule.once.v1)");
    });
}

#[test]
fn subzero_keeps_its_other_argument_handling() {
    let bin = env!("CARGO_BIN_EXE_subzero");
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("h");
    let (status, out, _, _) = run_bin(bin, &["--help"], &home);
    assert!(status.success() && out.contains("install") && out.contains("run"), "{out}");
    let (status, _, err, _) = run_bin(bin, &["--no-such-flag"], &home);
    assert_eq!(status.code(), Some(2), "{err}");
    assert!(!home.exists());
}
