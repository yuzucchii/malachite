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
//!   agent may land it without another question: it, not what comes after it
//!   ([`Order`]).
//!
//! A merge the owner began and did not hand over stays theirs: an agent that
//! brings the target in gets a merge of its own beside it, and does not land
//! over choices the owner has made in theirs.
//!
//! None of this touches the project folder. What lands goes into its git branch
//! by itself (`crate::git_sync`), and what the owner changed there comes with
//! their own commit and is merged like every other change.

use crate::agents::text_message;
use crate::core::{Core, RpcResult, blocking, vcs_err};
use crate::merges::{self, Ran};
use mlc_agent::{AgentCtx, BroughtIn, Landed, Landing, LandingPlan};
use mlc_protocol::*;
use mlc_vcs::MAIN_BRANCH;
use std::sync::Arc;

/// Most changes listed for a branch that was brought in.
const CHANGES: usize = 12;
/// Most file names in a room's line.
const NAMES: usize = 5;
/// Most branches listed when a name fits none.
const BRANCHES: usize = 20;

fn files(n: usize) -> String { mlc_protocol::plural(n, "file") }

/// Some file names in code spans, the rest counted.
pub(crate) fn named(paths: &[String]) -> String {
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
    // The same two branches may wait the other way round, because the owner is merging them: what they decided so far
    // counts here too, and their merge goes on as it is.
    let (repo, f, own) = (cat.repo.clone(), from.to_string(), ctx.branch.clone());
    let begun = blocking(move || Ok(repo.pending_merges().map_err(vcs_err)?.into_iter().find(|m| m.into == f && m.from.as_deref() == Some(&own)))).await?;
    let ran = match begun {
        Some(m) => merges::turn(core, ctx.category, &m.id, Author::Agent(ctx.agent), true).await?,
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

/// The owner's word that an agent lands the merge they left to it ([`settle`]). It is about that merge: once `into` has
/// `change`, whoever landed it, or the merge is given up, the word is used up.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Order {
    pub(crate) into: String,
    /// What the agent's branch held when the merge was left to it.
    change: ChangesetId,
}

pub(crate) fn order(core: &Core, agent: AgentId) -> Option<Order> {
    core.store.get_setting(&order_key(agent)).ok().flatten().and_then(|v| serde_json::from_value(v).ok())
}

fn clear_order(core: &Core, agent: AgentId) {
    if let Err(e) = core.store.delete_setting(&order_key(agent)) {
        tracing::warn!("forget an order to land: {e}");
    }
}

/// `into` moved: orders whose merge it has now are carried out. Called at every landing, so that an undo afterwards does
/// not bring an old order back.
pub(crate) async fn landed_on(core: &Arc<Core>, category: CategoryId, into: &str) {
    // What landed has landed; `plan` looks again before anything goes without a question.
    if let Err(e) = orders_met(core, category, into).await {
        tracing::warn!("orders to land on {into}: {}", e.message);
    }
}

async fn orders_met(core: &Arc<Core>, category: CategoryId, into: &str) -> RpcResult<()> {
    let open: Vec<(AgentId, Order)> = core.list_agents(Some(category))?.iter().filter_map(|a| Some((a.id, order(core, a.id).filter(|o| o.into == into)?))).collect();
    if open.is_empty() {
        return Ok(());
    }
    let (cat, into) = (core.cat_rt(category)?, into.to_string());
    let met = blocking(move || {
        let head = cat.repo.head(&into).map_err(vcs_err)?;
        let mut met = Vec::new();
        for (agent, o) in open {
            if cat.repo.is_ancestor(&o.change, &head).map_err(vcs_err)? {
                met.push(agent);
            }
        }
        Ok(met)
    })
    .await?;
    for agent in met {
        clear_order(core, agent);
    }
    Ok(())
}

/// `m` was given up by a person: whoever they had left it to is told, and may not land it unasked any more.
pub(crate) fn forget_order(core: &Arc<Core>, category: CategoryId, m: &PendingMerge) {
    let agents = core.list_agents(Some(category)).unwrap_or_default();
    for a in agents.iter().filter(|a| a.branch == m.into) {
        if let Some(o) = order(core, a.id).filter(|o| m.from.as_ref() == Some(&o.into)) {
            clear_order(core, a.id);
            tell(core, a, &format!("The owner took the merge into `{}` back from you (merge `{}`). There is nothing left to decide or to land in it: your branch is as it was before.", o.into, m.id));
        }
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
    let cat = core.cat_rt(ctx.category)?;
    let (repo, own, target) = (cat.repo.clone(), ctx.branch.clone(), into.to_string());
    // Before anything is settled for nothing: `land` looks again.
    if blocking(move || Ok(repo.pending_merges().map_err(vcs_err)?.iter().any(|m| m.brings(&own, &target) && m.chosen))).await? {
        return Err(vcs_err(mlc_vcs::VcsError::MergeBegun { from: ctx.branch.clone(), into: into.to_string() }));
    }
    if let Some(first) = take_in(core, ctx, into).await? {
        return Ok(LandingPlan::First(Box::new(first)));
    }
    orders_met(core, ctx.category, into).await?;
    let ordered = order(core, ctx.agent).is_some_and(|o| o.into == into);
    let (own, target) = (ctx.branch.clone(), into.to_string());
    let (came, gone) = blocking(move || merges::changed_paths(&cat.repo, &cat.repo.head(&target).map_err(vcs_err)?, &cat.repo.head(&own).map_err(vcs_err)?)).await?;
    if came.is_empty() && gone.is_empty() {
        if ordered {
            clear_order(core, ctx.agent);
        }
        return Ok(LandingPlan::Nothing);
    }
    let signature = signature(into);
    let allowed = ctx.mode == PermissionMode::FullAuto || core.policy.is_approved(ctx.agent, ctx.category, &signature) || ordered;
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
    landed_on(core, ctx.category, into).await;
    let (repo, root, before, head) = (cat.repo.clone(), cat.root.clone(), landed.before, landed.head);
    let (change, came, gone, git) = blocking(move || {
        let (came, gone) = merges::changed_paths(&repo, &before, &head)?;
        Ok((repo.changeset(&head).map_err(vcs_err)?, came, gone, repo.git_branch(&root).map_err(vcs_err)?))
    })
    .await?;
    let undo = undo_command(core, ctx.category, &change.id)?;
    // What becomes of the owner's folder, in words for the agent and for the owner.
    let (folder, yours) = match git {
        Some(git) => (format!("It goes into the owner's git branch `{git}` by itself."), format!("It goes into your git branch `{git}` by itself.")),
        None => {
            let export = format!("mlc vcs export {}", shell_word(&core.category(ctx.category)?.name));
            (
                format!("The owner's project folder is as it was: that is a step of theirs, `{export}`."),
                format!("Your project folder is as it was: `{export}` puts `{into}` into its git repository when you want it there."),
            )
        }
    };
    if before != head {
        core.publish(Event::Committed { category: ctx.category, changeset: change.clone() });
        for merge in landed.replaced {
            core.publish(Event::MergeFinished { category: ctx.category, merge, into: into.to_string(), landed: Some(change.clone()) });
        }
        let gone_text = if gone.is_empty() { String::new() } else { format!(", {} removed", gone.len()) };
        let list = if came.is_empty() { String::new() } else { format!(" ({})", named(&came)) };
        say(core, ctx.category, ctx.room, &format!("`{}` is on `{into}` now: {} changed{list}{gone_text}. {yours} Undo: `{undo}`", ctx.branch, files(came.len())));
        merges::arrived(core, ctx.category, &ctx.branch, into, before, head).await;
        tracing::info!("agent {} landed {} on {into} ({})", ctx.agent, ctx.branch, head.short());
    }
    Ok(Landed::Done { change, undo, folder })
}

/// The owner's command that takes `change` off `main`.
fn undo_command(core: &Core, category: CategoryId, change: &ChangesetId) -> RpcResult<String> {
    Ok(format!("mlc vcs undo {} --change {}", shell_word(&core.category(category)?.name), change.short()))
}

/// The owner took `undone` off `main` with the new change `undo`. The agent whose branch it was made on still has it there
/// and would not know why it goes when `main` comes in.
pub(crate) async fn taken_back(core: &Arc<Core>, category: CategoryId, undone: ChangesetInfo, undo: ChangesetId) -> RpcResult<()> {
    let cat = core.cat_rt(category)?;
    let made_on = match undone.parents.get(1).filter(|_| undone.branch == MAIN_BRANCH).copied() {
        Some(merged) => blocking(move || cat.repo.changeset(&merged).map_err(vcs_err)).await?.branch,
        None => undone.branch.clone(),
    };
    let back = undo_command(core, category, &undo)?;
    let agents = core.list_agents(Some(category))?;
    for a in agents.iter().filter(|a| made_on != MAIN_BRANCH && a.branch == made_on) {
        tell(
            core,
            a,
            &format!(
                "The owner took \"{}\" ({}) off `{MAIN_BRANCH}` again. Your branch still has it; it goes from there when you bring `{MAIN_BRANCH}` in. Leave it out until they ask for it. `{back}` (the owner's command) puts it back.",
                undone.message.lines().next().unwrap_or("").trim(),
                undone.id.short(),
            ),
        );
    }
    Ok(())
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
    if into != info.branch
        && let Some(m) = waiting.take()
    {
        // It is settled on the agent's own branch, where the agent can try the result, and lands from there.
        let order = serde_json::to_value(Order { into: into.clone(), change: m.theirs }).map_err(|e| RpcError::internal(e.to_string()))?;
        core.store.set_setting(&order_key(info.id), &order)?;
        let turned = merges::turn(core, category, &m.id, Author::Human, false).await;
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
    if core.agent_rt(info.id).is_none_or(|rt| !rt.handle.is_alive()) {
        return Err(RpcError::new(ErrorCode::Unavailable, format!("{} went offline", info.spec.name)));
    }
    tell(core, info, text);
    Ok(())
}

/// Words of the system in the agent's room, which it hears now. One that cannot take them (it is offline, its workflow has
/// it wait, or no turn may start) hears them when it goes on.
fn tell(core: &Core, info: &AgentInfo, text: &str) { crate::plans::tell_agent(core, info, text, text); }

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
