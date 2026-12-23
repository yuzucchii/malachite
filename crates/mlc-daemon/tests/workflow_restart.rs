//! A workflow and a daemon that goes away (docs/specs/pragma.md §4.5): a clean stop (`Request::Shutdown`, what an update
//! does) and a crash (SIGKILL), at every point a workflow can be in. What has to hold each time, whatever was cut:
//! every task ran by one agent, every result is on the orchestrator's branch, the orchestrator got one report and read
//! it, and nothing runs or waits afterwards ([`Rig::check`]).
//!
//! The daemon is a real one in a process of its own: this test binary once more, running only [`child_daemon`]. It is
//! steered through files in `<dir>/ctl`: `hold-<step>` keeps the scripted model at that step (it then writes
//! `at-<step>`), and every model call is a line of `calls`. The steps of a worker are `<task>.write`, `<task>.finish`
//! and `<task>.idle`; those of the orchestrator `boss.start`, `boss.chat`, `boss.report` and `boss.other`.
//! `MLC_KEEP=1` keeps the data dir of a case that failed.

use futures::StreamExt;
use futures::stream::BoxStream;
use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig};
use mlc_llm::{Backend, ChatBackend, ChatEvent, ChatRequest, Content, LlmResult, Role, StopReason};
use mlc_protocol::*;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(30);
const TICK: Duration = Duration::from_millis(10);
const CHILD: &str = "MLC_WORKFLOW_RESTART_DIR";
const FINISHED: &str = "**Task finished.**";

// ───────────────────────────────── the daemon's process ─────────────────────────────────

/// Not a test of its own: the daemon the tests below start, stop and kill. Without [`CHILD`] it does nothing.
#[test]
fn child_daemon() {
    let Some(dir) = std::env::var_os(CHILD).map(PathBuf::from) else { return };
    // Its end: the test's end of this pipe is gone, so the test is.
    std::thread::spawn(|| {
        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
        std::process::exit(3);
    });
    tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap().block_on(async {
        let mut cfg = DaemonConfig::with_data_dir(dir.join("h"));
        cfg.extra_backends = vec![Backend::Chat(Arc::new(Team { ctl: dir.join("ctl") }))];
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.claude_binary = Some(dir.join("no-claude-here"));
        cfg.swarm.apart = Duration::from_millis(50);
        // A conflict is the orchestrator's at once (`workflow_land.rs` has the way before that).
        cfg.swarm.combines = 0;
        Daemon::start(cfg).await.expect("daemon starts").wait().await;
    });
}

/// Plays every agent. What it does next follows from the conversation it is shown, like a real model: after a restart
/// it knows only what mlcd shows it again.
struct Team {
    ctl: PathBuf,
}

fn call(name: &str, args: Value) -> Vec<ChatEvent> {
    let id = format!("c-{name}-{}", MessageId::new().0);
    vec![ChatEvent::ToolCall { call_id: id, name: name.into(), arguments: args.to_string() }, ChatEvent::Done { stop: StopReason::ToolUse }]
}

fn say(text: &str) -> Vec<ChatEvent> { vec![ChatEvent::TextDelta { text: text.into() }, ChatEvent::Done { stop: StopReason::EndTurn }] }

/// Tasks named `clash…` all write the same file.
fn file_of(task: &str) -> String { if task.starts_with("clash") { "notes/shared.md".into() } else { format!("notes/{task}.md") } }

/// The tasks whose summaries the phase before passed on, as the worker reads them.
fn heard(said: &str) -> String {
    let mut all: Vec<&str> = said.lines().filter_map(|l| l.strip_prefix("- ")?.split_once(": Wrote ").map(|(n, _)| n)).collect();
    all.dedup();
    all.join(",")
}

impl Team {
    fn answer(&self, req: &ChatRequest) -> (String, Vec<ChatEvent>) {
        let (mut said, mut own, mut last) = (String::new(), String::new(), String::new());
        // The tools that were called and gave a result, by name.
        let mut calls: BTreeMap<String, String> = BTreeMap::new();
        let mut done: Vec<String> = Vec::new();
        for (role, c) in req.turns.iter().flat_map(|t| t.content.iter().map(move |c| (t.role, c))) {
            match c {
                Content::Text { text } if role == Role::User => {
                    said.push_str(text);
                    said.push('\n');
                    last = text.clone();
                }
                Content::Text { text } => own.push_str(text),
                Content::ToolCall { call_id, name, .. } => {
                    calls.insert(call_id.clone(), name.clone());
                }
                Content::ToolResult { call_id, is_error: false, .. } => done.extend(calls.get(call_id).cloned()),
                _ => {}
            }
        }
        let has = |tool: &str| done.iter().any(|d| d == tool);
        let task = said.split_once("Task from @boss").and_then(|(_, t)| t.split_once("task \"")).and_then(|(_, t)| t.split_once('"')).map(|(n, _)| n.to_string());
        if let Some(t) = task {
            let path = file_of(&t);
            if !has("write_file") {
                let text = if t == "total" { format!("total of {}\n", heard(&said)) } else { format!("{t}\n") };
                return (format!("{t}.write"), call("write_file", json!({"path": path, "content": text})));
            }
            if !has("finish_task") || last.contains("without finish_task") {
                return (format!("{t}.finish"), call("finish_task", json!({"summary": format!("Wrote {path}.")})));
            }
            return (format!("{t}.idle"), say("My task is finished."));
        }
        if !said.contains("Run the plan.") {
            return ("lost".into(), say("Nobody told me what to do."));
        }
        if said.contains("Workflow \"survey\" (") && !own.contains("REPORT READ") {
            return ("boss.report".into(), say("REPORT READ"));
        }
        if last.contains("small talk") {
            return ("boss.chat".into(), say("Nice weather."));
        }
        if !has("run_workflow") && !own.contains("The workflow runs") && last.contains("Run the plan.") {
            let plan: Value = serde_json::from_slice(&std::fs::read(self.ctl.join("plan")).unwrap()).unwrap();
            // Refused because it runs already (a restart cut the first answer): then it runs.
            return match calls.len() {
                0 => ("boss.start".into(), call("run_workflow", plan)),
                _ => ("boss.other".into(), say("The workflow runs.")),
            };
        }
        ("boss.other".into(), say("The workflow runs."))
    }
}

