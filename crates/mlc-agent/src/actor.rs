//! Per-agent actor: one tokio task per agent with a mailbox.

use crate::chat::ChatState;
use crate::env::{AgentCtx, AgentEnv};
use crate::external::ExternalState;
use crate::tools::PermissionUi;
use crate::writer::{CancelToken, MessageWriter};
use futures::FutureExt;
use futures::future::BoxFuture;
use mlc_llm::Backend;
use mlc_protocol::mention::{handle, Delivery, MentionRole, MentionedBy};
use mlc_protocol::{
    AgentId, AgentInfo, AgentState, Attachment, Author, Event, MessageId, Part, PermissionMode,
    PermissionRequest, Room,
};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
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
    /// A posted message routed to this agent (a mention, the routing rule,
    /// "Bring online", a hand-off by the Chordinator): the text with its
    /// mention tokens taken out plus the structured `mentioned_by` (who, where,
    /// why, which memory records matter). `room_label` names the message's
    /// room (`#general`) for when it is not the agent's own room.
    Deliver { delivery: Delivery, room_label: Option<String> },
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
    /// Model steps (requests) after which a turn makes way for a message that waits. Default 64. While nothing waits the
    /// agent goes on with its work.
    pub share_steps: u32,
    /// Max model steps (requests) per user turn, a check against a turn that never ends. Default 512.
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
    /// transparently starts a new process with `--resume`. The agent stays
    /// online. `None` = never. Default 10 minutes
    /// (`mlc_protocol::lifecycle::IDLE_RELEASE_MS`, owner decision 1).
    pub idle_stop: Option<Duration>,
}

/// Default [`AgentOptions::idle_stop`].
pub(crate) const DEFAULT_IDLE_STOP: Duration = Duration::from_millis(mlc_protocol::lifecycle::IDLE_RELEASE_MS);

/// Longest [`AgentHandle::current_task`] (characters).
const TASK_LABEL_MAX: usize = 120;

impl Default for AgentOptions {
    fn default() -> Self {
        Self {
            context_window: None,
            share_steps: 64,
            max_steps: 512,
            compact_threshold: 0.7,
            repo_map_budget: None,
            auto_commit: true,
            history_limit: 200,
            idle_stop: Some(DEFAULT_IDLE_STOP),
        }
    }
}

