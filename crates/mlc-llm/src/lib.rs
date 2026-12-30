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

use base64::Engine as _;
use futures::stream::BoxStream;
use mlc_protocol::{EffectiveTuning, ModelInfo, ProviderId, RoutePin, Speed, ToolDef};
use mlc_protocol::usage::UsageMeter;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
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

/// Bytes of an input file (image, PDF, audio) in a turn. Cheap to clone; serializes as a base64 string; `Debug`
/// prints only the size (a turn in a log never carries megabytes of base64).
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct MediaData(pub Arc<[u8]>);

impl MediaData {
    pub fn new(bytes: impl Into<Arc<[u8]>>) -> Self { Self(bytes.into()) }

    pub fn as_bytes(&self) -> &[u8] { &self.0 }

    pub fn len(&self) -> usize { self.0.len() }

    pub fn is_empty(&self) -> bool { self.0.is_empty() }

    /// Standard base64 (with padding), as the provider APIs take it.
    pub fn base64(&self) -> String { base64::engine::general_purpose::STANDARD.encode(&self.0) }

    /// `data:<mime>;base64,<data>`.
    pub fn data_url(&self, mime: &str) -> String { format!("data:{mime};base64,{}", self.base64()) }
}

impl From<Vec<u8>> for MediaData {
    fn from(v: Vec<u8>) -> Self { Self(v.into()) }
}

impl From<&[u8]> for MediaData {
    fn from(v: &[u8]) -> Self { Self(v.into()) }
}

impl AsRef<[u8]> for MediaData {
    fn as_ref(&self) -> &[u8] { &self.0 }
}

impl std::fmt::Debug for MediaData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "MediaData({} bytes)", self.0.len()) }
}

impl Serialize for MediaData {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> { s.serialize_str(&self.base64()) }
}

impl<'de> Deserialize<'de> for MediaData {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        base64::engine::general_purpose::STANDARD.decode(text.trim()).map(MediaData::from).map_err(|e| serde::de::Error::custom(format!("media data is not base64: {e}")))
    }
}

/// Tokens a media item is counted as when nothing better is known.
pub const MEDIA_TOKENS_DEFAULT: u32 = 1_600;

/// An input file for the model (docs/specs/capabilities.md §5), already within the limits of
/// `mlc_protocol::media` (`MAX_INPUT_*`). User turns only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaInput {
    pub mime: String,
    /// File name for people and for APIs that want one (`file.filename`).
    pub name: String,
    pub data: MediaData,
    /// Estimated input tokens (`mlc_protocol::media::estimate_input_tokens`); 0 = unknown, counted as 1,600.
    #[serde(default)]
    pub tokens: u32,
}

impl MediaInput {
    pub fn new(mime: impl Into<String>, name: impl Into<String>, data: impl Into<MediaData>) -> Self {
        Self { mime: mime.into(), name: name.into(), data: data.into(), tokens: 0 }
    }

    pub fn with_tokens(mut self, tokens: u32) -> Self {
        self.tokens = tokens;
        self
    }

    /// `tokens`, or [`MEDIA_TOKENS_DEFAULT`] when unknown.
    pub fn estimated_tokens(&self) -> u32 { if self.tokens == 0 { MEDIA_TOKENS_DEFAULT } else { self.tokens } }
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
    /// An image, PDF or audio file the model reads natively (docs/specs/capabilities.md §5). User turns only, and
    /// only for a model whose resolved capabilities take that kind on its route. Additive: an encoder that does not
    /// carry media yet leaves it out.
    Media(MediaInput),
}

/// Estimated tokens of one content item: text by length, media by [`MediaInput::estimated_tokens`] (never by its
/// base64 length).
pub fn estimate_content_tokens(c: &Content) -> u32 {
    // A few tokens of framing per item (type, ids), like the JSON a provider receives.
    const FRAME: u32 = 4;
    FRAME
        + match c {
            Content::Text { text } => estimate_tokens(text),
            Content::Reasoning { text, encrypted, .. } => estimate_tokens(text) + encrypted.as_deref().map_or(0, estimate_tokens),
            Content::ToolCall { call_id, name, arguments } => estimate_tokens(call_id) + estimate_tokens(name) + estimate_tokens(arguments),
            Content::ToolResult { call_id, output, .. } => estimate_tokens(call_id) + estimate_tokens(output),
            Content::Media(m) => m.estimated_tokens(),
        }
}

/// Estimated tokens of a turn (see [`estimate_content_tokens`]).
pub fn estimate_turn_tokens(t: &Turn) -> u32 { t.content.iter().map(estimate_content_tokens).fold(4, u32::saturating_add) }

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Turn {
    pub role: Role,
    pub content: Vec<Content>,
}

