//! The widget library: scans the widgets dir, parses every `*.kdl`, keeps
//! the last good AST per file, watches the dir (debounced) and registers a
//! `kdl:<stem>` widget kind per file, with its tab glyph and dock traits (see
//! [`kind_traits`]). Also owns the shared, revision-keyed AppStore snapshot so
//! several KDL widgets build it only once.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui::{App, AppContext as _, Context, Entity, EntityId, Global, Subscription, Task};
use mlc_ui_kit::icons;
use mlc_ui_state::AppStore;
use mlc_ui_workspace::{AnyWidget, KindTraits, WidgetRegistry};
use notify::{EventKind, RecursiveMode, Watcher as _};
use serde_json::Value;

use crate::ast::{WidgetDoc, parse_widget};
use crate::snapshot::{build_snapshot, snapshot_hash};
use crate::widget::KdlWidget;

/// Quiet period after the last file-system event before rescanning.
pub const DEBOUNCE: Duration = Duration::from_millis(150);
/// Files larger than this are refused (a widget is a few KiB).
pub const MAX_FILE_BYTES: u64 = 256 * 1024;
/// Widget kind prefix.
pub const KIND_PREFIX: &str = "kdl:";

/// The widget kind of a file stem: `kdl:<stem>`.
pub fn kind_of(stem: &str) -> String { format!("{KIND_PREFIX}{stem}") }

/// Tab glyph of a widget: the file's `icon=`, else the generic layout glyph.
pub fn icon_of(doc: Option<&WidgetDoc>) -> String { doc.and_then(|d| d.icon.clone()).unwrap_or_else(|| icons::LAYOUT.to_string()) }

/// Dock facts of a `kdl:*` kind: a tool view; a deleted file's kind stays registered (its
/// open tabs show "widget removed") but the view launcher no longer offers it.
pub fn kind_traits(removed: bool) -> KindTraits {
    KindTraits { tool: true, hidden_from_launcher: removed, keywords: "kdl custom widget".into(), ..Default::default() }
}

/// One widget file.
#[derive(Clone, Debug)]
pub struct KdlFile {
    pub stem: String,
    pub path: PathBuf,
    /// Last successfully parsed version (kept across later parse errors).
    pub doc: Option<Rc<WidgetDoc>>,
    /// Current parse/read error, if the file on disk is broken.
    pub error: Option<String>,
    /// The file was deleted (the kind stays registered and shows a notice).
    pub removed: bool,
    /// Bumped on every visible change of this entry.
    pub version: u64,
    content_hash: Option<u64>,
}

struct SnapCache {
    key: (EntityId, u64, u64),
    value: Rc<Value>,
    hash: u64,
}

pub struct KdlLibrary {
    dir: PathBuf,
    files: BTreeMap<String, KdlFile>,
    next_version: u64,
    watcher: Option<notify::RecommendedWatcher>,
    watch_task: Option<Task<()>>,
    watch_error: Option<String>,
    snapshot: RefCell<Option<SnapCache>>,
    _quit: Option<Subscription>,
}

/// Global handle to the library.
pub struct GlobalKdlLibrary(pub Entity<KdlLibrary>);
impl Global for GlobalKdlLibrary {}

impl KdlLibrary {
    /// The installed library, if [`crate::register`] ran.
    pub fn try_global(cx: &App) -> Option<Entity<KdlLibrary>> { cx.try_global::<GlobalKdlLibrary>().map(|g| g.0.clone()) }

