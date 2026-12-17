//! Automatic VCS storage upkeep (plan `docs/VCS_GC_PLAN.md`, §0 and §3).
//!
//! There is no request, command or setting for it: the daemon alone decides
//! when a cycle runs, and its report only goes to `tracing`. It never fails or
//! blocks a porcelain operation (constraint 4):
//!
//! * Every [`TICK`], each loaded category is looked at. A cycle is *due* when
//!   the store grew by more than [`OBJECTS_TRIGGER`] objects, holds more than
//!   [`SEGMENTS_TRIGGER`] segments, or was last collected [`MAX_INTERVAL`] ago
//!   (and at least [`MIN_INTERVAL`] has passed since the last completed cycle).
//! * A due category is skipped while any of its agents is busy (thinking,
//!   running a tool or waiting for a permission) or while a commit, merge or
//!   checkout is in flight on its repository (`Repo::porcelain_busy`).
//! * A cycle that gives up on its own (`GcReport::abandoned`: a writer needed
//!   the repository) is retried at the next tick and is not an error.
//! * A cycle that fails is logged and retried after an exponential backoff per
//!   category: [`BACKOFF_BASE`] doubling up to [`BACKOFF_CAP`].
//! * Cycles run one category at a time on the blocking pool.
//!
//! The schedule itself ([`CatSchedule`]) is pure and public (hidden from the
//! docs) so its rules can be tested without a daemon.

use crate::core::Core;
use mlc_protocol::*;
use mlc_vcs::gc::GcOptions;
use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

/// How often the scheduler looks at the categories.
pub const TICK: Duration = Duration::from_secs(60);
/// New objects since the last cycle that trigger one.
pub const OBJECTS_TRIGGER: u64 = 50_000;
/// Segment count that triggers a cycle (repack merges them).
pub const SEGMENTS_TRIGGER: u64 = 64;
/// Longest time between two cycles of a category.
pub const MAX_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
/// Shortest time between two completed cycles of a category (a trigger that a
/// cycle could not clear, e.g. many live segments, does not loop every tick).
pub const MIN_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// Wait after the first failed cycle; doubles with each further failure.
pub const BACKOFF_BASE: Duration = Duration::from_secs(60);
/// Longest wait after failed cycles.
pub const BACKOFF_CAP: Duration = Duration::from_secs(6 * 60 * 60);

/// Wait before retrying after `failures` consecutive failed cycles
/// (`0` → no wait; 1 → 1 min, 2 → 2 min, 3 → 4 min … capped at 6 h).
pub fn backoff(failures: u32) -> Duration {
    if failures == 0 {
        return Duration::ZERO;
    }
    let factor = 1u64.checked_shl(failures - 1).unwrap_or(u64::MAX);
    let secs = BACKOFF_BASE.as_secs().saturating_mul(factor);
    Duration::from_secs(secs).min(BACKOFF_CAP)
}

/// How one cycle ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The cycle ran to the end.
    Done,
    /// The cycle gave up without deleting anything (a writer needed the repository).
    Abandoned,
    /// The cycle failed (logged).
    Failed,
}

/// Scheduler memory for one category.
#[derive(Clone, Copy, Debug)]
pub struct CatSchedule {
    /// End of the last completed cycle (or when the scheduler first saw the category).
    last_at: Instant,
    /// Object count after the last completed cycle (or at first sight).
    last_objects: u64,
    /// Consecutive failed cycles.
    failures: u32,
    /// After a failure: no cycle before this instant, then one is due.
    retry_at: Option<Instant>,
    /// The last cycle was abandoned: due again at the next tick.
    retry_next_tick: bool,
}

impl CatSchedule {
    /// A category first seen at `now` holding `objects` objects. No cycle is
    /// due right away: growth is measured from here.
    pub fn new(now: Instant, objects: u64) -> Self {
        Self { last_at: now, last_objects: objects, failures: 0, retry_at: None, retry_next_tick: false }
    }

    /// Consecutive failed cycles.
    pub fn failures(&self) -> u32 { self.failures }

    /// When a failed cycle will be retried (`None`: not backing off).
    pub fn retry_at(&self) -> Option<Instant> { self.retry_at }

    /// Is a cycle due at `now` for a store of `objects` objects in `segments` segments?
    pub fn due(&self, objects: u64, segments: u64, now: Instant) -> bool {
        if let Some(at) = self.retry_at {
            // Backing off after a failure; once the wait is over the failed cycle is retried.
            return now >= at;
        }
        if self.retry_next_tick {
            return true;
        }
        let since = now.saturating_duration_since(self.last_at);
        if since >= MAX_INTERVAL {
            return true;
        }
        since >= MIN_INTERVAL && (segments > SEGMENTS_TRIGGER || objects.saturating_sub(self.last_objects) > OBJECTS_TRIGGER)
    }

