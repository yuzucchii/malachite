//! The signing library: keygen, manifest builder, signatures, key sets, rotation (work package I).
#![cfg(feature = "sign")]

mod tool_support;

use mlc_release::ReleaseError;
use mlc_release::keys::{SignatureFile, TrustedKeys, key_id};
use mlc_release::manifest::{ArtifactKind, BINARIES, Manifest};
use mlc_release::sign::*;
use mlc_release::verify::{VerifyContext, sha256_hex, verify_artifact_file, verify_key_statement, verify_manifest};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use tool_support::*;

const NOW: u64 = 1_800_000_000_000;
const DAY: u64 = 86_400_000;

fn params() -> ManifestParams {
    ManifestParams {
        channel: "stable".into(),
        platform: "macos-aarch64".into(),
        version: "0.3.0".into(),
        commit: "a1b2c3d4e5f6".into(),
        notes: "first".into(),
        published_ms: NOW,
        expires_ms: NOW + 45 * DAY,
        store_schema: 4,
    }
}

fn ctx() -> VerifyContext {
    VerifyContext::new(NOW + DAY, "macos-aarch64", "stable", semver::Version::new(0, 3, 0))
}

fn trust(pair: &KeyPair) -> TrustedKeys {
    TrustedKeys { format: 1, serial: 1, threshold: 1, keys: vec![trusted_entry(&pair.public, "test", 0, None)] }
}

/// A bin dir and an assets dir in a temp dir.
fn release_tree() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("bin");
    let assets = tmp.path().join("assets");
    write_bins(&bin, &Ident::stable());
    write_assets(&assets);
    (tmp, bin, assets)
}

fn refused(r: Result<Manifest, ReleaseError>) -> String {
    r.expect_err("the manifest builder must refuse this").to_string()
}

// ───────────────────────────── round trip ─────────────────────────────

#[test]
fn keygen_manifest_sign_verify_round_trip() {
    let (_tmp, bin, assets) = release_tree();
    let pair = generate_keypair().unwrap();
    let manifest = build_manifest(&bin, Some(&assets), &params()).unwrap();
    let bytes = manifest_bytes(&manifest).unwrap();
    let sig = sign_bytes(&pair.secret_pkcs8_b64, &bytes).unwrap();

    let verified = verify_manifest(&trust(&pair), &bytes, &sig, &ctx()).expect("the updater's verification accepts what the tool made");
    assert_eq!(verified, manifest);
    assert_eq!((verified.version.as_str(), verified.commit.as_str()), ("0.3.0", "a1b2c3d4e5f6"));
    // api / min_peer_api come from the binaries, store_schema from the params.
    assert_eq!((verified.api, verified.min_peer_api, verified.store_schema), (3, 2, 4));

    // Every artifact on disk passes the updater's file check; the manifest holds the real hashes.
    for art in &verified.artifacts {
        let on_disk = if art.kind == ArtifactKind::Binary { bin.join(&art.name) } else { assets.join(&art.name) };
        verify_artifact_file(&on_disk, art, &verified).unwrap();
        assert_eq!(art.sha256, sha256_hex(&std::fs::read(&on_disk).unwrap()));
        assert_eq!(art.size, std::fs::metadata(&on_disk).unwrap().len());
    }
}

#[test]
fn artifacts_modes_paths_and_order() {
    let (_tmp, bin, assets) = release_tree();
    let m = build_manifest(&bin, Some(&assets), &params()).unwrap();
    let names: Vec<&str> = m.artifacts.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["mlcd", "mlc", "malachite", "malachite-ui", "subzero", "defaults/readme.txt", "defaults/widgets/hello.kdl"]);
    for a in &m.artifacts {
        match a.kind {
            ArtifactKind::Binary => assert_eq!((a.mode, a.path.as_str()), (0o755, format!("bin/{}", a.name).as_str())),
            ArtifactKind::Asset => assert_eq!((a.mode, a.path.as_str()), (0o644, format!("assets/{}", a.name).as_str())),
            ArtifactKind::Source => panic!("no source archives are built"),
        }
        assert!(a.url.is_none());
    }
    // .DS_Store never ships.
    assert!(m.artifact(".DS_Store").is_none());
    // Reproducible: the same inputs give the same bytes.
    let again = build_manifest(&bin, Some(&assets), &params()).unwrap();
    assert_eq!(manifest_bytes(&m).unwrap(), manifest_bytes(&again).unwrap());
}

