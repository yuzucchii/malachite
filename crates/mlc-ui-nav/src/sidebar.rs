//! `SidebarWidget`: project search and the category → channel / forum →
//! thread tree with presence and attention.

use crate::forms::DialogRequest;
use crate::keys;
use crate::overlay::{focus_forum, focused_forum, open_dialog, overlay_entity, toggle_palette};
use crate::palette::list_nav::popup_menu;
use crate::status::AgentActivity;
use crate::time::format_relative;
use crate::tree::{NavRow, RoomFlags, TreeOptions, flatten_projects};
use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, FocusHandle, Focusable, FontWeight, Hsla, MouseButton, Pixels, Point,
    ScrollStrategy, SharedString, Subscription, Task, UniformListScrollHandle, Window, div, px, uniform_list,
};
use mlc_protocol::*;
use mlc_ui_kit::layout::responsive;
use mlc_ui_kit::{Badge, Button, InputEvent, ListRow, Menu, TextInput, Tooltip, UniformListScrollExt, icons};
use mlc_ui_state::{AppStore, StoreState};
use mlc_ui_state::{Surface, show_menu};
use mlc_ui_theme::ActiveTheme;
use mlc_ui_workspace::{Widget, WidgetDrag, WidgetSnapshot};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::time::Duration;

/// Center icon outlines independently of the baseline and weight of nearby text.
fn glyph(icon: &'static str, size: f32) -> gpui::Div {
    div()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(px(size))
        .font_family(icons::FONT)
        .font_weight(FontWeight::NORMAL)
        .text_size(px(size))
        .line_height(px(size))
        .child(icon)
}

fn tooltips_enabled(cx: &App) -> bool {
    crate::active_dialog(cx).is_none() && !crate::is_palette_open(cx)
}

fn action(
    id: impl Into<gpui::ElementId>,
    icon: &'static str,
    label: impl Into<SharedString>,
    cx: &App,
) -> gpui::Stateful<gpui::Div> {
    let label: SharedString = label.into();
    let c = &cx.theme().colors;
    let (hover, text, focus) = (c.hover, c.text, c.focus);
    let size = if matches!(icon, icons::CHEVRON_DOWN | icons::CHEVRON_RIGHT) {
        14.
    } else {
        17.
    };
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(label.clone())
        .focusable()
        .tab_stop(true)
        .focus_visible(move |s| s.border_1().border_color(focus))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(px(ACTION_SIZE))
        .rounded(px(6.))
        .cursor_pointer()
        .text_color(c.text_muted)
        .hover(move |s| s.bg(hover).text_color(text))
        .when(tooltips_enabled(cx), |d| d.tooltip(Tooltip::text(label)))
        .child(glyph(icon, size))
}

struct OpenMenu {
    category: Option<CategoryId>,
    position: Point<Pixels>,
}

pub use mlc_ui_kit::ListScrollbar as ProjectScrollbar;
const GUTTER: f32 = mlc_ui_kit::panel::INSET;
const ACTION_SIZE: f32 = 26.;
const CHANNEL_INSET: f32 = 24.;
const THREAD_INSET: f32 = 44.;

/// Whether a tree this wide leaves out the relative times (larger text needs more room).
fn compact_tree(width: Pixels, base: Pixels) -> bool {
    width < px(268.) + (base - px(14.)).max(px(0.)) * 12.
}

/// All rows share the same label and status columns. The visible branch
/// connects posts to their forum even if the selected row has a background.
/// `icon_color` is a color the person chose for the icon: it replaces the selected row's accent,
/// but "needs approval" still turns the icon to the warning color.
fn tree_item(
    id: SharedString,
    title: String,
    icon: &'static str,
    icon_color: Option<Hsla>,
    is_post: bool,
    status: (bool, bool, u32),
    cx: &App,
) -> gpui::Stateful<gpui::Div> {
    let t = cx.theme();
    let c = &t.colors;
    let (focus, hover, text) = (c.focus, c.hover, c.text);
    let (selected, attention, unread) = status;
    let mut accessible = title.clone();
    if selected {
        accessible.push_str(", selected");
    }
    if attention {
        accessible.push_str(", needs approval");
    }
    if unread > 0 {
        accessible.push_str(&format!(", {unread} unread"));
    }
    let strong = selected || attention || unread > 0;

    let name = div()
        .id("nav-row-title")
        .flex_1()
        .min_w_0()
        .truncate()
        .when(tooltips_enabled(cx) && title.chars().count() > 14, |d| {
            d.tooltip(Tooltip::text(title.clone()))
        })
        .child(title);
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(accessible)
        .focusable()
        .tab_stop(true)
        .focus_visible(move |s| s.border_1().border_color(focus))
        .relative()
        .flex()
        .items_center()
        .w_full()
        .min_w_0()
        .h(if is_post {
            t.metrics.row_height - px(4.)
        } else {
            t.metrics.row_height
        })
        .pl(px(if is_post { THREAD_INSET } else { CHANNEL_INSET }))
        .pr(px(4.))
        .gap(px(8.))
        .rounded(t.metrics.radius_sm)
        .text_size(if is_post { t.metrics.text_sm } else { t.metrics.text_base })
        .text_color(if strong { text } else { c.text_muted })
        .when(strong, |d| d.font_weight(FontWeight::MEDIUM))
        .when(selected, |d| d.bg(c.selected))
        .when(!selected, |d| d.hover(move |s| s.bg(hover).text_color(text)))
        .cursor_pointer()
        .when(is_post, |d| {
            d.child(
                div()
                    .absolute()
                    // Over the gap between rows, so the branch is one line.
                    .top(px(-2.))
                    .bottom(px(-2.))
                    .left(px(CHANNEL_INSET + 8.))
                    .w(px(1.))
                    .bg(c.border_strong),
            )
        })
        // A post has no icon of its own: the branch line already says what it hangs from.
        .when(!icon.is_empty(), |d| {
            d.child(glyph(icon, 16.).text_color(if attention {
                c.warning
            } else if let Some(color) = icon_color {
                color
            } else if selected {
                c.text
            } else {
                c.text_faint
            }))
        })
        .child(name)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ProjectSort {
    #[default]
    Manual,
    Name,
    Newest,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ProjectFilter {
    #[default]
    All,
    Pinned,
    Live,
    Attention,
    Unread,
}

impl ProjectFilter {
    const ALL: [ProjectFilter; 5] = [Self::All, Self::Pinned, Self::Live, Self::Attention, Self::Unread];

    /// Name in the saved state.
    fn key(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Pinned => "pinned",
            Self::Live => "live",
            Self::Attention => "attention",
            Self::Unread => "unread",
        }
    }

    fn from_key(key: &str) -> Self {
        Self::ALL.into_iter().find(|f| f.key() == key).unwrap_or_default()
    }

    fn label(self) -> &'static str {
        match self {
            Self::All => "All projects",
            Self::Pinned => "Pinned projects",
            Self::Live => "Active agents",
            Self::Attention => "Needs approval",
            Self::Unread => "Unread",
        }
    }
}

