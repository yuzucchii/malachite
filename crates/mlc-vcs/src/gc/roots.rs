//! Root collection (plan §2.2, Phase 0).
//!
//! * R1 branch heads, R2 `old`/`new` of every retained op-log entry plus the
//!   heads in its compaction snapshot ([`Repo::oplog_roots`]; until the log is
//!   compacted, every changeset that was ever a head is a root), R3 workspace `base` (and a commit whose
//!   merge was abandoned, while the workspace keeps it) + `trash` from
//!   `workspaces/*.state`, R3b pending merges (`merges/*.merge`: both sides,
//!   the base, the merged tree, what decisions wrote and a finished merge
//!   while it lands; see `crate::pending`), R5 pins, R6 the optional
//!   `extra_roots` hook. R3b is durable like R3 (a merge waits for people).
//! * R4 (barrier log) is marked by the finalize step in `gc::mark_cycle`;
//!   R7 (young objects) is the snapshot's `young` set.
//!
//! Order: the index snapshot is taken **before** the roots are collected.
//! Writers store objects first and publish them (head CAS, state persist)
//! afterwards, so a root seen here references objects that are either in the
//! snapshot or were written after it — the mark traces through the latter via
//! the live store instead of calling them missing.

use super::mark::Root;
use crate::error::{IoCtx, Result};
use crate::id::{ObjectId, ObjectKind};
use crate::repo::Repo;
use mlc_protocol::ChangesetId;
use std::collections::HashSet;

/// How many roots each source contributed (before dedup).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RootStats {
    pub(crate) heads: u64,
    pub(crate) oplog: u64,
    pub(crate) workspaces: u64,
    pub(crate) unreadable_states: u64,
    pub(crate) merges: u64,
    pub(crate) pins: u64,
    pub(crate) extra: u64,
}

pub(crate) struct Roots {
    /// Deduplicated, NULL ids removed.
    pub(crate) roots: Vec<Root>,
    pub(crate) stats: RootStats,
}

struct Builder {
    seen: HashSet<Root>,
    roots: Vec<Root>,
}

impl Builder {
    fn add(&mut self, id: ObjectId, kind: Option<ObjectKind>) {
        let r = Root { id, kind };
        if !id.is_null() && self.seen.insert(r) {
            self.roots.push(r);
        }
    }

    fn cs(&mut self, id: ChangesetId) {
        self.add(id.into(), Some(ObjectKind::Changeset));
    }
}

pub(crate) fn collect(
    repo: &Repo,
    pins: impl IntoIterator<Item = ObjectId>,
    extra: Option<&(dyn Fn() -> Vec<ObjectId> + Send + Sync)>,
) -> Result<Roots> {
    let mut b = Builder { seen: HashSet::new(), roots: Vec::new() };
    let mut st = RootStats::default();
    // R1 — read heads before the op log: a head move appends to the op log
    // first, so any head we see is also covered by R2 or was already there.
    for br in repo.branches() {
        st.heads += 1;
        b.cs(br.head);
    }
    // R2 (retained entries + the compaction snapshot's heads; M2)
    for id in repo.oplog_roots()? {
        st.oplog += 1;
        b.cs(id);
    }
    // R3
    let wsdir = repo.dir().join("workspaces");
    match std::fs::read_dir(&wsdir) {
        Ok(rd) => {
            for ent in rd {
                let path = ent.at(&wsdir)?.path();
                if path.extension().is_none_or(|x| x != "state") {
                    continue;
                }
                let bytes = match std::fs::read(&path) {
                    Ok(b) => b,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue, // raced a removal
                    Err(e) => return Err(e).at(&path),
                };
                match crate::workspace::state_file_roots(&bytes) {
                    Some((changes, trash)) => {
                        st.workspaces += 1;
                        for cs in changes {
                            b.cs(cs);
                        }
                        for h in trash {
                            b.add(h, Some(ObjectKind::Blob));
                        }
                    }
                    None => {
                        // The actor ignores such a file too (it re-creates its state).
                        tracing::warn!("gc: ignoring unreadable workspace state {}", path.display());
                        st.unreadable_states += 1;
                    }
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).at(&wsdir),
    }
    // R3b
    let mdir = repo.dir().join(crate::pending::MERGES_DIR);
    match std::fs::read_dir(&mdir) {
        Ok(rd) => {
            for ent in rd {
                let path = ent.at(&mdir)?.path();
                if path.extension().is_none_or(|x| x != "merge") {
                    continue;
                }
                let bytes = match std::fs::read(&path) {
                    Ok(b) => b,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue, // finished meanwhile
                    Err(e) => return Err(e).at(&path),
                };
                match crate::pending::record_roots(&bytes) {
                    Some(ids) => {
                        st.merges += 1;
                        for (id, kind) in ids {
                            b.add(id, Some(kind));
                        }
                    }
                    // Porcelain ignores such a file too.
                    None => tracing::warn!("gc: ignoring unreadable pending merge {}", path.display()),
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).at(&mdir),
    }
    // R5
    for id in pins {
        st.pins += 1;
        b.add(id, None);
    }
    // R6
    if let Some(f) = extra {
        for id in f() {
            st.extra += 1;
            b.add(id, None);
        }
    }
    Ok(Roots { roots: b.roots, stats: st })
}
