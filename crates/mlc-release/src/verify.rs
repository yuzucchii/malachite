//! Signature, manifest and artifact verification (docs/specs/updates.md §5.6). **Owner: work package A.**
//!
//! Order matters and is part of the contract: the signature is checked over the **exact bytes** before a single
//! byte of the manifest is interpreted, so a forged or damaged document never reaches the parser; and
//! rollback and freshness are judged only on a manifest that is both authentic and well formed.
//!
//! Failure modes are typed ([`ReleaseError`]) and fail closed: an empty key set, a zero threshold, an unknown
//! algorithm, a key outside its validity window, a duplicate entry or a short signature can never count as a
//! valid signature.

use crate::error::{ReleaseError, Result};
use crate::keys::{ALG_ED25519, KeyStatement, MAX_KEYS_BYTES, SignatureFile, TrustedKeys};
use crate::manifest::{Artifact, ArtifactKind, MAX_ARTIFACT_BYTES, MAX_MANIFEST_BYTES, MAX_SIGNATURE_BYTES, Manifest, PRODUCT, is_json_object, len64, plain, show};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Tolerated clock skew for `published_ms` and `issued_ms` unless the context says otherwise (§5.6 step 7).
pub const DEFAULT_CLOCK_SKEW_MS: u64 = 10 * 60_000;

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
    /// CLI-only escape hatch; never set by the daemon. It waives only the "is it newer than what is installed"
    /// check (`NotNewer`): the anti-rollback floor (`Rollback`) is never waived, so a replayed old manifest is
    /// refused even then.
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
            clock_skew_ms: DEFAULT_CLOCK_SKEW_MS,
            updater_version,
        }
    }
}

fn too_large(what: &str, len: usize, limit: usize) -> ReleaseError {
    ReleaseError::TooLarge { what: what.into(), size: len64(len), limit: len64(limit) }
}

/// Semver precedence (build metadata ignored, as the semver spec says; the `semver` crate's `Ord` does not).
fn cmp_precedence(a: &semver::Version, b: &semver::Version) -> Ordering {
    a.cmp_precedence(b)
}

/// Verify `sig_bytes` (a `SignatureFile`) over exactly `signed` with at least `threshold` distinct usable keys
/// of `trusted`. Returns the key ids that verified. Errors: `NoTrustedKeys`, `BadSignature`, `TooLarge`.
///
/// Entries are ignored, not errors, when: the `alg` is not `ed25519`, the `keyid` is not a key usable at
/// `now_ms`, the signature is not 64 bytes of base64 or does not verify, or the key already counted through an
/// earlier entry (a duplicate). Each key counts at most once. A threshold below 1 counts as 1.
pub fn verify_signature(trusted: &TrustedKeys, signed: &[u8], sig_bytes: &[u8], now_ms: u64) -> Result<Vec<String>> {
    if signed.len() > MAX_MANIFEST_BYTES {
        return Err(too_large("the signed document", signed.len(), MAX_MANIFEST_BYTES));
    }
    if sig_bytes.len() > MAX_SIGNATURE_BYTES {
        return Err(too_large("the signature file", sig_bytes.len(), MAX_SIGNATURE_BYTES));
    }
    if trusted.keys.is_empty() {
        return Err(ReleaseError::NoTrustedKeys);
    }
    let usable = trusted.usable(now_ms);
    if usable.is_empty() {
        return Err(ReleaseError::BadSignature(
            "none of the trusted release keys is valid right now (outside its validity window or malformed); check this computer's clock".into(),
        ));
    }
    if !is_json_object(sig_bytes) {
        return Err(ReleaseError::BadSignature("the signature file is not a JSON object".into()));
    }
    let file: SignatureFile =
        serde_json::from_slice(sig_bytes).map_err(|e| ReleaseError::BadSignature(format!("the signature file is not valid: {e}")))?;
    if file.format != 1 {
        return Err(ReleaseError::BadSignature(format!("signature file format {} is not understood", file.format)));
    }

    // A key counts once: after it has contributed a valid signature, further entries under its id are
    // duplicates and are skipped. An entry that does not verify never blocks a later one for the same key.
    let mut counted: HashSet<&str> = HashSet::new();
    let mut verified: Vec<String> = Vec::new();
    for entry in &file.signatures {
        if entry.alg != ALG_ED25519 || counted.contains(entry.keyid.as_str()) {
            continue;
        }
        let Some(public) = usable.iter().find(|k| k.keyid == entry.keyid).and_then(|k| k.public_bytes()) else {
            continue;
        };
        // 64 bytes are 88 characters of padded base64.
        if entry.sig.len() != 88 {
            continue;
        }
        let Ok(sig) = B64.decode(entry.sig.as_bytes()) else { continue };
        if ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &public).verify(signed, &sig).is_ok() {
            counted.insert(entry.keyid.as_str());
            verified.push(entry.keyid.clone());
        }
    }
    let need = trusted.required();
    if verified.len() < need {
        return Err(ReleaseError::BadSignature(format!(
            "{} valid signature(s) from trusted keys, {need} required",
            verified.len()
        )));
    }
    Ok(verified)
}

