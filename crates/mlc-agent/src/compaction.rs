//! Keeping the context small: summaries, masked tool results and a conversation that is never lost
//! (docs/specs/providers.md §9). **Owner: package CMP1 (`compaction`).**
//!
//! * Automatic compaction when the prompt passes the policy's share of the window ([`due`], [`compact`]).
//! * Micro-compaction without a model call: old tool outputs become one-line stubs ([`mask_old_tool_results`]).
//! * The rolling summary is persisted ([`StoredSummary`] through `AgentEnv::save_summary`), so after a restart the
//!   agent starts from the summary plus the last few turns instead of replaying the room ([`restore`]).
//! * The conversation itself is never deleted: it stays in the store and on screen. Only the model's view shrinks.

use crate::actor::Core;
use crate::chat::ChatState;
use crate::env::AgentCtx;
use crate::limits::Limits;
use crate::prompt::COMPACTION_PROMPT;
use crate::writer::{CancelToken, MessageWriter};
use futures::StreamExt;
use mlc_llm::{estimate_tokens, estimate_turn_tokens, ChatBackend, ChatEvent, ChatRequest, Content, LlmError, MediaInput, Role, Turn};
use mlc_protocol::{now_ms, AgentId, Author, EffectiveTuning, GuardrailPreset, Message, MessageId, Part, StoredSummary};
use std::sync::atomic::Ordering;

/// Most marks kept; older ones only make `upto` less precise (it then falls back to the previous summary's).
const MAX_MARKS: usize = 512;
/// Messages of the room history fetched on restore: enough to find where the summary ends.
const RESTORE_FETCH: u32 = 200;
/// Messages after the summary that restore turns back into turns.
const RESTORE_TAIL: usize = 40;
/// An error output longer than this is cut (never masked: the model needs to know what failed).
const ERROR_KEEP: usize = 400;
/// Output of the summary request for the Moderate preset (small models drift when asked for long text).
const MODERATE_SUMMARY_TOKENS: u32 = 1500;
const SUMMARY_TOKENS: u32 = 4096;

/// What compaction remembers between turns of one agent.
#[derive(Default)]
pub(crate) struct CompactState {
    /// Compactions since the agent started (continues from the stored summary after a restart).
    pub generation: u32,
    /// Compactions during the current turn (for `AgentStats`).
    pub this_turn: u32,
    /// Estimated tokens kept out of requests by the turn that just ended (summaries and masked results). Final
    /// after [`end_of_turn`]; the chat loop copies it into `AgentStats::saved_tokens` (read it with [`saved`]).
    pub saved_tokens: u64,
    /// Same, still being added to while the turn runs.
    turn_saved: u64,
    /// `(n, id)`: `transcript[..n]` ends with turns that are all covered by messages up to and including `id`.
    /// Lets a summary say how far it reaches (`StoredSummary::upto`) without ever touching the stored messages.
    marks: Vec<(usize, MessageId)>,
    /// How far the latest persisted summary reaches.
    upto: Option<MessageId>,
}

/// What the last turn kept out of requests (see [`CompactState::saved_tokens`]).
pub(crate) fn saved(st: &CompactState) -> u64 { st.saved_tokens }

/// Estimated tokens of turns. A file counts by its own estimate, never by its size (a screenshot is about 1,600
/// tokens to a model, not the 400,000 its base64 would suggest).
pub(crate) fn estimate_turns(turns: &[Turn]) -> u64 { turns.iter().map(|t| estimate_turn_tokens(t) as u64).sum() }

/// Most prompt tokens an agent carries into a request, whatever its window. Every step of a tool loop sends the whole
/// prompt again, so its size is the step's latency and cost: a 1M-window model at 70% would otherwise grow to 700k
/// tokens per step (one agent averaged 190k tokens a step and 17 minutes a turn without ever compacting).
pub(crate) const WORKING_SET_CAP: u64 = 128_000;

/// The prompt size at which old tool outputs are trimmed and, if that is not enough, the older part summarized:
/// the policy's share of the window, at most [`WORKING_SET_CAP`]. `0` when compaction is off.
pub(crate) fn limit(eff: &EffectiveTuning, window: u32) -> u64 {
    if !eff.compaction.enabled {
        return 0;
    }
    ((window as f64 * (eff.compaction.threshold_pct as f64 / 100.0)) as u64).min(WORKING_SET_CAP)
}

/// Is it time to compact? `est`: estimated prompt tokens of the next request.
pub(crate) fn due(eff: &EffectiveTuning, est: u64, last_prompt_tokens: u64, window: u32) -> bool {
    eff.compaction.enabled && est.max(last_prompt_tokens) > limit(eff, window)
}

/// After trimming, a summary is still needed when the prompt is above this share of [`limit`]: trimming that leaves
/// almost no room would only bring the next compaction a few steps closer.
const TRIM_ENOUGH_PCT: u64 = 75;

