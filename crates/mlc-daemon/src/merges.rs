//! Merge decisions (`docs/VCS_FINGERPRINT_PLAN.md` §6, milestone F2).
//!
//! A merge the engine cannot finish on its own waits as a pending merge
//! (`mlc_vcs::PendingMerge`). This module is everything mlcd does with them:
//!
//! * the porcelain requests (`PendingMerges`, `Conflicts`, `ResolveFile`,
//!   `ShowVersion`, `FinishMerge`, `AbortMerge`) and the `Merge` request;
//! * the protocol view ([`present`]): every version of a file is shown as the
//!   change that made it (author, message), never as contents. Contents leave
//!   the daemon only through `ShowVersion` ("show code");
//! * events: `MergePending` when a merge starts waiting (or a question is
//!   asked), `MergeResolved` per decision, `MergeFinished` when it lands, is
//!   abandoned or is replaced by a newer merge (plus `Committed` when it lands);
//!   an agent whose raced commit's merge is abandoned is told its changes are
//!   uncommitted edits again;
//! * the merging agent: when a merge involving an agent's branch starts
//!   waiting, the agent gets a system notice asking it to propose a decision
//!   per file (the guideline, `mlc_agent::prompt::MERGE_GUIDELINE`). Agents
//!   act through the `AgentEnv` merge methods ([`agent_merges`] & co.): they
//!   see and decide only merges of their own branch, and finish only merges
//!   into it. Merges into another branch (e.g. `main`) are finished by a
//!   person, who sees the agent's proposals and can change them;
//! * workflows ([`merge_worker`], [`worker_merge_state`], docs/specs/pragma.md
//!   §4.3): a worker's branch goes into its orchestrator's branch between two
//!   phases. The orchestrator is asked for decisions like for any merge into
//!   its branch; the worker, whose task is over, is not woken for them.

use crate::agents::text_message;
use crate::core::{AgentRt, Core, RpcResult, blocking, vcs_err};
use mlc_agent::{AgentCommand, AgentCtx};
use mlc_protocol::*;
use mlc_vcs::{MAIN_BRANCH, MergeChoice, MergeContent, MergeOutcome, MergePick, MergeSide, MergeVersion, Repo};
use std::sync::Arc;

/// Max characters kept of a decision's "why" (one line).
const MAX_WHY: usize = 300;

// ───────────────────────────── protocol view ─────────────────────────────

fn side(s: MergeSide) -> CandidateSide {
    match s {
        MergeSide::Ours => CandidateSide::Ours,
        MergeSide::Theirs => CandidateSide::Theirs,
        MergeSide::Ancestor => CandidateSide::Ancestor,
    }
}

fn vcs_side(s: CandidateSide) -> MergeSide {
    match s {
        CandidateSide::Ours => MergeSide::Ours,
        CandidateSide::Theirs => MergeSide::Theirs,
        CandidateSide::Ancestor => MergeSide::Ancestor,
    }
}

fn kind(c: &MergeContent) -> CandidateKind {
    match c {
        MergeContent::File(_) => CandidateKind::File,
        MergeContent::Missing => CandidateKind::Missing,
        MergeContent::Folder => CandidateKind::Folder,
    }
}

/// The protocol view of a pending merge (no contents, no storage ids).
pub(crate) fn present(m: mlc_vcs::PendingMerge) -> PendingMerge {
    PendingMerge {
        id: m.id,
        into: m.into,
        from: m.from,
        ours: m.ours,
        theirs: m.theirs,
        author: m.author,
        message: m.message,
        created_ms: m.created_ms,
        files: m
            .files
            .into_iter()
            .map(|f| ConflictFile {
                path: f.path,
                candidates: f
                    .candidates
                    .into_iter()
                    .map(|c| ConflictCandidate { side: side(c.side), kind: kind(&c.content), change: c.change })
                    .collect(),
                decision: f.resolution.map(|r| ConflictDecision {
                    pick: match r.pick {
                        MergePick::Side(s) => ConflictPick::Side { side: side(s) },
                        MergePick::Combined => ConflictPick::Combined,
                    },
                    result: kind(&r.result),
                    by: r.by,
                    why: r.why,
                    decided_ms: r.time_ms,
                }),
                question: f.question.map(|q| ConflictQuestion { by: q.by, text: q.text, asked_ms: q.time_ms }),
            })
            .collect(),
        combined: m.premerged,
    }
}

/// One line, trimmed and bounded.
fn one_line(why: &str) -> String {
    let line = why.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    line.chars().take(MAX_WHY).collect()
}

fn file_of<'a>(m: &'a PendingMerge, path: &str) -> RpcResult<&'a ConflictFile> {
    let p = path.trim().trim_start_matches("./").trim_matches('/');
    m.file(p).ok_or_else(|| RpcError::not_found(format!("{p} among the files waiting in merge {}", m.id)))
}

// ───────────────────────────── operations ─────────────────────────────

fn list_blocking(repo: &Repo) -> RpcResult<Vec<PendingMerge>> {
    Ok(repo.pending_merges().map_err(vcs_err)?.into_iter().map(present).collect())
}

fn get_blocking(repo: &Repo, merge: &str) -> RpcResult<PendingMerge> {
    let id = merge.trim();
    repo.pending_merge(id).map(present).map_err(|e| {
        if e.is_not_found() {
            RpcError::not_found(format!("a merge `{id}` waiting for decisions"))
        } else {
            vcs_err(e)
        }
    })
}

