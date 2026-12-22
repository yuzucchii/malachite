//! Provider limits and dollar caps in the agent loops (docs/specs/usage.md §4): a long limit ends the turn Complete with
//! a notice and one `limit_reached` (no retries spent), short hints are still retried, meters reach `record_meter`, a
//! cap stops the turn before the model is asked, and a cancel still wins.

use anyhow::{anyhow, Result};
use futures::stream::BoxStream;
use futures::StreamExt;
use mlc_agent::*;
use mlc_llm::*;
use mlc_protocol::usage::{HoldReason, LimitStatus, UsageMeter, UsageWindow, HOLD_AFTER_MS};
use mlc_protocol::*;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const HOUR: u64 = 3_600_000;
// The short hint below is one the chat loop retries.
const _: () = assert!(5_000 < HOLD_AFTER_MS);

// ───────────────────────────── a small env that records usage ─────────────────────────────

#[derive(Default)]
struct UsageEnv {
    events: Mutex<Vec<Event>>,
    meters: Mutex<Vec<UsageMeter>>,
    holds: Mutex<Vec<HoldRequest>>,
    /// `spend_check` answers `None` this many times, then the notice (no notice: always `None`).
    cap: Mutex<Option<(u32, String)>>,
    spend_checks: AtomicU32,
}

impl UsageEnv {
    fn finished(&self) -> Vec<MessageStatus> {
        self.events.lock().iter().filter_map(|e| match e { Event::MessageFinished { status, .. } => Some(status.clone()), _ => None }).collect()
    }

    /// The agent's messages, rebuilt from the events.
    fn messages(&self) -> Vec<Message> {
        let mut out: Vec<Message> = vec![];
        for e in self.events.lock().iter() {
            match e {
                Event::MessageCreated(m) => out.push(m.clone()),
                Event::MessageDelta { id, delta, .. } => {
                    if let Some(m) = out.iter_mut().find(|m| m.id == *id) { m.apply(delta); }
                }
                Event::MessageFinished { id, status, .. } => {
                    if let Some(m) = out.iter_mut().find(|m| m.id == *id) { m.status = status.clone(); }
                }
                _ => {}
            }
        }
        out
    }

    fn last_text(&self) -> String { self.messages().pop().expect("a message").text() }

    fn streamed_text(&self) -> bool { self.events.lock().iter().any(|e| matches!(e, Event::MessageDelta { delta: PartDelta::Text { .. }, .. })) }
}

#[async_trait::async_trait]
impl AgentEnv for UsageEnv {
    fn emit(&self, event: Event) { self.events.lock().push(event); }
    async fn history(&self, _ctx: &AgentCtx, _room: Room, _limit: u32) -> Result<Vec<Message>> { Ok(vec![]) }
    async fn check_command(&self, _ctx: &AgentCtx, _command: &str) -> PolicyDecision { PolicyDecision::Allow }
    async fn request_permission(&self, _request: PermissionRequest) -> PermissionResolution { PermissionResolution::Denied { reason: None } }
    async fn exec(&self, _ctx: &AgentCtx, _req: ExecRequest) -> Result<ExecOutput> { Err(anyhow!("no shell here")) }
    async fn search_symbols(&self, _ctx: &AgentCtx, _query: &str, _limit: u32) -> Result<Vec<SymbolHit>> { Ok(vec![]) }
    async fn grep(&self, _ctx: &AgentCtx, _pattern: &str, _limit: u32) -> Result<Vec<GrepHit>> { Ok(vec![]) }
    async fn repo_map(&self, _ctx: &AgentCtx, _budget: u32, _focus: Option<&str>) -> Result<(String, u32)> { Ok((String::new(), 0)) }
    async fn outline(&self, _ctx: &AgentCtx, _path: &str) -> Result<Vec<SymbolHit>> { Ok(vec![]) }
    async fn list_channels(&self, _ctx: &AgentCtx) -> Result<Vec<ChannelListing>> { Ok(vec![]) }
    async fn post_message(&self, _ctx: &AgentCtx, _room: Room, _text: &str) -> Result<Message> { Err(anyhow!("no rooms here")) }
    async fn vcs_status(&self, _ctx: &AgentCtx) -> Result<Vec<FileChange>> { Ok(vec![]) }
    async fn vcs_diff(&self, _ctx: &AgentCtx, _path: Option<&str>) -> Result<Vec<FileChange>> { Ok(vec![]) }
    async fn commit(&self, _ctx: &AgentCtx, _message: &str) -> Result<Option<ChangesetInfo>> { Ok(None) }
    async fn delete_file(&self, _ctx: &AgentCtx, _path: &str) -> Result<()> { Err(anyhow!("no files here")) }

