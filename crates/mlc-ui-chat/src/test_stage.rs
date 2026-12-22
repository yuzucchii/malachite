//! What the scroll tests of this crate stand on: the seeded mock behind a source that answers what a test tells it to
//! ([`Stage::answer`]), and the real dock around one widget ([`dock`]). The dock is the outermost scroller of the app: it
//! scrolls when the window is smaller than the widget's minimum size.

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{
    AppContext as _, Bounds, Context, Entity, IntoElement, Modifiers, ParentElement as _, Pixels, Point, Render, Styled as _, TestAppContext,
    VisualTestContext, Window, div, point, px, size,
};
use mlc_protocol::*;
use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, MockOptions, MockSource, SourceEvent};
use mlc_ui_workspace::{Dock, LayoutSnapshot, TreeSnapshot, Widget, WidgetSnapshot};
use serde_json::Value;

type Answer = Box<dyn Fn(&Request) -> Option<Result<Response, String>> + Send + Sync>;

/// The seeded mock, with a test's own answers in front of it.
pub(crate) struct Stage {
    pub mock: MockSource,
    answers: Mutex<Vec<Answer>>,
    seen: Mutex<Vec<Request>>,
}

impl DataSource for Stage {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        self.seen.lock().unwrap().push(request.clone());
        let staged = self.answers.lock().unwrap().iter().find_map(|answer| answer(&request));
        match staged {
            Some(answer) => Box::pin(async move { answer }),
            None => self.mock.call(request),
        }
    }
    fn events(&self) -> futures::channel::mpsc::UnboundedReceiver<SourceEvent> { self.mock.events() }
    fn connection_state(&self) -> ConnectionState { self.mock.connection_state() }
    fn name(&self) -> &'static str { "stage" }
    fn daemon_build(&self) -> Option<BuildInfo> { self.mock.daemon_build() }
}

impl Stage {
    /// Answers the requests `f` returns something for; the mock answers the rest.
    pub fn answer(&self, f: impl Fn(&Request) -> Option<Result<Response, String>> + Send + Sync + 'static) {
        self.answers.lock().unwrap().push(Box::new(f));
    }

    /// `room` holds `messages` (oldest first), handed out in pages as mlcd does.
    pub fn history(&self, room: Room, messages: Vec<Message>) {
        self.answer(move |request| match request {
            Request::History { room: asked, before, limit } if *asked == room => {
                let end = before.map_or(messages.len(), |id| messages.iter().position(|m| m.id == id).unwrap_or(0));
                Some(Ok(Response::Messages(messages[end.saturating_sub(*limit as usize)..end].to_vec())))
            }
            _ => None,
        });
    }

    /// How many requests so far `f` says yes to.
    pub fn count(&self, f: impl Fn(&Request) -> bool) -> usize { self.seen.lock().unwrap().iter().filter(|r| f(r)).count() }
}

/// A store on a fresh [`Stage`], with everything a widget needs installed.
pub(crate) fn start(cx: &mut TestAppContext) -> (Entity<AppStore>, Arc<Stage>) {
    // SAFETY: every test of this binary sets the same value; the mock source never writes there.
    unsafe { std::env::set_var("MLC_HOME", std::env::temp_dir().join("mlc-ui-chat-unit-home")) };
    let mock = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let stage = Arc::new(Stage { mock, answers: Mutex::new(Vec::new()), seen: Mutex::new(Vec::new()) });
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        let store = AppStore::init(stage.clone(), cx);
        crate::register(cx);
        store
    });
    pump(cx, |cx| store.read_with(cx, |s, _| !s.categories.is_empty() && s.agents.len() >= 4));
    (store, stage)
}

/// Runs everything that can run until `done`.
#[track_caller]
pub(crate) fn pump(cx: &mut TestAppContext, mut done: impl FnMut(&mut TestAppContext) -> bool) {
    for _ in 0..1000 {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("condition not reached");
}

/// The agent called `name` in the seeded projects.
pub(crate) fn agent(store: &Entity<AppStore>, cx: &mut TestAppContext, name: &str) -> AgentInfo {
    store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == name).cloned().unwrap())
}

/// A fresh text channel without an agent, in the seeded project "malachite".
pub(crate) fn channel(store: &Entity<AppStore>, stage: &Stage, cx: &mut TestAppContext) -> (CategoryId, Room) {
    let category = store.read_with(cx, |s, _| s.categories.iter().find(|c| c.name == "malachite").unwrap().id);
    let Ok(Response::Channel(ch)) = stage.mock.handle(Request::CreateChannel { category, name: "stage".into(), kind: ChannelKind::Text, topic: None })
    else {
        panic!("no channel")
    };
    pump(cx, |cx| store.read_with(cx, |s, _| s.channel(ch.id).is_some()));
    (category, Room::channel(ch.id))
}

