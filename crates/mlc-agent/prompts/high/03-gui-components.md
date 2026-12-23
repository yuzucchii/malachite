## 3. GUI components, theme, icons, accessibility, keys

Import `gpui::prelude::*` (Styled, ParentElement, `.when(..)`, `.when_some(..)`). Elements that take clicks, focus or scrolling need `.id(..)`, stable and taken from data, not a loop position.

### Theme (`crates/mlc-ui-theme/src/lib.rs`)
Read everything from `cx.theme()` (`ActiveTheme`); never hard-code a color, a font or a text size.
* `t.colors` (`Hsla`, `c.text.opacity(0.5)`): `background` (canvas), `sidebar`, `surface` (cards), `elevated` (popups), `hover`, `selected`, `border`, `border_strong`, `text`, `text_muted`, `text_faint`, `accent`, `accent_hover`, `accent_text` (text on accent), `accent_subtle`, `success`, `warning`, `danger`, `info`, `code_bg`, `code_text`, `diff_*`, `status_*`.
* `t.metrics`: `text_xs/sm/base/lg/xl` (12/13/14/17/20 at zoom 0), `gap_xs/sm/gap/gap_lg` (2/4/8/16), `radius_sm/radius/radius_lg`, `row_height`, `control_height()`. Text sizes grow with the user's zoom (`Theme::desktop_for(appearance, zoom, contrast)`), so use the metrics, not literal px, for type.
* `t.fonts.ui` (Geist), `t.fonts.mono` (Geist Mono: paths, code, ids). `color_for(name)` gives a stable color per agent name.
* Dark, light and high-contrast variants exist. Text needs 4.5:1 on its surface, graphics 3:1 (contrast test: `crates/mlc-ui-kit/src/button.rs`).
* Every render root (window root, tooltip, drag preview) sets `.font(cx.theme().ui_font())`; nested text inherits. `Styled::font` resets weight and style, so never use it on nested elements: use `.font_family(t.fonts.mono.clone())` there.

Spacing in practice: `mlc_ui_kit::panel::{body, context, search}` give the standard pane (inset `panel::INSET` 16, gap `panel::GAP` 12, a 32 px context row); rows use 4/6/8/12 px gaps; one scroll container per pane; text a person may want to copy is selectable (`mlc_ui_kit::select::words(id, text)`, `Label::selectable(id)`); secondary text is `text_sm` + `text_muted`, footnotes `text_xs` + `text_faint`.

### Icons
`mlc_ui_kit::icons` re-exports `mlc_ui_theme::icons` (`crates/mlc-ui-theme/src/icons.rs`): Phosphor Regular 2.1.2 code points as `&str` constants (`GEAR`, `SEARCH`, `PLUS`, `CLOSE`, `CHECK`, `COPY`, `REFRESH`, `WARNING`, `TERMINAL`, `AGENT`, ...). They draw only in the font family `icons::FONT` ("Phosphor"). Kit components set it themselves; in your own elements use
```rust
div().flex_none().font_family(icons::FONT).font_weight(FontWeight::NORMAL).text_size(px(16.)).line_height(px(16.)).child(icons::GEAR)
```
Plain strings with a glyph also resolve when the render root carries `ui_font()`; a missing glyph draws as a box. A new icon is a new constant with the Phosphor glyph name in a comment: take the code point from the font's glyph table, never from memory, and check it renders (section 6). Channel icons are a separate name-to-glyph catalog (`CHANNEL_ICONS`, mirrored in `mlc_protocol::appearance`); an unknown name draws as the default.

