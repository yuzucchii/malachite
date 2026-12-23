//! How much disk space the builds of agents may take (docs/specs/build-store.md): the settings `storage.builds.*`, and
//! what the daemon tells about the builds there are.

use crate::ids::{AgentId, CategoryId};
use crate::Millis;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Setting: the [`BuildLevel`] of every project and language without a rule of its own.
pub const LEVEL_SETTING: &str = "storage.builds.level";
/// Setting: all builds together take no more than this many GB (a whole number); `null`: no limit. The ones unused the
/// longest are deleted first.
pub const LIMIT_SETTING: &str = "storage.builds.limit_gb";
/// Setting: minutes without use after which a build is compressed; `null`: the level's.
pub const COMPRESS_AFTER_SETTING: &str = "storage.builds.compress_after_min";
/// Setting: days without use after which a build is deleted; `null`: never.
pub const DELETE_AFTER_SETTING: &str = "storage.builds.delete_after_days";
/// Setting: how strongly builds are compressed ([`COMPRESSION`]); `null`: the level's.
pub const COMPRESSION_SETTING: &str = "storage.builds.compression";
/// Setting: rules per language, `{"rust": {"level": "small"}}` ([`BuildRule`]).
pub const LANGUAGES_SETTING: &str = "storage.builds.languages";
/// Setting: rules per project, by the id of the category. They go before those of a language.
pub const PROJECTS_SETTING: &str = "storage.builds.projects";

/// What all these keys begin with.
pub const SETTINGS_PREFIX: &str = "storage.builds.";

/// The lowest and the highest compression (zstd's levels): 3 is fast, 10 smaller, 19 the smallest and very slow.
pub const COMPRESSION: (u8, u8) = (1, 19);
/// The most that can be waited: a year.
const MAX_MINUTES: u32 = 365 * 24 * 60;

/// How much space builds may take, against how fast the next one is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildLevel {
    /// Nothing is compressed.
    Fastest,
    /// Compressed after an hour without use; nothing is deleted.
    #[default]
    Balanced,
    /// Compressed as soon as the agent rests, more strongly, and without the parts that only make building again faster.
    Small,
    /// Deleted when the agent stops; only finished results stay.
    Smallest,
}

impl BuildLevel {
    pub const ALL: [BuildLevel; 4] = [BuildLevel::Fastest, BuildLevel::Balanced, BuildLevel::Small, BuildLevel::Smallest];

    pub fn label(self) -> &'static str {
        match self {
            BuildLevel::Fastest => "Fastest",
            BuildLevel::Balanced => "Balanced",
            BuildLevel::Small => "Small",
            BuildLevel::Smallest => "Smallest",
        }
    }

    /// What it does, in one or two sentences for a person.
    pub fn blurb(self) -> &'static str {
        match self {
            BuildLevel::Fastest => "Builds stay as they are. Nothing is compressed, so no agent ever waits for one.",
            BuildLevel::Balanced => "A build is compressed after an hour without use and restored when its agent needs it again, which takes seconds. Nothing is deleted.",
            BuildLevel::Small => "A build is compressed as soon as its agent rests, more tightly, and without the parts that only speed up the next build. That build takes a little longer.",
            BuildLevel::Smallest => "A build is deleted when its agent stops. Only finished results stay. The agent builds everything again when it goes on, which can take many minutes.",
        }
    }

    /// What the level does when nothing else is chosen.
    pub fn defaults(self) -> BuildPolicy {
        let (compress_after_min, compression) = match self {
            BuildLevel::Fastest => (None, 3),
            BuildLevel::Balanced => (Some(60), 3),
            BuildLevel::Small | BuildLevel::Smallest => (Some(0), 10),
        };
        BuildPolicy { level: self, compress_after_min, delete_after_days: None, compression }
    }
}

impl std::fmt::Display for BuildLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.label().to_lowercase()) }
}

impl std::str::FromStr for BuildLevel {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        BuildLevel::ALL.into_iter().find(|l| l.to_string() == s.trim().to_lowercase()).ok_or_else(|| format!("unknown level `{s}` (fastest | balanced | small | smallest)"))
    }
}

/// What the owner chose for one language or project; what is missing comes from the rule before it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildRule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<BuildLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compress_after_min: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_after_days: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compression: Option<u8>,
}

