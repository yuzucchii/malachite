//! Which processes are Malachite's, and what they are doing.
//!
//! A process is tracked when any of these hold:
//! 1. sub-zero launched it ([`ProcTable::adopt_launched`]),
//! 2. a spawner registered it ([`ProcTable::register`]),
//! 3. its environment carries `MLC_SZ` ([`mlc_protocol::subzero::ENV_TAG`]),
//! 4. its parent was tracked when it was first seen (ancestry; kept after it
//!    reparents to launchd).
//!
//! Identity is [`ProcKey`] (pid + start time), so pid reuse never confuses the table.
//! Lifetime/deadline/signature come from the env (`MLC_SZ_*`) or registration;
//! the supervisor fills in estimates for processes that carry none.

use mlc_protocol::subzero::*;
use mlc_protocol::Millis;
use std::collections::HashMap;

/// One tracked process plus bookkeeping the wire type doesn't carry.
#[derive(Clone, Debug)]
pub struct Tracked {
    pub info: ProcInfo,
    /// Deadline given by the spawner (env / registration), before estimation.
    pub hinted_deadline_ms: Option<Millis>,
    /// Lease expiry for `LifetimeKind::Lease` processes.
    pub lease_until_ms: Option<Millis>,
    /// CPU nanoseconds at the previous sample (for `cpu_cores`).
    pub last_cpu_ns: u64,
    pub last_sample_ms: Millis,
    /// The human acknowledged it (Extend with `None`): stop flagging it.
    pub acknowledged: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ScanDelta {
    pub started: Vec<ProcKey>,
    pub exited: Vec<(ProcKey, ProcState)>,
    /// Tracked processes whose usage/state changed noticeably (±10% mem, state).
    pub updated: Vec<ProcKey>,
}

/// The table. Owned by the supervisor (single writer).
pub struct ProcTable {
    /// Run id of this sub-zero (`MLC_SZ_RUN`); tags from other runs are orphans.
    pub run: String,
    procs: HashMap<ProcKey, Tracked>,
}

impl ProcTable {
    pub fn new(run: impl Into<String>) -> Self { Self { run: run.into(), procs: HashMap::new() } }

    /// Full scan: discover new Malachite processes (tag/ancestry), refresh usage
    /// (`rusage`), detect exits. `now` in epoch ms.
    pub fn scan(&mut self, _now: Millis) -> ScanDelta { todo!("proc/table workstream") }

    /// Record a process sub-zero itself just spawned.
    pub fn adopt_launched(&mut self, _pid: u32, _owner: ProcOwner, _lifetime: LifetimeKind) -> Option<ProcKey> {
        todo!("proc/table workstream")
    }

    /// Explicit registration from a spawner (`SzRequest::Register`).
    pub fn register(
        &mut self,
        _pid: u32,
        _owner: ProcOwner,
        _lifetime: LifetimeKind,
        _deadline_ms: Option<Millis>,
        _signature: Option<String>,
    ) -> Option<ProcKey> {
        todo!("proc/table workstream")
    }

    /// Mark a pid as exited right away (kqueue notice) with its wait status.
    pub fn mark_exited(&mut self, _pid: u32, _status: i32) -> Option<(ProcKey, ProcState)> { todo!("proc/table workstream") }

    pub fn get(&self, key: &ProcKey) -> Option<&Tracked> { self.procs.get(key) }
    pub fn get_mut(&mut self, key: &ProcKey) -> Option<&mut Tracked> { self.procs.get_mut(key) }
    pub fn by_pid(&self, pid: u32) -> Option<&Tracked> { self.procs.values().find(|t| t.info.key.pid == pid) }
    pub fn iter(&self) -> impl Iterator<Item = &Tracked> { self.procs.values() }
    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut Tracked> { self.procs.values_mut() }
    pub fn owned_by<'a>(&'a self, owner: &'a ProcOwner) -> impl Iterator<Item = &'a Tracked> + 'a {
        self.procs.values().filter(move |t| &t.info.owner == owner)
    }
    /// Live (not exited) processes tagged by a *different* run, or whose owner
    /// is gone: candidates for startup reaping.
    pub fn orphans_of_other_runs(&self) -> Vec<ProcKey> { todo!("proc/table workstream") }
    /// Drop exited entries older than `keep_ms`.
    pub fn prune(&mut self, _now: Millis, _keep_ms: u64) { todo!("proc/table workstream") }
}
