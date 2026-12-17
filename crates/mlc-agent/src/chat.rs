//! Chat loop over `mlc_llm::ChatBackend` (OpenAI, xAI, mock): Malachite runs
//! the tools itself.

use crate::actor::{ActorUi, Core, UserInput};
use crate::env::AgentCtx;
use crate::prompt::{coordinator_system_prompt, harness_system_prompt_with, is_coordinator, PromptOptions, COMPACTION_PROMPT};
use crate::tools::{agent_tool_defs_for, first_line, run_tool};
use crate::writer::{CancelToken, MessageWriter};
use futures::StreamExt;
use mlc_llm::{estimate_tokens, ChatBackend, ChatEvent, ChatRequest, Content, LlmError, Role, Turn, Usage};
use mlc_protocol::{AgentId, AgentState, Author, Message, MessageId, MessageStatus, Part};
use std::sync::Arc;

const DEFAULT_WINDOW: u32 = 128_000;

pub(crate) struct ChatState {
    backend: Arc<dyn ChatBackend>,
    pub transcript: Vec<Turn>,
    loaded: bool,
    repo_map: Option<String>,
    window: Option<u32>,
    /// Prompt size reported by the provider for the last request.
    last_prompt_tokens: u64,
}

impl ChatState {
    pub fn new(backend: Arc<dyn ChatBackend>) -> Self {
        Self { backend, transcript: vec![], loaded: false, repo_map: None, window: None, last_prompt_tokens: 0 }
    }

    async fn window(&mut self, core: &Core) -> u32 {
        if let Some(w) = core.opts.context_window { return w; }
        if let Some(w) = self.window { return w; }
        let model = core.shared.info.lock().spec.model.clone();
        let w = match self.backend.models().await {
            Ok(models) => models.iter().find(|m| m.id == model).map(|m| m.context_window).unwrap_or(DEFAULT_WINDOW),
            Err(_) => DEFAULT_WINDOW,
        };
        let w = if w == 0 { DEFAULT_WINDOW } else { w };
        self.window = Some(w);
        w
    }

    /// `role`: the Chordinator's role prompt (it replaces the worker prompt).
    fn system(&self, ctx: &AgentCtx, spec_prompt: Option<&str>, opts: &PromptOptions, role: Option<&str>) -> String {
        let mut s = match role {
            Some(role) => coordinator_system_prompt(ctx, role),
            None => harness_system_prompt_with(ctx, opts),
        };
        if let Some(p) = spec_prompt.filter(|p| !p.trim().is_empty()) {
            s.push_str("\n\n## Your role (from the user who created you)\n");
            s.push_str(p.trim());
        }
        if let Some(map) = &self.repo_map {
            s.push_str("\n\n## Repository map (snapshot of the project index; may be slightly stale)\n");
            s.push_str(map);
        }
        s
    }
}

enum Outcome {
    Done,
    Cancelled,
    Failed(String),
}

fn push_text(content: &mut Vec<Content>, t: &str) {
    if let Some(Content::Text { text }) = content.last_mut() {
        text.push_str(t);
    } else {
        content.push(Content::Text { text: t.to_string() });
    }
}

fn estimate_turns(turns: &[Turn]) -> u64 {
    turns.iter().map(|t| estimate_tokens(&serde_json::to_string(t).unwrap_or_default()) as u64).sum()
}

