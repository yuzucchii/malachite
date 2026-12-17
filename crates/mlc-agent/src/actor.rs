//! Per-agent actor: one tokio task per agent with a mailbox.

use crate::chat::ChatState;
use crate::env::{AgentCtx, AgentEnv};
use crate::external::ExternalState;
use crate::tools::PermissionUi;
use crate::writer::{CancelToken, MessageWriter};
use futures::future::BoxFuture;
use mlc_llm::Backend;
use mlc_protocol::{
    AgentId, AgentInfo, AgentState, Author, Event, Message, MessageId, MessageStatus, Part, PermissionMode,
    PermissionRequest,
};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};

/// Messages accepted by an agent's mailbox.
#[derive(Clone, Debug, PartialEq)]
pub enum AgentCommand {
    /// A new user turn. The daemon has already persisted/broadcast the
    /// message itself; the agent only adds it to its conversation. `message`
    /// is the id of that persisted message (used to avoid loading it twice
    /// from history), `author` who wrote it (human, or another agent).
    UserMessage { text: String, author: Author, message: Option<MessageId> },
    /// Cancel the running turn (queued messages stay queued).
    Cancel,
    /// Cancel the running turn, shut the backend down and end the actor.
    Stop,
    /// Change the permission mode (applies to the next tool call).
    SetMode(PermissionMode),
}

/// Tuning knobs. `Default` gives the documented behaviour.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentOptions {
    /// Override the model context window (tokens). Default: from `ChatBackend::models()`, else 128k.
    pub context_window: Option<u32>,
    /// Max model steps (requests) per user turn. Default 64.
    pub max_steps: u32,
    /// Compact when estimated prompt tokens exceed this fraction of the window. Default 0.7.
    pub compact_threshold: f32,
    /// Repo map budget in tokens; `None` = window/32 clamped to 500..=4000; `Some(0)` disables it.
    pub repo_map_budget: Option<u32>,
    /// Commit leftover changes after each turn. Default true.
    pub auto_commit: bool,
    /// Messages of the agent's room loaded into the transcript on its first turn. Default 200.
    pub history_limit: u32,
    /// External (Claude Code) agents: stop the backend process after this long
    /// without a turn; the backend session id is kept and the next message
    /// transparently starts a new process with `--resume`. `None` = never.
    /// Default 10 minutes.
    pub idle_stop: Option<Duration>,
    /// Hook for future long-lived (24/7) agents. `false` (default): the agent
    /// is task-scoped — it is told so, gets `finish_task`, and calling it ends
    /// the actor. `true`: no `finish_task` is offered (if an external agent
    /// calls it anyway, its work is committed and its summary posted, but it
    /// stays alive and idle).
    pub persistent: bool,
}

/// Default [`AgentOptions::idle_stop`].
pub(crate) const DEFAULT_IDLE_STOP: Duration = Duration::from_secs(10 * 60);

impl Default for AgentOptions {
    fn default() -> Self {
        Self {
            context_window: None,
            max_steps: 64,
            compact_threshold: 0.7,
            repo_map_budget: None,
            auto_commit: true,
            history_limit: 200,
            idle_stop: Some(DEFAULT_IDLE_STOP),
            persistent: false,
        }
    }
}

pub(crate) struct Shared {
    pub info: Mutex<AgentInfo>,
    pub current: Mutex<Option<MessageId>>,
    /// Summary of a successful `finish_task` in the current turn; the actor
    /// finishes the agent once the turn is over.
    pub finish: Mutex<Option<String>>,
}

/// Cloneable handle to a running agent actor.
#[derive(Clone)]
pub struct AgentHandle {
    id: AgentId,
    tx: mpsc::UnboundedSender<AgentCommand>,
    shared: Arc<Shared>,
    done: watch::Receiver<bool>,
}

impl std::fmt::Debug for AgentHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentHandle").field("id", &self.id).field("alive", &self.is_alive()).finish()
    }
}

impl AgentHandle {
    pub fn id(&self) -> AgentId { self.id }
    /// Snapshot of the agent (state, mode, token counters).
    pub fn info(&self) -> AgentInfo { self.shared.info.lock().clone() }
    /// Id of the message the current turn is streaming into, if any
    /// (to route `Request::CancelMessage`).
    pub fn current_message(&self) -> Option<MessageId> { *self.shared.current.lock() }
    /// Send a raw command. Returns false if the actor has exited.
    pub fn send(&self, cmd: AgentCommand) -> bool { self.tx.send(cmd).is_ok() }
    /// Forward a human message.
    pub fn user_message(&self, text: impl Into<String>) -> bool {
        self.send(AgentCommand::UserMessage { text: text.into(), author: Author::Human, message: None })
    }
    pub fn cancel(&self) -> bool { self.send(AgentCommand::Cancel) }
    pub fn set_mode(&self, mode: PermissionMode) -> bool { self.send(AgentCommand::SetMode(mode)) }
    pub fn is_alive(&self) -> bool { !*self.done.borrow() && !self.tx.is_closed() }
    /// Stop the agent and wait until its actor has exited.
    pub async fn stop(&self) {
        let _ = self.tx.send(AgentCommand::Stop);
        self.wait().await;
    }
    /// Wait until the actor has exited.
    pub async fn wait(&self) {
        let mut rx = self.done.clone();
        let _ = rx.wait_for(|d| *d).await;
    }
}

