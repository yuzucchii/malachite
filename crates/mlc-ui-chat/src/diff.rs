//! [`DiffWidget`]: branches + VCS log + colored unified diff of the selected changeset.
//!
//! The review view shows the selected commit above its changes (file headers
//! with fold, copy and counts). "Search commits" gives the whole inspector to a
//! searchable commit list. The pane header says the branch and what is listed, and
//! its menu has the view, the branches, changes-only, file stepping and folding.
//! Branches, log and diffs come from the [`AppStore`] (mock or mlcd alike);
//! a change released by storage upkeep shows [`UNAVAILABLE_TEXT`].

use std::cell::OnceCell;

use gpui::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, ElementId, Entity, Focusable, FontWeight, IntoElement,
    ListAlignment, ListOffset, ListState, MouseButton, Render, SharedString, Subscription, Task, Window, div, list,
    prelude::*, px,
};
use mlc_protocol::*;
use mlc_ui_kit::scroll::{AtStart, Edits};
use mlc_ui_kit::{
    Button, ButtonSize, DiffLineKind, IconButton, InputEvent, ListScrollExt as _, ScrollExt, Spinner, SyntaxSpan, TextInput, Tooltip, icons,
};
use mlc_ui_state::{AppStore, Surface, show_menu};
use mlc_ui_theme::{ActiveTheme, keys};
use mlc_ui_workspace::{KindTraits, MenuChoice, MenuGroup, Widget, WidgetAction, WidgetControls};
use serde_json::{Value, json};

use crate::inspector::*;
use crate::merge;
use crate::model::{self, DiffRow};
use crate::symbols::file_location;
mod body;
mod changes;
mod history;
mod select;
#[cfg(test)]
mod layout_tests;
#[cfg(test)]
mod scroll_tests;
#[cfg(test)]
mod select_tests;

/// Number of changesets fetched per log request.
pub const LOG_LIMIT: u32 = 100;
/// Diff lines rendered per file before eliding the rest.
pub const MAX_LINES_PER_FILE: usize = 4000;


/// Shown instead of a diff when the change is no longer available. Plain
/// words only: no recovery command, nothing about storage (docs/VCS_GC_PLAN.md §0).
pub const UNAVAILABLE_TEXT: &str = "This change is no longer available.";
const LOG_ROW_HEIGHT: f32 = 64.;
/// Debug selector of the line with the command that merges the shown branch.
pub const MERGE_SELECTOR: &str = "diff-merge";
/// Debug selector prefix of the commit rows: `"{COMMIT_SELECTOR}-{row}"` (tests only).
pub const COMMIT_SELECTOR: &str = "diff-commit";

/// Dock facts of the `"diff"` kind (see `mlc_ui_workspace::KindTraits`).
pub(crate) fn kind_traits() -> KindTraits {
    KindTraits { min_size: Some((336., 248.)), tool: true, keywords: "code changes review commits".into(), ..Default::default() }
}

fn commit_matches(cs: &ChangesetInfo, author: &str, terms: &[&str]) -> bool {
    let text = format!("{}\n{}\n{}\n{}", cs.message, cs.branch, author, cs.id).to_lowercase();
    terms.iter().all(|word| text.contains(*word))
}

#[derive(Default)]
struct FileSummary {
    starts: Vec<usize>,
    added: usize,
    removed: usize,
    max_line: u32,
}

impl FileSummary {
    fn from_rows(rows: &[DiffRow]) -> Self {
        let mut summary = Self::default();
        for (ix, row) in rows.iter().enumerate() {
            if let DiffRow::File { added, removed, .. } = row {
                summary.starts.push(ix);
                summary.added += added;
                summary.removed += removed;
            } else if let DiffRow::Line { old, new, .. } = row {
                summary.max_line = summary.max_line.max(old.unwrap_or(0)).max(new.unwrap_or(0));
            }
        }
        summary
    }

    /// Index (into `starts`) of the file `row` belongs to.
    fn file_of(&self, row: usize) -> Option<usize> {
        self.starts.partition_point(|&start| start <= row).checked_sub(1)
    }
}

