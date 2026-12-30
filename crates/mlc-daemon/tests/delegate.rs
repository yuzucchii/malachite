//! `delegate`: sub-tasks on subscription CLIs as supervised create-wait-delete
//! children.
//!
//! Only FAKE CLIs are used (shell scripts written into a per-process temp dir;
//! `MLC_DELEGATE_PATH` points detection at them, `DaemonConfig::claude_binary`
//! at the fake `claude`), so nothing depends on what is installed on the
//! machine. The fakes log their argv / environment into their cwd (the agent's
//! working copy) and pick a behaviour from keywords in the prompt:
//! `HANG` (ignores SIGTERM, has a child, never exits), `GRANDCHILD` (leaves a
//! `sleep` behind that holds stdout), `BIG` (> 64 KiB of output), `FAIL`.
//!
//! Everything the tests create lives under one temp dir that the last
//! running test removes; every spawned process is verified dead.

use mlc_claude_code::oneshot::{run_supervised, AnswerFormat, Supervised};
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_protocol::subzero::{set_spawn_reporter, LifetimeKind, ProcOwner, Spawned};
use mlc_protocol::*;
use parking_lot::Mutex;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(30);

// ───────────────────────────── fixture ─────────────────────────────

/// Number of tests currently holding the fixture dir.
static USERS: Mutex<usize> = Mutex::new(0);
static ENV: Once = Once::new();
static SPAWNED: Mutex<Vec<Spawned>> = Mutex::new(Vec::new());

fn root() -> PathBuf {
    std::env::temp_dir().canonicalize().unwrap().join(format!("mlc-delegate-test-{}", std::process::id()))
}

/// Holds the shared fixture dir (`<root>/bin` with the fake CLIs, `<root>/home`
/// = `MLC_HOME`); the last holder to drop removes it.
struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn acquire() -> Fixture {
        let root = root();
        let mut users = USERS.lock();
        if *users == 0 {
            let bin = root.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::create_dir_all(root.join("home")).unwrap();
            for (name, body) in [("claude", FAKE_CLAUDE), ("codex", FAKE_CODEX), ("gemini", FAKE_GEMINI)] {
                write_exe(&bin.join(name), body);
            }
        }
        *users += 1;
        ENV.call_once(|| {
            // SAFETY: set once, before any daemon of this test binary starts.
            unsafe {
                std::env::set_var("MLC_HOME", root.join("home"));
                std::env::set_var("MLC_DELEGATE_PATH", root.join("bin"));
                std::env::remove_var("MLC_CLAUDE_BIN");
                std::env::set_var("MLC_TEST_SECRET_TOKEN", "must-not-leak");
                std::env::set_var("CODEX_FAKE_TOKEN", "codex-own");
            }
            // No sub-zero link in these daemons: capture what spawners report.
            set_spawn_reporter(Some(Arc::new(|s: Spawned| SPAWNED.lock().push(s))));
        });
        Fixture { root }
    }

    fn bin(&self, name: &str) -> PathBuf { self.root.join("bin").join(name) }

    fn tempdir(&self) -> tempfile::TempDir { tempfile::Builder::new().prefix("t").tempdir_in(&self.root).unwrap() }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let mut users = USERS.lock();
        *users -= 1;
        if *users == 0 {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

fn write_exe(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

const FAKE_CLAUDE: &str = r#"#!/bin/sh
stdin=$(cat)
{
  for a in "$@"; do echo "ARG[$a]"; done
  echo "TAG=$MLC_SZ"
  echo "LIFETIME=$MLC_SZ_LIFETIME"
  echo "DEADLINE=$MLC_SZ_DEADLINE_MS"
  echo "SIG=$MLC_SZ_SIG"
  echo "SECRET=${MLC_TEST_SECRET_TOKEN:-unset}"
  echo "STDIN=[$stdin]"
  echo "PGID=$(ps -o pgid= -p $$ | tr -d ' ') PID=$$"
} > "$PWD/.fake-claude.log"
case "$*" in
  *HANG*)
    trap '' TERM
    echo $$ > "$PWD/.hang.pid"
    sleep 300 &
    echo $! > "$PWD/.hang-child.pid"
    echo '{"type":"assistant","message":{"id":"m0","content":[{"type":"text","text":"working on it"}]},"parent_tool_use_id":null}'
    while :; do sleep 1; done
    ;;
  *GRANDCHILD*)
    sleep 300 &
    echo $! > "$PWD/.gc.pid"
    ;;
