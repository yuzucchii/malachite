//! A real daemon with scripted agents for the tests of merging and reviews (`workflow_land.rs`, `workflow_reviews.rs`): every
//! agent plays the steps of its task, an agent that replaces another those of `<task>#2`, and the orchestrator answers by
//! the words of the message it reads.
#![allow(dead_code)]

use futures::stream::BoxStream;
use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_llm::{Backend, ChatBackend, ChatEvent, ChatRequest, Content, LlmError, LlmResult, Role, StopReason};
use mlc_protocol::*;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const WAIT: Duration = Duration::from_secs(45);

// ───────────────────────────── the scripted agents ─────────────────────────────

/// One answer of a model.
#[derive(Clone)]
pub struct Step {
    /// It thinks until the test opens this gate.
    pub gate: Option<&'static str>,
    /// Its provider does not answer until the test opens this gate.
    pub down: Option<&'static str>,
    /// Tool calls (`$MERGE` in the arguments is the merge the message names), else `say` ends the turn.
    pub calls: Vec<(&'static str, Value)>,
    pub say: String,
}

pub fn calls(calls: Vec<(&'static str, Value)>) -> Step { Step { gate: None, down: None, calls, say: String::new() } }
pub fn call(name: &'static str, args: Value) -> Step { calls(vec![(name, args)]) }
pub fn say(text: &str) -> Step { Step { gate: None, down: None, calls: Vec::new(), say: text.into() } }
pub fn write(path: &str, content: &str) -> Step { call("write_file", json!({"path": path, "content": content})) }
/// Replace a file the agent has not read (`write_file` would refuse that).
pub fn put(path: &str, content: &str) -> Step { bash(&format!("printf '%s\\n' '{}' > {path}", content.trim_end())) }
pub fn bash(command: &str) -> Step { call("bash", json!({"command": command})) }
pub fn finish(summary: &str) -> Step { call("finish_task", json!({"summary": summary})) }
/// `finish_task` with more than a summary.
pub fn report(args: Value) -> Step { call("finish_task", args) }
/// Who looks found this.
pub fn finding(title: &str, place: &str, severity: &str) -> Value { json!({"title": title, "where": place, "evidence": format!("I ran it and it printed the wrong thing: {title}"), "severity": severity}) }
pub fn found(findings: Vec<Value>) -> Step { report(json!({"summary": "Looked at it.", "findings": findings})) }
pub fn answer(id: &str, status: &str) -> Value { json!({"id": id, "status": status, "evidence": "I ran it again and this is what I saw there."}) }
pub fn pick(path: &str, pick: &str) -> Step { call("resolve_conflict", json!({"merge": "$MERGE", "path": path, "pick": pick, "why": "the owner's words ask for it"})) }
pub fn land() -> Step { call("finish_merge", json!({"merge": "$MERGE"})) }

impl Step {
    pub fn after(mut self, gate: &'static str) -> Step {
        self.gate = Some(gate);
        self
    }

    pub fn down_until(mut self, gate: &'static str) -> Step {
        self.down = Some(gate);
        self
    }
}

/// What an agent of a workflow does, for tests with many of them: its name (`api#2` for the second one), how often it has
/// answered, its brief. `None`: its steps in `workers`.
pub type Rule = Box<dyn Fn(&str, usize, &str) -> Option<Step> + Send + Sync>;

/// Plays every agent: a worker follows the steps of its task; the orchestrator the first rule whose words are in the
/// message it answers.
#[derive(Default)]
pub struct Team {
    pub workers: HashMap<&'static str, Vec<Step>>,
    pub boss: Vec<(&'static str, Vec<Step>)>,
    rule: Option<Rule>,
    /// `SwarmTimes::combines`, when the test needs another one.
    combines: Option<u8>,
    open: Mutex<HashSet<&'static str>>,
    /// Every model call: who, and is it the first of a turn.
    asked: Mutex<Vec<(String, bool)>>,
    /// The message each turn answers.
    heard: Mutex<Vec<(String, String)>>,
    /// Results of the tools each agent ran.
    results: Mutex<Vec<(String, String)>>,
    briefs: Mutex<HashMap<String, Vec<String>>>,
    /// How many of its steps each agent has played: a conversation that was built again after a restart does not tell.
    played: Mutex<HashMap<String, usize>>,
    /// The workers whose model thinks now, and the most there were at once.
    thinking: Mutex<(HashSet<String>, usize)>,
}

/// A worker's model thinks as long as this lives: until its answer is there, or its turn is cut.
struct Thinks(Arc<Team>, String);

impl Thinks {
    fn new(team: &Arc<Team>, who: &str) -> Self {
        if who != "boss" {
            let mut t = team.thinking.lock().unwrap();
            t.0.insert(who.to_string());
            t.1 = t.1.max(t.0.len());
        }
        Self(team.clone(), who.to_string())
    }
}

impl Drop for Thinks {
    fn drop(&mut self) { self.0.thinking.lock().unwrap().0.remove(&self.1); }
}

pub const NOTICE: &str = "waits for a decision on";
pub const REMINDER: &str = "waits for you (merge";
pub const REPORT: &str = "Workflow \"";

impl Team {
    pub fn new(workers: Vec<(&'static str, Vec<Step>)>, boss: Vec<(&'static str, Vec<Step>)>) -> Arc<Team> {
        Arc::new(Team { workers: workers.into_iter().collect(), boss, ..Team::default() })
    }

    /// [`Team::new`], and a conflict goes to the orchestrator at once.
    pub fn new_without_combining(workers: Vec<(&'static str, Vec<Step>)>, boss: Vec<(&'static str, Vec<Step>)>) -> Arc<Team> {
        Arc::new(Team { workers: workers.into_iter().collect(), boss, combines: Some(0), ..Team::default() })
    }

    pub fn ruled(rule: impl Fn(&str, usize, &str) -> Option<Step> + Send + Sync + 'static) -> Arc<Team> { Arc::new(Team { rule: Some(Box::new(rule)), ..Team::default() }) }

    /// [`Team::ruled`], and a conflict goes to the orchestrator at once.
    pub fn ruled_without_combining(rule: impl Fn(&str, usize, &str) -> Option<Step> + Send + Sync + 'static) -> Arc<Team> { Arc::new(Team { rule: Some(Box::new(rule)), combines: Some(0), ..Team::default() }) }

    pub fn open(&self, gate: &'static str) { self.open.lock().unwrap().insert(gate); }

    pub fn is_open(&self, gate: &'static str) -> bool { self.open.lock().unwrap().contains(gate) }

    pub fn total(&self) -> usize { self.asked.lock().unwrap().len() }

    /// How many workers' models think now.
    pub fn thinking(&self) -> usize { self.thinking.lock().unwrap().0.len() }

    /// Whose they are, sorted.
    pub fn who_thinks(&self) -> Vec<String> {
        let mut all: Vec<String> = self.thinking.lock().unwrap().0.iter().cloned().collect();
        all.sort();
        all
    }

    /// The most that did at once since the last [`Team::count_anew`].
    pub fn most(&self) -> usize { self.thinking.lock().unwrap().1 }

    pub fn count_anew(&self) {
        let mut t = self.thinking.lock().unwrap();
        t.1 = t.0.len();
    }

    pub fn turns(&self, who: &str) -> usize { self.asked.lock().unwrap().iter().filter(|(w, first)| w == who && *first).count() }

    /// The messages the turns of an agent answered, as its model got them.
    pub fn heard(&self, who: &str) -> Vec<String> { self.heard.lock().unwrap().iter().filter(|(w, _)| w == who).map(|(_, m)| m.clone()).collect() }

    pub fn results(&self, who: &str) -> Vec<String> { self.results.lock().unwrap().iter().filter(|(w, _)| w == who).map(|(_, r)| r.clone()).collect() }

    /// The task of the agent that got this brief: `api`, and `api#2` for the second agent of it.
    fn role(&self, brief: &str) -> Option<String> {
        let line = brief.lines().find(|l| l.contains("Task from @") && l.contains(" (workflow"))?;
        let task = line.split("task \"").nth(1)?.split('"').next()?.to_string();
        let mut all = self.briefs.lock().unwrap();
        let of = all.entry(task.clone()).or_default();
        let n = of.iter().position(|b| b == brief).unwrap_or_else(|| {
            of.push(brief.to_string());
            of.len() - 1
        });
        Some(if n == 0 { task } else { format!("{task}#{}", n + 1) })
    }

    /// The briefs the agents of this task got, in their order.
    pub fn briefs(&self, task: &str) -> Vec<String> { self.briefs.lock().unwrap().get(task).cloned().unwrap_or_default() }

    /// Every agent that was asked anything, sorted.
    pub fn who(&self) -> Vec<String> {
        let mut all: Vec<String> = self.asked.lock().unwrap().iter().map(|(w, _)| w.clone()).collect::<HashSet<_>>().into_iter().collect();
        all.sort();
        all
    }

    fn played(&self, who: &str) -> usize { self.played.lock().unwrap().get(who).copied().unwrap_or(0) }

    pub fn answer(&self, req: &ChatRequest) -> (String, Step) {
        let text = |t: &mlc_llm::Turn| -> String { t.content.iter().filter_map(|c| if let Content::Text { text } = c { Some(text.as_str()) } else { None }).collect() };
        let is_message = |t: &mlc_llm::Turn| t.role == Role::User && !t.content.iter().any(|c| matches!(c, Content::ToolResult { .. }));
        let at = req.turns.iter().rposition(is_message).unwrap_or(0);
        let answered = |from: usize| req.turns[from..].iter().filter(|t| t.role == Role::Assistant).count();
        let brief = text(&req.turns[req.turns.iter().position(is_message).unwrap_or(0)]);
        // A line before it says who handed it over.
        let brief = brief.find("Task from @").map_or_else(String::new, |i| brief[i..].to_string());
        let worker = self.role(&brief);
        let who = worker.clone().unwrap_or("boss".into());
        self.asked.lock().unwrap().push((who.clone(), answered(at) == 0));
        if let Some(t) = req.turns.last() {
            self.results.lock().unwrap().extend(t.content.iter().filter_map(|c| if let Content::ToolResult { output, .. } = c { Some((who.clone(), output.clone())) } else { None }));
        }
        let message = text(&req.turns[at]);
        if answered(at) == 0 {
            self.heard.lock().unwrap().push((who.clone(), message.clone()));
        }
        let mut step = match worker {
            Some(n) => match self.workers.get(n.as_str()) {
                _ if self.rule.is_some() => self.rule.as_ref().and_then(|f| f(&n, answered(0), &brief)).or_else(|| looks(answered(0))),
                Some(steps) => steps.get(self.played(&n)).cloned(),
                // Not in the script: whoever looks finds nothing, whoever works says so.
                None => looks(answered(0)),
            },
            None => self.boss.iter().find(|(words, _)| message.contains(words)).and_then(|(_, steps)| steps.get(answered(at)).cloned()),
        }
        .unwrap_or_else(|| say("ok"));
        // The newest merge it was told of (after a restart the last message only says that it goes on).
        let told: String = req.turns.iter().filter(|t| is_message(t)).map(text).collect();
        if let Some(id) = [&message, &told].iter().find_map(|m| m.rsplit("(merge `").next().filter(|_| m.contains("(merge `"))).and_then(|r| r.split('`').next()) {
            for (_, args) in &mut step.calls {
                *args = serde_json::from_str(&args.to_string().replace("$MERGE", id)).unwrap();
            }
        }
        (who, step)
    }
}

/// Whoever looks finds nothing.
fn looks(answered: usize) -> Option<Step> { Some([bash("ls"), report(json!({"summary": "Looked at it.", "findings": []}))].get(answered).cloned().unwrap_or_else(|| say("ok"))) }

pub struct Model(Arc<Team>);

#[async_trait::async_trait]
impl ChatBackend for Model {
    fn provider(&self) -> ProviderId { ProviderId::Custom("mock".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(mlc_llm::mock::mock_models(&self.provider())) }
    async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
        let (who, step) = self.0.answer(&req);
        let _thinks = Thinks::new(&self.0, &who);
        while step.gate.is_some_and(|g| !self.0.is_open(g)) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if step.down.is_some_and(|g| !self.0.is_open(g)) {
            return Err(LlmError::Other("HTTP 503: the service is overloaded".into()));
        }
        *self.0.played.lock().unwrap().entry(who).or_default() += 1;
        let mut out: Vec<ChatEvent> = Vec::new();
        let stop = if step.calls.is_empty() { StopReason::EndTurn } else { StopReason::ToolUse };
        if step.calls.is_empty() {
            out.push(ChatEvent::TextDelta { text: step.say });
        }
        for (i, (name, args)) in step.calls.into_iter().enumerate() {
            out.push(ChatEvent::ToolCall { call_id: format!("c{i}-{}", MessageId::new().0), name: name.into(), arguments: args.to_string() });
        }
        out.push(ChatEvent::Done { stop });
        Ok(Box::pin(futures::stream::iter(out.into_iter().map(Ok))))
    }
}

// ───────────────────────────── the project ─────────────────────────────

pub fn task(name: &str) -> TaskSpec {
    serde_json::from_value(json!({
        "name": name,
        "goal": format!("The part called {name} of this project is finished."),
        "task": format!("Do the part called {name} of this project, exactly as your notes say, and touch only the files that belong to {name}."),
        "acceptance": format!("The files that belong to {name} hold what was asked for."),
        "effort": "low"
    }))
    .unwrap()
}

/// A phase of these tasks.
pub fn phase(name: &str, tasks: Vec<TaskSpec>) -> PhaseSpec { PhaseSpec { name: name.into(), goal: "The parts of this phase are finished.".into(), tasks, ..Default::default() } }

pub fn plan(phases: Vec<PhaseSpec>) -> WorkflowSpec { WorkflowSpec { name: "swarm".into(), goal: "Every part of the project is finished and put together.".into(), phases, on_failure: OnFailure::Ask, ..Default::default() } }

pub struct Fx {
    pub team: Arc<Team>,
    pub daemon: DaemonHandle,
    pub c: Client,
    pub cat: CategoryId,
    pub boss: AgentInfo,
    pub dir: PathBuf,
    _home: tempfile::TempDir,
}

pub fn config(dir: &std::path::Path, team: &Arc<Team>) -> DaemonConfig {
    let mut cfg = DaemonConfig::with_data_dir(dir.join("h"));
    cfg.extra_backends = vec![Backend::Chat(Arc::new(Model(team.clone())))];
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = false;
    cfg.allow_network = false;
    cfg.subzero = false;
    let ms = Duration::from_millis;
    cfg.swarm.ramp = ms(50);
    cfg.swarm.settling = ms(50);
    cfg.swarm.apart = ms(20);
    cfg.swarm.crashed = ms(100);
    cfg.swarm.gather = ms(300);
    cfg.swarm.not_merged = [ms(200), ms(400)];
    cfg.swarm.owner_turn = ms(500);
    cfg.swarm.probe_after_ms = |_| 300;
    cfg.swarm.combines = team.combines.unwrap_or(cfg.swarm.combines);
    cfg.claude_binary = Some(dir.join("no-claude-here"));
    if let Some(f) = TWEAK.get() {
        f(&mut cfg);
    }
    cfg
}

/// What a test binary wants different in the settings of its daemons.
pub static TWEAK: OnceLock<fn(&mut DaemonConfig)> = OnceLock::new();

/// A project with `README.md`, `shared.txt` ("base") and `files`, and an agent `boss` on Pragma.
pub async fn project(team: Arc<Team>, files: &[(&str, &[u8])]) -> Fx {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let home = tempfile::Builder::new().prefix("mlcwcenv").tempdir().unwrap().keep();
        // SAFETY: once, before the first daemon of this binary starts.
        unsafe { std::env::set_var("MLC_HOME", &home) };
        home
    });
    let home = tempfile::Builder::new().prefix("mlcwc").tempdir().unwrap();
    let dir = home.path().canonicalize().unwrap();
    let root = dir.join("proj");
    std::fs::create_dir_all(&root).unwrap();
    for (path, bytes) in [("README.md", b"# demo\n".as_slice()), ("shared.txt", b"base\n")].iter().chain(files) {
        std::fs::write(root.join(path), bytes).unwrap();
    }
    let daemon = Daemon::start(config(&dir, &team)).await.unwrap();
    let c = Client::connect(daemon.socket_path(), "conflicts").await.unwrap();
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
    let Response::Agent(boss) = c.call(Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() else { panic!() };
    Fx { team, daemon, c, cat: cat.id, boss, dir, _home: home }
}

impl Fx {
    pub async fn set(&self, key: &str, value: Value) { self.c.call(Request::SetSetting { key: key.into(), value }).await.unwrap(); }

    /// The commands of every agent may write there. (On Linux each has a `/tmp` of its own, whatever `sandbox` says.)
    #[allow(dead_code)] // not every test binary counts what its commands do
    pub async fn grant(&self, dir: &std::path::Path) {
        let signature = format!("write {}", dir.canonicalize().unwrap().display());
        self.c.call(Request::AddApproval { scope: PermissionScope::Global, agent: None, category: None, signature }).await.unwrap();
    }

    /// The agent of a task now.
    pub async fn agent_of(&self, task: &str) -> AgentInfo {
        let id = self.workflow().await.task(task).and_then(|t| t.agent).unwrap_or_else(|| panic!("no agent of {task}"));
        self.agents().await.into_iter().find(|a| a.id == id).unwrap()
    }

    /// Everything the system said to the agent of a task.
    pub async fn told_to(&self, task: &str) -> Vec<String> {
        let room = self.agent_of(task).await.room;
        match self.c.call(Request::History { room, before: None, limit: 200 }).await.unwrap() {
            Response::Messages(m) => m.into_iter().filter(|m| m.author == Author::System).map(|m| m.text()).collect(),
            other => panic!("{other:?}"),
        }
    }

    /// Wait until the script says so.
    pub async fn when(&self, what: &str, done: impl Fn(&Team) -> bool) {
        let started = Instant::now();
        while !done(&self.team) {
            assert!(started.elapsed() < WAIT, "never happened: {what}\n{}", short(&self.workflow().await));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The orchestrator's branch: how many changes are merges of this task (none when it only had to move forward).
    pub async fn merged(&self, task: &str) -> usize {
        match self.c.call(Request::Log { category: self.cat, branch: Some(self.branch("boss").await), limit: 200 }).await.unwrap() {
            Response::Log(l) => l.iter().filter(|c| c.message.contains(&format!(": {task} (workflow"))).count(),
            other => panic!("{other:?}"),
        }
    }

    pub async fn start(&self, spec: WorkflowSpec) -> Result<WorkflowStatus, String> {
        match self.c.call(Request::StartWorkflow { category: self.cat, spec, owner: Some(self.boss.id) }).await {
            Ok(Response::Workflow(w)) => Ok(w),
            Ok(other) => panic!("{other:?}"),
            Err(e) => Err(e.to_string()),
        }
    }

    pub async fn workflow(&self) -> WorkflowStatus {
        match self.c.call(Request::ListWorkflows { category: None }).await.unwrap() {
            Response::Workflows(l) => l.into_iter().next().expect("a workflow"),
            other => panic!("{other:?}"),
        }
    }

    pub async fn agents(&self) -> Vec<AgentInfo> {
        match self.c.call(Request::ListAgents { category: Some(self.cat) }).await.unwrap() {
            Response::Agents(a) => a,
            other => panic!("{other:?}"),
        }
    }

    /// The workers that were started, by name.
    pub async fn workers(&self) -> Vec<String> {
        let mut names: Vec<String> = self.agents().await.into_iter().filter(|a| a.meta.workflow.is_some()).map(|a| a.spec.name).collect();
        names.sort();
        names
    }

    pub async fn branch(&self, name: &str) -> String { self.agents().await.into_iter().find(|a| a.spec.name == name).unwrap_or_else(|| panic!("no agent {name}")).branch }

    /// A file on an agent's branch (what was committed or merged, not its working copy).
    pub async fn on(&self, agent: &str, path: &str) -> Option<String> {
        let branch = Some(self.branch(agent).await);
        match self.c.call(Request::ReadFile { category: self.cat, path: path.into(), branch, max_bytes: None }).await {
            Ok(Response::FileContents(f)) => Some(f.text.unwrap_or_else(|| format!("({} bytes)", f.size))),
            Ok(other) => panic!("{other:?}"),
            Err(_) => None,
        }
    }

    pub async fn files(&self, agent: &str) -> Vec<String> {
        let branch = Some(self.branch(agent).await);
        match self.c.call(Request::ListFiles { category: self.cat, branch }).await.unwrap() {
            Response::Files(f) => {
                let mut l: Vec<String> = f.into_iter().map(|f| f.path).collect();
                l.sort();
                l
            }
            other => panic!("{other:?}"),
        }
    }

    /// A file in the orchestrator's working copy.
    pub fn disk(&self, path: &str) -> Option<String> { std::fs::read(self.boss.workdir.join(path)).ok().map(|b| String::from_utf8_lossy(&b).into_owned()) }

    pub async fn merges(&self) -> Vec<PendingMerge> {
        match self.c.call(Request::PendingMerges { category: self.cat }).await.unwrap() {
            Response::PendingMerges(m) => m,
            other => panic!("{other:?}"),
        }
    }

    /// What the system said in the orchestrator's room.
    pub async fn told(&self) -> Vec<String> {
        match self.c.call(Request::History { room: self.boss.room, before: None, limit: 200 }).await.unwrap() {
            Response::Messages(m) => m.into_iter().filter(|m| m.author == Author::System).map(|m| m.text()).collect(),
            other => panic!("{other:?}"),
        }
    }

    pub async fn tool(&self, name: &str, input: Value) -> ToolOutput {
        match self.c.call(Request::InvokeTool { agent: self.boss.id, name: name.into(), input }).await.unwrap() {
            Response::ToolOutput(o) => o,
            other => panic!("{other:?}"),
        }
    }

    pub async fn until(&self, what: &str, done: impl Fn(&WorkflowStatus) -> bool) -> WorkflowStatus {
        let started = Instant::now();
        loop {
            let w = self.workflow().await;
            if done(&w) {
                return w;
            }
            assert!(started.elapsed() < WAIT, "never happened: {what}\n{}\nthe orchestrator was told: {:#?}", short(&w), self.told().await);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// It waits for the orchestrator (or the owner) to decide a merge.
    pub async fn waits(&self, kind: WaitKind) -> WorkflowWait { self.until(&format!("it waits: {kind:?}"), |w| w.waiting.as_ref().is_some_and(|x| x.kind == kind && x.merge.is_some())).await.waiting.unwrap() }

    /// The workflow has ended, its one report was answered, and nothing goes on: no worker is on, the orchestrator is
    /// idle, no model is asked any more. The status and the report.
    pub async fn ended(&self) -> (WorkflowStatus, String) {
        let w = self.until("the end", |w| w.state.is_finished()).await;
        let started = Instant::now();
        let mut quiet = (self.team.total(), Instant::now());
        loop {
            let agents = self.agents().await;
            let on = |a: &&AgentInfo| if a.id == self.boss.id { a.state != AgentState::Idle } else { a.meta.workflow.is_some() && a.state != AgentState::Stopped };
            let busy: Vec<(String, AgentState)> = agents.iter().filter(on).map(|a| (a.spec.name.clone(), a.state.clone())).collect();
            let reported = self.told().await.iter().any(|t| t.starts_with(REPORT));
            if self.team.total() != quiet.0 || !busy.is_empty() || !reported {
                quiet = (self.team.total(), Instant::now());
            }
            if quiet.1.elapsed() > Duration::from_millis(500) {
                break;
            }
            assert!(started.elapsed() < WAIT, "it ended, but not everything stopped (reported: {reported}): {busy:?}\n{:?}", w.report);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let reports: Vec<String> = self.told().await.into_iter().filter(|t| t.starts_with(REPORT)).collect();
        assert_eq!(reports.len(), 1, "exactly one report: {reports:#?}");
        let w = self.workflow().await;
        assert!(w.waiting.is_none(), "{w:#?}");
        (w, reports.into_iter().next().unwrap())
    }

    /// mlcd stops and starts again; `edit` changes the stored record of the workflow in between.
    pub async fn restart(self, edit: impl FnOnce(&mut Value)) -> Fx {
        let Fx { team, daemon, c, cat, boss, dir, _home } = self;
        drop(c);
        daemon.shutdown().await;
        drop(daemon);
        {
            let store = mlc_store::Store::open(config(&dir, &team).db_path()).unwrap();
            let (key, mut rec) = store.list_settings("workflow.").unwrap().pop().expect("a record");
            edit(&mut rec);
            store.set_setting(&key, &rec).unwrap();
        }
        let daemon = Daemon::start(config(&dir, &team)).await.unwrap();
        let c = Client::connect(daemon.socket_path(), "conflicts").await.unwrap();
        Fx { team, daemon, c, cat, boss, dir, _home }
    }
}

/// A status in a few lines.
pub fn short(w: &WorkflowStatus) -> String {
    let mut out = format!("{:?}, waits: {:?}, notes: {:?}\n", w.state, w.waiting.as_ref().map(|w| &w.text), w.notes);
    for t in w.tasks() {
        out.push_str(&format!("  {}: {:?} {:?} note {:?} ask {:?} review {:?} tried {:?}\n", t.name, t.state, t.step, t.note, t.ask, t.review, t.tried));
    }
    out
}

pub fn step(w: &WorkflowStatus, task: &str) -> Option<TaskStep> { w.task(task).map(|t| t.step) }

pub fn state<'a>(w: &'a WorkflowStatus, task: &str) -> &'a TaskState { &w.phases.iter().flat_map(|p| &p.tasks).find(|t| t.name == task).unwrap().state }

