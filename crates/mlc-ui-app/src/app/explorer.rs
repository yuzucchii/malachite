//! The files widget (kind `files`): a project-scoped, read-only browser over
//! the project's files as the daemon's VCS holds them (`main`, or a branch
//! from the picker), G8. Tree with folders first, name filter and contents
//! search (`Grep`, on `main`), a highlighted preview with the file's outline,
//! and commands into the symbols / diff widgets and the terminal widget.
//!
//! Data comes from `AppStore::list_files` / `read_file` / `outline` and a quiet
//! `Grep`: errors show inline, an mlcd without `ListFiles` / `ReadFile` /
//! `Outline` gets a one-line note instead of the raw error (`StoreState::can`).
//! Shift+F10 / the Menu key open the selected row's menu under the row (the
//! panel's or the preview's without one). Saved state: `{"category": id}` pins
//! a project (no key: follow the selection), `"hidden"` shows dotfiles and a
//! pinned widget keeps its `"branch"`.
mod code;
mod select;
mod tree;

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    AnchoredPositionMode, AnyElement, App, Bounds, ClickEvent, ClipboardItem, Entity, FocusHandle, Focusable, FontWeight, KeyDownEvent,
    ListHorizontalSizingBehavior, MouseButton, MouseDownEvent, Pixels, Point, Role, ScrollStrategy, SharedString,
    Subscription, Task, UniformListScrollHandle, Window, anchored, deferred, div, point, prelude::*, px, uniform_list,
};
use mlc_protocol::files::{FileContents, FileEntry, MAX_READ_FILE_LIMIT};
use mlc_protocol::{CategoryId, ChangesetId, GrepHit, Request, Response, SymbolHit, SymbolKind};
use mlc_ui_chat::{DiffWidget, SymbolSearchWidget, effective_category};
use mlc_ui_kit::scroll::keep_top_row;
use mlc_ui_kit::{
    Button, ButtonSize, CopyButton, IconButton, InputEvent, ListScrollbar, Menu, Select, SelectEvent, SelectOption, TextInput,
    UniformListScrollExt as _, icons as ic,
};
use mlc_ui_kit::select::{SelectText, ground, unit};
use mlc_ui_state::{AppStore, ManageAction, Surface, is_unsupported, show_menu};
use mlc_ui_theme::{ActiveTheme as _, Control, keys};
use mlc_ui_workspace::{AnyWidget, Widget, WidgetRegistry};
use serde_json::{Value, json};

use super::MalachiteRoot;
use super::chrome::context_key;
use code::Code;
use tree::{Folder, Row, directory, first_child, name};

/// Most bytes a preview reads.
const PREVIEW_LIMIT: u64 = 256 * 1024;
/// Most contents-search hits.
const GREP_LIMIT: u32 = 200;
/// Typing pause before a contents search runs.
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(200);
const MAIN: &str = "main";
/// One-line notes for an mlcd without the file calls (instead of its raw
/// "unsupported request" error).
const NO_LIST_FILES: &str = "This mlcd cannot list project files. Update Malachite to browse files here.";
const NO_READ_FILE: &str = "This mlcd cannot read project files. Update Malachite to preview them.";
const NO_OUTLINE: &str = "This mlcd has no file outlines. Update Malachite to see them.";
/// Folders opened when a project's files first arrive.
const OPEN_FIRST: [&str; 2] = ["crates", "prisma"];

pub(super) fn register(cx: &mut App) {
    cx.default_global::<WidgetRegistry>().register("files", "Files", |state, _window, cx| {
        let store = AppStore::global(cx);
        AnyWidget::new(cx.new(|cx| Explorer::new(store, state, cx)))
    });
}

