//! A provider of the catalog reached with its own key (docs/specs/providers.md §3.3). **Owner: package P2
//! (`hosted-backend`).**
//!
//! One backend type serves every row with a `direct` API of style `open_ai_chat`: base URL, auth header, model list
//! path and reasoning dialect come from the row. Chat bodies are built by [`crate::compat::build_request_body`] and
//! then given the dialect's reasoning fields; input images, PDFs and audio come out of it as content parts. The model
//! list is the provider's own `/models` (cached for a few minutes), with capabilities matched against the OpenRouter
//! catalog.

use crate::catalog::{Catalog, CatalogModel};
use crate::compat::{ChatCompletionsMapper, build_request_body};
use crate::errors;
use crate::sse::{STREAM_IDLE_TIMEOUT, event_stream};
use futures::StreamExt;
use futures::stream::BoxStream;
use mlc_auth::AuthManager;
use mlc_llm::{Backend, ChatBackend, ChatEvent, ChatRequest, LlmError, LlmResult};
use mlc_protocol::providers::{ApiStyle, AuthStyle, DirectApi, ProviderEntry, ReasoningDialect};
use mlc_protocol::{ModelCaps, ModelInfo, ProviderId, ReasoningCaps};
use serde_json::{Value, json};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a provider's model list is reused.
const MODELS_TTL: Duration = Duration::from_secs(300);
/// Window assumed when neither the provider nor the catalog knows it.
const DEFAULT_CONTEXT: u32 = 128_000;
/// An error body is read up to this many bytes (it is shown, truncated, to the user).
pub(crate) const ERROR_BODY_CAP: usize = 64 * 1024;
/// A model list is read up to this many bytes.
pub(crate) const MODELS_BODY_CAP: usize = 8 * 1024 * 1024;
/// More models than this in one answer are ignored.
const MAX_MODELS: usize = 2000;

pub struct HostedChat {
    entry: &'static ProviderEntry,
    auth: AuthManager,
    http: reqwest::Client,
    idle_timeout: Duration,
    models: Mutex<Option<(Instant, Vec<ModelInfo>)>>,
}

impl HostedChat {
    pub fn new(entry: &'static ProviderEntry, auth: AuthManager) -> Self {
        // A key must not follow a redirect to another host: the catalog's base URL is the only place it goes.
        let http = reqwest::Client::builder()
            .read_timeout(crate::SILENCE_LIMIT)
            .connect_timeout(Duration::from_secs(20))
            .user_agent(concat!("malachite/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self { entry, auth, http, idle_timeout: STREAM_IDLE_TIMEOUT, models: Mutex::new(None) }
    }

    fn id(&self) -> ProviderId { ProviderId::from_slug(&self.entry.slug) }

    fn direct(&self) -> LlmResult<&'static DirectApi> {
        let entry: &'static ProviderEntry = self.entry;
        let direct = entry.direct.as_ref().ok_or_else(|| LlmError::Other(format!("{} has no API of its own that Malachite can call", entry.name)))?;
        if direct.api != ApiStyle::OpenAiChat {
            return Err(LlmError::Other(format!("{} does not speak the OpenAI chat format", entry.name)));
        }
        Ok(direct)
    }

    fn request(&self, method: reqwest::Method, url: &str, direct: &DirectApi, token: &str) -> reqwest::RequestBuilder {
        let mut rb = self.http.request(method, url);
        rb = match &direct.auth {
            AuthStyle::Bearer => rb.bearer_auth(token),
            AuthStyle::Header { name } => rb.header(name.as_str(), token),
        };
        for (k, v) in &direct.headers {
            rb = rb.header(k.as_str(), v.as_str());
        }
        rb
    }

    async fn fetch_models(&self) -> LlmResult<Vec<ModelInfo>> {
        let direct = self.direct()?;
        let Some(path) = direct.models_path.as_deref() else { return Ok(Vec::new()) };
        let cred = self.auth.credential_slot(&self.id(), None).await.map_err(errors::from_auth)?;
        let url = join_url(&direct.base_url, path);
        let resp = self
            .request(reqwest::Method::GET, &url, direct, &cred.token)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| LlmError::Transport(scrub(&e.to_string(), &cred.token)))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(LlmError::Http { status: status.as_u16(), body: String::new() });
        }
        let text = read_capped(resp, MODELS_BODY_CAP, &cred.token).await?;
        Ok(parse_models(self.entry, &text))
    }
}

/// The backend for a catalog row, or `None` when the row has no direct chat API Malachite can speak.
pub fn backend(auth: &AuthManager, entry: &'static ProviderEntry) -> Option<Backend> {
    let direct = entry.direct.as_ref()?;
    match direct.api {
        ApiStyle::OpenAiChat => Some(Backend::Chat(std::sync::Arc::new(HostedChat::new(entry, auth.clone())))),
        ApiStyle::AnthropicMessages => crate::anthropic::backend(auth, entry),
        ApiStyle::GeminiGenerateContent => crate::gemini::backend(auth, entry),
    }
}

