//! # mlc-memory — fuzzy-first, graph-aware memory retrieval
//!
//! Spec: `docs/specs/memory-retrieval.md`. Memory is per category (project)
//! plus a global tier; a search covers the current category and the global tier.
//!
//! * [`retrieval`]: the search. The ranking weights are constants at the top of
//!   that module; [`Config`] overrides them from `$MLC_HOME/memory/weights.toml`
//!   and adds the alias map (`aliases.toml`). Both files are hand-edited.
//! * [`seed`]: alias-map proposals from decision titles and change messages
//!   (written to `aliases.proposed.toml`, never merged silently).
//! * [`check_write`]: what a record must look like (searchable: short, with
//!   provenance; unindexed: references to room messages).
//!
//! **No index, by construction.** Searching needs nothing prepared in advance:
//! records come from a [`MemorySource`] at call time, matching runs per query
//! (with `mlc-index`'s fuzzy matcher), and pin versions are resolved through a
//! [`PinResolver`] only for the hits returned. This crate writes no files
//! except the alias proposal, and only when asked.
//!
//! Core-crate layering: this crate depends on `mlc-protocol` and on `mlc-index`
//! (for its fuzzy matcher; a documented exception like `providers → auth`). It
//! never touches the store or the VCS; mlcd implements the two seams.

pub mod config;
pub mod retrieval;
pub mod seed;

pub use config::{AliasMap, Config, Weights};
pub use retrieval::{
    MemorySource, NoPins, PinResolver, PinState, SearchRequest, Session, SourceError, search, DEFAULT_LIMIT, MAX_LIMIT,
};

use mlc_protocol::{MemoryTier, NewMemory};

/// Searchable titles are at most this long (characters).
pub const MAX_TITLE_CHARS: usize = 200;
/// Bodies are at most this long: memory records are short. Longer text
/// belongs in a room (the transcript); an unindexed record points at it.
pub const MAX_BODY_CHARS: usize = 2_000;
/// At most this many room messages per record.
pub const MAX_MESSAGES: usize = 64;
pub const MAX_TAGS: usize = 16;
pub const MAX_TAG_CHARS: usize = 40;
pub const MAX_PATHS: usize = 32;
pub const MAX_LINKS: usize = 32;

/// Check and tidy a record before it is written: trims the title, lowercases
/// and dedupes tags, dedupes paths and links. Errors are meant for the writer
/// (agent or human).
pub fn check_write(mut n: NewMemory) -> Result<NewMemory, String> {
    n.title = n.title.split_whitespace().collect::<Vec<_>>().join(" ");
    if n.title.is_empty() {
        return Err("a memory record needs a title".into());
    }
    if n.title.chars().count() > MAX_TITLE_CHARS {
        return Err(format!("the title is longer than {MAX_TITLE_CHARS} characters: keep it to one line"));
    }
    n.body = n.body.trim().to_string();
    if n.body.chars().count() > MAX_BODY_CHARS {
        return Err(format!(
            "the body is longer than {MAX_BODY_CHARS} characters: memory records are short (a decision, a constraint, a one-line summary). Put the details in a message and point at it with `messages`"
        ));
    }
    let mut messages = Vec::with_capacity(n.messages.len());
    for m in &n.messages {
        if !messages.contains(m) {
            messages.push(*m);
        }
    }
    if messages.len() > MAX_MESSAGES {
        return Err(format!("at most {MAX_MESSAGES} messages"));
    }
    if n.tier == MemoryTier::Unindexed && messages.is_empty() {
        return Err(
            "an unindexed record points at room messages: list their ids in `messages` (it holds no text of its own beyond a short note)"
                .into(),
        );
    }
    n.messages = messages;
    let mut tags: Vec<String> = Vec::new();
    for t in &n.tags {
        let t = t.trim().trim_start_matches('#').to_lowercase();
        if t.is_empty() || tags.contains(&t) {
            continue;
        }
        if t.chars().count() > MAX_TAG_CHARS {
            return Err(format!("tag `{t}` is longer than {MAX_TAG_CHARS} characters"));
        }
        tags.push(t);
    }
    if tags.len() > MAX_TAGS {
        return Err(format!("at most {MAX_TAGS} tags"));
    }
    n.tags = tags;
    let mut paths: Vec<String> = Vec::new();
    for p in &n.paths {
        let p = p.trim().trim_start_matches("./").to_string();
        if !p.is_empty() && !paths.contains(&p) {
            paths.push(p);
        }
    }
    if paths.len() > MAX_PATHS {
        return Err(format!("at most {MAX_PATHS} pinned paths"));
    }
    n.paths = paths;
    n.derived_from = unique(&n.derived_from);
    n.depends_on = unique(&n.depends_on);
    if n.derived_from.len() + n.depends_on.len() > MAX_LINKS {
        return Err(format!("at most {MAX_LINKS} links"));
    }
    Ok(n)
}

/// `ids` without repeats, first occurrence kept (the store keeps one row per link).
fn unique(ids: &[mlc_protocol::MemoryId]) -> Vec<mlc_protocol::MemoryId> {
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if !out.contains(id) {
            out.push(*id);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_write_tidies_and_bounds() {
        let n = check_write(NewMemory {
            title: "  Use   WAL  ".into(),
            body: " why \n".into(),
            tags: vec!["#Store".into(), "store".into(), " ".into()],
            paths: vec!["./src/a.rs".into(), "src/a.rs".into()],
            ..Default::default()
        })
        .unwrap();
        assert_eq!((n.title.as_str(), n.body.as_str()), ("Use WAL", "why"));
        assert_eq!(n.tags, ["store"]);
        assert_eq!(n.paths, ["src/a.rs"]);
        assert!(check_write(NewMemory { title: " ".into(), ..Default::default() }).is_err());
        let long = "x".repeat(MAX_BODY_CHARS + 1);
        assert!(check_write(NewMemory { title: "t".into(), body: long.clone(), ..Default::default() }).is_err());
        let m = mlc_protocol::MessageId::new();
        let unindexed = |messages| NewMemory { title: "t".into(), tier: MemoryTier::Unindexed, messages, ..Default::default() };
        assert!(check_write(unindexed(vec![])).unwrap_err().contains("messages"), "unindexed = message references");
        assert_eq!(check_write(unindexed(vec![m, m])).unwrap().messages, [m]);
        assert!(check_write(NewMemory { body: long, ..unindexed(vec![m]) }).is_err(), "no transcript copies");
    }

    #[test]
    fn check_write_dedupes_links_anywhere_in_the_list() {
        let (a, b) = (mlc_protocol::MemoryId::new(), mlc_protocol::MemoryId::new());
        let n = check_write(NewMemory { title: "t".into(), derived_from: vec![a, b, a], depends_on: vec![b, a, b], ..Default::default() })
            .unwrap();
        assert_eq!((n.derived_from, n.depends_on), (vec![a, b], vec![b, a]));
        let many: Vec<_> = std::iter::repeat_n(a, MAX_LINKS + 5).collect();
        assert!(check_write(NewMemory { title: "t".into(), derived_from: many, ..Default::default() }).is_ok(), "repeats do not count");
    }
}
