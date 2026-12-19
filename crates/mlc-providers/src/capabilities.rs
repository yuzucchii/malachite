//! Malachite's capability table (docs/specs/capabilities.md §3): facts about models that the catalog cannot give,
//! such as "Perplexity Sonar searches the web on every request". The table is `data/capabilities.json`, compiled
//! into the binary. Each row says which models it is about, the facts it sets, the page that backs them and the day
//! someone checked it.
//!
//! [`apply_overrides`] lays the rows that match a model over its `caps.native` with source
//! [`FactSource::Override`]: they replace catalog facts and guesses, never a fact from the provider's API or the
//! backend. The daemon applies them once, where every model list passes, so the UI, the CLI and tuning see the same
//! facts.

use crate::catalog::vendor_key;
use mlc_protocol::{Capability, FactSource, ModelInfo, NativeFact, ProviderId};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::OnceLock;

static TABLE: &str = include_str!("../data/capabilities.json");

const MAX_MATCH_LEN: usize = 128;
const MAX_VIA_LEN: usize = 64;
const MAX_URL_LEN: usize = 512;

/// One row of the table, checked.
#[derive(Clone, Debug, PartialEq)]
pub struct OverrideRow {
    pub matcher: ModelMatch,
    /// The facts the row sets, source [`FactSource::Override`], in [`Capability::ALL`] order.
    pub set: Vec<(Capability, NativeFact)>,
    /// The page that backs the facts.
    pub docs_url: String,
    /// The day someone checked the page (`YYYY-MM-DD`).
    pub checked: String,
}

/// Which models a row is about. Every condition that is set must hold. Ids compare without case, against the whole
/// id and against its last `/` segment, so `sonar` is a prefix of both `perplexity/sonar-pro` and `sonar-pro`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelMatch {
    pub provider: Option<ProviderId>,
    /// Compared the way the catalog compares vendors (`z-ai` = `zai`). A model's vendor is its `caps.vendor`, else
    /// the first segment of an id such as `perplexity/sonar`.
    pub vendor: Option<String>,
    pub id: Option<String>,
    pub id_prefix: Option<String>,
    pub id_contains: Option<String>,
}

impl ModelMatch {
    /// Does the row match a model of `provider` with this `id` and `vendor`?
    pub fn matches(&self, provider: &ProviderId, id: &str, vendor: Option<&str>) -> bool {
        let id = id.trim().to_lowercase();
        self.matches_lower(provider, &id, vendor)
    }

    /// [`ModelMatch::matches`] with the id already in lowercase.
    fn matches_lower(&self, provider: &ProviderId, id: &str, vendor: Option<&str>) -> bool {
        if self.provider.as_ref().is_some_and(|p| p != provider) {
            return false;
        }
        let name = id.rsplit('/').next().unwrap_or(id);
        if let Some(want) = &self.vendor {
            let from_id = id.split_once('/').map(|(v, _)| v).filter(|v| !v.is_empty() && *v != "models");
            let Some(have) = vendor.filter(|v| !v.trim().is_empty()).or(from_id) else { return false };
            if vendor_key(have) != *want {
                return false;
            }
        }
        if self.id.as_ref().is_some_and(|want| id != want && name != want) {
            return false;
        }
        if self.id_prefix.as_ref().is_some_and(|p| !id.starts_with(p.as_str()) && !name.starts_with(p.as_str())) {
            return false;
        }
        if self.id_contains.as_ref().is_some_and(|c| !id.contains(c.as_str())) {
            return false;
        }
        true
    }

    fn is_empty(&self) -> bool {
        self.provider.is_none() && self.vendor.is_none() && self.id.is_none() && self.id_prefix.is_none() && self.id_contains.is_none()
    }
}

/// The embedded table. Rows with a problem are left out (see [`table_problems`]).
pub fn table() -> &'static [OverrideRow] {
    static ROWS: OnceLock<Vec<OverrideRow>> = OnceLock::new();
    ROWS.get_or_init(|| parse(TABLE).0)
}

/// What is wrong with the embedded table (a test asserts there is nothing).
pub fn table_problems() -> Vec<String> { parse(TABLE).1 }

