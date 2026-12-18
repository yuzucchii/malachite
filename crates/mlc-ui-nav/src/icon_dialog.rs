//! The "Change channel icon" dialog: pick the icon of a text channel and the icon's color.
//!
//! A large preview, then the icon grid (the default `#` first) and a row of color swatches ("no
//! color", the default tone, first). Each is a radio group: Tab reaches the selected cell of a group,
//! the arrow keys, Home and End move the selection inside it, and the preview follows. Nothing is sent
//! before Save ([`AppStore::set_channel_icon`]); Cancel, Esc and a click outside before then leave the
//! channel as it was (once Save is sent, closing the dialog doesn't take it back). Save sends only the
//! parts the person changed since the dialog opened, so a change made elsewhere to the other part, or an
//! icon this build can't draw, is left alone.
//!
//! The icons are `mlc_ui_theme::icons::CHANNEL_ICONS`, the colors `Theme::channel_palette`; both list
//! the names of `mlc_protocol::appearance`, which is what is stored.

use crate::dialogs::footer;
use crate::overlay::close_dialog;
use gpui::prelude::*;
use gpui::{AnyElement, App, BoxShadow, Context, FocusHandle, Hsla, KeyDownEvent, Window, div, px};
use mlc_protocol::{ChannelId, ChannelKind};
use mlc_ui_kit::{Modal, Tooltip, icons};
use mlc_ui_state::{AppStore, ManageAction};
use mlc_ui_theme::{ActiveTheme, Theme};

/// Cells per row of the icon grid.
const COLUMNS: usize = 10;
/// An icon cell is a square this big; swatches sit in a smaller one.
const CELL: f32 = 36.;
const SWATCH: f32 = 28.;
const GAP: f32 = 8.;
/// Width of the "Icon" / "Color" labels left of their controls.
const LABEL_WIDTH: f32 = 48.;

/// What the picker says when the running mlcd can't change icons.
const UNSUPPORTED: &str = "The icon can't be changed yet: the running mlcd does not support it.";

/// Why the icon of `channel` can't be changed, when it can't: the channel is gone, it is a forum (which
/// keeps its own icon) or the running mlcd doesn't implement the request.
fn unavailable(s: &AppStore, channel: ChannelId) -> Option<String> {
    let Some(ch) = s.channel(channel) else { return Some("This channel is no longer available.".to_owned()) };
    if ch.kind != ChannelKind::Text {
        return Some("A forum keeps its own icon.".to_owned());
    }
    (!s.can(ManageAction::SetChannelIcon)).then(|| UNSUPPORTED.to_owned())
}

/// One cell of the icon grid: the icon's name (`None` = the default `#`) and its glyph.
type IconCell = (Option<&'static str>, &'static str);

/// The icon grid: the default `#` and then every icon of the catalog, in the catalog's order.
fn icon_cells() -> Vec<IconCell> {
    std::iter::once((None, icons::HASH))
        .chain(icons::CHANNEL_ICONS.iter().map(|&(name, glyph)| (Some(name), glyph)))
        .collect()
}

/// The swatch row: "no color" and then every color of the theme's palette.
fn color_cells(theme: &Theme) -> Vec<(Option<&'static str>, Option<Hsla>)> {
    std::iter::once((None, None)).chain(theme.channel_palette().into_iter().map(|(name, color)| (Some(name), Some(color)))).collect()
}

/// `rocket-launch` → "Rocket launch": what a cell is called to a screen reader and in its tooltip.
fn humanize(name: &str) -> String {
    let mut out = name.replace('-', " ");
    if let Some(first) = out.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    out
}

/// Where an arrow key, Home or End moves the selection of a grid of `len` cells laid out in rows of
/// `columns`; `None` when the key isn't one of those or the selection would not move. Moves stop at
/// the edges (nothing wraps), and Down from a cell with none below it goes to the last cell when that
/// is in a lower row.
pub(crate) fn grid_step(index: usize, len: usize, columns: usize, key: &str) -> Option<usize> {
    let last = len.checked_sub(1)?;
    let columns = columns.max(1);
    let next = match key {
        "left" => index.checked_sub(1)?,
        "right" => (index + 1).min(last),
        "up" => index.checked_sub(columns)?,
        "down" if index + columns <= last => index + columns,
        "down" if last / columns > index / columns => last,
        "home" => 0,
        "end" => last,
        _ => return None,
    };
    (next != index).then_some(next)
}

/// Only the selected cell of a group takes Tab; the arrow keys move inside it.
fn set_tab_stops(handles: &[FocusHandle], selected: usize) {
    for (ix, handle) in handles.iter().enumerate() {
        let _ = handle.clone().tab_stop(ix == selected);
    }
}