/// §5.6 steps 1–8. On success the caller records the version with `UpdateState::record_seen`.
pub fn verify_manifest(trusted: &TrustedKeys, manifest_bytes: &[u8], sig_bytes: &[u8], ctx: &VerifyContext) -> Result<Manifest> {
    // 1. Sizes.
    if manifest_bytes.len() > MAX_MANIFEST_BYTES {
        return Err(too_large("the manifest", manifest_bytes.len(), MAX_MANIFEST_BYTES));
    }
    if sig_bytes.len() > MAX_SIGNATURE_BYTES {
        return Err(too_large("the signature file", sig_bytes.len(), MAX_SIGNATURE_BYTES));
    }
    // 2. Something to trust.
    if trusted.keys.is_empty() {
        return Err(ReleaseError::NoTrustedKeys);
    }
    // 3. Authenticity, over the exact bytes, before anything is parsed.
    verify_signature(trusted, manifest_bytes, sig_bytes, ctx.now_ms)?;
    // 4. Well formed (every rule of §5.2 except which product it is: step 5 says that).
    let manifest = Manifest::parse_for_verify(manifest_bytes)?;
    // 5. Is it for this machine, this channel, this product?
    if manifest.platform != ctx.platform {
        return Err(ReleaseError::WrongTarget { wanted: format!("platform {}", plain(&ctx.platform)), found: format!("platform {}", plain(&manifest.platform)) });
    }
    if manifest.channel != ctx.channel {
        return Err(ReleaseError::WrongTarget { wanted: format!("channel {}", plain(&ctx.channel)), found: format!("channel {}", plain(&manifest.channel)) });
    }
    if manifest.product != PRODUCT {
        return Err(ReleaseError::WrongTarget { wanted: format!("product {PRODUCT}"), found: format!("product {}", plain(&manifest.product)) });
    }
    // 6. Can this updater install it?
    if let Some(min) = &manifest.min_updater {
        let need = semver::Version::parse(min).map_err(|e| ReleaseError::BadManifest(format!("min_updater {}: {e}", show(min))))?;
        if cmp_precedence(&ctx.updater_version, &need) == Ordering::Less {
            return Err(ReleaseError::UpdaterTooOld { need: need.to_string(), have: ctx.updater_version.to_string() });
        }
    }
    // 7. Freshness. `published_ms == now + skew` is accepted, one millisecond more is not; a manifest is
    // valid while `now < expires_ms`.
    if manifest.published_ms > ctx.now_ms.saturating_add(ctx.clock_skew_ms) {
        return Err(ReleaseError::FromTheFuture);
    }
    if ctx.now_ms >= manifest.expires_ms {
        return Err(ReleaseError::Expired { ago_s: ctx.now_ms.saturating_sub(manifest.expires_ms) / 1000 });
    }
    // 8. Anti-rollback, then "is there anything new".
    let offered = manifest.version()?;
    if let Some(seen) = &ctx.highest_seen
        && cmp_precedence(&offered, seen) == Ordering::Less
    {
        return Err(ReleaseError::Rollback { seen: seen.to_string(), offered: offered.to_string() });
    }
    if !ctx.allow_downgrade
        && let Some(installed) = &ctx.installed
        && cmp_precedence(&offered, installed) != Ordering::Greater
    {
        return Err(ReleaseError::NotNewer { offered: offered.to_string(), installed: installed.to_string() });
    }
    Ok(manifest)
}

