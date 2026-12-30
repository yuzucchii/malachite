//! Room for a swarm (docs/specs/pragma-engine.md §10, §14 E5), on a real in-process daemon with scripted agents: the ramp,
//! a Mac without memory or disk, the owner's own agents beside it, builds that take turns, a provider that does not
//! answer, a key that does not work.

use futures::stream::BoxStream;
use mlc_client::Client;
use mlc_daemon::mac::{Mac, MemoryNow};
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_llm::{Backend, ChatBackend, ChatEvent, ChatRequest, Content, LlmError, LlmResult, Role, StopReason};
use mlc_protocol::tuning::settings;
use mlc_protocol::*;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(45);
const GB: u64 = 1 << 30;

// ───────────────────────────────── the scripted agents ─────────────────────────────────

/// What a worker runs before it reports (`$TASK` is its name).
#[derive(Default)]
struct Swarm {
    command: Option<Value>,
    /// It runs that once more.
    twice: bool,
    /// Workers do not report before this is set.
    open: AtomicBool,
    /// Every request of a worker fails with this error.
    broken: Mutex<Option<String>>,
    /// Requests by worker, and those that failed.
    calls: Mutex<BTreeMap<String, usize>>,
    refused: Mutex<Vec<(String, Instant)>>,
    outputs: Mutex<Vec<String>>,
}

struct Model(Arc<Swarm>);

fn tool(name: &str, args: Value) -> Vec<ChatEvent> {
    vec![ChatEvent::ToolCall { call_id: format!("c-{}", MessageId::new()), name: name.into(), arguments: args.to_string() }, ChatEvent::Done { stop: StopReason::ToolUse }]
}

impl Swarm {
    async fn answer(&self, req: ChatRequest) -> LlmResult<Vec<ChatEvent>> {
        let text = |t: &mlc_llm::Turn| t.content.iter().filter_map(|c| if let Content::Text { text } = c { Some(text.as_str()) } else { None }).collect::<String>();
        let results: Vec<String> = req.turns.iter().flat_map(|t| &t.content).filter_map(|c| if let Content::ToolResult { output, .. } = c { Some(output.clone()) } else { None }).collect();
        let brief = req.turns.iter().filter(|t| t.role == Role::User).map(text).find(|t| t.contains("Task from @") && t.contains("task \""));
        let Some(task) = brief.and_then(|b| Some(b.split("task \"").nth(1)?.split('"').next()?.to_string())) else {
            return Ok(vec![ChatEvent::TextDelta { text: "ok".into() }, ChatEvent::Done { stop: StopReason::EndTurn }]);
        };
        *self.calls.lock().unwrap().entry(task.clone()).or_default() += 1;
        if let Some(e) = self.broken.lock().unwrap().clone() {
            self.refused.lock().unwrap().push((task, Instant::now()));
            return Err(LlmError::Other(e));
        }
        if let Some(args) = self.command.as_ref().filter(|_| results.len() < 1 + usize::from(self.twice)) {
            return Ok(tool("bash", serde_json::from_str(&args.to_string().replace("$TASK", &task)).unwrap()));
        }
        self.outputs.lock().unwrap().extend(results.last().cloned());
        while !self.open.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(tool("finish_task", json!({"summary": format!("Did {task}.")})))
    }

    fn refused(&self) -> usize { self.refused.lock().unwrap().len() }
}

