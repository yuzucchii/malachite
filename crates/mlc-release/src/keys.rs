//! Trusted keys, signature files and rotation statements (docs/specs/updates.md §5.3–§5.5).
//! **Owner: work package A (`rel-core`).** The data types are final.
//!
//! A key is *usable* only if every part of it checks out: the algorithm is the one supported (`ed25519`), the
//! `public` field is canonical padded base64 of exactly 32 bytes, its `keyid` really is the hash of those
//! bytes (a key cannot be filed under another key's id), and `now` lies inside its validity window. Anything
//! else is skipped, never an error and never trusted.

use crate::error::{ReleaseError, Result};
use crate::manifest::{is_json_object, len64, show};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};

/// The only signature algorithm.
pub const ALG_ED25519: &str = "ed25519";
/// Largest `trusted-keys.json` / `keys.json` read from outside the binary.
pub const MAX_KEYS_BYTES: usize = 256 << 10;
/// Most keys in one set (a rotation statement with more is refused).
pub const MAX_KEYS: usize = 64;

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
pub fn key_id(public: &[u8; 32]) -> String {
    let mut id = crate::verify::sha256_hex(public);
    id.truncate(16);
    id
}

/// The `y` coordinates (little endian, sign bit cleared) of the eight points of order dividing 8 on the Ed25519
/// curve: the identity (`y = 1`), `y = -1`, the two of `y = 0` and the four of order 8. Under any of them the
/// verification equation `[S]B = R + [k]A` can be met without the secret key (for the identity, `R = identity,
/// S = 0` verifies for every message), so such a key must never be trusted.
const SMALL_ORDER_Y: [[u8; 32]; 5] = [
    [0; 32],
    {
        let mut y = [0u8; 32];
        y[0] = 1;
        y
    },
    [
        0x26, 0xe8, 0x95, 0x8f, 0xc2, 0xb2, 0x27, 0xb0, 0x45, 0xc3, 0xf4, 0x89, 0xf2, 0xef, 0x98, 0xf0, 0xd5, 0xdf, 0xac, 0x05, 0xd3, 0xc6, 0x33, 0x39, 0xb1, 0x38, 0x02, 0x88, 0x6d, 0x53,
        0xfc, 0x05,
    ],
    [
        0xc7, 0x17, 0x6a, 0x70, 0x3d, 0x4d, 0xd8, 0x4f, 0xba, 0x3c, 0x0b, 0x76, 0x0d, 0x10, 0x67, 0x0f, 0x2a, 0x20, 0x53, 0xfa, 0x2c, 0x39, 0xcc, 0xc6, 0x4e, 0xc7, 0xfd, 0x77, 0x92, 0xac,
        0x03, 0x7a,
    ],
    {
        let mut y = [0xffu8; 32];
        y[0] = 0xec;
        y[31] = 0x7f;
        y
    },
];

/// A public key that must not be trusted: a small-order point, or an encoding whose `y` is not below the field
/// prime `2^255 - 19` (a non-canonical spelling of another point).
fn is_degenerate_point(public: &[u8; 32]) -> bool {
    let mut y = *public;
    y[31] &= 0x7f;
    let non_canonical = y[31] == 0x7f && y[1..31].iter().all(|&b| b == 0xff) && y[0] >= 0xed;
    non_canonical || SMALL_ORDER_Y.contains(&y)
}

impl TrustedKey {
    /// The raw public key if this entry is well formed: a supported `alg`, canonical base64 of exactly 32
    /// bytes, and a `keyid` equal to [`key_id`] of those bytes. Says nothing about the validity window.
    pub fn public_bytes(&self) -> Option<[u8; 32]> {
        if self.alg != ALG_ED25519 {
            return None;
        }
        // 32 bytes are 44 characters of padded base64; anything else is refused before it is decoded.
        if self.public.len() != 44 {
            return None;
        }
        let raw = B64.decode(self.public.as_bytes()).ok()?;
        let public: [u8; 32] = raw.try_into().ok()?;
        if is_degenerate_point(&public) {
            return None;
        }
        (key_id(&public) == self.keyid).then_some(public)
    }

    /// `not_before_ms <= now < not_after_ms`.
    pub fn valid_at(&self, now_ms: u64) -> bool {
        self.not_before_ms <= now_ms && self.not_after_ms.is_none_or(|end| now_ms < end)
    }
}

