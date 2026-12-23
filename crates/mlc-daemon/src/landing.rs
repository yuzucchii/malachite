//! How an agent brings branches in and lands its own (`merge_branch`,
//! `docs/VCS_FINGERPRINT_PLAN.md` §6).
//!
//! * [`bring`]: any branch of the project goes into the agent's own branch
//!   and working copy, without a question. What cannot be combined waits as
//!   a merge into the agent's branch, which it settles itself.
//! * [`plan`] and [`land`]: the agent's branch goes to `main`. `main` is
//!   brought into the branch first, so conflicts are settled there, by the
//!   agent that knows its side, and `main` only ever moves to a state that
//!   was in a working copy. In full-auto without a question, in
//!   workspace-write with one card (and "Always"), in read-only never.
//! * [`settle`]: the owner began a merge and leaves the rest to an agent. The
//!   merge moves to that agent's branch with the owner's decisions, and the
//!   agent may land it without another question.
//!
//! The project folder is never written by any of this: what the owner changed
//! there reaches the project with their own commit (`crate::vcs_human`), which
//! is merged like every other change.

use crate::agents::text_message;
use crate::core::{Core, RpcResult, blocking, vcs_err};
use crate::merges::{self, Ran};
use mlc_agent::{AgentCommand, AgentCtx, BroughtIn, Landed, Landing, LandingPlan};
use mlc_protocol::*;
use mlc_vcs::MAIN_BRANCH;
use std::sync::Arc;

/// Most changes listed for a branch that was brought in.
const CHANGES: usize = 12;
/// Most file names in a room's line.
const NAMES: usize = 5;
/// Most branches listed when a name fits none.
const BRANCHES: usize = 20;

fn files(n: usize) -> String { if n == 1 { "1 file".into() } else { format!("{n} files") } }

/// Some file names in code spans, the rest counted.
fn named(paths: &[String]) -> String {
    let mut out = paths.iter().take(NAMES).map(|p| format!("`{p}`")).collect::<Vec<_>>().join(", ");
    if paths.len() > NAMES {
        out.push_str(&format!(" and {} more", paths.len() - NAMES));
    }
    out
}

/// One quiet line of the system in a room; it starts no turn.
fn say(core: &Core, category: CategoryId, room: Room, text: &str) { core.publish(Event::MessageCreated(text_message(category, room, Author::System, text))); }

// ───────────────────────────── bringing a branch in ─────────────────────────────

/// The branch `what` names (a branch, or an agent by `@name`), and the agent on it.
async fn find_branch(core: &Arc<Core>, ctx: &AgentCtx, what: &str) -> RpcResult<(String, Option<AgentInfo>)> {
    let rt = core.cat_rt(ctx.category)?;
    let branches: Vec<String> = blocking(move || Ok(rt.repo.branches().into_iter().map(|b| b.name).collect())).await?;
    let agents = core.list_agents(Some(ctx.category))?;
    let on = |branch: &str| agents.iter().find(|a| a.branch == branch).cloned();
    let what = what.trim().trim_matches('`');
    let branch = if branches.iter().any(|b| b == what) {
        what.to_string()
    } else {
        let hits: Vec<&AgentInfo> = agents.iter().filter(|a| mention::matches(&a.spec.name, what.trim_start_matches('@'))).collect();
        match hits.as_slice() {
            [one] => one.branch.clone(),
            [] => {
                let mut list: Vec<String> = branches.iter().take(BRANCHES).map(|b| on(b).map_or_else(|| b.clone(), |a| format!("{b} (@{})", mention::handle(&a.spec.name)))).collect();
                if branches.len() > BRANCHES {
                    list.push(format!("and {} more", branches.len() - BRANCHES));
                }
                return Err(RpcError::new(ErrorCode::NotFound, format!("no branch or agent `{what}` in this project. Branches: {}", list.join(", "))));
            }
            many => {
                let list: Vec<&str> = many.iter().map(|a| a.branch.as_str()).collect();
                return Err(RpcError::bad_request(format!("several agents are called `{what}`: name the branch ({})", list.join(", "))));
            }
        }
    };
    if branch == ctx.branch {
        return Err(RpcError::bad_request(format!("`{branch}` is your own branch. To land it, call merge_branch with into = \"{MAIN_BRANCH}\"")));
    }
    let agent = on(&branch);
    Ok((branch, agent))
}

