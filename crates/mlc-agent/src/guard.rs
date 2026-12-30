//! Guardrails of one agent turn (docs/specs/providers.md §7). **Owner: package GR3 (`guard`).**
//!
//! The chat loop asks this module before it does anything an agent could get wrong: which tools to offer, whether a
//! call may run (and in what shape), how long a result may be, and whether the agent is going in circles. What is
//! allowed depends on the preset in [`EffectiveTuning::preset`]; the core capabilities ([`CORE_TOOLS`]: version
//! control, spawning agents, finishing a task, rooms, memory) are offered in every preset. The policy engine's
//! hard locks sit below all of this and never change.
//!
//! Basic stays out of the way: it keeps counters (and which files were read, which is state rather than policy, so
//! that a preset change in mid-session does not forget it) but never refuses, rewrites, repairs or nudges.

use crate::env::ReplyState;
use mlc_protocol::skills::hold;
use mlc_protocol::{AgentStats, EffectiveTuning, GuardrailPreset, ToolDef};
use serde_json::{Map, Value};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};

/// Tools every agent keeps whatever its preset (docs/specs/providers.md §7.1).
pub const CORE_TOOLS: &[&str] = &[
    "vcs_status", "vcs_diff", "commit",
    "merge_branch", "merge_conflicts", "show_version", "resolve_conflict", "finish_merge",
    "finish_task",
    "spawn_agent", "ask_child", "list_children", "fire_child",
    "run_workflow", "steer_workflow", "workflow_status", "cancel_workflow",
    "list_channels", "read_channel", "post_message", "send_files",
    "memory_search", "memory_get", "memory_write",
    // skills, plans and questions, media out: they only talk to the owner and the chat (docs/specs/skills.md)
    "skill_install", "skill_list", "skill_load", "skill_run", "submit_plan", "ask_user", "send_media", "convert_media",
    "remove_background",
];

const EXPLORE_TOOLS: &[&str] = &["read_file", "list_dir", "grep", "search_symbols", "outline", "repo_map", "code_diagnostics", "code_definition", "code_references", "code_hover"];
const EDIT_TOOLS: &[&str] = &["edit_file", "write_file", "delete_file"];
const RUN_TOOLS: &[&str] = &["bash", "run_code", "stop_process"];
const WEB_TOOLS: &[&str] = &["web_search", "web_fetch"];

/// A `write_file` above this is refused for guided presets: small models that rewrite a whole big file lose parts of it.
const MAX_WRITE_BYTES: usize = 400 * 1024;
/// Moderate makes way for a waiting message after this many model steps, and runs at most this many per turn, whatever
/// the configured defaults.
const MODERATE_STEPS: (u32, u32) = (32, 256);
/// The same call this many times in a row is refused (the third time).
const LOOP_IN_A_ROW: usize = 3;
/// The same call this many times in one turn is refused and counted as a loop.
const LOOP_IN_TURN: u32 = 5;
/// Raw arguments longer than this are not repaired (a repair allocates a copy).
const MAX_REPAIR_BYTES: usize = 2 * 1024 * 1024;
/// Bounds of what the state remembers, so a long session cannot grow it without end.
const MAX_REMEMBERED_PATHS: usize = 4096;
const MAX_REMEMBERED_CALLS: usize = 1024;
/// This many held or denied results in a row end the turn (docs/specs/skills.md section 7.4: the first request and
/// `STOP_AFTER_REPEATS` repeats).
const STOP_AFTER_BLOCKED: u32 = hold::STOP_AFTER_REPEATS + 1;
/// Files `send_media` / `convert_media` / `remove_background` may put into the chat in one turn.
const MAX_MEDIA_PER_TURN: u32 = mlc_protocol::media::MAX_ITEMS_PER_REPLY as u32;

fn guided(eff: &EffectiveTuning) -> bool { eff.preset != GuardrailPreset::Basic }

/// What the guard keeps between calls of one agent (reset per turn where it says so).
#[derive(Default)]
pub(crate) struct GuardState {
    pub tool_calls: u32,
    pub tool_errors: u32,
    pub loops: u32,
    /// The call `before_call` just looked at, for the matching `after_call` (taken there).
    pending: Option<Pending>,
    /// This turn's calls in order (hashes of tool name and arguments), for "the same call three times in a row".
    history: Vec<u64>,
    /// This turn: how often each call was made / failed.
    made: HashMap<u64, u32>,
    failed: HashMap<u64, u32>,
    /// This session: files the agent has read or written (normalized paths), and files `write_file` was already
    /// warned about. Kept across turns because the agent still remembers what it read.
    known: HashSet<String>,
    warned: HashSet<String>,
    /// The agent's working copy, when the chat loop told the guard: lets it see whether a `write_file` target exists.
    pub workdir: Option<std::path::PathBuf>,
    /// Held or denied results in a row this turn (any preset). At [`STOP_AFTER_BLOCKED`] the turn ends "waiting for you".
    blocked_streak: u32,
    /// This turn: calls (by hash) whose result was held or denied, so the same call again counts as a retry.
    blocked_sigs: HashSet<u64>,
    /// Skills whose `skill_load` asked for a plan and none was submitted yet: `skill_run` on them is refused here, the
    /// plan comes first. Kept across turns (the plan may be answered in the next one), bounded.
    awaiting_plan: HashSet<String>,
    /// Files put into the chat by media tools this turn.
    media_sent: u32,
}

struct Pending {
    tool: String,
    sig: u64,
    path: Option<String>,
    /// The guard refused it: nothing ran, so the result says nothing about the file or about failures.
    denied: bool,
}

impl GuardState {
    /// A new turn starts: per-turn counters reset.
    pub fn begin_turn(&mut self) {
        self.tool_calls = 0;
        self.tool_errors = 0;
        self.loops = 0;
        self.pending = None;
        self.history.clear();
        self.made.clear();
        self.failed.clear();
        self.blocked_streak = 0;
        self.blocked_sigs.clear();
        self.media_sent = 0;
    }

    fn knows(&self, key: &str) -> bool { self.known.contains(key) || self.known.iter().any(|k| same_file(k, key)) }

    fn learn(&mut self, key: String) {
        if self.known.len() >= MAX_REMEMBERED_PATHS {
            self.known.clear();
        }
        self.known.insert(key);
    }

    fn forget(&mut self, key: &str) {
        self.known.retain(|k| k != key && !same_file(k, key));
    }

    /// The files this agent changed or saw are different now, so repeating a call may give a different answer.
    fn state_changed(&mut self) {
        self.history.clear();
        self.made.clear();
    }
}

/// What to do with a tool call.
pub(crate) enum Verdict {
    Allow,
    /// Run it with these (repaired or tightened) arguments instead.
    Rewrite(Value),
    /// Do not run it; the text is the tool result the model sees (say what to do instead).
    Deny(String),
}

