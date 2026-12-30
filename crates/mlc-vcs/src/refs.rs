//! Branch heads (`refs.json`, replaced atomically) and the append-only op log.
//!
//! The op log is the source of truth: every head move is appended (and
//! fsync'ed) before the in-memory head changes; `refs.json` is a checkpoint
//! that records how much of the op log it covers. On open we load `refs.json`
//! and replay the op log tail. Head moves are compare-and-swap **per branch**:
//! each branch has its own lock, so different branches never block each other.
//!
//! Retention ([`Refs::compact`], VCS GC plan §2.6): the log is rewritten so its
//! first line is a `snapshot` record holding, for every branch, its state just
//! before the branch's first retained entry, followed by the retained entries
//! (raw, `seq` preserved). Each branch keeps a contiguous *suffix* of its own
//! entries, so `snapshot + retained` replays to exactly the same heads. Every
//! rewrite bumps the log `epoch` (stored in the snapshot and in `refs.json`);
//! an epoch mismatch means `refs.json` describes another file, and open
//! replays from offset 0.

use crate::error::{IoCtx, Result, VcsError};
use crate::gc::barrier::GcHooks;
use crate::remote::RefUpdate;
use dashmap::DashMap;
use mlc_protocol::{AgentId, BranchInfo, ChangesetId};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// One record of the op log.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpLogEntry {
    pub seq: u64,
    /// `create`, `commit`, `merge`, `import`, `undo`, `reset`, `delete`, or
    /// `snapshot` (the compaction boundary; `new` is the branch head there).
    pub op: String,
    pub branch: String,
    pub old: ChangesetId,
    pub new: ChangesetId,
    pub time_ms: u64,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<AgentId>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct BranchState {
    head: ChangesetId,
    #[serde(default)]
    owner: Option<AgentId>,
}

#[derive(Serialize, Deserialize, Default)]
struct RefsFile {
    /// Whose log it is: a deleted repository may write its `refs.json` a moment
    /// after a new one took its place. 0 in files from before this was noted.
    #[serde(default)]
    oplog_inode: u64,
    oplog_offset: u64,
    oplog_seq: u64,
    /// Which op log file `oplog_offset` refers to (bumped by every compaction).
    #[serde(default)]
    oplog_epoch: u64,
    branches: BTreeMap<String, BranchState>,
}

/// `op` of the compaction boundary record.
pub(crate) const OP_SNAPSHOT: &str = "snapshot";
/// Compaction writes here, then renames over `oplog`. Stale copies are removed on open.
const COMPACT_TMP: &str = "oplog.compact.tmp";

/// The first line of a compacted op log. It carries every [`OpLogEntry`]
/// field (so older readers skip it as an unknown op) plus the branch map.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct SnapshotRecord {
    seq: u64,
    op: String,
    branch: String,
    old: ChangesetId,
    new: ChangesetId,
    time_ms: u64,
    description: String,
    epoch: u64,
    branches: BTreeMap<String, BranchState>,
}

enum Line {
    /// One move, or a list of several that count together: a push moves all of its
    /// branches or none. In one line, so that a crash cannot leave a part of it.
    Step(Vec<OpLogEntry>),
    Snapshot(SnapshotRecord),
}

fn parse_line(line: &[u8]) -> Option<Line> {
    if line.first() == Some(&b'[') {
        return serde_json::from_slice(line).ok().map(Line::Step);
    }
    let e = serde_json::from_slice::<OpLogEntry>(line).ok()?;
    if e.op == OP_SNAPSHOT {
        serde_json::from_slice::<SnapshotRecord>(line).ok().map(Line::Snapshot)
    } else {
        Some(Line::Step(vec![e]))
    }
}

/// Non-empty lines of `data` with their byte range (newline excluded).
fn lines(data: &[u8]) -> impl Iterator<Item = (std::ops::Range<usize>, &[u8])> {
    let mut pos = 0;
    data.split(|&b| b == b'\n').filter_map(move |l| {
        let start = pos;
        pos += l.len() + 1;
        (!l.is_empty()).then_some((start..start + l.len(), l))
    })
}

/// Epoch of a log: from its leading snapshot record, 0 for a never-compacted log.
fn log_epoch(data: &[u8]) -> u64 {
    match lines(data).next().and_then(|(_, l)| parse_line(l)) {
        Some(Line::Snapshot(s)) => s.epoch,
        _ => 0,
    }
}

struct OplogWriter {
    file: File,
    /// Handle used to fsync outside the lock. Swapped together with `file`
    /// when compaction replaces the log.
    sync: Arc<File>,
    len: u64,
    seq: u64,
    epoch: u64,
}

type Slot = Arc<Mutex<Option<BranchState>>>;

pub(crate) struct Refs {
    refs_path: PathBuf,
    oplog_path: PathBuf,
    branches: DashMap<String, Slot>,
    oplog: Mutex<OplogWriter>,
    /// Serializes compactions (and root enumeration against them).
    compact_lock: Mutex<()>,
    persisted_gen: Mutex<u64>,
    generation: AtomicU64,
    fsync: bool,
    /// GC write barrier: published heads are logged while a cycle runs.
    gc: Option<Arc<GcHooks>>,
}

