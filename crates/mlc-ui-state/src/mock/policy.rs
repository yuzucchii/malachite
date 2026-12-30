//! Blocked commands and approvals ahead of time in the mock (docs/specs/autonomy.md §4.4): `GetPolicy`, `SetBlocks`,
//! `ListApprovals`, `AddApproval`, `RevokeApproval`, the way mlcd answers them (`mlc-daemon/src/policy_edit.rs`).
//!
//! The owner's blocks, unblocked defaults and approvals live in the mock's settings table under [`KEY`], so nothing
//! else of the mock changes. The rows follow `mlc_policy::RuleSet::lock_rows`: the defaults in table order with the
//! owner's text when set (a `[[block]]` whose `match` is the group's first name), then the owner's own blocks. A
//! critical default can't be unblocked (the daemon's sentence), and an approval of a blocked command is refused.

use super::{Db, rpc_err};
use mlc_protocol::locks::{self, ApprovalEntry, Block, DEFAULT_LOCKS, LockRow, PolicyView};
use mlc_protocol::{AgentId, AgentRef, ErrorCode, PermissionScope, Request, Response};
use serde_json::{Value, json};

/// The settings key holding [`Stored`].
const KEY: &str = "mock.policy";

#[derive(Clone, Debug, Default)]
struct Stored {
    blocks: Vec<Block>,
    unblocked: Vec<String>,
    approvals: Vec<ApprovalEntry>,
}

/// The read-only rules the demo shows (what `[[rule]]` tables read as in English).
const RULES: [&str; 2] = ["Ask before `docker *` (containers)", "Deny `make deploy*` in full auto (only the owner deploys)"];

fn load(db: &Db) -> Stored {
    let Some(v) = db.settings.get(KEY) else { return Stored::default() };
    let field = |k: &str| v.get(k).cloned().unwrap_or(Value::Null);
    Stored {
        blocks: serde_json::from_value(field("blocks")).unwrap_or_default(),
        unblocked: serde_json::from_value(field("unblocked")).unwrap_or_default(),
        approvals: serde_json::from_value(field("approvals")).unwrap_or_default(),
    }
}

fn save(db: &mut Db, s: &Stored) {
    db.settings.insert(KEY.into(), json!({ "blocks": s.blocks, "unblocked": s.unblocked, "approvals": s.approvals }));
}

fn bad(msg: impl Into<String>) -> String { rpc_err(ErrorCode::BadRequest, msg) }

/// The default and owner rows, as `GetPolicy` shows them.
fn rows(s: &Stored) -> Vec<LockRow> {
    let text = |name: &str| s.blocks.iter().find(|b| b.pattern.trim() == name).map(|b| b.instead.clone());
    let mut rows: Vec<LockRow> = DEFAULT_LOCKS
        .iter()
        .map(|l| LockRow {
            title: l.title.to_string(),
            names: l.names.iter().map(|n| n.to_string()).collect(),
            critical: l.critical,
            instead: text(l.name()).unwrap_or_else(|| l.instead.to_string()),
            default_instead: l.instead.to_string(),
            unblocked: !l.critical && s.unblocked.iter().any(|u| l.names.contains(&u.trim())),
            custom: false,
        })
        .collect();
    rows.extend(s.blocks.iter().filter(|b| !locks::is_default_locked(b.pattern.trim()) || b.pattern.contains(' ')).map(|b| LockRow {
        title: String::new(),
        names: vec![b.pattern.trim().to_string()],
        critical: false,
        instead: b.instead.clone(),
        default_instead: String::new(),
        unblocked: false,
        custom: true,
    }));
    rows
}

fn view(s: &Stored) -> PolicyView {
    PolicyView {
        locks: rows(s),
        blocks: s.blocks.clone(),
        unblocked: s.unblocked.clone(),
        rules: RULES.iter().map(|r| r.to_string()).collect(),
        approvals: s.approvals.clone(),
        path: None,
    }
}

