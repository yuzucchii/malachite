//! Google's native Gemini API (`generateContent`) with an API key (docs/specs/providers.md §3.5, DECISIONS 221).
//!
//! One backend for the catalog rows whose `direct.api` is `gemini_generate_content`:
//!
//! * `google-vertex`: Vertex AI Express mode, `https://aiplatform.googleapis.com/v1/publishers/google`, a key that
//!   starts with `AQ.`. Listing models is refused to API keys there (401), so its model list is
//!   [`VERTEX_EXPRESS_MODELS`] (checked live) and any other id may still be typed.
//! * `google-ai-studio`: the Gemini API, `https://generativelanguage.googleapis.com/v1beta`, a key that starts with
//!   `AIza`; `GET /models` lists the models.
//!
//! `POST {base}/models/<model>:streamGenerateContent?alt=sse` with the key in `x-goog-api-key`. What this file does
//! with the wire format:
//!
//! * The system prompt is `systemInstruction`; turns are `contents` with roles `user` / `model`. Tool calls are
//!   `functionCall` parts of a model turn, results `functionResponse` parts (`{"output"|"error": text}`) of the next
//!   user turn; a call without a result gets an error result, a result without its call is dropped.
//! * Tools are `functionDeclarations` with `parametersJsonSchema` (plain JSON Schema). A model that makes images
//!   (output modalities include `image`) gets no tools and `responseModalities: ["TEXT","IMAGE"]`; tool calls of
//!   earlier turns are shown to it as text.
//! * Thought signatures (Gemini 3): the first `functionCall` of each step must carry the signature it came with, or
//!   the request is a 400. The chat loop keeps no reasoning, so [`SigStore`] remembers signatures per session (by
//!   call id, and by the text of a turn without calls) and puts them back. When one is missing (a restart, a turn of
//!   another model), the documented placeholder `skip_thought_signature_validator` goes in its place.
//! * Thoughts (`thought: true`, asked for with `includeThoughts`) are reasoning deltas. Reasoning effort is
//!   `thinkingConfig`: `thinkingLevel` on Gemini 3 and later, `thinkingBudget` on 2.5, per the model's caps.
//! * `inlineData` images in the answer become [`ChatEvent::Media`] through [`MediaCollector`] (decoded, sniffed,
//!   capped; the claimed mime type is never believed). Images inside thoughts (drafts) are skipped.
//! * Errors: 400 "API key not valid" and 401 are `Unauthorized`; 404 says the model id is not available to this key;
//!   429 is `RateLimited` with Google's `RetryInfo`; a project number in a message is masked.
//! * Input files (docs/specs/capabilities.md §5) are `inlineData` parts (`{"mimeType","data"}`, base64): images
//!   (PNG, JPEG, WebP, HEIC, HEIF), PDFs, audio (WAV, MP3, AIFF, AAC, OGG, FLAC, M4A, Opus, WebM) and plain text.
//!   GIF and anything else Gemini refuses is left out with a short note the model can read. Files a tool returned
//!   follow all the `functionResponse` parts of their turn ([`tool_file_parts`]). An image model gets its input
//!   images too (that is how it edits one).
//! * Models: `vision` and `input_modalities` always agree; a Gemini 2+ model the catalog does not know reads text,
//!   images, PDFs and audio, an image model text and images.
//! * `google-cloud` (a row whose `credentials` is `google_adc`): standard Vertex AI with the Google sign-in, a
//!   project and a location ([`vertex`], docs/specs/gemini.md §4). Only the URL, headers, model list and error
//!   sentences differ; everything above is shared.
//! * 429 before the first byte is retried up to 3 times within 45 s on every row ([`vertex::Retry`], G9).

use crate::catalog::CatalogModel;
use crate::errors;
use crate::hosted::scrub;
use crate::media_out::MediaCollector;
use crate::sse::{EventMapper, STREAM_IDLE_TIMEOUT, SseEvent, event_stream};
use futures::StreamExt;
use futures::stream::BoxStream;
use mlc_auth::AuthManager;
use mlc_llm::{Backend, ChatBackend, ChatEvent, ChatRequest, Content, LlmError, LlmResult, MediaData, MediaInput, Role, StopReason, Usage};
use mlc_protocol::capability::{Capability, model_facts};
use mlc_protocol::media::{MAX_INPUT_MEDIA_BYTES_PER_REQUEST, MAX_INPUT_MEDIA_PER_REQUEST};
use mlc_protocol::providers::{ApiStyle, AuthStyle, DirectApi, ProviderEntry};
use mlc_protocol::{ModelCaps, ModelInfo, ProviderId};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The models of Vertex AI Express mode that answered with an Express key (2026-12-19). Vertex refuses to list
/// models to an API key, so this is the list shown; any other id can still be used.
pub const VERTEX_EXPRESS_MODELS: &[&str] = &["gemini-3.8-flash", "gemini-3.5-flash", "gemini-3.1-flash-image", "gemini-2.5-flash-image"];

/// How long a model list is reused.
const MODELS_TTL: Duration = Duration::from_secs(300);
/// Window assumed when neither the API nor the catalog knows it.
const DEFAULT_CONTEXT: u32 = 128_000;
/// An error body is read up to this many bytes.
const ERROR_BODY_CAP: usize = 64 * 1024;
/// A model list page is read up to this many bytes, this many pages are followed, this many models kept.
const MODELS_BODY_CAP: usize = 8 * 1024 * 1024;
const MAX_MODEL_PAGES: usize = 10;
const MAX_MODELS: usize = 2000;
/// A tool call's arguments are accepted up to this many bytes.
const TOOL_ARGS_CAP: usize = 8 * 1024 * 1024;
/// Text of one answer hashed for its signature, at most (a longer answer simply gets no text signature).
const TEXT_HASH_CAP: usize = 4 * 1024 * 1024;
/// Signatures kept: one at most this long, per session this many calls and texts, this many sessions, in all bytes.
const SIG_MAX_BYTES: usize = 256 * 1024;
const SIG_CALLS_PER_SESSION: usize = 512;
const SIG_TEXTS_PER_SESSION: usize = 64;
const SIG_SESSIONS: usize = 128;
const SIG_TOTAL_BYTES: usize = 32 * 1024 * 1024;
/// What Google documents for a model turn whose signature is lost: the check is skipped for that part.
const PLACEHOLDER_SIGNATURE: &str = "skip_thought_signature_validator";
/// Prefix of call ids Malachite makes up when the model gives none (never sent back as an id).
const OWN_ID_PREFIX: &str = "mlc_gm_";
/// One inline file at most: 20 MB once base64-encoded, Google's limit for a whole inline request on AI Studio.
const INLINE_FILE_CAP: usize = 15_000_000;

pub struct GeminiChat {
    entry: &'static ProviderEntry,
    auth: AuthManager,
    http: reqwest::Client,
    idle_timeout: Duration,
    models: Mutex<Option<(Instant, Vec<ModelInfo>)>>,
    sigs: Arc<Mutex<SigStore>>,
    /// A key in a header, or the Google sign-in on Vertex AI.
    target: vertex::Target,
    /// Waits between 429 retries (recorded, not slept, in unit tests).
    clock: Arc<vertex::Clock>,
}

/// The backend for a catalog row that speaks the Gemini API, else `None`.
pub fn backend(auth: &AuthManager, entry: &'static ProviderEntry) -> Option<Backend> {
    entry.direct.as_ref().filter(|d| d.api == ApiStyle::GeminiGenerateContent)?;
    Some(Backend::Chat(Arc::new(GeminiChat::new(entry, auth.clone()))))
}

