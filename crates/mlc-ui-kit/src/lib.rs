//! # mlc-ui-kit — reusable GPUI primitives
//!
//! Styled only through `mlc_ui_theme` (`cx.theme()`). Call [`init`] once at
//! startup (after `mlc_ui_theme::init`) to register key bindings.
//!
//! * Inputs: [`TextInput`] (single-line) / [`TextArea`] (multi-line composer),
//!   events via [`InputEvent`]; pure editing model in [`TextBuffer`].
//! * Buttons: [`Button`], [`IconButton`].
//! * Display: [`Chip`], [`Badge`], [`Avatar`], [`StatusDot`], [`Kbd`], [`Divider`],
//!   [`Spinner`], [`HighlightedLabel`], [`SectionHeader`], [`Label`].
//! * Capabilities: [`CapBadge`] (one capability: Native, provided by Malachite or Unavailable), [`CapLegend`],
//!   [`cap_glyph`] / [`cap_label`] keyed by the capability's slug.
//! * Numbers: [`SegmentBar`] (one whole in coloured parts), [`region`] (sizes and counts as this Mac writes them).
//! * Structure: [`Collapsible`], [`Tabs`], [`CodeBlock`] (with [`highlight`]ing, also in
//!   line-number mode), [`CopyButton`], [`Modal`], [`Menu`], [`Tooltip`], [`Field`],
//!   [`Checkbox`], [`Switch`], [`ListRow`], [`Select`], [`ListScrollbar`].
//! * Item views: [`ItemView`] (List / Grid / Cards), [`ItemViewSwitch`] and [`ItemCollection`] for widgets that
//!   hold a collection.
//! * Panels: [`panel`] helpers (body, context header, search field) shared by tool panes.
//! * Selecting and copying the text one reads: [`select`]. Markdown and code blocks bring it along; any other text to
//!   read (an error, a signature) is a [`select::words`].
//! * Markdown: [`MarkdownDoc`] (pure model, code highlighted once at parse) + [`Markdown`] element.
//! * Fuzzy: [`fuzzy_match`], [`fuzzy_filter`].
//! * Scrolling: [`ScrollExt`] (scroll_y/scroll_x/scroll_xy/scroll_axes), [`ScrollArea`], [`UniformListScrollExt`],
//!   [`ListScrollExt`], [`ScrollGuard`], [`ScrollProbe`]: arbitrated scroll containers. They are the leaf crate
//!   `mlc-ui-scroll` (the dock uses it too), re-exported here as [`scroll`]. Never `overflow_y_scroll()` and friends,
//!   never a bare `uniform_list` / `list`.
//!   [`AutoScroll`]: a press on the wheel scrolls toward the pointer, as in a browser.
//! * Layout: [`layout`] (`row`, `column`, `section`: the flex constructors every view shares) and
//!   [`layout::responsive`], the only sanctioned way to switch a layout by the size it is given.
//! * For tests (feature `test-support`, a dev-dependency's): `sweep`, which resizes a view through many sizes and checks
//!   that its parts stay ordered and inside each other, and `test_scene`, a window to scroll in.
//!
//! Icons use embedded Phosphor Regular, from `mlc_ui_theme::icons` (re-exported as
//! [`icons`]). They render only where the font is loaded (`mlc_ui_theme::init`) and the
//! render root carries the Phosphor fallback (`Theme::ui_font()`).

