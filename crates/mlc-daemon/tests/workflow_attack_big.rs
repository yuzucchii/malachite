//! A swarm of 150 workers, 64 at once, on a daemon in a process of its own: lists, a list made from reports, chains,
//! a barrier, conflicts, red checks, crashes, limits and missing reports by a seed, a Mac that runs out of memory for a
//! while, and a daemon that is killed in the middle. Judged like its owner would: exactly the right files, no agent and no
//! model call for nothing, one report, and nothing said on the way that is not so.
//!
//! The smaller tests are single moments of that, every time.
//!
//! `MLC_SEED=<n>` plays another run, `MLC_KEEP=1` keeps the data dir of one that failed. The numbers (time, memory, events)
//! are printed: `cargo test -p mlc-daemon --test workflow_attack_big -- --nocapture`.

use futures::StreamExt;
use futures::stream::BoxStream;
use mlc_client::Client;
use mlc_daemon::mac::{Mac, MemoryNow};
use mlc_daemon::{Daemon, DaemonConfig};
use mlc_llm::{Backend, ChatBackend, ChatEvent, ChatRequest, Content, LlmError, LlmResult, Role, StopReason};
use mlc_protocol::*;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod workflow_swarm;

const CHILD: &str = "MLC_WORKFLOW_ATTACK_DIR";
const SEED: &str = "MLC_SEED";
const WAIT: Duration = Duration::from_secs(300);

const SCANS: usize = 10;
const PER_SCAN: usize = 8;
const GROUPS: usize = 10;
const MEMBERS: usize = 3;
const CHAIN: usize = 10;
const WIRES: usize = 19;
const ALL: usize = SCANS + SCANS * PER_SCAN + GROUPS * MEMBERS + CHAIN + WIRES + 1;

fn seed() -> u64 { std::env::var(SEED).ok().and_then(|s| s.parse().ok()).unwrap_or(7) }

/// A number that is always the same for these words and this seed.
fn dice(words: &str) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64 ^ seed().wrapping_mul(0x9e37_79b9_7f4a_7c15);
    for b in words.bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    h ^= h >> 32;
    h.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 20
}

// ───────────────────────────────── what goes wrong, by the seed ─────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Trouble {
    Nothing,
    /// Its turn ends with an error at this step; the same agent comes back.
    Crash(usize),
    /// That happens twice: a second agent goes on from its work.
    CrashTwice(usize),
    /// The provider asks for a second of patience.
    Rate,
    /// It says that it is done and does not call finish_task.
    NoReport,
    /// Its first result is wrong, and its check says so.
    Red,
}

/// Steps of a worker before it reports.
fn trouble_of(task: &str) -> Trouble {
    let part = task.starts_with("part-");
    match dice(task) % 100 {
        0..10 => Trouble::Crash((dice(task) / 100 % 2) as usize),
        10..14 => Trouble::CrashTwice((dice(task) / 100 % 2) as usize),
        14..24 => Trouble::Rate,
        24..30 => Trouble::NoReport,
        30..42 if part => Trouble::Red,
        _ => Trouble::Nothing,
    }
}

// ───────────────────────────────── the daemon's process ─────────────────────────────────

/// Not a test of its own: the daemon the tests below start and kill. Without [`CHILD`] it does nothing.
#[test]
fn child_daemon() {
    let Some(dir) = std::env::var_os(CHILD).map(PathBuf::from) else { return };
    // Its end: the test's end of this pipe is gone, so the test is.
    std::thread::spawn(|| {
        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
        std::process::exit(3);
    });
    tokio::runtime::Builder::new_multi_thread().worker_threads(8).enable_all().build().unwrap().block_on(async {
        let ms = Duration::from_millis;
        let mut cfg = DaemonConfig::with_data_dir(dir.join("h"));
        cfg.extra_backends = vec![Backend::Chat(Arc::new(Team { ctl: dir.join("ctl") }))];
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.mac = Arc::new(FakeMac(dir.join("ctl/free-gb")));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.chordinator = false;
        cfg.claude_binary = Some(dir.join("no-claude-here"));
        cfg.swarm.ramp = ms(100);
        cfg.swarm.limited = ms(500);
        cfg.swarm.settling = ms(500);
        cfg.swarm.apart = ms(20);
        cfg.swarm.crashed = ms(200);
        cfg.swarm.gather = ms(300);
        cfg.swarm.not_merged = [ms(200), ms(400)];
        cfg.swarm.owner_turn = ms(500);
        Daemon::start(cfg).await.expect("daemon starts").wait().await;
    });
}

/// A Mac with as much free memory as the file says.
struct FakeMac(PathBuf);

impl Mac for FakeMac {
    fn memory(&self) -> Option<MemoryNow> { Some(MemoryNow { pressed: false, free: std::fs::read_to_string(&self.0).ok()?.trim().parse::<u64>().ok()? << 30 }) }
    fn disk_free(&self, _: &Path) -> Option<u64> { Some(500 << 30) }
    fn cores(&self) -> usize { 16 }
    fn ram(&self) -> u64 { 64 << 30 }
}

/// Plays every agent from the conversation it is shown, like a real model: after a restart it knows what mlcd shows it
/// again and nothing else. Every request is a line of `calls`: agent's task, stage, step, how it ended.
struct Team {
    ctl: PathBuf,
}

fn between<'a>(s: &'a str, a: &str, b: &str) -> Option<&'a str> {
    let rest = &s[s.find(a)? + a.len()..];
    Some(&rest[..rest.find(b)?])
}

/// The lines of a shared file named in this text.
fn lines_in(text: &str) -> BTreeSet<String> {
    text.match_indices("line of ").map(|(i, w)| text[i + w.len()..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-').collect::<String>()).filter(|m| m.contains("-m")).collect()
}

/// Letters in the name of an item (`item-00`).
const ITEM: usize = 7;

/// How often fresh agents find a flaw in the work on this item.
fn flaws_of(item: &str) -> usize { [2, 1, 1, 1, 0, 0, 0, 0, 0, 0][(dice(&format!("flaws of {item}")) % 10) as usize] }

/// `F3, F4` in this text.
fn ids_in(text: &str) -> Vec<String> { text.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| w.strip_prefix('F').is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))).map(str::to_string).collect() }

/// What a task works on: the words after `JOB` in its text.
fn job(brief: &str) -> Option<(&str, &str)> { between(brief, "JOB ", ";")?.split_once(' ') }

/// Its shell command.
fn work(kind: &str, arg: &str) -> String {
    match kind {
        "item" => format!("mkdir -p items && echo '{} {arg}' > items/{arg}.txt", if flaws_of(arg) > 0 { "flaw in" } else { "good" }),
        "part" => format!("mkdir -p out && echo 'part {arg}' > out/{arg}.txt"),
        "join" => {
            let g = arg.split('-').next().unwrap();
            // Only what it needs may be missing: all the parts are there.
            format!("mkdir -p shared && (grep -qx 'line of {arg}' shared/{g}.txt 2>/dev/null || echo 'line of {arg}' >> shared/{g}.txt) && mkdir -p seen && ls out | wc -l | tr -d ' ' > seen/{arg}.txt")
        }
        "chain" => {
            let n: usize = arg.parse().unwrap();
            let before = if n > 1 { format!("cat chain/{:02}.txt && ", n - 1) } else { String::new() };
            format!("mkdir -p chain && ({before}echo 'link {n}') > chain/{n:02}.txt")
        }
        "wire" => format!("mkdir -p wire && (ls out | wc -l; cat shared/*.txt | wc -l; cat chain/{CHAIN:02}.txt | wc -l) | tr -d ' ' > wire/{arg}.txt"),
        "total" => "cat wire/*.txt | wc -l | tr -d ' ' > total.txt".into(),
        _ => "ls".into(),
    }
}

