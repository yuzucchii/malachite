//! A worker's branch goes into the orchestrator's branch (docs/specs/pragma-engine.md §5). The merge itself, who is asked
//! and what a working copy does live in [`crate::merges`]; this is the engine's side of it, in the engine's words.
//!
//! * [`step`] looks at every task in [`TaskStep::Merge`], one merge at a time and in the order of the plan.
//! * **Whoever comes second combines, on its own branch** ([`combine`]): the newest state of the orchestrator's branch is
//!   merged into the worker's, the worker decides the files, its check runs again on the combined state, and only then
//!   its work is merged. So the orchestrator's branch gets no state that nobody has checked, and the orchestrator is
//!   not woken. The same way goes work that changed the same files as others without a conflict of lines, when it has a
//!   check: two changes that fit line by line can still be wrong together.
//! * What two rounds did not settle waits for the orchestrator ([`waits`]), then for the owner. It holds up only what
//!   needs that task.
//! * Nobody's work is overwritten: a merge moves the orchestrator's branch only. Its working copy follows when it is
//!   idle and clean; uncommitted edits stay as they are and are merged by its next commit.
//! * Everything is decided from the repository and the rooms, never from an event, and can be done again: after a restart
//!   it ends in the same place.

use super::hands::{self, Off, failed, has_cards, online, say};
use super::run::{BRIEF, Mem, SAFETY, SETTLE, Step, Wait, closing};
use super::{Combining, LeftMerge, Live, Merging, Record, Run, ask};
use crate::core::{Core, RpcResult, blocking, vcs_err};
use crate::merges::{self, Brought, WorkerMerge};
use crate::routing::at_name;
use mlc_agent::swarm;
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::mention::MentionRole;
use mlc_protocol::workflow::MAX_STATUS_TEXT;
use mlc_protocol::workflow::clip;
use mlc_protocol::workflow::faults::{TaskFault, Trouble, trouble_of};
use mlc_protocol::*;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Times the orchestrator is told to go on with a merge.
const MAX_NUDGES: u8 = 2;
/// How the message that asks a worker to combine begins ([`swarm::conflict`]): the rounds are counted in its room.
const ROUND_WORDS: &str = "Your work is finished, but others were merged first";
/// How the change on a worker's branch begins that brings the newest state of the orchestrator's.
const COMBINE: &str = "Combine with what was merged before";
/// What a task shows while it is checked with what others changed meanwhile.
const TOGETHER: &str = "checked again together with what was merged before";
/// Changes of a worker's branch in which that one is looked for.
const RECENT: usize = 60;

/// Merges that were refused: how often, and when the next try is due (`SwarmTimes::not_merged`; a restart starts counting
/// again).
static REFUSED: Mutex<Vec<(WorkflowId, String, usize, Instant)>> = Mutex::new(Vec::new());

/// Tasks that need a decision of the orchestrator while it still decides another merge: the task, and that merge. One at a
/// time is asked for, and their turn comes when that one is over. (After a restart they are found again.)
static BEHIND: Mutex<Vec<(WorkflowId, String, String)>> = Mutex::new(Vec::new());

/// What came of looking at one merge.
enum Look {
    /// Something changed: look again.
    Again,
    Waits(Wait, Duration),
}

// ───────────────────────────────── one look ─────────────────────────────────

/// The tasks whose work is on its way into the orchestrator's branch.
pub(super) async fn step(core: &Arc<Core>, live: &Live, mem: &mut Mem, owner: &AgentInfo) -> Step {
    if tidy(core, live).await {
        return Step::Changed;
    }
    let r = live.read(Record::clone);
    let mut soon = SAFETY;
    for t in r.status.tasks().filter(|t| in_merge(t)) {
        let Some((run, c)) = r.runs.get(&t.name).and_then(|x| Some((x, x.combining.as_ref()?))) else { continue };
        match combining(core, live, mem, &r, &t.name, run, c).await {
            Step::Changed => return Step::Changed,
            Step::Soon(d) => soon = soon.min(d),
            Step::Idle => {}
        }
    }
    if let Some(m) = &r.merge {
        match waits(core, live, mem, owner, &r, m).await {
            Look::Again => return Step::Changed,
            Look::Waits(w, d) => {
                mem.waits.push(w);
                soon = soon.min(d);
            }
        }
    }
    let waiting = r.merge.as_ref().map(|m| m.task.as_str());
    let its_turn = |t: &str| waiting != Some(t) && !behind(&live.id, t, r.merge.as_ref());
    let mut next = None;
    for t in r.status.tasks().filter(|t| in_merge(t) && its_turn(&t.name)) {
        match r.runs.get(&t.name) {
            Some(x) if x.combining.is_some() => {}
            _ => match due_in(&live.id, &t.name) {
                Some(d) => {
                    let who = r.runs.get(&t.name);
                    let text = format!("Merging {} into your branch did not work and is tried again.", who.map_or_else(|| t.name.clone(), |x| at_name(&x.name)));
                    mem.waits.push(Wait { kind: WaitKind::Merge, text, agent: who.map(|x| x.agent), merge: None, account: false });
                    soon = soon.min(d);
                }
                None => {
                    next = Some(t.name.clone());
                    break;
                }
            },
        }
    }
    // Then what older records ended before it was merged, and what workers did after their tasks, once they rest.
    let done = |t: &&TaskStatus| t.is_done() && its_turn(&t.name) && r.runs.get(&t.name).is_some_and(|x| !x.merged && x.combining.is_none()) && !r.task_spec(&t.name).is_some_and(TaskSpec::reports_only);
    if next.is_none() {
        next = r.status.tasks().find(done).map(|t| t.name.clone());
    }
    if next.is_none() && waiting.is_none() {
        next = gone_on(core, &r).await.into_iter().find(|(_, busy)| !busy).map(|(n, _)| n);
    }
    let Some(task) = next else { return if soon < SAFETY { Step::Soon(soon) } else { Step::Idle } };
    if crate::quiesce::is_quiesced(core) {
        let text = "What is finished is merged after the restart for an update.".to_string();
        mem.waits.push(Wait { kind: WaitKind::Room, text, agent: r.runs.get(&task).map(|x| x.agent), merge: None, account: false });
        return Step::Soon(SAFETY);
    }
    if closing(core) {
        return Step::Soon(SAFETY);
    }
    bring_in(core, live, owner, &r, &task).await;
    Step::Changed
}