pub(crate) struct Shared {
    pub info: Mutex<AgentInfo>,
    pub current: Mutex<Option<MessageId>>,
    /// Summary of a successful `finish_task` in the current turn; the actor
    /// posts it and releases the task's resources once the turn is over.
    pub finish: Mutex<Option<String>>,
    /// First line of the message the running turn answers.
    pub task: Mutex<Option<String>>,
    /// Id of the message the running turn answers (`None` when idle).
    pub input: Mutex<Option<MessageId>>,
    /// Turns started so far (identifies the running turn).
    pub turns: AtomicU64,
    /// When the agent last started or ended a turn (ms since the epoch).
    pub last_active_ms: AtomicU64,
    /// The backend holds a process (external) or its conversation in memory
    /// (chat loop); false once an idle external process was released.
    pub resident: AtomicBool,
    /// Inputs sent to the mailbox that no turn has taken yet.
    pub pending: AtomicUsize,
    /// A turn has taken its input and has not ended. Set before the input
    /// stops counting as waiting and cleared before the state reads idle
    /// again, so whoever reads the state and then this never sees rest in
    /// between.
    pub begun: AtomicBool,
    /// Stops the running turn (`None` when idle).
    pub cancel: Mutex<Option<CancelToken>>,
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
    pub fn send(&self, cmd: AgentCommand) -> bool {
        let input = matches!(cmd, AgentCommand::UserMessage { .. } | AgentCommand::Deliver { .. });
        if input {
            self.shared.pending.fetch_add(1, Ordering::SeqCst);
        }
        let ok = self.tx.send(cmd).is_ok();
        if input && !ok {
            take_pending(&self.shared);
        }
        ok
    }
    /// The agent has something to do, even while its state still reads idle: a
    /// message waits (in its mailbox or queue), or a turn has taken one (it may
    /// only be being prepared). Stopping it now would cut that.
    pub fn has_pending_input(&self) -> bool { self.queued() || self.shared.begun.load(Ordering::SeqCst) }
    /// Nothing waits, runs or ends. Between the end of a turn (its state reads
    /// idle) and this, the finish summary of a task is posted.
    pub fn at_rest(&self) -> bool { !self.queued() && self.shared.task.lock().is_none() }
    /// A message no turn has taken yet waits in its mailbox or queue.
    pub fn queued(&self) -> bool { self.shared.pending.load(Ordering::SeqCst) > 0 }
    /// Forward a human message.
    pub fn user_message(&self, text: impl Into<String>) -> bool {
        self.send(AgentCommand::UserMessage { text: text.into(), author: Author::Human, message: None })
    }
    /// Cancel the running turn. It takes effect before this returns: the turn
    /// asks its model nothing more, whatever a tool call it waits on answers.
    /// (Through the mailbox the cancel could come after that answer.)
    pub fn cancel(&self) -> bool {
        if let Some(turn) = &*self.shared.cancel.lock() {
            turn.cancel();
            return self.is_alive();
        }
        self.send(AgentCommand::Cancel)
    }
    pub fn set_mode(&self, mode: PermissionMode) -> bool { self.send(AgentCommand::SetMode(mode)) }
    pub fn is_alive(&self) -> bool { !*self.done.borrow() && !self.tx.is_closed() }
    /// First line of the message the running turn answers (`None` when idle).
    pub fn current_task(&self) -> Option<String> { self.shared.task.lock().clone() }
    /// Id of the posted message the running turn answers (`None` when idle,
    /// or when the turn came from text without a message).
    pub fn current_input(&self) -> Option<MessageId> { *self.shared.input.lock() }
    /// Number of turns started so far: tells one turn from the next (the
    /// daemon checks the Chordinator searched memory in the turn it hands work over).
    pub fn turn(&self) -> u64 { self.shared.turns.load(Ordering::SeqCst) }
    /// When the agent last started or ended a turn (ms since the epoch; its
    /// spawn time before the first turn).
    pub fn last_active_ms(&self) -> mlc_protocol::Millis { self.shared.last_active_ms.load(Ordering::Relaxed) }
    /// Its backend is resident: a chat-loop agent while its actor runs, an
    /// external agent while its backend process runs (released after
    /// [`AgentOptions::idle_stop`], resumed by the next message).
    pub fn is_resident(&self) -> bool { self.is_alive() && self.shared.resident.load(Ordering::Relaxed) }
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
    // A chat-loop agent keeps its conversation in the actor; an external one
    // starts its process lazily, on the first message.
    let resident = matches!(backend, Backend::Chat(_));
    let shared = Arc::new(Shared {
        info: Mutex::new(info.clone()),
        current: Mutex::new(None),
        finish: Mutex::new(None),
        task: Mutex::new(None),
        input: Mutex::new(None),
        turns: AtomicU64::new(0),
        last_active_ms: AtomicU64::new(mlc_protocol::now_ms()),
        resident: AtomicBool::new(resident),
        pending: AtomicUsize::new(0),
        begun: AtomicBool::new(false),
        cancel: Mutex::new(None),
    });
    let kind = match backend {
        Backend::Chat(b) => Kind::Chat(Box::new(ChatState::new(b))),
        Backend::Agent(b) => Kind::External(ExternalState::new(b)),
    };
    let runner = Runner { core: Core { env: env.clone(), shared: shared.clone(), opts }, kind };
    env.emit(Event::AgentUpserted(info.clone()));
    let (after, env) = (shared.clone(), env);
    tokio::spawn(async move {
        if AssertUnwindSafe(actor_main(runner, rx, done_tx)).catch_unwind().await.is_err() {
            died(&after, &*env);
        }
    });
    AgentHandle { id: info.id, tx, shared, done: done_rx }
}

/// The agent's task panicked (a bug of Malachite). Without this its state would read "thinking" for good, with nobody
/// at work. The streaming message was ended by its writer; turning the agent on again starts it anew.
fn died(shared: &Shared, env: &dyn AgentEnv) {
    let id = shared.info.lock().id;
    tracing::error!("agent {id}: its task panicked; the agent is off");
    shared.pending.store(0, Ordering::SeqCst);
    shared.resident.store(false, Ordering::Relaxed);
    *shared.cancel.lock() = None;
    *shared.current.lock() = None;
    *shared.finish.lock() = None;
    *shared.task.lock() = None;
    *shared.input.lock() = None;
    set_state(shared, env, AgentState::Failed { error: "Malachite had an internal error in this agent's turn (details in mlcd.log).".into() });
}