pub(crate) fn validate_branch_name(name: &str) -> Result<()> {
    let bad = name.len() > 200
        // Browsers drop a `.` from an address, however it is escaped.
        || name.split('/').any(|part| matches!(part, "" | "."))
        || name.contains("..")
        // Would shadow the changeset with that id in every lookup.
        || ChangesetId::from_hex(name).is_some()
        || name.chars().any(|c| c.is_control() || c.is_whitespace() || "~^:?*[\\".contains(c));
    if bad { Err(VcsError::InvalidBranchName(name.to_string())) } else { Ok(()) }
}

impl Refs {
    #[cfg(test)]
    pub(crate) fn open(dir: &Path, fsync: bool) -> Result<Refs> {
        Self::open_with(dir, fsync, None)
    }

    pub(crate) fn open_with(dir: &Path, fsync: bool, gc: Option<Arc<GcHooks>>) -> Result<Refs> {
        let refs_path = dir.join("refs.json");
        let oplog_path = dir.join("oplog");
        // A compaction that crashed before its rename: the old log is intact.
        let _ = std::fs::remove_file(dir.join(COMPACT_TMP));
        let rf: RefsFile = std::fs::read(&refs_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let mut data = match std::fs::read(&oplog_path) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(VcsError::Io { path: oplog_path, source: e }),
        };
        // Drop a torn last line (crash mid-append).
        let good_len = data.iter().rposition(|&b| b == b'\n').map(|i| i + 1).unwrap_or(0);
        if good_len < data.len() {
            data.truncate(good_len);
            let f = OpenOptions::new().write(true).open(&oplog_path).at(&oplog_path)?;
            f.set_len(good_len as u64).at(&oplog_path)?;
        }
        let epoch = log_epoch(&data);
        let inode = std::fs::metadata(&oplog_path).map(|md| md.ino()).unwrap_or(0);
        // `refs.json` only covers a prefix of *this* file if the epochs match
        // (a compaction that crashed before `persist` leaves the old epoch) and
        // it was not written for another file.
        let covers = rf.oplog_epoch == epoch && (rf.oplog_inode == 0 || rf.oplog_inode == inode);
        let (mut branches, start, mut seq) = if (rf.oplog_offset as usize) <= data.len() && covers {
            (rf.branches, rf.oplog_offset as usize, rf.oplog_seq)
        } else {
            (BTreeMap::new(), 0, rf.oplog_seq)
        };
        for (_, line) in lines(&data[start..]) {
            match parse_line(line) {
                Some(Line::Step(step)) => {
                    for e in step {
                        apply(&mut branches, &e);
                        seq = seq.max(e.seq + 1);
                    }
                }
                Some(Line::Snapshot(s)) => {
                    branches = s.branches;
                    seq = seq.max(s.seq + 1);
                }
                None => tracing::warn!("skipping unreadable op log line"),
            }
        }
        let file = OpenOptions::new().create(true).append(true).open(&oplog_path).at(&oplog_path)?;
        if fsync {
            // A process that was killed may have left moves that are not on disk
            // yet. Before anybody sees them they have to be.
            crate::fsutil::fsync(&file).at(&oplog_path)?;
        }
        let sync = Arc::new(file.try_clone().at(&oplog_path)?);
        let refs = Refs {
            refs_path,
            oplog_path,
            branches: branches.into_iter().map(|(k, v)| (k, Arc::new(Mutex::new(Some(v))))).collect(),
            oplog: Mutex::new(OplogWriter { file, sync, len: data.len() as u64, seq, epoch }),
            compact_lock: Mutex::new(()),
            persisted_gen: Mutex::new(0),
            generation: AtomicU64::new(0),
            fsync,
            gc,
        };
        refs.save();
        Ok(refs)
    }

    /// Is this still the log at its path? Not if the project was deleted while
    /// somebody was reading it: there may be a new one at the same place.
    pub(crate) fn is_current(&self) -> bool {
        let file = |md: std::io::Result<std::fs::Metadata>| md.map(|md| (md.dev(), md.ino())).ok();
        let opened = file(self.oplog.lock().file.metadata());
        opened.is_some() && opened == file(std::fs::metadata(&self.oplog_path))
    }

    fn slot(&self, name: &str) -> Slot {
        if let Some(s) = self.branches.get(name) {
            return s.clone();
        }
        self.branches.entry(name.to_string()).or_insert_with(|| Arc::new(Mutex::new(None))).clone()
    }

    pub(crate) fn head(&self, name: &str) -> Option<ChangesetId> {
        let slot = self.branches.get(name)?.clone();
        let g = slot.lock();
        g.as_ref().map(|b| b.head)
    }

    pub(crate) fn info(&self, name: &str) -> Option<BranchInfo> {
        let slot = self.branches.get(name)?.clone();
        let g = slot.lock();
        g.as_ref().map(|b| BranchInfo { name: name.to_string(), head: b.head, owner: b.owner })
    }