#[test]
fn no_assets_dir_means_five_binaries() {
    let (_tmp, bin, _assets) = release_tree();
    let m = build_manifest(&bin, None, &params()).unwrap();
    assert_eq!(m.artifacts.len(), BINARIES.len());
}

#[test]
fn the_signature_file_names_the_key() {
    let pair = generate_keypair().unwrap();
    let sig = sign_bytes(&pair.secret_pkcs8_b64, b"hello").unwrap();
    let file: SignatureFile = serde_json::from_slice(&sig).unwrap();
    assert_eq!(file.format, 1);
    assert_eq!(file.signatures.len(), 1);
    assert_eq!(file.signatures[0].keyid, key_id(&pair.public));
    assert_eq!(file.signatures[0].alg, "ed25519");
    // Ed25519 is deterministic: the same input signs the same way, other input does not.
    assert_eq!(sig, sign_bytes(&pair.secret_pkcs8_b64, b"hello").unwrap());
    assert_ne!(sig, sign_bytes(&pair.secret_pkcs8_b64, b"hellp").unwrap());
}

#[test]
fn generated_keys_are_distinct_and_consistent() {
    let (a, b) = (generate_keypair().unwrap(), generate_keypair().unwrap());
    assert_ne!(a.public, b.public);
    assert_ne!(a.secret_pkcs8_b64, b.secret_pkcs8_b64);
    assert_eq!(public_of_secret(&a.secret_pkcs8_b64).unwrap(), a.public);
    let fp = fingerprint(&a.public);
    assert_eq!(fp.len(), 64);
    assert!(fp.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)));
    assert!(fp.starts_with(&key_id(&a.public)), "the key id is the first 16 characters of the fingerprint");
    let spaced = fingerprint_spaced(&a.public);
    assert_eq!(spaced.split(' ').count(), 8);
    assert_eq!(spaced.replace(' ', ""), fp);
}

// ───────────────────────────── tampering and wrong keys ─────────────────────────────

#[test]
fn a_tampered_manifest_or_another_key_fails_verification() {
    let (_tmp, bin, _) = release_tree();
    let pair = generate_keypair().unwrap();
    let other = generate_keypair().unwrap();
    let bytes = manifest_bytes(&build_manifest(&bin, None, &params()).unwrap()).unwrap();
    let sig = sign_bytes(&pair.secret_pkcs8_b64, &bytes).unwrap();

    let mut flipped = bytes.clone();
    let at = flipped.iter().position(|b| *b == b'3').unwrap();
    flipped[at] = b'4';
    assert!(matches!(verify_manifest(&trust(&pair), &flipped, &sig, &ctx()), Err(ReleaseError::BadSignature(_))));
    assert!(matches!(verify_manifest(&trust(&other), &bytes, &sig, &ctx()), Err(ReleaseError::BadSignature(_))));
}

#[test]
fn a_changed_artifact_fails_the_file_check() {
    let (_tmp, bin, _) = release_tree();
    let m = build_manifest(&bin, None, &params()).unwrap();
    let mut data = std::fs::read(bin.join("mlcd")).unwrap();
    let last = data.len() - 1;
    data[last] ^= 1;
    std::fs::write(bin.join("mlcd"), data).unwrap();
    let err = verify_artifact_file(&bin.join("mlcd"), m.artifact("mlcd").unwrap(), &m).unwrap_err();
    assert!(matches!(err, ReleaseError::ArtifactMismatch { .. }), "{err}");
}

// ───────────────────────────── the manifest builder refuses ─────────────────────────────

#[test]
fn refuses_a_missing_binary() {
    for name in BINARIES {
        let (_tmp, bin, _) = release_tree();
        std::fs::remove_file(bin.join(name)).unwrap();
        let msg = refused(build_manifest(&bin, None, &params()));
        assert!(msg.contains(name) && msg.contains("does not exist"), "{name}: {msg}");
    }
}