esac
cat <<'EOF'
{"type":"system","subtype":"init","session_id":"s1","tools":[],"model":"fake"}
{"type":"assistant","message":{"id":"m1","content":[{"type":"thinking","thinking":"SECRET-REASONING"},{"type":"text","text":"Let me look around."},{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"x"}}]},"parent_tool_use_id":null}
{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"TOOL-OUTPUT","is_error":false}]},"parent_tool_use_id":null}
{"type":"assistant","message":{"id":"m2","content":[{"type":"text","text":"ANSWER from claude"}]},"parent_tool_use_id":null}
{"type":"result","subtype":"success","is_error":false,"result":"ANSWER from claude","session_id":"s1","usage":{"input_tokens":1,"output_tokens":1}}
EOF
"#;

// The working copy is read-only for `codex` and `gemini` on Linux: there they log into the folder that is their own.
const FAKE_CODEX: &str = r#"#!/bin/sh
log="$PWD/.fake-codex.log"
(: > "$log") 2>/dev/null || log="$CODEX_HOME/fake.log"
{
  for a in "$@"; do echo "ARG[$a]"; done
  echo "SIG=$MLC_SZ_SIG"
  echo "SECRET=${MLC_TEST_SECRET_TOKEN:-unset}"
  echo "OWN=${CODEX_FAKE_TOKEN:-unset}"
} > "$log"
echo "thinking: SECRET-REASONING" >&2
echo "ANSWER from codex"
"#;

const FAKE_GEMINI: &str = r#"#!/bin/sh
log="$PWD/.fake-gemini.log"
(: > "$log") 2>/dev/null || log="$HOME/.gemini/fake.log"
{
  for a in "$@"; do echo "ARG[$a]"; done
  echo "OWN=${CODEX_FAKE_TOKEN:-unset}"
} > "$log"
case "$*" in
  *FAIL*) echo "boom: quota exceeded" >&2; exit 3 ;;
  *BIG*)
    echo "GEMINI-START"
    i=0
    while [ $i -lt 2000 ]; do
      echo "line $i: xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
      i=$((i+1))
    done
    echo "GEMINI-END"
    ;;
  *) echo "ANSWER from gemini" ;;
esac
"#;

// ───────────────────────────── helpers ─────────────────────────────

/// Is `pid` a live (non-zombie) process?
fn alive(pid: u32) -> bool {
    let out = std::process::Command::new("/bin/ps").args(["-o", "stat=", "-p", &pid.to_string()]).output().unwrap();
    let stat = String::from_utf8_lossy(&out.stdout).trim().to_string();
    !stat.is_empty() && !stat.starts_with('Z')
}

