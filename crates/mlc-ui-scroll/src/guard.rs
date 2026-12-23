//! The GPUI half of scroll arbitration: [`ScrollProbe`] (how to read where a container is scrolled to), the
//! per-window latch store, and [`ScrollGuard`], the transparent element that arbitrates one container.
//!
//! See the [crate] docs for the model and for why it is built this way.

use std::any::Any;
use std::collections::HashMap;
use std::panic::Location;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    A11ySubtreeBuilder, App, Bounds, DispatchPhase, Element, ElementId, Global, GlobalElementId, Hitbox, HitboxBehavior,
    InspectorElementId, InteractiveElement, Instant, Interactivity, LayoutId, ListState, ParentElement, Pixels, Point,
    ScrollEvent, ScrollHandle, StatefulInteractiveElement, StyleRefinement, Styled, TouchPhase, UniformListScrollHandle, Window,
    WindowId, point, px,
};

use super::latch::{GestureAxis, GesturePhase, Pointer, ScrollLatch, Travel, Verdict};

// ── Probes ───────────────────────────────────────────────────────────────────────────────────────────────

/// How to read where a scroll container is scrolled to, as one comparable [`Point`].
///
/// The guard reads it when a scroll event starts and again when it reaches the guard on its way back out, and
/// "the container moved for this event" is simply "the two readings differ" along the way the gesture goes
/// ([`Travel`](crate::Travel)). Nothing is predicted from the event, so concurrent scroll and clamping at the ends count
/// exactly as GPUI applied them.
///
/// Built from the handle the container is already tracked with:
///
/// * `ScrollProbe::from(&ScrollHandle)`: a `div` scroller (its offset);
/// * `ScrollProbe::from(&UniformListScrollHandle)`: a `uniform_list` (the base handle's offset);
/// * `ScrollProbe::from(&ListState)`: a `gpui::list` (the scroll position in pixels as the scrollbar sees it,
///   the same number whether the list is at its end by an explicit anchor or by being pinned to the bottom);
/// * [`ScrollProbe::custom`]: anything else that scrolls its own content from an `on_scroll` handler.
#[derive(Clone)]
pub struct ScrollProbe {
    kind: Kind,
    restore: Option<RestorePosition>,
}

type ReadPosition = Rc<dyn Fn(&App) -> Point<Pixels>>;
type RestorePosition = Rc<dyn Fn(Point<Pixels>, &mut App)>;

#[derive(Clone)]
enum Kind {
    Handle(ScrollHandle),
    List(ListState),
    Custom(ReadPosition),
}

impl ScrollProbe {
    /// A probe that calls `read` for the position. `read` runs twice per scroll event that reaches the guard,
    /// inside the window's event dispatch: keep it to a field read. It must not read an entity that can be in the
    /// middle of an update; mirror the offset into a `Rc<Cell<Point<Pixels>>>` the entity writes instead.
    ///
    /// Only a move along the way the gesture goes counts, so the scroller need not look at the axis itself: what the
    /// jitter of a sideways swipe did to it is put back if the probe can ([`Self::restoring`]), and does not make it the
    /// owner either way. (A `gpui::OngoingScroll` is not needed, and lets the first event of a gesture choose the axis.)
    pub fn custom(read: impl Fn(&App) -> Point<Pixels> + 'static) -> Self {
        Self { kind: Kind::Custom(Rc::new(read)), restore: None }
    }

    /// Teaches the probe to put the scroller back where it was, with `restore(position, cx)`.
    ///
    /// The guard uses it when a container scrolled only because the page moved under a parked pointer (a flick of
    /// the page carried an inner box under the pointer, and the inner box's own listener moved it): the move is
    /// undone (once the page, the owner of the gesture, takes the event), so the box stays put and the page goes on
    /// scrolling. A `ScrollHandle`, `UniformListScrollHandle` or `ListState` probe restores itself; a custom probe is
    /// restored only if given this. A container that cannot be restored is left where its own listener put it: it scrolls along with
    /// the page, as it would without a guard.
    pub fn restoring(mut self, restore: impl Fn(Point<Pixels>, &mut App) + 'static) -> Self {
        self.restore = Some(Rc::new(restore));
        self
    }

