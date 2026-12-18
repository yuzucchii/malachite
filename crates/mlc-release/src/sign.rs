//! Maintainer tooling: keys, manifests, signatures (docs/specs/updates.md §13). **Owner: work package I
//! (`rel-tool`).** Types final; `todo!()` bodies are I's. Feature `sign`.

use crate::error::Result;
use crate::manifest::Manifest;
use std::path::Path;

/// A freshly generated Ed25519 key pair.
pub struct KeyPair {
    /// PKCS#8 v2 document, base64 (what the secret-key file holds).
    pub secret_pkcs8_b64: String,
    /// Raw 32-byte public key.
    pub public: [u8; 32],
}

pub fn generate_keypair() -> Result<KeyPair> {
    todo!("work package I")
}

/// Sign `bytes` with the PKCS#8 secret, producing the JSON of a `SignatureFile` with one entry.
pub fn sign_bytes(_secret_pkcs8_b64: &str, _bytes: &[u8]) -> Result<Vec<u8>> {
    todo!("work package I")
}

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

/// Build a manifest from `bin_dir` (the five binaries) and `assets_dir` (optional): sizes, SHA-256, modes;
/// `api`/`min_peer_api` read from the binaries' embedded identities; refuses binaries that disagree.
pub fn build_manifest(_bin_dir: &Path, _assets_dir: Option<&Path>, _params: &ManifestParams) -> Result<Manifest> {
    todo!("work package I")
}
