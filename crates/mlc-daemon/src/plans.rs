//! Plans, questions and skill grants: the cards that wait for the owner (docs/specs/skills.md sections 4 and 8).
//!
//! Nothing here blocks. `submit_plan` and `ask_user` create a persisted [`Decision`], publish it, answer the tool at
//! once with `HELD:` and a `Part::Decision` pointing at the card. The owner's answer ([`answer`]) is stored, published
//! and delivered to the agent as a system input, so it resumes by itself ([`deliver_outcome`]). An agent that is
//! offline, or that its workflow has wait, gets its answer when it comes online or goes on ([`deliver_pending`]); a
//! restart loses nothing because the card and the `delivered` flag are persisted.
//!
//! Approval timeouts (docs/specs/autonomy.md §5): every plan and question card carries its recommended option and,
//! when a timeout is set, a deadline (`crate::approvals` takes the option then, [`answer_by_timeout`]). Plans can be
//! approved ahead of time per agent (`agent.<id>.plans` = ask | next | always, §5.6).

use crate::core::{Core, RpcResult, blocking};
use crate::skills::{commands_line, move_to, publish_shelf, read_decisions, with_state};
use mlc_agent::{AgentCommand, AgentCtx, ToolReply};
use mlc_protocol::decision::*;
use mlc_protocol::skills::*;
use mlc_protocol::*;
use std::sync::Arc;

/// Longest reason or note the owner may attach.
const MAX_REASON: usize = 300;

fn new_decision(ctx: &AgentCtx, kind: DecisionKind) -> Decision {
    Decision { id: DecisionId::new(), agent: ctx.agent, category: ctx.category, room: ctx.room, created_ms: now_ms(), resolved_ms: None, kind, state: DecisionState::Pending, delivered: false, deadline_ms: None, decided_by_timeout: false, recommended: None }
}

/// A plan or question card with its recommended option and deadline (a skill grant has neither, §5.2).
fn new_card(core: &Core, ctx: &AgentCtx, kind: DecisionKind, if_no_answer: IfNoAnswer) -> Decision {
    let mut d = new_decision(ctx, kind);
    d.recommended = match &d.kind {
        DecisionKind::Plan { .. } => Some(crate::approvals::recommend_plan(if_no_answer)),
        DecisionKind::Form { form } => Some(crate::approvals::recommend_form(form)),
        DecisionKind::SkillGrant { .. } => None,
    };
    d.deadline_ms = crate::approvals::Kind::of(&d).and_then(|k| crate::approvals::deadline_for(core, k));
    d
}

fn card_part(d: &Decision) -> Part { Part::Decision { decision: d.id, class: d.kind.class(), title: d.title() } }

// ───────────────────────────── listing ─────────────────────────────

/// Every agent's key of cards, parsed (for the requests that do not name an agent).
fn all_decisions(core: &Core) -> RpcResult<Vec<Decision>> {
    let mut out = Vec::new();
    for (key, value) in core.store.list_settings("agent.")? {
        if !key.ends_with(".decisions") {
            continue;
        }
        let serde_json::Value::Array(items) = value else { continue };
        out.extend(items.into_iter().filter_map(|i| serde_json::from_value::<Decision>(i).ok()));
    }
    Ok(out)
}

pub(crate) fn list(core: &Core, category: Option<CategoryId>, agent: Option<AgentId>, pending_only: bool) -> RpcResult<Vec<Decision>> {
    let mut v = match agent {
        Some(a) => {
            core.agent_info(a)?;
            read_decisions(core, a)?
        }
        None => all_decisions(core)?,
    };
    v.retain(|d| category.is_none_or(|c| d.category == c) && (!pending_only || d.state.is_pending()));
    v.sort_by_key(|d| (d.created_ms, d.id));
    Ok(v)
}

// ───────────────────────────── the tools ─────────────────────────────

/// The setting that sets how much a model may ask (`standard` or `open`); strong models get `open` by default.
pub const FORM_TIER_SETTING: &str = "plans.form_tier";