/// What a [`BuildRule`] is for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum BuildScope {
    #[default]
    All,
    Language(String),
    Project(CategoryId),
}

impl BuildRule {
    pub fn is_empty(&self) -> bool { *self == Self::default() }

    /// Choose a level (`None`: that of the rule before this one). When it is compressed and how tightly belong to the level,
    /// so they start afresh; an age after which builds are deleted stays.
    pub fn choose(&mut self, level: Option<BuildLevel>) { *self = Self { level, delete_after_days: self.delete_after_days, ..Self::default() }; }

    fn check(&self) -> Result<(), String> {
        if self.compress_after_min.is_some_and(|n| n > MAX_MINUTES) || self.delete_after_days.is_some_and(|n| n == 0 || n > 365) {
            return Err("builds are compressed after 0 minutes to a year and deleted after 1 to 365 days".into());
        }
        match self.compression {
            Some(c) if !(COMPRESSION.0..=COMPRESSION.1).contains(&c) => Err(format!("the compression is a number from {} (fast) to {} (small)", COMPRESSION.0, COMPRESSION.1)),
            _ => Ok(()),
        }
    }
}

/// What happens to one build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuildPolicy {
    pub level: BuildLevel,
    /// Minutes without use; `None`: never compressed.
    pub compress_after_min: Option<u32>,
    /// Days without use; `None`: never deleted for its age.
    pub delete_after_days: Option<u32>,
    pub compression: u8,
}

/// All settings of the build store as they are stored.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildStoreSettings {
    pub all: BuildRule,
    pub limit_gb: Option<u32>,
    pub languages: BTreeMap<String, BuildRule>,
    pub projects: BTreeMap<CategoryId, BuildRule>,
}

impl BuildStoreSettings {
    /// `get` answers what is stored under a key. What cannot be read counts as not chosen: nothing is ever deleted for a
    /// value nobody understands.
    pub fn read(get: impl Fn(&str) -> Option<Value>) -> Self {
        fn is<T: serde::de::DeserializeOwned>(v: Option<Value>) -> Option<T> { serde_json::from_value(v?).ok() }
        let all = BuildRule {
            level: is(get(LEVEL_SETTING)),
            compress_after_min: is(get(COMPRESS_AFTER_SETTING)),
            delete_after_days: is(get(DELETE_AFTER_SETTING)),
            compression: is(get(COMPRESSION_SETTING)),
        };
        Self {
            all: if all.check().is_ok() { all } else { BuildRule::default() },
            limit_gb: is(get(LIMIT_SETTING)).filter(|n| *n > 0),
            languages: is(get(LANGUAGES_SETTING)).unwrap_or_default(),
            projects: is(get(PROJECTS_SETTING)).unwrap_or_default(),
        }
    }

    pub fn level(&self) -> BuildLevel { self.all.level.unwrap_or_default() }

    pub fn rule(&self, scope: &BuildScope) -> BuildRule {
        match scope {
            BuildScope::All => Some(&self.all),
            BuildScope::Language(l) => self.languages.get(l),
            BuildScope::Project(p) => self.projects.get(p),
        }
        .cloned()
        .unwrap_or_default()
    }

    /// What to write (`Request::SetSetting`: key and value) so that `rule` holds for `scope`; an empty one is forgotten.
    pub fn change(&self, scope: &BuildScope, rule: BuildRule) -> Vec<(&'static str, Value)> {
        fn put<K: Ord + Serialize + Clone>(rules: &BTreeMap<K, BuildRule>, key: &K, rule: BuildRule) -> Value {
            let mut rules = rules.clone();
            rules.insert(key.clone(), rule);
            rules.retain(|_, r| !r.is_empty());
            serde_json::to_value(rules).unwrap_or_default()
        }
        if rule == self.rule(scope) {
            return Vec::new();
        }
        match scope {
            BuildScope::Language(l) => vec![(LANGUAGES_SETTING, put(&self.languages, l, rule))],
            BuildScope::Project(p) => vec![(PROJECTS_SETTING, put(&self.projects, p, rule))],
            BuildScope::All => {
                let old = &self.all;
                let mut out = Vec::new();
                if old.level != rule.level {
                    out.push((LEVEL_SETTING, rule.level.map_or(Value::Null, |l| l.to_string().into())));
                }
                for (key, old, new) in [
                    (COMPRESS_AFTER_SETTING, old.compress_after_min, rule.compress_after_min),
                    (DELETE_AFTER_SETTING, old.delete_after_days, rule.delete_after_days),
                    (COMPRESSION_SETTING, old.compression.map(u32::from), rule.compression.map(u32::from)),
                ] {
                    if old != new {
                        out.push((key, new.into()));
                    }
                }
                out
            }
        }
    }

