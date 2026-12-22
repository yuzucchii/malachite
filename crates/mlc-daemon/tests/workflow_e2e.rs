//! A workflow end to end on `custom:mock` (docs/specs/pragma.md §4): an agent on Pragma calls `run_workflow` with two
//! phases and three workers. The worker of phase two reads what the workers of phase one wrote, everything lands on the
//! orchestrator's branch, fresh agents use the result and rule on the owner's requirement, and exactly one report wakes it.

use futures::stream::BoxStream;
use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig};
use mlc_llm::{Backend, ChatBackend, ChatEvent, ChatRequest, Content, LlmResult, Role, StopReason};
use mlc_protocol::*;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(60);

/// Plays every agent: it knows from the first message who it is, and from the results it got how far it is.
struct Team;

fn call(name: &str, args: Value) -> Vec<ChatEvent> {
    vec![ChatEvent::ToolCall { call_id: format!("c-{name}"), name: name.into(), arguments: args.to_string() }, ChatEvent::Done { stop: StopReason::ToolUse }]
}

fn say(text: &str) -> Vec<ChatEvent> { vec![ChatEvent::TextDelta { text: text.into() }, ChatEvent::Done { stop: StopReason::EndTurn }] }

fn task(name: &str, what: &str) -> Value {
    json!({
        "name": name,
        "goal": format!("The {what} is written down in the notes."),
        "task": format!("Look at the {what} of this project and write what you find into notes/{name}.md, one line for each thing, and touch no other file."),
        "acceptance": format!("notes/{name}.md exists and names the {what}."),
        "effort": "low"
    })
}

fn plan() -> Value {
    json!({
        "name": "survey",
        "goal": "Both halves of the project are surveyed and added up.",
        "requirements": ["The number of all routes is written down."],
        "phases": [
            {"name": "look", "goal": "Both halves are written down.", "tasks": [task("north", "northern half"), task("south", "southern half")]},
            {"name": "add", "goal": "The total is written down.", "tasks": [task("total", "sum of both halves")]}
        ]
    })
}

impl Team {
    fn answer(req: &ChatRequest) -> Vec<ChatEvent> {
        let mut said = String::new();
        let mut results: Vec<String> = Vec::new();
        for c in req.turns.iter().flat_map(|t| t.content.iter().map(move |c| (t.role, c))) {
            match c {
                (Role::User, Content::Text { text }) => said.push_str(text),
                (_, Content::ToolResult { output, .. }) => results.push(output.clone()),
                _ => {}
            }
        }
        let worker = ["north", "south", "total"].into_iter().find(|n| said.contains(&format!("task \"{n}\")")) && said.contains("Task from @boss"));
        match (worker, results.len()) {
            (Some("total"), 0) => call("read_file", json!({"path": "notes/north.md"})),
            (Some("total"), 1) => call("read_file", json!({"path": "notes/south.md"})),
            (Some("total"), 2) => {
                let seen = results[0].contains("4 routes") && results[1].contains("3 routes") && said.contains("- north: Wrote notes/north.md") && said.contains("- south: Wrote notes/south.md");
                call("write_file", json!({"path": "notes/total.md", "content": if seen { "total: 7 routes\n" } else { "nothing arrived\n" }}))
            }
            (Some("total"), _) => call("finish_task", json!({"summary": "Wrote notes/total.md from both notes."})),
            (Some(n), 0) => call("write_file", json!({"path": format!("notes/{n}.md"), "content": format!("{n}: {} routes\n", if n == "north" { 4 } else { 3 })})),
            (Some(n), _) => call("finish_task", json!({"summary": format!("Wrote notes/{n}.md.")})),
            // The review of the whole result: fresh agents that look at what is on the orchestrator's branch.
            (None, 0) if said.contains("Task from @boss") => call("read_file", json!({"path": "notes/total.md"})),
            (None, 1) if said.contains("Task from @boss") => {
                let met = results[0].contains("total: 7 routes");
                let answers = json!([{"id": "R1", "status": if met { "met" } else { "open" }, "evidence": format!("notes/total.md says: {}", results[0])}]);
                call("finish_task", if said.contains("The requirements to rule on") { json!({"summary": "Ruled on R1.", "findings": [], "answers": answers}) } else { json!({"summary": "Used it, nothing broke.", "findings": []}) })
            }
            (None, 0) => call("run_workflow", plan()),
            (None, _) if said.contains("Workflow \"survey\"") => say("The survey is done: 7 routes."),
            (None, _) => say("The workflow runs."),
        }
    }
}

#[async_trait::async_trait]
impl ChatBackend for Team {
    fn provider(&self) -> ProviderId { ProviderId::Custom("mock".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(mlc_llm::mock::mock_models(&self.provider())) }
    async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
        Ok(Box::pin(futures::stream::iter(Self::answer(&req).into_iter().map(Ok))))
    }
}

async fn workflow(c: &Client) -> Option<WorkflowStatus> {
    match c.call(Request::ListWorkflows { category: None }).await.unwrap() {
        Response::Workflows(mut l) => l.pop(),
        other => panic!("{other:?}"),
    }
}

