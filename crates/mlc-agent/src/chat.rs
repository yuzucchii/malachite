//! Chat loop over `mlc_llm::ChatBackend` (OpenAI, xAI, mock): Malachite runs
//! the tools itself.

use crate::actor::{ActorUi, Core, UserInput};
use crate::env::AgentCtx;
use crate::prompt::{is_coordinator, PromptOptions};
use crate::{compaction, guard, inject};
use crate::tools::{agent_tool_defs_for, first_line, run_tool};
use crate::writer::{CancelToken, MessageWriter};
use futures::StreamExt;
use mlc_llm::{estimate_tokens, ChatBackend, ChatEvent, ChatRequest, Content, LlmError, Role, Turn, Usage};
use crate::env::{GeneratedMedia, ReplyState};
use mlc_protocol::skills::hold;
use mlc_protocol::{AgentId, AgentState, Author, Message, MessageId, MessageStatus, Part};
use std::sync::Arc;

const DEFAULT_WINDOW: u32 = 128_000;

pub(crate) struct ChatState {
    pub(crate) backend: Arc<dyn ChatBackend>,
    pub transcript: Vec<Turn>,
    loaded: bool,
    repo_map: Option<String>,
    window: Option<u32>,
    /// Prompt size reported by the provider for the last request.
    pub(crate) last_prompt_tokens: u64,
    /// Guardrails of this agent (docs/specs/providers.md §7).
    pub(crate) guard: guard::GuardState,
    /// What compaction remembers (docs/specs/providers.md §9).
    pub(crate) compaction: compaction::CompactState,
    /// The assembled static prompt (docs/specs/providers.md §9.1).
    pub(crate) inject: inject::InjectCache,
    /// The loaded-skills block the last turn showed (`Part::ContextInjected`), to announce a change once.
    skills_seen: Option<String>,
}