fn projects<'a>(
    state: &'a StoreState,
    opts: &TreeOptions,
    pinned: &HashSet<CategoryId>,
    sort: ProjectSort,
    filter: ProjectFilter,
    query: &str,
) -> Vec<&'a Category> {
    let query = query.trim().to_lowercase().replace('\\', "/");
    let terms: Vec<_> = query.split_whitespace().collect();
    let matched: HashSet<CategoryId> = match filter {
        ProjectFilter::All => HashSet::new(),
        ProjectFilter::Pinned => pinned.clone(),
        ProjectFilter::Live => state
            .agents
            .values()
            .filter(|a| AgentActivity::of(&a.state).is_live())
            .map(|a| a.category)
            .collect(),
        ProjectFilter::Attention => state.permissions.values().map(|p| p.category).collect(),
        ProjectFilter::Unread => state
            .unread
            .iter()
            .filter(|(_, n)| **n > 0)
            .filter_map(|(room, _)| state.category_of_room(*room))
            .collect(),
    };
    let mut result: Vec<_> = state
        .categories
        .iter()
        .filter(|cat| filter == ProjectFilter::All || matched.contains(&cat.id))
        .filter(|cat| {
            if terms.is_empty() {
                return true;
            }
            let name = cat.name.to_lowercase();
            let root = std::cell::OnceCell::new();
            terms.iter().all(|term| {
                name.contains(*term)
                    || root
                        .get_or_init(|| cat.root.to_string_lossy().to_lowercase().replace('\\', "/"))
                        .contains(*term)
            })
        })
        .collect();
    match sort {
        ProjectSort::Manual => opts.sort("projects", &mut result, |cat| format!("cat-{}", cat.id)),
        ProjectSort::Name => result.sort_by_cached_key(|cat| cat.name.to_lowercase()),
        ProjectSort::Newest => result.sort_by_key(|cat| std::cmp::Reverse(cat.created_ms)),
    }
    // A stable partition keeps the chosen order in each group. Pinning never
    // mutates the saved manual order, so unpinning restores the old position.
    if !pinned.is_empty() && filter != ProjectFilter::Pinned {
        result.sort_by_key(|cat| !pinned.contains(&cat.id));
    }
    result
}

/// Immutable data shared by every visible-range request until navigation changes.
/// Scrolling, hover, relative-time ticks and panel resizes can reuse it.
struct ProjectTree {
    rows: Vec<NavRow>,
    count: usize,
    folded: bool,
}

/// Search traverses only projects, skipping their expanded channels and posts.
fn search_project(rows: &[NavRow], current: Option<CategoryId>, delta: isize) -> Option<(usize, CategoryId)> {
    let projects = || {
        rows.iter().enumerate().filter_map(|(index, row)| match row {
            NavRow::Category { id, .. } => Some((index, *id)),
            _ => None,
        })
    };
    if delta == 0 {
        return current
            .and_then(|id| projects().find(|(_, item)| id == *item))
            .or_else(|| projects().next());
    }
    let index = current
        .and_then(|id| projects().position(|(_, item)| id == item))
        .unwrap_or(0);
    let len = projects().count();
    if len == 0 {
        return None;
    }
    projects().nth((index as isize + delta).rem_euclid(len as isize) as usize)
}

/// Expanding the current project shouldn't take the user away from their conversation.
fn project_room(state: &StoreState, id: CategoryId) -> Option<Room> {
    state
        .selected_room
        .filter(|r| state.category_of_room(*r) == Some(id))
        .or_else(|| {
            state
                .channels_of(id)
                .iter()
                .filter(|ch| ch.kind == ChannelKind::Text)
                .min_by_key(|ch| ch.name != "general")
                .map(|ch| Room::channel(ch.id))
        })
}

pub struct SidebarWidget {
    tree: Option<std::rc::Rc<ProjectTree>>,
    store: Entity<AppStore>,
    opts: TreeOptions,
    pinned: HashSet<CategoryId>,
    search: Entity<TextInput>,
    search_cursor: Option<CategoryId>,
    sort: ProjectSort,
    filter: ProjectFilter,
    initialized: bool,
    selected_room: Option<Room>,
    reveal: Option<CategoryId>,
    reordering: bool,
    menu: Option<OpenMenu>,
    focus: FocusHandle,
    scroll: UniformListScrollHandle,
    _subs: Vec<Subscription>,
    _tick: Task<()>,
}

fn ids<T: std::str::FromStr + Eq + std::hash::Hash>(v: &Value, key: &str) -> HashSet<T> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|x| x.as_str()?.parse().ok()).collect())
        .unwrap_or_default()
}

fn ids_json<T: ToString>(set: &HashSet<T>) -> Value {
    let mut v: Vec<String> = set.iter().map(ToString::to_string).collect();
    v.sort();
    json!(v)
}

/// Restore [`TreeOptions`] from a sidebar `save_state` value.
pub fn tree_options_from_state(state: &Value) -> TreeOptions {
    TreeOptions {
        collapsed_categories: ids(state, "collapsed"),
        collapsed_forums: ids(state, "collapsed_forums"),
        expanded_forums: ids(state, "expanded_forums"),
        open_swarms: ids(state, "open_workflows"),
        order: state
            .get("order")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default(),
        ..TreeOptions::default()
    }
}

/// Inverse of [`tree_options_from_state`].
pub fn tree_options_to_state(opts: &TreeOptions) -> Value {
    json!({
        "order": opts.order,
        "collapsed": ids_json(&opts.collapsed_categories),
        "collapsed_forums": ids_json(&opts.collapsed_forums),
        "expanded_forums": ids_json(&opts.expanded_forums),
        "open_workflows": ids_json(&opts.open_swarms),
    })
}

/// Whether a saved state already holds the user's folds, so the first fold
/// (every project but the first collapsed) must not run again. An explicit
/// `folds_initialized` wins. Without it, a `collapsed` key means the state
/// was saved by a build from before the first fold existed: those builds
/// always wrote `collapsed`, even when empty, and never `folds_initialized`.
fn folds_initialized(state: &Value) -> bool {
    state
        .get("folds_initialized")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| state.get("collapsed").is_some())
}

/// Re-render periodically so relative times stay fresh.
pub(crate) fn tick<T: 'static>(cx: &mut Context<T>, every: Duration) -> Task<()> {
    cx.spawn(async move |this, cx| {
        loop {
            cx.background_executor().timer(every).await;
            if this.update(cx, |_, cx| cx.notify()).is_err() {
                break;
            }
        }
    })
}

impl SidebarWidget {
    pub fn new(state: Value, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let overlay = overlay_entity(cx);
        let me = cx.entity_id();
        let query = state.get("query").and_then(Value::as_str).unwrap_or_default().to_string();
        let search = cx.new(|cx| {
            TextInput::single_line(cx)
                .field("Search projects by name or path")
                .placeholder("Search projects…")
                .bordered(false)
                .with_text(query)
        });
        let subs = vec![
            // Everything the tree shows is navigation metadata: message deltas
            // don't rebuild it.
            crate::observe_swarms_with(&store, cx, |this, cx| this.sync_selection(cx)),
            cx.subscribe(&search, |this, _, ev: &InputEvent, cx| match ev {
                InputEvent::Changed => this.scroll_to_top(cx),
                InputEvent::Submit(_) => {
                    let matches = this.projects(cx);
                    let selected = matches
                        .iter()
                        .find(|p| Some(p.id) == this.search_cursor)
                        .or_else(|| matches.first());
                    if let Some(cat) = selected.map(|cat| cat.id) {
                        this.open_project(cat, cx);
                    }
                }
            }),
            cx.observe(&overlay, |_, _, cx| cx.notify()),
            cx.on_release(move |_, cx| {
                let ov = overlay_entity(cx);
                ov.update(cx, |o, _| o.release_fallback(me));
            }),
        ];
        let mut this = Self {
            tree: None,
            store,
            opts: tree_options_from_state(&state),
            pinned: ids(&state, "pinned_projects"),
            search,
            search_cursor: None,
            sort: match state.get("sort").and_then(Value::as_str) {
                Some("name") => ProjectSort::Name,
                Some("newest") => ProjectSort::Newest,
                _ => ProjectSort::Manual,
            },
            filter: state.get("filter").and_then(Value::as_str).map(ProjectFilter::from_key).unwrap_or_default(),
            initialized: folds_initialized(&state),
            selected_room: None,
            reveal: None,
            reordering: false,
            menu: None,
            focus: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            _subs: subs,
            _tick: tick(cx, Duration::from_secs(30)),
        };
        this.sync_selection(cx);
        this
    }

