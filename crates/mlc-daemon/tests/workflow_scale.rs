//! Workflows under load and at every limit (docs/specs/pragma.md §4), against a real in-process daemon and a scripted
//! `custom:mock`: big swarms, two orchestrators at once, the project live limit, the online cap and `max_parallel`,
//! workers held by a provider's limit, settings changed while it runs, huge texts, and the workers' model preset.
//!
//! Every test ends in [`Run::nothing_left`]: nothing runs, nothing waits, no model is called any more.
//! A test states the right behaviour; one that fails is a bug of the engine, not of the test.

use futures::stream::BoxStream;
use mlc_client::Client;
use mlc_daemon::usage::testing;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_llm::{Backend, ChatBackend, ChatEvent, ChatRequest, Content, LlmError, LlmResult, Role, StopReason};
use mlc_protocol::tuning::settings;
use mlc_protocol::usage::HoldReason;
use mlc_protocol::*;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

const WAIT: Duration = Duration::from_secs(60);
const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;

// ───────────────────────────────── the scripted model ─────────────────────────────────

/// A worker as the model sees it: its workflow and its task.
type Key = (String, String);

/// A request that fails instead of being answered.
#[derive(Clone, Copy)]
enum Fault {
    /// A usage limit that resets after this many ms: holds the whole account.
    Limit(u64),
    /// A plain 429 without a hint: pauses this agent for a minute.
    Rate,
    /// The connection breaks off: pauses this agent for a minute too.
    Drop,
    /// This request is answered.
    None,
}

#[derive(Default)]
struct Seen {
    /// Requests by worker (`("", <orchestrator>)` for an orchestrator).
    calls: BTreeMap<Key, usize>,
    /// The model each worker's requests named.
    models: BTreeMap<Key, String>,
    /// The first message of each worker.
    tasks: BTreeMap<Key, String>,
    /// Workers that were asked something and have not finished.
    open: HashSet<Key>,
    /// The most workers open at once, per workflow and in all.
    peak: HashMap<String, usize>,
    peak_all: usize,
}

/// Plays every agent. A worker writes `out/<task>.md`, commits it (every second one leaves that to `finish_task`) and
/// finishes. An orchestrator runs the plan its owner names ("run plan x") and says what it hears back.
#[derive(Default)]
struct Swarm {
    plans: Mutex<HashMap<String, Value>>,
    /// What the next requests of a task run into.
    faults: Mutex<HashMap<String, Vec<Fault>>>,
    /// A task's finish waits for a permit.
    gates: Mutex<HashMap<String, Arc<Semaphore>>>,
    summaries: Mutex<HashMap<String, String>>,
    /// Every answer of a worker takes this long.
    pace: Mutex<Duration>,
    seen: Mutex<Seen>,
}

fn call(name: &str, args: Value) -> Vec<ChatEvent> {
    vec![ChatEvent::ToolCall { call_id: format!("c-{name}"), name: name.into(), arguments: args.to_string() }, ChatEvent::Done { stop: StopReason::ToolUse }]
}

fn say(text: &str) -> Vec<ChatEvent> { vec![ChatEvent::TextDelta { text: text.into() }, ChatEvent::Done { stop: StopReason::EndTurn }] }

fn between<'a>(s: &'a str, a: &str, b: &str) -> Option<&'a str> {
    let rest = &s[s.find(a)? + a.len()..];
    Some(&rest[..rest.find(b)?])
}

fn file_of(task: &str) -> String { format!("out/{task}.md") }

fn content_of(workflow: &str, task: &str) -> String { format!("{task} of {workflow}\n") }

impl Swarm {
    fn new() -> Arc<Self> { Arc::new(Self::default()) }

    fn plan(&self, name: &str, plan: Value) { self.plans.lock().insert(name.into(), plan); }

    fn gate(&self, task: &str) -> Arc<Semaphore> {
        let g = Arc::new(Semaphore::new(0));
        self.gates.lock().insert(task.into(), g.clone());
        g
    }

    fn fault(&self, task: &str, faults: &[Fault]) { self.faults.lock().insert(task.into(), faults.to_vec()); }

    fn calls(&self) -> usize { self.seen.lock().calls.values().sum() }

    fn worker_calls(&self) -> usize { self.seen.lock().calls.iter().filter(|(k, _)| !k.0.is_empty()).map(|(_, n)| n).sum() }

    fn calls_of(&self, task: &str) -> usize { self.seen.lock().calls.iter().filter(|(k, _)| k.1 == task).map(|(_, n)| n).sum() }

    fn started(&self, task: &str) -> bool { self.calls_of(task) > 0 }

    async fn worker(&self, key: Key, first: String, model: String, step: usize) -> LlmResult<Vec<ChatEvent>> {
        {
            let mut s = self.seen.lock();
            *s.calls.entry(key.clone()).or_default() += 1;
            s.models.insert(key.clone(), model);
            s.tasks.entry(key.clone()).or_insert(first);
            s.open.insert(key.clone());
            let (mine, all) = (s.open.iter().filter(|k| k.0 == key.0).count(), s.open.len());
            let p = s.peak.entry(key.0.clone()).or_default();
            *p = (*p).max(mine);
            s.peak_all = s.peak_all.max(all);
        }
        let pace = *self.pace.lock();
        if !pace.is_zero() {
            tokio::time::sleep(pace).await;
        }
        let fault = self.faults.lock().get_mut(&key.1).filter(|f| !f.is_empty()).map(|f| f.remove(0));
        let error = match fault {
            Some(Fault::Limit(ms)) => Some(LlmError::RateLimited { message: "usage limit reached".into(), retry_after_ms: Some(ms) }),
            Some(Fault::Rate) => Some(LlmError::Http { status: 429, body: "too many requests".into() }),
            Some(Fault::Drop) => Some(LlmError::Transport("connection reset by peer".into())),
            Some(Fault::None) | None => None,
        };
        if let Some(e) = error {
            self.seen.lock().open.remove(&key);
            return Err(e);
        }
        let (workflow, task) = (&key.0, &key.1);
        // Every second worker commits by itself; the others leave it to finish_task.
        let commits = task.bytes().last().is_some_and(|b| b % 2 == 0);
        if step == 0 {
            return Ok(call("write_file", json!({"path": file_of(task), "content": content_of(workflow, task)})));
        }
        if step == 1 && commits {
            return Ok(call("commit", json!({"message": format!("{task} is written")})));
        }
        let gate = self.gates.lock().get(task).cloned();
        if let Some(g) = gate {
            g.acquire().await.expect("the gate is open").forget();
        }
        let summary = self.summaries.lock().get(task).cloned().unwrap_or_else(|| format!("Wrote {}.", file_of(task)));
        self.seen.lock().open.remove(&key);
        Ok(call("finish_task", json!({"summary": summary})))
    }

