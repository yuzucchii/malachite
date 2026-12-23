//! Anthropic's Messages API with an API key (docs/specs/providers.md §3.4). **Owner: package P3
//! (`anthropic-backend`).**
//!
//! `POST {base}/messages` with `x-api-key` and `anthropic-version`, streaming SSE (`message_start`,
//! `content_block_*`, `message_delta`): text, thinking (with signatures, replayed on the next request) and
//! `tool_use` blocks, mapped to [`mlc_llm::ChatEvent`]. Effort and thinking per [`mlc_protocol::ReasoningCaps`].
//! This is a normal API-key provider (`hosted:anthropic`); the claude CLI stays the default for Anthropic models
//! and nothing here touches subscription tokens.
//!
//! What the current API documentation (platform.claude.com, API version 2026-10-21) says, and what this file does
//! about it:
//!
//! * `temperature`, `top_p` and `top_k` are removed: a request that carries any of them gets a 400. Never sent.
//! * Effort is `output_config.effort` (`low` .. `max`), on every model that has it. Thinking is `thinking`:
//!   - Claude 4.7 and later accept only `{"type":"adaptive"}` (`"enabled"` with `budget_tokens` is a 400 there);
//!     Opus 4.6 and Sonnet 4.6 take both; Claude 4.5 and older take only `{"type":"enabled","budget_tokens":N}`.
//!   - From Claude 4.7 the thinking text is omitted by default, so adaptive requests carry
//!     `"display":"summarized"` to give the UI something to show.
//!   - Switching thinking off is spelled per model: not at all where it is off by default (Opus 4.8, 4.7, 4.6,
//!     Sonnet 4.6), `{"type":"disabled"}` where it is on by default but can be disabled (Opus 5, Sonnet 5,
//!     Haiku 5.5), `{"type":"between_tools"}` on Sonnet 5.5, and not possible on the Fable, Mythos and Opus 5.5
//!     models (lowering the effort is the only lever there).
//! * Within a tool-use loop the assistant turn's `thinking` / `redacted_thinking` blocks must come back unmodified.
//!   The chat loop never keeps reasoning, so [`ReplayStore`] remembers them per session, keyed by the tool-use ids
//!   of the response, and puts them back; when they are missing (a restart) thinking is switched off for that
//!   request where the model allows it, instead of failing.
//! * The newest models check that earlier messages, `system` and `tools` are unchanged since a thinking block was
//!   produced ("preserved thinking"). Malachite edits old turns (masking, compaction), so on those models replayed
//!   requests carry `block_binding.prefix_mismatch_behavior = "drop_block"` (beta header
//!   `thinking-binding-controls-2026-08-01`), and a 400 about a thinking block is retried once without any.
//! * Fast mode is the top-level `speed: "fast"`, on the models that have it; a refused fast request (429, 529)
//!   is retried at standard speed because fast mode must never be the reason a request fails.
//! * Input files (docs/specs/capabilities.md §5): images are `image` blocks (JPEG, PNG, GIF, WebP), PDFs and plain
//!   text `document` blocks, all base64. Files a tool returned go inside that call's `tool_result` (its content
//!   becomes an array); a text-only result stays a plain string, so text-only requests are unchanged. Anything the
//!   API does not take (audio, video, a file over the limits) is left out with a short note the model can read.
//! * The model list's `capabilities` give the facts `image_input`, `pdf_input` and `structured_outputs` (source
//!   `ProviderApi`, docs/specs/capabilities.md §3).

use crate::catalog;
use crate::errors;
use crate::sse::{EventMapper, STREAM_IDLE_TIMEOUT, SseEvent, event_stream};
use futures::StreamExt;
use futures::stream::BoxStream;
use mlc_auth::AuthManager;
use mlc_llm::{Backend, ChatBackend, ChatEvent, ChatRequest, Content, LlmError, LlmResult, MediaData, MediaInput, Role, StopReason, Usage};
use mlc_protocol::capability::{Capability, FactSource, NativeFact, model_facts};
use mlc_protocol::media::{MAX_INPUT_IMAGE_BYTES, MAX_INPUT_MEDIA_BYTES_PER_REQUEST, MAX_INPUT_MEDIA_PER_REQUEST, MAX_NATIVE_PDF_BYTES};
use mlc_protocol::providers::{ApiStyle, AuthStyle, DirectApi, ProviderEntry};
use mlc_protocol::reasoning::{EffortResolved, FastCaps, FastKind};
use mlc_protocol::{ModelCaps, ModelInfo, ProviderId, ReasoningCaps, Speed};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a model list is reused.
const MODELS_TTL: Duration = Duration::from_secs(300);
/// Window assumed when neither the API nor the catalog knows it.
const DEFAULT_CONTEXT: u32 = 200_000;
/// Output allowance when the model's maximum is unknown: old models stop at 8192 and a larger value is a 400.
const UNKNOWN_MAX_OUTPUT: u32 = 8192;
/// Default `max_tokens` (thinking included, so it is generous), and at `xhigh` / `max` effort.
const DEFAULT_MAX_TOKENS: u32 = 32_000;
const DEEP_MAX_TOKENS: u32 = 64_000;
/// No request asks for more than any current model can write.
const MAX_MAX_TOKENS: u32 = 128_000;
/// An error body is read up to this many bytes (it is shown, truncated, to the user).
const ERROR_BODY_CAP: usize = 64 * 1024;
/// A model list page is read up to this many bytes.
const MODELS_BODY_CAP: usize = 8 * 1024 * 1024;
/// Pages of the model list followed, and models kept.
const MAX_MODEL_PAGES: usize = 5;
const MAX_MODELS: usize = 2000;
/// A tool call's arguments are read up to this many bytes.
const TOOL_INPUT_CAP: usize = 8 * 1024 * 1024;
/// Thinking kept for replay: per response, and in all.
const REPLAY_ENTRY_CAP: usize = 1024 * 1024;
const REPLAY_TOTAL_CAP: usize = 64 * 1024 * 1024;
const REPLAY_ENTRIES_PER_SESSION: usize = 64;
const REPLAY_SESSIONS: usize = 128;
/// Content blocks tracked in one response.
const MAX_BLOCKS: usize = 256;
const BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";

pub struct AnthropicChat {
    entry: &'static ProviderEntry,
    auth: AuthManager,
    http: reqwest::Client,
    idle_timeout: Duration,
    models: Mutex<Option<(Instant, Vec<ModelInfo>)>>,
    /// What the model list taught us about each model (its thinking spelling and limits).
    facts: Mutex<HashMap<String, ModelFacts>>,
    replay: Arc<Mutex<ReplayStore>>,
}

/// The backend for a catalog row that speaks the Messages API, else `None`.
pub fn backend(auth: &AuthManager, entry: &'static ProviderEntry) -> Option<Backend> {
    entry.direct.as_ref().filter(|d| d.api == ApiStyle::AnthropicMessages)?;
    Some(Backend::Chat(Arc::new(AnthropicChat::new(entry, auth.clone()))))
}

impl AnthropicChat {
    pub fn new(entry: &'static ProviderEntry, auth: AuthManager) -> Self {
        // A key must not follow a redirect to another host: the catalog's base URL is the only place it goes.
        let http = reqwest::Client::builder()
            .read_timeout(crate::SILENCE_LIMIT)
            .connect_timeout(Duration::from_secs(20))
            .user_agent(concat!("malachite/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self {
            entry,
            auth,
            http,
            idle_timeout: STREAM_IDLE_TIMEOUT,
            models: Mutex::new(None),
            facts: Mutex::new(HashMap::new()),
            replay: Arc::new(Mutex::new(ReplayStore::default())),
        }
    }

    fn id(&self) -> ProviderId { ProviderId::from_slug(&self.entry.slug) }

    fn direct(&self) -> LlmResult<&'static DirectApi> {
        let entry: &'static ProviderEntry = self.entry;
        let direct = entry.direct.as_ref().ok_or_else(|| LlmError::Other(format!("{} has no API of its own that Malachite can call", entry.name)))?;
        if direct.api != ApiStyle::AnthropicMessages {
            return Err(LlmError::Other(format!("{} does not speak the Messages API", entry.name)));
        }
        Ok(direct)
    }

    fn request(&self, method: reqwest::Method, url: &str, direct: &DirectApi, token: &str) -> reqwest::RequestBuilder {
        let mut rb = self.http.request(method, url);
        rb = match &direct.auth {
            AuthStyle::Bearer => rb.bearer_auth(token),
            AuthStyle::Header { name } => rb.header(name.as_str(), token),
        };
        let mut has_version = false;
        for (k, v) in &direct.headers {
            has_version |= k.eq_ignore_ascii_case("anthropic-version");
            rb = rb.header(k.as_str(), v.as_str());
        }
        if !has_version {
            // The catalog row carries the version; this is only for a hand-made row.
            rb = rb.header("anthropic-version", "2026-10-21");
        }
        rb
    }

    /// What is known about a model: the list it came from, else the OpenRouter catalog, else defaults.
    fn facts_for(&self, model: &str) -> ModelFacts {
        if let Some(f) = self.facts.lock().unwrap_or_else(|p| p.into_inner()).get(model) {
            return f.clone();
        }
        facts_from_catalog(model)
    }

    async fn fetch_models(&self) -> LlmResult<Vec<(ModelInfo, ModelFacts)>> {
        let direct = self.direct()?;
        let path = direct.models_path.as_deref().unwrap_or("/models");
        let cred = self.auth.credential_slot(&self.id(), None).await.map_err(errors::from_auth)?;
        let mut out: Vec<(ModelInfo, ModelFacts)> = Vec::new();
        let mut after: Option<String> = None;
        for _ in 0..MAX_MODEL_PAGES {
            let mut url = format!("{}?limit=1000", join_url(&direct.base_url, path));
            if let Some(a) = &after {
                url.push_str("&after_id=");
                url.push_str(&url_encode(a));
            }
            let resp = self
                .request(reqwest::Method::GET, &url, direct, &cred.token)
                .timeout(Duration::from_secs(15))
                .send()
                .await
                .map_err(|e| LlmError::Transport(scrub(&e.to_string(), &cred.token)))?;
            let status = resp.status();
            if !status.is_success() {
                return Err(LlmError::Http { status: status.as_u16(), body: String::new() });
            }
            let text = read_capped(resp, MODELS_BODY_CAP, &cred.token).await?;
            let page = parse_models(&self.id(), &text);
            out.extend(page.models);
            if out.len() >= MAX_MODELS {
                out.truncate(MAX_MODELS);
                break;
            }
            match (page.has_more, page.last_id) {
                (true, Some(last)) if after.as_deref() != Some(last.as_str()) => after = Some(last),
                _ => break,
            }
        }
        Ok(out)
    }
}

#[async_trait::async_trait]
impl ChatBackend for AnthropicChat {
    fn provider(&self) -> ProviderId { self.id() }

    async fn models(&self) -> LlmResult<Vec<ModelInfo>> {
        if let Some((at, list)) = self.models.lock().unwrap_or_else(|p| p.into_inner()).as_ref()
            && at.elapsed() < MODELS_TTL
        {
            return Ok(list.clone());
        }
        match self.fetch_models().await {
            Ok(list) if !list.is_empty() => {
                let mut facts = self.facts.lock().unwrap_or_else(|p| p.into_inner());
                let infos: Vec<ModelInfo> = list
                    .into_iter()
                    .map(|(info, f)| {
                        facts.insert(info.id.clone(), f);
                        info
                    })
                    .collect();
                drop(facts);
                *self.models.lock().unwrap_or_else(|p| p.into_inner()) = Some((Instant::now(), infos.clone()));
                Ok(infos)
            }
            // Nothing is cached on a failure or an empty answer: a key added a second ago must work at once.
            Ok(_) => Ok(Vec::new()),
            Err(e) => {
                tracing::debug!(provider = %self.entry.slug, error = %e, "model list unavailable");
                Ok(Vec::new())
            }
        }
    }

    async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
        let direct = self.direct()?;
        let cred = self.auth.credential_slot(&self.id(), req.extras.key.as_deref()).await.map_err(errors::from_auth)?;
        let facts = self.facts_for(&req.model);
        let url = join_url(&direct.base_url, direct.chat_path.as_deref().unwrap_or("/messages"));
        let mut opts = BuildOpts { speed: req.extras.speed == Speed::Fast && fast_capable(&req.model), replay: true };
        // Each fallback is used once: dropping fast mode, then dropping replayed thinking.
        for _ in 0..3 {
            let built = {
                let store = self.replay.lock().unwrap_or_else(|p| p.into_inner());
                build_request(&req, &facts, &store, opts)
            };
            let mut rb = self.request(reqwest::Method::POST, &url, direct, &cred.token).header("Accept", "text/event-stream").json(&built.body);
            if !built.beta.is_empty() {
                rb = rb.header("anthropic-beta", built.beta.join(","));
            }
            let resp = rb.send().await.map_err(|e| LlmError::Transport(scrub(&e.to_string(), &cred.token)))?;
            let status = resp.status();
            if status.is_success() {
                let mapper = AnthropicMapper::new(self.replay.clone(), req.session_key.clone().unwrap_or_default());
                return Ok(event_stream(resp.bytes_stream(), mapper, self.idle_timeout));
            }
            let retry = resp.headers().get("retry-after").and_then(|h| h.to_str().ok()).map(str::to_string);
            let text = read_capped(resp, ERROR_BODY_CAP, &cred.token).await.unwrap_or_default();
            let code = status.as_u16();
            if built.fast && matches!(code, 429 | 529 | 400) && (code != 400 || text.to_ascii_lowercase().contains("speed")) {
                opts.speed = false;
                continue;
            }
            if built.replayed && code == 400 && is_thinking_block_error(&text) {
                opts.replay = false;
                continue;
            }
            return Err(map_http_error(code, retry.as_deref(), &text));
        }
        Err(LlmError::Other("the Anthropic API kept refusing the request".into()))
    }
}

// ───────────────────────────────── small helpers ─────────────────────────────────

/// `base` and `path` joined with exactly one slash.
fn join_url(base: &str, path: &str) -> String { format!("{}/{}", base.trim_end_matches('/'), path.trim_start_matches('/')) }

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Removes a secret from text that may be shown or logged (a provider can echo the key it rejected).
fn scrub(text: &str, secret: &str) -> String {
    if secret.len() < 4 {
        return text.to_string();
    }
    text.replace(secret, "***")
}

async fn read_capped(resp: reqwest::Response, cap: usize, secret: &str) -> LlmResult<String> {
    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| LlmError::Transport(scrub(&e.to_string(), secret)))?;
        let room = cap.saturating_sub(buf.len());
        buf.extend(chunk.iter().take(room));
        if buf.len() >= cap {
            break;
        }
    }
    Ok(scrub(&String::from_utf8_lossy(&buf), secret))
}

fn truncate_chars(s: &str, n: usize) -> String { s.chars().take(n).collect() }

fn is_blank(s: &str) -> bool { s.trim().is_empty() }

// ───────────────────────────────── model generations ─────────────────────────────────

const FAMILIES: [&str; 5] = ["opus", "sonnet", "haiku", "fable", "mythos"];

/// A Claude model id taken apart: `claude-opus-4-5-20251101` is (`opus`, 4, 5).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Gen {
    family: String,
    major: u32,
    minor: u32,
}

/// Dash-separated tokens of a model id without a trailing `latest` or release date.
fn id_tokens(id: &str) -> Vec<String> {
    let lower = id.trim().to_ascii_lowercase();
    let name = lower.strip_prefix("anthropic/").unwrap_or(&lower);
    let mut t: Vec<String> = name.split('-').filter(|s| !s.is_empty()).map(str::to_string).collect();
    if t.last().map(String::as_str) == Some("latest") {
        t.pop();
    }
    if t.len() > 1 && t.last().is_some_and(|l| l.len() == 8 && l.bytes().all(|b| b.is_ascii_digit())) {
        t.pop();
    }
    t
}

