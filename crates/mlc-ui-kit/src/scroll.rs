//! # Scroll arbitration: one wheel event moves one scroll container
//!
//! GPUI scrolls **every** scroll container under the pointer for one wheel or trackpad event. A scroller inside a
//! scroller therefore moves both, and the page lurches under the user's hand. This module is the fix, and the only
//! sanctioned way to make a scroll container in Malachite: use it instead of `overflow_y_scroll()`,
//! `overflow_x_scroll()`, `overflow_scroll()` and a bare `uniform_list` / `list`.
//!
//! ```ignore
//! use mlc_ui_kit::{ScrollExt, UniformListScrollExt, ListScrollExt};
//!
//! div().flex_col().scroll_y("settings-body").child(..)                    // a vertical scroller
//! div().scroll_x("tabs").wheel_pans().track_scroll(&self.strip)           // a tab strip with a handle
//! uniform_list(..).with_decoration(..).guard_scroll(&self.scroll)         // a uniform list
//! list(self.rows.clone(), render).size_full().guard_scroll(&self.rows, "transcript")   // gpui::list
//! ```
//!
//! ## What GPUI does (read from the vendored source, `elements/interactivity.rs` and `window.rs`)
//!
//! * Every element with `Overflow::Scroll` registers a window mouse listener in its `paint`, and in the *bubble*
//!   phase applies the wheel delta whenever the pointer is inside it and not occluded
//!   (`Hitbox::should_handle_scroll`). It **never** calls `cx.stop_propagation()`. `gpui::list` does the same
//!   (its own comments say children are meant to stop propagation, but nothing in GPUI does).
//! * Listeners are registered in paint order, so a parent registers before its children. The capture phase runs
//!   them in registration order and the bubble phase in **reverse** registration order, innermost first, and
//!   stops as soon as one calls `cx.stop_propagation()`.
//! * Inside one element the `on_scroll` handlers register *before* the built-in scroll listener, so they run
//!   *after* it has applied the delta.
//! * `overflow_x_scroll()` / `overflow_y_scroll()` do **not** restrict input to their axis (only
//!   `restrict_scroll_to_axis()` does): a vertical wheel over an X-only box pans it, and a horizontal swipe over a
//!   Y-only box scrolls it. [`ScrollExt::scroll_x`] / [`scroll_y`](ScrollExt::scroll_y) restrict, and
//!   [`ScrollArea::wheel_pans`] opts back out for tab strips.
//! * `ScrollHandle::offset()` / `scroll_to_item(..)` only act on axes whose style overflow is `Scroll`, and the
//!   handle's children are the scroller's direct children, so a wrapper must neither change the overflow nor add
//!   or remove children.
//! * macOS reports a trackpad gesture as `Started` .. `Moved`* .. `Ended`, then the momentum as plain `Moved`
//!   events *after* `Ended`; a notched wheel is `Moved` all the time. The scroll event's `position` is the pointer.
//!
//! ## How the guard works
//!
//! A [`ScrollGuard`] is a transparent element around a scroll container (no layout node, no id, delegating
//! everything, like GPUI's own `Stateful`). In `paint` it registers **one** window listener *before* the
//! container paints, so its listener is registered before the container's own scroll listener and before every
//! descendant's. Reverse-order dispatch then means: it hears an event last, after everything inside it has
//! already handled it.
//!
//! * **Capture phase:** read the container's scroll position (a [`ScrollProbe`]); on a new gesture release the
//!   latch.
//! * **Bubble phase:** read it again. If it changed, the container's built-in listener moved it for this very
//!   event: it *consumes* the event with `cx.stop_propagation()`, so everything registered earlier (every
//!   container further out) neither moves nor hears it. If it did not change (content fits, wrong axis, already
//!   at the limit) the event passes on and the next container out gets its chance: chaining.
//!
//! "Did it move" is measured, never predicted, so the rule is exact whatever GPUI's delta arithmetic does with
//! axis filters, concurrent scroll or clamping.
//!
//! ### Gesture latch
//!
//! A trackpad flick keeps sending momentum events after the finger lifts, and the inner container reaches its end
//! in the middle of them: without more, the rest of the flick would leak into the parent. So the container that
//! consumed an event of a gesture keeps swallowing the events that follow, even at its limit, as long as the
//! pointer is over it (the browsers' "scroll latching"). The latch is released after [`LATCH_GAP`] without an
//! event, when a new gesture starts (`Started`), and when an event arrives with the pointer elsewhere; **never**
//! on `Ended`, because the momentum follows it. The decision logic is the pure state machine in [`ScrollLatch`];
//! a latch that outlives [`LATCH_GAP`] of silence would trap the scroll, so the machine checks the clock before it
//! trusts any state, and a property test holds it to that.
//!
//! ## Occlusion
//!
//! The guard changes nothing about hit-testing. A hitbox that occludes (`.occlude()`, `HitboxBehavior::BlockMouse`)
//! still hides everything behind it from scroll events, so an occluding overlay without a scroller of its own
//! still blocks the page behind it, and a scroller in front (a popover list over a page) wins because it is
//! painted later and so hears the event first. The guard owns a `Normal` hitbox over the container's bounds
//! (inserted before the container's own, so it is hidden by exactly what hides the container) only to answer
//! "is the pointer over me" for the latch.
//!
//! ## Known limits
//!
//! * **A container that is not wrapped is not arbitrated.** An unwrapped scroller inside a wrapped one still
//!   scrolls both, and an unwrapped one outside a wrapped one is not stopped. Wrap every one (there is a lint).
//! * A pointer that moves onto another scroller in the middle of a gesture hands the gesture over to it.
//! * `on_scroll` handlers of containers further out do not see an event an inner container consumed. Observe
//!   scrolling in a subtree with a capture-phase `window.on_mouse_event` (it runs before any consumption).
//! * The latch is the owner's: scrolling a container programmatically (`scroll_to_item`, `set_offset`) is not a
//!   scroll event and does not touch it.
//! * Time is the executor clock at delivery, not the platform's event timestamp (GPUI's `ScrollEvent` has none).
//!   A main thread that stalls for more than [`LATCH_GAP`] in the middle of a gesture lets the latch lapse.
//! * The position is compared as GPUI's `Pixels` (`f32`). A change smaller than the `f32` resolution at the
//!   current offset reads as "did not move"; momentum tails are covered by the latch.

#[path = "scroll/area.rs"]
mod area;
#[path = "scroll/guard.rs"]
mod guard;
#[path = "scroll/latch.rs"]
mod latch;
#[path = "scroll/lists.rs"]
mod lists;

pub use area::{ScrollArea, ScrollExt};
pub use guard::{ScrollGuard, ScrollProbe};
pub use latch::{GesturePhase, LATCH_GAP, ScrollLatch, Verdict};
pub use lists::{ListScrollExt, UniformListScrollExt};
