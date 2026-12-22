//! Shared list controls and navigation for variable-height forum cards.
//! One scroll child per result keeps the page-local scroll index exact.
use gpui::prelude::*;
use gpui::{
    AnchoredPositionMode, AnyElement, App, Bounds, Context, Entity, Focusable, FontWeight, KeyDownEvent, Pixels, Point, ScrollHandle, Window,
    anchored, deferred, div, point, px,
};
use mlc_ui_kit::{IconButton, Menu, TextInput, Tooltip, icons};
use mlc_ui_theme::ActiveTheme;
use std::ops::Range;

const PAGE_SIZE: usize = 16;

/// Open the selected row's context menu without taking focus from search.
pub(crate) fn context_key(ev: &KeyDownEvent) -> bool {
    let m = ev.keystroke.modifiers;
    !m.alt
        && !m.control
        && !m.platform
        && matches!(
            (m.shift, ev.keystroke.key.as_str()),
            (true, "f10") | (false, "contextmenu" | "menu")
        )
}

/// Where a keyboard-opened context menu opens (DECISIONS 169): under the row
/// (in window coordinates, as painted), at the sidebar's inset, kept inside
/// the list's viewport. Without a laid-out row, the viewport's centre.
pub(crate) fn menu_anchor(row: Option<Bounds<Pixels>>, viewport: Bounds<Pixels>) -> Point<Pixels> {
    row.map(|row| point(row.left() + px(28.), row.bottom().clamp(viewport.top(), viewport.bottom())))
        .unwrap_or_else(|| viewport.center())
}

/// [`menu_anchor`] for child `index` of a `track_scroll` container, whose
/// child bounds are laid out before the scroll offset applies.
pub(crate) fn scroll_anchor(scroll: &ScrollHandle, index: usize) -> Point<Pixels> {
    let dy = scroll.offset().y;
    let row = scroll.bounds_for_item(index).map(|row| Bounds {
        origin: point(row.origin.x, row.origin.y + dy),
        size: row.size,
    });
    menu_anchor(row, scroll.bounds())
}

/// Re-entering a room should reveal its chat even when another widget currently covers it.
pub(crate) fn open_room(store: &Entity<mlc_ui_state::AppStore>, room: mlc_protocol::Room, cx: &mut App) {
    store.update(cx, |s, cx| {
        let already_selected = s.selected_room == Some(room);
        s.select_room(Some(room), cx);
        if already_selected {
            cx.emit(mlc_ui_state::StoreEvent::SelectionChanged(Some(room)));
        }
    });
}

pub(crate) struct Page {
    pub selected: usize,
    pub scroll: ScrollHandle,
    len: usize,
}

impl Default for Page {
    fn default() -> Self {
        Self {
            selected: 0,
            scroll: ScrollHandle::new(),
            len: 0,
        }
    }
}

impl Page {
    pub fn reset(&mut self) {
        self.select(0);
    }

    pub fn sync(&mut self, len: usize) {
        self.len = len;
        if self.selected >= len && self.selected != 0 {
            self.select(len.saturating_sub(1));
        }
    }

    pub fn is_paged(&self) -> bool {
        self.len > PAGE_SIZE
    }

    pub fn range(&self) -> Range<usize> {
        let start = self.selected / PAGE_SIZE * PAGE_SIZE;
        start..(start + PAGE_SIZE).min(self.len)
    }

    pub fn select(&mut self, index: usize) {
        self.selected = index.min(self.len.saturating_sub(1));
        self.scroll.scroll_to_item(self.selected % PAGE_SIZE);
    }

    pub fn step(&mut self, delta: isize) {
        if self.len > 0 {
            self.select((self.selected as isize + delta).rem_euclid(self.len as isize) as usize);
        }
    }

    fn turn(&mut self, forward: bool) {
        let range = self.range();
        if forward && range.end < self.len {
            self.select(range.end);
        } else if !forward {
            self.select(range.start.saturating_sub(PAGE_SIZE));
        }
    }

