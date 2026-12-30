//! External agent loop over `mlc_llm::AgentBackend` (Claude Code): the
//! backend runs its own tool loop; Malachite mirrors its events as parts.

use crate::actor::{Core, UserInput};
use crate::chat::{auto_commit, finish_turn_status};
use crate::limits;
use crate::prompt::{coordinator_system_prompt, is_coordinator, PromptOptions, COORDINATOR_DISALLOWED_CLAUDE_TOOLS, PRAGMA_DISALLOWED_CLAUDE_TOOLS};
use crate::tools::perceive::{self, Routes};
use crate::tools::EXTERNAL_FINISH_TASK;
use crate::writer::{CancelToken, MessageWriter};
use futures::StreamExt;
use mlc_llm::{AgentBackend, AgentEvent, AgentSession, AgentSessionConfig, Usage};
use mlc_protocol::media::{MAX_INPUT_MEDIA_BYTES_PER_REQUEST, MAX_INPUT_MEDIA_PER_REQUEST};
use mlc_protocol::ResolvedCapabilities;
use mlc_protocol::skills::hold;
use mlc_protocol::{AgentState, EffectiveTuning, MessageStatus, Part};
use std::sync::Arc;
use std::time::Duration;

/// How long to wait for the backend to acknowledge an interrupt.
const INTERRUPT_GRACE: Duration = Duration::from_secs(5);

/// Claude Code's own skill tools: Malachite's per-agent shelf is the only skill system (docs/specs/skills.md section 12).
const CLAUDE_SKILL_TOOLS: &[&str] = &["Skill", "SlashCommand"];
/// Held or denied results in a row that end a turn (docs/specs/skills.md section 7.4): the first and three repeats.
const STOP_AFTER_BLOCKED: u32 = hold::STOP_AFTER_REPEATS + 1;

pub(crate) struct ExternalState {
    backend: Arc<dyn AgentBackend>,
    session: Option<Box<dyn AgentSession>>,
    /// Repo map already given to this backend session.
    context_sent: bool,
    /// The loaded-skills block the last session was started with (outer `None`: no session was ever started here).
    /// The block is part of the session's fixed prompt, so a different block means a restart.
    skills_started: Option<Option<String>>,
    /// The Pragma block the last session was started with (outer `None`: no session was ever started here). Fixed with
    /// the prompt like the skills, so a different one means a restart (docs/specs/pragma.md §3).
    pragma_started: Option<Option<String>>,
    /// What the daemon resolved for the agent, as of this turn (how attachments reach the model). Its capability line
    /// is part of the session's fixed prompt, so a different line means a restart.
    caps: Option<ResolvedCapabilities>,
    /// The media routes from the model's own facts (`ModelCaps`), read once per model, for when the daemon resolved
    /// none.
    fallback: Option<(String, Routes)>,
}

impl ExternalState {
    pub fn new(backend: Arc<dyn AgentBackend>) -> Self {
        Self { backend, session: None, context_sent: false, skills_started: None, pragma_started: None, caps: None, fallback: None }
    }

    /// How images, PDFs and audio reach the model: what the daemon resolved, else the model's own facts.
    async fn routes(&mut self, core: &Core) -> Routes {
        let provider = self.backend.provider();
        if let Some(caps) = self.caps.as_ref().filter(|c| !c.items.is_empty()) {
            return Routes::resolve(Some(caps), &provider, None);
        }
        let model = core.shared.info.lock().spec.model.clone();
        if let Some((m, routes)) = &self.fallback
            && *m == model
        {
            return routes.clone();
        }
        let caps = match self.backend.models().await {
            Ok(models) => models.into_iter().find(|m| m.id == model).map(|m| m.caps),
            Err(e) => {
                tracing::debug!("model list unavailable, media goes to helpers: {e}");
                None
            }
        };
        let routes = Routes::resolve(None, &provider, caps.as_ref());
        self.fallback = Some((model, routes.clone()));
        routes
    }

    pub async fn shutdown(&mut self) {
        if let Some(s) = self.session.take()
            && let Err(e) = s.shutdown().await {
                tracing::warn!("agent session shutdown failed: {e}");
            }
    }

    /// A backend session (process) is running.
    pub fn has_session(&self) -> bool { self.session.is_some() }

