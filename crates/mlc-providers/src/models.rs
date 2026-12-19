//! Known model ids, in one table per provider. Users may type any id; unknown
//! ids get [`DEFAULT_CONTEXT_WINDOW`].

use crate::catalog::{self, Catalog, CatalogModel};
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
    let caps = match provider {
        ProviderId::Xai => catalog_caps("x-ai", id).map(xai_route).unwrap_or_default(),
        _ => ModelCaps::default(),
    };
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

/// The capabilities OpenRouter's catalog has for `<vendor>/<id>` (price, vision, tools, output cap, parameters), from
/// the catalog in use: the refreshed one once the daemon has it, else the snapshot in the binary.
fn catalog_caps(vendor: &str, id: &str) -> Option<ModelCaps> { catalog_caps_in(&catalog::current(), vendor, id) }

fn catalog_caps_in(catalog: &Catalog, vendor: &str, id: &str) -> Option<ModelCaps> { catalog.get(&format!("{vendor}/{id}")).map(CatalogModel::caps) }

fn strings(list: &[&str]) -> Vec<String> { list.iter().map(|s| s.to_string()).collect() }

// ───────────────────────────── ChatGPT (Codex) models ─────────────────────────────

/// What the ChatGPT backend serves per model, from `codex-rs/models-manager/models.json` (December 2026):
/// (id, default effort, strongest level, priority-tier note, what it reads). The levels run from `low` up to the
/// strongest one. The backend's own lists are used rather than OpenRouter's: they stop at these levels and have no
/// "none", so "thinking off" is not offered (it would be a guess against a subscription backend we cannot try).
/// Codex also lists `ultra` and `persistent`; those turn on Codex's own task delegation and are not offered.
const CODEX_ROWS: &[(&str, &str, &str, &str, &[&str])] = &[
    ("gpt-6.3-astra", "low", "max", "About 2x faster, uses more of your limit", &CODEX_READS_AUDIO),
    ("gpt-6.2-sol", "low", "max", "About 2x faster, uses more of your limit", &CODEX_READS),
    ("gpt-6.2-astra", "low", "max", "About 2x faster, uses more of your limit", &CODEX_READS),
    ("gpt-6.1-sol", "low", "max", "About 2x faster, uses more of your limit", &CODEX_READS),
    ("gpt-6.1-terra", "medium", "max", "About 1.5x faster", &CODEX_READS),
    ("gpt-6-astra", "low", "max", "About 2x faster, uses more of your limit", &CODEX_READS),
    ("gpt-6-sol", "medium", "max", "About 1.5x faster", &CODEX_READS),
    ("gpt-6-luna", "medium", "max", "About 1.5x faster", &CODEX_READS),
    ("gpt-5.6-sol", "low", "max", "About 1.5x faster, uses more of your limit", &CODEX_READS),
    ("gpt-5.6-terra", "medium", "max", "About 1.5x faster, uses more of your limit", &CODEX_READS),
    ("gpt-5.6-luna", "medium", "max", "About 1.5x faster, uses more of your limit", &CODEX_READS),
    ("gpt-5.5", "medium", "xhigh", "About 1.5x faster, uses more of your limit", &CODEX_READS),
];

/// What a listed ChatGPT model reads: images (Codex's `models.json` `input_modalities` for every listed model) and
/// PDFs (the Responses API's `input_file`, developers.openai.com/api/docs/guides/file-inputs).
const CODEX_READS: [&str; 3] = ["text", "image", "file"];
/// gpt-6.3-astra also takes audio (`models.json`). The ChatGPT route does not send audio (`capability::carries`), so
/// audio still goes through a helper; the model fact is kept true to what the model is.
const CODEX_READS_AUDIO: [&str; 4] = ["text", "image", "file", "audio"];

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
    let Some((_, default, top, note, reads)) = CODEX_ROWS.iter().find(|r| r.0 == id) else {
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
    // This route's own table, not OpenRouter's row: it is what the ChatGPT backend takes.
    caps.input_modalities = strings(reads);
    caps.output_modalities = strings(&["text"]);
    caps.vision = true;
    caps
}

// ───────────────────────────────────── xAI models ─────────────────────────────────────

/// What xAI's Chat Completions API reads besides text: images (`image_url` parts,
/// docs.grok.com/docs/guides/image-understanding). Files go only through xAI's Responses API
/// (docs.grok.com/docs/guides/files), which Malachite's xAI backend does not use, so an OpenRouter row's `file`
/// (OpenRouter parses PDFs itself) does not hold here.
const XAI_READS: [&str; 2] = ["text", "image"];

/// An OpenRouter `x-ai/...` row as it holds on xAI's own API: inputs limited to what that route takes.
fn xai_route(mut caps: ModelCaps) -> ModelCaps {
    caps.input_modalities.retain(|m| XAI_READS.contains(&m.as_str()));
    caps.vision = caps.input_modalities.iter().any(|m| m == "image");
    caps
}

