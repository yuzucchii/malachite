//! The per-file merge engine (`docs/VCS_FINGERPRINT_PLAN.md` §5, milestone F1).
//!
//! The tree walk is a 3-way merge against the project merge base, so
//! identical subtrees are short-circuited by hash and the cost is
//! proportional to the directories both sides changed. A file both sides
//! changed (since that base) is decided per file, along its own history
//! ([`crate::FileVersion`] parents), in this order:
//!
//! 1. **Same contents** on both sides: nothing to merge (the version follows
//!    [`VersionCtx::merge_version`]).
//! 2. **Only one side changed it** since the file's own common ancestor
//!    ([`common_ancestor_heads`] over versions, not changesets): take that
//!    side. Criss-cross project histories therefore resolve per file. A
//!    criss-cross *file* history has two ancestor heads; if their contents
//!    differ, the ancestor is their own clean line merge (a virtual
//!    ancestor, as git's recursive strategy; recursively, a few levels
//!    deep). With no clean virtual ancestor, or more than two disagreeing
//!    heads, rules 2 and 4 do not apply.
//! 3. **One side's version descends from the other's:** take the descendant.
//!    (With exact versions this is already covered by 2; kept as its own rule.)
//! 4. **Premerge:** a line merge ([`crate::lines`]) of the file ancestor's contents
//!    (the project base's for a pre-version file, see below; empty if the
//!    histories are unrelated) with both sides, for text files
//!    under [`crate::MAX_DIFF_INPUT`] only. A clean result is a new version with
//!    both sides as parents, introduced by the merge itself.
//! 5. Otherwise the file is **unresolved**: a [`Conflict`] lists what ours,
//!    theirs and the ancestor have. Nothing is written into the file: the
//!    merged tree holds ours as a placeholder (the caller keeps the merge
//!    pending, see `crate::pending`).
//!
//! A file whose versions share no history while one side was last written
//! before file versions existed (its history is missing, not unrelated) has
//! the project base's file as its ancestor.
//!
//! A file one side modified and the other deleted: if the survivor's contents
//! are the base's, the deletion wins. Otherwise the deleting side may have
//! **moved** it: a file that side added whose version descends from the
//! base's is the same file, so the survivor's edit is merged into it there
//! (rules 1–5 at the new path). Versions carry no path, so if the deleting
//! side removed several files sharing the base's version (same contents
//! written by one change, or pre-version files), the move is ambiguous and
//! not followed. If there is no such file, the path is unresolved (modified
//! vs deleted). A file/folder clash is unresolved too; the merged folder
//! stays in the tree until someone decides.

use crate::error::{Result, VcsError};
use crate::filelog::{VersionCtx, common_ancestor_heads, is_ancestor_with, node, read_version, version_ref};
use crate::id::{ObjectId, ObjectKind};
use crate::lines::{merge_clean, merge_work};
use crate::object::{EntryKind, Tree, TreeEntry};
use crate::store::{ObjectStore, WriteSession};
use crate::tree_ops::{self, FileMeta, Trees, write_tree};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

/// What one side of a merge has at a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MergeContent {
    /// A file (or symlink) with its contents and version.
    File(FileMeta),
    /// No file: that side deleted it (or never had it).
    Missing,
    /// A folder occupies the path on that side (file/folder clash).
    Folder,
}

impl MergeContent {
    /// The file, if this is one.
    pub fn file(&self) -> Option<&FileMeta> {
        match self {
            MergeContent::File(f) => Some(f),
            _ => None,
        }
    }
}

/// A file the engine could not merge (rule 5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Conflict {
    pub path: String,
    pub ours: MergeContent,
    pub theirs: MergeContent,
    /// The file's common ancestor, if the two histories share one.
    pub ancestor: Option<FileMeta>,
    /// `ancestor` is one of several that disagree: shown for orientation, but no base for a line merge.
    pub ambiguous_ancestor: bool,
}

pub(crate) struct MergeResult {
    /// The merged tree; an unresolved file holds ours (a clash: the folder).
    pub tree: ObjectId,
    /// Unresolved files, sorted by path.
    pub unresolved: Vec<Conflict>,
    /// Files combined by premerge (rule 4), sorted.
    pub premerged: Vec<String>,
}