/// What the agent of a branch has not put on it yet.
pub(crate) async fn not_in_it(core: &Arc<Core>, agent: Option<AgentInfo>) -> Option<String> {
    let a = agent?;
    let rt = core.agent_rt(a.id).filter(|rt| rt.handle.is_alive() && !rt.ws.is_closed())?;
    let busy = rt.handle.info().state.lifecycle() == lifecycle::Lifecycle::Busy;
    let open: Vec<String> = rt.ws.status().await.ok()?.into_iter().map(|c| c.path).collect();
    let who = format!("@{}", mention::handle(&a.spec.name));
    match (busy, open.is_empty()) {
        (false, true) => None,
        (true, true) => Some(format!("{who} is still working; what it commits later is not in this.")),
        (_, false) => Some(format!("{who} has {} it has not committed ({}); they are not in this.", files(open.len()), named(&open))),
    }
}

/// Merge the branch `what` into the agent's own one ([`mlc_agent::AgentEnv::bring_branch`]).
pub(crate) async fn bring(core: &Arc<Core>, ctx: &AgentCtx, what: &str) -> RpcResult<BroughtIn> {
    let (from, agent) = find_branch(core, ctx, what).await?;
    let mut got = bring_in(core, ctx, &from).await?;
    got.note = not_in_it(core, agent).await;
    Ok(got)
}

async fn bring_in(core: &Arc<Core>, ctx: &AgentCtx, from: &str) -> RpcResult<BroughtIn> {
    let mut got = BroughtIn { from: from.to_string(), ..Default::default() };
    let cat = core.cat_rt(ctx.category)?;
    let (repo, f, own) = (cat.repo.clone(), from.to_string(), ctx.branch.clone());
    let has_all = blocking(move || {
        let (src, dst) = (repo.head(&f).map_err(vcs_err)?, repo.head(&own).map_err(vcs_err)?);
        repo.is_ancestor(&src, &dst).map_err(vcs_err)
    })
    .await?;
    if has_all {
        got.up_to_date = true;
        return Ok(got);
    }
    // Nobody's edits are mixed into a merge: what is not committed is a change of its own first.
    let ws = core.workspace_for(ctx).await?;
    if let Some(saved) = ws.commit(Author::Agent(ctx.agent), &format!("Save work before merging {from}")).await.map_err(vcs_err)? {
        core.publish(Event::Committed { category: ctx.category, changeset: saved.clone() });
        if let Some(m) = merges::waiting_commit(core, ctx, &saved).await? {
            let left: Vec<String> = m.undecided().map(|f| f.path.clone()).collect();
            core.publish(Event::MergePending { category: ctx.category, merge: m.clone() });
            return Err(RpcError::new(
                ErrorCode::Conflict,
                format!("your uncommitted edits are committed, but someone changed the same lines on your branch meanwhile: decide {} first (merge {}), then bring `{from}` in", named(&left), m.id),
            ));
        }
        got.saved = Some(saved);
    }
    // The same two branches may wait the other way round (the owner began it): its decisions are kept.
    let (repo, f, own) = (cat.repo.clone(), from.to_string(), ctx.branch.clone());
    let begun = blocking(move || Ok(repo.pending_merges().map_err(vcs_err)?.into_iter().find(|m| m.into == f && m.from.as_deref() == Some(&own)))).await?;
    let ran = match begun {
        Some(m) => merges::turn(core, ctx.category, &m.id, Author::Agent(ctx.agent)).await?,
        None => merges::run_merge(core, ctx.category, from, &ctx.branch, Author::Agent(ctx.agent), None).await?,
    };
    let Ran { outcome, waiting, moved } = ran;
    if let Some(m) = waiting {
        core.publish(Event::MergePending { category: ctx.category, merge: m.clone() });
        got.waiting = Some(m);
        return Ok(got);
    }
    // `status` makes the working copy follow the branch.
    ws.status().await.map_err(vcs_err)?;
    core.touch_agent_index(ctx.agent);
    got.combined = outcome.premerged;
    if let Some((before, after)) = moved {
        let (repo, f) = (cat.repo.clone(), from.to_string());
        let (came, gone, changes) = blocking(move || {
            let (came, gone) = merges::changed_paths(&repo, &before, &after)?;
            let mut changes = Vec::new();
            for c in repo.log(&f, 4 * CHANGES).map_err(vcs_err)? {
                if changes.len() < CHANGES && c.parents.len() < 2 && !repo.is_ancestor(&c.id, &before).map_err(vcs_err)? {
                    changes.push(c);
                }
            }
            Ok((came, gone, changes))
        })
        .await?;
        (got.files, got.removed, got.changes) = (came, gone, changes);
    }
    Ok(got)
}