/// A diff line as drawn: its source without the `+`/`-`/` ` marker, tabs
/// expanded, and the syntax spans over exactly that text (highlighted by the
/// file's extension the first time the line is drawn, never again).
#[derive(Default)]
struct DrawnLine {
    text: SharedString,
    spans: Vec<SyntaxSpan>,
}

pub struct DiffWidget {
    store: Entity<AppStore>,
    pinned: Option<CategoryId>,
    category: Option<CategoryId>,
    branches: Vec<BranchInfo>,
    branch: Option<String>,
    log: Vec<ChangesetInfo>,
    search: Entity<TextInput>,
    matching: Vec<usize>,
    history_open: bool,
    /// The pane of the frame being drawn is low (see [`frame`]).
    compact: bool,
    changes_only: bool,
    log_list: ListState,
    selected: Option<ChangesetId>,
    rows: Vec<DiffRow>,
    /// The raw patch of each file (same order as `summary.starts`), for the code menu.
    patches: Vec<SharedString>,
    /// Drawn diff lines by row index (filled lazily, see [`DrawnLine`]).
    drawn: Vec<OnceCell<DrawnLine>>,
    summary: FileSummary,
    folded: std::collections::HashSet<usize>,
    file_cursor: Option<usize>,
    visible_rows: Vec<usize>,
    diff_list: ListState,
    loading_log: bool,
    loading_diff: bool,
    /// The selected change is no longer available (released by automatic
    /// storage upkeep after its history window).
    unavailable: bool,
    error: Option<String>,
    /// Newest commit seen via events for the category (triggers a reload).
    seen_head: Option<ChangesetId>,
    log_task: Option<Task<()>>,
    diff_task: Option<Task<()>>,
    branches_task: Option<Task<()>>,
    /// `StoreState::meta_revision` last rendered (category name, authors).
    synced_meta: Option<u64>,
    /// The inspector's bounds, and the selected commit's row above the
    /// changes while it is drawn: keyboard menus open there.
    panel: BoundsCell,
    current_row: BoundsCell,
    _subscriptions: Vec<Subscription>,
}

impl DiffWidget {
    /// `{"category": "<id>"}` pins a category; otherwise follows the
    /// selection. `"branch"` and `"changeset"` (hex) restore the branch
    /// filter and the selected changeset, `"changes_only": true` hides context.
    pub fn new(state: Value, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);

