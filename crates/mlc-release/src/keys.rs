//! Trusted keys, signature files and rotation statements (docs/specs/updates.md §5.3–§5.5).
//! **Owner: work package A (`rel-core`).** The data types are final; `todo!()` bodies are A's.

use crate::error::Result;
use serde::{Deserialize, Serialize};

fn one() -> u32 {
    1
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedKey {
    /// First 16 hex characters of SHA-256 of the raw public key (see [`key_id`]).
    pub keyid: String,
    /// `ed25519`.
    pub alg: String,
    /// Raw 32-byte public key, base64 (standard, padded).
    pub public: String,
    #[serde(default)]
    pub not_before_ms: u64,
    #[serde(default)]
    pub not_after_ms: Option<u64>,
    #[serde(default)]
    pub comment: String,
}

/// The set of keys that may sign releases. Embedded in every binary from `release/trusted-keys.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedKeys {
    #[serde(default = "one")]
    pub format: u32,
    /// Raised by every rotation statement.
    #[serde(default)]
    pub serial: u64,
    /// How many distinct keys must sign (1 today).
    #[serde(default = "one")]
    pub threshold: u32,
    #[serde(default)]
    pub keys: Vec<TrustedKey>,
}

impl Default for TrustedKeys {
    fn default() -> Self {
        Self { format: 1, serial: 0, threshold: 1, keys: Vec::new() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SigEntry {
    pub keyid: String,
    pub alg: String,
    /// 64-byte Ed25519 signature, base64.
    pub sig: String,
}

/// `release.json.sig` / `keys.json.sig`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignatureFile {
    #[serde(default = "one")]
    pub format: u32,
    pub signatures: Vec<SigEntry>,
}

/// `keys.json`: the complete new key set, signed by the current one (§5.5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyStatement {
    #[serde(default = "one")]
    pub format: u32,
    pub serial: u64,
    pub issued_ms: u64,
    #[serde(default = "one")]
    pub threshold: u32,
    pub keys: Vec<TrustedKey>,
}

/// First 16 hex characters of SHA-256 of the raw public key.
pub fn key_id(_public: &[u8; 32]) -> String {
    todo!("work package A")
}

impl TrustedKeys {
    /// The set compiled into this binary (`release/trusted-keys.json`). A malformed embedded file yields the
    /// empty set (and an error log) rather than a panic; a test keeps the shipped file valid.
    pub fn embedded() -> &'static TrustedKeys {
        static EMBEDDED: std::sync::OnceLock<TrustedKeys> = std::sync::OnceLock::new();
        EMBEDDED.get_or_init(|| {
            serde_json::from_str(include_str!("../../../release/trusted-keys.json")).unwrap_or_else(|e| {
                tracing::error!("release/trusted-keys.json is not valid, no release key is trusted: {e}");
                TrustedKeys::default()
            })
        })
    }

    pub fn parse(bytes: &[u8]) -> Result<TrustedKeys> {
        Ok(serde_json::from_slice(bytes)?)
    }

    /// Whichever of the embedded and the stored (rotated) set has the higher `serial`; embedded wins ties (§5.5).
    pub fn effective(_embedded: &TrustedKeys, _stored: Option<&TrustedKeys>) -> TrustedKeys {
        todo!("work package A")
    }

    /// Keys usable at `now_ms` (`not_before_ms <= now < not_after_ms`, a supported `alg`, a well-formed `public`
    /// whose `keyid` matches).
    pub fn usable(&self, _now_ms: u64) -> Vec<&TrustedKey> {
        todo!("work package A")
    }
}
