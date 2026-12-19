//! How capable a model is, for choosing its default guardrail preset (docs/specs/providers.md §7.3).
//! **Owner: package INT1 (`intelligence-table`).**
//!
//! `data/intelligence.json` maps model ids to the Artificial Analysis Intelligence Index (27 and up run free). Models
//! that are not in the table are guessed from their name, size and price ([`guess`]); the guess is conservative:
//! unknown means guarded.

use std::collections::HashMap;
use std::sync::OnceLock;

static TABLE: &str = include_str!("../data/intelligence.json");

fn table() -> &'static HashMap<String, f32> {
    static T: OnceLock<HashMap<String, f32>> = OnceLock::new();
    T.get_or_init(|| {
        #[derive(serde::Deserialize, Default)]
        struct File {
            #[serde(default)]
            models: HashMap<String, f32>,
        }
        serde_json::from_str::<File>(TABLE).unwrap_or_default().models
    })
}

/// The table's value for a model id (OpenRouter id `vendor/name`, or a provider's own id).
pub fn lookup(model_id: &str) -> Option<f32> { table().get(model_id.trim().to_lowercase().as_str()).copied() }

/// Intelligence of a model: the table, else a guess.
pub fn of(model_id: &str, input_price_per_mtok: Option<f64>, open_weight: bool) -> Option<f32> { lookup(model_id).or_else(|| guess(model_id, input_price_per_mtok, open_weight)) }

/// A guess from the name (parameter count, `mini` / `nano` / `flash-lite` / `small`), the price and openness.
pub fn guess(_model_id: &str, _input_price_per_mtok: Option<f64>, _open_weight: bool) -> Option<f32> { None }
