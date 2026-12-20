//! Blocked commands and pre-approvals, edited from the UI and the CLI (docs/specs/autonomy.md §4.4; caps
//! `policy.edit.v1`).
//!
//! * `GetPolicy`: the default table (`mlc_protocol::locks::DEFAULT_LOCKS`) with the texts agents get now, the owner's
//!   `[[block]]` tables, `[defaults] unblocked`, the `[[rule]]` tables in English, and the approvals.
//! * `SetBlocks`: checked (`RuleSet::validate_blocks`; a critical default can't be unblocked), written into
//!   `policy.toml` with toml_edit so the owner's comments and `[[rule]]`s stay as they are, then handed to
//!   `Policy::set_rules`: it takes effect at once, no restart.
//! * `ListApprovals`, `AddApproval`, `RevokeApproval`: the stored "allow always" signatures, now reachable ahead of
//!   time.

use crate::core::{Core, RpcResult};
use mlc_policy::{Approval, Policy, Rule, RuleDecision, RuleSet, SIGNATURE_SEPARATOR};
use mlc_protocol::locks::{ApprovalEntry, Block, PolicyView};
use mlc_protocol::*;
use std::path::Path;
use std::sync::Arc;

/// `GetPolicy`, `SetBlocks`, `ListApprovals`, `AddApproval`, `RevokeApproval`.
pub(crate) async fn handle(core: &Arc<Core>, req: Request) -> RpcResult<Response> {
    match req {
        Request::GetPolicy => Ok(Response::Policy(view(core))),
        Request::SetBlocks { blocks, unblocked } => {
            set_blocks(core, blocks, unblocked)?;
            Ok(Response::Policy(view(core)))
        }
        Request::ListApprovals => Ok(Response::Approvals(approvals(&core.policy))),
        Request::AddApproval { scope, agent, category, signature } => {
            add_approval(core, scope, agent, category, &signature)?;
            Ok(Response::Approvals(approvals(&core.policy)))
        }
        Request::RevokeApproval { approval } => {
            revoke(core, approval)?;
            Ok(Response::Approvals(approvals(&core.policy)))
        }
        _ => Err(RpcError::bad_request("not a policy request")),
    }
}

/// What `GetPolicy` answers.
fn view(core: &Arc<Core>) -> PolicyView {
    let rules = core.policy.rules();
    PolicyView {
        locks: rules.lock_rows(),
        blocks: rules.blocks.clone(),
        unblocked: rules.defaults.unblocked.clone(),
        rules: rules.rules.iter().map(describe_rule).collect(),
        approvals: approvals(&core.policy),
        path: Some(core.cfg.policy_path()),
    }
}

/// One `[[rule]]` in English: "Ask before `docker *` (containers)", "Deny `make deploy*` in full auto".
pub(crate) fn describe_rule(r: &Rule) -> String {
    let what = match r.decision {
        RuleDecision::Allow => format!("Allow `{}`", r.pattern),
        RuleDecision::Ask => format!("Ask before `{}`", r.pattern),
        RuleDecision::Deny => format!("Deny `{}`", r.pattern),
    };
    let modes = match &r.modes {
        Some(m) if !m.is_empty() => {
            let names: Vec<&str> = m
                .iter()
                .map(|m| match m {
                    PermissionMode::ReadOnly => "read only",
                    PermissionMode::WorkspaceWrite => "workspace write",
                    PermissionMode::FullAuto => "full auto",
                })
                .collect();
            format!(" in {}", names.join(" or "))
        }
        _ => String::new(),
    };
    let unlock = if r.unlock && r.decision != RuleDecision::Deny { ", even if blocked by default" } else { "" };
    let reason = match r.reason.as_deref().map(str::trim) {
        Some(why) if !why.is_empty() => format!(" ({why})"),
        _ => String::new(),
    };
    format!("{what}{modes}{unlock}{reason}")
}

fn approvals(policy: &Policy) -> Vec<ApprovalEntry> {
    policy
        .approvals()
        .into_iter()
        .map(|a| ApprovalEntry { scope: a.scope, agent: a.agent, category: a.category, signature: a.signature })
        .collect()
}

