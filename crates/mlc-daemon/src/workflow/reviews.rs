//! Reviews (docs/specs/pragma-engine.md §7): the glue between `mlc_protocol::workflow::review`, which decides who looks
//! and what comes of it, and the record, the agents and their working copies.
//!
//! * [`step`] and [`close`] run one step of the machine on the record, in one write.
//!   Nothing is told twice: the step that sends work back also moves its task on, and writes down what its agent is told.
//! * [`prepare`] puts what was changed into the copy of an agent that looks. Its branch is never merged.
//! * [`form`] and [`file`] are the two halves of `finish_task` for an agent of a workflow: what it is asked for, and the
//!   check of what it gave. A refusal is the tool's answer, so the agent completes its report in the same turn.

use super::run::{Step, closing};
use super::{Live, Record, Run, changes, hands, land, live};
use crate::core::{Core, blocking, vcs_err};
use anyhow::{Result, bail};
use mlc_agent::AgentCtx;
use mlc_agent::swarm::CHANGES_FILE;
use mlc_protocol::pragma::PragmaSettings;
use mlc_protocol::workflow::faults::TaskFault;
use mlc_protocol::workflow::review::{self, Effect, Limits};
use mlc_protocol::*;
use std::sync::Arc;

/// Messages of its room in which an agent that looks must have opened a file or run a command.
const LOOKED_IN: u32 = 200;
/// Calls that show nothing of the work.
const NO_LOOK: &[&str] = &["finish_task", "TodoWrite", "update_plan", "set_status"];

fn settings(core: &Core) -> PragmaSettings { PragmaSettings::read(|k| core.store.get_setting(k).ok().flatten()) }

/// What bounds a review now. Agents the plan still waits for have their place already.
fn limits(set: &PragmaSettings, r: &Record) -> Limits {
    let waiting = r.status.tasks().filter(|t| t.state == TaskState::Waiting).count();
    let used = r.status.spend.agents as usize + waiting;
    Limits { rounds: set.review_rounds, agents: usize::from(set.max_agents).saturating_sub(used) }
}

/// Run one step of the machine on the record. The plan is only written again when it changed.
fn on_record<T>(set: &PragmaSettings, r: &mut Record, f: impl FnOnce(&mut WorkflowSpec, &mut WorkflowStatus, &mut Ledger, &mut Limits) -> T) -> T {
    let mut limits = limits(set, r);
    let mut spec = (*r.spec).clone();
    let out = f(&mut spec, &mut r.status, &mut r.ledger, &mut limits);
    if *r.spec != spec {
        r.spec = Arc::new(spec);
    }
    out
}

/// The tasks in [`TaskStep::Review`]: start their looks, and decide when all who look have ended.
pub(super) fn step(core: &Core, live: &Live) -> Step {
    let state = |r: &Record| -> Vec<(String, TaskStep, Option<TaskReview>)> {
        r.status.tasks().filter(|t| t.state == TaskState::Running && t.step == TaskStep::Review).map(|t| (t.name.clone(), t.step, t.review.clone())).collect()
    };
    let before = live.read(state);
    // While mlcd stops or waits for an update nobody can be told what was found.
    if before.is_empty() || closing(core) || crate::quiesce::is_quiesced(core) {
        return Step::Idle;
    }
    let tasks = live.read(|r| r.spec.task_count());
    let set = settings(core);
    let effects = live.change(core, |r| {
        let effects = on_record(&set, r, review::step);
        for e in &effects {
            let Effect::SendBack { task, .. } = e else { continue };
            // An agent that is off is brought back by who watches it, and finds this in its room.
            let words = r.words("", |v| v.send_back(task));
            let note = r.task(task).and_then(|t| t.note.clone()).unwrap_or_default();
            r.send_back(task, words, &note);
        }
        // Whose work it is now: the owner may have another one do it before what follows is written down.
        let with_agent = |e: Effect| {
            let (Effect::SendBack { task, .. } | Effect::Stands { task, .. }) = &e;
            (r.runs.get(task).map(|x| x.agent), e)
        };
        effects.into_iter().map(with_agent).collect::<Vec<_>>()
    });
    let changed = !effects.is_empty() || live.read(|r| r.spec.task_count() != tasks || state(r) != before);
    for (agent, e) in effects {
        match e {
            Effect::SendBack { task, ids } => tracing::info!("workflow {}: {} goes back to the agent of {task}", live.id, ids.join(", ")),
            Effect::Stands { task, ids } => {
                let why = live.read(|r| stands(&r.ledger, &ids));
                tracing::info!("workflow {}: {} stands against {task} after the last look", live.id, ids.join(", "));
                hands::fault(core, live, &task, agent, TaskFault::Refuted, &why);
            }
        }
    }
    if changed { Step::Changed } else { Step::Idle }
}