/// The name if this build knows it, else `None`: a channel whose icon a newer client chose is
/// shown (and drawn) as the default until the person picks something.
fn known_icon(name: Option<&str>) -> Option<String> {
    name.filter(|name| icons::CHANNEL_ICONS.iter().any(|(known, _)| known == name)).map(str::to_owned)
}

fn known_color(theme: &Theme, name: Option<&str>) -> Option<String> {
    name.filter(|name| theme.channel_color(Some(name)).is_some()).map(str::to_owned)
}

/// The look as the dialog holds it: the icon name and the color name (`None` = the default of each).
type Look = (Option<String>, Option<String>);

/// What to send for a choice: only the parts that differ from what the dialog opened with, as
/// `SetChannelIcon` takes them (`Some(None)` = back to the default). `(None, None)`: nothing changed.
fn patch(original: &Look, icon: &Option<String>, color: &Option<String>) -> (Option<Option<String>>, Option<Option<String>>) {
    ((icon != &original.0).then(|| icon.clone()), (color != &original.1).then(|| color.clone()))
}

/// Pick the icon and color of a text channel. Opened with [`crate::DialogRequest::ChannelIcon`].
pub struct ChannelIconDialog {
    channel: ChannelId,
    /// `#name`, shown under the title.
    label: String,
    /// What the channel has now (as far as this build knows it): Save with no difference is a no-op.
    original: Look,
    icon: Option<String>,
    color: Option<String>,
    icon_focus: Vec<FocusHandle>,
    color_focus: Vec<FocusHandle>,
    error: Option<String>,
    busy: bool,
}

impl ChannelIconDialog {
    pub fn new(channel: ChannelId, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let s = store.read(cx);
        let found = s.channel(channel).map(|c| (format!("#{}", c.name), known_icon(c.icon.as_deref()), c.icon_color.clone()));
        let error = unavailable(s, channel);
        let (label, icon, color) = found.unwrap_or_default();
        let color = known_color(cx.theme(), color.as_deref());
        let icon_focus: Vec<_> = (0..1 + icons::CHANNEL_ICONS.len()).map(|_| cx.focus_handle()).collect();
        let color_focus: Vec<_> = (0..1 + cx.theme().channel_palette().len()).map(|_| cx.focus_handle()).collect();
        let this = Self {
            channel,
            label,
            original: (icon.clone(), color.clone()),
            icon,
            color,
            icon_focus,
            color_focus,
            error,
            busy: false,
        };
        set_tab_stops(&this.icon_focus, this.icon_index());
        set_tab_stops(&this.color_focus, this.color_index(cx.theme()));
        this
    }

    pub fn channel(&self) -> ChannelId {
        self.channel
    }
    /// The icon chosen so far (`None` = the default `#`).
    pub fn icon(&self) -> Option<&str> {
        self.icon.as_deref()
    }
    /// The color chosen so far (`None` = the default tone).
    pub fn color(&self) -> Option<&str> {
        self.color.as_deref()
    }
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
    pub fn is_busy(&self) -> bool {
        self.busy
    }

    /// The selected icon cell takes the focus when the dialog opens.
    pub fn initial_focus(&self, _: &App) -> FocusHandle {
        self.icon_focus[self.icon_index()].clone()
    }

    fn icon_index(&self) -> usize {
        icon_cells().iter().position(|(name, _)| *name == self.icon.as_deref()).unwrap_or(0)
    }

    fn color_index(&self, theme: &Theme) -> usize {
        color_cells(theme).iter().position(|(name, _)| *name == self.color.as_deref()).unwrap_or(0)
    }

    /// Choose by name (`None` = the default). A name this build doesn't know is ignored.
    pub fn pick(&mut self, icon: Option<&str>, color: Option<&str>, cx: &mut Context<Self>) {
        let theme = cx.theme().clone();
        if icon.is_none() || known_icon(icon).is_some() {
            self.icon = icon.map(str::to_owned);
        }
        if color.is_none() || known_color(&theme, color).is_some() {
            self.color = color.map(str::to_owned);
        }
        set_tab_stops(&self.icon_focus, self.icon_index());
        set_tab_stops(&self.color_focus, self.color_index(&theme));
        self.error = None;
        cx.notify();
    }

    fn select_icon(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some((name, _)) = icon_cells().get(ix) {
            self.pick(*name, self.color.clone().as_deref(), cx);
        }
    }

