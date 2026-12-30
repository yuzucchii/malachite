//! The built-in "Malachite" system category (`#ui` channel) and live KDL widget
//! materialization into `paths::ui_widgets_dir()`.
//!
//! * On start ([`start`], called from `ops::load_categories`) mlcd makes sure a
//!   category whose root is `<data dir>/ui/system-root` exists, with a text
//!   channel `#ui`. Their ids are kept in the settings [`CATEGORY_SETTING`] and
//!   [`UI_CHANNEL_SETTING`], so renaming them never creates duplicates (a deleted
//!   one is recreated on the next start).
//! * KDL widgets live in that category's VCS as `widgets/*.kdl`. Whenever
//!   `main` moves (a merge into `main`, any commit on it), `main`'s widgets are
//!   copied to `<data dir>/ui/widgets` (= `paths::ui_widgets_dir()` for the
//!   default data dir): changed files are written atomically, removed ones
//!   deleted. The UI watches that directory.
//! * The root holds a marker file ([`mlc_agent::prompt::SYSTEM_MARKER`]) so that
//!   agents of this category get the UI-customization section in their prompt.
//!
//! Enabled for the daemon serving the default data dir (`paths::data_dir()`).
//! Embedded daemons on another data dir (tests) skip it, because the live
//! widgets dir belongs to the default one. `MLC_SYSTEM_CATEGORY=1|0` forces it
//! on or off.

use crate::config::DaemonConfig;
use crate::core::{Core, RpcResult, blocking, vcs_err};
use crate::ops;
use mlc_protocol::*;
use mlc_vcs::{EntryKind, MAIN_BRANCH, Repo};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use tokio::sync::broadcast::error::RecvError;

/// Setting holding the system category id.
pub(crate) const CATEGORY_SETTING: &str = "system.category";
/// Setting holding the id of its `#ui` channel.
pub(crate) const UI_CHANNEL_SETTING: &str = "system.ui_channel";
/// Name given to the system category when it is created.
pub(crate) const CATEGORY_NAME: &str = "Malachite";
/// Used instead when the user already has a category named [`CATEGORY_NAME`]
/// (e.g. the Malachite source tree), so `Malachite/#ui` stays unambiguous.
const FALLBACK_NAME: &str = "Malachite UI";
pub(crate) const UI_CHANNEL: &str = "ui";
const UI_TOPIC: &str = "Ask for new widgets or UI changes; a task agent builds them";
/// `1|true|on` forces the system category on, `0|false|off` off.
pub(crate) const ENV_SWITCH: &str = "MLC_SYSTEM_CATEGORY";
/// Directory of widgets inside the category (only direct `*.kdl` children count).
const WIDGETS_PREFIX: &str = "widgets/";
const WIDGET_EXT: &str = ".kdl";

/// `<data dir>/ui/system-root`: the system category's (daemon-owned) root.
pub(crate) fn system_root(cfg: &DaemonConfig) -> PathBuf { cfg.data_dir.join("ui").join("system-root") }

/// `<data dir>/ui/widgets`: where `main`'s widgets are materialized.
pub(crate) fn widgets_dir(cfg: &DaemonConfig) -> PathBuf { cfg.data_dir.join("ui").join("widgets") }

/// Should this daemon maintain the system category?
pub(crate) fn enabled(cfg: &DaemonConfig) -> bool {
    match std::env::var(ENV_SWITCH).map(|v| v.trim().to_ascii_lowercase()) {
        Ok(v) if matches!(v.as_str(), "1" | "true" | "on" | "yes") => return true,
        Ok(v) if matches!(v.as_str(), "0" | "false" | "off" | "no") => return false,
        _ => {}
    }
    let default = paths::data_dir();
    let default = default.canonicalize().unwrap_or(default);
    let ours = cfg.data_dir.canonicalize().unwrap_or_else(|_| cfg.data_dir.clone());
    ours == default
}

/// The system category id, if it exists.
pub(crate) fn category_id(core: &Core) -> Option<CategoryId> {
    let id: CategoryId = stored_id(core, CATEGORY_SETTING)?;
    core.store.get_category(id).ok().flatten().map(|c| c.id)
}

