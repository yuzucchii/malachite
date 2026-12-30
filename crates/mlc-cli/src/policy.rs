//! `mlc policy …`: blocked commands and what agents are told instead, approvals ahead of time, and approval timeouts
//! (docs/specs/autonomy.md §4.4, §5). Every change goes through mlcd (`GetPolicy`/`SetBlocks`, the approval requests,
//! the `approvals.*` settings), which checks it and applies it at once.

use crate::cli::{ApprovalsCmd, PolicyCmd, PromptKind};
use crate::commands::Ctx;
use crate::format::decision;
use crate::room::{Directory, resolve_agent, resolve_category, unexpected};
use crate::style::*;
use crate::watch::need;
use crate::{out, out_json, outln};
use anyhow::{Result, anyhow, bail};
use mlc_client::Client;
use mlc_protocol::decision::PlanApproval;
use mlc_protocol::locks::{self, ApprovalEntry, Block, LockRow, PolicyView};
use mlc_protocol::tuning::{TimeoutSetting, settings};
use mlc_protocol::*;
use serde_json::Value;
use std::collections::HashMap;

pub async fn run(ctx: &Ctx, c: &Client, cmd: PolicyCmd) -> Result<i32> {
    match cmd {
        PolicyCmd::Check { project, command } => {
            let cat = resolve_category(c, &project).await?;
            let command = command.join(" ");
            let d = match c.call(Request::CheckCommand { category: cat.id, command }).await? {
                Response::Decision(d) => d,
                other => return Err(unexpected(&other)),
            };
            if ctx.json { out_json(&d) } else { outln(&decision(&d)) }
            Ok(0)
        }
        PolicyCmd::Blocks => {
            need(c, build::caps::POLICY_EDIT_V1)?;
            let v = get(c).await?;
            if ctx.json { out_json(&v) } else { out(&render_blocks(&v)) }
            Ok(0)
        }
        PolicyCmd::Block { pattern, instead } => edit(ctx, c, |v| block(v, &pattern.join(" "), instead.as_deref())).await,
        PolicyCmd::Unblock { name } => edit(ctx, c, |v| unblock(v, &name)).await,
        PolicyCmd::Instead { name, text } => edit(ctx, c, |v| set_instead(v, &name, &text.join(" "))).await,
        PolicyCmd::Reset { name } => edit(ctx, c, |v| reset(v, &name)).await,
        PolicyCmd::Approvals { cmd } => approvals(ctx, c, cmd).await,
        PolicyCmd::Timeout { value, kind } => timeout(ctx, c, &value.join(" "), kind).await,
        PolicyCmd::Plans { agent, mode } => plans(ctx, c, &agent, mode.as_deref()).await,
    }
}

async fn get(c: &Client) -> Result<PolicyView> {
    match c.call(Request::GetPolicy).await? {
        Response::Policy(v) => Ok(v),
        other => Err(unexpected(&other)),
    }
}

/// What an edit sends and what it prints afterwards.
#[derive(Debug)]
pub struct Change {
    pub blocks: Vec<Block>,
    pub unblocked: Vec<String>,
    /// The name of the row to show afterwards (`None`: nothing left to show).
    pub row: Option<String>,
    /// One line saying what changed.
    pub said: String,
}

/// Read the policy, apply `f`, send `SetBlocks`, print what changed.
async fn edit(ctx: &Ctx, c: &Client, f: impl FnOnce(&PolicyView) -> Result<Change>) -> Result<i32> {
    need(c, build::caps::POLICY_EDIT_V1)?;
    let v = get(c).await?;
    let ch = f(&v)?;
    let after = match c.call(Request::SetBlocks { blocks: ch.blocks, unblocked: ch.unblocked }).await? {
        Response::Policy(v) => v,
        other => return Err(unexpected(&other)),
    };
    if ctx.json {
        out_json(&after);
        return Ok(0);
    }
    let mut s = format!("{}\n", ch.said);
    if let Some(row) = ch.row.as_deref().and_then(|n| find_row(&after, n)) {
        s.push_str(&render_row(row));
    }
    out(&s);
    Ok(0)
}