    /// Idle reaping: stop the backend session but keep what is needed to
    /// resume it — the backend session id is persisted through
    /// `AgentEnv::save_backend_session`, and the next turn starts a new
    /// session with `resume_session` (no repo map re-injection). Returns true
    /// if a session was stopped.
    pub async fn suspend(&mut self) -> bool {
        if self.session.is_none() {
            return false;
        }
        self.shutdown().await;
        true
    }

    /// The loaded-skills block for this agent now (`None`: none, not offered here, or the Chordinator).
    async fn skills_now(core: &Core, ctx: &crate::env::AgentCtx) -> Option<String> {
        if is_coordinator(ctx) || !core.env.skills_enabled() {
            return None;
        }
        core.env.loaded_skills_prompt(ctx).await.map(|b| b.trim().to_string()).filter(|b| !b.is_empty())
    }

    /// The swarming instructions of an agent on Pragma, as its session's prompt has them.
    fn pragma_now(eff: &EffectiveTuning) -> Option<String> { eff.pragma.as_ref().map(|t| crate::preset::pragma_block(t, true)) }

    /// Start the session if there is none, with `eff` (what the daemon resolved for this agent: guardrail preset,
    /// speed, compaction, spawning, capabilities). When it is started with `--resume` after its prompt changed, the
    /// [`Resumed`] parts should also go in front of the first message (not verified that `--append-system-prompt` is
    /// honoured on resume: the message makes it work either way).
    async fn ensure_session(&mut self, core: &Core, eff: EffectiveTuning) -> Result<Resumed, String> {
        if self.session.is_some() { return Ok(Resumed::default()); }
        let ctx = core.ctx();
        let (model, effort, spec_prompt, soul) = {
            let info = core.shared.info.lock();
            (info.spec.model.clone(), info.spec.reasoning_effort.clone(), info.spec.system_prompt.clone(), info.spec.tuning.soul_text())
        };
        let coordinator = is_coordinator(&ctx);
        let opts = PromptOptions {
            delegates: vec![],
            decisions: !coordinator && core.env.decisions_enabled(),
            skills: !coordinator && core.env.skills_enabled(),
            media: !coordinator && core.env.media_enabled(),
            project_root: core.env.project_root(&ctx).await.map(|p| p.display().to_string()),
            // One line on what the model can do with its own tools (Read, WebSearch, WebFetch) and Malachite's. Fixed
            // with the rest of the prompt when the session starts.
            capabilities: eff.capabilities.clone(),
            pragma: eff.pragma.clone(),
        };
        let mut append = if is_coordinator(&ctx) {
            // The Chordinator's role prompt (user-editable file) replaces the worker prompt.
            coordinator_system_prompt(&ctx, &core.env.coordinator_prompt(&ctx).await)
        } else {
            crate::preset::external_prompt(eff.preset, &ctx, &opts)
        };
        if let Some(p) = spec_prompt.filter(|p| !p.trim().is_empty()) {
            append.push_str("\n\n## Your role (from the user who created you)\n");
            append.push_str(p.trim());
        }
        // The prompt is fixed when the session starts, so an edited soul applies when the session next starts (the
        // daemon restarts a session on a spec change).
        if let Some(section) = crate::inject::soul_section(soul.as_deref()) {
            append.push_str(&section);
        }
        // The skills the owner approved (pinned content only), on every start and restart of the session.
        let skills = Self::skills_now(core, &ctx).await;
        if let Some(block) = &skills {
            append.push_str("\n\n");
            append.push_str(block);
        }
        let resume = core.env.load_backend_session(&ctx).await.unwrap_or(None);
        if resume.is_some() { self.context_sent = true; }
        let changed_on_resume = resume.is_some() && matches!(&self.skills_started, Some(prev) if *prev != skills);
        let line = caps_line(&ctx, eff.capabilities.as_ref());
        let line_changed = resume.is_some() && self.skills_started.is_some() && caps_line(&ctx, self.caps.as_ref()) != line;
        // A conversation that began without Pragma, or that this actor did not start (the slider starts a new one), is
        // told in its next message too; after an idle stop of the same actor it is not repeated.
        let pragma = Self::pragma_now(&eff);
        let pragma_new = pragma.clone().filter(|_| resume.is_some() && self.pragma_started.as_ref() != Some(&pragma));
        let mut disallowed: Vec<&str> = if coordinator { COORDINATOR_DISALLOWED_CLAUDE_TOOLS.to_vec() } else { CLAUDE_SKILL_TOOLS.to_vec() };
        if !coordinator && (pragma.is_some() || core.env.task_form(&ctx).is_some()) {
            disallowed.extend(PRAGMA_DISALLOWED_CLAUDE_TOOLS);
        }
        let (env, extra_write_paths) = core.env.session_env(&ctx).await;
        self.caps = eff.capabilities.clone();
        let cfg = AgentSessionConfig {
            model,
            cwd: ctx.workdir.clone(),
            system_prompt_append: append,
            resume_session: resume,
            agent_id: ctx.agent.to_string(),
            daemon_socket: core.env.daemon_socket(),
            mlc_binary: core.env.mlc_binary(),
            reasoning_effort: mlc_protocol::reasoning::request_effort(effort.as_deref()).map(str::to_string),
            env,
            extra_write_paths,
            disallowed_tools: disallowed.into_iter().map(str::to_string).collect(),
            tuning: eff,
            // The attachment inbox, outside the working copy: Read opens the files saved there.
            extra_read_dirs: core.env.read_dirs(&ctx).await,
            project_dirs: core.env.project_root(&ctx).await.into_iter().collect(),
        };
        let session = self.backend.start(cfg).await.map_err(|e| format!("failed to start agent backend: {e}"))?;
        self.session = Some(session);
        self.skills_started = Some(skills.clone());
        self.pragma_started = Some(pragma);
        Ok(Resumed {
            skills: if changed_on_resume { skills } else { None },
            caps_line: Some(line).filter(|l| line_changed && !l.is_empty()),
            pragma: pragma_new,
        })
    }
}

