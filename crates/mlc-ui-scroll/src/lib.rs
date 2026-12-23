//! # mlc-ui-scroll — scroll arbitration: one wheel event moves one scroll container
//!
//! GPUI scrolls **every** scroll container under the pointer for one wheel or trackpad event. A scroller inside a
//! scroller therefore moves both, and the page lurches under the user's hand. This crate is the fix, and the only
//! sanctioned way to make a scroll container in Malachite. Use it instead of `overflow_y_scroll()`,
//! `overflow_x_scroll()`, `overflow_scroll()`, and instead of a bare `uniform_list` / `list`:
//!
//! ```
//! use gpui::{ListAlignment, ListState, UniformListScrollHandle, div, list, prelude::*, px, uniform_list};
//! use mlc_ui_scroll::{ListScrollExt, ScrollExt, UniformListScrollExt};
//!
//! // A vertical scroller. The id moves from `.id(..)` into `scroll_y(..)`: the area keeps its scroll
//! // position in element state under it, so it survives re-renders.
//! let _page = div().flex().flex_col().scroll_y("settings-body").child(div().h(px(2000.)));
//!
//! // Horizontal, and both ways. A strip that a vertical wheel may pan says so:
//! let _code = div().scroll_x("code-block");
//! let _strip = div().scroll_x("tabs").wheel_pans();
//! let _canvas = div().scroll_xy("canvas");
//!
//! // A uniform list: `guard_scroll` takes the place of `track_scroll`.
//! let handle = UniformListScrollHandle::new();
//! let _rows = uniform_list("rows", 100, |range, _, _| range.map(|i| div().child(format!("{i}"))).collect::<Vec<_>>())
//!     .guard_scroll(&handle)
//!     .size_full();
//!
//! // `gpui::list` (the chat transcript) has no element id, so it is given a key.
//! let state = ListState::new(0, ListAlignment::Bottom, px(600.));
//! let _transcript = list(state.clone(), |_, _, _| div().into_any_element()).guard_scroll(&state, "transcript").size_full();
//! ```
//!
//! ## Where to import it from
//!
//! The crate depends on gpui only, so it sits under both halves of the UI. Widgets take it from the kit, which
//! re-exports all of it (`mlc_ui_kit::ScrollExt` and friends at the root, everything as `mlc_ui_kit::scroll`). The
//! dock (`mlc-ui-workspace`), which does not know the kit, takes it from here. It is one crate, so it is one latch per
//! window: a pane's list and the dock's own viewport behind it are arbitrated together.
//!
//! ## What GPUI does (read from the vendored source: `elements/interactivity.rs`, `window.rs`, `elements/list.rs`)
//!
//! * Every element with `Overflow::Scroll` registers one window mouse listener in its `paint`. In the *bubble* phase
//!   it applies the wheel delta whenever the pointer is inside it and not occluded
//!   (`Hitbox::should_handle_scroll`). It **never** calls `cx.stop_propagation()`. `gpui::list` does the same
//!   (a comment in its source says children are expected to stop propagation, but nothing in GPUI does).
//! * Listeners are registered in paint order, so a parent registers before its children. The capture phase runs
//!   them in registration order and the bubble phase in **reverse** registration order, innermost first, and it
//!   stops as soon as a listener calls `cx.stop_propagation()`.
//! * Inside one element the `on_scroll` handlers register *before* the built-in scroll listener, so they run
//!   *after* it has applied the delta.
//! * `overflow_x_scroll()` / `overflow_y_scroll()` do **not** restrict input to their axis: a vertical wheel over an
//!   X-only box pans it, a horizontal swipe over a Y-only box (and a `uniform_list`) scrolls it. `gpui::list` applies the
//!   vertical part of every event. `restrict_scroll_to_axis()` does restrict, but lets the FIRST event of a gesture choose
//!   the axis until one of 6 px or more disagrees: a slow scroll that starts with a pixel to the side moves nothing. So it
//!   is not used here. The guard decides from the way the gesture went lately ([`Travel`]) and puts back what GPUI moved
//!   across it; [`ScrollArea::wheel_pans`] opts out, for tab strips.
//! * `ScrollHandle::scroll_to_item(..)` only acts on axes whose style overflow is `Scroll`, and the handle's
//!   children are the scroller's direct children. A wrapper must neither change the overflow nor add or remove
//!   children.
//! * macOS reports a trackpad gesture as `Started`, `Moved`..., `Ended`, and then the momentum as plain `Moved`
//!   events *after* `Ended`. A notched wheel is `Moved` all the time. `ScrollEvent::position` is the pointer.
//!
//! ## How the guard works
//!
//! A [`ScrollGuard`] is a transparent element around a scroll container: no layout node, no id of its own,
//! everything delegated (the way GPUI's own `Stateful` wrapper delegates). In `paint` it registers **one** window
//! listener *before* the container paints, so the listener is registered before the container's own scroll
//! listener and before every descendant's. Reverse-order dispatch then means it hears an event last, after
//! everything inside it has handled it.
//!
//! * **Capture phase:** read the container's scroll position ([`ScrollProbe`]); a new gesture releases the latch.
//! * **Bubble phase:** read it again. If it changed, the container's own listener moved it for this very event:
//!   the guard *consumes* the event with `cx.stop_propagation()`, so every container further out (registered
//!   earlier) neither moves nor hears it. If it did not change (the content fits, the axis does not match, it is
//!   at its limit) the event passes on and the next container out gets its chance: chaining.
//!
//! "Did it move" is **measured, never predicted**, so the rule stays exact whatever GPUI does with axis filters,
//! concurrent scroll or clamping, and whatever kind of scroller it is: a `div` ([`ScrollArea`]), a `uniform_list`,
//! a `gpui::list`, or anything that scrolls itself ([`ScrollProbe::custom`]).
//!
//! ### Which way a gesture goes
//!
//! A hand is not a ruler. A flick down often starts with a pixel to the side and has more of them in it, and one such event
//! must not give the gesture to the dock behind a list, or to a wide code block in a page. So a gesture has an axis, that of
//! the way it travelled lately (small events decide together, a long one that points clearly one way decides alone), and a
//! container moves, and owns the gesture, along that axis only.
//!
//! ### Gesture latch
//!
//! A trackpad flick keeps delivering momentum events after the finger lifts, and the inner container reaches its
//! end in the middle of them: without more, the rest of the flick would leak into the parent. So the container
//! that consumed an event of a gesture keeps swallowing the events that follow, even at its limit, while the pointer
//! is over it (the browsers' "scroll latching"). The latch is released after [`LATCH_GAP`] without an event, when a
//! new gesture starts (`Started`) or is cancelled, and when an event arrives with the pointer elsewhere. It is
//! **never** released by `Ended`, because the momentum follows `Ended`.
//!
//! The other half of latching: a flick of a page carries the content under a pointer that does not move, and an
//! inner box that slides under it would take the rest of the flick away from the page. So a container that moves
//! while another one owns the gesture **and the pointer is where it was** (within [`POINTER_SLACK`]) is *refused*:
//! its own move is undone once the owner takes the event, when the probe can undo it (every handle can, a custom probe
//! if given [`ScrollProbe::restoring`]), the event goes on to the owner, and the page keeps scrolling. An owner that
//! left the tree, or that the pointer is not over, has let go before anyone is asked. Moving the pointer, pausing for [`LATCH_GAP`] or starting a new gesture hands the next event to whatever is under the
//! pointer.
//!
//! The decision logic is the pure state machine [`ScrollLatch`], tested without a window. A latch that outlived
//! [`LATCH_GAP`] of silence would be a scroll trap, the worst possible failure, so the machine checks the clock
//! before it trusts any state (there is no timer to forget), and a property test holds it to that.
//!
//! ## Occlusion
//!
//! The guard changes nothing about hit-testing. A hitbox that occludes (`.occlude()`,
//! `HitboxBehavior::BlockMouse`) still hides everything behind it from the wheel: an occluding overlay without a
//! scroller of its own still blocks the page behind it. A scroller in front (a popover list over a page) wins
//! because it paints later and so hears the event first. For the latch the guard needs to know whether the pointer is
//! over its container, and asks the container's own hitbox, the one GPUI's scroll listener asks: a container that
//! occludes owns its gestures like any other. (`gpui::list` and custom elements keep their hitbox to themselves. For
//! those the guard has a `Normal` hitbox of its own, inserted before the element's: it blocks nothing, and what hides
//! the element hides it.)
//!
//! ## Testing
//!
//! With the feature `test-support` (a dev-dependency's, never a normal build's) the crate has a `scene` module, a window
//! to scroll in and the events to scroll it with, and a `lint` module, the source scan every UI crate runs on itself.
//!
//! Drive a window with `simulate_event(ScrollEvent)` and move the virtual clock with `cx.executor().advance_clock(..)`.
//! Events simulated back to back are one gesture (the clock does not move by itself): the container that took the
//! first one keeps the rest, and a container under the same position is refused. To aim two events at different
//! containers from one position, separate them like a user does: advance the clock by [`LATCH_GAP`] (`scene::pause`),
//! send the second with `TouchPhase::Started`, or move the pointer more than [`POINTER_SLACK`].
//!
//! ## Known limits
//!
//! * **A container that is not wrapped is not arbitrated.** A wrapped inner container protects whatever is behind
//!   it (an unwrapped outer one is not moved), but an unwrapped inner one inside a wrapped outer one still scrolls
//!   both. Wrap every one; the way to forget is closed by a lint (see `docs/specs/scroll.md`).
//! * A pointer that moves onto another scroller in the middle of a gesture hands the gesture over to it.
//! * A custom scroller without [`ScrollProbe::restoring`] that slides under a parked pointer cannot be put back: the page
//!   keeps the gesture, and that container scrolls along with it, as it would without a guard. For the same reason it
//!   keeps the vertical jitter (a pixel or two) of a sideways swipe that pans what is behind it.
//! * A custom element that occludes itself never owns a gesture, unless its prepaint state is an `Option<Hitbox>` like a
//!   `div`'s. Put `.occlude()` on a wrapper around it.
//! * A wheel that never pauses for [`LATCH_GAP`] stays with the container that owns it, like a browser's.
//! * `on_scroll` handlers of containers further out do not hear an event an inner container consumed. To observe
//!   scrolling in a subtree, use a capture-phase `window.on_mouse_event`, which runs before any consumption. (GPUI's
//!   own tooltip dismissal listens in every phase, so it still sees every event.)
//! * Programmatic scrolling (`scroll_to_item`, `set_offset`) is not a scroll event and never touches the latch.
//! * Time is the executor clock at delivery, because GPUI's `ScrollEvent` carries no timestamp. A main thread that
//!   stalls for more than [`LATCH_GAP`] in the middle of a gesture lets the latch lapse.
//! * Positions are compared as GPUI's `Pixels` (`f32`). A move smaller than the `f32` resolution at the current
//!   offset reads as "did not move"; the momentum tail of a gesture is covered by the latch.

mod area;
mod bar;
mod guard;
mod keep;
mod latch;
#[cfg(any(test, feature = "test-support"))]
pub mod lint;
mod lists;
#[cfg(any(test, feature = "test-support"))]
pub mod scene;

pub use area::{ScrollArea, ScrollExt};
pub use bar::{RAIL, ThumbDrag, list_scrollbar};
pub use guard::{ScrollGuard, ScrollProbe};
pub use keep::{AtStart, Edits, keep_top_row};
pub use latch::{GestureAxis, GesturePhase, LATCH_GAP, POINTER_SLACK, Pointer, ScrollLatch, Travel, Verdict};
pub use lists::{ListScrollExt, UniformListScrollExt};