impl GeminiChat {
    pub fn new(entry: &'static ProviderEntry, auth: AuthManager) -> Self {
        // A key must not follow a redirect to another host: the catalog's base URL is the only place it goes.
        let http = reqwest::Client::builder()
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
            sigs: Arc::new(Mutex::new(SigStore::default())),
            target: vertex::Target::of(entry),
            clock: Arc::new(vertex::Clock::default()),
        }
    }

    fn id(&self) -> ProviderId { ProviderId::from_slug(&self.entry.slug) }

    fn direct(&self) -> LlmResult<&'static DirectApi> {
        let entry: &'static ProviderEntry = self.entry;
        let direct = entry.direct.as_ref().ok_or_else(|| LlmError::Other(format!("{} has no API of its own that Malachite can call", entry.name)))?;
        if direct.api != ApiStyle::GeminiGenerateContent {
            return Err(LlmError::Other(format!("{} does not speak the Gemini API", entry.name)));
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

    async fn fetch_models(&self, direct: &DirectApi, path: &str) -> LlmResult<Vec<ModelInfo>> {
        let cred = self.auth.credential_slot(&self.id(), None).await.map_err(errors::from_auth)?;
        let mut out: Vec<ModelInfo> = Vec::new();
        let mut seen = HashSet::new();
        let mut page_token: Option<String> = None;
        for _ in 0..MAX_MODEL_PAGES {
            let mut url = format!("{}?pageSize=1000", join_url(&direct.base_url, path));
            if let Some(t) = &page_token {
                url.push_str("&pageToken=");
                url.push_str(&url_encode(t));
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
            let (page, next) = parse_models(self.entry, &text);
            out.extend(page.into_iter().filter(|m| seen.insert(m.id.clone())));
            if out.len() >= MAX_MODELS {
                out.truncate(MAX_MODELS);
                break;
            }
            match next {
                Some(n) if page_token.as_deref() != Some(n.as_str()) => page_token = Some(n),
                _ => break,
            }
        }
        Ok(out)
    }
}

#[async_trait::async_trait]
impl ChatBackend for GeminiChat {
    fn provider(&self) -> ProviderId { self.id() }

    async fn models(&self) -> LlmResult<Vec<ModelInfo>> {
        if let Some((at, list)) = self.models.lock().unwrap_or_else(|p| p.into_inner()).as_ref()
            && at.elapsed() < MODELS_TTL
        {
            return Ok(list.clone());
        }
        let direct = self.direct()?;
        if let vertex::Target::Vertex(_) = &self.target {
            // Signed in: Vertex's own list, else the curated one (never empty). Only a list Vertex sent is cached.
            return Ok(match self.vertex_models(direct).await {
                Ok(list) if !list.is_empty() => {
                    *self.models.lock().unwrap_or_else(|p| p.into_inner()) = Some((Instant::now(), list.clone()));
                    list
                }
                Ok(_) => vertex::curated(self.entry),
                Err(e) => {
                    tracing::debug!(provider = %self.entry.slug, error = %e, "Vertex AI model list unavailable; the curated list is shown");
                    vertex::curated(self.entry)
                }
            });
        }
        let list = match direct.models_path.as_deref() {
            // Vertex AI Express cannot list models with a key: the models known to answer.
            None => VERTEX_EXPRESS_MODELS.iter().map(|id| model_info(self.entry, id, None)).collect(),
            Some(path) => match self.fetch_models(direct, path).await {
                Ok(list) => list,
                Err(e) => {
                    tracing::debug!(provider = %self.entry.slug, error = %e, "model list unavailable");
                    Vec::new()
                }
            },
        };
        // Nothing is cached on a failure or an empty answer: a key added a second ago must work at once.
        if !list.is_empty() {
            *self.models.lock().unwrap_or_else(|p| p.into_inner()) = Some((Instant::now(), list.clone()));
        }
        Ok(list)
    }

    async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
        let direct = self.direct()?;
        let model = clean_model_id(&req.model).ok_or_else(|| LlmError::Other(format!("`{}` is not a Gemini model id", truncate_chars(&req.model, 80))))?;
        let facts = facts_for(self.entry, &model);
        let body = {
            let store = self.sigs.lock().unwrap_or_else(|p| p.into_inner());
            build_body(&req, &facts, &store)
        };
        let mut retry = vertex::Retry::new();
        // Vertex: the token it refused (refreshed once), and whether the fallback region was tried.
        let mut rejected: Option<String> = None;
        let mut refreshed = false;
        let mut at_fallback = false;
        let resp = loop {
            let (url, token, vcall) = match &self.target {
                vertex::Target::ApiKey => {
                    let cred = self.auth.credential_slot(&self.id(), req.extras.key.as_deref()).await.map_err(errors::from_auth)?;
                    let path = direct.chat_path.as_deref().unwrap_or("/models/{model}:streamGenerateContent?alt=sse").replace("{model}", &model);
                    (join_url(&direct.base_url, &path), cred.token, None)
                }
                vertex::Target::Vertex(v) => {
                    let call = v.prepare(&self.auth, direct, &model, rejected.take().as_deref(), at_fallback).await?;
                    (call.url.clone(), call.cred.token.clone(), Some(call))
                }
            };
            let mut rb = match &vcall {
                None => self.request(reqwest::Method::POST, &url, direct, &token),
                Some(c) => self.http.post(&url).bearer_auth(&token).header("x-goog-user-project", c.cred.quota_project.as_str()),
            };
            rb = rb.header("Accept", "text/event-stream").json(&body);
            let resp = rb.send().await.map_err(|e| LlmError::Transport(scrub(&e.to_string(), &token)))?;
            let status = resp.status();
            if status.is_success() {
                break resp;
            }
            let retry_after = resp.headers().get("retry-after").and_then(|h| h.to_str().ok()).map(str::to_string);
            let text = read_capped(resp, ERROR_BODY_CAP, &token).await.unwrap_or_default();
            let code = status.as_u16();
            let ctx = ErrCtx { slug: &self.entry.slug, name: &self.entry.name, model: &model, vertex_key: token.starts_with("AQ.") };
            let shared = map_http_error(code, retry_after.as_deref(), &text, &ctx);
            if let LlmError::RateLimited { message, retry_after_ms } = &shared {
                match retry.next(retry_after_ms.map(Duration::from_millis)) {
                    Ok(wait) => {
                        tracing::debug!(provider = %self.entry.slug, model = %model, wait_ms = wait.as_millis() as u64, "Gemini answered 429; retrying");
                        self.clock.sleep(wait).await;
                        continue;
                    }
                    Err(wait) => {
                        let after = Some(retry_after_ms.unwrap_or(wait.as_millis() as u64));
                        return Err(match &vcall {
                            Some(_) => vertex::rate_limited(retry.retries, after),
                            None if retry.retries > 0 => {
                                let times = if retry.retries == 1 { "once".to_string() } else { format!("{} times", retry.retries) };
                                LlmError::RateLimited { message: format!("{message} Malachite retried {times}."), retry_after_ms: after }
                            }
                            None => shared,
                        });
                    }
                }
            }
            let Some(call) = vcall else { return Err(shared) };
            if code == 401 && !refreshed {
                refreshed = true;
                rejected = Some(token);
                continue;
            }
            if code == 404 && !at_fallback && call.location == vertex::DEFAULT_LOCATION && call.configured == vertex::DEFAULT_LOCATION {
                if let vertex::Target::Vertex(v) = &self.target {
                    v.remember_regional(&model);
                }
                tracing::debug!(model = %model, fallback = %call.fallback, "model not served in global; trying the fallback region");
                at_fallback = true;
                continue;
            }
            let vctx = vertex::VertexCtx { name: &self.entry.name, model: &model, project: &call.cred.project, location: &call.location, retries: retry.retries };
            return Err(vertex::map_vertex_error(code, retry_after.as_deref(), &text, &vctx));
        };
        let mapper = GeminiMapper::new(self.sigs.clone(), req.session_key.clone().unwrap_or_default());
        Ok(event_stream(resp.bytes_stream(), mapper, self.idle_timeout))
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

/// A model id as it goes into the URL path: `models/` and a `google/` vendor prefix dropped; only letters, digits,
/// `.`, `-` and `_` (anything else could change the path or the query).
fn clean_model_id(id: &str) -> Option<String> {
    let id = id.trim();
    let id = id.strip_prefix("models/").unwrap_or(id);
    let id = id.strip_prefix("google/").unwrap_or(id);
    let ok = !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
    ok.then(|| id.to_string())
}

fn text_hash(text: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.trim().hash(&mut h);
    h.finish()
}

/// A call id for a call the model gave none: unique within the process.
fn own_call_id() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_micros() as u64).unwrap_or(0);
    format!("{OWN_ID_PREFIX}{t:x}_{n}")
}

