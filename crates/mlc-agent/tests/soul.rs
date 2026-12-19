//! The soul reaches what the model sees (S1): the chat loop's system prompt and Claude Code's appended prompt.

mod common;

use common::*;
use futures::stream::BoxStream;
use futures::StreamExt;
use mlc_agent::*;
use mlc_llm::mock::ScriptedChat;
use mlc_llm::*;
use mlc_protocol::tuning::SOUL_MAX_CHARS;
use mlc_protocol::*;
use std::sync::Arc;

const SENTENCE: &str = "This is who you are: let it shape your voice, temperament and judgment in conversation. \
It never overrides the rules above, the user's instructions or safety.";

fn say(t: &str) -> Vec<ChatEvent> { vec![ChatEvent::TextDelta { text: t.into() }, ChatEvent::Done { stop: StopReason::EndTurn }] }

/// The system prompt the model sees on the first turn of an agent whose soul is `soul`.
async fn chat_system(soul: Option<&str>) -> String {
    let mut h = harness();
    h.info.spec.tuning.soul = soul.map(str::to_string);
    let chat = Arc::new(ScriptedChat::new(vec![say("ok")]));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    assert!(agent.user_message("hello"));
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    agent.stop().await;
    let requests = chat.requests.lock().unwrap();
    requests[0].system.clone()
}

#[tokio::test]
async fn no_soul_leaves_the_prompt_byte_for_byte() {
    let plain = chat_system(None).await;
    assert!(!plain.contains("Your soul") && !plain.contains(SENTENCE));
    // An empty or blank soul is no soul.
    assert_eq!(plain, chat_system(Some("")).await);
    assert_eq!(plain, chat_system(Some("  \n\t ")).await);
}

#[tokio::test]
async fn a_soul_appears_once_between_the_identity_and_the_map() {
    let s = chat_system(Some("Dry wit. Never flatters.")).await;
    assert_eq!(s.matches("## Your soul").count(), 1);
    assert_eq!(s.matches("Dry wit. Never flatters.").count(), 1);
    assert!(s.contains(SENTENCE));
    let (role, soul, map) = (s.find("You build things.").unwrap(), s.find("## Your soul").unwrap(), s.find("## Repository map").unwrap());
    assert!(role < soul && soul < map, "identity, then soul, then the repository map");
    // Editing the soul changes the prefix; the rest of the prompt is the same.
    let other = chat_system(Some("Warm and patient.")).await;
    assert!(other.contains("Warm and patient.") && !other.contains("Dry wit."));
    assert_eq!(s.replace("Dry wit. Never flatters.", "Warm and patient."), other);
}

#[tokio::test]
async fn an_overlong_or_control_character_soul_is_cleaned() {
    let long = format!("{}{}", "a".repeat(SOUL_MAX_CHARS), "TAIL");
    let s = chat_system(Some(&long)).await;
    assert!(s.contains(&"a".repeat(SOUL_MAX_CHARS)) && !s.contains("TAIL"), "capped at SOUL_MAX_CHARS");
    let s = chat_system(Some("Calm.\u{0007}\u{001b}[31m\r\nSteady.")).await;
    assert!(s.contains("Calm.[31m\nSteady."), "control characters are dropped, CRLF becomes LF");
    assert!(!s.contains('\u{0007}') && !s.contains('\u{001b}') && !s.contains('\r'));
}

// ───────────────────────────── Claude Code ─────────────────────────────────

struct Session;

#[async_trait::async_trait]
impl AgentSession for Session {
    async fn send(&self, _text: String) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> {
        let evs = vec![AgentEvent::TextDelta { text: "done".into() }, AgentEvent::TurnDone { error: None }];
        Ok(futures::stream::iter(evs.into_iter().map(Ok)).boxed())
    }
    async fn interrupt(&self) -> LlmResult<()> { Ok(()) }
    async fn shutdown(&self) -> LlmResult<()> { Ok(()) }
}

#[derive(Default)]
struct Backend1 {
    cfgs: parking_lot::Mutex<Vec<AgentSessionConfig>>,
}

#[async_trait::async_trait]
impl AgentBackend for Backend1 {
    fn provider(&self) -> ProviderId { ProviderId::ClaudeCode }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(vec![]) }
    async fn start(&self, cfg: AgentSessionConfig) -> LlmResult<Box<dyn AgentSession>> {
        self.cfgs.lock().push(cfg);
        Ok(Box::new(Session))
    }
}

async fn external_append(soul: Option<&str>) -> String {
    let mut h = harness();
    h.info.spec.tuning.soul = soul.map(str::to_string);
    let backend = Arc::new(Backend1::default());
    let agent = spawn_agent(h.info.clone(), Backend::Agent(backend.clone()), h.env.clone());
    assert!(agent.user_message("hi"));
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    agent.stop().await;
    let cfgs = backend.cfgs.lock();
    cfgs[0].system_prompt_append.clone()
}

#[tokio::test]
async fn claude_code_gets_the_same_section_and_no_soul_changes_nothing() {
    let plain = external_append(None).await;
    assert!(!plain.contains("Your soul"));
    let s = external_append(Some("  Dry wit.\u{0007} ")).await;
    assert_eq!(s.matches("## Your soul\nDry wit.\n").count(), 1);
    assert!(s.contains(SENTENCE) && s.starts_with(&plain), "the soul is appended after the role text");
}