/// `RuleSet::validate_blocks`, in short.
fn validate(blocks: &[Block], unblocked: &[String]) -> Result<(), String> {
    let mut seen: Vec<&str> = Vec::new();
    for b in blocks {
        let p = b.pattern.trim();
        if p.is_empty() {
            return Err("A blocked command needs a command to match.".into());
        }
        if p.chars().all(|c| c == '*' || c == '?' || c.is_whitespace()) {
            return Err(format!("`{p}` would block every command."));
        }
        if seen.contains(&p) {
            return Err(format!("`{p}` is listed twice."));
        }
        seen.push(p);
    }
    for u in unblocked {
        let n = u.trim();
        match locks::default_lock(n) {
            None => return Err(format!("`{n}` isn't blocked by default, so there is nothing to unblock.")),
            Some(l) if l.critical => return Err(locks::cant_unblock(n)),
            Some(_) => {}
        }
    }
    Ok(())
}

/// Is `program` blocked now (a default not unblocked, or one of the owner's bare-word blocks)?
fn blocked(s: &Stored, program: &str) -> Option<String> {
    let name = locks::program_name(program);
    if let Some(l) = locks::default_lock(name)
        && !(!l.critical && s.unblocked.iter().any(|u| l.names.contains(&u.trim())))
    {
        let text = s.blocks.iter().find(|b| b.pattern.trim() == l.name()).map(|b| b.instead.as_str()).unwrap_or(l.instead);
        return Some(locks::deny_line(name, text));
    }
    s.blocks.iter().find(|b| b.pattern.trim() == name).map(|b| locks::deny_line(name, &b.instead))
}

pub(super) fn handle(db: &mut Db, req: Request) -> Result<Response, String> {
    let mut s = load(db);
    Ok(match req {
        Request::GetPolicy => Response::Policy(view(&s)),
        Request::SetBlocks { blocks, unblocked } => {
            validate(&blocks, &unblocked).map_err(bad)?;
            s.blocks = blocks.into_iter().map(|b| Block { pattern: b.pattern.trim().to_string(), instead: b.instead.trim().to_string() }).collect();
            s.unblocked = unblocked.into_iter().map(|u| u.trim().to_string()).collect();
            s.unblocked.dedup();
            save(db, &s);
            Response::Policy(view(&s))
        }
        Request::ListApprovals => Response::Approvals(s.approvals.clone()),
        Request::AddApproval { scope, agent, category, signature } => {
            let signature = signature.split_whitespace().collect::<Vec<_>>().join(" ");
            if signature.is_empty() {
                return Err(bad("Say which command to approve."));
            }
            let program = signature.split_whitespace().next().unwrap_or_default();
            if let Some(line) = blocked(&s, program) {
                return Err(bad(format!("{line} An approval can't change that.")));
            }
            let agent = match (scope, agent) {
                (PermissionScope::Agent, Some(AgentRef::Id { id })) => Some(id),
                (PermissionScope::Agent, Some(AgentRef::Name { category, name })) => {
                    let name = name.trim_start_matches('@');
                    let found = db.agents.iter().find(|a| a.category == category && a.spec.name == name).map(|a| a.id);
                    Some(found.ok_or_else(|| bad(format!("No agent is called @{name}.")))?)
                }
                (PermissionScope::Agent, None) => return Err(bad("Say which agent this approval is for.")),
                _ => None,
            };
            let category = match scope {
                PermissionScope::Category => Some(category.ok_or_else(|| bad("Say which project this approval is for."))?),
                PermissionScope::Once => return Err(bad("An approval ahead of time needs a scope: an agent, a project or everywhere.")),
                _ => None,
            };
            let entry = ApprovalEntry { scope, agent: agent.filter(|a| *a != AgentId::nil()), category, signature };
            if !s.approvals.contains(&entry) {
                s.approvals.push(entry);
            }
            save(db, &s);
            Response::Approvals(s.approvals.clone())
        }
        Request::RevokeApproval { approval } => {
            let before = s.approvals.len();
            s.approvals.retain(|a| *a != approval);
            if s.approvals.len() == before {
                return Err(rpc_err(ErrorCode::NotFound, "That approval isn't stored."));
            }
            save(db, &s);
            Response::Approvals(s.approvals.clone())
        }
        _ => return Err(bad("not a policy request")),
    })
}
