//! Compaction end to end: persisted summaries, restart from a summary, failed summaries, masked tool results
//! (docs/specs/providers.md §9). The room's messages are only ever read.

mod common;

use anyhow::Result;
use common::*;
use futures::stream::BoxStream;
use mlc_agent::*;
use mlc_llm::*;
use mlc_protocol::usage::{CostSource, UsageMeter};
use mlc_protocol::*;
use parking_lot::Mutex;
use serde_json::json;
use std::sync::Arc;

/// `FakeEnv` plus what the daemon adds: the effective tuning, and the summary store.
struct SumEnv {
    inner: Arc<FakeEnv>,
    eff: Mutex<EffectiveTuning>,
    stored: Mutex<Option<StoredSummary>>,
    saves: Mutex<Vec<StoredSummary>>,
    stats: Mutex<Vec<AgentStats>>,
    meters: Mutex<Vec<UsageMeter>>,
}

impl SumEnv {
    fn new(inner: Arc<FakeEnv>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            eff: Mutex::new(EffectiveTuning::default()),
            stored: Mutex::new(None),
            saves: Mutex::new(vec![]),
            stats: Mutex::new(vec![]),
            meters: Mutex::new(vec![]),
        })
    }
}

#[async_trait::async_trait]
impl AgentEnv for SumEnv {
    fn emit(&self, event: Event) { self.inner.emit(event) }
    async fn history(&self, ctx: &AgentCtx, room: Room, limit: u32) -> Result<Vec<Message>> { self.inner.history(ctx, room, limit).await }
    async fn check_command(&self, ctx: &AgentCtx, command: &str) -> PolicyDecision { self.inner.check_command(ctx, command).await }
    async fn request_permission(&self, request: PermissionRequest) -> PermissionResolution { self.inner.request_permission(request).await }
    async fn exec(&self, ctx: &AgentCtx, req: ExecRequest) -> Result<ExecOutput> { self.inner.exec(ctx, req).await }
    async fn search_symbols(&self, ctx: &AgentCtx, query: &str, limit: u32) -> Result<Vec<SymbolHit>> { self.inner.search_symbols(ctx, query, limit).await }
    async fn grep(&self, ctx: &AgentCtx, pattern: &str, limit: u32) -> Result<Vec<GrepHit>> { self.inner.grep(ctx, pattern, limit).await }
    async fn repo_map(&self, ctx: &AgentCtx, budget: u32, focus: Option<&str>) -> Result<(String, u32)> { self.inner.repo_map(ctx, budget, focus).await }
    async fn outline(&self, ctx: &AgentCtx, path: &str) -> Result<Vec<SymbolHit>> { self.inner.outline(ctx, path).await }
    async fn list_channels(&self, ctx: &AgentCtx) -> Result<Vec<ChannelListing>> { self.inner.list_channels(ctx).await }
    async fn post_message(&self, ctx: &AgentCtx, room: Room, text: &str) -> Result<Message> { self.inner.post_message(ctx, room, text).await }
    async fn vcs_status(&self, ctx: &AgentCtx) -> Result<Vec<FileChange>> { self.inner.vcs_status(ctx).await }
    async fn vcs_diff(&self, ctx: &AgentCtx, path: Option<&str>) -> Result<Vec<FileChange>> { self.inner.vcs_diff(ctx, path).await }
    async fn commit(&self, ctx: &AgentCtx, message: &str) -> Result<Option<ChangesetInfo>> { self.inner.commit(ctx, message).await }
    async fn delete_file(&self, ctx: &AgentCtx, path: &str) -> Result<()> { self.inner.delete_file(ctx, path).await }

    async fn effective(&self, _ctx: &AgentCtx) -> EffectiveTuning { self.eff.lock().clone() }
    async fn load_summary(&self, _ctx: &AgentCtx) -> Result<Option<StoredSummary>> { Ok(self.stored.lock().clone()) }
    async fn save_summary(&self, _ctx: &AgentCtx, summary: StoredSummary) -> Result<()> {
        self.saves.lock().push(summary.clone());
        *self.stored.lock() = Some(summary);
        Ok(())
    }
    async fn record_stats(&self, _ctx: &AgentCtx, delta: AgentStats) { self.stats.lock().push(delta); }
    async fn record_meter(&self, _ctx: &AgentCtx, meter: UsageMeter) { self.meters.lock().push(meter); }
}

