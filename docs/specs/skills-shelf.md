# The skills shelf: a fully skeuomorphic, per-agent bookcase

Status: design plus a working, rendered prototype (`docs/specs/skills-shelf-proto/`, about 2,500 lines, builds against the
repo's own `gpui` and `mlc-ui-theme`). Nothing of it is wired into the app yet. The skills feature itself is specified in
`docs/specs/skills.md` (the architect's document; it did not exist when this was written, so the states below are taken from
`crates/mlc-protocol/src/skills.rs` as committed on `feat/skills`). The owner's words: the per-agent skills shelf is a real
shelf, full skeuomorphism, no flat compromise.

Everything below marked PROVEN was rendered offscreen with `HeadlessAppContext` (Metal renderer, no screen capture) and looked at.
Everything marked UNVERIFIED was not.

## 1. The look

A dark-wood bookcase (light oak in the light theme) seen straight on, lit from the top left.

* **Case.** Cornice with a crown moulding, cove and dentil row; two side posts with a routed groove; tongue-and-groove back
  boards in shadow with wood grain; every shelf is a plank with a foreshortened top surface (dark at the back wall, bright at the
  front lip) and a bevelled front face (bright chamfer, dark under-line); plinth with a raised, inset panel. The shelf above
  shades the top of each bay, the posts shade its sides, the plank occludes its foot, and a theme-aware vignette closes each row.
* **Books.** Spines of varied height (98 to 120 px) and width (19 to 38 px), three bindings picked by the skill name's hash:
  *leather* (pebbled texture, raised hubs, gold label panel with a double-struck foil title, gold tooling), *cloth* (woven
  texture, cream paper label with ink title, gold rules) and *paperback* (matte, cream band with the title). Each spine is shaded as
  a cylinder (dark rim, highlight at a third, dark far side), has 1 px catch-lights, head and tail bands, and a debossed emblem
  (star, leaf, bolt, shield, gear, drop). The title runs top to bottom like a real spine (an SVG text mask rotated 90 degrees).
* **State and risk are objects, never badges** (`SkillState` x `SkillRisk` from the protocol):

| Protocol | What you see |
|---|---|
| `Installed` | a plain, new book. A newly arrived skill slides in from the left with a damped-spring settle (overshoot, then rest). |
| `Scanned`, `Harmless` | a plain spine. |
| risk `Caution` (any state) | an amber satin ribbon bookmark hangs out of the foot of the book and lies across the front of the plank. |
| `Proposed` (a plan is required) | a blank slip of paper sticks out of the pages at the head, with a folded corner. |
| `Held` (waiting for the owner) | a brass hasp across the spine with a padlock hanging from it, and a manila paper tag on a string with a handwritten note ("owner to decide"). |
| `Loaded` (final, pinned) | pushed in: 4.5 % shorter, no cast shadow, a dark recess behind it, and a brass plate fastened with a stud-pin and a specular dot; no emblem (the plate is the emblem). |
| `Denied` | dimmed and desaturated, leaning left on its neighbour, a red rubber stamp "DENIED" in a box across the spine. |
| `Blocked` or risk `Harmful` | shelved at the very end, leaning right on its bottom corner, bound with two crossed steel chains and a red wax seal with a drip. The footprint is wider so nothing is overlapped. |

* **Hover or focus** lifts the book 7 px, grows it 2 %, shows the pages' head, deepens and lengthens its cast shadow, and slides a
  brass name plate onto the plank front under it (the tooltip, physically). Keyboard focus adds the one non-physical cue, a 2 px
  ring in the theme accent (accessibility needs it).
* **Click or Enter** pulls the book out: the shelf dims and the book opens (section 1.1).
* **The install box** is a small card-catalog cabinet standing at the end of the last shelf: wood carcass, recessed drawer front,
  a brass plate with an engraved "+", and a brass card-holder with a paper card "ADD SKILL". It brightens on hover and nudges forward
  while the drawer is open.
* **Rows wrap** (the install box wraps too). **Empty shelves** carry a ruled paper note leaning on the back wall: "Nothing shelved
  yet. Add a skill down here".

### 1.1 The pulled-out book, the install drawer

* **Open book** (width at least 560): leather cover in the book's own colour with gold tooling, a stack of page edges, two cream
  pages with paper fibre and a curl toward the gutter, a red ribbon (the close control). Left page: title, state and risk as rubber
  stamps, description, source. Right page: derived commands as black embossed label-maker strips (monospace, gloss highlight),
  scan findings as handwritten notes (blue ink; caution = amber highlighter; harmful = red pen, double underline; harmless = a
  tick), then real-feeling buttons: **Approve** (green enamel), **Deny** (red enamel), **Load for good** (brass, with a handwritten
  "can't be undone"). Disabled buttons go dull grey with no depth. Pressing sinks the button 2 px and shrinks its shadow.
* **Index card** (narrow): the same content as one ruled card with a red margin line, in the same leather frame.
* **Install drawer**: a card-catalog drawer pulls up from the bottom: dark tray, three index-card dividers with tabs (Git URL,
  owner/repo, Folder; the chosen one stands taller), a paper card with a field, hint text and the brass "Shelve it" button, wooden
  drawer front with a brass label holder and two cup pulls. **Progress is a bookmark ribbon sliding along a ruled line** with
  tick marks and a brass fill.
* Text always sits on a clean paper tone (ink on cream, contrast above 12:1), in the dark theme and in the light theme. Only the
  frame is skeuomorphic. Fonts: Iowan Old Style for the spine and page text, Bradley Hand for notes, Geist Mono for commands, Geist
  for stamps and buttons. All but Geist are macOS system fonts; PROVEN to fall back to Geist cleanly when absent (see 3.4).

Screenshots (1x, offscreen, committed as `docs/specs/skills-shelf-proto/png/`): `shelf-dark-2-rows.png` (10 skills, all
states), `shelf-light.png`, `detail-open-book.png`, `detail-index-card.png`, `install-drawer.png`, `narrow.png`.

## 2. Contract with the protocol

The kit never sees protocol types. The Skills widget maps a `mlc_protocol::SkillEntry` (plus its `SkillScan` for the notes) to
the kit's `ShelfSkill`:

```rust
// crates/mlc-ui-kit/src/shelf/model.rs (pure data, no gpui)
pub enum ShelfState { Installed, Scanned, Proposed, Held, Loaded, Denied, Blocked }   // 1:1 with SkillState
pub enum ShelfRisk  { Harmless, Caution, Harmful }                                       // 1:1 with SkillRisk
pub struct ShelfNote { pub risk: ShelfRisk, pub text: SharedString }   // SkillFinding.why (never the raw excerpt)
pub struct ShelfSkill {
    pub id: SharedString,            // SkillEntry.name (unique per agent)
    pub name: SharedString,
    pub description: SharedString,
    pub state: ShelfState, pub risk: ShelfRisk,
    pub source: SharedString,        // SkillOrigin, as text
    pub commands: Vec<SharedString>, // "/{skill}:{command}" or the bare command name
    pub notes: Vec<ShelfNote>,
    pub decision: bool,              // SkillEntry.decision.is_some(): Held with an open card
    pub tampered: bool,              // loaded but the files no longer match the pin (stand it crooked, red tag)
}
pub enum ShelfEvent {                 // emitted with cx.emit, the widget turns them into requests
    Approve(SharedString), Deny(SharedString),   // resolve the Held decision card
    Load(SharedString),               // owner asks the agent to load: Scanned/Denied -> Proposed, plan required
    Override(SharedString),           // Blocked: the widget opens the typed-name confirmation, never acts directly
    Install { kind: usize, source: SharedString }, // kind 0 git URL, 1 owner/repo, 2 folder
    Remove(SharedString),             // not in the prototype: a book that is not Loaded can be taken off (drag it out, or a key)
}
```

Button rules (implemented in `model.rs`, tested by the screenshots): Approve and Deny only in `Held`; Load only in `Scanned`
or `Denied` and never for `Harmful` (the owner asks the agent to plan; the shelf never loads anything itself); a `Blocked` book
shows "Override..." instead of Load. `Loaded` books have no actions at all, matching "no turning back". The shelf is a view:
state moves only through the protocol's `can_move_to`, the daemon refuses the rest.

**Alignment with `docs/specs/skills.md` section 15.2** (written after the prototype): the architect makes the shelf an optional theme
layer over the same Skills panel rows, which must keep the panel's actions per state: Scanned **Load...**, Blocked **Inspect** and
**Override...** (typed-name modal), Held **Open card**, Loaded the copy-able `/skill:command` list, anything not loaded **Remove**.
Follow that where it differs from the prototype's buttons: in `Held` the card's Approve/Deny should resolve the same decision the
decision card resolves (or simply be an "Open card" button that focuses it; the decision card stays the single authority), the card
for `Loaded` lists the commands with a copy button instead of action buttons, `Blocked` gets Inspect next to Override, and `Remove`
is offered for every state except `Loaded`. The shelf is another *view* of the list (`ItemView::Shelf`, next to List, Grid, Cards):
the widget keeps one data path, the same keyboard behaviour and the same `ItemCollection` filter/search, and falls back to List
when the pane is smaller than the narrow shelf can use (under about 240 px wide).

Ordering: the shelf shows `Blocked` and `Harmful` last (stable otherwise), so chained books lean on the install box or the post.
The protocol's cap is 50 skills per agent (`MAX_SKILLS_PER_AGENT`); the shelf is built and measured for 200 and degrades only by
scrolling.

## 3. What GPUI can really do (all PROVEN unless noted)

| Technique | API | Verdict |
|---|---|---|
| Linear gradients | `linear_gradient(angle, linear_color_stop(c,0.), linear_color_stop(c,1.))`, `Paint`/`grad()` wrapper in `pen.rs` | Two stops only, CSS angle (0 = up, clockwise). Multi-stop looks are stacked quads (the cylinder shading is 4 quads). No radial gradient: use blurred shadows or box-shadow spread. |
| Multiple box shadows, blur, spread | `div().shadow(vec![BoxShadow::new(x,y,c).blur_radius(..).spread_radius(..)])`; in custom painting `Window::paint_drop_shadows`, `paint_inset_shadows` | Works, including **inset**. Inset shadows are the carved/recessed look (labels, drawer front, plinth panel). Shadows can be stacked (button: hard under-edge + soft ambient + inset highlight). |
| Borders and rounded corners | `PaintQuad` / `quad(..)`, `div().border_*()` | Works (solid, per corner radii). |
| Arbitrary shapes | `PathBuilder::fill()/stroke(w)`, `add_polygon`, `move_to/line_to/curve_to`, `window.paint_path(path, Background)` | Works with gradient backgrounds. Used for the ribbon, tag, slip, chain links, wax blob, tilted books. Each path tessellates per paint (see 5). |
| Rotated text | `window.paint_svg(bounds, key, Some(&bytes), TransformationMatrix, color, cx)` with SVG `<text transform="rotate(90)">` | Works. gpui resolves SVG text through its own text system, so **system fonts work** (Iowan Old Style, Bradley Hand). An SVG is a one-colour alpha mask, tinted by `color`: draw it twice (dark, offset 0.5 px; then foil colour) for the deboss/foil effect (no text-shadow exists). The mask is cached in the atlas by `(path key, pixel size)`. |
| Rotation of anything else | none on `Div`/quad | Not available. A tilted object is a `Pen` with an angle: quads become polygons, gradients get their angle rotated, SVG gets a rotation `TransformationMatrix` about the pen origin. Costs: no rounded corners and no texture overlay on tilted objects (fine: only chained/denied books and tags tilt). |
| Textures | `RenderImage::from_frames([ImageFrame::from_bgra(w,h,premultiplied_bgra,..)])`, `window.paint_image(bounds, image_bounds, corners, Arc<RenderImage>, 0, false)` | Works. Premultiplied BGRA. **`paint_image` does not tile**: it draws `bounds ∩ image_bounds`, so `Pen::texture` loops tiles itself (1 to 6 calls per surface). Textures are black/white overlays whose alpha is the pattern, so one grain works over any wood tone, in both themes. |
| Procedural textures | `texture.rs` | wood grain (fbm streaks + growth rings + pores), paper fibre, woven cloth, pebbled leather (Worley). 5 textures, 128 to 512 px, **7 to 26 ms total in release**, built once in a `OnceLock` (see 5 for the debug-build caveat). |
| Hit-testing, hover, click, focus | `div().id().on_hover().on_click().cursor_pointer().track_focus()` | Works. The art is a `canvas`; transparent absolutely positioned divs over each book carry hover, click and accessibility. |
| Accessibility | `.role(Role::List/ListItem/Button/Dialog/Tab)`, `.aria_label`, `.aria_position_in_set`, `.aria_size_of_set` | Compiles and runs; UNVERIFIED with VoiceOver. |
| Keyboard | `key_context`, `track_focus`, `on_key_down`, `window.dispatch_keystroke` for tests | Works (section 6). |
| Virtualisation | `uniform_list` of rows, `UniformListScrollHandle::scroll_to_item` | Works; each row is one `canvas` plus its hit divs. Narrow mode is a single row in `overflow_x_scroll`. |
| Animation | own tween in `tick()` plus `window.request_animation_frame()` only while something moves | Works. `Animation::with_animation` was not used: the values drive custom painting, not style properties. |
| Offscreen verification | `HeadlessAppContext::with_platform(current_text_system(), assets, current_headless_renderer)`, `capture_screenshot` | Works; the whole prototype was verified this way. |

### 3.1 Wood grain (the hard part)

A grayscale-in-alpha overlay, generated once, painted over a gradient wood tone. Core of `texture.rs`:

```rust
fn wood(x: u32, y: u32, w: u32, h: u32, _vertical: bool) -> f32 {              // x runs along the grain
    let streak = fbm(x as f32 / w as f32 * 4.0, y as f32 / h as f32 * 40.0, 4, 40, 7);   // long streaks, wraps = tileable
    let warp   = fbm(x as f32 / w as f32 * 3.0, y as f32 / h as f32 * 3.0, 3, 3, 21);
    let ring   = (y as f32 / h as f32 * 22.0 * TAU + warp * 9.0).sin() * 0.5 + 0.5;       // wavy growth rings
    let mut v  = (streak - 0.5) * 1.1 + (ring - 0.5) * 0.35;
    if hash((x / 3) as i32, y as i32, 99) > 0.985 { v -= 0.35 }                           // pores
    v * 0.62                                                                              // <0 dark streak, >0 light streak
}
fn make(w: u32, h: u32, f: impl Fn(u32,u32,u32,u32) -> f32) -> Arc<RenderImage> {
    // v<0: black with alpha -v; v>0: white with alpha v; stored PREMULTIPLIED BGRA
    ...  ImageFrame::from_bgra(w, h, px, Duration::ZERO) ...  Arc::new(RenderImage::from_frames([frame]))
}
```

Used as `p.rect(.., grad(180., lit(plank, 0.075), lit(plank, -0.09)), 0.)` then `p.texture(.., &tex.grain_h, 512., 128., phase, 0.)`.
The tile `phase` differs per row, board and post, so no two surfaces repeat the same grain.

### 3.2 Bevel and inset (the plank, the drawer front)

```rust
// Bevelled front face of a shelf: gradient, grain, a bright chamfer, a dark rebate, a dark bottom line.
p.rect(inner_x, 0.0, inner_w, PLANK_FACE, grad(180.0, lit(t.plank, 0.075), lit(t.plank, -0.09)), 0.0);
p.texture(inner_x, 0.0, inner_w, PLANK_FACE, &tex.grain_h, 512.0, 128.0, (row_phase, 60.0), 0.0);
p.rect(inner_x, PLANK_FACE - 1.6, inner_w, 1.6, white(0.34), 0.0);   // chamfer catches the light
p.rect(inner_x, PLANK_FACE - 2.6, inner_w, 1.0, black(0.20), 0.0);
p.rect(inner_x, 0.0, inner_w, 1.2, black(0.55), 0.0);
// Recessed panel (plinth, drawer front, label slot): fill, then an INSET shadow offset down-right.
p.rect(x, y, w, h, tone, 1.0);
p.inset_shadow(x, y, w, h, 1.0, 0.8, -1.2, 2.6, 0.0, black(0.55));     // Pen::inset_shadow -> Window::paint_inset_shadows
p.rect_border(x, y, w, h, TRANSPARENT, 1.0, 0.8, white(0.12));         // thin lit rim
```

### 3.3 Spine text, emblems, foil

```rust
// look.rs: one SVG per skill, built once. rotate(90) = reads top to bottom, tops of letters to the right.
format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="{ww}" height="{hh}" viewBox="0 0 {ww} {hh}">
  <text transform="translate({tx:.2} {ty:.2}) rotate(90)" text-anchor="middle" font-family="{font}"
        font-size="{fs}" font-weight="{weight}" fill="black" {extra}>{escaped}</text></svg>"#)
// pen.rs: painted from borrowed bytes, no copy, no allocation (the atlas key is a SharedString built once per skill)
self.win.paint_svg(bounds, key.clone(), Some(data), matrix, color, self.cx)
// book.rs: foil = a dark copy 0.5 px down-right, then the gold copy on top
p.svg(0., yc - len/2. - 0.5, w, len, &look.title.key, &look.title.data, black(0.55));
p.svg(0., yc - len/2.,       w, len, &look.title.key, &look.title.data, gold);
```

The font size is the largest that fits the whole name on the label (`min(w*0.36, label_len / (chars*0.52))`, never below 7.4 px);
beyond that the name is cut with an ellipsis. The estimate (0.52 em per character) is a heuristic; the port should measure with
`TextSystem::layout_line` once per skill (the result is cached in `BookLook`).

### 3.4 Fonts

SVG `font-family="Iowan Old Style, Palatino, Georgia, Geist"` works as a list. With the first two families deliberately missing
the text fell back to Geist and stayed legible. `div().font_family("X")` with a missing X falls back to the sans UI font.

### 3.5 Pull-out and slide-in animation

`Shelf::tick` runs at the start of `render` and keeps one `f32` per book in `Anim` (an `Rc<RefCell<..>>` shared with the row
painters, so the painters read it without any allocation):

```rust
let target = if selected == Some(i) { 1.6 } else if hovered == Some(i) || focused_here { 1.0 } else { 0.0 };
if reduced { pull[i] = target } else { pull[i] += (target - pull[i]) * (1.0 - (-dt * 16.0).exp()); moving = true } // exp-smoothing, dt clamped to 50 ms
// arrival: damped spring, overshoots then settles; painted as x offset (1 - enter) * -70 px
enter[i] = 1.0 - (-7.0 * t).exp() * (11.0 * t).cos();     // t = elapsed / 0.85 s
if moving { window.request_animation_frame() }             // nothing runs when the shelf is at rest
```

Pull 1.0 = lifted 7 px and scaled 1.022, 1.6 (selected) = 11 px and 1.035. Reduced motion: the repo has no dedicated setting, only
`mlc_ui_theme::ReduceEffects` (Reduce Effects); the shelf treats it as reduced motion (values jump to their targets, no frame
requests). **Hover tilt was not built**: a tilt needs the polygon path (no rotation of quads), which loses the texture; lift,
scale and the page head carry the "pulled forward" feeling instead.

### 3.6 The pieces (all in `book.rs`, each a few lines of quads and paths)

* **Brass plate and stud-pin**: `grad(155, BRASS_HI, BRASS_LO)` rounded rect, a half-height white gradient for the sheen, a dark border,
  an inner 0.6 px white line, a drop shadow; the pin is a dark ring circle, a gradient circle and a 0.9 px white specular dot.
* **Padlock**: hasp strap, shackle as a `PathBuilder::stroke` polyline of a half circle drawn twice (dark 2.4 px, steel 1.5 px), brass
  body with sheen, keyhole circle plus slot. **Tag**: a second `Pen::pivoted` at the string's end with the book's angle minus 0.2 rad,
  manila gradient polygon with a punched hole, handwriting as an SVG mask.
* **Ribbon**: a wavy polygon (5 steps of `sin`), fork-notched tail, amber `grad(90..)`, a 0.9 px white and dark edge line, a duplicated
  offset black polygon as its shadow.
* **Chain**: links every 5.6 px along a line with a slight sag; alternating face-on links (rounded rectangle stroked dark 2.6 px then
  steel 1.4 px) and edge-on links (small gradient bar).
* **Wax seal**: 12-point `smooth_poly` blob (quadratic midpoints) with per-skill jitter, a drip polygon under it, offset black copy as
  shadow, `grad(135, red, dark red)` fill, a ring, an engraved cross and a highlight dot.
* **Paper slip / tag / note**: gradient polygons with a duplicated offset shadow polygon and a bright edge stroke.

## 4. What did not work, and the fallback

| Wanted | Result | Fallback in the prototype |
|---|---|---|
| Radial gradient (vignette, lamp light, glossy domes) | not in gpui | Four edge linear-gradient strips per row for the vignette; a diagonal linear gradient (135 degrees) for ambient light; spheres are a gradient circle plus a specular dot. |
| Three-stop gradients (cylinder shading) | two stops only | Stacked quads (dark rim, highlight, dark side). |
| Tilting a book on hover, tilted textures, rounded tilted corners | no element rotation | Lift plus scale plus page head on hover. Tilted books (chained, denied, tags) are polygon paths with a flat tone. |
| Texture opacity | `Window::with_element_opacity` is crate-private | Alpha is baked into the overlay textures; a `div().opacity(..)` parent would also work for whole canvases. |
| Tiled images | `paint_image` clips to the image bounds | `Pen::texture` tiles manually. |
| Text shadow, letter-spacing on `div` text | missing | Painted twice for emboss, or SVG (`letter-spacing` attribute works there). |
| `Pixels.0` | private | `f32::from(px)`. |
| An absolute child with no insets is placed at the static position (inside the parent's padding), which shifted every cover canvas by the padding | gotcha, not a limit | Always `.absolute().top_0().left_0().size_full()` for fill canvases. |
| Real `TextInput` in the drawer | not used in the prototype (a faux field is drawn) | The port uses `mlc_ui_kit::TextInput` inside the paper card; it is a plain div tree, no conflict. |
| A hanging tag's rotation animation (swing) | not built | Static tilt -0.2 rad; a swing is a tilt tween on the existing pen, cheap to add. |

## 5. Performance (measured on the prototype)

Release build, Apple-silicon Mac (arm64), the swarm compiling in the background, 760 px wide shelf at 2x (1520 px wide), `HeadlessAppContext`
(the real Metal renderer, offscreen). "Capture" includes the GPU read-back of a 1520x1312 image, which the live window does not pay.

| Case | Time per frame |
|---|---|
| Empty shelf, full re-render (layout + paint) + capture | 4.1 ms |
| **200 skills**, full re-render + capture (4 rows visible, about 45 books painted) | **7.9 ms** |
| 200 skills, nothing dirty, capture only | 4.6 ms |
| First frame after start (atlas warm-up: SVG masks and textures upload) | 12.5 ms |
| Texture generation (5 textures, once) | 7 to 26 ms |

So the shelf itself costs about 3.8 ms to re-layout and repaint at 200 skills, well inside 16.6 ms, and 0 ms when nothing
changed (the dock caches the widget as a cached view; frames are requested only while a book moves).

Design rules that keep it so, and the honest caveats:

* One `canvas` per row, not a div tree per book: a book is about 15 quads, 3 to 6 SVG masks and 1 to 3 texture tiles, no layout.
  Hit areas are the only divs (1 per book, plus the install box).
* Rows are virtualised by `uniform_list` (only the visible rows exist) and books outside the content mask are skipped by x range.
* `BookLook` (dimensions, colours, binding, the SVG documents with their atlas keys) is built once in `set_skills`; the layout is
  cached per (width, skills) in `Rc<Layout>`; row paint closures capture `Rc`s, nothing is cloned per frame.
* **Not allocation-free yet**: ornament painters (`ribbon`, `chain` per link, `seal`, tilted `poly`) build small `Vec`s and every
  path tessellates inside `PathBuilder`. They only run for books that carry that ornament and only when the row repaints. Port task:
  replace the `Vec`s with fixed arrays and cache the tessellated `Path` per (skill, scale) in `BookLook` (a `Path` is `Clone`).
* **Debug builds** will generate the textures slowly (the noise is tight loops; an unmeasured guess is 10 to 20 times slower). Generate them on the background executor
  at first show and paint flat tones until they arrive (the code already tolerates absent textures if `Pen::texture` is given
  `Option<&Arc<RenderImage>>`; the prototype does not exercise it).
* Not measured: GPU time on a real window, battery, VoiceOver cost, and the daemon feeding 200 entries.

## 6. Interaction and accessibility

* `SkillShelf` key context, one tab stop on the shelf, roving focus index (the focused book is "active descendant"):
  Left/Right move along the shelf (the install box is the last stop), Up/Down move between rows keeping the column, Home/End,
  Enter/Space pulls the book out (or opens the drawer on the install box), Escape puts it back, then closes the drawer. PROVEN with
  real dispatched keystrokes (`scene keys` in the prototype: right x3, down, up, left, enter, escape, end, enter, escape, home all
  behaved). The scroll follows the focused row.
* Roles: shelf = `List` "Skills shelf"; book = `ListItem` labelled `"{name}, {state}, {risk}"` with position and set size (state is in
  words because the cues are physical); install box = `Button` "Install a skill"; cards = `Dialog`. Buttons carry their own labels.
* Colour is never the only carrier: every state also has a shape (ribbon, slip, lock, plate, stamp, chain) and the detail card spells
  both in words.
* Reduced motion: section 3.5. Light and dark: `Lighting { dark, accent }` picks the wood tones, the shadow strength and the vignette;
  the paper is the same in both themes.

## 7. Porting plan

New module `crates/mlc-ui-kit/src/shelf/` (pure drawing and props, no protocol, no entities; depends on `gpui` and `mlc-ui-theme`
only, as the kit does today). Files map one to one to the prototype:

| New file | From | Lines | Contains |
|---|---|---|---|
| `shelf/mod.rs` | | 40 | docs, `pub use`, `init(cx)` (key bindings for `SkillShelf`, replacing the `on_key_down` closure with actions `ShelfLeft/Right/Up/Down/Home/End/Open/Close`) |
| `shelf/model.rs` | `model.rs` | 90 | `ShelfState`, `ShelfRisk`, `ShelfNote`, `ShelfSkill`, `ShelfEvent`, button rules |
| `shelf/pen.rs` | `pen.rs` | 250 | `Pen`, `Paint`, `grad`, `lg` (quads, polygons, strokes, shadows, inset shadows, tiled textures, SVG masks, pivoted rotation) |
| `shelf/texture.rs` | `texture.rs` | 155 | `Textures::get()` with the five overlays |
| `shelf/palette.rs` | head of `book.rs`, `Lighting::tones` | 60 | `Lighting`, `Tones`, colour constants, `lit/alpha/black/white` |
| `shelf/look.rs` | `look.rs` | 165 | `BookLook`, emblems, SVG document builders |
| `shelf/book.rs` | `book.rs` | 405 | `paint_book(pass 0/1)`, ornaments |
| `shelf/case.rs` | `case.rs` | 240 | row, cornice, plinth, install box, plank label |
| `shelf/card.rs` | `detail.rs` | 330 | `paper_canvas`, `cover_canvas`, `phys_button`, `tape`, `stamp`, `note`, `detail_card(props, handlers)` returning an element |
| `shelf/drawer.rs` | `detail.rs` | 170 | `install_drawer(props, handlers)` |
| `shelf/shelf.rs` | `shelf.rs` | 500 | `Shelf` entity: layout, tick, keys, rows. This is the one piece that is a view; keep it in the kit as `Shelf` so the widget only feeds it data and listens to events |

The **Skills widget owner** (the one who builds the dock widget for the skills feature) owns: the widget registration and kind
(`skills`, a tool pane, min size about 300x200), reading the agent's shelf (`SkillEntry` list, `SkillScan` findings for the notes),
the mapping `SkillEntry -> ShelfSkill` (section 2), turning `ShelfEvent` into requests (`Approve`/`Deny` resolve `SkillEntry.decision`,
`Load` requests the plan, `Install` sends the add request and drives `install_progress`), the typed-name confirmation for
`Override`, saving the per-widget state (item view is not applicable: the shelf is its own view; the dock's List/Grid/Cards switch
should offer "Shelf" as a fourth view of the Skills widget and default to it), and measuring the widget's width (a zero-size
`canvas` in prepaint writing its bounds into an `Rc<Cell<f32>>`, then `Shelf::set_size`, re-rendering once when the layout bucket
changes; the prototype takes the size as fields). Sub-zero, tools, scanning and permissions are not touched by the shelf.

Embedded assets: nothing new. Textures are procedural; SVG documents are strings built in memory; the fonts are the system ones with
the embedded Geist as last fallback. Total new binary size: code only.

## 8. Test plan

Pure (no gpui): button rules per state/risk; protocol-to-shelf mapping (every `SkillState` x `SkillRisk` maps, `Loaded` has no actions,
`Harmful` never offers Load, `Blocked` offers only Override); layout (`layout()`): no book exceeds the row, wrap puts the install box
last, narrow mode never wraps, harmful books sort last and their footprint is wider than their width, 200 books produce stable
rows; `fit()` never produces an empty label and escapes XML (`& < > "`); `hash_str` determinism (a book keeps its look across
restarts: snapshot a table of (name, w, h, binding)); texture generation is deterministic and tiles (compare the left and right edge
columns of every texture to a tolerance).

Headless gpui (the prototype's harness becomes `crates/mlc-ui-kit/tests/shelf.rs`, `gpui test-support`, `MLC_HOME` untouched):
* keyboard: the sequence of section 6 asserted on `focus` / `selected` / `drawer_open` (already working in the prototype);
* hover sets `hovered`, click selects, `ShelfEvent`s are emitted by the three buttons and `Install`, disabled buttons emit nothing;
* animation: `tick` converges (pull reaches its target within 400 ms of fake time), no frame is requested at rest, reduced
  motion jumps and requests none, `set_skills(.., animate_new)` slides only the new ids;
* paint smoke: render every state x risk in both themes and in three widths without panicking; a pixel-diff on a handful of
  golden crops (the six PNGs here; compare with a tolerance, the grain is deterministic) so an accidental regression of the look
  is caught without anyone reading screenshots by eye;
* perf guard: 200 skills render and capture in under 12 ms per frame on the dev machine (it is 7.9 ms), reported not asserted in CI;
* a11y: the tree contains one `ListItem` per skill with the expected label, and the install box and dialogs carry roles.

Manual: VoiceOver walk-through; a real window at 1x and 2x; a trackpad horizontal scroll in narrow mode; the light theme at high
contrast; drag a book out to remove it (not prototyped).

## 9. Honest gaps

* Not shown in a real window: everything was verified offscreen. Subpixel text, ProMotion pacing and the dock's cached-view
  behaviour with the animation loop are UNVERIFIED. The animation loop was exercised only through direct state edits and a
  forced mid-spring frame (`slide.png`), not through a running event loop.
* Debug-build texture cost and background generation are described but not built.
* Hover tilt, the swinging tag, removal by dragging a book out, `tampered` rendering and the `Proposed` plan preview inside the
  card are not built. The page head on hover is a single cream strip.
* The scan notes in the card show `SkillFinding.why`; the 160-character excerpt and rule id would need a "show details" fold.
* Fonts other than Geist exist only on macOS (that is the only supported platform for Malachite today).
* Spine titles longer than about 14 characters are cut with an ellipsis; the full name is on the plank plate, the card and the
  accessibility label.
* Accessibility roles are set but not run against VoiceOver.
* The prototype has `Cargo.toml` with absolute paths into this checkout and an own empty `[workspace]`; it builds with the shared
  `CARGO_TARGET_DIR` (about 1 minute incremental). Run: `cargo run --release` for all scenes (PNGs in `out/`), or with one of
  `shelf many detail drawer empty narrow light slide keys bench` as the argument. It is a scratch harness, not part of the workspace.