    async fn record_meter(&self, _ctx: &AgentCtx, meter: UsageMeter) { self.meters.lock().push(meter); }
    async fn limit_reached(&self, _ctx: &AgentCtx, req: HoldRequest) { self.holds.lock().push(req); }
    async fn spend_check(&self, _ctx: &AgentCtx) -> Option<String> {
        let n = self.spend_checks.fetch_add(1, Ordering::SeqCst);
        match &*self.cap.lock() {
            Some((free, notice)) if n >= *free => Some(notice.clone()),
            _ => None,
        }
    }
}

fn info(provider: ProviderId) -> AgentInfo {
    AgentInfo {
        id: AgentId::new(),
        category: CategoryId::new(),
        room: Room::channel(ChannelId::new()),
        spec: AgentSpec {
            name: "builder".into(),
            provider,
            model: "mock".into(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: Default::default(),
        },
        state: AgentState::Idle,
        branch: "agent/builder".into(),
        workdir: PathBuf::from("/fake/work/builder"),
        input_tokens: 0,
        output_tokens: 0,
        created_ms: 0,
        meta: Default::default(),
    }
}

/// Wait until `n` messages have finished; the status of the n-th.
async fn finished(env: &UsageEnv, n: usize) -> MessageStatus {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(s) = env.finished().get(n - 1) {
            return s.clone();
        }
        assert!(Instant::now() < deadline, "message {n} did not finish; events: {:#?}", env.events.lock());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn eventually(what: &str, f: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn windows(id: &str, status: LimitStatus, resets: u64) -> UsageMeter {
    UsageMeter::Windows { windows: vec![UsageWindow { resets_at_ms: Some(resets), used_pct: Some(100.0), ..UsageWindow::new(id, status) }] }
}

fn rate_limited(ms: Option<u64>) -> LlmError { LlmError::RateLimited { message: "slow down".into(), retry_after_ms: ms } }

// ───────────────────────────── a chat backend that can refuse ─────────────────────────────

enum Reply {
    /// The request is refused before anything streams.
    Refuse(LlmError),
    /// These items stream (an `Err` ends the stream).
    Stream(Vec<Result<ChatEvent, LlmError>>),
}

#[derive(Default)]
struct LimitChat {
    replies: Mutex<VecDeque<Reply>>,
    requests: Mutex<Vec<ChatRequest>>,
    /// Wait this long before each streamed item.
    delay: Option<Duration>,
}

impl LimitChat {
    fn new(replies: Vec<Reply>) -> Self { Self { replies: Mutex::new(replies.into()), ..Default::default() } }
    fn calls(&self) -> usize { self.requests.lock().len() }
}

#[async_trait::async_trait]
impl ChatBackend for LimitChat {
    fn provider(&self) -> ProviderId { ProviderId::Custom("mock".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(mlc_llm::mock::mock_models(&self.provider())) }
    async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
        self.requests.lock().push(req);
        let items = match self.replies.lock().pop_front() {
            Some(Reply::Refuse(e)) => return Err(e),
            Some(Reply::Stream(items)) => items,
            None => vec![Ok(ChatEvent::TextDelta { text: "ok".into() }), Ok(ChatEvent::Done { stop: StopReason::EndTurn })],
        };
        let delay = self.delay;
        Ok(futures::stream::iter(items)
            .then(move |item| async move {
                if let Some(d) = delay {
                    tokio::time::sleep(d).await;
                }
                item
            })
            .boxed())
    }
}

fn spawn_chat(chat: &Arc<LimitChat>, env: &Arc<UsageEnv>) -> AgentHandle {
    let opts = AgentOptions { auto_commit: false, ..Default::default() };
    spawn_agent_with(info(chat.provider()), Backend::Chat(chat.clone()), env.clone(), opts)
}

// ───────────────────────────── chat loop ─────────────────────────────

#[tokio::test]
async fn a_long_rate_limit_is_one_call_a_notice_and_one_hold() {
    let env = Arc::new(UsageEnv::default());
    let chat = Arc::new(LimitChat::new(vec![Reply::Refuse(rate_limited(Some(3 * HOUR)))]));
    let agent = spawn_chat(&chat, &env);
    let before = now_ms();
    agent.user_message("build it");
    assert_eq!(finished(&env, 1).await, MessageStatus::Complete);
    let after = now_ms();

    assert_eq!(chat.calls(), 1, "no retries are spent on a 3-hour limit");
    let holds = env.holds.lock().clone();
    assert_eq!(holds.len(), 1, "{holds:?}");
    let h = &holds[0];
    assert_eq!((&h.provider, h.reason, &h.window), (&ProviderId::Custom("mock".into()), HoldReason::LimitReached, &None));
    let until = h.until_ms.expect("a reset time");
    assert!(until >= before + 3 * HOUR && until <= after + 3 * HOUR, "until {until} not 3 h after {before}..{after}");
    let text = env.last_text();
    assert!(text.starts_with("_(Paused: mock's limit. Resumes ") && text.ends_with(".)_"), "{text}");
    assert_eq!(agent.info().state, AgentState::Idle, "waiting is not an error");

    // The next message is answered normally (the daemon decides when it runs).
    agent.user_message("again");
    assert_eq!(finished(&env, 2).await, MessageStatus::Complete);
    assert_eq!(env.last_text(), "ok");
    assert_eq!(env.holds.lock().len(), 1);
    agent.stop().await;
}

#[tokio::test]
async fn a_short_hint_is_still_retried() {
    let env = Arc::new(UsageEnv::default());
    let chat = Arc::new(LimitChat::new(vec![Reply::Refuse(rate_limited(Some(5_000)))]));
    let agent = spawn_chat(&chat, &env);
    let started = Instant::now();
    agent.user_message("build it");
    assert_eq!(finished(&env, 1).await, MessageStatus::Complete);
    assert!(started.elapsed() >= Duration::from_millis(4_900), "waited as the provider asked: {:?}", started.elapsed());
    assert_eq!(chat.calls(), 2);
    assert_eq!(env.last_text(), "ok");
    assert!(env.holds.lock().is_empty());
    agent.stop().await;
}

#[tokio::test]
async fn a_limit_in_the_middle_keeps_the_text_so_far() {
    let env = Arc::new(UsageEnv::default());
    let chat = Arc::new(LimitChat::new(vec![Reply::Stream(vec![
        Ok(ChatEvent::TextDelta { text: "Half of it.".into() }),
        Ok(ChatEvent::ToolCall { call_id: "c1".into(), name: "read_file".into(), arguments: "{\"path\":\"a\"}".into() }),
        Err(rate_limited(Some(2 * HOUR))),
    ])]));
    let agent = spawn_chat(&chat, &env);
    agent.user_message("build it");
    assert_eq!(finished(&env, 1).await, MessageStatus::Complete);
    assert_eq!(chat.calls(), 1);
    assert_eq!(env.holds.lock().len(), 1);
    let text = env.last_text();
    assert!(text.starts_with("Half of it.\n\n_(Paused: mock's limit. Resumes "), "{text}");

    // The next turn sees what was said, without the half-finished tool call.
    agent.user_message("continue");
    assert_eq!(finished(&env, 2).await, MessageStatus::Complete);
    let turns = chat.requests.lock()[1].turns.clone();
    assert_eq!(turns[1], Turn::assistant("Half of it."), "{turns:#?}");
    assert!(!turns.iter().flat_map(|t| &t.content).any(|c| matches!(c, Content::ToolCall { .. })));
    agent.stop().await;
}

#[tokio::test]
async fn meters_reach_record_meter() {
    let env = Arc::new(UsageEnv::default());
    let meter = windows("five_hour", LimitStatus::Allowed, now_ms() + HOUR);
    let chat = Arc::new(LimitChat::new(vec![Reply::Stream(vec![
        Ok(ChatEvent::Meter(meter.clone())),
        Ok(ChatEvent::TextDelta { text: "done".into() }),
        Ok(ChatEvent::Done { stop: StopReason::EndTurn }),
    ])]));
    let agent = spawn_chat(&chat, &env);
    agent.user_message("build it");
    assert_eq!(finished(&env, 1).await, MessageStatus::Complete);
    assert_eq!(env.last_text(), "done", "a meter is not content");
    assert_eq!(*env.meters.lock(), vec![meter.clone()]);

    // A turn without a meter books nothing (the daemon counts turns from the agent's state itself).
    agent.user_message("again");
    assert_eq!(finished(&env, 2).await, MessageStatus::Complete);
    assert_eq!(*env.meters.lock(), vec![meter]);
    agent.stop().await;
}

#[tokio::test]
async fn a_window_at_its_limit_turns_a_refusal_into_a_hold() {
    let env = Arc::new(UsageEnv::default());
    let reset = now_ms() + 2 * HOUR;
    let rejected = windows("five_hour", LimitStatus::Rejected, reset);
    let chat = Arc::new(LimitChat::new(vec![
        // A refusal without a hint after the window said it is at its limit: no retries, the window's reset.
        Reply::Stream(vec![Ok(ChatEvent::Meter(rejected.clone())), Err(rate_limited(None))]),
        // The provider still answers (credits, overage): the work goes on.
        Reply::Stream(vec![Ok(ChatEvent::Meter(rejected.clone())), Ok(ChatEvent::TextDelta { text: "fine".into() }), Ok(ChatEvent::Done { stop: StopReason::EndTurn })]),
    ]));
    let agent = spawn_chat(&chat, &env);
    agent.user_message("build it");
    assert_eq!(finished(&env, 1).await, MessageStatus::Complete);
    assert_eq!(chat.calls(), 1);
    let h = env.holds.lock()[0].clone();
    assert_eq!((h.until_ms, h.window.as_deref(), h.reason), (Some(reset), Some("5-hour"), HoldReason::LimitReached));
    let text = env.last_text();
    assert!(text.starts_with("_(Paused: mock's 5-hour limit. Resumes "), "{text}");

    agent.user_message("again");
    assert_eq!(finished(&env, 2).await, MessageStatus::Complete);
    assert_eq!(env.last_text(), "fine");
    assert_eq!(env.holds.lock().len(), 1, "a request that went through is not held");
    assert_eq!(env.meters.lock().len(), 2);
    agent.stop().await;
}

#[tokio::test]
async fn a_dollar_cap_stops_the_turn_before_the_model_is_asked() {
    let env = Arc::new(UsageEnv::default());
    *env.cap.lock() = Some((0, "Stopped at its $5.00 cap: $5.03 spent".into()));
    let chat = Arc::new(LimitChat::new(vec![]));
    let agent = spawn_chat(&chat, &env);
    agent.user_message("build it");
    assert_eq!(finished(&env, 1).await, MessageStatus::Complete);
    assert_eq!(chat.calls(), 0);
    assert_eq!(env.last_text(), "_(Stopped at its $5.00 cap: $5.03 spent.)_");
    assert!(env.holds.lock().is_empty(), "the daemon keeps a capped agent itself");
    assert_eq!(agent.info().state, AgentState::Idle);
    agent.stop().await;
}

#[tokio::test]
async fn a_cap_reached_in_the_middle_stops_before_the_next_step() {
    let env = Arc::new(UsageEnv::default());
    *env.cap.lock() = Some((1, "Stopped at its $5.00 cap: $5.03 spent".into()));
    let chat = Arc::new(LimitChat::new(vec![Reply::Stream(vec![
        Ok(ChatEvent::TextDelta { text: "Looking.".into() }),
        Ok(ChatEvent::ToolCall { call_id: "c1".into(), name: "read_file".into(), arguments: "{\"path\":\"a.txt\"}".into() }),
        Ok(ChatEvent::Done { stop: StopReason::ToolUse }),
    ])]));
    let agent = spawn_chat(&chat, &env);
    agent.user_message("build it");
    assert_eq!(finished(&env, 1).await, MessageStatus::Complete);
    assert_eq!(chat.calls(), 1, "the second step did not run");
    let m = env.messages().pop().unwrap();
    assert!(m.parts.iter().any(|p| matches!(p, Part::ToolResult { call_id, .. } if call_id == "c1")), "the first step's tool ran");
    assert!(m.text().ends_with("\n\n_(Stopped at its $5.00 cap: $5.03 spent.)_"), "{}", m.text());
    assert_eq!(env.spend_checks.load(Ordering::SeqCst), 2);
    agent.stop().await;
}

#[tokio::test]
async fn a_cancel_wins_over_a_limit_that_would_end_the_turn() {
    let env = Arc::new(UsageEnv::default());
    let rejected = windows("five_hour", LimitStatus::Rejected, now_ms() + HOUR);
    let chat = Arc::new(LimitChat {
        delay: Some(Duration::from_millis(150)),
        ..LimitChat::new(vec![Reply::Stream(vec![
            Ok(ChatEvent::Meter(rejected)),
            Ok(ChatEvent::TextDelta { text: "Working".into() }),
            Ok(ChatEvent::TextDelta { text: " on it".into() }),
            Err(rate_limited(Some(3 * HOUR))),
        ])])
    });
    let agent = spawn_chat(&chat, &env);
    agent.user_message("build it");
    eventually("the first words", || env.streamed_text()).await;
    agent.cancel();
    assert_eq!(finished(&env, 1).await, MessageStatus::Cancelled);
    assert!(env.holds.lock().is_empty(), "a cancelled turn does not continue by itself");
    assert!(!env.last_text().contains("Paused"));
    assert_eq!(env.meters.lock().len(), 1);
    agent.stop().await;
}

// ───────────────────────────── external loop (Claude Code) ─────────────────────────────

/// The turns a Claude-like session plays, in order: its events, and whether the last one waits for an interrupt.
type Turns = Arc<Mutex<VecDeque<(Vec<AgentEvent>, bool)>>>;

/// A Claude-like session: each turn sends its events, and a turn with `wait_for_interrupt` ends only when interrupted.
struct Session {
    turns: Turns,
    interrupted: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl AgentSession for Session {
    async fn send(&self, _text: String) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> {
        let (events, wait_for_interrupt) = self.turns.lock().pop_front().unwrap_or_else(|| {
            (vec![AgentEvent::TextDelta { text: "ok".into() }, AgentEvent::TurnDone { error: None }], false)
        });
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupted = self.interrupted.clone();
        tokio::spawn(async move {
            let n = events.len();
            for (i, e) in events.into_iter().enumerate() {
                if wait_for_interrupt && i + 1 == n {
                    interrupted.notified().await;
                }
                if tx.send(Ok(e)).is_err() {
                    return;
                }
            }
        });
        Ok(futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|e| (e, rx)) }).boxed())
    }
    async fn interrupt(&self) -> LlmResult<()> {
        self.interrupted.notify_one();
        Ok(())
    }
    async fn shutdown(&self) -> LlmResult<()> { Ok(()) }
}

#[derive(Default)]
struct Claude {
    turns: Turns,
    starts: AtomicU32,
}

impl Claude {
    fn new(turns: Vec<(Vec<AgentEvent>, bool)>) -> Self { Self { turns: Arc::new(Mutex::new(turns.into())), ..Default::default() } }
}

#[async_trait::async_trait]
impl AgentBackend for Claude {
    fn provider(&self) -> ProviderId { ProviderId::ClaudeCode }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(vec![]) }
    async fn start(&self, _cfg: AgentSessionConfig) -> LlmResult<Box<dyn AgentSession>> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(Session { turns: self.turns.clone(), interrupted: Default::default() }))
    }
}

