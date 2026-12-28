//! Erlang-style branch actors that own a materialized working copy.
//!
//! [`Repo::workspace`] returns a [`WorkspaceHandle`]: a cheap, cloneable
//! address of a `BranchActor` (a supervisor tokio task + bounded mpsc
//! mailbox). Each message is processed on the blocking pool; if the handler
//! panics, the supervisor drops the actor state, replies `ActorCrashed`, and
//! rebuilds the state from disk (workspace state file + branch head from the op
//! log) before handling the next message.
//!
//! The working copy's dirstate (`path → (mtime, size, ino, hash)`) makes
//! status O(stat) for unchanged files. Every file of a working copy is an APFS
//! `clonefile(2)` clone of its entry in the shared fingerprint cache
//! (`crate::fpcache`, plan §4), copied where cloning is not possible. Moving
//! a working copy to another change re-links only the paths whose contents
//! changed. A large file an agent commits becomes the entry itself, as a clone
//! of the agent's own file, so the next working copy shares its blocks with it.
//!
//! **Put away** ([`WorkspaceHandle::put_away`]). A working copy whose every
//! file is saved on its branch can be moved out of the way to free its disk
//! space. The state file stays and says so; opening the workspace again lays
//! the files out from the branch, and what `delete_file` kept can still be
//! restored.
//!
//! **Merges that wait for a decision** (`docs/VCS_FINGERPRINT_PLAN.md` §5.1).
//! No conflict markers are ever written into a working copy:
//!
//! * [`WorkspaceHandle::sync_from`] whose merge leaves files unresolved
//!   returns the outcome with [`MergeOutcome::pending`] set and leaves the
//!   branch and the working copy as they were. Once the merge is finished,
//!   the branch moves and the (clean) working copy follows it.
//! * A commit that races a concurrent change to its branch is merged with
//!   it. If that merge waits for decisions, the commit is kept as the working
//!   copy's parent (off the branch, held by the pending merge) and the
//!   working copy keeps its files. Until the merge is finished or abandoned
//!   the workspace **waits**: commit and sync fail with
//!   [`VcsError::MergePending`]; status, diff, delete, move and restore work.
//!   Finished: the branch now contains the commit and the working copy
//!   follows it. Finished into a branch that moved again, the result may
//!   wait in a new pending merge that replaces the first: the workspace
//!   waits on that one (it holds the commit). Abandoned: the workspace steps
//!   back to the commit's parent and nothing on disk changes, so the commit's
//!   changes (and any edits made while waiting) are uncommitted edits again
//!   and nothing the agent wrote is lost. The next commit races the branch
//!   like any other and is merged with it: a file the branch changed too
//!   waits for a decision again instead of being overwritten. The abandoned
//!   commit stays readable (e.g. [`WorkspaceHandle::restore`] from it) and
//!   is kept by the workspace (a GC root) until its next commit.

use crate::error::{IoCtx, Result, VcsError};
use crate::fsutil::{self, Found, WalkedFile};
use crate::id::{ObjectId, ObjectKind};
use crate::object::EntryKind;
use crate::repo::{MergeOutcome, Repo};
use crate::tree_ops::{self, FileMeta, FlatTree, TreeChange};
use mlc_protocol::{Author, ChangesetId, ChangesetInfo, FileChange, FileChangeKind};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use tokio::sync::{mpsc, oneshot};

const MAILBOX: usize = 64;
/// A dirstate entry is trusted only if the file's mtime is this much older than
/// when the entry was recorded (guards against same-tick modifications).
const RACY_NS: i64 = 2_000_000_000;

/// A committed file of at least this size becomes the shared entry of its contents. Below it, the entry costs more
/// time at the commit than the blocks are worth.
const SHARE_COMMITTED: usize = 64 * 1024;

pub(crate) struct ActorEntry {
    branch: String,
    tx: mpsc::WeakSender<Msg>,
    restarts: Arc<AtomicU32>,
}

enum Msg {
    Status(oneshot::Sender<Result<Vec<FileChange>>>),
    Diff(oneshot::Sender<Result<Vec<FileChange>>>),
    Commit { author: Author, message: String, reply: oneshot::Sender<Result<Option<ChangesetInfo>>> },
    DeleteFile { path: String, reply: oneshot::Sender<Result<Vec<String>>> },
    MoveFile { from: String, to: String, reply: oneshot::Sender<Result<Vec<String>>> },
    Restore { path: String, from: Option<ChangesetId>, reply: oneshot::Sender<Result<Vec<String>>> },
    SyncFrom { branch: String, author: Author, reply: oneshot::Sender<Result<MergeOutcome>> },
    Head(oneshot::Sender<Result<ChangesetId>>),
    PutAway { to: PathBuf, unsaved: UnsavedIn, reply: oneshot::Sender<Result<PutAway>> },
    Panic(oneshot::Sender<Result<()>>),
    Close(oneshot::Sender<Result<()>>),
}

/// Given the folder of a working copy (where it is, then where it was moved) and what its base records, names the files
/// that are saved nowhere (one per folder is enough). See [`WorkspaceHandle::put_away`].
pub type UnsavedIn = Box<dyn Fn(&Path, &dyn Fn(&str) -> bool) -> Vec<String> + Send>;

/// What [`WorkspaceHandle::put_away`] did. Everything but `Gone` left the working copy as it was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PutAway {
    /// The working copy is at the place it was moved to and the actor has stopped.
    Gone,
    /// These files have changes that are not committed.
    Uncommitted(Vec<String>),
    /// Its last commit is not on its branch (a merge waits for a decision).
    NotOnBranch,
    /// These files are left out by the ignore rules, so no commit has them.
    Unsaved(Vec<String>),
}

impl Msg {
    fn fail(self, e: VcsError) {
        match self {
            Msg::Status(r) | Msg::Diff(r) => drop(r.send(Err(e))),
            Msg::Commit { reply, .. } => drop(reply.send(Err(e))),
            Msg::DeleteFile { reply, .. } | Msg::Restore { reply, .. } | Msg::MoveFile { reply, .. } => {
                drop(reply.send(Err(e)))
            }
            Msg::SyncFrom { reply, .. } => drop(reply.send(Err(e))),
            Msg::Head(r) => drop(r.send(Err(e))),
            Msg::PutAway { reply, .. } => drop(reply.send(Err(e))),
            Msg::Panic(r) | Msg::Close(r) => drop(r.send(Err(e))),
        }
    }
}

