//! What a turn sends as context per guardrail preset (docs/specs/providers.md §9): the repository map up front or
//! not, the history window, and a system prompt prefix that does not move between steps and turns.

mod common;

use anyhow::Result;
use common::*;
use mlc_agent::*;
use mlc_llm::mock::ScriptedChat;
use mlc_llm::*;
use mlc_protocol::*;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

/// The shared fake environment with the tuning a daemon would resolve for the agent, and a count of repo-map and
/// history calls (what the preset saves is the work, not only the bytes).
struct Tuned {
    inner: Arc<FakeEnv>,
    tuning: EffectiveTuning,
    repo_map_calls: AtomicU32,
    history_limits: parking_lot::Mutex<Vec<u32>>,
}

impl Tuned {
    fn new(inner: &Arc<FakeEnv>, preset: GuardrailPreset) -> Arc<Self> {
        let tuning = EffectiveTuning { preset, ..Default::default() };
        Arc::new(Self { inner: inner.clone(), tuning, repo_map_calls: AtomicU32::new(0), history_limits: Default::default() })
    }
}

#[async_trait::async_trait]
impl AgentEnv for Tuned {
    fn emit(&self, event: Event) { self.inner.emit(event) }
    async fn effective(&self, _ctx: &AgentCtx) -> EffectiveTuning { self.tuning.clone() }
    async fn history(&self, ctx: &AgentCtx, room: Room, limit: u32) -> Result<Vec<Message>> {
        self.history_limits.lock().push(limit);
        self.inner.history(ctx, room, limit).await
    }
    async fn repo_map(&self, ctx: &AgentCtx, budget: u32, focus: Option<&str>) -> Result<(String, u32)> {
        self.repo_map_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.repo_map(ctx, budget, focus).await
    }
    async fn check_command(&self, ctx: &AgentCtx, command: &str) -> PolicyDecision { self.inner.check_command(ctx, command).await }
    async fn request_permission(&self, request: PermissionRequest) -> PermissionResolution { self.inner.request_permission(request).await }
    async fn exec(&self, ctx: &AgentCtx, req: ExecRequest) -> Result<ExecOutput> { self.inner.exec(ctx, req).await }
    async fn search_symbols(&self, ctx: &AgentCtx, query: &str, limit: u32) -> Result<Vec<SymbolHit>> { self.inner.search_symbols(ctx, query, limit).await }
    async fn grep(&self, ctx: &AgentCtx, pattern: &str, limit: u32) -> Result<Vec<GrepHit>> { self.inner.grep(ctx, pattern, limit).await }
    async fn outline(&self, ctx: &AgentCtx, path: &str) -> Result<Vec<SymbolHit>> { self.inner.outline(ctx, path).await }
    async fn list_channels(&self, ctx: &AgentCtx) -> Result<Vec<ChannelListing>> { self.inner.list_channels(ctx).await }
    async fn list_agents(&self, ctx: &AgentCtx) -> Result<Vec<AgentInfo>> { self.inner.list_agents(ctx).await }
    async fn post_message(&self, ctx: &AgentCtx, room: Room, text: &str) -> Result<Message> { self.inner.post_message(ctx, room, text).await }
    async fn vcs_status(&self, ctx: &AgentCtx) -> Result<Vec<FileChange>> { self.inner.vcs_status(ctx).await }
    async fn vcs_diff(&self, ctx: &AgentCtx, path: Option<&str>) -> Result<Vec<FileChange>> { self.inner.vcs_diff(ctx, path).await }
    async fn commit(&self, ctx: &AgentCtx, message: &str) -> Result<Option<ChangesetInfo>> { self.inner.commit(ctx, message).await }
    async fn fs_read(&self, ctx: &AgentCtx, path: &Path) -> Result<Vec<u8>> { self.inner.fs_read(ctx, path).await }
    async fn fs_write(&self, ctx: &AgentCtx, path: &Path, data: &[u8]) -> Result<()> { self.inner.fs_write(ctx, path, data).await }
    async fn fs_list(&self, ctx: &AgentCtx, path: &Path) -> Result<Vec<DirEntry>> { self.inner.fs_list(ctx, path).await }
    fn daemon_socket(&self) -> PathBuf { self.inner.daemon_socket() }
    fn mlc_binary(&self) -> PathBuf { self.inner.mlc_binary() }
    async fn delete_file(&self, ctx: &AgentCtx, path: &str) -> Result<()> { self.inner.delete_file(ctx, path).await }
    async fn release_task(&self, ctx: &AgentCtx) -> Result<()> { self.inner.release_task(ctx).await }
}

