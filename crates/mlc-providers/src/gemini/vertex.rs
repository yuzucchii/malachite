//! Standard Vertex AI with the person's Google sign-in (`hosted:google-cloud`, docs/specs/gemini.md §4).
//! **Owner: package P3 (providers).**
//!
//! The wire format is the one [`super::GeminiChat`] already speaks; only the target differs (G7):
//!
//! * URL `{base}/projects/{project}/locations/{location}/publishers/google/models/{model}:streamGenerateContent?alt=sse`.
//!   `{base}` is the row's, or the setting `base_url` (https, or http to this machine). Location `global` is the host
//!   `aiplatform.googleapis.com`, a region `r` the host `r-aiplatform.googleapis.com`.
//! * Headers: `Authorization: Bearer <access token>` from [`mlc_auth::GoogleAdc`], `x-goog-user-project: <quota
//!   project>`.
//! * Location: setting `location`, else `GOOGLE_CLOUD_LOCATION`, else `global` (G8). A 404 in `global` is tried once
//!   more at the fallback region (setting `fallback_location`, default `us-central1`), and the model is remembered
//!   as regional for an hour.
//! * 401: the token is refreshed once ([`mlc_auth::GoogleAdc::force_refresh`]) and the request sent again.
//! * Google's 403s and 404s become sentences that say what to do ([`map_vertex_error`]).
//! * The model list is Vertex's `v1beta1` publisher list, filtered to `gemini-*` chat and image models, with the
//!   curated [`VERTEX_MODELS`] when it cannot be read (G10).
//!
//! The 429 retries ([`Retry`]) are shared with the two key rows (G9): up to 3 retries before the first byte, waiting
//! Google's `Retry-After` / `RetryInfo` when given, else 2 s, 4 s, 8 s with ±25 % jitter, never past 45 s in all.
//!
//! Tokens never go into a log line or an error: errors are built from Google's JSON with the token scrubbed.

use super::{DirectApi, ErrCtx, GeminiChat, clean_model_id, is_chat_model, join_url, map_http_error, model_info, parse_google_error, read_capped, truncate_chars, url_encode};
use crate::hosted::scrub;
use mlc_auth::google_adc::{ENV_LOCATION, SIGN_IN_COMMAND};
use mlc_auth::{AuthError, AuthManager, GoogleAdc, GoogleCredential};
use mlc_llm::{LlmError, LlmResult};
use mlc_protocol::ModelInfo;
use mlc_protocol::providers::ProviderEntry;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The models listed when Vertex's own list cannot be read: the Express list (checked live 2026-12-19) plus
/// `gemini-3.1-pro` and `gemini-nano-banana-3` (checked live 2026-12-20: it answers on `global` with an image). A
/// signed-in provider never shows an empty list.
pub const VERTEX_MODELS: &[&str] =
    &["gemini-3.8-flash", "gemini-3.5-flash", "gemini-3.1-pro", "gemini-nano-banana-3", "gemini-3.1-flash-image", "gemini-2.5-flash-image"];

/// The location used when nothing else is set (G8).
pub const DEFAULT_LOCATION: &str = "global";
/// The region a model not served in `global` is tried at, when the setting is unset.
pub const DEFAULT_FALLBACK_LOCATION: &str = "us-central1";
/// Google's global API host; a region `r` is `r-aiplatform.googleapis.com`.
const GLOBAL_HOST: &str = "aiplatform.googleapis.com";
/// A model that was not served in `global` goes to the fallback region directly for this long.
const REGIONAL_TTL: Duration = Duration::from_secs(3600);
/// Model list pages asked for and followed.
const LIST_PAGE_SIZE: u32 = 200;
const LIST_MAX_PAGES: usize = 10;
const LIST_BODY_CAP: usize = 8 * 1024 * 1024;

/// 429s retried before the first byte, at most.
pub const MAX_RATE_RETRIES: u32 = 3;
/// The waits of one request together never pass this; a longer wait goes to the agent loop's own handling.
pub const RATE_WAIT_BUDGET: Duration = Duration::from_secs(45);
/// Backoff when Google gives no delay: 2 s, 4 s, 8 s (±25 %).
const BACKOFF_BASE: Duration = Duration::from_secs(2);