fn spawn_claude(claude: &Arc<Claude>, env: &Arc<UsageEnv>) -> AgentHandle {
    let opts = AgentOptions { auto_commit: false, ..Default::default() };
    spawn_agent_with(info(ProviderId::ClaudeCode), Backend::Agent(claude.clone()), env.clone(), opts)
}

#[tokio::test]
async fn claude_refused_after_a_rejected_window_waits_instead_of_failing() {
    let env = Arc::new(UsageEnv::default());
    let reset = now_ms() + 3 * HOUR;
    let rejected = windows("five_hour", LimitStatus::Rejected, reset);
    let claude = Arc::new(Claude::new(vec![
        (
            vec![
                AgentEvent::TextDelta { text: "Started the parser.".into() },
                AgentEvent::Meter(rejected.clone()),
                AgentEvent::TurnDone { error: Some("Claude AI usage limit reached".into()) },
            ],
            false,
        ),
        // Without a meter that said so, an error is still a failure.
        (vec![AgentEvent::TurnDone { error: Some("boom".into()) }], false),
    ]));
    let agent = spawn_claude(&claude, &env);
    agent.user_message("build it");
    assert_eq!(finished(&env, 1).await, MessageStatus::Complete);
    let holds = env.holds.lock().clone();
    assert_eq!(holds, vec![HoldRequest { provider: ProviderId::ClaudeCode, until_ms: Some(reset), window: Some("5-hour".into()), reason: HoldReason::LimitReached, note: None }]);
    let text = env.last_text();
    assert!(text.starts_with("Started the parser.\n\n_(Paused: Claude's 5-hour limit. Resumes "), "{text}");
    assert_eq!(*env.meters.lock(), vec![rejected], "the meter is booked");
    assert_eq!(agent.info().state, AgentState::Idle);

    agent.user_message("again");
    assert_eq!(finished(&env, 2).await, MessageStatus::Failed { error: "boom".into() });
    assert_eq!(env.holds.lock().len(), 1);
    assert_eq!(env.meters.lock().len(), 1, "a turn without a meter books nothing");
    agent.stop().await;
}

