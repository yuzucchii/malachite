//! The one menu of a pane: what the "⋯" button of the header opens, and a secondary click on the header or a tab, and
//! Shift+F10. In this order:
//!
//! 1. the widget's buttons that have no place in the header (every one beyond [`BUTTONS`], and all of them when it is narrow),
//! 2. the widget's own groups ([`crate::WidgetControls::menu`]),
//! 3. the pane's own entries: fullscreen, a copy of the view, the header buttons, close.
//!
//! No entry opens another menu. The entries are read from the live widget on every render, so a check mark is never old.

use gpui::{Anchor, KeyDownEvent, Role, ScrollHandle, Toggled, point};

use super::header::control;
use super::*;
use crate::{MenuChoice, MenuGroup, WidgetAction, WidgetControls};

/// How many of a widget's actions are buttons.
pub(super) const BUTTONS: usize = 2;
/// An action button, and the "⋯" button.
const BUTTON_SIZE: f32 = 28.;
/// The gap after each of them.
const BUTTON_GAP: f32 = 4.;
/// The gap between the button and its menu, and the least room between the menu and the edge of the window.
const GAP: f32 = 4.;
const EDGE: f32 = 8.;
const PAD: f32 = 4.;
const ENTRY_PAD: f32 = 8.;
const MARK: f32 = 16.;
const MIN_WIDTH: f32 = 240.;
const MAX_WIDTH: f32 = 340.;

/// The open menu.
pub(super) struct PaneMenu {
    pub(super) pane: PaneId,
    /// Where it was asked for; `None`: under the "⋯" button.
    at: Option<Point<Pixels>>,
    focus: FocusHandle,
    return_focus: Option<FocusHandle>,
    /// Which entry the keyboard or the pointer is on.
    cursor: Option<usize>,
    scroll: ScrollHandle,
    _focus_out: gpui::Subscription,
}

/// What the header knows once it is laid out, for the menu drawn after it in the same frame.
#[derive(Clone, Copy, Default)]
pub(super) struct Placed {
    /// The widget's buttons are in the header.
    pub buttons: bool,
    /// Where the "⋯" button is.
    pub more: Option<gpui::Bounds<Pixels>>,
}

/// A line of the menu.
enum Line {
    /// A line between groups.
    Rule,
    Title(SharedString),
    Entry(MenuChoice),
}

fn entry(action: &WidgetAction) -> MenuChoice {
    MenuChoice {
        id: action.id.clone(),
        icon: Some(action.icon),
        label: action.label.clone(),
        keys: action.keys.clone(),
        chosen: None,
        disabled: action.disabled,
        danger: false,
        run: action.run.clone(),
    }
}

/// The groups of the menu in order. `buttons`: the first actions are in the header.
fn groups(controls: WidgetControls, buttons: bool, own: Vec<MenuChoice>) -> Vec<MenuGroup> {
    let hidden = controls.actions.iter().skip(if buttons { BUTTONS } else { 0 }).map(entry).collect();
    let mut all = vec![MenuGroup::new("", hidden)];
    all.extend(controls.menu);
    all.push(MenuGroup::new("", own));
    all.retain(|g| !g.items.is_empty());
    all
}

fn lines(groups: Vec<MenuGroup>) -> Vec<Line> {
    let mut lines = Vec::new();
    for group in groups {
        if !lines.is_empty() {
            lines.push(Line::Rule);
        }
        if !group.title.is_empty() {
            lines.push(Line::Title(group.title));
        }
        lines.extend(group.items.into_iter().map(Line::Entry));
    }
    lines
}

/// The filter that is on: the choice of the group "Show" when it is one, and not the first (which shows everything). In a
/// narrow header, where the context has no room, the "⋯" button is what says that something is not shown.
fn filter_on(controls: &WidgetControls) -> Option<SharedString> {
    let show = controls.menu.iter().find(|g| g.title == "Show")?;
    let mut chosen = show.items.iter().enumerate().filter(|(_, c)| c.chosen == Some(true));
    match (chosen.next(), chosen.next()) {
        (Some((ix, choice)), None) if ix > 0 => Some(choice.label.clone()),
        _ => None,
    }
}

