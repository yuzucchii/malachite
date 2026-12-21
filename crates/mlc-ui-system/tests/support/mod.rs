//! Layout sweep helpers, reusable for any widget.
//!
//! A widget is mounted in a window the way the app mounts it ([`mount_pane`]: a clipping pane
//! with a cached or plain view; [`mount_dock`]: a real `Dock` split with the widget in the left
//! pane), the window or the divider is resized ([`Rig::resize`], [`Rig::drag_divider`]), and the
//! regions the widget tagged with `debug_selector(..)` are read back and checked: stacked regions
//! must be ordered and disjoint, a region must lie inside its parent, siblings in a row must not
//! collide.
//!
//! * [`Rig::resize_first_frame`] keeps only the FIRST frame drawn at the new size: it is the one
//!   that shows a layout which waits for a measurement (the one-frame-late pattern) with the
//!   layout of the old size. The test platform otherwise draws the follow-up frames inside the
//!   same call, so a settled sweep cannot see it.
//! * Every check records a [`Findings`] entry instead of panicking at the first one, so a sweep over
//!   many sizes reports every violation at once (`SWEEP_PER_KIND=<n>` prints more of them).
//!
//! Nothing here knows the widget under test. Tag the regions in the widget (`debug_selector` costs
//! nothing in release builds), give the sweep their names, and call the checks.
//!
//! ```ignore
//! let (mut rig, _widget) = support::mount_pane(cx, true, |window, cx| cx.new(|cx| MyWidget::new(window, cx)));
//! let mut found = support::Findings::default();
//! for (w, h) in support::sizes(&[1000., 360.], &[600., 300.]) {
//!     rig.resize(w, h);
//!     let root = rig.region("my-root").unwrap();
//!     let parts = rig.regions(&["my-header", "my-body"]);
//!     found.stacked(&format!("{w}x{h}"), &parts);
//!     for p in &parts { found.inside(&format!("{w}x{h}"), p, &root); }
//! }
//! found.assert_clean("my widget");
//! ```

use gpui::{
    AnyView, App, AppContext as _, Bounds, Context, Entity, IntoElement, Modifiers, MouseButton, ParentElement as _, Pixels, Render,
    SharedString, Styled as _, StyleRefinement, TestAppContext, VisualTestContext, WeakEntity, Window, canvas, div, point, px, size,
};
use mlc_ui_workspace::{
    AnyWidget, Axis, Dock, KindTraits, LayoutSnapshot, Node, TreeSnapshot, Widget, WidgetRegistry, WidgetSnapshot,
};
use serde_json::Value;
use std::cell::Cell;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::rc::Rc;

/// Layout tolerance: two regions may overlap by this much (rounding of fractional layouts).
pub const TOL: f32 = 0.5;

// ───────────────────────────── regions ─────────────────────────────

/// A named rectangle read back from the last frame.
#[derive(Clone, Debug)]
pub struct Region {
    pub name: String,
    pub bounds: Bounds<Pixels>,
}

impl Region {
    pub fn left(&self) -> f32 { f32::from(self.bounds.left()) }
    pub fn right(&self) -> f32 { f32::from(self.bounds.right()) }
    pub fn top(&self) -> f32 { f32::from(self.bounds.top()) }
    pub fn bottom(&self) -> f32 { f32::from(self.bounds.bottom()) }
    pub fn width(&self) -> f32 { f32::from(self.bounds.size.width) }
    pub fn height(&self) -> f32 { f32::from(self.bounds.size.height) }

    pub fn describe(&self) -> String {
        format!("{} [x {:.1}..{:.1}, y {:.1}..{:.1}]", self.name, self.left(), self.right(), self.top(), self.bottom())
    }
}

/// `(width, height)` pairs, widths varying fastest.
pub fn sizes(widths: &[f32], heights: &[f32]) -> Vec<(f32, f32)> {
    heights.iter().flat_map(|h| widths.iter().map(move |w| (*w, *h))).collect()
}