/// Does the prompt still need a summary after [`trim_tool_results`] took `saved` tokens out of it?
pub(crate) fn needs_summary(eff: &EffectiveTuning, est: u64, saved: u64, window: u32) -> bool {
    est.saturating_sub(saved) > limit(eff, window) * TRIM_ENOUGH_PCT / 100
}

/// Tool results that stay whole when [`trim_tool_results`] runs (the most recent ones, wherever they are).
fn kept_results(eff: &EffectiveTuning) -> usize { (eff.compaction.keep_recent_turns as usize * 2).clamp(4, 16) }

/// The cheap first step of compaction: replace every tool output but the most recent few by a one-line stub, also
/// inside the exchange that is running (a long tool loop is one exchange, so [`mask_old_tool_results`] never reaches
/// it). No model call, and the calls, ids, the agent's own text and errors (shortened) stay. Runs only when the
/// prompt is at the limit, so the prompt cache is invalidated once per trim, not on every step. Returns the estimated
/// tokens saved.
pub(crate) fn trim_tool_results(turns: &mut [Turn], eff: &EffectiveTuning) -> u64 {
    let keep = kept_results(eff);
    let total = turns.iter().flat_map(|t| t.content.iter()).filter(|c| matches!(c, Content::ToolResult { .. })).count();
    let Some(mut to_trim) = total.checked_sub(keep).filter(|n| *n > 0) else { return 0 };
    let mut names: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut saved = 0u64;
    'turns: for t in turns.iter_mut() {
        for c in &mut t.content {
            if let Content::ToolCall { call_id, name, .. } = c {
                names.insert(call_id.clone(), name.clone());
                continue;
            }
            let Content::ToolResult { call_id, output, is_error } = c else { continue };
            if to_trim == 0 {
                break 'turns;
            }
            to_trim -= 1;
            if is_stub(output) {
                continue;
            }
            let replacement = if *is_error {
                if output.len() <= ERROR_KEEP + 64 { continue; }
                clip(output, ERROR_KEEP)
            } else {
                let tool = names.get(call_id.as_str()).map(String::as_str).unwrap_or("tool");
                format!("[{tool} output omitted: {} bytes; ask again if you need it]", output.len())
            };
            if replacement.len() >= output.len() { continue; }
            saved += (estimate_tokens(output) as u64).saturating_sub(estimate_tokens(&replacement) as u64);
            *output = replacement;
        }
    }
    saved
}

/// Count what [`trim_tool_results`] kept out of the requests of this turn.
pub(crate) fn note_trimmed(st: &mut CompactState, saved: u64) { st.turn_saved = st.turn_saved.saturating_add(saved); }

fn has_result(t: &Turn) -> bool { t.content.iter().any(|c| matches!(c, Content::ToolResult { .. })) }

/// A turn that starts an exchange: the user speaking, not the results of tool calls.
pub(crate) fn starts_exchange(t: &Turn) -> bool { t.role == Role::User && !has_result(t) }

fn is_stub(output: &str) -> bool { output.starts_with('[') && output.contains(" output omitted: ") && output.ends_with("ask again if you need it]") }

/// Replace tool outputs older than the policy's `mask_after_turns` exchanges by a one-line stub (no model call).
/// An exchange is a user message and everything up to the next one, so a long tool loop is one exchange. The last
/// `mask_after_turns` exchanges (at least one: the running turn) are never touched. Call ids stay, so a call and its
/// result still pair up. Errors are only shortened. Returns the estimated tokens saved.
pub(crate) fn mask_old_tool_results(turns: &mut [Turn], eff: &EffectiveTuning) -> u64 {
    let keep = (eff.compaction.mask_after_turns as usize).max(1);
    let starts: Vec<usize> = (0..turns.len()).filter(|&i| starts_exchange(&turns[i])).collect();
    let Some(cutoff) = starts.len().checked_sub(keep).and_then(|i| starts.get(i)).copied() else { return 0 };
    let mut names: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for t in &turns[..cutoff] {
        for c in &t.content {
            if let Content::ToolCall { call_id, name, .. } = c {
                names.insert(call_id.clone(), name.clone());
            }
        }
    }
    let mut saved = 0u64;
    for t in &mut turns[..cutoff] {
        for c in &mut t.content {
            let Content::ToolResult { call_id, output, is_error } = c else { continue };
            if is_stub(output) { continue; }
            let replacement = if *is_error {
                // The slack keeps the cut idempotent: a cut output is a little longer than `ERROR_KEEP`.
                if output.len() <= ERROR_KEEP + 64 { continue; }
                clip(output, ERROR_KEEP)
            } else {
                let tool = names.get(call_id.as_str()).map(String::as_str).unwrap_or("tool");
                format!("[{tool} output omitted: {} bytes; ask again if you need it]", output.len())
            };
            if replacement.len() >= output.len() { continue; }
            saved += (estimate_tokens(output) as u64).saturating_sub(estimate_tokens(&replacement) as u64);
            *output = replacement;
        }
    }
    saved
}

