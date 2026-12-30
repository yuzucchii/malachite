//! The real `mlcd` on Linux: it tries its sandbox at the start, its switches open nothing, and the folders that the owner
//! closed stay closed for commands and for the daemon's own file tools.
#![cfg(target_os = "linux")]

use mlc_client::Client;
use mlc_protocol::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Not in `/tmp`: of that an agent sees only its own.
fn place() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::Builder::new().prefix("ls").tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = dir.path().canonicalize().unwrap();
    (dir, root)
}

fn mlcd(home: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_mlcd"));
    // Both ways to say "without the sandbox".
    c.arg("--no-sandbox").arg("--home").arg(home).env("MLC_CLAUDE_SANDBOX", "0").env("MLC_SUBZERO", "off").env_remove("RUST_LOG");
    c.stdout(Stdio::null()).stderr(Stdio::piped()).stdin(Stdio::null());
    c
}

struct Running(Child);
impl Drop for Running {
    fn drop(&mut self) {
        // SAFETY: the daemon this test started and has not collected yet.
        unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
        let _ = self.0.wait();
    }
}

async fn tool(c: &Client, agent: AgentId, name: &str, input: Value) -> String {
    match tokio::time::timeout(Duration::from_secs(40), c.call(Request::InvokeTool { agent, name: name.into(), input })).await.expect("an answer in time") {
        Ok(Response::ToolOutput(o)) => o.output,
        Ok(other) => panic!("{other:?}"),
        Err(e) => e.to_string(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_daemon_tries_its_sandbox_and_no_switch_opens_it() {
    let (_dir, root) = place();
    let (home, closed, project) = (root.join("h"), root.join("general"), root.join("proj"));
    for d in [&home, &closed, &project] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(closed.join("plan"), "CLOSED-TEXT").unwrap();
    std::fs::write(project.join("a.txt"), "open\n").unwrap();
    std::fs::write(home.join("policy.toml"), format!("[defaults]\nnever_read = [{:?}]\n", closed.display().to_string())).unwrap();
    let _d = Running(mlcd(&home).stderr(Stdio::null()).spawn().unwrap());
    let log = || std::fs::read_to_string(home.join("mlcd.log")).unwrap_or_default();
    let until = Instant::now() + Duration::from_secs(60);
    while !log().contains("the sandbox holds") {
        assert!(Instant::now() < until, "{}", log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(log().contains("have no effect on Linux") && !log().contains("only tried with a shell"), "{}", log());

    let c = Client::connect(&home.join("mlcd.sock"), "test").await.unwrap();
    let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root: project }).await.unwrap() else { panic!() };
    let spec = AgentSpec {
        name: "a".into(),
        provider: "custom:mock".parse().unwrap(),
        model: String::new(),
        system_prompt: None,
        permission_mode: PermissionMode::FullAuto,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    let Response::Agent(a) = c.call(Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() else { panic!() };

    let bash = async |command: String| tool(&c, a.id, "bash", json!({ "command": command })).await;
    assert!(bash("cat a.txt && echo mine > b.txt && cat b.txt".into()).await.contains("open\nmine"));
    // By a name the policy cannot see, so that it is the sandbox that answers.
    let general = format!("D=$(echo '{}' | tr X e)", closed.display().to_string().replace("general", "gXnXral"));
    let out = bash(format!("{general}; cat \"$D/plan\"; ls \"$D\"; echo x > \"$D/new\"; echo end")).await;
    assert!(out.contains("end") && !out.contains("CLOSED-TEXT") && !out.contains("\nplan"), "{out}");
    assert!(!closed.join("new").exists());
    let out = bash(format!("echo x > \"$(dirname '{}')/new\"; echo end", home.display())).await;
    assert!(out.contains("end") && !root.join("new").exists(), "{out}");
    let out = bash("python3 -c 'import socket,sys; s=socket.socket(socket.AF_UNIX); s.connect(sys.argv[1]); print(\"CONN\" + \"ECTED\")' \"$(dirname \"$(dirname \"$CARGO_HOME\")\")/../mlcd.sock\"; echo end".into()).await;
    assert!(out.contains("end") && !out.contains("CONNECTED"), "{out}");

    for (name, input) in [("read_file", json!({"path": closed.join("plan")})), ("list_dir", json!({"path": closed})), ("write_file", json!({"path": closed.join("new"), "content": "x"}))] {
        let out = tool(&c, a.id, name, input).await;
        assert!(!out.contains("CLOSED-TEXT") && !out.contains("plan\n") && !closed.join("new").exists(), "{name}: {out}");
        assert!(out.contains("not allowed") || out.contains("closed to agents") || out.contains("credential"), "{name}: {out}");
    }
}

/// A folder that was to be closed and is not would be open without a word: then the daemon does not start at all.
#[test]
fn a_folder_that_cannot_be_closed_stops_the_start() {
    for (text, says) in [("[defaults]\nnever_read = [\"general\"]\n", "must be the full path"), ("[defaults\nnever_read = [\"/projects/general\"]\n", "Repair it first")] {
        let (_dir, home) = place();
        std::fs::write(home.join("policy.toml"), text).unwrap();
        let mut d = mlcd(&home).spawn().unwrap();
        let until = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(s) = d.try_wait().unwrap() {
                break s;
            }
            if Instant::now() > until {
                let _ = d.kill();
                panic!("it started: {text}");
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let mut said = String::new();
        std::io::Read::read_to_string(&mut d.stderr.take().unwrap(), &mut said).unwrap();
        assert!(!status.success() && said.contains("Malachite does not start") && said.contains(says), "{said}");
    }
}

/// The daemon itself sees the drives of Windows. Its file tools give an agent no more of them than its commands get: the
/// project, and what the owner granted. Needs such a drive (`script/build.sh test` mounts one at /dist).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_file_tools_keep_to_the_project_on_a_drive_of_windows() {
    if !mlc_jail::on_windows_drive(Path::new("/dist/x")) {
        eprintln!("no drive of Windows here; skipping");
        return;
    }
    let (_dir, root) = place();
    let drive = tempfile::Builder::new().prefix("mlc-tools-").tempdir_in("/dist").unwrap();
    let on = drive.path().canonicalize().unwrap();
    for d in ["proj", "other", "granted"] {
        std::fs::create_dir(on.join(d)).unwrap();
        std::fs::write(on.join(d).join("f"), format!("text of {d}")).unwrap();
    }
    std::os::unix::fs::symlink(on.join("other"), root.join("link")).unwrap();
    let mut cfg = mlc_daemon::DaemonConfig::with_data_dir(root.join("h"));
    cfg.token_store = Some(std::sync::Arc::new(mlc_auth::MemoryTokenStore::new()));
    (cfg.index_watch, cfg.subzero, cfg.chordinator) = (false, false, false);
    cfg.claude_binary = Some(root.join("no-claude-here"));
    let d = mlc_daemon::Daemon::start(cfg).await.unwrap();
    let c = Client::connect(d.socket_path(), "test").await.unwrap();
    let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root: on.join("proj") }).await.unwrap() else { panic!() };
    let spec = AgentSpec {
        name: "a".into(),
        provider: "custom:mock".parse().unwrap(),
        model: String::new(),
        system_prompt: None,
        permission_mode: PermissionMode::FullAuto,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    let Response::Agent(a) = c.call(Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() else { panic!() };
    let signature = format!("write {}", on.join("granted").display());
    c.call(Request::AddApproval { scope: PermissionScope::Category, agent: None, category: Some(cat.id), signature }).await.unwrap();

    for (dir, open) in [(on.join("proj"), true), (on.join("granted"), true), (on.join("other"), false), (root.join("link"), false)] {
        let read = tool(&c, a.id, "read_file", json!({"path": dir.join("f")})).await;
        let list = tool(&c, a.id, "list_dir", json!({ "path": dir })).await;
        let cat = tool(&c, a.id, "bash", json!({"command": format!("cat '{}/f'", dir.display())})).await;
        for (how, out) in [("read_file", &read), ("bash", &cat)] {
            assert_eq!(out.contains("text of"), open, "{how} {}: {out}", dir.display());
        }
        assert_eq!(!list.contains("a drive of Windows"), open, "{list}");
    }
    let written = tool(&c, a.id, "write_file", json!({"path": on.join("granted/new"), "content": "mine"})).await;
    assert!(on.join("granted/new").exists(), "{written}");
    d.shutdown().await;
}

/// Renews its sign-in when it is asked for the billing. The percentage says what it found.
const GROK: &str = r#"#!/bin/sh
dir=$(dirname "$GROK_AUTH_PATH")
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"authMethods":[{"id":"cached_token"}]}}\n' "$id" ;;
    *'"method":"_x.ai/billing"'*)
      pct=12
      grep -q old "$GROK_AUTH_PATH" || pct=20
      ! grep -q SETTING "$dir/config.toml" || pct=30
      echo x > "$dir/config.toml"
      { printf '{"made":"new"}' > "$GROK_AUTH_PATH.1.tmp" && mv "$GROK_AUTH_PATH.1.tmp" "$GROK_AUTH_PATH"; } || pct=40
      echo x > "$GROK_HOME/state" || pct=50
      printf '{"jsonrpc":"2.0","id":%s,"result":{"config":{"creditUsagePercent":%s,"currentPeriod":{"type":"USAGE_PERIOD_TYPE_WEEKLY"}}}}\n' "$id" "$pct"
      ;;
  esac
done
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_grok_cli_keeps_a_renewed_sign_in_and_reads_nothing_else_of_its_folder() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, root) = place();
    let (home, login, grok) = (root.join("h"), root.join("login"), root.join("grok"));
    for d in [&home, &login] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(login.join("auth.json"), r#"{"made":"old"}"#).unwrap();
    std::fs::write(login.join("config.toml"), "SETTING").unwrap();
    std::fs::write(&grok, GROK).unwrap();
    std::fs::set_permissions(&grok, std::fs::Permissions::from_mode(0o755)).unwrap();
    let _d = Running(mlcd(&home).env("MLC_GROK_BINARY", &grok).env("MLC_GROK_ACCOUNT_DIR", &login).stderr(Stdio::null()).spawn().unwrap());
    let until = Instant::now() + Duration::from_secs(60);
    let c = loop {
        match Client::connect(&home.join("mlcd.sock"), "test").await {
            Ok(c) => break c,
            Err(e) => assert!(Instant::now() < until, "{e}"),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let grok: ProviderId = "grok-cli".parse().unwrap();
    let Response::Usage(st) = c.call(Request::RefreshUsage { provider: Some(grok.clone()) }).await.unwrap() else { panic!() };
    let report = st.providers.iter().find(|r| r.provider == grok).expect("Grok is in the book");
    // The first question may have been the daemon's own at its start; the sign-in is new since then.
    assert!(matches!(report.meter.windows()[0].used_pct, Some(p) if p == 12.0 || p == 20.0), "{report:?}");
    assert_eq!(std::fs::read_to_string(login.join("auth.json")).unwrap(), r#"{"made":"new"}"#);
    assert_eq!(std::fs::read_to_string(login.join("config.toml")).unwrap(), "SETTING");
}
