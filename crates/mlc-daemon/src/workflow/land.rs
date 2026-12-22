//! A worker's branch goes into the orchestrator's branch (docs/specs/pragma-engine.md §5). The merge itself, who is asked
//! and what a working copy does live in [`crate::merges`]; this is the engine's side of it, in the engine's words.
//!
//! * [`step`] merges the next finished worker, and watches a merge that waits for decisions.
//! * [`integrate`] can be called again at any time (after a restart, after the orchestrator was brought online): work
//!   that is on the branch already is [`Integrated::Nothing`], a merge that waits already is the same
//!   [`Integrated::Waiting`], and an orchestrator that was not told about it yet is told then.
//! * Nobody's work is overwritten: a merge moves the orchestrator's branch only. Its working copy follows when it is
//!   idle and clean; uncommitted edits stay as they are and are merged by its next commit.
//! * [`merge_state`] is decided from the repository, never from an event, so a restart ends in the same place.

use super::hands::{Off, failed, has_cards, online, say};
use super::run::{Mem, SAFETY, SETTLE, Wait, closing};
use super::{LeftMerge, Live, Merging, Record, Run, text};
use crate::core::{Core, blocking, vcs_err};
use crate::merges::{self, WorkerMerge};
use crate::routing::at_name;
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::*;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// Paths named in one note.
const NAMED: usize = 8;
/// Times the orchestrator is told to go on with a merge.
const MAX_NUDGES: u8 = 2;
/// The longest wait for a decision.
const WAIT_MS: Millis = 24 * 60 * 60_000;

pub(super) enum Merged {
    /// Every finished worker of the phase is in the orchestrator's branch.
    All,
    /// Something changed: look again.
    Again,
    Waits(Wait, Duration),
}

/// The merge that waits is no longer waited for. It stays open in the project, and the report has to say so.
pub(super) fn leave_merge(r: &mut Record) {
    if let Some(m) = r.merge.take() {
        r.left_merges.push(LeftMerge { task: m.task, id: m.id });
    }
}

/// The heads of these branches now (one that cannot be read is left out).
pub(super) async fn heads(core: &Arc<Core>, category: CategoryId, branches: Vec<String>) -> HashMap<String, ChangesetId> {
    let Ok(cat) = core.cat_rt(category) else { return HashMap::new() };
    blocking(move || Ok(branches.into_iter().filter_map(|b| cat.repo.head(&b).ok().map(|h| (b, h))).collect())).await.unwrap_or_default()
}

/// It works on something, or a message waits for it.
fn at_work(core: &Core, agent: AgentId) -> bool {
    core.agent_rt(agent).is_some_and(|rt| rt.handle.queued() || rt.handle.info().state.lifecycle() == Lifecycle::Busy)
}