/// Spawn an agent actor with default options. Must be called inside a Tokio runtime.
pub fn spawn_agent(info: AgentInfo, backend: Backend, env: Arc<dyn AgentEnv>) -> AgentHandle {
    spawn_agent_with(info, backend, env, AgentOptions::default())
}

/// Spawn an agent actor. The agent starts `Idle` and emits `AgentUpserted`.
pub fn spawn_agent_with(mut info: AgentInfo, backend: Backend, env: Arc<dyn AgentEnv>, opts: AgentOptions) -> AgentHandle {
    let (tx, rx) = mpsc::unbounded_channel();
    let (done_tx, done_rx) = watch::channel(false);
    info.state = AgentState::Idle;
    let shared = Arc::new(Shared { info: Mutex::new(info.clone()), current: Mutex::new(None), finish: Mutex::new(None) });
    let kind = match backend {
        Backend::Chat(b) => Kind::Chat(ChatState::new(b)),
        Backend::Agent(b) => Kind::External(ExternalState::new(b)),
    };
    let runner = Runner { core: Core { env: env.clone(), shared: shared.clone(), opts }, kind };
    env.emit(Event::AgentUpserted(info.clone()));
    tokio::spawn(actor_main(runner, rx, done_tx));
    AgentHandle { id: info.id, tx, shared, done: done_rx }
}

pub(crate) struct UserInput {
    pub text: String,
    pub author: Author,
    pub message: Option<MessageId>,
}

pub(crate) enum Kind {
    Chat(ChatState),
    External(ExternalState),
}

/// Everything a turn needs besides the backend-specific state.
pub(crate) struct Core {
    pub env: Arc<dyn AgentEnv>,
    pub shared: Arc<Shared>,
    pub opts: AgentOptions,
}

pub(crate) struct Runner {
    pub core: Core,
    pub kind: Kind,
}

impl Core {
    pub fn ctx(&self) -> AgentCtx { AgentCtx::from_info(&self.shared.info.lock()) }

    pub fn set_state(&self, state: AgentState) { set_state(&self.shared, &*self.env, state); }

    pub fn add_usage(&self, input: u64, output: u64) {
        let mut info = self.shared.info.lock();
        info.input_tokens += input;
        info.output_tokens += output;
    }

}

impl Runner {
    async fn turn(mut self, input: UserInput, cancel: CancelToken, queued: Vec<MessageId>) -> Runner {
        match &mut self.kind {
            Kind::Chat(st) => crate::chat::run_turn(&self.core, st, input, cancel, &queued).await,
            Kind::External(st) => crate::external::run_turn(&self.core, st, input, cancel).await,
        }
        *self.core.shared.current.lock() = None;
        self
    }

    async fn shutdown(&mut self) {
        if let Kind::External(st) = &mut self.kind {
            st.shutdown().await;
        }
    }

    /// `finish_task` succeeded during the last turn: commit already happened
    /// in the tool. Release the backend, mark the agent `Finished`, post the
    /// summary to its room and let the daemon release the rest
    /// ([`AgentEnv::release_task`]). Returns false for persistent agents,
    /// which stay alive.
    async fn finish_task(&mut self, summary: String) -> bool {
        let ctx = self.core.ctx();
        let persistent = self.core.opts.persistent;
        if !persistent {
            self.shutdown().await;
            self.core.set_state(AgentState::Finished { summary: summary.clone() });
        }
        let text = if persistent { summary.clone() } else { format!("**Task finished.** {summary}") };
        if let Err(e) = self.core.env.post_message(&ctx, ctx.room, &text).await {
            tracing::warn!("agent {}: posting the finish summary failed: {e:#}", ctx.agent);
        }
        if persistent {
            return false;
        }
        if let Err(e) = self.core.env.release_task(&ctx).await {
            tracing::warn!("agent {}: release_task failed: {e:#}", ctx.agent);
        }
        tracing::info!("agent {} finished its task", ctx.agent);
        true
    }

    /// Does this agent hold a backend process that idles?
    fn has_idle_process(&self) -> bool { matches!(&self.kind, Kind::External(st) if st.has_session()) }

    /// Idle reaping: stop the backend process, keep its session for `--resume`.
    async fn idle_stop(&mut self) {
        if let Kind::External(st) = &mut self.kind
            && st.suspend().await
        {
            tracing::info!("agent {} idle: backend process stopped (resumes on the next message)", self.core.shared.info.lock().id);
        }
    }
}

fn runner_idle_stop(r: Option<&Runner>) -> Option<Duration> {
    r.and_then(|r| r.core.opts.idle_stop).filter(|d| !d.is_zero())
}

