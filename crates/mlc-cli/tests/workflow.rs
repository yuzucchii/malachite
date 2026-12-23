//! `mlc workflow show|pause|resume|limit|decide` against a fake mlcd on a temp socket (docs/specs/pragma-engine.md §12,
//! §14 U1): what the card shows, as text, and what each command sends.

use mlc_protocol::workflow::faults::{TaskAsk, TaskFault};
use mlc_protocol::workflow::review::{FindingLine, FindingState, RequirementLine, RequirementState, Severity};
use mlc_protocol::workflow::steer::{Act, PausedBy, TaskDecision, WorkflowAction, WorkflowPause};
use mlc_protocol::workflow::{PhaseSpec, PhaseState, PhaseStatus, TaskRole, TaskSpec, TaskStatus, WorkflowSpend};
use mlc_protocol::wire::{read_frame, write_frame};
use mlc_protocol::*;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};

struct World {
    w: Mutex<WorkflowStatus>,
    sent: Mutex<Vec<WorkflowAction>>,
}

fn task(name: &str, state: TaskState) -> TaskStatus { TaskStatus { name: name.into(), goal: format!("{name} is done"), state, ..Default::default() } }

/// A list of 40 with 23 done, 2 failed (one asks the owner), 3 at work; a checker; an open phase; findings.
fn big() -> WorkflowStatus {
    let mut tasks: Vec<TaskStatus> = (1..=40)
        .map(|i| {
            let state = match i {
                1..=23 => TaskState::Done { summary: format!("route {i} checks its body") },
                24 | 25 => TaskState::Failed { error: "2 tests fail".into() },
                26..=28 => TaskState::Running,
                _ => TaskState::Waiting,
            };
            TaskStatus { of: Some("handler".into()), agent: (i <= 28).then(AgentId::new), ..task(&format!("handler-{i}"), state) }
        })
        .collect();
    tasks[23].ask = Some(TaskAsk { fault: TaskFault::CheckFailed, why: "two agents failed at it".into(), owner: true, since_ms: now_ms() });
    tasks.push(TaskStatus { role: TaskRole::Checker, of: Some("handler-1".into()), ..task("check-handler-1", TaskState::Done { summary: "It holds.".into() }) });
    WorkflowStatus {
        id: "wf_big".into(),
        name: "check-bodies".into(),
        goal: "Every route checks its body".into(),
        category: CategoryId::new(),
        phases: vec![
            PhaseStatus { name: "build".into(), goal: "each route".into(), state: PhaseState::Running, tasks },
            PhaseStatus { name: "wire".into(), goal: "all of it".into(), ..Default::default() },
        ],
        created_ms: now_ms(),
        pace: Some("18 of 40 at once: this Mac has no memory for more.".into()),
        spend: WorkflowSpend { agents: 31, micro_usd: 12_400_000, ..Default::default() },
        budget_micro_usd: Some(50_000_000),
        findings: vec![FindingLine { id: "F1".into(), title: "An empty body is taken".into(), place: "src/orders.rs:41".into(), severity: Severity::Blocker, state: FindingState::Open, task: None }],
        requirements: vec![RequirementLine { text: "Every route answers 400".into(), state: RequirementState::Met }],
        ..Default::default()
    }
}

/// The agent of a task, called otherwise than the task.
fn worker(id: AgentId) -> AgentInfo {
    AgentInfo {
        id,
        category: CategoryId::nil(),
        room: Room::channel(ChannelId::nil()),
        spec: AgentSpec { name: "handler-26-2".into(), provider: ProviderId::Custom("mock".into()), model: "mock".into(), system_prompt: None, permission_mode: PermissionMode::FullAuto, reasoning_effort: None, tuning: Default::default() },
        state: AgentState::Idle,
        branch: "agent/handler-26-2".into(),
        workdir: Default::default(),
        input_tokens: 0,
        output_tokens: 0,
        created_ms: 0,
        meta: Default::default(),
    }
}