/// Decide (or un-decide) one file; publishes `MergeResolved`.
async fn resolve(
    core: &Arc<Core>,
    category: CategoryId,
    merge: String,
    path: String,
    pick: ConflictChoice,
    why: String,
    by: Author,
) -> RpcResult<PendingMerge> {
    let rt = core.cat_rt(category)?;
    let why = one_line(&why);
    let (m, path) = blocking(move || {
        let current = get_blocking(&rt.repo, &merge)?;
        let path = file_of(&current, &path)?.path.clone();
        let choice = match pick {
            ConflictChoice::Side { side } => MergeChoice::Side(vcs_side(side)),
            ConflictChoice::Change { change } => {
                let c = file_of(&current, &path)?.candidate_by_change(&change).map_err(RpcError::bad_request)?;
                MergeChoice::Side(vcs_side(c.side))
            }
            ConflictChoice::Combined { text } => MergeChoice::Contents(text.into_bytes()),
            ConflictChoice::Undecided => {
                let m = rt.repo.clear_merge_decision(&current.id, &path).map_err(vcs_err)?;
                return Ok((present(m), path));
            }
        };
        let m = rt.repo.resolve_merge_file(&current.id, &path, choice, by, &why).map_err(vcs_err)?;
        Ok((present(m), path))
    })
    .await?;
    core.publish(Event::MergeResolved { category, merge: m.clone(), path });
    Ok(m)
}

/// Record a question about one file; publishes `MergePending` (updated).
async fn ask(core: &Arc<Core>, category: CategoryId, merge: String, path: String, question: String, by: Author) -> RpcResult<PendingMerge> {
    let rt = core.cat_rt(category)?;
    let m = blocking(move || {
        let current = get_blocking(&rt.repo, &merge)?;
        let path = file_of(&current, &path)?.path.clone();
        rt.repo.ask_merge_file(&current.id, &path, by, &question).map(present).map_err(vcs_err)
    })
    .await?;
    core.publish(Event::MergePending { category, merge: m.clone() });
    Ok(m)
}

/// "Show code": the contents of one version.
async fn show(core: &Arc<Core>, category: CategoryId, merge: String, path: String, candidate: CandidateRef) -> RpcResult<VersionContents> {
    let rt = core.cat_rt(category)?;
    blocking(move || {
        let current = get_blocking(&rt.repo, &merge)?;
        let file = file_of(&current, &path)?;
        let (which, cand) = match &candidate {
            CandidateRef::Side { side } => {
                let c = file.candidate(*side).ok_or_else(|| RpcError::not_found(format!("the {} version of {}", side.label(), file.path)))?;
                (MergeVersion::Side(vcs_side(*side)), Some(c))
            }
            CandidateRef::Change { change } => {
                let c = file.candidate_by_change(change).map_err(RpcError::bad_request)?;
                (MergeVersion::Side(vcs_side(c.side)), Some(c))
            }
            CandidateRef::Decided => (MergeVersion::Decided, None),
        };
        let kind = match (cand, &file.decision) {
            (Some(c), _) => c.kind,
            (None, Some(d)) => d.result,
            (None, None) => return Err(RpcError::not_found(format!("a decision for {}", file.path))),
        };
        let bytes = rt.repo.merge_file_contents(&current.id, &file.path, which).map_err(vcs_err)?;
        let size = bytes.as_ref().map_or(0, |b| b.len() as u64);
        let (text, truncated) = match bytes {
            Some(b) if !mlc_vcs::is_binary(&b) => match String::from_utf8(b) {
                Ok(mut t) => {
                    let cut = t.len() > MAX_VERSION_TEXT;
                    if cut {
                        let mut end = MAX_VERSION_TEXT;
                        while !t.is_char_boundary(end) {
                            end -= 1;
                        }
                        t.truncate(end);
                    }
                    (Some(t), cut)
                }
                Err(_) => (None, false),
            },
            _ => (None, false),
        };
        Ok(VersionContents {
            path: file.path.clone(),
            side: cand.map(|c| c.side),
            change: cand.and_then(|c| c.change.clone()),
            kind,
            text,
            size,
            truncated,
        })
    })
    .await
}

/// Land a fully decided merge; publishes `MergeFinished` (+ `Committed`),
/// or, if the target moved and the result waits again, `MergePending` for
/// the new merge.
async fn finish(core: &Arc<Core>, category: CategoryId, merge: String) -> RpcResult<(PendingMerge, MergeOutcome)> {
    let rt = core.cat_rt(category)?;
    let (before, outcome, landed, next) = blocking(move || {
        let before = get_blocking(&rt.repo, &merge)?;
        let o = rt.repo.finish_merge(&before.id).map_err(vcs_err)?;
        let landed = if o.is_pending() { None } else { Some(rt.repo.changeset(&o.head).map_err(vcs_err)?) };
        let next = match &o.pending {
            Some(id) => Some(get_blocking(&rt.repo, id)?),
            None => None,
        };
        Ok((before, o, landed, next))
    })
    .await?;
    if let Some(changeset) = landed.clone().filter(|_| !outcome.up_to_date) {
        core.publish(Event::Committed { category, changeset });
    }
    core.publish(Event::MergeFinished { category, merge: before.id.clone(), into: before.into.clone(), landed });
    replaced(core, category, &before.into, &outcome, Some(&before.id));
    if let Some(m) = next {
        opened(core, category, m);
    }
    Ok((before, outcome))
}

