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
//! * Structure: [`Collapsible`], [`Tabs`], [`CodeBlock`] (with [`highlight`]ing), [`CopyButton`], [`Modal`], [`Menu`],
//!   [`Tooltip`], [`Field`], [`Checkbox`], [`Switch`], [`ListRow`], [`Select`].
//! * Markdown: [`MarkdownDoc`] (pure model) + [`Markdown`] element.
//! * Fuzzy: [`fuzzy_match`], [`fuzzy_filter`].
//!
//! Icons are unicode glyphs (see [`icons`]).

pub mod buffer;
pub mod button;
pub mod code_block;
pub mod collapsible;
pub mod copy_button;
pub mod display;
pub mod form;
pub mod fuzzy;
pub mod highlight;
pub mod input;
pub mod markdown;
pub mod markdown_view;
pub mod modal;
pub mod tabs;
pub mod tooltip;

pub use buffer::TextBuffer;
pub use button::{Button, ButtonSize, ButtonVariant, IconButton};
pub use code_block::{CODE_COPY_SELECTOR, CodeBlock, DiffLineKind, diff_line_kind};
pub use copy_button::CopyButton;
pub use highlight::{SyntaxSpan, SyntaxToken, highlight};
pub use collapsible::Collapsible;
pub use display::{
    Avatar, Badge, Chip, Divider, DotStatus, HighlightedLabel, Kbd, Label, LabelColor,
    SectionHeader, Spinner, StatusDot, highlight_ranges, initials,
};
pub use form::{Checkbox, Field, ListRow, Select, SelectEvent, SelectOption, Switch};
pub use fuzzy::{FuzzyMatch, fuzzy_filter, fuzzy_filter_strs, fuzzy_match};
pub use input::{InputEvent, TEXT_AREA_CONTEXT, TEXT_INPUT_CONTEXT, TextArea, TextInput};
pub use markdown::{Block, CodeHighlight, InlineStyle, ListItem, MarkdownDoc, RichText, Span, code_highlights, parse_markdown};
pub use markdown_view::Markdown;
pub use modal::{Cancel, Confirm, MODAL_CONTEXT, Menu, Modal};
pub use tabs::{TabItem, Tabs, TabsVariant};
pub use tooltip::Tooltip;

/// Unicode glyphs used as icons across the app.
pub mod icons {
    pub const PLUS: &str = "+";
    pub const CLOSE: &str = "✕";
    pub const CHECK: &str = "✓";
    pub const CHEVRON_DOWN: &str = "▾";
    pub const CHEVRON_RIGHT: &str = "▸";
    pub const CARET_DOWN: &str = "▼";
    pub const CARET_RIGHT: &str = "▶";
    pub const HASH: &str = "#";
    pub const FORUM: &str = "▤";
    pub const THREAD: &str = "↳";
    pub const AGENT: &str = "✦";
    pub const USER: &str = "●";
    pub const GEAR: &str = "⚙";
    pub const SEARCH: &str = "⌕";
    pub const COPY: &str = "⧉";
    pub const SEND: &str = "↑";
    pub const STOP: &str = "■";
    pub const PLAY: &str = "▶";
    pub const REFRESH: &str = "⟳";
    pub const TOOL: &str = "⚒";
    pub const COMMIT: &str = "◉";
    pub const BRANCH: &str = "⑂";
    pub const DIFF: &str = "±";
    pub const LOCK: &str = "🔒";
    pub const WARNING: &str = "⚠";
    pub const ERROR: &str = "⨯";
    pub const INFO: &str = "ⓘ";
    pub const MORE: &str = "⋯";
    pub const FOLDER: &str = "▣";
    pub const FILE: &str = "▢";
    pub const SYMBOL: &str = "ƒ";
    pub const SPARK: &str = "✧";
    pub const BRAIN: &str = "◌";
    pub const CONTEXT: &str = "⤓";
    pub const EXTERNAL: &str = "↗";
    pub const SPLIT_H: &str = "⬌";
    pub const SPLIT_V: &str = "⬍";
    pub const IMAGE: &str = "▧";
    pub const DOCUMENT: &str = "▤";
    pub const ARCHIVE: &str = "▦";
    pub const AUDIO: &str = "♪";
    pub const VIDEO: &str = "▶";
    pub const CODE: &str = "‹›";
    pub const PROGRAM: &str = "⚙";
    pub const DOWNLOAD: &str = "⤓";
}

/// Register key bindings for [`TextInput`]/[`TextArea`] and [`Modal`]
/// (escape → [`Cancel`], cmd-enter → [`Confirm`]). Installs the dark theme
/// too if no theme Global is set yet. Safe to call once at startup.
pub fn init(cx: &mut gpui::App) {
    if !cx.has_global::<mlc_ui_theme::Theme>() {
        mlc_ui_theme::init(cx);
    }
    input::bind_keys(cx);
    let confirm = if cfg!(target_os = "macos") { "cmd-enter" } else { "ctrl-enter" };
    cx.bind_keys([
        gpui::KeyBinding::new("escape", Cancel, Some(MODAL_CONTEXT)),
        gpui::KeyBinding::new(confirm, Confirm, Some(MODAL_CONTEXT)),
    ]);
}
