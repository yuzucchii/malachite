//! Signatures, `verify_manifest` (§5.6 steps 1–8, in order) and rotation statements (§5.5). Work package A.

mod core_support;

use core_support::*;
use mlc_release::keys::{KeyStatement, SigEntry, SignatureFile, TrustedKeys};
use mlc_release::manifest::{MAX_MANIFEST_BYTES, MAX_SIGNATURE_BYTES, Manifest};
use mlc_release::verify::{DEFAULT_CLOCK_SKEW_MS, VerifyContext, verify_key_statement, verify_manifest, verify_signature};
use mlc_release::{ReleaseError, Result};

fn is_bad_signature<T: std::fmt::Debug>(r: Result<T>) {
    assert!(matches!(r, Err(ReleaseError::BadSignature(_))), "expected BadSignature, got {r:?}");
}

// ───────────────────────────── signatures ─────────────────────────────

#[test]
fn a_valid_signature_verifies_and_names_the_key() {
    let s = Signer::new();
    let trusted = keys_of(&[&s]);
    let doc = b"exact bytes";
    let ids = verify_signature(&trusted, doc, &sig_of(&s, doc), NOW).unwrap();
    assert_eq!(ids, vec![s.keyid.clone()]);
}

#[test]
fn the_signature_covers_the_exact_bytes() {
    let s = Signer::new();
    let trusted = keys_of(&[&s]);
    let doc = bytes_of(&valid_manifest());
    let sig = sig_of(&s, &doc);
    assert!(verify_signature(&trusted, &doc, &sig, NOW).is_ok());
    // A re-serialisation of the same data (pretty printed), a trailing newline, a leading space: all different bytes.
    let pretty = serde_json::to_vec_pretty(&valid_manifest()).unwrap();
    is_bad_signature(verify_signature(&trusted, &pretty, &sig, NOW));
    let mut newline = doc.clone();
    newline.push(b'\n');
    is_bad_signature(verify_signature(&trusted, &newline, &sig, NOW));
    let mut space = vec![b' '];
    space.extend_from_slice(&doc);
    is_bad_signature(verify_signature(&trusted, &space, &sig, NOW));
    is_bad_signature(verify_signature(&trusted, &doc[..doc.len() - 1], &sig, NOW));
    is_bad_signature(verify_signature(&trusted, b"", &sig, NOW));
    // The empty document can be signed, too.
    assert!(verify_signature(&trusted, b"", &sig_of(&s, b""), NOW).is_ok());
}

#[test]
fn flipping_any_byte_of_the_manifest_breaks_the_signature() {
    let s = Signer::new();
    let trusted = keys_of(&[&s]);
    let (bytes, sig) = signed(&s, &valid_manifest());
    assert!(verify_manifest(&trusted, &bytes, &sig, &ctx()).is_ok());
    let mut tried = 0;
    for i in 0..bytes.len() {
        for mask in [0x01u8, 0x20, 0x80, 0xFF] {
            let mut tampered = bytes.clone();
            tampered[i] ^= mask;
            // Even when the flip leaves valid JSON (a digit, a letter), the signature step fails first: the
            // tampered manifest is never parsed.
            is_bad_signature(verify_manifest(&trusted, &tampered, &sig, &ctx()));
            tried += 1;
        }
    }
    assert!(tried > 3000, "{tried}");
}

#[test]
fn flipping_any_byte_of_the_signature_file_never_verifies() {
    let s = Signer::new();
    let trusted = keys_of(&[&s]);
    let (bytes, sig) = signed(&s, &valid_manifest());
    let original: SignatureFile = serde_json::from_slice(&sig).unwrap();
    let mut accepted = 0;
    for i in 0..sig.len() {
        for mask in [0x01u8, 0xFF] {
            let mut tampered = sig.clone();
            tampered[i] ^= mask;
            match verify_manifest(&trusted, &bytes, &tampered, &ctx()) {
                Err(ReleaseError::BadSignature(_)) => {}
                // The only flips that may still verify leave the signature file meaning exactly what it meant
                // (e.g. "format" renamed to an unknown field, which defaults to 1): same entries, same bytes.
                Ok(_) => {
                    let now: SignatureFile = serde_json::from_slice(&tampered).unwrap();
                    assert_eq!(now, original, "byte {i} ^ {mask:#x} changed the meaning but still verified");
                    accepted += 1;
                }
                other => panic!("byte {i} ^ {mask:#x}: {other:?}"),
            }
        }
    }
    // Only the few bytes of the `format` key name can be that harmless; the keyid, alg and signature never.
    assert!(accepted <= 12, "{accepted}");
}

#[test]
fn a_signature_of_another_manifest_is_refused() {
    let s = Signer::new();
    let trusted = keys_of(&[&s]);
    let (_, sig_old) = signed(&s, &manifest("0.2.5"));
    let new = bytes_of(&manifest("0.3.0"));
    is_bad_signature(verify_manifest(&trusted, &new, &sig_old, &ctx()));
}

#[test]
fn a_signature_from_a_key_that_is_not_trusted_is_refused() {
    let (good, attacker) = (Signer::new(), Signer::new());
    let trusted = keys_of(&[&good]);
    let bytes = bytes_of(&valid_manifest());
    // Honest keyid, the attacker's signature.
    is_bad_signature(verify_signature(&trusted, &bytes, &sig_of(&attacker, &bytes), NOW));
    // The attacker claims to be the trusted key.
    let forged = SigEntry { keyid: good.keyid.clone(), alg: "ed25519".into(), sig: attacker.sign(&bytes) };
    is_bad_signature(verify_signature(&trusted, &bytes, &sig_json(vec![forged]), NOW));
    // The trusted key's id with the attacker's public key in the set (the id must be the hash of the key).
    let mut swapped = good.trusted();
    swapped.public = base64_of(&attacker.public);
    let set = TrustedKeys { keys: vec![swapped], ..TrustedKeys::default() };
    is_bad_signature(verify_signature(&set, &bytes, &sig_of(&attacker, &bytes), NOW));
    is_bad_signature(verify_signature(&set, &bytes, &sig_of(&good, &bytes), NOW));
}

