//! Artifacts that are identical to ones in an installed release are not downloaded again (spec §6): they are
//! hard-linked from the installed copy (a copy when linking does not apply), verified like a download, and a
//! copy that no longer matches is replaced by a real download. The installed release is never changed.
#![cfg(feature = "fetch")]

mod support;

use mlc_protocol::subzero::{ReleaseInfo, ReleaseStatus};
use mlc_release::manifest::ReleaseId;
use mlc_release::updater::{Available, CheckOutcome};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use support::*;

const BIG: &str = "assets/big.bin";
const ALPHA: &str = "assets/defaults/alpha.kdl";
const CHANGING: &str = "assets/changing.txt";

fn nop() -> impl Fn(&str, u64, u64) + Send + Sync {
    |_, _, _| {}
}

/// 0.3.0: `mlc` has no embedded identity (so it can be byte-identical in the next version), a 300 KB asset, a
/// small asset, and one that changes.
fn first_release() -> Release {
    Release::new("0.3.0")
        .binary("mlc", plain_binary("mlc", 3000))
        .asset(BIG, filler("big", 300_000))
        .asset(ALPHA, b"alpha".to_vec())
        .asset(CHANGING, b"version one".to_vec())
}

/// 0.4.0: `mlc`, the big asset and alpha are untouched; the other binaries change (they carry their version) and
/// so does `changing.txt`.
fn second_release() -> Release {
    Release::new("0.4.0")
        .binary("mlc", plain_binary("mlc", 3000))
        .asset(BIG, filler("big", 300_000))
        .asset(ALPHA, b"alpha".to_vec())
        .asset(CHANGING, b"version two".to_vec())
}

async fn found(updater: &mlc_release::updater::Updater) -> Box<Available> {
    match updater.check().await.unwrap() {
        CheckOutcome::Available(f) => f,
        other => panic!("expected an available release, got {other:?}"),
    }
}

/// Stage `first_release` and (when `activate`) make it `current`, as sub-zero would. Returns its info.
async fn install_first(rig: &Rig, activate: bool) -> ReleaseInfo {
    rig.world.publish(&first_release());
    let f = found(&rig.updater).await;
    let info = rig.updater.stage(&f, &nop()).await.unwrap();
    if activate {
        let releases = rig.world.releases();
        let _lock = releases.lock().unwrap();
        releases.switch_current(&ReleaseId::parse(&info.id).unwrap()).unwrap();
    }
    info
}

fn path_in(rig: &Rig, info: &ReleaseInfo, rel: &str) -> std::path::PathBuf {
    rig.world.releases().dir(&ReleaseId::parse(&info.id).unwrap()).join(rel)
}

