//! Persistent updater state: `$MLC_HOME/updates/state.json` (docs/specs/updates.md §5.6, §8).
//! **Owner: work package A.** The data type is final; `todo!()` bodies are A's.

use crate::error::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateState {
    #[serde(default)]
    pub format: u32,
    /// Highest manifest version ever accepted, per channel (anti-rollback).
    #[serde(default)]
    pub highest_seen: BTreeMap<String, String>,
    /// Serial of the rotated key set stored in `trusted-keys.json`.
    #[serde(default)]
    pub keys_serial: u64,
    #[serde(default)]
    pub last_check_ms: Option<u64>,
    #[serde(default)]
    pub last_error: Option<String>,
    /// The release staged and waiting for `UpdateApply`.
    #[serde(default)]
    pub staged: Option<String>,
    /// Version the user was last told about (so a release is announced once).
    #[serde(default)]
    pub notified: Option<String>,
}

/// `<home>/updates`.
pub fn updates_dir(home: &Path) -> PathBuf {
    home.join("updates")
}

impl UpdateState {
    /// Read `updates/state.json` (a missing file is the empty state; a corrupt one is an error that names the
    /// file, never silently reset: that would reopen the rollback window).
    pub fn load(_home: &Path) -> Result<Self> {
        todo!("work package A")
    }

    /// Atomic write (tmp + fsync + rename) with mode 0600.
    pub fn save(&self, _home: &Path) -> Result<()> {
        todo!("work package A")
    }

    pub fn highest_seen(&self, channel: &str) -> Option<semver::Version> {
        self.highest_seen.get(channel).and_then(|v| semver::Version::parse(v).ok())
    }

    /// Raise (never lower) the highest seen version of `channel`.
    pub fn record_seen(&mut self, channel: &str, version: &semver::Version) {
        let higher = self.highest_seen(channel).is_none_or(|h| *version > h);
        if higher {
            self.highest_seen.insert(channel.to_owned(), version.to_string());
        }
    }
}
