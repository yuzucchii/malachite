//! Known model ids, in one table per provider. Users may type any id; unknown
//! ids get [`DEFAULT_CONTEXT_WINDOW`].

use mlc_protocol::{ModelInfo, ProviderId};

pub const DEFAULT_CONTEXT_WINDOW: u32 = 128_000;

/// (id, display name, context window, supports reasoning)
pub type ModelRow = (&'static str, &'static str, u32, bool);

/// ChatGPT-subscription (Codex) models, from `codex-rs/models-manager/models.json`
/// (visibility "list"), December 2026. The first entry is the default.
pub const OPENAI_MODELS: &[ModelRow] = &[
    ("gpt-6.3-astra", "GPT-6.3 Astra", 272_000, true),
    ("gpt-6.2-sol", "GPT-6.2 Sol", 500_000, true),
    ("gpt-6.2-astra", "GPT-6.2 Astra", 272_000, true),
    ("gpt-6.1-sol", "GPT-6.1 Sol", 500_000, true),
    ("gpt-6.1-terra", "GPT-6.1 Terra", 500_000, true),
    ("gpt-6-astra", "GPT-6 Astra", 272_000, true),
    ("gpt-6-sol", "GPT-6 Sol", 272_000, true),
    ("gpt-6-luna", "GPT-6 Luna", 272_000, true),
    ("gpt-5.6-sol", "GPT-5.6 Sol", 272_000, true),
    ("gpt-5.6-terra", "GPT-5.6 Terra", 272_000, true),
    ("gpt-5.6-luna", "GPT-5.6 Luna", 272_000, true),
    ("gpt-5.5", "GPT-5.5", 272_000, true),
];

/// xAI models (docs.grok.com/docs/models, December 2026). The live list is
/// fetched from `/v1/models` when a key is available.
pub const XAI_MODELS: &[ModelRow] = &[
    ("grok-4.7", "Grok 4.7", 500_000, true),
    ("grok-4.6", "Grok 4.6", 500_000, true),
    ("grok-4.5", "Grok 4.5", 500_000, true),
    ("grok-4.3", "Grok 4.3", 1_000_000, true),
    ("grok-4.20-0309-reasoning", "Grok 4.20 Reasoning", 1_000_000, true),
    ("grok-4.20-0309-non-reasoning", "Grok 4.20", 1_000_000, false),
];

pub fn to_infos(provider: &ProviderId, rows: &[ModelRow]) -> Vec<ModelInfo> {
    rows.iter()
        .map(|(id, name, ctx, r)| ModelInfo { provider: provider.clone(), id: id.to_string(), display_name: name.to_string(), context_window: *ctx, supports_reasoning: *r, caps: Default::default() })
        .collect()
}

/// Info for any id: from the table if known, else a generic entry.
pub fn lookup(provider: &ProviderId, rows: &[ModelRow], id: &str) -> ModelInfo {
    rows.iter()
        .find(|r| r.0 == id)
        .map(|(id, name, ctx, r)| ModelInfo { provider: provider.clone(), id: id.to_string(), display_name: name.to_string(), context_window: *ctx, supports_reasoning: *r, caps: Default::default() })
        .unwrap_or_else(|| ModelInfo { provider: provider.clone(), id: id.to_string(), display_name: id.to_string(), context_window: DEFAULT_CONTEXT_WINDOW, supports_reasoning: false, caps: Default::default() })
}

pub fn openai_models() -> Vec<ModelInfo> { to_infos(&ProviderId::OpenAi, OPENAI_MODELS) }
pub fn xai_models() -> Vec<ModelInfo> { to_infos(&ProviderId::Xai, XAI_MODELS) }
pub fn default_openai_model() -> &'static str { OPENAI_MODELS[0].0 }
pub fn default_xai_model() -> &'static str { XAI_MODELS[0].0 }