    /// Create a library on `dir` (created if missing). `watch` starts the
    /// file watcher; without it, call [`KdlLibrary::rescan`] yourself.
    pub fn new(dir: PathBuf, watch: bool, cx: &mut Context<Self>) -> Self {
        if let Err(e) = std::fs::create_dir_all(&dir) {
            tracing::warn!("kdl widgets: cannot create {}: {e}", dir.display());
        }
        let mut this = Self {
            dir,
            files: BTreeMap::new(),
            next_version: 1,
            watcher: None,
            watch_task: None,
            watch_error: None,
            snapshot: RefCell::new(None),
            _quit: None,
        };
        // Drop the watcher (and end its thread) when the app quits.
        this._quit = Some(cx.on_app_quit(|this: &mut Self, _cx| {
            this.stop_watching();
            async {}
        }));
        if watch {
            this.start_watching(cx);
        }
        this.rescan(cx);
        this
    }

    pub fn dir(&self) -> &Path { &self.dir }

    pub fn files(&self) -> impl Iterator<Item = &KdlFile> { self.files.values() }

    pub fn file(&self, stem: &str) -> Option<&KdlFile> { self.files.get(stem) }

    /// Whether the file watcher is running.
    pub fn is_watching(&self) -> bool { self.watcher.is_some() }

    /// Why the watcher could not start, if it couldn't.
    pub fn watch_error(&self) -> Option<&str> { self.watch_error.as_deref() }

    /// Start (or restart) the debounced watcher on the widgets dir.
    pub fn start_watching(&mut self, cx: &mut Context<Self>) {
        self.stop_watching();
        let (tx, mut rx) = mpsc::unbounded::<()>();
        let handler = move |res: notify::Result<notify::Event>| match res {
            Ok(ev) if matches!(ev.kind, EventKind::Access(_)) => {}
            Ok(_) => {
                let _ = tx.unbounded_send(());
            }
            Err(e) => tracing::debug!("kdl widgets watcher: {e}"),
        };
        let mut watcher = match notify::recommended_watcher(handler) {
            Ok(w) => w,
            Err(e) => {
                self.watch_error = Some(e.to_string());
                tracing::warn!("kdl widgets: cannot create a file watcher: {e}");
                return;
            }
        };
        if let Err(e) = watcher.watch(&self.dir, RecursiveMode::NonRecursive) {
            self.watch_error = Some(e.to_string());
            tracing::warn!("kdl widgets: cannot watch {}: {e}", self.dir.display());
            return;
        }
        self.watch_error = None;
        self.watcher = Some(watcher);
        self.watch_task = Some(cx.spawn(async move |this, cx| {
            while rx.next().await.is_some() {
                // Trailing debounce: wait until events stop for DEBOUNCE
                // (bounded, so a constantly-touched dir still refreshes).
                for _ in 0..10 {
                    cx.background_executor().timer(DEBOUNCE).await;
                    let mut more = false;
                    while rx.try_recv().is_ok() {
                        more = true;
                    }
                    if !more {
                        break;
                    }
                }
                if this.update(cx, |lib, cx| lib.rescan(cx)).is_err() {
                    break;
                }
            }
        }));
    }

    /// Drop the watcher (its thread ends) and the debounce task.
    pub fn stop_watching(&mut self) {
        self.watcher = None;
        self.watch_task = None;
    }

