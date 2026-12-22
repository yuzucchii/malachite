//! Workflows in [`super::MockSource`] (docs/specs/pragma-engine.md §12), so the card in the chat works in
//! `malachite --mock` and in tests. **Owner: package U1.**
//!
//! The requests answer like mlcd's, and the plan moves by the same pure rules (`mlc_protocol::workflow::{graph, review,
//! steer}`): what is played here can happen. Nothing moves by itself. [`MockSource::step_workflow`] lets one agent report
//! (or, when none works, lets the orchestrator answer); [`MockSource::play_workflow`] does that every few seconds. What an
//! agent reports is its next [`MockBeat`], and "done" without one. [`MockSource::demo_workflow`] is a run with everything
//! the card shows: a list, a checker that proves something, a second agent, a question for the owner, a phase the
//! orchestrator writes, a budget that is reached and a finding that stands.

use super::{Db, MockInner, MockSource, not_found, rpc_err};
use mlc_protocol::pragma::{PragmaSettings, WorkflowRole, is_pragma};
use mlc_protocol::usage::format_usd;
use mlc_protocol::workflow::faults::{NextStep, TaskFault, TaskTry, next_step, spare_agents};
use mlc_protocol::workflow::review::{self, Answer, Effect, Finding, Ledger, Limits, Severity, TaskReport, Verdict};
use mlc_protocol::workflow::steer::{self, PausedBy, Steer, WorkflowAction, WorkflowPause};
use mlc_protocol::workflow::{MAX_STATUS_TEXT, ReviewSpec, TaskChange, TaskCheck, TaskRole, TaskStep, clip, graph, show};
use mlc_protocol::*;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

/// How an agent of a mock workflow ends its next turn.
#[derive(Clone, Debug)]
pub enum MockBeat {
    /// It reports. What it had to answer and the report leaves out is answered with "fixed".
    Report(TaskReport),
    /// It looks again, and everything it was given is still there.
    Stands(String),
    /// It fails.
    Fault(TaskFault, String),
}

/// Between two steps of the demo in `malachite --mock`: slow enough to read the card.
const DEMO_STEP: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(super) struct MockWorkflows {
    runs: Vec<Run>,
    next_id: u64,
}

struct Run {
    status: WorkflowStatus,
    spec: WorkflowSpec,
    ledger: Ledger,
    /// What agents reported for a list.
    items: HashMap<String, Vec<String>>,
    /// By task name, or `reviewer:1` for the first one of that round.
    script: HashMap<String, VecDeque<MockBeat>>,
    /// What the orchestrator writes for a phase without tasks.
    plans: VecDeque<PhaseSpec>,
    /// Micro-dollars each agent costs.
    cost: u64,
}

fn bad(msg: impl Into<String>) -> String { rpc_err(ErrorCode::BadRequest, msg) }

fn settings(db: &Db) -> PragmaSettings { PragmaSettings::read(|k| db.settings.get(k).cloned()) }

impl Run {
    fn new(status: WorkflowStatus, spec: WorkflowSpec) -> Self {
        let ledger = Ledger::new(&spec.requirements);
        Self { status, spec, ledger, items: HashMap::new(), script: HashMap::new(), plans: VecDeque::new(), cost: 0 }
    }

    fn limits(&self, s: &PragmaSettings) -> Limits { Limits { rounds: s.review_rounds, agents: usize::from(s.max_agents).saturating_sub(self.status.spend.agents as usize) } }