impl ChatState {
    pub fn new(backend: Arc<dyn ChatBackend>) -> Self {
        Self {
            backend,
            transcript: vec![],
            loaded: false,
            repo_map: None,
            window: None,
            last_prompt_tokens: 0,
            guard: Default::default(),
            compaction: Default::default(),
            inject: Default::default(),
            skills_seen: None,
        }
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
}

enum Outcome {
    Done,
    /// Ended because the agent kept hitting things that wait for the owner (`HELD:` / `DENIED:` results in a row).
    Waiting,
    Cancelled,
    Failed(String),
}

/// How many times a turn waits and asks again when the provider says it is rate limiting (the free models do it a lot).
const RATE_RETRIES: u32 = 5;

/// Waits as long as the provider asked (else 2, 4, 8 ... seconds), at most 30 s; false when the turn was cancelled.
async fn rate_wait(attempt: u32, hint_ms: Option<u64>, cancel: &CancelToken) -> bool {
    let ms = hint_ms.unwrap_or(1000u64 << attempt.min(5)).clamp(1000, 30_000);
    tokio::select! {
        _ = tokio::time::sleep(std::time::Duration::from_millis(ms)) => true,
        _ = cancel.cancelled() => false,
    }
}

/// Names of the skills in a loaded-skills block (`### name (hash)` headings), for the context chip.
fn skill_names(block: &str) -> Vec<&str> {
    block.lines().filter_map(|l| l.strip_prefix("### ")).filter_map(|l| l.split_whitespace().next()).collect()
}

/// Read the loaded-skills block for the system prompt, and show a chip when it changed since the last look. Never for
/// the Chordinator, and only where the skill tools are offered.
async fn refresh_skills(core: &Core, st: &mut ChatState, w: &mut MessageWriter, ctx: &AgentCtx, enabled: bool) -> Option<String> {
    if !enabled {
        return None;
    }
    let block = core.env.loaded_skills_prompt(ctx).await.map(|b| b.trim().to_string()).filter(|b| !b.is_empty());
    if block != st.skills_seen {
        if let Some(b) = &block {
            let names = skill_names(b);
            w.push(Part::ContextInjected { summary: format!("Skills: {}", names.join(", ")), tokens: estimate_tokens(b) });
        }
        st.skills_seen = block.clone();
    }
    block
}

/// Steps left in a turn at which the model is told to wrap up.
const STEPS_LEFT_WARNING: u32 = 4;

/// Turns used to end at the step cap with no word to the owner (six of sixteen long turns in one project). The
/// results of the step `left` steps before the cap carry a notice: a warning at [`STEPS_LEFT_WARNING`], and at 1 that
/// the next answer is the report (of its tool calls only `finish_task` runs). Appended to the last result, so the cached prefix of
/// the conversation stays as it is.
fn step_notice(results: &mut [Content], left: u32) {
    let note = match left {
        1 => "[Malachite: this turn's steps are used up. Your next answer is the last one of the turn: no tool runs in it except `finish_task`. Write your report now, in the owner's language: what is done (with the check that showed it), what is not, and the next step or the one question you need answered. If another agent spawned you, give that report to `finish_task`.]".to_string(),
        STEPS_LEFT_WARNING => format!("[Malachite: {} more steps with tools are left in this turn, then you report. Finish a part that works; do not start anything new.]", left - 1),
        _ => return,
    };
    if let Some(Content::ToolResult { output, .. }) = results.iter_mut().rev().find(|c| matches!(c, Content::ToolResult { .. })) {
        output.push_str("\n\n");
        output.push_str(&note);
    }
}

fn push_text(content: &mut Vec<Content>, t: &str) {
    if let Some(Content::Text { text }) = content.last_mut() {
        text.push_str(t);
    } else {
        content.push(Content::Text { text: t.to_string() });
    }
}

pub(crate) async fn run_turn(core: &Core, st: &mut ChatState, input: UserInput, cancel: CancelToken, queued: &[MessageId]) {
    let ctx0 = core.ctx();
    let window = st.window(core).await;
    // What the daemon resolved for this turn (guardrail preset, speed, compaction, ...), once. A threshold set
    // through `AgentOptions` (tests, embedders) still wins over the policy default.
    let mut eff = core.env.effective(&ctx0).await;
    st.guard.workdir = Some(ctx0.workdir.clone());
    eff.window = window;
    if (core.opts.compact_threshold - 0.7).abs() > f32::EPSILON {
        eff.compaction.threshold_pct = (core.opts.compact_threshold * 100.0).round().clamp(1.0, 99.0) as u8;
    }
    st.guard.begin_turn();
    st.compaction.this_turn = 0;
    if !st.loaded {
        st.loaded = true;
        if !compaction::restore(core, st, &ctx0).await {
            load_history(core, st, &ctx0, &input, queued, &eff).await;
        }
    }
    let mut w = MessageWriter::create(core.env.clone(), &ctx0);
    *core.shared.current.lock() = Some(w.id());
    core.set_state(AgentState::Thinking);

    // Repo map, injected once (and after it becomes available). Never for
    // the Chordinator: it acts without any upfront scan of the project.
    let coordinator = is_coordinator(&ctx0);
    if st.repo_map.is_none()
        && !coordinator
        && let Some(budget) = inject::repo_map_budget(&eff, core.opts.repo_map_budget, window)
    {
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

    st.transcript.push(Turn::user(input.turn_text(ctx0.agent, ctx0.room)));

    let tools = guard::tools_for(&eff, agent_tool_defs_for(&*core.env, &ctx0, false));
    let role = if coordinator { Some(core.env.coordinator_prompt(&ctx0).await) } else { None };
    let offered = |n: &str| tools.iter().any(|t| t.name == n);
    let prompt_opts = PromptOptions {
        delegates: if offered("delegate") { core.env.delegates() } else { vec![] },
        decisions: offered("submit_plan"),
        skills: offered("skill_load"),
        media: offered("send_media"),
        project_root: core.env.project_root(&ctx0).await.map(|p| p.display().to_string()),
    };
    let skills_on = prompt_opts.skills && !coordinator;
    let mut skills_text = refresh_skills(core, st, &mut w, &ctx0, skills_on).await;
    let tools_tokens = estimate_tokens(&serde_json::to_string(&tools).unwrap_or_default()) as u64;
    // Read once per turn, so a soul the owner edits between turns takes effect on the next one.
    let (model, effort, spec_prompt, soul) = {
        let info = core.shared.info.lock();
        (info.spec.model.clone(), info.spec.reasoning_effort.clone(), info.spec.system_prompt.clone(), info.spec.tuning.soul_text())
    };
    let session_key = Some(ctx0.agent.to_string());
    let mut usage = Usage::default();
    let mut outcome = Outcome::Done;
    let mut overflow_retried = false;
    let mut rate_retries: u32 = 0;
    let mut step = 0u32;
    // Summary of a successful `finish_task` (ends the turn after its batch).
    let mut finish: Option<String> = None;
    // Files a model produced itself (`ChatEvent::Media`) this turn.
    let mut generated = 0usize;
    // Set when the blocked-result counter says the owner has to act: nothing more runs, the turn ends.
    let mut waiting = false;

    'steps: loop {
        if cancel.is_cancelled() {
            outcome = Outcome::Cancelled;
            break;
        }
        let max_steps = guard::max_steps(&eff, core.opts.max_steps);
        if step >= max_steps {
            w.text(&format!("\n\n_(Stopped after {max_steps} steps. Send a message to continue.)_"));
            break;
        }
        let ctx = core.ctx();
        let system = inject::system(st.repo_map.as_deref(), &mut st.inject, &ctx, inject::SpecTexts { role: spec_prompt.as_deref(), soul: soul.as_deref(), skills: skills_text.as_deref() }, &prompt_opts, role.as_deref(), &eff);

        // Compaction at the threshold (a share of the window, at most `compaction::WORKING_SET_CAP`): old tool outputs
        // are trimmed first (no model call); the older part is summarized only when that does not leave room.
        let est = estimate_tokens(&system) as u64 + compaction::estimate_turns(&st.transcript) + tools_tokens;
        if compaction::due(&eff, est, st.last_prompt_tokens, window) {
            let saved = compaction::trim_tool_results(&mut st.transcript, &eff);
            compaction::note_trimmed(&mut st.compaction, saved);
            let prompt = est.max(st.last_prompt_tokens);
            st.last_prompt_tokens = st.last_prompt_tokens.saturating_sub(saved);
            if compaction::needs_summary(&eff, prompt, saved, window)
                && let Err(()) = compaction::compact(core, st, &mut w, window, &cancel, &eff).await {
                    outcome = Outcome::Cancelled;
                    break;
                }
        }

        let req = ChatRequest {
            model: model.clone(),
            system,
            turns: st.transcript.clone(),
            tools: tools.clone(),
            reasoning_effort: effort.clone(),
            max_output_tokens: None,
            session_key: session_key.clone(),
            extras: mlc_llm::ChatExtras { speed: eff.speed, key: eff.key.clone(), route: eff.route.clone(), cache: true },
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
            Err(LlmError::RateLimited { retry_after_ms, .. }) if rate_retries < RATE_RETRIES => {
                rate_retries += 1;
                if !rate_wait(rate_retries, retry_after_ms, &cancel).await {
                    outcome = Outcome::Cancelled;
                    break;
                }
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
                    ChatEvent::Meter(_) => {} // A usage meter (docs/specs/usage.md): not content; not booked yet.
                    // A file the model produced: stored and shown as an attachment of this message. It never enters the
                    // conversation text or the turns (the model cannot read it back, and it would not survive masking).
                    ChatEvent::Media { mime, name, data } => {
                        if generated >= mlc_protocol::media::MAX_ITEMS_PER_REPLY {
                            continue;
                        }
                        generated += 1;
                        match core.env.store_media(&ctx0, GeneratedMedia { mime, name, data }).await {
                            Ok(attachment) => {
                                w.push(Part::Attachment { attachment });
                            }
                            Err(e) => {
                                tracing::warn!("storing generated media failed: {e:#}");
                                w.text("\n\n_(A file the model produced could not be saved.)_");
                            }
                        }
                    }
                },
            }
        }
        drop(stream);

        if let Some(LlmError::RateLimited { retry_after_ms, .. }) = &stream_err
            && !was_cancelled
            && content.is_empty()
            && rate_retries < RATE_RETRIES
        {
            // Refused before anything arrived: wait as the provider asked and ask again.
            rate_retries += 1;
            if !rate_wait(rate_retries, *retry_after_ms, &cancel).await {
                outcome = Outcome::Cancelled;
                break;
            }
            continue;
        }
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
        // The last step of the turn is the report (it was told so with the results of the step before): its words
        // are kept and the turn ends. Of the tools it asks for only `finish_task` runs, the way a spawned agent's
        // report reaches its parent.
        if step >= max_steps && !calls.is_empty() {
            calls.retain(|(_, name, _)| name == "finish_task");
            calls.truncate(1);
            content.retain(|c| match c {
                Content::Text { .. } => true,
                Content::ToolCall { call_id, .. } => calls.first().is_some_and(|(id, _, _)| id == call_id),
                _ => false,
            });
            if calls.is_empty() {
                if content.is_empty() {
                    w.text(&format!("\n\n_(Stopped after {max_steps} steps. Send a message to continue.)_"));
                } else {
                    st.transcript.push(Turn { role: Role::Assistant, content });
                }
                break;
            }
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
            if finish.is_some() || waiting {
                // Nothing runs after `finish_task`, or once the turn is stopped to wait for the owner.
                let output = if waiting { "Not run: the turn stopped to wait for the owner.".to_string() } else { "Not run: the task was already finished.".to_string() };
                let input = serde_json::from_str(args).unwrap_or_else(|_| serde_json::Value::String(args.clone()));
                w.push(Part::ToolCall { call_id: call_id.clone(), name: name.clone(), input });
                w.push(Part::ToolResult { call_id: call_id.clone(), output: output.clone(), is_error: true });
                results.push(Content::ToolResult { call_id: call_id.clone(), output, is_error: true });
                continue;
            }
            let mut parsed: Result<serde_json::Value, _> =
                if args.trim().is_empty() { Ok(serde_json::json!({})) } else { serde_json::from_str(args) };
            if parsed.is_err()
                && let Some(fixed) = guard::repair_arguments(&eff, name, args) {
                    parsed = Ok(fixed);
                }
            let shown = parsed.as_ref().map(Clone::clone).unwrap_or_else(|_| serde_json::Value::String(args.clone()));
            w.push(Part::ToolCall { call_id: call_id.clone(), name: name.clone(), input: shown.clone() });
            let verdict = match &parsed {
                Ok(input) => guard::before_call(&mut st.guard, &eff, name, input),
                Err(_) => guard::Verdict::Allow,
            };
            // What the call came to: the text, whether it is an error, the commit it made, how a skill/plan/media tool
            // ended, parts for the message, and whether the guard refused it instead of running it.
            let mut state = ReplyState::Error;
            let mut parts: Vec<Part> = vec![];
            let mut guard_denied = false;
            let (output, is_error, commit) = match (parsed, verdict) {
                (Err(e), _) => (guard::invalid_arguments_message(&eff, name, &e.to_string()), true, None),
                (Ok(_), guard::Verdict::Deny(message)) => {
                    guard_denied = true;
                    (message, true, None)
                }
                (Ok(input), verdict) => {
                    let input = match verdict {
                        guard::Verdict::Rewrite(v) => v,
                        _ => input,
                    };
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
                            state = r.state;
                            if !r.output.is_error && state == ReplyState::Error {
                                state = ReplyState::Done;
                            }
                            parts = r.parts;
                            (r.output.output, r.output.is_error, r.commit)
                        }
                        None => {
                            cancelled_at = Some(i);
                            break;
                        }
                    }
                }
            };
            let output = guard::clip_result(&eff, output);
            let output = match guard::after_call(&mut st.guard, &eff, name, is_error, &output) {
                Some(nudge) => format!("{output}\n\n{nudge}"),
                None => output,
            };
            if guard::observe(&mut st.guard, name, &shown, state, &output, guard_denied) {
                waiting = true;
            }
            w.push(Part::ToolResult { call_id: call_id.clone(), output: output.clone(), is_error });
            if let Some(cs) = commit {
                w.push(Part::Commit { changeset: cs.id, summary: first_line(&cs.message).to_string(), files_changed: cs.files_changed });
            }
            // The caption and files of `send_media`, the card of a plan: after the result, in the agent's own message.
            for part in parts {
                w.push(part);
            }
            // A load or a plan can change the skills block: read it again for the next step.
            if skills_on && matches!(name.as_str(), "skill_load" | "skill_install" | "submit_plan") {
                skills_text = refresh_skills(core, st, &mut w, &ctx0, true).await;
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
        if finish.is_none() && !waiting {
            step_notice(&mut results, max_steps.saturating_sub(step));
        }
        st.transcript.push(Turn { role: Role::User, content: results });
        if finish.is_some() {
            break;
        }
        if waiting {
            w.text(&format!("\n\n_({})_", hold::WAITING_NOTICE));
            outcome = Outcome::Waiting;
            break;
        }
        core.set_state(AgentState::Thinking);
    }

    if !matches!(outcome, Outcome::Cancelled) && core.opts.auto_commit {
        auto_commit(core, &mut w, &input.text).await;
    }
    // After the turn: mask old tool results, persist the rolling summary, and report what the agent did.
    let failed = matches!(outcome, Outcome::Failed(_));
    compaction::end_of_turn(core, st, &eff).await;
    let mut stats = guard::take_stats(&mut st.guard, failed);
    stats.compactions = st.compaction.this_turn;
    stats.saved_tokens = compaction::saved(&st.compaction);
    core.env.record_stats(&ctx0, stats).await;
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
        Outcome::Done | Outcome::Waiting => MessageStatus::Complete,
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

async fn load_history(core: &Core, st: &mut ChatState, ctx: &AgentCtx, input: &UserInput, queued: &[MessageId], eff: &mlc_protocol::EffectiveTuning) {
    let limit = inject::history_limit(eff, core.opts.history_limit);
    if limit == 0 { return; }
    let mut msgs = match core.env.history(ctx, ctx.room, limit).await {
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
