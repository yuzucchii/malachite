//! Hand-edited config under `$MLC_HOME/memory/`: `weights.toml` (ranking
//! weights, defaults = the constants at the top of [`crate::retrieval`]) and
//! `aliases.toml` (query term → alternate terms). Both are read per call, are
//! optional, and are never written by Malachite. A broken file is reported as a
//! warning and the defaults are used.

use crate::retrieval::*;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

pub const WEIGHTS_FILE: &str = "weights.toml";
pub const ALIASES_FILE: &str = "aliases.toml";

/// Ranking weights and thresholds. Every field is optional in `weights.toml`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Weights {
    /// Fuzzy match of the query (0‥1).
    pub lexical: f32,
    /// Closeness to the current record through links (0‥1).
    pub proximity: f32,
    /// Newer: deeper in the derivation chain and written later (0‥1).
    pub recency: f32,
    /// Records many others link to or from (0‥1).
    pub fan: f32,
    /// The hit is an ancestor of the current record (0 or 1).
    pub ancestry: f32,
    /// Lexical relevance a record needs to count as a hit.
    pub min_relevance: f32,
    /// Lower bar for near-misses, shown only when nothing reaches `min_relevance`.
    pub near_miss_relevance: f32,
    /// Matches found through the alias map count this much.
    pub alias_discount: f32,
    /// Matches in the body (not title or tags) count this much.
    pub body_discount: f32,
}

impl Default for Weights {
    fn default() -> Self {
        Weights {
            lexical: W_LEXICAL,
            proximity: W_PROXIMITY,
            recency: W_RECENCY,
            fan: W_FAN,
            ancestry: W_ANCESTRY,
            min_relevance: MIN_RELEVANCE,
            near_miss_relevance: NEAR_MISS_RELEVANCE,
            alias_discount: ALIAS_DISCOUNT,
            body_discount: BODY_DISCOUNT,
        }
    }
}

impl Weights {
    /// Parse `weights.toml` text. Negative or non-finite values are rejected.
    pub fn parse(text: &str) -> Result<Weights, String> {
        let w: Weights = toml::from_str(text).map_err(|e| e.message().to_string())?;
        let fields = [
            ("lexical", w.lexical),
            ("proximity", w.proximity),
            ("recency", w.recency),
            ("fan", w.fan),
            ("ancestry", w.ancestry),
            ("min_relevance", w.min_relevance),
            ("near_miss_relevance", w.near_miss_relevance),
            ("alias_discount", w.alias_discount),
            ("body_discount", w.body_discount),
        ];
        for (name, v) in fields {
            if !v.is_finite() || v < 0.0 {
                return Err(format!("`{name}` must be a number ≥ 0 (got {v})"));
            }
        }
        Ok(w)
    }
}

/// Query term → alternate terms or tags, applied to queries before scoring.
/// Keys are matched case-insensitively against single query words and the
/// whole query.
///
/// ```toml
/// # memory/aliases.toml
/// vcs = ["version control", "changeset"]
/// "sub-zero" = "init system"
/// ```
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AliasMap {
    map: BTreeMap<String, Vec<String>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl AliasMap {
    pub fn parse(text: &str) -> Result<AliasMap, String> {
        let raw: BTreeMap<String, OneOrMany> = toml::from_str(text).map_err(|e| e.message().to_string())?;
        let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (k, v) in raw {
            let key = normalize(&k);
            if key.is_empty() {
                continue;
            }
            let alts = match v {
                OneOrMany::One(s) => vec![s],
                OneOrMany::Many(v) => v,
            };
            let entry = map.entry(key.clone()).or_default();
            for a in alts {
                let a = normalize(&a);
                if !a.is_empty() && a != key && !entry.contains(&a) {
                    entry.push(a);
                }
            }
        }
        map.retain(|_, v| !v.is_empty());
        Ok(AliasMap { map })
    }

    pub fn from_pairs<K: AsRef<str>, V: AsRef<str>>(pairs: impl IntoIterator<Item = (K, Vec<V>)>) -> AliasMap {
        let mut text = String::new();
        for (k, vs) in pairs {
            let vs: Vec<String> = vs.iter().map(|v| toml_str(v.as_ref())).collect();
            text.push_str(&format!("{} = [{}]\n", toml_str(k.as_ref()), vs.join(", ")));
        }
        AliasMap::parse(&text).unwrap_or_default()
    }

    pub fn is_empty(&self) -> bool { self.map.is_empty() }

    pub fn len(&self) -> usize { self.map.len() }

    /// Alternates of `term` (case-insensitive), if any.
    pub fn get(&self, term: &str) -> Option<&[String]> { self.map.get(&normalize(term)).map(Vec::as_slice) }

    pub fn contains_key(&self, term: &str) -> bool { self.map.contains_key(&normalize(term)) }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &Vec<String>)> { self.map.iter() }
}