    /// The current position. Equal readings mean "did not move".
    pub fn position(&self, cx: &App) -> Point<Pixels> {
        match &self.kind {
            Kind::Handle(handle) => handle.offset(),
            Kind::List(state) => state.scroll_px_offset_for_scrollbar(),
            Kind::Custom(read) => read(cx),
        }
    }

    /// Puts the container back at `to` if the probe knows how. Returns whether it did.
    fn restore(&self, to: Point<Pixels>, cx: &mut App) -> bool {
        match (&self.restore, &self.kind) {
            (Some(restore), _) => restore(to, cx),
            (None, Kind::Handle(handle)) => handle.set_offset(to),
            // The scrollbar's setter writes the very number `position` reads, and a list that follows its tail takes
            // hold of it again when `to` is the end.
            (None, Kind::List(state)) => state.set_offset_from_scrollbar(to),
            (None, Kind::Custom(_)) => return false,
        }
        true
    }
}

impl From<&ScrollHandle> for ScrollProbe {
    fn from(handle: &ScrollHandle) -> Self {
        Self { kind: Kind::Handle(handle.clone()), restore: None }
    }
}

impl From<&UniformListScrollHandle> for ScrollProbe {
    fn from(handle: &UniformListScrollHandle) -> Self {
        Self { kind: Kind::Handle(handle.0.borrow().base_handle.clone()), restore: None }
    }
}

impl From<&ListState> for ScrollProbe {
    fn from(state: &ListState) -> Self {
        Self { kind: Kind::List(state.clone()), restore: None }
    }
}

impl std::fmt::Debug for ScrollProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match &self.kind {
            Kind::Handle(_) => "ScrollProbe(handle)",
            Kind::List(_) => "ScrollProbe(list)",
            Kind::Custom(_) => "ScrollProbe(custom)",
        })
    }
}

// ── The latch store: one latch per window ───────────────────────────────────────────────────────────────

/// What one window keeps while a gesture is latched.
#[derive(Default)]
struct WindowLatch {
    latch: ScrollLatch<GlobalElementId>,
    travel: Travel,
    /// Which way the gesture of the event being dispatched goes.
    axis: Option<GestureAxis>,
    /// An event is being dispatched: the guards that hear it after the first one do not count it again.
    dispatching: bool,
    /// The owner of the gesture is drawn and under the pointer: it reported itself in the capture phase of the event being
    /// dispatched. An owner that did not cannot take the event, so it must not keep it from the others either.
    owner_heard: bool,
    /// Containers refused during the event being dispatched, to be put back if (and only if) the owner takes the
    /// event. Cleared when the next event starts. Undoing at once would lose the event whenever the owner does not
    /// take it after all.
    refused: Vec<Refused>,
}

struct Refused {
    probe: ScrollProbe,
    before: Point<Pixels>,
}

/// Latch state of every window that has one right now. Windows with nothing latched have no entry, so the
/// common case (nobody scrolling) costs a failed hash lookup per event.
#[derive(Default)]
struct Latches {
    /// The clock reading all latch times are measured from (set on first use).
    origin: Option<Instant>,
    windows: HashMap<WindowId, WindowLatch>,
}

impl Global for Latches {}

/// The executor clock as a duration since the first reading. The executor clock is the virtual one in tests,
/// so tests move it with `advance_clock`.
fn clock(cx: &mut App) -> Duration {
    let now = cx.background_executor().now();
    let origin = *cx.default_global::<Latches>().origin.get_or_insert(now);
    now.saturating_duration_since(origin)
}

fn gesture_phase(phase: TouchPhase) -> GesturePhase {
    match phase {
        TouchPhase::Started => GesturePhase::Started,
        TouchPhase::Moved => GesturePhase::Moved,
        TouchPhase::Ended => GesturePhase::Ended,
        TouchPhase::Cancelled => GesturePhase::Cancelled,
    }
}

/// An event in pixels (how many a line of a wheel is does not matter: only the ratio of the two axes is used).
fn pixels(event: &ScrollEvent) -> (f32, f32) {
    let delta = event.delta.pixel_delta(px(20.));
    (f32::from(delta.x), f32::from(delta.y))
}

