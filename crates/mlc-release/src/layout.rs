//! The `$MLC_HOME/releases` directory: staging, install, atomic switch, rollback, prune
//! (docs/specs/updates.md §4). **Owner: work package B (`rel-layout`).** Types final; `todo!()` bodies are B's.

use crate::error::Result;
use crate::manifest::{Manifest, ReleaseId};
use mlc_protocol::subzero::{ReleaseInfo, ReleaseStatus};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Where a release came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// Verified against these key ids.
    Signed { keyids: Vec<String> },
    /// Imported from a build directory on this machine (never from the network).
    Local { dir: String },
}

/// `releases/<id>/meta.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseMeta {
    pub id: String,
    pub status: ReleaseStatus,
    pub installed_ms: u64,
    #[serde(default)]
    pub activated_ms: Option<u64>,
    pub source: Source,
}

/// `<home>/releases`.
pub fn releases_root(home: &Path) -> PathBuf {
    home.join("releases")
}

/// `<home>/releases/current/bin` when installed mode is active (a `current` link that points at a release with
/// a `bin` directory); `None` in dev mode. sub-zero resolves `MLC_BIN_DIR` through this at every daemon start.
pub fn current_bin_dir(_home: &Path) -> Option<PathBuf> {
    todo!("work package B")
}

/// Holds `releases/.lock` (flock) until dropped.
pub struct ReleaseLock {
    _file: std::fs::File,
}

/// The releases directory of one data dir.
#[derive(Clone, Debug)]
pub struct Releases {
    root: PathBuf,
}

/// An in-progress download directory (`.staging-<id>-<pid>`). Dropping it without [`Staging::commit`] removes it.
pub struct Staging {
    id: ReleaseId,
    dir: PathBuf,
}

impl Staging {
    pub fn id(&self) -> &ReleaseId {
        &self.id
    }
    /// Directory the artifacts are written into (their manifest `path`s are relative to it).
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Re-verify every artifact of `manifest` in this directory (size + SHA-256, no symlinks), write
    /// `release.json`/`release.json.sig`/`meta.json`, set permissions (§4.1), strip `com.apple.quarantine`, and
    /// rename into `releases/<id>`. `source` records how it was verified. Never switches `current`.
    pub fn commit(self, _releases: &Releases, _manifest: &Manifest, _manifest_bytes: &[u8], _sig_bytes: &[u8], _source: Source) -> Result<ReleaseInfo> {
        todo!("work package B")
    }
}

impl Releases {
    pub fn new(home: &Path) -> Self {
        Self { root: releases_root(home) }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `releases/<id>`.
    pub fn dir(&self, id: &ReleaseId) -> PathBuf {
        self.root.join(id.as_str())
    }

    /// `releases/<id>/bin`.
    pub fn bin_dir(&self, id: &ReleaseId) -> PathBuf {
        self.dir(id).join("bin")
    }

    /// Take the exclusive lock; `Locked` if another process holds it.
    pub fn lock(&self) -> Result<ReleaseLock> {
        todo!("work package B")
    }

    /// The id `current` points to (installed mode), if any.
    pub fn current(&self) -> Option<ReleaseId> {
        todo!("work package B")
    }

    pub fn previous(&self) -> Option<ReleaseId> {
        todo!("work package B")
    }

    /// Installed releases, newest first, with `active`/`previous` flags set.
    pub fn list(&self) -> Result<Vec<ReleaseInfo>> {
        todo!("work package B")
    }

    pub fn get(&self, _id: &ReleaseId) -> Result<ReleaseInfo> {
        todo!("work package B")
    }

    /// Create a fresh staging directory (removing a stale one of the same id).
    pub fn begin_staging(&self, _id: &ReleaseId) -> Result<Staging> {
        todo!("work package B")
    }

    /// Import a local build directory (`mlcd`, `mlc`, `malachite`, `malachite-ui`, `subzero`) as an **unsigned
    /// local release** (`Source::Local`), id `<version>+dev<12 hex of the mlcd digest>`; versions come from the
    /// embedded identities (`mlc_protocol::build::read_embedded`). Never reachable from the network.
    pub fn import_local(&self, _bin_dir: &Path) -> Result<ReleaseInfo> {
        todo!("work package B")
    }

    /// Re-hash every file of release `id` against its own `release.json` (size + SHA-256, no symlinks).
    pub fn reverify(&self, _id: &ReleaseId) -> Result<()> {
        todo!("work package B")
    }

    /// Atomically point `current` at `id` (tmp symlink + rename) and `previous` at the old `current`; the caller
    /// holds [`Releases::lock`]. Returns the previous id.
    pub fn switch_current(&self, _id: &ReleaseId) -> Result<Option<ReleaseId>> {
        todo!("work package B")
    }

    /// Point `current` back at `previous`; returns `(from, to)`.
    pub fn rollback(&self) -> Result<(ReleaseId, ReleaseId)> {
        todo!("work package B")
    }

    pub fn set_status(&self, _id: &ReleaseId, _status: ReleaseStatus) -> Result<()> {
        todo!("work package B")
    }

    /// Delete releases beyond the newest `keep` that are neither current nor previous, and stale staging
    /// directories (older than 10 minutes and not locked). Returns how many were removed.
    pub fn prune(&self, _keep: usize) -> Result<u32> {
        todo!("work package B")
    }
}
