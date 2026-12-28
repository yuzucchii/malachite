//! The repository: object store + refs/op log + high-level operations.

use crate::MAIN_BRANCH;
use crate::diff::{MAX_DIFF_PAIRS, unified_diff_within};
use crate::error::{IoCtx, Result, VcsError};
use crate::filelog::VersionCtx;
use crate::fpcache::{FpCache, Placed};
use crate::fsutil;
use crate::id::{ObjectId, ObjectKind};
use crate::merge::{MergeResult, merge_trees};
use crate::object::{Changeset, EntryKind, TreeEntry, author_to_string, change_key};
use crate::refs::{OpLogEntry, Refs};
use crate::remote::RefUpdate;
use crate::store::{MAX_CHANGESET, ObjectStore, WriteSession};
use crate::tree_ops::{self, FileMeta, FlatTree};
use dashmap::DashMap;
use mlc_protocol::{AgentId, Author, BranchInfo, ChangesetId, ChangesetInfo, FileChange, FileChangeKind};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, SystemTime};

/// Files bigger than this are skipped by [`Repo::import_dir`].
pub use mlc_protocol::merge::MAX_PROJECT_FILE as MAX_IMPORT_FILE;
/// Changed files that [`Repo::compare`] & co. list ([`VcsError::TooLarge`] beyond).
pub const MAX_DIFF_FILES: usize = 20_000;
/// Content compared for one such list, in bytes. Files that do not fit in any more
/// are listed without their diff.
const MAX_DIFF_TOTAL: u64 = 8 << 20;
/// Memory for the changesets that are kept decoded.
const MAX_KEPT: usize = 32 << 20;
/// Size of a page of history, however few changesets that are.
const MAX_PAGE: usize = 8 << 20;

/// Tuning knobs for [`Repo::open_with`].
#[derive(Clone, Debug)]
pub struct RepoOptions {
    /// fsync object segments and the op log before moving a head (default true).
    pub fsync: bool,
    /// zstd level for objects (default 3).
    pub zstd_level: i32,
    /// Root of the shared fingerprint cache that working copies are cloned
    /// from (`docs/VCS_FINGERPRINT_PLAN.md` §4). Repositories sharing a root
    /// share disk blocks. Default (`None`): `<repo>/cache/fp`. The daemon uses
    /// `$MLC_HOME/cache/fp` for every category.
    pub fp_cache: Option<PathBuf>,
    /// Op-log entries younger than this survive [`Repo::compact_oplog`]
    /// (default 30 days). Older history, e.g. of deleted branches, becomes
    /// collectible once compacted away.
    pub oplog_retention: Duration,
    /// Floor: the last this-many entries of every live branch survive
    /// compaction regardless of age (default 50). Deleted branches get no floor.
    pub oplog_keep_per_branch: usize,
    /// Bytes that one received pack may unpack to, besides 50 times its own size
    /// (default: no limit). For a hub: a clone brings in one pack what the hub
    /// accepted in many.
    pub max_unpacked: u64,
    /// Work one merge may take, in bytes read and pairs of lines compared (default:
    /// no limit). A file that needs more than is left has to be decided by somebody.
    /// For a hub, which merges what anybody sends.
    pub max_work: u64,
}

/// Default [`RepoOptions::oplog_retention`]: 30 days.
pub const DEFAULT_OPLOG_RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// Default [`RepoOptions::oplog_keep_per_branch`].
pub const DEFAULT_OPLOG_KEEP_PER_BRANCH: usize = 50;

impl Default for RepoOptions {
    fn default() -> Self {
        RepoOptions {
            fsync: true,
            zstd_level: 3,
            fp_cache: None,
            oplog_retention: DEFAULT_OPLOG_RETENTION,
            oplog_keep_per_branch: DEFAULT_OPLOG_KEEP_PER_BRANCH,
            max_unpacked: u64::MAX,
            max_work: u64::MAX,
        }
    }
}

/// Result of a merge.
///
/// A merge whose files all merged lands at once: `head` is the new head of
/// the target and `pending` is `None`. A merge with files left unresolved
/// (`docs/VCS_FINGERPRINT_PLAN.md` §5) does **not** move the target: `head`
/// is the target's unchanged head, `conflicts` lists the files waiting for a
/// decision and `pending` names the stored merge ([`Repo::pending_merge`],
/// [`Repo::resolve_merge_file`], [`Repo::finish_merge`]). No conflict
/// markers are ever written.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeOutcome {
    /// The target branch's head (new if the merge landed, else unchanged).
    pub head: ChangesetId,
    /// Files waiting for a decision (empty when the merge landed).
    pub conflicts: Vec<String>,
    /// The target was moved forward without a merge changeset.
    pub fast_forward: bool,
    /// Nothing to do: the source was already contained in the target.
    pub up_to_date: bool,
    /// The pending merge holding the undecided files, if any.
    #[serde(default)]
    pub pending: Option<String>,
    /// Pending merges this merge replaced: the same branch merged into the
    /// same target again, or the merge being finished (their decisions on
    /// files whose versions did not change were kept). They no longer wait.
    #[serde(default)]
    pub replaced: Vec<String>,
    /// Files both sides had changed that were combined line by line (empty
    /// while the merge waits: [`crate::PendingMerge::premerged`]).
    #[serde(default)]
    pub premerged: Vec<String>,
}

/// Before the id of the change it undoes, in the branch's record of an undo of one change.
const UNDO_OF: &str = "undo of ";

/// How a merge would go ([`Repo::preview_merge`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MergePreview {
    /// What the branch changed, sorted.
    pub files: Vec<String>,
    /// What would need a decision, sorted. Empty: it merges cleanly.
    pub conflicts: Vec<String>,
    /// How many places in them ask for a choice: the conflicts of a text
    /// file, one for a file that goes as a whole.
    pub places: usize,
}

/// One page of history ([`Repo::log_page`]), newest first.
pub struct LogPage {
    pub changesets: Vec<(ChangesetId, Arc<Changeset>)>,
    /// Where the next page starts; empty at the end.
    pub next: Vec<ChangesetId>,
}

/// What one changeset has on top of another ([`Repo::compare`]).
#[derive(Clone, Debug)]
pub struct Comparison {
    pub merge_base: ChangesetId,
    /// Newest first.
    pub changesets: Vec<ChangesetId>,
    /// Changes since the merge base.
    pub files: Vec<FileChange>,
    /// Files that a merge would leave for a decision, sorted.
    pub conflicts: Vec<String>,
}

/// What [`Repo::land`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Landed {
    /// The target's head before and after (the same: it had everything).
    pub before: ChangesetId,
    pub head: ChangesetId,
    /// Waiting merges of the same branch into the target, now over.
    pub replaced: Vec<String>,
}

impl MergeOutcome {
    /// The merge is stored, waiting for decisions; the target did not move.
    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }
}

/// What a folder holds as [`Repo::import_dir`] would record it ([`Repo::scan_dir`]).
#[derive(Clone, Debug, Default)]
pub struct FolderScan {
    /// `path → file`: contents' id, kind and mode of everything the import would record.
    pub files: FlatTree,
    /// Paths the import leaves out because they are too large ([`MAX_IMPORT_FILE`]) or cannot be read, sorted.
    pub skipped: Vec<String>,
}

/// One file found in a folder.
pub(crate) enum FolderFile {
    File(String, FileMeta),
    Skipped(String),
    /// Vanished between the walk and the read.
    Gone,
}

/// Read one walked file. With a `store` its contents are stored (an import); without, they are only hashed
/// (a scan), which gives the same id. `quiet`: a skipped file is not worth a warning on every scan.
pub(crate) fn read_folder_file(f: &fsutil::WalkedFile, store: Option<&ObjectStore>, quiet: bool) -> Result<FolderFile> {
    let md = match std::fs::symlink_metadata(&f.abs) {
        Ok(md) => md,
        Err(_) => return Ok(FolderFile::Gone),
    };
    if md.len() > MAX_IMPORT_FILE && !f.is_symlink {
        if !quiet {
            tracing::warn!("import: skipping huge file {}", f.rel);
        }
        return Ok(FolderFile::Skipped(f.rel.clone()));
    }
    let data = match fsutil::read_content(&f.abs, f.is_symlink) {
        Ok(d) => d,
        Err(e) => {
            if !quiet {
                tracing::warn!("import: cannot read {}: {e}", f.rel);
            }
            return Ok(FolderFile::Skipped(f.rel.clone()));
        }
    };
    let hash = match store {
        Some(store) => store.put(ObjectKind::Blob, &data)?,
        None => ObjectId::compute(ObjectKind::Blob, &data),
    };
    let kind = if f.is_symlink { EntryKind::Symlink } else { EntryKind::File };
    Ok(FolderFile::File(f.rel.clone(), FileMeta::new(kind, hash, !f.is_symlink && fsutil::is_exec(&md))))
}

/// The header of a changeset about to be written: everything but its tree.
/// Known before the tree is built, so the file versions the change writes
/// can name it ([`ChangeHeader::key`], see [`crate::FileVersion::change`]).
pub(crate) struct ChangeHeader {
    pub(crate) parents: Vec<ChangesetId>,
    pub(crate) author: String,
    pub(crate) branch: String,
    pub(crate) message: String,
    pub(crate) time_ms: u64,
}