    /// What holds for the builds of `language` in `project`: the general choice, then the language's, then the project's.
    /// A level chosen later starts afresh: it is not held to details that were chosen for another one.
    pub fn policy(&self, project: CategoryId, language: &str) -> BuildPolicy {
        let mut p = BuildLevel::default().defaults();
        for rule in [Some(&self.all), self.languages.get(language), self.projects.get(&project)].into_iter().flatten() {
            if let Some(l) = rule.level {
                p = l.defaults();
            }
            p.compress_after_min = rule.compress_after_min.or(p.compress_after_min);
            p.delete_after_days = rule.delete_after_days.or(p.delete_after_days);
            p.compression = rule.compression.unwrap_or(p.compression);
        }
        // "Never compressed" is what this level is.
        if p.level == BuildLevel::Fastest {
            p.compress_after_min = None;
        }
        p
    }
}

impl BuildStoreSettings {
    /// How strongly a build is compressed: what the owner chose, else what is known about these files (`known`), else what
    /// the level says.
    pub fn compression(&self, project: CategoryId, language: &str, known: Option<u8>) -> u8 {
        let mut chosen = None;
        for rule in [Some(&self.all), self.languages.get(language), self.projects.get(&project)].into_iter().flatten() {
            chosen = rule.compression.or(if rule.level.is_some() { None } else { chosen });
        }
        chosen.or(known).unwrap_or_else(|| self.policy(project, language).compression)
    }

    /// Does any rule choose `level`?
    pub fn chooses(&self, level: BuildLevel) -> bool { self.languages.values().chain(self.projects.values()).chain([&self.all]).any(|r| r.level == Some(level)) }
}

/// `SetSetting` of a build store key: refuse a value that would not be read as meant. Every other key is `Ok`.
pub fn check_setting(key: &str, value: &Value) -> Result<(), String> {
    if !key.starts_with(SETTINGS_PREFIX) || value.is_null() {
        return Ok(());
    }
    let whole = || value.as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(|| format!("{key} must be a whole number, or null"));
    let rules = |v: BTreeMap<String, BuildRule>| v.values().try_for_each(BuildRule::check);
    match key {
        LEVEL_SETTING => serde_json::from_value::<BuildLevel>(value.clone()).map(drop).map_err(|_| format!("{key} must be fastest, balanced, small or smallest")),
        LIMIT_SETTING => whole().and_then(|n| if n == 0 { Err("a limit of 0 GB would delete every build; choose the level \"smallest\" for that".into()) } else { Ok(()) }),
        COMPRESS_AFTER_SETTING => BuildRule { compress_after_min: Some(whole()?), ..Default::default() }.check(),
        DELETE_AFTER_SETTING => BuildRule { delete_after_days: Some(whole()?), ..Default::default() }.check(),
        COMPRESSION_SETTING => BuildRule { compression: Some(whole()?.min(255) as u8), ..Default::default() }.check(),
        LANGUAGES_SETTING => serde_json::from_value(value.clone()).map_err(|e| format!("{key}: {e}")).and_then(rules),
        PROJECTS_SETTING => {
            serde_json::from_value::<BTreeMap<CategoryId, BuildRule>>(value.clone()).map_err(|e| format!("{key}: {e}"))?.values().try_for_each(BuildRule::check)
        }
        _ => Err(format!("{key} is no setting of the build store")),
    }
}

/// `36.5 GB`, in the units of the Finder and of the disk's own label (powers of 1000).
pub fn disk_size(bytes: u64) -> String {
    let v = bytes as f64;
    match bytes {
        0..1_000 => format!("{bytes} bytes"),
        1_000..999_500 => format!("{:.0} KB", v / 1e3),
        999_500..999_500_000 => format!("{:.0} MB", v / 1e6),
        999_500_000..999_995_000_000 => format!("{:.2} GB", v / 1e9),
        _ => format!("{:.2} TB", v / 1e12),
    }
}