/// Answers "ok" to turns and summary requests alike, or fails the summary request.
struct Model {
    fail_summary: bool,
    /// Sent before the summary's text.
    summary_meter: Mutex<Option<UsageMeter>>,
    script: Mutex<Vec<Vec<ChatEvent>>>,
    requests: Mutex<Vec<ChatRequest>>,
}

impl Model {
    fn new(fail_summary: bool) -> Arc<Self> {
        Arc::new(Self { fail_summary, summary_meter: Mutex::new(None), script: Mutex::new(vec![]), requests: Mutex::new(vec![]) })
    }
    fn turns_requests(&self) -> Vec<ChatRequest> { self.requests.lock().iter().filter(|r| !is_summary(r)).cloned().collect() }
}

fn is_summary(r: &ChatRequest) -> bool { r.system.starts_with(mlc_agent::prompt::COMPACTION_PROMPT) }

#[async_trait::async_trait]
impl ChatBackend for Model {
    fn provider(&self) -> ProviderId { ProviderId::Custom("mock".into()) }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(vec![]) }
    async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
        let summary = is_summary(&req);
        self.requests.lock().push(req);
        if summary {
            if self.fail_summary { return Err(LlmError::Other("summary model is down".into())); }
            let meter = self.summary_meter.lock().clone().map(|m| Ok(ChatEvent::Meter(m)));
            return Ok(Box::pin(futures::stream::iter(meter.into_iter().chain([
                Ok(ChatEvent::TextDelta { text: "SUMMARY: the user wants things done.".into() }),
                Ok(ChatEvent::Done { stop: StopReason::EndTurn }),
            ]))));
        }
        let events = {
            let mut s = self.script.lock();
            if s.is_empty() { vec![ChatEvent::TextDelta { text: "ok".into() }, ChatEvent::Done { stop: StopReason::EndTurn }] } else { s.remove(0) }
        };
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

fn human(h: &Harness, text: &str) -> Message {
    Message { id: MessageId::new(), category: h.info.category, room: h.info.room, author: Author::Human, created_ms: 1, parts: vec![Part::Text { text: text.into() }], status: MessageStatus::Complete, place: Default::default() }
}
fn own(h: &Harness, text: &str) -> Message {
    Message { author: Author::Agent(h.info.id), ..human(h, text) }
}
fn first_text(t: &Turn) -> String {
    t.content.iter().find_map(|c| match c { Content::Text { text } => Some(text.clone()), _ => None }).unwrap_or_default()
}
fn full_text(t: &Turn) -> String {
    t.content.iter().filter_map(|c| match c { Content::Text { text } => Some(text.as_str()), _ => None }).collect::<Vec<_>>().join("")
}
fn all_text(turns: &[Turn]) -> String { turns.iter().map(full_text).collect::<Vec<_>>().join("\n--\n") }

fn stored(text: &str, upto: Option<MessageId>, generation: u32) -> StoredSummary {
    StoredSummary { upto, text: text.into(), tokens: 10, replaced_tokens: 1000, created_ms: 1, generation }
}

/// A small window: a few big turns pass the threshold.
fn small_window(h: &Harness) -> AgentOptions { window_for(h, 4) }
/// The window whose compaction threshold leaves `rounds` of a [`big`] message and its answer next to what every request
/// carries, the Basic prompt and the tools, however long those are.
fn window_for(h: &Harness, rounds: u32) -> AgentOptions {
    let ctx = AgentCtx::from_info(&h.info);
    let tools = agent_tool_defs_for(&*h.env, &ctx, false);
    let fixed = estimate_tokens(&mlc_agent::preset::system_prompt(GuardrailPreset::Basic, &ctx, &Default::default())) + estimate_tokens(&serde_json::to_string(&tools).unwrap());
    let share = CompactionPolicy::for_preset(GuardrailPreset::Basic).threshold_pct as u32;
    let window = ((fixed + rounds * estimate_tokens(&big())) * 100).div_ceil(share);
    AgentOptions { context_window: Some(window), repo_map_budget: Some(0), ..Default::default() }
}
fn big() -> String { "lorem ipsum dolor sit amet ".repeat(80) }