/// The tools offered this turn: `defs` filtered for the preset (core tools always stay), then for what the model can
/// do (docs/specs/capabilities.md §8): no Malachite tool whose capability the model has natively (`web_search` /
/// `web_fetch` next to its own search), and no tools at all for a model that cannot call them. Unknown capabilities
/// ([`EffectiveTuning::capabilities`] `None`) filter nothing.
///
/// Only tools the harness knows and the preset does not want are dropped. A name that is not in
/// [`crate::tools::ALL_TOOLS`] (the Chordinator's tools, anything added later) is never filtered by the preset: the
/// subset is about taking noise away from small models, and silently removing a capability nobody listed here would
/// break agents in ways that are hard to see.
pub(crate) fn tools_for(eff: &EffectiveTuning, defs: Vec<ToolDef>) -> Vec<ToolDef> {
    let defs = if guided(eff) { preset_subset(eff, defs) } else { defs };
    crate::capabilities::offered_tools(eff.capabilities.as_ref(), defs)
}

/// Moderate's and High's curated subset of `defs`.
fn preset_subset(eff: &EffectiveTuning, defs: Vec<ToolDef>) -> Vec<ToolDef> {
    let high = eff.preset == GuardrailPreset::High;
    defs.into_iter()
        .filter(|d| {
            let n = d.name.as_str();
            CORE_TOOLS.contains(&n)
                || !crate::tools::ALL_TOOLS.contains(&n)
                || EXPLORE_TOOLS.contains(&n)
                || EDIT_TOOLS.contains(&n)
                || RUN_TOOLS.contains(&n)
                || WEB_TOOLS.contains(&n)
                // Agents that build Malachite itself need the UI staging and sub-agents; others do not.
                || (high && matches!(n, "stage_ui_build" | "delegate"))
        })
        .collect()
}

/// Model steps of a turn for this preset: after how many it makes way for a waiting message, and how many it may have at
/// most ([`crate::AgentOptions::share_steps`], [`crate::AgentOptions::max_steps`]).
pub(crate) fn steps(eff: &EffectiveTuning, opts: &crate::AgentOptions) -> (u32, u32) {
    match eff.preset {
        GuardrailPreset::Moderate => (opts.share_steps.min(MODERATE_STEPS.0), opts.max_steps.min(MODERATE_STEPS.1)),
        GuardrailPreset::Basic | GuardrailPreset::High => (opts.share_steps, opts.max_steps),
    }
}

// ──────────────────────────── argument repair ────────────────────────────

/// Malformed tool arguments (small models write bad JSON): a repaired value, or `None` to report the error.
///
/// Repairs: markdown fences, text around the object, single quotes, unquoted keys, trailing commas, Python
/// `True`/`False`/`None`, raw newlines inside strings, and an object that was sent as a JSON string. Anything that
/// is cut off (an unterminated string, a missing brace) is not repaired: a half-written `write_file` must not be
/// run as if it were complete.
pub(crate) fn repair_arguments(eff: &EffectiveTuning, _tool: &str, raw: &str) -> Option<Value> {
    if !guided(eff) {
        return None;
    }
    repair_text(raw, 0)
}

fn repair_text(raw: &str, depth: u8) -> Option<Value> {
    if raw.len() > MAX_REPAIR_BYTES || depth > 3 {
        return None;
    }
    let text = strip_fences(raw);
    let text = text.trim();
    if text.starts_with('"') || text.starts_with('\'') {
        // A JSON string that holds the JSON: unwrap it and go again.
        let mut p = Parser::new(text, 0);
        let q = *p.b.first()?;
        p.i = 1;
        let inner = p.string(q)?;
        return repair_text(&inner, depth + 1);
    }
    let start = text.find('{')?;
    match Parser::new(text, start).value(0)? {
        v @ Value::Object(_) => Some(v),
        _ => None,
    }
}

/// The part inside the first markdown code fence, or the text itself.
fn strip_fences(raw: &str) -> &str {
    let Some(open) = raw.find("```") else { return raw };
    let after = &raw[open + 3..];
    // Skip the language tag ("json") up to the end of the line, unless the fence is on one line with the JSON.
    let body = match after.find('\n') {
        Some(nl) if !after[..nl].contains(['{', '[']) => &after[nl + 1..],
        _ => after,
    };
    match body.find("```") {
        Some(close) => &body[..close],
        None => body,
    }
}

/// A forgiving JSON reader. Works on bytes: every character it treats specially is ASCII, so a multi-byte
/// character is only ever copied whole.
struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

const MAX_DEPTH: u8 = 24;

