//! The object model: blobs, per-directory trees, changesets and file
//! versions (rmp-encoded).
//!
//! **File versions** (per-file history, `docs/VCS_FINGERPRINT_PLAN.md` §2,
//! the Mercurial filelog analogue): a tree entry of a file names the version
//! it holds next to its fingerprint (the blob id of its contents). A version
//! records the fingerprint, the version(s) it was derived from and the change
//! that introduced it. Trees written before file versions existed have no
//! version in their entries; such an entry reads as a parentless version
//! ([`FileVersion::root`]), which is stored only once something derives
//! from it. Old repositories therefore open and keep working unchanged.

use crate::error::{Result, VcsError};
use crate::id::{ObjectId, ObjectKind};
use crate::refs::validate_branch_name;
use crate::repo::MAX_DIFF_FILES;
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
    /// Directory: the subtree. File or symlink: the fingerprint (blob id) of
    /// its contents.
    pub hash: ObjectId,
    pub exec: bool,
    /// File or symlink: its [`FileVersion`] (`None` in trees written before
    /// file versions existed: read as [`FileVersion::root`] of `hash`).
    /// Encoded only when present, as the last field, so a tree without
    /// versions keeps its pre-version encoding (and id), and old trees decode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<ObjectId>,
}

impl TreeEntry {
    /// The version of a file entry, legacy entries included (their implicit
    /// [`FileVersion::root`]). `None` for directories.
    pub fn file_version(&self) -> Option<ObjectId> {
        match self.kind {
            EntryKind::Dir => None,
            _ => Some(self.version.unwrap_or_else(|| FileVersion::root(self.hash).id())),
        }
    }
}

/// One version of a file (a Mercurial filelog node).
///
/// Its id is BLAKE3 of the record, so two histories that reach the same
/// contents keep separate versions (different `change`) but share the one
/// stored copy of the contents (the fingerprint).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileVersion {
    /// Blob id of the contents.
    pub fingerprint: ObjectId,
    /// The version(s) this one was derived from: none for a new file (or one
    /// whose history starts here), one for an edit or a move, two for a merge
    /// (ours first).
    pub parents: Vec<ObjectId>,
    /// The change that introduced this version: the [`change_key`] of its
    /// changeset (a changeset's id depends on its tree, which depends on this
    /// record, so the id itself cannot be stored here). NULL for
    /// [`FileVersion::root`].
    pub change: ObjectId,
    /// 1 + the highest parent generation; parentless versions are 1.
    pub generation: u64,
}

impl FileVersion {
    /// The parentless version a pre-version tree entry with contents
    /// `fingerprint` reads as. Deterministic: equal contents give one id.
    pub fn root(fingerprint: ObjectId) -> FileVersion {
        FileVersion { fingerprint, parents: vec![], change: ObjectId::NULL, generation: 1 }
    }

    pub fn encode(&self) -> Vec<u8> {
        rmp_serde::to_vec(self).expect("file version encodes")
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        rmp_serde::from_slice(b).map_err(|e| VcsError::Corrupt(format!("file version: {e}")))
    }

    pub fn id(&self) -> ObjectId {
        ObjectId::compute(ObjectKind::FileVersion, &self.encode())
    }
}

