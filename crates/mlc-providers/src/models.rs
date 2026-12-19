//! Known model ids, in one table per provider. Users may type any id; unknown
//! ids get [`DEFAULT_CONTEXT_WINDOW`].

use crate::catalog::{Catalog, CatalogModel};
use mlc_protocol::{FastCaps, FastKind, ModelCaps, ModelInfo, ProviderId, ReasoningCaps};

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
    rows.iter().map(|row| info_of(provider, row)).collect()
}

/// Info for any id: from the table if known, else a generic entry (for xAI the exact OpenRouter row, when
/// there is one, supplies the capabilities).
pub fn lookup(provider: &ProviderId, rows: &[ModelRow], id: &str) -> ModelInfo {
    if let Some(row) = rows.iter().find(|r| r.0 == id) {
        return info_of(provider, row);
    }
    let caps = if *provider == ProviderId::Xai { catalog_caps("x-ai", id).unwrap_or_default() } else { ModelCaps::default() };
    ModelInfo {
        provider: provider.clone(),
        id: id.to_string(),
        display_name: id.to_string(),
        context_window: DEFAULT_CONTEXT_WINDOW,
        supports_reasoning: caps.reasoning.supported,
        caps,
    }
}

fn info_of(provider: &ProviderId, (id, name, ctx, reasons): &ModelRow) -> ModelInfo {
    let caps = match provider {
        ProviderId::OpenAi => openai_caps(id),
        ProviderId::Xai => xai_caps(id, *reasons),
        _ => ModelCaps::default(),
    };
    ModelInfo { provider: provider.clone(), id: id.to_string(), display_name: name.to_string(), context_window: *ctx, supports_reasoning: *reasons, caps }
}

/// The capabilities OpenRouter's snapshot has for `<vendor>/<id>` (price, vision, tools, output cap).
fn catalog_caps(vendor: &str, id: &str) -> Option<ModelCaps> { Catalog::embedded().get(&format!("{vendor}/{id}")).map(CatalogModel::caps) }

// ───────────────────────────── ChatGPT (Codex) models ─────────────────────────────

/// What the ChatGPT backend serves per model, from `codex-rs/models-manager/models.json` (December 2026):
/// (id, default effort, strongest level, priority-tier note). The levels run from `low` up to the strongest one.
/// The backend's own lists are used rather than OpenRouter's: they stop at these levels and have no "none", so
/// "thinking off" is not offered (it would be a guess against a subscription backend we cannot try).
/// Codex also lists `ultra` and `persistent`; those turn on Codex's own task delegation and are not offered.
const CODEX_ROWS: &[(&str, &str, &str, &str)] = &[
    ("gpt-6.3-astra", "low", "max", "About 2x faster, uses more of your limit"),
    ("gpt-6.2-sol", "low", "max", "About 2x faster, uses more of your limit"),
    ("gpt-6.2-astra", "low", "max", "About 2x faster, uses more of your limit"),
    ("gpt-6.1-sol", "low", "max", "About 2x faster, uses more of your limit"),
    ("gpt-6.1-terra", "medium", "max", "About 1.5x faster"),
    ("gpt-6-astra", "low", "max", "About 2x faster, uses more of your limit"),
    ("gpt-6-sol", "medium", "max", "About 1.5x faster"),
    ("gpt-6-luna", "medium", "max", "About 1.5x faster"),
    ("gpt-5.6-sol", "low", "max", "About 1.5x faster, uses more of your limit"),
    ("gpt-5.6-terra", "medium", "max", "About 1.5x faster, uses more of your limit"),
    ("gpt-5.6-luna", "medium", "max", "About 1.5x faster, uses more of your limit"),
    ("gpt-5.5", "medium", "xhigh", "About 1.5x faster, uses more of your limit"),
];

/// Levels of an unlisted ChatGPT model id: the three every OpenAI reasoning model takes.
const GENERIC_OPENAI_LEVELS: [&str; 3] = ["low", "medium", "high"];

fn levels_up_to(top: &str) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    for l in ["low", "medium", "high", "xhigh", "max"] {
        v.push(l.to_string());
        if l == top {
            break;
        }
    }
    v
}

