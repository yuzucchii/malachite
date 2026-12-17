//! [`DiffWidget`]: branches + VCS log + colored unified diff of the selected changeset.

use gpui::{
    AnyElement, App, AppContext as _, Context, ElementId, Entity, FontWeight, IntoElement, ListAlignment, ListState, Render,
    SharedString, Subscription, Task, Window, div, list, prelude::*, px,
};
use mlc_protocol::*;
use mlc_ui_kit::{Badge, DiffLineKind, IconButton, Label, LabelColor, ListRow, Select, SelectEvent, SelectOption, Spinner, icons};
use mlc_ui_state::AppStore;
use mlc_ui_theme::ActiveTheme;
use mlc_ui_workspace::Widget;
use serde_json::{Value, json};

use crate::model::{self, DiffRow};

/// Number of changesets fetched per log request.
pub const LOG_LIMIT: u32 = 100;
/// Diff lines rendered per file before eliding the rest.
pub const MAX_LINES_PER_FILE: usize = 4000;

/// Branch selector value meaning "all branches / daemon default".
const ALL_BRANCHES: &str = "";

pub struct DiffWidget {
    store: Entity<AppStore>,
    pinned: Option<CategoryId>,
    category: Option<CategoryId>,
    branches: Vec<BranchInfo>,
    branch: Option<String>,
    branch_select: Entity<Select>,
    log: Vec<ChangesetInfo>,
    selected: Option<ChangesetId>,
    rows: Vec<DiffRow>,
    diff_list: ListState,
    loading_log: bool,
    loading_diff: bool,
    /// The selected changeset was garbage-collected (no longer in the VCS).
    collected: bool,
    error: Option<String>,
    /// Newest commit seen via events for the category (triggers a reload).
    seen_head: Option<ChangesetId>,
    log_task: Option<Task<()>>,
    diff_task: Option<Task<()>>,
    branches_task: Option<Task<()>>,
    /// `StoreState::meta_revision` last rendered (category name, authors).
    synced_meta: Option<u64>,
    _subscriptions: Vec<Subscription>,
}

