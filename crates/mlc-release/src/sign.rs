//! Maintainer tooling: keys, manifests, signatures (docs/specs/updates.md §13). Feature `sign`; used by the
//! `mlc-release` binary and by nothing that ships inside the app.
//!
//! What this module guarantees, and why:
//!
//! * **The secret key never leaves the secret file.** [`KeyPair`] has no `Debug`, no error in this module
//!   mentions key material (ring's errors carry none), and [`write_secret_file`] creates the file with
//!   `O_EXCL | 0600` in one step: it cannot overwrite a key, follow a planted symlink, or be readable by others
//!   even for an instant.
//! * **A manifest is only built from binaries that belong together.** All five must agree on product, version,
//!   commit, channel, `api` and `min_peer_api` (read from the identity embedded in each file, never by running
//!   it), and must match the release being declared. A half-rebuilt `target/release` is refused instead of
//!   published.
//! * **Everything written is read back by the same code the updater runs.** The manifest builder ends with
//!   `Manifest::validate`; [`sign_with`] verifies its own signatures before returning them.
//! * **Files are replaced atomically** ([`write_atomic`]): a crash leaves the old file or the new one.

use crate::error::{ReleaseError, Result};
use crate::keys::{ALG_ED25519, KeyStatement, MAX_KEYS_BYTES, SigEntry, SignatureFile, TrustedKey, TrustedKeys, key_id};
use crate::manifest::{
    Artifact, ArtifactKind, BINARIES, FORMAT, MAX_ARTIFACT_BYTES, MAX_ARTIFACTS, Manifest, PRODUCT, check_artifact_path,
};
use crate::verify::{Sha256Stream, scan_identity, sha256_hex, verify_signature};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use mlc_protocol::BuildInfo;
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// Largest secret-key file read (the real one is about 120 bytes).
const MAX_SECRET_FILE: u64 = 8 << 10;
/// Deepest directory nesting walked under the assets directory.
const MAX_ASSET_DEPTH: usize = 16;

fn other(msg: impl Into<String>) -> ReleaseError {
    ReleaseError::Other(msg.into())
}

/// A freshly generated Ed25519 key pair.
pub struct KeyPair {
    /// PKCS#8 v2 document, base64 (what the secret-key file holds).
    pub secret_pkcs8_b64: String,
    /// Raw 32-byte public key.
    pub public: [u8; 32],
}

pub fn generate_keypair() -> Result<KeyPair> {
    let rng = SystemRandom::new();
    let doc = Ed25519KeyPair::generate_pkcs8(&rng).map_err(|_| other("the system random number generator failed: no key was generated"))?;
    let pair = Ed25519KeyPair::from_pkcs8(doc.as_ref()).map_err(|_| other("the generated key could not be read back (this is a bug)"))?;
    let public: [u8; 32] = pair.public_key().as_ref().try_into().map_err(|_| other("unexpected public key length (this is a bug)"))?;
    Ok(KeyPair { secret_pkcs8_b64: B64.encode(doc.as_ref()), public })
}

fn load_pair(secret_pkcs8_b64: &str) -> Result<Ed25519KeyPair> {
    let der = B64.decode(secret_pkcs8_b64.trim().as_bytes()).map_err(|_| other("the secret key is not base64 text"))?;
    Ed25519KeyPair::from_pkcs8(&der).map_err(|_| other("this is not an Ed25519 release secret key (it must be the file `mlc-release keygen` wrote)"))
}

/// The public half of a secret key.
pub fn public_of_secret(secret_pkcs8_b64: &str) -> Result<[u8; 32]> {
    let pair = load_pair(secret_pkcs8_b64)?;
    pair.public_key().as_ref().try_into().map_err(|_| other("unexpected public key length (this is a bug)"))
}