/// Address of a branch actor. Cloneable; all methods are async and
/// serialized through the actor's mailbox.
#[derive(Clone)]
pub struct WorkspaceHandle {
    tx: mpsc::Sender<Msg>,
    branch: String,
    workdir: PathBuf,
    restarts: Arc<AtomicU32>,
}

impl std::fmt::Debug for WorkspaceHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkspaceHandle").field("branch", &self.branch).field("workdir", &self.workdir).finish()
    }
}

impl WorkspaceHandle {
    pub fn branch(&self) -> &str {
        &self.branch
    }

    pub fn workdir(&self) -> &Path {
        &self.workdir
    }

    /// How many times the supervisor restarted this actor after a panic.
    pub fn restarts(&self) -> u32 {
        self.restarts.load(Ordering::Relaxed)
    }

    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    async fn call<T>(&self, make: impl FnOnce(oneshot::Sender<Result<T>>) -> Msg) -> Result<T> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(make(tx)).await.map_err(|_| VcsError::ActorClosed)?;
        rx.await.map_err(|_| VcsError::ActorCrashed)?
    }

    /// Uncommitted changes relative to the working copy's parent (no diff text).
    pub async fn status(&self) -> Result<Vec<FileChange>> {
        self.call(Msg::Status).await
    }

    /// Uncommitted changes with unified diffs.
    pub async fn diff(&self) -> Result<Vec<FileChange>> {
        self.call(Msg::Diff).await
    }

    /// Commit all working-copy changes. `None` if there was nothing to commit.
    /// If the branch head moved concurrently, the commit is merged with it and
    /// the merge result (written to the working copy) is returned; if that
    /// merge waits for decisions, the commit itself is returned and the
    /// workspace waits for the merge (see the module docs).
    pub async fn commit(&self, author: Author, message: &str) -> Result<Option<ChangesetInfo>> {
        let message = message.to_string();
        self.call(|reply| Msg::Commit { author, message, reply }).await
    }

    /// Delete a file or directory from the working copy (undo with [`Self::restore`]).
    /// Returns the deleted file paths.
    pub async fn delete_file(&self, path: &str) -> Result<Vec<String>> {
        let path = path.to_string();
        self.call(|reply| Msg::DeleteFile { path, reply }).await
    }

    /// Move a file or directory within the working copy. The next commit
    /// records the move, so each moved file keeps its history (even if it is
    /// also edited before that commit). Fails if `to` exists. Returns the
    /// moved files' new paths.
    pub async fn move_file(&self, from: &str, to: &str) -> Result<Vec<String>> {
        let (from, to) = (from.to_string(), to.to_string());
        self.call(|reply| Msg::MoveFile { from, to, reply }).await
    }

    /// Restore a file or directory from `from` (default: the working copy's
    /// parent), or from the actor's trash of deleted files. Returns restored paths.
    pub async fn restore(&self, path: &str, from: Option<ChangesetId>) -> Result<Vec<String>> {
        let path = path.to_string();
        self.call(|reply| Msg::Restore { path, from, reply }).await
    }

    /// Merge `branch` into this workspace's branch and update the working copy.
    /// The working copy must be clean ([`VcsError::Dirty`] otherwise). A
    /// merge that waits for decisions ([`MergeOutcome::pending`]) changes
    /// neither the branch nor the working copy (see the module docs).
    pub async fn sync_from(&self, branch: &str, author: Author) -> Result<MergeOutcome> {
        let branch = branch.to_string();
        self.call(|reply| Msg::SyncFrom { branch, author, reply }).await
    }

    /// The working copy's parent changeset.
    pub async fn head(&self) -> Result<ChangesetId> {
        self.call(Msg::Head).await
    }

    /// Move the working copy to `to` (on the same volume, not there yet) if nothing in it would be lost: no uncommitted
    /// change, its last commit on its branch, and `unsaved` finds no file outside history. All of it is checked before the
    /// move and again after it, so a file written meanwhile brings the working copy back. What is at `to` when the process
    /// dies in between was not checked to the end: whoever finds it moves it back. After [`PutAway::Gone`] the actor
    /// stops; the next [`Repo::workspace`] for the same place lays the files out from the branch again.
    pub async fn put_away(&self, to: &Path, unsaved: UnsavedIn) -> Result<PutAway> {
        let to = to.to_path_buf();
        self.call(|reply| Msg::PutAway { to, unsaved, reply }).await
    }

    /// Persist state and stop the actor. Other handles get `ActorClosed` afterwards.
    pub async fn close(&self) -> Result<()> {
        match self.call(Msg::Close).await {
            Err(VcsError::ActorClosed) => Ok(()),
            r => r,
        }
    }

    /// Test hook: make the actor panic while handling a message.
    #[doc(hidden)]
    pub async fn inject_panic(&self) -> Result<()> {
        self.call(Msg::Panic).await
    }
}

// ─────────────────────────────── actor state ───────────────────────────────

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DirEntry {
    mtime_ns: i64,
    size: u64,
    ino: u64,
    hash: ObjectId,
    exec: bool,
    symlink: bool,
    recorded_ns: i64,
}

#[derive(Clone, Serialize, Deserialize)]
struct StateFile {
    branch: String,
    workdir: PathBuf,
    base: ChangesetId,
    dirstate: HashMap<String, DirEntry>,
    trash: HashMap<String, (EntryKind, ObjectId, bool)>,
    /// Moves not committed yet: destination → source path in `base`
    /// (absent in state files written before moves were recorded).
    #[serde(default)]
    moves: BTreeMap<String, String>,
    /// The pending merge `base` waits on (see the module docs).
    #[serde(default)]
    waiting: Option<String>,
    /// A commit whose merge was abandoned: its changes are uncommitted
    /// edits of the working copy; kept until the next commit.
    #[serde(default)]
    abandoned: Option<ChangesetId>,
    /// The working copy was put away ([`WorkspaceHandle::put_away`]), or is being laid out: a file that is missing in it
    /// comes, and does not count as deleted. Written only when it is so, and last: the Malachite before it reads no list
    /// that is longer than it knows.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    away: bool,
}

/// A working copy on trial at another place: it goes back unless it is said to stay there, also when the check panics.
struct Moved {
    home: PathBuf,
    to: PathBuf,
    stays: bool,
}

