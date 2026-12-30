//! The pane header: one row (grip, tab strip or title, then the buttons of
//! [`PaneHeaderPrefs`] in the person's order) whose controls collapse by priority, so that nothing ever
//! overlaps or is clipped at any pane width.
//!
//! ```text
//! ⠿ icon Title ⌄  context                 [action] [action]  ⋯   ⛶ ✕
//! ```
//!
//! What the widget puts there is its [`crate::WidgetControls`]: the quiet context beside the title, at most two buttons, and
//! the one menu behind "⋯" (`pane_menu.rs`). (A widget may still draw a `toolbar` of its own there.) The context gives way
//! before the title does.
//!
//! **Collapse order** (first to go first): the four direction arrows together (as before they also go
//! when the pane is narrower than [`ARROWS_MIN_PANE`] or while a drag is out), the widget's own toolbar, its two buttons
//! (they become the first entries of the menu), "⋯" if the widget has nothing in the menu (else it never goes),
//! the drag grip, the "Open view" caret, then the fullscreen button. The tab strip or title always
//! keeps at least [`TITLE_FLOOR`] px (and [`TITLE_MIN`] px as long as anything but the fullscreen and
//! close buttons is left to give up); the close button is never dropped for width, with one exception:
//! while the widget is fullscreen the way back stays and the close button goes instead
//! ([`plan_maximized`]). A header that hides its close button still closes through the tab menu, middle
//! click, Delete on a tab and the shortcut.
//!
//! The decision is made in [`HeaderRow::prepaint`], when the row's final width is known, from the
//! controls' real widths (a widget's toolbar is whatever size the widget made it): no frame is ever
//! drawn with a stale plan, and the pure rule ([`plan`]) is unit-tested.

use gpui::{
    AvailableSpace, Bounds, Element, ElementId, GlobalElementId, InspectorElementId, LayoutId, Style, point, size,
};

use super::arrange_ui::{ARROW_SIZE, ARROWS_MIN_PANE};
use super::pane_menu::Placed;
use super::*;
use crate::dock::header_prefs::{HeaderButton, PaneHeaderPrefs};

/// Room kept free at the left and the right end of the row.
pub(super) const ROW_PAD: (f32, f32) = (10., 6.);
/// What the title or tab strip is given before the optional controls start to go.
pub(super) const TITLE_MIN: f32 = 96.;
/// What it keeps no matter what, short of the close button (or of the way back from fullscreen).
pub(super) const TITLE_FLOOR: f32 = 56.;
/// The grip's box (the dots are 7 px wide): the row's padding is on its left, the gap to the title in it.
pub(super) const GRIP_SLOT: f32 = 12.;
/// An arrow button and the gap after it.
pub(super) const ARROW_SLOT: f32 = ARROW_SIZE + 2.;
/// The fullscreen button.
pub(super) const FULLSCREEN_SIZE: f32 = 28.;
const FULLSCREEN_SLOT: f32 = FULLSCREEN_SIZE + 4.;
const CLOSE_GAP: f32 = 4.;

/// One place in the row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Slot {
    Grip,
    /// The tab strip or the title, with the empty part of the header: takes what the controls leave.
    Title,
    Button(HeaderButton),
    /// The widget's two buttons, at the place of [`HeaderButton::WidgetTools`].
    Actions,
    /// The "⋯" button after them. `keep`: the widget has something in the menu, so the button never goes.
    More { keep: bool },
}

/// The groups the collapse works on, in the order they go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Arrows,
    Tools,
    Actions,
    More,
    Grip,
    OpenView,
    Fullscreen,
}

/// The group a slot belongs to: `None` for the title, the close button and a "⋯" that is needed, which [`plan`] never drops.
fn class_of(slot: Slot) -> Option<Class> {
    match slot {
        Slot::Grip => Some(Class::Grip),
        Slot::Title | Slot::More { keep: true } => None,
        Slot::More { keep: false } => Some(Class::More),
        Slot::Actions => Some(Class::Actions),
        Slot::Button(b) if b.is_arrow() => Some(Class::Arrows),
        Slot::Button(HeaderButton::WidgetTools) => Some(Class::Tools),
        Slot::Button(HeaderButton::OpenView) => Some(Class::OpenView),
        Slot::Button(HeaderButton::Fullscreen) => Some(Class::Fullscreen),
        Slot::Button(_) => None,
    }
}

