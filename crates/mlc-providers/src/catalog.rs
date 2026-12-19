//! The OpenRouter model catalog (docs/specs/providers.md §4). **Owner: package P4 (`model-catalog`).**
//!
//! The binary embeds `data/openrouter-models.json` (written by `script/gen-catalog.py`). This module parses it,
//! turns rows into `ModelInfo` with capabilities, and (P4) layers a cached/refreshed copy on top, and matches a
//! provider's own model ids to catalog rows so effort levels are known for direct providers too.

use mlc_protocol::{ModelCaps, ModelInfo, ModelPrice, ProviderId, ReasoningCaps};
use serde::Deserialize;
use std::sync::OnceLock;

static SNAPSHOT: &str = include_str!("../data/openrouter-models.json");

#[derive(Clone, Debug, Default, Deserialize)]
pub struct RawReasoning {
    #[serde(default)]
    pub supported: bool,
    #[serde(default)]
    pub mandatory: bool,
    #[serde(default)]
    pub default_enabled: Option<bool>,
    #[serde(default)]
    pub efforts: Vec<String>,
    #[serde(default)]
    pub default_effort: Option<String>,
    #[serde(default)]
    pub max_tokens: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct RawPrice {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
}

/// One row of the catalog.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct CatalogModel {
    pub id: String,
    pub name: String,
    pub vendor: String,
    #[serde(default)]
    pub context: u32,
    #[serde(default)]
    pub max_out: Option<u32>,
    #[serde(default, rename = "in")]
    pub input: Vec<String>,
    #[serde(default, rename = "out")]
    pub output: Vec<String>,
    #[serde(default)]
    pub tools: bool,
    #[serde(default)]
    pub reasoning: RawReasoning,
    #[serde(default)]
    pub price: Option<RawPrice>,
    #[serde(default)]
    pub open: bool,
    #[serde(default)]
    pub created: Option<u64>,
    #[serde(default)]
    pub expires: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Snapshot {
    #[serde(default)]
    snapshot_ms: u64,
    #[serde(default)]
    models: Vec<CatalogModel>,
}

/// The parsed catalog.
#[derive(Debug, Default)]
pub struct Catalog {
    pub snapshot_ms: u64,
    pub models: Vec<CatalogModel>,
}

impl Catalog {
    /// The snapshot compiled into the binary.
    pub fn embedded() -> &'static Catalog {
        static C: OnceLock<Catalog> = OnceLock::new();
        C.get_or_init(|| {
            let s: Snapshot = serde_json::from_str(SNAPSHOT).unwrap_or_default();
            Catalog { snapshot_ms: s.snapshot_ms, models: s.models }
        })
    }

    pub fn get(&self, id: &str) -> Option<&CatalogModel> { self.models.iter().find(|m| m.id == id) }
}

impl CatalogModel {
    /// Capabilities of this row.
    pub fn caps(&self) -> ModelCaps {
        let r = &self.reasoning;
        ModelCaps {
            reasoning: ReasoningCaps::from_levels(r.supported, r.mandatory, r.default_enabled, &r.efforts, r.default_effort.as_deref(), r.max_tokens),
            tools: Some(self.tools),
            vision: self.input.iter().any(|m| m == "image"),
            max_output: self.max_out,
            price: self.price.as_ref().map(|p| ModelPrice { input: p.input, output: p.output, cache_read: p.cache_read }),
            vendor: Some(self.vendor.clone()),
            intelligence: None,
            fast: None,
            open_weight: self.open,
        }
    }

    /// As a model of `provider` (the id is OpenRouter's).
    pub fn to_info(&self, provider: &ProviderId) -> ModelInfo {
        let caps = self.caps();
        ModelInfo {
            provider: provider.clone(),
            id: self.id.clone(),
            display_name: self.name.clone(),
            context_window: self.context,
            supports_reasoning: caps.reasoning.supported,
            caps,
        }
    }
}

/// Every OpenRouter model as `ModelInfo` of `ProviderId::OpenRouter` (text output only: what an agent can use).
pub fn openrouter_models() -> Vec<ModelInfo> {
    Catalog::embedded().models.iter().filter(|m| m.output.iter().any(|o| o == "text")).map(|m| m.to_info(&ProviderId::OpenRouter)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_embedded_snapshot_parses_and_carries_effort_levels() {
        let c = Catalog::embedded();
        assert!(c.models.len() > 300, "{} models", c.models.len());
        let withl = c.models.iter().filter(|m| !m.caps().reasoning.efforts.is_empty()).count();
        assert!(withl > 100, "only {withl} models with effort levels");
        assert!(openrouter_models().iter().all(|m| m.provider == ProviderId::OpenRouter));
    }
}
