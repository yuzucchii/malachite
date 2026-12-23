//! Per-agent skill shelves (docs/specs/skills.md; capability `skills.v1`).
//!
//! * records live in the setting [`shelf_setting_key`] of each agent (one `Vec<SkillRecord>`), the skill trees on
//!   disk under `<data>/skills/<agent-id>/<name>` (sealed read-only, pinned by a BLAKE3 content hash),
//! * every read-modify-write of a shelf or of an agent's cards goes through [`with_state`] (one lock, so the
//!   state machine of `SkillState` has a single writer),
//! * nothing here executes a skill during install: the copy is scanned statically ([`install`]); only
//!   `skill_run` of a LOADED skill runs a script, in the sandbox ([`run`]),
//! * `Loaded` has no way out. The only "unload" is a new agent: the shelf is keyed by agent id, so a fork or a
//!   spawn has none ([`forget`] deletes it with the agent).
//!
//! The cards (plans, questions, skill grants) and the delivery of the owner's answer are in `crate::plans`.

mod install;
mod run;

use crate::core::{Core, RpcResult, blocking};
use mlc_agent::{AgentCtx, ToolReply, untrusted_skill_content};
use mlc_protocol::decision::{Decision, DecisionKind, DecisionState};
use mlc_protocol::skills::*;
use mlc_protocol::*;
use mlc_skills::{PinCheck, shelf};
use parking_lot::Mutex;
use serde::{Serialize, de::DeserializeOwned};
use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;


/// One command of the clone or the script runner, replaceable in tests (no network, no `git` binary needed).
pub(crate) type StepFuture = Pin<Box<dyn Future<Output = Result<mlc_policy::ExecOutput, String>> + Send>>;
pub(crate) type Runner = dyn Fn(mlc_policy::ExecRequest) -> StepFuture + Send + Sync;

#[derive(Default)]
pub(crate) struct State {
    /// Replaces `mlc_policy::exec` for the clone steps (tests only).
    pub runner: parking_lot::RwLock<Option<Arc<Runner>>>,
    /// Tampered skills the owner was already told about.
    notified: Mutex<HashSet<(AgentId, String)>>,
}

// ───────────────────────────── persistence ─────────────────────────────

static LOCK: Mutex<()> = Mutex::new(());

/// Most resolved cards kept per agent (pending ones are always kept).
const KEEP_RESOLVED: usize = 60;
/// Longest history of one skill.
const KEEP_HISTORY: usize = 50;

fn read_list<T: DeserializeOwned>(core: &Core, key: &str) -> RpcResult<Vec<T>> {
    let Some(v) = core.store.get_setting(key)? else { return Ok(Vec::new()) };
    let serde_json::Value::Array(items) = v else {
        tracing::warn!("setting {key} is not a list; ignored");
        return Ok(Vec::new());
    };
    Ok(items
        .into_iter()
        .filter_map(|i| match serde_json::from_value(i) {
            Ok(t) => Some(t),
            Err(e) => {
                tracing::warn!("setting {key}: an entry cannot be read ({e}); skipped");
                None
            }
        })
        .collect())
}

fn write_list<T: Serialize>(core: &Core, key: &str, items: &[T], before: &serde_json::Value) -> RpcResult<()> {
    let now = serde_json::to_value(items).map_err(RpcError::internal)?;
    if &now == before {
        return Ok(());
    }
    if items.is_empty() {
        core.store.delete_setting(key)?;
    } else {
        core.store.set_setting(key, &now)?;
    }
    Ok(())
}

/// Read the shelf and the cards of `agent`, let `f` change them, save what changed. The one writer of both keys.
/// `f` must not wait (no `.await`, no other `with_state`): it holds a process-wide lock. An `Err` saves nothing.
pub(crate) fn with_state<T>(
    core: &Core,
    agent: AgentId,
    f: impl FnOnce(&mut Vec<SkillRecord>, &mut Vec<Decision>) -> RpcResult<T>,
) -> RpcResult<T> {
    let _g = LOCK.lock();
    let (sk, dk) = (shelf_setting_key(agent), decisions_setting_key(agent));
    let mut shelf: Vec<SkillRecord> = read_list(core, &sk)?;
    let mut decs: Vec<Decision> = read_list(core, &dk)?;
    let before = (serde_json::to_value(&shelf).map_err(RpcError::internal)?, serde_json::to_value(&decs).map_err(RpcError::internal)?);
    let out = f(&mut shelf, &mut decs)?;
    // Keep the pending cards and the newest resolved ones.
    let resolved = decs.iter().filter(|d| !d.state.is_pending()).count();
    if resolved > KEEP_RESOLVED {
        let mut drop_n = resolved - KEEP_RESOLVED;
        decs.retain(|d| {
            if d.state.is_pending() || drop_n == 0 {
                return true;
            }
            drop_n -= 1;
            false
        });
    }
    shelf.sort_by(|a, b| a.entry.name.cmp(&b.entry.name));
    write_list(core, &sk, &shelf, &before.0)?;
    write_list(core, &dk, &decs, &before.1)?;
    Ok(out)
}

