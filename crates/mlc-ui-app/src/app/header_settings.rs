//! Settings > Layout > "Widget header": which buttons the header of every widget shows, in which order,
//! and whether a double-click on it toggles fullscreen. The same preferences open from "Customize header…"
//! in a header's menu (the dock's own editor). Persisted under `ui.pane_header`; the dock applies them
//! (`Dock::set_header_prefs`) and says when its editor changed them (`DockEvent::HeaderPrefsChanged`).
//!
//! Loaded when the window opens and again on every (re)connect, unless the person already changed them in
//! this run, in which case the connection gets their choice (a write that failed while mlcd was away is
//! made again). A saved value that does not parse is the defaults; see `PaneHeaderPrefs::from_value`.
use gpui::{Context, Div, FontWeight, Window, div, prelude::*, px};
use mlc_ui_kit::{Button, ButtonVariant, IconButton, Switch, icons as ic};
use mlc_ui_theme::ActiveTheme as _;
use mlc_ui_workspace::{HeaderButton, PaneHeaderPrefs, TabId, header_preview};
use serde_json::Value;

use super::MalachiteRoot;
use super::settings::{ROW_HEIGHT, ROW_INSET, SECTION_INNER, cell, glyph, line, stack, table};

/// Setting key the preferences are persisted under.
pub const HEADER_SETTING: &str = "ui.pane_header";

/// The "Widget header" block of the Layout page.
pub(super) fn section(prefs: &PaneHeaderPrefs, cx: &Context<MalachiteRoot>) -> Div {
    let t = cx.theme();
    let c = &t.colors;
    let rows = prefs.buttons.iter().copied().enumerate().map(|(i, (button, visible))| row(i, button, visible, prefs, cx));
    let double_click = prefs.double_click_fullscreen;
    stack()
        .flex_none()
        .gap(px(SECTION_INNER))
        .debug_selector(|| "settings:header".to_string())
        .child(line().h(px(32.)).font_weight(FontWeight::SEMIBOLD).text_size(t.metrics.text_lg).child("Widget header"))
        .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(
            "Choose the buttons in the header of every widget, and their order. \"Customize header…\" in a header's right-click menu opens the same editor.",
        ))
        .child(
            table(c)
                .child(div().p(px(ROW_INSET)).child(header_preview(prefs, cx)))
                .children(rows)
                .child(
                    line()
                        .min_h(px(ROW_HEIGHT))
                        .gap(px(16.))
                        .py(px(10.))
                        .px(px(ROW_INSET))
                        .border_t_1()
                        .border_color(c.border)
                        .child(
                            cell()
                                .child(div().font_weight(FontWeight::MEDIUM).child("Double-click the header to toggle fullscreen"))
                                .child(
                                    div()
                                        .text_size(t.metrics.text_sm)
                                        .text_color(c.text_muted)
                                        .child("On the empty part of the header. Off by default: the fullscreen button does it."),
                                ),
                        )
                        .child(
                            div().debug_selector(|| "settings:header:double-click".to_string()).child(
                                Switch::new("header-double-click", double_click)
                                    .aria_label("Double-click the header to toggle fullscreen")
                                    .on_change(cx.listener(move |this, _: &bool, _, cx| {
                                        this.edit_header_prefs(|p| p.set_double_click_fullscreen(!double_click), cx)
                                    })),
                            ),
                        ),
                )
                .child(
                    line().justify_end().px(px(ROW_INSET)).py(px(10.)).border_t_1().border_color(c.border).child(
                        div().debug_selector(|| "settings:header:reset".to_string()).child(
                            Button::new("header-reset", "Reset to default")
                                .variant(ButtonVariant::Outline)
                                .icon(ic::UNDO)
                                .disabled(prefs.is_default())
                                .on_click(cx.listener(|this, _, _, cx| this.edit_header_prefs(|p| p.reset(), cx))),
                        ),
                    ),
                ),
        )
}