#[tokio::test]
async fn claude_cancelled_during_a_limited_turn_is_cancelled() {
    let env = Arc::new(UsageEnv::default());
    let rejected = windows("five_hour", LimitStatus::Rejected, now_ms() + HOUR);
    let claude = Arc::new(Claude::new(vec![(
        vec![
            AgentEvent::Meter(rejected),
            AgentEvent::TextDelta { text: "Working".into() },
            AgentEvent::TurnDone { error: Some("Claude AI usage limit reached".into()) },
        ],
        true,
    )]));
    let agent = spawn_claude(&claude, &env);
    agent.user_message("build it");
    eventually("the first words", || env.streamed_text()).await;
    agent.cancel();
    assert_eq!(finished(&env, 1).await, MessageStatus::Cancelled);
    assert!(env.holds.lock().is_empty(), "a cancelled turn does not continue by itself");
    assert!(!env.last_text().contains("Paused"));
    agent.stop().await;
}

#[tokio::test]
async fn claude_over_its_cap_is_not_started() {
    let env = Arc::new(UsageEnv::default());
    *env.cap.lock() = Some((0, "Stopped at its $5.00 cap: $5.03 spent".into()));
    let claude = Arc::new(Claude::new(vec![]));
    let agent = spawn_claude(&claude, &env);
    agent.user_message("build it");
    assert_eq!(finished(&env, 1).await, MessageStatus::Complete);
    assert_eq!(claude.starts.load(Ordering::SeqCst), 0, "no process for a turn that cannot run");
    assert_eq!(env.last_text(), "_(Stopped at its $5.00 cap: $5.03 spent.)_");
    assert!(env.holds.lock().is_empty() && env.meters.lock().is_empty());

    // Raised (the daemon answers None again): the next message runs.
    *env.cap.lock() = None;
    agent.user_message("again");
    assert_eq!(finished(&env, 2).await, MessageStatus::Complete);
    assert_eq!(env.last_text(), "ok");
    assert_eq!(claude.starts.load(Ordering::SeqCst), 1);
    agent.stop().await;
}