/// Merges another one replaced (the same branch merged again, or a finish
/// into a moved target): they are gone, as if abandoned. Their decisions on
/// unchanged files live on in the replacing merge.
fn replaced(core: &Arc<Core>, category: CategoryId, into: &str, o: &MergeOutcome, already: Option<&str>) {
    for id in o.replaced.iter().filter(|id| Some(id.as_str()) != already && o.pending.as_ref() != Some(*id)) {
        core.publish(Event::MergeFinished { category, merge: id.clone(), into: into.to_string(), landed: None });
    }
}

async fn abort(core: &Arc<Core>, category: CategoryId, merge: String) -> RpcResult<PendingMerge> {
    let rt = core.cat_rt(category)?;
    let (m, change) = blocking(move || {
        let m = get_blocking(&rt.repo, &merge)?;
        // A raced commit's merge: the agent's change, by its own message.
        let change = if m.from.is_none() { rt.repo.changeset(&m.theirs).ok().map(|c| c.message) } else { None };
        rt.repo.abort_merge(&m.id).map_err(vcs_err)?;
        Ok((m, change))
    })
    .await?;
    core.publish(Event::MergeFinished { category, merge: m.id.clone(), into: m.into.clone(), landed: None });
    if m.from.is_none() {
        abandoned_commit(core, category, &m, change.as_deref().unwrap_or(&m.message));
    }
    Ok(m)
}

/// A raced commit's merge was abandoned: its changes are uncommitted edits
/// of the agent's working copy again (`mlc_vcs` steps the workspace back to
/// the commit's parent). Tell the agent working on that branch.
fn abandoned_commit(core: &Arc<Core>, category: CategoryId, m: &PendingMerge, change: &str) {
    // The notice wakes the agent (a new turn): not while quiesced for an update. The agent's next commit meets the
    // same merge again, so nothing is lost by skipping it.
    if crate::quiesce::is_quiesced(core) {
        return;
    }
    let agents = match core.list_agents(Some(category)) {
        Ok(a) => a,
        Err(e) => {
            tracing::debug!("list agents: {e}");
            return;
        }
    };
    let files: Vec<String> = m.files.iter().map(|f| format!("`{}`", f.path)).collect();
    let text = format!(
        "The merge of your change \"{}\" into `{}` was abandoned by a person; it is not on the branch. Your changes are back in your working copy as uncommitted edits. Your next commit merges them with the branch again, and {} will wait for a decision again unless you change them; ask the person what they want before committing.",
        change.lines().next().unwrap_or("").trim(),
        m.into,
        if files.is_empty() { "any file the branch changed too".to_string() } else { files.join(", ") },
    );
    for a in agents.iter().filter(|a| a.branch == m.into) {
        let Some(rt) = core.agent_rt(a.id).filter(|rt| rt.handle.is_alive()) else { continue };
        let msg = text_message(category, a.room, Author::System, &text);
        core.publish(Event::MessageCreated(msg.clone()));
        rt.handle.send(AgentCommand::UserMessage { text: text.clone(), author: Author::System, message: Some(msg.id) });
    }
}

/// A merge started waiting: tell the UI, and ask the agents whose branch it
/// involves to propose a decision per file.
pub(crate) fn opened(core: &Arc<Core>, category: CategoryId, m: PendingMerge) {
    core.publish(Event::MergePending { category, merge: m.clone() });
    // Asking agents for proposals starts turns: not while quiesced for an update. The merge itself stays pending
    // and the notice is re-derived from it later.
    if crate::quiesce::is_quiesced(core) {
        return;
    }
    let agents = match core.list_agents(Some(category)) {
        Ok(a) => a,
        Err(e) => {
            tracing::debug!("list agents: {e}");
            return;
        }
    };
    // In a workflow only the agent of the branch merged into is asked: a worker's task is over when its work goes to the
    // orchestrator, and the orchestrator has nothing to do with a worker that combines on its own branch.
    let works = |a: &AgentInfo| crate::tuning::load_meta(core, a.id).workflow.is_some();
    let target: Vec<&AgentInfo> = agents.iter().filter(|a| a.branch == m.into).collect();
    for a in agents.iter().filter(|a| m.involves(&a.branch)) {
        if !target.is_empty() && a.branch != m.into && (works(a) || target.iter().any(|t| works(t))) {
            continue;
        }
        let Some(rt) = core.agent_rt(a.id).filter(|rt| rt.handle.is_alive()) else { continue };
        let text = notice(&m, &a.branch);
        let msg = text_message(category, a.room, Author::System, &text);
        core.publish(Event::MessageCreated(msg.clone()));
        rt.handle.send(AgentCommand::UserMessage { text, author: Author::System, message: Some(msg.id) });
    }
}

/// The system notice an involved agent receives.
fn notice(m: &PendingMerge, branch: &str) -> String {
    let what = match &m.from {
        Some(from) => format!("Merging `{from}` into `{}`", m.into),
        None => format!("Your last change to `{}` raced another change, and merging them", m.into),
    };
    let files: Vec<String> = m.undecided().map(|f| format!("`{}`", f.path)).collect();
    let finish = if m.into == branch {
        "When every file is decided, call `finish_merge`."
    } else {
        "A person reviews your proposals and finishes the merge."
    };
    format!(
        "{what} waits for a decision on {} file(s): {}. Nothing has moved yet.\n\nUse `merge_conflicts` (merge `{}`) to see each file's versions (the change, author and message behind each), propose a decision per file with `resolve_conflict`, or leave it with `ask_about_conflict`. {finish}\n\n{}",
        files.len(),
        files.join(", "),
        m.id,
        mlc_agent::prompt::MERGE_GUIDELINE,
    )
}