// ───────────────────────────── landing ─────────────────────────────

/// "Always" on the card allows every landing on that branch, whatever is in it.
fn signature(into: &str) -> String { format!("merge into {into}") }

fn order_key(agent: AgentId) -> String { format!("merges.order.{agent}") }

/// The branch the owner told this agent to land its merge on ([`settle`]).
pub(crate) fn ordered(core: &Core, agent: AgentId) -> Option<String> {
    core.store.get_setting(&order_key(agent)).ok().flatten().and_then(|v| v.as_str().map(str::to_string))
}

/// `m` was abandoned: nobody may land it unasked any more.
pub(crate) fn forget_order(core: &Core, category: CategoryId, m: &PendingMerge) {
    let agents = core.list_agents(Some(category)).unwrap_or_default();
    for a in agents.iter().filter(|a| a.branch == m.into && ordered(core, a.id) == m.from) {
        clear_order(core, a.id);
    }
}

fn clear_order(core: &Core, agent: AgentId) {
    if let Err(e) = core.store.delete_setting(&order_key(agent)) {
        tracing::warn!("forget an order to land: {e}");
    }
}

/// What it takes to put the agent's branch on `into` ([`mlc_agent::AgentEnv::plan_landing`]).
pub(crate) async fn plan(core: &Arc<Core>, ctx: &AgentCtx, into: &str) -> RpcResult<LandingPlan> {
    if into != MAIN_BRANCH {
        return Err(RpcError::bad_request(format!("your branch lands on `{MAIN_BRANCH}` only. An agent that needs your work brings `{}` into its own branch", ctx.branch)));
    }
    if crate::workflow::room::works(core, &core.agent_info(ctx.agent)?) {
        return Err(RpcError::new(ErrorCode::PermissionDenied, "you work in a workflow: your work goes to the branch of its orchestrator when you call finish_task"));
    }
    if ctx.mode == PermissionMode::ReadOnly {
        return Err(RpcError::new(ErrorCode::PermissionDenied, format!("you are in read-only mode, so `{into}` is not yours to change: the owner merges `{}`, or gives you another mode", ctx.branch)));
    }
    let open: Vec<String> = core.workspace_for(ctx).await?.status().await.map_err(vcs_err)?.into_iter().map(|c| c.path).collect();
    if !open.is_empty() {
        return Err(RpcError::new(ErrorCode::Conflict, format!("{} not committed yet ({}): commit what belongs to this work and restore the rest, then land", files(open.len()), named(&open))));
    }
    if let Some(first) = take_in(core, ctx, into).await? {
        return Ok(LandingPlan::First(Box::new(first)));
    }
    let cat = core.cat_rt(ctx.category)?;
    let (own, target) = (ctx.branch.clone(), into.to_string());
    let (came, gone) = blocking(move || merges::changed_paths(&cat.repo, &cat.repo.head(&target).map_err(vcs_err)?, &cat.repo.head(&own).map_err(vcs_err)?)).await?;
    if came.is_empty() && gone.is_empty() {
        return Ok(LandingPlan::Nothing);
    }
    let signature = signature(into);
    let allowed = ctx.mode == PermissionMode::FullAuto || core.policy.is_approved(ctx.agent, ctx.category, &signature) || ordered(core, ctx.agent).as_deref() == Some(into);
    let decision = if allowed { PolicyDecision::Allow } else { PolicyDecision::Ask { reason: format!("Merge {} into {into}: {}", ctx.branch, files(came.len() + gone.len())), signature } };
    Ok(LandingPlan::Ready(Landing { branch: ctx.branch.clone(), into: into.to_string(), files: came, removed: gone, decision }))
}

/// Bring `into` into the agent's branch before that one lands. `Some`: the agent has to look at it first, because a file
/// waits for its decision, or because lines of both sides now stand together in a file nobody has tried.
async fn take_in(core: &Arc<Core>, ctx: &AgentCtx, into: &str) -> RpcResult<Option<BroughtIn>> {
    let got = bring_in(core, ctx, into).await?;
    Ok((got.waiting.is_some() || !got.combined.is_empty()).then_some(got))
}

