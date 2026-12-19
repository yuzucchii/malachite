//! A release that stood its probation is the moment to forget old releases and what killed downloads left
//! behind (`Releases::prune`, docs/specs/updates.md §4.1).

mod activate_common;

use activate_common::*;
use mlc_protocol::subzero::*;
use mlc_release::layout::{Releases, KEEP_RELEASES};
use std::time::{Duration, SystemTime};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_that_stood_its_probation_prunes_old_releases_and_stale_staging() {
    let mut h = Home::new();
    let mut ids = Vec::new();
    for n in 0..7 {
        ids.push(h.release(RelSpec::new(&format!("1.{n}.0"), &format!("R{n}"))));
    }
    // R1 is current and good; R0 is installed first (the oldest) and is neither current nor previous.
    h.current(&ids[1]);
    // The staging directory of a download that was killed long ago.
    let stale = h.home.join("releases/.staging-9.9.9+000000000000-1");
    std::fs::create_dir(&stale).unwrap();
    std::fs::File::open(&stale).unwrap().set_modified(SystemTime::now() - Duration::from_secs(3_600)).unwrap();
    let mut w = h.start(Opts::default()).await;
    w.wait_mlcd_start(1).await;
    assert_eq!(w.releases().await.len(), 7);

    let target = &ids[6];
    w.activate(target).await.unwrap();
    w.wait_status(target, ReleaseStatus::Good).await;
    // Pruning happens when `Good` is recorded.
    let end = std::time::Instant::now() + Duration::from_secs(5);
    while stale.exists() && std::time::Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!stale.exists(), "a stale staging directory is reclaimed");
    let left: Vec<String> = w.releases().await.into_iter().map(|r| r.id).collect();
    // The newest KEEP_RELEASES, current and previous stay; the rest is gone.
    assert_eq!(KEEP_RELEASES, 3);
    for keep in [&ids[6], &ids[5], &ids[4], &ids[1]] {
        assert!(left.contains(&keep.to_string()), "{keep} must stay: {left:?}");
    }
    for gone in [&ids[0], &ids[2], &ids[3]] {
        assert!(!left.contains(&gone.to_string()), "{gone} is old and unused: {left:?}");
        assert!(!w.releases_dir().join(gone.as_str()).exists());
    }
    assert_eq!(Releases::new(&w.home).current(), Some(target.clone()));
    assert_eq!(Releases::new(&w.home).previous(), Some(ids[1].clone()));
    w.shutdown().await;
}
