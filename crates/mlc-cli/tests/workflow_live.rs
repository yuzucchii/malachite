//! `mlc workflow pause|limit|decide|resume` against a real mlcd with a scripted model (docs/specs/pragma-engine.md §12): the
//! workflow does what each command says, and an app that is open beside it hears of every change, also while it is paused.
//! (What the commands send, and the mistakes: `workflow.rs`.)

use futures::stream::BoxStream;
use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig};
use mlc_llm::{Backend, ChatBackend, ChatEvent, ChatRequest, Content, LlmResult, Role, StopReason};
use mlc_protocol::wire::{read_frame, write_frame};
use mlc_protocol::workflow::steer::PausedBy;
use mlc_protocol::*;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::net::{UnixListener, UnixStream};

const WAIT: Duration = Duration::from_secs(60);

/// The agent of `broken` gives up; the others report when the test lets them.
struct Model(Arc<AtomicBool>);

#[async_trait::async_trait]
impl ChatBackend for Model {
    fn provider(&self) -> ProviderId { ProviderId::Custom("mock".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(mlc_llm::mock::mock_models(&self.provider())) }
    async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
        let text: String = req.turns.iter().filter(|t| t.role == Role::User).flat_map(|t| &t.content).filter_map(|c| if let Content::Text { text } = c { Some(text.as_str()) } else { None }).collect();
        let report = |summary: &str| vec![ChatEvent::ToolCall { call_id: MessageId::new().to_string(), name: "finish_task".into(), arguments: json!({"summary": summary}).to_string() }, ChatEvent::Done { stop: StopReason::ToolUse }];
        let out = if !text.contains("Task from @") {
            vec![ChatEvent::TextDelta { text: "I leave that to the owner.".into() }, ChatEvent::Done { stop: StopReason::EndTurn }]
        } else if text.contains("task \"broken\"") {
            report("FAILED: there is no key for it")
        } else {
            while !self.0.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            report("It is answered.")
        };
        Ok(Box::pin(futures::stream::iter(out.into_iter().map(Ok))))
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

/// What `mlc workflow <args>` prints; it must work.
async fn mlc(dir: &Path, args: &[&str]) -> String {
    let mut c = tokio::process::Command::new(env!("CARGO_BIN_EXE_mlc"));
    c.env("MLC_HOME", dir).env("HOME", dir).env("NO_COLOR", "1").env("MLC_SUBZERO", "inproc").env("MLC_SUBZERO_SOCKET", dir.join("sz.sock")).env_remove("MLC_SOCKET");
    c.arg("--socket").arg(dir.join("mlcd.sock")).args(["--no-autostart", "workflow"]).args(args).stdin(std::process::Stdio::null()).kill_on_drop(true);
    let o = tokio::time::timeout(WAIT, c.output()).await.expect("mlc timed out").unwrap();
    assert!(o.status.success(), "{args:?}: {}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).into()
}

async fn flow(c: &Client) -> WorkflowStatus {
    let Response::Workflows(l) = c.call(Request::ListWorkflows { category: None }).await.unwrap() else { panic!() };
    l.into_iter().next().expect("a workflow")
}

async fn until(c: &Client, what: &str, done: impl Fn(&WorkflowStatus) -> bool) -> WorkflowStatus {
    let since = Instant::now();
    loop {
        let w = flow(c).await;
        if done(&w) {
            return w;
        }
        assert!(since.elapsed() < WAIT, "never happened: {what}\n{w:#?}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// What the app has of it, from events alone.
async fn app(events: &mut tokio::sync::broadcast::Receiver<Event>, what: &str, done: impl Fn(&WorkflowStatus) -> bool) {
    let wait = async {
        loop {
            if let Event::WorkflowChanged(w) = events.recv().await.unwrap()
                && done(&w)
            {
                return;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), wait).await.unwrap_or_else(|_| panic!("the app was not told: {what}"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_running_workflow_does_what_the_commands_say_and_the_app_hears_of_it() {
    let home = tempfile::Builder::new().prefix("mlcwcli").tempdir().unwrap();
    let dir = home.path().canonicalize().unwrap();
    // SAFETY: the only test of this binary, before its daemon starts.
    unsafe { std::env::set_var("MLC_HOME", &dir) };
    let sz = UnixListener::bind(dir.join("sz.sock")).unwrap();
    tokio::spawn(async move {
        while let Ok((s, _)) = sz.accept().await {
            tokio::spawn(serve_sz(s));
        }
    });
    let open = Arc::new(AtomicBool::new(false));
    let mut cfg = DaemonConfig::with_data_dir(dir.join("h"));
    cfg.socket = dir.join("mlcd.sock");
    cfg.extra_backends = vec![Backend::Chat(Arc::new(Model(open.clone())))];
    cfg.index_watch = false;
    cfg.sandbox = false;
    cfg.allow_network = false;
    cfg.subzero = false;
    cfg.chordinator = false;
    cfg.claude_binary = Some(dir.join("no-claude-here"));
    cfg.swarm.gather = Duration::from_millis(300);
    cfg.swarm.apart = Duration::from_millis(50);
    let d = Daemon::start(cfg).await.unwrap();
    let build = BuildInfo { wants: vec![build::caps::PRAGMA_V1.into()], ..build::current("app") };
    let c = Client::connect_as(d.socket_path(), "app", Some(build)).await.unwrap();
    c.call(Request::Subscribe { category: None }).await.unwrap();
    let mut events = c.events();
    let root = dir.join("proj");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("README.md"), "# demo\n").unwrap();
    let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root }).await.unwrap() else { panic!() };
    let spec = AgentSpec {
        name: "boss".into(),
        provider: ProviderId::Custom("mock".into()),
        model: "mock-vision".into(),
        system_prompt: None,
        permission_mode: PermissionMode::FullAuto,
        reasoning_effort: Some(PRAGMA.into()),
        tuning: Default::default(),
    };
    let Response::Agent(_) = c.call(Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() else { panic!() };

    // Started from a file, as people do.
    let tasks: Vec<_> = ["broken", "one", "two", "three"].iter().map(|n| json!({
        "name": n,
        "goal": format!("The question called {n} is answered."),
        "task": format!("Find out the answer to the question called {n} of this project and report it; change no file for it."),
        "acceptance": format!("The report answers the question called {n}."),
        "effort": "low"
    })).collect();
    let plan = json!({"name": "questions", "goal": "Every question about the project is answered.", "on_failure": "ask", "review": {"rounds": 0}, "phases": [{"name": "ask", "goal": "Every question is answered.", "tasks": tasks}]});
    std::fs::write(dir.join("plan.json"), plan.to_string()).unwrap();
    mlc(&dir, &["start", dir.join("plan.json").to_str().unwrap(), "demo"]).await;
    let running = |w: &WorkflowStatus| w.tasks().filter(|t| t.state == TaskState::Running && !t.queued).count();
    let w = until(&c, "three work and one has a question", |w| running(w) == 3 && w.task("broken").unwrap().ask.is_some()).await;
    let id = w.id.as_str();

    assert!(mlc(&dir, &["pause", id]).await.contains(&format!("paused {id}")));
    app(&mut events, "it is paused", |w| w.paused.as_ref().is_some_and(|p| p.by == PausedBy::Owner)).await;
    let since = Instant::now();
    loop {
        let Response::Agents(l) = c.call(Request::ListAgents { category: Some(cat.id) }).await.unwrap() else { panic!() };
        if l.iter().all(|a| a.meta.workflow.is_none() || a.state.lifecycle() != lifecycle::Lifecycle::Busy) {
            break;
        }
        assert!(since.elapsed() < WAIT, "they work on: {l:#?}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    // While it is paused: one agent at once from now on, another budget, and an answer to the question.
    mlc(&dir, &["limit", id, "--at-once", "1", "--budget", "7.50"]).await;
    app(&mut events, "its limits", |w| w.max_parallel == Some(1) && w.budget_micro_usd == Some(7_500_000) && w.paused.is_some()).await;
    mlc(&dir, &["decide", id, "broken", "skip", "--note", "Nobody needs it."]).await;
    app(&mut events, "the decision", |w| w.task("broken").unwrap().ask.is_none() && w.paused.is_some()).await;
    let shown = mlc(&dir, &["show", id]).await;
    assert!(shown.contains("paused: You paused it.") && shown.contains("up to 1 at once") && !shown.contains("needs you"), "{shown}");

    assert!(mlc(&dir, &["resume", id]).await.contains(&format!("resumed {id}")));
    app(&mut events, "it goes on", |w| w.paused.is_none()).await;
    until(&c, "one works", |w| running(w) == 1).await;
    // Longer than the next one needs to be let in.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(running(&flow(&c).await), 1);
    open.store(true, Ordering::SeqCst);
    let w = until(&c, "the end", |w| w.state.is_finished()).await;
    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (3, 4)), "{w:#?}");
    assert!(matches!(&w.task("broken").unwrap().state, TaskState::Skipped), "{w:#?}");
    d.shutdown().await;
}