    pub fn tree_options(&self) -> &TreeOptions {
        &self.opts
    }

    pub fn is_pinned(&self, id: CategoryId) -> bool {
        self.pinned.contains(&id)
    }

    fn refresh_tree(&mut self, cx: &mut Context<Self>) {
        self.tree = None;
        cx.notify();
    }

    fn project_tree(&mut self, cx: &App) -> std::rc::Rc<ProjectTree> {
        if let Some(tree) = &self.tree {
            return tree.clone();
        }
        let list = self.projects(cx);
        let tree = std::rc::Rc::new(ProjectTree {
            count: list.len(),
            folded: list.iter().all(|cat| self.opts.collapsed_categories.contains(&cat.id)),
            rows: flatten_projects(self.store.read(cx), &self.opts, &list),
        });
        self.tree = Some(tree.clone());
        tree
    }

    pub fn toggle_pin(&mut self, id: CategoryId, cx: &mut Context<Self>) {
        self.refresh_tree(cx);
        if !self.pinned.remove(&id) {
            self.pinned.insert(id);
            if let Some(row) = self
                .project_tree(cx)
                .rows
                .iter()
                .position(|r| matches!(r, NavRow::Category { id: cat, .. } if *cat == id))
            {
                self.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
            }
        }
    }

    fn projects<'a>(&self, cx: &'a App) -> Vec<&'a Category> {
        projects(
            self.store.read(cx),
            &self.opts,
            &self.pinned,
            self.sort,
            self.filter,
            self.search.read(cx).text(),
        )
    }

    fn scroll_to_top(&mut self, cx: &mut Context<Self>) {
        self.search_cursor = None;
        self.scroll.scroll_to_item_strict(0, ScrollStrategy::Top);
        self.refresh_tree(cx);
    }

    fn sync_selection(&mut self, cx: &mut Context<Self>) {
        let state = self.store.read(cx);
        if !self.initialized && !state.categories.is_empty() {
            let initial = projects(state, &self.opts, &self.pinned, self.sort, ProjectFilter::All, "");
            self.opts.collapsed_categories.extend(initial.iter().skip(1).map(|c| c.id));
            self.initialized = true;
        }
        if let Some(room) = state.selected_room
            && self.selected_room != Some(room)
            && let Some(category) = state.category_of_room(room)
        {
            if focused_forum(cx).is_some_and(|id| id != room.channel) {
                focus_forum(None, cx);
            }
            self.selected_room = Some(room);
            self.opts.collapsed_categories.remove(&category);
            self.opts.collapsed_forums.remove(&room.channel);
            if !self.projects(cx).iter().any(|p| p.id == category) {
                self.filter = ProjectFilter::All;
                self.search.update(cx, |input, cx| input.set_text("", cx));
            }
            self.reveal = Some(category);
        } else if state.selected_room.is_none() {
            self.selected_room = None;
        }
        self.refresh_tree(cx);
    }

    /// All logical rows in the filtered tree. Only the viewport builds controls.
    pub fn rows(&self, cx: &App) -> Vec<NavRow> {
        let list = self.projects(cx);
        flatten_projects(self.store.read(cx), &self.opts, &list)
    }

    pub fn toggle_category(&mut self, id: CategoryId, cx: &mut Context<Self>) {
        if !self.opts.collapsed_categories.remove(&id) {
            self.opts.collapsed_categories.insert(id);
        }
        self.refresh_tree(cx);
    }

    pub fn toggle_forum(&mut self, id: ChannelId, cx: &mut Context<Self>) {
        if !self.opts.collapsed_forums.remove(&id) {
            self.opts.collapsed_forums.insert(id);
        }
        self.refresh_tree(cx);
    }

    /// List the agents of a workflow, or fold them into its row.
    pub fn toggle_swarm(&mut self, id: &str, cx: &mut Context<Self>) {
        if !self.opts.open_swarms.remove(id) {
            self.opts.open_swarms.insert(id.to_string());
        }
        self.refresh_tree(cx);
    }

    fn open_project(&mut self, id: CategoryId, cx: &mut Context<Self>) {
        self.opts.collapsed_categories.remove(&id);
        if let Some(room) = project_room(self.store.read(cx), id) {
            self.opts.collapsed_forums.remove(&room.channel);
            crate::palette::list_nav::open_room(&self.store, room, cx);
        } else {
            self.store.update(cx, |s, cx| {
                s.select_room(None, cx);
                s.select_category(Some(id), cx);
            });
        }
        self.reveal = Some(id);
        self.refresh_tree(cx);
    }

    /// Activate a row as if clicked.
    pub fn activate_row(&mut self, row: &NavRow, cx: &mut Context<Self>) {
        match row {
            NavRow::Category { id, collapsed, .. } => {
                if *collapsed {
                    self.open_project(*id, cx);
                } else {
                    self.toggle_category(*id, cx);
                }
            }
            NavRow::Channel { .. } | NavRow::Thread { .. } => {
                if let Some(room) = row.room() {
                    crate::palette::list_nav::open_room(&self.store, room, cx);
                }
            }
            NavRow::Forum { id, category, .. } => {
                let (id, category) = (*id, *category);
                self.opts.collapsed_forums.remove(&id);
                self.store.update(cx, |s, cx| {
                    if let Some(room) = s.selected_room
                        && (s.category_of_room(room) != Some(category) || room.thread.is_some() && room.channel != id)
                    {
                        s.select_room(None, cx);
                    }
                    s.select_category(Some(category), cx);
                });
                focus_forum(Some(id), cx);
                self.refresh_tree(cx);
            }
            NavRow::Swarm { id, .. } => self.toggle_swarm(id, cx),
            NavRow::MoreThreads { forum, .. } => {
                self.opts.expanded_forums.insert(*forum);
                self.refresh_tree(cx);
            }
            NavRow::EmptyCategory { category } => open_dialog(
                DialogRequest::NewChannel {
                    category: *category,
                    kind: ChannelKind::Text,
                },
                cx,
            ),
        }
    }

    fn open_menu(&mut self, category: CategoryId, position: Point<Pixels>, cx: &mut Context<Self>) {
        self.menu = Some(OpenMenu {
            category: Some(category),
            position,
        });
        cx.notify();
    }

    fn close_menu(&mut self, cx: &mut Context<Self>) {
        if self.menu.take().is_some() {
            cx.notify();
        }
    }

    fn new_agent(&mut self, cx: &mut Context<Self>) {
        let s = self.store.read(cx);
        let category = s.selected_room.and_then(|r| s.category_of_room(r)).or(s.selected_category);
        open_dialog(DialogRequest::SpawnAgent { category, forum: None }, cx);
    }

    // ───────────────────────────── rendering ─────────────────────────────

    fn render_header(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        let active = self.filter != ProjectFilter::All || self.sort != ProjectSort::Manual;
        div()
            .flex()
            .items_center()
            .gap(px(6.))
            .flex_none()
            .px(px(GUTTER))
            .pb(px(mlc_ui_kit::panel::GAP))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(crate::palette::list_nav::search(&self.search, window, cx)),
            )
            .child(
                action(
                    "nav-options",
                    icons::PROJECT_OPTIONS,
                    "Project actions, sorting and filters",
                    cx,
                )
                .when(active, |d| d.text_color(t.colors.text).bg(t.colors.accent_subtle))
                .on_click(cx.listener(|this, ev: &ClickEvent, _, cx| {
                    this.menu = Some(OpenMenu {
                        category: None,
                        position: ev.position(),
                    });
                    cx.notify();
                })),
            )
            .child(
                action("quick-project", icons::ADD_FOLDER, format!("Add project · {}", keys::label("secondary-shift-n")), cx).on_click(|_, _, cx| {
                    cx.stop_propagation();
                    open_dialog(DialogRequest::NewCategory, cx)
                }),
            )
    }

    fn room_end(key: &str, flags: &RoomFlags, time: Option<String>, compact: bool, cx: &App) -> Option<AnyElement> {
        let t = cx.theme();
        let mut parts: Vec<AnyElement> = Vec::new();
        // Give the title priority. Keep the time in the agent tooltip on crowded rows.
        if !compact
            && flags.agent.is_none()
            && !flags.attention
            && flags.unread == 0
            && let Some(time) = &time
        {
            parts.push(
                div()
                    .debug_selector(|| format!("nav-time-{key}"))
                    .text_size(t.metrics.text_xs)
                    .text_color(t.colors.text_faint)
                    .font_weight(FontWeight::NORMAL)
                    .child(time.clone())
                    .into_any_element(),
            );
        }
        if flags.attention {
            parts.push(
                glyph(icons::WARNING, 16.)
                    .id(SharedString::from(format!("approval-{key}")))
                    .aria_label("Needs approval")
                    .when(tooltips_enabled(cx), |d| d.tooltip(Tooltip::text("Needs approval")))
                    .text_color(t.colors.warning)
                    .into_any_element(),
            );
        }
        if flags.unread > 0 {
            parts.push(Badge::count(flags.unread as usize).into_any_element());
        }
        if let Some(a) = &flags.agent {
            let icon = match a.name.as_str() {
                "Atlas" => icons::ATLAS,
                "Quill" => icons::QUILL,
                "Bolt" => icons::BOLT,
                "Iris" => icons::IRIS,
                _ => icons::ROBOT,
            };
            let tint = match a.activity {
                AgentActivity::Error => t.colors.danger,
                AgentActivity::Stopped => t.colors.text_faint,
                _ => mlc_ui_theme::color_for(&a.name),
            };
            let mut description = format!("{} · {}", a.name, a.state_label);
            if let Some(time) = time {
                description.push_str(&format!(" · {time}"));
            }
            parts.push(
                div()
                    .id(SharedString::from(format!("presence-{key}")))
                    .aria_label(description.clone())
                    .when(tooltips_enabled(cx), |d| d.tooltip(Tooltip::text(description)))
                    .size(px(ACTION_SIZE))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(6.))
                    .when(a.activity.animated(), |d| d.bg(tint.opacity(0.12)))
                    .text_color(tint)
                    .child(glyph(icon, 16.))
                    .into_any_element(),
            );
        }
        (!parts.is_empty()).then(|| {
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(4.))
                .children(parts)
                .into_any_element()
        })
    }

    fn reposition(&mut self, group: &str, source: &str, key: &str, cx: &mut Context<Self>) -> bool {
        // Materialize the full order, including filtered and offscreen projects.
        if group == "projects" && self.sort != ProjectSort::Manual {
            let order = projects(
                self.store.read(cx),
                &self.opts,
                &HashSet::new(),
                self.sort,
                ProjectFilter::All,
                "",
            )
            .into_iter()
            .map(|cat| format!("cat-{}", cat.id))
            .collect();
            self.opts.order.insert(group.to_owned(), order);
            self.sort = ProjectSort::Manual;
        }
        self.opts.reposition(self.store.read(cx), group, source, key)
    }

    fn draggable_row(&self, index: usize, row: NavRow, now: Millis, compact: bool, cx: &mut Context<Self>) -> AnyElement {
        let Some(group) = row.group() else {
            return self.render_row(row, now, compact, cx);
        };
        let key = row.key();
        let (title, snapshot, target) = match &row {
            NavRow::Category { id, name, .. } => (
                name.clone(),
                WidgetSnapshot::new("agents", json!({"category":id.to_string()})),
                Surface::Project(*id),
            ),
            NavRow::Forum { id, name, .. } => (
                name.clone(),
                WidgetSnapshot::new("forum", json!({"forum":id.to_string()})),
                Surface::Forum(*id),
            ),
            _ => {
                let Some(room) = row.room() else {
                    return self.render_row(row, now, compact, cx);
                };
                (
                    self.store.read(cx).room_title(room),
                    WidgetSnapshot::new("chat", json!({"room":room})),
                    Surface::Room(room),
                )
            }
        };
        let disclosure = match row {
            NavRow::Category { collapsed, .. } | NavRow::Forum { collapsed, .. } => Some(collapsed),
            _ => None,
        };
        let drag = WidgetDrag::View {
            snapshot,
            title: title.into(),
            row: Some((group.clone(), key.clone(), index)),
        };
        let accent = cx.theme().colors.accent;
        let target_group = group.clone();
        let scroll = self.scroll.0.borrow().base_handle.clone();
        div()
            .id(SharedString::from(format!("drag-{key}")))
            .flex_none()
            .w_full()
            .child(self.render_row(row, now, compact, cx))
            .on_key_down(cx.listener(move |this, ev: &gpui::KeyDownEvent, w, cx| {
                let key = &ev.keystroke;
                if let Some(collapsed) = disclosure
                    && key.modifiers == Default::default()
                    && ((key.key == "left" && !collapsed) || (key.key == "right" && collapsed))
                {
                    match target {
                        Surface::Project(id) => this.toggle_category(id, cx),
                        Surface::Forum(id) => this.toggle_forum(id, cx),
                        _ => {}
                    }
                    cx.stop_propagation();
                    return;
                }
                if matches!(key.key.as_str(), "menu" | "contextmenu") || (key.modifiers.shift && key.key == "f10") {
                    show_menu(target.clone(), crate::palette::list_nav::scroll_anchor(&scroll, index), w, cx);
                }
            }))
            .on_drag(drag, WidgetDrag::preview)
            .drag_over::<WidgetDrag>(move |style, drag, _, _| {
                if let WidgetDrag::View {
                    row: Some((parent, _, from)),
                    ..
                } = drag
                    && parent == &target_group
                    && *from != index
                {
                    if *from < index {
                        style.border_b_2().border_color(accent)
                    } else {
                        style.border_t_2().border_color(accent)
                    }
                } else {
                    style
                }
            })
            // A row drop consumes the event in GPUI. Leave actual tab moves to the dock.
            .when(self.reordering, |d| {
                d.on_drop(cx.listener(move |this, drag: &WidgetDrag, _, cx| {
                    if let WidgetDrag::View {
                        row: Some((parent, source, _)),
                        ..
                    } = drag
                        && *parent == group
                        && source != &key
                        && this.reposition(&group, source, &key, cx)
                    {
                        this.refresh_tree(cx);
                    }
                }))
            })
            .into_any_element()
    }

    fn render_row(&self, row: NavRow, now: Millis, compact: bool, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme().clone();
        let active_forum = crate::overlay::active_forum(cx);
        let key = row.key();
        let row_for_click = row.clone();
        let click = cx.listener(move |this, _: &ClickEvent, _, cx| {
            this.close_menu(cx);
            this.activate_row(&row_for_click, cx);
        });
        match row {
            NavRow::Category {
                id,
                name,
                collapsed,
                attention,
                live_agents,
            } => {
                let selected = self.store.read(cx).selected_category == Some(id);
                let pinned = self.is_pinned(id);
                let (hover, text, focus) = (t.colors.hover, t.colors.text, t.colors.focus);
                let count = if live_agents == 1 {
                    "1 active agent".to_owned()
                } else {
                    format!("{live_agents} active agents")
                };
                div()
                    .id(SharedString::from(key))
                    .group("project-entry")
                    .role(gpui::Role::Button)
                    .aria_label(format!(
                        "{name} project, {count}{}, {}",
                        if pinned { ", pinned" } else { "" },
                        if collapsed { "collapsed" } else { "expanded" }
                    ))
                    .focusable()
                    .tab_stop(true)
                    .focus_visible(move |s| s.border_1().border_color(focus))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .h(t.metrics.row_height)
                    .pr(px(4.))
                    .rounded(t.metrics.radius_sm)
                    .cursor_pointer()
                    .text_size(t.metrics.text_base)
                    .font_weight(if selected || !collapsed {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(if selected || !collapsed { text } else { t.colors.text_muted })
                    .hover(move |s| s.bg(hover).text_color(text))
                    .child(
                        glyph(
                            if collapsed {
                                icons::CHEVRON_RIGHT
                            } else {
                                icons::CHEVRON_DOWN
                            },
                            12.,
                        )
                        .text_color(t.colors.text_faint),
                    )
                    .child(if pinned {
                        action(SharedString::from(format!("nav-unpin-{id}")), icons::PIN, "Unpin project", cx)
                            .text_color(t.colors.text_muted)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.toggle_pin(id, cx);
                            }))
                            .into_any_element()
                    } else {
                        glyph(if collapsed { icons::FOLDER } else { icons::FOLDER_OPEN }, 17.)
                            .size(px(ACTION_SIZE))
                            .text_color(if selected { text } else { t.colors.text_muted })
                            .into_any_element()
                    })
                    .child(
                        div()
                            .id("project-name")
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .when(tooltips_enabled(cx), |d| {
                                d.tooltip(Tooltip::with_meta(
                                    name.clone(),
                                    self.store
                                        .read(cx)
                                        .category(id)
                                        .map(|p| mlc_ui_state::local_path(&p.root).display().to_string())
                                        .unwrap_or_default(),
                                ))
                            })
                            .child(name),
                    )
                    .when(attention && collapsed, |d| {
                        d.child(glyph(icons::WARNING, 16.).text_color(t.colors.warning))
                    })
                    .when(live_agents > 0 && !collapsed, |d| {
                        d.child(
                            div()
                                .id(SharedString::from(format!("nav-agents-{id}")))
                                .when(tooltips_enabled(cx), |d| d.tooltip(Tooltip::text(count)))
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .h(px(ACTION_SIZE))
                                .px(px(4.))
                                .text_size(t.metrics.text_xs)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(t.colors.text_faint)
                                .child(glyph(icons::ROBOT, 16.))
                                .child(live_agents.to_string()),
                        )
                    })
                    .child(
                        action(
                            SharedString::from(format!("nav-cat-plus-{id}")),
                            icons::PLUS,
                            "Create in this project",
                            cx,
                        )
                        .when(collapsed, |d| {
                            d.opacity(0.)
                                .group_hover("project-entry", |s| s.opacity(1.))
                                .focus_visible(|s| s.opacity(1.))
                        })
                        .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            this.open_menu(id, ev.position(), cx)
                        })),
                    )
                    .on_click(click)
                    .on_mouse_down(MouseButton::Right, move |ev, w, cx| {
                        show_menu(Surface::Project(id), ev.position, w, cx)
                    })
                    .into_any_element()
            }
            NavRow::Channel {
                id,
                name,
                icon,
                icon_color,
                flags,
                ..
            } => tree_item(
                key.clone().into(),
                name,
                icons::channel_icon(icon.as_deref()),
                t.channel_color(icon_color.as_deref()),
                false,
                (flags.selected && active_forum.is_none(), flags.attention, flags.unread),
                cx,
            )
            .children(Self::room_end(&key, &flags, None, compact, cx))
            .on_click(click)
            .on_mouse_down(MouseButton::Right, move |ev, w, cx| {
                show_menu(Surface::Room(Room::channel(id)), ev.position, w, cx)
            })
            .into_any_element(),
            NavRow::Forum {
                id,
                name,
                collapsed,
                thread_count,
                unread,
                attention,
                contains_selection,
                ..
            } => {
                let focused = active_forum == Some(id);
                let end = div()
                    .flex()
                    .items_center()
                    .flex_none()
                    .gap(px(4.))
                    .when(collapsed && attention, |d| {
                        d.child(glyph(icons::WARNING, 16.).text_color(t.colors.warning))
                    })
                    .when(collapsed && unread > 0, |d| d.child(Badge::count(unread as usize)))
                    .child(
                        action(
                            SharedString::from(format!("nav-forum-fold-{id}")),
                            if collapsed {
                                icons::CHEVRON_RIGHT
                            } else {
                                icons::CHEVRON_DOWN
                            },
                            if collapsed { "Show posts" } else { "Hide posts" },
                            cx,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.toggle_forum(id, cx)
                        })),
                    )
                    .child(
                        action(SharedString::from(format!("nav-forum-new-{id}")), icons::PLUS, "New post", cx).on_click(
                            move |_, _, cx| {
                                cx.stop_propagation();
                                open_dialog(DialogRequest::NewPost { forum: id }, cx)
                            },
                        ),
                    );
                let posts = if thread_count == 1 {
                    "1 post".to_string()
                } else {
                    format!("{thread_count} posts")
                };
                tree_item(
                    key.into(),
                    name.clone(),
                    icons::FORUM,
                    None,
                    false,
                    (focused, collapsed && attention, if collapsed { unread } else { 0 }),
                    cx,
                )
                .aria_label(format!(
                    "{name} forum, {posts}, {}",
                    if collapsed { "collapsed" } else { "expanded" }
                ))
                .when(contains_selection, |d| d.text_color(t.colors.text))
                .when(!collapsed || (unread == 0 && !attention), |d| {
                    d.child(
                        div()
                            .flex_none()
                            .text_color(t.colors.text_faint)
                            .text_size(t.metrics.text_xs)
                            .child(thread_count.to_string()),
                    )
                })
                .child(end)
                .on_click(click)
                .on_mouse_down(MouseButton::Right, move |ev, w, cx| {
                    show_menu(Surface::Forum(id), ev.position, w, cx)
                })
                .into_any_element()
            }
            NavRow::Thread {
                title,
                updated_ms,
                flags,
                id,
                forum,
                swarm,
                ..
            } => tree_item(
                key.clone().into(),
                title,
                if flags.attention { icons::WARNING } else { "" },
                None,
                true,
                (flags.selected && active_forum.is_none(), flags.attention, flags.unread),
                cx,
            )
            // An agent of a workflow is one step below the row of its workflow.
            .when(swarm.is_some(), |d| d.pl(px(THREAD_INSET + 16.)))
            .children(Self::room_end(&key, &flags, Some(format_relative(now, updated_ms)), compact, cx))
            .on_click(click)
            .on_mouse_down(MouseButton::Right, move |ev, w, cx| {
                show_menu(Surface::Room(Room::thread(forum, id)), ev.position, w, cx)
            })
            .into_any_element(),
            NavRow::Swarm { id, label, working, collapsed, unread, .. } => tree_item(key.into(), label.clone(), icons::PROCESS_TREE, None, true, (false, false, unread), cx)
                .debug_selector(move || format!("nav-swarm-{id}"))
                .aria_label(crate::swarms::spoken(&label, !collapsed, unread))
                .when(working, |d| d.text_color(t.colors.text))
                .when(unread > 0, |d| d.child(Badge::count(unread as usize)))
                .child(
                    glyph(if collapsed { icons::CHEVRON_RIGHT } else { icons::CHEVRON_DOWN }, 16.)
                        .size(px(ACTION_SIZE))
                        .text_color(t.colors.text_faint),
                )
                .on_click(click)
                .into_any_element(),
            NavRow::MoreThreads { hidden, .. } => ListRow::navigation(SharedString::from(key), format!("Show {hidden} more"))
                .start(glyph(icons::MORE, 16.))
                .indent(px(THREAD_INSET - 8.))
                .height(t.metrics.row_height - px(4.))
                .muted(true)
                .on_click(click)
                .into_any_element(),
            NavRow::EmptyCategory { .. } => ListRow::navigation(SharedString::from(key), "Add channel")
                .indent(px(CHANNEL_INSET - 8.))
                .start(glyph(icons::PLUS, 16.))
                .muted(true)
                .on_click(click)
                .into_any_element(),
        }
    }

    fn project_options(&self, mut menu: Menu, cx: &mut Context<Self>) -> Menu {
        let count = self.tree.as_ref().map_or(0, |tree| tree.count);
        let folded = self.tree.as_ref().is_some_and(|tree| tree.folded);
        menu = menu
            .header(format!("{count} {}", if count == 1 { "project" } else { "projects" }))
            .item_with(
                Some(icons::SPARK.into()),
                "New agent…",
                Some(keys::label("secondary-n").into()),
                cx.listener(|this, _, _, cx| {
                    this.close_menu(cx);
                    this.new_agent(cx);
                }),
            )
            .item_with(
                Some(icons::SEARCH.into()),
                "Jump to…",
                Some(keys::label("secondary-k").into()),
                cx.listener(|this, _, _, cx| {
                    this.close_menu(cx);
                    toggle_palette(cx);
                }),
            );
        if count > 0 {
            menu = menu.item_with(
                Some(if folded { icons::EXPAND_ALL } else { icons::COLLAPSE_ALL }.into()),
                if folded { "Expand projects" } else { "Collapse projects" },
                None,
                cx.listener(move |this, _, _, cx| {
                    this.close_menu(cx);
                    for cat in this.projects(cx) {
                        if folded {
                            this.opts.collapsed_categories.remove(&cat.id);
                        } else {
                            this.opts.collapsed_categories.insert(cat.id);
                        }
                    }
                    this.scroll_to_top(cx);
                }),
            );
        }
        menu = menu.separator().header("Sort projects");
        for (sort, label) in [
            (ProjectSort::Manual, "Manual order"),
            (ProjectSort::Name, "Name · A–Z"),
            (ProjectSort::Newest, "Newest first"),
        ] {
            menu = menu.item_with(
                None,
                label,
                (self.sort == sort).then(|| icons::CHECK.into()),
                cx.listener(move |this, _, _, cx| {
                    this.sort = sort;
                    this.close_menu(cx);
                    this.scroll_to_top(cx);
                }),
            );
        }
        menu = menu.separator().header("Show");
        for filter in ProjectFilter::ALL {
            menu = menu.item_with(
                None,
                filter.label(),
                (self.filter == filter).then(|| icons::CHECK.into()),
                cx.listener(move |this, _, _, cx| {
                    this.filter = filter;
                    this.close_menu(cx);
                    this.scroll_to_top(cx);
                }),
            );
        }
        menu
    }

    fn render_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.menu.as_ref()?;
        let close = cx.listener(|this, _: &(), _, cx| this.close_menu(cx));
        let m = Menu::new("nav-context-menu").min_width(px(200.));
        let m = if let Some(cat) = menu.category {
            let name = self.store.read(cx).category(cat).map(|c| c.name.clone()).unwrap_or_default();
            m.header(name)
                .item_with(
                    Some(icons::SPARK.into()),
                    "New agent…",
                    Some(keys::label("secondary-n").into()),
                    cx.listener(move |this, _, _, cx| {
                        this.close_menu(cx);
                        open_dialog(
                            DialogRequest::SpawnAgent {
                                category: Some(cat),
                                forum: None,
                            },
                            cx,
                        );
                    }),
                )
                .item_with(
                    Some(icons::HASH.into()),
                    "New text channel…",
                    None,
                    cx.listener(move |this, _, _, cx| {
                        this.close_menu(cx);
                        open_dialog(
                            DialogRequest::NewChannel {
                                category: cat,
                                kind: ChannelKind::Text,
                            },
                            cx,
                        );
                    }),
                )
                .item_with(
                    Some(icons::FORUM.into()),
                    "New forum…",
                    None,
                    cx.listener(move |this, _, _, cx| {
                        this.close_menu(cx);
                        open_dialog(
                            DialogRequest::NewChannel {
                                category: cat,
                                kind: ChannelKind::Forum,
                            },
                            cx,
                        );
                    }),
                )
                .separator()
                .item_with(
                    Some(icons::REFRESH.into()),
                    "Reindex code",
                    None,
                    cx.listener(move |this, _, _, cx| {
                        this.close_menu(cx);
                        this.store.update(cx, |s, cx| s.reindex(cat, cx)).detach();
                    }),
                )
                .danger_item(
                    "Delete project…",
                    cx.listener(move |this, _, _, cx| {
                        this.close_menu(cx);
                        open_dialog(DialogRequest::DeleteCategory(cat), cx);
                    }),
                )
        } else {
            self.project_options(m, cx)
        };
        Some(popup_menu(menu.position, px(8.), m.on_dismiss(close)))
    }
}