// ───────────────────────────── requests ─────────────────────────────

/// What a merge did. The events of the change are out ([`run_merge`]); nobody was asked or told anything yet.
struct Ran {
    outcome: MergeOutcome,
    /// It waits for decisions.
    waiting: Option<PendingMerge>,
    /// The target's head before and after, when it landed.
    moved: Option<(ChangesetId, ChangesetId)>,
}

/// Merge `branch` into `into` and publish the change (`Committed`) and the merges it replaced. `message`: the words of
/// the merge, else "merge X into Y".
async fn run_merge(core: &Arc<Core>, category: CategoryId, branch: &str, into: &str, by: Author, message: Option<String>) -> RpcResult<Ran> {
    let rt = core.cat_rt(category)?;
    let (from, target) = (branch.to_string(), into.to_string());
    let (outcome, info, waiting, before) = blocking(move || {
        let before = rt.repo.head(&target).ok();
        let o = match &message {
            Some(m) => rt.repo.merge_branch_with(&from, &target, by, m),
            None => rt.repo.merge_as(&from, &target, by),
        }
        .map_err(vcs_err)?;
        // A merge waiting for decisions did not move `into`
        // (`conflicts` lists the files; docs/VCS_FINGERPRINT_PLAN.md §5.1).
        let landed = !o.up_to_date && !o.is_pending();
        let info = if landed { Some(rt.repo.changeset(&o.head).map_err(vcs_err)?) } else { None };
        let waiting = match &o.pending {
            Some(id) => Some(get_blocking(&rt.repo, id)?),
            None => None,
        };
        Ok((o, info, waiting, before))
    })
    .await?;
    let moved = before.zip(info.as_ref().map(|c| c.id));
    if let Some(changeset) = info {
        core.publish(Event::Committed { category, changeset });
    }
    replaced(core, category, into, &outcome, None);
    Ok(Ran { outcome, waiting, moved })
}

/// `Merge`: a waiting result is announced (`opened`), a landed one is `Committed`.
pub(crate) async fn merge(core: &Arc<Core>, category: CategoryId, branch: String, into: Option<String>) -> RpcResult<Response> {
    let into = into.filter(|b| !b.trim().is_empty()).unwrap_or_else(|| MAIN_BRANCH.to_string());
    let ran = run_merge(core, category, &branch, &into, Author::Human, None).await?;
    if let Some(m) = ran.waiting {
        opened(core, category, m);
    }
    if let Some((before, after)) = ran.moved {
        arrived(core, category, &branch, &into, before, after).await;
    }
    Ok(Response::Merged { head: ran.outcome.head, conflicts: ran.outcome.conflicts, merge: ran.outcome.pending })
}

// ───────────────────────────── workflows ─────────────────────────────

/// What [`merge_worker`] did.
pub(crate) enum WorkerMerge {
    Landed,
    UpToDate,
    /// The merge with this id waits for the orchestrator's decisions.
    Waits(String),
    /// It would have to wait for decisions, and nobody was asked or told ([`drop_quietly`] takes it back).
    Conflicts(String),
}

/// What a merge of [`merge_worker`] that waits is about. Kept because the merge itself is gone once it is finished or
/// abandoned, and then only its change tells which of the two it was.
#[derive(serde::Serialize, serde::Deserialize)]
struct WorkerMergeNote {
    into: String,
    change: ChangesetId,
}

/// How often a merge looks whether new work is accepted again (`crate::quiesce`).
const QUIESCE_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// While quiesced nothing is merged and nobody is asked. An error when mlcd stops instead of going on.
async fn until_resumed(core: &Core) -> RpcResult<()> {
    while crate::quiesce::is_quiesced(core) {
        if core.is_shutting_down() || *core.shutdown_tx.borrow() {
            return Err(crate::quiesce::refusal());
        }
        tokio::time::sleep(QUIESCE_POLL).await;
    }
    Ok(())
}

fn note_key(merge: &str) -> String { format!("merges.worker.{merge}") }

/// The merge waiting to go into `into` that brings `change` (or something made from it).
fn holding(repo: &Repo, into: &str, change: &ChangesetId) -> RpcResult<Option<PendingMerge>> {
    for m in list_blocking(repo)? {
        if m.into == into && repo.is_ancestor(change, &m.theirs).map_err(vcs_err)? {
            return Ok(Some(m));
        }
    }
    Ok(None)
}

