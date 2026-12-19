//! Managed defaults for the system category: the widgets (and friends) a release ships are merged into the
//! user's customised copy through Malachite's own VCS (docs/specs/updates.md §11.2).
//!
//! * **Upstream.** Release assets under `releases/current/assets/defaults/**` are the content of the branch
//!   `upstream` of the system category's repository. The branch has its own root: it holds *only* shipped
//!   files, so a file the user created under the same name shows up as a conflict instead of being silently
//!   replaced, and files that only the user has are never touched.
//! * **Merge.** `merge(upstream -> main)` with the VCS's per-file rules: a file only one side changed takes
//!   that side, a line-mergeable file merges, the rest waits as a pending merge for decisions (the existing
//!   machinery of [`crate::merges`]). A waiting merge does not move `main`: the running widgets keep running
//!   unchanged until a person finishes it. Whatever lands on `main` reaches the live widgets directory through
//!   the watcher of [`crate::system`] (a `Committed` event is published here).
//! * **Idempotent.** The setting [`SYNCED_SETTING`] names the release last synced; running the sync again for
//!   the same release changes nothing (a merge that waits counts as synced: it stays pending, it is not
//!   re-created or announced twice). A release id that differs runs the sync again; importing the same files
//!   twice commits nothing, and the VCS returns the same pending merge for the same upstream head.
//! * **Never blocks, never fails the daemon.** [`start`] spawns the work; every problem is logged. Nothing
//!   runs in dev mode (no `releases/current`), without the system category, or when the release ships no
//!   `assets/defaults`.
//! * **Bounded input.** The assets are signature-verified by the updater, but are still read defensively:
//!   regular files only (symlinks and dot files are skipped), bounded count and sizes, a bad tree is refused
//!   as a whole so a partial read can never delete upstream files.

use crate::core::{Core, blocking};
use crate::system;
use anyhow::{Context, Result, anyhow, bail};
use mlc_protocol::*;
use mlc_vcs::{MAIN_BRANCH, Repo};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// Setting: the release id the defaults were last synced from.
pub(crate) const SYNCED_SETTING: &str = "defaults.synced_release";
/// The branch holding the shipped defaults.
pub(crate) const UPSTREAM_BRANCH: &str = "upstream";

/// Where the defaults live inside a release directory.
const ASSETS_SUBDIR: &str = "assets/defaults";
const MAX_FILES: usize = 1024;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 32 * 1024 * 1024;
const MAX_DEPTH: usize = 8;

/// What one sync did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SyncReport {
    /// `main` had not diverged from `upstream`: it moved forward to it.
    FastForwarded,
    /// A merge landed on `main`; these files changed there.
    Merged { files: Vec<String> },
    /// Files need a decision: the merge waits, `main` did not move.
    Waiting { files: Vec<String> },
    /// Nothing to do: this release was synced already, or its defaults are already in `main`.
    Unchanged,
    /// Not applicable, and why.
    Skipped(String),
}

/// The installed release `current` points at: its id and directory. `None` in dev mode.
///
/// Installed mode is "a `current` link to a release with a `bin` directory" (the rule of
/// `mlc_release::layout::current_bin_dir`); the link is read here directly so the daemon never follows a path
/// outside `releases/`: only a single plain component is accepted as the id.
fn installed_release(home: &Path) -> Option<(String, PathBuf)> {
    let root = mlc_release::layout::releases_root(home);
    let target = std::fs::read_link(root.join("current")).ok()?;
    let mut comps = target.components();
    let id = match (comps.next(), comps.next()) {
        (Some(Component::Normal(id)), None) => id.to_str()?.to_string(),
        _ => return None,
    };
    let dir = root.join(&id);
    dir.join("bin").is_dir().then_some((id, dir))
}

/// Sync once at daemon start (a release activation restarts mlcd, so it syncs again); idempotent.
/// Spawns the work and returns at once.
pub(crate) fn start(core: &Arc<Core>) {
    let Some((release, dir)) = installed_release(&core.cfg.data_dir) else { return };
    let core = core.clone();
    tokio::spawn(async move {
        match sync(&core, &dir.join(ASSETS_SUBDIR), &release).await {
            Ok(SyncReport::Skipped(why)) => tracing::info!("default widgets not synced: {why}"),
            Ok(report) => tracing::info!("default widgets of {release}: {report:?}"),
            Err(e) => tracing::warn!("default widgets of {release} not synced: {e:#}"),
        }
    });
}