async fn serve(stream: UnixStream, w: Arc<World>) {
    let (mut rd, mut wr) = stream.into_split();
    while let Ok(Some(frame)) = read_frame::<_, ClientFrame>(&mut rd).await {
        let r = match frame.request {
            Request::Hello { .. } => Response::Hello { protocol_version: PROTOCOL_VERSION, daemon_version: "fake".into(), build: Some(build::current("mlcd")) },
            Request::ListAgents { .. } => Response::Agents(w.w.lock().unwrap().tasks().filter(|t| t.name == "handler-26").filter_map(|t| t.agent).map(worker).collect()),
            Request::ListWorkflows { .. } => Response::Workflows(vec![w.w.lock().unwrap().clone()]),
            Request::SteerWorkflow { id, action } => {
                assert_eq!(id, "wf_big");
                w.sent.lock().unwrap().push(action);
                Response::Workflow(w.w.lock().unwrap().clone())
            }
            _ => Response::Ok,
        };
        if write_frame(&mut wr, &ServerFrame::Response { id: frame.id, result: Ok(r) }).await.is_err() {
            break;
        }
    }
}

/// A sub-zero that only says hello: `mlc` insists on one being there.
async fn serve_sz(s: UnixStream) {
    use mlc_protocol::subzero::*;
    let (mut rd, mut wr) = s.into_split();
    while let Ok(Some(f)) = read_frame::<_, SzClientFrame>(&mut rd).await {
        let result = match f.request {
            SzRequest::Hello { .. } => Ok(SzResponse::Hello { protocol_version: SUBZERO_PROTOCOL_VERSION, version: "fake".into(), build: None }),
            _ => Ok(SzResponse::Ok),
        };
        if write_frame(&mut wr, &SzServerFrame::Response { id: f.id, result }).await.is_err() {
            break;
        }
    }
}

fn start(dir: &Path) -> Arc<World> {
    let sz = UnixListener::bind(dir.join("sz.sock")).unwrap();
    tokio::spawn(async move {
        while let Ok((s, _)) = sz.accept().await {
            tokio::spawn(serve_sz(s));
        }
    });
    let listener = UnixListener::bind(dir.join("mlcd.sock")).unwrap();
    let w = Arc::new(World { w: Mutex::new(big()), sent: Mutex::new(vec![]) });
    let world = w.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(serve(s, world.clone()));
        }
    });
    w
}

/// Exit code, stdout, stderr of `mlc workflow <args>`.
async fn mlc(dir: &Path, args: &[&str]) -> (i32, String, String) {
    let mut c = tokio::process::Command::new(env!("CARGO_BIN_EXE_mlc"));
    c.env("MLC_HOME", dir)
        .env("HOME", dir)
        .env("NO_COLOR", "1")
        .env("MLC_SUBZERO", "inproc")
        .env("MLC_SUBZERO_SOCKET", dir.join("sz.sock"))
        .env_remove("MLC_SOCKET")
        .arg("--socket")
        .arg(dir.join("mlcd.sock"))
        .args(["--no-autostart", "workflow"])
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let o = tokio::time::timeout(Duration::from_secs(60), c.output()).await.expect("mlc timed out").unwrap();
    (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).into(), String::from_utf8_lossy(&o.stderr).into())
}