impl<'a> Parser<'a> {
    fn new(s: &'a str, at: usize) -> Self { Self { b: s.as_bytes(), i: at } }

    fn ws(&mut self) {
        while matches!(self.b.get(self.i), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.i += 1;
        }
    }

    fn peek(&self) -> Option<u8> { self.b.get(self.i).copied() }

    fn value(&mut self, depth: u8) -> Option<Value> {
        if depth > MAX_DEPTH {
            return None;
        }
        self.ws();
        match self.peek()? {
            b'{' => {
                self.i += 1;
                self.object(depth)
            }
            b'[' => {
                self.i += 1;
                self.array(depth)
            }
            q @ (b'"' | b'\'') => {
                self.i += 1;
                self.string(q).map(Value::String)
            }
            b'-' | b'+' | b'.' | b'0'..=b'9' => self.number(),
            _ => {
                let word = self.ident()?;
                match word.to_ascii_lowercase().as_str() {
                    "true" => Some(Value::Bool(true)),
                    "false" => Some(Value::Bool(false)),
                    "null" | "none" => Some(Value::Null),
                    _ => None,
                }
            }
        }
    }

    fn object(&mut self, depth: u8) -> Option<Value> {
        let mut map = Map::new();
        loop {
            self.ws();
            match self.peek()? {
                b'}' => {
                    self.i += 1;
                    return Some(Value::Object(map));
                }
                q @ (b'"' | b'\'') => {
                    self.i += 1;
                    let key = self.string(q)?;
                    self.entry(&mut map, key, depth)?;
                }
                _ => {
                    let key = self.ident()?;
                    self.entry(&mut map, key, depth)?;
                }
            }
        }
    }

    /// `: value` and the comma after it (a trailing comma is fine, a missing one is not).
    fn entry(&mut self, map: &mut Map<String, Value>, key: String, depth: u8) -> Option<()> {
        self.ws();
        if self.peek()? != b':' {
            return None;
        }
        self.i += 1;
        let v = self.value(depth + 1)?;
        map.insert(key, v);
        self.ws();
        match self.peek()? {
            b',' => self.i += 1,
            b'}' => {}
            _ => return None,
        }
        Some(())
    }

    fn array(&mut self, depth: u8) -> Option<Value> {
        let mut items = vec![];
        loop {
            self.ws();
            if self.peek()? == b']' {
                self.i += 1;
                return Some(Value::Array(items));
            }
            items.push(self.value(depth + 1)?);
            self.ws();
            match self.peek()? {
                b',' => self.i += 1,
                b']' => {}
                _ => return None,
            }
        }
    }

    /// An unquoted word: a bare key, or `True` / `None`.
    fn ident(&mut self) -> Option<String> {
        let start = self.i;
        while matches!(self.b.get(self.i), Some(c) if c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$' | b'-' | b'.')) {
            self.i += 1;
        }
        if self.i == start {
            return None;
        }
        Some(String::from_utf8_lossy(self.b.get(start..self.i)?).into_owned())
    }

    fn number(&mut self) -> Option<Value> {
        let start = self.i;
        while matches!(self.b.get(self.i), Some(b'0'..=b'9' | b'+' | b'-' | b'.' | b'e' | b'E')) {
            self.i += 1;
        }
        let t = std::str::from_utf8(self.b.get(start..self.i)?).ok()?;
        if let Ok(n) = t.parse::<i64>() {
            return Some(Value::from(n));
        }
        if let Ok(n) = t.parse::<u64>() {
            return Some(Value::from(n));
        }
        serde_json::Number::from_f64(t.parse::<f64>().ok()?).map(Value::Number)
    }

    /// The text of a string whose opening quote `q` was just consumed. A quote closes it only when what follows is
    /// structure (`,` `}` `]` `:` or the end), so `"say "hi" now"` and `'don't'` come out as written.
    fn string(&mut self, q: u8) -> Option<String> {
        let mut out: Vec<u8> = vec![];
        loop {
            let c = self.peek()?;
            if c == b'\\' {
                let e = *self.b.get(self.i + 1)?;
                self.i += 2;
                match e {
                    b'n' => out.push(b'\n'),
                    b't' => out.push(b'\t'),
                    b'r' => out.push(b'\r'),
                    b'b' => out.push(8),
                    b'f' => out.push(12),
                    b'\\' | b'/' | b'"' | b'\'' => out.push(e),
                    b'u' => {
                        let ch = self.unicode();
                        let mut buf = [0u8; 4];
                        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    }
                    // Not an escape JSON knows (a regex `\d`, a Windows path): keep what was written.
                    _ => {
                        out.push(b'\\');
                        self.i -= 1;
                    }
                }
                continue;
            }
            self.i += 1;
            if c == q && self.closes_here() {
                return Some(String::from_utf8_lossy(&out).into_owned());
            }
            out.push(c);
        }
    }

    fn closes_here(&self) -> bool {
        let mut j = self.i;
        while matches!(self.b.get(j), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            j += 1;
        }
        matches!(self.b.get(j), None | Some(b',' | b'}' | b']' | b':'))
    }

    /// After `\u`: four hex digits, and a following low surrogate when the first is a high one.
    fn unicode(&mut self) -> char {
        let mut unit = self.hex4().unwrap_or(0xFFFD);
        if (0xD800..0xDC00).contains(&unit) && self.b.get(self.i..self.i + 2) == Some(b"\\u") {
            let save = self.i;
            self.i += 2;
            match self.hex4() {
                Some(low) if (0xDC00..0xE000).contains(&low) => {
                    unit = 0x10000 + ((unit - 0xD800) << 10) + (low - 0xDC00);
                }
                _ => self.i = save,
            }
        }
        char::from_u32(unit).unwrap_or('\u{FFFD}')
    }

    fn hex4(&mut self) -> Option<u32> {
        let digits = self.b.get(self.i..self.i + 4)?;
        let n = u32::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()?;
        self.i += 4;
        Some(n)
    }
}

/// The text of the result for arguments that could not be parsed or repaired.
pub(crate) fn invalid_arguments_message(eff: &EffectiveTuning, tool: &str, error: &str) -> String {
    if !guided(eff) {
        return format!("invalid JSON arguments: {error}");
    }
    let error: String = error.chars().take(160).collect();
    let mut msg = format!("The arguments of `{tool}` are not valid JSON ({error}).");
    match arguments_shape(tool) {
        Some(shape) => msg.push_str(&format!(" Send exactly one JSON object, double-quoted keys and strings, nothing around it: {shape}")),
        None => msg.push_str(" Send exactly one JSON object, double-quoted keys and strings, nothing around it."),
    }
    msg
}

/// `{"path": <string>, "offset"?: <integer>}` for a tool, from its schema (`?` marks optional arguments).
fn arguments_shape(tool: &str) -> Option<String> {
    let defs = crate::tools::tool_defs(false);
    let def = defs.iter().find(|d| d.name == tool)?;
    let props = def.input_schema.get("properties")?.as_object()?;
    let required: Vec<&str> = def.input_schema.get("required").and_then(Value::as_array).map(|r| r.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    if props.is_empty() {
        return Some("{}".into());
    }
    let fields: Vec<String> = props
        .iter()
        .take(10)
        .map(|(k, v)| {
            let ty = v.get("type").and_then(Value::as_str).unwrap_or("value");
            format!("\"{k}\"{}: <{ty}>", if required.contains(&k.as_str()) { "" } else { "?" })
        })
        .collect();
    Some(format!("{{{}}}", fields.join(", ")))
}

// ───────────────────────────── before / after ────────────────────────────

/// A workspace path as comparable text: `.` and `..` resolved lexically. `Err` when a relative path climbs out of
/// the workspace. Absolute paths cannot be judged here (the guard does not know the workspace); the sandbox does.
fn normalize(path: &str) -> Result<String, ()> {
    let p = path.trim();
    let abs = p.starts_with('/');
    let mut parts: Vec<&str> = vec![];
    for c in p.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() && !abs {
                    return Err(());
                }
            }
            other => parts.push(other),
        }
    }
    Ok(format!("{}{}", if abs { "/" } else { "" }, parts.join("/")))
}

/// One path absolute and ending in the other, relative one: the same file seen from inside and outside the workspace.
fn same_file(a: &str, b: &str) -> bool {
    let (abs, rel) = match (a.starts_with('/'), b.starts_with('/')) {
        (true, false) => (a, b),
        (false, true) => (b, a),
        _ => return false,
    };
    !rel.is_empty() && abs.len() > rel.len() && abs.ends_with(rel) && abs.as_bytes().get(abs.len() - rel.len() - 1) == Some(&b'/')
}

fn signature(tool: &str, input: &Value) -> u64 {
    let mut h = DefaultHasher::new();
    tool.hash(&mut h);
    input.to_string().hash(&mut h);
    h.finish()
}