impl Render for SidebarWidget {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let now = now_ms();
        if !cx.has_active_drag() {
            self.reordering = false;
        }
        let data = self.project_tree(cx);
        let count = data.count;
        if let Some(category) = self.reveal.take()
            && let Some(index) = data.rows.iter().position(|r| {
                if let Some(room) = self.selected_room {
                    r.room() == Some(room)
                } else {
                    matches!(r, NavRow::Category { id, .. } if *id == category)
                }
            })
        {
            self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
        }
        let has_categories = !self.store.read(cx).categories.is_empty();
        let searching = self.search.read(cx).is_focused(window);
        let highlighted = if searching && (self.search_cursor.is_some() || !self.search.read(cx).is_empty()) {
            search_project(&data.rows, self.search_cursor, 0).map(|(index, _)| index)
        } else {
            None
        };
        let height = t.metrics.row_height;
        let len = data.rows.len() + 1;
        let rows = cx.processor(move |this, (range, compact): (std::ops::Range<usize>, bool), _, cx| {
            range
                .map(|i| {
                    let content = match data.rows.get(i) {
                        Some(row) => this.draggable_row(i, row.clone(), now, compact, cx),
                        None => ListRow::navigation("nav-add-project", "Add project")
                            .icon(icons::PLUS)
                            .muted(true)
                            .on_click(|_, _, cx| open_dialog(DialogRequest::NewCategory, cx))
                            .into_any_element(),
                    };
                    // A single measured cell height keeps hit testing and scroll offsets
                    // exact even when the first visible item is a smaller post.
                    div()
                        .debug_selector(|| format!("nav-row-{i}"))
                        .w_full()
                        .h(height)
                        .px(px(GUTTER))
                        .flex()
                        .flex_col()
                        .justify_center()
                        .child(
                            div()
                                .when(highlighted == Some(i), |d| {
                                    d.rounded(cx.theme().metrics.radius_sm).bg(cx.theme().colors.accent_subtle)
                                })
                                .child(content),
                        )
                })
                .collect::<Vec<_>>()
        });
        let me = cx.entity_id();
        // How much a row has room for follows from the width of the tree, in the frame that draws it: measuring the
        // width after layout and rendering again would draw one frame of every resize with the rows of the old width.
        let (scroll, base) = (self.scroll.clone(), t.metrics.text_base);
        let tree = responsive(move |size, _, _| {
            let compact = compact_tree(size.width, base);
            uniform_list("nav-projects", len, move |range, window, cx| rows((range, compact), window, cx))
                .guard_scroll(&scroll)
                .with_decoration(ProjectScrollbar::new(me, &scroll))
                .size_full()
        });
        let overlay = overlay_entity(cx);
        let host_overlay = overlay.update(cx, |o, _| o.claim_fallback(me));
        let menu = self.render_menu(cx);