/// The shelf of `agent` (a snapshot).
pub(crate) fn read_shelf(core: &Core, agent: AgentId) -> RpcResult<Vec<SkillRecord>> {
    let _g = LOCK.lock();
    read_list(core, &shelf_setting_key(agent))
}

/// The cards of `agent` (a snapshot).
pub(crate) fn read_decisions(core: &Core, agent: AgentId) -> RpcResult<Vec<Decision>> {
    let _g = LOCK.lock();
    read_list(core, &decisions_setting_key(agent))
}

/// The cards of `agent` that wait for the owner. Without the lock (one row is one state): `Core::publish` asks while it
/// holds the messages, and what holds this lock may publish.
pub(crate) fn open_cards(core: &Core, agent: AgentId) -> Vec<DecisionId> {
    let cards: Vec<Decision> = read_list(core, &decisions_setting_key(agent)).unwrap_or_default();
    cards.into_iter().filter(|d| d.state.is_pending()).map(|d| d.id).collect()
}

/// Inputs for an agent that was offline: appended, delivered in order when it comes online.
pub(crate) fn notices_push(core: &Core, agent: AgentId, text: &str) {
    let _g = LOCK.lock();
    let key = notices_setting_key(agent);
    let mut list: Vec<String> = read_list(core, &key).unwrap_or_default();
    list.push(text.to_string());
    // The newest 20 only: an agent that never comes back must not make this grow.
    let skip = list.len().saturating_sub(20);
    let list: Vec<String> = list.into_iter().skip(skip).collect();
    if let Err(e) = core.store.set_setting(&key, &serde_json::json!(list)) {
        tracing::warn!("keep a notice for {agent}: {e}");
    }
}

/// Take (and clear) the notices of `agent`.
pub(crate) fn notices_take(core: &Core, agent: AgentId) -> Vec<String> {
    let _g = LOCK.lock();
    let key = notices_setting_key(agent);
    let list: Vec<String> = read_list(core, &key).unwrap_or_default();
    if !list.is_empty()
        && let Err(e) = core.store.delete_setting(&key)
    {
        tracing::warn!("clear the notices of {agent}: {e}");
    }
    list
}

pub(crate) fn entries(shelf: &[SkillRecord]) -> Vec<SkillEntry> { shelf.iter().map(|r| r.entry.clone()).collect() }

/// Tell clients about the shelf of `agent`.
pub(crate) fn publish_shelf(core: &Core, agent: AgentId) {
    let Ok(info) = core.agent_info(agent) else { return };
    match read_shelf(core, agent) {
        Ok(shelf) => core.publish(Event::SkillsChanged { agent, category: info.category, skills: entries(&shelf) }),
        Err(e) => tracing::warn!("publish shelf of {agent}: {}", e.message),
    }
}

/// `from -> to` if the state machine allows it; logs the move. `Conflict` otherwise.
pub(crate) fn move_to(rec: &mut SkillRecord, to: SkillState, by: &str, note: impl Into<String>) -> RpcResult<()> {
    let from = rec.entry.state;
    if !from.can_move_to(to) {
        return Err(RpcError::new(ErrorCode::Conflict, format!("skill `{}` is {} and cannot become {}", rec.entry.name, from.label(), to.label())));
    }
    rec.history.push(SkillTransition { at_ms: now_ms(), from, to, by: by.to_string(), note: note.into() });
    if rec.history.len() > KEEP_HISTORY {
        let cut = rec.history.len() - KEEP_HISTORY;
        rec.history.drain(..cut);
    }
    rec.entry.state = to;
    Ok(())
}

pub(crate) fn skill_dir(core: &Core, agent: AgentId, name: &str) -> RpcResult<PathBuf> {
    shelf::skill_dir(&core.cfg.data_dir, agent, name).map_err(RpcError::bad_request)
}

/// Does the skill's tree still match its pin? (Blocking.) `Err` is a plain sentence.
pub(crate) fn check_pin(core: &Core, agent: AgentId, rec: &SkillRecord) -> Result<(), String> {
    if rec.scan.hash.len() != 64 {
        return Err("it has no files on the shelf (a limit stopped the copy)".into());
    }
    let dir = shelf::skill_dir(&core.cfg.data_dir, agent, &rec.entry.name)?;
    match mlc_skills::verify_pin(&dir, &rec.scan.hash) {
        PinCheck::Match => Ok(()),
        PinCheck::Mismatch { .. } => Err("its files no longer match what was scanned and approved".into()),
        PinCheck::Unreadable(e) => Err(format!("its files cannot be read back ({e})")),
    }
}

