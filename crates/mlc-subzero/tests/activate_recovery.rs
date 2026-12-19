//! An activation always has an owner (docs/specs/updates.md §2, §7): a sub-zero that restarts while a release is
//! being verified (crash, launchd KeepAlive, logout, `subzero install`) takes the activation over from
//! `releases/activation.json` instead of leaving an unverified release current for good.

mod activate_common;

use activate_common::*;
use mlc_protocol::subzero::*;
use mlc_release::layout::Releases;
use mlc_subzero::releases::{read_last_activation, ActivationOutcome, ReleaseTuning};
use mlc_subzero::{Config, SubZero, SubZeroHandle};
use std::path::Path;
use std::time::{Duration, Instant};

fn intent(home: &Path) -> std::path::PathBuf { home.join("releases/activation.json") }

/// The sub-zero that launchd starts after the first one went away: same `MLC_HOME`, runs mlcd from
/// `releases/current/bin`.
async fn restart(home: &Path, tuning: ReleaseTuning) -> SubZeroHandle {
    let mut cfg = Config::for_tests(home);
    cfg.run_daemons = true;
    cfg.reap_orphans = false;
    cfg.scan_interval = Duration::from_millis(60);
    cfg.release_tuning = tuning;
    SubZero::start(cfg).await.expect("restart sub-zero")
}

async fn list(sz: &SubZeroHandle) -> Vec<ReleaseInfo> {
    match sz.request(SzRequest::ListReleases).await.unwrap() {
        SzResponse::Releases(v) => v,
        other => panic!("{other:?}"),
    }
}

async fn mlcd_runs(sz: &SubZeroHandle) -> bool {
    match sz.request(SzRequest::ListDaemons).await.unwrap() {
        SzResponse::Daemons(v) => v.iter().any(|d| d.name == "mlcd" && d.running.is_some()),
        other => panic!("{other:?}"),
    }
}