        div()
            .id("nav-sidebar")
            .key_context("MlcSidebar")
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, w, cx| {
                let key = &ev.keystroke;
                if this.menu.is_some() || !this.search.read(cx).is_focused(w) {
                    return;
                }
                if crate::palette::list_nav::context_key(ev) && (this.search_cursor.is_some() || !this.search.read(cx).is_empty())
                {
                    if let Some((_, id)) = search_project(&this.project_tree(cx).rows, this.search_cursor, 0) {
                        let center = this.scroll.0.borrow().base_handle.bounds().center();
                        show_menu(Surface::Project(id), center, w, cx);
                    }
                    return;
                }
                if key.modifiers != Default::default() {
                    return;
                }
                let direction = match key.key.as_str() {
                    "up" => -1,
                    "down" if this.search_cursor.is_none() && this.search.read(cx).is_empty() => 0,
                    "down" => 1,
                    _ => return,
                };
                if let Some((row, id)) = search_project(&this.project_tree(cx).rows, this.search_cursor, direction) {
                    this.search_cursor = Some(id);
                    this.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, w, cx| {
                let key = &ev.keystroke;
                if key.key == "f"
                    && keys::secondary(&key.modifiers)
                    && !key.modifiers.shift
                    && !key.modifiers.alt
                {
                    w.focus(&this.search.focus_handle(cx), cx);
                    this.search.update(cx, |i, cx| i.select_all_text(cx));
                    cx.stop_propagation();
                } else if this.tree.as_ref().is_some_and(|tree| tree.count > 0)
                    && !this.search.read(cx).is_focused(w)
                    && !key.modifiers.control
                    && !key.modifiers.alt
                    && !key.modifiers.platform
                    && matches!(key.key.as_str(), "home" | "end" | "pageup" | "pagedown" | "up" | "down")
                {
                    let scroll = this.scroll.0.borrow().base_handle.clone();
                    let step = cx.theme().metrics.row_height;
                    let page = (scroll.bounds().size.height - step).max(step);
                    let current = -scroll.offset().y;
                    let max = scroll.max_offset().y;
                    let next = match key.key.as_str() {
                        "home" => px(0.),
                        "end" => max,
                        "pageup" => current - page,
                        "pagedown" => current + page,
                        "up" => current - step,
                        _ => current + step,
                    };
                    scroll.set_offset(gpui::point(px(0.), -next.clamp(px(0.), max)));
                    w.focus(&this.focus, cx);
                    cx.notify();
                    cx.stop_propagation();
                } else if key.key == "escape" && this.menu.is_some() {
                    this.close_menu(cx);
                    cx.stop_propagation();
                } else if key.key == "escape" && !this.search.read(cx).is_empty() {
                    this.search.update(cx, |i, cx| i.set_text("", cx));
                    cx.stop_propagation();
                } else if key.key == "escape" && this.search.read(cx).is_focused(w) {
                    this.search_cursor = None;
                    this.focus.focus(w, cx);
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .size_full()
            .flex()
            .flex_col()
            .text_color(t.colors.text)
            .font_family(t.fonts.ui.clone())
            .text_size(t.metrics.text_base)
            .pt(px(4.))
            .when(has_categories, |d| d.child(self.render_header(window, cx)))
            .when(self.filter != ProjectFilter::All, |d| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .mx(px(GUTTER))
                        .mb(px(8.))
                        .pl(px(8.))
                        .rounded(px(6.))
                        .bg(t.colors.accent_subtle)
                        .text_color(t.colors.accent)
                        .text_size(t.metrics.text_sm)
                        .child(div().flex_1().min_w_0().truncate().child(self.filter.label()))
                        .child(
                            action("nav-clear-filter", icons::CLOSE, "Show all projects", cx).on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.filter = ProjectFilter::All;
                                    this.scroll_to_top(cx);
                                },
                            )),
                        ),
                )
            })
            .child(
                div()
                    .id("nav-tree")
                    .on_drag_move(cx.listener(|this, ev: &gpui::DragMoveEvent<WidgetDrag>, _, cx| {
                        let reordering = matches!(ev.drag(cx), WidgetDrag::View { row: Some(_), .. });
                        // Allow reordering beyond the viewport while dragging a tree row.
                        if reordering && ev.bounds.contains(&ev.event.position) {
                            let y = ev.event.position.y;
                            let speed = if y < ev.bounds.top() + px(26.) {
                                px(12.)
                            } else if y > ev.bounds.bottom() - px(26.) {
                                px(-12.)
                            } else {
                                px(0.)
                            };
                            if speed != px(0.) {
                                let scroll = this.scroll.0.borrow().base_handle.clone();
                                let offset = (scroll.offset().y + speed).clamp(-scroll.max_offset().y, px(0.));
                                scroll.set_offset(gpui::point(px(0.), offset));
                                cx.notify();
                            }
                        }
                        if this.reordering != reordering {
                            this.reordering = reordering;
                            cx.notify();
                        }
                    }))
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .when(count > 0, |d| d.child(tree))
                    .when(has_categories && count == 0, |d| {
                        d.child(
                            div()
                                .p(px(12.))
                                .flex()
                                .flex_col()
                                .gap(px(8.))
                                .items_center()
                                .text_size(t.metrics.text_sm)
                                .text_color(t.colors.text_muted)
                                .child("No matching projects")
                                .child(Button::subtle("nav-reset", "Clear search and filters").on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.filter = ProjectFilter::All;
                                        this.search.update(cx, |i, cx| i.set_text("", cx));
                                        this.scroll_to_top(cx);
                                    },
                                ))),
                        )
                    })
                    .when(!has_categories, |d| {
                        d.child(
                            div()
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap(px(8.))
                                .p(px(16.))
                                .text_size(t.metrics.text_sm)
                                .text_color(t.colors.text_muted)
                                .child(glyph(icons::FOLDER, 24.))
                                .child("No projects yet")
                                .child(
                                    Button::subtle("nav-primary", "Add project")
                                        .icon(icons::ADD_FOLDER)
                                        .on_click(|_, _, cx| open_dialog(DialogRequest::NewCategory, cx)),
                                ),
                        )
                    }),
            )
            .children(menu)
            .when(host_overlay, |d| d.child(overlay))
    }
}