    /// Everything that follows from what has ended, up to the next agent that has to report.
    fn look(&mut self, inner: &MockInner, db: &mut Db, now: Millis) {
        let s = settings(db);
        if self.status.state.is_finished() || self.status.paused.is_some() {
            return;
        }
        loop {
            let landing: Vec<String> = self.status.tasks().filter(|t| t.state == TaskState::Running && t.step == TaskStep::Merge).map(|t| t.name.clone()).collect();
            for name in &landing {
                self.done(inner, db, name, now);
            }
            let mut limits = self.limits(&s);
            for effect in review::step(&mut self.spec, &mut self.status, &mut self.ledger, &mut limits) {
                if let Effect::Stands { task, ids } = effect {
                    self.failed(inner, db, &task, TaskFault::Refuted, &format!("{} still stands after the last look.", ids.join(", ")), now);
                }
            }
            graph::settle(&self.spec, &mut self.status);
            let due = graph::due_templates(&self.spec, &self.status, None);
            for t in &due {
                let items: Vec<(String, String)> =
                    graph::sources(&self.spec, &self.status, t).into_iter().flat_map(|s| self.items.get(&s).into_iter().flatten().map(move |i| (s.clone(), i.clone())).collect::<Vec<_>>()).collect();
                let room = self.limits(&s).agents;
                graph::count_out(&mut self.spec, &mut self.status, t, &items, room);
            }
            if graph::stops(&self.spec, &self.status) {
                graph::stop_rest(&mut self.spec, &mut self.status);
            }
            let started = self.start(inner, db, now);
            if !landing.is_empty() || !due.is_empty() || started {
                continue;
            }
            if let Some(end) = graph::verdict(&self.spec, &self.status) {
                let mut limits = self.limits(&s);
                if review::close(&mut self.spec, &mut self.status, &mut self.ledger, &mut limits) {
                    continue;
                }
                let w = &mut self.status;
                w.state = end;
                w.finished_ms = Some(now);
                w.report = Some(if end == WorkflowState::Done { "Every phase is done.".into() } else { "Not everything got done.".into() });
            }
            break;
        }
        self.ledger.show(&mut self.status);
        self.wait(db, now);
    }

    /// Start what is ready while there is room.
    fn start(&mut self, inner: &MockInner, db: &mut Db, now: Millis) -> bool {
        let most = usize::from(self.status.max_parallel.unwrap_or(mlc_protocol::pragma::DEFAULT_MAX_PARALLEL));
        let working = self.status.tasks().filter(|t| t.state == TaskState::Running && t.step == TaskStep::Work).count();
        let ready: Vec<String> = graph::ready(&self.spec, &self.status, None).into_iter().take(most.saturating_sub(working)).collect();
        for name in &ready {
            let agent = self.new_agent(inner, db, name);
            if let Some(t) = self.status.task_mut(name) {
                t.state = TaskState::Running;
                t.step = TaskStep::Work;
                t.started_ms = Some(now);
                t.finished_ms = None;
                t.agent = agent;
            }
            self.status.spend.agents += 1;
        }
        !ready.is_empty()
    }

    /// An agent with a room of its own in the project's `spawned` forum, like mlcd's.
    fn new_agent(&self, inner: &MockInner, db: &mut Db, task: &str) -> Option<AgentId> {
        let owner = db.agents.iter().find(|a| Some(a.id) == self.status.owner)?.clone();
        let category = self.status.category;
        let forum = db.channels.iter().find(|c| c.category == category && c.kind == ChannelKind::Forum && c.name == "spawned").cloned();
        let forum = forum.unwrap_or_else(|| inner.add_channel(db, category, "spawned", ChannelKind::Forum, Some("Agents that other agents started".into())));
        let thread = inner.add_thread(db, &forum, &format!("{}: {task}", self.status.name), vec!["agent".into()]);
        let id = AgentId::new();
        let model = self.status.worker_model.as_deref().and_then(|m| m.split_once(':')).map(|(_, m)| m.to_string());
        let info = AgentInfo {
            id,
            room: Room::thread(forum.id, thread.id),
            branch: format!("agent/{task}-{}", &id.to_string().to_lowercase()[22..]),
            workdir: paths::workdir(category, id),
            spec: AgentSpec {
                name: task.to_string(),
                model: model.unwrap_or_else(|| owner.spec.model.clone()),
                reasoning_effort: self.spec.task(task).and_then(|t| t.effort.clone()),
                ..owner.spec.clone()
            },
            state: AgentState::Thinking,
            input_tokens: 0,
            output_tokens: 0,
            created_ms: now_ms(),
            meta: AgentMeta { parent: Some(owner.id), depth: 1, workflow: Some(WorkflowRole { id: self.status.id.clone(), task: task.into() }), ..Default::default() },
            category,
        };
        db.agents.push(info.clone());
        inner.emit(Event::AgentUpserted(info));
        Some(id)
    }

    fn done(&mut self, inner: &MockInner, db: &mut Db, name: &str, now: Millis) {
        let summary = format!("{name} is done.");
        if let Some(t) = self.status.task_mut(name) {
            t.state = TaskState::Done { summary: summary.clone() };
            t.step = TaskStep::Work;
            t.finished_ms = Some(now);
            t.note = t.note.take().filter(|n| n.starts_with("accepted"));
            set_state(inner, db, t.agent, AgentState::Finished { summary });
        }
    }