/// The table row a name belongs to (any name of a default group, or an owner's pattern).
pub fn find_row<'a>(v: &'a PolicyView, name: &str) -> Option<&'a LockRow> {
    let name = name.trim();
    v.locks.iter().find(|r| if r.custom { r.names[0] == name } else { locks::default_lock(name).is_some_and(|l| r.names[0] == l.name()) })
}

/// A default group's key in `policy.toml` (its first name) when `name` is one of its commands.
fn default_key(name: &str) -> Option<&'static locks::Lock> {
    let n = name.trim();
    if n.contains(char::is_whitespace) || n.contains(['*', '?', '/']) { None } else { locks::default_lock(n) }
}

fn upsert(blocks: &mut Vec<Block>, pattern: &str, instead: String) {
    match blocks.iter_mut().find(|b| b.pattern.trim() == pattern) {
        Some(b) => b.instead = instead,
        None => blocks.push(Block { pattern: pattern.to_string(), instead }),
    }
}

/// `mlc policy block "<match>" [--instead "…"]`.
pub fn block(v: &PolicyView, pattern: &str, instead: Option<&str>) -> Result<Change> {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        bail!("Say which command to block, like: mlc policy block \"git push --force*\" --instead \"…\"");
    }
    let instead = instead.map(|i| i.trim().to_string());
    let mut blocks = v.blocks.clone();
    let mut unblocked = v.unblocked.clone();
    if let Some(l) = default_key(pattern) {
        let key = l.name();
        let was_unblocked = unblocked.iter().any(|u| locks::default_lock(u.trim()).is_some_and(|g| g.name() == key));
        unblocked.retain(|u| locks::default_lock(u.trim()).is_none_or(|g| g.name() != key));
        if let Some(i) = instead {
            upsert(&mut blocks, key, i);
        }
        let said = if was_unblocked { format!("`{pattern}` is blocked again.") } else { format!("`{pattern}` is already blocked by default.") };
        return Ok(Change { blocks, unblocked, row: Some(key.to_string()), said });
    }
    let existed = blocks.iter().any(|b| b.pattern.trim() == pattern);
    let keep = blocks.iter().find(|b| b.pattern.trim() == pattern).map(|b| b.instead.clone()).unwrap_or_default();
    upsert(&mut blocks, pattern, instead.unwrap_or(keep));
    let said = if existed { format!("`{pattern}` was already blocked; its text is updated.") } else { format!("Agents can no longer run `{pattern}`.") };
    Ok(Change { blocks, unblocked, row: Some(pattern.to_string()), said })
}

/// `mlc policy unblock <name>`: a non-critical default, or one of the owner's own blocks.
pub fn unblock(v: &PolicyView, name: &str) -> Result<Change> {
    let name = name.trim();
    let mut blocks = v.blocks.clone();
    let mut unblocked = v.unblocked.clone();
    if let Some(l) = default_key(name) {
        if l.critical {
            bail!("{}", locks::cant_unblock(name));
        }
        if unblocked.iter().any(|u| locks::default_lock(u.trim()).is_some_and(|g| g.name() == l.name())) {
            bail!("`{name}` is already unblocked.");
        }
        unblocked.push(l.name().to_string());
        let said = if l.names.len() > 1 { format!("Agents may run {} again.", some_of(l.names)) } else { format!("Agents may run `{name}` again.") };
        return Ok(Change { blocks, unblocked, row: Some(l.name().to_string()), said });
    }
    let before = blocks.len();
    blocks.retain(|b| b.pattern.trim() != name);
    if blocks.len() == before {
        bail!("`{name}` isn't blocked (see `mlc policy blocks`).");
    }
    Ok(Change { blocks, unblocked, row: None, said: format!("Agents may run `{name}` again.") })
}