/// The entry after `from` in a direction, past those that are off. `None` when every entry is off.
fn next(entries: &[MenuChoice], from: Option<usize>, down: bool) -> Option<usize> {
    let n = entries.len();
    let start = from.unwrap_or(if down { n.wrapping_sub(1) } else { 0 });
    (1..=n).map(|step| if down { (start + step) % n } else { (start + n - step) % n }).find(|&i| !entries[i].disabled)
}

impl Dock {
    /// What the widget shown in `pane` puts in its header.
    fn pane_controls(&self, pane: PaneId, cx: &App) -> WidgetControls {
        self.layout.pane(pane).and_then(|p| p.active_item()).map(|tab| tab.controls(cx)).unwrap_or_default()
    }

    /// The menu's groups as they are now.
    fn pane_menu_groups(&self, pane: PaneId, cx: &Context<Self>) -> Vec<MenuGroup> {
        let buttons = self.placed.borrow().get(&pane.0).is_some_and(|p| p.buttons);
        groups(self.pane_controls(pane, cx), buttons, self.pane_entries(pane, cx))
    }

    fn pane_menu_entries(&self, pane: PaneId, cx: &Context<Self>) -> Vec<MenuChoice> {
        self.pane_menu_groups(pane, cx).into_iter().flat_map(|g| g.items).collect()
    }

    /// The pane's own entries, the same for every widget.
    fn pane_entries(&self, pane: PaneId, cx: &Context<Self>) -> Vec<MenuChoice> {
        let Some(tabs) = self.layout.pane(pane) else { return Vec::new() };
        let Some(tab) = tabs.active_item() else { return Vec::new() };
        let id = tab.id();
        let act = |name: &'static str, icon, label: &'static str, run: fn(&mut Dock, PaneId, TabId, &mut Window, &mut Context<Dock>)| {
            let dock = cx.weak_entity();
            MenuChoice::act(name, icon, label, move |window, cx| {
                let _ = dock.update(cx, |dock, cx| run(dock, pane, id, window, cx));
            })
        };
        let maximized = self.maximized == Some(pane);
        let (icon, label) = if maximized { (ic::CORNERS_IN, "Exit fullscreen") } else { (ic::CORNERS_OUT, "Fullscreen") };
        let mut entries = vec![
            act("pane-menu-fullscreen", icon, label, |dock, pane, _, _, cx| dock.toggle_maximize(pane, cx)).keys(self.labels.fullscreen.clone()),
            act("pane-menu-duplicate", ic::COPY, "Duplicate view", |dock, _, tab, w, cx| {
                dock.duplicate_tab(tab, None, w, cx);
            }),
            act("pane-menu-beside", ic::SPLIT_H, "Duplicate beside", |dock, _, tab, w, cx| {
                dock.duplicate_tab(tab, Some(Direction::Right), w, cx);
            }),
            act("pane-menu-header", ic::SLIDERS, "Header buttons…", |dock, pane, _, w, cx| {
                dock.open_header_editor(pane, w, cx);
            }),
        ];
        if tab.closable(cx) {
            let close = act("pane-menu-close", ic::CLOSE, "Close view", |dock, _, tab, w, cx| {
                dock.close_tab(tab, w, cx);
            });
            entries.push(close.keys(self.labels.close.clone()));
        }
        if tabs.items.len() > 1 && tabs.items.iter().all(|t| t.closable(cx)) {
            entries.push(act("pane-menu-close-group", ic::LAYOUT, "Close all views here", |dock, pane, _, w, cx| dock.close_pane(pane, w, cx)));
        }
        entries
    }

