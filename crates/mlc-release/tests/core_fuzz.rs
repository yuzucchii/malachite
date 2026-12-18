//! Deterministic mutation fuzzing of everything that reads untrusted bytes (work package A): byte flips,
//! truncations, insertions, deletions, duplications, splices of different valid documents and structural
//! "nasty value" replacements, fed to the parsers and verifiers. Nothing may panic, hang or accept a document
//! that breaks the guarantees of §5.2.

mod core_support;

use core_support::*;
use mlc_release::ReleaseError;
use mlc_release::keys::TrustedKeys;
use mlc_release::manifest::{Manifest, check_artifact_path, BINARIES};
use mlc_release::verify::{verify_key_statement, verify_manifest, verify_signature};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

/// splitmix64: tiny, deterministic, good enough.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { (self.next() % n as u64) as usize }
    }
    fn byte(&mut self) -> u8 {
        self.next().to_le_bytes()[0]
    }
}

const NASTY_BYTES: &[&[u8]] = &[
    b"\"", b"\\", b"{", b"}", b"[", b"]", b",", b":", b"null", b"true", b"-1", b"1e999", b"18446744073709551616", b"\\u0000", b"\\ud800", b"\xff", b"\0",
    b"../", b"\"../../x\"", b"\"https://a@b/\"", b"/", b"\n", b"\x1b[2J",
];

fn mutate(rng: &mut Rng, corpus: &[Vec<u8>]) -> (&'static str, Vec<u8>) {
    let base = corpus[rng.below(corpus.len())].clone();
    match rng.below(8) {
        0 => {
            let mut b = base;
            for _ in 0..1 + rng.below(8) {
                let i = rng.below(b.len());
                b[i] ^= 1 << rng.below(8);
            }
            ("flip bits", b)
        }
        1 => {
            let mut b = base;
            for _ in 0..1 + rng.below(4) {
                let i = rng.below(b.len());
                b[i] = rng.byte();
            }
            ("overwrite bytes", b)
        }
        2 => {
            let mut b = base;
            b.truncate(rng.below(b.len() + 1));
            ("truncate", b)
        }
        3 => {
            let mut b = base;
            let at = rng.below(b.len() + 1);
            let junk: Vec<u8> = if rng.below(2) == 0 {
                (0..1 + rng.below(64)).map(|_| rng.byte()).collect()
            } else {
                NASTY_BYTES[rng.below(NASTY_BYTES.len())].to_vec()
            };
            b.splice(at..at, junk);
            ("insert", b)
        }
        4 => {
            let mut b = base;
            let from = rng.below(b.len());
            let to = (from + 1 + rng.below(40)).min(b.len());
            b.drain(from..to);
            ("delete range", b)
        }
        5 => {
            let mut b = base;
            let from = rng.below(b.len());
            let to = (from + 1 + rng.below(200)).min(b.len());
            let piece = b[from..to].to_vec();
            let at = rng.below(b.len() + 1);
            b.splice(at..at, piece);
            ("duplicate range", b)
        }
        6 => {
            let other = &corpus[rng.below(corpus.len())];
            let cut_a = rng.below(base.len() + 1);
            let cut_b = rng.below(other.len() + 1);
            let mut b = base[..cut_a].to_vec();
            b.extend_from_slice(&other[cut_b..]);
            ("splice two documents", b)
        }
        _ => {
            // Structural: replace a random value somewhere in the JSON tree by a nasty one, re-serialise.
            let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&base) else { return ("structural (unparsable base)", base) };
            let nasty = [
                serde_json::Value::Null,
                serde_json::json!([]),
                serde_json::json!({}),
                serde_json::json!(""),
                serde_json::json!(u64::MAX),
                serde_json::json!(-1),
                serde_json::json!(1.5),
                serde_json::json!(true),
                serde_json::json!("x".repeat(5000)),
                serde_json::json!("../../etc/passwd"),
                serde_json::json!(0),
                serde_json::json!([[[[[[]]]]]]),
            ];
            let replacement = nasty[rng.below(nasty.len())].clone();
            replace_random(&mut v, rng, replacement);
            ("structural", serde_json::to_vec(&v).unwrap())
        }
    }
}

fn replace_random(v: &mut serde_json::Value, rng: &mut Rng, with: serde_json::Value) {
    match v {
        serde_json::Value::Object(map) if !map.is_empty() => {
            let keys: Vec<String> = map.keys().cloned().collect();
            let key = &keys[rng.below(keys.len())];
            if rng.below(3) == 0 {
                map.insert(key.clone(), with);
            } else if let Some(child) = map.get_mut(key) {
                replace_random(child, rng, with);
            }
        }
        serde_json::Value::Array(items) if !items.is_empty() => {
            let i = rng.below(items.len());
            if rng.below(3) == 0 {
                items[i] = with;
            } else {
                replace_random(&mut items[i], rng, with);
            }
        }
        other => *other = with,
    }
}