#[test]
fn refuses_binaries_that_disagree() {
    type Change = fn(&mut Ident);
    let cases: [(&str, Change); 5] = [
        ("version", |i| i.version = "0.3.1".into()),
        ("commit", |i| i.commit = "ffffffffffff".into()),
        ("channel", |i| i.channel = "beta".into()),
        ("api", |i| i.api = 9),
        ("min_peer_api", |i| i.min_peer_api = 1),
    ];
    for (field, change) in cases {
        let (_tmp, bin, _) = release_tree();
        let mut odd = Ident::stable();
        change(&mut odd);
        write_bin(&bin, "subzero", &odd);
        let msg = refused(build_manifest(&bin, None, &params()));
        assert!(msg.contains("do not belong together") && msg.contains(field) && msg.contains("subzero"), "{field}: {msg}");
    }
}

#[test]
fn refuses_a_release_that_is_not_what_the_binaries_are() {
    let (_tmp, bin, _) = release_tree();
    for (what, change) in [
        ("version", (|p: &mut ManifestParams| p.version = "0.4.0".into()) as fn(&mut ManifestParams)),
        ("commit", |p| p.commit = "000000000000".into()),
        ("channel", |p| p.channel = "beta".into()),
    ] {
        let mut p = params();
        change(&mut p);
        let msg = refused(build_manifest(&bin, None, &p));
        assert!(msg.contains(what) && msg.contains("declared as"), "{what}: {msg}");
    }
}

#[test]
fn dev_builds_are_refused_with_a_hint() {
    let tmp = tempfile::tempdir().unwrap();
    let dev = Ident { commit: "dev".into(), channel: "dev".into(), ..Ident::stable() };
    write_bins(tmp.path(), &dev);
    let mut p = params();
    p.commit = "dev".into();
    let msg = refused(build_manifest(tmp.path(), None, &p));
    assert!(msg.contains("MLC_CHANNEL") || msg.contains("MLC_GIT_COMMIT"), "{msg}");
}

#[test]
fn refuses_a_wrong_component_a_missing_identity_and_a_symlink() {
    // `mlc` copied into the `mlcd` slot.
    let (_tmp, bin, _) = release_tree();
    std::fs::copy(bin.join("mlc"), bin.join("mlcd")).unwrap();
    let msg = refused(build_manifest(&bin, None, &params()));
    assert!(msg.contains("mlcd") && msg.contains("wrong file"), "{msg}");

    // No identity at all.
    let (_tmp, bin, _) = release_tree();
    std::fs::write(bin.join("malachite"), anonymous_bytes()).unwrap();
    let msg = refused(build_manifest(&bin, None, &params()));
    assert!(msg.contains("malachite") && msg.contains("no embedded build identity"), "{msg}");

    // A symlink in place of a binary.
    let (_tmp, bin, _) = release_tree();
    std::fs::remove_file(bin.join("mlc")).unwrap();
    std::os::unix::fs::symlink(bin.join("mlcd"), bin.join("mlc")).unwrap();
    let msg = refused(build_manifest(&bin, None, &params()));
    assert!(msg.contains("symbolic link"), "{msg}");

    // A directory.
    let (_tmp, bin, _) = release_tree();
    std::fs::remove_file(bin.join("mlc")).unwrap();
    std::fs::create_dir(bin.join("mlc")).unwrap();
    let msg = refused(build_manifest(&bin, None, &params()));
    assert!(msg.contains("not a regular file"), "{msg}");
}

#[test]
fn refuses_bad_assets() {
    // A name the manifest cannot carry.
    let (_tmp, bin, assets) = release_tree();
    std::fs::write(assets.join("has space.kdl"), b"x").unwrap();
    let msg = refused(build_manifest(&bin, Some(&assets), &params()));
    assert!(msg.contains("has space") && msg.contains("not allowed"), "{msg}");

    // A symlink is refused, not skipped: leaving it out would publish an incomplete release.
    let (_tmp, bin, assets) = release_tree();
    std::os::unix::fs::symlink("/etc/hosts", assets.join("link")).unwrap();
    let msg = refused(build_manifest(&bin, Some(&assets), &params()));
    assert!(msg.contains("symbolic link"), "{msg}");

    // An asset whose name collides with a binary's.
    let (_tmp, bin, assets) = release_tree();
    std::fs::write(assets.join("mlcd"), b"x").unwrap();
    let msg = refused(build_manifest(&bin, Some(&assets), &params()));
    assert!(msg.contains("mlcd"), "{msg}");

    // A missing assets directory.
    let (tmp, bin, _) = release_tree();
    let msg = refused(build_manifest(&bin, Some(&tmp.path().join("nope")), &params()));
    assert!(msg.contains("assets directory"), "{msg}");

    // Nested too deep.
    let (tmp, bin, _) = release_tree();
    let mut deep = tmp.path().join("deep");
    for _ in 0..20 {
        deep = deep.join("d");
    }
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::write(deep.join("f"), b"x").unwrap();
    let msg = refused(build_manifest(&bin, Some(&tmp.path().join("deep")), &params()));
    assert!(msg.contains("deeper"), "{msg}");
}

