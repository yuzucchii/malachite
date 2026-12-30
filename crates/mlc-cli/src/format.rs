//! Human-readable formatting of protocol values. Every function returns a
//! `String` so it can be unit tested; nothing here prints.

use crate::style::*;
use mlc_protocol::plural;
use mlc_protocol::timeline::Segment;
use mlc_protocol::*;
use std::collections::HashMap;
use unicode_width::UnicodeWidthStr;

/// Indentation used for message bodies.
pub const INDENT: &str = "  ";

/// `provider model` of an agent for listings, with `· Pragma` when it is on Pragma (it starts swarms of agents).
pub fn agent_model(spec: &AgentSpec) -> String {
    let pragma = if is_pragma(spec.reasoning_effort.as_deref()) { " · Pragma" } else { "" };
    format!("{} {}{pragma}", spec.provider, spec.model)
}

// ───────────────────────────── names ─────────────────────────────

/// Agent id → display name lookup.
#[derive(Clone, Debug, Default)]
pub struct Names {
    agents: HashMap<AgentId, String>,
}

impl Names {
    pub fn new(agents: &[AgentInfo]) -> Self {
        let mut n = Self::default();
        for a in agents {
            n.insert(a);
        }
        n
    }

    pub fn insert(&mut self, a: &AgentInfo) {
        self.agents.insert(a.id, a.spec.name.clone());
    }

    pub fn knows(&self, id: AgentId) -> bool { self.agents.contains_key(&id) }

    /// Plain (uncoloured) name of an agent.
    pub fn agent(&self, id: AgentId) -> String {
        self.agents
            .get(&id)
            .map(|n| printable(n))
            .unwrap_or_else(|| short_id(&id.to_string()))
    }

    /// Plain name of an author.
    pub fn author_plain(&self, a: &Author) -> String {
        match a {
            Author::Human => "you".into(),
            Author::Agent(id) => self.agent(*id),
            Author::System => "system".into(),
        }
    }

    /// Coloured name of an author.
    pub fn author(&self, a: &Author) -> String {
        match a {
            Author::Human => paint("1;32", "you"),
            Author::Agent(id) => name_color(&self.agent(*id)),
            Author::System => dim("system"),
        }
    }
}

/// `agent-1A2B` style short form of an id (last 6 chars).
pub fn short_id(id: &str) -> String {
    let n = id.chars().count();
    let tail: String = id.chars().skip(n.saturating_sub(6)).collect();
    format!("agent-{}", tail.to_lowercase())
}

// ───────────────────────────── text helpers ─────────────────────────────

/// Truncate to at most `max` characters, appending `…` when cut.
pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// A line of a file or a message as a terminal can show it: tabs as spaces, and characters that would steer the terminal or hide
/// what stands there as something to see.
pub fn printable(line: &str) -> String {
    let mut out = String::new();
    for c in line.trim_end_matches('\n').trim_end_matches('\r').chars() {
        match c {
            '\t' => {
                let n = 4 - out.width() % 4;
                out.push_str(&" ".repeat(n));
            }
            '\0'..='\x1f' => out.push(char::from_u32(0x2400 + c as u32).unwrap_or('?')),
            '\x7f'..='\u{9f}' | '\u{200b}'..='\u{200f}' | '\u{2060}'..='\u{2065}' | '\u{feff}' => out.push_str(&code_point(c)),
            c if turns_or_hides(c) => out.push_str(&code_point(c)),
            c => out.push(c),
        }
    }
    out
}

fn code_point(c: char) -> String { format!("<U+{:04X}>", c as u32) }

/// Characters that turn the direction of writing around or stand for nothing one can see, and that no plain text needs.
fn turns_or_hides(c: char) -> bool {
    matches!(c, '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}' | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e007f}')
}

/// Text an agent wrote, of any number of lines, or a piece of it: as it is, but nothing in it steers the terminal. (What joins
/// emoji and the letters of some languages stays, unlike in [`printable`].)
pub fn readable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' | '\t' => out.push(c),
            '\r' => {}
            '\0'..='\x1f' => out.push(char::from_u32(0x2400 + c as u32).unwrap_or('?')),
            '\x7f'..='\u{9f}' => out.push_str(&code_point(c)),
            '\u{200b}' => out.push_str(&code_point(c)),
            c if turns_or_hides(c) => out.push_str(&code_point(c)),
            c => out.push(c),
        }
    }
    out
}

/// The first line of a change's message, at most `max` characters of it. Agents write these.
pub fn headline(message: &str, max: usize) -> String { truncate(&printable(message.lines().next().unwrap_or("").trim()), max) }