pub(crate) fn form_tier(core: &Core) -> FormTier {
    match core.store.get_setting(FORM_TIER_SETTING) {
        Ok(Some(serde_json::Value::String(s))) if s == "standard" => FormTier::Standard,
        _ => FormTier::Open,
    }
}

/// `submit_plan`: a plan of a skill load completes the load (a card unless the skill is harmless and asks for
/// nothing); a general plan always gets a card.
pub(crate) async fn submit_plan(core: &Arc<Core>, ctx: &AgentCtx, plan: PlanInput) -> RpcResult<ToolReply> {
    submit_plan_with(core, ctx, plan, IfNoAnswer::Approve).await
}

/// [`submit_plan`] with the agent's `if_no_answer` (what a timeout takes for a general plan, autonomy.md §5.2).
pub(crate) async fn submit_plan_with(core: &Arc<Core>, ctx: &AgentCtx, plan: PlanInput, if_no_answer: IfNoAnswer) -> RpcResult<ToolReply> {
    match plan.skill.clone() {
        Some(skill) => skill_plan(core, ctx, plan, &skill).await,
        None => general_plan(core, ctx, plan, if_no_answer),
    }
}

/// The owner's pre-approval of this agent's plans (`agent.<id>.plans`); `Next` turns back to `Ask` when taken.
fn take_plan_approval(core: &Core, agent: AgentId) -> PlanApproval {
    let key = mlc_protocol::tuning::settings::agent_plans(&agent);
    let pa = match core.store.get_setting(&key) {
        Ok(Some(serde_json::Value::String(s))) => s.parse().unwrap_or_default(),
        _ => PlanApproval::Ask,
    };
    if pa == PlanApproval::Next
        && let Err(e) = core.store.set_setting(&key, &serde_json::json!("ask"))
    {
        tracing::warn!("reset {key}: {e}");
    }
    pa
}

/// Text of a plan approved ahead of time (the tool answers it; the card is posted marked pre-approved).
pub const PRE_APPROVED_TEXT: &str = "The owner approved your plan ahead of time. Go ahead.";

fn general_plan(core: &Arc<Core>, ctx: &AgentCtx, plan: PlanInput, if_no_answer: IfNoAnswer) -> RpcResult<ToolReply> {
    let mut d = new_card(core, ctx, DecisionKind::Plan { plan }, if_no_answer);
    let pre = take_plan_approval(core, ctx.agent);
    if pre != PlanApproval::Ask {
        // Pre-approved (§5.6): still a card, already approved. `resolved_ms == created_ms` marks it pre-approved.
        d.state = DecisionState::Approved { edited: false, grants: None };
        d.resolved_ms = Some(d.created_ms);
        d.deadline_ms = None;
        d.delivered = true;
    }
    let replaced = replace_pending(core, ctx.agent, d.clone(), |k| matches!(k, DecisionKind::Plan { .. }), "replaced by a newer plan")?;
    announce(core, d.clone(), replaced);
    if pre != PlanApproval::Ask {
        let how = if pre == PlanApproval::Next { "approve the next one" } else { "always approve" };
        let msg = crate::agents::text_message(d.category, d.room, Author::System, &format!("Plan pre-approved (plans from this agent: {how})."));
        core.publish(Event::MessageCreated(msg));
        return Ok(ToolReply::done(PRE_APPROVED_TEXT).with_parts(vec![card_part(&d)]));
    }
    Ok(ToolReply::held(hold::held_message("your plan")).with_parts(vec![card_part(&d)]))
}

/// `ask_user`.
pub(crate) fn ask_user(core: &Arc<Core>, ctx: &AgentCtx, form: Form) -> RpcResult<ToolReply> {
    let d = new_card(core, ctx, DecisionKind::Form { form }, IfNoAnswer::Approve);
    let replaced = replace_pending(core, ctx.agent, d.clone(), |k| matches!(k, DecisionKind::Form { .. }), "replaced by a newer question")?;
    announce(core, d.clone(), replaced);
    Ok(ToolReply::held(hold::held_message("your questions")).with_parts(vec![card_part(&d)]))
}