/// Sync the defaults in `assets` (release `release_id`) into the system category. See the module docs.
pub(crate) async fn sync(core: &Arc<Core>, assets: &Path, release_id: &str) -> Result<SyncReport> {
    let Some(category) = system::category_id(core) else {
        return Ok(SyncReport::Skipped("there is no system category".into()));
    };
    if synced_release(core).as_deref() == Some(release_id) {
        return Ok(SyncReport::Unchanged);
    }
    let rt = core.cat_rt(category).map_err(|e| anyhow!("{}", e.message))?;
    let dir = assets.to_path_buf();
    let message = format!("Default widgets of {}", release_id);
    let done = blocking(move || run_blocking(&rt.repo, &dir, &message).map_err(|e| mlc_protocol::RpcError::internal(format!("{e:#}"))))
        .await
        .map_err(|e| anyhow!("{}", e.message))?;
    let ran = match done {
        Done::Ran(ran) => ran,
        Done::Skipped(why) => return Ok(SyncReport::Skipped(why)),
    };

    // Events, in the order the rest of the daemon publishes them (see `merges::merge`).
    if let Some(changeset) = ran.landed {
        core.publish(Event::Committed { category, changeset });
    }
    for id in &ran.replaced {
        core.publish(Event::MergeFinished { category, merge: id.clone(), into: MAIN_BRANCH.into(), landed: None });
    }
    if let Some(merge) = ran.pending {
        crate::merges::opened(core, category, merge);
    }
    if let Some(text) = notice(release_id, &ran.report, ran.first, ran.upstream_changed)
        && let Some(room) = ui_room(core, category)
    {
        core.publish(Event::MessageCreated(crate::agents::text_message(category, room, Author::System, &text)));
    }
    core.store
        .set_setting(SYNCED_SETTING, &serde_json::Value::String(release_id.to_string()))
        .map_err(|e| anyhow!("record {SYNCED_SETTING}: {e}"))?;
    Ok(ran.report)
}

fn synced_release(core: &Core) -> Option<String> {
    match core.store.get_setting(SYNCED_SETTING).ok().flatten()? {
        serde_json::Value::String(s) => Some(s),
        _ => None,
    }
}

/// `Malachite/#ui`, where the notice goes.
fn ui_room(core: &Core, category: CategoryId) -> Option<Room> {
    let v = core.store.get_setting(system::UI_CHANNEL_SETTING).ok().flatten()?;
    let id: ChannelId = serde_json::from_value(v).ok()?;
    core.store.list_channels(category).ok()?.iter().any(|c| c.id == id).then(|| Room::channel(id))
}

// ───────────────────────────── the blocking part ─────────────────────────────

enum Done {
    Ran(Box<Ran>),
    Skipped(String),
}

struct Ran {
    report: SyncReport,
    /// The merge changeset or fast-forward target now on `main`, when `main` moved.
    landed: Option<ChangesetInfo>,
    /// The merge that now waits, if any.
    pending: Option<PendingMerge>,
    /// Older pending merges this one replaced.
    replaced: Vec<String>,
    /// `upstream` did not exist before this sync.
    first: bool,
    /// How many files this release changed on `upstream`.
    upstream_changed: usize,
}