        let search = cx.new(|cx| {
            TextInput::single_line(cx)
                .field("Search commit history")
                .bordered(false)
                .clear_on_submit(false)
                .placeholder("Commit, author, branch or hash")
        });
        let subs = vec![
            cx.subscribe(&search, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Changed) {
                    this.filter_log(Vec::new(), cx);
                    if !this.search.read(cx).is_empty() {
                        this.history_open = true;
                    }
                } else if this.selected.is_some() {
                    this.history_open = false;
                    cx.notify();
                }
            }),
            cx.observe(&store, |this, _, cx| this.sync(cx)),

        ];
        let mut this = Self {
            store,
            pinned: crate::parse_category(&state),
            category: None,
            branches: Vec::new(),
            branch: None,
            log: Vec::new(),
            search,
            matching: Vec::new(),
            history_open: false,
            compact: false,
            changes_only: state.get("changes_only").and_then(Value::as_bool).unwrap_or(false),
            log_list: ListState::new(0, ListAlignment::Top, px(96.)),
            selected: None,
            rows: Vec::new(),
            patches: Vec::new(),
            drawn: Vec::new(),
            summary: FileSummary::default(),
            folded: Default::default(),
            file_cursor: None,
            visible_rows: Vec::new(),
            diff_list: ListState::new(0, ListAlignment::Top, px(240.)),
            loading_log: false,
            loading_diff: false,
            unavailable: false,
            error: None,
            seen_head: None,
            log_task: None,
            diff_task: None,
            branches_task: None,
            synced_meta: None,
            panel: Default::default(),
            current_row: Default::default(),
            _subscriptions: subs,
        };
        this.sync(cx);
        if this.category.is_some() {
            let changeset = state.get("changeset").and_then(Value::as_str).and_then(ChangesetId::from_hex);
            match state.get("branch").and_then(Value::as_str).filter(|b| !b.is_empty()) {
                Some(branch) => {
                    this.set_branch(Some(branch.to_string()), cx);
                    this.selected = changeset;
                }
                // The log requested by `sync` keeps (and loads) it.
                None => this.selected = changeset,
            }
        }
        this
    }

    pub fn category(&self) -> Option<CategoryId> { self.category }

    pub fn selected_changeset(&self) -> Option<ChangesetId> { self.selected }

    /// Changesets of the current branch filter, newest first.
    pub fn log(&self) -> &[ChangesetInfo] { &self.log }

    pub fn branches(&self) -> &[BranchInfo] { &self.branches }

    /// Flattened diff rows of the selected changeset.
    pub fn diff_rows(&self) -> &[DiffRow] { &self.rows }

    /// Whether the selected change is no longer available ([`UNAVAILABLE_TEXT`]).
    pub fn is_unavailable(&self) -> bool { self.unavailable }

    /// Whether context lines are hidden ("Show changes only").
    pub fn changes_only(&self) -> bool { self.changes_only }

    /// Show only changed lines (`true`) or the surrounding code too.
    pub fn set_changes_only(&mut self, changes_only: bool, cx: &mut Context<Self>) {
        if changes_only != self.changes_only {
            self.toggle_context(cx);
        }
    }

    /// Whether the commit history (search + branch filter) fills the view.
    pub fn history_open(&self) -> bool { self.history_open }

    /// Show only `branch` (`None` = all branches).
    pub fn set_branch(&mut self, branch: Option<String>, cx: &mut Context<Self>) {
        if branch == self.branch {
            return;
        }
        self.branch = branch;
        self.selected = None;
        self.reload_log(cx);
        cx.notify();
    }

    /// Pin to a category (`None` = follow the selection).
    pub fn set_pinned_category(&mut self, category: Option<CategoryId>, cx: &mut Context<Self>) {
        self.pinned = category;
        self.sync(cx);
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        let (category, head, meta) = {
            let s = self.store.read(cx);
            let cat = crate::effective_category(s, self.pinned);
            let head = cat.and_then(|c| s.commits.get(&c)).and_then(|v| v.first()).map(|c| c.id);
            (cat, head, s.meta_revision)
        };
        if self.synced_meta.replace(meta) != Some(meta) {
            cx.notify();
        }
        if category != self.category {
            self.category = category;
            self.seen_head = head;
            self.branch = None;
            self.selected = None;
            self.branches.clear();
            self.log.clear();
            self.matching.clear();
            self.log_list.reset(0);
            self.loading_log = false;
            self.loading_diff = false;
            self.unavailable = false;
            self.error = None;
            self.set_rows(Vec::new(), Vec::new());
            self.refresh(cx);
        } else if head != self.seen_head {
            self.seen_head = head;
            self.refresh(cx);
        }
    }

    /// Reload branches and the log (keeps the selected changeset if still present).
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.reload_branches(cx);
        self.reload_log(cx);
    }

    fn reload_branches(&mut self, cx: &mut Context<Self>) {
        let Some(cat) = self.category else { return };
        let task = self.store.update(cx, |s, cx| s.branches(cat, cx));
        self.branches_task = Some(cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.category != Some(cat) {
                    return;
                }
                if let Ok(mut branches) = res {
                    branches.sort_by(|a, b| (a.name != "main", &a.name).cmp(&(b.name != "main", &b.name)));
                    this.branches = branches;
                    cx.notify();
                }
            });
        }));
    }

    fn reload_log(&mut self, cx: &mut Context<Self>) {
        let Some(cat) = self.category else { return };
        let branch = self.branch.clone();
        if self.selected.is_none() {
            self.log.clear();
            self.matching.clear();
            self.log_list.reset(0);
            self.set_rows(Vec::new(), Vec::new());
            self.loading_diff = false;
            self.unavailable = false;
        }
        self.loading_log = true;
        cx.notify();
        let task = self.store.update(cx, |s, cx| s.log(cat, branch.clone(), LOG_LIMIT, cx));
        self.log_task = Some(cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.category != Some(cat) || this.branch != branch {
                    return;
                }
                this.loading_log = false;
                match res {
                    Ok(log) => {
                        this.error = None;
                        let shown = this.matching.iter().map(|&ix| this.log[ix].id).collect();
                        this.log = log;
                        this.filter_log(shown, cx);
                    }
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            });
        }));
    }

    /// Apply the history search to the log. Keeps the selected changeset
    /// while it matches (loading its diff if a restored selection has none
    /// yet), else selects the first match.
    ///
    /// `shown`: the commits the list has, when it is only read again: then what is in view stays in view. A search, or the
    /// first commits of a project or branch, start at the top or at the selected commit.
    fn filter_log(&mut self, shown: Vec<ChangesetId>, cx: &mut Context<Self>) {
        let fresh = shown.is_empty();
        let query = self.search.read(cx).text().trim().to_lowercase();
        let terms = query.split_whitespace().collect::<Vec<_>>();
        let store = self.store.read(cx);
        self.matching = self
            .log
            .iter()
            .enumerate()
            .filter_map(|(ix, cs)| (terms.is_empty() || commit_matches(cs, &store.author_name(cs.author), &terms)).then_some(ix))
            .collect();
        let keep = self.matching.iter().position(|&ix| Some(self.log[ix].id) == self.selected);
        if fresh {
            self.log_list.reset_with_uniform_height(self.matching.len(), px(LOG_ROW_HEIGHT));
            if let Some(ix) = keep {
                self.log_list.scroll_to_reveal_item(ix);
            }
        } else {
            let now: Vec<_> = self.matching.iter().map(|&ix| self.log[ix].id).collect();
            Edits::between(&shown, &now, |id| *id).apply(&self.log_list, AtStart::ShowNew);
        }
        if let Some(ix) = keep {
            if self.rows.is_empty() && !self.loading_diff && !self.unavailable {
                self.select(self.log[self.matching[ix]].id, cx);
            }
        } else if let Some(&ix) = self.matching.first() {
            self.select(self.log[ix].id, cx);
        } else {
            self.diff_task = None;
            self.selected = None;
            self.loading_diff = false;
            self.unavailable = false;
            self.set_rows(Vec::new(), Vec::new());
        }
        cx.notify();
    }

    /// Select a changeset and load its diff.
    pub fn select(&mut self, id: ChangesetId, cx: &mut Context<Self>) {
        let Some(cat) = self.category else { return };
        if self.selected == Some(id) && !self.rows.is_empty() {
            return;
        }
        self.selected = Some(id);
        self.error = None;
        self.unavailable = false;
        self.set_rows(Vec::new(), Vec::new());
        self.loading_diff = true;
        cx.notify();
        let task = self.store.update(cx, |s, cx| s.diff_if_available(cat, id, cx));
        self.diff_task = Some(cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.category != Some(cat) || this.selected != Some(id) {
                    return;
                }
                this.loading_diff = false;
                match res {
                    Ok(Some(changes)) => {
                        let patches = changes.iter().map(|c| SharedString::from(c.diff.clone().unwrap_or_default())).collect();
                        this.set_rows(model::diff_rows(&changes, MAX_LINES_PER_FILE), patches);
                    }
                    Ok(None) => {
                        this.unavailable = true;
                        this.set_rows(Vec::new(), Vec::new());
                    }
                    Err(e) => {
                        this.error = Some(e);
                        this.set_rows(Vec::new(), Vec::new());
                    }
                }
                cx.notify();
            });
        }));
    }

    fn set_rows(&mut self, rows: Vec<DiffRow>, patches: Vec<SharedString>) {
        self.summary = FileSummary::from_rows(&rows);
        self.drawn = std::iter::repeat_with(OnceCell::new).take(rows.len()).collect();
        self.rows = rows;
        self.patches = patches;
        self.folded.clear();
        self.rebuild_rows();
    }

    fn rebuild_rows(&mut self) {
        self.file_cursor = None;
        self.visible_rows = changes::visible(&self.rows, &self.folded, self.changes_only);
        self.diff_list.reset(self.visible_rows.len());
    }

    /// Flip "changes only", keeping the file at the top of the view in place.
    fn toggle_context(&mut self, cx: &mut Context<Self>) {
        let top = self.diff_list.logical_scroll_top().item_ix;
        let file = self.visible_rows.get(top).and_then(|&row| self.summary.starts.iter().rev().find(|&&s| s <= row)).copied();
        self.changes_only = !self.changes_only;
        self.rebuild_rows();
        if let Some(ix) = file {
            self.jump_to(ix)
        }
        cx.notify();
    }

    fn jump_to(&mut self, row: usize) {
        if let Ok(item_ix) = self.visible_rows.binary_search(&row) {
            self.file_cursor = Some(row);
            self.diff_list.scroll_to(ListOffset { item_ix, offset_in_item: px(0.) });
        }
    }

    fn step_file(&mut self, next: bool, cx: &mut Context<Self>) {
        let top = self.diff_list.logical_scroll_top().item_ix;
        // The last files can share one viewport. Keep stepping from the
        // active header even if GPUI clamped the scroll before it.
        let row = self
            .file_cursor
            .filter(|start| {
                self.visible_rows
                    .binary_search(start)
                    .ok()
                    .is_some_and(|i| i >= top && self.diff_list.item_is_below_viewport(i) == Some(false))
            })
            .or_else(|| self.visible_rows.get(top).copied())
            .unwrap_or(0);
        let files = &self.summary.starts;
        let current = files.partition_point(|&start| start <= row).saturating_sub(1);
        if !files.is_empty() {
            let delta = if next { 1 } else { files.len() - 1 };
            self.jump_to(files[(current + delta) % files.len()]);
            cx.notify();
        }
    }
}