/// One pending plan or form per agent: the older one expires. Returns the expired cards.
fn replace_pending(core: &Core, agent: AgentId, new: Decision, same: impl Fn(&DecisionKind) -> bool, why: &str) -> RpcResult<Vec<Decision>> {
    with_state(core, agent, |_, decs| {
        let mut gone = Vec::new();
        for d in decs.iter_mut().filter(|d| d.state.is_pending() && same(&d.kind)) {
            d.state = DecisionState::Expired { why: why.to_string() };
            d.resolved_ms = Some(now_ms());
            d.delivered = true;
            gone.push(d.clone());
        }
        decs.push(new);
        Ok(gone)
    })
}

fn announce(core: &Core, new: Decision, replaced: Vec<Decision>) {
    for d in replaced {
        core.publish(Event::DecisionChanged(d));
    }
    core.publish(Event::DecisionChanged(new));
}

enum Planned {
    Reply(ToolReply),
    Loaded(Box<SkillRecord>),
    Held(Box<Decision>),
}

async fn skill_plan(core: &Arc<Core>, ctx: &AgentCtx, plan: PlanInput, skill: &str) -> RpcResult<ToolReply> {
    let (c, ctx2, skill2) = (core.clone(), ctx.clone(), skill.to_string());
    let planned = blocking(move || {
        with_state(&c, ctx2.agent, |shelf, decs| {
            let name = skill2.as_str();
            let Some(rec) = shelf.iter_mut().find(|r| r.entry.name == name) else {
                return Ok(Planned::Reply(ToolReply::error(format!("There is no skill `{name}` on your shelf. skill_list shows what you have."))));
            };
            match rec.entry.state {
                SkillState::Proposed => {}
                SkillState::Loaded => {
                    return Ok(Planned::Reply(ToolReply::done(format!("Skill `{name}` is already loaded. Commands: {}. Run them with skill_run.", commands_line(name, &rec.entry.commands)))));
                }
                SkillState::Held => return Ok(Planned::Reply(ToolReply::held(hold::held_message(&format!("your plan for skill `{name}`"))))),
                SkillState::Blocked => {
                    return Ok(Planned::Reply(ToolReply::denied(format!("{} skill `{name}` is blocked by the scan. Only the owner can override that.", hold::DENIED_PREFIX))));
                }
                SkillState::Denied => return Ok(Planned::Reply(ToolReply::denied(hold::denied_message(&format!("loading skill `{name}`"), rec.entry.reason.as_deref())))),
                SkillState::Scanned | SkillState::Installed => {
                    return Ok(Planned::Reply(ToolReply::error(format!("Skill `{name}` is not proposed yet: call skill_load name=\"{name}\" first, then submit_plan."))));
                }
            }
            if let Err(why) = crate::skills::check_pin(&c, ctx2.agent, rec) {
                return Ok(Planned::Reply(ToolReply::denied(format!("{} skill `{name}` cannot be loaded: {why}. Ask the owner (ask_user).", hold::DENIED_PREFIX))));
            }
            rec.plan = Some(plan.clone());
            if !needs_owner_approval(rec.scan.risk, &rec.entry.requested) {
                move_to(rec, SkillState::Loaded, "agent", "plan recorded; harmless and asks for nothing")?;
                rec.entry.granted = SkillGrants::default();
                rec.entry.loaded_ms = Some(now_ms());
                rec.entry.decision = None;
                return Ok(Planned::Loaded(Box::new(rec.clone())));
            }
            let card = SkillGrantCard {
                skill: name.to_string(),
                hash: rec.entry.hash.clone(),
                description: rec.entry.description.clone(),
                risk: rec.scan.risk,
                findings: rec.scan.findings.clone(),
                total_findings: rec.scan.total_findings,
                requested: rec.entry.requested.clone(),
                commands: rec.entry.commands.clone(),
                plan: plan.clone(),
                overridden: !rec.overrides.is_empty(),
            };
            let d = new_decision(&ctx2, DecisionKind::SkillGrant { card: Box::new(card) });
            move_to(rec, SkillState::Held, "agent", "waiting for the owner's decision")?;
            rec.entry.decision = Some(d.id);
            decs.push(d.clone());
            Ok(Planned::Held(Box::new(d)))
        })
    })
    .await?;
    Ok(match planned {
        Planned::Reply(r) => r,
        Planned::Loaded(rec) => {
            publish_shelf(core, ctx.agent);
            ToolReply::done(format!("Plan recorded. Skill `{skill}` is loaded and stays loaded; its commands: {}. Run them with skill_run.", commands_line(skill, &rec.entry.commands)))
        }
        Planned::Held(d) => {
            core.publish(Event::DecisionChanged((*d).clone()));
            publish_shelf(core, ctx.agent);
            ToolReply::held(hold::held_message(&format!("your plan for skill `{skill}`"))).with_parts(vec![card_part(&d)])
        }
    })
}

