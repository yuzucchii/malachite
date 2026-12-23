//! Resource discipline, end to end: an agent that calls `finish_task` goes
//! back to online-idle (not offline); its sandbox `$TMPDIR` is released while
//! its working copy, branch and history stay, and so does what it built (the
//! build store packs that later, `tests/builds.rs`); the next message is a new task; after a restart it is online again;
//! reasoning is streamed but never stored; agent commands get their own
//! `CARGO_TARGET_DIR`.
//!
//! One test function: `MLC_HOME` is process-wide, and the whole temp home is
//! removed when the test ends (also on failure).

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_llm::mock::ScriptedChat;
use mlc_llm::{Backend, ChatEvent, StopReason};
use mlc_protocol::*;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;

const WAIT: Duration = Duration::from_secs(30);
const SECRET: &str = "private chain of thought 7f3a";

fn config(dir: &Path, sandbox: bool) -> DaemonConfig {
    let mut cfg = DaemonConfig::with_data_dir(dir.join("h"));
    cfg.extra_backends = vec![scripted()];
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = sandbox;
    cfg.allow_network = false;
    cfg.subzero = false;
    cfg.checkpoint_interval = Duration::from_millis(100);
    cfg.claude_binary = Some(dir.join("no-claude-here"));
    cfg
}

async fn start(cfg: DaemonConfig) -> (DaemonHandle, Client) {
    let d = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(d.socket_path(), "resources").await.expect("client connects");
    c.call(Request::Subscribe { category: None }).await.unwrap();
    (d, c)
}

fn tool(call_id: &str, name: &str, args: serde_json::Value) -> Vec<ChatEvent> {
    vec![
        ChatEvent::ToolCall { call_id: call_id.into(), name: name.into(), arguments: args.to_string() },
        ChatEvent::Done { stop: StopReason::ToolUse },
    ]
}

/// Think (reasoning) → write a file → print the build env → finish; then
/// answer every later message.
fn scripted() -> Backend {
    let mut first = vec![ChatEvent::ReasoningDelta { text: SECRET.into() }, ChatEvent::ReasoningDelta { text: " (more)".into() }];
    first.extend(tool("c1", "write_file", json!({"path": "notes/a.txt", "content": "work\n"})));
    let mut s = ScriptedChat::new(vec![
        first,
        tool(
            "c2",
            "bash",
            json!({"command": "echo \"T=$CARGO_TARGET_DIR\"; touch \"$CARGO_TARGET_DIR/probe\" && echo wrote-target; echo \"TMP=$TMPDIR\""}),
        ),
        tool("c3", "finish_task", json!({"summary": "Wrote notes/a.txt and checked the build env."})),
        vec![ChatEvent::TextDelta { text: "Follow-up done.".into() }, ChatEvent::Done { stop: StopReason::EndTurn }],
    ]);
    s.provider = ProviderId::Custom("scripted".into());
    Backend::Chat(Arc::new(s))
}