/// Case-insensitive literal pattern for the regex `Grep` (also used by the
/// simulated shell's `grep`).
pub(super) fn literal_pattern(query: &str) -> String {
    let mut pattern = String::from("(?i)");
    for c in query.chars() {
        if "\\.+*?()|[]{}^$#&-~".contains(c) {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern
}

/// Store data the widget shows: re-render only when it changes (G14).
#[derive(Clone, PartialEq)]
struct Synced {
    project: Option<(CategoryId, String)>,
    /// Newest commit of the shown branch: a new one reloads the listing.
    head: Option<ChangesetId>,
    supported: bool,
}

enum Listing {
    Idle,
    Loading,
    Ready,
    Failed(String),
}

#[derive(Default)]
struct Grep {
    query: String,
    hits: Vec<GrepHit>,
    loading: bool,
    error: Option<String>,
    task: Option<Task<()>>,
}

enum Body {
    Loading,
    Text(Arc<Code>),
    Binary(u64),
    Failed(String),
}

enum Outline {
    Loading,
    Ready(Vec<SymbolHit>),
    Failed(String),
}

struct Preview {
    path: String,
    /// 1-based line to show and mark (from a contents hit or the outline).
    line: Option<u32>,
    body: Body,
    /// Shown instead of the code while `Some`.
    outline: Option<Outline>,
    scroll: UniformListScrollHandle,
    outline_scroll: UniformListScrollHandle,
    _task: Option<Task<()>>,
}

/// What happened to the last "Copy contents" when it is worth saying (a cut
/// copy, a binary file, a failed read). Shown until dismissed, the next copy
/// or another project.
struct Notice {
    text: SharedString,
    error: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum MenuTarget {
    Row(usize),
    Preview,
    Panel,
}

pub(super) struct Explorer {
    store: Entity<AppStore>,
    pinned: Option<CategoryId>,
    project: Option<(CategoryId, String)>,
    /// `None` = `main`.
    branch: Option<String>,
    synced: Option<Synced>,
    listing: Listing,
    files: Vec<FileEntry>,
    tree: Folder,
    expanded: HashSet<String>,
    open_first: bool,
    show_hidden: bool,
    contents: bool,
    searching: bool,
    search: Entity<TextInput>,
    rows: Vec<Row>,
    grep: Grep,
    scroll: UniformListScrollHandle,
    cursor: Option<usize>,
    preview: Option<Preview>,
    notice: Option<Notice>,
    menu: Option<(Point<Pixels>, MenuTarget)>,
    /// The panel's content, captured while it lays out: where a keyboard-opened
    /// menu goes when no row is selected.
    panel_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    branches: Entity<Select>,
    branch_count: usize,
    list_task: Option<Task<()>>,
    branches_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Explorer {
    fn new(store: Entity<AppStore>, state: Value, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| TextInput::single_line(cx).field("Find project files").placeholder("Find files").bordered(false).clear_on_submit(false));
        let branches = cx.new(|cx| Select::new(vec![SelectOption::new(MAIN, MAIN)], cx).selected_index(Some(0)).width(px(128.)));
        let subscriptions = vec![
            cx.observe(&store, |this, _, cx| this.sync(cx)),
            cx.subscribe(&search, |this, _, ev: &InputEvent, cx| match ev {
                InputEvent::Changed => this.filter(cx),
                InputEvent::Submit(_) => match this.cursor {
                    Some(i) if !this.grep.loading => this.open(i, cx),
                    _ if this.contents => this.schedule_grep(Duration::ZERO, cx),
                    _ => {}
                },
            }),
            cx.subscribe(&branches, |this, _, ev: &SelectEvent, cx| {
                let SelectEvent::Changed(_, value) = ev;
                this.set_branch((value.as_ref() != MAIN).then(|| value.to_string()), cx);
            }),
        ];
        let mut this = Explorer {
            store,
            pinned: state.get("category").and_then(Value::as_str).and_then(|s| s.parse().ok()),
            project: None,
            branch: state.get("branch").and_then(Value::as_str).filter(|b| *b != MAIN).map(str::to_owned),
            synced: None,
            listing: Listing::Idle,
            files: Vec::new(),
            tree: Folder::default(),
            expanded: HashSet::new(),
            open_first: true,
            show_hidden: state.get("hidden").and_then(Value::as_bool).unwrap_or(true),
            contents: false,
            searching: false,
            search,
            rows: Vec::new(),
            grep: Grep::default(),
            scroll: UniformListScrollHandle::new(),
            cursor: None,
            preview: None,
            notice: None,
            menu: None,
            panel_bounds: Rc::default(),
            branches,
            branch_count: 1,
            list_task: None,
            branches_task: None,
            _subscriptions: subscriptions,
        };
        this.sync(cx);
        this
    }

    fn category(&self) -> Option<CategoryId> { self.project.as_ref().map(|(id, _)| *id) }

    /// Follow the store: a new project resets the widget, a new head of the
    /// shown branch reloads the listing (and the preview).
    fn sync(&mut self, cx: &mut Context<Self>) {
        let (project, supported) = {
            let s = self.store.read(cx);
            if self.pinned.is_some_and(|id| !s.categories.is_empty() && s.category(id).is_none()) {
                self.pinned = None;
            }
            let project = effective_category(s, self.pinned).and_then(|id| s.category(id)).map(|p| (p.id, p.name.clone()));
            (project, s.can(ManageAction::ListFiles))
        };
        let first = self.synced.is_none();
        let moved = self.category() != project.as_ref().map(|(id, _)| *id);
        if moved && self.project.is_some() {
            // Another project (a restored branch survives the first load).
            self.branch = None;
        }
        let head = self.head(project.as_ref().map(|(id, _)| *id), cx);
        let next = Synced { project: project.clone(), head, supported };
        if self.synced.as_ref() == Some(&next) {
            return;
        }
        let previous = self.synced.replace(next);
        self.project = project;
        if first || moved {
            self.reset(cx);
        } else if previous.is_some_and(|p| p.head != head || (supported && !p.supported)) {
            self.load_files(cx);
            self.load_preview(cx);
        }
        cx.notify();
    }

    /// The newest commit the store has seen on the shown branch of `project`.
    fn head(&self, project: Option<CategoryId>, cx: &App) -> Option<ChangesetId> {
        let branch = self.branch.as_deref().unwrap_or(MAIN);
        let commits = self.store.read(cx).commits.get(&project?)?;
        commits.iter().find(|c| c.branch == branch).map(|c| c.id)
    }

    /// Another project: forget everything shown and load its files.
    fn reset(&mut self, cx: &mut Context<Self>) {
        self.files.clear();
        self.tree = Folder::default();
        self.expanded.clear();
        self.open_first = true;
        self.preview = None;
        self.notice = None;
        self.menu = None;
        self.searching = false;
        self.grep = Grep::default();
        self.rows.clear();
        self.cursor = None;
        self.branch_count = 1;
        self.search.update(cx, |s, cx| s.clear(cx));
        self.load_files(cx);
        self.load_branches(cx);
    }

    fn load_files(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.category() else {
            self.listing = Listing::Idle;
            return;
        };
        if !self.store.read(cx).can(ManageAction::ListFiles) {
            self.listing = Listing::Idle;
            self.list_task = None;
            return;
        }
        if self.files.is_empty() {
            self.listing = Listing::Loading;
        }
        let branch = self.branch.clone();
        let task = self.store.update(cx, |s, cx| s.list_files(id, branch.clone(), cx));
        self.list_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.category() != Some(id) || this.branch != branch {
                    return;
                }
                this.list_task = None;
                match result {
                    Ok(files) => this.set_files(files, cx),
                    Err(e) => {
                        this.listing = if is_unsupported(&e) { Listing::Idle } else { Listing::Failed(e) };
                        this.files.clear();
                        this.tree = Folder::default();
                        this.rebuild(cx);
                    }
                }
                cx.notify();
            });
        }));
    }

    fn set_files(&mut self, mut files: Vec<FileEntry>, cx: &mut Context<Self>) {
        files.sort_by(|a, b| a.path.cmp(&b.path));
        self.tree = Folder::build(&files);
        if std::mem::take(&mut self.open_first) {
            self.expanded.extend(OPEN_FIRST.iter().filter(|d| self.tree.dirs.contains_key(**d)).map(|d| d.to_string()));
        }
        self.files = files;
        self.listing = Listing::Ready;
        self.rebuild(cx);
    }

    /// The branch picker's choices (quiet: an mlcd without branches keeps `main`).
    fn load_branches(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.category() else { return };
        let call = self.store.read(cx).source().call(Request::Branches { category: id });
        self.branches_task = Some(cx.spawn(async move |this, cx| {
            let result = call.await;
            let _ = this.update(cx, |this, cx| {
                if this.category() != Some(id) {
                    return;
                }
                let mut names: Vec<String> = match result {
                    Ok(Response::Branches(branches)) => branches.into_iter().map(|b| b.name).filter(|n| n != MAIN).collect(),
                    _ => Vec::new(),
                };
                names.sort();
                this.branch_count = names.len() + 1;
                if this.branch.as_ref().is_some_and(|b| !names.contains(b)) {
                    this.set_branch(None, cx);
                }
                let options = std::iter::once(MAIN.to_owned()).chain(names).map(|n| SelectOption::new(n.clone(), n)).collect();
                let selected = this.branch.clone().unwrap_or_else(|| MAIN.to_owned());
                this.branches.update(cx, |select, cx| {
                    select.set_options(options, cx);
                    select.set_selected_value(&selected, cx);
                });
                this.branches_task = None;
                cx.notify();
            });
        }));
    }

    fn set_branch(&mut self, branch: Option<String>, cx: &mut Context<Self>) {
        if branch == self.branch {
            return;
        }
        self.branch = branch;
        let head = self.head(self.category(), cx);
        if let Some(synced) = self.synced.as_mut() {
            synced.head = head;
        }
        self.files.clear();
        self.tree = Folder::default();
        self.load_files(cx);
        if let Some(preview) = self.preview.as_mut() {
            preview.outline = None;
        }
        self.load_preview(cx);
        self.rebuild(cx);
        cx.notify();
    }

    /// Rows for the current query (tree, names or contents hits).
    fn compute_rows(&self, cx: &App) -> Vec<Row> {
        let query = self.search.read(cx).text().trim();
        if query.is_empty() {
            let mut rows = Vec::new();
            self.tree.rows("", &self.expanded, &self.files, self.show_hidden, &mut rows);
            rows
        } else if self.contents {
            tree::hit_rows(&self.grep.hits, self.show_hidden)
        } else {
            tree::search(&self.files, query, self.show_hidden)
        }
    }

    /// Recompute the rows, keeping the selected one.
    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let selected = self.cursor.and_then(|i| self.rows.get(i)).cloned();
        self.rows = self.compute_rows(cx);
        let searching = !self.search.read(cx).text().trim().is_empty();
        self.cursor = selected
            .and_then(|s| self.rows.iter().position(|r| r.path == s.path && r.hit == s.hit))
            .or_else(|| (searching && !self.rows.is_empty()).then_some(0));
    }

    /// The query or the search scope changed.
    fn filter(&mut self, cx: &mut Context<Self>) {
        self.preview = None;
        self.menu = None;
        let query = self.search.read(cx).text().trim().to_owned();
        if self.contents && !query.is_empty() {
            if query != self.grep.query {
                self.grep.hits.clear();
                self.schedule_grep(SEARCH_DEBOUNCE, cx);
            }
        } else {
            self.grep = Grep::default();
        }
        self.rows = self.compute_rows(cx);
        self.cursor = (!query.is_empty() && !self.rows.is_empty()).then_some(0);
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        cx.notify();
    }

    /// Search the project's contents for the query after `delay` (quiet: a
    /// failure shows in the list, not the status bar).
    fn schedule_grep(&mut self, delay: Duration, cx: &mut Context<Self>) {
        let Some(id) = self.category() else { return };
        let query = self.search.read(cx).text().trim().to_owned();
        if query.is_empty() {
            return;
        }
        self.grep.query = query.clone();
        self.grep.loading = true;
        self.grep.error = None;
        self.grep.task = Some(cx.spawn(async move |this, cx| {
            if !delay.is_zero() {
                cx.background_executor().timer(delay).await;
            }
            let request = Request::Grep { category: id, pattern: literal_pattern(&query), limit: GREP_LIMIT };
            let Ok(call) = this.update(cx, |this, cx| this.store.read(cx).source().call(request)) else { return };
            let result = call.await.and_then(|r| match r {
                Response::GrepHits(hits) => Ok(hits),
                other => Err(format!("unexpected response {other:?}")),
            });
            let _ = this.update(cx, |this, cx| {
                if this.grep.query != query || this.category() != Some(id) {
                    return;
                }
                this.grep.loading = false;
                this.grep.task = None;
                match result {
                    Ok(hits) => this.grep.hits = hits,
                    Err(e) => {
                        this.grep.hits.clear();
                        this.grep.error = Some(e);
                    }
                }
                this.rows = this.compute_rows(cx);
                this.cursor = (!this.rows.is_empty()).then_some(0);
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Enter on a row: preview a file, or open / close a folder.
    fn open(&mut self, i: usize, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(i).cloned() else { return };
        self.menu = None;
        self.cursor = Some(i);
        if row.file {
            self.open_preview(row.path, row.hit.map(|(line, _)| line), cx);
        } else {
            if row.expanded {
                self.expanded.remove(&row.path);
            } else {
                self.expanded.insert(row.path);
            }
            self.rebuild(cx);
            self.cursor = Some(i);
        }
        cx.notify();
    }

    fn open_preview(&mut self, path: String, line: Option<u32>, cx: &mut Context<Self>) {
        self.menu = None;
        self.preview = Some(Preview {
            path,
            line,
            body: Body::Loading,
            outline: None,
            scroll: UniformListScrollHandle::new(),
            outline_scroll: UniformListScrollHandle::new(),
            _task: None,
        });
        self.load_preview(cx);
        cx.notify();
    }

    /// (Re)read the previewed file from the shown branch. Read for the first time, it is shown at its line.
    fn load_preview(&mut self, cx: &mut Context<Self>) {
        let (Some(id), Some(preview)) = (self.category(), self.preview.as_mut()) else { return };
        let path = preview.path.clone();
        let branch = self.branch.clone();
        // What is shown now stays until this reading is there (a newer one takes its place).
        let shown = if let Body::Text(code) = &preview.body { Some(code.clone()) } else { None };
        let task = self.store.update(cx, |s, cx| s.read_file(id, path.clone(), branch, Some(PREVIEW_LIMIT), cx));
        preview._task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let mut changes = None;
            let body = match result {
                Ok(FileContents { text: Some(text), truncated, size, .. }) => {
                    let lang_path = path.clone();
                    let read = cx.background_spawn(async move {
                        let code = Code::new(&lang_path, text, truncated, size);
                        let changes = shown.map(|old| (old.lines.len(), old.changes(&code)));
                        (Arc::new(code), changes)
                    });
                    let code;
                    (code, changes) = read.await;
                    Body::Text(code)
                }
                Ok(FileContents { size, .. }) => Body::Binary(size),
                Err(e) if is_unsupported(&e) => Body::Failed(NO_READ_FILE.into()),
                Err(e) => Body::Failed(e),
            };
            let _ = this.update(cx, |this, cx| {
                let Some(preview) = this.preview.as_mut().filter(|p| p.path == path) else { return };
                match (changes, &body, preview.line) {
                    // The file was read again (somebody committed): the line at the top of the view stays there.
                    (Some((lines, changes)), ..) => keep_top_row(&preview.scroll, lines, |top| Some(changes.place(top))),
                    (None, Body::Text(_), Some(line)) => preview.scroll.scroll_to_item_strict(line.saturating_sub(1) as usize, ScrollStrategy::Center),
                    _ => {}
                }
                preview.body = body;
                preview._task = None;
                cx.notify();
            });
        }));
    }

    /// Show or hide the previewed file's outline (symbols on `main`).
    fn toggle_outline(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.category() else { return };
        let Some(preview) = self.preview.as_mut() else { return };
        if preview.outline.take().is_some() {
            cx.notify();
            return;
        }
        preview.outline = Some(Outline::Loading);
        let path = preview.path.clone();
        let task = self.store.update(cx, |s, cx| s.outline(id, path.clone(), cx));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let Some(preview) = this.preview.as_mut().filter(|p| p.path == path && p.outline.is_some()) else { return };
                preview.outline = Some(match result {
                    Ok(symbols) => Outline::Ready(symbols),
                    Err(e) if is_unsupported(&e) => Outline::Failed(NO_OUTLINE.into()),
                    Err(e) => Outline::Failed(format!("No outline: {e}")),
                });
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Show the previewed file at a 1-based line (from the outline).
    fn go_to_line(&mut self, line: u32, cx: &mut Context<Self>) {
        if let Some(preview) = self.preview.as_mut() {
            preview.outline = None;
            preview.line = Some(line);
            preview.scroll.scroll_to_item_strict(line.saturating_sub(1) as usize, ScrollStrategy::Center);
            cx.notify();
        }
    }

    fn close_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.preview = None;
        window.focus(&self.search.focus_handle(cx), cx);
        cx.notify();
    }

    /// Copy a file's whole text (read again: previews and rows may be cut), up
    /// to the daemon's bound of [`MAX_READ_FILE_LIMIT`]. A cut copy, a binary
    /// file or a failed read leaves a [`Notice`].
    fn copy_contents(&mut self, path: String, cx: &mut Context<Self>) {
        let Some(id) = self.category() else { return };
        self.notice = None;
        let task = self.store.update(cx, |s, cx| s.read_file(id, path.clone(), self.branch.clone(), Some(MAX_READ_FILE_LIMIT), cx));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let (text, error) = match result {
                    Ok(FileContents { text: Some(text), truncated, size, .. }) => {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        if !truncated {
                            return cx.notify();
                        }
                        (format!("Copied only the first {} of {path}: the file is {}.", mib(MAX_READ_FILE_LIMIT), mib(size)), false)
                    }
                    Ok(_) => (format!("{path} is a binary file: nothing was copied."), false),
                    Err(e) if is_unsupported(&e) => (NO_READ_FILE.to_owned(), true),
                    Err(e) => (format!("Could not copy {path}: {e}"), true),
                };
                // A late answer for a project no longer shown leaves no notice
                // there (another project clears it).
                if this.category() == Some(id) {
                    this.notice = Some(Notice { text: text.into(), error });
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The last copy's notice, with a dismiss button.
    fn notice_row(&self, cx: &Context<Self>) -> Option<gpui::Stateful<gpui::Div>> {
        let notice = self.notice.as_ref()?;
        let t = cx.theme();
        let c = &t.colors;
        Some(
            div()
                .id("files-notice")
                .role(if notice.error { Role::Alert } else { Role::Status })
                .flex()
                .flex_none()
                .items_center()
                .gap(px(6.))
                .text_size(t.metrics.text_xs)
                .text_color(if notice.error { c.danger } else { c.warning })
                .child(div().flex_1().min_w_0().child(mlc_ui_kit::select::words("text", notice.text.clone())))
                .child(tool("dismiss-notice", ic::CLOSE, "Dismiss").on_click(cx.listener(|this, _, _, cx| {
                    this.notice = None;
                    cx.notify();
                }))),
        )
    }

    /// The folder "Open in terminal" opens for the menu's subject (`None`: the
    /// item is off). The terminal runs in the project folder on disk, so a
    /// branch's files and folders are not offered: they may not be there.
    fn terminal_folder(&self, subject: Option<&(String, bool)>) -> Option<String> {
        match subject {
            None => Some(String::new()),
            Some(_) if self.branch.is_some() => None,
            Some((path, true)) => Some(directory(path).to_owned()),
            Some((path, false)) => Some(path.clone()),
        }
    }

    fn key(&mut self, ev: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        let key = ev.keystroke.key.as_str();
        let m = ev.keystroke.modifiers;
        if key == "escape" {
            if self.menu.take().is_some() {
            } else if let Some(preview) = self.preview.as_mut() {
                if preview.outline.take().is_none() {
                    self.close_preview(w, cx);
                }
            } else if self.searching {
                self.searching = false;
                self.search.update(cx, |s, cx| s.clear(cx));
            } else {
                return;
            }
        } else if m.secondary(cx) && m.alt && !m.shift && key == "c" {
            let path = match &self.preview {
                Some(preview) => Some(preview.path.clone()),
                None => self.cursor.and_then(|i| self.rows.get(i)).map(|r| r.path.clone()),
            };
            let Some(path) = path else { return };
            cx.write_to_clipboard(ClipboardItem::new_string(path));
            self.menu = None;
        } else if key == "enter"
            && let Some((_, MenuTarget::Row(index))) = self.menu
        {
            self.open(index, cx);
        } else if m.secondary(cx) && !m.alt && !m.shift && key == "f" {
            self.searching = true;
            self.menu = None;
            self.preview = None;
            w.focus(&self.search.focus_handle(cx), cx);
        } else if context_key(ev)
            && self.project.is_some()
            && (self.menu.is_some() || self.preview.is_some() || !self.rows.is_empty() || !self.searching)
        {
            // Shift+F10 / the Menu key: the preview's menu, the selected row's,
            // or the panel's (a search without results keeps the field's edit menu).
            if self.menu.is_none() {
                let target = match (&self.preview, self.cursor) {
                    (Some(_), _) => MenuTarget::Preview,
                    (None, Some(i)) if i < self.rows.len() => MenuTarget::Row(i),
                    _ => MenuTarget::Panel,
                };
                self.menu = Some((self.keyboard_anchor(target), target));
            }
        } else if self.menu.is_none() && self.preview.is_none() && !self.rows.is_empty() {
            let i = self.cursor.unwrap_or_default();
            match key {
                "enter" if !self.searching => self.open(i, cx),
                "up" | "down" | "home" | "end" if !self.searching || matches!(key, "up" | "down") => {
                    let next = match key {
                        "home" => 0,
                        "end" => self.rows.len() - 1,
                        "up" => i.saturating_sub(1),
                        _ if self.cursor.is_none() => 0,
                        _ => (i + 1).min(self.rows.len() - 1),
                    };
                    self.cursor = Some(next);
                    self.scroll.scroll_to_item(next, ScrollStrategy::Nearest);
                }
                "right" | "left" if !self.searching && self.cursor.is_some() => {
                    let row = &self.rows[i];
                    if !row.file && row.expanded == (key == "left") {
                        self.open(i, cx);
                    } else if key == "left"
                        && let Some((dir, _)) = row.path.rsplit_once('/')
                    {
                        self.cursor = self.rows.iter().position(|r| r.path == dir);
                        self.scroll.scroll_to_item(self.cursor.unwrap_or(0), ScrollStrategy::Nearest);
                    } else if key == "right"
                        && let Some(child) = first_child(&self.rows, i)
                    {
                        self.cursor = Some(child);
                        self.scroll.scroll_to_item(child, ScrollStrategy::Nearest);
                    }
                }
                _ => return,
            }
        } else {
            return;
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Where a menu opened from the keyboard goes: under the row (as the
    /// sidebar's rows do, kept inside the list), else just inside the panel.
    /// Never the pointer, which may be anywhere.
    fn keyboard_anchor(&self, target: MenuTarget) -> Point<Pixels> {
        let list = self.scroll.0.borrow().base_handle.clone();
        if let MenuTarget::Row(i) = target
            && let Some(row) = list.bounds_for_item(i)
        {
            let viewport = list.bounds();
            return point(row.left() + px(28.), (row.bottom() + list.offset().y).clamp(viewport.top(), viewport.bottom()));
        }
        match self.panel_bounds.get() {
            Some(panel) => point(panel.left() + px(12.), panel.top() + px(12.)),
            None => list.bounds().origin,
        }
    }
}

/// Run `f` on the window's root after the current update (the root owns the
/// dock and the terminal widget).
fn with_root(window: &mut Window, cx: &mut App, f: impl FnOnce(&mut MalachiteRoot, &mut Window, &mut Context<MalachiteRoot>) + 'static) {
    if let Some(Some(root)) = window.root::<MalachiteRoot>() {
        window.defer(cx, move |window, cx| root.update(cx, |root, cx| f(root, window, cx)));
    }
}

/// Show the symbols widget pinned to `category`, kept to `path`'s symbols.
fn show_symbols(category: CategoryId, path: String, window: &mut Window, cx: &mut App) {
    with_root(window, cx, move |root, window, cx| {
        root.inspect("symbols", category, window, cx);
        let state = json!({ "category": category.to_string() });
        let widget = {
            let dock = root.dock.read(cx);
            dock.find_tab_matching("symbols", &state, cx).and_then(|tab| dock.tab(tab)).and_then(|tab| tab.widget()).and_then(|w| w.downcast::<SymbolSearchWidget>())
        };
        if let Some(widget) = widget {
            widget.update(cx, |symbols, cx| symbols.set_file(Some(path), cx));
        }
    });
}

/// Show the diff widget pinned to `category` (on `branch` when not `main`).
fn show_changes(category: CategoryId, branch: Option<String>, window: &mut Window, cx: &mut App) {
    with_root(window, cx, move |root, window, cx| {
        root.inspect("diff", category, window, cx);
        let Some(branch) = branch else { return };
        let state = json!({ "category": category.to_string() });
        let widget = {
            let dock = root.dock.read(cx);
            dock.find_tab_matching("diff", &state, cx).and_then(|tab| dock.tab(tab)).and_then(|tab| tab.widget()).and_then(|w| w.downcast::<DiffWidget>())
        };
        if let Some(widget) = widget {
            widget.update(cx, |diff, cx| diff.set_branch(Some(branch), cx));
        }
    });
}

fn open_terminal(category: CategoryId, folder: String, window: &mut Window, cx: &mut App) {
    with_root(window, cx, move |root, window, cx| root.open_terminal(Some((category, folder)), window, cx));
}

impl Widget for Explorer {
    fn kind(&self) -> SharedString { "files".into() }

    fn title(&self, cx: &App) -> SharedString {
        self.pinned
            .and_then(|id| self.store.read(cx).category(id))
            .map(|p| format!("Files · {}", p.name).into())
            .unwrap_or_else(|| "Files".into())
    }

    fn icon(&self, _: &App) -> Option<SharedString> { Some(ic::FOLDER_OPEN.into()) }

    fn save_state(&self, _: &App) -> Value {
        let mut state = json!({ "hidden": self.show_hidden });
        if let Some(id) = self.pinned {
            state["category"] = json!(id.to_string());
            if let Some(branch) = &self.branch {
                state["branch"] = json!(branch);
            }
        }
        state
    }

    fn focus_handle(&self, cx: &App) -> Option<FocusHandle> { Some(self.search.focus_handle(cx)) }
}

fn glyph(icon: &'static str, size: f32) -> gpui::Div { div().flex_none().font_family(ic::FONT).text_size(px(size)).child(icon) }

fn tool(id: &'static str, icon: &'static str, tip: impl Into<SharedString>) -> IconButton { IconButton::new(id, icon).size(ButtonSize::Sm).tooltip(tip) }

/// A byte count in MiB: `8 MiB`, `12.5 MiB`.
fn mib(bytes: u64) -> String {
    let mib = bytes as f64 / (1024. * 1024.);
    if mib.fract() == 0. { format!("{mib} MiB") } else { format!("{mib:.1} MiB") }
}

fn symbol_kind(kind: SymbolKind) -> &'static str {
    match kind {
        SymbolKind::Module => "mod",
        SymbolKind::Function | SymbolKind::Method => "fn",
        SymbolKind::Struct => "struct",
        SymbolKind::Enum => "enum",
        SymbolKind::Trait => "trait",
        SymbolKind::Interface => "interface",
        SymbolKind::Class => "class",
        SymbolKind::Type => "type",
        SymbolKind::Constant => "const",
        SymbolKind::Variable => "var",
        SymbolKind::Macro => "macro",
        SymbolKind::Field => "field",
        _ => "",
    }
}

impl Explorer {
    fn row(&self, i: usize, cx: &Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let row = &self.rows[i];
        let selected = self.cursor == Some(i);
        let searching = !self.search.read(cx).text().trim().is_empty();
        let depth = if searching { 0 } else { row.path.matches('/').count() };
        let hover = c.hover;
        let parent = directory(&row.path);
        let mut label = div().min_w_0().flex_1().flex().flex_col().gap(px(2.)).child(
            div()
                .flex()
                .items_center()
                .min_w_0()
                .gap(px(8.))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(if selected { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                        .child(name(&row.path).to_owned()),
                )
                .when(searching && !parent.is_empty(), |d| {
                    d.child(div().flex_1().min_w_0().truncate().text_size(t.metrics.text_xs).text_color(c.text_muted).child(parent.to_owned()))
                }),
        );
        if let Some((line, text)) = &row.hit {
            label = label.child(
                div()
                    .truncate()
                    .font_family(t.fonts.mono.clone())
                    .text_size(t.metrics.text_xs)
                    .text_color(c.text_muted)
                    .child(format!("{line}  {text}")),
            );
        }
        div()
            .id(("file-row", i))
            .role(Role::Button)
            .aria_label(row.path.clone())
            .aria_selected(selected)
            .flex()
            .items_center()
            .w_full()
            .h(if row.hit.is_some() { t.metrics.text_base * 2. + px(28.) } else { t.metrics.text_base + px(21.) })
            .pl(px(10. + depth as f32 * 17.))
            .pr(px(mlc_ui_kit::panel::INSET))
            .gap(px(7.))
            .rounded(px(7.))
            .cursor_pointer()
            .text_color(c.text)
            .when(selected, |d| d.bg(c.selected))
            .when(!selected, |d| d.hover(move |s| s.bg(hover)))
            .when(!searching, |d| {
                d.child(div().w(px(11.)).flex_none().text_color(c.text_muted).when(!row.file, |d| {
                    d.child(glyph(if row.expanded { ic::CHEVRON_DOWN } else { ic::CHEVRON_RIGHT }, 12.))
                }))
            })
            .child(
                glyph(
                    if row.expanded {
                        ic::FOLDER_OPEN
                    } else if !row.file {
                        ic::FOLDER
                    } else {
                        ic::FILE
                    },
                    17.,
                )
                .text_color(if selected { c.text } else { c.text_muted }),
            )
            .child(label)
            .when(self.menu.is_none(), |row| {
                row.on_click(cx.listener(move |this, _, w, cx| {
                    w.focus(&this.search.focus_handle(cx), cx);
                    this.open(i, cx)
                }))
            })
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, ev: &MouseDownEvent, w, cx| {
                    cx.stop_propagation();
                    w.focus(&this.search.focus_handle(cx), cx);
                    this.cursor = Some(i);
                    this.menu = Some((ev.position, MenuTarget::Row(i)));
                    cx.notify();
                }),
            )
            .into_any_element()
    }

    /// The files menu: a row's actions, the preview's, or the panel's.
    fn menu(&self, pos: Point<Pixels>, target: MenuTarget, cx: &Context<Self>) -> gpui::Div {
        let close = |this: &mut Self, cx: &mut Context<Self>| {
            this.menu = None;
            cx.notify();
        };
        let mut menu = Menu::new("file-menu").min_width(px(220.)).on_dismiss(cx.listener(move |this, _, _, cx| close(this, cx)));
        let id = self.category();
        let copy_key = Some(SharedString::from(keys::label("secondary-alt-c")));
        // (path, is a file) of what the menu is about.
        let subject = match target {
            MenuTarget::Row(i) => self.rows.get(i).map(|r| (r.path.clone(), r.file)),
            MenuTarget::Preview => self.preview.as_ref().map(|p| (p.path.clone(), true)),
            MenuTarget::Panel => None,
        };
        if let MenuTarget::Row(i) = target
            && let Some(row) = self.rows.get(i)
        {
            let label = if row.file {
                "Preview file"
            } else if row.expanded {
                "Collapse folder"
            } else {
                "Expand folder"
            };
            menu = menu.item_with(
                Some(if row.file { ic::FILE } else { ic::FOLDER_OPEN }.into()),
                label,
                Some(keys::label("enter").into()),
                cx.listener(move |this, _, _, cx| this.open(i, cx)),
            );
        }
        if let Some((path, file)) = subject.clone() {
            let copied = path.clone();
            menu = menu.item_with(
                Some(ic::COPY.into()),
                "Copy relative path",
                copy_key,
                cx.listener(move |this, _, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()));
                    close(this, cx);
                }),
            );
            if file {
                let read = path.clone();
                menu = menu.item_with(
                    Some(ic::DOCUMENT.into()),
                    "Copy contents",
                    None,
                    cx.listener(move |this, _, _, cx| {
                        this.copy_contents(read.clone(), cx);
                        close(this, cx);
                    }),
                );
            }
            menu = menu.separator();
            if let (true, Some(id)) = (file, id) {
                let path = path.clone();
                menu = menu.item_with(
                    Some(ic::SYMBOL.into()),
                    "Show symbols",
                    None,
                    cx.listener(move |this, _, w, cx| {
                        close(this, cx);
                        show_symbols(id, path.clone(), w, cx);
                    }),
                );
            }
        } else {
            menu = menu
                .item_with(
                    Some(ic::COLLAPSE_ALL.into()),
                    "Collapse all",
                    None,
                    cx.listener(|this, _, _, cx| {
                        this.expanded.clear();
                        this.searching = false;
                        this.search.update(cx, |s, cx| s.set_text("", cx));
                        this.menu = None;
                        this.rebuild(cx);
                        cx.notify();
                    }),
                )
                .item_with(
                    Some(ic::EXPAND_ALL.into()),
                    "Expand all",
                    None,
                    cx.listener(|this, _, _, cx| {
                        this.expanded = tree::all_folders(&this.files);
                        this.searching = false;
                        this.search.update(cx, |s, cx| s.set_text("", cx));
                        this.menu = None;
                        this.rebuild(cx);
                        cx.notify();
                    }),
                )
                .item_with(
                    Some(ic::PROJECT_OPTIONS.into()),
                    if self.show_hidden { "Hide dotfiles" } else { "Show dotfiles" },
                    None,
                    cx.listener(|this, _, _, cx| {
                        this.show_hidden = !this.show_hidden;
                        this.menu = None;
                        this.rebuild(cx);
                        cx.notify();
                    }),
                )
                .item_with(
                    Some(ic::REFRESH.into()),
                    "Reload files",
                    None,
                    cx.listener(|this, _, _, cx| {
                        this.menu = None;
                        this.load_files(cx);
                        this.load_branches(cx);
                        cx.notify();
                    }),
                )
                .separator();
        }
        if let Some(id) = id {
            let branch = self.branch.clone();
            menu = menu.item_with(
                Some(ic::DIFF.into()),
                "Show changes",
                None,
                cx.listener(move |this, _, w, cx| {
                    close(this, cx);
                    show_changes(id, branch.clone(), w, cx);
                }),
            );
            menu = match self.terminal_folder(subject.as_ref()) {
                Some(folder) => menu.item_with(
                    Some(ic::TERMINAL.into()),
                    "Open in terminal",
                    None,
                    cx.listener(move |this, _, w, cx| {
                        close(this, cx);
                        open_terminal(id, folder.clone(), w, cx);
                    }),
                ),
                None => menu.disabled_item("Open in terminal (main only)"),
            };
        }
        div().absolute().child(mlc_ui_theme::backdrop(7, None)).child(
            deferred(anchored().position_mode(AnchoredPositionMode::Window).position(pos).snap_to_window_with_margin(px(10.)).child(menu))
                .priority(8),
        )
    }

    fn code_row(&self, ix: usize, cx: &Context<Self>) -> AnyElement {
        let Some(preview) = &self.preview else { return div().into_any_element() };
        let Body::Text(code) = &preview.body else { return div().into_any_element() };
        let Some((line, spans)) = code.line(ix) else { return div().into_any_element() };
        let t = cx.theme();
        let c = &t.colors;
        let marked = preview.line == Some(ix as u32 + 1);
        let digits = code.lines.len().max(1).ilog10() + 1;
        let gutter = (t.metrics.text_xs * (digits.max(2) as f32 * 0.64)).round() + px(16.);
        let text = SelectText::new(code.piece(ix, line))
            .styled(|text| text.with_highlights(spans.into_iter().map(|(r, token)| (r, mlc_ui_kit::highlight::token_style(token, t)))));
        let row = div()
            .flex()
            .w_full()
            .when(marked, |d| d.bg(c.accent_subtle))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .justify_end()
                    .w(gutter)
                    .pr(px(8.))
                    .border_r_1()
                    .border_color(c.border_strong)
                    .text_size(t.metrics.text_xs)
                    .text_color(if marked { c.accent } else { c.text_muted })
                    .child((ix + 1).to_string()),
            )
            .child(div().flex_none().pl(px(10.)).pr(px(12.)).whitespace_nowrap().text_color(c.code_text).child(text));
        unit(preview.unit_key(ix), ix, ground(row)).into_any_element()
    }

    fn outline_row(&self, ix: usize, cx: &Context<Self>) -> AnyElement {
        let Some(preview) = &self.preview else { return div().into_any_element() };
        let Some(Outline::Ready(symbols)) = &preview.outline else { return div().into_any_element() };
        let Some(symbol) = symbols.get(ix) else { return div().into_any_element() };
        let t = cx.theme();
        let c = &t.colors;
        let hover = c.hover;
        let line = symbol.line;
        let target = Surface::Symbol(symbol.name.clone(), format!("{}:{line}", symbol.path));
        div()
            .id(("outline-row", ix))
            .role(Role::Button)
            .aria_label(format!("{} line {line}", symbol.name))
            .flex()
            .items_center()
            .gap(px(8.))
            .w_full()
            .h(t.metrics.text_base + px(14.))
            .px(px(8.))
            .rounded(t.metrics.radius_sm)
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .child(div().flex_none().w(px(52.)).font_family(t.fonts.mono.clone()).text_size(t.metrics.text_xs).text_color(c.accent).child(symbol_kind(symbol.kind)))
            .child(div().flex_1().min_w_0().truncate().child(symbol.name.clone()))
            .when_some(symbol.scope.clone(), |d, scope| d.child(div().flex_none().max_w(px(120.)).truncate().text_size(t.metrics.text_xs).text_color(c.text_faint).child(scope)))
            .child(div().flex_none().text_size(t.metrics.text_xs).text_color(c.text_faint).child(line.to_string()))
            .on_click(cx.listener(move |this, _, _, cx| this.go_to_line(line, cx)))
            .on_mouse_down(MouseButton::Right, move |ev, w, cx| show_menu(target.clone(), ev.position, w, cx))
            .into_any_element()
    }

    fn render_preview(&self, preview: &Preview, cx: &Context<Self>) -> gpui::Div {
        let t = cx.theme();
        let c = &t.colors;
        let path = preview.path.clone();
        let hover = c.hover;
        let selected = c.selected;
        let on_branch = self.branch.is_some();
        let outline_supported = self.store.read(cx).can(ManageAction::Outline);
        let copy_key = keys::label("secondary-alt-c");
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.))
            .child(tool("back", ic::CHEVRON_LEFT, format!("Back to files · {}", keys::label("escape"))).on_click(cx.listener(|this, _, w, cx| this.close_preview(w, cx))))
            .child(
                div()
                    .id("copy-file-path")
                    .role(Role::Button)
                    .aria_label(format!("Copy relative path {path}"))
                    .focusable()
                    .tab_stop(true)
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .py(px(4.))
                    .px(px(6.))
                    .rounded(t.metrics.radius_sm)
                    .cursor_pointer()
                    .hover(move |d| d.bg(hover))
                    .focus_visible(move |d| d.bg(selected))
                    .tooltip(mlc_ui_kit::Tooltip::text(format!("Copy relative path · {copy_key}")))
                    .child(div().truncate().font_weight(FontWeight::SEMIBOLD).child(name(&path).to_owned()))
                    .when(!directory(&path).is_empty(), |d| {
                        d.child(div().text_color(c.text_muted).text_size(t.metrics.text_xs).truncate().child(directory(&path).to_owned()))
                    })
                    .on_click({
                        let path = path.clone();
                        move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(path.clone()))
                    }),
            )
            .child(
                tool(
                    "file-outline",
                    ic::SYMBOL,
                    if !outline_supported {
                        NO_OUTLINE
                    } else if on_branch {
                        "Outline covers main"
                    } else {
                        "Outline"
                    },
                )
                .selected(preview.outline.is_some())
                .disabled(on_branch || !outline_supported)
                .on_click(cx.listener(|this, _, _, cx| this.toggle_outline(cx))),
            )
            .when_some(match &preview.body {
                Body::Text(code) => Some(code.source.clone()),
                _ => None,
            }, |d, text| d.child(CopyButton::new("copy-file-contents", text).tooltip("Copy file contents")))
            .child(tool("file-actions", ic::MORE, "File actions").on_click(cx.listener(|this, ev: &ClickEvent, _, cx| {
                this.menu = Some((ev.position(), MenuTarget::Preview));
                cx.notify();
            })));
        let note = |text: String| div().flex_none().text_size(t.metrics.text_xs).text_color(c.text_muted).child(text);
        let mut notes = Vec::new();
        if let Some(branch) = &self.branch {
            notes.push(note(format!("On branch {branch}")));
        }
        if let Body::Text(code) = &preview.body
            && code.truncated
        {
            notes.push(note(format!("Showing the first {} KiB of {} KiB.", PREVIEW_LIMIT / 1024, code.size.div_ceil(1024))));
        }
        let notice = self.notice_row(cx);
        let message = |text: String, color| div().p(px(20.)).text_center().text_color(color).child(text);
        let body: AnyElement = match (&preview.outline, &preview.body) {
            (Some(Outline::Loading), _) => message("Loading the outline…".into(), c.text_muted).into_any_element(),
            (Some(Outline::Failed(e)), _) => message(e.clone(), c.text_muted).into_any_element(),
            (Some(Outline::Ready(symbols)), _) if symbols.is_empty() => message("No symbols in this file.".into(), c.text_muted).into_any_element(),
            (Some(Outline::Ready(symbols)), _) => div()
                .flex_1()
                .min_h_0()
                .child(
                    uniform_list("file-outline-list", symbols.len(), cx.processor(|this, range: std::ops::Range<usize>, _, cx| range.map(|ix| this.outline_row(ix, cx)).collect::<Vec<_>>()))
                        .guard_scroll(&preview.outline_scroll)
                        .with_decoration(ListScrollbar::new(cx.entity_id(), &preview.outline_scroll))
                        .size_full(),
                )
                .into_any_element(),
            (None, Body::Loading) => message("Loading…".into(), c.text_muted).into_any_element(),
            (None, Body::Failed(e)) => div().p(px(20.)).text_center().text_color(c.danger).child(mlc_ui_kit::select::words("file-error", e.clone())).into_any_element(),
            (None, Body::Binary(size)) => message(format!("Binary file ({size} bytes)."), c.text_muted).into_any_element(),
            (None, Body::Text(code)) => {
                let menu = Control::Code(code.source.clone(), false);
                div()
                    .id("file-code")
                    .flex_1()
                    .min_h_0()
                    .rounded(t.metrics.radius)
                    .border_1()
                    .border_color(c.border)
                    .bg(c.code_bg)
                    .overflow_hidden()
                    .font_family(t.fonts.mono.clone())
                    .font_weight(FontWeight::NORMAL)
                    .text_size(t.metrics.text_sm)
                    .line_height(t.metrics.text_sm + px(8.))
                    .on_mouse_down(MouseButton::Right, move |ev, w, cx| mlc_ui_theme::control_menu(menu.clone(), ev.position, w, cx))
                    .child(self.selectable_code(
                        &preview.scroll,
                        uniform_list("file-code-lines", code.lines.len(), cx.processor(|this, range: std::ops::Range<usize>, _, cx| range.map(|ix| this.code_row(ix, cx)).collect::<Vec<_>>()))
                            .guard_scroll(&preview.scroll)
                            .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
                            .with_width_from_item(Some(code.widest))
                            .with_decoration(ListScrollbar::new(cx.entity_id(), &preview.scroll))
                            .py(px(6.))
                            .size_full(),
                        cx,
                    ))
                    .into_any_element()
            }
        };
        div().flex().flex_col().flex_1().min_h_0().gap(px(8.)).child(header).children(notes).children(notice).child(body)
    }
}