fn path_arg(input: &Value) -> Option<&str> { input.get("path").and_then(Value::as_str) }

/// Before a call runs.
pub(crate) fn before_call(st: &mut GuardState, eff: &EffectiveTuning, tool: &str, input: &Value) -> Verdict {
    st.tool_calls = st.tool_calls.saturating_add(1);
    // Rules of the skills and media tools hold in every preset, Basic included (they protect the owner, not the model).
    if let Some(message) = feature_gate(st, tool, input) {
        st.pending = Some(Pending { tool: tool.to_string(), sig: 0, path: None, denied: true });
        return Verdict::Deny(message);
    }
    if !guided(eff) {
        st.pending = Some(Pending { tool: tool.to_string(), sig: 0, path: path_arg(input).and_then(|p| normalize(p).ok()), denied: false });
        return Verdict::Allow;
    }

    // An object sent as a JSON string parses fine and would then fail with "missing argument": unwrap it.
    if let Value::String(s) = input
        && let Some(fixed @ Value::Object(_)) = repair_text(s, 0)
    {
        let verdict = before_call_checked(st, tool, &fixed);
        return match verdict {
            Verdict::Allow => Verdict::Rewrite(fixed),
            other => other,
        };
    }
    before_call_checked(st, tool, input)
}

fn before_call_checked(st: &mut GuardState, tool: &str, input: &Value) -> Verdict {
    let sig = signature(tool, input);
    let path = path_arg(input).and_then(|p| normalize(p).ok());
    st.pending = Some(Pending { tool: tool.to_string(), sig, path: path.clone(), denied: true });

    let deny = |text: String| Verdict::Deny(text);

    // The same call again: three in a row, or five in the turn.
    let run = st.history.iter().rev().take_while(|h| **h == sig).count();
    if st.history.len() >= MAX_REMEMBERED_CALLS {
        st.history.clear();
    }
    st.history.push(sig);
    let total = {
        let n = st.made.entry(sig).or_insert(0);
        *n = n.saturating_add(1);
        *n
    };
    if total >= LOOP_IN_TURN {
        if total == LOOP_IN_TURN {
            st.loops = st.loops.saturating_add(1);
        }
        return deny(format!("You have made this exact `{tool}` call {total} times this turn. Stop repeating it: change approach, or finish with what you have and say what is blocking you."));
    }
    if run + 1 >= LOOP_IN_A_ROW {
        return deny("You already did this and got the same result. Change approach: different arguments, a different tool, or read what you need from a different place.".to_string());
    }

    match tool {
        "read_file" | "list_dir" | "edit_file" | "write_file" | "delete_file" => {
            if let Some(p) = path_arg(input)
                && normalize(p).is_err()
            {
                return deny(format!("`{p}` is outside your workspace. Use a path inside it (relative to the workspace root)."));
            }
        }
        _ => {}
    }

    if tool == "write_file"
        && let Some(content) = input.get("content").and_then(Value::as_str)
        && content.len() > MAX_WRITE_BYTES
    {
        return deny(format!(
            "This write_file is {} KiB; the limit is {} KiB. Write the file in pieces: create it with the first part, then add the rest with edit_file, or split it into several files.",
            content.len() / 1024,
            MAX_WRITE_BYTES / 1024
        ));
    }

    if tool == "edit_file"
        && let Some(key) = &path
        && !st.knows(key)
    {
        let shown = path_arg(input).unwrap_or(key);
        return deny(format!("You have not read `{shown}` in this session. Call read_file on it first, then retry edit_file with old_string copied exactly from the result."));
    }

    // `write_file` over a file that exists loses what was there. With the workspace known, a path that is not on
    // disk is a new file and goes through at once. Otherwise (or when something is there) a first write to a path
    // nobody has seen is refused once; the same call again is taken as "it is a new file".
    if tool == "write_file"
        && let Some(key) = &path
        && !st.knows(key)
        && !st.workdir.as_ref().is_some_and(|w| std::fs::symlink_metadata(w.join(key)).is_err())
        && st.warned.insert(key.clone())
    {
        let shown = path_arg(input).unwrap_or(key);
        return deny(format!("`{shown}` has not been read in this session. If the file already exists, read_file it first so you do not overwrite what is there (use edit_file for changes). If it is a new file, send the same write_file call again."));
    }

    if let Some(p) = &mut st.pending {
        p.denied = false;
    }
    Verdict::Allow
}

/// Plan first: a skill that was asked for (`skill_load` answered "call submit_plan") runs nothing until the plan is in.
/// And at most [`MAX_MEDIA_PER_TURN`] files per turn go into the chat.
fn feature_gate(st: &GuardState, tool: &str, input: &Value) -> Option<String> {
    match tool {
        "skill_run" => {
            let skill = input.get("skill").and_then(Value::as_str)?.trim();
            st.awaiting_plan.contains(skill).then(|| {
                format!("Skill `{skill}` is not loaded yet: call submit_plan with skill=\"{skill}\" (a short plan) first. skill_run works on a loaded skill only.")
            })
        }
        "send_media" | "convert_media" | "remove_background" if st.media_sent >= MAX_MEDIA_PER_TURN => {
            Some(format!("At most {MAX_MEDIA_PER_TURN} files per turn go into the chat. Say what is left in your reply, or send the rest next turn."))
        }
        _ => None,
    }
}

/// Look at a finished call: the blocked-result counter and the plan gate. Runs in every preset, once per call, whether
/// the call ran, was refused by the guard (`guard_denied`) or had unreadable arguments. Returns true when the turn must
/// stop and show "waiting for you": [`STOP_AFTER_BLOCKED`] held or denied results in a row.
///
/// A result is blocked when the tool said so (`Held`, `Denied`, or a text that starts `HELD:` / `DENIED:` / "The user
/// denied this action"). The same call repeated after a blocked one also counts when the guard refused it instead of
/// running it (otherwise the guard's loop refusal would reset the count and the agent would never be stopped). Any
/// other result resets the count; a guard refusal of a call that was not blocked leaves it alone.
pub(crate) fn observe(st: &mut GuardState, tool: &str, input: &Value, state: ReplyState, output: &str, guard_denied: bool) -> bool {
    let sig = signature(tool, input);
    let blocked = matches!(state, ReplyState::Held | ReplyState::Denied)
        || hold::is_blocked_result(output)
        || (guard_denied && st.blocked_sigs.contains(&sig));
    if blocked {
        if st.blocked_sigs.len() >= MAX_REMEMBERED_CALLS {
            st.blocked_sigs.clear();
        }
        st.blocked_sigs.insert(sig);
        st.blocked_streak = st.blocked_streak.saturating_add(1);
    } else if !guard_denied {
        st.blocked_streak = 0;
    }
    if guard_denied {
        return st.blocked_streak >= STOP_AFTER_BLOCKED;
    }
    let skill_arg = |key: &str| input.get(key).and_then(Value::as_str).map(|s| s.trim().to_string());
    match tool {
        // The reply asks for a plan: from here on `skill_run` of that skill waits for it.
        "skill_load" if state == ReplyState::Done && output.contains("submit_plan") => {
            if let Some(name) = skill_arg("name") {
                if st.awaiting_plan.len() >= 64 {
                    st.awaiting_plan.clear();
                }
                st.awaiting_plan.insert(name);
            }
        }
        // The plan is in (the skill loaded, or the owner has to approve: the daemon holds it from here).
        "submit_plan" if matches!(state, ReplyState::Done | ReplyState::Held) => {
            if let Some(name) = skill_arg("skill") {
                st.awaiting_plan.remove(&name);
            }
        }
        "send_media" | "convert_media" | "remove_background" if state == ReplyState::Done => st.media_sent = st.media_sent.saturating_add(1),
        _ => {}
    }
    st.blocked_streak >= STOP_AFTER_BLOCKED
}