    fn select_color(&mut self, ix: usize, cx: &mut Context<Self>) {
        let theme = cx.theme().clone();
        if let Some((name, _)) = color_cells(&theme).get(ix) {
            self.pick(self.icon.clone().as_deref(), *name, cx);
        }
    }

    /// Send what changed; a choice that is what the dialog opened with sends nothing.
    pub fn submit(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let store = AppStore::global(cx);
        if let Some(why) = unavailable(store.read(cx), self.channel) {
            self.error = Some(why);
            cx.notify();
            return;
        }
        let (icon, color) = patch(&self.original, &self.icon, &self.color);
        if icon.is_none() && color.is_none() {
            close_dialog(cx);
            return;
        }
        let id = self.channel;
        let task = store.update(cx, |s, cx| s.set_channel_icon(id, icon, color, cx));
        self.busy = true;
        self.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match res {
                    Ok(()) => close_dialog(cx),
                    // An mlcd from before channel icons says so in its own words: say it plainly.
                    Err(e) if mlc_ui_state::is_unsupported(&e) => this.error = Some(UNSUPPORTED.to_owned()),
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The ring that marks the chosen cell and the focus ring inside it.
    fn cell(&self, theme: &Theme, selected: bool) -> gpui::Div {
        let c = &theme.colors;
        div()
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .border_2()
            .border_color(if selected { c.text } else { gpui::transparent_black() })
    }

    fn icon_cell(&self, ix: usize, (name, glyph): IconCell, tint: Option<Hsla>, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let c = &theme.colors;
        let selected = self.icon.as_deref() == name;
        let label = name.map_or_else(|| "Default (#)".to_owned(), humanize);
        let (hover, focus) = (c.hover, c.accent);
        self.cell(theme, selected)
            .id(("nav-channel-icon", ix))
            .track_focus(&self.icon_focus[ix])
            .role(gpui::Role::RadioButton)
            .aria_label(label.clone())
            .aria_toggled(selected.into())
            .size(px(CELL))
            .rounded(theme.metrics.radius_sm)
            .cursor_pointer()
            .text_color(tint.unwrap_or(c.text_muted))
            .hover(move |s| s.bg(hover))
            .focus_visible(move |s| s.shadow(vec![BoxShadow::new(px(0.), px(0.), focus).spread_radius(px(2.)).inset()]))
            .tooltip(Tooltip::text(label))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.select_icon(ix, cx);
                window.focus(&this.icon_focus[ix], cx);
            }))
            .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.modifiers.modified() {
                    return;
                }
                if let Some(next) = grid_step(ix, this.icon_focus.len(), COLUMNS, &ev.keystroke.key) {
                    this.select_icon(next, cx);
                    window.focus(&this.icon_focus[next], cx);
                    cx.stop_propagation();
                }
            }))
            .child(div().font_family(icons::FONT).text_size(px(22.)).line_height(px(22.)).child(glyph))
            .into_any_element()
    }

    fn swatch(&self, ix: usize, (name, color): (Option<&'static str>, Option<Hsla>), theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let c = &theme.colors;
        let selected = self.color.as_deref() == name;
        let label = name.map_or_else(|| "Default".to_owned(), humanize);
        let (hover, focus) = (c.hover, c.accent);
        let inner = match color {
            Some(color) => div().size(px(18.)).rounded_full().bg(color).into_any_element(),
            // "No color": the default tone, so a slashed circle rather than a swatch.
            None => div()
                .font_family(icons::FONT)
                .text_size(px(20.))
                .line_height(px(20.))
                .text_color(c.text_muted)
                .child(icons::PROHIBIT)
                .into_any_element(),
        };
        self.cell(theme, selected)
            .id(("nav-channel-color", ix))
            .track_focus(&self.color_focus[ix])
            .role(gpui::Role::RadioButton)
            .aria_label(label.clone())
            .aria_toggled(selected.into())
            .size(px(SWATCH))
            .rounded_full()
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .focus_visible(move |s| s.shadow(vec![BoxShadow::new(px(0.), px(0.), focus).spread_radius(px(2.)).inset()]))
            .tooltip(Tooltip::text(label))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.select_color(ix, cx);
                window.focus(&this.color_focus[ix], cx);
            }))
            .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.modifiers.modified() {
                    return;
                }
                // One row: only left, right, home and end move.
                let len = this.color_focus.len();
                if let Some(next) = grid_step(ix, len, len, &ev.keystroke.key) {
                    this.select_color(next, cx);
                    window.focus(&this.color_focus[next], cx);
                    cx.stop_propagation();
                }
            }))
            .child(inner)
            .into_any_element()
    }
}

