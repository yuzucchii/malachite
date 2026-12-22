//! Pure (gpui-free) view-models: message → timeline rows, trajectory
//! extraction, tool input summaries, diff rows and small formatting helpers.
//! Everything here is unit tested.

use mlc_protocol::timeline::{Segment, Slice, project};
use mlc_protocol::*;
use mlc_ui_kit::DiffLineKind;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};

// ───────────────────────────── timeline rows ─────────────────────────────

/// Stable identity of a timeline row (used to diff row lists and keep the
/// virtual list's measured heights / scroll anchor).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RowKey {
    /// "Load older messages" / "Beginning of the conversation".
    Top,
    /// Author + time line of a segment: the message, and how many segments of it stand above (0: it begins here).
    Header(MessageId, u32),
    /// A part of a message, or a piece of its text: `(message, part, piece)`, see [`Slice`]. The segment is left out on
    /// purpose: an open tool that goes on below a newcomer is the same row, so it keeps its height and its state.
    Part(MessageId, usize, u32),
    /// Streaming indicator / failed / cancelled status after a message.
    Status(MessageId),
    /// Placeholder when the room has no messages.
    Empty,
}

/// How a message part is rendered in the timeline.
#[derive(Clone, Debug, PartialEq)]
pub enum PartRow {
    /// Markdown text.
    Text,
    /// Collapsible reasoning; `streaming` while the message is still streaming
    /// and this is its last part.
    Reasoning { streaming: bool },
    /// Compact tool call row with its matched result (if any).
    ToolCall { result: Option<(usize, usize)>, running: bool },
    /// A tool result whose call was not found.
    OrphanToolResult,
    /// "Context injected · N tokens".
    Context,
    /// Commit row.
    Commit,
    /// Permission card.
    Permission,
    /// Token usage footer.
    Usage,
    /// A file: image preview, highlighted text or a download link (`attachment`).
    Attachment,
    /// Two or more images that follow each other in one message, drawn as one wrapped grid. `parts` are their part
    /// indices (the row's own `part_ix` is the first).
    ImageGrid { parts: Vec<usize> },
    /// A plan, question or skill-grant card. The part is a pointer (`Part::Decision`): the card itself is read
    /// from the store by id when the row is drawn, so it survives restarts and shows its live state.
    Decision,
}

/// Status line after a message.
#[derive(Clone, Debug, PartialEq)]
pub enum StatusRow {
    Streaming,
    Failed(String),
    Cancelled,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RowKind {
    Top { has_more: bool, loading: bool },
    Header { msg_ix: usize, author: Author, created_ms: Millis },
    Part { msg_ix: usize, part_ix: usize, row: PartRow },
    Status { msg_ix: usize, status: StatusRow },
    Empty,
}

/// One row of the chat timeline. Rows reference messages by index into the
/// room's message slice (they are rebuilt whenever the store changes).
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub key: RowKey,
    /// Cheap content fingerprint: a change means the row must be re-measured.
    pub version: u64,
    pub kind: RowKind,
    /// What a `Part` row draws of its part (`None` for the other rows).
    pub slice: Option<Slice>,
}

impl Row {
    fn new(key: RowKey, version: u64, kind: RowKind) -> Self { Self { key, version, kind, slice: None } }
}

/// A number for `(part, piece)`, unique in its message (element ids, the markdown cache). The part itself when it is whole.
pub fn slice_ix(slice: &Slice) -> usize { slice.part | ((slice.piece as usize) << 32) }

/// Messages by the same author within this window are grouped (no header).
pub const GROUP_WINDOW_MS: u64 = 5 * 60 * 1000;

fn fingerprint(f: impl FnOnce(&mut DefaultHasher)) -> u64 {
    let mut h = DefaultHasher::new();
    f(&mut h);
    h.finish()
}

fn status_tag(s: &MessageStatus) -> u8 {
    match s {
        MessageStatus::Streaming => 0,
        MessageStatus::Complete => 1,
        MessageStatus::Failed { .. } => 2,
        MessageStatus::Cancelled => 3,
    }
}

fn resolution_tag(r: &PermissionResolution) -> u8 {
    match r {
        PermissionResolution::Pending => 0,
        PermissionResolution::Allowed { scope } => 10 + *scope as u8,
        PermissionResolution::Denied { .. } => 1,
    }
}

/// Map every `ToolResult` call id to its location `(msg_ix, part_ix)`.
pub fn tool_results(messages: &[Message]) -> HashMap<&str, (usize, usize)> {
    let mut out = HashMap::new();
    for (mi, m) in messages.iter().enumerate() {
        for (pi, p) in m.parts.iter().enumerate() {
            if let Part::ToolResult { call_id, .. } = p {
                out.insert(call_id.as_str(), (mi, pi));
            }
        }
    }
    out
}