impl Moved {
    fn to(home: &Path, to: &Path) -> Result<Moved> {
        std::fs::rename(home, to).at(home)?;
        Ok(Moved { home: home.to_path_buf(), to: to.to_path_buf(), stays: false })
    }

    fn back(&mut self) -> Result<()> {
        self.stays = true;
        std::fs::rename(&self.to, &self.home).at(&self.to)
    }
}

impl Drop for Moved {
    fn drop(&mut self) {
        if !self.stays
            && let Err(e) = self.back()
        {
            tracing::error!("workspace {}: cannot be moved back: {e}", self.home.display());
        }
    }
}

struct ActorState {
    repo: Repo,
    branch: String,
    workdir: PathBuf,
    state_path: PathBuf,
    base: ChangesetId,
    base_tree: ObjectId,
    base_files: FlatTree,
    dirstate: HashMap<String, DirEntry>,
    trash: HashMap<String, FileMeta>,
    /// Uncommitted moves: destination → source path in `base`.
    moves: BTreeMap<String, String>,
    /// The pending merge `base` (a commit off the branch) waits on.
    waiting: Option<String>,
    /// A commit whose merge was abandoned (see [`StateFile::abandoned`]).
    abandoned: Option<ChangesetId>,
}

fn state_path(repo: &Repo, workdir: &Path) -> PathBuf {
    let h = blake3::hash(workdir.as_os_str().as_encoded_bytes());
    repo.dir().join("workspaces").join(format!("{}.state", &h.to_hex()[..20]))
}

/// GC roots held by a persisted workspace state file: its `base` changeset
/// (and a commit whose merge was abandoned, while it is kept) and the blobs
/// in its trash (which keep `delete_file` undoable). Dirstate hashes are not
/// roots (they may never have been stored). `None` if `bytes` is not a state
/// file — the actor treats such a file as absent too.
pub(crate) fn state_file_roots(bytes: &[u8]) -> Option<(Vec<ChangesetId>, Vec<ObjectId>)> {
    let sf = rmp_serde::from_slice::<StateFile>(bytes).ok()?;
    let changes = std::iter::once(sf.base).chain(sf.abandoned).collect();
    Some((changes, sf.trash.into_values().map(|(_, hash, _)| hash).collect()))
}

/// The bases of the persisted workspaces whose working copy still exists
/// (unreadable state files skipped). A state file outlives its working copy
/// when the daemon removes the directory, so its base alone says nothing.
pub(crate) fn live_bases(repo: &Repo) -> Vec<ChangesetId> {
    let dir = repo.dir().join("workspaces");
    let Ok(rd) = std::fs::read_dir(&dir) else { return Vec::new() };
    rd.filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "state"))
        .filter_map(|p| std::fs::read(p).ok())
        .filter_map(|b| rmp_serde::from_slice::<StateFile>(&b).ok())
        .filter(|sf| sf.workdir.is_dir())
        .map(|sf| sf.base)
        .collect()
}

fn now_ns() -> i64 {
    fsutil::now_ns() as i64
}

/// The metadata of `abs` (links not followed); `None` when nothing is there (or its folder is a file now).
fn metadata_if_there(abs: &Path) -> Result<Option<std::fs::Metadata>> {
    match std::fs::symlink_metadata(abs) {
        Ok(md) => Ok(Some(md)),
        Err(e) if is_gone(&e) => Ok(None),
        Err(e) => Err(VcsError::Io { path: abs.to_path_buf(), source: e }),
    }
}

fn is_gone(e: &std::io::Error) -> bool { matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) }

fn dir_entry(md: &std::fs::Metadata, hash: ObjectId, recorded_ns: i64) -> DirEntry {
    DirEntry {
        mtime_ns: fsutil::mtime_ns(md) as i64,
        size: md.len(),
        ino: md.ino(),
        hash,
        exec: fsutil::is_exec(md),
        symlink: md.file_type().is_symlink(),
        recorded_ns,
    }
}

fn absolutize(p: &Path) -> Result<PathBuf> {
    if p.is_absolute() {
        return Ok(p.to_path_buf());
    }
    Ok(std::env::current_dir()?.join(p))
}

pub(crate) async fn open(repo: Repo, branch: String, workdir: PathBuf) -> Result<WorkspaceHandle> {
    let workdir = absolutize(&workdir)?;
    // Attach to a live actor for this workdir if there is one.
    // A closed actor is not attached to: a handle somebody still holds keeps its sender alive after `close`, and a
    // new handle onto it would fail every call (an agent that was stopped and started again).
    if let Some(e) = repo.inner.actors.get(&workdir)
        && let Some(tx) = e.tx.upgrade()
        && !tx.is_closed()
    {
        if e.branch != branch {
            return Err(VcsError::Other(format!(
                "{} is already a workspace of branch {}",
                workdir.display(),
                e.branch
            )));
        }
        return Ok(WorkspaceHandle { tx, branch, workdir, restarts: e.restarts.clone() });
    }
    repo.head(&branch)?;
    let (r, b, w) = (repo.clone(), branch.clone(), workdir.clone());
    let state = tokio::task::spawn_blocking(move || ActorState::load_or_create(r, b, w))
        .await
        .map_err(|e| VcsError::Other(format!("workspace open task failed: {e}")))??;
    let (tx, rx) = mpsc::channel(MAILBOX);
    let restarts = Arc::new(AtomicU32::new(0));
    repo.inner.actors.insert(
        workdir.clone(),
        ActorEntry { branch: branch.clone(), tx: tx.downgrade(), restarts: restarts.clone() },
    );
    tokio::spawn(supervise(state, rx, restarts.clone()));
    Ok(WorkspaceHandle { tx, branch, workdir, restarts })
}