/// Put the agent's branch on `into` ([`mlc_agent::AgentEnv::land`]); the caller has the permission for it.
pub(crate) async fn land(core: &Arc<Core>, ctx: &AgentCtx, into: &str) -> RpcResult<Landed> {
    let cat = core.cat_rt(ctx.category)?;
    let landed = loop {
        let (repo, own, target) = (cat.repo.clone(), ctx.branch.clone(), into.to_string());
        let done = blocking(move || {
            let head = repo.head(&own).map_err(vcs_err)?;
            repo.land(&head, &own, &target, &format!("merge {own} into {target}")).map_err(vcs_err)
        })
        .await?;
        match done {
            Some(l) => break l,
            // Somebody else landed since: what they did comes in first.
            None => {
                if let Some(first) = take_in(core, ctx, into).await? {
                    return Ok(Landed::First(Box::new(first)));
                }
            }
        }
    };
    clear_order(core, ctx.agent);
    let (repo, before, head) = (cat.repo.clone(), landed.before, landed.head);
    let (change, came, gone) = blocking(move || {
        let (came, gone) = merges::changed_paths(&repo, &before, &head)?;
        Ok((repo.changeset(&head).map_err(vcs_err)?, came, gone))
    })
    .await?;
    let undo = format!("mlc vcs undo {} --change {}", shell_word(&core.category(ctx.category)?.name), change.id.short());
    if before != head {
        core.publish(Event::Committed { category: ctx.category, changeset: change.clone() });
        for merge in landed.replaced {
            core.publish(Event::MergeFinished { category: ctx.category, merge, into: into.to_string(), landed: Some(change.clone()) });
        }
        let gone_text = if gone.is_empty() { String::new() } else { format!(", {} removed", gone.len()) };
        let list = if came.is_empty() { String::new() } else { format!(" ({})", named(&came)) };
        say(core, ctx.category, ctx.room, &format!("`{}` is on `{into}` now: {} changed{list}{gone_text}. Undo: `{undo}`", ctx.branch, files(came.len())));
        merges::arrived(core, ctx.category, &ctx.branch, into, before, head).await;
        tracing::info!("agent {} landed {} on {into} ({})", ctx.agent, ctx.branch, head.short());
    }
    Ok(Landed::Done { change, undo })
}

/// A word a shell reads back as it is.
fn shell_word(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/')) { s.to_string() } else { format!("'{}'", s.replace('\'', "'\\''")) }
}

// ───────────────────────────── the owner leaves it to an agent ─────────────────────────────

/// Leave merge `id` to an agent (`Request::SettleMerge`).
pub(crate) async fn settle(core: &Arc<Core>, category: CategoryId, id: String, agent: Option<AgentRef>) -> RpcResult<MergeSettling> {
    // It starts a turn.
    crate::quiesce::refuse_if_quiesced(core)?;
    let mut m = merges::get(core, category, &id).await?;
    let info = pick_agent(core, category, &m, agent)?;
    let into = m.into.clone();
    let answer = |merge: Option<String>, landed: Option<ChangesetInfo>| MergeSettling { agent: info.id, name: info.spec.name.clone(), into: into.clone(), merge, landed };
    if m.is_ready() {
        // The owner decided every file: only the last step is left, unless the target moved meanwhile.
        let (_, o) = merges::finish(core, category, m.id).await?;
        match o.pending {
            Some(next) => m = merges::get(core, category, &next).await?,
            None => {
                let cat = core.cat_rt(category)?;
                let head = blocking(move || cat.repo.changeset(&o.head).map_err(vcs_err)).await?;
                return Ok(answer(None, Some(head)));
            }
        }
    }
    let name = &info.spec.name;
    if info.spec.permission_mode == PermissionMode::ReadOnly {
        return Err(RpcError::bad_request(format!("{name} is in read-only mode: give it another mode first, or settle the merge yourself")));
    }
    if crate::workflow::room::works(core, &info) {
        return Err(RpcError::new(ErrorCode::Conflict, format!("{name} works in a workflow, which merges its work itself")));
    }
    if let lifecycle::SwitchOutcome::Refused { reason } = core.agent_on(&AgentRef::Id { id: info.id }, None).await?.outcome {
        return Err(RpcError::new(ErrorCode::Unavailable, format!("{name} can't come online: {reason}")));
    }
    let incoming = m.from.as_ref().map_or_else(|| "a change".to_string(), |f| format!("`{f}`"));
    let mut waiting = Some(m);
    if into != info.branch {
        // It is settled on the agent's own branch, where the agent can try the result, and lands from there.
        core.store.set_setting(&order_key(info.id), &serde_json::Value::String(into.clone()))?;
        let id = waiting.take().map(|m| m.id).unwrap_or_default();
        let turned = merges::turn(core, category, &id, Author::Human).await;
        if turned.is_err() {
            clear_order(core, info.id);
        }
        waiting = turned?.waiting;
        if let Some(merge) = waiting.clone() {
            core.publish(Event::MergePending { category, merge });
        } else if let Some(rt) = core.agent_rt(info.id) {
            rt.ws.status().await.map_err(vcs_err)?;
            core.touch_agent_index(info.id);
        }
    }
    let lands = format!("run your check and call `merge_branch` with into = \"{into}\": it lands without a question");
    let text = match &waiting {
        Some(w) => {
            let left: Vec<String> = w.undecided().map(|f| f.path.clone()).collect();
            let decided = w.files.len() - left.len();
            let kept = if decided > 0 { format!(" The owner has decided {} already; keep that.", files(decided)) } else { String::new() };
            let then = if into == info.branch { "Then finish_merge.".to_string() } else { format!("Then finish_merge, {lands}.") };
            format!("The owner began to merge {incoming} into `{into}` and leaves the rest to you (merge `{}`). Decide {}.{kept} {then}", w.id, named(&left))
        }
        None => format!("The owner began to merge {incoming} into `{into}` and leaves the rest to you. What `{into}` has is in your branch now, without a conflict: {lands}."),
    };
    hand_over(core, &info, &text)?;
    Ok(answer(waiting.map(|w| w.id), None))
}