    async fn answer(&self, req: ChatRequest) -> LlmResult<Vec<ChatEvent>> {
        let text = |t: &mlc_llm::Turn| t.content.iter().filter_map(|c| match c { Content::Text { text } => Some(text.as_str()), _ => None }).collect::<Vec<_>>().join("\n");
        let step = req.turns.iter().flat_map(|t| &t.content).filter(|c| matches!(c, Content::ToolResult { .. })).count();
        let first = req.turns.iter().filter(|t| t.role == Role::User).map(text).find(|t| t.contains("Task from @") && t.contains("(workflow \""));
        if let Some(first) = first {
            let key = (between(&first, "(workflow \"", "\"").unwrap().to_string(), between(&first, ", task \"", "\")").unwrap().to_string());
            return self.worker(key, first, req.model, step).await;
        }
        // An orchestrator.
        *self.seen.lock().calls.entry((String::new(), "boss".into())).or_default() += 1;
        let last = req.turns.last().expect("a turn");
        if let Some(out) = last.content.iter().rev().find_map(|c| match c { Content::ToolResult { output, .. } => Some(output.clone()), _ => None }) {
            return Ok(say(&format!("tool said: {out}")));
        }
        let words = text(last);
        if let Some(p) = words.rsplit("run plan ").next().filter(|_| words.contains("run plan ")) {
            let name: String = p.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
            let plan = self.plans.lock().get(&name).cloned().unwrap_or_else(|| panic!("no plan {name}"));
            return Ok(call("run_workflow", plan));
        }
        Ok(say(if words.contains("Workflow \"") { "I have the report." } else { "Noted." }))
    }
}

/// The swarm behind a provider name.
struct Model {
    provider: ProviderId,
    swarm: Arc<Swarm>,
}

#[async_trait::async_trait]
impl ChatBackend for Model {
    fn provider(&self) -> ProviderId { self.provider.clone() }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> {
        let mut all = mlc_llm::mock::mock_models(&self.provider);
        let mut mute = all[1].clone();
        (mute.id, mute.caps.tools) = ("no-tools".into(), Some(false));
        let mut painter = all[1].clone();
        (painter.id, painter.caps.tools, painter.caps.output_modalities) = ("painter".into(), Some(false), vec!["image".into()]);
        all.extend([mute, painter]);
        Ok(all)
    }
    async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
        let out = self.swarm.answer(req).await?;
        Ok(Box::pin(futures::stream::iter(out.into_iter().map(Ok))))
    }
}

// ───────────────────────────────── plans ─────────────────────────────────

fn task(name: &str) -> Value {
    json!({
        "name": name,
        "goal": format!("The part {name} is written down."),
        "task": format!("Write the part {name} of this project into out/{name}.md, one line for each thing, and touch no other file."),
        "acceptance": format!("out/{name}.md exists and names its part."),
        "effort": "low"
    })
}

fn names(prefix: &str, from: usize, n: usize) -> Vec<String> { (from..from + n).map(|i| format!("{prefix}{i:02}")).collect() }

/// A plan whose phases have these tasks.
fn plan(name: &str, phases: &[Vec<String>]) -> Value {
    let phases: Vec<Value> = phases
        .iter()
        .enumerate()
        .map(|(i, t)| json!({"name": format!("p{}", i + 1), "goal": "Every part of this phase is written down.", "tasks": t.iter().map(|t| task(t)).collect::<Vec<_>>()}))
        .collect();
    json!({"name": name, "goal": "Every part of the project is written down.", "phases": phases})
}

// ───────────────────────────────── a daemon ─────────────────────────────────

fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcws").tempdir().unwrap().keep();
        // SAFETY: set once, before any daemon starts, in this test binary only.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
        dir.canonicalize().unwrap()
    })
}

struct Run {
    d: DaemonHandle,
    c: Client,
    cat: CategoryId,
    swarm: Arc<Swarm>,
    dir: PathBuf,
}

/// The most agents seen online at once: workers, and everybody.
#[derive(Default, Debug)]
struct Peak {
    workers: usize,
    all: usize,
}

fn online(a: &AgentInfo) -> bool { !matches!(a.state, AgentState::Stopped | AgentState::Finished { .. }) }