fn small_number(t: &str) -> Option<u32> { if !t.is_empty() && t.len() <= 2 && t.bytes().all(|b| b.is_ascii_digit()) { t.parse().ok() } else { None } }

fn parse_gen(id: &str) -> Option<Gen> {
    // `claude-opus-4-5`, `claude-opus-4.5` and `claude-3-5-haiku` are all read.
    let tokens: Vec<String> = id_tokens(id).iter().flat_map(|s| s.split('.').map(str::to_string).collect::<Vec<_>>()).collect();
    if tokens.first().map(String::as_str) != Some("claude") {
        return None;
    }
    let family = tokens.iter().find(|s| FAMILIES.contains(&s.as_str()))?.clone();
    let mut digits: Vec<u32> = Vec::new();
    for s in tokens.iter().skip(1) {
        match small_number(s) {
            Some(n) => digits.push(n),
            None if !digits.is_empty() => break,
            None => {}
        }
    }
    let major = *digits.first()?;
    Some(Gen { family, major, minor: digits.get(1).copied().unwrap_or(0) })
}

/// OpenRouter's id for an Anthropic model id: dots in the version, no date (`claude-opus-4-5-20251101` ->
/// `anthropic/claude-opus-4.5`).
fn openrouter_id(id: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut it = id_tokens(id).into_iter().peekable();
    while let Some(t) = it.next() {
        if small_number(&t).is_some()
            && let Some(next) = it.peek()
            && small_number(next).is_some()
        {
            let minor = it.next().unwrap_or_default();
            out.push(format!("{t}.{minor}"));
        } else {
            out.push(t);
        }
    }
    format!("anthropic/{}", out.join("-"))
}

fn at_least(g: &Gen, major: u32, minor: u32) -> bool { (g.major, g.minor) >= (major, minor) }

/// Fast mode (`speed: "fast"`) exists on Fable and Mythos 5.2 and later and Opus 5.5 and later. Opus 5 has it as a
/// research preview that needs an account manager and a beta header: not offered.
fn fast_capable(id: &str) -> bool {
    parse_gen(id).is_some_and(|g| match g.family.as_str() {
        "fable" | "mythos" => at_least(&g, 5, 2),
        "opus" => at_least(&g, 5, 5),
        _ => false,
    })
}

/// Models that check a thinking block against what precedes it ("preserved thinking").
fn preserved_thinking(id: &str) -> bool {
    parse_gen(id).is_some_and(|g| match g.family.as_str() {
        "fable" | "mythos" => at_least(&g, 5, 1),
        "opus" | "sonnet" | "haiku" => at_least(&g, 5, 5),
        _ => false,
    })
}

/// The effort a request without `effort` runs at, per the effort page of the documentation.
fn doc_default_effort(id: &str) -> &'static str {
    match parse_gen(id) {
        Some(g) if matches!(g.family.as_str(), "opus" | "haiku") && at_least(&g, 5, 5) => "medium",
        _ => "high",
    }
}

/// Which `thinking` spellings a model takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ThinkModes {
    adaptive: bool,
    /// `{"type":"enabled","budget_tokens":N}` (extended thinking).
    enabled: bool,
    disabled: bool,
    between_tools: bool,
    /// Thinking happens unless the request says otherwise.
    on_by_default: bool,
}

/// The table "Thinking support, defaults, and rejected configurations by model" of the documentation.
fn modes_from_id(id: &str) -> ThinkModes {
    let Some(g) = parse_gen(id) else {
        // Not a name we know: assume the newest rules and never claim to be able to switch thinking off.
        return ThinkModes { adaptive: true, enabled: false, disabled: false, between_tools: false, on_by_default: true };
    };
    let adaptive = g.major >= 5 || (g.major == 4 && g.minor >= 6 && g.family != "haiku");
    let enabled = g.major <= 4 && !(g.major == 4 && g.minor >= 7);
    let (disabled, between_tools) = match g.family.as_str() {
        "fable" | "mythos" => (false, false),
        "opus" => (!at_least(&g, 5, 5), false),
        "sonnet" if at_least(&g, 5, 5) => (false, true),
        _ => (true, false),
    };
    ThinkModes { adaptive, enabled, disabled, between_tools, on_by_default: g.major >= 5 }
}

/// What the backend knows about one model.
#[derive(Clone, Debug)]
struct ModelFacts {
    caps: ModelCaps,
    modes: ThinkModes,
    max_output: Option<u32>,
}

/// Capabilities as OpenRouter reports them for the same model (the catalog in use: refreshed, else the snapshot),
/// corrected where the Anthropic documentation is more exact.
fn facts_from_catalog(id: &str) -> ModelFacts {
    let modes = modes_from_id(id);
    let mut caps = catalog::current().get(&openrouter_id(id)).map(|m| m.caps()).unwrap_or_default();
    finish_caps(&mut caps, id, &modes);
    let max_output = caps.max_output;
    ModelFacts { caps, modes, max_output }
}

fn finish_caps(caps: &mut ModelCaps, id: &str, modes: &ThinkModes) {
    caps.vendor = Some("anthropic".into());
    caps.tools = Some(true);
    caps.reasoning.budget_tokens = modes.enabled;
    let default = doc_default_effort(id);
    if caps.reasoning.efforts.iter().any(|e| e == default) {
        caps.reasoning.default_effort = Some(default.to_string());
    }
    caps.fast = fast_capable(id).then(|| FastCaps { kind: FastKind::ClaudeFast, note: Some("up to 2.5x faster output at a higher price".into()) });
}

// ───────────────────────────────── model list ─────────────────────────────────

struct ModelPage {
    models: Vec<(ModelInfo, ModelFacts)>,
    has_more: bool,
    last_id: Option<String>,
}

/// `v.<path>.supported`, when the API says. A bare `true` / `false` in its place is read too; anything else
/// (`null`, a missing key, another type) is unknown.
fn supported(v: &Value, path: &[&str]) -> Option<bool> {
    let mut cur = v;
    for p in path {
        cur = cur.get(*p)?;
    }
    match cur {
        Value::Bool(b) => Some(*b),
        _ => cur.get("supported").and_then(Value::as_bool),
    }
}

fn positive_u32(v: Option<&Value>) -> Option<u32> { v.and_then(Value::as_u64).filter(|n| *n > 0).map(|n| u32::try_from(n).unwrap_or(u32::MAX)) }

/// Puts `kind` into an input modality list or takes it out, so the list says what the API said. A list that was
/// empty (unknown) gets `text` with it.
fn set_input(list: &mut Vec<String>, kind: &str, has: bool) {
    let listed = list.iter().any(|m| m.eq_ignore_ascii_case(kind));
    if has && !listed {
        if list.is_empty() {
            list.push("text".into());
        }
        list.push(kind.into());
    } else if !has && listed {
        list.retain(|m| !m.eq_ignore_ascii_case(kind));
    }
}

/// The facts of one entry of `GET /models`: the OpenRouter row first, then what the API itself says
/// (`capabilities`, `max_input_tokens`, `max_tokens`), which wins. Also the context window.
fn facts_from_api(item: &Value, id: &str) -> (ModelFacts, u32) {
    let mut facts = facts_from_catalog(id);
    let or_context = catalog::current().get(&openrouter_id(id)).map(|m| m.context).filter(|c| *c > 0);
    let context = positive_u32(item.get("max_input_tokens")).or(or_context).unwrap_or(DEFAULT_CONTEXT);
    if let Some(n) = positive_u32(item.get("max_tokens")) {
        facts.caps.max_output = Some(n);
        facts.max_output = Some(n);
    }
    let Some(cap) = item.get("capabilities").filter(|c| c.is_object()) else {
        return (facts, context);
    };
    // What the model reads and whether it keeps to a schema (docs/specs/capabilities.md §3). The modality list says
    // the same as the facts, so a reader of either never sees two answers.
    let api = |has: bool| NativeFact::new(has, FactSource::ProviderApi);
    if let Some(v) = supported(cap, &["image_input"]) {
        facts.caps.vision = v;
        set_input(&mut facts.caps.input_modalities, "image", v);
        facts.caps.native.set(Capability::ImageIn, api(v));
    }
    if let Some(v) = supported(cap, &["pdf_input"]) {
        set_input(&mut facts.caps.input_modalities, "file", v);
        facts.caps.native.set(Capability::FileIn, api(v));
    }
    if let Some(v) = supported(cap, &["structured_outputs"]) {
        facts.caps.native.set(Capability::StructuredOutput, api(v));
    }
    if let Some(thinking) = supported(cap, &["thinking"]) {
        let t = |k: &str, fallback: bool| supported(cap, &["thinking", "types", k]).unwrap_or(fallback);
        let m = facts.modes;
        let modes = ThinkModes {
            adaptive: t("adaptive", m.adaptive),
            enabled: t("enabled", m.enabled),
            disabled: t("disabled", m.disabled),
            between_tools: t("between_tools", m.between_tools),
            on_by_default: m.on_by_default,
        };
        let levels: Vec<String> = if supported(cap, &["effort"]).unwrap_or(false) {
            ["low", "medium", "high", "xhigh", "max"].into_iter().filter(|l| supported(cap, &["effort", *l]).unwrap_or(false)).map(str::to_string).collect()
        } else {
            Vec::new()
        };
        // "disabled" is true for a model that cannot think at all, so it only means something when thinking exists.
        let mandatory = thinking && !modes.disabled && !modes.between_tools;
        facts.caps.reasoning = ReasoningCaps::from_levels(thinking, mandatory, Some(modes.on_by_default), &levels, Some(doc_default_effort(id)), modes.enabled);
        facts.modes = modes;
    }
    let modes = facts.modes;
    finish_caps(&mut facts.caps, id, &modes);
    (facts, context)
}

/// Models of one `GET /models` page. Anything unparsable gives an empty page; only `claude*` ids are kept.
fn parse_models(provider: &ProviderId, text: &str) -> ModelPage {
    let empty = ModelPage { models: Vec::new(), has_more: false, last_id: None };
    let Ok(v) = serde_json::from_str::<Value>(text) else { return empty };
    let Some(items) = v.get("data").and_then(Value::as_array) else { return empty };
    let mut seen = HashSet::new();
    let mut models = Vec::new();
    let rows = catalog::current();
    for item in items.iter().take(MAX_MODELS) {
        let Some(id) = item.get("id").and_then(Value::as_str).map(str::trim) else { continue };
        if id.is_empty() || id.len() > 256 || !id.starts_with("claude") || !seen.insert(id.to_string()) {
            continue;
        }
        let (facts, context_window) = facts_from_api(item, id);
        let mut caps = facts.caps.clone();
        let or_row = rows.get(&openrouter_id(id));
        let price_in = caps.price.as_ref().and_then(|p| p.input);
        caps.intelligence = crate::intelligence::of(or_row.map(|c| c.id.as_str()).unwrap_or(id), price_in, false);
        let display_name = item.get("display_name").and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty()).unwrap_or(id).to_string();
        let info = ModelInfo { provider: provider.clone(), id: id.to_string(), display_name, context_window, supports_reasoning: caps.reasoning.supported, caps };
        models.push((info, facts));
    }
    ModelPage {
        models,
        has_more: v.get("has_more").and_then(Value::as_bool).unwrap_or(false),
        last_id: v.get("last_id").and_then(Value::as_str).map(str::to_string),
    }
}

// ───────────────────────────────── thinking replay ─────────────────────────────────

/// One content block of a response, in order, as far as replay needs to know.
#[derive(Clone, Debug, PartialEq)]
enum Slot {
    /// A `thinking` or `redacted_thinking` block, verbatim.
    Think(Value),
    /// Visible text (adjacent text blocks count as one).
    Text,
    Tool(String),
}

#[derive(Debug)]
struct ReplayEntry {
    /// Sorted tool-use ids of the response.
    ids: Vec<String>,
    layout: Vec<Slot>,
    bytes: usize,
}

#[derive(Debug, Default)]
struct ReplaySession {
    entries: VecDeque<ReplayEntry>,
    used: u64,
}

/// The thinking blocks of recent responses, so a tool-use loop can send them back (the chat loop keeps none).
/// Bounded in entries, sessions and bytes; nothing is persisted, so after a restart the entries are simply missing.
#[derive(Debug, Default)]
struct ReplayStore {
    sessions: HashMap<String, ReplaySession>,
    tick: u64,
    bytes: usize,
}

impl ReplayStore {
    fn record(&mut self, session: &str, mut ids: Vec<String>, layout: Vec<Slot>, bytes: usize) {
        if ids.is_empty() || bytes > REPLAY_ENTRY_CAP {
            return;
        }
        ids.sort();
        self.tick += 1;
        let tick = self.tick;
        let s = self.sessions.entry(session.to_string()).or_default();
        s.used = tick;
        // The same call ids again (a retried request) replace the older copy.
        if let Some(pos) = s.entries.iter().position(|e| e.ids == ids)
            && let Some(old) = s.entries.remove(pos)
        {
            self.bytes = self.bytes.saturating_sub(old.bytes);
        }
        s.entries.push_back(ReplayEntry { ids, layout, bytes });
        self.bytes += bytes;
        while s.entries.len() > REPLAY_ENTRIES_PER_SESSION {
            if let Some(old) = s.entries.pop_front() {
                self.bytes = self.bytes.saturating_sub(old.bytes);
            }
        }
        self.evict();
    }

    fn evict(&mut self) {
        while self.sessions.len() > REPLAY_SESSIONS || self.bytes > REPLAY_TOTAL_CAP {
            let Some(oldest) = self.sessions.iter().min_by_key(|(_, s)| s.used).map(|(k, _)| k.clone()) else { return };
            if let Some(s) = self.sessions.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(s.entries.iter().map(|e| e.bytes).sum());
            }
        }
    }

    /// `blocks` of an assistant turn with the thinking put back, or `None` when nothing matches (other tool-use
    /// ids, another order, text that was not there).
    fn replay(&self, session: &str, blocks: &[Blk]) -> Option<Vec<Blk>> {
        let mut ids: Vec<String> = blocks.iter().filter_map(|b| if let Blk::Use { id, .. } = b { Some(id.clone()) } else { None }).collect();
        if ids.is_empty() {
            return None;
        }
        ids.sort();
        let s = self.sessions.get(session)?;
        s.entries.iter().rev().find(|e| e.ids == ids).and_then(|e| apply_layout(&e.layout, blocks))
    }
}

/// Merges the remembered thinking into an assistant turn whose visible blocks must follow the response's layout.
fn apply_layout(layout: &[Slot], blocks: &[Blk]) -> Option<Vec<Blk>> {
    let mut out = Vec::new();
    let mut rest = blocks.iter();
    let mut pending = rest.next();
    for slot in layout {
        match slot {
            Slot::Think(v) => out.push(Blk::Raw(v.clone())),
            Slot::Text => {
                if !matches!(pending, Some(Blk::Text(_))) {
                    return None;
                }
                // The chat loop may hold the response's text as several blocks.
                while let Some(b @ Blk::Text(_)) = pending {
                    out.push(b.clone());
                    pending = rest.next();
                }
            }
            Slot::Tool(id) => {
                let Some(b @ Blk::Use { id: have, .. }) = pending else { return None };
                if have != id {
                    return None;
                }
                out.push(b.clone());
                pending = rest.next();
            }
        }
    }
    pending.is_none().then_some(out)
}

// ───────────────────────────────── request ─────────────────────────────────