pub(crate) fn set_state(shared: &Shared, env: &dyn AgentEnv, state: AgentState) {
    let info = {
        let mut info = shared.info.lock();
        if info.state == state { return; }
        info.state = state;
        info.clone()
    };
    env.emit(Event::AgentUpserted(info));
}

/// Shows permission prompts inside the streaming message and mirrors the
/// agent state (`AwaitingPermission` ↔ `RunningTool`).
pub(crate) struct ActorUi<'a> {
    pub writer: &'a mut MessageWriter,
    pub core: &'a Core,
    pub tool: String,
    pub index: Option<usize>,
}

impl PermissionUi for ActorUi<'_> {
    fn requested(&mut self, req: &PermissionRequest) {
        self.index = Some(self.writer.push(Part::Permission { request: req.clone() }));
        self.core.set_state(AgentState::AwaitingPermission { request: req.id });
    }
    fn resolved(&mut self, req: &PermissionRequest) {
        let part = Part::Permission { request: req.clone() };
        match self.index.take() {
            Some(i) => self.writer.replace(i, part),
            None => {
                self.writer.push(part);
            }
        }
        self.core.set_state(AgentState::RunningTool { name: self.tool.clone() });
    }
}

async fn actor_main(runner: Runner, mut rx: mpsc::UnboundedReceiver<AgentCommand>, done: watch::Sender<bool>) {
    let shared = runner.core.shared.clone();
    let env = runner.core.env.clone();
    let mut idle: Option<Runner> = Some(runner);
    let mut running: Option<BoxFuture<'static, Runner>> = None;
    let mut token: Option<CancelToken> = None;
    let mut queue: VecDeque<UserInput> = VecDeque::new();
    let mut stopping = false;
    let mut finished = false;
    let idle_stop = runner_idle_stop(idle.as_ref());
    // When the idle backend process is stopped (set while nothing runs).
    let mut idle_deadline: Option<tokio::time::Instant> = None;

    loop {
        if running.is_none() {
            if stopping { break; }
            if let Some(input) = queue.pop_front() {
                let r = idle.take().expect("runner is idle");
                let tok = CancelToken::new();
                let queued: Vec<MessageId> = queue.iter().filter_map(|q| q.message).collect();
                token = Some(tok.clone());
                idle_deadline = None;
                running = Some(Box::pin(r.turn(input, tok, queued)));
            }
        }

        tokio::select! {
            cmd = rx.recv(), if !stopping => match cmd {
                None | Some(AgentCommand::Stop) => {
                    stopping = true;
                    queue.clear();
                    if let Some(t) = &token { t.cancel(); }
                }
                Some(AgentCommand::Cancel) => {
                    if let Some(t) = &token { t.cancel(); }
                }
                Some(AgentCommand::SetMode(mode)) => {
                    let info = {
                        let mut info = shared.info.lock();
                        info.spec.permission_mode = mode;
                        info.clone()
                    };
                    env.emit(Event::AgentUpserted(info));
                }
                Some(AgentCommand::UserMessage { text, author, message }) => {
                    queue.push_back(UserInput { text, author, message });
                }
            },
            r = async { running.as_mut().expect("running").await }, if running.is_some() => {
                let mut r = r;
                running = None;
                token = None;
                let finish = shared.finish.lock().take();
                if let Some(summary) = finish
                    && r.finish_task(summary).await
                {
                    finished = true;
                    break;
                }
                idle_deadline = idle_stop.filter(|_| r.has_idle_process()).map(|d| tokio::time::Instant::now() + d);
                idle = Some(r);
            }
            _ = async { tokio::time::sleep_until(idle_deadline.expect("deadline")).await },
                if running.is_none() && idle_deadline.is_some() && queue.is_empty() && !stopping =>
            {
                idle_deadline = None;
                if let Some(r) = idle.as_mut() {
                    r.idle_stop().await;
                }
            }
        }
    }

    if finished {
        // Anything still queued or already in the mailbox gets a notice; the
        // actor then exits, so later sends fail (`AgentHandle::send` → false,
        // `is_alive` → false) and the daemon answers those itself.
        rx.close();
        let mut unanswered = queue.len();
        while let Ok(cmd) = rx.try_recv() {
            if matches!(cmd, AgentCommand::UserMessage { .. }) {
                unanswered += 1;
            }
        }
        if unanswered > 0 {
            finished_notice(&shared, &*env);
        }
    } else if let Some(mut r) = idle {
        r.shutdown().await;
        r.core.set_state(AgentState::Stopped);
    }
    let _ = done.send(true);
}

/// System message for messages that reach an agent after `finish_task`.
fn finished_notice(shared: &Shared, env: &dyn AgentEnv) {
    let info = shared.info.lock().clone();
    let text = format!(
        "{} has finished its task and no longer takes messages. Spawn a new agent for follow-up work.",
        info.spec.name
    );
    env.emit(Event::MessageCreated(Message {
        id: MessageId::new(),
        category: info.category,
        room: info.room,
        author: Author::System,
        created_ms: mlc_protocol::now_ms(),
        parts: vec![Part::Text { text }],
        status: MessageStatus::Complete,
    }));
}