/// Identifies a change before its changeset id exists: BLAKE3 of the
/// changeset's header (non-NULL parents, author, branch, message, time).
/// [`Changeset::change_key`] recomputes it from a stored changeset, which is
/// how a [`FileVersion::change`] is mapped back to its changeset.
pub fn change_key(parents: &[ChangesetId], author: &str, branch: &str, message: &str, time_ms: u64) -> ObjectId {
    let body = rmp_serde::to_vec(&(parents, author, branch, message, time_ms)).expect("change header encodes");
    ObjectId(blake3::Hasher::new_derive_key("mlc-vcs change key v1").update(&body).finalize().into())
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

    /// The key the file versions this changeset introduced carry
    /// ([`FileVersion::change`]).
    pub fn change_key(&self) -> ObjectId {
        change_key(&self.parents, &self.author, &self.branch, &self.message, self.time_ms)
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

impl Changeset {
    /// Memory it takes, roughly.
    pub(crate) fn memory(&self) -> usize {
        let conflicts: usize = self.conflicts.iter().map(|path| path.len() + 40).sum();
        300 + self.author.len() + self.branch.len() + self.message.len() + conflicts
    }
}

/// Check an object that came from outside. It must be encoded exactly as we would
/// encode it, and a tree may only hold names that are safe to write to disk.
pub(crate) fn validate(kind: ObjectKind, body: &[u8]) -> Result<()> {
    /// The last millisecond JavaScript has a date for.
    const MAX_TIME: u64 = 8_640_000_000_000_000;
    let ok = match kind {
        ObjectKind::Blob => true,
        ObjectKind::Tree => Tree::decode(body).is_ok_and(|t| {
            !t.entries.is_empty()
                && t.entries.is_sorted_by(|a, b| a.name < b.name)
                && t.entries.iter().all(|e| is_safe_name(&e.name) && !e.hash.is_null())
                && t.entries.iter().all(|e| e.kind != EntryKind::Dir || (!e.exec && e.version.is_none()))
                && t.encode() == body
        }),
        ObjectKind::FileVersion => FileVersion::decode(body).is_ok_and(|v| {
            v.parents.len() <= 2
                && (v.parents.len() < 2 || v.parents[0] != v.parents[1])
                && (!v.change.is_null() || v.parents.is_empty())
                && v.encode() == body
        }),
        ObjectKind::Changeset => Changeset::decode(body).is_ok_and(|c| {
            c.parents.len() <= 2
                && !c.parents.contains(&ChangesetId::NULL)
                && author_to_string(&c.author()) == c.author
                && validate_branch_name(&c.branch).is_ok()
                && c.time_ms <= MAX_TIME
                && c.conflicts.len() <= MAX_DIFF_FILES
                && c.conflicts.is_sorted_by(|a, b| a < b)
                && c.encode() == body
        }),
    };
    if ok { Ok(()) } else { Err(VcsError::Invalid(format!("malformed or unsafe {kind:?}").to_lowercase())) }
}

/// Does `name` stay in its directory when it is written to disk? Git's own folder
/// is refused in every spelling that some disk takes for it, as git does: a
/// config or hook planted there would run code.
fn is_safe_name(name: &str) -> bool {
    let ignored = |c: &char| matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}');
    let seen_by_disk: String = name.chars().filter(|c| !ignored(c)).take_while(|c| *c != ':').collect();
    let seen_by_disk = seen_by_disk.trim_end_matches(['.', ' ']).to_ascii_lowercase();
    !matches!(name, "" | "." | "..")
        && name.len() <= 255
        && !name.contains(['/', '\\', '\0'])
        && !matches!(&*seen_by_disk, ".git" | "git~1")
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
            entries: vec![TreeEntry {
                name: "a".into(),
                kind: EntryKind::File,
                hash: ObjectId([3; 32]),
                exec: true,
                version: None,
            }],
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
        assert_eq!(cs.change_key(), change_key(&cs.parents, &cs.author, "main", "m", 5));
        assert_ne!(cs.change_key(), change_key(&cs.parents, &cs.author, "main", "m", 6));
    }

    /// The pre-version tree encoding (4-field entries), as older builds wrote it.
    #[derive(Serialize)]
    struct OldEntry {
        name: String,
        kind: EntryKind,
        hash: ObjectId,
        exec: bool,
    }

    #[derive(Serialize)]
    struct OldTree {
        entries: Vec<OldEntry>,
    }

    #[test]
    fn trees_without_versions_keep_their_encoding_and_old_trees_decode() {
        let old = OldTree {
            entries: vec![
                OldEntry { name: "a".into(), kind: EntryKind::File, hash: ObjectId([3; 32]), exec: true },
                OldEntry { name: "d".into(), kind: EntryKind::Dir, hash: ObjectId([4; 32]), exec: false },
            ],
        };
        let bytes = rmp_serde::to_vec(&old).unwrap();
        let t = Tree::decode(&bytes).unwrap();
        assert_eq!(t.entries[0].version, None);
        assert_eq!(t.encode(), bytes, "no versions: byte-identical to the old encoding (same tree id)");
        assert_eq!(t.entries[0].file_version(), Some(FileVersion::root(ObjectId([3; 32])).id()));
        assert_eq!(t.entries[1].file_version(), None);
        // With a version the entry grows a fifth field and round-trips.
        let mut v = t.clone();
        v.entries[0].version = Some(ObjectId([5; 32]));
        let vb = v.encode();
        assert_ne!(vb, bytes);
        assert_eq!(Tree::decode(&vb).unwrap(), v);
    }

    #[test]
    fn file_version_roundtrip_and_ids() {
        let fp = ObjectId([1; 32]);
        let root = FileVersion::root(fp);
        assert_eq!(root.id(), FileVersion::root(fp).id(), "deterministic");
        let v = FileVersion { fingerprint: fp, parents: vec![root.id()], change: ObjectId([2; 32]), generation: 2 };
        assert_eq!(FileVersion::decode(&v.encode()).unwrap(), v);
        let w = FileVersion { change: ObjectId([3; 32]), ..v.clone() };
        assert_ne!(v.id(), w.id(), "same contents, different change: separate versions");
        assert!(FileVersion::decode(b"\xc1").is_err());
    }
}