fn in_merge(t: &TaskStatus) -> bool { t.state == TaskState::Running && t.step == TaskStep::Merge }

/// Merge the work of `task`, or send it to who combines it.
async fn bring_in(core: &Arc<Core>, live: &Live, owner: &AgentInfo, r: &Record, task: &str) {
    let open = r.task(task).is_some_and(in_merge);
    let Some(run) = r.runs.get(task) else {
        hands::fault(core, live, task, None, TaskFault::NotMerged, "its agent is not known");
        return;
    };
    // mlcd went away while the newest state was merged into its branch, and what came of that was not written down. When it
    // is there, both together are checked first, as they would have been.
    if open && run.bringing {
        let conflicts = pending(core, owner.category, "", &run.branch, None).await.is_some();
        live.change(core, |r| {
            if let Some(x) = r.runs.get_mut(task) {
                x.bringing = false;
            }
            if let Some(t) = r.task_mut(task).filter(|_| !conflicts) {
                (t.step, t.note) = (TaskStep::Check, Some(TOGETHER.into()));
            }
        });
        return;
    }
    let head = heads(core, owner.category, vec![run.branch.clone()]).await.remove(&run.branch);
    if open && r.task_spec(task).is_some_and(TaskSpec::reports_only) {
        return live.change(core, |r| {
            // Who looks changes its copy as it likes; one that was asked for a report and wrote files may not know.
            let changed = r.task(task).filter(|t| !t.role.looks()).and_then(|t| t.changed.as_ref()).map_or(0, |c| c.files);
            if changed > 0 {
                r.status.notes.push(format!("{} was asked for a report only and changed {changed} file{}: they are on its branch {} and were not merged.", at_name(&run.name), if changed == 1 { "" } else { "s" }, run.branch));
            }
            landed(r, task, head);
        });
    }
    let there = core.agent_info(run.agent).ok().filter(|i| i.meta.fired.is_none());
    // Its own words say that nothing can be combined: it is not asked again.
    let gave_up = run.report.as_ref().is_some_and(|x| x.gave_up().is_some());
    let combines = match &there {
        Some(w) if open && !gave_up => rounds(core, w) < core.cfg.swarm.combines,
        _ => false,
    };
    // A worker that was removed after it finished: its branch is still there.
    let worker = there.unwrap_or_else(|| AgentInfo {
        id: run.agent,
        branch: run.branch.clone(),
        spec: AgentSpec { name: run.name.clone(), ..owner.spec.clone() },
        ..owner.clone()
    });
    // (What the judge does for a task that is still open.)
    let missing = if open || run.merged { Vec::new() } else { unrecorded(core, &worker).await };
    if !missing.is_empty() {
        live.change(core, |r| {
            r.status.notes.push(unrecorded_note(&run.name, &missing, 8));
            if let Some(x) = r.runs.get_mut(task) {
                x.unrecorded = missing;
            }
        });
    }
    let checked = r.task_spec(task).is_some_and(|t| t.check.is_some());
    if combines && checked && meets_others(core, owner, &worker).await {
        match combine(core, live, owner, task, &worker).await {
            Ok(true) => return,
            Ok(false) => {}
            Err(e) => return refused(core, live, r, task, &worker, owner, &e, head),
        }
    }
    let message = match r.spec.phase_of(task) {
        Some(i) => format!("{}: {task} (workflow {})", r.spec.phases[i].name, r.spec.name),
        None => format!("{task} (workflow {})", r.spec.name),
    };
    // It has one decision before it at a time.
    let other = r.merge.as_ref().filter(|m| m.task != task);
    match merges::merge_worker(core, owner, &worker.branch, message, !combines && other.is_none()).await {
        Ok(WorkerMerge::Landed | WorkerMerge::UpToDate) => {
            forgive(&live.id, task);
            live.change(core, |r| landed(r, task, head));
        }
        Ok(WorkerMerge::Conflicts(merge)) => {
            // Given up at once: nobody was told of it. The worker gets the other direction.
            let combined = match merges::drop_quietly(core, owner.category, &merge, false).await {
                Ok(()) if !combines => {
                    if let Some(m) = other {
                        let mut all = BEHIND.lock();
                        all.retain(|(w, t, _)| *w != live.id || t != task);
                        all.push((live.id.clone(), task.to_string(), m.id.clone()));
                    }
                    return;
                }
                Ok(()) => combine(core, live, owner, task, &worker).await,
                Err(e) => Err(e),
            };
            if let Err(e) = combined {
                refused(core, live, r, task, &worker, owner, &e, head);
            }
        }
        Ok(WorkerMerge::Waits(merge)) => {
            forgive(&live.id, task);
            let again = !open && run.merged;
            live.change(core, |r| {
                if let Some(t) = r.task_mut(task).filter(|t| in_merge(t)) {
                    t.note = Some("its merge waits for a decision".into());
                }
                r.merge = Some(Merging { task: task.to_string(), id: merge, nudges: 0, told_decided: false, since_ms: now_ms(), head, again });
            });
        }
        Err(e) => refused(core, live, r, task, &worker, owner, &e, head),
    }
}

