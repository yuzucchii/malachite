//! Workflows that go wrong (docs/specs/pragma.md §4.3), on a real in-process daemon with scripted agents: workers that
//! fail, stay silent or are stopped, turned off, let go or removed; cancelling at every moment; an owner who stops,
//! edits, takes off Pragma or deletes the orchestrator in the middle.
//!
//! Each test asserts what a person would look at: which files are on the orchestrator's branch, how many agents were
//! started and how often a model was asked, one report that says what happened, and nothing running or waiting after it.
//! A test that fails states the right behaviour: it is work for the engine, not for the test.

use futures::stream::BoxStream;
use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_llm::{AgentBackend, AgentEvent, AgentSession, AgentSessionConfig, Backend, ChatBackend, ChatEvent, ChatRequest, Content, LlmError, LlmResult, Role, StopReason};
use mlc_protocol::workflow::faults::TaskFault;
use mlc_protocol::workflow::steer::{Act, TaskDecision, WorkflowAction};
use mlc_protocol::*;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(45);
/// Longer than the engine needs to do something it should not do (its settle time is 3 s).
const QUIET: Duration = Duration::from_millis(3_800);
const FLOW: &str = "job";

// ───────────────────────────────── the scripted agents ─────────────────────────────────

/// One request to a model.
#[derive(Clone, Debug)]
struct Ask {
    /// The task's name, `boss` for the orchestrator.
    who: String,
    /// How often this agent was asked before.
    nth: usize,
    /// Tool results it has seen in this conversation.
    results: usize,
    /// Everything it was told.
    said: String,
    /// The last thing it was told.
    last: String,
}

