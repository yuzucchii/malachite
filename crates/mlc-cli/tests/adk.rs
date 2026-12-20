//! `mlc adk install|status` (docs/specs/gemini.md §9): the real `mlc` binary with `MLC_HOME` and `HOME` in a temp
//! dir and a fake `uv` (a shell script) on an otherwise empty PATH. The fake records its argv and the sub-zero tag,
//! and for `venv` makes `<venv>/bin/python`; for `pip install` it makes the `google_adk-*.dist-info` directory.
//! Nothing is downloaded and nothing outside the temp dir is read or written.

use std::path::{Path, PathBuf};
use std::process::Output;

fn mlc(home: &Path, path_dir: &Path, args: &[&str]) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_mlc"))
        .args(args)
        .env_clear()
        .env("MLC_HOME", home)
        .env("HOME", home)
        .env("PATH", path_dir)
        .env("NO_COLOR", "1")
        .env("MLC_NO_AUTOSTART", "1")
        // A fake key in mlc's environment must not reach uv.
        .env("GEMINI_API_KEY", "fake-gemini-key")
        .output()
        .expect("run mlc")
}

/// A fake `uv` writing one line per call to `<home>/uv.log`: the args, then `tag=<MLC_SZ>` and
/// `lifetime=<MLC_SZ_LIFETIME>`.
fn fake_uv(home: &Path, fail_pip: bool) -> PathBuf {
    let dir = home.join("bin");
    std::fs::create_dir_all(&dir).unwrap();
    let log = home.join("uv.log");
    let script = format!(
        r#"#!/bin/sh
echo "$* | tag=${{MLC_SZ:+set}} lifetime=$MLC_SZ_LIFETIME pgid=$(/bin/ps -o pgid= -p $$ | /usr/bin/tr -d ' ') pid=$$ key=${{GEMINI_API_KEY:-none}}" >> '{log}'
case "$1" in
  venv) for last in "$@"; do :; done; /bin/mkdir -p "$last/bin" && : > "$last/bin/python" ;;
  pip)
    {fail}
    py=""; prev=""
    for a in "$@"; do [ "$prev" = "--python" ] && py="$a"; prev="$a"; done
    venv=$(/usr/bin/dirname "$(/usr/bin/dirname "$py")")
    /bin/mkdir -p "$venv/lib/python3.12/site-packages/google_adk-{pin}.dist-info" ;;
esac
exit 0
"#,
        log = log.display(),
        pin = mlc_cli::adk::ADK_PIN,
        fail = if fail_pip { "echo 'no network' >&2; exit 3" } else { ":" },
    );
    let uv = dir.join("uv");
    std::fs::write(&uv, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&uv, std::fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

fn stdout(o: &Output) -> String { String::from_utf8_lossy(&o.stdout).into_owned() }
fn stderr(o: &Output) -> String { String::from_utf8_lossy(&o.stderr).into_owned() }

#[test]
fn install_runs_the_plan_with_uv_tagged_and_in_its_own_group() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path();
    let bin = fake_uv(home, false);
    let o = mlc(home, &bin, &["adk", "install"]);
    assert!(o.status.success(), "stdout: {}\nstderr: {}", stdout(&o), stderr(&o));
    let log = std::fs::read_to_string(home.join("uv.log")).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 2, "{log}");
    let venv = home.join("adk/venv");
    let py = venv.join("bin/python");
    assert!(lines[0].starts_with(&format!("venv --python 3.12 {} |", venv.display())), "{log}");
    assert!(
        lines[1].starts_with(&format!(
            "pip install --python {} google-adk[mcp]=={} |",
            py.display(),
            mlc_cli::adk::ADK_PIN
        )),
        "{log}"
    );
    for l in &lines {
        assert!(l.contains("tag=set"), "{l}");
        assert!(l.contains("lifetime=bounded"), "{l}");
        assert!(l.contains("key=none"), "{l}");
        // Own process group: its group id is its own pid.
        let field = |k: &str| l.split_whitespace().find_map(|w| w.strip_prefix(k)).unwrap().to_string();
        assert_eq!(field("pgid="), field("pid="), "{l}");
    }
    assert!(stdout(&o).contains(&format!("installed ADK {}", mlc_cli::adk::ADK_PIN)), "{}", stdout(&o));

    // Again: the venv is there, so only the pip step runs.
    let o = mlc(home, &bin, &["adk", "install", "--reinstall"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let log = std::fs::read_to_string(home.join("uv.log")).unwrap();
    let last = log.lines().last().unwrap();
    assert!(last.starts_with("pip install --python ") && last.contains("--reinstall"), "{log}");
    assert_eq!(log.lines().count(), 3, "{log}");

    // Status now shows the installed version.
    let o = mlc(home, &bin, &["--json", "adk", "status"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let v: serde_json::Value = serde_json::from_str(&stdout(&o)).unwrap();
    assert_eq!(v["installed"], true);
    assert_eq!(v["adk_version"], mlc_cli::adk::ADK_PIN);
    assert!(v["signin"].is_null(), "no mlcd in this test: {v}");
}

#[test]
fn install_reports_a_failing_uv() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path();
    let bin = fake_uv(home, true);
    let o = mlc(home, &bin, &["--json", "adk", "install"]);
    assert_eq!(o.status.code(), Some(1));
    let v: serde_json::Value = serde_json::from_str(&stdout(&o)).unwrap();
    assert_eq!(v["ok"], false);
    assert_eq!(v["steps"][1]["code"], 3);
    assert!(v["steps"][1]["output_tail"].as_str().unwrap().contains("no network"), "{v}");
}

#[test]
fn install_without_uv_says_how_to_get_it() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path();
    let empty = home.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let o = mlc(home, &empty, &["adk", "install"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(stderr(&o).contains("brew install uv"), "{}", stderr(&o));
    assert!(!home.join("adk/venv").exists());
}

#[test]
fn agents_cannot_install() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path();
    let bin = fake_uv(home, false);
    let o = std::process::Command::new(env!("CARGO_BIN_EXE_mlc"))
        .args(["adk", "install"])
        .env_clear()
        .env("MLC_HOME", home)
        .env("HOME", home)
        .env("PATH", &bin)
        .env("MLC_AGENT_ID", "ag_test")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert!(stderr(&o).contains("for a person to run"), "{}", stderr(&o));
    assert!(!home.join("uv.log").exists());
}

#[test]
fn status_without_a_venv() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path();
    let empty = home.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let o = mlc(home, &empty, &["adk", "status"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let text = stdout(&o);
    assert!(text.starts_with("ADK runtime\n"), "{text}");
    assert!(text.contains("not installed"), "{text}");
    assert!(text.contains("sign-in  unknown: mlcd is not running"), "{text}");
    assert!(text.trim_end().ends_with("Install the ADK runtime: `mlc adk install`"), "{text}");
}

/// `mlc adk` keeps its own copy of the pin (mlc-cli does not depend on mlc-adk); the two must never drift.
#[test]
fn the_cli_pin_and_runner_name_match_mlc_adk() {
    assert_eq!(mlc_cli::adk::ADK_PIN, mlc_adk::ADK_VERSION);
    assert_eq!(mlc_cli::adk::RUNNER_FILE, mlc_adk::RUNNER_FILE);
    assert_eq!(mlc_cli::adk::ADK_PYTHON, mlc_adk::install::PYTHON_REQUEST);
}
