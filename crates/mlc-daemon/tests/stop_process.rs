//! `stop_process` with a real in-process sub-zero: an agent ends the server it left running, and nothing else.

#![cfg(target_os = "macos")]

mod schedules_common;

use mlc_client::Client;
use mlc_protocol::subzero::*;
use mlc_protocol::*;
use schedules_common::*;
use serde_json::{json, Value};
use std::time::Duration;

async fn spawn(c: &Client, cat: CategoryId, name: &str) -> AgentId {
    let spec = AgentSpec {
        name: name.into(),
        provider: ProviderId::Custom("mock".into()),
        model: String::new(),
        system_prompt: None,
        permission_mode: PermissionMode::FullAuto,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    match c.call(Request::SpawnAgent { category: cat, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() {
        Response::Agent(a) => a.id,
        other => panic!("{other:?}"),
    }
}

async fn tool(c: &Client, agent: AgentId, name: &str, input: Value) -> ToolOutput {
    match c.call(Request::InvokeTool { agent, name: name.into(), input }).await.unwrap() {
        Response::ToolOutput(o) => o,
        other => panic!("{other:?}"),
    }
}

/// The list, once `f` holds for it (sub-zero looks around at intervals).
async fn listed(c: &Client, agent: AgentId, f: impl Fn(&str) -> bool) -> String {
    let end = tokio::time::Instant::now() + WAIT;
    loop {
        let o = tool(c, agent, "stop_process", json!({})).await;
        assert!(!o.is_error, "{}", o.output);
        if f(&o.output) {
            return o.output;
        }
        assert!(tokio::time::Instant::now() < end, "{}", o.output);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The server an agent leaves running: this binary, waiting. (sub-zero cannot read the tag of a program of macOS itself,
/// like `/bin/sleep`, and may miss one whose shell ends at once.)
#[test]
#[ignore = "started by the test below"]
fn a_server_that_runs() { std::thread::sleep(Duration::from_secs(120)); }

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_stops_its_own_programs_and_no_others() {
    let home = tempfile::Builder::new().prefix("mlcstop").tempdir().unwrap();
    let home = home.path().canonicalize().unwrap();
    // SAFETY: the only test of this binary, before any daemon starts.
    unsafe { std::env::set_var("MLC_HOME", &home) };
    let env = Env::new(&home).await;
    // The data dir of this sub-zero: programs of another one are not its business.
    // SAFETY: as above.
    unsafe { std::env::set_var("MLC_HOME", env.dir.join("h")) };
    let (d, c, _events) = env.start_daemon().await;
    let cat = env.project(&c, "demo").await.id;
    let (one, two) = (spawn(&c, cat, "One").await, spawn(&c, cat, "Two").await);
    let none = "None of your programs is running.";
    assert_eq!(tool(&c, one, "stop_process", json!({})).await.output, none);

    // A server left behind by a command that ended.
    let exe = std::env::current_exe().unwrap();
    let server = format!("{} --ignored --exact a_server_that_runs > server.log 2>&1 & echo $!", exe.display());
    let o = tool(&c, one, "bash", json!({ "command": server })).await;
    let pid: u32 = o.output.lines().next().and_then(|l| l.parse().ok()).unwrap_or_else(|| panic!("{}", o.output));
    let shown = format!("pid {pid}: `");
    listed(&c, one, |l| l.contains(&shown)).await;

    // It is nobody else's: another agent neither sees nor stops it.
    assert_eq!(tool(&c, two, "stop_process", json!({})).await.output, none);
    let o = tool(&c, two, "stop_process", json!({"pid": pid})).await;
    assert!(o.is_error && o.output.contains("is not a program you started"), "{}", o.output);
    // Nor can an agent stop the daemon, or the loop it runs in itself.
    let o = tool(&c, one, "stop_process", json!({"pid": std::process::id()})).await;
    assert!(o.is_error, "{}", o.output);
    let mut its_loop = std::process::Command::new("/bin/sleep").arg("298").spawn().unwrap();
    let register = SzRequest::Register { pid: its_loop.id(), owner: ProcOwner::Agent(one), lifetime: LifetimeKind::Lease, deadline_ms: None, signature: Some("claude".into()) };
    env.sz.as_ref().unwrap().request(register).await.unwrap();
    let o = tool(&c, one, "stop_process", json!({"pid": its_loop.id()})).await;
    assert!(o.is_error && !o.output.contains("sleep 298") && o.output.contains(&shown), "{}", o.output);

    let o = tool(&c, one, "stop_process", json!({"pid": pid})).await;
    assert!(!o.is_error && o.output.contains(&format!("(pid {pid})")), "{}", o.output);
    listed(&c, one, |l| l == none).await;
    assert!(its_loop.try_wait().unwrap().is_none(), "the agent's own loop still runs");
    its_loop.kill().unwrap();
    its_loop.wait().unwrap();
    d.shutdown().await;
}