enum Answer {
    Call(&'static str, Value),
    Say(String),
    Fail(LlmError),
}

impl Team {
    /// True `n` times in all, also after a restart.
    fn first(&self, what: &str, n: usize) -> bool { (0..n).any(|i| std::fs::OpenOptions::new().write(true).create_new(true).open(self.ctl.join(format!("done-{what}-{i}"))).is_ok()) }

    /// (who, stage, step, what it does)
    fn answer(&self, req: &ChatRequest) -> (String, String, usize, Answer) {
        let text = |t: &mlc_llm::Turn| -> String { t.content.iter().filter_map(|c| if let Content::Text { text } = c { Some(text.as_str()) } else { None }).collect::<Vec<_>>().join("\n") };
        let is_message = |t: &mlc_llm::Turn| t.role == Role::User && !t.content.iter().any(|c| matches!(c, Content::ToolResult { .. }));
        let messages: Vec<(usize, String)> = req.turns.iter().enumerate().filter(|(_, t)| is_message(t)).map(|(i, t)| (i, text(t))).collect();
        // What it is about now: the newest of these messages. Others only say that it goes on.
        let find = |words: &str| messages.iter().rev().find(|(_, m)| m.contains(words)).map(|(i, m)| (*i, m.clone()));
        let results = |from: usize| -> Vec<(String, String, bool)> {
            let mut names: HashMap<&str, &str> = HashMap::new();
            let mut out = Vec::new();
            for c in req.turns[from..].iter().flat_map(|t| &t.content) {
                match c {
                    Content::ToolCall { call_id, name, .. } => drop(names.insert(call_id, name)),
                    Content::ToolResult { call_id, output, is_error, .. } => out.push((names.get(call_id.as_str()).unwrap_or(&"?").to_string(), output.clone(), *is_error)),
                    _ => {}
                }
            }
            out
        };
        let combine = |at: usize, message: &str, last: Answer| -> (usize, Answer) {
            let id = between(message, "(merge `", "`").unwrap_or("?").to_string();
            let done = results(at);
            let n = |tool: &str| done.iter().filter(|(t, ..)| t == tool).count();
            let all: BTreeSet<String> = done.iter().filter(|(t, ..)| t == "show_version").flat_map(|(_, o, _)| lines_in(o)).collect();
            let path = done.iter().find(|(t, ..)| t == "merge_conflicts").and_then(|(_, o, _)| o.split_whitespace().find(|w| w.starts_with("shared/"))).unwrap_or("shared/none.txt").to_string();
            let lines: String = all.iter().map(|m| format!("line of {m}\\n")).collect();
            let version = |v: &str| Answer::Call("show_version", json!({"merge": id, "path": path, "version": v}));
            match (n("merge_conflicts"), n("show_version"), n("bash"), n("resolve_conflict"), n("finish_merge")) {
                (0, ..) => (0, Answer::Call("merge_conflicts", json!({"merge": id}))),
                (_, 0, ..) => (1, version("target")),
                (_, 1, ..) => (2, version("incoming")),
                (_, _, 0, ..) => (3, Answer::Call("bash", json!({"command": format!("printf '{lines}' > {path}")}))),
                (_, _, _, 0, _) => (4, Answer::Call("resolve_conflict", json!({"merge": id, "path": path, "pick": "combined", "why": "every line stays"}))),
                (_, _, _, _, 0) => (5, Answer::Call("finish_merge", json!({"merge": id}))),
                _ => (6, last),
            }
        };

        let Some((at, brief)) = messages.iter().find(|(_, m)| m.contains("Task from @boss (workflow")).cloned() else {
            // The orchestrator.
            let (at, last) = messages.last().cloned().unwrap_or_default();
            if let Some((at, m)) = find("waits for a decision on").filter(|(i, _)| *i == at) {
                let (step, a) = combine(at, &m, Answer::Say("Combined.".into()));
                return ("boss".into(), "merge".into(), step, a);
            }
            if last.contains("needs you:") {
                let step = results(at).len();
                let tasks: Vec<&str> = last.split("To decide:").nth(1).unwrap_or("").split("\n\n").next().unwrap_or("").lines().filter_map(|l| l.strip_prefix("- ")?.split([' ', ':']).next()).collect();
                let _ = std::fs::write(self.ctl.join(format!("ask-{}", now_ms())), &last);
                let list: Vec<Value> = tasks.iter().map(|t| json!({"task": t, "do": "retry", "note": "It was the machine and not you: do it again."})).collect();
                return ("boss".into(), "ask".into(), step, if step == 0 && !list.is_empty() { Answer::Call("steer_workflow", json!({"decide": list})) } else { Answer::Say("Decided.".into()) });
            }
            let stage = if last.contains("Workflow \"big\" (") { "report" } else { "other" };
            return ("boss".into(), stage.into(), 0, Answer::Say(if stage == "report" { "REPORT READ".into() } else { "Noted.".into() }));
        };
        let task = between(&brief, "task \"", "\"").unwrap().to_string();
        if let Some(item) = task.strip_prefix("check-") {
            // Looks at the work of one item, and believes nothing but the file.
            let (item, step) = (item[..ITEM].to_string(), results(at).len());
            if matches!(trouble_of(&task), Trouble::Crash(k) | Trouble::CrashTwice(k) if k == step) && self.first(&task, 1) {
                return (task.clone(), "look".into(), step, Answer::Fail(LlmError::Other(format!("the model of {task} lost its thread"))));
            }
            if step == 0 {
                return (task, "look".into(), step, Answer::Call("bash", json!({"command": format!("cat items/{item}.txt")})));
            }
            let flaw = results(at)[0].1.contains("flaw");
            let given: BTreeSet<String> = brief.split("## Raised before").nth(1).and_then(|r| r.split("\n## ").next()).map(ids_in).unwrap_or_default().into_iter().collect();
            let status = if flaw { "open" } else { "fixed" };
            let answers: Vec<Value> = given.iter().map(|i| json!({"id": i, "status": status, "evidence": format!("I read items/{item}.txt again and saw this.")})).collect();
            let new = json!({"title": format!("{item} has a flaw"), "where": format!("items/{item}.txt:1"), "evidence": format!("`cat items/{item}.txt` prints the word flaw"), "severity": "blocker"});
            let findings: Vec<Value> = (flaw && given.is_empty()).then_some(new).into_iter().collect();
            let mut args = json!({"summary": "Read the file.", "findings": findings});
            if !answers.is_empty() {
                args["answers"] = json!(answers);
            }
            return (task, "look".into(), step, Answer::Call("finish_task", args));
        }
        let Some((kind, arg)) = job(&brief) else {
            // Whoever looks finds nothing.
            let step = results(at).len();
            return (task, "look".into(), step, if step == 0 { Answer::Call("bash", json!({"command": "ls"})) } else { Answer::Call("finish_task", json!({"summary": "Looked at it.", "findings": []})) });
        };
        let finish = || {
            let mut a = json!({"summary": format!("Did {kind} {arg}.")});
            if kind == "scan" {
                let n: usize = arg.parse().unwrap();
                // The last one was also seen by the scan before.
                a["items"] = (0..PER_SCAN).map(|i| format!("p{n}{i}")).chain([format!("p{}{}", (n + 1) % SCANS, 0)]).collect();
            }
            Answer::Call("finish_task", a)
        };
        if let Some((at, m)) = find("others were merged first") {
            let (step, a) = combine(at, &m, finish());
            return (task, format!("combine-{at}"), step, a);
        }
        if let Some((at, m)) = find("tried to prove your work") {
            // Who has two flaws says that it repaired both, and did not.
            let round = messages.iter().filter(|(_, m)| m.contains("tried to prove your work")).count();
            let step = results(at).len();
            let word = if round < flaws_of(&task) { "still a flaw in" } else { "good" };
            let answers: Vec<Value> = between(&m, "`answers` for each of ", ". An agent").map(ids_in).unwrap_or_default().iter().map(|i| json!({"id": i, "status": "fixed", "evidence": "I wrote the file again and read it."})).collect();
            let a = if step == 0 { Answer::Call("bash", json!({"command": format!("echo '{word} {task}' > items/{task}.txt")})) } else { Answer::Call("finish_task", json!({"summary": "Repaired it.", "answers": answers})) };
            return (task, format!("proof{round}"), step, a);
        }
        let trouble = trouble_of(&task);
        if let Some((at, _)) = find("fails in your working copy") {
            let step = results(at).len();
            return (task, format!("repair-{at}"), step, if step == 0 { Answer::Call("bash", json!({"command": work(kind, arg)})) } else { finish() });
        }
        let step = results(at).len();
        let fail = || Answer::Fail(LlmError::Other(format!("the model of {task} lost its thread")));
        let a = match trouble {
            Trouble::Crash(k) if k == step && self.first(&task, 1) => fail(),
            Trouble::CrashTwice(k) if k == step && self.first(&task, 2) => fail(),
            Trouble::Rate if self.first(&task, 1) => Answer::Fail(LlmError::RateLimited { message: "slow down".into(), retry_after_ms: Some(1000) }),
            Trouble::NoReport if step == 1 && self.first(&task, 1) => Answer::Say("That is it, I think.".into()),
            Trouble::Red if step == 0 => Answer::Call("bash", json!({"command": format!("mkdir -p out && echo wrong > out/{arg}.txt")})),
            _ if step == 0 => Answer::Call("bash", json!({"command": work(kind, arg)})),
            _ => finish(),
        };
        (task, "work".into(), step, a)
    }
}

#[async_trait::async_trait]
impl ChatBackend for Team {
    fn provider(&self) -> ProviderId { ProviderId::Custom("mock".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(mlc_llm::mock::mock_models(&self.provider())) }
    async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
        let (who, stage, step, answer) = self.answer(&req);
        let how = match &answer {
            Answer::Fail(LlmError::RateLimited { .. }) => "limit",
            Answer::Fail(_) => "crash",
            _ => "ok",
        };
        std::fs::OpenOptions::new().append(true).create(true).open(self.ctl.join("calls")).unwrap().write_all(format!("{who} {stage} {step} {how}\n").as_bytes()).unwrap();
        // The parts take longer: all the places are taken then.
        let base = if who.starts_with("part-") { 1_500 } else { 200 };
        tokio::time::sleep(Duration::from_millis(base + dice(&format!("{who} {stage} {step}")) % 800)).await;
        let events = match answer {
            Answer::Fail(e) => return Err(e),
            Answer::Say(text) => vec![ChatEvent::TextDelta { text }, ChatEvent::Done { stop: StopReason::EndTurn }],
            Answer::Call(name, args) => vec![ChatEvent::ToolCall { call_id: format!("c-{}", MessageId::new().0), name: name.into(), arguments: args.to_string() }, ChatEvent::Done { stop: StopReason::ToolUse }],
        };
        Ok(futures::stream::iter(events.into_iter().map(Ok)).boxed())
    }
}

// ───────────────────────────────── the plan ─────────────────────────────────

fn task(name: &str, job: &str, more: Value) -> Value {
    let mut t = json!({
        "name": name,
        "goal": format!("The work called {job} is finished and in the project."),
        "task": format!("JOB {job}; Do this one piece of work exactly as it is named here, and touch no file that belongs to another piece."),
        "acceptance": "The file that belongs to this piece of work exists and holds what was asked for.",
        "effort": "low"
    });
    t.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    t
}

fn plan() -> WorkflowSpec {
    let mut first = vec![task("scan", "scan {item}", json!({"each": (0..SCANS).map(|i| i.to_string()).collect::<Vec<_>>(), "writes": []}))];
    first.extend((1..=CHAIN).map(|n| task(&format!("chain-{n:02}"), &format!("chain {n}"), json!({"needs": if n == 1 { vec![] } else { vec![format!("chain-{:02}", n - 1)] }, "check": format!("grep -qx 'link {n}' chain/{n:02}.txt")}))));
    let members: Vec<String> = (0..GROUPS).flat_map(|g| (0..MEMBERS).map(move |m| format!("g{g}-m{m}"))).collect();
    let second = vec![
        task("part", "part {item}", json!({"each_from": "scan", "needs": ["scan"], "writes": ["out/{item}.txt"], "check": "grep -q part out/{item}.txt"})),
        task("join", "join {item}", json!({"each": members, "needs": ["part"]})),
    ];
    let wires: Vec<String> = (0..WIRES).map(|i| format!("w{i:02}")).collect();
    let third = vec![task("wire", "wire {item}", json!({"each": wires, "needs": ["join", format!("chain-{CHAIN:02}")]})), task("total", "total all", json!({"needs": ["wire"]}))];
    let phase = |name: &str, tasks: Vec<Value>| json!({"name": name, "goal": "Every piece of work of this phase is finished.", "tasks": tasks});
    serde_json::from_value(json!({"name": "big", "goal": "Every piece of work is finished and in the project.", "on_failure": "ask", "phases": [phase("survey", first), phase("build", second), phase("connect", third)]})).unwrap()
}

/// Every file of the finished project.
fn wanted() -> BTreeMap<String, String> {
    let parts = SCANS * PER_SCAN;
    let mut all = BTreeMap::from([("README.md".to_string(), "# demo\n".to_string()), ("total.txt".into(), format!("{}\n", 3 * WIRES))]);
    for n in 0..SCANS {
        all.extend((0..PER_SCAN).map(|i| (format!("out/p{n}{i}.txt"), format!("part p{n}{i}\n"))));
    }
    for g in 0..GROUPS {
        all.insert(format!("shared/g{g}.txt"), (0..MEMBERS).map(|m| format!("line of g{g}-m{m}\n")).collect());
        all.extend((0..MEMBERS).map(|m| (format!("seen/g{g}-m{m}.txt"), format!("{parts}\n"))));
    }
    all.extend((1..=CHAIN).map(|n| (format!("chain/{n:02}.txt"), (1..=n).map(|i| format!("link {i}\n")).collect())));
    all.extend((0..WIRES).map(|i| (format!("wire/w{i:02}.txt"), format!("{parts}\n{}\n{CHAIN}\n", GROUPS * MEMBERS))));
    all
}

// ───────────────────────────────── the rig ─────────────────────────────────

/// How long the number in `pace` may be an old one.
const STALE: Duration = Duration::from_secs(2);

/// What a client saw of the workflow.
#[derive(Default, Debug)]
struct Seen {
    events: usize,
    bytes: usize,
    biggest: usize,
    lagged: u64,
    /// The most agents that worked at their tasks at once.
    peak: usize,
    paces: BTreeMap<String, usize>,
    /// Since when the number in `pace` is not the number of agents at work.
    off: Option<Instant>,
    waits: BTreeSet<String>,
    /// Statuses that contradict themselves or the one before.
    wrong: BTreeSet<String>,
    done: BTreeSet<String>,
    /// Agents of the workflow in a turn, by their own states, and the most there were.
    busy: BTreeSet<AgentId>,
    busy_peak: usize,
}

/// Agents that have a place: they work, or combine their work with what was merged before.
fn working(w: &WorkflowStatus) -> usize {
    let combines = |t: &TaskStatus| t.step == TaskStep::Merge && t.note.as_deref().is_some_and(|n| n.starts_with("combines"));
    w.tasks().filter(|t| t.state == TaskState::Running && !t.queued && (t.step == TaskStep::Work || combines(t))).count()
}

impl Seen {
    fn agent(&mut self, a: &AgentInfo) {
        if a.meta.workflow.is_some() && a.state.lifecycle() == lifecycle::Lifecycle::Busy {
            self.busy.insert(a.id);
        } else {
            self.busy.remove(&a.id);
        }
        self.busy_peak = self.busy_peak.max(self.busy.len());
    }