fn base64_of(b: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(b)
}

#[test]
fn an_unknown_keyid_is_ignored_not_an_error_but_does_not_count() {
    let (good, stranger) = (Signer::new(), Signer::new());
    let trusted = keys_of(&[&good]);
    let bytes = b"doc";
    // Only the stranger signed: too few valid signatures.
    is_bad_signature(verify_signature(&trusted, bytes, &sig_of(&stranger, bytes), NOW));
    // The stranger's entry is skipped and the trusted key's still counts.
    let both = sig_json(vec![stranger.entry(bytes), good.entry(bytes)]);
    assert_eq!(verify_signature(&trusted, bytes, &both, NOW).unwrap(), vec![good.keyid.clone()]);
}

#[test]
fn keys_outside_their_validity_window_cannot_sign() {
    let s = Signer::new();
    let bytes = b"doc";
    let sig = sig_of(&s, bytes);
    let with_window = |nb: u64, na: Option<u64>| TrustedKeys { keys: vec![s.trusted_between(nb, na)], ..TrustedKeys::default() };
    // Valid at NOW.
    assert!(verify_signature(&with_window(NOW - 1, Some(NOW + 1)), bytes, &sig, NOW).is_ok());
    // Boundaries: not_before == now is in, not_after == now is out.
    assert!(verify_signature(&with_window(NOW, None), bytes, &sig, NOW).is_ok());
    is_bad_signature(verify_signature(&with_window(NOW + 1, None), bytes, &sig, NOW));
    is_bad_signature(verify_signature(&with_window(0, Some(NOW)), bytes, &sig, NOW));
    assert!(verify_signature(&with_window(0, Some(NOW + 1)), bytes, &sig, NOW).is_ok());
    // Not yet valid, and expired.
    is_bad_signature(verify_signature(&with_window(NOW + DAY, None), bytes, &sig, NOW));
    is_bad_signature(verify_signature(&with_window(0, Some(NOW - DAY)), bytes, &sig, NOW));
    // The window is judged at `now_ms`, not at some other time: the same set verifies at an earlier now.
    assert!(verify_signature(&with_window(0, Some(NOW - DAY)), bytes, &sig, NOW - 2 * DAY).is_ok());
    // An expired key does not stop a second, current key from carrying the signature.
    let (old, current) = (Signer::new(), Signer::new());
    let set = TrustedKeys { keys: vec![old.trusted_between(0, Some(NOW - DAY)), current.trusted()], ..TrustedKeys::default() };
    let both = sig_json(vec![old.entry(bytes), current.entry(bytes)]);
    assert_eq!(verify_signature(&set, bytes, &both, NOW).unwrap(), vec![current.keyid.clone()]);
    is_bad_signature(verify_signature(&set, bytes, &sig_of(&old, bytes), NOW));
}

#[test]
fn a_revoked_key_is_refused_once_the_rotation_is_effective() {
    let (old, new) = (Signer::new(), Signer::new());
    let embedded = keys_with(&[&old], 0, 1);
    let bytes = bytes_of(&valid_manifest());
    let by_old = sig_of(&old, &bytes);
    let by_new = sig_of(&new, &bytes);

    // Before the rotation only the old key works.
    assert!(verify_signature(&embedded, &bytes, &by_old, NOW).is_ok());
    is_bad_signature(verify_signature(&embedded, &bytes, &by_new, NOW));

    // The statement is signed by the old (still effective) key and installs only the new one.
    let (st_bytes, st_sig) = statement(&old, 1, NOW, &[&new]);
    let st = verify_key_statement(&embedded, &st_bytes, &st_sig, NOW).unwrap();
    assert!(st.serial > embedded.serial);
    let stored = st.into_trusted();
    let effective = TrustedKeys::effective(&embedded, Some(&stored));
    assert!(verify_signature(&effective, &bytes, &by_new, NOW).is_ok());
    is_bad_signature(verify_signature(&effective, &bytes, &by_old, NOW));
    // The revoked key cannot forge a statement that brings itself (or anything) back.
    let (forged, forged_sig) = statement(&old, 2, NOW, &[&old, &new]);
    is_bad_signature(verify_key_statement(&effective, &forged, &forged_sig, NOW));
    // The new key can rotate again.
    let third = Signer::new();
    let (st2, st2_sig) = statement(&new, 2, NOW, &[&third]);
    assert!(verify_key_statement(&effective, &st2, &st2_sig, NOW).is_ok());
}