async fn supervise(initial: ActorState, mut rx: mpsc::Receiver<Msg>, restarts: Arc<AtomicU32>) {
    let repo = initial.repo.clone();
    let branch = initial.branch.clone();
    let workdir = initial.workdir.clone();
    let mut state = Some(initial);
    while let Some(msg) = rx.recv().await {
        if let Msg::Close(reply) = msg {
            let r = match state.take() {
                Some(s) => tokio::task::spawn_blocking(move || s.persist())
                    .await
                    .unwrap_or_else(|e| Err(VcsError::Other(e.to_string()))),
                None => Ok(()),
            };
            stop_taking(&mut rx);
            let _ = reply.send(r);
            break;
        }
        let mut st = match state.take() {
            Some(s) => s,
            None => {
                let (r, b, w) = (repo.clone(), branch.clone(), workdir.clone());
                match tokio::task::spawn_blocking(move || ActorState::load_or_create(r, b, w)).await {
                    Ok(Ok(s)) => s,
                    Ok(Err(e)) => {
                        tracing::error!("workspace {}: restart failed: {e}", workdir.display());
                        msg.fail(e);
                        continue;
                    }
                    Err(e) => {
                        msg.fail(VcsError::Other(format!("restart failed: {e}")));
                        continue;
                    }
                }
            }
        };
        let handled = tokio::task::spawn_blocking(move || {
            let gone = st.handle(msg);
            (st, gone)
        });
        match handled.await {
            Ok((st, None)) => state = Some(st),
            // There is nothing left to act on.
            Ok((_, Some(reply))) => {
                stop_taking(&mut rx);
                let _ = reply.send(Ok(PutAway::Gone));
                break;
            }
            Err(e) => {
                restarts.fetch_add(1, Ordering::Relaxed);
                tracing::error!("workspace actor for {} crashed: {e}; restarting from disk", workdir.display());
                state = None;
            }
        }
    }
    if let Some(s) = state {
        let _ = tokio::task::spawn_blocking(move || s.persist()).await;
    }
    repo.inner.actors.remove_if(&workdir, |_, e| e.tx.upgrade().is_none());
}

/// From here on [`open`] starts a new actor instead of attaching to this one. Before the answer to whoever ended it: they
/// may open it again at once.
fn stop_taking(rx: &mut mpsc::Receiver<Msg>) {
    rx.close();
    while let Ok(late) = rx.try_recv() {
        late.fail(VcsError::ActorClosed);
    }
}

impl ActorState {
    fn load_or_create(repo: Repo, branch: String, workdir: PathBuf) -> Result<ActorState> {
        let head = repo.head(&branch)?;
        let sp = state_path(&repo, &workdir);
        let saved: Option<StateFile> = std::fs::read(&sp)
            .ok()
            .and_then(|b| rmp_serde::from_slice::<StateFile>(&b).ok())
            .filter(|s| s.branch == branch && s.workdir == workdir);
        let exists = workdir.exists();
        let empty = !exists || std::fs::read_dir(&workdir).map(|mut d| d.next().is_none()).unwrap_or(false);
        let away = saved.as_ref().is_some_and(|s| s.away);
        let laid_out = exists && !away;
        let trash_of = |saved: HashMap<String, (EntryKind, ObjectId, bool)>| -> HashMap<String, FileMeta> {
            saved.into_iter().map(|(k, (kind, hash, exec))| (k, FileMeta::new(kind, hash, exec))).collect()
        };
        let mut st = if let (Some(saved), true) = (&saved, laid_out) {
            let saved = saved.clone();
            let base_tree = repo.tree_of(&saved.base)?;
            ActorState {
                base_files: tree_ops::flatten(&repo.inner.store, &base_tree)?,
                base: saved.base,
                base_tree,
                dirstate: saved.dirstate,
                trash: trash_of(saved.trash),
                moves: saved.moves,
                waiting: saved.waiting,
                abandoned: saved.abandoned,
                repo,
                branch,
                workdir,
                state_path: sp,
            }
        } else {
            let base_tree = repo.tree_of(&head)?;
            let mut st = ActorState {
                base_files: FlatTree::new(),
                base: head,
                base_tree,
                dirstate: HashMap::new(),
                // What was deleted before the working copy went away can still be restored.
                trash: saved.map(|s| trash_of(s.trash)).unwrap_or_default(),
                moves: BTreeMap::new(),
                waiting: None,
                abandoned: None,
                repo,
                branch,
                workdir,
                state_path: sp,
            };
            if empty || away {
                // Written down first: interrupted, it goes on the next time.
                st.persist_as(true)?;
                st.materialize()?;
            } else {
                // Adopt an existing directory: status will hash everything once.
                st.base_files = tree_ops::flatten(&st.repo.inner.store, &base_tree)?;
            }
            st.persist()?;
            st
        };
        st.reconcile()?;
        Ok(st)
    }

    fn persist(&self) -> Result<()> { self.persist_as(false) }

    fn persist_as(&self, away: bool) -> Result<()> {
        let sf = StateFile {
            branch: self.branch.clone(),
            workdir: self.workdir.clone(),
            base: self.base,
            dirstate: self.dirstate.clone(),
            trash: self.trash.iter().map(|(k, m)| (k.clone(), (m.kind, m.hash, m.exec))).collect(),
            moves: self.moves.clone(),
            waiting: self.waiting.clone(),
            abandoned: self.abandoned,
            away,
        };
        let data = rmp_serde::to_vec(&sf).map_err(|e| VcsError::Other(e.to_string()))?;
        fsutil::atomic_write(&self.state_path, &data)
    }

    /// Materialize `base` into the workdir, where nothing is or only a part:
    /// every file is a clone of its entry in the shared fingerprint cache
    /// (`crate::fpcache`), so it shares disk blocks with every other copy.
    /// What is there stays.
    fn materialize(&mut self) -> Result<()> {
        let repo = self.repo.clone();
        let _busy = repo.porcelain_op();
        let wd = self.workdir.clone();
        std::fs::create_dir_all(&wd).at(&wd)?;
        let flat = tree_ops::flatten(&repo.inner.store, &self.base_tree)?;
        // (Below a file where a folder would be, nothing is missing: somebody put it there.)
        let missing = |p: &str| matches!(fsutil::find(&wd, p), Ok(Found::Nothing));
        let files: Vec<(&str, FileMeta)> = flat.iter().filter(|(p, _)| missing(p)).map(|(p, m)| (p.as_str(), *m)).collect();
        repo.place_files(&wd, &files, false)?;
        let now = now_ns();
        self.dirstate.clear();
        for (path, m) in files {
            if let Ok(md) = std::fs::symlink_metadata(wd.join(path)) {
                self.dirstate.insert(path.to_string(), dir_entry(&md, m.hash, now));
            }
        }
        self.base_files = flat;
        Ok(())
    }