/// The work of `task` is on the orchestrator's branch (or there was nothing to bring): it is done.
fn landed(r: &mut Record, task: &str, head: Option<ChangesetId>) {
    if r.merge.as_ref().is_some_and(|m| m.task == task) {
        r.merge = None;
    }
    let mut said = String::new();
    if let Some(x) = r.runs.get_mut(task) {
        x.merged = true;
        x.merged_head = head;
        x.combining = None;
        said = x.report.as_ref().map(|r| clip(&r.summary, MAX_STATUS_TEXT)).unwrap_or_default();
    }
    if r.end_task(task, TaskState::Done { summary: said })
        && let Some(t) = r.task_mut(task)
    {
        t.note = None;
    }
}

/// The merge could not be made. That can pass (a full disk, a file that cannot be read): twice again, then it is a fault.
#[allow(clippy::too_many_arguments)]
fn refused(core: &Core, live: &Live, r: &Record, task: &str, worker: &AgentInfo, owner: &AgentInfo, e: &RpcError, head: Option<ChangesetId>) {
    if closing(core) {
        return;
    }
    tracing::warn!("workflow {}: the work of {task} could not be merged: {}", live.id, e.message);
    let again = &core.cfg.swarm.not_merged;
    let tries = {
        let mut all = REFUSED.lock();
        let i = all.iter().position(|(w, t, ..)| *w == live.id && t == task).unwrap_or_else(|| {
            all.push((live.id.clone(), task.to_string(), 0, Instant::now()));
            all.len() - 1
        });
        let n = all[i].2;
        if let Some(d) = again.get(n) {
            (all[i].2, all[i].3) = (n + 1, Instant::now() + *d);
        }
        n
    };
    if tries < again.len() {
        return;
    }
    forgive(&live.id, task);
    let why = format!(
        "The branch `{}` of {} could not be merged into your branch `{}`: {}. Your branch and your files are as they were, and its work is still on its own branch.",
        worker.branch,
        at_name(&worker.spec.name),
        owner.branch,
        e.message.trim_end_matches('.'),
    );
    not_merged(core, live, task, Some(worker.id), &why, head, r.runs.get(task).is_some_and(|x| x.merged));
}

fn forgive(id: &str, task: &str) {
    REFUSED.lock().retain(|(w, t, ..)| w != id || t != task);
    BEHIND.lock().retain(|(w, t, _)| w != id || t != task);
}

/// Its work needs a decision too, and the orchestrator decides `now` first.
fn behind(id: &str, task: &str, now: Option<&Merging>) -> bool { now.is_some_and(|m| BEHIND.lock().iter().any(|(w, t, of)| w == id && t == task && *of == m.id)) }

/// How long until a refused merge is tried again; `None`: now.
fn due_in(id: &str, task: &str) -> Option<Duration> {
    let at = REFUSED.lock().iter().find(|(w, t, ..)| w == id && t == task).map(|x| x.3)?;
    at.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())
}