/// Put the summary where the model reads it first: into the first user turn, or as a user turn of its own.
/// Returns how many turns that added.
fn prepend_summary(turns: &mut Vec<Turn>, text: String) -> usize {
    match turns.first_mut() {
        Some(first) if starts_exchange(first) => {
            first.content.insert(0, Content::Text { text: format!("{text}\n\n") });
            0
        }
        _ => {
            turns.insert(0, Turn::user(text));
            1
        }
    }
}

/// Does the first line of `m` say what the running turn was asked? (`Shared::task` holds the label of the input.)
fn answers_current_input(core: &Core, m: &Message, me: AgentId) -> bool {
    if m.author == Author::Agent(me) { return false; }
    if core.shared.input.lock().is_some_and(|id| id == m.id) { return true; }
    let Some(task) = core.shared.task.lock().clone() else { return false };
    let text = m.text();
    let line = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    !task.is_empty() && (line == task || task.strip_suffix('…').is_some_and(|p| line.starts_with(p)))
}

/// Load the persisted summary and the turns after it into a fresh transcript. `Some`: the transcript is ready and
/// the raw history must not be loaded (these are the messages that were read). The stored messages are only read.
pub(crate) async fn restore(core: &Core, st: &mut ChatState, ctx: &AgentCtx) -> Option<Vec<Message>> {
    let summary = match core.env.load_summary(ctx).await {
        Ok(Some(s)) if !s.text.trim().is_empty() => s,
        Ok(_) => return None,
        Err(e) => {
            tracing::warn!("loading the summary failed: {e:#}");
            return None;
        }
    };
    let history = match core.env.history(ctx, ctx.room, RESTORE_FETCH).await {
        Ok(h) => h,
        Err(e) => {
            // The summary alone beats raw history of unknown extent; the room is untouched either way.
            tracing::warn!("loading history after the summary failed: {e:#}");
            Vec::new()
        }
    };
    // Position first: ULIDs made in the same millisecond are not ordered, the store's order is.
    let mut after: Vec<Message> = match summary.upto {
        Some(u) => match history.iter().position(|m| m.id == u) {
            Some(i) => history[i + 1..].to_vec(),
            None => history.iter().filter(|m| m.id > u).cloned().collect(),
        },
        None => history.clone(),
    };
    // The message that started this turn is added by the loop itself.
    if after.last().is_some_and(|m| answers_current_input(core, m, ctx.agent)) {
        after.pop();
    }
    let notices = core.env.notices_taken(ctx).await;
    after.drain(..after.len().saturating_sub(RESTORE_TAIL));
    let mut turns: Vec<Turn> = Vec::new();
    let mut ends: Vec<(usize, MessageId)> = Vec::new();
    let told = crate::chat::told_in_order(&after, ctx.agent);
    let mut newest = 0;
    for (i, t) in told.iter().enumerate() {
        crate::chat::message_turns(t.message(&after), t.continued, ctx.agent, crate::prompt::is_coordinator(ctx), &notices, &mut turns);
        newest = newest.max(t.msg);
        // A summary reaches up to a message only when nothing of an earlier one comes further below.
        if told[i + 1..].iter().all(|later| later.msg > newest) {
            ends.push((turns.len(), after[newest].id));
        }
    }
    let added = prepend_summary(&mut turns, summary.text.clone());
    st.transcript = turns;
    st.last_prompt_tokens = 0;
    st.compaction.generation = summary.generation;
    st.compaction.upto = summary.upto;
    st.compaction.marks = ends.into_iter().map(|(n, id)| (n + added, id)).collect();
    Some(history)
}

/// After a turn: mask old results, count what was saved, remember how far the transcript reaches into the room.
/// (The summary itself was persisted by [`compact`] when it was made.)
pub(crate) async fn end_of_turn(core: &Core, st: &mut ChatState, eff: &EffectiveTuning) {
    let refs = std::mem::take(&mut st.media_refs);
    stub_old_media(&mut st.transcript, |m| refs.get(&crate::tools::perceive::media_key(m)).cloned());
    let masked = mask_old_tool_results(&mut st.transcript, eff);
    let c = &mut st.compaction;
    c.saved_tokens = std::mem::take(&mut c.turn_saved).saturating_add(masked);

    // Everything up to this id is in the transcript. With nothing waiting that is this turn's own message; with
    // inputs queued, messages written meanwhile may still be unread, so only the input of this turn counts.
    let id = if core.shared.pending.load(Ordering::SeqCst) == 0 {
        *core.shared.current.lock()
    } else {
        *core.shared.input.lock()
    };
    let len = st.transcript.len();
    if let Some(id) = id {
        c.marks.retain(|(n, _)| *n < len);
        c.marks.push((len, id));
        if c.marks.len() > MAX_MARKS {
            c.marks.remove(0);
        }
    }
}

