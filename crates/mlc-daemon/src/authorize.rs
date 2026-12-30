//! `Request::AuthorizeTool`: Claude Code's `--permission-prompt-tool`
//! bridge. Maps Claude Code tool names onto Malachite's policy.

use crate::core::{Core, RpcResult};
use crate::env::session_ctx;
use mlc_agent::AgentCtx;
use mlc_policy::{CommandCtx, Policy};
use mlc_protocol::*;
use serde_json::Value;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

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

/// Claude Code tools that write a file.
const EDITS: &[&str] = &["Write", "Edit", "MultiEdit", "NotebookEdit"];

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
/// * `WebSearch` → allowed; `WebFetch` → allowed for a public `https` address, else Ask (capabilities §8)
/// * anything else → Ask (unless approved before or in `FullAuto`)
///
/// The built-in `@chordinator` coordinates through Malachite's tools only:
/// every Claude Code tool but its todo list is refused (it is also started
/// without them, `--disallowedTools`).
///
/// `cctx`: `ctx` for the policy, with what the session's commands start with.
pub fn classify(policy: &Policy, ctx: &AgentCtx, cctx: &CommandCtx, name: &str, input: &Value) -> Verdict {
    if mlc_agent::prompt::is_coordinator(ctx) && !name.starts_with("mcp__malachite__") && !COORDINATOR_KEEPS.contains(&name) {
        if name == "AskUserQuestion" {
            return Verdict::Deny("There is no question form here. Write the question as your answer and end your turn: the owner reads your room and answers there.".into());
        }
        return Verdict::Deny(format!(
            "`{name}` is not available to @chordinator: it coordinates only (no reading or searching the project, no commands, edits or sub-agents). Hand the work to an agent with assign_task."
        ));
    }
    match name {
        "Bash" => {
            let Some(command) = str_arg(input, &["command"]) else {
                return Verdict::Deny("Bash call without a `command`".into());
            };
            match policy.check_command(cctx, command) {
                PolicyDecision::Allow => Verdict::Allow,
                // The same one line as the chat-loop route (autonomy.md §4.3), with this route's tool names.
                PolicyDecision::Deny { reason } if reason.contains(" is blocked here") => {
                    Verdict::Deny(mlc_protocol::locks::for_claude_code(&reason))
                }
                PolicyDecision::Deny { reason } => {
                    Verdict::Deny(mlc_protocol::locks::for_claude_code(&format!("Blocked by Malachite policy: {reason}")))
                }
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
            let real = mlc_agent::fs::real_path(&abs);
            let decision = match policy.check_write(cctx, &abs) {
                d @ PolicyDecision::Deny { .. } => d,
                d if real == abs => d,
                _ => policy.check_write(cctx, &real),
            };
            match decision {
                PolicyDecision::Allow => Verdict::Allow,
                PolicyDecision::Deny { reason } => Verdict::Deny(format!("Blocked by Malachite policy: {reason}")),
                PolicyDecision::Ask { reason, signature } => {
                    Verdict::Ask { reason, signature, subject: PermissionSubject::WriteOutside { path: real } }
                }
            }
        }
        "Read" | "Grep" | "Glob" | "LS" | "NotebookRead" => match str_arg(input, &["file_path", "path", "notebook_path"]) {
            Some(p) => {
                let abs = resolve(&ctx.workdir, p);
                let real = mlc_agent::fs::real_path(&abs);
                match policy.check_read(cctx, &abs) {
                    PolicyDecision::Deny { reason } => Verdict::Deny(format!("Blocked by Malachite policy: {reason}")),
                    _ => match policy.check_read(cctx, &real) {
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
            // A tool of an MCP server of the owner: `InvokeTool` offers it only if the agent has it, and asks there.
            if tool == "authorize" || tool.contains("__") || mlc_agent::EXTERNAL_TOOLS.contains(&tool) || mlc_agent::COORDINATOR_TOOLS.contains(&tool) {
                Verdict::Allow
            } else {
                Verdict::Deny(format!("`{n}` is not a tool Malachite offers to Claude Code"))
            }
        }
        n if HARMLESS.contains(&n) => Verdict::Allow,
        // Claude Code's own web search: it reads search results, nothing local (capabilities §8).
        "WebSearch" => Verdict::Allow,
        // Its page reader: a public https page needs no card; a local, private or plain-http address does.
        "WebFetch" if ctx.mode == PermissionMode::FullAuto || policy.is_approved(ctx.agent, ctx.category, name) => Verdict::Allow,
        "WebFetch" => {
            let url = str_arg(input, &["url"]).unwrap_or("").trim();
            match public_https(url) {
                Ok(_) => Verdict::Allow,
                Err(why) => web_fetch_ask(url, why, input),
            }
        }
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

fn web_fetch_ask(url: &str, why: &str, input: &Value) -> Verdict {
    let shown: String = url.chars().take(200).collect();
    let reason = if shown.is_empty() { format!("WebFetch without an address ({why})") } else { format!("WebFetch of {shown}: {why}") };
    Verdict::Ask { reason, signature: "WebFetch".into(), subject: PermissionSubject::Tool { name: "WebFetch".into(), input: input.clone() } }
}

/// A public `https` address, as far as its text tells: an IP literal is judged here; a name still has to resolve to
/// public addresses ([`authorize_tool`] looks it up).
#[derive(Debug, PartialEq, Eq)]
enum PublicHttps {
    Ip,
    Name { host: String, port: u16 },
}

/// DNS names that never reach the public internet (RFC 6761, RFC 6762, RFC 8375 and common private use).
const LOCAL_SUFFIXES: &[&str] =
    &["localhost", "local", "internal", "intranet", "lan", "home", "corp", "private", "localdomain", "home.arpa", "arpa", "test", "invalid", "example", "onion"];

/// Names reserved for documentation (RFC 2606), like the documentation address ranges `mlc_search` refuses: no real
/// page lives there, so a fetch of one is not waved through.
const EXAMPLE_NAMES: &[&str] = &["example.com", "example.net", "example.org"];

/// Is `url` a public `https` address WebFetch may read without asking? `Err`: why not, in words for the card.
/// The text is read strictly: anything unusual (other characters, numeric forms other than plain dotted IPv4, a name
/// without a dot) is not public, so it asks.
fn public_https(url: &str) -> Result<PublicHttps, &'static str> {
    if url.is_empty() {
        return Err("no address given");
    }
    if !url.is_ascii() || url.chars().any(|c| c.is_ascii_control() || c == ' ') {
        return Err("the address has unusual characters");
    }
    let Some((scheme, rest)) = url.split_once("://") else { return Err("not an https address") };
    if scheme.eq_ignore_ascii_case("http") {
        return Err("plain http, not https");
    }
    if !scheme.eq_ignore_ascii_case("https") {
        return Err("not an https address");
    }
    let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or("");
    // `user:pass@host`: the host is after the last `@`.
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let (host, port) = if let Some(r) = host_port.strip_prefix('[') {
        let Some((ip, after)) = r.split_once(']') else { return Err("the address is malformed") };
        (ip, after)
    } else {
        match host_port.find(':') {
            Some(i) => (&host_port[..i], &host_port[i..]),
            None => (host_port, ""),
        }
    };
    let port = match port {
        "" => 443,
        p => match p.strip_prefix(':') {
            Some("") => 443,
            Some(n) if n.bytes().all(|b| b.is_ascii_digit()) => n.parse::<u16>().map_err(|_| "the address is malformed")?,
            _ => return Err("the address is malformed"),
        },
    };
    if host_port.starts_with('[') {
        let ip: Ipv6Addr = host.parse().map_err(|_| "the address is malformed")?;
        return if mlc_search::fetch::address_allowed(IpAddr::V6(ip)) { Ok(PublicHttps::Ip) } else { Err("a private or local address") };
    }
    let lower = host.to_ascii_lowercase();
    let name = lower.strip_suffix('.').unwrap_or(&lower);
    if name.is_empty() {
        return Err("the address has no host");
    }
    if let Ok(ip) = name.parse::<Ipv4Addr>() {
        return if mlc_search::fetch::address_allowed(IpAddr::V4(ip)) { Ok(PublicHttps::Ip) } else { Err("a private or local address") };
    }
    let labels: Vec<&str> = name.split('.').collect();
    let label_ok = |l: &&str| !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && !l.ends_with('-') && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if name.len() > 253 || !labels.iter().all(label_ok) {
        return Err("the address is malformed");
    }
    let under = |list: &[&str]| list.iter().any(|s| name == *s || name.ends_with(&format!(".{s}")));
    if under(LOCAL_SUFFIXES) {
        return Err("a local name");
    }
    if under(EXAMPLE_NAMES) {
        return Err("a name reserved for examples");
    }
    // A public name has a dot and a real top-level domain (letters, or an internationalized `xn--` one); numbers
    // there are another way of writing an IP address (`127.1`, `0x7f.1`).
    let tld = labels[labels.len() - 1];
    if labels.len() < 2 {
        return Err("a local name");
    }
    if !(tld.starts_with("xn--") || (tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic()))) {
        return Err("an unusual address");
    }
    Ok(PublicHttps::Name { host: name.to_string(), port })
}

/// How long a WebFetch's name may take to resolve before it is judged on its text alone.
const RESOLVE_WAIT: Duration = Duration::from_secs(2);

/// A WebFetch to a public-looking name that points at a private or local address (`127.0.0.1.nip.io`) asks too.
/// A lookup that fails or takes too long leaves the verdict as it is: the fetch itself will fail the same way.
async fn web_fetch_resolves_privately(input: &Value) -> Option<Verdict> {
    let url = str_arg(input, &["url"]).unwrap_or("").trim();
    let Ok(PublicHttps::Name { host, port }) = public_https(url) else { return None };
    let addrs: Vec<IpAddr> = match tokio::time::timeout(RESOLVE_WAIT, tokio::net::lookup_host((host.as_str(), port))).await {
        Ok(Ok(a)) => a.map(|s| s.ip()).collect(),
        _ => return None,
    };
    private_among(&addrs).then(|| web_fetch_ask(url, "its name points at a private or local address", input))
}

fn private_among(addrs: &[IpAddr]) -> bool { addrs.iter().any(|a| !mlc_search::fetch::address_allowed(*a)) }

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
        Some(abs) if crate::env::on_closed_drive(core, &ctx, &abs) => {
            Verdict::Deny(format!("Blocked by Malachite policy: {} is on {}", abs.display(), crate::env::CLOSED_DRIVE))
        }
        _ => classify(&core.policy, &ctx, &session_ctx(core, &ctx), name, &input),
    };
    // A page WebFetch may read on its text alone still has to resolve to public addresses (not when the owner
    // approved WebFetch or the agent runs in full auto: then it was allowed whatever the address).
    let verdict = match verdict {
        Verdict::Allow if name == "WebFetch" && ctx.mode != PermissionMode::FullAuto && !core.policy.is_approved(ctx.agent, ctx.category, name) => {
            web_fetch_resolves_privately(&input).await.unwrap_or(Verdict::Allow)
        }
        v => v,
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
                deadline_ms: None,
                decided_by_timeout: false,
                recommended: None,
            };
            let shown = req.signature.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(80).collect::<String>();
            match core.request_permission_ex(req).await {
                (PermissionResolution::Allowed { .. }, _) => (true, None),
                // The owner already said no to this exact request: answered at once, no card (anti-loop, spec section 7).
                (PermissionResolution::Denied { reason }, true) => (false, Some(mlc_protocol::skills::hold::denied_message(&format!("`{shown}`"), reason.as_deref()))),
                // Still waiting after `approvals.detach_after`: HELD, the card stays open (autonomy.md §5.4); or the
                // approval timeout chose Deny: the daemon's text is the whole answer.
                (PermissionResolution::Denied { reason: Some(r) }, false) if crate::gate::is_held(Some(&r)) || r.starts_with("The owner didn't answer within ") => {
                    (false, Some(mlc_protocol::locks::for_claude_code(&r)))
                }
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
    // What was packed while the agent rested is there before its tool looks for it.
    if allow && let Ok(info) = core.agent_info(agent) {
        let ctx = AgentCtx::from_info(&info);
        let ready = match name {
            // It keeps no gate shut while it waits for the tool: another command of the same message may need it.
            "Bash" => crate::builds::enter(core, &ctx, str_arg(&input, &["command"]).unwrap_or(""), None).await.map(|u| {
                if let Some(run) = u.map(crate::builds::Use::running) {
                    crate::build_slots::lend(core, agent, run);
                }
            }),
            "Glob" => {
                let base = resolve(&ctx.workdir, str_arg(&input, &["path"]).unwrap_or("."));
                let into = crate::builds::reach(core, &ctx, &base).await;
                into.and(crate::builds::reach_glob(core, &ctx, &base, str_arg(&input, &["pattern"]).unwrap_or("")).await)
            }
            // Its result comes from Claude Code: the folders it lists have to be there.
            "LS" => {
                let dir = resolve(&ctx.workdir, str_arg(&input, &["path"]).unwrap_or("."));
                let into = crate::builds::reach(core, &ctx, &dir).await;
                into.and(crate::builds::reach_glob(core, &ctx, &dir, "*/*").await)
            }
            _ => match str_arg(&input, &["file_path", "path", "notebook_path"]) {
                Some(p) => {
                    let p = resolve(&ctx.workdir, p);
                    let ready = crate::builds::reach(core, &ctx, &p).await;
                    if EDITS.contains(&name) {
                        crate::builds::edited(core, agent, &p);
                    }
                    ready
                }
                None => Ok(()),
            },
        };
        if let Err(e) = ready {
            return Ok(Response::Authorization { allow: false, message: Some(format!("{e:#}")), updated_input: None });
        }
    }
    // Claude Code runs it itself: the turn to build is waited for before it may begin, and comes back when it has ended.
    if allow
        && name == "Bash"
        && let Some(command) = str_arg(&input, &["command"])
        && let Some(slot) = crate::build_slots::turn(core, agent, command).await
    {
        crate::build_slots::lend(core, agent, slot);
    }
    Ok(Response::Authorization { allow, message, updated_input: allow.then_some(input) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn classify(policy: &Policy, ctx: &AgentCtx, name: &str, input: &Value) -> Verdict {
        super::classify(policy, ctx, &crate::env::command_ctx(ctx), name, input)
    }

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
        // One line saying what to do instead, with this route's tool names (autonomy.md §4.3).
        assert_eq!(
            classify(&p, &c, "Bash", &json!({"command": "rm -rf build"})),
            Verdict::Deny("`rm` is blocked here. Instead: Use mcp__malachite__delete_file: it removes the file and can be undone.".into())
        );
        match classify(&p, &ctx(PermissionMode::FullAuto), "Bash", &json!({"command": "pkill node"})) {
            Verdict::Deny(m) => assert!(m.starts_with("`pkill` is blocked here. Instead:") && m.contains("mcp__malachite__fire_child"), "{m}"),
            v => panic!("{v:?}"),
        }
        assert_eq!(classify(&p, &c, "Write", &json!({"file_path": "src/a.rs", "content": "x"})), Verdict::Allow);
        assert!(matches!(classify(&p, &c, "Write", &json!({"file_path": "/etc/hosts"})), Verdict::Ask { .. } | Verdict::Deny(_)));
        assert_eq!(classify(&p, &c, "Read", &json!({"file_path": "src/a.rs"})), Verdict::Allow);
        let home = std::env::var("HOME").unwrap();
        assert!(matches!(classify(&p, &c, "Read", &json!({"file_path": format!("{home}/.ssh/id_rsa")})), Verdict::Deny(_)));
        assert_eq!(classify(&p, &c, "mcp__malachite__grep", &json!({})), Verdict::Allow);
        assert_eq!(classify(&p, &c, "mcp__malachite__authorize", &json!({})), Verdict::Allow);
        // read_file is offered over MCP for what Claude Code's own Read cannot open (attachments, audio, office files).
        assert_eq!(classify(&p, &c, "mcp__malachite__read_file", &json!({"path": "src/a.rs"})), Verdict::Allow);
        // Internal tools are not offered over MCP: no blanket allow for the prefix.
        for t in ["mcp__malachite__bash", "mcp__malachite__write_file", "mcp__malachite__edit_file", "mcp__malachite__x"] {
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
    fn the_card_of_a_write_names_the_place_it_lands_on() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().canonicalize().unwrap().join("work");
        // Only named, nothing is written there. (The temporary folder is open to commands.)
        let other = std::fs::canonicalize(std::env::var("HOME").unwrap()).unwrap().join("mlc-no-such-folder");
        std::fs::create_dir_all(work.join("src")).unwrap();
        std::os::unix::fs::symlink(&other, work.join("src/notes")).unwrap();
        let mut c = ctx(PermissionMode::WorkspaceWrite);
        c.workdir = work.clone();
        match classify(&Policy::new(), &c, "Write", &json!({"file_path": "src/notes/a.txt", "content": "x"})) {
            Verdict::Ask { subject: PermissionSubject::WriteOutside { path }, .. } => assert_eq!(path, other.join("a.txt")),
            v => panic!("{v:?}"),
        }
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
        let Verdict::Deny(why) = classify(&p, &c, "AskUserQuestion", &json!({"questions": []})) else { panic!() };
        assert!(why.contains("Write the question as your answer") && !why.contains("assign_task"), "{why}");
        assert_eq!(classify(&p, &c, "TodoWrite", &json!({})), Verdict::Allow);
        assert_eq!(classify(&p, &c, "mcp__malachite__assign_task", &json!({})), Verdict::Allow);
        // A worker in the same mode still reads.
        let w = ctx(PermissionMode::ReadOnly);
        assert_eq!(classify(&p, &w, "Read", &json!({"file_path": "src/a.rs"})), Verdict::Allow);
        assert_eq!(classify(&p, &w, "Task", &json!({})), Verdict::Allow);
    }

    #[test]
    fn claude_web_search_needs_no_card() {
        let p = Policy::new();
        for mode in [PermissionMode::ReadOnly, PermissionMode::WorkspaceWrite] {
            assert_eq!(classify(&p, &ctx(mode), "WebSearch", &json!({"query": "rust 2027 edition"})), Verdict::Allow);
        }
        // The Chordinator is still started without it and refused it.
        let mut c = ctx(PermissionMode::WorkspaceWrite);
        c.name = "chordinator".into();
        assert!(matches!(classify(&p, &c, "WebSearch", &json!({"query": "x"})), Verdict::Deny(_)));
    }

    #[test]
    fn claude_web_fetch_reads_public_https_pages_and_asks_for_the_rest() {
        let p = Policy::new();
        let c = ctx(PermissionMode::WorkspaceWrite);
        let fetch = |url: &str| classify(&p, &c, "WebFetch", &json!({"url": url, "prompt": "summarize"}));
        for url in [
            "https://docs.rs/tokio/latest/tokio/",
            "HTTPS://Docs.RS",
            "https://www.rust-lang.org:443/learn?x=1#top",
            "https://news.ycombinator.com.",
            "https://xn--bcher-kva.xn--tckwe/",
            "https://user:pw@github.com/a/b",
            "https://8.8.8.8/",
            "https://1.1.1.1:8443/dns-query",
            "https://[2606:4700:4700::1111]/",
            "https://[2001:4860:4860::8888]:443/x",
        ] {
            assert_eq!(fetch(url), Verdict::Allow, "{url}");
        }
        for url in [
            // not https
            "http://example.com/",
            "ftp://example.com/",
            "file:///etc/passwd",
            "docs.rs",
            "",
            // reserved for documentation
            "https://example.com",
            "https://www.example.org/x",
            // local names
            "https://localhost/",
            "https://localhost:3000/api",
            "https://app.localhost/",
            "https://printer.local/",
            "https://metadata.google.internal/computeMetadata/v1/",
            "https://router.lan/",
            "https://router.home.arpa/",
            "https://x",
            "https://intranet/",
            // private, loopback, link-local, CGNAT, unspecified
            "https://127.0.0.1/",
            "https://10.1.2.3/",
            "https://172.16.0.1/",
            "https://192.168.1.10:8443/",
            "https://169.254.169.254/latest/meta-data/",
            "https://100.64.0.1/",
            "https://0.0.0.0/",
            // IPv6 loopback, ULA, link-local, v4-mapped private
            "https://[::1]/",
            "https://[fd12:3456:789a::1]/",
            "https://[fe80::1]/",
            "https://[::ffff:127.0.0.1]/",
            "https://[fe80::1%25en0]/",
            // other ways of writing an address, and tricks with the authority
            "https://127.1/",
            "https://2130706433/",
            "https://0x7f.0.0.1/",
            "https://0177.0.0.1/",
            "https://docs.rs@127.0.0.1/",
            "https://127.0.0.1\\@docs.rs/",
            "https://do cs.rs/",
            "https://döcs.rs/",
            "https://docs.rs:99999/",
            "https://docs.rs:abc/",
            "https://-bad-.com/",
            "https://[::1/",
        ] {
            let v = fetch(url);
            assert!(matches!(v, Verdict::Ask { ref signature, .. } if signature == "WebFetch"), "{url}: {v:?}");
        }
        // The card says what and why.
        let Verdict::Ask { reason, subject, .. } = fetch("http://localhost:3000/") else { panic!() };
        assert!(reason.contains("http://localhost:3000/") && reason.contains("http"), "{reason}");
        assert!(matches!(subject, PermissionSubject::Tool { ref name, .. } if name == "WebFetch"));
        // Full auto and an approval still allow everything, as before.
        let full = ctx(PermissionMode::FullAuto);
        assert_eq!(classify(&p, &full, "WebFetch", &json!({"url": "http://localhost:3000/"})), Verdict::Allow);
        p.approve(PermissionScope::Category, c.agent, c.category, "WebFetch");
        assert_eq!(classify(&p, &c, "WebFetch", &json!({"url": "https://192.168.1.1/"})), Verdict::Allow);
    }

    #[test]
    fn a_public_name_is_looked_up_and_a_private_answer_asks() {
        assert_eq!(public_https("https://Docs.RS./x"), Ok(PublicHttps::Name { host: "docs.rs".into(), port: 443 }));
        assert_eq!(public_https("https://crates.io:8443"), Ok(PublicHttps::Name { host: "crates.io".into(), port: 8443 }));
        assert_eq!(public_https("https://9.9.9.9"), Ok(PublicHttps::Ip));
        let public: IpAddr = "93.184.215.14".parse().unwrap();
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        let ula: IpAddr = "fd00::1".parse().unwrap();
        assert!(!private_among(&[public]));
        assert!(private_among(&[public, loopback]));
        assert!(private_among(&[ula]));
        assert!(!private_among(&[]));
    }

    #[test]
    fn approvals_skip_the_ask() {
        let p = Policy::new();
        let c = ctx(PermissionMode::WorkspaceWrite);
        p.approve(PermissionScope::Category, c.agent, c.category, "WebFetch");
        assert_eq!(classify(&p, &c, "WebFetch", &json!({})), Verdict::Allow);
    }
}
