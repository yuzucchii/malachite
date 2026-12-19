//! `verify_artifact_file`: what is on disk must be exactly what the manifest says (§5.6). Work package A.

mod core_support;

use core_support::*;
use mlc_protocol::build::{BLOB_END, BLOB_START};
use mlc_release::manifest::{Artifact, ArtifactKind, Manifest};
use mlc_release::verify::{Sha256Stream, sha256_hex, verify_artifact_file};
use mlc_release::ReleaseError;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

fn art(name: &str, kind: ArtifactKind, content: &[u8]) -> Artifact {
    Artifact {
        name: name.into(),
        kind,
        path: format!("bin/{name}"),
        size: content.len() as u64,
        sha256: sha256_hex(content),
        mode: 0o755,
        url: None,
    }
}

fn blob(component: &str, version: &str) -> Vec<u8> {
    format!("{BLOB_START}{{\"product\":\"malachite\",\"component\":\"{component}\",\"version\":\"{version}\",\"commit\":\"abc\",\"channel\":\"dev\",\"api\":1,\"min_peer_api\":1}}{BLOB_END}").into_bytes()
}

/// A temp dir with `content` in `file`.
fn put(content: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    std::fs::write(&path, content).unwrap();
    (dir, path)
}

fn verify(path: &Path, a: &Artifact) -> mlc_release::Result<()> {
    verify_artifact_file(path, a, &valid_manifest())
}

fn mismatch(r: mlc_release::Result<()>, needle: &str) {
    match r {
        Err(ReleaseError::ArtifactMismatch { reason, .. }) => assert!(reason.contains(needle), "expected {needle:?} in {reason:?}"),
        other => panic!("expected ArtifactMismatch({needle}), got {other:?}"),
    }
}

/// Run `f` on another thread and fail the test instead of hanging when it does not come back.
fn within<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(20)).unwrap_or_else(|_| panic!("{what} did not finish: the verifier hangs"))
}

#[test]
fn a_matching_file_verifies() {
    let content = b"#!/bin/sh\necho hello\n".to_vec();
    let (_d, path) = put(&content);
    assert!(verify(&path, &art("tool", ArtifactKind::Asset, &content)).is_ok());
    assert!(verify(&path, &art("tool", ArtifactKind::Source, &content)).is_ok());
    // Binary without an embedded identity: the hash is the proof, the identity is a cross-check when present.
    assert!(verify(&path, &art("tool", ArtifactKind::Binary, &content)).is_ok());
}

#[test]
fn an_empty_file_verifies_against_the_empty_digest_only() {
    let (_d, path) = put(b"");
    assert!(verify(&path, &art("empty", ArtifactKind::Asset, b"")).is_ok());
    mismatch(verify(&path, &art("empty", ArtifactKind::Asset, b"x")), "size is 0");
    let mut wrong = art("empty", ArtifactKind::Asset, b"");
    wrong.sha256 = sha256_hex(b"x");
    mismatch(verify(&path, &wrong), "SHA-256");
}

#[test]
fn file_permissions_and_hard_links_do_not_matter() {
    let content = b"payload".to_vec();
    let (dir, path) = put(&content);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
    let a = art("p", ArtifactKind::Asset, &content);
    assert!(verify(&path, &a).is_ok());
    // The updater hard-links unchanged files from the current release (§6).
    let link = dir.path().join("linked");
    std::fs::hard_link(&path, &link).unwrap();
    assert!(verify(&link, &a).is_ok());
}

#[test]
fn a_changed_truncated_or_extended_file_is_refused() {
    let content: Vec<u8> = (0..5000u32).map(|i| (i % 253) as u8).collect();
    let a = art("blob", ArtifactKind::Asset, &content);
    // One bit different, same size.
    for at in [0usize, 1, 2500, 4999] {
        let mut changed = content.clone();
        changed[at] ^= 1;
        let (_d, path) = put(&changed);
        mismatch(verify(&path, &a), "SHA-256");
    }
    // Truncated by one byte, and to nothing.
    let (_d, path) = put(&content[..4999]);
    mismatch(verify(&path, &a), "size is 4999");
    let (_d, path) = put(b"");
    mismatch(verify(&path, &a), "size is 0");
    // Extended by one byte (and by a lot): refused on length, before hashing.
    let mut longer = content.clone();
    longer.push(0);
    let (_d, path) = put(&longer);
    mismatch(verify(&path, &a), "size is 5001");
    let (_d, path) = put(&vec![0u8; 1 << 20]);
    mismatch(verify(&path, &a), "size is 1048576");
    // The right bytes with an extra appended and the manifest *size* bumped to match: the hash catches it.
    let mut padded = a.clone();
    padded.size += 1;
    let (_d, path) = put(&longer);
    mismatch(verify(&path, &padded), "SHA-256");
}