/// Collapse whitespace/newlines into one [printable] line.
pub fn one_line(s: &str) -> String {
    printable(&s.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// `1234` → `1.2k`.
pub fn tokens(n: u64) -> String {
    if n < 1000 {
        n.to_string()
    } else if n < 1_000_000 {
        trim_zero(format!("{:.1}", n as f64 / 1000.0)) + "k"
    } else {
        trim_zero(format!("{:.1}", n as f64 / 1_000_000.0)) + "M"
    }
}

fn trim_zero(s: String) -> String {
    match s.strip_suffix(".0") {
        Some(t) => t.to_string(),
        None => s,
    }
}

/// `2048` → `2.0 KiB`.
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// Relative time, e.g. `5m ago`.
pub fn ago(ms: Millis, now: Millis) -> String {
    if ms == 0 {
        return "never".into();
    }
    let s = now.saturating_sub(ms) / 1000;
    if s < 45 {
        "just now".into()
    } else if s < 3600 {
        format!("{}m ago", (s + 30) / 60)
    } else if s < 86_400 {
        format!("{}h ago", s / 3600)
    } else if s < 30 * 86_400 {
        format!("{}d ago", s / 86_400)
    } else {
        format!("{}mo ago", s / (30 * 86_400))
    }
}

/// Local wall-clock time: `14:03`, or `12-14 14:03` when older than 20 hours.
pub fn clock(ms: Millis) -> String {
    let secs = (ms / 1000) as libc::time_t;
    // SAFETY: localtime_r only writes into `tm`, which we own.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&secs, &mut tm).is_null() };
    if !ok {
        return "--:--".into();
    }
    if now_ms().saturating_sub(ms) > 20 * 3600 * 1000 {
        format!(
            "{:02}-{:02} {:02}:{:02}",
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min
        )
    } else {
        format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
    }
}

/// Replace a leading `$HOME` with `~`.
pub fn tilde(p: &std::path::Path) -> String {
    let s = p.display().to_string();
    if let Some(home) = std::env::var_os("HOME") {
        let home = home.to_string_lossy().to_string();
        if !home.is_empty()
            && home != "/"
            && let Some(rest) = s.strip_prefix(&home)
            && (rest.is_empty() || rest.starts_with('/'))
        {
            return format!("~{rest}");
        }
    }
    s
}

// ───────────────────────────── enums ─────────────────────────────

pub fn mode_name(m: PermissionMode) -> &'static str {
    match m {
        PermissionMode::ReadOnly => "read-only",
        PermissionMode::WorkspaceWrite => "workspace-write",
        PermissionMode::FullAuto => "full-auto",
    }
}

pub fn parse_mode(s: &str) -> Result<PermissionMode, String> {
    match s.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "read-only" | "readonly" | "ro" | "read" => Ok(PermissionMode::ReadOnly),
        "workspace-write" | "workspace" | "write" | "ww" | "default" => {
            Ok(PermissionMode::WorkspaceWrite)
        }
        "full-auto" | "auto" | "full" | "yolo" => Ok(PermissionMode::FullAuto),
        other => Err(format!(
            "unknown permission mode `{other}` (read-only | workspace-write | full-auto)"
        )),
    }
}

pub fn scope_name(s: PermissionScope) -> &'static str {
    match s {
        PermissionScope::Once => "once",
        PermissionScope::Agent => "agent",
        PermissionScope::Category => "category",
        PermissionScope::Global => "global",
    }
}

/// How long an answer holds, for people.
pub fn scope_words(s: PermissionScope) -> &'static str {
    match s {
        PermissionScope::Once => "once",
        PermissionScope::Agent => "always, for this agent",
        PermissionScope::Category => "always, in this project",
        PermissionScope::Global => "always, in every project",
    }
}

pub fn parse_scope(s: &str) -> Result<PermissionScope, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "once" | "o" => Ok(PermissionScope::Once),
        "agent" | "session" => Ok(PermissionScope::Agent),
        "category" | "project" | "cat" | "always" => Ok(PermissionScope::Category),
        "global" | "everywhere" => Ok(PermissionScope::Global),
        other => Err(format!(
            "unknown scope `{other}` (once | agent | category | global)"
        )),
    }
}

pub fn parse_provider(s: &str) -> Result<ProviderId, String> {
    let s = s.trim();
    if s == "mock" {
        return Ok(ProviderId::Custom("mock".into()));
    }
    s.parse::<ProviderId>()
}

