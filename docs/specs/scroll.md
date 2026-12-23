# Scroll arbitration: one wheel event moves one scroll container

Status: **implemented in the leaf crate `mlc-ui-scroll`** (`crates/mlc-ui-scroll/src`), which the kit re-exports (§3.0),
tests in `crates/mlc-ui-scroll/tests/scroll.rs` plus the unit tests of `src/latch.rs`. This document describes what the
code does. Call sites are migrated separately (§7); until they are, every container that still uses GPUI's own overflow
is unarbitrated (§9). Where it says MUST, a test exists (§11).

The owner's report: *"when you have a scrollable inside another scrollable the harness completely breaks"*, and
*"these GPUI problems repeat across my projects, the AI makes the same mistakes over and over"*. So this is not a patch
for one screen: it is one primitive, one rule that is easy to follow and hard to break, a lint, and this document.

**The rule:** never write `overflow_y_scroll()`, `overflow_x_scroll()` or `overflow_scroll()`, and never put a bare
`uniform_list` or `list` on screen. Make scroll containers with `ScrollExt::scroll_y/scroll_x/scroll_xy` and guard the
two list kinds with `guard_scroll`.

## 1. What GPUI does (facts, from the vendored source)

All of this was read in `gpui/crates/gpui/src` and reproduced with `crates/mlc-ui-scroll/tests/scroll_baseline.rs`
(plain GPUI, two nested scrollers, one wheel event of -30 px over the inner one: **outer -30 px and inner -30 px**).

| # | Fact | Where |
|---|------|-------|
| 1 | Every element with `Overflow::Scroll` registers a window mouse listener in `paint`. In the bubble phase it applies the delta whenever `hitbox.should_handle_scroll(window)` (pointer inside, not occluded). It never calls `cx.stop_propagation()`. | `elements/interactivity.rs` `paint_scroll_listener` |
| 2 | `gpui::list` does the same. A comment there says children "can stop propagation to prevent the list from scrolling"; nothing in GPUI does. | `elements/list.rs` `paint` |
| 3 | Listeners run in registration (paint) order in the capture phase and in **reverse** order in the bubble phase, and dispatch stops at the first `stop_propagation`. A child is registered after its parent, so it hears the event first. | `window.rs` `dispatch_mouse_event` |
| 4 | Within one element the `on_scroll` handlers register before the built-in scroll listener, so they run after it. | `interactivity.rs` `paint`: `paint_mouse_listeners` then `paint_scroll_listener` |
| 5 | `overflow_x_scroll()` / `overflow_y_scroll()` do **not** set `restrict_scroll_to_axis` (the first brief said they did; they do not). Without it a vertical wheel over an X-only box pans the box, and a horizontal swipe over a Y-only box scrolls it. GPUI's own test `scroll_routes_input_to_enabled_axes` pins this. | `interactivity.rs` ~1560, tests ~5900 |
| 6 | Without a `ScrollHandle` the offset lives in private element state: nothing outside can read it, so "did it move" cannot be asked. A handle created in `render` is a new handle every frame and resets the scroller to the top whenever its view re-renders. | `interactivity.rs` `request_layout` |
| 7 | `scroll_to_item` & co. act only on axes whose style overflow is `Scroll`, and the handle's children are the scroller's direct children. | `ScrollHandle::scroll_to_active_item`, `Div::prepaint` |
| 8 | macOS: a trackpad gesture is `Started`, `Moved`..., `Ended`, then the momentum arrives as plain `Moved` events **after** `Ended`. A notched wheel is `Moved` all the time, with line deltas. `ScrollEvent::position` is the pointer. There is no timestamp. | `gpui_platform_macos/src/events.rs` |
| 9 | `ScrollHandle::offset()` is `Pixels` (`f32`) rounded from an `f64`. `ListState` exposes `logical_scroll_top()` (an item index and an offset in it, which changes representation at the end of a bottom-aligned list) and `scroll_px_offset_for_scrollbar()`, one pixel position that reads the same whether the list is pinned to the end or anchored there. | `interactivity.rs`, `list.rs` |

## 2. Requirements