pub(crate) struct UserInput {
    pub text: String,
    pub author: Author,
    pub message: Option<MessageId>,
    /// Why it reached this agent (a routed message); `None` for plain input.
    pub mentioned_by: Option<MentionedBy>,
    /// Name of `mentioned_by.room` (`#general`), when known.
    pub room_label: Option<String>,
    /// Files attached to the message. Each loop turns them into what its model can take: the file itself, a helper's
    /// text, or a note that nobody can look at it (`tools::perceive::attachments_for_turn`).
    pub attachments: Vec<Attachment>,
}

impl UserInput {
    pub fn plain(text: String, author: Author, message: Option<MessageId>) -> Self {
        Self { text, author, message, mentioned_by: None, room_label: None, attachments: Vec::new() }
    }

    /// What the model sees for this input. Plain text for a person writing in
    /// the agent's own room; otherwise a one-paragraph header with the
    /// structured `mentioned_by` (who, where, why, memory ids) above the text.
    pub fn turn_text(&self, me: AgentId, own_room: Room) -> String {
        let base = match self.author {
            Author::Human => self.text.clone(),
            Author::Agent(id) => format!("[Message from agent {id}]\n{}", self.text),
            Author::System => format!("[System notice]\n{}", self.text),
        };
        let Some(mb) = &self.mentioned_by else { return base };
        let others: Vec<String> = mb.mentioned.iter().filter(|a| a.id != me).map(|a| format!("@{}", handle(&a.name))).collect();
        let elsewhere = mb.room != own_room;
        let routine = matches!(mb.role, MentionRole::Addressed | MentionRole::Routed);
        if !elsewhere && routine && others.is_empty() && mb.memory.is_empty() {
            return base;
        }
        let from = match mb.author {
            Author::Human => "The person".to_string(),
            Author::Agent(id) => format!("Agent {id}"),
            Author::System => "Malachite".to_string(),
        };
        let label = self.room_label.clone().unwrap_or_else(|| "another room".into());
        let at = if elsewhere { format!(" in {label}") } else { String::new() };
        let id = mb.message;
        let mut head = vec![match &mb.role {
            MentionRole::Addressed => format!("{from} mentioned you{at} (message {id:?})."),
            MentionRole::Routed => format!("{from} wrote this{at} without naming an agent; the routing rule sent it to you (message {id:?})."),
            MentionRole::Coordinator => format!(
                "{from} mentioned you together with {}{at} (message {id:?}). They already have this message and do the work: coordinate only, and do not hand it to them again.",
                if others.is_empty() { "other agents".to_string() } else { others.join(", ") }
            ),
            MentionRole::Delegated { by } => format!("Handed over to you by agent {by} (message {id:?})."),
        }];
        if !others.is_empty() && mb.role != MentionRole::Coordinator {
            head.push(format!("Also mentioned: {}.", others.join(", ")));
        }
        if !mb.memory.is_empty() {
            let ids: Vec<String> = mb.memory.iter().map(|m| format!("{m:?}")).collect();
            head.push(format!(
                "Relevant memory: {} (read them with memory_get before you start; don't re-derive what they settle).",
                ids.join(", ")
            ));
        }
        if elsewhere {
            head.push(format!("Your reply appears in your own room; if they expect an answer in {label}, post a short one there with post_message."));
        }
        format!("[{}]\n{}", head.join(" "), self.text)
    }
}

pub(crate) enum Kind {
    Chat(Box<ChatState>),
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