async fn until<F: std::future::Future<Output = bool>>(what: &str, limit: Duration, mut cond: impl FnMut() -> F) {
    let end = Instant::now() + limit;
    loop {
        if cond().await {
            return;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn long_tuning() -> ReleaseTuning {
    ReleaseTuning { health_timeout: Duration::from_secs(30), probation: Duration::from_secs(30), ..fast_tuning() }
}

/// J1: B's mlcd cannot run on this machine; sub-zero goes away right after the switch. The new sub-zero starts
/// mlcd from `releases/current` (B), which crash-loops until the supervisor gives up. Before the fix `current`
/// stayed on B for good and no mlcd ran.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_during_an_activation_rolls_a_release_whose_mlcd_cannot_run_back() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    let b = h.release(RelSpec::new("2.0.0", "B").mlcd("exit 1"));
    h.current(&a);
    let mut w = h.start(Opts { tuning: long_tuning(), ..Opts::default() }).await;
    w.wait_mlcd_start(1).await;
    w.activate(&b).await.unwrap();
    assert!(intent(&w.home).exists(), "an accepted activation is on disk");
    w.shutdown().await;
    let home = w.home.clone();
    let releases = Releases::new(&home);
    assert_eq!(releases.current(), Some(b.clone()), "precondition: the interrupted activation left `current` on B");
    assert_eq!(releases.get(&b).unwrap().status, ReleaseStatus::Active);
    assert!(intent(&home).exists(), "a shutdown must not forget the activation");

    let sz2 = restart(&home, ReleaseTuning { probation: Duration::from_secs(1), poll: Duration::from_millis(100), ..long_tuning() }).await;
    // B's mlcd dies right after it starts (or the supervisor gives up on it after five failures); the activation
    // notices.
    until("the unverified release to be rolled back", Duration::from_secs(60), || async { Releases::new(&home).current() == Some(a.clone()) }).await;
    until("mlcd to run again, from A", Duration::from_secs(20), || async { mlcd_runs(&sz2).await }).await;
    let listed = list(&sz2).await;
    assert_eq!(listed.iter().find(|r| r.id == b.as_str()).unwrap().status, ReleaseStatus::Bad);
    let outcome = read_last_activation(&home).expect("the outcome is on disk for the mlcd that comes up");
    assert_eq!((outcome.id.as_str(), outcome.outcome, outcome.to.as_deref()), (b.as_str(), ActivationOutcome::RolledBack, Some(a.as_str())));
    // Either the supervisor gave up on the crash loop or the check saw mlcd die right after it answered.
    assert!(outcome.reason.contains("mlcd"), "{}", outcome.reason);
    assert!(!intent(&home).exists(), "the activation is over");
    until("A's mlcd to have started", Duration::from_secs(10), || async { w.starts().last().map(String::as_str) == Some("A") }).await;
    sz2.shutdown().await;
}

/// The same restart with a release that is fine: it goes through the health check and the probation again and
/// settles `Good`, and nothing is rolled back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_during_the_probation_verifies_the_release_again_and_settles_it() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    let b = h.release(RelSpec::new("2.0.0", "B"));
    h.current(&a);
    let mut w = h.start(Opts { tuning: long_tuning(), ..Opts::default() }).await;
    w.wait_mlcd_start(1).await;
    w.activate(&b).await.unwrap();
    w.wait_mlcd_start(2).await;
    w.shutdown().await;
    let home = w.home.clone();
    assert_eq!(Releases::new(&home).get(&b).unwrap().status, ReleaseStatus::Active);

    let sz2 = restart(&home, fast_tuning()).await;
    until("B to be good", Duration::from_secs(20), || async {
        list(&sz2).await.iter().any(|r| r.id == b.as_str() && r.status == ReleaseStatus::Good)
    })
    .await;
    until("a verified release to end the activation", Duration::from_secs(5), || async { !intent(&home).exists() }).await;
    assert_eq!(Releases::new(&home).current(), Some(b.clone()));
    assert!(mlcd_runs(&sz2).await);
    // mlcd runs B (the restart started it once more from `current`).
    until("B's mlcd to have started", Duration::from_secs(10), || async { w.starts().last().map(String::as_str) == Some("B") }).await;
    assert_eq!(read_last_activation(&home).unwrap().outcome, ActivationOutcome::Applied);
    sz2.shutdown().await;
}

/// sub-zero stopped while mlcd was still draining: nothing was switched. The record is dropped and a mlcd that
/// might still be quiesced is told to work again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_activation_that_never_switched_is_dropped_and_mlcd_resumes() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    let b = h.release(RelSpec::new("2.0.0", "B"));
    h.current(&a);
    let record = serde_json::json!({"id": b.as_str(), "from": a.as_str(), "since_ms": now_ms()});
    std::fs::write(intent(&h.home), record.to_string()).unwrap();
    let mut w = h.start(Opts::default()).await;
    until("the record to be dropped", Duration::from_secs(10), || async { !intent(&w.home).exists() }).await;
    assert_eq!(w.fake.resumes(), 1, "mlcd is let go");
    assert_eq!(w.current(), Some(a));
    assert_eq!(w.release(&b).await.status, ReleaseStatus::Staged);
    w.shutdown().await;
}

/// A record nobody can read is not an activation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_garbled_activation_record_is_ignored() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    h.current(&a);
    std::fs::write(intent(&h.home), b"{not json").unwrap();
    let mut w = h.start(Opts::default()).await;
    w.wait_mlcd_start(1).await;
    assert_eq!(w.current(), Some(a));
    w.shutdown().await;
}