fn say(t: &str) -> Vec<ChatEvent> { vec![ChatEvent::TextDelta { text: t.into() }, ChatEvent::Done { stop: StopReason::EndTurn }] }

fn message(h: &Harness, author: Author, text: &str) -> Message {
    Message {
        id: MessageId::new(),
        category: h.info.category,
        room: h.info.room,
        author,
        created_ms: 1,
        parts: vec![Part::Text { text: text.into() }],
        status: MessageStatus::Complete,
        place: Default::default(),
    }
}

/// Runs one user message on an agent of `preset` and returns the requests the model saw and the env.
async fn one_turn(preset: GuardrailPreset, opts: AgentOptions, history: usize) -> (Vec<ChatRequest>, Arc<Tuned>) {
    let mut h = harness();
    for i in 0..history {
        let author = if i % 2 == 0 { Author::Human } else { Author::Agent(h.info.id) };
        let m = message(&h, author, &format!("old {i}"));
        h.env.messages.lock().push(m);
    }
    let env = Tuned::new(&h.env, preset);
    let chat = Arc::new(ScriptedChat::new(vec![say("ok")]));
    let agent = spawn_agent_with(h.info.clone(), Backend::Chat(chat.clone()), env.clone(), opts);
    assert!(agent.user_message("hello"));
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    agent.stop().await;
    let reqs = chat.requests.lock().unwrap().clone();
    (reqs, env)
}

#[tokio::test]
async fn moderate_first_turn_sends_no_repository_map() {
    let (reqs, env) = one_turn(GuardrailPreset::Moderate, AgentOptions::default(), 0).await;
    assert_eq!(reqs.len(), 1);
    assert!(!reqs[0].system.contains("Repository map") && !reqs[0].system.contains("fn main()"), "{}", reqs[0].system);
    assert_eq!(env.repo_map_calls.load(Ordering::SeqCst), 0, "the index is not even queried");
    assert!(reqs[0].tools.iter().any(|t| t.name == "repo_map"), "the model can still ask for it");
}

#[tokio::test]
async fn basic_first_turn_sends_the_map_and_high_does_too() {
    for preset in [GuardrailPreset::Basic, GuardrailPreset::High] {
        let (reqs, env) = one_turn(preset, AgentOptions::default(), 0).await;
        assert!(reqs[0].system.contains("## Repository map") && reqs[0].system.contains("fn main()"), "{preset:?}");
        assert_eq!(env.repo_map_calls.load(Ordering::SeqCst), 1, "{preset:?}");
    }
}

#[tokio::test]
async fn moderate_loads_a_short_window_of_history() {
    let opts = AgentOptions { history_limit: 200, ..Default::default() };
    let (reqs, env) = one_turn(GuardrailPreset::Moderate, opts.clone(), 60).await;
    assert_eq!(*env.history_limits.lock(), vec![24]);
    // The 24 newest of the 60 old messages, then the new one.
    assert_eq!(reqs[0].turns.len(), 25, "{:?}", reqs[0].turns.len());
    let (reqs, env) = one_turn(GuardrailPreset::Basic, opts, 60).await;
    assert_eq!(*env.history_limits.lock(), vec![200]);
    assert_eq!(reqs[0].turns.len(), 61);
}

#[tokio::test]
async fn the_system_prefix_is_identical_across_steps_and_turns() {
    let mut h = harness();
    let env = Tuned::new(&h.env, GuardrailPreset::Basic);
    let call = ChatEvent::ToolCall { call_id: "c1".into(), name: "list_channels".into(), arguments: "{}".into() };
    let chat = Arc::new(ScriptedChat::new(vec![
        vec![call, ChatEvent::Done { stop: StopReason::ToolUse }],
        say("first done"),
        say("second done"),
    ]));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), env.clone());
    agent.user_message("one");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    agent.user_message("two");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    agent.stop().await;

    let reqs = chat.requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 3, "two steps in the first turn, one in the second");
    // The map is injected once and the rest of the prompt is the same bytes every time: providers cache by prefix.
    assert!(reqs[0].system.contains("fn main()"));
    assert_eq!(reqs[0].system, reqs[1].system);
    assert_eq!(reqs[0].system, reqs[2].system);
    assert_eq!(env.repo_map_calls.load(Ordering::SeqCst), 1);
}