impl Widget for DiffWidget {
    fn kind(&self) -> SharedString { crate::DIFF_KIND.into() }

    fn title(&self, cx: &App) -> SharedString {
        self.pinned
            .and_then(|id| self.store.read(cx).category(id))
            .map(|cat| format!("Diff · {}", cat.name).into())
            .unwrap_or_else(|| "Diff".into())
    }

    fn icon(&self, _cx: &App) -> Option<SharedString> { Some(icons::DIFF.into()) }

    /// Pinned category, branch filter, selected changeset (unless it is the
    /// newest) and "changes only" (`null` when all are default) so the dock
    /// can drop and recreate the widget.
    fn save_state(&self, _cx: &App) -> Value {
        let mut state = serde_json::Map::new();
        if let Some(c) = self.pinned {
            state.insert("category".into(), json!(c.to_string()));
        }
        if let Some(b) = &self.branch {
            state.insert("branch".into(), json!(b));
        }
        if let Some(id) = self.selected.filter(|id| self.log.first().map(|c| c.id) != Some(*id)) {
            state.insert("changeset".into(), json!(id.to_hex()));
        }
        if self.changes_only {
            state.insert("changes_only".into(), json!(true));
        }
        if state.is_empty() { Value::Null } else { Value::Object(state) }
    }