    /// The agent of `name` did not get it done: another one, a question, or the end of the task.
    fn failed(&mut self, inner: &MockInner, db: &mut Db, name: &str, fault: TaskFault, why: &str, now: Millis) {
        let used: usize = self.status.tasks().map(|t| t.tried.len()).sum();
        let spare = spare_agents(self.spec.agent_count()).saturating_sub(used);
        let on_failure = self.spec.on_failure;
        self.ledger.release(name);
        let Some(t) = self.status.task_mut(name) else { return };
        set_state(inner, db, t.agent, AgentState::Stopped);
        match next_step(fault, t.role, on_failure, t.tried.len() + 1, spare, false) {
            NextStep::Fresh { .. } => {
                if let Some(agent) = t.agent.take() {
                    t.tried.push(TaskTry::new(agent, fault, why, t.effort.clone(), now));
                }
                t.state = TaskState::Waiting;
                t.step = TaskStep::Work;
                t.check = None;
                t.note = None;
            }
            NextStep::TakeIt => t.step = TaskStep::Merge,
            NextStep::Ask => steer::ask(&mut self.status, name, fault, why, false, now),
            NextStep::GiveUp => {
                t.state = TaskState::Failed { error: clip(why, MAX_STATUS_TEXT) };
                t.finished_ms = Some(now);
            }
        }
    }

    /// Why nothing moves, when nothing does.
    fn wait(&mut self, db: &Db, now: Millis) {
        let w = &mut self.status;
        let owner = db.agents.iter().find(|a| Some(a.id) == w.owner).map_or_else(|| "The orchestrator".to_string(), |a| format!("@{}", a.spec.name));
        let works = w.tasks().any(|t| t.state == TaskState::Running);
        let asked = || steer::asked(w);
        let of = |t: &TaskStatus| format!("{} {}.", t.name, t.ask.as_ref().map_or("failed", |a| a.fault.words()));
        let next = if w.state.is_finished() {
            None
        } else if let Some(p) = &w.paused {
            Some((WaitKind::Paused, p.why.clone(), None))
        } else if works {
            None
        } else if let Some(t) = asked().into_iter().find(|t| t.ask.as_ref().is_some_and(|a| a.owner)) {
            Some((WaitKind::Owner, format!("Say what becomes of {}", of(t)), t.agent))
        } else if let Some(t) = asked().first() {
            Some((WaitKind::Plan, format!("{owner} decides about {}", of(t)), t.agent))
        } else {
            show::to_write(w).map(|i| (WaitKind::Plan, format!("{owner} writes the tasks of phase \"{}\".", w.phases[i].name), None))
        };
        w.waiting = next.map(|(kind, text, agent)| {
            let since_ms = w.waiting.as_ref().filter(|x| x.text == text).map_or(now, |x| x.since_ms);
            WorkflowWait { kind, text, merge: None, agent, since_ms }
        });
    }

    /// One agent reports, or the orchestrator answers. False: nobody here can go on.
    fn step(&mut self, inner: &MockInner, db: &mut Db, now: Millis) -> bool {
        if self.status.state.is_finished() || self.status.paused.is_some() {
            return false;
        }
        let working = self.status.tasks().find(|t| t.state == TaskState::Running && t.step == TaskStep::Work).map(|t| t.name.clone());
        let Some(name) = working else { return self.orchestrator(db) };
        let Some(task) = self.spec.task(&name).cloned() else { return false };
        let by_role = format!("{}:{}", if task.role == TaskRole::Reviewer { "reviewer" } else { "" }, task.round);
        let beat = [name.as_str(), by_role.as_str()].into_iter().find_map(|k| self.script.get_mut(k).and_then(VecDeque::pop_front));
        self.pay(&name, now);
        let (mut report, status) = match beat {
            Some(MockBeat::Fault(fault, why)) => {
                self.failed(inner, db, &name, fault, &why, now);
                return true;
            }
            Some(MockBeat::Stands(why)) => (TaskReport::of_summary(&why), Verdict::Open),
            Some(MockBeat::Report(r)) => (r, Verdict::Fixed),
            None => (TaskReport::of_summary(&format!("{name} is done.")), Verdict::Fixed),
        };
        for g in self.ledger.given(&name) {
            if !report.answers.iter().any(|a| a.id == g.id) {
                report.answers.push(Answer { id: g.id.clone(), status, evidence: "The mock looked at it and says so.".into() });
            }
        }
        self.ledger.report(&task, &report);
        if let Some(items) = report.items {
            self.items.insert(name.clone(), items);
        }
        let review = review::after_check(&self.spec, &self.status, &name, settings(db).review_rounds);
        let Some(t) = self.status.task_mut(&name) else { return false };
        t.replan = report.replan;
        if !task.role.looks() {
            t.changed = task.writes.as_ref().filter(|w| !w.is_empty()).map(|w| TaskChange { files: w.len() as u32, added: 64, removed: 9, ..Default::default() });
            t.check = task.check.as_ref().map(|_| TaskCheck { passed: true, tail: String::new(), ms: 4_200 });
        }
        t.step = if task.role.looks() { TaskStep::Merge } else { review };
        true
    }