/// Which of `items` (slot, natural width in px) a header of `width` px shows. See the module docs for
/// the order. `arrows_allowed` is false while a drag is out.
pub(super) fn plan(items: &[(Slot, f32)], width: f32, arrows_allowed: bool) -> Vec<bool> {
    let mut shown: Vec<bool> = items
        .iter()
        .map(|(slot, _)| class_of(*slot) != Some(Class::Arrows) || (arrows_allowed && width >= ARROWS_MIN_PANE))
        .collect();
    let left = |shown: &[bool]| {
        let taken: f32 = items.iter().zip(shown).filter(|((slot, _), on)| **on && *slot != Slot::Title).map(|((_, w), _)| *w).sum();
        width - ROW_PAD.0 - ROW_PAD.1 - taken
    };
    let drop = |shown: &mut Vec<bool>, class: Class| {
        for ((slot, _), on) in items.iter().zip(shown.iter_mut()) {
            if class_of(*slot) == Some(class) {
                *on = false;
            }
        }
    };
    for class in [Class::Arrows, Class::Tools, Class::Actions, Class::More, Class::Grip, Class::OpenView] {
        if left(&shown) >= TITLE_MIN {
            return shown;
        }
        drop(&mut shown, class);
    }
    if left(&shown) < TITLE_FLOOR {
        drop(&mut shown, Class::Fullscreen);
    }
    shown
}

/// [`plan`] for a pane that fills the dock: its fullscreen button is the way back, so it always shows.
/// Where the width has no room for it beside the close button, the close button goes instead.
fn plan_maximized(items: &[(Slot, f32)], width: f32, arrows_allowed: bool) -> Vec<bool> {
    let mut shown = plan(items, width, arrows_allowed);
    let exit = items.iter().position(|(slot, _)| *slot == Slot::Button(HeaderButton::Fullscreen));
    if let Some(exit) = exit.filter(|&ix| !shown[ix]) {
        shown[exit] = true;
        if let Some(close) = items.iter().position(|(slot, _)| *slot == Slot::Button(HeaderButton::Close)) {
            shown[close] = false;
        }
    }
    shown
}

/// The row: laid out by hand when its width is known. Items are in display order.
pub(super) struct HeaderRow {
    pane: PaneId,
    /// Where it writes what the pane's menu needs to know (see [`Placed`]).
    placed: std::rc::Rc<std::cell::RefCell<std::collections::HashMap<u64, Placed>>>,
    items: Vec<(Slot, AnyElement)>,
    arrows_allowed: bool,
    maximized: bool,
}

impl Element for HeaderRow {
    type RequestLayoutState = ();
    /// The indices of the items that were laid out (the others are not painted).
    type PrepaintState = Vec<usize>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        // Fills what the header gives it; the children are measured and placed in `prepaint`.
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        style.flex_grow = 1.;
        style.min_size.width = px(0.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Vec<usize> {
        let height = AvailableSpace::Definite(bounds.size.height);
        let natural: Vec<f32> = self
            .items
            .iter_mut()
            .map(|(slot, el)| match slot {
                Slot::Title => 0.,
                _ => f32::from(el.layout_as_root(size(AvailableSpace::MaxContent, height), window, cx).width),
            })
            .collect();
        let spec: Vec<(Slot, f32)> = self.items.iter().zip(&natural).map(|((slot, _), w)| (*slot, *w)).collect();
        let width = f32::from(bounds.size.width);
        let plan = if self.maximized { plan_maximized } else { plan };
        let shown = plan(&spec, width, self.arrows_allowed);
        let buttons = spec.iter().zip(&shown).any(|((slot, _), on)| *on && *slot == Slot::Actions);
        self.placed.borrow_mut().insert(self.pane.0, Placed { buttons, more: None });
        let taken: f32 = spec.iter().zip(&shown).filter(|((slot, _), on)| **on && *slot != Slot::Title).map(|((_, w), _)| *w).sum();
        let title = (width - ROW_PAD.0 - ROW_PAD.1 - taken).max(0.);
        let mut x = bounds.origin.x + px(ROW_PAD.0);
        let mut placed = Vec::new();
        for (i, (slot, el)) in self.items.iter_mut().enumerate() {
            if !shown[i] {
                continue;
            }
            let w = if *slot == Slot::Title {
                el.layout_as_root(size(AvailableSpace::Definite(px(title)), height), window, cx);
                title
            } else {
                natural[i]
            };
            el.prepaint_at(point(x, bounds.origin.y), window, cx);
            x += px(w);
            placed.push(i);
        }
        placed
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        placed: &mut Vec<usize>,
        window: &mut Window,
        cx: &mut App,
    ) {
        for &i in placed.iter() {
            self.items[i].1.paint(window, cx);
        }
    }
}

/// Shift+F10 or the Menu key, without other modifiers: the context menu of the focused element (the
/// same keys as the app's menus).
pub(super) fn is_context_key(ev: &gpui::KeyDownEvent) -> bool {
    let m = ev.keystroke.modifiers;
    !m.alt
        && !m.control
        && !m.platform
        && !m.function
        && matches!((m.shift, ev.keystroke.key.as_str()), (true, "f10") | (false, "contextmenu" | "menu"))
}

/// A control inside the header: it must not start a drag of the header.
pub(super) fn control(el: impl IntoElement) -> gpui::Div {
    div().flex().flex_none().items_center().h_full().on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()).child(el)
}