/// What changed in the fixed prompt of a session that was started again with `--resume`.
#[derive(Debug, Default)]
struct Resumed {
    /// The loaded-skills block.
    skills: Option<String>,
    /// The capability line ("- Can: …. Cannot: ….").
    caps_line: Option<String>,
    /// The Pragma block.
    pragma: Option<String>,
}

/// The capability line the session's prompt carries for `caps` (empty: none; the Chordinator's prompt has none).
fn caps_line(ctx: &crate::env::AgentCtx, caps: Option<&ResolvedCapabilities>) -> String {
    match caps {
        Some(c) if !is_coordinator(ctx) => crate::capabilities::prompt_line(c, true, false),
        _ => String::new(),
    }
}

pub(crate) async fn run_turn(core: &Core, st: &mut ExternalState, input: UserInput, cancel: CancelToken) {
    let ctx = core.ctx();
    let mut w = MessageWriter::create(core.env.clone(), &ctx);
    *core.shared.current.lock() = Some(w.id());
    core.set_state(AgentState::Thinking);
    let mut usage = Usage::default();
    let provider = st.backend.provider();

    // Over its dollar cap (an API-key session reports its cost), or while its account waits for a limit: the turn ends
    // with the daemon's notice before the backend is started or asked (docs/specs/usage.md §4).
    if let Some(notice) = core.env.spend_check(&ctx).await {
        w.text(&limits::notice_text("", &notice));
        finish_turn_status(core, &mut w, usage, MessageStatus::Complete);
        return;
    }

    // What the daemon resolves now: a helper set up or removed, or the model's facts learned, changes what the agent
    // can do. Its line is fixed with the prompt when the session starts, so a new line restarts it (resumed); the
    // routes of this turn's attachments follow the new capabilities either way.
    let eff = core.env.effective(&ctx).await;
    if st.session.is_some() && caps_line(&ctx, st.caps.as_ref()) != caps_line(&ctx, eff.capabilities.as_ref()) {
        st.shutdown().await;
    }
    // A skill was loaded since the session started: its prompt is fixed at start, so restart it (resumed).
    if st.session.is_some()
        && let Some(started) = &st.skills_started
        && *started != ExternalState::skills_now(core, &ctx).await
    {
        st.shutdown().await;
    }
    // Pragma was switched on or off, or its block changed: same.
    if st.session.is_some() && st.pragma_started.as_ref() != Some(&ExternalState::pragma_now(&eff)) {
        st.shutdown().await;
    }
    if st.session.is_some() {
        st.caps = eff.capabilities.clone();
    }
    let resumed = match st.ensure_session(core, eff).await {
        Ok(r) => r,
        Err(e) => {
            w.text(&e);
            finish_turn_status(core, &mut w, usage, MessageStatus::Failed { error: e });
            return;
        }
    };
    if let Some(block) = &resumed.skills {
        w.push(Part::ContextInjected { summary: "Skills updated".into(), tokens: mlc_llm::estimate_tokens(block) });
    }
    if let Some(line) = &resumed.caps_line {
        w.push(Part::ContextInjected { summary: "Capabilities updated".into(), tokens: mlc_llm::estimate_tokens(line) });
    }
    if let Some(block) = &resumed.pragma {
        w.push(Part::ContextInjected { summary: "Pragma".into(), tokens: mlc_llm::estimate_tokens(block) });
    }

    let mut text = input.turn_text(ctx.agent, ctx.room);
    // Attachments: images go with the message when the model sees them, every file is saved where Read opens it,
    // audio and documents arrive as a helper's text (helpers look at the same time).
    let mut media = Vec::new();
    if !input.attachments.is_empty() {
        let routes = st.routes(core).await;
        let room = (MAX_INPUT_MEDIA_PER_REQUEST, MAX_INPUT_MEDIA_BYTES_PER_REQUEST);
        let files = tokio::select! {
            f = perceive::attachments_for_turn(&*core.env, &ctx, &input.attachments, &routes, true, room) => f,
            _ = cancel.cancelled() => {
                finish_turn_status(core, &mut w, usage, MessageStatus::Cancelled);
                return;
            }
        };
        for (summary, tokens) in files.chips {
            w.push(Part::ContextInjected { summary, tokens });
        }
        text = perceive::with_notes(text, &files.notes);
        media = files.media.into_iter().map(|(m, _)| m).collect();
    }
    if let Some(block) = resumed.skills {
        text = format!("<malachite-context>\n{block}\n</malachite-context>\n\n{text}");
    }
    if let Some(line) = resumed.caps_line {
        text = format!("<malachite-context>\nWhat you can do changed:\n{line}\n</malachite-context>\n\n{text}");
    }
    if let Some(block) = resumed.pragma {
        text = format!("<malachite-context>\n{block}\n</malachite-context>\n\n{text}");
    }
    // No repo map for the Chordinator: it acts without an upfront scan.
    if is_coordinator(&ctx) {
        st.context_sent = true;
    }
    if !st.context_sent {
        st.context_sent = true;
        let budget = core.opts.repo_map_budget.unwrap_or(2000);
        if budget > 0
            && let Ok((map, tokens)) = core.env.repo_map(&ctx, budget, Some(&input.text)).await
                && !map.trim().is_empty() {
                    let tokens = if tokens == 0 { mlc_llm::estimate_tokens(&map) } else { tokens };
                    w.push(Part::ContextInjected { summary: "Repository map".into(), tokens });
                    text = format!("<malachite-context>\nRepository map (snapshot of the project index):\n{map}\n</malachite-context>\n\n{text}");
                }
    }

    let session = st.session.as_ref().expect("session started");
    let send = if media.is_empty() { session.send(text) } else { session.send_with_media(text, media) };
    let started = tokio::select! {
        r = send => Some(r),
        _ = cancel.cancelled() => None,
    };
    let mut stream = match started {
        None => {
            let _ = session.interrupt().await;
            finish_turn_status(core, &mut w, usage, MessageStatus::Cancelled);
            return;
        }
        Some(Err(e)) => {
            // The process is probably gone; restart (with resume) next turn.
            st.session = None;
            // Refused for a limit that lasts longer than a retry: a hold, not a failure.
            if let Some(req) = limits::Limits::default().hold_for(&provider, &e, mlc_protocol::now_ms()) {
                w.text(&limits::notice_text("", &limits::notice(&req, mlc_protocol::now_ms())));
                core.env.limit_reached(&ctx, req).await;
                finish_turn_status(core, &mut w, usage, MessageStatus::Complete);
                return;
            }
            let error = e.to_string();
            finish_turn_status(core, &mut w, usage, MessageStatus::Failed { error });
            return;
        }
        Some(Ok(s)) => s,
    };

    let mut status = MessageStatus::Complete;
    // `finish_task` goes daemon → `invoke_tool` (which commits), not through
    // this actor: watch the backend's events for a successful call.
    let mut finish_call: Option<(String, String)> = None;
    let mut finish: Option<String> = None;
    let mut cancelled = false;
    let mut waiting = false;
    let mut blocked_streak = 0u32;
    let mut session_broken = false;
    // What Claude said about its limits this turn; a turn that fails after a window said it is at its limit is a hold.
    let mut limits = limits::Limits::default();
    let mut held: Option<crate::env::HoldRequest> = None;
    loop {
        let ev = if cancelled {
            match tokio::time::timeout(INTERRUPT_GRACE, stream.next()).await {
                Ok(ev) => ev,
                Err(_) => break,
            }
        } else {
            tokio::select! {
                ev = stream.next() => ev,
                _ = cancel.cancelled() => {
                    cancelled = true;
                    status = MessageStatus::Cancelled;
                    if let Err(e) = session.interrupt().await {
                        tracing::warn!("interrupt failed: {e}");
                    }
                    continue;
                }
            }
        };
        match ev {
            None => {
                if !cancelled {
                    session_broken = true;
                    status = MessageStatus::Failed { error: "the agent backend ended the turn unexpectedly".into() };
                }
                break;
            }
            Some(Err(e)) => {
                if !cancelled {
                    session_broken = true;
                    match limits.hold_for(&provider, &e, mlc_protocol::now_ms()) {
                        Some(req) => held = Some(req),
                        None => status = MessageStatus::Failed { error: e.to_string() },
                    }
                }
                break;
            }
            Some(Ok(ev)) => match ev {
                AgentEvent::SessionStarted { session_id } => {
                    if let Err(e) = core.env.save_backend_session(&core.ctx(), &session_id).await {
                        tracing::warn!("saving backend session failed: {e:#}");
                    }
                }
                AgentEvent::TextDelta { text } => w.text(&text),
                AgentEvent::ReasoningDelta { text } => w.reasoning(&text),
                AgentEvent::ToolCall { call_id, name, input } => {
                    if is_finish_task(&name)
                        && let Some(summary) = input.get("summary").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty())
                    {
                        finish_call = Some((call_id.clone(), summary.trim().to_string()));
                    }
                    w.push(Part::ToolCall { call_id, name: name.clone(), input });
                    if !cancelled { core.set_state(AgentState::RunningTool { name }); }
                }
                AgentEvent::ToolResult { call_id, output, is_error } => {
                    if !is_error && finish_call.as_ref().is_some_and(|(id, _)| *id == call_id) {
                        finish = finish_call.take().map(|(_, summary)| summary);
                    }
                    // HELD / DENIED results in a row: the owner has to act. End the turn, the same way a cancel does.
                    if hold::is_blocked_result(&output) { blocked_streak += 1 } else { blocked_streak = 0 }
                    w.push(Part::ToolResult { call_id, output: crate::tools::truncate(output), is_error });
                    if !cancelled && blocked_streak >= STOP_AFTER_BLOCKED {
                        cancelled = true;
                        waiting = true;
                        status = MessageStatus::Complete;
                        w.text(&format!("\n\n_({})_", hold::WAITING_NOTICE));
                        if let Err(e) = session.interrupt().await {
                            tracing::warn!("interrupt failed: {e}");
                        }
                    }
                    if !cancelled { core.set_state(AgentState::Thinking); }
                }
                AgentEvent::Usage(u) => {
                    usage.input_tokens += u.input_tokens;
                    usage.output_tokens += u.output_tokens;
                    usage.cached_tokens += u.cached_tokens;
                }
                // What Claude says about the account's usage (docs/specs/usage.md §4): not content; the daemon books it.
                AgentEvent::Meter(meter) => {
                    limits.observe(&provider, &meter);
                    core.env.record_meter(&ctx, meter).await;
                }
                AgentEvent::TurnDone { error } => {
                    if !cancelled
                        && let Some(error) = error {
                            // Refused after Claude said a window is at its limit: wait for the reset, not Failed.
                            match limits.rejected() {
                                Some(req) => held = Some(req),
                                None => status = MessageStatus::Failed { error },
                            }
                        }
                    break;
                }
            },
        }
    }
    drop(stream);
    if session_broken
        && let Some(s) = st.session.take() {
            let _ = s.shutdown().await;
        }

    if let Some(req) = &held {
        w.text(&limits::notice_text(&w.msg.text(), &limits::notice(req, mlc_protocol::now_ms())));
    }
    if (!cancelled || waiting) && core.opts.auto_commit {
        auto_commit(core, &mut w, &input).await;
    }
    // Before the turn ends, so the hold is in place when the agent goes idle.
    if let Some(req) = held {
        core.env.limit_reached(&ctx, req).await;
    }
    finish_turn_status(core, &mut w, usage, status);
    if let Some(summary) = finish {
        *core.shared.finish.lock() = Some(summary);
    }
}

fn is_finish_task(name: &str) -> bool { name == EXTERNAL_FINISH_TASK || name == "finish_task" }