fn run_blocking(repo: &Repo, assets: &Path, message: &str) -> Result<Done> {
    let desired = match read_assets(assets)? {
        Some(files) => files,
        None => return Ok(Done::Skipped(format!("{} does not exist", assets.display()))),
    };
    let first = !repo.has_branch(UPSTREAM_BRANCH);
    if first {
        if desired.is_empty() {
            return Ok(Done::Skipped("the release ships no default files".into()));
        }
        repo.create_empty_branch(UPSTREAM_BRANCH, None).map_err(|e| anyhow!("create {UPSTREAM_BRANCH}: {e}"))?;
    }
    if !repo.has_branch(MAIN_BRANCH) {
        bail!("the system category has no `{MAIN_BRANCH}` branch");
    }

    // 1. upstream := the shipped files (a commit only when something differs).
    let head = repo.head(UPSTREAM_BRANCH).map_err(|e| anyhow!("{e}"))?;
    let current = if head == ChangesetId::NULL { Default::default() } else { repo.flat_tree(&head).map_err(|e| anyhow!("{e}"))? };
    let mut changes: Vec<(String, Option<Vec<u8>>)> = Vec::new();
    for (path, data) in &desired {
        let same = current.get(path).is_some_and(|m| m.kind == mlc_vcs::EntryKind::File)
            && repo.read_file(&head, path).is_ok_and(|have| have == *data);
        if !same {
            changes.push((path.clone(), Some(data.clone())));
        }
    }
    for path in current.keys() {
        if !desired.contains_key(path) {
            changes.push((path.clone(), None));
        }
    }
    let upstream_changed = changes.len();
    if !changes.is_empty() {
        repo.commit_files(UPSTREAM_BRANCH, &changes, Author::System, message).map_err(|e| anyhow!("commit to {UPSTREAM_BRANCH}: {e}"))?;
    }

    // 2./3. main <- upstream. The VCS fast-forwards when it can and applies the per-file rules otherwise.
    let before = repo.head(MAIN_BRANCH).map_err(|e| anyhow!("{e}"))?;
    let outcome = repo.merge_as(UPSTREAM_BRANCH, MAIN_BRANCH, Author::System).map_err(|e| anyhow!("merge {UPSTREAM_BRANCH}: {e}"))?;
    let pending = match &outcome.pending {
        Some(id) => Some(crate::merges::present(repo.pending_merge(id).map_err(|e| anyhow!("{e}"))?)),
        None => None,
    };
    let replaced = outcome.replaced.iter().filter(|id| outcome.pending.as_ref() != Some(*id)).cloned().collect();
    let landed_info = |head: &ChangesetId| repo.changeset(head).map_err(|e| anyhow!("{e}"));
    let (report, landed) = if outcome.is_pending() {
        (SyncReport::Waiting { files: outcome.conflicts.clone() }, None)
    } else if outcome.up_to_date {
        (SyncReport::Unchanged, None)
    } else if outcome.fast_forward {
        (SyncReport::FastForwarded, Some(landed_info(&outcome.head)?))
    } else {
        let files = repo
            .diff_between(&before, &outcome.head)
            .map_err(|e| anyhow!("{e}"))?
            .into_iter()
            .map(|c| c.path)
            .collect();
        (SyncReport::Merged { files }, Some(landed_info(&outcome.head)?))
    };
    Ok(Done::Ran(Box::new(Ran { report, landed, pending, replaced, first, upstream_changed })))
}

/// The files under `dir` as `relative/path -> bytes`; `None` when `dir` does not exist.
fn read_assets(dir: &Path) -> Result<Option<BTreeMap<String, Vec<u8>>>> {
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => bail!("{} is not a directory", dir.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| dir.display().to_string()),
    }
    let mut out = BTreeMap::new();
    let mut total = 0u64;
    let mut stack = vec![(dir.to_path_buf(), String::new(), 0usize)];
    while let Some((path, rel, depth)) = stack.pop() {
        if depth > MAX_DEPTH {
            bail!("{} is nested deeper than {MAX_DEPTH} levels", path.display());
        }
        for ent in std::fs::read_dir(&path).with_context(|| path.display().to_string())? {
            let ent = ent?;
            let Some(name) = ent.file_name().to_str().map(str::to_string) else {
                tracing::warn!("defaults: skipping a file with a non-UTF-8 name in {}", path.display());
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let child_rel = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            let ty = ent.file_type()?;
            if ty.is_dir() {
                stack.push((ent.path(), child_rel, depth + 1));
            } else if ty.is_file() {
                let mut data = Vec::new();
                std::fs::File::open(ent.path())?.take(MAX_FILE_BYTES + 1).read_to_end(&mut data)?;
                if data.len() as u64 > MAX_FILE_BYTES {
                    bail!("{child_rel} is larger than {MAX_FILE_BYTES} bytes");
                }
                total = total.saturating_add(data.len() as u64);
                if total > MAX_TOTAL_BYTES || out.len() >= MAX_FILES {
                    bail!("the defaults are larger than {MAX_FILES} files or {MAX_TOTAL_BYTES} bytes");
                }
                out.insert(child_rel, data);
            } else {
                tracing::warn!("defaults: skipping {child_rel}: not a regular file");
            }
        }
    }
    Ok(Some(out))
}

// ───────────────────────────── the notice ─────────────────────────────