/// Sign `bytes` with the PKCS#8 secret, producing the JSON of a `SignatureFile` with one entry.
pub fn sign_bytes(secret_pkcs8_b64: &str, bytes: &[u8]) -> Result<Vec<u8>> {
    let pair = load_pair(secret_pkcs8_b64)?;
    let public: [u8; 32] = pair.public_key().as_ref().try_into().map_err(|_| other("unexpected public key length (this is a bug)"))?;
    let entry = SigEntry { keyid: key_id(&public), alg: ALG_ED25519.into(), sig: B64.encode(pair.sign(bytes).as_ref()) };
    signature_json(&SignatureFile { format: 1, signatures: vec![entry] })
}

fn signature_json(file: &SignatureFile) -> Result<Vec<u8>> {
    let mut out = serde_json::to_vec_pretty(file)?;
    out.push(b'\n');
    Ok(out)
}

/// Combine signature files (one per key) into one, in order, keeping the first entry of each `keyid`.
pub fn merge_signatures(files: &[Vec<u8>]) -> Result<Vec<u8>> {
    let mut merged: Vec<SigEntry> = Vec::new();
    for bytes in files {
        let file: SignatureFile = serde_json::from_slice(bytes)?;
        for entry in file.signatures {
            if !merged.iter().any(|e| e.keyid == entry.keyid) {
                merged.push(entry);
            }
        }
    }
    signature_json(&SignatureFile { format: 1, signatures: merged })
}

/// Sign `bytes` with every secret in `secrets` (a threshold above 1 needs several) and check the result with
/// the verifier the updater uses before handing it back: a signature that would not verify is never written.
pub fn sign_with(secrets: &[&str], bytes: &[u8]) -> Result<Vec<u8>> {
    if secrets.is_empty() {
        return Err(other("no signing key was given"));
    }
    let mut files = Vec::new();
    let mut keys = Vec::new();
    for secret in secrets {
        let entry = trusted_entry(&public_of_secret(secret)?, "", 0, None);
        if keys.iter().any(|k: &TrustedKey| k.keyid == entry.keyid) {
            return Err(other(format!("the key {} was given twice: a key counts once toward the threshold", entry.keyid)));
        }
        files.push(sign_bytes(secret, bytes)?);
        keys.push(entry);
    }
    let merged = merge_signatures(&files)?;
    let need = u32::try_from(keys.len()).unwrap_or(u32::MAX);
    let own = TrustedKeys { format: 1, serial: 0, threshold: need, keys };
    // `now` only has to fall inside the window of the freshly built entries (`not_before_ms` 0, no end).
    verify_signature(&own, bytes, &merged, 1).map_err(|e| other(format!("the fresh signature did not verify (this is a bug): {e}")))?;
    Ok(merged)
}

/// 64 lowercase hex characters: SHA-256 of the raw public key. The key id is the first 16 of them.
pub fn fingerprint(public: &[u8; 32]) -> String {
    sha256_hex(public)
}

/// [`fingerprint`] in groups of 8 separated by spaces, for reading aloud or comparing by eye.
pub fn fingerprint_spaced(public: &[u8; 32]) -> String {
    let flat = fingerprint(public);
    flat.as_bytes().chunks(8).map(|c| String::from_utf8_lossy(c).into_owned()).collect::<Vec<_>>().join(" ")
}

/// A `trusted-keys.json` entry for `public`.
pub fn trusted_entry(public: &[u8; 32], comment: &str, not_before_ms: u64, not_after_ms: Option<u64>) -> TrustedKey {
    TrustedKey {
        keyid: key_id(public),
        alg: ALG_ED25519.into(),
        public: B64.encode(public),
        not_before_ms,
        not_after_ms,
        comment: comment.into(),
    }
}

// ───────────────────────────────────────── files ─────────────────────────────────────────

/// Read at most `limit` bytes of `path`; a longer file is an error (never half-read).
pub fn read_bounded(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let file = std::fs::File::open(path).map_err(|e| other(format!("cannot read {}: {e}", path.display())))?;
    let mut buf = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut buf).map_err(|e| other(format!("cannot read {}: {e}", path.display())))?;
    if u64::try_from(buf.len()).unwrap_or(u64::MAX) > limit {
        return Err(ReleaseError::TooLarge { what: path.display().to_string(), size: limit.saturating_add(1), limit });
    }
    Ok(buf)
}