#[tokio::test]
async fn restart_continues_from_the_summary_and_the_turns_after_it() {
    let mut h = harness();
    let (m1, m2, m3, m4) = (human(&h, "OLD question"), own(&h, "OLD answer"), human(&h, "newer question"), own(&h, "newer answer"));
    *h.env.messages.lock() = vec![m1, m2.clone(), m3, m4];
    let env = SumEnv::new(h.env.clone());
    *env.stored.lock() = Some(stored("[Summary of the earlier conversation, compacted to fit the context window]\nthe old things", Some(m2.id), 3));
    let model = Model::new(false);
    let agent = spawn_agent_with(h.info.clone(), Backend::Chat(model.clone()), env.clone(), small_window(&h));
    agent.user_message("what now?");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);

    let reqs = model.turns_requests();
    let turns = &reqs[0].turns;
    let text = all_text(turns);
    assert!(first_text(&turns[0]).contains("the old things"), "{text}");
    assert!(!text.contains("OLD"), "messages up to the summary's upto are not loaded again: {text}");
    // Summary joined to the first turn after it: the user's newer question, then its answer, then the new input.
    assert!(full_text(&turns[0]).contains("newer question"));
    assert_eq!(turns[1], Turn::assistant("newer answer"));
    assert!(full_text(&turns[2]).contains("what now?"));
    assert_eq!(turns.len(), 3);
    assert!(env.saves.lock().is_empty(), "restoring is read-only");
    assert_eq!(h.env.messages.lock().len(), 4, "no stored message was touched");
    agent.stop().await;
}

#[tokio::test]
async fn restart_loads_at_most_forty_messages_after_the_summary_and_not_the_trigger() {
    let mut h = harness();
    let mut msgs = vec![];
    for i in 0..60 {
        msgs.push(if i % 2 == 0 { human(&h, &format!("q{i}")) } else { own(&h, &format!("a{i}")) });
    }
    msgs.push(human(&h, "do X"));
    *h.env.messages.lock() = msgs;
    let env = SumEnv::new(h.env.clone());
    *env.stored.lock() = Some(stored("SUMMARY-TEXT", None, 1));
    let model = Model::new(false);
    let agent = spawn_agent_with(h.info.clone(), Backend::Chat(model.clone()), env.clone(), small_window(&h));
    agent.user_message("do X");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    let turns = model.turns_requests()[0].turns.clone();
    let text = all_text(&turns);
    // 40 messages (q20 .. a59), no q19 or earlier, and "do X" once (the loop adds it itself).
    assert!(text.contains("q20") && text.contains("a59") && !text.contains("q18"), "{text}");
    assert_eq!(text.matches("do X").count(), 1, "{text}");
    assert!(first_text(&turns[0]).starts_with("SUMMARY-TEXT"));
    agent.stop().await;
}

#[tokio::test]
async fn a_summary_that_is_unknown_to_the_history_window_still_orders_by_id() {
    let mut h = harness();
    // The summary's last message has scrolled out of what the store returns; only newer messages count.
    let gone = MessageId::new();
    std::thread::sleep(std::time::Duration::from_millis(3));
    *h.env.messages.lock() = vec![human(&h, "after one"), own(&h, "after two")];
    let env = SumEnv::new(h.env.clone());
    *env.stored.lock() = Some(stored("SUM", Some(gone), 1));
    let model = Model::new(false);
    let agent = spawn_agent_with(h.info.clone(), Backend::Chat(model.clone()), env, small_window(&h));
    agent.user_message("go");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    let text = all_text(&model.turns_requests()[0].turns);
    assert!(text.contains("after one") && text.contains("after two"), "{text}");
    agent.stop().await;
}

#[tokio::test]
async fn without_a_stored_summary_the_raw_history_is_loaded_as_before() {
    let mut h = harness();
    *h.env.messages.lock() = vec![human(&h, "earlier"), own(&h, "reply")];
    let env = SumEnv::new(h.env.clone());
    let model = Model::new(false);
    let agent = spawn_agent_with(h.info.clone(), Backend::Chat(model.clone()), env, small_window(&h));
    agent.user_message("next");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    let turns = model.turns_requests()[0].turns.clone();
    assert_eq!(turns[0], Turn::user("earlier"));
    assert_eq!(turns[1], Turn::assistant("reply"));
    agent.stop().await;
}

