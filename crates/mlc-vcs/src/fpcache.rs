//! The shared fingerprint cache (`docs/VCS_FINGERPRINT_PLAN.md` §4, F3).
//!
//! `<root>/<aa>/<fingerprint>` holds the contents of one file version, keyed
//! by its fingerprint (the blob id). An entry is written once, atomically
//! (tmp file + rename), and read-only (0444). Working copies are made of
//! per-file APFS `clonefile(2)` clones of entries, so every copy of the same
//! contents shares disk blocks, in every working copy of every repository
//! that uses this root (the daemon uses one root for the whole data dir:
//! `$MLC_HOME/cache/fp`). Where cloning is not possible the entry is copied,
//! and where even that fails the file is written from the store.
//!
//! **Trust.** Entries are not fsynced. Instead, an entry this process did not
//! write itself is re-hashed the first time this process uses it, and a
//! mismatch (a torn write after a power loss, a stray edit) is replaced.
//!
//! **Release** ([`FpCache::release`], called by a GC sweep). An entry is
//! kept if any of these holds; otherwise it is removed:
//!
//! 1. *Claimed*: a file of a branch head, or of the base of a working copy
//!    that still exists, of any repository using the root. Repositories open in this process are asked
//!    directly, and their claims are written down
//!    (`<root>/claims/<id>.claim`) for later processes. Repositories not open
//!    here are known by the claim they left. A claim whose repository
//!    directory is gone is dropped.
//! 2. *Recently used*: noted by a materialization or transition of this
//!    process since the release before last ([`FpCache::note_used`]).
//! 3. *Young*: the entry file was written at or after `prev_ms` (the previous
//!    GC cycle's seal), or there was no previous cycle.
//!
//! **Races** with working copies being made. A user notes a fingerprint as
//! used *before* it looks the entry up, and the release moves an entry away
//! (rename to a `.del-*` tombstone) *before* it re-checks the used set,
//! under the same lock. So either the release sees the note and puts the
//! entry back, or the user's lookup comes after the move and recreates the
//! entry. A clone that loses the race anyway (the entry moved between the
//! lookup and the clone) retries, and falls back to writing the file from
//! the store. The cache is never needed for correctness, only for speed and
//! shared blocks: a working copy never depends on an entry once its clone
//! exists.

use crate::error::{IoCtx, Result, VcsError};
use crate::fsutil;
use crate::id::{IdBuildHasher, ObjectId, ObjectKind};
use crate::object::EntryKind;
use crate::repo::{Inner, Repo};
use crate::store::ObjectStore;
use crate::tree_ops::{self, FileMeta};
use dashmap::DashSet;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, SystemTime};

/// Claims left by each repository's last sweep.
pub(crate) const CLAIMS_DIR: &str = "claims";
/// Files on their way into a working copy (`<pid>-<n>`): a crash leaves them here, where nobody commits them.
const PLACING_DIR: &str = "placing";
const CLAIM_MAGIC: &[u8; 8] = b"MLCFPC01";
/// Leftover `.tmp-*` / `.del-*` files older than this are removed.
const LEFTOVER_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// A clone whose entry was released under it is retried this many times.
const CLONE_ATTEMPTS: usize = 3;

type IdSet = HashSet<ObjectId, IdBuildHasher>;

/// Tests: called at named points with the fingerprint at hand.
#[cfg(test)]
pub(crate) type TestHook = Arc<dyn Fn(&str, &ObjectId) + Send + Sync>;

/// Handle to a cache root. Cheap to clone. One live instance per root per
/// process (like [`Repo`]), so every repository using a root shares its
/// used-sets and release lock.
#[derive(Clone)]
pub(crate) struct FpCache(Arc<CacheInner>);

struct CacheInner {
    root: PathBuf,
    gens: Mutex<Gens>,
    /// Entries known to hold their fingerprint's contents (written or
    /// re-hashed by this process).
    verified: DashSet<ObjectId, IdBuildHasher>,
    /// Single flight for [`FpCache::release`].
    release: Mutex<()>,
    /// Repositories of this process that use the root (their claims are
    /// computed live).
    users: Mutex<Vec<Weak<Inner>>>,
    #[cfg(test)]
    hook: Mutex<Option<TestHook>>,
}

/// Fingerprints noted as used: since the last release (`cur`) and between
/// the two releases before (`prev`).
#[derive(Default)]
struct Gens {
    cur: IdSet,
    prev: IdSet,
}

/// What [`FpCache::place`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Placed {
    /// A clone of the cache entry (shares its blocks).
    Cloned,
    /// A copy of the cache entry, or the contents written from the store.
    Copied,
    /// A symlink (never cached: its contents are the target).
    Symlink,
}

