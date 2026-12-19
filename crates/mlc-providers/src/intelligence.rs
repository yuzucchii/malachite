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

/// The table's value for a model id (OpenRouter id `vendor/name`, or a provider's own id). A routing tag after a colon
/// (`:batch`, `:free`, `:tee`) does not change what the model is, so it is ignored when the tagged id is not listed.
pub fn lookup(model_id: &str) -> Option<f32> {
    let id = model_id.trim().to_lowercase();
    let t = table();
    t.get(id.as_str()).or_else(|| id.split_once(':').and_then(|(base, _)| t.get(base))).copied()
}

/// Intelligence of a model: the table, else a guess.
pub fn of(model_id: &str, input_price_per_mtok: Option<f64>, open_weight: bool) -> Option<f32> { lookup(model_id).or_else(|| guess(model_id, input_price_per_mtok, open_weight)) }

/// Scores of the name signals. A small signal stays under the free threshold (27) and, because signals are combined with
/// `min`, nothing else can lift the result above it.
const SMALL: f32 = 18.0;
const MIDDLE: f32 = 25.0;
const HIGH: f32 = 30.0;
/// Under this input price (USD per million tokens) a model is cheap, which says it is small.
const CHEAP_PRICE: f64 = 0.30;

/// Words in a model name that mean "small". Matched as whole tokens (`gpt-5-mini`), plus the substrings below.
const SMALL_TOKENS: &[&str] = &["nano", "mini", "lite", "small", "tiny", "micro", "haiku", "lightning", "edge"];
/// Substrings that mean small even when glued to other text (`gpt5mini`, `ministral`, `minicpm`).
const SMALL_SUBSTRINGS: &[&str] = &["nano", "mini", "lite", "small", "tiny", "micro"];
const MIDDLE_TOKENS: &[&str] = &["medium", "flash", "sonnet"];
const HIGH_TOKENS: &[&str] = &["large", "max", "pro", "opus", "ultra", "terra", "sol"];

/// A guess from the name (parameter count, `mini` / `nano` / `flash-lite` / `small`), the price and openness.
///
/// Conservative on purpose: every signal found is combined with `min`, so one hint of "small" (a size word, a parameter
/// count under 30B, a price under $0.30) keeps the result under 27 whatever else the name says. `None` when nothing in
/// the name or price says anything (unknown means guarded). Open-weight models lose two points on the "big name" and
/// "big price" signals, so a price alone never makes an open model free.
pub fn guess(model_id: &str, input_price_per_mtok: Option<f64>, open_weight: bool) -> Option<f32> {
    // Untrusted text: bound the work, and look only at the model's own name.
    let lower: String = model_id.trim().chars().take(200).flat_map(char::to_lowercase).collect();
    let name = lower.rsplit('/').next().unwrap_or("");
    let name = name.split(':').next().unwrap_or("");
    let tokens: Vec<&str> = name.split(|c: char| !c.is_ascii_alphanumeric() && c != '.').filter(|t| !t.is_empty()).collect();
    let has = |words: &[&str]| tokens.iter().any(|t| words.contains(t));

    let mut signals: Vec<f32> = Vec::new();

    // "gemini" contains "mini"; it is not a small-model word.
    let without_gemini = name.replace("gemini", "");
    let small_named = has(SMALL_TOKENS) || SMALL_SUBSTRINGS.iter().any(|w| without_gemini.contains(w)) || tokens.iter().any(|t| t.starts_with("ministral") || t.starts_with("minicpm"));
    if small_named {
        signals.push(SMALL);
    }

    let open_penalty = if open_weight { 2.0 } else { 0.0 };
    if has(HIGH_TOKENS) {
        signals.push(HIGH - open_penalty);
    } else if has(MIDDLE_TOKENS) {
        signals.push(MIDDLE);
    }

    if let Some(effective_b) = effective_params_b(&tokens) {
        signals.push(score_for_params(effective_b));
    }

    if let Some(price) = input_price_per_mtok.filter(|p| p.is_finite() && *p > 0.0) {
        // A price of 0 is a promotion or a free tier, not a statement about the model, so it is skipped above.
        if price < CHEAP_PRICE {
            signals.push(20.0);
        } else if price >= 3.0 {
            signals.push(28.0 - open_penalty);
        } else if price >= 1.0 {
            signals.push(MIDDLE);
        }
    }

    signals.into_iter().reduce(f32::min)
}

/// Parameter count in billions that the name suggests: the plain count (`27b`, `2.4t`, `e4b`), or for a mixture of
/// experts (`235b-a22b`) the geometric mean of total and active, a common stand-in for how big it behaves.
fn effective_params_b(tokens: &[&str]) -> Option<f64> {
    let mut total: Option<f64> = None;
    let mut active: Option<f64> = None;
    for t in tokens {
        if let Some(v) = t.strip_prefix('a').and_then(count_b) {
            active = Some(active.map_or(v, |a: f64| a.max(v)));
        } else if let Some(v) = t.strip_prefix('e').and_then(count_b).or_else(|| count_b(t)) {
            total = Some(total.map_or(v, |a: f64| a.max(v)));
        }
    }
    match (total, active) {
        (Some(t), Some(a)) if a > 0.0 && a < t => Some((t * a).sqrt()),
        (Some(t), _) => Some(t),
        // Only an active count (`a3b` alone) says nothing reliable about the total.
        (None, _) => None,
    }
}