/// The work of `agent` for a task, `head` of its branch, did not get into the orchestrator's branch. `again`: its task had,
/// and this is what its worker did after it.
fn not_merged(core: &Core, live: &Live, task: &str, agent: Option<AgentId>, why: &str, head: Option<ChangesetId>, again: bool) {
    let open = live.change(core, |r| {
        // Another agent has the task by now (a decision of the owner).
        if !r.has(task, agent) {
            return false;
        }
        if r.merge.as_ref().is_some_and(|m| m.task == task) {
            r.merge = None;
        }
        if again {
            // The task stays done. Not tried a second time: the same would come of it.
            if let Some(x) = r.runs.get_mut(task) {
                x.merged_head = head;
                let note = format!("What {} did after its task is only on its own branch {}: {why}", at_name(&x.name), x.branch);
                r.status.notes.push(note);
            }
            return false;
        }
        let Some(t) = r.task_mut(task) else { return false };
        if let TaskState::Done { summary } = &t.state {
            t.state = failed(clip(&format!("{why} It had reported: {summary}"), super::SUMMARY_CHARS));
            return false;
        }
        true
    });
    if open {
        let said = live.read(|r| r.runs.get(task).and_then(|x| x.report.as_ref()).map(|x| format!(" It had reported: {}", x.summary.trim())));
        hands::fault(core, live, task, agent, TaskFault::NotMerged, &format!("{why}{}", said.unwrap_or_default()));
    }
}

// ───────────────────────────────── the worker combines ─────────────────────────────────

/// Times this agent was asked to combine.
fn rounds(core: &Core, worker: &AgentInfo) -> u8 {
    let told = core.history(worker.room, None, 1_000).map_or(0, |all| all.iter().filter(|m| m.author == Author::System && m.text().starts_with(ROUND_WORDS)).count());
    told.min(usize::from(u8::MAX)) as u8
}

/// The worker changed a file that others changed too since its branch had their work, and it has not combined the two yet.
/// (Once is enough: in a swarm where all change one file nobody would ever land.)
async fn meets_others(core: &Arc<Core>, owner: &AgentInfo, worker: &AgentInfo) -> bool {
    let Ok(cat) = core.cat_rt(owner.category) else { return false };
    let (into, branch, by) = (owner.branch.clone(), worker.branch.clone(), Author::Agent(worker.id));
    let meets = blocking(move || {
        let repo = &cat.repo;
        let (theirs, own) = (repo.head(&into).map_err(vcs_err)?, repo.head(&branch).map_err(vcs_err)?);
        let base = repo.merge_base(&theirs, &own).map_err(vcs_err)?;
        if base == theirs || base == own || repo.log_from(&own, RECENT).map_err(vcs_err)?.iter().any(|c| c.author == by && c.message.starts_with(COMBINE)) {
            return Ok(false);
        }
        let changed = |head: &ChangesetId| merges::changed_paths(repo, &base, head).map(|(came, gone)| came.into_iter().chain(gone).collect::<std::collections::HashSet<String>>());
        Ok(!changed(&theirs)?.is_disjoint(&changed(&own)?))
    });
    meets.await.unwrap_or(false)
}

/// Bring the newest state of the orchestrator's branch into the worker's. Clean: its check runs again on both together.
/// Else it decides the files. False: its branch has all of it already.
async fn combine(core: &Arc<Core>, live: &Live, owner: &AgentInfo, task: &str, worker: &AgentInfo) -> RpcResult<bool> {
    let bringing = |on: bool| {
        live.change(core, |r| {
            if let Some(x) = r.runs.get_mut(task) {
                x.bringing = on;
            }
        })
    };
    bringing(true);
    let brought = merges::bring(core, worker, &owner.branch, format!("{COMBINE} ({})", owner.branch)).await;
    if !matches!(brought, Ok((Brought::Combined | Brought::Waits(_), _))) {
        bringing(false);
    }
    let (got, change) = brought?;
    forgive(&live.id, task);
    // From here on its own changes are what differs from this state.
    let begins = |r: &mut Record, combining: Option<Combining>| {
        if let Some(x) = r.runs.get_mut(task) {
            x.base = Some(change);
            (x.combining, x.bringing) = (combining, false);
        }
    };
    match got {
        Brought::Nothing => Ok(false),
        Brought::Combined => {
            tracing::info!("workflow {}: {task} is checked again together with what was merged before", live.id);
            live.change(core, |r| {
                begins(r, None);
                if let Some(t) = r.task_mut(task) {
                    t.step = TaskStep::Check;
                    t.note = Some(TOGETHER.into());
                }
            });
            Ok(true)
        }
        Brought::Waits(m) => {
            let round = rounds(core, worker) + 1;
            tracing::info!("workflow {}: {task} combines {} file(s) with what was merged before (merge {}, round {round})", live.id, m.files.len(), m.id);
            let words = swarm::conflict(&m.id, &whose(core, &m));
            live.change(core, |r| {
                begins(r, Some(Combining { merge: m.id.clone(), rounds: round, nudges: 0, since_ms: now_ms() }));
                r.send_back(task, words, &combines(&m));
            });
            Ok(true)
        }
    }
}