### Kit components (`crates/mlc-ui-kit/src/`, re-exported at the crate root)
```rust
Button::primary("save", "Save").size(ButtonSize::Sm).icon(icons::CHECK).disabled(busy).tooltip("Save now").on_click(|_, _, cx| ..)
IconButton::new("copy", icons::COPY).tooltip("Copy script path").on_click(..)   // tooltip IS the accessible name
Switch::new("enable-x", on).aria_label("Enable x").on_change(|on, _, cx| ..)     // also Checkbox, Chip, Badge::count(n)
let input = cx.new(|cx| TextInput::single_line(cx).field("Name").placeholder("daemon-name").mono(true));
cx.subscribe(&input, |this, _, ev: &InputEvent, cx| match ev { InputEvent::Submit(text) => .., InputEvent::Changed => .. }).detach();
Field::new("Root directory").required(true).error(opt_msg).child(input.clone())       // label + control + hint/error
Modal::new("my-dialog").title("Add project").icon(icons::ADD_FOLDER).on_close(..).on_confirm(..).child(..).footer(..)
```
Also: button variants (`primary`, `ghost`, `subtle`, `danger`, `variant(Outline)`), `StatusDot::new(DotStatus::Busy).pulse(true)`, `Avatar::new(name)`, `Kbd::new(keys::label("secondary-k"))`, `Divider`, `Spinner`, `Label::muted(..)`, `SectionHeader`, `ListRow::new(id, label).icon(..).detail(..).selected(..).on_click(..)`, `Select::new(options, cx)` (an entity, emits `SelectEvent`), `Tabs::new(id).tab("A").selected(i).on_select(..)`, `Collapsible`, `CodeBlock::new(id, code).syntax("rs")`, `Markdown::new(id, source)`, `CopyButton::new(id, text)`, `ListScrollbar` on a `uniform_list` (long lists), `Tooltip::with_meta(text, shortcut)`. `crates/mlc-ui-kit/examples/gallery.rs` shows them all.

### Accessibility and focus (required on every interactive element)
* A clickable `div` gets `.id(..)`, `.role(gpui::Role::Button)`, `.aria_label(..)`, and when it can be reached by keyboard `.focusable().tab_stop(true).focus_visible(|s| s.shadow(ring))`, with `ring = vec![BoxShadow::new(px(0.), px(0.), c.accent).spread_radius(px(2.)).inset()]` (a 2 px inset ring; `focus_ring` in `crates/mlc-ui-kit/src/button.rs` is private to the kit). Prefer the kit components, which do all of it. State goes in `aria_toggled(..)` / `aria_disabled(..)`, not in the label.
* Icon-only controls need a name: `IconButton::tooltip(..)` (default name is the useless "Action"), `Switch::aria_label`, `TextInput::field(..)`. Radio-like groups have one Tab stop (the chosen cell) and arrow keys move choice and focus (`crates/mlc-ui-nav/src/icon_dialog.rs`).
* Dialogs trap Tab, Escape cancels (`Cancel`), secondary+Enter confirms (`Confirm`); focus returns to where it was when the dialog closes.
* Color is never the only signal: pair it with a glyph or text.

### Keyboard
* The secondary modifier is Cmd on macOS and Ctrl elsewhere. `KeyBinding::new` does not resolve `secondary-`: spell `cmd-`/`ctrl-` out (`cfg!(target_os = "macos")`, see `bind_keys` in `crates/mlc-ui-app/src/lib.rs`). On macOS Ctrl stays a text-editing key, so shortcuts never take it there.
* Show shortcuts with `mlc_ui_theme::keys::label("secondary-shift-p")` ("⌘⇧P" / "Ctrl+Shift+P") in tooltips, `Kbd` and menus, using the same spec as the binding so they cannot drift.
* Global bindings have the lowest precedence so text fields keep their keys. Tab and Shift+Tab are not bound (the root handles them); Shift+F10 and the Menu key open the context menu at the focused row (`show_menu`). Ignore shortcuts while an IME composes. Widget-scoped bindings: `actions!`, `.key_context("MyWidget")`, `cx.bind_keys([KeyBinding::new(.., Action, Some("MyWidget"))])`.
* Lists: Up/Down/Home/End move selection, Enter activates, Escape closes. Every mouse action has a keyboard route.