/// §5.5: verify a rotation statement against the currently effective set.
///
/// The statement is returned only after its signature checks out against `effective`, its shape is valid
/// ([`KeyStatement::check_shape`]), `issued_ms` is not in the future beyond [`DEFAULT_CLOCK_SKEW_MS`], and the new
/// set can sign right now ([`KeyStatement::check_can_sign`]: a set nobody could sign with is never accepted).
/// The caller must still require `statement.serial > effective.serial` (a replayed old statement is
/// authentic but must not be applied).
pub fn verify_key_statement(effective: &TrustedKeys, bytes: &[u8], sig_bytes: &[u8], now_ms: u64) -> Result<KeyStatement> {
    if bytes.len() > MAX_KEYS_BYTES {
        return Err(too_large("the key statement", bytes.len(), MAX_KEYS_BYTES));
    }
    if sig_bytes.len() > MAX_SIGNATURE_BYTES {
        return Err(too_large("the signature file", sig_bytes.len(), MAX_SIGNATURE_BYTES));
    }
    if effective.keys.is_empty() {
        return Err(ReleaseError::NoTrustedKeys);
    }
    verify_signature(effective, bytes, sig_bytes, now_ms)?;
    if !is_json_object(bytes) {
        return Err(ReleaseError::BadKeys("not a key statement: it is not a JSON object".into()));
    }
    let statement: KeyStatement =
        serde_json::from_slice(bytes).map_err(|e| ReleaseError::BadKeys(format!("not a key statement: {e}")))?;
    statement.check_shape()?;
    if statement.issued_ms > now_ms.saturating_add(DEFAULT_CLOCK_SKEW_MS) {
        return Err(ReleaseError::FromTheFuture);
    }
    statement.check_can_sign(now_ms)?;
    Ok(statement)
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for b in bytes {
        out.push(char::from(DIGITS[usize::from(b >> 4)]));
        out.push(char::from(DIGITS[usize::from(b & 0x0f)]));
    }
    out
}

/// Lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut s = Sha256Stream::new();
    s.update(bytes);
    s.finish()
}

/// Equality without an early exit on the first differing byte (digests are public, but there is no reason to
/// leak the position of a mismatch). Different lengths are simply unequal.
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    // ring's own helper is deprecated; this is the usual accumulate-then-compare, with the accumulator hidden
    // from the optimiser so it cannot be turned back into an early exit.
    a.len() == b.len() && std::hint::black_box(a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y))) == 0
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
        hex(self.ctx.finish().as_ref())
    }
}

impl Default for Sha256Stream {
    fn default() -> Self {
        Self::new()
    }
}

/// Chunk size of the artifact reads.
const READ_CHUNK: usize = 1 << 16;
/// How far a build-identity blob may extend past its marker (the same window `read_embedded` uses), plus the
/// marker itself: the part of the stream carried from one chunk to the next so a blob split across two reads
/// is still seen whole.
const IDENTITY_CARRY: usize = 4096 + 64;

/// SHA-256 of exactly `size` bytes from `r`, reading at most `size + 1` bytes: the extra byte is only there to
/// notice a source that is longer than promised. `Err` carries the reason (too long, too short, read error).
/// `Interrupted` reads are retried.
fn hash_exact<R: Read>(mut r: R, size: u64) -> std::result::Result<String, String> {
    let mut hash = Sha256Stream::new();
    let mut buf = vec![0u8; READ_CHUNK];
    let mut remaining = size;
    loop {
        let want = usize::try_from(remaining.saturating_add(1)).unwrap_or(usize::MAX).min(buf.len());
        let n = match r.read(buf.get_mut(..want).unwrap_or_default()) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("read failed: {e}")),
        };
        if n == 0 {
            break;
        }
        let n64 = len64(n);
        if n64 > remaining {
            return Err("the file is longer than the manifest says (or grew while it was being checked)".into());
        }
        remaining -= n64;
        hash.update(buf.get(..n).unwrap_or_default());
    }
    if remaining != 0 {
        return Err("the file is shorter than the manifest says (or shrank while it was being checked)".into());
    }
    Ok(hash.finish())
}

