//! Key rotation through the feed (spec §5.5): a statement signed by the current set is applied, stored, and
//! from then on the new key signs; anything else is refused and leaves nothing behind.
#![cfg(feature = "fetch")]

mod support;

use mlc_release::keys::{KeyStatement, TrustedKeys};
use mlc_release::updater::{CheckOutcome, stored_keys_path};
use mlc_release::ReleaseError;
use std::os::unix::fs::PermissionsExt;
use support::*;

const NEXT: u64 = STORED_SERIAL + 1;

fn stored(world: &World) -> TrustedKeys {
    TrustedKeys::parse(&std::fs::read(stored_keys_path(&world.home)).unwrap()).unwrap()
}

fn key_ids(keys: &TrustedKeys) -> Vec<String> {
    keys.keys.iter().map(|k| k.keyid.clone()).collect()
}

/// Publish a statement `(bytes, sig)` and, when asked, a manifest of 0.3.0 signed by `manifest_signer`.
fn publish(world: &World, st: &(Vec<u8>, Vec<u8>), manifest_signer: &Signer) {
    world.publish_statement(&st.0, Some(&st.1));
    Release::new("0.3.0").publish(&world.feed, manifest_signer);
}

async fn rotation_applied_and_the_new_key_signs(kind: Kind) {
    let rig = Rig::new(kind).await;
    let (old, new) = (&rig.world.signer, Signer::new());
    publish(&rig.world, &statement(old, NEXT, NOW - HOUR, &[&new]), &new);

    // Statement first, then the manifest, which only the new key signed.
    let CheckOutcome::Available(found) = rig.updater.check().await.unwrap() else { panic!("expected an update") };
    assert_eq!(found.summary.signed_by, vec![new.keyid.clone()]);

    let keys = stored(&rig.world);
    assert_eq!((keys.serial, key_ids(&keys)), (NEXT, vec![new.keyid.clone()]));
    assert_eq!(std::fs::metadata(stored_keys_path(&rig.world.home)).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(rig.world.state().keys_serial, NEXT);
    // And the new key's release stages.
    rig.updater.stage(&found, &|_, _, _| {}).await.unwrap();

    // The statement stays on the feed forever: serving it again changes nothing and is not an error.
    let again = rig.updater.check().await.unwrap();
    assert!(matches!(again, CheckOutcome::Available(_)));
    assert_eq!(stored(&rig.world).serial, NEXT);

    // The old key is gone: what it signs is no longer trusted.
    Release::new("0.4.0").publish(&rig.world.feed, old);
    assert!(matches!(rig.updater.check().await.unwrap_err(), ReleaseError::BadSignature(_)));
    assert_eq!(rig.world.state().highest_seen("stable").unwrap().to_string(), "0.3.0", "an untrusted manifest never moves the floor");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_rotation_applied_and_the_new_key_signs() {
    rotation_applied_and_the_new_key_signs(Kind::Http).await;
}

#[tokio::test]
async fn file_rotation_applied_and_the_new_key_signs() {
    rotation_applied_and_the_new_key_signs(Kind::File).await;
}

#[tokio::test]
async fn a_rotation_with_overlap_keeps_both_keys_valid() {
    let rig = Rig::new(Kind::File).await;
    let (old, new) = (&rig.world.signer, Signer::new());
    publish(&rig.world, &statement(old, NEXT, NOW - HOUR, &[old, &new]), old);
    assert!(matches!(rig.updater.check().await.unwrap(), CheckOutcome::Available(_)));
    assert_eq!(key_ids(&stored(&rig.world)), vec![old.keyid.clone(), new.keyid.clone()]);
    Release::new("0.3.0").publish(&rig.world.feed, &new);
    assert!(matches!(rig.updater.check().await.unwrap(), CheckOutcome::Available(_)));
}

#[tokio::test]
async fn rotations_chain_when_each_is_signed_by_the_set_before() {
    let rig = Rig::new(Kind::File).await;
    let (a, b, c) = (&rig.world.signer, Signer::new(), Signer::new());
    publish(&rig.world, &statement(a, NEXT, NOW - HOUR, &[&b]), &b);
    rig.updater.check().await.unwrap();
    // The next statement replaces the first on the feed; b signs it.
    publish(&rig.world, &statement(&b, NEXT + 1, NOW - HOUR, &[&c]), &c);
    let CheckOutcome::Available(found) = rig.updater.check().await.unwrap() else { panic!() };
    assert_eq!(found.summary.signed_by, vec![c.keyid.clone()]);
    assert_eq!((stored(&rig.world).serial, rig.world.state().keys_serial), (NEXT + 1, NEXT + 1));
}

#[tokio::test]
async fn a_client_that_missed_a_rotation_cannot_skip_it() {
    let rig = Rig::new(Kind::File).await;
    let (a, b, c) = (&rig.world.signer, Signer::new(), Signer::new());
    let _ = a;
    // Only the second statement (b -> c) is on the feed; this client still trusts only `a`.
    publish(&rig.world, &statement(&b, NEXT + 1, NOW - HOUR, &[&c]), &c);
    let err = rig.updater.check().await.unwrap_err();
    assert!(matches!(err, ReleaseError::BadSignature(_)), "{err:?}");
    assert_eq!(stored(&rig.world).serial, STORED_SERIAL);
}

async fn an_unsigned_rotation_is_rejected(kind: Kind) {
    let rig = Rig::new(kind).await;
    let mallory = Signer::new();
    let (bytes, _) = statement(&mallory, NEXT, NOW - HOUR, &[&mallory]);
    Release::new("0.3.0").publish(&rig.world.feed, &mallory);

    // No signature file at all.
    rig.world.publish_statement(&bytes, None);
    let err = rig.updater.check().await.unwrap_err();
    assert!(matches!(err, ReleaseError::BadSignature(_)), "{err:?}");
    // An empty signature list.
    rig.world.publish_statement(&bytes, Some(br#"{"format":1,"signatures":[]}"#));
    assert!(matches!(rig.updater.check().await.unwrap_err(), ReleaseError::BadSignature(_)));
    // Signed by a key nobody trusts (the attacker signs their own rotation and their own manifest).
    publish(&rig.world, &statement(&mallory, NEXT, NOW - HOUR, &[&mallory]), &mallory);
    assert!(matches!(rig.updater.check().await.unwrap_err(), ReleaseError::BadSignature(_)));
    // A signature of the genuine key over *different* bytes.
    let genuine = statement(&rig.world.signer, NEXT, NOW - HOUR, &[&rig.world.signer]);
    rig.world.publish_statement(&bytes, Some(&genuine.1));
    assert!(matches!(rig.updater.check().await.unwrap_err(), ReleaseError::BadSignature(_)));

    // Nothing was stored, nothing remembered, no manifest was believed.
    assert_eq!(stored(&rig.world).serial, STORED_SERIAL);
    assert_eq!(key_ids(&stored(&rig.world)), vec![rig.world.signer.keyid.clone()]);
    let state = rig.world.state();
    assert_eq!((state.keys_serial, state.highest_seen("stable")), (0, None));
    if let Some(server) = &rig.server {
        assert!(server.hits_for("release.json").is_empty(), "a bad statement stops the check before the manifest is fetched");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_an_unsigned_rotation_is_rejected() {
    an_unsigned_rotation_is_rejected(Kind::Http).await;
}

#[tokio::test]
async fn file_an_unsigned_rotation_is_rejected() {
    an_unsigned_rotation_is_rejected(Kind::File).await;
}

#[tokio::test]
async fn a_revoked_key_cannot_forge_its_own_replacement() {
    let rig = Rig::new(Kind::File).await;
    let (a, b, evil) = (&rig.world.signer, Signer::new(), Signer::new());
    publish(&rig.world, &statement(a, NEXT, NOW - HOUR, &[&b]), &b);
    rig.updater.check().await.unwrap();
    // `a` is revoked. Whoever still holds it signs a rotation to a key of their own.
    publish(&rig.world, &statement(a, NEXT + 1, NOW - HOUR, &[a, &evil]), &evil);
    assert!(matches!(rig.updater.check().await.unwrap_err(), ReleaseError::BadSignature(_)));
    assert_eq!(key_ids(&stored(&rig.world)), vec![b.keyid.clone()]);
}

#[tokio::test]
async fn a_statement_that_is_not_newer_is_ignored_without_being_trusted() {
    let rig = Rig::new(Kind::File).await;
    let mallory = Signer::new();
    rig.world.publish(&Release::new("0.3.0"));
    // Equal and lower serials, signed by nobody useful: skipped, the check carries on with the stored keys.
    for serial in [STORED_SERIAL, STORED_SERIAL - 1, 0, 1] {
        let st = statement(&mallory, serial, NOW - HOUR, &[&mallory]);
        rig.world.publish_statement(&st.0, Some(&st.1));
        assert!(matches!(rig.updater.check().await.unwrap(), CheckOutcome::Available(_)), "serial {serial}");
    }
    // Even garbage that is not a statement at all, as long as it does not claim a higher serial.
    rig.world.publish_statement(b"{\"serial\": 3, \"junk\": true}", Some(b"nope"));
    assert!(matches!(rig.updater.check().await.unwrap(), CheckOutcome::Available(_)));
    assert_eq!(key_ids(&stored(&rig.world)), vec![rig.world.signer.keyid.clone()]);
    assert_eq!(rig.world.state().keys_serial, 0);
}

#[tokio::test]
async fn a_malformed_statement_that_claims_to_be_newer_fails_the_check() {
    let rig = Rig::new(Kind::File).await;
    rig.world.publish(&Release::new("0.3.0"));
    let a = &rig.world.signer;
    // Signed by the right key but nonsense: no keys (would end updates for good), and not even JSON.
    let empty = statement(a, NEXT, NOW - HOUR, &[]);
    rig.world.publish_statement(&empty.0, Some(&empty.1));
    assert!(matches!(rig.updater.check().await.unwrap_err(), ReleaseError::BadKeys(_)));
    let not_json = b"serial: 99999999";
    rig.world.publish_statement(not_json, Some(&a.sig_file(not_json)));
    assert!(matches!(rig.updater.check().await.unwrap_err(), ReleaseError::BadKeys(_) | ReleaseError::BadSignature(_)));
    let wrong_shape = br#"{"serial": 99999999, "issued_ms": 1, "keys": "none"}"#;
    rig.world.publish_statement(wrong_shape, Some(&a.sig_file(wrong_shape)));
    assert!(matches!(rig.updater.check().await.unwrap_err(), ReleaseError::BadKeys(_)));
    assert_eq!(stored(&rig.world).serial, STORED_SERIAL);
    assert_eq!(rig.world.state().keys_serial, 0);
}

#[tokio::test]
async fn a_statement_dated_in_the_future_is_refused() {
    let rig = Rig::new(Kind::File).await;
    let new = Signer::new();
    publish(&rig.world, &statement(&rig.world.signer, NEXT, NOW + HOUR, &[&new]), &new);
    assert!(matches!(rig.updater.check().await.unwrap_err(), ReleaseError::FromTheFuture));
    assert_eq!(stored(&rig.world).serial, STORED_SERIAL);
}

#[tokio::test]
async fn a_rotation_survives_a_manifest_that_then_fails() {
    let rig = Rig::new(Kind::File).await;
    let (old, new) = (&rig.world.signer, Signer::new());
    // The statement is good; the manifest is signed by neither key.
    publish(&rig.world, &statement(old, NEXT, NOW - HOUR, &[&new]), &Signer::new());
    assert!(matches!(rig.updater.check().await.unwrap_err(), ReleaseError::BadSignature(_)));
    // The rotation itself was legitimate and is kept (and remembered).
    assert_eq!((stored(&rig.world).serial, rig.world.state().keys_serial), (NEXT, NEXT));
}

#[tokio::test]
async fn a_deleted_or_replaced_rotation_file_is_detected_not_forgiven() {
    let rig = Rig::new(Kind::File).await;
    let (old, new) = (&rig.world.signer, Signer::new());
    publish(&rig.world, &statement(old, NEXT, NOW - HOUR, &[&new]), &new);
    rig.updater.check().await.unwrap();
    let path = stored_keys_path(&rig.world.home);
    let good = std::fs::read(&path).unwrap();

    // Deleted: the embedded set would trust whatever it trusts (here nothing, but in general the revoked key).
    std::fs::remove_file(&path).unwrap();
    let err = rig.updater.check().await.unwrap_err();
    assert!(matches!(err, ReleaseError::BadKeys(ref m) if m.contains("older copy")), "{err:?}");
    // Replaced by the previous generation: refused for the same reason.
    rig.world.trust(&[old], STORED_SERIAL);
    assert!(matches!(rig.updater.check().await.unwrap_err(), ReleaseError::BadKeys(_)));
    // Damaged: refused, never silently replaced by the embedded set.
    std::fs::write(&path, b"{ not json").unwrap();
    assert!(matches!(rig.updater.check().await.unwrap_err(), ReleaseError::BadKeys(_)));
    // And staging refuses too.
    let found = {
        std::fs::write(&path, &good).unwrap();
        match rig.updater.check().await.unwrap() {
            CheckOutcome::Available(f) => f,
            other => panic!("{other:?}"),
        }
    };
    std::fs::write(&path, b"[]").unwrap();
    assert!(matches!(rig.updater.stage(&found, &|_, _, _| {}).await.unwrap_err(), ReleaseError::BadKeys(_)));
    // Restored: everything works again.
    std::fs::write(&path, &good).unwrap();
    rig.updater.stage(&found, &|_, _, _| {}).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_checkers_applying_the_same_rotation_agree() {
    let rig = Rig::new(Kind::File).await;
    let (old, new) = (&rig.world.signer, Signer::new());
    publish(&rig.world, &statement(old, NEXT, NOW - HOUR, &[&new]), &new);
    let second = rig.world.file_updater();
    let (a, b) = tokio::join!(rig.updater.check(), second.check());
    assert!(matches!(a.unwrap(), CheckOutcome::Available(_)));
    assert!(matches!(b.unwrap(), CheckOutcome::Available(_)));
    assert_eq!((stored(&rig.world).serial, rig.world.state().keys_serial), (NEXT, NEXT));
    let leftovers: Vec<_> = std::fs::read_dir(rig.world.home.join("updates")).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.contains(".tmp-")).collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

/// A signed statement for `signer`'s successors, whose keys carry the given windows `(not_before_ms, not_after_ms)`.
fn windowed_statement(world: &World, threshold: u32, keys: &[(&Signer, u64, Option<u64>)]) -> (Vec<u8>, Vec<u8>) {
    let keys = keys
        .iter()
        .map(|(signer, not_before_ms, not_after_ms)| {
            let mut key = signer.trusted();
            key.not_before_ms = *not_before_ms;
            key.not_after_ms = *not_after_ms;
            key
        })
        .collect();
    let st = KeyStatement { format: 1, serial: NEXT, issued_ms: NOW - HOUR, threshold, keys };
    let bytes = serde_json::to_vec(&st).unwrap();
    let sig = world.signer.sig_file(&bytes);
    (bytes, sig)
}

#[tokio::test]
async fn a_rotation_to_a_set_that_cannot_sign_is_refused_not_stored() {
    // A set that nobody can sign with would replace the old keys, fail every manifest and leave no way to sign a
    // corrective statement: expired, not yet valid, and a threshold above the number of usable keys.
    let (a, b) = (Signer::new(), Signer::new());
    for (what, threshold, keys) in [
        ("an expired key", 1, vec![(&a, 0, Some(1))]),
        ("a key that is not valid yet", 1, vec![(&a, NOW + 24 * HOUR, None)]),
        ("a threshold above the usable keys", 2, vec![(&a, 0, None), (&b, 0, Some(1))]),
    ] {
        let rig = Rig::new(Kind::File).await;
        rig.world.publish(&Release::new("0.3.0"));
        let st = windowed_statement(&rig.world, threshold, &keys);
        rig.world.publish_statement(&st.0, Some(&st.1));
        let err = rig.updater.check().await.unwrap_err();
        assert!(matches!(err, ReleaseError::BadKeys(_)), "{what}: {err:?}");
        assert_eq!(stored(&rig.world).serial, STORED_SERIAL, "{what}: the unusable set was stored");
        assert_eq!(rig.world.state().keys_serial, 0, "{what}");
    }
}

#[tokio::test]
async fn a_rotation_to_a_set_with_enough_usable_keys_is_still_applied() {
    // One dead key beside a live one is fine (threshold 1): retiring a key by window is how rotation overlaps work.
    let rig = Rig::new(Kind::File).await;
    let (live, dead) = (Signer::new(), Signer::new());
    let st = windowed_statement(&rig.world, 1, &[(&live, 0, None), (&dead, 0, Some(1))]);
    publish(&rig.world, &st, &live);
    assert!(matches!(rig.updater.check().await.unwrap(), CheckOutcome::Available(_)));
    assert_eq!(stored(&rig.world).serial, NEXT);
}