/// Run `f`, and when it panics print the input so the case can be reproduced, then re-raise.
fn guarded<T>(what: &str, input: &[u8], f: impl FnOnce() -> T) -> T {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => v,
        Err(panic) => {
            eprintln!("PANIC in {what} on input ({} bytes): {:?}", input.len(), String::from_utf8_lossy(&input[..input.len().min(2000)]));
            resume_unwind(panic)
        }
    }
}

/// The guarantees of §5.2 that every accepted manifest must have, checked independently of `validate`.
fn assert_guarantees(m: &Manifest) {
    assert_eq!(m.format, 1);
    assert_eq!(m.product, "malachite");
    assert!(m.validate().is_ok());
    assert!(!m.artifacts.is_empty() && m.artifacts.len() <= 4096);
    let mut folded = std::collections::HashSet::new();
    let mut names = std::collections::HashSet::new();
    for a in &m.artifacts {
        assert!(check_artifact_path(&a.path).is_ok(), "{:?}", a.path);
        assert!(!a.path.starts_with('/') && !a.path.split('/').any(|c| c.is_empty() || c == "." || c == ".."), "{:?}", a.path);
        assert!(a.path.len() <= 200 && a.path.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-/".contains(&b)));
        assert!(folded.insert(a.path.to_ascii_lowercase()), "case-fold collision {:?}", a.path);
        assert!(names.insert(a.name.clone()));
        assert!(a.sha256.len() == 64 && a.sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        assert!(a.size <= 2 << 30);
        assert!(a.mode == 0o644 || a.mode == 0o755);
        if let Some(url) = &a.url {
            assert!(url.starts_with("https://") && !url.contains('@') && !url.contains('\\'), "{url:?}");
        }
    }
    assert!(m.total_size() <= 4 << 30);
    for name in BINARIES {
        let a = m.artifact(name).expect("binary present");
        assert_eq!(a.path, format!("bin/{name}"));
    }
    assert!(m.version().is_ok() && m.id().is_ok());
}

#[test]
fn mutated_manifests_never_panic_and_acceptance_implies_the_guarantees() {
    let signer = Signer::new();
    let trusted = keys_of(&[&signer]);
    let context = ctx();

    // The corpus: valid manifests of several shapes.
    let mut with_extras = valid_manifest();
    with_extras.notes = "line one\nline \"two\" \u{e9}\u{1f980}".into();
    for i in 0..40 {
        let mut a = manifest("0.3.0").artifacts[5].clone();
        a.name = format!("asset-{i}");
        a.path = format!("assets/dir{}/file{i}.kdl", i % 4);
        with_extras.artifacts.push(a);
    }
    let mut prerelease = manifest("1.2.3-rc.1");
    prerelease.min_updater = None;
    let corpus: Vec<Vec<u8>> = vec![
        bytes_of(&valid_manifest()),
        serde_json::to_vec_pretty(&valid_manifest()).unwrap(),
        bytes_of(&with_extras),
        bytes_of(&prerelease),
        bytes_of(&manifest("0.2.1")),
    ];

    let (orig_bytes, orig_sig) = signed(&signer, &valid_manifest());
    let mut rng = Rng(0x00C0_FFEE_D15E_A5E5);
    let mut accepted = 0u32;
    let mut mutations = 0u32;
    let mut by_kind: std::collections::BTreeMap<&str, u32> = Default::default();
    for _ in 0..8000 {
        let (kind, bytes) = mutate(&mut rng, &corpus);
        mutations += 1;
        *by_kind.entry(kind).or_default() += 1;

        // 1. The parser alone.
        let parsed = guarded("Manifest::parse", &bytes, || Manifest::parse(&bytes));
        if let Ok(m) = &parsed {
            assert_guarantees(m);
        }

        // 2. The whole verification with a *valid signature over the mutated bytes*, so the parser and the
        // validator are reached: either a typed refusal, or a manifest that satisfies every guarantee.
        let sig = sig_of(&signer, &bytes);
        let verified = guarded("verify_manifest (signed mutation)", &bytes, || verify_manifest(&trusted, &bytes, &sig, &context));
        match &verified {
            Ok(m) => {
                assert_guarantees(m);
                assert_eq!(parsed.as_ref().ok(), Some(m), "verify and parse must agree");
                accepted += 1;
            }
            Err(ReleaseError::Io(_) | ReleaseError::Json(_) | ReleaseError::Other(_)) => panic!("untyped error from verify_manifest: {verified:?}"),
            Err(_) => {}
        }

        // 3. With the *original* signature the mutated bytes can only be refused (unless the mutation was a
        // no-op).
        let against_original = guarded("verify_manifest (stale signature)", &bytes, || verify_manifest(&trusted, &bytes, &orig_sig, &context));
        if bytes != orig_bytes {
            assert!(matches!(against_original, Err(ReleaseError::BadSignature(_))), "{kind}: {against_original:?}");
        }

        // 4. Mutated bytes in the other roles: a signature file, a key set, a key statement.
        guarded("verify_signature (mutated signature file)", &bytes, || verify_signature(&trusted, b"doc", &bytes, NOW)).ok();
        guarded("TrustedKeys::parse", &bytes, || TrustedKeys::parse(&bytes)).ok();
        let effective = keys_of(&[&signer]);
        let st_sig = sig_of(&signer, &bytes);
        guarded("verify_key_statement (signed mutation)", &bytes, || verify_key_statement(&effective, &bytes, &st_sig, NOW)).ok();
    }
    assert!(mutations >= 3000);
    // Every strategy ran many times, and some mutations are harmless (whitespace, unknown fields): the
    // accepted ones were all checked against the guarantees above.
    assert!(by_kind.values().all(|&n| n > 300), "{by_kind:?}");
    assert!(accepted > 0, "the fuzzer should at least reproduce some valid manifests (no-op mutations)");
    eprintln!("{mutations} mutations, {accepted} accepted: {by_kind:?}");
}

#[test]
fn mutated_signature_files_and_statements_never_panic() {
    let signer = Signer::new();
    let other = Signer::new();
    let trusted = keys_with(&[&signer, &other], 0, 1);
    let doc = bytes_of(&valid_manifest());
    let sig_one = sig_of(&signer, &doc);
    let sig_two = sig_json(vec![signer.entry(&doc), other.entry(&doc)]);
    let (st_bytes, st_sig) = statement(&signer, 5, NOW, &[&signer, &other]);
    let corpus = vec![sig_one.clone(), sig_two.clone(), st_sig, st_bytes.clone()];
    let mut rng = Rng(0xFEED_FACE_CAFE_BEEF);
    let mut valid_after_mutation = 0u32;
    for _ in 0..6000 {
        let (_, bytes) = mutate(&mut rng, &corpus);
        // As the signature file of the manifest.
        if let Ok(ids) = guarded("verify_signature", &bytes, || verify_signature(&trusted, &doc, &bytes, NOW)) {
            assert!(!ids.is_empty());
            valid_after_mutation += 1;
        }
        // As the signature of the statement, and as a statement signed by the trusted key.
        guarded("verify_key_statement (mutated sig)", &bytes, || verify_key_statement(&trusted, &st_bytes, &bytes, NOW)).ok();
        let sig = sig_of(&signer, &bytes);
        guarded("verify_key_statement (mutated statement)", &bytes, || verify_key_statement(&trusted, &bytes, &sig, NOW)).ok();
    }
    assert!(valid_after_mutation > 0, "no-op mutations of a valid file must still verify");
}

#[test]
fn nasty_trusted_key_files_never_panic() {
    // Key sets with absurd contents: huge strings, thousands of keys, odd numbers.
    let s = Signer::new();
    let mut keys = Vec::new();
    for i in 0..3000 {
        let mut k = s.trusted();
        k.not_before_ms = i;
        k.comment = "c".repeat(10);
        keys.push(k);
    }
    let set = TrustedKeys { keys, serial: u64::MAX, threshold: u32::MAX, ..TrustedKeys::default() };
    // Far more than a real set holds: the on-disk parser refuses it by size, and the in-memory path copes.
    let bytes = serde_json::to_vec(&set).unwrap();
    assert!(matches!(TrustedKeys::parse(&bytes), Err(ReleaseError::TooLarge { .. })));
    assert!(set.usable(u64::MAX).len() <= 1, "one key id is one key");
    assert!(verify_signature(&set, b"x", &sig_of(&s, b"x"), 5000).is_err(), "threshold u32::MAX is unreachable");
    let huge = TrustedKeys { keys: vec![{ let mut k = s.trusted(); k.public = "A".repeat(1 << 20); k }], ..TrustedKeys::default() };
    assert!(huge.usable(0).is_empty());
}