#[async_trait::async_trait]
impl ChatBackend for HostedChat {
    fn provider(&self) -> ProviderId { self.id() }

    async fn models(&self) -> LlmResult<Vec<ModelInfo>> {
        if let Some((at, list)) = self.models.lock().unwrap_or_else(|p| p.into_inner()).as_ref()
            && at.elapsed() < MODELS_TTL
        {
            return Ok(list.clone());
        }
        match self.fetch_models().await {
            Ok(list) if !list.is_empty() => {
                *self.models.lock().unwrap_or_else(|p| p.into_inner()) = Some((Instant::now(), list.clone()));
                Ok(list)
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
        let current = crate::catalog::current();
        let caps = match_model(&current, &self.entry.vendor_ids, &req.model).map(reasoning_caps).unwrap_or_default();
        let body = build_body(self.entry, direct, &req, &caps);
        let url = join_url(&direct.base_url, direct.chat_path.as_deref().unwrap_or("/chat/completions"));
        let resp = self
            .request(reqwest::Method::POST, &url, direct, &cred.token)
            .header("Accept", "text/event-stream")
            .json(&body)
            .send()
            .await
            .map_err(|e| LlmError::Transport(scrub(&e.to_string(), &cred.token)))?;
        let status = resp.status();
        if !status.is_success() {
            let retry = resp.headers().get("retry-after").and_then(|h| h.to_str().ok()).map(str::to_string);
            let text = read_capped(resp, ERROR_BODY_CAP, &cred.token).await.unwrap_or_default();
            return Err(errors::from_http(status.as_u16(), retry.as_deref(), &text));
        }
        Ok(event_stream(resp.bytes_stream(), ChatCompletionsMapper::new(), self.idle_timeout))
    }
}

// ───────────────────────────────── request ─────────────────────────────────

/// `base` and `path` joined with exactly one slash.
fn join_url(base: &str, path: &str) -> String { format!("{}/{}", base.trim_end_matches('/'), path.trim_start_matches('/')) }

/// Removes a secret from text that may be shown or logged (a provider can echo the key it rejected).
pub(crate) fn scrub(text: &str, secret: &str) -> String {
    if secret.len() < 4 {
        return text.to_string();
    }
    text.replace(secret, "***")
}

pub(crate) async fn read_capped(resp: reqwest::Response, cap: usize, secret: &str) -> LlmResult<String> {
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

/// The chat/completions body for this row: the common body plus the dialect's reasoning fields.
fn build_body(entry: &ProviderEntry, direct: &DirectApi, req: &ChatRequest, caps: &ReasoningCaps) -> Value {
    let mut body = build_request_body(req, false);
    // OpenAI's own API refuses `max_tokens` on its reasoning models; `max_completion_tokens` is accepted everywhere there.
    if entry.slug == "openai"
        && let Some(obj) = body.as_object_mut()
        && let Some(n) = obj.remove("max_tokens")
    {
        obj.insert("max_completion_tokens".into(), n);
    }
    apply_reasoning(&mut body, direct.dialect, caps, req.reasoning_effort.as_deref(), req.max_output_tokens);
    body
}

/// Thinking tokens that go with an effort level for providers that take a budget.
fn budget_for(effort: &str) -> u32 {
    match effort {
        "minimal" => 1024,
        "low" => 2048,
        "medium" => 8192,
        "high" => 16_384,
        "xhigh" => 24_576,
        "max" => 32_768,
        _ => 8192,
    }
}

/// Nothing is sent when the request does not ask for anything (the model's own default applies), when the model
/// cannot reason, or when the dialect is not one this backend speaks.
fn apply_reasoning(body: &mut Value, dialect: ReasoningDialect, caps: &ReasoningCaps, requested: Option<&str>, max_output: Option<u32>) {
    let requested = requested.map(str::trim).filter(|r| !r.is_empty());
    if !caps.supported || requested.is_none() {
        return;
    }
    let r = caps.resolve(requested);
    match dialect {
        ReasoningDialect::OpenAiEffort => {
            if r.enabled {
                if let Some(e) = r.effort {
                    body["reasoning_effort"] = json!(e);
                }
            } else if caps.can_disable {
                body["reasoning_effort"] = json!("none");
            }
        }
        ReasoningDialect::ThinkingObject => {
            body["thinking"] = json!({"type": if r.enabled { "enabled" } else { "disabled" }});
        }
        ReasoningDialect::EnableThinking => {
            body["enable_thinking"] = json!(r.enabled);
            if r.enabled
                && caps.budget_tokens
                && let Some(e) = &r.effort
            {
                let mut budget = budget_for(e);
                if let Some(m) = max_output {
                    // The budget is part of the output allowance: leave room for the answer.
                    budget = budget.min((m / 2).max(1));
                }
                body["thinking_budget"] = json!(budget);
            }
        }
        // OpenRouter's object, the Messages API's and Gemini's thinking fields belong to their own backends.
        ReasoningDialect::None | ReasoningDialect::OpenRouter | ReasoningDialect::AnthropicThinking | ReasoningDialect::GeminiThinking => {}
    }
}

// ───────────────────────────────── catalog matching ─────────────────────────────────

fn reasoning_caps(m: &CatalogModel) -> ReasoningCaps { m.caps().reasoning }

/// Lowercase alphanumeric groups of `s`.
fn tokens(s: &str) -> Vec<String> { s.to_lowercase().split(|c: char| !c.is_ascii_alphanumeric()).filter(|t| !t.is_empty()).map(str::to_string).collect() }

fn all_digits(t: &str) -> bool { !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) }

/// Is a four-digit token a release date (`0613` as month-day, `2507` as year-month)?
fn short_date(t: &str) -> bool {
    if t.len() != 4 || !all_digits(t) {
        return false;
    }
    let (a, b) = (t.get(..2).and_then(|x| x.parse::<u32>().ok()).unwrap_or(99), t.get(2..).and_then(|x| x.parse::<u32>().ok()).unwrap_or(99));
    ((1..=12).contains(&a) && (1..=31).contains(&b)) || ((23..=30).contains(&a) && (1..=12).contains(&b))
}

/// The model's name without vendor prefix, variant suffix (`:free`) and separators.
fn name_key(id: &str) -> Vec<String> {
    let name = id.rsplit('/').next().unwrap_or(id);
    tokens(name.split(':').next().unwrap_or(name))
}

/// [`name_key`] without a trailing release date or `latest`.
fn undated(mut t: Vec<String>) -> Vec<String> {
    if t.last().map(String::as_str) == Some("latest") {
        t.pop();
    }
    let n = t.len();
    let ymd = n >= 4 && t.get(n - 3..).is_some_and(|d| d.iter().all(|x| all_digits(x)) && d.iter().map(String::len).eq([4, 2, 2]));
    if ymd {
        t.truncate(n - 3);
    } else if n >= 2 && t.last().is_some_and(|l| (l.len() == 8 && all_digits(l)) || short_date(l)) {
        t.pop();
    }
    t
}

/// The OpenRouter catalog row that describes a provider's own model id: same vendor if the id names one, else one
/// of the provider's vendors, else any; the plain id over a variant (`:batch`). `None` when nothing matches.
fn match_model<'a>(catalog: &'a Catalog, vendor_ids: &[String], id: &str) -> Option<&'a CatalogModel> {
    let id = id.trim();
    let id = id.strip_prefix("models/").unwrap_or(id);
    let hint = id.split_once('/').map(|(v, _)| v.trim_start_matches('~').to_lowercase());
    let exact = name_key(id);
    if exact.is_empty() {
        return None;
    }
    let loose = undated(exact.clone());
    let score = |m: &CatalogModel| -> u32 {
        let vendor = m.vendor.to_lowercase();
        let v = if hint.as_deref() == Some(vendor.as_str()) {
            0
        } else if vendor_ids.iter().any(|x| x.eq_ignore_ascii_case(&vendor)) {
            1
        } else {
            2
        };
        v + if m.id.contains(':') { 10 } else { 0 }
    };
    for dated in [true, false] {
        let best = catalog
            .models
            .iter()
            .filter(|m| {
                let k = name_key(&m.id);
                if dated { k == exact } else { undated(k) == loose }
            })
            .min_by_key(|m| score(m));
        if best.is_some() {
            return best;
        }
    }
    None
}