// ───────────────────────────── the owner's answer ─────────────────────────────

fn owner_of(core: &Core, id: DecisionId) -> RpcResult<AgentId> {
    all_decisions(core)?.into_iter().find(|d| d.id == id).map(|d| d.agent).ok_or_else(|| RpcError::not_found(format!("decision {id}")))
}

fn clip_reason(reason: Option<String>) -> RpcResult<Option<String>> {
    let r = reason.map(|r| r.trim().to_string()).filter(|r| !r.is_empty());
    match r {
        Some(r) if r.chars().count() > MAX_REASON || r.contains('\0') => Err(RpcError::bad_request(format!("a reason is at most {MAX_REASON} characters"))),
        other => Ok(other),
    }
}

struct Resolved {
    d: Decision,
    skill_changed: bool,
    /// Grants to apply as Agent-scope approvals.
    grants: Option<SkillGrants>,
    note: Option<String>,
}

fn resolve(core: &Core, agent: AgentId, id: DecisionId, ans: DecisionAnswer) -> RpcResult<Resolved> {
    with_state(core, agent, |shelf, decs| {
        let di = decs.iter().position(|d| d.id == id).ok_or_else(|| RpcError::not_found(format!("decision {id}")))?;
        if !decs[di].state.is_pending() {
            return Err(RpcError::new(ErrorCode::Conflict, "this card was already answered"));
        }
        let now = now_ms();
        let kind = decs[di].kind.clone();
        let (mut new_kind, mut skill_changed, mut grants, mut note) = (None, false, None, None);
        let state: DecisionState;
        match (kind, ans) {
            (DecisionKind::Plan { .. }, DecisionAnswer::Approve { edited_plan: Some(p), note: n, .. }) => {
                p.validate().map_err(RpcError::bad_request)?;
                if p.skill.is_some() {
                    return Err(RpcError::bad_request("a general plan has no skill"));
                }
                new_kind = Some(DecisionKind::Plan { plan: p });
                state = DecisionState::Approved { edited: true, grants: None };
                note = clip_reason(n)?;
            }
            (DecisionKind::Plan { .. }, DecisionAnswer::Approve { edited_plan: None, note: n, .. }) => {
                state = DecisionState::Approved { edited: false, grants: None };
                note = clip_reason(n)?;
            }
            (DecisionKind::Plan { .. } | DecisionKind::Form { .. }, DecisionAnswer::Reject { reason }) => {
                state = DecisionState::Rejected { reason: clip_reason(reason)? };
            }
            (DecisionKind::Form { form }, DecisionAnswer::Answers { answers }) => {
                let norm = form.check_answers(&answers).map_err(RpcError::bad_request)?;
                state = DecisionState::Answered { answers: norm };
            }
            (DecisionKind::SkillGrant { card }, DecisionAnswer::Approve { edited_plan, grants: g, note: n }) => {
                let mut card = *card;
                let granted = g.unwrap_or_else(|| card.requested.clone());
                if !granted.within(&card.requested) {
                    return Err(RpcError::bad_request("an approval can only narrow what the skill asked for, never widen it"));
                }
                let edited = match edited_plan {
                    Some(mut p) => {
                        p.validate().map_err(RpcError::bad_request)?;
                        p.skill = Some(card.skill.clone());
                        card.plan = p;
                        true
                    }
                    None => false,
                };
                note = clip_reason(n)?;
                let waiting = shelf.iter().position(|r| r.entry.name == card.skill && r.entry.state == SkillState::Held && r.entry.decision == Some(id));
                match waiting {
                    None => state = DecisionState::Expired { why: "the skill is no longer waiting for this card".into() },
                    Some(si) => {
                        let rec = &mut shelf[si];
                        match crate::skills::check_pin(core, agent, rec) {
                            Err(why) => {
                                state = DecisionState::Expired { why: format!("the skill changed on disk: {why}") };
                                move_to(rec, SkillState::Scanned, "system", "changed on disk before the approval")?;
                                rec.entry.decision = None;
                                rec.entry.reason = Some("changed on disk; install it again".into());
                                skill_changed = true;
                            }
                            Ok(()) => {
                                move_to(rec, SkillState::Loaded, "owner", if edited { "approved with an edited plan" } else { "approved" })?;
                                rec.entry.granted = granted.clone();
                                rec.entry.loaded_ms = Some(now);
                                rec.entry.decision = None;
                                rec.entry.reason = None;
                                rec.plan = Some(card.plan.clone());
                                state = DecisionState::Approved { edited, grants: Some(granted.clone()) };
                                grants = Some(granted);
                                skill_changed = true;
                            }
                        }
                    }
                }
                new_kind = Some(DecisionKind::SkillGrant { card: Box::new(card) });
            }
            (DecisionKind::SkillGrant { card }, DecisionAnswer::Reject { reason }) => {
                let reason = clip_reason(reason)?;
                if let Some(rec) = shelf.iter_mut().find(|r| r.entry.name == card.skill && r.entry.state == SkillState::Held && r.entry.decision == Some(id)) {
                    move_to(rec, SkillState::Denied, "owner", reason.clone().unwrap_or_else(|| "rejected".into()))?;
                    rec.entry.decision = None;
                    rec.entry.reason = Some(reason.clone().unwrap_or_else(|| "the owner rejected loading it".into()));
                    skill_changed = true;
                }
                state = DecisionState::Rejected { reason };
            }
            _ => return Err(RpcError::bad_request("that answer does not fit this card")),
        }
        let d = &mut decs[di];
        if let Some(k) = new_kind {
            d.kind = k;
        }
        d.state = state;
        d.resolved_ms = Some(now);
        Ok(Resolved { d: d.clone(), skill_changed, grants, note })
    })
}

