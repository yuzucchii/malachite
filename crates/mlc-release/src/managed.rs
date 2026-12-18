//! Managed defaults: shipped files the user may edit, merged on update (docs/specs/updates.md §11.1).
//! **Owner: work package B (`rel-layout`).** Types final; `todo!()` bodies are B's.

use crate::error::Result;
use std::path::{Path, PathBuf};

/// What `sync_file` did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManagedOutcome {
    /// The target did not exist: written.
    Installed,
    /// Already identical to the new default.
    Unchanged,
    /// The user never edited it: replaced by the new default.
    Updated,
    /// The user's edits and the new default merged cleanly.
    Merged,
    /// Could not merge: the user's file is untouched and the new default is at `new_path`.
    Conflict { new_path: PathBuf },
}

/// Keeps the last shipped version of each managed file under `<home>/defaults-base/`.
#[derive(Clone, Debug)]
pub struct Managed {
    base_dir: PathBuf,
}

impl Managed {
    pub fn new(home: &Path) -> Self {
        Self { base_dir: home.join("defaults-base") }
    }

    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    /// Sync one file: `rel_name` identifies it in `defaults-base` (a safe relative path), `target` is the live
    /// file, `new_default` is what this release ships. See §11.1 for the exact decision table. All writes are
    /// atomic; a user's file is never overwritten except when it equals the recorded base.
    pub fn sync_file(&self, _rel_name: &str, _target: &Path, _new_default: &[u8]) -> Result<ManagedOutcome> {
        todo!("work package B")
    }
}