impl HeaderButton {
    /// The glyph in editors and the preview. (The real header draws the grip's dots itself.)
    pub fn icon(self) -> &'static str {
        match self {
            HeaderButton::DragGrip => ic::DOTS_SIX_VERTICAL,
            HeaderButton::MoveLeft => ic::CHEVRON_LEFT,
            HeaderButton::MoveUp => ic::CARET_UP,
            HeaderButton::MoveDown => ic::CARET_DOWN,
            HeaderButton::MoveRight => ic::CHEVRON_RIGHT,
            HeaderButton::WidgetTools => ic::WRENCH,
            HeaderButton::OpenView => ic::CARET_DOWN,
            HeaderButton::Fullscreen => ic::CORNERS_OUT,
            HeaderButton::Close => ic::CLOSE,
        }
    }
}

/// What `render_pane` hands the header: clones of the handles of the pane's [`TabStrip`] state (so
/// no borrow of the state outlives the call) and how the pane is shown.
#[derive(Clone)]
pub(super) struct HeaderInput {
    pub scroll: gpui::ScrollHandle,
    pub bar: FocusHandle,
    pub selection: FocusHandle,
    pub fullscreen: FocusHandle,
    /// Several views share a pane and are shown as one switcher (not a strip of tabs).
    pub compact: bool,
    pub is_active_pane: bool,
}

impl Dock {
    /// How every header looks (buttons, order, double-click).
    pub fn header_prefs(&self) -> &PaneHeaderPrefs {
        &self.header
    }

    /// Applies new header preferences (the app loads them, or the person changed them in Settings).
    /// They are not part of a saved layout, and no event is emitted: whoever sets them knows.
    pub fn set_header_prefs(&mut self, prefs: PaneHeaderPrefs, cx: &mut Context<Self>) {
        let prefs = prefs.normalized();
        if self.header != prefs {
            self.header = prefs;
            cx.notify();
        }
    }

    /// An edit made in the dock's own editor: applied at once and announced as
    /// [`DockEvent::HeaderPrefsChanged`] so the app can save it.
    pub(super) fn edit_header_prefs(&mut self, edit: impl FnOnce(&mut PaneHeaderPrefs) -> bool, cx: &mut Context<Self>) {
        let mut next = self.header.clone();
        if !edit(&mut next) {
            return;
        }
        self.header = next.normalized();
        cx.emit(DockEvent::HeaderPrefsChanged(self.header.clone()));
        cx.notify();
    }

    /// Secondary click on a header away from a tab: the pane's menu; an empty pane has none, so it opens the editor.
    fn header_menu(&mut self, pane: PaneId, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.layout.pane(pane).map(|p| p.active) else { return };
        self.activate_at(pane, ix, window, cx);
        if !self.open_pane_menu(pane, Some(position), window, cx) {
            self.open_header_editor(pane, window, cx);
        }
    }