/// What a task shows while its agent decides this merge.
fn combines(m: &PendingMerge) -> String { format!("combines its work with what was merged before ({})", swarm::ticked(&m.undecided().map(|f| f.path.clone()).collect::<Vec<_>>(), 3)) }

/// The files to decide, and who changed each one on the other side.
fn whose(core: &Core, m: &PendingMerge) -> Vec<(String, String)> {
    m.undecided()
        .map(|f| {
            let change = f.candidate(CandidateSide::Theirs).and_then(|c| c.change.as_ref());
            let who = change.map(|c| {
                let name = match c.author {
                    Author::Agent(id) => core.agent_info(id).map_or_else(|_| "another agent".into(), |i| at_name(&i.spec.name)),
                    Author::Human => "the owner".into(),
                    Author::System => "Malachite".into(),
                };
                format!("{name}: \"{}\"", clip(c.message.lines().next().unwrap_or_default(), 100))
            });
            (f.path.clone(), who.unwrap_or_default())
        })
        .collect()
}

/// A worker that combines: is its merge over? (Its agent is watched like one that works.)
async fn combining(core: &Arc<Core>, live: &Live, mem: &mut Mem, r: &Record, task: &str, run: &Run, c: &Combining) -> Step {
    match state_of(core, r.status.category, &c.merge).await {
        MergeState::Open => {
            // It waits for a place, or the words about it are on their way (`Helped::untold`). Else its room has them, or
            // they went lost.
            if !r.task(task).is_some_and(|t| t.queued)
                && !run.helped.is_owed()
                && let Ok(info) = core.agent_info(run.agent)
                && !merges::was_asked(core, info.room, &c.merge)
                && let Some(m) = pending(core, info.category, &c.merge, &run.branch, None).await
            {
                let words = swarm::conflict(&m.id, &whose(core, &m));
                live.change(core, |r| r.send_back(task, words, &combines(&m)));
                return Step::Changed;
            }
            Step::Idle
        }
        // It lands: the check comes next, with its report or without one once it rests.
        MergeState::Finished => {
            let rests = match core.agent_rt(run.agent) {
                Some(rt) if rt.handle.at_rest() && rt.handle.info().state.lifecycle() != Lifecycle::Busy => mem.settling(run.agent, rt.handle.turn()),
                Some(_) => return Step::Soon(SETTLE),
                None => Duration::ZERO,
            };
            if !rests.is_zero() {
                return Step::Soon(rests.max(BRIEF));
            }
            live.change(core, |r| {
                if let Some(x) = r.runs.get_mut(task) {
                    x.combining = None;
                }
                if let Some(t) = r.task_mut(task).filter(|t| in_merge(t)) {
                    (t.step, t.queued, t.note) = (TaskStep::Check, false, None);
                }
            });
            Step::Changed
        }
        // Somebody gave it up: tried again, as another round.
        MergeState::Abandoned => {
            let base = fork(core, live, &run.branch).await;
            live.change(core, |r| {
                if let Some(x) = r.runs.get_mut(task) {
                    x.combining = None;
                    x.base = base.or(x.base);
                }
                if let Some(t) = r.task_mut(task) {
                    (t.queued, t.note) = (false, None);
                }
            });
            Step::Changed
        }
    }
}

/// Where a worker's branch and the orchestrator's part.
pub(super) async fn fork(core: &Arc<Core>, live: &Live, branch: &str) -> Option<ChangesetId> {
    let owner = core.agent_info(live.read(|r| r.owner)).ok()?;
    let (cat, branch) = (core.cat_rt(owner.category).ok()?, branch.to_string());
    blocking(move || cat.repo.head(&owner.branch).and_then(|a| cat.repo.merge_base(&a, &cat.repo.head(&branch)?)).map_err(vcs_err)).await.ok()
}

/// Rounds that are over because the task went on another way (its agent reported, gave up, was stopped or replaced): the
/// merge into a branch nobody works on any more does not stay open. True: something was changed.
async fn tidy(core: &Arc<Core>, live: &Live) -> bool {
    let over: Vec<(String, AgentId, String, String)> = live.read(|r| {
        let now = r.runs.iter().filter(|(n, _)| !r.task(n).is_some_and(in_merge));
        now.chain(r.past.iter().map(|(n, x)| (n, x))).filter_map(|(n, x)| Some((n.clone(), x.agent, x.branch.clone(), x.combining.as_ref()?.merge.clone()))).collect()
    });
    for (task, agent, branch, merge) in &over {
        let category = live.read(|r| r.status.category);
        let mut base = None;
        if state_of(core, category, merge).await == MergeState::Open {
            let id = pending(core, category, merge, branch, None).await.map_or_else(|| merge.clone(), |m| m.id);
            if let Err(e) = merges::drop_quietly(core, category, &id, true).await {
                tracing::warn!("workflow {}: merge {id} into the branch of {task} stays open: {}", live.id, e.message);
            }
            base = fork(core, live, branch).await;
        }
        live.change(core, |r| {
            let past = r.past.iter_mut().map(|(_, x)| x);
            for x in r.runs.values_mut().chain(past).filter(|x| x.agent == *agent) {
                x.combining = None;
                x.base = base.or(x.base);
            }
        });
    }
    !over.is_empty()
}