impl Widget for SidebarWidget {
    fn kind(&self) -> SharedString {
        "sidebar".into()
    }
    fn title(&self, _cx: &App) -> SharedString {
        "Projects".into()
    }
    fn icon(&self, _cx: &App) -> Option<SharedString> {
        Some(icons::SIDEBAR.into())
    }
    fn save_state(&self, cx: &App) -> Value {
        // Saved order of deleted projects, rooms and posts is not written back.
        let mut opts = self.opts.clone();
        opts.prune_order(self.store.read(cx));
        let state = self.store.read(cx);
        if state.workflows.loaded {
            opts.open_swarms.retain(|id| state.workflow(id).is_some());
        }
        let mut state = tree_options_to_state(&opts);
        state["pinned_projects"] = ids_json(&self.pinned);
        state["folds_initialized"] = json!(self.initialized);
        state["sort"] = json!(match self.sort {
            ProjectSort::Name => "name",
            ProjectSort::Newest => "newest",
            ProjectSort::Manual => "manual",
        });
        if self.filter != ProjectFilter::All {
            state["filter"] = json!(self.filter.key());
        }
        let query = self.search.read(cx).text();
        if !query.trim().is_empty() {
            state["query"] = json!(query);
        }
        state
    }
    fn focus_handle(&self, _cx: &App) -> Option<FocusHandle> {
        Some(self.focus.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_activation_preserves_the_current_room_or_chooses_general() {
        let mut f = crate::tree::tests::fixture();
        assert_eq!(project_room(&f.state, f.cat_a), Some(Room::channel(f.general)));
        let thread = Room::thread(f.forum, f.threads[1]);
        f.state.select_room(Some(thread));
        assert_eq!(project_room(&f.state, f.cat_a), Some(thread));
        assert_eq!(project_room(&f.state, f.cat_b), None);
        let other = f.state.channel(f.random).unwrap().clone();
        f.state.set_channels(f.cat_a, vec![other]);
        assert_eq!(project_room(&f.state, f.cat_a), Some(Room::channel(f.random)));
    }

    #[test]
    fn short_rows_adapt_to_panel_and_text_size() {
        assert!(compact_tree(px(248.), px(14.)));
        assert!(!compact_tree(px(272.), px(14.)));
        assert!(compact_tree(px(272.), px(16.)));
    }

    #[test]
    fn search_matches_path_segments_and_project_names_in_any_order() {
        let mut fixture = crate::tree::tests::fixture();
        fixture.state.categories[0].root = std::path::PathBuf::from(r"D:\projects\services");
        let opts = TreeOptions::default();
        for query in [
            "ALPHA projects/services",
            "services alpha",
            "D:/projects",
            r"projects\services",
        ] {
            let result = projects(
                &fixture.state,
                &opts,
                &HashSet::new(),
                ProjectSort::Name,
                ProjectFilter::All,
                query,
            );
            assert_eq!(result.len(), 1, "{query}");
            assert_eq!(result[0].name, "alpha");
        }
    }

    #[test]
    fn project_search_arrows_skip_expanded_channels_and_wrap() {
        let f = crate::tree::tests::fixture();
        let rows = flatten_projects(
            &f.state,
            &TreeOptions::default(),
            &f.state.categories.iter().collect::<Vec<_>>(),
        );
        let second = search_project(&rows, None, 1).unwrap();
        assert!(second.0 > 1);
        assert_eq!(second.1, f.cat_b);
        assert_eq!(search_project(&rows, None, -1), Some(second));
        assert_eq!(search_project(&rows, Some(f.cat_b), 1), Some((0, f.cat_a)));
        assert_eq!(search_project(&[], None, 1), None);
    }

    #[test]
    fn virtual_tree_keeps_children_and_includes_the_last_project() {
        let mut f = crate::tree::tests::fixture();
        let mut opts = TreeOptions::default();
        for i in 2..222 {
            let mut cat = f.state.categories[1].clone();
            cat.id = CategoryId::new();
            cat.name = format!("repo-{i}");
            cat.created_ms = i;
            f.state.categories.push(cat);
        }
        let list = projects(&f.state, &opts, &HashSet::new(), ProjectSort::Manual, ProjectFilter::All, "");
        opts.collapsed_categories.extend(list.iter().skip(2).map(|c| c.id));
        let rows = flatten_projects(&f.state, &opts, &list);
        assert!(rows.iter().any(|row| row.room() == Some(Room::channel(f.general))));
        assert_eq!(
            rows.iter().filter(|r| matches!(r, NavRow::Category { .. })).count(),
            list.len()
        );
        assert_eq!(
            rows.iter()
                .filter(|r| matches!(r, NavRow::Category { collapsed: false, .. }))
                .count(),
            2
        );
        assert!(matches!(rows.last(), Some(NavRow::Category { name, .. }) if name == "repo-221"));
        assert_eq!(
            projects(&f.state, &opts, &HashSet::new(), ProjectSort::Newest, ProjectFilter::All, "")[0].name,
            "repo-221"
        );
    }

    #[test]
    fn project_search_and_filters_preserve_manual_order() {
        let mut f = crate::tree::tests::fixture();
        f.state.unread.insert(Room::thread(f.forum, f.threads[0]), 3);
        let mut opts = TreeOptions::default();
        opts.order.insert(
            "projects".into(),
            vec![format!("cat-{}", f.cat_b), format!("cat-{}", f.cat_a)],
        );
        let get = |sort, filter, query: &str| {
            projects(&f.state, &opts, &HashSet::new(), sort, filter, query)
                .into_iter()
                .map(|c| c.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(get(ProjectSort::Name, ProjectFilter::All, ""), [f.cat_a, f.cat_b]);
        assert_eq!(get(ProjectSort::Manual, ProjectFilter::All, " /SRC/B "), [f.cat_b]);
        assert_eq!(get(ProjectSort::Manual, ProjectFilter::Live, ""), [f.cat_a]);
        assert_eq!(get(ProjectSort::Manual, ProjectFilter::Unread, ""), [f.cat_a]);
        assert!(get(ProjectSort::Manual, ProjectFilter::Attention, "").is_empty());
        assert_eq!(get(ProjectSort::Manual, ProjectFilter::All, ""), [f.cat_b, f.cat_a]);
    }

    #[test]
    fn pins_survive_restore_filter_search_and_preserve_manual_order() {
        let f = crate::tree::tests::fixture();
        let mut opts = TreeOptions::default();
        opts.order.insert(
            "projects".into(),
            vec![format!("cat-{}", f.cat_b), format!("cat-{}", f.cat_a)],
        );
        let saved = json!({"pinned_projects": ids_json(&HashSet::from([f.cat_a]))});
        let mut pins = ids(&saved, "pinned_projects");
        let ordered = |pins: &HashSet<CategoryId>, filter, query: &str| {
            projects(&f.state, &opts, pins, ProjectSort::Manual, filter, query)
                .into_iter()
                .map(|cat| cat.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ordered(&pins, ProjectFilter::All, ""), [f.cat_a, f.cat_b]);
        assert_eq!(ordered(&pins, ProjectFilter::Pinned, ""), [f.cat_a]);
        assert!(ordered(&pins, ProjectFilter::Pinned, "beta").is_empty());
        pins.insert(f.cat_b);
        assert_eq!(ordered(&pins, ProjectFilter::Pinned, ""), [f.cat_b, f.cat_a]);
        pins.clear();
        assert_eq!(ordered(&pins, ProjectFilter::All, ""), [f.cat_b, f.cat_a]);
    }

    #[test]
    fn only_a_state_without_saved_folds_gets_the_first_fold() {
        // Fresh sidebars: no state, or a state with other keys only.
        assert!(!folds_initialized(&Value::Null));
        assert!(!folds_initialized(&json!({})));
        assert!(!folds_initialized(&json!({"query": "web", "sort": "name"})));
        // Older builds always wrote "collapsed", even empty, and never
        // "folds_initialized": their folds are the user's.
        assert!(folds_initialized(&tree_options_to_state(&TreeOptions::default())));
        assert!(folds_initialized(&json!({"collapsed": [CategoryId::new().to_string()]})));
        // An explicit flag wins, including a save made before any project loaded.
        assert!(!folds_initialized(&json!({"collapsed": [], "folds_initialized": false})));
        assert!(folds_initialized(&json!({"folds_initialized": true})));
    }

    #[test]
    fn options_roundtrip() {
        let mut o = TreeOptions::default();
        o.order.insert("projects".into(), vec!["cat-2".into(), "cat-1".into()]);
        o.collapsed_categories.insert(CategoryId::new());
        o.collapsed_forums.insert(ChannelId::new());
        o.expanded_forums.insert(ChannelId::new());
        let v = tree_options_to_state(&o);
        assert_eq!(tree_options_from_state(&v), o);
        assert_eq!(tree_options_from_state(&Value::Null), TreeOptions::default());
        assert_eq!(
            tree_options_from_state(&json!({"collapsed": ["garbage", 3]})),
            TreeOptions::default()
        );
    }
}