/// Daemon start: ensure the category + `#ui`, then keep the widgets in sync.
/// Never fails the daemon start (problems are logged).
pub(crate) async fn start(core: &Arc<Core>) {
    if !enabled(&core.cfg) {
        return;
    }
    match ensure(core).await {
        Ok(id) => start_widget_sync(core, id),
        Err(e) => tracing::warn!("system category: {}", e.message),
    }
}

fn stored_id<T: serde::de::DeserializeOwned>(core: &Core, key: &str) -> Option<T> {
    let v = core.store.get_setting(key).ok().flatten()?;
    serde_json::from_value(v).ok()
}

fn store_id<T: serde::Serialize>(core: &Core, key: &str, id: &T) -> RpcResult<()> {
    let v = serde_json::to_value(id).map_err(RpcError::internal)?;
    core.store.set_setting(key, &v)?;
    Ok(())
}

/// Create the system category (once) and its `#ui` channel.
pub(crate) async fn ensure(core: &Arc<Core>) -> RpcResult<CategoryId> {
    let root = system_root(&core.cfg);
    let seed = root.clone();
    blocking(move || seed_root(&seed).map_err(|e| RpcError::internal(format!("{}: {e}", seed.display())))).await?;
    let id = match category_id(core) {
        Some(id) => id,
        None => {
            let taken = core.store.list_categories()?.iter().any(|c| c.name.eq_ignore_ascii_case(CATEGORY_NAME));
            let name = if taken { FALLBACK_NAME } else { CATEGORY_NAME };
            let cat = ops::create_category_with(core, name, root, false).await?;
            store_id(core, CATEGORY_SETTING, &cat.id)?;
            tracing::info!("created the system category `{}` ({})", cat.name, cat.id);
            cat.id
        }
    };
    ensure_ui_channel(core, id)?;
    Ok(id)
}

fn ensure_ui_channel(core: &Core, category: CategoryId) -> RpcResult<ChannelId> {
    let channels = core.store.list_channels(category)?;
    if let Some(id) = stored_id::<ChannelId>(core, UI_CHANNEL_SETTING)
        && channels.iter().any(|c| c.id == id)
    {
        return Ok(id);
    }
    let id = match channels.iter().find(|c| c.name.eq_ignore_ascii_case(UI_CHANNEL)) {
        Some(c) => c.id,
        None => ops::create_channel(core, category, UI_CHANNEL, ChannelKind::Text, Some(UI_TOPIC.into()))?.id,
    };
    store_id(core, UI_CHANNEL_SETTING, &id)?;
    Ok(id)
}

/// Create the root with its README, marker and `widgets/` (missing files only).
fn seed_root(root: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(root.join("widgets"))?;
    let readme = root.join("README.md");
    if !readme.exists() {
        std::fs::write(&readme, readme_text())?;
    }
    let marker = root.join(mlc_agent::prompt::SYSTEM_MARKER);
    if !marker.exists() {
        std::fs::write(&marker, "This category is Malachite's built-in UI customization category. Keep this file.\n")?;
    }
    Ok(())
}

/// The KDL reference bullet of docs/ARCHITECTURE.md § mlc-ui-kdl (embedded at
/// build time, so the README follows the docs).
fn kdl_reference() -> String {
    const ARCH: &str = include_str!("../../../docs/ARCHITECTURE.md");
    let mut out = String::new();
    let mut inside = false;
    for line in ARCH.lines() {
        if line.starts_with("* **mlc-ui-kdl**") {
            inside = true;
        } else if inside && !line.starts_with("  ") {
            break;
        }
        if inside {
            out.push_str(line);
            out.push('\n');
        }
    }
    if out.is_empty() {
        out.push_str("* Live KDL widgets (kind `kdl:<stem>`), one per `widgets/<stem>.kdl` file.\n");
    }
    out
}