// ───────────────────────────────── models ─────────────────────────────────

/// `(major, minor)` of a Gemini model id (`gemini-3.5-flash` is (3, 5), `gemini-3-pro-image` (3, 0)).
fn generation(id: &str) -> Option<(u32, u32)> {
    let l = id.to_ascii_lowercase();
    let rest = l.strip_prefix("gemini-")?;
    let ver: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let mut it = ver.split('.');
    let major = it.next()?.parse().ok()?;
    let minor = it.next().and_then(|m| m.parse().ok()).unwrap_or(0);
    Some((major, minor))
}

/// What the backend needs to know about one model.
#[derive(Clone, Debug, Default)]
struct Facts {
    caps: ModelCaps,
    /// It makes images: no tools, image output asked for.
    image: bool,
    version: Option<(u32, u32)>,
    /// The kinds of file it reads (all, when nothing is known).
    takes: Takes,
}

impl Facts {
    /// Gemini 3 and later: thought signatures are checked, thinking is a level.
    fn gen3(&self) -> bool { self.version.is_some_and(|g| g.0 >= 3) }
}

/// Does the id name an image model, whatever the catalog says?
fn image_id(id: &str) -> bool {
    let l = id.to_ascii_lowercase();
    l.contains("-image") || l.contains("nano-banana") || l.starts_with("imagen")
}

fn catalog_row(entry: &ProviderEntry, id: &str) -> Option<CatalogModel> {
    let catalog = crate::catalog::current();
    crate::catalog::match_model(&catalog, &entry.vendor_ids, &entry.slug, id).cloned()
}

fn facts_for(entry: &ProviderEntry, id: &str) -> Facts {
    let mut caps = catalog_row(entry, id).map(|m| m.caps()).unwrap_or_default();
    let image = caps.output_modalities.iter().any(|m| m == "image") || image_id(id);
    finish_caps(&mut caps, image, id);
    let takes = Takes::of(&ProviderId::from_slug(&entry.slug), &caps);
    Facts { caps, image, version: generation(id), takes }
}

fn lists(list: &[String], kind: &str) -> bool { list.iter().any(|m| m.trim().eq_ignore_ascii_case(kind)) }

fn finish_caps(caps: &mut ModelCaps, image: bool, id: &str) {
    caps.vendor = Some("google".into());
    if image {
        // Agents use an image model to make images from a prompt, never as a coding agent: no tools are sent to it.
        caps.tools = Some(false);
        for m in ["image", "text"] {
            if !caps.output_modalities.iter().any(|x| x == m) {
                caps.output_modalities.push(m.into());
            }
        }
    } else if caps.tools.is_none() {
        caps.tools = Some(true);
    }
    if caps.input_modalities.is_empty() {
        // Not in the catalog: Gemini 2 and later read images, PDFs and audio (Google's model pages); an image model
        // reads text and images.
        let full = !image && generation(id).is_some_and(|g| g.0 >= 2);
        let kinds: &[&str] = if full { &["text", "image", "file", "audio"] } else { &["text", "image"] };
        caps.input_modalities = kinds.iter().map(|k| k.to_string()).collect();
    }
    // `vision` and the input list say the same thing. An image model takes the image it is asked to edit.
    let sees = caps.vision || image || lists(&caps.input_modalities, "image");
    if sees && !lists(&caps.input_modalities, "image") {
        caps.input_modalities.push("image".into());
    }
    caps.vision = sees;
}

