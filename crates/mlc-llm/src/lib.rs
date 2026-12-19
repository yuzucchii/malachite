//! # mlc-llm — backend contract
//!
//! Two kinds of backends exist:
//!
//! * [`ChatBackend`] — a stateless streaming completion API with tool calling
//!   (OpenAI Responses API via ChatGPT OAuth, xAI). Malachite runs the agent
//!   loop itself and executes tools through its policy engine.
//! * [`AgentBackend`] — an external agent that runs its own loop (the official
//!   `claude` CLI headless). Malachite feeds it user turns and receives a stream
//!   of [`AgentEvent`]s; tools reach Malachite through the MCP bridge
//!   (`mlc mcp --agent <id>`), and every tool use is authorized through
//!   `Request::AuthorizeTool`.
//!
//! `mlc-agent` drives both; `mlc-providers` and `mlc-claude-code` implement them.

use futures::stream::BoxStream;
use mlc_protocol::{EffectiveTuning, ModelInfo, ProviderId, RoutePin, Speed, ToolDef};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    /// Not signed in / token refresh failed. The UI should offer `Login`.
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    #[error("rate limited (retry after {retry_after_ms:?} ms): {message}")]
    RateLimited { message: String, retry_after_ms: Option<u64> },
    #[error("context window exceeded: {0}")]
    ContextOverflow(String),
    #[error("http {status}: {body}")]
    Http { status: u16, body: String },
    #[error("transport: {0}")]
    Transport(String),
    #[error("protocol: {0}")]
    Protocol(String),
    #[error("cancelled")]
    Cancelled,
    #[error("{0}")]
    Other(String),
}

pub type LlmResult<T> = Result<T, LlmError>;

// ───────────────────────────────── chat backends ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
}

/// Content of a conversation turn sent to a model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum Content {
    Text { text: String },
    /// Opaque reasoning item to replay (provider-specific; may be `None` text).
    Reasoning { text: String, encrypted: Option<String>, id: Option<String> },
    ToolCall { call_id: String, name: String, arguments: String },
    ToolResult { call_id: String, output: String, is_error: bool },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Turn {
    pub role: Role,
    pub content: Vec<Content>,
}

impl Turn {
    pub fn user(text: impl Into<String>) -> Self { Self { role: Role::User, content: vec![Content::Text { text: text.into() }] } }
    pub fn assistant(text: impl Into<String>) -> Self { Self { role: Role::Assistant, content: vec![Content::Text { text: text.into() }] } }
}

/// Per-request choices that are not part of the conversation (docs/specs/providers.md §5-§9). All optional.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ChatExtras {
    /// Fast mode: the provider's faster tier of the model when it has one (`ModelCaps::fast`).
    #[serde(default)]
    pub speed: Speed,
    /// Key slot of the provider to use instead of the active one.
    #[serde(default)]
    pub key: Option<String>,
    /// OpenRouter provider routing (`provider.only` / `order`).
    #[serde(default)]
    pub route: Option<RoutePin>,
    /// The system prompt and tools are a stable prefix: mark them cacheable where the provider needs a marker
    /// (Anthropic-style `cache_control` through OpenRouter). Providers that cache by prefix need nothing.
    #[serde(default)]
    pub cache: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatRequest {
    pub model: String,
    /// System / developer instructions.
    pub system: String,
    pub turns: Vec<Turn>,
    pub tools: Vec<ToolDef>,
    pub reasoning_effort: Option<String>,
    pub max_output_tokens: Option<u32>,
    /// Stable per-conversation key (prompt caching / session affinity).
    pub session_key: Option<String>,
    #[serde(default)]
    pub extras: ChatExtras,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    Other,
}

/// Streamed output of a [`ChatBackend`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum ChatEvent {
    TextDelta { text: String },
    ReasoningDelta { text: String },
    /// A complete reasoning item to be replayed on the next request.
    ReasoningItem { id: Option<String>, encrypted: Option<String>, summary: String },
    /// A complete tool call (arguments fully accumulated, JSON string).
    ToolCall { call_id: String, name: String, arguments: String },
    Usage(Usage),
    Done { stop: StopReason },
    /// A file the model produced (an image, audio or other output; docs/specs/skills.md section 10). Complete (the
    /// provider buffers and decodes it), already size-capped (`mlc_protocol::media::MAX_ITEM_BYTES`) and with a
    /// sniffed `mime`. The agent loop stores it as an attachment and posts it in the turn's message; it is never
    /// put into the conversation text. Additive: older consumers ignore what they do not know only if they have a
    /// wildcard arm, so the agent loop matches it explicitly.
    Media { mime: String, name: Option<String>, data: Vec<u8> },
}

#[async_trait::async_trait]
pub trait ChatBackend: Send + Sync + 'static {
    fn provider(&self) -> ProviderId;
    async fn models(&self) -> LlmResult<Vec<ModelInfo>>;
    /// Start a streaming completion. Dropping the stream cancels the request.
    async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>>;
}

// ──────────────────────────────── agent backends ─────────────────────────────

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentSessionConfig {
    pub model: String,
    /// Agent working directory (its VCS working copy).
    pub cwd: PathBuf,
    pub system_prompt_append: String,
    /// Resume an earlier backend session if the backend supports it.
    pub resume_session: Option<String>,
    /// Malachite agent id (passed to the MCP bridge).
    pub agent_id: String,
    /// Socket of the daemon (passed to the MCP bridge).
    pub daemon_socket: PathBuf,
    /// Absolute path of the `mlc` binary that provides `mlc mcp`.
    pub mlc_binary: PathBuf,
    pub reasoning_effort: Option<String>,
    /// Extra environment for the backend process (per-task build env such as
    /// `CARGO_TARGET_DIR`).
    #[serde(default)]
    pub env: Vec<(String, String)>,
    /// Extra writable directories for a sandboxed backend (e.g. the per-task
    /// cargo target dir).
    #[serde(default)]
    pub extra_write_paths: Vec<PathBuf>,
    /// The backend's own built-in tools this session must not have (Claude
    /// Code: `--disallowedTools`). Empty: the backend's defaults.
    #[serde(default)]
    pub disallowed_tools: Vec<String>,
    /// What the daemon resolved for this agent: guardrail preset, speed, compaction (the `claude` CLI's own
    /// auto-compaction threshold follows it), spawning.
    #[serde(default)]
    pub tuning: EffectiveTuning,
}

