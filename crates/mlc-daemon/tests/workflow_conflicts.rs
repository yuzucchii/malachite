//! Where the work of a workflow's agents meets (docs/specs/pragma.md §4.3, "Barrier and merging"), through a real daemon
//! on scripted agents: the same lines changed twice, merges that are decided, never decided or abandoned, an orchestrator
//! with uncommitted edits, workers without a commit or with files left lying around, deleted and binary files, and what
//! the next phase finds. Every test states what a person must be able to rely on: which file is on which branch, how many
//! agents were started, how many reports came and what they say, and that nothing runs or waits afterwards. Here every
//! conflict goes to the orchestrator at once (`SwarmTimes::combines` is 0): `workflow_land.rs` has the way before that.

use futures::stream::BoxStream;
use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_llm::{Backend, ChatBackend, ChatEvent, ChatRequest, Content, LlmResult, Role, StopReason};
use mlc_protocol::*;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(45);

// ───────────────────────────── the scripted agents ─────────────────────────────

/// One answer of a model.
#[derive(Clone)]
struct Step {
    /// It thinks until the test opens this gate.
    gate: Option<&'static str>,
    /// Tool calls (`$MERGE` in the arguments is the merge the message names), else `say` ends the turn.
    calls: Vec<(&'static str, Value)>,
    say: String,
}

fn calls(calls: Vec<(&'static str, Value)>) -> Step { Step { gate: None, calls, say: String::new() } }
fn call(name: &'static str, args: Value) -> Step { calls(vec![(name, args)]) }
fn say(text: &str) -> Step { Step { gate: None, calls: Vec::new(), say: text.into() } }
fn write(path: &str, content: &str) -> Step { call("write_file", json!({"path": path, "content": content})) }
/// Replace a file the agent has not read (`write_file` would refuse that).
fn put(path: &str, content: &str) -> Step { bash(&format!("printf '%s\\n' '{}' > {path}", content.trim_end())) }
fn bash(command: &str) -> Step { call("bash", json!({"command": command})) }
fn finish(summary: &str) -> Step { call("finish_task", json!({"summary": summary})) }
fn pick(path: &str, pick: &str) -> Step { call("resolve_conflict", json!({"merge": "$MERGE", "path": path, "pick": pick, "why": "the owner's words ask for it"})) }
fn land() -> Step { call("finish_merge", json!({"merge": "$MERGE"})) }

impl Step {
    fn after(mut self, gate: &'static str) -> Step {
        self.gate = Some(gate);
        self
    }
}

/// Plays every agent: a worker follows the steps of its task; the orchestrator the first rule whose words are in the
/// message it answers.
#[derive(Default)]
struct Team {
    workers: HashMap<&'static str, Vec<Step>>,
    boss: Vec<(&'static str, Vec<Step>)>,
    open: Mutex<HashSet<&'static str>>,
    /// Every model call: who, and is it the first of a turn.
    asked: Mutex<Vec<(String, bool)>>,
    /// Results of the tools each agent ran.
    results: Mutex<Vec<(String, String)>>,
}

const NOTICE: &str = "waits for a decision on";
const REMINDER: &str = "waits for you (merge";
const REPORT: &str = "Workflow \"";
/// This gate opens when the work of `left` is merged.
const LEFT_IN: &str = "left is in";

impl Team {
    fn new(workers: Vec<(&'static str, Vec<Step>)>, boss: Vec<(&'static str, Vec<Step>)>) -> Arc<Team> {
        Arc::new(Team { workers: workers.into_iter().collect(), boss, ..Team::default() })
    }

    fn open(&self, gate: &'static str) { self.open.lock().unwrap().insert(gate); }

    fn is_open(&self, gate: &'static str) -> bool { self.open.lock().unwrap().contains(gate) }

    fn total(&self) -> usize { self.asked.lock().unwrap().len() }

    fn turns(&self, who: &str) -> usize { self.asked.lock().unwrap().iter().filter(|(w, first)| w == who && *first).count() }

    fn results(&self, who: &str) -> Vec<String> { self.results.lock().unwrap().iter().filter(|(w, _)| w == who).map(|(_, r)| r.clone()).collect() }

    fn answer(&self, req: &ChatRequest) -> Step {
        let text = |t: &mlc_llm::Turn| -> String { t.content.iter().filter_map(|c| if let Content::Text { text } = c { Some(text.as_str()) } else { None }).collect() };
        let is_message = |t: &mlc_llm::Turn| t.role == Role::User && !t.content.iter().any(|c| matches!(c, Content::ToolResult { .. }));
        let said: String = req.turns.iter().filter(|t| is_message(t)).map(text).collect();
        let at = req.turns.iter().rposition(is_message).unwrap_or(0);
        let answered = |from: usize| req.turns[from..].iter().filter(|t| t.role == Role::Assistant).count();
        let worker = self.workers.keys().copied().find(|n| said.contains("Task from @boss") && said.contains(&format!("task \"{n}\")")));
        let who = worker.unwrap_or("boss").to_string();
        self.asked.lock().unwrap().push((who.clone(), answered(at) == 0));
        if let Some(t) = req.turns.last() {
            self.results.lock().unwrap().extend(t.content.iter().filter_map(|c| if let Content::ToolResult { output, .. } = c { Some((who.clone(), output.clone())) } else { None }));
        }
        let message = text(&req.turns[at]);
        let mut step = match worker {
            Some(n) => self.workers[n].get(answered(0)).cloned(),
            None => self.boss.iter().find(|(words, _)| message.contains(words)).and_then(|(_, steps)| steps.get(answered(at)).cloned()),
        }
        .unwrap_or_else(|| say("ok"));
        if let Some(id) = message.split("merge `").nth(1).and_then(|r| r.split('`').next()) {
            for (_, args) in &mut step.calls {
                *args = serde_json::from_str(&args.to_string().replace("$MERGE", id)).unwrap();
            }
        }
        step
    }
}

struct Model(Arc<Team>);

#[async_trait::async_trait]
impl ChatBackend for Model {
    fn provider(&self) -> ProviderId { ProviderId::Custom("mock".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(mlc_llm::mock::mock_models(&self.provider())) }
    async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
        let step = self.0.answer(&req);
        while step.gate.is_some_and(|g| !self.0.is_open(g)) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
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

fn task(name: &str) -> TaskSpec {
    serde_json::from_value(json!({
        "name": name,
        "goal": format!("The part called {name} of this project is finished."),
        "task": format!("Do the part called {name} of this project, exactly as your notes say, and touch only the files that belong to {name}."),
        "acceptance": format!("The files that belong to {name} hold what was asked for."),
        "effort": "low"
    }))
    .unwrap()
}

fn plan(phases: &[&[&str]], on_failure: OnFailure) -> WorkflowSpec {
    WorkflowSpec {
        name: "swarm".into(),
        goal: "Every part of the project is finished and put together.".into(),
        phases: phases
            .iter()
            .enumerate()
            .map(|(i, names)| PhaseSpec { name: format!("p{}", i + 1), goal: "The parts of this phase are finished.".into(), tasks: names.iter().map(|n| task(n)).collect(), ..Default::default() })
            .collect(),
        on_failure,
        ..Default::default()
    }
}

struct Fx {
    team: Arc<Team>,
    daemon: DaemonHandle,
    c: Client,
    cat: CategoryId,
    boss: AgentInfo,
    dir: PathBuf,
    _home: tempfile::TempDir,
}

fn config(dir: &std::path::Path, team: &Arc<Team>) -> DaemonConfig {
    let mut cfg = DaemonConfig::with_data_dir(dir.join("h"));
    cfg.extra_backends = vec![Backend::Chat(Arc::new(Model(team.clone())))];
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = false;
    cfg.allow_network = false;
    cfg.subzero = false;
    cfg.swarm.combines = 0;
    cfg.swarm.gather = Duration::from_millis(300);
    cfg.swarm.not_merged = [Duration::from_millis(200); 2];
    cfg.claude_binary = Some(dir.join("no-claude-here"));
    cfg
}

/// A project with `README.md`, `shared.txt` ("base") and `files`, and an agent `boss` on Pragma.
async fn project(team: Arc<Team>, files: &[(&str, &[u8])]) -> Fx {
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
    let (watcher, gates) = (Client::connect(daemon.socket_path(), "left").await.unwrap(), team.clone());
    tokio::spawn(async move {
        while let Ok(Response::Workflows(all)) = watcher.call(Request::ListWorkflows { category: None }).await {
            if all.iter().any(|w| w.task("left").is_some_and(|t| t.is_done())) {
                return gates.open(LEFT_IN);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    // Nobody but the agents of the plan: these tests count them.
    c.call(Request::SetSetting { key: tuning::settings::PRAGMA_REVIEW_ROUNDS.into(), value: json!(0) }).await.unwrap();
    Fx { team, daemon, c, cat: cat.id, boss, dir, _home: home }
}

impl Fx {
    async fn start(&self, spec: WorkflowSpec) -> Result<WorkflowStatus, String> {
        match self.c.call(Request::StartWorkflow { category: self.cat, spec, owner: Some(self.boss.id) }).await {
            Ok(Response::Workflow(w)) => Ok(w),
            Ok(other) => panic!("{other:?}"),
            Err(e) => Err(e.to_string()),
        }
    }

    async fn workflow(&self) -> WorkflowStatus {
        match self.c.call(Request::ListWorkflows { category: None }).await.unwrap() {
            Response::Workflows(l) => l.into_iter().next().expect("a workflow"),
            other => panic!("{other:?}"),
        }
    }

    async fn agents(&self) -> Vec<AgentInfo> {
        match self.c.call(Request::ListAgents { category: Some(self.cat) }).await.unwrap() {
            Response::Agents(a) => a,
            other => panic!("{other:?}"),
        }
    }

    /// The workers that were started, by name.
    async fn workers(&self) -> Vec<String> {
        let mut names: Vec<String> = self.agents().await.into_iter().filter(|a| a.meta.workflow.is_some()).map(|a| a.spec.name).collect();
        names.sort();
        names
    }

    async fn branch(&self, name: &str) -> String { self.agents().await.into_iter().find(|a| a.spec.name == name).unwrap_or_else(|| panic!("no agent {name}")).branch }

    /// A file on an agent's branch (what was committed or merged, not its working copy).
    async fn on(&self, agent: &str, path: &str) -> Option<String> {
        let branch = Some(self.branch(agent).await);
        match self.c.call(Request::ReadFile { category: self.cat, path: path.into(), branch, max_bytes: None }).await {
            Ok(Response::FileContents(f)) => Some(f.text.unwrap_or_else(|| format!("({} bytes)", f.size))),
            Ok(other) => panic!("{other:?}"),
            Err(_) => None,
        }
    }

    async fn files(&self, agent: &str) -> Vec<String> {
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
    fn disk(&self, path: &str) -> Option<String> { std::fs::read(self.boss.workdir.join(path)).ok().map(|b| String::from_utf8_lossy(&b).into_owned()) }

    async fn merges(&self) -> Vec<PendingMerge> {
        match self.c.call(Request::PendingMerges { category: self.cat }).await.unwrap() {
            Response::PendingMerges(m) => m,
            other => panic!("{other:?}"),
        }
    }

    /// What the system said in the orchestrator's room.
    async fn told(&self) -> Vec<String> {
        match self.c.call(Request::History { room: self.boss.room, before: None, limit: 200 }).await.unwrap() {
            Response::Messages(m) => m.into_iter().filter(|m| m.author == Author::System).map(|m| m.text()).collect(),
            other => panic!("{other:?}"),
        }
    }

    async fn tool(&self, name: &str, input: Value) -> ToolOutput {
        match self.c.call(Request::InvokeTool { agent: self.boss.id, name: name.into(), input }).await.unwrap() {
            Response::ToolOutput(o) => o,
            other => panic!("{other:?}"),
        }
    }

    async fn until(&self, what: &str, done: impl Fn(&WorkflowStatus) -> bool) -> WorkflowStatus {
        let started = Instant::now();
        loop {
            let w = self.workflow().await;
            if done(&w) {
                return w;
            }
            assert!(started.elapsed() < WAIT, "never happened: {what}\n{w:#?}\nthe orchestrator was told: {:#?}", self.told().await);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// It waits for the orchestrator (or the owner) to decide a merge.
    async fn waits(&self, kind: WaitKind) -> WorkflowWait { self.until(&format!("it waits: {kind:?}"), |w| w.waiting.as_ref().is_some_and(|x| x.kind == kind && x.merge.is_some())).await.waiting.unwrap() }

    /// The workflow has ended, its one report was answered, and nothing goes on: no worker is on, the orchestrator is
    /// idle, no model is asked any more. The status and the report.
    async fn ended(&self) -> (WorkflowStatus, String) {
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
    async fn restart(self, edit: impl FnOnce(&mut Value)) -> Fx {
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

fn state<'a>(w: &'a WorkflowStatus, task: &str) -> &'a TaskState { &w.phases.iter().flat_map(|p| &p.tasks).find(|t| t.name == task).unwrap().state }

/// `left` and `right` change the same line, and `left` is always the one that is merged first.
fn left_and_right() -> Vec<(&'static str, Vec<Step>)> {
    vec![
        ("left", vec![put("shared.txt", "left\n").after("go"), finish("Wrote left into shared.txt.")]),
        ("right", vec![put("shared.txt", "right\n").after("go"), write("right.txt", "only right\n"), finish("Wrote right into shared.txt.").after(LEFT_IN)]),
        ("check", vec![bash("cat shared.txt right.txt > seen.txt 2>&1; LC_ALL=C ls -1 >> seen.txt"), finish("Wrote seen.txt.")]),
    ]
}

// ───────────────────────────── the same lines ─────────────────────────────

/// Two workers of one phase change the same line. The orchestrator is asked once, combines both, and the next phase
/// works on exactly that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_orchestrator_combines_two_versions_and_the_next_phase_sees_them() {
    let combine = vec![call("merge_conflicts", json!({})), put("shared.txt", "left and right\n"), pick("shared.txt", "combined"), land(), say("Merged both.")];
    let f = project(Team::new(left_and_right(), vec![(NOTICE, combine)]), &[]).await;
    f.team.open("go");
    f.start(plan(&[&["left", "right"], &["check"]], OnFailure::StopAll)).await.unwrap();
    let (w, report) = f.ended().await;

    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (3, 3)), "{report}");
    assert_eq!(f.workers().await, ["check", "left", "right"], "one agent per task");
    // Every branch holds what its agent made; the orchestrator's holds both, on the branch and on disk.
    assert_eq!(f.on("left", "shared.txt").await.as_deref(), Some("left\n"));
    assert_eq!(f.on("right", "shared.txt").await.as_deref(), Some("right\n"));
    assert_eq!(f.on("boss", "shared.txt").await.as_deref(), Some("left and right\n"));
    assert_eq!(f.disk("shared.txt").as_deref(), Some("left and right\n"));
    assert_eq!(f.disk("right.txt").as_deref(), Some("only right\n"));
    assert_eq!(f.on("boss", "seen.txt").await.as_deref(), Some("left and right\nonly right\nREADME.md\nright.txt\nseen.txt\nshared.txt\n"), "the next phase saw exactly the merged state");
    // It was told twice: the merge that waits, and the report. No reminder, and no turn for the worker.
    let told = f.told().await;
    assert_eq!((told.iter().filter(|t| t.contains(NOTICE)).count(), told.len(), f.team.turns("boss")), (1, 2, 2), "{told:#?}");
    assert_eq!(f.team.turns("right"), 1, "a worker whose task is over is not woken for the merge");
    assert!(report.contains("is done: 3 of 3 tasks done, 3 agents") && !report.contains("Not merged"), "{report}");
    assert!(f.merges().await.is_empty());
    f.daemon.shutdown().await;
}

/// Three workers change the same line: two merges wait, one after the other, and each decision counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_workers_on_one_line_are_decided_one_after_the_other() {
    let edit = |n: &str| vec![put("shared.txt", &format!("{n}\n")), write(&format!("{n}.txt"), &format!("{n}\n")), finish(&format!("Wrote {n}."))];
    let workers = vec![("one", edit("one")), ("two", edit("two")), ("three", edit("three"))];
    let f = project(Team::new(workers, vec![(NOTICE, vec![pick("shared.txt", "incoming"), land(), say("Decided.")])]), &[]).await;
    f.start(plan(&[&["one", "two", "three"]], OnFailure::StopAll)).await.unwrap();
    let (w, report) = f.ended().await;
    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (3, 3)), "{report}");
    assert_eq!(f.on("boss", "shared.txt").await.as_deref(), Some("three\n"), "in the order of the plan, the last decision wins");
    assert_eq!(f.files("boss").await, ["README.md", "one.txt", "shared.txt", "three.txt", "two.txt"], "what nobody disputed is all there");
    let told = f.told().await;
    assert_eq!(told.iter().filter(|t| t.contains(NOTICE)).count(), 2, "asked once per merge: {told:#?}");
    assert_eq!(told.iter().filter(|t| t.contains(REMINDER)).count(), 0, "{told:#?}");
    assert!(f.merges().await.is_empty() && !report.contains("Not merged"), "{report}");
    f.daemon.shutdown().await;
}

/// The orchestrator was turned off when the conflict came: it is brought back for it, decides, and gets the report.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_orchestrator_that_is_off_is_brought_back_to_decide() {
    let decide = || vec![pick("shared.txt", "incoming"), land(), say("Decided.")];
    let f = project(Team::new(left_and_right(), vec![(NOTICE, decide()), (REMINDER, decide())]), &[]).await;
    f.start(plan(&[&["left", "right"], &["check"]], OnFailure::StopAll)).await.unwrap();
    f.c.call(Request::AgentOff { agent: AgentRef::Id { id: f.boss.id }, confirm_busy: true }).await.unwrap();
    f.team.open("go");
    let (w, report) = f.ended().await;
    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (3, 3)), "{report}");
    assert_eq!(f.on("boss", "shared.txt").await.as_deref(), Some("right\n"));
    assert_eq!(f.disk("shared.txt").as_deref(), Some("right\n"));
    assert_eq!(f.team.turns("boss"), 2, "one turn to decide, one for the report: {:#?}", f.told().await);
    f.daemon.shutdown().await;
}

/// Two workers change different lines of one file: nobody is asked, both changes are there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn different_lines_of_one_file_need_no_decision() {
    let lines: String = (1..=20).map(|i| format!("line {i}\n")).collect();
    let sed = |from: &str, to: &str| vec![bash(&format!("sed 's/^{from}$/{to}/' list.txt > list.new; mv list.new list.txt")), finish(&format!("Changed {from}."))];
    let workers = vec![("top", sed("line 2", "top")), ("low", sed("line 18", "low"))];
    let f = project(Team::new(workers, vec![]), &[("list.txt", lines.as_bytes())]).await;
    f.start(plan(&[&["top", "low"]], OnFailure::StopAll)).await.unwrap();
    let (w, report) = f.ended().await;
    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (2, 2)), "{report}");
    assert_eq!(f.on("boss", "list.txt").await, Some(lines.replace("line 2\n", "top\n").replace("line 18\n", "low\n")));
    assert_eq!(f.told().await.len(), 1, "only the report");
    f.daemon.shutdown().await;
}

/// The orchestrator commits to the disputed file before it decides, so its finish finds a moved branch and the merge
/// waits again under another id. The workflow follows it to its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_that_waits_again_under_another_id_is_followed() {
    // The second time the commit has nothing new, so the finish lands.
    let decide = vec![put("shared.txt", "mine\n"), call("commit", json!({"message": "mine first"})), pick("shared.txt", "incoming"), land(), say("Tried.")];
    let f = project(Team::new(left_and_right(), vec![(NOTICE, decide)]), &[]).await;
    f.team.open("go");
    f.start(plan(&[&["left", "right"], &["check"]], OnFailure::StopAll)).await.unwrap();
    let (w, report) = f.ended().await;
    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (3, 3)), "{report}");
    let told = f.told().await;
    assert_eq!(told.iter().filter(|t| t.contains(NOTICE)).count(), 2, "{told:#?}");
    assert_eq!(f.on("boss", "seen.txt").await.as_deref(), Some("right\nonly right\nREADME.md\nright.txt\nseen.txt\nshared.txt\n"), "{:#?}", f.team.results("boss"));
    assert_eq!(f.disk("shared.txt").as_deref(), Some("right\n"));
    assert!(f.merges().await.is_empty());
    f.daemon.shutdown().await;
}

// ───────────────────────────── not decided ─────────────────────────────

/// The orchestrator never decides: it is reminded twice, then the owner is asked and nothing burns money. The owner
/// decides and finishes the merge, and the workflow goes on by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nobody_decides_until_the_owner_does() {
    let f = project(Team::new(left_and_right(), vec![(NOTICE, vec![say("Later.")]), (REMINDER, vec![say("Not now.")])]), &[]).await;
    f.team.open("go");
    f.start(plan(&[&["left", "right"], &["check"]], OnFailure::StopAll)).await.unwrap();
    let wait = f.waits(WaitKind::Owner).await;
    assert_eq!(wait.text, "Merging @right into your branch needs a decision on 1 file.");
    let told = f.told().await;
    assert_eq!((told.iter().filter(|t| t.contains(NOTICE)).count(), told.iter().filter(|t| t.contains(REMINDER)).count()), (1, 2), "{told:#?}");
    let asked = f.team.total();
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(f.team.total(), asked, "nobody is asked any more while it waits for the owner");
    // Nothing moved, nothing of the next phase began, nobody but the orchestrator is on.
    assert_eq!(f.on("boss", "shared.txt").await.as_deref(), Some("left\n"));
    assert_eq!(f.workers().await, ["left", "right"]);
    assert!(f.agents().await.iter().filter(|a| a.meta.workflow.is_some()).all(|a| if a.spec.name == "right" { a.state == AgentState::Idle } else { a.state == AgentState::Stopped }));

    let merge = f.merges().await.pop().unwrap().id;
    assert_eq!(wait.merge.as_deref(), Some(merge.as_str()));
    let pick = ConflictChoice::Side { side: CandidateSide::Theirs };
    f.c.call(Request::ResolveFile { category: f.cat, merge: merge.clone(), path: "shared.txt".into(), pick, why: "right is right".into() }).await.unwrap();
    f.c.call(Request::FinishMerge { category: f.cat, merge }).await.unwrap();
    let (w, report) = f.ended().await;
    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (3, 3)), "{report}");
    assert_eq!(f.on("boss", "seen.txt").await.as_deref(), Some("right\nonly right\nREADME.md\nright.txt\nseen.txt\nshared.txt\n"));
    assert_eq!(f.disk("shared.txt").as_deref(), Some("right\n"), "the orchestrator's working copy has what the owner decided");
    f.daemon.shutdown().await;
}

