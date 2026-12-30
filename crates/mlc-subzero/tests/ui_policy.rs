//! The UI build policy against an active release (docs/specs/updates.md §10.2).
//!
//! Every test works in its own temp dir. The "binaries" are tiny fake programs (the first four bytes, padding,
//! and optionally an embedded identity blob in the exact format of `mlc_protocol::build::BLOB_START` /
//! `BLOB_END`). Nothing here executes them: `set_release` never spawns, which is the point (a staged build is
//! judged from its bytes).

use mlc_protocol::build::{BLOB_END, BLOB_START, BuildInfo, read_embedded};
use mlc_protocol::subzero::*;
use mlc_subzero::ui::*;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

/// The first four bytes of a program of this system: `MH_MAGIC_64`, little-endian, or ELF.
const PROGRAM_MAGIC: [u8; 4] = if cfg!(target_os = "macos") { [0xcf, 0xfa, 0xed, 0xfe] } else { *b"\x7fELF" };

fn identity(version: &str, api: u32, min_peer_api: u32) -> BuildInfo {
    BuildInfo {
        product: "malachite".into(),
        component: "malachite-ui".into(),
        version: version.into(),
        commit: "0123456789ab".into(),
        channel: "dev".into(),
        api,
        min_peer_api,
        ..Default::default()
    }
}

