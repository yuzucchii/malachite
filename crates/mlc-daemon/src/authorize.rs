//! `Request::AuthorizeTool`: Claude Code's `--permission-prompt-tool`
//! bridge. Maps Claude Code tool names onto Malachite's policy.

use crate::core::{Core, RpcResult};
use crate::env::command_ctx;
use mlc_agent::AgentCtx;
use mlc_policy::Policy;
use mlc_protocol::*;
use serde_json::Value;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// Outcome of classifying one tool use (before asking the human).
#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    Allow,
    Deny(String),
    Ask { reason: String, signature: String, subject: PermissionSubject },
}

/// Claude Code tools that only touch Claude's own state (todo list,
/// sub-agents whose tool uses are authorized individually, …).
const HARMLESS: &[&str] = &["TodoWrite", "TodoRead", "Task", "Agent", "ExitPlanMode", "BashOutput", "KillShell", "KillBash"];

/// Claude Code's own tools a Claude Code Chordinator keeps.
const COORDINATOR_KEEPS: &[&str] = &["TodoWrite", "TodoRead", "ExitPlanMode"];

fn str_arg<'a>(input: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| input.get(*k).and_then(Value::as_str)).filter(|s| !s.trim().is_empty())
}

/// Lexically resolve `p` against `workdir`.
fn resolve(workdir: &Path, p: &str) -> PathBuf {
    let joined = if Path::new(p).is_absolute() { PathBuf::from(p) } else { workdir.join(p) };
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Map a Claude Code tool use to a policy verdict.
///
/// * `Bash` → `check_command`
/// * `Edit|Write|MultiEdit|NotebookEdit` → `check_write` on the target path
/// * `Read|Grep|Glob|LS|NotebookRead` → allowed except credential locations
/// * `mcp__malachite__*` and Claude-internal tools → allowed
/// * anything else → Ask (unless approved before or in `FullAuto`)
///
/// The built-in `@chordinator` coordinates through Malachite's tools only:
/// every Claude Code tool but its todo list is refused (it is also started
/// without them, `--disallowedTools`).
pub fn classify(policy: &Policy, ctx: &AgentCtx, name: &str, input: &Value) -> Verdict {
    if mlc_agent::prompt::is_coordinator(ctx) && !name.starts_with("mcp__malachite__") && !COORDINATOR_KEEPS.contains(&name) {
        return Verdict::Deny(format!(
            "`{name}` is not available to @chordinator: it coordinates only (no reading or searching the project, no commands, edits or sub-agents). Hand the work to an agent with assign_task."
        ));
    }
    let cctx = command_ctx(ctx);
    match name {
        "Bash" => {
            let Some(command) = str_arg(input, &["command"]) else {
                return Verdict::Deny("Bash call without a `command`".into());
            };
            match policy.check_command(&cctx, command) {
                PolicyDecision::Allow => Verdict::Allow,
                PolicyDecision::Deny { reason } => Verdict::Deny(format!(
                    "Blocked by Malachite policy (hard-locked, cannot be approved): {reason}. To delete files use the mcp__malachite__delete_file tool; otherwise find another approach."
                )),
                PolicyDecision::Ask { reason, signature } => Verdict::Ask {
                    reason,
                    signature,
                    subject: PermissionSubject::Command { command: command.to_string(), cwd: ctx.workdir.clone() },
                },
            }
        }
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => {
            let Some(p) = str_arg(input, &["file_path", "notebook_path", "path"]) else {
                return Verdict::Deny(format!("{name} call without a `file_path`"));
            };
            let abs = resolve(&ctx.workdir, p);
            // Claude Code follows symlinks: judge the path the write lands on.
            let decision = match policy.check_write(&cctx, &abs) {
                d @ PolicyDecision::Deny { .. } => d,
                d => {
                    let real = mlc_agent::fs::real_path(&abs);
                    if real == abs { d } else { policy.check_write(&cctx, &real) }
                }
            };
            match decision {
                PolicyDecision::Allow => Verdict::Allow,
                PolicyDecision::Deny { reason } => Verdict::Deny(format!("Blocked by Malachite policy: {reason}")),
                PolicyDecision::Ask { reason, signature } => {
                    Verdict::Ask { reason, signature, subject: PermissionSubject::WriteOutside { path: abs } }
                }
            }
        }
        "Read" | "Grep" | "Glob" | "LS" | "NotebookRead" => match str_arg(input, &["file_path", "path", "notebook_path"]) {
            Some(p) => {
                let abs = resolve(&ctx.workdir, p);
                let real = mlc_agent::fs::real_path(&abs);
                match policy.check_read(&cctx, &abs) {
                    PolicyDecision::Deny { reason } => Verdict::Deny(format!("Blocked by Malachite policy: {reason}")),
                    _ => match policy.check_read(&cctx, &real) {
                        PolicyDecision::Deny { reason } => Verdict::Deny(format!(
                            "Blocked by Malachite policy: {} resolves to {reason}",
                            abs.display()
                        )),
                        _ => Verdict::Allow,
                    },
                }
            }
            None => Verdict::Allow,
        },
        n if n.starts_with("mcp__malachite__") => {
            // Only the tools the bridge actually offers (and the prompt tool itself).
            let tool = &n["mcp__malachite__".len()..];
            if tool == "authorize" || mlc_agent::EXTERNAL_TOOLS.contains(&tool) || mlc_agent::COORDINATOR_TOOLS.contains(&tool) {
                Verdict::Allow
            } else {
                Verdict::Deny(format!("`{n}` is not a tool Malachite offers to Claude Code"))
            }
        }
        n if HARMLESS.contains(&n) => Verdict::Allow,
        other => {
            if ctx.mode == PermissionMode::FullAuto || policy.is_approved(ctx.agent, ctx.category, other) {
                Verdict::Allow
            } else {
                Verdict::Ask {
                    reason: format!("`{other}` is not covered by Malachite's policy"),
                    signature: other.to_string(),
                    subject: PermissionSubject::Tool { name: other.to_string(), input: input.clone() },
                }
            }
        }
    }
}

/// Handle `Request::AuthorizeTool` (may wait for a human).
pub(crate) async fn authorize_tool(core: &Arc<Core>, agent: AgentId, name: &str, input: Value) -> RpcResult<Response> {
    let info = core.agent_info(agent)?;
    let ctx = AgentCtx::from_info(&info);
    // Claude Code edits the working copy with its own tools: anything but a
    // pure read may change files the agent's index must pick up.
    if !matches!(name, "Read" | "Grep" | "Glob" | "LS" | "NotebookRead") && !name.starts_with("mcp__malachite__") {
        core.touch_agent_index(agent);
    }
    // The daemon's own credential locations (its auth dir and database, which
    // may live outside `paths::*`), through symlinks too.
    let file = match name {
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" | "Read" | "Grep" | "Glob" | "LS" | "NotebookRead" => {
            str_arg(&input, &["file_path", "notebook_path", "path"]).map(|p| resolve(&ctx.workdir, p))
        }
        _ => None,
    };
    let verdict = match file {
        Some(abs) if core.is_secret(&abs) => {
            Verdict::Deny(format!("Blocked by Malachite policy: {} is a credential location", abs.display()))
        }
        _ => classify(&core.policy, &ctx, name, &input),
    };
    // The skill shelf is reachable only through skill_run, and a tool a HELD skill asked a grant for answers HELD at
    // once: its card is already waiting for the owner, no second one, no waiting (docs/specs/skills.md 7.3, 12).
    let verdict = if name == "Bash" {
        match str_arg(&input, &["command"]).and_then(|c| crate::skills::bash_touches_shelf(core, agent, c)) {
            Some(m) => Verdict::Deny(m),
            None => verdict,
        }
    } else if matches!(verdict, Verdict::Ask { .. }) {
        match crate::skills::held_for_tool(core, agent, name) {
            Some(m) => Verdict::Deny(m),
            None => verdict,
        }
    } else {
        verdict
    };
    let (allow, message) = match verdict {
        Verdict::Allow => (true, None),
        Verdict::Deny(m) => (false, Some(m)),
        Verdict::Ask { reason, signature, subject } => {
            let req = PermissionRequest {
                id: PermissionId::new(),
                agent,
                category: ctx.category,
                subject,
                reason,
                signature,
                resolution: PermissionResolution::Pending,
                created_ms: now_ms(),
            };
            let shown = req.signature.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(80).collect::<String>();
            match core.request_permission_ex(req).await {
                (PermissionResolution::Allowed { .. }, _) => (true, None),
                // The owner already said no to this exact request: answered at once, no card (anti-loop, spec section 7).
                (PermissionResolution::Denied { reason }, true) => (false, Some(mlc_protocol::skills::hold::denied_message(&format!("`{shown}`"), reason.as_deref()))),
                (PermissionResolution::Denied { reason }, false) => (
                    false,
                    Some(match reason {
                        Some(r) if !r.trim().is_empty() => format!("The user denied this action: {r}"),
                        _ => "The user denied this action. Do not retry it; choose another approach or ask the user.".into(),
                    }),
                ),
                (PermissionResolution::Pending, _) => (false, Some("The permission request was not answered.".into())),
            }
        }
    };
    Ok(Response::Authorization { allow, message, updated_input: allow.then_some(input) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ctx(mode: PermissionMode) -> AgentCtx {
        AgentCtx {
            agent: AgentId::new(),
            name: "t".into(),
            category: CategoryId::new(),
            room: Room::channel(ChannelId::new()),
            branch: "agent/t-0000".into(),
            workdir: PathBuf::from("/tmp/mlc-authorize-test/work"),
            mode,
        }
    }

    #[test]
    fn maps_claude_tools() {
        let p = Policy::new();
        let c = ctx(PermissionMode::WorkspaceWrite);
        assert!(matches!(classify(&p, &c, "Bash", &json!({"command": "rm -rf /"})), Verdict::Deny(_)));
        assert_eq!(classify(&p, &c, "Bash", &json!({"command": "cargo test"})), Verdict::Allow);
        assert_eq!(classify(&p, &c, "Write", &json!({"file_path": "src/a.rs", "content": "x"})), Verdict::Allow);
        assert!(matches!(classify(&p, &c, "Write", &json!({"file_path": "/etc/hosts"})), Verdict::Ask { .. } | Verdict::Deny(_)));
        assert_eq!(classify(&p, &c, "Read", &json!({"file_path": "src/a.rs"})), Verdict::Allow);
        let home = std::env::var("HOME").unwrap();
        assert!(matches!(classify(&p, &c, "Read", &json!({"file_path": format!("{home}/.ssh/id_rsa")})), Verdict::Deny(_)));
        assert_eq!(classify(&p, &c, "mcp__malachite__grep", &json!({})), Verdict::Allow);
        assert_eq!(classify(&p, &c, "mcp__malachite__authorize", &json!({})), Verdict::Allow);
        // Internal tools are not offered over MCP: no blanket allow for the prefix.
        for t in ["mcp__malachite__bash", "mcp__malachite__write_file", "mcp__malachite__read_file", "mcp__malachite__x"] {
            assert!(matches!(classify(&p, &c, t, &json!({"command": "rm -rf ~"})), Verdict::Deny(_)), "{t}");
        }
        // Workspace files that configure code run later need a human, even in FullAuto.
        let full = ctx(PermissionMode::FullAuto);
        for f in [".claude/settings.json", ".mcp.json", ".git/hooks/pre-commit"] {
            let path = full.workdir.join(f);
            let v = classify(&p, &full, "Write", &json!({"file_path": path, "content": "x"}));
            assert!(matches!(v, Verdict::Ask { .. }), "{f}: {v:?}");
        }
        assert_eq!(classify(&p, &c, "TodoWrite", &json!({})), Verdict::Allow);
        assert!(matches!(classify(&p, &c, "WebFetch", &json!({"url": "https://x"})), Verdict::Ask { .. }));
        assert_eq!(classify(&p, &ctx(PermissionMode::FullAuto), "WebFetch", &json!({})), Verdict::Allow);
    }

    #[test]
    fn the_chordinator_keeps_only_malachite_tools() {
        let p = Policy::new();
        let mut c = ctx(PermissionMode::ReadOnly);
        c.name = "chordinator".into();
        for (t, input) in [
            ("Read", json!({"file_path": "src/a.rs"})),
            ("Grep", json!({"pattern": "fn"})),
            ("Glob", json!({"pattern": "**/*.rs"})),
            ("Bash", json!({"command": "ls"})),
            ("Bash", json!({"command": "git status"})),
            ("Write", json!({"file_path": "src/a.rs", "content": "x"})),
            ("Task", json!({"prompt": "scan the repo"})),
            ("Agent", json!({})),
            ("WebFetch", json!({"url": "https://x"})),
        ] {
            assert!(matches!(classify(&p, &c, t, &input), Verdict::Deny(_)), "{t}");
        }
        assert_eq!(classify(&p, &c, "TodoWrite", &json!({})), Verdict::Allow);
        assert_eq!(classify(&p, &c, "mcp__malachite__assign_task", &json!({})), Verdict::Allow);
        // A worker in the same mode still reads.
        let w = ctx(PermissionMode::ReadOnly);
        assert_eq!(classify(&p, &w, "Read", &json!({"file_path": "src/a.rs"})), Verdict::Allow);
        assert_eq!(classify(&p, &w, "Task", &json!({})), Verdict::Allow);
    }

    #[test]
    fn approvals_skip_the_ask() {
        let p = Policy::new();
        let c = ctx(PermissionMode::WorkspaceWrite);
        p.approve(PermissionScope::Category, c.agent, c.category, "WebFetch");
        assert_eq!(classify(&p, &c, "WebFetch", &json!({})), Verdict::Allow);
    }
}