    fn look(&mut self, w: &WorkflowStatus) {
        let size = serde_json::to_vec(&Event::WorkflowChanged(w.clone())).unwrap().len();
        (self.events, self.bytes, self.biggest) = (self.events + 1, self.bytes + size, self.biggest.max(size));
        let n = working(w);
        self.peak = self.peak.max(n);
        if w.pace.is_none() {
            self.off = None;
        }
        if let Some(p) = &w.pace {
            let (count, why) = p.split_once(": ").unwrap_or((p, ""));
            *self.paces.entry(why.into()).or_default() += 1;
            let said: usize = count.split(' ').next().unwrap().parse().unwrap_or(999);
            // Several start or report between two events.
            if said.abs_diff(n) <= 4 {
                self.off = None;
            } else if self.off.get_or_insert_with(Instant::now).elapsed() > STALE {
                self.wrong.insert(format!("for more than {STALE:?} pace says {said}, {n} work: {p}"));
            }
            if w.tasks().all(|t| t.state != TaskState::Waiting && !t.queued) {
                self.wrong.insert(format!("nobody waits for a place, but: {p}"));
            }
        }
        self.waits.extend(w.waiting.as_ref().map(|x| x.text.clone()));
        for t in w.tasks() {
            if t.is_done() {
                self.done.insert(t.name.clone());
                if t.finished_ms.is_none() || t.started_ms > t.finished_ms {
                    self.wrong.insert(format!("{} is done, its times: {:?} to {:?}", t.name, t.started_ms, t.finished_ms));
                }
            } else if self.done.contains(&t.name) {
                self.wrong.insert(format!("{} was done and is {:?} now", t.name, t.state));
            }
            if matches!(t.state, TaskState::Failed { .. } | TaskState::Skipped | TaskState::Cancelled) {
                self.wrong.insert(format!("{} is {:?}, ask {:?}", t.name, t.state, t.ask));
            }
        }
        if w.state.is_finished() && (w.pace.is_some() || w.waiting.is_some()) {
            self.wrong.insert(format!("it has ended, but says {:?} {:?}", w.pace, w.waiting));
        }
    }
}

struct Rig {
    dir: PathBuf,
    child: Child,
    c: Client,
    seen: Arc<Mutex<Seen>>,
    /// The most memory of the daemon's process, in MB.
    rss: u64,
    _alone: tokio::sync::MutexGuard<'static, ()>,
}

/// One big swarm at a time: they are judged by the clock too.
static ALONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() && std::env::var_os("MLC_KEEP").is_some() {
            eprintln!("kept for a look: {}", self.dir.display());
        } else {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

async fn launch(dir: &Path, seen: &Arc<Mutex<Seen>>) -> (Child, Client) {
    let log = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("daemon.log")).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child_daemon", "--nocapture", "--test-threads=1"])
        .env(CHILD, dir)
        .env("MLC_HOME", dir)
        .env(SEED, seed().to_string())
        .stdin(Stdio::piped())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap();
    let end = Instant::now() + Duration::from_secs(60);
    let build = BuildInfo { wants: vec![build::caps::PRAGMA_V1.into()], ..build::current("test") };
    let c = loop {
        if let Ok(Ok(c)) = tokio::time::timeout(Duration::from_secs(5), Client::connect_as(&dir.join("h/mlcd.sock"), "attack", Some(build.clone()))).await {
            break c;
        }
        if Instant::now() > end {
            let _ = child.kill();
            panic!("the daemon does not start: {}", std::fs::read_to_string(dir.join("daemon.log")).unwrap_or_default());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let (mut events, seen) = (c.events(), seen.clone());
    seen.lock().unwrap().busy.clear();
    c.call(Request::Subscribe { category: None }).await.unwrap();
    tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(Event::WorkflowChanged(w)) => seen.lock().unwrap().look(&w),
                Ok(Event::AgentUpserted(a)) => seen.lock().unwrap().agent(&a),
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => seen.lock().unwrap().lagged += n,
                Err(_) => return,
            }
        }
    });
    (child, c)
}