    /// Nobody works: the orchestrator writes the phase that is due, or leaves a task to the owner.
    fn orchestrator(&mut self, db: &Db) -> bool {
        let by = db.agents.iter().find(|a| Some(a.id) == self.status.owner).map_or_else(|| "@orchestrator".to_string(), |a| format!("@{}", a.spec.name));
        let mut moved = false;
        for t in self.status.phases.iter_mut().flat_map(|p| &mut p.tasks) {
            if let Some(a) = t.ask.as_mut().filter(|a| !a.owner) {
                a.owner = true;
                moved = true;
            }
        }
        if !moved && graph::to_plan(&self.spec, &self.status).is_some() {
            let phases = Some(self.plans.pop_front().into_iter().collect());
            moved = Steer { phases, ..Default::default() }.apply(&mut self.spec, &mut self.status, &by, now_ms()).is_ok();
        }
        moved
    }

    fn pay(&mut self, task: &str, now: Millis) {
        const TOKENS: u64 = 48_000;
        if let Some(t) = self.status.task_mut(task) {
            t.tokens += TOKENS;
        }
        let w = &mut self.status;
        w.spend.tokens += TOKENS;
        w.spend.micro_usd += self.cost;
        if let Some(most) = w.budget_micro_usd.filter(|b| w.spend.micro_usd >= *b) {
            let why = format!("It has cost {}, and it may cost {}.", format_usd(w.spend.micro_usd), format_usd(most));
            w.paused = Some(WorkflowPause { by: PausedBy::Budget, why, since_ms: now });
        }
    }

    fn over_budget(&self) -> bool { self.status.budget_micro_usd.is_some_and(|b| self.status.spend.micro_usd >= b) }

    fn act(&mut self, inner: &MockInner, db: &mut Db, action: WorkflowAction, now: Millis) -> Result<(), String> {
        if self.status.state.is_finished() {
            return Err(rpc_err(ErrorCode::Conflict, "this workflow has ended"));
        }
        match action {
            WorkflowAction::Pause => {
                self.status.paused.get_or_insert(WorkflowPause { by: PausedBy::Owner, why: "You paused it. Everything is kept.".into(), since_ms: now });
            }
            WorkflowAction::Resume if self.over_budget() => return Err(rpc_err(ErrorCode::Conflict, "it has cost what it may: raise the budget or remove it")),
            WorkflowAction::Resume => self.status.paused = None,
            WorkflowAction::Limits { max_parallel, budget_micro_usd } => {
                if let Some(n) = max_parallel {
                    self.status.max_parallel = Some(n.clamp(mlc_protocol::pragma::MIN_MAX_PARALLEL, mlc_protocol::pragma::MAX_MAX_PARALLEL));
                }
                if let Some(b) = budget_micro_usd {
                    self.status.budget_micro_usd = b;
                }
                if !self.over_budget() {
                    self.status.paused = self.status.paused.take().filter(|p| p.by != PausedBy::Budget);
                }
            }
            WorkflowAction::Decide { tasks } => {
                let agents: Vec<Option<AgentId>> = tasks.iter().filter(|d| d.act != steer::Act::Accept).map(|d| self.status.task(&d.task).and_then(|t| t.agent)).collect();
                Steer { tasks, context: None, phases: None, review: None }.apply(&mut self.spec, &mut self.status, "the owner", now).map_err(bad)?;
                for a in agents {
                    set_state(inner, db, a, AgentState::Stopped);
                }
            }
        }
        Ok(())
    }
}