/// The agent that settles `m`: the one asked for, else the one on the branch it goes into, else the one whose branch it is.
fn pick_agent(core: &Arc<Core>, category: CategoryId, m: &PendingMerge, wanted: Option<AgentRef>) -> RpcResult<AgentInfo> {
    let from = m.from.clone().unwrap_or_else(|| m.into.clone());
    if let Some(r) = wanted {
        let a = core.resolve_agent(&r)?;
        if a.category != category || !m.involves(&a.branch) {
            return Err(RpcError::bad_request(format!("{} works on neither `{}` nor `{from}`", a.spec.name, m.into)));
        }
        return Ok(a);
    }
    let agents = core.list_agents(Some(category))?;
    [&m.into, &from]
        .into_iter()
        .find_map(|b| agents.iter().find(|a| a.branch == **b))
        .cloned()
        .ok_or_else(|| RpcError::bad_request(format!("no agent works on `{from}` or `{}`: settle the merge yourself, or abandon it and have an agent bring `{from}` in", m.into)))
}

/// Words of the system the agent acts on now.
fn hand_over(core: &Arc<Core>, info: &AgentInfo, text: &str) -> RpcResult<()> {
    let rt = core.agent_rt(info.id).filter(|rt| rt.handle.is_alive()).ok_or_else(|| RpcError::new(ErrorCode::Unavailable, format!("{} went offline", info.spec.name)))?;
    let msg = text_message(info.category, info.room, Author::System, text);
    core.publish(Event::MessageCreated(msg.clone()));
    rt.handle.send(AgentCommand::UserMessage { text: text.to_string(), author: Author::System, message: Some(msg.id) });
    Ok(())
}

// ───────────────────────────── the quiet line ─────────────────────────────

/// An agent finished a merge into its branch: one line in its room with what it decided and why. (The agents of a
/// workflow report to their orchestrator instead.)
pub(crate) fn settled(core: &Arc<Core>, ctx: &AgentCtx, m: &PendingMerge) {
    if core.agent_info(ctx.agent).is_ok_and(|a| crate::workflow::room::works(core, &a)) {
        return;
    }
    let from = m.from.as_ref().map_or_else(|| "another change".to_string(), |f| format!("`{f}`"));
    let mine: Vec<String> = m
        .files
        .iter()
        .filter_map(|f| {
            let d = f.decision.as_ref().filter(|d| d.by == Author::Agent(ctx.agent))?;
            let pick = match d.pick {
                ConflictPick::Combined => "both sides combined".to_string(),
                ConflictPick::Side { side: CandidateSide::Ours } => format!("kept `{}`", m.into),
                ConflictPick::Side { side: CandidateSide::Theirs } => format!("took {from}"),
                ConflictPick::Side { side: CandidateSide::Ancestor } => "back to the common version".to_string(),
            };
            Some(format!("`{}` {pick} ({})", f.path, d.why.trim_end_matches('.')))
        })
        .collect();
    let mut text = format!("Merged {from} into `{}`", m.into);
    if !mine.is_empty() {
        text.push_str(&format!(": {}", mine.iter().take(NAMES).cloned().collect::<Vec<_>>().join("; ")));
        if mine.len() > NAMES {
            text.push_str(&format!("; {} more", mine.len() - NAMES));
        }
    }
    text.push('.');
    say(core, ctx.category, ctx.room, &text);
}