#[async_trait::async_trait]
impl ChatBackend for Model {
    fn provider(&self) -> ProviderId { ProviderId::Custom("mock".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(mlc_llm::mock::mock_models(&self.provider())) }
    async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> { Ok(Box::pin(futures::stream::iter(self.0.answer(req).await?.into_iter().map(Ok)))) }
}

/// A Mac with this much left.
struct FakeMac {
    memory: AtomicU64,
    disk: AtomicU64,
}

impl FakeMac {
    fn new(memory: u64, disk: u64) -> Arc<Self> { Arc::new(Self { memory: AtomicU64::new(memory), disk: AtomicU64::new(disk) }) }
}

impl Mac for FakeMac {
    fn memory(&self) -> Option<MemoryNow> { Some(MemoryNow { pressed: false, free: self.memory.load(Ordering::SeqCst) }) }
    fn disk_free(&self, _: &Path) -> Option<u64> { Some(self.disk.load(Ordering::SeqCst)) }
    fn cores(&self) -> usize { 8 }
    fn ram(&self) -> u64 { 64 * GB }
}

// ───────────────────────────────── a daemon ─────────────────────────────────

struct Fx {
    d: DaemonHandle,
    c: Client,
    cat: CategoryId,
    boss: AgentInfo,
    swarm: Arc<Swarm>,
    cfg: DaemonConfig,
    _home: tempfile::TempDir,
}

impl Fx {
    async fn start(swarm: Swarm, set: impl FnOnce(&mut DaemonConfig)) -> Fx {
        static HOME: OnceLock<PathBuf> = OnceLock::new();
        HOME.get_or_init(|| {
            let home = tempfile::Builder::new().prefix("mlcwrenv").tempdir().unwrap().keep();
            // SAFETY: once, before the first daemon of this binary starts.
            unsafe { std::env::set_var("MLC_HOME", &home) };
            home
        });
        let swarm = Arc::new(swarm);
        let home = tempfile::Builder::new().prefix("mlcwr").tempdir().unwrap();
        let dir = home.path().canonicalize().unwrap();
        let root = dir.join("proj");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("README.md"), "# demo\n").unwrap();
        let mut cfg = DaemonConfig::with_data_dir(dir.join("h"));
        cfg.extra_backends = vec![Backend::Chat(Arc::new(Model(swarm.clone())))];
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.chordinator = false;
        cfg.claude_binary = Some(dir.join("no-claude-here"));
        cfg.swarm.ramp = Duration::from_millis(50);
        cfg.swarm.settling = Duration::from_millis(50);
        cfg.swarm.apart = Duration::from_millis(20);
        cfg.swarm.crashed = Duration::from_millis(100);
        cfg.swarm.gather = Duration::from_millis(300);
        set(&mut cfg);
        let d = Daemon::start(cfg.clone()).await.unwrap();
        let c = Client::connect(d.socket_path(), "room").await.unwrap();
        let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root }).await.unwrap() else { panic!() };
        let boss = agent(&c, cat.id, "boss", Some(PRAGMA)).await;
        Fx { d, c, cat: cat.id, boss, swarm, cfg, _home: home }
    }

    /// mlcd stops and starts again.
    async fn restart(self) -> Fx {
        let Fx { d, c, cat, boss, swarm, cfg, _home } = self;
        drop(c);
        d.shutdown().await;
        drop(d);
        let d = Daemon::start(cfg.clone()).await.unwrap();
        let c = Client::connect(d.socket_path(), "room").await.unwrap();
        Fx { d, c, cat, boss, swarm, cfg, _home }
    }

    async fn set(&self, key: &str, value: Value) { self.c.call(Request::SetSetting { key: key.into(), value }).await.unwrap(); }

    /// The commands of every agent may write there. (On Linux each has a `/tmp` of its own, whatever `sandbox` says.)
    async fn grant(&self, dir: &std::path::Path) {
        let signature = format!("write {}", dir.canonicalize().unwrap().display());
        self.c.call(Request::AddApproval { scope: PermissionScope::Global, agent: None, category: None, signature }).await.unwrap();
    }

    /// One phase of `n` tasks that change nothing.
    async fn run(&self, n: usize) { self.run_for(&self.boss, n).await }

    async fn run_for(&self, boss: &AgentInfo, n: usize) {
        let tasks: Vec<Value> = (0..n)
            .map(|i| {
                json!({
                    "name": format!("t{i:02}"),
                    "goal": format!("The question number {i} of this project is answered."),
                    "task": format!("Find out the answer to the question number {i} of this project and report it; change no file for it."),
                    "acceptance": format!("The report answers the question number {i}."),
                    "effort": "low"
                })
            })
            .collect();
        let spec: WorkflowSpec = serde_json::from_value(json!({"name": "swarm", "goal": "Every question about the project is answered.", "phases": [{"name": "ask", "goal": "Every question is answered.", "tasks": tasks}]})).unwrap();
        self.c.call(Request::StartWorkflow { category: self.cat, spec, owner: Some(boss.id) }).await.unwrap();
    }

    async fn workflow(&self) -> WorkflowStatus {
        let Response::Workflows(l) = self.c.call(Request::ListWorkflows { category: None }).await.unwrap() else { panic!() };
        l.into_iter().next().expect("a workflow")
    }

    async fn agents(&self) -> Vec<AgentInfo> {
        let Response::Agents(l) = self.c.call(Request::ListAgents { category: Some(self.cat) }).await.unwrap() else { panic!() };
        l
    }

    async fn until(&self, what: &str, done: impl Fn(&WorkflowStatus) -> bool) -> WorkflowStatus {
        let started = Instant::now();
        loop {
            let w = self.workflow().await;
            if done(&w) {
                return w;
            }
            assert!(started.elapsed() < WAIT, "never happened: {what}\n{w:#?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// It ends well: every task done by its first agent.
    async fn ends_done(self, n: usize) {
        self.swarm.open.store(true, Ordering::SeqCst);
        let w = self.until("the end", |w| w.state.is_finished()).await;
        assert_eq!((w.state, w.progress()), (WorkflowState::Done, (n, n)), "{:#?}", w.report);
        assert!(w.tasks().all(|t| t.tried.is_empty()), "{w:#?}");
        assert_eq!((w.waiting, w.pace, w.paused), (None, None, None));
        self.d.shutdown().await;
    }
}

async fn agent(c: &Client, category: CategoryId, name: &str, effort: Option<&str>) -> AgentInfo {
    let spec = AgentSpec {
        name: name.into(),
        provider: ProviderId::Custom("mock".into()),
        model: "mock-vision".into(),
        system_prompt: None,
        permission_mode: PermissionMode::FullAuto,
        reasoning_effort: effort.map(str::to_string),
        tuning: Default::default(),
    };
    let Response::Agent(a) = c.call(Request::SpawnAgent { category, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() else { panic!() };
    a
}

fn running(w: &WorkflowStatus) -> usize { w.tasks().filter(|t| t.state == TaskState::Running).count() }

// ───────────────────────────────── room ─────────────────────────────────

/// The online cap is the owner's agents' business: a workflow runs ten beside it, and turns none of them off.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ten_work_at_once_under_a_cap_of_two_and_nobody_is_turned_off() {
    let f = Fx::start(Swarm::default(), |_| {}).await;
    f.set(mlc_protocol::lifecycle::MAX_ONLINE_SETTING, json!(2)).await;
    f.set(settings::SPAWN_MAX_LIVE, json!(2)).await;
    let other = agent(&f.c, f.cat, "other", None).await;
    f.run(10).await;
    f.until("ten work", |w| running(w) == 10).await;
    let on: HashSet<AgentId> = f.agents().await.iter().filter(|a| a.state != AgentState::Stopped).map(|a| a.id).collect();
    assert_eq!(on.len(), 12);
    assert!(on.contains(&other.id) && on.contains(&f.boss.id));
    // The cap still holds for the owner's own: a third one turns the least recently active of them off, and no worker.
    let third = agent(&f.c, f.cat, "third", None).await;
    let agents = f.agents().await;
    assert_eq!(agents.iter().filter(|a| a.meta.workflow.is_none() && a.state != AgentState::Stopped).count(), 2);
    assert!(agents.iter().any(|a| a.id == third.id && a.state != AgentState::Stopped));
    assert_eq!(agents.iter().filter(|a| a.meta.workflow.is_some() && a.state != AgentState::Stopped).count(), 10);
    f.ends_done(10).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_swarm_starts_eight_at_a_time() {
    let f = Fx::start(Swarm::default(), |c| c.swarm.ramp = Duration::from_secs(3)).await;
    f.run(12).await;
    let w = f.until("eight work", |w| running(w) == 8 && w.pace.is_some()).await;
    assert_eq!(w.pace.as_deref(), Some("8 of 40 at once: more agents start step by step."));
    assert_eq!(w.waiting, None, "eight of them move");
    let w = f.until("all twelve", |w| running(w) == 12).await;
    assert_eq!(w.progress(), (0, 12));
    f.until("nothing holds it back", |w| w.pace.is_none()).await;
    f.ends_done(12).await;
}

/// All workflows together have 64 agents at work at most.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_big_swarms_share_sixty_four_places() {
    let f = Fx::start(Swarm::default(), |_| {}).await;
    f.set(settings::PRAGMA_MAX_PARALLEL, json!(64)).await;
    f.set(settings::PRAGMA_REVIEW_ROUNDS, json!(0)).await;
    let second = agent(&f.c, f.cat, "second", Some(PRAGMA)).await;
    f.run(40).await;
    f.until("all of the first", |w| running(w) == 40).await;
    f.run_for(&second, 40).await;
    let full = |w: &WorkflowStatus| w.pace.as_deref() == Some("24 of 64 at once: 64 agents of workflows work already.");
    f.until("the second is full", |w| w.owner == Some(second.id) && full(w)).await;
    f.swarm.open.store(true, Ordering::SeqCst);
    // `workflow()` is the newest one: the second goes on in the places of the first.
    f.ends_done(40).await;
}

/// No memory: one agent always works, and the card says why there are not more. With memory again they start by themselves.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mac_without_memory_runs_one_at_a_time_and_says_so() {
    let mac = FakeMac::new(GB, 500 * GB);
    let f = Fx::start(Swarm::default(), |c| c.mac = mac.clone()).await;
    f.run(4).await;
    let w = f.until("one works", |w| running(w) == 1 && w.pace.is_some()).await;
    assert_eq!(w.pace.as_deref(), Some("1 of 40 at once: this Mac has no memory for more."));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(running(&f.workflow().await), 1);
    mac.memory.store(32 * GB, Ordering::SeqCst);
    f.until("all four", |w| running(w) == 4).await;
    f.ends_done(4).await;
}

/// Agents finish while nobody new may start: every status that is announced has the number of those that work in it, however
/// long the engine needs to look at them all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_number_at_work_is_true_in_every_status() {
    let mac = FakeMac::new(64 * GB, 500 * GB);
    let f = Fx::start(Swarm::default(), |c| c.mac = mac.clone()).await;
    f.run(30).await;
    f.until("some work", |w| running(w) >= 8).await;
    mac.memory.store(GB, Ordering::SeqCst);
    f.until("it says why no more start", |w| w.pace.as_deref().is_some_and(|p| p.ends_with("this Mac has no memory for more."))).await;
    let mut events = f.d.subscribe();
    f.swarm.open.store(true, Ordering::SeqCst);
    loop {
        let ev = tokio::time::timeout(WAIT, events.recv()).await.expect("they finish");
        let Ok(Event::WorkflowChanged(w)) = ev else { continue };
        if w.state.is_finished() {
            break;
        }
        let at_work = w.tasks().filter(|t| t.state == TaskState::Running && !t.queued && t.step == TaskStep::Work).count();
        if let Some(p) = &w.pace {
            assert_eq!(p.split(' ').next(), Some(at_work.to_string().as_str()), "{p}");
        }
    }
    f.ends_done(30).await;
}

/// Little disk: one at a time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_disk_holds_a_swarm_back() {
    let mac = FakeMac::new(64 * GB, 12 * GB);
    let f = Fx::start(Swarm::default(), |c| c.mac = mac.clone()).await;
    f.run(3).await;
    let w = f.until("one works", |w| running(w) == 1 && w.pace.is_some()).await;
    assert_eq!(w.pace.as_deref(), Some("1 of 40 at once: only 12 GB of the disk are free."));
    mac.disk.store(100 * GB, Ordering::SeqCst);
    f.until("all three", |w| running(w) == 3).await;
    f.ends_done(3).await;
}

