//! `Releases::prune` also reclaims the temporary links of an interrupted switch.
//!
//! `Releases::set_link` creates `.current.tmp-<pid>-<n>` / `.previous.tmp-<pid>-<n>` and renames it over the
//! link. A crash between `symlink` and `rename` (a sub-zero killed mid-activation is exactly that) leaves the
//! temporary link behind.

use mlc_release::layout::Releases;

fn leftovers(root: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(root).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.contains(".tmp-")).collect()
}

#[test]
fn prune_removes_the_temporary_links_a_crashed_switch_left_behind() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let releases = Releases::new(home);
    let _lock = releases.lock().unwrap(); // creates releases/
    let root = home.join("releases");
    for leftover in [".current.tmp-4242-0", ".previous.tmp-4242-1"] {
        std::os::unix::fs::symlink("1.0.0+aaaaaaaaaaaa", root.join(leftover)).unwrap();
    }
    assert_eq!(leftovers(&root).len(), 2);
    releases.prune(5).unwrap();
    assert!(leftovers(&root).is_empty(), "prune left {:?}", leftovers(&root));
}

#[test]
fn prune_leaves_files_that_merely_look_similar_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let releases = Releases::new(home);
    let _lock = releases.lock().unwrap();
    let root = home.join("releases");
    // A regular file (not a link of ours) and an unrelated dot-name stay.
    std::fs::write(root.join(".current.tmp-notes"), b"mine").unwrap();
    std::fs::write(root.join(".other.tmp-1-1"), b"mine").unwrap();
    releases.prune(5).unwrap();
    assert!(root.join(".current.tmp-notes").exists());
    assert!(root.join(".other.tmp-1-1").exists());
}

/// `restore_links` puts both links back exactly as they were, which `switch_current` cannot (it moves
/// `previous`): the undo of a switch whose follow-up failed.
#[test]
fn restore_links_puts_both_links_back_exactly() {
    let tmp = tempfile::tempdir().unwrap();
    let releases = Releases::new(tmp.path());
    let _lock = releases.lock().unwrap();
    let root = tmp.path().join("releases");
    let ids = ["1.0.0+aaaaaaaaaaaa", "2.0.0+bbbbbbbbbbbb", "3.0.0+cccccccccccc"];
    for id in ids {
        std::fs::create_dir(root.join(id)).unwrap();
    }
    let id = |n: usize| mlc_release::manifest::ReleaseId::parse(ids[n]).unwrap();
    // current = 2, previous = 1; a failed activation of 3 switched and must be undone.
    releases.restore_links(Some(&id(1)), Some(&id(0))).unwrap();
    assert_eq!((releases.current(), releases.previous()), (Some(id(1)), Some(id(0))));
    releases.restore_links(Some(&id(2)), Some(&id(1))).unwrap(); // the switch
    releases.restore_links(Some(&id(1)), Some(&id(0))).unwrap(); // the undo
    assert_eq!((releases.current(), releases.previous()), (Some(id(1)), Some(id(0))));
    // No link before: none after.
    releases.restore_links(None, None).unwrap();
    assert_eq!((releases.current(), releases.previous()), (None, None));
    assert!(leftovers(&root).is_empty());
    // Nothing to remove is not an error.
    releases.restore_links(None, None).unwrap();
}
