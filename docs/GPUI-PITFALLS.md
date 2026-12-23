# GPUI pitfalls: nested scrolling and overlap on resize

One page to copy into any GPUI project (and into the instructions of its AI agents). Read from and tested on the GPUI 0.3
vendored in Malachite; check the facts again after a GPUI upgrade. Everything named here is built and in use in Malachite. Names marked (M) are Malachite's own helpers, with the
idea beside them so that another project can write its own.

## Why these two bugs keep coming back

**Nested scrolling.** Every `overflow_*_scroll()` element, `uniform_list` and `list` registers its own window listener and
applies the wheel delta whenever the pointer is over it. None of them stops the event. So a scroller in a scroller moves
**both**, by default, with correct-looking code.

**Overlap on resize.** GPUI does not clip and has no z-index: what a box cannot hold is painted outside it, and later
siblings paint over earlier ones. Four causes cover nearly all cases:

1. **Measure, then notify.** Size read after layout (`on_children_prepainted`, a `canvas` writing a cell) and applied with
   `defer` + `notify`: the first frame after every resize has the old layout at the new size.
2. **Items that refuse to shrink.** A flex item is at least as big as its content unless it says `min_w_0()` / `min_h_0()`.
   Truncating the child does not help; the item itself must opt out.
3. **No vertical budget.** Several `flex_none` sections above a `flex_1` list: in a short pane the list gets 0 px and the
   rest runs past the edge.
4. **Uneven rows.** `uniform_list` gives every row the height of the first one. A cell that wraps lands on the next row.

## Why AI agents repeat them

* The web habit is wrong here: a browser arbitrates nested scrolling and picks a scroll target; GPUI does neither. The
  code reads the same, so it looks right in review.
* It compiles, and it looks fine at the one size and with the short demo data it was tried with.
* Each file is correct alone. The bug is in the nesting, which is in another file, often another crate.
* The test platform draws the follow-up frames in the same call, so an ordinary test never sees the stale first frame.
* The usual patch (one more `stop_propagation`, one more measured flag) fixes one screen and leaves the pattern to copy.

So do not rely on advice: give the project **one** scroll primitive and **one** way to react to size, and make a test fail
when somebody goes around them.

## What to do instead

**Scrolling**

* Wrap every scroller in a guard: note its position in the capture phase, let GPUI scroll it, compare in the bubble phase,
  and call `cx.stop_propagation()` if it moved. Register the guard's listener *before* the container paints; the bubble
  phase runs in reverse order. (M: crate `mlc-ui-scroll`, depends on gpui only; `docs/specs/scroll.md`.)
* Keep the gesture with the container that took it until a short silence (180 ms), or momentum leaks to the parent at the end
  of the list. Take the axis from the recent travel, not from the first event: hands start a pixel sideways.
* Keep a `ScrollHandle` in the view's struct. One made in `render` jumps to the top on every redraw.
* `overflow_x_scroll()` does not ignore the vertical wheel: the wheel over a wide code block pans the block.
* Wide content in a sideways scroller must be a `flex_none().min_w_full()` child of a flex container. As a plain block it is
  as wide as the viewport and there is nothing to scroll to.
* New data must not move a reader. `ListState::reset`, a `splice` over the row at the top, and a "reveal the selected row"
  that runs on every refresh all do. Compare the rows by a key and replace only what changed; reveal only when the person
  asked. (M: `scroll::Edits`, `scroll::keep_top_row`; `docs/specs/scroll.md` §5.)
* `list` counts rows it has not drawn as 0 px, and a scroll skips rows of 0 px. Measured rows above a page that has just
  come in let one hard flick jump over all of it.
* A dim behind a popup is only paint. Put an `.occlude()` layer under the popup, or the wheel and clicks go through.

```rust
// wrong: both move                                  // right (M)
div().id("log").overflow_y_scroll()                  div().scroll_y("log")
uniform_list("rows", n, f).track_scroll(&h)          uniform_list("rows", n, f).guard_scroll(&h)
list(state.clone(), f)                               list(state.clone(), f).guard_scroll(&state, "transcript")
```

**Resizing**

* Choose the layout by size inside `gpui::container_query(|size, window, cx| ..)`: it gets the size of the frame being
  drawn. (M: `layout::responsive`.) Which columns or buttons fit is a pure function of the width.
* Shared `row()` and `column()` constructors that already say `min_w_0()` / `min_h_0()`; sections clip (`overflow_hidden()`).
* Give each pane a budget: the main content gets a floor (`min_h` and `flex_shrink_0`), the others may shrink
  (`flex_shrink(1.)`, a small `min_h`) and scroll; say what disappears first.
* List rows: one explicit height for all, one-line cells (`truncate()`).
* Place popups from the trigger's bounds in this frame, not from bounds saved in the last one.

## Checklist

- [ ] No raw `overflow_*_scroll`, no unguarded `uniform_list` / `list` (a source-scan test per crate).
- [ ] Every scroller has a stable unique id, a bounded size (`flex_1().min_h_0()`, `h`, `max_h`) and a handle that is not
      made in `render`.
- [ ] Wheel over the inner box moves only the inner box; after a pause at its end, the outer one moves.
- [ ] A sideways swipe over a vertical list pans what is behind it, and the list stays put.
- [ ] Scrolled to the middle, rows added and removed above: the same row is at the same place.
- [ ] Popups occlude what they dim.
- [ ] No size is measured and then applied through `notify`; a resize does not make the view notify itself.
- [ ] Every flex item with text or a list has `min_w_0()` / `min_h_0()`; every section clips or scrolls.
- [ ] The pane was tried at its minimum size, short **and** narrow, with long names, many items and large text.
- [ ] If there is a layout test: it checks the first frame after a resize too, and that parts are in order, disjoint and
      inside the pane. In scroll tests, events at one virtual instant are one gesture: advance the clock between two.