impl Run {
    async fn start(swarm: Arc<Swarm>, files: usize) -> Self {
        let dir = tempfile::Builder::new().prefix("t").tempdir_in(home()).unwrap().keep();
        let project = dir.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("README.md"), "# demo\n").unwrap();
        for i in 0..files {
            let p = project.join(format!("src/m{:02}/f{i:04}.rs", i % 40));
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, format!("pub fn f{i}() -> usize {{ {i} }}\n").repeat(20)).unwrap();
        }
        let mut cfg = DaemonConfig::with_data_dir(dir.join("h"));
        cfg.extra_backends = ["mock", "other"].map(|p| Backend::Chat(Arc::new(Model { provider: ProviderId::Custom(p.into()), swarm: swarm.clone() }))).to_vec();
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.chordinator = false;
        cfg.claude_binary = Some(dir.join("no-claude-here"));
        let d = Daemon::start(cfg).await.unwrap();
        let c = Client::connect(d.socket_path(), "scale").await.unwrap();
        let Response::Category(cat) = c.call(Request::CreateCategory { name: "demo".into(), root: project }).await.unwrap() else { panic!() };
        Self { d, c, cat: cat.id, swarm, dir }
    }

    async fn set(&self, key: &str, value: Value) { self.c.call(Request::SetSetting { key: key.into(), value }).await.unwrap_or_else(|e| panic!("{key}: {e:?}")); }

    /// Room for `n` workers at once, everywhere.
    async fn room_for(&self, n: u32) {
        self.set(settings::PRAGMA_MAX_PARALLEL, json!(n.min(16))).await;
        self.set(settings::SPAWN_MAX_LIVE, json!(n)).await;
        self.set(mlc_protocol::lifecycle::MAX_ONLINE_SETTING, json!(n + 8)).await;
    }

    async fn boss(&self, name: &str) -> AgentInfo {
        let spec = AgentSpec {
            name: name.into(),
            provider: ProviderId::Custom("mock".into()),
            model: "mock-vision".into(),
            system_prompt: None,
            permission_mode: PermissionMode::FullAuto,
            reasoning_effort: Some(PRAGMA.into()),
            tuning: Default::default(),
        };
        let Response::Agent(a) = self.c.call(Request::SpawnAgent { category: self.cat, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() else { panic!() };
        a
    }

    async fn send(&self, to: &AgentInfo, text: &str) { self.c.call(Request::SendMessage { room: to.room, text: text.into() }).await.unwrap(); }

    async fn workflows(&self) -> Vec<WorkflowStatus> {
        let Response::Workflows(l) = self.c.call(Request::ListWorkflows { category: Some(self.cat) }).await.unwrap() else { panic!() };
        l
    }

    async fn workflow(&self, name: &str) -> Option<WorkflowStatus> { self.workflows().await.into_iter().find(|w| w.name == name) }

    async fn agents(&self) -> Vec<AgentInfo> {
        let Response::Agents(l) = self.c.call(Request::ListAgents { category: Some(self.cat) }).await.unwrap() else { panic!() };
        l
    }

    async fn workers(&self, workflow: &str) -> Vec<AgentInfo> { self.agents().await.into_iter().filter(|a| a.meta.workflow.as_ref().is_some_and(|w| w.id == workflow)).collect() }

    async fn history(&self, room: Room) -> Vec<Message> {
        let Response::Messages(m) = self.c.call(Request::History { room, before: None, limit: 200 }).await.unwrap() else { panic!() };
        m
    }

    /// The reports of workflow `name` in the orchestrator's room.
    async fn reports(&self, boss: &AgentInfo, name: &str) -> Vec<String> {
        let head = format!("Workflow \"{name}\" (");
        self.history(boss.room).await.iter().filter(|m| m.author == Author::System).map(|m| m.text()).filter(|t| t.starts_with(&head)).collect()
    }

    async fn until(&self, what: &str, peak: &mut Peak, f: impl AsyncFnMut(&Self) -> bool) { self.within(WAIT, what, peak, f).await }

    async fn within(&self, time: Duration, what: &str, peak: &mut Peak, mut f: impl AsyncFnMut(&Self) -> bool) {
        let end = Instant::now() + time;
        loop {
            let agents = self.agents().await;
            peak.workers = peak.workers.max(agents.iter().filter(|a| online(a) && a.meta.workflow.is_some()).count());
            peak.all = peak.all.max(agents.iter().filter(|a| online(a)).count());
            if f(self).await {
                return;
            }
            if Instant::now() > end {
                let states: Vec<_> = agents.iter().map(|a| (a.spec.name.clone(), a.state.clone(), a.meta.hold.as_ref().map(|h| h.until_ms))).collect();
                let w: Vec<_> = self.workflows().await.into_iter().map(|w| (w.name.clone(), w.state, w.progress(), w.waiting.clone(), w.report.clone())).collect();
                let mut said = Vec::new();
                for a in agents.iter().filter(|a| a.meta.workflow.is_none()) {
                    said.extend(self.history(a.room).await.iter().rev().take(4).map(|m| m.text().chars().take(600).collect::<String>()));
                }
                panic!("timed out waiting for {what}\nworkflows: {w:#?}\nagents: {states:#?}\nlast words: {said:#?}");
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Wait until the workflow has ended and its orchestrator has answered the report. (Other notices may follow the
    /// answer: under a tight online cap it is turned off right after it.)
    async fn ended(&self, boss: &AgentInfo, name: &str) -> (WorkflowStatus, Peak) {
        let mut peak = Peak::default();
        let head = format!("Workflow \"{name}\" (");
        self.until(&format!("the end of {name}"), &mut peak, async |r| {
            r.workflow(name).await.is_some_and(|w| w.state.is_finished())
                && r.history(boss.room).await.iter().skip_while(|m| m.author != Author::System || !m.text().starts_with(&head)).any(|m| m.author == Author::Agent(boss.id) && m.text().contains("I have the report"))
        })
        .await;
        (self.workflow(name).await.unwrap(), peak)
    }

    /// Everything is over: no workflow runs or waits, no worker is online, no merge is open, and no model is asked.
    async fn nothing_left(self) {
        let mut peak = Peak::default();
        self.until("the workers to be turned off", &mut peak, async |r| r.agents().await.iter().filter(|a| a.meta.workflow.is_some()).all(|a| a.state == AgentState::Stopped)).await;
        let before = self.swarm.calls();
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(self.swarm.calls(), before, "models are still asked after the end");
        for w in self.workflows().await {
            assert!(w.state.is_finished() && w.waiting.is_none(), "{}: {:?} {:?}", w.name, w.state, w.waiting);
        }
        let Response::PendingMerges(m) = self.c.call(Request::PendingMerges { category: self.cat }).await.unwrap() else { panic!() };
        assert!(m.is_empty(), "merges still wait: {m:#?}");
        drop(self.c);
        self.d.shutdown().await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// What is in `out/` of an agent's working copy.
fn out(a: &AgentInfo) -> BTreeSet<String> {
    let Ok(dir) = std::fs::read_dir(a.workdir.join("out")) else { return BTreeSet::new() };
    dir.map(|e| e.unwrap().file_name().to_string_lossy().trim_end_matches(".md").to_string()).collect()
}

/// The orchestrator's branch (its working copy follows it) has exactly these parts, each as its worker wrote it.
fn has_exactly(boss: &AgentInfo, workflow: &str, tasks: &[String]) {
    assert_eq!(out(boss), tasks.iter().cloned().collect::<BTreeSet<_>>(), "the parts on {}'s branch", boss.spec.name);
    for t in tasks {
        assert_eq!(std::fs::read_to_string(boss.workdir.join(file_of(t))).unwrap(), content_of(workflow, t));
    }
}

fn all_done(w: &WorkflowStatus, n: usize) { assert_eq!((w.state, w.progress(), &w.waiting), (WorkflowState::Done, (n, n), &None), "{:#?}", w.report); }

// ───────────────────────────────── big swarms ─────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn forty_workers_sixteen_at_a_time_lose_nothing() {
    let swarm = Swarm::new();
    *swarm.pace.lock() = Duration::from_millis(500);
    let r = Run::start(swarm.clone(), 400).await;
    r.room_for(40).await;
    let boss = r.boss("boss").await;
    // One more in a phase than the contract allows: refused in words the model can act on (how many there are, how many
    // there may be), and nothing starts.
    let (most, wide) = (workflow::MAX_TASKS_PER_PHASE, workflow::MAX_TASKS_PER_PHASE + 1);
    swarm.plan("wide", plan("wide", &[names("w", 0, wide)]));
    r.send(&boss, "run plan wide").await;
    let mut peak = Peak::default();
    r.until("the refusal", &mut peak, async |r| r.history(boss.room).await.iter().any(|m| m.author == Author::Agent(boss.id) && m.text().contains(&wide.to_string()) && m.text().contains(&format!("at most {most}")))).await;
    assert!(r.workflows().await.is_empty());

    let phases = [names("a", 0, 16), names("b", 0, 16), names("c", 0, 8)];
    swarm.plan("big", plan("big", &phases));
    let started = Instant::now();
    r.send(&boss, "run plan big").await;
    let (w, _) = r.ended(&boss, "big").await;
    let took = started.elapsed();
    let phase_ms: Vec<u64> = w
        .phases
        .iter()
        .map(|p| p.tasks.iter().filter_map(|t| t.finished_ms).max().unwrap() - p.tasks.iter().filter_map(|t| t.started_ms).min().unwrap())
        .collect();
    let starts: Vec<u64> = w.phases.iter().map(|p| p.tasks.iter().filter_map(|t| t.started_ms).max().unwrap() - p.tasks.iter().filter_map(|t| t.started_ms).min().unwrap()).collect();
    eprintln!("40 workers: {took:?}; phases {phase_ms:?} ms, first to last start {starts:?} ms, peak {:?}", swarm.seen.lock().peak);

    all_done(&w, 40);
    let all: Vec<String> = phases.concat();
    has_exactly(&boss, "big", &all);
    // One agent per task, each on a branch of its own that has its file.
    let workers = r.workers(&w.id).await;
    assert_eq!(workers.len(), 40);
    assert_eq!(workers.iter().map(|a| a.branch.clone()).collect::<HashSet<_>>().len(), 40);
    for a in &workers {
        assert!(out(a).contains(&a.spec.name), "{} has {:?}", a.spec.name, out(a));
    }
    // A worker of phase 3 started from everything before it.
    let c0 = workers.iter().find(|a| a.spec.name == "c00").unwrap();
    assert_eq!(out(c0).len(), 33);
    // Write, (commit,) finish: nobody was asked twice.
    assert_eq!(swarm.worker_calls(), 20 * 2 + 20 * 3, "{:?}", swarm.seen.lock().calls);
    assert_eq!(swarm.seen.lock().peak["big"], 16, "at most (and really) 16 at once");
    let reports = r.reports(&boss, "big").await;
    assert_eq!(reports.len(), 1);
    assert!(reports[0].contains("is done: 40 of 40 tasks in 3 phases") && reports[0].contains("Everything is on your branch"), "{}", reports[0]);
    for t in &all {
        assert!(reports[0].contains(&format!("- {t} (@{t}): Wrote out/{t}.md.")), "{t} is not in {}", reports[0]);
    }
    // Real work is 1.5 s per worker, so three phases need about five seconds; the rest is Malachite's own.
    assert!(took < Duration::from_secs(20), "took {took:?}");
    r.nothing_left().await;
}

/// Sixteen workers finish in the same instant, none of them has committed: every finish and every file counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_whole_phase_that_finishes_at_once_is_merged_whole() {
    let swarm = Swarm::new();
    let gate = Arc::new(Semaphore::new(0));
    // Odd endings: these workers leave the commit to finish_task.
    let tasks: Vec<String> = (0..16).map(|i| format!("t{i:02}x")).map(|t| t.replace('x', "-1")).collect();
    for t in &tasks {
        swarm.gates.lock().insert(t.clone(), gate.clone());
    }
    let r = Run::start(swarm.clone(), 0).await;
    r.room_for(16).await;
    let boss = r.boss("boss").await;
    swarm.plan("burst", plan("burst", std::slice::from_ref(&tasks)));
    r.send(&boss, "run plan burst").await;
    let mut peak = Peak::default();
    r.until("all sixteen at the gate", &mut peak, async |r| r.swarm.worker_calls() == 32).await;
    gate.add_permits(16);
    let (w, _) = r.ended(&boss, "burst").await;
    all_done(&w, 16);
    has_exactly(&boss, "burst", &tasks);
    assert_eq!(swarm.worker_calls(), 32);
    assert_eq!(r.reports(&boss, "burst").await.len(), 1);
    r.nothing_left().await;
}

/// Two orchestrators, the same task names and paths: nobody's worker, file or report ends up with the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn two_orchestrators_at_once_do_not_mix() {
    let swarm = Swarm::new();
    *swarm.pace.lock() = Duration::from_millis(30);
    let r = Run::start(swarm.clone(), 0).await;
    r.room_for(24).await;
    let (ann, bob) = (r.boss("ann").await, r.boss("bob").await);
    let (first, second) = (names("w", 0, 8), names("x", 0, 4));
    swarm.plan("one", plan("one", &[first.clone(), second.clone()]));
    swarm.plan("two", plan("two", &[first.clone(), second.clone()]));
    r.send(&ann, "run plan one").await;
    r.send(&bob, "run plan two").await;
    let (one, _) = r.ended(&ann, "one").await;
    let (two, _) = r.ended(&bob, "two").await;
    let all: Vec<String> = [first, second].concat();
    for (boss, w, other) in [(&ann, &one, "two"), (&bob, &two, "one")] {
        all_done(w, 12);
        has_exactly(boss, &w.name, &all);
        let workers = r.workers(&w.id).await;
        assert_eq!(workers.len(), 12);
        assert!(workers.iter().all(|a| a.meta.parent == Some(boss.id)));
        assert_eq!((r.reports(boss, &w.name).await.len(), r.reports(boss, other).await.len()), (1, 0));
    }
    assert_eq!(swarm.worker_calls(), 2 * (6 * 2 + 6 * 3));
    r.nothing_left().await;
}

// ───────────────────────────────── limits ─────────────────────────────────

/// The project's live limit is shared by two workflows: never exceeded, and both get through it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_project_live_limit_is_kept_and_both_workflows_get_through() {
    let swarm = Swarm::new();
    *swarm.pace.lock() = Duration::from_millis(30);
    let r = Run::start(swarm.clone(), 0).await;
    r.room_for(16).await;
    r.set(settings::SPAWN_MAX_LIVE, json!(3)).await;
    let (ann, bob) = (r.boss("ann").await, r.boss("bob").await);
    let (a, b) = (names("a", 0, 8), names("b", 0, 8));
    swarm.plan("one", plan("one", std::slice::from_ref(&a)));
    swarm.plan("two", plan("two", std::slice::from_ref(&b)));
    r.send(&ann, "run plan one").await;
    r.send(&bob, "run plan two").await;
    let (one, p) = r.ended(&ann, "one").await;
    let (two, q) = r.ended(&bob, "two").await;
    all_done(&one, 8);
    all_done(&two, 8);
    has_exactly(&ann, "one", &a);
    has_exactly(&bob, "two", &b);
    assert!(p.workers.max(q.workers) <= 3, "{p:?} {q:?}");
    assert!(swarm.seen.lock().peak_all <= 3, "{}", swarm.seen.lock().peak_all);
    r.nothing_left().await;
}

/// The online cap: workers fill it but never push the orchestrator out while they run, and the workflow gets through.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_online_cap_is_kept() {
    for cap in [3usize, 1] {
        let swarm = Swarm::new();
        *swarm.pace.lock() = Duration::from_millis(30);
        let r = Run::start(swarm.clone(), 0).await;
        r.room_for(16).await;
        r.set(mlc_protocol::lifecycle::MAX_ONLINE_SETTING, json!(cap)).await;
        let boss = r.boss("boss").await;
        let (a, b) = (names("a", 0, 6), names("b", 0, 2));
        swarm.plan("capped", plan("capped", &[a.clone(), b.clone()]));
        r.send(&boss, "run plan capped").await;
        let (w, p) = r.ended(&boss, "capped").await;
        all_done(&w, 8);
        has_exactly(&boss, "capped", &[a, b].concat());
        assert!(p.all <= cap, "cap {cap}: {p:?}");
        assert_eq!(r.workers(&w.id).await.len(), 8);
        assert_eq!(swarm.worker_calls(), 4 * 2 + 4 * 3);
        assert_eq!(r.reports(&boss, "capped").await.len(), 1);
        r.nothing_left().await;
    }
}

/// Two orchestrators that need the same two places: each one's workers push the other's idle agents out. Nobody's task
/// is lost or done twice, both workflows end, and both orchestrators get their report.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_orchestrators_under_a_tight_online_cap_both_get_through() {
    for cap in [2usize, 1] {
        let swarm = Swarm::new();
        *swarm.pace.lock() = Duration::from_millis(15);
        let r = Run::start(swarm.clone(), 0).await;
        r.room_for(16).await;
        let (ann, bob) = (r.boss("ann").await, r.boss("bob").await);
        r.set(mlc_protocol::lifecycle::MAX_ONLINE_SETTING, json!(cap)).await;
        let (a, b) = (names("a", 0, 6), names("b", 0, 4));
        // Started by the owner: with one place one of the two is off already.
        for (boss, name) in [(&ann, "one"), (&bob, "two")] {
            let spec: WorkflowSpec = serde_json::from_value(plan(name, &[a.clone(), b.clone()])).unwrap();
            r.c.call(Request::StartWorkflow { category: r.cat, spec, owner: Some(boss.id) }).await.unwrap();
        }
        let (one, p) = r.ended(&ann, "one").await;
        let (two, q) = r.ended(&bob, "two").await;
        all_done(&one, 10);
        all_done(&two, 10);
        assert!(p.all.max(q.all) <= cap, "cap {cap}: {p:?} {q:?}");
        let all = [a, b].concat();
        has_exactly(&ann, "one", &all);
        has_exactly(&bob, "two", &all);
        assert_eq!((r.workers(&one.id).await.len(), r.workers(&two.id).await.len()), (10, 10));
        assert_eq!((r.reports(&ann, "one").await.len(), r.reports(&bob, "two").await.len()), (1, 1));
        assert_eq!(swarm.worker_calls(), 2 * (5 * 2 + 5 * 3), "cap {cap}: {:?}", swarm.seen.lock().calls);
        r.nothing_left().await;
    }
}

/// With nothing set but 16 at once, the default online cap (8, one of them the orchestrator) lets fewer run. The owner
/// who asked for 16 is told why somewhere in the status.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fewer_workers_than_asked_for_are_explained() {
    let swarm = Swarm::new();
    let gate = Arc::new(Semaphore::new(0));
    let tasks = names("w", 0, 12);
    for t in &tasks {
        swarm.gates.lock().insert(t.clone(), gate.clone());
    }
    let r = Run::start(swarm.clone(), 0).await;
    r.set(settings::PRAGMA_MAX_PARALLEL, json!(16)).await;
    let boss = r.boss("boss").await;
    swarm.plan("few", plan("few", std::slice::from_ref(&tasks)));
    r.send(&boss, "run plan few").await;
    let mut peak = Peak::default();
    let running = |w: &WorkflowStatus| w.phases[0].tasks.iter().filter(|t| t.state == TaskState::Running).count();
    r.until("seven at work", &mut peak, async |r| r.workflow("few").await.is_some_and(|w| running(&w) >= 7)).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let w = r.workflow("few").await.unwrap();
    gate.add_permits(tasks.len());
    let (end, _) = r.ended(&boss, "few").await;
    all_done(&end, 12);
    has_exactly(&boss, "few", &tasks);
    r.nothing_left().await;
    let told = running(&w) == 12 || w.max_parallel == Some(running(&w) as u8) || w.notes.iter().any(|n| n.contains("online")) || w.waiting.as_ref().is_some_and(|w| w.text.contains("online"));
    assert!(told, "{} of 12 run, the status says {:?} at once, notes {:?}, waiting {:?}: nobody can tell that the online limit is the reason", running(&w), w.max_parallel, w.notes, w.waiting);
}