/// What the model answers.
enum Play {
    Tool(&'static str, Value),
    Say(&'static str),
    Fail(&'static str),
    /// The provider's limit is reached; it resets in this many seconds.
    Limit(u64),
    /// Say this much, then nothing until the turn is cancelled.
    Hang,
    /// Wait until the test opens this gate, then answer.
    Gate(&'static str, Box<Play>),
}

fn write(path: &str, content: &str) -> Play { Play::Tool("write_file", json!({"path": path, "content": content})) }
fn finish(summary: &str) -> Play { Play::Tool("finish_task", json!({"summary": summary})) }
fn gate(name: &'static str, p: Play) -> Play { Play::Gate(name, Box::new(p)) }

/// A worker that does its task: its own file, then its report.
fn works(a: &Ask) -> Play {
    match a.results {
        0 => write(&format!("out/{}.md", a.who), &format!("{} was here\n", a.who)),
        _ => finish(&format!("Wrote out/{}.md.", a.who)),
    }
}

type Script = Box<dyn Fn(&Ask) -> Play + Send + Sync>;

struct Team {
    script: Script,
    asks: Mutex<Vec<Ask>>,
    open: tokio::sync::watch::Sender<HashSet<&'static str>>,
}

impl Team {
    fn ask(&self, req: &ChatRequest) -> Ask {
        let (mut said, mut last, mut results) = (String::new(), String::new(), 0);
        for c in req.turns.iter().flat_map(|t| t.content.iter().map(move |c| (t.role, c))) {
            match c {
                (Role::User, Content::Text { text }) => {
                    said.push_str(text);
                    said.push('\n');
                    last = text.clone();
                }
                (_, Content::ToolResult { .. }) => results += 1,
                _ => {}
            }
        }
        // Only a task message has these words in this form.
        let who = said.find("Task from @").and_then(|i| said[i..].split_once("task \"")).and_then(|(_, r)| r.split_once("\").")).map_or("boss", |(n, _)| n).to_string();
        let mut all = self.asks.lock().unwrap();
        let nth = all.iter().filter(|a| a.who == who).count();
        let a = Ask { who, nth, results, said, last };
        all.push(a.clone());
        a
    }

    /// How often a model was asked for this agent.
    fn asked(&self, who: &str) -> usize { self.asks.lock().unwrap().iter().filter(|a| a.who == who).count() }
    fn all_asks(&self) -> usize { self.asks.lock().unwrap().len() }
    /// The orchestrator's requests whose newest message is the report.
    fn woken_by_report(&self) -> usize {
        self.asks.lock().unwrap().iter().filter(|a| a.who == "boss" && a.last.contains(&format!("Workflow \"{FLOW}\" ("))).count()
    }
    fn open(&self, name: &'static str) { self.open.send_modify(|o| { o.insert(name); }); }
    fn is_open(&self, name: &str) -> bool { self.open.borrow().contains(name) }
}

struct Mock(Arc<Team>);

#[async_trait::async_trait]
impl ChatBackend for Mock {
    fn provider(&self) -> ProviderId { ProviderId::Custom("mock".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(mlc_llm::mock::mock_models(&self.provider())) }
    async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
        let ask = self.0.ask(&req);
        let nth = ask.nth;
        let mut play = (self.0.script)(&ask);
        let mut open = self.0.open.subscribe();
        let (tx, rx) = futures::channel::mpsc::unbounded();
        // The stream opens at once and the answer comes later, as with a real model.
        tokio::spawn(async move {
            while let Play::Gate(name, then) = play {
                if open.wait_for(|o| o.contains(name)).await.is_err() || tx.is_closed() {
                    return;
                }
                play = *then;
            }
            let send = |e| drop(tx.unbounded_send(e));
            match play {
                Play::Tool(name, args) => {
                    send(Ok(ChatEvent::ToolCall { call_id: format!("c{nth}-{name}"), name: name.into(), arguments: args.to_string() }));
                    send(Ok(ChatEvent::Done { stop: StopReason::ToolUse }));
                }
                Play::Say(t) => {
                    send(Ok(ChatEvent::TextDelta { text: t.into() }));
                    send(Ok(ChatEvent::Done { stop: StopReason::EndTurn }));
                }
                Play::Fail(t) => send(Err(LlmError::Other(t.into()))),
                Play::Limit(s) => send(Err(LlmError::RateLimited { message: "limit reached".into(), retry_after_ms: Some(s * 1000) })),
                Play::Hang => {
                    send(Ok(ChatEvent::TextDelta { text: "Working on it".into() }));
                    while !tx.is_closed() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
                Play::Gate(..) => unreachable!(),
            }
        });
        Ok(Box::pin(rx))
    }
}

/// An agent whose program takes its time to go away: until the test opens "gone".
struct Slow(Arc<Team>);

#[async_trait::async_trait]
impl AgentBackend for Slow {
    fn provider(&self) -> ProviderId { ProviderId::Custom("slow".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(mlc_llm::mock::mock_models(&self.provider())) }
    async fn start(&self, _: AgentSessionConfig) -> LlmResult<Box<dyn AgentSession>> { Ok(Box::new(Slow(self.0.clone()))) }
}

#[async_trait::async_trait]
impl AgentSession for Slow {
    async fn send(&self, _: String) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> { Ok(Box::pin(futures::stream::iter([Ok(AgentEvent::TextDelta { text: "ok".into() }), Ok(AgentEvent::TurnDone { error: None })]))) }
    async fn interrupt(&self) -> LlmResult<()> { Ok(()) }
    async fn shutdown(&self) -> LlmResult<()> {
        self.0.open.send_modify(|o| { o.insert("going"); });
        let _ = self.0.open.subscribe().wait_for(|o| o.contains("gone")).await;
        Ok(())
    }
}

// ───────────────────────────────── the project ─────────────────────────────────

fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcwff").tempdir().unwrap().keep();
        // SAFETY: set once, before the first daemon of this binary starts.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
        dir.canonicalize().unwrap()
    })
}

struct World {
    c: Client,
    daemon: DaemonHandle,
    team: Arc<Team>,
    cat: CategoryId,
    boss: AgentInfo,
    dir: PathBuf,
}

fn task(name: &str) -> TaskSpec {
    TaskSpec {
        name: name.into(),
        goal: format!("The part of {name} is written down in the project."),
        task: format!("Look at the part of the project that belongs to {name} and write what you find into out/{name}.md, one line for each thing, and touch no other file."),
        acceptance: format!("out/{name}.md exists and names the part of {name}."),
        ..Default::default()
    }
}

fn phases(names: &[&[&str]]) -> WorkflowSpec {
    let phases = names
        .iter()
        .enumerate()
        .map(|(i, p)| PhaseSpec { name: format!("p{}", i + 1), goal: format!("Every part of phase {} is written down.", i + 1), tasks: p.iter().map(|n| task(n)).collect(), ..Default::default() })
        .collect();
    WorkflowSpec { name: FLOW.into(), goal: "Every part of the project is written down.".into(), phases, on_failure: OnFailure::StopAll, review: Some(ReviewSpec { rounds: 0, ..Default::default() }), ..Default::default() }
}

impl World {
    async fn daemon(dir: &Path, team: &Arc<Team>) -> (DaemonHandle, Client) {
        let mut cfg = DaemonConfig::with_data_dir(dir.join("h"));
        cfg.extra_backends = vec![Backend::Chat(Arc::new(Mock(team.clone()))), Backend::Agent(Arc::new(Slow(team.clone())))];
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.claude_binary = Some(dir.join("no-claude-here"));
        let ms = Duration::from_millis;
        (cfg.swarm.ramp, cfg.swarm.apart, cfg.swarm.crashed, cfg.swarm.gather, cfg.swarm.owner_turn) = (ms(50), ms(20), ms(100), ms(300), ms(500));
        let daemon = Daemon::start(cfg).await.unwrap();
        let c = Client::connect(daemon.socket_path(), "workflow-failures").await.unwrap();
        (daemon, c)
    }

    /// mlcd stops as it does for an update, and starts again on the same data.
    async fn restart(self) -> World {
        let World { c, daemon, team, cat, boss, dir } = self;
        drop(c);
        daemon.shutdown().await;
        let (daemon, c) = Self::daemon(&dir, &team).await;
        World { c, daemon, team, cat, boss, dir }
    }

    async fn new(script: impl Fn(&Ask) -> Play + Send + Sync + 'static) -> World {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        // Short: a socket's path has at most 103 bytes.
        let dir = home().join(NEXT.fetch_add(1, Ordering::Relaxed).to_string());
        let project = dir.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("README.md"), "# demo\n").unwrap();
        let team = Arc::new(Team { script: Box::new(script), asks: Mutex::default(), open: tokio::sync::watch::Sender::new(HashSet::new()) });
        let (daemon, c) = Self::daemon(&dir, &team).await;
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
        World { c, daemon, team, cat: cat.id, boss, dir }
    }

    async fn call(&self, req: Request) -> Response { self.c.call(req).await.unwrap_or_else(|e| panic!("{e}")) }

    async fn start(&self, spec: WorkflowSpec) -> WorkflowId {
        match self.call(Request::StartWorkflow { category: self.cat, spec, owner: Some(self.boss.id) }).await {
            Response::Workflow(w) => w.id,
            other => panic!("{other:?}"),
        }
    }

    async fn flow(&self) -> WorkflowStatus {
        match self.call(Request::ListWorkflows { category: None }).await {
            Response::Workflows(l) => l.into_iter().next().expect("a workflow"),
            other => panic!("{other:?}"),
        }
    }

    async fn agents(&self) -> Vec<AgentInfo> {
        match self.call(Request::ListAgents { category: Some(self.cat) }).await {
            Response::Agents(a) => a,
            other => panic!("{other:?}"),
        }
    }

    async fn workers(&self) -> Vec<AgentInfo> { self.agents().await.into_iter().filter(|a| a.meta.workflow.is_some()).collect() }

    /// The agent of a task, the last one when it had two.
    async fn worker(&self, task: &str) -> Option<AgentInfo> { self.workers().await.into_iter().filter(|a| a.meta.workflow.as_ref().is_some_and(|w| w.task == task)).max_by_key(|a| a.created_ms) }

    async fn history(&self, room: Room) -> Vec<Message> {
        match self.call(Request::History { room, before: None, limit: 200 }).await {
            Response::Messages(m) => m,
            other => panic!("{other:?}"),
        }
    }

    async fn reports(&self) -> Vec<String> {
        self.history(self.boss.room).await.iter().filter(|m| m.author == Author::System).map(|m| m.text()).filter(|t| t.starts_with(&format!("Workflow \"{FLOW}\""))).collect()
    }

    async fn merges(&self) -> Vec<PendingMerge> {
        match self.call(Request::PendingMerges { category: self.cat }).await {
            Response::PendingMerges(m) => m,
            other => panic!("{other:?}"),
        }
    }

    /// The files a branch has besides the ones of the project's start.
    async fn files(&self, branch: &str) -> BTreeSet<String> {
        let Response::Log(log) = self.call(Request::Log { category: self.cat, branch: Some(branch.into()), limit: 200 }).await else { panic!() };
        let mut all = BTreeSet::new();
        for c in log {
            let Response::Diff(d) = self.call(Request::Diff { category: self.cat, changeset: c.id }).await else { panic!() };
            all.extend(d.into_iter().map(|f| f.path).filter(|p| p.starts_with("out/")));
        }
        all
    }

    async fn state(&self, task: &str) -> TaskState { self.flow().await.phases.into_iter().flat_map(|p| p.tasks).find(|t| t.name == task).expect("a task").state }

    async fn say(&self, room: Room, text: &str) { self.call(Request::PostMessage { room, text: text.into(), attachments: vec![] }).await; }

    async fn off(&self, id: AgentId) { self.call(Request::AgentOff { agent: AgentRef::Id { id }, confirm_busy: true }).await; }

    /// Cancel the turn that runs in this agent's room, as the stop button does.
    async fn stop_turn(&self, a: &AgentInfo) {
        let m = self.history(a.room).await.into_iter().rev().find(|m| m.author == Author::Agent(a.id) && m.status == MessageStatus::Streaming).expect("a running turn");
        self.call(Request::CancelMessage { id: m.id }).await;
    }

    async fn dump(&self) -> String {
        let mut out = format!("{:#?}\nreports: {:#?}\n", self.flow().await, self.reports().await);
        for a in self.agents().await {
            out.push_str(&format!("@{} {:?} on {}\n", a.spec.name, a.state, a.branch));
        }
        for a in self.team.asks.lock().unwrap().iter() {
            out.push_str(&format!("  asked {} #{} ({} results): {:.90?}\n", a.who, a.nth, a.results, a.last));
        }
        out
    }

    async fn until(&self, what: &str, f: impl AsyncFn(&World) -> bool) {
        let started = Instant::now();
        while !f(self).await {
            assert!(started.elapsed() < WAIT, "never happened: {what}\n{}", self.dump().await);
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn asked(&self, who: &str, times: usize) { self.until(&format!("{who} asked {times} times"), async |w| w.team.asked(who) >= times).await }

    /// The end every workflow must have: finished, one report, the orchestrator woken by it once, every worker off,
    /// nobody waited for, and no model asked any more.
    async fn ends(&self, state: WorkflowState) -> String {
        self.until("the workflow ends and its report is answered", async |w| w.flow().await.state.is_finished() && w.team.woken_by_report() > 0 && w.idle(w.boss.id).await).await;
        self.settled(state).await
    }

    async fn idle(&self, id: AgentId) -> bool { self.agents().await.iter().find(|a| a.id == id).is_none_or(|a| a.state.lifecycle() != lifecycle::Lifecycle::Busy) }

    async fn settled(&self, state: WorkflowState) -> String {
        let before = self.team.all_asks();
        tokio::time::sleep(QUIET).await;
        let d = self.dump().await;
        assert_eq!(self.team.all_asks(), before, "a model was asked after the end\n{d}");
        let w = self.flow().await;
        assert_eq!(w.state, state, "{d}");
        assert!(w.waiting.is_none(), "it still waits\n{d}");
        assert!(w.phases.iter().flat_map(|p| &p.tasks).all(|t| t.state.is_finished()), "a task is still open\n{d}");
        let on: Vec<String> = self.workers().await.into_iter().filter(|a| a.state.lifecycle() != lifecycle::Lifecycle::Offline).map(|a| a.spec.name).collect();
        assert!(on.is_empty(), "workers still on: {on:?}\n{d}");
        let r = self.reports().await;
        assert_eq!(r.len(), 1, "one report\n{d}");
        assert_eq!(self.team.woken_by_report(), 1, "the orchestrator is woken by it once\n{d}");
        assert!(!self.history(self.boss.room).await.iter().any(|m| m.text().contains("your helper")), "a worker reported on its own\n{d}");
        r.into_iter().next().unwrap()
    }
}

fn set(names: &[&str]) -> BTreeSet<String> { names.iter().map(|n| format!("out/{n}.md")).collect() }

macro_rules! world_test {
    ($(#[$m:meta])* $name:ident, $script:expr, |$w:ident| $body:block) => {
        $(#[$m])*
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn $name() {
            let $w = World::new($script).await;
            $body
            $w.daemon.shutdown().await;
        }
    };
}

fn boss(_: &Ask) -> Play { Play::Say("Understood.") }

// ───────────────────────────────── workers that go wrong ─────────────────────────────────

world_test!(a_worker_that_errors_is_brought_back_once_and_finishes, |a| match (a.who.as_str(), a.nth) {
    ("boss", _) => boss(a),
    ("bad", 1) => Play::Fail("the key was refused"),
    // Its first step was done before the error: back online it goes on from there.
    ("bad", 2) => finish(if a.said.contains("Task from @boss") { "Wrote out/bad.md after an error." } else { "FAILED: I do not know my task." }),
    _ => works(a),
}, |w| {
    w.start(phases(&[&["good", "bad"]])).await;
    let r = w.ends(WorkflowState::Done).await;
    assert!(r.contains("is done: 2 of 2 tasks done"), "{r}");
    assert_eq!((w.team.asked("good"), w.team.asked("bad"), w.workers().await.len()), (2, 3, 2), "{}", w.dump().await);
    assert_eq!(w.files(&w.boss.branch).await, set(&["good", "bad"]));
});

// The owner's message brings a failed agent back, and so does its workflow: it comes back once, hears him, and its task
// stays its own.
world_test!(a_worker_in_error_that_the_owner_writes_to_is_still_the_workflows, |a| match (a.who.as_str(), a.nth) {
    ("boss", _) => boss(a),
    ("bad", 1) => Play::Fail("the key was refused"),
    ("bad", _) if a.said.contains("The key is right now.") => finish(if a.said.contains("Task from @boss") { "Wrote out/bad.md, as he said." } else { "FAILED: I do not know my task." }),
    ("bad", 0) => works(a),
    ("bad", _) => Play::Say("I look at it again."),
    _ => works(a),
}, |w| {
    w.start(phases(&[&["good", "bad"]])).await;
    w.until("it is in error", async |w| w.worker("bad").await.is_some_and(|a| matches!(a.state, AgentState::Failed { .. }))).await;
    w.say(w.worker("bad").await.unwrap().room, "The key is right now. Go on.").await;
    let r = w.ends(WorkflowState::Done).await;
    assert!(r.contains("Wrote out/bad.md, as he said."), "{r}");
    assert_eq!((w.workers().await.len(), w.flow().await.task("bad").unwrap().tried.len()), (2, 0), "{}", w.dump().await);
    assert_eq!(w.files(&w.boss.branch).await, set(&["good", "bad"]));
});

// While mlcd is about to bring an agent back after an error, the owner wants another one for its task. That bringing back
// fails then is about the old one: the new one starts, and nobody is asked again.
world_test!(a_retry_while_a_crashed_agent_is_brought_back_is_not_lost, |a| match a.who.as_str() {
    "boss" => boss(a),
    "bad" if a.nth == 0 => gate("fail", Play::Fail("the key was refused")),
    _ => works(a),
}, |w| {
    let spec = AgentSpec { name: "slow".into(), provider: ProviderId::Custom("slow".into()), model: "mock-vision".into(), system_prompt: None, permission_mode: PermissionMode::FullAuto, reasoning_effort: None, tuning: Default::default() };
    let Response::Agent(slow) = w.call(Request::SpawnAgent { category: w.cat, spec, placement: AgentPlacement::NewChannel, initial_prompt: Some("hello".into()) }).await else { panic!() };
    w.until("the slow one has answered", async |w| w.history(slow.room).await.iter().any(|m| m.author == Author::Agent(slow.id) && m.status == MessageStatus::Complete)).await;
    let id = w.start(WorkflowSpec { on_failure: OnFailure::Ask, ..phases(&[&["bad"]]) }).await;
    w.asked("bad", 1).await;
    // Nobody is turned on or off before it has gone.
    let (c, dir) = (Client::connect(w.daemon.socket_path(), "off").await.unwrap(), w.worker("bad").await.unwrap().workdir);
    let off = tokio::spawn(async move { c.call(Request::AgentOff { agent: AgentRef::Id { id: slow.id }, confirm_busy: true }).await });
    w.until("it goes away", async |w| w.team.is_open("going")).await;
    w.team.open("fail");
    w.until("it has failed", async |w| w.worker("bad").await.is_some_and(|a| a.state.lifecycle() == lifecycle::Lifecycle::Error)).await;
    // Its copy cannot be opened again.
    std::fs::rename(&dir, dir.with_extension("away")).unwrap();
    std::fs::write(&dir, "not a folder").unwrap();
    // Longer than an error stands before the agent is brought back.
    tokio::time::sleep(Duration::from_millis(600)).await;
    let decide = WorkflowAction::Decide { tasks: vec![TaskDecision { task: "bad".into(), act: Act::Retry, note: String::new(), effort: None }] };
    w.call(Request::SteerWorkflow { id, action: decide }).await;
    w.team.open("gone");
    off.await.unwrap().unwrap();
    w.ends(WorkflowState::Done).await;
    let f = w.flow().await;
    assert_eq!((f.task("bad").unwrap().tried.len(), w.workers().await.len()), (1, 2), "{}", w.dump().await);
    assert_eq!(w.files(&w.boss.branch).await, set(&["bad"]));
});

// The agent that is replaced cannot be turned off: the card says whom the next one waits for and why, and it starts as
// soon as that works.
world_test!(who_waits_for_a_replaced_agent_that_stays_on_is_said, |a| match a.who.as_str() {
    "boss" => boss(a),
    "bad" if a.nth < 2 => gate("fail", Play::Fail("the key was refused")),
    _ => works(a),
}, |w| {
    w.start(phases(&[&["bad"]])).await;
    w.asked("bad", 1).await;
    let db = rusqlite::Connection::open(w.dir.join("h").join("malachite.db")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let id = w.worker("bad").await.unwrap().id;
    db.execute_batch(&format!("CREATE TRIGGER stays BEFORE UPDATE ON agents WHEN OLD.id = '{id}' AND NEW.info LIKE '%\"stopped\"%' BEGIN SELECT RAISE(ABORT, 'the disk says no'); END;")).unwrap();
    w.team.open("fail");
    w.until("it says for whom it waits", async |w| w.flow().await.waiting.is_some_and(|x| x.text.contains("@bad ") && x.text.contains("the disk says no"))).await;
    assert_eq!(w.workers().await.len(), 1, "{}", w.dump().await);
    db.execute_batch("DROP TRIGGER stays;").unwrap();
    w.ends(WorkflowState::Done).await;
    assert_eq!(w.files(&w.boss.branch).await, set(&["bad"]));
});

world_test!(a_worker_that_errors_twice_ends_the_workflow, |a| match a.who.as_str() {
    "boss" => boss(a),
    "bad" if a.nth == 0 => write("out/half.md", "half\n"),
    "bad" => gate("fail", Play::Fail("the key was refused")),
    "slow" if a.results == 1 => Play::Hang,
    _ => works(a),
}, |w| {
    w.start(phases(&[&["good", "bad", "slow"], &["later"]])).await;
    w.until("good is done, slow hangs", async |w| matches!(w.state("good").await, TaskState::Done { .. }) && w.team.asked("slow") == 2).await;
    w.team.open("fail");
    let r = w.ends(WorkflowState::Failed).await;
    assert!(r.contains("failed in phase 1 \"p1\": 1 of 4 tasks"), "{r}");
    assert!(r.contains("- bad (@bad-2; 2nd agent) FAILED: the key was refused") && r.contains("- slow (@slow): stopped"), "{r}");
    assert!(r.contains(&w.worker("bad").await.unwrap().branch) && !r.contains(&w.worker("good").await.unwrap().branch), "{r}");
    // Once for the file, once for the error, once after it was brought back; a second agent twice. Then it is given up.
    assert_eq!((w.team.asked("bad"), w.team.asked("slow"), w.team.asked("later"), w.workers().await.len()), (5, 2, 0, 4), "{}", w.dump().await);
    // What was finished is on the branch, what was not is not.
    assert_eq!(w.files(&w.boss.branch).await, set(&["good"]));
});

world_test!(on_continue_the_next_phase_runs_and_is_told_what_failed, |a| match a.who.as_str() {
    "boss" => boss(a),
    "bad" => Play::Fail("the key was refused"),
    "later" if a.results == 1 => finish(if a.said.contains("FAILED: the key was refused") && a.said.contains("Wrote out/good.md.") { "Knew what failed." } else { "FAILED: was not told." }),
    _ => works(a),
}, |w| {
    w.start(WorkflowSpec { on_failure: OnFailure::Continue, ..phases(&[&["bad", "good"], &["later"]]) }).await;
    let r = w.ends(WorkflowState::Done).await;
    assert!(r.contains("2 of 3 tasks done") && r.contains("- bad (@bad") && r.contains("Knew what failed."), "{r}");
    assert_eq!((w.team.asked("bad"), w.workers().await.len()), (4, 4), "{}", w.dump().await);
    assert_eq!(w.files(&w.boss.branch).await, set(&["good", "later"]));
});

// `continue` can only end Done when every phase has something done (§4.3). With nothing done the workflow has failed
// for certain and the next phase has nothing to build on, so its workers are not paid for.
world_test!(on_continue_a_phase_that_failed_whole_is_the_end, |a| match a.who.as_str() {
    "boss" => boss(a),
    "bad" | "worse" => finish("FAILED: there is no such part."),
    _ => works(a),
}, |w| {
    w.start(WorkflowSpec { on_failure: OnFailure::Continue, ..phases(&[&["bad", "worse"], &["later", "last"]]) }).await;
    let r = w.ends(WorkflowState::Failed).await;
    assert!(r.contains("failed in phase 1 \"p1\": 0 of 4 tasks"), "{r}");
    assert_eq!((w.team.asked("later"), w.team.asked("last"), w.workers().await.len()), (0, 0, 2), "{}", w.dump().await);
});

world_test!(a_worker_that_never_reports_is_told_twice_and_then_fails, |a| match a.who.as_str() {
    "boss" => boss(a),
    "mute" if a.nth == 0 => write("out/mute.md", "half\n"),
    "mute" => Play::Say("I think that is all."),
    _ => works(a),
}, |w| {
    w.start(phases(&[&["mute"], &["later"]])).await;
    let r = w.ends(WorkflowState::Failed).await;
    assert!(r.contains("- mute (@mute-2; 2nd agent) FAILED: no report, also after 2 reminders") && r.contains("I think that is all."), "{r}");
    // The file, the end of the first turn, "go on" and one answer to each of the two reminders; the second agent got no
    // further, so its first turn and two reminders.
    assert_eq!((w.team.asked("mute"), w.team.asked("later")), (5 + 3, 0), "{}", w.dump().await);
    // What it wrote is on its own branch, which the report names, and not on the orchestrator's.
    let mute = w.worker("mute").await.unwrap();
    assert!(r.contains(&mute.branch), "{r}");
    assert_eq!((w.files(&mute.branch).await, w.files(&w.boss.branch).await), (set(&["mute"]), set(&[])));
});

world_test!(a_reminder_is_enough_for_a_worker_that_forgot_to_report, |a| match a.who.as_str() {
    "boss" => boss(a),
    "forgot" if a.nth == 1 => Play::Say("All written."),
    _ => works(a),
}, |w| {
    w.start(phases(&[&["forgot"]])).await;
    let r = w.ends(WorkflowState::Done).await;
    assert!(r.contains("1 of 1 tasks") && w.team.asked("forgot") == 3, "{r}\n{}", w.dump().await);
    assert_eq!(w.files(&w.boss.branch).await, set(&["forgot"]));
});

// ───────────────────────────────── the owner and a worker ─────────────────────────────────

/// Three workers: one done, one the owner acts on, one that hangs with a file written; then a phase that never runs.
fn crew(a: &Ask) -> Play {
    match a.who.as_str() {
        "boss" => boss(a),
        "hit" | "slow" if a.results == 1 => Play::Hang,
        _ => works(a),
    }
}

impl World {
    /// One phase of `n` workers, `w0` ....
    async fn swarm(&self, n: usize) -> WorkflowId {
        let names: Vec<String> = (0..n).map(|i| format!("w{i}")).collect();
        self.start(phases(&[&names.iter().map(String::as_str).collect::<Vec<_>>()])).await
    }

    async fn crew(&self) -> AgentInfo {
        self.start(phases(&[&["good", "hit", "slow"], &["later"]])).await;
        self.until("good is done, the others hang", async |w| matches!(w.state("good").await, TaskState::Done { .. }) && w.team.asked("hit") == 2 && w.team.asked("slow") == 2).await;
        self.worker("hit").await.unwrap()
    }

    /// The owner's own click ends no swarm, whatever the plan says of failures: that task waits for him, the others go on.
    async fn waits_for_the_owner(&self, task: &str, why: &str) {
        let ask = async |w: &World| w.flow().await.task(task).and_then(|t| t.ask.clone());
        self.until("the task waits for the owner", async |w| ask(w).await.is_some()).await;
        let (a, before) = (ask(self).await.unwrap(), self.team.asked(task));
        assert!(a.owner && a.fault == TaskFault::Stopped && a.why.contains(why), "{a:?}");
        tokio::time::sleep(QUIET).await;
        let d = self.dump().await;
        assert_eq!((self.flow().await.state, self.team.asked(task), self.reports().await.len()), (WorkflowState::Running, before, 0), "{d}");
    }

    async fn crew_failed(&self, why: &str) {
        self.waits_for_the_owner("hit", why).await;
        assert!(self.state("slow").await == TaskState::Running && self.worker("slow").await.unwrap().state.lifecycle() == lifecycle::Lifecycle::Busy, "{}", self.dump().await);
        let id = self.flow().await.id;
        self.call(Request::CancelWorkflow { id }).await;
        self.ends(WorkflowState::Cancelled).await;
        assert_eq!((self.team.asked("hit"), self.team.asked("slow"), self.team.asked("later")), (2, 2, 0), "{}", self.dump().await);
        assert_eq!(self.files(&self.boss.branch).await, set(&["good"]));
    }
}

world_test!(a_worker_the_owner_stopped_waits_for_him, crew, |w| {
    let hit = w.crew().await;
    w.stop_turn(&hit).await;
    w.crew_failed("was stopped by the owner").await;
});

// Stopped before it said a word: the same, and not a reminder that sets it going again.
world_test!(a_worker_stopped_before_its_first_word_waits_for_the_owner, |a| match a.who.as_str() {
    "hit" => gate("never", Play::Hang),
    _ => crew(a),
}, |w| {
    w.start(phases(&[&["good", "hit"]])).await;
    w.until("good is done, hit was asked", async |w| matches!(w.state("good").await, TaskState::Done { .. }) && w.team.asked("hit") == 1).await;
    w.stop_turn(&w.worker("hit").await.unwrap()).await;
    w.waits_for_the_owner("hit", "was stopped by the owner").await;
    assert_eq!(w.team.asked("hit"), 1);
});

world_test!(a_worker_the_owner_turned_off_waits_for_him, crew, |w| {
    let hit = w.crew().await;
    w.off(hit.id).await;
    w.crew_failed("was turned off before it finished").await;
});

world_test!(a_worker_the_owner_let_go_waits_for_him, crew, |w| {
    let hit = w.crew().await;
    w.call(Request::FireAgent { agent: hit.id, reason: Some("it went in circles".into()) }).await;
    w.crew_failed("was let go: it went in circles").await;
});

world_test!(a_worker_the_owner_removed_waits_for_him, crew, |w| {
    let hit = w.crew().await;
    w.call(Request::RemoveAgent { id: hit.id }).await;
    w.crew_failed("was removed before it finished").await;
    // Removing it saved what it had written.
    assert_eq!(w.files(&hit.branch).await, set(&["hit"]));
});

world_test!(a_worker_removed_after_it_finished_is_still_merged, |a| match a.who.as_str() {
    "boss" => boss(a),
    "slow" if a.results == 1 => gate("slow", works(a)),
    _ => works(a),
}, |w| {
    w.start(phases(&[&["good", "slow"]])).await;
    w.until("good is done and off", async |w| matches!(w.state("good").await, TaskState::Done { .. }) && w.worker("good").await.is_some_and(|a| a.state == AgentState::Stopped)).await;
    w.call(Request::RemoveAgent { id: w.worker("good").await.unwrap().id }).await;
    w.team.open("slow");
    let r = w.ends(WorkflowState::Done).await;
    assert!(r.contains("2 of 2 tasks"), "{r}");
    assert_eq!(w.files(&w.boss.branch).await, set(&["good", "slow"]));
});

// The owner writes to a worker while it works: it answers after its report, and is off again after that. A worker left
// on would hold one of the project's places for agents (`agents.spawn.max_live`) for good.
world_test!(a_worker_the_owner_also_wrote_to_is_off_at_the_end, |a| match a.who.as_str() {
    "boss" => boss(a),
    "chatty" if a.last.contains("by the way") => gate("answer", Play::Say("Yes, it is done.")),
    "chatty" if a.results == 1 => gate("go", works(a)),
    _ => works(a),
}, |w| {
    w.start(phases(&[&["chatty"]])).await;
    w.asked("chatty", 2).await;
    w.say(w.worker("chatty").await.unwrap().room, "by the way, did you see the readme?").await;
    w.team.open("go");
    w.until("the workflow has ended", async |w| !w.reports().await.is_empty()).await;
    w.team.open("answer");
    w.asked("chatty", 3).await;
    let room = w.worker("chatty").await.unwrap().room;
    tokio::time::sleep(QUIET).await;
    // Turned off in the middle of its answer, the owner would wait for it for ever.
    assert!(w.history(room).await.iter().any(|m| m.text().contains("Yes, it is done.")), "the owner got no answer\n{}", w.dump().await);
    w.ends(WorkflowState::Done).await;
    assert_eq!(w.files(&w.boss.branch).await, set(&["chatty"]));
});

// The owner asks a worker for one thing more while it works: it does that after its report. Either that is merged too,
// or the report says it is not; "Everything is on your branch" would be untrue.
world_test!(what_the_owner_also_asked_a_worker_for_is_not_passed_over, |a| match a.who.as_str() {
    "boss" => boss(a),
    "chatty" if a.last.contains("also write") && a.results == 2 => gate("extra", write("out/extra.md", "extra\n")),
    "chatty" if a.last.contains("also write") => Play::Say("Written."),
    "chatty" if a.results == 1 => gate("go", works(a)),
    _ => works(a),
}, |w| {
    w.start(phases(&[&["chatty"]])).await;
    w.asked("chatty", 2).await;
    let chatty = w.worker("chatty").await.unwrap();
    w.say(chatty.room, "Please also write out/extra.md.").await;
    w.team.open("go");
    w.asked("chatty", 3).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    w.team.open("extra");
    w.until("the extra file is committed", async |w| w.files(&chatty.branch).await.contains("out/extra.md")).await;
    w.until("the workflow has ended", async |w| !w.reports().await.is_empty()).await;
    tokio::time::sleep(QUIET).await;
    let r = w.reports().await.remove(0);
    assert!(w.files(&w.boss.branch).await.contains("out/extra.md") || r.contains(&chatty.branch), "{r}");
});

// The same while another phase follows: what the worker did besides its task is merged at the next barrier, and the
// phase in between is not held up by it.
world_test!(what_the_owner_also_asked_a_worker_for_is_merged_at_the_next_barrier, |a| match a.who.as_str() {
    "boss" => boss(a),
    "chatty" if a.last.contains("also write") && a.results == 2 => gate("extra", write("out/extra.md", "extra\n")),
    "chatty" if a.last.contains("also write") => Play::Say("Written."),
    "chatty" if a.results == 1 => gate("go", works(a)),
    "later" if a.results == 1 => gate("later", works(a)),
    _ => works(a),
}, |w| {
    w.start(phases(&[&["chatty"], &["later"]])).await;
    w.asked("chatty", 2).await;
    let chatty = w.worker("chatty").await.unwrap();
    w.say(chatty.room, "Please also write out/extra.md.").await;
    w.team.open("go");
    // The second phase runs although the first one's worker is still at it.
    w.asked("later", 2).await;
    assert_eq!(w.team.asked("chatty"), 3, "{}", w.dump().await);
    w.team.open("extra");
    w.until("the extra file is committed", async |w| w.files(&chatty.branch).await.contains("out/extra.md")).await;
    w.until("it is off again", async |w| w.worker("chatty").await.unwrap().state == AgentState::Stopped).await;
    w.team.open("later");
    let r = w.ends(WorkflowState::Done).await;
    assert_eq!(w.files(&w.boss.branch).await, set(&["chatty", "extra", "later"]));
    assert!(!r.contains(&chatty.branch), "{r}");
});

// Agents save their work with finish_task: until then everything a worker did is uncommitted. Stopping a swarm must not
// leave an hour of its work only in working copies nobody looks at: it is on the branches the report names.
world_test!(the_unfinished_work_of_cancelled_workers_is_on_their_branches, crew, |w| {
    let hit = w.crew().await;
    let id = w.flow().await.id;
    w.call(Request::CancelWorkflow { id }).await;
    let r = w.ends(WorkflowState::Cancelled).await;
    assert!(r.contains(&hit.branch), "{r}");
    assert!(hit.workdir.join("out/hit.md").exists(), "its working copy lost the file");
    assert_eq!(w.files(&hit.branch).await, set(&["hit"]), "written, but not on its branch\n{r}");
});

// ───────────────────────────────── cancelling ─────────────────────────────────

world_test!(cancel_while_tasks_are_queued_and_running, |a| match a.who.as_str() {
    "boss" => boss(a),
    _ if a.results == 1 => Play::Hang,
    _ => works(a),
}, |w| {
    let id = w.start(WorkflowSpec { max_parallel: Some(2), ..phases(&[&["a1", "a2", "a3", "a4"], &["later"]]) }).await;
    w.asked("a1", 2).await;
    w.asked("a2", 2).await;
    w.call(Request::CancelWorkflow { id: id.clone() }).await;
    // Pressed twice: a second report must not come of it.
    let _ = w.c.call(Request::CancelWorkflow { id: id.clone() }).await;
    let r = w.ends(WorkflowState::Cancelled).await;
    assert!(r.contains("was cancelled by the owner: 0 of 5 tasks"), "{r}");
    assert_eq!((w.workers().await.len(), w.team.asked("a1"), w.team.asked("a2"), w.team.asked("a3")), (2, 2, 2, 0), "{}", w.dump().await);
    assert_eq!(w.files(&w.boss.branch).await, set(&[]));
    let e = w.c.call(Request::CancelWorkflow { id }).await.unwrap_err();
    assert!(e.to_string().contains("already ended"), "{e}");
});

// While workers are being made, handed their task and starting: none is left behind, whatever the moment.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_right_after_the_start() {
    let after = async |ms: u64| {
        let w = World::new(|a| if a.who == "boss" { boss(a) } else { gate("never", works(a)) }).await;
        let id = w.start(phases(&[&["a1", "a2", "a3"], &["later"]])).await;
        tokio::time::sleep(Duration::from_millis(ms)).await;
        w.call(Request::CancelWorkflow { id }).await;
        let r = w.ends(WorkflowState::Cancelled).await;
        assert!(r.contains("was cancelled by the owner: 0 of 4 tasks"), "after {ms} ms: {r}");
        assert_eq!(w.files(&w.boss.branch).await, set(&[]));
        assert!(w.workers().await.len() <= 3 && w.team.asked("later") == 0, "after {ms} ms: {}", w.dump().await);
        w.daemon.shutdown().await;
    };
    futures::future::join_all([0, 5, 15, 30, 50, 80, 120].map(after)).await;
}

world_test!(cancel_while_a_worker_runs_a_command, |a| match a.who.as_str() {
    "boss" => boss(a),
    _ => Play::Tool("bash", json!({"command": "sleep 3; echo late > late.txt; sleep 30"})),
}, |w| {
    let id = w.start(phases(&[&["runs"]])).await;
    w.until("the command runs", async |w| w.worker("runs").await.is_some_and(|a| matches!(a.state, AgentState::RunningTool { .. }))).await;
    let started = Instant::now();
    w.call(Request::CancelWorkflow { id }).await;
    w.until("it has ended", async |w| w.flow().await.state.is_finished()).await;
    assert!(started.elapsed() < Duration::from_secs(3), "it took {:?}", started.elapsed());
    w.ends(WorkflowState::Cancelled).await;
    assert!(!w.worker("runs").await.unwrap().workdir.join("late.txt").exists(), "the command went on");
    assert_eq!(w.team.asked("runs"), 1);
});

// Whichever wins, the report, the state and the branches say the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_just_as_the_last_worker_finishes() {
    let race = async |after_ms: u64| {
        let w = World::new(|a| match a.who.as_str() {
            "boss" => boss(a),
            _ if a.results == 1 => gate("go", works(a)),
            _ => works(a),
        })
        .await;
        let id = w.start(phases(&[&["a1", "a2"]])).await;
        w.asked("a1", 2).await;
        w.asked("a2", 2).await;
        w.team.open("go");
        tokio::time::sleep(Duration::from_millis(after_ms)).await;
        let cancelled = w.c.call(Request::CancelWorkflow { id }).await.is_ok();
        let r = w.ends(if cancelled { WorkflowState::Cancelled } else { WorkflowState::Done }).await;
        let on_boss = w.files(&w.boss.branch).await;
        for a in w.workers().await {
            let file = format!("out/{}.md", a.spec.name);
            assert_eq!(on_boss.contains(&file), !r.contains(&a.branch), "after {after_ms} ms the report is wrong about {}: {on_boss:?}\n{r}", a.spec.name);
            if r.contains(&format!("Wrote {file}.")) {
                assert!(w.files(&a.branch).await.contains(&file), "after {after_ms} ms {} is reported done without its work\n{r}", a.spec.name);
            }
        }
        w.daemon.shutdown().await;
        cancelled
    };
    let won = futures::future::join_all([0, 10, 25, 40, 60, 90, 130, 200, 400].map(race)).await;
    assert!(won.contains(&true) && won.contains(&false), "one side always won, so nothing was raced: {won:?}");
}

world_test!(a_full_swarm_stops_at_once, |a| match a.who.as_str() {
    "boss" => boss(a),
    _ if a.results == 1 => Play::Hang,
    _ => works(a),
}, |w| {
    w.call(Request::SetSetting { key: lifecycle::MAX_ONLINE_SETTING.into(), value: json!(32) }).await;
    w.call(Request::SetSetting { key: tuning::settings::PRAGMA_MAX_PARALLEL.into(), value: json!(8) }).await;
    let id = w.swarm(16).await;
    w.until("eight hang", async |w| w.team.all_asks() == 16).await;
    let started = Instant::now();
    w.call(Request::CancelWorkflow { id }).await;
    w.until("it has ended", async |w| w.flow().await.state.is_finished()).await;
    assert!(started.elapsed() < Duration::from_secs(5), "it took {:?}", started.elapsed());
    let r = w.ends(WorkflowState::Cancelled).await;
    // Eight at once is the setting; the other eight were never made.
    assert_eq!((w.workers().await.len(), r.lines().filter(|l| l.starts_with("- w") && l.ends_with(": stopped")).count()), (8, 16), "{r}");
});

// "Up to {n} run at once", says the prompt, the setting and the workflow's status, whatever `agents.max_online` says.
world_test!(as_many_workers_run_at_once_as_the_defaults_say, |a| match a.who.as_str() {
    "boss" => boss(a),
    _ if a.results == 1 => Play::Hang,
    _ => works(a),
}, |w| {
    let at_once = usize::from(pragma::DEFAULT_MAX_PARALLEL);
    w.swarm(at_once + 2).await;
    w.asked(&format!("w{}", at_once - 1), 2).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let f = w.flow().await;
    let running = f.phases[0].tasks.iter().filter(|t| t.state == TaskState::Running).count();
    assert_eq!((running, f.max_parallel, &f.pace), (at_once, Some(at_once as u8), &None), "{:?} {:?}", f.waiting, f.notes);
});

world_test!(cancel_by_the_orchestrator_itself, crew, |w| {
    w.crew().await;
    let id = w.flow().await.id;
    let out = w.call(Request::InvokeTool { agent: w.boss.id, name: "cancel_workflow".into(), input: json!({"id": id}) }).await;
    assert!(matches!(&out, Response::ToolOutput(o) if !o.is_error), "{out:?}");
    let r = w.ends(WorkflowState::Cancelled).await;
    assert!(r.contains("was cancelled by you"), "{r}");
});

/// The one worker of phase one is at its provider's limit for an hour.
fn limited(a: &Ask) -> Play {
    match a.who.as_str() {
        "boss" => boss(a),
        "held" if a.results == 1 => Play::Limit(3600),
        _ => works(a),
    }
}

world_test!(cancel_while_a_worker_waits_for_its_limit, limited, |w| {
    let id = w.start(WorkflowSpec { max_parallel: Some(1), ..phases(&[&["held", "a2"]]) }).await;
    w.until("it waits for the limit", async |w| w.flow().await.waiting.is_some_and(|x| x.kind == WaitKind::Limit)).await;
    w.call(Request::CancelWorkflow { id }).await;
    w.until("the report is there", async |w| !w.reports().await.is_empty()).await;
    tokio::time::sleep(QUIET).await;
    let (f, r, d) = (w.flow().await, w.reports().await, w.dump().await);
    assert_eq!((f.state, f.waiting, r.len()), (WorkflowState::Cancelled, None, 1), "{d}");
    assert!(r[0].contains("- held (@held): stopped"), "{r:?}");
    assert!(w.workers().await.iter().all(|a| a.state == AgentState::Stopped), "{d}");
    // The orchestrator is on the same account: it reads the report after the reset. Nobody asked the provider again.
    assert_eq!((w.team.all_asks(), w.team.asked("held")), (2, 2), "{d}");
});

// It "goes on by itself" is not true for a worker the owner turned off: that task waits for him now, not for the hour.
world_test!(a_worker_turned_off_while_it_waits_for_its_limit_waits_for_him, limited, |w| {
    w.start(phases(&[&["held"], &["later"]])).await;
    w.until("it waits for the limit", async |w| w.flow().await.waiting.is_some_and(|x| x.kind == WaitKind::Limit)).await;
    w.off(w.worker("held").await.unwrap().id).await;
    w.waits_for_the_owner("held", "was turned off before it finished").await;
    w.until("it says for whom it waits", async |w| w.flow().await.waiting.is_some_and(|x| x.kind == WaitKind::Owner)).await;
});

// Every open question is closed, and closing it does not send the worker on to one more paid request. A race, so ten
// projects at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_while_workers_wait_for_permission() {
    let once = async |_: usize| {
        let w = World::new(|a| match a.who.as_str() {
            "boss" => boss(a),
            _ if a.results == 0 => Play::Tool("bash", json!({"command": "frobnicate-xyz --now"})),
            _ => works(a),
        })
        .await;
        w.call(Request::SetPermissionMode { agent: w.boss.id, mode: PermissionMode::WorkspaceWrite }).await;
        let id = w.swarm(3).await;
        w.until("all wait for the owner", async |w| w.workers().await.iter().filter(|a| matches!(a.state, AgentState::AwaitingPermission { .. })).count() == 3).await;
        w.until("it says so", async |w| w.flow().await.waiting.is_some_and(|x| x.kind == WaitKind::Owner)).await;
        w.call(Request::CancelWorkflow { id }).await;
        w.ends(WorkflowState::Cancelled).await;
        let Response::Permissions(left) = w.call(Request::ListPermissions { category: Some(w.cat) }).await else { panic!() };
        assert!(left.is_empty(), "{left:?}");
        let again = w.team.all_asks() - w.team.asked("boss") - 3;
        w.daemon.shutdown().await;
        again
    };
    let again = futures::future::join_all((0..10).map(once)).await;
    assert_eq!(again, [0; 10], "requests to a model after the cancel, per project");
}

/// Two workers write the same file: the second merge needs the orchestrator.
fn clash(a: &Ask) -> Play {
    match (a.who.as_str(), a.results) {
        ("boss", _) => boss(a),
        ("a1" | "a2", _) if a.last.contains("others were merged first") => Play::Hang,
        ("a2", 0) if a.nth == 0 => write("out/same.md", "a2 says so\n"),
        ("a2", 1) => gate("a2", finish("Wrote out/same.md.")),
        ("a1" | "a2", 0) => write("out/same.md", &format!("{} says so\n", a.who)),
        ("a1" | "a2", _) => finish("Wrote out/same.md."),
        _ => works(a),
    }
}

impl World {
    /// The second worker is to combine, and somebody abandons its merge twice: now the orchestrator has to decide.
    async fn clashes(&self) {
        self.until("the first is merged", async |w| matches!(w.state("a1").await, TaskState::Done { .. })).await;
        self.team.open("a2");
        for _ in 0..2 {
            let a2 = |m: &PendingMerge| m.into.contains("a2");
            self.until("the second one combines", async |w| w.merges().await.iter().any(a2)).await;
            let id = self.merges().await.into_iter().find(a2).unwrap().id;
            self.call(Request::AbortMerge { category: self.cat, merge: id }).await;
        }
    }
}

world_test!(cancel_while_a_merge_waits, clash, |w| {
    let id = w.start(phases(&[&["a1", "a2"], &["later"]])).await;
    w.clashes().await;
    w.until("the merge waits", async |w| w.flow().await.waiting.is_some_and(|x| x.merge.is_some())).await;
    assert_eq!(w.merges().await.len(), 1);
    w.call(Request::CancelWorkflow { id }).await;
    let r = w.ends(WorkflowState::Cancelled).await;
    let (a1, a2) = (w.worker("a1").await.unwrap(), w.worker("a2").await.unwrap());
    assert!(r.contains("1 of 3 tasks done") && r.contains(&a2.branch) && !r.contains(&a1.branch), "{r}");
    assert_eq!(w.team.asked("later"), 0);
    // What was merged stays, and nobody has decided for the owner.
    assert_eq!(std::fs::read_to_string(w.boss.workdir.join("out/same.md")).unwrap(), "a1 says so\n");
    // The merge is still there to finish, and the report says so: the next workflow is refused until it is decided.
    let left = w.merges().await;
    assert!(left.is_empty() || r.contains(&left[0].id), "merge {} waits and the report does not say so\n{r}", left[0].id);
});

world_test!(an_undecided_merge_reminds_twice_and_then_waits_for_the_owner, clash, |w| {
    w.start(phases(&[&["a1", "a2"]])).await;
    w.clashes().await;
    w.until("it waits for the owner", async |w| w.flow().await.waiting.is_some_and(|x| x.kind == WaitKind::Owner)).await;
    let before = w.team.asked("boss");
    tokio::time::sleep(QUIET).await;
    assert_eq!(w.team.asked("boss"), before, "it goes on asking\n{}", w.dump().await);
    // The question itself, and two reminders.
    assert!(before <= 3, "asked {before} times\n{}", w.dump().await);
    let m = w.merges().await.remove(0);
    w.call(Request::AbortMerge { category: w.cat, merge: m.id }).await;
    let r = w.ends(WorkflowState::Failed).await;
    assert!(r.contains("FAILED: Its merge into your branch was abandoned") && r.contains(&w.worker("a2").await.unwrap().branch), "{r}");
});

// The owner pressed stop: the report must not send the orchestrator off to start the same swarm again.
world_test!(after_the_owner_cancelled_nobody_is_told_to_start_again, crew, |w| {
    w.crew().await;
    let id = w.flow().await.id;
    w.call(Request::CancelWorkflow { id }).await;
    let r = w.ends(WorkflowState::Cancelled).await;
    assert!(!r.contains("start a new workflow"), "{r}");
});

// ───────────────────────────────── the owner and the orchestrator ─────────────────────────────────

/// Two phases of one worker each; the first waits for the gate `go`.
fn steps(a: &Ask) -> Play {
    match a.who.as_str() {
        "boss" => boss(a),
        "first" if a.results == 1 => gate("go", works(a)),
        _ => works(a),
    }
}

impl World {
    async fn steps(&self) {
        self.start(phases(&[&["first"], &["second"]])).await;
        self.asked("first", 2).await;
    }

    async fn steps_done(&self) {
        self.team.open("go");
        let r = self.ends(WorkflowState::Done).await;
        assert!(r.contains("is done: 2 of 2 tasks done"), "{r}");
        assert_eq!(self.workers().await.len(), 2);
        assert_eq!(self.files(&self.boss.branch).await, set(&["first", "second"]));
    }
}

world_test!(turning_the_orchestrator_off_does_not_stop_its_workflow, steps, |w| {
    w.steps().await;
    w.off(w.boss.id).await;
    w.steps_done().await;
});

world_test!(taking_the_orchestrator_off_pragma_does_not_stop_its_workflow, steps, |w| {
    w.steps().await;
    w.call(Request::UpdateAgent { id: w.boss.id, patch: manage::AgentPatch { reasoning_effort: Some(None), ..Default::default() } }).await;
    w.steps_done().await;
});

world_test!(renaming_and_changing_the_orchestrator_does_not_stop_its_workflow, steps, |w| {
    w.steps().await;
    w.call(Request::UpdateAgent { id: w.boss.id, patch: manage::AgentPatch { name: Some("captain".into()), model: Some("mock".into()), ..Default::default() } }).await;
    w.steps_done().await;
});

// The report wakes the orchestrator and the owner stops that turn at once, turns it off and on, and asks: it must still
// know what its swarm did.
world_test!(a_report_whose_turn_was_stopped_is_not_forgotten, |a| match a.who.as_str() {
    "boss" if a.last.contains("Workflow \"job\" (") => Play::Hang,
    _ => steps(a),
}, |w| {
    w.steps().await;
    w.team.open("go");
    w.until("the report's turn runs", async |w| w.team.woken_by_report() == 1).await;
    w.off(w.boss.id).await;
    w.call(Request::AgentOn { agent: AgentRef::Id { id: w.boss.id }, deliver: None }).await;
    w.say(w.boss.room, "What came of it?").await;
    w.until("it was asked", async |w| w.team.asks.lock().unwrap().iter().any(|a| a.who == "boss" && a.last.contains("What came of it?"))).await;
    let told = w.team.asks.lock().unwrap().iter().rev().find(|a| a.last.contains("What came of it?")).unwrap().said.clone();
    assert!(told.contains("Wrote out/second.md."), "it no longer knows the report; it was told: {told}");
    assert_eq!(w.reports().await.len(), 1);
});

/// The orchestrator is busy with a question when its swarm finishes, so the report waits in its mailbox.
fn busy(a: &Ask) -> Play {
    match a.who.as_str() {
        "boss" if a.last.contains("How is it going?") => Play::Hang,
        _ => steps(a),
    }
}

impl World {
    async fn busy(&self) {
        self.steps().await;
        self.say(self.boss.room, "How is it going?").await;
        self.asked("boss", 1).await;
        self.team.open("go");
        self.until("the report is there", async |w| !w.reports().await.is_empty()).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(self.team.woken_by_report(), 0);
    }
}

world_test!(stopping_the_orchestrators_turn_lets_it_read_the_waiting_report, busy, |w| {
    w.busy().await;
    w.stop_turn(&w.boss).await;
    w.ends(WorkflowState::Done).await;
});

world_test!(a_report_that_waited_when_the_orchestrator_was_turned_off_reaches_it_later, busy, |w| {
    w.busy().await;
    w.off(w.boss.id).await;
    w.call(Request::AgentOn { agent: AgentRef::Id { id: w.boss.id }, deliver: None }).await;
    w.say(w.boss.room, "What came of it?").await;
    w.until("it was asked", async |w| w.team.asks.lock().unwrap().iter().any(|a| a.who == "boss" && a.last.contains("What came of it?"))).await;
    let told = w.team.asks.lock().unwrap().iter().any(|a| a.who == "boss" && a.said.contains("Wrote out/second.md."));
    assert!(told, "it never read the report\n{}", w.dump().await);
    assert_eq!(w.reports().await.len(), 1);
});

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_report_that_waited_when_mlcd_restarted_reaches_the_orchestrator() {
    let w = World::new(busy).await;
    w.busy().await;
    let w = w.restart().await;
    // It is told to go on where it was cut; the report has to come too, by itself.
    let started = Instant::now();
    while !w.team.asks.lock().unwrap().iter().any(|a| a.who == "boss" && a.said.contains("Wrote out/second.md.")) {
        assert!(started.elapsed() < Duration::from_secs(12), "it never read the report\n{}", w.dump().await);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(w.reports().await.len(), 1);
    w.daemon.shutdown().await;
}

world_test!(letting_the_orchestrator_go_ends_its_workflow, crew, |w| {
    w.crew().await;
    w.call(Request::FireAgent { agent: w.boss.id, reason: Some("wrong plan".into()) }).await;
    w.until("the workflow ends", async |w| w.flow().await.state.is_finished() && !w.reports().await.is_empty()).await;
    let asks = w.team.all_asks();
    tokio::time::sleep(QUIET).await;
    let (r, d) = (w.reports().await, w.dump().await);
    assert_eq!((w.flow().await.state, r.len(), w.team.all_asks()), (WorkflowState::Cancelled, 1, asks), "{d}");
    assert!(r[0].contains("was cancelled because the agent that ran it was let go"), "{}", r[0]);
    assert!(w.workers().await.iter().all(|a| a.state == AgentState::Stopped), "{d}");
    assert_eq!((w.workers().await.len(), w.team.asked("later")), (3, 0));
});

// Its room stays when an agent is removed, and is where the owner looks: the report belongs there.
world_test!(removing_the_orchestrator_ends_its_workflow_with_a_report, crew, |w| {
    w.crew().await;
    w.call(Request::RemoveAgent { id: w.boss.id }).await;
    w.until("the workflow ends", async |w| w.flow().await.state.is_finished()).await;
    let asks = w.team.all_asks();
    tokio::time::sleep(QUIET).await;
    let d = w.dump().await;
    let f = w.flow().await;
    assert_eq!((f.state, w.team.all_asks(), w.team.asked("later")), (WorkflowState::Cancelled, asks, 0), "{d}");
    assert!(f.report.is_some_and(|r| r.contains("because the agent that ran it was removed")));
    assert!(w.workers().await.iter().all(|a| a.state == AgentState::Stopped), "{d}");
    assert_eq!(w.reports().await.len(), 1, "no report in the room it left\n{d}");
});

world_test!(removing_the_orchestrator_while_a_merge_waits, clash, |w| {
    w.start(phases(&[&["a1", "a2"], &["later"]])).await;
    w.clashes().await;
    w.until("the merge waits", async |w| w.flow().await.waiting.is_some_and(|x| x.merge.is_some())).await;
    w.until("the orchestrator is idle", async |w| w.idle(w.boss.id).await).await;
    w.call(Request::RemoveAgent { id: w.boss.id }).await;
    w.until("the workflow ends", async |w| w.flow().await.state.is_finished()).await;
    let asks = w.team.all_asks();
    tokio::time::sleep(QUIET).await;
    let f = w.flow().await;
    assert_eq!((f.state, f.waiting, w.team.all_asks()), (WorkflowState::Cancelled, None, asks), "{}", w.dump().await);
    // The work of the second is still on its branch.
    assert_eq!(w.files(&w.worker("a2").await.unwrap().branch).await, set(&["same"]));
});

world_test!(deleting_the_orchestrators_channel_ends_its_workflow, crew, |w| {
    w.crew().await;
    w.call(Request::DeleteChannel { id: w.boss.room.channel }).await;
    w.until("the workflow ends", async |w| w.flow().await.state.is_finished()).await;
    let asks = w.team.all_asks();
    tokio::time::sleep(QUIET).await;
    let f = w.flow().await;
    assert_eq!((f.state, w.team.all_asks(), w.team.asked("later")), (WorkflowState::Cancelled, asks, 0));
    assert!(w.workers().await.iter().all(|a| a.state == AgentState::Stopped));
});

// Removing an agent and deleting its post both save what it had not committed; deleting the channel its room is in must
// do the same.
world_test!(deleting_the_workers_forum_keeps_their_work, crew, |w| {
    let hit = w.crew().await;
    w.call(Request::DeleteChannel { id: hit.room.channel }).await;
    w.waits_for_the_owner("hit", "was removed before it finished").await;
    assert_eq!(w.files(&w.boss.branch).await, set(&["good"]));
    assert_eq!(w.files(&hit.branch).await, set(&["hit"]), "its unfinished file is gone for good");
});

world_test!(deleting_the_project_ends_its_workflow, crew, |w| {
    w.crew().await;
    w.call(Request::DeleteCategory { id: w.cat }).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let asks = w.team.all_asks();
    tokio::time::sleep(QUIET).await;
    assert_eq!(w.team.all_asks(), asks);
    let Response::Workflows(l) = w.call(Request::ListWorkflows { category: None }).await else { panic!() };
    assert!(l.iter().all(|f| f.state.is_finished() && f.waiting.is_none()), "{l:#?}");
});

world_test!(after_a_cancel_the_same_workflow_can_be_started_again, |a| match a.who.as_str() {
    "boss" => boss(a),
    _ if a.results == 1 && a.nth == 1 => Play::Hang,
    _ => works(a),
}, |w| {
    let id = w.start(phases(&[&["a1", "a2"]])).await;
    w.until("both hang", async |w| w.team.asked("a1") == 2 && w.team.asked("a2") == 2).await;
    w.call(Request::CancelWorkflow { id }).await;
    w.until("it has ended", async |w| w.flow().await.state.is_finished()).await;
    let second = w.start(phases(&[&["a1", "a2"]])).await;
    w.until("the second ends", async |w| w.flow().await.state.is_finished() && w.reports().await.len() == 2).await;
    let (f, r) = (w.flow().await, w.reports().await);
    assert_eq!((&f.id, f.state, f.progress()), (&second, WorkflowState::Done, (2, 2)));
    assert!(r[0].contains("was cancelled") && r[1].contains("is done: 2 of 2") && r[1].contains("(@a1-2; "), "{r:#?}");
    assert_eq!(w.files(&w.boss.branch).await, set(&["a1", "a2"]));
});

// Spawning turned off for the orchestrator between two phases: the workflow says what it waits for, and goes on when it
// is allowed again, not at some later look.
world_test!(taking_away_the_right_to_spawn_pauses_the_workflow, steps, |w| {
    w.steps().await;
    let tuning = |spawn| tuning::AgentTuning { spawn, ..Default::default() };
    w.call(Request::UpdateAgent { id: w.boss.id, patch: manage::AgentPatch { tuning: Some(tuning(Some(false))), ..Default::default() } }).await;
    w.team.open("go");
    w.until("it waits", async |w| w.flow().await.waiting.is_some()).await;
    let text = w.flow().await.waiting.unwrap().text;
    assert!(text.contains("may not spawn agents"), "{text}");
    assert_eq!((w.workers().await.len(), w.reports().await.len()), (1, 0));
    w.call(Request::UpdateAgent { id: w.boss.id, patch: manage::AgentPatch { tuning: Some(tuning(None)), ..Default::default() } }).await;
    let allowed = Instant::now();
    w.until("the second phase starts", async |w| w.team.asked("second") > 0).await;
    assert!(allowed.elapsed() < Duration::from_secs(8), "it went on only after {:?}", allowed.elapsed());
    w.steps_done().await;
});

// The orchestrator is in error when its swarm finishes: the report brings it back.
world_test!(an_orchestrator_in_error_gets_its_report, |a| match a.who.as_str() {
    "boss" if a.last.contains("How is it going?") => Play::Fail("the key was refused"),
    _ => steps(a),
}, |w| {
    w.steps().await;
    w.say(w.boss.room, "How is it going?").await;
    w.until("it is in error", async |w| w.agents().await.iter().any(|a| a.id == w.boss.id && matches!(a.state, AgentState::Failed { .. }))).await;
    w.steps_done().await;
});

// Stopped by the owner and told at once how to go on: that is a correction, not the end of its task.
world_test!(a_worker_stopped_and_told_to_go_on_finishes_its_task, |a| match a.who.as_str() {
    "hit" if a.last.contains("only one line") => finish("Wrote out/hit.md with one line."),
    _ => crew(a),
}, |w| {
    w.start(phases(&[&["good", "hit"]])).await;
    w.asked("hit", 2).await;
    let hit = w.worker("hit").await.unwrap();
    w.stop_turn(&hit).await;
    w.say(hit.room, "Stop writing: only one line, then report.").await;
    let r = w.ends(WorkflowState::Done).await;
    assert!(r.contains("Wrote out/hit.md with one line."), "{r}");
    assert_eq!(w.files(&w.boss.branch).await, set(&["good", "hit"]));
});
