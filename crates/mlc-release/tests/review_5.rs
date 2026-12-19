//! Adversarial review 5: freeze, replay and clock manipulation (docs/specs/updates.md §5.6 steps 7 and 8).
//!
//! * `a_clock_set_back_must_not_revive_a_manifest_that_already_expired`: expiry is judged only against the local
//!   clock. `state.json` already records `last_check_ms` (also after a failed check), but it is never used as
//!   a floor, so whoever can move the clock back (an on-path NTP attacker) turns an expired, replayed manifest
//!   into a fresh one: the freeze/replay window that `expires_ms` exists to close stays open.
//! * `an_older_publication_of_the_same_version_is_not_a_fresh_offer`: the rollback floor is a version only, so a
//!   validly signed but earlier publication of the same version (different commit) is accepted (spec 5.6 step
//!   8 says "equal is accepted", which is the hole: nothing orders two publications of one version).
#![cfg(feature = "fetch")]

mod support;

use mlc_release::updater::CheckOutcome;
use support::*;

fn two_hours_later() -> u64 {
    NOW + 2 * HOUR
}

#[tokio::test]
async fn a_clock_set_back_must_not_revive_a_manifest_that_already_expired() {
    let world = World::new();
    let mut release = Release::new("0.3.0");
    release.expires_ms = NOW + HOUR;
    world.publish(&release);

    let mut updater = world.file_updater();
    // Time passes: the manifest expires and the updater notices (and records that it looked at `NOW + 2h`).
    updater.now_ms = two_hours_later;
    let err = updater.check().await.unwrap_err();
    assert!(matches!(err, mlc_release::ReleaseError::Expired { .. }), "{err:?}");
    assert_eq!(world.state().last_check_ms, Some(NOW + 2 * HOUR));

    // The attacker sets the clock back to a time before the expiry and replays the very same files.
    updater.now_ms = fixed_now;
    let again = updater.check().await;
    assert!(
        again.is_err(),
        "the clock went backwards past a check already recorded in state.json (last_check_ms = now + 2h), yet the expired \
         manifest is offered again as a valid update: {:?}",
        again.map(|o| matches!(o, CheckOutcome::Available(_)))
    );
}

#[tokio::test]
async fn an_older_publication_of_the_same_version_is_not_a_fresh_offer() {
    let world = World::new();
    let updater = world.file_updater();

    // The maintainers' current publication of 0.3.0.
    let mut current = Release::new("0.3.0");
    current.commit = "bbbbbbbbbbbb".into();
    current.published_ms = NOW - HOUR;
    world.publish(&current);
    let CheckOutcome::Available(found) = updater.check().await.unwrap() else { panic!("expected an update") };
    assert_eq!(found.summary.commit, "bbbbbbbbbbbb");

    // An attacker replays an earlier, still unexpired signed publication of the same version (another commit,
    // published a month before).
    let mut old = Release::new("0.3.0");
    old.commit = "aaaaaaaaaaaa".into();
    old.published_ms = NOW - 30 * DAY;
    old.expires_ms = NOW + 10 * DAY;
    world.publish(&old);

    let replay = updater.check().await;
    assert!(
        !matches!(replay, Ok(CheckOutcome::Available(ref f)) if f.summary.commit == "aaaaaaaaaaaa"),
        "an earlier publication (commit aaaaaaaaaaaa, published 30 days before the one already seen) of the same version is \
         offered as the update: the floor remembers a version, not which publication it saw"
    );
}