/// `max_parallel`: the owner's setting wins over the plan, and a change counts at once, up and down.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn max_parallel_is_kept_and_may_change_while_it_runs() {
    let swarm = Swarm::new();
    let tasks = names("w", 0, 14);
    let gates: Vec<Arc<Semaphore>> = tasks.iter().map(|t| swarm.gate(t)).collect();
    let r = Run::start(swarm.clone(), 0).await;
    r.room_for(16).await;
    r.set(settings::PRAGMA_MAX_PARALLEL, json!(2)).await;
    let boss = r.boss("boss").await;
    // Started by the owner for the orchestrator: the model's own tool has no `max_parallel`.
    let mut p = plan("par", std::slice::from_ref(&tasks));
    p["max_parallel"] = json!(12);
    r.c.call(Request::StartWorkflow { category: r.cat, spec: serde_json::from_value(p).unwrap(), owner: Some(boss.id) }).await.unwrap();
    let running = |w: &WorkflowStatus| w.phases[0].tasks.iter().filter(|t| t.state == TaskState::Running).count();
    let mut peak = Peak::default();
    let mut reach = async |n: usize| {
        r.until(&format!("{n} at once"), &mut peak, async |r| r.workflow("par").await.is_some_and(|w| running(&w) == n)).await;
        // And no more than that.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(running(&r.workflow("par").await.unwrap()), n);
    };
    reach(2).await;
    r.set(settings::PRAGMA_MAX_PARALLEL, json!(5)).await;
    reach(5).await;
    let shown = r.workflow("par").await.unwrap().max_parallel;
    // Down to 1: the five go on, nothing is stopped, and only then one after the other.
    r.set(settings::PRAGMA_MAX_PARALLEL, json!(1)).await;
    for g in &gates[..4] {
        g.add_permits(1);
    }
    reach(1).await;
    r.set(settings::PRAGMA_MAX_PARALLEL, json!(16)).await;
    // The plan's own 12 is not in the way of the nine that are left.
    reach(10).await;
    for g in &gates[4..] {
        g.add_permits(1);
    }
    let (w, _) = r.ended(&boss, "par").await;
    all_done(&w, 14);
    has_exactly(&boss, "par", &tasks);
    r.nothing_left().await;
    // Last, so that the rest is known to work: what the owner reads while five are running.
    assert_eq!(shown, Some(5), "the status says how many may run at once now, not when it started");
}

