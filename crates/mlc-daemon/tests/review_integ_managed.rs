//! REVIEW of the integration of the update system (managed defaults): what `Managed::sync_file` does to a file
//! that the daemon reads on every message (`routing.toml`). Pure files in a temp dir; no daemon is started.

use mlc_release::managed::{Managed, ManagedOutcome};
use std::fs;

/// The shape of the shipped file (a `[requests]` table with commented lists).
const V1: &str = "[requests]\nto_chordinator = true\n# verbs = [\"fix\", \"add\"]\n# openers = [\"please\"]\n";

/// A user who customises the list puts `verbs` first in the table; a later release ships an uncommented
/// `verbs` after the comments. The hunks do not overlap, so the 3-way merge is "clean", but the result has the
/// key twice: `routing::routing_config` can no longer parse the file, and every message that names no agent is
/// refused (`Unavailable: routing.toml can't be read`) after an update the person never asked for.
#[test]
fn a_clean_merge_must_not_write_a_file_that_mlcd_can_no_longer_parse() {
    let home = tempfile::tempdir().unwrap();
    let target = home.path().join("routing.toml");
    let m = Managed::new(home.path());
    assert_eq!(m.sync_file("routing.toml", &target, V1.as_bytes()).unwrap(), ManagedOutcome::Installed);

    let mine = V1.replacen("[requests]\n", "[requests]\nverbs = [\"fix\", \"ship\"]\n", 1);
    fs::write(&target, &mine).unwrap();
    let v2 = format!("{V1}verbs = [\"fix\", \"add\", \"build\"]\n");

    let outcome = m.sync_file("routing.toml", &target, v2.as_bytes()).unwrap();
    let after = fs::read_to_string(&target).unwrap();
    let parses = toml::from_str::<toml::Value>(&after).is_ok();
    assert!(
        parses || matches!(outcome, ManagedOutcome::Conflict { .. }),
        "outcome {outcome:?} wrote a file that is not valid TOML and kept no copy of the user's version:\n{after}"
    );
    if matches!(outcome, ManagedOutcome::Merged) {
        let kept = fs::read_dir(home.path()).unwrap().filter_map(|e| e.ok()).any(|e| fs::read_to_string(e.path()).is_ok_and(|t| t == mine));
        assert!(kept, "the user's pre-merge file is nowhere to be found after a Merged rewrite");
    }
}
