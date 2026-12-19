//! Release activation end to end (docs/specs/updates.md §7): an in-process sub-zero, a temp `MLC_HOME`,
//! releases built by hand, a fake mlcd on a real socket and "daemon" scripts as the mlcd processes.
//! The failure paths are in `activate_refusals.rs` and `activate_rollback.rs`.

mod activate_common;

use activate_common::*;
use mlc_protocol::subzero::*;
use mlc_protocol::ErrorCode;
use mlc_release::layout::Releases;
use mlc_subzero::releases::{read_last_activation, ActivationOutcome};
use std::time::Duration;

fn mlcd_info(daemons: &[DaemonInfo]) -> &DaemonInfo { daemons.iter().find(|d| d.name == "mlcd").expect("mlcd daemon") }

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn activation_quiesces_switches_restarts_checks_and_settles_good() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    let b = h.release(RelSpec::new("2.0.0", "B"));
    h.current(&a);
    let mut w = h.start(Opts::default()).await;
    w.wait_mlcd_start(1).await;
    assert_eq!(w.starts(), ["A"]);
    assert_eq!(w.bindirs(), [w.stable_bin()], "mlcd starts through the stable `current` path");
    let before = w.releases().await;
    let (ra, rb) = (before.iter().find(|r| r.id == a.as_str()).unwrap(), before.iter().find(|r| r.id == b.as_str()).unwrap());
    assert!(ra.active && ra.status == ReleaseStatus::Good && ra.signed);
    assert!(!rb.active && rb.status == ReleaseStatus::Staged && !rb.previous);

    let answered = w.activate(&b).await.expect("activation is accepted");
    // The answer means "the switch is committed", not "everything is done".
    assert!(answered.active && answered.status == ReleaseStatus::Active);
    assert_eq!(w.current(), Some(b.clone()));
    assert_eq!(w.previous(), Some(a.clone()));
    assert_eq!(w.fake.quiesces(), [100], "mlcd was quiesced with the requested drain");
    assert_eq!(w.release(&b).await.status, ReleaseStatus::Active, "probation has not ended yet");
    let outcome = read_last_activation(&w.home).expect("the outcome is on disk before mlcd restarts");
    assert_eq!((outcome.id.as_str(), outcome.outcome), (b.as_str(), ActivationOutcome::Applied));

    w.wait_status(&b, ReleaseStatus::Good).await;
    // mlcd restarted once, from the new release's binary, through the same stable directory.
    assert_eq!(w.starts(), ["A", "B"]);
    assert_eq!(w.bindirs(), [w.stable_bin(), w.stable_bin()]);
    let daemons = w.daemons().await;
    let m = mlcd_info(&daemons);
    assert!(m.running.is_some() && !m.stale, "{m:?}");
    assert_eq!(m.binary.as_deref(), Some(w.releases_dir().join(b.as_str()).join("bin/mlcd").canonicalize().unwrap().as_path()));

    let after = w.releases().await;
    let (ra, rb) = (after.iter().find(|r| r.id == a.as_str()).unwrap(), after.iter().find(|r| r.id == b.as_str()).unwrap());
    assert!(rb.active && !rb.previous && rb.status == ReleaseStatus::Good && rb.activated_ms.is_some());
    assert!(ra.previous && !ra.active && ra.status == ReleaseStatus::Good);
    // Events: B Active (with the old release's flags), then B Good. Nothing rolled back.
    // The status is on disk a moment before its event is on the bus.
    w.wait("the Good event", |ev| ev.iter().any(|e| matches!(e, SzEvent::ReleaseChanged(r) if r.id == b.as_str() && r.status == ReleaseStatus::Good))).await;
    assert!(w.has_status_event(&b, ReleaseStatus::Active));
    assert!(w.log.lock().iter().any(|e| matches!(e, SzEvent::ReleaseChanged(r) if r.id == a.as_str() && r.previous)));
    assert!(w.rolled_back().is_empty());
    // The probation does not rewrite the outcome (the mlcd that came up read `applied`).
    assert_eq!(read_last_activation(&w.home).unwrap().outcome, ActivationOutcome::Applied);
    w.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_mlcd_without_quiesce_does_not_stop_the_activation() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    let b = h.release(RelSpec::new("2.0.0", "B"));
    h.persona("A", |p| p.refusing_quiesce());
    h.current(&a);
    let mut w = h.start(Opts::default()).await;
    w.wait_mlcd_start(1).await;
    w.activate(&b).await.expect("an mlcd that does not know Quiesce is not a reason to refuse");
    w.wait_status(&b, ReleaseStatus::Good).await;
    assert_eq!(w.fake.quiesces(), [100], "it was asked");
    assert_eq!(w.starts(), ["A", "B"]);
    w.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unsupervised_mlcd_gets_the_switch_and_a_resume_but_no_restart() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    let b = h.release(RelSpec::new("2.0.0", "B"));
    h.current(&a);
    let mut w = h.start(Opts { daemons: false, ..Opts::default() }).await;
    w.activate(&b).await.unwrap();
    w.wait_status(&b, ReleaseStatus::Good).await;
    assert_eq!(w.current(), Some(b.clone()));
    assert_eq!(w.fake.quiesces(), [100]);
    assert_eq!(w.fake.resumes(), 1, "nobody restarts it, so it must be able to work again");
    assert!(w.starts().is_empty(), "sub-zero started nothing");
    w.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_release_is_checked_by_version_and_api_only() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    let l = h.local_release("7.7.7", "L");
    h.current(&a);
    let mut w = h.start(Opts::default()).await;
    w.wait_mlcd_start(1).await;
    let listed = w.release(&l).await;
    assert!(!listed.signed && listed.signed_by.is_empty() && listed.status == ReleaseStatus::Staged, "{listed:?}");
    assert_eq!(listed.store_schema, 0, "a local build does not know its schema");
    // schema 0 = unknown is not a downgrade (the running mlcd is at 4); the daemon says commit `dev` while the
    // manifest carries the digest: only version and api are compared.
    w.activate(&l).await.expect("a local release is not refused for its unknown schema");
    w.wait_status(&l, ReleaseStatus::Good).await;
    assert_eq!(w.starts(), ["A", "L"]);
    assert!(w.rolled_back().is_empty());
    w.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listing_reports_flags_statuses_and_whether_subzero_differs() {
    let mut h = Home::new();
    let sa = RelSpec::new("1.0.0", "A");
    let a = h.release(sa.clone());
    let b = h.release(RelSpec::new("2.0.0", "B"));
    let l = h.local_release("7.7.7", "L");
    h.current(&a);
    // The "running sub-zero" is a file with exactly A's `subzero` bytes.
    let running = h.home.join("running-subzero");
    std::fs::write(&running, "#!/bin/bash\n# subzero A\n").unwrap();
    let mut w = h
        .start(Opts { daemons: false, tuning: mlc_subzero::releases::ReleaseTuning { subzero_exe: Some(running), ..fast_tuning() }, ..Opts::default() })
        .await;
    let list = w.releases().await;
    assert_eq!(list.len(), 3);
    let get = |id: &mlc_release::manifest::ReleaseId| list.iter().find(|r| r.id == id.as_str()).unwrap();
    assert!(get(&a).active && !get(&a).subzero_differs, "same bytes as the running subzero");
    assert!(!get(&b).active && get(&b).subzero_differs, "another subzero: restart sub-zero to finish updating");
    assert!(get(&l).subzero_differs && !get(&l).signed);
    // Make B previous by switching under sub-zero's feet: the flags follow the links.
    {
        let releases = Releases::new(&w.home);
        let _lock = releases.lock().unwrap();
        releases.switch_current(&b).unwrap();
    }
    let list = w.releases().await;
    assert!(list.iter().find(|r| r.id == b.as_str()).unwrap().active);
    assert!(list.iter().find(|r| r.id == a.as_str()).unwrap().previous);
    // Newest first.
    assert!(list.windows(2).all(|p| p[0].installed_ms >= p[1].installed_ms));
    w.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switch_behind_sub_zeros_back_makes_mlcd_stale_with_one_event() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    let b = h.release(RelSpec::new("2.0.0", "B"));
    h.current(&a);
    let mut w = h.start(Opts::default()).await;
    w.wait_mlcd_start(1).await;
    assert!(!mlcd_info(&w.daemons().await).stale);
    {
        let releases = Releases::new(&w.home);
        let _lock = releases.lock().unwrap();
        releases.switch_current(&b).unwrap(); // what `mlc update apply` would do without sub-zero
    }
    w.wait("DaemonStale", |ev| ev.iter().any(|e| matches!(e, SzEvent::DaemonStale { name, .. } if name == "mlcd"))).await;
    tokio::time::sleep(Duration::from_millis(400)).await; // several scans
    let stale_events = w.log.lock().iter().filter(|e| matches!(e, SzEvent::DaemonStale { .. })).count();
    assert_eq!(stale_events, 1, "once per episode, not once per scan");
    let d = w.daemons().await;
    assert!(mlcd_info(&d).stale);
    assert!(w.log.lock().iter().any(|e| matches!(e, SzEvent::DaemonChanged(i) if i.name == "mlcd" && i.stale)));
    // RestartDaemon ends the episode: the new process runs B.
    w.call(SzRequest::RestartDaemon { name: "mlcd".into() }).await.unwrap();
    w.wait_mlcd_start(2).await;
    assert_eq!(w.starts(), ["A", "B"]);
    assert!(!mlcd_info(&w.daemons().await).stale);
    w.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutting_sub_zero_down_during_an_activation_rolls_nothing_back() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    let b = h.release(RelSpec::new("2.0.0", "B"));
    h.current(&a);
    let tuning = mlc_subzero::releases::ReleaseTuning { probation: Duration::from_secs(30), ..fast_tuning() };
    let mut w = h.start(Opts { tuning, ..Opts::default() }).await;
    w.wait_mlcd_start(1).await;
    w.activate(&b).await.unwrap();
    w.wait_mlcd_start(2).await;
    let home = w.home.clone();
    let events = w.log.clone();
    let started = std::time::Instant::now();
    w.shutdown().await;
    assert!(started.elapsed() < Duration::from_secs(15), "a 30 s probation must not hold the shutdown");
    // Give the activation thread a moment to notice, then check it changed nothing.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let releases = Releases::new(&home);
    assert_eq!(releases.current(), Some(b.clone()));
    assert_eq!(releases.get(&b).unwrap().status, ReleaseStatus::Active, "neither rolled back nor declared good");
    assert!(!events.lock().iter().any(|e| matches!(e, SzEvent::ReleaseRolledBack { .. })));
}