/// Said when Vertex refuses the token twice.
pub const SIGN_IN_REFUSED: &str = "Your Google sign-in was refused. Run `agents-cli login -i` again.";

// ───────────────────────────── target ─────────────────────────────

/// How a [`GeminiChat`] reaches Google: a key in a header (`google-ai-studio`, `google-vertex`) or the Google sign-in
/// on standard Vertex AI (`google-cloud`, a row whose `credentials` is `google_adc`).
pub(super) enum Target {
    ApiKey,
    Vertex(Vertex),
}

impl Target {
    pub(super) fn of(entry: &ProviderEntry) -> Self { if entry.uses_google_adc() { Target::Vertex(Vertex::default()) } else { Target::ApiKey } }
}

/// State of the Vertex target: the models found not to be served in `global`.
#[derive(Default)]
pub(super) struct Vertex {
    regional: Mutex<HashMap<String, Instant>>,
}

/// One request's address and credentials.
pub(super) struct VertexCall {
    pub url: String,
    pub cred: GoogleCredential,
    pub location: String,
    /// The location the person chose (or `global`): a 404 there may be retried at the fallback.
    pub configured: String,
    pub fallback: String,
}

impl Vertex {
    fn is_regional(&self, model: &str) -> bool {
        let mut map = self.regional.lock().unwrap_or_else(|p| p.into_inner());
        map.retain(|_, at| at.elapsed() < REGIONAL_TTL);
        map.contains_key(model)
    }

    /// Remembers that `model` is not served in `global`.
    pub(super) fn remember_regional(&self, model: &str) {
        let mut map = self.regional.lock().unwrap_or_else(|p| p.into_inner());
        if map.len() > 256 {
            map.clear();
        }
        map.insert(model.to_string(), Instant::now());
    }

    /// The credential and URL for `model`. `rejected`: the token Vertex answered 401 to (refreshed first).
    /// `at_fallback`: go to the fallback region.
    pub(super) async fn prepare(&self, auth: &AuthManager, direct: &DirectApi, model: &str, rejected: Option<&str>, at_fallback: bool) -> LlmResult<VertexCall> {
        let adc = auth.google_adc();
        let cred = match rejected {
            Some(t) => adc.force_refresh(t).await,
            None => adc.credential().await,
        }
        .map_err(auth_error)?;
        let configured = location(&adc);
        let fallback = fallback_location(&adc);
        let location = if configured == DEFAULT_LOCATION && (at_fallback || self.is_regional(model)) { fallback.clone() } else { configured.clone() };
        let path = direct.chat_path.as_deref().unwrap_or("/projects/{project}/locations/{location}/publishers/google/models/{model}:streamGenerateContent?alt=sse");
        let url = chat_url(&base_url(&adc, direct), path, &cred.project, &location, model);
        Ok(VertexCall { url, cred, location, configured, fallback })
    }
}

/// An [`AuthError`] of the sign-in in plain words.
pub(super) fn auth_error(e: AuthError) -> LlmError {
    match e {
        AuthError::NotSignedIn(_) | AuthError::NotConfigured(_) => {
            LlmError::Unauthorized(format!("Google Cloud is signed out. Sign in with `{SIGN_IN_COMMAND}` or `gcloud auth application-default login`."))
        }
        AuthError::Unauthorized(m) => LlmError::Unauthorized(m),
        AuthError::Config(m) | AuthError::Other(m) => LlmError::Other(m),
        AuthError::Transport(m) => LlmError::Transport(m),
        other => LlmError::Other(other.to_string()),
    }
}

// ───────────────────────────── addresses ─────────────────────────────

