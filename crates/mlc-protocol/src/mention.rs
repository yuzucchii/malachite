//! Mentions (docs/specs/agentic-ui.md, Part 3).
//!
//! * [`parse`] finds `@name` tokens in a message and returns the body an agent
//!   sees, with the tokens taken out. Pure; mlcd runs it when a message is
//!   posted, the composer runs it for highlighting.
//! * [`handle`] is how a typed name matches an agent: agents keep the names they
//!   have today (any non-empty text); `@Fix Flaky` can't be typed, so names are
//!   compared by handle (`fix-flaky`), case-insensitively.
//! * An agent receives a [`Delivery`]: the body plus a structured [`MentionedBy`].
//! * Posting answers a [`PostResult`] with one [`MentionOutcome`] per mentioned
//!   name. The message is always kept, whatever the outcomes.
//!
//! ## Token rules
//! * `@` starts a mention at the start of the text or after a character that is
//!   not a letter, digit, `_ . - @ / \`. So `bob@example.com`, `x.com/@user`
//!   and `\@name` are not mentions.
//! * The name is the longest run of letters, digits, `_`, `-`, `.`, minus
//!   trailing dots (`thanks @bob.` mentions `bob`). It must start with a letter,
//!   digit or `_`, and must not be followed by `@`.
//! * Nothing inside inline code (`` `…` ``) or fenced code blocks (```` ``` ```` /
//!   `~~~`) is a mention.
//!
//! ## Body rules
//! * The leading address block (`@a, @b: …`) and a trailing one (`… @a @b`) are
//!   removed with their separators (whitespace, `,`, `:`).
//! * A mention inside the sentence keeps its name without `@`
//!   (`ask @bob to review` → `ask bob to review`), so the sentence still reads.
//! * The result is trimmed.

use crate::attachment::Attachment;
use crate::ids::{AgentId, MemoryId, MessageId};
use crate::lifecycle::Lifecycle;
use crate::model::{AgentInfo, AgentState, Author, Message, Room};
use crate::routing::RouteOutcome;
use serde::{Deserialize, Serialize};
use std::ops::Range;

/// One `@name` token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mention {
    /// The name as typed, without `@`.
    pub name: String,
    /// Byte range of the token in the original text, `@` included.
    pub span: Range<usize>,
}

/// Result of [`parse`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parsed {
    /// Every mention token, in order (repeats included).
    pub mentions: Vec<Mention>,
    /// The text with the mention tokens taken out (see the module docs).
    pub body: String,
}

impl Parsed {
    /// Mentioned names, first occurrence of each [`handle`] only, in order.
    pub fn names(&self) -> Vec<&str> {
        let mut seen = std::collections::HashSet::new();
        self.mentions.iter().filter(|m| seen.insert(handle(&m.name))).map(|m| m.name.as_str()).collect()
    }
}

/// Normalized form a name is matched by: lowercase, surrounding whitespace and
/// a leading `@` dropped, every run of characters a mention can't contain
/// (whitespace, `'`, `:`, `(`, …) → `-`, and no `-` or `.` at either end. So
/// `@` + the handle of any name is a token [`find`] reads back as that handle
/// (`Ivy's helper` → `ivy-s-helper`, `Review: auth (CI)` → `review-auth-ci`).
/// Empty when nothing mentionable is left.
pub fn handle(name: &str) -> String {
    let name = name.trim();
    let name = name.strip_prefix('@').unwrap_or(name).to_lowercase();
    let mut out = String::with_capacity(name.len());
    let mut gap = false;
    for c in name.chars() {
        if is_name_char(c) && c != '-' {
            if gap && !out.is_empty() {
                out.push('-');
            }
            gap = false;
            out.push(c);
        } else {
            gap = true;
        }
    }
    // A token starts with a letter, digit or `_`, and `find` drops trailing dots.
    out.trim_matches(['-', '.']).to_string()
}

/// True if `name` (an agent's name) is `@`-mentioned by `token` (a typed name).
pub fn matches(name: &str, token: &str) -> bool { handle(name) == handle(token) }

fn is_name_char(c: char) -> bool { c.is_alphanumeric() || matches!(c, '_' | '-' | '.') }

