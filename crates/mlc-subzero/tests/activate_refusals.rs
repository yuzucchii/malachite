//! Everything `ActivateRelease` and `RollbackRelease` refuse, and that a refusal changes nothing
//! (docs/specs/updates.md §7.1): same `current`, same statuses, no restart, no quiesce where the refusal comes
//! first.

mod activate_common;

use activate_common::*;
use mlc_protocol::subzero::*;
use mlc_protocol::ErrorCode;
use mlc_release::layout::Releases;
use mlc_release::manifest::ReleaseId;
use std::os::unix::fs::PermissionsExt;

/// A (current, Good) and B (Staged), mlcd of A running.
async fn world() -> (World, ReleaseId, ReleaseId) {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    let b = h.release(RelSpec::new("2.0.0", "B"));
    h.current(&a);
    let w = h.start(Opts::default()).await;
    w.wait_mlcd_start(1).await;
    (w, a, b)
}

/// Nothing happened: A is still current and Good, B untouched, mlcd never restarted, never quiesced.
async fn assert_untouched(w: &World, a: &ReleaseId, b: &ReleaseId) {
    assert_eq!(w.current(), Some(a.clone()));
    assert_eq!(w.previous(), None);
    assert_eq!(w.release(a).await.status, ReleaseStatus::Good);
    assert_eq!(w.release(b).await.status, ReleaseStatus::Staged);
    assert_eq!(w.starts(), ["A"], "mlcd was not restarted");
    assert!(w.fake.quiesces().is_empty(), "refused before mlcd was quiesced");
    assert!(w.rolled_back().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_and_malformed_ids_are_refused() {
    let (mut w, a, b) = world().await;
    let e = w.activate(&ReleaseId::parse("9.9.9+ffffffffffff").unwrap()).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::NotFound, "{e}");
    assert!(e.message.contains("not installed") && e.message.contains("nothing was changed"), "{e}");
    for bad in ["../../etc", "", "a/b", "current", ".hidden", "x y"] {
        let e = w.call(SzRequest::ActivateRelease { id: bad.into(), drain_ms: 0 }).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::BadRequest, "{bad:?}: {e}");
    }
    assert_untouched(&w, &a, &b).await;
    w.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_that_is_not_staged_or_good_is_refused() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    let b = h.release(RelSpec::new("2.0.0", "B"));
    let bad = h.release(RelSpec::new("2.1.0", "BAD"));
    let active = h.release(RelSpec::new("2.2.0", "ACT"));
    h.current(&a);
    {
        let releases = Releases::new(&h.home);
        let _lock = releases.lock().unwrap();
        releases.set_status(&bad, ReleaseStatus::Bad).unwrap();
        releases.set_status(&active, ReleaseStatus::Active).unwrap();
    }
    let mut w = h.start(Opts::default()).await;
    w.wait_mlcd_start(1).await;

    let e = w.activate(&bad).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict);
    assert!(e.message.contains("failed an earlier activation") && e.message.contains("Install a newer release"), "{e}");
    let e = w.activate(&active).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict);
    assert!(e.message.contains("probation"), "{e}");
    let e = w.activate(&a).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict);
    assert!(e.message.contains("current release already"), "{e}");
    assert_untouched(&w, &a, &b).await;
    assert_eq!(w.release(&bad).await.status, ReleaseStatus::Bad);
    w.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_corrupted_release_is_refused_before_anything_changes() {
    let (mut w, a, b) = world().await;
    // Flip a byte in a binary that mlcd never runs: re-verification covers every file.
    let victim = w.releases_dir().join(b.as_str()).join("bin/mlc");
    std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut bytes = std::fs::read(&victim).unwrap();
    *bytes.last_mut().unwrap() ^= 0x01;
    std::fs::write(&victim, &bytes).unwrap();

    let e = w.activate(&b).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict);
    assert!(e.message.contains("no longer matches its manifest") && e.message.contains("SHA-256"), "{e}");
    assert_untouched(&w, &a, &b).await;

    // A file of another size is just as unwelcome, and a missing one too.
    std::fs::write(&victim, b"short").unwrap();
    assert!(w.activate(&b).await.unwrap_err().message.contains("size"));
    let bin = victim.parent().unwrap();
    std::fs::set_permissions(bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::remove_file(&victim).unwrap();
    assert!(w.activate(&b).await.unwrap_err().message.contains("cannot open"));
    assert_untouched(&w, &a, &b).await;
    w.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_that_would_lower_the_database_schema_is_refused() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A").schema(4));
    let old = h.release(RelSpec::new("1.5.0", "OLD").schema(3));
    let b = h.release(RelSpec::new("2.0.0", "B").schema(4));
    h.current(&a);
    let mut w = h.start(Opts::default()).await;
    w.wait_mlcd_start(1).await;
    let e = w.activate(&old).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict);
    assert!(e.message.contains("lower the database schema") && e.message.contains("3 < 4") && e.message.contains("install a release with schema 4"), "{e}");
    assert_untouched(&w, &a, &b).await;
    assert_eq!(w.release(&old).await.status, ReleaseStatus::Staged);
    w.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_schema_rule_needs_both_sides_to_know_their_schema() {
    // The running mlcd does not report a schema (an old build): nothing to compare, the activation goes ahead.
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    let low = h.release(RelSpec::new("1.5.0", "LOW").schema(1));
    h.persona("A", |p| p.schema(0));
    h.current(&a);
    let mut w = h.start(Opts::default()).await;
    w.wait_mlcd_start(1).await;
    w.activate(&low).await.expect("an unknown running schema is not a downgrade");
    w.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_releases_lock_is_respected() {
    let (mut w, a, b) = world().await;
    let lock = hold_lock(&w.home);
    let e = w.activate(&b).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict);
    assert!(e.message.contains("another update or activation is in progress"), "{e}");
    let e = w.rollback().await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict);
    assert!(e.message.contains("in progress"), "{e}");
    assert_untouched(&w, &a, &b).await;
    // Released: the very same request now works, and was not poisoned by the refusal.
    drop(lock);
    w.activate(&b).await.expect("activation after the lock is free");
    w.wait_status(&b, ReleaseStatus::Good).await;
    w.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_one_activation_runs_at_a_time() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    let b = h.release(RelSpec::new("2.0.0", "B"));
    let c = h.release(RelSpec::new("3.0.0", "C"));
    h.current(&a);
    let mut w = h.start(Opts::default()).await;
    w.wait_mlcd_start(1).await;
    w.activate(&b).await.unwrap();
    // B is in its health check / probation: C has to wait.
    let e = w.activate(&c).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict);
    assert!(e.message.contains(b.as_str()) && e.message.contains("still being activated"), "{e}");
    assert_eq!(w.release(&c).await.status, ReleaseStatus::Staged);
    w.wait_status(&b, ReleaseStatus::Good).await;
    // ... and once B is Good, C may go.
    w.activate(&c).await.expect("the next activation after the first settled");
    w.wait_status(&c, ReleaseStatus::Good).await;
    assert_eq!(w.starts(), ["A", "B", "C"]);
    assert_eq!(w.previous(), Some(b));
    w.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_refuses_without_a_current_or_a_previous_release() {
    // Dev mode: no `current` at all.
    let mut h = Home::new();
    let _b = h.release(RelSpec::new("2.0.0", "B"));
    let mut w = h.start(Opts { daemons: false, ..Opts::default() }).await;
    let e = w.rollback().await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict);
    assert!(e.message.contains("no release is active"), "{e}");
    w.shutdown().await;

    // Installed, but nothing before it.
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    h.current(&a);
    let mut w = h.start(Opts { daemons: false, ..Opts::default() }).await;
    let e = w.rollback().await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict);
    assert!(e.message.contains("no previous release"), "{e}");
    assert_eq!(w.current(), Some(a));
    w.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_refuses_a_bad_or_corrupted_previous_release() {
    let (mut w, a, b) = world().await;
    w.activate(&b).await.unwrap();
    w.wait_status(&b, ReleaseStatus::Good).await;
    {
        let releases = Releases::new(&w.home);
        let _lock = lock_wait(&w.home);
        releases.set_status(&a, ReleaseStatus::Bad).unwrap();
    }
    let e = w.rollback().await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict);
    assert!(e.message.contains("marked bad") && e.message.contains(a.as_str()), "{e}");
    {
        let releases = Releases::new(&w.home);
        let _lock = lock_wait(&w.home);
        releases.set_status(&a, ReleaseStatus::Good).unwrap();
    }
    let victim = w.releases_dir().join(a.as_str()).join("bin/malachite");
    std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(&victim, b"tampered").unwrap();
    let e = w.rollback().await.unwrap_err();
    assert!(e.message.contains("no longer matches its manifest"), "{e}");
    // Both refusals left B running.
    assert_eq!(w.current(), Some(b.clone()));
    assert_eq!(w.starts(), ["A", "B"]);
    assert!(w.rolled_back().is_empty());
    w.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_after_probation_refuses_when_the_previous_release_cannot_open_the_database() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A").schema(3));
    let b = h.release(RelSpec::new("2.0.0", "B").schema(4));
    h.current(&a);
    let mut w = h.start(Opts::default()).await;
    w.wait_mlcd_start(1).await;
    w.activate(&b).await.unwrap();
    w.wait_status(&b, ReleaseStatus::Good).await;
    let quiesces = w.fake.quiesces().len();

    let e = w.rollback().await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Conflict);
    // It says why and what to do.
    assert!(
        e.message.contains("schema 4") && e.message.contains("schema 3") && e.message.contains("never restored over data") && e.message.contains("Install a release with schema 4 or newer"),
        "{e}"
    );
    assert_eq!(w.current(), Some(b.clone()), "refused: still on B");
    assert_eq!(w.release(&a).await.status, ReleaseStatus::Good);
    assert_eq!(w.starts(), ["A", "B"]);
    assert_eq!(w.fake.quiesces().len(), quiesces, "refused before quiescing mlcd again");
    assert_eq!(w.db(), OLD_DB);
    w.shutdown().await;
}