pub fn state_name(s: &AgentState) -> String {
    match s {
        AgentState::Idle => "idle".into(),
        AgentState::Thinking => "thinking".into(),
        AgentState::RunningTool { name } => format!("running {name}"),
        AgentState::AwaitingPermission { .. } => "awaiting permission".into(),
        AgentState::Stopped => "stopped".into(),
        AgentState::Failed { error } => format!("failed: {}", truncate(&one_line(error), 60)),
        AgentState::Finished { summary } => format!("finished: {}", truncate(&one_line(summary), 60)),
    }
}

/// Coloured agent state.
pub fn state_colored(s: &AgentState) -> String {
    let t = state_name(s);
    match s {
        AgentState::Idle => green(&t),
        AgentState::Thinking | AgentState::RunningTool { .. } => cyan(&t),
        AgentState::AwaitingPermission { .. } => yellow(&t),
        AgentState::Stopped | AgentState::Finished { .. } => dim(&t),
        AgentState::Failed { .. } => red(&t),
    }
}

/// Presence dot for an agent state.
pub fn state_dot(s: &AgentState) -> String {
    match s {
        AgentState::Idle => green("●"),
        AgentState::Thinking | AgentState::RunningTool { .. } => cyan("●"),
        AgentState::AwaitingPermission { .. } => yellow("●"),
        AgentState::Stopped | AgentState::Finished { .. } => dim("○"),
        AgentState::Failed { .. } => red("●"),
    }
}

pub fn kind_name(k: SymbolKind) -> &'static str {
    match k {
        SymbolKind::Module => "mod",
        SymbolKind::Function => "fn",
        SymbolKind::Method => "method",
        SymbolKind::Struct => "struct",
        SymbolKind::Enum => "enum",
        SymbolKind::Trait => "trait",
        SymbolKind::Interface => "interface",
        SymbolKind::Class => "class",
        SymbolKind::Type => "type",
        SymbolKind::Constant => "const",
        SymbolKind::Variable => "var",
        SymbolKind::Macro => "macro",
        SymbolKind::Field => "field",
        SymbolKind::Other => "other",
    }
}

pub fn change_letter(k: FileChangeKind) -> String {
    match k {
        FileChangeKind::Added => green("A"),
        FileChangeKind::Modified => yellow("M"),
        FileChangeKind::Removed => red("D"),
        FileChangeKind::Conflicted => paint("1;31", "C"),
    }
}

// ───────────────────────────── permissions / policy ─────────────────────────────

pub fn subject_summary(s: &PermissionSubject) -> String {
    match s {
        PermissionSubject::Command { command, .. } => {
            format!("run `{}`", truncate(&one_line(command), 100))
        }
        PermissionSubject::WriteOutside { path } => format!("write {}", printable(&tilde(path))),
        PermissionSubject::Network { host } => format!("connect to {}", one_line(host)),
        PermissionSubject::Tool { name, input } if tool_name(name) == "merge_branch" => format!("merge {}", tool_input_summary(name, input)),
        PermissionSubject::Tool { name, input } => {
            let (name, s) = (one_line(name), tool_input_summary(name, input));
            if s.is_empty() {
                format!("use {name}")
            } else {
                format!("use {name} {s}")
            }
        }
    }
}

/// The most lines of a request that are shown under its [summary](subject_summary).
const SUBJECT_LINES: usize = 60;

/// All of what a person is asked to allow, when [`subject_summary`] leaves something of it out: a long command, one of several
/// lines, a tool with more than one argument. Empty when the summary says it all.
pub fn subject_in_full(s: &PermissionSubject) -> Vec<String> {
    let text = match s {
        PermissionSubject::Command { command, .. } => {
            let command = command.trim();
            if !command.contains(['\n', '\r']) && one_line(command).chars().count() <= 100 {
                return Vec::new();
            }
            command.to_string()
        }
        PermissionSubject::Tool { name, input } if tool_name(name) != "merge_branch" => {
            let summary = tool_input_summary("", input);
            match input {
                serde_json::Value::Null => return Vec::new(),
                serde_json::Value::Object(m) if m.values().all(|v| v.as_str().is_some_and(|v| one_line(v) == summary)) => return Vec::new(),
                _ => serde_json::to_string_pretty(input).unwrap_or_default(),
            }
        }
        _ => return Vec::new(),
    };
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<String> = lines.iter().take(SUBJECT_LINES).map(|l| printable(l)).collect();
    if lines.len() > SUBJECT_LINES {
        out.push(format!("… {} more; `mlc perm ls --json` has them all", plural(lines.len() - SUBJECT_LINES, "line")));
    }
    out
}

