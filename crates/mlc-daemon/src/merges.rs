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
//!   person, who sees the agent's proposals and can change them.

use crate::agents::text_message;
use crate::core::{Core, RpcResult, blocking, vcs_err};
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
    for a in agents.iter().filter(|a| m.involves(&a.branch)) {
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

/// `Merge`: a waiting result is announced (`opened`), a landed one is `Committed`.
pub(crate) async fn merge(core: &Arc<Core>, category: CategoryId, branch: String, into: Option<String>) -> RpcResult<Response> {
    let rt = core.cat_rt(category)?;
    let into = into.filter(|b| !b.trim().is_empty()).unwrap_or_else(|| MAIN_BRANCH.to_string());
    let target = into.clone();
    let (outcome, info, waiting) = blocking(move || {
        let o = rt.repo.merge_as(&branch, &into, Author::Human).map_err(vcs_err)?;
        // A merge waiting for decisions did not move `into`
        // (`conflicts` lists the files; docs/VCS_FINGERPRINT_PLAN.md §5.1).
        let landed = !o.up_to_date && !o.is_pending();
        let info = if landed { Some(rt.repo.changeset(&o.head).map_err(vcs_err)?) } else { None };
        let waiting = match &o.pending {
            Some(id) => Some(get_blocking(&rt.repo, id)?),
            None => None,
        };
        Ok((o, info, waiting))
    })
    .await?;
    if let Some(changeset) = info {
        core.publish(Event::Committed { category, changeset });
    }
    replaced(core, category, &target, &outcome, None);
    if let Some(m) = waiting {
        opened(core, category, m);
    }
    Ok(Response::Merged { head: outcome.head, conflicts: outcome.conflicts, merge: outcome.pending })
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

/// Pending merges involving the agent's branch (merged into it or from it).
pub(crate) async fn agent_merges(core: &Arc<Core>, ctx: &AgentCtx) -> RpcResult<Vec<PendingMerge>> {
    let rt = core.cat_rt(ctx.category)?;
    let branch = ctx.branch.clone();
    blocking(move || Ok(list_blocking(&rt.repo)?.into_iter().filter(|m| m.involves(&branch)).collect())).await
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