/// Write `bytes` to `path` atomically: a temporary file in the same directory (created exclusively, `mode`),
/// fsync, rename, fsync of the directory. A crash leaves the old file or the new one, never a torn file.
pub fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let name = path.file_name().ok_or_else(|| other(format!("{} is not a file path", path.display())))?.to_string_lossy().into_owned();
    let tmp = dir.join(format!(".{name}.tmp-{}", std::process::id()));
    let result = (|| -> std::io::Result<()> {
        // A stale temporary of a crashed run of this very process id is removed first; create_new then refuses
        // anything that appeared in the meantime (a symlink included).
        let _ = std::fs::remove_file(&tmp);
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)?;
        if let Ok(d) = std::fs::File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(other(format!("cannot write {}: {e}", path.display())));
    }
    Ok(())
}

/// Create the secret-key file: `O_EXCL`, mode 0600 from the first instant, content = the base64 PKCS#8 plus a
/// newline. Refuses to overwrite anything (an existing file, or a symlink at that name). A parent directory
/// that does not exist is created with mode 0700.
pub fn write_secret_file(path: &Path, pair: &KeyPair) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(parent).map_err(|e| other(format!("cannot create {}: {e}", parent.display())))?;
    }
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            other(format!("{} already exists: refusing to overwrite a key (choose another --out, or move the old file away on purpose)", path.display()))
        } else {
            other(format!("cannot create {}: {e}", path.display()))
        }
    })?;
    let written = f.write_all(pair.secret_pkcs8_b64.as_bytes()).and_then(|()| f.write_all(b"\n")).and_then(|()| f.sync_all());
    if let Err(e) = written {
        // A half-written secret is useless and must not linger.
        let _ = std::fs::remove_file(path);
        return Err(other(format!("cannot write {}: {e}", path.display())));
    }
    Ok(())
}

/// A secret key as read from its file.
pub struct SecretFile {
    /// base64 PKCS#8, validated.
    pub secret_pkcs8_b64: String,
    /// The file is readable by group or others: the caller should warn.
    pub loose_permissions: bool,
}

/// Read and validate a secret-key file (bounded; the content is checked to be an Ed25519 PKCS#8 key).
pub fn read_secret_file(path: &Path) -> Result<SecretFile> {
    let bytes = read_bounded(path, MAX_SECRET_FILE)?;
    let text = std::str::from_utf8(&bytes).map_err(|_| other(format!("{} is not a secret key file", path.display())))?.trim().to_owned();
    load_pair(&text).map_err(|e| other(format!("{}: {e}", path.display())))?;
    let mode = std::fs::metadata(path).map(|m| m.mode()).unwrap_or(0);
    Ok(SecretFile { secret_pkcs8_b64: text, loose_permissions: mode & 0o077 != 0 })
}

/// Parse a key-set file (size-capped).
pub fn read_trusted_file(path: &Path) -> Result<TrustedKeys> {
    let bytes = read_bounded(path, u64::try_from(MAX_KEYS_BYTES).unwrap_or(u64::MAX))?;
    TrustedKeys::parse(&bytes)
}

/// Pretty JSON of a key set, newline-terminated (the shape of `release/trusted-keys.json`).
pub fn trusted_bytes(keys: &TrustedKeys) -> Result<Vec<u8>> {
    let mut out = serde_json::to_vec_pretty(keys)?;
    out.push(b'\n');
    Ok(out)
}

