//! VCS garbage collection (plan `docs/VCS_GC_PLAN.md`, M4): the
//! `VcsGc` / `VcsGcRecover` / `VcsFsck` requests and the background scheduler.
//!
//! * Cycles run on the blocking pool (`Repo::gc` is synchronous and
//!   serializes itself per repo); a finished sweep publishes
//!   [`Event::GcFinished`]. Dry runs publish nothing.
//! * Scheduler: every [`TICK`], each loaded category whose agents are all
//!   idle (nothing thinking, running a tool or waiting for a permission) is
//!   collected when its store grew by more than [`OBJECTS_TRIGGER`] objects,
//!   holds more than [`SEGMENTS_TRIGGER`] segments, or was last collected
//!   [`MAX_INTERVAL`] ago. One category at a time.

use crate::core::{Core, RpcResult, blocking, vcs_err};
use mlc_protocol::*;
use mlc_vcs::gc::GcOptions;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

/// How often the scheduler looks at the categories.
pub(crate) const TICK: Duration = Duration::from_secs(10 * 60);
/// New objects since the last cycle that trigger one.
pub(crate) const OBJECTS_TRIGGER: u64 = 50_000;
/// Segment count that triggers a cycle (repack merges them).
pub(crate) const SEGMENTS_TRIGGER: u64 = 64;
/// Longest time between two cycles of a category.
pub(crate) const MAX_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// Run one cycle on `category` (`dry_run`: report only).
pub(crate) async fn run(core: &Arc<Core>, category: CategoryId, dry_run: bool, aggressive: bool) -> RpcResult<GcReport> {
    let rt = core.cat_rt(category)?;
    let opts = GcOptions { dry_run, aggressive, ..GcOptions::default() };
    let repo = rt.repo.clone();
    let report = blocking(move || repo.gc(&opts).map_err(vcs_err)).await?;
    remember(core, category, &rt.repo);
    if !dry_run {
        tracing::info!(
            "gc of category {category}: cycle {} freed {} B ({} objects condemned, {} B checkout caches) in {} ms",
            report.cycle,
            report.bytes_freed,
            report.condemned,
            report.checkout_bytes_freed,
            report.total_ms
        );
        core.publish(Event::GcFinished { category, report: report.clone() });
    }
    Ok(report)
}

/// `mlc vcs gc --recover <id>`: bring a collected object (and what it
/// references) back from the cruft directory.
pub(crate) async fn recover(core: &Arc<Core>, category: CategoryId, id: &str) -> RpcResult<usize> {
    let oid = mlc_vcs::ObjectId::from_hex(id.trim()).ok_or_else(|| RpcError::bad_request(format!("`{id}` is not an object id")))?;
    let repo = core.cat_rt(category)?.repo.clone();
    blocking(move || repo.gc_recover(oid).map_err(vcs_err)).await
}

/// Verify every reachable object of `category` (read-only).
pub(crate) async fn fsck(core: &Arc<Core>, category: CategoryId) -> RpcResult<FsckReport> {
    let repo = core.cat_rt(category)?.repo.clone();
    blocking(move || repo.fsck().map_err(vcs_err)).await
}

// ───────────────────────────── scheduler ─────────────────────────────

#[derive(Clone, Copy)]
struct Last {
    at: Instant,
    objects: u64,
}

/// Per-core scheduler memory, keyed like `subzero`'s links (the `Core`
/// allocation): when each category was last collected.
static LAST: std::sync::LazyLock<Mutex<HashMap<(usize, CategoryId), Last>>> = std::sync::LazyLock::new(Default::default);

fn remember(core: &Arc<Core>, category: CategoryId, repo: &mlc_vcs::Repo) {
    let objects = repo.store().stats().objects;
    LAST.lock().insert((Arc::as_ptr(core) as usize, category), Last { at: Instant::now(), objects });
}

/// Is a cycle due for `category`? (`since` = the scheduler's start for
/// categories never collected by this daemon.)
fn due(last: Option<Last>, since: Instant, objects: u64, segments: u64, now: Instant) -> bool {
    let (at, base) = match last {
        Some(l) => (l.at, l.objects),
        None => (since, objects),
    };
    segments > SEGMENTS_TRIGGER || objects.saturating_sub(base) > OBJECTS_TRIGGER || now.duration_since(at) >= MAX_INTERVAL
}

fn busy(core: &Core, category: CategoryId) -> bool {
    core.agents.read().values().map(|rt| rt.handle.info()).any(|i| {
        i.category == category
            && matches!(i.state, AgentState::Thinking | AgentState::RunningTool { .. } | AgentState::AwaitingPermission { .. })
    })
}

/// Start the background scheduler; it ends with the daemon.
pub(crate) fn start(core: &Arc<Core>) -> tokio::task::JoinHandle<()> {
    let weak = Arc::downgrade(core);
    let since = Instant::now();
    // Categories that exist at start are measured from now (no cycle right
    // after boot); new objects are counted from the first look.
    let mut base: HashMap<CategoryId, u64> = HashMap::new();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + TICK, TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if !sweep_due(&weak, since, &mut base).await {
                return;
            }
        }
    })
}

/// One scheduler pass. `false` once the daemon is gone.
async fn sweep_due(weak: &Weak<Core>, since: Instant, base: &mut HashMap<CategoryId, u64>) -> bool {
    let Some(core) = weak.upgrade() else { return false };
    if core.is_shutting_down() {
        return false;
    }
    let cats: Vec<_> = core.cats.read().values().cloned().collect();
    for rt in cats {
        if busy(&core, rt.id) {
            continue;
        }
        let stats = rt.repo.store().stats();
        let first = *base.entry(rt.id).or_insert(stats.objects);
        let last = LAST.lock().get(&(Arc::as_ptr(&core) as usize, rt.id)).copied();
        let last = last.or(Some(Last { at: since, objects: first }));
        if !due(last, since, stats.objects, stats.segments, Instant::now()) {
            continue;
        }
        if let Err(e) = run(&core, rt.id, false, false).await {
            tracing::warn!("scheduled gc of category {}: {e}", rt.id);
        }
        if core.is_shutting_down() {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn due_rules() {
        let t0 = Instant::now();
        let last = Some(Last { at: t0, objects: 1_000 });
        assert!(!due(last, t0, 1_000, 10, t0 + Duration::from_secs(60)));
        assert!(due(last, t0, 1_000 + OBJECTS_TRIGGER + 1, 10, t0));
        assert!(due(last, t0, 1_000, SEGMENTS_TRIGGER + 1, t0));
        assert!(due(last, t0, 1_000, 10, t0 + MAX_INTERVAL));
        assert!(!due(None, t0, 5, 1, t0 + Duration::from_secs(1)));
    }
}
