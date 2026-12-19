//! External agent loop over `mlc_llm::AgentBackend` (Claude Code): the
//! backend runs its own tool loop; Malachite mirrors its events as parts.

use crate::actor::{Core, UserInput};
use crate::chat::{auto_commit, finish_turn_status};
use crate::prompt::{coordinator_system_prompt, is_coordinator, PromptOptions, COORDINATOR_DISALLOWED_CLAUDE_TOOLS};
use crate::tools::EXTERNAL_FINISH_TASK;
use crate::writer::{CancelToken, MessageWriter};
use futures::StreamExt;
use mlc_llm::{AgentBackend, AgentEvent, AgentSession, AgentSessionConfig, Usage};
use mlc_protocol::{AgentState, MessageStatus, Part};
use std::sync::Arc;
use std::time::Duration;

/// How long to wait for the backend to acknowledge an interrupt.
const INTERRUPT_GRACE: Duration = Duration::from_secs(5);

pub(crate) struct ExternalState {
    backend: Arc<dyn AgentBackend>,
    session: Option<Box<dyn AgentSession>>,
    /// Repo map already given to this backend session.
    context_sent: bool,
}

impl ExternalState {
    pub fn new(backend: Arc<dyn AgentBackend>) -> Self { Self { backend, session: None, context_sent: false } }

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

    async fn ensure_session(&mut self, core: &Core) -> Result<(), String> {
        if self.session.is_some() { return Ok(()); }
        let ctx = core.ctx();
        let (model, effort, spec_prompt, soul) = {
            let info = core.shared.info.lock();
            (info.spec.model.clone(), info.spec.reasoning_effort.clone(), info.spec.system_prompt.clone(), info.spec.tuning.soul_text())
        };
        let opts = PromptOptions { delegates: vec![] };
        // What the daemon resolved for this agent (guardrail preset, speed, compaction, spawning).
        let eff = core.env.effective(&ctx).await;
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
        let resume = core.env.load_backend_session(&ctx).await.unwrap_or(None);
        if resume.is_some() { self.context_sent = true; }
        let (env, extra_write_paths) = core.env.session_env(&ctx).await;
        let cfg = AgentSessionConfig {
            model,
            cwd: ctx.workdir.clone(),
            system_prompt_append: append,
            resume_session: resume,
            agent_id: ctx.agent.to_string(),
            daemon_socket: core.env.daemon_socket(),
            mlc_binary: core.env.mlc_binary(),
            reasoning_effort: effort,
            env,
            extra_write_paths,
            disallowed_tools: if is_coordinator(&ctx) {
                COORDINATOR_DISALLOWED_CLAUDE_TOOLS.iter().map(|t| t.to_string()).collect()
            } else {
                Vec::new()
            },
            tuning: eff,
        };
        let session = self.backend.start(cfg).await.map_err(|e| format!("failed to start agent backend: {e}"))?;
        self.session = Some(session);
        Ok(())
    }
}

pub(crate) async fn run_turn(core: &Core, st: &mut ExternalState, input: UserInput, cancel: CancelToken) {
    let ctx = core.ctx();
    let mut w = MessageWriter::create(core.env.clone(), &ctx);
    *core.shared.current.lock() = Some(w.id());
    core.set_state(AgentState::Thinking);
    let mut usage = Usage::default();

    if let Err(e) = st.ensure_session(core).await {
        w.text(&e);
        finish_turn_status(core, &mut w, usage, MessageStatus::Failed { error: e });
        return;
    }

    let mut text = input.turn_text(ctx.agent, ctx.room);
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
    let started = tokio::select! {
        r = session.send(text) => Some(r),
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
    let mut session_broken = false;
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
                    status = MessageStatus::Failed { error: e.to_string() };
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
                    w.push(Part::ToolResult { call_id, output: crate::tools::truncate(output), is_error });
                    if !cancelled { core.set_state(AgentState::Thinking); }
                }
                AgentEvent::Usage(u) => {
                    usage.input_tokens += u.input_tokens;
                    usage.output_tokens += u.output_tokens;
                    usage.cached_tokens += u.cached_tokens;
                }
                AgentEvent::TurnDone { error } => {
                    if !cancelled
                        && let Some(error) = error {
                            status = MessageStatus::Failed { error };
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

    if !cancelled && core.opts.auto_commit {
        auto_commit(core, &mut w, &input.text).await;
    }
    finish_turn_status(core, &mut w, usage, status);
    if let Some(summary) = finish {
        *core.shared.finish.lock() = Some(summary);
    }
}

fn is_finish_task(name: &str) -> bool { name == EXTERNAL_FINISH_TASK || name == "finish_task" }
