//! Questions to the orchestrator, the pause and the money of a workflow (docs/specs/pragma-engine.md §8, §14 E4), on a real
//! in-process daemon with scripted agents: one message for everything that is open, reminders, then the owner; restarts in
//! between; a pause that loses nothing and runs nothing twice; a budget; goals that stay quiet meanwhile.

use futures::stream::BoxStream;
use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_llm::{Backend, ChatBackend, ChatEvent, ChatRequest, Content, LlmError, LlmResult, Role, StopReason, Usage};
use mlc_protocol::workflow::steer::Act;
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
const GATHER: Duration = Duration::from_millis(1_500);
const APART: Duration = Duration::from_millis(400);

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
    /// Its provider does not answer.
    Down,
    /// It cost this many millionths of a dollar on a key; then the answer.
    Cost(u64, Box<Play>),
    /// It used tokens, and nobody says what they cost; then the answer.
    Unpriced(Box<Play>),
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
    disk: AtomicUsize,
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
}

/// A Mac with this many GB free on its disk.
struct Full(Arc<Team>);

impl mlc_daemon::mac::Mac for Full {
    fn memory(&self) -> Option<mlc_daemon::mac::MemoryNow> { mlc_daemon::mac::RoomyMac.memory() }
    fn disk_free(&self, _: &Path) -> Option<u64> { Some((self.0.disk.load(Ordering::SeqCst) as u64) << 30) }
    fn cores(&self) -> usize { 10 }
    fn ram(&self) -> u64 { 64 << 30 }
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
            let meter = |spent_micro_usd, cost_source| Ok(ChatEvent::Meter(UsageMeter::Metered { input_tokens: 10, output_tokens: 1, cached_tokens: 0, spent_micro_usd, cost_source, credits_left_micro_usd: None, credit_limit_micro_usd: None }));
            play = match play {
                Play::Cost(micro, then) => {
                    send(meter(Some(micro), CostSource::Provider));
                    *then
                }
                Play::Unpriced(then) => {
                    send(meter(None, CostSource::None));
                    send(Ok(ChatEvent::Usage(Usage { input_tokens: 10, output_tokens: 1, ..Default::default() })));
                    *then
                }
                p => p,
            };
            match play {
                Play::Tool(name, args) => {
                    send(Ok(ChatEvent::ToolCall { call_id: format!("c{nth}-{name}"), name: name.into(), arguments: args.to_string() }));
                    send(Ok(ChatEvent::Done { stop: StopReason::ToolUse }));
                }
                Play::Say(t) => {
                    send(Ok(ChatEvent::TextDelta { text: t.into() }));
                    send(Ok(ChatEvent::Done { stop: StopReason::EndTurn }));
                }
                Play::Fail(t) => send(Err(LlmError::Unauthorized(t.into()))),
                Play::Down => send(Err(LlmError::Other("HTTP 503: the service is overloaded".into()))),
                Play::Gate(..) | Play::Cost(..) | Play::Unpriced(..) => unreachable!(),
            }
        });
        Ok(Box::pin(rx))
    }
}

// ───────────────────────────────── the project ─────────────────────────────────

fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcwfa").tempdir().unwrap().keep();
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
    WorkflowSpec { name: FLOW.into(), goal: "Every part of the project is written down.".into(), phases, on_failure: OnFailure::Ask, review: Some(ReviewSpec { angles: vec![], rounds: 0, effort: None }), ..Default::default() }
}

