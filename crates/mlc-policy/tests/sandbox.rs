//! These tests really run `/usr/bin/sandbox-exec` (macOS), or on Linux the
//! sandbox of `mlc-jail`. They are skipped (pass trivially) where Seatbelt is
//! unavailable, and fail on a Linux that cannot enclose a command. The ways
//! out that only Linux has are in `ways_out.rs`.

mod common;

use mlc_policy::sandbox::{self, profile, there_for_a_test, ExecRequest};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Dirs outside `$TMPDIR` (which the profile always allows), under target/tmp.
fn dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
    common::env();
    let base = tempfile::Builder::new().prefix("mlc-policy-sb-").tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let work = base.path().join("work");
    let outside = base.path().join("outside");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    (base, work, outside)
}

macro_rules! require_sandbox {
    () => {
        if !there_for_a_test() {
            return;
        }
    };
}

/// What `command` says outside of every sandbox, to see that a test would notice.
fn outside_says(command: &str) -> String {
    let out = std::process::Command::new("/bin/bash").arg("-c").arg(command).output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[tokio::test]
async fn write_inside_workdir_allowed() {
    require_sandbox!();
    let (_b, work, _) = dirs();
    let out = sandbox::exec(ExecRequest::new("echo hello > inside.txt && mkdir -p a/b && cp inside.txt a/b/ && cat a/b/inside.txt", &work))
        .await
        .unwrap();
    assert_eq!(out.exit_code, 0, "{out:?}");
    assert_eq!(out.stdout.trim(), "hello");
    assert!(!out.timed_out && !out.truncated);
    assert_eq!(std::fs::read_to_string(work.join("inside.txt")).unwrap(), "hello\n");
}

#[tokio::test]
async fn write_outside_workdir_denied() {
    require_sandbox!();
    let (_b, work, outside) = dirs();
    let target = outside.join("escape.txt");
    let cmd = format!("echo pwned > '{}'", target.display());
    let out = sandbox::exec(ExecRequest::new(cmd, &work)).await.unwrap();
    assert_ne!(out.exit_code, 0, "{out:?}");
    assert!(common::refused(&out.stderr), "{out:?}");
    assert!(!target.exists());

    // Relative escape and a sibling directory too.
    let out = sandbox::exec(ExecRequest::new("touch ../outside/rel.txt", &work)).await.unwrap();
    assert_ne!(out.exit_code, 0);
    assert!(!outside.join("rel.txt").exists());

    // Extra writable paths are honored.
    let mut req = ExecRequest::new(format!("echo ok > '{}'", target.display()), &work);
    req.extra_write_paths.push(outside.clone());
    let out = sandbox::exec(req).await.unwrap();
    assert_eq!(out.exit_code, 0, "{out:?}");
    assert!(target.exists());
}

#[tokio::test]
async fn temp_dir_is_writable() {
    require_sandbox!();
    let (_b, work, _) = dirs();
    let out = sandbox::exec(ExecRequest::new("f=$(mktemp) && echo t > \"$f\" && cat \"$f\" && rm -f \"$f\"", &work))
        .await
        .unwrap();
    assert_eq!(out.exit_code, 0, "{out:?}");
    assert_eq!(out.stdout.trim(), "t");
}

#[tokio::test]
async fn credentials_are_unreadable() {
    require_sandbox!();
    let (_b, work, _) = dirs();
    let auth = mlc_protocol::paths::auth_dir();
    std::fs::create_dir_all(&auth).unwrap();
    let token = auth.join("openai.json");
    std::fs::write(&token, "{\"access_token\":\"sekrit\"}").unwrap();
    let out = sandbox::exec(ExecRequest::new(format!("cat '{}'", token.display()), &work)).await.unwrap();
    assert_ne!(out.exit_code, 0, "{out:?}");
    assert!(!out.stdout.contains("sekrit"));
    // Unsandboxed it is readable (sanity check of the test itself).
    assert!(outside_says(&format!("cat '{}'", token.display())).contains("sekrit"));
    let mut req = ExecRequest::new(format!("cat '{}'", token.display()), &work);
    req.sandboxed = false;
    let out = sandbox::exec(req).await.unwrap();
    // On Linux there is no way around the sandbox.
    assert_eq!(out.stdout.contains("sekrit"), !cfg!(target_os = "linux"));
}

#[tokio::test]
async fn daemon_socket_is_unreachable() {
    require_sandbox!();
    if !Path::new("/usr/bin/python3").exists() {
        return;
    }
    let (_b, work, _) = dirs();
    let sock = mlc_protocol::paths::socket_path();
    let _ = std::fs::remove_file(&sock);
    std::fs::create_dir_all(sock.parent().unwrap()).unwrap();
    let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    let script = format!(
        "/usr/bin/python3 -c \"import socket; s=socket.socket(socket.AF_UNIX); s.connect('{}'); print('connected')\"",
        sock.display()
    );
    let out = sandbox::exec(ExecRequest::new(script.clone(), &work)).await.unwrap();
    assert!(!out.stdout.contains("connected"), "{out:?}");
    let out = outside_says(&script);
    assert!(out.contains("connected"), "{out}");
    let _ = std::fs::remove_file(&sock);
}

#[tokio::test]
async fn timeout_kills_process_group() {
    require_sandbox!();
    let (_b, work, _) = dirs();
    let started = Instant::now();
    let req = ExecRequest::new("(sleep 30; echo late > late.txt) & echo $! > bg.pid; echo started; sleep 30", &work)
        .timeout(Duration::from_millis(800));
    let out = sandbox::exec(req).await.unwrap();
    assert!(out.timed_out, "{out:?}");
    assert_eq!(out.exit_code, 137, "{out:?}");
    assert!(out.stdout.contains("started"), "{out:?}");
    assert!(started.elapsed() < Duration::from_secs(10), "took {:?}", started.elapsed());
    // The background subshell was in the same group and must be gone.
    let pid: i32 = std::fs::read_to_string(work.join("bg.pid")).unwrap().trim().parse().unwrap();
    let mut alive = true;
    for _ in 0..40 {
        // On Linux that is a number of the sandbox. Its working folder tells the process from all others here.
        let gone = if cfg!(target_os = "linux") { !works_in(&work) } else { unsafe { libc::kill(pid, 0) != 0 } };
        if gone {
            alive = false;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!alive, "background process {pid} survived the timeout");
    assert!(!work.join("late.txt").exists());
}

/// Linux: is there a process whose working folder is `dir`?
fn works_in(dir: &Path) -> bool {
    let all = std::fs::read_dir("/proc").into_iter().flatten().flatten();
    all.filter_map(|e| std::fs::read_link(e.path().join("cwd")).ok()).any(|c| c == dir)
}

#[tokio::test]
async fn background_process_does_not_hang_exec() {
    require_sandbox!();
    let (_b, work, _) = dirs();
    let started = Instant::now();
    let out = sandbox::exec(ExecRequest::new("sleep 30 & echo bye", &work).timeout(Duration::from_secs(20)))
        .await
        .unwrap();
    assert!(!out.timed_out);
    assert_eq!(out.exit_code, 0);
    assert_eq!(out.stdout.trim(), "bye");
    assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
}

#[tokio::test]
async fn output_keeps_the_tail() {
    require_sandbox!();
    let (_b, work, _) = dirs();
    let out = sandbox::exec(ExecRequest::new("seq 1 100000; echo LAST-LINE; echo err-tail >&2", &work).max_output(1000))
        .await
        .unwrap();
    assert_eq!(out.exit_code, 0);
    assert!(out.truncated);
    assert!(out.stdout.ends_with("LAST-LINE\n"), "{}", &out.stdout[out.stdout.len().saturating_sub(100)..]);
    assert!(out.stdout.starts_with("[… "), "{}", &out.stdout[..60]);
    assert!(out.stdout.len() < 1100);
    assert_eq!(out.stderr.trim(), "err-tail");
}

#[tokio::test]
async fn exit_codes_and_cwd() {
    require_sandbox!();
    let (_b, work, _) = dirs();
    std::fs::create_dir_all(work.join("sub")).unwrap();
    let out = sandbox::exec(ExecRequest::new("exit 3", &work)).await.unwrap();
    assert_eq!(out.exit_code, 3);
    let out = sandbox::exec(ExecRequest::new("pwd -P", &work).cwd(work.join("sub"))).await.unwrap();
    assert!(out.stdout.trim().ends_with("/work/sub"), "{out:?}");
    let mut req = ExecRequest::new("echo $MLC_TEST_VAR", &work);
    req.env.push(("MLC_TEST_VAR".into(), "v42".into()));
    let out = sandbox::exec(req).await.unwrap();
    assert_eq!(out.stdout.trim(), "v42");
    let err = sandbox::exec(ExecRequest::new("true", work.join("missing"))).await.unwrap_err();
    assert!(matches!(err, sandbox::ExecError::NoCwd(_)));
    let err = sandbox::exec(ExecRequest::new("true", "/")).await.unwrap_err();
    assert!(matches!(err, sandbox::ExecError::BadWorkdir(_)));
}

#[test]
fn profile_mentions_workdir_and_secrets() {
    let (_b, work, _) = dirs();
    let p = profile(&ExecRequest::new("true", &work));
    assert!(p.contains(&format!("(subpath \"{}\")", work.display())));
    assert!(p.contains("/.ssh\")"));
    assert!(p.contains("/Library/Keychains\")"));
    assert!(p.contains("(deny network-outbound)"));
}

fn python_connect(sock: &Path) -> String {
    format!(
        "/usr/bin/python3 -c \"import socket; s=socket.socket(socket.AF_UNIX); s.connect('{}'); print('connected')\"",
        sock.display()
    )
}

/// A daemon serving on a non-default socket (`mlcd --socket P`) is denied
/// through `deny_unix_sockets`; other unix sockets are reachable only inside
/// the workdir (not tmux/browser/other daemons' sockets elsewhere).
#[tokio::test]
async fn unix_sockets_are_limited_and_custom_daemon_socket_denied() {
    require_sandbox!();
    if !Path::new("/usr/bin/python3").exists() {
        return;
    }
    let (_b, work, outside) = dirs();
    // Short paths: sun_path is limited to 104 bytes.
    let sdir = tempfile::Builder::new().prefix("mlcs").tempdir_in("/tmp").unwrap();
    let daemon = sdir.path().join("d.sock");
    let other = sdir.path().join("o.sock");
    let _l1 = std::os::unix::net::UnixListener::bind(&daemon).unwrap();
    let _l2 = std::os::unix::net::UnixListener::bind(&other).unwrap();
    let in_work = tempfile::Builder::new().prefix("s").tempdir_in(&work).unwrap();
    let _ = &outside;
    let local = in_work.path().join("l.sock");
    let local_ok = local.as_os_str().len() < 100;
    let _l3 = local_ok.then(|| std::os::unix::net::UnixListener::bind(&local).unwrap());

    // A socket elsewhere (here /tmp) is unreachable even with network on.
    let out = sandbox::exec(ExecRequest::new(python_connect(&other), &work).network(true)).await.unwrap();
    assert!(!out.stdout.contains("connected"), "{out:?}");

    // The daemon socket, made reachable as an extra writable dir, still is not
    // once it is listed in deny_unix_sockets.
    let mut req = ExecRequest::new(python_connect(&daemon), &work).network(true);
    req.extra_write_paths.push(sdir.path().to_path_buf());
    let out = sandbox::exec(req.clone()).await.unwrap();
    assert!(out.stdout.contains("connected"), "control: {out:?}");
    req.deny_unix_sockets.push(daemon.clone());
    let out = sandbox::exec(req).await.unwrap();
    assert!(!out.stdout.contains("connected"), "{out:?}");

    if local_ok {
        let out = sandbox::exec(ExecRequest::new(python_connect(&local), &work)).await.unwrap();
        assert!(out.stdout.contains("connected"), "{out:?}");
    }
}

/// The daemon's actual auth dir / database are unreadable when passed as `secret_paths`.
#[tokio::test]
async fn custom_secret_paths_are_unreadable() {
    require_sandbox!();
    let (_b, work, outside) = dirs();
    let auth = outside.join("auth");
    std::fs::create_dir_all(&auth).unwrap();
    std::fs::write(auth.join("k.json"), "sk-secret").unwrap();
    let cmd = format!("cat '{}'", auth.join("k.json").display());
    let out = sandbox::exec(ExecRequest::new(cmd.clone(), &work)).await.unwrap();
    assert!(out.stdout.contains("sk-secret"), "control: {out:?}");
    let mut req = ExecRequest::new(cmd, &work);
    req.secret_paths.push(auth.clone());
    let out = sandbox::exec(req).await.unwrap();
    assert!(!out.stdout.contains("sk-secret"), "{out:?}");
}

/// Processes outside the sandbox can't be signalled; the command's own children can.
#[tokio::test]
async fn signals_only_reach_the_same_sandbox() {
    require_sandbox!();
    let (_b, work, _) = dirs();
    let mut victim = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
    let pid = victim.id();
    let out = sandbox::exec(ExecRequest::new(format!("kill -TERM {pid}; echo rc=$?"), &work)).await.unwrap();
    assert!(out.stdout.contains("rc=1"), "{out:?}");
    assert!(victim.try_wait().unwrap().is_none(), "the outside process was killed");
    victim.kill().unwrap();
    let _ = victim.wait();
    let out = sandbox::exec(ExecRequest::new("sleep 30 & kill $!; wait $!; echo rc=$?", &work)).await.unwrap();
    assert!(out.stdout.contains("rc=143"), "{out:?}");
}

/// `open`/`osascript` (LaunchServices, Apple Events) are unavailable.
#[tokio::test]
async fn launchservices_and_apple_events_are_blocked() {
    require_sandbox!();
    let (_b, work, _) = dirs();
    let out = sandbox::exec(ExecRequest::new("/usr/bin/open -g -a Calculator; echo rc=$?", &work)).await.unwrap();
    assert!(!out.stdout.contains("rc=0"), "{out:?}");
    let out = sandbox::exec(ExecRequest::new("/usr/bin/osascript -e 'return 1'; echo rc=$?", &work)).await.unwrap();
    assert!(!out.stdout.contains("rc=0"), "{out:?}");
}

/// Toolchain directories that other programs execute from later are not
/// writable; package managers are pointed at a private cache instead.
#[tokio::test]
async fn user_toolchain_caches_are_not_writable() {
    require_sandbox!();
    let (_b, work, _) = dirs();
    let home = PathBuf::from(std::env::var("HOME").unwrap());
    for d in [".rustup", ".cargo/registry", ".gradle", ".npm", ".cache", "Library/Caches"] {
        let dir = home.join(d);
        if !dir.is_dir() {
            continue;
        }
        let probe = dir.join(format!("mlc-sandbox-probe-{}", std::process::id()));
        let out = sandbox::exec(ExecRequest::new(format!("touch '{}'", probe.display()), &work)).await.unwrap();
        let escaped = probe.exists();
        let _ = std::fs::remove_file(&probe);
        assert!(!escaped, "{d} is writable: {out:?}");
    }
    let out = sandbox::exec(ExecRequest::new("echo $CARGO_HOME; echo $npm_config_cache; echo $TMPDIR; touch \"$CARGO_HOME/x\" && echo wrote", &work))
        .await
        .unwrap();
    let state = mlc_protocol::paths::data_dir().join("sandbox");
    assert!(out.stdout.lines().take(3).all(|l| l.starts_with(&*state.to_string_lossy())), "{out:?}");
    assert!(out.stdout.contains("wrote"), "{out:?}");
}

/// cargo still works with the redirected CARGO_HOME.
#[tokio::test]
async fn cargo_runs_in_the_sandbox() {
    require_sandbox!();
    let (_b, work, _) = dirs();
    let out = sandbox::exec(ExecRequest::new("command -v cargo >/dev/null || exit 0; cargo --version && rustc --version", &work))
        .await
        .unwrap();
    assert_eq!(out.exit_code, 0, "{out:?}");
}

/// Every command is tagged for sub-zero: the agent owning the workdir, a
/// deadline of start + timeout, and the command's signature.
#[tokio::test]
async fn commands_carry_the_subzero_tag() {
    use mlc_protocol::subzero::{parse_tag_value, ProcOwner};
    require_sandbox!();
    let e = common::env();
    let script = "echo \"tag=$MLC_SZ\"; echo \"life=$MLC_SZ_LIFETIME\"; echo \"deadline=$MLC_SZ_DEADLINE_MS\"; echo \"sig=$MLC_SZ_SIG\"";
    let field = |out: &str, k: &str| -> String {
        out.lines().find_map(|l| l.strip_prefix(&format!("{k}="))).unwrap_or_default().to_string()
    };
    let before = mlc_protocol::now_ms();
    // The daemon's layout (`…/work/<agent>`) attributes the command to the agent.
    let out = sandbox::exec(ExecRequest::new(script, &e.workdir).timeout(Duration::from_secs(40))).await.unwrap();
    assert_eq!(out.exit_code, 0, "{out:?}");
    let (_, owner) = parse_tag_value(&field(&out.stdout, "tag")).expect("MLC_SZ is set");
    assert_eq!(owner, ProcOwner::Agent(e.agent));
    assert_eq!(field(&out.stdout, "life"), "bounded");
    let deadline: u64 = field(&out.stdout, "deadline").parse().expect("deadline is set");
    assert!(deadline >= before + 40_000 && deadline <= mlc_protocol::now_ms() + 40_000, "{deadline}");
    assert_eq!(field(&out.stdout, "sig"), "echo");

    // An explicit owner wins; descendants (here a detached subshell) inherit the tag.
    let (_b, work, _) = dirs();
    let agent = mlc_protocol::AgentId::new();
    let req = ExecRequest::new("(sh -c 'echo \"child=$MLC_SZ\"') ; cargo --version >/dev/null 2>&1; true", &work)
        .owner(&ProcOwner::Agent(agent));
    assert_eq!(sandbox::subzero_owner(&req), ProcOwner::Agent(agent));
    let out = sandbox::exec(req).await.unwrap();
    let (_, owner) = parse_tag_value(&field(&out.stdout, "child")).expect("inherited");
    assert_eq!(owner, ProcOwner::Agent(agent));

    // Anything else is still tagged (never untracked).
    assert_eq!(sandbox::subzero_owner(&ExecRequest::new("true", &work)), ProcOwner::Other("exec".into()));
    assert_eq!(sandbox::command_signature("cargo test --release && echo ok").as_deref(), Some("cargo test --release"));
}