/// The start of a scroll event (capture phase, which every guard sees before any bubble phase starts). The first guard to
/// hear the event counts it.
fn begin_event(cx: &mut App, window: WindowId, now: Duration, event: &ScrollEvent) {
    if !cx.default_global::<Latches>().windows.contains_key(&window) {
        // A window that closed left its entry behind: forget those when a new one comes.
        let open: Vec<WindowId> = cx.windows().iter().map(|w| w.window_id()).collect();
        cx.default_global::<Latches>().windows.retain(|id, _| open.contains(id));
    }
    let state = cx.default_global::<Latches>().windows.entry(window).or_default();
    if std::mem::replace(&mut state.dispatching, true) {
        return;
    }
    let phase = gesture_phase(event.touch_phase);
    state.refused.clear();
    state.owner_heard = false;
    state.latch.begin(now, phase);
    state.axis = state.travel.add(now, phase, pixels(event), event.delta.precise());
    state.latch.along(state.axis);
    // Runs when the dispatch is over, also if something stopped the event before any guard was asked.
    cx.defer(move |cx| {
        if let Some(state) = cx.default_global::<Latches>().windows.get_mut(&window) {
            state.dispatching = false;
        }
    });
}

/// A container that is drawn and under the pointer reports itself, in the capture phase, after [`begin_event`]: every guard
/// has done so before the first one is asked.
fn report_present(cx: &mut App, window: WindowId, now: Duration, key: &GlobalElementId) {
    if let Some(state) = cx.default_global::<Latches>().windows.get_mut(&window)
        && state.latch.is_owner(now, key)
    {
        state.owner_heard = true;
    }
}

/// Which way the gesture of the event being dispatched goes.
fn gesture_axis(cx: &mut App, window: WindowId) -> Option<GestureAxis> {
    cx.default_global::<Latches>().windows.get(&window).and_then(|state| state.axis)
}

/// Asks one guard (bubble phase, innermost first) what it does with the event. An owner that is not there any more (its row
/// was scrolled out of a list, it closed, something covers it) lets go first: the innermost container that moved takes over.
fn arbitrate(cx: &mut App, window: WindowId, now: Duration, key: &GlobalElementId, moved: bool, over: bool, pointer: Pointer) -> Verdict {
    let state = cx.default_global::<Latches>().windows.entry(window).or_default();
    if !state.owner_heard {
        state.latch.release();
    }
    state.latch.arbitrate(now, key, moved, over, pointer)
}

/// A container was refused (its own listener moved it, but the gesture is the owner's): remember it, and put it
/// back if the owner takes this event.
fn defer_refusal(cx: &mut App, window: WindowId, refused: Refused) {
    if let Some(state) = cx.default_global::<Latches>().windows.get_mut(&window) {
        state.refused.push(refused);
    }
}

/// An event was consumed: the containers refused during it are put back where they were.
fn undo_refusals(cx: &mut App, window: WindowId) {
    let refused = match cx.default_global::<Latches>().windows.get_mut(&window) {
        Some(state) => std::mem::take(&mut state.refused),
        None => return,
    };
    for Refused { probe, before } in refused {
        probe.restore(before, cx);
    }
}

// ── The guard core: what both ScrollGuard and ScrollArea do around their element ────────────────────────

/// The per-element half shared by [`ScrollGuard`] and `ScrollArea`.
pub(super) struct GuardCore {
    pub(super) probe: ScrollProbe,
    /// Explicit identity for an element that has no id of its own (`gpui::list`).
    pub(super) key: Option<ElementId>,
    /// Input along the other axis moves it too (`wheel_pans`: a strip of tabs).
    pub(super) any_axis: bool,
}

impl GuardCore {
    /// The identity of this container for the latch: the element's own global id, else the explicit key placed
    /// under the current element path. The key is only used to compute the id; it is not pushed for the element's
    /// descendants, so the element ids below the guard are the ones they would have without it.
    pub(super) fn identity(&self, id: Option<&GlobalElementId>, window: &mut Window) -> Option<GlobalElementId> {
        match (id, &self.key) {
            (Some(id), _) => Some(id.clone()),
            (None, Some(key)) => Some(window.with_global_id(key.clone(), |id, _| id.clone())),
            (None, None) => None,
        }
    }