/// `debug_bounds` wants a `'static` selector; every distinct selector is leaked once.
fn leak(selector: &str) -> &'static str {
    thread_local! {
        static NAMES: std::cell::RefCell<HashMap<String, &'static str>> = std::cell::RefCell::new(HashMap::new());
    }
    NAMES.with(|names| {
        *names.borrow_mut().entry(selector.to_string()).or_insert_with(|| Box::leak(selector.to_string().into_boxed_str()))
    })
}

// ───────────────────────────── findings ─────────────────────────────

/// Violations collected over a sweep (a case label says where each one happened).
#[derive(Default)]
pub struct Findings {
    items: Vec<(String, String)>,
}

impl Findings {
    pub fn is_empty(&self) -> bool { self.items.is_empty() }

    pub fn push(&mut self, kind: &str, message: String) { self.items.push((kind.to_string(), message)); }

    /// `parts` are stacked top to bottom: each starts at or below the previous one's bottom.
    pub fn stacked(&mut self, case: &str, parts: &[Region]) {
        for pair in parts.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            if b.top() < a.bottom() - TOL {
                self.push(
                    "stacked",
                    format!("{case}: {} overlaps {} by {:.1} px", b.describe(), a.describe(), a.bottom() - b.top()),
                );
            }
        }
    }

    /// `parts` are laid out left to right: each starts at or right of the previous one's right edge.
    pub fn beside(&mut self, case: &str, parts: &[Region]) {
        for pair in parts.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            if b.left() < a.right() - TOL {
                self.push(
                    "beside",
                    format!("{case}: {} overlaps {} by {:.1} px", b.describe(), a.describe(), a.right() - b.left()),
                );
            }
        }
    }

    /// `inner` lies inside `outer` (on every side).
    pub fn inside(&mut self, case: &str, inner: &Region, outer: &Region) {
        let over = [
            ("left", outer.left() - inner.left()),
            ("right", inner.right() - outer.right()),
            ("top", outer.top() - inner.top()),
            ("bottom", inner.bottom() - outer.bottom()),
        ];
        for (side, by) in over {
            if by > TOL {
                self.push("inside", format!("{case}: {} sticks out of {} on the {side} by {by:.1} px", inner.describe(), outer.describe()));
            }
        }
    }

    /// No two of `parts` intersect (in any direction).
    pub fn disjoint(&mut self, case: &str, parts: &[Region]) {
        for (i, a) in parts.iter().enumerate() {
            for b in &parts[i + 1..] {
                let x = a.right().min(b.right()) - a.left().max(b.left());
                let y = a.bottom().min(b.bottom()) - a.top().max(b.top());
                if x > TOL && y > TOL {
                    self.push("disjoint", format!("{case}: {} and {} intersect by {x:.1} x {y:.1} px", a.describe(), b.describe()));
                }
            }
        }
    }

    /// Record a plain check.
    pub fn check(&mut self, kind: &str, ok: bool, message: impl FnOnce() -> String) {
        if !ok {
            self.push(kind, message());
        }
    }

    /// Count of findings per kind, then up to `per_kind` messages of each kind: what a failed
    /// sweep prints (one kind with hundreds of hits must not hide the others).
    pub fn summary(&self, per_kind: usize) -> String {
        let mut kinds: Vec<(&str, usize)> = Vec::new();
        for (kind, _) in &self.items {
            match kinds.iter_mut().find(|(k, _)| k == kind) {
                Some((_, n)) => *n += 1,
                None => kinds.push((kind, 1)),
            }
        }
        let mut out = format!("{} finding(s):", self.items.len());
        for (kind, n) in &kinds {
            let _ = write!(out, " {kind} x{n}");
        }
        for (kind, n) in kinds {
            for (_, message) in self.items.iter().filter(|(k, _)| k == kind).take(per_kind) {
                let _ = write!(out, "\n  - [{kind}] {message}");
            }
            if n > per_kind {
                let _ = write!(out, "\n  ... {} more [{kind}]", n - per_kind);
            }
        }
        out
    }

    /// Panics with the summary when anything was found. `SWEEP_PER_KIND=<n>` prints `n`
    /// messages per kind instead of the default 8.
    pub fn assert_clean(&self, what: &str) {
        let per_kind = std::env::var("SWEEP_PER_KIND").ok().and_then(|v| v.parse().ok()).unwrap_or(8);
        assert!(self.is_empty(), "{what}: {}", self.summary(per_kind));
    }
}