impl FpCache {
    pub(crate) fn open(root: &Path) -> Result<FpCache> {
        let placing = root.join(PLACING_DIR);
        std::fs::create_dir_all(&placing).at(&placing)?;
        let root = root.canonicalize().at(root)?;
        static OPEN: OnceLock<Mutex<HashMap<PathBuf, Weak<CacheInner>>>> = OnceLock::new();
        let mut open = OPEN.get_or_init(Default::default).lock();
        if let Some(inner) = open.get(&root).and_then(Weak::upgrade) {
            return Ok(FpCache(inner));
        }
        open.retain(|_, w| w.strong_count() > 0);
        let inner = Arc::new(CacheInner {
            root: root.clone(),
            gens: Mutex::new(Gens::default()),
            verified: DashSet::default(),
            release: Mutex::new(()),
            users: Mutex::new(Vec::new()),
            #[cfg(test)]
            hook: Mutex::new(None),
        });
        open.insert(root, Arc::downgrade(&inner));
        Ok(FpCache(inner))
    }

    #[cfg(test)]
    pub(crate) fn root(&self) -> &Path {
        &self.0.root
    }

    /// Register a repository using this root (its claims are computed live
    /// by releases in this process).
    pub(crate) fn register(&self, repo: Weak<Inner>) {
        let mut users = self.0.users.lock();
        users.retain(|w| w.strong_count() > 0);
        users.push(repo);
    }

    #[cfg(test)]
    pub(crate) fn set_hook(&self, hook: Option<TestHook>) {
        *self.0.hook.lock() = hook;
    }

    #[inline]
    fn point(&self, _at: &str, _fp: &ObjectId) {
        #[cfg(test)]
        {
            let hook = self.0.hook.lock().clone();
            if let Some(h) = hook {
                h(_at, _fp);
            }
        }
    }

    fn placing(&self) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        self.0.root.join(PLACING_DIR).join(format!("{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)))
    }

    pub(crate) fn entry_path(&self, fp: &ObjectId) -> PathBuf {
        let hex = fp.to_hex();
        self.0.root.join(&hex[..2]).join(hex)
    }

    /// Note fingerprints as used, **before** looking their entries up (see
    /// the module docs): a release keeps them for this interval and the next.
    pub(crate) fn note_used(&self, fps: impl IntoIterator<Item = ObjectId>) {
        let mut g = self.0.gens.lock();
        g.cur.extend(fps);
    }

    /// The entry of `fp`, written from the store if it is missing (or does
    /// not hold `fp`'s contents). Call [`FpCache::note_used`] first.
    pub(crate) fn ensure(&self, store: &ObjectStore, fp: &ObjectId) -> Result<PathBuf> {
        let path = self.entry_path(fp);
        if let Ok(md) = std::fs::symlink_metadata(&path)
            && md.is_file()
        {
            if self.0.verified.contains(fp) {
                return Ok(path);
            }
            match std::fs::read(&path) {
                Ok(data) if ObjectId::compute(ObjectKind::Blob, &data) == *fp => {
                    self.0.verified.insert(*fp);
                    return Ok(path);
                }
                Ok(_) => {
                    tracing::warn!("working-copy cache entry {} does not match its contents; rewriting it", path.display());
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(VcsError::Io { path, source: e }),
            }
        }
        let data = store.get_kind(fp, ObjectKind::Blob)?;
        if ObjectId::compute(ObjectKind::Blob, &data) != *fp {
            return Err(VcsError::Corrupt(format!("object {fp} does not match its contents")));
        }
        self.write_entry(&path, fp, &data)?;
        self.0.verified.insert(*fp);
        Ok(path)
    }

    fn write_entry(&self, path: &Path, fp: &ObjectId, data: &[u8]) -> Result<()> {
        let dir = path.parent().expect("entry paths have a parent");
        std::fs::create_dir_all(dir).at(dir)?;
        let tmp = tmp_name(dir, fp);
        let written = (|| -> std::io::Result<()> {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(data)?;
            f.set_permissions(std::fs::Permissions::from_mode(0o444))?;
            Ok(())
        })();
        // Replacing an existing entry is harmless: same contents.
        if let Err(e) = written.and_then(|()| std::fs::rename(&tmp, path)) {
            let _ = std::fs::remove_file(&tmp);
            return Err(VcsError::Io { path: path.to_path_buf(), source: e });
        }
        Ok(())
    }

    /// Make a clone of `file` the entry of `fp`, whose contents it had when it was read a moment ago. It may have
    /// changed since, so the entry counts as one this process did not write: [`FpCache::ensure`] checks it before its
    /// first use. Only saves space and time; a failure is no error.
    pub(crate) fn adopt(&self, fp: &ObjectId, file: &Path) {
        let path = self.entry_path(fp);
        // A clone carries the extended attributes along: one that has any of its own is not for everybody.
        if path.exists() || fsutil::has_own_xattrs(file) {
            return;
        }
        self.note_used([*fp]);
        let dir = path.parent().expect("entry paths have a parent");
        let tmp = tmp_name(dir, fp);
        let made = std::fs::create_dir_all(dir).and_then(|()| fsutil::clone_file(file, &tmp)).and_then(|cloned| {
            if cloned {
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o444))?;
                fsutil::touch_now(&tmp).map_err(std::io::Error::other)?;
                self.0.verified.remove(fp);
                // Never over an entry somebody wrote meanwhile: that one may already count as checked.
                std::fs::hard_link(&tmp, &path)?;
            }
            Ok(())
        });
        if let Err(e) = made
            && e.kind() != std::io::ErrorKind::AlreadyExists
        {
            tracing::debug!("share {}: {e}", file.display());
        }
        let _ = std::fs::remove_file(&tmp);
    }