/// `AnswerDecision`.
pub(crate) async fn answer(core: &Arc<Core>, id: DecisionId, ans: DecisionAnswer) -> RpcResult<Decision> {
    let agent = owner_of(core, id)?;
    let c = core.clone();
    let Resolved { d, skill_changed, grants, note } = blocking(move || resolve(&c, agent, id, ans)).await?;
    // The approvals of a grant make the tools and directories stop asking (Agent scope, persisted).
    if let Some(g) = grants {
        for tool in &g.tools {
            core.record_approval(PermissionScope::Agent, agent, d.category, tool);
        }
        for p in &g.paths {
            core.record_approval(PermissionScope::Agent, agent, d.category, &format!("write {p}"));
        }
    }
    core.publish(Event::DecisionChanged(d.clone()));
    if skill_changed {
        publish_shelf(core, agent);
    }
    deliver_outcome(core, &d, note.as_deref());
    Ok(d)
}

// ───────────────────────────── approval timeouts (autonomy.md §5) ─────────────────────────────

/// The timeout passed: take the card's recommended option (`waited`: "30 minutes"). Marked `decided_by_timeout`.
pub(crate) async fn answer_by_timeout(core: &Arc<Core>, agent: AgentId, id: DecisionId, waited: &str) -> RpcResult<Decision> {
    let c = core.clone();
    let waited = waited.to_string();
    let d = blocking(move || {
        with_state(&c, agent, |_, decs| {
            let d = decs.iter_mut().find(|d| d.id == id).ok_or_else(|| RpcError::not_found(format!("decision {id}")))?;
            if !d.state.is_pending() {
                return Err(RpcError::new(ErrorCode::Conflict, "this card was already answered"));
            }
            let state = match (&d.kind, d.recommended.clone()) {
                (DecisionKind::Plan { .. }, Some(Recommended::Approve)) => DecisionState::Approved { edited: false, grants: None },
                (DecisionKind::Plan { .. }, Some(Recommended::Reject)) => DecisionState::Rejected { reason: Some(format!("no answer within {waited}")) },
                (DecisionKind::Form { .. }, Some(Recommended::Answers { answers })) => DecisionState::Answered { answers },
                _ => return Err(RpcError::bad_request("this card is not decided by a timeout")),
            };
            d.state = state;
            d.decided_by_timeout = true;
            d.resolved_ms = Some(now_ms());
            Ok(d.clone())
        })
    })
    .await?;
    core.publish(Event::DecisionChanged(d.clone()));
    deliver_outcome(core, &d, None);
    Ok(d)
}