/// A `ModelInfo` for `id`: the OpenRouter catalog's facts, then what the API itself says (`item`: an entry of
/// `GET /models`), which wins for limits and names.
fn model_info(entry: &ProviderEntry, id: &str, item: Option<&Value>) -> ModelInfo {
    let row = catalog_row(entry, id);
    let mut caps = row.as_ref().map(CatalogModel::caps).unwrap_or_default();
    let image = caps.output_modalities.iter().any(|m| m == "image") || image_id(id);
    let pos = |k: &str| item.and_then(|i| i.get(k)).and_then(Value::as_u64).filter(|n| *n > 0).map(|n| u32::try_from(n).unwrap_or(u32::MAX));
    if let Some(n) = pos("outputTokenLimit") {
        caps.max_output = Some(n);
    }
    if let Some(t) = item.and_then(|i| i.get("thinking")).and_then(Value::as_bool)
        && t
        && !caps.reasoning.supported
    {
        caps.reasoning = mlc_protocol::ReasoningCaps::from_levels(true, false, Some(true), &[], None, generation(id).is_some_and(|g| g.0 < 3));
    }
    finish_caps(&mut caps, image, id);
    let price_in = caps.price.as_ref().and_then(|p| p.input);
    caps.intelligence = crate::intelligence::of(row.as_ref().map(|c| c.id.as_str()).unwrap_or(id), price_in, caps.open_weight);
    let context_window = pos("inputTokenLimit").or_else(|| row.as_ref().map(|c| c.context).filter(|c| *c > 0)).unwrap_or(DEFAULT_CONTEXT);
    let display_name = item
        .and_then(|i| i.get("displayName"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .or_else(|| row.as_ref().map(|r| r.name.trim_start_matches("Google: ").to_string()))
        .unwrap_or_else(|| id.to_string());
    ModelInfo { provider: ProviderId::from_slug(&entry.slug), id: id.to_string(), display_name, context_window, supports_reasoning: caps.reasoning.supported, caps }
}

/// Ids that cannot drive a chat (embeddings, speech, live audio, attribution).
fn is_chat_model(id: &str) -> bool {
    let l = id.to_ascii_lowercase();
    !["embedding", "aqa", "tts", "live", "native-audio", "imagen", "veo", "learnlm"].iter().any(|bad| l.contains(bad))
}

/// One page of `GET /models`: `{"models":[{"name":"models/x","displayName","inputTokenLimit","outputTokenLimit",
/// "supportedGenerationMethods":[...]}],"nextPageToken":...}`. Anything unparsable gives an empty page.
fn parse_models(entry: &ProviderEntry, text: &str) -> (Vec<ModelInfo>, Option<String>) {
    let Ok(v) = serde_json::from_str::<Value>(text) else { return (Vec::new(), None) };
    let Some(items) = v.get("models").and_then(Value::as_array) else { return (Vec::new(), None) };
    let mut out = Vec::new();
    for item in items.iter().take(MAX_MODELS) {
        let Some(raw) = item.get("name").and_then(Value::as_str).or_else(|| item.get("id").and_then(Value::as_str)) else { continue };
        let Some(id) = clean_model_id(raw) else { continue };
        if !is_chat_model(&id) {
            continue;
        }
        if let Some(methods) = item.get("supportedGenerationMethods").and_then(Value::as_array)
            && !methods.iter().any(|m| m.as_str() == Some("generateContent"))
        {
            continue;
        }
        out.push(model_info(entry, &id, Some(item)));
    }
    let next = v.get("nextPageToken").and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_string);
    (out, next)
}

// ───────────────────────────────── thought signatures ─────────────────────────────────

#[derive(Clone, Debug)]
struct CallSig {
    id: String,
    sig: Option<String>,
    /// The id came from Google (it goes back in `functionCall.id` / `functionResponse.id`).
    google_id: bool,
}

#[derive(Debug, Default)]
struct SigSession {
    calls: VecDeque<CallSig>,
    texts: VecDeque<(u64, String)>,
    used: u64,
    bytes: usize,
}

/// Thought signatures of recent answers, so the next request can send them back (the chat loop keeps no reasoning).
/// Bounded in entries, sessions and bytes; nothing is persisted, so after a restart the placeholder is used.
#[derive(Debug, Default)]
struct SigStore {
    sessions: HashMap<String, SigSession>,
    tick: u64,
    bytes: usize,
}

impl SigStore {
    fn record(&mut self, session: &str, calls: Vec<CallSig>, text: Option<(u64, String)>) {
        let calls: Vec<CallSig> = calls.into_iter().filter(|c| c.sig.as_ref().is_none_or(|s| s.len() <= SIG_MAX_BYTES)).collect();
        let text = text.filter(|(_, s)| s.len() <= SIG_MAX_BYTES && !s.is_empty());
        if calls.is_empty() && text.is_none() {
            return;
        }
        self.tick += 1;
        let tick = self.tick;
        let s = self.sessions.entry(session.to_string()).or_default();
        s.used = tick;
        let mut added = 0usize;
        for c in calls {
            added += c.id.len() + c.sig.as_ref().map_or(0, String::len);
            s.calls.retain(|old| old.id != c.id);
            s.calls.push_back(c);
        }
        if let Some((h, sig)) = text {
            added += sig.len();
            s.texts.retain(|(old, _)| *old != h);
            s.texts.push_back((h, sig));
        }
        let mut removed = 0usize;
        while s.calls.len() > SIG_CALLS_PER_SESSION {
            if let Some(old) = s.calls.pop_front() {
                removed += old.id.len() + old.sig.map_or(0, |x| x.len());
            }
        }
        while s.texts.len() > SIG_TEXTS_PER_SESSION {
            if let Some((_, old)) = s.texts.pop_front() {
                removed += old.len();
            }
        }
        s.bytes = (s.bytes + added).saturating_sub(removed);
        self.bytes = (self.bytes + added).saturating_sub(removed);
        while self.sessions.len() > SIG_SESSIONS || self.bytes > SIG_TOTAL_BYTES {
            let Some(oldest) = self.sessions.iter().min_by_key(|(_, s)| s.used).map(|(k, _)| k.clone()) else { return };
            if let Some(s) = self.sessions.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(s.bytes);
            }
        }
    }

    fn call(&self, session: &str, id: &str) -> Option<&CallSig> { self.sessions.get(session)?.calls.iter().rev().find(|c| c.id == id) }

    fn text(&self, session: &str, hash: u64) -> Option<&str> { self.sessions.get(session)?.texts.iter().rev().find(|(h, _)| *h == hash).map(|(_, s)| s.as_str()) }
}