pub(crate) async fn run_turn(core: &Core, st: &mut ChatState, input: UserInput, cancel: CancelToken, queued: &[MessageId]) {
    let ctx0 = core.ctx();
    if !st.loaded {
        st.loaded = true;
        load_history(core, st, &ctx0, &input, queued).await;
    }
    let window = st.window(core).await;
    let mut w = MessageWriter::create(core.env.clone(), &ctx0);
    *core.shared.current.lock() = Some(w.id());
    core.set_state(AgentState::Thinking);

    // Repo map, injected once (and after it becomes available). Never for
    // the Chordinator: it acts without any upfront scan of the project.
    let coordinator = is_coordinator(&ctx0);
    if st.repo_map.is_none() && !coordinator {
        let budget = core.opts.repo_map_budget.unwrap_or_else(|| (window / 32).clamp(500, 4000));
        if budget > 0 {
            match core.env.repo_map(&ctx0, budget, Some(&input.text)).await {
                Ok((text, tokens)) if !text.trim().is_empty() => {
                    let tokens = if tokens == 0 { estimate_tokens(&text) } else { tokens };
                    let files = text.lines().filter(|l| !l.starts_with(char::is_whitespace) && !l.trim().is_empty()).count();
                    w.push(Part::ContextInjected { summary: format!("Repository map ({files} entries)"), tokens });
                    st.repo_map = Some(text);
                }
                Ok(_) => {}
                Err(e) => tracing::debug!("repo map unavailable: {e:#}"),
            }
        }
    }

    st.transcript.push(Turn::user(input.turn_text(ctx0.agent, ctx0.room)));

    let tools = agent_tool_defs_for(&*core.env, &ctx0, false);
    let role = if coordinator { Some(core.env.coordinator_prompt(&ctx0).await) } else { None };
    let prompt_opts = PromptOptions {
        delegates: if tools.iter().any(|t| t.name == "delegate") { core.env.delegates() } else { vec![] },
    };
    let tools_tokens = estimate_tokens(&serde_json::to_string(&tools).unwrap_or_default()) as u64;
    let (model, effort, spec_prompt) = {
        let info = core.shared.info.lock();
        (info.spec.model.clone(), info.spec.reasoning_effort.clone(), info.spec.system_prompt.clone())
    };
    let session_key = Some(ctx0.agent.to_string());
    let mut usage = Usage::default();
    let mut outcome = Outcome::Done;
    let mut overflow_retried = false;
    let mut step = 0u32;
    // Summary of a successful `finish_task` (ends the turn after its batch).
    let mut finish: Option<String> = None;

    'steps: loop {
        if cancel.is_cancelled() {
            outcome = Outcome::Cancelled;
            break;
        }
        if step >= core.opts.max_steps {
            w.text(&format!("\n\n_(Stopped after {} steps. Send a message to continue.)_", core.opts.max_steps));
            break;
        }
        let ctx = core.ctx();
        let system = st.system(&ctx, spec_prompt.as_deref(), &prompt_opts, role.as_deref());

        // Compaction at the threshold.
        let est = estimate_tokens(&system) as u64 + estimate_turns(&st.transcript) + tools_tokens;
        let limit = (window as f64 * core.opts.compact_threshold as f64) as u64;
        if est.max(st.last_prompt_tokens) > limit
            && let Err(()) = compact(core, st, &mut w, window, &cancel).await {
                outcome = Outcome::Cancelled;
                break;
            }

        let req = ChatRequest {
            model: model.clone(),
            system,
            turns: st.transcript.clone(),
            tools: tools.clone(),
            reasoning_effort: effort.clone(),
            max_output_tokens: None,
            session_key: session_key.clone(),
        };
        let started = tokio::select! {
            r = st.backend.stream(req) => r,
            _ = cancel.cancelled() => { outcome = Outcome::Cancelled; break; }
        };
        let mut stream = match started {
            Ok(s) => s,
            Err(LlmError::ContextOverflow(_)) if !overflow_retried => {
                overflow_retried = true;
                st.last_prompt_tokens = u64::MAX / 2;
                continue;
            }
            Err(e) => {
                outcome = Outcome::Failed(e.to_string());
                break;
            }
        };
        step += 1;

        let mut content: Vec<Content> = vec![];
        let mut calls: Vec<(String, String, String)> = vec![];
        let mut streamed_reasoning = false;
        let mut stream_err: Option<LlmError> = None;
        let mut was_cancelled = false;
        loop {
            let ev = tokio::select! {
                ev = stream.next() => ev,
                _ = cancel.cancelled() => { was_cancelled = true; break; }
            };
            match ev {
                None => break,
                Some(Err(e)) => {
                    stream_err = Some(e);
                    break;
                }
                Some(Ok(ev)) => match ev {
                    ChatEvent::TextDelta { text } => {
                        w.text(&text);
                        push_text(&mut content, &text);
                    }
                    ChatEvent::ReasoningDelta { text } => {
                        streamed_reasoning = true;
                        w.reasoning(&text);
                    }
                    ChatEvent::ReasoningItem { summary, .. } => {
                        // Shown (if it was not streamed), never kept: reasoning
                        // items, encrypted or not, are not re-sent.
                        if !streamed_reasoning && !summary.is_empty() { w.reasoning(&summary); }
                        streamed_reasoning = false;
                    }
                    ChatEvent::ToolCall { call_id, name, arguments } => {
                        content.push(Content::ToolCall { call_id: call_id.clone(), name: name.clone(), arguments: arguments.clone() });
                        calls.push((call_id, name, arguments));
                    }
                    ChatEvent::Usage(u) => {
                        usage.input_tokens += u.input_tokens;
                        usage.output_tokens += u.output_tokens;
                        usage.cached_tokens += u.cached_tokens;
                        st.last_prompt_tokens = u.input_tokens + u.output_tokens;
                    }
                    ChatEvent::Done { .. } => break,
                },
            }
        }
        drop(stream);

        if was_cancelled || stream_err.is_some() {
            // Keep whatever text was produced; drop half-finished tool calls.
            content.retain(|c| matches!(c, Content::Text { .. }));
            if !content.is_empty() { st.transcript.push(Turn { role: Role::Assistant, content }); }
            outcome = match stream_err {
                Some(e) => Outcome::Failed(e.to_string()),
                None => Outcome::Cancelled,
            };
            break;
        }
        if !content.is_empty() {
            st.transcript.push(Turn { role: Role::Assistant, content });
        }
        if calls.is_empty() {
            break;
        }

        // Execute tool calls in order.
        let mut results: Vec<Content> = vec![];
        let mut cancelled_at: Option<usize> = None;
        for (i, (call_id, name, args)) in calls.iter().enumerate() {
            if finish.is_some() {
                // Nothing runs after `finish_task`.
                let output = "Not run: the task was already finished.".to_string();
                let input = serde_json::from_str(args).unwrap_or_else(|_| serde_json::Value::String(args.clone()));
                w.push(Part::ToolCall { call_id: call_id.clone(), name: name.clone(), input });
                w.push(Part::ToolResult { call_id: call_id.clone(), output: output.clone(), is_error: true });
                results.push(Content::ToolResult { call_id: call_id.clone(), output, is_error: true });
                continue;
            }
            let parsed: Result<serde_json::Value, _> =
                if args.trim().is_empty() { Ok(serde_json::json!({})) } else { serde_json::from_str(args) };
            let shown = parsed.as_ref().map(Clone::clone).unwrap_or_else(|_| serde_json::Value::String(args.clone()));
            w.push(Part::ToolCall { call_id: call_id.clone(), name: name.clone(), input: shown });
            let (output, is_error, commit) = match parsed {
                Err(e) => (format!("invalid JSON arguments: {e}"), true, None),
                Ok(input) => {
                    core.set_state(AgentState::RunningTool { name: name.clone() });
                    let ctx = core.ctx();
                    let run = {
                        let mut ui = ActorUi { writer: &mut w, core, tool: name.clone(), index: None };
                        tokio::select! {
                            r = run_tool(&*core.env, &ctx, name, input, Some(&mut ui)) => Some(r),
                            _ = cancel.cancelled() => None,
                        }
                    };
                    match run {
                        Some(r) => {
                            if r.finish.is_some() {
                                finish = r.finish;
                            }
                            (r.output.output, r.output.is_error, r.commit)
                        }
                        None => {
                            cancelled_at = Some(i);
                            break;
                        }
                    }
                }
            };
            w.push(Part::ToolResult { call_id: call_id.clone(), output: output.clone(), is_error });
            if let Some(cs) = commit {
                w.push(Part::Commit { changeset: cs.id, summary: first_line(&cs.message).to_string(), files_changed: cs.files_changed });
            }
            results.push(Content::ToolResult { call_id: call_id.clone(), output, is_error });
        }
        if let Some(i) = cancelled_at {
            for (call_id, _, _) in &calls[i..] {
                let output = "Cancelled by the user.".to_string();
                if call_id == &calls[i].0 {
                    w.push(Part::ToolResult { call_id: call_id.clone(), output: output.clone(), is_error: true });
                }
                results.push(Content::ToolResult { call_id: call_id.clone(), output, is_error: true });
            }
            st.transcript.push(Turn { role: Role::User, content: results });
            outcome = Outcome::Cancelled;
            break 'steps;
        }
        st.transcript.push(Turn { role: Role::User, content: results });
        if finish.is_some() {
            break;
        }
        core.set_state(AgentState::Thinking);
    }

    if !matches!(outcome, Outcome::Cancelled) && core.opts.auto_commit {
        auto_commit(core, &mut w, &input.text).await;
    }
    finish_turn(core, &mut w, usage, outcome);
    if let Some(summary) = finish {
        *core.shared.finish.lock() = Some(summary);
    }
}