    /// Leave text editing keys, Tab traversal and focused button actions alone.
    pub fn navigate(&mut self, ev: &KeyDownEvent, input: &Entity<TextInput>, w: &mut Window, cx: &mut App) -> bool {
        let m = ev.keystroke.modifiers;
        let key = ev.keystroke.key.as_str();
        if m.alt || m.shift {
            return false;
        }
        if crate::keys::secondary(&m) && key == "f" {
            input.focus_handle(cx).focus(w, cx);
            input.update(cx, |i, cx| i.select_all_text(cx));
            return true;
        }
        if !input.read(cx).is_focused(w) {
            return false;
        }
        self.navigate_list(ev)
    }

    pub fn navigate_list(&mut self, ev: &KeyDownEvent) -> bool {
        let m = ev.keystroke.modifiers;
        if m.alt || m.shift {
            return false;
        }
        match (m.control || m.platform, ev.keystroke.key.as_str()) {
            (false, "up") => self.step(-1),
            (false, "down") => self.step(1),
            (false, "pageup") => self.turn(false),
            (false, "pagedown") => self.turn(true),
            (true, "home") => self.reset(),
            (true, "end") => self.select(self.len.saturating_sub(1)),
            _ => return false,
        }
        true
    }

    pub fn footer<T: 'static>(
        &self,
        noun: &'static str,
        target: gpui::FocusHandle,
        focused: bool,
        page: fn(&mut T) -> &mut Page,
        cx: &Context<T>,
    ) -> AnyElement {
        let t = cx.theme();
        let range = self.range();
        let paged = self.is_paged();
        let count = if paged {
            format!("{}–{} of {}", range.start + 1, range.end, self.len)
        } else {
            format!("{} {noun}{}", self.len, if self.len == 1 { "" } else { "s" })
        };
        let button = |forward: bool| {
            let focus = target.clone();
            let (id, icon, tip, disabled) = if forward {
                ("list-next", icons::CHEVRON_RIGHT, "Next page (PgDn)", range.end == self.len)
            } else {
                ("list-prev", icons::CHEVRON_LEFT, "Previous page (PgUp)", range.start == 0)
            };
            IconButton::new(id, icon)
                .disabled(disabled)
                .tooltip(tip)
                .on_click(cx.listener(move |this, _, w, cx| {
                    page(this).turn(forward);
                    focus.focus(w, cx);
                    cx.notify();
                }))
        };
        div()
            .flex_none()
            .flex()
            .items_center()
            .h(px(36.))
            .gap(px(4.))
            .border_t_1()
            .border_color(t.colors.border)
            .text_size(t.metrics.text_xs)
            .text_color(t.colors.text_muted)
            .child(div().flex_none().font_weight(FontWeight::MEDIUM).child(count))
            .child(div().flex_1())
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(t.colors.text_faint)
                    .when(focused && self.len > 0, |d| {
                        d.flex()
                            .items_center()
                            .gap(px(4.))
                            .child(glyph(icons::UP, 14.))
                            .child(glyph(icons::DOWN, 14.))
                            .child("Enter to open")
                    })
                    .when(!focused, |d| d.child(format!("{} to search", crate::keys::label("secondary-f")))),
            )
            .when(paged, |d| d.child(button(false)).child(button(true)))
            .into_any_element()
    }
}

/// True when ⌥ composed a plain ASCII symbol, which a focused text field
/// must get. On macOS ⌥ is the compose key, and gpui reports the unmodified
/// key with the composed text in `key_char`. Some layouts type ASCII this way
/// (Spanish ⌥2 is `@`, ⌥3 is `#`). US ⌥ symbols (`£`, `ß`, `∂`) are not ASCII,
/// so ⌥1–4, ⌥S and ⌥D stay view keys there, in the search too (DECISIONS 135).
pub(crate) fn option_types_ascii(ev: &KeyDownEvent) -> bool {
    let k = &ev.keystroke;
    let mut chars = k.key_char.as_deref().unwrap_or_default().chars();
    k.modifiers.alt
        && k.key_char.as_deref() != Some(k.key.as_str())
        && matches!((chars.next(), chars.next()), (Some(c), None) if c.is_ascii_graphic())
}