/// The tasks that are done and merged whose worker went on after that (somebody asked it for more): what it does then
/// is on its branch only.
async fn gone_on(core: &Arc<Core>, r: &Record) -> Vec<(String, bool)> {
    let merged: Vec<(&String, &Run)> = r.runs.iter().filter(|(n, x)| x.merged && x.merged_head.is_some() && matches!(r.task(n).map(|t| &t.state), Some(TaskState::Done { .. }))).collect();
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

/// The work of a finished task, `head` of its branch, did not get into the orchestrator's branch. `again`: its task had,
/// and this is what its worker did after it.
fn not_merged(r: &mut Record, task: &str, why: &str, head: Option<ChangesetId>, again: bool) {
    r.merge = None;
    if again {
        // The task stays done. Not tried a second time: the same would come of it.
        if let Some(x) = r.runs.get_mut(task) {
            x.merged_head = head;
            let note = format!("What {} did after its task is only on its own branch {}: {why}", at_name(&x.name), x.branch);
            r.status.notes.push(note);
        }
        return;
    }
    if let Some(t) = r.task_mut(task) {
        let said = match &t.state {
            TaskState::Done { summary } => format!(" It had reported: {summary}"),
            _ => String::new(),
        };
        t.state = failed(text::clip(&format!("{why}{said}"), super::SUMMARY_CHARS));
    }
}

fn merged(r: &mut Record, task: &str, head: Option<ChangesetId>) {
    r.merge = None;
    if let Some(x) = r.runs.get_mut(task) {
        x.merged = true;
        x.merged_head = head;
    }
}

/// Files the worker wrote with its file tools that are in its working copy and on no commit, because the project
/// ignores them: its result says "done", and nobody gets them.
async fn unrecorded(core: &Arc<Core>, worker: &AgentInfo) -> Vec<String> {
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

/// Merge the next finished worker of the phase into the orchestrator's branch, in the order of the spec; then what
/// workers did after their tasks, when they are at rest again.
pub(super) async fn merge(core: &Arc<Core>, live: &Live, mem: &mut Mem, owner: &AgentInfo) -> Merged {
    let r = live.read(Record::clone);
    if let Some(m) = &r.merge {
        return merge_waits(core, live, mem, owner, &r, m).await;
    }
    let mut next = r.now().iter().filter(|t| matches!(t.state, TaskState::Done { .. })).find_map(|t| r.runs.get(&t.name).filter(|x| !x.merged).map(|x| (t.name.clone(), x)));
    if next.is_none() {
        next = gone_on(core, &r).await.into_iter().find(|(_, busy)| !busy).and_then(|(n, _)| r.runs.get(&n).map(|x| (n, x)));
    }
    let Some((task, run)) = next else { return Merged::All };
    if crate::quiesce::is_quiesced(core) {
        let text = "The work of this phase is merged after the restart for an update.".to_string();
        return Merged::Waits(Wait { kind: WaitKind::Room, text, agent: None, merge: None, account: false }, SAFETY);
    }
    let (again, there) = (run.merged, core.agent_info(run.agent));
    let missing = match &there {
        Ok(w) if !again => unrecorded(core, w).await,
        _ => Vec::new(),
    };
    // A worker that was removed after it finished: its branch is still there.
    let worker = there.unwrap_or_else(|_| AgentInfo {
        id: run.agent,
        branch: run.branch.clone(),
        spec: AgentSpec { name: run.name.clone(), ..owner.spec.clone() },
        ..owner.clone()
    });
    // Read before the merge: what is committed while it runs counts as not merged, and is looked at again.
    let head = heads(core, owner.category, vec![run.branch.clone()]).await.remove(&run.branch);
    let out = integrate(core, owner, &worker).await;
    if matches!(out, Integrated::Refused { .. }) && closing(core) {
        return Merged::Again;
    }
    live.change(core, |r| {
        match out {
            Integrated::Done | Integrated::Nothing => merged(r, &task, head),
            Integrated::Waiting { merge } => r.merge = Some(Merging { task: task.clone(), id: merge, nudges: 0, told_decided: false, since_ms: now_ms(), head, again }),
            Integrated::Refused { why } => not_merged(r, &task, &why, head, again),
        }
        if !missing.is_empty()
            && let Some(x) = r.runs.get_mut(&task)
        {
            r.status.notes.push(text::unrecorded_note(&x.name, &missing, NAMED));
            x.unrecorded = missing;
        }
    });
    Merged::Again
}

/// The pending merge itself, or the one that took its place.
async fn pending(core: &Arc<Core>, category: CategoryId, id: &str, into: &str, from: &str) -> Option<PendingMerge> {
    let cat = core.cat_rt(category).ok()?;
    let all = blocking(move || Ok(cat.repo.pending_merges().map_err(vcs_err)?.into_iter().map(crate::merges::present).collect::<Vec<_>>())).await.ok()?;
    let of = |m: &&PendingMerge| m.into == into && m.from.as_deref() == Some(from);
    all.iter().find(|m| m.id == id).or_else(|| all.iter().find(of)).cloned()
}

/// A merge waits for decisions: is it over, and does the orchestrator know that it is waited for?
async fn merge_waits(core: &Arc<Core>, live: &Live, mem: &mut Mem, owner: &AgentInfo, r: &Record, m: &Merging) -> Merged {
    let (c, category, id) = (core.clone(), owner.category, m.id.clone());
    let state = tokio::task::spawn_blocking(move || merge_state(&c, category, &id)).await.unwrap_or(MergeState::Open);
    match state {
        MergeState::Finished => {
            live.change(core, |r| merged(r, &m.task, m.head));
            return Merged::Again;
        }
        MergeState::Abandoned => {
            live.change(core, |r| not_merged(r, &m.task, "its merge into your branch was abandoned, so its work is only on its own branch.", m.head, m.again));
            return Merged::Again;
        }
        MergeState::Open if now_ms().saturating_sub(m.since_ms) > WAIT_MS => {
            live.change(core, |r| {
                leave_merge(r);
                not_merged(r, &m.task, "its merge into your branch waited 24 hours for a decision.", m.head, m.again);
            });
            return Merged::Again;
        }
        MergeState::Open => {}
    }
    let Some(run) = r.runs.get(&m.task) else {
        live.change(core, |r| not_merged(r, &m.task, "its worker is not known", m.head, m.again));
        return Merged::Again;
    };
    let waiting = pending(core, owner.category, &m.id, &owner.branch, &run.branch).await;
    let files: Vec<String> = waiting.iter().flat_map(|p| p.undecided()).map(|f| f.path.clone()).collect();
    let asked = waiting.iter().flat_map(|p| p.undecided()).any(|f| f.question.is_some());
    let decided = waiting.is_some() && files.is_empty();
    let shown = waiting.map_or_else(|| m.id.clone(), |p| p.id);
    let words = match files.len() {
        0 => format!("Merging {} into your branch is decided and has to be finished.", at_name(&run.name)),
        1 => format!("Merging {} into your branch needs a decision on 1 file.", at_name(&run.name)),
        n => format!("Merging {} into your branch needs a decision on {n} files.", at_name(&run.name)),
    };
    let wait = |kind: WaitKind, after: Duration| Merged::Waits(Wait { kind, text: words.clone(), agent: Some(run.agent), merge: Some(shown.clone()), account: false }, after);
    // It was told twice, or it asked: only the owner moves it now. When the owner has decided the last file it is told
    // once more, since finishing the merge is all that is left.
    if asked || (m.nudges >= MAX_NUDGES && (!decided || m.told_decided)) {
        return wait(WaitKind::Owner, SAFETY);
    }
    if crate::quiesce::is_quiesced(core) {
        return wait(WaitKind::Merge, SAFETY);
    }
    match core.effective_state(owner).lifecycle() {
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
    live.change(core, |r| {
        if let Some(m) = &mut r.merge {
            m.nudges = m.nudges.saturating_add(1);
            m.told_decided |= decided;
        }
    });
    mem.idle.remove(&owner.id);
    if let Ok(o) = core.agent_info(owner.id) {
        say(core, &o, &text::merge_reminder(r, &run.name, &shown, &files));
    }
    wait(WaitKind::Merge, SAFETY)
}

// ───────────────────────────────── one branch into another ─────────────────────────────────

/// What became of a worker's branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Integrated {
    /// Its work is on the orchestrator's branch now.
    Done,
    /// It had nothing the orchestrator's branch does not have (no commits, or merged before).
    Nothing,
    /// Files need a decision; the orchestrator was asked for it. Nothing has moved. See [`merge_state`].
    Waiting { merge: String },
    /// It could not be merged and nothing has moved. `why` is for the orchestrator: what happened and what to do.
    Refused { why: String },
}

/// Where a merge that had to wait ([`Integrated::Waiting`]) is now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MergeState {
    /// Still waiting for decisions, or for its finish (also as a newer merge that took its place).
    Open,
    /// The worker's work is on the orchestrator's branch.
    Finished,
    /// Somebody abandoned it: the work is on the worker's branch only.
    Abandoned,
}

/// Merge `worker`'s branch into `owner`'s (the orchestrator's) branch.
pub(crate) async fn integrate(core: &Arc<Core>, owner: &AgentInfo, worker: &AgentInfo) -> Integrated {
    let who = crate::routing::at_name(&worker.spec.name);
    if owner.category != worker.category {
        return Integrated::Refused { why: format!("{who} works in another project; its branch cannot be merged into yours.") };
    }
    if owner.branch == worker.branch {
        return Integrated::Nothing;
    }
    match merges::merge_worker(core, owner, &worker.branch, message(core, owner, worker)).await {
        Ok(WorkerMerge::Landed) => Integrated::Done,
        Ok(WorkerMerge::UpToDate) => Integrated::Nothing,
        Ok(WorkerMerge::Waits(merge)) => Integrated::Waiting { merge },
        Err(e) => {
            tracing::warn!("workflow: {:?} could not be merged into {:?}'s branch: {}", worker.id, owner.id, e.message);
            Integrated::Refused {
                why: format!(
                    "The branch `{}` of {who} could not be merged into your branch `{}`: {}. Your branch and your files are as they were, and its work is still on its own branch: tell the owner, who can merge it.",
                    worker.branch,
                    owner.branch,
                    e.message.trim_end_matches('.'),
                ),
            }
        }
    }
}

/// Where the waiting merge `merge` of [`integrate`] is now.
pub(crate) fn merge_state(core: &Core, category: CategoryId, merge: &str) -> MergeState {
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

/// The message of the merge: "{phase}: {task} (workflow {name})", as far as the worker's place in its workflow is known.
fn message(core: &Core, owner: &AgentInfo, worker: &AgentInfo) -> String {
    let Some(role) = crate::tuning::load_meta(core, worker.id).workflow else {
        return format!("merge {} into {}", worker.branch, owner.branch);
    };
    let status = core.store.get_setting(&format!("workflow.{}", role.id)).ok().flatten().and_then(|mut r| serde_json::from_value::<WorkflowStatus>(r.get_mut("status")?.take()).ok());
    let phase = status.as_ref().and_then(|s| s.phases.iter().find(|p| p.tasks.iter().any(|t| t.name == role.task)));
    match (&status, phase) {
        (Some(s), Some(p)) => format!("{}: {} (workflow {})", p.name, role.task, s.name),
        _ => format!("{} ({})", role.task, crate::routing::at_name(&worker.spec.name)),
    }
}