// ───────────────────────────── the UI (§7 step 6, §10.2) ─────────────────────────────

fn ui_builds(builds: SzResponse) -> Vec<UiBuild> {
    match builds {
        SzResponse::UiBuilds(v) => v,
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_ui_policy_runs_at_start_and_after_the_switch_and_a_misfit_falls_back() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    // B raises the API epoch: a custom UI built against api 1 / min_peer_api 1 no longer fits.
    let b = h.release(RelSpec::new("2.0.0", "B").api(2, 2));
    h.current(&a);
    let custom = h.home.join("custom-ui");
    std::fs::write(&custom, fake_ui("custom", "1.0.0", 1, 1)).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&custom, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut w = h.start(Opts { ui: true, ..Opts::default() }).await;
    w.wait_mlcd_start(1).await;

    // At start, installed mode: the release's UI is the current build (not the dev-mode file next to sub-zero).
    let builds = ui_builds(w.call(SzRequest::ListUiBuilds).await.unwrap());
    let current = builds.iter().find(|b| b.current).expect("a current build");
    assert_eq!((current.origin, current.release.as_deref()), (UiOrigin::Shipped, Some(a.as_str())), "{builds:#?}");

    // A person stages and applies a custom build that fits release A.
    let staged = match w.call(SzRequest::StageUiBuild { binary: custom.clone(), note: Some("mine".into()) }).await.unwrap() {
        SzResponse::UiBuild(b) => b,
        other => panic!("{other:?}"),
    };
    w.call(SzRequest::ApplyUiBuild { id: staged.id.clone() }).await.unwrap();

    w.activate(&b).await.unwrap();
    w.wait("UiFellBack", |ev| ev.iter().any(|e| matches!(e, SzEvent::UiFellBack { from, .. } if *from == staged.id))).await;
    w.wait_status(&b, ReleaseStatus::Good).await;
    let builds = ui_builds(w.call(SzRequest::ListUiBuilds).await.unwrap());
    let current = builds.iter().find(|b| b.current).unwrap();
    assert_eq!((current.origin, current.release.as_deref()), (UiOrigin::Shipped, Some(b.as_str())), "the new release's UI took over: {builds:#?}");
    let custom_now = builds.iter().find(|x| x.id == staged.id).unwrap();
    assert_eq!(custom_now.status, UiBuildStatus::Stale, "kept, not deleted");
    assert!(custom_now.previous);

    // RestartUi re-runs the policy and answers Ok; it records no acceptance (the shipped UI stays current).
    assert_eq!(w.call(SzRequest::RestartUi).await.unwrap(), SzResponse::Ok);
    let builds = ui_builds(w.call(SzRequest::ListUiBuilds).await.unwrap());
    assert_eq!(builds.iter().find(|b| b.current).unwrap().id, current.id);
    w.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_ui_needs_a_ui() {
    let mut h = Home::new();
    let a = h.release(RelSpec::new("1.0.0", "A"));
    h.current(&a);
    let mut w = h.start(Opts { daemons: false, ui: false, ..Opts::default() }).await;
    let e = w.call(SzRequest::RestartUi).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Unavailable, "{e}");
    w.shutdown().await;
}
