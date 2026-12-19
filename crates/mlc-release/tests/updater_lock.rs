//! One staging at a time (spec §4.1: `releases/.lock`), and a staging that is abandoned (the future dropped)
//! cleans up after itself.
#![cfg(feature = "fetch")]

mod support;

use mlc_release::ReleaseError;
use mlc_release::updater::{Available, CheckOutcome, Updater};
use std::sync::Arc;
use support::*;

const MLC: &str = "/stable/macos-aarch64/files/0.3.0/bin/mlc";

fn nop() -> impl Fn(&str, u64, u64) + Send + Sync {
    |_, _, _| {}
}

async fn found(updater: &Updater) -> Box<Available> {
    match updater.check().await.unwrap() {
        CheckOutcome::Available(f) => f,
        other => panic!("expected an available release, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_stage_while_one_is_running_is_locked_out() {
    let rig = Rig::new(Kind::Http).await;
    rig.world.publish(&Release::new("0.3.0"));
    let server = rig.server.as_ref().unwrap();
    let first = Arc::new(rig.world.http_updater(server));
    let second = rig.world.http_updater(server);
    let release = found(&first).await;
    // The first staging stalls on `mlc` for a while, holding the lock.
    server.rule(MLC, Rule::Delay(3000));

    let (u, r) = (Arc::clone(&first), (*release).clone());
    let running = tokio::spawn(async move { u.stage(&r, &|_: &str, _, _| {}).await });
    assert!(server.wait_for_hits("bin/mlc", 2, 10).await, "the first staging never reached the slow artifact");

    let err = second.stage(&release, &nop()).await.unwrap_err();
    assert!(matches!(err, ReleaseError::Locked), "{err:?}");
    // Checking is not blocked by a staging in progress, and the live staging directory was not disturbed.
    assert!(matches!(second.check().await.unwrap(), CheckOutcome::Available(_)));
    assert_eq!(rig.world.staging_leftovers().len(), 1, "the first staging is still there");

    let info = running.await.unwrap().unwrap();
    assert!(rig.world.staging_leftovers().is_empty());
    // With the lock free again the second one is simply told what is already installed.
    assert_eq!(second.stage(&release, &nop()).await.unwrap(), info);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_release_lock_stops_a_stage_before_any_download() {
    let rig = Rig::new(Kind::Http).await;
    rig.world.publish(&Release::new("0.3.0"));
    let release = found(&rig.updater).await;
    let before = rig.artifact_requests();

    let releases = rig.world.releases();
    let held = releases.lock().unwrap();
    let err = rig.updater.stage(&release, &nop()).await.unwrap_err();
    assert!(matches!(err, ReleaseError::Locked), "{err:?}");
    assert_eq!(rig.artifact_requests(), before, "nothing was downloaded");
    assert!(rig.world.staging_leftovers().is_empty() && rig.world.installed_ids().is_empty());

    drop(held);
    rig.updater.stage(&release, &nop()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_a_stage_in_flight_removes_its_staging_and_frees_the_lock() {
    let rig = Rig::new(Kind::Http).await;
    rig.world.publish(&Release::new("0.3.0"));
    let release = found(&rig.updater).await;
    let server = rig.server.as_ref().unwrap();
    server.rule(MLC, Rule::Delay(5000));

    // The caller gives up (UpdateCancel, a shutdown) while the download is in flight: the future is dropped.
    let progress = nop();
    tokio::select! {
        done = rig.updater.stage(&release, &progress) => panic!("the stage should still have been waiting for the slow artifact: {done:?}"),
        reached = server.wait_for_hits("bin/mlc", 2, 20) => assert!(reached, "the stage never reached the slow artifact"),
    }

    assert!(rig.world.staging_leftovers().is_empty(), "the abandoned staging directory is removed");
    assert!(rig.world.installed_ids().is_empty());
    assert!(rig.world.releases().lock().is_ok(), "the lock is free");

    server.clear_rules();
    rig.updater.stage(&release, &nop()).await.unwrap();
}