pub(crate) fn readme_text() -> String {
    format!(
        r#"# Malachite UI

This is Malachite's built-in system category. It customizes Malachite's own desktop UI.
Ask for new widgets or UI changes in `#ui`; a task agent builds them on its own branch.

## KDL widgets (live)
* One widget per file: `widgets/<name>.kdl`. It shows up in the UI as widget kind `kdl:<name>`.
  Only files directly inside `widgets/` count.
* Whenever `main` changes (an agent's branch lands there), mlcd copies `main`'s `widgets/*.kdl` to the live
  widgets dir (`<data dir>/ui/widgets`) and the UI reloads them. Widgets removed from `main` are removed there.
* A widget that fails to parse keeps its last good version and shows the error inline.

### Reference (docs/ARCHITECTURE.md § mlc-ui-kdl)
{reference}
## Rust UI changes
Native widgets, layout and rendering code live in the Malachite source, not here. An agent working on the
source builds the UI, runs the UI tests and calls `stage_ui_build`. You then see an "Apply new UI" card:
nothing goes live until you click Apply, and a crash within 30 s of applying rolls back to the previous build.

`{marker}` marks this category for Malachite. Keep it.
"#,
        reference = kdl_reference(),
        marker = mlc_agent::prompt::SYSTEM_MARKER,
    )
}

// ───────────────────────────── live widgets ─────────────────────────────

/// What one materialization changed (file names inside the widgets dir).
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct WidgetSync {
    pub written: Vec<String>,
    pub removed: Vec<String>,
}

/// `widgets/<name>.kdl` → `<name>.kdl` (direct children only, no hidden files).
fn widget_file_name(path: &str) -> Option<&str> {
    let name = path.strip_prefix(WIDGETS_PREFIX)?;
    let stem = name.strip_suffix(WIDGET_EXT)?;
    (!stem.is_empty() && !name.contains('/') && !name.starts_with('.')).then_some(name)
}

/// Copy `main`'s `widgets/*.kdl` into `dir`: write changed files atomically
/// (temp file + rename), delete `*.kdl` files that are no longer in `main`.
/// Other files in `dir` are left alone. Blocking.
pub(crate) fn materialize_widgets(repo: &Repo, dir: &Path) -> anyhow::Result<WidgetSync> {
    let mut sync = WidgetSync::default();
    std::fs::create_dir_all(dir)?;
    let mut keep = BTreeSet::new();
    if repo.has_branch(MAIN_BRANCH) {
        let head = repo.head(MAIN_BRANCH)?;
        if head != ChangesetId::NULL {
            for (path, meta) in repo.flat_tree(&head)? {
                let Some(name) = widget_file_name(&path) else { continue };
                if meta.kind != EntryKind::File {
                    continue;
                }
                let data = repo.read_file(&head, &path)?;
                keep.insert(name.to_string());
                let target = dir.join(name);
                if std::fs::read(&target).is_ok_and(|cur| cur == data) {
                    continue;
                }
                let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
                std::fs::write(&tmp, &data)?;
                if let Err(e) = std::fs::rename(&tmp, &target) {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(e.into());
                }
                sync.written.push(name.to_string());
            }
        }
    }
    for ent in std::fs::read_dir(dir)? {
        let ent = ent?;
        let name = ent.file_name().to_string_lossy().into_owned();
        if !name.ends_with(WIDGET_EXT) || name.starts_with('.') || keep.contains(&name) {
            continue;
        }
        if ent.file_type().is_ok_and(|t| t.is_file() || t.is_symlink()) {
            std::fs::remove_file(ent.path())?;
            sync.removed.push(name);
        }
    }
    Ok(sync)
}

/// Materialize once now, then again whenever the category's `main` moves
/// (checked on every `Committed` of the category). Ends with the daemon or
/// when the category is deleted.
pub(crate) fn start_widget_sync(core: &Arc<Core>, category: CategoryId) {
    let weak: Weak<Core> = Arc::downgrade(core);
    let mut rx = core.signals.subscribe();
    let mut shutdown = core.shutdown_tx.subscribe();
    let dir = widgets_dir(&core.cfg);
    tokio::spawn(async move {
        let mut last: Option<ChangesetId> = None;
        sync_if_moved(&weak, category, &dir, &mut last).await;
        loop {
            tokio::select! {
                r = rx.recv() => match r {
                    Ok(Event::Committed { category: c, .. }) if c == category => {}
                    Ok(Event::CategoryDeleted { id }) if id == category => break,
                    Ok(_) => continue,
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => break,
                },
                _ = shutdown.wait_for(|stop| *stop) => break,
            }
            if weak.upgrade().is_none_or(|c| c.is_shutting_down()) {
                break;
            }
            sync_if_moved(&weak, category, &dir, &mut last).await;
        }
    });
}

async fn sync_if_moved(core: &Weak<Core>, category: CategoryId, dir: &Path, last: &mut Option<ChangesetId>) {
    let Some(rt) = core.upgrade().and_then(|c| c.cat_rt(category).ok()) else { return };
    let dir = dir.to_path_buf();
    let seen = *last;
    let r = blocking(move || {
        let head = if rt.repo.has_branch(MAIN_BRANCH) { rt.repo.head(MAIN_BRANCH).map_err(vcs_err)? } else { ChangesetId::NULL };
        if seen == Some(head) {
            return Ok((head, None));
        }
        let sync = materialize_widgets(&rt.repo, &dir).map_err(|e| RpcError::internal(format!("materialize widgets: {e:#}")))?;
        Ok((head, Some(sync)))
    })
    .await;
    match r {
        Ok((head, sync)) => {
            *last = Some(head);
            if let Some(s) = sync
                && (!s.written.is_empty() || !s.removed.is_empty())
            {
                tracing::info!("live widgets updated from main {}: wrote {:?}, removed {:?}", head.short(), s.written, s.removed);
            }
        }
        Err(e) => tracing::warn!("system category widgets: {}", e.message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widget_names() {
        assert_eq!(widget_file_name("widgets/clock.kdl"), Some("clock.kdl"));
        assert_eq!(widget_file_name("widgets/sub/clock.kdl"), None);
        assert_eq!(widget_file_name("widgets/.hidden.kdl"), None);
        assert_eq!(widget_file_name("widgets/.kdl"), None);
        assert_eq!(widget_file_name("widgets/notes.md"), None);
        assert_eq!(widget_file_name("clock.kdl"), None);
    }

    #[test]
    fn readme_embeds_the_kdl_reference() {
        let r = readme_text();
        assert!(r.contains("widgets/<name>.kdl") && r.contains("stage_ui_build"), "{r}");
        assert!(r.contains("mlc-ui-kdl"), "{r}");
    }

    #[test]
    fn materialize_writes_changes_and_removes_stale_widgets() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir_all(root.join("widgets/sub")).unwrap();
        std::fs::write(root.join("widgets/a.kdl"), "text \"a\"\n").unwrap();
        std::fs::write(root.join("widgets/sub/nested.kdl"), "x\n").unwrap();
        std::fs::write(root.join("widgets/notes.md"), "n\n").unwrap();
        let repo = Repo::init_or_open(tmp.path().join("vcs")).unwrap();
        repo.import_dir(&root, MAIN_BRANCH, Author::System, "import").unwrap();

        let out = tmp.path().join("live");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("stale.kdl"), "old").unwrap();
        std::fs::write(out.join("keep.txt"), "not a widget").unwrap();
        let s = materialize_widgets(&repo, &out).unwrap();
        assert_eq!(s, WidgetSync { written: vec!["a.kdl".into()], removed: vec!["stale.kdl".into()] });
        assert_eq!(std::fs::read_to_string(out.join("a.kdl")).unwrap(), "text \"a\"\n");
        assert!(out.join("keep.txt").exists() && !out.join("nested.kdl").exists() && !out.join("notes.md").exists());

        // unchanged → nothing written; changed → rewritten
        assert_eq!(materialize_widgets(&repo, &out).unwrap(), WidgetSync::default());
        std::fs::write(root.join("widgets/a.kdl"), "text \"b\"\n").unwrap();
        repo.import_dir(&root, MAIN_BRANCH, Author::System, "update").unwrap();
        assert_eq!(materialize_widgets(&repo, &out).unwrap().written, vec!["a.kdl".to_string()]);
        assert_eq!(std::fs::read_to_string(out.join("a.kdl")).unwrap(), "text \"b\"\n");
        let leftovers: Vec<_> = std::fs::read_dir(&out).unwrap().filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).collect();
        assert!(leftovers.is_empty());
    }
}