// ───────────────────────────── what there is ──────────────────────────────────

/// What [`crate::Request::Builds`] asks. Every one is answered with [`crate::Response::Builds`], after it is done.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "what")]
pub enum BuildsRequest {
    /// The settings, the builds, and what compressing saved.
    Status,
    /// Look at a sample of the real files and say what each level would use ([`BuildsStatus::estimate`]). Takes seconds.
    Estimate,
    /// Compress the builds of agents at rest now, whatever the time since their last use. `agent`: only of that one.
    Compress { agent: Option<AgentId> },
    /// Restore builds before somebody needs them: of an agent, in, at or around a folder, or all, also those in the kept
    /// working copy of an agent that is gone. They are not compressed again by themselves for an hour.
    Restore {
        agent: Option<AgentId>,
        #[serde(default)]
        folder: Option<PathBuf>,
    },
    /// Delete builds of agents at rest: what can be made again; finished results stay. Never one of an agent at work.
    Delete { agents: Vec<AgentId> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildState {
    /// The folder is there.
    Plain,
    /// Only the build store has it.
    Compressed,
}

/// One build folder of an agent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentBuild {
    pub agent: AgentId,
    pub agent_name: String,
    pub project: CategoryId,
    /// [`BuildRule`]s per language go by this name.
    pub language: String,
    pub path: PathBuf,
    pub state: BuildState,
    /// What the folder takes on the disk; compressed: what it took.
    pub bytes: u64,
    pub last_used_ms: Millis,
}

/// What builds would take at each level, from a sample of the files.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BuildEstimate {
    pub at_ms: Millis,
    /// Bytes per level, in the order of [`BuildLevel::ALL`], if every agent rested.
    pub bytes: [u64; 4],
    /// How much was read for it.
    pub sampled: u64,
}

/// Answer to [`BuildsRequest`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BuildsStatus {
    pub settings: BuildStoreSettings,
    pub builds: Vec<AgentBuild>,
    /// What the compressed folders took before, and what the store takes for them now, its index included.
    pub compressed_from: u64,
    pub compressed_to: u64,
    pub estimate: Option<BuildEstimate>,
    /// What the store does right now, in words ("compresses the Rust build of rigger").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doing: Option<String>,
    /// Answer to [`BuildsRequest::Compress`] and `Restore`: which builds stayed as they are, and why, a sentence each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept: Vec<String>,
    /// The languages there are builds or rules of, by name. [`crate::languages::LanguagesRequest::List`] has all.
    pub languages: Vec<String>,
}

impl BuildsStatus {
    /// What compressing really saved.
    pub fn saved(&self) -> u64 { self.compressed_from.saturating_sub(self.compressed_to) }

