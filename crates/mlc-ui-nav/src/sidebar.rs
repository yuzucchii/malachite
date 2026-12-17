//! `SidebarWidget`: app header, "New agent", the category → channel / forum →
//! thread tree with presence and attention, and the account row.

use crate::forms::DialogRequest;
use crate::overlay::{focus_forum, focused_forum, open_dialog, overlay_entity, toggle_palette};
use crate::status::{AgentActivity, provider_label};
use crate::time::format_relative;
use crate::tree::{NavRow, RoomFlags, TreeOptions, flatten_tree};
use gpui::prelude::*;
use gpui::{
    AnchoredPositionMode, AnyElement, App, ClickEvent, Context, Entity, FocusHandle, FontWeight, MouseButton,
    MouseDownEvent, Pixels, Point, ScrollHandle, SharedString, Subscription, Task, Window, anchored, deferred, div, px,
};
use mlc_protocol::*;
use mlc_ui_kit::{
    Avatar, Badge, Button, ButtonSize, Chip, DotStatus, IconButton, Kbd, ListRow, Menu, StatusDot, icons,
};
use mlc_ui_state::{AppStore, ConnectionState};
use mlc_ui_theme::ActiveTheme;
use mlc_ui_workspace::Widget;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq)]
enum MenuTarget {
    Category(CategoryId),
    Channel(ChannelId),
    Forum(ChannelId),
    Account(ProviderId),
}

struct OpenMenu {
    target: MenuTarget,
    position: Point<Pixels>,
}

pub struct SidebarWidget {
    store: Entity<AppStore>,
    opts: TreeOptions,
    menu: Option<OpenMenu>,
    focus: FocusHandle,
    scroll: ScrollHandle,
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
        ..TreeOptions::default()
    }
}