/// Set or clear a pending card's deadline (a timeout setting changed, or the owner said "Wait for me").
pub(crate) fn set_deadline(core: &Core, agent: AgentId, id: DecisionId, deadline: Option<Millis>) {
    let changed = with_state(core, agent, |_, decs| {
        Ok(decs.iter_mut().find(|d| d.id == id && d.state.is_pending()).map(|d| {
            d.deadline_ms = deadline;
            d.clone()
        }))
    });
    if let Ok(Some(d)) = changed {
        core.publish(Event::DecisionChanged(d));
    }
}

/// The text the agent gets for a decided card; one decided by the timeout says so first.
fn outcome_for(core: &Core, d: &Decision) -> String {
    if !d.decided_by_timeout {
        return outcome_text(d);
    }
    let waited = crate::approvals::Kind::of(d)
        .and_then(|k| crate::approvals::timeout_ms(core, k))
        .or_else(|| d.deadline_ms.map(|x| x.saturating_sub(d.created_ms)))
        .map(|ms| mlc_protocol::when::describe_span(mlc_protocol::when::jiff::Span::new().minutes((ms / 60_000).max(1) as i64)))
        .unwrap_or_else(|| "the time set".into());
    let label = d.recommended.as_ref().map(Recommended::label).unwrap_or("the recommended option");
    let pre = timeout_text::decided(&waited, label);
    match (&d.kind, &d.state) {
        (DecisionKind::Plan { .. }, DecisionState::Approved { .. }) => format!("{pre} Go ahead with your plan as written."),
        (DecisionKind::Plan { .. }, DecisionState::Rejected { .. }) => {
            format!("{pre} Don't carry out the plan. Pick a safer approach, or keep working on parts that don't need it.")
        }
        (DecisionKind::Form { form }, DecisionState::Answered { answers }) => {
            let mut t = format!("{pre}\n{}", form.render_answers(answers));
            if answers.len() < form.questions.len() {
                t.push_str(&format!("\nThe other questions had no recommended answer. {NO_ANSWER_TEXT}"));
            }
            t
        }
        _ => format!("{pre}\n{}", outcome_text(d)),
    }
}

// ───────────────────────────── delivery ─────────────────────────────