// ───────────────────────────────── builds ─────────────────────────────────

/// Five agents build, two at a time: nobody's command runs out of time while it waits, the task says what it waits for,
/// and an agent of the owner does not wait at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn builds_take_turns_and_the_owners_agents_do_not_wait() {
    // `make` with a makefile of its own: it says when it begins and ends.
    let home = tempfile::Builder::new().prefix("mlcwrmk").tempdir().unwrap();
    let (mk, log) = (home.path().join("Makefile"), home.path().join("log"));
    std::fs::write(&mk, format!("all:\n\t@echo B >> {0}\n\t@sleep 2\n\t@echo E >> {0}\n\t@echo jobs $$CARGO_BUILD_JOBS incremental $$CARGO_INCREMENTAL\nmine:\n\t@echo M >> {0}\n", log.display())).unwrap();
    let command = format!("make -s -f {} all", mk.display());
    let swarm = Swarm { command: Some(json!({"command": command, "timeout_secs": 5})), ..Swarm::default() };
    let f = Fx::start(swarm, |c| c.mac = FakeMac::new(64 * GB, 500 * GB)).await;
    f.grant(home.path()).await;
    f.set(settings::PRAGMA_BUILDS, json!(2)).await;
    let mine = agent(&f.c, f.cat, "mine", None).await;
    f.run(5).await;
    let w = f.until("somebody waits", |w| w.tasks().filter(|t| t.note.as_deref() == Some("waits for its turn to build")).count() == 3).await;
    assert_eq!(running(&w), 5);
    // Were it in the queue, it would come after the three that wait.
    let quick = json!({"command": format!("make -s -f {} mine", mk.display())});
    let Response::ToolOutput(o) = f.c.call(Request::InvokeTool { agent: mine.id, name: "bash".into(), input: quick }).await.unwrap() else { panic!() };
    assert!(!o.is_error, "{o:?}");
    let swarm = f.swarm.clone();
    f.until("nobody waits", |w| w.tasks().all(|t| t.note.is_none()) && swarm.outputs.lock().unwrap().len() == 5).await;
    let (mut now, mut most) = (0, 0);
    let log = std::fs::read_to_string(&log).unwrap();
    assert!(log.find('M').unwrap() < log.rfind('B').unwrap(), "the owner's agent waited: {log}");
    for l in log.lines().filter(|l| *l != "M") {
        now = if l == "B" { now + 1 } else { now - 1 };
        most = most.max(now);
    }
    assert_eq!((now, most), (0, 2), "two at once, and each one ended");
    for o in swarm.outputs.lock().unwrap().iter() {
        assert!(o.contains("jobs 4 incremental 0") && !o.contains("timed out"), "{o}");
    }
    f.ends_done(5).await;
}