/// Lays the facts of every row that matches `info` over `info.caps.native`, in table order (a later row wins over an
/// earlier one). A fact from the provider's API or the backend is never replaced. Applying twice changes nothing.
pub fn apply_overrides(info: &mut ModelInfo) { apply_rows(table(), info) }

/// The rows that match `info`, for saying where a fact came from.
pub fn matching_rows(info: &ModelInfo) -> Vec<&'static OverrideRow> {
    let id = info.id.trim().to_lowercase();
    table().iter().filter(|r| r.matcher.matches_lower(&info.provider, &id, info.caps.vendor.as_deref())).collect()
}

fn apply_rows(rows: &[OverrideRow], info: &mut ModelInfo) {
    let id = info.id.trim().to_lowercase();
    for row in rows {
        if !row.matcher.matches_lower(&info.provider, &id, info.caps.vendor.as_deref()) {
            continue;
        }
        for (c, fact) in &row.set {
            // `set` keeps a stronger source (Backend, ProviderApi) and replaces an equal or weaker one.
            info.caps.native.set(*c, fact.clone());
        }
    }
}

// ───────────────────────────── parsing and checks ─────────────────────────────

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTable {
    #[serde(default)]
    #[allow(dead_code)]
    about: Option<String>,
    rows: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRow {
    #[serde(rename = "match")]
    matcher: RawMatch,
    set: BTreeMap<String, RawFact>,
    docs_url: String,
    checked: String,
    /// Why the row exists; kept in the file only.
    #[serde(default)]
    #[allow(dead_code)]
    note: Option<String>,
}

/// A misspelt key (`id_prefx`) is an error, not a condition that silently matches everything.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMatch {
    provider: Option<String>,
    vendor: Option<String>,
    id: Option<String>,
    id_prefix: Option<String>,
    id_contains: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFact {
    has: bool,
    #[serde(default)]
    via: Option<String>,
}

/// The rows of `text` that pass every check, and a line per problem. A row with a problem is left out whole.
fn parse(text: &str) -> (Vec<OverrideRow>, Vec<String>) {
    let mut problems = Vec::new();
    let raw: RawTable = match serde_json::from_str(text) {
        Ok(t) => t,
        Err(e) => return (Vec::new(), vec![format!("capabilities.json: {e}")]),
    };
    let mut rows = Vec::new();
    for (i, value) in raw.rows.into_iter().enumerate() {
        let row = serde_json::from_value::<RawRow>(value).map_err(|e| e.to_string()).and_then(check_row);
        match row {
            Ok(r) => rows.push(r),
            Err(e) => problems.push(format!("capabilities.json row {}: {e}", i + 1)),
        }
    }
    (rows, problems)
}

fn check_row(raw: RawRow) -> Result<OverrideRow, String> {
    let text = |what: &str, v: Option<String>| -> Result<Option<String>, String> {
        let Some(v) = v else { return Ok(None) };
        let v = v.trim().to_lowercase();
        if v.is_empty() || v.len() > MAX_MATCH_LEN || v.chars().any(char::is_whitespace) {
            return Err(format!("match.{what} must be a short word without spaces"));
        }
        Ok(Some(v))
    };
    let m = raw.matcher;
    let matcher = ModelMatch {
        provider: m.provider.as_deref().map(parse_provider).transpose()?,
        vendor: text("vendor", m.vendor)?.map(|v| vendor_key(&v)),
        id: text("id", m.id)?,
        id_prefix: text("id_prefix", m.id_prefix)?,
        id_contains: text("id_contains", m.id_contains)?,
    };
    if matcher.is_empty() {
        return Err("the match is empty, so it would apply to every model".into());
    }
    if matcher.vendor.as_deref().is_some_and(str::is_empty) {
        return Err("match.vendor has no letters or digits".into());
    }
    if raw.set.is_empty() {
        return Err("the row sets nothing".into());
    }
    let mut set = Vec::new();
    for (slug, f) in raw.set {
        let c = Capability::from_slug(&slug).ok_or_else(|| format!("unknown capability `{slug}`"))?;
        let mut fact = NativeFact::new(f.has, FactSource::Override);
        if let Some(via) = f.via {
            let via = via.trim();
            if via.is_empty() || via.len() > MAX_VIA_LEN {
                return Err(format!("{slug}.via must be a few words"));
            }
            if !f.has {
                return Err(format!("{slug}.via names who does it, but has is false"));
            }
            fact = fact.with_via(via);
        }
        set.push((c, fact));
    }
    set.sort_by_key(|(c, _)| *c);
    let docs_url = raw.docs_url.trim().to_string();
    let host = docs_url.strip_prefix("https://").map(|r| r.split(['/', '?', '#']).next().unwrap_or(""));
    if docs_url.len() > MAX_URL_LEN || docs_url.chars().any(char::is_whitespace) || !host.is_some_and(|h| h.contains('.')) {
        return Err("docs_url must be an https:// page".into());
    }
    let checked = raw.checked.trim().to_string();
    if !is_date(&checked) {
        return Err(format!("checked must be a date like 2026-12-19, not `{checked}`"));
    }
    Ok(OverrideRow { matcher, set, docs_url, checked })
}

/// A provider as rows name it: a built-in id (`openai` is the ChatGPT sign-in, `xai`, `claude-code`, `openrouter`),
/// `hosted:<slug>`, `custom:<name>`, or a provider catalog slug (`google-vertex`). Aliases are not accepted: a typo
/// must not quietly name another provider.
fn parse_provider(s: &str) -> Result<ProviderId, String> {
    let s = s.trim();
    let known = |slug: &str| mlc_protocol::providers::valid_slug(slug) && mlc_protocol::providers::catalog().iter().any(|e| e.slug == slug);
    let id = match s {
        "openai" => ProviderId::OpenAi,
        "xai" => ProviderId::Xai,
        "claude-code" => ProviderId::ClaudeCode,
        "openrouter" => ProviderId::OpenRouter,
        _ => {
            if let Some(name) = s.strip_prefix("custom:") {
                if name.trim().is_empty() || name.len() > MAX_MATCH_LEN {
                    return Err("match.provider custom:<name> needs a name".into());
                }
                ProviderId::Custom(name.to_string())
            } else if let Some(slug) = s.strip_prefix("hosted:").filter(|slug| known(slug)) {
                ProviderId::from_slug(slug)
            } else if known(s) {
                ProviderId::from_slug(s)
            } else {
                return Err(format!("unknown provider `{s}` (a provider catalog slug, hosted:<slug>, openrouter, openai, xai, claude-code or custom:<name>)"));
            }
        }
    };
    Ok(id)
}

/// `YYYY-MM-DD` with a plausible year, month and day.
fn is_date(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    let num = |r: std::ops::Range<usize>| s.get(r).filter(|t| t.bytes().all(|c| c.is_ascii_digit())).and_then(|t| t.parse::<u32>().ok());
    matches!((num(0..4), num(5..7), num(8..10)), (Some(y), Some(m), Some(d)) if (2020..2100).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::{ModelCaps, NativeFacts};

    fn info(provider: ProviderId, id: &str, vendor: Option<&str>) -> ModelInfo {
        ModelInfo {
            provider,
            id: id.into(),
            display_name: id.into(),
            context_window: 128_000,
            supports_reasoning: false,
            caps: ModelCaps { vendor: vendor.map(str::to_string), ..ModelCaps::default() },
        }
    }

    fn table_of(rows: &str) -> String { format!(r#"{{"rows":[{rows}]}}"#) }

    const OK_TAIL: &str = r#""docs_url":"https://example.com/docs","checked":"2026-12-19""#;

    #[test]
    fn the_embedded_table_is_consistent() {
        assert_eq!(table_problems(), Vec::<String>::new());
        assert!(table().len() >= 4, "{} rows", table().len());
        for row in table() {
            assert!(row.docs_url.starts_with("https://"), "{row:?}");
            assert!(!row.set.is_empty());
            assert!(row.set.iter().all(|(_, f)| f.source == FactSource::Override));
        }
    }

    #[test]
    fn perplexity_sonar_searches_on_openrouter_and_with_its_own_key() {
        for (provider, id, vendor) in [
            (ProviderId::OpenRouter, "perplexity/sonar", Some("perplexity")),
            (ProviderId::OpenRouter, "perplexity/sonar-deep-research", Some("perplexity")),
            (ProviderId::OpenRouter, "perplexity/sonar-pro", None),
            (ProviderId::Hosted("perplexity".into()), "sonar-pro", None),
            (ProviderId::Hosted("perplexity".into()), "perplexity/sonar-reasoning-pro", Some("perplexity")),
        ] {
            let mut m = info(provider.clone(), id, vendor);
            apply_overrides(&mut m);
            let f = m.caps.native.get(Capability::WebSearch).unwrap_or_else(|| panic!("{provider} {id}"));
            assert_eq!((f.has, f.source, f.via.as_deref()), (true, FactSource::Override, Some("always on")), "{provider} {id}");
            assert_eq!(matching_rows(&m).len(), 1, "{provider} {id}");
        }
        // Other models of the same providers, and Sonar's name on another vendor, get nothing.
        for (provider, id, vendor) in [
            (ProviderId::OpenRouter, "openai/gpt-6.2-sol", Some("openai")),
            (ProviderId::OpenRouter, "acme/sonar-clone", Some("acme")),
            (ProviderId::Hosted("perplexity".into()), "openai/gpt-6.2-sol", Some("openai")),
            (ProviderId::Hosted("together".into()), "sonar-pro", None),
            (ProviderId::ClaudeCode, "sonar", None),
        ] {
            let mut m = info(provider.clone(), id, vendor);
            apply_overrides(&mut m);
            assert!(m.caps.native.is_empty(), "{provider} {id}: {:?}", m.caps.native);
        }
    }

    #[test]
    fn gemini_on_google_routes_has_structured_output() {
        for slug in ["google-vertex", "google-ai-studio"] {
            for id in ["gemini-3.5-flash", "models/gemini-3.8-flash", "Gemini-2.5-Flash-Image"] {
                let mut m = info(ProviderId::Hosted(slug.into()), id, Some("google"));
                apply_overrides(&mut m);
                assert_eq!(m.caps.native.get(Capability::StructuredOutput), Some(&NativeFact::yes(FactSource::Override)), "{slug} {id}");
            }
            let mut other = info(ProviderId::Hosted(slug.into()), "imagen-5", Some("google"));
            apply_overrides(&mut other);
            assert!(other.caps.native.is_empty());
        }
        // The same model through OpenRouter keeps what the catalog says.
        let mut or = info(ProviderId::OpenRouter, "google/gemini-3.5-flash", Some("google"));
        apply_overrides(&mut or);
        assert!(or.caps.native.is_empty());
    }

    #[test]
    fn an_override_never_replaces_a_provider_api_or_backend_fact_but_beats_the_catalog() {
        let rows = parse(&table_of(&format!(r#"{{"match":{{"provider":"openrouter"}},"set":{{"web_search":{{"has":true,"via":"always on"}},"image_in":{{"has":false}},"file_in":{{"has":true}},"tools":{{"has":true}}}},{OK_TAIL}}}"#))).0;
        assert_eq!(rows.len(), 1);
        let mut m = info(ProviderId::OpenRouter, "acme/m", None);
        m.caps.native = [
            (Capability::WebSearch, NativeFact::no(FactSource::ProviderApi)),
            (Capability::ImageIn, NativeFact::yes(FactSource::Backend).with_via("Read")),
            (Capability::FileIn, NativeFact::no(FactSource::Catalog)),
            (Capability::Tools, NativeFact::no(FactSource::Heuristic)),
        ]
        .into_iter()
        .collect();
        apply_rows(&rows, &mut m);
        let n = &m.caps.native;
        assert_eq!(n.get(Capability::WebSearch), Some(&NativeFact::no(FactSource::ProviderApi)), "the provider's API wins");
        assert_eq!(n.get(Capability::ImageIn), Some(&NativeFact::yes(FactSource::Backend).with_via("Read")), "the backend wins");
        assert_eq!(n.get(Capability::FileIn), Some(&NativeFact::yes(FactSource::Override)), "the table beats the catalog");
        assert_eq!(n.get(Capability::Tools), Some(&NativeFact::yes(FactSource::Override)), "and a guess");
        // Applying again changes nothing.
        let before = m.caps.native.clone();
        apply_rows(&rows, &mut m);
        assert_eq!(m.caps.native, before);
        // And the resolved facts read it: the override beats the facts derived from the modalities.
        let mut caps = ModelCaps { input_modalities: vec!["text".into()], ..ModelCaps::default() };
        caps.native = NativeFacts::new();
        let mut plain = ModelInfo { caps, ..info(ProviderId::OpenRouter, "acme/m", None) };
        apply_rows(&rows, &mut plain);
        let facts = mlc_protocol::capability::model_facts(&plain.provider, &plain.caps);
        assert_eq!(facts.has(Capability::FileIn), Some(true));
        assert_eq!(facts.has(Capability::ImageIn), Some(false));
    }

    #[test]
    fn a_later_row_wins_over_an_earlier_one() {
        let rows = parse(&table_of(&format!(
            r#"{{"match":{{"vendor":"acme"}},"set":{{"web_search":{{"has":true}}}},{OK_TAIL}}},{{"match":{{"vendor":"acme","id":"quiet"}},"set":{{"web_search":{{"has":false}}}},{OK_TAIL}}}"#
        )));
        assert_eq!(rows.1, Vec::<String>::new());
        let run = |id: &str| {
            let mut m = info(ProviderId::OpenRouter, id, None);
            apply_rows(&rows.0, &mut m);
            m.caps.native.has(Capability::WebSearch)
        };
        assert_eq!(run("acme/loud"), Some(true));
        assert_eq!(run("acme/quiet"), Some(false));
        assert_eq!(run("ACME/Quiet"), Some(false), "ids compare without case");
        assert_eq!(run("other/quiet"), None);
    }

    #[test]
    fn match_conditions_combine_and_compare_whole_ids_and_names() {
        let p = |s: &str| parse_provider(s).unwrap();
        let m = ModelMatch { provider: Some(p("z-ai")), vendor: Some(vendor_key("z.ai")), id_prefix: Some("glm-5".into()), ..ModelMatch::default() };
        assert!(m.matches(&ProviderId::Hosted("z-ai".into()), "glm-5.2", Some("z-ai")));
        assert!(m.matches(&ProviderId::Hosted("z-ai".into()), "zai/GLM-5.2", None), "vendor from the id, name prefix");
        assert!(!m.matches(&ProviderId::Hosted("z-ai".into()), "glm-5.2", None), "no vendor known");
        assert!(!m.matches(&ProviderId::OpenRouter, "z-ai/glm-5.2", Some("z-ai")), "another provider");
        let exact = ModelMatch { id: Some("gpt-x".into()), ..ModelMatch::default() };
        assert!(exact.matches(&ProviderId::OpenAi, "gpt-x", None) && exact.matches(&ProviderId::OpenRouter, "openai/gpt-x", None));
        assert!(!exact.matches(&ProviderId::OpenAi, "gpt-x-mini", None));
        let contains = ModelMatch { id_contains: Some("/gpt".into()), ..ModelMatch::default() };
        assert!(contains.matches(&ProviderId::OpenRouter, "openai/gpt-x", None) && !contains.matches(&ProviderId::OpenAi, "gpt-x", None));
    }

    #[test]
    fn providers_are_read_strictly() {
        assert_eq!(parse_provider("openrouter"), Ok(ProviderId::OpenRouter));
        assert_eq!(parse_provider("openai"), Ok(ProviderId::OpenAi), "the built-in name is the ChatGPT sign-in");
        assert_eq!(parse_provider("hosted:openai"), Ok(ProviderId::Hosted("openai".into())));
        assert_eq!(parse_provider("google-vertex"), Ok(ProviderId::Hosted("google-vertex".into())));
        assert_eq!(parse_provider("hosted:perplexity"), Ok(ProviderId::Hosted("perplexity".into())));
        assert_eq!(parse_provider("xai"), Ok(ProviderId::Xai));
        assert_eq!(parse_provider("custom:mock"), Ok(ProviderId::Custom("mock".into())));
        assert_eq!(parse_provider(" openrouter "), Ok(ProviderId::OpenRouter), "surrounding spaces are trimmed");
        // Aliases, names in other cases and unknown slugs are typos, not providers.
        for bad in ["", "vertex", "anthropicc", "hosted:", "hosted:nope-nope", "custom:", "Google-Vertex", "OpenRouter"] {
            assert!(parse_provider(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn bad_rows_are_reported_and_left_out() {
        let cases: &[(&str, &str)] = &[
            (r#"{"match":{"vendor":"acme"},"set":{"telepathy":{"has":true}},TAIL}"#, "unknown capability"),
            (r#"{"match":{"provider":"nowhere"},"set":{"web_search":{"has":true}},TAIL}"#, "unknown provider"),
            (r#"{"match":{},"set":{"web_search":{"has":true}},TAIL}"#, "empty"),
            (r#"{"match":{"id_prefx":"a"},"set":{"web_search":{"has":true}},TAIL}"#, "unknown field"),
            (r#"{"match":{"id":""},"set":{"web_search":{"has":true}},TAIL}"#, "short word"),
            (r#"{"match":{"id":"a b"},"set":{"web_search":{"has":true}},TAIL}"#, "short word"),
            (r#"{"match":{"vendor":"--"},"set":{"web_search":{"has":true}},TAIL}"#, "letters or digits"),
            (r#"{"match":{"id":"a"},"set":{},TAIL}"#, "sets nothing"),
            (r#"{"match":{"id":"a"},"set":{"web_search":{"has":false,"via":"always on"}},TAIL}"#, "has is false"),
            (r#"{"match":{"id":"a"},"set":{"web_search":{"has":true,"via":" "}},TAIL}"#, "few words"),
            (r#"{"match":{"id":"a"},"set":{"web_search":{"has":"yes"}},TAIL}"#, "invalid type"),
            (r#"{"match":{"id":"a"},"set":{"web_search":{"has":true}},"docs_url":"http://example.com","checked":"2026-12-19"}"#, "https"),
            (r#"{"match":{"id":"a"},"set":{"web_search":{"has":true}},"docs_url":"https://","checked":"2026-12-19"}"#, "https"),
            (r#"{"match":{"id":"a"},"set":{"web_search":{"has":true}},"docs_url":"https://example.com","checked":"yesterday"}"#, "date"),
            (r#"{"match":{"id":"a"},"set":{"web_search":{"has":true}},"docs_url":"https://example.com","checked":"2026-13-01"}"#, "date"),
            (r#"{"match":{"id":"a"},"set":{"web_search":{"has":true}}}"#, "missing field"),
            (r#"{"match":{"id":"a"},"set":{"web_search":{"has":true}},"source":"me",TAIL}"#, "unknown field"),
            (r#""a row""#, "invalid type"),
        ];
        let tail = OK_TAIL;
        let good = format!(r#"{{"match":{{"id":"fine"}},"set":{{"web_search":{{"has":true}}}},{tail}}}"#);
        for (row, want) in cases {
            let row = row.replace("TAIL", tail);
            let (rows, problems) = parse(&table_of(&format!("{good},{row}")));
            assert_eq!(rows.len(), 1, "{row}: the good row stays");
            assert_eq!(problems.len(), 1, "{row}: {problems:?}");
            assert!(problems[0].starts_with("capabilities.json row 2: ") && problems[0].contains(want), "{row}: {problems:?}");
        }
        for junk in ["", "[]", r#"{"rows":3}"#, r#"{"rows":[],"extra":1}"#] {
            let (rows, problems) = parse(junk);
            assert!(rows.is_empty() && problems.len() == 1, "{junk:?}: {problems:?}");
        }
        assert_eq!(parse(r#"{"rows":[]}"#), (Vec::new(), Vec::new()));
    }

    #[test]
    fn dates_are_checked() {
        for ok in ["2026-12-19", "2020-01-01", "2099-12-31"] {
            assert!(is_date(ok), "{ok}");
        }
        for bad in ["2026-12-1", "2026/12/19", "1999-01-01", "2026-00-10", "2026-12-32", "２０２６-12-19", "2026-12-19x"] {
            assert!(!is_date(bad), "{bad}");
        }
    }
}
