//! `ForumWidget`: the posts of one forum as cards, with "New post".
//!
//! It follows the navigation (the forum of the selected room, else the forum
//! last clicked in the sidebar, else the first forum of the selected project)
//! unless pinned to a forum (`{"forum": "<id>"}` state).

use crate::forms::DialogRequest;
use crate::overlay::{focus_forum, focused_forum, open_dialog, overlay_entity};
use crate::sidebar::tick;
use crate::status::{AgentActivity, agent_state_short};
use crate::time::format_relative_long;
use crate::tree::sorted_threads;
use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Entity, FocusHandle, FontWeight, SharedString, Subscription, Task, Window, div, px};
use mlc_protocol::*;
use mlc_ui_kit::{
    Avatar, Badge, Button, ButtonSize, Chip, IconButton, InputEvent, Label, ListRow, StatusDot, TextInput, fuzzy_match,
    icons,
};
use mlc_ui_state::{AppStore, StoreState};
use mlc_ui_theme::ActiveTheme;
use mlc_ui_workspace::Widget;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::time::Duration;

pub struct ForumWidget {
    store: Entity<AppStore>,
    pinned: Option<ChannelId>,
    filter: Entity<TextInput>,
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
    if let Some(f) = focused.filter(|f| is_forum(*f)) {
        return Some(f);
    }
    let first_in = |cat: CategoryId| state.channels_of(cat).iter().find(|c| c.kind == ChannelKind::Forum).map(|c| c.id);
    let cat = state.selected_room.and_then(|r| state.category_of_room(r)).or(state.selected_category);
    cat.and_then(first_in).or_else(|| state.categories.iter().find_map(|c| first_in(c.id)))
}

impl ForumWidget {
    pub fn new(state: Value, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let overlay = overlay_entity(cx);
        let pinned = state.get("forum").and_then(Value::as_str).and_then(|s| s.parse().ok());
        let query = state.get("filter").and_then(Value::as_str).unwrap_or_default().to_string();
        let filter = cx.new(|cx| TextInput::single_line(cx).placeholder("Filter posts…").with_text(query));
        let subs = vec![
            crate::observe_meta(&store, cx),
            cx.observe(&overlay, |_, _, cx| cx.notify()),
            cx.subscribe(&filter, |_, _, _: &InputEvent, cx| cx.notify()),
        ];
        Self {
            store,
            pinned,
            filter,
            requested: HashSet::new(),
            focus: cx.focus_handle(),
            _subs: subs,
            _tick: tick(cx, Duration::from_secs(30)),
        }
    }

    /// The forum currently shown.
    pub fn forum(&self, cx: &App) -> Option<ChannelId> { resolve_forum(self.store.read(cx), self.pinned, focused_forum(cx)) }

    pub fn pinned(&self) -> Option<ChannelId> { self.pinned }

    pub fn set_pinned(&mut self, forum: Option<ChannelId>, cx: &mut Context<Self>) {
        self.pinned = forum;
        cx.notify();
    }

    /// Visible threads of the current forum after the filter.
    pub fn visible_threads(&self, cx: &App) -> Vec<ForumThread> {
        let Some(forum) = self.forum(cx) else { return Vec::new() };
        let query = self.filter.read(cx).text().trim().to_string();
        sorted_threads(self.store.read(cx), forum)
            .into_iter()
            .filter(|t| query.is_empty() || fuzzy_match(&query, &format!("{} {}", t.title, t.tags.join(" "))).is_some())
            .cloned()
            .collect()
    }