/// ⌥1–4 pick the view and ⌥S cycles the sort. Ctrl, ⌘ and Shift combinations
/// are left alone. While the search field has focus (`editing`), so is an ⌥
/// key that composes an ASCII symbol ([`option_types_ascii`]): the field gets
/// that character.
pub(crate) fn filter_key<F: Copy, S: Copy>(
    ev: &KeyDownEvent,
    editing: bool,
    options: &[(&str, F); 4],
    filter: &mut F,
    sort: &mut S,
    next_sort: S,
) -> bool {
    let m = ev.keystroke.modifiers;
    if !m.alt || m.control || m.platform || m.shift || (editing && option_types_ascii(ev)) {
        return false;
    }
    match ev.keystroke.key.as_str() {
        "1" => *filter = options[0].1,
        "2" => *filter = options[1].1,
        "3" => *filter = options[2].1,
        "4" => *filter = options[3].1,
        "s" => *sort = next_sort,
        _ => return false,
    }
    true
}

pub(crate) fn glyph(icon: &'static str, size: f32) -> gpui::Div {
    div().flex_none().font_family(icons::FONT).text_size(px(size)).child(icon)
}

/// Compact, keyboard-accessible filter links, shared by navigation and the command palette.
/// Keep a single quiet surface for the current filter rather than outlining every option.
pub(crate) fn filter_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<gpui::SharedString>,
    active: bool,
    tip: impl Into<gpui::SharedString>,
    cx: &App,
) -> gpui::Stateful<gpui::Div> {
    let t = cx.theme();
    let c = &t.colors;
    let focus = c.accent;
    let hover = c.hover;
    let text = c.text;
    let label = label.into();
    div()
        .id(id)
        .focusable()
        .tab_stop(true)
        .role(gpui::Role::Button)
        .aria_label(label.clone())
        .aria_toggled(active.into())
        .tooltip(Tooltip::text(tip))
        .flex_none()
        .flex()
        .items_center()
        .h(px(26.))
        .px(px(8.))
        .rounded(t.metrics.radius_sm)
        .cursor_pointer()
        .text_size(t.metrics.text_xs)
        .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
        .text_color(if active { c.accent } else { c.text_muted })
        .when(active, |d| d.bg(c.accent_subtle))
        .when(!active, |d| d.hover(move |s| s.text_color(text).bg(hover)))
        .focus_visible(move |s| s.border_1().border_color(focus))
        .child(label)
}

/// Secondary list controls share a single viewport-aware menu.
pub(crate) fn options_menu(position: Point<Pixels>, menu: Menu, window: &Window) -> AnyElement {
    popup_menu(position, px(10.), menu.min_width(px(210.)), window)
}

/// `menu` at `position` (window coordinates, kept `margin` inside the window) over the dimmed window.
///
/// The window behind it is out of reach while the menu is open: the dim layer itself blocks nothing, so a backdrop
/// occludes the page. The wheel does not scroll the row away from under its menu, nothing behind lights up, and a click
/// beside the menu only closes it (`Menu::on_dismiss`).
pub(crate) fn popup_menu(position: Point<Pixels>, margin: Pixels, menu: Menu, window: &Window) -> AnyElement {
    let at = |position| anchored().position_mode(AnchoredPositionMode::Window).position(position);
    let size = window.viewport_size();
    let backdrop = div().occlude().w(size.width).h(size.height);
    div()
        .absolute()
        .child(mlc_ui_theme::frost(4, None))
        .child(deferred(at(Point::default()).child(backdrop)).priority(4))
        .child(deferred(at(position).snap_to_window_with_margin(margin).child(menu)).priority(5))
        .into_any_element()
}