#[tokio::test]
async fn compaction_persists_the_summary_and_a_restart_uses_it() {
    let mut h = harness();
    let env = SumEnv::new(h.env.clone());
    let model = Model::new(false);
    let agent = spawn_agent_with(h.info.clone(), Backend::Chat(model.clone()), env.clone(), small_window(&h));
    for i in 0..6 {
        agent.user_message(format!("{i}: {}", big()));
        assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    }
    let saves = env.saves.lock().clone();
    assert!(!saves.is_empty(), "compaction ran");
    let s = &saves[0];
    assert_eq!(s.generation, 1);
    assert!(s.text.starts_with("[Summary of the earlier conversation") && s.text.contains("SUMMARY: the user wants"));
    assert!(s.replaced_tokens > s.tokens as u64 && s.tokens > 0 && s.created_ms > 0);
    // `upto` is a message this agent wrote (turns that were summarized completely).
    let events = h.env.events.lock().clone();
    let written: Vec<MessageId> = messages_from_events(&events).iter().map(|m| m.id).collect();
    assert!(s.upto.is_some_and(|u| written.contains(&u)), "{:?}", s.upto);
    // The summary request is the strict kind for Basic: the plain prompt.
    assert!(model.requests.lock().iter().any(|r| r.system == mlc_agent::prompt::COMPACTION_PROMPT));
    // What the next request sees: the summary first, and fewer turns than were said.
    let last = model.turns_requests().pop().unwrap();
    assert!(first_text(&last.turns[0]).starts_with("[Summary of the earlier conversation"));
    assert!(last.turns.len() < 11);
    assert_eq!(env.stats.lock().iter().map(|s| s.compactions).sum::<u32>(), saves.len() as u32);
    agent.stop().await;

    // A new agent over the same room: it starts from the stored summary, not from the whole room.
    let mut room = vec![];
    for (i, m) in messages_from_events(&events).into_iter().enumerate() {
        room.push(human(&h, &format!("H{i}: {}", big())));
        room.push(m);
    }
    let upto_pos = room.iter().position(|m| Some(m.id) == saves.last().and_then(|l| l.upto)).expect("upto is in the room");
    let room_len = room.len();
    *h.env.messages.lock() = room;
    let env2 = SumEnv::new(h.env.clone());
    *env2.stored.lock() = saves.last().cloned();
    let model2 = Model::new(false);
    let agent2 = spawn_agent_with(h.info.clone(), Backend::Chat(model2.clone()), env2.clone(), window_for(&h, 7));
    agent2.user_message("and now?");
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    let turns = model2.turns_requests()[0].turns.clone();
    let text = all_text(&turns);
    assert!(first_text(&turns[0]).starts_with("[Summary of the earlier conversation"), "{text}");
    assert!(!text.contains("H0:"), "summarized messages are not replayed");
    assert!(text.contains("H5:") && text.contains("and now?"));
    assert_eq!(turns.len(), room_len - upto_pos, "the messages after upto, one turn each, and the new input");
    assert_eq!(h.env.messages.lock().len(), 12, "the room is untouched");
    agent2.stop().await;
}

#[tokio::test]
async fn the_summary_requests_meter_is_booked() {
    // What the provider says about the summary request (its cost, the account's windows) is booked like a turn's.
    let mut h = harness();
    let env = SumEnv::new(h.env.clone());
    let model = Model::new(false);
    let meter = UsageMeter::Metered {
        input_tokens: 4_000,
        output_tokens: 300,
        cached_tokens: 0,
        spent_micro_usd: Some(12_500),
        cost_source: CostSource::Provider,
        credits_left_micro_usd: None,
        credit_limit_micro_usd: None,
    };
    *model.summary_meter.lock() = Some(meter.clone());
    let agent = spawn_agent_with(h.info.clone(), Backend::Chat(model.clone()), env.clone(), small_window(&h));
    for i in 0..6 {
        agent.user_message(format!("{i}: {}", big()));
        assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    }
    let summaries = model.requests.lock().iter().filter(|r| is_summary(r)).count();
    assert!(summaries > 0, "compaction ran");
    assert_eq!(*env.meters.lock(), vec![meter; summaries], "one meter per summary request");
    agent.stop().await;
}