    /// Record how a cycle ended at `now`; `objects` = the store's object count after it.
    pub fn record(&mut self, outcome: Outcome, objects: u64, now: Instant) {
        match outcome {
            Outcome::Done => *self = Self::new(now, objects),
            Outcome::Abandoned => {
                self.retry_at = None;
                self.retry_next_tick = true;
            }
            Outcome::Failed => {
                self.failures = self.failures.saturating_add(1);
                self.retry_at = Some(now + backoff(self.failures));
                self.retry_next_tick = false;
            }
        }
    }
}

/// Is any agent of `category` busy (thinking, running a tool, waiting for a permission)?
fn agents_busy(core: &Core, category: CategoryId) -> bool {
    core.agents.read().values().map(|rt| rt.handle.info()).any(|i| {
        i.category == category
            && matches!(i.state, AgentState::Thinking | AgentState::RunningTool { .. } | AgentState::AwaitingPermission { .. })
    })
}

/// Start the background scheduler; it ends with the daemon.
pub(crate) fn start(core: &Arc<Core>) -> tokio::task::JoinHandle<()> {
    let weak = Arc::downgrade(core);
    tokio::spawn(async move {
        let mut schedules: HashMap<CategoryId, CatSchedule> = HashMap::new();
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + TICK, TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Categories that exist now are measured from now (no cycle right after boot).
        if let Some(core) = weak.upgrade() {
            let now = Instant::now();
            for rt in core.cats.read().values() {
                schedules.insert(rt.id, CatSchedule::new(now, rt.repo.store().stats().objects));
            }
        }
        loop {
            tick.tick().await;
            if !pass(&weak, &mut schedules).await {
                return;
            }
        }
    })
}

/// One scheduler pass. `false` once the daemon is gone.
async fn pass(weak: &Weak<Core>, schedules: &mut HashMap<CategoryId, CatSchedule>) -> bool {
    let Some(core) = weak.upgrade() else { return false };
    if core.is_shutting_down() {
        return false;
    }
    let cats: Vec<_> = core.cats.read().values().cloned().collect();
    schedules.retain(|id, _| cats.iter().any(|rt| rt.id == *id));
    for rt in cats {
        if core.is_shutting_down() {
            return false;
        }
        let stats = rt.repo.store().stats();
        let sched = schedules.entry(rt.id).or_insert_with(|| CatSchedule::new(Instant::now(), stats.objects));
        if !sched.due(stats.objects, stats.segments, Instant::now()) {
            continue;
        }
        if agents_busy(&core, rt.id) || rt.repo.porcelain_busy() {
            tracing::debug!("gc of category {}: due, but the category is busy; next tick", rt.id);
            continue;
        }
        let repo = rt.repo.clone();
        let opts = GcOptions { dry_run: false, aggressive: false, ..GcOptions::default() };
        let outcome = match tokio::task::spawn_blocking(move || repo.gc(&opts)).await {
            Ok(Ok(report)) if report.abandoned => {
                tracing::debug!("gc of category {}: cycle {} abandoned; retrying next tick", rt.id, report.cycle);
                Outcome::Abandoned
            }
            Ok(Ok(report)) => {
                tracing::info!(
                    "gc of category {}: cycle {} freed {} B ({} objects condemned, {} B working-copy cache, segments {} -> {}) in {} ms",
                    rt.id,
                    report.cycle,
                    report.bytes_freed,
                    report.condemned,
                    report.checkout_bytes_freed,
                    report.segments_in,
                    report.segments_out,
                    report.total_ms
                );
                tracing::debug!("gc report of category {}: {report:?}", rt.id);
                Outcome::Done
            }
            Ok(Err(e)) => {
                tracing::warn!("gc of category {} failed (attempt {}): {e}", rt.id, sched.failures() + 1);
                Outcome::Failed
            }
            Err(e) => {
                tracing::error!("gc of category {} panicked (attempt {}): {e}", rt.id, sched.failures() + 1);
                Outcome::Failed
            }
        };
        sched.record(outcome, rt.repo.store().stats().objects, Instant::now());
        if outcome == Outcome::Failed {
            tracing::warn!("gc of category {}: next attempt in {:?}", rt.id, backoff(sched.failures()));
        }
    }
    !core.is_shutting_down()
}
