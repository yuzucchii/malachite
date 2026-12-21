//! Layout sweeps (feature `test-support`): resize a view through many sizes and check that its parts stay in order, apart
//! and inside each other. It knows nothing about the view under test.
//!
//! * **Mount.** [`mount_pane`] shows the view the way the dock shows a widget: in a clipping pane that fills the window,
//!   cached or plain. [`Rig::new`] takes a window that is already open (a whole app, a real dock).
//! * **Resize.** [`Rig::resize`] lets the frames settle. [`Rig::resize_first_frame`] keeps only the FIRST frame drawn at the
//!   new size, the one that shows a layout which waits for a measurement with the layout of the old size. The test
//!   platform draws the follow-up frames inside the same call, so a settled sweep cannot see that bug.
//! * **Read.** Tag the parts of the view with `debug_selector(..)` (it costs nothing in a release build) and read them
//!   back with [`Rig::region`], [`Rig::regions`] and [`Rig::indexed`].
//! * **Check.** [`Findings`] records every violation instead of stopping at the first, so one run reports them all
//!   (`SWEEP_PER_KIND=<n>` prints more of them).
//!
//! ```
//! use gpui::{AppContext as _, TestAppContext};
//! use mlc_ui_kit::sweep::{Findings, mount_pane, sizes};
//! # use gpui::{Context, IntoElement, Render, Window, div};
//! # struct MyWidget;
//! # impl Render for MyWidget {
//! #     fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement { div() }
//! # }
//!
//! // The body of a `#[gpui::test]`:
//! fn my_widget_stays_in_order_at_every_size(cx: &mut TestAppContext) {
//!     cx.update(mlc_ui_kit::init);
//!     let mut found = Findings::default();
//!     let (mut rig, _widget) = mount_pane(cx, true, |_window, cx| cx.new(|_| MyWidget));
//!     for (w, h) in sizes(&[1000., 360., 240.], &[600., 300.]) {
//!         rig.resize(w, h);
//!         let case = format!("{w}x{h}");
//!         let root = rig.region("my-root").expect("the widget is drawn");
//!         let parts = rig.regions(&["my-header", "my-list", "my-footer"]);
//!         found.stacked(&case, &parts);
//!         for part in &parts {
//!             found.inside(&case, part, &root);
//!         }
//!     }
//!     found.assert_clean("my widget");
//! }
//! ```

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::rc::Rc;

use gpui::{
    AnyView, App, Bounds, Context, Entity, IntoElement, ParentElement as _, Pixels, Render, StyleRefinement, Styled as _, TestAppContext,
    VisualTestContext, WeakEntity, Window, canvas, div, px, size,
};

/// Layout tolerance: two regions may overlap by this much (rounding of fractional layouts).
pub const TOL: f32 = 0.5;

// ── Regions ──────────────────────────────────────────────────────────────────────────────────────────────

/// A named rectangle read back from the last frame.
#[derive(Clone, Debug)]
pub struct Region {
    pub name: String,
    pub bounds: Bounds<Pixels>,
}

impl Region {
    pub fn left(&self) -> f32 {
        f32::from(self.bounds.left())
    }
    pub fn right(&self) -> f32 {
        f32::from(self.bounds.right())
    }
    pub fn top(&self) -> f32 {
        f32::from(self.bounds.top())
    }
    pub fn bottom(&self) -> f32 {
        f32::from(self.bounds.bottom())
    }
    pub fn width(&self) -> f32 {
        f32::from(self.bounds.size.width)
    }
    pub fn height(&self) -> f32 {
        f32::from(self.bounds.size.height)
    }

    /// The name and the edges, for a message.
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
        static NAMES: RefCell<HashMap<String, &'static str>> = RefCell::new(HashMap::new());
    }
    NAMES.with(|names| *names.borrow_mut().entry(selector.to_string()).or_insert_with(|| Box::leak(selector.to_string().into_boxed_str())))
}

// ── Findings ─────────────────────────────────────────────────────────────────────────────────────────────

/// Violations collected over a sweep. The `case` given to a check says where it happened (the size, the host).
#[derive(Default)]
pub struct Findings {
    items: Vec<(String, String)>,
}

impl Findings {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn push(&mut self, kind: &str, message: String) {
        self.items.push((kind.to_string(), message));
    }