/// The build identity embedded in a binary, read from `r` in a single pass with bounded memory (what
/// `mlc_protocol::build::read_embedded` finds, but from a descriptor that is already open, so what is
/// inspected cannot be swapped for another file after it was hashed).
pub(crate) fn scan_identity<R: Read>(mut r: R, chunk: usize) -> std::io::Result<Option<mlc_protocol::BuildInfo>> {
    let mut buf = vec![0u8; chunk.max(1)];
    let mut window: Vec<u8> = Vec::new();
    loop {
        let n = match r.read(&mut buf) {
            Ok(0) => return Ok(None),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        window.extend_from_slice(buf.get(..n).unwrap_or_default());
        if let Some(info) = mlc_protocol::build::parse_embedded(&window) {
            return Ok(Some(info));
        }
        if let Some(extra) = window.len().checked_sub(IDENTITY_CARRY) {
            window.drain(..extra);
        }
    }
}

/// Open `path` without following symlinks (regular file only), check its length equals `art.size` and its
/// SHA-256 equals `art.sha256` (constant-time compare); for binaries also that the embedded identity, when
/// present, matches the manifest's `version`/`component` (§5.6). Errors: `ArtifactMismatch`.
///
/// Hardening, each with a test:
/// * the last path component is opened with `O_NOFOLLOW`, so a symlink (to anything) is refused; earlier
///   components are the caller's: pass a path under a directory only this user can write;
/// * `O_NONBLOCK`, so a FIFO planted in place of a file cannot hang the verifier on `open`; then the
///   *descriptor* is checked to be a regular file (no directories, devices, FIFOs);
/// * the length is compared before any byte is read, and never more than `size + 1` bytes are read, so
///   neither a huge `size` field nor an endless or growing file costs more than `size` bytes of work;
/// * the file must still have its length and modification time after hashing (it was not being written);
/// * the identity cross-check reads the same descriptor again (and only after the hash matched, so a hostile
///   file cannot make the scan expensive).
pub fn verify_artifact_file(path: &Path, art: &Artifact, manifest: &Manifest) -> Result<()> {
    use crate::error::ReleaseError::ArtifactMismatch;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let bad = |reason: String| ArtifactMismatch { name: plain(&art.name), reason };
    if art.size > MAX_ARTIFACT_BYTES {
        return Err(bad(format!("the manifest's size {} is over the {MAX_ARTIFACT_BYTES} byte limit", art.size)));
    }
    let mut file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path).map_err(|e| {
        if e.raw_os_error() == Some(libc::ELOOP) {
            bad(format!("{} is a symbolic link; only regular files are accepted", path.display()))
        } else {
            bad(format!("cannot open {}: {e}", path.display()))
        }
    })?;
    let meta = file.metadata().map_err(|e| bad(format!("cannot stat: {e}")))?;
    if !meta.is_file() {
        return Err(bad("not a regular file".into()));
    }
    if meta.len() != art.size {
        return Err(bad(format!("size is {} bytes, the manifest says {}", meta.len(), art.size)));
    }

    let got = hash_exact(&mut file, art.size).map_err(bad)?;
    let after = file.metadata().map_err(|e| bad(format!("cannot stat: {e}")))?;
    if after.len() != art.size || after.mtime() != meta.mtime() || after.mtime_nsec() != meta.mtime_nsec() {
        return Err(bad("the file changed while it was being checked".into()));
    }
    if !ct_eq(got.as_bytes(), art.sha256.as_bytes()) {
        return Err(bad(format!("SHA-256 is {got}, the manifest says {}", show(&art.sha256))));
    }

    if art.kind == ArtifactKind::Binary {
        file.seek(SeekFrom::Start(0)).map_err(|e| bad(format!("cannot rewind: {e}")))?;
        let identity = scan_identity((&mut file).take(art.size), READ_CHUNK).map_err(|e| bad(format!("read failed: {e}")))?;
        if let Some(id) = identity
            && (id.version != manifest.version || id.component != art.name)
        {
            return Err(bad(format!(
                "it identifies as {} {}, the manifest says {} {}",
                show(&id.component),
                show(&id.version),
                show(&art.name),
                show(&manifest.version)
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::build::{BLOB_END, BLOB_START};

    fn blob(component: &str, version: &str) -> Vec<u8> {
        format!("{BLOB_START}{{\"product\":\"malachite\",\"component\":\"{component}\",\"version\":\"{version}\",\"commit\":\"abc\",\"channel\":\"dev\",\"api\":1,\"min_peer_api\":1}}{BLOB_END}").into_bytes()
    }

    /// The scanner finds a blob wherever it falls relative to the chunk boundaries, for tiny and large chunks.
    #[test]
    fn scan_identity_finds_a_blob_across_every_chunk_boundary() {
        let blob = blob("mlcd", "9.9.9");
        for chunk in [1usize, 3, 7, 16, 17, 64, 4096, 4160, 5000, 70_000] {
            for pad in [0usize, 1, 5, 16, 17, 63, 64, 100, 4095, 4096, 4097, 9000] {
                let mut file = vec![0xAAu8; pad];
                file.extend_from_slice(&blob);
                file.extend(std::iter::repeat_n(0xBBu8, 33));
                let got = scan_identity(std::io::Cursor::new(&file), chunk).unwrap();
                assert_eq!(got.map(|i| i.version), Some("9.9.9".into()), "chunk {chunk} pad {pad}");
            }
        }
    }

    #[test]
    fn scan_identity_ignores_stray_markers_and_reports_absence() {
        let mut file = Vec::new();
        file.extend_from_slice(BLOB_START.as_bytes());
        file.extend_from_slice(b"not json");
        file.extend_from_slice(BLOB_END.as_bytes());
        file.extend_from_slice(&blob("mlc", "1.2.3"));
        let got = scan_identity(std::io::Cursor::new(&file), 5).unwrap();
        assert_eq!(got.map(|i| i.component), Some("mlc".into()));
        assert!(scan_identity(std::io::Cursor::new(b"nothing to see".to_vec()), 4).unwrap().is_none());
        assert!(scan_identity(std::io::Cursor::new(Vec::<u8>::new()), 4).unwrap().is_none());
    }

    #[test]
    fn scan_identity_agrees_with_read_embedded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bin");
        let mut file = vec![7u8; 200_000];
        file.extend_from_slice(&blob("subzero", "0.1.0"));
        file.extend_from_slice(&[9u8; 1000]);
        std::fs::write(&path, &file).unwrap();
        let a = mlc_protocol::build::read_embedded(&path).unwrap();
        let b = scan_identity(std::fs::File::open(&path).unwrap(), READ_CHUNK).unwrap().unwrap();
        assert_eq!(a, b);
    }

    /// Yields `data` in `step`-byte reads, failing with `Interrupted` before every read, then `tail` more bytes
    /// of `0x55` (a file that grew), or an error.
    struct Flaky {
        data: std::io::Cursor<Vec<u8>>,
        step: usize,
        interrupt: bool,
        tail: u64,
        fail: bool,
    }

    impl Read for Flaky {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.interrupt {
                self.interrupt = false;
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            self.interrupt = true;
            let take = buf.len().min(self.step);
            let n = self.data.read(buf.get_mut(..take).unwrap())?;
            if n > 0 {
                return Ok(n);
            }
            if self.fail {
                return Err(std::io::Error::other("disk on fire"));
            }
            let extra = self.tail.min(buf.len() as u64) as usize;
            buf[..extra].fill(0x55);
            self.tail -= extra as u64;
            Ok(extra)
        }
    }

    fn flaky(data: &[u8], step: usize, tail: u64, fail: bool) -> Flaky {
        Flaky { data: std::io::Cursor::new(data.to_vec()), step, interrupt: true, tail, fail }
    }

    #[test]
    fn hash_exact_survives_interrupts_and_short_reads() {
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        for step in [1usize, 7, 4096, 70_000] {
            let got = hash_exact(flaky(&data, step.min(10_000), 0, false), data.len() as u64).unwrap();
            assert_eq!(got, sha256_hex(&data), "step {step}");
        }
        assert_eq!(hash_exact(flaky(b"", 8, 0, false), 0).unwrap(), sha256_hex(b""));
    }

    #[test]
    fn hash_exact_refuses_a_source_that_grew_or_shrank_or_failed() {
        let data = vec![1u8; 1000];
        // Grew: one extra byte is enough to be noticed; an endless source is cut off after `size + 1` bytes.
        let grew = hash_exact(flaky(&data, 100, 1, false), 1000).unwrap_err();
        assert!(grew.contains("longer"), "{grew}");
        let endless = hash_exact(std::io::repeat(0x41), 5_000_000).unwrap_err();
        assert!(endless.contains("longer"), "{endless}");
        // Shrank.
        let shrank = hash_exact(flaky(&data[..999], 100, 0, false), 1000).unwrap_err();
        assert!(shrank.contains("shorter"), "{shrank}");
        assert!(hash_exact(std::io::empty(), 1).unwrap_err().contains("shorter"));
        // An empty file claimed to have content, and a non-empty one claimed to be empty.
        assert!(hash_exact(flaky(b"x", 1, 0, false), 0).unwrap_err().contains("longer"));
        // A failing read.
        assert!(hash_exact(flaky(&data, 100, 0, true), 2000).unwrap_err().contains("disk on fire"));
        // A huge claimed size does not allocate or loop: only the bytes that exist are read.
        assert!(hash_exact(std::io::Cursor::new(vec![0u8; 10]), u64::MAX).unwrap_err().contains("shorter"));
    }

    #[test]
    fn hex_is_lowercase_and_complete() {
        assert_eq!(hex(&[0x00, 0x0f, 0xa5, 0xff]), "000fa5ff");
        assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn ct_eq_compares_lengths_and_bytes() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"abcd"));
        assert!(!ct_eq(b"", b"a"));
        assert!(ct_eq(b"", b""));
    }
}
