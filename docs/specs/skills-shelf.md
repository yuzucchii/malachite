# The skills shelf: a per-agent shelf that looks like Malachite

Status: **built** as `crates/mlc-ui-kit/src/shelf/` (it replaced the wooden bookcase of the first design, which the owner
rejected) and rendered offscreen by the harness in `docs/specs/skills-shelf-proto/` (`cargo run --release`, PNGs in `png/`).
The skills feature itself is `docs/specs/skills.md` (panel: section 15.2). Everything marked PROVEN was rendered with
`HeadlessAppContext` (Metal, no screen capture) and looked at; UNVERIFIED was not.

The owner's brief: consistent with the app (green accent, a bit of line art, modern, rounded corners), skeuomorphic only
20 to 30 percent, the shelf idea readable but not "a wooden furniture render", and then, simpler: they are just books,
state is mostly the book's colour, no object per state.

## 1. The look

Pictures (1x, `docs/specs/skills-shelf-proto/png/`): `dark.png` (9 skills in every state), `light.png`, `hover.png`,
`card.png` and `card_light.png` (the pulled-out card), `popover.png` (install), `narrow.png`, `narrow_card.png`,
`compare_dark.png` and `compare_light.png` (the shelf pane beside an Agents-style pane, same dock chrome), `many.png` (40
skills, rows), `empty.png`.

* **The shelf is the 20 to 30 percent**: a slim raised **ledge** (gradient bar, hairline, light top edge, soft contact
  shadow below), a faint **inset back panel** (the case: `background` a touch darker, an inset shadow at the top), and
  **books** that stand on the ledge with a contact shadow and a spine look (one light edge, a horizontal gradient, two barely
  visible bands, the name running top to bottom). Everything else is the app's normal UI: pane header, chips, buttons, the
  card, the popover, tooltips.
* **A book** is a slim, tall rounded tile (32 to 38 px wide, 112 to 127 px tall, from the name's hash, so a row reads as
  books and not as a table), top corners `radius(7)`, bottom corners 2. It carries **one glyph** at the head (Phosphor line
  icon) and the title.