fn set_state(inner: &MockInner, db: &mut Db, agent: Option<AgentId>, state: AgentState) {
    if let Some(a) = db.agents.iter_mut().find(|a| Some(a.id) == agent) {
        a.state = state;
        inner.emit(Event::AgentUpserted(a.clone()));
    }
}

impl MockInner {
    /// Change the run `id`, follow what comes of it and tell everybody. (It is taken out meanwhile: its agents are in `db`.)
    fn with_run<T>(&self, db: &mut Db, id: &str, f: impl FnOnce(&mut Run, &mut Db, Millis) -> Result<T, String>) -> Result<(T, WorkflowStatus), String> {
        let at = db.workflows.runs.iter().position(|r| r.status.id == id).ok_or_else(|| not_found("workflow"))?;
        let mut run = db.workflows.runs.remove(at);
        let before = run.status.clone();
        let now = now_ms();
        let out = f(&mut run, db, now);
        if out.is_ok() {
            run.look(self, db, now);
            run.wait(db, now);
        }
        let status = run.status.clone();
        db.workflows.runs.insert(at, run);
        if status != before {
            self.emit(Event::WorkflowChanged(status.clone()));
        }
        out.map(|t| (t, status))
    }

    pub(super) fn handle_workflows(&self, db: &mut Db, req: Request) -> Result<Response, String> {
        match req {
            Request::ListWorkflows { category } => {
                Ok(Response::Workflows(db.workflows.runs.iter().map(|r| &r.status).filter(|w| category.is_none_or(|c| w.category == c)).cloned().collect()))
            }
            Request::StartWorkflow { category, spec, owner } => {
                spec.validate().map_err(bad)?;
                let owner = owner.ok_or_else(|| bad("say which agent runs the workflow: it must be on Pragma"))?;
                let agent = db.agents.iter().find(|a| a.id == owner && a.category == category).cloned().ok_or_else(|| not_found("agent"))?;
                if !is_pragma(agent.spec.reasoning_effort.as_deref()) {
                    return Err(bad("workflows are for agents on Pragma"));
                }
                if db.workflows.runs.iter().any(|r| r.status.owner == Some(owner) && !r.status.state.is_finished()) {
                    return Err(rpc_err(ErrorCode::Conflict, "its last workflow is still running"));
                }
                let spec = spec.expand();
                let settings = settings(db);
                db.workflows.next_id += 1;
                let id = format!("wf_mock{:04}", db.workflows.next_id);
                let mut w = WorkflowStatus::from_spec(id.clone(), category, Some(owner), &spec, now_ms());
                w.max_parallel = Some(spec.max_parallel.map_or(settings.max_parallel, |n| n.min(settings.max_parallel)));
                w.budget_micro_usd = settings.budget_micro_usd;
                w.worker_model =
                    Some(settings.model.map_or_else(|| format!("{}:{}", agent.spec.provider, agent.spec.model), |m| format!("{}:{}", m.provider, m.model)));
                db.workflows.runs.push(Run::new(w, spec));
                Ok(Response::Workflow(self.with_run(db, &id, |_, _, _| Ok(()))?.1))
            }
            Request::SteerWorkflow { id, action } => Ok(Response::Workflow(self.with_run(db, &id, |r, db, now| r.act(self, db, action, now))?.1)),
            Request::CancelWorkflow { id } => {
                self.with_run(db, &id, |r, db, now| {
                    if r.status.state.is_finished() {
                        return Ok(());
                    }
                    let agents: Vec<Option<AgentId>> = r.status.tasks().filter(|t| !t.is_settled()).map(|t| t.agent).collect();
                    for a in agents.into_iter().filter(Option::is_some) {
                        set_state(self, db, a, AgentState::Stopped);
                    }
                    graph::stop_rest(&mut r.spec, &mut r.status);
                    r.status.state = WorkflowState::Cancelled;
                    r.status.paused = None;
                    r.status.finished_ms = Some(now);
                    r.status.report = Some("Cancelled.".into());
                    Ok(())
                })?;
                Ok(Response::Ok)
            }
            other => Err(rpc_err(ErrorCode::Internal, format!("not a workflow request: {other:?}"))),
        }
    }
}