/// `work`: how much the merge may take ([`crate::RepoOptions::max_work`]).
pub(crate) fn merge_trees(
    store: &ObjectStore,
    w: &mut WriteSession<'_>,
    base: &ObjectId,
    ours: &ObjectId,
    theirs: &ObjectId,
    versions: &mut VersionCtx,
    work: u64,
) -> Result<MergeResult> {
    let (trees, work) = (Trees::new(store), Work(work));
    let mut cx = Cx { store, trees, versions, work, unresolved: Vec::new(), deferred: Vec::new(), premerged: Vec::new() };
    let tree = merge_rec(&mut cx, w, "", *base, *ours, *theirs)?;
    let overrides = follow_moves(&mut cx, w, base, ours, theirs)?;
    let tree = if overrides.is_empty() { tree } else { tree_ops::apply_changes(store, w, &tree, &overrides, None)? };
    let mut unresolved = cx.unresolved;
    unresolved.sort_by(|a, b| a.path.cmp(&b.path));
    unresolved.dedup_by(|a, b| a.path == b.path);
    let mut premerged = cx.premerged;
    premerged.sort();
    Ok(MergeResult { tree, unresolved, premerged })
}

fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() { name.to_string() } else { format!("{prefix}/{name}") }
}

fn dir_of(e: Option<&TreeEntry>) -> ObjectId {
    match e {
        Some(e) if e.kind == EntryKind::Dir => e.hash,
        _ => ObjectId::NULL,
    }
}

fn file_of(e: Option<&TreeEntry>) -> Option<FileMeta> {
    e.filter(|e| e.kind != EntryKind::Dir).map(FileMeta::of_entry)
}

fn file_entry(name: &str, f: FileMeta) -> TreeEntry {
    TreeEntry { name: name.to_string(), kind: f.kind, hash: f.hash, exec: f.exec, version: f.version }
}

fn dir_entry(name: &str, hash: ObjectId) -> TreeEntry {
    TreeEntry { name: name.to_string(), kind: EntryKind::Dir, hash, exec: false, version: None }
}

/// A modified/deleted file, decided after the walk (it may have moved).
struct Deferred {
    path: String,
    base: FileMeta,
    survivor: FileMeta,
    /// The survivor is ours (theirs deleted it).
    ours_survives: bool,
}

/// What is left of the work a merge may take, in bytes read and pairs of lines compared.
struct Work(u64);

impl Work {
    fn is_limited(&self) -> bool {
        self.0 < u64::MAX
    }

    /// Use up some, if there is that much left.
    fn take(&mut self, work: u64) -> bool {
        let left = if self.is_limited() { self.0.checked_sub(work) } else { Some(self.0) };
        self.0 = left.unwrap_or(self.0);
        left.is_some()
    }

    /// [`node`]. Reading a version takes its time, however small it is, and it is read
    /// again to find the parents of the merged one.
    fn node(&mut self, store: &ObjectStore, id: &ObjectId) -> Result<(u64, Vec<ObjectId>)> {
        if !self.take(4096) {
            return Err(VcsError::TooLarge("the files have too much history for one merge".into()));
        }
        node(store, id)
    }

    /// The contents of a file, if they can be merged by lines.
    fn text(&mut self, store: &ObjectStore, id: &ObjectId) -> Result<Option<Vec<u8>>> {
        let size = store.body_len(id)?;
        let is_fine = size <= crate::MAX_DIFF_INPUT as u64 && self.take(size);
        is_fine.then(|| store.get_kind(id, ObjectKind::Blob)).transpose()
    }

    /// The clean line merge of three texts, if there is one and enough work left for it.
    fn merge_clean(&mut self, base: &[u8], ours: &[u8], theirs: &[u8]) -> Option<String> {
        let is_fine = !self.is_limited() || self.take(merge_work(base, ours) + merge_work(base, theirs));
        if is_fine { merge_clean(base, ours, theirs) } else { None }
    }
}

struct Cx<'a> {
    store: &'a ObjectStore,
    trees: Trees<'a>,
    versions: &'a mut VersionCtx,
    work: Work,
    unresolved: Vec<Conflict>,
    deferred: Vec<Deferred>,
    premerged: Vec<String>,
}

/// How a path's file came out of the per-file rules.
enum FileMerge {
    Take(Option<FileMeta>),
    Unresolved(Conflict),
    Deferred(Deferred),
}