/// `mlc policy instead <name> "…"`: what agents are told when they hit it.
pub fn set_instead(v: &PolicyView, name: &str, text: &str) -> Result<Change> {
    let name = name.trim();
    let text = text.trim();
    if text.is_empty() {
        bail!("Say what agents should do instead (to go back to the built-in text: mlc policy reset {name}).");
    }
    let mut blocks = v.blocks.clone();
    let key = match default_key(name) {
        Some(l) => l.name().to_string(),
        None if blocks.iter().any(|b| b.pattern.trim() == name) => name.to_string(),
        None => bail!("`{name}` isn't blocked. To block it: mlc policy block \"{name}\" --instead \"{text}\""),
    };
    upsert(&mut blocks, &key, text.to_string());
    Ok(Change { blocks, unblocked: v.unblocked.clone(), row: Some(key), said: format!("Agents that try `{name}` are now told your text.") })
}

/// `mlc policy reset <name>`: a default goes back to blocked with its built-in text; an owner's block is removed.
pub fn reset(v: &PolicyView, name: &str) -> Result<Change> {
    let name = name.trim();
    let mut blocks = v.blocks.clone();
    let mut unblocked = v.unblocked.clone();
    if let Some(l) = default_key(name) {
        let before = (blocks.len(), unblocked.len());
        blocks.retain(|b| locks::default_lock(b.pattern.trim()).is_none_or(|g| g.name() != l.name()) || default_key(&b.pattern).is_none());
        unblocked.retain(|u| locks::default_lock(u.trim()).is_none_or(|g| g.name() != l.name()));
        let said = if before == (blocks.len(), unblocked.len()) {
            format!("`{name}` already has its built-in setting.")
        } else {
            format!("`{name}` is back to its built-in setting: blocked, with the built-in text.")
        };
        return Ok(Change { blocks, unblocked, row: Some(l.name().to_string()), said });
    }
    let before = blocks.len();
    blocks.retain(|b| b.pattern.trim() != name);
    if blocks.len() == before {
        bail!("`{name}` isn't one of your blocks or a default (see `mlc policy blocks`).");
    }
    Ok(Change { blocks, unblocked, row: None, said: format!("Removed your block of `{name}`.") })
}

/// The first commands of a group, and how many more it has.
fn some_of(names: &[&str]) -> String {
    match names.len() {
        0..=4 => names.join(", "),
        n => format!("{} and {} more", names[..3].join(", "), n - 3),
    }
}

/// One row: `Deleting files  blocked · critical`, its commands and its "Instead:" line. A block of the owner's, and a row of
/// an mlcd without titles, has its commands in the first line.
pub fn render_row(r: &LockRow) -> String {
    let mut state = vec![if r.unblocked { green("unblocked") } else { red("blocked") }];
    if r.critical {
        state.push("critical".into());
    }
    if r.custom {
        state.push("yours".into());
    } else if !r.default_instead.is_empty() && r.instead.trim() != r.default_instead.trim() {
        state.push("your text".into());
    }
    let instead = if r.instead.trim().is_empty() { dim("Instead: (nothing; agents are only told it is blocked)") } else { format!("Instead: {}", r.instead.trim()) };
    let (names, state) = (r.names.join(", "), state.join(" · "));
    if r.title.is_empty() {
        return format!("{}  {state}\n    {instead}\n", bold(&names));
    }
    format!("{}  {state}\n    {names}\n    {instead}\n", bold(&r.title))
}

/// `mlc policy blocks`.
pub fn render_blocks(v: &PolicyView) -> String {
    let mut s = String::from("Commands agents can't run, and what they are told to do instead. Critical ones can't be unblocked.\n\n");
    for r in &v.locks {
        s.push_str(&render_row(r));
    }
    if !v.rules.is_empty() {
        s.push_str("\nAdvanced rules");
        if let Some(p) = &v.path {
            s.push_str(&format!(" (edit {})", p.display()));
        }
        s.push_str(":\n");
        for r in &v.rules {
            s.push_str(&format!("  {r}\n"));
        }
    }
    s
}