/// The record lives exactly as long as the activation: there while it is verified, gone when it settled, when
/// it was refused and when it was rolled back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_record_lives_as_long_as_the_activation() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    let b = h.release(RelSpec::new("2.0.0", "B"));
    let c = h.release(RelSpec::new("3.0.0", "C").schema(1));
    let d = h.release(RelSpec::new("4.0.0", "D"));
    h.persona("D", |p| p.commit("ffffffffffff"));
    h.current(&a);
    let mut w = h.start(Opts { tuning: ReleaseTuning { health_timeout: Duration::from_millis(1_200), ..fast_tuning() }, ..Opts::default() }).await;
    w.wait_mlcd_start(1).await;
    let record = || std::fs::read_to_string(intent(&w.home)).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());

    // Refused: no record.
    assert!(w.activate(&c).await.is_err());
    assert!(record().is_none());
    // Accepted, verified, settled.
    w.activate(&b).await.unwrap();
    let r = record().expect("the record is there while B is verified");
    assert_eq!((r["id"].as_str(), r["from"].as_str()), (Some(b.as_str()), Some(a.as_str())));
    w.wait_status(&b, ReleaseStatus::Good).await;
    until("the record to go", Duration::from_secs(5), || async { record().is_none() }).await;
    // Rolled back.
    w.activate(&d).await.unwrap();
    w.wait("ReleaseRolledBack", |ev| ev.iter().any(|e| matches!(e, SzEvent::ReleaseRolledBack { from, .. } if from == d.as_str()))).await;
    assert!(record().is_none(), "a rolled back activation leaves no record");
    w.shutdown().await;
}

/// J2: a release that never ran has migrated nothing. A manual rollback from it must not be refused because
/// ITS MANIFEST says schema 4: the database is what counts, and here nothing says it is newer than A's schema.
/// (An `Active` release without an owner is what a sub-zero from before the activation record leaves behind.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_manual_rollback_from_a_release_that_never_ran_is_not_refused_for_its_manifest_schema() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A").schema(3));
    let b = h.release(RelSpec::new("2.0.0", "B").schema(4));
    h.persona("B", |p| p.silent()); // B's mlcd never answers: it never ran, the database is untouched
    h.current(&a);
    {
        let releases = Releases::new(&h.home);
        let _lock = releases.lock().unwrap();
        releases.switch_current(&b).unwrap();
        releases.set_status(&b, ReleaseStatus::Active).unwrap();
    }
    h.first_tag = "B".into();
    let mut w = h.start(Opts::default()).await;
    assert!(!w.home.join("backups/last-migration.json").exists(), "nothing migrated the database");
    assert_eq!(w.db(), OLD_DB);
    let info = w.rollback().await.expect("rollback to A: the database was never migrated");
    assert_eq!((info.id.as_str(), info.active), (a.as_str(), true));
    w.shutdown().await;
}

/// J2, the other direction: the database file itself says schema 4, so a release that understands schema 3 is
/// refused even though no mlcd answers and no manifest of the release being left is consulted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_manual_rollback_is_refused_when_the_database_file_is_newer_than_the_previous_release() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A").schema(3));
    let b = h.release(RelSpec::new("2.0.0", "B").schema(0));
    h.persona("B", |p| p.silent());
    h.current(&a);
    {
        let releases = Releases::new(&h.home);
        let _lock = releases.lock().unwrap();
        releases.switch_current(&b).unwrap();
        releases.set_status(&b, ReleaseStatus::Good).unwrap();
    }
    h.first_tag = "B".into();
    // A SQLite header: magic, page size 4096, user_version 4.
    let mut header = vec![0u8; 4096];
    header[..16].copy_from_slice(b"SQLite format 3\0");
    header[16..18].copy_from_slice(&4096u16.to_be_bytes());
    header[60..64].copy_from_slice(&4u32.to_be_bytes());
    std::fs::write(h.home.join("malachite.db"), &header).unwrap();
    let mut w = h.start(Opts::default()).await;
    let e = w.rollback().await.unwrap_err();
    assert!(e.message.contains("database is at schema 4") && e.message.contains("only understands schema 3"), "{e}");
    assert_eq!(w.current(), Some(b));
    w.shutdown().await;
}
