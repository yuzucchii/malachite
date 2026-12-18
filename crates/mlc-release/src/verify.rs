//! Signature, manifest and artifact verification (docs/specs/updates.md §5.6). **Owner: work package A.**
//! The data types are final; `todo!()` bodies are A's.

use crate::error::Result;
use crate::keys::{KeyStatement, TrustedKeys};
use crate::manifest::{Artifact, Manifest};
use std::path::Path;

/// Everything `verify_manifest` needs to know about the world (injected so tests control it).
#[derive(Clone, Debug)]
pub struct VerifyContext {
    pub now_ms: u64,
    /// `manifest::current_platform()`.
    pub platform: String,
    pub channel: String,
    /// The installed release's version, if any.
    pub installed: Option<semver::Version>,
    /// Highest version ever accepted for this channel (`state.json`).
    pub highest_seen: Option<semver::Version>,
    /// CLI-only escape hatch; never set by the daemon.
    pub allow_downgrade: bool,
    /// Tolerated clock skew for `published_ms` (default 10 minutes).
    pub clock_skew_ms: u64,
    /// This updater's own version (`min_updater` check).
    pub updater_version: semver::Version,
}

impl VerifyContext {
    pub fn new(now_ms: u64, platform: &str, channel: &str, updater_version: semver::Version) -> Self {
        Self {
            now_ms,
            platform: platform.into(),
            channel: channel.into(),
            installed: None,
            highest_seen: None,
            allow_downgrade: false,
            clock_skew_ms: 10 * 60_000,
            updater_version,
        }
    }
}

/// Verify `sig_bytes` (a `SignatureFile`) over exactly `signed` with at least `threshold` distinct usable keys
/// of `trusted`. Returns the key ids that verified. Errors: `NoTrustedKeys`, `BadSignature`, `TooLarge`.
pub fn verify_signature(_trusted: &TrustedKeys, _signed: &[u8], _sig_bytes: &[u8], _now_ms: u64) -> Result<Vec<String>> {
    todo!("work package A")
}

/// §5.6 steps 1–8. On success the caller records the version with `UpdateState::record_seen`.
pub fn verify_manifest(_trusted: &TrustedKeys, _manifest_bytes: &[u8], _sig_bytes: &[u8], _ctx: &VerifyContext) -> Result<Manifest> {
    todo!("work package A")
}

/// §5.5: verify a rotation statement against the currently effective set.
pub fn verify_key_statement(_effective: &TrustedKeys, _bytes: &[u8], _sig_bytes: &[u8], _now_ms: u64) -> Result<KeyStatement> {
    todo!("work package A")
}

/// Lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut s = Sha256Stream::new();
    s.update(bytes);
    s.finish()
}

/// Equality without an early exit on the first differing byte (digests are public, but there is no reason to
/// leak the position of a mismatch).
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Streaming SHA-256 (feed chunks, then `finish`).
pub struct Sha256Stream {
    ctx: ring::digest::Context,
}

impl Sha256Stream {
    pub fn new() -> Self {
        Self { ctx: ring::digest::Context::new(&ring::digest::SHA256) }
    }
    pub fn update(&mut self, data: &[u8]) {
        self.ctx.update(data);
    }
    /// Lowercase hex digest.
    pub fn finish(self) -> String {
        let d = self.ctx.finish();
        d.as_ref().iter().map(|b| format!("{b:02x}")).collect()
    }
}

impl Default for Sha256Stream {
    fn default() -> Self {
        Self::new()
    }
}

/// Open `path` without following symlinks (regular file only), check its length equals `art.size` and its
/// SHA-256 equals `art.sha256` (constant-time compare); for binaries also that the embedded identity, when
/// present, matches the manifest's `version`/`component` (§5.6). Errors: `ArtifactMismatch`.
///
/// Phase-0 implementation (so package B can build on it from the start); package A owns, hardens and tests it.
pub fn verify_artifact_file(path: &Path, art: &Artifact, manifest: &Manifest) -> Result<()> {
    use crate::error::ReleaseError::ArtifactMismatch;
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let bad = |reason: String| ArtifactMismatch { name: art.name.clone(), reason };
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| bad(format!("cannot open {}: {e}", path.display())))?;
    let meta = file.metadata().map_err(|e| bad(format!("cannot stat: {e}")))?;
    if !meta.is_file() {
        return Err(bad("not a regular file".into()));
    }
    if meta.len() != art.size {
        return Err(bad(format!("size is {} bytes, the manifest says {}", meta.len(), art.size)));
    }
    let mut hash = Sha256Stream::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut seen = 0u64;
    loop {
        let n = file.read(&mut buf).map_err(|e| bad(format!("read failed: {e}")))?;
        if n == 0 {
            break;
        }
        seen = seen.saturating_add(n as u64);
        if seen > art.size {
            return Err(bad("the file grew while it was being checked".into()));
        }
        hash.update(&buf[..n]);
    }
    let got = hash.finish();
    if !ct_eq(got.as_bytes(), art.sha256.as_bytes()) {
        return Err(bad(format!("SHA-256 is {got}, the manifest says {}", art.sha256)));
    }
    if art.kind == crate::manifest::ArtifactKind::Binary
        && let Some(id) = mlc_protocol::build::read_embedded(path)
        && (id.version != manifest.version || id.component != art.name)
    {
        return Err(bad(format!("it identifies as {} {}, the manifest says {} {}", id.component, id.version, art.name, manifest.version)));
    }
    Ok(())
}