impl MockSource {
    /// One agent of workflow `id` reports and what follows from it happens; when none works, the orchestrator writes the
    /// phase that is due, or leaves a failed task to the owner. Answers whether anything moved.
    pub fn step_workflow(&self, id: &str) -> bool {
        let mut db = self.inner.db.lock();
        self.inner.with_run(&mut db, id, |r, db, now| Ok(r.step(&self.inner, db, now))).is_ok_and(|(moved, _)| moved)
    }

    /// What the agent of `task` does with its next turns.
    pub fn script_workflow(&self, id: &str, task: &str, beats: impl IntoIterator<Item = MockBeat>) {
        let mut db = self.inner.db.lock();
        if let Some(r) = db.workflows.runs.iter_mut().find(|r| r.status.id == id) {
            r.script.entry(task.into()).or_default().extend(beats);
        }
    }

    /// Step it every `every` until it ends (a pause and a question wait for their answer). The thread ends with the mock.
    pub fn play_workflow(&self, id: &str, every: Duration) {
        let (inner, id) = (Arc::downgrade(&self.inner), id.to_string());
        let _ = std::thread::Builder::new().name("mock-workflow".into()).spawn(move || {
            loop {
                std::thread::sleep(every);
                let Some(inner) = inner.upgrade() else { return };
                let mut db = inner.db.lock();
                match inner.with_run(&mut db, &id, |r, db, now| Ok(r.step(&inner, db, now))) {
                    Ok((_, w)) if !w.state.is_finished() => {}
                    _ => return,
                }
            }
        });
    }

    /// Atlas of the first project runs the demo.
    pub(super) fn seed_workflow(&self) {
        let atlas = {
            let db = self.inner.db.lock();
            let category = db.categories.iter().find(|c| c.name == "malachite").map(|c| c.id);
            db.agents.iter().find(|a| Some(a.category) == category && a.spec.name == "Atlas").map(|a| a.id)
        };
        if let Err(e) = atlas.ok_or_else(|| not_found("agent")).and_then(|a| self.demo_workflow(a)) {
            tracing::warn!("mock: no demo workflow: {e}");
        }
    }

    /// Let the workflows that run now go on by themselves, a step every few seconds, up to their questions and budgets.
    pub fn play_demo(&self) {
        let running: Vec<WorkflowId> = self.inner.db.lock().workflows.runs.iter().filter(|r| !r.status.state.is_finished()).map(|r| r.status.id.clone()).collect();
        for id in running {
            self.play_workflow(&id, DEMO_STEP);
        }
    }

    /// Put `owner` on Pragma and start [`demo_spec`] on it, with its script. Answers the workflow's id.
    pub fn demo_workflow(&self, owner: AgentId) -> Result<WorkflowId, String> {
        let category = {
            let mut db = self.inner.db.lock();
            let a = db.agents.iter_mut().find(|a| a.id == owner).ok_or_else(|| not_found("agent"))?;
            a.spec.reasoning_effort = Some(mlc_protocol::pragma::PRAGMA.into());
            self.inner.emit(Event::AgentUpserted(a.clone()));
            a.category
        };
        let w = match self.handle(Request::StartWorkflow { category, spec: demo_spec(), owner: Some(owner) })? {
            Response::Workflow(w) => w,
            _ => return Err("the mock did not start it".into()),
        };
        let mut db = self.inner.db.lock();
        if let Some(r) = db.workflows.runs.iter_mut().find(|r| r.status.id == w.id) {
            r.cost = 3_100_000;
            r.plans.push_back(demo_wire());
            for (task, beats) in demo_script() {
                r.script.insert(task.into(), beats.into());
            }
        }
        Ok(w.id)
    }
}

// ───────────────────────────────── the demo ─────────────────────────────────

fn demo_task(name: &str, goal: &str, task: &str, acceptance: &str, writes: &[&str], check: Option<&str>) -> TaskSpec {
    TaskSpec {
        name: name.into(),
        goal: goal.into(),
        task: task.into(),
        acceptance: acceptance.into(),
        writes: Some(writes.iter().map(|w| w.to_string()).collect()),
        check: check.map(Into::into),
        ..Default::default()
    }
}