/// Merge a worker's branch into the branch of `owner`, the orchestrator of its workflow. Unlike a person's [`merge`]
/// it says nothing in the orchestrator's room when it lands (that would start a turn per worker; the workflow reports
/// once), and asking again for a merge that waits changes nothing. It moves the branch only: the orchestrator's
/// uncommitted edits stay, and its next commit merges them with the branch. `ask`: the orchestrator is asked for the
/// decisions; without it nobody hears of a merge that would wait ([`WorkerMerge::Conflicts`]).
pub(crate) async fn merge_worker(core: &Arc<Core>, owner: &AgentInfo, branch: &str, message: String, ask: bool) -> RpcResult<WorkerMerge> {
    // mlcd is about to restart: the next one starts here again, or the update was called off and this goes on.
    until_resumed(core).await?;
    let cat = core.cat_rt(owner.category)?;
    let (from, into) = (branch.to_string(), owner.branch.clone());
    let (change, held) = blocking(move || {
        let change = cat.repo.head(&from).map_err(vcs_err)?;
        let head = cat.repo.head(&into).map_err(vcs_err)?;
        let held = if cat.repo.is_ancestor(&change, &head).map_err(vcs_err)? { None } else { holding(&cat.repo, &into, &change)? };
        Ok((change, held))
    })
    .await?;
    let waiting = match held {
        Some(m) => m,
        None => {
            let ran = run_merge(core, owner.category, branch, &owner.branch, Author::Agent(owner.id), Some(message)).await?;
            match ran.waiting {
                Some(m) => m,
                None => {
                    if let Some((_, after)) = ran.moved
                        && let Some(rt) = core.agent_rt(owner.id).filter(|rt| rt.handle.is_alive())
                        && follow(&rt, &owner.spec.name, after).await
                    {
                        core.touch_agent_index(owner.id);
                    }
                    return Ok(if ran.outcome.up_to_date { WorkerMerge::UpToDate } else { WorkerMerge::Landed });
                }
            }
        }
    };
    if !ask {
        return Ok(WorkerMerge::Conflicts(waiting.id));
    }
    keep_note(core, &waiting.id, &owner.branch, change)?;
    // Asking the orchestrator starts a turn (`opened`), so it waits for the end of a quiesce too.
    until_resumed(core).await?;
    let id = waiting.id.clone();
    if !was_asked(core, owner.room, &id) {
        opened(core, owner.category, waiting);
    }
    Ok(WorkerMerge::Waits(id))
}

fn keep_note(core: &Core, merge: &str, into: &str, change: ChangesetId) -> RpcResult<()> {
    let note = serde_json::to_value(WorkerMergeNote { into: into.to_string(), change }).map_err(|e| RpcError::internal(e.to_string()))?;
    Ok(core.store.set_setting(&note_key(merge), &note)?)
}

/// Take back a waiting merge nobody was asked about. (One that is gone already is taken back.) `announced`: clients were
/// told that it waits.
pub(crate) async fn drop_quietly(core: &Arc<Core>, category: CategoryId, merge: &str, announced: bool) -> RpcResult<()> {
    let (cat, id) = (core.cat_rt(category)?, merge.to_string());
    let gone = blocking(move || {
        let Ok(m) = cat.repo.pending_merge(&id) else { return Ok(None) };
        match cat.repo.abort_merge(&id) {
            Ok(()) => Ok(Some(m.into)),
            Err(e) if e.is_not_found() => Ok(None),
            Err(e) => Err(vcs_err(e)),
        }
    })
    .await?;
    if let Some(into) = gone.filter(|_| announced) {
        core.publish(Event::MergeFinished { category, merge: merge.to_string(), into, landed: None });
    }
    Ok(())
}

/// What became of the newest state of the orchestrator's branch on its way into a worker's ([`bring`]).
pub(crate) enum Brought {
    /// The worker's branch had all of it.
    Nothing,
    /// Both are on the worker's branch now, without a decision.
    Combined,
    /// Files were changed on both sides: the merge waits for the worker, who has not been told yet.
    Waits(Box<PendingMerge>),
}

/// Merge the orchestrator's branch `from` into the branch of its worker, who combines the two ([`crate::workflow`]).
/// Answers also the head of `from` that was brought. Asking again for a merge that waits gives the same one. Its state is
/// read with [`worker_merge_state`].
pub(crate) async fn bring(core: &Arc<Core>, worker: &AgentInfo, from: &str, message: String) -> RpcResult<(Brought, ChangesetId)> {
    until_resumed(core).await?;
    let (cat, f) = (core.cat_rt(worker.category)?, from.to_string());
    let change = blocking(move || cat.repo.head(&f).map_err(vcs_err)).await?;
    let ran = run_merge(core, worker.category, from, &worker.branch, Author::Agent(worker.id), Some(message)).await?;
    if let Some(m) = ran.waiting {
        // The branch may have moved since it was read: what is waited for is what this merge brings.
        let change = m.theirs;
        keep_note(core, &m.id, &worker.branch, change)?;
        core.publish(Event::MergePending { category: worker.category, merge: m.clone() });
        return Ok((Brought::Waits(Box::new(m)), change));
    }
    let Some((_, after)) = ran.moved else { return Ok((Brought::Nothing, change)) };
    if let Some(rt) = core.agent_rt(worker.id).filter(|rt| rt.handle.is_alive()) {
        follow(&rt, &worker.spec.name, after).await;
    }
    Ok((Brought::Combined, change))
}

/// Does the room have the words of the system ([`notice`], or the workflow's) about this merge?
pub(crate) fn was_asked(core: &Core, room: Room, merge: &str) -> bool {
    let named = format!("(merge `{merge}`)");
    core.history(room, None, 200).is_ok_and(|msgs| msgs.iter().any(|m| m.author == Author::System && m.text().contains(&named)))
}

