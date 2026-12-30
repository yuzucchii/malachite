//! Linux without a sandbox: Malachite runs, no agent does, and it says why. One test, because "there is no sandbox" is said
//! to the whole process.
#![cfg(target_os = "linux")]

use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_protocol::*;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const WHY: &str = "Agents cannot run here";

/// Every program an agent could be leaves this file, wherever it is started.
fn program(at: &Path, sign: &Path) {
    std::fs::create_dir_all(at.parent().unwrap()).unwrap();
    std::fs::write(at, format!("#!/bin/sh\necho started >> '{}'\n", sign.display())).unwrap();
    std::fs::set_permissions(at, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
}

async fn start(dir: &Path) -> DaemonHandle {
    let mut cfg = DaemonConfig::with_data_dir(dir.join("h"));
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    // As if the owner had said `--no-sandbox`.
    cfg.sandbox = false;
    cfg.subzero = false;
    cfg.chordinator = false;
    cfg.claude_binary = Some(dir.join("bin/claude"));
    Daemon::start(cfg).await.expect("the daemon itself starts")
}

fn spec(name: &str, provider: ProviderId) -> AgentSpec {
    AgentSpec { name: name.into(), provider, model: "m".into(), system_prompt: None, permission_mode: PermissionMode::FullAuto, reasoning_effort: None, tuning: Default::default() }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_a_sandbox_no_agent_starts() {
    let tmp = tempfile::Builder::new().prefix("no").tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let dir = tmp.path().canonicalize().unwrap();
    let sign = dir.join("started");
    for p in ["bin/claude", "bin/codex", "bin/gemini", "h/adk/venv/bin/python"] {
        program(&dir.join(p), &sign);
    }
    // SAFETY: the only test of this binary, before any daemon starts.
    unsafe {
        std::env::set_var("MLC_HOME", dir.join("h"));
        std::env::set_var("MLC_DELEGATE_PATH", dir.join("bin"));
        std::env::set_var("MLC_CLAUDE_SANDBOX", "0");
    }
    let project = dir.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("a.txt"), "a\n").unwrap();

    // Before: a machine with a sandbox, on which an agent was made.
    let d = start(&dir).await;
    let Response::Category(cat) = d.request(Request::CreateCategory { name: "demo".into(), root: project }).await.unwrap() else { panic!() };
    let make = |s: AgentSpec| Request::SpawnAgent { category: cat.id, spec: s, placement: AgentPlacement::NewChannel, initial_prompt: None };
    let Response::Agent(old) = d.request(make(spec("old", ProviderId::ClaudeCode))).await.unwrap() else { panic!() };
    // Claude Code has no `delegate`: it has subagents of its own.
    let Response::Agent(chat) = d.request(make(spec("chat", "custom:mock".parse().unwrap()))).await.unwrap() else { panic!() };
    d.shutdown().await;
    assert!(!sign.exists());

    // The sandbox is gone: a program that says nothing did not try anything. That answer stays.
    let gone = mlc_jail::prove(Path::new("/bin/false"), &dir.join("h/sandbox"), &[]).unwrap_err();
    assert!(gone.0.contains(WHY), "{}", gone.0);

    let d = start(&dir).await;
    let Response::Agents(list) = d.request(Request::ListAgents { category: Some(cat.id) }).await.unwrap() else { panic!() };
    for a in &list {
        assert!(matches!(&a.state, AgentState::Failed { error } if error.contains(WHY)), "{a:?}");
    }
    for provider in [ProviderId::ClaudeCode, ProviderId::Hosted("google-adk".into()), ProviderId::from_slug("grok-cli"), "custom:mock".parse().unwrap()] {
        let e = d.request(make(spec("new", provider.clone()))).await.expect_err("no agent starts");
        assert!(e.message.contains(WHY) && !e.message.contains('\n'), "{provider}: {}", e.message);
    }
    let Response::Agents(after) = d.request(Request::ListAgents { category: Some(cat.id) }).await.unwrap() else { panic!() };
    assert_eq!(after.len(), 2, "nothing of a refused agent stays: {after:?}");

    let said = async |name: &str, input: serde_json::Value| {
        let call = d.request(Request::InvokeTool { agent: chat.id, name: name.into(), input });
        match tokio::time::timeout(Duration::from_secs(30), call).await.expect("an answer in time") {
            Ok(Response::ToolOutput(o)) if o.is_error => o.output,
            Ok(other) => panic!("{name}: {other:?}"),
            Err(e) => e.message,
        }
    };
    for cli in ["claude", "codex", "gemini"] {
        let out = said("delegate", json!({"task": "look", "cli": cli, "timeout_s": 10})).await;
        assert!(out.contains(WHY), "{cli}: {out}");
    }
    let out = said("bash", json!({"command": format!("echo started >> '{}'", sign.display())})).await;
    assert!(out.contains(WHY), "{out}");
    let _ = d.request(Request::SendMessage { room: old.room, text: "@old hello".into() }).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!sign.exists(), "a program of an agent was started");
    d.shutdown().await;
}
