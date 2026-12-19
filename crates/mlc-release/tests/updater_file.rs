//! `FileFeed` on its own (a mirror directory, a USB stick): the same layout as the HTTP feed, held to the same
//! bounds. The main flows are run against both feeds in `updater_flow.rs`; this file is what is specific to
//! reading from a directory: sizes, links, FIFOs and missing files.
#![cfg(feature = "fetch")]

mod support;

use mlc_release::ReleaseError;
use mlc_release::feed::{Feed, FileFeed};
use mlc_release::manifest::{Artifact, ArtifactKind};
use mlc_release::updater::{Available, CheckOutcome};
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;
use support::*;

fn nop() -> impl Fn(&str, u64, u64) + Send + Sync {
    |_, _, _| {}
}

fn dir(world: &World) -> std::path::PathBuf {
    world.feed.join("stable/macos-aarch64")
}

async fn found(rig: &Rig) -> Box<Available> {
    match rig.updater.check().await.unwrap() {
        CheckOutcome::Available(f) => f,
        other => panic!("expected an available release, got {other:?}"),
    }
}

#[tokio::test]
async fn a_feed_directory_reached_through_a_symlink_works() {
    let rig = Rig::new(Kind::File).await;
    rig.world.publish(&Release::new("0.3.0"));
    let link = rig.world.tmp.path().join("mirror");
    std::os::unix::fs::symlink(&rig.world.feed, &link).unwrap();
    let updater = rig.world.updater(Box::new(FileFeed::new(&link)));
    assert!(matches!(updater.check().await.unwrap(), CheckOutcome::Available(_)));
}

#[tokio::test]
async fn documents_over_their_caps_are_refused() {
    let rig = Rig::new(Kind::File).await;
    rig.world.publish(&Release::new("0.3.0"));
    let feed = FileFeed::new(&rig.world.feed);
    let d = dir(&rig.world);

    std::fs::write(d.join("release.json"), vec![b' '; (1 << 20) + 1]).unwrap();
    assert!(matches!(feed.manifest("stable", "macos-aarch64").await.unwrap_err(), ReleaseError::TooLarge { limit, .. } if limit == 1 << 20));
    rig.world.publish(&Release::new("0.3.0"));
    std::fs::write(d.join("release.json.sig"), vec![b' '; (16 << 10) + 1]).unwrap();
    assert!(matches!(feed.manifest("stable", "macos-aarch64").await.unwrap_err(), ReleaseError::TooLarge { limit, .. } if limit == 16 << 10));

    std::fs::write(rig.world.feed.join("keys.json"), vec![b' '; (256 << 10) + 1]).unwrap();
    std::fs::write(rig.world.feed.join("keys.json.sig"), b"{}").unwrap();
    assert!(matches!(feed.key_statement().await.unwrap_err(), ReleaseError::TooLarge { limit, .. } if limit == 256 << 10));
    // Exactly at the cap is fine.
    std::fs::write(rig.world.feed.join("keys.json"), vec![b' '; 256 << 10]).unwrap();
    assert!(feed.key_statement().await.unwrap().is_some());
}

#[tokio::test]
async fn links_and_fifos_in_place_of_files_are_refused_without_hanging() {
    let rig = Rig::new(Kind::File).await;
    rig.world.publish(&Release::new("0.3.0"));
    let feed = FileFeed::new(&rig.world.feed);
    let d = dir(&rig.world);

    // A symlink where the manifest should be.
    let real = d.join("release.json.real");
    std::fs::rename(d.join("release.json"), &real).unwrap();
    std::os::unix::fs::symlink(&real, d.join("release.json")).unwrap();
    let err = feed.manifest("stable", "macos-aarch64").await.unwrap_err();
    assert!(err.to_string().contains("symbolic link"), "{err}");
    std::fs::remove_file(d.join("release.json")).unwrap();

    // A FIFO there would block a plain open for ever.
    let fifo = d.join("release.json");
    let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: `c` is a valid NUL-terminated path that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let result = tokio::time::timeout(Duration::from_secs(5), feed.manifest("stable", "macos-aarch64")).await.expect("a FIFO must not hang the feed");
    assert!(result.unwrap_err().to_string().contains("not a regular file"));

    // A directory.
    std::fs::remove_file(&fifo).unwrap();
    std::fs::create_dir(&fifo).unwrap();
    assert!(feed.manifest("stable", "macos-aarch64").await.is_err());
}