/// Where a merge that waited in [`merge_worker`] is now: `None` it still waits (itself, or the merge that took its
/// place), `Some(true)` the worker's change is on the branch, `Some(false)` it was abandoned.
pub(crate) fn worker_merge_state(core: &Core, category: CategoryId, merge: &str) -> RpcResult<Option<bool>> {
    let repo = &core.cat_rt(category)?.repo;
    match repo.pending_merge(merge) {
        Ok(_) => return Ok(None),
        Err(e) if e.is_not_found() => {}
        Err(e) => return Err(vcs_err(e)),
    }
    let Some(note) = core.store.get_setting(&note_key(merge))?.and_then(|v| serde_json::from_value::<WorkerMergeNote>(v).ok()) else {
        return Ok(Some(false));
    };
    let landed = || -> RpcResult<bool> {
        let head = repo.head(&note.into).map_err(vcs_err)?;
        repo.is_ancestor(&note.change, &head).map_err(vcs_err)
    };
    // Looked at twice: a merge that took its place can land between the first look and the search for it.
    if landed()? {
        return Ok(Some(true));
    }
    if holding(repo, &note.into, &note.change)?.is_some() {
        return Ok(None);
    }
    landed().map(Some)
}

// ───────────────────────────── files that arrived ─────────────────────────────

/// Most file names listed in the "files arrived" notice.
const ARRIVED_NAMES: usize = 8;

/// The files that differ between two changesets: (added or changed, removed).
pub(crate) fn changed_paths(repo: &Repo, before: &ChangesetId, after: &ChangesetId) -> RpcResult<(Vec<String>, Vec<String>)> {
    let old = repo.flat_tree(before).map_err(vcs_err)?;
    let new = repo.flat_tree(after).map_err(vcs_err)?;
    let came: Vec<String> = new
        .iter()
        .filter(|(p, m)| old.get(*p).is_none_or(|o| (o.kind, o.hash, o.exec) != (m.kind, m.hash, m.exec)))
        .map(|(p, _)| p.clone())
        .collect();
    let gone = old.keys().filter(|p| !new.contains_key(*p)).cloned().collect();
    Ok((came, gone))
}

/// The one-line notice an agent gets when a person merged `from` into its branch.
fn arrived_notice(from: &str, came: &[String], gone: &[String], followed: bool) -> String {
    let mut names: Vec<String> = came.iter().take(ARRIVED_NAMES).map(|p| format!("`{p}`")).collect();
    if came.len() > ARRIVED_NAMES {
        names.push("…".to_string());
    }
    let mut text = format!("`{from}` was merged into your branch: {} file(s) arrived", came.len());
    if !names.is_empty() {
        text.push_str(&format!(" ({})", names.join(", ")));
    }
    if !gone.is_empty() {
        text.push_str(&format!(", {} removed", gone.len()));
    }
    text.push_str(if followed {
        ". Your working copy has them now."
    } else {
        ". They reach your working copy at your next commit (your edits are kept)."
    });
    text
}

/// The working copy of an idle agent moves to its branch's new `head` now, if it is clean. A busy agent's follows at its
/// next VCS step, and so does one with uncommitted edits (they are kept). Is it there?
async fn follow(rt: &AgentRt, name: &str, head: ChangesetId) -> bool {
    let busy = rt.handle.has_pending_input() || rt.handle.info().state.lifecycle() == mlc_protocol::lifecycle::Lifecycle::Busy;
    if !busy && !rt.ws.is_closed() {
        // `status` reconciles: a clean working copy moves to the branch head (the actor works on the blocking pool).
        if let Err(e) = rt.ws.status().await {
            tracing::debug!("working copy of {name} after a merge: {e}");
        }
    }
    !rt.ws.is_closed() && rt.ws.head().await.ok() == Some(head)
}

/// A merge by a person landed in `into`: the working copy of each online
/// agent on that branch follows it now (an idle agent's only; a busy one
/// follows at its next VCS step, as does a copy with uncommitted edits), and
/// the agent is told what arrived.
async fn arrived(core: &Arc<Core>, category: CategoryId, from: &str, into: &str, before: ChangesetId, after: ChangesetId) {
    let agents = match core.list_agents(Some(category)) {
        Ok(a) => a,
        Err(e) => {
            tracing::debug!("list agents: {e}");
            return;
        }
    };
    let mut on_branch = agents.into_iter().filter(|a| a.branch == into).filter_map(|a| core.agent_rt(a.id).filter(|rt| rt.handle.is_alive()).map(|rt| (a, rt))).peekable();
    if on_branch.peek().is_none() {
        return;
    }
    let Ok(cat) = core.cat_rt(category) else { return };
    let (came, gone) = match blocking(move || changed_paths(&cat.repo, &before, &after)).await {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!("files of a merge: {e}");
            return;
        }
    };
    if came.is_empty() && gone.is_empty() {
        return;
    }
    for (a, rt) in on_branch {
        let followed = follow(&rt, &a.spec.name, after).await;
        let text = arrived_notice(from, &came, &gone, followed);
        let msg = text_message(category, a.room, Author::System, &text);
        core.publish(Event::MessageCreated(msg.clone()));
        // Telling it starts a turn: not while quiesced for an update (the notice stays in the room).
        if !crate::quiesce::is_quiesced(core) {
            rt.handle.send(AgentCommand::UserMessage { text, author: Author::System, message: Some(msg.id) });
        }
    }
}

