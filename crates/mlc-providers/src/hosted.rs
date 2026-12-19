//! A provider of the catalog reached with its own key (docs/specs/providers.md §3.3). **Owner: package P2
//! (`hosted-backend`).**
//!
//! One backend type serves every row with a `direct` API of style `open_ai_chat`: base URL, auth header, model list
//! path and reasoning dialect come from the row. Chat bodies are built by [`crate::compat::build_request_body`] and
//! then given the dialect's reasoning fields. The model list is the provider's own `/models` (cached for a few
//! minutes), with capabilities matched against the OpenRouter catalog.

use futures::stream::BoxStream;
use mlc_auth::AuthManager;
use mlc_llm::{Backend, ChatBackend, ChatEvent, ChatRequest, LlmError, LlmResult};
use mlc_protocol::providers::ProviderEntry;
use mlc_protocol::{ModelInfo, ProviderId};

pub struct HostedChat {
    entry: &'static ProviderEntry,
    #[allow(dead_code)]
    auth: AuthManager,
}

impl HostedChat {
    pub fn new(entry: &'static ProviderEntry, auth: AuthManager) -> Self { Self { entry, auth } }
}

/// The backend for a catalog row, or `None` when the row has no direct chat API Malachite can speak.
pub fn backend(auth: &AuthManager, entry: &'static ProviderEntry) -> Option<Backend> {
    let direct = entry.direct.as_ref()?;
    match direct.api {
        mlc_protocol::providers::ApiStyle::OpenAiChat => Some(Backend::Chat(std::sync::Arc::new(HostedChat::new(entry, auth.clone())))),
        mlc_protocol::providers::ApiStyle::AnthropicMessages => crate::anthropic::backend(auth, entry),
    }
}

#[async_trait::async_trait]
impl ChatBackend for HostedChat {
    fn provider(&self) -> ProviderId { ProviderId::from_slug(&self.entry.slug) }

    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(Vec::new()) }

    async fn stream(&self, _req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
        Err(LlmError::Other(format!("{} is not implemented yet", self.entry.name)))
    }
}