/// `27b` -> 27.0, `2.4t` -> 2400.0, `1.7b` -> 1.7. Anything else (including absurd sizes) is not a parameter count.
fn count_b(t: &str) -> Option<f64> {
    if t.len() > 8 {
        return None;
    }
    let (digits, unit) = t.split_at(t.len().checked_sub(1)?);
    let mult = match unit {
        "b" => 1.0,
        "t" => 1000.0,
        _ => return None,
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit() || b == b'.') || digits.starts_with('.') || digits.ends_with('.') {
        return None;
    }
    let v: f64 = digits.parse().ok()?;
    let v = v * mult;
    (v.is_finite() && v > 0.0).then_some(v)
}

/// Size alone is a weak hint: only a very large model reaches the free threshold. Measured against the table, a 70B or a
/// 30B-A3B model is nowhere near 27.
fn score_for_params(b: f64) -> f32 {
    if b < 4.0 {
        8.0
    } else if b < 10.0 {
        12.0
    } else if b < 30.0 {
        18.0
    } else if b < 100.0 {
        24.0
    } else {
        28.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_is_parsed_and_lowercase() {
        let t = table();
        assert!(t.len() >= 30, "the embedded table did not parse: {} entries", t.len());
        for (k, v) in t {
            assert_eq!(k, &k.to_lowercase(), "key {k} is not lowercase");
            assert!(k == k.trim() && !k.is_empty());
            assert!(v.is_finite() && *v > 0.0 && *v < 100.0, "{k}: {v}");
        }
    }

    #[test]
    fn lookup_matches_vendor_prefixed_bare_and_tagged_ids() {
        let full = lookup("openai/gpt-6.1-terra").expect("in the table");
        assert_eq!(lookup("gpt-6.1-terra"), Some(full));
        assert_eq!(lookup("  OpenAI/GPT-6.1-Terra:batch "), Some(full));
        assert_eq!(lookup("openai/gpt-6.1-terra-pro:batch"), None);
        assert_eq!(lookup("nobody/never-heard-of-it"), None);
    }

    #[test]
    fn small_names_stay_guarded() {
        for id in [
            "openai/gpt-5-mini",
            "openai/gpt-5-nano",
            "google/gemini-3.1-flash-lite",
            "mistralai/mistral-small-2603",
            "mistralai/ministral-14b-2512",
            "anthropic/claude-haiku-9",
            "qwen/qwen3.5-9b",
            "qwen/qwen3.5-27b",
            "meta-llama/llama-3.2-3b-instruct",
            "qwen/qwen3-30b-a3b",
            "google/gemma-4-26b-a4b-it",
            "somebody/tiny-pro-max",
            "somebody/gpt5mini-ultra",
        ] {
            // Even a premium price must not lift a model that names itself small.
            for price in [None, Some(0.1), Some(20.0)] {
                let g = guess(id, price, false).unwrap_or_else(|| panic!("{id} should be guessed"));
                assert!(g < 27.0, "{id} at {price:?} guessed {g}");
            }
        }
    }

    #[test]
    fn flagship_names_reach_the_free_threshold() {
        for id in ["anthropic/claude-opus-9", "openai/gpt-9-pro", "nvidia/nemotron-9-ultra-550b-a55b", "google/gemini-9-pro-preview", "mistralai/mistral-large-9", "openai/gpt-9-sol", "somebody/model-max"] {
            assert!(guess(id, None, false).is_some_and(|g| g >= 27.0), "{id}");
        }
        // Gemini is not a "mini" model.
        assert!(guess("google/gemini-9-pro", Some(4.0), false).is_some_and(|g| g >= 27.0));
        // A big price alone is enough for a closed model, not for an open one.
        assert!(guess("somebody/model-x", Some(5.0), false).is_some_and(|g| g >= 27.0));
        assert!(guess("somebody/model-x", Some(5.0), true).is_some_and(|g| g < 27.0));
    }

    #[test]
    fn middle_and_param_only_names_are_guarded_but_known() {
        assert_eq!(guess("google/gemini-9-flash", None, false), Some(MIDDLE));
        assert_eq!(guess("anthropic/claude-sonnet-9", None, false), Some(MIDDLE));
        // A 235B mixture with 22B active behaves like a ~70B model: guarded.
        assert!(guess("qwen/qwen3-235b-a22b-2507", None, true).is_some_and(|g| g < 27.0));
        // A 550B/55B mixture is big enough.
        assert!(guess("nvidia/x-550b-a55b", None, true).is_some_and(|g| g >= 27.0));
    }

    #[test]
    fn cheap_means_small_and_unknown_is_none() {
        assert!(guess("somebody/model-x", Some(0.15), false).is_some_and(|g| g < 27.0));
        assert_eq!(guess("somebody/model-x", None, false), None);
        assert_eq!(guess("somebody/model-x", Some(0.0), true), None);
        assert_eq!(guess("somebody/model-x", Some(f64::NAN), false), None);
        assert_eq!(guess("", None, false), None);
        // A free-tier suffix is not a size signal, and the vendor part is not looked at ("pro" vendor, "max" vendor).
        assert_eq!(guess("max/model-x:free", None, false), None);
    }

    #[test]
    fn hostile_ids_do_not_panic() {
        let long = "9".repeat(5000) + "b";
        let _ = guess(&long, Some(f64::INFINITY), true);
        for id in ["....b", "-b-t-", "a-b", "e", "1e999b", "\u{0}\u{1F600}b", ".5b", "5.b", "99999999999t"] {
            let _ = guess(id, Some(-1.0), false);
            let _ = lookup(id);
        }
    }

    #[test]
    fn of_prefers_the_table() {
        let v = lookup("anthropic/claude-haiku-5.5").expect("in the table");
        // The name says "haiku" and the price says cheap; the table wins.
        assert_eq!(of("anthropic/claude-haiku-5.5", Some(0.1), false), Some(v));
    }
}