/// The orchestrator ignored both reminders, then the owner decides the last file. Nothing is left to decide: the
/// orchestrator is told to finish, as it is after a question, and the workflow does not wait for another click.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_the_owner_decided_the_last_file_the_merge_is_finished() {
    let team = Team::new(left_and_right(), vec![(NOTICE, vec![say("Later.")]), ("every file is decided", vec![land(), say("Landed.")]), (REMINDER, vec![say("Not now.")])]);
    let f = project(team, &[]).await;
    f.team.open("go");
    f.start(plan(&[&["left", "right"]], OnFailure::StopAll)).await.unwrap();
    f.waits(WaitKind::Owner).await;
    let merge = f.merges().await.pop().unwrap().id;
    let pick = ConflictChoice::Side { side: CandidateSide::Theirs };
    f.c.call(Request::ResolveFile { category: f.cat, merge, path: "shared.txt".into(), pick, why: "right is right".into() }).await.unwrap();
    // SETTLE is 3 s: three times that is more than enough to be told.
    let started = Instant::now();
    while !f.workflow().await.state.is_finished() {
        assert!(started.elapsed() < Duration::from_secs(9), "everything is decided and it still waits: {:?}\n{:#?}", f.workflow().await.waiting, f.told().await);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (w, report) = f.ended().await;
    assert_eq!((w.state, f.on("boss", "shared.txt").await.as_deref()), (WorkflowState::Done, Some("right\n")), "{report}");
    f.daemon.shutdown().await;
}