struct DockHost(Entity<Dock>);

impl Render for DockHost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement { div().size_full().child(self.0.clone()) }
}

/// One widget in a real dock.
pub(crate) struct Docked<'a, W> {
    pub widget: Entity<W>,
    pub cx: &'a mut VisualTestContext,
    /// The number of its pane, as the dock's debug selectors have it (`"dock-fullscreen:1"`).
    pub pane: u64,
    header: &'static str,
    /// Where the pane's header is while the dock is not scrolled.
    home: Point<Pixels>,
}

/// `kind` alone in a real dock that fills a window of `width` by `height`.
pub(crate) fn dock<'a, W: Widget>(cx: &'a mut TestAppContext, kind: &str, state: Value, width: f32, height: f32) -> Docked<'a, W> {
    let snapshot = LayoutSnapshot::new(TreeSnapshot::tabs(vec![WidgetSnapshot::new(kind, state)]));
    let (host, cx) = cx.add_window_view(|window, cx| DockHost(cx.new(|cx| Dock::from_snapshot(snapshot, window, cx))));
    cx.simulate_resize(size(px(width), px(height)));
    cx.run_until_parked();
    let dock = host.read_with(cx, |h, _| h.0.clone());
    let (widget, pane) = dock.read_with(cx, |d, cx| (d.find_widget_by_kind(kind, cx).expect("the widget is live"), d.active_pane()));
    let widget = widget.downcast::<W>().expect("a widget of this kind");
    let header = leak(format!("dock-header:{}", pane.0));
    let home = cx.debug_bounds(header).expect("the pane has a header").origin;
    Docked { widget, cx, pane: pane.0, header, home }
}

impl<W: 'static> Docked<'_, W> {
    /// How far the dock itself is scrolled.
    pub fn dock_scroll(&mut self) -> (f32, f32) {
        let now = bounds(self.cx, self.header).origin - self.home;
        (f32::from(now.x), f32::from(now.y))
    }
}

/// Draws the window again.
pub(crate) fn refresh(cx: &mut VisualTestContext) {
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

/// `debug_bounds` wants a `'static` selector; every computed one is leaked once.
pub(crate) fn leak(selector: impl Into<String>) -> &'static str {
    thread_local! {
        static NAMES: RefCell<HashSet<&'static str>> = RefCell::default();
    }
    let selector = selector.into();
    NAMES.with_borrow_mut(|names| {
        if let Some(known) = names.get(selector.as_str()) {
            return *known;
        }
        let new: &'static str = Box::leak(selector.into_boxed_str());
        names.insert(new);
        new
    })
}

/// Where the element with this debug selector was drawn.
#[track_caller]
pub(crate) fn bounds(cx: &mut VisualTestContext, selector: &'static str) -> Bounds<Pixels> {
    cx.debug_bounds(selector).unwrap_or_else(|| panic!("`{selector}` is not drawn"))
}

/// The left and top edges of [`bounds`].
#[track_caller]
pub(crate) fn at(cx: &mut VisualTestContext, selector: &'static str) -> (f32, f32) {
    let b = bounds(cx, selector);
    (f32::from(b.origin.x), f32::from(b.origin.y))
}

/// The middle of the part of `selector` that is inside `clip` (both debug selectors): where a person points at it.
#[track_caller]
pub(crate) fn middle(cx: &mut VisualTestContext, selector: &'static str, clip: &'static str) -> (f32, f32) {
    let seen = bounds(cx, selector).intersect(&bounds(cx, clip));
    assert!(seen.size.width > px(4.) && seen.size.height > px(4.), "`{selector}` is not in view inside `{clip}`: {seen:?}");
    let c = seen.center();
    (f32::from(c.x), f32::from(c.y))
}

/// A click in the middle of the element with this debug selector.
#[track_caller]
pub(crate) fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let b = bounds(cx, selector);
    cx.simulate_click(b.center(), Modifiers::none());
    cx.run_until_parked();
}

/// A click at (x, y).
pub(crate) fn click_at(cx: &mut VisualTestContext, x: f32, y: f32) {
    cx.simulate_click(point(px(x), px(y)), Modifiers::none());
    cx.run_until_parked();
}