// ─────────────────────────────── approvals ahead of time ───────────────────────────────

/// Where an approval applies: "everywhere", "in project demo", "for @kitsune".
pub fn approval_scope(a: &ApprovalEntry, projects: &HashMap<CategoryId, String>, agents: &HashMap<AgentId, String>) -> String {
    match a.scope {
        PermissionScope::Global => "everywhere".into(),
        PermissionScope::Category => match a.category.and_then(|c| projects.get(&c)) {
            Some(n) => format!("in project {n}"),
            None => "in a deleted project".into(),
        },
        PermissionScope::Agent => match a.agent.and_then(|id| agents.get(&id)) {
            Some(n) => format!("for {n}"),
            None => "for a removed agent".into(),
        },
        PermissionScope::Once => "once".into(),
    }
}

/// `mlc policy approvals ls`: numbered, so `revoke 2` works.
pub fn render_approvals(list: &[ApprovalEntry], projects: &HashMap<CategoryId, String>, agents: &HashMap<AgentId, String>) -> String {
    if list.is_empty() {
        return "Nothing is approved ahead of time. Add one with `mlc policy approvals add \"cargo publish\" --project <name>`.\n".into();
    }
    let w = list.iter().map(|a| a.signature.chars().count()).max().unwrap_or(0);
    let mut s = String::from("Commands agents may run without asking:\n");
    for (i, a) in list.iter().enumerate() {
        let pad = " ".repeat(w - a.signature.chars().count());
        s.push_str(&format!("{}  {}{pad}  {}\n", bold(&(i + 1).to_string()), a.signature, dim(&approval_scope(a, projects, agents))));
    }
    s
}

/// `revoke <which>`: a number from `ls`, or the command itself.
pub fn pick_approval<'a>(list: &'a [ApprovalEntry], which: &str) -> Result<&'a ApprovalEntry> {
    let w = which.trim();
    if let Ok(n) = w.trim_start_matches('#').parse::<usize>() {
        return list.get(n.wrapping_sub(1)).ok_or_else(|| anyhow!("There is no approval {n} (see `mlc policy approvals ls`)."));
    }
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let hits: Vec<&ApprovalEntry> = list.iter().filter(|a| norm(&a.signature) == norm(w)).collect();
    match hits.as_slice() {
        [one] => Ok(one),
        [] => bail!("`{w}` isn't approved ahead of time (see `mlc policy approvals ls`)."),
        _ => bail!("`{w}` is approved in {} places; say which by its number (see `mlc policy approvals ls`).", hits.len()),
    }
}

async fn approvals(ctx: &Ctx, c: &Client, cmd: ApprovalsCmd) -> Result<i32> {
    need(c, build::caps::POLICY_EDIT_V1)?;
    let list = match cmd {
        ApprovalsCmd::Ls => list_approvals(c).await?,
        ApprovalsCmd::Add { command, project, agent, everywhere } => {
            let signature = command.join(" ").trim().to_string();
            if signature.is_empty() {
                bail!("Say which command to approve, like: mlc policy approvals add \"cargo publish\" --project demo");
            }
            let (scope, agent, category) = match (project, agent, everywhere) {
                (Some(p), None, false) => (PermissionScope::Category, None, Some(resolve_category(c, &p).await?.id)),
                (None, Some(a), false) => (PermissionScope::Agent, Some(AgentRef::Id { id: resolve_agent(c, &a).await?.id }), None),
                (None, None, true) => (PermissionScope::Global, None, None),
                _ => bail!("Say where it applies: --project <name>, --agent @name or --everywhere."),
            };
            match c.call(Request::AddApproval { scope, agent, category, signature }).await? {
                Response::Approvals(v) => v,
                other => return Err(unexpected(&other)),
            }
        }
        ApprovalsCmd::Revoke { which } => {
            let list = list_approvals(c).await?;
            let a = pick_approval(&list, &which.join(" "))?.clone();
            match c.call(Request::RevokeApproval { approval: a }).await? {
                Response::Approvals(v) => v,
                other => return Err(unexpected(&other)),
            }
        }
    };
    if ctx.json {
        out_json(&list);
    } else {
        let projects = c.categories().await.unwrap_or_default().into_iter().map(|c| (c.id, c.name)).collect();
        let agents = c.agents(None).await.unwrap_or_default().into_iter().map(|a| (a.id, format!("@{}", mention::handle(&a.spec.name)))).collect();
        out(&render_approvals(&list, &projects, &agents));
    }
    Ok(0)
}

