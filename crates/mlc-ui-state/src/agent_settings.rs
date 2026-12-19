//! The global agent settings the Settings dialog edits: auto-compaction (docs/specs/providers.md §9).
//!
//! `agents.compaction.threshold` (JSON number, percent) is the share of the model's window at which an agent's
//! older turns are summarized; unset (absent or `null`) every agent uses its preset's default (50 for guarded
//! models, 70 for the others). `agents.compaction.enabled` (JSON bool, default true) turns it off. The daemon
//! reads both keys on its own; the UI only writes them, through the daemon's settings table, and asks for them
//! when the page opens (nothing is cached in the store: the page shows what the daemon answered).
//!
//! The actions are quiet: a refusal is returned as text for the page to show next to the control, it is not
//! toasted, and the caller decides what to show (the value unchanged, with the message).

use gpui::{Context, Task};
use mlc_protocol::tuning::settings::{COMPACT_ENABLED, COMPACT_THRESHOLD};
use mlc_protocol::{Request, Response};
use serde_json::Value;

use crate::store::{AppStore, unexpected};

/// The lowest and highest threshold the daemon accepts (it clamps to these).
pub const COMPACT_THRESHOLD_RANGE: (u8, u8) = (10, 95);

/// What the daemon holds for global compaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompactionSettings {
    pub enabled: bool,
    /// `None`: automatic, each agent uses its preset's default.
    pub threshold: Option<u8>,
}

impl Default for CompactionSettings {
    fn default() -> Self { Self { enabled: true, threshold: None } }
}

impl CompactionSettings {
    /// Read the two stored values the way the daemon does: a value of the wrong type counts as unset.
    pub fn from_values(enabled: Option<&Value>, threshold: Option<&Value>) -> Self {
        let (lo, hi) = COMPACT_THRESHOLD_RANGE;
        Self {
            enabled: enabled.and_then(Value::as_bool).unwrap_or(true),
            threshold: threshold.and_then(Value::as_f64).filter(|p| p.is_finite()).map(|p| p.round().clamp(f64::from(lo), f64::from(hi)) as u8),
        }
    }
}

/// The JSON that stores `threshold` (`null` clears it).
fn threshold_value(threshold: Option<u8>) -> Value {
    let (lo, hi) = COMPACT_THRESHOLD_RANGE;
    threshold.map_or(Value::Null, |p| Value::from(p.clamp(lo, hi)))
}

fn setting(r: Response) -> Result<Option<Value>, String> {
    match r {
        Response::Setting(v) => Ok(v),
        other => Err(unexpected(other)),
    }
}

impl AppStore {
    /// What the daemon holds for global compaction (asked when the page opens).
    pub fn compaction_settings(&mut self, cx: &mut Context<Self>) -> Task<Result<CompactionSettings, String>> {
        let (enabled, threshold) =
            (self.source.call(Request::GetSetting { key: COMPACT_ENABLED.into() }), self.source.call(Request::GetSetting { key: COMPACT_THRESHOLD.into() }));
        cx.spawn(async move |_, _| {
            let (enabled, threshold) = futures::join!(enabled, threshold);
            let (enabled, threshold) = (enabled.and_then(setting)?, threshold.and_then(setting)?);
            Ok(CompactionSettings::from_values(enabled.as_ref(), threshold.as_ref()))
        })
    }

    /// Store the compaction threshold in percent (clamped to 10..=95); `None` stores `null`: automatic.
    pub fn set_compaction_threshold(&mut self, threshold: Option<u8>, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.write_setting(COMPACT_THRESHOLD, threshold_value(threshold), cx)
    }

    /// Turn global auto-compaction on or off.
    pub fn set_compaction_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.write_setting(COMPACT_ENABLED, Value::Bool(enabled), cx)
    }

    fn write_setting(&mut self, key: &str, value: Value, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let call = self.source.call(Request::SetSetting { key: key.into(), value });
        cx.spawn(async move |_, _| {
            match call.await? {
                Response::Ok => Ok(()),
                other => Err(unexpected(other)),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stored_values_are_read_like_the_daemon_reads_them() {
        let read = |e: Option<Value>, t: Option<Value>| CompactionSettings::from_values(e.as_ref(), t.as_ref());
        assert_eq!(read(None, None), CompactionSettings { enabled: true, threshold: None });
        assert_eq!(read(Some(json!(false)), Some(json!(65))), CompactionSettings { enabled: false, threshold: Some(65) });
        // null, text and out-of-range numbers: unset, unset, clamped.
        assert_eq!(read(None, Some(Value::Null)).threshold, None);
        assert_eq!(read(Some(json!("no")), Some(json!("soon"))), CompactionSettings { enabled: true, threshold: None });
        assert_eq!(read(None, Some(json!(3))).threshold, Some(10));
        assert_eq!(read(None, Some(json!(250))).threshold, Some(95));
    }

    #[test]
    fn automatic_is_stored_as_null_and_a_threshold_stays_in_range() {
        assert_eq!(threshold_value(None), Value::Null);
        assert_eq!(threshold_value(Some(65)), json!(65));
        assert_eq!(threshold_value(Some(2)), json!(10));
        assert_eq!(threshold_value(Some(99)), json!(95));
    }
}