/// Byte ranges of inline code spans and fenced code blocks.
fn code_ranges(text: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let b = text.as_bytes();
    let mut i = 0;
    let mut line_start = true;
    while i < b.len() {
        let c = b[i];
        // Fenced block: ``` or ~~~ (after optional indentation) at a line start.
        if line_start {
            let indent = b[i..].iter().take_while(|&&x| x == b' ').count();
            let j = i + indent;
            if indent <= 3 && j < b.len() && (b[j] == b'`' || b[j] == b'~') {
                let fence = b[j];
                let n = b[j..].iter().take_while(|&&x| x == fence).count();
                if n >= 3 {
                    // Closing fence: a line starting (after ≤3 spaces) with ≥ n fence chars.
                    let mut k = text[j..].find('\n').map(|p| j + p + 1).unwrap_or(b.len());
                    let end = loop {
                        if k >= b.len() {
                            break b.len();
                        }
                        let ind = b[k..].iter().take_while(|&&x| x == b' ').count();
                        let m = b[k + ind..].iter().take_while(|&&x| x == fence).count();
                        let eol = text[k..].find('\n').map(|p| k + p + 1).unwrap_or(b.len());
                        if ind <= 3 && m >= n {
                            break eol;
                        }
                        k = eol;
                    };
                    out.push(i..end);
                    i = end;
                    line_start = true;
                    continue;
                }
            }
        }
        if c == b'`' {
            let n = b[i..].iter().take_while(|&&x| x == b'`').count();
            // Find a closing run of exactly n backticks.
            let mut k = i + n;
            let mut close = None;
            while k < b.len() {
                if b[k] == b'`' {
                    let m = b[k..].iter().take_while(|&&x| x == b'`').count();
                    if m == n {
                        close = Some(k + m);
                        break;
                    }
                    k += m;
                } else {
                    k += 1;
                }
            }
            match close {
                Some(end) => {
                    out.push(i..end);
                    line_start = text[i..end].ends_with('\n');
                    i = end;
                }
                None => {
                    i += n;
                    line_start = false;
                }
            }
            continue;
        }
        line_start = c == b'\n';
        i += 1;
    }
    out
}

/// Every mention token of `text` (see the module docs for the rules).
pub fn find(text: &str) -> Vec<Mention> {
    let code = code_ranges(text);
    let in_code = |p: usize| code.iter().any(|r| r.contains(&p));
    let mut out = Vec::new();
    let mut prev: Option<char> = None;
    for (i, c) in text.char_indices() {
        let p = prev;
        prev = Some(c);
        if c != '@' || in_code(i) {
            continue;
        }
        if p.is_some_and(|p| p.is_alphanumeric() || matches!(p, '_' | '.' | '-' | '@' | '/' | '\\')) {
            continue;
        }
        let rest = &text[i + 1..];
        let len: usize = rest.chars().take_while(|&c| is_name_char(c)).map(char::len_utf8).sum();
        let raw = &rest[..len];
        if rest[len..].starts_with('@') {
            continue;
        }
        let name = raw.trim_end_matches('.');
        if !name.chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_') {
            continue;
        }
        out.push(Mention { name: name.to_string(), span: i..i + 1 + name.len() });
    }
    out
}

fn is_sep(c: char) -> bool { c.is_whitespace() || c == ',' || c == ':' }

/// Find the mentions of `text` and build the body an agent sees.
pub fn parse(text: &str) -> Parsed {
    let mentions = find(text);
    // Leading address block.
    let mut lead_end = 0;
    let mut lead = 0; // number of leading mentions
    loop {
        let pos = lead_end + text[lead_end..].len() - text[lead_end..].trim_start_matches(is_sep).len();
        match mentions.get(lead) {
            Some(m) if m.span.start == pos => {
                lead_end = m.span.end;
                lead += 1;
            }
            _ => {
                if lead > 0 {
                    lead_end = pos;
                }
                break;
            }
        }
    }
    // Trailing address block.
    let mut trail_start = text.len();
    let mut trail = mentions.len(); // index of the first trailing mention
    loop {
        let pos = text[..trail_start].trim_end_matches(is_sep).len();
        match trail.checked_sub(1).and_then(|k| mentions.get(k)) {
            Some(m) if trail > lead && m.span.end == pos && pos > lead_end => {
                trail_start = m.span.start;
                trail -= 1;
            }
            _ => {
                if trail < mentions.len() {
                    trail_start = pos.max(lead_end);
                }
                break;
            }
        }
    }
    let mut body = String::new();
    let mut at = lead_end;
    for m in &mentions[lead..trail] {
        body.push_str(&text[at..m.span.start]);
        body.push_str(&m.name);
        at = m.span.end;
    }
    body.push_str(&text[at..trail_start.max(at)]);
    Parsed { body: body.trim().to_string(), mentions }
}

