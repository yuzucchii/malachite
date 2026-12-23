//! Approval timeouts (docs/specs/autonomy.md §5; caps `approvals.timeout.v1`).
//!
//! * Every new prompt carries its **recommended** option (§5.2), even without a timeout: the card highlights it.
//! * With `approvals.timeout*` set, a prompt gets a **deadline**; a sweeper (a 15 s tick) takes the recommended
//!   option once it passes (§5.3). Commands go through [`Core::resolve_permission_by_timeout`] (never remembered as
//!   a denial), plans and questions through [`crate::plans::answer_by_timeout`]. Skill grants and merges never time
//!   out.
//! * Changing a timeout setting re-arms pending prompts at *now + timeout*, so turning it on never resolves a pile of
//!   prompts at once. `WaitForMe` removes one prompt's deadline for good.
//! * `approvals.detach_after` (2 minutes) is how long a blocked tool call waits before it answers `HELD:` (§5.4; the
//!   gate does the waiting).

use crate::core::{Core, RpcResult};
use mlc_protocol::decision::{timeout_text, IfNoAnswer, PlanApproval, PromptRef, Recommended, NO_ANSWER_TEXT};
use mlc_protocol::tuning::{settings, TimeoutSetting, DEFAULT_DETACH_AFTER_MS};
use mlc_protocol::*;
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

/// The sweeper's tick.
pub(crate) const TICK_MS: u64 = 15_000;

/// The shortest `approvals.detach_after` (shorter would answer HELD before an owner at the screen could click).
const MIN_DETACH_MS: u64 = 1_000;

/// Prompts the owner said "Wait for me" on: a later change of the timeout setting does not give them a deadline
/// again. In memory: permissions do not survive a restart anyway, and a decision keeps its cleared deadline on disk.
static WAIT_FOR_ME: LazyLock<Mutex<HashSet<PromptRef>>> = LazyLock::new(Default::default);

/// Which timeout applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Command,
    Plan,
    Question,
}

impl Kind {
    fn key(self) -> &'static str {
        match self {
            Kind::Command => settings::APPROVALS_TIMEOUT_COMMAND,
            Kind::Plan => settings::APPROVALS_TIMEOUT_PLAN,
            Kind::Question => settings::APPROVALS_TIMEOUT_QUESTION,
        }
    }

    /// The kind of a card; `None` for those that never time out (skill grants).
    pub(crate) fn of(d: &Decision) -> Option<Kind> {
        match d.kind {
            DecisionKind::Plan { .. } => Some(Kind::Plan),
            DecisionKind::Form { .. } => Some(Kind::Question),
            DecisionKind::SkillGrant { .. } => None,
        }
    }
}

fn setting(core: &Core, key: &str, per_kind: bool) -> TimeoutSetting {
    let v = core.store.get_setting(key).ok().flatten().unwrap_or(Value::Null);
    TimeoutSetting::parse(&v, per_kind).unwrap_or(if per_kind { TimeoutSetting::Default } else { TimeoutSetting::None })
}

/// The wait of `kind` in ms; `None`: wait forever (the default).
pub(crate) fn timeout_ms(core: &Core, kind: Kind) -> Option<u64> {
    let general = setting(core, settings::APPROVALS_TIMEOUT, false);
    setting(core, kind.key(), true).ms(general)
}

/// "30 minutes": how long the owner had, for the outcome text.
fn waited_text(core: &Core, kind: Kind, deadline_ms: Option<Millis>, created_ms: Millis) -> String {
    let ms = timeout_ms(core, kind).or_else(|| deadline_ms.map(|d| d.saturating_sub(created_ms))).unwrap_or(0);
    let mins = (ms / 60_000).max(1) as i64;
    mlc_protocol::when::describe_span(mlc_protocol::when::jiff::Span::new().minutes(mins))
}

/// `approvals.detach_after`: how long a blocked tool call waits before it answers `HELD:`; `None`: never detach.
pub(crate) fn detach_after(core: &Core) -> Option<Duration> {
    match core.store.get_setting(settings::APPROVALS_DETACH_AFTER).ok().flatten() {
        None | Some(Value::Null) => Some(Duration::from_millis(DEFAULT_DETACH_AFTER_MS)),
        Some(v) => parse_detach(&v).unwrap_or(Some(Duration::from_millis(DEFAULT_DETACH_AFTER_MS))),
    }
}

/// A value of `approvals.detach_after`: a duration ("2 minutes", "30 seconds") or "never"/"none".
fn parse_detach(v: &Value) -> Result<Option<Duration>, String> {
    let text = match v {
        Value::Number(n) => format!("{} minutes", n.as_u64().ok_or("the wait must be a whole number of minutes")?),
        Value::String(s) => s.trim().to_lowercase(),
        _ => return Err("the wait is a length of time like \"2 minutes\", or \"never\"".into()),
    };
    if matches!(text.as_str(), "none" | "never" | "off") {
        return Ok(None);
    }
    let span = mlc_protocol::when::parse_duration(&text).map_err(|e| e.0)?;
    let secs = span
        .total(mlc_protocol::when::jiff::SpanTotal::from(mlc_protocol::when::jiff::Unit::Second).days_are_24_hours())
        .map_err(|_| "use seconds, minutes or hours for the wait".to_string())?;
    let ms = (secs * 1000.0).round().max(0.0) as u64;
    if ms < MIN_DETACH_MS {
        return Err("the shortest wait is 1 second".into());
    }
    Ok(Some(Duration::from_millis(ms)))
}