    /// Paint: registers the one window listener of this guard. Must run **before** the guarded element paints, so
    /// the guard's listener is registered before the container's own scroll listener and before all of its
    /// descendants' listeners. Bubble-phase dispatch runs the listeners in reverse registration order, so the guard
    /// is the last to hear an event that every container inside it has already seen.
    ///
    /// `hitbox` answers "is the pointer over the container": the container's own hitbox where the guard can get at it,
    /// which is what GPUI's scroll listener asks too (see [`own_hitbox`]).
    pub(super) fn paint(&self, identity: Option<GlobalElementId>, hitbox: &Hitbox, window: &mut Window) {
        let probe = self.probe.clone();
        let any_axis = self.any_axis;
        let hitbox = hitbox.clone();
        let window_id = window.window_handle().window_id();
        // The position when the event started (capture phase), to compare with when it comes back (bubble).
        let mut before: Option<Point<Pixels>> = None;
        window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| match phase {
            DispatchPhase::Capture => {
                before = Some(probe.position(cx));
                let now = clock(cx);
                begin_event(cx, window_id, now, event);
                if let Some(key) = &identity
                    && hitbox.should_handle_scroll(window)
                {
                    report_present(cx, window_id, now, key);
                }
            }
            DispatchPhase::Bubble => {
                let Some(before) = before.take() else { return };
                let over = hitbox.should_handle_scroll(window);
                // GPUI moved the container for this event. What counts is its move along the way the gesture goes; the
                // rest is put back. A container that the pointer is not over was moved by something else, which knows
                // why.
                let after = probe.position(cx);
                let mine = match gesture_axis(cx, window_id) {
                    Some(axis) if over && !any_axis => {
                        let (x, y) = axis.part_of(xy(before), xy(after), pixels(event));
                        point(px(x), px(y))
                    }
                    _ => after,
                };
                if mine != after {
                    probe.restore(mine, cx);
                }
                let moved = mine != before;
                let now = clock(cx);
                let pointer: Pointer = (f32::from(event.position.x), f32::from(event.position.y));
                let verdict = match &identity {
                    Some(key) => arbitrate(cx, window_id, now, key, moved, over, pointer),
                    // Without an identity there is no latch to keep: arbitrate by movement alone.
                    None if moved && over => Verdict::Consume,
                    None => Verdict::Pass,
                };
                match verdict {
                    Verdict::Consume => {
                        undo_refusals(cx, window_id);
                        cx.stop_propagation();
                    }
                    // The container's own listener moved it, but the gesture is another container's (the page moved
                    // and this box slid under a pointer that did not). If the owner takes the event, this move is
                    // undone; if nobody does, it stands.
                    Verdict::Refuse => defer_refusal(cx, window_id, Refused { probe: probe.clone(), before }),
                    Verdict::Pass => {}
                }
            }
        });
    }
}

fn xy(position: Point<Pixels>) -> (f32, f32) {
    (f32::from(position.x), f32::from(position.y))
}

/// The hitbox an element scrolls with, if it keeps one in its prepaint state: a `div` and a `uniform_list` do. It is the
/// one GPUI's scroll listener asks whether the pointer is over the container, so the guard gets the same answer.
///
/// A hitbox of the guard's own, inserted before the element's, is the fallback for everything else (`gpui::list` keeps
/// its hitbox to itself). It is hidden by whatever hides the element, and by the element itself if that one occludes:
/// such a container would never own its gestures. `gpui::list` cannot occlude, so for it the fallback is exact.
fn own_hitbox<S: 'static>(prepaint: &S) -> Option<Hitbox> {
    (prepaint as &dyn Any).downcast_ref::<Option<Hitbox>>().cloned().flatten()
}

// ── ScrollGuard ─────────────────────────────────────────────────────────────────────────────────────────