/// After a call ran. `Some(text)` is appended to the result as a nudge ("you have read this file three times").
pub(crate) fn after_call(st: &mut GuardState, eff: &EffectiveTuning, tool: &str, is_error: bool, output: &str) -> Option<String> {
    // `HELD:` and `DENIED:` are the owner's decision, not a failure of the call: no error count, no "failed twice" hint.
    let is_error = is_error && !hold::is_blocked_result(output);
    if is_error {
        st.tool_errors = st.tool_errors.saturating_add(1);
    }
    let pending = match st.pending.take() {
        Some(p) if p.tool == tool => p,
        // `before_call` did not run: the arguments could not be parsed. It still was a call.
        _ => {
            st.tool_calls = st.tool_calls.saturating_add(1);
            return None;
        }
    };
    if pending.denied {
        return None;
    }

    if !is_error {
        match (tool, &pending.path) {
            ("read_file" | "edit_file" | "write_file", Some(p)) => st.learn(p.clone()),
            ("delete_file", Some(p)) => {
                st.forget(p);
                st.warned.insert(p.clone());
            }
            _ => {}
        }
        if EDIT_TOOLS.contains(&tool) {
            st.state_changed();
        }
    }
    if !guided(eff) {
        return None;
    }

    let mut hints: Vec<&str> = vec![];
    if is_error {
        if tool == "edit_file" && output.contains("was not found") {
            // Force a fresh read: what the agent remembers of the file is wrong.
            if let Some(p) = &pending.path {
                st.forget(p);
            }
            hints.push("Read the file again and copy old_string exactly, without the line-number prefixes.");
        }
        let n = st.failed.entry(pending.sig).or_insert(0);
        *n = n.saturating_add(1);
        if *n >= 2 {
            hints.push("This exact call has now failed twice; change the arguments or the approach instead of retrying it.");
        }
    }
    if hints.is_empty() { None } else { Some(hints.join(" ")) }
}

/// Cut a tool result to what the preset allows into the transcript: the head and the tail stay (a build error is at
/// the end, a header at the start), the middle goes.
pub(crate) fn clip_result(eff: &EffectiveTuning, output: String) -> String {
    if !guided(eff) {
        return output;
    }
    let limit = (eff.compaction.tool_result_chars as usize).max(200);
    if output.len() <= limit {
        return output;
    }
    let total = output.chars().count();
    if total <= limit {
        return output;
    }
    let head_chars = limit * 3 / 5;
    let tail_chars = limit - head_chars;
    let head_end = output.char_indices().nth(head_chars).map_or(output.len(), |(i, _)| i);
    let tail_start = output.char_indices().nth(total.saturating_sub(tail_chars)).map_or(output.len(), |(i, _)| i);
    let omitted = tail_start.saturating_sub(head_end);
    format!("{}\n\n… [{omitted} bytes omitted] …\n\n{}", &output[..head_end], &output[tail_start..])
}

