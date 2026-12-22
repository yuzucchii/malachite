//! `ForumWidget`: the posts of one forum as cards, with "New post".
//!
//! It follows the navigation (the forum of the selected room, else the forum
//! last clicked in the sidebar, else the first forum of the selected project)
//! unless pinned to a forum (`{"forum": "<id>"}` state). The search text,
//! view and sort are saved with the widget (`"filter"`, `"view"`, `"sort"`).

use crate::forms::DialogRequest;
use crate::keys;
use crate::overlay::{focused_forum, open_dialog, overlay_entity};
use crate::palette::list_nav::{Page, context_key, filter_key, glyph, open_room, options_menu, scroll_anchor, search};
use crate::sidebar::tick;
use crate::status::{AgentActivity, agent_label_short};
use crate::swarms::{Swarms, hidden_unread, stays_visible};
use crate::time::{format_relative, format_relative_long};
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, FontWeight, SharedString, Subscription, Task, Window, div, px,
};
use mlc_protocol::workflow::WorkflowId;
use mlc_protocol::*;
use mlc_ui_kit::{
    Avatar, Badge, Button, ButtonSize, Chip, IconButton, InputEvent, Label, Menu, ScrollExt, StatusDot, TextInput, fuzzy_match, icons,
};
use mlc_ui_state::{AppStore, StoreState};
use mlc_ui_theme::ActiveTheme;
use mlc_ui_workspace::Widget;
use serde_json::{Value, json};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

pub struct ForumWidget {
    store: Entity<AppStore>,
    pinned: Option<ChannelId>,
    filter: Entity<TextInput>,
    searching: bool,
    options: Option<gpui::Point<gpui::Pixels>>,
    view: PostFilter,
    sort: PostSort,
    /// Workflows whose posts are listed (one card per workflow otherwise).
    open_swarms: HashSet<WorkflowId>,
    page: Page,
    last_forum: Option<ChannelId>,
    /// A forum was shown: switching forums resets the search and the view
    /// (the first one keeps what was restored; the sort is kept).
    shown: bool,
    requested: HashSet<ChannelId>,
    focus: FocusHandle,
    _subs: Vec<Subscription>,
    _tick: Task<()>,
}

/// Which forum a following widget shows (pure; see module docs).
pub fn resolve_forum(state: &StoreState, pinned: Option<ChannelId>, focused: Option<ChannelId>) -> Option<ChannelId> {
    let is_forum = |id: ChannelId| state.channel(id).is_some_and(|c| c.kind == ChannelKind::Forum);
    if let Some(p) = pinned.filter(|p| is_forum(*p)) {
        return Some(p);
    }
    if let Some(r) = state.selected_room.filter(|r| is_forum(r.channel)) {
        return Some(r.channel);
    }
    let first_in = |cat: CategoryId| {
        state
            .channels_of(cat)
            .iter()
            .find(|c| c.kind == ChannelKind::Forum)
            .map(|c| c.id)
    };
    let cat = state
        .selected_room
        .and_then(|r| state.category_of_room(r))
        .or(state.selected_category);
    if let Some(f) = focused.filter(|f| {
        state
            .channel(*f)
            .is_some_and(|ch| ch.kind == ChannelKind::Forum && cat.is_none_or(|id| ch.category == id))
    }) {
        return Some(f);
    }
    match cat {
        Some(id) => first_in(id),
        None => state.categories.iter().find_map(|c| first_in(c.id)),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PostFilter {
    All,
    Unread,
    Review,
    Unassigned,
}

impl PostFilter {
    /// Name in the saved state.
    fn key(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Unread => "unread",
            Self::Review => "review",
            Self::Unassigned => "unassigned",
        }
    }

    fn from_key(key: &str) -> Option<Self> {
        FILTERS.iter().map(|(_, f)| *f).find(|f| f.key() == key)
    }
}

const FILTERS: [(&str, PostFilter); 4] = [
    ("All", PostFilter::All),
    ("Unread", PostFilter::Unread),
    ("Review", PostFilter::Review),
    ("Unassigned", PostFilter::Unassigned),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum PostSort {
    Active,
    Newest,
    Title,
}

impl PostSort {
    /// Name in the saved state.
    fn key(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Newest => "newest",
            Self::Title => "title",
        }
    }

    fn from_key(key: &str) -> Option<Self> {
        [Self::Active, Self::Newest, Self::Title].into_iter().find(|s| s.key() == key)
    }
}

struct Post<'a> {
    thread: &'a ForumThread,
    agent: Option<&'a AgentInfo>,
    unread: u32,
    attention: bool,
}