    /// If the branch head moved away from our base (someone merged into us,
    /// or a crash happened mid-commit), follow it when that is safe: no file
    /// has both an uncommitted edit and a different change on the branch.
    /// Uncommitted edits of other files stay as they are.
    fn reconcile(&mut self) -> Result<()> {
        if let Some(m) = &self.waiting {
            if self.repo.merge_is_pending(m) {
                return Ok(()); // the base is off the branch until it lands
            }
            // Finished, replaced by another pending merge, or abandoned.
            let head = self.repo.head(&self.branch)?;
            if !self.repo.is_ancestor(&self.base, &head)? {
                if let Some(next) = self.repo.pending_merge_holding(&self.branch, &self.base)? {
                    self.waiting = Some(next); // a finish into a moved branch waits again
                    return self.persist();
                }
                self.waiting = None;
                self.keep_abandoned()?;
                return self.persist();
            }
            self.waiting = None;
            self.persist()?;
        }
        let head = self.repo.head(&self.branch)?;
        if head == self.base {
            return Ok(());
        }
        let working = self.working_files()?;
        let head_tree = self.repo.tree_of(&head)?;
        let head_files = tree_ops::flatten(&self.repo.inner.store, &head_tree)?;
        if tree_ops::same_files(&working, &head_files) {
            self.set_base(head, head_tree, head_files);
            self.persist()?;
        } else if tree_ops::same_files(&working, &self.base_files) || self.carries(&working, &head_files) {
            self.transition(head)?;
            self.persist()?;
        }
        Ok(())
    }

    /// Can the uncommitted edits in `working` stay as they are when the base
    /// becomes `head`?
    fn carries(&self, working: &FlatTree, head: &FlatTree) -> bool {
        let same = |a: Option<&FileMeta>, b: Option<&FileMeta>| match (a, b) {
            (Some(a), Some(b)) => a.same_content(b),
            (None, None) => true,
            _ => false,
        };
        let edited: Vec<&String> = working
            .keys()
            .chain(self.base_files.keys().filter(|p| !working.contains_key(*p)))
            .filter(|p| !same(working.get(*p), self.base_files.get(*p)))
            .collect();
        edited.iter().all(|p| {
            let (w, b, h) = (working.get(*p), self.base_files.get(*p), head.get(*p));
            // The branch has the edit already, or left the file (and the place of a new one) alone.
            same(w, h) || (same(b, h) && (w.is_none() || !tree_ops::blocked(head, p)))
        })
    }

    /// The merge `base` (a commit off the branch) waited on was abandoned:
    /// step back to the commit's parent, so its changes (and edits made while
    /// waiting) are uncommitted edits again. The working copy is not touched;
    /// the next commit merges them with the branch again. The commit stays a
    /// root of the workspace until then (the dirstate still names its files).
    fn keep_abandoned(&mut self) -> Result<()> {
        let repo = self.repo.clone();
        let commit = self.base;
        let parent = repo.load_changeset(&commit)?.parents.first().copied().unwrap_or(ChangesetId::NULL);
        let tree = repo.tree_of(&parent)?;
        let files = tree_ops::flatten(&repo.inner.store, &tree)?;
        tracing::info!(
            "workspace {}: the merge of {} was abandoned; its changes stay as uncommitted edits",
            self.workdir.display(),
            commit.short()
        );
        self.abandoned = Some(commit);
        self.set_base(parent, tree, files);
        Ok(())
    }

    fn set_base(&mut self, base: ChangesetId, tree: ObjectId, files: FlatTree) {
        self.base = base;
        self.base_tree = tree;
        self.base_files = files;
    }

    /// Check out `to` over a working copy that currently matches `self.base_tree`
    /// (only the differing files are touched).
    fn transition(&mut self, to: ChangesetId) -> Result<()> {
        let to_tree = self.repo.tree_of(&to)?;
        self.transition_from(&self.base_tree.clone(), to, to_tree)
    }

    fn transition_from(&mut self, from_tree: &ObjectId, to: ChangesetId, to_tree: ObjectId) -> Result<()> {
        let repo = self.repo.clone();
        let _busy = repo.porcelain_op();
        let store = &repo.inner.store;
        // Only the paths whose contents changed (identical subtrees are
        // skipped by id). Removals first, so a path that turns from a file
        // into a folder (or back) is free when its new files arrive.
        let changes = tree_ops::diff_trees(store, from_tree, &to_tree)?;
        for (path, _, after) in &changes {
            if after.is_none() {
                // A folder where the file was is an uncommitted edit: it stays.
                if let Found::File(_) = fsutil::find(&self.workdir, path)? {
                    fsutil::remove_entry(&self.workdir, path)?;
                }
                self.dirstate.remove(path);
            }
        }
        let placed: Vec<(&str, FileMeta)> =
            changes.iter().filter_map(|(p, _, after)| after.map(|m| (p.as_str(), m))).collect();
        repo.place_files(&self.workdir, &placed, true)?;
        let now = now_ns();
        for (path, m) in &placed {
            if let Ok(md) = std::fs::symlink_metadata(self.workdir.join(path)) {
                self.dirstate.insert(path.to_string(), dir_entry(&md, m.hash, now));
            }
        }
        let files = tree_ops::flatten(store, &to_tree)?;
        self.set_base(to, to_tree, files);
        Ok(())
    }