impl Rig {
    async fn new() -> (Rig, AgentInfo) { Self::with(plan()).await }

    async fn with(plan: WorkflowSpec) -> (Rig, AgentInfo) {
        let alone = ALONE.lock().await;
        assert_eq!(wanted().len(), 2 + SCANS * PER_SCAN + GROUPS * (1 + MEMBERS) + CHAIN + WIRES);
        let dir = tempfile::Builder::new().prefix("mlcwa").tempdir().unwrap().keep().canonicalize().unwrap();
        for d in ["ctl", "proj"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        std::fs::write(dir.join("proj/README.md"), "# demo\n").unwrap();
        std::fs::write(dir.join("ctl/free-gb"), "48").unwrap();
        let seen = Arc::<Mutex<Seen>>::default();
        let (child, c) = launch(&dir, &seen).await;
        let r = Rig { dir, child, c, seen, rss: 0, _alone: alone };
        r.ask(Request::SetSetting { key: tuning::settings::PRAGMA_MAX_PARALLEL.into(), value: json!(64) }).await;
        let Response::Category(cat) = r.ask(Request::CreateCategory { name: "demo".into(), root: r.dir.join("proj") }).await else { panic!() };
        let spec = AgentSpec {
            name: "boss".into(),
            provider: ProviderId::Custom("mock".into()),
            model: "mock-vision".into(),
            system_prompt: None,
            permission_mode: PermissionMode::FullAuto,
            reasoning_effort: Some(PRAGMA.into()),
            tuning: Default::default(),
        };
        let Response::Agent(boss) = r.ask(Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await else { panic!() };
        r.ask(Request::StartWorkflow { category: cat.id, spec: plan, owner: Some(boss.id) }).await;
        (r, boss)
    }

    async fn ask(&self, req: Request) -> Response { self.c.call(req).await.unwrap_or_else(|e| panic!("{e}")) }

    fn free_gb(&self, n: u64) { std::fs::write(self.dir.join("ctl/free-gb"), n.to_string()).unwrap(); }

    fn calls(&self) -> Vec<String> { std::fs::read_to_string(self.dir.join("ctl/calls")).unwrap_or_default().lines().map(str::to_string).collect() }

    async fn workflow(&self) -> WorkflowStatus {
        let Response::Workflows(mut l) = self.ask(Request::ListWorkflows { category: None }).await else { panic!() };
        assert_eq!(l.len(), 1);
        l.remove(0)
    }

    async fn agents(&self) -> Vec<AgentInfo> {
        let Response::Agents(a) = self.ask(Request::ListAgents { category: None }).await else { panic!() };
        a
    }

    async fn talk(&self, room: Room) -> Vec<Message> {
        let Response::Messages(m) = self.ask(Request::History { room, before: None, limit: 200 }).await else { panic!() };
        m
    }

    /// The daemon's process is gone at once, like after a crash, and another one starts.
    async fn kill(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        (self.child, self.c) = launch(&self.dir, &self.seen).await;
    }

    async fn until(&mut self, what: &str, boss: &AgentInfo, f: impl Fn(&WorkflowStatus) -> bool) -> WorkflowStatus {
        let started = Instant::now();
        loop {
            let w = self.workflow().await;
            if let Ok(o) = Command::new("ps").args(["-o", "rss=", "-p", &self.child.id().to_string()]).output() {
                self.rss = self.rss.max(String::from_utf8_lossy(&o.stdout).trim().parse::<u64>().unwrap_or(0) / 1024);
            }
            if f(&w) {
                return w;
            }
            if started.elapsed() > WAIT {
                let open: Vec<String> = w.tasks().filter(|t| !t.is_done()).map(|t| format!("{}: {:?} {:?} note {:?} ask {:?} tried {:?}", t.name, t.state, t.step, t.note, t.ask, t.tried)).collect();
                let said: Vec<String> = self.talk(boss.room).await.iter().map(|m| workflow::clip(&m.text(), 1_500)).collect();
                panic!("never happened: {what}\n{:?} {:?} {:?}\n{open:#?}\n{said:#?}", w.waiting, w.pace, w.notes);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Everything the owner would look at when it is over. `kills`: how often the daemon died.
    async fn judge(&mut self, boss: &AgentInfo, started: Instant, kills: usize) {
        let w = self.until("the end", boss, |w| w.state.is_finished()).await;
        let took = started.elapsed();
        // Its one report is answered, everybody is off.
        let end = Instant::now() + Duration::from_secs(20);
        let agents = loop {
            let agents = self.agents().await;
            let read = self.talk(boss.room).await.iter().any(|m| m.author == Author::Agent(boss.id) && m.text().contains("REPORT READ"));
            if read && agents.iter().all(|a| if a.id == boss.id { a.state == AgentState::Idle } else { a.state == AgentState::Stopped }) {
                break agents;
            }
            assert!(Instant::now() < end, "it ended, but (report read: {read}) {:?}", agents.iter().filter(|a| a.state != AgentState::Stopped).map(|a| (&a.spec.name, &a.state)).collect::<Vec<_>>());
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let calls = self.calls();
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        assert_eq!(self.calls().len(), calls.len(), "models are still asked after the end");

        let seen = std::mem::take(&mut *self.seen.lock().unwrap());
        eprintln!(
            "seed {}, {kills} kills: {ALL} workers in {took:.1?}, {} agents, {} model calls, peak {} at work ({} in a turn), daemon {} MB; {} events of the workflow, biggest {} KB, {} KB in all, {} lagged; {} notes; paces {:?}; waits {:?}",
            seed(), w.spend.agents, calls.len(), seen.peak, seen.busy_peak, self.rss, seen.events, seen.biggest / 1024, seen.bytes / 1024, seen.lagged, w.notes.len(), seen.paces, seen.waits
        );

        // The files: these and no others, on the branch and in the working copy.
        let want = wanted();
        let Response::Files(files) = self.ask(Request::ListFiles { category: boss.category, branch: Some(boss.branch.clone()) }).await else { panic!() };
        let have: BTreeSet<String> = files.into_iter().map(|f| f.path).collect();
        let names: BTreeSet<String> = want.keys().cloned().collect();
        assert_eq!((names.difference(&have).collect::<Vec<_>>(), have.difference(&names).collect::<Vec<_>>()), (vec![], vec![]), "missing, and nobody's");
        let mut bad = Vec::new();
        for (path, text) in &want {
            let Response::FileContents(f) = self.ask(Request::ReadFile { category: boss.category, path: path.clone(), branch: Some(boss.branch.clone()), max_bytes: None }).await else { panic!() };
            // Who combines writes the lines in the order of their names.
            let sorted = |s: &str| if path.starts_with("shared/") { let mut l: Vec<&str> = s.lines().collect(); l.sort(); l.join("\n") } else { s.to_string() };
            let on = f.text.unwrap_or_default();
            let disk = std::fs::read_to_string(boss.workdir.join(path)).unwrap_or_default();
            if sorted(&on) != sorted(text) || disk != on {
                bad.push(format!("{path}: wanted {text:?}, the branch has {on:?}, the working copy {disk:?}"));
            }
        }
        assert!(bad.is_empty(), "{bad:#?}");

        // The status.
        assert_eq!((w.state, w.progress(), &w.waiting, &w.pace), (WorkflowState::Done, (ALL, ALL), &None, &None), "{:?}", w.report);
        assert!(seen.wrong.is_empty(), "said on the way and not so: {:#?}", seen.wrong);
        // One that is sent back (a red check) goes on although its place was taken meanwhile.
        assert!(seen.peak <= 64 + 6, "{} at once", seen.peak);

        // The agents: one for each task and one more where the first one failed twice.
        let planned: Vec<&TaskStatus> = w.tasks().filter(|t| t.role == TaskRole::Worker).collect();
        let second: BTreeSet<&str> = planned.iter().filter(|t| !t.tried.is_empty()).map(|t| t.name.as_str()).collect();
        let due: BTreeSet<&str> = planned.iter().map(|t| t.name.as_str()).filter(|t| matches!(trouble_of(t), Trouble::CrashTwice(_))).collect();
        // (An error that the death of the daemon cut short does not count.)
        assert!(second.is_subset(&due) && (kills > 0 || second == due), "tasks with a second agent: {second:?}, and those that need one: {due:?}");
        let tried: usize = w.tasks().map(|t| t.tried.len()).sum();
        let made = agents.iter().filter(|a| a.meta.workflow.is_some()).count();
        assert_eq!((made, w.spend.agents as usize), (w.tasks().count() + tried, made), "agents that exist, and those the status counts");

        // The model calls: which steps were answered more than once?
        let mut paid: BTreeMap<&str, usize> = BTreeMap::new();
        for c in calls.iter().filter(|c| c.ends_with(" ok") && !c.starts_with("boss ")) {
            *paid.entry(c).or_default() += 1;
        }
        let twice: Vec<(&&str, &usize)> = paid
            .iter()
            .filter(|(c, n)| {
                let mut p = c.split(' ');
                let (who, stage, step) = (p.next().unwrap(), p.next().unwrap(), p.next().unwrap().parse::<usize>().unwrap());
                let fair = match trouble_of(who) {
                    // The second agent does the first step again when the first one had done it.
                    Trouble::CrashTwice(k) if stage == "work" && step < k => 2,
                    Trouble::NoReport if stage == "work" && step == 1 => 2,
                    _ => 1,
                };
                // Who works while the daemon dies loses the step it is in, and at most what was not stored yet.
                **n > fair + kills * 2
            })
            .collect();
        assert!(twice.is_empty(), "paid again for nothing: {twice:?}");
        let again: usize = paid.values().map(|n| n - 1).sum();
        eprintln!("steps answered more than once: {again}; the orchestrator was asked {:?}", calls.iter().filter(|c| c.starts_with("boss ")).collect::<Vec<_>>());

        // The orchestrator: one report, that is true, and no question it need not have answered.
        let told: Vec<String> = self.talk(boss.room).await.into_iter().filter(|m| m.author == Author::System).map(|m| m.text()).collect();
        let reports: Vec<&String> = told.iter().filter(|t| t.starts_with("Workflow \"big\"")).collect();
        assert_eq!(reports.len(), 1, "{told:#?}");
        assert!(reports[0].contains(&format!("is done: {ALL} of {ALL} tasks")) && !reports[0].contains("Not merged"), "{}", reports[0]);
        assert!(reports[0].chars().count() <= 24_000, "{} characters", reports[0].chars().count());
        assert!(!told.iter().any(|t| t.contains("needs you:")), "asked without need: {told:#?}");
        if std::env::var_os("MLC_SHOW").is_some() {
            eprintln!("{}\nnotes: {:#?}", reports[0], w.notes);
        }
        let Response::PendingMerges(m) = self.ask(Request::PendingMerges { category: boss.category }).await else { panic!() };
        assert!(m.is_empty(), "{m:#?}");
        // Nobody else was called about it.
        for a in agents.iter().filter(|a| a.meta.workflow.is_some()) {
            assert_ne!(a.branch, boss.branch);
        }
    }
}

fn parts_done(w: &WorkflowStatus) -> usize { w.tasks().filter(|t| t.of.as_deref() == Some("part") && t.is_done()).count() }

/// The Mac has no memory for more while the parts are made: nobody new starts, those that work go on, and it says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hundred_and_fifty_workers_with_every_trouble_at_once() {
    let (mut r, boss) = Rig::new().await;
    let started = Instant::now();
    r.until("the first parts to be made", &boss, |w| parts_done(w) >= 5).await;
    r.free_gb(3);
    // Whoever was let in a moment ago.
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    let before = r.workflow().await;
    tokio::time::sleep(Duration::from_millis(2_000)).await;
    let after = r.workflow().await;
    // Why nobody starts is said.
    let said = Instant::now();
    let mut w = after.clone();
    while working(&w) > 1 && !w.pace.as_deref().is_some_and(|p| p.contains("no memory")) {
        assert!(said.elapsed() < STALE, "{} work, and it does not say why: {:?}", working(&w), w.pace);
        tokio::time::sleep(Duration::from_millis(50)).await;
        w = r.workflow().await;
    }
    r.free_gb(48);
    let on = |w: &WorkflowStatus| w.tasks().filter(|t| t.agent.is_some()).count();
    eprintln!("no memory: {} then {} agents started, {} then {} at work; {:?}", on(&before), on(&after), working(&before), working(&after), after.pace);
    if working(&after) > 0 {
        // One may always start when nobody works any more.
        assert!(on(&after) <= on(&before) + 4, "agents were started without memory: {} then {}", on(&before), on(&after));
    }
    r.judge(&boss, started, 0).await;
}

/// The same, and the daemon dies while most agents work, and again while conflicts are combined.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_same_swarm_and_the_daemon_dies_twice_in_the_middle() {
    let (mut r, boss) = Rig::new().await;
    let started = Instant::now();
    r.until("many parts to be at work", &boss, |w| parts_done(w) >= 10 && working(w) >= 20).await;
    r.kill().await;
    r.until("lines to be joined", &boss, |w| w.tasks().filter(|t| t.of.as_deref() == Some("join") && t.is_done()).count() >= 8).await;
    r.kill().await;
    r.judge(&boss, started, 2).await;
}

/// And it dies again and again, at moments the seed chooses: whatever it was doing then, it is done once in the end.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_same_swarm_and_the_daemon_dies_every_few_seconds() {
    const KILLS: usize = 10;
    let (mut r, boss) = Rig::new().await;
    let started = Instant::now();
    let mut kills = 0;
    while kills < KILLS && !r.workflow().await.state.is_finished() {
        tokio::time::sleep(Duration::from_millis(1_000 + dice(&format!("kill {kills}")) % 5_000)).await;
        r.kill().await;
        kills += 1;
    }
    r.judge(&boss, started, kills).await;
}

/// Fifty workers, each looked at by fresh agents before its work is merged, and mlcd dies `kills` times while they work,
/// look, repair and rule. Some repairs are claimed and not made. In the end every flaw is repaired, each work was looked
/// at once more than it had flaws and no more, and nobody was asked.
async fn looked_at_and_killed(kills: usize) {
    let items: Vec<String> = (0..50).map(|i| format!("item-{i:02}")).collect();
    let tasks: Vec<Value> = items.iter().map(|x| task(x, &format!("item {x}"), json!({"writes": [format!("items/{x}.txt")]}))).collect();
    let spec = json!({"name": "looks", "goal": "Every piece of work is finished and in the project.", "on_failure": "ask", "review": {"rounds": 0}, "phases": [{"name": "build", "goal": "Every piece of work is finished.", "review": {"rounds": 3}, "tasks": tasks}]});
    let (mut r, boss) = Rig::with(serde_json::from_value(spec).unwrap()).await;
    let started = Instant::now();
    for k in 0..kills {
        tokio::time::sleep(Duration::from_millis(500 + dice(&format!("look kill {k}")) % 2_500)).await;
        r.kill().await;
    }
    let w = r.until("the end", &boss, |w| w.state.is_finished()).await;
    let calls = r.calls();
    let looks: usize = items.iter().map(|x| 1 + flaws_of(x)).sum();
    eprintln!("seed {}, {kills} kills: 50 workers and {looks} looks in {:.1?}, {} agents, {} model calls, daemon {} MB", seed(), started.elapsed(), w.spend.agents, calls.len(), r.rss);
    assert_eq!(w.state, WorkflowState::Done, "{:?}", w.report);
    let mut bad = Vec::new();
    for x in &items {
        let f = r.ask(Request::ReadFile { category: boss.category, path: format!("items/{x}.txt"), branch: Some(boss.branch.clone()), max_bytes: None }).await;
        let Response::FileContents(f) = f else { panic!() };
        let t = w.task(x).unwrap();
        let review = t.review.as_ref().map(|v| (usize::from(v.look), v.state));
        if f.text.as_deref() != Some(&format!("good {x}\n")) || review != Some((1 + flaws_of(x), workflow::review::ReviewState::Passed)) || t.ask.is_some() {
            bad.push(format!("{x}, {} flaws: {:?}, {review:?}, ask {:?}, tried {:?}", flaws_of(x), f.text, t.ask, t.tried));
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
    let tried: usize = w.tasks().map(|t| t.tried.len()).sum();
    let made = r.agents().await.iter().filter(|a| a.meta.workflow.is_some()).count();
    assert_eq!((made, w.spend.agents as usize), (50 + looks + tried, made), "one agent for each piece of work and for each look");
    let mut paid: BTreeMap<&String, usize> = BTreeMap::new();
    for c in calls.iter().filter(|c| c.ends_with(" ok") && !c.starts_with("boss ")) {
        *paid.entry(c).or_default() += 1;
    }
    // Two agents where the first one failed; whoever works while the daemon dies loses the step it is in.
    let twice: Vec<_> = paid.iter().filter(|(_, n)| **n > 2 + kills).collect();
    assert!(twice.is_empty(), "paid again for nothing: {twice:?}");
    let told: Vec<String> = r.talk(boss.room).await.into_iter().filter(|m| m.author == Author::System).map(|m| m.text()).collect();
    assert!(!told.iter().any(|t| t.contains("needs you:")), "asked without need: {told:#?}");
    let report = w.report.unwrap_or_default();
    assert!(!report.contains("OPEN") && report.contains("50 of 50 tasks"), "{report}");
    let wrong = std::mem::take(&mut r.seen.lock().unwrap().wrong);
    assert!(wrong.is_empty(), "said on the way and not so: {wrong:#?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fifty_works_are_looked_at_and_every_flaw_is_repaired() { looked_at_and_killed(0).await; }

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fifty_works_are_looked_at_while_the_daemon_dies_again_and_again() { looked_at_and_killed(12).await; }

/// Forty are done at about the same time and others wait for their places: those are taken while the forty are merged one
/// after the other, and when nobody can start then, the owner reads why at once and not after the last merge.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_row_of_merges_does_not_hold_up_the_starts() {
    let all: Vec<String> = (0..).map(|i| format!("x{i}")).filter(|x| trouble_of(&format!("part-{x}")) == Trouble::Nothing).take(120).collect();
    let tasks: Vec<Value> = all.iter().map(|x| task(&format!("part-{x}"), &format!("part {x}"), json!({"writes": [format!("out/{x}.txt")]}))).collect();
    let spec = json!({"name": "row", "goal": "Every piece of work is finished and in the project.", "max_parallel": 40, "phases": [{"name": "build", "goal": "Every piece of work is finished.", "tasks": tasks}]});
    let (r, _boss) = Rig::with(serde_json::from_value(spec).unwrap()).await;
    let started = Instant::now();
    let (mut free, mut longest, mut at) = (None::<(Instant, String)>, Duration::ZERO, String::new());
    loop {
        let w = r.workflow().await;
        let count = |f: &dyn Fn(&&TaskStatus) -> bool| w.tasks().filter(f).count();
        let waits = count(&|t| t.state == TaskState::Waiting);
        if waits == 0 {
            break;
        }
        assert!(started.elapsed() < WAIT, "it does not get on");
        let on = working(&w);
        if on < 32 && w.pace.is_none() && w.waiting.is_none() {
            let (since, how) = free.get_or_insert_with(|| {
                let merging = count(&|t| t.state == TaskState::Running && t.step == TaskStep::Merge);
                (Instant::now(), format!("{on} of 40 at work, {waits} wait, {merging} to be merged, {} done", count(&|t| t.is_done())))
            });
            if since.elapsed() > longest {
                (longest, at) = (since.elapsed(), how.clone());
            }
        } else {
            free = None;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    eprintln!("longest time with free places and no word why: {longest:.1?} ({at}); all started after {:.1?}", started.elapsed());
    assert!(longest < Duration::from_millis(800), "for {longest:.1?} places were free, tasks waited for them, and nothing said why: {at}");
}

/// mlcd was killed just before it posted the message with `words` to the agent of `task`: neither that message nor what
/// came after it is in the room, and the record has what was to be said. `edit`: what else it was then.
async fn killed_before(fx: workflow_swarm::Fx, task: &str, words: &str, edit: impl FnOnce(&mut Value)) -> workflow_swarm::Fx {
    let (room, db) = (fx.agent_of(task).await.room, fx.dir.join("h/malachite.db"));
    fx.restart(|rec| {
        let store = mlc_store::Store::open(&db).unwrap();
        let (all, _) = store.messages_through(room, None).unwrap();
        let told = all.iter().position(|m| m.author == Author::System && m.text().contains(words)).expect("it was told");
        let run = &mut rec["runs"][task];
        (run["helped"]["untold"], run["helped"]["words"]) = (json!(true), json!(all[told].text()));
        edit(run);
        for m in &all[told..] {
            assert!(store.delete_message(m.id).unwrap());
        }
    })
    .await
}

/// mlcd dies after it wrote down that `right` combines its work, and before it told it so. The report `right` gave before
/// is not the answer to that: it has to be told, and nothing may turn in circles meanwhile.
async fn a_kill_between_the_conflict_and_its_message(edit: impl FnOnce(&mut Value)) {
    use workflow_swarm::{call, finish, land, phase, pick, plan, project, put, task};
    let first = call("merge_conflicts", json!({})).after("combine");
    let right = vec![put("shared.txt", "right\n"), finish("Wrote right.").after("right"), first, put("shared.txt", "left and right\n"), pick("shared.txt", "combined"), land(), finish("Both lines are in shared.txt.")];
    let team = workflow_swarm::Team::new(vec![("left", vec![put("shared.txt", "left\n"), finish("Wrote left.")]), ("right", right), ("other", vec![finish("Looked.").after("other")])], vec![]);
    let fx = project(team, &[]).await;
    fx.set(tuning::settings::PRAGMA_REVIEW_ROUNDS, json!(0)).await;
    fx.start(plan(vec![phase("p1", vec![task("left"), task("right"), TaskSpec { writes: Some(vec![]), ..task("other") }])])).await.unwrap();
    fx.until("left is merged", |w| w.task("left").unwrap().is_done()).await;
    fx.team.open("right");
    fx.until("right combines", |w| w.task("right").unwrap().note.as_deref().is_some_and(|n| n.contains("combines"))).await;
    fx.when("right is told", |t| t.turns("right") > 1).await;
    let fx = killed_before(fx, "right", "others were merged first", edit).await;
    fx.team.open("combine");
    fx.team.open("other");
    let (w, report) = fx.ended().await;
    assert_eq!(w.state, WorkflowState::Done, "{report}");
    assert_eq!(fx.on("boss", "shared.txt").await.as_deref(), Some("left and right\n"));
    let told = fx.told_to("right").await;
    assert_eq!(told.iter().filter(|t| t.contains("others were merged first")).count(), 1, "{told:#?}");
    fx.daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kill_before_a_conflict_is_told() { a_kill_between_the_conflict_and_its_message(|_| {}).await; }

/// The same in a record of an mlcd that wrote the two down one after the other: it has no word of what was to be said.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_conflict_that_was_never_told_of() {
    a_kill_between_the_conflict_and_its_message(|run| (run["after"], run["helped"]["untold"], run["helped"]["words"]) = (Value::Null, json!(false), Value::Null)).await;
}

/// The same moment for a red check: the record says that its agent was told, the room does not have it. It has to read
/// what failed, and a repair it never knew of is none of the two it has.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kill_before_the_output_of_a_red_check_is_told() {
    use workflow_swarm::{finish, phase, plan, project, put, task};
    let steps = vec![put("api.txt", "wrong\n"), finish("Wrote api.txt."), put("api.txt", "right\n").after("repair"), finish("Now it is right.")];
    let fx = project(workflow_swarm::Team::new(vec![("api", steps)], vec![]), &[]).await;
    fx.set(tuning::settings::PRAGMA_REVIEW_ROUNDS, json!(0)).await;
    fx.start(plan(vec![phase("p1", vec![TaskSpec { check: Some("cat api.txt && grep -q right api.txt".into()), ..task("api") }])])).await.unwrap();
    fx.when("api is told", |t| t.turns("api") > 1).await;
    let fx = killed_before(fx, "api", "fails in your working copy", |_| {}).await;
    fx.when("api goes on", |t| t.turns("api") > 2).await;
    let told = fx.told_to("api").await;
    fx.team.open("repair");
    let (w, report) = fx.ended().await;
    assert_eq!(w.state, WorkflowState::Done, "{report}");
    assert!(told.iter().any(|t| t.contains("fails in your working copy")), "it does not know what failed: {told:#?}");
    assert!(told.iter().any(|t| t.contains("repair 1 of 2")), "it had no repair before: {told:#?}");
    fx.daemon.shutdown().await;
}

/// The same for what fresh agents proved: it is told what stands, once, and it was one look and not two.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kill_before_the_findings_are_told() {
    use workflow_swarm::{answer, bash, finding, finish, found, phase, plan, project, put, report, task};
    let api = vec![put("api.txt", "wrong"), finish("Wrote api.txt."), put("api.txt", "right").after("repair"), report(json!({"summary": "Repaired it.", "answers": [answer("F1", "fixed")]}))];
    let again = report(json!({"summary": "Looked again.", "findings": [], "answers": [answer("F1", "fixed")]}));
    let team = workflow_swarm::Team::new(vec![("api", api), ("check-api", vec![bash("cat api.txt"), found(vec![finding("api.txt says wrong", "api.txt:1", "blocker")])]), ("check-api-2", vec![bash("cat api.txt"), again])], vec![]);
    let fx = project(team, &[]).await;
    let looked_at = PhaseSpec { review: Some(workflow::ReviewSpec { rounds: 2, ..Default::default() }), ..phase("p1", vec![task("api")]) };
    fx.start(WorkflowSpec { review: Some(workflow::ReviewSpec { rounds: 0, ..Default::default() }), ..plan(vec![looked_at]) }).await.unwrap();
    fx.when("api is told", |t| t.turns("api") > 1).await;
    let fx = killed_before(fx, "api", "tried to prove your work", |_| {}).await;
    fx.when("api goes on", |t| t.turns("api") > 2).await;
    let told = fx.told_to("api").await;
    assert!(told.len() == 1 && told[0].contains("F1 [blocker]"), "{told:#?}");
    fx.team.open("repair");
    let (w, report) = fx.ended().await;
    assert_eq!((w.state, w.spend.agents, w.task("api").unwrap().review.as_ref().unwrap().look), (WorkflowState::Done, 3, 2), "{report}");
    assert_eq!(fx.on("boss", "api.txt").await.as_deref(), Some("right\n"));
    fx.daemon.shutdown().await;
}

/// One at once: `api` has something to repair, and `other` has the place. mlcd restarts meanwhile: `api` waits on, and is told
/// when the place is free.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn who_waits_for_a_place_waits_through_a_restart() {
    use workflow_swarm::{finish, phase, plan, project, put, task};
    let steps = vec![put("api.txt", "wrong"), finish("Wrote api.txt."), put("api.txt", "right"), finish("Now it is right.")];
    let other = vec![finish("Looked.").after("other")];
    let fx = project(workflow_swarm::Team::new(vec![("api", steps), ("other", other)], vec![]), &[]).await;
    fx.set(tuning::settings::PRAGMA_REVIEW_ROUNDS, json!(0)).await;
    fx.set(tuning::settings::PRAGMA_MAX_PARALLEL, json!(1)).await;
    let tasks = vec![TaskSpec { check: Some("sleep 2 && grep -q right api.txt".into()), ..task("api") }, TaskSpec { writes: Some(vec![]), ..task("other") }];
    fx.start(plan(vec![phase("p1", tasks)])).await.unwrap();
    let waits = |w: &WorkflowStatus| w.task("api").is_some_and(|t| t.queued && t.note.as_deref() == Some("waits for a place, then repairs its work (1 of 2)"));
    fx.until("api waits for a place", waits).await;
    let fx = fx.restart(|_| {}).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let w = fx.workflow().await;
    assert!(waits(&w) && w.task("other").unwrap().state == TaskState::Running && fx.told_to("api").await.is_empty(), "{}", workflow_swarm::short(&w));
    assert_eq!(fx.team.turns("api"), 1, "it works although there is no place");
    fx.team.open("other");
    let (w, report) = fx.ended().await;
    assert_eq!((w.state, fx.on("boss", "api.txt").await.as_deref()), (WorkflowState::Done, Some("right\n")), "{report}");
    let told = fx.told_to("api").await;
    assert!(told.len() == 1 && told[0].contains("repair 1 of 2"), "{told:#?}");
    fx.daemon.shutdown().await;
}

/// The owner allows four at once. Forty workers report, every check is red, and all of them get their work back: they
/// repair it four at a time too. (A slow machine or a small memory is what the number is for.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn work_that_comes_back_keeps_to_the_number_at_once() {
    use workflow_swarm::{bash, finish, phase, plan, project, task};
    let team = workflow_swarm::Team::ruled(|who, n, _| {
        let name = who.starts_with('t').then(|| who.to_string())?;
        Some(match n {
            0 => bash(&format!("echo wrong > {name}.txt")),
            2 => bash(&format!("echo right > {name}.txt")).after("repair"),
            _ => finish("Wrote it."),
        })
    });
    let fx = project(team, &[]).await;
    fx.set(tuning::settings::PRAGMA_REVIEW_ROUNDS, json!(0)).await;
    fx.set(tuning::settings::PRAGMA_MAX_PARALLEL, json!(4)).await;
    let tasks = (0..40).map(|i| TaskSpec { check: Some(format!("sleep 1 && grep -q right t{i}.txt")), ..task(&format!("t{i}")) }).collect();
    fx.start(plan(vec![phase("p1", tasks)])).await.unwrap();
    // As many as come back work until the gate opens. (The checks of a real project take minutes, and those who wait for them take no place.)
    let (mut most, started) = (0, Instant::now());
    while started.elapsed() < Duration::from_secs(25) {
        let busy = fx.agents().await.iter().filter(|a| a.meta.workflow.is_some() && a.state.lifecycle() == lifecycle::Lifecycle::Busy).count();
        most = most.max(busy);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    fx.team.open("repair");
    let (w, report) = fx.ended().await;
    assert_eq!(w.state, WorkflowState::Done, "{report}");
    // One more for the moment between a report and the next start.
    assert!(most <= 5, "{most} agents worked at once, 4 may");
    fx.daemon.shutdown().await;
}

/// Every `finish_task` of `scan` is refused, because a list is made from its report and it names no item. An agent that
/// only repeats that call is a loop like any other: its turn is cut and it is told so, and then it is a fault. Requests.
async fn refused_again_and_again(words: impl Fn(usize) -> String + Send + Sync + 'static) -> usize {
    use workflow_swarm::{bash, finish, phase, plan, project, task};
    let team = workflow_swarm::Team::ruled(move |who, n, _| {
        who.starts_with("scan").then(|| {
            // As fast as no model is; the calls of an agent are looked at every two seconds.
            std::thread::sleep(Duration::from_millis(100));
            if n == 0 { bash("ls") } else { finish(&words(n)) }
        })
    });
    let fx = project(team, &[]).await;
    let list = TaskSpec { each_from: Some("scan".into()), needs: Some(vec!["scan".into()]), ..task("part") };
    fx.start(plan(vec![phase("p1", vec![TaskSpec { writes: Some(vec![]), ..task("scan") }, list])])).await.unwrap();
    let ended = |w: &WorkflowStatus| w.task("scan").is_some_and(|t| t.ask.is_some() || t.state.is_finished());
    let started = Instant::now();
    let w = loop {
        let w = fx.workflow().await;
        if ended(&w) {
            break w;
        }
        assert!(started.elapsed() < Duration::from_secs(120), "neither given up nor asked about after {} requests", fx.team.total());
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let (t, total) = (w.task("scan").unwrap(), fx.team.total());
    eprintln!("{total} requests in {:.0?}, tried {:?}, ask {:?}", started.elapsed(), t.tried, t.ask);
    assert!(t.tried.iter().map(|x| x.fault).eq([workflow::faults::TaskFault::Looping]) && t.ask.as_ref().is_some_and(|a| a.fault == workflow::faults::TaskFault::Looping), "{t:#?}");
    fx.daemon.shutdown().await;
    total
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_report_again_and_again_is_a_loop() {
    let total = refused_again_and_again(|_| "Looked at all of it.".into()).await;
    assert!(total < 160, "{total} requests for a report that was refused every time");
}

/// Other words each time do not make it another report: what it is refused for is the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_report_in_new_words_is_the_same_loop() {
    let total = refused_again_and_again(|n| format!("Looked at all of it, now for the {n}th time.")).await;
    assert!(total < 60, "{total} requests for a report that was refused every time");
}