/// A transparent wrapper that makes one scroll container arbitrate scroll events: the event that moves it does
/// not move anything further out, and an event it cannot move passes on to the container behind it. Wrap
/// **every** scroll container; the one that is not wrapped is not arbitrated. (One exception to "the event that
/// moves it": while another container owns the gesture and the pointer has not moved, this one is *refused*, and
/// its move is undone when the probe can undo it; see the [crate] docs.)
///
/// It adds no layout node and no id: the wrapped element lays out, hit-tests, focuses, announces itself to
/// assistive technology and paints exactly as it does alone. The only additions are one window listener and one
/// hitbox that blocks nothing (see [`ScrollProbe`] and the [crate] docs).
///
/// You rarely build one by hand: `Div::scroll_y(id)` and friends ([`super::ScrollExt`]) and
/// `.guard_scroll(..)` on lists ([`super::UniformListScrollExt`], [`super::ListScrollExt`]) do it. Use it
/// directly for a custom element that scrolls itself.
pub struct ScrollGuard<E> {
    pub(super) inner: E,
    pub(super) core: GuardCore,
}

impl<E: Element> ScrollGuard<E> {
    /// Guards `inner`, whose own element id identifies it. For an element without an id use [`Self::keyed`].
    ///
    /// # Panics
    ///
    /// In debug builds, when `inner` has no id (the latch could not tell it from another container).
    pub fn new(inner: E, probe: impl Into<ScrollProbe>) -> Self {
        debug_assert!(inner.id().is_some(), "ScrollGuard::new needs an element with an id; use ScrollGuard::keyed");
        Self { inner, core: GuardCore { probe: probe.into(), key: None, any_axis: false } }
    }

    /// Guards an element that has no id of its own (`gpui::list`), identified by `key`. The key must be unique
    /// among the elements at the same place in the tree, like any element id, and stable across frames.
    pub fn keyed(inner: E, probe: impl Into<ScrollProbe>, key: impl Into<ElementId>) -> Self {
        Self { inner, core: GuardCore { probe: probe.into(), key: Some(key.into()), any_axis: false } }
    }
}

impl<E: Element> Element for ScrollGuard<E> {
    type RequestLayoutState = (E::RequestLayoutState, Option<GlobalElementId>);
    type PrepaintState = (E::PrepaintState, Hitbox);

    fn id(&self) -> Option<ElementId> {
        self.inner.id()
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        self.inner.source_location()
    }

    fn a11y_role(&self) -> Option<gpui::accesskit::Role> {
        self.inner.a11y_role()
    }

    fn write_a11y_info(&self, node: &mut gpui::accesskit::Node) {
        self.inner.write_a11y_info(node);
    }

    fn a11y_synthetic_children(&mut self, prepaint: &mut Self::PrepaintState, builder: &mut A11ySubtreeBuilder) {
        self.inner.a11y_synthetic_children(&mut prepaint.0, builder);
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let identity = self.core.identity(id, window);
        debug_assert!(identity.is_some(), "a ScrollGuard around an element without an id needs a key (ScrollGuard::keyed)");
        let (layout_id, state) = self.inner.request_layout(id, inspector_id, window, cx);
        (layout_id, (state, identity))
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        // Inserted before the element's own hitboxes: behind them in the hit test, and hidden by what hides them.
        let behind = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let prepaint = self.inner.prepaint(id, inspector_id, bounds, &mut state.0, window, cx);
        let hitbox = own_hitbox(&prepaint).unwrap_or(behind);
        (prepaint, hitbox)
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.core.paint(state.1.clone(), &prepaint.1, window);
        self.inner.paint(id, inspector_id, bounds, &mut state.0, &mut prepaint.0, window, cx);
    }
}

// The guard stays transparent for the builder methods too, so `.guard_scroll(..)` can sit anywhere in a chain
// whose rest is plain GPUI styling.

impl<E: Element + Styled> Styled for ScrollGuard<E> {
    fn style(&mut self) -> &mut StyleRefinement {
        self.inner.style()
    }
}

impl<E: Element + InteractiveElement> InteractiveElement for ScrollGuard<E> {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.inner.interactivity()
    }
}

impl<E: Element + StatefulInteractiveElement> StatefulInteractiveElement for ScrollGuard<E> {}

impl<E: Element + ParentElement> ParentElement for ScrollGuard<E> {
    fn extend(&mut self, elements: impl IntoIterator<Item = gpui::AnyElement>) {
        self.inner.extend(elements);
    }
}