    /// `finish_task` succeeded during the last turn (its commit already
    /// happened in the tool): post the summary to the agent's room and let
    /// the daemon release the task's resources ([`AgentEnv::release_task`]:
    /// sandbox tmp, scratchpad code; its builds come to rest). The agent stays online and idle: its backend
    /// session, working copy and branch stay, and the next message is a new
    /// task.
    async fn finish_task(&mut self, summary: String) {
        let ctx = self.core.ctx();
        let text = format!("**Task finished.** {summary}");
        if let Err(e) = self.core.env.post_message(&ctx, ctx.room, &text).await {
            tracing::warn!("agent {}: posting the finish summary failed: {e:#}", ctx.agent);
        }
        if let Err(e) = self.core.env.release_task(&ctx).await {
            tracing::warn!("agent {}: release_task failed: {e:#}", ctx.agent);
        }
        tracing::info!("agent {} finished its task; it stays online", ctx.agent);
    }

    /// Is the backend resident (see [`AgentHandle::is_resident`])?
    fn is_resident(&self) -> bool {
        match &self.kind {
            Kind::Chat(_) => true,
            Kind::External(st) => st.has_session(),
        }
    }

    /// Does this agent hold a backend process that idles?
    fn has_idle_process(&self) -> bool { matches!(&self.kind, Kind::External(st) if st.has_session()) }

    /// Idle release: stop the backend process, keep its session for
    /// `--resume`, and let the env end whatever the process left behind.
    async fn idle_stop(&mut self) {
        if let Kind::External(st) = &mut self.kind
            && st.suspend().await
        {
            self.core.shared.resident.store(false, Ordering::Relaxed);
            let ctx = self.core.ctx();
            self.core.env.process_released(&ctx).await;
            tracing::info!("agent {} idle: backend process stopped (resumes on the next message)", ctx.agent);
        }
    }
}

fn runner_idle_stop(r: Option<&Runner>) -> Option<Duration> {
    r.and_then(|r| r.core.opts.idle_stop).filter(|d| !d.is_zero())
}