#[test]
fn duplicate_signature_entries_count_once() {
    let (a, b) = (Signer::new(), Signer::new());
    let bytes = b"doc";
    let two_of_two = keys_with(&[&a, &b], 0, 2);
    // The same valid entry twice is one signature.
    is_bad_signature(verify_signature(&two_of_two, bytes, &sig_json(vec![a.entry(bytes), a.entry(bytes)]), NOW));
    is_bad_signature(verify_signature(&two_of_two, bytes, &sig_json(vec![a.entry(bytes), a.entry(bytes), a.entry(bytes)]), NOW));
    // Two different keys: both count, and both are reported.
    let ids = verify_signature(&two_of_two, bytes, &sig_json(vec![a.entry(bytes), b.entry(bytes)]), NOW).unwrap();
    assert_eq!(ids, vec![a.keyid.clone(), b.keyid.clone()]);
    // Two entries under one key id, the second with another key's signature, do not make two.
    let impostor = SigEntry { keyid: a.keyid.clone(), alg: "ed25519".into(), sig: b.sign(bytes) };
    is_bad_signature(verify_signature(&two_of_two, bytes, &sig_json(vec![a.entry(bytes), impostor]), NOW));
    // An entry that does not verify does not shadow a later valid one for the same key.
    let broken = SigEntry { keyid: a.keyid.clone(), alg: "ed25519".into(), sig: b.sign(bytes) };
    assert_eq!(verify_signature(&keys_with(&[&a], 0, 1), bytes, &sig_json(vec![broken, a.entry(bytes)]), NOW).unwrap(), vec![a.keyid.clone()]);
    // With threshold 1 a duplicate is harmless and reported once.
    let one_of_two = keys_with(&[&a, &b], 0, 1);
    assert_eq!(verify_signature(&one_of_two, bytes, &sig_json(vec![a.entry(bytes), a.entry(bytes)]), NOW).unwrap().len(), 1);
    // A key listed twice in the trusted set is still one key.
    let listed_twice = TrustedKeys { threshold: 2, keys: vec![a.trusted(), a.trusted()], ..TrustedKeys::default() };
    is_bad_signature(verify_signature(&listed_twice, bytes, &sig_json(vec![a.entry(bytes), a.entry(bytes)]), NOW));
}

#[test]
fn the_threshold_is_enforced() {
    let (a, b, c) = (Signer::new(), Signer::new(), Signer::new());
    let bytes = b"doc";
    let two_of_three = keys_with(&[&a, &b, &c], 0, 2);
    // One signature of two required.
    is_bad_signature(verify_signature(&two_of_three, bytes, &sig_of(&a, bytes), NOW));
    // One valid and one bad signature (the second entry carries a signature of other bytes).
    let weak = SigEntry { keyid: b.keyid.clone(), alg: "ed25519".into(), sig: b.sign(b"other") };
    is_bad_signature(verify_signature(&two_of_three, bytes, &sig_json(vec![a.entry(bytes), weak]), NOW));
    // Two of three.
    assert_eq!(verify_signature(&two_of_three, bytes, &sig_json(vec![a.entry(bytes), c.entry(bytes)]), NOW).unwrap().len(), 2);
    // All three.
    assert_eq!(verify_signature(&two_of_three, bytes, &sig_json(vec![a.entry(bytes), b.entry(bytes), c.entry(bytes)]), NOW).unwrap().len(), 3);
    // A threshold larger than the number of keys can never be met.
    let impossible = keys_with(&[&a], 0, 2);
    is_bad_signature(verify_signature(&impossible, bytes, &sig_json(vec![a.entry(bytes)]), NOW));
    // Threshold 0 means 1, never "nothing is needed": no signatures at all is refused.
    let zero = keys_with(&[&a], 0, 0);
    is_bad_signature(verify_signature(&zero, bytes, &sig_json(vec![]), NOW));
    is_bad_signature(verify_signature(&zero, bytes, &sig_json(vec![b.entry(bytes)]), NOW));
    assert!(verify_signature(&zero, bytes, &sig_of(&a, bytes), NOW).is_ok());
    // Only keys that are valid now count towards the threshold.
    let expired_second = TrustedKeys { threshold: 2, keys: vec![a.trusted(), b.trusted_between(0, Some(NOW))], ..TrustedKeys::default() };
    is_bad_signature(verify_signature(&expired_second, bytes, &sig_json(vec![a.entry(bytes), b.entry(bytes)]), NOW));
}

#[test]
fn entries_that_cannot_be_used_are_ignored_and_the_others_still_count() {
    let s = Signer::new();
    let trusted = keys_of(&[&s]);
    let bytes = b"doc";
    let good = s.entry(bytes);
    let sig_raw = s.sign_raw(bytes);
    let junk: Vec<SigEntry> = vec![
        SigEntry { alg: "rsa".into(), ..good.clone() },
        SigEntry { alg: "ED25519".into(), ..good.clone() },
        SigEntry { alg: "ed25519 ".into(), ..good.clone() },
        SigEntry { alg: String::new(), ..good.clone() },
        SigEntry { keyid: "ffffffffffffffff".into(), ..good.clone() },
        SigEntry { keyid: String::new(), ..good.clone() },
        SigEntry { keyid: good.keyid.to_uppercase(), ..good.clone() },
        SigEntry { sig: base64_of(&sig_raw[..63]), ..good.clone() },
        SigEntry { sig: base64_of(&[&sig_raw[..], &[0u8][..]].concat()), ..good.clone() },
        SigEntry { sig: base64_of(&[]), ..good.clone() },
        SigEntry { sig: String::new(), ..good.clone() },
        SigEntry { sig: "!!!not base64!!!".into(), ..good.clone() },
        SigEntry { sig: good.sig.trim_end_matches('=').to_string(), ..good.clone() },
        SigEntry { sig: format!("{}\n", good.sig), ..good.clone() },
        SigEntry { sig: "A".repeat(88), ..good.clone() },
        SigEntry { sig: "A".repeat(10_000), ..good.clone() },
    ];
    for entry in junk {
        let alone = sig_json(vec![entry.clone()]);
        if alone.len() <= MAX_SIGNATURE_BYTES {
            is_bad_signature(verify_signature(&trusted, bytes, &alone, NOW));
            // Ignored, not fatal: a good entry listed after it still verifies.
            let with_good = sig_json(vec![entry, good.clone()]);
            if with_good.len() <= MAX_SIGNATURE_BYTES {
                assert!(verify_signature(&trusted, bytes, &with_good, NOW).is_ok());
            }
        }
    }
}