impl World {
    async fn daemon(dir: &Path, team: &Arc<Team>) -> (DaemonHandle, Client) {
        let mut cfg = DaemonConfig::with_data_dir(dir.join("h"));
        cfg.mac = Arc::new(Full(team.clone()));
        cfg.swarm.gather = GATHER;
        cfg.swarm.apart = APART;
        cfg.swarm.crashed = Duration::from_millis(200);
        cfg.swarm.probe_after_ms = |_| 300;
        cfg.extra_backends = vec![Backend::Chat(Arc::new(Mock(team.clone())))];
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.claude_binary = Some(dir.join("no-claude-here"));
        let daemon = Daemon::start(cfg).await.unwrap();
        let c = Client::connect(daemon.socket_path(), "workflow-ask").await.unwrap();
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
        let team = Arc::new(Team { script: Box::new(script), asks: Mutex::default(), disk: AtomicUsize::new(500), open: tokio::sync::watch::Sender::new(HashSet::new()) });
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

    async fn worker(&self, task: &str) -> Option<AgentInfo> { self.workers().await.into_iter().find(|a| a.meta.workflow.as_ref().is_some_and(|w| w.task == task)) }

    async fn history(&self, room: Room) -> Vec<Message> {
        match self.call(Request::History { room, before: None, limit: 200 }).await {
            Response::Messages(m) => m,
            other => panic!("{other:?}"),
        }
    }

    async fn reports(&self) -> Vec<String> {
        self.history(self.boss.room).await.iter().filter(|m| m.author == Author::System).map(|m| m.text()).filter(|t| t.starts_with(&format!("Workflow \"{FLOW}\""))).collect()
    }

    /// The questions in the orchestrator's room (reminders are not among them).
    async fn questions(&self) -> Vec<String> { self.notices("needs you:").await }

    async fn reminders(&self) -> Vec<String> { self.notices("still waits for your answer:").await }

    async fn notices(&self, words: &str) -> Vec<String> {
        self.history(self.boss.room).await.iter().filter(|m| m.author == Author::System).map(|m| m.text()).filter(|t| t.lines().next().is_some_and(|l| l.contains(words))).collect()
    }

    async fn act(&self, action: WorkflowAction) -> Result<WorkflowStatus, String> {
        let id = self.flow().await.id;
        match self.c.call(Request::SteerWorkflow { id, action }).await {
            Ok(Response::Workflow(w)) => Ok(w),
            Ok(other) => panic!("{other:?}"),
            Err(e) => Err(e.to_string()),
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

    async fn say(&self, room: Room, text: &str) { self.call(Request::PostMessage { room, text: text.into(), attachments: vec![] }).await; }

    async fn off(&self, id: AgentId) { self.call(Request::AgentOff { agent: AgentRef::Id { id }, confirm_busy: true }).await; }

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

/// The question or the reminder is the last thing it was told.
fn asked(a: &Ask) -> bool { a.last.contains("needs you:") || a.last.contains("still waits for your answer:") }

fn decide(task: &str, act: &str, note: &str) -> Play { Play::Tool("steer_workflow", json!({"decide": [{"task": task, "do": act, "note": note}]})) }

fn gives_up(why: &str) -> Play { finish(&format!("FAILED: {why}")) }

fn open_last(names: &[&[&str]]) -> WorkflowSpec {
    let mut s = phases(names);
    s.phases.push(PhaseSpec { name: "open".into(), goal: "What was found is repaired.".into(), ..Default::default() });
    s
}

fn plan_of(name: &str) -> Value {
    json!({"phases": [{"name": "open", "goal": "What was found is repaired.", "tasks": [{
        "name": name, "goal": "The part is repaired as the phase before found it.",
        "task": format!("Repair what the phase before found and write one line for each repair into out/{name}.md; touch no other file."),
        "acceptance": format!("out/{name}.md exists and names every repair."), "writes": [format!("out/{name}.md")], "effort": "low"
    }]}]})
}

// ───────────────────────────────── questions ─────────────────────────────────

world_test!(three_clean_phases_are_one_message, |a| if a.who == "boss" { boss(a) } else { works(a) }, |w| {
    w.start(phases(&[&["a1", "a2"], &["b1"], &["c1"]])).await;
    w.ends(WorkflowState::Done).await;
    assert_eq!((w.questions().await.len(), w.reminders().await.len(), w.team.asked("boss")), (0, 0, 1), "{}", w.dump().await);
});

world_test!(one_failure_among_three_is_one_question_and_the_others_end, |a| match a.who.as_str() {
    "boss" if asked(a) => decide("bad", "retry", "The key is in config/key.txt."),
    "boss" => boss(a),
    "bad" if !a.said.contains("config/key.txt") => gives_up("there is no key"),
    _ => works(a),
}, |w| {
    w.start(phases(&[&["good", "bad", "fine"], &["later"]])).await;
    let r = w.ends(WorkflowState::Done).await;
    let q = w.questions().await;
    assert_eq!((q.len(), w.reminders().await.len()), (1, 0), "{}", w.dump().await);
    assert!(q[0].contains("bad") && q[0].contains("there is no key") && q[0].contains("steer_workflow"), "{}", q[0]);
    assert!(r.contains("4 of 4 tasks"), "{r}");
    // A fresh agent did it; nobody else worked twice.
    assert_eq!((w.workers().await.len(), w.team.asked("good"), w.team.asked("fine")), (5, 2, 2), "{}", w.dump().await);
    assert_eq!(w.files(&w.boss.branch).await, set(&["bad", "fine", "good", "later"]));
});

world_test!(three_failures_close_together_are_one_question, |a| match a.who.as_str() {
    "boss" if asked(a) && a.last.contains("needs you:") => Play::Tool("steer_workflow", json!({"decide": [{"task": "a", "do": "skip"}, {"task": "b", "do": "skip"}, {"task": "c", "do": "skip"}]})),
    "boss" => boss(a),
    "a" => gives_up("no schema"),
    "b" => gate("b", gives_up("no compiler")),
    "c" => gate("c", gives_up("no network")),
    "slow" if a.results == 0 => gate("slow", works(a)),
    _ => works(a),
}, |w| {
    w.start(phases(&[&["a", "b", "c", "slow"]])).await;
    w.until("a asks", async |w| w.flow().await.tasks().any(|t| t.ask.is_some())).await;
    w.team.open("b");
    tokio::time::sleep(Duration::from_millis(400)).await;
    w.team.open("c");
    w.until("the question is there", async |w| !w.questions().await.is_empty()).await;
    w.until("all three are decided", async |w| w.flow().await.tasks().all(|t| t.ask.is_none())).await;
    let q = w.questions().await;
    assert_eq!(q.len(), 1, "{}", w.dump().await);
    assert!(["no schema", "no compiler", "no network"].iter().all(|x| q[0].contains(x)), "{}", q[0]);
    w.team.open("slow");
    w.ends(WorkflowState::Done).await;
    assert_eq!((w.questions().await.len(), w.reminders().await.len()), (1, 0), "{}", w.dump().await);
});

world_test!(an_open_phase_is_written_by_the_orchestrator, |a| match a.who.as_str() {
    "boss" if asked(a) => gate("write", Play::Tool("steer_workflow", plan_of("repair"))),
    "boss" => boss(a),
    _ => works(a),
}, |w| {
    w.start(open_last(&[&["look"]])).await;
    w.until("it writes the phase", async |w| w.flow().await.waiting.is_some_and(|x| x.kind == WaitKind::Plan && x.text.contains("@boss writes the tasks of phase \"open\""))).await;
    w.team.open("write");
    w.ends(WorkflowState::Done).await;
    assert_eq!((w.questions().await.len(), w.reminders().await.len()), (1, 0), "{}", w.dump().await);
    assert_eq!(w.files(&w.boss.branch).await, set(&["look", "repair"]));
});

world_test!(a_plan_called_wrong_holds_the_next_phase, |a| match a.who.as_str() {
    "boss" if asked(a) => gate("answer", Play::Tool("steer_workflow", json!({"context": "The interface is v2 from now on."}))),
    "boss" => boss(a),
    "finds" if a.results == 1 => Play::Tool("finish_task", json!({"summary": "Wrote out/finds.md.", "replan": "The interface of the next phase cannot work."})),
    _ => works(a),
}, |w| {
    w.start(phases(&[&["finds", "other"], &["later"]])).await;
    w.until("it is asked", async |w| w.team.asks.lock().unwrap().iter().any(asked)).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(w.team.asked("later"), 0, "{}", w.dump().await);
    assert!(w.questions().await[0].contains("The interface of the next phase cannot work."), "{:?}", w.questions().await);
    w.team.open("answer");
    w.ends(WorkflowState::Done).await;
    assert_eq!(w.questions().await.len(), 1);
    assert!(w.team.asks.lock().unwrap().iter().any(|a| a.who == "later" && a.said.contains("The interface is v2 from now on.")), "{}", w.dump().await);
});

world_test!(without_an_answer_two_reminders_and_then_the_owner, |a| match a.who.as_str() {
    "boss" => boss(a),
    "bad" if !a.said.contains("Use the second key.") => gives_up("there is no key"),
    _ => works(a),
}, |w| {
    w.start(phases(&[&["good", "bad"], &["later"]])).await;
    w.until("the owner is asked", async |w| w.flow().await.waiting.is_some_and(|x| x.kind == WaitKind::Owner && x.text.contains("bad waits for your decision"))).await;
    let asks = w.team.all_asks();
    tokio::time::sleep(QUIET).await;
    assert_eq!((w.questions().await.len(), w.reminders().await.len(), w.team.all_asks()), (1, 2, asks), "{}", w.dump().await);
    w.act(WorkflowAction::Decide { tasks: vec![TaskDecision { task: "bad".into(), act: Act::Retry, note: "Use the second key.".into(), effort: None }] }).await.unwrap();
    w.ends(WorkflowState::Done).await;
    assert_eq!((w.questions().await.len(), w.reminders().await.len()), (1, 2), "{}", w.dump().await);
});

world_test!(an_orchestrator_that_is_off_is_brought_back, |a| match a.who.as_str() {
    "boss" if asked(a) => decide("bad", "skip", "Not needed."),
    "boss" => boss(a),
    "bad" => gate("bad", gives_up("there is no key")),
    _ => works(a),
}, |w| {
    w.start(phases(&[&["good", "bad"]])).await;
    w.asked("bad", 1).await;
    w.off(w.boss.id).await;
    w.team.open("bad");
    w.ends(WorkflowState::Done).await;
    assert_eq!((w.questions().await.len(), w.reminders().await.len()), (1, 0), "{}", w.dump().await);
});

world_test!(an_orchestrator_whose_answer_fails_is_brought_back_and_reminded, |a| match a.who.as_str() {
    "boss" if a.last.contains("needs you:") => Play::Fail("the key was refused"),
    "boss" if asked(a) => decide("bad", "skip", "Not needed."),
    "boss" => boss(a),
    "bad" => gives_up("there is no key"),
    _ => works(a),
}, |w| {
    w.start(phases(&[&["good", "bad"], &["later"]])).await;
    w.ends(WorkflowState::Done).await;
    assert_eq!((w.questions().await.len(), w.reminders().await.len()), (1, 1), "{}", w.dump().await);
});

/// Asks once, however mlcd is restarted. `read`: the restart comes while the orchestrator reads the question.
async fn restarted(read: bool) {
    let w = World::new(|a| match a.who.as_str() {
        "boss" if a.said.contains("needs you:") && a.results == 0 => gate("answer", decide("bad", "skip", "Not needed.")),
        "boss" => boss(a),
        "bad" => gives_up("there is no key"),
        "slow" if a.results == 0 => gate("slow", works(a)),
        _ => works(a),
    }).await;
    w.start(phases(&[&["bad", "slow"], &["later"]])).await;
    w.until("a question is open", async |w| w.flow().await.tasks().any(|t| t.ask.is_some())).await;
    if read {
        w.until("it reads it", async |w| w.team.asks.lock().unwrap().iter().any(asked)).await;
    }
    let w = w.restart().await;
    w.team.open("answer");
    w.until("it is decided", async |w| w.flow().await.tasks().all(|t| t.ask.is_none())).await;
    w.team.open("slow");
    w.until("the workflow ends", async |w| w.flow().await.state.is_finished() && !w.reports().await.is_empty() && w.idle(w.boss.id).await).await;
    tokio::time::sleep(QUIET).await;
    let d = w.dump().await;
    assert_eq!((w.flow().await.state, w.questions().await.len(), w.reports().await.len()), (WorkflowState::Done, 1, 1), "{d}");
    assert_eq!((w.reminders().await.len(), w.workers().await.len()), (0, 3), "{d}");
    w.daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_before_the_question_is_sent_asks_once() { restarted(false).await }

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_while_the_question_is_read_asks_once() { restarted(true).await }

world_test!(an_orchestrator_whose_provider_is_down_answers_when_it_is_back, {
    let down = AtomicUsize::new(0);
    move |a: &Ask| match a.who.as_str() {
        // Four times nobody answers, more often than it may leave a question open.
        "boss" if a.said.contains("needs you:") && down.fetch_add(1, Ordering::SeqCst) < 4 => Play::Down,
        "boss" if a.said.contains("needs you:") && a.results == 0 => decide("broken", "skip", "not needed"),
        "boss" => boss(a),
        "broken" => gives_up("there is nothing to look at"),
        _ => works(a),
    }
}, |w| {
    w.start(phases(&[&["broken", "fine"], &["later"]])).await;
    w.until("it is said why nothing moves", async |w| w.flow().await.waiting.is_some_and(|x| x.kind == WaitKind::Provider && x.text == "@boss has to answer, and its provider does not: it is tried again by itself.")).await;
    let r = w.ends(WorkflowState::Done).await;
    assert!(r.contains("skipped"), "{r}");
    let d = w.dump().await;
    assert_eq!((w.questions().await.len(), w.reminders().await.len()), (1, 0), "nobody is reminded for that\n{d}");
    assert!(w.flow().await.tasks().all(|t| t.ask.as_ref().is_none_or(|a| !a.owner)), "{d}");
});

world_test!(a_busy_orchestrator_holds_the_next_phase_and_not_the_running_one, |a| match a.who.as_str() {
    "boss" if a.last.contains("Wait, I am thinking") => gate("said", Play::Say("Go on.")),
    "boss" => boss(a),
    "slow" if a.results == 0 => gate("slow", works(a)),
    _ => works(a),
}, |w| {
    w.start(WorkflowSpec { max_parallel: Some(1), ..phases(&[&["slow", "second"], &["later"]]) }).await;
    w.asked("slow", 1).await;
    w.say(w.boss.room, "Wait, I am thinking about the plan.").await;
    w.until("the orchestrator answers the owner", async |w| w.team.asks.lock().unwrap().iter().any(|a| a.last.contains("Wait, I am thinking"))).await;
    w.team.open("slow");
    w.until("the running phase ends", async |w| w.flow().await.phases[0].tasks.iter().all(|t| t.is_done())).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(w.team.asked("later"), 0, "{}", w.dump().await);
    assert!(w.flow().await.waiting.is_some_and(|x| x.text.contains("starts when @boss has ended its turn")), "{}", w.dump().await);
    w.team.open("said");
    w.ends(WorkflowState::Done).await;
    assert!(w.questions().await.is_empty());
});

// ───────────────────────────────── goals ─────────────────────────────────

world_test!(a_goal_sends_no_nudge_while_the_workflow_runs, |a| match a.who.as_str() {
    "boss" => boss(a),
    _ if a.results == 0 => gate("work", works(a)),
    _ => works(a),
}, |w| {
    w.start(phases(&[&["one"]])).await;
    w.asked("one", 1).await;
    w.call(Request::GoalSet { agent: w.boss.id.into(), text: "every part is written down".into(), until: None }).await;
    w.asked("boss", 1).await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(w.team.asked("boss"), 1, "nudged while its workflow runs\n{}", w.dump().await);
    w.team.open("work");
    // The report wakes it, and after that the goal is its business again.
    w.until("the goal nudges again", async |w| w.team.woken_by_report() == 1 && w.team.asked("boss") >= 3).await;
});

// ───────────────────────────────── the pause ─────────────────────────────────

/// Three agents that hang in the middle of their work until the test opens "go".
fn hangs(a: &Ask) -> Play {
    match a.who.as_str() {
        "boss" => boss(a),
        "later" => works(a),
        _ if a.results == 1 => gate("go", works(a)),
        _ => works(a),
    }
}

impl World {
    async fn hangs(&self) {
        self.start(phases(&[&["a", "b", "c"], &["later"]])).await;
        self.until("all three are in the middle", async |w| ["a", "b", "c"].iter().all(|t| w.team.asked(t) == 2)).await;
    }

    async fn stands(&self) {
        self.until("nobody works", async |w| w.workers().await.iter().all(|a| a.state.lifecycle() != lifecycle::Lifecycle::Busy)).await;
        let (asks, workers) = (self.team.all_asks(), self.workers().await.len());
        tokio::time::sleep(QUIET).await;
        let d = self.dump().await;
        assert_eq!((self.team.all_asks(), self.workers().await.len()), (asks, workers), "something ran during the pause\n{d}");
        let f = self.flow().await;
        assert!(f.paused.is_some() && f.waiting.as_ref().is_some_and(|x| x.kind == WaitKind::Paused), "{d}");
        assert!(f.tasks().all(|t| !matches!(t.state, TaskState::Failed { .. })), "{d}");
    }

    async fn all_done(&self) {
        self.ends(WorkflowState::Done).await;
        let d = self.dump().await;
        assert_eq!((self.workers().await.len(), self.questions().await.len()), (4, 0), "{d}");
        // Told to go on once each, and nobody began again.
        for t in ["a", "b", "c"] {
            assert_eq!(self.team.asked(t), 3, "{t}\n{d}");
        }
        assert_eq!(self.files(&self.boss.branch).await, set(&["a", "b", "c", "later"]), "{d}");
    }
}

world_test!(a_pause_cuts_every_turn_and_resume_goes_on, hangs, |w| {
    w.hangs().await;
    let f = w.act(WorkflowAction::Pause).await.unwrap();
    assert_eq!(f.paused.map(|p| p.by), Some(PausedBy::Owner));
    w.stands().await;
    w.team.open("go");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(["a", "b", "c"].iter().all(|t| w.team.asked(t) == 2), "{}", w.dump().await);
    w.act(WorkflowAction::Resume).await.unwrap();
    w.all_done().await;
});

// The owner merges something into the branch of an agent that stands still: it is told when it goes on, not now.
world_test!(a_merge_into_a_paused_agents_branch_does_not_wake_it, hangs, |w| {
    w.hangs().await;
    w.act(WorkflowAction::Pause).await.unwrap();
    w.stands().await;
    let a = w.worker("a").await.unwrap();
    std::fs::write(w.boss.workdir.join("extra.txt"), "more\n").unwrap();
    w.call(Request::InvokeTool { agent: w.boss.id, name: "commit".into(), input: json!({"message": "more"}) }).await;
    w.call(Request::Merge { category: w.cat, branch: w.boss.branch.clone(), into: Some(a.branch.clone()) }).await;
    let told = |m: &Message| m.author == Author::System && m.text().contains("was merged into your branch");
    assert_eq!(w.history(a.room).await.iter().filter(|m| told(m)).count(), 1, "{}", w.dump().await);
    w.stands().await;
    w.team.open("go");
    w.act(WorkflowAction::Resume).await.unwrap();
    w.ends(WorkflowState::Done).await;
    let asks = w.team.asks.lock().unwrap();
    assert!(asks.iter().any(|x| x.who == "a" && x.said.contains("was merged into your branch")), "{asks:#?}");
});

// What is changed while it stands still (from a terminal, say) reaches every client at once.
world_test!(a_change_during_a_pause_is_announced, hangs, |w| {
    w.hangs().await;
    w.act(WorkflowAction::Pause).await.unwrap();
    w.stands().await;
    let mut events = w.daemon.subscribe();
    w.act(WorkflowAction::Limits { max_parallel: Some(7), budget_micro_usd: Some(Some(9_000_000)) }).await.unwrap();
    let seen = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Event::WorkflowChanged(f) = events.recv().await.unwrap() {
                break f;
            }
        }
    });
    let f = seen.await.expect("the change is announced");
    assert!(f.paused.is_some() && (f.max_parallel, f.budget_micro_usd) == (Some(7), Some(9_000_000)), "{f:#?}");
    w.team.open("go");
    w.act(WorkflowAction::Resume).await.unwrap();
    w.all_done().await;
});

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pause_survives_a_restart() {
    let w = World::new(hangs).await;
    w.hangs().await;
    w.act(WorkflowAction::Pause).await.unwrap();
    w.until("nobody works", async |w| w.workers().await.iter().all(|a| a.state.lifecycle() != lifecycle::Lifecycle::Busy)).await;
    let w = w.restart().await;
    w.stands().await;
    w.team.open("go");
    w.act(WorkflowAction::Resume).await.unwrap();
    w.all_done().await;
    w.daemon.shutdown().await;
}

world_test!(a_paused_workflow_can_be_cancelled, hangs, |w| {
    w.hangs().await;
    w.act(WorkflowAction::Pause).await.unwrap();
    let id = w.flow().await.id;
    w.call(Request::CancelWorkflow { id }).await;
    w.ends(WorkflowState::Cancelled).await;
    assert!(w.flow().await.paused.is_none());
});

// ───────────────────────────────── money ─────────────────────────────────

world_test!(the_budget_pauses_and_a_raised_one_goes_on, |a| match a.who.as_str() {
    "boss" => boss(a),
    _ if a.results == 0 => Play::Cost(700_000, Box::new(works(a))),
    "one" => gate("go", works(a)),
    _ => gate("two", works(a)),
}, |w| {
    w.start(phases(&[&["one"], &["two"]])).await;
    w.act(WorkflowAction::Limits { max_parallel: Some(3), budget_micro_usd: Some(Some(1_000_000)) }).await.unwrap();
    w.until("the first cost is there", async |w| w.flow().await.spend.micro_usd == 700_000).await;
    assert_eq!(w.flow().await.max_parallel, Some(3));
    w.team.open("go");
    w.until("it is paused", async |w| w.flow().await.paused.is_some_and(|p| p.by == PausedBy::Budget)).await;
    let f = w.flow().await;
    assert!(f.paused.as_ref().is_some_and(|p| p.why.contains("$1.40") && p.why.contains("$1.00")), "{f:#?}");
    let no = w.act(WorkflowAction::Resume).await.unwrap_err();
    assert!(no.contains("raise its budget"), "{no}");
    let no = w.act(WorkflowAction::Limits { max_parallel: None, budget_micro_usd: Some(Some(1_200_000)) }).await.unwrap_err();
    assert!(no.contains("already cost $1.40"), "{no}");
    assert!(w.flow().await.paused.is_some());
    w.team.open("two");
    w.act(WorkflowAction::Limits { max_parallel: None, budget_micro_usd: Some(None) }).await.unwrap();
    w.ends(WorkflowState::Done).await;
    let f = w.flow().await;
    assert_eq!((f.spend.micro_usd, f.paused, f.budget_micro_usd), (1_400_000, None, None));
    assert_eq!(w.workers().await.len(), 2);
});

// The model has no price and nobody says what an answer cost: the budget cannot stop it, and the workflow says so once.
world_test!(a_budget_that_cannot_count_says_so, |a| match a.who.as_str() {
    "boss" => boss(a),
    _ if a.results == 0 => Play::Unpriced(Box::new(works(a))),
    _ => gate("go", works(a)),
}, |w| {
    w.start(phases(&[&["one", "two"]])).await;
    let says = |f: &WorkflowStatus| f.notes.iter().filter(|n| n.contains("custom:mock:mock-vision costs is not known") && n.contains("the budget cannot stop it")).count();
    w.until("it is said", async |w| says(&w.flow().await) == 1).await;
    w.team.open("go");
    let report = w.ends(WorkflowState::Done).await;
    let f = w.flow().await;
    assert_eq!((says(&f), f.spend.micro_usd, f.spend.tokens), (1, 0, 22), "{f:#?}");
    assert!(report.contains("the budget cannot stop it"), "{report}");
});

// Paused for its cost and then by the owner: what is needed stays on the card, and what it needs is what ends it.
world_test!(a_pause_on_top_of_the_budget_leaves_what_helps, |a| match a.who.as_str() {
    "boss" => boss(a),
    _ if a.results == 0 => Play::Cost(700_000, Box::new(works(a))),
    _ => gate(if a.who == "one" { "go" } else { "two" }, works(a)),
}, |w| {
    let by = async |w: &World| w.flow().await.paused.map(|p| p.by);
    let budget = |b: Option<u64>| WorkflowAction::Limits { max_parallel: None, budget_micro_usd: Some(b) };
    w.start(phases(&[&["one"], &["two"]])).await;
    w.until("the first cost is there", async |w| w.flow().await.spend.micro_usd == 700_000).await;
    w.act(budget(Some(1_000_000))).await.unwrap();
    w.team.open("go");
    w.until("it is paused", async |w| by(w).await == Some(PausedBy::Budget)).await;
    let since = w.flow().await.paused.unwrap().since_ms;
    let f = w.act(WorkflowAction::Pause).await.unwrap();
    assert_eq!(f.paused.map(|p| (p.by, p.since_ms)), Some((PausedBy::Budget, since)), "it says still what it needs");
    // The disk is full too: the budget is raised, nothing says that it failed, and it waits for the room alone.
    w.team.disk.store(4, Ordering::SeqCst);
    let f = w.act(budget(Some(51_000_000))).await.unwrap();
    assert_eq!((f.budget_micro_usd, f.paused.map(|p| (p.by, p.since_ms))), (Some(51_000_000), Some((PausedBy::Disk, since))));
    w.stands().await;
    // The owner's pause takes the place of one that would end by itself. Resumed too early, that one is back.
    w.act(WorkflowAction::Pause).await.unwrap();
    assert_eq!(by(&w).await, Some(PausedBy::Owner));
    let no = w.act(WorkflowAction::Resume).await.unwrap_err();
    assert!(no.contains("make room first") && by(&w).await == Some(PausedBy::Disk), "{no}");
    w.team.open("two");
    w.team.disk.store(20, Ordering::SeqCst);
    w.ends(WorkflowState::Done).await;
});

// ───────────────────────────────── the disk ─────────────────────────────────

world_test!(a_full_disk_pauses_and_room_on_it_goes_on, hangs, |w| {
    w.hangs().await;
    w.team.disk.store(4, Ordering::SeqCst);
    // Any word from outside makes it look.
    w.act(WorkflowAction::Limits { max_parallel: Some(5), budget_micro_usd: None }).await.unwrap();
    w.until("it is paused", async |w| w.flow().await.paused.is_some_and(|p| p.by == PausedBy::Disk && p.why.contains("4 GB"))).await;
    w.stands().await;
    let no = w.act(WorkflowAction::Resume).await.unwrap_err();
    assert!(no.contains("make room first"), "{no}");
    // Between the two marks it stays as it is.
    w.team.disk.store(8, Ordering::SeqCst);
    w.act(WorkflowAction::Limits { max_parallel: Some(6), budget_micro_usd: None }).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(w.flow().await.paused.is_some());
    w.team.open("go");
    w.team.disk.store(20, Ordering::SeqCst);
    w.act(WorkflowAction::Limits { max_parallel: Some(7), budget_micro_usd: None }).await.unwrap();
    w.all_done().await;
});

world_test!(a_pause_stops_a_check_and_runs_it_again, |a| if a.who == "boss" { boss(a) } else { works(a) }, |w| {
    let mut s = phases(&[&["one"]]);
    s.phases[0].tasks[0].check = Some("echo x >> ran.txt; test -f go.txt || sleep 30".into());
    w.start(s).await;
    let dir = async |w: &World| w.worker("one").await.map(|a| a.workdir.clone());
    w.until("the check runs", async |w| dir(w).await.is_some_and(|d| d.join("ran.txt").exists())).await;
    w.act(WorkflowAction::Pause).await.unwrap();
    w.stands().await;
    let d = dir(&w).await.unwrap();
    std::fs::write(d.join("go.txt"), "go\n").unwrap();
    w.act(WorkflowAction::Resume).await.unwrap();
    let t = Instant::now();
    w.ends(WorkflowState::Done).await;
    assert!(t.elapsed() < Duration::from_secs(20), "the old check was waited for");
    assert_eq!(std::fs::read_to_string(d.join("ran.txt")).unwrap().lines().count(), 2, "{}", w.dump().await);
    assert_eq!(w.team.asked("one"), 2, "{}", w.dump().await);
});