/// Capabilities of a ChatGPT-backend model. An id that is not in the table (users may type any id) is assumed to
/// reason at the three common levels, with no fast tier and nothing else known.
pub fn openai_caps(id: &str) -> ModelCaps {
    let Some((_, default, top, note)) = CODEX_ROWS.iter().find(|r| r.0 == id) else {
        return ModelCaps {
            reasoning: ReasoningCaps {
                supported: true,
                mandatory: true,
                default_enabled: true,
                efforts: GENERIC_OPENAI_LEVELS.iter().map(|l| l.to_string()).collect(),
                default_effort: Some("medium".into()),
                budget_tokens: false,
                can_disable: false,
            },
            vendor: Some("openai".into()),
            ..ModelCaps::default()
        };
    };
    let mut caps = catalog_caps("openai", id).unwrap_or_default();
    caps.reasoning = ReasoningCaps {
        supported: true,
        mandatory: true,
        default_enabled: true,
        efforts: levels_up_to(top),
        default_effort: Some((*default).to_string()),
        budget_tokens: false,
        can_disable: false,
    };
    // The agent loop needs tool calling; every row of the Codex list has it.
    caps.tools = Some(true);
    caps.vendor = Some("openai".into());
    caps.fast = Some(FastCaps { kind: FastKind::ServiceTier, note: Some((*note).to_string()) });
    caps
}

// ───────────────────────────────────── xAI models ─────────────────────────────────────

/// Capabilities of an xAI row: OpenRouter's `x-ai/<id>` row when it has one (levels, price, vision). The two dated
/// grok-4.20 ids are not OpenRouter rows (its `grok-4.20` row merges both); they are the reasoning and the
/// non-reasoning variant, priced like `x-ai/grok-4.20`, and neither lists effort levels, so none is sent.
fn xai_caps(id: &str, reasons: bool) -> ModelCaps {
    if let Some(c) = catalog_caps("x-ai", id) {
        return c;
    }
    let mut caps = catalog_caps("x-ai", "grok-4.20").unwrap_or_default();
    caps.reasoning = if reasons {
        ReasoningCaps { supported: true, mandatory: true, default_enabled: true, ..ReasoningCaps::default() }
    } else {
        ReasoningCaps::none()
    };
    caps.tools = Some(true);
    caps.vendor = Some("x-ai".into());
    caps
}

pub fn openai_models() -> Vec<ModelInfo> { to_infos(&ProviderId::OpenAi, OPENAI_MODELS) }
pub fn xai_models() -> Vec<ModelInfo> { to_infos(&ProviderId::Xai, XAI_MODELS) }
pub fn default_openai_model() -> &'static str { OPENAI_MODELS[0].0 }
pub fn default_xai_model() -> &'static str { XAI_MODELS[0].0 }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_openrouter_backed_row_is_found_in_the_snapshot() {
        // A renamed or dropped snapshot row would silently lose price and vision for the row.
        for (id, ..) in OPENAI_MODELS {
            assert!(catalog_caps("openai", id).is_some(), "openai/{id}");
        }
        for (id, ..) in XAI_MODELS.iter().filter(|r| !r.0.starts_with("grok-4.20")) {
            assert!(catalog_caps("x-ai", id).is_some(), "x-ai/{id}");
        }
        for (id, ..) in OPENAI_MODELS {
            assert!(CODEX_ROWS.iter().any(|r| r.0 == *id), "{id} has no Codex row");
        }
    }

    #[test]
    fn xai_rows_carry_levels_only_where_the_snapshot_lists_them() {
        let by = |id: &str| xai_models().into_iter().find(|m| m.id == id).unwrap();
        assert_eq!(by("grok-4.7").caps.reasoning.efforts, ["low", "medium", "high", "xhigh"]);
        assert!(by("grok-4.3").caps.reasoning.can_disable);
        assert!(by("grok-4.20-0309-reasoning").caps.reasoning.supported && by("grok-4.20-0309-reasoning").caps.reasoning.efforts.is_empty());
        let plain = by("grok-4.20-0309-non-reasoning");
        assert!(!plain.caps.reasoning.supported && !plain.supports_reasoning);
        assert!(plain.caps.price.is_some());
    }

    #[test]
    fn an_unlisted_xai_id_takes_the_exact_openrouter_row_or_nothing() {
        let known = lookup(&ProviderId::Xai, &[], "grok-4.20-multi-agent");
        assert!(known.caps.reasoning.supported && known.caps.tools == Some(false));
        let unknown = lookup(&ProviderId::Xai, &[], "grok-nowhere");
        assert_eq!(unknown.caps, ModelCaps::default());
        assert_eq!(unknown.context_window, DEFAULT_CONTEXT_WINDOW);
    }
}