async fn wait_for(rx: &mut broadcast::Receiver<Event>, what: &str, mut f: impl FnMut(&Event) -> bool) -> Event {
    let fut = async {
        loop {
            match rx.recv().await {
                Ok(ev) if f(&ev) => return ev,
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("event stream closed: {e}"),
            }
        }
    };
    tokio::time::timeout(WAIT, fut).await.unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while !f() {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting until {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn history(c: &Client, room: Room) -> Vec<Message> {
    match c.call(Request::History { room, before: None, limit: 100 }).await.unwrap() {
        Response::Messages(m) => m,
        other => panic!("{other:?}"),
    }
}

async fn agent(c: &Client, cat: CategoryId, id: AgentId) -> AgentInfo {
    let Response::Agents(agents) = c.call(Request::ListAgents { category: Some(cat) }).await.unwrap() else { panic!() };
    agents.into_iter().find(|a| a.id == id).expect("agent listed")
}

fn has_reasoning(msgs: &[Message]) -> bool {
    msgs.iter().any(|m| m.parts.iter().any(|p| matches!(p, Part::Reasoning { .. })) || format!("{m:?}").contains(SECRET))
}

#[test]
fn resource_discipline() {
    let home = tempfile::Builder::new().prefix("mlcres").tempdir().unwrap();
    // SAFETY: the only test of this binary; set before any daemon starts.
    unsafe { std::env::set_var("MLC_HOME", home.path()) };
    let dir = home.path().canonicalize().unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap();
    rt.block_on(scenario(&dir));
    // Every daemon task (and the state it would flush on drop) ends with the
    // runtime, before the temp home is removed.
    rt.shutdown_timeout(Duration::from_secs(10));
    drop(home);
}

async fn scenario(dir: &Path) {
    let dir = dir.to_path_buf();
    let project = dir.join("proj");
    std::fs::create_dir_all(project.join("src")).unwrap();
    std::fs::write(project.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
    std::fs::write(project.join("README.md"), "# demo\n").unwrap();
    let sandbox = mlc_policy::sandbox::sandbox_available();

    let (daemon, c) = start(config(&dir, sandbox)).await;
    let mut events = c.events();
    let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root: project.clone() }).await.unwrap() else {
        panic!()
    };
    let spec = AgentSpec {
        name: "worker".into(),
        provider: "custom:scripted".parse().unwrap(),
        model: "mock".into(),
        system_prompt: None,
        permission_mode: PermissionMode::FullAuto,
        reasoning_effort: None,
        tuning: Default::default(),
    };
    let Response::Agent(a) =
        c.call(Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap()
    else {
        panic!()
    };
    let data = daemon.data_dir().to_path_buf();
    let workdir = daemon.workdir(cat.id, a.id);
    let target = data.join("categories").join(cat.id.to_string()).join("target").join(a.id.to_string());
    let tmp = mlc_policy::sandbox::private_tmp(&mlc_policy::ExecRequest {
        workdir: a.workdir.clone(),
        state_dir: Some(data.join("sandbox")),
        ..Default::default()
    });
    assert!(workdir.is_dir());

    c.call(Request::SendMessage { room: a.room, text: "do the task".into() }).await.unwrap();

    // ── reasoning streams live… ──
    let ev = wait_for(&mut events, "a reasoning delta", |e| matches!(e, Event::MessageDelta { delta: PartDelta::Reasoning { .. }, .. }))
        .await;
    let Event::MessageDelta { delta: PartDelta::Reasoning { text, .. }, .. } = ev else { unreachable!() };
    assert_eq!(text, SECRET);

    // ── finish_task: online-idle, the task's dirs are released ──
    wait_for(&mut events, "the finish summary", |e| {
        matches!(e, Event::MessageCreated(m) if m.room == a.room && m.text().contains("Task finished."))
    })
    .await;
    wait_until("tmp is released", || !tmp.exists()).await;
    assert!(target.join("probe").exists(), "what it built stays for its next task");
    assert!(workdir.join("notes/a.txt").is_file(), "the working copy stays");
    let info = agent(&c, cat.id, a.id).await;
    assert_eq!(info.state, AgentState::Idle, "finishing a task returns the agent to online-idle");
    let Response::AgentStatuses(st) = c.call(Request::AgentStatus { category: Some(cat.id) }).await.unwrap() else { panic!() };
    let row = st.iter().find(|r| r.agent.id == a.id).unwrap();
    assert_eq!(row.lifecycle, lifecycle::Lifecycle::OnlineIdle);
    assert!(row.resident && row.current_task.is_none(), "{row:?}");

    let msgs = history(&c, a.room).await;
    let results: String = msgs
        .iter()
        .flat_map(|m| m.parts.iter())
        .filter_map(|p| match p {
            Part::ToolResult { output, .. } => Some(output.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(results.contains(&format!("T={}", target.display())), "CARGO_TARGET_DIR in the exec env: {results}");
    // Created on first use and writable (inside the sandbox too).
    assert!(results.contains("wrote-target"), "the target dir is writable (sandbox {sandbox}): {results}");
    if sandbox {
        assert!(results.contains(&format!("TMP={}", tmp.display())), "sandbox $TMPDIR: {results}");
    }
    assert!(msgs.iter().any(|m| m.text().contains("Task finished.")), "{msgs:#?}");

    // ── reasoning is never kept: not in history, not in the store ──
    assert!(!has_reasoning(&msgs), "{msgs:#?}");
    assert!(!has_reasoning(&daemon.store().history(a.room, None, 100).unwrap()));

    // ── branch and history stay ──
    let Response::Branches(branches) = c.call(Request::Branches { category: cat.id }).await.unwrap() else { panic!() };
    assert!(branches.iter().any(|b| b.name == a.branch), "{branches:?}");
    let Response::Log(log) = c.call(Request::Log { category: cat.id, branch: Some(a.branch.clone()), limit: 10 }).await.unwrap() else {
        panic!()
    };
    assert!(log[0].message.starts_with("Wrote notes/a.txt"), "{log:#?}");
    let Response::Diff(diff) = c.call(Request::Diff { category: cat.id, changeset: log[0].id }).await.unwrap() else { panic!() };
    assert!(diff.iter().any(|f| f.path == "notes/a.txt"), "{diff:?}");

    // ── the next message is a new task for the same agent ──
    c.call(Request::SendMessage { room: a.room, text: "one more thing".into() }).await.unwrap();
    wait_for(&mut events, "the follow-up answer", |e| {
        matches!(e, Event::MessageFinished { room, status: MessageStatus::Complete, .. } if *room == a.room)
    })
    .await;
    assert!(history(&c, a.room).await.iter().any(|m| m.text().contains("Follow-up done.")));
    assert!(history(&c, a.room).await.iter().all(|m| m.author != Author::System), "no offline notice");
    let err = c.call(Request::InvokeTool { agent: a.id, name: "vcs_status".into(), input: json!({}) }).await;
    assert!(err.is_ok(), "an online agent's tools work: {err:?}");

    daemon.shutdown().await;
    drop(c);

    // ── after a restart: online again, with its working copy ──
    let (daemon, c) = start(config(&dir, sandbox)).await;
    let mut events = c.events();
    let info = agent(&c, cat.id, a.id).await;
    assert_eq!(info.state, AgentState::Idle, "{info:?}");
    assert!(workdir.join("notes/a.txt").is_file());
    let Response::Branches(branches) = c.call(Request::Branches { category: cat.id }).await.unwrap() else { panic!() };
    assert!(branches.iter().any(|b| b.name == a.branch));
    assert!(!has_reasoning(&history(&c, a.room).await));
    c.call(Request::SendMessage { room: a.room, text: "after the restart".into() }).await.unwrap();
    wait_for(&mut events, "an answer after the restart", |e| {
        matches!(e, Event::MessageFinished { room, status: MessageStatus::Complete, .. } if *room == a.room)
    })
    .await;

    daemon.shutdown().await;
}
