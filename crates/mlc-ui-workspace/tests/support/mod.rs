//! Shared fixture for the launcher and drag-and-drop tests: counted widgets of several
//! kinds in a fixed-size shell (the app root around the dock).
#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gpui::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Render, SharedString,
    Styled as _, TestAppContext, VisualTestContext, Window, div, px,
};
use mlc_ui_workspace::{AnyWidget, Dock, DockEvent, KindTraits, LayoutSnapshot, PaneId, TabId, Widget, WidgetRegistry, WidgetSnapshot};
use serde_json::{Value, json};

gpui::actions!(test_shell, [ShowTerminal]);

/// Counts live widgets and factory calls.
#[derive(Default)]
pub struct Probe {
    pub live: Cell<usize>,
    pub built: Cell<usize>,
}

pub struct Counted {
    pub kind: SharedString,
    pub label: String,
    pub n: i64,
    probe: Rc<Probe>,
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.probe.live.set(self.probe.live.get() - 1);
    }
}

impl Widget for Counted {
    fn kind(&self) -> SharedString {
        self.kind.clone()
    }
    fn title(&self, _cx: &App) -> SharedString {
        format!("{} #{}", self.label, self.n).into()
    }
    fn save_state(&self, _cx: &App) -> Value {
        json!({"label": self.label, "n": self.n})
    }
}

impl Render for Counted {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(format!("{} = {}", self.label, self.n))
    }
}

pub fn snap(kind: &str, label: &str) -> WidgetSnapshot {
    WidgetSnapshot::new(kind, json!({"label": label, "n": 0}))
}

/// The app root: a fixed-size box around the dock that also handles [`ShowTerminal`].
pub struct Shell {
    pub dock: Entity<Dock>,
    pub size: (Pixels, Pixels),
    pub terminal: Rc<Cell<usize>>,
}

impl Render for Shell {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("shell")
            .on_action(cx.listener(|this, _: &ShowTerminal, _, _| this.terminal.set(this.terminal.get() + 1)))
            .w(self.size.0)
            .h(self.size.1)
            .child(self.dock.clone())
    }
}

pub struct Fixture<'a> {
    pub probe: Rc<Probe>,
    pub dock: Entity<Dock>,
    pub shell: Entity<Shell>,
    pub vcx: &'a mut VisualTestContext,
}

/// Registers `kinds` (kind, label, traits), all building [`Counted`], and opens a dock from
/// `snapshot` in a `width`×`height` shell.
pub fn setup<'a>(
    cx: &'a mut TestAppContext,
    kinds: &[(&'static str, &'static str, KindTraits)],
    snapshot: LayoutSnapshot,
    width: f32,
    height: f32,
) -> Fixture<'a> {
    let probe = Rc::new(Probe::default());
    cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_workspace::init(cx);
        for (kind, label, traits) in kinds {
            let p = probe.clone();
            let kind_name: SharedString = (*kind).into();
            cx.default_global::<WidgetRegistry>().register_with(*kind, *label, traits.clone(), move |state, _window, cx| {
                let label = state["label"].as_str().unwrap_or("?").to_string();
                let n = state["n"].as_i64().unwrap_or(0);
                p.built.set(p.built.get() + 1);
                p.live.set(p.live.get() + 1);
                let (probe, kind) = (p.clone(), kind_name.clone());
                AnyWidget::new(cx.new(|_| Counted { kind, label, n, probe }))
            });
        }
    });
    let (shell, vcx) = cx.add_window_view(|window, cx| Shell {
        dock: cx.new(|cx| Dock::from_snapshot(snapshot, window, cx)),
        size: (px(width), px(height)),
        terminal: Rc::new(Cell::new(0)),
    });
    let dock = shell.read_with(vcx, |s, _| s.dock.clone());
    vcx.run_until_parked();
    // Key bindings need focus inside the dock.
    vcx.update(|window, cx| dock.update(cx, |d, cx| d.focus_active(window, cx)));
    vcx.run_until_parked();
    Fixture { probe, dock, shell, vcx }
}