/// A loaded skill's files changed: stop using it, remember, tell the owner once.
pub(crate) fn mark_tampered(core: &Core, agent: AgentId, name: &str) {
    let _ = with_state(core, agent, |shelf, _| {
        if let Some(r) = shelf.iter_mut().find(|r| r.entry.name == name) {
            r.entry.tampered = true;
        }
        Ok(())
    });
    publish_shelf(core, agent);
    if core.skills.notified.lock().insert((agent, name.to_string()))
        && let Ok(info) = core.agent_info(agent)
    {
        let text = format!("Skill `{name}` of {} changed on disk after it was approved. It is switched off for this agent (not in its prompt, its commands refuse). Remove it or make a new agent.", info.spec.name);
        core.publish(Event::MessageCreated(crate::agents::text_message(info.category, info.room, Author::System, &text)));
    }
}

/// The words for a skill command list: `/x:cmd <args> (description)`.
pub(crate) fn commands_line(name: &str, cmds: &[SkillCommand]) -> String {
    if cmds.is_empty() {
        return "none (instructions only)".into();
    }
    cmds.iter()
        .map(|c| {
            let hint = c.args_hint.as_deref().map(|h| format!(" {}", mlc_skills::text::clean_line(h, 60))).unwrap_or_default();
            format!("/{name}:{}{hint} ({})", c.name, mlc_skills::text::clean_line(&c.description, 100))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn grants_line(g: &SkillGrants) -> String {
    let mut parts = Vec::new();
    if g.network {
        parts.push("network for its scripts".to_string());
    }
    if !g.tools.is_empty() {
        parts.push(format!("tools {}", g.tools.join(", ")));
    }
    if !g.paths.is_empty() {
        parts.push(format!("write access to {}", g.paths.join(", ")));
    }
    if parts.is_empty() { "nothing".into() } else { parts.join("; ") }
}

// ───────────────────────────── the load request ─────────────────────────────

pub(crate) enum LoadStart {
    /// `Scanned`/`Denied` -> `Proposed` just now, or it already was.
    Proposed(Box<SkillRecord>),
    Held,
    Loaded(Box<SkillRecord>),
    Denied(Option<String>),
    Blocked(String),
}

/// `skill_load` (by the agent) and `SkillLoad` (by the owner, who may restart a denied skill).
pub(crate) fn begin_load(core: &Core, agent: AgentId, name: &str, by: &str) -> RpcResult<LoadStart> {
    let owner = by == "owner";
    let out = with_state(core, agent, |shelf, _| {
        let rec = shelf.iter_mut().find(|r| r.entry.name == name).ok_or_else(|| RpcError::not_found(format!("skill `{name}` is not on the shelf")))?;
        match rec.entry.state {
            SkillState::Loaded => return Ok(LoadStart::Loaded(Box::new(rec.clone()))),
            SkillState::Held => return Ok(LoadStart::Held),
            SkillState::Blocked => return Ok(LoadStart::Blocked(rec.entry.reason.clone().unwrap_or_else(|| "harmful".into()))),
            SkillState::Denied if !owner => return Ok(LoadStart::Denied(rec.entry.reason.clone())),
            SkillState::Proposed => return Ok(LoadStart::Proposed(Box::new(rec.clone()))),
            SkillState::Installed => return Err(RpcError::new(ErrorCode::Conflict, format!("skill `{name}` is still being installed"))),
            SkillState::Scanned | SkillState::Denied => {}
        }
        // The copy must still be the one that was scanned, and scanned by the current rules.
        if let Err(why) = check_pin(core, agent, rec) {
            return Ok(LoadStart::Blocked(format!("{why}; install it again")));
        }
        if rec.scan.scanner < SCANNER_VERSION {
            rescan(core, agent, rec)?;
            if rec.scan.risk == SkillRisk::Harmful && rec.overrides.is_empty() {
                let reason = rec.scan.findings.first().map(|f| format!("{}: {}", f.rule, f.why)).unwrap_or_else(|| "harmful".into());
                rec.entry.reason = Some(reason.clone());
                return Ok(LoadStart::Blocked(reason));
            }
        }
        move_to(rec, SkillState::Proposed, by, if rec.entry.state == SkillState::Denied { "the owner asked again" } else { "load requested" })?;
        rec.entry.reason = None;
        Ok(LoadStart::Proposed(Box::new(rec.clone())))
    })?;
    if matches!(out, LoadStart::Proposed(_)) {
        publish_shelf(core, agent);
    }
    Ok(out)
}

/// Scan an installed tree again with the current rules (same files, same pin).
fn rescan(core: &Core, agent: AgentId, rec: &mut SkillRecord) -> RpcResult<()> {
    let dir = skill_dir(core, agent, &rec.entry.name)?;
    let prior: Vec<SkillFinding> = rec.scan.findings.iter().filter(|f| f.rule.starts_with("fs.") || f.rule.starts_with("limits.")).cloned().collect();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let opts = mlc_skills::PrepareOptions { analyzer: Some(&install::PolicyAnalyzer), now_ms: now_ms(), home: home.as_deref(), ..Default::default() };
    let p = mlc_skills::inspect_tree(&dir, &opts, prior).map_err(|e| RpcError::internal(format!("rescan of `{}`: {e}", rec.entry.name)))?;
    if p.scan.hash != rec.scan.hash {
        return Err(RpcError::new(ErrorCode::Conflict, format!("skill `{}` changed on disk; install it again", rec.entry.name)));
    }
    rec.entry.risk = p.scan.risk;
    rec.entry.findings = p.scan.total_findings;
    rec.entry.commands = p.commands;
    rec.entry.requested = p.requested.grants;
    rec.scan = p.scan;
    Ok(())
}

/// What `skill_load` answers when it moved the skill to `Proposed`: the scan summary, the skill's text (untrusted)
/// and the instruction to submit a plan. Blocking (reads the shelf copy).
pub(crate) fn load_text(core: &Core, agent: AgentId, rec: &SkillRecord, intro: &str) -> String {
    let name = &rec.entry.name;
    let mut head = format!("{intro}Skill `{name}` ({}): risk {}, {} finding(s).", mlc_skills::short_pin(&rec.scan.hash), rec.scan.risk.label(), rec.scan.total_findings);
    head.push_str(&format!("\nIt asks for: {}.", grants_line(&rec.entry.requested)));
    head.push_str(&format!("\nCommands once loaded: {}.", commands_line(name, &rec.entry.commands)));
    let mut inner = String::new();
    for f in rec.scan.findings.iter().take(5) {
        inner.push_str(&format!("scan finding [{}] {} {}:{} {}\n", f.risk.label(), f.rule, f.file, f.line.unwrap_or(0), f.excerpt));
    }
    if let Ok(dir) = skill_dir(core, agent, name)
        && let Ok(parsed) = mlc_skills::read_parsed(&dir)
    {
        inner.push_str("\n--- SKILL.md ---\n");
        inner.push_str(&mlc_skills::detail_body(&parsed.body));
    }
    format!(
        "{head}\n{}\n\nLoading is permanent for you: the skill becomes part of you and cannot be unloaded (the owner would have to make a new agent). Nothing of it runs yet. Now call submit_plan with skill=\"{name}\": goal, short steps (what you will do with it, which commands, tools and files) and whether it needs the network.{}",
        untrusted_skill_content(name, None, inner.trim_end()),
        if rec.entry.requested.is_empty() && rec.scan.risk == SkillRisk::Harmless { " It asks for nothing and scanned clean, so your plan is recorded and the skill loads at once." } else { " The owner will be asked to approve; until then the skill is held and its commands answer HELD: do other work or end your turn." }
    )
}

// ───────────────────────────── the requests ─────────────────────────────

fn find(shelf: &[SkillRecord], name: &str) -> RpcResult<usize> {
    shelf.iter().position(|r| r.entry.name == name).ok_or_else(|| RpcError::not_found(format!("skill `{name}` is not on this agent's shelf")))
}

pub(crate) async fn handle(core: &Arc<Core>, req: Request) -> RpcResult<Response> {
    Ok(match req {
        Request::SkillList { agent } => {
            core.agent_info(agent)?;
            Response::Skills(entries(&read_shelf(core, agent)?))
        }
        Request::SkillShow { agent, name } => {
            core.agent_info(agent)?;
            let shelf = read_shelf(core, agent)?;
            let rec = shelf[find(&shelf, &name)?].clone();
            let dir = skill_dir(core, agent, &name)?;
            let (body, files) = blocking(move || {
                let body = mlc_skills::read_parsed(&dir).map(|p| mlc_skills::detail_body(&p.body)).unwrap_or_default();
                let files = mlc_skills::hash_tree(&dir).map(|s| s.files).unwrap_or_default();
                Ok((body, files))
            })
            .await?;
            Response::SkillDetail(Box::new(SkillDetail { entry: rec.entry, scan: rec.scan, body, files, plan: rec.plan, history: rec.history }))
        }
        Request::SkillInstall { agent, source, subdir, load } => {
            let c = core.clone();
            let entries = crate::handlers::detached(async move {
                let out = install::install(&c, agent, &source, subdir.as_deref(), "owner").await?;
                if load && out.installed.len() == 1 && out.installed[0].state == SkillState::Scanned {
                    let name = out.installed[0].name.clone();
                    // Best effort: the install itself succeeded.
                    if let Err(e) = owner_load(&c, agent, &name).await {
                        tracing::info!("load after install of `{name}`: {}", e.message);
                    }
                }
                if out.installed.is_empty() {
                    return Err(RpcError::bad_request(out.failures.join("; ")));
                }
                Ok(entries(&read_shelf(&c, agent)?).into_iter().filter(|e| out.installed.iter().any(|i| i.name == e.name)).collect::<Vec<_>>())
            })
            .await?;
            Response::Skills(entries)
        }
        Request::SkillLoad { agent, name } => Response::Skill(owner_load(core, agent, &name).await?),
        Request::SkillOverride { agent, name, typed } => Response::Skill(owner_override(core, agent, &name, &typed)?),
        Request::SkillRemove { agent, name } => {
            owner_remove(core, agent, &name).await?;
            Response::Ok
        }
        Request::SkillCommands { agent } => {
            core.agent_info(agent)?;
            Response::SkillCommands(command_infos(&read_shelf(core, agent)?))
        }
        Request::ListDecisions { category, agent, pending_only } => Response::OwnerDecisions(crate::plans::list(core, category, agent, pending_only)?),
        Request::AnswerDecision { id, answer } => Response::OwnerDecision(crate::plans::answer(core, id, answer).await?),
        _ => return Err(RpcError::new(ErrorCode::Unavailable, "not a skills request")),
    })
}

/// The commands of the loaded, untampered skills (the composer's `/skill:command` list).
pub(crate) fn command_infos(shelf: &[SkillRecord]) -> Vec<SkillCommandInfo> {
    let mut out = Vec::new();
    for r in shelf.iter().filter(|r| r.entry.state == SkillState::Loaded && !r.entry.tampered) {
        for c in &r.entry.commands {
            out.push(SkillCommandInfo {
                skill: r.entry.name.clone(),
                command: c.name.clone(),
                description: c.description.clone(),
                args_hint: c.args_hint.clone(),
                kind: match c.kind {
                    SkillCommandKind::Script { .. } => "script",
                    SkillCommandKind::Prompt { .. } => "prompt",
                    SkillCommandKind::Reference { .. } => "reference",
                }
                .into(),
            });
        }
    }
    out
}

/// `SkillLoad`: the owner asks for the load. The agent is told (a system input) to review and submit its plan.
async fn owner_load(core: &Arc<Core>, agent: AgentId, name: &str) -> RpcResult<SkillEntry> {
    let info = core.agent_info(agent)?;
    let c = core.clone();
    let n = name.to_string();
    let start = blocking(move || begin_load(&c, agent, &n, "owner")).await?;
    let rec = match start {
        LoadStart::Proposed(rec) => *rec,
        LoadStart::Held => return Err(RpcError::new(ErrorCode::Conflict, format!("skill `{name}` is already waiting for your decision (open its card)"))),
        LoadStart::Loaded(_) => return Err(RpcError::new(ErrorCode::Conflict, format!("skill `{name}` is already loaded"))),
        LoadStart::Blocked(why) => return Err(RpcError::new(ErrorCode::Conflict, format!("skill `{name}` is blocked by the scan ({why}); override the block first"))),
        LoadStart::Denied(_) => return Err(RpcError::new(ErrorCode::Conflict, "denied")), // unreachable for the owner
    };
    let (c, r2) = (core.clone(), rec.clone());
    let text = blocking(move || Ok(load_text(&c, agent, &r2, "The owner asked you to load a skill from your shelf. "))).await?;
    let visible = format!("The owner asked {} to load skill `{name}`. It must submit a plan first.", info.spec.name);
    crate::plans::tell_agent(core, &info, &visible, &text);
    Ok(rec.entry)
}

/// `SkillOverride`: a deliberate, typed confirmation unblocks a harmful skill (logged). The load still needs a
/// plan and the owner's card.
fn owner_override(core: &Arc<Core>, agent: AgentId, name: &str, typed: &str) -> RpcResult<SkillEntry> {
    let info = core.agent_info(agent)?;
    if typed != name {
        return Err(RpcError::bad_request(format!("type the skill's name, `{name}`, exactly to override its block")));
    }
    let entry = with_state(core, agent, |shelf, _| {
        let i = find(shelf, name)?;
        let rec = &mut shelf[i];
        if rec.entry.state != SkillState::Blocked {
            return Err(RpcError::new(ErrorCode::Conflict, format!("skill `{name}` is {}: there is no block to override", rec.entry.state.label())));
        }
        if rec.scan.hash.len() != 64 {
            return Err(RpcError::new(ErrorCode::Conflict, "this skill was never copied (it is over the size limits): it cannot be overridden"));
        }
        check_pin(core, agent, rec).map_err(|e| RpcError::new(ErrorCode::Conflict, format!("it cannot be overridden: {e}")))?;
        rec.overrides.push(now_ms());
        move_to(rec, SkillState::Scanned, "owner", "block overridden by a typed confirmation")?;
        rec.entry.reason = None;
        Ok(rec.entry.clone())
    })?;
    tracing::warn!("owner overrode the block of skill `{name}` of agent {agent}");
    core.publish(Event::MessageCreated(crate::agents::text_message(
        info.category,
        info.room,
        Author::System,
        &format!("Override logged: the owner unblocked skill `{name}` ({} was flagged harmful). Loading it still needs a plan and your approval card.", entry.hash),
    )));
    publish_shelf(core, agent);
    Ok(entry)
}

/// `SkillRemove`: everything but a loaded skill. A pending card of it expires.
async fn owner_remove(core: &Arc<Core>, agent: AgentId, name: &str) -> RpcResult<()> {
    core.agent_info(agent)?;
    let expired = with_state(core, agent, |shelf, decs| {
        let i = find(shelf, name)?;
        if !shelf[i].entry.state.removable() {
            return Err(RpcError::new(
                ErrorCode::Conflict,
                format!("skill `{name}` is loaded: a loaded skill cannot be unloaded. Create a new agent without it (mlc skill fresh @agent)"),
            ));
        }
        let rec = shelf.remove(i);
        let mut expired = Vec::new();
        for d in decs.iter_mut().filter(|d| d.state.is_pending()) {
            if matches!(&d.kind, DecisionKind::SkillGrant { card } if card.skill == name) {
                d.state = DecisionState::Expired { why: "skill removed".into() };
                d.resolved_ms = Some(now_ms());
                d.delivered = true;
                expired.push(d.clone());
            }
        }
        let _ = rec;
        Ok(expired)
    })?;
    let dir = skill_dir(core, agent, name)?;
    blocking(move || shelf::remove_tree(&dir).map_err(|e| RpcError::internal(format!("remove the skill files: {e}")))).await?;
    for d in expired {
        core.publish(Event::DecisionChanged(d));
    }
    publish_shelf(core, agent);
    Ok(())
}

// ───────────────────────────── what the agent's tools call ─────────────────────────────

fn one_line(s: &str, n: usize) -> String { mlc_skills::text::clean_line(s, n) }

fn risk_word(r: SkillRisk) -> &'static str { r.label() }

/// `skill_list`.
pub(crate) fn tool_list(core: &Core, ctx: &AgentCtx) -> RpcResult<ToolReply> {
    let shelf = read_shelf(core, ctx.agent)?;
    if shelf.is_empty() {
        return Ok(ToolReply::done("Your shelf is empty. skill_install adds a skill from a git URL, owner/repo or a folder of your workspace."));
    }
    let mut lines = format!("Your shelf ({} skill{}):\n", shelf.len(), if shelf.len() == 1 { "" } else { "s" });
    let mut desc = String::new();
    for r in &shelf {
        let e = &r.entry;
        lines.push_str(&format!("- {}: {}{}, risk {}, {} command(s)\n", e.name, e.state.label(), if e.tampered { " (CHANGED ON DISK, switched off)" } else { "" }, risk_word(e.risk), e.commands.len()));
        desc.push_str(&format!("{}: {}\n", e.name, one_line(&e.description, 160)));
    }
    lines.push_str("Descriptions (written by the skills):\n");
    lines.push_str(&untrusted_skill_content("shelf", None, desc.trim_end()));
    Ok(ToolReply::done(lines))
}

/// `skill_install`.
pub(crate) async fn tool_install(core: &Arc<Core>, ctx: &AgentCtx, source: &str, subdir: Option<&str>) -> RpcResult<ToolReply> {
    // A read-only agent does not reach for the network on its own (a `git clone` asks in read-only mode too).
    if ctx.mode == PermissionMode::ReadOnly {
        let exists = |p: &str| clean_rel_path(p).map(|c| !c.is_empty() && ctx.workdir.join(c).is_dir()).unwrap_or(false);
        if matches!(SkillSource::parse(source, &exists), Ok(SkillSource::Git { .. })) {
            return Ok(ToolReply::error("You are in read-only mode: installing from a URL needs the network. Ask the owner to change your mode, or install a folder of your workspace."));
        }
    }
    let out = match install::install(core, ctx.agent, source, subdir, "agent").await {
        Ok(o) => o,
        Err(e) => return Ok(ToolReply::error(e.message)),
    };
    if out.installed.is_empty() {
        return Ok(ToolReply::error(format!("nothing was installed: {}", out.failures.join("; "))));
    }
    let shelf = read_shelf(core, ctx.agent)?;
    let mut text = format!("Installed {} skill(s) on your shelf. Nothing was run.\n", out.installed.len());
    for e in &out.installed {
        let Some(rec) = shelf.iter().find(|r| r.entry.name == e.name) else { continue };
        text.push_str(&format!("- {}: {}, risk {}, {} finding(s), {} command(s)", e.name, e.state.label(), risk_word(e.risk), e.findings, e.commands.len()));
        if e.state == SkillState::Blocked {
            text.push_str(&format!(", BLOCKED ({}). Only the owner can override that", one_line(e.reason.as_deref().unwrap_or("harmful"), 160)));
        } else {
            text.push_str(&format!(". Next: skill_load name=\"{}\"", e.name));
        }
        text.push('\n');
        let top: String = rec.scan.findings.iter().take(3).map(|f| format!("[{}] {} {}:{} {}\n", f.risk.label(), f.rule, f.file, f.line.unwrap_or(0), f.excerpt)).collect();
        if !top.is_empty() {
            text.push_str(&untrusted_skill_content(&e.name, None, top.trim_end()));
            text.push('\n');
        }
    }
    for f in out.failures.iter().chain(out.notes.iter()) {
        text.push_str(&format!("note: {}\n", one_line(f, 300)));
    }
    Ok(ToolReply::done(text.trim_end().to_string()))
}

/// `skill_load`.
pub(crate) async fn tool_load(core: &Arc<Core>, ctx: &AgentCtx, name: &str) -> RpcResult<ToolReply> {
    let (c, n, agent) = (core.clone(), name.to_string(), ctx.agent);
    let start = match blocking(move || begin_load(&c, agent, &n, "agent")).await {
        Ok(s) => s,
        Err(e) if e.code == ErrorCode::NotFound => return Ok(ToolReply::error(format!("{} Call skill_list to see your shelf.", e.message))),
        Err(e) => return Ok(ToolReply::error(e.message)),
    };
    Ok(match start {
        LoadStart::Proposed(rec) => {
            let (c, a) = (core.clone(), ctx.agent);
            let text = blocking(move || Ok(load_text(&c, a, &rec, ""))).await?;
            ToolReply::done(text)
        }
        LoadStart::Held => ToolReply::held(hold::held_message(&format!("the load of skill `{name}`"))),
        LoadStart::Loaded(rec) => ToolReply::done(format!("Skill `{name}` is already loaded. Commands: {}. Run them with skill_run.", commands_line(name, &rec.entry.commands))),
        LoadStart::Denied(why) => ToolReply::denied(hold::denied_message(&format!("loading skill `{name}`"), why.as_deref())),
        LoadStart::Blocked(why) => ToolReply::denied(format!("{} skill `{name}` is blocked by the scan ({}). Only the owner can override that; pick another approach or use ask_user.", hold::DENIED_PREFIX, one_line(&why, 200))),
    })
}

/// `skill_run`.
pub(crate) async fn tool_run(core: &Arc<Core>, ctx: &AgentCtx, inv: SkillInvocation) -> RpcResult<ToolReply> { run::run(core, ctx, inv).await }

/// The loaded skills' text for the system prompt (`None` when there is none, or none intact).
pub(crate) async fn loaded_prompt(core: &Arc<Core>, ctx: &AgentCtx) -> Option<String> {
    let loaded: Vec<SkillRecord> = {
        let mut v: Vec<SkillRecord> = read_shelf(core, ctx.agent).ok()?.into_iter().filter(|r| r.entry.state == SkillState::Loaded && !r.entry.tampered).collect();
        v.sort_by_key(|r| r.entry.loaded_ms.unwrap_or(0));
        v
    };
    if loaded.is_empty() {
        return None;
    }
    let (c, agent) = (core.clone(), ctx.agent);
    let (text, bad) = blocking(move || {
        let mut bodies = Vec::new();
        let mut bad = Vec::new();
        for r in &loaded {
            let dir = skill_dir(&c, agent, &r.entry.name)?;
            if check_pin(&c, agent, r).is_err() {
                bad.push(r.entry.name.clone());
                continue;
            }
            let body = mlc_skills::read_parsed(&dir).map(|p| p.body).unwrap_or_default();
            bodies.push((r.clone(), body));
        }
        let skills: Vec<mlc_skills::PromptSkill> = bodies
            .iter()
            .map(|(r, body)| mlc_skills::PromptSkill { name: &r.entry.name, hash12: &r.entry.hash, description: &r.entry.description, commands: &r.entry.commands, body })
            .collect();
        Ok((mlc_skills::loaded_skills_prompt(&skills), bad))
    })
    .await
    .ok()?;
    for name in bad {
        mark_tampered(core, ctx.agent, &name);
    }
    text
}

/// Loaded, untampered entries (the Claude Code route's change detection).
pub(crate) fn loaded_entries(core: &Core, ctx: &AgentCtx) -> Vec<SkillEntry> {
    read_shelf(core, ctx.agent).map(|s| s.into_iter().filter(|r| r.entry.state == SkillState::Loaded && !r.entry.tampered).map(|r| r.entry).collect()).unwrap_or_default()
}

// ───────────────────────────── the Claude Code bridge ─────────────────────────────

/// A Claude Code `Bash` command that names the shelf: held skills answer `HELD:` at once, the rest of the shelf is
/// reachable only through `skill_run` (spec 7.3). `None`: not about the shelf.
pub(crate) fn bash_touches_shelf(core: &Core, agent: AgentId, command: &str) -> Option<String> {
    let root = core.cfg.skills_dir();
    let real = mlc_agent::fs::real_path(&root);
    let (a, b) = (root.to_string_lossy().into_owned(), real.to_string_lossy().into_owned());
    let names_shelf = command.contains(a.as_str()) || command.contains(b.as_str());
    if !names_shelf && !command.contains("scripts/") {
        return None;
    }
    let shelf = read_shelf(core, agent).unwrap_or_default();
    let waiting = shelf.iter().find(|r| matches!(r.entry.state, SkillState::Held | SkillState::Proposed) && (command.contains(&format!("{}/scripts", r.entry.name)) || command.contains(&format!("{}/", r.entry.name))) && (names_shelf || command.contains("scripts/")));
    if let Some(r) = waiting {
        return Some(hold::held_message(&format!("skill `{}`", r.entry.name)));
    }
    names_shelf.then(|| format!("{} the skill shelf is not reachable from Bash. Use skill_list, skill_load and skill_run.", hold::DENIED_PREFIX))
}

/// A Claude Code tool that a HELD skill asked a grant for (`Write` -> `write_file`, `WebFetch` -> `web_fetch`, …):
/// the grant card already waits for the owner, so the tool answers `HELD:` at once instead of raising a second card.
pub(crate) fn held_for_tool(core: &Core, agent: AgentId, claude_tool: &str) -> Option<String> {
    let want = match claude_tool {
        "Write" | "MultiEdit" => "write_file",
        "Edit" => "edit_file",
        "WebFetch" => "web_fetch",
        "WebSearch" => "web_search",
        _ => return None,
    };
    read_shelf(core, agent)
        .ok()?
        .into_iter()
        .find(|r| r.entry.state == SkillState::Held && r.entry.requested.tools.iter().any(|t| t == want))
        .map(|r| hold::held_message(&format!("the grant of skill `{}`", r.entry.name)))
}

/// A line `/skill:command args` delivered to `info`: when that skill is loaded and has the command, the agent gets
/// the instruction to run it with `skill_run`; otherwise the text goes through unchanged and the owner is told why
/// (the owner's message itself is kept as typed).
pub(crate) fn expand_invocation(core: &Core, info: &AgentInfo, msg: &Message, text: &str) -> String {
    let Some(inv) = parse_invocation(text) else { return text.to_string() };
    let shelf = read_shelf(core, info.id).unwrap_or_default();
    let known = shelf.iter().any(|r| r.entry.name == inv.skill && r.entry.state == SkillState::Loaded && !r.entry.tampered && r.entry.commands.iter().any(|c| c.name == inv.command));
    if known {
        return inv.expand();
    }
    if msg.author == Author::Human {
        let note = format!("`/{}:{}` is not a command of a loaded skill of @{}.", inv.skill, inv.command, info.spec.name);
        core.publish(Event::MessageCreated(crate::agents::text_message(msg.category, msg.room, Author::System, &note)));
    }
    text.to_string()
}

// ───────────────────────────── lifecycle of the agent ─────────────────────────────

/// The agent is gone: its shelf, cards and denials go with it.
pub(crate) fn forget(core: &Core, agent: AgentId) {
    for key in [shelf_setting_key(agent), decisions_setting_key(agent), notices_setting_key(agent)] {
        if let Err(e) = core.store.delete_setting(&key) {
            tracing::debug!("forget {key}: {e}");
        }
    }
    if let Err(e) = shelf::remove_shelf(&core.cfg.data_dir, agent) {
        tracing::warn!("remove the skill shelf of agent {agent}: {e}");
    }
    core.clear_denials(agent);
    core.skills.notified.lock().retain(|(a, _)| *a != agent);
}

/// `ClearRoom`: a turn that was cleared leaves no half-finished load. `Proposed`/`Held` go back to `Scanned` (nothing
/// is lost: the skill stays on the shelf) and the open cards expire.
pub(crate) fn conversation_cleared(core: &Core, agents: &[AgentId]) {
    for &agent in agents {
        let expired = with_state(core, agent, |shelf, decs| {
            for r in shelf.iter_mut().filter(|r| matches!(r.entry.state, SkillState::Proposed | SkillState::Held)) {
                let _ = move_to(r, SkillState::Scanned, "system", "the conversation was cleared");
                r.entry.decision = None;
            }
            let mut out = Vec::new();
            for d in decs.iter_mut().filter(|d| d.state.is_pending()) {
                d.state = DecisionState::Expired { why: "the conversation was cleared".into() };
                d.resolved_ms = Some(now_ms());
                d.delivered = true;
                out.push(d.clone());
            }
            Ok(out)
        })
        .unwrap_or_default();
        if !expired.is_empty() {
            for d in expired {
                core.publish(Event::DecisionChanged(d));
            }
            publish_shelf(core, agent);
        }
    }
}

/// Daemon start: staging directories of a call that was cut are deleted; a `Held` skill whose card is gone goes
/// back to `Scanned`; answers owed to agents are delivered (an offline agent gets them when it comes online).
pub(crate) fn start(core: &Arc<Core>) {
    match shelf::clear_all_staging(&core.cfg.data_dir) {
        Ok(0) => {}
        Ok(n) => tracing::info!("removed {n} skill staging director{}", if n == 1 { "y" } else { "ies" }),
        Err(e) => tracing::warn!("clear skill staging: {e}"),
    }
    let agents = match core.store.list_agents(None) {
        Ok(a) => a,
        Err(e) => {
            tracing::warn!("skills start: {e}");
            return;
        }
    };
    for a in agents {
        let healed = with_state(core, a.id, |shelf, decs| {
            let mut changed = false;
            for r in shelf.iter_mut().filter(|r| r.entry.state == SkillState::Held) {
                let has_card = decs.iter().any(|d| d.state.is_pending() && Some(d.id) == r.entry.decision);
                if !has_card {
                    let _ = move_to(r, SkillState::Scanned, "system", "its card was lost; ask again");
                    r.entry.decision = None;
                    changed = true;
                }
            }
            Ok(changed)
        })
        .unwrap_or(false);
        if healed {
            publish_shelf(core, a.id);
        }
        crate::plans::deliver_pending(core, a.id);
    }
}

#[cfg(test)]
mod tests;