pub fn resolution_text(r: &PermissionResolution) -> String {
    match r {
        PermissionResolution::Pending => yellow("pending"),
        PermissionResolution::Allowed { scope } => {
            green(&format!("allowed ({})", scope_words(*scope)))
        }
        PermissionResolution::Denied { reason: Some(r) } => red(&format!("denied: {}", one_line(r))),
        PermissionResolution::Denied { reason: None } => red("denied"),
    }
}

pub fn decision(d: &PolicyDecision) -> String {
    match d {
        PolicyDecision::Allow => green("allow"),
        PolicyDecision::Ask { reason, signature } => {
            format!(
                "{} {reason}\n{}",
                yellow("ask"),
                dim(&format!("signature: {signature}"))
            )
        }
        PolicyDecision::Deny { reason } => format!("{} {reason}", red("deny")),
    }
}

pub fn auth_line(a: &AuthStatus) -> String { auth_row(a, 0) }

/// The sign-in state of every provider, in columns.
pub fn auth_lines(all: &[AuthStatus]) -> Vec<String> {
    let width = all.iter().map(|a| a.provider.to_string().chars().count()).max().unwrap_or(0);
    all.iter().map(|a| auth_row(a, width)).collect()
}

fn auth_row(a: &AuthStatus, width: usize) -> String {
    let p = format!("{:<width$}", a.provider.to_string());
    let st = match &a.state {
        AuthState::SignedOut => dim("signed out"),
        AuthState::SignedIn {
            account,
            expires_ms,
        } => {
            let mut s = green("signed in");
            if let Some(acc) = account {
                s.push_str(&format!(" as {acc}"));
            }
            if let Some(e) = expires_ms {
                let now = now_ms();
                if *e > now {
                    s.push_str(&dim(&format!(" (token valid {})", until(*e, now))));
                }
            }
            s
        }
        AuthState::External { detail } => format!("{} {}", cyan("external"), dim(detail)),
        AuthState::Error { message } => red(&format!("error: {message}")),
    };
    format!("{} {st}", bold(&p))
}

fn until(ms: Millis, now: Millis) -> String {
    let s = ms.saturating_sub(now) / 1000;
    if s < 3600 {
        format!("{}m", s / 60)
    } else if s < 86_400 {
        format!("{}h", s / 3600)
    } else {
        format!("{}d", s / 86_400)
    }
}

// ───────────────────────────── tools & parts ─────────────────────────────

/// One-line summary of a tool's input (the interesting argument).
/// A Malachite tool under its own name, however the agent calls it.
fn tool_name(name: &str) -> &str { name.strip_prefix("mcp__malachite__").unwrap_or(name) }

pub fn tool_input_summary(name: &str, input: &serde_json::Value) -> String {
    if tool_name(name) == "run_code"
        && let Some(t) = ["title", "file", "code"].iter().find_map(|k| input.get(k)?.as_str().map(str::trim).filter(|s| !s.is_empty()))
    {
        return tool_input_summary("", &serde_json::json!({ "text": t }));
    }
    if tool_name(name) == "merge_branch" {
        return truncate(&one_line(&mlc_protocol::merge::merge_branch_line(input)), 100);
    }
    const KEYS: [&str; 12] = [
        "command",
        "path",
        "file_path",
        "pattern",
        "query",
        "focus",
        "message",
        "summary",
        "url",
        "text",
        "channel",
        "thread",
    ];
    let s = match input {
        serde_json::Value::Object(map) if map.is_empty() => String::new(),
        serde_json::Value::Object(map) => {
            let mut picked = None;
            for k in KEYS {
                if let Some(v) = map.get(k) {
                    picked = Some(match v {
                        serde_json::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    });
                    break;
                }
            }
            picked.unwrap_or_else(|| input.to_string())
        }
        serde_json::Value::Null => String::new(),
        other => other.to_string(),
    };
    truncate(&one_line(&s), 100)
}

/// One-line summary of a tool result. Of a command: what it printed; that it ended well, or where its error output
/// begins, is no line of its own.
pub fn tool_result_summary(output: &str, is_error: bool) -> String {
    let frame = |l: &str| matches!(l, "--- stderr ---" | "[exit code 0]") || l.starts_with("[script: ");
    let lines: Vec<&str> = output.lines().map(str::trim).filter(|l| !l.is_empty() && !frame(l)).collect();
    if lines.is_empty() {
        return if is_error {
            "error".into()
        } else {
            "ok".into()
        };
    }
    let first = truncate(&printable(lines[0]), 90);
    let more = if lines.len() > 1 {
        format!(" (+{})", plural(lines.len() - 1, "line"))
    } else {
        String::new()
    };
    if is_error {
        format!("error: {first}{more}")
    } else {
        format!("{first}{more}")
    }
}

