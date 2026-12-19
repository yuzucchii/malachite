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
use crate::prompt::COMPACTION_PROMPT;
use crate::writer::{CancelToken, MessageWriter};
use futures::StreamExt;
use mlc_llm::{estimate_tokens, ChatBackend, ChatEvent, ChatRequest, Content, LlmError, Role, Turn};
use mlc_protocol::{EffectiveTuning, Part};

/// What compaction remembers between turns of one agent.
#[derive(Default)]
pub(crate) struct CompactState {
    /// Compactions since the agent started.
    pub generation: u32,
    /// Compactions during the current turn (for `AgentStats`).
    pub this_turn: u32,
    /// Estimated tokens kept out of requests so far this turn.
    #[allow(dead_code)] // CMP1 reports it through `AgentStats::saved_tokens`
    pub saved_tokens: u64,
}

pub(crate) fn estimate_turns(turns: &[Turn]) -> u64 {
    turns.iter().map(|t| estimate_tokens(&serde_json::to_string(t).unwrap_or_default()) as u64).sum()
}

/// Is it time to summarize? `est`: estimated prompt tokens of the next request.
pub(crate) fn due(eff: &EffectiveTuning, est: u64, last_prompt_tokens: u64, window: u32) -> bool {
    if !eff.compaction.enabled {
        return false;
    }
    let limit = (window as f64 * (eff.compaction.threshold_pct as f64 / 100.0)) as u64;
    est.max(last_prompt_tokens) > limit
}

/// Replace tool outputs older than the policy's `mask_after_turns` by a one-line stub (no model call).
#[allow(dead_code)] // CMP1 calls it from `end_of_turn`
pub(crate) fn mask_old_tool_results(_turns: &mut [Turn], _eff: &EffectiveTuning) -> u64 { 0 }

/// Load the persisted summary and the turns after it into a fresh transcript. `true`: the transcript is ready and
/// the raw history must not be loaded.
pub(crate) async fn restore(_core: &Core, _st: &mut ChatState, _ctx: &AgentCtx) -> bool { false }

/// After a turn: mask old results, persist the summary if one was made, count what was saved.
pub(crate) async fn end_of_turn(_core: &Core, _st: &mut ChatState, _eff: &EffectiveTuning) {}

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

/// Summarize the older half of the transcript into one turn.
/// `Err(())` = cancelled. `Ok(false)` = nothing to compact.
pub(crate) async fn compact(core: &Core, st: &mut ChatState, w: &mut MessageWriter, window: u32, cancel: &CancelToken, _eff: &EffectiveTuning) -> Result<bool, ()> {
    let n = st.transcript.len();
    if n < 3 { return Ok(false); }
    let mid = n / 2;
    // A split point must not separate tool calls from their results.
    let valid = |s: usize| s >= 1 && s < n && !st.transcript[s].content.iter().any(|c| matches!(c, Content::ToolResult { .. }));
    let split = (0..n).flat_map(|d| [mid.checked_sub(d), Some(mid + d)]).flatten().find(|&s| valid(s));
    let Some(split) = split else { return Ok(false) };
    let older = estimate_turns(&st.transcript[..split]);
    if older < (window as u64 / 20).max(1) { return Ok(false); }

    let rendered = crate::tools::truncate(render_turns(&st.transcript[..split]));
    let max_bytes = (window as usize).saturating_mul(2).max(4000);
    let rendered = clip(&rendered, max_bytes);
    let model = core.shared.info.lock().spec.model.clone();
    let req = ChatRequest {
        model,
        system: COMPACTION_PROMPT.to_string(),
        turns: vec![Turn::user(format!("Summarize this conversation so far:\n\n{rendered}"))],
        tools: vec![],
        reasoning_effort: None,
        max_output_tokens: Some(4096),
        session_key: None,
        extras: Default::default(),
    };
    let summary = tokio::select! {
        r = summarize(&*st.backend, req, core) => r,
        _ = cancel.cancelled() => return Err(()),
    };
    let summary = match summary {
        Ok(s) if !s.trim().is_empty() => s,
        Ok(_) | Err(_) => "(The earlier part of the conversation was dropped to fit the context window.)".to_string(),
    };
    let text = format!("[Summary of the earlier conversation, compacted to fit the context window]\n{}", summary.trim());
    let tokens = estimate_tokens(&text);
    let mut rest: Vec<Turn> = st.transcript.split_off(split);
    match rest.first_mut() {
        Some(first) if first.role == Role::User => first.content.insert(0, Content::Text { text: format!("{text}\n\n") }),
        _ => rest.insert(0, Turn::user(text)),
    }
    st.transcript = rest;
    st.last_prompt_tokens = 0;
    st.compaction.generation += 1;
    st.compaction.this_turn += 1;
    w.push(Part::ContextInjected { summary: format!("Compacted {split} earlier turns into a summary"), tokens });
    Ok(true)
}

async fn summarize(backend: &dyn ChatBackend, req: ChatRequest, core: &Core) -> Result<String, LlmError> {
    let mut stream = backend.stream(req).await?;
    let mut out = String::new();
    while let Some(ev) = stream.next().await {
        match ev? {
            ChatEvent::TextDelta { text } => out.push_str(&text),
            ChatEvent::Usage(u) => core.add_usage(u.input_tokens, u.output_tokens),
            ChatEvent::Done { .. } => break,
            _ => {}
        }
    }
    Ok(out)
}