impl TrustedKeys {
    /// The set compiled into this binary (`release/trusted-keys.json`). A malformed embedded file yields the
    /// empty set (and an error log) rather than a panic; a test keeps the shipped file valid.
    pub fn embedded() -> &'static TrustedKeys {
        static EMBEDDED: std::sync::OnceLock<TrustedKeys> = std::sync::OnceLock::new();
        EMBEDDED.get_or_init(|| {
            TrustedKeys::parse(include_str!("../../../release/trusted-keys.json").as_bytes()).unwrap_or_else(|e| {
                tracing::error!("release/trusted-keys.json is not valid, no release key is trusted: {e}");
                TrustedKeys::default()
            })
        })
    }

    /// Parse a key set read from disk (the stored, rotated copy). Size-capped; an unknown `format` is
    /// refused rather than half understood. Individual malformed keys are *kept* here and skipped by
    /// [`TrustedKeys::usable`], so a damaged entry never takes the good ones down with it.
    pub fn parse(bytes: &[u8]) -> Result<TrustedKeys> {
        if bytes.len() > MAX_KEYS_BYTES {
            return Err(ReleaseError::TooLarge { what: "the key set".into(), size: len64(bytes.len()), limit: len64(MAX_KEYS_BYTES) });
        }
        if !is_json_object(bytes) {
            return Err(ReleaseError::BadKeys("not a key set: it is not a JSON object".into()));
        }
        let keys: TrustedKeys = serde_json::from_slice(bytes).map_err(|e| ReleaseError::BadKeys(format!("not a key set: {e}")))?;
        if keys.format != 1 {
            return Err(ReleaseError::BadKeys(format!("key set format {} is not understood", keys.format)));
        }
        Ok(keys)
    }

    /// Whichever of the embedded and the stored (rotated) set has the higher `serial`; embedded wins ties (§5.5).
    pub fn effective(embedded: &TrustedKeys, stored: Option<&TrustedKeys>) -> TrustedKeys {
        match stored {
            Some(stored) if stored.serial > embedded.serial => stored.clone(),
            _ => embedded.clone(),
        }
    }

    /// Keys usable at `now_ms` (`not_before_ms <= now < not_after_ms`, a supported `alg`, a well-formed `public`
    /// whose `keyid` matches). A `keyid` listed twice is returned once (the first entry).
    pub fn usable(&self, now_ms: u64) -> Vec<&TrustedKey> {
        let mut seen: Vec<&str> = Vec::new();
        let mut out = Vec::new();
        for key in &self.keys {
            if key.valid_at(now_ms) && key.public_bytes().is_some() && !seen.contains(&key.keyid.as_str()) {
                seen.push(&key.keyid);
                out.push(key);
            }
        }
        out
    }

    /// How many distinct keys must sign: the declared threshold, but never less than 1 (a threshold of 0 would
    /// accept a signature file with no signatures at all).
    pub fn required(&self) -> usize {
        usize::try_from(self.threshold).unwrap_or(usize::MAX).max(1)
    }
}

impl KeyStatement {
    /// §5.5 shape rules for a *new* key set, applied before a statement is accepted: format 1, between 1 and
    /// [`MAX_KEYS`] keys, every key well formed (so the set cannot be a trap that nobody can sign with), unique
    /// key ids, and `1 <= threshold <= keys`. An empty set is refused here: it would end updates for good, and
    /// "no keys" is expressed by *not* shipping any, not by a signed statement.
    pub fn check_shape(&self) -> Result<()> {
        let bad = |why: String| ReleaseError::BadKeys(why);
        if self.format != 1 {
            return Err(bad(format!("key statement format {} is not understood", self.format)));
        }
        if self.keys.is_empty() || self.keys.len() > MAX_KEYS {
            return Err(bad(format!("a key statement lists 1 to {MAX_KEYS} keys, this one lists {}", self.keys.len())));
        }
        let mut ids: Vec<&str> = Vec::new();
        for key in &self.keys {
            if key.public_bytes().is_none() {
                return Err(bad(format!("key {} is malformed (alg, public key and keyid must agree)", show(&key.keyid))));
            }
            if ids.contains(&key.keyid.as_str()) {
                return Err(bad(format!("key {} is listed twice", show(&key.keyid))));
            }
            ids.push(&key.keyid);
        }
        let threshold = usize::try_from(self.threshold).unwrap_or(usize::MAX);
        if threshold == 0 || threshold > self.keys.len() {
            return Err(bad(format!("threshold {} does not fit {} keys", self.threshold, self.keys.len())));
        }
        Ok(())
    }

    /// A set nobody can sign with is a trap: once stored it would replace the old keys, every manifest would fail
    /// and no corrective statement could ever be signed. So a statement is only acceptable when at least
    /// `threshold` distinct keys of the new set are usable at `now_ms` (inside their window, well formed).
    /// Run after [`KeyStatement::check_shape`].
    pub fn check_can_sign(&self, now_ms: u64) -> Result<()> {
        let set = TrustedKeys { format: 1, serial: self.serial, threshold: self.threshold, keys: self.keys.clone() };
        let usable = set.usable(now_ms).len();
        if usable < set.required() {
            return Err(ReleaseError::BadKeys(format!(
                "the new key set needs {} signing key(s) but only {usable} of its {} keys can sign right now (check their validity windows)",
                set.required(),
                self.keys.len()
            )));
        }
        Ok(())
    }

    /// The key set this statement installs.
    pub fn into_trusted(self) -> TrustedKeys {
        TrustedKeys { format: 1, serial: self.serial, threshold: self.threshold, keys: self.keys }
    }
}