| | |
|---|---|
| B1 Ownership | One event moves at most one container of the chain under the pointer: the innermost one that actually moves wins; containers further out neither move nor hear it. (Refinement, B3: a container that would only move because the page slid under a parked pointer does not win against the owner of the gesture.) |
| B2 Chaining | A container that cannot move for the event (content fits, wrong axis, at its limit) passes it outward. |
| B3 Latch | The container that consumed an event of a gesture keeps swallowing the rest of the gesture, even at its limit, so momentum does not leak, and keeps it against containers that merely slide under a pointer that did not move. Released after `LATCH_GAP` of silence, by `Started` (and `Cancelled`), when the pointer is not over the owner, and handed over when the pointer moved. Never by `Ended`. A latch never outlives `LATCH_GAP` of silence. |
| B4 Occlusion | An occluding hitbox still hides everything behind it from the wheel; a scroller in front wins. |
| B5 Neutrality | A guarded container has the same bounds, children, ids, selectors, a11y nodes, focus, tab order, `scroll_to_item` and scrollbars as the same container unguarded. |
| B6 Kinds | `div` scrollers (own or caller's `ScrollHandle`), `uniform_list`, `gpui::list`, and custom scrollers. |
| B7 Testability | The decision logic is a pure state machine with its own tests; the GPUI wiring is tested through real event dispatch with the virtual clock. |

## 3. Design

`gpui/` is a pinned submodule, so nothing is patched there. The fix is a transparent wrapper element.

### 3.0 Where it lives

`mlc-ui-scroll` depends on gpui and nothing else. It has to sit under both halves of the UI: the widgets, which use the
kit, and the dock (`mlc-ui-workspace`), which must not know the kit but owns the outermost scroller of all (the dock's
own viewport), the tab strips and the launcher lists.

| Crate | Imports it as |
|---|---|
| kit, nav, chat, system, kdl, app | `mlc_ui_kit::{ScrollExt, UniformListScrollExt, ListScrollExt, ScrollGuard, ScrollProbe, LATCH_GAP}`, everything else as `mlc_ui_kit::scroll::*` (the kit re-exports the crate) |
| workspace | `mlc_ui_scroll::*` |

It is one crate and not two copies on purpose: the latch store is an app global of this crate, so a chat list and the
dock behind it are arbitrated by the same latch.

### 3.1 The guard

`ScrollGuard<E>` wraps any element `E`. It lays out, prepaints and paints `E` and delegates every `Element` method
(`id`, `source_location`, the a11y methods, ...) exactly like GPUI's own `Stateful<E>`, so it adds **no layout node and
no id**. Its only additions:

* **prepaint:** nothing that shows. "Is the pointer over the container" (§3.3) is asked of the container's own hitbox, the
  one GPUI's scroll listener asks; a `div` and a `uniform_list` hand it over in their prepaint state. For an element that
  does not (`gpui::list`, custom elements) `ScrollGuard` has a `HitboxBehavior::Normal` hitbox of its own, inserted
  *before* the element's: it blocks nothing and is hidden by what hides the element.
* **paint:** one `window.on_mouse_event::<ScrollEvent>` listener, registered *before* the container paints. By fact 3 it
  therefore runs *after* the container's own listener and after every descendant's, and before every container
  further out.

The listener, per event:

1. **Capture:** snapshot the container's position through its `ScrollProbe`; tell the latch an event begins (a
   `Started` or `Cancelled` phase releases it).
2. **Bubble:** compare the position with the snapshot. `moved` means the container's own listener moved it for this
   event. Ask the latch (§3.3). On `Consume`, `cx.stop_propagation()`: every listener registered earlier, i.e. every
   container further out, is skipped. On `Pass` nothing happens and the next container out is asked. On `Refuse` the
   probe puts the container back where the snapshot says (if it can) and the event goes on to the owner.

"Did it move" is **measured**: nothing predicts what GPUI will do with a delta (concurrent scroll, clamping, list
anchors), so the rule is exact for all of them. Only the move along the way the gesture goes counts, the rest is put back
(§3.7).

### 3.2 Probes

`ScrollProbe` reads a position as one `Point<Pixels>`; equal readings mean "did not move".

| Scroller | Probe |
|---|---|
| `div` with a `ScrollHandle` | `handle.offset()` |
| `uniform_list` | the offset of the base handle of its `UniformListScrollHandle` |
| `gpui::list` | `ListState::scroll_px_offset_for_scrollbar()` |
| anything that scrolls itself (a text area) | `ScrollProbe::custom(|cx| point)` |

### 3.3 The latch (pure core: `src/latch.rs`)

One `ScrollLatch<GlobalElementId>` per window (an app global keyed by `WindowId`; a window with nothing latched has no
entry). Time is the executor clock (the virtual one in tests) as a `Duration` since the first reading.

`begin(now, phase)`: expire a stale owner; `Started` or `Cancelled` release it.
`arbitrate(now, key, moved, over, pointer)`, called per container, innermost first:

| `over` | `moved` | is owner | pointer parked | result |
|---|---|---|---|---|
| no | - | yes | - | owner released (the pointer left it), **Pass** |
| no | - | no | - | **Pass** (a container that "moved" without the pointer over it is not an owner either) |
| yes | - | yes | - | owner refreshed, **Consume** (the swallow at the limit that stops the leak) |
| yes | no | no | - | **Pass** (chaining) |
| yes | yes | no | yes, with a live owner | **Refuse** |
| yes | yes | no | no, or no live owner | owner := this one, **Consume** |

"Parked" means the pointer is within `POINTER_SLACK` (4 px, the jitter of a hand) of where it was at the owner's last
event. It is what tells "the user pointed at another box" (hand over) from "the page moved under a pointer that did
not" (refuse): flick a page with the pointer resting, and every box that slides under the pointer would otherwise
take the rest of the flick away from the page. Browsers pick the target once, at the start of the gesture;
`Refuse` is how a container that has no way to stay out of the event (its own listener runs first) gets the same
result. For a touch pan GPUI already reports the position where the pan started, so a touch gesture is parked by
construction.