async fn list_approvals(c: &Client) -> Result<Vec<ApprovalEntry>> {
    match c.call(Request::ListApprovals).await? {
        Response::Approvals(v) => Ok(v),
        other => Err(unexpected(&other)),
    }
}

// ─────────────────────────────── approval timeouts (§5) ───────────────────────────────

impl PromptKind {
    fn key(self) -> &'static str {
        match self {
            PromptKind::Command => settings::APPROVALS_TIMEOUT_COMMAND,
            PromptKind::Plan => settings::APPROVALS_TIMEOUT_PLAN,
            PromptKind::Question => settings::APPROVALS_TIMEOUT_QUESTION,
        }
    }
    fn words(self) -> &'static str {
        match self {
            PromptKind::Command => "Commands",
            PromptKind::Plan => "Plans",
            PromptKind::Question => "Questions",
        }
    }
}

const KINDS: [PromptKind; 3] = [PromptKind::Command, PromptKind::Plan, PromptKind::Question];

/// The settings as they are now: the general timeout, each kind's, and how long an agent waits before carrying on.
pub struct Timeouts {
    pub general: TimeoutSetting,
    pub kinds: [TimeoutSetting; 3],
    pub detach: Option<Value>,
}

/// "30 minutes", "no timeout: prompts wait for you".
fn timeout_words(t: TimeoutSetting) -> String {
    match t {
        TimeoutSetting::None => "no timeout: prompts wait for you".into(),
        t => t.describe(),
    }
}

/// `mlc policy timeout` with no value.
pub fn render_timeouts(t: &Timeouts) -> String {
    let mut s = format!("Approval timeout: {}\n", timeout_words(t.general));
    for (k, v) in KINDS.iter().zip(t.kinds) {
        let words = match v {
            TimeoutSetting::Default => "same as above".to_string(),
            v => timeout_words(v),
        };
        s.push_str(&format!("  {}: {words}\n", k.words()));
    }
    if t.general != TimeoutSetting::None || t.kinds.iter().any(|k| matches!(k, TimeoutSetting::Minutes(_))) {
        s.push_str("When the time runs out, the harness takes the recommended option on the card.\n");
    }
    let detach = match &t.detach {
        None | Some(Value::Null) => "2 minutes".to_string(),
        Some(Value::String(v)) if matches!(v.trim().to_lowercase().as_str(), "none" | "never" | "off") => "never: they wait for your answer".into(),
        Some(Value::String(v)) => v.trim().to_string(),
        Some(Value::Number(n)) => format!("{n} minutes"),
        Some(other) => other.to_string(),
    };
    s.push_str(&format!("Agents stop waiting on a prompt and carry on after: {detach} (the card stays open).\n"));
    s
}

async fn setting(c: &Client, key: &str) -> Result<Option<Value>> {
    match c.call(Request::GetSetting { key: key.into() }).await? {
        Response::Setting(v) => Ok(v),
        other => Err(unexpected(&other)),
    }
}

async fn timeouts(c: &Client) -> Result<Timeouts> {
    let read = |v: Option<Value>, per_kind: bool| TimeoutSetting::parse(&v.unwrap_or(Value::Null), per_kind).unwrap_or(if per_kind { TimeoutSetting::Default } else { TimeoutSetting::None });
    let general = read(setting(c, settings::APPROVALS_TIMEOUT).await?, false);
    let mut kinds = [TimeoutSetting::Default; 3];
    for (i, k) in KINDS.iter().enumerate() {
        kinds[i] = read(setting(c, k.key()).await?, true);
    }
    Ok(Timeouts { general, kinds, detach: setting(c, settings::APPROVALS_DETACH_AFTER).await? })
}