/// Spawning is turned off while a workflow runs: it says that it waits and why, starts nothing, and goes on after.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spawning_turned_off_for_a_while_is_waited_out() {
    let swarm = Swarm::new();
    let g = swarm.gate("w00");
    let r = Run::start(swarm.clone(), 0).await;
    r.room_for(1).await;
    let boss = r.boss("boss").await;
    let tasks = names("w", 0, 3);
    swarm.plan("off", plan("off", std::slice::from_ref(&tasks)));
    r.send(&boss, "run plan off").await;
    let mut peak = Peak::default();
    r.until("the first worker", &mut peak, async |r| r.swarm.started("w00")).await;
    r.set(settings::SPAWN_ENABLED, json!(false)).await;
    g.add_permits(1);
    r.until("the wait", &mut peak, async |r| r.workflow("off").await.unwrap().waiting.is_some_and(|w| w.kind == WaitKind::Room && w.text.contains("spawning agents is turned off"))).await;
    assert_eq!(r.agents().await.len(), 2, "nothing was started meanwhile");
    r.set(settings::SPAWN_ENABLED, json!(true)).await;
    let (w, _) = r.ended(&boss, "off").await;
    all_done(&w, 3);
    has_exactly(&boss, "off", &tasks);
    r.nothing_left().await;
}