/// `global` or a region id (`us-central1`): lowercase letters, digits and hyphens. Anything else could change the
/// host, so it is refused.
fn valid_location(l: &str) -> bool { !l.is_empty() && l.len() <= 40 && l.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') && !l.starts_with('-') }

fn checked_location(v: Option<String>, what: &str) -> Option<String> {
    let v = v?;
    if valid_location(&v) {
        Some(v)
    } else {
        tracing::warn!("{what} `{}` is not a Google Cloud location; ignored", truncate_chars(&v, 40));
        None
    }
}

/// The location: setting `location`, else `GOOGLE_CLOUD_LOCATION`, else `global` (G8).
pub fn location(adc: &GoogleAdc) -> String {
    checked_location(adc.setting("location"), "the location setting")
        .or_else(|| checked_location(adc.google_env(ENV_LOCATION), ENV_LOCATION))
        .unwrap_or_else(|| DEFAULT_LOCATION.into())
}

/// The region tried when a model is not served in `global`: setting `fallback_location`, else `us-central1`.
pub fn fallback_location(adc: &GoogleAdc) -> String {
    checked_location(adc.setting("fallback_location"), "the fallback_location setting").filter(|l| l != DEFAULT_LOCATION).unwrap_or_else(|| DEFAULT_FALLBACK_LOCATION.into())
}

/// Is `url` https, or http to this machine?
fn allowed_base(url: &str) -> bool {
    match reqwest::Url::parse(url) {
        Ok(u) => u.scheme() == "https" || (u.scheme() == "http" && matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))),
        Err(_) => false,
    }
}

/// The API root: setting `base_url` (https, or http to this machine), else the row's.
fn base_url(adc: &GoogleAdc, direct: &DirectApi) -> String {
    match adc.setting("base_url") {
        Some(b) if allowed_base(&b) => b,
        Some(_) => {
            tracing::warn!("the google-cloud base_url setting is ignored: only https or http to this machine");
            direct.base_url.clone()
        }
        None => direct.base_url.clone(),
    }
}

/// `base` with the host of `location`: Google's global host for `global`, `r-aiplatform.googleapis.com` for a region
/// `r`. A base on another host (a test server, a proxy) is left as it is.
pub(super) fn base_for_location(base: &str, location: &str) -> String {
    let Ok(mut url) = reqwest::Url::parse(base) else { return base.to_string() };
    let Some(host) = url.host_str().map(str::to_string) else { return base.to_string() };
    let google = host == GLOBAL_HOST || host.strip_suffix(GLOBAL_HOST).is_some_and(|p| p.ends_with('-') && valid_location(p.trim_end_matches('-')));
    if !google {
        return base.to_string();
    }
    let want = if location == DEFAULT_LOCATION { GLOBAL_HOST.to_string() } else { format!("{location}-{GLOBAL_HOST}") };
    if url.set_host(Some(&want)).is_err() {
        return base.to_string();
    }
    url.to_string().trim_end_matches('/').to_string()
}

/// The full URL of a model call: `{base for location}` + `path` with `{project}`, `{location}` and `{model}` filled.
pub(super) fn chat_url(base: &str, path: &str, project: &str, location: &str, model: &str) -> String {
    let path = path.replace("{project}", &url_encode(project)).replace("{location}", location).replace("{model}", model);
    join_url(&base_for_location(base, location), &path)
}

/// `v1beta1` root of the same host as `base` (`…/v1` → `…/v1beta1`).
fn beta_root(base: &str) -> String {
    let b = base.trim_end_matches('/');
    let b = b.strip_suffix("/v1").or_else(|| b.strip_suffix("/v1beta1")).unwrap_or(b);
    format!("{b}/v1beta1")
}

// ───────────────────────────── 429 retries ─────────────────────────────

/// Waits between retries. The real clock sleeps; under `cfg(test)` the waits are only recorded, so tests check them
/// without waiting.
pub(super) struct Clock {
    pub(super) waits: Mutex<Vec<Duration>>,
    real: bool,
}

impl Default for Clock {
    fn default() -> Self { Self { waits: Mutex::new(Vec::new()), real: !cfg!(test) } }
}