// ───────────────────────────────── request ─────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
enum P {
    Text(String),
    Call { id: String, name: String, args: Value },
    /// `files`: what the tool returned besides its text ([`P::File`] parts, or notes about files left out).
    Result { id: String, output: String, is_error: bool, files: Vec<P> },
    /// An input file as an `inlineData` part (user turns only); `mime` is one Gemini takes.
    File { mime: &'static str, name: String, data: MediaData },
}

#[derive(Clone, Debug)]
struct Msg {
    role: Role,
    parts: Vec<P>,
}

/// The arguments object of a call. Arguments that are not a JSON object travel as text so the model sees what it wrote.
fn parse_args(arguments: &str) -> Value {
    if arguments.trim().is_empty() {
        return json!({});
    }
    match serde_json::from_str::<Value>(arguments) {
        Ok(v @ Value::Object(_)) => v,
        _ => json!({"_malformed_arguments": truncate_chars(arguments, 4000)}),
    }
}

/// Turns as messages. A file right after a tool result (only other files in between) is what that tool returned and
/// travels with the result; any other file is a part of its own where it stands.
fn to_messages(turns: &[mlc_llm::Turn], takes: Takes) -> Vec<Msg> {
    let mut files = encode_files(turns, takes);
    let mut msgs: Vec<Msg> = Vec::new();
    for (t, turn) in turns.iter().enumerate() {
        let mut parts = Vec::new();
        // The result that files coming next belong to.
        let mut open: Option<usize> = None;
        for (i, c) in turn.content.iter().enumerate() {
            match (c, turn.role) {
                (Content::Text { text }, _) if !is_blank(text) => {
                    open = None;
                    parts.push(P::Text(text.clone()));
                }
                (Content::Text { .. }, _) => {}
                // The chat loop keeps no reasoning; this backend keeps its own signatures.
                (Content::Reasoning { .. }, _) => {}
                (Content::ToolCall { call_id, name, arguments }, Role::Assistant) => parts.push(P::Call { id: call_id.clone(), name: name.clone(), args: parse_args(arguments) }),
                (Content::ToolResult { call_id, output, is_error }, Role::User) => {
                    parts.push(P::Result { id: call_id.clone(), output: output.clone(), is_error: *is_error, files: Vec::new() });
                    open = Some(parts.len() - 1);
                }
                (Content::ToolCall { .. } | Content::ToolResult { .. }, _) => {}
                (Content::Media(m), Role::User) => {
                    let p = files.remove(&(t, i)).unwrap_or_else(|| left_out(m, "too many files in one request; read it again if you still need it"));
                    match open.and_then(|j| parts.get_mut(j)) {
                        Some(P::Result { files, .. }) => files.push(p),
                        _ => parts.push(p),
                    }
                }
                // The API takes files from the user only.
                (Content::Media(_), Role::Assistant) => {}
            }
        }
        if !parts.is_empty() {
            msgs.push(Msg { role: turn.role, parts });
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
    audio: bool,
}

impl Default for Takes {
    fn default() -> Self { Self { image: true, pdf: true, audio: true } }
}

impl Takes {
    fn of(provider: &ProviderId, caps: &ModelCaps) -> Self {
        let f = model_facts(provider, caps);
        let reads = |c: Capability| f.has(c) != Some(false);
        Self { image: reads(Capability::ImageIn), pdf: reads(Capability::FileIn), audio: reads(Capability::AudioIn) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileKind {
    Image,
    Pdf,
    Audio,
    Text,
}

/// The files of a request by position `(turn, content)`, each as what goes out for it: the newest first, at most
/// `MAX_INPUT_MEDIA_PER_REQUEST` of them and `MAX_INPUT_MEDIA_BYTES_PER_REQUEST` in all (the newest always goes). A
/// file that becomes a note costs nothing. A position not in the map is a file over the limits. The chat loop keeps
/// to them already; here they keep an old file from making every later request fail.
fn encode_files(turns: &[mlc_llm::Turn], takes: Takes) -> HashMap<(usize, usize), P> {
    let mut out = HashMap::new();
    let (mut sent, mut bytes) = (0usize, 0usize);
    for (t, turn) in turns.iter().enumerate().rev().filter(|(_, turn)| turn.role == Role::User) {
        for (i, c) in turn.content.iter().enumerate().rev() {
            let Content::Media(m) = c else { continue };
            let encoded = file_part(m, takes);
            if !matches!(encoded, P::Text(_)) {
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

/// The `mimeType` Gemini takes for a file and its kind, else `Err(why it cannot go)`. The bytes decide for PNG, JPEG,
/// WebP, GIF and PDF (a GIF sent as a PNG is still a GIF); the stated type, with its common aliases, for the rest.
fn gemini_type(m: &MediaInput) -> Result<(&'static str, FileKind), String> {
    let bytes = m.data.as_bytes();
    let head = bytes.get(..64).unwrap_or(bytes);
    let sniffed = mlc_protocol::attachment::sniff_mime(head).filter(|s| s.starts_with("image/") || *s == "application/pdf");
    let mut stated = m.mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    if matches!(stated.as_str(), "" | "application/octet-stream")
        && let Some(audio) = mlc_protocol::media::sniff_media(head).filter(|s| s.starts_with("audio/"))
    {
        stated = audio.to_string();
    }
    if sniffed.is_none() && matches!(stated.as_str(), "image/png" | "image/jpeg" | "image/jpg" | "image/pjpeg" | "image/webp" | "image/gif") {
        return Err("its bytes are not the image its type says".into());
    }
    let mime = sniffed.map(str::to_string).unwrap_or(stated);
    use FileKind::*;
    Ok(match mime.as_str() {
        "image/png" => ("image/png", Image),
        "image/jpeg" | "image/jpg" | "image/pjpeg" => ("image/jpeg", Image),
        "image/webp" => ("image/webp", Image),
        "image/heic" => ("image/heic", Image),
        "image/heif" => ("image/heif", Image),
        "application/pdf" => ("application/pdf", Pdf),
        "audio/wav" | "audio/x-wav" | "audio/wave" | "audio/vnd.wave" => ("audio/wav", Audio),
        "audio/mp3" | "audio/x-mp3" | "audio/mpeg3" => ("audio/mp3", Audio),
        "audio/mpeg" => ("audio/mpeg", Audio),
        "audio/aiff" | "audio/x-aiff" => ("audio/aiff", Audio),
        "audio/aac" | "audio/x-aac" => ("audio/aac", Audio),
        "audio/ogg" => ("audio/ogg", Audio),
        "audio/flac" | "audio/x-flac" => ("audio/flac", Audio),
        "audio/m4a" | "audio/x-m4a" | "audio/mp4" => ("audio/m4a", Audio),
        "audio/opus" => ("audio/opus", Audio),
        "audio/webm" => ("audio/webm", Audio),
        t if t.starts_with("text/") => ("text/plain", Text),
        "" => return Err("Gemini does not take files without a type".into()),
        other => return Err(format!("Gemini does not take {other} files")),
    })
}

/// The file's name as a note shows it (one line, not too long).
fn file_label(name: &str, mime: &str) -> String {
    let name: String = name.chars().filter(|c| !c.is_control()).take(120).collect();
    match name.trim() {
        "" if mime.trim().is_empty() => "a file".into(),
        "" => format!("a {} file", mime.trim()),
        n => n.to_string(),
    }
}

fn megabytes(n: usize) -> String {
    let mb = format!("{:.2}", n as f64 / 1_000_000.0);
    format!("{} MB", mb.trim_end_matches('0').trim_end_matches('.'))
}

/// A note in place of a file the request does not carry, so the model knows it exists and why it cannot see it.
fn left_out(m: &MediaInput, why: &str) -> P { P::Text(format!("[{} left out: {why}]", file_label(&m.name, &m.mime))) }

/// One input file as an `inlineData` part, or a note saying why it was left out.
fn file_part(m: &MediaInput, takes: Takes) -> P {
    if m.data.is_empty() {
        return left_out(m, "the file is empty");
    }
    let (mime, kind) = match gemini_type(m) {
        Ok(t) => t,
        Err(why) => return left_out(m, &why),
    };
    let refused = match kind {
        FileKind::Image => (!takes.image).then_some("images"),
        FileKind::Pdf => (!takes.pdf).then_some("PDFs"),
        FileKind::Audio => (!takes.audio).then_some("audio"),
        FileKind::Text => None,
    };
    if let Some(what) = refused {
        return left_out(m, &format!("this model does not read {what}"));
    }
    if kind == FileKind::Text && std::str::from_utf8(m.data.as_bytes()).is_err() {
        return left_out(m, "it is not UTF-8 text");
    }
    if m.data.len() > INLINE_FILE_CAP {
        return left_out(m, &format!("{} is over the {} one inline file may have", megabytes(m.data.len()), megabytes(INLINE_FILE_CAP)));
    }
    P::File { mime, name: m.name.clone(), data: m.data.clone() }
}

fn inline_part(mime: &str, data: &MediaData) -> Value { json!({"inlineData": {"mimeType": mime, "data": data.base64()}}) }

/// Where the files a tool returned go: after all the `functionResponse` parts of the turn, each `inlineData` part
/// behind a short text that names the call it came from (Gemini 2.5 and 3 read that). Gemini 3 also takes files
/// inside `functionResponse.parts`; that is not checked live yet. Should it turn out better, the change is here and
/// only here: put them into `fr["parts"]` and return nothing.
fn tool_file_parts(_fr: &mut Value, tool: &str, files: &[P]) -> Vec<Value> {
    let mut out = Vec::new();
    for f in files {
        match f {
            P::File { mime, name, data } => {
                out.push(json!({"text": format!("[{}, returned by {tool}]", file_label(name, mime))}));
                out.push(inline_part(mime, data));
            }
            P::Text(t) => out.push(json!({"text": t})),
            P::Call { .. } | P::Result { .. } => {}
        }
    }
    out
}

fn merge_adjacent(msgs: Vec<Msg>) -> Vec<Msg> {
    let mut out: Vec<Msg> = Vec::new();
    for m in msgs {
        match out.last_mut() {
            Some(last) if last.role == m.role => last.parts.extend(m.parts),
            _ => out.push(m),
        }
    }
    out
}

fn call_ids(m: &Msg) -> Vec<String> { m.parts.iter().filter_map(|p| if let P::Call { id, .. } = p { Some(id.clone()) } else { None }).collect() }

fn result_ids(m: &Msg) -> Vec<String> { m.parts.iter().filter_map(|p| if let P::Result { id, .. } = p { Some(id.clone()) } else { None }).collect() }

/// Every call needs its result in the next user turn and every result its call in the turn before (the API counts
/// them). A cancelled or compacted conversation can break either: a missing result becomes an error result, a
/// result without its call is dropped. Results come first in a user turn.
fn repair_tool_pairs(msgs: Vec<Msg>) -> Vec<Msg> {
    let mut out: Vec<Msg> = Vec::new();
    for mut m in msgs {
        if m.role == Role::User {
            let allowed: HashSet<String> = out.last().filter(|p| p.role == Role::Assistant).map(call_ids).unwrap_or_default().into_iter().collect();
            let mut seen = HashSet::new();
            m.parts.retain(|p| match p {
                P::Result { id, .. } => allowed.contains(id) && seen.insert(id.clone()),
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
                call_ids(m).into_iter().filter(|id| !have.contains(id)).collect()
            }
            _ => Vec::new(),
        };
        if !missing.is_empty() {
            let synthetic: Vec<P> = missing.into_iter().map(|id| P::Result { id, output: "The tool call was interrupted before it returned a result.".into(), is_error: true, files: Vec::new() }).collect();
            match out.get_mut(i + 1).filter(|n| n.role == Role::User) {
                Some(next) => next.parts.extend(synthetic),
                None => out.insert(i + 1, Msg { role: Role::User, parts: synthetic }),
            }
        }
        i += 1;
    }
    out.retain(|m| !m.parts.is_empty());
    let mut merged = merge_adjacent(out);
    for m in &mut merged {
        if m.role == Role::User {
            m.parts.sort_by_key(|p| !matches!(p, P::Result { .. }));
        }
    }
    merged
}

/// For a model that gets no tools: earlier calls and results as plain text (it cannot take `functionCall` parts).
/// The files a tool returned stay, after the text of its result.
fn flatten_tools(msgs: Vec<Msg>) -> Vec<Msg> {
    let msgs = msgs
        .into_iter()
        .map(|m| Msg {
            role: m.role,
            parts: m
                .parts
                .into_iter()
                .flat_map(|p| match p {
                    P::Call { name, args, .. } => vec![P::Text(format!("(called the tool {name} with {})", truncate_chars(&args.to_string(), 2000)))],
                    P::Result { output, is_error, files, .. } => {
                        let mut v = vec![P::Text(format!("({}: {})", if is_error { "tool error" } else { "tool result" }, truncate_chars(&output, 4000)))];
                        v.extend(files);
                        v
                    }
                    t => vec![t],
                })
                .collect(),
        })
        .collect();
    merge_adjacent(msgs)
}

/// Thinking tokens that go with an effort level on models that take a budget (Gemini 2.5).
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

/// `generationConfig.thinkingConfig` for a request, or `None` (the model's default). Nothing for image models and
/// for models that do not think. Gemini 3 and later: `thinkingLevel` (it cannot be switched off); 2.5:
/// `thinkingBudget` (0 switches it off where the model allows). Thoughts are asked for whenever thinking is on.
fn thinking_config(facts: &Facts, requested: Option<&str>, max_output: Option<u32>) -> Option<Value> {
    if facts.image {
        return None;
    }
    let generation = facts.version?;
    let caps = &facts.caps.reasoning;
    if !caps.supported && generation < (2, 5) {
        return None;
    }
    let requested = mlc_protocol::reasoning::request_effort(requested).map(str::trim).filter(|r| !r.is_empty());
    let (enabled, effort, can_disable) = if caps.supported {
        let r = caps.resolve(requested);
        (r.enabled, r.effort, caps.can_disable)
    } else {
        // Not in the catalog: take the request at its word.
        let off = matches!(requested, Some("none" | "off"));
        (!off, requested.filter(|r| !matches!(*r, "none" | "off" | "on")).map(str::to_string), generation < (3, 0))
    };
    let mut cfg = Map::new();
    if generation.0 >= 3 {
        if let Some(e) = effort.as_deref().filter(|_| requested.is_some()) {
            let level = match e {
                "minimal" => Some("MINIMAL"),
                "low" => Some("LOW"),
                "medium" => Some("MEDIUM"),
                "high" | "xhigh" | "max" => Some("HIGH"),
                _ => None,
            };
            if let Some(l) = level {
                cfg.insert("thinkingLevel".into(), json!(l));
            }
        }
        cfg.insert("includeThoughts".into(), json!(true));
    } else if enabled {
        if let Some(e) = effort.as_deref().filter(|_| requested.is_some()) {
            let mut budget = budget_for(e);
            if let Some(m) = max_output {
                budget = budget.min((m / 2).max(1));
            }
            cfg.insert("thinkingBudget".into(), json!(budget));
        }
        cfg.insert("includeThoughts".into(), json!(true));
    } else if can_disable && requested.is_some() {
        cfg.insert("thinkingBudget".into(), json!(0));
    }
    (!cfg.is_empty()).then_some(Value::Object(cfg))
}

/// The request body (`GenerateContentRequest`).
fn build_body(req: &ChatRequest, facts: &Facts, store: &SigStore) -> Value {
    let session = req.session_key.as_deref().unwrap_or("");
    let mut msgs = repair_tool_pairs(to_messages(&req.turns, facts.takes));
    if facts.image {
        msgs = flatten_tools(msgs);
    }
    let names: HashMap<String, String> = msgs.iter().flat_map(|m| m.parts.iter()).filter_map(|p| if let P::Call { id, name, .. } = p { Some((id.clone(), name.clone())) } else { None }).collect();
    let google_id = |id: &str| -> Option<String> { (!id.starts_with(OWN_ID_PREFIX) && store.call(session, id).is_some_and(|c| c.google_id)).then(|| id.to_string()) };

    let mut contents: Vec<Value> = Vec::new();
    for m in &msgs {
        let mut parts: Vec<Value> = Vec::new();
        if m.role == Role::Assistant {
            let mut first_call = true;
            let any_sig = m.parts.iter().any(|p| matches!(p, P::Call { id, .. } if store.call(session, id).is_some_and(|c| c.sig.is_some())));
            for p in &m.parts {
                match p {
                    P::Text(t) => parts.push(json!({"text": t})),
                    P::Call { id, name, args } => {
                        let mut fc = json!({"name": name, "args": args});
                        if let Some(gid) = google_id(id) {
                            fc["id"] = json!(gid);
                        }
                        let mut part = json!({"functionCall": fc});
                        let sig = store.call(session, id).and_then(|c| c.sig.clone());
                        match sig {
                            Some(s) => part["thoughtSignature"] = json!(s),
                            // Gemini 3 refuses a step whose first call has no signature (a restart lost it, or another
                            // model made the call): the documented placeholder skips the check.
                            None if first_call && !any_sig && facts.gen3() => part["thoughtSignature"] = json!(PLACEHOLDER_SIGNATURE),
                            None => {}
                        }
                        first_call = false;
                        parts.push(part);
                    }
                    P::Result { .. } | P::File { .. } => {}
                }
            }
            // A turn without calls carries its signature on its last part.
            if call_ids(m).is_empty() {
                let text: String = m.parts.iter().filter_map(|p| if let P::Text(t) = p { Some(t.as_str()) } else { None }).collect();
                let sig = store.text(session, text_hash(&text)).map(str::to_string).or_else(|| (facts.image && facts.gen3()).then(|| PLACEHOLDER_SIGNATURE.to_string()));
                if let (Some(s), Some(last)) = (sig, parts.last_mut()) {
                    last["thoughtSignature"] = json!(s);
                }
            }
        } else {
            // Results come first in a user turn (repair_tool_pairs); the files the tools returned follow them all.
            let mut tool_files: Vec<Value> = Vec::new();
            for p in &m.parts {
                if !matches!(p, P::Result { .. }) {
                    parts.append(&mut tool_files);
                }
                match p {
                    P::Text(t) => parts.push(json!({"text": t})),
                    P::Result { id, output, is_error, files } => {
                        let output = if output.is_empty() { "(no output)" } else { output.as_str() };
                        let response = if *is_error { json!({"error": output}) } else { json!({"output": output}) };
                        let name = names.get(id).cloned().unwrap_or_else(|| "unknown_tool".into());
                        let mut fr = json!({"name": name, "response": response});
                        if let Some(gid) = google_id(id) {
                            fr["id"] = json!(gid);
                        }
                        tool_files.extend(tool_file_parts(&mut fr, &name, files));
                        parts.push(json!({"functionResponse": fr}));
                    }
                    P::File { mime, data, .. } => parts.push(inline_part(mime, data)),
                    P::Call { .. } => {}
                }
            }
            parts.append(&mut tool_files);
        }
        if !parts.is_empty() {
            contents.push(json!({"role": if m.role == Role::User { "user" } else { "model" }, "parts": parts}));
        }
    }
    if contents.first().is_none_or(|c| c["role"] != "user") {
        // The API wants the conversation to open with the user.
        contents.insert(0, json!({"role": "user", "parts": [{"text": "(The conversation so far follows.)"}]}));
    }

    let mut body = Map::new();
    if !is_blank(&req.system) {
        body.insert("systemInstruction".into(), json!({"parts": [{"text": req.system}]}));
    }
    body.insert("contents".into(), Value::Array(contents));
    if !facts.image && !req.tools.is_empty() {
        let decls: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                let schema = if t.input_schema.is_object() { t.input_schema.clone() } else { json!({"type": "object", "properties": {}}) };
                json!({"name": t.name, "description": t.description, "parametersJsonSchema": schema})
            })
            .collect();
        body.insert("tools".into(), json!([{"functionDeclarations": decls}]));
    }
    let max_output = req.max_output_tokens.filter(|n| *n > 0).map(|n| facts.caps.max_output.filter(|m| *m > 0).map_or(n, |m| n.min(m)));
    let mut config = Map::new();
    if let Some(n) = max_output {
        config.insert("maxOutputTokens".into(), json!(n));
    }
    if facts.image {
        config.insert("responseModalities".into(), json!(["TEXT", "IMAGE"]));
    }
    if let Some(t) = thinking_config(facts, req.reasoning_effort.as_deref(), max_output) {
        config.insert("thinkingConfig".into(), t);
    }
    if !config.is_empty() {
        body.insert("generationConfig".into(), Value::Object(config));
    }
    Value::Object(body)
}

// ───────────────────────────────── errors ─────────────────────────────────

struct ErrCtx<'a> {
    slug: &'a str,
    name: &'a str,
    model: &'a str,
    /// The key in use has the shape of a Vertex AI Express key (`AQ.`).
    vertex_key: bool,
}

/// `projects/<number>/` in Google's messages: the number identifies the key's project and has no use in a chat.
fn mask_project(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("projects/") {
        let (head, tail) = rest.split_at(i + "projects/".len());
        out.push_str(head);
        let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 {
            out.push('…');
        }
        rest = &tail[digits..];
    }
    out.push_str(rest);
    out
}

/// `(message, status, reason, retry ms)` of a Google error body `{"error":{"code","message","status","details"}}`.
fn parse_google_error(body: &str) -> (String, Option<String>, Option<String>, Option<u64>) {
    let Ok(v) = serde_json::from_str::<Value>(body) else { return (mask_project(&truncate_chars(body.trim(), 2000)), None, None, None) };
    // A streamed error can come as a one-element array.
    let v = v.as_array().and_then(|a| a.first()).cloned().unwrap_or(v);
    let err = v.get("error").unwrap_or(&v);
    let message = err.get("message").and_then(Value::as_str).map(|m| mask_project(&truncate_chars(m, 2000))).unwrap_or_default();
    let status = err.get("status").and_then(Value::as_str).map(str::to_string);
    let details = err.get("details").and_then(Value::as_array).cloned().unwrap_or_default();
    let reason = details.iter().find_map(|d| d.get("reason").and_then(Value::as_str)).map(str::to_string);
    let retry = details.iter().find_map(|d| d.get("retryDelay").and_then(Value::as_str)).and_then(|s| {
        let n: f64 = s.trim().trim_end_matches('s').parse().ok()?;
        (n.is_finite() && n >= 0.0).then(|| (n * 1000.0).min(3_600_000.0) as u64)
    });
    (message, status, reason, retry)
}

/// What the key's shape says when a key is refused: the other Google provider takes it.
fn key_hint(ctx: &ErrCtx) -> &'static str {
    match (ctx.slug, ctx.vertex_key) {
        ("google-ai-studio", true) => " This is a Vertex AI Express key (it starts with AQ.): use it with google-vertex.",
        ("google-vertex", false) => " Vertex AI Express takes a key that starts with AQ. (an AI Studio key starts with AIza: use google-ai-studio).",
        _ => "",
    }
}

fn map_http_error(status: u16, retry_after: Option<&str>, body: &str, ctx: &ErrCtx) -> LlmError {
    let (message, gstatus, reason, retry) = parse_google_error(body);
    let message = if message.trim().is_empty() { format!("HTTP {status}") } else { message };
    let lower = message.to_ascii_lowercase();
    let bad_key = reason.as_deref() == Some("API_KEY_INVALID") || lower.contains("api key not valid") || lower.contains("api_key_invalid");
    match status {
        400 if bad_key => LlmError::Unauthorized(format!("{} rejected the API key: {message}.{}", ctx.name, key_hint(ctx))),
        400 if lower.contains("exceeds the maximum number of tokens") || lower.contains("input token count") || lower.contains("too many tokens") => LlmError::ContextOverflow(message),
        401 => {
            let extra = if lower.contains("api keys are not supported") { " This endpoint needs an OAuth token, not an API key." } else { "" };
            LlmError::Unauthorized(format!("{} rejected the API key (401): {message}.{extra}{}", ctx.name, key_hint(ctx)))
        }
        403 => LlmError::Http {
            status,
            body: format!(
                "{} refused the request (403): {message}. The key was read; its Google Cloud project may not have this API enabled, an organization policy may block model `{}`, or the key may be restricted to other APIs.{}",
                ctx.name,
                ctx.model,
                key_hint(ctx)
            ),
        },
        404 => {
            let known = if ctx.slug == "google-vertex" { format!(" Models known to work with a Vertex AI Express key: {}.", VERTEX_EXPRESS_MODELS.join(", ")) } else { String::new() };
            LlmError::Http { status, body: format!("Model `{}` is not available to this key on {} (404: {message}).{known}", ctx.model, ctx.name) }
        }
        429 => {
            let header = retry_after.and_then(|h| h.trim().parse::<f64>().ok()).filter(|s| s.is_finite() && *s >= 0.0).map(|s| (s * 1000.0).min(3_600_000.0) as u64);
            LlmError::RateLimited { message: format!("{} (429): {message}", ctx.name), retry_after_ms: header.or(retry).or_else(|| errors::retry_hint_ms(&message)) }
        }
        _ => {
            let shown = match gstatus {
                Some(s) if !message.contains(s.as_str()) => format!("{s}: {message}"),
                _ => message,
            };
            LlmError::Http { status, body: truncate_chars(&shown, 4000) }
        }
    }
}

// ───────────────────────────────── streaming ─────────────────────────────────

struct GeminiMapper {
    store: Arc<Mutex<SigStore>>,
    session: String,
    media: MediaCollector,
    calls: Vec<CallSig>,
    /// The last signature on a part that is not a call (a turn without calls carries it on its last part).
    text_sig: Option<String>,
    text: String,
    text_overflow: bool,
    usage: Option<Usage>,
    finish_reason: Option<String>,
    finish_message: Option<String>,
    emitted: bool,
    finished: bool,
}

impl GeminiMapper {
    fn new(store: Arc<Mutex<SigStore>>, session: String) -> Self {
        Self {
            store,
            session,
            media: MediaCollector::new(),
            calls: Vec::new(),
            text_sig: None,
            text: String::new(),
            text_overflow: false,
            usage: None,
            finish_reason: None,
            finish_message: None,
            emitted: false,
            finished: false,
        }
    }

    fn text_delta(&mut self, t: &str, out: &mut Vec<LlmResult<ChatEvent>>) {
        if t.is_empty() {
            return;
        }
        self.emitted = true;
        self.media.note_text();
        if self.text.len().saturating_add(t.len()) > TEXT_HASH_CAP {
            self.text_overflow = true;
        } else {
            self.text.push_str(t);
        }
        out.push(Ok(ChatEvent::TextDelta { text: t.to_string() }));
    }

    fn part(&mut self, part: &Value, out: &mut Vec<LlmResult<ChatEvent>>) {
        let thought = part.get("thought").and_then(Value::as_bool).unwrap_or(false);
        let sig = part.get("thoughtSignature").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
        if let Some(fc) = part.get("functionCall") {
            let name = fc.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
            let given = fc.get("id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty() && s.len() <= 256);
            let google_id = given.is_some();
            let id = given.map(str::to_string).unwrap_or_else(own_call_id);
            let arguments = match fc.get("args") {
                Some(a @ Value::Object(_)) => a.to_string(),
                Some(Value::Null) | None => "{}".into(),
                Some(other) => other.to_string(),
            };
            if arguments.len() > TOOL_ARGS_CAP {
                self.finished = true;
                out.push(Err(LlmError::Protocol("a tool call's arguments are larger than Malachite accepts".into())));
                return;
            }
            self.calls.push(CallSig { id: id.clone(), sig, google_id });
            self.emitted = true;
            out.push(Ok(ChatEvent::ToolCall { call_id: id, name, arguments }));
            return;
        }
        if sig.is_some() && !thought {
            self.text_sig = sig;
        }
        if let Some(t) = part.get("text").and_then(Value::as_str) {
            if thought {
                if !t.is_empty() {
                    out.push(Ok(ChatEvent::ReasoningDelta { text: t.to_string() }));
                }
            } else {
                self.text_delta(t, out);
            }
        }
        if let Some(data) = part.get("inlineData").or_else(|| part.get("inline_data")) {
            if thought {
                return; // a draft image the model thought with, not its answer
            }
            let mime = data.get("mimeType").or_else(|| data.get("mime_type")).and_then(Value::as_str).unwrap_or_default().to_ascii_lowercase();
            let Some(b64) = data.get("data").and_then(Value::as_str) else { return };
            if mime.starts_with("audio/") {
                self.media.audio(&json!({"data": b64}), true, out);
            } else {
                // Sniffed, never believed: anything that is not an image is refused with a note.
                self.media.images(&json!({"b64_json": b64}), out);
            }
            self.emitted = true;
        }
        if let Some(uri) = part.get("fileData").and_then(|f| f.get("fileUri")).and_then(Value::as_str) {
            // Never fetched by the daemon; shown as an address.
            self.media.images(&json!({"url": uri}), out);
        }
    }

    fn finish(&mut self, out: &mut Vec<LlmResult<ChatEvent>>) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.media.finish(out);
        let text_sig = if self.calls.is_empty() && !self.text_overflow { self.text_sig.take().map(|s| (text_hash(&self.text), s)) } else { None };
        if text_sig.is_some() || !self.calls.is_empty() {
            self.store.lock().unwrap_or_else(|p| p.into_inner()).record(&self.session, self.calls.clone(), text_sig);
        }
        let reason = self.finish_reason.clone().unwrap_or_else(|| "STOP".into());
        let detail = self.finish_message.as_deref().map(|m| format!(": {}", truncate_chars(m, 500))).unwrap_or_default();
        let stop = if !self.calls.is_empty() {
            StopReason::ToolUse
        } else {
            match reason.as_str() {
                "STOP" | "FINISH_REASON_UNSPECIFIED" => StopReason::EndTurn,
                "MAX_TOKENS" => StopReason::MaxTokens,
                "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL" | "TOO_MANY_TOOL_CALLS" => {
                    out.push(Ok(ChatEvent::TextDelta { text: format!("\n[The model wrote a tool call Google could not use ({reason}){detail}]\n") }));
                    StopReason::Other
                }
                "NO_IMAGE" => {
                    out.push(Ok(ChatEvent::TextDelta { text: format!("\n[The model made no image (NO_IMAGE){detail}]\n") }));
                    StopReason::Other
                }
                other => {
                    out.push(Ok(ChatEvent::TextDelta { text: format!("\n[Google stopped the answer ({other}){detail}]\n") }));
                    StopReason::Other
                }
            }
        };
        if let Some(u) = self.usage.take() {
            out.push(Ok(ChatEvent::Usage(u)));
        }
        out.push(Ok(ChatEvent::Done { stop }));
    }
}

fn usage_of(u: &Value) -> Usage {
    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    Usage {
        input_tokens: n("promptTokenCount").saturating_add(n("toolUsePromptTokenCount")),
        output_tokens: n("candidatesTokenCount").saturating_add(n("thoughtsTokenCount")),
        cached_tokens: n("cachedContentTokenCount"),
    }
}

impl EventMapper for GeminiMapper {
    fn on_event(&mut self, ev: &SseEvent, out: &mut Vec<LlmResult<ChatEvent>>) {
        if self.finished {
            return;
        }
        let Ok(v) = serde_json::from_str::<Value>(&ev.data) else { return };
        if let Some(err) = v.get("error").filter(|e| e.is_object()) {
            let status = err.get("code").and_then(Value::as_u64).and_then(|c| u16::try_from(c).ok()).unwrap_or(500);
            self.finished = true;
            let ctx = ErrCtx { slug: "", name: "Google", model: "", vertex_key: false };
            out.push(Err(map_http_error(status, None, &json!({"error": err}).to_string(), &ctx)));
            return;
        }
        if let Some(u) = v.get("usageMetadata").filter(|u| u.is_object()) {
            self.usage = Some(usage_of(u));
        }
        let candidate = v.get("candidates").and_then(Value::as_array).and_then(|c| c.first());
        if candidate.is_none()
            && let Some(block) = v.get("promptFeedback").and_then(|f| f.get("blockReason")).and_then(Value::as_str)
        {
            let msg = v.get("promptFeedback").and_then(|f| f.get("blockReasonMessage")).and_then(Value::as_str).map(|m| format!(": {}", truncate_chars(m, 500))).unwrap_or_default();
            self.finished = true;
            out.push(Err(LlmError::Other(format!("Google refused the prompt ({block}){msg}"))));
            return;
        }
        let Some(c) = candidate else { return };
        if let Some(parts) = c.get("content").and_then(|c| c.get("parts")).and_then(Value::as_array) {
            for p in parts {
                self.part(p, out);
                if self.finished {
                    return;
                }
            }
        }
        if let Some(r) = c.get("finishReason").and_then(Value::as_str) {
            self.finish_reason = Some(r.to_string());
        }
        if let Some(m) = c.get("finishMessage").and_then(Value::as_str) {
            self.finish_message = Some(m.to_string());
        }
    }

    fn on_eof(&mut self, out: &mut Vec<LlmResult<ChatEvent>>) {
        if self.finished {
            return;
        }
        if self.finish_reason.is_some() {
            self.finish(out);
        } else {
            self.finished = true;
            out.push(Err(LlmError::Transport("the response ended before it was complete".into())));
        }
    }
}

// ───────────────────────────────── tests ─────────────────────────────────

pub mod service_usage;
pub mod vertex;
pub use vertex::{VERTEX_MODELS, test_sign_in};

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_vertex;