* **State is the colour. That is nearly all there is** (the owner's list, nothing added):

| Protocol (`SkillState` x `SkillRisk`) | Book | Cue besides colour |
|---|---|---|
| `Loaded` | green (`success` into `elevated`) | check glyph |
| `Installed`, `Scanned` | neutral, one of five faint tints from the theme (blue, purple, sky, pink, grey) | book glyph |
| any state, risk `Caution` | unchanged | an **amber ribbon** sticking out of the head (`warning`) |
| `Proposed` (agent is planning) | neutral | pencil glyph |
| `Held` (card says "Waiting for your OK") | neutral | **lock** glyph |
| `Denied` | muted grey | x glyph |
| `Blocked` or risk `Harmful` | red (`danger`), shelved at the very end | prohibit glyph |

  The glyph is the one colour-free carrier (colour-blind owners); the accessible label and the card spell state and risk in
  words. No tag, hasp, chain, seal, stamp, slip or plate exists. "Held" never appears in the UI: it reads **"Waiting for your
  OK"**; `Proposed` reads "Agent is planning"; `Scanned` reads "Not loaded".
* **Hover or keyboard focus** lifts the book 5 px (a spring-free exponential tween; the contact shadow lengthens), a tooltip
  with the full name and state follows (kit `Tooltip`); keyboard focus adds a 2 px accent ring. **Click, Enter or Space** opens the
  card; the book stays lifted 8 px behind it.
* **The card** is the app's card: `elevated`, `border_strong`, `radius_lg`, a soft shadow, a scrim of `background`. Header
  with a small swatch of the same book, name, a `Chip` with the state words and a kit `RiskBadge`; one plain sentence of what
  the state means; the description; "What the scan found" (check, warning or error glyph per finding); commands as code rows with
  kit `CopyButton`; source; kit `Button`s. Buttons per state, and only the ones that apply: `Held`: Deny, **Approve**;
  `Scanned` or `Denied` (not harmful): **Load...** with "Loading cannot be undone."; `Blocked`: **Override...** ("You type the
  name to confirm"); `Loaded`: none (it is permanent, copy the commands). Remove and Inspect are the Skills widget's, see section 5.
* **Install** is a "+" tile at the end of the last row (a hairline slot, the same footing as the books, accent on hover). It
  opens an ordinary popover card at the bottom: the kit-style segmented control (Git URL, owner/repo, Folder), the app's
  `TextInput` (`Shelf::install_field`), a hint line, a thin accent progress bar while it runs, Cancel and **Add skill**.
* **Rows** wrap (the "+" tile follows the last book); the shelf shows at least two ledges when the pane is tall enough, so a
  nearly empty shelf still reads as a shelf. **Under 380 px** it is one row that scrolls sideways. **Empty**: the "+" tile and
  "No skills on this shelf yet".
* **Motion**: lift on hover, a small damped spring when a new book arrives (slides in 60 px from the left), the popover
  rises 10 px while fading in. `ReduceEffects` is treated as reduced motion: values jump to their targets and no frame is
  requested. Nothing runs at rest.

## 2. Tokens used (nothing fixed, nothing new in `mlc-ui-theme`)

* Surfaces: `background` (case), `elevated` (card, popover, book bodies are mixed into it, ledge), `surface`, `sidebar` (via the
  dock). Hairlines: `border` (case), `border_strong` (ledge, card, "+" tile). Text: `text`, `text_muted`, `text_faint`.
* State: `success` (loaded), `danger` (blocked, harmful), `warning` (caution ribbon, "waiting" chip), `accent` (focus ring, "+"
  hover, progress, primary buttons), `accent_subtle`. Neutral tints: `Theme::channel_palette()` blue, purple, sky, pink and
  `text_faint`, mixed 17 percent (dark) or 20 percent (light) into `elevated`.
* Shape: `metrics.radius_lg` (case, card, popover), `metrics.radius` and `radius_sm` (segments, rows), `Theme::radius(px(7.))`
  for a book's top corners (so `CornerStyle::Square` squares them too). Text: `text_xs/sm/base/lg`, Geist, Geist Mono for
  commands and sources. Icons: Phosphor Regular (`mlc_ui_theme::icons`; book-open `e0e6` and note-pencil `e34c` are used by
  code point, the others exist as constants).
* Both appearances come from `cx.theme()` every frame (light and dark, zoom, high contrast, corner style); no wood, no paper.
  **Note for the owner**: the light theme's `accent` is blue (`0x4d6bfe`), the dark theme's is green. "Loaded" uses `success`, which
  is green in both, so a loaded book is green in both themes; focus rings and primary buttons follow `accent` like the rest of the
  app (blue in light).
* All colour maths is in `palette.rs` (`mix`, `tone_of`, `colors`): pure, unit-tested for title contrast (4.5:1 text, 3:1 glyph)
  on every tone in both themes, and for loaded, danger and neutral staying distinguishable.

## 3. What GPUI can and cannot do, and how the shelf works around it (all PROVEN)

| Want | GPUI | Used |
|---|---|---|
| Spine gradient, ledge gradient | `linear_gradient(angle, stop, stop)`: two stops, CSS angle (0 up, clockwise), no radial | `linear_gradient(90., linear_color_stop(lit, 0.), linear_color_stop(shade, 1.))` on the book div; a 180 degree one on the ledge. Multi-stop looks are a second 1 px quad (the highlight edge, the bands). |
| Depth | `div().shadow(vec![BoxShadow::new(x, y, c).blur_radius(..).spread_radius(..)])`, `.inset()` | book: tight contact shadow + ambient shadow that grows with the lift; ledge: 1 px edge + a negative-spread soft shadow underneath; case: inset shadow at the top. |
| Rotated title | no rotation on `Div` or text | SVG `<text transform="translate(x y) rotate(90)">` painted with `window.paint_svg(bounds, key, Some(bytes), TransformationMatrix::unit(), color, cx)` from a `canvas`. gpui resolves SVG text through its own text system, so the embedded Geist works. The SVG is a one-colour mask tinted at paint time (so one document per book serves both themes); the atlas key is built once per skill (`look.rs`). |
| The ribbon (a notched polygon) | `PathBuilder::fill()`, `add_polygon`, `window.paint_path(path, Background)` | five points, a gradient fill, painted from the same canvas, sticking out above the book. |
| Text shadow | missing | not needed (no emboss any more). |
| Quad rotation, tilt | missing | not used (no leaning books). |
| Opacity on paint | `with_element_opacity` is crate-private | `div().opacity(p)` on the popover (an element, not a canvas). |
| Hover without losing the book | the lifted element moves out from under the pointer | each book has a **static hit div** (book height + 14 px of head room) and the visual inside it moves. |
| Absolute child with no insets | placed at the static position | always `.absolute().top_0().left_0().size_full()` for canvases. |
| `use gpui::*` brings `gpui::test` | shadows `#[test]` in `mod tests { use super::*; }` ("recursion limit reached") | the shelf's tests import their names explicitly. |

Core of a book (`shelf/book.rs`):

```rust
div().absolute().w(px(w)).h(px(h))
    .rounded_tl(top).rounded_tr(top).rounded_bl(px(2.)).rounded_br(px(2.))
    .bg(grad90(k.lit, k.shade)).border_1().border_color(k.edge)
    .shadow(vec![BoxShadow::new(px(0.), px(1.), k.shadow).blur_radius(px(2.)),
                 BoxShadow::new(px(0.), px(3. + lift * 1.2), k.shadow.opacity(0.55)).blur_radius(px(6. + lift * 1.6))])
    .child(/* 1 px light edge, two bands, the glyph div */)
    .child(canvas(|_, _, _| (), move |b, _, win, cx| {
        win.paint_svg(full_book_bounds, title.key.clone(), Some(&title.data), TransformationMatrix::unit(), k.text, cx).ok();
        if let Some(c) = ribbon { /* PathBuilder::fill + add_polygon + paint_path with a 90 degree gradient */ }
    }).absolute().top_0().left_0().size_full())
```

The ledge (`shelf/shelf.rs::ledge`): a `div` with `rounded(radius(5))`, `border_strong`, a 180 degree gradient, shadows
`(0,1,black .45)` and `(0,7,black .40).blur(9).spread(-2)`, and a 1 px `white(.14)` child along the top (light theme:
`surface` to `border_strong`, a 20 percent shadow).

## 4. Component breakdown (`crates/mlc-ui-kit/src/shelf/`)

| File | Contains |
|---|---|
| `model.rs` | `SkillView`, `Finding`, `SkillState` (`ShelfState`), `Risk` (`ShelfRisk`), plain-word labels and `explain()`, button rules (`can_load`, `can_approve`, `can_deny`, `can_override`), `sorts_last` |
| `palette.rs` | `mix`, `Tone`, `tone_of`, `colors` (pure, tested) |
| `look.rs` | `BookLook` (size from the name's hash, the title SVG and its atlas key), `fit`, `hash_str` |
| `book.rs` | `book(BookView)`: one book, `glyph_of(skill)` |
| `shelf.rs` | `Shelf` entity: `layout()` (pure, cached per width), ledge rows in a `uniform_list` (narrow: one scrolling row), hover, keyboard, animation tick, accessibility nodes, the measuring canvas |
| `detail.rs` | `card_overlay`, `install_popover` (kit `Button`, `Chip`, `RiskBadge`, `CopyButton`, `IconButton`) |

The public API did not change (`Shelf::new(cx, views, dark)`, `set_skills`, `ShelfEvent::{Approve, Deny, Load, Override,
Install}`, `SkillView`, `Finding`, `ShelfState`, `ShelfRisk`, the public fields the panel uses); `Shelf::new`'s `dark`
argument is now ignored (the theme is read each frame). Deleted: the procedural textures (wood, leather, cloth, paper), the
rotating `Pen`, the cornice, plinth, plank, wax seal, chain, brass and paper drawing, about 1,700 lines.

**Mapping to the protocol** (`docs/specs/skills.md` 15.2; the mapping is `shelf_view_of` in `mlc-ui-app/src/app/skills.rs`, unchanged):
`SkillState` maps 1:1 to `ShelfState`, `SkillRisk` 1:1 to `ShelfRisk`, `SkillFinding.why` to `Finding.text`, the command list
to `/skill:command` strings. Section 15.2 wants **Remove** for every state but Loaded and **Inspect** for Blocked; the shelf
view does not draw them (the card has no such events). They stay in the panel's List, Grid and Cards views, which remain a
click away (`Shelf` is the panel's default look, not the only one); adding `ShelfEvent::Remove` and `Inspect` buttons to the
card is a small additive change when the panel owner wants it.

## 5. Behaviour and accessibility

* One tab stop (`SkillShelf` key context), roving focus: Left and Right, Home and End (the "+" tile is the last stop), Up and
  Down between rows keeping the column, Enter or Space opens the card or the popover, Escape closes the card, then the popover.
  PROVEN with dispatched keystrokes (`tests/shelf.rs`, and `cargo run --release -- keys`). While the popover's real input is up,
  its keys are the input's.
* Roles: shelf `List` "Skills shelf"; book `ListItem` labelled "name, state words, risk word" with position and set size; "+"
  `Button` "Add a skill"; card and popover `Dialog`; segments `RadioGroup` and `RadioButton`. Colour is never the only carrier
  (glyph, words in the label, tooltip, card). UNVERIFIED with VoiceOver.

## 6. Tests

* `shelf/palette.rs`, `look.rs`, `shelf.rs` unit tests (pure): tone choice (harm beats loaded, caution is a ribbon not a
  colour), title contrast on every tone in both themes, tones distinguishable, stable hash and size (pinned FNV value), title
  escaping and ellipsis, layout (no book leaves its row, the "+" tile last, narrow never wraps, 200 books make stable rows).
* `crates/mlc-ui-kit/tests/shelf.rs` (headless gpui): keyboard walk, escape order, red books last, event emission, button
  rules and the plain wording, popover and install event, reduced motion reaches its targets on the first frame, and a smoke
  render of every state x risk in both themes at 900, 420 and 320 px with card and popover open.
* `mlc-ui-app` Skills panel tests (5) still pass against the new shelf.
* The harness is the visual test: `cd docs/specs/skills-shelf-proto && CARGO_TARGET_DIR=/Users/yuzu/malachite.nosync/target cargo run --release`
  (scenes: `dark light hover card card_light popover narrow empty compare keys many bench`; PNGs in `out/`, the kept ones at
  1x in `png/`). The harness is its own cargo workspace with absolute paths into this checkout and is not part of the build.

## 7. Performance (release, Apple silicon, the swarm compiling, offscreen Metal)

Dock chrome included, 760 px wide: **200 skills, full re-layout and repaint plus capture: 4.1 ms per frame** (capture alone
3.3 ms, so the shelf costs under 1 ms); narrow mode with all 200 books in one scrolling row: 2.6 ms. Rows are virtualised by
`uniform_list`; a book is three elements (hit div with the visual inside, a glyph div, one canvas); the layout is cached per
width; no frame is requested at rest. UNVERIFIED on a real window (ProMotion pacing, the dock's cached views with the tween loop).

## 8. Honest gaps

* The harness's "Skills" header (chips, Add skill, view switch) and the Agents pane are **stand-ins built from the same kit
  components**; the real `SkillsPanel` was not instantiated offscreen (it needs the app store). Its own tests pass against the
  restyled shelf. The real app was not opened.
* Tooltips and the tween mid-flight were not captured offscreen (a pointer-driven tooltip needs a live window); the lift is shown
  at its end value.
* Spine titles are cut by a character-width estimate (about 0.5 em at 12 px), not measured; the longest names end in an ellipsis
  (the full name is in the tooltip, the card and the accessibility label). Measuring with `TextSystem::layout_line` once per skill
  would fix it.
* Narrow mode builds the elements of all books (no culling by scroll offset); measured fine at 200.
* No Remove, Inspect or "show finding excerpt" in the card (section 4); no drag-to-remove; a loaded skill changed on disk is
  mapped to a red finding by the panel but the book itself does not turn red (`tampered` is not a shelf field).
* The comments and a few names in `mlc-ui-app/src/app/skills.rs` still say "bookcase" and "skeuomorphic"; behaviour is unaffected.
* The light theme's ribbon is the theme's dark amber (`0x9a6700`), correct but browner than in dark.
* `Translucency` (see-through panes) is not specially handled: the case uses solid `background`.