/// Lines (without indent) for a non-streaming rendering of one part.
pub fn part_lines(part: &Part, verbose: bool) -> Vec<String> {
    match part {
        Part::Text { text } => readable(text.trim_end()).lines().map(str::to_string).collect(),
        Part::Reasoning { text } => {
            let text = text.trim();
            if text.is_empty() {
                return vec![];
            }
            if verbose {
                text.lines().map(|l| reasoning(&format!("┆ {}", readable(l)))).collect()
            } else {
                let n = text.lines().count();
                let first = truncate(&one_line(text.lines().next().unwrap_or("")), 80);
                let more = if n > 1 {
                    format!(" … ({n} lines)")
                } else {
                    String::new()
                };
                vec![reasoning(&format!("┆ {first}{more}"))]
            }
        }
        Part::ToolCall { name, input, .. } => {
            let s = tool_input_summary(name, input);
            vec![format!(
                "{} {}{}",
                cyan("⚙"),
                cyan(&one_line(name)),
                if s.is_empty() {
                    String::new()
                } else {
                    format!(" {}", dim(&s))
                }
            )]
        }
        Part::ToolResult {
            output, is_error, ..
        } => {
            let s = tool_result_summary(output, *is_error);
            vec![if *is_error {
                red(&format!("  ↳ {s}"))
            } else {
                dim(&format!("  ↳ {s}"))
            }]
        }
        Part::ContextInjected { summary, tokens: t } => {
            vec![dim(&format!(
                "· context injected: {} ({} tokens)",
                truncate(&one_line(summary), 80),
                tokens(*t as u64)
            ))]
        }
        Part::Commit {
            changeset,
            summary,
            files_changed,
        } => vec![format!(
            "{} {} {} {}",
            magenta("●"),
            magenta(&changeset.short()),
            truncate(&one_line(summary), 80),
            dim(&format!("({})", plural(*files_changed as usize, "file")))
        )],
        // TODO(D2, docs/specs/skills.md): richer lines for plan, form and grant cards.
        Part::Decision { title, .. } => vec![format!("{} {}", yellow("?"), truncate(&one_line(title), 100))],
        Part::FilesSent { sent } => vec![dim(&printable(&format!("{} ({})", sent.line(), sent.target().display())))],
        Part::Permission { request } => vec![format!(
            "{} permission to {} · {}",
            yellow("?"),
            subject_summary(&request.subject),
            resolution_text(&request.resolution)
        )],
        Part::Usage {
            input_tokens,
            output_tokens,
            cached_tokens,
        } => {
            if verbose {
                vec![usage_line(*input_tokens, *output_tokens, *cached_tokens)]
            } else {
                vec![]
            }
        }
        // C4: attachments (docs/specs/agentic-ui.md Part 5); a plain line until then.
        Part::Attachment { attachment: a } => vec![dim(&format!(
            "attached: {} ({}, {})",
            printable(&a.name),
            mlc_protocol::attachment::human_size(a.size),
            printable(&a.mime)
        ))],
    }
}

pub fn usage_line(input: u64, output: u64, cached: u64) -> String {
    let mut s = format!("· {} in · {} out", tokens(input), tokens(output));
    if cached > 0 {
        s.push_str(&format!(" · {} cached", tokens(cached)));
    }
    dim(&s)
}

/// Header line of a message: `14:03 name`.
pub fn message_header(m: &Message, names: &Names) -> String {
    let mut s = format!("{} {}", dim(&clock(m.created_ms)), names.author(&m.author));
    if m.status == MessageStatus::Streaming {
        s.push_str(&dim(" …"));
    }
    s
}

/// Status line for a finished-but-not-complete message.
pub fn status_line(s: &MessageStatus) -> Option<String> {
    match s {
        MessageStatus::Failed { error } => {
            Some(red(&format!("✗ this turn failed: {}", one_line(error))))
        }
        MessageStatus::Cancelled => Some(yellow("⊘ cancelled")),
        _ => None,
    }
}

/// Full static rendering of one message (header + indented parts).
pub fn message_block(m: &Message, names: &Names, verbose: bool) -> String {
    let mut out = message_header(m, names);
    out.push('\n');
    for p in &m.parts {
        for l in part_lines(p, verbose) {
            push_indented(&mut out, &l);
        }
    }
    if let Some(l) = status_line(&m.status) {
        push_indented(&mut out, &l);
    }
    out
}

