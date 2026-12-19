//! The main flows of `Updater::check` and `Updater::stage` (spec §5.6, §6), each run against the HTTP feed
//! (a local server) and the file feed: available -> staged -> verified, up to date, and every refusal.
#![cfg(feature = "fetch")]

mod support;

use mlc_protocol::subzero::ReleaseStatus;
use mlc_release::manifest::{BINARIES, ReleaseId};
use mlc_release::ReleaseError;
use mlc_release::updater::{Available, CheckOutcome, Updater};
use std::os::unix::fs::PermissionsExt;
use support::*;

fn ver(s: &str) -> semver::Version {
    semver::Version::parse(s).unwrap()
}

async fn available(updater: &Updater) -> Box<Available> {
    match updater.check().await.unwrap() {
        CheckOutcome::Available(found) => found,
        other => panic!("expected an available release, got {other:?}"),
    }
}

fn nop() -> impl Fn(&str, u64, u64) + Send + Sync {
    |_, _, _| {}
}

fn later() -> u64 {
    NOW + 31 * DAY
}

fn with_hello(version: &str) -> Release {
    Release::new(version).asset("assets/defaults/widgets/hello.kdl", b"hello".to_vec())
}

// ───────────────────────────────────── the happy path ─────────────────────────────────────

async fn check_stage_install_verify(kind: Kind) {
    let rig = Rig::new(kind).await;
    let rel = with_hello("0.3.0");
    let published = rig.world.publish(&rel);

    let found = available(&rig.updater).await;
    let s = &found.summary;
    assert_eq!(s.id, format!("0.3.0+{}", rel.commit));
    assert_eq!((s.version.as_str(), s.channel.as_str()), ("0.3.0", "stable"));
    assert_eq!(s.commit, rel.commit);
    assert_eq!(s.notes, "notes of 0.3.0");
    assert_eq!((s.published_ms, s.api, s.store_schema), (NOW - HOUR, 1, 4));
    assert!(s.signed);
    assert_eq!(s.signed_by, vec![rig.world.signer.keyid.clone()]);
    // Nothing is installed: everything has to come over the wire, and every binary is new.
    assert_eq!(s.download_bytes, published.manifest.total_size());
    let mut changes = s.changes.clone();
    changes.sort();
    let mut all: Vec<String> = BINARIES.iter().map(|b| (*b).to_owned()).collect();
    all.sort();
    assert_eq!(changes, all);
    // The raw bytes are the published bytes, untouched.
    assert_eq!(found.raw.manifest, published.manifest_bytes);
    assert_eq!(found.raw.signature, published.sig_bytes);
    assert_eq!(found.manifest, published.manifest);

    // The check remembered what it saw, and when.
    let state = rig.world.state();
    assert_eq!(state.highest_seen("stable"), Some(ver("0.3.0")));
    assert_eq!(state.last_check_ms, Some(NOW));
    assert_eq!(state.last_error, None);
    assert!(rig.world.installed_ids().is_empty(), "a check installs nothing");

    let log = ProgressLog::default();
    let info = rig.updater.stage(&found, &log.report()).await.unwrap();
    assert_eq!(info.id, s.id);
    assert_eq!(info.status, ReleaseStatus::Staged);
    assert!(!info.active && !info.previous);
    assert!(info.signed);
    assert_eq!(info.signed_by, s.signed_by);

    let releases = rig.world.releases();
    let id = ReleaseId::parse(&info.id).unwrap();
    releases.reverify(&id).unwrap();
    assert!(releases.current().is_none() && releases.previous().is_none(), "staging never switches current");
    assert_eq!(rig.world.installed_ids(), vec![info.id.clone()]);
    assert!(rig.world.staging_leftovers().is_empty());

    // The audit copies are the verified bytes, and meta.json names the key.
    let dir = releases.dir(&id);
    assert_eq!(std::fs::read(dir.join("release.json")).unwrap(), published.manifest_bytes);
    assert_eq!(std::fs::read(dir.join("release.json.sig")).unwrap(), published.sig_bytes);
    let meta: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("meta.json")).unwrap()).unwrap();
    assert_eq!(meta["source"]["signed"]["keyids"][0], rig.world.signer.keyid.as_str());
    assert_eq!(meta["status"], "staged");
    // Every file is the published file, read-only, and binaries are executable.
    for (path, bytes) in rel.files() {
        let file = dir.join(&path);
        assert_eq!(std::fs::read(&file).unwrap(), bytes, "{path}");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, if path.starts_with("bin/") { 0o555 } else { 0o444 }, "{path}");
    }
    // The reported listing agrees.
    let listed = releases.list().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, info.id);

    // Progress: every artifact starts at 0 and ends complete.
    assert_eq!(log.names().len(), published.manifest.artifacts.len());
    for art in &published.manifest.artifacts {
        let entries: Vec<_> = log.entries().into_iter().filter(|(n, _, _)| *n == art.name).collect();
        assert_eq!(entries.first().map(|e| (e.1, e.2)), Some((0, art.size)), "{} starts at 0", art.name);
        assert_eq!(entries.last().map(|e| (e.1, e.2)), Some((art.size, art.size)), "{} ends complete", art.name);
        assert!(entries.windows(2).all(|w| w[0].1 <= w[1].1), "{} never goes backwards", art.name);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_check_available_stage_installed_and_verified() {
    check_stage_install_verify(Kind::Http).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_check_available_stage_installed_and_verified() {
    check_stage_install_verify(Kind::File).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn progress_is_throttled_for_a_large_artifact() {
    let rig = Rig::new(Kind::Http).await;
    // 1 MiB: at least a few reports, far fewer than one per read.
    rig.world.publish(&Release::new("0.3.0").binary("subzero", binary("subzero", "0.3.0", "big", 1 << 20)));
    let found = available(&rig.updater).await;
    let log = ProgressLog::default();
    rig.updater.stage(&found, &log.report()).await.unwrap();
    let big: Vec<_> = log.entries().into_iter().filter(|(n, _, _)| n == "subzero").collect();
    assert!(big.len() >= 4, "{big:?}");
    assert!(big.len() <= 12, "{big:?}");
    assert_eq!(big.last().unwrap().1, big.last().unwrap().2);
}

// ───────────────────────────────────── up to date ─────────────────────────────────────

async fn up_to_date(kind: Kind) {
    let rig = Rig::new(kind).await;
    // The installed version itself.
    rig.world.publish(&Release::new("0.2.0"));
    match rig.updater.check().await.unwrap() {
        CheckOutcome::UpToDate { feed_version } => assert_eq!(feed_version, "0.2.0"),
        other => panic!("{other:?}"),
    }
    // The floor is recorded even when there is nothing to install: the manifest was verified.
    let state = rig.world.state();
    assert_eq!(state.highest_seen("stable"), Some(ver("0.2.0")));
    assert_eq!((state.last_check_ms, state.last_error), (Some(NOW), None));
    assert!(rig.world.installed_ids().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_up_to_date() {
    up_to_date(Kind::Http).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_up_to_date() {
    up_to_date(Kind::File).await;
}

#[tokio::test]
async fn a_feed_older_than_installed_but_not_below_the_floor_is_up_to_date() {
    let rig = Rig::new(Kind::File).await;
    rig.world.publish(&Release::new("0.1.5"));
    match rig.updater.check().await.unwrap() {
        CheckOutcome::UpToDate { feed_version } => assert_eq!(feed_version, "0.1.5"),
        other => panic!("{other:?}"),
    }
    assert_eq!(rig.world.state().highest_seen("stable"), Some(ver("0.1.5")));
}

#[tokio::test]
async fn a_prerelease_of_the_installed_version_is_not_newer() {
    let rig = Rig::new(Kind::File).await;
    rig.world.publish(&Release::new("0.2.0-rc.1"));
    assert!(matches!(rig.updater.check().await.unwrap(), CheckOutcome::UpToDate { .. }));
    // ... while the next patch release is.
    rig.world.publish(&Release::new("0.2.1"));
    assert!(matches!(rig.updater.check().await.unwrap(), CheckOutcome::Available(_)));
}

// ───────────────────────────────────── tampering ─────────────────────────────────────

async fn tampered_artifact(kind: Kind) {
    let rig = Rig::new(kind).await;
    rig.world.publish(&with_hello("0.3.0"));
    let found = available(&rig.updater).await;

    for victim in ["bin/mlc", "assets/defaults/widgets/hello.kdl"] {
        rig.flip(&feed_artifact("0.3.0", victim));
        let err = rig.updater.stage(&found, &nop()).await.unwrap_err();
        match &err {
            ReleaseError::ArtifactMismatch { name, .. } => assert!(victim.ends_with(name.as_str()) || name == "defaults/widgets/hello.kdl", "{name} for {victim}"),
            other => panic!("{victim}: expected ArtifactMismatch, got {other:?}"),
        }
        assert!(rig.world.installed_ids().is_empty(), "nothing is installed after {err}");
        assert!(rig.world.staging_leftovers().is_empty(), "the staging directory is removed after {err}");
        rig.unflip(&feed_artifact("0.3.0", victim));
    }

    // The lock was released and nothing is stuck: with the feed repaired the same release stages.
    let info = rig.updater.stage(&found, &nop()).await.unwrap();
    rig.world.releases().reverify(&ReleaseId::parse(&info.id).unwrap()).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_a_tampered_artifact_installs_nothing() {
    tampered_artifact(Kind::Http).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_a_tampered_artifact_installs_nothing() {
    tampered_artifact(Kind::File).await;
}

#[tokio::test]
async fn a_binary_that_identifies_as_another_component_is_refused() {
    let rig = Rig::new(Kind::File).await;
    // `mlc` carries mlcd's identity: right hash (the manifest is built from it), wrong component.
    rig.world.publish(&Release::new("0.3.0").binary("mlc", binary("mlcd", "0.3.0", "mlc", 3000)));
    let found = available(&rig.updater).await;
    let err = rig.updater.stage(&found, &nop()).await.unwrap_err();
    assert!(matches!(err, ReleaseError::ArtifactMismatch { ref name, .. } if name == "mlc"), "{err:?}");
    assert!(rig.world.installed_ids().is_empty() && rig.world.staging_leftovers().is_empty());
}

#[tokio::test]
async fn a_binary_that_identifies_as_another_version_is_refused() {
    let rig = Rig::new(Kind::File).await;
    rig.world.publish(&Release::new("0.3.0").binary("subzero", binary("subzero", "0.2.9", "sz", 3000)));
    let found = available(&rig.updater).await;
    let err = rig.updater.stage(&found, &nop()).await.unwrap_err();
    assert!(matches!(err, ReleaseError::ArtifactMismatch { ref name, .. } if name == "subzero"), "{err:?}");
    assert!(rig.world.installed_ids().is_empty() && rig.world.staging_leftovers().is_empty());
}

async fn tampered_manifest_or_signature(kind: Kind) {
    let rig = Rig::new(kind).await;
    rig.world.publish(&with_hello("0.3.0"));
    for target in ["stable/macos-aarch64/release.json", "stable/macos-aarch64/release.json.sig"] {
        rig.flip(target);
        let err = rig.updater.check().await.unwrap_err();
        assert!(matches!(err, ReleaseError::BadSignature(_)), "{target}: {err:?}");
        rig.unflip(target);
    }
    // Nothing was believed: the floor did not move, the failure was recorded.
    let state = rig.world.state();
    assert_eq!(state.highest_seen("stable"), None);
    assert!(state.last_error.as_deref().is_some_and(|e| e.contains("signature")), "{:?}", state.last_error);
    assert_eq!(state.last_check_ms, Some(NOW));
    // And the next, honest check succeeds and clears the error.
    available(&rig.updater).await;
    assert_eq!(rig.world.state().last_error, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_tampered_manifest_and_signature_are_refused() {
    tampered_manifest_or_signature(Kind::Http).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_tampered_manifest_and_signature_are_refused() {
    tampered_manifest_or_signature(Kind::File).await;
}

#[tokio::test]
async fn a_manifest_signed_by_an_unknown_key_is_refused() {
    let rig = Rig::new(Kind::File).await;
    let mallory = Signer::new();
    Release::new("0.3.0").publish(&rig.world.feed, &mallory);
    let err = rig.updater.check().await.unwrap_err();
    assert!(matches!(err, ReleaseError::BadSignature(_)), "{err:?}");
    assert_eq!(rig.world.state().highest_seen("stable"), None);
}

#[tokio::test]
async fn a_signature_over_another_manifest_is_refused() {
    let rig = Rig::new(Kind::File).await;
    // 0.3.0's signature on 0.4.0's manifest: a replayed signature file.
    let old = rig.world.publish(&Release::new("0.3.0"));
    let dir = rig.world.feed.join("stable/macos-aarch64");
    let new = Release::new("0.4.0").manifest();
    std::fs::write(dir.join("release.json"), serde_json::to_vec_pretty(&new).unwrap()).unwrap();
    std::fs::write(dir.join("release.json.sig"), &old.sig_bytes).unwrap();
    assert!(matches!(rig.updater.check().await.unwrap_err(), ReleaseError::BadSignature(_)));
}

async fn no_trusted_keys_means_no_request(kind: Kind) {
    let rig = Rig::new(kind).await;
    rig.world.publish(&Release::new("0.3.0"));
    // The effective set is the stored one (higher serial), and it is empty.
    rig.world.trust(&[], STORED_SERIAL);
    let err = rig.updater.check().await.unwrap_err();
    assert!(matches!(err, ReleaseError::NoTrustedKeys), "{err:?}");
    if let Some(server) = &rig.server {
        assert!(server.hits().is_empty(), "with nothing to verify against, nothing is fetched");
    }
    assert!(rig.world.state().last_error.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_no_trusted_keys_means_no_request() {
    no_trusted_keys_means_no_request(Kind::Http).await;
}

#[tokio::test]
async fn file_no_trusted_keys_means_no_request() {
    no_trusted_keys_means_no_request(Kind::File).await;
}

// ───────────────────────────────────── freshness, target, rollback ─────────────────────────────────────

/// Publish `rel` as signed, then make the updater ask for a manifest that says it is for another target by
/// putting a manifest of `rel`'s (different) channel/platform at the path the updater requests.
fn publish_for_elsewhere(world: &World, rel: &Release) {
    let published = rel.publish(&world.feed, &world.signer);
    let wanted = world.feed.join("stable/macos-aarch64");
    std::fs::create_dir_all(&wanted).unwrap();
    std::fs::write(wanted.join("release.json"), &published.manifest_bytes).unwrap();
    std::fs::write(wanted.join("release.json.sig"), &published.sig_bytes).unwrap();
}

#[tokio::test]
async fn the_manifest_must_be_fresh_and_for_this_machine() {
    let rig = Rig::new(Kind::File).await;

    let mut expired = Release::new("0.3.0");
    expired.expires_ms = NOW - 5000;
    rig.world.publish(&expired);
    assert!(matches!(rig.updater.check().await.unwrap_err(), ReleaseError::Expired { ago_s: 5 }));

    let mut future = Release::new("0.3.0");
    future.published_ms = NOW + 11 * 60_000;
    rig.world.publish(&future);
    assert!(matches!(rig.updater.check().await.unwrap_err(), ReleaseError::FromTheFuture));

    // Inside the tolerated skew is fine.
    let mut skewed = Release::new("0.3.0");
    skewed.published_ms = NOW + 9 * 60_000;
    rig.world.publish(&skewed);
    assert!(matches!(rig.updater.check().await.unwrap(), CheckOutcome::Available(_)));

    let mut needs_more = Release::new("0.4.0");
    needs_more.min_updater = Some("9.0.0".into());
    rig.world.publish(&needs_more);
    assert!(matches!(rig.updater.check().await.unwrap_err(), ReleaseError::UpdaterTooOld { .. }));

    let mut other_platform = Release::new("0.4.0");
    other_platform.platform = "macos-x86_64".into();
    publish_for_elsewhere(&rig.world, &other_platform);
    assert!(matches!(rig.updater.check().await.unwrap_err(), ReleaseError::WrongTarget { .. }));

    let mut other_channel = Release::new("0.4.0");
    other_channel.channel = "beta".into();
    publish_for_elsewhere(&rig.world, &other_channel);
    assert!(matches!(rig.updater.check().await.unwrap_err(), ReleaseError::WrongTarget { .. }));

    // Only the one accepted manifest (0.3.0) moved the floor.
    assert_eq!(rig.world.state().highest_seen("stable"), Some(ver("0.3.0")));
}

#[tokio::test]
async fn a_manifest_that_has_expired_is_refused_even_when_staging() {
    let rig = Rig::new(Kind::File).await;
    rig.world.publish(&with_hello("0.3.0"));
    let found = available(&rig.updater).await;
    let mut late = rig.world.file_updater();
    late.now_ms = later;
    let err = late.stage(&found, &nop()).await.unwrap_err();
    assert!(matches!(err, ReleaseError::Expired { .. }), "{err:?}");
    assert!(rig.world.installed_ids().is_empty() && rig.world.staging_leftovers().is_empty());
}

async fn rollback_after_a_newer_version_was_seen(kind: Kind) {
    let rig = Rig::new(kind).await;
    rig.world.publish(&Release::new("0.4.0"));
    available(&rig.updater).await;
    assert_eq!(rig.world.state().highest_seen("stable"), Some(ver("0.4.0")));

    // An attacker (or a stale mirror) serves the old, properly signed, still unexpired 0.3.0.
    rig.world.publish(&Release::new("0.3.0"));
    let err = rig.updater.check().await.unwrap_err();
    assert!(matches!(&err, ReleaseError::Rollback { seen, offered } if seen == "0.4.0" && offered == "0.3.0"), "{err:?}");
    let state = rig.world.state();
    assert_eq!(state.highest_seen("stable"), Some(ver("0.4.0")), "the floor never goes down");
    assert!(state.last_error.as_deref().is_some_and(|e| e.contains("0.3.0")), "{:?}", state.last_error);

    // The floor is per channel: another channel is not held back by it.
    let mut beta = rig.world.file_updater();
    beta.channel = "beta".into();
    let mut b = Release::new("0.3.0");
    b.channel = "beta".into();
    rig.world.publish(&b);
    assert!(matches!(beta.check().await.unwrap(), CheckOutcome::Available(_)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_rollback_is_refused() {
    rollback_after_a_newer_version_was_seen(Kind::Http).await;
}

#[tokio::test]
async fn file_rollback_is_refused() {
    rollback_after_a_newer_version_was_seen(Kind::File).await;
}

#[tokio::test]
async fn staging_an_older_release_than_one_seen_since_is_a_rollback() {
    let rig = Rig::new(Kind::File).await;
    rig.world.publish(&Release::new("0.3.0"));
    let found = available(&rig.updater).await;
    // Meanwhile another check (the CLI, say) saw 0.4.0.
    rig.world.publish(&Release::new("0.4.0"));
    available(&rig.updater).await;
    let err = rig.updater.stage(&found, &nop()).await.unwrap_err();
    assert!(matches!(err, ReleaseError::Rollback { .. }), "{err:?}");
    assert!(rig.world.installed_ids().is_empty() && rig.world.staging_leftovers().is_empty());
}

// ───────────────────────────────────── the same version again ─────────────────────────────────────

async fn same_version_served_again(kind: Kind) {
    let rig = Rig::new(kind).await;
    rig.world.publish(&with_hello("0.3.0"));
    let first = available(&rig.updater).await;
    // A re-publication of the very same version is not a rollback and is offered again.
    let second = available(&rig.updater).await;
    assert_eq!(first.summary, second.summary);
    assert_eq!(rig.world.state().highest_seen("stable"), Some(ver("0.3.0")));

    let a = rig.updater.stage(&first, &nop()).await.unwrap();
    let requests_after_first = rig.artifact_requests();
    // Staging it again is a no-op that hands back the installed release without fetching anything.
    let log = ProgressLog::default();
    let b = rig.updater.stage(&second, &log.report()).await.unwrap();
    assert_eq!(a, b);
    assert_eq!(rig.artifact_requests(), requests_after_first);
    assert!(log.entries().is_empty());
    assert_eq!(rig.world.installed_ids(), vec![a.id.clone()]);
    assert!(rig.world.staging_leftovers().is_empty());

    // Once installed, a check still offers it (it is newer than what runs) but it costs nothing to download.
    match rig.updater.check().await.unwrap() {
        CheckOutcome::Available(found) => assert_eq!(found.summary.download_bytes, 0),
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_the_same_version_served_again() {
    same_version_served_again(Kind::Http).await;
}

#[tokio::test]
async fn file_the_same_version_served_again() {
    same_version_served_again(Kind::File).await;
}

#[tokio::test]
async fn the_same_id_with_different_content_is_refused_before_downloading() {
    let rig = Rig::new(Kind::File).await;
    let rel = Release::new("0.3.0");
    rig.world.publish(&rel);
    let found = available(&rig.updater).await;
    rig.updater.stage(&found, &nop()).await.unwrap();
    // The maintainer re-publishes 0.3.0 (same commit!) with a different mlc.
    let mut again = rel.clone().binary("mlc", binary("mlc", "0.3.0", "different", 3000));
    again.commit = rel.commit.clone();
    rig.world.publish(&again);
    let found = available(&rig.updater).await;
    let err = rig.updater.stage(&found, &nop()).await.unwrap_err();
    assert!(err.to_string().contains("already installed with different content"), "{err}");
    assert!(rig.world.staging_leftovers().is_empty());
}

#[tokio::test]
async fn staging_hands_back_an_installed_release_only_after_verifying_it() {
    let rig = Rig::new(Kind::File).await;
    rig.world.publish(&Release::new("0.3.0"));
    let found = available(&rig.updater).await;
    let info = rig.updater.stage(&found, &nop()).await.unwrap();
    // Damage an installed file (making it writable first, as an attacker with the user's rights could).
    let id = ReleaseId::parse(&info.id).unwrap();
    let file = rig.world.releases().dir(&id).join("bin/mlc");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    flip_file(&file);
    assert!(rig.world.releases().reverify(&id).is_err(), "precondition: damaged");
    // A damaged copy is never handed back as installed: staging again replaces it with the verified one, so
    // the release can be activated after all (the only other way out was deleting it by hand).
    let again = rig.updater.stage(&found, &nop()).await.unwrap();
    assert_eq!(again.id, info.id);
    rig.world.releases().reverify(&id).unwrap();
    assert!(rig.world.staging_leftovers().is_empty());
}

#[tokio::test]
async fn a_damaged_release_that_is_current_is_reported_not_replaced() {
    let rig = Rig::new(Kind::File).await;
    rig.world.publish(&Release::new("0.3.0"));
    let found = available(&rig.updater).await;
    let info = rig.updater.stage(&found, &nop()).await.unwrap();
    let id = ReleaseId::parse(&info.id).unwrap();
    rig.world.releases().switch_current(&id).unwrap();
    let file = rig.world.releases().dir(&id).join("bin/mlc");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    flip_file(&file);
    let err = rig.updater.stage(&found, &nop()).await.unwrap_err();
    assert!(matches!(err, ReleaseError::ArtifactMismatch { ref name, .. } if name == "mlc"), "{err:?}");
    assert!(rig.world.releases().dir(&id).exists());
}

fn make_old(path: &std::path::Path, secs_ago: i64) {
    use std::os::unix::ffi::OsStrExt;
    let when = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64 - secs_ago;
    let times = [libc::timeval { tv_sec: when, tv_usec: 0 }, libc::timeval { tv_sec: when, tv_usec: 0 }];
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: `c` is a valid NUL-terminated path and `times` holds the two timevals utimes reads.
    assert_eq!(unsafe { libc::utimes(c.as_ptr(), times.as_ptr()) }, 0);
}

#[tokio::test]
async fn a_stale_staging_directory_of_a_dead_process_is_removed_by_the_next_stage() {
    let world = World::new();
    // What a killed mlcd leaves behind: `.staging-<id>-<its pid>`, a big partial download, no lock holder.
    let stale = world.home.join("releases/.staging-0.2.5+aaaaaaaaaaaa-424242");
    std::fs::create_dir_all(stale.join("bin")).unwrap();
    std::fs::write(stale.join("bin/mlcd"), vec![7u8; 1 << 20]).unwrap();
    std::fs::write(stale.join(".staging.lock"), b"").unwrap();
    make_old(&stale, 3 * 3600);

    world.publish(&Release::new("0.3.0"));
    let updater = world.file_updater();
    let CheckOutcome::Available(found) = updater.check().await.unwrap() else { panic!("expected an update") };
    updater.stage(&found, &|_, _, _| {}).await.unwrap();

    assert!(world.staging_leftovers().is_empty(), "spec 4.1: stale staging is pruned; still there: {:?}", world.staging_leftovers());
}

#[tokio::test]
async fn staging_cleans_up_old_releases_but_keeps_the_newest_and_the_running_ones() {
    let world = World::new();
    let rel = world.releases();
    let mut ids = Vec::new();
    for minor in 3..=8u32 {
        world.publish(&Release::new(&format!("0.{minor}.0")));
        let updater = world.file_updater();
        let CheckOutcome::Available(found) = updater.check().await.unwrap() else { panic!("expected an update") };
        let info = updater.stage(&found, &|_, _, _| {}).await.unwrap();
        let id = ReleaseId::parse(&info.id).unwrap();
        if minor == 3 {
            rel.switch_current(&id).unwrap();
        }
        ids.push(info.id);
        // Installed releases get distinct installed_ms values (they sort newest first by it).
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let left = world.installed_ids();
    // current (0.3.0) plus the newest KEEP_RELEASES.
    assert_eq!(left.len(), 1 + mlc_release::layout::KEEP_RELEASES, "{left:?}");
    assert!(left.contains(&ids[0]), "current was removed: {left:?}");
    assert!(left.contains(ids.last().unwrap()), "the newest was removed: {left:?}");
    assert!(!left.contains(&ids[1]), "the oldest waiting release is still there: {left:?}");
}

// ───────────────────────────────────── stage trusts nothing it is handed ─────────────────────────────────────

#[tokio::test]
async fn stage_checks_the_signed_bytes_not_the_struct() {
    let rig = Rig::new(Kind::File).await;
    rig.world.publish(&with_hello("0.3.0"));
    let found = available(&rig.updater).await;

    // The signed bytes were changed after the check.
    let mut doctored = (*found).clone();
    doctored.raw.manifest[10] ^= 0x01;
    assert!(matches!(rig.updater.stage(&doctored, &nop()).await.unwrap_err(), ReleaseError::BadSignature(_)));

    // The signature is from somebody else.
    let mut forged = (*found).clone();
    forged.raw.signature = Signer::new().sig_file(&forged.raw.manifest);
    assert!(matches!(rig.updater.stage(&forged, &nop()).await.unwrap_err(), ReleaseError::BadSignature(_)));

    // The struct says something the signed bytes do not (a digest swapped for another).
    let mut lying = (*found).clone();
    lying.manifest.artifacts[0].sha256 = "0".repeat(64);
    let err = rig.updater.stage(&lying, &nop()).await.unwrap_err();
    assert!(err.to_string().contains("does not match"), "{err}");
    let mut renamed = (*found).clone();
    renamed.manifest.commit = "deadbeefdead".into();
    assert!(rig.updater.stage(&renamed, &nop()).await.is_err());

    // A release that is not newer than what runs.
    let mut current = rig.world.file_updater();
    current.installed = World::installed("0.3.0");
    assert!(matches!(current.stage(&found, &nop()).await.unwrap_err(), ReleaseError::NotNewer { .. }));

    assert!(rig.world.installed_ids().is_empty() && rig.world.staging_leftovers().is_empty());
    // The genuine one still works afterwards.
    rig.updater.stage(&found, &nop()).await.unwrap();
}

#[tokio::test]
async fn stage_without_keys_is_refused() {
    let rig = Rig::new(Kind::File).await;
    rig.world.publish(&Release::new("0.3.0"));
    let found = available(&rig.updater).await;
    rig.world.trust(&[], STORED_SERIAL);
    assert!(matches!(rig.updater.stage(&found, &nop()).await.unwrap_err(), ReleaseError::NoTrustedKeys));
}

#[tokio::test]
async fn staging_never_switches_current_and_leaves_installed_releases_alone() {
    let rig = Rig::new(Kind::File).await;
    rig.world.publish(&Release::new("0.3.0"));
    let found = available(&rig.updater).await;
    let first = rig.updater.stage(&found, &nop()).await.unwrap();
    let first_id = ReleaseId::parse(&first.id).unwrap();
    let releases = rig.world.releases();
    {
        let _lock = releases.lock().unwrap();
        releases.switch_current(&first_id).unwrap();
    }
    let before = std::fs::metadata(releases.dir(&first_id).join("bin/mlcd")).unwrap();

    // Now installed is 0.3.0 and a newer release comes.
    let mut running = rig.world.file_updater();
    running.installed = World::installed("0.3.0");
    rig.world.publish(&Release::new("0.4.0"));
    let CheckOutcome::Available(next) = running.check().await.unwrap() else { panic!("expected 0.4.0") };
    // Every binary is new, so every binary is a change; the summary is relative to the *current* release.
    assert_eq!(next.summary.changes.len(), BINARIES.len());
    let second = running.stage(&next, &nop()).await.unwrap();

    assert_eq!(releases.current(), Some(first_id.clone()), "current is still the old release");
    assert_eq!(releases.previous(), None);
    assert!(!second.active);
    assert_eq!(rig.world.installed_ids().len(), 2);
    let after = std::fs::metadata(releases.dir(&first_id).join("bin/mlcd")).unwrap();
    use std::os::unix::fs::MetadataExt;
    assert_eq!((before.ino(), before.mtime(), before.mode()), (after.ino(), after.mtime(), after.mode()));
    releases.reverify(&first_id).unwrap();
}

#[tokio::test]
async fn futures_are_send_so_the_daemon_can_spawn_them() {
    fn assert_send<T: Send>(_: &T) {}
    let rig = Rig::new(Kind::File).await;
    assert_send(&rig.updater.check());
    let found = Available { manifest: Release::new("0.3.0").manifest(), raw: mlc_release::feed::RawManifest { manifest: Vec::new(), signature: Vec::new() }, summary: Default::default() };
    let progress = nop();
    assert_send(&rig.updater.stage(&found, &progress));
}

#[tokio::test]
async fn a_damaged_state_file_stops_the_check_and_is_left_alone() {
    let rig = Rig::new(Kind::File).await;
    rig.world.publish(&Release::new("0.3.0"));
    let path = rig.world.home.join("updates/state.json");
    std::fs::write(&path, b"{ this is not json").unwrap();
    let err = rig.updater.check().await.unwrap_err();
    assert!(matches!(err, ReleaseError::BadState { .. }), "{err:?}");
    assert_eq!(std::fs::read(&path).unwrap(), b"{ this is not json", "never reset automatically");
    let found = Available { manifest: Release::new("0.3.0").manifest(), raw: mlc_release::feed::RawManifest { manifest: Vec::new(), signature: Vec::new() }, summary: Default::default() };
    assert!(matches!(rig.updater.stage(&found, &nop()).await.unwrap_err(), ReleaseError::BadState { .. }));
}

#[tokio::test]
async fn a_missing_feed_file_is_a_network_error_that_is_recorded() {
    let rig = Rig::new(Kind::File).await;
    let err = rig.updater.check().await.unwrap_err();
    assert!(matches!(err, ReleaseError::Network(_)), "{err:?}");
    assert!(err.to_string().contains("release.json"), "{err}");
    let state = rig.world.state();
    assert_eq!(state.last_check_ms, Some(NOW));
    assert!(state.last_error.is_some());
    assert_eq!(state.highest_seen("stable"), None);
}

#[tokio::test]
async fn an_installed_version_that_is_not_a_version_is_an_error_not_a_guess() {
    let rig = Rig::new(Kind::File).await;
    rig.world.publish(&Release::new("0.3.0"));
    let mut broken = rig.world.file_updater();
    broken.installed.version = "dev".into();
    assert!(matches!(broken.check().await.unwrap_err(), ReleaseError::Other(_)));
}

#[tokio::test]
async fn a_fresh_install_has_no_state_yet_and_a_check_creates_only_the_state() {
    let rig = Rig::new(Kind::File).await;
    rig.world.publish(&Release::new("0.3.0"));
    // Nothing at all under the home: no updates/ (so no stored keys, no state), no releases/.
    std::fs::remove_dir_all(rig.world.home.join("updates")).unwrap();
    assert!(std::fs::read_dir(&rig.world.home).unwrap().next().is_none());

    // With the shipped key set (empty today) nothing can be verified; once the maintainer ships a key this
    // becomes a signature failure instead, because the test feed is signed by a throwaway key.
    let err = rig.updater.check().await.unwrap_err();
    assert!(matches!(err, ReleaseError::NoTrustedKeys | ReleaseError::BadSignature(_)), "{err:?}");
    let state = rig.world.state();
    assert_eq!(state.last_check_ms, Some(NOW));
    assert!(state.last_error.is_some());
    assert_eq!(state.highest_seen("stable"), None);
    assert!(!rig.world.home.join("releases").exists(), "a check never touches releases/");

    // Trust is established (a stored rotation), and the very same state file carries on.
    rig.world.trust(&[&rig.world.signer], STORED_SERIAL);
    available(&rig.updater).await;
    assert_eq!(rig.world.state().last_error, None);
    assert!(!rig.world.home.join("releases").exists(), "a check never touches releases/");
    let mode = std::fs::metadata(rig.world.home.join("updates/state.json")).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}