    /// Snapshot of the working copy as `path → file` (using the dirstate to
    /// avoid re-hashing unchanged files). A file missing from it is gone: one
    /// that is there and cannot be read (permissions, too many open files) is
    /// an error, or the next commit would delete it for everybody.
    fn working_files(&mut self) -> Result<FlatTree> {
        let now = now_ns();
        let mut walked = fsutil::walk_all(&self.workdir)?;
        let seen: HashSet<String> = walked.iter().map(|f| f.rel.clone()).collect();
        // Tracked files that the ignore rules hide are still part of the working copy.
        for path in self.base_files.keys() {
            if !seen.contains(path)
                && let Found::File(md) = fsutil::find(&self.workdir, path)?
                && (md.is_file() || md.file_type().is_symlink())
            {
                walked.push(WalkedFile { rel: path.clone(), abs: self.workdir.join(path), is_symlink: md.file_type().is_symlink() });
            }
        }
        let mut out = FlatTree::new();
        let mut rehash: Vec<(WalkedFile, std::fs::Metadata)> = Vec::new();
        for f in walked {
            let Some(md) = metadata_if_there(&f.abs)? else { continue };
            let kind = if f.is_symlink { EntryKind::Symlink } else { EntryKind::File };
            let exec = !f.is_symlink && fsutil::is_exec(&md);
            if let Some(d) = self.dirstate.get(&f.rel) {
                let mt = fsutil::mtime_ns(&md) as i64;
                if d.size == md.len()
                    && d.mtime_ns == mt
                    && d.ino == md.ino()
                    && d.symlink == f.is_symlink
                    && mt.saturating_add(RACY_NS) < d.recorded_ns
                {
                    out.insert(f.rel.clone(), FileMeta::new(kind, d.hash, exec));
                    continue;
                }
            }
            rehash.push((f, md));
        }
        let hashed: Vec<Option<(String, FileMeta, DirEntry)>> = rehash
            .into_par_iter()
            .map(|(f, md)| {
                let data = match fsutil::read_content(&f.abs, f.is_symlink) {
                    Ok(d) => d,
                    Err(VcsError::Io { source, .. }) if is_gone(&source) => return Ok(None),
                    Err(e) => return Err(e),
                };
                let hash = ObjectId::compute(ObjectKind::Blob, &data);
                let kind = if f.is_symlink { EntryKind::Symlink } else { EntryKind::File };
                let exec = !f.is_symlink && fsutil::is_exec(&md);
                Ok(Some((f.rel, FileMeta::new(kind, hash, exec), dir_entry(&md, hash, now))))
            })
            .collect::<Result<_>>()?;
        for (rel, m, d) in hashed.into_iter().flatten() {
            out.insert(rel.clone(), m);
            self.dirstate.insert(rel, d);
        }
        self.dirstate.retain(|k, _| out.contains_key(k));
        Ok(out)
    }

    fn changes_vs_base(&mut self) -> Result<(FlatTree, Vec<TreeChange>)> {
        let working = self.working_files()?;
        let mut changes = Vec::new();
        for (p, m) in &working {
            match self.base_files.get(p) {
                Some(b) if b.same_content(m) => {}
                b => changes.push((p.clone(), b.copied(), Some(*m))),
            }
        }
        for (p, b) in &self.base_files {
            if !working.contains_key(p) {
                changes.push((p.clone(), Some(*b), None));
            }
        }
        changes.sort_by(|a, b| a.0.cmp(&b.0));
        Ok((working, changes))
    }

    /// `Some`: the working copy was put away. The answer is the supervisor's to give, once it takes no more messages.
    fn handle(&mut self, msg: Msg) -> Option<oneshot::Sender<Result<PutAway>>> {
        match msg {
            Msg::Status(r) => {
                let _ = r.send(self.status(false));
            }
            Msg::Diff(r) => {
                let _ = r.send(self.status(true));
            }
            Msg::Commit { author, message, reply } => {
                let _ = reply.send(self.commit(author, &message));
            }
            Msg::DeleteFile { path, reply } => {
                let _ = reply.send(self.delete_file(&path));
            }
            Msg::MoveFile { from, to, reply } => {
                let _ = reply.send(self.move_file(&from, &to));
            }
            Msg::Restore { path, from, reply } => {
                let _ = reply.send(self.restore(&path, from));
            }
            Msg::SyncFrom { branch, author, reply } => {
                let _ = reply.send(self.sync_from(&branch, author));
            }
            Msg::Head(r) => {
                let _ = r.send(Ok(self.base));
            }
            Msg::PutAway { to, unsaved, reply } => {
                let r = self.put_away(&to, &unsaved);
                if matches!(r, Ok(PutAway::Gone)) {
                    return Some(reply);
                }
                let _ = reply.send(r);
            }
            Msg::Panic(_r) => panic!("injected workspace actor panic"),
            Msg::Close(r) => {
                let _ = r.send(self.persist());
            }
        }
        None
    }

    fn put_away(&mut self, to: &Path, unsaved: &UnsavedIn) -> Result<PutAway> {
        self.reconcile()?;
        if self.waiting.is_some() || !self.repo.is_ancestor(&self.base, &self.repo.head(&self.branch)?)? {
            return Ok(PutAway::NotOnBranch);
        }
        let stays = self.may_go(unsaved)?;
        if stays != PutAway::Gone {
            return Ok(stays);
        }
        // Written down first: a crash after the move finds the folder missing and the reason for it.
        self.persist_as(true)?;
        let home = self.workdir.clone();
        let mut moved = match Moved::to(&home, to) {
            Ok(m) => m,
            Err(e) => {
                self.persist()?;
                return Err(e);
            }
        };
        // Nobody finds it under its name now: what is there is what would go.
        self.workdir = to.to_path_buf();
        let found = self.may_go(unsaved);
        self.workdir = home;
        if matches!(found, Ok(PutAway::Gone)) {
            moved.stays = true;
        } else {
            moved.back()?;
            self.persist()?;
        }
        found
    }

    /// `Gone`: history has everything in the working copy, so it may go.
    fn may_go(&mut self, unsaved: &UnsavedIn) -> Result<PutAway> {
        let (_, changes) = self.changes_vs_base()?;
        if !changes.is_empty() {
            return Ok(PutAway::Uncommitted(changes.into_iter().map(|(path, ..)| path).collect()));
        }
        let files = unsaved(&self.workdir, &|path| self.base_files.contains_key(path));
        Ok(if files.is_empty() { PutAway::Gone } else { PutAway::Unsaved(files) })
    }

    fn status(&mut self, with_diff: bool) -> Result<Vec<FileChange>> {
        self.reconcile()?;
        let (_, changes) = self.changes_vs_base()?;
        if !with_diff {
            return Ok(changes
                .into_iter()
                .map(|(path, b, a)| FileChange {
                    path,
                    kind: match (b, a) {
                        (None, _) => FileChangeKind::Added,
                        (_, None) => FileChangeKind::Removed,
                        _ => FileChangeKind::Modified,
                    },
                    diff: None,
                })
                .collect());
        }
        let store = &self.repo.inner.store;
        let wd = &self.workdir;
        changes
            .into_par_iter()
            .map(|(path, before, after)| {
                let kind = match (&before, &after) {
                    (None, _) => FileChangeKind::Added,
                    (_, None) => FileChangeKind::Removed,
                    _ => FileChangeKind::Modified,
                };
                let old = before.map(|m| store.get_kind(&m.hash, ObjectKind::Blob)).transpose()?;
                let new = match after {
                    Some(m) => Some(fsutil::read_content(&wd.join(&path), m.kind == EntryKind::Symlink)?),
                    None => None,
                };
                let diff = crate::diff::unified_diff(&path, old.as_deref(), new.as_deref());
                Ok(FileChange { path, kind, diff: Some(diff) })
            })
            .collect()
    }