/// Why findings stand against a task: they were seen again, or nobody could see whether they are gone.
fn stands(ledger: &Ledger, ids: &[String]) -> String {
    let (claimed, seen): (Vec<&LedgerItem>, Vec<&LedgerItem>) = ids.iter().filter_map(|id| ledger.item(id)).partition(|i| i.state == FindingState::Claimed);
    let list = |l: &[&LedgerItem]| l.iter().map(|i| format!("{} ({})", i.title, i.id)).collect::<Vec<_>>().join("; ");
    let mut why = Vec::new();
    if !seen.is_empty() {
        why.push(format!("Still there after the last look: {}", list(&seen)));
    }
    if !claimed.is_empty() {
        why.push(format!("Proved, its author says that it is settled, and no fresh agent could look again: {}", list(&claimed)));
    }
    why.join(". ")
}

/// Every task has ended: the review of the whole result, or the repairs after one. True: tasks were added, go on.
pub(super) fn close(core: &Core, live: &Live) -> bool {
    let set = settings(core);
    live.change(core, |r| on_record(&set, r, review::close))
}

/// Before the first message of an agent that looks: what was changed, as [`CHANGES_FILE`] at the top of its copy. Its
/// branch was just made from the work it looks at, so the file says exactly what its copy has.
pub(super) async fn prepare(core: &Arc<Core>, live: &Live, task: &str, info: &AgentInfo) {
    let Some((role, base, into)) = live.read(|r| Some((r.task_spec(task)?.role, r.base, r.owner))) else { return };
    if !role.looks() {
        return;
    }
    let wrote = async {
        let into = core.agent_info(into)?.branch;
        let (repo, branch) = (core.cat_rt(info.category)?, info.branch.clone());
        let (from, head) = blocking(move || {
            let head = repo.repo.head(&branch).map_err(vcs_err)?;
            let own = || repo.repo.head(&into).and_then(|o| repo.repo.merge_base(&o, &head)).map_err(vcs_err);
            Ok((if role == TaskRole::Reviewer { base.map_or_else(own, Ok)? } else { own()? }, head))
        })
        .await?;
        changes::write_diff(core, info.category, from, head, &info.workdir.join(CHANGES_FILE)).await
    };
    if let Err(e) = wrote.await {
        // It can still look: its copy has the work, and the history tools show the changes.
        tracing::warn!("workflow {}: what {} looks at could not be written down: {}", live.id, info.spec.name, e.message);
    }
}

// ───────────────────────────────── finish_task ─────────────────────────────────

/// `finish_task`: what it asks of this agent besides a summary. The same for the agent's whole life.
pub(crate) fn form(core: &Core, ctx: &AgentCtx) -> Option<TaskForm> {
    let role = core.agent_info(ctx.agent).ok()?.meta.workflow?;
    live(core, &role.id)?.read(|r| Some(TaskForm::of(&r.spec, r.task_spec(&role.task)?)))
}