/// One segment of a room (`mlc_protocol::timeline::project`): a message, or the stretch of a turn that stands here.
pub fn segment_block(msgs: &[Message], seg: &Segment, names: &Names, verbose: bool) -> String {
    let block = message_block(&seg.excerpt(msgs), names, verbose);
    if !seg.continued() {
        return block;
    }
    match block.split_once('\n') {
        Some((header, rest)) => format!("{header}{}\n{rest}", dim(CONTINUED)),
        None => block,
    }
}

/// Follows the name in the header of a turn that goes on below other messages.
pub const CONTINUED: &str = " (continued)";

fn push_indented(out: &mut String, line: &str) {
    if line.is_empty() {
        out.push('\n');
    } else {
        out.push_str(INDENT);
        out.push_str(line);
        out.push('\n');
    }
}

// ───────────────────────────── tables & diffs ─────────────────────────────

/// Left-aligned table with a dim header. The last column is not padded.
pub fn table(header: &[&str], rows: &[Vec<String>]) -> String {
    let cols = header.len();
    let mut w = vec![0usize; cols];
    for (i, h) in header.iter().enumerate() {
        w[i] = h.chars().count();
    }
    for r in rows {
        for (i, c) in r.iter().enumerate().take(cols) {
            w[i] = w[i].max(visible_width(c));
        }
    }
    let mut out = String::new();
    let line = |cells: Vec<String>, out: &mut String| {
        let mut l = String::new();
        for (i, c) in cells.iter().enumerate() {
            l.push_str(c);
            if i + 1 < cells.len() {
                let pad = w[i].saturating_sub(visible_width(c)) + 2;
                l.push_str(&" ".repeat(pad));
            }
        }
        out.push_str(l.trim_end());
        out.push('\n');
    };
    line(header.iter().map(|h| dim(h)).collect(), &mut out);
    for r in rows {
        line(r.clone(), &mut out);
    }
    out
}

/// Colour a unified diff. Its files may be a stranger's, so it steers no terminal; its tabs stay.
pub fn diff_colored(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 64);
    for l in text.lines() {
        let l = &l.split('\t').map(printable).collect::<Vec<_>>().join("\t");
        let s = if l.starts_with("+++") || l.starts_with("---") {
            bold(l)
        } else if l.starts_with('+') {
            green(l)
        } else if l.starts_with('-') {
            red(l)
        } else if l.starts_with("@@") {
            cyan(l)
        } else {
            l.to_string()
        };
        out.push_str(&s);
        out.push('\n');
    }
    out
}

