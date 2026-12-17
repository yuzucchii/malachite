//! Timeout estimation. estimate = max(rule, p95(history) × 2).
//!
//! * Rules: `subzero/rules.toml` (user-editable; written with [`DEFAULT_RULES`]
//!   on first start). Each rule matches a signature glob or argv shape and
//!   yields a duration or `unbounded`. Built-in argv rules: `timeout N cmd` → N,
//!   `sleep N` → N, `gtimeout`, and flags like `-f`/`--follow`/`--watch` → unbounded.
//! * History: `subzero/history.json`, last 32 durations per signature; p95 × 2
//!   once ≥ 3 samples.
//! * No estimate → `LifetimeKind::Unbounded` + `EstimateSource::Unknown`
//!   (shown in the GUI, never auto-closed).

use mlc_protocol::subzero::*;
use std::path::Path;

/// Shipped defaults, written to `rules.toml` when missing.
pub const DEFAULT_RULES: &str = include_str!("../assets/rules.toml");

#[derive(Clone, Debug, PartialEq)]
pub struct Estimate {
    pub lifetime: LifetimeKind,
    pub source: EstimateSource,
    /// Expected duration from start (None for unbounded).
    pub timeout_ms: Option<u64>,
}

pub struct Estimator {
    _private: (),
}

impl Estimator {
    /// Load rules (`rules.toml`, created from defaults if missing) and history.
    pub fn open(_dir: &Path) -> anyhow::Result<Self> { todo!("estimate workstream") }
    /// Reload `rules.toml` (called when it changes).
    pub fn reload_rules(&mut self) -> anyhow::Result<()> { todo!("estimate workstream") }
    /// Estimate for a process with no spawner deadline.
    pub fn estimate(&self, _argv: &[String], _signature: &str) -> Estimate { todo!("estimate workstream") }
    /// Record an observed run (exited normally) for `signature`.
    pub fn record(&mut self, _signature: &str, _duration_ms: u64) { todo!("estimate workstream") }
    /// Persist history (atomic write).
    pub fn save(&self) -> anyhow::Result<()> { todo!("estimate workstream") }
}

/// Fallback signature: basename(argv0) + first non-flag argument when argv0 is
/// a known multi-command tool (cargo, git, npm, pnpm, yarn, bun, go, uv, pip, make, docker, …).
pub fn signature_of(_argv: &[String]) -> String { todo!("estimate workstream") }
