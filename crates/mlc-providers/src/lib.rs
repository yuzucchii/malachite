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

/// Longest silence of a provider before the request is given up on: from sending it to the first header, and between two
/// reads. Without it a server that accepts and never answers holds the turn for good. Twice the limit of a running
/// stream ([`sse::STREAM_IDLE_TIMEOUT`]), as an answer that is no stream (an image) is silent until it is whole.
pub(crate) const SILENCE_LIMIT: Duration = Duration::from_secs(600);

pub(crate) fn http_client() -> reqwest::Client { http_client_with(SILENCE_LIMIT) }

pub(crate) fn http_client_with(silence: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(silence)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_server_that_accepts_and_never_answers_is_given_up_on() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", l.local_addr().unwrap());
        let held = tokio::spawn(async move {
            let sock = l.accept().await;
            tokio::time::sleep(Duration::from_secs(60)).await;
            drop(sock);
        });
        let ask = http_client_with(Duration::from_millis(200)).post(&url).body("{}").send();
        let e = tokio::time::timeout(Duration::from_secs(20), ask).await.expect("given up on").unwrap_err();
        assert!(e.is_timeout(), "{e:?}");
        held.abort();
    }
}
