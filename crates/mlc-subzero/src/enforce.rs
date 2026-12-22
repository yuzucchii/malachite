//! Graduated enforcement: Deprioritize → (grace) → Term → (grace) → Kill.
//!
//! The enforcer is a pure state machine over [`ProcKey`]s plus a side-effect
//! hook (signals / background QoS through [`crate::proc::darwin`]), so the
//! policy is unit-testable without real processes.
//!
//! Budget path: [`Enforcer::escalate`] is called on every sample the process is
//! over budget, [`Enforcer::relax`] when it is back under. Explicit path
//! ([`Enforcer::terminate`]: human Kill, owner released, startup reap) skips
//! straight to TERM. Once TERM has been sent the process is on its way out:
//! `relax` no longer cancels anything and [`Enforcer::tick`] issues the KILL
//! when the grace runs out. [`Enforcer::forget`] drops a process that exited.

use mlc_protocol::subzero::*;
use mlc_protocol::Millis;
use std::collections::HashMap;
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
///
/// Safety rails (sub-zero must never hit a process it does not own):
/// * the pid must still be the same process (`start_us` matches), otherwise
///   nothing is sent (pid reuse);
/// * the group is signalled only when the process leads it (`pgid == pid`)
///   and it is not sub-zero's own group; otherwise only the pid is signalled
///   (a child left in its parent's group must not take the parent down);
/// * when the group signal reaches nobody, the pid is signalled directly.
pub struct DarwinEffects;

impl DarwinEffects {
    fn same_process(key: ProcKey) -> bool {
        key.pid > 1
            && key.pid != std::process::id()
            && crate::proc::darwin::bsd_info(key.pid).is_some_and(|b| b.start_us == key.start_us)
    }

    fn send(key: ProcKey, pgid: u32, sig: i32) {
        if !Self::same_process(key) {
            tracing::debug!(pid = key.pid, sig, "not signalling: process gone or pid reused");
            return;
        }
        // SAFETY: getpgrp has no preconditions.
        let own_group = unsafe { libc::getpgrp() } as u32;
        if pgid > 1 && pgid == key.pid && pgid != own_group {
            match crate::proc::darwin::signal_group(pgid, sig) {
                Ok(true) => return,
                Ok(false) => {}
                Err(e) => tracing::debug!(pgid, sig, "killpg failed: {e}"),
            }
        }
        if let Err(e) = crate::proc::darwin::signal(key.pid, sig) {
            tracing::debug!(pid = key.pid, sig, "kill failed: {e}");
        }
    }

    fn background(key: ProcKey, on: bool) {
        if !Self::same_process(key) {
            return;
        }
        if let Err(e) = crate::proc::darwin::set_background(key.pid, on) {
            tracing::debug!(pid = key.pid, on, "set_background failed: {e}");
        }
    }
}

impl Effects for DarwinEffects {
    fn deprioritize(&mut self, key: ProcKey) { Self::background(key, true) }
    fn restore_priority(&mut self, key: ProcKey) { Self::background(key, false) }
    fn term(&mut self, key: ProcKey, pgid: u32) { Self::send(key, pgid, libc::SIGTERM) }
    fn kill(&mut self, key: ProcKey, pgid: u32) { Self::send(key, pgid, libc::SIGKILL) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// Background QoS since `since`.
    Deprioritized { since: Millis },
    /// SIGTERM sent; SIGKILL at `kill_at`.
    Terminating { kill_at: Millis, pgid: u32 },
    /// SIGKILL sent at `at`; waiting for the exit notice.
    Killed { at: Millis },
}

pub struct Enforcer<E: Effects> {
    pub cfg: EnforceConfig,
    pub effects: E,
    stages: HashMap<ProcKey, Stage>,
}

fn after(now: Millis, d: Duration) -> Millis { now.saturating_add(d.as_millis().min(u64::MAX as u128) as u64) }

impl<E: Effects> Enforcer<E> {
    pub fn new(cfg: EnforceConfig, effects: E) -> Self { Self { cfg, effects, stages: HashMap::new() } }

    /// The process keeps violating its budget at `now`: advance one step if its
    /// grace elapsed. Returns the action taken (if any).
    pub fn escalate(&mut self, key: ProcKey, pgid: u32, now: Millis) -> Option<EnforceAction> {
        match self.stages.get(&key).copied() {
            None => {
                self.effects.deprioritize(key);
                self.stages.insert(key, Stage::Deprioritized { since: now });
                Some(EnforceAction::Deprioritize)
            }
            Some(Stage::Deprioritized { since }) => {
                if now >= after(since, self.cfg.deprioritized_grace) {
                    self.effects.term(key, pgid);
                    self.stages.insert(key, Stage::Terminating { kill_at: after(now, self.cfg.term_grace), pgid });
                    Some(EnforceAction::Term)
                } else {
                    None
                }
            }
            Some(Stage::Terminating { kill_at, pgid: term_pgid }) => {
                if now >= kill_at {
                    self.effects.kill(key, term_pgid);
                    self.stages.insert(key, Stage::Killed { at: now });
                    Some(EnforceAction::Kill)
                } else {
                    None
                }
            }
            Some(Stage::Killed { .. }) => None,
        }
    }

