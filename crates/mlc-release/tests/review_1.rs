//! Adversarial review 1: key rotation abuse (docs/specs/updates.md §5.5).
//!
//! Each test states what a safe design must do and FAILS today.
//!
//! * `a_compromised_day_to_day_key_cannot_take_the_trust_root_away_from_the_offline_standby_key`:
//!   with threshold 1, any key of the set can sign a rotation. The daily release key therefore can rotate to
//!   a set of the attacker's own with serial `u64::MAX`; clients that applied it ignore the standby key's
//!   recovery statement (serial not higher) and no new embedded set can ever win either (stored serial higher).
#![cfg(feature = "fetch")]

mod support;

use mlc_release::updater::CheckOutcome;
use support::*;

// Known design gap, owner decision pending (docs/DECISIONS.md, decision 184): with threshold 1 any key of the set can sign a
// rotation, so a stolen day-to-day key can take the trust root. Fixing it needs roles (a rotation needs the offline key),
// a rotation threshold above 1, or a delay. Remote updates are off until a feed and a trusted key exist. Re-enable when decided.
#[ignore = "known design gap: key rotation takeover, decision 184"]
#[tokio::test]
async fn a_compromised_day_to_day_key_cannot_take_the_trust_root_away_from_the_offline_standby_key() {
    let world = World::new();
    let (release_key, standby, attacker, recovery) = (Signer::new(), Signer::new(), Signer::new(), Signer::new());
    // docs/RELEASING.md 3.1: the set holds the daily release key and the offline standby key, threshold 1.
    world.trust(&[&release_key, &standby], STORED_SERIAL);
    let updater = world.file_updater();

    // The attacker holds the release key (and the feed). One statement, signed by that single key of the set.
    let (bytes, sig) = statement(&release_key, u64::MAX, NOW - HOUR, &[&attacker]);
    world.publish_statement(&bytes, Some(&sig));
    Release::new("0.3.0").publish(&world.feed, &attacker);
    let first = updater.check().await;
    assert!(matches!(first, Ok(CheckOutcome::Available(_))), "the attacker's statement is applied: {first:?}");

    // The maintainers react exactly as docs/RELEASING.md section 8 says: the standby key (which was in the
    // set the client trusted) signs a rotation to a fresh key, and a release is signed by that key.
    let (bytes, sig) = statement(&standby, STORED_SERIAL + 1, NOW - HOUR, &[&recovery]);
    world.publish_statement(&bytes, Some(&sig));
    Release::new("0.4.0").publish(&world.feed, &recovery);

    let second = updater.check().await;
    assert!(
        matches!(second, Ok(CheckOutcome::Available(_))),
        "the offline standby key must be able to recover a client whose daily key was compromised, but the client \
         ignores the recovery statement (serial {} is not above u64::MAX) and keeps trusting the attacker: {second:?}",
        STORED_SERIAL + 1
    );
}