    /// What all builds take now.
    pub fn bytes(&self) -> u64 { self.compressed_to + self.builds.iter().filter(|b| b.state == BuildState::Plain).map(|b| b.bytes).sum::<u64>() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn stored(rows: &[(&str, Value)]) -> BuildStoreSettings { BuildStoreSettings::read(|k| rows.iter().find(|(r, _)| *r == k).map(|(_, v)| v.clone())) }

    #[test]
    fn nothing_chosen_compresses_after_an_hour_and_deletes_nothing() {
        let p = stored(&[]).policy(CategoryId::new(), "rust");
        assert_eq!(p, BuildPolicy { level: BuildLevel::Balanced, compress_after_min: Some(60), delete_after_days: None, compression: 3 });
    }

    #[test]
    fn the_project_goes_before_the_language_and_a_level_starts_afresh() {
        let project = CategoryId::new();
        let s = stored(&[
            (LEVEL_SETTING, json!("balanced")),
            (COMPRESS_AFTER_SETTING, json!(20)),
            (LANGUAGES_SETTING, json!({"rust": {"level": "small"}, "node": {"compression": 6}})),
            (PROJECTS_SETTING, json!({project.to_string(): {"level": "fastest"}})),
        ]);
        let other = CategoryId::new();
        assert_eq!(s.policy(other, "python").compress_after_min, Some(20));
        assert_eq!((s.policy(other, "rust").compress_after_min, s.policy(other, "rust").compression), (Some(0), 10));
        assert_eq!((s.policy(other, "node").compress_after_min, s.policy(other, "node").compression), (Some(20), 6));
        assert_eq!(s.policy(project, "rust"), BuildPolicy { level: BuildLevel::Fastest, compress_after_min: None, delete_after_days: None, compression: 3 });
    }

    #[test]
    fn what_is_known_about_the_files_goes_before_the_level_and_after_the_owner() {
        let s = stored(&[(COMPRESSION_SETTING, json!(7)), (LANGUAGES_SETTING, json!({"rust": {"level": "small"}, "node": {"compression": 6}}))]);
        let p = CategoryId::new();
        assert_eq!(["go", "node", "rust"].map(|l| s.compression(p, l, Some(1))), [7, 6, 1]);
        assert_eq!(s.compression(p, "rust", None), 10);
        assert_eq!(stored(&[]).compression(p, "node", Some(1)), 1);
        assert!(s.chooses(BuildLevel::Small) && !s.chooses(BuildLevel::Smallest));
    }

    #[test]
    fn a_change_writes_what_differs_and_forgets_an_empty_rule() {
        let project = CategoryId::new();
        let s = stored(&[(LEVEL_SETTING, json!("small")), (COMPRESS_AFTER_SETTING, json!(20)), (DELETE_AFTER_SETTING, json!(9)), (LANGUAGES_SETTING, json!({"rust": {"level": "fastest"}, "node": {"compression": 6}}))]);
        let mut rule = s.rule(&BuildScope::All);
        assert_eq!(s.change(&BuildScope::All, rule.clone()), []);
        // Another level: the time it was compressed after belonged to the old one.
        rule.choose(Some(BuildLevel::Smallest));
        assert_eq!(s.change(&BuildScope::All, rule), [(LEVEL_SETTING, json!("smallest")), (COMPRESS_AFTER_SETTING, Value::Null)]);
        assert_eq!(s.change(&BuildScope::Language("rust".into()), BuildRule::default()), [(LANGUAGES_SETTING, json!({"node": {"compression": 6}}))]);
        let rule = BuildRule { delete_after_days: Some(3), ..Default::default() };
        let w = s.change(&BuildScope::Project(project), rule.clone());
        assert_eq!(w, [(PROJECTS_SETTING, json!({project.to_string(): {"delete_after_days": 3}}))]);
        assert_eq!(BuildStoreSettings::read(|k| w.iter().find(|(key, _)| *key == k).map(|(_, v)| v.clone())).rule(&BuildScope::Project(project)), rule);
    }

    #[test]
    fn sizes_read_as_in_the_finder() {
        for (n, s) in [(0, "0 bytes"), (4_096, "4 KB"), (999_900, "1 MB"), (82_400_000, "82 MB"), (999_900_000, "1.00 GB"), (36_540_000_000, "36.54 GB"), (2_000_000_000_000, "2.00 TB")] {
            assert_eq!(disk_size(n), s);
        }
    }

    #[test]
    fn what_cannot_be_read_deletes_nothing() {
        let s = stored(&[(LEVEL_SETTING, json!("tiny")), (LIMIT_SETTING, json!(0)), (DELETE_AFTER_SETTING, json!(0)), (LANGUAGES_SETTING, json!([1]))]);
        assert_eq!(s, BuildStoreSettings::default());
    }

    #[test]
    fn a_value_that_would_not_be_read_as_meant_is_refused() {
        for (k, v) in [
            (LEVEL_SETTING, json!("tiny")),
            (LIMIT_SETTING, json!(0)),
            (LIMIT_SETTING, json!("20")),
            (COMPRESS_AFTER_SETTING, json!(-1)),
            (DELETE_AFTER_SETTING, json!(0)),
            (COMPRESSION_SETTING, json!(20)),
            (LANGUAGES_SETTING, json!({"rust": {"levle": "small"}})),
            (PROJECTS_SETTING, json!({"not an id": {}})),
            ("storage.builds.other", json!(1)),
        ] {
            assert!(check_setting(k, &v).is_err(), "{k} {v}");
        }
        for (k, v) in [(LEVEL_SETTING, json!("small")), (LIMIT_SETTING, json!(20)), (LIMIT_SETTING, Value::Null), (COMPRESS_AFTER_SETTING, json!(0)), (LANGUAGES_SETTING, json!({"rust": {"compression": 19}})), ("ui.layout", json!("tiny"))] {
            assert_eq!(check_setting(k, &v), Ok(()), "{k} {v}");
        }
    }
}