/// Add `entry` to the key set in the file at `path`: refuses a keyid that is already listed, bumps `serial`
/// by one, and replaces the file atomically (its permission bits are kept). Returns the new set. A symlink is
/// refused (renaming over it would replace the link, not the file it points to): pass the real path.
pub fn append_trusted(path: &Path, entry: TrustedKey) -> Result<TrustedKeys> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| other(format!("cannot read {}: {e}", path.display())))?;
    if meta.file_type().is_symlink() {
        return Err(other(format!("{} is a symbolic link: pass the real path", path.display())));
    }
    let mut keys = read_trusted_file(path)?;
    if keys.keys.iter().any(|k| k.keyid == entry.keyid) {
        return Err(other(format!("key {} is already in {}", entry.keyid, path.display())));
    }
    keys.keys.push(entry);
    keys.serial = keys.serial.checked_add(1).ok_or_else(|| other("the key set serial is at its maximum"))?;
    write_atomic(path, &trusted_bytes(&keys)?, meta.mode() & 0o777)?;
    Ok(keys)
}

/// The statement for a rotation: the complete new set, issued at `issued_ms` (§5.5).
pub fn key_statement(new_set: &TrustedKeys, issued_ms: u64) -> KeyStatement {
    KeyStatement { format: 1, serial: new_set.serial, issued_ms, threshold: new_set.threshold, keys: new_set.keys.clone() }
}

/// Pretty JSON of a statement, newline-terminated (this exact text is what gets signed).
pub fn statement_bytes(statement: &KeyStatement) -> Result<Vec<u8>> {
    let mut out = serde_json::to_vec_pretty(statement)?;
    out.push(b'\n');
    Ok(out)
}

// ───────────────────────────────────────── manifest ─────────────────────────────────────────

/// Parameters of a manifest build.
#[derive(Clone, Debug)]
pub struct ManifestParams {
    pub channel: String,
    pub platform: String,
    pub version: String,
    pub commit: String,
    pub notes: String,
    pub published_ms: u64,
    pub expires_ms: u64,
    pub store_schema: u32,
}

/// Pretty JSON of a manifest, newline-terminated. These exact bytes are what `sign` signs and what the feed
/// serves; nothing may re-serialise them afterwards.
pub fn manifest_bytes(manifest: &Manifest) -> Result<Vec<u8>> {
    let mut out = serde_json::to_vec_pretty(manifest)?;
    out.push(b'\n');
    Ok(out)
}

/// Hash `path` (a regular file, not a symlink) and read its embedded identity from the same descriptor.
/// `None` for the identity means the file carries no blob.
fn hash_and_identity(path: &Path, name: &str) -> Result<(u64, String, Option<BuildInfo>)> {
    let bad = |reason: String| ReleaseError::ArtifactMismatch { name: name.into(), reason };
    let mut file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            bad(format!("{} does not exist (build it first: cargo build --release)", path.display()))
        } else if e.raw_os_error() == Some(libc::ELOOP) {
            bad(format!("{} is a symbolic link: release files must be regular files", path.display()))
        } else {
            bad(format!("cannot open {}: {e}", path.display()))
        }
    })?;
    let before = file.metadata().map_err(|e| bad(format!("cannot stat {}: {e}", path.display())))?;
    if !before.is_file() {
        return Err(bad(format!("{} is not a regular file", path.display())));
    }
    if before.len() > MAX_ARTIFACT_BYTES {
        return Err(bad(format!("{} is {} bytes, over the {MAX_ARTIFACT_BYTES} byte limit", path.display(), before.len())));
    }
    let mut hash = Sha256Stream::new();
    let mut buf = vec![0u8; 1 << 16];
    let mut total: u64 = 0;
    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(bad(format!("cannot read {}: {e}", path.display()))),
        };
        hash.update(buf.get(..n).unwrap_or_default());
        total = total.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
        if total > MAX_ARTIFACT_BYTES {
            return Err(bad(format!("{} grew past the {MAX_ARTIFACT_BYTES} byte limit while it was read", path.display())));
        }
    }
    let digest = hash.finish();
    let identity = if name_is_binary(name) {
        file.seek(SeekFrom::Start(0)).map_err(|e| bad(format!("cannot rewind {}: {e}", path.display())))?;
        scan_identity(&mut file, 1 << 20).map_err(|e| bad(format!("cannot read {}: {e}", path.display())))?
    } else {
        None
    };
    // A file that changed while it was read (a build still writing it) would give a digest of nothing real.
    let after = file.metadata().map_err(|e| bad(format!("cannot stat {}: {e}", path.display())))?;
    if after.len() != total || after.mtime() != before.mtime() || after.mtime_nsec() != before.mtime_nsec() {
        return Err(bad(format!("{} changed while it was being hashed: wait for the build to finish", path.display())));
    }
    Ok((total, digest, identity))
}