/// The merge-decision requests (`Request::PendingMerges` … `AbortMerge`), made by a person.
pub(crate) async fn handle(core: &Arc<Core>, req: Request) -> RpcResult<Response> {
    Ok(match req {
        Request::PendingMerges { category } => {
            let rt = core.cat_rt(category)?;
            Response::PendingMerges(blocking(move || list_blocking(&rt.repo)).await?)
        }
        Request::Conflicts { category, merge } => {
            let rt = core.cat_rt(category)?;
            Response::PendingMerge(blocking(move || get_blocking(&rt.repo, &merge)).await?)
        }
        Request::ResolveFile { category, merge, path, pick, why } => {
            Response::PendingMerge(resolve(core, category, merge, path, pick, why, Author::Human).await?)
        }
        Request::ShowVersion { category, merge, path, candidate } => {
            Response::VersionContents(show(core, category, merge, path, candidate).await?)
        }
        Request::FinishMerge { category, merge } => {
            let (_, o) = finish(core, category, merge).await?;
            Response::Merged { head: o.head, conflicts: o.conflicts, merge: o.pending }
        }
        Request::AbortMerge { category, merge } => {
            abort(core, category, merge).await?;
            Response::Ok
        }
        other => return Err(RpcError::internal(format!("not a merge request: {other:?}"))),
    })
}

// ───────────────────────────── the merging agent ─────────────────────────────

fn not_yours(id: &str) -> RpcError {
    RpcError::new(ErrorCode::PermissionDenied, format!("merge {id} does not involve your branch"))
}

/// Pending merges involving the agent's branch (merged into it or from it). An orchestrator does not see the ones its
/// workers decide on their own branches.
pub(crate) async fn agent_merges(core: &Arc<Core>, ctx: &AgentCtx) -> RpcResult<Vec<PendingMerge>> {
    let rt = core.cat_rt(ctx.category)?;
    let branch = ctx.branch.clone();
    let mut all: Vec<PendingMerge> = blocking(move || Ok(list_blocking(&rt.repo)?.into_iter().filter(|m| m.involves(&branch)).collect())).await?;
    if all.iter().any(|m| m.into != ctx.branch) {
        let theirs: Vec<String> = core.list_agents(Some(ctx.category))?.into_iter().filter(|a| a.id != ctx.agent && a.meta.workflow.is_some()).map(|a| a.branch).collect();
        all.retain(|m| !theirs.contains(&m.into));
    }
    Ok(all)
}

async fn agent_merge(core: &Arc<Core>, ctx: &AgentCtx, merge: &str) -> RpcResult<PendingMerge> {
    let rt = core.cat_rt(ctx.category)?;
    let id = merge.to_string();
    let m = blocking(move || get_blocking(&rt.repo, &id)).await?;
    if !m.involves(&ctx.branch) {
        return Err(not_yours(&m.id));
    }
    Ok(m)
}

pub(crate) async fn agent_show(core: &Arc<Core>, ctx: &AgentCtx, merge: &str, path: &str, candidate: CandidateRef) -> RpcResult<VersionContents> {
    let m = agent_merge(core, ctx, merge).await?;
    show(core, ctx.category, m.id, path.to_string(), candidate).await
}

pub(crate) async fn agent_resolve(core: &Arc<Core>, ctx: &AgentCtx, merge: &str, path: &str, pick: ConflictChoice, why: &str) -> RpcResult<PendingMerge> {
    if one_line(why).is_empty() {
        return Err(RpcError::bad_request("say why in one line (`why`)"));
    }
    let m = agent_merge(core, ctx, merge).await?;
    resolve(core, ctx.category, m.id, path.to_string(), pick, why.to_string(), Author::Agent(ctx.agent)).await
}

pub(crate) async fn agent_ask(core: &Arc<Core>, ctx: &AgentCtx, merge: &str, path: &str, question: &str) -> RpcResult<PendingMerge> {
    let m = agent_merge(core, ctx, merge).await?;
    let file = file_of(&m, path)?.path.clone();
    let out = ask(core, ctx.category, m.id.clone(), file.clone(), question.to_string(), Author::Agent(ctx.agent)).await?;
    // The person sees it in the room too, next to the merge card.
    let text = format!("**Merge `{}` needs your decision on `{file}`:** {}", m.id, question.trim());
    let msg = text_message(ctx.category, ctx.room, Author::Agent(ctx.agent), &text);
    core.publish(Event::MessageCreated(msg));
    Ok(out)
}

/// Agents finish only merges into their own branch.
pub(crate) async fn agent_finish(core: &Arc<Core>, ctx: &AgentCtx, merge: &str) -> RpcResult<(PendingMerge, MergeOutcome)> {
    let m = agent_merge(core, ctx, merge).await?;
    if m.into != ctx.branch {
        return Err(RpcError::new(
            ErrorCode::PermissionDenied,
            format!("merge {} goes into `{}`; a person finishes it after reviewing your decisions", m.id, m.into),
        ));
    }
    finish(core, ctx.category, m.id).await
}