    /// Put file `m` at `dst`: a clone of its cache entry (see the module
    /// docs for the fallbacks). With `replace`, whatever is at `dst` is
    /// replaced atomically (the clone is renamed over it) and the file gets
    /// the current time as mtime, so tools comparing mtimes (build systems)
    /// see it as changed. Without, `dst` must not exist (its parent must) and
    /// the file keeps the entry's mtime. Call [`FpCache::note_used`] first.
    pub(crate) fn place(&self, store: &ObjectStore, m: &FileMeta, dst: &Path, replace: bool) -> Result<Placed> {
        if m.kind == EntryKind::Symlink {
            let data = store.get_kind(&m.hash, ObjectKind::Blob)?;
            fsutil::write_entry(dst, &data, false, true)?;
            return Ok(Placed::Symlink);
        }
        let mode = if m.exec { 0o755 } else { 0o644 };
        if replace {
            fsutil::clear_for_file(dst)?;
        }
        for attempt in 0..CLONE_ATTEMPTS {
            // An entry this process verified is cloned without a lookup; if
            // it went away meanwhile the clone fails and the next attempt
            // looks it up (and writes it again).
            let src = if attempt == 0 && self.0.verified.contains(&m.hash) {
                self.entry_path(&m.hash)
            } else {
                self.ensure(store, &m.hash)?
            };
            self.point("place:ensured", &m.hash);
            let tmp = self.placing();
            match fsutil::clone_file(&src, &tmp) {
                Ok(true) => {
                    self.point("place:cloned", &m.hash);
                    match finish_file(&tmp, dst, mode, replace) {
                        Ok(()) => return Ok(Placed::Cloned),
                        Err(e) if other_volume(&e) => break,
                        Err(e) => return Err(e),
                    }
                }
                Ok(false) => break, // cloning unsupported here: copy
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && !src.exists() => {
                    // Released between the lookup and the clone: again.
                    tracing::debug!("working-copy cache entry {} went away; retrying", src.display());
                    continue;
                }
                Err(e) => {
                    tracing::debug!("clone {} -> {} failed: {e}; copying", src.display(), tmp.display());
                    let _ = std::fs::remove_file(&tmp);
                    break;
                }
            }
        }
        // Copy the entry (std's copy clones or copies), else write from the store. Into another volume nothing can be
        // moved: there the copy is made beside its place.
        for tmp in [self.placing(), tmp_sibling(dst)] {
            let copied = self.ensure(store, &m.hash).and_then(|src| std::fs::copy(&src, &tmp).map(|_| ()).at(&src));
            match copied.and_then(|()| finish_file(&tmp, dst, mode, replace)) {
                Ok(()) => return Ok(Placed::Copied),
                Err(e) if other_volume(&e) => {}
                Err(e) => {
                    tracing::debug!("copy of {} failed: {e}; writing it", m.hash);
                    let _ = std::fs::remove_file(&tmp);
                    break;
                }
            }
        }
        let data = store.get_kind(&m.hash, ObjectKind::Blob)?;
        fsutil::write_entry(dst, &data, m.exec, false)?;
        Ok(Placed::Copied)
    }

    /// Release unneeded entries (module docs). `prev_ms`: the previous GC
    /// cycle's seal time (`None`: no previous cycle, keep every entry, but
    /// still write this repository's claim and drop leftovers). Returns the
    /// bytes released (dry run: that would be). Entries shared with working
    /// copies free their blocks only once no clone uses them any more.
    ///
    /// Never fails a GC cycle: problems are logged and the release skipped.
    pub(crate) fn release(&self, repo: &Repo, prev_ms: Option<u64>, now: SystemTime, dry_run: bool) -> u64 {
        let Some(_flight) = self.0.release.try_lock() else {
            tracing::debug!("working-copy cache release already running; skipped");
            return 0;
        };
        match self.release_locked(repo, prev_ms, now, dry_run) {
            Ok(freed) => freed,
            Err(e) => {
                tracing::warn!("gc: working-copy cache release skipped: {e}");
                0
            }
        }
    }