/// A content block on its way into a request.
#[derive(Clone, Debug, PartialEq)]
enum Blk {
    Text(String),
    Use { id: String, name: String, input: Value },
    /// `files`: what the tool returned besides its text (image and document blocks, or notes about files left out),
    /// sent inside the result. Empty for a text-only result, which then stays a plain string.
    Result { id: String, output: String, is_error: bool, files: Vec<Blk> },
    /// `{"type":"image","source":{"type":"base64","media_type","data"}}`.
    Image { media_type: &'static str, data: MediaData },
    /// `{"type":"document","source":{"type":"base64","media_type":"application/pdf","data"},"title"}`.
    Pdf { data: MediaData, title: Option<String> },
    /// A plain-text document: `{"type":"document","source":{"type":"text","media_type":"text/plain","data"}}`.
    TextDoc { text: String, title: Option<String> },
    /// Sent as it is (a replayed thinking block).
    Raw(Value),
}

#[derive(Clone, Debug)]
struct Msg {
    role: Role,
    blocks: Vec<Blk>,
}

/// Call ids are `[A-Za-z0-9_-]+` in the API; a conversation that started on another provider may have others.
fn clean_id(id: &str) -> String {
    let c: String = id.chars().map(|ch| if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' { ch } else { '_' }).collect();
    if c.is_empty() { "toolu_unknown".to_string() } else { c }
}

/// The input object of a call. Arguments that are not a JSON object (a truncated or malformed call) travel as text
/// so the model still sees what it wrote.
fn parse_input(arguments: &str) -> Value {
    if arguments.trim().is_empty() {
        return json!({});
    }
    match serde_json::from_str::<Value>(arguments) {
        Ok(v @ Value::Object(_)) => v,
        _ => json!({"_malformed_arguments": truncate_chars(arguments, 4000)}),
    }
}

/// Turns as messages. A file right after a tool result (only other files in between) is what that tool returned:
/// it goes inside the result. Any other file is a block of its own where it stands.
fn to_messages(turns: &[mlc_llm::Turn], takes: Takes) -> Vec<Msg> {
    let mut files = encode_files(turns, takes);
    let mut msgs: Vec<Msg> = Vec::new();
    for (t, turn) in turns.iter().enumerate() {
        let mut blocks = Vec::new();
        // The result that files coming next belong to.
        let mut open: Option<usize> = None;
        for (i, c) in turn.content.iter().enumerate() {
            match (c, turn.role) {
                (Content::Text { text }, _) if !is_blank(text) => {
                    open = None;
                    blocks.push(Blk::Text(text.clone()));
                }
                (Content::Text { .. }, _) => {}
                // Reasoning is never kept by the chat loop; this backend remembers its own thinking blocks.
                (Content::Reasoning { .. }, _) => {}
                // A call belongs in an assistant turn and a result in a user turn; anything else is dropped.
                (Content::ToolCall { call_id, name, arguments }, Role::Assistant) => blocks.push(Blk::Use { id: clean_id(call_id), name: name.clone(), input: parse_input(arguments) }),
                (Content::ToolResult { call_id, output, is_error }, Role::User) => {
                    blocks.push(Blk::Result { id: clean_id(call_id), output: output.clone(), is_error: *is_error, files: Vec::new() });
                    // Files of a failed call follow the results as blocks of their own: an error result stays text.
                    open = (!*is_error).then(|| blocks.len() - 1);
                }
                (Content::ToolCall { .. } | Content::ToolResult { .. }, _) => {}
                (Content::Media(m), Role::User) => {
                    let b = files.remove(&(t, i)).unwrap_or_else(|| left_out(m, "too many files in one request; read it again if you still need it"));
                    match open.and_then(|j| blocks.get_mut(j)) {
                        Some(Blk::Result { files, .. }) => files.push(b),
                        _ => blocks.push(b),
                    }
                }
                // The API takes files from the user only.
                (Content::Media(_), Role::Assistant) => {}
            }
        }
        if !blocks.is_empty() {
            msgs.push(Msg { role: turn.role, blocks });
        }
    }
    merge_adjacent(msgs)
}

// ───────────────────────────────── input files ─────────────────────────────────

/// What the model reads, as far as its facts say (docs/specs/capabilities.md §2.1). Unknown counts as yes: the agent
/// chose to send the file, and the API answers for itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Takes {
    image: bool,
    pdf: bool,
}

impl Takes {
    fn of(caps: &ModelCaps) -> Self {
        let f = model_facts(&ProviderId::Hosted("anthropic".into()), caps);
        Self { image: f.has(Capability::ImageIn) != Some(false), pdf: f.has(Capability::FileIn) != Some(false) }
    }
}

/// The files of a request by position `(turn, content)`, each as what goes out for it: the newest first, at most
/// `MAX_INPUT_MEDIA_PER_REQUEST` of them and `MAX_INPUT_MEDIA_BYTES_PER_REQUEST` in all (the newest always goes). A
/// file that becomes a note costs nothing. A position not in the map is a file over the limits. The chat loop keeps
/// to them already; here they keep an old file from making every later request fail.
fn encode_files(turns: &[mlc_llm::Turn], takes: Takes) -> HashMap<(usize, usize), Blk> {
    let mut out = HashMap::new();
    let (mut sent, mut bytes) = (0usize, 0usize);
    for (t, turn) in turns.iter().enumerate().rev().filter(|(_, turn)| turn.role == Role::User) {
        for (i, c) in turn.content.iter().enumerate().rev() {
            let Content::Media(m) = c else { continue };
            let encoded = media_blk(m, takes);
            if !matches!(encoded, Blk::Text(_)) {
                if sent >= MAX_INPUT_MEDIA_PER_REQUEST || (sent > 0 && bytes.saturating_add(m.data.len()) > MAX_INPUT_MEDIA_BYTES_PER_REQUEST) {
                    continue;
                }
                sent += 1;
                bytes = bytes.saturating_add(m.data.len());
            }
            out.insert((t, i), encoded);
        }
    }
    out
}

/// What the first bytes of a file say it is, when that is an image or a PDF.
fn sniffed(m: &MediaInput) -> Option<&'static str> {
    let bytes = m.data.as_bytes();
    mlc_protocol::attachment::sniff_mime(bytes.get(..64).unwrap_or(bytes)).filter(|s| s.starts_with("image/") || *s == "application/pdf")
}

/// The stated type of a file: lower case, without parameters, `image/jpg` read as `image/jpeg`.
fn stated_mime(m: &MediaInput) -> String {
    let stated = m.mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    match stated.as_str() {
        "image/jpg" | "image/pjpeg" => "image/jpeg".into(),
        _ => stated,
    }
}

/// The image types an `image` block takes.
fn image_type(mime: &str) -> Option<&'static str> {
    match mime {
        "image/jpeg" => Some("image/jpeg"),
        "image/png" => Some("image/png"),
        "image/gif" => Some("image/gif"),
        "image/webp" => Some("image/webp"),
        _ => None,
    }
}

/// The file's name as a note shows it (one line, not too long).
fn file_label(m: &MediaInput) -> String {
    let name: String = m.name.chars().filter(|c| !c.is_control()).take(120).collect();
    match name.trim() {
        "" if m.mime.trim().is_empty() => "a file".into(),
        "" => format!("a {} file", m.mime.trim()),
        n => n.to_string(),
    }
}

/// A document's `title`: the file name, within the API's 1 to 500 characters.
fn doc_title(m: &MediaInput) -> Option<String> {
    let t: String = m.name.chars().filter(|c| !c.is_control()).take(500).collect();
    (!is_blank(&t)).then(|| t.trim().to_string())
}

fn megabytes(n: usize) -> String {
    let mb = format!("{:.2}", n as f64 / 1_000_000.0);
    format!("{} MB", mb.trim_end_matches('0').trim_end_matches('.'))
}

/// A note in place of a file the request does not carry, so the model knows it exists and why it cannot see it.
fn left_out(m: &MediaInput, why: &str) -> Blk { Blk::Text(format!("[{} left out: {why}]", file_label(m))) }

/// One input file as the block the API takes for it, or a note saying why it was left out. The bytes decide for
/// images and PDFs (the API refuses a PNG sent as a JPEG); the stated type for anything else.
fn media_blk(m: &MediaInput, takes: Takes) -> Blk {
    if m.data.is_empty() {
        return left_out(m, "the file is empty");
    }
    let sniffed = sniffed(m);
    let stated = stated_mime(m);
    if sniffed.is_none() && image_type(&stated).is_some() {
        return left_out(m, "its bytes are not a PNG, JPEG, GIF or WebP image");
    }
    let mime = sniffed.map(str::to_string).unwrap_or(stated);
    if let Some(media_type) = image_type(&mime) {
        if !takes.image {
            return left_out(m, "this model does not read images");
        }
        if m.data.len() > MAX_INPUT_IMAGE_BYTES {
            return left_out(m, &format!("{} is over the {} an image may have", megabytes(m.data.len()), megabytes(MAX_INPUT_IMAGE_BYTES)));
        }
        return Blk::Image { media_type, data: m.data.clone() };
    }
    if mime == "application/pdf" {
        if !takes.pdf {
            return left_out(m, "this model does not read PDFs");
        }
        if m.data.len() > MAX_NATIVE_PDF_BYTES {
            return left_out(m, &format!("{} is over the {} a PDF may have", megabytes(m.data.len()), megabytes(MAX_NATIVE_PDF_BYTES)));
        }
        return Blk::Pdf { data: m.data.clone(), title: doc_title(m) };
    }
    if mime.starts_with("text/") {
        return match std::str::from_utf8(m.data.as_bytes()) {
            Ok(text) if !is_blank(text) => Blk::TextDoc { text: text.to_string(), title: doc_title(m) },
            Ok(_) => left_out(m, "the file has no text"),
            Err(_) => left_out(m, "it is not UTF-8 text"),
        };
    }
    let kind = if mime.is_empty() { "files without a type".to_string() } else { format!("{mime} files") };
    left_out(m, &format!("the Anthropic API does not take {kind}"))
}

fn merge_adjacent(msgs: Vec<Msg>) -> Vec<Msg> {
    let mut out: Vec<Msg> = Vec::new();
    for m in msgs {
        match out.last_mut() {
            Some(last) if last.role == m.role => last.blocks.extend(m.blocks),
            _ => out.push(m),
        }
    }
    out
}

fn use_ids(m: &Msg) -> Vec<String> { m.blocks.iter().filter_map(|b| if let Blk::Use { id, .. } = b { Some(id.clone()) } else { None }).collect() }

fn result_ids(m: &Msg) -> Vec<String> { m.blocks.iter().filter_map(|b| if let Blk::Result { id, .. } = b { Some(id.clone()) } else { None }).collect() }

/// The API rejects a tool call without a result right after it and a result without its call. A cancelled or
/// compacted conversation can have either; the first gets an error result, the second is dropped.
fn repair_tool_pairs(msgs: Vec<Msg>) -> Vec<Msg> {
    let mut out: Vec<Msg> = Vec::new();
    for mut m in msgs {
        if m.role == Role::User {
            let allowed: HashSet<String> = out.last().filter(|p| p.role == Role::Assistant).map(use_ids).unwrap_or_default().into_iter().collect();
            let mut seen = HashSet::new();
            m.blocks.retain(|b| match b {
                Blk::Result { id, .. } => allowed.contains(id) && seen.insert(id.clone()),
                _ => true,
            });
        }
        out.push(m);
    }
    let mut i = 0;
    while i < out.len() {
        let missing: Vec<String> = match out.get(i) {
            Some(m) if m.role == Role::Assistant => {
                let have: HashSet<String> = out.get(i + 1).filter(|n| n.role == Role::User).map(result_ids).unwrap_or_default().into_iter().collect();
                use_ids(m).into_iter().filter(|id| !have.contains(id)).collect()
            }
            _ => Vec::new(),
        };
        if !missing.is_empty() {
            let synthetic: Vec<Blk> = missing.into_iter().map(|id| Blk::Result { id, output: "The tool call was interrupted before it returned a result.".into(), is_error: true, files: Vec::new() }).collect();
            match out.get_mut(i + 1).filter(|n| n.role == Role::User) {
                Some(next) => next.blocks.extend(synthetic),
                None => out.insert(i + 1, Msg { role: Role::User, blocks: synthetic }),
            }
        }
        i += 1;
    }
    out.retain(|m| !m.blocks.is_empty());
    let mut merged = merge_adjacent(out);
    // The API wants the results first in a user turn.
    for m in &mut merged {
        if m.role == Role::User {
            m.blocks.sort_by_key(|b| !matches!(b, Blk::Result { .. }));
        }
    }
    merged
}

fn blk_json(b: &Blk, cache: bool) -> Value {
    let mut v = match b {
        Blk::Text(t) => json!({"type": "text", "text": t}),
        Blk::Use { id, name, input } => json!({"type": "tool_use", "id": id, "name": name, "input": input}),
        Blk::Result { id, output, is_error, files } => {
            let content = if files.is_empty() {
                json!(if output.is_empty() { "(no output)" } else { output.as_str() })
            } else {
                // The text first, then what the tool returned; a blank text block would be refused.
                let mut items: Vec<Value> = Vec::with_capacity(files.len() + 1);
                if !is_blank(output) {
                    items.push(json!({"type": "text", "text": output}));
                }
                items.extend(files.iter().map(|f| blk_json(f, false)));
                Value::Array(items)
            };
            let mut r = json!({"type": "tool_result", "tool_use_id": id, "content": content});
            if *is_error {
                r["is_error"] = json!(true);
            }
            r
        }
        Blk::Image { media_type, data } => json!({"type": "image", "source": {"type": "base64", "media_type": media_type, "data": data.base64()}}),
        Blk::Pdf { data, title } => {
            let mut d = json!({"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": data.base64()}});
            if let Some(t) = title {
                d["title"] = json!(t);
            }
            d
        }
        Blk::TextDoc { text, title } => {
            let mut d = json!({"type": "document", "source": {"type": "text", "media_type": "text/plain", "data": text}});
            if let Some(t) = title {
                d["title"] = json!(t);
            }
            d
        }
        // A thinking block cannot carry a cache marker.
        Blk::Raw(v) => return v.clone(),
    };
    if cache {
        v["cache_control"] = json!({"type": "ephemeral"});
    }
    v
}

/// `max_tokens`: required by the API, and it includes thinking. The request's own value wins, within what the model
/// can write; else a generous default (more at `xhigh` / `max`, as the effort page advises).
fn max_tokens_for(req: &ChatRequest, facts: &ModelFacts, effort: Option<&str>) -> u32 {
    let ceiling = facts.max_output.filter(|m| *m > 0).unwrap_or(UNKNOWN_MAX_OUTPUT).min(MAX_MAX_TOKENS);
    match req.max_output_tokens.filter(|n| *n > 0) {
        // An unknown model is not capped lower than what was asked: the caller knows its model.
        Some(n) => n.min(if facts.max_output.is_some() { ceiling } else { MAX_MAX_TOKENS }),
        None => {
            let want = if matches!(effort, Some("xhigh" | "max")) { DEEP_MAX_TOKENS } else { DEFAULT_MAX_TOKENS };
            want.min(ceiling)
        }
    }
}

/// Thinking tokens that go with an effort level on models that take an explicit budget.
fn budget_for(effort: &str) -> u32 {
    match effort {
        "minimal" => 1024,
        "low" => 2048,
        "high" => 16_384,
        "xhigh" => 24_576,
        "max" => 32_768,
        _ => 8192,
    }
}

#[derive(Debug, Default)]
struct ThinkingPlan {
    thinking: Option<Value>,
    effort: Option<String>,
    adaptive: bool,
    /// The request switches thinking off (so no thinking is replayed).
    off: bool,
}