pub(crate) fn set_state(shared: &Shared, env: &dyn AgentEnv, state: AgentState) {
    if state.lifecycle() != mlc_protocol::lifecycle::Lifecycle::Busy {
        shared.begun.store(false, Ordering::SeqCst);
    }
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

/// One input fewer is waiting.
fn take_pending(shared: &Shared) {
    let _ = shared.pending.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
}

/// Apply one mailbox command; true when the actor must stop.
fn take_command(cmd: Option<AgentCommand>, queue: &mut VecDeque<UserInput>, token: Option<&CancelToken>, shared: &Shared, env: &dyn AgentEnv) -> bool {
    match cmd {
        None | Some(AgentCommand::Stop) => {
            if let Some(t) = token { t.cancel(); }
            return true;
        }
        Some(AgentCommand::Cancel) => {
            if let Some(t) = token { t.cancel(); }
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
            queue.push_back(UserInput::plain(text, author, message));
        }
        Some(AgentCommand::Deliver { delivery, room_label }) => {
            let mb = delivery.mentioned_by;
            queue.push_back(UserInput {
                text: delivery.text,
                author: mb.author,
                message: Some(mb.message),
                mentioned_by: Some(mb),
                room_label,
                attachments: delivery.attachments,
            });
        }
    }
    false
}

/// The inputs behind the running turn, stored while they wait (chat agents): they live in this task alone, and a crash
/// would lose them.
struct Behind {
    on: bool,
    running: Option<crate::asks::Ask>,
    /// Something may be stored (at the start: by the process before).
    stored: bool,
}

impl Behind {
    async fn store(&mut self, env: &dyn AgentEnv, ctx: &AgentCtx, queue: &VecDeque<UserInput>) {
        let waiting = if self.on { crate::asks::waiting(self.running.as_ref(), queue.iter(), ctx) } else { None };
        if self.on && (self.stored || waiting.is_some()) {
            self.stored = waiting.is_some();
            env.save_waiting(ctx, waiting).await;
        }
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
    let idle_stop = runner_idle_stop(idle.as_ref());
    // When the idle backend process is stopped (set while nothing runs).
    let mut idle_deadline: Option<tokio::time::Instant> = None;
    let mut behind = Behind { on: matches!(idle.as_ref().map(|r| &r.kind), Some(Kind::Chat(_))), running: None, stored: true };

    loop {
        if running.is_none() {
            // Read what is already in the mailbox before starting a turn: a
            // Stop sent after an input must not start that input's turn.
            while !stopping {
                let Ok(cmd) = rx.try_recv() else { break };
                stopping = take_command(Some(cmd), &mut queue, token.as_ref(), &shared, &*env);
            }
            if stopping { break; }
            if let Some(input) = queue.pop_front() {
                let mut r = idle.take().expect("runner is idle");
                let tok = CancelToken::new();
                let queued: Vec<MessageId> = queue.iter().filter_map(|q| q.message).collect();
                let ctx = r.core.ctx();
                behind.running = crate::asks::Ask::untaken(&input, &ctx);
                if let Kind::Chat(st) = &mut r.kind {
                    st.recall(&r.core).await;
                }
                if !queue.is_empty() {
                    behind.store(&*env, &ctx, &queue).await;
                }
                token = Some(tok.clone());
                *shared.cancel.lock() = Some(tok.clone());
                idle_deadline = None;
                *shared.task.lock() = Some(task_label(&input.text));
                *shared.input.lock() = input.message;
                shared.turns.fetch_add(1, Ordering::SeqCst);
                // In this order: there is no moment at which the input neither waits nor runs.
                shared.begun.store(true, Ordering::SeqCst);
                take_pending(&shared);
                if input.author == Author::System
                    && let Some(message) = input.message
                {
                    env.notice_taken(&r.core.ctx(), message, &input.text);
                }
                shared.last_active_ms.store(mlc_protocol::now_ms(), Ordering::Relaxed);
                shared.resident.store(true, Ordering::Relaxed);
                running = Some(Box::pin(r.turn(input, tok, queued)));
            }
        }

        tokio::select! {
            cmd = rx.recv(), if !stopping => {
                let waited = queue.len();
                if take_command(cmd, &mut queue, token.as_ref(), &shared, &*env) {
                    stopping = true;
                }
                if queue.len() > waited && running.is_some() {
                    let ctx = AgentCtx::from_info(&shared.info.lock());
                    behind.store(&*env, &ctx, &queue).await;
                }
            },
            r = async { running.as_mut().expect("running").await }, if running.is_some() => {
                let mut r = r;
                running = None;
                token = None;
                shared.begun.store(false, Ordering::SeqCst);
                *shared.cancel.lock() = None;
                behind.running = None;
                if queue.is_empty() {
                    behind.store(&*env, &r.core.ctx(), &queue).await;
                }
                let finish = shared.finish.lock().take();
                if let Some(summary) = finish {
                    r.finish_task(summary).await;
                }
                *shared.task.lock() = None;
                *shared.input.lock() = None;
                shared.last_active_ms.store(mlc_protocol::now_ms(), Ordering::Relaxed);
                shared.resident.store(r.is_resident(), Ordering::Relaxed);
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

    // Inputs no turn took (queued, or still in the mailbox): the env forgets
    // they reached this agent, so they can be delivered again.
    rx.close();
    while let Ok(cmd) = rx.try_recv() {
        if matches!(cmd, AgentCommand::UserMessage { .. } | AgentCommand::Deliver { .. }) {
            take_command(Some(cmd), &mut queue, None, &shared, &*env);
        }
    }
    shared.pending.store(0, Ordering::SeqCst);
    let dropped: Vec<MessageId> = queue.iter().filter_map(|q| q.message).collect();
    if !dropped.is_empty() {
        let ctx = AgentCtx::from_info(&shared.info.lock());
        env.inputs_dropped(&ctx, &dropped);
    }
    if let Some(Runner { core, kind: Kind::Chat(st) }) = &mut idle
        && !queue.is_empty()
    {
        crate::chat::inputs_dropped(core, st, &queue).await;
        behind.running = None;
        behind.store(&*env, &core.ctx(), &VecDeque::new()).await;
    }

    if let Some(mut r) = idle {
        r.shutdown().await;
        r.core.set_state(AgentState::Stopped);
    }
    shared.resident.store(false, Ordering::Relaxed);
    *shared.task.lock() = None;
    *shared.cancel.lock() = None;
    let _ = done.send(true);
}

/// What `/agent status` shows as the current task: the first non-empty line
/// of the message, at most [`TASK_LABEL_MAX`] characters.
fn task_label(text: &str) -> String {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    if line.chars().count() <= TASK_LABEL_MAX {
        return line.to_string();
    }
    let mut s: String = line.chars().take(TASK_LABEL_MAX - 1).collect();
    s.push('…');
    s
}
