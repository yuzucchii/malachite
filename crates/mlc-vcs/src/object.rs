//! The object model: blobs, per-directory trees and changesets (rmp-encoded).

use crate::error::{Result, VcsError};
use crate::id::{ObjectId, ObjectKind};
use mlc_protocol::{AgentId, Author, ChangesetId, ChangesetInfo};
use serde::{Deserialize, Serialize};

/// What a tree entry points at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
}

/// One entry of a directory tree.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TreeEntry {
    pub name: String,
    pub kind: EntryKind,
    pub hash: ObjectId,
    pub exec: bool,
}

/// A directory: entries sorted by name.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tree {
    pub entries: Vec<TreeEntry>,
}

impl Tree {
    pub fn get(&self, name: &str) -> Option<&TreeEntry> {
        self.entries.binary_search_by(|e| e.name.as_str().cmp(name)).ok().map(|i| &self.entries[i])
    }

    pub fn encode(&self) -> Vec<u8> {
        rmp_serde::to_vec(self).expect("tree encodes")
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        rmp_serde::from_slice(b).map_err(|e| VcsError::Corrupt(format!("tree: {e}")))
    }
}

/// A changeset (commit).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Changeset {
    /// 0, 1 or 2 parents.
    pub parents: Vec<ChangesetId>,
    pub tree: ObjectId,
    /// `human`, `system` or `agent:<ulid>`.
    pub author: String,
    pub branch: String,
    pub message: String,
    pub time_ms: u64,
    /// 1 + max(parent generations); roots are 1.
    pub generation: u64,
    /// Number of paths changed relative to the first parent.
    pub files_changed: u32,
    /// Paths left with conflict markers by a merge.
    pub conflicts: Vec<String>,
}

impl Changeset {
    pub fn encode(&self) -> Vec<u8> {
        rmp_serde::to_vec(self).expect("changeset encodes")
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        rmp_serde::from_slice(b).map_err(|e| VcsError::Corrupt(format!("changeset: {e}")))
    }

    pub fn id(&self) -> ChangesetId {
        ObjectId::compute(ObjectKind::Changeset, &self.encode()).into()
    }

    pub fn author(&self) -> Author {
        author_from_str(&self.author)
    }

    pub fn info(&self, id: ChangesetId) -> ChangesetInfo {
        ChangesetInfo {
            id,
            parents: self.parents.clone(),
            author: self.author(),
            branch: self.branch.clone(),
            message: self.message.clone(),
            created_ms: self.time_ms,
            files_changed: self.files_changed,
        }
    }
}

pub(crate) fn author_to_string(a: &Author) -> String {
    match a {
        Author::Human => "human".into(),
        Author::System => "system".into(),
        Author::Agent(id) => format!("agent:{id}"),
    }
}

pub(crate) fn author_from_str(s: &str) -> Author {
    match s {
        "human" => Author::Human,
        "system" => Author::System,
        _ => s
            .strip_prefix("agent:")
            .and_then(|id| id.parse::<AgentId>().ok())
            .map(Author::Agent)
            .unwrap_or(Author::System),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let t = Tree {
            entries: vec![TreeEntry { name: "a".into(), kind: EntryKind::File, hash: ObjectId([3; 32]), exec: true }],
        };
        assert_eq!(Tree::decode(&t.encode()).unwrap(), t);
        let a = Author::Agent(AgentId::new());
        let cs = Changeset {
            parents: vec![ChangesetId([1; 32])],
            tree: ObjectId([2; 32]),
            author: author_to_string(&a),
            branch: "main".into(),
            message: "m".into(),
            time_ms: 5,
            generation: 2,
            files_changed: 1,
            conflicts: vec![],
        };
        let d = Changeset::decode(&cs.encode()).unwrap();
        assert_eq!(d, cs);
        assert_eq!(d.author(), a);
        assert_eq!(cs.id(), d.id());
    }
}