#[test]
fn refuses_an_expiry_that_is_not_after_the_publication() {
    let (_tmp, bin, _) = release_tree();
    for expires in [NOW, NOW - 1, 0] {
        let mut p = params();
        p.expires_ms = expires;
        assert!(refused(build_manifest(&bin, None, &p)).contains("expire"));
    }
}

#[test]
fn refuses_what_manifest_validation_refuses() {
    let (_tmp, bin, _) = release_tree();
    let mut p = params();
    p.channel = "not a word".into();
    assert!(build_manifest(&bin, None, &p).is_err());
}

// ───────────────────────────── signing ─────────────────────────────

#[test]
fn bad_secrets_are_refused_and_never_echoed() {
    for secret in ["", "!!!not base64!!!", "aGVsbG8gd29ybGQ=", "c2VjcmV0LXNlY3JldC1zZWNyZXQ="] {
        let err = sign_bytes(secret, b"x").expect_err("must refuse").to_string();
        assert!(secret.is_empty() || !err.contains(secret), "{err}");
        assert!(public_of_secret(secret).is_err());
    }
}

#[test]
fn threshold_two_needs_both_signatures() {
    let (a, b) = (generate_keypair().unwrap(), generate_keypair().unwrap());
    let keys = TrustedKeys { format: 1, serial: 1, threshold: 2, keys: vec![trusted_entry(&a.public, "", 0, None), trusted_entry(&b.public, "", 0, None)] };
    let doc = b"{\"hello\":1}";
    let both = sign_with(&[&a.secret_pkcs8_b64, &b.secret_pkcs8_b64], doc).unwrap();
    assert_eq!(mlc_release::verify::verify_signature(&keys, doc, &both, 1).unwrap().len(), 2);
    let one = sign_with(&[&a.secret_pkcs8_b64], doc).unwrap();
    assert!(mlc_release::verify::verify_signature(&keys, doc, &one, 1).is_err());
    // The same key twice is one signature, and sign_with refuses to pretend otherwise.
    let err = sign_with(&[&a.secret_pkcs8_b64, &a.secret_pkcs8_b64], doc).unwrap_err().to_string();
    assert!(err.contains("given twice"), "{err}");
    assert!(sign_with(&[], doc).is_err());
}

#[test]
fn merge_signatures_keeps_the_first_entry_per_key() {
    let (a, b) = (generate_keypair().unwrap(), generate_keypair().unwrap());
    let sa = sign_bytes(&a.secret_pkcs8_b64, b"x").unwrap();
    let sb = sign_bytes(&b.secret_pkcs8_b64, b"x").unwrap();
    let merged: SignatureFile = serde_json::from_slice(&merge_signatures(&[sa.clone(), sb, sa]).unwrap()).unwrap();
    assert_eq!(merged.signatures.len(), 2);
    assert!(merge_signatures(&[b"not json".to_vec()]).is_err());
}

// ───────────────────────────── key files ─────────────────────────────

#[test]
fn the_secret_file_is_0600_and_never_overwritten() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("keys/release.key");
    let pair = generate_keypair().unwrap();
    write_secret_file(&path, &pair).unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    assert_eq!(std::fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o777, 0o700, "a directory made for the key is private");
    let before = std::fs::read(&path).unwrap();

    let again = generate_keypair().unwrap();
    let msg = write_secret_file(&path, &again).unwrap_err().to_string();
    assert!(msg.contains("already exists") && !msg.contains(&again.secret_pkcs8_b64), "{msg}");
    assert_eq!(std::fs::read(&path).unwrap(), before, "the key is untouched");

    // A symlink at the name is refused too (and its target is not written).
    let target = tmp.path().join("victim");
    std::fs::write(&target, b"precious").unwrap();
    let link = tmp.path().join("link.key");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(write_secret_file(&link, &again).is_err());
    assert_eq!(std::fs::read(&target).unwrap(), b"precious");

    // Reading it back gives the same key and reports good permissions.
    let read = read_secret_file(&path).unwrap();
    assert_eq!(read.secret_pkcs8_b64, pair.secret_pkcs8_b64);
    assert!(!read.loose_permissions);
}