fn merge_rec(
    cx: &mut Cx<'_>,
    w: &mut WriteSession<'_>,
    prefix: &str,
    base: ObjectId,
    ours: ObjectId,
    theirs: ObjectId,
) -> Result<ObjectId> {
    if ours == theirs || base == theirs {
        return Ok(ours);
    }
    if base == ours {
        return Ok(theirs);
    }
    let tb = cx.trees.read(&base)?;
    let to = cx.trees.read(&ours)?;
    let tt = cx.trees.read(&theirs)?;
    let mut names: Vec<&str> =
        tb.entries.iter().chain(to.entries.iter()).chain(tt.entries.iter()).map(|e| e.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    let mut out: Vec<TreeEntry> = Vec::with_capacity(names.len());
    for name in names {
        let (b, o, t) = (tb.get(name), to.get(name), tt.get(name));
        let pick = if o == t || b == t {
            o.cloned()
        } else if b == o {
            t.cloned()
        } else {
            let path = join(prefix, name);
            let (od, td) = (dir_of(o), dir_of(t));
            let dir = if !od.is_null() || !td.is_null() {
                merge_rec(cx, w, &path, dir_of(b), od, td)?
            } else {
                ObjectId::NULL
            };
            let (fo, ft) = (file_of(o), file_of(t));
            let file = merge_files(cx, w, &path, file_of(b), fo, ft)?;
            if dir.is_null() {
                match file {
                    FileMerge::Take(f) => f.map(|f| file_entry(name, f)),
                    FileMerge::Unresolved(c) => {
                        cx.unresolved.push(c);
                        fo.map(|f| file_entry(name, f))
                    }
                    FileMerge::Deferred(d) => {
                        cx.deferred.push(d);
                        fo.map(|f| file_entry(name, f))
                    }
                }
            } else {
                match file {
                    FileMerge::Take(None) => Some(dir_entry(name, dir)),
                    // A file and a folder at one path: the folder stays
                    // until someone picks.
                    _ => {
                        let side = |f: Option<FileMeta>, d: ObjectId| match (f, d.is_null()) {
                            (Some(f), _) => MergeContent::File(f),
                            (None, false) => MergeContent::Folder,
                            (None, true) => MergeContent::Missing,
                        };
                        cx.unresolved.push(Conflict {
                            path,
                            ours: side(fo, od),
                            theirs: side(ft, td),
                            ancestor: file_of(b),
                            ambiguous_ancestor: false,
                        });
                        Some(dir_entry(name, dir))
                    }
                }
            }
        };
        if let Some(e) = pick {
            out.push(e);
        }
    }
    write_tree(w, &Tree { entries: out })
}

fn merge_files(
    cx: &mut Cx<'_>,
    w: &mut WriteSession<'_>,
    path: &str,
    b: Option<FileMeta>,
    o: Option<FileMeta>,
    t: Option<FileMeta>,
) -> Result<FileMerge> {
    // `==` includes the version: "unchanged on that side" means the very
    // same entry, history included.
    if o == t || b == t {
        return Ok(FileMerge::Take(o));
    }
    if b == o {
        return Ok(FileMerge::Take(t));
    }
    match (o, t) {
        (Some(o), Some(t)) => merge_pair(cx, w, path, b, o, t),
        (Some(x), None) | (None, Some(x)) => {
            let Some(b) = b else {
                // Unreachable (`b` equals the missing side above); keep the file.
                return Ok(FileMerge::Take(Some(x)));
            };
            if b.kind == x.kind && b.hash == x.hash {
                // The survivor did not change the contents: the deletion wins.
                return Ok(FileMerge::Take(None));
            }
            Ok(FileMerge::Deferred(Deferred { path: path.to_string(), base: b, survivor: x, ours_survives: o.is_some() }))
        }
        (None, None) => Ok(FileMerge::Take(None)),
    }
}

/// Rules 1–5 for a file both sides have (`b`: the project base's file, for
/// the mode bit).
fn merge_pair(
    cx: &mut Cx<'_>,
    w: &mut WriteSession<'_>,
    path: &str,
    b: Option<FileMeta>,
    o: FileMeta,
    t: FileMeta,
) -> Result<FileMerge> {
    let store = cx.store;
    // The mode bit merges on its own: a side that changed it wins.
    let exec = if b.map(|b| b.exec) == Some(o.exec) { t.exec } else { o.exec };
    // 1. Same contents.
    if o.hash == t.hash && o.kind == t.kind {
        let version = cx.versions.merge_version(store, w, path, &o, &t, o.hash)?;
        return Ok(FileMerge::Take(Some(FileMeta { exec, version, ..o })));
    }
    let (vo, vt) = (version_ref(&o), version_ref(&t));
    let heads = common_ancestor_heads(&mut |id: &ObjectId| cx.work.node(store, id), vo, vt)?;
    // 3. One side's version descends from the other's (the common ancestor
    // of a version and its descendant is that version, and only it).
    if heads == [vo] {
        return Ok(FileMerge::Take(Some(FileMeta { exec, ..t })));
    }
    if heads == [vt] {
        return Ok(FileMerge::Take(Some(FileMeta { exec, ..o })));
    }
    // A side last written before per-file history has no history to share:
    // the project base's file is its ancestor (as before file versions).
    let legacy_base = b.filter(|_| heads.is_empty() && (o.version.is_none() || t.version.is_none()));
    let anc = match legacy_base {
        Some(b) => Ancestor::Known(b.hash),
        None => ancestor_of(store, &mut cx.work, &heads, 0)?,
    };
    // 2. Only one side changed it since the file's own ancestor.
    if let Some(a) = anc.fingerprint()
        && o.kind == t.kind
    {
        if o.hash == a {
            return Ok(FileMerge::Take(Some(FileMeta { exec, ..t })));
        }
        if t.hash == a {
            return Ok(FileMerge::Take(Some(FileMeta { exec, ..o })));
        }
    }
    // 4. Premerge: text files with a known ancestor (or none at all).
    if o.kind == EntryKind::File
        && t.kind == EntryKind::File
        && let Some(base_bytes) = anc.bytes(store, &mut cx.work)?
        && let (Some(ours), Some(theirs)) = (cx.work.text(store, &o.hash)?, cx.work.text(store, &t.hash)?)
        && let Some(merged) = cx.work.merge_clean(&base_bytes, &ours, &theirs)
    {
        let hash = w.put(ObjectKind::Blob, merged.as_bytes())?;
        let version = cx.versions.merge_version(store, w, path, &o, &t, hash)?;
        cx.premerged.push(path.to_string());
        return Ok(FileMerge::Take(Some(FileMeta { kind: EntryKind::File, hash, exec, version })));
    }
    // 5. Unresolved. The ancestor shown is the best real version.
    let ancestor = match heads.first() {
        Some(v) => {
            let fp = read_version(store, v)?.fingerprint;
            let from_base = b.filter(|b| b.hash == fp);
            Some(FileMeta {
                kind: from_base.map(|b| b.kind).unwrap_or(o.kind),
                hash: fp,
                exec: from_base.map(|b| b.exec).unwrap_or(o.exec),
                version: Some(*v),
            })
        }
        None => legacy_base,
    };
    Ok(FileMerge::Unresolved(Conflict {
        path: path.to_string(),
        ours: MergeContent::File(o),
        theirs: MergeContent::File(t),
        ancestor,
        ambiguous_ancestor: matches!(anc, Ancestor::Virtual(..) | Ancestor::Unknown),
    }))
}

/// How deep [`ancestor_of`] builds virtual ancestors of virtual ancestors.
const MAX_VIRTUAL_DEPTH: usize = 4;

/// A file's common ancestor contents for rules 2 and 4.
enum Ancestor {
    /// Unrelated histories: premerge against empty contents.
    Unrelated,
    /// One real ancestor (or several with the same contents).
    Known(ObjectId),
    /// The clean line merge of two disagreeing ancestor heads.
    Virtual(ObjectId, String),
    /// No usable ancestor: rules 2 and 4 do not apply.
    Unknown,
}

impl Ancestor {
    fn fingerprint(&self) -> Option<ObjectId> {
        match self {
            Ancestor::Known(fp) | Ancestor::Virtual(fp, _) => Some(*fp),
            Ancestor::Unrelated | Ancestor::Unknown => None,
        }
    }

    fn bytes(&self, store: &ObjectStore, work: &mut Work) -> Result<Option<Vec<u8>>> {
        Ok(match self {
            Ancestor::Unrelated => Some(Vec::new()),
            Ancestor::Known(fp) => work.text(store, fp)?,
            Ancestor::Virtual(_, text) => Some(text.clone().into_bytes()),
            Ancestor::Unknown => None,
        })
    }
}

/// The ancestor contents of a file whose common ancestor heads are `heads`
/// (stored versions: a head that is one of the sides is rule 3).
fn ancestor_of(store: &ObjectStore, work: &mut Work, heads: &[ObjectId], depth: usize) -> Result<Ancestor> {
    let mut fps = Vec::with_capacity(heads.len());
    for h in heads {
        fps.push(read_version(store, h)?.fingerprint);
    }
    match fps.as_slice() {
        [] => return Ok(Ancestor::Unrelated),
        [first, rest @ ..] if rest.iter().all(|f| f == first) => return Ok(Ancestor::Known(*first)),
        [_, _] if depth < MAX_VIRTUAL_DEPTH => {}
        _ => return Ok(Ancestor::Unknown),
    }
    // Two heads with different contents: merge them over their own ancestor.
    let sub = common_ancestor_heads(&mut |id: &ObjectId| work.node(store, id), heads[0], heads[1])?;
    let Some(base) = ancestor_of(store, work, &sub, depth + 1)?.bytes(store, work)? else { return Ok(Ancestor::Unknown) };
    let (Some(a), Some(b)) = (work.text(store, &fps[0])?, work.text(store, &fps[1])?) else { return Ok(Ancestor::Unknown) };
    Ok(match work.merge_clean(&base, &a, &b) {
        Some(text) => Ancestor::Virtual(ObjectId::compute(ObjectKind::Blob, text.as_bytes()), text),
        None => Ancestor::Unknown,
    })
}

/// Per side: the files it added since the base, and how many files of each
/// base version it removed.
type SideMoves = (Vec<(String, FileMeta)>, HashMap<ObjectId, usize>);

/// Decide the modified/deleted files: follow a move on the deleting side,
/// else leave them unresolved. Returns the tree changes to apply.
fn follow_moves(
    cx: &mut Cx<'_>,
    w: &mut WriteSession<'_>,
    base: &ObjectId,
    ours: &ObjectId,
    theirs: &ObjectId,
) -> Result<BTreeMap<String, Option<FileMeta>>> {
    let mut overrides: BTreeMap<String, Option<FileMeta>> = BTreeMap::new();
    if cx.deferred.is_empty() {
        return Ok(overrides);
    }
    let store = cx.store;
    // Files each side added since the base, and how many files of each base
    // version it removed (computed once per side).
    let mut added: HashMap<bool, SideMoves> = HashMap::new();
    let mut claimed: HashSet<String> = HashSet::new();
    for d in std::mem::take(&mut cx.deferred) {
        let (deleting, surviving) = if d.ours_survives { (theirs, ours) } else { (ours, theirs) };
        let key = !d.ours_survives; // the deleting side is ours
        if let std::collections::hash_map::Entry::Vacant(e) = added.entry(key) {
            let mut list = Vec::new();
            let mut removed: HashMap<ObjectId, usize> = HashMap::new();
            for (p, before, after) in tree_ops::diff_trees(store, base, deleting)? {
                match (before, after) {
                    (None, Some(a)) => list.push((p, a)),
                    (Some(b), None) => *removed.entry(version_ref(&b)).or_default() += 1,
                    _ => {}
                }
            }
            e.insert((list, removed));
        }
        let vb = version_ref(&d.base);
        let (adds, removed) = &added[&key];
        // A version is not tied to a path: files with the same contents
        // written by one change share one (so do pre-version files with the
        // same contents). If the deleting side removed several files of
        // this version, which one moved where is unknown: no move.
        let ambiguous = removed.get(&vb).copied().unwrap_or(0) > 1;
        let mut target = None;
        for (q, m) in adds.iter().filter(|_| !ambiguous) {
            if *q == d.path || claimed.contains(q) || m.version.is_none() {
                continue;
            }
            let is_moved = is_ancestor_with(&mut |id: &ObjectId| cx.work.node(store, id), vb, version_ref(m))?;
            if is_moved && tree_ops::lookup(store, surviving, q)?.is_none() {
                target = Some((q.clone(), *m));
                break;
            }
        }
        let Some((q, moved)) = target else {
            let (o, t) = if d.ours_survives {
                (MergeContent::File(d.survivor), MergeContent::Missing)
            } else {
                (MergeContent::Missing, MergeContent::File(d.survivor))
            };
            cx.unresolved.push(Conflict { path: d.path, ours: o, theirs: t, ancestor: Some(d.base), ambiguous_ancestor: false });
            continue;
        };
        claimed.insert(q.clone());
        let (o, t) = if d.ours_survives { (d.survivor, moved) } else { (moved, d.survivor) };
        overrides.insert(d.path.clone(), None);
        match merge_pair(cx, w, &q, Some(d.base), o, t)? {
            FileMerge::Take(f) => {
                overrides.insert(q, f);
            }
            FileMerge::Unresolved(c) => {
                overrides.insert(q, Some(o));
                cx.unresolved.push(c);
            }
            FileMerge::Deferred(_) => unreachable!("both sides have the file"),
        }
    }
    Ok(overrides)
}
