//! OpenRouter as a [`ChatBackend`] (docs/specs/providers.md §3.2). **Owner: package P1 (`openrouter-backend`).**
//!
//! `POST https://openrouter.ai/api/v1/chat/completions`, streaming, key from the auth manager
//! (`ProviderId::OpenRouter`; slot pinned by `ChatRequest::extras.key`). Reasoning goes in OpenRouter's unified
//! `reasoning` object (effort / enabled / exclude) after [`mlc_protocol::ReasoningCaps::resolve`]; provider routing
//! from `extras.route`; fast mode as `provider.sort = "throughput"`; prompt caching markers when `extras.cache`.

use futures::stream::BoxStream;
use mlc_auth::AuthManager;
use mlc_llm::{ChatBackend, ChatEvent, ChatRequest, LlmError, LlmResult};
use mlc_protocol::{ModelInfo, ProviderId};

pub struct OpenRouterChat {
    #[allow(dead_code)]
    auth: AuthManager,
}

impl OpenRouterChat {
    pub fn new(auth: AuthManager) -> Self { Self { auth } }
}

#[async_trait::async_trait]
impl ChatBackend for OpenRouterChat {
    fn provider(&self) -> ProviderId { ProviderId::OpenRouter }

    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(crate::catalog::openrouter_models()) }

    async fn stream(&self, _req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> { Err(LlmError::Other("OpenRouter is not implemented yet".into())) }
}