/// The orchestrator asks the owner about a file: it is not reminded of it. The owner decides the file only; the
/// orchestrator finishes the merge.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_question_to_the_owner_is_not_nagged_about() {
    let ask = vec![call("ask_about_conflict", json!({"merge": "$MERGE", "path": "shared.txt", "question": "Left or right?"})), say("I asked.")];
    let f = project(Team::new(left_and_right(), vec![(NOTICE, ask), (REMINDER, vec![land(), say("Landed.")])]), &[]).await;
    f.team.open("go");
    f.start(plan(&[&["left", "right"]], OnFailure::StopAll)).await.unwrap();
    f.waits(WaitKind::Owner).await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    let told = f.told().await;
    assert_eq!((told.len(), f.team.turns("boss")), (1, 1), "only the merge itself was announced: {told:#?}");
    let merge = f.merges().await.pop().unwrap().id;
    let pick = ConflictChoice::Side { side: CandidateSide::Ours };
    f.c.call(Request::ResolveFile { category: f.cat, merge, path: "shared.txt".into(), pick, why: "left it is".into() }).await.unwrap();
    let (w, report) = f.ended().await;
    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (2, 2)), "{report}");
    assert_eq!((f.on("boss", "shared.txt").await.as_deref(), f.on("boss", "right.txt").await.as_deref()), (Some("left\n"), Some("only right\n")));
    let told = f.told().await;
    assert_eq!(told.iter().filter(|t| t.contains(REMINDER)).count(), 1, "one word that it is decided and has to be finished: {told:#?}");
    f.daemon.shutdown().await;
}

