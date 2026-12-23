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
use mlc_ui_kit::sweep::{Findings, Region, Rig, TOL};
use mlc_ui_kit::test_scene::{pause, wheel};
use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, MockOptions, MockSource, SourceEvent};
use mlc_ui_workspace::{Dock, LayoutSnapshot, TreeSnapshot, Widget, WidgetSnapshot};
use serde_json::Value;

type Answer = Box<dyn Fn(&Request) -> Option<Result<Response, String>> + Send + Sync>;

/// The seeded mock, with a test's own answers in front of it.
pub(crate) struct Stage {
    pub mock: MockSource,
    answers: Mutex<Vec<Answer>>,
    seen: Mutex<Vec<Request>>,
    /// The connection is the test's own ([`start_with_a_line`]): the store hears nothing else.
    line: Option<Mutex<Vec<futures::channel::mpsc::UnboundedSender<SourceEvent>>>>,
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
    fn events(&self) -> futures::channel::mpsc::UnboundedReceiver<SourceEvent> {
        let Some(line) = &self.line else { return self.mock.events() };
        let (ours, theirs) = futures::channel::mpsc::unbounded();
        ours.unbounded_send(SourceEvent::Connection(ConnectionState::Connected)).unwrap();
        line.lock().unwrap().push(ours);
        theirs
    }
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
    pub fn history(&self, room: Room, mut messages: Vec<Message>) {
        // Stored messages are numbered in the order they came (`Message::place`).
        messages.iter_mut().zip(1..).filter(|(m, _)| m.place.seq == 0).for_each(|(m, n)| m.place.seq = n);
        self.answer(move |request| match request {
            Request::RoomPage { room: asked, before, limit } if *asked == room => {
                Some(Ok(Response::RoomPage(mlc_protocol::timeline::RoomPage::of(&messages, *before, *limit as usize))))
            }
            Request::History { room: asked, before, limit } if *asked == room => {
                let end = before.map_or(messages.len(), |id| messages.iter().position(|m| m.id == id).unwrap_or(0));
                Some(Ok(Response::Messages(messages[end.saturating_sub(*limit as usize)..end].to_vec())))
            }
            _ => None,
        });
    }

    /// The connection to the daemon is lost ([`start_with_a_line`]).
    pub fn cut(&self) {
        for store in self.line.as_ref().expect("a stage with a line").lock().unwrap().iter() {
            store.unbounded_send(SourceEvent::Connection(ConnectionState::Disconnected { error: "mlcd is down".into() })).unwrap();
        }
    }

    /// What `f` makes of the requests so far.
    pub fn requests<T>(&self, f: impl Fn(&Request) -> Option<T>) -> Vec<T> { self.seen.lock().unwrap().iter().filter_map(f).collect() }

    /// How many requests so far `f` says yes to.
    pub fn count(&self, f: impl Fn(&Request) -> bool) -> usize { self.seen.lock().unwrap().iter().filter(|r| f(r)).count() }
}

/// A store on a fresh [`Stage`], with everything a widget needs installed.
pub(crate) fn start(cx: &mut TestAppContext) -> (Entity<AppStore>, Arc<Stage>) { start_on(cx, None) }

/// [`start`], with a connection that the test can cut. The store gets no events.
pub(crate) fn start_with_a_line(cx: &mut TestAppContext) -> (Entity<AppStore>, Arc<Stage>) { start_on(cx, Some(Mutex::default())) }