impl Turn {
    pub fn user(text: impl Into<String>) -> Self { Self { role: Role::User, content: vec![Content::Text { text: text.into() }] } }
    /// A user turn with files: the text first, then the media (the order the provider APIs want).
    pub fn user_with_media(text: impl Into<String>, media: Vec<MediaInput>) -> Self {
        let mut content = vec![Content::Text { text: text.into() }];
        content.extend(media.into_iter().map(Content::Media));
        Self { role: Role::User, content }
    }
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
    /// What the provider says about the account's usage: limit windows, or tokens and dollars (docs/specs/usage.md
    /// §3). Not content: it never counts as an answer having started. Anywhere in the stream, also first.
    Meter(UsageMeter),
}

#[async_trait::async_trait]
pub trait ChatBackend: Send + Sync + 'static {
    fn provider(&self) -> ProviderId;
    async fn models(&self) -> LlmResult<Vec<ModelInfo>>;
    /// Start a streaming completion. Dropping the stream cancels the request.
    async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>>;
    /// The account's usage, asked without spending any of it (docs/specs/usage.md §3). `None`: it cannot be asked, or
    /// nobody is signed in.
    async fn usage(&self) -> LlmResult<Option<UsageMeter>> { Ok(None) }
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
    /// Extra directories a sandboxed backend may read (the agent's attachment inbox, docs/specs/capabilities.md §5).
    #[serde(default)]
    pub extra_read_dirs: Vec<PathBuf>,
    /// The root folders of the agent's project. They stay readable in a sandbox that shows no drive of Windows; unlike
    /// `extra_read_dirs` the backend is not told about them.
    #[serde(default)]
    pub project_dirs: Vec<PathBuf>,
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
    /// What the backend says about the account's usage (Claude Code's `rate_limit_event`, its cost; docs/specs/usage.md
    /// §3). Not content. A meter that arrives between turns comes with the next turn.
    Meter(UsageMeter),
}

#[async_trait::async_trait]
pub trait AgentSession: Send + Sync {
    /// Send a user turn; events stream until `TurnDone`.
    async fn send(&self, text: String) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>>;
    /// Send a user turn with files the model reads natively (docs/specs/capabilities.md §5). A backend that cannot
    /// carry them sends the text alone (the default).
    async fn send_with_media(&self, text: String, media: Vec<MediaInput>) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> {
        let _ = media;
        self.send(text).await
    }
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
    /// As [`ChatBackend::usage`].
    async fn usage(&self) -> LlmResult<Option<UsageMeter>> { Ok(None) }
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

