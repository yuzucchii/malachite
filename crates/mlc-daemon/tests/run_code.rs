//! `run_code` through a real daemon, policy and sandbox: programs run in Workspace mode without a single question, the
//! scratchpad never reaches a commit, and it is emptied when the agent's task resources are released.
//!
//! One test function: `MLC_HOME` is process-wide.

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig};
use mlc_protocol::*;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

async fn run(c: &Client, agent: AgentId, input: Value) -> ToolOutput {
    let call = c.call(Request::InvokeTool { agent, name: "run_code".into(), input: input.clone() });
    match tokio::time::timeout(Duration::from_secs(40), call).await {
        Ok(Ok(Response::ToolOutput(out))) => out,
        Ok(other) => panic!("{input}: {other:?}"),
        Err(_) => panic!("{input}: still waiting, probably for an approval"),
    }
}

fn installed(program: &str) -> bool {
    std::process::Command::new(program).arg("--version").output().is_ok_and(|o| o.status.success())
}

#[test]
fn programs_run_without_a_question_and_leave_nothing_behind() {
    let home = tempfile::Builder::new().prefix("mlccode").tempdir().unwrap();
    // SAFETY: the only test of this binary; set before any daemon starts.
    unsafe { std::env::set_var("MLC_HOME", home.path()) };
    let dir = home.path().canonicalize().unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap();
    rt.block_on(scenario(&dir));
    rt.shutdown_timeout(Duration::from_secs(10));
}

async fn scenario(dir: &Path) {
    if !installed("python3") {
        eprintln!("skipped: no python3 here");
        return;
    }
    let project = dir.join("proj");
    std::fs::create_dir_all(project.join("tools")).unwrap();
    std::fs::write(project.join("tools/shared.py"), "WORD = 'from the project'\n").unwrap();

    let mut cfg = DaemonConfig::with_data_dir(dir.join("a home"));
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = mlc_policy::sandbox::sandbox_available();
    cfg.allow_network = false;
    cfg.subzero = false;
    cfg.claude_binary = Some(dir.join("no-claude-here"));
    let d = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(d.socket_path(), "run_code").await.unwrap();
    let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root: project }).await.unwrap() else { panic!() };
    let spec = AgentSpec {
        name: "coder".into(),
        provider: "custom:mock".parse().unwrap(),
        model: "mock".into(),
        system_prompt: None,
        permission_mode: PermissionMode::WorkspaceWrite,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    let spawn = Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None };
    let Response::Agent(a) = c.call(spawn).await.unwrap() else { panic!() };

    // What waited for the owner when it was pasted into the shell: `subprocess`, quotes, `$X`, a here-doc's worth of lines.
    let code = "import subprocess, sys\nsys.path.insert(0, 'tools')\nfrom shared import WORD\n\
                print(subprocess.run(['echo', '$HOME \"quoted\"'], capture_output=True, text=True).stdout.strip())\n\
                print(WORD, sys.argv[1:])\nopen('.scratch/out.txt', 'w').write('made')\n";
    let input = json!({"title": "Try it", "language": "python", "code": code, "args": ["a b", "$(id)", "it's"]});
    let out = run(&c, a.id, input).await;
    assert!(!out.is_error, "{out:?}");
    assert!(out.output.contains("$HOME \"quoted\"") && out.output.contains("from the project ['a b', '$(id)', \"it's\"]"), "{out:?}");
    assert!(out.output.contains("[exit code 0]"), "{out:?}");
    let script = out.output.rsplit("[script: ").next().unwrap().trim_end_matches(']').to_string();
    assert!(script.starts_with(".scratch/code/") && a.workdir.join(&script).is_file(), "{script}");

    // Again by its file name, and a failing program is an error with its traceback.
    let again = run(&c, a.id, json!({"title": "Again", "language": "python", "file": script, "args": ["second"]})).await;
    assert!(!again.is_error && again.output.contains("['second']"), "{again:?}");
    let bad = run(&c, a.id, json!({"title": "Fails", "language": "python", "code": "raise ValueError('no')"})).await;
    assert!(bad.is_error && bad.output.contains("ValueError: no"), "{bad:?}");

    // Another interpreter by its full path, with a space in it like the real data dir.
    let venv = a.workdir.join("my env/bin");
    std::fs::create_dir_all(&venv).unwrap();
    std::fs::write(venv.join("python"), "#!/bin/sh\necho via-venv\nexec python3 \"$@\"\n").unwrap();
    std::fs::set_permissions(venv.join("python"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let full = venv.join("python").display().to_string();
    let out = run(&c, a.id, json!({"title": "Venv", "language": "python", "code": "print('hi')", "interpreter": full})).await;
    assert!(!out.is_error && out.output.contains("via-venv\nhi"), "{out:?}");
    std::fs::remove_dir_all(a.workdir.join("my env")).unwrap();

    if installed("node") {
        let out = run(&c, a.id, json!({"title": "Node", "language": "node", "code": "import os from 'node:os'; console.log(typeof os.cpus, 6 * 7)"})).await;
        assert!(!out.is_error && out.output.contains("function 42"), "{out:?}");
    }

    // No commit sees the scratchpad, although this project has no ignore file.
    let Response::ToolOutput(st) = c.call(Request::InvokeTool { agent: a.id, name: "vcs_status".into(), input: json!({}) }).await.unwrap() else { panic!() };
    assert!(st.output.contains("Clean"), "{st:?}");
    assert!(a.workdir.join(".scratch/out.txt").is_file());

    // Off: the programs are gone, what they made stays.
    c.call(Request::InvokeTool { agent: a.id, name: "finish_task".into(), input: json!({"summary": "done"}) }).await.unwrap();
    c.call(Request::AgentOff { agent: AgentRef::from(a.id), confirm_busy: true }).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while a.workdir.join(".scratch/code").exists() {
        assert!(tokio::time::Instant::now() < deadline, "the scratchpad is emptied");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(a.workdir.join(".scratch/out.txt").is_file());
    d.shutdown().await;
}
