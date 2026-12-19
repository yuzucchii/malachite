//! Anthropic's Messages API with an API key (docs/specs/providers.md §3.4). **Owner: package P3
//! (`anthropic-backend`).**
//!
//! `POST {base}/messages` with `x-api-key` and `anthropic-version`, streaming SSE (`message_start`,
//! `content_block_*`, `message_delta`): text, thinking (with signatures, replayed on the next request) and
//! `tool_use` blocks, mapped to [`mlc_llm::ChatEvent`]. Effort and thinking per [`mlc_protocol::ReasoningCaps`].
//! This is a normal API-key provider (`hosted:anthropic`); the claude CLI stays the default for Anthropic models
//! and nothing here touches subscription tokens.

use futures::stream::BoxStream;
use mlc_auth::AuthManager;
use mlc_llm::{Backend, ChatBackend, ChatEvent, ChatRequest, LlmError, LlmResult};
use mlc_protocol::providers::ProviderEntry;
use mlc_protocol::{ModelInfo, ProviderId};

pub struct AnthropicChat {
    entry: &'static ProviderEntry,
    #[allow(dead_code)]
    auth: AuthManager,
}

pub fn backend(auth: &AuthManager, entry: &'static ProviderEntry) -> Option<Backend> {
    Some(Backend::Chat(std::sync::Arc::new(AnthropicChat { entry, auth: auth.clone() })))
}

#[async_trait::async_trait]
impl ChatBackend for AnthropicChat {
    fn provider(&self) -> ProviderId { ProviderId::from_slug(&self.entry.slug) }

    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(Vec::new()) }

    async fn stream(&self, _req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
        Err(LlmError::Other("the Anthropic API backend is not implemented yet".into()))
    }
}