// ───────────────────────────────── the orchestrator decides ─────────────────────────────────

/// The merge that waits is no longer waited for. It stays open in the project, and the report has to say so.
pub(super) fn leave_merge(r: &mut Record) {
    if r.status.state.is_finished() {
        REFUSED.lock().retain(|(w, ..)| *w != r.status.id);
        BEHIND.lock().retain(|(w, ..)| *w != r.status.id);
    }
    if let Some(m) = r.merge.take() {
        r.left_merges.push(LeftMerge { task: m.task, id: m.id });
    }
}

/// The pending merge itself, or the one that took its place (`from`: also the branch it comes from has to be this one).
async fn pending(core: &Arc<Core>, category: CategoryId, id: &str, into: &str, from: Option<&str>) -> Option<PendingMerge> {
    let cat = core.cat_rt(category).ok()?;
    let all = blocking(move || Ok(cat.repo.pending_merges().map_err(vcs_err)?.into_iter().map(merges::present).collect::<Vec<_>>())).await.ok()?;
    let of = |m: &&PendingMerge| m.into == into && m.from.is_some() && (from.is_none() || m.from.as_deref() == from);
    all.iter().find(|m| m.id == id).or_else(|| all.iter().find(of)).cloned()
}

/// What the orchestrator reads when a merge of a worker's work waits for it.
fn reminder(workflow: &str, worker: &str, merge: &str, files: &[String]) -> String {
    let what = if files.is_empty() { "every file is decided, it only has to be finished".to_string() } else { format!("a decision is missing for {}", files.iter().map(|f| format!("`{f}`")).collect::<Vec<_>>().join(", ")) };
    format!(
        "Merging {}'s work into your branch waits for you (merge `{merge}`): {what}. What needs it in your workflow \"{workflow}\" waits until it is finished. See the versions with merge_conflicts, decide each file with resolve_conflict, then call finish_merge. If only the owner can decide a file, ask with ask_about_conflict.",
        at_name(worker)
    )
}