async fn timeout(ctx: &Ctx, c: &Client, value: &str, kind: Option<PromptKind>) -> Result<i32> {
    need(c, build::caps::APPROVALS_TIMEOUT_V1)?;
    let value = value.trim();
    if !value.is_empty() {
        let v = Value::String(value.to_string());
        TimeoutSetting::parse(&v, kind.is_some()).map_err(|e| anyhow!("{}", sentence(&e)))?;
        let key = kind.map_or(settings::APPROVALS_TIMEOUT, PromptKind::key);
        match c.call(Request::SetSetting { key: key.into(), value: v }).await? {
            Response::Ok => {}
            other => return Err(unexpected(&other)),
        }
    }
    let t = timeouts(c).await?;
    if ctx.json {
        let kinds: serde_json::Map<String, Value> =
            KINDS.iter().zip(t.kinds).map(|(k, v)| (k.words().to_lowercase(), Value::String(v.describe()))).collect();
        out_json(&serde_json::json!({ "timeout": t.general.describe(), "kinds": kinds, "detach_after": t.detach }));
    } else {
        out(&render_timeouts(&t));
    }
    Ok(0)
}

fn sentence(e: &str) -> String {
    let mut c = e.chars();
    match c.next() {
        Some(f) => {
            let s: String = f.to_uppercase().chain(c).collect();
            if s.ends_with('.') { s } else { format!("{s}.") }
        }
        None => String::new(),
    }
}

/// "Plans from @kitsune: ask me first".
pub fn plans_words(handle: &str, p: PlanApproval) -> String {
    let how = match p {
        PlanApproval::Ask => "ask me first",
        PlanApproval::Next => "approve the next one, then ask again",
        PlanApproval::Always => "always approve (each is still posted, marked pre-approved)",
    };
    format!("Plans from {handle}: {how}")
}

