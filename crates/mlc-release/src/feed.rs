//! Where manifests and artifacts come from (docs/specs/updates.md §5.1, §6). **Owner: work package H
//! (`rel-feed`).** Trait and types final; `todo!()` bodies are H's. Feature `fetch`.

use crate::error::Result;
use crate::manifest::{Artifact, Manifest};
use std::path::{Path, PathBuf};

/// The two files that make a manifest, exactly as published.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawManifest {
    pub manifest: Vec<u8>,
    pub signature: Vec<u8>,
}

/// Download progress: bytes done of total for the current artifact, and the artifact's name.
pub type ProgressFn<'a> = &'a (dyn Fn(&str, u64, u64) + Send + Sync);

#[async_trait::async_trait]
pub trait Feed: Send + Sync {
    /// `release.json` + `release.json.sig` of `channel`/`platform`.
    async fn manifest(&self, channel: &str, platform: &str) -> Result<RawManifest>;
    /// `keys.json` + `keys.json.sig`, when the feed has a rotation statement.
    async fn key_statement(&self) -> Result<Option<RawManifest>>;
    /// Write the bytes of `art` to `dest` (a new file; the caller verifies it). At most `art.size` bytes are
    /// accepted; more is an error.
    async fn download(&self, manifest: &Manifest, art: &Artifact, dest: &Path, progress: ProgressFn<'_>) -> Result<()>;
}

/// A feed on the local disk (a mirror, a USB stick, tests): the same layout as the HTTP feed.
#[derive(Clone, Debug)]
pub struct FileFeed {
    pub root: PathBuf,
}

impl FileFeed {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

#[async_trait::async_trait]
impl Feed for FileFeed {
    async fn manifest(&self, _channel: &str, _platform: &str) -> Result<RawManifest> {
        todo!("work package H")
    }
    async fn key_statement(&self) -> Result<Option<RawManifest>> {
        todo!("work package H")
    }
    async fn download(&self, _manifest: &Manifest, _art: &Artifact, _dest: &Path, _progress: ProgressFn<'_>) -> Result<()> {
        todo!("work package H")
    }
}

/// HTTPS feed (§6 network rules).
#[derive(Clone, Debug)]
pub struct HttpFeed {
    pub base: String,
}

impl HttpFeed {
    /// `base` must be `https` (or `http://127.0.0.1|localhost` when `MLC_UPDATE_ALLOW_LOCALHOST_HTTP=1`).
    pub fn new(_base: &str) -> Result<Self> {
        todo!("work package H")
    }
}

#[async_trait::async_trait]
impl Feed for HttpFeed {
    async fn manifest(&self, _channel: &str, _platform: &str) -> Result<RawManifest> {
        todo!("work package H")
    }
    async fn key_statement(&self) -> Result<Option<RawManifest>> {
        todo!("work package H")
    }
    async fn download(&self, _manifest: &Manifest, _art: &Artifact, _dest: &Path, _progress: ProgressFn<'_>) -> Result<()> {
        todo!("work package H")
    }
}