/// Nobody decides for 24 hours (over a restart of mlcd): it still waits for the owner, without a further turn of anybody,
/// and his decision lets it go on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_nobody_decides_for_a_day_still_waits_for_the_owner() {
    let f = project(Team::new(left_and_right(), vec![(NOTICE, vec![say("Later.")]), (REMINDER, vec![say("Not now.")])]), &[]).await;
    f.team.open("go");
    f.start(plan(&[&["left", "right"], &["check"]], OnFailure::StopAll)).await.unwrap();
    f.waits(WaitKind::Owner).await;
    let turns = f.team.turns("boss");
    let f = f
        .restart(|rec| {
            let since = rec["merge"]["since_ms"].as_u64().expect("the merge that waits is in the record");
            rec["merge"]["since_ms"] = json!(since - 25 * 60 * 60 * 1000);
        })
        .await;
    // The waiting is never given up: the work is finished and only its owner can say what becomes of it.
    f.waits(WaitKind::Owner).await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    let w = f.workflow().await;
    assert_eq!((w.state, f.team.turns("boss")), (WorkflowState::Running, turns), "{w:#?}");
    assert_eq!(f.workers().await, ["left", "right"], "what needs it has not begun");
    let merge = f.merges().await.pop().expect("the merge still waits").id;
    let pick = ConflictChoice::Side { side: CandidateSide::Theirs };
    f.c.call(Request::ResolveFile { category: f.cat, merge: merge.clone(), path: "shared.txt".into(), pick, why: "right is right".into() }).await.unwrap();
    f.c.call(Request::FinishMerge { category: f.cat, merge }).await.unwrap();
    let (w, report) = f.ended().await;
    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (3, 3)), "{report}");
    assert_eq!(f.on("boss", "shared.txt").await.as_deref(), Some("right\n"));
    f.daemon.shutdown().await;
}