    /// Commit and sync wait while the last commit waits on a merge.
    fn ensure_not_waiting(&self) -> Result<()> {
        match &self.waiting {
            Some(m) => Err(VcsError::MergePending(m.clone())),
            None => Ok(()),
        }
    }

    fn commit(&mut self, author: Author, message: &str) -> Result<Option<ChangesetInfo>> {
        self.reconcile()?;
        self.ensure_not_waiting()?;
        let (_, changes) = self.changes_vs_base()?;
        if changes.is_empty() {
            return Ok(None);
        }
        let repo = self.repo.clone();
        let _busy = repo.porcelain_op();
        let store = &repo.inner.store;
        // Held until the new base is published (CAS, merge, state file).
        let _ticket = store.write_ticket();
        let mut w = store.writer();
        let mut map: BTreeMap<String, Option<FileMeta>> = BTreeMap::new();
        let mut large: Vec<(ObjectId, PathBuf)> = Vec::new();
        for (path, _, after) in &changes {
            match after {
                None => {
                    map.insert(path.clone(), None);
                }
                Some(m) => {
                    let abs = self.workdir.join(path);
                    let data = match fsutil::read_content(&abs, m.kind == EntryKind::Symlink) {
                        Ok(d) => d,
                        Err(e) if e.is_not_found() => {
                            map.insert(path.clone(), None);
                            continue;
                        }
                        Err(e) => return Err(e),
                    };
                    let hash = w.put(ObjectKind::Blob, &data)?;
                    if hash != m.hash {
                        self.dirstate.remove(path);
                    }
                    if m.kind == EntryKind::File && data.len() >= SHARE_COMMITTED {
                        large.push((hash, abs));
                    }
                    map.insert(path.clone(), Some(FileMeta { hash, version: None, ..*m }));
                }
            }
        }
        // File versions: deleted files for rename detection, recorded moves
        // whose source is in the base and whose destination is committed.
        let deleted: Vec<FileMeta> =
            map.iter().filter(|(_, m)| m.is_none()).filter_map(|(p, _)| self.base_files.get(p).copied()).collect();
        let explicit: HashMap<String, FileMeta> = self
            .moves
            .iter()
            .filter(|(to, _)| matches!(map.get(*to), Some(Some(_))))
            .filter_map(|(to, from)| Some((to.clone(), *self.base_files.get(from)?)))
            .collect();
        let header = crate::repo::ChangeHeader::new(vec![self.base], &author, &self.branch, message);
        let mut versions = header.versions(deleted, explicit);
        let tree = tree_ops::apply_changes(store, &mut w, &self.base_tree, &map, Some(&mut versions))?;
        let (id, cs) = repo.write_changeset(&mut w, header, tree, vec![])?;
        if repo.options().fsync {
            w.sync()?;
        }
        drop(w);
        let assigned: HashMap<String, Option<ObjectId>> = versions.assigned.into_iter().collect();
        large.par_iter().for_each(|(fp, file)| repo.fp_cache().adopt(fp, file));
        match repo.inner.refs.cas(&self.branch, self.base, id, "commit", message) {
            Ok(()) => {
                self.adopt_commit(id, tree, map, &assigned);
                self.abandoned = None;
                self.persist()?;
                Ok(Some(cs.info(id)))
            }
            Err(VcsError::Stale { .. }) => {
                // Branch moved underneath us: merge our commit with the new head.
                let out = repo.merge_changeset(
                    &id,
                    &self.branch,
                    author,
                    &format!("merge concurrent changes into {}", self.branch),
                )?;
                if let Some(m) = out.pending {
                    // The merge waits for decisions: keep the commit (and
                    // the working copy's files) and wait (module docs).
                    self.adopt_commit(id, tree, map, &assigned);
                    self.waiting = Some(m);
                    self.abandoned = None;
                    self.persist()?;
                    return Ok(Some(cs.info(id)));
                }
                // Working copy currently equals `tree`; move it to the merge result.
                self.base_tree = tree;
                self.moves.clear(); // recorded in `id`, which the merge contains
                let to_tree = repo.tree_of(&out.head)?;
                self.transition_from(&tree, out.head, to_tree)?;
                self.abandoned = None;
                self.persist()?;
                Ok(Some(repo.changeset(&out.head)?))
            }
            Err(e) => Err(e),
        }
    }

    /// Our commit `id` (tree `tree`, written from `map`) is the new base.
    fn adopt_commit(
        &mut self,
        id: ChangesetId,
        tree: ObjectId,
        map: BTreeMap<String, Option<FileMeta>>,
        assigned: &HashMap<String, Option<ObjectId>>,
    ) {
        for (p, m) in map {
            match m {
                Some(m) => {
                    let version = assigned.get(&p).copied().flatten();
                    self.base_files.insert(p, FileMeta { version, ..m })
                }
                None => self.base_files.remove(&p),
            };
        }
        self.base = id;
        self.base_tree = tree;
        self.moves.clear();
    }

    /// What is at `rel` in the working copy: a file, or all files of a folder.
    fn files_at(&self, rel: &str) -> Result<Vec<(String, PathBuf, bool)>> {
        let abs = self.workdir.join(rel);
        let mut files = Vec::new();
        match fsutil::find(&self.workdir, rel)? {
            Found::File(md) => files.push((rel.to_string(), abs, md.file_type().is_symlink())),
            Found::Folder => collect_files(&abs, rel, &mut files)?,
            Found::Nothing | Found::Below(_) => return Err(VcsError::NotFound(rel.to_string())),
        }
        Ok(files)
    }

    fn delete_file(&mut self, path: &str) -> Result<Vec<String>> {
        let rel = fsutil::normalize_rel_path(path)?;
        let files = self.files_at(&rel)?;
        // Keep the content so the deletion can always be undone.
        let repo = self.repo.clone();
        let _busy = repo.porcelain_op();
        let store = &repo.inner.store;
        // Held until the trash entries are persisted (GC root R3).
        let _ticket = store.write_ticket();
        let mut w = store.writer();
        let mut deleted = Vec::new();
        for (r, a, is_link) in files {
            let md = std::fs::symlink_metadata(&a).at(&a)?;
            let data = fsutil::read_content(&a, is_link)?;
            let hash = w.put(ObjectKind::Blob, &data)?;
            let kind = if is_link { EntryKind::Symlink } else { EntryKind::File };
            self.trash.insert(r.clone(), FileMeta::new(kind, hash, !is_link && fsutil::is_exec(&md)));
            deleted.push(r);
        }
        drop(w);
        fsutil::remove_entry(&self.workdir, &rel)?;
        for r in &deleted {
            self.dirstate.remove(r);
        }
        self.persist()?;
        Ok(deleted)
    }