/// All `ToolCall` ids present in `messages`.
fn tool_call_ids(messages: &[Message]) -> std::collections::HashSet<&str> {
    messages
        .iter()
        .flat_map(|m| m.parts.iter())
        .filter_map(|p| match p {
            Part::ToolCall { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect()
}

/// Map one part (or a piece of a text) to its row model (`None` = no row, e.g. empty text or a
/// tool result rendered together with its call). `live`: it stands where the turn is running; everything above that
/// is history and shows no work in progress.
pub fn part_row(
    message: &Message,
    slice: &Slice,
    live: bool,
    results: &HashMap<&str, (usize, usize)>,
    calls: &std::collections::HashSet<&str>,
) -> Option<PartRow> {
    let part = message.parts.get(slice.part)?;
    let is_last = slice.part + 1 == message.parts.len();
    Some(match part {
        Part::Text { text } => {
            if slice.text(text).trim().is_empty() {
                return None;
            }
            PartRow::Text
        }
        Part::Reasoning { text } => {
            if text.is_empty() && !(live && is_last) {
                return None;
            }
            PartRow::Reasoning { streaming: live && is_last }
        }
        Part::ToolCall { call_id, .. } => {
            let result = results.get(call_id.as_str()).copied();
            PartRow::ToolCall { result, running: result.is_none() && live }
        }
        Part::ToolResult { call_id, .. } => {
            if calls.contains(call_id.as_str()) {
                return None;
            }
            PartRow::OrphanToolResult
        }
        Part::ContextInjected { .. } => PartRow::Context,
        Part::Commit { .. } => PartRow::Commit,
        Part::Permission { .. } => PartRow::Permission,
        Part::Usage { .. } => PartRow::Usage,
        Part::Attachment { .. } => PartRow::Attachment,
        Part::Decision { .. } => PartRow::Decision,
    })
}

fn part_version(messages: &[Message], msg_ix: usize, slice: &Slice, row: &PartRow) -> u64 {
    let m = &messages[msg_ix];
    let p = &m.parts[slice.part];
    fingerprint(|h| {
        match p {
            Part::Text { text } => slice.text(text).len().hash(h),
            Part::Reasoning { text } => text.len().hash(h),
            Part::ToolCall { .. } => {
                if let PartRow::ToolCall { result: Some((rm, rp)), .. } = row
                    && let Some(Part::ToolResult { output, is_error, .. }) = messages.get(*rm).and_then(|m| m.parts.get(*rp))
                {
                    output.len().hash(h);
                    is_error.hash(h);
                }
            }
            Part::Permission { request } => resolution_tag(&request.resolution).hash(h),
            Part::ToolResult { output, .. } => output.len().hash(h),
            Part::Attachment { attachment } => attachment.id.hash(h),
            // The card's own state lives in the store; the widget re-measures this row when it moves.
            Part::Decision { decision, class, .. } => (decision, class).hash(h),
            _ => {}
        }
        if let PartRow::ToolCall { running, .. } | PartRow::Reasoning { streaming: running } = row {
            running.hash(h);
        }
    })
}

/// Whether part `pi` of `m` is an image attachment.
pub fn is_image_part(m: &Message, pi: usize) -> bool {
    matches!(m.parts.get(pi), Some(Part::Attachment { attachment }) if crate::attachment::media_class(attachment) == mlc_protocol::media::MediaClass::Image)
}

/// How many image attachments follow each other in `m` from part `pi` on (0 when `pi` is not one).
pub fn image_run(m: &Message, pi: usize) -> usize { (pi..m.parts.len()).take_while(|&p| is_image_part(m, p)).count() }

/// Build the timeline rows of a room that is loaded from its beginning.
///
/// * `history` = `(has_more, loading_older)` for the top row (`None` = no top row).
pub fn build_rows(messages: &[Message], history: Option<(bool, bool)>) -> Vec<Row> {
    segment_rows(messages, &project(messages, 0), history)
}

/// The timeline rows of `segments`, which are those of `messages` (`StoreState::segments`).
///
/// The state of a turn (busy, failed, cancelled) and its work in progress are drawn in its newest segment only.
pub fn segment_rows(messages: &[Message], segments: &[Segment], history: Option<(bool, bool)>) -> Vec<Row> {
    let mut rows = Vec::with_capacity(messages.len() * 3 + 1);
    if let Some((has_more, loading)) = history {
        rows.push(Row::new(RowKey::Top, fingerprint(|h| (has_more, loading).hash(h)), RowKind::Top { has_more, loading }));
    }
    if messages.is_empty() {
        rows.push(Row::new(RowKey::Empty, 0, RowKind::Empty));
        return rows;
    }
    let results = tool_results(messages);
    let calls = tool_call_ids(messages);
    let mut above: Option<&Segment> = None;
    for seg in segments {
        let (mi, m) = (seg.msg, &messages[seg.msg]);
        let live = seg.live(messages);
        // A turn that goes on says so in a header of its own.
        let grouped = !seg.continued()
            && above.is_some_and(|a| {
                let prev = &messages[a.msg];
                prev.author == m.author
                    && m.author != Author::System
                    && seg.ms.saturating_sub(a.ms) < GROUP_WINDOW_MS
                    && a.last
                    && prev.status == MessageStatus::Complete
            });
        above = Some(seg);
        if !grouped {
            let kind = RowKind::Header { msg_ix: mi, author: m.author, created_ms: seg.ms };
            rows.push(Row::new(RowKey::Header(m.id, seg.n), 0, kind));
        }
        let mut slices = seg.slices().peekable();
        while let Some(slice) = slices.next() {
            let pi = slice.part;
            let (version, row) = if is_image_part(m, pi) {
                let mut parts = vec![pi];
                while let Some(next) = slices.next_if(|s| s.part == pi + parts.len() && is_image_part(m, s.part)) {
                    parts.push(next.part);
                }
                if parts.len() >= 2 {
                    let version = fingerprint(|h| {
                        for &p in &parts {
                            if let Part::Attachment { attachment } = &m.parts[p] {
                                attachment.id.hash(h);
                            }
                        }
                    });
                    (version, PartRow::ImageGrid { parts })
                } else {
                    (part_version(messages, mi, &slice, &PartRow::Attachment), PartRow::Attachment)
                }
            } else {
                let Some(row) = part_row(m, &slice, live, &results, &calls) else { continue };
                (part_version(messages, mi, &slice, &row), row)
            };
            let kind = RowKind::Part { msg_ix: mi, part_ix: pi, row };
            rows.push(Row { slice: Some(slice), ..Row::new(RowKey::Part(m.id, pi, slice.piece), version, kind) });
        }
        let status = match &m.status {
            _ if !seg.last => None,
            MessageStatus::Streaming => Some(StatusRow::Streaming),
            MessageStatus::Failed { error } => Some(StatusRow::Failed(error.clone())),
            MessageStatus::Cancelled => Some(StatusRow::Cancelled),
            MessageStatus::Complete => None,
        };
        if let Some(status) = status {
            let version = fingerprint(|h| status_tag(&m.status).hash(h));
            rows.push(Row::new(RowKey::Status(m.id), version, RowKind::Status { msg_ix: mi, status }));
        }
    }
    rows
}

/// Minimal edit between two row lists for `ListState::splice`:
/// returns `(old_range, new_count)` covering everything between the common
/// key prefix and the common key suffix, or `None` if the keys are identical.
pub fn row_splice(old: &[Row], new: &[Row]) -> Option<(std::ops::Range<usize>, usize)> {
    let prefix = old.iter().zip(new).take_while(|(a, b)| a.key == b.key).count();
    if prefix == old.len() && prefix == new.len() {
        return None;
    }
    let max_suffix = old.len().min(new.len()) - prefix;
    let suffix = old.iter().rev().zip(new.iter().rev()).take(max_suffix).take_while(|(a, b)| a.key == b.key).count();
    Some((prefix..old.len() - suffix, new.len() - prefix - suffix))
}

/// The edits that turn `old` into `new`, top to bottom, for `ListState::splice` (apply them from the bottom up): old rows
/// and how many new ones take their place. Rows that both have, in the same order, are in none of them. So when running
/// turns move below a newcomer, what stays keeps its measured height, and a reader above or between them stays put.
pub fn row_splices(old: &[Row], new: &[Row]) -> Vec<(std::ops::Range<usize>, usize)> {
    let Some((range, count)) = row_splice(old, new) else { return Vec::new() };
    let at = range.start;
    if range.is_empty() || count == 0 {
        return vec![(range, count)];
    }
    let place: HashMap<RowKey, usize> = new[at..at + count].iter().enumerate().map(|(i, r)| (r.key, at + i)).collect();
    let both = range.clone().filter_map(|i| Some((i, *place.get(&old[i].key)?))).collect();
    let mut edits = Vec::new();
    let (mut o, mut n) = (at, at);
    for (i, j) in longest_ascending(both).into_iter().chain([(range.end, at + count)]) {
        if i > o || j > n {
            edits.push((o..i, j - n));
        }
        (o, n) = (i + 1, j + 1);
    }
    edits
}

/// The most pairs, in their order, whose second number ascends (the first ones do).
fn longest_ascending(pairs: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    // For every length, the pair that ends such a run lowest; and for every pair the one before it in its run.
    let mut ends: Vec<usize> = Vec::new();
    let mut before: Vec<Option<usize>> = Vec::with_capacity(pairs.len());
    for (k, &(_, j)) in pairs.iter().enumerate() {
        let len = ends.partition_point(|&e| pairs[e].1 < j);
        before.push(len.checked_sub(1).map(|l| ends[l]));
        if len == ends.len() {
            ends.push(k);
        } else {
            ends[len] = k;
        }
    }
    let mut run: Vec<(usize, usize)> = std::iter::successors(ends.last().copied(), |&k| before[k]).map(|k| pairs[k]).collect();
    run.reverse();
    run
}

/// Indices (into `new`) of the rows that `edits` ([`row_splices`]) left in place but whose content version changed.
pub fn changed_after(old: &[Row], new: &[Row], edits: &[(std::ops::Range<usize>, usize)]) -> Vec<usize> {
    let mut changed = Vec::new();
    let (mut o, mut n) = (0, 0);
    for (range, count) in edits.iter().cloned().chain([(old.len()..old.len(), 0)]) {
        let kept = range.start - o;
        changed.extend((0..kept).filter(|i| old[o + i].version != new[n + i].version).map(|i| n + i));
        (o, n) = (range.end, n + kept + count);
    }
    changed
}

/// Where to move the list's scroll anchor after a splice that inserted older
/// rows right below the `Top` row while the viewport was anchored on it (the
/// virtual list leaves such an anchor in place, which would jump the view to
/// the oldest page and keep the Top row visible, cascading more loads).
/// Returns the new index of the first old row kept after the insertion.
pub fn prepend_anchor(old: &[Row], range: &std::ops::Range<usize>, count: usize, anchor_ix: usize) -> Option<usize> {
    let anchored_on_top = old.get(anchor_ix).is_some_and(|r| r.key == RowKey::Top);
    (anchored_on_top && count > 0 && range.start == anchor_ix + 1 && range.end < old.len()).then_some(range.start + count)
}

/// Indices (into `new`) of rows whose key is unchanged but whose content
/// version changed, given that `old` and `new` have identical keys.
pub fn changed_rows(old: &[Row], new: &[Row]) -> Vec<usize> {
    old.iter().zip(new).enumerate().filter(|(_, (a, b))| a.key == b.key && a.version != b.version).map(|(i, _)| i).collect()
}

// ───────────────────────────── trajectory ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolStatus {
    Running,
    Ok,
    Error,
    /// The turn ended without a result.
    NoResult,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TrajectoryKind {
    /// A human prompt (starts a turn).
    Prompt { text: String },
    Tool { call_id: String, name: String, summary: String, status: ToolStatus, output_preview: Option<String> },
    Commit { changeset: ChangesetId, summary: String, files_changed: u32 },
    Context { summary: String, tokens: u32 },
    Permission { subject: String, resolution: PermissionResolution },
    /// A turn failed or was cancelled.
    TurnEnded { failed: Option<String> },
}

#[derive(Clone, Debug, PartialEq)]
pub struct TrajectoryEntry {
    pub msg_id: MessageId,
    pub part_ix: Option<usize>,
    pub created_ms: Millis,
    pub author: Author,
    pub kind: TrajectoryKind,
}

/// Tool / commit timeline of a room, in the order the chat draws it: `segments` are those of `messages`
/// (`StoreState::segments`), so the steps of a turn that goes on below a newcomer stand below it here too.
pub fn extract_trajectory(messages: &[Message], segments: &[Segment]) -> Vec<TrajectoryEntry> {
    let results = tool_results(messages);
    let mut out = Vec::new();
    for seg in segments {
        let m = &messages[seg.msg];
        let streaming = m.status == MessageStatus::Streaming;
        let entry = |part_ix: Option<usize>, kind: TrajectoryKind| TrajectoryEntry {
            msg_id: m.id,
            part_ix,
            created_ms: seg.ms,
            author: m.author,
            kind,
        };
        if m.author == Author::Human {
            let text = m.text();
            if !text.trim().is_empty() {
                out.push(entry(None, TrajectoryKind::Prompt { text: truncate_chars(first_line(&text), 140) }));
            }
            continue;
        }
        for pi in seg.slices().map(|s| s.part) {
            let kind = match &m.parts[pi] {
                Part::ToolCall { call_id, name, input } => {
                    let (status, output_preview) = match results.get(call_id.as_str()) {
                        Some(&(rm, rp)) => match &messages[rm].parts[rp] {
                            Part::ToolResult { output, is_error, .. } => (
                                if *is_error { ToolStatus::Error } else { ToolStatus::Ok },
                                Some(truncate_chars(output.trim(), 200)),
                            ),
                            _ => (ToolStatus::NoResult, None),
                        },
                        None if streaming => (ToolStatus::Running, None),
                        None => (ToolStatus::NoResult, None),
                    };
                    TrajectoryKind::Tool {
                        call_id: call_id.clone(),
                        name: name.clone(),
                        summary: tool_input_summary(name, input),
                        status,
                        output_preview,
                    }
                }
                Part::Commit { changeset, summary, files_changed } => {
                    TrajectoryKind::Commit { changeset: *changeset, summary: summary.clone(), files_changed: *files_changed }
                }
                Part::ContextInjected { summary, tokens } => TrajectoryKind::Context { summary: summary.clone(), tokens: *tokens },
                Part::Permission { request } => TrajectoryKind::Permission {
                    subject: permission_subject_summary(&request.subject),
                    resolution: request.resolution.clone(),
                },
                _ => continue,
            };
            out.push(entry(Some(pi), kind));
        }
        match &m.status {
            _ if !seg.last => {}
            MessageStatus::Failed { error } => out.push(entry(None, TrajectoryKind::TurnEnded { failed: Some(error.clone()) })),
            MessageStatus::Cancelled => out.push(entry(None, TrajectoryKind::TurnEnded { failed: None })),
            _ => {}
        }
    }
    out
}

// ───────────────────────────── text helpers ─────────────────────────────

pub fn first_line(s: &str) -> &str {
    s.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim()
}

/// Truncate to at most `max` chars, appending `…` when cut.
pub fn truncate_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        None => s.to_string(),
        Some((i, _)) => format!("{}…", &s[..i]),
    }
}

/// A Malachite tool by its own name: Claude Code calls it `mcp__malachite__<name>`.
pub fn own_tool(name: &str) -> &str { name.strip_prefix("mcp__malachite__").unwrap_or(name) }

/// The language and program of a `run_code` call.
pub fn program_of<'a>(name: &str, input: &'a serde_json::Value) -> Option<(&'a str, &'a str)> {
    if own_tool(name) != "run_code" {
        return None;
    }
    let code = input.get("code")?.as_str().filter(|c| !c.trim().is_empty())?;
    Some((input.get("language").and_then(|v| v.as_str()).unwrap_or("code"), code))
}