pub(crate) fn finish_turn_status(core: &Core, w: &mut MessageWriter, usage: Usage, status: MessageStatus) {
    if usage.input_tokens + usage.output_tokens > 0 {
        w.push(Part::Usage { input_tokens: usage.input_tokens, output_tokens: usage.output_tokens, cached_tokens: usage.cached_tokens });
        core.add_usage(usage.input_tokens, usage.output_tokens);
    }
    let state = match &status {
        MessageStatus::Failed { error } => AgentState::Failed { error: error.clone() },
        _ => AgentState::Idle,
    };
    // Update the snapshot first so observers of `MessageFinished` see the final state.
    let info = {
        let mut info = core.shared.info.lock();
        info.state = state;
        info.clone()
    };
    *core.shared.current.lock() = None;
    w.finish(status);
    // Always emit so token counters reach the daemon even if the state is unchanged.
    core.env.emit(mlc_protocol::Event::AgentUpserted(info));
}

fn finish_turn(core: &Core, w: &mut MessageWriter, usage: Usage, outcome: Outcome) {
    let status = match outcome {
        Outcome::Done => MessageStatus::Complete,
        Outcome::Cancelled => MessageStatus::Cancelled,
        Outcome::Failed(error) => MessageStatus::Failed { error },
    };
    finish_turn_status(core, w, usage, status);
}