    fn focus_handle(&self, cx: &App) -> Option<gpui::FocusHandle> { Some(self.search.focus_handle(cx)) }

    fn controls(this: &Entity<Self>, cx: &App) -> WidgetControls {
        let me = this.read(cx);
        let s = me.store.read(cx);
        let Some(project) = me.category.and_then(|id| s.category(id)) else { return WidgetControls::default() };
        let (history, files) = (me.history_open, me.summary.starts.len());
        let count = if history {
            Some(match (me.matching.len(), me.log.len()) {
                (1, 1) => "1 commit".to_owned(),
                (n, total) if n == total => format!("{n} commits"),
                (n, total) => format!("{n} of {total} commits"),
            })
        } else {
            let shown = format!("{} +{} −{}", if files == 1 { "1 file".to_owned() } else { format!("{files} files") }, me.summary.added, me.summary.removed);
            (files > 0).then_some(shown)
        };
        let mut context: Vec<String> = me.pinned.is_none().then(|| project.name.clone()).into_iter().chain(me.branch.clone()).chain(count).collect();
        if me.changes_only && !history {
            context.push("changed lines only".into());
        }

        let mut actions = vec![
            WidgetAction::new("diff-history", icons::SEARCH, "Search commits", WidgetControls::on(this, |this, window, cx| {
                let open = !this.history_open;
                this.show_history(open, window, cx)
            }))
            .keys(keys::label("secondary-f"))
            .selected(history),
        ];
        let step = |next: bool| WidgetControls::on(this, move |this: &mut Self, _, cx| this.step_file(next, cx));
        if !history && files > 1 {
            actions.push(WidgetAction::new("diff-next", icons::CARET_DOWN, "Next file", step(true)).keys(keys::label("alt-down")));
        }

        let view = |id: &'static str, label: &'static str, open: bool| {
            MenuChoice::choose(id, label, history == open, WidgetControls::on(this, move |this, window, cx| this.show_history(open, window, cx)))
        };
        let branch = |id: String, label: String, value: Option<String>| {
            let chosen = me.branch == value;
            MenuChoice::choose(id, label, chosen, WidgetControls::on(this, move |this, _, cx| this.set_branch(value.clone(), cx)))
        };
        let mut branches = vec![branch("diff-all-branches".into(), "All branches".into(), None)];
        branches.extend(me.branches.iter().map(|b| {
            let owner = b.owner.map(|id| format!(" · {}", s.author_name(Author::Agent(id)))).unwrap_or_default();
            branch(format!("diff-branch:{}", b.name), format!("{}{owner}", b.name), Some(b.name.clone()))
        }));
        let mut acts = Vec::new();
        if !history && files > 1 {
            acts.push(MenuChoice::act("diff-prev", icons::CARET_UP, "Previous file", step(false)).keys(keys::label("alt-up")));
            let folded = me.folded.len() == files;
            let (icon, label) = if folded { (icons::EXPAND_ALL, "Expand all files") } else { (icons::COLLAPSE_ALL, "Collapse all files") };
            acts.push(MenuChoice::act("diff-fold", icon, label, WidgetControls::on(this, move |this, _, cx| this.fold_all(!folded, cx))));
        }
        acts.push(MenuChoice::act("diff-refresh", icons::REFRESH, "Refresh", WidgetControls::on(this, |this, _, cx| this.refresh(cx))).disabled(me.loading_log));
        let only = MenuChoice::choose("diff-context", "Changed lines only", me.changes_only, WidgetControls::on(this, |this, _, cx| this.toggle_context(cx)));
        WidgetControls {
            context: (!context.is_empty()).then(|| context.join(" · ").into()),
            actions,
            menu: vec![
                MenuGroup::new("View", vec![view("diff-changes", "Changes of one commit", false), view("diff-commits", "All commits", true)]),
                MenuGroup::new("Show", vec![only]),
                MenuGroup::new("Branch", branches),
                MenuGroup::new("", acts),
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_search_allows_cross_field_terms_in_any_order() {
        let commit = ChangesetInfo {
            id: ChangesetId([0xab; 32]),
            parents: vec![],
            author: Author::Human,
            branch: "fix/CLI".into(),
            message: "Support JSON output".into(),
            created_ms: 0,
            files_changed: 2,
        };
        assert!(commit_matches(&commit, "Atlas", &["cli", "json", "abab", "atlas"]));
        assert!(!commit_matches(&commit, "Atlas", &["cli", "absent"]));
    }

    #[test]
    fn hiding_context_keeps_original_hunks_and_binary_notes() {
        let rows = model::diff_rows(
            &[
                FileChange {
                    path: "main.rs".into(),
                    kind: FileChangeKind::Modified,
                    diff: Some("@@ -2,2 +2,2 @@\n same\n-before\n+after\n".into()),
                },
                FileChange { path: "icon.png".into(), kind: FileChangeKind::Added, diff: None },
            ],
            0,
        );
        let mut folded = std::collections::HashSet::new();
        assert_eq!(changes::visible(&rows, &folded, true), [0, 1, 3, 4, 5, 6]);
        folded.insert(0);
        assert_eq!(changes::visible(&rows, &folded, true), [0, 5, 6]);
        folded.insert(5);
        assert_eq!(changes::visible(&rows, &folded, false), [0, 5]);
        folded.clear();
        assert_eq!(changes::visible(&rows, &folded, false).len(), rows.len());
    }

    #[test]
    fn suppresses_redundant_paths_only_outside_the_hunk() {
        let rows = model::diff_rows(
            &[FileChange {
                path: "main.rs".into(),
                kind: FileChangeKind::Modified,
                diff: Some("--- a/main.rs\n+++ b/main.rs\n@@ -1 +1 @@\n--- a/code\n+++ b/code\n".into()),
            }],
            0,
        );
        assert_eq!(changes::visible(&rows, &Default::default(), false), [0, 3, 4, 5]);
    }

    #[test]
    fn gutter_accounts_for_both_sides_of_a_hunk() {
        let rows = model::diff_rows(
            &[FileChange {
                path: "src/lib.rs".into(),
                kind: FileChangeKind::Modified,
                diff: Some("@@ -99999,2 +9,1 @@\n same\n-gone\n".into()),
            }],
            0,
        );
        assert_eq!(FileSummary::from_rows(&rows).max_line, 100_000);
    }

    #[test]
    fn file_offsets_and_totals_survive_truncation_and_binary_changes() {
        let changes = [
            FileChange {
                path: "src/lib.rs".into(),
                kind: FileChangeKind::Modified,
                diff: Some("@@ -1,1 +1,2 @@\n-old\n+new\n+extra\n".into()),
            },
            FileChange { path: "icon.png".into(), kind: FileChangeKind::Added, diff: None },
        ];
        let rows = model::diff_rows(&changes, 1);
        let summary = FileSummary::from_rows(&rows);
        assert_eq!(summary.starts, vec![0, 3]);
        assert_eq!((summary.added, summary.removed), (2, 1));
        // Every row knows its file (the code menu copies that file's patch).
        assert_eq!((0..rows.len()).map(|r| summary.file_of(r)).collect::<Vec<_>>(), [Some(0), Some(0), Some(0), Some(1), Some(1)]);
        assert_eq!(FileSummary::default().file_of(0), None);
    }

    #[test]
    fn drawn_lines_drop_the_marker_and_highlight_by_extension() {
        let rows = model::diff_rows(
            &[FileChange {
                path: "src/lib.rs".into(),
                kind: FileChangeKind::Modified,
                diff: Some("@@ -1,3 +1,3 @@\n fn keep() {}\n-\tlet x = 1; // old\n+let y = \"new\";\n".into()),
            }],
            0,
        );
        // Hunk headers stay as written and are never highlighted.
        let hunk = changes::drawn_line(&rows[1], "rs");
        assert_eq!(hunk.text.as_ref(), "@@ -1,3 +1,3 @@");
        assert!(hunk.spans.is_empty());
        let context = changes::drawn_line(&rows[2], "rs");
        assert_eq!(context.text.as_ref(), "fn keep() {}");
        assert!(context.spans.iter().any(|(r, tok)| &context.text[r.clone()] == "fn" && *tok == mlc_ui_kit::SyntaxToken::Keyword));
        // Tabs are expanded before highlighting, so the spans index the drawn text.
        let removed = changes::drawn_line(&rows[3], "rs");
        assert_eq!(removed.text.as_ref(), "    let x = 1; // old");
        assert!(removed.spans.iter().any(|(r, tok)| &removed.text[r.clone()] == "// old" && *tok == mlc_ui_kit::SyntaxToken::Comment));
        let added = changes::drawn_line(&rows[4], "rs");
        assert_eq!(added.text.as_ref(), "let y = \"new\";");
        assert!(added.spans.iter().any(|(r, tok)| &added.text[r.clone()] == "\"new\"" && *tok == mlc_ui_kit::SyntaxToken::String));
        // Unknown languages stay plain; empty lines draw one space.
        assert!(changes::drawn_line(&rows[4], "unknown-language").spans.is_empty());
        let blank = DiffRow::Line { text: "+".into(), kind: DiffLineKind::Added, old: None, new: Some(1) };
        assert_eq!(changes::drawn_line(&blank, "rs").text.as_ref(), " ");
    }
}
