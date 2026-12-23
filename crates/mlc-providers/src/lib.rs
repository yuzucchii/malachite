//! # mlc-providers — `ChatBackend` implementations
//!
//! * [`OpenAiChat`]: ChatGPT subscription (Codex sign-in) → Responses API at
//!   `https://chatgpt.com/backend-api/codex/responses`, SSE, tool calls,
//!   encrypted reasoning items.
//! * [`OpenAiCompatChat`]: generic `/chat/completions` streaming, used for xAI
//!   and user-defined custom endpoints.
//! * [`registry`]: the backends the daemon registers.

pub mod anthropic;
pub mod capabilities;
pub mod catalog;
pub mod compat;
pub mod errors;
pub mod gemini;
pub mod hosted;
pub mod intelligence;
pub mod limits;
pub mod media_out;
pub mod models;
pub mod openai;
pub mod openrouter;
pub mod sse;

pub use capabilities::apply_overrides;
pub use compat::OpenAiCompatChat;
pub use openai::{InstructionsMode, OpenAiChat};
pub use openrouter::OpenRouterChat;

use mlc_auth::{AuthManager, ProviderAuthConfig};
use mlc_llm::Backend;
use mlc_protocol::{ModelInfo, ProviderId};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

pub(crate) fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .user_agent(concat!("malachite/", env!("CARGO_PKG_VERSION")))
        .build()
        .unwrap_or_default()
}

/// An id for a tool call the model gave none. A turn is many responses, and the results of all of them are found by id: it
/// must not come again in any of them.
pub(crate) fn own_call_id(prefix: &str) -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_micros() as u64).unwrap_or(0);
    format!("{prefix}{t:x}_{n}")
}

/// OpenAI (ChatGPT subscription), xAI and OpenRouter. Providers reached with their own key are
/// [`hosted::backend`]s, which the daemon creates for the catalog rows that have a key.
pub fn registry(auth: &AuthManager) -> Vec<Backend> {
    vec![
        Backend::Chat(Arc::new(OpenAiChat::new(auth.clone()))),
        Backend::Chat(Arc::new(OpenAiCompatChat::xai(auth.clone()))),
        Backend::Chat(Arc::new(OpenRouterChat::new(auth.clone()))),
    ]
}

/// A user-defined OpenAI-compatible endpoint (`ProviderId::Custom(name)`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CustomProviderConfig {
    pub name: String,
    /// API root containing `/chat/completions`, e.g. `http://localhost:11434/v1`.
    pub base_url: String,
    /// Env var with the API key (a key can also be stored with `AuthManager::set_api_key`).
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Known model ids (`/models` is also queried).
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub send_reasoning_effort: bool,
}

/// Registers the custom provider's auth config (API key / env) and builds its backend.
pub fn custom_backend(auth: &AuthManager, cfg: &CustomProviderConfig) -> Backend {
    let provider = ProviderId::Custom(cfg.name.clone());
    if auth.config(&provider).is_none() {
        auth.add_config(ProviderAuthConfig::api_key_only(provider.clone(), cfg.api_key_env.as_deref()));
    }
    let infos: Vec<ModelInfo> = cfg.models.iter().map(|m| models::lookup(&provider, &[], m)).collect();
    Backend::Chat(Arc::new(
        OpenAiCompatChat::new(provider, cfg.base_url.clone(), auth.clone()).with_models(infos).with_reasoning_effort(cfg.send_reasoning_effort),
    ))
}

/// [`registry`] plus one backend per custom provider.
pub fn registry_with_custom(auth: &AuthManager, custom: &[CustomProviderConfig]) -> Vec<Backend> {
    let mut v = registry(auth);
    v.extend(custom.iter().map(|c| custom_backend(auth, c)));
    v
}