#[tokio::test]
async fn a_failed_summary_drops_the_old_turns_but_keeps_the_recent_ones_and_stores_nothing() {
    let mut h = harness();
    let env = SumEnv::new(h.env.clone());
    // A previous summary is stored; the placeholder must not replace it.
    let previous = stored("PREVIOUS", None, 1);
    *env.stored.lock() = Some(previous.clone());
    let model = Model::new(true);
    let agent = spawn_agent_with(h.info.clone(), Backend::Chat(model.clone()), env.clone(), small_window(&h));
    for i in 0..6 {
        agent.user_message(format!("{i}: {}", big()));
        assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete, "a failed summary does not fail the turn");
    }
    assert!(model.requests.lock().iter().any(is_summary), "compaction was attempted");
    assert!(env.saves.lock().is_empty());
    assert_eq!(env.stored.lock().clone(), Some(previous));
    let last = model.turns_requests().pop().unwrap();
    let text = all_text(&last.turns);
    assert!(text.contains("dropped to fit the context window"), "{text}");
    assert!(text.contains("5: lorem"), "the newest question survived the compaction");
    assert!(!text.contains("0: lorem"), "the oldest did not");
    // The conversation on screen is complete.
    let events = h.env.events.lock().clone();
    assert_eq!(messages_from_events(&events).len(), 6);
    agent.stop().await;
}

#[tokio::test]
async fn moderate_asks_for_a_stricter_summary() {
    let mut h = harness();
    let env = SumEnv::new(h.env.clone());
    {
        let mut e = env.eff.lock();
        e.preset = GuardrailPreset::Moderate;
        e.compaction = CompactionPolicy::for_preset(GuardrailPreset::Moderate);
    }
    let model = Model::new(false);
    let agent = spawn_agent_with(h.info.clone(), Backend::Chat(model.clone()), env, small_window(&h));
    for i in 0..6 {
        agent.user_message(format!("{i}: {}", big()));
        assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    }
    let req = model.requests.lock().iter().find(|r| is_summary(r)).cloned().expect("a summary request");
    assert!(req.system.contains("at most 400 words"));
    assert_eq!(req.max_output_tokens, Some(1500));
    agent.stop().await;
}

#[tokio::test]
async fn disabled_compaction_never_summarizes() {
    let mut h = harness();
    let env = SumEnv::new(h.env.clone());
    env.eff.lock().compaction.enabled = false;
    let model = Model::new(false);
    let agent = spawn_agent_with(h.info.clone(), Backend::Chat(model.clone()), env.clone(), small_window(&h));
    for i in 0..6 {
        agent.user_message(format!("{i}: {}", big()));
        assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    }
    assert!(!model.requests.lock().iter().any(is_summary));
    assert!(env.saves.lock().is_empty());
    agent.stop().await;
}

#[tokio::test]
async fn old_tool_results_are_masked_after_the_turn_and_the_recent_ones_are_not() {
    let mut h = harness();
    let env = SumEnv::new(h.env.clone());
    env.eff.lock().compaction.mask_after_turns = 1;
    let model = Model::new(false);
    let long_cmd = format!("echo {}", "y".repeat(300));
    let call = |id: &str| vec![
        ChatEvent::ToolCall { call_id: id.into(), name: "bash".into(), arguments: json!({"command": long_cmd}).to_string() },
        ChatEvent::Done { stop: StopReason::ToolUse },
    ];
    let end = || vec![ChatEvent::TextDelta { text: "done".into() }, ChatEvent::Done { stop: StopReason::EndTurn }];
    *model.script.lock() = vec![call("t1"), end(), call("t2"), end(), end()];
    let agent = spawn_agent_with(h.info.clone(), Backend::Chat(model.clone()), env.clone(), small_window(&h));
    for q in ["first", "second", "third"] {
        agent.user_message(q);
        assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    }
    let reqs = model.turns_requests();
    let result_of = |req: &ChatRequest, id: &str| req.turns.iter().flat_map(|t| t.content.iter()).find_map(|c| match c {
        Content::ToolResult { call_id, output, .. } if call_id == id => Some(output.clone()),
        _ => None,
    });
    // The last request: two exchanges after the one that ran t1.
    let third = reqs.last().unwrap();
    let t1 = result_of(third, "t1").expect("the result is still paired with its call");
    assert!(t1.starts_with("[bash output omitted: ") && t1.ends_with("ask again if you need it]"), "{t1}");
    let t2 = result_of(third, "t2");
    assert!(t2.is_some_and(|o| o.contains("ran: echo")), "the previous exchange's output is within the window");
    // The call itself stays.
    assert!(third.turns.iter().flat_map(|t| t.content.iter()).any(|c| matches!(c, Content::ToolCall { call_id, name, .. } if call_id == "t1" && name == "bash")));
    agent.stop().await;
}
