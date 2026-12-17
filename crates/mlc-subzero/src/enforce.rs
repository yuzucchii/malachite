//! Graduated enforcement: Deprioritize → (grace) → Term → (grace) → Kill.
//!
//! The enforcer is a pure state machine over [`ProcKey`]s plus a side-effect
//! hook (signals / background QoS through [`crate::proc::darwin`]), so the
//! policy is unit-testable without real processes.

use mlc_protocol::subzero::*;
use mlc_protocol::Millis;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct EnforceConfig {
    /// Time to recover after deprioritizing before TERM.
    pub deprioritized_grace: Duration,
    /// Time between TERM and KILL.
    pub term_grace: Duration,
    /// Shorter TERM→KILL grace for `release_owner` (task finished).
    pub release_grace: Duration,
}

impl Default for EnforceConfig {
    fn default() -> Self {
        Self { deprioritized_grace: Duration::from_secs(20), term_grace: Duration::from_secs(5), release_grace: Duration::from_secs(2) }
    }
}

/// Side effects (real impl: darwin signals; tests: a recorder).
pub trait Effects: Send {
    fn deprioritize(&mut self, key: ProcKey);
    fn restore_priority(&mut self, key: ProcKey);
    /// SIGTERM the process group (`pgid`), falling back to the pid.
    fn term(&mut self, key: ProcKey, pgid: u32);
    fn kill(&mut self, key: ProcKey, pgid: u32);
}

/// Real effects through `proc::darwin`.
pub struct DarwinEffects;
impl Effects for DarwinEffects {
    fn deprioritize(&mut self, _key: ProcKey) { todo!("enforce workstream") }
    fn restore_priority(&mut self, _key: ProcKey) { todo!("enforce workstream") }
    fn term(&mut self, _key: ProcKey, _pgid: u32) { todo!("enforce workstream") }
    fn kill(&mut self, _key: ProcKey, _pgid: u32) { todo!("enforce workstream") }
}

pub struct Enforcer<E: Effects> {
    pub cfg: EnforceConfig,
    pub effects: E,
}

impl<E: Effects> Enforcer<E> {
    pub fn new(cfg: EnforceConfig, effects: E) -> Self { Self { cfg, effects } }

    /// The process keeps violating its budget at `now`: advance one step if its
    /// grace elapsed. Returns the action taken (if any).
    pub fn escalate(&mut self, _key: ProcKey, _pgid: u32, _now: Millis) -> Option<EnforceAction> { todo!("enforce workstream") }

    /// The process is back under budget: restore priority, forget its state.
    pub fn relax(&mut self, _key: ProcKey) { todo!("enforce workstream") }

    /// Terminate now (human `Kill`, owner released, startup reap): TERM, then KILL
    /// after `grace` on subsequent [`tick`](Self::tick)s.
    pub fn terminate(&mut self, _key: ProcKey, _pgid: u32, _grace: Duration, _now: Millis) -> EnforceAction { todo!("enforce workstream") }

    /// Advance pending TERM→KILL timers. Returns the KILLs issued.
    pub fn tick(&mut self, _now: Millis) -> Vec<(ProcKey, EnforceAction)> { todo!("enforce workstream") }

    /// The process exited: drop its state.
    pub fn forget(&mut self, _key: &ProcKey) { todo!("enforce workstream") }

    /// Current stage, for `ProcState` reporting.
    pub fn stage(&self, _key: &ProcKey) -> Option<ProcState> { todo!("enforce workstream") }
}