async fn history(c: &Client, room: Room) -> Vec<Message> {
    match c.call(Request::History { room, before: None, limit: 200 }).await.unwrap() {
        Response::Messages(m) => m,
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_phases_three_workers_one_report() {
    let home = tempfile::Builder::new().prefix("mlcwf").tempdir().unwrap();
    // SAFETY: the only test of this binary; set before the daemon starts.
    unsafe { std::env::set_var("MLC_HOME", home.path()) };
    let dir = home.path().canonicalize().unwrap();
    let project = dir.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("README.md"), "# demo\n").unwrap();
    let mut cfg = DaemonConfig::with_data_dir(dir.join("h"));
    cfg.extra_backends = vec![Backend::Chat(Arc::new(Team))];
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = false;
    cfg.allow_network = false;
    cfg.subzero = false;
    cfg.claude_binary = Some(dir.join("no-claude-here"));
    let daemon = Daemon::start(cfg).await.unwrap();
    let c = Client::connect(daemon.socket_path(), "workflow").await.unwrap();
    let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root: project }).await.unwrap() else { panic!() };
    let spec = AgentSpec {
        name: "boss".into(),
        provider: ProviderId::Custom("mock".into()),
        model: "mock-vision".into(),
        system_prompt: None,
        permission_mode: PermissionMode::FullAuto,
        reasoning_effort: Some(PRAGMA.into()),
        tuning: Default::default(),
    };
    let Response::Agent(boss) = c.call(Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() else { panic!() };
    // One client's Hello lists `pragma.v1`; the other is an older build that would not know the event.
    let build = |wants: &[&str]| BuildInfo { wants: wants.iter().map(|w| w.to_string()).collect(), ..mlc_protocol::build::current("test") };
    let new = Client::connect_as(daemon.socket_path(), "new", Some(build(&[mlc_protocol::build::caps::PRAGMA_V1]))).await.unwrap();
    let old = Client::connect_as(daemon.socket_path(), "old", Some(build(&[]))).await.unwrap();
    let (mut new_events, mut old_events) = (new.events(), old.events());
    for o in [&new, &old] {
        o.call(Request::Subscribe { category: None }).await.unwrap();
    }
    c.call(Request::SendMessage { room: boss.room, text: "Survey the project.".into() }).await.unwrap();

    let started = Instant::now();
    let done = loop {
        let w = workflow(&c).await;
        let said = history(&c, boss.room).await;
        if let Some(w) = &w
            && w.state.is_finished()
            && said.iter().any(|m| m.author == Author::Agent(boss.id) && m.text().contains("7 routes"))
        {
            break w.clone();
        }
        assert!(started.elapsed() < WAIT, "still running: {w:#?}\n{:#?}", said.iter().map(|m| (m.author, m.text())).collect::<Vec<_>>());
        tokio::time::sleep(Duration::from_millis(100)).await;
    };

    assert_eq!((done.state, done.progress(), done.waiting.is_none()), (WorkflowState::Done, (3, 3), true), "{done:#?}");
    assert_eq!(done.worker_model.as_deref(), Some("custom:mock:mock-vision"));
    // The worker of phase two saw both files and both summaries; all of it is in the orchestrator's working copy.
    assert_eq!(std::fs::read_to_string(boss.workdir.join("notes/total.md")).unwrap(), "total: 7 routes\n");
    // One report, and nothing else: no worker reported to the orchestrator on its own.
    let said = history(&c, boss.room).await;
    let reports: Vec<String> = said.iter().filter(|m| m.author == Author::System).map(|m| m.text()).filter(|t| t.starts_with("Workflow \"survey\"")).collect();
    assert_eq!(reports.len(), 1, "{reports:#?}");
    assert!(reports[0].contains("is done: 3 of 3 tasks done, 6 agents") && reports[0].contains("- total (@total;") && reports[0].contains("Wrote notes/total.md"), "{}", reports[0]);
    assert!(reports[0].contains("The owner's requirements: 1 of 1 shown to be met."), "{}", reports[0]);
    assert!(!said.iter().any(|m| m.text().contains("your helper")), "{said:#?}");
    // Its workers are off, on their own branches, and were never on Pragma.
    let Response::Agents(agents) = c.call(Request::ListAgents { category: Some(cat.id) }).await.unwrap() else { panic!() };
    let workers: Vec<&AgentInfo> = agents.iter().filter(|a| a.meta.workflow.is_some()).collect();
    assert_eq!(workers.len(), 6, "three workers, two that used the result and one that ruled on the requirement");
    for w in workers {
        assert_eq!((w.meta.parent, w.spec.tuning.spawn, &w.state), (Some(boss.id), Some(false), &AgentState::Stopped), "{}", w.spec.name);
        assert!(!is_pragma(w.spec.reasoning_effort.as_deref()) && w.branch != boss.branch);
    }
    // The client that knows the event heard how it went (at most four times a second) and the end; the other one got the rest.
    let mut steps: Vec<WorkflowStatus> = Vec::new();
    while let Ok(e) = new_events.try_recv() {
        if let Event::WorkflowChanged(w) = e {
            steps.push(w);
        }
    }
    let last = steps.last().expect("the workflow's steps");
    assert_eq!((&last.id, last.state, last.progress()), (&done.id, WorkflowState::Done, (3, 3)));
    assert!(steps.iter().any(|w| w.state == WorkflowState::Running) && steps.windows(2).all(|w| w[0] != w[1]), "{steps:#?}");
    let mut others = 0;
    while let Ok(e) = old_events.try_recv() {
        assert!(!matches!(e, Event::WorkflowChanged(_)), "a client without pragma.v1 got {e:?}");
        others += 1;
    }
    assert!(others > 0);
    daemon.shutdown().await;
}