#[tokio::test]
async fn a_rate_limit_that_outlasts_the_retries_pauses_the_agent_instead_of_failing_the_turn() {
    let env = Arc::new(UsageEnv::default());
    let chat = Arc::new(LimitChat::new((0..6).map(|_| Reply::Refuse(rate_limited(Some(1_000)))).collect()));
    let agent = spawn_chat(&chat, &env);
    let before = now_ms();
    agent.user_message("build it");
    assert_eq!(finished(&env, 1).await, MessageStatus::Complete, "paused, not failed");
    assert_eq!(chat.calls(), 6, "the retries came first");
    let holds = env.holds.lock().clone();
    assert_eq!(holds.len(), 1, "{holds:?}");
    let h = &holds[0];
    assert_eq!((h.reason, h.window.as_deref()), (HoldReason::Other, Some("rate")));
    let until = h.until_ms.unwrap();
    assert!(until >= before + 60_000 && until <= now_ms() + 78_000, "a minute and up to 30 % more: {until}");
    assert!(env.last_text().starts_with("_(Paused: mock's rate limit. Resumes "), "{}", env.last_text());
    assert_eq!(agent.info().state, AgentState::Idle);
    agent.stop().await;
}

#[tokio::test]
async fn a_dropped_connection_pauses_the_agent_and_names_it_instead_of_failing() {
    let env = Arc::new(UsageEnv::default());
    let chat = Arc::new(LimitChat::new(vec![Reply::Refuse(LlmError::Transport("connection reset by peer".into()))]));
    let agent = spawn_chat(&chat, &env);
    agent.user_message("build it");
    assert_eq!(finished(&env, 1).await, MessageStatus::Complete, "paused, not failed");
    assert_eq!(env.holds.lock().len(), 1);
    let text = env.last_text();
    assert!(text.starts_with("_(Paused: the provider broke off (transport: connection reset by peer). Resumes "), "{text}");
    assert_eq!(agent.info().state, AgentState::Idle);
    // A refusal that will not pass by itself still fails the turn.
    let env2 = Arc::new(UsageEnv::default());
    let chat2 = Arc::new(LimitChat::new(vec![Reply::Refuse(LlmError::Http { status: 403, body: "no".into() })]));
    let agent2 = spawn_chat(&chat2, &env2);
    agent2.user_message("build it");
    assert!(matches!(finished(&env2, 1).await, MessageStatus::Failed { .. }));
    assert!(env2.holds.lock().is_empty());
    agent.stop().await;
    agent2.stop().await;
}