/// Streamed output of an [`AgentSession`] turn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum AgentEvent {
    /// Backend session id (store it to resume later).
    SessionStarted { session_id: String },
    TextDelta { text: String },
    ReasoningDelta { text: String },
    ToolCall { call_id: String, name: String, input: serde_json::Value },
    ToolResult { call_id: String, output: String, is_error: bool },
    Usage(Usage),
    /// Turn finished.
    TurnDone { error: Option<String> },
}

#[async_trait::async_trait]
pub trait AgentSession: Send + Sync {
    /// Send a user turn; events stream until `TurnDone`.
    async fn send(&self, text: String) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>>;
    /// Interrupt the running turn.
    async fn interrupt(&self) -> LlmResult<()>;
    /// Terminate the backend process.
    async fn shutdown(&self) -> LlmResult<()>;
}

#[async_trait::async_trait]
pub trait AgentBackend: Send + Sync + 'static {
    fn provider(&self) -> ProviderId;
    async fn models(&self) -> LlmResult<Vec<ModelInfo>>;
    async fn start(&self, cfg: AgentSessionConfig) -> LlmResult<Box<dyn AgentSession>>;
}

/// What the daemon hands to `mlc-agent` for a given provider.
#[derive(Clone)]
pub enum Backend {
    Chat(Arc<dyn ChatBackend>),
    Agent(Arc<dyn AgentBackend>),
}

impl Backend {
    pub fn provider(&self) -> ProviderId {
        match self {
            Backend::Chat(b) => b.provider(),
            Backend::Agent(b) => b.provider(),
        }
    }
}

/// Very rough token estimate (≈4 bytes/token). Good enough for budgeting.
pub fn estimate_tokens(s: &str) -> u32 { (s.len() as u32).div_ceil(4) }

/// Deterministic scripted backend for tests and the UI mock: replies with the
/// scripted events in order, one script per `stream` call (last one repeats).
pub mod mock {
    use super::*;
    use std::sync::Mutex;

    pub struct ScriptedChat {
        pub provider: ProviderId,
        scripts: Mutex<Vec<Vec<ChatEvent>>>,
        pub requests: Mutex<Vec<ChatRequest>>,
        delay: Option<std::time::Duration>,
    }

    impl ScriptedChat {
        pub fn new(scripts: Vec<Vec<ChatEvent>>) -> Self {
            Self { provider: ProviderId::Custom("mock".into()), scripts: Mutex::new(scripts), requests: Mutex::new(vec![]), delay: None }
        }
        /// Wait `delay` before each event (e.g. to cancel a turn mid-stream in tests).
        pub fn with_delay(mut self, delay: std::time::Duration) -> Self {
            self.delay = Some(delay);
            self
        }
        /// Replies "echo: <last user text>" and ends the turn.
        pub fn echo() -> Self { Self::new(vec![]) }
    }

    #[async_trait::async_trait]
    impl ChatBackend for ScriptedChat {
        fn provider(&self) -> ProviderId { self.provider.clone() }
        async fn models(&self) -> LlmResult<Vec<ModelInfo>> {
            Ok(vec![ModelInfo { provider: self.provider.clone(), id: "mock".into(), display_name: "Mock".into(), context_window: 128_000, supports_reasoning: false, caps: Default::default() }])
        }
        async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
            let events = {
                let mut s = self.scripts.lock().unwrap();
                if s.is_empty() {
                    let last = req.turns.iter().rev().find(|t| t.role == Role::User).and_then(|t| t.content.iter().find_map(|c| match c { Content::Text { text } => Some(text.clone()), _ => None })).unwrap_or_default();
                    vec![ChatEvent::TextDelta { text: format!("echo: {last}") }, ChatEvent::Done { stop: StopReason::EndTurn }]
                } else if s.len() == 1 { s[0].clone() } else { s.remove(0) }
            };
            self.requests.lock().unwrap().push(req);
            match self.delay {
                None => Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok)))),
                Some(d) => Ok(Box::pin(futures::StreamExt::then(futures::stream::iter(events), move |e| async move {
                    tokio::time::sleep(d).await;
                    Ok(e)
                }))),
            }
        }
    }
}

#[cfg(test)]
mod mock_tests {
    use super::mock::ScriptedChat;
    use super::*;
    use futures::StreamExt;
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn scripted_chat_delay() {
        let chat = ScriptedChat::new(vec![vec![
            ChatEvent::TextDelta { text: "a".into() },
            ChatEvent::Done { stop: StopReason::EndTurn },
        ]])
        .with_delay(Duration::from_millis(30));
        let req = ChatRequest { model: "mock".into(), system: String::new(), turns: vec![], tools: vec![], reasoning_effort: None, max_output_tokens: None, session_key: None, extras: Default::default() };
        let start = Instant::now();
        let events: Vec<_> = chat.stream(req).await.unwrap().collect().await;
        assert_eq!(events.len(), 2);
        assert!(start.elapsed() >= Duration::from_millis(60));
    }
}