/// Lowercase, single-spaced.
pub(crate) fn normalize(s: &str) -> String { s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase() }

/// A TOML basic string literal.
pub(crate) fn toml_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Weights and aliases as loaded from a config dir, plus what was wrong with them.
#[derive(Clone, Debug, Default)]
pub struct Config {
    pub weights: Weights,
    pub aliases: AliasMap,
    /// Human-readable problems (the affected file's defaults were used).
    pub warnings: Vec<String>,
}

impl Config {
    /// Read `weights.toml` and `aliases.toml` from `dir` (both optional).
    /// Only reads; never creates anything.
    pub fn load(dir: &Path) -> Config {
        let mut cfg = Config::default();
        match std::fs::read_to_string(dir.join(WEIGHTS_FILE)) {
            Ok(text) => match Weights::parse(&text) {
                Ok(w) => cfg.weights = w,
                Err(e) => cfg.warnings.push(format!("memory/{WEIGHTS_FILE} ignored: {e}")),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => cfg.warnings.push(format!("memory/{WEIGHTS_FILE} unreadable: {e}")),
        }
        match std::fs::read_to_string(dir.join(ALIASES_FILE)) {
            Ok(text) => match AliasMap::parse(&text) {
                Ok(a) => cfg.aliases = a,
                Err(e) => cfg.warnings.push(format!("memory/{ALIASES_FILE} ignored: {e}")),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => cfg.warnings.push(format!("memory/{ALIASES_FILE} unreadable: {e}")),
        }
        cfg
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weights_parse_partial_and_reject_bad_values() {
        let w = Weights::parse("lexical = 2.0\nancestry = 0").unwrap();
        assert_eq!(w.lexical, 2.0);
        assert_eq!(w.ancestry, 0.0);
        assert_eq!(w.proximity, W_PROXIMITY, "unset fields keep the constants");
        assert!(Weights::parse("lexcal = 1").is_err(), "typos are reported");
        assert!(Weights::parse("fan = -1").is_err());
        assert_eq!(Weights::parse("").unwrap(), Weights::default());
    }

    #[test]
    fn aliases_parse_one_or_many_case_insensitive() {
        let a = AliasMap::parse("VCS = [\"Version Control\", \"changeset\", \"vcs\"]\n\"sub-zero\" = \"init  system\"\nempty = []").unwrap();
        assert_eq!(a.get("vcs").unwrap(), ["version control", "changeset"]);
        assert_eq!(a.get("Sub-Zero").unwrap(), ["init system"]);
        assert!(a.get("empty").is_none());
        assert_eq!(a.len(), 2);
        assert!(AliasMap::parse("x = 1").is_err());
        let b = AliasMap::from_pairs([("Q \"x\"", vec!["y"])]);
        assert_eq!(b.get("q \"x\"").unwrap(), ["y"]);
    }

    #[test]
    fn load_reports_broken_files_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::load(dir.path());
        assert!(cfg.warnings.is_empty());
        assert_eq!(cfg.weights, Weights::default());
        std::fs::write(dir.path().join(WEIGHTS_FILE), "lexical = \"high\"").unwrap();
        std::fs::write(dir.path().join(ALIASES_FILE), "a = [\"b\"]").unwrap();
        let cfg = Config::load(dir.path());
        assert_eq!(cfg.warnings.len(), 1, "{:?}", cfg.warnings);
        assert!(cfg.warnings[0].contains(WEIGHTS_FILE));
        assert_eq!(cfg.aliases.get("a").unwrap(), ["b"]);
        let missing = dir.path().join("nope");
        let _ = Config::load(&missing);
        assert!(!missing.exists());
    }
}