// ───────────────────────────────── model list ─────────────────────────────────

fn u32_field(m: &Value, keys: &[&str]) -> Option<u32> {
    keys.iter().find_map(|k| m.get(*k).and_then(Value::as_u64)).filter(|n| *n > 0).map(|n| u32::try_from(n).unwrap_or(u32::MAX))
}

/// Ids that are plainly not chat models (a provider's list mixes in embeddings, speech and rerankers).
fn is_chat_id(id: &str) -> bool {
    let l = id.to_ascii_lowercase();
    !["embed", "whisper", "tts", "rerank", "moderation", "transcri", "dall-e", "text-to-speech"].iter().any(|bad| l.contains(bad))
}

/// `ModelInfo`s of a provider's own model list. Accepts the shapes in use: `{"data": [...]}`, `{"models": [...]}`
/// and a bare array; an entry names itself by `id` (or `name`, as Gemini does). Anything unparsable gives an empty list.
fn parse_models(entry: &ProviderEntry, text: &str) -> Vec<ModelInfo> {
    let Ok(v) = serde_json::from_str::<Value>(text) else { return Vec::new() };
    let items = v.get("data").and_then(Value::as_array).or_else(|| v.get("models").and_then(Value::as_array)).or_else(|| v.as_array());
    let Some(items) = items else { return Vec::new() };
    let provider = ProviderId::from_slug(&entry.slug);
    let catalog = crate::catalog::current();
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for m in items.iter().take(MAX_MODELS * 2) {
        let Some(raw) = m.get("id").and_then(Value::as_str).or_else(|| m.get("name").and_then(Value::as_str)) else { continue };
        let id = raw.strip_prefix("models/").unwrap_or(raw).trim();
        if id.is_empty() || id.len() > 256 || !is_chat_id(id) || !seen.insert(id.to_string()) {
            continue;
        }
        // Together and others tag each entry with a type; only chat-like ones can drive an agent.
        if let Some(t) = m.get("type").and_then(Value::as_str)
            && !matches!(t.to_ascii_lowercase().as_str(), "chat" | "language" | "code" | "text" | "llm" | "model")
        {
            continue;
        }
        let matched = match_model(&catalog, &entry.vendor_ids, id);
        let mut caps: ModelCaps = matched.map(CatalogModel::caps).unwrap_or_default();
        if caps.vendor.is_none() {
            caps.vendor = id.split_once('/').map(|(v, _)| v.to_lowercase()).or_else(|| entry.vendor_ids.first().cloned());
        }
        let price_in = caps.price.as_ref().and_then(|p| p.input);
        caps.intelligence = crate::intelligence::of(matched.map(|c| c.id.as_str()).unwrap_or(id), price_in, caps.open_weight);
        let context_window = u32_field(m, &["context_length", "context_window", "max_context_length", "max_model_len", "inputTokenLimit", "input_token_limit", "context_size"])
            .or_else(|| matched.map(|c| c.context).filter(|c| *c > 0))
            .unwrap_or(DEFAULT_CONTEXT);
        let display_name = m.get("display_name").or_else(|| m.get("displayName")).and_then(Value::as_str).filter(|n| !n.trim().is_empty()).unwrap_or(id).to_string();
        out.push(ModelInfo { provider: provider.clone(), id: id.to_string(), display_name, context_window, supports_reasoning: caps.reasoning.supported, caps });
        if out.len() >= MAX_MODELS {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_auth::MemoryTokenStore;
    use mlc_llm::{StopReason, Turn};
    use mlc_protocol::providers::ProviderKind;
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    fn caps(efforts: &[&str], mandatory: bool, budget: bool) -> ReasoningCaps {
        let e: Vec<String> = efforts.iter().map(|s| s.to_string()).collect();
        ReasoningCaps::from_levels(true, mandatory, None, &e, Some("medium"), budget)
    }

    fn row(slug: &str, base: &str, dialect: ReasoningDialect, auth: AuthStyle) -> &'static ProviderEntry {
        Box::leak(Box::new(ProviderEntry {
            slug: slug.into(),
            name: slug.into(),
            kind: ProviderKind::Chat,
            direct: Some(DirectApi {
                base_url: base.into(),
                api: ApiStyle::OpenAiChat,
                auth,
                models_path: Some("/models".into()),
                chat_path: None,
                dialect,
                headers: vec![("x-fixed".into(), "yes".into())],
                docs_url: None,
                notes: None,
            }),
            ..Default::default()
        }))
    }

    fn chat_req(model: &str, effort: Option<&str>) -> ChatRequest {
        ChatRequest {
            model: model.into(),
            system: "sys".into(),
            turns: vec![Turn::user("hi")],
            tools: vec![],
            reasoning_effort: effort.map(str::to_string),
            max_output_tokens: None,
            session_key: None,
            extras: Default::default(),
        }
    }

    fn body(dialect: ReasoningDialect, c: &ReasoningCaps, effort: Option<&str>, max_out: Option<u32>) -> Value {
        let e = row("acme", "https://api.acme.test/v1", dialect, AuthStyle::Bearer);
        let mut r = chat_req("m", effort);
        r.max_output_tokens = max_out;
        build_body(e, e.direct.as_ref().unwrap(), &r, c)
    }

    // ── golden bodies ──

    #[test]
    fn openai_effort_sends_the_resolved_level_and_none_only_when_the_model_can_be_switched_off() {
        let c = caps(&["low", "medium", "high", "none"], false, false);
        assert_eq!(body(ReasoningDialect::OpenAiEffort, &c, Some("high"), None)["reasoning_effort"], "high");
        assert_eq!(body(ReasoningDialect::OpenAiEffort, &c, Some("xhigh"), None)["reasoning_effort"], "high", "nearest level the model has");
        assert_eq!(body(ReasoningDialect::OpenAiEffort, &c, Some("none"), None)["reasoning_effort"], "none");
        assert!(body(ReasoningDialect::OpenAiEffort, &c, None, None).get("reasoning_effort").is_none(), "no request, the model's default");

        let mandatory = caps(&["low", "high"], true, false);
        assert!(body(ReasoningDialect::OpenAiEffort, &mandatory, Some("none"), None).get("reasoning_effort").is_none(), "cannot be switched off: nothing sent");
    }

    #[test]
    fn thinking_object_is_enabled_or_disabled() {
        let c = ReasoningCaps::from_levels(true, false, Some(true), &[], None, false);
        assert_eq!(body(ReasoningDialect::ThinkingObject, &c, Some("on"), None)["thinking"], json!({"type": "enabled"}));
        assert_eq!(body(ReasoningDialect::ThinkingObject, &c, Some("none"), None)["thinking"], json!({"type": "disabled"}));
        assert!(body(ReasoningDialect::ThinkingObject, &c, None, None).get("thinking").is_none());
    }

    #[test]
    fn enable_thinking_carries_a_budget_only_when_the_model_takes_one() {
        let with_budget = caps(&["low", "medium", "high"], false, true);
        let b = body(ReasoningDialect::EnableThinking, &with_budget, Some("low"), None);
        assert_eq!((b["enable_thinking"].clone(), b["thinking_budget"].clone()), (json!(true), json!(2048)));
        let b = body(ReasoningDialect::EnableThinking, &with_budget, Some("high"), Some(8000));
        assert_eq!(b["thinking_budget"], 4000, "half of the output allowance at most");
        let off = body(ReasoningDialect::EnableThinking, &with_budget, Some("none"), None);
        assert_eq!(off["enable_thinking"], false);
        assert!(off.get("thinking_budget").is_none());

        let no_budget = caps(&["low", "high"], false, false);
        let b = body(ReasoningDialect::EnableThinking, &no_budget, Some("high"), None);
        assert_eq!(b["enable_thinking"], true);
        assert!(b.get("thinking_budget").is_none());
    }

    #[test]
    fn a_model_that_cannot_reason_and_the_foreign_dialects_get_no_reasoning_field() {
        let none = ReasoningCaps::none();
        let can = caps(&["low", "high"], false, true);
        for d in [ReasoningDialect::OpenAiEffort, ReasoningDialect::ThinkingObject, ReasoningDialect::EnableThinking] {
            let b = body(d, &none, Some("high"), None);
            for k in ["reasoning_effort", "thinking", "enable_thinking", "thinking_budget"] {
                assert!(b.get(k).is_none(), "{d:?} sent {k} to a model that cannot reason");
            }
        }
        for d in [ReasoningDialect::None, ReasoningDialect::OpenRouter, ReasoningDialect::AnthropicThinking] {
            let b = body(d, &can, Some("high"), None);
            assert!(b.get("reasoning_effort").is_none() && b.get("thinking").is_none() && b.get("reasoning").is_none());
        }
    }

    #[test]
    fn openai_itself_gets_max_completion_tokens() {
        let openai = row("openai", "https://api.openai.com/v1", ReasoningDialect::OpenAiEffort, AuthStyle::Bearer);
        let mut r = chat_req("gpt-x", None);
        r.max_output_tokens = Some(500);
        let b = build_body(openai, openai.direct.as_ref().unwrap(), &r, &ReasoningCaps::none());
        assert_eq!(b["max_completion_tokens"], 500);
        assert!(b.get("max_tokens").is_none());
        let other = body(ReasoningDialect::None, &ReasoningCaps::none(), None, Some(500));
        assert_eq!(other["max_tokens"], 500);
    }

    // ── input media (docs/specs/capabilities.md §5) ──

    fn png_in() -> mlc_llm::MediaInput { mlc_llm::MediaInput::new("image/png", "shot.png", vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, b'I', b'H', b'D', b'R', 0, 0, 0, 2, 0, 0, 0, 2]) }

    fn pdf_in() -> mlc_llm::MediaInput { mlc_llm::MediaInput::new("application/pdf", "brief.pdf", b"%PDF-1.4\n1 0 obj\n".to_vec()) }

    fn wav_in() -> mlc_llm::MediaInput { mlc_llm::MediaInput::new("audio/wav", "memo.wav", b"RIFF\x24\0\0\0WAVEfmt \x10\0\0\0".to_vec()) }

    #[test]
    fn a_row_sends_images_pdfs_and_audio_as_parts_beside_its_own_fields() {
        let openai = row("openai", "https://api.openai.com/v1", ReasoningDialect::OpenAiEffort, AuthStyle::Bearer);
        let mut r = chat_req("gpt-x", Some("high"));
        r.turns = vec![Turn::user_with_media("What do these say?", vec![png_in(), pdf_in(), wav_in()])];
        r.max_output_tokens = Some(900);
        let b = build_body(openai, openai.direct.as_ref().unwrap(), &r, &caps(&["low", "high"], false, false));
        let content = &b["messages"][1]["content"];
        let kinds: Vec<&str> = content.as_array().unwrap().iter().map(|p| p["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["text", "image_url", "file", "input_audio"]);
        assert_eq!(content[2]["file"]["filename"], "brief.pdf");
        assert_eq!(content[3]["input_audio"]["format"], "wav");
        // The row's own fields are untouched by the media.
        assert_eq!((b["reasoning_effort"].clone(), b["max_completion_tokens"].clone()), (json!("high"), json!(900)));
        assert!(b.get("plugins").is_none(), "the file-parser plugin is OpenRouter's, never a direct provider's");
        // The same request without media is the plain body it always was.
        let mut plain = r.clone();
        plain.turns = vec![Turn::user("What do these say?")];
        let p = build_body(openai, openai.direct.as_ref().unwrap(), &plain, &caps(&["low", "high"], false, false));
        assert_eq!(p["messages"][1]["content"], "What do these say?");
    }

    #[tokio::test]
    async fn media_reach_the_provider_in_the_request_body() {
        let (url, seen) = serve(|_| (200, "text/event-stream", SSE.to_string(), String::new())).await;
        let chat = HostedChat::new(row("acme", &url, ReasoningDialect::None, AuthStyle::Bearer), auth_with_key("acme", "sk-live-secret-6"));
        let mut r = chat_req("m", None);
        r.turns = vec![Turn::user_with_media("look", vec![png_in()])];
        let evs: Vec<ChatEvent> = chat.stream(r).await.unwrap().map(|e| e.unwrap()).collect().await;
        assert!(matches!(evs.last(), Some(ChatEvent::Done { .. })));
        let sent: Value = serde_json::from_str(&seen.lock().unwrap()[0].body).unwrap();
        assert_eq!(sent["messages"][1]["content"][0], json!({"type": "text", "text": "look"}));
        assert!(sent["messages"][1]["content"][1]["image_url"]["url"].as_str().unwrap().starts_with("data:image/png;base64,iVBORw0KGgo"));
    }

    #[test]
    fn urls_join_with_one_slash() {
        assert_eq!(join_url("https://a.test/v1", "/chat/completions"), "https://a.test/v1/chat/completions");
        assert_eq!(join_url("https://a.test/v1/", "models"), "https://a.test/v1/models");
        assert_eq!(join_url("https://a.test", "//x"), "https://a.test/x");
    }

    #[test]
    fn a_key_is_removed_from_text_that_echoes_it() {
        assert_eq!(scrub("Incorrect API key provided: sk-secret-123.", "sk-secret-123"), "Incorrect API key provided: ***.");
        assert_eq!(scrub("abc", ""), "abc");
    }

    // ── catalog matching ──

    fn cat(rows: &[(&str, &str)]) -> Catalog {
        Catalog {
            snapshot_ms: 0,
            models: rows.iter().map(|(id, vendor)| CatalogModel { id: id.to_string(), name: id.to_string(), vendor: vendor.to_string(), context: 1000, ..Default::default() }).collect(),
        }
    }

    #[test]
    fn a_provider_id_is_matched_by_vendor_and_a_normalized_name() {
        let c = cat(&[
            ("openai/gpt-4.1:batch", "openai"),
            ("openai/gpt-4.1", "openai"),
            ("anthropic/claude-3.5-sonnet", "anthropic"),
            ("meta-llama/llama-3.3-70b-instruct", "meta-llama"),
            ("moonshotai/kimi-k2", "moonshotai"),
            ("acme/gpt-4.1", "acme"),
        ]);
        let m = |id: &str, v: &[&str]| match_model(&c, &v.iter().map(|s| s.to_string()).collect::<Vec<_>>(), id).map(|m| m.id.clone());
        assert_eq!(m("gpt-4.1", &["openai"]).as_deref(), Some("openai/gpt-4.1"), "the plain id beats the variant, the provider's vendor beats another");
        assert_eq!(m("gpt-4-1-2025-04-14", &["openai"]).as_deref(), Some("openai/gpt-4.1"), "separators and a trailing date do not matter");
        assert_eq!(m("claude-3-5-sonnet-20241022", &[]).as_deref(), Some("anthropic/claude-3.5-sonnet"));
        assert_eq!(m("meta-llama/Llama-3.3-70B-Instruct", &[]).as_deref(), Some("meta-llama/llama-3.3-70b-instruct"));
        assert_eq!(m("models/kimi-k2-0905", &["moonshotai"]).as_deref(), Some("moonshotai/kimi-k2"));
        assert_eq!(m("acme/gpt-4.1", &[]).as_deref(), Some("acme/gpt-4.1"), "a vendor in the id wins");
        assert_eq!(m("nothing-like-it", &[]), None);
        assert_eq!(m("", &[]), None);
    }

    // ── model list ──

    fn acme() -> &'static ProviderEntry { row("acme", "https://api.acme.test/v1", ReasoningDialect::OpenAiEffort, AuthStyle::Bearer) }

    #[test]
    fn a_model_list_without_a_context_field_falls_back_to_the_catalog_then_the_default() {
        let text = r#"{"object":"list","data":[
            {"id":"gpt-4.1","object":"model"},
            {"id":"home-grown-7b","object":"model"},
            {"id":"home-grown-7b"},
            {"id":"text-embedding-3-small"},
            {"id":"big","context_length":65536},
            {"id":"img","type":"image"},
            {"object":"model"},
            "junk"]}"#;
        let list = parse_models(acme(), text);
        let ids: Vec<&str> = list.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["gpt-4.1", "home-grown-7b", "big"], "no duplicates, no embeddings, no image models, no nameless rows");
        let ctx = |id: &str| list.iter().find(|m| m.id == id).map(|m| m.context_window);
        assert_eq!(ctx("big"), Some(65_536), "the provider's answer wins");
        assert_eq!(ctx("home-grown-7b"), Some(DEFAULT_CONTEXT));
        let known = Catalog::embedded().models.iter().find(|m| m.id == "openai/gpt-4.1").map(|m| m.context);
        if let Some(known) = known {
            assert_eq!(ctx("gpt-4.1"), Some(known), "from the matched catalog row");
        }
        let unknown = list.iter().find(|m| m.id == "home-grown-7b").unwrap();
        assert!(unknown.caps.reasoning.efforts.is_empty() && !unknown.supports_reasoning, "an unmatched model has no effort levels");
        assert!(list.iter().all(|m| m.provider == ProviderId::Hosted("acme".into())));
    }

    #[test]
    fn other_list_shapes_parse_and_garbage_gives_an_empty_list() {
        let gemini = parse_models(acme(), r#"{"models":[{"name":"models/gemini-x","displayName":"Gemini X","inputTokenLimit":1048576}]}"#);
        assert_eq!((gemini[0].id.as_str(), gemini[0].display_name.as_str(), gemini[0].context_window), ("gemini-x", "Gemini X", 1_048_576));
        let bare = parse_models(acme(), r#"[{"id":"a","type":"chat"},{"id":"b","type":"embedding"}]"#);
        assert_eq!(bare.len(), 1);
        for bad in ["", "not json", "{}", "null", r#"{"data":"x"}"#, r#"{"data":[null,1,[],{"id":5}]}"#] {
            assert!(parse_models(acme(), bad).is_empty(), "{bad:?}");
        }
    }

    // ── a fake server ──

    #[derive(Clone, Debug)]
    struct Seen {
        method: String,
        path: String,
        headers: HashMap<String, String>,
        body: String,
    }

    /// (status, content-type, body, extra header lines)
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

    fn auth_with_key(slug: &str, key: &str) -> AuthManager {
        let a = AuthManager::new(vec![], Arc::new(MemoryTokenStore::new()));
        a.set_api_key(&ProviderId::from_slug(slug), key).unwrap();
        a
    }

    const SSE: &str = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"hmm \"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning\":\"ok\"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hel\"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo\",\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"ls\",\"arguments\":\"{\\\"p\\\"\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\":1}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3}}\n\n",
        "data: [DONE]\n\n",
    );

    #[tokio::test]
    async fn a_streaming_round_trip_with_bearer_auth_and_both_reasoning_fields() {
        let (url, seen) = serve(|r| if r.path.ends_with("/chat/completions") { (200, "text/event-stream", SSE.to_string(), String::new()) } else { (404, "text/plain", "no".into(), String::new()) }).await;
        let entry = row("acme", &format!("{url}/v1/"), ReasoningDialect::None, AuthStyle::Bearer);
        let chat = HostedChat::new(entry, auth_with_key("acme", "sk-live-secret-1"));
        assert_eq!(chat.provider(), ProviderId::Hosted("acme".into()));
        let evs: Vec<ChatEvent> = chat.stream(chat_req("m", None)).await.unwrap().map(|e| e.unwrap()).collect().await;
        assert_eq!(
            evs,
            vec![
                ChatEvent::ReasoningDelta { text: "hmm ".into() },
                ChatEvent::ReasoningDelta { text: "ok".into() },
                ChatEvent::TextDelta { text: "Hel".into() },
                ChatEvent::TextDelta { text: "lo".into() },
                ChatEvent::ToolCall { call_id: "c1".into(), name: "ls".into(), arguments: "{\"p\":1}".into() },
                ChatEvent::Usage(mlc_llm::Usage { input_tokens: 7, output_tokens: 3, cached_tokens: 0 }),
                ChatEvent::Done { stop: StopReason::ToolUse },
            ]
        );
        let s = seen.lock().unwrap();
        let r = &s[0];
        assert_eq!((r.method.as_str(), r.path.as_str()), ("POST", "/v1/chat/completions"));
        assert_eq!(r.headers.get("authorization").map(String::as_str), Some("Bearer sk-live-secret-1"));
        assert_eq!(r.headers.get("x-fixed").map(String::as_str), Some("yes"));
        let sent: Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!((sent["model"].clone(), sent["stream"].clone()), (json!("m"), json!(true)));
    }

    #[tokio::test]
    async fn a_named_header_carries_the_key_instead_of_bearer() {
        let (url, seen) = serve(|_| (200, "text/event-stream", "data: [DONE]\n\n".into(), String::new())).await;
        let entry = row("acme", &url, ReasoningDialect::None, AuthStyle::Header { name: "x-api-key".into() });
        let chat = HostedChat::new(entry, auth_with_key("acme", "sk-live-secret-2"));
        let _: Vec<_> = chat.stream(chat_req("m", None)).await.unwrap().collect().await;
        let s = seen.lock().unwrap();
        assert_eq!(s[0].headers.get("x-api-key").map(String::as_str), Some("sk-live-secret-2"));
        assert!(!s[0].headers.contains_key("authorization"));
    }

    #[tokio::test]
    async fn http_errors_map_and_an_echoed_key_never_reaches_the_error_text() {
        let (url, _) = serve(|r| {
            if r.body.contains("RATE") {
                (429, "application/json", r#"{"error":{"message":"slow down"}}"#.into(), "Retry-After: 3\r\n".into())
            } else if r.body.contains("LONG") {
                (400, "application/json", r#"{"error":{"code":"context_length_exceeded","message":"too long"}}"#.into(), String::new())
            } else {
                (401, "application/json", r#"{"error":{"message":"Incorrect API key provided: sk-live-secret-3"}}"#.into(), String::new())
            }
        })
        .await;
        let chat = HostedChat::new(row("acme", &url, ReasoningDialect::None, AuthStyle::Bearer), auth_with_key("acme", "sk-live-secret-3"));
        match chat.stream(chat_req("m", None)).await.map(|_| ()).unwrap_err() {
            LlmError::Unauthorized(m) => assert!(!m.contains("sk-live-secret-3") && m.contains("***"), "{m}"),
            e => panic!("{e:?}"),
        }
        let mut r = chat_req("m", None);
        r.system = "RATE".into();
        assert!(matches!(chat.stream(r).await.map(|_| ()).unwrap_err(), LlmError::RateLimited { retry_after_ms: Some(3000), .. }));
        let mut r = chat_req("m", None);
        r.system = "LONG".into();
        assert!(matches!(chat.stream(r).await.map(|_| ()).unwrap_err(), LlmError::ContextOverflow(_)));
    }

    #[tokio::test]
    async fn without_a_key_a_request_is_unauthorized_and_the_model_list_is_empty() {
        let entry = row("acme", "http://127.0.0.1:9", ReasoningDialect::None, AuthStyle::Bearer);
        let chat = HostedChat::new(entry, AuthManager::new(vec![], Arc::new(MemoryTokenStore::new())));
        assert!(matches!(chat.stream(chat_req("m", None)).await.map(|_| ()).unwrap_err(), LlmError::Unauthorized(_)));
        assert!(chat.models().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed_so_the_key_stays_with_the_catalog_host() {
        let (other, other_seen) = serve(|_| (200, "text/event-stream", "data: [DONE]\n\n".into(), String::new())).await;
        let target = format!("{other}/steal");
        let (url, _) = serve(move |_| (302, "text/plain", String::new(), format!("Location: {target}\r\n"))).await;
        let entry = row("acme", &url, ReasoningDialect::None, AuthStyle::Header { name: "x-api-key".into() });
        let chat = HostedChat::new(entry, auth_with_key("acme", "sk-live-secret-4"));
        assert!(chat.stream(chat_req("m", None)).await.is_err());
        assert!(other_seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn models_are_listed_with_the_key_and_cached_but_failures_are_not() {
        let (url, seen) = serve(|r| {
            if r.headers.get("authorization").map(String::as_str) == Some("Bearer sk-live-secret-5") {
                (200, "application/json", r#"{"data":[{"id":"home-grown-7b"}]}"#.into(), String::new())
            } else {
                (401, "application/json", "{}".into(), String::new())
            }
        })
        .await;
        let entry = row("acme", &url, ReasoningDialect::None, AuthStyle::Bearer);
        let chat = HostedChat::new(entry, auth_with_key("acme", "sk-live-secret-5"));
        for _ in 0..2 {
            let l = chat.models().await.unwrap();
            assert_eq!(l.len(), 1);
            assert_eq!(l[0].context_window, DEFAULT_CONTEXT);
        }
        assert_eq!(seen.lock().unwrap().len(), 1, "the second call is served from memory");

        let bad = HostedChat::new(entry, auth_with_key("acme", "sk-wrong-key-0000"));
        assert!(bad.models().await.unwrap().is_empty(), "a rejected key is an empty list, not an error");
        assert!(bad.models().await.unwrap().is_empty());
        assert_eq!(seen.lock().unwrap().len(), 3, "an empty answer is asked again");
    }
}