#[test]
fn a_malformed_signature_file_is_a_bad_signature() {
    let s = Signer::new();
    let trusted = keys_of(&[&s]);
    let bytes = b"doc";
    let good = sig_of(&s, bytes);
    assert!(verify_signature(&trusted, bytes, &good, NOW).is_ok());
    let entry = serde_json::to_string(&s.entry(bytes)).unwrap();
    let wrong_format = format!(r#"{{"format":2,"signatures":[{entry}]}}"#);
    let zero_format = format!(r#"{{"format":0,"signatures":[{entry}]}}"#);
    let positional = format!(r#"[1,[{entry}]]"#);
    let no_format = format!(r#"{{"signatures":[{entry}]}}"#);
    // A missing `format` means 1.
    assert!(verify_signature(&trusted, bytes, no_format.as_bytes(), NOW).is_ok());
    for bad in [
        "",
        "   ",
        "null",
        "[]",
        "{}",
        "{",
        r#"{"signatures":null}"#,
        r#"{"signatures":{}}"#,
        r#"{"signatures":[null]}"#,
        r#"{"signatures":[{}]}"#,
        r#"{"signatures":[{"keyid":1,"alg":"ed25519","sig":"x"}]}"#,
        r#"{"signatures":[]}"#,
        "\u{feff}{\"signatures\":[]}",
        wrong_format.as_str(),
        zero_format.as_str(),
        positional.as_str(),
    ] {
        is_bad_signature(verify_signature(&trusted, bytes, bad.as_bytes(), NOW));
    }
    is_bad_signature(verify_signature(&trusted, bytes, &[0xFF, 0xFE, 0x00], NOW));
}

#[test]
fn no_keys_means_no_updates_before_anything_else_is_looked_at() {
    let s = Signer::new();
    let empty = TrustedKeys::default();
    let bytes = bytes_of(&valid_manifest());
    let r = verify_signature(&empty, &bytes, &sig_of(&s, &bytes), NOW);
    assert!(matches!(r, Err(ReleaseError::NoTrustedKeys)), "{r:?}");
    // Not even garbage signatures change that.
    assert!(matches!(verify_signature(&empty, &bytes, b"garbage", NOW), Err(ReleaseError::NoTrustedKeys)));
    assert!(matches!(verify_manifest(&empty, &bytes, b"garbage", &ctx()), Err(ReleaseError::NoTrustedKeys)));
    assert!(matches!(verify_manifest(&empty, b"garbage", b"garbage", &ctx()), Err(ReleaseError::NoTrustedKeys)));
    // The shipped, still-empty set behaves the same.
    assert!(matches!(verify_manifest(TrustedKeys::embedded(), &bytes, &sig_of(&s, &bytes), &ctx()), Err(ReleaseError::NoTrustedKeys) | Err(ReleaseError::BadSignature(_))));
    // Keys that exist but are all outside their window are a signature failure with a clock hint, not "no keys".
    let late = TrustedKeys { keys: vec![s.trusted_between(NOW + DAY, None)], ..TrustedKeys::default() };
    let r = verify_signature(&late, &bytes, &sig_of(&s, &bytes), NOW);
    match r {
        Err(ReleaseError::BadSignature(why)) => assert!(why.contains("valid right now"), "{why}"),
        other => panic!("{other:?}"),
    }
    // A set whose only key is malformed likewise verifies nothing.
    let mut broken = s.trusted();
    broken.public = "x".into();
    is_bad_signature(verify_signature(&TrustedKeys { keys: vec![broken], ..TrustedKeys::default() }, &bytes, &sig_of(&s, &bytes), NOW));
}

#[test]
fn size_limits_apply_to_the_signed_bytes_and_to_the_signature_file() {
    let s = Signer::new();
    let trusted = keys_of(&[&s]);
    // Exactly at the limit (padded with JSON whitespace) a valid signature file is accepted.
    let doc = vec![b'x'; 100];
    let mut sig = sig_of(&s, &doc);
    sig.resize(MAX_SIGNATURE_BYTES, b' ');
    assert_eq!(sig.len(), MAX_SIGNATURE_BYTES);
    assert!(verify_signature(&trusted, &doc, &sig, NOW).is_ok());
    sig.push(b' ');
    for r in [verify_signature(&trusted, &doc, &sig, NOW).map(|_| ()), verify_manifest(&trusted, &doc, &sig, &ctx()).map(|_| ())] {
        match r {
            Err(ReleaseError::TooLarge { size, limit, .. }) => assert_eq!((size, limit), (MAX_SIGNATURE_BYTES as u64 + 1, MAX_SIGNATURE_BYTES as u64)),
            other => panic!("{other:?}"),
        }
    }
    // The manifest.
    let big = vec![b'x'; MAX_MANIFEST_BYTES];
    assert!(verify_signature(&trusted, &big, &sig_of(&s, &big), NOW).is_ok());
    let bigger = vec![b'x'; MAX_MANIFEST_BYTES + 1];
    assert!(matches!(verify_signature(&trusted, &bigger, &sig_of(&s, &bigger), NOW), Err(ReleaseError::TooLarge { .. })));
    assert!(matches!(verify_manifest(&trusted, &bigger, &sig_of(&s, &bigger), &ctx()), Err(ReleaseError::TooLarge { .. })));
}

// ───────────────────────────── verify_manifest ─────────────────────────────

fn verify(s: &Signer, m: &Manifest, ctx: &VerifyContext) -> Result<Manifest> {
    let (bytes, sig) = signed(s, m);
    verify_manifest(&keys_of(&[s]), &bytes, &sig, ctx)
}

#[test]
fn a_good_release_verifies() {
    let s = Signer::new();
    let m = valid_manifest();
    assert_eq!(verify(&s, &m, &ctx()).unwrap(), m);
    // With nothing installed and nothing seen.
    let mut c = ctx();
    c.installed = None;
    assert!(verify(&s, &m, &c).is_ok());
}

#[test]
fn the_steps_are_applied_in_the_documented_order() {
    let s = Signer::new();
    let trusted = keys_of(&[&s]);
    let other = Signer::new();

    // 1 before 2: an oversized manifest is TooLarge even when there are no keys.
    let huge = vec![b'x'; MAX_MANIFEST_BYTES + 1];
    assert!(matches!(verify_manifest(&TrustedKeys::default(), &huge, b"{}", &ctx()), Err(ReleaseError::TooLarge { .. })));
    // 2 before 3: no keys beats a bad signature.
    assert!(matches!(verify_manifest(&TrustedKeys::default(), b"{}", b"{}", &ctx()), Err(ReleaseError::NoTrustedKeys)));
    // 3 before 4: an unsigned (or wrongly signed) garbage document is a signature failure, not a parse failure.
    is_bad_signature(verify_manifest(&trusted, b"not json at all", &sig_of(&other, b"not json at all"), &ctx()));
    // 4 before 5: a signed manifest that is malformed AND for another platform is BadManifest.
    let mut broken = valid_manifest();
    broken.platform = "linux-x86_64".into();
    broken.commit = "NOT HEX".into();
    assert!(matches!(verify(&s, &broken, &ctx()), Err(ReleaseError::BadManifest(_))));
    // 5 before 6: wrong target AND an updater that is too old.
    let mut m = valid_manifest();
    m.platform = "macos-x86_64".into();
    m.min_updater = Some("9.0.0".into());
    assert!(matches!(verify(&s, &m, &ctx()), Err(ReleaseError::WrongTarget { .. })));
    // 6 before 7: updater too old AND expired.
    let mut m = valid_manifest();
    m.min_updater = Some("9.0.0".into());
    m.expires_ms = NOW - DAY;
    assert!(matches!(verify(&s, &m, &ctx()), Err(ReleaseError::UpdaterTooOld { .. })));
    // 7: from-the-future before expired.
    let mut m = valid_manifest();
    m.published_ms = NOW + DAY;
    m.expires_ms = NOW - DAY;
    assert!(matches!(verify(&s, &m, &ctx()), Err(ReleaseError::FromTheFuture)));
    // 7 before 8: expired AND a rollback.
    let mut c = ctx();
    c.highest_seen = Some(ver("5.0.0"));
    let mut m = valid_manifest();
    m.expires_ms = NOW - DAY;
    assert!(matches!(verify(&s, &m, &c), Err(ReleaseError::Expired { .. })));
    // 8: rollback before not-newer.
    let mut c = ctx();
    c.highest_seen = Some(ver("5.0.0"));
    c.installed = Some(ver("6.0.0"));
    assert!(matches!(verify(&s, &valid_manifest(), &c), Err(ReleaseError::Rollback { .. })));
}

#[test]
fn product_platform_and_channel_must_match() {
    let s = Signer::new();
    let mut m = valid_manifest();
    m.platform = "macos-x86_64".into();
    match verify(&s, &m, &ctx()) {
        Err(ReleaseError::WrongTarget { wanted, found }) => {
            assert!(wanted.contains("macos-aarch64") && found.contains("macos-x86_64"), "{wanted} / {found}");
        }
        other => panic!("{other:?}"),
    }
    let mut m = valid_manifest();
    m.channel = "beta".into();
    match verify(&s, &m, &ctx()) {
        Err(ReleaseError::WrongTarget { wanted, found }) => assert!(wanted.contains("stable") && found.contains("beta"), "{wanted} / {found}"),
        other => panic!("{other:?}"),
    }
    // Another product, otherwise a perfectly good manifest: WrongTarget (step 5), though parsing it alone is
    // a BadManifest (§5.2).
    let mut m = valid_manifest();
    m.product = "otherapp".into();
    match verify(&s, &m, &ctx()) {
        Err(ReleaseError::WrongTarget { found, .. }) => assert!(found.contains("otherapp"), "{found}"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(Manifest::parse(&bytes_of(&m)), Err(ReleaseError::BadManifest(_))));
    // The context decides the target: the same manifest is fine for a matching context.
    let mut c = ctx();
    c.platform = "macos-x86_64".into();
    c.channel = "beta".into();
    let mut m = valid_manifest();
    m.platform = "macos-x86_64".into();
    m.channel = "beta".into();
    assert!(verify(&s, &m, &c).is_ok());
}

#[test]
fn the_updater_must_be_new_enough() {
    let s = Signer::new();
    let mut m = valid_manifest();
    for (min, updater, ok) in [
        ("0.2.0", "0.1.0", false),
        ("0.2.0", "0.2.0", true),
        ("0.2.0", "0.2.1", true),
        ("0.2.0", "1.0.0", true),
        ("1.0.0", "0.99.99", false),
        ("0.2.0", "0.2.0-rc.1", false),
        ("0.2.0-rc.1", "0.2.0", true),
        ("0.2.0+build", "0.2.0", true),
    ] {
        m.min_updater = Some(min.into());
        let mut c = ctx();
        c.updater_version = ver(updater);
        let r = verify(&s, &m, &c);
        assert_eq!(r.is_ok(), ok, "min {min} updater {updater}: {r:?}");
        if !ok {
            match r {
                Err(ReleaseError::UpdaterTooOld { need, have }) => assert_eq!((need.as_str(), have.as_str()), (min, updater)),
                other => panic!("{other:?}"),
            }
        }
    }
    m.min_updater = None;
    let mut c = ctx();
    c.updater_version = ver("0.0.1");
    assert!(verify(&s, &m, &c).is_ok());
}

#[test]
fn published_in_the_future_is_tolerated_only_within_the_skew() {
    let s = Signer::new();
    let mut m = valid_manifest();
    // Exactly at the skew boundary.
    m.published_ms = NOW + DEFAULT_CLOCK_SKEW_MS;
    assert!(verify(&s, &m, &ctx()).is_ok());
    // One millisecond beyond.
    m.published_ms = NOW + DEFAULT_CLOCK_SKEW_MS + 1;
    assert!(matches!(verify(&s, &m, &ctx()), Err(ReleaseError::FromTheFuture)));
    // The default skew is ten minutes.
    assert_eq!(DEFAULT_CLOCK_SKEW_MS, 600_000);
    assert_eq!(ctx().clock_skew_ms, 600_000);
    // The context's skew is the one used.
    let mut c = ctx();
    c.clock_skew_ms = 0;
    m.published_ms = NOW;
    assert!(verify(&s, &m, &c).is_ok());
    m.published_ms = NOW + 1;
    assert!(matches!(verify(&s, &m, &c), Err(ReleaseError::FromTheFuture)));
    c.clock_skew_ms = HOUR;
    m.published_ms = NOW + HOUR;
    assert!(verify(&s, &m, &c).is_ok());
    // A published date in the past is of course fine, however old.
    m.published_ms = 0;
    assert!(verify(&s, &m, &ctx()).is_ok());
}

#[test]
fn an_expired_manifest_is_refused_at_the_instant_it_expires() {
    let s = Signer::new();
    let mut m = valid_manifest();
    m.expires_ms = NOW + 1;
    assert!(verify(&s, &m, &ctx()).is_ok());
    m.expires_ms = NOW;
    assert!(matches!(verify(&s, &m, &ctx()), Err(ReleaseError::Expired { ago_s: 0 })));
    m.expires_ms = NOW - 1;
    assert!(matches!(verify(&s, &m, &ctx()), Err(ReleaseError::Expired { ago_s: 0 })));
    m.expires_ms = NOW - 5_000;
    assert!(matches!(verify(&s, &m, &ctx()), Err(ReleaseError::Expired { ago_s: 5 })));
    m.expires_ms = NOW - 5_999;
    assert!(matches!(verify(&s, &m, &ctx()), Err(ReleaseError::Expired { ago_s: 5 })));
    m.expires_ms = 0;
    match verify(&s, &m, &ctx()) {
        Err(ReleaseError::Expired { ago_s }) => assert_eq!(ago_s, NOW / 1000),
        other => panic!("{other:?}"),
    }
    // Expiry before publication is simply expired (and never accepted).
    m.published_ms = NOW - 10;
    m.expires_ms = NOW - 20;
    assert!(matches!(verify(&s, &m, &ctx()), Err(ReleaseError::Expired { .. })));
}

#[test]
fn extreme_clock_values_do_not_overflow() {
    let s = Signer::new();
    let mut m = valid_manifest();
    m.published_ms = u64::MAX;
    m.expires_ms = u64::MAX;
    let mut c = ctx();
    c.now_ms = u64::MAX;
    // now + skew saturates; published == u64::MAX is not beyond it; but expires == now is expired.
    assert!(matches!(verify(&s, &m, &c), Err(ReleaseError::Expired { ago_s: 0 })));
    c.now_ms = u64::MAX - 1;
    assert!(matches!(verify(&s, &m, &c), Err(ReleaseError::FromTheFuture)) || verify(&s, &m, &c).is_ok());
    c.clock_skew_ms = u64::MAX;
    c.now_ms = 5;
    assert!(verify(&s, &m, &c).is_ok());
    c.now_ms = 0;
    m.published_ms = 0;
    m.expires_ms = 1;
    assert!(verify(&s, &m, &c).is_ok());
}

#[test]
fn rollback_is_refused_and_equal_is_accepted() {
    let s = Signer::new();
    let offered = |v: &str, seen: Option<&str>, installed: Option<&str>| {
        let mut c = ctx();
        c.highest_seen = seen.map(ver);
        c.installed = installed.map(ver);
        verify(&s, &manifest(v), &c)
    };
    // Below the highest ever seen.
    match offered("0.3.0", Some("0.4.0"), Some("0.2.0")) {
        Err(ReleaseError::Rollback { seen, offered }) => assert_eq!((seen.as_str(), offered.as_str()), ("0.4.0", "0.3.0")),
        other => panic!("{other:?}"),
    }
    assert!(matches!(offered("0.3.0", Some("0.3.1"), None), Err(ReleaseError::Rollback { .. })));
    assert!(matches!(offered("0.3.0", Some("1.0.0"), None), Err(ReleaseError::Rollback { .. })));
    assert!(matches!(offered("0.3.0-rc.1", Some("0.3.0"), None), Err(ReleaseError::Rollback { .. })));
    // Equal to the highest seen is a re-publication: accepted (and "available" if newer than installed).
    assert!(offered("0.3.0", Some("0.3.0"), Some("0.2.0")).is_ok());
    // Higher than anything seen.
    assert!(offered("0.3.0", Some("0.2.9"), Some("0.2.0")).is_ok());
    assert!(offered("0.3.0", None, Some("0.2.0")).is_ok());
    assert!(offered("1.0.0-rc.1", Some("0.9.0"), None).is_ok());
}

#[test]
fn a_release_that_is_not_newer_than_the_installed_one_is_not_available() {
    let s = Signer::new();
    let run = |v: &str, installed: &str, allow: bool| {
        let mut c = ctx();
        c.installed = Some(ver(installed));
        c.allow_downgrade = allow;
        verify(&s, &manifest(v), &c)
    };
    match run("0.3.0", "0.3.0", false) {
        Err(ReleaseError::NotNewer { offered, installed }) => assert_eq!((offered.as_str(), installed.as_str()), ("0.3.0", "0.3.0")),
        other => panic!("{other:?}"),
    }
    assert!(matches!(run("0.3.0", "0.4.0", false), Err(ReleaseError::NotNewer { .. })));
    assert!(matches!(run("0.3.0-rc.1", "0.3.0", false), Err(ReleaseError::NotNewer { .. })));
    assert!(run("0.3.1", "0.3.0", false).is_ok());
    assert!(run("0.3.0", "0.3.0-rc.1", false).is_ok());
    // The CLI's escape hatch waives NotNewer ...
    assert!(run("0.3.0", "0.3.0", true).is_ok());
    assert!(run("0.3.0", "0.4.0", true).is_ok());
    // ... and nothing else: the anti-rollback floor stays.
    let mut c = ctx();
    c.allow_downgrade = true;
    c.highest_seen = Some(ver("0.5.0"));
    assert!(matches!(verify(&s, &manifest("0.3.0"), &c), Err(ReleaseError::Rollback { .. })));
    // The same escape hatch does not skip target, freshness or signature checks.
    let mut m = valid_manifest();
    m.expires_ms = NOW - 1;
    let mut c = ctx();
    c.allow_downgrade = true;
    assert!(matches!(verify(&s, &m, &c), Err(ReleaseError::Expired { .. })));
}

#[test]
fn build_metadata_never_decides_an_ordering() {
    let s = Signer::new();
    let mut c = ctx();
    c.installed = Some(ver("0.3.0+zzz"));
    assert!(matches!(verify(&s, &manifest("0.3.0"), &c), Err(ReleaseError::NotNewer { .. })));
    let mut c = ctx();
    c.highest_seen = Some(ver("0.3.0+zzz"));
    c.installed = None;
    assert!(verify(&s, &manifest("0.3.0"), &c).is_ok());
}

#[test]
fn a_signed_but_malformed_manifest_is_a_bad_manifest_not_a_trusted_one() {
    let s = Signer::new();
    let trusted = keys_of(&[&s]);
    for bytes in [b"not json".to_vec(), b"{}".to_vec(), b"[]".to_vec(), vec![0xFF; 10], Vec::new()] {
        let sig = sig_of(&s, &bytes);
        assert!(matches!(verify_manifest(&trusted, &bytes, &sig, &ctx()), Err(ReleaseError::BadManifest(_))), "{bytes:?}");
    }
    let mut m = valid_manifest();
    m.artifacts[0].path = "../../evil".into();
    assert!(matches!(verify(&s, &m, &ctx()), Err(ReleaseError::BadManifest(_))));
    let mut m = valid_manifest();
    m.artifacts.retain(|a| a.name != "subzero");
    assert!(matches!(verify(&s, &m, &ctx()), Err(ReleaseError::BadManifest(_))));
}

#[test]
fn a_manifest_signed_with_a_rotated_in_key_verifies_only_against_the_effective_set() {
    let (old, new) = (Signer::new(), Signer::new());
    let embedded = keys_with(&[&old], 0, 1);
    let m = valid_manifest();
    let (bytes, sig) = signed(&new, &m);
    is_bad_signature(verify_manifest(&embedded, &bytes, &sig, &ctx()));
    let (sb, ss) = statement(&old, 1, NOW, &[&old, &new]);
    let stored = verify_key_statement(&embedded, &sb, &ss, NOW).unwrap().into_trusted();
    let effective = TrustedKeys::effective(&embedded, Some(&stored));
    assert!(verify_manifest(&effective, &bytes, &sig, &ctx()).is_ok());
    // Both keys work during the overlap.
    let (b2, s2) = signed(&old, &m);
    assert!(verify_manifest(&effective, &b2, &s2, &ctx()).is_ok());
}

#[test]
fn a_manifest_needs_two_signatures_when_the_set_says_so() {
    let (a, b) = (Signer::new(), Signer::new());
    let trusted = keys_with(&[&a, &b], 0, 2);
    let m = valid_manifest();
    let bytes = bytes_of(&m);
    is_bad_signature(verify_manifest(&trusted, &bytes, &sig_of(&a, &bytes), &ctx()));
    let both = sig_json(vec![a.entry(&bytes), b.entry(&bytes)]);
    assert!(verify_manifest(&trusted, &bytes, &both, &ctx()).is_ok());
}

// ───────────────────────────── key statements ─────────────────────────────

#[test]
fn a_statement_signed_by_the_effective_set_is_returned() {
    let (old, new) = (Signer::new(), Signer::new());
    let effective = keys_with(&[&old], 3, 1);
    let (bytes, sig) = statement(&old, 4, NOW, &[&new]);
    let st = verify_key_statement(&effective, &bytes, &sig, NOW).unwrap();
    assert_eq!((st.serial, st.issued_ms, st.keys.len()), (4, NOW, 1));
    assert_eq!(st.keys[0].keyid, new.keyid);
    // The serial is the caller's to compare: a replayed older statement is authentic and returned.
    let (old_bytes, old_sig) = statement(&old, 1, NOW - DAY, &[&new]);
    let replay = verify_key_statement(&effective, &old_bytes, &old_sig, NOW).unwrap();
    assert!(replay.serial <= effective.serial);
}

#[test]
fn a_statement_must_be_signed_by_the_effective_set_before_it_is_even_parsed() {
    let (old, new, stranger) = (Signer::new(), Signer::new(), Signer::new());
    let effective = keys_with(&[&old], 0, 1);
    // Signed by the key it installs (a self-signed set proves nothing).
    let (bytes, sig) = statement(&new, 1, NOW, &[&new]);
    is_bad_signature(verify_key_statement(&effective, &bytes, &sig, NOW));
    let (bytes, sig) = statement(&stranger, 1, NOW, &[&stranger]);
    is_bad_signature(verify_key_statement(&effective, &bytes, &sig, NOW));
    // Unsigned garbage is a signature failure, not a parse failure.
    is_bad_signature(verify_key_statement(&effective, b"garbage", &sig_of(&stranger, b"garbage"), NOW));
    // Flipping any byte of a signed statement breaks it.
    let (bytes, sig) = statement(&old, 1, NOW, &[&new]);
    for i in 0..bytes.len() {
        let mut t = bytes.clone();
        t[i] ^= 0x01;
        is_bad_signature(verify_key_statement(&effective, &t, &sig, NOW));
    }
    // Signed garbage is a BadKeys.
    let sig = sig_of(&old, b"garbage");
    assert!(matches!(verify_key_statement(&effective, b"garbage", &sig, NOW), Err(ReleaseError::BadKeys(_))));
    // No effective keys: nothing can be rotated.
    let (bytes, sig) = statement(&old, 1, NOW, &[&new]);
    assert!(matches!(verify_key_statement(&TrustedKeys::default(), &bytes, &sig, NOW), Err(ReleaseError::NoTrustedKeys)));
}

#[test]
fn a_statement_of_a_bad_shape_is_refused_even_when_signed() {
    let (old, new) = (Signer::new(), Signer::new());
    let effective = keys_with(&[&old], 0, 1);
    let sign_statement = |st: &KeyStatement| {
        let bytes = serde_json::to_vec(st).unwrap();
        let sig = sig_of(&old, &bytes);
        verify_key_statement(&effective, &bytes, &sig, NOW)
    };
    let base = KeyStatement { format: 1, serial: 1, issued_ms: NOW, threshold: 1, keys: vec![new.trusted()] };
    assert!(sign_statement(&base).is_ok());
    let cases: Vec<(&str, KeyStatement)> = vec![
        ("no keys", KeyStatement { keys: vec![], ..base.clone() }),
        ("threshold 0", KeyStatement { threshold: 0, ..base.clone() }),
        ("threshold 2 of 1", KeyStatement { threshold: 2, ..base.clone() }),
        ("format 2", KeyStatement { format: 2, ..base.clone() }),
        ("malformed key", KeyStatement { keys: vec![{ let mut k = new.trusted(); k.public = "x".into(); k }], ..base.clone() }),
        ("duplicate key", KeyStatement { keys: vec![new.trusted(), new.trusted()], ..base.clone() }),
    ];
    for (what, st) in cases {
        assert!(matches!(sign_statement(&st), Err(ReleaseError::BadKeys(_))), "{what}");
    }
}

#[test]
fn a_statement_issued_in_the_future_is_refused_beyond_the_skew() {
    let (old, new) = (Signer::new(), Signer::new());
    let effective = keys_with(&[&old], 0, 1);
    let at = |issued: u64| {
        let (bytes, sig) = statement(&old, 1, issued, &[&new]);
        verify_key_statement(&effective, &bytes, &sig, NOW)
    };
    assert!(at(NOW - DAY).is_ok());
    assert!(at(NOW).is_ok());
    assert!(at(NOW + DEFAULT_CLOCK_SKEW_MS).is_ok());
    assert!(matches!(at(NOW + DEFAULT_CLOCK_SKEW_MS + 1), Err(ReleaseError::FromTheFuture)));
    assert!(matches!(at(u64::MAX), Err(ReleaseError::FromTheFuture)));
    // Saturating arithmetic at the other end.
    let (bytes, sig) = statement(&old, 1, u64::MAX, &[&new]);
    assert!(verify_key_statement(&effective, &bytes, &sig, u64::MAX).is_ok());
}

#[test]
fn statement_sizes_are_bounded() {
    let (old, new) = (Signer::new(), Signer::new());
    let effective = keys_with(&[&old], 0, 1);
    let (bytes, sig) = statement(&old, 1, NOW, &[&new]);
    let mut huge = bytes.clone();
    huge.resize(300 << 10, b' ');
    assert!(matches!(verify_key_statement(&effective, &huge, &sig_of(&old, &huge), NOW), Err(ReleaseError::TooLarge { .. })));
    let mut sig_big = sig.clone();
    sig_big.resize(MAX_SIGNATURE_BYTES + 1, b' ');
    assert!(matches!(verify_key_statement(&effective, &bytes, &sig_big, NOW), Err(ReleaseError::TooLarge { .. })));
}