async fn plans(ctx: &Ctx, c: &Client, agent: &str, mode: Option<&str>) -> Result<i32> {
    need(c, build::caps::APPROVALS_TIMEOUT_V1)?;
    let a = resolve_agent(c, agent).await?;
    let key = settings::agent_plans(&a.id);
    let p = match mode {
        Some(m) => {
            let p: PlanApproval = m.parse().map_err(|e: String| anyhow!("{}", sentence(&e)))?;
            let word = match p {
                PlanApproval::Ask => "ask",
                PlanApproval::Next => "next",
                PlanApproval::Always => "always",
            };
            match c.call(Request::SetSetting { key, value: Value::String(word.into()) }).await? {
                Response::Ok => {}
                other => return Err(unexpected(&other)),
            }
            p
        }
        None => match setting(c, &key).await? {
            Some(Value::String(s)) => s.parse().unwrap_or_default(),
            _ => PlanApproval::Ask,
        },
    };
    let handle = format!("@{}", mention::handle(&a.spec.name));
    if ctx.json {
        out_json(&serde_json::json!({ "agent": handle, "plans": p }));
    } else {
        outln(&plans_words(&handle, p));
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The view mlcd would answer for these owner settings (the same rows `mlc_policy` builds).
    fn view(blocks: Vec<Block>, unblocked: Vec<&str>) -> PolicyView {
        let unblocked: Vec<String> = unblocked.into_iter().map(String::from).collect();
        let mut locks: Vec<LockRow> = locks::DEFAULT_LOCKS
            .iter()
            .map(|l| LockRow {
                title: l.title.to_string(),
                names: l.names.iter().map(|n| n.to_string()).collect(),
                critical: l.critical,
                instead: blocks.iter().find(|b| b.pattern == l.name()).map(|b| b.instead.clone()).unwrap_or_else(|| l.instead.to_string()),
                default_instead: l.instead.to_string(),
                unblocked: !l.critical && unblocked.iter().any(|u| u == l.name()),
                custom: false,
            })
            .collect();
        locks.extend(blocks.iter().filter(|b| locks::default_lock(&b.pattern).is_none()).map(|b| LockRow {
            title: String::new(),
            names: vec![b.pattern.clone()],
            critical: false,
            instead: b.instead.clone(),
            default_instead: String::new(),
            unblocked: false,
            custom: true,
        }));
        PolicyView { locks, blocks, unblocked, rules: vec!["Ask before `docker *` (containers)".into()], approvals: vec![], path: Some("/data/policy.toml".into()) }
    }

    fn b(p: &str, i: &str) -> Block { Block { pattern: p.into(), instead: i.into() } }

    #[test]
    fn the_blocks_table_is_english_with_every_instead_line() {
        let v = view(vec![b("git push --force*", "Push normally; ask the owner to rewrite history."), b("rm", "Use delete_file. Never empty folders by hand.")], vec!["osascript"]);
        let s = render_blocks(&v);
        assert!(s.starts_with("Commands agents can't run, and what they are told to do instead. Critical ones can't be unblocked.\n\n"), "{s}");
        assert!(s.contains("Deleting files  blocked · critical · your text\n    rm, unlink, rmdir, shred, srm, ") && s.contains("\n    Instead: Use delete_file. Never empty folders by hand.\n"), "{s}");
        assert!(s.contains("Stopping processes  blocked · critical\n    kill, killall, pkill, xkill") && s.contains("\n    Instead: You can't signal processes."), "{s}");
        assert!(s.contains("Controlling other apps  unblocked\n    osascript") && s.contains("\n    Instead: Controlling other apps is off."), "{s}");
        assert!(s.contains("git push --force*  blocked · yours\n    Instead: Push normally; ask the owner to rewrite history.\n"), "{s}");
        assert!(s.contains("\nAdvanced rules (edit /data/policy.toml):\n  Ask before `docker *` (containers)\n"), "{s}");
        assert_eq!(s.matches("    Instead: ").count(), v.locks.len());
    }

    #[test]
    fn blocking_and_unblocking() {
        let v = view(vec![], vec![]);
        let ch = block(&v, "git push --force*", Some("ask first")).unwrap();
        assert_eq!(ch.blocks, vec![b("git push --force*", "ask first")]);
        assert_eq!(ch.said, "Agents can no longer run `git push --force*`.");
        // A default is already blocked; --instead sets its text under the group's first name.
        let ch = block(&v, "unlink", Some("use delete_file")).unwrap();
        assert_eq!((ch.blocks, ch.row.as_deref()), (vec![b("rm", "use delete_file")], Some("rm")));
        // Critical defaults can't be unblocked; the sentence says why and what can change.
        let e = unblock(&v, "rm").unwrap_err().to_string();
        assert_eq!(e, "`rm` can't be unblocked (deleting must stay undoable); you can change what agents are told instead.");
        assert!(unblock(&v, "sudo").is_err() && unblock(&v, "kill").is_err());
        let ch = unblock(&v, "defaults").unwrap();
        assert_eq!(ch.unblocked, vec!["defaults".to_string()]);
        let ch = unblock(&v, "umount").unwrap();
        assert_eq!((ch.unblocked, ch.said.as_str()), (vec!["mount".to_string()], "Agents may run mount, umount, mount_* and 4 more again."));
        assert!(unblock(&v, "cargo").unwrap_err().to_string().contains("isn't blocked"));
        // Blocking an unblocked default blocks it again.
        let v2 = view(vec![], vec!["osascript"]);
        let ch = block(&v2, "osascript", None).unwrap();
        assert!(ch.unblocked.is_empty() && ch.said == "`osascript` is blocked again.");
        // An owner's own block is removed by unblock.
        let v3 = view(vec![b("make deploy*", "")], vec![]);
        assert!(unblock(&v3, "make deploy*").unwrap().blocks.is_empty());
    }

    #[test]
    fn instead_and_reset() {
        let v = view(vec![], vec!["defaults"]);
        let ch = set_instead(&v, "pkill", "Ask @chordinator to stop it.").unwrap();
        assert_eq!(ch.blocks, vec![b("kill", "Ask @chordinator to stop it.")]);
        assert!(set_instead(&v, "cargo", "x").unwrap_err().to_string().contains("isn't blocked"));
        assert!(set_instead(&v, "rm", "  ").is_err());
        let v = view(vec![b("kill", "mine"), b("make deploy*", "no")], vec!["defaults"]);
        let ch = reset(&v, "killall").unwrap();
        assert_eq!(ch.blocks, vec![b("make deploy*", "no")]);
        assert!(ch.said.contains("back to its built-in setting"));
        let ch = reset(&v, "defaults").unwrap();
        assert!(ch.unblocked.is_empty());
        let ch = reset(&v, "make deploy*").unwrap();
        assert_eq!((ch.blocks, ch.said.as_str()), (vec![b("kill", "mine")], "Removed your block of `make deploy*`."));
        assert!(reset(&v, "nothing-here").is_err());
        let fresh = view(vec![], vec![]);
        assert_eq!(reset(&fresh, "rm").unwrap().said, "`rm` already has its built-in setting.");
    }

    #[test]
    fn approvals_list_in_english_and_revoke_by_number_or_command() {
        let (cat, ag) = (CategoryId::new(), AgentId::new());
        let list = vec![
            ApprovalEntry { scope: PermissionScope::Category, agent: None, category: Some(cat), signature: "cargo publish".into() },
            ApprovalEntry { scope: PermissionScope::Agent, agent: Some(ag), category: Some(cat), signature: "npm publish".into() },
            ApprovalEntry { scope: PermissionScope::Global, agent: None, category: None, signature: "make release".into() },
        ];
        let projects = [(cat, "demo".to_string())].into_iter().collect();
        let agents = [(ag, "@kitsune".to_string())].into_iter().collect();
        let s = render_approvals(&list, &projects, &agents);
        assert_eq!(
            s,
            "Commands agents may run without asking:\n1  cargo publish  in project demo\n2  npm publish    for @kitsune\n3  make release   everywhere\n",
            "{s}"
        );
        assert!(render_approvals(&[], &projects, &agents).starts_with("Nothing is approved ahead of time."));
        assert_eq!(pick_approval(&list, "2").unwrap().signature, "npm publish");
        assert_eq!(pick_approval(&list, "cargo   publish").unwrap().scope, PermissionScope::Category);
        assert!(pick_approval(&list, "9").is_err() && pick_approval(&list, "rm").is_err());
    }

    #[test]
    fn timeouts_read_in_english() {
        let off = Timeouts { general: TimeoutSetting::None, kinds: [TimeoutSetting::Default; 3], detach: None };
        assert_eq!(
            render_timeouts(&off),
            "Approval timeout: no timeout: prompts wait for you\n  Commands: same as above\n  Plans: same as above\n  Questions: same as above\nAgents stop waiting on a prompt and carry on after: 2 minutes (the card stays open).\n"
        );
        let on = Timeouts {
            general: TimeoutSetting::Minutes(30),
            kinds: [TimeoutSetting::Default, TimeoutSetting::Minutes(90), TimeoutSetting::None],
            detach: Some(Value::String("never".into())),
        };
        let s = render_timeouts(&on);
        assert!(s.starts_with("Approval timeout: 30 minutes\n  Commands: same as above\n  Plans: 1 hour 30 minutes\n  Questions: no timeout: prompts wait for you\n"), "{s}");
        assert!(s.contains("takes the recommended option") && s.contains("carry on after: never"), "{s}");
        assert_eq!(plans_words("@kitsune", PlanApproval::Next), "Plans from @kitsune: approve the next one, then ask again");
        assert_eq!(sentence("the shortest timeout is 5 minutes"), "The shortest timeout is 5 minutes.");
    }
}
