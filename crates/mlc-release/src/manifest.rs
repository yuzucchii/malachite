//! The release manifest and its parts (docs/specs/updates.md §5.2). **Owner: work package A (`rel-core`).**
//!
//! The data types here are final (other packages build on them); function bodies marked `todo!()` are A's.

use crate::error::{ReleaseError, Result};
use serde::{Deserialize, Serialize};

/// `release.json` `format`.
pub const FORMAT: u32 = 1;
pub const PRODUCT: &str = "malachite";
pub const MAX_MANIFEST_BYTES: usize = 1 << 20;
pub const MAX_SIGNATURE_BYTES: usize = 16 << 10;
pub const MAX_ARTIFACT_BYTES: u64 = 2 << 30;
pub const MAX_TOTAL_BYTES: u64 = 4 << 30;
pub const MAX_ARTIFACTS: usize = 4096;
/// The five binaries every release carries (`kind: binary`, `path: bin/<name>`).
pub const BINARIES: [&str; 5] = ["mlcd", "mlc", "malachite", "malachite-ui", "subzero"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Binary,
    Asset,
    Source,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    /// Unique within the manifest.
    pub name: String,
    pub kind: ArtifactKind,
    /// Relative, normalised path under the release directory (and under the feed's `files/<version>/`).
    pub path: String,
    pub size: u64,
    /// 64 lowercase hex characters.
    pub sha256: String,
    /// `0o755` or `0o644` (as a decimal number in JSON).
    pub mode: u32,
    /// Absolute `https` URL; absent = `<base>/<channel>/<platform>/files/<version>/<path>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    pub product: String,
    pub channel: String,
    pub platform: String,
    pub version: String,
    pub commit: String,
    pub published_ms: u64,
    pub expires_ms: u64,
    pub api: u32,
    pub min_peer_api: u32,
    #[serde(default)]
    pub store_schema: u32,
    /// Oldest updater that may install this release.
    #[serde(default)]
    pub min_updater: Option<String>,
    #[serde(default)]
    pub notes: String,
    pub artifacts: Vec<Artifact>,
}

/// `<version>+<commit>`: names a release directory. Validated: it can never contain a path separator, be `.`
/// or `..`, or be empty.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ReleaseId(String);

impl ReleaseId {
    /// `version+commit`, validated.
    pub fn new(version: &str, commit: &str) -> Result<Self> {
        Self::parse(&format!("{version}+{commit}"))
    }

    /// Validate a release id read from disk or the wire: 1–100 bytes of `[A-Za-z0-9._+-]`, not `.`/`..`,
    /// not starting with `.` or `-`.
    pub fn parse(s: &str) -> Result<Self> {
        let ok = !s.is_empty()
            && s.len() <= 100
            && !s.starts_with(['.', '-'])
            && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'));
        if ok { Ok(Self(s.to_owned())) } else { Err(ReleaseError::BadPath(format!("not a release id: {s:?}"))) }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ReleaseId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for ReleaseId {
    type Error = ReleaseError;
    fn try_from(s: String) -> Result<Self> {
        Self::parse(&s)
    }
}

impl From<ReleaseId> for String {
    fn from(id: ReleaseId) -> String {
        id.0
    }
}

/// `macos-aarch64`, `macos-x86_64`, or `unsupported-<os>-<arch>`.
pub fn current_platform() -> String {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "macos-aarch64".into(),
        ("macos", "x86_64") => "macos-x86_64".into(),
        (os, arch) => format!("unsupported-{os}-{arch}"),
    }
}

/// Is `p` a safe artifact path (§5.2)? Relative, normalised, ≤ 200 bytes, `[A-Za-z0-9._+/-]`, no empty, `.` or
/// `..` component. Errors with [`ReleaseError::BadPath`].
pub fn check_artifact_path(_p: &str) -> Result<()> {
    todo!("work package A")
}

impl Manifest {
    /// Parse `bytes` and run [`Manifest::validate`]. Never panics on any input.
    pub fn parse(_bytes: &[u8]) -> Result<Manifest> {
        todo!("work package A")
    }

    /// Every rule of §5.2 (format, product, semver, commit, artifact count/names/paths/sizes/modes, the five
    /// binaries present, `url`s absolute https, case-folded path uniqueness).
    pub fn validate(&self) -> Result<()> {
        todo!("work package A")
    }

    pub fn id(&self) -> Result<ReleaseId> {
        ReleaseId::new(&self.version, &self.commit)
    }

    pub fn version(&self) -> Result<semver::Version> {
        semver::Version::parse(&self.version).map_err(|e| ReleaseError::BadManifest(format!("version {:?}: {e}", self.version)))
    }

    pub fn artifact(&self, name: &str) -> Option<&Artifact> {
        self.artifacts.iter().find(|a| a.name == name)
    }

    /// The `kind: binary` artifacts.
    pub fn binaries(&self) -> impl Iterator<Item = &Artifact> {
        self.artifacts.iter().filter(|a| a.kind == ArtifactKind::Binary)
    }

    pub fn total_size(&self) -> u64 {
        self.artifacts.iter().fold(0u64, |n, a| n.saturating_add(a.size))
    }
}