    /// `parts` are stacked top to bottom: each starts at or below the previous one's bottom.
    pub fn stacked(&mut self, case: &str, parts: &[Region]) {
        for pair in parts.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            if b.top() < a.bottom() - TOL {
                self.push("stacked", format!("{case}: {} overlaps {} by {:.1} px", b.describe(), a.describe(), a.bottom() - b.top()));
            }
        }
    }

    /// `parts` are laid out left to right: each starts at or right of the previous one's right edge.
    pub fn beside(&mut self, case: &str, parts: &[Region]) {
        for pair in parts.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            if b.left() < a.right() - TOL {
                self.push("beside", format!("{case}: {} overlaps {} by {:.1} px", b.describe(), a.describe(), a.right() - b.left()));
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

    /// Records a plain check.
    pub fn check(&mut self, kind: &str, ok: bool, message: impl FnOnce() -> String) {
        if !ok {
            self.push(kind, message());
        }
    }

    /// The count of findings per kind, then up to `per_kind` messages of each kind: what a failed sweep prints (one
    /// kind with hundreds of hits must not hide the others).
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

    /// Panics with the summary when anything was found. `SWEEP_PER_KIND=<n>` prints `n` messages per kind instead of
    /// the default 8.
    #[track_caller]
    pub fn assert_clean(&self, what: &str) {
        let per_kind = std::env::var("SWEEP_PER_KIND").ok().and_then(|v| v.parse().ok()).unwrap_or(8);
        assert!(self.is_empty(), "{what}: {}", self.summary(per_kind));
    }
}

// ── Mounting ─────────────────────────────────────────────────────────────────────────────────────────────

/// A window with the view under test in it.
pub struct Rig<'a> {
    pub cx: &'a mut VisualTestContext,
    /// For [`Rig::resize_first_frame`] (pane hosts only).
    probe: Option<Probe>,
}

/// What [`Rig::resize_first_frame`] needs from the host.
struct Probe {
    armed: Rc<Cell<bool>>,
    /// Whether the view is gone.
    gone: Box<dyn Fn(&mut VisualTestContext) -> bool>,
}

impl<'a> Rig<'a> {
    /// A window that is open already, with whatever it shows. [`Rig::resize_first_frame`] needs [`mount_pane`].
    pub fn new(cx: &'a mut VisualTestContext) -> Self {
        Self { cx, probe: None }
    }

    /// Resizes the window and lets the frames settle.
    pub fn resize(&mut self, width: f32, height: f32) {
        self.cx.simulate_resize(size(px(width), px(height)));
        self.cx.run_until_parked();
    }

    /// Resizes the window and keeps only the FIRST frame drawn at the new size.
    ///
    /// A view that measures itself after layout and fixes itself up on a later frame (the one-frame-late pattern:
    /// `on_children_prepainted` or a `canvas`, then `window.defer` and `notify`) draws that first frame with the layout of
    /// the old size. The test platform draws follow-up frames inside the same call, so they cannot be told apart
    /// afterwards; here the view is dropped by an effect that runs right after the first frame and before its own
    /// deferred callbacks, so no second frame follows. `region` then reads the first frame. The view is gone
    /// afterwards: mount a new rig for the next case. Pane hosts only.
    pub fn resize_first_frame(&mut self, width: f32, height: f32) {
        self.probe.as_ref().expect("resize_first_frame needs a pane host (mount_pane)").armed.set(true);
        self.resize(width, height);
        let probe = self.probe.as_ref().expect("still a pane host");
        assert!(!probe.armed.get(), "the probe never ran: no frame was drawn");
        assert!((probe.gone)(self.cx), "the view survived the first frame: a second frame may have been drawn");
    }

    /// The last frame's element with this debug selector.
    pub fn region(&mut self, name: &str) -> Option<Region> {
        self.cx.debug_bounds(leak(name)).map(|bounds| Region { name: name.to_string(), bounds })
    }

    /// The regions that exist, in the order given.
    pub fn regions(&mut self, names: &[&str]) -> Vec<Region> {
        names.iter().filter_map(|n| self.region(n)).collect()
    }

    /// `prefix0`, `prefix1`, ... until the first one that is not on screen (at most `limit`).
    pub fn indexed(&mut self, prefix: &str, limit: usize) -> Vec<Region> {
        (0..limit).map_while(|i| self.region(&format!("{prefix}{i}"))).collect()
    }
}

/// A pane the way the dock builds one: a clipping box that fills the window, holding the view (`cached`: through
/// `AnyView::cached(size_full)`, as the dock does; else as a plain child).
struct PaneHost {
    /// `None` once [`Rig::resize_first_frame`] dropped the view.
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
        // Prepaints before the view (an earlier sibling), so its deferred effect is queued first: it runs right
        // after the frame, before anything the view deferred.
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

/// Mounts the view `build` creates in a pane that fills a new window. The host holds the only strong handle: the weak
/// one returned lets a test observe the view without keeping it alive.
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
    (Rig { cx: vcx, probe: Some(Probe { armed, gone }) }, weak)
}

#[cfg(test)]
mod tests {
    use gpui::{AppContext as _, InteractiveElement as _, point};

    use super::*;
    use crate::layout::responsive;

    fn region(name: &str, x: f32, y: f32, w: f32, h: f32) -> Region {
        Region { name: name.into(), bounds: Bounds::new(point(px(x), px(y)), size(px(w), px(h))) }
    }

    /// The number of findings a check makes.
    fn found(check: impl FnOnce(&mut Findings)) -> usize {
        let mut findings = Findings::default();
        check(&mut findings);
        findings.items.len()
    }