async fn reuse_scenario(kind: Kind) {
    let rig = Rig::new(kind).await;
    let first = install_first(&rig, true).await;
    // From here on the running release is 0.3.0.
    let mut running = rig.world.updater(match kind {
        Kind::Http => Box::new(rig.world.http_feed(rig.server.as_ref().unwrap())),
        Kind::File => Box::new(mlc_release::feed::FileFeed::new(&rig.world.feed)),
    });
    running.installed = World::installed("0.3.0");

    let installed_mlc = path_in(&rig, &first, "bin/mlc");
    let before = std::fs::metadata(&installed_mlc).unwrap();

    let second = second_release();
    let published = rig.world.publish(&second);
    let next = found(&running).await;

    // The summary counts only what is new: four binaries (mlc is the same) and the changed asset.
    let mut changes = next.summary.changes.clone();
    changes.sort();
    assert_eq!(changes, ["malachite", "malachite-ui", "mlcd", "subzero"], "mlc is identical to the running one");
    let size = |name: &str| published.manifest.artifact(name).unwrap().size;
    let new_bytes: u64 = ["mlcd", "malachite", "malachite-ui", "subzero", "changing.txt"].iter().map(|n| size(n)).sum();
    assert_eq!(next.summary.download_bytes, new_bytes);
    assert!(new_bytes < published.manifest.total_size());

    let requests_before = rig.artifact_requests();
    let log = ProgressLog::default();
    let info = running.stage(&next, &log.report()).await.unwrap();
    assert_eq!(info.status, ReleaseStatus::Staged);

    // Only the five new artifacts were requested, not the eight in the manifest.
    if kind == Kind::Http {
        let fetched: Vec<String> = rig.server.as_ref().unwrap().artifact_hits()[requests_before..].iter().map(|h| h.path.clone()).collect();
        assert_eq!(fetched.len(), 5, "{fetched:?}");
        for reused in ["bin/mlc", BIG, ALPHA] {
            assert!(!fetched.iter().any(|p| p.ends_with(reused)), "{reused} was downloaded: {fetched:?}");
        }
        assert!(fetched.iter().any(|p| p.ends_with("changing.txt")));
    }

    // The reused files are the installed files themselves (one inode, no extra disk), the new ones are not.
    for rel in ["bin/mlc", BIG, ALPHA] {
        let (old, new) = (std::fs::metadata(path_in(&rig, &first, rel)).unwrap(), std::fs::metadata(path_in(&rig, &info, rel)).unwrap());
        assert_eq!(old.ino(), new.ino(), "{rel} should be a hard link");
        assert!(new.nlink() >= 2, "{rel}");
    }
    for rel in ["bin/mlcd", CHANGING] {
        let (old, new) = (std::fs::metadata(path_in(&rig, &first, rel)).unwrap(), std::fs::metadata(path_in(&rig, &info, rel)).unwrap());
        assert_ne!(old.ino(), new.ino(), "{rel} is new");
    }
    assert_eq!(std::fs::read(path_in(&rig, &info, CHANGING)).unwrap(), b"version two");
    assert_eq!(std::fs::read(path_in(&rig, &info, BIG)).unwrap(), filler("big", 300_000));

    // Reused artifacts report themselves once, complete; downloaded ones from 0 to their size.
    for (name, art_size) in [("mlc", size("mlc")), ("big.bin", size("big.bin")), ("defaults/alpha.kdl", size("defaults/alpha.kdl"))] {
        assert_eq!(log.entries().into_iter().filter(|(n, _, _)| n == name).collect::<Vec<_>>(), vec![(name.to_owned(), art_size, art_size)], "{name}");
    }
    assert!(log.entries().iter().any(|(n, d, _)| n == "mlcd" && *d == 0));

    // Both releases verify, the installed one was not touched, and current did not move.
    let releases = rig.world.releases();
    releases.reverify(&ReleaseId::parse(&info.id).unwrap()).unwrap();
    releases.reverify(&ReleaseId::parse(&first.id).unwrap()).unwrap();
    let after = std::fs::metadata(&installed_mlc).unwrap();
    assert_eq!((before.mode(), before.mtime(), before.mtime_nsec()), (after.mode(), after.mtime(), after.mtime_nsec()));
    assert_eq!(after.permissions().mode() & 0o777, 0o555);
    assert_eq!(releases.current().map(|c| c.to_string()), Some(first.id.clone()));
    assert!(rig.world.staging_leftovers().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_identical_artifacts_are_reused_not_downloaded() {
    reuse_scenario(Kind::Http).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_identical_artifacts_are_reused_not_copied_from_the_feed() {
    reuse_scenario(Kind::File).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn any_installed_release_is_a_source_not_only_the_current_one() {
    let rig = Rig::new(Kind::Http).await;
    let first = install_first(&rig, false).await;
    rig.world.publish(&second_release());
    let mut running = rig.world.http_updater(rig.server.as_ref().unwrap());
    running.installed = World::installed("0.3.0");
    let next = found(&running).await;
    // No `current`: everything counts as changed, but the artifacts already on disk are still not downloaded.
    assert_eq!(next.summary.changes.len(), 5);
    let before = rig.artifact_requests();
    let info = running.stage(&next, &nop()).await.unwrap();
    assert_eq!(rig.artifact_requests() - before, 5);
    assert_eq!(std::fs::metadata(path_in(&rig, &first, BIG)).unwrap().ino(), std::fs::metadata(path_in(&rig, &info, BIG)).unwrap().ino());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_damaged_installed_copy_is_downloaded_instead() {
    let rig = Rig::new(Kind::Http).await;
    let first = install_first(&rig, true).await;
    rig.world.publish(&second_release());
    // Someone with the user's rights damages the installed asset (same length, so only the hash notices).
    let victim = path_in(&rig, &first, BIG);
    std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o644)).unwrap();
    flip_file(&victim);

    let mut running = rig.world.http_updater(rig.server.as_ref().unwrap());
    running.installed = World::installed("0.3.0");
    let next = found(&running).await;
    let before = rig.artifact_requests();
    let info = running.stage(&next, &nop()).await.unwrap();

    let fetched: Vec<String> = rig.server.as_ref().unwrap().artifact_hits()[before..].iter().map(|h| h.path.clone()).collect();
    assert!(fetched.iter().any(|p| p.ends_with(BIG)), "the damaged file had to be downloaded: {fetched:?}");
    assert_eq!(fetched.len(), 6, "{fetched:?}");
    let new = path_in(&rig, &info, BIG);
    assert_eq!(std::fs::read(&new).unwrap(), filler("big", 300_000), "the new release has the right bytes");
    assert_ne!(std::fs::metadata(&new).unwrap().ino(), std::fs::metadata(&victim).unwrap().ino());
    rig.world.releases().reverify(&ReleaseId::parse(&info.id).unwrap()).unwrap();
    // The updater does not repair (or touch) the old release; it is still damaged.
    assert!(rig.world.releases().reverify(&ReleaseId::parse(&first.id).unwrap()).is_err());
    assert!(rig.world.staging_leftovers().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_symlink_in_an_installed_release_is_never_followed_or_linked() {
    let rig = Rig::new(Kind::Http).await;
    let first = install_first(&rig, true).await;
    rig.world.publish(&second_release());

    // The installed asset becomes a link to a file elsewhere that has exactly the right bytes.
    let outside = rig.world.tmp.path().join("outside.bin");
    std::fs::write(&outside, filler("big", 300_000)).unwrap();
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o600)).unwrap();
    let victim = path_in(&rig, &first, BIG);
    let dir = victim.parent().unwrap().to_path_buf();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::remove_file(&victim).unwrap();
    std::os::unix::fs::symlink(&outside, &victim).unwrap();

    let mut running = rig.world.http_updater(rig.server.as_ref().unwrap());
    running.installed = World::installed("0.3.0");
    let next = found(&running).await;
    let before = rig.artifact_requests();
    let info = running.stage(&next, &nop()).await.unwrap();

    let fetched: Vec<String> = rig.server.as_ref().unwrap().artifact_hits()[before..].iter().map(|h| h.path.clone()).collect();
    assert!(fetched.iter().any(|p| p.ends_with(BIG)), "a link is not a source: {fetched:?}");
    let new = path_in(&rig, &info, BIG);
    assert!(!std::fs::symlink_metadata(&new).unwrap().file_type().is_symlink());
    assert_ne!(std::fs::metadata(&new).unwrap().ino(), std::fs::metadata(&outside).unwrap().ino());
    // The file the link pointed at was not touched by the commit's chmod.
    assert_eq!(std::fs::metadata(&outside).unwrap().permissions().mode() & 0o777, 0o600);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_installed_file_with_another_mode_is_copied_so_the_commit_cannot_change_it() {
    let rig = Rig::new(Kind::Http).await;
    let first = install_first(&rig, true).await;
    rig.world.publish(&second_release());
    // The installed small asset was made writable by its owner; its bytes are still right.
    let installed = path_in(&rig, &first, ALPHA);
    std::fs::set_permissions(&installed, std::fs::Permissions::from_mode(0o600)).unwrap();

    let mut running = rig.world.http_updater(rig.server.as_ref().unwrap());
    running.installed = World::installed("0.3.0");
    let next = found(&running).await;
    let before = rig.artifact_requests();
    let info = running.stage(&next, &nop()).await.unwrap();

    // Still not downloaded (the bytes are right) but copied, not linked.
    assert_eq!(rig.artifact_requests() - before, 5);
    let new = path_in(&rig, &info, ALPHA);
    assert_ne!(std::fs::metadata(&new).unwrap().ino(), std::fs::metadata(&installed).unwrap().ino());
    assert_eq!(std::fs::metadata(&new).unwrap().permissions().mode() & 0o777, 0o444);
    assert_eq!(std::fs::metadata(&installed).unwrap().permissions().mode() & 0o777, 0o600, "the installed file keeps its mode");
    assert_eq!(std::fs::read(&new).unwrap(), b"alpha");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_stage_leaves_the_installed_release_exactly_as_it_was() {
    let rig = Rig::new(Kind::Http).await;
    let first = install_first(&rig, true).await;
    rig.world.publish(&second_release());
    let mut running = rig.world.http_updater(rig.server.as_ref().unwrap());
    running.installed = World::installed("0.3.0");
    let next = found(&running).await;
    // The new binary arrives damaged, after the reused artifacts were already linked into staging.
    rig.flip(&feed_artifact("0.4.0", "bin/subzero"));
    assert!(running.stage(&next, &nop()).await.is_err());

    assert!(rig.world.staging_leftovers().is_empty());
    assert_eq!(rig.world.installed_ids(), vec![first.id.clone()]);
    let releases = rig.world.releases();
    releases.reverify(&ReleaseId::parse(&first.id).unwrap()).unwrap();
    // Shared inodes lost a link but are intact and still read-only.
    let mlc = std::fs::metadata(path_in(&rig, &first, "bin/mlc")).unwrap();
    assert_eq!(mlc.nlink(), 1);
    assert_eq!(mlc.permissions().mode() & 0o777, 0o555);
}

#[cfg(target_os = "macos")]
fn quarantine(path: &std::path::Path) -> Option<usize> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: valid NUL-terminated strings; a null buffer of size 0 only asks for the attribute's size.
    let n = unsafe { libc::getxattr(c.as_ptr(), c"com.apple.quarantine".as_ptr(), std::ptr::null_mut(), 0, 0, libc::XATTR_NOFOLLOW) };
    usize::try_from(n).ok()
}

/// A file that carries `com.apple.quarantine` cannot be shared with a new release (the commit would have to
/// strip the attribute from a read-only file that an installed release uses): it is copied, and only the copy
/// is cleaned.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quarantined_installed_file_is_copied_and_the_installed_one_keeps_its_attribute() {
    use std::os::unix::ffi::OsStrExt;
    let rig = Rig::new(Kind::Http).await;
    let first = install_first(&rig, true).await;
    rig.world.publish(&second_release());
    let installed = path_in(&rig, &first, ALPHA);
    std::fs::set_permissions(&installed, std::fs::Permissions::from_mode(0o644)).unwrap();
    let c = std::ffi::CString::new(installed.as_os_str().as_bytes()).unwrap();
    let value = b"0083;00000000;Safari;";
    // SAFETY: valid NUL-terminated strings and a buffer of the stated length.
    let rc = unsafe { libc::setxattr(c.as_ptr(), c"com.apple.quarantine".as_ptr(), value.as_ptr().cast(), value.len(), 0, libc::XATTR_NOFOLLOW) };
    assert_eq!(rc, 0, "{}", std::io::Error::last_os_error());
    std::fs::set_permissions(&installed, std::fs::Permissions::from_mode(0o444)).unwrap();

    let mut running = rig.world.http_updater(rig.server.as_ref().unwrap());
    running.installed = World::installed("0.3.0");
    let next = found(&running).await;
    let info = running.stage(&next, &nop()).await.unwrap();

    let new = path_in(&rig, &info, ALPHA);
    assert_ne!(std::fs::metadata(&new).unwrap().ino(), std::fs::metadata(&installed).unwrap().ino(), "copied, not linked");
    assert_eq!(quarantine(&new), None, "the staged copy is clean");
    assert!(quarantine(&installed).is_some(), "the installed release was not modified");
    rig.world.releases().reverify(&ReleaseId::parse(&info.id).unwrap()).unwrap();
}
