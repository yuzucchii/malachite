//! The window's root view: the dock, the nav overlay (dialogs + palette), a
//! thin status bar, layout persistence and "reveal the right panel" glue.

use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div, px,
};
use mlc_protocol::{ChannelId, ChannelKind, Room};
use mlc_ui_nav::NavOverlay;
use mlc_ui_state::{AppStore, ConnectionState, StoreEvent};
use mlc_ui_theme::ActiveTheme as _;
use mlc_ui_workspace::{AnyWidget, Dock, DockEvent, LayoutSnapshot, WidgetRegistry};
use serde_json::Value;

use crate::layout::{LAYOUT_SETTING, default_layout, parse_saved_layout};

gpui::actions!(
    malachite,
    [
        /// Quit the app (cmd-q).
        Quit,
        /// Replace the dock layout with the default one.
        ResetLayout,
        /// Hide the error shown in the status bar.
        DismissError,
        /// Show sub-zero's Processes widget.
        ShowProcesses,
        /// Show sub-zero's Daemons widget.
        ShowDaemons,
    ]
);

/// How long layout changes settle before they are written to `ui.layout`.
const SAVE_DEBOUNCE: Duration = Duration::from_millis(800);
/// How often widget-internal state (collapsed sidebar sections, agent scope,
/// pinned rooms, …) is checked for changes: widgets have no "state changed"
/// signal, so the dock snapshot is compared periodically.
pub const LAYOUT_POLL: Duration = Duration::from_secs(2);

pub struct MalachiteRoot {
    store: Entity<AppStore>,
    dock: Entity<Dock>,
    overlay: Entity<NavOverlay>,
    /// "Apply new UI" card + rollback notice (mlc-ui-system).
    system_overlay: Entity<mlc_ui_system::SystemOverlay>,
    /// Last layout we either loaded or saved; changes equal to it are ignored.
    last_layout: Value,
    /// The persisted layout has been fetched (or failed to load).
    layout_loaded: bool,
    /// The user changed the layout before the persisted one arrived.
    user_changed_layout: bool,
    save_task: Option<Task<()>>,
    /// Last layout written to (or read from) `ui.layout`.
    saved_layout: Option<Value>,
    last_forum: Option<ChannelId>,
    _poll: Task<()>,
    _subs: Vec<Subscription>,
}

impl MalachiteRoot {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let overlay = mlc_ui_nav::overlay(cx);
        let system_overlay = mlc_ui_system::overlay(cx);
        let dock = cx.new(|cx| Dock::from_snapshot(default_layout(), window, cx));
        let last_layout = dock.read(cx).snapshot(cx).to_json();
        let last_forum = mlc_ui_nav::focused_forum(cx);