/// A control with its label to the left (the label lines up with the control's first row).
fn labelled(label: &'static str, first_row: f32, theme: &Theme, control: AnyElement) -> AnyElement {
    div()
        .flex()
        .items_start()
        .gap(px(12.))
        .w_full()
        .min_w_0()
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .w(px(LABEL_WIDTH))
                .h(px(first_row))
                .text_size(theme.metrics.text_sm)
                .text_color(theme.colors.text_muted)
                .child(label),
        )
        .child(control)
        .into_any_element()
}

impl Render for ChannelIconDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let c = &t.colors;
        let tint = t.channel_color(self.color.as_deref());
        let glyph = icons::channel_icon(self.icon.as_deref());
        let described = format!(
            "{}, {}",
            self.icon.as_deref().map_or_else(|| "default icon".to_owned(), humanize),
            self.color.as_deref().map_or_else(|| "default color".to_owned(), str::to_lowercase)
        );
        let preview = div()
            .id("nav-channel-icon-preview")
            .role(gpui::Role::Image)
            .aria_label(format!("Preview: {described}"))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .w_full()
            .h(px(88.))
            .rounded(px(12.))
            .bg(c.background)
            .child(
                div()
                    .font_family(icons::FONT)
                    .text_size(px(56.))
                    .line_height(px(56.))
                    .text_color(tint.unwrap_or(c.text_muted))
                    .child(glyph),
            );
        let cells = icon_cells()
            .into_iter()
            .enumerate()
            .map(|(ix, cell)| self.icon_cell(ix, cell, tint, &t, cx))
            .collect::<Vec<_>>();
        // The grid is as wide as its ten columns (432 px). The 640 px dialog always has room for that at
        // the app's minimum window size; were it ever narrower the grid would wrap, and Up / Down, which
        // step by ten, would no longer match a visual row.
        let grid = div()
            .id("nav-channel-icon-grid")
            .role(gpui::Role::RadioGroup)
            .aria_label("Icon")
            .flex()
            .flex_wrap()
            .gap(px(GAP))
            .w(px(COLUMNS as f32 * CELL + (COLUMNS - 1) as f32 * GAP))
            .max_w_full()
            .min_w_0()
            .children(cells)
            .into_any_element();
        let swatches = color_cells(&t)
            .into_iter()
            .enumerate()
            .map(|(ix, cell)| self.swatch(ix, cell, &t, cx))
            .collect::<Vec<_>>();
        let colors = div()
            .id("nav-channel-color-row")
            .role(gpui::Role::RadioGroup)
            .aria_label("Color")
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(GAP))
            .min_w_0()
            .children(swatches)
            .into_any_element();
        Modal::new("nav-channel-icon-dialog")
            .title("Change channel icon")
            .icon(icons::SHAPES)
            .when(!self.label.is_empty(), |m| m.description(self.label.clone()))
            .on_close(|_, _, cx| close_dialog(cx))
            .on_confirm(cx.listener(|this, _, _, cx| this.submit(cx)))
            .child(preview)
            .child(labelled("Icon", CELL, &t, grid))
            .child(labelled("Color", SWATCH, &t, colors))
            .error(self.error.as_deref())
            .footer(footer("Save", self.busy, false, window, cx, Self::submit))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrows_move_inside_the_grid_and_stop_at_its_edges() {
        let step = |i, key| grid_step(i, 40, 10, key);
        assert_eq!(step(0, "right"), Some(1));
        assert_eq!(step(9, "right"), Some(10), "the end of a row goes on to the next one");
        assert_eq!(step(39, "right"), None, "nothing wraps");
        assert_eq!(step(0, "left"), None);
        assert_eq!(step(10, "left"), Some(9));
        assert_eq!(step(23, "up"), Some(13));
        assert_eq!(step(3, "up"), None);
        assert_eq!(step(23, "down"), Some(33));
        assert_eq!(step(35, "down"), None, "the last row has nothing below");
        assert_eq!((step(25, "home"), step(25, "end")), (Some(0), Some(39)));
        assert_eq!((step(0, "home"), step(39, "end")), (None, None), "already there");
        for key in ["enter", "space", "a", "tab", "escape", ""] {
            assert_eq!(step(5, key), None, "{key:?}");
        }
    }

    #[test]
    fn a_short_last_row_and_tiny_grids_are_handled() {
        // 12 cells in rows of 5: 0..5, 5..10, 10..12.
        assert_eq!(grid_step(8, 12, 5, "down"), Some(11), "no cell below column 3: the last one");
        assert_eq!(grid_step(6, 12, 5, "down"), Some(11));
        assert_eq!(grid_step(11, 12, 5, "down"), None);
        assert_eq!(grid_step(1, 12, 5, "down"), Some(6));
        assert_eq!(grid_step(11, 12, 5, "right"), None);
        // One row (the swatches): up and down do nothing.
        assert_eq!(grid_step(4, 10, 10, "up"), None);
        assert_eq!(grid_step(4, 10, 10, "down"), None);
        assert_eq!(grid_step(4, 10, 10, "right"), Some(5));
        // Degenerate input never panics.
        assert_eq!(grid_step(0, 0, 10, "right"), None);
        assert_eq!(grid_step(0, 1, 0, "down"), None);
    }

    #[test]
    fn cells_list_the_default_first_then_the_catalogs() {
        let cells = icon_cells();
        assert_eq!(cells.len(), 1 + icons::CHANNEL_ICONS.len());
        assert_eq!(cells[0], (None, icons::HASH), "the default `#` leads");
        assert_eq!(cells[1].0, Some("code"));
        assert_eq!(cells.len() % COLUMNS, 0, "the grid has no short last row");
        let theme = Theme::dark();
        let swatches = color_cells(&theme);
        assert_eq!(swatches[0], (None, None), "no color leads");
        assert_eq!(swatches.len(), 1 + theme.channel_palette().len());
        assert!(swatches[1..].iter().all(|(name, color)| name.is_some() && color.is_some()));
    }

    /// The picker draws the GUI's tables; mlcd accepts the protocol's catalogs. They must be the same
    /// names in the same order, or the picker would offer a name mlcd refuses (or hide one it takes).
    #[test]
    fn the_picker_offers_exactly_the_names_the_protocol_accepts() {
        let icon_names: Vec<_> = icons::CHANNEL_ICONS.iter().map(|(name, _)| *name).collect();
        assert_eq!(icon_names, mlc_protocol::appearance::CHANNEL_ICONS);
        for theme in [Theme::dark(), Theme::light()] {
            let color_names: Vec<_> = theme.channel_palette().iter().map(|(name, _)| *name).collect();
            assert_eq!(color_names, mlc_protocol::appearance::CHANNEL_COLORS);
        }
        // And what the protocol accepts, the GUI can draw (never the `#` fallback for a listed name).
        for name in mlc_protocol::appearance::CHANNEL_ICONS {
            assert_ne!(icons::channel_icon(Some(name)), icons::HASH, "{name}");
        }
    }

    #[test]
    fn save_sends_only_what_changed_since_the_dialog_opened() {
        let some = |s: &str| Some(s.to_owned());
        let opened: Look = (some("bug"), some("red"));
        // Nothing changed: nothing to send, however the choice was reached.
        assert_eq!(patch(&opened, &some("bug"), &some("red")), (None, None));
        // One part: the other is left out, so a change made elsewhere to it is not undone.
        assert_eq!(patch(&opened, &some("star"), &some("red")), (Some(some("star")), None));
        assert_eq!(patch(&opened, &some("bug"), &some("blue")), (None, Some(some("blue"))));
        // Back to a default is a reset, which is not the same as leaving the part out.
        assert_eq!(patch(&opened, &None, &some("red")), (Some(None), None));
        assert_eq!(patch(&opened, &some("bug"), &None), (None, Some(None)));
        assert_eq!(patch(&opened, &None, &None), (Some(None), Some(None)));
        // A channel whose icon this build can't draw opens as the default icon; changing only the color
        // leaves that icon out of the request, so the stored name survives.
        let future = known_icon(Some("an-icon-from-the-future"));
        assert_eq!(future, None);
        let opened: Look = (future.clone(), None);
        assert_eq!(patch(&opened, &future, &some("blue")), (None, Some(some("blue"))));
    }

    #[test]
    fn names_are_read_aloud_in_words() {
        assert_eq!(humanize("rocket-launch"), "Rocket launch");
        assert_eq!(humanize("bug"), "Bug");
        assert_eq!(humanize("terminal-window"), "Terminal window");
        assert_eq!(humanize(""), "");
    }

    #[test]
    fn unknown_names_read_as_the_default() {
        let theme = Theme::dark();
        assert_eq!(known_icon(Some("bug")).as_deref(), Some("bug"));
        assert_eq!(known_icon(Some("an-icon-from-the-future")), None);
        assert_eq!(known_icon(None), None);
        assert_eq!(known_color(&theme, Some("teal")).as_deref(), Some("teal"));
        assert_eq!(known_color(&theme, Some("ultraviolet")), None);
    }
}