/// Inverse of [`tree_options_from_state`].
pub fn tree_options_to_state(opts: &TreeOptions) -> Value {
    json!({
        "collapsed": ids_json(&opts.collapsed_categories),
        "collapsed_forums": ids_json(&opts.collapsed_forums),
        "expanded_forums": ids_json(&opts.expanded_forums),
    })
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
        let subs = vec![
            cx.observe(&store, |_, _, cx| cx.notify()),
            cx.observe(&overlay, |_, _, cx| cx.notify()),
            cx.on_release(move |_, cx| {
                let ov = overlay_entity(cx);
                ov.update(cx, |o, _| o.release_fallback(me));
            }),
        ];
        Self {
            store,
            opts: tree_options_from_state(&state),
            menu: None,
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            _subs: subs,
            _tick: tick(cx, Duration::from_secs(30)),
        }
    }

    pub fn tree_options(&self) -> &TreeOptions { &self.opts }

    /// The rows currently shown.
    pub fn rows(&self, cx: &App) -> Vec<NavRow> { flatten_tree(self.store.read(cx), &self.opts) }

    pub fn toggle_category(&mut self, id: CategoryId, cx: &mut Context<Self>) {
        if !self.opts.collapsed_categories.remove(&id) {
            self.opts.collapsed_categories.insert(id);
        }
        cx.notify();
    }

    pub fn toggle_forum(&mut self, id: ChannelId, cx: &mut Context<Self>) {
        if !self.opts.collapsed_forums.remove(&id) {
            self.opts.collapsed_forums.insert(id);
        }
        cx.notify();
    }

    /// Activate a row as if clicked.
    pub fn activate_row(&mut self, row: &NavRow, cx: &mut Context<Self>) {
        match row {
            NavRow::Category { id, .. } => {
                let id = *id;
                self.toggle_category(id, cx);
                self.store.update(cx, |s, cx| s.select_category(Some(id), cx));
            }
            NavRow::Channel { .. } | NavRow::Thread { .. } => {
                let room = row.room();
                self.store.update(cx, |s, cx| s.select_room(room, cx));
            }
            NavRow::Forum { id, category, .. } => {
                let (id, category) = (*id, *category);
                self.opts.collapsed_forums.remove(&id);
                focus_forum(Some(id), cx);
                self.store.update(cx, |s, cx| s.select_category(Some(category), cx));
                cx.notify();
            }
            NavRow::MoreThreads { forum, .. } => {
                self.opts.expanded_forums.insert(*forum);
                cx.notify();
            }
            NavRow::EmptyCategory { category } => {
                open_dialog(DialogRequest::NewChannel { category: *category, kind: ChannelKind::Text }, cx)
            }
        }
    }

    fn open_menu(&mut self, target: MenuTarget, position: Point<Pixels>, cx: &mut Context<Self>) {
        self.menu = Some(OpenMenu { target, position });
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

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let s = self.store.read(cx);
        let (dot, label, pulse) = match &s.connection {
            ConnectionState::Connected => (DotStatus::Online, "Connected".to_string(), false),
            ConnectionState::Connecting => (DotStatus::Waiting, "Connecting…".to_string(), true),
            ConnectionState::Disconnected { error } => (DotStatus::Error, format!("Disconnected: {error}"), false),
        };
        let source = s.source_name();
        div()
            .flex()
            .items_center()
            .justify_between()
            .h(t.metrics.header_height)
            .px(px(12.))
            .flex_none()
            .child(
                div()
                    .id("nav-app-title")
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().text_color(t.colors.accent).text_size(t.metrics.text_lg).child("◆"))
                    .child(div().text_size(t.metrics.text_lg).font_weight(FontWeight::BOLD).child("Malachite"))
                    .child(StatusDot::new(dot).pulse(pulse))
                    .tooltip(mlc_ui_kit::Tooltip::text(label))
                    .when(source == "mock", |d| d.child(Chip::new("mock").color(t.colors.warning))),
            )
            .child(
                IconButton::new("nav-search", icons::SEARCH)
                    .tooltip("Jump to… (⌘K)")
                    .on_click(|_, _, cx| toggle_palette(cx)),
            )
    }

    fn room_end(&self, flags: &RoomFlags, time: Option<String>, cx: &App) -> Option<AnyElement> {
        let t = cx.theme();
        let mut parts: Vec<AnyElement> = Vec::new();
        if let Some(time) = time {
            parts.push(div().text_size(t.metrics.text_xs).text_color(t.colors.text_faint).child(time).into_any_element());
        }
        if flags.attention {
            parts.push(div().text_color(t.colors.warning).text_size(t.metrics.text_sm).child(icons::WARNING).into_any_element());
        }
        if flags.unread > 0 {
            parts.push(Badge::count(flags.unread as usize).into_any_element());
        }
        if let Some(a) = &flags.agent {
            parts.push(StatusDot::new(a.activity.dot()).pulse(a.activity.animated()).into_any_element());
        }
        (!parts.is_empty()).then(|| div().flex().items_center().gap(px(5.)).children(parts).into_any_element())
    }

    fn agent_detail(flags: &RoomFlags) -> Option<String> {
        let a = flags.agent.as_ref()?;
        Some(match a.activity {
            AgentActivity::Idle | AgentActivity::Stopped => a.name.clone(),
            _ => format!("{} · {}", a.name, a.state_label),
        })
    }

    fn render_row(&self, row: NavRow, now: Millis, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme().clone();
        let key = row.key();
        let row_for_click = row.clone();
        let click = cx.listener(move |this, _: &ClickEvent, _, cx| {
            this.close_menu(cx);
            this.activate_row(&row_for_click, cx);
        });
        match row {
            NavRow::Category { id, name, collapsed, attention, live_agents } => {
                let selected = self.store.read(cx).selected_category == Some(id);
                div()
                    .id(SharedString::from(key))
                    .group("nav-cat")
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .h(px(28.))
                    .mt(px(10.))
                    .px(px(4.))
                    .rounded(t.metrics.radius_sm)
                    .cursor_pointer()
                    .text_size(t.metrics.text_xs)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if selected { t.colors.text } else { t.colors.text_muted })
                    .hover(|s| s.text_color(t.colors.text))
                    .child(div().w(px(12.)).text_size(px(10.)).child(if collapsed { icons::CHEVRON_RIGHT } else { icons::CHEVRON_DOWN }))
                    .child(div().flex_1().min_w_0().truncate().child(name.to_uppercase()))
                    .when(attention, |d| d.child(div().text_color(t.colors.warning).child(icons::WARNING)))
                    .when(live_agents > 0, |d| {
                        d.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(3.))
                                .text_color(t.colors.text_faint)
                                .child(icons::AGENT)
                                .child(live_agents.to_string()),
                        )
                    })
                    .child(
                        IconButton::new(SharedString::from(format!("nav-cat-plus-{id}")), icons::PLUS)
                            .size(ButtonSize::Xs)
                            .tooltip("Create…")
                            .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
                                this.open_menu(MenuTarget::Category(id), ev.position(), cx)
                            })),
                    )
                    .on_click(click)
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev: &MouseDownEvent, _, cx| this.open_menu(MenuTarget::Category(id), ev.position, cx)),
                    )
                    .into_any_element()
            }
            NavRow::Channel { id, name, flags, .. } => {
                let mut r = ListRow::new(SharedString::from(key), name)
                    .icon(icons::HASH)
                    .selected(flags.selected)
                    .attention(flags.attention)
                    .muted(flags.unread == 0 && !flags.selected && flags.agent.is_none())
                    .on_click(click)
                    .on_secondary_click(cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                        this.open_menu(MenuTarget::Channel(id), ev.position, cx)
                    }));
                if let Some(d) = Self::agent_detail(&flags) {
                    r = r.detail(d);
                }
                if let Some(end) = self.room_end(&flags, None, cx) {
                    r = r.end(end);
                }
                r.into_any_element()
            }
            NavRow::Forum { id, name, collapsed, thread_count, unread, attention, contains_selection, .. } => {
                let focused = focused_forum(cx) == Some(id) && !contains_selection;
                let end = div()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .when(collapsed && attention, |d| d.child(div().text_color(t.colors.warning).child(icons::WARNING)))
                    .when(collapsed && unread > 0, |d| d.child(Badge::count(unread as usize)))
                    .child(
                        IconButton::new(SharedString::from(format!("nav-forum-new-{id}")), icons::PLUS)
                            .size(ButtonSize::Xs)
                            .tooltip("New post")
                            .on_click(move |_, _, cx| open_dialog(DialogRequest::NewPost { forum: id }, cx)),
                    )
                    .child(
                        IconButton::new(
                            SharedString::from(format!("nav-forum-fold-{id}")),
                            if collapsed { icons::CHEVRON_RIGHT } else { icons::CHEVRON_DOWN },
                        )
                        .size(ButtonSize::Xs)
                        .tooltip(if collapsed { "Show posts" } else { "Hide posts" })
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_forum(id, cx))),
                    );
                ListRow::new(SharedString::from(key), name)
                    .icon(icons::FORUM)
                    .detail(if thread_count == 1 { "1 post".to_string() } else { format!("{thread_count} posts") })
                    .selected(focused)
                    .muted(!contains_selection && !focused)
                    .end(end)
                    .on_click(click)
                    .on_secondary_click(cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                        this.open_menu(MenuTarget::Forum(id), ev.position, cx)
                    }))
                    .into_any_element()
            }
            NavRow::Thread { title, updated_ms, flags, .. } => {
                let mut r = ListRow::new(SharedString::from(key), title)
                    .icon(icons::THREAD)
                    .indent(px(14.))
                    .height(px(27.))
                    .selected(flags.selected)
                    .attention(flags.attention)
                    .muted(flags.unread == 0 && !flags.selected)
                    .on_click(click);
                if let Some(end) = self.room_end(&flags, Some(format_relative(now, updated_ms)), cx) {
                    r = r.end(end);
                }
                r.into_any_element()
            }
            NavRow::MoreThreads { hidden, .. } => ListRow::new(SharedString::from(key), format!("Show {hidden} more"))
                .indent(px(30.))
                .height(px(24.))
                .muted(true)
                .on_click(click)
                .into_any_element(),
            NavRow::EmptyCategory { .. } => ListRow::new(SharedString::from(key), "No channels yet — add one")
                .icon(icons::PLUS)
                .muted(true)
                .on_click(click)
                .into_any_element(),
        }
    }

    fn render_account(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let auth = self.store.read(cx).auth.clone();
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.))
            .px(px(10.))
            .py(px(8.))
            .border_t_1()
            .border_color(t.colors.border)
            .child(Avatar::new("You").glyph(icons::USER).size(px(26.)).status(Some(DotStatus::Online)))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .flex_wrap()
                    .gap(px(4.))
                    .when(auth.is_empty(), |d| d.child(div().text_size(t.metrics.text_xs).text_color(t.colors.text_faint).child("No providers")))
                    .children(auth.into_iter().enumerate().map(|(ix, a)| {
                        let (color, tip) = match &a.state {
                            AuthState::SignedIn { account, .. } => {
                                (t.colors.success, format!("Signed in{}", account.as_ref().map(|a| format!(" as {a}")).unwrap_or_default()))
                            }
                            AuthState::SignedOut => (t.colors.text_faint, "Signed out — click to sign in".to_string()),
                            AuthState::External { detail } => (t.colors.info, detail.clone()),
                            AuthState::Error { message } => (t.colors.danger, message.clone()),
                        };
                        let provider = a.provider.clone();
                        Chip::new(provider_label(&a.provider))
                            .id(("nav-auth", ix))
                            .icon("●")
                            .color(color)
                            .tooltip(tip)
                            .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
                                this.open_menu(MenuTarget::Account(provider.clone()), ev.position(), cx)
                            }))
                    })),
            )
            .child(
                IconButton::new("nav-new-project", icons::FOLDER)
                    .tooltip("Add project")
                    .on_click(|_, _, cx| open_dialog(DialogRequest::NewCategory, cx)),
            )
    }

    fn render_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.menu.as_ref()?;
        let close = cx.listener(|this, _: &(), _, cx| this.close_menu(cx));
        let m = Menu::new("nav-context-menu").min_width(px(200.));
        let m = match menu.target.clone() {
            MenuTarget::Category(cat) => {
                let name = self.store.read(cx).category(cat).map(|c| c.name.clone()).unwrap_or_default();
                m.header(name)
                    .item_with(Some(icons::SPARK.into()), "New agent…", Some("⌘N".into()), cx.listener(move |this, _, _, cx| {
                        this.close_menu(cx);
                        open_dialog(DialogRequest::SpawnAgent { category: Some(cat), forum: None }, cx);
                    }))
                    .item_with(Some(icons::HASH.into()), "New text channel…", None, cx.listener(move |this, _, _, cx| {
                        this.close_menu(cx);
                        open_dialog(DialogRequest::NewChannel { category: cat, kind: ChannelKind::Text }, cx);
                    }))
                    .item_with(Some(icons::FORUM.into()), "New forum…", None, cx.listener(move |this, _, _, cx| {
                        this.close_menu(cx);
                        open_dialog(DialogRequest::NewChannel { category: cat, kind: ChannelKind::Forum }, cx);
                    }))
                    .separator()
                    .item_with(Some(icons::REFRESH.into()), "Reindex code", None, cx.listener(move |this, _, _, cx| {
                        this.close_menu(cx);
                        this.store.update(cx, |s, cx| s.reindex(cat, cx)).detach();
                    }))
                    .danger_item("Delete project…", cx.listener(move |this, _, _, cx| {
                        this.close_menu(cx);
                        open_dialog(DialogRequest::DeleteCategory(cat), cx);
                    }))
            }
            MenuTarget::Channel(ch) => {
                let category = self.store.read(cx).channel(ch).map(|c| c.category);
                m.item_with(Some(icons::SPARK.into()), "New agent…", None, cx.listener(move |this, _, _, cx| {
                    this.close_menu(cx);
                    open_dialog(DialogRequest::SpawnAgent { category, forum: None }, cx);
                }))
                .separator()
                .danger_item("Delete channel…", cx.listener(move |this, _, _, cx| {
                    this.close_menu(cx);
                    open_dialog(DialogRequest::DeleteChannel(ch), cx);
                }))
            }
            MenuTarget::Forum(forum) => m
                .item_with(Some(icons::PLUS.into()), "New post…", None, cx.listener(move |this, _, _, cx| {
                    this.close_menu(cx);
                    open_dialog(DialogRequest::NewPost { forum }, cx);
                }))
                .item_with(Some(icons::SPARK.into()), "New agent in a post…", None, cx.listener(move |this, _, _, cx| {
                    this.close_menu(cx);
                    open_dialog(DialogRequest::SpawnAgent { category: None, forum: Some(forum) }, cx);
                }))
                .separator()
                .danger_item("Delete forum…", cx.listener(move |this, _, _, cx| {
                    this.close_menu(cx);
                    open_dialog(DialogRequest::DeleteChannel(forum), cx);
                })),
            MenuTarget::Account(provider) => {
                let state = self.store.read(cx).auth_for(&provider).map(|a| a.state.clone());
                let m = m.header(provider_label(&provider));
                let m = match state {
                    Some(AuthState::SignedIn { .. }) => {
                        let p = provider.clone();
                        m.item("Sign out", cx.listener(move |this, _, _, cx| {
                            this.close_menu(cx);
                            let p = p.clone();
                            this.store.update(cx, |s, cx| s.logout(p, cx)).detach();
                        }))
                    }
                    Some(AuthState::External { detail }) => m.disabled_item(detail),
                    _ => {
                        let p = provider.clone();
                        m.item("Sign in…", cx.listener(move |this, _, _, cx| {
                            this.close_menu(cx);
                            let task = this.store.update(cx, |s, cx| s.login(p.clone(), cx));
                            cx.spawn(async move |_, cx| {
                                if let Ok(url) = task.await
                                    && !url.is_empty() {
                                        cx.update(|cx| cx.open_url(&url));
                                    }
                            })
                            .detach();
                        }))
                    }
                };
                m.separator().item("Refresh status", cx.listener(|this, _, _, cx| {
                    this.close_menu(cx);
                    this.store.update(cx, |s, cx| s.refresh_auth(cx)).detach();
                }))
            }
        };
        Some(
            deferred(
                anchored()
                    .position_mode(AnchoredPositionMode::Window)
                    .position(menu.position)
                    .snap_to_window_with_margin(px(8.))
                    .child(m.on_dismiss(close)),
            )
            .priority(5)
            .into_any_element(),
        )
    }
}