/// mlcd restarts while a merge waits: the orchestrator is reminded after the restart, decides, and the workflow goes on
/// without starting anybody twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_merge_that_waits_survives_a_restart() {
    let f = project(Team::new(left_and_right(), vec![(NOTICE, vec![say("Later.")]), (REMINDER, vec![pick("shared.txt", "incoming"), land(), say("Decided.")])]), &[]).await;
    f.team.open("go");
    f.start(plan(&[&["left", "right"], &["check"]], OnFailure::StopAll)).await.unwrap();
    f.waits(WaitKind::Merge).await;
    let f = f.restart(|_| {}).await;
    let (w, report) = f.ended().await;
    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (3, 3)), "{report}");
    assert_eq!(f.workers().await, ["check", "left", "right"]);
    assert_eq!((f.team.turns("left"), f.team.turns("right")), (1, 1), "finished tasks are not run again");
    assert_eq!(f.on("boss", "seen.txt").await.as_deref(), Some("right\nonly right\nREADME.md\nright.txt\nseen.txt\nshared.txt\n"));
    assert!(f.merges().await.is_empty());
    f.daemon.shutdown().await;
}

/// The owner abandons the merge: that task failed, its work stays on its branch, and the report says both.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_abandoned_merge_fails_its_task_and_stops_the_workflow() {
    let f = project(Team::new(left_and_right(), vec![(NOTICE, vec![say("Later.")])]), &[]).await;
    f.team.open("go");
    f.start(plan(&[&["left", "right"], &["check"]], OnFailure::StopAll)).await.unwrap();
    let merge = f.waits(WaitKind::Merge).await.merge.unwrap();
    f.c.call(Request::AbortMerge { category: f.cat, merge }).await.unwrap();
    let (w, report) = f.ended().await;
    assert_eq!((w.state, state(&w, "check")), (WorkflowState::Failed, &TaskState::Skipped), "{report}");
    assert!(matches!(state(&w, "right"), TaskState::Failed { error } if error.contains("abandoned")), "{w:#?}");
    assert_eq!(f.workers().await, ["left", "right"]);
    assert_eq!((f.on("boss", "shared.txt").await.as_deref(), f.on("boss", "right.txt").await), (Some("left\n"), None));
    assert_eq!(f.on("right", "shared.txt").await.as_deref(), Some("right\n"), "the work is on its own branch");
    let right = f.branch("right").await;
    assert!(report.contains(&format!("Not merged into your branch: {right} (@right)")) && report.contains("Wrote right into shared.txt."), "{report}");
    assert!(f.merges().await.is_empty());
    f.daemon.shutdown().await;
}

/// The same with `on_failure: continue`: the others do not wait for the decision, and the next phase starts
/// without the abandoned part and is told so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_an_abandoned_merge_a_workflow_that_continues_goes_on_without_it() {
    let mut workers = left_and_right();
    workers.push(("third", vec![write("third.txt", "third\n"), finish("Wrote third.txt.")]));
    let f = project(Team::new(workers, vec![(NOTICE, vec![say("Later.")])]), &[]).await;
    f.team.open("go");
    f.start(plan(&[&["left", "right", "third"], &["check"]], OnFailure::Continue)).await.unwrap();
    let merge = f.waits(WaitKind::Merge).await.merge.unwrap();
    f.until("third does not wait for the decision", |w| w.task("third").unwrap().is_done()).await;
    assert_eq!(f.on("boss", "third.txt").await.as_deref(), Some("third\n"));
    f.c.call(Request::AbortMerge { category: f.cat, merge }).await.unwrap();
    let (w, report) = f.ended().await;
    assert_eq!((w.state, w.progress().1), (WorkflowState::Done, 4), "{report}");
    let seen = f.on("boss", "seen.txt").await.unwrap_or_default();
    assert!(seen.starts_with("left\n") && seen.ends_with("README.md\nseen.txt\nshared.txt\nthird.txt\n"), "{seen}");
    let Response::Messages(m) = f.c.call(Request::History { room: f.agents().await.into_iter().find(|a| a.spec.name == "check").unwrap().room, before: None, limit: 50 }).await.unwrap() else { panic!() };
    let given = m[0].text();
    assert!(given.contains("- right FAILED: ") && given.contains("abandoned") && given.contains("- third: Wrote third.txt."), "{given}");
    assert!(report.contains("Not merged into your branch: ") && report.contains("3 of 4 tasks done"), "{report}");
    f.daemon.shutdown().await;
}

/// The owner cancels while a merge waits: no reminder follows, the finished work stays where it is, and the report says
/// where and that the merge still waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_while_a_merge_waits_ends_everything() {
    let f = project(Team::new(left_and_right(), vec![(NOTICE, vec![say("Later.")])]), &[]).await;
    f.team.open("go");
    let id = f.start(plan(&[&["left", "right"], &["check"]], OnFailure::StopAll)).await.unwrap().id;
    let merge = f.waits(WaitKind::Merge).await.merge.unwrap();
    f.c.call(Request::CancelWorkflow { id }).await.unwrap();
    let (w, report) = f.ended().await;
    assert_eq!((w.state, state(&w, "check")), (WorkflowState::Cancelled, &TaskState::Skipped), "{report}");
    let asked = f.team.total();
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!((f.team.total(), f.told().await.iter().filter(|t| t.contains(REMINDER)).count()), (asked, 0), "nobody is reminded of it any more");
    assert_eq!((f.on("boss", "shared.txt").await.as_deref(), f.on("right", "right.txt").await.as_deref()), (Some("left\n"), Some("only right\n")));
    assert!(report.contains(&format!("Not merged into your branch: {} (@right)", f.branch("right").await)), "{report}");
    assert_eq!(f.merges().await.len(), 1, "it stays for the owner");
    assert!(report.contains(&merge), "the orchestrator has to know that merge {merge} still waits and blocks its next workflow:\n{report}");
    f.daemon.shutdown().await;
}

/// One worker failed, two others finished and disagree: the finished work is still decided and merged before the
/// workflow ends as failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn finished_work_of_a_failed_phase_is_still_merged() {
    let mut workers = left_and_right();
    workers.push(("bad", vec![finish("FAILED: no such thing.").after("bad")]));
    let f = project(Team::new(workers, vec![(NOTICE, vec![pick("shared.txt", "incoming"), land(), say("Decided.")])]), &[]).await;
    f.team.open("go");
    f.start(plan(&[&["left", "right", "bad"], &["check"]], OnFailure::StopAll)).await.unwrap();
    f.until("left and right are done", |w| w.progress().0 == 2).await;
    f.team.open("bad");
    let (w, report) = f.ended().await;
    assert_eq!((w.state, state(&w, "check")), (WorkflowState::Failed, &TaskState::Skipped), "{report}");
    assert_eq!((f.on("boss", "shared.txt").await.as_deref(), f.on("boss", "right.txt").await.as_deref()), (Some("right\n"), Some("only right\n")));
    assert!(report.contains("- bad (@bad) FAILED: no such thing.") && !report.contains("(@right). What"), "{report}");
    assert!(f.merges().await.is_empty());
    f.daemon.shutdown().await;
}