// ───────────────────────────────── a provider's limit ─────────────────────────────────

/// A usage limit holds the whole account in the second phase: the workflow says that it waits for it, asks no model
/// and starts nobody meanwhile, and goes on by itself at the reset, soon, however many finished agents the project has.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_usage_limit_is_waited_out_without_a_request_or_a_new_agent() {
    let swarm = Swarm::new();
    let (a, b) = (names("a", 0, 12), names("b", 0, 6));
    // The others of its phase stop at the same limit before their next request.
    *swarm.pace.lock() = Duration::from_millis(100);
    swarm.fault(&b[0], &[Fault::Limit((3 * HOUR) as u64)]);
    let r = Run::start(swarm.clone(), 0).await;
    r.room_for(16).await;
    r.set(settings::PRAGMA_MAX_PARALLEL, json!(3)).await;
    let boss = r.boss("boss").await;
    swarm.plan("limit", plan("limit", &[a.clone(), b.clone()]));
    r.send(&boss, "run plan limit").await;
    let mut peak = Peak::default();
    r.until("the wait for the limit", &mut peak, async |r| r.workflow("limit").await.is_some_and(|w| w.waiting.is_some_and(|w| w.kind == WaitKind::Limit))).await;
    let (calls, agents) = (swarm.calls(), r.agents().await.len());
    testing::advance_clock(&r.d, HOUR);
    testing::tick(&r.d).await;
    // Longer than the engine takes to call an idle worker settled: it must not nudge a held one.
    tokio::time::sleep(Duration::from_millis(3_600)).await;
    assert_eq!((swarm.calls(), r.agents().await.len()), (calls, agents), "something was started or asked during the hold");
    assert!(r.workflow("limit").await.unwrap().waiting.is_some_and(|w| w.text.contains("goes on by itself")));
    testing::advance_clock(&r.d, 2 * HOUR + 2 * MIN);
    let (reset, reset_ms) = (Instant::now(), now_ms());
    let (w, _) = r.ended(&boss, "limit").await;
    let resumed = reset.elapsed();
    all_done(&w, 18);
    has_exactly(&boss, "limit", &[a.clone(), b.clone()].concat());
    assert_eq!(r.workers(&w.id).await.len(), 18);
    // One refused request in all, and no step done twice.
    assert_eq!(swarm.worker_calls(), 9 * 2 + 9 * 3 + 1, "{:?}", swarm.seen.lock().calls);
    let line: Vec<(&str, i64, i64)> = w.phases[1].tasks.iter().map(|t| (t.name.as_str(), t.started_ms.unwrap() as i64 - reset_ms as i64, t.finished_ms.unwrap() as i64 - reset_ms as i64)).collect();
    eprintln!("after the reset: {resumed:?}; started and finished (ms after the reset): {line:?}");
    assert!(resumed < Duration::from_secs(15), "three waiting workers took {resumed:?} to go on after the reset: finished agents that are off are waited for too");
    r.nothing_left().await;
}