    fn release_locked(&self, repo: &Repo, prev_ms: Option<u64>, now: SystemTime, dry_run: bool) -> Result<u64> {
        // An empty cache (no working copy made yet) has nothing to release
        // and nothing to claim.
        let has_entries = std::fs::read_dir(&self.0.root)
            .at(&self.0.root)?
            .filter_map(|e| e.ok())
            .any(|e| is_shard(&e.file_name().to_string_lossy()));
        if !has_entries {
            return Ok(0);
        }
        // 1. Claims: live ones for every repository of this process (this
        //    one included), files for the others.
        let me = claim_name(repo.dir());
        let mut claimed = IdSet::default();
        let mut live_names = HashSet::new();
        let users: Vec<Repo> =
            self.0.users.lock().iter().filter_map(Weak::upgrade).map(|inner| Repo { inner }).collect();
        for user in &users {
            let fps = claim_of(user)?;
            // Written for every live user: it speaks for the repository
            // after this process ends, until that repository sweeps itself.
            if !dry_run {
                write_claim(&self.0.root, user.dir(), &fps)?;
            }
            live_names.insert(claim_name(user.dir()));
            claimed.extend(fps);
        }
        if !live_names.contains(&me) {
            // Not registered (cannot happen for a repository opened through
            // `Repo::open_with`); claim it anyway.
            let fps = claim_of(repo)?;
            if !dry_run {
                write_claim(&self.0.root, repo.dir(), &fps)?;
            }
            live_names.insert(me);
            claimed.extend(fps);
        }
        let claims_dir = self.0.root.join(CLAIMS_DIR);
        if let Ok(rd) = std::fs::read_dir(&claims_dir) {
            for e in rd.filter_map(|e| e.ok()) {
                let name = e.file_name().to_string_lossy().into_owned();
                let path = e.path();
                if name.starts_with('.') {
                    if !dry_run && is_older(&path, now, LEFTOVER_TTL) {
                        let _ = std::fs::remove_file(&path);
                    }
                    continue;
                }
                if !name.ends_with(".claim") || live_names.contains(&name) {
                    continue;
                }
                let bytes = std::fs::read(&path).at(&path)?;
                let Some((dir, fps)) = parse_claim(&bytes) else {
                    // Unknown or torn: keep everything this time; the owner
                    // rewrites it at its next sweep.
                    if !dry_run {
                        let _ = std::fs::remove_file(&path);
                    }
                    return Err(VcsError::Corrupt(format!("unreadable claim {}", path.display())));
                };
                if !dir.exists() {
                    if !dry_run {
                        let _ = std::fs::remove_file(&path);
                    }
                    continue;
                }
                claimed.extend(fps);
            }
        }
        // 2. Generations: what was used since the last release moves to
        //    `prev`; entries used in either interval are kept.
        let taken = if dry_run { None } else { Some(std::mem::take(&mut self.0.gens.lock().cur)) };
        let recent: IdSet = {
            let g = self.0.gens.lock();
            let mut r = g.prev.clone();
            r.extend(g.cur.iter().copied());
            if let Some(t) = &taken {
                r.extend(t.iter().copied());
            }
            r
        };
        // 3. What another run of this process left on its way.
        let mut freed = 0u64;
        let mine = format!("{}-", std::process::id());
        for e in std::fs::read_dir(self.0.root.join(PLACING_DIR)).into_iter().flatten().flatten() {
            let Ok(md) = e.metadata() else { continue };
            if !e.file_name().to_string_lossy().starts_with(&mine) && (dry_run || std::fs::remove_file(e.path()).is_ok()) {
                freed += md.len();
            }
        }
        // 4. Walk the entries.
        let rd = std::fs::read_dir(&self.0.root).at(&self.0.root)?;
        for shard in rd.filter_map(|e| e.ok()) {
            if !is_shard(&shard.file_name().to_string_lossy()) {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(shard.path()) else { continue };
            for e in entries.filter_map(|e| e.ok()) {
                let name = e.file_name().to_string_lossy().into_owned();
                let path = e.path();
                let Ok(md) = std::fs::symlink_metadata(&path) else { continue };
                if name.starts_with(".tmp-") || name.starts_with(".del-") {
                    if is_older(&path, now, LEFTOVER_TTL) && (dry_run || std::fs::remove_file(&path).is_ok()) {
                        freed += md.len();
                    }
                    continue;
                }
                let Some(fp) = ObjectId::from_hex(&name) else { continue };
                if claimed.contains(&fp) || recent.contains(&fp) {
                    continue;
                }
                let modified = md.modified().map(ms).unwrap_or(u64::MAX);
                if prev_ms.is_none_or(|p| modified >= p) {
                    continue;
                }
                if dry_run {
                    freed += md.len();
                    continue;
                }
                if self.let_go(&path, &fp) {
                    freed += md.len();
                }
            }
        }
        if let Some(t) = taken {
            self.0.gens.lock().prev = t;
        }
        Ok(freed)
    }

    /// Remove the entry of `fp` unless somebody notes it as used meanwhile (module docs).
    fn let_go(&self, path: &Path, fp: &ObjectId) -> bool {
        static N: AtomicU64 = AtomicU64::new(0);
        let tomb = path.with_file_name(format!(".del-{}-{}-{}", fp.to_hex(), std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        if std::fs::rename(path, &tomb).is_err() {
            return false;
        }
        self.point("release:moved", fp);
        // Re-check under the lock users note under.
        if self.0.gens.lock().cur.contains(fp) {
            if path.exists() || std::fs::rename(&tomb, path).is_err() {
                let _ = std::fs::remove_file(&tomb);
            }
            return false;
        }
        self.0.verified.remove(fp);
        match std::fs::remove_file(&tomb) {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!("gc: cannot remove {}: {e}", tomb.display());
                false
            }
        }
    }

    /// Remove these entries (files of the cache's root) even though a branch still has their contents: they are written
    /// again when a working copy needs them. One that was used since the last release stays. Returns the removed ones.
    pub(crate) fn drop_entries(&self, files: &[PathBuf]) -> Vec<PathBuf> {
        let _flight = self.0.release.lock();
        let gone = files.iter().filter(|f| {
            let Some(fp) = f.file_name().and_then(|n| ObjectId::from_hex(&n.to_string_lossy())) else { return false };
            let path = self.entry_path(&fp);
            path.file_name() == f.file_name() && !self.0.gens.lock().cur.contains(&fp) && self.let_go(&path, &fp)
        });
        gone.cloned().collect()
    }
}

/// `<root>/<aa>`: a directory of entries.
fn is_shard(name: &str) -> bool {
    name.len() == 2 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A name for an entry that is being written.
fn tmp_name(dir: &Path, fp: &ObjectId) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    dir.join(format!(".tmp-{}-{}-{}", &fp.to_hex()[..16], std::process::id(), N.fetch_add(1, Ordering::Relaxed)))
}

/// `dst` with a hidden temporary name in the same directory.
fn tmp_sibling(dst: &Path) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let name = dst.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    dst.with_file_name(format!(".{name}.mlc-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)))
}

/// Was a file not moved because its place is on another volume?
fn other_volume(e: &VcsError) -> bool {
    matches!(e, VcsError::Io { source, .. } if source.kind() == std::io::ErrorKind::CrossesDevices)
}

/// Give a placed file its mode (and, when it replaces something, the
/// current mtime) and move it into place. It is gone when that fails.
fn finish_file(tmp: &Path, dst: &Path, mode: u32, replace: bool) -> Result<()> {
    let done = (|| -> Result<()> {
        std::fs::set_permissions(tmp, std::fs::Permissions::from_mode(mode)).at(tmp)?;
        if replace {
            fsutil::touch_now(tmp)?;
        }
        std::fs::rename(tmp, dst).at(dst)
    })();
    if done.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    done
}

fn ms(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn is_older(p: &Path, now: SystemTime, ttl: Duration) -> bool {
    std::fs::symlink_metadata(p)
        .and_then(|m| m.modified())
        .is_ok_and(|m| ms(m) + ttl.as_millis() as u64 <= ms(now))
}

/// The fingerprints `repo` wants kept: the files of every branch head and of
/// the base of every workspace whose working copy exists. Identical subtrees
/// are read once.
pub(crate) fn claim_of(repo: &Repo) -> Result<IdSet> {
    let store = repo.store();
    let mut roots: Vec<mlc_protocol::ChangesetId> = repo.branches().into_iter().map(|b| b.head).collect();
    roots.extend(crate::workspace::live_bases(repo));
    let mut trees: IdSet = IdSet::default();
    let mut fps = IdSet::default();
    let mut stack = Vec::new();
    for cs in roots {
        if cs == mlc_protocol::ChangesetId::NULL {
            continue;
        }
        let tree = match repo.tree_of(&cs) {
            Ok(t) => t,
            // A workspace state file naming a change that is gone (its
            // workspace re-materializes); nothing to keep for it.
            Err(e) if e.is_not_found() => continue,
            Err(e) => return Err(e),
        };
        stack.push(tree);
        while let Some(t) = stack.pop() {
            if t.is_null() || !trees.insert(t) {
                continue;
            }
            for e in tree_ops::read_tree(store, &t)?.entries {
                match e.kind {
                    EntryKind::Dir => stack.push(e.hash),
                    EntryKind::File => {
                        fps.insert(e.hash);
                    }
                    EntryKind::Symlink => {}
                }
            }
        }
    }
    Ok(fps)
}

fn claim_name(repo_dir: &Path) -> String {
    let h = blake3::hash(repo_dir.as_os_str().as_encoded_bytes());
    format!("{}.claim", &h.to_hex()[..20])
}

/// `MLCFPC01`, u32 dir length, dir bytes, u64 count, count × 32-byte
/// fingerprints, BLAKE3 of everything before.
fn write_claim(root: &Path, repo_dir: &Path, fps: &IdSet) -> Result<()> {
    let dir = repo_dir.as_os_str().as_encoded_bytes();
    let mut buf = Vec::with_capacity(8 + 4 + dir.len() + 8 + fps.len() * 32 + 32);
    buf.extend_from_slice(CLAIM_MAGIC);
    buf.extend_from_slice(&(dir.len() as u32).to_le_bytes());
    buf.extend_from_slice(dir);
    buf.extend_from_slice(&(fps.len() as u64).to_le_bytes());
    for fp in fps {
        buf.extend_from_slice(&fp.0);
    }
    let sum = blake3::hash(&buf);
    buf.extend_from_slice(sum.as_bytes());
    fsutil::atomic_write(&root.join(CLAIMS_DIR).join(claim_name(repo_dir)), &buf)
}

fn parse_claim(b: &[u8]) -> Option<(PathBuf, Vec<ObjectId>)> {
    if b.len() < 8 + 4 + 8 + 32 || &b[..8] != CLAIM_MAGIC {
        return None;
    }
    let (body, sum) = b.split_at(b.len() - 32);
    if blake3::hash(body).as_bytes() != sum {
        return None;
    }
    let dlen = u32::from_le_bytes(body[8..12].try_into().ok()?) as usize;
    let dir = body.get(12..12 + dlen)?;
    let rest = &body[12 + dlen..];
    let count = u64::from_le_bytes(rest.get(..8)?.try_into().ok()?) as usize;
    let ids = &rest[8..];
    if ids.len() != count.checked_mul(32)? {
        return None;
    }
    let fps = ids.as_chunks::<32>().0.iter().map(|c| ObjectId(*c)).collect();
    use std::os::unix::ffi::OsStrExt;
    Some((PathBuf::from(std::ffi::OsStr::from_bytes(dir)), fps))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::repo::RepoOptions;
    use mlc_protocol::Author;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    /// A repository whose files no head or workspace claims (the branch is
    /// deleted), so a release with `prev_ms = MAX` may take any entry that
    /// was not used in the last two intervals.
    type Fixture = (tempfile::TempDir, Repo, Vec<(String, FileMeta)>, HashMap<String, Vec<u8>>);

    fn unclaimed(n: usize) -> Fixture {
        let t = tempfile::tempdir().unwrap();
        let opts = RepoOptions { fsync: false, fp_cache: Some(t.path().join("cache")), ..Default::default() };
        let repo = Repo::open_with(t.path().join("vcs"), opts).unwrap();
        repo.create_empty_branch("main", None).unwrap();
        let files: Vec<(String, Option<Vec<u8>>)> = (0..n)
            .map(|i| (format!("d{}/f{i}", i % 7), Some(format!("contents of file {i}\n").repeat(1 + i % 50).into_bytes())))
            .collect();
        let head = repo.commit_files("main", &files, Author::Human, "seed").unwrap().id;
        let flat: Vec<(String, FileMeta)> = repo.flat_tree(&head).unwrap().into_iter().collect();
        repo.delete_branch("main").unwrap();
        let want = files.into_iter().map(|(p, c)| (p, c.unwrap())).collect();
        (t, repo, flat, want)
    }

    fn place_all(repo: &Repo, dir: &Path, flat: &[(String, FileMeta)]) {
        let files: Vec<(&str, FileMeta)> = flat.iter().map(|(p, m)| (p.as_str(), *m)).collect();
        repo.place_files(dir, &files, false).unwrap();
    }

    fn check(dir: &Path, want: &HashMap<String, Vec<u8>>) {
        for (p, c) in want {
            assert_eq!(&std::fs::read(dir.join(p)).unwrap(), c, "{p}");
            assert_eq!(std::fs::metadata(dir.join(p)).unwrap().permissions().mode() & 0o777, 0o644, "{p}");
        }
    }

    fn release_all(repo: &Repo) -> u64 {
        repo.fp_cache().release(repo, Some(u64::MAX), SystemTime::now(), false)
    }

    #[test]
    fn unused_entries_go_after_two_quiet_intervals() {
        let (t, repo, flat, want) = unclaimed(3);
        place_all(&repo, &t.path().join("w"), &flat);
        let cache = repo.fp_cache().clone();
        let e = cache.entry_path(&flat[0].1.hash);
        assert_eq!(release_all(&repo), 0, "used in this interval");
        assert_eq!(release_all(&repo), 0, "used in the interval before");
        assert!(release_all(&repo) > 0);
        assert!(!e.exists());
        check(&t.path().join("w"), &want);
    }

    /// The release moves an entry away while a working copy that needs it is
    /// being made: the working copy recreates it (its clone found it gone)
    /// and the release, seeing the note, keeps it.
    #[test]
    fn a_release_keeps_an_entry_noted_while_it_moved() {
        let (t, repo, flat, want) = unclaimed(1);
        place_all(&repo, &t.path().join("w0"), &flat);
        release_all(&repo);
        release_all(&repo);
        let cache = repo.fp_cache().clone();
        let (r2, f2, w1) = (repo.clone(), flat.clone(), t.path().join("w1"));
        let fired = Arc::new(AtomicBool::new(false));
        let f = fired.clone();
        cache.set_hook(Some(Arc::new(move |at, _| {
            if at == "release:moved" && !f.swap(true, Ordering::SeqCst) {
                place_all(&r2, &w1, &f2);
            }
        })));
        assert_eq!(release_all(&repo), 0);
        cache.set_hook(None);
        assert!(fired.load(Ordering::SeqCst));
        assert!(cache.entry_path(&flat[0].1.hash).exists(), "put back or rewritten, never lost");
        check(&t.path().join("w1"), &want);
        let shard = cache.entry_path(&flat[0].1.hash).parent().unwrap().to_path_buf();
        assert_eq!(std::fs::read_dir(shard).unwrap().count(), 1, "no tombstone left");
    }

    /// The entry goes away between the lookup and the clone (a release in
    /// another repository, a person deleting the cache): the clone retries.
    #[test]
    fn a_clone_whose_entry_went_away_retries() {
        let (t, repo, flat, want) = unclaimed(1);
        let cache = repo.fp_cache().clone();
        let removed = Arc::new(AtomicUsize::new(0));
        let (r, c2) = (removed.clone(), cache.clone());
        cache.set_hook(Some(Arc::new(move |at, fp| {
            if at == "place:ensured" && r.fetch_add(1, Ordering::SeqCst) == 0 {
                std::fs::remove_file(c2.entry_path(fp)).unwrap();
            }
        })));
        place_all(&repo, &t.path().join("w"), &flat);
        cache.set_hook(None);
        assert_eq!(removed.load(Ordering::SeqCst), if cfg!(target_os = "macos") { 2 } else { 1 });
        check(&t.path().join("w"), &want);
        assert!(cache.entry_path(&flat[0].1.hash).exists());
    }

    /// Whoever dies while files are placed leaves nothing in the working copy that is not a whole file of it.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_working_copy_never_has_a_file_on_its_way() {
        for replace in [false, true] {
            let (t, repo, flat, want) = unclaimed(9);
            let (cache, w) = (repo.fp_cache().clone(), t.path().join("w"));
            if replace {
                place_all(&repo, &w, &flat);
            }
            let (found, dir) = (Arc::new(Mutex::new(Vec::new())), w.clone());
            let f = found.clone();
            cache.set_hook(Some(Arc::new(move |at, _| {
                if at != "place:cloned" {
                    return;
                }
                for d in std::fs::read_dir(&dir).unwrap().flatten() {
                    for e in std::fs::read_dir(d.path()).unwrap().flatten() {
                        let name = format!("{}/{}", d.file_name().to_string_lossy(), e.file_name().to_string_lossy());
                        // (Moved into its place since the folder was read: that is no half file.)
                        let mode = std::fs::symlink_metadata(e.path()).map_or(0o644, |m| m.permissions().mode() & 0o777);
                        f.lock().push((name, mode));
                    }
                }
            })));
            let files: Vec<(&str, FileMeta)> = flat.iter().map(|(p, m)| (p.as_str(), *m)).collect();
            repo.place_files(&w, &files, replace).unwrap();
            cache.set_hook(None);
            let odd: Vec<_> = found.lock().iter().filter(|(n, mode)| !want.contains_key(n) || *mode != 0o644).cloned().collect();
            assert_eq!(odd, [], "replace: {replace}");
            check(&w, &want);
            // What a run that died left is taken away by the next release.
            let left = t.path().join("cache").join(PLACING_DIR);
            assert_eq!(std::fs::read_dir(&left).unwrap().count(), 0);
            std::fs::write(left.join("1-1"), "half").unwrap();
            release_all(&repo);
            assert_eq!(std::fs::read_dir(&left).unwrap().count(), 0);
        }
    }

    /// An entry that can be neither cloned nor copied: the file is written
    /// from the store.
    #[test]
    fn an_unreadable_entry_falls_back_to_the_store() {
        let (t, repo, flat, want) = unclaimed(2);
        place_all(&repo, &t.path().join("w0"), &flat);
        for (_, m) in &flat {
            let e = repo.fp_cache().entry_path(&m.hash);
            std::fs::set_permissions(&e, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        place_all(&repo, &t.path().join("w1"), &flat);
        check(&t.path().join("w1"), &want);
    }

    /// Working copies made over and over while releases loop and entries
    /// vanish at random: every file of every working copy is right.
    #[test]
    fn releases_racing_materializations_lose_nothing() {
        let (t, repo, flat, want) = unclaimed(150);
        let stop = Arc::new(AtomicBool::new(false));
        let freed = Arc::new(AtomicU64::new(0));
        let vanished = Arc::new(AtomicUsize::new(0));
        std::thread::scope(|s| {
            let (r, st, fr) = (repo.clone(), stop.clone(), freed.clone());
            s.spawn(move || {
                while !st.load(Ordering::Relaxed) {
                    fr.fetch_add(release_all(&r), Ordering::Relaxed);
                }
            });
            let (r, st, v, fl) = (repo.clone(), stop.clone(), vanished.clone(), flat.clone());
            s.spawn(move || {
                let mut i = 0usize;
                while !st.load(Ordering::Relaxed) {
                    i = i.wrapping_mul(31).wrapping_add(7);
                    let e = r.fp_cache().entry_path(&fl[i % fl.len()].1.hash);
                    if std::fs::remove_file(e).is_ok() {
                        v.fetch_add(1, Ordering::Relaxed);
                    }
                    std::thread::sleep(Duration::from_micros(200));
                }
            });
            let workers: Vec<_> = (0..4)
                .map(|k| {
                    let (r, fl, w, root) = (repo.clone(), flat.clone(), want.clone(), t.path().to_path_buf());
                    s.spawn(move || {
                        for n in 0..12 {
                            let dir = root.join(format!("w{k}-{n}"));
                            // Sometimes only part of the tree, so entries go quiet.
                            let part: Vec<(String, FileMeta)> =
                                fl.iter().filter(|(p, _)| n % 3 != 1 || p.starts_with("d1/")).cloned().collect();
                            place_all(&r, &dir, &part);
                            let w: HashMap<String, Vec<u8>> =
                                w.iter().filter(|(p, _)| part.iter().any(|(q, _)| q == *p)).map(|(p, c)| (p.clone(), c.clone())).collect();
                            check(&dir, &w);
                            std::fs::remove_dir_all(&dir).unwrap();
                        }
                    })
                })
                .collect();
            // Stop the helpers before reporting a failed worker (a scope
            // waits for every thread, so a panic here must not leave them
            // looping).
            let results: Vec<_> = workers.into_iter().map(|w| w.join()).collect();
            stop.store(true, Ordering::Relaxed);
            for r in results {
                if let Err(p) = r {
                    std::panic::resume_unwind(p);
                }
            }
        });
        assert!(freed.load(Ordering::Relaxed) > 0, "releases took entries while working copies were made");
        assert!(vanished.load(Ordering::Relaxed) > 0);
        // No tombstones or partial entries left behind.
        for shard in std::fs::read_dir(repo.fp_cache().root()).unwrap().filter_map(|e| e.ok()) {
            if shard.file_name().len() == 2 {
                for e in std::fs::read_dir(shard.path()).unwrap().filter_map(|e| e.ok()) {
                    assert!(!e.file_name().to_string_lossy().starts_with('.'), "{:?}", e.path());
                }
            }
        }
    }

    #[test]
    fn claims_round_trip_and_reject_damage() {
        let t = tempfile::tempdir().unwrap();
        let fps: IdSet = (0u8..5).map(|i| ObjectId([i; 32])).collect();
        write_claim(t.path(), Path::new("/some/repo"), &fps).unwrap();
        let path = t.path().join(CLAIMS_DIR).join(claim_name(Path::new("/some/repo")));
        let bytes = std::fs::read(&path).unwrap();
        let (dir, got) = parse_claim(&bytes).unwrap();
        assert_eq!(dir, Path::new("/some/repo"));
        assert_eq!(got.into_iter().collect::<IdSet>(), fps);
        let mut bad = bytes.clone();
        bad[20] ^= 1;
        assert!(parse_claim(&bad).is_none());
        assert!(parse_claim(&bytes[..bytes.len() - 1]).is_none());
    }
}