/// A merge into the orchestrator's branch waits for decisions: is it over, and does the orchestrator know that it is
/// waited for? It never runs out: two reminders, then the owner is asked.
async fn waits(core: &Arc<Core>, live: &Live, mem: &mut Mem, owner: &AgentInfo, r: &Record, m: &Merging) -> Look {
    match state_of(core, owner.category, &m.id).await {
        MergeState::Finished => {
            mem.ask.tries = 0;
            live.change(core, |r| landed(r, &m.task, m.head));
            return Look::Again;
        }
        MergeState::Abandoned => {
            not_merged(core, live, &m.task, r.runs.get(&m.task).map(|x| x.agent), "Its merge into your branch was abandoned, so its work is only on its own branch.", m.head, m.again);
            return Look::Again;
        }
        MergeState::Open => {}
    }
    let Some(run) = r.runs.get(&m.task) else {
        not_merged(core, live, &m.task, None, "Its agent is not known.", m.head, m.again);
        return Look::Again;
    };
    let waiting = pending(core, owner.category, &m.id, &owner.branch, Some(&run.branch)).await;
    let files: Vec<String> = waiting.iter().flat_map(|p| p.undecided()).map(|f| f.path.clone()).collect();
    let asked = waiting.iter().flat_map(|p| p.undecided()).any(|f| f.question.is_some());
    let decided = waiting.is_some() && files.is_empty();
    let shown = waiting.map_or_else(|| m.id.clone(), |p| p.id);
    let words = match files.len() {
        0 => format!("Merging {} into your branch is decided and has to be finished.", at_name(&run.name)),
        1 => format!("Merging {} into your branch needs a decision on 1 file.", at_name(&run.name)),
        n => format!("Merging {} into your branch needs a decision on {n} files.", at_name(&run.name)),
    };
    let wait = |kind: WaitKind, after: Duration| Look::Waits(Wait { kind, text: words.clone(), agent: Some(run.agent), merge: Some(shown.clone()), account: false }, after);
    let state = core.effective_state(owner);
    let down = matches!(&state, AgentState::Failed { error } if trouble_of(error) == Trouble::Provider);
    // It was told twice, or it asked: only the owner moves it now. When the owner has decided the last file it is told
    // once more, since finishing the merge is all that is left.
    if asked || (!down && !mem.ask.merge_excused && m.nudges >= MAX_NUDGES && (!decided || m.told_decided)) {
        return wait(WaitKind::Owner, SAFETY);
    }
    if crate::quiesce::is_quiesced(core) {
        return wait(WaitKind::Merge, SAFETY);
    }
    // Its provider does not answer: that is tried at its own pace, and nothing it was told counts as ignored.
    if down {
        let next = ask::reach(core, live, mem, owner).await;
        return wait(WaitKind::Merge, if let Err(Step::Soon(d)) = next { d } else { BRIEF });
    }
    match state.lifecycle() {
        Lifecycle::Busy => return wait(WaitKind::Merge, SAFETY),
        Lifecycle::OnlineIdle => {
            let Some(rt) = core.agent_rt(owner.id) else { return wait(WaitKind::Merge, SETTLE) };
            if owner.meta.hold.is_some() {
                return wait(WaitKind::Merge, SAFETY);
            }
            if !rt.handle.at_rest() {
                return wait(WaitKind::Merge, SETTLE);
            }
            if has_cards(core, owner) {
                return wait(WaitKind::Owner, SAFETY);
            }
            let left = mem.settling(owner.id, rt.handle.turn());
            if !left.is_zero() {
                return wait(WaitKind::Merge, left);
            }
        }
        // Off or in error: it is brought back for the decision.
        Lifecycle::Offline | Lifecycle::Error => match online(core, owner.id).await {
            Ok(()) => {}
            Err(Off::Room(_)) => {
                mem.full = true;
                return wait(WaitKind::Merge, SAFETY);
            }
            Err(Off::Failed(why)) => {
                tracing::warn!("workflow {}: {} could not be brought back for merge {}: {why}", live.id, owner.spec.name, m.id);
                live.change(core, |r| {
                    if let Some(m) = &mut r.merge {
                        (m.nudges, m.told_decided) = (MAX_NUDGES, true);
                    }
                });
                return wait(WaitKind::Owner, SAFETY);
            }
        },
    }
    if closing(core) {
        return wait(WaitKind::Merge, SAFETY);
    }
    mem.idle.remove(&owner.id);
    let Ok(o) = core.agent_info(owner.id) else { return wait(WaitKind::Merge, SAFETY) };
    // The same reminder once more, when an outage was in the way of it.
    if std::mem::take(&mut mem.ask.merge_excused)
        && let Some((_, id)) = mem.ask.merge_told.as_ref().filter(|(merge, _)| *merge == m.id)
        && let Ok(Some(msg)) = core.store.get_message(*id)
    {
        core.dispatched.release(msg.id, o.id);
        mem.ask.merge_excused = !core.deliver(&o, &msg, &msg.text(), MentionRole::Routed, Vec::new(), Vec::new());
        return wait(WaitKind::Merge, if mem.ask.merge_excused { SETTLE } else { SAFETY });
    }
    live.change(core, |r| {
        if let Some(m) = &mut r.merge {
            m.nudges = m.nudges.saturating_add(1);
            m.told_decided |= decided;
        }
    });
    mem.ask.merge_told = Some((m.id.clone(), say(core, &o, &reminder(&r.spec.name, &run.name, &shown, &files))));
    wait(WaitKind::Merge, SAFETY)
}

// ───────────────────────────────── work after the task ─────────────────────────────────

/// The heads of these branches now (one that cannot be read is left out).
pub(super) async fn heads(core: &Arc<Core>, category: CategoryId, branches: Vec<String>) -> HashMap<String, ChangesetId> {
    if branches.is_empty() {
        return HashMap::new();
    }
    let Ok(cat) = core.cat_rt(category) else { return HashMap::new() };
    blocking(move || Ok(branches.into_iter().filter_map(|b| cat.repo.head(&b).ok().map(|h| (b, h))).collect())).await.unwrap_or_default()
}

/// It works on something, or a message waits for it.
fn at_work(core: &Core, agent: AgentId) -> bool {
    core.agent_rt(agent).is_some_and(|rt| rt.handle.queued() || rt.handle.info().state.lifecycle() == Lifecycle::Busy)
}

/// The tasks that are done and merged whose worker went on after that (somebody asked it for more): what it does then
/// is on its branch only. (Not the ones that only report: nothing of theirs is merged.)
async fn gone_on(core: &Arc<Core>, r: &Record) -> Vec<(String, bool)> {
    let merges = |n: &str| matches!(r.task(n).map(|t| &t.state), Some(TaskState::Done { .. })) && !r.task_spec(n).is_some_and(TaskSpec::reports_only);
    let merged: Vec<(&String, &Run)> = r.runs.iter().filter(|(n, x)| x.merged && x.merged_head.is_some() && merges(n)).collect();
    let now = heads(core, r.status.category, merged.iter().map(|(_, x)| x.branch.clone()).collect()).await;
    merged
        .into_iter()
        .map(|(n, x)| (n.clone(), at_work(core, x.agent), now.get(&x.branch).is_some_and(|h| Some(*h) != x.merged_head)))
        .filter(|(_, busy, moved)| *busy || *moved)
        .map(|(n, busy, _)| (n, busy))
        .collect()
}