#[test]
fn reading_secret_files_checks_them() {
    let tmp = tempfile::tempdir().unwrap();
    let pair = generate_keypair().unwrap();
    let path = tmp.path().join("k");
    write_secret_file(&path, &pair).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(read_secret_file(&path).unwrap().loose_permissions);

    let junk = tmp.path().join("junk");
    std::fs::write(&junk, "this is not a key\n").unwrap();
    assert!(read_secret_file(&junk).is_err());
    let huge = tmp.path().join("huge");
    std::fs::write(&huge, vec![b'A'; 100_000]).unwrap();
    assert!(matches!(read_secret_file(&huge), Err(ReleaseError::TooLarge { .. })));
    assert!(read_secret_file(&tmp.path().join("missing")).is_err());
    let binary = tmp.path().join("bin");
    std::fs::write(&binary, [0xff, 0xfe, 0x00]).unwrap();
    assert!(read_secret_file(&binary).is_err());
}

#[test]
fn append_trusted_bumps_the_serial_atomically_on_a_copy() {
    let repo_file = repo_trusted_keys_path();
    let repo_before = std::fs::read(&repo_file).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let copy = tmp.path().join("trusted-keys.json");
    std::fs::copy(&repo_file, &copy).unwrap();
    std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o640)).unwrap();
    let start = read_trusted_file(&copy).unwrap().serial;

    let (a, b) = (generate_keypair().unwrap(), generate_keypair().unwrap());
    let set = append_trusted(&copy, trusted_entry(&a.public, "first", 0, None)).unwrap();
    assert_eq!((set.serial, set.keys.len()), (start + 1, 1));
    let set = append_trusted(&copy, trusted_entry(&b.public, "second", 0, None)).unwrap();
    assert_eq!((set.serial, set.keys.len()), (start + 2, 2));

    let on_disk = read_trusted_file(&copy).unwrap();
    assert_eq!(on_disk, set);
    assert!(on_disk.keys.iter().all(|k| k.public_bytes().is_some()), "every entry is a well-formed key");
    assert_eq!(std::fs::metadata(&copy).unwrap().mode() & 0o777, 0o640, "permissions are kept");
    // No temporary file is left behind.
    let leftovers: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(leftovers.len(), 1, "{leftovers:?}");
    // The shape of the shipped file is kept (two-space JSON, newline-terminated).
    let text = std::fs::read_to_string(&copy).unwrap();
    assert!(text.ends_with("}\n") && text.contains("\n  \"keys\": ["));

    // A duplicate is refused and changes nothing.
    let before = std::fs::read(&copy).unwrap();
    let msg = append_trusted(&copy, trusted_entry(&a.public, "again", 0, None)).unwrap_err().to_string();
    assert!(msg.contains("already in"), "{msg}");
    assert_eq!(std::fs::read(&copy).unwrap(), before);

    assert_eq!(std::fs::read(&repo_file).unwrap(), repo_before, "the repository's key file is never touched by tests");
}

#[test]
fn append_trusted_refuses_symlinks_junk_and_missing_files() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("real.json");
    std::fs::copy(repo_trusted_keys_path(), &real).unwrap();
    let link = tmp.path().join("link.json");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let key = trusted_entry(&generate_keypair().unwrap().public, "", 0, None);
    assert!(append_trusted(&link, key.clone()).unwrap_err().to_string().contains("symbolic link"));
    let junk = tmp.path().join("junk.json");
    std::fs::write(&junk, "[]").unwrap();
    assert!(append_trusted(&junk, key.clone()).is_err());
    assert!(append_trusted(&tmp.path().join("missing.json"), key).is_err());
    assert_eq!(read_trusted_file(&real).unwrap().serial, 0, "the target of the link was not touched");
}