    /// Lower the priority of a process and go no further, however long this lasts. When it then breaks a limit that
    /// does end processes ([`escalate`](Self::escalate)), its grace begins there: every call here restarts it.
    pub fn hold_back(&mut self, key: ProcKey, now: Millis) -> Option<EnforceAction> {
        match self.stages.get_mut(&key) {
            None => {
                self.effects.deprioritize(key);
                self.stages.insert(key, Stage::Deprioritized { since: now });
                Some(EnforceAction::Deprioritize)
            }
            Some(Stage::Deprioritized { since }) => {
                *since = now;
                None
            }
            Some(Stage::Terminating { .. } | Stage::Killed { .. }) => None,
        }
    }

    /// The process is back under budget: restore priority, forget its state.
    ///
    /// No-op once TERM has been sent (the termination runs to completion) or
    /// when the enforcer never touched the process.
    pub fn relax(&mut self, key: ProcKey) {
        if let Some(Stage::Deprioritized { .. }) = self.stages.get(&key) {
            self.stages.remove(&key);
            self.effects.restore_priority(key);
        }
    }

    /// Terminate now (human `Kill`, owner released, startup reap): TERM, then KILL
    /// after `grace` on subsequent [`tick`](Self::tick)s.
    ///
    /// Repeated calls never postpone a pending KILL (the earlier deadline wins);
    /// calling it on an already-killed process sends KILL again.
    pub fn terminate(&mut self, key: ProcKey, pgid: u32, grace: Duration, now: Millis) -> EnforceAction {
        let kill_at = after(now, grace);
        match self.stages.get(&key).copied() {
            Some(Stage::Terminating { kill_at: prev, pgid: prev_pgid }) => {
                self.stages.insert(key, Stage::Terminating { kill_at: prev.min(kill_at), pgid: prev_pgid });
                EnforceAction::Term
            }
            Some(Stage::Killed { .. }) => {
                self.effects.kill(key, pgid);
                self.stages.insert(key, Stage::Killed { at: now });
                EnforceAction::Kill
            }
            Some(Stage::Deprioritized { .. }) | None => {
                self.effects.term(key, pgid);
                self.stages.insert(key, Stage::Terminating { kill_at, pgid });
                EnforceAction::Term
            }
        }
    }

    /// Advance pending TERM→KILL timers. Returns the KILLs issued.
    pub fn tick(&mut self, now: Millis) -> Vec<(ProcKey, EnforceAction)> {
        let mut due: Vec<(ProcKey, u32)> = self
            .stages
            .iter()
            .filter_map(|(k, s)| match *s {
                Stage::Terminating { kill_at, pgid } if now >= kill_at => Some((*k, pgid)),
                _ => None,
            })
            .collect();
        due.sort();
        due.into_iter()
            .map(|(key, pgid)| {
                self.effects.kill(key, pgid);
                self.stages.insert(key, Stage::Killed { at: now });
                (key, EnforceAction::Kill)
            })
            .collect()
    }

    /// The process exited: drop its state.
    pub fn forget(&mut self, key: &ProcKey) { self.stages.remove(key); }

    /// Current stage, for `ProcState` reporting.
    pub fn stage(&self, key: &ProcKey) -> Option<ProcState> {
        self.stages.get(key).map(|s| match s {
            Stage::Deprioritized { .. } => ProcState::Deprioritized,
            Stage::Terminating { .. } | Stage::Killed { .. } => ProcState::Terminating,
        })
    }