    /// Re-read the dir; re-parse files whose content changed. Returns whether
    /// anything visible changed (observers are notified then).
    pub fn rescan(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.dir.is_dir() {
            if let Err(e) = std::fs::create_dir_all(&self.dir) {
                tracing::warn!("kdl widgets: cannot create {}: {e}", self.dir.display());
            } else if self.watcher.is_some() {
                // The watched dir was replaced: watch the new one.
                self.start_watching(cx);
            }
        }
        let found = scan_dir(&self.dir);
        let mut changed = false;
        let mut new_stems = Vec::new();
        for (stem, (path, content)) in &found {
            let hash = Some(match content {
                Ok(t) => hash_str(t),
                Err(e) => hash_str(e) ^ 1,
            });
            if let Some(f) = self.files.get(stem)
                && !f.removed
                && f.content_hash.is_some()
                && f.content_hash == hash
            {
                continue;
            }
            let version = self.next_version;
            self.next_version += 1;
            let entry = self.files.entry(stem.clone()).or_insert_with(|| {
                new_stems.push(stem.clone());
                KdlFile {
                    stem: stem.clone(),
                    path: path.clone(),
                    doc: None,
                    error: None,
                    removed: false,
                    version,
                    content_hash: None,
                }
            });
            entry.path = path.clone();
            entry.removed = false;
            entry.version = version;
            entry.content_hash = hash;
            match content {
                Ok(text) => match parse_widget(text) {
                    Ok(doc) => {
                        entry.doc = Some(Rc::new(doc));
                        entry.error = None;
                    }
                    Err(e) => {
                        tracing::info!("kdl widget {stem}: {e}");
                        entry.error = Some(e.to_string());
                    }
                },
                Err(e) => entry.error = Some(e.clone()),
            }
            changed = true;
        }
        for (stem, f) in self.files.iter_mut() {
            if !f.removed && !found.contains_key(stem) {
                f.removed = true;
                f.content_hash = None;
                f.version = self.next_version;
                self.next_version += 1;
                changed = true;
            }
        }
        for stem in new_stems {
            let kind = kind_of(&stem);
            let s = stem.clone();
            cx.default_global::<WidgetRegistry>().register(kind, stem, move |_state, window, cx| {
                let s = s.clone();
                AnyWidget::new(cx.new(|cx| KdlWidget::new(s, window, cx)))
            });
        }
        if changed {
            self.declare_kinds(cx);
            cx.notify();
        }
        changed
    }

    /// Keep each kind's registry glyph and traits in step with its file, so hidden
    /// (dormant) tabs and the view launcher show the file's current icon, and a removed
    /// file is no longer offered. Runs only after a visible change.
    fn declare_kinds(&self, cx: &mut App) {
        let reg = cx.default_global::<WidgetRegistry>();
        for f in self.files.values() {
            let kind = kind_of(&f.stem);
            let icon = icon_of(f.doc.as_deref());
            if reg.icon(&kind).as_deref() != Some(icon.as_str()) {
                reg.set_icon(kind.clone(), icon);
            }
            let traits = kind_traits(f.removed);
            if reg.traits(&kind) != traits {
                reg.set_traits(kind, traits);
            }
        }
    }

    /// The snapshot of `store`, rebuilt only when the store's revision changed.
    pub fn snapshot(&self, store: &Entity<AppStore>, cx: &App) -> (Rc<Value>, u64) {
        let s = store.read(cx);
        let key = (store.entity_id(), s.revision, s.subzero.revision);
        let mut cache = self.snapshot.borrow_mut();
        if let Some(c) = cache.as_ref()
            && c.key == key
        {
            return (c.value.clone(), c.hash);
        }
        let value = build_snapshot(s, s.source_name());
        let hash = snapshot_hash(&value);
        let value = Rc::new(value);
        *cache = Some(SnapCache { key, value: value.clone(), hash });
        (value, hash)
    }
}

fn hash_str(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

type Scanned = BTreeMap<String, (PathBuf, Result<String, String>)>;

/// Visible `*.kdl` regular files directly in `dir` (hidden and temp files skipped).
fn scan_dir(dir: &Path) -> Scanned {
    let mut out = BTreeMap::new();
    let Ok(rd) = std::fs::read_dir(dir) else { return out };
    for entry in rd.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        if name.starts_with('.') || path.extension().and_then(|e| e.to_str()) != Some("kdl") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()).map(str::to_string) else { continue };
        if stem.is_empty() {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        if !meta.is_file() {
            continue;
        }
        let content = if meta.len() > MAX_FILE_BYTES {
            Err(format!("file is larger than {} KiB", MAX_FILE_BYTES / 1024))
        } else {
            std::fs::read(&path)
                .map_err(|e| format!("cannot read file: {e}"))
                .and_then(|b| String::from_utf8(b).map_err(|_| "file is not valid UTF-8".to_string()))
        };
        out.insert(stem, (path, content));
    }
    out
}