impl DiffWidget {
    /// `{"category": "<id>"}` pins a category; otherwise follows the
    /// selection. `"branch"` and `"changeset"` (hex) restore the branch
    /// filter and the selected changeset.
    pub fn new(state: Value, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let branch_select = cx.new(|cx| {
            Select::new(vec![SelectOption::new(ALL_BRANCHES, "All branches")], cx).selected_index(Some(0)).placeholder("Branch")
        });
        let subs = vec![
            cx.observe(&store, |this, _, cx| this.sync(cx)),
            cx.subscribe(&branch_select, |this, _, ev: &SelectEvent, cx| {
                let SelectEvent::Changed(_, value) = ev;
                let branch = if value.as_ref() == ALL_BRANCHES { None } else { Some(value.to_string()) };
                if branch != this.branch {
                    this.branch = branch;
                    this.selected = None;
                    this.reload_log(cx);
                }
            }),
        ];
        let mut this = Self {
            store,
            pinned: crate::parse_category(&state),
            category: None,
            branches: Vec::new(),
            branch: None,
            branch_select,
            log: Vec::new(),
            selected: None,
            rows: Vec::new(),
            diff_list: ListState::new(0, ListAlignment::Top, px(800.)),
            loading_log: false,
            loading_diff: false,
            collected: false,
            error: None,
            seen_head: None,
            log_task: None,
            diff_task: None,
            branches_task: None,
            synced_meta: None,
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

    /// Show only `branch` (`None` = all branches).
    pub fn set_branch(&mut self, branch: Option<String>, cx: &mut Context<Self>) {
        if branch == self.branch {
            return;
        }
        let value = branch.clone().unwrap_or_default();
        self.branch_select.update(cx, |s, cx| {
            s.set_selected_value(&value, cx);
        });
        self.branch = branch;
        self.selected = None;
        self.reload_log(cx);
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
            self.set_rows(Vec::new());
            self.branch_select.update(cx, |s, cx| {
                s.set_options(vec![SelectOption::new(ALL_BRANCHES, "All branches")], cx);
                s.set_selected(Some(0), cx);
            });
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
                    let s = this.store.read(cx);
                    let mut options = vec![SelectOption::new(ALL_BRANCHES, "All branches")];
                    options.extend(branches.iter().map(|b| {
                        let mut o = SelectOption::new(b.name.clone(), b.name.clone());
                        if let Some(owner) = b.owner {
                            o = o.detail(s.author_name(Author::Agent(owner)));
                        }
                        o
                    }));
                    let current = this.branch.clone().unwrap_or_default();
                    this.branches = branches;
                    this.branch_select.update(cx, |sel, cx| {
                        sel.set_options(options, cx);
                        sel.set_selected_value(&current, cx);
                    });
                    cx.notify();
                }
            });
        }));
    }

    fn reload_log(&mut self, cx: &mut Context<Self>) {
        let Some(cat) = self.category else { return };
        let branch = self.branch.clone();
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
                        this.log = log;
                        let keep = this.selected.filter(|id| this.log.iter().any(|c| c.id == *id));
                        match keep {
                            // Restored selection (see `new`) whose diff is not loaded yet.
                            Some(id) if this.rows.is_empty() && !this.loading_diff => this.select(id, cx),
                            Some(_) => {}
                            None => {
                                this.selected = None;
                                if let Some(first) = this.log.first().map(|c| c.id) {
                                    this.select(first, cx);
                                } else {
                                    this.set_rows(Vec::new());
                                }
                            }
                        }
                    }
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            });
        }));
    }

    /// Select a changeset and load its diff.
    pub fn select(&mut self, id: ChangesetId, cx: &mut Context<Self>) {
        let Some(cat) = self.category else { return };
        if self.selected == Some(id) && !self.rows.is_empty() {
            return;
        }
        self.selected = Some(id);
        self.loading_diff = true;
        self.collected = false;
        cx.notify();
        let task = self.store.update(cx, |s, cx| s.diff_or_collected(cat, id, cx));
        self.diff_task = Some(cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.selected != Some(id) {
                    return;
                }
                this.loading_diff = false;
                match res {
                    Ok(Some(changes)) => this.set_rows(model::diff_rows(&changes, MAX_LINES_PER_FILE)),
                    Ok(None) => {
                        this.collected = true;
                        this.set_rows(Vec::new());
                    }
                    Err(e) => {
                        this.error = Some(e);
                        this.set_rows(Vec::new());
                    }
                }
                cx.notify();
            });
        }));
    }

    fn set_rows(&mut self, rows: Vec<DiffRow>) {
        self.diff_list.reset(rows.len());
        self.rows = rows;
    }

    fn render_diff_row(&mut self, ix: usize, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(row) = self.rows.get(ix) else { return div().into_any_element() };
        let t = cx.theme();
        let c = &t.colors;
        match row {
            DiffRow::File { path, kind, added, removed } => {
                let color = match kind {
                    FileChangeKind::Added => c.success,
                    FileChangeKind::Modified => c.info,
                    FileChangeKind::Removed => c.danger,
                    FileChangeKind::Conflicted => c.warning,
                };
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .w_full()
                    .h(px(30.))
                    .px(px(10.))
                    .when(ix > 0, |d| d.mt(px(8.)))
                    .bg(c.surface)
                    .border_t_1()
                    .border_b_1()
                    .border_color(c.border)
                    .child(Badge::new(model::file_change_label(*kind)).color(color))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(t.fonts.mono.clone())
                            .text_size(t.metrics.text_sm)
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(c.text)
                            .child(path.clone()),
                    )
                    .child(Label::new(format!("+{added}")).color(LabelColor::Success).small().mono())
                    .child(Label::new(format!("−{removed}")).color(LabelColor::Danger).small().mono())
                    .into_any_element()
            }
            DiffRow::Note(text) => div()
                .px(px(10.))
                .py(px(4.))
                .text_size(t.metrics.text_xs)
                .text_color(c.text_faint)
                .italic()
                .child(text.clone())
                .into_any_element(),
            DiffRow::Line { text, kind, old, new } => {
                let (bg, fg) = match kind {
                    DiffLineKind::Added => (Some(c.diff_added_bg), c.diff_added_text),
                    DiffLineKind::Removed => (Some(c.diff_removed_bg), c.diff_removed_text),
                    DiffLineKind::Hunk => (Some(c.accent_subtle), c.info),
                    DiffLineKind::Meta => (None, c.text_faint),
                    DiffLineKind::Context => (None, c.code_text),
                };
                let num = |n: &Option<u32>| n.map(|n| n.to_string()).unwrap_or_default();
                let text: SharedString = if text.is_empty() { " ".into() } else { text.replace('\t', "    ").into() };
                div()
                    .flex()
                    .w_full()
                    .min_w_0()
                    .font_family(t.fonts.mono.clone())
                    .text_size(t.metrics.text_sm)
                    .line_height(px(18.))
                    .when_some(bg, |d, bg| d.bg(bg))
                    .child(div().flex_none().w(px(40.)).pr(px(6.)).flex().justify_end().text_color(c.text_faint).child(num(old)))
                    .child(div().flex_none().w(px(40.)).pr(px(8.)).flex().justify_end().text_color(c.text_faint).child(num(new)))
                    .child(div().flex_1().min_w_0().pr(px(8.)).text_color(fg).child(text))
                    .into_any_element()
            }
        }
    }

    fn render_log(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let now = now_ms();
        let rows = self.log.iter().enumerate().map(|(ix, cs)| {
            let id = cs.id;
            let detail = format!("{} · {}f", model::relative_time(cs.created_ms, now), cs.files_changed);
            let msg = model::first_line(&cs.message).to_string();
            ListRow::custom(
                ElementId::named_usize("diff-log", ix),
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .min_w_0()
                    .child(div().flex_none().font_family(t.fonts.mono.clone()).text_size(t.metrics.text_xs).text_color(c.accent).child(cs.id.short()[..8].to_string()))
                    .child(div().flex_1().min_w_0().truncate().child(if msg.is_empty() { "(no message)".to_string() } else { msg })),
            )
            .icon(icons::COMMIT)
            .detail(detail)
            .height(px(26.))
            .selected(self.selected == Some(id))
            .on_click(cx.listener(move |this, _, _, cx| this.select(id, cx)))
        });
        div()
            .id("diff-log")
            .flex_none()
            .h(px(200.))
            .overflow_y_scroll()
            .px(px(6.))
            .py(px(4.))
            .border_b_1()
            .border_color(c.border)
            .when(self.log.is_empty(), |d| {
                d.child(
                    div().p(px(8.)).child(if self.loading_log {
                        Spinner::new("diff-log-spin").label("Loading log…").into_any_element()
                    } else {
                        Label::faint("No changesets yet.").small().into_any_element()
                    }),
                )
            })
            .children(rows)
            .into_any_element()
    }

    fn render_selected_header(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let cs = self.selected.and_then(|id| self.log.iter().find(|c| c.id == id))?;
        let t = cx.theme();
        let author = self.store.read(cx).author_name(cs.author);
        Some(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .gap(px(2.))
                .px(px(10.))
                .py(px(8.))
                .border_b_1()
                .border_color(t.colors.border)
                .child(Label::new(model::first_line(&cs.message).to_string()).bold().truncate())
                .child(
                    Label::faint(format!(
                        "{} · {} · {} · {}",
                        cs.id.short(),
                        author,
                        cs.branch,
                        model::clock_time(cs.created_ms)
                    ))
                    .small()
                    .mono()
                    .truncate(),
                )
                .into_any_element(),
        )
    }
}

