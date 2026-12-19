//! Trusted keys, key ids, effective sets and statement shape rules (docs/specs/updates.md §5.3–§5.5).
//! Work package A.

mod core_support;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use core_support::*;
use mlc_release::ReleaseError;
use mlc_release::keys::{KeyStatement, MAX_KEYS, MAX_KEYS_BYTES, SigEntry, SignatureFile, TrustedKey, TrustedKeys, key_id};

#[test]
fn key_id_is_the_first_16_hex_of_sha256_of_the_raw_key() {
    // SHA-256 of 32 zero bytes is 66687aadf862bd77 6c8fc18b8e9f8e20 089714856ee233b3 902a591d0d5f2925.
    assert_eq!(key_id(&[0u8; 32]), "66687aadf862bd77");
    let id = key_id(&[7u8; 32]);
    assert_eq!(id.len(), 16);
    assert!(id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
    assert_ne!(key_id(&[7u8; 32]), key_id(&[8u8; 32]));
    let s = Signer::new();
    assert_eq!(s.keyid, key_id(&s.public));
}

#[test]
fn a_well_formed_key_is_usable_inside_its_window_only() {
    let s = Signer::new();
    let always = TrustedKeys { keys: vec![s.trusted()], ..TrustedKeys::default() };
    for now in [0, 1, NOW, u64::MAX] {
        assert_eq!(always.usable(now).len(), 1, "now={now}");
    }
    let windowed = TrustedKeys { keys: vec![s.trusted_between(1000, Some(2000))], ..TrustedKeys::default() };
    for (now, usable) in [(0, false), (999, false), (1000, true), (1500, true), (1999, true), (2000, false), (2001, false), (u64::MAX, false)] {
        assert_eq!(windowed.usable(now).len(), usize::from(usable), "now={now}");
    }
    // An empty window is never usable.
    let empty = TrustedKeys { keys: vec![s.trusted_between(1000, Some(1000))], ..TrustedKeys::default() };
    assert!(empty.usable(1000).is_empty());
    let inverted = TrustedKeys { keys: vec![s.trusted_between(2000, Some(1000))], ..TrustedKeys::default() };
    assert!((0..3000).step_by(100).all(|now| inverted.usable(now).is_empty()));
}

#[test]
fn malformed_keys_are_never_usable() {
    let good = Signer::new();
    let other = Signer::new();
    let mutate = |f: &dyn Fn(&mut TrustedKey)| {
        let mut k = good.trusted();
        f(&mut k);
        TrustedKeys { keys: vec![k], ..TrustedKeys::default() }.usable(NOW).len()
    };
    assert_eq!(mutate(&|_| {}), 1);
    assert_eq!(mutate(&|k| k.alg = "rsa".into()), 0);
    assert_eq!(mutate(&|k| k.alg = "ED25519".into()), 0);
    assert_eq!(mutate(&|k| k.alg = "ed25519 ".into()), 0);
    assert_eq!(mutate(&|k| k.alg = String::new()), 0);
    // Public key encodings.
    assert_eq!(mutate(&|k| k.public = String::new()), 0);
    assert_eq!(mutate(&|k| k.public = "not base64!".into()), 0);
    assert_eq!(mutate(&|k| k.public = B64.encode(&good.public[..31])), 0);
    assert_eq!(mutate(&|k| k.public = B64.encode([&good.public[..], &[0u8][..]].concat())), 0);
    assert_eq!(mutate(&|k| k.public = B64.encode([0u8; 64])), 0);
    assert_eq!(mutate(&|k| k.public = k.public.trim_end_matches('=').to_string()), 0, "unpadded base64 is not canonical");
    assert_eq!(mutate(&|k| k.public = format!("{}\n", k.public)), 0);
    assert_eq!(mutate(&|k| k.public = format!(" {}", k.public)), 0);
    assert_eq!(mutate(&|k| k.public = base64::engine::general_purpose::URL_SAFE.encode(good.public)), usize::from(!B64.encode(good.public).contains(['+', '/'])));
    // A key id that is not the hash of the key (a key filed under another key's id), or the right id in capitals.
    assert_eq!(mutate(&|k| k.keyid = other.keyid.clone()), 0);
    assert_eq!(mutate(&|k| k.keyid = k.keyid.to_uppercase()), 0);
    assert_eq!(mutate(&|k| k.keyid = k.keyid[..15].to_string()), 0);
    assert_eq!(mutate(&|k| k.keyid = format!("{}0", k.keyid)), 0);
    assert_eq!(mutate(&|k| k.keyid = String::new()), 0);
    // The key's own check.
    assert!(good.trusted().public_bytes().is_some());
    let mut wrong_alg = good.trusted();
    wrong_alg.alg = "x".into();
    assert!(wrong_alg.public_bytes().is_none());
}

#[test]
fn one_bad_key_does_not_hide_the_good_ones() {
    let (a, b) = (Signer::new(), Signer::new());
    let mut broken = a.trusted();
    broken.public = "garbage".into();
    let set = TrustedKeys { keys: vec![broken, b.trusted()], ..TrustedKeys::default() };
    let usable = set.usable(NOW);
    assert_eq!(usable.len(), 1);
    assert_eq!(usable[0].keyid, b.keyid);
}

#[test]
fn a_key_listed_twice_is_usable_once() {
    let a = Signer::new();
    let set = TrustedKeys { keys: vec![a.trusted(), a.trusted()], ..TrustedKeys::default() };
    assert_eq!(set.usable(NOW).len(), 1);
}

#[test]
fn the_effective_set_is_the_one_with_the_higher_serial_and_embedded_wins_ties() {
    let (a, b) = (Signer::new(), Signer::new());
    let embedded = keys_with(&[&a], 3, 1);
    // No stored set.
    assert_eq!(TrustedKeys::effective(&embedded, None), embedded);
    // Higher stored serial wins.
    let newer = keys_with(&[&b], 4, 1);
    assert_eq!(TrustedKeys::effective(&embedded, Some(&newer)), newer);
    // Equal: embedded.
    let same = keys_with(&[&b], 3, 1);
    assert_eq!(TrustedKeys::effective(&embedded, Some(&same)), embedded);
    // Lower stored serial (a stale file left behind after an app update that ships newer keys): embedded.
    let older = keys_with(&[&b], 2, 1);
    assert_eq!(TrustedKeys::effective(&embedded, Some(&older)), embedded);
    // An embedded set with serial 0 loses to any rotated one; and a stored empty set with a higher serial
    // is the effective set (and verifies nothing).
    let empty_embedded = TrustedKeys::default();
    assert_eq!(TrustedKeys::effective(&empty_embedded, Some(&newer)), newer);
    let stored_empty = TrustedKeys { serial: 9, ..TrustedKeys::default() };
    assert!(TrustedKeys::effective(&embedded, Some(&stored_empty)).keys.is_empty());
    // The threshold travels with the chosen set.
    let two = keys_with(&[&a, &b], 5, 2);
    assert_eq!(TrustedKeys::effective(&embedded, Some(&two)).threshold, 2);
}

#[test]
fn required_signatures_is_never_zero() {
    let s = Signer::new();
    for (threshold, want) in [(0u32, 1usize), (1, 1), (2, 2), (u32::MAX, u32::MAX as usize)] {
        assert_eq!(keys_with(&[&s], 0, threshold).required(), want);
    }
}

#[test]
fn parsing_a_key_set_from_disk_is_strict_where_it_matters() {
    let s = Signer::new();
    let good = serde_json::to_vec(&keys_of(&[&s])).unwrap();
    assert_eq!(TrustedKeys::parse(&good).unwrap(), keys_of(&[&s]));
    // Defaults: only `keys` is needed to make sense, an empty list is a valid (nothing-trusted) set.
    let minimal = TrustedKeys::parse(b"{}").unwrap();
    assert_eq!((minimal.format, minimal.serial, minimal.threshold, minimal.keys.len()), (1, 0, 1, 0));
    assert_eq!(TrustedKeys::parse(br#"{"format":1,"serial":0,"threshold":1,"keys":[]}"#).unwrap(), TrustedKeys::default());
    // Unknown fields are ignored.
    assert!(TrustedKeys::parse(br#"{"format":1,"extra":[1],"keys":[]}"#).is_ok());
    for bad in [&b""[..], b"null", b"[]", b"{", b"\xff", br#"{"format":2,"keys":[]}"#, br#"{"format":0,"keys":[]}"#, br#"{"keys":{}}"#, br#"{"serial":-1}"#] {
        assert!(matches!(TrustedKeys::parse(bad), Err(ReleaseError::BadKeys(_))), "{:?}", String::from_utf8_lossy(bad));
    }
    assert!(matches!(TrustedKeys::parse(&vec![b' '; MAX_KEYS_BYTES + 1]), Err(ReleaseError::TooLarge { .. })));
}

#[test]
fn the_embedded_key_set_parses_and_is_sound() {
    let on_disk = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../release/trusted-keys.json")).unwrap();
    let parsed = TrustedKeys::parse(&on_disk).expect("release/trusted-keys.json must stay valid");
    // The compiled-in copy is that file (not the silent empty fallback for a broken one).
    assert_eq!(TrustedKeys::embedded(), &parsed);
    assert_eq!(parsed.format, 1);
    assert!(parsed.threshold >= 1);
    // It is empty until the maintainer commits a public key; whatever is in it must be well formed, and a
    // threshold must be reachable.
    for key in &parsed.keys {
        assert!(key.public_bytes().is_some(), "malformed key {} in release/trusted-keys.json", key.keyid);
    }
    if !parsed.keys.is_empty() {
        assert!(parsed.threshold as usize <= parsed.keys.len());
    }
    assert!(parsed.usable(NOW).len() <= parsed.keys.len());
}

fn statement_of(keys: &[&Signer], threshold: u32) -> KeyStatement {
    KeyStatement { format: 1, serial: 1, issued_ms: NOW, threshold, keys: keys.iter().map(|s| s.trusted()).collect() }
}

#[test]
fn statement_shape_rules() {
    let (a, b) = (Signer::new(), Signer::new());
    assert!(statement_of(&[&a], 1).check_shape().is_ok());
    assert!(statement_of(&[&a, &b], 2).check_shape().is_ok());
    assert!(statement_of(&[&a, &b], 1).check_shape().is_ok());

    let reject = |st: KeyStatement, needle: &str| match st.check_shape() {
        Err(ReleaseError::BadKeys(why)) => assert!(why.contains(needle), "{why}"),
        other => panic!("expected BadKeys({needle}), got {other:?}"),
    };
    reject(statement_of(&[], 1), "lists");
    reject(statement_of(&[&a], 0), "threshold");
    reject(statement_of(&[&a], 2), "threshold");
    reject(statement_of(&[&a, &b], 3), "threshold");
    reject(statement_of(&[&a, &a], 1), "twice");
    let mut st = statement_of(&[&a], 1);
    st.format = 2;
    reject(st, "format");
    let mut st = statement_of(&[&a, &b], 1);
    st.keys[1].public = "###".into();
    reject(st, "malformed");
    let mut st = statement_of(&[&a], 1);
    st.keys[0].alg = "rsa".into();
    reject(st, "malformed");
    let mut st = statement_of(&[&a], 1);
    st.keys[0].keyid = b.keyid.clone();
    reject(st, "malformed");
    // Too many keys.
    let many: Vec<Signer> = (0..MAX_KEYS + 1).map(|_| Signer::new()).collect();
    let refs: Vec<&Signer> = many.iter().collect();
    reject(statement_of(&refs, 1), "lists");
    assert!(statement_of(&refs[..MAX_KEYS], 1).check_shape().is_ok());
}

#[test]
fn a_statement_becomes_the_stored_key_set() {
    let (a, b) = (Signer::new(), Signer::new());
    let mut st = statement_of(&[&a, &b], 2);
    st.serial = 7;
    let set = st.clone().into_trusted();
    assert_eq!((set.format, set.serial, set.threshold), (1, 7, 2));
    assert_eq!(set.keys, st.keys);
    // And it survives a trip through disk as a plain `TrustedKeys`.
    let again = TrustedKeys::parse(&serde_json::to_vec(&set).unwrap()).unwrap();
    assert_eq!(again, set);
}

#[test]
fn signature_files_and_entries_round_trip() {
    let s = Signer::new();
    let file = SignatureFile { format: 1, signatures: vec![s.entry(b"x"), SigEntry { keyid: "0000000000000000".into(), alg: "ed25519".into(), sig: "AA==".into() }] };
    let json = serde_json::to_vec(&file).unwrap();
    assert_eq!(serde_json::from_slice::<SignatureFile>(&json).unwrap(), file);
    // `format` defaults to 1 when absent.
    let f: SignatureFile = serde_json::from_str(r#"{"signatures":[]}"#).unwrap();
    assert_eq!(f.format, 1);
}