fn posts<'a>(state: &'a StoreState, forum: ChannelId, query: &str, filter: PostFilter, sort: PostSort) -> Vec<Post<'a>> {
    // Build the per-room context once, even when searching across every post.
    // A live agent wins over a stopped or finished one, then the newest.
    let mut agents: HashMap<Room, &AgentInfo> = HashMap::new();
    let live = |a: &AgentInfo| AgentActivity::of(&a.state).is_live();
    for a in state.agents.values().filter(|a| a.room.channel == forum) {
        let best = agents.entry(a.room).or_insert(a);
        if (!live(best) && live(a)) || (live(best) == live(a) && a.created_ms > best.created_ms) {
            *best = a;
        }
    }
    let pending: HashSet<_> = state
        .permissions
        .values()
        .filter_map(|p| state.agents.get(&p.agent).map(|a| a.room))
        .collect();
    let terms: Vec<_> = query.split_whitespace().collect();
    let mut rows: Vec<_> = state
        .threads_of(forum)
        .iter()
        .filter_map(|thread| {
            let room = Room::thread(forum, thread.id);
            let agent = agents.get(&room).copied();
            let attention = pending.contains(&room);
            let unread = state.unread.get(&room).copied().unwrap_or(0);
            match filter {
                PostFilter::Unread if unread == 0 => return None,
                PostFilter::Review if !attention => return None,
                PostFilter::Unassigned if agent.is_some() => return None,
                _ => {}
            }
            if !terms.iter().all(|term| {
                if let Some(tag) = term.strip_prefix('#') {
                    return thread.tags.iter().any(|t| t.eq_ignore_ascii_case(tag));
                }
                if let Some(name) = term.strip_prefix('@') {
                    return agent.is_some_and(|a| fuzzy_match(name, &a.spec.name).is_some());
                }
                fuzzy_match(term, &thread.title).is_some()
                    || thread.tags.iter().any(|tag| fuzzy_match(term, tag).is_some())
                    || agent.is_some_and(|a| fuzzy_match(term, &a.spec.name).is_some())
            }) {
                return None;
            }
            Some(Post {
                thread,
                agent,
                unread,
                attention,
            })
        })
        .collect();
    match sort {
        PostSort::Active => rows.sort_by_key(|p| Reverse((p.thread.updated_ms, p.thread.created_ms))),
        PostSort::Newest => rows.sort_by_key(|p| Reverse(p.thread.created_ms)),
        PostSort::Title => rows.sort_by_cached_key(|p| p.thread.title.to_lowercase()),
    }
    rows
}

/// One card of the list.
enum Card<'a> {
    /// The posts of a workflow's agents; `unread` in those that are not listed.
    Swarm { id: WorkflowId, label: String, open: bool, unread: u32 },
    /// `inside`: listed under its workflow.
    Post { post: Post<'a>, inside: bool },
}

/// One group per workflow, where the first of its posts is; its posts follow when it is open, else those that stay
/// visible. A search lists what it finds (`open`: `None`).
fn grouped<'a>(state: &StoreState, forum: ChannelId, posts: Vec<Post<'a>>, open: Option<&HashSet<WorkflowId>>) -> Vec<Card<'a>> {
    let plain = |post| Card::Post { post, inside: false };
    let Some(open) = open else { return posts.into_iter().map(plain).collect() };
    let swarms = Swarms::of(state);
    let mut groups: HashMap<&str, Vec<Post<'a>>> = HashMap::new();
    // A group's place is kept by its id, a post by itself.
    let mut order: Vec<Result<Post<'a>, &str>> = Vec::with_capacity(posts.len());
    for post in posts {
        match swarms.in_room(Room::thread(forum, post.thread.id)) {
            Some(s) => {
                let group = groups.entry(&s.id).or_default();
                if group.is_empty() {
                    order.push(Err(&s.id));
                }
                group.push(post);
            }
            None => order.push(Ok(post)),
        }
    }
    let mut cards = Vec::with_capacity(order.len());
    for entry in order {
        match entry {
            Ok(post) => cards.push(plain(post)),
            Err(id) => {
                let is_open = open.contains(id);
                let group = groups.remove(id).unwrap_or_default();
                let unread = if is_open { 0 } else { hidden_unread(state, group.iter().map(|p| Room::thread(forum, p.thread.id))) };
                cards.push(Card::Swarm { id: id.to_string(), label: swarms.by_id[id].label(), open: is_open, unread });
                let listed = group.into_iter().filter(|p| is_open || stays_visible(state, Room::thread(forum, p.thread.id)));
                cards.extend(listed.map(|post| Card::Post { post, inside: true }));
            }
        }
    }
    cards
}