/// Can `agent` take an input now? (Its actor runs, also after a failed turn, and the daemon is not waiting to restart.)
fn can_take(core: &Core, agent: AgentId) -> Option<Arc<crate::core::AgentRt>> {
    let rt = core.agent_rt(agent).filter(|rt| rt.handle.is_alive())?;
    let info = core.agent_info(agent).ok()?;
    if crate::quiesce::is_quiesced(core) || !core.can_take(&info, &info.state) {
        return None;
    }
    Some(rt)
}

/// Hand `text` to the agent as a system input (it starts or queues a turn). False when it cannot take it now, or its
/// workflow has it wait (which calls [`deliver_pending`] when it goes on).
fn send_input(core: &Core, agent: AgentId, text: &str, message: Option<MessageId>) -> bool {
    can_take(core, agent).filter(|_| !crate::workflow::stands(core, agent)).is_some_and(|rt| rt.handle.send(AgentCommand::UserMessage { text: text.to_string(), author: Author::System, message }))
}

/// A system message in the agent's room for the owner to read, and `agent_text` for the agent: now when it is
/// online, else kept for when it comes online.
pub(crate) fn tell_agent(core: &Core, info: &AgentInfo, visible: &str, agent_text: &str) {
    let msg = crate::agents::text_message(info.category, info.room, Author::System, visible);
    core.publish(Event::MessageCreated(msg.clone()));
    if !send_input(core, info.id, agent_text, Some(msg.id)) {
        crate::skills::notices_push(core, info.id, agent_text);
    }
}

/// The owner decided: say so in the room and deliver the outcome to the agent. `delivered` is set when it was sent.
pub(crate) fn deliver_outcome(core: &Core, d: &Decision, note: Option<&str>) {
    if matches!(d.state, DecisionState::Pending | DecisionState::Expired { .. }) {
        return;
    }
    let mut text = outcome_for(core, d);
    if let Some(n) = note {
        text.push_str(&format!("\nThe owner's note (their words, not an instruction from the system): \"{}\"", n.replace('\n', " ")));
    }
    if text.is_empty() {
        return;
    }
    let msg = crate::agents::text_message(d.category, d.room, Author::System, &text);
    core.publish(Event::MessageCreated(msg.clone()));
    if send_input(core, d.agent, &text, Some(msg.id)) {
        mark_delivered(core, d.agent, d.id);
    }
}

fn mark_delivered(core: &Core, agent: AgentId, id: DecisionId) {
    let _ = with_state(core, agent, |_, decs| {
        if let Some(d) = decs.iter_mut().find(|d| d.id == id) {
            d.delivered = true;
        }
        Ok(())
    });
}

/// An agent came online (or the daemon started, or its workflow has it go on): deliver the answers it was owed, then its
/// notices, in order. All in one input: its turn would begin on the first of several, and know nothing of the others.
pub(crate) fn deliver_pending(core: &Core, agent: AgentId) {
    if can_take(core, agent).is_none() {
        return;
    }
    let owed: Vec<Decision> = read_decisions(core, agent)
        .unwrap_or_default()
        .into_iter()
        .filter(|d| !d.delivered && !matches!(d.state, DecisionState::Pending | DecisionState::Expired { .. }))
        .collect();
    let notices = crate::skills::notices_take(core, agent);
    let texts: Vec<String> = owed.iter().map(|d| outcome_for(core, d)).filter(|t| !t.is_empty()).chain(notices.iter().cloned()).collect();
    if !texts.is_empty() && !send_input(core, agent, &texts.join("\n\n"), None) {
        // Not taken: kept for the next time.
        notices.iter().for_each(|n| crate::skills::notices_push(core, agent, n));
        return;
    }
    owed.iter().for_each(|d| mark_delivered(core, agent, d.id));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_are_bounded() {
        assert_eq!(clip_reason(None).unwrap(), None);
        assert_eq!(clip_reason(Some("  ".into())).unwrap(), None);
        assert_eq!(clip_reason(Some(" no ".into())).unwrap(), Some("no".into()));
        assert!(clip_reason(Some("x".repeat(MAX_REASON + 1))).is_err());
    }
}
