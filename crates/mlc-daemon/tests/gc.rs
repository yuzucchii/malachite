//! Automatic storage upkeep: the scheduler's rules (`mlc_daemon::gc`). There
//! is no request for it (docs/VCS_GC_PLAN.md §0), so nothing here goes
//! through RPC except the check that such requests do not exist.

use mlc_daemon::gc::*;
use std::time::{Duration, Instant};

const MIN: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(3600);

#[test]
fn nothing_is_due_right_after_first_sight() {
    let t0 = Instant::now();
    let s = CatSchedule::new(t0, 1_000);
    assert!(!s.due(1_000, 10, t0));
    assert!(!s.due(1_000, 10, t0 + MIN));
    // Even a trigger waits for the minimum interval.
    assert!(!s.due(1_000 + OBJECTS_TRIGGER + 1, 10, t0 + MIN));
    assert!(!s.due(1_000, SEGMENTS_TRIGGER + 1, t0 + MIN));
}

#[test]
fn triggers() {
    let t0 = Instant::now();
    let s = CatSchedule::new(t0, 1_000);
    let t = t0 + MIN_INTERVAL;
    assert!(!s.due(1_000, 10, t));
    assert!(!s.due(1_000 + OBJECTS_TRIGGER, 10, t), "the object trigger is strictly greater");
    assert!(s.due(1_000 + OBJECTS_TRIGGER + 1, 10, t));
    assert!(!s.due(1_000, SEGMENTS_TRIGGER, t), "the segment trigger is strictly greater");
    assert!(s.due(1_000, SEGMENTS_TRIGGER + 1, t));
    assert!(!s.due(1_000, 10, t0 + MAX_INTERVAL - MIN));
    assert!(s.due(1_000, 10, t0 + MAX_INTERVAL));
    // A shrinking store (a cycle freed objects) never underflows.
    assert!(!s.due(10, 10, t));
}

#[test]
fn a_completed_cycle_resets_the_clock_and_the_baseline() {
    let t0 = Instant::now();
    let mut s = CatSchedule::new(t0, 1_000);
    let t1 = t0 + MAX_INTERVAL;
    assert!(s.due(1_000, 10, t1));
    s.record(Outcome::Done, 800, t1);
    assert!(!s.due(800, 10, t1 + MIN));
    assert!(!s.due(800 + OBJECTS_TRIGGER + 1, 10, t1 + MIN), "minimum interval after a cycle");
    assert!(s.due(800 + OBJECTS_TRIGGER + 1, 10, t1 + MIN_INTERVAL));
    assert!(s.due(800, 10, t1 + MAX_INTERVAL));
}

#[test]
fn backoff_doubles_from_one_minute_up_to_six_hours() {
    assert_eq!(BACKOFF_BASE, MIN);
    assert_eq!(BACKOFF_CAP, 6 * HOUR);
    assert_eq!(backoff(0), Duration::ZERO);
    assert_eq!(backoff(1), MIN);
    assert_eq!(backoff(2), 2 * MIN);
    assert_eq!(backoff(3), 4 * MIN);
    assert_eq!(backoff(9), 256 * MIN);
    assert_eq!(backoff(10), 6 * HOUR, "512 min is capped");
    assert_eq!(backoff(64), 6 * HOUR);
    assert_eq!(backoff(u32::MAX), 6 * HOUR);
}

#[test]
fn failures_back_off_per_category_and_success_resets() {
    let t0 = Instant::now();
    let mut s = CatSchedule::new(t0, 0);
    let mut t = t0 + MAX_INTERVAL;
    for n in 1..=12u32 {
        assert!(s.due(0, 10, t), "attempt {n} is due");
        s.record(Outcome::Failed, 0, t);
        assert_eq!(s.failures(), n);
        let wait = backoff(n);
        assert_eq!(s.retry_at(), Some(t + wait));
        assert!(!s.due(0, 10, t + wait - Duration::from_secs(1)), "still backing off after failure {n}");
        // Not even a trigger shortens the wait.
        assert!(!s.due(u64::MAX, u64::MAX, t + wait - Duration::from_secs(1)));
        t += wait;
    }
    assert!(s.due(0, 10, t));
    s.record(Outcome::Done, 0, t);
    assert_eq!(s.failures(), 0);
    assert_eq!(s.retry_at(), None);
    assert!(!s.due(0, 10, t + MIN));

    // Another category's failures do not affect this one.
    let other = CatSchedule::new(t0, 0);
    assert!(other.due(0, 10, t0 + MAX_INTERVAL));
}

#[test]
fn an_abandoned_cycle_is_retried_next_tick_and_is_not_a_failure() {
    let t0 = Instant::now();
    let mut s = CatSchedule::new(t0, 0);
    let t = t0 + MAX_INTERVAL;
    s.record(Outcome::Abandoned, 0, t);
    assert_eq!(s.failures(), 0);
    assert_eq!(s.retry_at(), None);
    assert!(s.due(0, 10, t + TICK));

    // After failures, an abandoned retry keeps the failure count but does not back off.
    s.record(Outcome::Failed, 0, t);
    s.record(Outcome::Failed, 0, t + backoff(1));
    assert_eq!(s.failures(), 2);
    let t2 = t + backoff(1) + backoff(2);
    s.record(Outcome::Abandoned, 0, t2);
    assert_eq!(s.failures(), 2);
    assert!(s.due(0, 10, t2 + TICK));
    // A later failure continues the backoff where it was.
    s.record(Outcome::Failed, 0, t2 + TICK);
    assert_eq!(s.failures(), 3);
    assert_eq!(s.retry_at(), Some(t2 + TICK + backoff(3)));
}

#[test]
fn the_tick_is_shorter_than_the_first_backoff_and_the_minimum_interval() {
    assert!(TICK <= BACKOFF_BASE);
    assert!(TICK < MIN_INTERVAL);
    assert!(MIN_INTERVAL < MAX_INTERVAL);
}

#[test]
fn there_is_no_request_for_storage_upkeep() {
    for op in ["vcs_gc", "vcs_gc_recover", "vcs_fsck", "gc", "fsck"] {
        let frame = format!(r#"{{"op":"{op}","category":"cat_01JAAAAAAAAAAAAAAAAAAAAAAA"}}"#);
        assert!(serde_json::from_str::<mlc_protocol::Request>(&frame).is_err(), "`{op}` must not be a request");
    }
}