impl Render for Explorer {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let c = &t.colors;
        let panel = self.panel_bounds.clone();
        let root = mlc_ui_kit::panel::body(cx)
            .on_children_prepainted(move |children, _, _| {
                // The menu layer is an empty absolute child: leave it out.
                panel.set(children.into_iter().filter(|b| b.size.width > px(0.) && b.size.height > px(0.)).reduce(|a, b| a.union(&b)))
            })
            .id("file-explorer")
            .capture_key_down(cx.listener(Self::key));
        let Some((_, project)) = &self.project else {
            return root
                .track_focus(&self.search.focus_handle(cx))
                .items_center()
                .justify_center()
                .text_color(c.text_muted)
                .child("Select a project to browse files.");
        };
        if let Some(preview) = &self.preview {
            return root
                .track_focus(&self.search.focus_handle(cx))
                .child(self.render_preview(preview, cx))
                .when_some(self.menu, |d, (pos, target)| d.child(self.menu(pos, target, cx)));
        }
        let root = if !self.searching {
            root.track_focus(&self.search.focus_handle(cx)).child(
                mlc_ui_kit::panel::context(project.clone(), cx)
                    .when(self.branch_count > 1, |d| d.child(div().flex_none().child(self.branches.clone())))
                    .child(tool("show-search", ic::SEARCH, format!("Search files · {}", keys::label("secondary-f"))).on_click(cx.listener(
                        |this, _, w, cx| {
                            this.searching = true;
                            w.focus(&this.search.focus_handle(cx), cx);
                            cx.notify();
                        },
                    )))
                    .child(tool("file-options", ic::MORE, "File options").on_click(cx.listener(|this, ev: &ClickEvent, w, cx| {
                        w.focus(&this.search.focus_handle(cx), cx);
                        this.menu = Some((ev.position(), MenuTarget::Panel));
                        cx.notify();
                    }))),
            )
        } else {
            root.child(
                mlc_ui_kit::panel::search(&self.search, w, cx)
                    .flex_none()
                    .child(
                        Button::subtle("file-scope", if self.contents { "Contents" } else { "Names" })
                            .size(ButtonSize::Sm)
                            .tooltip(if self.contents { "Search by name" } else { "Search file contents" })
                            .on_click(cx.listener(|this, _, w, cx| {
                                this.contents = !this.contents;
                                let contents = this.contents;
                                this.search.update(cx, |s, cx| s.set_placeholder(if contents { "Find text" } else { "Find files" }, cx));
                                this.grep = Grep::default();
                                this.filter(cx);
                                if this.contents {
                                    this.schedule_grep(Duration::ZERO, cx);
                                }
                                w.focus(&this.search.focus_handle(cx), cx);
                            })),
                    )
                    .child(tool("hide-search", ic::CLOSE, format!("Close search · {}", keys::label("escape"))).on_click(cx.listener(
                        |this, _, w, cx| {
                            this.searching = false;
                            this.search.update(cx, |s, cx| s.clear(cx));
                            w.focus(&this.search.focus_handle(cx), cx);
                            cx.notify();
                        },
                    ))),
            )
            .when(self.contents && self.branch.is_some(), |d| {
                d.child(div().flex_none().text_size(t.metrics.text_xs).text_color(c.text_muted).child("Contents search covers main."))
            })
        };
        let root = root.children(self.notice_row(cx));
        let query = self.search.read(cx).text().trim().to_owned();
        let supported = self.store.read(cx).can(ManageAction::ListFiles);
        let message: Option<(SharedString, bool)> = if !supported {
            Some((NO_LIST_FILES.into(), false))
        } else if let Listing::Failed(e) = &self.listing {
            Some((format!("Could not list files: {e}").into(), true))
        } else if self.rows.is_empty() {
            Some((
                if matches!(self.listing, Listing::Loading | Listing::Idle) && self.files.is_empty() {
                    "Loading files…".into()
                } else if self.files.is_empty() {
                    "This project has no files.".into()
                } else if query.is_empty() {
                    "Every file here is hidden. Show dotfiles from the options menu.".into()
                } else if !self.contents {
                    "No matching files. Try part of the name.".into()
                } else if self.grep.loading {
                    "Searching…".into()
                } else if let Some(e) = &self.grep.error {
                    format!("Search failed: {e}").into()
                } else {
                    "No matching lines. Try a shorter phrase.".into()
                },
                false,
            ))
        } else {
            None
        };
        root.when_some(message, |d, (text, failed)| {
            d.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(10.))
                    .p(px(20.))
                    .text_center()
                    .text_color(if failed { c.danger } else { c.text_muted })
                    .child(text)
                    .when(failed, |d| {
                        d.child(Button::subtle("retry-files", "Try again").size(ButtonSize::Sm).on_click(cx.listener(|this, _, _, cx| {
                            this.load_files(cx);
                            cx.notify();
                        })))
                    }),
            )
        })
        .when(!self.rows.is_empty() && supported, |d| {
            d.child(
                div().flex().flex_1().min_h_0().mx(px(-6.)).child(
                    uniform_list("file-list", self.rows.len(), cx.processor(|this, range: std::ops::Range<usize>, _, cx| range.map(|i| this.row(i, cx)).collect::<Vec<_>>()))
                        .guard_scroll(&self.scroll)
                        .with_decoration(ListScrollbar::new(cx.entity_id(), &self.scroll))
                        .size_full(),
                ),
            )
        })
        .when_some(self.menu, |d, (pos, target)| d.child(self.menu(pos, target, cx)))
    }
}

#[cfg(test)]
pub(super) mod tests;