/// A misspelt field would be left out of the plan without a word: the file is refused, with the place and the right names.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_with_a_misspelt_field_starts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let _w = start(dir.path());
    let task = |name: &str| TaskSpec { name: name.into(), goal: format!("The TODO comments of {name} are listed."), task: format!("Search every file of {name} for TODO comments and write notes/{name}.md with one line per comment: file, line and text."), acceptance: format!("notes/{name}.md has one line for each TODO of {name}."), ..Default::default() };
    let spec = WorkflowSpec {
        name: "audit-todos".into(),
        goal: "Every TODO in the project is listed with a verdict.".into(),
        requirements: vec!["List every TODO with a verdict.".into()],
        context: "TODO and FIXME comments both count.".into(),
        phases: vec![PhaseSpec { name: "survey".into(), goal: "Each folder has a list of its TODO comments.".into(), tasks: vec![task("scan-src"), task("scan-tests")], ..Default::default() }],
        ..Default::default()
    };
    let plan = serde_json::to_string_pretty(&spec).unwrap();
    let file = dir.path().join("plan.json");
    std::fs::write(&file, plan.replacen("\"on_failure\"", "\"on_failiure\"", 1).replacen("\"acceptance\"", "\"check\": \"true\", \"chek\": \"true\", \"acceptance\"", 1)).unwrap();
    let (code, out, err) = mlc(dir.path(), &["start", file.to_str().unwrap()]).await;
    assert_eq!((code, out.as_str()), (2, ""), "{err}");
    assert!(err.contains("the workflow: unknown field `on_failiure`") && err.contains("task 1 (\"scan-src\"): unknown field `chek`. The fields are:") && err.contains("`check`"), "{err}");
    std::fs::write(&file, "notes").unwrap();
    let (code, _, err) = mlc(dir.path(), &["start", file.to_str().unwrap()]).await;
    assert!(code == 2 && err.contains("`mlc workflow start --help` says"), "{err}");
    assert_eq!(mlc(dir.path(), &["start", "--help"]).await.0, 0);
    // As it is written it is a plan: what is missing here is a project.
    std::fs::write(&file, plan).unwrap();
    let (code, _, err) = mlc(dir.path(), &["start", file.to_str().unwrap()]).await;
    assert!(code == 1 && !err.contains("unknown field"), "{code} {err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn show_says_what_the_card_shows() {
    let dir = tempfile::tempdir().unwrap();
    let w = start(dir.path());
    let (code, out, err) = mlc(dir.path(), &["show", "wf_b"]).await;
    assert_eq!(code, 0, "{err}");
    for line in [
        "Phase 1 of 2: build, 31 agents so far, $12.40 of $50.00",
        "needs you: handler-24 ",
        "two agents failed at it",
        "  mlc workflow decide wf_big handler-24 retry|accept|skip",
        "18 of 40 at once: this Mac has no memory for more.",
        "handler: 23 of 40, 1 to decide, 1 failed",
        "handler-24  waits for you",
        "handler-25  failed",
        "handler-26  running · @handler-26-2",
        "check-bodies running  wf_big",
        "35 more, done or not begun: --all shows them",
        "written when the results before it are in",
        "Reviews proved 1 defect, 1 open",
        "F1 An empty body is taken  src/orders.rs:41  open",
        "1 of 1 requirement shown to be met",
        "R1 Every route answers 400  met",
    ] {
        assert!(out.contains(line), "no `{line}` in:\n{out}");
    }
    assert!(!out.contains("handler-3 ") && !out.contains("check-handler-1"), "{out}");
    assert!(out.find("handler-24  waits") < out.find("handler-25  failed") && out.find("handler-25  failed") < out.find("handler-26  running"));

    let (_, out, _) = mlc(dir.path(), &["show", "wf_big", "--all"]).await;
    assert!(out.contains("handler-3  done") && out.contains("check-handler-1  done") && !out.contains("--all shows"), "{out}");

    // A merge its agent left undecided is the owner's now: said beside the question about a task, with where it is.
    let text = "Merging @api into your branch needs a decision on 1 file.";
    w.w.lock().unwrap().waiting = Some(WorkflowWait { kind: WaitKind::Owner, text: text.into(), merge: Some("m1".into()), agent: Some(AgentId::new()), since_ms: now_ms() });
    let (_, out, _) = mlc(dir.path(), &["show", "wf_big"]).await;
    assert!(out.contains("needs you: handler-24 ") && out.contains(&format!("waiting: {text}\n  see the files with `mlc merge`\n")), "{out}");
    w.w.lock().unwrap().waiting = None;

    // Paused by its budget: what helps is said, and `ls` says it too.
    w.w.lock().unwrap().paused = Some(WorkflowPause { by: PausedBy::Budget, why: "It has cost $50.".into(), since_ms: now_ms() });
    let (_, out, _) = mlc(dir.path(), &["show", "wf_big"]).await;
    assert!(out.contains("check-bodies paused  wf_big"), "{out}");
    assert!(out.contains("paused: It has cost $50.\n  mlc workflow limit wf_big --budget USD|none") && !out.contains("no memory for more"), "{out}");
    let (_, out, _) = mlc(dir.path(), &["ls"]).await;
    assert!(out.contains("paused"), "{out}");

    // Over, nothing is "so far".
    {
        let mut w = w.w.lock().unwrap();
        (w.state, w.paused, w.spend.agents) = (WorkflowState::Done, None, 1);
    }
    let (_, out, _) = mlc(dir.path(), &["show", "wf_big"]).await;
    assert!(out.contains("check-bodies done  wf_big") && out.contains("\n1 agent, $12.40"), "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_command_sends_its_action_and_a_mistake_sends_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let w = start(dir.path());
    let limits = |max_parallel, budget_micro_usd| WorkflowAction::Limits { max_parallel, budget_micro_usd };
    let decide = |act, note: &str, effort: Option<&str>| WorkflowAction::Decide { tasks: vec![TaskDecision { task: "handler-24".into(), act, note: note.into(), effort: effort.map(Into::into) }] };
    let right: Vec<(&[&str], WorkflowAction, &str)> = vec![
        (&["pause", "wf_big"], WorkflowAction::Pause, "paused wf_big"),
        (&["resume", "wf_big"], WorkflowAction::Resume, "resumed wf_big"),
        (&["limit", "wf_big", "--at-once", "12"], limits(Some(12), None), "up to 12 agents at once"),
        (&["limit", "wf_big", "--budget", "$75"], limits(None, Some(Some(75_000_000))), "a budget of $75.00"),
        (&["limit", "wf_big", "--budget", "none", "--at-once", "3"], limits(Some(3), Some(None)), "up to 3 agents at once and no budget"),
        (&["decide", "wf_big", "handler-24", "retry", "--note", "Bodies may be empty.", "--effort", "high"], decide(Act::Retry, "Bodies may be empty.", Some("high")), "a fresh agent does handler-24"),
        (&["decide", "wf_big", "handler-24", "accept"], decide(Act::Accept, "", None), "taken as it is"),
        (&["decide", "wf_big", "handler-24", "skip"], decide(Act::Skip, "", None), "goes on without handler-24"),
    ];
    for (args, action, says) in right {
        let (code, out, err) = mlc(dir.path(), args).await;
        assert!(code == 0 && out.contains(says), "{args:?}: {out}{err}");
        assert_eq!(std::mem::take(&mut *w.sent.lock().unwrap()), [action], "{args:?}");
    }
    let wrong: Vec<(&[&str], &str)> = vec![
        (&["limit", "wf_big"], "--budget"),
        (&["limit", "wf_big", "--at-once", "0"], "0"),
        (&["limit", "wf_big", "--budget", "much"], "is not an amount of money"),
        (&["limit", "wf_big", "--budget", "0"], "--budget none"),
        (&["decide", "wf_big", "handler-24", "again"], "retry"),
        (&["decide", "wf_big", "handler-24", "skip", "--effort", "high"], "with `retry` only"),
        (&["pause", "wf_none"], "no workflow `wf_none`"),
    ];
    for (args, says) in wrong {
        let (code, _, err) = mlc(dir.path(), args).await;
        assert!(code != 0 && err.contains(says), "{args:?}: {err}");
    }
    assert!(w.sent.lock().unwrap().is_empty());
}
