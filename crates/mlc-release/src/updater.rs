//! check → download → verify → stage (docs/specs/updates.md §6). **Owner: work package H (`rel-feed`).**
//! Types final; `todo!()` bodies are H's. Feature `fetch`. The updater never switches `current`.

use crate::error::Result;
use crate::feed::{Feed, ProgressFn, RawManifest};
use crate::manifest::Manifest;
use mlc_protocol::subzero::ReleaseInfo;
use mlc_protocol::{BuildInfo, ReleaseSummary};
use std::path::{Path, PathBuf};

/// A newer, verified release the feed offers.
#[derive(Clone, Debug)]
pub struct Available {
    pub manifest: Manifest,
    pub raw: RawManifest,
    pub summary: ReleaseSummary,
}

#[derive(Clone, Debug)]
pub enum CheckOutcome {
    /// Nothing newer than the installed release (the feed's version is shown).
    UpToDate { feed_version: String },
    Available(Box<Available>),
}

pub struct Updater {
    pub home: PathBuf,
    pub feed: Box<dyn Feed>,
    pub installed: BuildInfo,
    pub channel: String,
    pub platform: String,
    /// Milliseconds since the epoch; injectable for tests.
    pub now_ms: fn() -> u64,
}

impl Updater {
    /// `home` = the data dir; `installed` = the running release's identity (`mlc_protocol::build::current`).
    pub fn new(home: &Path, feed: Box<dyn Feed>, installed: BuildInfo, channel: &str) -> Self {
        Self {
            home: home.to_path_buf(),
            feed,
            installed,
            channel: channel.to_owned(),
            platform: crate::manifest::current_platform(),
            now_ms: || mlc_protocol::now_ms(),
        }
    }

    /// Fetch and verify the manifest (and a pending key rotation), compare with the installed release, record the
    /// seen version, persist `last_check_ms`. Errors are the typed refusals of §5.6.
    pub async fn check(&self) -> Result<CheckOutcome> {
        todo!("work package H")
    }

    /// Download what differs from the installed releases (identical artifacts are hard-linked/copied from
    /// disk), verify each, commit into `releases/<id>` as `Staged`. Returns the new release.
    pub async fn stage(&self, _found: &Available, _progress: ProgressFn<'_>) -> Result<ReleaseInfo> {
        todo!("work package H")
    }
}