impl ChangeHeader {
    /// NULL parents are dropped (as in the stored changeset).
    pub(crate) fn new(parents: Vec<ChangesetId>, author: &Author, branch: &str, message: &str) -> ChangeHeader {
        ChangeHeader {
            parents: parents.into_iter().filter(|p| *p != ChangesetId::NULL).collect(),
            author: author_to_string(author),
            branch: branch.to_string(),
            message: message.to_string(),
            time_ms: mlc_protocol::now_ms(),
        }
    }

    /// Equals [`Changeset::change_key`] of the changeset written from it.
    pub(crate) fn key(&self) -> ObjectId {
        change_key(&self.parents, &self.author, &self.branch, &self.message, self.time_ms)
    }

    /// A [`VersionCtx`] for this change.
    pub(crate) fn versions(
        &self,
        deleted: impl IntoIterator<Item = FileMeta>,
        explicit: HashMap<String, FileMeta>,
    ) -> VersionCtx {
        VersionCtx::new(self.key(), deleted, explicit)
    }
}

/// A repository handle. Cheap to clone; `Send + Sync`.
///
/// Methods are synchronous and may block on disk I/O: call them from
/// `tokio::task::spawn_blocking` in async code. Workspaces
/// ([`Repo::workspace`]) are the async, actor-based API.
#[derive(Clone)]
pub struct Repo {
    pub(crate) inner: Arc<Inner>,
}

pub(crate) struct Inner {
    pub(crate) dir: PathBuf,
    pub(crate) store: ObjectStore,
    pub(crate) refs: Refs,
    pub(crate) opts: RepoOptions,
    cs_cache: DashMap<ChangesetId, Arc<Changeset>>,
    cs_memory: AtomicUsize,
    /// GC single flight and pins (the gate and barrier log are in the store).
    pub(crate) gc: Arc<crate::gc::GcState>,
    pub(crate) git_tree_cache: DashMap<(PathBuf, ObjectId), gix::ObjectId>,
    pub(crate) actors: DashMap<PathBuf, crate::workspace::ActorEntry>,
    /// The shared fingerprint cache working copies are made from.
    pub(crate) fp_cache: FpCache,
    /// Porcelain operations in flight ([`Repo::porcelain_busy`]).
    porcelain: AtomicUsize,
    /// Serializes changes to pending merge records (`crate::pending`).
    /// Re-entrant: a finish holds it while it merges into a moved target,
    /// which may open the merge that replaces it.
    pub(crate) merges: parking_lot::ReentrantMutex<()>,
    /// Tests: simulate a crash (the last handle's drop writes nothing).
    #[cfg(test)]
    pub(crate) crashed: std::sync::atomic::AtomicBool,
    /// Tests: called at named points inside multi-step writers (see
    /// [`Repo::test_point`]), e.g. to run GC cycles in the middle of one.
    #[cfg(test)]
    pub(crate) test_hook: Mutex<Option<TestHook>>,
}

#[cfg(test)]
pub(crate) type TestHook = Arc<dyn Fn(&str) + Send + Sync>;

impl Drop for Inner {
    fn drop(&mut self) {
        #[cfg(test)]
        if self.crashed.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        if !self.refs.is_current() {
            return; // deleted: there may be a new repository in its place
        }
        if let Err(e) = self.store.checkpoint() {
            tracing::warn!("object index checkpoint failed: {e}");
        }
    }
}

/// A porcelain operation in flight (commit, merge, import, export,
/// materialization or checkout of a working copy); see
/// [`Repo::porcelain_busy`]. Released on drop. Nesting is fine.
pub(crate) struct PorcelainGuard<'a>(&'a AtomicUsize);

impl Drop for PorcelainGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl std::fmt::Debug for Repo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Repo").field("dir", &self.inner.dir).finish()
    }
}

impl Repo {
    /// Open the repository in `dir`, creating it if needed.
    pub fn init_or_open(dir: impl AsRef<Path>) -> Result<Repo> {
        Self::open_with(dir, RepoOptions::default())
    }