/// `0.3.0+a1b2c3d4e5f6` -> `0.3.0`.
fn version_of(release_id: &str) -> &str {
    release_id.split('+').next().unwrap_or(release_id)
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The line posted to `#ui`; `None` when nothing changed for the user.
fn notice(release_id: &str, report: &SyncReport, first: bool, upstream_changed: usize) -> Option<String> {
    let version = version_of(release_id);
    let verb = if first { "installed" } else { "updated" };
    match report {
        SyncReport::Unchanged | SyncReport::Skipped(_) => None,
        SyncReport::FastForwarded => Some(format!("Default widgets {verb} to {version}: {}.", plural(upstream_changed.max(1), "file", "files"))),
        SyncReport::Merged { files } => Some(format!("Default widgets {verb} to {version}: {} merged.", plural(files.len(), "file", "files"))),
        SyncReport::Waiting { files } => {
            let clean = upstream_changed.saturating_sub(files.len());
            let needs = if files.len() == 1 { "needs a decision" } else { "need a decision" };
            Some(format!(
                "Default widgets {verb} to {version}: {clean} merged, {} {needs}. Your widgets keep running unchanged until the merge is finished.",
                files.len()
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_id_to_version() {
        assert_eq!(version_of("0.3.0+a1b2c3d4e5f6"), "0.3.0");
        assert_eq!(version_of("dev"), "dev");
    }

    #[test]
    fn notices_say_what_happened() {
        let w = SyncReport::Waiting { files: vec!["widgets/a.kdl".into()] };
        assert_eq!(
            notice("0.3.0+abc", &w, false, 3).unwrap(),
            "Default widgets updated to 0.3.0: 2 merged, 1 needs a decision. Your widgets keep running unchanged until the merge is finished."
        );
        assert!(notice("0.3.0+abc", &SyncReport::Merged { files: vec!["a".into(), "b".into()] }, true, 2).unwrap().contains("installed to 0.3.0: 2 files merged"));
        assert!(notice("0.3.0+abc", &SyncReport::FastForwarded, false, 1).unwrap().contains("1 file."));
        assert_eq!(notice("0.3.0+abc", &SyncReport::Unchanged, false, 0), None);
        assert_eq!(notice("0.3.0+abc", &SyncReport::Skipped("x".into()), false, 0), None);
    }

    #[test]
    fn assets_are_read_defensively() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("defaults");
        std::fs::create_dir_all(dir.join("widgets/sub")).unwrap();
        std::fs::write(dir.join("widgets/a.kdl"), "a").unwrap();
        std::fs::write(dir.join("widgets/sub/b.kdl"), "b").unwrap();
        std::fs::write(dir.join("widgets/.hidden"), "h").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", dir.join("widgets/link.kdl")).unwrap();
        let files = read_assets(&dir).unwrap().unwrap();
        assert_eq!(files.keys().map(String::as_str).collect::<Vec<_>>(), ["widgets/a.kdl", "widgets/sub/b.kdl"]);
        assert!(read_assets(&tmp.path().join("missing")).unwrap().is_none());
        std::fs::write(tmp.path().join("file"), "x").unwrap();
        assert!(read_assets(&tmp.path().join("file")).is_err());
        let big = vec![0u8; (MAX_FILE_BYTES + 1) as usize];
        std::fs::write(dir.join("widgets/big.kdl"), big).unwrap();
        assert!(read_assets(&dir).is_err());
    }

    #[test]
    fn installed_mode_needs_a_current_link_to_a_release_with_bin() {
        let tmp = tempfile::tempdir().unwrap();
        let root = mlc_release::layout::releases_root(tmp.path());
        assert!(installed_release(tmp.path()).is_none());
        std::fs::create_dir_all(root.join("0.1.0+abc/bin")).unwrap();
        std::os::unix::fs::symlink("0.1.0+abc", root.join("current")).unwrap();
        let (id, dir) = installed_release(tmp.path()).unwrap();
        assert_eq!((id.as_str(), dir), ("0.1.0+abc", root.join("0.1.0+abc")));
        // a link that leaves `releases/` is not installed mode
        std::fs::remove_file(root.join("current")).unwrap();
        std::os::unix::fs::symlink("../elsewhere", root.join("current")).unwrap();
        assert!(installed_release(tmp.path()).is_none());
        std::fs::remove_file(root.join("current")).unwrap();
        std::os::unix::fs::symlink("nothing", root.join("current")).unwrap();
        assert!(installed_release(tmp.path()).is_none());
    }
}