/// Files the model saw this turn become one-line notes: a file is shown in the turn it arrives in and never sent
/// again (docs/specs/capabilities.md section 5). `reopen` says how to look at one again ("read_file attachment:att_…").
pub(crate) fn stub_old_media(turns: &mut [Turn], reopen: impl Fn(&MediaInput) -> Option<String>) -> usize {
    note_media(turns, |m| Some(crate::tools::perceive::stub(m, reopen(m).as_deref())))
}

/// Files become the note `note` gives for them (`None`: the file stays); returns how many did. A note joins the text or
/// result right before it, so the turns keep their shape.
pub(crate) fn note_media(turns: &mut [Turn], mut note: impl FnMut(&MediaInput) -> Option<String>) -> usize {
    let mut n = 0;
    for t in turns.iter_mut() {
        if !t.content.iter().any(|c| matches!(c, Content::Media(_))) {
            continue;
        }
        let mut out: Vec<Content> = Vec::with_capacity(t.content.len());
        for c in std::mem::take(&mut t.content) {
            let written = match &c {
                Content::Media(m) => note(m),
                _ => None,
            };
            let Some(note) = written else {
                out.push(c);
                continue;
            };
            n += 1;
            match out.last_mut() {
                Some(Content::Text { text }) | Some(Content::ToolResult { output: text, .. }) => {
                    text.push_str(if text.is_empty() { "" } else { "\n" });
                    text.push_str(&note);
                }
                _ => out.push(Content::Text { text: note }),
            }
        }
        t.content = out;
    }
    n
}

fn render_turns(turns: &[Turn]) -> String {
    let mut out = String::new();
    for t in turns {
        let who = match t.role {
            Role::User => "USER",
            Role::Assistant => "ASSISTANT",
        };
        for c in &t.content {
            match c {
                Content::Text { text } => out.push_str(&format!("{who}: {text}\n\n")),
                Content::Reasoning { .. } => {}
                Content::ToolCall { name, arguments, .. } => {
                    out.push_str(&format!("{who} called {name}({})\n\n", clip(arguments, 1500)));
                }
                Content::ToolResult { output, is_error, .. } => {
                    out.push_str(&format!("TOOL RESULT{}: {}\n\n", if *is_error { " (error)" } else { "" }, clip(output, 2000)));
                }
                Content::Media(m) => out.push_str(&format!("{who}: [{} {}]\n\n", crate::tools::perceive::kind_word(&m.mime, &m.name), m.name)),
            }
        }
    }
    out
}

pub(crate) fn clip(s: &str, max: usize) -> String {
    if s.len() <= max { return s.to_string(); }
    let mut cut = max;
    while !s.is_char_boundary(cut) { cut -= 1; }
    format!("{}… [{} bytes clipped]", &s[..cut], s.len() - cut)
}

/// Cut the middle out of a conversation that is too long to summarize whole: its start holds the owner's request (or the
/// summary before this one), and its end is what the agent goes on from, so that gets the larger share.
fn clip_middle(s: &str, max: usize) -> String {
    if s.len() <= max { return s.to_string(); }
    let mut head = max / 3;
    while !s.is_char_boundary(head) { head -= 1; }
    let mut tail = s.len() - (max - max / 3);
    while !s.is_char_boundary(tail) { tail += 1; }
    format!("{}\n\n… [{} bytes of the conversation left out] …\n\n{}", &s[..head], tail - head, &s[tail..])
}

/// Where to cut: everything before the returned index is summarized, the rest stays. Never inside a tool call and
/// its results (a result turn is never first), at least `min_older` estimated tokens before the cut, and the last
/// `keep_recent` exchanges stay whole. When that leaves nothing to summarize while the prompt is over the threshold
/// anyway (few huge exchanges, or one long tool loop), the older half goes instead: an overflowing request helps no
/// one, but the last exchange always stays.
fn choose_split(turns: &[Turn], keep_recent: u8, min_older: u64) -> Option<usize> {
    let n = turns.len();
    if n < 3 { return None; }
    let starts: Vec<usize> = (0..n).filter(|&i| starts_exchange(&turns[i])).collect();
    let big_enough = |s: usize| estimate_turns(&turns[..s]) >= min_older;
    let keep = (keep_recent as usize).max(1);
    if starts.len() > keep {
        let s = starts[starts.len() - keep];
        if big_enough(s) { return Some(s); }
    }
    let cap = match starts.last() {
        Some(&last) if last >= 1 => last,
        _ => n - 2,
    };
    let valid = |s: usize| s >= 1 && s <= cap && s < n && !has_result(&turns[s]);
    let mid = n / 2;
    let nearest = (0..n).flat_map(|d| [mid.checked_sub(d), mid.checked_add(d)]).flatten().find(|&s| valid(s));
    if let Some(s) = nearest.filter(|&s| big_enough(s)) { return Some(s); }
    (1..=cap.min(n - 1)).rev().find(|&s| valid(s)).filter(|&s| big_enough(s))
}