impl Render for DiffWidget {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        let c = t.colors.clone();
        let header_h = t.metrics.header_height;
        let cat_name = self.category.and_then(|id| self.store.read(cx).category(id).map(|c| c.name.clone()));
        let Some(cat_name) = cat_name else {
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(c.background)
                .child(Label::faint("No project selected.").small())
                .into_any_element();
        };
        let diff_body: AnyElement = if self.loading_diff && self.rows.is_empty() {
            div().p(px(12.)).child(Spinner::new("diff-spin").label("Loading diff…")).into_any_element()
        } else if self.selected.is_none() {
            div().p(px(12.)).child(Label::faint("Select a changeset to see its diff.").small()).into_any_element()
        } else if self.collected {
            let id = self.selected.map(|s| s.to_string()).unwrap_or_default();
            div()
                .p(px(12.))
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(Label::new("Collected").small())
                .child(
                    Label::faint(format!(
                        "This changeset is no longer in the project's history (garbage-collected). \
                         Within 24 h of the collection it can be brought back with `mlc vcs gc <project> --recover {id}`."
                    ))
                    .small(),
                )
                .into_any_element()
        } else if self.rows.is_empty() {
            div().p(px(12.)).child(Label::faint("No file changes.").small()).into_any_element()
        } else {
            list(self.diff_list.clone(), cx.processor(|this, ix, window, cx| this.render_diff_row(ix, window, cx)))
                .flex_1()
                .w_full()
                .into_any_element()
        };
        let log = self.render_log(cx);
        let selected_header = self.render_selected_header(cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(c.background)
            .text_color(c.text)
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .h(header_h)
                    .px(px(10.))
                    .border_b_1()
                    .border_color(c.border)
                    .child(Label::new(icons::BRANCH).color(LabelColor::Muted))
                    .child(Label::new(cat_name).bold().truncate())
                    .child(div().flex_1())
                    .child(div().w(px(180.)).child(self.branch_select.clone()))
                    .child(
                        IconButton::new("diff-refresh", icons::REFRESH)
                            .tooltip("Refresh")
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    ),
            )
            .when_some(self.error.clone(), |d, e| {
                d.child(div().flex_none().px(px(10.)).py(px(4.)).bg(c.danger.opacity(0.1)).child(Label::new(e).color(LabelColor::Danger).small()))
            })
            .child(log)
            .children(selected_header)
            .child(div().flex_1().min_h_0().flex().flex_col().child(diff_body))
            .into_any_element()
    }
}

impl Widget for DiffWidget {
    fn kind(&self) -> SharedString { crate::DIFF_KIND.into() }

    fn title(&self, _cx: &App) -> SharedString { "Diff".into() }

    fn icon(&self, _cx: &App) -> Option<SharedString> { Some(icons::DIFF.into()) }

    /// Pinned category, branch filter and selected changeset (`null` when
    /// all are default) so the dock can drop and recreate the widget.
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
        if state.is_empty() { Value::Null } else { Value::Object(state) }
    }
}