impl ForumWidget {
    pub fn new(state: Value, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let overlay = overlay_entity(cx);
        let pinned = state.get("forum").and_then(Value::as_str).and_then(|s| s.parse().ok());
        let query = state.get("filter").and_then(Value::as_str).unwrap_or_default().to_string();
        let searching = !query.trim().is_empty();
        let view = state.get("view").and_then(Value::as_str).and_then(PostFilter::from_key).unwrap_or(PostFilter::All);
        let sort = state.get("sort").and_then(Value::as_str).and_then(PostSort::from_key).unwrap_or(PostSort::Active);
        let filter = cx.new(|cx| {
            TextInput::single_line(cx)
                .field("Search posts")
                .bordered(false)
                .placeholder("Title, #tag or @agent")
                .with_text(query)
        });
        let subs = vec![
            // Cards read navigation metadata only (threads, agents,
            // permissions, unread, previews): message deltas don't re-render.
            crate::observe_swarms_with(&store, cx, |_, cx| cx.notify()),
            cx.observe(&overlay, |_, _, cx| cx.notify()),
            cx.subscribe(&filter, |this, _, ev: &InputEvent, cx| match ev {
                InputEvent::Changed => {
                    this.page.reset();
                    cx.notify();
                }
                InputEvent::Submit(_) => {
                    if let Some(forum) = this.forum(cx) {
                        this.activate(forum, cx);
                    }
                }
            }),
        ];
        Self {
            store,
            pinned,
            filter,
            searching,
            options: None,
            view,
            sort,
            open_swarms: state
                .get("open_workflows")
                .and_then(Value::as_array)
                .map(|ids| ids.iter().filter_map(|id| Some(id.as_str()?.to_string())).collect())
                .unwrap_or_default(),
            page: Page::default(),
            last_forum: None,
            shown: false,
            requested: HashSet::new(),
            focus: cx.focus_handle(),
            _subs: subs,
            _tick: tick(cx, Duration::from_secs(30)),
        }
    }

    /// The forum currently shown.
    pub fn forum(&self, cx: &App) -> Option<ChannelId> {
        resolve_forum(self.store.read(cx), self.pinned, focused_forum(cx))
    }

    pub fn pinned(&self) -> Option<ChannelId> {
        self.pinned
    }

    pub fn set_pinned(&mut self, forum: Option<ChannelId>, cx: &mut Context<Self>) {
        self.pinned = forum;
        cx.notify();
    }

    fn filtered<'a>(&'a self, forum: ChannelId, cx: &'a App) -> Vec<Post<'a>> {
        posts(self.store.read(cx), forum, self.filter.read(cx).text(), self.view, self.sort)
    }

    /// What is listed, workflows folded into groups.
    fn cards<'a>(&'a self, forum: ChannelId, cx: &'a App) -> Vec<Card<'a>> {
        let searching = !self.filter.read(cx).text().trim().is_empty();
        grouped(self.store.read(cx), forum, self.filtered(forum, cx), (!searching).then_some(&self.open_swarms))
    }

    /// The post under the cursor (`None` on the card of a workflow).
    fn selected_post(&self, forum: ChannelId, cx: &App) -> Option<ThreadId> {
        match self.cards(forum, cx).get(self.page.selected)? {
            Card::Post { post, .. } => Some(post.thread.id),
            Card::Swarm { .. } => None,
        }
    }

    /// Open the post under the cursor, or list the posts of the workflow there.
    fn activate(&mut self, forum: ChannelId, cx: &mut Context<Self>) {
        let swarm = match self.cards(forum, cx).get(self.page.selected) {
            Some(Card::Swarm { id, .. }) => id.clone(),
            Some(Card::Post { post, .. }) => {
                let room = Room::thread(forum, post.thread.id);
                return open_room(&self.store, room, cx);
            }
            None => return,
        };
        self.toggle_swarm(swarm, cx);
    }

    fn toggle_swarm(&mut self, id: WorkflowId, cx: &mut Context<Self>) {
        if !self.open_swarms.remove(&id) {
            self.open_swarms.insert(id);
        }
        cx.notify();
    }

