//! The UI policy when a rollback ends in DEV MODE (docs/specs/updates.md §4.2: the `target/release` workflow
//! must keep working).
//!
//! Dev mode = no `releases/current` (the `target/release` workflow). A first activation that fails rolls
//! `current` away again (`remove_current_link`) and tells the UI supervisor `set_release(None)`. From then on
//! the UI supervisor must behave exactly as it does in dev mode: the binary next to `subzero` (here `shipped`)
//! is the UI, and a rebuilt one is picked up. These tests build a fake "UI" program per release.
//!
//! `UiBuilds::current_binary` is what `UiSupervisor::spawn` calls (with `self.shipped` when no release is
//! active), so this is the binary the user would be running after the rollback.

use mlc_protocol::build::{BLOB_END, BLOB_START};
use mlc_subzero::ui::*;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PROGRAM_MAGIC: [u8; 4] = if cfg!(target_os = "macos") { [0xcf, 0xfa, 0xed, 0xfe] } else { *b"\x7fELF" };

fn fake_ui(path: &Path, tag: &str, version: &str) {
    let mut bytes = PROGRAM_MAGIC.to_vec();
    bytes.extend_from_slice(format!("\0fake ui {tag}\0").as_bytes());
    let json = serde_json::json!({
        "product": "malachite", "component": "malachite-ui", "version": version, "commit": "0123456789ab",
        "channel": "dev", "api": 1, "min_peer_api": 1,
    });
    bytes.extend_from_slice(format!("{BLOB_START}{json}{BLOB_END}").as_bytes());
    bytes.extend_from_slice(&[0u8; 64]);
    std::fs::write(path, bytes).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// The tag a fake UI was built with ("dev-build-1", "release-ui", ...).
fn tag(path: &Path) -> String {
    let bytes = std::fs::read(path).unwrap();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let start = text.find("fake ui ").map(|i| i + "fake ui ".len()).unwrap_or(0);
    text[start..].split('\0').next().unwrap_or("").to_string()
}

fn set_mtime(path: &Path, when: SystemTime) {
    let d = when.duration_since(UNIX_EPOCH).unwrap();
    let tv = libc::timeval { tv_sec: d.as_secs() as libc::time_t, tv_usec: d.subsec_micros() as libc::suseconds_t };
    let c = CString::new(path.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::utimes(c.as_ptr(), [tv, tv].as_ptr()) }, 0);
}

struct Rig {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    /// `target/release/malachite-ui` (what dev mode runs).
    shipped: PathBuf,
}

impl Rig {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let shipped = root.join("target-release-malachite-ui");
        fake_ui(&shipped, "dev-build-1", "0.1.0");
        Rig { _tmp: tmp, root, shipped }
    }
    fn supervisor(&self) -> UiSupervisor {
        UiSupervisor::new(UiBuilds::new(self.root.join("ui/builds")), Some(self.shipped.clone()), format!("rv-{}", ulid::Ulid::new()))
    }
    /// A release whose own `malachite-ui` is another build than the dev one.
    fn release(&self, version: &str, tag: &str) -> ReleaseFacts {
        let id = format!("{version}+aaaaaaaaaaaa");
        let bin_dir = self.root.join("releases").join(&id).join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        fake_ui(&bin_dir.join(UI_BINARY), tag, version);
        ReleaseFacts { id, version: version.into(), api: 1, min_peer_api: 1, bin_dir }
    }
}

/// A first activation (dev mode -> release) fails after the UI step and rolls back to dev mode. The UI that
/// runs afterwards must be the dev one again, not the failed release's.
#[test]
fn leaving_release_mode_goes_back_to_the_dev_ui() {
    let rig = Rig::new();
    let mut sup = rig.supervisor();

    // Dev mode: the first launch imports `target/release/malachite-ui`.
    let (dev_id, dev_path) = sup.builds().current_binary(Some(&rig.shipped)).unwrap();
    assert_eq!(tag(&dev_path), "dev-build-1");

    // The first activation reaches its UI step: the release's UI becomes current.
    let facts = rig.release("0.2.0", "release-ui");
    sup.set_release(Some(facts.clone())).unwrap();
    let during = sup.builds().current_id().unwrap();
    assert_ne!(during, dev_id, "the release's UI replaced the dev UI while the release was active");

    // The release fails in probation: `rollback_flow` removes `current` and calls `apply_release_to_ui(None)`,
    // which is `set_release(None)` followed by a UI restart, which spawns `current_binary(self.shipped)`.
    sup.set_release(None).unwrap();
    let (_after_id, after_path) = sup.builds().current_binary(Some(&rig.shipped)).unwrap();

    assert_eq!(
        tag(&after_path),
        "dev-build-1",
        "back in dev mode the UI is still the build imported from the rolled-back release ({})",
        after_path.display()
    );
}

/// The same state, one step later: the developer rebuilds `target/release/malachite-ui` (the workflow that
/// must keep working). A release import has no `shipped_mtime_ms`, so the dev-mode refresh never fires.
#[test]
fn a_rebuilt_dev_ui_is_picked_up_after_leaving_release_mode() {
    let rig = Rig::new();
    let mut sup = rig.supervisor();
    let _ = sup.builds().current_binary(Some(&rig.shipped)).unwrap();
    // The release ships the very same UI bytes as the dev build (an `install-local` of the same target dir),
    // so the policy adopts the dev import for the release instead of importing a copy.
    let facts = rig.release("0.2.0", "dev-build-1");
    std::fs::copy(&rig.shipped, facts.bin_dir.join(UI_BINARY)).unwrap();
    sup.set_release(Some(facts)).unwrap();
    sup.set_release(None).unwrap();

    // `cargo build --release`: new bytes, newer mtime.
    fake_ui(&rig.shipped, "dev-build-2", "0.1.0");
    set_mtime(&rig.shipped, SystemTime::now() + Duration::from_secs(30));

    let (_id, path) = sup.builds().current_binary(Some(&rig.shipped)).unwrap();
    assert_eq!(tag(&path), "dev-build-2", "dev mode no longer refreshes the UI from target/release after a release was active");
}