#[test]
fn write_atomic_replaces_and_cleans_up() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("f");
    write_atomic(&path, b"one", 0o644).unwrap();
    write_atomic(&path, b"two", 0o644).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"two");
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
    // A directory that does not exist is an error, not a panic.
    assert!(write_atomic(&tmp.path().join("no/such/dir/f"), b"x", 0o644).is_err());
    assert!(write_atomic(Path::new("/"), b"x", 0o644).is_err());
}

// ───────────────────────────── rotation ─────────────────────────────

fn set_of(pairs: &[&KeyPair], serial: u64) -> TrustedKeys {
    TrustedKeys { format: 1, serial, threshold: 1, keys: pairs.iter().map(|p| trusted_entry(&p.public, "", 0, None)).collect() }
}

#[test]
fn a_rotation_statement_is_accepted_by_the_client_check() {
    let (old, new) = (generate_keypair().unwrap(), generate_keypair().unwrap());
    let current = set_of(&[&old], 1);
    let next = set_of(&[&old, &new], 2);
    let issued = NOW;
    let bytes = statement_bytes(&key_statement(&next, issued)).unwrap();
    let sig = sign_with(&[&old.secret_pkcs8_b64], &bytes).unwrap();

    let statement = verify_key_statement(&current, &bytes, &sig, issued).expect("accepted");
    assert_eq!(statement.serial, 2);
    assert_eq!(statement.keys.len(), 2);
    assert_eq!(statement.clone().into_trusted(), next, "the statement turns back into exactly the new set");

    // After the rotation the NEW set verifies release manifests signed by the new key.
    let (_tmp, bin, _) = release_tree();
    let manifest = manifest_bytes(&build_manifest(&bin, None, &params()).unwrap()).unwrap();
    let msig = sign_bytes(&new.secret_pkcs8_b64, &manifest).unwrap();
    verify_manifest(&statement.into_trusted(), &manifest, &msig, &ctx()).unwrap();
}

#[test]
fn a_revoking_rotation_is_signed_by_the_old_key_and_drops_it() {
    let (old, new) = (generate_keypair().unwrap(), generate_keypair().unwrap());
    let current = set_of(&[&old], 1);
    let next = set_of(&[&new], 2);
    let bytes = statement_bytes(&key_statement(&next, NOW)).unwrap();
    let sig = sign_with(&[&old.secret_pkcs8_b64], &bytes).unwrap();
    let accepted = verify_key_statement(&current, &bytes, &sig, NOW).unwrap().into_trusted();
    assert!(accepted.keys.iter().all(|k| k.keyid != key_id(&old.public)), "the old key is gone");
    // From then on the revoked key's signatures verify nothing.
    let doc = b"{}";
    let forged = sign_bytes(&old.secret_pkcs8_b64, doc).unwrap();
    assert!(mlc_release::verify::verify_signature(&accepted, doc, &forged, NOW).is_err());
}

#[test]
fn rotation_statements_are_refused_with_the_wrong_signer_or_a_bad_shape() {
    let (old, new, stranger) = (generate_keypair().unwrap(), generate_keypair().unwrap(), generate_keypair().unwrap());
    let current = set_of(&[&old], 1);
    let bytes = statement_bytes(&key_statement(&set_of(&[&old, &new], 2), NOW)).unwrap();
    // Signed by a key the clients do not trust.
    let bad = sign_with(&[&stranger.secret_pkcs8_b64], &bytes).unwrap();
    assert!(matches!(verify_key_statement(&current, &bytes, &bad, NOW), Err(ReleaseError::BadSignature(_))));
    // Signed by the NEW key only (it is not in the current set yet).
    let by_new = sign_with(&[&new.secret_pkcs8_b64], &bytes).unwrap();
    assert!(verify_key_statement(&current, &bytes, &by_new, NOW).is_err());
    // Duplicate key in the new set: the shape check refuses.
    let mut dup = set_of(&[&old, &new], 2);
    dup.keys.push(dup.keys[0].clone());
    assert!(key_statement(&dup, NOW).check_shape().is_err());
    // An empty set is refused too.
    assert!(key_statement(&set_of(&[], 2), NOW).check_shape().is_err());
}
