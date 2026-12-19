//! Update status types shared by mlcd, the CLI and the GUI (docs/specs/updates.md §8).
//!
//! The requests are `Request::UpdateStatus | UpdateCheck | UpdateDownload | UpdateApply | UpdateRollback |
//! UpdateCancel`; every answer is `Response::Update(UpdateStatus)`, and every change is pushed as
//! `Event::UpdateChanged(UpdateStatus)`. All fields past the first few are `#[serde(default)]`, so a client
//! and a daemon of different ages keep talking.

use crate::Millis;
use serde::{Deserialize, Serialize};

/// A release as people see it (not the manifest: that lives in `mlc-release`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseSummary {
    /// `<version>+<commit>`.
    pub id: String,
    pub version: String,
    pub commit: String,
    pub channel: String,
    /// Markdown changelog from the manifest.
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub published_ms: Millis,
    /// Bytes that still have to be downloaded (artifacts identical to an installed release don't count).
    #[serde(default)]
    pub download_bytes: u64,
    #[serde(default)]
    pub api: u32,
    #[serde(default)]
    pub store_schema: u32,
    /// Components whose binary differs from the installed release, i.e. what restarts: `mlcd`, `malachite-ui`…
    #[serde(default)]
    pub changes: Vec<String>,
    /// Signed by a trusted key (false for a local dev release).
    #[serde(default)]
    pub signed: bool,
    /// Ids (16 hex chars) of the trusted keys whose signatures verified the manifest; empty when unsigned.
    #[serde(default)]
    pub signed_by: Vec<String>,
}

/// How often mlcd looks for a new release.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckEvery {
    /// At start and about every 6 hours.
    #[default]
    Daily,
    /// Once, at start.
    Startup,
    Never,
}

/// What happens to a staged release.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplyPolicy {
    /// A person applies it.
    #[default]
    Ask,
    /// Applied once no agent is busy.
    WhenIdle,
}

/// The `updates.*` settings, resolved (docs/specs/updates.md §8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateSettings {
    /// Feed base URL. `None` = remote updates are off.
    pub url: Option<String>,
    pub channel: String,
    pub check: CheckEvery,
    pub apply: ApplyPolicy,
    /// How long activation waits for busy agents before restarting mlcd.
    pub drain_minutes: u32,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        Self { url: None, channel: "stable".into(), check: CheckEvery::Daily, apply: ApplyPolicy::Ask, drain_minutes: 10 }
    }
}

/// Where the update state machine is.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum UpdatePhase {
    #[default]
    Idle,
    Checking,
    Downloading { done: u64, total: u64 },
    /// A verified release is staged and waits for `UpdateApply`.
    Staged,
    /// sub-zero is switching releases.
    Applying,
    Failed { message: String },
}

/// How the last activation ended (reported by the mlcd that came up afterwards).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "result")]
pub enum UpdateOutcome {
    Applied { id: String, at_ms: Millis },
    RolledBack { from: String, to: String, reason: String, at_ms: Millis },
}

/// Everything a client needs to show updates.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateStatus {
    /// The release that is active now (`None` in dev mode).
    #[serde(default)]
    pub installed: Option<ReleaseSummary>,
    /// `releases/current` exists: remote updates can apply.
    #[serde(default)]
    pub installed_mode: bool,
    #[serde(default)]
    pub feed_configured: bool,
    /// How many trusted keys are effective (0 = nothing can be verified).
    #[serde(default)]
    pub trusted_keys: u32,
    #[serde(default)]
    pub phase: UpdatePhase,
    /// Newer than installed, not yet downloaded.
    #[serde(default)]
    pub available: Option<ReleaseSummary>,
    /// Downloaded and verified, waiting to be applied.
    #[serde(default)]
    pub staged: Option<ReleaseSummary>,
    #[serde(default)]
    pub last_check_ms: Option<Millis>,
    #[serde(default)]
    pub next_check_ms: Option<Millis>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub last_outcome: Option<UpdateOutcome>,
    #[serde(default)]
    pub settings: Option<UpdateSettings>,
}

/// When `UpdateApply` should act.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplyWhen {
    /// Drain busy agents (up to `drain_minutes`) and switch.
    #[default]
    Now,
    /// Wait until no agent is busy, then switch.
    WhenIdle,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_safe_and_old_json_parses() {
        let s = UpdateSettings::default();
        assert_eq!((s.url.as_deref(), s.channel.as_str(), s.check, s.apply), (None, "stable", CheckEvery::Daily, ApplyPolicy::Ask));
        // A status from a daemon that only knew some fields.
        let st: UpdateStatus = serde_json::from_str("{}").unwrap();
        assert_eq!(st, UpdateStatus::default());
        assert_eq!(st.phase, UpdatePhase::Idle);
        let j = serde_json::to_value(UpdatePhase::Downloading { done: 1, total: 2 }).unwrap();
        assert_eq!(j["state"], "downloading");
        let o = UpdateOutcome::RolledBack { from: "a".into(), to: "b".into(), reason: "x".into(), at_ms: 1 };
        assert_eq!(serde_json::from_value::<UpdateOutcome>(serde_json::to_value(&o).unwrap()).unwrap(), o);
    }
}