impl Clock {
    pub(super) async fn sleep(&self, d: Duration) {
        self.waits.lock().unwrap_or_else(|p| p.into_inner()).push(d);
        if self.real {
            tokio::time::sleep(d).await;
        }
    }
}

/// The retry budget of one request (G9).
pub(super) struct Retry {
    pub(super) retries: u32,
    waited: Duration,
    seed: u64,
}

impl Default for Retry {
    fn default() -> Self { Self::new() }
}

impl Retry {
    pub(super) fn new() -> Self {
        let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0x9E37_79B9) | 1;
        Self { retries: 0, waited: Duration::ZERO, seed }
    }

    fn jitter(&mut self) -> f64 {
        // xorshift: enough to spread retries of agents that hit the limit together.
        let mut x = self.seed;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.seed = x;
        0.75 + (x % 10_001) as f64 / 10_000.0 * 0.5
    }

    /// The wait before the next retry, or `Err(wait)` when there is no retry left or the wait would pass the budget
    /// (`wait` is what the caller should wait before trying again). `hint`: Google's delay.
    pub(super) fn next(&mut self, hint: Option<Duration>) -> Result<Duration, Duration> {
        let wait = match hint {
            Some(h) => h,
            None => BACKOFF_BASE.saturating_mul(1 << self.retries.min(8)).mul_f64(self.jitter()),
        };
        if self.retries >= MAX_RATE_RETRIES || self.waited.saturating_add(wait) > RATE_WAIT_BUDGET {
            return Err(wait);
        }
        self.retries += 1;
        self.waited += wait;
        Ok(wait)
    }
}

// ───────────────────────────── errors ─────────────────────────────

/// What a Vertex error sentence needs.
pub(super) struct VertexCtx<'a> {
    pub name: &'a str,
    pub model: &'a str,
    pub project: &'a str,
    pub location: &'a str,
    /// 429s retried before this answer.
    pub retries: u32,
}

/// `(reason, service)` of the first `ErrorInfo` in a Google error body.
fn error_info(body: &str) -> (Option<String>, Option<String>) {
    let Ok(v) = serde_json::from_str::<Value>(body) else { return (None, None) };
    let v = v.as_array().and_then(|a| a.first()).cloned().unwrap_or(v);
    let details = v.get("error").unwrap_or(&v).get("details").and_then(Value::as_array).cloned().unwrap_or_default();
    let info = details.iter().find(|d| d.get("reason").is_some());
    let reason = info.and_then(|d| d.get("reason")).and_then(Value::as_str).map(str::to_string);
    let service = info
        .and_then(|d| d.get("metadata"))
        .and_then(|m| m.get("service").or_else(|| m.get("serviceName")))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 100 && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')))
        .map(str::to_string);
    (reason, service)
}

/// The models to name when one is not available.
fn known_models() -> String { VERTEX_MODELS.join(", ") }