/// One writer of `policy.toml` at a time (the read, edit and write must not interleave).
static WRITE: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

fn set_blocks(core: &Arc<Core>, blocks: Vec<Block>, unblocked: Vec<String>) -> RpcResult<()> {
    RuleSet::validate_blocks(&blocks, &unblocked).map_err(RpcError::bad_request)?;
    let blocks: Vec<Block> =
        blocks.into_iter().map(|b| Block { pattern: b.pattern.trim().to_string(), instead: b.instead.trim().to_string() }).collect();
    let mut unblocked: Vec<String> = unblocked.into_iter().map(|u| u.trim().to_string()).collect();
    unblocked.dedup();
    let path = core.cfg.policy_path();
    let _guard = WRITE.lock();
    let old = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(RpcError::internal(format!("reading {}: {e}", path.display()))),
    };
    let text = edit_blocks(&old, &blocks, &unblocked).map_err(RpcError::bad_request)?;
    // What was written must load: the daemon reads this file on every start.
    let rules = RuleSet::from_toml_str(&text).map_err(|e| RpcError::bad_request(format!("policy.toml would not load: {e}")))?;
    write_atomic(&path, &text).map_err(|e| RpcError::internal(format!("writing {}: {e}", path.display())))?;
    core.policy.set_rules(rules);
    tracing::info!("policy.toml: {} block(s), {} unblocked default(s)", blocks.len(), unblocked.len());
    Ok(())
}

/// `old` (the current `policy.toml`) with its `[[block]]` tables and `[defaults] unblocked` replaced. Everything else
/// (rules, comments, layout) is kept; a block whose `match` is unchanged keeps its comments too.
pub(crate) fn edit_blocks(old: &str, blocks: &[Block], unblocked: &[String]) -> Result<String, String> {
    use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, value};
    let mut doc: DocumentMut = old.parse().map_err(|e| format!("policy.toml can't be read as TOML: {e}"))?;

    let previous: Vec<Table> = match doc.get("block") {
        Some(Item::ArrayOfTables(a)) => a.iter().cloned().collect(),
        Some(_) => return Err("policy.toml has a `block` that is not a list of [[block]] tables.".into()),
        None => Vec::new(),
    };
    if blocks.is_empty() {
        doc.remove("block");
    } else {
        let mut out = ArrayOfTables::new();
        for b in blocks {
            let mut t = previous
                .iter()
                .find(|t| t.get("match").and_then(|m| m.as_str()).is_some_and(|m| m.trim() == b.pattern))
                .cloned()
                .unwrap_or_default();
            t["match"] = value(b.pattern.as_str());
            if b.instead.is_empty() {
                t.remove("instead");
            } else {
                t["instead"] = value(b.instead.as_str());
            }
            out.push(t);
        }
        doc["block"] = Item::ArrayOfTables(out);
    }

    if unblocked.is_empty() {
        let now_empty = match doc.get_mut("defaults").and_then(Item::as_table_like_mut) {
            Some(t) => {
                t.remove("unblocked");
                t.is_empty()
            }
            None => false,
        };
        if now_empty {
            doc.remove("defaults");
        }
    } else {
        if !doc.contains_key("defaults") {
            doc["defaults"] = Item::Table(Table::new());
        }
        let Some(t) = doc["defaults"].as_table_like_mut() else {
            return Err("policy.toml has a `defaults` that is not a table.".into());
        };
        let arr: toml_edit::Array = unblocked.iter().map(String::as_str).collect();
        t.insert("unblocked", value(arr));
    }
    Ok(doc.to_string())
}

fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

