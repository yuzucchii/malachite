//! What a branch changed (docs/specs/pragma-engine.md §13): files, counts, and a diff as a file for who looks at it.

use crate::core::{Core, RpcResult, blocking, vcs_err};
use mlc_protocol::*;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

/// The most of a diff that is written: a model reads it in pieces, and one that is longer is not read at all.
const MAX_DIFF: usize = 4 << 20;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Changes {
    pub files: Vec<String>,
    pub added: u32,
    pub removed: u32,
}

/// Lines a unified diff of one file adds and removes.
fn count(diff: &str) -> (u32, u32) {
    // The first two lines name the file.
    diff.lines().skip(2).fold((0, 0), |(a, r), l| match l.as_bytes().first() {
        Some(b'+') => (a + 1, r),
        Some(b'-') => (a, r + 1),
        _ => (a, r),
    })
}

fn sum(all: &[FileChange]) -> Changes {
    let mut out = Changes::default();
    for c in all {
        let (a, r) = count(c.diff.as_deref().unwrap_or_default());
        out.added = out.added.saturating_add(a);
        out.removed = out.removed.saturating_add(r);
        out.files.push(c.path.clone());
    }
    out
}

/// What is different at `head` from `base` (`base` without the changes of others: where the branch began, or the last
/// state of the orchestrator's branch that was merged into it).
pub(super) async fn between(core: &Arc<Core>, category: CategoryId, base: ChangesetId, head: ChangesetId) -> RpcResult<Changes> {
    if base == head {
        return Ok(Changes::default());
    }
    let repo = core.cat_rt(category)?;
    blocking(move || Ok(sum(&repo.repo.diff_between(&base, &head).map_err(vcs_err)?))).await
}

/// Write the changes from `base` to `head` into the file `to`: first every changed file with its counts, then the diffs.
/// Smaller files come first in what is written of a diff that is too long, and the rest is named as left out.
pub(super) async fn write_diff(core: &Arc<Core>, category: CategoryId, base: ChangesetId, head: ChangesetId, to: &Path) -> RpcResult<()> {
    let (repo, to) = (core.cat_rt(category)?, to.to_path_buf());
    blocking(move || {
        let all = if base == head { Vec::new() } else { repo.repo.diff_between(&base, &head).map_err(vcs_err)? };
        let text = render(&all, MAX_DIFF);
        // A link of that name in the project must not lead the write out of the copy.
        if std::fs::symlink_metadata(&to).is_ok_and(|m| !m.is_file()) {
            return Err(RpcError::internal(format!("{} is in the way: it is not a file", to.display())));
        }
        std::fs::write(&to, text).map_err(|e| RpcError::internal(format!("write {}: {e}", to.display())))
    })
    .await
}

fn render(all: &[FileChange], max: usize) -> String {
    if all.is_empty() {
        return "No file was changed.\n".into();
    }
    let total = sum(all);
    let mut out = format!("{} file{} changed, +{} -{}\n", all.len(), if all.len() == 1 { "" } else { "s" }, total.added, total.removed);
    for c in all {
        let kind = match c.kind {
            FileChangeKind::Added => "A",
            FileChangeKind::Removed => "D",
            _ => "M",
        };
        let (a, r) = count(c.diff.as_deref().unwrap_or_default());
        let _ = writeln!(out, "{kind} {} (+{a} -{r})", c.path);
        if out.len() > max / 4 {
            out.push_str("… more files\n");
            break;
        }
    }
    let diff = |c: &FileChange| c.diff.as_deref().unwrap_or_default().len();
    let mut by_size: Vec<&FileChange> = all.iter().collect();
    by_size.sort_by_key(|c| diff(c));
    let mut room = max.saturating_sub(out.len());
    let mut fits: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for c in by_size {
        let n = diff(c) + 1;
        if n > room {
            break;
        }
        room -= n;
        fits.insert(&c.path);
    }
    for c in all.iter().filter(|c| fits.contains(c.path.as_str())) {
        out.push('\n');
        out.push_str(c.diff.as_deref().unwrap_or_default());
    }
    let left: Vec<&str> = all.iter().map(|c| c.path.as_str()).filter(|p| !fits.contains(p)).collect();
    if !left.is_empty() {
        let _ = write!(out, "\nToo long to be shown here, open them: {}{}\n", left.iter().take(200).copied().collect::<Vec<_>>().join(", "), if left.len() > 200 { ", …" } else { "" });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(path: &str, kind: FileChangeKind, old: Option<&str>, new: Option<&str>) -> FileChange {
        FileChange { path: path.into(), kind, diff: Some(mlc_vcs::unified_diff(path, old.map(str::as_bytes), new.map(str::as_bytes))) }
    }

    #[test]
    fn a_diff_file_lists_the_files_first_and_leaves_out_what_is_too_long() {
        let long: String = (0..400).map(|i| format!("line {i}\n")).collect();
        let all = [
            change("a.rs", FileChangeKind::Modified, Some("one\ntwo\n"), Some("one\n--- 2\n++ 3\n")),
            change("big.txt", FileChangeKind::Added, None, Some(&long)),
            change("gone.rs", FileChangeKind::Removed, Some("x\n"), None),
        ];
        assert_eq!(sum(&all), Changes { files: vec!["a.rs".into(), "big.txt".into(), "gone.rs".into()], added: 402, removed: 2 });
        let whole = render(&all, MAX_DIFF);
        assert!(whole.starts_with("3 files changed, +402 -2\nM a.rs (+2 -1)\nA big.txt (+400 -0)\nD gone.rs (+0 -1)\n\n--- a/a.rs\n"), "{whole}");
        assert!(whole.contains("+line 399\n") && whole.contains("--- a/gone.rs\n+++ /dev/null\n") && !whole.contains("Too long"), "{whole}");
        let short = render(&all, 1_000);
        assert!(short.contains("+--- 2\n") && short.contains("+++ /dev/null") && !short.contains("+line 1\n"), "{short}");
        assert!(short.ends_with("\nToo long to be shown here, open them: big.txt\n") && short.len() <= 1_100, "{short}");
        assert_eq!(render(&[], 10), "No file was changed.\n");
    }
}
