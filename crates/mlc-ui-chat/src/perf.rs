//! Cheap work counters for the chat widget (relaxed atomics, one add per event).
//!
//! They exist so a test can assert a *work bound* (how many rows were built
//! while typing, how many messages one streamed delta scans) instead of a
//! wall-clock time. `tests/perf.rs` records the numbers in `docs/perf.md`.

use std::sync::atomic::{AtomicU64, Ordering};

/// A monotonically increasing counter.
pub struct Counter(AtomicU64);

impl Counter {
    const fn new() -> Self { Counter(AtomicU64::new(0)) }
    pub fn bump(&self) { self.0.fetch_add(1, Ordering::Relaxed); }
    pub fn add(&self, n: u64) { self.0.fetch_add(n, Ordering::Relaxed); }
    pub fn get(&self) -> u64 { self.0.load(Ordering::Relaxed) }
}

/// `ChatWidget::render` calls.
pub static CHAT_RENDERS: Counter = Counter::new();
/// Transcript rows built by the list (`render_row`).
pub static ROW_RENDERS: Counter = Counter::new();
/// Full `build_rows` + `extract_trajectory` passes.
pub static ROW_REBUILDS: Counter = Counter::new();
/// Messages those passes walked.
pub static MESSAGES_SCANNED: Counter = Counter::new();

/// `(chat renders, row renders, row rebuilds, messages scanned)`.
pub fn snapshot() -> [u64; 4] { [CHAT_RENDERS.get(), ROW_RENDERS.get(), ROW_REBUILDS.get(), MESSAGES_SCANNED.get()] }