/// The one line of a call. A merge that is over says what landed: its input is an id, which tells nobody anything.
pub fn tool_summary(name: &str, input: &serde_json::Value, output: Option<&str>) -> String {
    match output {
        Some(output) if own_tool(name) == "finish_merge" => truncate_chars(first_line(output), 160),
        _ => tool_input_summary(name, input),
    }
}

/// One-line human summary of a tool input: the command / path / pattern when
/// present, otherwise compact JSON.
pub fn tool_input_summary(name: &str, input: &serde_json::Value) -> String {
    if own_tool(name) == "run_code" {
        let text = |k: &str| input.get(k).and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty());
        if let Some(s) = text("title").or_else(|| text("file")).or_else(|| text("code")) {
            return truncate_chars(first_line(s), 160);
        }
    }
    if own_tool(name) == "resolve_conflict" {
        let text = |k: &str| input.get(k).and_then(|v| v.as_str()).map(|s| first_line(s.trim())).filter(|s| !s.is_empty());
        let line: Vec<&str> = [text("path"), text("why")].into_iter().flatten().collect();
        return truncate_chars(&line.join(" · "), 160);
    }
    if matches!(own_tool(name), "merge_conflicts" | "finish_merge") {
        return String::new();
    }
    const KEYS: [&str; 10] = ["command", "cmd", "file_path", "path", "pattern", "query", "url", "channel", "message", "text"];
    if let Some(obj) = input.as_object() {
        for k in KEYS {
            if let Some(v) = obj.get(k).and_then(|v| v.as_str()) {
                return truncate_chars(first_line(v), 160);
            }
        }
        if obj.is_empty() {
            return String::new();
        }
    } else if let Some(s) = input.as_str() {
        return truncate_chars(first_line(s), 160);
    } else if input.is_null() {
        return String::new();
    }
    truncate_chars(&input.to_string(), 160)
}