/// The tasks whose worker still does more than its task, or did and that is not merged, when the workflow ends.
pub(super) async fn late(core: &Arc<Core>, r: &Record) -> Vec<String> { gone_on(core, r).await.into_iter().map(|(n, _)| n).collect() }

/// A worker wrote files that no commit records.
fn unrecorded_note(worker: &str, paths: &[String], max: usize) -> String {
    let who = at_name(worker);
    format!("{who} wrote {}, which the project's ignore files leave out: that is on no branch, only in {who}'s working copy. If it is needed, ask {who} (ask_child) to write it to a path that is not ignored.", swarm::ticked(paths, max))
}

/// Files the worker wrote with its file tools that are in its working copy and on no commit, because the project
/// ignores them: its result says "done", and nobody gets them.
pub(super) async fn unrecorded(core: &Arc<Core>, worker: &AgentInfo) -> Vec<String> {
    let mut wrote: Vec<String> = Vec::new();
    for m in core.history(worker.room, None, 200).unwrap_or_default().iter().filter(|m| m.author == Author::Agent(worker.id)) {
        for p in &m.parts {
            let Part::ToolCall { name, input, .. } = p else { continue };
            // Malachite's own tools (also over MCP, with a prefix) and those of the `claude` CLI.
            if !["write_file", "edit_file", "Write", "Edit"].iter().any(|t| name.ends_with(t)) {
                continue;
            }
            let Some(path) = ["path", "file_path"].iter().find_map(|k| input.get(k)?.as_str()) else { continue };
            let path = std::path::Path::new(path);
            let rel = path.strip_prefix(&worker.workdir).unwrap_or(path).to_string_lossy();
            if let Ok(rel) = mlc_vcs::normalize_rel_path(&rel)
                && !wrote.contains(&rel)
            {
                wrote.push(rel);
            }
        }
    }
    let Ok(cat) = core.cat_rt(worker.category) else { return Vec::new() };
    if wrote.is_empty() {
        return wrote;
    }
    let (root, branch) = (worker.workdir.clone(), worker.branch.clone());
    blocking(move || {
        wrote.retain(|p| mlc_vcs::is_ignored(&root, p));
        if !wrote.is_empty() {
            // An ignored file the project has anyway is recorded like any other.
            let on = cat.repo.head(&branch).and_then(|h| cat.repo.list_files(&h)).map_err(vcs_err)?;
            wrote.retain(|p| !on.contains(p));
        }
        Ok(wrote)
    })
    .await
    .unwrap_or_default()
}

// ───────────────────────────────── where a merge is ─────────────────────────────────

/// Where a merge that had to wait is now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MergeState {
    /// Still waiting for decisions, or for its finish (also as a newer merge that took its place).
    Open,
    /// What it brings is on the branch.
    Finished,
    /// Somebody abandoned it.
    Abandoned,
}

fn merge_state(core: &Core, category: CategoryId, merge: &str) -> MergeState {
    match merges::worker_merge_state(core, category, merge) {
        Ok(Some(true)) => MergeState::Finished,
        Ok(Some(false)) => MergeState::Abandoned,
        Ok(None) => MergeState::Open,
        Err(e) => {
            // Not known right now is not "abandoned": the next look tells.
            tracing::warn!("workflow: merge {merge} could not be looked up: {}", e.message);
            MergeState::Open
        }
    }
}

async fn state_of(core: &Arc<Core>, category: CategoryId, merge: &str) -> MergeState {
    let (c, id) = (core.clone(), merge.to_string());
    tokio::task::spawn_blocking(move || merge_state(&c, category, &id)).await.unwrap_or(MergeState::Open)
}

/// Does this merge still wait for decisions or for its finish? (`finish_task` asks.)
pub(super) fn is_open(core: &Core, category: CategoryId, merge: &str) -> bool { merge_state(core, category, merge) == MergeState::Open }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_round_is_recognised_by_its_words_and_a_refused_merge_waits_longer_each_time() {
        // Counted in the worker's room: the words and the count must not come apart.
        assert!(swarm::conflict("m1", &[("a.rs".into(), String::new())]).starts_with(ROUND_WORDS));
        assert!(swarm::conflict("m1", &[]).contains("(merge `m1`)"), "`merges::was_asked` looks for this");
        assert!(due_in("wf", "a").is_none());
        REFUSED.lock().push(("wf".into(), "a".into(), 1, Instant::now() + Duration::from_secs(20)));
        assert!(due_in("wf", "a").is_some_and(|d| d > Duration::from_secs(10)) && due_in("wf", "b").is_none());
        forgive("wf", "a");
        assert!(due_in("wf", "a").is_none());
    }
}