/// `run_code` takes its turn for the commands that take one in `bash`: here `go run`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_program_that_is_compiled_takes_a_turn_to_build() {
    let f = Fx::start(Swarm::default(), |_| {}).await;
    f.set(settings::PRAGMA_BUILDS, json!(1)).await;
    f.run(2).await;
    let w = f.until("both work", |w| running(w) == 2).await;
    let agents: Vec<AgentId> = w.tasks().filter_map(|t| t.agent).collect();
    let home = tempfile::Builder::new().prefix("mlcwrgo").tempdir().unwrap();
    let (go, log) = (home.path().join("go"), home.path().join("log"));
    std::fs::write(&go, format!("#!/bin/sh\necho B >> {0}\nsleep 2\necho E >> {0}\n", log.display())).unwrap();
    std::fs::set_permissions(&go, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    f.grant(home.path()).await;
    let run = |agent: AgentId| f.c.call(Request::InvokeTool { agent, name: "run_code".into(), input: json!({"title": "Try it", "language": "go", "code": "package main", "interpreter": go}) });
    let waits = f.until("one waits for its turn", |w| w.tasks().filter(|t| t.note.as_deref() == Some("waits for its turn to build")).count() == 1);
    let (a, b, _) = tokio::join!(run(agents[0]), run(agents[1]), waits);
    for o in [a, b] {
        assert!(matches!(&o, Ok(Response::ToolOutput(o)) if !o.is_error), "{o:?}");
    }
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "B\nE\nB\nE\n", "one after the other");
    f.ends_done(2).await;
}