    fn render_card(&self, t: &ForumThread, now: Millis, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let c = &theme.colors;
        let s = self.store.read(cx);
        let room = Room::thread(t.channel, t.id);
        let selected = s.selected_room == Some(room);
        let attention = s.room_needs_attention(room);
        let unread = s.unread.get(&room).copied().unwrap_or(0);
        let agent = s.agent_in_room(room).cloned();
        // Metadata only: thread histories are not loaded for the cards.
        let last_text = s.room_preview(room).map(str::to_string);
        let border = if attention {
            c.warning
        } else if selected {
            c.accent
        } else {
            c.border
        };
        let store = self.store.clone();
        div()
            .id(SharedString::from(format!("forum-card-{}", t.id)))
            .flex()
            .flex_col()
            .gap(px(6.))
            .p(px(12.))
            .rounded(theme.metrics.radius)
            .border_1()
            .border_color(border)
            .bg(if selected { c.selected } else { c.surface })
            .cursor_pointer()
            .hover(|st| st.border_color(c.border_strong))
            .on_click(move |_, _, cx| store.update(cx, |s, cx| s.select_room(Some(room), cx)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().flex_1().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(t.title.clone()))
                    .when(attention, |d| d.child(div().text_color(c.warning).child(icons::WARNING)))
                    .when(unread > 0, |d| d.child(Badge::count(unread as usize))),
            )
            .when(!t.tags.is_empty(), |d| {
                d.child(div().flex().flex_wrap().gap(px(4.)).children(t.tags.iter().map(|tag| Chip::new(format!("#{tag}")))))
            })
            .when_some(last_text, |d, text| {
                let preview: String = text.lines().next().unwrap_or("").chars().take(160).collect();
                d.child(div().text_size(theme.metrics.text_sm).text_color(c.text_muted).truncate().child(preview))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .text_size(theme.metrics.text_xs)
                    .text_color(c.text_faint)
                    .map(|d| match &agent {
                        Some(a) => {
                            let act = AgentActivity::of(&a.state);
                            d.child(Avatar::new(a.spec.name.clone()).size(px(18.)))
                                .child(div().text_color(c.text_muted).child(a.spec.name.clone()))
                                .child(StatusDot::new(act.dot()).pulse(act.animated()))
                                .child(agent_state_short(&a.state))
                        }
                        None => d.child("No agent"),
                    })
                    .child(div().flex_1())
                    .child(format!("active {}", format_relative_long(now, t.updated_ms))),
            )
            .into_any_element()
    }
}

impl Render for ForumWidget {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let c = theme.colors.clone();
        let forum_id = self.forum(cx);
        if let Some(f) = forum_id {
            let loaded = self.store.read(cx).threads.contains_key(&f);
            if !loaded && self.requested.insert(f) {
                self.store.update(cx, |s, cx| s.load_threads(f, cx)).detach();
            }
        }
        let forum = forum_id.and_then(|f| self.store.read(cx).channel(f).cloned());
        let root = div()
            .id("nav-forum")
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .bg(c.background)
            .text_color(c.text)
            .font_family(theme.fonts.ui.clone())
            .text_size(theme.metrics.text_base);

        let Some(forum) = forum else {
            // No forum: list every forum to pick from.
            let s = self.store.read(cx);
            let forums: Vec<(ChannelId, String, String)> = s
                .categories
                .iter()
                .flat_map(|cat| {
                    s.channels_of(cat.id)
                        .iter()
                        .filter(|ch| ch.kind == ChannelKind::Forum)
                        .map(|ch| (ch.id, ch.name.clone(), cat.name.clone()))
                        .collect::<Vec<_>>()
                })
                .collect();
            let cat = s.selected_category.or_else(|| s.categories.first().map(|c| c.id));
            return root
                .p(px(16.))
                .gap(px(8.))
                .child(Label::new("No forum selected").bold())
                .child(Label::muted("Forums hold one post per task; each post is its own room.").small())
                .children(forums.into_iter().map(|(id, name, cat)| {
                    ListRow::new(SharedString::from(format!("forum-pick-{id}")), name)
                        .icon(icons::FORUM)
                        .detail(cat)
                        .on_click(move |_, _, cx| focus_forum(Some(id), cx))
                }))
                .when_some(cat, |d, cat| {
                    d.child(
                        div().pt(px(8.)).child(Button::subtle("forum-create", "New forum").icon(icons::PLUS).on_click(move |_, _, cx| {
                            open_dialog(DialogRequest::NewChannel { category: cat, kind: ChannelKind::Forum }, cx)
                        })),
                    )
                })
                .into_any_element();
        };