    /// "csv-reports: 23 agents"; a click lists their posts.
    fn render_swarm(&self, id: &str, label: &str, open: bool, unread: u32, cursor: bool, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let c = &theme.colors;
        let (hover, accent) = (c.hover, c.accent);
        let (key, id) = (format!("forum-swarm-{id}"), id.to_string());
        div()
            .id(SharedString::from(key.clone()))
            .debug_selector(move || key)
            .role(gpui::Role::Button)
            .aria_label(crate::swarms::spoken(label, open, unread))
            .focusable()
            .tab_stop(true)
            .focus_visible(move |st| st.border_color(accent))
            .flex_none()
            .flex()
            .items_center()
            .min_w_0()
            .gap(px(8.))
            .p(px(12.))
            .rounded(theme.metrics.radius)
            .border_1()
            .border_color(if cursor { accent } else { gpui::transparent_black() })
            .cursor_pointer()
            .hover(move |st| st.bg(hover))
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_swarm(id.clone(), cx)))
            .child(glyph(if open { icons::CARET_DOWN } else { icons::CARET_RIGHT }, 14.).text_color(c.text_muted))
            .child(glyph(icons::PROCESS_TREE, 16.).text_color(c.text_muted))
            .child(div().flex_1().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(label.to_string()))
            .when(unread > 0, |d| d.child(Badge::count(unread as usize)))
            .into_any_element()
    }

    /// All matches across pages, for consumers that need owned threads.
    pub fn visible_threads(&self, cx: &App) -> Vec<ForumThread> {
        let Some(forum) = self.forum(cx) else { return Vec::new() };
        self.filtered(forum, cx).into_iter().map(|p| p.thread.clone()).collect()
    }

    fn actions(&self, forum: ChannelId, category: CategoryId, cx: &Context<Self>) -> Menu {
        let pinned = self.pinned == Some(forum);
        let mut menu = Menu::new("forum-options")
            .on_dismiss(cx.listener(|this, _, _, cx| {
                this.options = None;
                cx.notify();
            }))
            .item_with(
                Some(if pinned { icons::UNPIN } else { icons::PIN }.into()),
                if pinned { "Unpin forum" } else { "Pin forum" },
                None,
                cx.listener(move |this, _, _, cx| {
                    this.options = None;
                    this.set_pinned((!pinned).then_some(forum), cx);
                }),
            )
            .item_with(
                Some(icons::SPARK.into()),
                "New agent in a post…",
                None,
                cx.listener(move |this, _, _, cx| {
                    this.options = None;
                    open_dialog(
                        DialogRequest::SpawnAgent {
                            category: Some(category),
                            forum: Some(forum),
                        },
                        cx,
                    );
                    cx.notify();
                }),
            )
            .separator()
            .header("Show");
        for (ix, (name, filter)) in FILTERS.into_iter().enumerate() {
            menu = menu.item_with(
                (self.view == filter).then(|| icons::CHECK.into()),
                name,
                Some(keys::label(&format!("alt-{}", ix + 1)).into()),
                cx.listener(move |this, _, _, cx| {
                    this.options = None;
                    this.view = filter;
                    this.page.reset();
                    cx.notify();
                }),
            );
        }
        menu = menu.separator().header("Sort by");
        for (name, sort) in [
            ("Activity", PostSort::Active),
            ("Newest", PostSort::Newest),
            ("Title", PostSort::Title),
        ] {
            menu = menu.item_with(
                (self.sort == sort).then(|| icons::CHECK.into()),
                name,
                None,
                cx.listener(move |this, _, _, cx| {
                    this.options = None;
                    this.sort = sort;
                    this.page.reset();
                    cx.notify();
                }),
            );
        }
        menu
    }

    /// `slot` is the card's index among the page's cards (its scroll child).
    fn render_card(&self, row: &Post<'_>, slot: usize, now: Millis, cursor: bool, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let c = &theme.colors;
        let s = self.store.read(cx);
        let t = row.thread;
        let room = Room::thread(t.channel, t.id);
        let selected = s.selected_room == Some(room);
        let attention = row.attention;
        let unread = row.unread;
        let agent = row.agent;
        // Metadata only: thread histories are not loaded for the cards.
        let last_text = s.room_preview(room).map(str::to_string);
        let border = if cursor { c.accent } else { gpui::transparent_black() };
        let store = self.store.clone();
        let scroll = self.page.scroll.clone();
        div()
            .id(SharedString::from(format!("forum-card-{}", t.id)))
            .debug_selector(|| format!("forum-card-{}", t.id))
            .role(gpui::Role::Button)
            .aria_label(t.title.clone())
            .focusable()
            .tab_stop(true)
            .focus_visible(|st| st.border_color(c.accent))
            .on_drag(
                mlc_ui_workspace::WidgetDrag::View {
                    snapshot: mlc_ui_workspace::WidgetSnapshot::new("chat", serde_json::json!({"room":room})),
                    title: s.room_title(room).into(),
                    row: None,
                },
                mlc_ui_workspace::WidgetDrag::preview,
            )
            .on_mouse_down(gpui::MouseButton::Right, move |ev, w, cx| {
                mlc_ui_state::show_menu(mlc_ui_state::Surface::Room(room), ev.position, w, cx)
            })
            .on_key_down(move |ev, w, cx| {
                if context_key(ev) {
                    mlc_ui_state::show_menu(mlc_ui_state::Surface::Room(room), scroll_anchor(&scroll, slot), w, cx);
                }
            })
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(8.))
            .p(px(12.))
            .rounded(theme.metrics.radius)
            .border_1()
            .border_color(border)
            .bg(if selected { c.selected } else { gpui::transparent_black() })
            .cursor_pointer()
            .when(!cursor && !selected, |d| d.hover(|st| st.bg(c.hover)))
            .on_click(move |_, _, cx| open_room(&store, room, cx))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .id(SharedString::from(format!("forum-title-{}", t.id)))
                            .tooltip(mlc_ui_kit::Tooltip::text(t.title.clone()))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(t.title.clone()),
                    )
                    .when(attention, |d| {
                        d.child(div().text_color(c.warning).child(glyph(icons::WARNING, 16.)))
                    })
                    .when(unread > 0, |d| d.child(Badge::count(unread as usize))),
            )
            .when(!t.tags.is_empty(), |d| {
                d.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(4.))
                        .children(t.tags.iter().enumerate().map(|(ix, tag)| {
                            let query = format!("#{tag}");
                            Chip::new(query.clone())
                                .id(("forum-tag", ix))
                                .tooltip("Filter by this tag")
                                .on_click(cx.listener(move |this, _, w, cx| {
                                    cx.stop_propagation();
                                    this.searching = true;
                                    this.page.reset();
                                    this.filter.update(cx, |i, cx| i.set_text(query.clone(), cx));
                                    cx.notify();
                                    this.filter.focus_handle(cx).focus(w, cx);
                                }))
                        })),
                )
            })
            .when_some(last_text, |d, text| {
                let preview: String = text.lines().next().unwrap_or("").chars().take(160).collect();
                d.child(
                    div()
                        .text_size(theme.metrics.text_sm)
                        .text_color(c.text_muted)
                        .truncate()
                        .child(preview),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .text_size(theme.metrics.text_xs)
                    .text_color(c.text_faint)
                    .map(|d| match agent {
                        Some(a) => {
                            let act = AgentActivity::of_agent(a);
                            d.child(Avatar::new(a.spec.name.clone()).size(px(18.)))
                                .child(div().min_w_0().truncate().text_color(c.text_muted).child(a.spec.name.clone()))
                                .child(StatusDot::new(act.dot()).pulse(act.animated()))
                                .child(agent_label_short(a))
                        }
                        None => d.child("No agent"),
                    })
                    .child(div().flex_1())
                    .child(
                        div()
                            .id(SharedString::from(format!("post-time-{}", t.id)))
                            .flex_none()
                            .tooltip(mlc_ui_kit::Tooltip::text(format_relative_long(now, t.updated_ms)))
                            .child(format_relative(now, t.updated_ms)),
                    ),
            )
            .into_any_element()
    }
}