// ───────────────────────────── the orchestrator's own edits ─────────────────────────────

/// The orchestrator has uncommitted edits in other files while the workers' work lands: they stay, the next phase does
/// not see them, and at the end both are on its branch and on disk.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uncommitted_edits_of_the_orchestrator_in_other_files_stay() {
    let workers = vec![
        ("left", vec![put("shared.txt", "left\n").after("go"), write("left.txt", "new\n"), finish("Wrote shared.txt and left.txt.")]),
        ("check", vec![bash("LC_ALL=C ls -1 > seen.txt; cat README.md shared.txt >> seen.txt"), finish("Wrote seen.txt.")]),
    ];
    let look = vec![call("read_file", json!({"path": "left.txt"})), say("Checked.")];
    let f = project(Team::new(workers, vec![(REPORT, look)]), &[]).await;
    f.start(plan(&[&["left"], &["check"]], OnFailure::StopAll)).await.unwrap();
    for (path, content) in [("README.md", "# mine\n"), ("draft.md", "my draft\n")] {
        let o = f.tool("write_file", json!({"path": path, "content": content})).await;
        assert!(!o.is_error, "{o:?}");
    }
    f.team.open("go");
    let (w, report) = f.ended().await;
    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (2, 2)), "{report}");
    assert_eq!(f.on("boss", "seen.txt").await.as_deref(), Some("README.md\nleft.txt\nseen.txt\nshared.txt\n# demo\nleft\n"), "the workers saw commits, never the orchestrator's drafts");
    for (path, content) in [("README.md", "# mine\n"), ("draft.md", "my draft\n"), ("shared.txt", "left\n"), ("left.txt", "new\n")] {
        assert_eq!((f.on("boss", path).await.as_deref(), f.disk(path).as_deref()), (Some(content), Some(content)), "{path} on the branch and on disk");
    }
    assert!(f.merges().await.is_empty());
    // "Everything is on your branch. Check it": when it looks, the files must be there, or it must be told how to get them.
    let looked = f.team.results("boss").join("\n");
    assert!(looked.contains("new") || report.contains("next commit") || report.contains("uncommitted"), "the report says to check, the file is not in its working copy, and nothing tells it why.\nit read: {looked}\n{report}");
    f.daemon.shutdown().await;
}

/// The orchestrator has uncommitted edits in the very file a worker changed: its version is never overwritten, it is
/// asked, and the workflow is not held up by it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uncommitted_edits_of_the_orchestrator_in_the_same_file_are_merged_with_a_decision() {
    let workers = vec![
        ("left", vec![put("shared.txt", "left\n").after("go"), finish("Wrote shared.txt.")]),
        ("check", vec![bash("cp shared.txt seen.txt"), finish("Wrote seen.txt.")]),
    ];
    let combine = vec![put("shared.txt", "left and mine\n"), pick("shared.txt", "combined"), land(), say("Merged with mine.")];
    let f = project(Team::new(workers, vec![(NOTICE, combine)]), &[]).await;
    f.start(plan(&[&["left"], &["check"]], OnFailure::StopAll)).await.unwrap();
    assert!(!f.tool("write_file", json!({"path": "shared.txt", "content": "mine\n"})).await.is_error);
    f.team.open("go");
    let (w, report) = f.ended().await;
    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (2, 2)), "{report}");
    assert_eq!(f.on("boss", "seen.txt").await.as_deref(), Some("left\n"), "the next phase saw the worker's version, committed");
    assert_eq!((f.on("boss", "shared.txt").await.as_deref(), f.disk("shared.txt").as_deref()), (Some("left and mine\n"), Some("left and mine\n")), "{:#?}", f.told().await);
    assert!(f.merges().await.is_empty());
    let status = f.tool("vcs_status", json!({})).await;
    assert!(status.output.starts_with("Clean"), "{}", status.output);
    f.daemon.shutdown().await;
}

/// Two workers conflict in a file that the orchestrator edits too, and it combines all three in its working copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_conflict_in_a_file_the_orchestrator_edits_too_keeps_all_three() {
    let combine = vec![put("shared.txt", "left, right and mine\n"), pick("shared.txt", "combined"), land(), say("All three.")];
    let f = project(Team::new(left_and_right(), vec![(NOTICE, combine)]), &[]).await;
    f.start(plan(&[&["left", "right"], &["check"]], OnFailure::StopAll)).await.unwrap();
    for (path, content) in [("shared.txt", "mine\n"), ("draft.md", "my draft\n")] {
        assert!(!f.tool("write_file", json!({"path": path, "content": content})).await.is_error);
    }
    f.team.open("go");
    let (w, report) = f.ended().await;
    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (3, 3)), "{report}");
    for (path, content) in [("shared.txt", "left, right and mine\n"), ("draft.md", "my draft\n"), ("right.txt", "only right\n")] {
        assert_eq!((f.on("boss", path).await.as_deref(), f.disk(path).as_deref()), (Some(content), Some(content)), "{path}: {:#?}", f.told().await);
    }
    assert!(f.merges().await.is_empty(), "{:#?}", f.merges().await);
    f.daemon.shutdown().await;
}

/// The owner writes to the orchestrator while the swarm runs, so its uncommitted edits are committed in the middle and
/// wait for a decision while the next phase lands in the same file. Nobody's version is lost and nothing waits at the end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_orchestrators_own_merge_and_the_workers_do_not_disturb_each_other() {
    let workers = vec![
        ("left", vec![put("shared.txt", "left\n").after("go"), finish("Wrote shared.txt.")]),
        ("check", vec![put("shared.txt", "left, checked\n").after("go on"), finish("Checked shared.txt.")]),
    ];
    let combine = vec![put("shared.txt", "left, checked and mine\n").after("decide"), pick("shared.txt", "combined"), land(), say("Merged.")];
    let f = project(Team::new(workers, vec![("How is it going", vec![say("Fine.")]), (NOTICE, combine)]), &[]).await;
    f.start(plan(&[&["left"], &["check"]], OnFailure::StopAll)).await.unwrap();
    assert!(!f.tool("write_file", json!({"path": "shared.txt", "content": "mine\n"})).await.is_error);
    f.team.open("go");
    f.until("the second phase runs", |w| w.current_phase == 1).await;
    f.c.call(Request::SendMessage { room: f.boss.room, text: "How is it going?".into() }).await.unwrap();
    let started = Instant::now();
    while f.merges().await.is_empty() {
        assert!(started.elapsed() < WAIT, "its commit raced the branch: {:#?}", f.told().await);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    f.team.open("go on");
    let w = f.until("the workflow is not held up by it", |w| w.state.is_finished()).await;
    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (2, 2)));
    f.team.open("decide");
    let (_, report) = f.ended().await;
    assert!(f.merges().await.is_empty(), "{report}\n{:#?}", f.team.results("boss"));
    assert_eq!((f.on("boss", "shared.txt").await.as_deref(), f.disk("shared.txt").as_deref()), (Some("left, checked and mine\n"), Some("left, checked and mine\n")));
    f.daemon.shutdown().await;
}

