//! # mlc-release: signed releases (docs/specs/updates.md)
//!
//! * [`manifest`], [`keys`], [`verify`], [`state`]: what a release is and how one is trusted (§5).
//! * [`layout`]: the `$MLC_HOME/releases` directory, staging, atomic switching (§4).
//! * [`managed`]: shipped defaults the user may edit, merged on update (§11.1).
//! * `feed` and `updater` (feature `fetch`): fetch, verify, stage (§6).
//! * `sign` (feature `sign`): key generation, manifests, signing (§13).
//!
//! sub-zero depends on this crate **without** `fetch`: no network code runs in the supervisor.

pub mod error;
pub mod keys;
pub mod layout;
pub mod managed;
pub mod manifest;
pub mod state;
pub mod verify;

#[cfg(feature = "fetch")]
pub mod feed;
#[cfg(feature = "fetch")]
pub mod updater;
#[cfg(feature = "sign")]
pub mod sign;

pub use error::{ReleaseError, Result};
pub use manifest::{Artifact, ArtifactKind, Manifest, ReleaseId};