/// One button: switch, glyph, name and what it does, move up and down (the grip stays at the left).
fn row(i: usize, button: HeaderButton, visible: bool, prefs: &PaneHeaderPrefs, cx: &Context<MalachiteRoot>) -> Div {
    let t = cx.theme();
    let c = &t.colors;
    let key = button.key();
    let step = |id: &'static str, icon: &'static str, up: bool, enabled: bool| {
        let name = format!("Move {} {}", button.label(), if up { "up" } else { "down" });
        div().debug_selector(move || format!("settings:header:{}:{key}", if up { "up" } else { "down" })).child(
            IconButton::new((id, i), icon).tooltip(name).disabled(!enabled).on_click(cx.listener(move |this, _, _, cx| {
                this.edit_header_prefs(|p| if up { p.move_up(button) } else { p.move_down(button) }, cx)
            })),
        )
    };
    line()
        .min_h(px(ROW_HEIGHT - 8.))
        .gap(px(12.))
        .py(px(8.))
        .px(px(ROW_INSET))
        .border_t_1()
        .border_color(c.border)
        .child(div().debug_selector(move || format!("settings:header:show:{key}")).child(
            Switch::new(("header-show", i), visible).aria_label(format!("Show {}", button.label())).on_change(cx.listener(
                move |this, _: &bool, _, cx| this.edit_header_prefs(|p| p.set_visible(button, !visible), cx),
            )),
        ))
        .child(glyph(button.icon()).text_color(if visible { c.text_muted } else { c.text_faint }))
        .child(
            cell()
                .child(div().font_weight(FontWeight::MEDIUM).text_color(if visible { c.text } else { c.text_muted }).child(button.label()))
                .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(button.description())),
        )
        .when(!button.is_grip(), |d| {
            d.child(step("header-up", ic::UP, true, prefs.can_move_up(button))).child(step("header-down", ic::DOWN, false, prefs.can_move_down(button)))
        })
        // The grip stays at the left edge of the header: nothing to move, the row stays aligned.
        .when(button.is_grip(), |d| d.child(div().flex_none().w(px(2. * 28. + 12.))))
}

impl MalachiteRoot {
    /// A change made on this page: applied to the dock at once and persisted.
    pub(super) fn edit_header_prefs(&mut self, edit: impl FnOnce(&mut PaneHeaderPrefs) -> bool, cx: &mut Context<Self>) {
        let mut prefs = self.dock.read(cx).header_prefs().clone();
        if !edit(&mut prefs) {
            return;
        }
        self.dock.update(cx, |d, cx| d.set_header_prefs(prefs.clone(), cx));
        self.header_prefs_changed(&prefs, cx);
    }

    /// The person changed them, here or in the dock's own editor (the dock has them already): persist, and let an open
    /// Settings page show them. As long as the saved ones were never read, what the dock shows is the defaults and the
    /// change: that is not written, the change goes onto the saved ones when they arrive ([`Self::load_header_prefs`]).
    pub(super) fn header_prefs_changed(&mut self, prefs: &PaneHeaderPrefs, cx: &mut Context<Self>) {
        self.header_chosen = true;
        if self.header_loaded {
            self.persist_header_prefs(prefs, cx);
        } else {
            self.load_header_prefs(cx);
        }
        cx.notify();
    }