/// A worker deletes the file the orchestrator is editing: its edits stay on disk, it is asked, and what it keeps is on
/// its branch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_deletes_the_file_the_orchestrator_edits() {
    let workers = vec![("prune", vec![call("delete_file", json!({"path": "shared.txt"})).after("go"), call("delete_file", json!({"path": "gone.txt"})), finish("Deleted both.")])];
    let f = project(Team::new(workers, vec![(NOTICE, vec![pick("shared.txt", "incoming"), land(), say("I keep mine.")])]), &[("gone.txt", b"old\n")]).await;
    f.start(plan(&[&["prune"]], OnFailure::StopAll)).await.unwrap();
    assert!(!f.tool("write_file", json!({"path": "shared.txt", "content": "mine\n"})).await.is_error);
    f.team.open("go");
    let (w, report) = f.ended().await;
    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (1, 1)), "{report}");
    assert_eq!((f.on("boss", "shared.txt").await.as_deref(), f.disk("shared.txt").as_deref()), (Some("mine\n"), Some("mine\n")), "{:#?}", f.told().await);
    assert_eq!((f.on("boss", "gone.txt").await, f.disk("gone.txt")), (None, None));
    assert!(f.merges().await.is_empty());
    f.daemon.shutdown().await;
}

// ───────────────────────────── what a worker leaves behind ─────────────────────────────

/// A worker that only looked has no commit: that is no failure, nothing is merged, and its words reach the next phase.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_without_a_commit_is_done_and_merges_nothing() {
    let workers = vec![("look", vec![call("read_file", json!({"path": "shared.txt"})), finish("It says base.")]), ("check", vec![finish("Agreed.")])];
    let f = project(Team::new(workers, vec![]), &[]).await;
    let head = |f: &Fx| {
        let (c, cat, branch) = (f.c.clone(), f.cat, f.boss.branch.clone());
        async move {
            match c.call(Request::Log { category: cat, branch: Some(branch), limit: 1 }).await.unwrap() {
                Response::Log(l) => l[0].id,
                other => panic!("{other:?}"),
            }
        }
    };
    let before = head(&f).await;
    f.start(plan(&[&["look"], &["check"]], OnFailure::StopAll)).await.unwrap();
    let (w, report) = f.ended().await;
    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (2, 2)), "{report}");
    assert_eq!(head(&f).await, before, "no empty merges in its history");
    assert!(report.contains("- look (@look; changed nothing; NOT checked): It says base.") && !report.contains("Not merged"), "{report}");
    f.daemon.shutdown().await;
}

/// Files a worker never committed, from a turn it ended without a report, are on its branch and merged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_a_worker_did_not_commit_are_merged_too() {
    let workers = vec![
        ("messy", vec![write("a.txt", "a\n"), bash("mkdir -p deep/er && printf 'b\\n' > deep/er/b.txt"), say("I wrote both."), write("late.txt", "late\n"), finish("Wrote three files.")]),
        ("check", vec![bash("cat a.txt deep/er/b.txt late.txt > seen.txt 2>&1"), finish("Wrote seen.txt.")]),
    ];
    let f = project(Team::new(workers, vec![]), &[]).await;
    f.start(plan(&[&["messy"], &["check"]], OnFailure::StopAll)).await.unwrap();
    let (w, report) = f.ended().await;
    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (2, 2)), "{report}");
    assert_eq!(f.on("boss", "seen.txt").await.as_deref(), Some("a\nb\nlate\n"));
    assert_eq!(f.team.turns("messy"), 2, "told once to go on");
    assert_eq!(f.files("boss").await, ["README.md", "a.txt", "deep/er/b.txt", "late.txt", "seen.txt", "shared.txt"]);
    f.daemon.shutdown().await;
}

/// The project ignores the folder a worker wrote its result into, so it is on no branch. That must not pass as "done,
/// everything is on your branch": the report has to name the file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_result_in_an_ignored_folder_is_not_lost_without_a_word() {
    let workers = vec![("build", vec![write("out/result.txt", "42\n"), finish("The result is written.")]), ("check", vec![bash("cat out/result.txt > seen.txt 2>&1 || true"), finish("Looked at the result.")])];
    let f = project(Team::new(workers, vec![]), &[(".gitignore", b"out/\n")]).await;
    f.start(plan(&[&["build"], &["check"]], OnFailure::StopAll)).await.unwrap();
    let (_, report) = f.ended().await;
    let merged = f.on("boss", "out/result.txt").await.as_deref() == Some("42\n");
    assert!(merged || report.contains("out/result.txt"), "out/result.txt is only in the worker's working copy and nobody was told:\n{report}");
    // The worker heard it when it wrote the file, and the next phase, which was told "the result is written", as well.
    assert!(f.team.results("build")[0].contains("no commit records it"), "{:#?}", f.team.results("build"));
    let check = f.agents().await.into_iter().find(|a| a.spec.name == "check").unwrap();
    let Response::Messages(m) = f.c.call(Request::History { room: check.room, before: None, limit: 50 }).await.unwrap() else { panic!() };
    assert!(m[0].text().contains("- build: The result is written. (You do not have `out/result.txt`"), "{}", m[0].text());
    f.daemon.shutdown().await;
}

/// A worker is stopped in the middle of its work because another one failed: what it had written is on the branch the
/// report points to.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_unfinished_work_of_a_stopped_worker_is_on_its_branch() {
    let workers = vec![("slow", vec![write("half.txt", "half of it\n"), say("never").after("never")]), ("bad", vec![finish("FAILED: there is no such thing.").after("bad")])];
    let f = project(Team::new(workers, vec![]), &[]).await;
    f.start(plan(&[&["slow", "bad"]], OnFailure::StopAll)).await.unwrap();
    f.until("half of the work is written", |_| !f.team.results("slow").is_empty()).await;
    f.team.open("bad");
    let (w, report) = f.ended().await;
    assert_eq!((w.state, state(&w, "slow")), (WorkflowState::Failed, &TaskState::Cancelled), "{report}");
    let slow = f.branch("slow").await;
    assert!(report.contains(&format!("{slow} (@slow)")), "{report}");
    assert_eq!(f.on("slow", "half.txt").await.as_deref(), Some("half of it\n"), "the report sends the reader to `{slow}`, but the file is only in the stopped worker's working copy:\n{report}");
    f.daemon.shutdown().await;
}