// ───────────────────────────── mounting ─────────────────────────────

/// A mounted widget in a window, with the helpers a sweep needs.
pub struct Rig<'a> {
    pub cx: &'a mut VisualTestContext,
    pub dock: Option<Entity<Dock>>,
    /// Armed by [`Rig::resize_first_frame`] (pane hosts only).
    probe: Option<Probe>,
}

/// What [`Rig::resize_first_frame`] needs from the host.
struct Probe {
    armed: Rc<Cell<bool>>,
    /// Whether the widget is gone.
    gone: Box<dyn Fn(&mut VisualTestContext) -> bool>,
}

impl Rig<'_> {
    /// Resize the window and let the frames settle.
    pub fn resize(&mut self, width: f32, height: f32) {
        self.cx.simulate_resize(size(px(width), px(height)));
        self.cx.run_until_parked();
    }

    /// Resize the window and keep only the FIRST frame drawn at the new size.
    ///
    /// A widget that measures itself after layout and fixes itself up on a later frame (the
    /// one-frame-late pattern: `on_children_prepainted` + `window.defer` + `notify`) draws that
    /// first frame with the layout of the old size. The test platform draws follow-up frames
    /// inside the same call, so they cannot be told apart afterwards; here the widget is dropped
    /// by an effect that runs right after the first frame and before its own deferred
    /// callbacks, so no second frame follows. `region` then reads the first frame. The widget
    /// is gone afterwards: mount a new rig for the next case. Pane hosts only.
    pub fn resize_first_frame(&mut self, width: f32, height: f32) {
        let probe = self.probe.as_ref().expect("resize_first_frame needs a pane host");
        probe.armed.set(true);
        self.resize(width, height);
        let probe = self.probe.as_ref().unwrap();
        assert!(!probe.armed.get(), "the probe never ran: no frame was drawn");
        assert!((probe.gone)(self.cx), "the widget survived the first frame: a second frame may have been drawn");
    }

    /// Bounds of the last frame's element with this selector.
    pub fn region(&mut self, name: &str) -> Option<Region> {
        self.cx.debug_bounds(leak(name)).map(|bounds| Region { name: name.to_string(), bounds })
    }

    /// The regions that exist, in the order given.
    pub fn regions(&mut self, names: &[&str]) -> Vec<Region> { names.iter().filter_map(|n| self.region(n)).collect() }

    /// `prefix0`, `prefix1`, ... until the first one that is not on screen (at most `limit`).
    pub fn indexed(&mut self, prefix: &str, limit: usize) -> Vec<Region> {
        (0..limit).map_while(|i| self.region(&format!("{prefix}{i}"))).collect()
    }

    /// Drag the dock's first divider horizontally to window x `to_x` (mouse down, moves, up).
    pub fn drag_divider(&mut self, to_x: f32) {
        let dock = self.dock.clone().expect("mounted without a dock");
        let split = self.cx.update(|_, cx| match dock.read(cx).layout().root() {
            Node::Split(s) => s.id.0,
            Node::Tabs(_) => panic!("the dock has no split"),
        });
        let handle = self.region(&format!("dock-divider:{split}:0")).expect("divider on screen");
        let from = handle.bounds.center();
        let none = Modifiers::none();
        self.cx.simulate_mouse_down(from, MouseButton::Left, none);
        let steps = 4;
        for i in 1..=steps {
            let x = f32::from(from.x) + (to_x - f32::from(from.x)) * i as f32 / steps as f32;
            self.cx.simulate_mouse_move(point(px(x), from.y), MouseButton::Left, none);
        }
        self.cx.simulate_mouse_up(point(px(to_x), from.y), MouseButton::Left, none);
        self.cx.run_until_parked();
    }
}