impl Render for ForumWidget {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let c = theme.colors.clone();
        let forum_id = self.forum(cx);
        if self.last_forum != forum_id {
            self.last_forum = forum_id;
            if self.shown {
                self.options = None;
                self.filter.update(cx, |input, cx| input.clear(cx));
                self.view = PostFilter::All;
                self.searching = false;
                self.page.reset();
            }
            self.shown |= forum_id.is_some();
        }
        if let Some(f) = forum_id {
            let loaded = self.store.read(cx).threads.contains_key(&f);
            if !loaded && self.requested.insert(f) {
                self.store.update(cx, |s, cx| s.load_threads(f, cx)).detach();
            }
        }
        let forum = forum_id.and_then(|f| self.store.read(cx).channel(f).cloned());
        let next = match self.sort {
            PostSort::Active => PostSort::Newest,
            PostSort::Newest => PostSort::Title,
            PostSort::Title => PostSort::Active,
        };
        let root = mlc_ui_kit::panel::body(cx)
            .id("nav-forum")
            .track_focus(&self.focus)
            .when(forum.is_some(), |d| {
                d.capture_key_down(cx.listener(move |this, ev: &gpui::KeyDownEvent, w, cx| {
                    let editing = this.filter.read(cx).is_focused(w);
                    let active = editing || this.focus.is_focused(w);
                    if this.options.is_some() {
                        if ev.keystroke.key != "escape" {
                            return;
                        }
                        this.options = None;
                    } else if context_key(ev) && active {
                        let Some(forum) = this.forum(cx) else { return };
                        let Some(post) = this.selected_post(forum, cx) else {
                            return;
                        };
                        let position = scroll_anchor(&this.page.scroll, this.page.selected - this.page.range().start);
                        mlc_ui_state::show_menu(mlc_ui_state::Surface::Room(Room::thread(forum, post)), position, w, cx);
                    } else if active && filter_key(ev, editing, &FILTERS, &mut this.view, &mut this.sort, next) {
                        this.page.reset();
                    } else if ev.keystroke.key == "escape" && active && (this.searching || this.view != PostFilter::All) {
                        if !this.searching {
                            this.view = PostFilter::All;
                        }
                        this.searching = false;
                        this.focus.focus(w, cx);
                        this.filter.update(cx, |i, cx| i.clear(cx));
                        this.page.reset();
                    } else if !this.page.navigate(ev, &this.filter, w, cx) {
                        if !this.focus.is_focused(w) {
                            return;
                        }
                        if ev.keystroke.key == "enter" && ev.keystroke.modifiers == Default::default() {
                            let Some(forum) = this.forum(cx) else { return };
                            this.activate(forum, cx);
                        } else if !this.page.navigate_list(ev) {
                            return;
                        }
                    } else {
                        this.searching = true;
                    }
                    cx.stop_propagation();
                    cx.notify();
                }))
            })
            .overflow_hidden();