fn name_is_binary(name: &str) -> bool {
    BINARIES.contains(&name)
}

/// What the five binaries say about themselves, once they all agree.
struct Agreed {
    version: String,
    commit: String,
    api: u32,
    min_peer_api: u32,
}

/// Build a manifest from `bin_dir` (the five binaries) and `assets_dir` (optional): sizes, SHA-256, modes;
/// `api`/`min_peer_api` read from the binaries' embedded identities; refuses binaries that disagree.
pub fn build_manifest(bin_dir: &Path, assets_dir: Option<&Path>, params: &ManifestParams) -> Result<Manifest> {
    if params.expires_ms <= params.published_ms {
        return Err(other(format!(
            "the manifest would expire ({}) no later than it is published ({}): pick a later expiry",
            params.expires_ms, params.published_ms
        )));
    }
    let mut artifacts: Vec<Artifact> = Vec::new();
    let mut identities: Vec<(&str, BuildInfo)> = Vec::new();
    for name in BINARIES {
        let path = bin_dir.join(name);
        let (size, sha256, identity) = hash_and_identity(&path, name)?;
        let info = identity.ok_or_else(|| ReleaseError::ArtifactMismatch {
            name: name.into(),
            reason: format!("{} has no embedded build identity: it was not built from this tree (every binary must carry `embed_build_info!`)", path.display()),
        })?;
        if info.component != name {
            return Err(ReleaseError::ArtifactMismatch {
                name: name.into(),
                reason: format!("{} says it is component {:?}, not {name:?}: the wrong file is in the bin directory", path.display(), info.component),
            });
        }
        if info.product != PRODUCT {
            return Err(ReleaseError::ArtifactMismatch { name: name.into(), reason: format!("it belongs to product {:?}, not {PRODUCT:?}", info.product) });
        }
        artifacts.push(Artifact { name: name.into(), kind: ArtifactKind::Binary, path: format!("bin/{name}"), size, sha256, mode: 0o755, url: None });
        identities.push((name, info));
    }
    let agreed = agree(&identities, params)?;

    if let Some(dir) = assets_dir {
        let mut found: Vec<(String, PathBuf)> = Vec::new();
        walk_assets(dir, "", 0, &mut found)?;
        found.sort_by(|a, b| a.0.cmp(&b.0));
        if found.len().saturating_add(artifacts.len()) > MAX_ARTIFACTS {
            return Err(other(format!("{} assets plus the binaries are more than the {MAX_ARTIFACTS} artifacts a manifest may list", found.len())));
        }
        for (rel, path) in found {
            let manifest_path = format!("assets/{rel}");
            check_artifact_path(&manifest_path).map_err(|e| other(format!("asset {rel}: {e}; rename it")))?;
            let (size, sha256, _) = hash_and_identity(&path, &rel)?;
            artifacts.push(Artifact { name: rel, kind: ArtifactKind::Asset, path: manifest_path, size, sha256, mode: 0o644, url: None });
        }
    }

    let manifest = Manifest {
        format: FORMAT,
        product: PRODUCT.into(),
        channel: params.channel.clone(),
        platform: params.platform.clone(),
        version: agreed.version,
        commit: agreed.commit,
        published_ms: params.published_ms,
        expires_ms: params.expires_ms,
        api: agreed.api,
        min_peer_api: agreed.min_peer_api,
        store_schema: params.store_schema,
        min_updater: None,
        notes: params.notes.clone(),
        artifacts,
    };
    manifest.validate()?;
    Ok(manifest)
}