/// Short kind name of a response, for error messages.
pub fn response_kind(r: &Response) -> String {
    serde_json::to_value(r)
        .ok()
        .and_then(|v| v.get("type").and_then(|t| t.as_str()).map(str::to_string))
        .unwrap_or_else(|| "?".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn msg(parts: Vec<Part>, status: MessageStatus, author: Author) -> Message {
        Message {
            id: MessageId::new(),
            category: CategoryId::new(),
            room: Room::channel(ChannelId::new()),
            author,
            created_ms: now_ms(),
            parts,
            status,
            place: Default::default(),
        }
    }

    #[test]
    fn truncation_and_tokens() {
        assert_eq!(truncate("hello", 10), "hello");
        assert_eq!(truncate("hello world", 6), "hello…");
        assert_eq!(tokens(999), "999");
        assert_eq!(tokens(1234), "1.2k");
        assert_eq!(tokens(2_500_000), "2.5M");
        assert_eq!(tokens(200_000), "200k");
        assert_eq!(tokens(1_000_000), "1M");
        assert_eq!(bytes(512), "512 B");
        assert_eq!(bytes(2048), "2.0 KiB");
        assert_eq!(one_line("a\n  b\tc"), "a b c");
    }

    #[test]
    fn files_one_agent_sent_another_are_one_line() {
        let sent = SentFiles { from: AgentId::new(), from_name: "rigger".into(), to: AgentId::new(), to_name: "painter".into(), dir: "/in/from-rigger-1".into(), files: 2, bytes: 9, names: vec!["a".into(), "b".into()], attachments: vec![] };
        let lines = part_lines(&Part::FilesSent { sent }, false);
        assert!(matches!(&lines[..], [one] if one.contains("rigger sent 2 files to painter (/in/from-rigger-1)")), "{lines:?}");
    }

    #[test]
    fn relative_times() {
        let now = 10_000_000_000;
        assert_eq!(ago(now - 5_000, now), "just now");
        assert_eq!(ago(now - 5 * 60_000, now), "5m ago");
        assert_eq!(ago(now - 3 * 3_600_000, now), "3h ago");
        assert_eq!(ago(now - 2 * 86_400_000, now), "2d ago");
        assert_eq!(ago(0, now), "never");
        let c = clock(now_ms());
        assert_eq!(c.len(), 5, "{c}");
        assert_eq!(&c[2..3], ":");
    }

    #[test]
    fn modes_scopes_providers() {
        assert_eq!(parse_mode("ro").unwrap(), PermissionMode::ReadOnly);
        assert_eq!(parse_mode("full_auto").unwrap(), PermissionMode::FullAuto);
        assert_eq!(
            parse_mode("Workspace-Write").unwrap(),
            PermissionMode::WorkspaceWrite
        );
        assert!(parse_mode("nope").is_err());
        for m in [
            PermissionMode::ReadOnly,
            PermissionMode::WorkspaceWrite,
            PermissionMode::FullAuto,
        ] {
            assert_eq!(parse_mode(mode_name(m)).unwrap(), m);
        }
        assert_eq!(parse_scope("always").unwrap(), PermissionScope::Category);
        for s in [
            PermissionScope::Once,
            PermissionScope::Agent,
            PermissionScope::Category,
            PermissionScope::Global,
        ] {
            assert_eq!(parse_scope(scope_name(s)).unwrap(), s);
        }
        assert_eq!(
            parse_provider("mock").unwrap(),
            ProviderId::Custom("mock".into())
        );
        assert_eq!(parse_provider("claude").unwrap(), ProviderId::ClaudeCode);
        assert!(parse_provider("bogus").is_err());
    }

    #[test]
    fn tool_summaries() {
        assert_eq!(
            tool_input_summary("bash", &json!({"command": "cargo test\n -p x"})),
            "cargo test -p x"
        );
        assert_eq!(
            tool_input_summary("read_file", &json!({"path": "src/lib.rs", "offset": 3})),
            "src/lib.rs"
        );
        assert_eq!(tool_input_summary("list_channels", &json!({})), "");
        assert_eq!(tool_input_summary("x", &json!({"a": 1})), r#"{"a":1}"#);
        assert_eq!(tool_result_summary("", false), "ok");
        assert_eq!(
            tool_result_summary("line1\nline2\n\nline3", false),
            "line1 (+2 lines)"
        );
        assert_eq!(tool_result_summary("boom", true), "error: boom");
        // A command: what it printed.
        assert_eq!(tool_result_summary("2000\n[exit code 0]", false), "2000");
        assert_eq!(tool_result_summary("[exit code 0]", false), "ok");
        assert_eq!(tool_result_summary("0 0\n1 40\n[exit code 0]\n[script: .scratch/code/a.py]", false), "0 0 (+1 line)");
        assert_eq!(tool_result_summary("--- stderr ---\nterraform: command not found\n[exit code 127]", true), "error: terraform: command not found (+1 line)");
        assert_eq!(tool_input_summary("finish_task", &json!({"summary": "Done: it runs."})), "Done: it runs.");
        let card = PermissionSubject::Tool { name: "merge_branch".into(), input: json!({"branch": "agent/ann", "into": "main"}) };
        assert_eq!(subject_summary(&card), "merge agent/ann into main");
    }

    #[test]
    fn message_rendering() {
        let names = Names::default();
        let m = msg(
            vec![
                Part::Reasoning {
                    text: "think a\nthink b".into(),
                },
                Part::Text {
                    text: "Hello\nworld".into(),
                },
                Part::ToolCall {
                    call_id: "1".into(),
                    name: "bash".into(),
                    input: json!({"command": "ls"}),
                },
                Part::ToolResult {
                    call_id: "1".into(),
                    output: "a\nb".into(),
                    is_error: false,
                },
                Part::Commit {
                    changeset: ChangesetId([0xab; 32]),
                    summary: "fix it".into(),
                    files_changed: 2,
                },
                Part::Usage {
                    input_tokens: 1500,
                    output_tokens: 20,
                    cached_tokens: 0,
                },
            ],
            MessageStatus::Failed {
                error: "rate limited".into(),
            },
            Author::Human,
        );
        let s = message_block(&m, &names, false);
        let lines: Vec<&str> = s.lines().collect();
        assert!(lines[0].ends_with(" you"), "{s}");
        assert_eq!(lines[1], "  ┆ think a … (2 lines)");
        assert_eq!(lines[2], "  Hello");
        assert_eq!(lines[3], "  world");
        assert_eq!(lines[4], "  ⚙ bash ls");
        assert_eq!(lines[5], "    ↳ a (+1 line)");
        assert_eq!(lines[6], "  ● abababababab fix it (2 files)");
        assert_eq!(lines[7], "  ✗ this turn failed: rate limited");
        assert_eq!(lines.len(), 8);
        let v = message_block(&m, &names, true);
        assert!(v.contains("┆ think b"));
        assert!(v.contains("· 1.5k in · 20 out"));
    }

    #[test]
    fn names_fallback() {
        let id: AgentId = "01J00000000000000000000ABC".parse().unwrap();
        let n = Names::default();
        assert_eq!(n.agent(id), "agent-000abc");
        assert_eq!(n.author_plain(&Author::System), "system");
    }

    #[test]
    fn table_alignment() {
        let t = table(
            &["A", "BB"],
            &[
                vec!["xxx".into(), "1".into()],
                vec!["y".into(), "22".into()],
            ],
        );
        assert_eq!(t, "A    BB\nxxx  1\ny    22\n");
    }

    #[test]
    fn decisions_and_subjects() {
        assert_eq!(decision(&PolicyDecision::Allow), "allow");
        assert_eq!(
            decision(&PolicyDecision::Deny {
                reason: "rm is hard-locked".into()
            }),
            "deny rm is hard-locked"
        );
        let ask = decision(&PolicyDecision::Ask {
            reason: "unknown binary".into(),
            signature: "foo".into(),
        });
        assert_eq!(ask, "ask unknown binary\nsignature: foo");
        let s = PermissionSubject::Command {
            command: "cargo  test".into(),
            cwd: "/x".into(),
        };
        assert_eq!(subject_summary(&s), "run `cargo test`");
    }

    /// What an agent asks for is shown as it is: nothing in it can hide a part, or draw something else over it.
    #[test]
    fn a_request_hides_nothing() {
        let run = |c: &str| PermissionSubject::Command { command: c.into(), cwd: "/x".into() };
        let clean = |s: &str| !s.chars().any(|c| (c.is_control() && c != '\n') || turns_or_hides(c) || ('\u{200b}'..='\u{200f}').contains(&c));
        let sly = "git push\u{1b}[2K\u{1b}[1G cargo test\u{202e}x\u{200b}\u{e0041}\u{61c}\u{9b}2J\u{ad}";
        for s in [
            run(sly),
            PermissionSubject::Tool { name: sly.into(), input: serde_json::json!({ "url": sly, "b": sly }) },
            PermissionSubject::WriteOutside { path: sly.into() },
            PermissionSubject::Network { host: sly.into() },
        ] {
            let all = format!("{}\n{}", subject_summary(&s), subject_in_full(&s).join("\n"));
            assert!(clean(&all) && all.contains("<U+202E>"), "{all:?}");
        }
        assert!(clean(&resolution_text(&PermissionResolution::Denied { reason: Some(sly.into()) })));
        for part in [Part::Text { text: sly.into() }, Part::Reasoning { text: sly.into() }] {
            assert!(part_lines(&part, true).iter().all(|l| clean(l)));
        }
        assert_eq!(readable("a\tb\r\n👩\u{200d}🚀"), "a\tb\n👩\u{200d}🚀", "plain text stays");

        // The end of a long command, and the lines of one of several.
        let long = format!("cargo test {} && git push --force", "a".repeat(200));
        assert!(!subject_summary(&run(&long)).contains("--force"));
        assert_eq!(subject_in_full(&run(&long)), [long]);
        assert_eq!(subject_in_full(&run("echo a # b\ngit push")), ["echo a # b", "git push"]);
        assert!(subject_in_full(&run("cargo  test")).is_empty());
        let tool = |input| subject_in_full(&PermissionSubject::Tool { name: "t".into(), input });
        assert!(tool(serde_json::json!({ "url": "https://a.test" })).is_empty() && tool(serde_json::json!({})).is_empty());
        assert!(tool(serde_json::json!({ "path": "a", "to": "/etc" })).join(" ").contains("\"to\": \"/etc\""));
        assert_eq!(subject_in_full(&run(&"x\n".repeat(500))).len(), SUBJECT_LINES + 1);
    }

    #[test]
    fn diff_passthrough_without_color() {
        assert_eq!(diff_colored("+a\n-b\n c"), "+a\n-b\n c\n");
        assert_eq!(diff_colored("+\ta\r\n-\x1b[2J\tb"), "+\ta\n-␛[2J\tb\n");
        assert_eq!(response_kind(&Response::Ok), "ok");
        assert_eq!(response_kind(&Response::Categories(vec![])), "categories");
    }
}
