//! One error type for the crate. Every refusal is typed and its message says what a person can do.
//! Variants may be added; match with a `_` arm.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ReleaseError {
    #[error("no trusted release key is configured, so no update can be verified (remote updates stay off until the maintainer's public key is in release/trusted-keys.json)")]
    NoTrustedKeys,
    #[error("signature verification failed: {0}")]
    BadSignature(String),
    #[error("the release manifest is not valid: {0}")]
    BadManifest(String),
    #[error("the trusted key set or key statement is not valid: {0}")]
    BadKeys(String),
    /// `updates/state.json` exists but cannot be used. It is never reset automatically: forgetting the
    /// highest version seen would reopen the rollback window (§5.6 step 8).
    #[error("the update state file {path} cannot be used: {reason}. It is not reset automatically, because that would allow old releases to be installed again: fix it, or delete it if you accept that")]
    BadState { path: String, reason: String },
    #[error("{what} is too large ({size} bytes, the limit is {limit})")]
    TooLarge { what: String, size: u64, limit: u64 },
    #[error("the manifest is for {found}, this machine needs {wanted}")]
    WrongTarget { wanted: String, found: String },
    #[error("this updater ({have}) is older than the release requires ({need}): update the updater first")]
    UpdaterTooOld { need: String, have: String },
    #[error("the manifest expired {ago_s} s ago: the maintainer has to publish a fresh one")]
    Expired { ago_s: u64 },
    #[error("the manifest is dated in the future: check this computer's clock")]
    FromTheFuture,
    #[error("refusing to go back from {seen} to {offered}")]
    Rollback { seen: String, offered: String },
    #[error("{offered} is not newer than the installed {installed}")]
    NotNewer { offered: String, installed: String },
    #[error("artifact {name}: {reason}")]
    ArtifactMismatch { name: String, reason: String },
    #[error("unsafe path in the manifest: {0}")]
    BadPath(String),
    #[error("another update or activation is in progress")]
    Locked,
    #[error("release {0} was not found")]
    NotFound(String),
    #[error("the release would lower the database schema ({release} < {database})")]
    SchemaDowngrade { release: u32, database: u32 },
    #[error("network: {0}")]
    Network(String),
    #[error("no update feed is configured: set updates.url")]
    NoFeed,
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, ReleaseError>;