/// Is this one of the timeout settings?
fn is_timeout_key(key: &str) -> bool {
    matches!(key, settings::APPROVALS_TIMEOUT | settings::APPROVALS_TIMEOUT_COMMAND | settings::APPROVALS_TIMEOUT_PLAN | settings::APPROVALS_TIMEOUT_QUESTION)
}

/// `SetSetting` validation of the `approvals.*` keys and `agent.<id>.plans` (§5.1, §5.6). Errors are sentences.
pub(crate) fn check_setting(key: &str, value: &Value) -> Result<(), String> {
    match key {
        settings::APPROVALS_TIMEOUT => TimeoutSetting::parse(value, false).map(drop),
        k if is_timeout_key(k) => TimeoutSetting::parse(value, true).map(drop),
        settings::APPROVALS_DETACH_AFTER => parse_detach(value).map(drop),
        k if k.starts_with("agent.") && k.ends_with(".plans") => match value {
            Value::String(s) => s.parse::<PlanApproval>().map(drop),
            _ => Err("plans from an agent are \"ask\", \"next\" or \"always\"".into()),
        },
        _ => Ok(()),
    }
}

/// After `SetSetting`: a changed timeout gives every pending prompt a deadline of *now + timeout* (or none).
pub(crate) fn setting_changed(core: &Core, key: &str) {
    if is_timeout_key(key) {
        rearm(core, now_ms());
    }
}

/// Every pending prompt gets a deadline measured from `now` (never from when it was made), except those the owner
/// said "Wait for me" on.
pub(crate) fn rearm(core: &Core, now: Millis) {
    let skip = WAIT_FOR_ME.lock().clone();
    let cmd = timeout_ms(core, Kind::Command).map(|t| now + t);
    for mut p in core.store.list_pending_permissions(None).unwrap_or_default() {
        if skip.contains(&PromptRef::Permission(p.id)) || p.deadline_ms == cmd {
            continue;
        }
        p.deadline_ms = cmd;
        if core.store.upsert_permission(&p).is_ok() {
            core.publish(Event::PermissionRequested(p));
        }
    }
    for d in crate::plans::list(core, None, None, true).unwrap_or_default() {
        let Some(kind) = Kind::of(&d) else { continue };
        if skip.contains(&PromptRef::Decision(d.id)) {
            continue;
        }
        let deadline = timeout_ms(core, kind).map(|t| now + t);
        if d.deadline_ms != deadline {
            crate::plans::set_deadline(core, d.agent, d.id, deadline);
        }
    }
}

// ───────────────────────────── recommended options (§5.2) ─────────────────────────────

/// A new permission card: its recommended option and its deadline.
pub(crate) fn prepare_permission(core: &Core, req: &mut PermissionRequest) {
    req.recommended = Some(recommend_permission(core, req));
    req.deadline_ms = timeout_ms(core, Kind::Command).map(|t| req.created_ms.max(now_ms()) + t);
}

/// Allow once for a command asked in Workspace-write; Deny for a strict command (asked even in Full-auto), a write
/// outside the workspace, the network, any other tool, and anything a read-only agent asks.
pub(crate) fn recommend_permission(core: &Core, req: &PermissionRequest) -> Recommended {
    let deny = Recommended::Deny { instead: None };
    let PermissionSubject::Command { command, cwd } = &req.subject else { return deny };
    let Ok(info) = core.agent_info(req.agent) else { return deny };
    if matches!(info.spec.permission_mode, PermissionMode::ReadOnly | PermissionMode::FullAuto) {
        // Asked in Full-auto: a strict command by definition.
        return deny;
    }
    let ctx = mlc_agent::AgentCtx { mode: PermissionMode::FullAuto, ..mlc_agent::AgentCtx::from_info(&info) };
    let full = if info.spec.provider == ProviderId::ClaudeCode { crate::env::session_ctx(core, &ctx) } else { crate::env::exec_ctx(core, &ctx) };
    let cwd = if cwd.as_os_str().is_empty() { info.workdir.as_path() } else { cwd.as_path() };
    match core.policy.check_command_in(&full, cwd, command) {
        PolicyDecision::Allow => Recommended::AllowOnce,
        _ => deny,
    }
}

/// A plan: approve as written, unless the agent set `if_no_answer: "reject"`.
pub(crate) fn recommend_plan(if_no_answer: IfNoAnswer) -> Recommended {
    match if_no_answer {
        IfNoAnswer::Approve => Recommended::Approve,
        IfNoAnswer::Reject => Recommended::Reject,
    }
}