A refused container has already moved (its own listener ran before the guard). The refusal is **provisional**: the
guard records the container, and when the owner then consumes the same event it puts the refused containers back
(`ScrollHandle`, `UniformListScrollHandle`, `ListState`, or `ScrollProbe::restoring(..)`) within the same dispatch, so
no frame ever shows the move. If nobody consumes the event the move stands.
A `ListState` is restored with `set_offset_from_scrollbar`, which writes the number the probe reads and takes hold of the
tail again if the list was at its end. A custom probe without a restore scrolls along with the page, as it would without
a guard (§9).

An owner that is not there does not hold the gesture. Every guard hears the capture phase before the first one is asked, and
the owner reports itself there if it is drawn and under the pointer. If it did not (it closed, a virtualized list dropped
its row, something covers it), the latch is released before the first verdict (`ScrollLatch::release`), and the innermost
container that moved consumes the event and owns the gesture. Otherwise every container that moved would be refused, nobody
would consume, and all their moves would stand.

An owner is alive while `now - last < LATCH_GAP`; every decision starts by dropping a dead one, so there is no timer
and no other way for a latch to survive. **Invariant: a latch never outlives `LATCH_GAP` of silence.** Only the
owner's own events renew it: a refusal does not.

`LATCH_GAP = 180 ms` (typical figures; the apps could not be run on a real trackpad in this environment, so this is the
constant to tune first if scrolling feels wrong):

* a gesture's events are far closer together (trackpad and momentum: one per display frame, 8-17 ms; a free-spinning
  wheel: 5-30 ms; macOS starts the momentum within tens of ms of the finger lifting). 180 ms is more than ten display
  frames, so one slow frame does not split a gesture;
* a deliberate wheel click, one notch at a time, arrives 150-400 ms apart. Those are separate gestures and chain to
  the parent at the limit; the latch must not hold the parent hostage between two clicks;
* browsers hold the target of a wheel gesture for much longer (several hundred milliseconds up to over a second, from
  memory, not measured here) and get complaints for the scroll trap. Short is safe.

A new trackpad gesture does not wait for the gap: `Started` releases at once. `Ended` never releases (momentum follows
it). `Cancelled` does (no momentum follows a cancel).

### 3.4 Identity

The latch must recognise the same container on every frame (listeners are rebuilt each frame). The identity is the
`GlobalElementId` of the container: its own for a `Stateful<Div>` or a `uniform_list`; for `gpui::list`, which has no
id, the caller's `key` placed under the current element path. The key is only used to *compute* the id (it is pushed and
popped inside the guard's `request_layout`); it is never on the id stack for the list's descendants, so their ids do
not change.

### 3.5 `ScrollArea`

The `div` case needs more than a wrapper: the guard must read the offset, and GPUI's offset is only readable through
a `ScrollHandle`. `Div::scroll_y(id)` (and `scroll_x`, `scroll_xy`, `scroll_axes`) returns a `ScrollArea` that

1. sets the overflow (and `restrict_scroll_to_axis` for one axis) **through `Styled::style()`**, so nothing outside the
   module names the lint-banned `overflow_*_scroll` methods;
2. owns a `ScrollHandle` created once and kept in element state under the element id (`with_element_state`), or uses
   the caller's through the inherent `track_scroll(&handle)` (which shadows the trait method). A handle recreated per
   frame is the classic bug (§1 fact 6); `the_areas_own_handle_survives_every_rerender` and
   `a_handle_made_in_render_resets_every_frame...` (the control) pin it;
3. forwards `Styled`, `ParentElement`, `InteractiveElement`, `StatefulInteractiveElement`, so the rest of a builder
   chain, `.when(..)`, `.when_some(..)` and `.on_scroll(..)` included, is unchanged;
4. is itself the guarded `Element`: it installs the handle and then lays out, prepaints and paints the `div` inside
   the same guard logic.

**Axes.** `scroll_y` and `scroll_x` take input along their axis only (a vertical wheel over a code block scrolls the page,
not the block), `scroll_xy` along both. `ScrollArea::wheel_pans()` lifts that for strips that a vertical wheel should pan
(tab strips, shelves, chip rows): arbitration is the same either way, when the strip cannot move the event passes on.
`scroll_axes(id, x, y)` scrolls on the axes that are true; with both false it is the plain container and takes no part (the
replacement for `.when(cond, |d| d.overflow_y_scroll())`: `scroll_axes(id, false, cond)`). The two lists are vertical
containers and follow the same rule, or a sideways swipe over the chat or the sidebar would never pan the dock behind them
(B2, "wrong axis"). How it is done: §3.7.

### 3.6 Alternatives considered