/// The owner removes a worker that had finished, before its phase ends: its work is merged all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_work_of_a_removed_worker_is_still_merged() {
    let workers = vec![("quick", vec![write("quick.txt", "quick\n"), finish("Wrote quick.txt.")]), ("slow", vec![write("slow.txt", "slow\n").after("go"), finish("Wrote slow.txt.")])];
    let f = project(Team::new(workers, vec![]), &[]).await;
    f.start(plan(&[&["quick", "slow"]], OnFailure::StopAll)).await.unwrap();
    f.until("quick is done", |w| matches!(state(w, "quick"), TaskState::Done { .. })).await;
    let quick = f.agents().await.into_iter().find(|a| a.spec.name == "quick").unwrap();
    f.c.call(Request::RemoveAgent { id: quick.id }).await.unwrap();
    f.team.open("go");
    let (w, report) = f.ended().await;
    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (2, 2)), "{report}");
    assert_eq!((f.on("boss", "quick.txt").await.as_deref(), f.on("boss", "slow.txt").await.as_deref()), (Some("quick\n"), Some("slow\n")), "{report}");
    f.daemon.shutdown().await;
}

/// A file that cannot be read for a moment (its mode here; too many open files in a big swarm) is not a deleted file:
/// the worker's commit must not delete it for everybody.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_that_cannot_be_read_is_not_merged_as_deleted() {
    let workers = vec![("work", vec![write("new.txt", "new\n"), bash("chmod 000 shared.txt"), finish("Wrote new.txt."), bash("chmod 644 shared.txt"), finish("Wrote new.txt.")])];
    let f = project(Team::new(workers, vec![]), &[]).await;
    f.start(plan(&[&["work"]], OnFailure::StopAll)).await.unwrap();
    let (_, report) = f.ended().await;
    assert_eq!(f.on("boss", "shared.txt").await.as_deref(), Some("base\n"), "nobody deleted it. {:#?}\n{report}", f.team.results("work"));
    assert_eq!(f.on("boss", "new.txt").await.as_deref(), Some("new\n"));
    assert_eq!(f.disk("shared.txt").as_deref(), Some("base\n"));
    f.daemon.shutdown().await;
}

// ───────────────────────────── deleted and binary files ─────────────────────────────

/// One worker deletes files, the other edits one of them; both replace a picture. Deletions arrive, the disputed files
/// are decided (bytes kept exactly), and the next phase finds that and nothing else.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleted_and_binary_files_arrive_as_decided() {
    let workers = vec![
        ("prune", vec![call("delete_file", json!({"path": "gone.txt"})), call("delete_file", json!({"path": "argued.txt"})), bash("printf 'P\\000\\001\\377' > logo.bin; printf 'N\\000\\376' > new.bin"), finish("Deleted two files, new pictures.")]),
        ("polish", vec![put("argued.txt", "polished\n"), bash("printf 'Q\\000\\002\\375' > logo.bin"), finish("Polished argued.txt and the logo.")]),
        ("check", vec![bash("LC_ALL=C ls -1 > .seen; cat argued.txt >> .seen; od -An -tx1 logo.bin new.bin | tr -s ' \\n' ' ' >> .seen; cp .seen seen.txt; mv .seen seen2.txt"), finish("Wrote seen.txt.")]),
    ];
    let decide = vec![pick("argued.txt", "incoming"), pick("logo.bin", "target"), land(), say("Decided.")];
    let f = project(Team::new(workers, vec![(NOTICE, decide)]), &[("gone.txt", b"old\n"), ("argued.txt", b"rough\n"), ("logo.bin", b"O\x00\x09")]).await;
    f.start(plan(&[&["prune", "polish"], &["check"]], OnFailure::StopAll)).await.unwrap();
    let (w, report) = f.ended().await;
    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (3, 3)), "{report}");
    let notice = f.told().await.into_iter().find(|t| t.contains(NOTICE)).unwrap();
    assert!(notice.contains("on 2 file(s): `argued.txt`, `logo.bin`"), "{notice}");
    let seen = f.on("boss", "seen.txt").await.unwrap_or_default();
    assert_eq!(seen.trim_end(), "README.md\nargued.txt\nlogo.bin\nnew.bin\nshared.txt\npolished\n 50 00 01 ff 4e 00 fe", "exactly the merged state");
    assert_eq!(f.files("boss").await, ["README.md", "argued.txt", "logo.bin", "new.bin", "seen.txt", "seen2.txt", "shared.txt"]);
    // The orchestrator's working copy: the deleted file is gone, the pictures are the same to the byte.
    assert_eq!(f.disk("gone.txt"), None);
    assert_eq!(std::fs::read(f.boss.workdir.join("logo.bin")).unwrap(), b"P\x00\x01\xff");
    assert_eq!(std::fs::read(f.boss.workdir.join("new.bin")).unwrap(), b"N\x00\xfe");
    assert!(f.merges().await.is_empty());
    f.daemon.shutdown().await;
}

/// One worker renames a file, the other edits it: the edit is in the renamed file, and the old one does not come back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_edit_follows_a_file_another_worker_renamed() {
    let lines: String = (1..=20).map(|i| format!("line {i}\n")).collect();
    let workers = vec![("mover", vec![bash("mv list.txt moved.txt"), finish("Renamed it.")]), ("editor", vec![bash("sed 's/^line 9$/edited/' list.txt > list.new; mv list.new list.txt"), finish("Edited line 9.")])];
    let f = project(Team::new(workers, vec![(NOTICE, vec![say("Not expected.")])]), &[("list.txt", lines.as_bytes())]).await;
    f.start(plan(&[&["mover", "editor"]], OnFailure::StopAll)).await.unwrap();
    let (w, report) = f.ended().await;
    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (2, 2)), "{report}");
    assert_eq!(f.files("boss").await, ["README.md", "moved.txt", "shared.txt"], "{:#?}", f.told().await);
    assert_eq!(f.on("boss", "moved.txt").await, Some(lines.replace("line 9\n", "edited\n")));
    f.daemon.shutdown().await;
}

/// One worker makes a file where the other makes a folder: it is asked about, and the choice lands whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_where_another_worker_made_a_folder_is_decided() {
    let workers = vec![("flat", vec![write("notes", "one file\n"), finish("Wrote notes.")]), ("tree", vec![write("notes/a.txt", "a\n"), write("notes/b.txt", "b\n"), write("tree.txt", "tree\n"), finish("Wrote notes/.")])];
    let f = project(Team::new(workers, vec![(NOTICE, vec![pick("notes", "incoming"), land(), say("The folder.")])]), &[]).await;
    f.start(plan(&[&["flat", "tree"]], OnFailure::StopAll)).await.unwrap();
    let (w, report) = f.ended().await;
    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (2, 2)), "{report}\n{:#?}", f.team.results("boss"));
    assert_eq!(f.files("boss").await, ["README.md", "notes/a.txt", "notes/b.txt", "shared.txt", "tree.txt"], "{:#?}", f.team.results("boss"));
    assert_eq!((f.disk("notes/a.txt").as_deref(), f.disk("notes/b.txt").as_deref()), (Some("a\n"), Some("b\n")));
    f.daemon.shutdown().await;
}