/// A Vertex AI error in plain words (§4): the API switched off, billing, roles, a model not served, a busy 429.
/// Anything else goes to the shared Gemini mapper.
pub(super) fn map_vertex_error(status: u16, retry_after: Option<&str>, body: &str, ctx: &VertexCtx) -> LlmError {
    let (message, _gstatus, _reason, _retry) = parse_google_error(body);
    let (reason, service) = error_info(body);
    let lower = message.to_ascii_lowercase();
    let reason = reason.as_deref().unwrap_or("");
    let p = ctx.project;
    match status {
        401 => LlmError::Unauthorized(SIGN_IN_REFUSED.into()),
        403 if reason == "SERVICE_DISABLED" || lower.contains("has not been used in project") || lower.contains("it is disabled") => {
            let service = service.unwrap_or_else(|| GLOBAL_HOST.to_string());
            let api = if service == GLOBAL_HOST { "The Vertex AI API".to_string() } else { format!("The API {service}") };
            LlmError::Http { status, body: format!("{api} is off in project {p}. Turn it on: https://console.cloud.google.com/apis/library/{service}?project={}", url_encode(p)) }
        }
        403 if reason == "USER_PROJECT_DENIED" || lower.contains("serviceusage.services.use") => {
            LlmError::Http { status, body: format!("Your account may not bill project {p}. Ask for the Service Usage Consumer role, or pick another project.") }
        }
        403 if reason == "BILLING_DISABLED" || lower.contains("billing") => LlmError::Http { status, body: format!("Billing is off for project {p}.") },
        403 if reason == "IAM_PERMISSION_DENIED" || lower.contains("aiplatform.endpoints.predict") => {
            LlmError::Http { status, body: format!("Your account lacks the Vertex AI User role (roles/aiplatform.user) in project {p}.") }
        }
        403 => LlmError::Http { status, body: format!("Google Cloud refused the request in project {p} (403): {}", truncate_chars(&message, 2000)) },
        404 => LlmError::Http {
            status,
            body: format!("`{}` is not available in {} for project {p}. Models known to work: {}.", ctx.model, ctx.location, known_models()),
        },
        429 => {
            let hint = match map_http_error(429, retry_after, body, &ErrCtx { slug: "", name: ctx.name, model: ctx.model, vertex_key: false }) {
                LlmError::RateLimited { retry_after_ms, .. } => retry_after_ms,
                _ => None,
            };
            rate_limited(ctx.retries, hint)
        }
        _ => map_http_error(status, retry_after, body, &ErrCtx { slug: "google-cloud", name: ctx.name, model: ctx.model, vertex_key: false }),
    }
}

/// The 429 that is left after the retries.
pub(super) fn rate_limited(retries: u32, retry_after_ms: Option<u64>) -> LlmError {
    let message = match retries {
        0 => "Google's shared capacity is busy (429).".to_string(),
        1 => "Google's shared capacity is busy (429). Malachite retried once.".to_string(),
        n => format!("Google's shared capacity is busy (429). Malachite retried {n} times."),
    };
    LlmError::RateLimited { message, retry_after_ms }
}

// ───────────────────────────── model list ─────────────────────────────

/// The curated list as model infos.
pub(super) fn curated(entry: &ProviderEntry) -> Vec<ModelInfo> { VERTEX_MODELS.iter().map(|id| model_info(entry, id, None)).collect() }

/// One page of `GET v1beta1/publishers/google/models`: `{"publisherModels":[{"name":"publishers/google/models/x",
/// ...}],"nextPageToken":...}`. Keeps `gemini-*` ids that can chat or make images; drops speech, embeddings, live
/// audio, and `imagen-*` / `veo-*` (they use `:predict`).
pub(super) fn parse_publisher_models(entry: &ProviderEntry, text: &str) -> (Vec<ModelInfo>, Option<String>) {
    let Ok(v) = serde_json::from_str::<Value>(text) else { return (Vec::new(), None) };
    let Some(items) = v.get("publisherModels").and_then(Value::as_array) else { return (Vec::new(), None) };
    let mut out = Vec::new();
    for item in items.iter().take(2000) {
        let Some(raw) = item.get("name").and_then(Value::as_str) else { continue };
        let raw = raw.rsplit('/').next().unwrap_or(raw);
        let raw = raw.split('@').next().unwrap_or(raw);
        let Some(id) = clean_model_id(raw) else { continue };
        if !id.to_ascii_lowercase().starts_with("gemini-") || !is_chat_model(&id) {
            continue;
        }
        out.push(model_info(entry, &id, None));
    }
    let next = v.get("nextPageToken").and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_string);
    (out, next)
}

impl GeminiChat {
    /// Vertex's model list: the global host, then the fallback region's. `Err` when neither answers.
    pub(super) async fn vertex_models(&self, direct: &DirectApi) -> LlmResult<Vec<ModelInfo>> {
        let adc = self.auth.google_adc();
        let cred = adc.credential().await.map_err(auth_error)?;
        let base = base_url(&adc, direct);
        let global = base_for_location(&base, DEFAULT_LOCATION);
        let mut roots = vec![beta_root(&global)];
        let regional = base_for_location(&base, &fallback_location(&adc));
        if regional != global {
            roots.push(beta_root(&regional));
        }
        let mut last = LlmError::Other("no model list".into());
        for root in roots {
            match self.vertex_list_from(&root, &cred).await {
                Ok(list) => return Ok(list),
                Err(e) => {
                    tracing::debug!(error = %e, "Vertex AI model list unavailable here");
                    last = e;
                }
            }
        }
        Err(last)
    }