impl Fixture<'_> {
    pub fn update<R>(&mut self, f: impl FnOnce(&mut Dock, &mut Window, &mut Context<Dock>) -> R) -> R {
        let dock = self.dock.clone();
        let r = self.vcx.update(|window, cx| dock.update(cx, |d, cx| f(d, window, cx)));
        self.vcx.run_until_parked();
        r
    }

    pub fn read<R>(&mut self, f: impl FnOnce(&Dock, &App) -> R) -> R {
        let dock = self.dock.clone();
        self.vcx.update(|_, cx| f(dock.read(cx), cx))
    }

    /// Titles per pane, depth first.
    pub fn panes(&mut self) -> Vec<Vec<String>> {
        self.read(|d, cx| {
            d.layout()
                .pane_ids()
                .into_iter()
                .map(|p| d.layout().pane(p).map(|t| t.items.iter().map(|tab| tab.title(cx).to_string()).collect()).unwrap_or_default())
                .collect()
        })
    }

    pub fn pane_ids(&mut self) -> Vec<PaneId> {
        self.read(|d, _| d.layout().pane_ids())
    }

    pub fn tab_ids(&mut self) -> Vec<TabId> {
        self.read(|d, _| d.tabs().iter().map(|t| t.id()).collect())
    }

    pub fn tab_titled(&mut self, title: &str) -> TabId {
        self.read(|d, cx| d.tabs().iter().find(|t| t.title(cx) == title).map(|t| t.id())).unwrap_or_else(|| panic!("no tab {title}"))
    }

    /// Title of the active tab.
    pub fn active_title(&mut self) -> Option<String> {
        self.read(|d, cx| d.active_tab().and_then(|id| d.tab(id)).map(|t| t.title(cx).to_string()))
    }

    /// (title, live) of every tab, depth first.
    pub fn live_tabs(&mut self) -> Vec<(String, bool)> {
        self.read(|d, cx| d.tabs().iter().map(|t| (t.title(cx).to_string(), t.is_live())).collect())
    }

    pub fn record_events(&mut self) -> (Rc<RefCell<Vec<DockEvent>>>, gpui::Subscription) {
        let events = Rc::new(RefCell::new(Vec::new()));
        let sink = events.clone();
        let dock = self.dock.clone();
        let sub = self.vcx.update(|_, cx| cx.subscribe(&dock, move |_, ev: &DockEvent, _| sink.borrow_mut().push(ev.clone())));
        (events, sub)
    }

    pub fn count_notifies(&mut self) -> (Rc<Cell<usize>>, gpui::Subscription) {
        let count = Rc::new(Cell::new(0));
        let counter = count.clone();
        let dock = self.dock.clone();
        let sub = self.vcx.update(|_, cx| cx.observe(&dock, move |_, _| counter.set(counter.get() + 1)));
        (count, sub)
    }

    pub fn launcher_open(&mut self) -> bool {
        self.read(|d, _| d.launcher_is_open())
    }

    /// Bounds of the element with `debug_selector(selector)` in the last frame.
    pub fn bounds(&mut self, selector: impl Into<String>) -> Option<gpui::Bounds<Pixels>> {
        // debug_bounds wants a 'static selector; leaking a few test strings is fine.
        self.vcx.debug_bounds(Box::leak(selector.into().into_boxed_str()))
    }

    pub fn keys(&mut self, keys: &str) {
        self.vcx.simulate_keystrokes(keys);
        self.vcx.run_until_parked();
    }
}

/// The platform's command-key spelling of `key` (cmd-t on macOS, ctrl-t elsewhere).
pub fn cmd(key: &str) -> String {
    if cfg!(target_os = "macos") { format!("cmd-{key}") } else { format!("ctrl-{key}") }
}