#[tokio::test]
async fn an_artifact_that_is_a_link_a_fifo_or_the_wrong_size_installs_nothing() {
    let rig = Rig::new(Kind::File).await;
    rig.world.publish(&Release::new("0.3.0"));
    let release = found(&rig).await;
    let path = rig.world.feed.join(feed_artifact("0.3.0", "bin/mlc"));
    let original = std::fs::read(&path).unwrap();
    let check_refused = |why: &str| {
        let err = rig.world.staging_leftovers();
        assert!(err.is_empty(), "{why}: staging left behind: {err:?}");
        assert!(rig.world.installed_ids().is_empty(), "{why}");
    };

    // Longer, shorter, empty.
    for bytes in [[original.as_slice(), b"x"].concat(), original[..original.len() - 1].to_vec(), Vec::new()] {
        std::fs::write(&path, &bytes).unwrap();
        let err = rig.updater.stage(&release, &nop()).await.unwrap_err();
        assert!(matches!(&err, ReleaseError::ArtifactMismatch { name, reason } if name == "mlc" && reason.contains("manifest says")), "{err:?}");
        check_refused("wrong size");
    }
    // A symlink to a file with the right bytes.
    let elsewhere = rig.world.tmp.path().join("elsewhere");
    std::fs::write(&elsewhere, &original).unwrap();
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
    let err = rig.updater.stage(&release, &nop()).await.unwrap_err();
    assert!(matches!(&err, ReleaseError::ArtifactMismatch { reason, .. } if reason.contains("symbolic link")), "{err:?}");
    check_refused("symlink");
    // A FIFO.
    std::fs::remove_file(&path).unwrap();
    let c = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    // SAFETY: `c` is a valid NUL-terminated path that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let result = tokio::time::timeout(Duration::from_secs(5), rig.updater.stage(&release, &nop())).await.expect("a FIFO must not hang the feed");
    assert!(matches!(result.unwrap_err(), ReleaseError::ArtifactMismatch { .. }));
    check_refused("fifo");
    // Missing.
    std::fs::remove_file(&path).unwrap();
    let err = rig.updater.stage(&release, &nop()).await.unwrap_err();
    assert!(matches!(&err, ReleaseError::Network(m) if m.contains("has no file")), "{err:?}");
    check_refused("missing");
    // Repaired: stages.
    std::fs::write(&path, &original).unwrap();
    rig.updater.stage(&release, &nop()).await.unwrap();
}

#[tokio::test]
async fn hostile_names_never_reach_the_file_system() {
    let rig = Rig::new(Kind::File).await;
    let published = rig.world.publish(&Release::new("0.3.0"));
    let feed = FileFeed::new(&rig.world.feed);
    // Plant a manifest outside the feed to make sure `..` would have found something.
    std::fs::create_dir_all(rig.world.tmp.path().join("stable/macos-aarch64")).unwrap();
    std::fs::write(rig.world.tmp.path().join("stable/macos-aarch64/release.json"), b"{}").unwrap();
    for channel in ["..", "../feed/stable", "stable/../stable", "", "/stable", ".hidden", "a\0b"] {
        assert!(feed.manifest(channel, "macos-aarch64").await.is_err(), "channel {channel:?}");
        assert!(feed.manifest("stable", channel).await.is_err(), "platform {channel:?}");
    }
    let art = published.manifest.artifact("mlcd").unwrap();
    let dest = rig.world.tmp.path().join("out");
    for path in ["../../../etc/passwd", "/etc/passwd", "bin//mlcd", "bin/./mlcd"] {
        let mut bad = art.clone();
        bad.path = path.into();
        assert!(matches!(feed.download(&published.manifest, &bad, &dest, &nop()).await.unwrap_err(), ReleaseError::BadPath(_)), "{path}");
    }
    let mut bad_manifest = published.manifest.clone();
    bad_manifest.version = "../0.3.0".into();
    assert!(feed.download(&bad_manifest, art, &dest, &nop()).await.is_err());
    assert!(!dest.exists());
}

#[tokio::test]
async fn download_ignores_an_artifact_url_and_never_overwrites() {
    let rig = Rig::new(Kind::File).await;
    let published = rig.world.publish(&Release::new("0.3.0"));
    let feed = FileFeed::new(&rig.world.feed);
    let mut art: Artifact = published.manifest.artifact("mlc").unwrap().clone();
    art.url = Some("https://cdn.example.com/mlc".into());
    let dest = rig.world.tmp.path().join("mlc");
    feed.download(&published.manifest, &art, &dest, &nop()).await.unwrap();
    assert_eq!(std::fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(mlc_release::verify::sha256_hex(&std::fs::read(&dest).unwrap()), art.sha256);
    // Second time the destination exists: refused, and the file is still there.
    assert!(matches!(feed.download(&published.manifest, &art, &dest, &nop()).await.unwrap_err(), ReleaseError::Io(_)));
    assert!(dest.exists());

    // A manifest artifact size the feed's file does not have never creates a destination.
    let mut big = art.clone();
    big.size += 1;
    let other = rig.world.tmp.path().join("other");
    assert!(matches!(feed.download(&published.manifest, &big, &other, &nop()).await.unwrap_err(), ReleaseError::ArtifactMismatch { .. }));
    assert!(!other.exists());
    // An absurd declared size is refused outright.
    let mut huge = art.clone();
    huge.size = (2 << 30) + 1;
    huge.kind = ArtifactKind::Asset;
    assert!(feed.download(&published.manifest, &huge, &other, &nop()).await.is_err());
    assert!(!other.exists());
}

#[tokio::test]
async fn a_missing_key_statement_is_none() {
    let world = World::new();
    assert!(FileFeed::new(&world.feed).key_statement().await.unwrap().is_none());
    world.publish_statement(b"{}", None);
    assert!(matches!(FileFeed::new(&world.feed).key_statement().await.unwrap_err(), ReleaseError::BadSignature(_)));
}