pub fn permission_subject_summary(subject: &PermissionSubject) -> String {
    match subject {
        PermissionSubject::Command { command, .. } => command.clone(),
        PermissionSubject::WriteOutside { path } => format!("write {}", path.display()),
        PermissionSubject::Network { host } => format!("network {host}"),
        PermissionSubject::Tool { name, input } => {
            let s = tool_input_summary(name, input);
            if s.is_empty() { name.clone() } else { format!("{name} {s}") }
        }
    }
}

/// `1834` → `1.8k`, `2_500_000` → `2.5M`.
pub fn compact_count(n: u64) -> String {
    if n < 1000 {
        n.to_string()
    } else if n < 1_000_000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    }
}

/// Relative time: `now`, `5m`, `3h`, `2d`.
pub fn relative_time(ms: Millis, now: Millis) -> String {
    let d = now.saturating_sub(ms) / 1000;
    if d < 60 {
        "now".into()
    } else if d < 3600 {
        format!("{}m", d / 60)
    } else if d < 86_400 {
        format!("{}h", d / 3600)
    } else {
        format!("{}d", d / 86_400)
    }
}

/// Local wall-clock `HH:MM` for a timestamp (UTC if the local zone is unknown).
pub fn clock_time(ms: Millis) -> String {
    let secs = (ms / 1000) as i64;
    #[cfg(unix)]
    {
        let t: libc::time_t = secs as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        // SAFETY: both pointers are valid for the duration of the call.
        let ok = unsafe { !libc::localtime_r(&t, &mut tm).is_null() };
        if ok {
            return format!("{:02}:{:02}", tm.tm_hour, tm.tm_min);
        }
    }
    utc_clock_time(secs)
}