/// `thinking` and `output_config.effort` for a resolved request (docs/specs/providers.md §5; spellings in the
/// module comment). `force_off` is for a tool-use continuation whose thinking blocks are gone: it switches
/// thinking off where the model allows that and changes nothing where it does not.
fn plan_thinking(facts: &ModelFacts, requested: Option<&str>, force_off: bool, max_tokens: u32) -> ThinkingPlan {
    let caps = &facts.caps.reasoning;
    if !caps.supported {
        return ThinkingPlan::default();
    }
    let mut r: EffortResolved = caps.resolve(requested);
    if force_off && caps.can_disable {
        r = EffortResolved { enabled: false, effort: None };
    }
    let m = facts.modes;
    let mut plan = ThinkingPlan::default();
    if r.enabled {
        plan.effort = r.effort.clone().filter(|_| !caps.efforts.is_empty());
        if m.adaptive {
            plan.thinking = Some(json!({"type": "adaptive", "display": "summarized"}));
            plan.adaptive = true;
        } else if m.enabled {
            let want = budget_for(r.effort.as_deref().or(caps.default_effort.as_deref()).unwrap_or("medium"));
            // The budget is part of the output allowance and must leave room for the answer.
            let budget = want.min(max_tokens / 2);
            if budget >= 1024 {
                plan.thinking = Some(json!({"type": "enabled", "budget_tokens": budget}));
            }
        }
    } else {
        plan.off = true;
        if m.on_by_default {
            if m.disabled {
                plan.thinking = Some(json!({"type": "disabled"}));
            } else if m.between_tools {
                plan.thinking = Some(json!({"type": "between_tools"}));
            }
        }
    }
    plan
}

#[derive(Clone, Copy, Debug)]
struct BuildOpts {
    /// Fast mode may be sent (the model has it and the request asked for it).
    speed: bool,
    /// Remembered thinking may be sent back.
    replay: bool,
}

struct Built {
    body: Value,
    beta: Vec<&'static str>,
    /// Thinking blocks went into the body.
    replayed: bool,
    /// `speed: "fast"` went into the body.
    fast: bool,
}

/// The indexes of the assistant turns of the tool-use loop the request ends in, newest first: the last assistant
/// turn when it calls tools, and the ones before it while only tool results separate them.
fn tool_loop(msgs: &[Msg]) -> Vec<usize> {
    let Some(last) = msgs.iter().rposition(|m| m.role == Role::Assistant) else { return Vec::new() };
    if msgs.get(last).is_none_or(|m| use_ids(m).is_empty()) || last + 1 >= msgs.len() {
        return Vec::new();
    }
    let mut chain = vec![last];
    let mut j = last;
    while j >= 2 {
        let results_only = msgs.get(j - 1).is_some_and(|m| m.role == Role::User && m.blocks.iter().all(|b| matches!(b, Blk::Result { .. })));
        let calls = msgs.get(j - 2).is_some_and(|m| m.role == Role::Assistant && !use_ids(m).is_empty());
        if results_only && calls {
            j -= 2;
            chain.push(j);
        } else {
            break;
        }
    }
    chain
}

fn build_request(req: &ChatRequest, facts: &ModelFacts, store: &ReplayStore, opts: BuildOpts) -> Built {
    let mut msgs = repair_tool_pairs(to_messages(&req.turns, Takes::of(&facts.caps)));
    let session = req.session_key.as_deref().unwrap_or("");

    // Which assistant turns of the current tool-use loop get their thinking back?
    let chain = tool_loop(&msgs);
    let mut replays: Vec<(usize, Vec<Blk>)> = Vec::new();
    if opts.replay {
        for idx in &chain {
            match msgs.get(*idx).and_then(|m| store.replay(session, &m.blocks)) {
                // Older turns follow the newest one without a gap: stop at the first one that is missing.
                Some(blocks) => replays.push((*idx, blocks)),
                None => break,
            }
        }
    }
    let newest_replayed = replays.first().map(|(i, _)| *i) == chain.first().copied();
    let newest_missing = !chain.is_empty() && !newest_replayed;

    let requested = req.reasoning_effort.as_deref();
    let level = facts.caps.reasoning.resolve(requested).effort;
    let max_tokens = max_tokens_for(req, facts, level.as_deref());
    let plan = plan_thinking(facts, requested, newest_missing, max_tokens);

    let mut replayed = false;
    if !plan.off && !newest_missing {
        for (idx, blocks) in replays {
            if let Some(m) = msgs.get_mut(idx) {
                m.blocks = blocks;
                replayed = true;
            }
        }
    }

    let mut thinking = plan.thinking.clone();
    let mut beta = Vec::new();
    if replayed
        && plan.adaptive
        && preserved_thinking(&req.model)
        && let Some(Value::Object(t)) = thinking.as_mut()
    {
        t.insert("block_binding".into(), json!({"prefix_mismatch_behavior": "drop_block"}));
        beta.push(BINDING_BETA);
    }

    let cache = req.extras.cache;
    let last_msg = msgs.len().saturating_sub(1);
    let messages: Vec<Value> = msgs
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let n = m.blocks.len();
            let content: Vec<Value> = m.blocks.iter().enumerate().map(|(j, b)| blk_json(b, cache && i == last_msg && j + 1 == n)).collect();
            json!({"role": if m.role == Role::User { "user" } else { "assistant" }, "content": content})
        })
        .collect();

    let mut tools: Vec<Value> = req
        .tools
        .iter()
        .map(|t| {
            let schema = if t.input_schema.is_object() { t.input_schema.clone() } else { json!({"type": "object", "properties": {}}) };
            json!({"name": t.name, "description": t.description, "input_schema": schema})
        })
        .collect();

    let mut body = Map::new();
    body.insert("model".into(), json!(req.model));
    body.insert("max_tokens".into(), json!(max_tokens));
    body.insert("stream".into(), json!(true));
    if !is_blank(&req.system) {
        let mut block = json!({"type": "text", "text": req.system});
        if cache {
            block["cache_control"] = json!({"type": "ephemeral"});
        }
        body.insert("system".into(), json!([block]));
    } else if cache && let Some(last) = tools.last_mut() {
        // Without a system prompt the tool list is the stable prefix.
        last["cache_control"] = json!({"type": "ephemeral"});
    }
    if !tools.is_empty() {
        body.insert("tools".into(), Value::Array(tools));
    }
    body.insert("messages".into(), Value::Array(messages));
    if let Some(t) = thinking {
        body.insert("thinking".into(), t);
    }
    if let Some(e) = &plan.effort {
        body.insert("output_config".into(), json!({"effort": e}));
    }
    if opts.speed {
        body.insert("speed".into(), json!("fast"));
    }
    Built { body: Value::Object(body), beta, replayed, fast: opts.speed }
}

/// A 400 that complains about a thinking block we sent back (changed history, a damaged signature).
fn is_thinking_block_error(body: &str) -> bool {
    let l = body.to_ascii_lowercase();
    l.contains("thinking") && (l.contains("signature") || l.contains("cannot be modified") || l.contains("different conversation") || l.contains("must start with"))
}

// ───────────────────────────────── errors ─────────────────────────────────

fn mentions_context_overflow(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("prompt is too long") || m.contains("exceed context limit") || m.contains("context window") || m.contains("too many tokens")
}

/// A non-success HTTP answer as an [`LlmError`]: 401 / 403 unauthorized, 429 rate limited (with `retry-after`),
/// 529 overloaded (a retryable `Http` error with a plain message), a prompt over the window `ContextOverflow`.
fn map_http_error(status: u16, retry_after: Option<&str>, body: &str) -> LlmError {
    let (kind, message, _) = errors::parse_error_body(body);
    let message = if message.trim().is_empty() { format!("HTTP {status}") } else { message };
    match status {
        401 | 403 => LlmError::Unauthorized(message),
        429 => {
            let retry_after_ms = retry_after.and_then(|h| h.trim().parse::<f64>().ok()).filter(|s| s.is_finite() && *s >= 0.0).map(|s| (s * 1000.0).min(3_600_000.0) as u64);
            LlmError::RateLimited { message, retry_after_ms }
        }
        529 => LlmError::Http { status: 529, body: format!("Anthropic's API is overloaded right now (529): {message}. This is temporary; try again in a moment.") },
        413 => LlmError::ContextOverflow(message),
        400 if mentions_context_overflow(&message) => LlmError::ContextOverflow(message),
        _ => {
            let shown = match kind {
                Some(k) if !message.contains(k.as_str()) => format!("{k}: {message}"),
                _ => message,
            };
            LlmError::Http { status, body: truncate_chars(&shown, 4000) }
        }
    }
}

/// An `error` event inside a stream.
fn map_stream_error(kind: &str, message: &str) -> LlmError {
    let status = match kind {
        "overloaded_error" => 529,
        "rate_limit_error" => 429,
        "authentication_error" => 401,
        "permission_error" => 403,
        "request_too_large" => 413,
        "invalid_request_error" => 400,
        "not_found_error" => 404,
        "timeout_error" => 504,
        _ => 500,
    };
    let body = json!({"type": "error", "error": {"type": kind, "message": message}}).to_string();
    map_http_error(status, None, &body)
}

// ───────────────────────────────── streaming ─────────────────────────────────

enum Block {
    Text { has_text: bool },
    Thinking { text: String, signature: String },
    Redacted(String),
    Tool { id: String, name: String, json: String, start_input: Option<Value> },
    Other,
}

#[derive(Default)]
struct UsageAcc {
    input: u64,
    cache_create: u64,
    cache_read: u64,
    output: u64,
    seen: bool,
}

impl UsageAcc {
    fn merge(&mut self, u: &Value) {
        let n = |k: &str| u.get(k).and_then(Value::as_u64);
        if let Some(v) = n("input_tokens") {
            self.input = v;
        }
        if let Some(v) = n("cache_creation_input_tokens") {
            self.cache_create = v;
        }
        if let Some(v) = n("cache_read_input_tokens") {
            self.cache_read = v;
        }
        if let Some(v) = n("output_tokens") {
            self.output = v;
        }
        self.seen = true;
    }

    /// `input_tokens` of the API counts only what follows the last cache breakpoint; the prompt is all three.
    fn usage(&self) -> Usage {
        Usage { input_tokens: self.input.saturating_add(self.cache_create).saturating_add(self.cache_read), output_tokens: self.output, cached_tokens: self.cache_read }
    }
}

struct AnthropicMapper {
    store: Arc<Mutex<ReplayStore>>,
    session: String,
    blocks: HashMap<u64, Block>,
    layout: Vec<Slot>,
    ids: Vec<String>,
    replayable: bool,
    replay_bytes: usize,
    usage: UsageAcc,
    stop_reason: Option<String>,
    emitted: bool,
    finished: bool,
}

impl AnthropicMapper {
    fn new(store: Arc<Mutex<ReplayStore>>, session: String) -> Self {
        Self { store, session, blocks: HashMap::new(), layout: Vec::new(), ids: Vec::new(), replayable: true, replay_bytes: 0, usage: UsageAcc::default(), stop_reason: None, emitted: false, finished: false }
    }

    fn keep_for_replay(&mut self, bytes: usize) {
        self.replay_bytes = self.replay_bytes.saturating_add(bytes);
        if self.replay_bytes > REPLAY_ENTRY_CAP {
            self.replayable = false;
        }
    }

    fn start(&mut self, index: u64, cb: &Value, out: &mut Vec<LlmResult<ChatEvent>>) {
        if self.blocks.len() >= MAX_BLOCKS && !self.blocks.contains_key(&index) {
            return;
        }
        let s = |k: &str| cb.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
        let block = match cb.get("type").and_then(Value::as_str).unwrap_or_default() {
            "text" => {
                let text = s("text");
                let has_text = !is_blank(&text);
                if !text.is_empty() {
                    self.emitted = true;
                    out.push(Ok(ChatEvent::TextDelta { text }));
                }
                Block::Text { has_text }
            }
            "thinking" => {
                let text = s("thinking");
                if !text.is_empty() {
                    out.push(Ok(ChatEvent::ReasoningDelta { text: text.clone() }));
                }
                self.keep_for_replay(text.len());
                Block::Thinking { text, signature: s("signature") }
            }
            "redacted_thinking" => {
                let data = s("data");
                self.keep_for_replay(data.len());
                Block::Redacted(data)
            }
            "tool_use" => {
                let start_input = cb.get("input").filter(|i| i.as_object().is_some_and(|o| !o.is_empty())).cloned();
                let id = match s("id") {
                    id if id.is_empty() => format!("toolu_missing_{index}"),
                    id => id,
                };
                Block::Tool { id, name: s("name"), json: String::new(), start_input }
            }
            _ => Block::Other,
        };
        self.blocks.insert(index, block);
    }

    fn delta(&mut self, index: u64, d: &Value, out: &mut Vec<LlmResult<ChatEvent>>) {
        let s = |k: &str| d.get(k).and_then(Value::as_str).unwrap_or_default();
        let mut kept = 0usize;
        let mut overflow = false;
        match (self.blocks.get_mut(&index), d.get("type").and_then(Value::as_str).unwrap_or_default()) {
            (Some(Block::Text { has_text }), "text_delta") => {
                let t = s("text");
                if !t.is_empty() {
                    *has_text |= !is_blank(t);
                    self.emitted = true;
                    out.push(Ok(ChatEvent::TextDelta { text: t.to_string() }));
                }
            }
            (Some(Block::Thinking { text, .. }), "thinking_delta") => {
                let t = s("thinking");
                if !t.is_empty() {
                    // Past the cap the block is not kept (and the response is not replayable), but still shown.
                    if self.replay_bytes <= REPLAY_ENTRY_CAP {
                        text.push_str(t);
                    }
                    kept = t.len();
                    out.push(Ok(ChatEvent::ReasoningDelta { text: t.to_string() }));
                }
            }
            (Some(Block::Thinking { signature, .. }), "signature_delta") => {
                let t = s("signature");
                if self.replay_bytes <= REPLAY_ENTRY_CAP {
                    signature.push_str(t);
                }
                kept = t.len();
            }
            (Some(Block::Tool { json, .. }), "input_json_delta") => {
                let t = s("partial_json");
                if json.len().saturating_add(t.len()) > TOOL_INPUT_CAP {
                    overflow = true;
                } else {
                    json.push_str(t);
                }
            }
            _ => {}
        }
        if overflow {
            self.finished = true;
            out.push(Err(LlmError::Protocol("a tool call's arguments are larger than Malachite accepts".into())));
        }
        if kept > 0 {
            self.keep_for_replay(kept);
        }
    }

    fn stop(&mut self, index: u64, out: &mut Vec<LlmResult<ChatEvent>>) {
        match self.blocks.remove(&index) {
            Some(Block::Text { has_text }) => {
                // Adjacent text blocks are one text to the chat loop.
                if has_text && self.layout.last() != Some(&Slot::Text) {
                    self.layout.push(Slot::Text);
                }
            }
            Some(Block::Thinking { text, signature }) => {
                if signature.is_empty() {
                    // A block without a signature cannot be sent back.
                    self.replayable = false;
                }
                self.layout.push(Slot::Think(json!({"type": "thinking", "thinking": text, "signature": signature})));
            }
            Some(Block::Redacted(data)) => self.layout.push(Slot::Think(json!({"type": "redacted_thinking", "data": data}))),
            Some(Block::Tool { id, name, json, start_input }) => {
                let arguments = if !json.trim().is_empty() {
                    json
                } else {
                    start_input.map(|v| v.to_string()).unwrap_or_else(|| "{}".into())
                };
                self.layout.push(Slot::Tool(id.clone()));
                self.ids.push(id.clone());
                self.emitted = true;
                out.push(Ok(ChatEvent::ToolCall { call_id: id, name, arguments }));
            }
            Some(Block::Other) | None => {}
        }
    }

