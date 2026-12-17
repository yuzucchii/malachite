//! Memory records and retrieval results (docs/specs/memory-retrieval.md).
//!
//! Memory is per category (project) plus a global tier. Searchable records are
//! short (decisions, constraints, one-line session summaries) and carry
//! provenance: the change they were written on and `(path, version)` pins. A
//! record is *stale* when a pinned path has changed since. Verbose transcripts
//! are not copied here: a record points at the room it came from.
//!
//! Additive contract: everything in this module is new; nothing existing changed.

use crate::ids::{CategoryId, ChangesetId, MemoryId, MessageId};
use crate::model::{Author, Room};
use crate::Millis;
use serde::{Deserialize, Serialize};

/// What a record is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    Decision,
    Constraint,
    /// A one-line summary of a work session.
    Session,
    #[default]
    Other,
}

impl MemoryKind {
    pub const ALL: [MemoryKind; 4] = [MemoryKind::Decision, MemoryKind::Constraint, MemoryKind::Session, MemoryKind::Other];
    pub fn as_str(self) -> &'static str {
        match self {
            MemoryKind::Decision => "decision",
            MemoryKind::Constraint => "constraint",
            MemoryKind::Session => "session",
            MemoryKind::Other => "other",
        }
    }
}

impl std::str::FromStr for MemoryKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        MemoryKind::ALL
            .into_iter()
            .find(|k| k.as_str().eq_ignore_ascii_case(s.trim()))
            .ok_or_else(|| format!("unknown memory kind `{s}` (decision, constraint, session or other)"))
    }
}

/// Which corpus a record belongs to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryTier {
    /// Matched by `memory_search`. Short, with provenance; agent writes need review.
    #[default]
    Searchable,
    /// Never matched; reachable by id (and through links) only. Free to write.
    /// Holds no transcript of its own: it points at existing room messages
    /// ([`MemoryRecord::messages`]) by id.
    Unindexed,
}

/// A pinned source: `path` (project-relative, `/`-separated) at `version`
/// (an opaque content version of that file, compared for equality only).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MemoryPin {
    pub path: String,
    pub version: String,
}

/// A memory record.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MemoryRecord {
    pub id: MemoryId,
    /// `None` = the global tier (shared by every project).
    pub category: Option<CategoryId>,
    pub tier: MemoryTier,
    pub kind: MemoryKind,
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    pub author: Author,
    /// The room whose transcript this was written in (the non-indexed tier, by id).
    pub session: Option<Room>,
    pub created_ms: Millis,
    /// The change the record was written on.
    pub changeset: Option<ChangesetId>,
    pub pins: Vec<MemoryPin>,
    /// Written by an agent and not yet accepted by a human.
    pub needs_review: bool,
    /// Ancestry: records this one was derived from.
    pub derived_from: Vec<MemoryId>,
    /// Records this one depends on.
    pub depends_on: Vec<MemoryId>,
    /// Room messages the record points at (by id; the transcript stays in the room).
    #[serde(default)]
    pub messages: Vec<MessageId>,
}

/// A record to write. The daemon fills id, author, time, change and pin versions.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NewMemory {
    /// `None` = global tier.
    pub category: Option<CategoryId>,
    #[serde(default)]
    pub tier: MemoryTier,
    #[serde(default)]
    pub kind: MemoryKind,
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Paths to pin at their current version (project-relative).
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub derived_from: Vec<MemoryId>,
    #[serde(default)]
    pub depends_on: Vec<MemoryId>,
    /// Existing room messages the record points at. Required for the
    /// unindexed tier (that is all it holds); optional for searchable records.
    #[serde(default)]
    pub messages: Vec<MessageId>,
}

/// Where a hit comes from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MemoryProvenance {
    pub author: Author,
    pub created_ms: Millis,
    pub changeset: Option<ChangesetId>,
    pub pins: Vec<MemoryPin>,
    pub session: Option<Room>,
}

/// One ranked hit: enough to triage without fetching the record.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MemoryHit {
    pub id: MemoryId,
    pub kind: MemoryKind,
    /// `None` = global tier.
    pub category: Option<CategoryId>,
    pub title: String,
    /// Bounded excerpt of the body around the match.
    pub snippet: String,
    pub score: f32,
    pub provenance: MemoryProvenance,
    /// A pinned path changed (or disappeared) since the record was written.
    pub stale: bool,
    /// The pinned paths that changed.
    pub stale_paths: Vec<String>,
    pub needs_review: bool,
    /// A near-miss below the normal relevance threshold (only when nothing matched).
    pub low_confidence: bool,
}

/// Results of one query of a batch.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MemoryResultGroup {
    pub query: String,
    /// Alternate queries the alias map added (`aliases.toml`).
    pub expanded: Vec<String>,
    pub hits: Vec<MemoryHit>,
    /// Records this session already received, still matching (ids only, best
    /// first; at most as many as the group's hit limit).
    pub already_seen: Vec<MemoryId>,
    /// Further already-received matches left out of `already_seen`.
    #[serde(default)]
    pub already_seen_omitted: u32,
    /// More records matched than the cap allows.
    pub truncated: bool,
    /// How many matching records were left out.
    pub omitted: u32,
    /// Advice: narrow the query, query too short, nothing found…
    pub hint: Option<String>,
    /// Terms worth trying (alias-map entries close to the query).
    pub suggestions: Vec<String>,
}

/// Answer to `memory_search`: one group per query, in order.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MemorySearchResult {
    pub groups: Vec<MemoryResultGroup>,
    /// Advice about the call as a whole (e.g. no query given).
    pub hint: Option<String>,
    /// Problems with the hand-edited config (defaults were used instead).
    pub warnings: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_and_defaults() {
        let r = MemoryRecord {
            id: MemoryId::new(),
            category: None,
            tier: MemoryTier::Searchable,
            kind: MemoryKind::Decision,
            title: "t".into(),
            body: "b".into(),
            tags: vec!["x".into()],
            author: Author::Human,
            session: None,
            created_ms: 1,
            changeset: Some(ChangesetId([1; 32])),
            pins: vec![MemoryPin { path: "a.rs".into(), version: "v1".into() }],
            needs_review: false,
            derived_from: vec![],
            depends_on: vec![],
            messages: vec![MessageId::new()],
        };
        let j = serde_json::to_string(&r).unwrap();
        assert_eq!(serde_json::from_str::<MemoryRecord>(&j).unwrap(), r);
        let n: NewMemory = serde_json::from_str(r#"{"category":null,"title":"x"}"#).unwrap();
        assert_eq!((n.kind, n.tier), (MemoryKind::Other, MemoryTier::Searchable));
        assert_eq!("Decision".parse::<MemoryKind>().unwrap(), MemoryKind::Decision);
        assert!("nope".parse::<MemoryKind>().is_err());
    }
}