    /// Where a menu opened from the keyboard on the header of `pane` goes: just under its left end.
    pub(super) fn header_anchor(&self, pane: PaneId) -> Point<Pixels> {
        match self.header_bounds.borrow().get(&pane.0) {
            Some(b) => point(b.left() + px(16.), b.bottom() + px(2.)),
            None => point(px(16.), px(TAB_BAR_HEIGHT)),
        }
    }

    /// The header of `pane`: grip, tab strip or title, and the buttons in the person's order.
    pub(super) fn render_header(
        &self,
        pane: &TabsNode<Tab>,
        handles: HeaderInput,
        t: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let HeaderInput { compact, is_active_pane, .. } = handles;
        let pane_id = pane.id;
        let dock_id = cx.entity_id();
        let c = &t.colors;
        let prefs = &self.header;
        let maximized = self.maximized == Some(pane_id);
        let active_title = pane.active_item().map(|tab| tab.title(cx));
        let title_text = active_title.clone().unwrap_or_default();
        // A single view or a collapsed group uses its title as the switcher; two or more views
        // that fit are a real strip with the "Open view" caret after it.
        let heading = compact || pane.items.len() == 1;
        let strip_mode = !compact && pane.items.len() >= 2;
        let close_shown = prefs.is_visible(HeaderButton::Close);
        let controls = pane.active_item().map(|tab| tab.controls(cx)).unwrap_or_default();
        let has_menu = !controls.actions.is_empty() || controls.menu.iter().any(|g| !g.items.is_empty());

        // A row of tabs that does not fit pans, also with a vertical wheel (`wheel_pans`), as people expect of one.
        let mut tabs_row = div()
            .debug_selector(move || format!("dock-tabs:{}", pane_id.0))
            .flex()
            .w_full()
            .min_w_0()
            .h_full()
            .items_center()
            .gap(px(2.))
            .scroll_x(("tabs", pane_id.0))
            .wheel_pans()
            .track_scroll(&handles.scroll)
            .role(gpui::Role::TabList)
            .aria_label("Views");
        for (ix, tab) in pane.items.iter().enumerate() {
            if compact && ix != pane.active {
                continue;
            }
            let focus = (ix == pane.active).then_some(&handles.selection);
            tabs_row = tabs_row.child(self.render_tab(
                pane_id,
                ix,
                tab,
                focus,
                is_active_pane,
                pane.items.len() == 1,
                compact,
                close_shown,
                t,
                cx,
            ));
        }
        // The whole header is the handle of the pane (see `tab_bar`); a double-click on its empty
        // part fills the dock or puts the widget back when the person asked for that.
        let drop_area = div()
            .id(("tab-drop", pane_id.0))
            .debug_selector(move || format!("dock-header:{}", pane_id.0))
            .flex_1()
            .h_full()
            .min_w(px(2.))
            .overflow_hidden()
            .flex()
            .items_center()
            .children(controls.context.clone().map(|context| {
                let tip = context.clone();
                div()
                    .id(("pane-context", pane_id.0))
                    .debug_selector(move || format!("dock-context:{}", pane_id.0))
                    .min_w_0()
                    .px(px(6.))
                    .truncate()
                    .text_size(t.metrics.text_sm)
                    .text_color(c.text_muted)
                    .tooltip(move |_, cx| cx.new(|_| DockTip(tip.clone())).into())
                    .child(context)
            }))
            .on_click(cx.listener(move |this, ev: &gpui::ClickEvent, _, cx| {
                if ev.click_count() >= 2 && this.header.double_click_fullscreen {
                    this.toggle_maximize(pane_id, cx);
                }
            }));
        let mut items: Vec<(Slot, AnyElement)> = Vec::new();
        if prefs.is_visible(HeaderButton::DragGrip) {
            items.push((Slot::Grip, self.grip_slot(pane_id, t)));
        }
        items.push((Slot::Title, tabs_row.child(drop_area).into_any_element()));

        let menu_open = self.add_menu.as_ref().is_some_and(|m| m.pane == pane_id);
        let arrows_allowed = !cx.has_active_drag();
        let header_close = pane.active_item().filter(|tab| heading && tab.closable(cx));
        for (button, visible) in prefs.right() {
            // The menu stays when the person hides the widget's buttons: they are in it then.
            if button == HeaderButton::WidgetTools && !visible && has_menu {
                items.push((Slot::More { keep: true }, self.more_button(pane_id, t, cx)));
            }
            // A pane that fills the dock always shows the way back, whatever was hidden: it may have been
            // entered with the shortcut, the palette or a double-click.
            if !visible && !(button == HeaderButton::Fullscreen && maximized) {
                continue;
            }
            let slot = Slot::Button(button);
            match button {
                b if b.is_arrow() => {
                    if let (true, Some(d)) = (arrows_allowed, b.arrow()) {
                        items.push((slot, self.arrow_button(pane_id, d, &title_text, cx)));
                    }
                }
                HeaderButton::WidgetTools => {
                    // Fetched from the live widget every frame: the dock never keeps it.
                    if let Some(tools) = pane.active_item().and_then(|tab| tab.toolbar(cx)) {
                        items.push((slot, control(tools).debug_selector(move || format!("dock-tools:{}", pane_id.0)).into_any_element()));
                    }
                    if !controls.actions.is_empty() {
                        items.push((Slot::Actions, self.action_buttons(pane_id, &controls.actions, t)));
                    }
                    if !pane.items.is_empty() {
                        items.push((Slot::More { keep: has_menu }, self.more_button(pane_id, t, cx)));
                    }
                }
                HeaderButton::OpenView if strip_mode => {
                    items.push((slot, control(self.open_view_button(pane_id, menu_open, t, cx)).into_any_element()));
                }
                HeaderButton::Fullscreen if !pane.items.is_empty() || maximized => {
                    items.push((slot, self.fullscreen_button(pane_id, maximized, &title_text, &handles.fullscreen, t, cx)));
                }
                HeaderButton::Close => {
                    if let Some(tab) = header_close {
                        let button = self.close_button(tab.id(), &tab.title(cx), t, cx).debug_selector(move || format!("dock-close:{}", pane_id.0));
                        items.push((slot, control(button).pr(px(CLOSE_GAP)).into_any_element()));
                    }
                }
                _ => {}
            }
        }

        let pane_menu_here = self.pane_menu.as_ref().is_some_and(|m| m.pane == pane_id);
        let editor_here = self.header_editor.as_ref().is_some_and(|e| e.pane == pane_id);
        let header_bounds = self.header_bounds.clone();
        let header_hover = c.hover.opacity(0.5);
        div()
            .id(("tab-bar", pane_id.0))
            .debug_selector(move || format!("dock-bar:{}", pane_id.0))
            .group("pane-header")
            .relative()
            .track_focus(&handles.bar)
            .flex()
            .flex_none()
            .items_center()
            .h(px(TAB_BAR_HEIGHT))
            .w_full()
            // The whole header is the handle: the widget follows the cursor as a ghost.
            .cursor_grab()
            .hover(move |s| s.bg(header_hover))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, ev: &gpui::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.header_menu(pane_id, ev.position, window, cx);
                }),
            )
            .when_some(active_title, |d, title| {
                let icon = pane.active_item().and_then(|tab| tab.icon(cx));
                let ghost = self.ghost_constructor(pane_id, title.clone(), icon, true, cx);
                d.on_drag(WidgetDrag::Pane { dock: dock_id, pane: pane_id, title }, ghost)
            })
            .child(HeaderRow { pane: pane_id, placed: self.placed.clone(), items, arrows_allowed, maximized })
            .child(
                gpui::canvas(
                    move |bounds, _, _| {
                        header_bounds.borrow_mut().insert(pane_id.0, bounds);
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .when(menu_open, |d| d.child(self.render_add_menu(pane_id, t, window, cx)))
            .when(pane_menu_here, |d| d.child(self.pane_menu_layer(cx)))
            .when(editor_here, |d| d.child(self.render_header_editor(pane_id, t, window, cx)))
    }

    /// The six dots at the left: "this bar moves the widget".
    fn grip_slot(&self, pane: PaneId, t: &Theme) -> AnyElement {
        div()
            .debug_selector(move || format!("dock-grip:{}", pane.0))
            .flex()
            .flex_none()
            .items_center()
            .w(px(GRIP_SLOT))
            .h_full()
            .child(
                drag::grip(t.colors.text_faint.opacity(0.7))
                    .id(("grip", pane.0))
                    .h(px(28.))
                    .cursor_grab()
                    .tooltip(move |_, cx| cx.new(|_| DockTip("Drag the header to move this widget".into())).into()),
            )
            .into_any_element()
    }

    /// The caret after a real tab strip that opens the view launcher.
    fn open_view_button(&self, pane: PaneId, menu_open: bool, t: &Theme, cx: &mut Context<Self>) -> gpui::Div {
        let c = &t.colors;
        let (text, selected, accent, drop_bg) = (c.text, c.selected, c.focus, c.accent_subtle);
        let open_tip = SharedString::from(format!("Open view · {}", self.labels.open));
        div().relative().flex_none().mx(px(PICKER_GUTTER)).child(
            div()
                // A press outside the menu dismisses it on mouse down.
                // Keep that press from reopening it on mouse up.
                .id(("add", pane.0))
                .debug_selector(move || format!("dock-open:{}", pane.0))
                .role(gpui::Role::Button)
                .aria_label("Open view")
                .aria_keyshortcuts(aria_shortcut("t"))
                .aria_expanded(menu_open)
                .focusable()
                .tab_stop(true)
                .flex()
                .items_center()
                .justify_center()
                .w(px(PICKER_WIDTH))
                .h(px(32.))
                .rounded_full()
                .border_1()
                .border_color(if menu_open { accent } else { gpui::transparent_black() })
                .bg(if menu_open { drop_bg } else { gpui::transparent_black() })
                .text_color(if menu_open { text } else { c.text_muted })
                .cursor_pointer()
                .focus_visible(move |s| s.border_color(accent).text_color(text))
                .hover(move |s| s.bg(selected).text_color(text))
                .active(move |s| s.bg(drop_bg))
                .child(glyph(ic::CARET_DOWN, 16.))
                .when(!menu_open, |d| {
                    d.tooltip(move |_, cx| cx.new(|_| DockTip(open_tip.clone())).into()).on_click(cx.listener(move |this, _, w, cx| {
                        cx.stop_propagation();
                        this.launcher(pane, None, w, cx);
                    }))
                }),
        )
    }

    /// The fullscreen button: enter or exit, with the state in its icon, tooltip and accessible
    /// toggle state. A keyboard activation keeps focus on the button (the pane is rebuilt in a new
    /// place when it fills the dock); a mouse click hands focus back to the widget.
    fn fullscreen_button(
        &self,
        pane: PaneId,
        maximized: bool,
        title: &SharedString,
        focus: &FocusHandle,
        t: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let c = &t.colors;
        let (selected, accent, text, subtle) = (c.selected, c.focus, c.text, c.accent_subtle);
        let verb = if maximized { "Exit fullscreen" } else { "Fullscreen" };
        let tip = SharedString::from(format!("{verb} · {}", self.labels.fullscreen));
        let handle = focus.clone();
        control(
            div()
                .id(("pane-fullscreen", pane.0))
                .debug_selector(move || format!("dock-fullscreen:{}", pane.0))
                .track_focus(focus)
                .role(gpui::Role::Button)
                .aria_label(if title.is_empty() { "Fullscreen".to_string() } else { format!("Fullscreen {title}") })
                .aria_toggled(maximized.into())
                .aria_keyshortcuts(aria_shortcut("Alt+m"))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .size(px(FULLSCREEN_SIZE))
                .cursor_pointer()
                .rounded(t.metrics.radius_sm)
                .text_color(if maximized { text } else { c.text_faint })
                .when(maximized, |d| d.bg(subtle))
                .focus_visible(move |s| s.bg(selected).text_color(text).border_1().border_color(accent))
                .hover(move |s| s.bg(selected).text_color(text))
                .child(
                    glyph(if maximized { ic::CORNERS_IN } else { ic::CORNERS_OUT }, 16.)
                        .debug_selector(move || format!("dock-fullscreen-glyph:{}:{}", pane.0, if maximized { "exit" } else { "enter" })),
                )
                .tooltip(move |_, cx| cx.new(|_| DockTip(tip.clone())).into())
                .on_click(cx.listener(move |this, ev: &gpui::ClickEvent, window, cx| {
                    cx.stop_propagation();
                    this.toggle_maximize(pane, cx);
                    if ev.is_keyboard() {
                        window.focus(&handle, cx);
                    } else {
                        this.focus_active(window, cx);
                    }
                })),
        )
        .pr(px(FULLSCREEN_SLOT - FULLSCREEN_SIZE))
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARROW: [HeaderButton; 4] = [HeaderButton::MoveLeft, HeaderButton::MoveUp, HeaderButton::MoveDown, HeaderButton::MoveRight];

    /// A header with everything: grip, title, four arrows, `tools` px of widget tools, caret, fullscreen, close.
    fn everything(tools: f32) -> Vec<(Slot, f32)> {
        let mut items = vec![(Slot::Grip, GRIP_SLOT), (Slot::Title, 0.)];
        items.extend(ARROW.map(|b| (Slot::Button(b), ARROW_SLOT)));
        items.push((Slot::Button(HeaderButton::WidgetTools), tools));
        items.push((Slot::Button(HeaderButton::OpenView), 44.));
        items.push((Slot::Button(HeaderButton::Fullscreen), FULLSCREEN_SLOT));
        items.push((Slot::Button(HeaderButton::Close), 32.));
        items
    }

    /// A widget with two buttons and, when `keep`, something in its menu.
    fn with_controls(keep: bool) -> Vec<(Slot, f32)> {
        let mut items = everything(0.);
        items.insert(7, (Slot::Actions, 64.));
        items.insert(8, (Slot::More { keep }, 32.));
        items
    }

    #[test]
    fn the_buttons_go_into_the_menu_and_the_menu_stays() {
        let items = with_controls(true);
        // 12 + 64 + 32 + 44 + 32 + 32 + 16 + 96 = 328 without the arrows.
        assert!(shown(&items, 328., Slot::Actions) && !shown(&items, 327., Slot::Actions));
        assert!(shown(&items, 327., Slot::Grip), "the buttons go before the grip");
        for w in 0..1000 {
            assert!(shown(&items, w as f32, Slot::More { keep: true }), "⋯ at {w}");
        }
        // With nothing of the widget in it, it gives way like the rest: a secondary click opens the same menu.
        let items = with_controls(false);
        assert!(shown(&items, 264., Slot::More { keep: false }) && !shown(&items, 263., Slot::More { keep: false }));
    }

    fn names(items: &[(Slot, f32)], shown: &[bool]) -> Vec<String> {
        items.iter().zip(shown).filter(|(_, on)| **on).map(|((slot, _), _)| format!("{slot:?}")).collect()
    }

    fn shown(items: &[(Slot, f32)], width: f32, slot: Slot) -> bool {
        let on = plan(items, width, true);
        items.iter().zip(on).any(|((s, _), on)| *s == slot && on)
    }

    #[test]
    fn a_wide_header_shows_everything() {
        let items = everything(120.);
        assert!(plan(&items, 900., true).iter().all(|on| *on));
        assert_eq!(names(&items, &plan(&items, 900., true)).len(), items.len());
    }

    #[test]
    fn arrows_go_first_then_tools_then_the_grip_then_the_caret_then_fullscreen() {
        let items = everything(120.);
        // Everything: 12 + 104 + 120 + 44 + 32 + 32 + 16 padding = 360, plus 96 for the title.
        assert!(shown(&items, 456., Slot::Button(HeaderButton::MoveLeft)));
        let narrowest_with_arrows = (300..460).find(|w| shown(&items, *w as f32, Slot::Button(HeaderButton::MoveLeft))).unwrap() as f32;
        assert_eq!(narrowest_with_arrows, 456.);
        // Just below that the arrows go together; the tools stay.
        let w = 455.;
        for b in ARROW {
            assert!(!shown(&items, w, Slot::Button(b)), "{b:?} goes with the others");
        }
        assert!(shown(&items, w, Slot::Button(HeaderButton::WidgetTools)));
        // Next the tools (the arrows' 104 px are already gone: 256 + 96 = 352).
        assert!(shown(&items, 352., Slot::Button(HeaderButton::WidgetTools)));
        assert!(!shown(&items, 351., Slot::Button(HeaderButton::WidgetTools)));
        assert!(shown(&items, 351., Slot::Grip), "the grip outlasts the tools");
        // Then the grip, then the caret, then fullscreen; the close button and the title never.
        assert!(shown(&items, 232., Slot::Grip) && !shown(&items, 231., Slot::Grip));
        assert!(shown(&items, 220., Slot::Button(HeaderButton::OpenView)) && !shown(&items, 219., Slot::Button(HeaderButton::OpenView)));
        // Fullscreen and close alone: 16 + 64 + the title's floor of 56 = 136.
        assert!(shown(&items, 136., Slot::Button(HeaderButton::Fullscreen)));
        assert!(!shown(&items, 135., Slot::Button(HeaderButton::Fullscreen)));
        for w in 0..1000 {
            assert!(shown(&items, w as f32, Slot::Button(HeaderButton::Close)), "close at {w}");
            assert!(shown(&items, w as f32, Slot::Title));
        }
    }

    #[test]
    fn arrows_need_300_px_as_before_and_no_drag() {
        let items = everything(0.);
        // 12 + 104 + 44 + 32 + 32 + 16 + 96 = 336: below that the budget says no anyway; the narrow rule is
        // checked where the budget would allow them.
        let few: Vec<(Slot, f32)> = vec![(Slot::Title, 0.), (Slot::Button(HeaderButton::MoveLeft), ARROW_SLOT), (Slot::Button(HeaderButton::Close), 32.)];
        assert!(shown(&few, 300., Slot::Button(HeaderButton::MoveLeft)));
        assert!(!shown(&few, 299., Slot::Button(HeaderButton::MoveLeft)), "panes under 300 px show no arrows");
        assert!(!plan(&items, 900., false)[2], "no arrows while a drag is out");
        assert!(plan(&items, 900., false)[0], "the rest is unaffected");
    }

    #[test]
    fn what_is_shown_only_grows_with_the_width() {
        for tools in [0., 60., 200., 420.] {
            let items = everything(tools);
            let mut before = plan(&items, 0., true);
            for w in 1..1200 {
                let now = plan(&items, w as f32, true);
                for (i, (was, is)) in before.iter().zip(&now).enumerate() {
                    assert!(!*was || *is, "{:?} disappeared when the header grew to {w} px (tools {tools})", items[i].0);
                }
                before = now;
            }
        }
    }

    #[test]
    fn what_is_shown_always_fits_with_room_for_the_title() {
        for tools in [0., 60., 200., 420.] {
            let items = everything(tools);
            for w in 0..1200 {
                let on = plan(&items, w as f32, true);
                let taken: f32 = items.iter().zip(&on).filter(|((s, _), on)| **on && *s != Slot::Title).map(|((_, x), _)| *x).sum();
                let left = w as f32 - ROW_PAD.0 - ROW_PAD.1 - taken;
                let only_the_close_button = items.iter().zip(&on).filter(|((s, _), on)| **on && *s != Slot::Title).count() == 1;
                // The close button alone may take what the title cannot spare, nothing else may.
                assert!(left >= TITLE_FLOOR || only_the_close_button, "{w} px, tools {tools}: left {left}");
                if left < TITLE_MIN {
                    let class_left = items.iter().zip(&on).any(|((s, _), on)| {
                        *on && matches!(class_of(*s), Some(Class::Arrows | Class::Tools | Class::Grip | Class::OpenView))
                    });
                    assert!(!class_left, "{w} px, tools {tools}: optional controls kept while the title is squeezed");
                }
            }
        }
    }

    #[test]
    fn a_header_without_a_button_collapses_the_rest_the_same_way() {
        // No tools, no caret (a single view), grip hidden by the person.
        let items = vec![
            (Slot::Title, 0.),
            (Slot::Button(HeaderButton::MoveLeft), ARROW_SLOT),
            (Slot::Button(HeaderButton::Fullscreen), FULLSCREEN_SLOT),
            (Slot::Button(HeaderButton::Close), 32.),
        ];
        assert!(plan(&items, 600., true).iter().all(|on| *on));
        let narrow = plan(&items, 140., true);
        assert_eq!(narrow, [true, false, true, true]);
        assert_eq!(plan(&items, 120., true), [true, false, false, true], "under 130 px the title keeps its floor instead");
        let tiny = plan(&items, 70., true);
        assert_eq!(tiny, [true, false, false, true]);
    }
}