    fn finish(&mut self, out: &mut Vec<LlmResult<ChatEvent>>) {
        if self.finished {
            return;
        }
        self.finished = true;
        if self.replayable && !self.ids.is_empty() {
            let ids: Vec<String> = self.ids.iter().map(|i| clean_id(i)).collect();
            // The layout names the ids as the next request will spell them.
            let layout: Vec<Slot> = std::mem::take(&mut self.layout).into_iter().map(|s| if let Slot::Tool(id) = s { Slot::Tool(clean_id(&id)) } else { s }).collect();
            self.store.lock().unwrap_or_else(|p| p.into_inner()).record(&self.session, ids, layout, self.replay_bytes);
        }
        let stop = match self.stop_reason.as_deref() {
            Some("end_turn" | "stop_sequence") | None => StopReason::EndTurn,
            Some("tool_use") => StopReason::ToolUse,
            // The window filling up truncates the answer exactly like the output limit does.
            Some("max_tokens" | "model_context_window_exceeded") => StopReason::MaxTokens,
            Some("refusal") => {
                if !self.emitted {
                    out.push(Ok(ChatEvent::TextDelta { text: "(The model declined to answer this request.)".into() }));
                }
                StopReason::Other
            }
            Some(_) => StopReason::Other,
        };
        if self.usage.seen {
            out.push(Ok(ChatEvent::Usage(self.usage.usage())));
        }
        out.push(Ok(ChatEvent::Done { stop }));
    }
}

impl EventMapper for AnthropicMapper {
    fn on_event(&mut self, ev: &SseEvent, out: &mut Vec<LlmResult<ChatEvent>>) {
        if self.finished {
            return;
        }
        // Keep-alives and event types added later are not ours to reject.
        let Ok(v) = serde_json::from_str::<Value>(&ev.data) else { return };
        let kind = v.get("type").and_then(Value::as_str).unwrap_or(ev.event.as_str());
        let index = v.get("index").and_then(Value::as_u64).unwrap_or(0);
        match kind {
            "message_start" => {
                if let Some(u) = v.get("message").and_then(|m| m.get("usage")) {
                    self.usage.merge(u);
                }
            }
            "content_block_start" => {
                if let Some(cb) = v.get("content_block") {
                    self.start(index, cb, out);
                }
            }
            "content_block_delta" => {
                if let Some(d) = v.get("delta") {
                    self.delta(index, d, out);
                }
            }
            "content_block_stop" => self.stop(index, out),
            "message_delta" => {
                if let Some(r) = v.get("delta").and_then(|d| d.get("stop_reason")).and_then(Value::as_str) {
                    self.stop_reason = Some(r.to_string());
                }
                if let Some(u) = v.get("usage") {
                    self.usage.merge(u);
                }
            }
            "message_stop" => self.finish(out),
            "error" => {
                let e = v.get("error");
                let field = |k: &str| e.and_then(|e| e.get(k)).and_then(Value::as_str).unwrap_or_default();
                self.finished = true;
                out.push(Err(map_stream_error(field("type"), field("message"))));
            }
            _ => {}
        }
    }

    fn on_eof(&mut self, out: &mut Vec<LlmResult<ChatEvent>>) {
        if self.finished {
            return;
        }
        if self.stop_reason.is_some() {
            // The last event was lost but the answer was complete.
            self.finish(out);
        } else {
            self.finished = true;
            out.push(Err(LlmError::Transport("the response ended before it was complete".into())));
        }
    }
}