/// Commit leftover changes after a turn and show a `Part::Commit`.
pub(crate) async fn auto_commit(core: &Core, w: &mut MessageWriter, request: &str) {
    let ctx = core.ctx();
    let changes = match core.env.vcs_status(&ctx).await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("auto-commit: vcs status failed: {e:#}");
            return;
        }
    };
    if changes.is_empty() { return; }
    let mut summary: String = first_line(request).chars().take(72).collect();
    if summary.is_empty() { summary = "Work in progress".into(); }
    let mut message = format!("{summary}\n\nAuto-committed by {} at the end of its turn.\n", ctx.name);
    for c in changes.iter().take(50) {
        message.push_str(&format!("\n{:?} {}", c.kind, c.path));
    }
    match crate::tools::do_commit(&*core.env, &ctx, &message).await {
        Ok(Some(cs)) => {
            w.push(Part::Commit { changeset: cs.id, summary, files_changed: cs.files_changed });
        }
        Ok(None) => {}
        Err(e) => tracing::warn!("auto-commit failed: {e:#}"),
    }
}

// ─────────────────────────────── history ─────────────────────────────────────

async fn load_history(core: &Core, st: &mut ChatState, ctx: &AgentCtx, input: &UserInput, queued: &[MessageId]) {
    if core.opts.history_limit == 0 { return; }
    let mut msgs = match core.env.history(ctx, ctx.room, core.opts.history_limit).await {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!("loading history failed: {e:#}");
            return;
        }
    };
    msgs.retain(|m| Some(m.id) != input.message && !queued.contains(&m.id));
    // The message that triggered this turn may already be persisted.
    if input.message.is_none()
        && let Some(last) = msgs.last()
            && last.author == input.author && last.text().trim() == input.text.trim() {
                msgs.pop();
            }
    st.transcript = transcript_from_history(&msgs, ctx.agent);
}

/// Rebuild model turns from persisted messages of the agent's room.
pub(crate) fn transcript_from_history(msgs: &[Message], me: AgentId) -> Vec<Turn> {
    let mut turns = Vec::new();
    for m in msgs {
        match m.author {
            Author::Human => {
                let t = m.text();
                if !t.trim().is_empty() { turns.push(Turn::user(t)); }
            }
            Author::System => {}
            Author::Agent(id) if id != me => {
                let t = m.text();
                if !t.trim().is_empty() { turns.push(Turn::user(format!("[Message from agent {id}]\n{t}"))); }
            }
            Author::Agent(_) => own_message_turns(m, &mut turns),
        }
    }
    turns
}

