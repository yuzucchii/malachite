//! `fsck`: mark from the roots and read + verify every reachable object.

use super::mark::{MarkOutcome, mark};
use super::roots;
use super::snapshot::Snapshot;
use crate::error::Result;
use crate::repo::Repo;
use mlc_protocol::FsckReport;

/// Run fsck on `repo` (caller holds the single-flight lock).
pub(crate) fn run(repo: &Repo, pins: Vec<crate::ObjectId>) -> Result<FsckReport> {
    let snap = Snapshot::build_with(repo.store(), &repo.store().gen_preview());
    let roots = roots::collect(repo, pins, None)?;
    let out = mark(repo.store(), &snap, &roots.roots, true);
    Ok(report(&out))
}

pub(crate) fn report(out: &MarkOutcome) -> FsckReport {
    for (id, why) in &out.problems {
        tracing::warn!("fsck: {id}: {why}");
    }
    let mut corrupt: Vec<String> = out.problems.iter().map(|(id, _)| id.to_hex()).collect();
    corrupt.dedup(); // `problems` is sorted by id
    FsckReport {
        reachable: out.marked + out.new_objects,
        verified: out.verified,
        missing: out.missing.iter().map(|id| id.to_hex()).collect(),
        corrupt,
    }
}