/// `HH:MM` in UTC (the fallback when the local zone can't be resolved).
fn utc_clock_time(secs: i64) -> String {
    let day = secs.rem_euclid(86_400);
    format!("{:02}:{:02}", day / 3600, (day % 3600) / 60)
}

pub fn mode_label(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::ReadOnly => "Read-only",
        PermissionMode::WorkspaceWrite => "Workspace write",
        PermissionMode::FullAuto => "Full auto",
    }
}

/// ReadOnly → WorkspaceWrite → FullAuto → ReadOnly.
pub fn next_mode(mode: PermissionMode) -> PermissionMode {
    match mode {
        PermissionMode::ReadOnly => PermissionMode::WorkspaceWrite,
        PermissionMode::WorkspaceWrite => PermissionMode::FullAuto,
        PermissionMode::FullAuto => PermissionMode::ReadOnly,
    }
}

pub fn symbol_kind_label(kind: SymbolKind) -> &'static str {
    match kind {
        SymbolKind::Module => "mod",
        SymbolKind::Function => "fn",
        SymbolKind::Method => "method",
        SymbolKind::Struct => "struct",
        SymbolKind::Enum => "enum",
        SymbolKind::Trait => "trait",
        SymbolKind::Interface => "iface",
        SymbolKind::Class => "class",
        SymbolKind::Type => "type",
        SymbolKind::Constant => "const",
        SymbolKind::Variable => "var",
        SymbolKind::Macro => "macro",
        SymbolKind::Field => "field",
        SymbolKind::Other => "sym",
    }
}

// ───────────────────────────── diff rows ─────────────────────────────

