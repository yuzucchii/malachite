//! Rollback (docs/specs/updates.md §7.8, §7.5): after a failed health check or probation, and on request.
//! The database is restored byte for byte from its snapshot only when mlcd migrated it during THIS activation.

mod activate_common;

use activate_common::*;
use mlc_protocol::subzero::*;
use mlc_release::layout::Releases;
use mlc_release::manifest::ReleaseId;
use mlc_subzero::releases::{read_last_activation, ActivationOutcome};
use std::time::{Duration, Instant};

const WRONG_COMMIT: &str = "ffffffffffff";

/// Health checks that fail do so after this long: fast enough for a test, slow enough to see mlcd start.
fn quick_failure() -> Opts {
    Opts { tuning: mlc_subzero::releases::ReleaseTuning { health_timeout: Duration::from_millis(1_200), ..fast_tuning() }, ..Opts::default() }
}

async fn wait_rolled_back(w: &World) {
    w.wait("ReleaseRolledBack", |ev| ev.iter().any(|e| matches!(e, SzEvent::ReleaseRolledBack { .. }))).await;
}

/// Wait until the activation thread dropped `releases/.lock`: the health check and the UI step are over and
/// the probation has started (the flock is the only thing that says so from outside).
async fn wait_probation_started(home: &std::path::Path) {
    let end = Instant::now() + WAIT;
    loop {
        if Releases::new(home).lock().is_ok() {
            return;
        }
        assert!(Instant::now() < end, "the activation never reached its probation");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn kill_mlcd(daemons: &[DaemonInfo]) -> u32 {
    let key = daemons.iter().find(|d| d.name == "mlcd").and_then(|d| d.running).expect("mlcd runs");
    // Our own test daemon (started by this test's sub-zero from a temp dir), never anything else.
    assert_eq!(unsafe { libc::kill(key.pid as libc::pid_t, libc::SIGKILL) }, 0);
    key.pid
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_health_check_goes_back_and_restarts_the_old_mlcd() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    let b = h.release(RelSpec::new("2.0.0", "B"));
    h.persona("B", |p| p.commit(WRONG_COMMIT));
    h.current(&a);
    let mut w = h.start(quick_failure()).await;
    w.wait_mlcd_start(1).await;

    let answered = w.activate(&b).await.expect("the switch itself is accepted");
    assert_eq!(answered.status, ReleaseStatus::Active);
    wait_rolled_back(&w).await;
    w.wait_mlcd_start(3).await;

    let rolled = w.rolled_back();
    assert_eq!(rolled.len(), 1);
    assert_eq!((rolled[0].0.as_str(), rolled[0].1.as_str()), (b.as_str(), a.as_str()));
    assert!(rolled[0].2.contains("did not come up healthy") && rolled[0].2.contains("commit"), "{}", rolled[0].2);
    assert_eq!(w.current(), Some(a.clone()), "the old release is current again");
    assert_eq!(w.release(&b).await.status, ReleaseStatus::Bad);
    assert_eq!(w.release(&a).await.status, ReleaseStatus::Good);
    // mlcd: old, new (failed), old again; every start through the stable directory.
    assert_eq!(w.starts(), ["A", "B", "A"]);
    assert_eq!(w.bindirs(), [w.stable_bin(), w.stable_bin(), w.stable_bin()]);
    // The outcome is on disk for the mlcd that is up now.
    let outcome = read_last_activation(&w.home).unwrap();
    assert_eq!((outcome.id.as_str(), outcome.outcome, outcome.to.as_deref()), (b.as_str(), ActivationOutcome::RolledBack, Some(a.as_str())));
    assert!(outcome.reason.contains("did not come up healthy"));
    // No migration happened: the database was not touched, nothing was kept aside.
    assert_eq!(w.db(), OLD_DB);
    assert!(w.migrated_files().is_empty());
    // A rolled-back release is never activated again by itself.
    assert!(w.activate(&b).await.unwrap_err().message.contains("failed an earlier activation"));
    assert!(!w.has_status_event(&b, ReleaseStatus::Good));
    assert!(w.has_status_event(&b, ReleaseStatus::Bad));
    w.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_mlcd_fails_the_health_check() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    let b = h.release(RelSpec::new("2.0.0", "B"));
    h.persona("B", |p| p.silent());
    h.current(&a);
    let mut w = h.start(quick_failure()).await;
    w.wait_mlcd_start(1).await;
    w.activate(&b).await.unwrap();
    wait_rolled_back(&w).await;
    let reason = w.rolled_back()[0].2.clone();
    assert!(reason.contains("does not answer"), "{reason}");
    assert_eq!(w.current(), Some(a));
    w.wait_mlcd_start(3).await;
    assert_eq!(w.starts(), ["A", "B", "A"]);
    w.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_mlcd_that_dies_right_after_answering_is_rolled_back() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    // Answers `Hello` correctly, then exits inside the 300 ms the health check wants it to stay up.
    let b = h.release(RelSpec::new("2.0.0", "B").mlcd("sleep 0.2\nexit 3"));
    h.current(&a);
    let mut w = h.start(quick_failure()).await;
    w.wait_mlcd_start(1).await;
    w.activate(&b).await.unwrap();
    wait_rolled_back(&w).await;
    let reason = w.rolled_back()[0].2.clone();
    assert!(reason.contains("mlcd"), "{reason}");
    assert_eq!(w.current(), Some(a.clone()));
    assert_eq!(w.release(&b).await.status, ReleaseStatus::Bad);
    w.wait_mlcd_start(3).await;
    let starts = w.starts();
    assert_eq!((starts.first().map(String::as_str), starts.last().map(String::as_str)), (Some("A"), Some("A")), "{starts:?}");
    assert!(starts.iter().any(|s| s == "B"));
    w.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_migration_followed_by_a_failure_restores_the_database_byte_for_byte() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A").schema(3));
    let b = h.release(RelSpec::new("2.0.0", "B").schema(4));
    // B migrates the database when it first answers, and then fails its health check.
    h.persona("A", |p| p.schema(3));
    h.persona("B", |p| p.migrating(3, 4).commit(WRONG_COMMIT));
    h.current(&a);
    let mut w = h.start(quick_failure()).await;
    w.wait_mlcd_start(1).await;
    assert_eq!(w.db(), OLD_DB);

    w.activate(&b).await.unwrap();
    wait_rolled_back(&w).await;
    w.wait_mlcd_start(3).await;

    // The database is the snapshot, byte for byte; the migrated one is kept, with its write-ahead log beside it.
    assert_eq!(w.db(), OLD_DB);
    let kept = w.migrated_files();
    let names: Vec<String> = kept.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
    assert_eq!(kept.len(), 3, "{names:?}");
    let main = kept.iter().find(|p| !p.to_string_lossy().ends_with("-wal") && !p.to_string_lossy().ends_with("-shm")).unwrap();
    assert_eq!(std::fs::read(main).unwrap(), MIGRATED_DB);
    assert_eq!(std::fs::read(format!("{}-wal", main.display())).unwrap(), b"wal of the migrated database");
    assert_eq!(std::fs::read(format!("{}-shm", main.display())).unwrap(), b"shm of the migrated database");
    assert!(!w.home.join("malachite.db-wal").exists() && !w.home.join("malachite.db-shm").exists(), "a stale WAL must never meet the restored file");
    // The snapshot itself and its marker stay for the next attempt.
    assert!(std::fs::read_dir(w.home.join("backups")).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with("malachite-v3-")));
    // mlcd was stopped before the restore and not started again by its own restart policy: exactly A, B, A.
    assert_eq!(w.starts(), ["A", "B", "A"]);
    let reason = w.rolled_back()[0].2.clone();
    assert!(reason.contains("restored from its backup") && reason.contains("kept as") && reason.contains("malachite.db.migrated-"), "{reason}");
    assert_eq!(w.current(), Some(a));
    assert_eq!(w.release(&b).await.status, ReleaseStatus::Bad);
    w.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_migration_from_before_this_activation_is_not_restored() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    let b = h.release(RelSpec::new("2.0.0", "B"));
    h.persona("B", |p| p.commit(WRONG_COMMIT));
    h.current(&a);
    // An earlier migration (an hour ago) left a marker and a snapshot of an older database.
    let backups = h.home.join("backups");
    std::fs::create_dir_all(&backups).unwrap();
    let snapshot = backups.join("malachite-v2-1000.db");
    std::fs::write(&snapshot, b"an ancient snapshot").unwrap();
    let marker = serde_json::json!({"from": 2, "to": 3, "backup": snapshot, "ms": now_ms() - 3_600_000});
    std::fs::write(backups.join("last-migration.json"), marker.to_string()).unwrap();
    let mut w = h.start(quick_failure()).await;
    w.wait_mlcd_start(1).await;
    // New data written after that migration must survive the rollback.
    std::fs::write(w.home.join("malachite.db"), b"data written since the old migration").unwrap();

    w.activate(&b).await.unwrap();
    wait_rolled_back(&w).await;
    w.wait_mlcd_start(3).await;
    assert_eq!(w.db(), b"data written since the old migration");
    assert!(w.migrated_files().is_empty());
    assert!(!w.rolled_back()[0].2.contains("restored"));
    assert_eq!(w.current(), Some(a));
    w.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_first_activation_from_dev_mode_goes_back_to_dev_mode() {
    let mut h = Home::new();
    let b = h.release(RelSpec::new("2.0.0", "B"));
    h.persona("B", |p| p.commit(WRONG_COMMIT));
    // No `current`: today's workflow, binaries in a build directory.
    let mut w = h.start(Opts { dev_bin: true, ..quick_failure() }).await;
    w.wait_mlcd_start(1).await;
    assert_eq!(w.starts(), ["DEV"]);
    assert_eq!(w.bindirs(), [w.home.join("devbin").to_string_lossy().into_owned()]);

    w.activate(&b).await.unwrap();
    assert_eq!(w.current(), Some(b.clone()));
    wait_rolled_back(&w).await;
    w.wait_mlcd_start(3).await;

    let rolled = w.rolled_back();
    assert_eq!((rolled[0].0.as_str(), rolled[0].1.as_str()), (b.as_str(), "dev"));
    assert_eq!(w.current(), None, "the link is gone: dev mode again");
    assert!(mlc_release::layout::current_bin_dir(&w.home).is_none());
    assert_eq!(w.release(&b).await.status, ReleaseStatus::Bad);
    // dev dir, release dir (through `current`), dev dir.
    assert_eq!(w.starts(), ["DEV", "B", "DEV"]);
    assert_eq!(w.bindirs(), [w.home.join("devbin").to_string_lossy().into_owned(), w.stable_bin(), w.home.join("devbin").to_string_lossy().into_owned()]);
    assert_eq!(read_last_activation(&w.home).unwrap().to, None);
    w.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_crashes_inside_the_probation_roll_back() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    let b = h.release(RelSpec::new("2.0.0", "B"));
    h.current(&a);
    let tuning = mlc_subzero::releases::ReleaseTuning { probation: Duration::from_secs(20), health_stable: Duration::from_millis(100), ..fast_tuning() };
    let mut w = h.start(Opts { tuning, ..Opts::default() }).await;
    w.wait_mlcd_start(1).await;
    w.activate(&b).await.unwrap();
    wait_probation_started(&w.home).await;
    assert!(w.rolled_back().is_empty());

    // One crash is cured by sub-zero's own restart policy (after its backoff) and tolerated.
    let first = kill_mlcd(&w.daemons().await);
    w.wait_mlcd_start(3).await;
    assert!(w.rolled_back().is_empty(), "a single crash is not a reason to roll back");
    assert_eq!(w.release(&b).await.status, ReleaseStatus::Active);
    // The second one is.
    let second = kill_mlcd(&w.daemons().await);
    assert_ne!(first, second);
    wait_rolled_back(&w).await;
    let reason = w.rolled_back()[0].2.clone();
    assert!(reason.contains("crashed 2 times") && reason.contains("probation"), "{reason}");
    assert_eq!(w.current(), Some(a));
    assert_eq!(w.release(&b).await.status, ReleaseStatus::Bad);
    w.shutdown().await;
}

// ───────────────────────────── on request ─────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_manual_rollback_after_probation_never_restores_a_snapshot() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A").schema(4));
    let b = h.release(RelSpec::new("2.0.0", "B").schema(4));
    // B migrated the database (schema 3 -> 4) when it came up; the marker is newer than the activation.
    h.persona("B", |p| p.migrating(3, 4));
    h.current(&a);
    let mut w = h.start(Opts::default()).await;
    w.wait_mlcd_start(1).await;
    w.activate(&b).await.unwrap();
    w.wait_status(&b, ReleaseStatus::Good).await;
    assert_eq!(w.db(), MIGRATED_DB, "B migrated it");
    assert!(w.home.join("backups/last-migration.json").exists());

    let info = w.rollback().await.expect("rolling back is possible: the previous release understands schema 4");
    assert_eq!((info.id.as_str(), info.active), (a.as_str(), true));
    wait_rolled_back(&w).await;
    // The data written since the migration is kept: nothing is restored, nothing is moved aside.
    assert_eq!(w.db(), MIGRATED_DB);
    assert!(w.migrated_files().is_empty());
    assert!(w.home.join("malachite.db-wal").exists(), "files of a live database are left alone");
    w.wait_mlcd_start(3).await;
    assert_eq!(w.starts(), ["A", "B", "A"]);
    assert_eq!(w.current(), Some(a.clone()));
    assert_eq!(w.previous(), Some(b.clone()));
    // A rollback the user asked for does not condemn a release that stood its probation.
    assert_eq!(w.release(&b).await.status, ReleaseStatus::Good);
    let rolled = w.rolled_back();
    assert_eq!(rolled.len(), 1);
    assert!(rolled[0].2.contains("on request") && !rolled[0].2.contains("restored"), "{}", rolled[0].2);
    assert_eq!(read_last_activation(&w.home).unwrap().outcome, ActivationOutcome::RolledBack);
    w.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_manual_rollback_inside_the_probation_restores_and_ends_the_probation() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A").schema(3));
    let b = h.release(RelSpec::new("2.0.0", "B").schema(4));
    h.persona("A", |p| p.schema(3));
    h.persona("B", |p| p.migrating(3, 4));
    h.current(&a);
    let tuning = mlc_subzero::releases::ReleaseTuning { probation: Duration::from_secs(30), ..fast_tuning() };
    let mut w = h.start(Opts { tuning, ..Opts::default() }).await;
    w.wait_mlcd_start(1).await;
    w.activate(&b).await.unwrap();
    wait_probation_started(&w.home).await;
    assert_eq!(w.db(), MIGRATED_DB);

    // Still `Active`: the migration belongs to this activation, so the snapshot may go back.
    w.rollback().await.expect("rollback during the probation");
    wait_rolled_back(&w).await;
    assert_eq!(w.db(), OLD_DB);
    assert_eq!(w.migrated_files().len(), 3, "the migrated database and its WAL are kept: {:?}", w.migrated_files());
    w.wait_mlcd_start(3).await;
    assert_eq!(w.starts(), ["A", "B", "A"]);
    assert_eq!(w.current(), Some(a));
    // Still being tried when the user went back: neither proven nor failed, so it can be activated again.
    assert_eq!(w.release(&b).await.status, ReleaseStatus::Staged);
    assert!(w.rolled_back()[0].2.contains("restored from its backup"), "{}", w.rolled_back()[0].2);
    assert!(!w.home.join("backups/last-migration.json").exists(), "the restored migration's marker is gone: a later migration starts afresh");

    // The probation thread of B noticed it was superseded: it neither rolls back again nor declares B good.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(w.rolled_back().len(), 1);
    assert_eq!(w.release(&b).await.status, ReleaseStatus::Staged);
    assert!(!w.has_status_event(&b, ReleaseStatus::Good));
    // Shutdown is not held up by it either (it was a 30 s probation).
    let started = Instant::now();
    w.shutdown().await;
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_manual_rollback_works_without_a_running_mlcd_and_resumes_an_unmanaged_one() {
    // Not supervised: the link moves back, the (unmanaged) mlcd is told to work again.
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    let b = h.release(RelSpec::new("2.0.0", "B"));
    h.current(&a);
    let mut w = h.start(Opts { daemons: false, ..Opts::default() }).await;
    w.activate(&b).await.unwrap();
    w.wait_status(&b, ReleaseStatus::Good).await;
    let resumes = w.fake.resumes();
    w.rollback().await.unwrap();
    assert_eq!(w.current(), Some(a));
    assert_eq!(w.fake.resumes(), resumes + 1);
    assert!(w.starts().is_empty());
    let _: ReleaseId = b;
    w.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_left_active_by_a_restart_never_gets_its_snapshot_back() {
    // sub-zero was restarted in the middle of B's probation: B stays `Active` on disk, and the migration marker
    // is still "newer than the activation". Days later a rollback must not put the old snapshot over the data
    // written since: only the probation that THIS process is running may restore.
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A").schema(4));
    let b = h.release(RelSpec::new("2.0.0", "B").schema(4));
    h.current(&a);
    {
        let releases = Releases::new(&h.home);
        let _lock = releases.lock().unwrap();
        releases.switch_current(&b).unwrap();
        releases.set_status(&b, ReleaseStatus::Active).unwrap();
    }
    h.first_tag = "B".into();
    let backups = h.home.join("backups");
    std::fs::create_dir_all(&backups).unwrap();
    let snapshot = backups.join("malachite-v3-1000.db");
    std::fs::write(&snapshot, b"the snapshot from before the migration").unwrap();
    let marker = serde_json::json!({"from": 3, "to": 4, "backup": snapshot, "ms": now_ms() + 1_000});
    std::fs::write(backups.join("last-migration.json"), marker.to_string()).unwrap();
    let mut w = h.start(Opts::default()).await;
    w.wait_mlcd_start(1).await;
    assert_eq!(w.release(&b).await.status, ReleaseStatus::Active, "left in probation by the earlier sub-zero");

    w.rollback().await.expect("going back is allowed: A understands schema 4");
    assert_eq!(w.db(), OLD_DB, "the data stays exactly as it is: no snapshot was put over it");
    assert!(w.migrated_files().is_empty());
    assert_eq!(w.current(), Some(a));
    wait_rolled_back(&w).await;
    assert!(!w.rolled_back()[0].2.contains("restored"), "{}", w.rolled_back()[0].2);
    w.shutdown().await;
}

// ───────────── a rollback the user asked for ─────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_healthy_release_that_was_rolled_back_by_request_can_be_activated_again() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    let b = h.release(RelSpec::new("2.0.0", "B"));
    h.current(&a);
    let mut w = h.start(Opts::default()).await;
    w.wait_mlcd_start(1).await;
    w.activate(&b).await.unwrap();
    w.wait_status(&b, ReleaseStatus::Good).await;
    w.rollback().await.expect("the user goes back to A for now");
    assert_eq!(w.release(&b).await.status, ReleaseStatus::Good, "going back for a day does not condemn B");
    w.wait_mlcd_start(3).await;
    let again = w.activate(&b).await;
    assert!(again.is_ok(), "B passed its probation and was only rolled back on request, yet: {}", again.unwrap_err().message);
    w.wait_status(&b, ReleaseStatus::Good).await;
    w.shutdown().await;
}

// ───────────── rolling back to a local release (schema unknown to its manifest) ─────────────

/// A local (unsigned) release whose `mlcd` refuses a migrated database (unless it embeds schema 4), like an
/// older mlcd meeting `SchemaTooNew`: it exits 1 when `malachite.db` carries the "migrated" bytes. `embedded_schema`: the schema its
/// `mlcd` binary says it understands (0: says nothing, the manifest of a local release never does).
fn local_release_with_old_mlcd(home: &std::path::Path, version: &str, tag: &str, embedded_schema: u32) -> ReleaseId {
    use mlc_protocol::build::{BLOB_END, BLOB_START};
    use mlc_release::manifest::BINARIES;
    let dir = home.join(format!("localbuild-{tag}"));
    std::fs::create_dir_all(&dir).unwrap();
    for name in BINARIES {
        let mut bytes: Vec<u8> = match name {
            "mlcd" => {
                // An mlcd that understands schema 4 opens the migrated database; an older one does not.
                let check = if embedded_schema >= 4 { "" } else { "if grep -q 'migrated it' \"$MLC_HOME/malachite.db\"; then echo 'SchemaTooNew' >&2; exit 1; fi\n" };
                format!("#!/bin/bash\necho {tag} >> \"$MLC_HOME/starts.log\"\n{check}exec sleep 60\n").into_bytes()
            }
            "malachite-ui" => fake_ui(tag, version, 1, 1),
            other => format!("#!/bin/bash\n# {other} {tag}\n").into_bytes(),
        };
        if name == "mlcd" {
            let json = serde_json::json!({
                "product": "malachite", "component": "mlcd", "version": version, "commit": "dev",
                "channel": "dev", "api": 1, "min_peer_api": 1, "store_schema": embedded_schema,
            });
            bytes.extend(format!("{BLOB_START}{json}{BLOB_END}").into_bytes());
        }
        std::fs::write(dir.join(name), &bytes).unwrap();
        std::fs::set_permissions(dir.join(name), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    }
    let releases = Releases::new(home);
    let _lock = releases.lock().unwrap();
    ReleaseId::parse(&releases.import_local(&dir).unwrap().id).unwrap()
}

/// After B (schema 4) migrated the database and stood its probation, a rollback to local release `a` is asked for.
async fn migrate_then_ask_for_rollback(embedded_schema: u32) -> (World, ReleaseId, Result<ReleaseInfo, mlc_protocol::RpcError>) {
    let mut h = Home::new();
    let a = local_release_with_old_mlcd(&h.home, "1.0.0", "A", embedded_schema);
    h.personas.insert(
        "A".into(),
        Persona { version: "1.0.0".into(), commit: "dev".into(), api: 1, store_schema: 3, hello: HelloMode::Normal, quiesce: QuiesceMode::Answer, migrate: None },
    );
    // B (signed, schema 4) migrates the database from 3 to 4 on its first Hello.
    let b = h.release(RelSpec::new("2.0.0", "B").schema(4));
    h.persona("B", |p| p.migrating(3, 4));
    h.current(&a);
    let w = h.start(Opts::default()).await;
    w.wait_mlcd_start(1).await;
    w.activate(&b).await.unwrap();
    w.wait_status(&b, ReleaseStatus::Good).await;
    assert_eq!(w.db(), MIGRATED_DB, "B migrated the database");
    let r = w.rollback().await;
    (w, b, r)
}

/// J6: a local release's manifest has `store_schema` 0 (unknown). Going back to it after the release being left
/// migrated the database used to skip the "can it open this database?" guard, and mlcd then crash-looped on a
/// database it cannot open with no fallback.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_to_a_release_of_unknown_schema_is_refused_when_the_database_was_migrated_since() {
    let (mut w, b, r) = migrate_then_ask_for_rollback(0).await;
    let e = r.expect_err("A may not be able to open the migrated database");
    assert_eq!(e.code, mlc_protocol::ErrorCode::Conflict);
    assert!(e.message.contains("does not say which database schema it understands") && e.message.contains("schema 3 to 4"), "{e}");
    assert_eq!(w.current(), Some(b), "refused: still on B");
    assert_eq!(w.db(), MIGRATED_DB);
    assert_eq!(w.starts(), ["A", "B"], "nothing was restarted");
    w.shutdown().await;
}

/// ... but a local release whose `mlcd` embeds the schema it understands is judged like any other: here it
/// understands only schema 3, and the database is at 4.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_schema_of_a_local_release_is_read_from_its_embedded_identity() {
    let (mut w, _b, r) = migrate_then_ask_for_rollback(3).await;
    let e = r.expect_err("A understands schema 3, the database is at 4");
    assert!(e.message.contains("database is at schema 4") && e.message.contains("only understands schema 3"), "{e}");
    w.shutdown().await;
}

/// A local release that embeds schema 4 can open the database: the rollback goes through and mlcd runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_release_that_embeds_the_current_schema_can_be_rolled_back_to() {
    let (mut w, _b, r) = migrate_then_ask_for_rollback(4).await;
    r.expect("A understands schema 4");
    w.wait_mlcd_start(3).await;
    assert!(w.daemons().await.iter().any(|d| d.name == "mlcd" && d.running.is_some()));
    w.shutdown().await;
}