/// A pane the way the dock builds one: a clipping box that fills the window, holding the view
/// (`cached`: through `AnyView::cached(size_full)`, as the dock does; else as a plain child).
struct PaneHost {
    /// `None` once [`Rig::resize_first_frame`] dropped the widget.
    view: Option<AnyView>,
    cached: bool,
    armed: Rc<Cell<bool>>,
}

impl Render for PaneHost {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = div().relative().flex().flex_1().w_full().min_h(px(0.)).overflow_hidden();
        let content = match (&self.view, self.cached) {
            (Some(view), true) => content.child(view.clone().cached(StyleRefinement::default().size_full())),
            (Some(view), false) => content.child(view.clone()),
            (None, _) => content,
        };
        // Prepaints before the widget (an earlier sibling), so its deferred effect is queued
        // first: it runs right after the frame, before anything the widget deferred.
        let (armed, host) = (self.armed.clone(), cx.entity().downgrade());
        let probe = canvas(
            move |_, window, cx| {
                if armed.replace(false) {
                    let host = host.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = host.update(cx, |host, _| host.view = None);
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_0();
        div().size_full().flex().flex_col().overflow_hidden().child(probe).child(content)
    }
}

/// Mount the view `build` creates in a window-filling pane. The host holds the only strong
/// handle: the weak one returned lets a test observe the widget without keeping it alive.
pub fn mount_pane<V: Render>(
    cx: &mut TestAppContext,
    cached: bool,
    build: impl FnOnce(&mut Window, &mut App) -> Entity<V>,
) -> (Rig<'_>, WeakEntity<V>) {
    let armed = Rc::new(Cell::new(false));
    let mut weak = None;
    let (_, vcx) = cx.add_window_view(|window, cx| {
        let view = build(window, cx);
        weak = Some(view.downgrade());
        PaneHost { view: Some(view.into()), cached, armed: armed.clone() }
    });
    vcx.run_until_parked();
    let weak: WeakEntity<V> = weak.expect("the host built the view");
    let probe_weak = weak.clone();
    let gone: Box<dyn Fn(&mut VisualTestContext) -> bool> = Box::new(move |cx| cx.update(|_, _| probe_weak.upgrade().is_none()));
    (Rig { cx: vcx, dock: None, probe: Some(Probe { armed, gone }) }, weak)
}

/// A filler widget for the second pane of [`mount_dock`].
struct Filler;

impl Widget for Filler {
    fn kind(&self) -> SharedString { "sweep-filler".into() }
    fn title(&self, _cx: &App) -> SharedString { "Filler".into() }
}

impl Render for Filler {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement { div().size_full() }
}

struct DockHost(Entity<Dock>);

impl Render for DockHost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement { div().size_full().child(self.0.clone()) }
}

/// Mount `kind` (registered in the `WidgetRegistry`) in the left pane of a real dock: two
/// panes side by side, split 60 / 40, the window resizes both and the divider moves them.
pub fn mount_dock<'a>(cx: &'a mut TestAppContext, kind: &str, state: Value) -> Rig<'a> {
    cx.update(|cx| {
        cx.default_global::<WidgetRegistry>().register_with(
            "sweep-filler",
            "Filler",
            KindTraits { min_size: Some((120., 120.)), ..Default::default() },
            |_, _, cx| AnyWidget::new(cx.new(|_| Filler)),
        );
    });
    let snapshot = LayoutSnapshot::new(TreeSnapshot::split(
        Axis::Horizontal,
        vec![
            (0.6, TreeSnapshot::tabs(vec![WidgetSnapshot::new(kind, state)])),
            (0.4, TreeSnapshot::tabs(vec![WidgetSnapshot::kind("sweep-filler")])),
        ],
    ));
    let (host, vcx) = cx.add_window_view(|window, cx| DockHost(cx.new(|cx| Dock::from_snapshot(snapshot, window, cx))));
    let dock = host.read_with(vcx, |h, _| h.0.clone());
    vcx.run_until_parked();
    Rig { cx: vcx, dock: Some(dock), probe: None }
}