/// `finish_task`: check the report and keep it until the agent's turn ends (`Run::filed`). The error is for the agent. A
/// finish that is not for its task (that is over, or it answers a person or its orchestrator's question) passes as it is.
pub(crate) fn file(core: &Core, ctx: &AgentCtx, report: &TaskReport) -> Result<()> {
    let Ok(info) = core.agent_info(ctx.agent) else { return Ok(()) };
    let Some(role) = &info.meta.workflow else { return Ok(()) };
    let Some(live) = live(core, &role.id) else { return Ok(()) };
    let task = role.task.as_str();
    let open = live.change(core, |r| {
        let run = r.runs.get(task).filter(|x| x.agent == ctx.agent)?.clone();
        // The owner had stopped it, and a message of his has it go on.
        hands::resume(r, task);
        let t = r.task(task).filter(|t| r.may_report(t))?;
        Some((t.role.looks(), run.combining.as_ref().map(|c| c.merge.clone()), r.runs.get(task).cloned().unwrap_or(run)))
    });
    let Some((looks, merge, run)) = open else { return Ok(()) };
    if answers_somebody(core, &info, &run) {
        live.change(core, |r| {
            if let Some(x) = r.runs.get_mut(task) {
                x.filed = None;
            }
        });
        return Ok(());
    }
    let checked = check(core, live.as_ref(), &info, task, report, looks, merge);
    // The same agent that is refused again and again is a loop (`hands`).
    let loops = live.change(core, |r| {
        let Some(x) = r.runs.get_mut(task) else { return false };
        match &checked {
            Ok(()) => {
                x.filed = Some(report.clone());
                x.helped.accepted();
                false
            }
            Err(e) => x.helped.refuse(&format!("{e:#}")),
        }
    });
    if loops {
        live.wake.notify_one();
    }
    checked
}

/// Is this the report its task needs? The error is for the agent.
fn check(core: &Core, live: &Live, info: &AgentInfo, task: &str, report: &TaskReport, looks: bool, merge: Option<String>) -> Result<()> {
    if report.gave_up().is_none() {
        if looks && !has_looked(core, info) {
            bail!("You have not opened a file or run a command: what you report is what you saw yourself. Look at the work first, then call finish_task again.");
        }
        if let Some(m) = merge.filter(|m| land::is_open(core, info.category, m)) {
            bail!("The merge `{m}` into your branch is not finished, so your report would be about half of the work. Decide the files that are left (merge_conflicts, resolve_conflict), call finish_merge, run your check on the combined state, then call finish_task again. If both changes cannot be right, start `summary` with \"FAILED:\" and say what contradicts what.");
        }
    }
    live.read(|r| {
        let Some(form) = r.task_spec(task).map(|t| TaskForm::of(&r.spec, t)) else { return Ok(()) };
        form.check_again(&r.ledger.given(task), &r.ledger.answered_by(task), report)
    })
    .map_err(|e| anyhow::anyhow!("{e}"))
}

/// The turn that runs was started by a message of a person or of another agent, not by its task or the engine.
fn answers_somebody(core: &Core, info: &AgentInfo, run: &Run) -> bool {
    let Some(id) = core.agent_rt(info.id).and_then(|rt| rt.handle.current_input()).filter(|id| *id != run.message) else { return false };
    match core.store.get_message(id) {
        Ok(Some(m)) if m.author == Author::Human => !hands::goes_on_by(core, info, run, id),
        Ok(Some(m)) => m.author != Author::System,
        _ => false,
    }
}

/// It made a call that can show it something of the work.
fn has_looked(core: &Core, info: &AgentInfo) -> bool {
    core.history(info.room, None, LOOKED_IN).is_ok_and(|all| {
        let calls = all.iter().filter(|m| m.author == Author::Agent(info.id)).flat_map(|m| &m.parts);
        calls.into_iter().any(|p| matches!(p, Part::ToolCall { name, .. } if !NO_LOOK.iter().any(|n| name.ends_with(n))))
    })
}