    fn move_file(&mut self, from: &str, to: &str) -> Result<Vec<String>> {
        let from = fsutil::normalize_rel_path(from)?;
        let to = fsutil::normalize_rel_path(to)?;
        if from == to {
            return Ok(vec![]);
        }
        if to.starts_with(&format!("{from}/")) {
            return Err(VcsError::InvalidPath(format!("cannot move {from} into itself")));
        }
        let (abs_from, abs_to) = (self.workdir.join(&from), self.workdir.join(&to));
        let files = self.files_at(&from)?;
        match fsutil::find(&self.workdir, &to)? {
            Found::Nothing => {}
            Found::Below(file) => return Err(VcsError::Other(format!("{file} is not a folder"))),
            Found::File(_) | Found::Folder => return Err(VcsError::Other(format!("{to} already exists"))),
        }
        if let Some(parent) = abs_to.parent() {
            std::fs::create_dir_all(parent).at(parent)?;
        }
        std::fs::rename(&abs_from, &abs_to).at(&abs_from)?;
        let mut moved = Vec::with_capacity(files.len());
        for (old, _, _) in files {
            let new = format!("{to}{}", &old[from.len()..]);
            // A file moved twice keeps its original source.
            let source = self.moves.remove(&old).unwrap_or(old.clone());
            if source != new {
                self.moves.insert(new.clone(), source);
            }
            // rename(2) keeps inode and mtime: the dirstate entry stays valid.
            if let Some(d) = self.dirstate.remove(&old) {
                self.dirstate.insert(new.clone(), d);
            }
            moved.push(new);
        }
        moved.sort();
        self.persist()?;
        Ok(moved)
    }

    fn restore(&mut self, path: &str, from: Option<ChangesetId>) -> Result<Vec<String>> {
        let rel = fsutil::normalize_rel_path(path)?;
        let repo = self.repo.clone();
        let _busy = repo.porcelain_op();
        let source_tree = match from {
            Some(cs) => self.repo.tree_of(&cs)?,
            None => self.base_tree,
        };
        let store = &self.repo.inner.store;
        let mut items: Vec<(String, FileMeta)> = Vec::new();
        match tree_ops::lookup(store, &source_tree, &rel)? {
            Some(e) if e.kind == EntryKind::Dir => {
                for (p, m) in tree_ops::flatten(store, &e.hash)? {
                    items.push((format!("{rel}/{p}"), m));
                }
            }
            Some(e) => items.push((rel.clone(), FileMeta::of_entry(&e))),
            None => {}
        }
        if items.is_empty() {
            let prefix = format!("{rel}/");
            items = self
                .trash
                .iter()
                .filter(|(p, _)| **p == rel || p.starts_with(&prefix))
                .map(|(p, m)| (p.clone(), *m))
                .collect();
        }
        if items.is_empty() {
            return Err(VcsError::NotFound(rel));
        }
        let files: Vec<(&str, FileMeta)> = items.iter().map(|(p, m)| (p.as_str(), *m)).collect();
        repo.place_files(&self.workdir, &files, true)?;
        let mut restored = Vec::new();
        for (p, _) in items {
            self.trash.remove(&p);
            self.dirstate.remove(&p);
            restored.push(p);
        }
        restored.sort();
        self.persist()?;
        Ok(restored)
    }

    fn sync_from(&mut self, other: &str, author: Author) -> Result<MergeOutcome> {
        self.reconcile()?;
        self.ensure_not_waiting()?;
        let (_, changes) = self.changes_vs_base()?;
        if !changes.is_empty() {
            return Err(VcsError::Dirty);
        }
        let out = self.repo.merge_as(other, &self.branch, author)?;
        if out.head != self.base {
            self.transition(out.head)?;
            self.persist()?;
        }
        Ok(out)
    }
}

fn collect_files(abs: &Path, rel: &str, out: &mut Vec<(String, PathBuf, bool)>) -> Result<()> {
    for e in std::fs::read_dir(abs).at(abs)? {
        let e = e.at(abs)?;
        let ft = e.file_type().at(e.path())?;
        let name = e.file_name().to_string_lossy().into_owned();
        let r = format!("{rel}/{name}");
        if ft.is_dir() {
            collect_files(&e.path(), &r, out)?;
        } else {
            out.push((r, e.path(), ft.is_symlink()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a workspace wrote down before working copies could be put away. The Malachite that came before reads it still,
    /// when the owner goes back to it: without it, it would forget what was deleted and which merge is waited for.
    #[derive(Deserialize)]
    struct Before {
        branch: String,
        _workdir: PathBuf,
        _base: ChangesetId,
        dirstate: HashMap<String, DirEntry>,
        trash: HashMap<String, (EntryKind, ObjectId, bool)>,
        #[serde(default)]
        _moves: BTreeMap<String, String>,
        #[serde(default)]
        _waiting: Option<String>,
        #[serde(default)]
        _abandoned: Option<ChangesetId>,
    }

    #[tokio::test]
    async fn the_version_before_reads_what_a_workspace_wrote_down() {
        let t = tempfile::tempdir().unwrap();
        let (src, wd) = (t.path().join("project"), t.path().join("work/a"));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a"), "a").unwrap();
        let repo = Repo::init_or_open(t.path().join("vcs")).unwrap();
        repo.import_dir(&src, "main", Author::Human, "import").unwrap();
        let ws = repo.workspace("main", &wd).await.unwrap();
        std::fs::write(wd.join("b"), "b").unwrap();
        ws.delete_file("b").await.unwrap();
        ws.close().await.unwrap();
        let written = std::fs::read(state_path(&repo, &absolutize(&wd).unwrap())).unwrap();
        let read: Before = rmp_serde::from_slice(&written).unwrap();
        assert_eq!((read.branch.as_str(), read.dirstate.len(), read.trash.len()), ("main", 1, 1));
    }
}
