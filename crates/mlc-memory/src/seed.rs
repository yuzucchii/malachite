//! Alias-map proposals (`mlc memory seed-aliases`): mine decision titles and
//! change messages for abbreviations ("GC" next to "garbage collection") and
//! write them to `aliases.proposed.toml` for the user to merge by hand.
//! `aliases.toml` itself is never written.

use crate::config::{AliasMap, toml_str};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub const PROPOSAL_FILE: &str = "aliases.proposed.toml";

/// Titles listed at most, for reference, in the proposal's comments.
const MAX_LISTED_TITLES: usize = 60;

const STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "in", "into", "is", "it", "its", "of", "on", "or",
    "the", "to", "with", "no", "not", "per", "via",
];

/// A proposed alias map.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AliasProposal {
    /// abbreviation → phrases it stands for.
    pub entries: BTreeMap<String, Vec<String>>,
    /// Source titles (for the comments).
    pub titles: Vec<String>,
}

impl AliasProposal {
    pub fn len(&self) -> usize { self.entries.len() }

    pub fn is_empty(&self) -> bool { self.entries.is_empty() }

    /// The proposal as TOML text (entries plus commented source titles).
    pub fn to_toml(&self) -> String {
        let mut s = String::from(
            "# Proposed memory aliases (written by `mlc memory seed-aliases`).\n\
             # Nothing here is used. Copy the entries you want into aliases.toml\n\
             # (same directory); Malachite never edits that file.\n\
             # Format: query term = [\"alternate term\", …]\n\n",
        );
        if self.entries.is_empty() {
            s.push_str("# No abbreviations found in the sources.\n");
        }
        for (k, v) in &self.entries {
            let vs: Vec<String> = v.iter().map(|x| toml_str(x)).collect();
            s.push_str(&format!("{} = [{}]\n", toml_str(k), vs.join(", ")));
        }
        if !self.titles.is_empty() {
            s.push_str("\n# Sources (decision titles and change messages), for writing more by hand:\n");
            for t in self.titles.iter().take(MAX_LISTED_TITLES) {
                s.push_str(&format!("#   {}\n", t.replace('\n', " ")));
            }
            if self.titles.len() > MAX_LISTED_TITLES {
                s.push_str(&format!("#   … and {} more\n", self.titles.len() - MAX_LISTED_TITLES));
            }
        }
        s
    }
}

/// Titles of a decisions log: markdown headings and the bold lead of list items
/// (`1. **Own VCS with git at the edge.** …`).
pub fn decision_titles(markdown: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in markdown.lines() {
        let t = line.trim();
        if let Some(h) = t.strip_prefix('#') {
            let h = h.trim_start_matches('#').trim();
            if !h.is_empty() {
                out.push(h.to_string());
            }
            continue;
        }
        let item = t
            .trim_start_matches(|c: char| c.is_ascii_digit())
            .trim_start_matches(['.', ')', '-', '*'])
            .trim_start();
        if let Some(rest) = item.strip_prefix("**")
            && let Some(end) = rest.find("**")
        {
            let title = rest[..end].trim().trim_end_matches(['.', ':']).trim();
            if !title.is_empty() {
                out.push(title.to_string());
            }
        }
    }
    out
}

fn words(s: &str) -> Vec<String> {
    s.split(|c: char| !(c.is_alphanumeric() || c == '\''))
        .filter(|w| !w.is_empty())
        .map(|w| w.trim_matches('\'').to_lowercase())
        .filter(|w| !w.is_empty())
        .collect()
}

/// Propose `abbreviation → phrase` entries: a run of 2–4 consecutive
/// non-stopwords in a title whose initials form a word that appears on its own
/// somewhere in the sources. Entries already in `existing` are left out.
pub fn propose(decision_titles: &[String], change_messages: &[String], existing: &AliasMap) -> AliasProposal {
    let titles: Vec<String> = decision_titles
        .iter()
        .chain(change_messages.iter())
        .map(|m| m.lines().next().unwrap_or("").trim().to_string())
        .filter(|t| !t.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let all_text: Vec<&String> = decision_titles.iter().chain(change_messages.iter()).collect();
    let tokens: BTreeSet<String> = all_text.iter().flat_map(|t| words(t)).collect();

    let mut entries: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for t in &titles {
        let ws = words(t);
        for start in 0..ws.len() {
            for len in 2..=4 {
                let Some(run) = ws.get(start..start + len) else { break };
                if run.iter().any(|w| STOPWORDS.contains(&w.as_str()) || w.chars().all(|c| c.is_ascii_digit())) {
                    break;
                }
                let abbr: String = run.iter().filter_map(|w| w.chars().next()).collect();
                if abbr.chars().count() < 2 || !tokens.contains(&abbr) || run.iter().any(|w| *w == abbr) {
                    continue;
                }
                let phrase = run.join(" ");
                if existing.get(&abbr).is_some_and(|v| v.contains(&phrase)) {
                    continue;
                }
                let e = entries.entry(abbr).or_default();
                if !e.contains(&phrase) {
                    e.push(phrase);
                }
            }
        }
    }
    AliasProposal { entries, titles }
}

/// Write the proposal to `dir/aliases.proposed.toml` (replacing an older
/// proposal) and return its path. Creates `dir` if needed.
pub fn write_proposal(dir: &Path, p: &AliasProposal) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(PROPOSAL_FILE);
    let tmp = dir.join(format!(".{PROPOSAL_FILE}.tmp"));
    std::fs::write(&tmp, p.to_toml())?;
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_from_a_decisions_log() {
        let md = "# Decisions log\n\n1. **Own VCS with git at the edge.** text\n2. plain item\n### VCS GC is porcelain-only (owner)\n- **Daemon + thin clients:** x\n";
        assert_eq!(
            decision_titles(md),
            ["Decisions log", "Own VCS with git at the edge", "VCS GC is porcelain-only (owner)", "Daemon + thin clients"]
        );
    }

    #[test]
    fn proposes_abbreviations_seen_in_the_sources() {
        let titles = vec!["Garbage collection never blocks porcelain".to_string(), "Model Context Protocol bridge".into()];
        let msgs = vec!["store: GC never blocks\n\ndetails".to_string(), "fix the mcp server".into(), "Version control system".into()];
        let p = propose(&titles, &msgs, &AliasMap::default());
        assert_eq!(p.entries.get("gc").unwrap(), &["garbage collection"]);
        assert_eq!(p.entries.get("mcp").unwrap(), &["model context protocol"]);
        assert!(!p.entries.contains_key("vcs"), "`vcs` never appears on its own");
        let toml = p.to_toml();
        let reparsed = AliasMap::parse(&toml).unwrap();
        assert_eq!(reparsed.get("gc").unwrap(), ["garbage collection"]);
        assert!(toml.contains("#   store: GC never blocks"), "{toml}");

        let existing = AliasMap::from_pairs([("gc", vec!["garbage collection"])]);
        assert!(!propose(&titles, &msgs, &existing).entries.contains_key("gc"));
    }

    #[test]
    fn writes_only_the_proposal_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("aliases.toml"), "mine = [\"keep\"]\n").unwrap();
        let p = propose(&["Garbage collection".into()], &["gc".into()], &AliasMap::default());
        let path = write_proposal(dir.path(), &p).unwrap();
        assert_eq!(path, dir.path().join(PROPOSAL_FILE));
        assert_eq!(std::fs::read_to_string(dir.path().join("aliases.toml")).unwrap(), "mine = [\"keep\"]\n");
        let names: BTreeSet<String> =
            std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names, BTreeSet::from(["aliases.toml".to_string(), PROPOSAL_FILE.to_string()]));
    }
}