#[test]
fn the_digest_must_be_the_lowercase_hex_the_manifest_validation_requires() {
    let content = b"abc".to_vec();
    let (_d, path) = put(&content);
    let mut a = art("a", ArtifactKind::Asset, &content);
    assert!(verify(&path, &a).is_ok());
    for bad in [a.sha256.to_uppercase(), a.sha256[..63].to_string(), format!("{}0", a.sha256), String::new(), format!("{}\n", a.sha256), "0".repeat(64)] {
        let sha = a.sha256.clone();
        a.sha256 = bad;
        mismatch(verify(&path, &a), "SHA-256");
        a.sha256 = sha;
    }
}

#[test]
fn the_embedded_identity_of_a_binary_must_match_the_manifest() {
    let manifest = valid_manifest(); // version 0.3.0
    let build = |component: &str, version: &str, lead: usize| {
        let mut content = vec![0x90u8; lead];
        content.extend_from_slice(&blob(component, version));
        content.extend_from_slice(&[0x91u8; 100]);
        content
    };
    // Matches: component == artifact name, version == manifest version, wherever the blob sits (also across
    // the 64 KiB read boundaries and far into a big file).
    for lead in [0usize, 1, 100, 65_535, 65_536, 65_537, 70_000, 200_000, 3 << 20] {
        let content = build("mlcd", "0.3.0", lead);
        let (_d, path) = put(&content);
        let a = art("mlcd", ArtifactKind::Binary, &content);
        assert!(verify_artifact_file(&path, &a, &manifest).is_ok(), "lead {lead}");
        // The same blob in an asset is not looked at.
        let asset = art("mlcd", ArtifactKind::Asset, &content);
        let mut other = manifest.clone();
        other.version = "9.9.9".into();
        assert!(verify_artifact_file(&path, &asset, &other).is_ok());
    }
    // Wrong version.
    let content = build("mlcd", "0.2.0", 1000);
    let (_d, path) = put(&content);
    let a = art("mlcd", ArtifactKind::Binary, &content);
    match verify_artifact_file(&path, &a, &manifest) {
        Err(ReleaseError::ArtifactMismatch { name, reason }) => {
            assert_eq!(name, "mlcd");
            assert!(reason.contains("0.2.0") && reason.contains("0.3.0"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
    // Wrong component: the manifest's `mlc` entry pointing at the daemon.
    let content = build("mlcd", "0.3.0", 10);
    let (_d, path) = put(&content);
    let a = art("mlc", ArtifactKind::Binary, &content);
    mismatch(verify_artifact_file(&path, &a, &manifest), "identifies as");
    // A stray, unparsable marker earlier in the file does not hide the real identity, nor fake one.
    let mut content = Vec::new();
    content.extend_from_slice(BLOB_START.as_bytes());
    content.extend_from_slice(b"garbage");
    content.extend_from_slice(BLOB_END.as_bytes());
    content.extend_from_slice(&blob("mlcd", "0.2.0"));
    let (_d, path) = put(&content);
    mismatch(verify_artifact_file(&path, &art("mlcd", ArtifactKind::Binary, &content), &manifest), "0.2.0");
}

#[test]
fn symlinks_are_never_followed() {
    let content = b"real content".to_vec();
    let (dir, real) = put(&content);
    let a = art("x", ArtifactKind::Asset, &content);
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    mismatch(verify(&link, &a), "symbolic link");
    // To a directory, to a missing target, to itself, to something sensitive.
    let sub = dir.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    let dirlink = dir.path().join("dirlink");
    std::os::unix::fs::symlink(&sub, &dirlink).unwrap();
    mismatch(verify(&dirlink, &a), "symbolic link");
    let dangling = dir.path().join("dangling");
    std::os::unix::fs::symlink(dir.path().join("nowhere"), &dangling).unwrap();
    assert!(verify(&dangling, &a).is_err());
    let selflink = dir.path().join("self");
    std::os::unix::fs::symlink(&selflink, &selflink).unwrap();
    assert!(verify(&selflink, &a).is_err());
    let passwd = dir.path().join("passwd");
    std::os::unix::fs::symlink("/etc/passwd", &passwd).unwrap();
    assert!(verify(&passwd, &a).is_err());
    // Even a link whose target has exactly the right bytes is refused (the bytes could change after the check).
    assert!(verify(&real, &a).is_ok());
}

#[test]
fn only_regular_files_are_accepted() {
    let dir = tempfile::tempdir().unwrap();
    // A directory.
    let sub = dir.path().join("dir");
    std::fs::create_dir(&sub).unwrap();
    let a = art("d", ArtifactKind::Asset, b"");
    mismatch(verify(&sub, &a), "not a regular file");
    // A missing file, an empty path.
    assert!(verify(&dir.path().join("missing"), &a).is_err());
    assert!(verify(Path::new(""), &a).is_err());
    // Device files whose content would "match" the empty digest or never end.
    mismatch(verify(Path::new("/dev/null"), &a), "not a regular file");
    let mut zeros = a.clone();
    zeros.size = 2 << 30;
    zeros.sha256 = "0".repeat(64);
    let started = std::time::Instant::now();
    mismatch(verify(Path::new("/dev/zero"), &zeros), "not a regular file");
    assert!(started.elapsed() < Duration::from_secs(5), "/dev/zero must be refused without reading it");
}

#[test]
fn a_fifo_cannot_hang_the_verifier() {
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("fifo");
    let status = std::process::Command::new("mkfifo").arg(&fifo).status().expect("mkfifo");
    assert!(status.success());
    let a = art("f", ArtifactKind::Binary, b"");
    let result = within("verifying a FIFO", {
        let fifo = fifo.clone();
        move || verify_artifact_file(&fifo, &a, &valid_manifest())
    });
    mismatch(result, "not a regular file");
    // And with a writer attached that never writes.
    let _writer = std::fs::OpenOptions::new().read(true).write(true).open(&fifo).unwrap();
    let a = art("f", ArtifactKind::Asset, b"x");
    let result = within("verifying a FIFO with a writer", move || verify_artifact_file(&fifo, &a, &valid_manifest()));
    mismatch(result, "not a regular file");
}

#[test]
fn a_huge_size_field_is_refused_without_reading_or_allocating() {
    let (_d, path) = put(b"tiny");
    let mut a = art("huge", ArtifactKind::Asset, b"tiny");
    for size in [(2u64 << 30) + 1, u64::MAX, 1 << 62, u64::MAX / 2] {
        a.size = size;
        mismatch(verify(&path, &a), "limit");
    }
    // At the limit it is merely "the file is not that big".
    a.size = 2 << 30;
    mismatch(verify(&path, &a), "size is 4");
    // The refusal does not even need the file.
    a.size = u64::MAX;
    mismatch(verify(Path::new("/definitely/not/there"), &a), "limit");
}

#[test]
fn a_big_file_is_hashed_in_a_stream() {
    // 48 MiB of zeros, sparse on disk.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big");
    let size: u64 = 48 << 20;
    std::fs::File::create(&path).unwrap().set_len(size).unwrap();
    let mut hash = Sha256Stream::new();
    let chunk = vec![0u8; 1 << 20];
    for _ in 0..48 {
        hash.update(&chunk);
    }
    let a = Artifact { name: "big".into(), kind: ArtifactKind::Asset, path: "bin/big".into(), size, sha256: hash.finish(), mode: 0o644, url: None };
    assert!(verify(&path, &a).is_ok());
    // One byte too many on disk is refused by length.
    std::fs::OpenOptions::new().append(true).open(&path).unwrap().set_len(size + 1).unwrap();
    mismatch(verify(&path, &a), "size is");
}

#[test]
fn the_error_names_the_artifact_and_never_echoes_control_characters() {
    let content = b"x".to_vec();
    let (_d, path) = put(&content);
    let mut a = art("evil\u{1b}[31mname\nnext", ArtifactKind::Asset, b"y");
    a.sha256 = format!("\u{1b}]0;{}", "z".repeat(500));
    match verify(&path, &a) {
        Err(ReleaseError::ArtifactMismatch { name, .. }) => assert!(!name.contains('\u{1b}') && !name.contains('\n'), "{name:?}"),
        other => panic!("{other:?}"),
    }
    let a2 = Artifact { size: 1, ..a.clone() };
    let e = verify(&path, &a2).unwrap_err().to_string();
    assert!(!e.contains('\u{1b}') && e.len() < 600, "{e:?}");
    // A well-behaved name is reported as it is.
    let ok = art("mlcd", ArtifactKind::Asset, b"zzz");
    match verify(&path, &ok) {
        Err(ReleaseError::ArtifactMismatch { name, .. }) => assert_eq!(name, "mlcd"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn verification_does_not_modify_the_file() {
    let content = b"stable".to_vec();
    let (_d, path) = put(&content);
    let before = std::fs::metadata(&path).unwrap();
    let a = art("s", ArtifactKind::Binary, &content);
    verify(&path, &a).unwrap();
    let after = std::fs::metadata(&path).unwrap();
    assert_eq!(before.len(), after.len());
    assert_eq!(before.modified().unwrap(), after.modified().unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), content);
}

#[test]
fn a_manifest_value_is_enough_the_manifest_itself_is_only_used_for_the_version() {
    // `verify_artifact_file` trusts the `Artifact` it is given (the caller took it from a verified manifest):
    // an artifact that is not in the manifest still verifies on its own bytes.
    let content = b"loose".to_vec();
    let (_d, path) = put(&content);
    let a = art("not-in-manifest", ArtifactKind::Asset, &content);
    let m: Manifest = valid_manifest();
    assert!(m.artifact("not-in-manifest").is_none());
    assert!(verify_artifact_file(&path, &a, &m).is_ok());
}