/// Classify a unified-diff line (kit classification + `\ No newline` as meta).
pub fn classify_diff_line(line: &str) -> DiffLineKind {
    if line.starts_with('\\') {
        DiffLineKind::Meta
    } else {
        mlc_ui_kit::diff_line_kind(line)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum DiffRow {
    /// File header with change counts.
    File { path: String, kind: FileChangeKind, added: usize, removed: usize },
    /// One diff line with old/new line numbers (when inside a hunk).
    Line { text: String, kind: DiffLineKind, old: Option<u32>, new: Option<u32> },
    /// Informational line ("binary or no diff", "N more lines…").
    Note(String),
}

/// Parse `@@ -a,b +c,d @@` → `(a, c)`.
pub fn parse_hunk_header(line: &str) -> Option<(u32, u32)> {
    let rest = line.strip_prefix("@@")?.trim_start();
    let mut it = rest.split_whitespace();
    let old = it.next()?.strip_prefix('-')?;
    let new = it.next()?.strip_prefix('+')?;
    let num = |s: &str| s.split(',').next().and_then(|n| n.parse::<u32>().ok());
    Some((num(old)?, num(new)?))
}

/// Flatten file changes into renderable rows. At most `max_lines_per_file`
/// diff lines are emitted per file (0 = unlimited).
pub fn diff_rows(changes: &[FileChange], max_lines_per_file: usize) -> Vec<DiffRow> {
    let mut rows = Vec::new();
    for fc in changes {
        let diff = fc.diff.as_deref().unwrap_or("");
        let (mut added, mut removed) = (0, 0);
        for l in diff.lines() {
            match classify_diff_line(l) {
                DiffLineKind::Added => added += 1,
                DiffLineKind::Removed => removed += 1,
                _ => {}
            }
        }
        rows.push(DiffRow::File { path: fc.path.clone(), kind: fc.kind, added, removed });
        if diff.trim().is_empty() {
            rows.push(DiffRow::Note(match fc.kind {
                FileChangeKind::Removed => "file removed".into(),
                _ => "no textual diff (binary or empty)".into(),
            }));
            continue;
        }
        let (mut old_no, mut new_no): (Option<u32>, Option<u32>) = (None, None);
        let total = diff.lines().count();
        for (i, l) in diff.lines().enumerate() {
            if max_lines_per_file > 0 && i >= max_lines_per_file {
                rows.push(DiffRow::Note(format!("{} more lines…", total - i)));
                break;
            }
            let kind = classify_diff_line(l);
            let (o, n) = match kind {
                DiffLineKind::Hunk => {
                    if let Some((a, c)) = parse_hunk_header(l) {
                        old_no = Some(a);
                        new_no = Some(c);
                    }
                    (None, None)
                }
                DiffLineKind::Meta => (None, None),
                DiffLineKind::Added => {
                    let n = new_no;
                    new_no = new_no.map(|x| x + 1);
                    (None, n)
                }
                DiffLineKind::Removed => {
                    let o = old_no;
                    old_no = old_no.map(|x| x + 1);
                    (o, None)
                }
                DiffLineKind::Context => {
                    let (o, n) = (old_no, new_no);
                    old_no = old_no.map(|x| x + 1);
                    new_no = new_no.map(|x| x + 1);
                    (o, n)
                }
            };
            rows.push(DiffRow::Line { text: l.to_string(), kind, old: o, new: n });
        }
    }
    rows
}

pub fn file_change_label(kind: FileChangeKind) -> &'static str {
    match kind {
        FileChangeKind::Added => "A",
        FileChangeKind::Modified => "M",
        FileChangeKind::Removed => "D",
        FileChangeKind::Conflicted => "C",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn msg(author: Author, created_ms: u64, parts: Vec<Part>, status: MessageStatus) -> Message {
        Message {
            id: MessageId::new(),
            category: CategoryId::nil(),
            room: Room::channel(ChannelId::nil()),
            author,
            created_ms,
            parts,
            status,
            place: Default::default(),
        }
    }

    fn perm(resolution: PermissionResolution) -> PermissionRequest {
        PermissionRequest {
            id: PermissionId::new(),
            agent: AgentId::nil(),
            category: CategoryId::nil(),
            subject: PermissionSubject::Command { command: "cargo test".into(), cwd: "/tmp".into() },
            reason: "unknown".into(),
            signature: "cargo test".into(),
            resolution,
            created_ms: 0,
            deadline_ms: None,
            decided_by_timeout: false,
            recommended: None,
        }
    }

    fn agent() -> Author { Author::Agent(AgentId::nil()) }

    fn file(c: char, name: &str, mime: &str, kind: attachment::AttachmentKind) -> Part {
        Part::Attachment {
            attachment: attachment::Attachment {
                id: attachment::AttachmentId::parse(&c.to_string().repeat(64)).unwrap(),
                name: name.into(),
                size: 10,
                mime: mime.into(),
                kind,
                language: None,
            },
        }
    }

    #[test]
    fn consecutive_images_of_a_message_share_one_grid_row() {
        use attachment::AttachmentKind::{Image, Text};
        let png = |c| file(c, "a.png", "image/png", Image);
        let parts = vec![
            Part::Text { text: "look".into() },
            png('a'),
            png('b'),
            png('c'),
            png('d'),
            file('e', "notes.txt", "text/plain", Text),
            png('f'),
        ];
        let m = msg(agent(), 1_000, parts, MessageStatus::Complete);
        let rows = build_rows(std::slice::from_ref(&m), None);
        let parts: Vec<(usize, PartRow)> = rows
            .iter()
            .filter_map(|r| match &r.kind {
                RowKind::Part { part_ix, row, .. } => Some((*part_ix, row.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            parts,
            vec![
                (0, PartRow::Text),
                (1, PartRow::ImageGrid { parts: vec![1, 2, 3, 4] }),
                (5, PartRow::Attachment),
                (6, PartRow::Attachment),
            ]
        );
        let grid = rows.iter().find(|r| matches!(r.kind, RowKind::Part { row: PartRow::ImageGrid { .. }, .. })).unwrap();
        assert_eq!(grid.key, RowKey::Part(m.id, 1, 0));
        // One more image arriving into the run changes the row (it is measured again).
        let mut m2 = m.clone();
        m2.parts.insert(5, png('9'));
        let rows2 = build_rows(std::slice::from_ref(&m2), None);
        let grid2 = rows2.iter().find(|r| r.key == grid.key).unwrap();
        assert_eq!(grid2.kind, RowKind::Part { msg_ix: 0, part_ix: 1, row: PartRow::ImageGrid { parts: vec![1, 2, 3, 4, 5] } });
        assert_ne!(grid2.version, grid.version);
        assert_eq!(image_run(&m, 1), 4);
        assert_eq!(image_run(&m, 0), 0);
    }

    #[test]
    fn rows_cover_every_part_kind() {
        let human = msg(Author::Human, 1_000, vec![Part::Text { text: "hi".into() }], MessageStatus::Complete);
        let reply = msg(
            agent(),
            2_000,
            vec![
                Part::ContextInjected { summary: "repo map".into(), tokens: 100 },
                Part::Reasoning { text: "thinking".into() },
                Part::ToolCall { call_id: "c1".into(), name: "grep".into(), input: json!({"pattern": "x"}) },
                Part::ToolResult { call_id: "c1".into(), output: "a.rs:1".into(), is_error: false },
                Part::ToolResult { call_id: "orphan".into(), output: "?".into(), is_error: true },
                Part::Permission { request: perm(PermissionResolution::Pending) },
                Part::Text { text: "done".into() },
                Part::Commit { changeset: ChangesetId([1; 32]), summary: "fix".into(), files_changed: 2 },
                Part::Usage { input_tokens: 1, output_tokens: 2, cached_tokens: 0 },
            ],
            MessageStatus::Complete,
        );
        let msgs = vec![human.clone(), reply.clone()];
        let rows = build_rows(&msgs, Some((true, false)));
        let kinds: Vec<_> = rows.iter().map(|r| r.kind.clone()).collect();
        assert_eq!(kinds[0], RowKind::Top { has_more: true, loading: false });
        assert_eq!(kinds[1], RowKind::Header { msg_ix: 0, author: Author::Human, created_ms: 1_000 });
        assert_eq!(kinds[2], RowKind::Part { msg_ix: 0, part_ix: 0, row: PartRow::Text });
        assert!(matches!(kinds[3], RowKind::Header { msg_ix: 1, .. }));
        let part_rows: Vec<_> = kinds
            .iter()
            .filter_map(|k| match k {
                RowKind::Part { msg_ix: 1, part_ix, row } => Some((*part_ix, row.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            part_rows,
            vec![
                (0, PartRow::Context),
                (1, PartRow::Reasoning { streaming: false }),
                (2, PartRow::ToolCall { result: Some((1, 3)), running: false }),
                // part 3 (matched result) is folded into the call row
                (4, PartRow::OrphanToolResult),
                (5, PartRow::Permission),
                (6, PartRow::Text),
                (7, PartRow::Commit),
                (8, PartRow::Usage),
            ]
        );
        // complete messages have no status row
        assert!(!rows.iter().any(|r| matches!(r.kind, RowKind::Status { .. })));
    }

    #[test]
    fn status_rows_and_streaming() {
        let streaming = msg(
            agent(),
            0,
            vec![Part::ToolCall { call_id: "c".into(), name: "bash".into(), input: json!({"command": "ls"}) }, Part::Reasoning { text: String::new() }],
            MessageStatus::Streaming,
        );
        let rows = build_rows(std::slice::from_ref(&streaming), None);
        assert!(matches!(rows[1].kind, RowKind::Part { row: PartRow::ToolCall { result: None, running: true }, .. }));
        assert!(matches!(rows[2].kind, RowKind::Part { row: PartRow::Reasoning { streaming: true }, .. }));
        assert_eq!(rows.last().unwrap().kind, RowKind::Status { msg_ix: 0, status: StatusRow::Streaming });

        let failed = msg(agent(), 0, vec![Part::Text { text: " ".into() }], MessageStatus::Failed { error: "boom".into() });
        let rows = build_rows(&[failed], None);
        // empty text produces no row
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].kind, RowKind::Status { msg_ix: 0, status: StatusRow::Failed("boom".into()) });

        let cancelled = msg(agent(), 0, vec![], MessageStatus::Cancelled);
        let rows = build_rows(&[cancelled], None);
        assert_eq!(rows[1].kind, RowKind::Status { msg_ix: 0, status: StatusRow::Cancelled });

        assert_eq!(build_rows(&[], None)[0].kind, RowKind::Empty);
    }

    #[test]
    fn grouping_skips_headers() {
        let a = msg(Author::Human, 0, vec![Part::Text { text: "a".into() }], MessageStatus::Complete);
        let b = msg(Author::Human, 1_000, vec![Part::Text { text: "b".into() }], MessageStatus::Complete);
        let c = msg(Author::Human, 1_000 + GROUP_WINDOW_MS, vec![Part::Text { text: "c".into() }], MessageStatus::Complete);
        let rows = build_rows(&[a, b, c], None);
        let headers = rows.iter().filter(|r| matches!(r.kind, RowKind::Header { .. })).count();
        assert_eq!(headers, 2);
    }

    #[test]
    fn versions_track_content() {
        let mut m = msg(agent(), 0, vec![Part::Text { text: "a".into() }], MessageStatus::Streaming);
        let r1 = build_rows(std::slice::from_ref(&m), None);
        m.apply(&PartDelta::Text { index: 0, text: "bc".into() });
        let r2 = build_rows(std::slice::from_ref(&m), None);
        assert_eq!(row_splice(&r1, &r2), None);
        assert_eq!(changed_rows(&r1, &r2), vec![1]);

        m.apply(&PartDelta::Push { part: Part::Text { text: "x".into() } });
        // `Text` at index 1 is a different part; a new part row appears before the status
        let r3 = build_rows(std::slice::from_ref(&m), None);
        assert_eq!(row_splice(&r2, &r3), Some((2..2, 1)));

        m.status = MessageStatus::Complete;
        let r4 = build_rows(std::slice::from_ref(&m), None);
        assert_eq!(row_splice(&r3, &r4), Some((3..4, 0)));
    }

    #[test]
    fn splice_prepend_keeps_suffix() {
        let a = msg(Author::Human, 0, vec![Part::Text { text: "a".into() }], MessageStatus::Complete);
        let b = msg(agent(), 10_000_000, vec![Part::Text { text: "b".into() }], MessageStatus::Complete);
        let old = build_rows(std::slice::from_ref(&b), Some((true, false)));
        let new = build_rows(&[a, b], Some((false, false)));
        // top row key is kept, two rows inserted after it
        assert_eq!(row_splice(&old, &new), Some((1..1, 2)));
        // Anchored on the Top row: keep the previously first message in view.
        assert_eq!(prepend_anchor(&old, &(1..1), 2, 0), Some(3));
        assert_eq!(new[3].key, old[1].key);
        // Anchored further down (or at the tail): the list handles it.
        assert_eq!(prepend_anchor(&old, &(1..1), 2, 1), None);
        assert_eq!(prepend_anchor(&old, &(1..1), 2, old.len()), None);
        // Appends at the end never move the anchor.
        assert_eq!(prepend_anchor(&old, &(old.len()..old.len()), 2, 0), None);
    }

    #[test]
    fn trajectory_extraction() {
        let human = msg(Author::Human, 1, vec![Part::Text { text: "\nfix the bug\nplease".into() }], MessageStatus::Complete);
        let reply = msg(
            agent(),
            2,
            vec![
                Part::ContextInjected { summary: "map".into(), tokens: 5 },
                Part::Text { text: "ok".into() },
                Part::ToolCall { call_id: "1".into(), name: "bash".into(), input: json!({"command": "cargo test"}) },
                Part::ToolResult { call_id: "1".into(), output: "fail".into(), is_error: true },
                Part::ToolCall { call_id: "2".into(), name: "read_file".into(), input: json!({"path": "src/lib.rs"}) },
                Part::Permission { request: perm(PermissionResolution::Allowed { scope: PermissionScope::Once }) },
                Part::Commit { changeset: ChangesetId([2; 32]), summary: "c".into(), files_changed: 1 },
            ],
            MessageStatus::Failed { error: "x".into() },
        );
        let running = msg(
            agent(),
            3,
            vec![Part::ToolCall { call_id: "3".into(), name: "grep".into(), input: json!({"pattern": "foo"}) }],
            MessageStatus::Streaming,
        );
        let messages = [human, reply, running];
        let t = extract_trajectory(&messages, &project(&messages, 0));
        let kinds: Vec<_> = t.iter().map(|e| e.kind.clone()).collect();
        assert_eq!(kinds[0], TrajectoryKind::Prompt { text: "fix the bug".into() });
        assert_eq!(kinds[1], TrajectoryKind::Context { summary: "map".into(), tokens: 5 });
        assert!(matches!(&kinds[2], TrajectoryKind::Tool { name, summary, status: ToolStatus::Error, output_preview: Some(o), .. } if name == "bash" && summary == "cargo test" && o == "fail"));
        assert!(matches!(&kinds[3], TrajectoryKind::Tool { summary, status: ToolStatus::NoResult, .. } if summary == "src/lib.rs"));
        assert!(matches!(&kinds[4], TrajectoryKind::Permission { subject, resolution: PermissionResolution::Allowed { .. } } if subject == "cargo test"));
        assert!(matches!(&kinds[5], TrajectoryKind::Commit { files_changed: 1, .. }));
        assert_eq!(kinds[6], TrajectoryKind::TurnEnded { failed: Some("x".into()) });
        assert!(matches!(&kinds[7], TrajectoryKind::Tool { status: ToolStatus::Running, .. }));
        assert_eq!(t.len(), 8);
        assert_eq!(t[2].part_ix, Some(2));
    }

    /// A running turn's steps stand where the chat draws them: what it did before a newcomer above it, what is still
    /// open and what came later below it, at the time it went on.
    #[test]
    fn a_running_turns_steps_stand_in_the_order_of_the_chat() {
        let call = |id: &str| Part::ToolCall { call_id: id.into(), name: "bash".into(), input: json!({"command": id}) };
        let done = |id: &str| Part::ToolResult { call_id: id.into(), output: "ok".into(), is_error: false };
        let mut turn = msg(agent(), 1, vec![call("a"), done("a"), call("open")], MessageStatus::Streaming);
        turn.place.seq = 1;
        let mut human = msg(Author::Human, 2, vec![Part::Text { text: "and this?".into() }], MessageStatus::Complete);
        human.place.seq = 2;
        timeline::sink(&mut [&mut turn], human.place.last(), Some(Author::Human), 5, &|_| false);
        turn.parts.push(call("b"));
        let mut messages = [turn, human];
        let steps = |messages: &[Message]| -> Vec<(String, Millis)> {
            extract_trajectory(messages, &project(messages, 0))
                .into_iter()
                .map(|e| match e.kind {
                    TrajectoryKind::Tool { summary, .. } => (summary, e.created_ms),
                    TrajectoryKind::Prompt { text } => (text, e.created_ms),
                    TrajectoryKind::TurnEnded { .. } => ("ended".into(), e.created_ms),
                    other => panic!("{other:?}"),
                })
                .collect()
        };
        let own = |v: &[(&str, Millis)]| v.iter().map(|(s, ms)| (s.to_string(), *ms)).collect::<Vec<_>>();
        assert_eq!(steps(&messages), own(&[("a", 1), ("and this?", 2), ("open", 5), ("b", 5)]));
        messages[0].status = MessageStatus::Cancelled;
        assert_eq!(steps(&messages), own(&[("a", 1), ("and this?", 2), ("open", 5), ("b", 5), ("ended", 5)]), "it ends once");
    }

    #[test]
    fn tool_summaries() {
        assert_eq!(tool_input_summary("bash", &json!({"command": "ls -la\nmore"})), "ls -la");
        assert_eq!(tool_input_summary("x", &json!({"limit": 3})), "{\"limit\":3}");
        assert_eq!(tool_input_summary("x", &json!({})), "");
        assert_eq!(tool_input_summary("x", &serde_json::Value::Null), "");
        // Merges: which file and why, then what landed. Ids say nothing.
        let settled = json!({"merge": "4d2c", "path": "src/a.rs", "pick": "combined", "why": "both are needed\nmore"});
        assert_eq!(tool_input_summary("mcp__malachite__resolve_conflict", &settled), "src/a.rs · both are needed");
        let merge = json!({"merge": "4d2c"});
        assert_eq!(tool_summary("finish_merge", &merge, None), "");
        assert_eq!(tool_summary("finish_merge", &merge, Some("agent/a landed on main.\nUndo: …")), "agent/a landed on main.");
        assert_eq!(tool_summary("bash", &json!({"command": "ls"}), Some("out")), "ls");
        assert_eq!(truncate_chars("héllo", 2), "hé…");
        assert_eq!(truncate_chars("hi", 2), "hi");
        assert_eq!(compact_count(999), "999");
        assert_eq!(compact_count(1834), "1.8k");
        assert_eq!(relative_time(0, 90_000), "1m");
        assert_eq!(next_mode(PermissionMode::FullAuto), PermissionMode::ReadOnly);
        assert_eq!(next_mode(next_mode(PermissionMode::ReadOnly)), PermissionMode::FullAuto);
        assert_eq!(clock_time(0).len(), 5);
    }

    #[test]
    fn diff_classification_and_rows() {
        assert_eq!(classify_diff_line("+++ b/x"), DiffLineKind::Meta);
        assert_eq!(classify_diff_line("--- a/x"), DiffLineKind::Meta);
        assert_eq!(classify_diff_line("@@ -1,2 +1,3 @@"), DiffLineKind::Hunk);
        assert_eq!(classify_diff_line("+added"), DiffLineKind::Added);
        assert_eq!(classify_diff_line("-removed"), DiffLineKind::Removed);
        assert_eq!(classify_diff_line(" ctx"), DiffLineKind::Context);
        assert_eq!(classify_diff_line("\\ No newline at end of file"), DiffLineKind::Meta);
        assert_eq!(parse_hunk_header("@@ -10,2 +12,3 @@ fn x()"), Some((10, 12)));
        assert_eq!(parse_hunk_header("@@ -1 +1 @@"), Some((1, 1)));
        assert_eq!(parse_hunk_header("nope"), None);

        let changes = vec![
            FileChange {
                path: "a.rs".into(),
                kind: FileChangeKind::Modified,
                diff: Some("--- a/a.rs\n+++ b/a.rs\n@@ -3,3 +3,3 @@\n ctx\n-old\n+new\n ctx2".into()),
            },
            FileChange { path: "bin".into(), kind: FileChangeKind::Added, diff: None },
        ];
        let rows = diff_rows(&changes, 0);
        assert_eq!(rows[0], DiffRow::File { path: "a.rs".into(), kind: FileChangeKind::Modified, added: 1, removed: 1 });
        let lines: Vec<_> = rows
            .iter()
            .filter_map(|r| match r {
                DiffRow::Line { kind, old, new, .. } => Some((*kind, *old, *new)),
                _ => None,
            })
            .collect();
        assert_eq!(
            lines,
            vec![
                (DiffLineKind::Meta, None, None),
                (DiffLineKind::Meta, None, None),
                (DiffLineKind::Hunk, None, None),
                (DiffLineKind::Context, Some(3), Some(3)),
                (DiffLineKind::Removed, Some(4), None),
                (DiffLineKind::Added, None, Some(4)),
                (DiffLineKind::Context, Some(5), Some(5)),
            ]
        );
        assert!(matches!(&rows[8], DiffRow::File { path, .. } if path == "bin"));
        assert!(matches!(&rows[9], DiffRow::Note(_)));

        let capped = diff_rows(&changes[..1], 2);
        assert_eq!(capped.len(), 4);
        assert_eq!(capped[3], DiffRow::Note("5 more lines…".into()));
    }

    #[test]
    fn clock_displays_local_minutes_and_wraps_utc_fallback() {
        let ms = 1_735_705_800_000;
        let stamp = clock_time(ms);
        assert_eq!(stamp, clock_time(ms + 59_999));
        assert_ne!(stamp, clock_time(ms + 60_000));
        assert_eq!(utc_clock_time(86_399), "23:59");
        assert_eq!(utc_clock_time(86_400), "00:00");
    }
}