/// After an agent commit: if it raced its branch and the merge waits, say so
/// (the commit is kept but is not on the branch yet).
pub(crate) async fn after_commit(core: &Arc<Core>, ctx: &AgentCtx, info: &ChangesetInfo) {
    let Ok(rt) = core.cat_rt(ctx.category) else { return };
    let (branch, id) = (ctx.branch.clone(), info.id);
    let waiting = blocking(move || {
        if rt.repo.head(&branch).ok() == Some(id) {
            return Ok(None);
        }
        Ok(list_blocking(&rt.repo)?.into_iter().find(|m| m.into == branch && m.theirs == id))
    })
    .await;
    match waiting {
        Ok(Some(m)) => opened(core, ctx.category, m),
        Ok(None) => {}
        Err(e) => tracing::debug!("check for a waiting merge after a commit: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Daemon, DaemonConfig, DaemonHandle};
    use std::path::PathBuf;
    use std::sync::Once;
    use std::time::Duration;

    struct Fixture {
        _dir: tempfile::TempDir,
        daemon: DaemonHandle,
        core: Arc<Core>,
        category: CategoryId,
    }

    async fn fixture() -> Fixture {
        static HOME: Once = Once::new();
        let dir = tempfile::Builder::new().prefix("mlc-merges").tempdir().unwrap();
        HOME.call_once(|| {
            let home = tempfile::Builder::new().prefix("mlc-merges-home").tempdir().unwrap().keep();
            // SAFETY: set once; nothing in this crate's unit tests reads another value.
            unsafe { std::env::set_var("MLC_HOME", home) };
        });
        let project: PathBuf = dir.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("readme.md"), "hello\n").unwrap();
        let mut cfg = DaemonConfig::with_data_dir(dir.path().join("h"));
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.claude_binary = Some(dir.path().join("no-claude-here"));
        let daemon = Daemon::start(cfg).await.expect("daemon starts");
        let core = daemon.core.clone();
        core.auth.set_shell_home(Some(dir.path().join("home")));
        let category = match daemon.request(Request::CreateCategory { name: "demo".into(), root: project }).await.unwrap() {
            Response::Category(c) => c.id,
            other => panic!("{other:?}"),
        };
        Fixture { _dir: dir, daemon, core, category }
    }

    impl Fixture {
        async fn agent(&self, name: &str) -> AgentInfo {
            let spec = AgentSpec {
                name: name.into(),
                provider: ProviderId::Custom("mock".into()),
                model: "mock".into(),
                system_prompt: None,
                permission_mode: PermissionMode::WorkspaceWrite,
                reasoning_effort: None,
                tuning: Default::default(),
            };
            let req = Request::SpawnAgent { category: self.category, spec, placement: AgentPlacement::NewChannel, initial_prompt: None };
            match self.daemon.request(req).await.unwrap() {
                Response::Agent(a) => a,
                other => panic!("{other:?}"),
            }
        }

        fn system_lines(&self, room: Room) -> Vec<String> {
            self.core.history(room, None, 100).unwrap().into_iter().filter(|m| m.author == Author::System).map(|m| m.text()).collect()
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_merge_into_an_idle_agents_branch_reaches_its_working_copy_at_once_and_it_is_told() {
        let f = fixture().await;
        let worker = f.agent("worker").await;
        let other = f.agent("other").await;
        // Main moves on: another agent's work is merged into it.
        std::fs::create_dir_all(other.workdir.join("art")).unwrap();
        std::fs::write(other.workdir.join("art/face.png"), b"png bytes").unwrap();
        std::fs::write(other.workdir.join("notes.txt"), "new\n").unwrap();
        let ws = f.core.workspace_for(&AgentCtx::from_info(&other)).await.unwrap();
        ws.commit(Author::Agent(other.id), "art").await.unwrap().expect("a commit");
        merge(&f.core, f.category, other.branch.clone(), None).await.unwrap();
        assert!(!worker.workdir.join("notes.txt").exists(), "nothing reaches the worker before main is merged into it");

        // The owner merges main into the idle worker's branch.
        let r = merge(&f.core, f.category, MAIN_BRANCH.into(), Some(worker.branch.clone())).await.unwrap();
        assert!(matches!(r, Response::Merged { merge: None, .. }), "{r:?}");
        assert_eq!(std::fs::read_to_string(worker.workdir.join("notes.txt")).unwrap(), "new\n", "the working copy followed at once");
        assert!(worker.workdir.join("art/face.png").is_file());

        let lines = f.system_lines(worker.room);
        let notice = lines.iter().find(|l| l.contains("was merged into your branch")).unwrap_or_else(|| panic!("no notice in {lines:?}"));
        assert_eq!(notice, "`main` was merged into your branch: 2 file(s) arrived (`art/face.png`, `notes.txt`). Your working copy has them now.");
        // The other agent's branch was not the target: it is told nothing.
        assert!(!f.system_lines(other.room).iter().any(|l| l.contains("was merged into your branch")));
        // The worker got it as a message (the mock answers it).
        let started = std::time::Instant::now();
        while !f.core.history(worker.room, None, 100).unwrap().iter().any(|m| m.author == Author::Agent(worker.id)) {
            assert!(started.elapsed() < Duration::from_secs(30), "the worker never took the notice");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    #[test]
    fn the_notice_names_a_few_files_and_says_where_they_are() {
        let many: Vec<String> = (1..=10).map(|i| format!("f{i}")).collect();
        let t = arrived_notice("main", &many, &["old".into()], false);
        assert!(t.starts_with("`main` was merged into your branch: 10 file(s) arrived (`f1`, "), "{t}");
        assert!(t.contains("`f8`, …), 1 removed. They reach your working copy at your next commit"), "{t}");
        assert!(!t.contains("`f9`"));
    }
}