impl Render for SidebarWidget {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let now = now_ms();
        let rows = self.rows(cx);
        let has_categories = !self.store.read(cx).categories.is_empty();
        let rendered: Vec<AnyElement> = rows.into_iter().map(|r| self.render_row(r, now, cx)).collect();
        let me = cx.entity_id();
        let overlay = overlay_entity(cx);
        let host_overlay = overlay.update(cx, |o, _| o.claim_fallback(me));
        let menu = self.render_menu(cx);

        div()
            .id("nav-sidebar")
            .key_context("MlcSidebar")
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .bg(t.colors.sidebar)
            .text_color(t.colors.text)
            .font_family(t.fonts.ui.clone())
            .text_size(t.metrics.text_base)
            .child(self.render_header(cx))
            .child(
                div().px(px(10.)).pb(px(6.)).flex_none().child(
                    Button::primary("nav-new-agent", "New agent")
                        .icon(icons::PLUS)
                        .size(ButtonSize::Lg)
                        .full_width()
                        .tooltip("Spawn an agent (⌘N)")
                        .on_click(cx.listener(|this, _, _, cx| this.new_agent(cx))),
                ),
            )
            .child(
                div()
                    .id("nav-tree")
                    .track_scroll(&self.scroll)
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(px(6.))
                    .pb(px(10.))
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .children(rendered)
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
                                .child("No projects yet.")
                                .child(
                                    Button::subtle("nav-empty-add", "Add project")
                                        .icon(icons::FOLDER)
                                        .on_click(|_, _, cx| open_dialog(DialogRequest::NewCategory, cx)),
                                ),
                        )
                    })
                    .when(has_categories, |d| {
                        d.child(
                            div().mt(px(10.)).child(
                                ListRow::new("nav-add-project", "Add project")
                                    .icon(icons::PLUS)
                                    .muted(true)
                                    .on_click(|_, _, cx| open_dialog(DialogRequest::NewCategory, cx)),
                            ),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .px(px(8.))
                            .pt(px(8.))
                            .text_size(t.metrics.text_xs)
                            .text_color(t.colors.text_faint)
                            .child(Kbd::new("⌘K"))
                            .child("jump to"),
                    ),
            )
            .child(self.render_account(cx))
            .children(menu)
            .when(host_overlay, |d| d.child(overlay))
    }
}

impl Widget for SidebarWidget {
    fn kind(&self) -> SharedString { "sidebar".into() }
    fn title(&self, _cx: &App) -> SharedString { "Projects".into() }
    fn icon(&self, _cx: &App) -> Option<SharedString> { Some(icons::FOLDER.into()) }
    fn save_state(&self, _cx: &App) -> Value { tree_options_to_state(&self.opts) }
    fn focus_handle(&self, _cx: &App) -> Option<FocusHandle> { Some(self.focus.clone()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_roundtrip() {
        let mut o = TreeOptions::default();
        o.collapsed_categories.insert(CategoryId::new());
        o.collapsed_forums.insert(ChannelId::new());
        o.expanded_forums.insert(ChannelId::new());
        let v = tree_options_to_state(&o);
        assert_eq!(tree_options_from_state(&v), o);
        assert_eq!(tree_options_from_state(&Value::Null), TreeOptions::default());
        assert_eq!(tree_options_from_state(&json!({"collapsed": ["garbage", 3]})), TreeOptions::default());
    }
}