async fn assert_dead(pid: u32, what: &str) {
    let until = Instant::now() + Duration::from_secs(10);
    while alive(pid) {
        assert!(Instant::now() < until, "{what} (pid {pid}) survived");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn read_pid(path: &Path) -> u32 {
    let s = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    s.trim().parse().unwrap()
}

struct Env {
    _dir: tempfile::TempDir,
    daemon: DaemonHandle,
    agent: AgentInfo,
}

/// A daemon (no sandbox, no sub-zero) with one mock agent in full-auto mode.
async fn start(fx: &Fixture, claude: Option<PathBuf>) -> Env { start_with(fx, claude, false).await }

async fn start_with(fx: &Fixture, claude: Option<PathBuf>, sandbox: bool) -> Env {
    let dir = fx.tempdir();
    let project = dir.path().join("proj");
    std::fs::create_dir_all(project.join("sub")).unwrap();
    std::fs::write(project.join("README.md"), "hello\n").unwrap();
    let mut cfg = DaemonConfig::with_data_dir(dir.path().join("h"));
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = sandbox;
    cfg.allow_network = false;
    cfg.subzero = false;
    cfg.restore_agents = false;
    cfg.claude_binary = Some(claude.unwrap_or_else(|| dir.path().join("no-claude-here")));
    let daemon = Daemon::start(cfg).await.expect("daemon starts");
    let Response::Category(cat) =
        daemon.request(Request::CreateCategory { name: "demo".into(), root: project }).await.unwrap()
    else {
        panic!()
    };
    let spec = AgentSpec {
        name: "lead".into(),
        provider: ProviderId::Custom("mock".into()),
        model: String::new(),
        system_prompt: None,
        permission_mode: PermissionMode::FullAuto,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    let Response::Agent(agent) = daemon
        .request(Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None })
        .await
        .unwrap()
    else {
        panic!()
    };
    Env { _dir: dir, daemon, agent }
}

async fn delegate(env: &Env, input: serde_json::Value) -> ToolOutput {
    let req = Request::InvokeTool { agent: env.agent.id, name: "delegate".into(), input };
    match tokio::time::timeout(WAIT, env.daemon.request(req)).await.expect("delegate returns in time").unwrap() {
        Response::ToolOutput(o) => o,
        other => panic!("{other:?}"),
    }
}

fn log(env: &Env, cli: &str) -> String {
    let at = match cli {
        "codex" | "gemini" if cfg!(target_os = "linux") => env._dir.path().join("h/sandbox/delegate").join(cli).join("fake.log"),
        _ => env.agent.workdir.join(format!(".fake-{cli}.log")),
    };
    std::fs::read_to_string(at).unwrap_or_default()
}

/// What a child wrote into the working copy `dir` as its pid, in the numbers of this side: the sandbox of Linux has its own.
fn pid_in(dir: &Path, file: &str) -> u32 {
    let pid = read_pid(&dir.join(file));
    #[cfg(target_os = "linux")]
    {
        let of = |p: u32, what: &str| std::fs::read_link(format!("/proc/{p}/{what}")).ok();
        let numbers = |p: u32| -> Vec<u32> {
            let status = std::fs::read_to_string(format!("/proc/{p}/status")).unwrap_or_default();
            status.lines().find_map(|l| l.strip_prefix("NSpid:")).unwrap_or("").split_whitespace().filter_map(|n| n.parse().ok()).collect()
        };
        let all = std::fs::read_dir("/proc").unwrap().flatten().filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok());
        let mut here = all.filter(|p| numbers(*p).len() > 1 && numbers(*p).last() == Some(&pid) && of(*p, "cwd").as_deref() == Some(dir));
        // Nobody: it is over already.
        return here.next().unwrap_or(u32::MAX >> 1);
    }
    #[cfg(not(target_os = "linux"))]
    pid
}

/// A sandbox in which a fake CLI can work in `dir`.
#[cfg(target_os = "linux")]
fn jail(dir: &Path) -> mlc_jail::Jail { mlc_jail::Jail { cwd: dir.into(), write: vec![dir.into()], read: vec![root().join("bin")], ..Default::default() } }

// ───────────────────────────── tests ─────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_answer_only_tagged_and_scrubbed() {
    let fx = Fixture::acquire();
    let env = start(&fx, Some(fx.bin("claude"))).await;

    // No `cli`: claude comes first.
    let out = delegate(&env, json!({"task": "-summarize the README", "timeout_s": 20})).await;
    assert!(!out.is_error, "{}", out.output);
    assert!(out.output.starts_with("ANSWER from claude"), "{}", out.output);
    for dropped in ["SECRET-REASONING", "TOOL-OUTPUT", "Let me look around"] {
        assert!(!out.output.contains(dropped), "{dropped} leaked: {}", out.output);
    }
    assert!(out.output.contains("[delegate claude: exit code 0]"), "{}", out.output);

    let log = log(&env, "claude");
    assert!(log.contains("ARG[-p]"), "{log}");
    assert!(log.contains("ARG[ -summarize the README]"), "the prompt must never parse as a flag: {log}");
    assert!(log.contains("ARG[stream-json]") && log.contains("ARG[--verbose]"), "{log}");
    assert!(log.contains("ARG[--strict-mcp-config]"), "{log}");
    assert!(!log.contains("dangerously"), "{log}");
    let tag = format!("/agent:{}", env.agent.id);
    assert!(log.lines().any(|l| l.starts_with("TAG=") && l.ends_with(&tag)), "{log}");
    assert!(log.contains("LIFETIME=bounded"), "{log}");
    assert!(log.contains("SIG=delegate claude"), "{log}");
    let deadline: u64 = log.lines().find_map(|l| l.strip_prefix("DEADLINE=")).and_then(|d| d.parse().ok()).expect("deadline tag");
    assert!(deadline > now_ms() && deadline <= now_ms() + 21_000, "{deadline}");
    assert!(log.contains("SECRET=unset"), "secret env must be withheld: {log}");
    assert!(log.contains("STDIN=[]"), "{log}");
    // Own process group.
    let pg = log.lines().find(|l| l.starts_with("PGID=")).unwrap();
    let (pgid, pid) = pg.split_once(' ').unwrap();
    // On Linux the group is one of this side, and from inside such a one has the number 0.
    let own = if cfg!(target_os = "linux") { "0" } else { pid.trim_start_matches("PID=") };
    assert_eq!(pgid.trim_start_matches("PGID="), own, "{pg}");

    let reported = SPAWNED.lock().clone();
    let s = reported
        .iter()
        .find(|s| s.owner == ProcOwner::Agent(env.agent.id) && s.signature.as_deref() == Some("delegate claude"))
        .unwrap_or_else(|| panic!("spawn not reported: {reported:?}"));
    assert_eq!(s.lifetime, LifetimeKind::Bounded);
    assert!(s.deadline_ms.is_some_and(|d| d > now_ms()), "{s:?}");

    env.daemon.shutdown().await;
}