/// A fake UI binary. `tag` makes two binaries differ; `info` embeds an identity (JSON between the markers,
/// like `embed_build_info!` does: product, component, version, commit, channel, api, min_peer_api).
fn fake_binary(path: &Path, tag: &str, info: Option<&BuildInfo>) {
    let mut bytes = PROGRAM_MAGIC.to_vec();
    bytes.extend_from_slice(format!("\0fake ui {tag}\0").as_bytes());
    if let Some(i) = info {
        let json = serde_json::json!({
            "product": i.product, "component": i.component, "version": i.version, "commit": i.commit,
            "channel": i.channel, "api": i.api, "min_peer_api": i.min_peer_api,
        });
        bytes.extend_from_slice(BLOB_START.as_bytes());
        bytes.extend_from_slice(json.to_string().as_bytes());
        bytes.extend_from_slice(BLOB_END.as_bytes());
    }
    bytes.extend_from_slice(&[0u8; 64]);
    std::fs::write(path, bytes).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

struct Env {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Env {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        Env { _tmp: tmp, root }
    }

    fn builds_dir(&self) -> PathBuf { self.root.join("ui").join("builds") }

    fn supervisor(&self) -> UiSupervisor {
        UiSupervisor::new(UiBuilds::new(self.builds_dir()), None, format!("uipolicy-{}", ulid::Ulid::new()))
    }

    /// A release whose shipped UI is a fake binary tagged `tag` (embedding an identity unless `info` is None).
    fn release(&self, version: &str, api: u32, min_peer_api: u32, tag: &str) -> ReleaseFacts {
        let id = format!("{version}+aaaaaaaaaaaa");
        let bin_dir = self.root.join("releases").join(&id).join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        fake_binary(&bin_dir.join(UI_BINARY), tag, Some(&identity(version, api, min_peer_api)));
        ReleaseFacts { id, version: version.into(), api, min_peer_api, bin_dir }
    }

    /// A custom UI binary outside the builds dir, ready to be staged.
    fn custom(&self, name: &str, info: Option<&BuildInfo>) -> PathBuf {
        let p = self.root.join(name);
        fake_binary(&p, name, info);
        p
    }
}

fn build(sup: &UiSupervisor, id: &str) -> UiBuild { sup.builds().get(id).unwrap() }

fn current(sup: &UiSupervisor) -> UiBuild {
    let id = sup.builds().current_id().expect("a current build");
    build(sup, &id)
}

fn changed_ids(events: &[SzEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            SzEvent::UiBuildChanged(b) => Some(b.id.clone()),
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------------------

#[test]
fn fake_binaries_carry_a_readable_identity() {
    let env = Env::new();
    let p = env.custom("x", Some(&identity("1.2.3", 4, 2)));
    let got = read_embedded(&p).expect("embedded identity");
    assert_eq!((got.version.as_str(), got.api, got.min_peer_api), ("1.2.3", 4, 2));
    assert!(read_embedded(&env.custom("y", None)).is_none());
}

#[test]
fn a_shipped_import_follows_the_release() {
    let env = Env::new();
    let mut sup = env.supervisor();
    let r1 = env.release("0.1.0", 1, 1, "one");

    // No build yet: the release's UI is imported and becomes current.
    let d = sup.set_release(Some(r1.clone())).unwrap();
    assert!(d.started.is_none(), "set_release never starts the UI");
    let first = current(&sup);
    assert_eq!(first.origin, UiOrigin::Shipped);
    assert_eq!(first.release.as_deref(), Some("0.1.0+aaaaaaaaaaaa"));
    assert_eq!(first.status, UiBuildStatus::Good);
    assert_eq!(first.built_against.as_ref().map(|b| b.version.as_str()), Some("0.1.0"));
    assert!(first.behind_release.is_none());
    assert_eq!(changed_ids(&d.events), vec![first.id.clone()]);
    assert!(!d.events.iter().any(|e| matches!(e, SzEvent::UiFellBack { .. })));

    // Same release again: nothing to do, nothing to say.
    let d = sup.set_release(Some(r1)).unwrap();
    assert!(d.events.is_empty(), "{:?}", d.events);
    assert_eq!(sup.builds().list().unwrap().len(), 1);

    // A new release with a different UI binary: imported, made current, the old one is previous.
    let r2 = env.release("0.2.0", 1, 1, "two");
    let d = sup.set_release(Some(r2.clone())).unwrap();
    let second = current(&sup);
    assert_ne!(second.id, first.id);
    assert_eq!(second.release.as_deref(), Some("0.2.0+aaaaaaaaaaaa"));
    assert!(build(&sup, &first.id).previous);
    assert_eq!(changed_ids(&d.events), vec![second.id.clone(), first.id.clone()]);

    // A release whose UI bytes did not change keeps the import and only adopts the new release tag.
    let r3 = ReleaseFacts {
        id: "0.2.1+bbbbbbbbbbbb".into(),
        version: "0.2.1".into(),
        bin_dir: r2.bin_dir.clone(),
        ..r2
    };
    sup.set_release(Some(r3)).unwrap();
    let third = current(&sup);
    assert_eq!(third.id, second.id, "an identical UI is not re-imported");
    assert_eq!(third.release.as_deref(), Some("0.2.1+bbbbbbbbbbbb"));
    assert_eq!(sup.builds().list().unwrap().len(), 2);
}

#[test]
fn a_release_without_a_ui_binary_is_an_error_and_changes_nothing() {
    let env = Env::new();
    let mut sup = env.supervisor();
    let r1 = env.release("0.1.0", 1, 1, "one");
    sup.set_release(Some(r1)).unwrap();
    let before = current(&sup);
    let empty = env.root.join("empty-bin");
    std::fs::create_dir_all(&empty).unwrap();
    let r2 = ReleaseFacts {
        id: "0.2.0+cccccccccccc".into(),
        version: "0.2.0".into(),
        api: 1,
        min_peer_api: 1,
        bin_dir: empty,
    };
    assert!(sup.set_release(Some(r2)).is_err());
    assert_eq!(current(&sup).id, before.id);
}

#[test]
fn a_compatible_custom_build_is_kept_and_flagged_behind() {
    let env = Env::new();
    let mut sup = env.supervisor();
    let r1 = env.release("0.1.0", 1, 1, "one");
    sup.set_release(Some(r1)).unwrap();
    let shipped = current(&sup);

    let b = sup.builds().stage(&env.custom("mine", Some(&identity("0.1.0", 1, 1))), Some("agent: dark theme".into())).unwrap();
    assert_eq!(b.origin, UiOrigin::Staged);
    assert_eq!(b.built_against.as_ref().map(|i| i.version.as_str()), Some("0.1.0"));
    assert!(b.release.is_none());
    sup.builds().apply(&b.id).unwrap();

    // Same release: kept, not behind.
    assert!(sup.set_release(Some(env.release("0.1.0", 1, 1, "one"))).unwrap().events.is_empty());
    assert!(current(&sup).behind_release.is_none());

    // A newer, compatible release: kept, behind, nothing replaced, announced once.
    let r2 = env.release("0.3.0", 1, 1, "three");
    let d = sup.set_release(Some(r2.clone())).unwrap();
    let cur = current(&sup);
    assert_eq!(cur.id, b.id, "the custom build is not replaced");
    assert_eq!(cur.behind_release.as_deref(), Some("0.3.0"));
    assert_eq!(cur.status, UiBuildStatus::Candidate);
    assert_eq!(changed_ids(&d.events), vec![b.id.clone()]);
    assert!(!d.events.iter().any(|e| matches!(e, SzEvent::UiFellBack { .. })));
    assert_eq!(build(&sup, &shipped.id).origin, UiOrigin::Shipped);
    // ... and the flag is visible through list() too.
    let listed = sup.builds().list().unwrap();
    assert_eq!(listed.iter().find(|x| x.id == b.id).unwrap().behind_release.as_deref(), Some("0.3.0"));
    assert!(listed.iter().filter(|x| x.id != b.id).all(|x| x.behind_release.is_none()));
    // Repeating is silent.
    assert!(sup.set_release(Some(r2)).unwrap().events.is_empty());
}

#[test]
fn behind_tolerates_prereleases_and_unparseable_versions() {
    let env = Env::new();
    let mut sup = env.supervisor();
    sup.set_release(Some(env.release("1.0.0", 1, 1, "one"))).unwrap();
    // 1.0.0-rc.1 < 1.0.0: behind.
    let b = sup.builds().stage(&env.custom("rc", Some(&identity("1.0.0-rc.1", 1, 1))), None).unwrap();
    sup.builds().apply(&b.id).unwrap();
    sup.set_release(Some(env.release("1.0.0", 1, 1, "one"))).unwrap();
    assert_eq!(build(&sup, &b.id).behind_release.as_deref(), Some("1.0.0"));
    // A build whose version is not semver is never "behind", and never an error.
    let w = sup.builds().stage(&env.custom("weird", Some(&identity("not-a-version", 1, 1))), None).unwrap();
    sup.builds().apply(&w.id).unwrap();
    let d = sup.set_release(Some(env.release("1.0.0", 1, 1, "one"))).unwrap();
    assert!(!d.events.iter().any(|e| matches!(e, SzEvent::UiFellBack { .. })));
    assert_eq!(current(&sup).id, w.id);
    assert!(build(&sup, &w.id).behind_release.is_none());
    // A build newer than the release is not behind either.
    let n = sup.builds().stage(&env.custom("new", Some(&identity("9.0.0", 1, 1))), None).unwrap();
    assert!(build(&sup, &n.id).behind_release.is_none());
}

#[test]
fn an_incompatible_custom_build_falls_back() {
    let env = Env::new();
    let mut sup = env.supervisor();
    sup.set_release(Some(env.release("0.1.0", 1, 1, "one"))).unwrap();
    let old_shipped = current(&sup);
    let b = sup.builds().stage(&env.custom("mine", Some(&identity("0.1.0", 1, 1))), Some("mine".into())).unwrap();
    sup.builds().apply(&b.id).unwrap();

    // The release now needs peers with api >= 2 and the custom UI is api 1.
    let r2 = env.release("0.4.0", 2, 2, "four");
    let d = sup.set_release(Some(r2)).unwrap();
    let cur = current(&sup);
    assert_eq!(cur.origin, UiOrigin::Shipped);
    assert_eq!(cur.release.as_deref(), Some("0.4.0+aaaaaaaaaaaa"));
    assert_ne!(cur.id, old_shipped.id);

    let custom = build(&sup, &b.id);
    assert_eq!(custom.status, UiBuildStatus::Stale);
    assert!(custom.previous && !custom.current, "the custom build is kept as previous");
    assert!(custom.path.is_file(), "never deleted for being stale");

    assert_eq!(d.events.len(), 3, "{:?}", d.events);
    match &d.events[0] {
        SzEvent::UiFellBack { from, to, reason } => {
            assert_eq!((from, to), (&b.id, &cur.id));
            assert!(reason.contains(&b.id) && reason.contains("0.4.0+aaaaaaaaaaaa"), "{reason}");
            assert!(reason.contains("older than release"), "{reason}");
        }
        other => panic!("expected UiFellBack first, got {other:?}"),
    }
    assert_eq!(d.events[1], SzEvent::UiBuildChanged(custom));
    assert_eq!(d.events[2], SzEvent::UiBuildChanged(cur.clone()));
    assert!(d.started.is_none(), "the caller restarts the UI");

    // The mirror image: the custom build is the one that insists on a newer peer.
    let env2 = Env::new();
    let mut sup2 = env2.supervisor();
    sup2.set_release(Some(env2.release("0.1.0", 1, 1, "one"))).unwrap();
    let c = sup2.builds().stage(&env2.custom("picky", Some(&identity("0.1.0", 5, 3))), None).unwrap();
    sup2.builds().apply(&c.id).unwrap();
    let d = sup2.set_release(Some(env2.release("0.2.0", 2, 1, "two"))).unwrap();
    match &d.events[0] {
        SzEvent::UiFellBack { reason, .. } => assert!(reason.contains("older than custom UI build"), "{reason}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(build(&sup2, &c.id).status, UiBuildStatus::Stale);
}

#[test]
fn the_compatibility_window_is_inclusive() {
    let env = Env::new();
    let mut sup = env.supervisor();
    sup.set_release(Some(env.release("0.1.0", 2, 2, "one"))).unwrap();
    // built.api == R.min_peer_api and R.api == built.min_peer_api: exactly on the edge, compatible.
    let b = sup.builds().stage(&env.custom("edge", Some(&identity("0.1.0", 2, 2))), None).unwrap();
    sup.builds().apply(&b.id).unwrap();
    let d = sup.set_release(Some(env.release("0.2.0", 2, 2, "two"))).unwrap();
    assert!(!d.events.iter().any(|e| matches!(e, SzEvent::UiFellBack { .. })));
    assert_eq!(current(&sup).id, b.id);
}

#[test]
fn a_build_without_identity_is_unverified() {
    let env = Env::new();
    let mut sup = env.supervisor();
    let r1 = env.release("0.1.0", 1, 1, "one");
    sup.set_release(Some(r1.clone())).unwrap();
    let b = sup.builds().stage(&env.custom("anon", None), Some("agent: tweak".into())).unwrap();
    assert!(b.built_against.is_none());
    sup.builds().apply(&b.id).unwrap();

    // Release unchanged since it was staged: compatible, flagged in the note (once).
    let d = sup.set_release(Some(r1.clone())).unwrap();
    assert_eq!(current(&sup).id, b.id);
    let note = current(&sup).note.unwrap();
    assert!(note.starts_with("agent: tweak") && note.contains("unverified"), "{note}");
    assert_eq!(changed_ids(&d.events), vec![b.id.clone()], "the flag is announced");
    assert!(sup.set_release(Some(r1)).unwrap().events.is_empty());
    assert_eq!(current(&sup).note.unwrap().matches("unverified").count(), 1);

    // The release changed since it was staged and we know nothing about the build: incompatible.
    let d = sup.set_release(Some(env.release("0.2.0", 1, 1, "two"))).unwrap();
    match &d.events[0] {
        SzEvent::UiFellBack { from, reason, .. } => {
            assert_eq!(from, &b.id);
            assert!(reason.contains("no build identity"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(build(&sup, &b.id).status, UiBuildStatus::Stale);
    assert_eq!(current(&sup).origin, UiOrigin::Shipped);
}

#[test]
fn a_build_staged_before_any_release_was_known_and_without_identity_falls_back() {
    let env = Env::new();
    let mut sup = env.supervisor();
    // Dev mode: no release, so nothing records what it was staged under.
    sup.set_release(None).unwrap();
    let b = sup.builds().stage(&env.custom("old", None), None).unwrap();
    sup.builds().apply(&b.id).unwrap();
    let d = sup.set_release(Some(env.release("0.1.0", 1, 1, "one"))).unwrap();
    assert!(d.events.iter().any(|e| matches!(e, SzEvent::UiFellBack { from, .. } if *from == b.id)), "{:?}", d.events);
}

#[test]
fn an_unreadable_custom_build_falls_back() {
    let env = Env::new();
    let mut sup = env.supervisor();
    sup.set_release(Some(env.release("0.1.0", 1, 1, "one"))).unwrap();
    let b = sup.builds().stage(&env.custom("mine", Some(&identity("0.1.0", 1, 1))), None).unwrap();
    sup.builds().apply(&b.id).unwrap();
    std::fs::remove_file(&b.path).unwrap();
    let d = sup.set_release(Some(env.release("0.1.0", 1, 1, "one"))).unwrap();
    assert!(d.events.iter().any(|e| matches!(e, SzEvent::UiFellBack { from, .. } if *from == b.id)), "{:?}", d.events);
    assert_eq!(current(&sup).origin, UiOrigin::Shipped);
}

#[test]
fn a_fall_back_without_a_shipped_ui_changes_nothing() {
    let env = Env::new();
    let mut sup = env.supervisor();
    sup.set_release(Some(env.release("0.1.0", 1, 1, "one"))).unwrap();
    let b = sup.builds().stage(&env.custom("mine", Some(&identity("0.1.0", 1, 1))), None).unwrap();
    sup.builds().apply(&b.id).unwrap();
    let empty = env.root.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let r = ReleaseFacts { id: "0.2.0+dddddddddddd".into(), version: "0.2.0".into(), api: 9, min_peer_api: 9, bin_dir: empty };
    assert!(sup.set_release(Some(r)).is_err());
    let cur = current(&sup);
    assert_eq!(cur.id, b.id, "the custom build stays current");
    assert_eq!(cur.status, UiBuildStatus::Candidate);
}

#[test]
fn a_fall_back_is_idempotent() {
    let env = Env::new();
    let mut sup = env.supervisor();
    sup.set_release(Some(env.release("0.1.0", 1, 1, "one"))).unwrap();
    let b = sup.builds().stage(&env.custom("mine", Some(&identity("0.1.0", 1, 1))), None).unwrap();
    sup.builds().apply(&b.id).unwrap();
    let r2 = env.release("0.4.0", 2, 2, "four");
    let first = sup.set_release(Some(r2.clone())).unwrap();
    assert_eq!(first.events.iter().filter(|e| matches!(e, SzEvent::UiFellBack { .. })).count(), 1);
    let cur = current(&sup);
    let builds = sup.builds().list().unwrap().len();

    for _ in 0..3 {
        let again = sup.set_release(Some(r2.clone())).unwrap();
        assert!(again.events.is_empty(), "{:?}", again.events);
    }
    assert_eq!(current(&sup).id, cur.id);
    assert_eq!(sup.builds().list().unwrap().len(), builds, "no duplicate import");
    assert_eq!(sup.builds().previous_id().as_deref(), Some(b.id.as_str()));

    // A new supervisor over the same directory (a sub-zero restart) reaches the same state without events.
    let mut fresh = env.supervisor();
    let d = fresh.set_release(Some(r2)).unwrap();
    assert!(d.events.is_empty(), "{:?}", d.events);
    assert_eq!(current(&fresh).id, cur.id);
}

#[test]
fn a_stale_build_can_be_applied_and_rolled_back_to() {
    let env = Env::new();
    let mut sup = env.supervisor();
    sup.set_release(Some(env.release("0.1.0", 1, 1, "one"))).unwrap();
    let b = sup.builds().stage(&env.custom("mine", Some(&identity("0.1.0", 1, 1))), None).unwrap();
    sup.builds().apply(&b.id).unwrap();
    let r2 = env.release("0.4.0", 2, 2, "four");
    sup.set_release(Some(r2.clone())).unwrap();
    let shipped = current(&sup);
    assert_eq!(build(&sup, &b.id).status, UiBuildStatus::Stale);

    // Rollback goes to the stale custom build (a person asked for it) ...
    let (from, to) = sup.builds().rollback().unwrap();
    assert_eq!((from, to), (shipped.id.clone(), b.id.clone()));
    assert_eq!(current(&sup).id, b.id);
    assert_eq!(current(&sup).status, UiBuildStatus::Stale, "applying does not launder the status");
    // ... and the policy leaves a person's choice alone while the release stays the same.
    assert!(sup.set_release(Some(r2.clone())).unwrap().events.is_empty());
    assert_eq!(current(&sup).id, b.id);
    let mut fresh = env.supervisor();
    let d = fresh.set_release(Some(r2)).unwrap();
    // A restarted sub-zero re-announces the kept build, but does not fall back again.
    assert!(!d.events.iter().any(|e| matches!(e, SzEvent::UiFellBack { .. })), "{:?}", d.events);
    assert_eq!(current(&fresh).id, b.id);

    // Going back to the default and applying the stale build by id works the same way.
    sup.builds().apply(&shipped.id).unwrap();
    assert_eq!(current(&sup).id, shipped.id);
    let applied = sup.builds().apply(&b.id).unwrap();
    assert!(applied.current && applied.status == UiBuildStatus::Stale);

    // A *different* incompatible release revisits the choice.
    let d = sup.set_release(Some(env.release("0.5.0", 2, 2, "five"))).unwrap();
    assert!(d.events.iter().any(|e| matches!(e, SzEvent::UiFellBack { from, .. } if *from == b.id)), "{:?}", d.events);
    assert_eq!(current(&sup).origin, UiOrigin::Shipped);
}

#[test]
fn a_bad_custom_build_stays_bad_when_it_falls_back() {
    let env = Env::new();
    let mut sup = env.supervisor();
    sup.set_release(Some(env.release("0.1.0", 1, 1, "one"))).unwrap();
    let b = sup.builds().stage(&env.custom("mine", Some(&identity("0.1.0", 1, 1))), None).unwrap();
    sup.builds().apply(&b.id).unwrap();
    sup.builds().mark(&b.id, UiBuildStatus::Bad).unwrap();
    sup.set_release(Some(env.release("0.4.0", 2, 2, "four"))).unwrap();
    assert_eq!(build(&sup, &b.id).status, UiBuildStatus::Bad);
}

#[test]
fn prune_keeps_a_stale_current_or_previous_build() {
    let env = Env::new();
    let mut sup = env.supervisor();
    sup.set_release(Some(env.release("0.1.0", 1, 1, "one"))).unwrap();
    let b = sup.builds().stage(&env.custom("mine", Some(&identity("0.1.0", 1, 1))), None).unwrap();
    sup.builds().apply(&b.id).unwrap();
    sup.set_release(Some(env.release("0.4.0", 2, 2, "four"))).unwrap();
    assert!(build(&sup, &b.id).previous);

    // Many newer builds push the stale one out of the "newest five".
    for i in 0..8 {
        sup.builds().stage(&env.custom(&format!("filler{i}"), None), None).unwrap();
    }
    sup.builds().prune().unwrap();
    assert!(sup.builds().get(&b.id).is_ok(), "a stale previous build survives prune");
    assert_eq!(sup.builds().list().unwrap().len(), 5 + 2, "newest five plus current and previous");

    // Stale and current: also kept.
    sup.builds().rollback().unwrap();
    assert!(build(&sup, &b.id).current);
    for i in 0..8 {
        sup.builds().stage(&env.custom(&format!("more{i}"), None), None).unwrap();
    }
    sup.builds().prune().unwrap();
    assert!(sup.builds().get(&b.id).is_ok());
    assert_eq!(build(&sup, &b.id).status, UiBuildStatus::Stale);
}

#[test]
fn dev_mode_keeps_the_mtime_policy_and_does_not_touch_builds() {
    let env = Env::new();
    let mut sup = env.supervisor();
    assert!(sup.set_release(None).unwrap().events.is_empty());
    let shipped = env.custom("shipped-ui", None);
    let (id1, _) = sup.builds().current_binary(Some(&shipped)).unwrap();
    assert_eq!(build(&sup, &id1).origin, UiOrigin::Shipped, "a dev-mode import is a shipped one");
    assert!(build(&sup, &id1).release.is_none());
    // A custom build in dev mode is never replaced by a changed shipped binary.
    let b = sup.builds().stage(&env.custom("mine", None), None).unwrap();
    sup.builds().apply(&b.id).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    fake_binary(&shipped, "shipped-ui-2", None);
    let (id2, _) = sup.builds().current_binary(Some(&shipped)).unwrap();
    assert_eq!(id2, b.id);
}

#[test]
fn a_dev_mode_import_moves_to_the_release_ui() {
    let env = Env::new();
    let mut sup = env.supervisor();
    let shipped = env.custom("shipped-ui", None);
    let (id1, _) = sup.builds().current_binary(Some(&shipped)).unwrap();
    let r = env.release("0.1.0", 1, 1, "release-bytes");
    sup.set_release(Some(r)).unwrap();
    let cur = current(&sup);
    assert_ne!(cur.id, id1);
    assert_eq!(cur.release.as_deref(), Some("0.1.0+aaaaaaaaaaaa"));
    assert!(build(&sup, &id1).previous);
}

#[test]
fn meta_json_from_before_the_policy_still_reads() {
    let env = Env::new();
    let dir = env.builds_dir();
    std::fs::create_dir_all(&dir).unwrap();

    // The exact shape older sub-zero versions wrote (no origin, release, built_against, ...).
    let old = |id: &str, extra: &str, bin: Option<&BuildInfo>| {
        let d = dir.join(id);
        std::fs::create_dir_all(&d).unwrap();
        fake_binary(&d.join(UI_BINARY), id, bin);
        let json = format!(
            r#"{{"id":"{id}","created_ms":1700000000000,"status":"good","note":"old note"{extra}}}"#
        );
        std::fs::write(d.join("meta.json"), json).unwrap();
    };
    let shipped_id = "01J00000000000000000000001";
    let staged_id = "01J00000000000000000000002";
    old(shipped_id, r#","shipped_mtime_ms":1699999999000"#, None);
    old(staged_id, "", Some(&identity("0.0.9", 1, 1)));
    symlink(staged_id, dir.join("current")).unwrap();
    symlink(shipped_id, dir.join("previous")).unwrap();

    let sup = env.supervisor();
    let list = sup.builds().list().unwrap();
    assert_eq!(list.len(), 2);
    let s = list.iter().find(|b| b.id == shipped_id).unwrap();
    assert_eq!((s.origin, s.release.as_deref(), s.built_against.is_none()), (UiOrigin::Shipped, None, true));
    assert!(s.previous && s.status == UiBuildStatus::Good && s.note.as_deref() == Some("old note"));
    let c = list.iter().find(|b| b.id == staged_id).unwrap();
    assert_eq!(c.origin, UiOrigin::Staged, "no shipped mtime: it was staged");
    assert!(c.current && c.behind_release.is_none());

    // The old staged build is judged like any other: identity is read from the file, kept when compatible.
    let mut sup = sup;
    let d = sup.set_release(Some(env.release("0.2.0", 1, 1, "two"))).unwrap();
    assert!(!d.events.iter().any(|e| matches!(e, SzEvent::UiFellBack { .. })), "{:?}", d.events);
    let c = current(&sup);
    assert_eq!(c.id, staged_id);
    assert_eq!(c.built_against.as_ref().map(|b| b.version.as_str()), Some("0.0.9"));
    assert_eq!(c.behind_release.as_deref(), Some("0.2.0"));

    // The rewritten meta.json still reads back with the old reader's fields intact.
    let raw: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join(staged_id).join("meta.json")).unwrap()).unwrap();
    assert_eq!(raw["note"], "old note");
    assert_eq!(raw["status"], "good");
}

#[test]
fn an_old_shipped_import_follows_the_release() {
    let env = Env::new();
    let dir = env.builds_dir();
    let id = "01J00000000000000000000009";
    let d = dir.join(id);
    std::fs::create_dir_all(&d).unwrap();
    fake_binary(&d.join(UI_BINARY), "ancient", None);
    std::fs::write(
        d.join("meta.json"),
        format!(r#"{{"id":"{id}","created_ms":1,"status":"good","note":null,"shipped_mtime_ms":5}}"#),
    )
    .unwrap();
    symlink(id, dir.join("current")).unwrap();
    let mut sup = env.supervisor();
    sup.set_release(Some(env.release("0.1.0", 1, 1, "fresh"))).unwrap();
    let cur = current(&sup);
    assert_ne!(cur.id, id);
    assert_eq!(cur.origin, UiOrigin::Shipped);
    assert_eq!(sup.builds().previous_id().as_deref(), Some(id));
}

#[test]
fn ui_build_json_roundtrips_with_the_new_fields() {
    let env = Env::new();
    let mut sup = env.supervisor();
    sup.set_release(Some(env.release("0.1.0", 1, 1, "one"))).unwrap();
    let b = sup.builds().stage(&env.custom("mine", Some(&identity("0.0.1", 1, 1))), None).unwrap();
    sup.builds().apply(&b.id).unwrap();
    sup.set_release(Some(env.release("0.1.0", 1, 1, "one"))).unwrap();
    for ub in sup.builds().list().unwrap() {
        let back: UiBuild = serde_json::from_str(&serde_json::to_string(&ub).unwrap()).unwrap();
        assert_eq!(back, ub);
    }
    let staged = build(&sup, &b.id);
    assert_eq!((staged.origin, staged.behind_release.as_deref()), (UiOrigin::Staged, Some("0.1.0")));
}