        let Some(forum) = forum else {
            let s = self.store.read(cx);
            let cat = s.selected_category.or_else(|| s.categories.first().map(|c| c.id));
            return root
                .items_center()
                .justify_center()
                .gap(px(8.))
                .child(glyph(icons::FORUM, 26.).text_color(c.text_muted))
                .child(Label::muted("No forum selected"))
                .child(Label::muted("Each post opens a separate conversation.").small())
                .when_some(cat, |d, cat| {
                    d.child(
                        div()
                            .pt(px(8.))
                            .child(
                                Button::subtle("forum-create", "New forum")
                                    .icon(icons::PLUS)
                                    .on_click(move |_, _, cx| {
                                        open_dialog(
                                            DialogRequest::NewChannel {
                                                category: cat,
                                                kind: ChannelKind::Forum,
                                            },
                                            cx,
                                        )
                                    }),
                            ),
                    )
                })
                .into_any_element();
        };

        let now = now_ms();
        let len = self.cards(forum.id, cx).len();
        self.page.sync(len);
        let threads = self.cards(forum.id, cx);
        let total = self.store.read(cx).threads_of(forum.id).len();
        let cat_name = self
            .store
            .read(cx)
            .category(forum.category)
            .map(|c| c.name.clone())
            .unwrap_or_default();
        let pinned = self.pinned == Some(forum.id);
        let forum_id = forum.id;
        let focused = self.filter.read(cx).is_focused(window);
        let keyboard = focused || self.focus.is_focused(window);
        let start = self.page.range().start;
        let cards = self
            .page
            .range()
            .map(|ix| {
                let cursor = keyboard && ix == self.page.selected;
                match &threads[ix] {
                    Card::Swarm { id, label, open, unread } => self.render_swarm(id, label, *open, *unread, cursor, cx),
                    Card::Post { post, inside } => {
                        let card = self.render_card(post, ix - start, now, cursor, cx);
                        if *inside { div().flex_none().w_full().pl(px(20.)).child(card).into_any_element() } else { card }
                    }
                }
            });
        let caption = if let Some((name, _)) = FILTERS
            .iter()
            .find(|(_, view)| *view == self.view && *view != PostFilter::All)
        {
            format!("{cat_name} · {name}")
        } else {
            format!("{cat_name} · {total} {}", if total == 1 { "post" } else { "posts" })
        };
        let header = mlc_ui_kit::panel::context(caption, cx)
            .child(
                IconButton::new("forum-search", if self.searching { icons::CLOSE } else { icons::SEARCH })
                    .tooltip(if self.searching {
                        format!("Close search · {}", keys::label("escape"))
                    } else {
                        format!("Search posts · {}", keys::label("secondary-f"))
                    })
                    .on_click(cx.listener(|this, _, w, cx| {
                        this.searching = !this.searching;
                        if this.searching {
                            this.filter.focus_handle(cx).focus(w, cx);
                        } else {
                            this.filter.update(cx, |input, cx| input.clear(cx));
                            this.focus.focus(w, cx);
                        }
                        cx.notify();
                    })),
            )
            .child(
                IconButton::new("forum-options-toggle", icons::PROJECT_OPTIONS)
                    .selected(self.view != PostFilter::All || self.sort != PostSort::Active || pinned)
                    .tooltip("Forum actions, filters and sorting")
                    .on_click(cx.listener(|this, ev: &gpui::ClickEvent, w, cx| {
                        this.options = Some(ev.position());
                        this.focus.focus(w, cx);
                        cx.notify();
                    })),
            )
            .child(
                IconButton::new("forum-new-post", icons::PLUS)
                    .tooltip("New post")
                    .on_click(move |_, _, cx| open_dialog(DialogRequest::NewPost { forum: forum_id }, cx)),
            );
        root.child(header)
            .when_some(self.options, |d, pos| {
                d.child(options_menu(pos, self.actions(forum_id, forum.category, cx), window))
            })
            .when(self.searching, |d| d.child(search(&self.filter, window, cx)))
            .when_some(
                forum.topic.clone().filter(|topic| !topic.is_empty() && !self.searching),
                |d, topic| {
                    d.child(
                        div()
                            .truncate()
                            .text_size(theme.metrics.text_sm)
                            .text_color(c.text_muted)
                            .child(topic),
                    )
                },
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .scroll_y("forum-cards")
                    .track_scroll(&self.page.scroll)
                    .when(threads.is_empty(), |d| {
                        d.child(
                            div()
                                .flex()
                                .flex_1()
                                .justify_center()
                                .flex_col()
                                .items_center()
                                .gap(px(10.))
                                .p(px(16.))
                                .child(glyph(if total == 0 { icons::FORUM } else { icons::SEARCH }, 26.))
                                .text_color(c.text_muted)
                                .child(if total == 0 { "No posts yet" } else { "No matching posts" })
                                .when(total > 0, |d| {
                                    d.child(Button::subtle("reset-posts", "Clear filters").size(ButtonSize::Sm).on_click(
                                        cx.listener(|this, _, w, cx| {
                                            this.view = PostFilter::All;
                                            this.searching = false;
                                            this.filter.update(cx, |i, cx| i.clear(cx));
                                            this.page.reset();
                                            this.focus.focus(w, cx);
                                            cx.notify();
                                        }),
                                    ))
                                }),
                        )
                    })
                    .children(cards),
            )
            .when(focused || self.page.is_paged(), |d| {
                d.child(self.page.footer(
                    "post",
                    if self.searching {
                        self.filter.focus_handle(cx)
                    } else {
                        self.focus.clone()
                    },
                    focused,
                    |this: &mut Self| &mut this.page,
                    cx,
                ))
            })
            .into_any_element()
    }
}