fn start_on(cx: &mut TestAppContext, line: Option<Mutex<Vec<futures::channel::mpsc::UnboundedSender<SourceEvent>>>>) -> (Entity<AppStore>, Arc<Stage>) {
    // SAFETY: every test of this binary sets the same value; the mock source never writes there.
    unsafe { std::env::set_var("MLC_HOME", std::env::temp_dir().join("mlc-ui-chat-unit-home")) };
    let mock = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let stage = Arc::new(Stage { mock, answers: Mutex::new(Vec::new()), seen: Mutex::new(Vec::new()), line });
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

/// What a test transcript is made of: messages one minute apart, oldest first.
pub(crate) struct Script {
    room: Room,
    pub category: CategoryId,
    pub messages: Vec<Message>,
}

impl Script {
    pub fn new(category: CategoryId, room: Room) -> Self { Self { room, category, messages: Vec::new() } }

    pub fn say(&mut self, author: Author, parts: Vec<Part>) -> MessageId {
        let created_ms = 1_700_000_000_000 + self.messages.len() as u64 * 60_000;
        let m = Message { id: MessageId::new(), category: self.category, room: self.room, author, created_ms, parts, status: MessageStatus::Complete, place: Default::default() };
        self.messages.push(m.clone());
        m.id
    }

    /// `n` short messages of a person.
    pub fn chatter(&mut self, n: usize) {
        for i in 0..n {
            self.say(Author::Human, vec![Part::Text { text: format!("note {i}\n\nwith a second paragraph") }]);
        }
    }
}

/// One part of plain text.
pub(crate) fn text(text: impl Into<String>) -> Vec<Part> { vec![Part::Text { text: text.into() }] }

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

/// A `width` by `height` PNG of one color (stored, not compressed).
pub(crate) fn png(width: u32, height: u32) -> Vec<u8> {
    fn crc(data: &[u8]) -> u32 {
        !data.iter().fold(!0u32, |c, &b| (0..8).fold(c ^ b as u32, |c, _| if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 }))
    }
    let raw: Vec<u8> = (0..height).flat_map(|_| std::iter::once(0).chain((0..width).flat_map(|_| [200, 30, 30]))).collect();
    let mut stream = vec![0x78, 0x01];
    let blocks = raw.len().div_ceil(65_535);
    for (i, block) in raw.chunks(65_535).enumerate() {
        stream.push((i + 1 == blocks) as u8);
        stream.extend((block.len() as u16).to_le_bytes());
        stream.extend((!(block.len() as u16)).to_le_bytes());
        stream.extend(block);
    }
    let (a, b) = raw.iter().fold((1u32, 0u32), |(a, b), &x| ((a + x as u32) % 65_521, (b + (a + x as u32) % 65_521) % 65_521));
    stream.extend(((b << 16) | a).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = [width.to_be_bytes(), height.to_be_bytes()].concat();
    header.extend([8, 2, 0, 0, 0]);
    for (kind, data) in [(b"IHDR", &header), (b"IDAT", &stream), (b"IEND", &Vec::new())] {
        let body = [kind.as_slice(), data].concat();
        out.extend((data.len() as u32).to_be_bytes());
        out.extend(&body);
        out.extend(crc(&body).to_be_bytes());
    }
    out
}

/// What every list of a widget has to do in a dock that is lower than the widget needs, so that both can scroll. The wheel
/// is at (x, y), over the list, which is at its start; `position` reads how far it is scrolled.
///
/// The list goes down alone, also when a flick runs into its end; the next flick there scrolls the dock; back up in the
/// same breath it is the dock's still, and the list does not move along; the flick after that is the list's again.
#[track_caller]
pub(crate) fn assert_the_list_or_the_dock<W: 'static>(pane: &mut Docked<W>, (x, y): (f32, f32), position: impl Fn(&mut VisualTestContext) -> f32) {
    let read = |pane: &mut Docked<W>| (position(pane.cx), pane.dock_scroll());
    assert_eq!(read(pane), (0., (0., 0.)), "both start at their start");
    pane.cx.simulate_event(wheel(x, y, -10.));
    assert_eq!(read(pane), (-10., (0., 0.)), "the list moves, the dock does not");
    // To its end. A list that measures its rows as they come gets there in several goes.
    let mut end = 0.;
    while position(pane.cx) != end {
        end = position(pane.cx);
        pane.cx.simulate_event(wheel(x, y, -100_000.));
    }
    assert!(end < -10., "the list went on ({end})");
    pane.cx.simulate_event(wheel(x, y, -10.));
    assert_eq!(read(pane), (end, (0., 0.)), "the rest of the flick ends in the list");
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, -10.));
    assert_eq!(read(pane), (end, (0., -10.)), "the next one scrolls the dock");
    pane.cx.simulate_event(wheel(x, y, 5.));
    assert_eq!(read(pane), (end, (0., -5.)), "and takes it back, the dock alone");
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, 8.));
    assert_eq!(read(pane), (end + 8., (0., -5.)), "then it is the list's turn again");
}

/// Every part of `first` is where it is in `settled`.
pub(crate) fn compare_frames(case: &str, settled: &[Region], first: &[Region], found: &mut Findings) {
    let find = |list: &[Region], name: &str| list.iter().find(|r| r.name == name).cloned();
    for s in settled {
        match find(first, &s.name) {
            Some(f) => {
                let off = [f.left() - s.left(), f.right() - s.right(), f.top() - s.top(), f.bottom() - s.bottom()].into_iter().map(f32::abs).fold(0., f32::max);
                found.check("late", off <= TOL, || format!("{case}: {} settles at {} ({off:.1} px)", f.describe(), s.describe()));
            }
            None => found.push("late", format!("{case}: {} is not in the first frame", s.describe())),
        }
    }
    for f in first {
        if find(settled, &f.name).is_none() {
            found.push("late", format!("{case}: {} goes away once settled", f.describe()));
        }
    }
}

/// A flick of the wheel over the middle of `part`, once an earlier one is over.
#[track_caller]
pub(crate) fn flick(rig: &mut Rig, part: &str, dy: f32) {
    let at = rig.region(part).unwrap_or_else(|| panic!("`{part}` is not drawn")).bounds.center();
    pause(rig.cx);
    rig.cx.simulate_event(wheel(f32::from(at.x), f32::from(at.y), dy));
    rig.cx.run_until_parked();
}

/// `inner` is not wider than `outer` on either side. (What is higher than its part scrolls.)
pub(crate) fn across(found: &mut Findings, case: &str, inner: &Region, outer: &Region) {
    let by = (outer.left() - inner.left()).max(inner.right() - outer.right());
    found.check("across", by <= TOL, || format!("{case}: {} sticks out of {} at the side by {by:.1} px", inner.describe(), outer.describe()));
}

/// Every control in the last frame, under its accessible name.
pub(crate) fn controls(rig: &mut Rig) -> Vec<Region> {
    use gpui::Role;
    rig.cx.update(|window, _| {
        let scale = window.scale_factor();
        let nodes = window.last_a11y_tree_update().into_iter().flat_map(|tree| &tree.nodes);
        let named = nodes.filter(|(_, n)| matches!(n.role(), Role::Button | Role::Switch | Role::TextInput)).filter_map(|(_, n)| {
            let (b, at) = (n.bounds()?, |x: f64, y: f64| gpui::point(px(x as f32 / scale), px(y as f32 / scale)));
            Some(Region { name: format!("[{}]", n.label()?), bounds: Bounds::from_corners(at(b.x0, b.y0), at(b.x1, b.y1)) })
        });
        named.collect()
    })
}