// ───────────────────────────── delivery contract ─────────────────────────────

/// An agent named in a message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MentionedAgent {
    pub id: AgentId,
    pub name: String,
}

/// Why an agent received a message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum MentionRole {
    /// It was `@`-mentioned: it does the work.
    Addressed,
    /// `@chordinator` mentioned together with workers: the workers already have
    /// the message (they execute); the Chordinator coordinates and must not
    /// dispatch it to them again.
    Coordinator,
    /// No agent was named; the routing rule (`routing.toml`) sent it here.
    Routed,
    /// Another agent (usually the Chordinator) handed it over.
    Delegated { by: AgentId },
}

/// The structured "mentioned_by" field an agent receives with a message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MentionedBy {
    /// Who wrote the message.
    pub author: Author,
    /// The original message (in `room`).
    pub message: MessageId,
    pub room: Room,
    /// Every agent the message mentioned, the receiver included.
    #[serde(default)]
    pub mentioned: Vec<MentionedAgent>,
    pub role: MentionRole,
    /// Memory records the sender points at (the Chordinator passes the decisions
    /// it found with `memory_search`; `memory_get` reads them).
    #[serde(default)]
    pub memory: Vec<MemoryId>,
}

/// What lands in an agent's inbox.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Delivery {
    /// The message body with mention tokens taken out ([`parse`]).
    pub text: String,
    pub mentioned_by: MentionedBy,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
}

/// What happened to one mentioned name.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum MentionOutcome {
    /// Delivered to the agent's inbox.
    Routed { agent: AgentId, name: String },
    /// The agent is offline (or in error): not delivered. The UI offers "Bring
    /// online", i.e. `Request::AgentOn { agent, deliver: Some(message) }`.
    Offline { agent: AgentId, name: String, lifecycle: Lifecycle },
    /// No agent of this project has that name. Shown inline; the message stays.
    Unknown { name: String, error: String },
}

/// Answer to `Request::PostMessage`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PostResult {
    /// The posted message (always kept).
    pub message: Message,
    /// One entry per mentioned name ([`Parsed::names`] order).
    #[serde(default)]
    pub mentions: Vec<MentionOutcome>,
    /// What the routing rule did (`Addressed` when the message named an agent).
    pub route: RouteOutcome,
}

impl PostResult {
    /// Did at least one agent get it?
    pub fn reached(&self) -> bool {
        self.mentions.iter().any(|m| matches!(m, MentionOutcome::Routed { .. }))
            || matches!(self.route, RouteOutcome::DefaultAgent { .. } | RouteOutcome::Chordinator { .. })
    }
}

/// Why `agent` did not get a message, with the command that changes it.
pub fn not_reached(agent: &AgentInfo) -> String {
    let (name, at) = (&agent.spec.name, format!("@{}", handle(&agent.spec.name)));
    // `/agent on` is refused for an agent that was let go: point at what works.
    if agent.meta.fired.is_some() {
        return format!("{name} was let go and did not get this message. Take it back with Rehire, or `mlc agent rehire {at}`.");
    }
    let on = format!("`/agent on {at}`, or `mlc agent on {at}` in a terminal");
    match &agent.state {
        AgentState::Failed { error } => format!("{name} stopped on an error ({error}) and did not get this message. Retry with {on}."),
        _ => format!("{name} is offline and did not get this message. Bring it online with {on}."),
    }
}

// ───────────────────────────── autocomplete ─────────────────────────────