    /// The account's usage, asked without spending any of it.
    pub async fn usage(&self) -> LlmResult<Option<UsageMeter>> {
        match self {
            Backend::Chat(b) => b.usage().await,
            Backend::Agent(b) => b.usage().await,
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
        /// Replies "echo: <last user text>" (plus " [media: <mime> <name>]" per file of that turn) and ends the turn.
        pub fn echo() -> Self { Self::new(vec![]) }
    }

    /// The models of the mock: `mock` (default caps: text only, tools unknown) and `mock-vision` (reads images,
    /// files and audio; calls tools).
    pub fn mock_models(provider: &ProviderId) -> Vec<ModelInfo> {
        let model = |id: &str, name: &str, caps: mlc_protocol::ModelCaps| ModelInfo {
            provider: provider.clone(),
            id: id.into(),
            display_name: name.into(),
            context_window: 128_000,
            supports_reasoning: false,
            caps,
        };
        let vision = mlc_protocol::ModelCaps {
            tools: Some(true),
            vision: true,
            input_modalities: ["text", "image", "file", "audio"].map(String::from).to_vec(),
            ..Default::default()
        };
        vec![model("mock", "Mock", Default::default()), model("mock-vision", "Mock (vision)", vision)]
    }

    /// The echo of the last user turn: its first text and a note per media item.
    fn echo_of(turns: &[Turn]) -> String {
        let Some(turn) = turns.iter().rev().find(|t| t.role == Role::User) else { return "echo: ".into() };
        let mut out = format!("echo: {}", turn.content.iter().find_map(|c| match c { Content::Text { text } => Some(text.as_str()), _ => None }).unwrap_or_default());
        for c in &turn.content {
            if let Content::Media(m) = c {
                out.push_str(&format!(" [media: {} {}]", m.mime, m.name));
            }
        }
        out
    }

    #[async_trait::async_trait]
    impl ChatBackend for ScriptedChat {
        fn provider(&self) -> ProviderId { self.provider.clone() }
        async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(mock_models(&self.provider)) }
        async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
            let events = {
                let mut s = self.scripts.lock().unwrap();
                if s.is_empty() {
                    vec![ChatEvent::TextDelta { text: echo_of(&req.turns) }, ChatEvent::Done { stop: StopReason::EndTurn }]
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

    fn png() -> MediaInput { MediaInput::new("image/png", "shot.png", vec![0x89, b'P', b'N', b'G', 0, 1, 2]) }

    #[tokio::test]
    async fn the_mock_has_a_vision_model_and_echoes_media() {
        let chat = ScriptedChat::echo();
        let models = chat.models().await.unwrap();
        assert_eq!(models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["mock", "mock-vision"], "mock stays first");
        assert_eq!(models[0].caps, Default::default());
        let v = &models[1].caps;
        assert!(v.vision && v.tools == Some(true) && v.input_modalities == ["text", "image", "file", "audio"]);
        let pdf = MediaInput::new("application/pdf", "spec.pdf", b"%PDF-1.7".to_vec());
        let req = ChatRequest {
            model: "mock-vision".into(),
            system: String::new(),
            turns: vec![Turn::user("first"), Turn::assistant("ok"), Turn::user_with_media("look", vec![png(), pdf])],
            tools: vec![],
            reasoning_effort: None,
            max_output_tokens: None,
            session_key: None,
            extras: Default::default(),
        };
        let events: Vec<_> = chat.stream(req).await.unwrap().collect().await;
        assert_eq!(events[0].as_ref().unwrap(), &ChatEvent::TextDelta { text: "echo: look [media: image/png shot.png] [media: application/pdf spec.pdf]".into() });
    }

    #[test]
    fn media_travels_as_base64_and_never_floods_a_log() {
        let m = png().with_tokens(42);
        let v = serde_json::to_value(Content::Media(m.clone())).unwrap();
        assert_eq!(v, serde_json::json!({"type": "media", "mime": "image/png", "name": "shot.png", "data": "iVBORwABAg==", "tokens": 42}));
        assert_eq!(serde_json::from_value::<Content>(v).unwrap(), Content::Media(m.clone()));
        // `tokens` may be left out.
        let old = serde_json::json!({"type": "media", "mime": "image/png", "name": "shot.png", "data": "iVBORwABAg=="});
        assert_eq!(serde_json::from_value::<Content>(old).unwrap(), Content::Media(png()));
        assert!(serde_json::from_value::<Content>(serde_json::json!({"type": "media", "mime": "x", "name": "y", "data": "not base64!"})).is_err());
        assert_eq!(format!("{:?}", MediaData::from(vec![0u8; 5000])), "MediaData(5000 bytes)");
        assert!(!format!("{m:?}").contains("iVBOR"), "Debug prints no base64");
        assert_eq!(m.data.data_url("image/png"), "data:image/png;base64,iVBORwABAg==");
        assert_eq!(m.data.len(), 7);
        // Older content still reads.
        let t: Turn = serde_json::from_value(serde_json::json!({"role": "user", "content": [{"type": "text", "text": "hi"}]})).unwrap();
        assert_eq!(t, Turn::user("hi"));
    }

    #[test]
    fn media_counts_by_its_tokens_never_by_its_size() {
        let big = MediaInput::new("image/png", "big.png", vec![7u8; 3_000_000]);
        assert_eq!(estimate_content_tokens(&Content::Media(big.clone())), 4 + MEDIA_TOKENS_DEFAULT);
        assert_eq!(estimate_content_tokens(&Content::Media(big.clone().with_tokens(900))), 4 + 900);
        let turn = Turn::user_with_media("look at this", vec![big]);
        let t = estimate_turn_tokens(&turn);
        assert!(t < 1_700, "{t}");
        assert_eq!(estimate_turn_tokens(&Turn::user("")), 4 + 4);
        let call = Content::ToolCall { call_id: "c1".into(), name: "read_file".into(), arguments: "{\"path\":\"a.rs\"}".into() };
        assert!(estimate_content_tokens(&call) > 4);
    }

    #[tokio::test]
    async fn a_session_without_media_support_sends_the_text() {
        struct Plain;
        #[async_trait::async_trait]
        impl AgentSession for Plain {
            async fn send(&self, text: String) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> {
                Ok(Box::pin(futures::stream::iter([Ok(AgentEvent::TextDelta { text }), Ok(AgentEvent::TurnDone { error: None })])))
            }
            async fn interrupt(&self) -> LlmResult<()> { Ok(()) }
            async fn shutdown(&self) -> LlmResult<()> { Ok(()) }
        }
        let events: Vec<_> = Plain.send_with_media("hello".into(), vec![png()]).await.unwrap().collect().await;
        assert_eq!(events[0].as_ref().unwrap(), &AgentEvent::TextDelta { text: "hello".into() });
        // A config from an older daemon has no read dirs.
        let cfg: AgentSessionConfig = serde_json::from_value(serde_json::json!({
            "model": "m", "cwd": "/w", "system_prompt_append": "", "resume_session": null, "agent_id": "a",
            "daemon_socket": "/s", "mlc_binary": "/b", "reasoning_effort": null
        }))
        .unwrap();
        assert!(cfg.extra_read_dirs.is_empty());
    }
}