/// Claude Code asks before it runs a command: the answer comes when it may build. A turn it never used comes back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_code_waits_for_its_turn_in_the_answer() {
    let f = Fx::start(Swarm::default(), |_| {}).await;
    f.set(settings::PRAGMA_BUILDS, json!(1)).await;
    f.run(2).await;
    let w = f.until("both work", |w| running(w) == 2).await;
    let agents: Vec<AgentId> = w.tasks().filter_map(|t| t.agent).collect();
    let ask = |agent: AgentId, command: &'static str| f.c.call(Request::AuthorizeTool { agent, name: "Bash".into(), input: json!({"command": command}) });
    let allowed = |r: Result<Response, _>| matches!(r, Ok(Response::Authorization { allow: true, .. }));
    let began = Instant::now();
    assert!(allowed(ask(agents[0], "cargo build").await) && allowed(ask(agents[1], "ls").await));
    assert!(began.elapsed() < Duration::from_secs(5));
    let (second, _) = tokio::join!(ask(agents[1], "cargo test"), f.until("the second waits", |w| w.tasks().filter(|t| t.note.is_some()).count() == 1));
    assert!(allowed(second) && began.elapsed() > Duration::from_secs(5), "it did not wait: {:?}", began.elapsed());
    f.ends_done(2).await;
}