/// `@` autocomplete over `Request::AgentStatus` rows (C2): the agents whose
/// handle starts with `typed` (any agent when it is empty; a leading `@` is
/// ignored), then those that merely contain it. Online agents (busy or idle)
/// come first, then error, then offline; by handle within. `@chordinator` is
/// always listed (first among the online ones) whatever was typed, because it
/// is mentionable everywhere.
pub fn suggest<'a>(agents: &'a [crate::lifecycle::AgentStatusEntry], typed: &str) -> Vec<&'a crate::lifecycle::AgentStatusEntry> {
    let typed = handle(typed);
    let rank = |e: &crate::lifecycle::AgentStatusEntry| {
        let h = handle(&e.agent.spec.name);
        let builtin = e.builtin || matches(&e.agent.spec.name, crate::lifecycle::CHORDINATOR);
        let fit = if h.starts_with(&typed) {
            0
        } else if h.contains(&typed) {
            1
        } else if builtin {
            2
        } else {
            return None;
        };
        let online = if e.lifecycle.is_online() { 0 } else if e.lifecycle == Lifecycle::Error { 1 } else { 2 };
        Some((fit, online, !builtin, h))
    };
    let mut out: Vec<_> = agents.iter().filter_map(|e| rank(e).map(|r| (r, e))).collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out.into_iter().map(|(_, e)| e).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(t: &str) -> Vec<String> { find(t).into_iter().map(|m| m.name).collect() }

    #[test]
    fn suggest_lists_online_first_and_always_the_chordinator() {
        use crate::lifecycle::AgentStatusEntry;
        use crate::model::{AgentInfo, AgentSpec, AgentState, PermissionMode};
        let entry = |name: &str, state: AgentState| {
            let lifecycle = state.lifecycle();
            AgentStatusEntry {
                agent: AgentInfo {
                    id: AgentId::new(),
                    category: crate::ids::CategoryId::new(),
                    room: Room::channel(crate::ids::ChannelId::new()),
                    spec: AgentSpec {
                        name: name.into(),
                        provider: crate::model::ProviderId::Custom("mock".into()),
                        model: "m".into(),
                        system_prompt: None,
                        permission_mode: PermissionMode::ReadOnly,
                        reasoning_effort: None,
                        tuning: Default::default(),
                    },
                    state,
                    branch: String::new(),
                    workdir: Default::default(),
                    input_tokens: 0,
                    output_tokens: 0,
                    created_ms: 0,
                    meta: Default::default(),
                },
                lifecycle,
                current_task: None,
                last_active_ms: 0,
                resident: false,
                builtin: name == "chordinator",
            }
        };
        let rows = vec![
            entry("alice", AgentState::Stopped),
            entry("bob", AgentState::Idle),
            entry("Builder Bot", AgentState::Thinking),
            entry("chordinator", AgentState::Idle),
            entry("carol", AgentState::Failed { error: "x".into() }),
        ];
        let got = |typed: &str| suggest(&rows, typed).iter().map(|e| handle(&e.agent.spec.name)).collect::<Vec<_>>();
        assert_eq!(got(""), ["chordinator", "bob", "builder-bot", "carol", "alice"]);
        assert_eq!(got("@b"), ["bob", "builder-bot", "chordinator"]);
        assert_eq!(got("bot"), ["builder-bot", "chordinator"]);
        assert_eq!(got("zzz"), ["chordinator"]);
        assert_eq!(got("CHORD"), ["chordinator"]);
    }

    #[test]
    fn finds_plain_mentions() {
        assert_eq!(names("@alice fix it"), ["alice"]);
        assert_eq!(names("hey @alice and @bob-2, please"), ["alice", "bob-2"]);
        assert_eq!(names("(@alice)"), ["alice"]);
        assert_eq!(names("thanks @bob."), ["bob"]);
        assert_eq!(names("@my.agent: go"), ["my.agent"]);
        assert_eq!(names("@chordinator who is on what?"), ["chordinator"]);
        assert_eq!(names("@Ünïcode hi"), ["Ünïcode"]);
        let m = &find("x @alice y")[0];
        assert_eq!(m.span, 2..8);
    }

    #[test]
    fn emails_urls_and_escapes_are_not_mentions() {
        assert!(names("mail bob@example.com now").is_empty());
        assert!(names("see https://x.com/@user").is_empty());
        assert!(names(r"literal \@alice").is_empty());
        assert!(names("@alice@example.com").is_empty());
        assert!(names("@ alone").is_empty());
        assert!(names("@-dash @.dot").is_empty());
        assert!(names("@@double").is_empty());
    }

    #[test]
    fn code_is_not_mentions() {
        assert!(names("run `@alice` literally").is_empty());
        assert!(names("``a ` @alice``").is_empty());
        assert!(names("```\n@alice\n```").is_empty());
        assert!(names("~~~rust\nlet x = @alice;\n~~~\n").is_empty());
        assert_eq!(names("```\n@alice\n```\n@bob after"), ["bob"]);
        // Unclosed backtick is literal: the mention counts.
        assert_eq!(names("a ` @alice"), ["alice"]);
        // Unclosed fence runs to the end.
        assert!(names("```\n@alice").is_empty());
        // Decorator inside a fenced block, mention outside.
        assert_eq!(names("@bob look:\n```py\n@decorator\ndef f(): pass\n```"), ["bob"]);
    }

    #[test]
    fn body_drops_address_blocks_and_keeps_inner_names() {
        assert_eq!(parse("@alice fix the test").body, "fix the test");
        assert_eq!(parse("@alice, @bob: fix the test").body, "fix the test");
        assert_eq!(parse("fix the test @alice").body, "fix the test");
        assert_eq!(parse("fix the test @alice @bob").body, "fix the test");
        assert_eq!(parse("@alice ask @bob to review").body, "ask bob to review");
        assert_eq!(parse("ask @bob to review, thanks @carol.").body, "ask bob to review, thanks carol.");
        assert_eq!(parse("@alice").body, "");
        assert_eq!(parse("@alice @bob").body, "");
        assert_eq!(parse("no mentions here").body, "no mentions here");
        assert_eq!(parse("  @alice   multi\nline\n@bob").body, "multi\nline");
        assert_eq!(parse("`@x` stays @alice").body, "`@x` stays");
    }

    #[test]
    fn names_are_unique_by_handle() {
        let p = parse("@Alice @alice @bob hi @ALICE");
        assert_eq!(p.mentions.len(), 4);
        assert_eq!(p.names(), ["Alice", "bob"]);
    }

    #[test]
    fn handles_match_names_as_agents_are_named_today() {
        assert_eq!(handle("Fix Flaky  Test"), "fix-flaky-test");
        assert_eq!(handle("@Planner"), "planner");
        assert_eq!(handle("Ivy's helper"), "ivy-s-helper");
        assert_eq!(handle("Review: auth (CI)"), "review-auth-ci");
        assert_eq!(handle("v2.1 bot."), "v2.1-bot");
        assert_eq!(handle("...!!!"), "");
        assert!(matches("Ivy's helper", "ivy-s-helper"));
        assert!(!matches("Ivy's helper", "ivy"));
        assert!(matches("Fix flaky test", "fix-flaky-test"));
        assert!(matches("chordinator", "Chordinator"));
        assert!(!matches("planner", "plan"));
    }

    /// `@` + a handle is read back as exactly that handle, whatever the name
    /// (what `@` autocomplete inserts must reach the agent it listed).
    #[test]
    fn every_handle_parses_back_as_itself() {
        let names = [
            "Ivy's helper", "Review: auth (CI)", "fix--flaky", ".hidden", "-dash-", "foo.-.", "a@b", "日本 語", "İstanbul",
            "x/y\\z", "`tick`", "émile.", "_under", "R2-D2", "a.b.c", "tab\there", "ok!", "(paren)", "end@",
        ];
        for name in names {
            let h = handle(name);
            assert!(!h.is_empty(), "{name:?}");
            let text = format!("hi @{h} please");
            let found = find(&text);
            assert_eq!(found.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), [h.as_str()], "{name:?} -> {h:?}");
            assert!(matches(name, &found[0].name), "{name:?}");
            assert_eq!(handle(&h), h, "handles are fixed points");
        }
    }

    #[test]
    fn delivery_roundtrips() {
        let d = Delivery {
            text: "fix it".into(),
            mentioned_by: MentionedBy {
                author: Author::Human,
                message: MessageId::new(),
                room: Room::channel(crate::ids::ChannelId::new()),
                mentioned: vec![MentionedAgent { id: AgentId::new(), name: "alice".into() }],
                role: MentionRole::Delegated { by: AgentId::new() },
                memory: vec![MemoryId::new()],
            },
            attachments: vec![],
        };
        let j = serde_json::to_string(&d).unwrap();
        assert_eq!(serde_json::from_str::<Delivery>(&j).unwrap(), d);
    }
}
