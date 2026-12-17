//! Branch heads (`refs.json`, replaced atomically) and the append-only op log.
//!
//! The op log is the source of truth: every head move is appended (and
//! fsync'ed) before the in-memory head changes; `refs.json` is a checkpoint
//! that records how much of the op log it covers. On open we load `refs.json`
//! and replay the op log tail. Head moves are compare-and-swap **per branch**:
//! each branch has its own lock, so different branches never block each other.

use crate::error::{IoCtx, Result, VcsError};
use dashmap::DashMap;
use mlc_protocol::{AgentId, BranchInfo, ChangesetId};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// One record of the op log.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpLogEntry {
    pub seq: u64,
    /// `create`, `commit`, `merge`, `import`, `undo`, `reset`, `delete`.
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
    oplog_offset: u64,
    oplog_seq: u64,
    branches: BTreeMap<String, BranchState>,
}

struct OplogWriter {
    file: File,
    len: u64,
    seq: u64,
}

type Slot = Arc<Mutex<Option<BranchState>>>;

pub(crate) struct Refs {
    refs_path: PathBuf,
    oplog_path: PathBuf,
    branches: DashMap<String, Slot>,
    oplog: Mutex<OplogWriter>,
    sync_handle: File,
    persisted_gen: Mutex<u64>,
    generation: AtomicU64,
    fsync: bool,
}

pub(crate) fn validate_branch_name(name: &str) -> Result<()> {
    let bad = name.is_empty()
        || name.len() > 200
        || name.starts_with('/')
        || name.ends_with('/')
        || name.contains("//")
        || name.contains("..")
        || name.chars().any(|c| c.is_control() || c.is_whitespace() || "~^:?*[\\".contains(c));
    if bad { Err(VcsError::InvalidBranchName(name.to_string())) } else { Ok(()) }
}

impl Refs {
    pub(crate) fn open(dir: &Path, fsync: bool) -> Result<Refs> {
        let refs_path = dir.join("refs.json");
        let oplog_path = dir.join("oplog");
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
        let (mut branches, start, mut seq) = if (rf.oplog_offset as usize) <= data.len() {
            (rf.branches, rf.oplog_offset as usize, rf.oplog_seq)
        } else {
            (BTreeMap::new(), 0, 0)
        };
        for line in data[start..].split(|&b| b == b'\n') {
            if line.is_empty() {
                continue;
            }
            let Ok(e) = serde_json::from_slice::<OpLogEntry>(line) else {
                tracing::warn!("skipping unreadable op log line");
                continue;
            };
            apply(&mut branches, &e);
            seq = seq.max(e.seq + 1);
        }
        let file = OpenOptions::new().create(true).append(true).open(&oplog_path).at(&oplog_path)?;
        let sync_handle = file.try_clone().at(&oplog_path)?;
        let refs = Refs {
            refs_path,
            oplog_path,
            branches: branches.into_iter().map(|(k, v)| (k, Arc::new(Mutex::new(Some(v))))).collect(),
            oplog: Mutex::new(OplogWriter { file, len: data.len() as u64, seq }),
            sync_handle,
            persisted_gen: Mutex::new(0),
            generation: AtomicU64::new(0),
            fsync,
        };
        refs.persist()?;
        Ok(refs)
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

    fn append(&self, e: &mut OpLogEntry) -> Result<()> {
        let mut line;
        {
            let mut w = self.oplog.lock();
            e.seq = w.seq;
            line = serde_json::to_vec(&e).map_err(|err| VcsError::Other(err.to_string()))?;
            line.push(b'\n');
            w.file.write_all(&line).at(&self.oplog_path)?;
            w.seq += 1;
            w.len += line.len() as u64;
        }
        if self.fsync {
            crate::fsutil::fsync(&self.sync_handle).at(&self.oplog_path)?;
        }
        Ok(())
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
            let mut e = entry("create", name, ChangesetId::NULL, head, desc);
            e.owner = owner;
            self.append(&mut e)?;
            *g = Some(BranchState { head, owner });
        }
        self.persist()?;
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
            let mut e = entry(op, name, expected, new, desc);
            self.append(&mut e)?;
            b.head = new;
        }
        self.persist()
    }

    /// Delete a branch (recorded in the op log; its changesets stay in the store).
    pub(crate) fn delete(&self, name: &str) -> Result<ChangesetId> {
        let slot = self.branches.get(name).map(|s| s.clone()).ok_or_else(|| VcsError::NoSuchBranch(name.to_string()))?;
        let old = {
            let mut g = slot.lock();
            let b = g.as_ref().ok_or_else(|| VcsError::NoSuchBranch(name.to_string()))?;
            let old = b.head;
            let mut e = entry("delete", name, old, ChangesetId::NULL, "delete branch");
            self.append(&mut e)?;
            *g = None;
            old
        };
        self.persist()?;
        Ok(old)
    }

    /// Write `refs.json` (coalescing concurrent requests).
    pub(crate) fn persist(&self) -> Result<()> {
        let my_gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let mut done = self.persisted_gen.lock();
        if *done >= my_gen {
            return Ok(());
        }
        let cur_gen = self.generation.load(Ordering::SeqCst);
        let (off, seq) = {
            let w = self.oplog.lock();
            (w.len, w.seq)
        };
        let slots: Vec<(String, Slot)> = self.branches.iter().map(|e| (e.key().clone(), e.value().clone())).collect();
        let mut rf = RefsFile { oplog_offset: off, oplog_seq: seq, branches: BTreeMap::new() };
        for (name, s) in slots {
            if let Some(b) = s.lock().as_ref() {
                rf.branches.insert(name, b.clone());
            }
        }
        let data = serde_json::to_vec_pretty(&rf).map_err(|e| VcsError::Other(e.to_string()))?;
        crate::fsutil::atomic_write(&self.refs_path, &data)?;
        *done = cur_gen;
        Ok(())
    }

    /// Op log entries, newest first, optionally filtered by branch. `limit == 0` = all.
    pub(crate) fn entries(&self, branch: Option<&str>, limit: usize) -> Result<Vec<OpLogEntry>> {
        let data = match std::fs::read(&self.oplog_path) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(VcsError::Io { path: self.oplog_path.clone(), source: e }),
        };
        let mut out = Vec::new();
        for line in data.split(|&b| b == b'\n').rev() {
            if line.is_empty() {
                continue;
            }
            let Ok(e) = serde_json::from_slice::<OpLogEntry>(line) else { continue };
            if branch.is_some_and(|b| b != e.branch) {
                continue;
            }
            out.push(e);
            if limit != 0 && out.len() >= limit {
                break;
            }
        }
        Ok(out)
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
        assert!(validate_branch_name("agent/foo-1a2b").is_ok());
        assert!(validate_branch_name("a b").is_err());
    }
}