    async fn vertex_list_from(&self, root: &str, cred: &GoogleCredential) -> LlmResult<Vec<ModelInfo>> {
        let mut out: Vec<ModelInfo> = Vec::new();
        let mut seen = HashSet::new();
        let mut page_token: Option<String> = None;
        for _ in 0..LIST_MAX_PAGES {
            let mut url = format!("{root}/publishers/google/models?pageSize={LIST_PAGE_SIZE}");
            if let Some(t) = &page_token {
                url.push_str("&pageToken=");
                url.push_str(&url_encode(t));
            }
            let resp = self
                .http
                .get(&url)
                .bearer_auth(&cred.token)
                .header("x-goog-user-project", cred.quota_project.as_str())
                .timeout(Duration::from_secs(15))
                .send()
                .await
                .map_err(|e| LlmError::Transport(scrub(&e.to_string(), &cred.token)))?;
            let status = resp.status();
            if !status.is_success() {
                return Err(LlmError::Http { status: status.as_u16(), body: String::new() });
            }
            let text = read_capped(resp, LIST_BODY_CAP, &cred.token).await?;
            let (page, next) = parse_publisher_models(self.entry, &text);
            out.extend(page.into_iter().filter(|m| seen.insert(m.id.clone())));
            match next {
                Some(n) if page_token.as_deref() != Some(n.as_str()) => page_token = Some(n),
                _ => break,
            }
        }
        Ok(out)
    }
}

// ───────────────────────────── test sign-in ─────────────────────────────

const COUNT_TOKENS_PATH: &str = "/projects/{project}/locations/{location}/publishers/google/models/{model}:countTokens";

/// "Test sign-in" for a row that signs in with Google (`TestKey` on `google-cloud`): a token (refreshed when the one in memory is
/// old), then a free `countTokens` call on the first chat model. The answer is a sentence to show; nothing is stored.
pub async fn test_sign_in(auth: &AuthManager, entry: &'static ProviderEntry) -> LlmResult<String> {
    let chat = GeminiChat::new(entry, auth.clone());
    let direct = chat.direct()?;
    let Target::Vertex(v) = &chat.target else { return Err(LlmError::Other(format!("{} does not sign in with Google", entry.name))) };
    let model = VERTEX_MODELS.iter().copied().find(|m| !super::image_id(m)).unwrap_or("gemini-3.5-flash");
    let call = v.prepare(auth, direct, model, None, false).await?;
    let adc = auth.google_adc();
    let url = chat_url(&base_url(&adc, direct), COUNT_TOKENS_PATH, &call.cred.project, &call.location, model);
    let resp = chat
        .http
        .post(&url)
        .bearer_auth(&call.cred.token)
        .header("x-goog-user-project", call.cred.quota_project.as_str())
        .json(&json!({"contents":[{"role":"user","parts":[{"text":"Hello"}]}]}))
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| LlmError::Transport(scrub(&e.to_string(), &call.cred.token)))?;
    let status = resp.status();
    let retry = resp.headers().get("retry-after").and_then(|h| h.to_str().ok()).map(str::to_string);
    let text = read_capped(resp, 64 * 1024, &call.cred.token).await.unwrap_or_default();
    if !status.is_success() {
        let ctx = VertexCtx { name: &entry.name, model, project: &call.cred.project, location: &call.location, retries: 0 };
        return Err(map_vertex_error(status.as_u16(), retry.as_deref(), &text, &ctx));
    }
    Ok(format!("Signed in as {} · project {}. Vertex AI answered in {} ({model}).", call.cred.account, call.cred.project, call.location))
}