/// The system prompt of the summary request. Small models drift when asked for long prose, so Moderate gets a
/// stricter variant.
fn summary_prompt(eff: &EffectiveTuning) -> String {
    match eff.preset {
        GuardrailPreset::Moderate => format!(
            "{COMPACTION_PROMPT}\n\nBe strict: bullet points only, at most 400 words, no preamble. Leave out anything the agent can read again from the files or the repository."
        ),
        _ => COMPACTION_PROMPT.to_string(),
    }
}

/// Summarize the older part of the transcript into one turn (the policy's `keep_recent_turns` exchanges at the end
/// stay), and persist the summary so a restart continues from it. The messages in the store are never touched.
/// `Err(())` = cancelled. `Ok(false)` = nothing to compact.
pub(crate) async fn compact(core: &Core, st: &mut ChatState, w: &mut MessageWriter, window: u32, cancel: &CancelToken, eff: &EffectiveTuning) -> Result<bool, ()> {
    let min_older = (window as u64 / 20).max(1);
    let Some(split) = choose_split(&st.transcript, eff.compaction.keep_recent_turns, min_older) else { return Ok(false) };
    let replaced = estimate_turns(&st.transcript[..split]);

    let rendered = render_turns(&st.transcript[..split]);
    let max_bytes = (window as usize).saturating_mul(2).max(4000);
    // The summarizing model: `compaction.model` names another provider and model, but only the agent's own backend
    // is reachable from here, so that is the one used (the daemon resolves a separate model when it can).
    if let Some(m) = &eff.compaction.model {
        tracing::debug!("summarizing with the agent's own model; {m} is not reachable from the agent");
    }
    let model = core.shared.info.lock().spec.model.clone();
    let max_output = if eff.preset == GuardrailPreset::Moderate { MODERATE_SUMMARY_TOKENS } else { SUMMARY_TOKENS };
    let request = |max_bytes: usize| ChatRequest {
        model: model.clone(),
        system: summary_prompt(eff),
        turns: vec![Turn::user(format!("Summarize this conversation so far:\n\n{}", clip_middle(&rendered, max_bytes)))],
        tools: vec![],
        reasoning_effort: None,
        max_output_tokens: Some(max_output),
        session_key: None,
        extras: Default::default(),
    };
    let summary = tokio::select! {
        r = async {
            match summarize(&*st.backend, &mut st.limits, request(max_bytes), core).await {
                // The estimate was too low for this text or this model: a shorter look beats losing all of it.
                Err(LlmError::ContextOverflow(_)) => summarize(&*st.backend, &mut st.limits, request(max_bytes / 4), core).await,
                r => r,
            }
        } => r,
        _ = cancel.cancelled() => return Err(()),
    };
    let (summary, real) = match summary {
        Ok(s) if !s.trim().is_empty() => (s, true),
        Ok(_) => ("(The earlier part of the conversation was dropped to fit the context window.)".to_string(), false),
        Err(e) => {
            tracing::warn!("summarizing failed: {e}");
            ("(The earlier part of the conversation was dropped to fit the context window.)".to_string(), false)
        }
    };
    let text = format!("[Summary of the earlier conversation, compacted to fit the context window]\n{}", summary.trim());
    let tokens = estimate_tokens(&text);

    // How far the summary reaches: the last message whose turns all lie before the cut.
    let c = &mut st.compaction;
    let upto = c.marks.iter().rev().find(|(n, _)| *n <= split).map(|(_, id)| *id).or(c.upto);
    let mut rest: Vec<Turn> = st.transcript.split_off(split);
    let added = prepend_summary(&mut rest, text.clone());
    st.transcript = rest;
    c.marks = c.marks.iter().filter(|(n, _)| *n > split).map(|(n, id)| (n - split + added, *id)).collect();
    st.last_prompt_tokens = 0;
    c.generation += 1;
    c.this_turn += 1;
    c.turn_saved = c.turn_saved.saturating_add(replaced.saturating_sub(tokens as u64));
    let generation = c.generation;
    if real {
        c.upto = upto;
    }
    w.push(Part::ContextInjected { summary: format!("Compacted {split} earlier turns into a summary"), tokens });

    // A placeholder is not worth keeping: the previous stored summary plus the turns after it say more.
    if real {
        let stored = StoredSummary { upto, text, tokens, replaced_tokens: replaced, created_ms: now_ms(), generation };
        if let Err(e) = core.env.save_summary(&core.ctx(), stored).await {
            tracing::warn!("saving the summary failed: {e:#}");
        }
    }
    Ok(true)
}