/// A form: each question's recommended answer; for a choice without one the first option; for free text without one
/// "No answer: decide yourself …". A yes/no or number question without one is left unanswered.
pub(crate) fn recommend_form(form: &Form) -> Recommended {
    let answers = form
        .questions
        .iter()
        .filter_map(|q| {
            let v = q.default.clone().or_else(|| match q.kind {
                QuestionKind::Choice => q.options.first().cloned().map(AnswerValue::Text),
                QuestionKind::Multi => q.options.first().cloned().map(|o| AnswerValue::Many(vec![o])),
                QuestionKind::Text => Some(AnswerValue::Text(NO_ANSWER_TEXT.into())),
                QuestionKind::YesNo | QuestionKind::Number => None,
            })?;
            Some(FormAnswer { id: q.id.clone(), value: v })
        })
        .collect();
    Recommended::Answers { answers }
}

/// A new plan or question card: its deadline.
pub(crate) fn deadline_for(core: &Core, kind: Kind) -> Option<Millis> { timeout_ms(core, kind).map(|t| now_ms() + t) }

// ───────────────────────────── the sweeper (§5.3) ─────────────────────────────

/// Start the sweeper. Called once from `Daemon::start`.
pub(crate) fn start(core: &Arc<Core>) {
    let weak = Arc::downgrade(core);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(TICK_MS));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let Some(core) = weak.upgrade() else { break };
            sweep(&core, now_ms()).await;
        }
    });
}

/// Take the recommended option of every prompt whose deadline is at or before `now`. Returns how many were decided.
pub(crate) async fn sweep(core: &Arc<Core>, now: Millis) -> usize {
    let mut n = 0;
    for p in core.store.list_pending_permissions(None).unwrap_or_default() {
        let (Some(deadline), Some(rec)) = (p.deadline_ms, p.recommended.clone()) else { continue };
        if deadline > now {
            continue;
        }
        let waited = waited_text(core, Kind::Command, p.deadline_ms, p.created_ms);
        let preface = timeout_text::decided(&waited, rec.label());
        let resolution = match &rec {
            Recommended::AllowOnce | Recommended::Approve | Recommended::Answers { .. } => PermissionResolution::Allowed { scope: PermissionScope::Once },
            Recommended::Deny { instead } => PermissionResolution::Denied { reason: Some(denial_text(&preface, instead.as_deref())) },
            Recommended::Reject => PermissionResolution::Denied { reason: Some(denial_text(&preface, None)) },
        };
        match core.resolve_permission_by_timeout(p.id, resolution, &preface) {
            Ok(_) => n += 1,
            Err(e) => tracing::debug!("timeout of permission {}: {}", p.id, e.message),
        }
    }
    for d in crate::plans::list(core, None, None, true).unwrap_or_default() {
        let (Some(deadline), Some(kind)) = (d.deadline_ms, Kind::of(&d)) else { continue };
        if deadline > now || d.recommended.is_none() {
            continue;
        }
        let waited = waited_text(core, kind, d.deadline_ms, d.created_ms);
        match crate::plans::answer_by_timeout(core, d.agent, d.id, &waited).await {
            Ok(_) => n += 1,
            Err(e) => tracing::debug!("timeout of card {}: {}", d.id, e.message),
        }
    }
    n
}

/// The reason of a denial taken by the timeout: the preface, then what to do instead.
fn denial_text(preface: &str, instead: Option<&str>) -> String {
    match instead.map(str::trim).filter(|s| !s.is_empty()) {
        Some(i) => format!("{preface} Instead: {i}"),
        None => format!("{preface} Don't retry it; choose another approach, or ask the owner with ask_user and keep working."),
    }
}

// ───────────────────────────── requests ─────────────────────────────

/// `WaitForMe`.
pub(crate) async fn handle(core: &Arc<Core>, req: Request) -> RpcResult<Response> {
    let Request::WaitForMe { prompt } = req else { return Err(RpcError::bad_request("not an approvals request")) };
    wait_for_me(core, prompt)?;
    Ok(Response::Ok)
}

/// Remove the deadline of one prompt, for good.
pub(crate) fn wait_for_me(core: &Core, prompt: PromptRef) -> RpcResult<()> {
    match prompt {
        PromptRef::Permission(id) => {
            let mut p = core.store.get_permission(id)?.ok_or_else(|| RpcError::not_found(format!("permission {id}")))?;
            if p.resolution != PermissionResolution::Pending {
                return Err(RpcError::new(ErrorCode::Conflict, "this prompt was already answered"));
            }
            WAIT_FOR_ME.lock().insert(prompt);
            if p.deadline_ms.is_some() {
                p.deadline_ms = None;
                core.store.upsert_permission(&p)?;
                core.publish(Event::PermissionRequested(p));
            }
        }
        PromptRef::Decision(id) => {
            let d = crate::plans::list(core, None, None, false)?.into_iter().find(|d| d.id == id).ok_or_else(|| RpcError::not_found(format!("decision {id}")))?;
            if !d.state.is_pending() {
                return Err(RpcError::new(ErrorCode::Conflict, "this card was already answered"));
            }
            WAIT_FOR_ME.lock().insert(prompt);
            if d.deadline_ms.is_some() {
                crate::plans::set_deadline(core, d.agent, d.id, None);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