/// A hold without a reset time is the owner's to end: the workflow says so, does nothing by itself, and goes on when
/// the owner resumes the worker.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hold_without_a_reset_waits_for_the_owner() {
    let swarm = Swarm::new();
    *swarm.pace.lock() = Duration::from_millis(300);
    let r = Run::start(swarm.clone(), 0).await;
    r.room_for(8).await;
    let boss = r.boss("boss").await;
    let tasks = names("w", 0, 2);
    swarm.plan("cap", plan("cap", std::slice::from_ref(&tasks)));
    r.send(&boss, "run plan cap").await;
    let mut peak = Peak::default();
    r.until("the first request of w00", &mut peak, async |r| r.swarm.started("w00")).await;
    let w00 = r.agents().await.into_iter().find(|a| a.spec.name == "w00").unwrap();
    testing::limit_reached(&r.d, w00.id, None, None, HoldReason::Other).await;
    r.within(Duration::from_secs(15), "the wait for the owner", &mut peak, async |r| {
        r.workflow("cap").await.is_some_and(|w| w.progress() == (1, 2) && w.waiting.is_some_and(|w| w.kind == WaitKind::Owner && w.agent == Some(w00.id)))
    })
    .await;
    let calls = swarm.calls();
    testing::advance_clock(&r.d, 6 * HOUR);
    tokio::time::sleep(Duration::from_millis(3_600)).await;
    assert_eq!(swarm.calls(), calls, "a held worker was asked");
    r.c.call(Request::ResumeHold { agent: Some(w00.id), provider: None }).await.unwrap();
    let (w, _) = r.ended(&boss, "cap").await;
    all_done(&w, 2);
    has_exactly(&boss, "cap", &tasks);
    r.nothing_left().await;
}

/// A rate limit pauses one worker for a minute: the others go on and it finishes its task afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rate_limited_worker_pauses_alone_and_finishes() {
    let swarm = Swarm::new();
    *swarm.pace.lock() = Duration::from_millis(300);
    // Its second request, when all four are at work.
    swarm.fault("w01", &[Fault::None, Fault::Rate]);
    let r = Run::start(swarm.clone(), 0).await;
    r.room_for(8).await;
    let boss = r.boss("boss").await;
    let tasks = names("w", 0, 4);
    swarm.plan("rate", plan("rate", std::slice::from_ref(&tasks)));
    r.send(&boss, "run plan rate").await;
    let mut peak = Peak::default();
    r.within(Duration::from_secs(15), "only the paused one is left", &mut peak, async |r| r.workflow("rate").await.is_some_and(|w| w.waiting.is_some_and(|w| w.kind == WaitKind::Limit) && w.phases[0].tasks.iter().filter(|t| matches!(t.state, TaskState::Done { .. })).count() == 3)).await;
    testing::advance_clock(&r.d, 3 * MIN);
    let (w, _) = r.ended(&boss, "rate").await;
    all_done(&w, 4);
    has_exactly(&boss, "rate", &tasks);
    assert_eq!(swarm.calls_of("w01"), 3, "its first step, one refused request, then its last step");
    r.nothing_left().await;
}

/// The connection of one worker breaks off, which pauses that worker alone for a minute. There is room for everybody:
/// the tasks that have not started yet are started, they do not wait for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_dropped_connection_does_not_keep_the_other_tasks_from_starting() {
    let swarm = Swarm::new();
    swarm.fault("w00", &[Fault::Drop]);
    let r = Run::start(swarm.clone(), 0).await;
    r.room_for(8).await;
    r.set(settings::PRAGMA_MAX_PARALLEL, json!(2)).await;
    let boss = r.boss("boss").await;
    let tasks = names("w", 0, 6);
    swarm.plan("drop", plan("drop", std::slice::from_ref(&tasks)));
    r.send(&boss, "run plan drop").await;
    let mut peak = Peak::default();
    r.within(Duration::from_secs(15), "the five others to finish beside the paused one", &mut peak, async |r| {
        r.workflow("drop").await.is_some_and(|w| w.phases[0].tasks.iter().filter(|t| matches!(t.state, TaskState::Done { .. })).count() == 5)
    })
    .await;
    testing::advance_clock(&r.d, 3 * MIN);
    let (w, _) = r.ended(&boss, "drop").await;
    all_done(&w, 6);
    has_exactly(&boss, "drop", &tasks);
    r.nothing_left().await;
}

/// A worker paused by a rate limit is turned off by the online cap while it waits. Its pause ends, there is room again:
/// it is brought back and does its task. Nobody turned it off by hand, so nothing has failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_worker_that_the_online_cap_turned_off_comes_back() {
    let swarm = Swarm::new();
    swarm.fault("w01", &[Fault::Rate]);
    let g = swarm.gate("w00");
    let r = Run::start(swarm.clone(), 0).await;
    r.room_for(8).await;
    let boss = r.boss("boss").await;
    let tasks = names("w", 0, 2);
    swarm.plan("evict", plan("evict", std::slice::from_ref(&tasks)));
    r.send(&boss, "run plan evict").await;
    let mut peak = Peak::default();
    let of = async |r: &Run, n: &str| r.agents().await.into_iter().find(|a| a.spec.name == n);
    r.until("w01 paused and w00 busy", &mut peak, async |r| of(r, "w01").await.is_some_and(|a| a.meta.hold.is_some() && a.state == AgentState::Idle) && r.swarm.started("w00")).await;
    r.set(mlc_protocol::lifecycle::MAX_ONLINE_SETTING, json!(1)).await;
    r.until("w01 turned off", &mut peak, async |r| of(r, "w01").await.unwrap().state == AgentState::Stopped).await;
    testing::advance_clock(&r.d, 3 * MIN);
    r.until("the end of the pause", &mut peak, async |r| of(r, "w01").await.unwrap().meta.hold.is_none()).await;
    r.set(mlc_protocol::lifecycle::MAX_ONLINE_SETTING, json!(8)).await;
    g.add_permits(1);
    let (w, _) = r.ended(&boss, "evict").await;
    all_done(&w, 2);
    has_exactly(&boss, "evict", &tasks);
    r.nothing_left().await;
}