/// Nobody sees the end of a command that Claude Code runs. When its agent does not leave the tool, the turn comes back after
/// `SwarmTimes::build_slot`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_lent_to_claude_code_comes_back_when_the_command_never_ends() {
    let busy = Swarm { command: Some(json!({"command": "echo busy; sleep 14"})), ..Swarm::default() };
    let f = Fx::start(busy, |cfg| cfg.swarm.build_slot = Duration::from_secs(4)).await;
    f.set(settings::PRAGMA_BUILDS, json!(1)).await;
    f.run(2).await;
    let w = f.until("both work", |w| running(w) == 2).await;
    let agents: Vec<AgentId> = w.tasks().filter_map(|t| t.agent).collect();
    let runs = async || f.agents().await.iter().filter(|a| agents.contains(&a.id) && matches!(a.state, AgentState::RunningTool { .. })).count();
    let since = Instant::now();
    while runs().await < 2 {
        assert!(since.elapsed() < WAIT, "{:#?}", f.agents().await);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let ask = |agent: AgentId, command: &'static str| f.c.call(Request::AuthorizeTool { agent, name: "Bash".into(), input: json!({"command": command}) });
    let allowed = |r: Result<Response, _>| matches!(r, Ok(Response::Authorization { allow: true, .. }));
    let began = Instant::now();
    assert!(allowed(ask(agents[0], "cargo build").await));
    assert!(allowed(ask(agents[1], "cargo test").await));
    assert!(began.elapsed() > Duration::from_secs(3), "it did not wait: {:?}", began.elapsed());
    assert_eq!(runs().await, 2, "the first one is still in its tool after {:?}", began.elapsed());
    f.ends_done(2).await;
}

// ───────────────────────────────── a provider that does not answer ─────────────────────────────────

/// Eight agents lose their provider. One of them tries again now and then; when it is answered all go on. No task has
/// used up an agent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_outage_is_waited_out_by_one_probe_at_a_time() {
    let swarm = Swarm { broken: Mutex::new(Some("API Error: 529 overloaded".into())), command: Some(json!({"command": "echo $TASK"})), ..Swarm::default() };
    let f = Fx::start(swarm, |c| c.swarm.probe_after_ms = |_| 700).await;
    f.run(8).await;
    let w = f.until("it waits for the provider", |w| running(w) > 0 && w.waiting.as_ref().is_some_and(|w| w.kind == WaitKind::Provider)).await;
    assert!(w.waiting.unwrap().text.starts_with("custom:mock does not answer (API Error: 529 overloaded"));
    let at = |n: usize| f.swarm.refused.lock().unwrap().get(n).cloned();
    // Whoever had started was refused; from then on one request at a time, and the workflow has not given up.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let first = f.swarm.refused();
    assert!((1..=8).contains(&first), "{first}");
    let started = Instant::now();
    while f.swarm.refused() < first + 3 {
        assert!(started.elapsed() < WAIT, "nobody tries again");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for n in first..first + 2 {
        let gap = at(n + 1).unwrap().1.duration_since(at(n).unwrap().1);
        assert!(gap >= Duration::from_millis(600), "probe {n}: {gap:?}");
    }
    *f.swarm.broken.lock().unwrap() = None;
    f.until("all eight work", |w| running(w) == 8 && w.waiting.is_none()).await;
    f.ends_done(8).await;
}

