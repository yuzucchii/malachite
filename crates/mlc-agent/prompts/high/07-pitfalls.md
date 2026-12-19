## 7. Pitfalls that cost time

GPUI (read `gpui/docs/src/concepts/*.md` and the matching example in `gpui/crates/gpui/examples/` before using an API: `input.rs`, `uniform_list.rs`, `popover.rs`, `drag_drop.rs`, `tab_stop.rs`, `focus_visible.rs`, `a11y.rs`, `testing.rs`):
* `gpui_platform::application().run(|cx| ..)`; `cx.open_window(..)` returns a Task (`.detach_and_log_err(cx)`). A view is an entity that implements `Render`; a kit component is `RenderOnce`.
* Nothing repaints without `cx.notify()`. A mutation inside `update` does not notify by itself, and a cached view only repaints on its own notify. Emitting an event does not replace notify.
* Never read or update an entity through its handle while one of its own `update` closures runs (re-entrancy panics, also through another entity). Read the data out first, update afterwards.
* A `Subscription` unregisters when dropped: keep it in a field (`_sub`) or `.detach()` it. A `Task` cancels when dropped: store it if the work must finish.
* `on_click`, `focusable()` and `overflow_*_scroll()` exist only on an element with an `.id(..)` (`Stateful`). Two elements with the same id path in one frame, or ids built from a list index in a reorderable list, break focus and accessibility.
* Flex: a child that must truncate needs `.min_w_0()` (rows) or `.min_h_0()` (scroll columns); fixed parts need `.flex_none()`. Missing one makes the pane overflow instead of clipping.
* `Styled::font` resets weight and style: use it on render roots only. Icons need `ui_font()` on the root or `font_family(icons::FONT)` on the glyph element.
* Popups: `anchored()` + `deferred()`, outside click and Escape dismiss, focus returns. No `window.refresh()` from scroll or hover handlers: notify the owning view only.
* Images: `ImageSource::Render` with a decoded image, never the path loader (it caches for the app's life and follows SVG file references); release with `cx.drop_image`.
* Long lists use `uniform_list`; cache what you derive and recompute it on a revision change, not every frame.
* Everything shipped must be embedded (`include_bytes!`, `assets.rs`): sub-zero stages only the binary, so nothing is read from disk at runtime.
* Tests run on a deterministic scheduler: real I/O or OS threads give "Parking forbidden". `MockSource` uses std threads, so pump with `run_until_parked` plus a short sleep; `cx.executor().allow_parking()` is the escape hatch.

Malachite conventions:
* A hidden tab is destroyed and rebuilt: state the user would miss must round-trip through `save_state`, and the factory must survive `Value::Null` and garbage.
* Render is pure: no `AppStore` update from it, and no `store.read(cx)` borrow held across an `update` of the same store.
* Real features degrade (hide or explain) when the daemon lacks the capability (`can(..)`); `source_name() == "mock"` is for preview-only features.
* No literal colors, text sizes or fonts; check contrast in both themes; every icon-only control needs a name, every control a keyboard route and a focus ring; never steal Tab, Shift+Tab, Escape or text-field keys with a global binding.
* Titlebar, status bar, terminal drawer, settings and dialogs are app chrome in `crates/mlc-ui-app/src/app/`, not dock widgets.
* Tests use a temp `MLC_HOME`; never touch `~/Library/Application Support/malachite`, the live `mlcd` or sub-zero sockets. Never run `malachite-ui`, `subzero install` or apply a build.
* Stage only after the tests and `cargo clippy -p <crate> --all-targets` of the crates you touched are clean, and before `finish_task`. Log decisions the owner did not make in `docs/DECISIONS.md`.