// ───────────────────────────────── huge texts ─────────────────────────────────

/// Tasks at their longest and summaries far over every limit, in letters of more than one byte.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn huge_tasks_and_summaries_stay_whole_where_they_must_and_short_where_they_are_repeated() {
    let swarm = Swarm::new();
    let (a, b, c) = (names("a", 0, 16), names("b", 0, 16), names("c", 0, 8));
    let mut p = plan("huge", &[a.clone(), b.clone(), c.clone()]);
    for phase in p["phases"].as_array_mut().unwrap() {
        for t in phase["tasks"].as_array_mut().unwrap() {
            let n = t["name"].as_str().unwrap().to_string();
            t["task"] = json!(format!("Part {n}: {}END-{n}", "größe 図 ".repeat(2_480)));
            t["acceptance"] = json!(format!("{}ACC-{n}", "é".repeat(3_990)));
        }
    }
    for t in [&a, &b, &c].into_iter().flatten() {
        swarm.summaries.lock().insert(t.clone(), format!("Did {t}. {}", "漢字🙂 und mehr ".repeat(8_000)));
    }
    let r = Run::start(swarm.clone(), 0).await;
    r.room_for(24).await;
    let boss = r.boss("boss").await;
    swarm.plan("huge", p);
    let started = Instant::now();
    r.send(&boss, "run plan huge").await;
    let (w, _) = r.ended(&boss, "huge").await;
    let Response::Setting(rec) = r.c.call(Request::GetSetting { key: format!("workflow.{}", w.id) }).await.unwrap() else { panic!() };
    // Written whole at every step of every task (started, handed over, ended, turned off, merged).
    eprintln!("40 huge tasks: {:?}; the record is {} bytes", started.elapsed(), rec.map_or(0, |v| v.to_string().len()));
    all_done(&w, 40);
    has_exactly(&boss, "huge", &[a.clone(), b.clone(), c.clone()].concat());
    {
        let seen = swarm.seen.lock();
        for ((_, t), text) in &seen.tasks {
            assert!(text.contains(&format!("END-{t}")) && text.contains(&format!("ACC-{t}")) && text.contains("call finish_task"), "the task of {t} was cut");
        }
        let b0 = &seen.tasks[&("huge".to_string(), "b00".to_string())];
        let passed = b0.split("What the phase before produced:").nth(1).expect("the results of the phase before");
        for t in &a {
            assert!(passed.contains(&format!("- {t}: Did {t}.")), "{t} was not passed on");
        }
        assert!(passed.chars().count() < 18_000, "{}", passed.chars().count());
    }
    let reports = r.reports(&boss, "huge").await;
    assert_eq!(reports.len(), 1);
    assert!(reports[0].chars().count() <= 24_000, "{}", reports[0].chars().count());
    assert!(reports[0].contains("Everything is on your branch"));
    for t in [&a, &b, &c].into_iter().flatten() {
        assert!(reports[0].contains(&format!("- {t} (@{t}): Did {t}.")), "{t} is not in the report");
    }
    r.nothing_left().await;
}

// ───────────────────────────────── the workers' model ─────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_owners_model_is_used_for_every_worker() {
    let swarm = Swarm::new();
    let r = Run::start(swarm.clone(), 0).await;
    r.room_for(8).await;
    r.set(settings::PRAGMA_MODEL, json!({"provider": "custom:other", "model": "mock"})).await;
    let boss = r.boss("boss").await;
    let tasks = names("w", 0, 3);
    let mut p = plan("preset", std::slice::from_ref(&tasks));
    p["phases"][0]["tasks"][1]["model"] = json!("custom:mock:mock-vision");
    swarm.plan("preset", p);
    r.send(&boss, "run plan preset").await;
    let (w, _) = r.ended(&boss, "preset").await;
    all_done(&w, 3);
    assert_eq!(w.worker_model.as_deref(), Some("custom:other:mock"));
    assert!(w.notes.len() == 1 && w.notes[0].contains("custom:other:mock") && w.notes[0].contains("w01") && !w.notes[0].contains("w00"), "{:?}", w.notes);
    for a in r.workers(&w.id).await {
        assert_eq!((a.spec.provider.to_string().as_str(), a.spec.model.as_str()), ("custom:other", "mock"), "{}", a.spec.name);
    }
    assert!(swarm.seen.lock().models.values().all(|m| m == "mock"), "{:?}", swarm.seen.lock().models);
    r.nothing_left().await;
}

/// A preset that cannot work: nothing starts, the orchestrator is told which setting it is and why, and once the owner
/// has mended it the same plan runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unusable_model_starts_nobody_and_names_the_setting() {
    let swarm = Swarm::new();
    let r = Run::start(swarm.clone(), 0).await;
    r.room_for(8).await;
    let boss = r.boss("boss").await;
    let tasks = names("w", 0, 2);
    swarm.plan("mend", plan("mend", std::slice::from_ref(&tasks)));
    let mut peak = Peak::default();
    for (provider, model, why) in [
        ("custom:gone", "mock", "is not set up here"),
        ("custom:other", "retired-model", "has no model `retired-model`"),
        ("custom:other", "no-tools", "it cannot call tools"),
        ("custom:other", "painter", "it makes images"),
        ("openrouter", "z-ai/glm-5.2", "no usable API key"),
    ] {
        r.set(settings::PRAGMA_MODEL, json!({"provider": provider, "model": model})).await;
        let before = r.history(boss.room).await.len();
        r.send(&boss, "run plan mend").await;
        r.until(&format!("the refusal of {provider}:{model}"), &mut peak, async |r| {
            r.history(boss.room).await.iter().skip(before).any(|m| m.author == Author::Agent(boss.id) && m.text().contains("tool said") && m.text().contains(settings::PRAGMA_MODEL) && (m.text().contains(why) || provider == "openrouter"))
        })
        .await;
        assert!(r.workflows().await.is_empty() && r.agents().await.len() == 1, "{provider}:{model} started something");
    }
    r.set(settings::PRAGMA_MODEL, Value::Null).await;
    r.send(&boss, "run plan mend").await;
    let (w, _) = r.ended(&boss, "mend").await;
    all_done(&w, 2);
    assert_eq!(w.worker_model.as_deref(), Some("custom:mock:mock-vision"));
    has_exactly(&boss, "mend", &tasks);
    r.nothing_left().await;
}