/// mlcd restarts during an outage: it is still one, nobody is brought back all at once, and it ends as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_outage_survives_a_restart() {
    let swarm = Swarm { broken: Mutex::new(Some("API Error: 529 overloaded".into())), command: Some(json!({"command": "echo $TASK"})), ..Swarm::default() };
    let f = Fx::start(swarm, |c| c.swarm.probe_after_ms = |_| 2_000).await;
    f.run(4).await;
    f.until("it waits for the provider", |w| w.waiting.as_ref().is_some_and(|w| w.kind == WaitKind::Provider)).await;
    let f = f.restart().await;
    let before = f.swarm.refused();
    tokio::time::sleep(Duration::from_millis(3_000)).await;
    assert!(f.swarm.refused() <= before + 2, "{} requests after the restart", f.swarm.refused() - before);
    *f.swarm.broken.lock().unwrap() = None;
    f.until("all four work", |w| running(w) == 4 && w.waiting.is_none()).await;
    f.ends_done(4).await;
}

/// The owner lowers the limit while the provider does not answer: when it answers again no more than two go on, and the
/// others after them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_an_outage_only_as_many_go_on_as_may() { two_go_on_after_an_outage(false).await; }

/// The same when mlcd restarts during the outage.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_an_outage_and_a_restart_only_as_many_go_on_as_may() { two_go_on_after_an_outage(true).await; }

async fn two_go_on_after_an_outage(restart: bool) {
    let f = Fx::start(Swarm { command: Some(json!({"command": "sleep 2 && echo $TASK"})), twice: true, ..Swarm::default() }, |c| c.swarm.probe_after_ms = |_| 1_000).await;
    f.run(6).await;
    f.until("all six were asked", |_| f.swarm.calls.lock().unwrap().len() == 6).await;
    *f.swarm.broken.lock().unwrap() = Some("API Error: 529 overloaded".into());
    let w = f.until("it waits for the provider", |w| running(w) == 6 && w.waiting.as_ref().is_some_and(|w| w.kind == WaitKind::Provider)).await;
    f.c.call(Request::SteerWorkflow { id: w.id, action: WorkflowAction::Limits { max_parallel: Some(2), budget_micro_usd: None } }).await.unwrap();
    let f = if restart { f.restart().await } else { f };
    *f.swarm.broken.lock().unwrap() = None;
    let at_work = |f: &Fx| f.swarm.outputs.lock().unwrap().len();
    f.until("two go on", |_| at_work(&f) >= 2).await;
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    let w = f.workflow().await;
    assert_eq!((at_work(&f), w.tasks().filter(|t| t.queued).count(), w.waiting), (2, 4, None));
    f.ends_done(6).await;
}

/// A key that is refused: it pauses at once, for the owner. When he has set it right the same agents go on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_key_pauses_it_for_the_owner() {
    let swarm = Swarm { broken: Mutex::new(Some("unauthorized: invalid api key".into())), ..Swarm::default() };
    let f = Fx::start(swarm, |_| {}).await;
    f.run(3).await;
    let w = f.until("it is paused", |w| w.paused.is_some()).await;
    let p = w.paused.unwrap();
    assert_eq!(p.by, PausedBy::Setup);
    assert!(p.why.contains("custom:mock refuses its agents") && p.why.contains("resume"), "{}", p.why);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let calls = f.swarm.refused();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(f.swarm.refused(), calls, "nobody is asked while it is paused");
    let id = w.id.clone();
    // Not set right yet: it pauses again.
    f.c.call(Request::SteerWorkflow { id: id.clone(), action: WorkflowAction::Resume }).await.unwrap();
    let started = Instant::now();
    while f.swarm.refused() == calls || f.workflow().await.paused.is_none() {
        assert!(started.elapsed() < WAIT, "it did not try the key again");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Who had been refused already says so before the key is right: that would pause it once more.
    while f.agents().await.iter().any(|a| a.meta.workflow.is_some() && a.state.lifecycle() == mlc_protocol::lifecycle::Lifecycle::Busy) {
        assert!(started.elapsed() < WAIT, "somebody works while it is paused");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    *f.swarm.broken.lock().unwrap() = None;
    f.c.call(Request::SteerWorkflow { id, action: WorkflowAction::Resume }).await.unwrap();
    f.until("all three work", |w| running(w) == 3 && w.paused.is_none()).await;
    f.ends_done(3).await;
}