        let now = now_ms();
        let threads = self.visible_threads(cx);
        let total = self.store.read(cx).threads_of(forum.id).len();
        let cat_name = self.store.read(cx).category(forum.category).map(|c| c.name.clone()).unwrap_or_default();
        let pinned = self.pinned == Some(forum.id);
        let forum_id = forum.id;
        let cards: Vec<AnyElement> = threads.iter().map(|t| self.render_card(t, now, cx)).collect();

        root.child(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .gap(px(8.))
                .px(px(16.))
                .pt(px(12.))
                .pb(px(10.))
                .border_b_1()
                .border_color(c.border)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(div().text_color(c.text_muted).child(icons::FORUM))
                        .child(div().text_size(theme.metrics.text_lg).font_weight(FontWeight::SEMIBOLD).child(forum.name.clone()))
                        .child(div().text_size(theme.metrics.text_xs).text_color(c.text_faint).child(cat_name))
                        .child(div().flex_1())
                        .child(
                            IconButton::new("forum-pin", if pinned { "●" } else { "○" })
                                .selected(pinned)
                                .tooltip(if pinned { "Unpin (follow navigation)" } else { "Pin this forum" })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let next = if this.pinned == Some(forum_id) { None } else { Some(forum_id) };
                                    this.set_pinned(next, cx);
                                })),
                        )
                        .child(
                            IconButton::new("forum-agent", icons::SPARK)
                                .tooltip("New agent in a post")
                                .on_click(move |_, _, cx| open_dialog(DialogRequest::SpawnAgent { category: None, forum: Some(forum_id) }, cx)),
                        )
                        .child(
                            Button::primary("forum-new-post", "New post")
                                .icon(icons::PLUS)
                                .size(ButtonSize::Sm)
                                .on_click(move |_, _, cx| open_dialog(DialogRequest::NewPost { forum: forum_id }, cx)),
                        ),
                )
                .when_some(forum.topic.clone(), |d, topic| d.child(Label::muted(topic).small()))
                .child(self.filter.clone()),
        )
        .child(
            div()
                .id("forum-cards")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .p(px(12.))
                .flex()
                .flex_col()
                .gap(px(8.))
                .when(cards.is_empty(), |d| {
                    d.child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(8.))
                            .p(px(24.))
                            .text_color(c.text_muted)
                            .child(if total == 0 { "No posts yet." } else { "No posts match the filter." })
                            .when(total == 0, |d| {
                                d.child(Button::subtle("forum-empty-new", "Create the first post").icon(icons::PLUS).on_click(
                                    move |_, _, cx| open_dialog(DialogRequest::NewPost { forum: forum_id }, cx),
                                ))
                            }),
                    )
                })
                .children(cards),
        )
        .into_any_element()
    }
}

impl Widget for ForumWidget {
    fn kind(&self) -> SharedString { "forum".into() }
    fn title(&self, cx: &App) -> SharedString {
        self.forum(cx)
            .and_then(|f| self.store.read(cx).channel(f).map(|c| c.name.clone()))
            .map(SharedString::from)
            .unwrap_or_else(|| "Forum".into())
    }
    fn icon(&self, _cx: &App) -> Option<SharedString> { Some(icons::FORUM.into()) }
    /// Pinned forum and the post filter (`null` when both are default), so
    /// the dock can drop and recreate the widget.
    fn save_state(&self, cx: &App) -> Value {
        let mut state = serde_json::Map::new();
        if let Some(f) = self.pinned {
            state.insert("forum".into(), json!(f.to_string()));
        }
        let filter = self.filter.read(cx).text();
        if !filter.trim().is_empty() {
            state.insert("filter".into(), json!(filter));
        }
        if state.is_empty() { Value::Null } else { Value::Object(state) }
    }
    fn focus_handle(&self, _cx: &App) -> Option<FocusHandle> { Some(self.focus.clone()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::tests::fixture;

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
        // Selected category without forums → falls back to any forum.
        f.state.select_room(None);
        f.state.select_category(Some(f.cat_b));
        assert_eq!(resolve_forum(&f.state, None, None), Some(f.forum));
        // Unknown ids resolve to nothing when no forum exists at all.
        let empty = StoreState::new();
        assert_eq!(resolve_forum(&empty, Some(f.forum), Some(f.forum)), None);
    }
}