    fn persist_header_prefs(&mut self, prefs: &PaneHeaderPrefs, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| s.set_setting(HEADER_SETTING.into(), prefs.to_value(), cx)).detach();
    }

    /// Fetch `ui.pane_header` and apply it. What the person changed in this run stays: a change made before the first
    /// read goes onto the saved buttons, and after that their choice is written again, which heals a write that failed
    /// while mlcd was away. Called when the window opens and on every (re)connect.
    pub(super) fn load_header_prefs(&mut self, cx: &mut Context<Self>) {
        let task = self.store.update(cx, |s, cx| s.get_setting(HEADER_SETTING.into(), cx));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let saved = match result {
                    Ok(saved) => saved.as_ref().map(saved_prefs),
                    Err(e) => return tracing::warn!("could not load the saved header buttons: {e}"),
                };
                let first = !std::mem::replace(&mut this.header_loaded, true);
                let shown = this.dock.read(cx).header_prefs().clone();
                let prefs = match &saved {
                    Some(saved) if !this.header_chosen => saved.clone(),
                    Some(saved) if first => saved.clone().with_changes(&PaneHeaderPrefs::default(), &shown),
                    _ => shown.clone(),
                };
                if this.header_chosen && saved.as_ref() != Some(&prefs) {
                    this.persist_header_prefs(&prefs, cx);
                }
                if prefs != shown {
                    this.dock.update(cx, |d, cx| d.set_header_prefs(prefs, cx));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// "Customize header…" in the tab menu: the dock's editor under the header of the tab's pane.
    pub(super) fn customize_header(&mut self, tab: TabId, window: &mut Window, cx: &mut Context<Self>) {
        let pane = {
            let dock = self.dock.read(cx);
            dock.locate_tab(tab).map(|(pane, _)| pane).unwrap_or(dock.active_pane())
        };
        self.dock.update(cx, |d, cx| {
            d.open_header_editor(pane, window, cx);
        });
    }
}

/// Lenient read of the saved value (anything unusable is the defaults).
pub fn saved_prefs(value: &Value) -> PaneHeaderPrefs {
    PaneHeaderPrefs::from_value(value)
}

#[cfg(test)]
mod tests {
    use std::future::Future as _;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, Once};
    use std::time::Duration;

    use futures::channel::mpsc;
    use gpui::{Entity, Modifiers, ScrollDelta, ScrollEvent, TestAppContext, VisualTestContext, point, px};
    use mlc_protocol::{Request, Response};
    use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, MockOptions, MockSource, SourceEvent, Surface};
    use mlc_ui_workspace::PaneId;
    use serde_json::json;

    use super::*;
    use crate::{MalachiteRoot, SettingsPage};

    fn test_home() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            let tmp = std::env::temp_dir();
            if std::env::var_os("MLC_HOME").is_some_and(|home| {
                let home = std::path::PathBuf::from(home);
                home.starts_with(&tmp) || home.starts_with("/private/tmp") || home.starts_with("/tmp")
            }) {
                return;
            }
            let dir = tmp.join(format!("mlc-ui-app-header-tests-{}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("test MLC_HOME");
            // SAFETY: set once, before any test of this binary reads the environment.
            unsafe { std::env::set_var("MLC_HOME", &dir) };
        });
    }

    /// The mock's data, with a hand on its connection and a count of the header setting's reads and writes.
    struct Daemon {
        mock: MockSource,
        subs: Mutex<Vec<mpsc::UnboundedSender<SourceEvent>>>,
        reads: AtomicUsize,
        writes: Mutex<Vec<Value>>,
        /// It does not answer (the app has not connected yet).
        away: AtomicBool,
    }

    impl Daemon {
        fn new() -> Arc<Self> {
            let mock = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
            Arc::new(Self { mock, subs: Mutex::default(), reads: AtomicUsize::new(0), writes: Mutex::default(), away: AtomicBool::new(false) })
        }

        /// The daemon went away and came back.
        fn reconnect(&self) {
            for tx in self.subs.lock().unwrap().iter() {
                let _ = tx.unbounded_send(SourceEvent::Connection(ConnectionState::Disconnected { error: "gone".into() }));
                let _ = tx.unbounded_send(SourceEvent::Connection(ConnectionState::Connected));
            }
        }

        fn store(&self, value: Value) {
            self.mock.handle(Request::SetSetting { key: HEADER_SETTING.into(), value }).unwrap();
        }

        fn stored(&self) -> Option<Value> {
            match self.mock.handle(Request::GetSetting { key: HEADER_SETTING.into() }).unwrap() {
                Response::Setting(v) => v,
                other => panic!("{other:?}"),
            }
        }
    }

    impl DataSource for Daemon {
        fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
            if self.away.load(Ordering::SeqCst) {
                return Box::pin(async { Err("not connected".to_string()) });
            }
            match &request {
                Request::GetSetting { key } if key == HEADER_SETTING => {
                    self.reads.fetch_add(1, Ordering::SeqCst);
                }
                Request::SetSetting { key, value } if key == HEADER_SETTING => self.writes.lock().unwrap().push(value.clone()),
                _ => {}
            }
            self.mock.call(request)
        }
        fn events(&self) -> mpsc::UnboundedReceiver<SourceEvent> {
            let (tx, rx) = mpsc::unbounded();
            let _ = tx.unbounded_send(SourceEvent::Connection(ConnectionState::Connected));
            self.subs.lock().unwrap().push(tx);
            rx
        }
        fn connection_state(&self) -> ConnectionState {
            ConnectionState::Connected
        }
        fn name(&self) -> &'static str {
            "mock"
        }
    }

    fn init(cx: &mut TestAppContext, daemon: &Arc<Daemon>) -> Entity<AppStore> {
        test_home();
        let store = cx.update(|cx| crate::init(daemon.clone(), cx));
        for _ in 0..400 {
            cx.run_until_parked();
            if store.read_with(cx, |s, _| s.categories.len() == 2 && !s.agents.is_empty()) {
                return store;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("the mock did not load");
    }

    fn open(cx: &mut TestAppContext) -> (Entity<MalachiteRoot>, &mut VisualTestContext) {
        let (root, vcx) = cx.add_window_view(MalachiteRoot::new);
        vcx.run_until_parked();
        (root, vcx)
    }

    fn bounds(cx: &mut VisualTestContext, selector: &str) -> Option<gpui::Bounds<gpui::Pixels>> {
        cx.run_until_parked();
        cx.debug_bounds(Box::leak(selector.to_string().into_boxed_str()))
    }

    /// Click the centre of `selector`, scrolling the Layout page first when it is open and the control is below the fold.
    fn click(cx: &mut VisualTestContext, selector: &str) {
        if let Some(page) = bounds(cx, "settings-page:layout") {
            for _ in 0..12 {
                let b = bounds(cx, selector).unwrap_or_else(|| panic!("`{selector}` not rendered"));
                if page.contains(&b.center()) {
                    break;
                }
                let down = b.center().y > page.center().y;
                scroll_page(cx, if down { -240. } else { 240. });
            }
        }
        let b = bounds(cx, selector).unwrap_or_else(|| panic!("`{selector}` not rendered"));
        cx.simulate_click(b.center(), Modifiers::none());
        cx.run_until_parked();
    }

    fn scroll_page(cx: &mut VisualTestContext, dy: f32) {
        let b = bounds(cx, "settings-page:layout").expect("the Layout page");
        cx.simulate_event(ScrollEvent { position: b.center(), delta: ScrollDelta::Pixels(point(px(0.), px(dy))), ..Default::default() });
        cx.run_until_parked();
    }

    fn dock_prefs(root: &Entity<MalachiteRoot>, cx: &mut VisualTestContext) -> PaneHeaderPrefs {
        cx.update(|_, cx| root.read(cx).dock().read(cx).header_prefs().clone())
    }

    fn saved(cx: &mut VisualTestContext) -> Option<Value> {
        let task = cx.update(|_, cx| AppStore::global(cx).update(cx, |s, cx| s.get_setting(HEADER_SETTING.into(), cx)));
        cx.run_until_parked();
        match std::pin::pin!(task).as_mut().poll(&mut std::task::Context::from_waker(std::task::Waker::noop())) {
            std::task::Poll::Ready(r) => r.expect("get_setting"),
            std::task::Poll::Pending => panic!("get_setting did not finish"),
        }
    }

    #[test]
    fn a_saved_value_that_does_not_parse_is_the_defaults() {
        assert_eq!(saved_prefs(&json!("nonsense")), PaneHeaderPrefs::default());
        let mut mine = PaneHeaderPrefs::default();
        mine.set_visible(HeaderButton::Close, false);
        assert_eq!(saved_prefs(&mine.to_value()), mine);
    }

    #[gpui::test]
    fn the_layout_page_has_a_widget_header_section_that_edits_the_dock_and_is_saved(cx: &mut TestAppContext) {
        let daemon = Daemon::new();
        init(cx, &daemon);
        let (root, vcx) = open(cx);
        assert_eq!(saved(vcx), None, "nothing is written until the person changes something");
        root.update_in(vcx, |r, w, cx| r.open_settings(SettingsPage::Layout, w, cx));
        vcx.run_until_parked();
        // Below the placement styles (laid out, whether or not it is in view).
        assert!(bounds(vcx, "settings:header").is_some(), "the section is on the Layout page");
        assert!(bounds(vcx, "dock-header-preview").is_some(), "with a live preview");
        for button in HeaderButton::ALL {
            assert!(bounds(vcx, &format!("settings:header:show:{}", button.key())).is_some(), "a switch for {button:?}");
        }
        assert!(bounds(vcx, "settings:header:up:drag_grip").is_none(), "the grip does not move");
        assert!(bounds(vcx, "settings:header:double-click").is_some() && bounds(vcx, "settings:header:reset").is_some());

        // Hide Fullscreen: the dock follows, the preview too, and the value is saved.
        click(vcx, "settings:header:show:fullscreen");
        assert!(!dock_prefs(&root, vcx).is_visible(HeaderButton::Fullscreen));
        assert!(bounds(vcx, "dock-preview:fullscreen").is_none(), "the preview changes at once");
        assert_eq!(saved(vcx), Some(dock_prefs(&root, vcx).to_value()));
        // Move Close up one place (past the hidden Fullscreen), switch the double-click on, then reset.
        let place = |p: &PaneHeaderPrefs| p.buttons.iter().position(|(b, _)| *b == HeaderButton::Close).unwrap();
        let before = place(&dock_prefs(&root, vcx));
        click(vcx, "settings:header:up:close");
        assert_eq!(place(&dock_prefs(&root, vcx)), before - 1);
        click(vcx, "settings:header:double-click");
        assert!(dock_prefs(&root, vcx).double_click_fullscreen);
        assert_eq!(saved(vcx), Some(dock_prefs(&root, vcx).to_value()));
        click(vcx, "settings:header:reset");
        assert!(dock_prefs(&root, vcx).is_default());
        assert_eq!(saved(vcx), Some(PaneHeaderPrefs::default().to_value()));
    }

    #[gpui::test]
    fn the_saved_buttons_come_back_in_a_new_window_and_after_a_reconnect(cx: &mut TestAppContext) {
        let daemon = Daemon::new();
        init(cx, &daemon);
        let mut mine = PaneHeaderPrefs::default();
        mine.set_visible(HeaderButton::MoveUp, false);
        mine.move_up(HeaderButton::Close);
        daemon.store(mine.to_value());

        // A window that opens later reads them.
        let (root, vcx) = open(cx);
        assert_eq!(dock_prefs(&root, vcx), mine);
        assert!(daemon.reads.load(Ordering::SeqCst) >= 1);

        // The daemon's value changed while it was away (another machine, a restore): a reconnect brings it.
        let mut theirs = PaneHeaderPrefs::default();
        theirs.set_double_click_fullscreen(true);
        daemon.store(theirs.to_value());
        daemon.reconnect();
        vcx.run_until_parked();
        for _ in 0..100 {
            if dock_prefs(&root, vcx) == theirs {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
            vcx.run_until_parked();
        }
        assert_eq!(dock_prefs(&root, vcx), theirs);

        // Once the person changed them in this run, a reconnect writes THEIR choice and keeps it.
        root.update(vcx, |r, cx| r.edit_header_prefs(|p| p.set_visible(HeaderButton::WidgetTools, false), cx));
        vcx.run_until_parked();
        let chosen = dock_prefs(&root, vcx);
        assert!(!chosen.is_visible(HeaderButton::WidgetTools));
        daemon.store(PaneHeaderPrefs::default().to_value());
        daemon.reconnect();
        for _ in 0..100 {
            if daemon.stored() == Some(chosen.to_value()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
            vcx.run_until_parked();
        }
        assert_eq!(dock_prefs(&root, vcx), chosen, "a reconnect never undoes a change made in this run");
        assert_eq!(daemon.stored(), Some(chosen.to_value()), "the daemon has it again");
        // And when it already has it, a reconnect writes nothing.
        let writes = daemon.writes.lock().unwrap().len();
        daemon.reconnect();
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(5));
            vcx.run_until_parked();
        }
        assert_eq!(daemon.writes.lock().unwrap().len(), writes, "no write for a value the daemon already holds");
    }

    #[gpui::test]
    fn a_change_made_before_the_app_has_connected_goes_onto_the_saved_buttons(cx: &mut TestAppContext) {
        let daemon = Daemon::new();
        init(cx, &daemon);
        let mut mine = PaneHeaderPrefs::default();
        mine.set_visible(HeaderButton::MoveUp, false);
        mine.move_up(HeaderButton::Close);
        mine.set_double_click_fullscreen(true);
        daemon.store(mine.to_value());

        daemon.away.store(true, Ordering::SeqCst);
        let (root, vcx) = open(cx);
        root.update(vcx, |r, cx| r.edit_header_prefs(|p| p.set_visible(HeaderButton::Fullscreen, false), cx));
        vcx.run_until_parked();
        assert!(!dock_prefs(&root, vcx).is_visible(HeaderButton::Fullscreen), "the change shows at once");
        assert_eq!(daemon.stored(), Some(mine.to_value()));

        daemon.away.store(false, Ordering::SeqCst);
        daemon.reconnect();
        mine.set_visible(HeaderButton::Fullscreen, false);
        for _ in 0..100 {
            if daemon.stored() == Some(mine.to_value()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
            vcx.run_until_parked();
        }
        assert_eq!(daemon.stored(), Some(mine.to_value()), "only the change is new");
        assert_eq!(dock_prefs(&root, vcx), mine);
    }

    #[gpui::test]
    fn the_docks_editor_saves_what_it_changes_and_the_tab_menu_opens_it(cx: &mut TestAppContext) {
        let daemon = Daemon::new();
        init(cx, &daemon);
        let (root, vcx) = open(cx);
        // The tab menu of the active tab has the entry, and it opens the editor under that header.
        let pane: PaneId = vcx.update(|_, cx| root.read(cx).dock().read(cx).active_pane());
        let tab = vcx.update(|_, cx| root.read(cx).dock().read(cx).active_tab()).expect("an active tab");
        vcx.update(|w, cx| root.update(cx, |r, cx| r.open_menu(Surface::Tab, point(px(500.), px(60.)), w, cx)));
        vcx.run_until_parked();
        let labels = root.read_with(vcx, |r, _| r.menu_labels());
        assert!(labels.contains(&"Customize header…"), "{labels:?}");
        assert_eq!(root.read_with(vcx, |r, _| r.menu_tab()), Some(tab));
        vcx.update(|w, cx| root.update(cx, |r, cx| assert!(r.activate_menu_item("Customize header…", w, cx))));
        vcx.run_until_parked();
        assert!(!root.read_with(vcx, |r, _| r.is_menu_open()));
        let dock = root.read_with(vcx, |r, _| r.dock().clone());
        assert_eq!(dock.read_with(vcx, |d, _| d.header_editor_pane()), Some(pane));
        assert!(bounds(vcx, "dock-header-editor").is_some());

        // A click in the editor reaches the dock, the dock tells the app, and the app saves it.
        click(vcx, "dock-editor:show:open_view");
        assert!(!dock_prefs(&root, vcx).is_visible(HeaderButton::OpenView));
        assert_eq!(saved(vcx), Some(dock_prefs(&root, vcx).to_value()));
        click(vcx, "dock-editor:reset");
        assert_eq!(saved(vcx), Some(PaneHeaderPrefs::default().to_value()));
    }

    #[gpui::test]
    fn a_secondary_click_on_a_header_offers_the_menu_with_customize_header(cx: &mut TestAppContext) {
        let daemon = Daemon::new();
        init(cx, &daemon);
        let (root, vcx) = open(cx);
        let pane = vcx.update(|_, cx| root.read(cx).dock().read(cx).active_pane());
        let tab = vcx.update(|_, cx| root.read(cx).dock().read(cx).active_tab()).expect("an active tab");
        let empty = bounds(vcx, &format!("dock-header:{}", pane.0)).expect("the empty part of the active header");
        vcx.simulate_mouse_down(empty.center(), gpui::MouseButton::Right, Modifiers::none());
        vcx.run_until_parked();
        assert!(root.read_with(vcx, |r, _| r.is_menu_open()), "a secondary click on a header opens its menu");
        assert_eq!(root.read_with(vcx, |r, _| r.menu_tab()), Some(tab));
        let labels = root.read_with(vcx, |r, _| r.menu_labels());
        assert!(labels.contains(&"Customize header…") && labels.contains(&"Close view"), "{labels:?}");
        // Hiding the close button leaves "Close view" in this menu (the way to close without the button).
        root.update(vcx, |r, cx| r.edit_header_prefs(|p| p.set_visible(HeaderButton::Close, false), cx));
        vcx.update(|w, cx| root.update(cx, |r, cx| r.close_menu(w, cx)));
        vcx.simulate_mouse_down(empty.center(), gpui::MouseButton::Right, Modifiers::none());
        vcx.run_until_parked();
        assert!(root.read_with(vcx, |r, _| r.menu_labels()).contains(&"Close view"));
    }

    #[gpui::test]
    fn the_mock_app_works_without_a_saved_value(cx: &mut TestAppContext) {
        let daemon = Daemon::new();
        init(cx, &daemon);
        let (root, vcx) = open(cx);
        assert!(dock_prefs(&root, vcx).is_default());
        assert_eq!(daemon.stored(), None);
        assert!(daemon.writes.lock().unwrap().is_empty(), "opening a window writes nothing");
    }
}