fn own_message_turns(m: &Message, turns: &mut Vec<Turn>) {
    let mut asst: Vec<Content> = vec![];
    let mut results: Vec<Content> = vec![];
    let mut pending: Vec<String> = vec![];
    let mut in_results = false;

    fn flush_asst(turns: &mut Vec<Turn>, asst: &mut Vec<Content>) {
        if !asst.is_empty() { turns.push(Turn { role: Role::Assistant, content: std::mem::take(asst) }); }
    }
    fn flush_results(turns: &mut Vec<Turn>, results: &mut Vec<Content>, pending: &mut Vec<String>) {
        for id in pending.drain(..) {
            results.push(Content::ToolResult { call_id: id, output: "(interrupted)".into(), is_error: true });
        }
        if !results.is_empty() { turns.push(Turn { role: Role::User, content: std::mem::take(results) }); }
    }

    for p in &m.parts {
        match p {
            Part::Text { text } => {
                if text.is_empty() { continue; }
                if in_results || !pending.is_empty() {
                    flush_asst(turns, &mut asst);
                    flush_results(turns, &mut results, &mut pending);
                    in_results = false;
                }
                push_text(&mut asst, text);
            }
            Part::ToolCall { call_id, name, input } => {
                if in_results {
                    flush_results(turns, &mut results, &mut pending);
                    in_results = false;
                }
                let arguments = match input {
                    serde_json::Value::String(s) => s.clone(),
                    v => v.to_string(),
                };
                asst.push(Content::ToolCall { call_id: call_id.clone(), name: name.clone(), arguments });
                pending.push(call_id.clone());
            }
            Part::ToolResult { call_id, output, is_error } => {
                let Some(pos) = pending.iter().position(|p| p == call_id) else { continue };
                pending.remove(pos);
                if !in_results {
                    flush_asst(turns, &mut asst);
                    in_results = true;
                }
                results.push(Content::ToolResult { call_id: call_id.clone(), output: output.clone(), is_error: *is_error });
            }
            _ => {}
        }
    }
    flush_asst(turns, &mut asst);
    flush_results(turns, &mut results, &mut pending);
}

// ─────────────────────────────── compaction ──────────────────────────────────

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

fn clip(s: &str, max: usize) -> String {
    if s.len() <= max { return s.to_string(); }
    let mut cut = max;
    while !s.is_char_boundary(cut) { cut -= 1; }
    format!("{}… [{} bytes clipped]", &s[..cut], s.len() - cut)
}

/// Summarize the older half of the transcript into one turn.
/// `Err(())` = cancelled. `Ok(false)` = nothing to compact.
async fn compact(core: &Core, st: &mut ChatState, w: &mut MessageWriter, window: u32, cancel: &CancelToken) -> Result<bool, ()> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::{CategoryId, ChannelId, Room};

    fn msg(author: Author, parts: Vec<Part>) -> Message {
        Message {
            id: MessageId::new(),
            category: CategoryId::nil(),
            room: Room::channel(ChannelId::nil()),
            author,
            created_ms: 0,
            parts,
            status: MessageStatus::Complete,
        }
    }

    #[test]
    fn history_roundtrip() {
        let me = AgentId::new();
        let msgs = vec![
            msg(Author::Human, vec![Part::Text { text: "hi".into() }]),
            msg(
                Author::Agent(me),
                vec![
                    Part::ContextInjected { summary: "map".into(), tokens: 3 },
                    Part::Text { text: "let me look".into() },
                    Part::ToolCall { call_id: "a".into(), name: "read_file".into(), input: serde_json::json!({"path": "x"}) },
                    Part::ToolResult { call_id: "a".into(), output: "1".into(), is_error: false },
                    Part::ToolCall { call_id: "b".into(), name: "bash".into(), input: serde_json::json!({"command": "ls"}) },
                    Part::Text { text: "done".into() },
                ],
            ),
        ];
        let t = transcript_from_history(&msgs, me);
        assert_eq!(t.len(), 6, "{t:#?}");
        assert_eq!(t[0], Turn::user("hi"));
        assert_eq!(t[1].role, Role::Assistant);
        assert!(matches!(&t[2].content[0], Content::ToolResult { call_id, .. } if call_id == "a"));
        assert!(matches!(&t[3].content[0], Content::ToolCall { call_id, .. } if call_id == "b"));
        assert!(matches!(&t[4].content[0], Content::ToolResult { call_id, is_error: true, .. } if call_id == "b"));
        assert_eq!(t[5], Turn::assistant("done"));
    }
}