    #[test]
    fn the_checks_see_what_overlaps_and_what_sticks_out_and_allow_for_rounding() {
        let (a, b) = (region("a", 0., 0., 100., 50.), region("b", 0., 50., 100., 50.));
        let (up, left) = (region("up", 0., 49., 100., 50.), region("left", 99., 0., 50., 50.));
        assert_eq!(found(|f| f.stacked("s", &[a.clone(), b.clone()])), 0);
        assert_eq!(found(|f| f.stacked("s", &[a.clone(), up.clone()])), 1);
        assert_eq!(found(|f| f.stacked("s", &[a.clone(), region("r", 0., 49.6, 100., 50.)])), 0, "within the tolerance");
        assert_eq!(found(|f| f.stacked("s", &[b.clone(), a.clone()])), 1, "the order matters");
        assert_eq!(found(|f| f.beside("s", &[a.clone(), region("r", 100., 0., 50., 50.)])), 0);
        assert_eq!(found(|f| f.beside("s", &[a.clone(), left.clone()])), 1);
        assert_eq!(found(|f| f.disjoint("s", &[a.clone(), b.clone(), region("c", 100., 0., 10., 100.)])), 0, "touching is not overlapping");
        assert_eq!(found(|f| f.disjoint("s", &[a.clone(), up, left])), 3, "every pair is checked");
        assert_eq!(found(|f| f.inside("s", &region("in", 10., 10., 20., 20.), &a)), 0);
        assert_eq!(found(|f| f.inside("s", &region("in", -5., -5., 120., 70.), &a)), 4, "one finding per side");
    }

    #[test]
    fn a_failed_sweep_counts_every_kind_and_prints_a_few_of_each() {
        let mut f = Findings::default();
        for n in 0..5 {
            f.push("stacked", format!("case {n}"));
        }
        f.check("rows", false, || "no row was drawn".into());
        f.check("rows", true, || unreachable!("a check that holds writes no message"));
        let text = f.summary(2);
        assert!(text.starts_with("6 finding(s): stacked x5 rows x1"), "{text}");
        assert!(text.contains("case 1") && !text.contains("case 2") && text.contains("... 3 more [stacked]"), "{text}");
        assert!(text.contains("[rows] no row was drawn"), "{text}");
    }

    /// A view with a box as wide as the view: `late` takes the width from the frame before (measured, then `notify`),
    /// which is the bug; otherwise it takes it from the layout of this frame.
    struct Wide {
        late: bool,
        measured: Rc<Cell<f32>>,
    }

    impl Render for Wide {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let bar = |width: f32| div().debug_selector(|| "bar".into()).h(px(10.)).w(px(width));
            let root = div().debug_selector(|| "root".into()).size_full();
            if !self.late {
                return root.child(responsive(move |size, _, _| bar(f32::from(size.width))));
            }
            let (measured, me) = (self.measured.clone(), cx.entity_id());
            let measure = canvas(
                move |bounds, window, cx| {
                    if measured.replace(f32::from(bounds.size.width)) != f32::from(bounds.size.width) {
                        window.defer(cx, move |_, cx| cx.notify(me));
                    }
                },
                |_, _, _, _| {},
            );
            root.child(measure.absolute().size_full()).child(bar(self.measured.get()))
        }
    }

    /// How far the bar sticks out of the view, after a resize from 800 to 300 px.
    fn narrowed(cx: &mut TestAppContext, late: bool, cached: bool, first_frame: bool) -> f32 {
        let (mut rig, _) = mount_pane(cx, cached, |_, cx| cx.new(|_| Wide { late, measured: Rc::default() }));
        rig.resize(800., 300.);
        assert_eq!(rig.region("bar").expect("drawn").width(), 800.);
        if first_frame {
            rig.resize_first_frame(300., 300.);
        } else {
            rig.resize(300., 300.);
        }
        let (root, bar) = (rig.region("root").expect("drawn"), rig.region("bar").expect("drawn"));
        assert_eq!(root.width(), 300.);
        bar.right() - root.right()
    }

    #[gpui::test]
    fn only_the_first_frame_shows_a_layout_that_waits_for_a_measurement(cx: &mut TestAppContext) {
        for cached in [false, true] {
            assert_eq!(narrowed(cx, true, cached, false), 0., "cached={cached}: settled, the late layout looks right");
            assert_eq!(narrowed(cx, true, cached, true), 500., "cached={cached}: its first frame has the old width");
            assert_eq!(narrowed(cx, false, cached, true), 0., "cached={cached}: a responsive layout is right at once");
        }
    }

    #[gpui::test]
    fn a_window_that_is_open_already_can_be_swept(cx: &mut TestAppContext) {
        let (_, vcx) = cx.add_window_view(|_, _| Wide { late: false, measured: Rc::default() });
        let mut rig = Rig::new(vcx);
        for (w, h) in sizes(&[400., 200.], &[300., 100.]) {
            rig.resize(w, h);
            assert_eq!((rig.region("bar").expect("drawn").width(), rig.region("root").expect("drawn").height()), (w, h));
        }
        assert_eq!(rig.regions(&["bar", "nowhere", "root"]).len(), 2, "what is not drawn is left out");
        assert!(rig.indexed("bar", 3).is_empty(), "there is no bar0");
    }
}