    /// Opens the menu of `pane` at `at` (window coordinates), or under its "⋯" button. Returns false for a pane without a view.
    pub fn open_pane_menu(&mut self, pane: PaneId, at: Option<Point<Pixels>>, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.layout.pane(pane).is_none_or(|p| p.active_item().is_none()) {
            return false;
        }
        // One popover at a time.
        self.drop_launcher(window, cx);
        self.header_editor = None;
        let return_focus = self.pane_menu.take().and_then(|m| m.return_focus).or_else(|| window.focused(cx));
        let focus = cx.focus_handle();
        // Focus moved on (a shortcut): the menu has done its job.
        let focus_out = cx.on_focus_out(&focus, window, |this, _, _, cx| {
            this.pane_menu = None;
            cx.notify();
        });
        window.focus(&focus, cx);
        self.pane_menu = Some(PaneMenu { pane, at, focus, return_focus, cursor: None, scroll: ScrollHandle::new(), _focus_out: focus_out });
        cx.notify();
        true
    }

    /// Closes the menu (if open) and gives focus back to where it was.
    pub fn close_pane_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.pane_menu.take() else { return };
        match menu.return_focus {
            Some(handle) => window.focus(&handle, cx),
            None => self.focus_active(window, cx),
        }
        cx.notify();
    }

    /// The pane whose menu is open.
    pub fn pane_menu_pane(&self) -> Option<PaneId> {
        self.pane_menu.as_ref().map(|m| m.pane)
    }

    /// Closes the menu, then does what the entry says: with the focus back where it was, and with the dock free for it.
    fn choose(&mut self, entry: &MenuChoice, window: &mut Window, cx: &mut Context<Self>) {
        if entry.disabled {
            return;
        }
        self.close_pane_menu(window, cx);
        let run = entry.run.clone();
        window.defer(cx, move |window, cx| run(window, cx));
    }

    fn pane_menu_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some((pane, cursor)) = self.pane_menu.as_ref().map(|m| (m.pane, m.cursor)) else { return };
        let mods = ev.keystroke.modifiers;
        let key = ev.keystroke.key.as_str();
        if mods.modified() && !(key == "tab" && mods.shift) {
            // Shortcuts (Cmd+W closes the menu) go on to the key bindings.
            return;
        }
        let entries = self.pane_menu_entries(pane, cx);
        let to = match key {
            "escape" => {
                cx.stop_propagation();
                return self.close_pane_menu(window, cx);
            }
            "enter" | "space" => {
                cx.stop_propagation();
                if let Some(entry) = cursor.and_then(|i| entries.get(i)) {
                    self.choose(entry, window, cx);
                }
                return;
            }
            "up" => next(&entries, cursor, false),
            "tab" if mods.shift => next(&entries, cursor, false),
            "down" | "tab" => next(&entries, cursor, true),
            "home" => next(&entries, None, true),
            "end" => next(&entries, None, false),
            _ => return,
        };
        cx.stop_propagation();
        // The line it is on, titles and rules counted.
        let line = to.and_then(|to| {
            let all = lines(self.pane_menu_groups(pane, cx));
            all.iter().enumerate().filter(|(_, l)| matches!(l, Line::Entry(_))).nth(to).map(|(i, _)| i)
        });
        if let Some(menu) = &mut self.pane_menu {
            menu.cursor = to;
            match line {
                // The title of the first group too.
                Some(_) if to == Some(0) => menu.scroll.scroll_to_item(0),
                Some(line) => menu.scroll.scroll_to_item(line),
                None => {}
            }
        }
        cx.notify();
    }

    /// The widget's buttons in the header, at most [`BUTTONS`].
    pub(super) fn action_buttons(&self, pane: PaneId, actions: &[WidgetAction], t: &Theme) -> AnyElement {
        let c = &t.colors;
        let (selected, accent, text) = (c.selected, c.focus, c.text);
        let buttons = actions.iter().take(BUTTONS).map(|action| {
            let tip = match &action.keys {
                Some(keys) => SharedString::from(format!("{} · {keys}", action.label)),
                None => action.label.clone(),
            };
            let (id, run, disabled) = (action.id.clone(), action.run.clone(), action.disabled);
            div()
                .id(gpui::ElementId::Name(format!("pane-action-{}-{id}", pane.0).into()))
                .debug_selector(move || id.to_string())
                .role(Role::Button)
                .aria_label(action.label.clone())
                .aria_disabled(disabled)
                .when(action.selected, |d| d.aria_toggled(Toggled::True).bg(c.accent_subtle))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .size(px(BUTTON_SIZE))
                .rounded(t.metrics.radius_sm)
                .text_color(if action.selected { text } else { c.text_muted })
                .child(glyph(action.icon, 16.))
                .tooltip(move |_, cx| cx.new(|_| DockTip(tip.clone())).into())
                .when(disabled, |d| d.opacity(0.45))
                .when(!disabled, |d| {
                    d.focusable()
                        .tab_stop(true)
                        .cursor_pointer()
                        .hover(move |s| s.bg(selected).text_color(text))
                        .focus_visible(move |s| s.bg(selected).text_color(text).border_1().border_color(accent))
                        // Not through the dock: what it does may use the dock.
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            run(window, cx);
                        })
                })
        });
        control(div().flex().items_center().gap(px(BUTTON_GAP)).pr(px(BUTTON_GAP)).children(buttons)).into_any_element()
    }

    /// The "⋯" button.
    pub(super) fn more_button(&self, pane: PaneId, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let c = &t.colors;
        let (selected, accent, text) = (c.selected, c.focus, c.text);
        let open = self.pane_menu.as_ref().is_some_and(|m| m.pane == pane);
        let placed = self.placed.clone();
        let filter = filter_on(&self.pane_controls(pane, cx));
        let label: SharedString = filter.as_ref().map_or_else(|| "Options".into(), |f| format!("Options · showing: {f}").into());
        let button = div()
            .id(("pane-more", pane.0))
            .debug_selector(move || format!("dock-more:{}", pane.0))
            .role(Role::Button)
            .aria_label(label.clone())
            .aria_expanded(open)
            .focusable()
            .tab_stop(true)
            .relative()
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .size(px(BUTTON_SIZE))
            .rounded(t.metrics.radius_sm)
            .text_color(if open { text } else { c.text_muted })
            .when(open, |d| d.bg(selected))
            .cursor_pointer()
            .hover(move |s| s.bg(selected).text_color(text))
            .focus_visible(move |s| s.bg(selected).text_color(text).border_1().border_color(accent))
            .child(glyph(ic::MORE, 18.))
            .when(filter.is_some(), |d| {
                let dot = div().debug_selector(move || format!("dock-filtered:{}", pane.0)).absolute().top(px(4.)).right(px(4.));
                d.child(dot.size(px(6.)).rounded_full().bg(accent))
            })
            .child(
                gpui::canvas(
                    move |bounds, _, _| {
                        placed.borrow_mut().entry(pane.0).or_default().more = Some(bounds);
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .when(!open, |d| d.tooltip(move |_, cx| cx.new(|_| DockTip(label.clone())).into()))
            .on_click(cx.listener(move |this, ev: &gpui::ClickEvent, window, cx| {
                cx.stop_propagation();
                this.open_pane_menu(pane, None, window, cx);
                // With the keyboard the first entry is ready.
                if ev.is_keyboard() {
                    let first = next(&this.pane_menu_entries(pane, cx), None, true);
                    if let Some(menu) = &mut this.pane_menu {
                        menu.cursor = first;
                    }
                }
            }));
        control(button).pr(px(BUTTON_GAP)).into_any_element()
    }

    /// The menu over the page. Drawn after the header is laid out: its place and its first entries depend on the header's width.
    pub(super) fn pane_menu_layer(&self, cx: &mut Context<Self>) -> AnyElement {
        let dock = cx.entity();
        div()
            .absolute()
            .size_full()
            .child(gpui::container_query(move |_, window, cx| dock.update(cx, |dock, cx| dock.render_pane_menu(window, cx))))
            .into_any_element()
    }

    fn render_pane_menu(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(menu) = &self.pane_menu else { return gpui::Empty.into_any_element() };
        let t = cx.theme().clone();
        let c = &t.colors;
        let pane = menu.pane;
        let viewport = window.viewport_size();
        // Under the button, its right edges in line; else where it was asked for.
        let button = self.placed.borrow().get(&pane.0).and_then(|p| p.more);
        let (at, anchor) = match (menu.at, button) {
            (Some(at), _) => (at, Anchor::TopLeft),
            (None, Some(b)) => (point(b.right(), b.bottom() + px(GAP)), Anchor::TopRight),
            (None, None) => (self.header_anchor(pane), Anchor::TopLeft),
        };
        // Down to the edge of the window; at least a few entries, for which it moves up.
        let room = (viewport.height - at.y - px(EDGE)).max(px(240.)).min(viewport.height - px(2. * EDGE));
        let width = px(MAX_WIDTH).min(viewport.width - px(2. * EDGE));
        let mut index = 0;
        let mut rows: Vec<AnyElement> = Vec::new();
        for line in lines(self.pane_menu_groups(pane, cx)) {
            rows.push(match line {
                Line::Rule => div().flex_none().h(px(1.)).my(px(PAD)).mx(px(ENTRY_PAD)).bg(c.border).into_any_element(),
                Line::Title(title) => div()
                    .flex_none()
                    .px(px(ENTRY_PAD))
                    .pt(px(6.))
                    .pb(px(2.))
                    .text_size(t.metrics.text_xs)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c.text_muted)
                    .child(title)
                    .into_any_element(),
                Line::Entry(entry) => {
                    index += 1;
                    self.pane_menu_row(index - 1, entry, menu.cursor == Some(index - 1), &t, cx)
                }
            });
        }
        let panel = div()
            .id(("pane-menu", pane.0))
            .debug_selector(|| "pane-menu".to_string())
            .role(Role::Menu)
            .aria_label("Options")
            .key_context("ContextMenu")
            .occlude()
            .track_focus(&menu.focus)
            .capture_key_down(cx.listener(Self::pane_menu_key))
            .on_mouse_down_out(cx.listener(|this, _, window, cx| this.close_pane_menu(window, cx)))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .flex()
            .flex_col()
            .min_w(px(MIN_WIDTH).min(width))
            .max_w(width)
            .rounded(t.metrics.radius)
            .border_1()
            .border_color(c.border_strong)
            .bg(c.surface)
            .shadow_lg()
            .font(t.ui_font())
            .font_weight(FontWeight::NORMAL)
            .text_size(t.metrics.text_base)
            .text_color(c.text)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .max_h(room - px(2.))
                    .p(px(PAD))
                    .scroll_y("pane-menu-entries")
                    .scrollbar(c.scrollbar)
                    .track_scroll(&menu.scroll)
                    .children(rows),
            );
        div()
            .child(mlc_ui_theme::backdrop(7, None))
            .child(deferred(anchored().position(at).anchor(anchor).snap_to_window_with_margin(px(EDGE)).child(panel)).priority(8))
            .into_any_element()
    }

    fn pane_menu_row(&self, ix: usize, entry: MenuChoice, on: bool, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let c = &t.colors;
        let id = entry.id.clone();
        let mark = match entry.chosen {
            Some(true) => Some(glyph(ic::CHECK, 15.).text_color(c.accent)),
            Some(false) => None,
            None => entry.icon.map(|icon| glyph(icon, 16.).text_color(if entry.danger { c.danger } else { c.text_muted })),
        };
        let (label, keys, disabled) = (entry.label.clone(), entry.keys.clone(), entry.disabled);
        div()
            .id(("pane-menu-entry", ix))
            .debug_selector(move || id.to_string())
            .role(if entry.chosen.is_some() { Role::MenuItemCheckBox } else { Role::MenuItem })
            .aria_label(label.clone())
            .aria_disabled(disabled)
            .when_some(entry.chosen, |d, chosen| d.aria_toggled(Toggled::from(chosen)))
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .h(t.metrics.text_base + px(17.))
            .px(px(ENTRY_PAD))
            .rounded(t.metrics.radius_sm)
            .when(entry.danger, |d| d.text_color(c.danger))
            .when(on, |d| d.aria_active_descendant().bg(if entry.danger { c.danger.opacity(0.12) } else { c.selected }))
            .when(disabled, |d| d.opacity(0.45))
            .child(div().flex_none().flex().justify_center().w(px(MARK)).children(mark))
            .child(div().flex_1().min_w_0().truncate().child(label))
            .when_some(keys, |d, keys| d.child(div().flex_none().pl(px(12.)).text_size(t.metrics.text_xs).text_color(c.text_muted).child(keys)))
            .on_mouse_move(cx.listener(move |this, _: &gpui::MouseMoveEvent, _, cx| {
                if let Some(menu) = &mut this.pane_menu
                    && !disabled
                    && menu.cursor != Some(ix)
                {
                    menu.cursor = Some(ix);
                    cx.notify();
                }
            }))
            .when(!disabled, |d| {
                d.cursor_pointer().on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.choose(&entry, window, cx);
                }))
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn act(id: &'static str) -> MenuChoice {
        MenuChoice::act(id, ic::MORE, id, |_, _| {})
    }

    fn three_actions() -> WidgetControls {
        WidgetControls {
            context: None,
            actions: ["search", "new", "third"].map(|id| WidgetAction::new(id, ic::MORE, id, |_, _| {})).into(),
            menu: vec![MenuGroup::new("View", vec![act("list")]), MenuGroup::new("Show", Vec::new())],
        }
    }

    fn ids(buttons: bool) -> Vec<String> {
        groups(three_actions(), buttons, vec![act("close")]).into_iter().flat_map(|g| g.items).map(|e| e.id.to_string()).collect()
    }

    #[test]
    fn what_has_no_button_comes_first_and_the_pane_last() {
        assert_eq!(ids(true), ["third", "list", "close"]);
        assert_eq!(ids(false), ["search", "new", "third", "list", "close"]);
    }

    #[test]
    fn empty_groups_leave_neither_a_title_nor_a_rule() {
        let all = lines(groups(three_actions(), true, vec![act("close")]));
        let kinds: Vec<&str> = all
            .iter()
            .map(|l| match l {
                Line::Rule => "-",
                Line::Title(t) => t.as_ref(),
                Line::Entry(e) => e.id.as_ref(),
            })
            .collect();
        assert_eq!(kinds, ["third", "-", "View", "list", "-", "close"]);
    }

    #[test]
    fn a_filter_is_the_one_choice_that_is_not_the_first() {
        let show = |chosen: [bool; 3]| WidgetControls {
            menu: vec![MenuGroup::new("Show", chosen.iter().zip(["All", "Live", "Fired"]).map(|(on, name)| MenuChoice::choose(name, name, *on, |_, _| {})).collect())],
            ..Default::default()
        };
        assert_eq!(filter_on(&show([true, false, false])), None);
        assert_eq!(filter_on(&show([false, true, false])).as_deref(), Some("Live"));
        assert_eq!(filter_on(&show([false, true, true])), None, "switches are not a filter");
        assert_eq!(filter_on(&three_actions()), None);
    }

    #[test]
    fn the_keyboard_skips_what_is_off_and_wraps() {
        let entries = [act("a").disabled(true), act("b"), act("c")];
        assert_eq!(next(&entries, None, true), Some(1));
        assert_eq!(next(&entries, None, false), Some(2));
        assert_eq!(next(&entries, Some(2), true), Some(1));
        assert_eq!(next(&entries, Some(1), false), Some(2));
        assert_eq!(next(&entries[..1], None, true), None);
        assert_eq!(next(&[], None, true), None);
    }
}
