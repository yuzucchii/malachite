//! Manual demo on mock data: `cargo run -p mlc-ui-chat --example chat_demo`.
//!
//! Opens a dock with a tiny room picker, the chat widget, and Diff / Symbols
//! tabs, all backed by `MockSource` (fake streaming agent, permission
//! requests every few turns, commits).

use std::sync::Arc;

use gpui::{
    App, AppContext as _, Bounds, Context, ElementId, Entity, IntoElement, ParentElement, Render, SharedString, Styled,
    TaskExt as _, Window, WindowBounds, WindowOptions, div, px, size,
};
use mlc_protocol::Room;
use mlc_ui_kit::{ListRow, SectionHeader, icons};
use mlc_ui_state::{AppStore, MockSource};
use mlc_ui_theme::ActiveTheme;
use mlc_ui_workspace::{AnyWidget, Axis, Dock, LayoutSnapshot, TreeSnapshot, Widget, WidgetSnapshot, register_widget};

/// Minimal room list (the real sidebar lives in mlc-ui-nav).
struct Rooms {
    store: Entity<AppStore>,
}

impl Rooms {
    fn new(cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        cx.observe(&store, |_, store, cx| {
            // Auto-select the first room once data arrives.
            let first = {
                let s = store.read(cx);
                if s.selected_room.is_some() { None } else { s.categories.first().and_then(|c| s.rooms_of(c.id).into_iter().next()) }
            };
            if let Some(room) = first {
                store.update(cx, |s, cx| s.select_room(Some(room), cx));
            }
            cx.notify();
        })
        .detach();
        Self { store }
    }
}

impl Render for Rooms {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        let s = self.store.read(cx);
        let mut col = div().size_full().flex().flex_col().p(px(6.)).bg(t.colors.sidebar).text_color(t.colors.text);
        let mut ix = 0usize;
        for cat in &s.categories {
            col = col.child(SectionHeader::new(cat.name.clone()));
            for room in s.rooms_of(cat.id) {
                let store = self.store.clone();
                let selected = s.selected_room == Some(room);
                let icon = if room.thread.is_some() { icons::THREAD } else { icons::HASH };
                col = col.child(
                    ListRow::new(ElementId::named_usize("room", ix), s.room_title(room))
                        .icon(icon)
                        .selected(selected)
                        .attention(s.room_needs_attention(room))
                        .on_click(move |_, _, cx| select(&store, room, cx)),
                );
                ix += 1;
            }
        }
        col
    }
}

fn select(store: &Entity<AppStore>, room: Room, cx: &mut App) {
    store.update(cx, |s, cx| s.select_room(Some(room), cx));
}

impl Widget for Rooms {
    fn kind(&self) -> SharedString { "rooms".into() }
    fn title(&self, _cx: &App) -> SharedString { "Rooms".into() }
    fn closable(&self, _cx: &App) -> bool { false }
}

fn main() {
    gpui_platform::application().run(|cx: &mut App| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        AppStore::init(Arc::new(MockSource::new()), cx);
        mlc_ui_chat::register(cx);
        register_widget(cx, "rooms", "Rooms", |_, _, cx| AnyWidget::new(cx.new(Rooms::new)));

        let snapshot = LayoutSnapshot::new(TreeSnapshot::split(
            Axis::Horizontal,
            vec![
                (0.18, TreeSnapshot::tabs(vec![WidgetSnapshot::kind("rooms")])),
                (0.52, TreeSnapshot::tabs(vec![WidgetSnapshot::kind("chat")])),
                (0.30, TreeSnapshot::tabs(vec![WidgetSnapshot::kind("diff"), WidgetSnapshot::kind("symbols")])),
            ],
        ));
        let bounds = Bounds::centered(None, size(px(1440.), px(900.)), cx);
        cx.open_window(WindowOptions { window_bounds: Some(WindowBounds::Windowed(bounds)), ..Default::default() }, |window, cx| {
            cx.new(|cx| Dock::from_snapshot(snapshot, window, cx))
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