    /// Open with explicit options. If the repository is already open in this
    /// process, the live instance is returned (and `opts` are ignored).
    pub fn open_with(dir: impl AsRef<Path>, opts: RepoOptions) -> Result<Repo> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir).at(&dir)?;
        let dir = dir.canonicalize().at(&dir)?;
        // One live instance per directory per process: a second open shares it
        // (two independent instances would each miss the other's writes). Only
        // who wants the same one waits while it is opened.
        static OPEN: OnceLock<DashMap<PathBuf, Arc<Mutex<Weak<Inner>>>>> = OnceLock::new();
        let open = OPEN.get_or_init(Default::default);
        open.retain(|_, slot| Arc::strong_count(slot) > 1 || slot.lock().strong_count() > 0);
        let slot = open.entry(dir.clone()).or_default().clone();
        let mut live = slot.lock();
        // Unless that one was deleted and somebody is still reading it.
        if let Some(inner) = live.upgrade().filter(|i| i.refs.is_current()) {
            return Ok(Repo { inner });
        }
        let store = ObjectStore::open_with_level(dir.join("objects"), opts.zstd_level)?;
        let refs = Refs::open_with(&dir, opts.fsync, Some(store.gc_hooks().clone()))?;
        let fp_cache = FpCache::open(&opts.fp_cache.clone().unwrap_or_else(|| dir.join("cache").join("fp")))?;
        let inner = Arc::new(Inner {
            dir,
            store,
            refs,
            opts,
            cs_cache: DashMap::new(),
            cs_memory: AtomicUsize::new(0),
            gc: Default::default(),
            git_tree_cache: DashMap::new(),
            actors: DashMap::new(),
            fp_cache: fp_cache.clone(),
            porcelain: AtomicUsize::new(0),
            merges: parking_lot::ReentrantMutex::new(()),
            #[cfg(test)]
            crashed: Default::default(),
            #[cfg(test)]
            test_hook: Mutex::new(None),
        });
        *live = Arc::downgrade(&inner);
        fp_cache.register(Arc::downgrade(&inner));
        Ok(Repo { inner })
    }

    pub fn dir(&self) -> &Path {
        &self.inner.dir
    }

    pub fn store(&self) -> &ObjectStore {
        &self.inner.store
    }

    pub fn options(&self) -> &RepoOptions {
        &self.inner.opts
    }

    /// Test hook point (no-op outside tests).
    #[inline]
    pub(crate) fn test_point(&self, _at: &str) {
        #[cfg(test)]
        {
            let hook = self.inner.test_hook.lock().clone();
            if let Some(h) = hook {
                h(_at);
            }
        }
    }

    /// Persist the object index and refs so the next open is fast.
    pub fn checkpoint(&self) -> Result<()> {
        self.inner.store.checkpoint()?;
        self.inner.refs.persist()
    }

    /// Everything written so far, by anybody, is on disk after this.
    pub(crate) fn sync(&self) -> Result<()> {
        if self.inner.opts.fsync { self.inner.store.sync() } else { Ok(()) }
    }

    // ───────────────────────────── branches ─────────────────────────────

    pub fn branches(&self) -> Vec<BranchInfo> {
        self.inner.refs.list()
    }

    pub fn branch(&self, name: &str) -> Result<BranchInfo> {
        self.inner.refs.info(name).ok_or_else(|| VcsError::NoSuchBranch(name.to_string()))
    }

    pub fn has_branch(&self, name: &str) -> bool {
        self.inner.refs.head(name).is_some()
    }

    /// Head of `branch` ([`ChangesetId::NULL`] for an empty branch).
    pub fn head(&self, branch: &str) -> Result<ChangesetId> {
        self.inner.refs.head(branch).ok_or_else(|| VcsError::NoSuchBranch(branch.to_string()))
    }

    /// Create `name` at `from` (a branch name or a full changeset hex id).
    pub fn create_branch(&self, name: &str, from: &str, owner: Option<AgentId>) -> Result<BranchInfo> {
        // Touch → publish is a multi-step write: a stall across two sweeps
        // must not let the second one condemn the head (see `WriteTicket`).
        let _ticket = self.inner.store.write_ticket();
        let head = self.resolve(from)?;
        // GC barrier: `from` may be a branch that moves or goes away (and its
        // head out of op-log retention) before the new branch is published.
        if head != ChangesetId::NULL {
            self.touch_changeset(&head)?;
        }
        self.test_point("publish:touched");
        self.inner.refs.create(name, head, owner, &format!("branch from {from}"))
    }

    /// Create an empty branch (head = NULL).
    pub fn create_empty_branch(&self, name: &str, owner: Option<AgentId>) -> Result<BranchInfo> {
        self.inner.refs.create(name, ChangesetId::NULL, owner, "empty branch")
    }

    /// Delete a branch (recorded in the op log; its changesets stay in the store
    /// until op-log retention expires, see [`Repo::compact_oplog`]). Merges
    /// waiting to land on it are abandoned (nothing could finish them).
    pub fn delete_branch(&self, name: &str) -> Result<()> {
        self.inner.refs.delete(name)?;
        self.drop_merges_into(name)
    }

    /// Force-move a branch head (recorded in the op log as `reset`).
    pub fn reset_branch(&self, name: &str, to: ChangesetId) -> Result<()> {
        let _ticket = self.inner.store.write_ticket(); // touch → publish (see `create_branch`)
        if to != ChangesetId::NULL {
            self.touch_changeset(&to)?;
            self.load_changeset(&to)?;
        }
        self.test_point("publish:touched");
        loop {
            let cur = self.head(name)?;
            match self.inner.refs.cas(name, cur, to, "reset", &format!("reset to {}", to.short())) {
                Err(VcsError::Stale { .. }) => continue,
                r => return r,
            }
        }
    }

    /// Resolve a branch name or a 64-char hex changeset id.
    pub fn resolve(&self, rev: &str) -> Result<ChangesetId> {
        if let Some(h) = self.inner.refs.head(rev) {
            return Ok(h);
        }
        // `touch`: the caller is about to reference the id (GC barrier).
        // A well-formed id we do not hold may have been released after its
        // history window, but may as well never have existed (a typo):
        // nothing cheap tells the two apart, so `NotFound`.
        if let Some(id) = ChangesetId::from_hex(rev)
            && (id == ChangesetId::NULL || self.inner.store.touch(&id.into()))
        {
            return Ok(id);
        }
        Err(VcsError::NotFound(format!("revision {rev}")))
    }

    // ───────────────────────────── op log ─────────────────────────────

    /// Op log entries (newest first), optionally for one branch. `limit == 0` = all.
    pub fn oplog(&self, branch: Option<&str>, limit: usize) -> Result<Vec<OpLogEntry>> {
        self.inner.refs.entries(branch, limit)
    }

    /// Compact the op log with the repository's retention options
    /// ([`RepoOptions::oplog_retention`], [`RepoOptions::oplog_keep_per_branch`]).
    /// Returns the number of entries dropped (0: the log was left untouched).
    pub fn compact_oplog(&self, now: SystemTime) -> Result<usize> {
        let o = &self.inner.opts;
        self.compact_oplog_with(now, o.oplog_retention, o.oplog_keep_per_branch)
    }

    /// Compact the op log: entries older than `now - retention` that are not
    /// among the last `keep_per_branch` entries of their (live) branch are replaced by
    /// a leading `snapshot` record of every branch (head, owner). Head moves on
    /// other threads keep working while this runs and are never lost. `undo`
    /// cannot go back past the snapshot. Returns the number of entries dropped.
    pub fn compact_oplog_with(&self, now: SystemTime, retention: Duration, keep_per_branch: usize) -> Result<usize> {
        let now_ms = now.duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        let cutoff_ms = now_ms.saturating_sub(retention.as_millis().min(u64::MAX as u128) as u64);
        self.inner.refs.compact(cutoff_ms, keep_per_branch)
    }

    /// Every changeset referenced by the (retained) op log: `old` and `new` of
    /// each entry plus the snapshot heads. Sorted, deduplicated, NULL omitted.
    /// GC roots R2 (call after [`Repo::compact_oplog`]).
    pub fn oplog_roots(&self) -> Result<Vec<ChangesetId>> {
        self.inner.refs.referenced_ids()
    }

    /// Branches deleted within the op-log window (retention) and not
    /// recreated since, newest deletion first. `last_change` is the head the
    /// branch had when it was deleted (`None` for an empty branch). A branch
    /// whose last change is no longer in the store (cannot happen while its
    /// `delete` entry is retained, since that entry is a GC root, but a
    /// damaged store could get there) is left out: it could not be recovered.
    pub fn deleted_branches(&self) -> Result<Vec<mlc_protocol::DeletedBranch>> {
        // One read: a second one could miss the `delete` (compacted away
        // meanwhile) or see a recreated branch.
        let entries = self.inner.refs.entries_per_branch()?;
        let mut seen: HashSet<String> = HashSet::new();
        let mut out = Vec::new();
        for (k, e) in entries.iter().enumerate() {
            // Newest first: the first entry of a branch decides its state.
            if e.op == crate::refs::OP_SNAPSHOT || !seen.insert(e.branch.clone()) {
                continue;
            }
            if e.op != "delete" || self.has_branch(&e.branch) {
                continue;
            }
            let last_change = match self.deleted_head_info(&e.old) {
                Ok(c) => c,
                Err(err) if err.is_not_found() => {
                    tracing::warn!("deleted branch {}: its last change is gone ({err})", e.branch);
                    continue;
                }
                Err(err) => return Err(err),
            };
            out.push(mlc_protocol::DeletedBranch {
                name: e.branch.clone(),
                deleted_ms: e.time_ms,
                owner: match e.owner {
                    Some(o) => Some(o),
                    // A `delete` written before entries carried the owner.
                    None => owner_before(&entries[k + 1..], &e.branch),
                },
                last_change,
            });
        }
        Ok(out)
    }

    fn deleted_head_info(&self, head: &ChangesetId) -> Result<Option<ChangesetInfo>> {
        if *head == ChangesetId::NULL {
            return Ok(None);
        }
        self.changeset(head).map(Some)
    }

    /// Recreate a deleted branch at the head it had when it was deleted, with
    /// its owner (recorded in the op log as `create`). `BranchExists` if the
    /// name is taken again; `NotRecoverable` if no deletion of `name` is left
    /// in the op log (retention) or its last change is no longer stored.
    pub fn recover_branch(&self, name: &str) -> Result<BranchInfo> {
        if self.has_branch(name) {
            return Err(VcsError::BranchExists(name.to_string()));
        }
        let entries = self.inner.refs.entries(Some(name), 0)?;
        let Some(del) = entries.first().filter(|e| e.op == "delete") else {
            return Err(VcsError::NotRecoverable(name.to_string()));
        };
        let head = del.old;
        let _ticket = self.inner.store.write_ticket(); // touch → publish (see `create_branch`)
        // GC barrier: compaction may drop the `delete` entry (the root that
        // protects `head`) between our read and the create; register the
        // head first and refuse it if it is already gone.
        if head != ChangesetId::NULL {
            match self.touch_changeset(&head).and_then(|_| self.load_changeset(&head)) {
                Ok(_) => {}
                Err(e) if e.is_not_found() => return Err(VcsError::NotRecoverable(name.to_string())),
                Err(e) => return Err(e),
            }
        }
        let owner = del.owner.or_else(|| owner_before(&entries[1..], name));
        self.test_point("publish:touched");
        self.inner.refs.create(name, head, owner, "recover deleted branch")
    }

    /// A porcelain operation (commit, merge, import, export, materialization
    /// or checkout of a working copy) is in flight on this repository right
    /// now. The daemon's GC scheduler waits, and [`Repo::gc`] gives up at once
    /// (plan §0 constraint 4).
    pub fn porcelain_busy(&self) -> bool {
        self.inner.porcelain.load(Ordering::SeqCst) > 0
    }

    /// Count a porcelain operation as in flight until the guard is dropped.
    pub(crate) fn porcelain_op(&self) -> PorcelainGuard<'_> {
        self.inner.porcelain.fetch_add(1, Ordering::SeqCst);
        PorcelainGuard(&self.inner.porcelain)
    }

    /// The change that took the work of change `head` off `branch` again ([`Self::undo_change`] of the step that brought
    /// it), when that is how things stand: `branch` counts it as merged, and does not have it. Undoing the answer brings
    /// it back.
    pub fn taken_off(&self, head: &ChangesetId, branch: &str) -> Result<Option<ChangesetId>> {
        let entries = self.inner.refs.entries(Some(branch), 0)?; // newest first
        let mut undone = HashSet::new();
        for e in &entries {
            let Some(of) = e.description.strip_prefix(UNDO_OF).and_then(ChangesetId::from_hex) else { continue };
            if undone.contains(&e.new) {
                continue; // undone itself
            }
            undone.insert(of);
            let Some(step) = entries.iter().find(|s| s.new == of && s.op != "undo") else { continue };
            if self.is_ancestor(head, &of)? && (step.old == ChangesetId::NULL || !self.is_ancestor(head, &step.old)?) {
                return Ok(Some(e.new));
            }
        }
        Ok(None)
    }

    /// Undo the last (not yet undone) head move of `branch`. Returns the new head.
    /// Stops at the branch's creation, a deletion, or the compaction snapshot.
    pub fn undo(&self, branch: &str) -> Result<ChangesetId> {
        let entries = self.inner.refs.entries(Some(branch), 0)?;
        // Not where it is when we are done: somebody may have moved it since.
        let cur = entries.first().map_or(ChangesetId::NULL, |e| e.new);
        let mut skip = 0usize;
        let mut target = None;
        for e in entries {
            if e.op == "undo" {
                skip += 1;
                continue;
            }
            if e.op == "create" || e.op == "delete" || e.op == crate::refs::OP_SNAPSHOT {
                break;
            }
            if skip > 0 {
                skip -= 1;
                continue;
            }
            target = Some(e.old);
            break;
        }
        let target = target.ok_or_else(|| VcsError::NothingToUndo(branch.to_string()))?;
        // Git still has what came from there: it would be back at once.
        if branch == MAIN_BRANCH
            && let Some(came) = self.came_from_git()?
            && !self.is_ancestor(&came, &target)?
        {
            return Err(VcsError::CameFromGit);
        }
        let _ticket = self.inner.store.write_ticket(); // touch → publish (see `create_branch`)
        // GC barrier: a compaction may drop the entry we read (and with it
        // the target's root) before our CAS; refuse a target that is gone
        // (it fell out of the history window: nothing more to undo).
        if target != ChangesetId::NULL {
            match self.touch_changeset(&target) {
                Err(VcsError::NoLongerAvailable(_)) => return Err(VcsError::NothingToUndo(branch.to_string())),
                r => r?,
            }
        }
        self.test_point("publish:touched");
        self.inner.refs.cas(branch, cur, target, "undo", &format!("undo to {}", target.short()))?;
        Ok(target)
    }

    /// Undo the one step that brought `branch` to `change` (a landed merge, a
    /// commit), wherever the branch is by now. Returns the new head.
    ///
    /// The step is backed out with a new change on top: every file it changed
    /// goes back to what it was before, and what came later stays. The branch
    /// never just steps back: the work is still on the branch it was made on,
    /// and would return with that one's next landing. A new change goes into
    /// every branch that has the step, like any other. Lines that later
    /// changes built on cannot be taken out: then nothing happens and
    /// [`VcsError::BuiltOn`] names the files. Undoing the new change brings
    /// the step back.
    pub fn undo_change(&self, branch: &str, change: &ChangesetId, author: Author) -> Result<ChangesetId> {
        let _busy = self.porcelain_op();
        let _ticket = self.inner.store.write_ticket();
        let entries = self.inner.refs.entries(Some(branch), 0)?;
        let step = entries.iter().find(|e| {
            e.new == *change && !matches!(e.op.as_str(), "undo" | "create" | "delete" | crate::refs::OP_SNAPSHOT)
        });
        let Some(before) = step.map(|e| e.old) else {
            return Err(VcsError::NotFound(format!("a step of {branch} to change {}", change.short())));
        };
        if before != ChangesetId::NULL {
            self.touch_changeset(&before)?;
        }
        let store = &self.inner.store;
        // An undo of an undo brings the first change back, and says so.
        let (mut first, mut back) = (*change, false);
        while let Some(of) = entries.iter().find(|e| e.new == first).and_then(|e| ChangesetId::from_hex(e.description.strip_prefix(UNDO_OF)?)) {
            (first, back) = (of, !back);
        }
        let undone = self.changeset(&first)?;
        let (from_tree, to_tree) = (self.tree_of(change)?, self.tree_of(&before)?);
        let message = format!("{} \"{}\"", if back { "bring back" } else { "undo" }, undone.message.lines().next().unwrap_or_default());
        loop {
            let head = self.head(branch)?;
            if !self.is_ancestor(change, &head)? {
                return Err(VcsError::AlreadyUndone { branch: branch.to_string(), change: *change });
            }
            let head_tree = self.tree_of(&head)?;
            let now = tree_ops::flatten(store, &head_tree)?;
            let mut w = store.writer();
            let mut changes: BTreeMap<String, Option<FileMeta>> = BTreeMap::new();
            // A file that comes back continues its own history.
            let mut explicit: HashMap<String, FileMeta> = HashMap::new();
            let mut built_on = Vec::new();
            for (path, new, old) in tree_ops::diff_trees(store, &from_tree, &to_tree)? {
                let cur = now.get(&path);
                let same = |a: Option<&FileMeta>, b: Option<&FileMeta>| match (a, b) {
                    (Some(a), Some(b)) => a.same_content(b),
                    (None, None) => true,
                    _ => false,
                };
                if same(cur, old.as_ref()) {
                    continue;
                }
                let put = |m: FileMeta| FileMeta { version: None, ..m };
                if same(cur, new.as_ref()) && (cur.is_some() || !tree_ops::blocked(&now, &path)) {
                    if let (None, Some(o)) = (cur, old) {
                        explicit.insert(path.clone(), o);
                    }
                    changes.insert(path, old.map(put));
                    continue;
                }
                let texts = match (new, cur, old) {
                    (Some(n), Some(c), Some(o)) if [n.kind, c.kind, o.kind].iter().all(|k| *k == EntryKind::File) => {
                        let read = |m: &FileMeta| store.get_kind(&m.hash, ObjectKind::Blob);
                        crate::lines::merge_clean(&read(&n)?, &read(c)?, &read(&o)?).map(|text| (text, *c))
                    }
                    _ => None,
                };
                match texts {
                    Some((text, c)) => {
                        let hash = w.put(ObjectKind::Blob, text.as_bytes())?;
                        if hash != c.hash {
                            changes.insert(path, Some(FileMeta { hash, version: None, ..c }));
                        }
                    }
                    None => built_on.push(path),
                }
            }
            if !built_on.is_empty() {
                return Err(VcsError::BuiltOn(built_on));
            }
            if changes.is_empty() {
                return Err(VcsError::AlreadyUndone { branch: branch.to_string(), change: *change });
            }
            let gone: Vec<&String> = changes.iter().filter(|(_, m)| m.is_none()).map(|(p, _)| p).collect();
            let deleted = tree_ops::lookup_files(store, &head_tree, gone)?;
            let header = ChangeHeader::new(vec![head], &author, branch, &message);
            let mut versions = header.versions(deleted, explicit);
            let tree = tree_ops::apply_changes(store, &mut w, &head_tree, &changes, Some(&mut versions))?;
            let (id, _) = self.write_changeset(&mut w, header, tree, vec![])?;
            self.sync_session(&mut w)?;
            drop(w);
            match self.inner.refs.cas(branch, head, id, "commit", &format!("{UNDO_OF}{}", change.to_hex())) {
                Ok(()) => return Ok(id),
                Err(VcsError::Stale { .. }) => continue,
                Err(e) => return Err(e),
            }
        }
    }

    // ───────────────────────────── changesets ─────────────────────────────

    /// Load a changeset (cached). `NoLongerAvailable` if the store does not
    /// hold it (released by GC after its history window, or never stored);
    /// `Corrupt` if it is indexed but its segment is gone.
    pub fn load_changeset(&self, id: &ChangesetId) -> Result<Arc<Changeset>> {
        if let Some(c) = self.inner.cs_cache.get(id) {
            return Ok(c.clone());
        }
        let oid = ObjectId::from(*id);
        let store = &self.inner.store;
        let mut tries = 0;
        let body = loop {
            match store.get_kind(&oid, ObjectKind::Changeset) {
                // Not in the index: collected (or never stored).
                Err(VcsError::NotFound(_)) if !store.contains(&oid) => {
                    return Err(VcsError::NoLongerAvailable(id.short()));
                }
                // Indexed, but its segment is retired or gone. A repack may
                // have moved it twice meanwhile (retry once); otherwise the
                // index points into a missing segment: storage damage.
                Err(VcsError::NotFound(why)) => {
                    tries += 1;
                    if tries > 1 {
                        return Err(VcsError::Corrupt(format!("changeset {}: indexed but unreadable ({why})", id.short())));
                    }
                }
                r => break r?,
            }
        };
        let cs = Arc::new(Changeset::decode(&body)?);
        self.keep(*id, &cs);
        // A GC finalize may have removed the object (and purged the cache)
        // between our read and the insert: never cache what the store lacks.
        if !self.inner.store.contains(&oid) {
            self.inner.cs_cache.remove(id);
        }
        Ok(cs)
    }

    /// Keep a decoded changeset for the next one who asks, and start over when that
    /// takes too much memory.
    fn keep(&self, id: ChangesetId, cs: &Arc<Changeset>) {
        let size = cs.memory();
        if self.inner.cs_memory.fetch_add(size, Ordering::Relaxed) + size > MAX_KEPT {
            self.inner.cs_cache.clear();
            self.inner.cs_memory.store(size, Ordering::Relaxed);
        }
        self.inner.cs_cache.insert(id, cs.clone());
    }

    /// Drop `ids` from the changeset cache (GC finalize, plan §2.5 step 2,
    /// after they left the index): otherwise a merge could still load a
    /// condemned changeset from memory and link to it. Returns how many
    /// entries were cached.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn purge_cached_changesets(&self, ids: impl IntoIterator<Item = ObjectId>) -> usize {
        ids.into_iter().filter(|id| self.inner.cs_cache.remove(&ChangesetId::from(*id)).is_some()).count()
    }

    /// Register a changeset the caller is about to reference with the GC
    /// barrier; `NoLongerAvailable` if the store does not hold it.
    fn touch_changeset(&self, id: &ChangesetId) -> Result<()> {
        if self.inner.store.touch(&ObjectId::from(*id)) {
            Ok(())
        } else {
            Err(VcsError::NoLongerAvailable(id.short()))
        }
    }

    pub fn changeset(&self, id: &ChangesetId) -> Result<ChangesetInfo> {
        Ok(self.load_changeset(id)?.info(*id))
    }

    /// Root tree of a changeset (NULL for the NULL changeset).
    pub fn tree_of(&self, id: &ChangesetId) -> Result<ObjectId> {
        if *id == ChangesetId::NULL {
            return Ok(ObjectId::NULL);
        }
        Ok(self.load_changeset(id)?.tree)
    }

    pub(crate) fn generation(&self, id: &ChangesetId) -> Result<u64> {
        if *id == ChangesetId::NULL {
            return Ok(0);
        }
        Ok(self.load_changeset(id)?.generation)
    }

    pub(crate) fn write_changeset(
        &self,
        w: &mut WriteSession<'_>,
        header: ChangeHeader,
        tree: ObjectId,
        conflicts: Vec<String>,
    ) -> Result<(ChangesetId, Arc<Changeset>)> {
        let ChangeHeader { parents, author, branch, message, time_ms } = header;
        let mut generation = 0;
        for p in &parents {
            generation = generation.max(self.generation(p)?);
        }
        let first_parent_tree = match parents.first() {
            Some(p) => self.tree_of(p)?,
            None => ObjectId::NULL,
        };
        let files_changed = tree_ops::diff_trees(&self.inner.store, &first_parent_tree, &tree)?.len() as u32;
        let cs = Changeset {
            parents,
            tree,
            author,
            branch,
            message,
            time_ms,
            generation: generation + 1,
            files_changed,
            conflicts,
        };
        let body = cs.encode();
        if body.len() > MAX_CHANGESET {
            return Err(VcsError::TooLarge("the message has more than 1 MB".into())); // no hub would take it
        }
        let id: ChangesetId = w.put(ObjectKind::Changeset, &body)?.into();
        let cs = Arc::new(cs);
        self.keep(id, &cs);
        Ok((id, cs))
    }

    fn sync_session(&self, w: &mut WriteSession<'_>) -> Result<()> {
        if self.inner.opts.fsync { w.sync() } else { Ok(()) }
    }

    /// Commit file changes directly to `branch` (no working copy):
    /// `(path, Some(content))` writes, `(path, None)` deletes. Retries on
    /// concurrent head moves. Returns the new head. A new path whose contents
    /// equal a file this commit deletes carries that file's history (a move).
    pub fn commit_files(
        &self,
        branch: &str,
        changes: &[(String, Option<Vec<u8>>)],
        author: Author,
        message: &str,
    ) -> Result<ChangesetInfo> {
        self.commit_changes(branch, changes, &[], author, message)
    }

    /// [`Repo::commit_files`] with explicit moves `(from, to)`: the file at
    /// `to` continues the history of the file at `from` in the head, whatever
    /// its contents. `to` takes `from`'s contents unless `changes` writes it,
    /// and `from` is deleted unless `changes` writes it (then it is a copy).
    /// `NotFound` if `from` is not a file in the head.
    pub fn commit_changes(
        &self,
        branch: &str,
        changes: &[(String, Option<Vec<u8>>)],
        moves: &[(String, String)],
        author: Author,
        message: &str,
    ) -> Result<ChangesetInfo> {
        let _busy = self.porcelain_op();
        let _ticket = self.inner.store.write_ticket();
        let mut w = self.inner.store.writer();
        let mut map: BTreeMap<String, Option<FileMeta>> = BTreeMap::new();
        for (p, c) in changes {
            let p = fsutil::normalize_rel_path(p)?;
            let m = match c {
                Some(data) => {
                    let hash = w.put(ObjectKind::Blob, data)?;
                    Some(FileMeta::new(EntryKind::File, hash, false))
                }
                None => None,
            };
            map.insert(p, m);
        }
        let moves: Vec<(String, String)> = moves
            .iter()
            .map(|(f, t)| Ok((fsutil::normalize_rel_path(f)?, fsutil::normalize_rel_path(t)?)))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .filter(|(f, t)| f != t)
            .collect();
        let store = &self.inner.store;
        loop {
            let head = self.head(branch)?;
            let base_tree = self.tree_of(&head)?;
            let mut changes = map.clone();
            let mut explicit: HashMap<String, FileMeta> = HashMap::new();
            for (from, to) in &moves {
                let src = match tree_ops::lookup(store, &base_tree, from)? {
                    Some(e) if e.kind != EntryKind::Dir => FileMeta::of_entry(&e),
                    _ => return Err(VcsError::NotFound(format!("{from} at {}", head.short()))),
                };
                changes.entry(to.clone()).or_insert(Some(FileMeta { version: None, ..src }));
                changes.entry(from.clone()).or_insert(None);
                explicit.insert(to.clone(), src);
            }
            let gone: Vec<&String> = changes.iter().filter(|(_, m)| m.is_none()).map(|(p, _)| p).collect();
            let deleted = tree_ops::lookup_files(store, &base_tree, gone)?;
            let header = ChangeHeader::new(vec![head], &author, branch, message);
            let mut versions = header.versions(deleted, explicit);
            let tree = tree_ops::apply_changes(store, &mut w, &base_tree, &changes, Some(&mut versions))?;
            let (id, cs) = self.write_changeset(&mut w, header, tree, vec![])?;
            self.sync_session(&mut w)?;
            match self.inner.refs.cas(branch, head, id, "commit", message) {
                Ok(()) => return Ok(cs.info(id)),
                Err(VcsError::Stale { .. }) => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// Snapshot `root` (honoring .gitignore, skipping `.git`) as a new changeset on
    /// `branch` (created if missing). If nothing changed, returns the current head.
    pub fn import_dir(&self, root: &Path, branch: &str, author: Author, msg: &str) -> Result<ChangesetInfo> {
        self.record_files(fsutil::walk(root)?, branch, author, msg, None)
    }

    /// [`Repo::import_dir`] for the files named in `only` (paths relative to `root`) and nothing else: the
    /// other files of the branch stay as they are, whatever `root` holds. A named path `root` no longer has
    /// is removed; a named file that is too large or unreadable is left as it is (never read as a deletion).
    /// This is how a person's commit records just the files they chose.
    pub fn import_dir_paths(&self, root: &Path, branch: &str, author: Author, msg: &str, only: &BTreeSet<String>) -> Result<ChangesetInfo> {
        let files = fsutil::walk(root)?.into_iter().filter(|f| only.contains(&f.rel)).collect();
        self.record_files(files, branch, author, msg, Some(only))
    }

    /// [`Repo::import_dir_paths`] for `files` that are in `root` or gone, whatever ignore files say. That
    /// is not asked of the disk: to many a one, `A` and `a` are the same.
    pub(crate) fn import_files(&self, root: &Path, branch: &str, msg: &str, files: &BTreeMap<String, bool>) -> Result<ChangesetInfo> {
        let there = files.iter().filter(|(_, there)| **there).filter_map(|(path, _)| fsutil::file_at(root, path)).collect();
        self.record_files(there, branch, Author::Human, msg, Some(&files.keys().cloned().collect()))
    }

    /// What [`Repo::import_dir`] would record for `root`, without storing anything or touching any branch:
    /// every file with its contents' id, kind and mode, plus the paths it would leave out. The caller compares
    /// it with a changeset's [`Repo::flat_tree`] to see what a snapshot would change. Same walk, same limits.
    pub fn scan_dir(&self, root: &Path) -> Result<FolderScan> {
        let files = fsutil::walk(root)?;
        let found: Vec<FolderFile> = files.par_iter().map(|f| read_folder_file(f, None, true)).collect::<Result<_>>()?;
        let mut scan = FolderScan::default();
        for f in found {
            match f {
                FolderFile::File(path, meta) => {
                    scan.files.insert(path, meta);
                }
                FolderFile::Skipped(path) => scan.skipped.push(path),
                FolderFile::Gone => {}
            }
        }
        scan.skipped.sort();
        Ok(scan)
    }

    fn record_files(&self, files: Vec<fsutil::WalkedFile>, branch: &str, author: Author, msg: &str, only: Option<&BTreeSet<String>>) -> Result<ChangesetInfo> {
        // Blobs go through pooled writers (sealed by the next GC cycle) and may
        // take minutes before the head moves: keep GC from condemning them.
        let _busy = self.porcelain_op();
        let _ticket = self.inner.store.write_ticket();
        let store = &self.inner.store;
        let found: Vec<FolderFile> = files.par_iter().map(|f| read_folder_file(f, Some(store), false)).collect::<Result<_>>()?;
        self.test_point("import:stored");
        let mut flat = FlatTree::new();
        let mut skipped: HashSet<String> = HashSet::new();
        for f in found {
            match f {
                FolderFile::File(path, meta) => {
                    flat.insert(path, meta);
                }
                FolderFile::Skipped(path) => {
                    skipped.insert(path);
                }
                FolderFile::Gone => {}
            }
        }
        let mut w = store.writer();
        // Apply the difference to the head's tree: unchanged files keep
        // their versions (and subtrees their ids), changed files derive new ones.
        let head = self.inner.refs.head(branch);
        let base_tree = match head {
            Some(h) => self.tree_of(&h)?,
            None => ObjectId::NULL,
        };
        let base_flat = tree_ops::flatten(store, &base_tree)?;
        let mut changes: BTreeMap<String, Option<FileMeta>> = BTreeMap::new();
        for (p, m) in &flat {
            if !base_flat.get(p).is_some_and(|b| b.same_content(m)) {
                changes.insert(p.clone(), Some(*m));
            }
        }
        let mut deleted = Vec::new();
        for (p, b) in &base_flat {
            // With a selection, only the named paths can change, and one that exists but was left out of the
            // scan (too large, unreadable) is not a deletion. The whole-folder import keeps its old behaviour.
            let in_scope = only.is_none_or(|o| o.contains(p) && !skipped.contains(p));
            if in_scope && !flat.contains_key(p) {
                changes.insert(p.clone(), None);
                deleted.push(*b);
            }
        }
        if let Some(h) = head
            && h != ChangesetId::NULL
            && changes.is_empty()
        {
            return self.changeset(&h);
        }
        let header = ChangeHeader::new(head.into_iter().collect(), &author, branch, msg);
        let mut versions = header.versions(deleted, HashMap::new());
        let tree = tree_ops::apply_changes(store, &mut w, &base_tree, &changes, Some(&mut versions))?;
        let (id, cs) = self.write_changeset(&mut w, header, tree, vec![])?;
        if self.inner.opts.fsync {
            store.sync()?;
        }
        self.sync_session(&mut w)?;
        drop(w);
        match head {
            Some(h) => self.inner.refs.cas(branch, h, id, "import", msg)?,
            None => {
                self.inner.refs.create(branch, ChangesetId::NULL, None, "import")?;
                self.inner.refs.cas(branch, ChangesetId::NULL, id, "import", msg)?;
            }
        }
        if store.objects_since_checkpoint() > 10_000 {
            store.checkpoint()?;
        }
        Ok(cs.info(id))
    }

    // ───────────────────────────── history ─────────────────────────────

    /// History of `branch`, newest first (all ancestors, topologically ordered).
    /// `limit == 0` = unlimited.
    pub fn log(&self, branch: &str, limit: usize) -> Result<Vec<ChangesetInfo>> {
        self.log_from(&self.head(branch)?, limit)
    }

    pub fn log_from(&self, start: &ChangesetId, limit: usize) -> Result<Vec<ChangesetInfo>> {
        Ok(self.log_page(&[*start], limit)?.changesets.into_iter().map(|(id, cs)| cs.info(id)).collect())
    }

    /// `from` and its ancestors, newest first; [`LogPage::next`] is the `from` of
    /// the next page. `limit == 0` = unlimited; otherwise long messages make a page shorter.
    pub fn log_page(&self, from: &[ChangesetId], limit: usize) -> Result<LogPage> {
        // A changeset sorts after everything that descends from it, so what is
        // left in the heap when a page is full is all the next one needs.
        let mut heap = BinaryHeap::new();
        let mut seen = HashSet::new();
        let (mut changesets, mut size) = (Vec::new(), 0);
        let mut found = from.to_vec();
        loop {
            for id in found.drain(..).filter(|id| *id != ChangesetId::NULL) {
                if seen.insert(id) {
                    let cs = self.load_changeset(&id)?;
                    heap.push((cs.generation, cs.time_ms, id));
                }
            }
            if limit != 0 && (changesets.len() >= limit || size > MAX_PAGE) {
                break;
            }
            let Some((_, _, id)) = heap.pop() else { break };
            let cs = self.load_changeset(&id)?;
            size += cs.memory();
            found.extend(&cs.parents);
            changesets.push((id, cs));
        }
        Ok(LogPage { changesets, next: heap.into_iter().map(|(_, _, id)| id).collect() })
    }

    /// Is `a` an ancestor of (or equal to) `b`?
    pub fn is_ancestor(&self, a: &ChangesetId, b: &ChangesetId) -> Result<bool> {
        if a == b || *a == ChangesetId::NULL {
            return Ok(true);
        }
        if *b == ChangesetId::NULL {
            return Ok(false);
        }
        let ga = self.generation(a)?;
        let mut stack = vec![*b];
        let mut seen = HashSet::new();
        while let Some(id) = stack.pop() {
            if id == *a {
                return Ok(true);
            }
            let cs = self.load_changeset(&id)?;
            for p in &cs.parents {
                if self.generation(p)? >= ga && seen.insert(*p) {
                    stack.push(*p);
                }
            }
        }
        Ok(false)
    }

    /// Best common ancestor (highest generation) of `a` and `b`.
    pub fn merge_base(&self, a: &ChangesetId, b: &ChangesetId) -> Result<ChangesetId> {
        if *a == ChangesetId::NULL || *b == ChangesetId::NULL {
            return Ok(ChangesetId::NULL);
        }
        if a == b {
            return Ok(*a);
        }
        const A: u8 = 1;
        const B: u8 = 2;
        let mut flags: HashMap<ChangesetId, u8> = HashMap::new();
        let mut heap = BinaryHeap::new();
        let mut popped = HashSet::new();
        flags.insert(*a, A);
        flags.insert(*b, B);
        heap.push((self.generation(a)?, *a));
        heap.push((self.generation(b)?, *b));
        while let Some((_, id)) = heap.pop() {
            if !popped.insert(id) {
                continue;
            }
            let f = flags[&id];
            if f == A | B {
                return Ok(id);
            }
            let cs = self.load_changeset(&id)?;
            for p in &cs.parents {
                let e = flags.entry(*p).or_insert(0);
                *e |= f;
                if !popped.contains(p) {
                    heap.push((self.generation(p)?, *p));
                }
            }
        }
        Ok(ChangesetId::NULL)
    }

    // ───────────────────────────── content ─────────────────────────────

    /// Read a file at a changeset.
    pub fn read_file(&self, cs: &ChangesetId, path: &str) -> Result<Vec<u8>> {
        self.inner.store.get_kind(&self.find_file(cs, path)?, ObjectKind::Blob)
    }

    /// Size and content of a file, to be read piece by piece ([`ObjectStore::open_blob`]).
    pub fn open_file(&self, cs: &ChangesetId, path: &str) -> Result<(u64, Box<dyn Read + Send>)> {
        self.inner.store.open_blob(&self.find_file(cs, path)?)
    }

    fn find_file(&self, cs: &ChangesetId, path: &str) -> Result<ObjectId> {
        let path = fsutil::normalize_rel_path(path)?;
        let found = tree_ops::lookup(&self.inner.store, &self.tree_of(cs)?, &path)?;
        let file = found.filter(|e| e.kind != EntryKind::Dir);
        Ok(file.ok_or_else(|| VcsError::NotFound(format!("{path} at {}", cs.short())))?.hash)
    }

    /// Entries of the directory `path` ("" = the top one) at a changeset, with
    /// the size of each file.
    pub fn list_dir(&self, cs: &ChangesetId, path: &str) -> Result<Vec<(TreeEntry, u64)>> {
        let store = &self.inner.store;
        let mut dir = self.tree_of(cs)?;
        if !path.is_empty() {
            let path = fsutil::normalize_rel_path(path)?;
            dir = match tree_ops::lookup(store, &dir, &path)? {
                Some(e) if e.kind == EntryKind::Dir => e.hash,
                _ => return Err(VcsError::NotFound(format!("directory {path} at {}", cs.short()))),
            };
        }
        let with_size = |e: TreeEntry| {
            let size = if e.kind == EntryKind::Dir { 0 } else { store.body_len(&e.hash)? };
            Ok((e, size))
        };
        tree_ops::read_tree(store, &dir)?.entries.into_iter().map(with_size).collect()
    }

    /// All file paths at a changeset (sorted).
    pub fn list_files(&self, cs: &ChangesetId) -> Result<Vec<String>> {
        Ok(self.flat_tree(cs)?.into_keys().collect())
    }

    /// Flattened `path → file` listing at a changeset.
    pub fn flat_tree(&self, cs: &ChangesetId) -> Result<FlatTree> {
        tree_ops::flatten(&self.inner.store, &self.tree_of(cs)?)
    }

    /// Changes introduced by `cs` relative to its first parent.
    pub fn diff(&self, cs: &ChangesetId) -> Result<Vec<FileChange>> {
        let c = self.load_changeset(cs)?;
        let parent = c.parents.first().copied().unwrap_or(ChangesetId::NULL);
        let mut out = self.diff_between(&parent, cs)?;
        if !c.conflicts.is_empty() {
            let set: HashSet<&String> = c.conflicts.iter().collect();
            for fc in &mut out {
                if set.contains(&fc.path) {
                    fc.kind = FileChangeKind::Conflicted;
                }
            }
        }
        Ok(out)
    }

    /// Unified diffs between two changesets.
    pub fn diff_between(&self, from: &ChangesetId, to: &ChangesetId) -> Result<Vec<FileChange>> {
        let a = self.tree_of(from)?;
        let b = self.tree_of(to)?;
        let changes = tree_ops::diff_trees(&self.inner.store, &a, &b)?;
        self.file_changes(changes)
    }

    pub(crate) fn file_changes(&self, changes: Vec<tree_ops::TreeChange>) -> Result<Vec<FileChange>> {
        let store = &self.inner.store;
        changes
            .into_par_iter()
            .map(|(path, before, after)| {
                let kind = change_kind(&before, &after);
                let old = before.map(|m| store.get_kind(&m.hash, ObjectKind::Blob)).transpose()?;
                let new = after.map(|m| store.get_kind(&m.hash, ObjectKind::Blob)).transpose()?;
                let diff = crate::diff::unified_diff(&path, old.as_deref(), new.as_deref());
                Ok(FileChange { path, kind, diff: Some(diff) })
            })
            .collect()
    }

    /// [`Repo::diff_between`] for a hub: one file after the other, so that a long list
    /// does not hold up the projects of others, and all of them share what it may cost
    /// ([`MAX_DIFF_FILES`], [`MAX_DIFF_TOTAL`]).
    pub fn list_changes(&self, from: &ChangesetId, to: &ChangesetId) -> Result<Vec<FileChange>> {
        let store = &self.inner.store;
        let (mut left, mut pairs) = (MAX_DIFF_TOTAL, MAX_DIFF_PAIRS);
        let change = |(path, before, after): tree_ops::TreeChange| {
            let size = [&before, &after].into_iter().flatten().map(|m| store.body_len(&m.hash)).sum::<Result<u64>>()?;
            let kind = change_kind(&before, &after);
            if size > left {
                return Ok(FileChange { path, kind, diff: None });
            }
            left -= size;
            let read = |m: Option<FileMeta>| m.map(|m| store.get_kind(&m.hash, ObjectKind::Blob)).transpose();
            let diff = unified_diff_within(&path, read(before)?.as_deref(), read(after)?.as_deref(), &mut pairs);
            Ok(FileChange { path, kind, diff: Some(diff) })
        };
        let changes = tree_ops::diff_trees_within(store, &self.tree_of(from)?, &self.tree_of(to)?, MAX_DIFF_FILES)?;
        changes.into_iter().map(change).collect()
    }

    // ───────────────────────────── merge ─────────────────────────────

    /// Merge `branch` into `into` (authored by `Author::System`).
    pub fn merge(&self, branch: &str, into: &str) -> Result<MergeOutcome> {
        self.merge_as(branch, into, Author::System)
    }

    pub fn merge_as(&self, branch: &str, into: &str, author: Author) -> Result<MergeOutcome> {
        let src = self.head(branch)?;
        self.merge_changeset_from(&src, Some(branch), into, author, &format!("merge {branch} into {into}"))
    }

    /// [`Repo::merge_as`] with the words of the change it makes chosen by the caller instead of
    /// "merge X into Y". A person's commit uses it: when `into` has moved meanwhile, the merge is the commit, and
    /// it carries the person's message. (A fast-forward keeps the source's own message.)
    pub fn merge_branch_with(&self, branch: &str, into: &str, author: Author, message: &str) -> Result<MergeOutcome> {
        let src = self.head(branch)?;
        self.merge_changeset_from(&src, Some(branch), into, author, message)
    }

    /// Merge changeset `src` into branch `into`; fast-forwards when possible.
    ///
    /// Files both sides changed are merged per file (§5 of
    /// `docs/VCS_FINGERPRINT_PLAN.md`, see `crate::merge`). If any file is
    /// left unresolved, nothing lands: the merge is stored as a pending merge
    /// and the outcome names it ([`MergeOutcome::pending`]). Asking again
    /// for a merge of the same `src` into `into` while it is pending returns
    /// that same pending merge.
    pub fn merge_changeset(&self, src: &ChangesetId, into: &str, author: Author, message: &str) -> Result<MergeOutcome> {
        self.merge_changeset_from(src, None, into, author, message)
    }

    /// [`Repo::merge_changeset`], naming the branch `src` came from (kept by a
    /// pending merge so people see which branch waits, [`crate::PendingMerge::from`]).
    pub(crate) fn merge_changeset_from(
        &self,
        src: &ChangesetId,
        from: Option<&str>,
        into: &str,
        author: Author,
        message: &str,
    ) -> Result<MergeOutcome> {
        self.merge_into(src, from, into, author, message, None)
    }

    /// Merge `src` into `into`. A pending merge of the same branch into the
    /// same target (`from`), and `replacing` (the pending merge a finish
    /// makes again), are replaced by the result: dropped once it lands, or
    /// superseded by the new pending merge, which keeps their decisions on
    /// files whose versions did not change ([`MergeOutcome::replaced`]).
    /// `replacing` is never returned as "the same merge, still pending".
    pub(crate) fn merge_into(
        &self,
        src: &ChangesetId,
        from: Option<&str>,
        into: &str,
        author: Author,
        message: &str,
        replacing: Option<&str>,
    ) -> Result<MergeOutcome> {
        let _busy = self.porcelain_op();
        let _ticket = self.inner.store.write_ticket();
        if *src != ChangesetId::NULL {
            self.touch_changeset(src)?;
        }
        let done = |head: ChangesetId, fast_forward: bool, up_to_date: bool| -> Result<MergeOutcome> {
            let replaced = self.drop_replaced(into, from, replacing)?;
            Ok(MergeOutcome { head, conflicts: vec![], fast_forward, up_to_date, pending: None, replaced, premerged: vec![] })
        };
        loop {
            let dst = self.head(into)?;
            if self.is_ancestor(src, &dst)? {
                return done(dst, false, true);
            }
            if self.is_ancestor(&dst, src)? {
                match self.inner.refs.cas(into, dst, *src, "merge", &format!("fast-forward: {message}")) {
                    Ok(()) => return done(*src, true, false),
                    Err(VcsError::Stale { .. }) => continue,
                    Err(e) => return Err(e),
                }
            }
            if let Some(pending) = self.find_pending(into, src, replacing)? {
                return Ok(pending);
            }
            let base = self.merge_base(src, &dst)?;
            let mut w = self.inner.store.writer();
            let header = ChangeHeader::new(vec![dst, *src], &author, into, message);
            let res = self.merge_heads(&mut w, &header, &base, &dst, src)?;
            if !res.unresolved.is_empty() {
                self.sync_session(&mut w)?;
                drop(w);
                return self.open_pending(dst, *src, base, from, &header, res, replacing);
            }
            let (id, _) = self.write_changeset(&mut w, header, res.tree, vec![])?;
            self.sync_session(&mut w)?;
            drop(w);
            match self.inner.refs.cas(into, dst, id, "merge", message) {
                Ok(()) => return Ok(MergeOutcome { premerged: res.premerged, ..done(id, false, false)? }),
                Err(VcsError::Stale { .. }) => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// How merging change `src` (a branch's head, or what a waiting merge
    /// brings) into `into` would go, without doing it: the files it changed
    /// since both had the same state, and those that would wait for a
    /// decision. `None` when `into` has all of it.
    pub fn preview_merge(&self, src: &ChangesetId, into: &str) -> Result<Option<MergePreview>> {
        let _busy = self.porcelain_op();
        // What the merge engine writes on the way stays unreferenced and goes with the next sweep.
        let _ticket = self.inner.store.write_ticket();
        let (src, dst) = (*src, self.head(into)?);
        if self.is_ancestor(&src, &dst)? {
            return Ok(None);
        }
        let base = self.merge_base(&src, &dst)?;
        let changes = tree_ops::diff_trees(&self.inner.store, &self.tree_of(&base)?, &self.tree_of(&src)?)?;
        let files: Vec<String> = changes.into_iter().map(|(p, ..)| p).collect();
        let (mut conflicts, mut places) = (Vec::new(), 0);
        if base != dst {
            for c in self.try_merge(&base, &dst, &src)?.unresolved {
                let ancestor = c.ancestor.filter(|_| !c.ambiguous_ancestor);
                places += self.parts_between(&c.path, c.ours, c.theirs, ancestor)?.conflicts().max(1);
                conflicts.push(c.path);
            }
        }
        Ok(Some(MergePreview { files, conflicts, places }))
    }

    /// Merge the files of `theirs` into those of `ours`, for a change with this `header`.
    fn merge_heads(&self, w: &mut WriteSession<'_>, header: &ChangeHeader, base: &ChangesetId, ours: &ChangesetId, theirs: &ChangesetId) -> Result<MergeResult> {
        let (base, ours, theirs) = (self.tree_of(base)?, self.tree_of(ours)?, self.tree_of(theirs)?);
        let mut versions = header.versions([], HashMap::new());
        merge_trees(&self.inner.store, w, &base, &ours, &theirs, &mut versions, self.inner.opts.max_work)
    }

    /// [`Self::merge_heads`], only to see how it goes.
    fn try_merge(&self, base: &ChangesetId, ours: &ChangesetId, theirs: &ChangesetId) -> Result<MergeResult> {
        let header = ChangeHeader {
            parents: vec![*ours, *theirs],
            author: author_to_string(&Author::System),
            branch: String::new(),
            message: String::new(),
            // Fixed, so that asking again writes nothing new.
            time_ms: self.load_changeset(theirs)?.time_ms,
        };
        self.merge_heads(&mut self.inner.store.writer(), &header, base, ours, theirs)
    }

    /// What `head` has that `base` does not, and what a merge of the two would leave
    /// for a decision.
    pub fn compare(&self, base: &ChangesetId, head: &ChangesetId) -> Result<Comparison> {
        let _ticket = self.inner.store.write_ticket();
        let merge_base = self.merge_base(base, head)?;
        // First: it has a limit, which then holds for the merge as well.
        let files = self.list_changes(&merge_base, head)?;
        let conflicts = if merge_base == *base || merge_base == *head { vec![] } else { self.try_merge(&merge_base, base, head)?.unresolved };
        Ok(Comparison {
            merge_base,
            changesets: self.range(&[*head], &[*base])?,
            files,
            conflicts: conflicts.into_iter().map(|c| c.path).collect(),
        })
    }

    /// Like [`Repo::merge_changeset`], for a merge somebody looked at first: the
    /// branch stays as it is if its head is not `expected` any more
    /// ([`VcsError::Stale`]) or if a file needs a decision ([`VcsError::Conflict`]:
    /// no merge is left waiting for it). `src` is checked like something that was pushed.
    pub fn merge_clean(&self, src: &ChangesetId, into: &str, expected: ChangesetId, author: Author, message: &str) -> Result<MergeOutcome> {
        let _busy = self.porcelain_op();
        let _ticket = self.inner.store.write_ticket();
        self.head(into)?;
        self.inspect(&[RefUpdate { branch: into.into(), old: expected, new: *src, force: false }])?;
        let done = |head, fast_forward, up_to_date, premerged| MergeOutcome {
            head,
            conflicts: vec![],
            fast_forward,
            up_to_date,
            pending: None,
            replaced: vec![],
            premerged,
        };
        if self.is_ancestor(src, &expected)? {
            return Ok(done(expected, false, true, vec![]));
        }
        if self.is_ancestor(&expected, src)? {
            self.sync()?;
            self.inner.refs.cas(into, expected, *src, "merge", &format!("fast-forward: {message}"))?;
            return Ok(done(*src, true, false, vec![]));
        }
        let mut w = self.inner.store.writer();
        let header = ChangeHeader::new(vec![expected, *src], &author, into, message);
        let res = self.merge_heads(&mut w, &header, &self.merge_base(src, &expected)?, &expected, src)?;
        if !res.unresolved.is_empty() {
            return Err(VcsError::Conflict(res.unresolved.into_iter().map(|c| c.path).collect()));
        }
        let (id, _) = self.write_changeset(&mut w, header, res.tree, vec![])?;
        self.sync_session(&mut w)?;
        self.inner.refs.cas(into, expected, id, "merge", message)?;
        Ok(done(id, false, false, res.premerged))
    }

    /// Move `into` to change `src` of branch `from`, if `src` already holds
    /// everything `into` has: what was tried on `from` is exactly what lands.
    /// `None` when it does not (bring `into` into `from` first).
    ///
    /// Waiting merges of `from` into `into` are over with it, but not one in
    /// which somebody has chosen something: that one is theirs to finish, and
    /// nothing lands ([`VcsError::MergeBegun`]).
    pub fn land(&self, src: &ChangesetId, from: &str, into: &str, message: &str) -> Result<Option<Landed>> {
        let _busy = self.porcelain_op();
        let _ticket = self.inner.store.write_ticket();
        self.touch_changeset(src)?;
        // Held to the end: a choice made meanwhile waits, then finds the merge landed.
        let _g = self.inner.merges.lock();
        loop {
            let dst = self.head(into)?;
            let up_to_date = self.is_ancestor(src, &dst)?;
            if !up_to_date {
                if !self.is_ancestor(&dst, src)? {
                    return Ok(None);
                }
                if self.pending_merges()?.iter().any(|m| m.brings(from, into) && m.chosen) {
                    return Err(VcsError::MergeBegun { from: from.to_string(), into: into.to_string() });
                }
                match self.inner.refs.cas(into, dst, *src, "merge", message) {
                    Ok(()) => {}
                    Err(VcsError::Stale { .. }) => continue,
                    Err(e) => return Err(e),
                }
            }
            let head = if up_to_date { dst } else { *src };
            let replaced = self.drop_replaced(into, Some(from), None)?;
            return Ok(Some(Landed { before: dst, head, replaced }));
        }
    }

    // ───────────────────────────── git / workspaces ─────────────────────────────

    /// Write `branch`'s head as a commit on `refs/heads/malachite/<branch>` in the
    /// git repository at `git_root`. Never touches HEAD, the index or the worktree.
    /// Returns the git commit sha (hex).
    pub fn export_git(&self, branch: &str, git_root: &Path) -> Result<String> {
        let _busy = self.porcelain_op();
        crate::git::export_git(self, branch, git_root)
    }

    /// Start (or attach to) the branch actor owning `workdir`. Materializes the
    /// working copy if `workdir` doesn't exist (or is empty). Needs a Tokio runtime.
    pub async fn workspace(&self, branch: &str, workdir: impl AsRef<Path>) -> Result<crate::WorkspaceHandle> {
        crate::workspace::open(self.clone(), branch.to_string(), workdir.as_ref().to_path_buf()).await
    }

    /// Put `files` (paths relative to `root`) into a working copy as clones
    /// of their shared cache entries (`crate::fpcache`). `replace: false`:
    /// none of them exists yet (a new working copy). `replace: true`: each
    /// replaces whatever is at its path and gets a fresh mtime (a working
    /// copy moving to another change). Returns how many were cloned (the
    /// rest were copied, or are symlinks).
    pub(crate) fn place_files(&self, root: &Path, files: &[(&str, FileMeta)], replace: bool) -> Result<usize> {
        let _busy = self.porcelain_op();
        let cache = &self.inner.fp_cache;
        cache.note_used(files.iter().filter(|(_, m)| m.kind == EntryKind::File).map(|(_, m)| m.hash));
        // Every folder on the way has to be a real one: behind a symlink a file would
        // land somewhere else. So new symlinks come last, the deepest first: for a Mac,
        // the folder `a` of one file can be the symlink `A`.
        std::fs::create_dir_all(root).at(root)?;
        let dirs: BTreeSet<&str> = files.iter().flat_map(|(p, _)| p.match_indices('/').map(|(i, _)| &p[..i])).collect();
        dirs.iter().try_for_each(|d| fsutil::real_dir(&root.join(d)))?;
        let store = &self.inner.store;
        let place = |(p, m): &(&str, FileMeta)| cache.place(store, m, &root.join(p), replace);
        let (mut links, regular): (Vec<_>, Vec<_>) = files.iter().partition(|(_, m)| m.kind == EntryKind::Symlink);
        links.sort_by_key(|(p, _)| std::cmp::Reverse(p.matches('/').count()));
        let placed: Vec<Placed> = regular.par_iter().map(place).collect::<Result<_>>()?;
        links.iter().try_for_each(|link| place(link).map(|_| ()))?;
        Ok(placed.iter().filter(|p| **p == Placed::Cloned).count())
    }

    /// Remove files of the shared cache that no working copy shares blocks with, although a branch still has their
    /// contents; they are written again when a working copy needs them. Returns the ones that are gone.
    pub fn drop_cached_files(&self, files: &[PathBuf]) -> Vec<PathBuf> { self.inner.fp_cache.drop_entries(files) }

    /// The shared fingerprint cache.
    pub(crate) fn fp_cache(&self) -> &FpCache {
        &self.inner.fp_cache
    }
}

fn change_kind(before: &Option<FileMeta>, after: &Option<FileMeta>) -> FileChangeKind {
    match (before, after) {
        (None, Some(_)) => FileChangeKind::Added,
        (Some(_), None) => FileChangeKind::Removed,
        _ => FileChangeKind::Modified,
    }
}

/// The owner `branch` had according to the newest `create` (or compaction
/// snapshot) among `older` (newest first): `delete` entries written before
/// they carried the owner.
fn owner_before(older: &[OpLogEntry], branch: &str) -> Option<AgentId> {
    older.iter().filter(|e| e.branch == branch).find(|e| e.op == "create" || e.op == crate::refs::OP_SNAPSHOT)?.owner
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Long messages fill neither the memory nor a page of history.
    #[test]
    fn long_messages_have_their_limits() {
        let t = tempfile::tempdir().unwrap();
        let repo = Repo::open_with(t.path(), RepoOptions { fsync: false, ..Default::default() }).unwrap();
        repo.create_empty_branch("main", None).unwrap();
        let commit = |size: usize| repo.commit_files("main", &[], Author::Human, &"x".repeat(size));
        assert!(matches!(commit(1 << 20), Err(VcsError::TooLarge(_))));
        let ids: Vec<_> = (0..100).map(|_| commit(1_000_000).unwrap().id).collect();
        let mut most = 0;
        for id in ids.iter().chain(&ids) {
            assert_eq!(repo.load_changeset(id).unwrap().message.len(), 1_000_000);
            most = most.max(repo.inner.cs_cache.iter().map(|cs| cs.memory()).sum());
        }
        assert!((MAX_KEPT / 2..=MAX_KEPT).contains(&most), "{most}");
        let (mut from, mut found) = (vec![repo.head("main").unwrap()], vec![]);
        while !from.is_empty() {
            let page = repo.log_page(&from, 50).unwrap();
            assert!((1..=9).contains(&page.changesets.len()), "{}", page.changesets.len());
            found.extend(page.changesets.into_iter().map(|(id, _)| id));
            from = page.next;
        }
        assert!(found.iter().rev().eq(&ids));
        assert_eq!(repo.log("main", 0).unwrap().len(), 100, "all, if somebody wants all");
    }

    /// The diffs of one list share what they may cost.
    #[test]
    fn a_list_of_diffs_ends_soon() {
        let t = tempfile::tempdir().unwrap();
        let repo = Repo::open_with(t.path(), RepoOptions { fsync: false, ..Default::default() }).unwrap();
        repo.create_empty_branch("main", None).unwrap();
        // Every line of one side may have to be compared with every line of the other.
        let commit = |line: &str| {
            let files: Vec<_> = (0..8).map(|i| (format!("f{i}"), Some(format!("{i}{line}\n").repeat(20_000).into_bytes()))).collect();
            repo.commit_files("main", &files, Author::Human, "edit").unwrap().id
        };
        let (one, two) = (commit("a"), commit("b"));
        let list = repo.list_changes(&one, &two).unwrap();
        let too_large: Vec<bool> = list.iter().map(|f| f.diff.as_ref().unwrap().contains("too large to diff")).collect();
        assert_eq!(too_large, [false, false, false, false, false, true, true, true]);
    }

    /// Somebody commits during an undo: it never takes back that commit as well.
    #[test]
    fn an_undo_takes_back_what_it_saw() {
        let t = tempfile::tempdir().unwrap();
        let repo = Repo::open_with(t.path(), RepoOptions { fsync: false, ..Default::default() }).unwrap();
        repo.create_empty_branch("main", None).unwrap();
        let commit = || drop(repo.commit_files("main", &[], Author::Human, "edit").unwrap());
        let together = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            s.spawn(|| {
                for _ in 0..100 {
                    commit();
                    together.wait();
                    commit();
                    together.wait();
                }
            });
            for _ in 0..100 {
                together.wait();
                let undone = repo.undo("main");
                assert!(matches!(undone, Ok(_) | Err(VcsError::Stale { .. })), "{undone:?}");
                together.wait();
            }
        });
        repo.undo("main").unwrap();
        for steps in repo.oplog(Some("main"), 0).unwrap().windows(2) {
            if (&*steps[0].op, &*steps[1].op) == ("undo", "commit") {
                assert_eq!(steps[0].new, steps[1].old);
            }
        }
    }
}