#[async_trait::async_trait]
impl ChatBackend for Team {
    fn provider(&self) -> ProviderId { ProviderId::Custom("mock".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(mlc_llm::mock::mock_models(&self.provider())) }
    async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
        use std::io::Write;
        let (step, answer) = self.answer(&req);
        let mut log = std::fs::OpenOptions::new().append(true).create(true).open(self.ctl.join("calls")).unwrap();
        log.write_all(format!("{step}\n").as_bytes()).unwrap();
        let (hold, at) = (self.ctl.join(format!("hold-{step}")), self.ctl.join(format!("at-{step}")));
        let held = async move {
            while hold.exists() {
                let _ = std::fs::write(&at, "");
                tokio::time::sleep(TICK).await;
            }
            futures::stream::iter(answer.into_iter().map(Ok))
        };
        Ok(Box::pin(futures::stream::once(held).flatten()))
    }
}

// ───────────────────────────────── the rig ─────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq)]
enum Stop {
    Clean,
    Crash,
}
use Stop::{Clean, Crash};

struct Rig {
    dir: PathBuf,
    child: Option<Child>,
    client: Option<Client>,
    /// Task names by phase.
    phases: Vec<Vec<String>>,
    cat: Option<CategoryId>,
    boss: Option<AgentInfo>,
    /// Starts of the daemon.
    starts: usize,
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if std::thread::panicking() && std::env::var_os("MLC_KEEP").is_some() {
            eprintln!("kept for a look: {}", self.dir.display());
        } else {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

fn task(name: &str) -> Value {
    let path = file_of(name);
    json!({
        "name": name,
        "goal": format!("The part {name} is written down in the notes."),
        "task": format!("Look at the part {name} of this project, write what you find into {path}, one line for each thing, and touch no other file."),
        "acceptance": format!("{path} exists and names the part."),
        "effort": "low"
    })
}

impl Rig {
    /// A daemon with a project and `@boss` on Pragma. `phases`: task names, separated by spaces.
    async fn new(phases: &[&str], max_parallel: Option<u8>, holds: &[&str]) -> Rig {
        let dir = tempfile::Builder::new().prefix("mlcwr").tempdir().unwrap().keep().canonicalize().unwrap();
        for d in ["ctl", "proj"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        std::fs::write(dir.join("proj/README.md"), "# demo\n").unwrap();
        let phases: Vec<Vec<String>> = phases.iter().map(|p| p.split_whitespace().map(str::to_string).collect()).collect();
        let list: Vec<Value> =
            phases.iter().enumerate().map(|(i, p)| json!({"name": format!("part-{}", i + 1), "goal": "The parts of this phase are written down.", "tasks": p.iter().map(|t| task(t)).collect::<Vec<_>>()})).collect();
        let plan = json!({"name": "survey", "goal": "Every part of the project is surveyed.", "phases": list});
        std::fs::write(dir.join("ctl/plan"), plan.to_string()).unwrap();
        let mut rig = Rig { dir, child: None, client: None, phases, cat: None, boss: None, starts: 0 };
        for h in holds {
            rig.hold(h);
        }
        rig.start().await;
        // Who reviews is counted in the tests of the reviews.
        rig.ask(Request::SetSetting { key: tuning::settings::PRAGMA_REVIEW_ROUNDS.into(), value: json!(0) }).await;
        if let Some(n) = max_parallel {
            rig.ask(Request::SetSetting { key: tuning::settings::PRAGMA_MAX_PARALLEL.into(), value: json!(n) }).await;
        }
        let Response::Category(cat) = rig.ask(Request::CreateCategory { name: "demo".into(), root: rig.dir.join("proj") }).await else { panic!() };
        let spec = AgentSpec {
            name: "boss".into(),
            provider: ProviderId::Custom("mock".into()),
            model: "mock-vision".into(),
            system_prompt: None,
            permission_mode: PermissionMode::FullAuto,
            reasoning_effort: Some(PRAGMA.into()),
            tuning: Default::default(),
        };
        let Response::Agent(boss) = rig.ask(Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await else { panic!() };
        (rig.cat, rig.boss) = (Some(cat.id), Some(boss));
        rig
    }

    fn ctl(&self, name: &str) -> PathBuf { self.dir.join("ctl").join(name) }
    fn hold(&self, step: &str) { std::fs::write(self.ctl(&format!("hold-{step}")), "").unwrap(); }
    fn free(&self, step: &str) { let _ = std::fs::remove_file(self.ctl(&format!("hold-{step}"))); }

    fn client(&self) -> &Client { self.client.as_ref().expect("the daemon runs") }
    async fn ask(&self, req: Request) -> Response { self.client().call(req).await.unwrap_or_else(|e| panic!("{e}")) }
    fn boss(&self) -> &AgentInfo { self.boss.as_ref().unwrap() }

    /// How often the model was asked for `step`.
    fn calls(&self, step: &str) -> usize { std::fs::read_to_string(self.ctl("calls")).unwrap_or_default().lines().filter(|l| *l == step).count() }

    async fn start(&mut self) {
        for f in std::fs::read_dir(self.dir.join("ctl")).unwrap().flatten() {
            if f.file_name().to_string_lossy().starts_with("at-") {
                let _ = std::fs::remove_file(f.path());
            }
        }
        let log = std::fs::OpenOptions::new().create(true).append(true).open(self.dir.join("daemon.log")).unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "child_daemon", "--nocapture", "--test-threads=1"])
            .env(CHILD, &self.dir)
            .env("MLC_HOME", &self.dir)
            .stdin(Stdio::piped())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        self.child = Some(child);
        self.starts += 1;
        let socket = self.dir.join("h/mlcd.sock");
        let end = Instant::now() + WAIT;
        let client = loop {
            // The socket is there before the daemon answers on it.
            if let Ok(Ok(c)) = tokio::time::timeout(Duration::from_secs(5), Client::connect(&socket, "restart")).await {
                break c;
            }
            assert!(Instant::now() < end, "the daemon does not start: {}", std::fs::read_to_string(self.dir.join("daemon.log")).unwrap_or_default());
            tokio::time::sleep(TICK).await;
        };
        client.call(Request::Subscribe { category: None }).await.unwrap();
        self.client = Some(client);
    }

    async fn stop(&mut self, how: Stop) {
        let mut child = self.child.take().unwrap();
        match how {
            Clean => {
                let _ = self.client().call(Request::Shutdown).await;
            }
            Crash => child.kill().unwrap(),
        }
        self.client = None;
        let end = Instant::now() + WAIT;
        while child.try_wait().unwrap().is_none() {
            if Instant::now() > end {
                let _ = child.kill();
                panic!("the daemon does not stop");
            }
            tokio::time::sleep(TICK).await;
        }
    }

    async fn restart(&mut self, how: Stop) {
        self.stop(how).await;
        self.start().await;
    }

    /// Ask the orchestrator to start its workflow, and wait until it is stored.
    async fn go(&self) {
        self.ask(Request::SendMessage { room: self.boss().room, text: "Run the plan.".into() }).await;
        let end = Instant::now() + WAIT;
        while self.workflows().await.is_empty() {
            assert!(Instant::now() < end, "no workflow: {:#?}", self.talk().await);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// The model stands at `step`.
    async fn at(&self, step: &str) {
        let file = self.ctl(&format!("at-{step}"));
        self.until(&format!("the model to be asked for {step}"), async || file.exists()).await;
    }

    async fn until(&self, what: &str, mut ok: impl AsyncFnMut() -> bool) {
        let end = Instant::now() + WAIT;
        while !ok().await {
            if Instant::now() > end {
                panic!("timed out waiting for {what}\n{}", self.picture().await);
            }
            tokio::time::sleep(TICK).await;
        }
    }

    /// Everything a person would look at, for a failure.
    async fn picture(&self) -> String {
        let mut out = format!("model calls: {:?}\n", std::fs::read_to_string(self.ctl("calls")).unwrap_or_default().lines().collect::<Vec<_>>());
        for w in self.workflows().await {
            out.push_str(&format!("workflow {:?}, phase {}, waiting: {:?}\n", w.state, w.current_phase + 1, w.waiting));
            for t in w.phases.iter().flat_map(|p| &p.tasks) {
                out.push_str(&format!("  {}: {:?}\n", t.name, t.state));
            }
        }
        for a in self.agents().await {
            out.push_str(&format!("{} ({:?}) {}\n", a.spec.name, a.state, a.branch));
            for m in self.history(a.room).await {
                let who = if m.author == Author::Agent(a.id) { "it".to_string() } else { format!("{:?}", m.author).chars().take(12).collect() };
                out.push_str(&format!("    {who} [{:?}]: {}\n", m.status, m.text().chars().take(140).collect::<String>().replace('\n', " / ")));
            }
        }
        out
    }

    async fn workflows(&self) -> Vec<WorkflowStatus> {
        match self.ask(Request::ListWorkflows { category: None }).await {
            Response::Workflows(l) => l,
            other => panic!("{other:?}"),
        }
    }

    async fn workflow(&self) -> WorkflowStatus {
        let mut l = self.workflows().await;
        assert_eq!(l.len(), 1, "one plan, one workflow: {l:#?}");
        l.remove(0)
    }

    async fn task_state(&self, name: &str) -> TaskState { self.workflow().await.phases.iter().flat_map(|p| &p.tasks).find(|t| t.name == name).unwrap().state.clone() }

    async fn history(&self, room: Room) -> Vec<Message> {
        match self.ask(Request::History { room, before: None, limit: 200 }).await {
            Response::Messages(m) => m,
            other => panic!("{other:?}"),
        }
    }

    async fn talk(&self) -> Vec<Message> { self.history(self.boss().room).await }

    async fn reports(&self) -> Vec<String> {
        self.talk().await.iter().filter(|m| m.author == Author::System).map(|m| m.text()).filter(|t| t.starts_with("Workflow \"survey\"")).collect()
    }

    /// Times the orchestrator answered the report.
    async fn read(&self) -> usize { self.talk().await.iter().filter(|m| m.author == Author::Agent(self.boss().id) && m.text().contains("REPORT READ")).count() }

    async fn agents(&self) -> Vec<AgentInfo> {
        match self.ask(Request::ListAgents { category: self.cat }).await {
            Response::Agents(a) => a,
            other => panic!("{other:?}"),
        }
    }

    /// The agents that were started for tasks, by their task.
    async fn workers(&self) -> Vec<(String, AgentInfo)> {
        let mut all: Vec<_> = self.agents().await.into_iter().filter_map(|a| Some((a.meta.workflow.as_ref()?.task.clone(), a))).collect();
        all.sort_by(|a, b| a.0.cmp(&b.0));
        all
    }

    async fn file(&self, branch: &str, path: &str) -> Option<String> {
        let req = Request::ReadFile { category: self.cat.unwrap(), path: path.into(), branch: Some(branch.into()), max_bytes: None };
        match self.client().call(req).await {
            Ok(Response::FileContents(f)) => f.text,
            _ => None,
        }
    }

    async fn notes_on(&self, branch: &str) -> Vec<String> {
        match self.ask(Request::ListFiles { category: self.cat.unwrap(), branch: Some(branch.into()) }).await {
            Response::Files(f) => f.into_iter().map(|f| f.path).filter(|p| p.starts_with("notes/")).collect(),
            other => panic!("{other:?}"),
        }
    }

    async fn pending(&self) -> Vec<PendingMerge> {
        match self.ask(Request::PendingMerges { category: self.cat.unwrap() }).await {
            Response::PendingMerges(m) => m,
            other => panic!("{other:?}"),
        }
    }

    /// Branches and posts without an agent.
    async fn left_over(&self) -> Vec<String> {
        let (agents, category) = (self.agents().await, self.cat.unwrap());
        let Response::Branches(b) = self.ask(Request::Branches { category }).await else { panic!() };
        let mut left: Vec<String> = b.into_iter().map(|b| b.name).filter(|b| b.starts_with("agent/") && !agents.iter().any(|a| a.branch == *b)).collect();
        let Response::Channels(c) = self.ask(Request::ListChannels { category }).await else { panic!() };
        for forum in c.into_iter().filter(|c| c.kind == ChannelKind::Forum) {
            let Response::Threads(t) = self.ask(Request::ListThreads { forum: forum.id }).await else { panic!() };
            left.extend(t.into_iter().filter(|t| !agents.iter().any(|a| a.room.thread == Some(t.id))).map(|t| format!("post \"{}\"", t.title)));
        }
        left
    }

    async fn tool(&self, name: &str, input: Value) {
        match self.ask(Request::InvokeTool { agent: self.boss().id, name: name.into(), input }).await {
            Response::ToolOutput(o) => assert!(!o.is_error, "{name}: {o:?}"),
            other => panic!("{other:?}"),
        }
    }

    /// The workflow has ended, its report was read, and nobody works any more.
    async fn end(&self) {
        self.until("the workflow to end and its report to be read", async || {
            self.workflows().await.iter().all(|w| w.state.is_finished()) && self.read().await > 0
        })
        .await;
        self.until("the agents to be off", async || {
            self.workers().await.iter().all(|(_, a)| a.state == AgentState::Stopped) && !self.agents().await.iter().any(|a| a.state.lifecycle() == lifecycle::Lifecycle::Busy)
        })
        .await;
    }

    /// What has to be true of a workflow that did its work, whatever it went through.
    async fn check(&self) {
        let picture = self.picture().await;
        let w = self.workflow().await;
        let names: Vec<&String> = self.phases.iter().flatten().collect();
        assert_eq!((w.state, w.progress()), (WorkflowState::Done, (names.len(), names.len())), "every task is done\n{picture}");
        assert!(w.waiting.is_none() && self.pending().await.is_empty(), "nothing waits any more\n{picture}");

        // One agent for each task, and no agent that belongs to nothing.
        let workers = self.workers().await;
        let mut ran: Vec<&String> = workers.iter().map(|(t, _)| t).collect();
        let mut planned = names.clone();
        ran.sort();
        planned.sort();
        assert_eq!(ran, planned, "one agent for each task\n{picture}");
        let strays: Vec<String> = self
            .agents()
            .await
            .into_iter()
            .filter(|a| a.id != self.boss().id && a.meta.workflow.is_none() && !a.spec.name.eq_ignore_ascii_case("chordinator"))
            .map(|a| format!("{} ({:?}, {})", a.spec.name, a.state, a.branch))
            .collect();
        assert!(strays.is_empty(), "agents without a task were left behind: {strays:?}\n{picture}");
        let left = self.left_over().await;
        assert!(left.is_empty(), "nobody's: {left:?}\n{picture}");

        for (t, a) in &workers {
            assert_eq!(a.state, AgentState::Stopped, "@{t} is off\n{picture}");
            let room = self.history(a.room).await;
            let told = room.iter().filter(|m| m.author == Author::Agent(self.boss().id) && m.text().starts_with("Task from @boss")).count();
            let finished = room.iter().filter(|m| m.author == Author::Agent(a.id) && m.text().starts_with(FINISHED)).count();
            assert_eq!((told, finished), (1, 1), "@{t} got its task once and finished it once\n{picture}");
            // A crash may lose the last two seconds of a turn (`checkpoint_interval`), and a file that is there already is
            // refused once before it is written again.
            // Many more: it was started while mlcd stopped, and works on in a process where every tool call fails.
            let writes = self.calls(&format!("{t}.write"));
            assert!(writes <= 2 * self.starts, "@{t} asked its model {writes} times for the same step\n{picture}");
            // Its own work and that of the phases before it; maybe that of others which was merged when it started.
            let phase = self.phases.iter().position(|p| p.contains(t)).unwrap();
            let mut on: Vec<String> = self.phases[..phase].iter().flatten().map(|n| file_of(n)).chain([file_of(t)]).collect();
            on.sort();
            on.dedup();
            let has = self.notes_on(&a.branch).await;
            assert!(on.iter().all(|f| has.contains(f)) && has.iter().all(|f| names.iter().any(|n| file_of(n) == *f)), "{has:?}: the files on @{t}'s branch\n{picture}");
        }

        // All of it is on the orchestrator's branch and in its working copy.
        let clash = names.iter().rev().find(|n| n.starts_with("clash"));
        for n in &names {
            let want = match n.as_str() {
                "total" => format!("total of {}\n", self.phases[self.phases.len() - 2].join(",")),
                n if n.starts_with("clash") => format!("{}\n", clash.unwrap()),
                n => format!("{n}\n"),
            };
            let path = file_of(n);
            assert_eq!(self.file(&self.boss().branch, &path).await.as_deref(), Some(want.as_str()), "{path} on the orchestrator's branch\n{picture}");
            assert_eq!(std::fs::read_to_string(self.boss().workdir.join(&path)).ok().as_deref(), Some(want.as_str()), "{path} in the orchestrator's working copy\n{picture}");
        }

        let reports = self.reports().await;
        assert_eq!((reports.len(), self.read().await), (1, 1), "one report, read once: {reports:#?}\n{picture}");
        let n = names.len();
        assert!(reports[0].contains(&format!("is done: {n} of {n} tasks")) && !reports[0].contains("Not merged"), "{}", reports[0]);
        for n in &names {
            assert!(reports[0].lines().any(|l| l.starts_with(&format!("- {n} (@{n}")) && l.contains(&format!("Wrote {}", file_of(n)))), "the report names {n}: {}", reports[0]);
        }
        assert!(!self.talk().await.iter().any(|m| m.text().contains("your helper")), "a worker reported on its own\n{picture}");
        assert_eq!(self.calls("lost"), 0, "an agent was asked to go on without being told with what\n{picture}");
    }
}

/// Run the same case for several moments of the cut at once; every case is told, not only the first that fails.
async fn sweep<F: Future<Output = ()>>(moments: &[u64], case: impl Fn(u64) -> F + Copy + Send + 'static) {
    let run = move |ms: u64| tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap().block_on(case(ms));
    let all: Vec<_> = moments.iter().map(|ms| (*ms, {
        let ms = *ms;
        tokio::task::spawn_blocking(move || run(ms))
    })).collect();
    let mut bad = Vec::new();
    for (ms, t) in all {
        if let Err(e) = t.await {
            let why = e.into_panic();
            let why = why.downcast_ref::<String>().cloned().or_else(|| why.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default();
            bad.push(format!("── cut after {ms} ms ──\n{why}"));
        }
    }
    assert!(bad.is_empty(), "{} of {} moments go wrong:\n{}", bad.len(), moments.len(), bad.join("\n"));
}

fn sleep(ms: u64) -> tokio::time::Sleep { tokio::time::sleep(Duration::from_millis(ms)) }

// ───────────────────────────────── queued, running ─────────────────────────────────

/// Two of five tasks run, three are queued.
async fn queued(how: Stop) {
    let mut r = Rig::new(&["a b c d e", "total"], Some(2), &["a.write", "b.write"]).await;
    r.go().await;
    r.at("a.write").await;
    r.at("b.write").await;
    r.restart(how).await;
    // The two go on, and the restart did not start a third.
    r.at("a.write").await;
    r.at("b.write").await;
    assert_eq!(r.workers().await.len(), 2, "{}", r.picture().await);
    r.free("a.write");
    r.free("b.write");
    r.end().await;
    r.check().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_while_tasks_are_queued() { queued(Clean).await }

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_while_tasks_are_queued() { queued(Crash).await }

/// One worker thinks about its first step, one has written its file and not committed it, one is finished.
async fn running(how: Stop) {
    let mut r = Rig::new(&["a b c", "total"], None, &["a.write", "b.finish"]).await;
    r.go().await;
    r.at("a.write").await;
    r.at("b.finish").await;
    r.until("c to be done", async || matches!(r.task_state("c").await, TaskState::Done { .. })).await;
    r.restart(how).await;
    r.at("a.write").await;
    r.at("b.finish").await;
    assert!(matches!(r.task_state("c").await, TaskState::Done { .. }), "{}", r.picture().await);
    r.free("a.write");
    r.free("b.finish");
    r.end().await;
    r.check().await;
    assert_eq!(r.calls("c.write"), 1, "what was done is not done again");
    if how == Clean {
        assert_eq!(r.calls("b.write"), 1, "it goes on after the step it had done");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_while_workers_run() { running(Clean).await }

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_while_workers_run() { running(Crash).await }

/// A worker is not to blame for restarts: however many there are, its task goes on.
async fn again_and_again(how: Stop) {
    let mut r = Rig::new(&["a b"], None, &["a.write", "b.finish"]).await;
    r.go().await;
    for _ in 0..4 {
        r.at("a.write").await;
        r.at("b.finish").await;
        r.restart(how).await;
    }
    r.at("a.write").await;
    r.at("b.finish").await;
    r.free("a.write");
    r.free("b.finish");
    r.end().await;
    r.check().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn four_stops_in_a_row() { again_and_again(Clean).await }

#[tokio::test(flavor = "multi_thread")]
async fn four_crashes_in_a_row() { again_and_again(Crash).await }

/// The workers are being started: between an agent's start, its record and its task message, and in the first moments
/// of its turn. (A clean stop cancels that turn: this is mlcd's doing, not "stopped by the owner".)
async fn starting(how: Stop, moments: &[u64]) {
    sweep(moments, move |ms| async move {
        let mut r = Rig::new(&["a b c d", "total"], None, &[]).await;
        r.go().await;
        sleep(ms).await;
        r.restart(how).await;
        r.end().await;
        r.check().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_while_workers_are_started() { starting(Clean, &[0, 4, 8, 15, 25, 40, 60, 80]).await }

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_while_workers_are_started() { starting(Crash, &[0, 5, 10, 15, 20, 30, 40, 55, 70, 90]).await }

/// mlcd dies while it makes a worker: the agent is there, and what it is for is not written down yet. The next mlcd uses
/// it or removes it; it does not leave an agent behind that is online for nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_crash_in_the_middle_of_making_a_worker() {
    sweep(&[0, 0, 0, 1, 1, 2, 2, 3], |ms| async move {
        let mut r = Rig::new(&["a b"], None, &[]).await;
        let mut events = r.client().events();
        r.ask(Request::SendMessage { room: r.boss().room, text: "Run the plan.".into() }).await;
        loop {
            if let Event::AgentUpserted(i) = events.recv().await.unwrap()
                && i.spec.name == "a"
            {
                break;
            }
        }
        sleep(ms).await;
        r.restart(Crash).await;
        r.end().await;
        r.check().await;
    })
    .await;
}

/// mlcd dies between the branch and the post of a worker and its record: the next mlcd removes them ([`Rig::left_over`]).
#[tokio::test(flavor = "multi_thread")]
async fn a_crash_before_a_worker_is_stored_leaves_nothing() {
    sweep(&[0; 10], |_| async move {
        let mut r = Rig::new(&["a b c d"], None, &[]).await;
        let mut events = r.client().events();
        r.ask(Request::SendMessage { room: r.boss().room, text: "Run the plan.".into() }).await;
        while !matches!(events.recv().await.unwrap(), Event::ThreadUpserted(_)) {}
        r.restart(Crash).await;
        r.end().await;
        r.check().await;
    })
    .await;
}

/// More tasks than may run at once, three phases, and mlcd dies three times on the way.
#[tokio::test(flavor = "multi_thread")]
async fn a_big_swarm_through_three_crashes() {
    sweep(&[60, 140, 260], |ms| async move {
        let mut r = Rig::new(&["a b c d e f g h i j k l", "m n o p", "total"], None, &[]).await;
        r.go().await;
        for how in [Crash, Clean, Crash] {
            sleep(ms).await;
            r.restart(how).await;
        }
        r.end().await;
        r.check().await;
    })
    .await;
}

// ───────────────────────────────── the barrier and the merges ─────────────────────────────────

/// From the last finish on: the merges, then the next phase, or the end and the report.
async fn after_the_last_finish(how: Stop, phases: &'static [&'static str], moments: &[u64]) {
    sweep(moments, move |ms| async move {
        let mut r = Rig::new(phases, None, &["d.finish"]).await;
        r.go().await;
        r.at("d.finish").await;
        r.until("the others to be done", async || r.workflow().await.progress().0 == 3).await;
        let mut events = r.client().events();
        r.free("d.finish");
        loop {
            if let Event::MessageCreated(m) = events.recv().await.unwrap()
                && m.text().starts_with(FINISHED)
            {
                break;
            }
        }
        sleep(ms).await;
        r.restart(how).await;
        r.end().await;
        r.check().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_between_the_last_finish_and_the_next_phase() { after_the_last_finish(Clean, &["a b c d", "total"], &[0, 30, 60, 120]).await }

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_between_the_last_finish_and_the_next_phase() { after_the_last_finish(Crash, &["a b c d", "total"], &[0, 10, 25, 35, 45, 60, 80, 110]).await }

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_between_the_last_finish_and_the_report() { after_the_last_finish(Clean, &["a b c d"], &[0, 30, 60, 90]).await }

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_between_the_last_finish_and_the_report() { after_the_last_finish(Crash, &["a b c d"], &[0, 10, 25, 35, 45, 55, 65, 80, 100, 130]).await }

/// Two workers wrote the same file: the second merge waits for a decision.
async fn clashed(how: Stop) -> Rig {
    let mut r = Rig::new(&["clash-a clash-b", "total"], None, &[]).await;
    r.go().await;
    r.until("the merge to wait", async || r.workflow().await.waiting.is_some_and(|w| w.merge.is_some())).await;
    let before = r.pending().await;
    assert_eq!((before.len(), before[0].into.as_str()), (1, r.boss().branch.as_str()), "{before:#?}");
    r.restart(how).await;
    r
}

async fn decide(r: &Rig) {
    let m = r.pending().await;
    assert_eq!(m.len(), 1, "one merge waits: {m:#?}\n{}", r.picture().await);
    // Whoever reported first was merged first: the one that waits is the other.
    let theirs = r.file(m[0].from.as_deref().unwrap(), "notes/shared.md").await;
    let first = if theirs.as_deref() == Some("clash-a\n") { "clash-b\n" } else { "clash-a\n" };
    assert_eq!(r.file(&r.boss().branch, "notes/shared.md").await.as_deref(), Some(first), "nothing moved without a decision");
    r.tool("resolve_conflict", json!({"merge": m[0].id, "path": "notes/shared.md", "pick": if first == "clash-a\n" { "incoming" } else { "target" }, "why": "the second one is complete"})).await;
    r.tool("finish_merge", json!({"merge": m[0].id})).await;
}

async fn merge_waits(how: Stop) {
    let r = clashed(how).await;
    r.until("the workflow to say again what it waits for", async || r.workflow().await.waiting.is_some_and(|w| w.merge.is_some())).await;
    // It is asked for the decision again: what it was told before the restart it does not know any more.
    r.until("the orchestrator to be asked again", async || r.talk().await.iter().filter(|m| m.author == Author::System && m.text().contains("resolve_conflict")).count() >= 2).await;
    decide(&r).await;
    r.end().await;
    r.check().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_while_a_merge_waits() { merge_waits(Clean).await }

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_while_a_merge_waits() { merge_waits(Crash).await }

/// The decision was made and the merge landed, and mlcd was gone before the workflow saw it.
#[tokio::test(flavor = "multi_thread")]
async fn a_crash_just_after_the_waiting_merge_was_finished() {
    sweep(&[0, 10, 30, 60], |ms| async move {
        let mut r = clashed(Crash).await;
        decide(&r).await;
        sleep(ms).await;
        r.restart(Crash).await;
        r.end().await;
        r.check().await;
    })
    .await;
}

// ───────────────────────────────── the report ─────────────────────────────────

/// The orchestrator reads the report when mlcd goes away: it reads it again.
async fn while_it_is_read(how: Stop) {
    let mut r = Rig::new(&["a b"], None, &["boss.report"]).await;
    r.go().await;
    r.at("boss.report").await;
    r.restart(how).await;
    r.free("boss.report");
    r.end().await;
    r.check().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_while_the_report_is_read() { while_it_is_read(Clean).await }

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_while_the_report_is_read() { while_it_is_read(Crash).await }

/// The orchestrator is busy with something else when the report comes, and mlcd goes away before it gets to it.
async fn while_it_is_queued(how: Stop) {
    let mut r = Rig::new(&["a b"], None, &["a.finish", "boss.chat"]).await;
    r.go().await;
    r.at("a.finish").await;
    r.until("the orchestrator's turn to end", async || r.talk().await.iter().any(|m| m.text().contains("The workflow runs") && m.status == MessageStatus::Complete)).await;
    r.ask(Request::SendMessage { room: r.boss().room, text: "Some small talk.".into() }).await;
    r.at("boss.chat").await;
    r.free("a.finish");
    r.until("the report", async || r.reports().await.len() == 1).await;
    r.restart(how).await;
    r.free("boss.chat");
    r.end().await;
    r.check().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_while_the_report_is_queued_behind_a_turn() { while_it_is_queued(Clean).await }

#[tokio::test(flavor = "multi_thread")]
async fn a_crash_while_the_report_is_queued_behind_a_turn() { while_it_is_queued(Crash).await }

/// The orchestrator was turned off meanwhile: the restart leaves it off, the report brings it back.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_with_the_orchestrator_turned_off() {
    let mut r = Rig::new(&["a b", "total"], None, &["a.write"]).await;
    r.go().await;
    r.at("a.write").await;
    r.ask(Request::AgentOff { agent: AgentRef::Id { id: r.boss().id }, confirm_busy: true }).await;
    r.restart(Clean).await;
    r.at("a.write").await;
    assert!(r.agents().await.iter().any(|a| a.id == r.boss().id && a.state == AgentState::Stopped));
    r.free("a.write");
    r.end().await;
    r.check().await;
}

// ───────────────────────────────── cancelled, updated ─────────────────────────────────

/// Cancelled, and mlcd is gone before the workers are off: it is still cancelled afterwards, and says so once.
#[tokio::test(flavor = "multi_thread")]
async fn a_crash_just_after_a_cancel() {
    sweep(&[0, 5, 15, 40], |ms| async move {
        let mut r = Rig::new(&["a b c", "total"], Some(2), &["a.write", "b.write"]).await;
        r.go().await;
        r.at("a.write").await;
        r.at("b.write").await;
        let id = r.workflow().await.id;
        r.ask(Request::CancelWorkflow { id }).await;
        sleep(ms).await;
        r.restart(Crash).await;
        r.free("a.write");
        r.free("b.write");
        r.end().await;
        let (w, picture) = (r.workflow().await, r.picture().await);
        assert_eq!(w.state, WorkflowState::Cancelled, "{picture}");
        let states: Vec<TaskState> = w.phases.iter().flat_map(|p| &p.tasks).map(|t| t.state.clone()).collect();
        assert_eq!(states, [TaskState::Cancelled, TaskState::Cancelled, TaskState::Cancelled, TaskState::Skipped], "{picture}");
        assert_eq!(r.workers().await.len(), 2, "nothing more is started\n{picture}");
        assert!(r.notes_on(&r.boss().branch).await.is_empty(), "nothing is merged\n{picture}");
        let reports = r.reports().await;
        assert!(reports.len() == 1 && reports[0].contains("was cancelled by the owner"), "{reports:#?}");
        assert_eq!(r.read().await, 1, "{picture}");
    })
    .await;
}

/// The update's way to stop: no new turns, the running ones may end, then a stop. A worker finishes in that time.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_for_an_update_while_the_last_worker_finishes() {
    let mut r = Rig::new(&["a b", "total"], None, &["a.finish"]).await;
    r.go().await;
    r.at("a.finish").await;
    r.until("b to be done", async || matches!(r.task_state("b").await, TaskState::Done { .. })).await;
    let Response::Quiesced { .. } = r.ask(Request::Quiesce { deadline_ms: 100 }).await else { panic!() };
    r.free("a.finish");
    // Its report is judged by the next mlcd.
    r.until("a to report", async || {
        let (_, a) = r.workers().await.into_iter().find(|(t, _)| t == "a").unwrap();
        r.history(a.room).await.iter().any(|m| m.text().starts_with(FINISHED))
    })
    .await;
    r.restart(Clean).await;
    r.end().await;
    r.check().await;
}

/// Ended while no turn may start: the report is posted, waits, and is handed over by the next mlcd, also when the
/// orchestrator has a turn of its own to go on with.
#[tokio::test(flavor = "multi_thread")]
async fn a_report_that_waited_for_an_update_is_read_after_it() {
    sweep(&[0, 1], |busy| async move {
        let mut r = Rig::new(&["a b"], None, &["a.write", "b.write", "boss.chat"]).await;
        r.go().await;
        r.at("a.write").await;
        r.until("the orchestrator's turn to end", async || r.talk().await.iter().any(|m| m.text().contains("The workflow runs") && m.status == MessageStatus::Complete)).await;
        if busy == 1 {
            r.ask(Request::SendMessage { room: r.boss().room, text: "Some small talk.".into() }).await;
            r.at("boss.chat").await;
        }
        let Response::Quiesced { .. } = r.ask(Request::Quiesce { deadline_ms: 50 }).await else { panic!() };
        let id = r.workflow().await.id;
        r.ask(Request::CancelWorkflow { id }).await;
        r.until("the report to be shown", async || r.reports().await.len() == 1).await;
        assert_eq!(r.calls("boss.report"), 0, "no turn starts now");
        r.free("boss.chat");
        r.restart(Clean).await;
        r.end().await;
        let picture = r.picture().await;
        assert_eq!((r.reports().await.len(), r.read().await), (1, 1), "{picture}");
    })
    .await;
}

/// The data dir of a finished workflow is started once more: nothing happens.
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_workflow_stays_finished() {
    let mut r = Rig::new(&["a b", "total"], None, &[]).await;
    r.go().await;
    r.end().await;
    r.check().await;
    let calls = std::fs::read_to_string(r.ctl("calls")).unwrap();
    for how in [Clean, Crash] {
        r.restart(how).await;
        // Longer than an agent that is idle is waited for (3 s).
        sleep(3_500).await;
        r.check().await;
        assert_eq!(std::fs::read_to_string(r.ctl("calls")).unwrap(), calls, "no model is asked anything");
    }
}
