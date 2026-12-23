## 6. Checking a layout without a screen

Never use `screencapture` or any capture of the human's desktop, and never launch the GUI to look at it. GPUI renders its own windows into memory; use the cheapest level that answers your question.

### Level 1: bounds in a normal test (text only, no GPU)
Tag the elements you care about with `.debug_selector(|| "my-row".to_string())` (a no-op outside debug test builds, so it can stay in the code; the dock uses it) and assert on their bounds. This catches overflow, clipping, wrong minimum sizes and missing elements:
```rust
#[gpui::test]
fn row_fits_at_minimum_width(cx: &mut TestAppContext) {
    // init as in crates/mlc-ui-nav/tests/ui.rs (setup, pump); Shell = a root giving the widget a fixed w/h
    let (_root, vcx) = cx.add_window_view(|window, cx| Shell::new(window, cx));
    vcx.run_until_parked();
    let row = vcx.debug_bounds("my-row").expect("row rendered");
    assert!(row.size.width <= px(320.) && row.size.height >= px(28.));
}
```
Also `vcx.simulate_click(point, Modifiers::default())`, `simulate_keystrokes("down enter")`, `simulate_input("text")`. Pump the `MockSource` first (`pump` in `crates/mlc-ui-nav/tests/ui.rs`). Test at the kind's `KindTraits::min_size`, at zoom 4 (`Theme::desktop_for(Appearance::Dark, 4, false)`) and in the light theme.

For every size at once use `mlc_ui_kit::sweep` (feature `test-support`): `mount_pane`, `sizes`, `rig.resize_first_frame(w, h)` (a new rig per size; closures the widget draws hold `cx.weak_entity()`, not the entity), `Findings::{stacked, check, assert_clean}`. The whole test: `docs/specs/widgets.md` §4.2.

### Level 2: render to pixels (`HeadlessAppContext`)
A scratch crate **outside the repository**, with its own `CARGO_TARGET_DIR` (the build is several GB: reuse one, delete it afterwards). Seed its `Cargo.lock` from the repo's and build with `--offline`.
```toml
[package]
name = "look"
version = "0.0.0"
edition = "2024"
publish = false
[workspace]                                   # an empty table keeps it out of the repo's workspace
[dependencies]
anyhow = "1"
futures = "0.3"
serde_json = "1"
gpui = { path = "<repo>/gpui/crates/gpui", features = ["test-support"] }
gpui_platform = { path = "<repo>/gpui/crates/gpui_platform", features = ["runtime_shaders", "font-kit", "headless-renderer", "text-system"] }
# path dependencies on <repo>/crates/{mlc-protocol, mlc-ui-theme, mlc-ui-kit, mlc-ui-workspace, mlc-ui-state}
# and on the crate whose widget you look at (mlc-ui-nav, mlc-ui-chat, ...), one line each
```
```rust
// src/main.rs (the pattern used to check the channel-icon UI)
let src = Arc::new(MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 }));
// fixtures: futures::executor::block_on(src.call(Request::CreateChannel { .. })) before the window opens
let mut cx = HeadlessAppContext::with_platform(
    gpui_platform::current_text_system(),
    Arc::new(mlc_ui_theme::assets::Assets),
    gpui_platform::current_headless_renderer,
);
let store = cx.update(|app| {
    mlc_ui_theme::init(app); mlc_ui_kit::init(app); mlc_ui_workspace::init(app);
    let store = AppStore::init(src.clone(), app);
    mlc_ui_nav::register(app);
    store
});
// pump: loop { cx.run_until_parked(); if store.read_with(&cx, |s, _| s.categories.len() == 2) { break } sleep 5 ms }
let window = cx.open_window(size(px(1000.), px(680.)), |window, app| app.new(|cx| Shell::new(window, cx)))?;
// Shell::render: div().size_full().bg(t.frame(true)).text_color(t.colors.text).font(t.ui_font()).text_size(t.metrics.text_base).child(..)
cx.update(|app| app.set_global(Theme::desktop_for(Appearance::Light, 0, false)));   // theme / zoom / contrast
cx.run_until_parked();
let img = cx.capture_screenshot(window.into())?;      // BgraImage: size() in device pixels, as_bytes() = BGRA
std::fs::write("out/light.bgra", img.as_bytes())?;
std::fs::write("out/light.txt", format!("{} {}", img.size().width.0, img.size().height.0))?;
```
Give the widget the root the app gives it (`ui_font()`, a fixed-size parent); add `mlc_ui_nav::overlay(cx)` to see dialogs (`open_dialog(..)`). Render dark and light, the minimum pane size, zoom 4, and the empty, long-name and error states.

### Level 3: read the pixels
Run this with `run_code` (Python, stdlib only) and `args` such as `png out/light` or `ascii out/light 120`; run it again with the saved `file` and other `args`:
```python
import struct, sys, zlib
cmd, name = sys.argv[1], sys.argv[2]
w, h = map(int, open(f"{name}.txt").read().split())
raw = open(f"{name}.bgra", "rb").read()
def rgb(x, y):
    b, g, r, _ = raw[(y * w + x) * 4:(y * w + x) * 4 + 4]
    return r, g, b
if cmd == "png":     # png <name> [x y w h]  -> <name>.png (optionally a crop)
    x0, y0, cw, ch = map(int, sys.argv[3:7]) if len(sys.argv) >= 7 else (0, 0, w, h)
    rows = [b"\0" + b"".join(bytes(rgb(x, y)) for x in range(x0, x0 + cw)) for y in range(y0, y0 + ch)]
    def chunk(t, d): return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d))
    open(f"{name}.png", "wb").write(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", cw, ch, 8, 2, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(b"".join(rows))) + chunk(b"IEND", b""))
elif cmd == "ascii": # ascii <name> [columns]: luminance map, shows panels, gaps and clipping
    step = max(1, w // (int(sys.argv[3]) if len(sys.argv) > 3 else 120)); ramp = " .:-=+*#%@"
    lum = lambda x, y: sum(c * k for c, k in zip(rgb(x, y), (299, 587, 114))) // 1000
    for y in range(step, h, step * 2):
        print("".join(ramp[lum(x, y) * 9 // 255] for x in range(step // 2, w, step)).rstrip())
```
* If your model sees images, your file-reading tool shows a PNG: convert and look at it; crop to the area that matters, the full window is large (the capture is in device pixels, 2x on Retina).
* If the tool answers that it returns text only, your model cannot see it: rely on level 1 and the `ascii` map.
* A box where an icon should be: wrong code point, or a root without `ui_font()`.
* Say in your note what you verified. Keep the scratch crate and images out of the commit.
