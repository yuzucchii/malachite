//! What the owner reads of files that no commit records (`land.rs`).

use crate::routing::at_name;
use mlc_agent::swarm::ticked;

/// A worker wrote files that no commit records.
pub(super) fn unrecorded_note(worker: &str, paths: &[String], max: usize) -> String {
    let who = at_name(worker);
    format!("{who} wrote {}, which the project's ignore files leave out: that is on no branch, only in {who}'s working copy. If it is needed, ask {who} (ask_child) to write it to a path that is not ignored.", ticked(paths, max))
}