/// Can Seatbelt profiles be applied here (not when the tests run sandboxed)?
fn seatbelt_usable() -> bool {
    if cfg!(target_os = "linux") {
        return mlc_policy::sandbox::there_for_a_test();
    }
    std::process::Command::new("/usr/bin/sandbox-exec")
        .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sandboxed_claude_still_answers() {
    if !seatbelt_usable() {
        return;
    }
    let fx = Fixture::acquire();
    let env = start_with(&fx, Some(fx.bin("claude")), true).await;
    let out = delegate(&env, json!({"task": "GRANDCHILD under seatbelt", "timeout_s": 20})).await;
    assert!(!out.is_error, "{}", out.output);
    assert!(out.output.starts_with("ANSWER from claude"), "{}", out.output);
    // The fake ran confined (it could still write its log into the working copy).
    assert!(log(&env, "claude").contains("SIG=delegate claude"));
    assert_dead(pid_in(&env.agent.workdir, ".gc.pid"), "grandchild").await;
    env.daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn codex_and_gemini_are_detected_and_run() {
    let fx = Fixture::acquire();
    // The configured claude binary does not exist: codex is the first CLI.
    let env = start(&fx, None).await;

    let out = delegate(&env, json!({"task": "say hi", "timeout_s": 20})).await;
    assert!(!out.is_error, "{}", out.output);
    assert!(out.output.starts_with("ANSWER from codex"), "{}", out.output);
    assert!(!out.output.contains("SECRET-REASONING"), "{}", out.output);
    let log = log(&env, "codex");
    assert!(log.contains("ARG[exec]") && log.contains("ARG[say hi]"), "{log}");
    // On Linux the outer sandbox is the one that keeps the working copy read-only.
    let sandbox = if cfg!(target_os = "linux") { "ARG[danger-full-access]" } else { "ARG[read-only]" };
    assert!(log.contains(sandbox), "{log}");
    if cfg!(target_os = "linux") {
        assert!(!env.agent.workdir.join(".fake-codex.log").exists());
    }
    assert!(log.contains("SIG=delegate codex"), "{log}");
    assert!(log.contains("SECRET=unset") && log.contains("OWN=codex-own"), "{log}");

    let out = delegate(&env, json!({"task": "say hi", "cli": "gemini", "timeout_s": 20})).await;
    assert!(!out.is_error, "{}", out.output);
    assert!(out.output.starts_with("ANSWER from gemini"), "{}", out.output);
    let glog = self::log(&env, "gemini");
    assert!(glog.contains("ARG[-p]") && glog.contains("ARG[say hi]"), "{glog}");
    assert!(glog.contains("OWN=unset"), "codex's credentials are not gemini's: {glog}");

    // A failing CLI reports its exit code and the stderr tail.
    let out = delegate(&env, json!({"task": "FAIL now", "cli": "gemini", "timeout_s": 20})).await;
    assert!(out.is_error, "{}", out.output);
    assert!(out.output.contains("quota exceeded") && out.output.contains("exit code 3"), "{}", out.output);

    // claude is not installed here.
    let out = delegate(&env, json!({"task": "x", "cli": "claude", "timeout_s": 5})).await;
    assert!(out.is_error, "{}", out.output);

    env.daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn timeout_kills_the_whole_group() {
    let fx = Fixture::acquire();
    let env = start(&fx, Some(fx.bin("claude"))).await;
    let started = Instant::now();
    let out = delegate(&env, json!({"task": "HANG forever", "cli": "claude", "timeout_s": 1})).await;
    assert!(out.is_error, "{}", out.output);
    assert!(out.output.contains("timed out"), "{}", out.output);
    // 1 s timeout + SIGTERM grace (ignored) → SIGKILL.
    assert!(started.elapsed() < Duration::from_secs(15), "{:?}", started.elapsed());
    let wd = &env.agent.workdir;
    assert_dead(pid_in(wd, ".hang.pid"), "hung CLI").await;
    assert_dead(pid_in(wd, ".hang-child.pid"), "its child").await;
    env.daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn grandchildren_die_with_the_cli() {
    let fx = Fixture::acquire();
    let env = start(&fx, Some(fx.bin("claude"))).await;
    // The grandchild keeps stdout open: the call must still return promptly.
    let started = Instant::now();
    let out = delegate(&env, json!({"task": "GRANDCHILD please", "timeout_s": 60})).await;
    assert!(!out.is_error, "{}", out.output);
    assert!(out.output.starts_with("ANSWER from claude"), "{}", out.output);
    assert!(started.elapsed() < Duration::from_secs(15), "{:?}", started.elapsed());
    assert_dead(pid_in(&env.agent.workdir, ".gc.pid"), "grandchild").await;
    env.daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropping_the_call_kills_the_group() {
    let fx = Fixture::acquire();
    let dir = fx.tempdir();
    let run = run_supervised(Supervised {
        program: fx.bin("claude"),
        args: vec!["-p".into(), "HANG".into()],
        cwd: dir.path().to_path_buf(),
        env: vec![],
        withhold_env: mlc_policy::sandbox::is_secret_env,
        timeout: Duration::from_secs(120),
        owner: ProcOwner::Other("delegate-test".into()),
        signature: "delegate claude".into(),
        format: AnswerFormat::ClaudeStreamJson,
        max_output: 0,
        kill_grace: Duration::from_secs(3),
        #[cfg(target_os = "linux")]
        jail: jail(dir.path()),
    });
    let child_pid = dir.path().join(".hang-child.pid");
    let abandoned = tokio::time::timeout(Duration::from_secs(1), async {
        tokio::pin!(run);
        // Keep the run alive until the fake has started its child.
        loop {
            tokio::select! {
                r = &mut run => panic!("hung CLI returned: {r:?}"),
                _ = tokio::time::sleep(Duration::from_millis(50)) => if child_pid.exists() && alive(pid_in(dir.path(), ".hang-child.pid")) { std::future::pending::<()>().await },
            }
        }
    })
    .await;
    assert!(abandoned.is_err());
    assert_dead(pid_in(dir.path(), ".hang.pid"), "abandoned CLI").await;
    assert_dead(pid_in(dir.path(), ".hang-child.pid"), "its child").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn answers_are_capped_to_their_tail() {
    let fx = Fixture::acquire();
    let dir = fx.tempdir();
    let out = run_supervised(Supervised {
        program: fx.bin("gemini"),
        args: vec!["-p".into(), "BIG".into()],
        cwd: dir.path().to_path_buf(),
        env: vec![],
        withhold_env: mlc_policy::sandbox::is_secret_env,
        timeout: Duration::from_secs(20),
        owner: ProcOwner::Other("delegate-test".into()),
        signature: "delegate gemini".into(),
        format: AnswerFormat::Text,
        max_output: 0,
        kill_grace: Duration::from_secs(1),
        #[cfg(target_os = "linux")]
        jail: jail(dir.path()),
    })
    .await
    .unwrap();
    assert_eq!(out.exit_code, 0);
    assert!(!out.timed_out);
    assert!(out.truncated);
    assert!(out.text.ends_with("GEMINI-END"), "{}", &out.text[out.text.len().saturating_sub(200)..]);
    assert!(!out.text.contains("GEMINI-START"));
    assert!(out.text.len() <= 64 * 1024 + 64, "{}", out.text.len());
}