    pub(crate) fn list(&self) -> Vec<BranchInfo> {
        let slots: Vec<(String, Slot)> = self.branches.iter().map(|e| (e.key().clone(), e.value().clone())).collect();
        let mut out: Vec<BranchInfo> = slots
            .into_iter()
            .filter_map(|(name, s)| {
                let g = s.lock();
                g.as_ref().map(|b| BranchInfo { name, head: b.head, owner: b.owner })
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Record a step ([`Line::Step`]).
    fn append(&self, mut step: Vec<OpLogEntry>) -> Result<()> {
        let sync = {
            let mut w = self.oplog.lock();
            for (e, seq) in step.iter_mut().zip(w.seq..) {
                e.seq = seq;
            }
            let line = if let [e] = &step[..] { serde_json::to_vec(e) } else { serde_json::to_vec(&step) };
            let mut line = line.map_err(|err| VcsError::Other(err.to_string()))?;
            line.push(b'\n');
            if let Err(e) = w.file.write_all(&line) {
                // Disk full: take half a line back, or the next entry is glued to it.
                let _ = w.file.set_len(w.len);
                return Err(e).at(&self.oplog_path);
            }
            w.seq += step.len() as u64;
            w.len += line.len() as u64;
            self.fsync.then(|| w.sync.clone())
        };
        // If a compaction swapped the file meanwhile, it copied this line into
        // the new log and fsynced it before the rename; syncing the old inode
        // is then redundant but harmless.
        if let Some(sync) = sync {
            crate::fsutil::fsync(&sync).at(&self.oplog_path)?;
        }
        Ok(())
    }

    /// Barrier (plan §2.3): a head published during a GC cycle is a root of
    /// that cycle even though its roots were already collected. Logged before
    /// the head becomes visible; a failed append only over-retains.
    fn log_head(&self, head: ChangesetId) {
        if let Some(gc) = &self.gc {
            gc.log_root(head.into());
        }
    }

    /// Create a branch. Fails if it exists.
    pub(crate) fn create(&self, name: &str, head: ChangesetId, owner: Option<AgentId>, desc: &str) -> Result<BranchInfo> {
        validate_branch_name(name)?;
        let slot = self.slot(name);
        {
            let mut g = slot.lock();
            if g.is_some() {
                return Err(VcsError::BranchExists(name.to_string()));
            }
            self.log_head(head);
            self.append(vec![OpLogEntry { owner, ..entry("create", name, ChangesetId::NULL, head, desc) }])?;
            *g = Some(BranchState { head, owner });
        }
        self.save();
        Ok(BranchInfo { name: name.to_string(), head, owner })
    }

    /// Compare-and-swap a branch head.
    pub(crate) fn cas(&self, name: &str, expected: ChangesetId, new: ChangesetId, op: &str, desc: &str) -> Result<()> {
        let slot = self.branches.get(name).map(|s| s.clone()).ok_or_else(|| VcsError::NoSuchBranch(name.to_string()))?;
        {
            let mut g = slot.lock();
            let b = g.as_mut().ok_or_else(|| VcsError::NoSuchBranch(name.to_string()))?;
            if b.head != expected {
                return Err(VcsError::Stale { branch: name.to_string(), expected: expected.short(), found: b.head.short() });
            }
            if expected == new {
                return Ok(());
            }
            self.log_head(new);
            self.append(vec![entry(op, name, expected, new, desc)])?;
            b.head = new;
        }
        self.save();
        Ok(())
    }

    /// Make all of these moves or none ([`crate::Repo::push`]). Each branch has to
    /// be where its update expects it.
    pub(crate) fn update(&self, updates: &[RefUpdate]) -> Result<()> {
        // Locked in the order of their names, so no two updates wait for each other.
        let by_name: BTreeMap<&str, &RefUpdate> = updates.iter().map(|u| (u.branch.as_str(), u)).collect();
        if by_name.len() < updates.len() {
            return Err(VcsError::Invalid("the same branch twice".into()));
        }
        by_name.keys().try_for_each(|name| validate_branch_name(name))?;
        // It would leave a slot behind for every name that somebody makes up.
        if let Some(u) = updates.iter().find(|u| u.old == u.new && u.new == ChangesetId::NULL) {
            return Err(VcsError::NoSuchBranch(u.branch.clone()));
        }
        let slots: Vec<Slot> = by_name.keys().map(|name| self.slot(name)).collect();
        let mut branches: Vec<_> = by_name.values().zip(slots.iter().map(|s| s.lock())).collect();
        for (u, b) in &branches {
            u.check(b.as_ref().map(|b| b.head))?;
        }
        branches.retain(|(u, _)| u.new != u.old);
        if branches.is_empty() {
            return Ok(());
        }
        let mut step = Vec::with_capacity(branches.len());
        for (u, b) in &branches {
            if u.new != ChangesetId::NULL {
                self.log_head(u.new);
            }
            let op = if u.new == ChangesetId::NULL { "delete" } else if b.is_none() { "create" } else { "push" };
            // A deletion keeps the owner, as in `delete`.
            let owner = b.as_ref().and_then(|b| b.owner).filter(|_| op == "delete");
            step.push(OpLogEntry { owner, ..entry(op, &u.branch, u.old, u.new, "push") });
        }
        self.append(step)?;
        for (u, b) in &mut branches {
            let owner = b.as_ref().and_then(|b| b.owner);
            **b = (u.new != ChangesetId::NULL).then_some(BranchState { head: u.new, owner });
        }
        drop(branches);
        self.save();
        Ok(())
    }

    /// Delete a branch (recorded in the op log; its changesets stay in the store
    /// until op-log retention expires).
    pub(crate) fn delete(&self, name: &str) -> Result<ChangesetId> {
        let slot = self.branches.get(name).map(|s| s.clone()).ok_or_else(|| VcsError::NoSuchBranch(name.to_string()))?;
        let old = {
            let mut g = slot.lock();
            let b = g.as_ref().ok_or_else(|| VcsError::NoSuchBranch(name.to_string()))?;
            let old = b.head;
            // The owner is kept so `Repo::recover_branch` can restore it (replay ignores it).
            self.append(vec![OpLogEntry { owner: b.owner, ..entry("delete", name, old, ChangesetId::NULL, "delete branch") }])?;
            *g = None;
            old
        };
        self.save();
        Ok(old)
    }

    /// [`Refs::persist`] after a move that is recorded already: if this fails,
    /// only the next open is slower.
    fn save(&self) {
        if let Err(e) = self.persist() {
            tracing::warn!("saving the branch heads failed: {e}");
        }
    }

    /// Write `refs.json` (coalescing concurrent requests).
    pub(crate) fn persist(&self) -> Result<()> {
        let my_gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let mut done = self.persisted_gen.lock();
        if *done >= my_gen {
            return Ok(());
        }
        let cur_gen = self.generation.load(Ordering::SeqCst);
        let (off, seq, epoch, inode) = {
            let w = self.oplog.lock();
            (w.len, w.seq, w.epoch, w.file.metadata().at(&self.oplog_path)?.ino())
        };
        let slots: Vec<(String, Slot)> = self.branches.iter().map(|e| (e.key().clone(), e.value().clone())).collect();
        let mut rf = RefsFile { oplog_inode: inode, oplog_offset: off, oplog_seq: seq, oplog_epoch: epoch, branches: BTreeMap::new() };
        for (name, s) in slots {
            if let Some(b) = s.lock().as_ref() {
                rf.branches.insert(name, b.clone());
            }
        }
        let data = serde_json::to_vec_pretty(&rf).map_err(|e| VcsError::Other(e.to_string()))?;
        // Not if it was deleted: there may be a new repository in its place.
        if self.is_current() {
            crate::fsutil::atomic_write(&self.refs_path, &data)?;
        }
        *done = cur_gen;
        Ok(())
    }

    /// Op log entries, newest first, optionally filtered by branch. `limit == 0` = all.
    pub(crate) fn entries(&self, branch: Option<&str>, limit: usize) -> Result<Vec<OpLogEntry>> {
        self.read_entries(branch, limit, false)
    }

    /// Every entry, newest first, with each snapshot record shown once per
    /// branch it covers (as [`Refs::entries`] shows it filtered by that
    /// branch): one read of the log gives what every per-branch listing would.
    pub(crate) fn entries_per_branch(&self) -> Result<Vec<OpLogEntry>> {
        self.read_entries(None, 0, true)
    }

    fn read_entries(&self, branch: Option<&str>, limit: usize, expand: bool) -> Result<Vec<OpLogEntry>> {
        let data = match std::fs::read(&self.oplog_path) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(VcsError::Io { path: self.oplog_path.clone(), source: e }),
        };
        let mut out: Vec<OpLogEntry> = Vec::new();
        for line in data.split(|&b| b == b'\n').rev() {
            if limit != 0 && out.len() >= limit {
                break;
            }
            match parse_line(line) {
                Some(Line::Step(step)) => out.extend(step.into_iter().rev().filter(|e| branch.is_none_or(|b| b == e.branch))),
                Some(Line::Snapshot(s)) => {
                    let e = OpLogEntry { seq: s.seq, time_ms: s.time_ms, ..entry(&s.op, &s.branch, s.old, s.new, &s.description) };
                    if branch.is_none() && !expand {
                        out.push(e);
                        continue;
                    }
                    // Shown per branch it covers (an undo boundary).
                    let covered = s.branches.into_iter().filter(|(b, _)| branch.is_none_or(|name| name == b));
                    out.extend(covered.map(|(b, st)| OpLogEntry { branch: b, new: st.head, owner: st.owner, ..e.clone() }));
                }
                None => {}
            }
        }
        if limit != 0 {
            out.truncate(limit);
        }
        Ok(out)
    }

    /// Every changeset the op log references: `old`/`new` of each retained
    /// entry and the heads in the snapshot record (GC roots, plan §2.2 R2).
    /// NULL is skipped; the result is sorted and deduplicated.
    pub(crate) fn referenced_ids(&self) -> Result<Vec<ChangesetId>> {
        let _c = self.compact_lock.lock();
        let data = match std::fs::read(&self.oplog_path) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(VcsError::Io { path: self.oplog_path.clone(), source: e }),
        };
        let mut out = Vec::new();
        for (_, line) in lines(&data) {
            match parse_line(line) {
                Some(Line::Step(step)) => out.extend(step.iter().flat_map(|e| [e.old, e.new])),
                Some(Line::Snapshot(s)) => out.extend(s.branches.values().map(|b| b.head)),
                None => {}
            }
        }
        out.retain(|id| *id != ChangesetId::NULL);
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    /// Op-log retention: drop entries older than `cutoff_ms` that are not among
    /// the last `keep_per_branch` entries of their branch, replacing them with a
    /// leading `snapshot` record. Returns the number of entries dropped (0 means
    /// the log was not rewritten). The per-branch floor applies only to live
    /// branches: a deleted branch keeps its history only until it is older than
    /// the cutoff, after which its changesets become collectible.
    ///
    /// The expensive part (parse, replay, select) runs on the stable prefix
    /// without blocking head moves. Under the op-log mutex we only copy the
    /// tail appended meanwhile (all of it is retained), fsync the new file,
    /// rename it over the old one and swap the append handle. A crash before
    /// the rename leaves the old log intact (the tmp file is removed on open);
    /// a crash after it but before `persist` leaves `refs.json` with the old
    /// epoch, so open replays the new log from offset 0.
    pub(crate) fn compact(&self, cutoff_ms: u64, keep_per_branch: usize) -> Result<usize> {
        self.compact_impl(cutoff_ms, keep_per_branch, false)
    }

    pub(crate) fn compact_impl(&self, cutoff_ms: u64, keep_per_branch: usize, crash_before_rename: bool) -> Result<usize> {
        let _c = self.compact_lock.lock();
        let (prefix_len, epoch) = {
            let w = self.oplog.lock();
            (w.len as usize, w.epoch)
        };
        let mut data = std::fs::read(&self.oplog_path).at(&self.oplog_path)?;
        if data.len() < prefix_len {
            return Err(VcsError::Other(format!("op log shorter than expected ({} < {prefix_len})", data.len())));
        }
        data.truncate(prefix_len);

        // Parse the prefix.
        let mut snapshot: Option<SnapshotRecord> = None;
        let mut entries: Vec<(OpLogEntry, std::ops::Range<usize>)> = Vec::new();
        let mut unreadable = 0usize;
        for (range, line) in lines(&data) {
            match parse_line(line) {
                Some(Line::Step(step)) => entries.extend(step.into_iter().map(|e| (e, range.clone()))),
                // Only a leading snapshot is meaningful; open treats any snapshot
                // as "replace state", so do the same here.
                Some(Line::Snapshot(s)) => {
                    if !entries.is_empty() {
                        tracing::warn!("op log: snapshot record after entries");
                    }
                    snapshot = Some(s);
                }
                None => unreadable += 1,
            }
        }

        // Per branch, retain a contiguous suffix of its own entries: from the
        // first young entry, or the last `keep_per_branch`, whichever is longer.
        let mut by_branch: HashMap<&str, Vec<usize>> = HashMap::new();
        for (i, (e, _)) in entries.iter().enumerate() {
            by_branch.entry(e.branch.as_str()).or_default().push(i);
        }
        let mut retained = vec![false; entries.len()];
        for idx in by_branch.values() {
            let first_young = idx.iter().position(|&i| entries[i].0.time_ms >= cutoff_ms).unwrap_or(idx.len());
            let deleted = idx.last().is_some_and(|&i| entries[i].0.op == "delete");
            let keep = if deleted { 0 } else { keep_per_branch };
            let start = first_young.min(idx.len().saturating_sub(keep));
            for &i in &idx[start..] {
                retained[i] = true;
            }
        }
        let dropped = retained.iter().filter(|r| !**r).count();
        if dropped == 0 {
            return Ok(0);
        }

        // Replay to find each branch's state just before its first retained entry.
        let mut state = snapshot.as_ref().map(|s| s.branches.clone()).unwrap_or_default();
        let mut pre: HashMap<&str, Option<BranchState>> = HashMap::new();
        let mut snap_seq = snapshot.as_ref().map(|s| s.seq).unwrap_or(0);
        for (i, (e, _)) in entries.iter().enumerate() {
            if retained[i] {
                pre.entry(e.branch.as_str()).or_insert_with(|| state.get(&e.branch).cloned());
            } else {
                snap_seq = snap_seq.max(e.seq);
            }
            apply(&mut state, e);
        }
        let mut snap_branches: BTreeMap<String, BranchState> = BTreeMap::new();
        for (name, st) in &pre {
            if let Some(st) = st {
                snap_branches.insert(name.to_string(), st.clone());
            }
        }
        for (name, st) in state {
            // Branches with no retained entries keep their final state.
            if !pre.contains_key(name.as_str()) {
                snap_branches.insert(name, st);
            }
        }
        let new_epoch = epoch + 1;
        let rec = SnapshotRecord {
            seq: snap_seq,
            op: OP_SNAPSHOT.to_string(),
            branch: String::new(),
            old: ChangesetId::NULL,
            new: ChangesetId::NULL,
            time_ms: mlc_protocol::now_ms(),
            description: format!("op log compacted: {dropped} entries dropped, {} branches", snap_branches.len()),
            epoch: new_epoch,
            branches: snap_branches,
        };
        let mut out = serde_json::to_vec(&rec).map_err(|e| VcsError::Other(e.to_string()))?;
        out.push(b'\n');
        for (i, (e, range)) in entries.iter().enumerate() {
            if !retained[i] {
                continue;
            }
            if data[range.start] == b'[' {
                // Others of its step may be dropped: from now on it stands for itself.
                serde_json::to_writer(&mut out, e).map_err(|e| VcsError::Other(e.to_string()))?;
            } else {
                out.extend_from_slice(&data[range.clone()]);
            }
            out.push(b'\n');
        }
        drop(data);
        if unreadable > 0 {
            tracing::warn!("op log compaction dropped {unreadable} unreadable lines");
        }

        let dir = self.oplog_path.parent().unwrap_or(Path::new("."));
        let tmp = dir.join(COMPACT_TMP);
        let mut w = self.oplog.lock();
        let res = (|| -> Result<(File, Arc<File>, u64)> {
            // Tail appended since we read the prefix: entirely retained.
            let mut f = File::open(&self.oplog_path).at(&self.oplog_path)?;
            f.seek(SeekFrom::Start(prefix_len as u64)).at(&self.oplog_path)?;
            let tail_len = w.len as usize - prefix_len;
            let at = out.len();
            out.resize(at + tail_len, 0);
            f.read_exact(&mut out[at..]).at(&self.oplog_path)?;
            drop(f);
            let _ = std::fs::remove_file(&tmp);
            let mut nf = OpenOptions::new().create_new(true).append(true).open(&tmp).at(&tmp)?;
            nf.write_all(&out).at(&tmp)?;
            crate::fsutil::fsync(&nf).at(&tmp)?;
            let sync = Arc::new(nf.try_clone().at(&tmp)?);
            Ok((nf, sync, out.len() as u64))
        })();
        let (nf, sync, new_len) = match res {
            Ok(v) => v,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        };
        if crash_before_rename {
            // Test hook: behave like a crash between fsync and rename.
            return Ok(0);
        }
        if let Err(e) = std::fs::rename(&tmp, &self.oplog_path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(VcsError::Io { path: self.oplog_path.clone(), source: e });
        }
        // From here on the new file is the log: swap handles before anything fallible.
        w.file = nf;
        w.sync = sync;
        w.len = new_len;
        w.epoch = new_epoch;
        drop(w);
        if let Err(e) = File::open(dir).and_then(|d| crate::fsutil::fsync(&d)) {
            tracing::warn!("op log compaction: directory fsync failed: {e}");
        }
        self.persist()?;
        Ok(dropped)
    }
}

fn entry(op: &str, branch: &str, old: ChangesetId, new: ChangesetId, desc: &str) -> OpLogEntry {
    OpLogEntry {
        seq: 0,
        op: op.to_string(),
        branch: branch.to_string(),
        old,
        new,
        time_ms: mlc_protocol::now_ms(),
        description: desc.to_string(),
        owner: None,
    }
}

fn apply(branches: &mut BTreeMap<String, BranchState>, e: &OpLogEntry) {
    if e.op == OP_SNAPSHOT {
        // A per-branch snapshot view (see `entries`) is never replayed; ignore.
        return;
    }
    if e.op == "delete" {
        branches.remove(&e.branch);
        return;
    }
    let owner = if e.op == "create" { e.owner } else { branches.get(&e.branch).and_then(|b| b.owner) };
    branches.insert(e.branch.clone(), BranchState { head: e.new, owner });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cas_and_replay() {
        let d = tempfile::tempdir().unwrap();
        let a = ChangesetId([1; 32]);
        let b = ChangesetId([2; 32]);
        {
            let r = Refs::open(d.path(), false).unwrap();
            r.create("main", a, None, "init").unwrap();
            assert!(matches!(r.create("main", a, None, ""), Err(VcsError::BranchExists(_))));
            assert!(matches!(r.cas("main", b, a, "commit", ""), Err(VcsError::Stale { .. })));
            r.cas("main", a, b, "commit", "c1").unwrap();
            r.create("x", b, Some(AgentId::new()), "").unwrap();
            r.delete("x").unwrap();
        }
        // Simulate a stale refs.json: replay must restore heads from the op log.
        std::fs::remove_file(d.path().join("refs.json")).unwrap();
        let r = Refs::open(d.path(), false).unwrap();
        assert_eq!(r.head("main"), Some(b));
        assert_eq!(r.head("x"), None);
        let ents = r.entries(Some("main"), 0).unwrap();
        assert_eq!(ents.len(), 2);
        assert_eq!(ents[0].op, "commit");
    }

    fn heads(r: &Refs) -> Vec<(String, ChangesetId, Option<AgentId>)> {
        r.list().into_iter().map(|b| (b.name, b.head, b.owner)).collect()
    }

    #[test]
    fn compact_replays_to_same_heads() {
        let d = tempfile::tempdir().unwrap();
        let id = |n: u8| ChangesetId([n; 32]);
        let owner = AgentId::new();
        let before = {
            let r = Refs::open(d.path(), false).unwrap();
            r.create("main", id(1), None, "").unwrap();
            r.create("agent", id(1), Some(owner), "").unwrap();
            for n in 2..20u8 {
                r.cas("main", id(n - 1), id(n), "commit", "").unwrap();
                r.cas("agent", id(n - 1), id(n), "commit", "").unwrap();
            }
            r.create("gone", id(7), None, "").unwrap();
            r.delete("gone").unwrap();
            // Everything is "old": keep only the last 3 per branch.
            let dropped = r.compact(u64::MAX, 3).unwrap();
            // Deleted "gone" has no floor: both its entries go.
            assert_eq!(dropped, 2 + 2 * 18 + 2 - 3 * 2);
            // Compacting again with the same policy is a no-op.
            assert_eq!(r.compact(u64::MAX, 3).unwrap(), 0);
            r.cas("main", id(19), id(42), "commit", "after").unwrap();
            heads(&r)
        };
        assert_eq!(before[0], ("agent".to_string(), id(19), Some(owner)));
        // Stale refs.json: full replay of the compacted log.
        std::fs::remove_file(d.path().join("refs.json")).unwrap();
        let r = Refs::open(d.path(), false).unwrap();
        assert_eq!(heads(&r), before);
        // The snapshot is a per-branch boundary in filtered listings.
        let ents = r.entries(Some("agent"), 0).unwrap();
        assert_eq!(ents.len(), 4);
        assert_eq!(ents[3].op, OP_SNAPSHOT);
        assert_eq!(ents[3].new, id(16));
        assert_eq!(ents[3].owner, Some(owner));
        assert_eq!(ents[2].old, id(16));
        assert!(r.entries(Some("gone"), 0).unwrap().iter().all(|e| e.op != OP_SNAPSHOT));
        // Seqs stay unique and the counter never goes backwards.
        let all = r.entries(None, 0).unwrap();
        let mut seqs: Vec<u64> = all.iter().map(|e| e.seq).collect();
        seqs.sort_unstable();
        seqs.dedup();
        assert_eq!(seqs.len(), all.len());
        // One unfiltered read gives every per-branch listing.
        let per = r.entries_per_branch().unwrap();
        for b in ["main", "agent", "gone"] {
            let mine: Vec<OpLogEntry> = per.iter().filter(|e| e.branch == b).cloned().collect();
            assert_eq!(mine, r.entries(Some(b), 0).unwrap(), "{b}");
        }
        r.create("new", id(1), None, "").unwrap();
        let top = r.entries(None, 1).unwrap();
        assert_eq!(top[0].seq, 2 + 2 * 18 + 2 + 1); // 0-based: 40 entries, then "after"
    }

    #[test]
    fn crash_before_rename_keeps_old_log() {
        let d = tempfile::tempdir().unwrap();
        let id = |n: u8| ChangesetId([n; 32]);
        let log_before;
        {
            let r = Refs::open(d.path(), false).unwrap();
            r.create("main", id(1), None, "").unwrap();
            for n in 2..10u8 {
                r.cas("main", id(n - 1), id(n), "commit", "").unwrap();
            }
            log_before = std::fs::read(d.path().join("oplog")).unwrap();
            assert_eq!(r.compact_impl(u64::MAX, 1, true).unwrap(), 0);
            assert!(d.path().join(COMPACT_TMP).exists());
            assert_eq!(std::fs::read(d.path().join("oplog")).unwrap(), log_before);
            // The live instance keeps appending to the old (still current) log.
            r.cas("main", id(9), id(10), "commit", "").unwrap();
        }
        std::fs::remove_file(d.path().join("refs.json")).unwrap();
        let r = Refs::open(d.path(), false).unwrap();
        assert!(!d.path().join(COMPACT_TMP).exists());
        assert_eq!(r.head("main"), Some(id(10)));
        assert_eq!(r.entries(Some("main"), 0).unwrap().len(), 10);
    }

    #[test]
    fn crash_after_rename_before_persist() {
        let d = tempfile::tempdir().unwrap();
        let id = |n: u8| ChangesetId([n; 32]);
        let old_refs;
        {
            let r = Refs::open(d.path(), false).unwrap();
            r.create("main", id(1), None, "").unwrap();
            r.create("side", id(1), None, "").unwrap();
            for n in 2..40u8 {
                r.cas("main", id(n - 1), id(n), "commit", "").unwrap();
            }
            old_refs = std::fs::read(d.path().join("refs.json")).unwrap();
            assert!(r.compact(u64::MAX, 2).unwrap() > 0);
            // Grow the new log past the old refs.json offset so a stale offset
            // would land inside the new file.
            for n in 2..120u8 {
                r.cas("side", id(n - 1), id(n), "commit", "padding padding padding").unwrap();
            }
        }
        // refs.json from before the compaction (old epoch, offset into the old file).
        std::fs::write(d.path().join("refs.json"), &old_refs).unwrap();
        let r = Refs::open(d.path(), false).unwrap();
        assert_eq!(r.head("main"), Some(id(39)));
        assert_eq!(r.head("side"), Some(id(119)));
    }

    #[test]
    fn a_branch_name_fits_an_address_and_is_no_id() {
        let id = ChangesetId([0xab; 32]).to_hex();
        let good = ["agent/foo-1a2b", "Main", "a%2Fb", "100%", "a#b&c=d+e", "<b>", "-f", "é", ".hidden", "a.", &id[1..], &"b".repeat(200)];
        let bad = [
            "", "/", "/a", "a/", "a//b", ".", "a/./b", "..", "a/../b", "a b", "a\nb", "a\0", "a\u{1b}[m", "a?b", "a\\b", "a:b",
            &id, &id.to_uppercase(), &ChangesetId::NULL.to_hex(), &"b".repeat(201),
        ];
        assert_eq!(good.iter().find(|n| validate_branch_name(n).is_err()), None);
        assert_eq!(bad.iter().find(|n| validate_branch_name(n).is_ok()), None);
    }

    #[test]
    fn several_branches_move_together_or_not_at_all() {
        let d = tempfile::tempdir().unwrap();
        let (none, a, b) = (ChangesetId::NULL, ChangesetId([1; 32]), ChangesetId([2; 32]));
        let up = |branch: &str, old, new| RefUpdate { branch: branch.into(), old, new, force: false };
        let r = Refs::open(d.path(), true).unwrap();
        r.update(&[up("x", none, a), up("main", none, a)]).unwrap();
        // One stale update, one bad name, one branch twice: nothing moves.
        assert!(matches!(r.update(&[up("main", a, b), up("x", b, a)]), Err(VcsError::Stale { .. })));
        assert!(matches!(r.update(&[up("main", a, b), up("no no", none, a)]), Err(VcsError::InvalidBranchName(_))));
        assert!(matches!(r.update(&[up("main", a, b), up("main", a, b)]), Err(VcsError::Invalid(_))));
        assert!(matches!(r.update(&[up("main", a, b), up("y", none, none)]), Err(VcsError::NoSuchBranch(_))));
        assert_eq!((r.head("main"), r.head("x"), r.branches.len()), (Some(a), Some(a), 2));
        let log_len = || std::fs::metadata(d.path().join("oplog")).unwrap().len() as usize;
        let before = log_len();
        r.update(&[up("main", a, a)]).unwrap();
        assert_eq!(log_len(), before, "nothing moved");
        r.update(&[up("main", a, b), up("x", a, none), up("y", none, b)]).unwrap();
        let after = log_len();
        r.create("later", a, None, "").unwrap();
        assert_eq!(["main", "x", "y"].map(|name| r.head(name)), [Some(b), None, Some(b)]);
        let ops = |branch, limit| r.entries(branch, limit).unwrap().into_iter().map(|e| (e.seq, e.branch)).collect::<Vec<_>>();
        assert_eq!(ops(None, 3), [(5, "later".into()), (4, "y".into()), (3, "x".into())]);
        assert_eq!(ops(Some("main"), 0), [(2, "main".into()), (0, "main".into())]);
        drop(r);

        // Whatever a crash did to that step, all of it is gone or none of it.
        let log = std::fs::read(d.path().join("oplog")).unwrap();
        assert_eq!((log[before], log[after]), (b'[', b'{'), "a list only for several branches");
        for at in before..after {
            let mut holed = log.clone();
            holed[before..at].fill(0);
            // The end is missing, or the start did not reach the disk and the rest did.
            for (damaged, whole, later) in [(&log[..at], false, None), (&holed[..], at == before, Some(a))] {
                let c = tempfile::tempdir().unwrap();
                std::fs::write(c.path().join("oplog"), damaged).unwrap();
                let r = Refs::open(c.path(), false).unwrap();
                let heads = ["main", "x", "y"].map(|name| r.head(name));
                assert_eq!(heads, if whole { [Some(b), None, Some(b)] } else { [Some(a), Some(a), None] }, "damaged at {at}");
                // It costs nothing that came after it, and the log is usable.
                assert_eq!(r.head("later"), later);
                r.create("z", a, None, "").unwrap();
                drop(r);
                std::fs::remove_file(c.path().join("refs.json")).unwrap();
                assert_eq!(Refs::open(c.path(), false).unwrap().head("z"), Some(a));
            }
        }
    }

    /// The op log has it all: nobody needs `refs.json` to push or to open a project.
    #[test]
    fn nothing_fails_because_refs_json_cannot_be_written() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (ChangesetId([1; 32]), ChangesetId([2; 32]));
        std::fs::create_dir(d.path().join("refs.json")).unwrap();
        let r = Refs::open(d.path(), false).unwrap();
        r.create("main", a, None, "").unwrap();
        r.create("gone", a, None, "").unwrap();
        r.cas("main", a, b, "commit", "").unwrap();
        r.delete("gone").unwrap();
        r.update(&[RefUpdate { branch: "x".into(), old: ChangesetId::NULL, new: a, force: false }]).unwrap();
        assert!(r.persist().is_err());
        drop(r);
        let r = Refs::open(d.path(), false).unwrap();
        assert_eq!(["main", "gone", "x"].map(|name| r.head(name)), [Some(b), None, Some(a)]);
    }

    #[test]
    fn a_refs_json_of_another_repository_does_not_count() {
        let dirs = ["old", "new"].map(|branch| {
            let d = tempfile::tempdir().unwrap();
            Refs::open(d.path(), false).unwrap().create(branch, ChangesetId([1; 32]), None, "").unwrap();
            d
        });
        let [old, new] = dirs.each_ref().map(|d| d.path());
        let branches = || Refs::open(new, false).unwrap().list().into_iter().map(|b| b.name).collect::<Vec<_>>();
        std::fs::copy(old.join("refs.json"), new.join("refs.json")).unwrap();
        assert_eq!(branches(), ["new"]);
        // Its own does count: what that covers is not read again.
        let mut log = std::fs::read(new.join("oplog")).unwrap();
        let end = log.len() - 1;
        log[..end].fill(0);
        std::fs::write(new.join("oplog"), log).unwrap();
        assert_eq!(branches(), ["new"]);
    }

    /// A step of several branches is taken apart when a part of it is old enough to go.
    #[test]
    fn compaction_keeps_what_is_left_of_a_step() {
        let d = tempfile::tempdir().unwrap();
        let id = |n: u8| ChangesetId([n; 32]);
        let up = |branch: &str, old, new| RefUpdate { branch: branch.into(), old, new, force: false };
        let r = Refs::open(d.path(), false).unwrap();
        r.update(&[up("a", ChangesetId::NULL, id(1)), up("b", ChangesetId::NULL, id(1))]).unwrap();
        r.update(&[up("a", id(1), id(2)), up("b", id(1), id(2))]).unwrap();
        r.cas("a", id(2), id(3), "commit", "").unwrap();
        // Two of "a" (its last push and the commit), and both of "b".
        assert_eq!(r.compact(u64::MAX, 2).unwrap(), 1);
        let ops = |r: &Refs, b| r.entries(Some(b), 0).unwrap().into_iter().map(|e| (e.op, e.new)).collect::<Vec<_>>();
        let (a, b) = (ops(&r, "a"), ops(&r, "b"));
        assert_eq!(a, [("commit".into(), id(3)), ("push".into(), id(2)), (OP_SNAPSHOT.into(), id(1))]);
        assert_eq!(b, [("push".into(), id(2)), ("create".into(), id(1))]);
        assert_eq!(r.referenced_ids().unwrap(), [id(1), id(2), id(3)]);
        drop(r);
        std::fs::remove_file(d.path().join("refs.json")).unwrap();
        let r = Refs::open(d.path(), false).unwrap();
        assert_eq!(heads(&r), [("a".into(), id(3), None), ("b".into(), id(2), None)]);
        assert_eq!((ops(&r, "a"), ops(&r, "b")), (a, b));
    }
}