* **Track the pointer and pick the scroller by hierarchy** (the owner's idea). GPUI already hit-tests the hierarchy
  (`should_handle_scroll`); the missing piece is "stop after the first". Registration order *is* the hierarchy: the
  innermost listener runs first, so the guard needs no registry of scrollers and no coordinates.
* **`on_scroll` handlers that call `stop_propagation`.** They run after the built-in listener but have no capture
  phase to take a "before" reading; `gpui::list` has no `on_scroll` at all; a handler has no way to tell whether the
  delta moved anything.
* **Predicting whether the container will move** (replicating GPUI's delta math). Fragile: axis lock, concurrent
  scroll, clamping to hundredths, list anchors. Measuring is exact and short.
* **A `Stateful<Div>` extension (`.id("x")....scroll_y()`).** What the first brief asked for. Rejected for one reason:
  a `.track_scroll(&h)` applied to the `Stateful<Div>` *before* the extension is replaced by the area's own handle
  without any sign, and about half of the existing call sites have `track_scroll` before `overflow_*_scroll`. From a
  plain `Div` the trap cannot exist, and every site that has to change fails to compile.

### 3.7 Which way a gesture goes

A hand is not a ruler. A flick down often starts with a pixel to the side and has more of them in it. What one such event
says must not decide who gets the gesture, and at first it did, twice:

* the latch did not know axes: a dock that panned by that first pixel owned the gesture and refused the list the rest of the
  flick was meant for; a wide code block in a page swallowed the page's scroll the same way;
* `restrict_scroll_to_axis` (GPUI's own filter, `OngoingScroll`) lets the first event of a gesture choose the axis until one
  of 6 px or more disagrees: a slow scroll that started with a pixel to the side moved nothing, in a single list as well.

So a gesture has one axis, for all containers of the window: that of the way it travelled lately (`Travel`). Small events
decide together: the axis is that of their sum, each older one counting 3/4 of the next (about four count), from nothing
after `Started`, `Cancelled` or a silence of `LATCH_GAP`. An event of 6 px or more that goes 1.9 times further along one axis
than along the other decides alone (GPUI's own limits), and so does a notch of a wheel: a deliberate turn is followed at once.
Then

* a container **moves** along that axis only, and only for an event that points that way too. GPUI has applied the event by
  then (its listener runs first), so the guard puts back the part that does not count: a pixel sideways in a flick down, or
  the whole move of a container that goes up and down for a swipe to the side. (A custom probe without a restore keeps the
  pixel; it does not count either way.) `wheel_pans` containers take everything;
* a container **owns** the gesture for that axis: when the gesture turns, the owner lets go (`ScrollLatch::along`).

`restrict_scroll_to_axis` is not used.

## 4. API (`mlc_ui_scroll`, re-exported by `mlc_ui_kit`)

```rust
pub const LATCH_GAP: Duration;                              // 180 ms
pub trait ScrollExt { // impl for gpui::Div
    fn scroll_y(self, id: impl Into<ElementId>) -> ScrollArea;
    fn scroll_x(self, id: impl Into<ElementId>) -> ScrollArea;
    fn scroll_xy(self, id: impl Into<ElementId>) -> ScrollArea;
    fn scroll_axes(self, id: impl Into<ElementId>, x: bool, y: bool) -> ScrollArea;
}
impl ScrollArea { pub fn track_scroll(self, &ScrollHandle) -> Self; pub fn wheel_pans(self) -> Self; }
pub trait UniformListScrollExt { fn guard_scroll(self, &UniformListScrollHandle) -> ScrollGuard<UniformList>; }
pub trait ListScrollExt        { fn guard_scroll(self, &ListState, key: impl Into<ElementId>) -> ScrollGuard<List>; }
impl ScrollGuard<E: Element> { pub fn new(inner: E, probe: impl Into<ScrollProbe>) -> Self;   // inner has an id
                               pub fn keyed(inner: E, probe: impl Into<ScrollProbe>, key: impl Into<ElementId>) -> Self; }
impl ScrollProbe { pub fn custom(read: impl Fn(&App) -> Point<Pixels> + 'static) -> Self;
                   pub fn restoring(self, restore: impl Fn(Point<Pixels>, &mut App) + 'static) -> Self;
                   pub fn position(&self, cx: &App) -> Point<Pixels>; }   // From<&ScrollHandle | &UniformListScrollHandle | &ListState>
// rows that change under a reader (mlc_ui_kit::scroll):
pub enum AtStart { ShowNew, KeepRow }
impl Edits { pub fn between(old: &[R], new: &[R], key: impl Fn(&R) -> K) -> Self; pub fn is_empty(&self) -> bool;
             pub fn splices(&self) -> &[(Range<usize>, usize)]; pub fn kept(&self) -> impl Iterator<Item = (usize, usize)>;
             pub fn apply(&self, &ListState, AtStart); }
pub fn keep_top_row(&UniformListScrollHandle, rows: usize, place: impl FnOnce(usize) -> Option<usize>);
// the pure core, not at the kit's root but in mlc_ui_kit::scroll: ScrollLatch, GesturePhase, Verdict, Pointer, POINTER_SLACK
```

`ScrollGuard<UniformList>` forwards `with_decoration`, `with_sizing_behavior`, `with_horizontal_sizing_behavior`,
`with_width_from_item`, `y_flipped`; `ScrollGuard<List>` forwards `with_sizing_behavior`; both forward `Styled` (and
`InteractiveElement` where the list has it). Debug builds `debug_assert!` that a guarded element has an identity.

## 5. Recipes (before, after)

**A `div` scroller without a handle**

```text
before: div().id("settings-body").flex().flex_col().gap(px(8.)).overflow_y_scroll().child(..)
after:  div().flex().flex_col().gap(px(8.)).scroll_y("settings-body").child(..)
```

**With the caller's handle** (`.track_scroll` goes after the call; a `track_scroll` that was before it will not compile
on a `Div`)

```text
before: div().id("forum-cards").track_scroll(&self.page.scroll).flex_1().min_h_0().overflow_y_scroll().flex_col()
after:  div().flex_1().min_h_0().flex_col().scroll_y("forum-cards").track_scroll(&self.page.scroll)
```

**One axis**

```text
before: div().id("code").flex().overflow_x_scroll().child(..)              // code block, table: input must pass through
after:  div().flex().scroll_x("code").child(..)

before: div().id(("tabs", pane)).track_scroll(&strip).overflow_x_scroll()  // tab strip, shelf: a vertical wheel pans it
after:  div().scroll_x(("tabs", pane)).wheel_pans().track_scroll(&strip)
```

**Both axes**

```text
before: div().id("dock").size_full().track_scroll(&self.viewport).overflow_x_scroll().overflow_y_scroll()
after:  div().size_full().scroll_xy("dock").track_scroll(&self.viewport)
```

**Conditional scrolling**

```text
before: div().id(id).when(fill, |d| d.flex_1().overflow_y_scroll())
after:  div().when(fill, |d| d.flex_1()).scroll_axes(id, false, fill)
before: .when(!wrap, |d| d.flex().overflow_x_scroll()).when_some(max, |d, h| d.max_h(h).overflow_y_scroll())   (on a div with an id)
after:  .when(!wrap, |d| d.flex()).when_some(max, |d, h| d.max_h(h)).scroll_axes(id, !wrap, max.is_some())    (call it on the Div)
```

**`uniform_list`**: `guard_scroll` replaces `track_scroll` in place; the rest of the chain stays.

```text
before: uniform_list("rows", n, f).track_scroll(&self.scroll).with_decoration(ListScrollbar::new(id, &self.scroll)).size_full()
after:  uniform_list("rows", n, f).guard_scroll(&self.scroll).with_decoration(ListScrollbar::new(id, &self.scroll)).size_full()
```

**`gpui::list`** (the chat transcript and trajectory): add `guard_scroll` with a key, unique at that place in the tree.

```text
before: list(self.list.clone(), render).flex_1().w_full()
after:  list(self.list.clone(), render).guard_scroll(&self.list, "chat-transcript").flex_1().w_full()
```

**Rows that change while somebody reads** (`gpui::list`): never `reset`, and never `scroll_to_reveal_item` because data
arrived. A list keeps its place by the item under the reader's eyes, not by its offset.

```text
before: self.rows = rows; self.list.reset(self.rows.len()); self.list.scroll_to_reveal_item(selected)
after:  let edits = Edits::between(&self.rows, &rows, Row::key); self.rows = rows; edits.apply(&self.list, AtStart::ShowNew);
        // and `remeasure_items` for each of `edits.kept()` whose contents, and so maybe its height, are others
```

The key names the row, not its place: a heading, "load more" or a separator needs one too. A row that stands for "all that is
above" is keyed by what follows it, so that it is another row when a page came in. `AtStart` says what a list shows that is
at its very top: the new rows (`ShowNew`: history, agents), or what it showed (`KeepRow`: a page loaded above).
A reveal is the answer to something the person did (a selection, a key), once.

**The same in a `uniform_list`**: before the rows are replaced, `keep_top_row(&self.scroll, old.len(), |top| place of old
row top among the new ones)`. Rows without a key of their own, the lines of a file, need a line diff for that
(`explorer/code.rs`, `Changes`): one commit changes a file in several places.

**A scroller with its own `on_scroll`**: chain it after `scroll_y(..)` unchanged; the handler still runs, after the delta
was applied (fact 4). It does not hear events an inner container consumed (§9).

```text
after:  div().scroll_y("pane").on_scroll(cx.listener(Self::on_scroll)).track_scroll(&self.scroll)
```

**Something that scrolls itself from `on_scroll`** (the multi-line `TextArea`): wrap its element and give it a probe.

```text
after:  ScrollGuard::new(text_div_with_id, ScrollProbe::custom(move |_| point(px(0.), px(mirror.get())))
            .restoring(move |to, cx| entity.update(cx, |t, cx| { t.scroll.y = to.y; cx.notify(); })))
        // `mirror`: an Rc<Cell<f32>> the entity writes whenever it changes its scroll; do not read the entity in the probe.
        // `restoring` is optional: it lets the guard put the text back when the page slid under a parked pointer.
```

Its handler need not look at the axis: what the jitter of a sideways swipe did to it is put back (`restoring`) and does not
make it the owner (§3.7).

**An overlay panel or popover with its own scroller**: `.occlude()` keeps the page behind it from scrolling even when
the panel is at its end; the panel wins over the page either way.

```text
after:  div().absolute().top(px(40.)).left(px(8.)).w(px(240.)).max_h(px(320.)).occlude().scroll_y("menu").children(items)
```

Order rules: `Div`-only methods (`on_children_prepainted`, `image_cache`, `with_dynamic_prepaint_order`) go **before**
`scroll_*`; everything else (`Styled`, `ParentElement`, `InteractiveElement`, `.when(..)`) works on either side.

## 6. Writing a scroller that arbitration can see (checklist for people and agents)

1. Make it with `scroll_y/scroll_x/scroll_xy`, or guard the list. Never `overflow_*_scroll`, never a bare list.
2. Never create a `ScrollHandle` in `render`. Keep one in the view's struct, or let the area keep its own.
3. Give every scroller a stable, unique id (`("rows", ix)` for rows). A duplicate id shares one scroll position.
4. A scroll container needs a bounded size (`h(..)`, `max_h(..)`, `flex_1().min_h_0()`); a fixed-height flex column
   shrinks its children instead of overflowing, so give the children `flex_none()`.
5. After moving a handle by hand (`set_offset`, `scroll_to_item`) the next frame lays out the new position; tests must
   redraw before the next simulated event.
6. Strips of tabs or chips want `.wheel_pans()`; blocks of content in a vertical page do not.
7. Rows that can change while the list is open go through `Edits` or `keep_top_row` (§5), and a test scrolls to the middle,
   changes them and finds the same row at the same place.

## 7. Migration and enforcement

The kit is migrated: code blocks, markdown tables, the modal body, menus, the select list, item collections, the shelf and
the multi-line text input. The call sites of `overflow_*_scroll`, `uniform_list` and `list` in the dock and the other UI
crates are migrated with §5, crate by crate. Two guards keep it that way:

* **a source scan**, one test per crate, added as soon as the crate is clean. It needs the feature `test-support` as a
  dev-dependency (of `mlc-ui-kit`, or of `mlc-ui-scroll` for the dock):

  ```rust
  /// Every scroll container of this crate takes part in scroll arbitration (docs/specs/scroll.md).
  #[test]
  fn no_raw_scroll_containers() {
      mlc_ui_kit::scroll::lint::assert_no_raw_scrollers(env!("CARGO_MANIFEST_DIR"));
  }
  ```

  It reads `src/` and `examples/` and reports the three `overflow_*_scroll` methods, `Overflow::Scroll` set by hand, and
  every `uniform_list(..)` or `list(..)` without a `.guard_scroll(..)` in its **own** chain: a guarded list in a row does
  not speak for the list around it. Comments and string literals are skipped. For a crate that is not migrated yet the
  message is its to-do list (`lint::raw_scrollers(dir)` returns it). A site that has to stay raw says why at the end of
  its line: `// scroll-lint: allow(<reason>)`. The kit has no such site.
* **clippy**, verified on a probe crate against this GPUI: a root `clippy.toml`

  ```toml
  disallowed-methods = [
      { path = "gpui::StatefulInteractiveElement::overflow_scroll",   reason = "use ScrollExt::scroll_xy (docs/specs/scroll.md)" },
      { path = "gpui::StatefulInteractiveElement::overflow_x_scroll", reason = "use ScrollExt::scroll_x (docs/specs/scroll.md)" },
      { path = "gpui::StatefulInteractiveElement::overflow_y_scroll", reason = "use ScrollExt::scroll_y (docs/specs/scroll.md)" },
  ]
  ```

  flags every call (`use of a disallowed method ...`); make it an error with `[workspace.lints.clippy]
  disallowed_methods = "deny"` plus `[lints] workspace = true` in each crate, or `cargo clippy -- -D
  clippy::disallowed_methods` in CI. It says so while the code is written, but it cannot see a bare list. Not switched on:
  it would flag every call site that is not migrated yet. The scroll crate and its tests never call these methods (it sets
  the style through `Styled::style()`, and the controls in `tests/scroll.rs` and `tests/scroll_baseline.rs` that need plain
  GPUI scrolling do the same), so nothing in it needs an exemption.

## 8. Testing a scroller

The feature `test-support` has the harness: `mlc_ui_scroll::scene` with a `Scene` view built from a closure, `open`,
`redraw`, the events `wheel(x, y, dy)`, `swipe(x, y, dx)`, `event(.., TouchPhase)` and `notch(..)`, and `pause`, which moves
the virtual clock the latch reads. `mlc_ui_kit::test_scene` is the same with the kit's theme and key bindings installed,
and reads back where things were drawn (`scrolled`, `a11y_rect`). To test a screen: build it in a `Scene`,
`simulate_event(wheel(..))` over the inner container and assert the positions of both containers. The kit's own containers
are tested like that next to their code (`scroll_tests` in `code_block.rs`, `markdown_view.rs`, `modal.rs`, `form.rs`,
`items.rs`, `input.rs`, `shelf/shelf.rs`).

**Tests that send several scroll events share one gesture.** The virtual clock does not move by itself, so events
simulated back to back are events of one gesture: the container that took the first one keeps the next ones, and a
container that merely sits under the same position is refused (§3.3). When a test scrolls one container and then
another at the same position, separate them as a user does: `pause(cx)` (a gap of `LATCH_GAP`),
or send the second event with `TouchPhase::Started` (a new gesture), or move the pointer more than `POINTER_SLACK`.
Move a container by hand (`set_offset`) and redraw before the next event so the hit test sees the new layout.

## 9. Known limits

* **A container that is not wrapped is not arbitrated.** A wrapped *inner* one protects an unwrapped outer one (the
  outer one is not moved: `a_wrapped_inner_scroller_already_protects_an_unwrapped_outer_one`), but an unwrapped inner
  one inside a wrapped outer one still scrolls both (`an_unwrapped_inner_scroller_is_not_arbitrated...`). Migrate
  inside-out if it has to be gradual.
* A pointer that moves onto another scroller in the middle of a gesture hands the gesture over to it (the latch
  follows the pointer, §3.3). macOS delivers momentum events at the *current* pointer position, so the momentum of a
  flick follows a pointer that moved. A pointer that drifts by less than `POINTER_SLACK` between two events does not
  count as moved.
* A custom scroller without `restoring` that slides under a parked pointer cannot be put back: the page keeps the gesture
  (it is not stolen) and that container scrolls along with it, as without a guard. For the same reason it keeps the
  vertical jitter (a pixel or two) of a sideways swipe that pans what is behind it. `div` scrollers, `uniform_list`s and
  `gpui::list`s are restored.
* A custom element that occludes itself never owns a gesture, unless its prepaint state is an `Option<Hitbox>` like a
  `div`'s: put `.occlude()` on a wrapper around it.
* A wheel that never pauses for `LATCH_GAP` stays with the container that owns it, as in a browser.
* `on_scroll` handlers of containers further out do not hear an event that an inner container consumed. Use a
  capture-phase `window.on_mouse_event::<ScrollEvent>` to observe scrolling in a subtree. (GPUI's tooltip dismissal on
  scroll, `elements/interactivity/tooltip.rs`, listens in every phase and is unaffected.)
* Programmatic scrolling is not a scroll event and never touches the latch.
* Time is the executor clock at delivery (GPUI's `ScrollEvent` has no timestamp): a main thread that stalls longer than
  `LATCH_GAP` inside a gesture lets the latch lapse.
* Positions are compared as `f32` pixels; a move below the resolution at the current offset reads as "did not move"
  (the momentum tail is covered by the latch).
* The auto handle of an area lives while the element is drawn every frame: an area that is not rendered for a frame
  (a hidden tab) forgets its position, exactly as GPUI's built-in scroll offset does. Keep a handle in the view's
  struct (`track_scroll`) when the position must survive that.
* A scroller of a kind that is none of the above must be given a `ScrollProbe::custom`; the guard cannot see inside it.

## 10. Decisions and deviations

1. **`overflow_*_scroll` does not restrict to an axis in this GPUI** (the brief said it does). `scroll_x`/`scroll_y` set
   `restrict_scroll_to_axis` at first; now the guard sees to it (11).
2. **The extension is on `Div` and takes the id**, not on `Stateful<Div>` (§3.6, the silent `track_scroll` trap).
3. **Position probes:** `ListState::scroll_px_offset_for_scrollbar()` (not `logical_scroll_top()`): one pixel position
   that reads the same for a list pinned to the end and one anchored at the end, so a change of representation is
   never read as a move.
4. **`Cancelled` releases the latch** like `Started`: no momentum follows a cancelled gesture.
5. **A container only consumes when the pointer is over it** (`over`): a position that changed for another reason does
   not steal an event from a scroller the pointer is on.
6. **"Over" is asked of the container's own hitbox** where the guard can get at it. It first had a hitbox of its own
   behind the container's, which an `.occlude()`d container hides: such a panel never owned its gesture, and a box in it
   that slid under a parked pointer took the rest of the flick (`an_occluding_scroller_keeps_its_gesture_...`, red
   before the change).
7. **`LATCH_GAP` is 180 ms** (§3.3) and `Duration`-typed so tests move it with the virtual clock.
8. **The owner keeps the gesture against a parked pointer** (the `Refuse` verdict, §3.3). The brief's rule, "the
   innermost container that moves wins", lets a box that slides under the pointer during a flick steal the rest of
   the flick (found by `content_that_passes_under_a_parked_pointer_does_not_steal_the_gesture`, red before the
   change): the page would stall on every code block. Browsers avoid it by latching to the first target; GPUI gives
   no way to keep an inner container's listener out of the event, so the guard undoes its move instead, and only
   once the owner has taken the event (a first version undid it at once and lost events when the owner had left).
9. **A leaf crate of its own** (§3.0), moved out of the kit. The dock has the outermost scroller, so it needs the same
   guard and the same latch, and it may not depend on the kit. The alternatives were to put it into `mlc-ui-theme` (which
   is colors, fonts and icons) or to let the dock depend on the kit.
10. **Lists take vertical input only** (§3.5). Plain GPUI scrolls a `uniform_list` down for a swipe to the side and moves a
   `gpui::list` by the jitter of one. Unguarded that was a blemish: the container behind panned all the same. With a
   guard the list consumed the swipe and kept it (`a_sideways_swipe_over_...`, red before the change).
11. **A gesture has one axis, and it is not that of its first event** (§3.7; `tests/direction.rs`, red before the change).

## 11. Tests

Pure (`src/latch.rs`, 15): every row of the §3.3 table, the gap boundary (`GAP - 1 ms` alive, `GAP` dead), the
phases (`Started`/`Cancelled` release, `Ended`/`Moved` do not), a clock that steps back, refusal with a parked pointer
and its slack boundary, and two property tests over random event streams
(`no_latch_survives_a_silence_of_latch_gap`: 400 runs of 600 events with random pauses, jitter and jumps of the pointer
against a naive history model, asserting every verdict and that no latch outlives `LATCH_GAP`;
`a_latch_is_dead_after_the_gap_whatever_happened_before`).

The source scan (`src/lint.rs`, 6): what it reports and what it leaves alone, a guarded list in a row of an unguarded one,
comments and literals, the allow marker, and a run over this crate.

Through GPUI's input path (`tests/scroll.rs`, 61): nested vertical (inner moves, outer does not), the end of the inner
chains (down and up), content that fits, wheel notches, X-only with a vertical wheel and with horizontal input,
diagonal events, `wheel_pans`, both axes, inert `scroll_axes`, three levels, siblings, the latch (swallow at the
limit, renewal by a long tail, the gap boundary, `Started`, `Ended` plus momentum, `Cancelled`, pointer elsewhere, a
whole trackpad flick across re-renders), the parked pointer (a box sliding under a flick does not steal it: `div`,
`uniform_list`, custom probe with and without a restore, `ListState` as the documented limit; handover by a moved
pointer, by a pause and by a new gesture; an owner that left the tree does not swallow the events of the container
behind it), occlusion (popover over page, occluding panel at its end, a panel and a list that occlude and keep their
own flick, occluding overlay without a scroller, `block_mouse_except_scroll`, a deferred popover), handle persistence
and the per-frame-handle control, `scroll_to_item`, `on_scroll` handlers, the builder chain, ids per call site,
`uniform_list` and `gpui::list` as outer and inner (including a bottom-aligned, follow-tail transcript with its scroll
handler), sideways swipes over both (they pan what is behind, a vertical flick with jitter stays with the list, and a
list that scrolls both ways keeps its swipe), a custom probe, layout neutrality (bounds, children, a11y tree, focus and tab order, `scroll_to_item`), per-window
latches, and a randomized run that asserts after any sequence plus one gap of silence the outer container scrolls. The
guard with the kit's `ListScrollbar` is tested in the kit (`src/scrollbar.rs`).

Which way a gesture goes (`tests/direction.rs`, 6, with real pauses between the events): a slow and a fast scroll down that
start with a pixel to the side, over a single list, over a list in a dock that pans, over a code block in a page and in a
transcript; a sideways pan that starts downwards; a flick with tilted events never moves the dock; a turn in the middle.

Rows that change (`tests/keep.rs`, 4): the fewest splices, the row in view stays whatever comes and goes above and below
it, the next one holds the place when it goes itself, and a list at its top. Each list has its own test on the real view: the
chat (`chat/scroll_tests.rs`), the trajectory, the history and its branches (`diff/scroll_tests.rs`), the agents (`mlc-ui-nav/tests/scroll.rs`),
the file preview (`explorer/tests.rs`) and an open `Select` (`form.rs`).

Mutation check (each edit applied alone, the file restored byte for byte afterwards; failing tests, unit plus
integration). It was run while the module was still part of the kit; the move into this crate changed doc comments only.
To repeat it: `cargo test -p mlc-ui-scroll --no-fail-fast --lib --test scroll`.

| edit | failing tests |
|---|---|
| the guard neither consumes nor restores (no arbitration at all) | 32 |
| a probe that never sees a move | 32 |
| only `stop_propagation` removed | 28 |
| no capture-phase snapshot | 18 |
| the gap never expiring | 16 |
| no latch swallow | 12 |
| pointer never parked / always parked | 9 / 7 |
| refusal turned into a plain pass | 8 |
| `Started` not releasing | 6 |
| `Ended` releasing | 5 |
| a refusal that never puts the container back | 5 |
| pointer-left release removed | 3 |
| the guard hitbox ignored | 3 |
| a container that moved without the pointer over it consuming | 2 |
| the area's handle not persisted | 2 |
| one-axis restriction removed | 2 |
| a constant list probe | 2 |
| a refusal undone at once instead of when the owner takes the event | 1 (`an_owner_that_left_the_tree...`) |

Added with decisions 6 and 10, after the move:

| edit | failing tests |
|---|---|
| a list's guard asks its own hitbox instead of the list's | 1 (`an_occluding_uniform_list...`) |
| no axis restriction on a `uniform_list` | 1 (`a_sideways_swipe_over_a_uniform_list...`) |
| a `gpui::list` takes sideways input | 1 (`a_sideways_swipe_over_a_list_state...`) |
| a `gpui::list` takes only sideways input | 4 |