        let mut subs = Vec::new();
        subs.push(cx.subscribe_in(&dock, window, |this, _dock, ev: &DockEvent, _window, cx| {
            if *ev == DockEvent::LayoutChanged {
                this.check_layout(cx);
            }
        }));
        // Persist pending changes before the window goes away (closing the
        // last window quits the app, and by then this view is gone).
        let weak = cx.entity().downgrade();
        window.on_window_should_close(cx, move |_, cx| {
            let _ = weak.update(cx, |this, cx| this.flush(cx));
            true
        });
        subs.push(cx.on_release(|this, cx| this.flush(cx)));
        subs.push(cx.subscribe_in(&store, window, |this, _store, ev: &StoreEvent, window, cx| match ev {
            StoreEvent::SelectionChanged(Some(room)) => this.reveal_room(*room, window, cx),
            StoreEvent::Error(_) | StoreEvent::Connection(_) | StoreEvent::SelectionChanged(None) => cx.notify(),
        }));
        // Clicking a forum in the sidebar only sets nav's "focused forum";
        // bring a forum panel up when it changes.
        subs.push(cx.observe_in(&overlay, window, |this, _overlay, window, cx| {
            let forum = mlc_ui_nav::focused_forum(cx);
            if forum != this.last_forum {
                this.last_forum = forum;
                if forum.is_some() {
                    this.reveal_kind("forum", window, cx);
                }
            }
        }));
        subs.push(cx.observe(&store, |_, _, cx| cx.notify()));
        let poll = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(LAYOUT_POLL).await;
                if this.update(cx, |this, cx| this.check_layout(cx)).is_err() {
                    break;
                }
            }
        });

        let mut this = Self {
            store,
            dock,
            overlay,
            system_overlay,
            last_layout,
            layout_loaded: false,
            user_changed_layout: false,
            save_task: None,
            saved_layout: None,
            last_forum,
            _poll: poll,
            _subs: subs,
        };
        this.load_layout(window, cx);
        this
    }

    /// The window's dock.
    pub fn dock(&self) -> &Entity<Dock> {
        &self.dock
    }

    /// Fetch `ui.layout` and restore it unless the user already rearranged things.
    fn load_layout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let task = self.store.update(cx, |s, cx| s.get_setting(LAYOUT_SETTING.into(), cx));
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.layout_loaded = true;
                if let Ok(Some(value)) = &result {
                    this.saved_layout = Some(value.clone());
                }
                match result {
                    Ok(Some(value)) if !this.user_changed_layout => {
                        let known: Vec<SharedString> =
                            cx.default_global::<WidgetRegistry>().kinds().into_iter().map(|k| k.kind).collect();
                        match parse_saved_layout(value, |k| known.iter().any(|x| x.as_ref() == k)) {
                            Some(snap) => this.apply_layout(snap, window, cx),
                            None => tracing::warn!("ignoring unusable saved layout `{LAYOUT_SETTING}`"),
                        }
                    }
                    Ok(_) => {
                        if this.user_changed_layout {
                            this.schedule_save(cx);
                        }
                    }
                    Err(e) => tracing::warn!("could not load the saved layout: {e}"),
                }
            });
        })
        .detach();
    }

    fn apply_layout(&mut self, snap: LayoutSnapshot, window: &mut Window, cx: &mut Context<Self>) {
        self.dock.update(cx, |d, cx| d.restore(snap, window, cx));
        // The LayoutChanged emitted by `restore` must not count as a user change.
        self.last_layout = self.dock.read(cx).snapshot(cx).to_json();
        cx.notify();
    }

    /// Replace the layout with [`default_layout`] and persist it.
    pub fn reset_layout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_layout(default_layout(), window, cx);
        self.user_changed_layout = true;
        self.schedule_save(cx);
    }

    /// Note a layout / widget state change (schedules a debounced save).
    fn check_layout(&mut self, cx: &mut Context<Self>) {
        let json = self.dock.read(cx).snapshot(cx).to_json();
        if json != self.last_layout {
            self.last_layout = json;
            self.user_changed_layout = true;
            if self.layout_loaded {
                self.schedule_save(cx);
            }
        }
    }

    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        self.save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| this.save_now(cx));
        }));
    }

    /// Write the current layout to `ui.layout` (fire and forget; skipped
    /// when it equals what was last saved).
    pub fn save_now(&mut self, cx: &mut Context<Self>) { self.write_layout(cx) }

    /// Save on window close / release / quit: only once the persisted layout
    /// was loaded (or the user changed it), so a window closed while loading
    /// never overwrites the saved layout with the default one.
    fn flush(&mut self, cx: &mut App) {
        if self.layout_loaded || self.user_changed_layout {
            self.write_layout(cx);
        }
    }

    fn write_layout(&mut self, cx: &mut App) {
        self.save_task = None;
        let json = self.dock.read(cx).snapshot(cx).to_json();
        self.last_layout = json.clone();
        if self.saved_layout.as_ref() == Some(&json) {
            return;
        }
        self.saved_layout = Some(json.clone());
        self.store.update(cx, |s, cx| s.set_setting(LAYOUT_SETTING.into(), json, cx)).detach();
    }

    /// Make sure a chat panel showing `room` is visible: prefer a chat pinned
    /// to that room, else one that follows the selection; open one if needed.
    fn reveal_room(&mut self, room: Room, window: &mut Window, cx: &mut Context<Self>) {
        // A forum channel itself is not a chat room: show its posts instead.
        let is_forum = room.thread.is_none()
            && self.store.read(cx).channel(room.channel).is_some_and(|c| c.kind == ChannelKind::Forum);
        if is_forum {
            mlc_ui_nav::focus_forum(Some(room.channel), cx);
            self.reveal_kind("forum", window, cx);
            return;
        }
        let widgets = self.dock.read(cx).widgets();
        let chats: Vec<(AnyWidget, Value)> = widgets
            .into_iter()
            .filter(|w| w.kind(cx).as_ref() == mlc_ui_chat::CHAT_KIND)
            .map(|w| {
                let state = w.save_state(cx);
                (w, state)
            })
            .collect();
        let room_json = serde_json::to_value(room).unwrap_or(Value::Null);
        let target = chats
            .iter()
            .find(|(_, s)| s.get("room") == Some(&room_json))
            .or_else(|| chats.iter().find(|(_, s)| s.get("room").is_none()))
            .map(|(w, _)| w.clone());
        match target {
            Some(w) => {
                if !self.is_visible(&w, cx) {
                    self.dock.update(cx, |d, cx| d.activate_widget(w.entity_id(), window, cx));
                }
            }
            None => {
                let pane = self.content_pane(cx);
                self.dock.update(cx, |d, cx| {
                    d.open_kind(mlc_ui_chat::CHAT_KIND, Value::Null, pane, window, cx);
                });
            }
        }
    }

    /// Show the first widget of `kind`, opening it next to the chat if absent.
    /// Bring up a widget of `kind` (activating an existing one, else opening it
    /// in the content pane). Used by the View menu and KDL `open_widget`.
    pub fn show_kind(&mut self, kind: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.reveal_kind(kind, window, cx);
    }

    fn reveal_kind(&mut self, kind: &str, window: &mut Window, cx: &mut Context<Self>) {
        let existing = self.dock.read(cx).find_widget_by_kind(kind, cx);
        match existing {
            Some(w) => {
                if !self.is_visible(&w, cx) {
                    self.dock.update(cx, |d, cx| d.activate_widget(w.entity_id(), window, cx));
                }
            }
            None => {
                let pane = self.content_pane(cx);
                self.dock.update(cx, |d, cx| {
                    d.open_kind(kind, Value::Null, pane, window, cx);
                });
            }
        }
    }

    /// Whether `w` is the active tab of its pane.
    fn is_visible(&self, w: &AnyWidget, cx: &App) -> bool {
        let dock = self.dock.read(cx);
        dock.locate(w.entity_id())
            .and_then(|(pane, ix)| dock.layout().pane(pane).map(|p| p.active == ix))
            .unwrap_or(false)
    }

    /// Pane to open new content panels in: the chat's pane, else the active one.
    fn content_pane(&self, cx: &App) -> Option<mlc_ui_workspace::PaneId> {
        let dock = self.dock.read(cx);
        dock.find_widget_by_kind(mlc_ui_chat::CHAT_KIND, cx).and_then(|w| dock.locate(w.entity_id())).map(|(p, _)| p)
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        let s = self.store.read(cx);
        let source = s.source_name();
        let (dot, label): (gpui::Hsla, SharedString) = match &s.connection {
            ConnectionState::Connected if source == "mock" => (t.colors.info, "Mock data (no daemon)".into()),
            ConnectionState::Connected => (t.colors.success, "Connected to mlcd".into()),
            ConnectionState::Connecting => (t.colors.warning, "Connecting to mlcd…".into()),
            ConnectionState::Disconnected { error } => (t.colors.danger, format!("Disconnected: {error}").into()),
        };
        let error = s.last_error.clone();
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .h(px(22.))
            .px(px(8.))
            .border_t_1()
            .border_color(t.colors.border)
            .bg(t.colors.sidebar)
            .text_size(t.metrics.text_xs)
            .text_color(t.colors.text_muted)
            .child(div().size(px(7.)).rounded_full().bg(dot))
            .child(div().flex_none().child(label))
            .child(div().flex_1())
            .when_some(error, |d, err| {
                let short: String = err.lines().next().unwrap_or_default().chars().take(160).collect();
                d.child(div().text_color(t.colors.danger).overflow_hidden().child(short)).child(
                    div()
                        .id("dismiss-error")
                        .px(px(4.))
                        .cursor_pointer()
                        .text_color(t.colors.text_faint)
                        .hover(|s| s.text_color(t.colors.text))
                        .child(mlc_ui_kit::icons::CLOSE)
                        .on_click(cx.listener(|this, _, _, cx| this.dismiss_error(cx))),
                )
            })
    }

    /// Clear the error shown in the status bar.
    pub fn dismiss_error(&mut self, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| s.clear_error(cx));
    }
}

impl Render for MalachiteRoot {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        div()
            .id("malachite-root")
            .key_context("Malachite")
            .size_full()
            .flex()
            .flex_col()
            .bg(t.colors.background)
            .text_color(t.colors.text)
            .font_family(t.fonts.ui.clone())
            .child(div().flex_1().min_h_0().child(self.dock.clone()))
            .child(self.render_status_bar(cx))
            .child(self.overlay.clone())
            .child(self.system_overlay.clone())
    }
}