/// A survey that finds the list, one agent per handler, a phase that is written later, and a review of the whole.
pub fn demo_spec() -> WorkflowSpec {
    let list = demo_task(
        "map-routes",
        "Every handler that reads a request body is on the list.",
        "Read src/routes.rs and list every handler file that reads a request body, one path per entry. Change nothing.",
        "Every route of src/routes.rs is either on the list or named in the summary with the reason.",
        &[],
        None,
    );
    let handler = TaskSpec {
        each_from: Some("map-routes".into()),
        ..demo_task(
            "handler",
            "{item} refuses a malformed body with a 400 that says why.",
            "Make {item} check the request body before it uses it, and answer 400 with one sentence that names the wrong field. Add a test for an empty, a malformed and a huge body.",
            "The three new tests pass, and the old ones still do.",
            &["{item}"],
            Some("cargo test -p api"),
        )
    };
    let phase = |name: &str, goal: &str, tasks: Vec<TaskSpec>| PhaseSpec { name: name.into(), goal: goal.into(), tasks, ..Default::default() };
    WorkflowSpec {
        name: "check-bodies".into(),
        goal: "No request body reaches a handler unchecked.".into(),
        requirements: vec!["Every handler checks its body.".into(), "The message names the field that is wrong.".into(), "Valid requests work as before.".into()],
        context: "The project is a small web service. `cargo test -p api` runs all its tests.".into(),
        phases: vec![
            phase("survey", "The handlers that need a check are known.", vec![list]),
            PhaseSpec { review: Some(ReviewSpec { rounds: 2, ..Default::default() }), ..phase("build", "Every handler on the list checks its body.", vec![handler]) },
            phase("wire", "The checks are used everywhere and described.", Vec::new()),
        ],
        on_failure: OnFailure::Ask,
        review: Some(ReviewSpec { angles: vec!["Send malformed, empty and oversized bodies to every route.".into()], rounds: 2, effort: None }),
        ..Default::default()
    }
}

/// What the orchestrator writes when the handlers are done.
fn demo_wire() -> PhaseSpec {
    PhaseSpec {
        name: "wire".into(),
        goal: "The checks are used everywhere and described.".into(),
        tasks: vec![
            demo_task(
                "router",
                "The router turns every refused body into the same answer.",
                "In src/router.rs turn the errors of the new checks into one JSON answer with the fields `error` and `field`, and use it for every route.",
                "A test sends a malformed body to two routes and gets the same shape back.",
                &["src/router.rs"],
                Some("cargo test -p api router"),
            ),
            demo_task(
                "api-docs",
                "docs/api.md says what a refused body is answered with.",
                "Add a section to docs/api.md that shows the answer to a refused body, with one real example for each of the fields it can name.",
                "The example in docs/api.md is what the service really answers.",
                &["docs/api.md"],
                None,
            ),
        ],
        ..Default::default()
    }
}

fn demo_script() -> Vec<(&'static str, Vec<MockBeat>)> {
    let finding = |title: &str, place: &str, evidence: &str| TaskReport {
        summary: "Looked at it; one thing is wrong.".into(),
        findings: Some(vec![Finding { title: title.into(), place: place.into(), evidence: evidence.into(), severity: Severity::Blocker }]),
        ..Default::default()
    };
    let items = ["orders", "users", "refunds", "search", "export"].map(|n| format!("src/handlers/{n}.rs"));
    let red = || MockBeat::Fault(TaskFault::CheckFailed, "`cargo test -p api` fails: refunds::partial_refund expected 200, got 400.".into());
    vec![
        ("map-routes", vec![MockBeat::Report(TaskReport { summary: "Five handlers read a body.".into(), items: Some(items.into()), ..Default::default() })]),
        ("handler-refunds", vec![red(), red()]),
        ("check-handler-orders", vec![MockBeat::Report(finding("An empty body still panics", "src/handlers/orders.rs:41", "curl -d '' /orders: the worker thread panicked at orders.rs:41"))]),
        ("reviewer:1", vec![MockBeat::Report(finding("A body over 1 MB hangs the router", "src/router.rs:88", "curl -d @2mb.json /orders: no answer after 30 s"))]),
        ("reviewer:2", vec![MockBeat::Stands("The big body still hangs.".into())]),
    ]
}