pub(crate) fn search(input: &Entity<TextInput>, window: &Window, cx: &App) -> AnyElement {
    let editor = input.clone();
    mlc_ui_kit::panel::search(input, window, cx)
        .when(!input.read(cx).is_empty(), |d| {
            d.child(
                IconButton::new("clear-search", icons::CLOSE)
                    .tooltip("Clear search")
                    .on_click(move |_, w, cx| {
                        editor.update(cx, |i, cx| i.clear(cx));
                        editor.focus_handle(cx).focus(w, cx);
                    }),
            )
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pagination_controls_disappear_when_the_remaining_posts_fit() {
        let mut page = Page::default();
        assert!(!page.is_paged());
        page.sync(PAGE_SIZE + 1);
        assert!(page.is_paged());
        page.turn(true);
        assert_eq!(page.range(), PAGE_SIZE..PAGE_SIZE + 1);
        page.sync(PAGE_SIZE);
        assert!(!page.is_paged());
        assert_eq!(page.range(), 0..PAGE_SIZE);
        assert_eq!(page.selected, PAGE_SIZE - 1);
    }

    fn option(key: &str, key_char: Option<&str>) -> KeyDownEvent {
        KeyDownEvent {
            keystroke: gpui::Keystroke {
                modifiers: gpui::Modifiers { alt: true, ..Default::default() },
                key: key.into(),
                key_char: key_char.map(Into::into),
            },
            is_held: false,
            prefer_character_input: false,
        }
    }

    #[test]
    fn option_keys_that_type_ascii_reach_the_search_field() {
        let options = [("All", 0), ("Live", 1), ("Review", 2), ("Stopped", 3)];
        let run = |ev: KeyDownEvent, editing: bool| {
            let (mut filter, mut sort) = (0, false);
            (filter_key(&ev, editing, &options, &mut filter, &mut sort, true), filter, sort)
        };
        // US: ⌥2 composes "™", ⌥S "ß": still view and sort keys in the search
        // (DECISIONS 135), like a keystroke that reports no composed text.
        assert_eq!(run(option("2", Some("™")), true), (true, 1, false));
        assert_eq!(run(option("s", Some("ß")), true), (true, 0, true));
        assert_eq!(run(option("3", None), true), (true, 2, false));
        // Spanish: ⌥1–4 type "|", "@", "#", "~", which the search must get.
        // Without a focused field nothing is typed, so they stay view keys.
        for (ix, (key, ch)) in [("1", "|"), ("2", "@"), ("3", "#"), ("4", "~")].into_iter().enumerate() {
            assert!(option_types_ascii(&option(key, Some(ch))), "{key}");
            assert_eq!(run(option(key, Some(ch)), true), (false, 0, false), "{key}");
            assert_eq!(run(option(key, Some(ch)), false), (true, ix, false), "{key}");
        }
        assert!(!option_types_ascii(&option("d", Some("∂"))));
        assert!(!option_types_ascii(&option("2", Some("2"))));
    }

    #[test]
    fn keyboard_menus_open_under_the_row_inside_the_list() {
        let viewport = Bounds::new(point(px(100.), px(50.)), gpui::size(px(300.), px(400.)));
        let row = |top: f32| Some(Bounds::new(point(px(110.), px(top)), gpui::size(px(280.), px(40.))));
        assert_eq!(menu_anchor(row(60.), viewport), point(px(138.), px(100.)));
        // A row scrolled partly out of view keeps the menu inside the list.
        assert_eq!(menu_anchor(row(440.), viewport), point(px(138.), px(450.)));
        assert_eq!(menu_anchor(row(-30.), viewport), point(px(138.), px(50.)));
        assert_eq!(menu_anchor(None, viewport), viewport.center());
    }

    #[test]
    fn paging_wraps_and_clamps_after_removal() {
        let mut p = Page::default();
        p.step(-1);
        assert_eq!(p.range(), 0..0);
        p.sync(513);
        p.step(-1);
        assert_eq!(p.range(), 512..513);
        p.step(1);
        assert_eq!(p.range(), 0..16);
        p.turn(true);
        assert_eq!(p.selected, 16);
        p.turn(false);
        assert_eq!(p.selected, 0);
        p.select(512);
        p.sync(16);
        assert_eq!(p.selected, 15);
        p.sync(0);
        assert_eq!(p.range(), 0..0);
    }
}