// ───────────────────────────────── tests ─────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;
    use crate::sse::map_all;
    use mlc_auth::MemoryTokenStore;
    use mlc_llm::Turn;
    use mlc_protocol::ToolDef;
    use mlc_protocol::providers::{ProviderKind, ReasoningDialect};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    fn row(base: &str) -> &'static ProviderEntry {
        Box::leak(Box::new(ProviderEntry {
            slug: "anthropic".into(),
            name: "Anthropic".into(),
            kind: ProviderKind::Chat,
            vendor_ids: vec!["anthropic".into()],
            direct: Some(DirectApi {
                base_url: base.into(),
                api: ApiStyle::AnthropicMessages,
                auth: AuthStyle::Header { name: "x-api-key".into() },
                models_path: Some("/models".into()),
                chat_path: None,
                dialect: ReasoningDialect::AnthropicThinking,
                headers: vec![("anthropic-version".into(), "2026-10-21".into())],
                docs_url: None,
                notes: None,
            }),
            ..Default::default()
        }))
    }

    fn req(model: &str, effort: Option<&str>, turns: Vec<Turn>) -> ChatRequest {
        ChatRequest {
            model: model.into(),
            system: "sys".into(),
            turns,
            tools: vec![],
            reasoning_effort: effort.map(str::to_string),
            max_output_tokens: None,
            session_key: Some("s1".into()),
            extras: Default::default(),
        }
    }

    fn call(id: &str, args: &str) -> Content { Content::ToolCall { call_id: id.into(), name: "ls".into(), arguments: args.into() } }

    fn result(id: &str, out: &str, err: bool) -> Content { Content::ToolResult { call_id: id.into(), output: out.into(), is_error: err } }

    fn turn(role: Role, content: Vec<Content>) -> Turn { Turn { role, content } }

    fn plain() -> BuildOpts { BuildOpts { speed: false, replay: true } }

    fn build(r: &ChatRequest) -> Built { build_request(r, &facts_from_catalog(&r.model), &ReplayStore::default(), plain()) }

    fn mapper() -> AnthropicMapper { AnthropicMapper::new(Default::default(), String::new()) }

    fn events(sse: &str) -> Vec<LlmResult<ChatEvent>> { map_all(mapper(), sse.as_bytes()) }

    // ── model ids ──

    #[test]
    fn model_ids_map_to_openrouter_rows_and_generations() {
        for (id, or) in [
            ("claude-opus-5-5", "anthropic/claude-opus-5.5"),
            ("claude-opus-5-6", "anthropic/claude-opus-5.6"),
            ("claude-opus-4-5-20251101", "anthropic/claude-opus-4.5"),
            ("claude-sonnet-4-6", "anthropic/claude-sonnet-4.6"),
            ("claude-haiku-4-5-20251001", "anthropic/claude-haiku-4.5"),
            ("claude-3-5-haiku-latest", "anthropic/claude-3.5-haiku"),
            ("claude-3-7-sonnet-20250219", "anthropic/claude-3.7-sonnet"),
            ("claude-opus-4-20250514", "anthropic/claude-opus-4"),
            ("claude-opus-4-1-20250805", "anthropic/claude-opus-4.1"),
            ("claude-fable-5-2", "anthropic/claude-fable-5.2"),
        ] {
            assert_eq!(openrouter_id(id), or, "{id}");
            assert!(Catalog::embedded().get(or).is_some() || id.starts_with("claude-3") || id == "claude-opus-4-20250514", "{or} is not in the catalog");
        }
        assert_eq!(parse_gen("claude-opus-4-5-20251101"), Some(Gen { family: "opus".into(), major: 4, minor: 5 }));
        assert_eq!(parse_gen("claude-3-5-haiku-latest"), Some(Gen { family: "haiku".into(), major: 3, minor: 5 }));
        assert_eq!(parse_gen("anthropic/claude-sonnet-5.5"), Some(Gen { family: "sonnet".into(), major: 5, minor: 5 }));
        assert_eq!(parse_gen("claude-mythos-preview"), None);
        assert_eq!(parse_gen("gpt-5"), None);
        assert!(fast_capable("claude-opus-5-6") && fast_capable("claude-opus-5-5") && fast_capable("claude-fable-5-2") && !fast_capable("claude-opus-5") && !fast_capable("claude-sonnet-5-5"));
        assert!(preserved_thinking("claude-sonnet-5-5") && !preserved_thinking("claude-opus-5") && !preserved_thinking("claude-sonnet-4-6"));
    }

    // ── golden request bodies ──

    #[test]
    fn an_always_on_model_gets_adaptive_thinking_with_a_summary_and_the_effort_in_output_config() {
        let b = build(&req("claude-opus-5-5", Some("xhigh"), vec![Turn::user("hi")])).body;
        assert_eq!(
            b,
            json!({
                "model": "claude-opus-5-5",
                "max_tokens": 64000,
                "stream": true,
                "system": [{"type": "text", "text": "sys"}],
                "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}],
                "thinking": {"type": "adaptive", "display": "summarized"},
                "output_config": {"effort": "xhigh"}
            })
        );
        // "off" is refused for a model that cannot be switched off: the default (thinking on) applies.
        let off = build(&req("claude-opus-5-5", Some("none"), vec![Turn::user("hi")])).body;
        assert_eq!(off["thinking"], json!({"type": "adaptive", "display": "summarized"}));
        assert!(off.get("output_config").is_none());
    }

    #[test]
    fn switching_thinking_off_is_spelled_the_way_each_model_wants() {
        let body = |model: &str, effort: &str| build(&req(model, Some(effort), vec![Turn::user("hi")])).body;
        // On by default and can be disabled: the explicit form, and no effort next to it.
        let b = body("claude-opus-5", "none");
        assert_eq!(b["thinking"], json!({"type": "disabled"}));
        assert!(b.get("output_config").is_none());
        // Off by default: nothing at all.
        let b = body("claude-opus-4-8", "none");
        assert!(b.get("thinking").is_none() && b.get("output_config").is_none());
        // Opus 4.8 on: adaptive, never "enabled" with a budget (a 400 from Claude 4.7 on).
        let b = body("claude-opus-4-8", "high");
        assert_eq!((b["thinking"].clone(), b["output_config"].clone()), (json!({"type": "adaptive", "display": "summarized"}), json!({"effort": "high"})));
        // Sonnet 5.5 spells it between_tools (OpenRouter says it cannot be switched off; a refreshed list may differ).
        let mut facts = facts_from_catalog("claude-sonnet-5-5");
        facts.caps.reasoning = ReasoningCaps::from_levels(true, false, Some(true), &["low".into(), "medium".into(), "high".into(), "xhigh".into(), "max".into()], Some("high"), false);
        let b = build_request(&req("claude-sonnet-5-5", Some("none"), vec![Turn::user("hi")]), &facts, &ReplayStore::default(), plain()).body;
        assert_eq!(b["thinking"], json!({"type": "between_tools"}));
    }

    #[test]
    fn extended_thinking_models_get_a_budget_that_leaves_room_for_the_answer_and_never_adaptive() {
        // Sonnet 4.5 has no effort levels: any level means "on".
        let b = build(&req("claude-sonnet-4-5", Some("high"), vec![Turn::user("hi")])).body;
        assert_eq!(b["thinking"], json!({"type": "enabled", "budget_tokens": 8192}));
        assert!(b.get("output_config").is_none());
        let b = build(&req("claude-opus-4-5-20251101", Some("on"), vec![Turn::user("hi")])).body;
        let budget = b["thinking"]["budget_tokens"].as_u64().unwrap();
        assert!((1024..b["max_tokens"].as_u64().unwrap()).contains(&budget));
        let mut small = req("claude-opus-4-5-20251101", Some("on"), vec![Turn::user("hi")]);
        small.max_output_tokens = Some(1500);
        assert!(build(&small).body.get("thinking").is_none(), "no room for a 1024-token budget plus an answer");
    }

    #[test]
    fn a_model_that_cannot_reason_or_is_unknown_gets_no_thinking_fields() {
        for m in ["claude-3-5-haiku-latest", "claude-future-9"] {
            let b = build(&req(m, Some("high"), vec![Turn::user("hi")])).body;
            assert!(b.get("thinking").is_none() && b.get("output_config").is_none(), "{m}: {b}");
        }
    }

    #[test]
    fn sampling_parameters_are_never_sent() {
        let b = build(&req("claude-opus-5-5", None, vec![Turn::user("hi")])).body;
        for k in ["temperature", "top_p", "top_k"] {
            assert!(b.get(k).is_none());
        }
    }

    #[test]
    fn max_tokens_follows_the_request_within_the_models_limit() {
        let facts = facts_from_catalog("claude-opus-4-5-20251101");
        let mut r = req("claude-opus-4-5-20251101", None, vec![Turn::user("hi")]);
        assert_eq!(max_tokens_for(&r, &facts, None), 32_000);
        r.max_output_tokens = Some(1_000_000);
        assert_eq!(max_tokens_for(&r, &facts, None), 64_000, "Opus 4.5 writes 64k at most");
        r.max_output_tokens = Some(5000);
        assert_eq!(max_tokens_for(&r, &facts, None), 5000);
        let unknown = facts_from_catalog("claude-brand-new");
        r.max_output_tokens = None;
        assert_eq!(max_tokens_for(&r, &unknown, None), 8192, "an unknown model gets the safe allowance");
    }

    #[test]
    fn tools_results_and_cache_markers_land_where_the_api_wants_them() {
        let mut r = req(
            "claude-opus-5-5",
            None,
            vec![
                Turn::user("list it"),
                turn(Role::Assistant, vec![Content::Text { text: "ok".into() }, call("toolu_1", r#"{"path":"."}"#), call("toolu_2", "")]),
                turn(Role::User, vec![Content::Text { text: "and be quick".into() }, result("toolu_1", "a\nb", false), result("toolu_2", "boom", true)]),
            ],
        );
        r.tools = vec![ToolDef { name: "ls".into(), description: "list".into(), input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}) }];
        r.extras.cache = true;
        let b = build(&r).body;
        assert_eq!(b["tools"], json!([{"name": "ls", "description": "list", "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}}]));
        assert_eq!(b["system"], json!([{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}]));
        assert_eq!(
            b["messages"][1],
            json!({"role": "assistant", "content": [
                {"type": "text", "text": "ok"},
                {"type": "tool_use", "id": "toolu_1", "name": "ls", "input": {"path": "."}},
                {"type": "tool_use", "id": "toolu_2", "name": "ls", "input": {}}
            ]})
        );
        // Results come first in the user turn, the error is flagged, and only the last block carries the marker.
        assert_eq!(
            b["messages"][2],
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": "a\nb"},
                {"type": "tool_result", "tool_use_id": "toolu_2", "content": "boom", "is_error": true},
                {"type": "text", "text": "and be quick", "cache_control": {"type": "ephemeral"}}
            ]})
        );
        r.extras.cache = false;
        assert!(!build(&r).body.to_string().contains("cache_control"));
    }

    #[test]
    fn without_a_system_prompt_the_cache_marker_goes_on_the_last_tool() {
        let mut r = req("claude-opus-5-5", None, vec![Turn::user("hi")]);
        r.system = String::new();
        r.extras.cache = true;
        r.tools = vec![
            ToolDef { name: "a".into(), description: "".into(), input_schema: json!({"type": "object"}) },
            ToolDef { name: "b".into(), description: "".into(), input_schema: json!("not a schema") },
        ];
        let b = build(&r).body;
        assert!(b.get("system").is_none());
        assert!(b["tools"][0].get("cache_control").is_none());
        assert_eq!(b["tools"][1]["cache_control"], json!({"type": "ephemeral"}));
        assert_eq!(b["tools"][1]["input_schema"], json!({"type": "object", "properties": {}}));
    }

    #[test]
    fn a_conversation_the_api_would_reject_is_repaired_before_sending() {
        // A call that never got its result (cancelled), a result for a call that is gone, a foreign id spelling,
        // a blank turn and a reasoning item.
        let r = req(
            "claude-opus-5-5",
            None,
            vec![
                Turn::user("go"),
                Turn::user("   "),
                turn(Role::Assistant, vec![Content::Reasoning { text: "x".into(), encrypted: None, id: None }, call("call_a|1", "not json")]),
                turn(Role::User, vec![result("orphan", "?", false), Content::Text { text: "never mind".into() }]),
            ],
        );
        let b = build(&r).body;
        let msgs = b["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3, "{b}");
        assert_eq!(msgs[0]["content"].as_array().unwrap().len(), 1, "the blank turn is dropped");
        assert_eq!(msgs[1]["content"][0]["id"], "call_a_1");
        assert_eq!(msgs[1]["content"][0]["input"], json!({"_malformed_arguments": "not json"}));
        assert_eq!(msgs[2]["content"][0]["tool_use_id"], "call_a_1");
        assert_eq!(msgs[2]["content"][0]["is_error"], true, "the unanswered call gets an error result");
        assert_eq!(msgs[2]["content"][1], json!({"type": "text", "text": "never mind"}));
        assert!(!msgs[2].to_string().contains("orphan"));
    }

    #[test]
    fn fast_mode_is_a_top_level_field_only_when_allowed() {
        let r = req("claude-opus-5-5", None, vec![Turn::user("hi")]);
        let facts = facts_from_catalog(&r.model);
        let on = build_request(&r, &facts, &ReplayStore::default(), BuildOpts { speed: true, replay: true });
        assert_eq!(on.body["speed"], "fast");
        assert!(on.fast);
        assert!(build(&r).body.get("speed").is_none());
        assert!(facts.caps.fast.is_some() && facts_from_catalog("claude-sonnet-5-5").caps.fast.is_none());
    }

    // ── input files ──

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR made-up image";
    const PDF: &[u8] = b"%PDF-1.7\n1 0 obj << >> endobj\n%%EOF";
    const WAV: &[u8] = b"RIFF\x24\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0";

    fn file(mime: &str, name: &str, bytes: &[u8]) -> Content { Content::Media(MediaInput::new(mime, name, bytes)) }

    fn b64(bytes: &[u8]) -> String { MediaData::from(bytes).base64() }

    #[test]
    fn files_become_image_and_document_blocks_after_the_text() {
        let r = req(
            "claude-opus-5-5",
            None,
            vec![turn(
                Role::User,
                vec![
                    Content::Text { text: "What do these say?".into() },
                    file("image/png", "shot.png", PNG),
                    file("application/pdf", "spec.pdf", PDF),
                    file("text/markdown", "notes.md", b"# Notes\nship it"),
                ],
            )],
        );
        let mut cached = r.clone();
        cached.extras.cache = true;
        for (r, cache) in [(r, false), (cached, true)] {
            let b = build(&r).body;
            let mut last = json!({"type": "document", "source": {"type": "text", "media_type": "text/plain", "data": "# Notes\nship it"}, "title": "notes.md"});
            if cache {
                last["cache_control"] = json!({"type": "ephemeral"});
            }
            assert_eq!(
                b["messages"],
                json!([{"role": "user", "content": [
                    {"type": "text", "text": "What do these say?"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": b64(PNG)}},
                    {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": b64(PDF)}, "title": "spec.pdf"},
                    last
                ]}]),
                "the cache marker stays on the last block only"
            );
        }
    }

    #[test]
    fn a_tool_result_carries_the_image_its_tool_returned() {
        let mut r = req(
            "claude-opus-5-5",
            None,
            vec![
                Turn::user("look at the screenshot"),
                turn(Role::Assistant, vec![call("toolu_1", r#"{"path":"shot.png"}"#), call("toolu_2", "{}"), call("toolu_3", "{}")]),
                turn(
                    Role::User,
                    vec![
                        result("toolu_1", "shot.png (PNG 1280x800), shown below", false),
                        file("image/png", "shot.png", PNG),
                        result("toolu_2", "", false),
                        file("application/pdf", "", PDF),
                        result("toolu_3", "could not render", true),
                        file("image/png", "broken.png", PNG),
                    ],
                ),
            ],
        );
        r.extras.cache = true;
        let b = build(&r).body;
        let image = json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": b64(PNG)}});
        assert_eq!(
            b["messages"][2]["content"],
            json!([
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": [{"type": "text", "text": "shot.png (PNG 1280x800), shown below"}, image.clone()]},
                {"type": "tool_result", "tool_use_id": "toolu_2", "content": [{"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": b64(PDF)}}]},
                {"type": "tool_result", "tool_use_id": "toolu_3", "content": "could not render", "is_error": true},
                {"type": "image", "source": image["source"].clone(), "cache_control": {"type": "ephemeral"}}
            ]),
            "a blank text and an untitled document are left out; an error result stays text and its file follows the results"
        );
        // When the result is the last block, the marker goes on the result, never inside it.
        r.turns[1].content.truncate(1);
        r.turns[2].content.truncate(2);
        let b = build(&r).body;
        assert_eq!(b["messages"][2]["content"].as_array().map(Vec::len), Some(1));
        let last = &b["messages"][2]["content"][0];
        assert_eq!(last["cache_control"], json!({"type": "ephemeral"}));
        assert!(last["content"][1].get("cache_control").is_none());
    }

    #[test]
    fn repair_keeps_results_first_and_their_files_with_them() {
        let r = req(
            "claude-opus-5-5",
            None,
            vec![
                Turn::user("go"),
                turn(Role::Assistant, vec![call("toolu_a", "{}"), call("toolu_b", "{}")]),
                turn(
                    Role::User,
                    vec![
                        Content::Text { text: "and this one".into() },
                        file("image/png", "mine.png", PNG),
                        result("toolu_a", "a", false),
                        file("image/png", "a.png", PNG),
                        result("orphan", "gone", false),
                        file("image/png", "orphan.png", PNG),
                    ],
                ),
            ],
        );
        let b = build(&r).body;
        let c = b["messages"][2]["content"].as_array().unwrap();
        let kinds: Vec<&str> = c.iter().map(|x| x["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["tool_result", "tool_result", "text", "image"], "{c:?}");
        assert_eq!(c[0]["tool_use_id"], "toolu_a");
        assert_eq!(c[0]["content"][1]["type"], "image", "a.png stays inside its result");
        assert_eq!((c[1]["tool_use_id"].as_str(), c[1]["is_error"].as_bool()), (Some("toolu_b"), Some(true)), "the unanswered call gets an error result");
        assert_eq!(c[2]["text"], "and this one");
        assert!(!b.to_string().contains("orphan"), "the orphan result goes with its file");
    }

    #[test]
    fn a_tool_loop_whose_result_carries_a_file_still_gets_its_thinking_back() {
        let (_, store) = run_response("toolu_A");
        let mut turns = loop_turns("toolu_A");
        turns[2].content.push(file("image/png", "shot.png", PNG));
        let r = req("claude-opus-5", Some("high"), turns);
        let b = build_request(&r, &facts_from_catalog(&r.model), &store, plain());
        assert!(b.replayed);
        assert_eq!(b.body["messages"][2]["content"][0]["content"][1]["type"], "image");
    }

    #[test]
    fn files_the_api_or_the_model_cannot_take_become_notes() {
        let gif = b"GIF89a\x01\0\x01\0made-up";
        let r = req(
            "claude-opus-5-5",
            None,
            vec![turn(
                Role::User,
                vec![
                    file("audio/wav", "memo.wav", WAV),
                    file("video/mp4", "clip.mp4", b"\0\0\0\x18ftypmp42"),
                    file("image/png", "empty.png", b""),
                    file("image/jpeg", "really-a-gif.jpg", gif),
                    file("image/png", "not-an-image.png", b"hello"),
                    file("image/png", "huge.png", &[PNG, &vec![0u8; MAX_INPUT_IMAGE_BYTES]].concat()),
                    file("", "", b"\x00\x01\x02"),
                    file("text/plain", "latin1.txt", b"caf\xe9"),
                ],
            )],
        );
        let b = build(&r).body;
        let c = b["messages"][0]["content"].as_array().unwrap();
        let shown: Vec<String> = c.iter().map(|x| if x["type"] == "text" { x["text"].as_str().unwrap().to_string() } else { format!("<{}>", x["source"]["media_type"].as_str().unwrap()) }).collect();
        assert_eq!(
            shown,
            [
                "[memo.wav left out: the Anthropic API does not take audio/wav files]",
                "[clip.mp4 left out: the Anthropic API does not take video/mp4 files]",
                "[empty.png left out: the file is empty]",
                "<image/gif>",
                "[not-an-image.png left out: its bytes are not a PNG, JPEG, GIF or WebP image]",
                "[huge.png left out: 3.75 MB is over the 3.75 MB an image may have]",
                "[a file left out: the Anthropic API does not take files without a type]",
                "[latin1.txt left out: it is not UTF-8 text]",
            ]
        );

        // A model whose facts say it reads no PDFs (and no images) gets notes, not a request the API refuses.
        let mut facts = facts_from_catalog("claude-opus-5-5");
        facts.caps.native.set(Capability::FileIn, NativeFact::no(FactSource::ProviderApi));
        facts.caps.native.set(Capability::ImageIn, NativeFact::no(FactSource::ProviderApi));
        let r = req("claude-opus-5-5", None, vec![turn(Role::User, vec![file("application/pdf", "spec.pdf", PDF), file("image/png", "a.png", PNG)])]);
        let b = build_request(&r, &facts, &ReplayStore::default(), plain()).body;
        assert_eq!(
            b["messages"][0]["content"],
            json!([{"type": "text", "text": "[spec.pdf left out: this model does not read PDFs]"}, {"type": "text", "text": "[a.png left out: this model does not read images]"}])
        );
        // Files in an assistant turn are never sent.
        let r = req("claude-opus-5-5", None, vec![Turn::user("hi"), turn(Role::Assistant, vec![Content::Text { text: "ok".into() }, file("image/png", "a.png", PNG)])]);
        assert!(!build(&r).body.to_string().contains("image/png"));
    }

    #[test]
    fn a_request_carries_the_newest_files_within_the_limits() {
        // One file per turn, more than a request may carry: the oldest become notes.
        let n = MAX_INPUT_MEDIA_PER_REQUEST + 2;
        let mut turns = Vec::new();
        for i in 0..n {
            turns.push(turn(Role::User, vec![Content::Text { text: format!("file {i}") }, file("image/png", &format!("f{i}.png"), PNG)]));
            turns.push(Turn::assistant("seen"));
        }
        let b = build(&req("claude-opus-5-5", None, turns)).body;
        let images = b.to_string().matches("\"type\":\"image\"").count();
        assert_eq!(images, MAX_INPUT_MEDIA_PER_REQUEST);
        assert_eq!(b["messages"][0]["content"][1]["text"], "[f0.png left out: too many files in one request; read it again if you still need it]");
        assert_eq!(b["messages"][2]["content"][1]["text"], "[f1.png left out: too many files in one request; read it again if you still need it]");
        assert_eq!(b["messages"][4]["content"][1]["type"], "image");
        // Bytes count too, but the newest file always goes.
        let big = [PDF, &vec![b' '; MAX_INPUT_MEDIA_BYTES_PER_REQUEST]].concat();
        let turns = vec![turn(Role::User, vec![file("application/pdf", "old.pdf", PDF)]), Turn::assistant("ok"), turn(Role::User, vec![file("application/pdf", "big.pdf", &big)])];
        let b = build(&req("claude-opus-5-5", None, turns)).body;
        assert_eq!(b["messages"][0]["content"][0]["type"], "text");
        assert_eq!(b["messages"][2]["content"][0]["type"], "document");
    }

    // ── thinking replay ──

    /// A response with two thinking blocks (one redacted), text and a tool call, run through the mapper; also
    /// the store it recorded into.
    fn run_response(id: &str) -> (Vec<LlmResult<ChatEvent>>, ReplayStore) {
        let sse = format!(
            concat!(
                "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"usage\":{{\"input_tokens\":10,\"output_tokens\":1}}}}}}\n\n",
                "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}}}\n\n",
                "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"thinking_delta\",\"thinking\":\"hm\"}}}}\n\n",
                "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"signature_delta\",\"signature\":\"SIG1\"}}}}\n\n",
                "event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n",
                "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":1,\"content_block\":{{\"type\":\"redacted_thinking\",\"data\":\"RED\"}}}}\n\n",
                "event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":1}}\n\n",
                "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":2,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n",
                "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":2,\"delta\":{{\"type\":\"text_delta\",\"text\":\"Looking.\"}}}}\n\n",
                "event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":2}}\n\n",
                "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":3,\"content_block\":{{\"type\":\"tool_use\",\"id\":\"{id}\",\"name\":\"ls\",\"input\":{{}}}}}}\n\n",
                "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":3,\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":\"{{\\\"path\\\"\"}}}}\n\n",
                "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":3,\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":\": \\\".\\\"}}\"}}}}\n\n",
                "event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":3}}\n\n",
                "event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"tool_use\"}},\"usage\":{{\"output_tokens\":42}}}}\n\n",
                "event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n",
            ),
            id = id
        );
        let store = Arc::new(Mutex::new(ReplayStore::default()));
        let out = map_all(AnthropicMapper::new(store.clone(), "s1".into()), sse.as_bytes());
        let store = Arc::try_unwrap(store).map(|m| m.into_inner().unwrap_or_default()).unwrap_or_default();
        (out, store)
    }

    fn loop_turns(id: &str) -> Vec<Turn> {
        vec![
            Turn::user("list it"),
            turn(Role::Assistant, vec![Content::Text { text: "Looking.".into() }, call(id, r#"{"path": "."}"#)]),
            turn(Role::User, vec![result(id, "a", false)]),
        ]
    }

    #[test]
    fn a_response_with_thinking_text_and_a_tool_call_maps_to_chat_events() {
        let (out, _) = run_response("toolu_A");
        let events: Vec<ChatEvent> = out.into_iter().map(|e| e.unwrap()).collect();
        assert_eq!(
            events,
            vec![
                ChatEvent::ReasoningDelta { text: "hm".into() },
                ChatEvent::TextDelta { text: "Looking.".into() },
                ChatEvent::ToolCall { call_id: "toolu_A".into(), name: "ls".into(), arguments: "{\"path\": \".\"}".into() },
                ChatEvent::Usage(Usage { input_tokens: 10, output_tokens: 42, cached_tokens: 0 }),
                ChatEvent::Done { stop: StopReason::ToolUse },
            ]
        );
    }

    #[test]
    fn thinking_blocks_of_a_response_are_put_back_before_the_matching_tool_call() {
        let (_, store) = run_response("toolu_A");
        let r = req("claude-opus-5", Some("high"), loop_turns("toolu_A"));
        let b = build_request(&r, &facts_from_catalog(&r.model), &store, plain());
        assert!(b.replayed);
        assert_eq!(
            b.body["messages"][1]["content"],
            json!([
                {"type": "thinking", "thinking": "hm", "signature": "SIG1"},
                {"type": "redacted_thinking", "data": "RED"},
                {"type": "text", "text": "Looking."},
                {"type": "tool_use", "id": "toolu_A", "name": "ls", "input": {"path": "."}}
            ])
        );
        assert_eq!(b.body["thinking"], json!({"type": "adaptive", "display": "summarized"}));
        assert!(b.beta.is_empty() && b.body["thinking"].get("block_binding").is_none(), "Opus 5 has no prefix check");
    }

    #[test]
    fn models_with_preserved_thinking_ask_the_api_to_drop_blocks_that_no_longer_fit() {
        let (_, store) = run_response("toolu_A");
        let r = req("claude-opus-5-5", None, loop_turns("toolu_A"));
        let b = build_request(&r, &facts_from_catalog(&r.model), &store, plain());
        assert_eq!(b.body["thinking"]["block_binding"], json!({"prefix_mismatch_behavior": "drop_block"}));
        assert_eq!(b.beta, vec![BINDING_BETA]);
    }

    #[test]
    fn missing_thinking_in_a_tool_loop_switches_thinking_off_where_the_model_allows_it() {
        // Nothing remembered (a restart): Opus 5 can be switched off, so it is, and no thinking block is sent.
        let b = build(&req("claude-opus-5", Some("high"), loop_turns("toolu_A")));
        assert!(!b.replayed);
        assert_eq!(b.body["thinking"], json!({"type": "disabled"}));
        assert!(b.body.get("output_config").is_none());
        // Opus 5.5 cannot be switched off: the configuration stays as it was, only the blocks are missing.
        let b = build(&req("claude-opus-5-5", Some("high"), loop_turns("toolu_A")));
        assert_eq!(b.body["thinking"], json!({"type": "adaptive", "display": "summarized"}));
        assert_eq!(b.body["output_config"], json!({"effort": "high"}));
        // A fresh user turn needs nothing back, so thinking stays on.
        assert_eq!(build(&req("claude-opus-5", Some("high"), vec![Turn::user("hello")])).body["thinking"]["type"], "adaptive");
    }

    #[test]
    fn thinking_is_only_replayed_for_the_same_calls_in_the_same_order() {
        let (_, store) = run_response("toolu_A");
        let facts = facts_from_catalog("claude-opus-5");
        let try_turns = |turns: Vec<Turn>| build_request(&req("claude-opus-5", Some("high"), turns), &facts, &store, plain()).replayed;
        assert!(try_turns(loop_turns("toolu_A")));
        assert!(!try_turns(loop_turns("toolu_B")), "other call ids");
        // The text the response did not have: the layout no longer matches.
        let mut t = loop_turns("toolu_A");
        t[1] = turn(Role::Assistant, vec![call("toolu_A", "{}")]);
        assert!(!try_turns(t));
        // Several text contents are the one text of the response.
        let mut t = loop_turns("toolu_A");
        t[1] = turn(Role::Assistant, vec![Content::Text { text: "Look".into() }, Content::Text { text: "ing.".into() }, call("toolu_A", "{}")]);
        assert!(try_turns(t));
        // Another session never sees it.
        let mut other = req("claude-opus-5", Some("high"), loop_turns("toolu_A"));
        other.session_key = Some("someone else".into());
        assert!(!build_request(&other, &facts, &store, plain()).replayed);
        // And thinking switched off by the request is not replayed.
        let off = req("claude-opus-5", Some("none"), loop_turns("toolu_A"));
        assert!(!build_request(&off, &facts, &store, plain()).replayed);
    }

    #[test]
    fn older_turns_of_the_loop_follow_the_newest_without_a_gap() {
        let think = |s: &str| Slot::Think(json!({"type": "thinking", "thinking": "", "signature": s}));
        let mut store = ReplayStore::default();
        store.record("s1", vec!["t2".into()], vec![think("S2"), Slot::Tool("t2".into())], 10);
        store.record("s1", vec!["t3".into()], vec![think("S3"), Slot::Tool("t3".into())], 10);
        let turns = vec![
            Turn::user("go"),
            turn(Role::Assistant, vec![call("t1", "{}")]),
            turn(Role::User, vec![result("t1", "r", false)]),
            turn(Role::Assistant, vec![call("t2", "{}")]),
            turn(Role::User, vec![result("t2", "r", false)]),
            turn(Role::Assistant, vec![call("t3", "{}")]),
            turn(Role::User, vec![result("t3", "r", false)]),
        ];
        let facts = facts_from_catalog("claude-opus-5");
        let b = build_request(&req("claude-opus-5", None, turns), &facts, &store, plain()).body;
        let sigs: Vec<String> = b["messages"].as_array().unwrap().iter().flat_map(|m| m["content"].as_array().unwrap().clone()).filter(|c| c["type"] == "thinking").map(|c| c["signature"].as_str().unwrap().to_string()).collect();
        assert_eq!(sigs, ["S2", "S3"], "t1 has none: the older turn is simply left out");

        // Were t3 missing and t2 present, nothing may be sent (t2 alone would leave a gap before the newest turn).
        let mut gap = ReplayStore::default();
        gap.record("s1", vec!["t2".into()], vec![think("S2"), Slot::Tool("t2".into())], 10);
        let turns = vec![
            Turn::user("go"),
            turn(Role::Assistant, vec![call("t2", "{}")]),
            turn(Role::User, vec![result("t2", "r", false)]),
            turn(Role::Assistant, vec![call("t3", "{}")]),
            turn(Role::User, vec![result("t3", "r", false)]),
        ];
        let b = build_request(&req("claude-opus-5", Some("high"), turns), &facts, &gap, plain());
        assert!(!b.replayed && !b.body.to_string().contains("\"signature\""));
    }

    #[test]
    fn the_store_is_bounded_and_ignores_oversized_or_unsigned_thinking() {
        let mut store = ReplayStore::default();
        for i in 0..(REPLAY_ENTRIES_PER_SESSION + 10) {
            store.record("s", vec![format!("t{i}")], vec![Slot::Tool(format!("t{i}"))], 100);
        }
        assert_eq!(store.sessions.get("s").map(|s| s.entries.len()), Some(REPLAY_ENTRIES_PER_SESSION));
        assert_eq!(store.bytes, REPLAY_ENTRIES_PER_SESSION * 100);
        for i in 0..(REPLAY_SESSIONS + 5) {
            store.record(&format!("session{i}"), vec!["x".into()], vec![Slot::Tool("x".into())], 1);
        }
        assert!(store.sessions.len() <= REPLAY_SESSIONS);
        let before = store.bytes;
        store.record("big", vec!["x".into()], vec![], REPLAY_ENTRY_CAP + 1);
        assert_eq!(store.bytes, before);

        // A thinking block that arrives without a signature cannot be sent back, so the response is not recorded.
        let sse = concat!(
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"u1\",\"name\":\"ls\"}}\n\n",
            "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let shared = Arc::new(Mutex::new(ReplayStore::default()));
        let out = map_all(AnthropicMapper::new(shared.clone(), "s".into()), sse.as_bytes());
        assert!(out.iter().any(|e| matches!(e, Ok(ChatEvent::ToolCall { arguments, .. }) if arguments == "{}")));
        assert!(shared.lock().unwrap().sessions.is_empty());
    }

    // ── stream mapping ──

    #[test]
    fn cache_reads_count_as_cached_and_all_three_input_counts_make_the_prompt() {
        let sse = concat!(
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5,\"cache_creation_input_tokens\":100,\"cache_read_input_tokens\":2000,\"output_tokens\":1}}}\n\n",
            "data: {\"type\":\"ping\"}\n\n",
            "data: {\"type\":\"future_event\",\"x\":1}\n\n",
            "data: not json at all\n\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":9}}\n\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let out: Vec<ChatEvent> = events(sse).into_iter().map(|e| e.unwrap()).collect();
        assert_eq!(out, vec![ChatEvent::Usage(Usage { input_tokens: 2105, output_tokens: 9, cached_tokens: 2000 }), ChatEvent::Done { stop: StopReason::MaxTokens }]);
    }

    #[test]
    fn errors_and_truncation_inside_a_stream_end_it_with_an_error() {
        let overloaded = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";
        match events(overloaded).pop() {
            Some(Err(LlmError::Http { status: 529, body })) => assert!(body.contains("overloaded") && body.contains("try again"), "{body}"),
            other => panic!("{other:?}"),
        }
        let cut = "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"Hel\"}}\n\n";
        let out = events(cut);
        assert!(matches!(out.first(), Some(Ok(ChatEvent::TextDelta { .. }))));
        assert!(matches!(out.last(), Some(Err(LlmError::Transport(_)))), "{out:?}");
        // Complete but for the closing event: the answer stands.
        let nearly = "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n";
        assert!(matches!(events(nearly).last(), Some(Ok(ChatEvent::Done { stop: StopReason::EndTurn }))));
    }

    #[test]
    fn hostile_input_does_not_panic_or_grow_without_bound() {
        let mut sse = String::new();
        // Deltas for blocks that never started, absurd indexes, wrong field types, and far too many blocks.
        sse.push_str("data: {\"type\":\"content_block_delta\",\"index\":99,\"delta\":{\"type\":\"text_delta\",\"text\":\"x\"}}\n\n");
        sse.push_str("data: {\"type\":\"content_block_delta\",\"index\":\"a\",\"delta\":7}\n\n");
        sse.push_str("data: {\"type\":\"content_block_stop\",\"index\":18446744073709551615}\n\n");
        sse.push_str("data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":12},\"usage\":{\"output_tokens\":-1}}\n\n");
        for i in 0..(MAX_BLOCKS + 50) {
            sse.push_str(&format!("data: {{\"type\":\"content_block_start\",\"index\":{i},\"content_block\":{{\"type\":\"thinking\"}}}}\n\n"));
        }
        sse.push_str("data: {\"type\":\"message_stop\"}\n\n");
        assert!(matches!(events(&sse).last(), Some(Ok(ChatEvent::Done { .. }))));
        let big = format!(
            "data: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"tool_use\",\"id\":\"a\",\"name\":\"n\"}}}}\n\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":\"{}\"}}}}\n\n",
            "x".repeat(TOOL_INPUT_CAP + 1)
        );
        assert!(matches!(events(&big).last(), Some(Err(LlmError::Protocol(_)))));
    }

    #[test]
    fn a_refusal_without_any_content_says_so() {
        let sse = "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\"}}\n\ndata: {\"type\":\"message_stop\"}\n\n";
        let out: Vec<ChatEvent> = events(sse).into_iter().map(|e| e.unwrap()).collect();
        assert!(matches!(&out[0], ChatEvent::TextDelta { text } if text.contains("declined")));
        assert_eq!(out[1], ChatEvent::Done { stop: StopReason::Other });
    }

    // ── errors ──

    #[test]
    fn http_errors_map_to_the_kinds_the_agent_acts_on() {
        let body = |t: &str, m: &str| format!(r#"{{"type":"error","error":{{"type":"{t}","message":"{m}"}},"request_id":"req_1"}}"#);
        assert!(matches!(map_http_error(401, None, &body("authentication_error", "invalid x-api-key")), LlmError::Unauthorized(m) if m == "invalid x-api-key"));
        assert!(matches!(map_http_error(403, None, &body("permission_error", "nope")), LlmError::Unauthorized(_)));
        assert!(matches!(map_http_error(429, Some("12"), &body("rate_limit_error", "slow down")), LlmError::RateLimited { retry_after_ms: Some(12_000), .. }));
        assert!(matches!(map_http_error(429, None, &body("rate_limit_error", "spend cap")), LlmError::RateLimited { retry_after_ms: None, .. }));
        match map_http_error(529, None, &body("overloaded_error", "Overloaded")) {
            LlmError::Http { status: 529, body } => assert!(body.contains("overloaded") && body.contains("temporary")),
            e => panic!("{e:?}"),
        }
        assert!(matches!(map_http_error(400, None, &body("invalid_request_error", "prompt is too long: 215000 tokens > 200000 maximum")), LlmError::ContextOverflow(_)));
        assert!(matches!(
            map_http_error(400, None, &body("invalid_request_error", "input length and `max_tokens` exceed context limit: 188240 + 21333 > 200000, decrease input length or `max_tokens` and try again")),
            LlmError::ContextOverflow(_)
        ));
        assert!(matches!(map_http_error(413, None, &body("request_too_large", "Request exceeds the maximum allowed number of bytes.")), LlmError::ContextOverflow(_)));
        match map_http_error(400, None, &body("invalid_request_error", "temperature: removed")) {
            LlmError::Http { status: 400, body } => assert!(body.starts_with("invalid_request_error: ")),
            e => panic!("{e:?}"),
        }
        assert!(matches!(map_http_error(500, None, "<html>oops</html>"), LlmError::Http { status: 500, .. }));
    }

    // ── a fake server ──

    #[derive(Clone, Debug)]
    struct Seen {
        method: String,
        path: String,
        headers: HashMap<String, String>,
        body: String,
    }

    type Reply = (u16, &'static str, String, String);

    async fn read_req(sock: &mut TcpStream) -> Option<Seen> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        let end = loop {
            let n = sock.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(chunk.get(..n)?);
            if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break p + 4;
            }
        };
        let head = String::from_utf8_lossy(buf.get(..end)?).to_string();
        let mut lines = head.lines();
        let mut first = lines.next()?.split_whitespace();
        let (method, path) = (first.next()?.to_string(), first.next()?.to_string());
        let headers: HashMap<String, String> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
        let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
        while buf.len() < end + len {
            let n = sock.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(chunk.get(..n)?);
        }
        Some(Seen { method, path, headers, body: String::from_utf8_lossy(buf.get(end..).unwrap_or_default()).to_string() })
    }

    async fn serve(handler: impl Fn(&Seen) -> Reply + Send + Sync + 'static) -> (String, Arc<Mutex<Vec<Seen>>>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (s2, handler) = (seen.clone(), Arc::new(handler));
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = l.accept().await else { return };
                let (seen, handler) = (s2.clone(), handler.clone());
                tokio::spawn(async move {
                    let Some(req) = read_req(&mut sock).await else { return };
                    seen.lock().unwrap().push(req.clone());
                    let (status, ctype, body, extra) = handler(&req);
                    let resp = format!("HTTP/1.1 {status} X\r\nContent-Type: {ctype}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (url, seen)
    }

    fn auth_with_key(key: &str) -> AuthManager {
        let a = AuthManager::new(vec![], Arc::new(MemoryTokenStore::new()));
        a.set_api_key(&ProviderId::from_slug("anthropic"), key).unwrap();
        a
    }

    const END: &str = "data: {\"type\":\"message_stop\"}\n\n";

    fn sse_body(id: &str) -> String {
        format!(
            concat!(
                "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"usage\":{{\"input_tokens\":3,\"cache_read_input_tokens\":4}}}}}}\n\n",
                "event: ping\ndata: {{\"type\":\"ping\"}}\n\n",
                "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}}}\n\n",
                "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"thinking_delta\",\"thinking\":\"plan\"}}}}\n\n",
                "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"signature_delta\",\"signature\":\"SIG\"}}}}\n\n",
                "event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n",
                "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":1,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n",
                "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":1,\"delta\":{{\"type\":\"text_delta\",\"text\":\"Hel\"}}}}\n\n",
                "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":1,\"delta\":{{\"type\":\"text_delta\",\"text\":\"lo\"}}}}\n\n",
                "event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":1}}\n\n",
                "event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":2,\"content_block\":{{\"type\":\"tool_use\",\"id\":\"{id}\",\"name\":\"ls\",\"input\":{{}}}}}}\n\n",
                "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":2,\"delta\":{{\"type\":\"input_json_delta\",\"partial_json\":\"{{\\\"p\\\":1}}\"}}}}\n\n",
                "event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":2}}\n\n",
                "event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"tool_use\"}},\"usage\":{{\"output_tokens\":7}}}}\n\n",
                "event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n",
            ),
            id = id
        )
    }

    async fn collect(chat: &AnthropicChat, r: ChatRequest) -> LlmResult<Vec<ChatEvent>> {
        let mut s = chat.stream(r).await?;
        let mut out = Vec::new();
        while let Some(e) = s.next().await {
            out.push(e?);
        }
        Ok(out)
    }

    #[tokio::test]
    async fn a_streaming_round_trip_then_the_tool_result_comes_back_with_the_thinking() {
        let (url, seen) = serve(|r| if r.path == "/v1/messages" { (200, "text/event-stream", sse_body("toolu_77"), String::new()) } else { (404, "text/plain", "no".into(), String::new()) }).await;
        let chat = AnthropicChat::new(row(&format!("{url}/v1/")), auth_with_key("sk-ant-live-secret-1"));
        assert_eq!(chat.provider(), ProviderId::Hosted("anthropic".into()));

        let mut first = req("claude-opus-5-5", Some("high"), vec![Turn::user("list")]);
        first.tools = vec![ToolDef { name: "ls".into(), description: "list".into(), input_schema: json!({"type": "object"}) }];
        first.extras.cache = true;
        let evs = collect(&chat, first).await.unwrap();
        assert_eq!(
            evs,
            vec![
                ChatEvent::ReasoningDelta { text: "plan".into() },
                ChatEvent::TextDelta { text: "Hel".into() },
                ChatEvent::TextDelta { text: "lo".into() },
                ChatEvent::ToolCall { call_id: "toolu_77".into(), name: "ls".into(), arguments: "{\"p\":1}".into() },
                ChatEvent::Usage(Usage { input_tokens: 7, output_tokens: 7, cached_tokens: 4 }),
                ChatEvent::Done { stop: StopReason::ToolUse },
            ]
        );

        // The chat loop keeps the text and the call, not the reasoning; the next request carries the result.
        let turns = vec![
            Turn::user("list"),
            turn(Role::Assistant, vec![Content::Text { text: "Hello".into() }, call("toolu_77", "{\"p\":1}")]),
            turn(Role::User, vec![result("toolu_77", "a b", false)]),
        ];
        let _ = collect(&chat, req("claude-opus-5-5", Some("high"), turns)).await.unwrap();

        let s = seen.lock().unwrap();
        assert_eq!(s.len(), 2);
        let r = &s[0];
        assert_eq!((r.method.as_str(), r.path.as_str()), ("POST", "/v1/messages"));
        assert_eq!(r.headers.get("x-api-key").map(String::as_str), Some("sk-ant-live-secret-1"));
        assert_eq!(r.headers.get("anthropic-version").map(String::as_str), Some("2026-10-21"));
        assert!(!r.headers.contains_key("authorization"), "never a bearer token");
        assert_eq!(r.headers.get("accept").map(String::as_str), Some("text/event-stream"));
        assert!(!r.headers.contains_key("anthropic-beta"));
        let sent: Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!((sent["model"].clone(), sent["stream"].clone()), (json!("claude-opus-5-5"), json!(true)));

        let second: Value = serde_json::from_str(&s[1].body).unwrap();
        assert_eq!(s[1].headers.get("anthropic-beta").map(String::as_str), Some(BINDING_BETA));
        assert_eq!(second["messages"][1]["content"][0], json!({"type": "thinking", "thinking": "plan", "signature": "SIG"}));
        assert_eq!(second["messages"][1]["content"][2]["id"], "toolu_77");
        assert_eq!(second["messages"][2]["content"][0]["type"], "tool_result");
    }

    #[tokio::test]
    async fn a_rejected_thinking_block_is_retried_once_without_thinking() {
        let (url, seen) = serve(|r| {
            if r.body.contains("\"signature\"") {
                (400, "application/json", r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.1.content.0: Invalid `signature` in `thinking` block. The block is bound to a different conversation."}}"#.into(), String::new())
            } else {
                (200, "text/event-stream", END.into(), String::new())
            }
        })
        .await;
        let chat = AnthropicChat::new(row(&url), auth_with_key("sk-ant-live-secret-2"));
        // Remember a response so the next request replays it.
        chat.replay.lock().unwrap().record(
            "s1",
            vec!["toolu_A".into()],
            vec![Slot::Think(json!({"type": "thinking", "thinking": "", "signature": "S"})), Slot::Text, Slot::Tool("toolu_A".into())],
            10,
        );
        let evs = collect(&chat, req("claude-opus-5", Some("high"), loop_turns("toolu_A"))).await.unwrap();
        assert_eq!(evs, vec![ChatEvent::Done { stop: StopReason::EndTurn }]);
        let s = seen.lock().unwrap();
        assert_eq!(s.len(), 2);
        assert!(s[0].body.contains("\"signature\"") && !s[1].body.contains("\"signature\""));
        let second: Value = serde_json::from_str(&s[1].body).unwrap();
        assert_eq!(second["thinking"], json!({"type": "disabled"}), "Opus 5 can be switched off for that request");
    }

    #[tokio::test]
    async fn fast_mode_that_is_refused_is_retried_at_standard_speed() {
        let (url, seen) = serve(|r| {
            if r.body.contains("\"speed\"") {
                (429, "application/json", r#"{"type":"error","error":{"type":"rate_limit_error","message":"fast mode capacity"}}"#.into(), "retry-after: 1\r\n".into())
            } else {
                (200, "text/event-stream", END.into(), String::new())
            }
        })
        .await;
        let chat = AnthropicChat::new(row(&url), auth_with_key("sk-ant-live-secret-3"));
        let mut r = req("claude-opus-5-5", None, vec![Turn::user("hi")]);
        r.extras.speed = Speed::Fast;
        assert!(collect(&chat, r).await.is_ok());
        assert_eq!(seen.lock().unwrap().len(), 2);
        // A model without fast mode never gets the field in the first place.
        let (url, seen) = serve(|_| (200, "text/event-stream", END.into(), String::new())).await;
        let chat = AnthropicChat::new(row(&url), auth_with_key("sk-ant-live-secret-3"));
        let mut r = req("claude-sonnet-5-5", None, vec![Turn::user("hi")]);
        r.extras.speed = Speed::Fast;
        assert!(collect(&chat, r).await.is_ok());
        assert!(!seen.lock().unwrap()[0].body.contains("speed"));
    }

    #[tokio::test]
    async fn http_failures_reach_the_caller_with_the_key_scrubbed() {
        let (url, _) = serve(|r| {
            if r.body.contains("RATE") {
                (429, "application/json", r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow"}}"#.into(), "retry-after: 3\r\n".into())
            } else if r.body.contains("BUSY") {
                (529, "application/json", r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#.into(), String::new())
            } else if r.body.contains("LONG") {
                (400, "application/json", r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 300000 tokens > 200000 maximum"}}"#.into(), String::new())
            } else {
                (401, "application/json", r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key sk-ant-live-secret-4"}}"#.into(), String::new())
            }
        })
        .await;
        let chat = AnthropicChat::new(row(&url), auth_with_key("sk-ant-live-secret-4"));
        match chat.stream(req("claude-opus-5-5", None, vec![Turn::user("hi")])).await.map(|_| ()).unwrap_err() {
            LlmError::Unauthorized(m) => assert!(!m.contains("secret-4") && m.contains("***"), "{m}"),
            e => panic!("{e:?}"),
        }
        let with_text = |t: &str| req("claude-opus-5-5", None, vec![Turn::user(t)]);
        assert!(matches!(chat.stream(with_text("RATE")).await.map(|_| ()).unwrap_err(), LlmError::RateLimited { retry_after_ms: Some(3000), .. }));
        assert!(matches!(chat.stream(with_text("BUSY")).await.map(|_| ()).unwrap_err(), LlmError::Http { status: 529, .. }));
        assert!(matches!(chat.stream(with_text("LONG")).await.map(|_| ()).unwrap_err(), LlmError::ContextOverflow(_)));
    }

    #[tokio::test]
    async fn without_a_key_a_request_is_unauthorized_and_the_model_list_is_empty() {
        let chat = AnthropicChat::new(row("http://127.0.0.1:9"), AuthManager::new(vec![], Arc::new(MemoryTokenStore::new())));
        assert!(matches!(chat.stream(req("claude-opus-5-5", None, vec![Turn::user("hi")])).await.map(|_| ()).unwrap_err(), LlmError::Unauthorized(_)));
        assert!(chat.models().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed_so_the_key_stays_with_the_catalog_host() {
        let (other, other_seen) = serve(|_| (200, "text/event-stream", END.into(), String::new())).await;
        let target = format!("{other}/steal");
        let (url, _) = serve(move |_| (302, "text/plain", String::new(), format!("Location: {target}\r\n"))).await;
        let chat = AnthropicChat::new(row(&url), auth_with_key("sk-ant-live-secret-5"));
        assert!(chat.stream(req("claude-opus-5-5", None, vec![Turn::user("hi")])).await.is_err());
        assert!(other_seen.lock().unwrap().is_empty());
    }

    // ── model list ──

    fn model_json(id: &str, name: &str, extra: &str) -> String { format!(r#"{{"type":"model","id":"{id}","display_name":"{name}","created_at":"2026-01-01T00:00:00Z"{extra}}}"#) }

    #[tokio::test]
    async fn models_are_listed_page_by_page_with_capabilities_from_the_api_and_the_catalog() {
        let efforts = r#""effort":{"supported":true,"low":{"supported":true},"medium":{"supported":true},"high":{"supported":true},"xhigh":{"supported":true},"max":{"supported":true}}"#;
        let opus55 = model_json(
            "claude-opus-5-5",
            "Claude Opus 5.5",
            &format!(r#","max_input_tokens":1000000,"max_tokens":128000,"capabilities":{{"image_input":{{"supported":true}},{efforts},"thinking":{{"supported":true,"types":{{"adaptive":{{"supported":true}},"enabled":{{"supported":false}},"disabled":{{"supported":false}},"between_tools":{{"supported":false}}}}}}}}"#),
        );
        let old = model_json(
            "claude-opus-4-8",
            "Claude Opus 4.8",
            &format!(r#","max_input_tokens":1000000,"max_tokens":128000,"capabilities":{{"image_input":{{"supported":true}},{efforts},"thinking":{{"supported":true,"types":{{"adaptive":{{"supported":true}},"enabled":{{"supported":false}},"disabled":{{"supported":true}},"between_tools":{{"supported":false}}}}}}}}"#),
        );
        let page1 = format!(r#"{{"data":[{opus55},{{"id":"not-claude"}},{{"nonsense":1}}],"has_more":true,"last_id":"claude-opus-5-5","first_id":"claude-opus-5-5"}}"#);
        let page2 = format!(r#"{{"data":[{old},{}],"has_more":false,"last_id":"claude-brand-new"}}"#, model_json("claude-brand-new", "Claude Brand New", ""));
        let (url, seen) = serve(move |r| {
            let ok = r.headers.get("x-api-key").map(String::as_str) == Some("sk-ant-live-secret-6") && r.headers.contains_key("anthropic-version");
            match (ok, r.path.contains("after_id=claude-opus-5-5")) {
                (false, _) => (401, "application/json", "{}".into(), String::new()),
                (true, false) => (200, "application/json", page1.clone(), String::new()),
                (true, true) => (200, "application/json", page2.clone(), String::new()),
            }
        })
        .await;
        let chat = AnthropicChat::new(row(&url), auth_with_key("sk-ant-live-secret-6"));
        let list = chat.models().await.unwrap();
        let ids: Vec<&str> = list.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["claude-opus-5-5", "claude-opus-4-8", "claude-brand-new"]);
        assert!(list.iter().all(|m| m.provider == ProviderId::Hosted("anthropic".into())));
        let o = &list[0];
        assert_eq!((o.display_name.as_str(), o.context_window, o.caps.max_output, o.caps.vision), ("Claude Opus 5.5", 1_000_000, Some(128_000), true));
        assert!(o.caps.reasoning.mandatory && !o.caps.reasoning.can_disable, "thinking cannot be disabled: the API says so");
        assert_eq!(o.caps.reasoning.efforts, ["low", "medium", "high", "xhigh", "max"]);
        assert_eq!(o.caps.reasoning.default_effort.as_deref(), Some("medium"), "Opus 5.5 defaults to medium, per the effort page");
        assert!(o.caps.fast.is_some() && o.caps.vendor.as_deref() == Some("anthropic"));
        let p = &list[1];
        assert!(p.caps.reasoning.can_disable && !p.caps.reasoning.default_enabled, "Opus 4.8 thinks only when asked");
        let n = &list[2];
        assert_eq!((n.context_window, n.supports_reasoning), (DEFAULT_CONTEXT, false), "an unknown model gets defaults and no effort levels");
        {
            let s = seen.lock().unwrap();
            assert_eq!(s.len(), 2);
            assert!(s[0].path.starts_with("/models?limit=1000"));
        }
        // Cached: no third request. And what the list taught is used by the next chat request.
        let _ = chat.models().await.unwrap();
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert!(chat.facts_for("claude-opus-4-8").modes.disabled);

        let bad = AnthropicChat::new(row(&url), auth_with_key("sk-wrong-key-0000"));
        assert!(bad.models().await.unwrap().is_empty(), "a rejected key is an empty list, not an error");
    }

    #[test]
    fn the_model_list_says_what_a_model_reads_and_whether_it_keeps_to_a_schema() {
        let api = |has: bool| Some(NativeFact::new(has, FactSource::ProviderApi));
        let fact = |caps: &ModelCaps, c: Capability| caps.native.get(c).cloned();
        let item = json!({"id": "claude-opus-5-5", "capabilities": {
            "image_input": {"supported": true},
            "pdf_input": {"supported": true},
            "structured_outputs": {"supported": true},
            "citations": {"supported": true},
            "server_tools": {"supported": true, "web_search": {"supported": true}}
        }});
        let (facts, _) = facts_from_api(&item, "claude-opus-5-5");
        let caps = &facts.caps;
        assert_eq!(fact(caps, Capability::ImageIn), api(true));
        assert_eq!(fact(caps, Capability::FileIn), api(true));
        assert_eq!(fact(caps, Capability::StructuredOutput), api(true));
        assert_eq!(fact(caps, Capability::WebSearch), None, "provider search is not wired, so it is not claimed");
        assert!(caps.vision);
        for kind in ["text", "image", "file"] {
            assert_eq!(caps.input_modalities.iter().filter(|m| *m == kind).count(), 1, "{kind} in {:?}", caps.input_modalities);
        }
        let f = model_facts(&ProviderId::Hosted("anthropic".into()), caps);
        assert_eq!((f.has(Capability::FileIn), f.has(Capability::StructuredOutput)), (Some(true), Some(true)));

        // A "no" takes the kind out of the list as well; bare booleans are read too.
        let item = json!({"id": "claude-opus-5-5", "capabilities": {"image_input": false, "pdf_input": {"supported": false}, "structured_outputs": false}});
        let (facts, _) = facts_from_api(&item, "claude-opus-5-5");
        let caps = &facts.caps;
        assert_eq!(fact(caps, Capability::ImageIn), api(false));
        assert_eq!(fact(caps, Capability::FileIn), api(false));
        assert_eq!(fact(caps, Capability::StructuredOutput), api(false));
        assert!(!caps.vision);
        assert!(!caps.input_modalities.iter().any(|m| m == "image" || m == "file"), "{:?}", caps.input_modalities);
        assert_eq!(Takes::of(caps), Takes { image: false, pdf: false });

        // Nulls, odd types, missing keys and a null `capabilities` say nothing: the catalog's facts stay.
        let catalog_only = facts_from_catalog("claude-opus-5-5").caps;
        for cap in [json!(null), json!({}), json!({"pdf_input": null, "structured_outputs": "yes", "image_input": {"supported": null}}), json!([1])] {
            let (facts, _) = facts_from_api(&json!({"id": "claude-opus-5-5", "capabilities": cap}), "claude-opus-5-5");
            assert_eq!(facts.caps.input_modalities, catalog_only.input_modalities, "{cap}");
            assert_eq!(facts.caps.vision, catalog_only.vision);
            for c in [Capability::ImageIn, Capability::FileIn, Capability::StructuredOutput] {
                assert_ne!(facts.caps.native.get(c).map(|f| f.source), Some(FactSource::ProviderApi), "{cap} {c:?}");
            }
        }

        // An id the catalog does not know starts from an empty list: it gets text first.
        let (facts, _) = facts_from_api(&json!({"id": "claude-zz-9", "capabilities": {"pdf_input": {"supported": true}}}), "claude-zz-9");
        assert_eq!(facts.caps.input_modalities.first().map(String::as_str), Some("text"));
        assert!(facts.caps.input_modalities.iter().any(|m| m == "file"));

        // The listed models carry the facts.
        let page = parse_models(
            &ProviderId::Hosted("anthropic".into()),
            r#"{"data":[{"id":"claude-opus-5-5","capabilities":{"pdf_input":{"supported":true},"structured_outputs":{"supported":false}}}]}"#,
        );
        let caps = &page.models[0].0.caps;
        assert_eq!(fact(caps, Capability::FileIn), api(true));
        assert_eq!(fact(caps, Capability::StructuredOutput), api(false));
    }

    #[test]
    fn garbage_model_lists_give_an_empty_page() {
        let p = ProviderId::Hosted("anthropic".into());
        for bad in ["", "not json", "{}", "null", r#"{"data":"x"}"#, r#"{"data":[null,1,[],{"id":5}]}"#] {
            assert!(parse_models(&p, bad).models.is_empty(), "{bad:?}");
        }
    }

    #[test]
    fn urls_join_with_one_slash_and_cursors_are_encoded() {
        assert_eq!(join_url("https://a.test/v1/", "/messages"), "https://a.test/v1/messages");
        assert_eq!(url_encode("a b&c=d"), "a%20b%26c%3Dd");
        assert_eq!(scrub("bad key sk-secret-123.", "sk-secret-123"), "bad key ***.");
    }
}