    /// Processes the enforcer currently holds state for.
    pub fn tracked(&self) -> usize { self.stages.len() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Ev {
        Bg(u32),
        Fg(u32),
        Term(u32, u32),
        Kill(u32, u32),
    }

    #[derive(Default)]
    struct Rec(Vec<Ev>);

    impl Effects for Rec {
        fn deprioritize(&mut self, key: ProcKey) { self.0.push(Ev::Bg(key.pid)) }
        fn restore_priority(&mut self, key: ProcKey) { self.0.push(Ev::Fg(key.pid)) }
        fn term(&mut self, key: ProcKey, pgid: u32) { self.0.push(Ev::Term(key.pid, pgid)) }
        fn kill(&mut self, key: ProcKey, pgid: u32) { self.0.push(Ev::Kill(key.pid, pgid)) }
    }

    fn k(pid: u32) -> ProcKey { ProcKey { pid, start_us: 42 } }

    fn enforcer() -> Enforcer<Rec> {
        Enforcer::new(
            EnforceConfig {
                deprioritized_grace: Duration::from_secs(20),
                term_grace: Duration::from_secs(5),
                release_grace: Duration::from_secs(2),
            },
            Rec::default(),
        )
    }

    const T0: Millis = 1_000_000;

    #[test]
    fn full_escalation_ladder() {
        let mut e = enforcer();
        let key = k(10);
        assert_eq!(e.stage(&key), None);
        assert_eq!(e.escalate(key, 10, T0), Some(EnforceAction::Deprioritize));
        assert_eq!(e.stage(&key), Some(ProcState::Deprioritized));
        // Still within the grace: nothing.
        assert_eq!(e.escalate(key, 10, T0 + 500), None);
        assert_eq!(e.escalate(key, 10, T0 + 19_999), None);
        assert_eq!(e.escalate(key, 10, T0 + 20_000), Some(EnforceAction::Term));
        assert_eq!(e.stage(&key), Some(ProcState::Terminating));
        assert_eq!(e.escalate(key, 10, T0 + 24_999), None);
        assert!(e.tick(T0 + 24_999).is_empty());
        assert_eq!(e.escalate(key, 10, T0 + 25_000), Some(EnforceAction::Kill));
        assert_eq!(e.stage(&key), Some(ProcState::Terminating));
        // Killed: no more actions from either path.
        assert_eq!(e.escalate(key, 10, T0 + 60_000), None);
        assert!(e.tick(T0 + 60_000).is_empty());
        assert_eq!(e.effects.0, vec![Ev::Bg(10), Ev::Term(10, 10), Ev::Kill(10, 10)]);
        e.forget(&key);
        assert_eq!(e.stage(&key), None);
        assert_eq!(e.tracked(), 0);
    }

    #[test]
    fn a_process_that_is_held_back_is_never_ended_for_it() {
        let mut e = enforcer();
        let key = k(13);
        assert_eq!(e.hold_back(key, T0), Some(EnforceAction::Deprioritize));
        for m in 1..200 {
            assert_eq!(e.hold_back(key, T0 + m * 5_000), None);
        }
        assert!(e.tick(T0 + 1_000_000).is_empty());
        assert_eq!(e.stage(&key), Some(ProcState::Deprioritized));
        // A real limit is broken now: its grace begins here, not when it was first held back.
        let t = T0 + 995_000;
        assert_eq!(e.escalate(key, 13, t + 1_000), None);
        assert_eq!(e.escalate(key, 13, t + 19_999), None);
        assert_eq!(e.escalate(key, 13, t + 20_000), Some(EnforceAction::Term));
        // On its way out: holding it back changes nothing, and it ends as announced.
        assert_eq!(e.hold_back(key, t + 21_000), None);
        assert_eq!(e.tick(t + 25_000), vec![(key, EnforceAction::Kill)]);
        assert_eq!(e.effects.0, vec![Ev::Bg(13), Ev::Term(13, 13), Ev::Kill(13, 13)]);
    }

    #[test]
    fn tick_issues_kill_after_budget_term() {
        let mut e = enforcer();
        let key = k(11);
        e.escalate(key, 11, T0);
        e.escalate(key, 11, T0 + 20_000);
        // The process stopped being sampled as violating (e.g. it is shutting down): tick still kills.
        assert_eq!(e.tick(T0 + 25_000), vec![(key, EnforceAction::Kill)]);
        assert_eq!(e.effects.0.last(), Some(&Ev::Kill(11, 11)));
        assert!(e.tick(T0 + 30_000).is_empty());
    }

    #[test]
    fn relax_restores_priority_and_resets() {
        let mut e = enforcer();
        let key = k(12);
        e.escalate(key, 12, T0);
        e.relax(key);
        assert_eq!(e.stage(&key), None);
        assert_eq!(e.effects.0, vec![Ev::Bg(12), Ev::Fg(12)]);
        // Violating again starts over: the grace counts from the new deprioritize.
        assert_eq!(e.escalate(key, 12, T0 + 30_000), Some(EnforceAction::Deprioritize));
        assert_eq!(e.escalate(key, 12, T0 + 40_000), None);
        assert_eq!(e.escalate(key, 12, T0 + 50_000), Some(EnforceAction::Term));
        // Relax for an untouched process does nothing.
        e.relax(k(99));
        assert!(!e.effects.0.contains(&Ev::Fg(99)));
    }

    #[test]
    fn relax_does_not_cancel_termination() {
        let mut e = enforcer();
        let key = k(13);
        e.terminate(key, 13, Duration::from_secs(2), T0);
        e.relax(key);
        assert_eq!(e.stage(&key), Some(ProcState::Terminating));
        assert_eq!(e.tick(T0 + 2_000), vec![(key, EnforceAction::Kill)]);
        e.relax(key);
        assert_eq!(e.stage(&key), Some(ProcState::Terminating));
        assert!(!e.effects.0.iter().any(|ev| matches!(ev, Ev::Fg(_))));
    }

    #[test]
    fn terminate_then_tick_kills() {
        let mut e = enforcer();
        let a = k(20);
        let b = k(21);
        assert_eq!(e.terminate(a, 20, Duration::from_secs(2), T0), EnforceAction::Term);
        assert_eq!(e.terminate(b, 7, Duration::from_secs(5), T0), EnforceAction::Term);
        assert_eq!(e.stage(&a), Some(ProcState::Terminating));
        assert!(e.tick(T0 + 1_999).is_empty());
        assert_eq!(e.tick(T0 + 2_000), vec![(a, EnforceAction::Kill)]);
        assert_eq!(e.tick(T0 + 10_000), vec![(b, EnforceAction::Kill)]);
        assert_eq!(e.effects.0, vec![Ev::Term(20, 20), Ev::Term(21, 7), Ev::Kill(20, 20), Ev::Kill(21, 7)]);
    }

    #[test]
    fn terminate_never_postpones_and_zero_grace_kills_next_tick() {
        let mut e = enforcer();
        let key = k(30);
        e.terminate(key, 30, Duration::from_secs(5), T0);
        // Second request with a longer grace: earlier deadline kept, no second TERM.
        assert_eq!(e.terminate(key, 30, Duration::from_secs(60), T0 + 1_000), EnforceAction::Term);
        assert_eq!(e.tick(T0 + 5_000), vec![(key, EnforceAction::Kill)]);
        // Shorter grace brings it forward.
        let k2 = k(31);
        e.terminate(k2, 31, Duration::from_secs(60), T0);
        e.terminate(k2, 31, Duration::ZERO, T0 + 100);
        assert_eq!(e.tick(T0 + 100), vec![(k2, EnforceAction::Kill)]);
        // Terminate on a killed process re-sends KILL.
        assert_eq!(e.terminate(k2, 31, Duration::ZERO, T0 + 200), EnforceAction::Kill);
        assert_eq!(
            e.effects.0,
            vec![Ev::Term(30, 30), Ev::Kill(30, 30), Ev::Term(31, 31), Ev::Kill(31, 31), Ev::Kill(31, 31)]
        );
    }

    #[test]
    fn terminate_while_deprioritized() {
        let mut e = enforcer();
        let key = k(40);
        e.escalate(key, 40, T0);
        assert_eq!(e.terminate(key, 40, e.cfg.release_grace, T0 + 1_000), EnforceAction::Term);
        // Escalation now follows the TERM→KILL timer, not the deprioritized grace.
        assert_eq!(e.escalate(key, 40, T0 + 2_000), None);
        assert_eq!(e.escalate(key, 40, T0 + 3_000), Some(EnforceAction::Kill));
        assert_eq!(e.effects.0, vec![Ev::Bg(40), Ev::Term(40, 40), Ev::Kill(40, 40)]);
    }

    #[test]
    fn forget_drops_pending_kill_and_keys_are_independent() {
        let mut e = enforcer();
        let a = k(50);
        let reused = ProcKey { pid: 50, start_us: 43 };
        e.terminate(a, 50, Duration::from_secs(1), T0);
        // Same pid, different start: a different process, untouched.
        assert_eq!(e.stage(&reused), None);
        e.forget(&a);
        assert!(e.tick(T0 + 10_000).is_empty());
        assert_eq!(e.effects.0, vec![Ev::Term(50, 50)]);
    }

    #[test]
    fn tick_is_sorted_and_saturates() {
        let mut e = enforcer();
        for pid in [5, 3, 9, 1] {
            e.terminate(k(pid), pid, Duration::ZERO, T0);
        }
        let pids: Vec<u32> = e.tick(T0).into_iter().map(|(k, _)| k.pid).collect();
        assert_eq!(pids, vec![1, 3, 5, 9]);
        // Huge grace near the end of time does not overflow.
        let key = k(77);
        e.terminate(key, 77, Duration::MAX, u64::MAX - 1);
        assert!(e.tick(u64::MAX - 1).is_empty());
        assert_eq!(e.tick(u64::MAX), vec![(key, EnforceAction::Kill)]);
    }

    #[test]
    fn default_config() {
        let c = EnforceConfig::default();
        assert!(c.release_grace < c.term_grace && c.term_grace < c.deprioritized_grace);
    }
}