impl Widget for ForumWidget {
    fn kind(&self) -> SharedString {
        "forum".into()
    }
    fn title(&self, cx: &App) -> SharedString {
        self.forum(cx)
            .and_then(|f| self.store.read(cx).channel(f).map(|c| c.name.clone()))
            .map(SharedString::from)
            .unwrap_or_else(|| "Forum".into())
    }
    fn icon(&self, _cx: &App) -> Option<SharedString> {
        Some(icons::FORUM.into())
    }
    fn save_state(&self, cx: &App) -> Value {
        let mut state = serde_json::Map::new();
        if let Some(f) = self.pinned {
            state.insert("forum".into(), json!(f.to_string()));
        }
        let query = self.filter.read(cx).text();
        if !query.trim().is_empty() {
            state.insert("filter".into(), json!(query));
        }
        if self.view != PostFilter::All {
            state.insert("view".into(), json!(self.view.key()));
        }
        if self.sort != PostSort::Active {
            state.insert("sort".into(), json!(self.sort.key()));
        }
        if !self.open_swarms.is_empty() {
            let mut open: Vec<_> = self.open_swarms.iter().collect();
            open.sort();
            state.insert("open_workflows".into(), json!(open));
        }
        if state.is_empty() { Value::Null } else { Value::Object(state) }
    }
    fn focus_handle(&self, cx: &App) -> Option<FocusHandle> {
        Some(if self.searching && self.forum(cx).is_some() {
            self.filter.focus_handle(cx)
        } else {
            self.focus.clone()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::tests::fixture;

    #[test]
    fn post_views_search_tags_and_sort_by_creation_or_activity() {
        let mut f = fixture();
        let id = f.threads[0];
        let row = f
            .state
            .threads
            .get_mut(&f.forum)
            .unwrap()
            .iter_mut()
            .find(|t| t.id == id)
            .unwrap();
        row.tags.push("Release".into());
        row.updated_ms = 50_000;
        let room = Room::thread(f.forum, id);
        f.state.unread.insert(room, 2);
        f.state.agents.get_mut(&f.agent).unwrap().room = room;
        let find = |query: &str, view, sort| {
            posts(&f.state, f.forum, query, view, sort)
                .into_iter()
                .map(|p| p.thread.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(find("#release Atlas", PostFilter::Unread, PostSort::Active), vec![id]);
        assert_eq!(find("", PostFilter::All, PostSort::Active)[0], id);
        assert_eq!(find("", PostFilter::All, PostSort::Newest)[0], f.threads[7]);
        assert_eq!(find("", PostFilter::Unassigned, PostSort::Title).len(), 7);
        assert!(find("#rel", PostFilter::All, PostSort::Active).is_empty());
    }

    #[test]
    fn mentions_only_match_the_assigned_agent() {
        let mut f = fixture();
        f.state.agents.get_mut(&f.agent).unwrap().room = Room::thread(f.forum, f.threads[3]);
        let matches = posts(&f.state, f.forum, "@Atlas", PostFilter::All, PostSort::Active);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].thread.id, f.threads[3]);
        assert!(posts(&f.state, f.forum, "@task", PostFilter::All, PostSort::Active).is_empty());
    }

    #[test]
    fn a_live_agent_represents_its_post_over_a_finished_one() {
        let mut f = fixture();
        let post = f.threads[2];
        let room = Room::thread(f.forum, post);
        // Atlas (thinking, created at 5) and a newer finished agent share the post.
        f.state.agents.get_mut(&f.agent).unwrap().room = room;
        let mut done = f.state.agents[&f.agent].clone();
        done.id = AgentId::new();
        done.spec.name = "Quill".into();
        done.state = AgentState::Finished { summary: "shipped".into() };
        done.created_ms = 50;
        f.state.agents.insert(done.id, done);
        let pick = |state: &StoreState| {
            posts(state, f.forum, "", PostFilter::All, PostSort::Active)
                .into_iter()
                .find(|p| p.thread.id == post)
                .and_then(|p| p.agent.map(|a| a.spec.name.clone()))
        };
        assert_eq!(pick(&f.state).as_deref(), Some("Atlas"), "finished counts as not live");
        // Among agents that are not live, the newest one wins.
        f.state.agents.get_mut(&f.agent).unwrap().state = AgentState::Stopped;
        assert_eq!(pick(&f.state).as_deref(), Some("Quill"));
        // A post whose only agents are done is still assigned.
        let unassigned = posts(&f.state, f.forum, "", PostFilter::Unassigned, PostSort::Active);
        assert!(unassigned.iter().all(|p| p.thread.id != post));
        assert_eq!(posts(&f.state, f.forum, "@quill", PostFilter::All, PostSort::Active).len(), 1);
    }

    #[test]
    fn forum_resolution() {
        let mut f = fixture();
        // Nothing selected → first forum of the first category that has one.
        assert_eq!(resolve_forum(&f.state, None, None), Some(f.forum));
        // A pinned non-forum is ignored.
        assert_eq!(resolve_forum(&f.state, Some(f.general), None), Some(f.forum));
        // Selected thread wins over focus.
        f.state.select_room(Some(Room::thread(f.forum, f.threads[1])));
        assert_eq!(resolve_forum(&f.state, None, Some(ChannelId::new())), Some(f.forum));
        // An empty project shouldn't expose creation actions for a previous project's forum.
        f.state.select_room(None);
        f.state.select_category(Some(f.cat_b));
        assert_eq!(resolve_forum(&f.state, None, None), None);
        assert_eq!(resolve_forum(&f.state, None, Some(f.forum)), None);
        assert_eq!(resolve_forum(&f.state, Some(f.forum), None), Some(f.forum));
        // Unknown ids resolve to nothing when no forum exists at all.
        let empty = StoreState::new();
        assert_eq!(resolve_forum(&empty, Some(f.forum), Some(f.forum)), None);
    }

    #[test]
    fn the_posts_of_a_workflow_are_one_group() {
        let mut f = fixture();
        crate::swarms::tests::swarm(&mut f, "wf_a", "csv", WorkflowState::Done, 6);
        let titles = |state: &StoreState, open: Option<&HashSet<WorkflowId>>| {
            grouped(state, f.forum, posts(state, f.forum, "", PostFilter::All, PostSort::Newest), open)
                .iter()
                .map(|c| match c {
                    Card::Swarm { label, open, .. } => format!("{label}{}", if *open { " v" } else { "" }),
                    Card::Post { post, inside } => format!("{}{}", if *inside { "  " } else { "" }, post.thread.title),
                })
                .collect::<Vec<_>>()
        };
        let closed = HashSet::new();
        assert_eq!(titles(&f.state, Some(&closed)), ["task 7", "task 6", "csv: 6 agents, 6 at work"]);
        let open: HashSet<_> = ["wf_a".to_string()].into();
        assert_eq!(titles(&f.state, Some(&open))[2..5], ["csv: 6 agents, 6 at work v", "  task 5", "  task 4"].map(String::from));
        assert_eq!(titles(&f.state, None).len(), 8, "a search lists what it finds");
        f.state.unread.extend([(Room::thread(f.forum, f.threads[1]), 3), (Room::thread(f.forum, f.threads[7]), 5)]);
        let count = |open: &HashSet<WorkflowId>| {
            let cards = grouped(&f.state, f.forum, posts(&f.state, f.forum, "", PostFilter::All, PostSort::Newest), Some(open));
            cards.iter().find_map(|c| if let Card::Swarm { unread, .. } = c { Some(*unread) } else { None })
        };
        assert_eq!((count(&closed), count(&open)), (Some(3), Some(0)), "the folded group counts what it hides");
        f.state.select_room(Some(Room::thread(f.forum, f.threads[2])));
        assert_eq!(titles(&f.state, Some(&closed))[3..], ["  task 2".to_string()]);
    }
}