/// All five must say the same thing, and it must be what the caller is publishing.
fn agree(identities: &[(&str, BuildInfo)], params: &ManifestParams) -> Result<Agreed> {
    let Some((first_name, first)) = identities.first() else {
        return Err(other("no binaries"));
    };
    for (name, info) in identities {
        let diff = |field: &str, mine: String, theirs: String| {
            other(format!("the binaries do not belong together: {name} has {field} {mine}, {first_name} has {theirs}; rebuild all five from one commit with one MLC_GIT_COMMIT and MLC_CHANNEL"))
        };
        if info.version != first.version {
            return Err(diff("version", info.version.clone(), first.version.clone()));
        }
        if info.commit != first.commit {
            return Err(diff("commit", info.commit.clone(), first.commit.clone()));
        }
        if info.channel != first.channel {
            return Err(diff("channel", info.channel.clone(), first.channel.clone()));
        }
        if info.api != first.api {
            return Err(diff("api", info.api.to_string(), first.api.to_string()));
        }
        if info.min_peer_api != first.min_peer_api {
            return Err(diff("min_peer_api", info.min_peer_api.to_string(), first.min_peer_api.to_string()));
        }
    }
    let declared = |field: &str, wanted: &str, found: &str, hint: &str| {
        other(format!("the binaries are {field} {found:?} but this release is declared as {wanted:?}{hint}"))
    };
    if first.version != params.version {
        return Err(declared("version", &params.version, &first.version, " (the version comes from Cargo.toml: bump it and rebuild)"));
    }
    if first.commit != params.commit {
        let hint = if first.commit == "dev" { " (they were built without MLC_GIT_COMMIT: build with script/release.sh)" } else { " (rebuild from the commit you are releasing)" };
        return Err(declared("commit", &params.commit, &first.commit, hint));
    }
    if first.channel != params.channel {
        let hint = if first.channel == "dev" { " (they were built without MLC_CHANNEL: build with script/release.sh)" } else { " (rebuild with the right MLC_CHANNEL)" };
        return Err(declared("channel", &params.channel, &first.channel, hint));
    }
    Ok(Agreed { version: first.version.clone(), commit: first.commit.clone(), api: first.api, min_peer_api: first.min_peer_api })
}

/// Collect the regular files under `dir` (no symlink is followed; a symlink or special file is an error,
/// because silently leaving it out would publish an incomplete release). `.DS_Store` is skipped.
fn walk_assets(dir: &Path, rel: &str, depth: usize, out: &mut Vec<(String, PathBuf)>) -> Result<()> {
    if depth > MAX_ASSET_DEPTH {
        return Err(other(format!("{} is nested deeper than {MAX_ASSET_DEPTH} directories", dir.display())));
    }
    let entries = std::fs::read_dir(dir).map_err(|e| other(format!("cannot read the assets directory {}: {e}", dir.display())))?;
    for entry in entries {
        let entry = entry.map_err(|e| other(format!("cannot read {}: {e}", dir.display())))?;
        let file_name = entry.file_name();
        let name = file_name.to_str().ok_or_else(|| other(format!("{} has a file name that is not UTF-8: rename it", dir.display())))?;
        if name == ".DS_Store" {
            continue;
        }
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path).map_err(|e| other(format!("cannot stat {}: {e}", path.display())))?;
        let child = if rel.is_empty() { name.to_owned() } else { format!("{rel}/{name}") };
        let kind = meta.file_type();
        if kind.is_symlink() {
            return Err(other(format!("{} is a symbolic link: assets must be regular files", path.display())));
        } else if kind.is_dir() {
            walk_assets(&path, &child, depth + 1, out)?;
        } else if kind.is_file() {
            out.push((child, path));
            if out.len() > MAX_ARTIFACTS {
                return Err(other(format!("more than {MAX_ARTIFACTS} asset files under {}", dir.display())));
            }
        } else {
            return Err(other(format!("{} is not a regular file or directory", path.display())));
        }
    }
    Ok(())
}