/// The turn's numbers for `AgentStats` (the compaction part is added by the caller).
pub(crate) fn take_stats(st: &mut GuardState, failed: bool) -> AgentStats {
    AgentStats { turns: 1, failed_turns: u32::from(failed), tool_calls: st.tool_calls, tool_errors: st.tool_errors, loops: st.loops, ..Default::default() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::CompactionPolicy;
    use serde_json::json;

    fn eff(preset: GuardrailPreset) -> EffectiveTuning {
        EffectiveTuning { preset, compaction: CompactionPolicy::for_preset(preset), ..EffectiveTuning::default() }
    }

    fn names(defs: &[ToolDef]) -> Vec<&str> { defs.iter().map(|d| d.name.as_str()).collect() }

    /// Run one call through the guard the way the chat loop does; `ran` is the tool's result when it was allowed.
    fn call(st: &mut GuardState, e: &EffectiveTuning, tool: &str, input: Value, result: (&str, bool)) -> (Option<String>, Option<String>) {
        match before_call(st, e, tool, &input) {
            Verdict::Deny(m) => {
                let nudge = after_call(st, e, tool, true, &m);
                (Some(m), nudge)
            }
            _ => (None, after_call(st, e, tool, result.1, result.0)),
        }
    }

    #[test]
    fn remove_background_counts_toward_the_files_per_turn() {
        let mut st = GuardState::default();
        let args = json!({"input": "a.png", "output": "b.png"});
        assert!(feature_gate(&st, "remove_background", &args).is_none());
        for _ in 0..MAX_MEDIA_PER_TURN {
            observe(&mut st, "remove_background", &args, ReplyState::Done, "Cut out of a.png", false);
        }
        assert!(feature_gate(&st, "remove_background", &args).is_some_and(|m| m.contains("At most")));
        assert!(feature_gate(&st, "send_media", &json!({"path": "c.png"})).is_some(), "one cap for all three");
        // A failed cut puts nothing in the chat.
        let mut st = GuardState::default();
        observe(&mut st, "remove_background", &args, ReplyState::Error, "not available", false);
        assert_eq!(st.media_sent, 0);
    }

    #[test]
    fn core_tools_survive_every_preset() {
        let mut defs = crate::tools::tool_defs(false);
        defs.push(ToolDef { name: "chordinator_thing".into(), description: String::new(), input_schema: json!({}) });
        for preset in GuardrailPreset::ALL {
            let kept = tools_for(&eff(preset), defs.clone());
            for core in CORE_TOOLS {
                assert!(names(&kept).contains(core), "{preset:?} lost core tool {core}");
            }
            assert!(names(&kept).contains(&"chordinator_thing"), "{preset:?} dropped a tool the guard does not know");
            for t in ["read_file", "edit_file", "bash", "web_search"] {
                assert!(names(&kept).contains(&t), "{preset:?} lost {t}");
            }
        }
        let basic = tools_for(&eff(GuardrailPreset::Basic), defs.clone());
        assert_eq!(basic.len(), defs.len());
        let moderate = tools_for(&eff(GuardrailPreset::Moderate), defs.clone());
        assert!(!names(&moderate).contains(&"delegate") && !names(&moderate).contains(&"stage_ui_build"));
        let high = tools_for(&eff(GuardrailPreset::High), defs);
        assert!(names(&high).contains(&"stage_ui_build"));
    }

    /// docs/specs/capabilities.md §8, in every preset: native wins, and a model that cannot call tools gets none.
    #[test]
    fn the_resolved_capabilities_trim_the_tools_in_every_preset() {
        use mlc_protocol::capability::{Capability, Resolution, ResolvedCap, ResolvedCapabilities};
        let defs = crate::tools::tool_defs(false);
        let resolved = |web: Resolution, tools: Resolution| ResolvedCapabilities {
            items: Capability::ALL
                .into_iter()
                .map(|cap| {
                    let resolution = match cap {
                        Capability::WebSearch | Capability::WebFetch => web.clone(),
                        Capability::Tools => tools.clone(),
                        _ => Resolution::Unavailable { fix: None },
                    };
                    ResolvedCap { cap, resolution, source: None, assumed: false }
                })
                .collect(),
        };
        let native_web = resolved(Resolution::Native { via: Some("WebSearch".into()) }, Resolution::Native { via: None });
        let no_tools = resolved(Resolution::Unavailable { fix: None }, Resolution::Unavailable { fix: None });
        for preset in GuardrailPreset::ALL {
            let plain = tools_for(&eff(preset), defs.clone());
            let with = |c: &ResolvedCapabilities| tools_for(&EffectiveTuning { capabilities: Some(c.clone()), ..eff(preset) }, defs.clone());
            let native = with(&native_web);
            assert!(!names(&native).contains(&"web_search") && !names(&native).contains(&"web_fetch"), "{preset:?}");
            assert_eq!(native.len(), plain.len() - 2, "{preset:?}: only the web tools go");
            assert!(with(&no_tools).is_empty(), "{preset:?}");
        }
    }

    #[test]
    fn step_budget() {
        let opts = |share_steps, max_steps| crate::AgentOptions { share_steps, max_steps, ..Default::default() };
        assert_eq!(steps(&eff(GuardrailPreset::Basic), &opts(60, 600)), (60, 600));
        assert_eq!(steps(&eff(GuardrailPreset::Moderate), &opts(60, 600)), (32, 256));
        assert_eq!(steps(&eff(GuardrailPreset::Moderate), &opts(60, 10)), (32, 10));
        assert_eq!(steps(&eff(GuardrailPreset::High), &opts(60, 600)), (60, 600));
    }

    #[test]
    fn repairs_what_small_models_write() {
        let m = eff(GuardrailPreset::Moderate);
        let table: &[(&str, Value)] = &[
            ("{'path': 'src/a.rs', 'limit': 5}", json!({"path": "src/a.rs", "limit": 5})),
            (r#"{"path": "a.rs", "limit": 5,}"#, json!({"path": "a.rs", "limit": 5})),
            (r#"{"items": [1, 2,], }"#, json!({"items": [1, 2]})),
            ("{path: \"a.rs\", offset: 3}", json!({"path": "a.rs", "offset": 3})),
            (r#"{"replace_all": True, "x": None, "y": False}"#, json!({"replace_all": true, "x": null, "y": false})),
            ("```json\n{\"path\": \"a.rs\"}\n```", json!({"path": "a.rs"})),
            ("```{\"path\": \"a.rs\"}```", json!({"path": "a.rs"})),
            ("Sure, here is the call: {\"path\": \"a.rs\"} Let me know!", json!({"path": "a.rs"})),
            (r#""{\"path\": \"a.rs\"}""#, json!({"path": "a.rs"})),
            ("{\"content\": \"line one\nline two\", \"path\": \"x\"}", json!({"content": "line one\nline two", "path": "x"})),
            (r#"{"content": "say "hi" now", "path": "x"}"#, json!({"content": "say \"hi\" now", "path": "x"})),
            (r#"{'old_string': 'don't', 'new_string': 'do not'}"#, json!({"old_string": "don't", "new_string": "do not"})),
            (r#"{"pattern": "\d+\.rs", "path": "C:\dir"}"#, json!({"pattern": "\\d+\\.rs", "path": "C:\\dir"})),
            (r#"{"s": "caf\u00e9 \ud83d\ude00 é"}"#, json!({"s": "café 😀 é"})),
            ("{'a': {'b': [1, -2.5, 1e3]}, }", json!({"a": {"b": [1, -2.5, 1000.0]}})),
        ];
        for (raw, want) in table {
            assert_eq!(repair_arguments(&m, "x", raw).as_ref(), Some(want), "raw: {raw}");
        }
        assert!(repair_arguments(&eff(GuardrailPreset::High), "x", "{'a': 1}").is_some());
    }

    #[test]
    fn hopeless_arguments_are_not_repaired() {
        let m = eff(GuardrailPreset::Moderate);
        for raw in [
            "I will read the file now",
            "",
            "{",
            r#"{"path": "a.rs""#,
            // cut off in the middle of a string: running half a file would be worse than an error
            r#"{"path": "a.rs", "content": "fn main() {"#,
            r#"{"path" "a.rs"}"#,
            r#"{"path": some_variable}"#,
            r#"{"a": 1 "b": 2}"#,
            "[1, 2, 3]",
            "{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{",
        ] {
            assert_eq!(repair_arguments(&m, "x", raw), None, "raw: {raw:?}");
        }
        let deep = format!("{}1{}", "[".repeat(5000), "]".repeat(5000));
        assert_eq!(repair_arguments(&m, "x", &format!("{{'a': {deep}}}")), None);
        assert_eq!(repair_arguments(&m, "x", &"{".repeat(3 * 1024 * 1024)), None);
    }

    #[test]
    fn basic_gets_the_plain_error() {
        let b = eff(GuardrailPreset::Basic);
        assert_eq!(repair_arguments(&b, "read_file", "{'path': 'a'}"), None);
        assert_eq!(invalid_arguments_message(&b, "read_file", "expected value at line 1"), "invalid JSON arguments: expected value at line 1");
    }

    #[test]
    fn invalid_arguments_show_the_expected_shape() {
        let m = invalid_arguments_message(&eff(GuardrailPreset::Moderate), "edit_file", "trailing characters");
        assert!(m.contains("trailing characters"), "{m}");
        assert!(m.contains(r#""path": <string>"#) && m.contains(r#""old_string": <string>"#), "{m}");
        assert!(m.contains(r#""replace_all"?: <boolean>"#), "optional arguments are marked: {m}");
        let unknown = invalid_arguments_message(&eff(GuardrailPreset::Moderate), "no_such_tool", "x");
        assert!(unknown.contains("no_such_tool") && !unknown.contains('<'));
    }

    #[test]
    fn object_sent_as_a_json_string_is_unwrapped() {
        let m = eff(GuardrailPreset::Moderate);
        let mut st = GuardState::default();
        let v = before_call(&mut st, &m, "list_dir", &Value::String(r#"{"path": "src"}"#.into()));
        assert!(matches!(v, Verdict::Rewrite(ref r) if *r == json!({"path": "src"})));
        // plain strings that hold no object are left for the tool to complain about
        assert!(matches!(before_call(&mut st, &m, "list_dir", &Value::String("src".into())), Verdict::Allow));
    }

    #[test]
    fn edit_needs_a_read_first() {
        let m = eff(GuardrailPreset::Moderate);
        let mut st = GuardState::default();
        let edit = json!({"path": "src/a.rs", "old_string": "a", "new_string": "b"});
        let (denied, _) = call(&mut st, &m, "edit_file", edit.clone(), ("", false));
        assert!(denied.expect("unread file").contains("read_file"));
        // a read that failed (no such file) does not count
        call(&mut st, &m, "read_file", json!({"path": "src/a.rs"}), ("No such file", true));
        assert!(call(&mut st, &m, "edit_file", edit.clone(), ("", false)).0.is_some());
        call(&mut st, &m, "read_file", json!({"path": "./src/../src/a.rs"}), ("1\tfn a() {}", false));
        assert_eq!(call(&mut st, &m, "edit_file", edit.clone(), ("Edited", false)).0, None);
        // the same file by an absolute path of the workspace
        assert_eq!(call(&mut st, &m, "edit_file", json!({"path": "/work/ws/src/a.rs", "old_string": "x", "new_string": "y"}), ("Edited", false)).0, None);
        // but not a different file with the same tail
        let (d, _) = call(&mut st, &m, "edit_file", json!({"path": "/work/ws/lib/a.rs", "old_string": "x", "new_string": "y"}), ("", false));
        assert!(d.is_some());
        let (d, _) = call(&mut st, &m, "edit_file", json!({"path": "src/aa.rs", "old_string": "x", "new_string": "y"}), ("", false));
        assert!(d.is_some());
        // a new turn keeps what was read
        st.begin_turn();
        assert_eq!(call(&mut st, &m, "edit_file", json!({"path": "src/a.rs", "old_string": "q", "new_string": "r"}), ("Edited", false)).0, None);
    }

    #[test]
    fn failed_match_forces_a_new_read() {
        let m = eff(GuardrailPreset::High);
        let mut st = GuardState::default();
        call(&mut st, &m, "read_file", json!({"path": "a.rs"}), ("1\tx", false));
        let edit = json!({"path": "a.rs", "old_string": "zzz", "new_string": "b"});
        let (denied, nudge) = call(&mut st, &m, "edit_file", edit.clone(), ("old_string was not found in the file. Re-read ...", true));
        assert_eq!(denied, None);
        assert!(nudge.expect("nudge").contains("Read the file again and copy old_string exactly"));
        assert!(call(&mut st, &m, "edit_file", json!({"path": "a.rs", "old_string": "yyy", "new_string": "b"}), ("", false)).0.is_some(), "read again first");
    }

    #[test]
    fn a_write_to_a_path_that_is_not_on_disk_is_a_new_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("old.rs"), "fn old() {}").unwrap();
        let m = eff(GuardrailPreset::Moderate);
        let mut st = GuardState { workdir: Some(dir.path().to_path_buf()), ..Default::default() };
        // not on disk: no warning, no second try
        assert_eq!(call(&mut st, &m, "write_file", json!({"path": "src/new.rs", "content": "x"}), ("Created", false)).0, None);
        // on disk and never read: still refused once
        let over = json!({"path": "old.rs", "content": "y"});
        assert!(call(&mut st, &m, "write_file", over.clone(), ("", false)).0.expect("exists").contains("send the same write_file call again"));
        assert_eq!(call(&mut st, &m, "write_file", over, ("Overwrote", false)).0, None);
    }

    #[test]
    fn write_file_rules() {
        let m = eff(GuardrailPreset::Moderate);
        let mut st = GuardState::default();
        let w = json!({"path": "new.rs", "content": "fn main() {}"});
        // unseen path: refused once, then taken as a new file
        assert!(call(&mut st, &m, "write_file", w.clone(), ("", false)).0.expect("first write").contains("send the same write_file call again"));
        assert_eq!(call(&mut st, &m, "write_file", w.clone(), ("Created new.rs", false)).0, None);
        // it is now known: editing it is fine
        assert_eq!(call(&mut st, &m, "edit_file", json!({"path": "new.rs", "old_string": "a", "new_string": "b"}), ("Edited", false)).0, None);
        // a file that was read is overwritten at once
        call(&mut st, &m, "read_file", json!({"path": "old.rs"}), ("1\tx", false));
        assert_eq!(call(&mut st, &m, "write_file", json!({"path": "old.rs", "content": "y"}), ("Overwrote", false)).0, None);
        // too large, even when the file is known
        let big = json!({"path": "old.rs", "content": "x".repeat(MAX_WRITE_BYTES + 1)});
        assert!(call(&mut st, &m, "write_file", big, ("", false)).0.expect("too big").contains("400 KiB"));
        let fits = json!({"path": "old.rs", "content": "x".repeat(MAX_WRITE_BYTES)});
        assert_eq!(call(&mut st, &m, "write_file", fits, ("Overwrote", false)).0, None);
        // delete, then write again: the agent knows it is gone
        call(&mut st, &m, "delete_file", json!({"path": "old.rs"}), ("Deleted", false));
        assert_eq!(call(&mut st, &m, "write_file", json!({"path": "old.rs", "content": "z"}), ("Created", false)).0, None);
    }

    #[test]
    fn paths_outside_the_workspace_are_refused_with_a_message() {
        let m = eff(GuardrailPreset::Moderate);
        let mut st = GuardState::default();
        for tool in ["read_file", "write_file", "edit_file", "delete_file", "list_dir"] {
            let (d, _) = call(&mut st, &m, tool, json!({"path": "../../etc/passwd", "content": "", "old_string": "a", "new_string": "b"}), ("", false));
            assert!(d.expect(tool).contains("outside your workspace"), "{tool}");
        }
        let (d, _) = call(&mut st, &m, "read_file", json!({"path": "a/../../x"}), ("", false));
        assert!(d.is_some());
        assert_eq!(call(&mut st, &m, "read_file", json!({"path": "a/../b"}), ("1\tx", false)).0, None);
        assert_eq!(call(&mut st, &m, "list_dir", json!({}), ("a/", false)).0, None);
    }

    #[test]
    fn loops_three_in_a_row_and_five_in_a_turn() {
        let m = eff(GuardrailPreset::Moderate);
        let mut st = GuardState::default();
        let ls = json!({"command": "ls"});
        assert_eq!(call(&mut st, &m, "bash", ls.clone(), ("a", false)).0, None);
        assert_eq!(call(&mut st, &m, "bash", ls.clone(), ("a", false)).0, None);
        let third = call(&mut st, &m, "bash", ls.clone(), ("a", false)).0.expect("third in a row");
        assert!(third.contains("already did this"), "{third}");
        assert_eq!(st.loops, 0, "three in a row is refused but is not yet a counted loop");
        // another call in between resets the run, but the total keeps counting
        assert_eq!(call(&mut st, &m, "bash", json!({"command": "pwd"}), ("/", false)).0, None);
        let fourth = call(&mut st, &m, "bash", ls.clone(), ("a", false));
        assert_eq!(fourth.0, None, "the denied call counted toward the total, so this is the fourth");
        assert_eq!(call(&mut st, &m, "bash", json!({"command": "pwd"}), ("/", false)).0, None);
        let fifth = call(&mut st, &m, "bash", ls.clone(), ("a", false)).0.expect("fifth in the turn");
        assert!(fifth.contains("5 times"), "{fifth}");
        assert_eq!(st.loops, 1);
        call(&mut st, &m, "bash", json!({"command": "pwd"}), ("/", false));
        assert!(call(&mut st, &m, "bash", ls, ("a", false)).0.is_some());
        assert_eq!(st.loops, 1, "one loop is counted once");
        // the next turn starts clean
        st.begin_turn();
        assert_eq!(call(&mut st, &m, "bash", json!({"command": "ls"}), ("a", false)).0, None);
    }

    #[test]
    fn a_successful_edit_makes_repeating_a_check_legitimate() {
        let m = eff(GuardrailPreset::Moderate);
        let mut st = GuardState::default();
        call(&mut st, &m, "read_file", json!({"path": "a.rs"}), ("1\tx", false));
        let test = json!({"command": "cargo test"});
        for _ in 0..6 {
            assert_eq!(call(&mut st, &m, "bash", test.clone(), ("FAILED", true)).0, None);
            assert_eq!(call(&mut st, &m, "edit_file", json!({"path": "a.rs", "old_string": "a", "new_string": "b"}), ("Edited", false)).0, None);
        }
        assert_eq!(st.loops, 0);
    }

    #[test]
    fn repeated_failure_gets_a_hint() {
        let m = eff(GuardrailPreset::Moderate);
        let mut st = GuardState::default();
        let c = json!({"command": "cargo build"});
        assert_eq!(call(&mut st, &m, "bash", c.clone(), ("error", true)).1, None);
        call(&mut st, &m, "bash", json!({"command": "pwd"}), ("/", false));
        let hint = call(&mut st, &m, "bash", c, ("error", true)).1.expect("second identical failure");
        assert!(hint.contains("failed twice"));
        // a refusal by the guard says nothing about the tool and gets no extra hint
        let (d, n) = call(&mut st, &m, "edit_file", json!({"path": "u.rs", "old_string": "a", "new_string": "b"}), ("", false));
        assert!(d.is_some() && n.is_none());
    }

    #[test]
    fn basic_never_interferes() {
        let b = eff(GuardrailPreset::Basic);
        let mut st = GuardState::default();
        let ls = json!({"command": "ls"});
        for _ in 0..8 {
            assert!(matches!(before_call(&mut st, &b, "bash", &ls), Verdict::Allow));
            assert_eq!(after_call(&mut st, &b, "bash", true, "boom"), None);
        }
        for input in [
            json!({"path": "unread.rs", "old_string": "a", "new_string": "b"}),
            json!({"path": "../../x", "old_string": "a", "new_string": "b"}),
        ] {
            assert!(matches!(before_call(&mut st, &b, "edit_file", &input), Verdict::Allow));
            assert_eq!(after_call(&mut st, &b, "edit_file", true, "old_string was not found in the file"), None);
        }
        let huge = json!({"path": "x", "content": "x".repeat(MAX_WRITE_BYTES * 2)});
        assert!(matches!(before_call(&mut st, &b, "write_file", &huge), Verdict::Allow));
        assert!(matches!(before_call(&mut st, &b, "list_dir", &Value::String(r#"{"path": "."}"#.into())), Verdict::Allow));
        assert_eq!(st.loops, 0);
        let long = "x".repeat(100_000);
        assert_eq!(clip_result(&b, long.clone()), long);
    }

    #[test]
    fn clip_keeps_head_and_tail() {
        let mut m = eff(GuardrailPreset::Moderate);
        m.compaction.tool_result_chars = 1000;
        let text = format!("HEAD{}TAIL", "m".repeat(5000));
        let out = clip_result(&m, text.clone());
        assert!(out.starts_with("HEAD") && out.ends_with("TAIL"), "{out}");
        assert!(out.contains("bytes omitted"));
        assert!(out.len() < 1100);
        let short = "short".to_string();
        assert_eq!(clip_result(&m, short.clone()), short);
        // multi-byte text is cut on character boundaries, and counted in characters
        let wide = "é".repeat(900);
        assert_eq!(clip_result(&m, wide.clone()), wide, "900 chars fit in 1000");
        let wide = "日本語".repeat(1000);
        let out = clip_result(&m, wide);
        assert!(out.contains("bytes omitted") && out.starts_with('日'));
        // High has its own limit
        let mut h = eff(GuardrailPreset::High);
        h.compaction.tool_result_chars = 20_000;
        let t = "x".repeat(15_000);
        assert_eq!(clip_result(&h, t.clone()), t);
    }

    #[test]
    fn counters_feed_the_stats() {
        let m = eff(GuardrailPreset::Moderate);
        let mut st = GuardState::default();
        call(&mut st, &m, "read_file", json!({"path": "a"}), ("1\tx", false));
        call(&mut st, &m, "bash", json!({"command": "false"}), ("exit 1", true));
        // unparsable arguments: `before_call` is skipped by the chat loop but it was a failed call
        assert_eq!(after_call(&mut st, &m, "bash", true, "invalid JSON arguments"), None);
        let s = take_stats(&mut st, true);
        assert_eq!((s.turns, s.failed_turns, s.tool_calls, s.tool_errors, s.loops), (1, 1, 3, 2, 0));
        st.begin_turn();
        let s = take_stats(&mut st, false);
        assert_eq!((s.failed_turns, s.tool_calls, s.tool_errors), (0, 0, 0));
    }
}