pub mod autoscroll; pub use autoscroll::AutoScroll;
pub mod buffer;
pub mod button;
pub mod checker; pub use checker::{Backdrop, Checkerboard};
pub mod cap_badge; pub use cap_badge::{CAP_SLUGS, CapBadge, CapLegend, CapState, cap_glyph, cap_label, cap_selector};
pub mod code_block;
pub mod collapsible;
pub mod copy_button;
pub mod corner;
pub mod display;
mod effort_fire;
pub mod effort_slider; pub use effort_slider::{EffortFire, EffortSlider, EffortStop};
pub mod dropdown;
pub mod form;
pub mod fuzzy;
pub mod highlight;
pub mod input;
mod jump; pub use jump::{jump_button, jump_row};
pub mod items;
pub mod layout;
pub mod markdown;
pub mod markdown_view;
pub mod media_card; pub use media_card::MediaCard;
pub mod audio_bar; pub use audio_bar::AudioBar;
pub mod modal;
pub mod panel;
pub mod provider_mark;
pub mod radio; pub use radio::Radio;
pub mod risk_badge; pub use risk_badge::{Risk, RiskBadge};
pub mod shelf;
/// Scroll arbitration, one wheel event for one scroll container: the crate `mlc-ui-scroll` under its kit name.
pub use mlc_ui_scroll as scroll;
pub use mlc_ui_scroll::{LATCH_GAP, ListScrollExt, ScrollArea, ScrollExt, ScrollGuard, ScrollProbe, UniformListScrollExt};
mod scrollbar;
pub mod region;
pub mod segment_bar; pub use segment_bar::{Part, SegmentBar};
pub mod select;
pub mod slider; pub use slider::Slider;
mod stop; pub use stop::Stop;
#[cfg(any(test, feature = "test-support"))]
pub mod sweep;
pub mod tabs;
#[cfg(any(test, feature = "test-support"))]
pub mod test_scene;
pub mod tooltip;

pub use buffer::TextBuffer;
pub use button::{Button, ButtonSize, ButtonVariant, IconButton};
pub use code_block::{CODE_CONTENT_SELECTOR, CODE_COPY_SELECTOR, CODE_VIEWPORT_SELECTOR, CodeBlock, DiffLineKind, diff_line_kind};
pub use collapsible::Collapsible;
pub use copy_button::CopyButton;
pub use display::{
    Avatar, Badge, BusyLine, Chip, Divider, DotStatus, HighlightedLabel, Kbd, Label, LabelColor, SectionHeader, Spinner, StatusDot,
    BUSY_VERBS, busy_verb, elapsed_text, highlight_ranges, initials, tokens_text,
};
pub use dropdown::{DropdownPlace, OPTION_HEIGHT, dropdown, select_button, select_height, select_option, select_panel};
pub use form::{Checkbox, Field, ListRow, Select, SelectEvent, SelectOption, Switch};
pub use fuzzy::{FuzzyMatch, fuzzy_filter, fuzzy_filter_strs, fuzzy_match};
pub use highlight::{SyntaxSpan, SyntaxToken, fence_language, highlight};
pub use items::{ItemCollection, ItemView, ItemViewSwitch};
pub use input::{InputEvent, TEXT_AREA_CONTEXT, TEXT_INPUT_CONTEXT, TextArea, TextInput};
pub use markdown::{Block, CodeHighlight, InlineStyle, ListItem, MarkdownDoc, RichText, Span, code_highlights, parse_markdown};
pub use markdown_view::{MARKDOWN_TABLE_CONTENT_SELECTOR, MARKDOWN_TABLE_SELECTOR, Markdown};
pub use modal::{Cancel, Confirm, MODAL_CONTEXT, Menu, Modal};
pub use scrollbar::ListScrollbar;
pub use tabs::{TabItem, Tabs, TabsVariant};
pub use tooltip::Tooltip;

pub use mlc_ui_theme::icons;

/// Register key bindings for [`TextInput`]/[`TextArea`] and [`Modal`]
/// (escape → [`Cancel`], cmd-enter → [`Confirm`]). Installs the dark theme
/// too if no theme Global is set yet. Safe to call once at startup.
pub fn init(cx: &mut gpui::App) {
    if !cx.has_global::<mlc_ui_theme::Theme>() {
        mlc_ui_theme::init(cx);
    }
    input::bind_keys(cx);
    select::init(cx);
    let confirm = if cfg!(target_os = "macos") { "cmd-enter" } else { "ctrl-enter" };
    cx.bind_keys([
        gpui::KeyBinding::new("escape", Cancel, Some(MODAL_CONTEXT)),
        gpui::KeyBinding::new(confirm, Confirm, Some(MODAL_CONTEXT)),
        // Give the modal shortcut precedence over the editor's multiline newline command.
        gpui::KeyBinding::new(confirm, Confirm, Some("MlcModal > MlcTextArea")),
    ]);
}

#[cfg(test)]
mod tests {
    /// Every scroll container of the kit takes part in scroll arbitration (docs/specs/scroll.md).
    #[test]
    fn no_raw_scroll_containers() {
        crate::scroll::lint::assert_no_raw_scrollers(env!("CARGO_MANIFEST_DIR"));
    }
}