fn add_approval(
    core: &Arc<Core>,
    scope: PermissionScope,
    agent: Option<AgentRef>,
    category: Option<CategoryId>,
    signature: &str,
) -> RpcResult<()> {
    let signature = signature.split_whitespace().collect::<Vec<_>>().join(" ");
    if signature.is_empty() {
        return Err(RpcError::bad_request("Say which command to approve."));
    }
    let (agent, category) = match scope {
        PermissionScope::Once => return Err(RpcError::bad_request("An approval ahead of time needs a scope: an agent, a project or everywhere.")),
        PermissionScope::Agent => {
            let Some(r) = agent else { return Err(RpcError::bad_request("Say which agent this approval is for.")) };
            let info = core.resolve_agent(&r)?;
            (info.id, info.category)
        }
        PermissionScope::Category => {
            let Some(c) = category else { return Err(RpcError::bad_request("Say which project this approval is for.")) };
            core.category(c)?;
            (AgentId::nil(), c)
        }
        PermissionScope::Global => (AgentId::nil(), CategoryId::nil()),
    };
    for part in signature.split(SIGNATURE_SEPARATOR).map(str::trim).filter(|s| !s.is_empty()) {
        let program = part.split_whitespace().next().unwrap_or(part);
        if let Some(b) = core.policy.is_blocked(program) {
            return Err(RpcError::bad_request(format!("{} An approval can't change that.", b.deny_line())));
        }
    }
    core.record_approval(scope, agent, category, &signature);
    Ok(())
}

fn revoke(core: &Arc<Core>, a: ApprovalEntry) -> RpcResult<()> {
    let approval = Approval { scope: a.scope, agent: a.agent, category: a.category, signature: a.signature.clone() };
    let held = core.policy.revoke(&approval);
    let stored = mlc_store::Approval { scope: a.scope, category: a.category, agent: a.agent, signature: a.signature.clone(), created_ms: 0 };
    let removed = core.store.remove_approval(&stored).map_err(|e| RpcError::internal(format!("{e:#}")))?;
    if !held && !removed {
        return Err(RpcError::not_found(format!("the approval of `{}`", a.signature)));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(m: &str, i: &str) -> Block {
        Block { pattern: m.into(), instead: i.into() }
    }

    const FILE: &str = r#"# My policy. Keep this comment.

[[rule]]
match = "docker *"   # containers ask
decision = "ask"

# The force push is mine.
[[block]]
match = "git push --force*"
instead = "Push normally."
"#;

    #[test]
    fn editing_keeps_comments_and_rules() {
        let out = edit_blocks(FILE, &[block("git push --force*", "Ask the owner."), block("rm", "Use delete_file.")], &["defaults".into()]).unwrap();
        assert!(out.contains("# My policy. Keep this comment."), "{out}");
        assert!(out.contains("# containers ask"), "{out}");
        assert!(out.contains("# The force push is mine."), "{out}");
        let rs = RuleSet::from_toml_str(&out).unwrap();
        assert_eq!(rs.rules.len(), 1);
        assert_eq!(rs.blocks, [block("git push --force*", "Ask the owner."), block("rm", "Use delete_file.")]);
        assert_eq!(rs.defaults.unblocked, ["defaults"]);

        // Clearing removes the tables again, and the rules stay.
        let out = edit_blocks(&out, &[], &[]).unwrap();
        let rs = RuleSet::from_toml_str(&out).unwrap();
        assert!(rs.blocks.is_empty() && rs.defaults.unblocked.is_empty() && rs.rules.len() == 1);
        assert!(!out.contains("[defaults]") && !out.contains("[[block]]"), "{out}");
        assert!(out.contains("# My policy. Keep this comment."));

        // From no file at all.
        let out = edit_blocks("", &[block("terraform", "")], &[]).unwrap();
        assert_eq!(RuleSet::from_toml_str(&out).unwrap().blocks, [block("terraform", "")]);
    }

    #[test]
    fn rules_read_in_english() {
        let rs = RuleSet::from_toml_str(
            "[[rule]]\nmatch = \"docker *\"\ndecision = \"ask\"\nreason = \"containers\"\n\n[[rule]]\nmatch = \"make deploy*\"\ndecision = \"deny\"\nmodes = [\"full_auto\"]\n\n[[rule]]\nmatch = \"osascript *\"\ndecision = \"allow\"\nunlock = true\n",
        )
        .unwrap();
        let lines: Vec<String> = rs.rules.iter().map(describe_rule).collect();
        assert_eq!(lines, ["Ask before `docker *` (containers)", "Deny `make deploy*` in full auto", "Allow `osascript *`, even if blocked by default"]);
    }
}
