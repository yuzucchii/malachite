//! Shared fixtures of the `core_*` tests (work package A): keys made with ring directly, signature files,
//! a valid manifest, a verification context.
#![allow(dead_code)]

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use mlc_release::keys::{KeyStatement, SigEntry, SignatureFile, TrustedKey, TrustedKeys, key_id};
use mlc_release::manifest::{Artifact, ArtifactKind, BINARIES, Manifest};
use mlc_release::verify::{VerifyContext, sha256_hex};
use ring::signature::{Ed25519KeyPair, KeyPair};

/// "Now" of every test: 2001-09-09, far from 0 and from `u64::MAX`.
pub const NOW: u64 = 1_000_000_000_000;
pub const HOUR: u64 = 3_600_000;
pub const DAY: u64 = 24 * HOUR;
pub const PLATFORM: &str = "macos-aarch64";

/// An Ed25519 key pair made with ring.
pub struct Signer {
    pair: Ed25519KeyPair,
    pub public: [u8; 32],
    pub keyid: String,
}

impl Signer {
    pub fn new() -> Self {
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("generate");
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("parse pkcs8");
        let mut public = [0u8; 32];
        public.copy_from_slice(pair.public_key().as_ref());
        let keyid = key_id(&public);
        Self { pair, public, keyid }
    }

    /// Raw signature bytes.
    pub fn sign_raw(&self, bytes: &[u8]) -> Vec<u8> {
        self.pair.sign(bytes).as_ref().to_vec()
    }

    /// Base64 signature.
    pub fn sign(&self, bytes: &[u8]) -> String {
        B64.encode(self.sign_raw(bytes))
    }

    /// A signature-file entry over `bytes`.
    pub fn entry(&self, bytes: &[u8]) -> SigEntry {
        SigEntry { keyid: self.keyid.clone(), alg: "ed25519".into(), sig: self.sign(bytes) }
    }

    /// The set entry for this key, valid from the epoch with no end.
    pub fn trusted(&self) -> TrustedKey {
        self.trusted_between(0, None)
    }

    pub fn trusted_between(&self, not_before_ms: u64, not_after_ms: Option<u64>) -> TrustedKey {
        TrustedKey {
            keyid: self.keyid.clone(),
            alg: "ed25519".into(),
            public: B64.encode(self.public),
            not_before_ms,
            not_after_ms,
            comment: "test".into(),
        }
    }
}

pub fn keys_of(signers: &[&Signer]) -> TrustedKeys {
    keys_with(signers, 1, 1)
}

pub fn keys_with(signers: &[&Signer], serial: u64, threshold: u32) -> TrustedKeys {
    TrustedKeys { format: 1, serial, threshold, keys: signers.iter().map(|s| s.trusted()).collect() }
}

/// The JSON of a signature file with these entries.
pub fn sig_json(entries: Vec<SigEntry>) -> Vec<u8> {
    serde_json::to_vec(&SignatureFile { format: 1, signatures: entries }).unwrap()
}

/// A signature file with one entry by `signer` over `bytes`.
pub fn sig_of(signer: &Signer, bytes: &[u8]) -> Vec<u8> {
    sig_json(vec![signer.entry(bytes)])
}

/// A valid manifest of version `version`, published an hour before [`NOW`], expiring in 30 days.
pub fn manifest(version: &str) -> Manifest {
    let mut artifacts: Vec<Artifact> = BINARIES
        .iter()
        .map(|name| Artifact {
            name: (*name).into(),
            kind: ArtifactKind::Binary,
            path: format!("bin/{name}"),
            size: 1000,
            sha256: sha256_hex(name.as_bytes()),
            mode: 0o755,
            url: None,
        })
        .collect();
    artifacts.push(Artifact {
        name: "defaults/widgets/hello.kdl".into(),
        kind: ArtifactKind::Asset,
        path: "assets/defaults/widgets/hello.kdl".into(),
        size: 42,
        sha256: sha256_hex(b"hello"),
        mode: 0o644,
        url: Some("https://cdn.example.com/malachite/hello.kdl".into()),
    });
    Manifest {
        format: 1,
        product: "malachite".into(),
        channel: "stable".into(),
        platform: PLATFORM.into(),
        version: version.into(),
        commit: "a1b2c3d4e5f6".into(),
        published_ms: NOW - HOUR,
        expires_ms: NOW + 30 * DAY,
        api: 1,
        min_peer_api: 1,
        store_schema: 4,
        min_updater: Some("0.1.0".into()),
        notes: "notes".into(),
        artifacts,
    }
}

pub fn valid_manifest() -> Manifest {
    manifest("0.3.0")
}

pub fn bytes_of(m: &Manifest) -> Vec<u8> {
    serde_json::to_vec(m).unwrap()
}

pub fn parse_err(m: &Manifest) -> String {
    match Manifest::parse(&bytes_of(m)) {
        Ok(_) => panic!("expected a refusal, but the manifest was accepted: {m:?}"),
        Err(e) => e.to_string(),
    }
}

/// A context for [`NOW`], the `macos-aarch64` platform, the `stable` channel, updater 0.1.0, installed 0.2.0.
pub fn ctx() -> VerifyContext {
    let mut c = VerifyContext::new(NOW, PLATFORM, "stable", semver::Version::new(0, 1, 0));
    c.installed = Some(semver::Version::new(0, 2, 0));
    c
}

pub fn ver(s: &str) -> semver::Version {
    semver::Version::parse(s).unwrap()
}

/// Signed manifest: `(manifest bytes, signature file bytes)`.
pub fn signed(signer: &Signer, m: &Manifest) -> (Vec<u8>, Vec<u8>) {
    let bytes = bytes_of(m);
    let sig = sig_of(signer, &bytes);
    (bytes, sig)
}

/// A rotation statement installing `keys` as serial `serial`, signed by `signer`: `(bytes, signature)`.
pub fn statement(signer: &Signer, serial: u64, issued_ms: u64, keys: &[&Signer]) -> (Vec<u8>, Vec<u8>) {
    let st = KeyStatement { format: 1, serial, issued_ms, threshold: 1, keys: keys.iter().map(|s| s.trusted()).collect() };
    let bytes = serde_json::to_vec(&st).unwrap();
    let sig = sig_of(signer, &bytes);
    (bytes, sig)
}