/// Capabilities of an xAI row: OpenRouter's `x-ai/<id>` row when it has one (levels, price, parameters). The two
/// dated grok-4.20 ids are not OpenRouter rows (its `grok-4.20` row merges both); they are the reasoning and the
/// non-reasoning variant, priced like `x-ai/grok-4.20`, and neither lists effort levels, so none is sent. Every
/// listed Grok reads images ([`XAI_READS`]).
fn xai_caps(id: &str, reasons: bool) -> ModelCaps {
    let mut caps = match catalog_caps("x-ai", id) {
        Some(c) => c,
        None => {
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
    };
    caps.input_modalities = strings(&XAI_READS);
    caps.output_modalities = strings(&["text"]);
    caps.vision = true;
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
        // A renamed or dropped row of the snapshot the binary ships would silently lose price, levels and parameters
        // for the row until the first refresh.
        let shipped = Catalog::embedded();
        for (id, ..) in OPENAI_MODELS {
            assert!(catalog_caps_in(shipped, "openai", id).is_some(), "openai/{id}");
        }
        for (id, ..) in XAI_MODELS.iter().filter(|r| !r.0.starts_with("grok-4.20")) {
            assert!(catalog_caps_in(shipped, "x-ai", id).is_some(), "x-ai/{id}");
        }
        assert!(catalog_caps_in(shipped, "x-ai", "grok-4.20").is_some(), "the row the dated grok-4.20 ids borrow");
        for (id, ..) in OPENAI_MODELS {
            assert!(CODEX_ROWS.iter().any(|r| r.0 == *id), "{id} has no Codex row");
        }
    }

    fn resolved(m: &ModelInfo) -> mlc_protocol::ResolvedCapabilities {
        let services = mlc_protocol::HarnessServices { file_text: true, ..Default::default() };
        mlc_protocol::capability::resolve(&m.provider, &m.caps, &services)
    }

    #[test]
    fn chatgpt_rows_read_images_and_pdfs_natively() {
        use mlc_protocol::Capability as C;
        for m in openai_models() {
            assert!(m.caps.vision, "{}", m.id);
            assert_eq!(m.caps.output_modalities, ["text"], "{}", m.id);
            let r = resolved(&m);
            assert!(r.is_native(C::ImageIn) && r.is_native(C::FileIn), "{}: {r:?}", m.id);
            assert!(!r.is_native(C::AudioIn), "{}: the ChatGPT route sends no audio", m.id);
        }
        let astra = openai_caps("gpt-6.3-astra");
        assert_eq!(astra.input_modalities, ["text", "image", "file", "audio"]);
        assert_eq!(openai_caps("gpt-6.2-sol").input_modalities, ["text", "image", "file"]);
        let facts = mlc_protocol::capability::model_facts(&ProviderId::OpenAi, &astra);
        assert_eq!(facts.has(C::AudioIn), Some(true));
        // Structured output comes from the catalog row's parameters.
        let shipped = catalog_caps_in(Catalog::embedded(), "openai", "gpt-6.3-astra").unwrap();
        assert_eq!(shipped.native.has(C::StructuredOutput), Some(true), "the shipped snapshot lists structured_outputs for it");
        // An id nobody listed stays unknown rather than guessed.
        let unknown = openai_caps("gpt-unlisted");
        assert!(unknown.input_modalities.is_empty() && !unknown.vision);
    }

    #[test]
    fn xai_rows_read_images_but_not_files_on_chat_completions() {
        use mlc_protocol::Capability as C;
        for m in xai_models() {
            assert_eq!((m.caps.input_modalities.as_slice(), m.caps.vision), (["text".to_string(), "image".to_string()].as_slice(), true), "{}", m.id);
            let r = resolved(&m);
            assert!(r.is_native(C::ImageIn), "{}", m.id);
            assert_eq!(r.get(C::FileIn).map(|i| i.resolution.tool()), Some(Some("read_file")), "{}: PDFs become text", m.id);
        }
        // An unlisted id with an OpenRouter row keeps only what this route takes.
        let multi = lookup(&ProviderId::Xai, &[], "grok-4.20-multi-agent");
        assert!(multi.caps.input_modalities.iter().all(|m| XAI_READS.contains(&m.as_str())), "{:?}", multi.caps.input_modalities);
        assert!(multi.caps.vision);
    }

    #[test]
    fn catalog_caps_follow_the_catalog_in_use() {
        let _one_at_a_time = catalog::TEST_CURRENT.lock().unwrap_or_else(|e| e.into_inner());
        let probe = CatalogModel {
            id: "x-ai/grok-current-probe".into(),
            name: "Probe".into(),
            vendor: "x-ai".into(),
            input: strings(&["text", "image", "file"]),
            output: strings(&["text"]),
            tools: true,
            params: strings(&["tools", "structured_outputs"]),
            ..Default::default()
        };
        assert!(lookup(&ProviderId::Xai, &[], "grok-current-probe").caps.tools.is_none(), "not in the shipped snapshot");
        let mut refreshed = Catalog::embedded().clone();
        refreshed.models.push(probe);
        catalog::set_current(refreshed);
        let got = lookup(&ProviderId::Xai, &[], "grok-current-probe").caps;
        catalog::set_current(Catalog::embedded().clone());
        assert_eq!(got.tools, Some(true), "a refreshed catalog reaches the direct rows");
        assert_eq!(got.input_modalities, ["text", "image"]);
        assert_eq!(got.native.has(mlc_protocol::Capability::StructuredOutput), Some(true));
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