async fn summarize(backend: &dyn ChatBackend, limits: &mut Limits, req: ChatRequest, core: &Core) -> Result<String, LlmError> {
    let provider = backend.provider();
    let mut stream = backend.stream(req).await?;
    let mut out = String::new();
    while let Some(ev) = stream.next().await {
        match ev? {
            ChatEvent::TextDelta { text } => out.push_str(&text),
            ChatEvent::Usage(u) => core.add_usage(u.input_tokens, u.output_tokens),
            // The summary is a request like any other: its cost and windows are booked, and a window at its limit
            // turns the next refusal into a hold.
            ChatEvent::Meter(meter) => {
                limits.observe(&provider, &meter);
                core.env.record_meter(&core.ctx(), meter).await;
            }
            ChatEvent::Done { .. } => break,
            _ => {}
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str, name: &str) -> Turn {
        Turn { role: Role::Assistant, content: vec![Content::ToolCall { call_id: id.into(), name: name.into(), arguments: "{}".into() }] }
    }
    fn result(id: &str, output: &str, is_error: bool) -> Turn {
        Turn { role: Role::User, content: vec![Content::ToolResult { call_id: id.into(), output: output.into(), is_error }] }
    }
    /// One exchange: the user asks, the assistant runs `tools` tools (each with a big result) and answers.
    fn exchange(turns: &mut Vec<Turn>, tag: &str, tools: usize) {
        turns.push(Turn::user(format!("{tag}: please do the thing {}", "x".repeat(200))));
        for i in 0..tools {
            turns.push(call(&format!("{tag}{i}"), "read_file"));
            turns.push(result(&format!("{tag}{i}"), &"data ".repeat(200), false));
        }
        turns.push(Turn::assistant(format!("{tag}: done")));
    }
    fn eff(mask_after: u8, keep: u8) -> EffectiveTuning {
        let mut e = EffectiveTuning::default();
        e.compaction.mask_after_turns = mask_after;
        e.compaction.keep_recent_turns = keep;
        e
    }
    fn outputs(turns: &[Turn]) -> Vec<(String, String)> {
        turns.iter().flat_map(|t| t.content.iter()).filter_map(|c| match c {
            Content::ToolResult { call_id, output, .. } => Some((call_id.clone(), output.clone())),
            _ => None,
        }).collect()
    }

    /// The conversation used to be cut to the 30,000 bytes of a tool result before it was summarized, whatever the window.
    #[test]
    fn a_long_conversation_is_cut_in_the_middle_at_the_size_asked_for() {
        assert_eq!(clip_middle("short", 100), "short");
        let long = format!("REQUEST {} LATEST", "é".repeat(200_000));
        let cut = clip_middle(&long, 90_000);
        assert!(cut.starts_with("REQUEST ") && cut.ends_with(" LATEST") && cut.contains("left out"), "{}", &cut[..40]);
        assert!((89_900..90_200).contains(&cut.len()), "{}", cut.len());
    }

    #[test]
    fn split_never_separates_a_call_from_its_results_and_keeps_the_recent_exchanges() {
        let mut turns = vec![];
        for tag in ["a", "b", "c", "d", "e"] { exchange(&mut turns, tag, 2); }
        for keep in 1..=4u8 {
            let s = choose_split(&turns, keep, 1).expect("a split");
            assert!(!has_result(&turns[s]), "keep {keep}: cut before a result at {s}");
            assert!(starts_exchange(&turns[s]), "keep {keep}: cut inside an exchange at {s}");
            let kept = turns[s..].iter().filter(|t| starts_exchange(t)).count();
            assert_eq!(kept, keep as usize);
        }
        // Whatever the fallback picks, a result never leads and the last exchange stays.
        for keep in [8u8, 10] {
            let s = choose_split(&turns, keep, 1).expect("fallback split");
            assert!(!has_result(&turns[s]));
            assert!(s <= turns.iter().rposition(starts_exchange).unwrap());
        }
    }

    #[test]
    fn one_long_tool_loop_can_still_be_compacted() {
        let mut turns = vec![];
        exchange(&mut turns, "only", 30);
        let s = choose_split(&turns, 4, 1).expect("the older half of a single exchange");
        assert!(s >= 1 && s < turns.len() - 1);
        assert!(!has_result(&turns[s]), "a result is never first");
        // Every cut point tried across a loop of any length is safe.
        for tools in 1..12 {
            let mut t = vec![];
            exchange(&mut t, "x", tools);
            if let Some(s) = choose_split(&t, 1, 1) { assert!(!has_result(&t[s]) && s < t.len()); }
        }
    }

    #[test]
    fn nothing_to_summarize_when_the_older_part_is_small() {
        let mut turns = vec![Turn::user("hi"), Turn::assistant("hello")];
        exchange(&mut turns, "b", 0);
        exchange(&mut turns, "c", 0);
        assert_eq!(choose_split(&turns, 1, 1_000_000), None);
        assert_eq!(choose_split(&turns[..2], 1, 1), None, "fewer than three turns");
    }

    #[test]
    fn masking_stubs_old_outputs_keeps_ids_and_the_recent_window() {
        let mut turns = vec![];
        for tag in ["a", "b", "c", "d"] { exchange(&mut turns, tag, 1); }
        let before = outputs(&turns);
        let saved = mask_old_tool_results(&mut turns, &eff(2, 4));
        let after = outputs(&turns);
        assert!(saved > 0);
        assert_eq!(before.iter().map(|(i, _)| i).collect::<Vec<_>>(), after.iter().map(|(i, _)| i).collect::<Vec<_>>(), "call ids intact");
        assert_eq!(after[0].1, "[read_file output omitted: 1000 bytes; ask again if you need it]");
        assert!(is_stub(&after[1].1));
        assert_eq!(after[2], before[2], "the last two exchanges are untouched");
        assert_eq!(after[3], before[3]);
        // Calls are untouched, and a second pass does nothing.
        assert!(turns.iter().any(|t| matches!(&t.content[0], Content::ToolCall { call_id, name, .. } if call_id == "a0" && name == "read_file")));
        assert_eq!(mask_old_tool_results(&mut turns, &eff(2, 4)), 0);
        assert_eq!(outputs(&turns), after);
    }

    #[test]
    fn masking_shortens_errors_without_hiding_them_and_ignores_unknown_calls() {
        let long_error = format!("error: {}", "boom ".repeat(400));
        let mut turns = vec![Turn::user("one"), call("e1", "bash"), result("e1", &long_error, true), result("ghost", &"z".repeat(500), false)];
        exchange(&mut turns, "b", 0);
        let saved = mask_old_tool_results(&mut turns, &eff(1, 4));
        assert!(saved > 0);
        let out = outputs(&turns);
        assert!(out[0].1.starts_with("error: boom") && out[0].1.len() < long_error.len() && !is_stub(&out[0].1), "{}", out[0].1);
        assert!(out[1].1.starts_with("[tool output omitted: 500 bytes"), "{}", out[1].1);
        assert_eq!(mask_old_tool_results(&mut turns, &eff(1, 4)), 0, "idempotent");
    }

    #[test]
    fn masking_never_touches_the_running_exchange() {
        let mut turns = vec![];
        exchange(&mut turns, "a", 3);
        let before = turns.clone();
        // Even a policy of zero keeps the exchange that is running.
        assert_eq!(mask_old_tool_results(&mut turns, &eff(0, 4)), 0);
        assert_eq!(turns, before);
    }

    #[test]
    fn due_follows_enabled_and_threshold() {
        let mut e = EffectiveTuning::default();
        e.compaction.threshold_pct = 50;
        assert!(!due(&e, 4_999, 0, 10_000));
        assert!(due(&e, 5_001, 0, 10_000));
        assert!(due(&e, 10, 5_001, 10_000), "the provider's own count wins when larger");
        e.compaction.enabled = false;
        assert!(!due(&e, 1_000_000, 1_000_000, 10_000));
    }

    #[test]
    fn a_big_window_does_not_mean_a_big_prompt() {
        let mut e = EffectiveTuning::default();
        e.compaction.threshold_pct = 70;
        assert_eq!(limit(&e, 100_000), 70_000, "small windows keep their share");
        assert_eq!(limit(&e, 1_000_000), WORKING_SET_CAP, "a 1M window would have waited for 700k tokens");
        assert!(due(&e, WORKING_SET_CAP + 1, 0, 1_000_000));
        assert!(!due(&e, WORKING_SET_CAP - 1, 0, 1_000_000));
        // Trimming that leaves room skips the summary; trimming that leaves almost none does not.
        assert!(!needs_summary(&e, WORKING_SET_CAP + 10, WORKING_SET_CAP / 2, 1_000_000));
        assert!(needs_summary(&e, WORKING_SET_CAP + 10, 100, 1_000_000));
        assert!(needs_summary(&e, u64::MAX / 2, WORKING_SET_CAP, 1_000_000), "a context overflow always summarizes");
    }

    #[test]
    fn trimming_reaches_into_the_running_tool_loop_and_keeps_the_latest_results() {
        let mut turns = vec![];
        exchange(&mut turns, "old", 2);
        exchange(&mut turns, "loop", 30);
        let e = eff(6, 4); // keeps 8 results
        let before = outputs(&turns);
        let saved = trim_tool_results(&mut turns, &e);
        let after = outputs(&turns);
        assert!(saved > 0);
        assert_eq!(before.len(), after.len());
        assert_eq!(before.iter().map(|(i, _)| i).collect::<Vec<_>>(), after.iter().map(|(i, _)| i).collect::<Vec<_>>(), "call ids intact");
        let kept = after.len() - 8;
        assert!(after[..kept].iter().all(|(_, o)| is_stub(o)), "everything but the last 8 is a stub");
        assert_eq!(after[kept..], before[kept..], "the latest results stay whole, in the running loop too");
        assert!(after[0].1.starts_with("[read_file output omitted: 1000 bytes"), "{}", after[0].1);
        // The agent's own words and calls stay; a second pass has nothing left to do.
        assert!(turns.iter().any(|t| t.content.iter().any(|c| matches!(c, Content::Text { text } if text == "old: done"))));
        assert_eq!(trim_tool_results(&mut turns, &e), 0);
        // Fewer results than kept: nothing to trim.
        let mut short = vec![];
        exchange(&mut short, "s", 3);
        assert_eq!(trim_tool_results(&mut short, &e), 0);
    }

    #[test]
    fn trimming_shortens_errors_without_hiding_them() {
        let long_error = format!("error: {}", "boom ".repeat(400));
        let mut turns = vec![Turn::user("go"), call("e1", "bash"), result("e1", &long_error, true)];
        exchange(&mut turns, "b", 8);
        trim_tool_results(&mut turns, &eff(6, 2)); // keeps 4
        let out = outputs(&turns);
        assert!(out[0].1.starts_with("error: boom") && out[0].1.len() < long_error.len() && !is_stub(&out[0].1), "{}", out[0].1);
    }

    #[test]
    fn the_summary_joins_the_first_user_turn_or_stands_alone() {
        let mut t = vec![Turn::user("question")];
        assert_eq!(prepend_summary(&mut t, "S".into()), 0);
        assert_eq!(t.len(), 1);
        assert!(matches!(&t[0].content[0], Content::Text { text } if text == "S\n\n"));
        let mut t = vec![Turn::assistant("answer")];
        assert_eq!(prepend_summary(&mut t, "S".into()), 1);
        assert_eq!(t[0], Turn::user("S"));
        let mut t = vec![result("a", "r", false)];
        assert_eq!(prepend_summary(&mut t, "S".into()), 1, "a result is never preceded by anything but its call");
    }

    #[test]
    fn the_moderate_prompt_is_stricter() {
        let mut e = EffectiveTuning::default();
        assert_eq!(summary_prompt(&e), COMPACTION_PROMPT);
        e.preset = GuardrailPreset::Moderate;
        assert!(summary_prompt(&e).starts_with(COMPACTION_PROMPT) && summary_prompt(&e).contains("at most 400 words"));
    }

    fn image(name: &str, bytes: usize) -> MediaInput { MediaInput::new("image/png", name, vec![7u8; bytes]) }

    #[test]
    fn a_file_counts_by_its_estimate_never_by_its_size() {
        // 3 MB is about a million tokens as base64 text; to a model it is one image.
        let turns = vec![Turn::user_with_media("look", vec![image("big.png", 3_000_000).with_tokens(900)])];
        let est = estimate_turns(&turns);
        assert!((900..1000).contains(&est), "{est}");
        assert!(estimate_turns(&[Turn::user_with_media("look", vec![image("a.png", 3_000_000)])]) < 2_000, "no estimate: the default");
    }

    #[test]
    fn old_media_becomes_a_note_where_it_stood() {
        let shot = image("shot.png", 10);
        let pdf = MediaInput::new("application/pdf", "spec.pdf", b"%PDF".to_vec());
        let mut turns = vec![
            Turn::user_with_media("look", vec![shot.clone(), pdf]),
            Turn { role: Role::User, content: vec![Content::ToolResult { call_id: "c1".into(), output: "(a.png: PNG, shown below.)".into(), is_error: false }, Content::Media(image("a.png", 4))] },
            Turn { role: Role::User, content: vec![Content::Media(image("alone.png", 4))] },
        ];
        let key = crate::tools::perceive::media_key(&shot);
        let n = stub_old_media(&mut turns, |m| (crate::tools::perceive::media_key(m) == key).then(|| "read_file attachment:att_3f9a12bc45de".to_string()));
        assert_eq!(n, 4);
        assert_eq!(
            turns[0],
            Turn::user(
                "look\n[image shot.png was shown in an earlier turn and is not sent again; read_file attachment:att_3f9a12bc45de to look at it again]\n[PDF spec.pdf was shown in an earlier turn and is not sent again]"
            )
        );
        assert!(matches!(&turns[1].content[..], [Content::ToolResult { output, .. }] if output.ends_with("shown below.)\n[image a.png was shown in an earlier turn and is not sent again]")));
        assert_eq!(turns[2], Turn::user("[image alone.png was shown in an earlier turn and is not sent again]"));
        assert_eq!(stub_old_media(&mut turns, |_| None), 0, "nothing left to stub");
        assert_eq!(render_turns(&[Turn::user_with_media("see", vec![image("shot.png", 3)])]), "USER: see\n\nUSER: [image shot.png]\n\n");
    }
}
