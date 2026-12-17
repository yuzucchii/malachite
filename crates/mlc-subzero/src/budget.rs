//! Budget: derived from the hardware, overridable in `subzero/config.toml`.
//!
//! Defaults (owner decision): CPU = all cores; RAM = total − 4 GiB headroom;
//! GPU memory = 12 GiB assumed (unified memory: GPU allocations are part of
//! `phys_footprint`, so they are counted in RAM as well); disk unlimited.
//! Split: mlcd and the UI get a fixed reserve; every live agent owner gets an
//! equal share of the rest (its whole subtree counts).

use mlc_protocol::subzero::*;
use std::collections::HashMap;

pub const DEFAULT_HEADROOM: u64 = 4 << 30;
pub const DEFAULT_GPU_MEM: u64 = 12 << 30;
/// RAM reserved for mlcd + UI before agents are split.
pub const CORE_RESERVE_MEM: u64 = 1536 << 20;
pub const CORE_RESERVE_CPU: f32 = 1.0;

/// Whole-tree budget.
pub fn derive(_hw: &Hardware, _ov: &BudgetOverrides) -> Budget { todo!("budget workstream") }

/// Per-owner shares for the currently live owners.
pub fn split(_budget: &Budget, _owners: &[ProcOwner]) -> HashMap<ProcOwner, Budget> { todo!("budget workstream") }

/// Aggregate usage from the table's live processes.
pub fn usage(_hw: &Hardware, _budget: &Budget, _procs: &[&ProcInfo]) -> BudgetUsage { todo!("budget workstream") }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resource {
    Mem,
    Cpu,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Violation {
    pub owner: ProcOwner,
    pub resource: Resource,
    /// Fraction over the share (0.25 = 25% over).
    pub over: f32,
    /// Heaviest process of that owner for this resource (enforcement target).
    pub worst: ProcKey,
}

/// Owners over their share. Also reports the whole tree exceeding the total
/// (attributed to the heaviest owner). CPU must stay over for `sustain_samples`
/// consecutive calls before it counts (callers keep the counter map).
pub fn violations(_usage: &BudgetUsage, _procs: &[&ProcInfo], _cpu_strikes: &mut HashMap<ProcOwner, u32>, _sustain_samples: u32) -> Vec<Violation> {
    todo!("budget workstream")
}

/// Load overrides from `config.toml` (`[budget]` table; missing file = defaults).
pub fn load_overrides(_path: &std::path::Path) -> anyhow::Result<BudgetOverrides> { todo!("budget workstream") }
pub fn save_overrides(_path: &std::path::Path, _ov: &BudgetOverrides) -> anyhow::Result<()> { todo!("budget workstream") }
