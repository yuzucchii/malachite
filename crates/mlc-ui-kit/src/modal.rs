//! Overlay surfaces: [`Modal`] (backdrop + centered card) and [`Menu`]
//! (popover list, place inside `deferred(anchored())`).

use std::rc::Rc;

use gpui::{
    AnchoredPositionMode, AnyElement, App, ClickEvent, ElementId, FontWeight, Hsla, MouseButton, Pixels, SharedString, Window,
    actions, anchored, deferred, div, point, prelude::*, px,
};
use mlc_ui_theme::ActiveTheme;

use crate::Tooltip;
use crate::button::{IconButton, focus_ring};
use crate::scroll::ScrollExt;

actions!(mlc_kit, [Cancel, Confirm]);

/// Key context set on modal cards (escape → [`Cancel`], cmd-enter → [`Confirm`]).
pub const MODAL_CONTEXT: &str = "MlcModal";

type Handler = Rc<dyn Fn(&(), &mut Window, &mut App)>;
type ClickHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// A drag target lives beside the scroll container, so it never obscures inputs.
/// `owner` is the view that draws the modal: it alone re-renders when the rail scrolls.
fn scroll_rail(scroll: &gpui::ScrollHandle, color: Hsla, owner: gpui::EntityId) -> gpui::AnyElement {
    use gpui::{Bounds, DragMoveEvent, Empty, canvas, fill, size};
    struct Grip(std::cell::Cell<Pixels>);
    let metrics = |s: &gpui::ScrollHandle| {
        let view = s.bounds().size.height;
        let max = s.max_offset().y;
        if max <= px(0.) || view <= px(40.) {
            return None;
        }
        let height = (view * (view / (view + max))).clamp(px(32.), view - px(4.));
        let top = (view - height) * (-s.offset().y / max).clamp(0., 1.);
        Some((top, height, view - height, max))
    };
    let paint = scroll.clone();
    let press = scroll.clone();
    let drag = scroll.clone();
    div()
        .id("modal-rail")
        .absolute()
        .right_0()
        .top_0()
        .bottom_0()
        .w(px(12.))
        .on_mouse_down(MouseButton::Left, move |ev, _, cx| {
            if let Some((top, height, travel, max)) = metrics(&press) {
                let y = ev.position.y - press.bounds().top();
                if y < top || y > top + height {
                    press.set_offset(point(px(0.), -max * ((y - height * 0.5) / travel).clamp(0., 1.)));
                    cx.notify(owner);
                }
            }
        })
        .on_drag(Grip(Default::default()), {
            let scroll = scroll.clone();
            move |grip, pos, _, cx| {
                if let Some((top, height, _, _)) = metrics(&scroll) {
                    grip.0.set((pos.y - top).clamp(px(0.), height))
                }
                cx.new(|_| Empty)
            }
        })
        .on_drag_move(move |ev: &DragMoveEvent<Grip>, _, cx| {
            if let Some((_, _, travel, max)) = metrics(&drag) {
                let y = ev.event.position.y - ev.bounds.top() - ev.drag(cx).0.get();
                drag.set_offset(point(px(0.), -max * (y / travel).clamp(0., 1.)));
                cx.notify(owner)
            }
        })
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, _, w, _| {
                    if let Some((top, height, _, _)) = metrics(&paint) {
                        let rect = Bounds::new(bounds.origin + point(px(3.), top + px(2.)), size(px(5.), height - px(4.)));
                        w.paint_quad(fill(rect, color).corner_radii(px(3.)));
                    }
                },
            )
            .size_full(),
        )
        .into_any_element()
}

/// A dialog rendered in a floating layer above everything.
///
/// Render it as a child anywhere in your view while it should be open:
/// ```ignore
/// .when(self.show_dialog, |d| d.child(
///     Modal::new("new-cat").title("New category")
///         .on_close(cx.listener(|this, _, _, cx| { this.show_dialog = false; cx.notify() }))
///         .child(Field::new("Name").child(self.name_input.clone()))
///         .footer(Button::primary("ok", "Create").on_click(...))))
/// ```
/// Escape closes it when focus is inside (e.g. in a TextInput); clicking the
/// backdrop closes it too (disable with `close_on_backdrop(false)`).
#[derive(IntoElement)]
pub struct Modal {
    id: ElementId,
    title: Option<SharedString>,
    description: Option<SharedString>,
    icon: Option<SharedString>,
    destructive: bool,
    error: Option<SharedString>,
    width: Pixels,
    children: Vec<AnyElement>,
    footer: Option<AnyElement>,
    on_close: Option<Handler>,
    on_confirm: Option<Handler>,
    close_on_backdrop: bool,
    show_close: bool,
}

impl Modal {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            title: None,
            description: None,
            icon: None,
            destructive: false,
            error: None,
            width: px(mlc_ui_theme::DIALOG_WIDTH),
            children: Vec::new(),
            footer: None,
            on_close: None,
            on_confirm: None,
            close_on_backdrop: true,
            show_close: true,
        }
    }
    pub fn title(mut self, title: impl Into<SharedString>) -> Self {
        self.title = Some(title.into());
        self
    }
    pub fn icon(mut self, glyph: impl Into<SharedString>) -> Self {
        self.icon = Some(glyph.into());
        self
    }
    pub fn destructive(mut self) -> Self {
        self.destructive = true;
        self
    }
    pub fn error(mut self, message: Option<&str>) -> Self {
        self.error = message.map(|m| m.to_owned().into());
        self
    }
    pub fn description(mut self, text: impl Into<SharedString>) -> Self {
        self.description = Some(text.into());
        self
    }
    pub fn width(mut self, width: Pixels) -> Self {
        self.width = width;
        self
    }
    /// Footer row (right-aligned), typically Cancel + primary buttons.
    pub fn footer(mut self, el: impl IntoElement) -> Self {
        self.footer = Some(el.into_any_element());
        self
    }
    /// Called on backdrop click, ✕ button and escape.
    pub fn on_close(mut self, f: impl Fn(&(), &mut Window, &mut App) + 'static) -> Self {
        self.on_close = Some(Rc::new(f));
        self
    }
    /// Called on cmd-enter while focus is inside the modal.
    pub fn on_confirm(mut self, f: impl Fn(&(), &mut Window, &mut App) + 'static) -> Self {
        self.on_confirm = Some(Rc::new(f));
        self
    }
    pub fn close_on_backdrop(mut self, close: bool) -> Self {
        self.close_on_backdrop = close;
        self
    }
    pub fn show_close_button(mut self, show: bool) -> Self {
        self.show_close = show;
        self
    }
}

impl ParentElement for Modal {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl RenderOnce for Modal {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        // The view drawing this modal; scrolling re-renders it alone (a window refresh
        // would bypass every cached view).
        let owner = window.current_view();
        let (focus, end, body_scroll) = window
            .use_keyed_state(self.id.clone(), cx, |_, cx| {
                (cx.focus_handle(), cx.focus_handle(), gpui::ScrollHandle::new())
            })
            .read(cx)
            .clone();
        // Keep the whole field (including its label) visible when focus moves through a long form.
        let fields = self
            .children
            .into_iter()
            .enumerate()
            .map(|(ix, field)| {
                if self.title.is_none() {
                    return field;
                }
                let scroll = body_scroll.clone();
                let id = ElementId::NamedChild(std::sync::Arc::new(self.id.clone()), format!("field-{ix}").into());
                let row = window.use_keyed_state(id.clone(), cx, |w, cx| {
                    let handle = cx.focus_handle();
                    let sub = w.on_focus_in(&handle, cx, move |_, cx| {
                        scroll.scroll_to_item(ix);
                        cx.notify(owner);
                    });
                    (handle, sub)
                });
                div()
                    .id(id)
                    .flex_none()
                    .min_w_0()
                    .w_full()
                    .track_focus(&row.read(cx).0)
                    .child(field)
                    .into_any_element()
            })
            .collect::<Vec<_>>();
        let t = cx.theme();
        let c = &t.colors;
        let viewport = window.viewport_size();
        let backdrop_close = self.on_close.clone().filter(|_| self.close_on_backdrop);
        let esc_close = self.on_close.clone();
        let btn_close = self.on_close.clone();
        let confirm = self.on_confirm.clone();
        let shortcut = confirm.clone();
        let end_marker = div().track_focus(&end).size(px(0.));
        let close_id = ElementId::NamedChild(std::sync::Arc::new(self.id.clone()), "close".into());
        let accent = if self.destructive { c.danger } else { c.accent };
        let has_header = self.title.is_some() || self.show_close;
        let compact = viewport.height < px(560.) || viewport.width < px(480.);
        let pad = if !has_header || compact { px(16.) } else { px(24.) };
        let edge = if compact { px(8.) } else { px(16.) };
        let vertical = if compact { px(8.) } else { px(16.) };
        let icon_size = if compact { px(32.) } else { px(40.) };
        let card = div()
            .id(self.id.clone())
            .role(gpui::Role::Dialog)
            .aria_label(self.title.clone().unwrap_or_else(|| "Jump to".into()))
            .when_some(self.description.clone(), |d, text| d.aria_description(text))
            .tab_group()
            .track_focus(&focus)
            .capture_key_down(move |ev, w, cx| {
                let mods = ev.keystroke.modifiers;
                if ev.keystroke.key == "enter"
                    && mods.secondary(cx)
                    && !mods.alt
                    && !mods.shift
                    && let Some(f) = shortcut.as_ref()
                {
                    cx.stop_propagation();
                    f(&(), w, cx);
                }
            })
            .on_key_down(move |ev, w, cx| {
                let mods = ev.keystroke.modifiers;
                if ev.keystroke.key == "tab" && !mods.control && !mods.platform && !mods.alt {
                    let advance = |w: &mut Window, cx: &mut App| {
                        if mods.shift { w.focus_prev(cx) } else { w.focus_next(cx) }
                    };
                    advance(w, cx);
                    if !focus.contains_focused(w, cx) {
                        w.focus(if mods.shift { &end } else { &focus }, cx);
                        advance(w, cx);
                    }
                    cx.stop_propagation();
                }
            })
            .key_context(MODAL_CONTEXT)
            .on_action(move |_: &Cancel, window, cx| {
                if let Some(f) = &esc_close {
                    f(&(), window, cx);
                }
            })
            .on_action(move |_: &Confirm, window, cx| {
                if let Some(f) = &confirm {
                    f(&(), window, cx);
                }
            })
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .flex()
            .flex_col()
            .w(self.width)
            .h(mlc_ui_theme::dialog_bounds(viewport).height)
            .max_w((viewport.width - edge * 2.).max(px(0.)))
            .max_h((viewport.height - edge * 2.).max(px(0.)))
            .overflow_hidden()
            .text_color(c.text)
            .text_size(t.metrics.text_base)
            .font_family(t.fonts.ui.clone())
            .when(has_header, |d| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .flex_none()
                        .gap(px(12.))
                        .pl(pad)
                        .pr(if compact { px(8.) } else { px(16.) })
                        .py(vertical)
                        .border_b_1()
                        .border_color(c.border)
                        .when_some(self.icon.filter(|_| viewport.width >= px(360.)), |d, g| {
                            d.child(
                                div()
                                    .flex_none()
                                    .size(icon_size)
                                    .rounded(t.metrics.radius)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .bg(accent.opacity(0.11))
                                    .text_color(accent)
                                    .font_family(mlc_ui_theme::icons::FONT)
                                    .text_size(t.metrics.text_xl)
                                    .child(g),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .gap(if compact { px(0.) } else { t.metrics.gap_sm })
                                .when_some(self.title, |d, title| {
                                    d.child(
                                        div()
                                            .id("modal-title")
                                            .min_w_0()
                                            .truncate()
                                            .text_ellipsis_middle()
                                            .tooltip(Tooltip::text(title.clone()))
                                            .text_size(if compact { t.metrics.text_lg } else { t.metrics.text_xl })
                                            .line_height(px(24.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(title),
                                    )
                                })
                                .when_some(self.description, |d, text| {
                                    d.child(
                                        div()
                                            .id("modal-description")
                                            .min_w_0()
                                            .tooltip(Tooltip::text(text.clone()))
                                            .when(compact, |d| d.truncate().text_ellipsis_middle())
                                            .when(!compact, |d| d.line_clamp(2))
                                            .text_size(t.metrics.text_sm)
                                            .text_color(c.text_muted)
                                            .line_height(px(20.))
                                            .child(text),
                                    )
                                }),
                        )
                        .when(self.show_close && btn_close.is_some(), |d| {
                            d.child(
                                IconButton::new(close_id, crate::icons::CLOSE)
                                    .size(if compact {
                                        crate::ButtonSize::Md
                                    } else {
                                        crate::ButtonSize::Lg
                                    })
                                    .tooltip("Close (Esc)")
                                    .on_click(move |_, w, cx| {
                                        if let Some(f) = &btn_close {
                                            f(&(), w, cx)
                                        }
                                    }),
                            )
                        }),
                )
            })
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .child(
                        // The body scrolls only under a header (the header-less command palette has lists of its
                        // own and clips). A scroller in a scroller (a TextArea in a form) is arbitrated.
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .min_h_0()
                            .min_w_0()
                            .gap(if compact { px(12.) } else { t.metrics.gap_lg })
                            // A header-less dialog lays out its own margins (its separators reach the edges).
                            .when(has_header, |d| d.px(pad).py(if compact { px(12.) } else { px(20.) }))
                            .scroll_axes("modal-body", false, has_header)
                            .track_scroll(&body_scroll)
                            .when(!has_header, |d| d.overflow_hidden())
                            .children(fields),
                    )
                    .when(has_header, |d| d.child(scroll_rail(&body_scroll, c.scrollbar, owner))),
            )
            .when_some(self.error, |d, message| {
                d.child(
                    div()
                        .id("dialog-error")
                        .role(gpui::Role::Alert)
                        .aria_label(message.clone())
                        .flex_none()
                        .mx(pad)
                        .mb(vertical)
                        .rounded(t.metrics.radius)
                        .px(px(12.))
                        .py(px(8.))
                        .tooltip(Tooltip::text(message.clone()))
                        .flex()
                        .gap(px(8.))
                        .items_center()
                        .bg(c.danger.opacity(0.09))
                        .text_color(c.danger)
                        .text_size(t.metrics.text_sm)
                        .line_height(px(20.))
                        .child(
                            div()
                                .flex_none()
                                .font_family(mlc_ui_theme::icons::FONT)
                                .text_size(px(16.))
                                .child(crate::icons::WARNING),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .line_clamp(if compact { 2 } else { 3 })
                                .child(message),
                        ),
                )
            })
            .when_some(self.footer, |d, footer| {
                d.child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_end()
                        .px(pad)
                        .py(if compact { px(8.) } else { px(12.) })
                        // No background of its own: it equals the card's fill, and a square-cornered
                        // box would poke out of the card's smooth corners.
                        .border_t_1()
                        .border_color(c.border)
                        .child(footer),
                )
            })
            .child(end_marker);
        // G2 / round / square card, by the active corner style.
        let card = crate::corner::surface(card)
            .fill(c.surface)
            .stroke(c.border_strong)
            .radius(t.metrics.radius_lg + px(4.))
            .shadow(crate::corner::shadow_lg());

        let backdrop = div()
            .id("mlc-modal-backdrop")
            .w(viewport.width)
            .h(viewport.height)
            .bg(gpui::black().opacity(0.12))
            .occlude()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                if let Some(f) = &backdrop_close {
                    f(&(), window, cx);
                }
            })
            .child(card);

        div().absolute().child(mlc_ui_theme::frost(9, None)).child(
            deferred(
                anchored()
                    .position_mode(AnchoredPositionMode::Window)
                    .position(point(px(0.), px(0.)))
                    .child(backdrop),
            )
            .priority(10),
        )
    }
}

// ── Menu ────────────────────────────────────────────────────────────────────

enum MenuEntry {
    Item {
        label: SharedString,
        icon: Option<SharedString>,
        hint: Option<SharedString>,
        danger: bool,
        disabled: bool,
        on_click: ClickHandler,
    },
    Header(SharedString),
    Separator,
}

/// Popover menu card. Position it yourself, e.g.
/// `deferred(anchored().child(Menu::new("cat-menu").item("New channel", h)…)).priority(5)`,
/// and close it from `on_dismiss` (mouse down outside) and in item handlers.
#[derive(IntoElement)]
pub struct Menu {
    id: ElementId,
    entries: Vec<MenuEntry>,
    min_width: Pixels,
    on_dismiss: Option<Handler>,
}

impl Menu {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            entries: Vec::new(),
            min_width: px(180.),
            on_dismiss: None,
        }
    }
    pub fn item(mut self, label: impl Into<SharedString>, f: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.entries.push(MenuEntry::Item {
            label: label.into(),
            icon: None,
            hint: None,
            danger: false,
            disabled: false,
            on_click: Rc::new(f),
        });
        self
    }
    /// Item with icon glyph and trailing hint (e.g. a shortcut).
    pub fn item_with(
        mut self,
        icon: Option<SharedString>,
        label: impl Into<SharedString>,
        hint: Option<SharedString>,
        f: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.entries.push(MenuEntry::Item {
            label: label.into(),
            icon,
            hint,
            danger: false,
            disabled: false,
            on_click: Rc::new(f),
        });
        self
    }
    /// Destructive item (danger color).
    pub fn danger_item(
        mut self,
        label: impl Into<SharedString>,
        f: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.entries.push(MenuEntry::Item {
            label: label.into(),
            icon: None,
            hint: None,
            danger: true,
            disabled: false,
            on_click: Rc::new(f),
        });
        self
    }
    pub fn disabled_item(mut self, label: impl Into<SharedString>) -> Self {
        self.entries.push(MenuEntry::Item {
            label: label.into(),
            icon: None,
            hint: None,
            danger: false,
            disabled: true,
            on_click: Rc::new(|_, _, _| {}),
        });
        self
    }
    pub fn header(mut self, text: impl Into<SharedString>) -> Self {
        self.entries.push(MenuEntry::Header(text.into()));
        self
    }
    pub fn separator(mut self) -> Self {
        self.entries.push(MenuEntry::Separator);
        self
    }
    pub fn min_width(mut self, w: Pixels) -> Self {
        self.min_width = w;
        self
    }
    /// Mouse down outside the menu.
    pub fn on_dismiss(mut self, f: impl Fn(&(), &mut Window, &mut App) + 'static) -> Self {
        self.on_dismiss = Some(Rc::new(f));
        self
    }
}

impl RenderOnce for Menu {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let viewport = window.viewport_size();
        let available_width = (viewport.width - px(16.)).max(px(0.));
        let t = cx.theme();
        let c = &t.colors;
        let hover = c.hover;
        let dismiss = self.on_dismiss.clone();
        let menu_id = self.id.clone();
        let rows = self.entries.into_iter().enumerate().map(|(ix, e)| match e {
            MenuEntry::Item {
                label,
                icon,
                hint,
                danger,
                disabled,
                on_click,
            } => {
                let color: Hsla = if danger { c.danger } else { c.text };
                div()
                    .id(ElementId::NamedChild(
                        std::sync::Arc::new(menu_id.clone()),
                        format!("item-{ix}").into(),
                    ))
                    .flex()
                    .items_center()
                    .role(gpui::Role::MenuItem)
                    .aria_label(label.clone())
                    .aria_disabled(disabled)
                    .flex_none()
                    .gap(px(8.))
                    .h(px(32.))
                    .px(px(8.))
                    .rounded(t.metrics.radius_sm + px(2.))
                    .text_color(color)
                    .when(disabled, |d| d.opacity(0.6).cursor_not_allowed())
                    .when(!disabled, |d| {
                        d.focusable()
                            .tab_stop(true)
                            .focus_visible(|s| s.shadow(focus_ring(c.focus)))
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover))
                            .on_click(move |ev, window, cx| {
                                cx.stop_propagation();
                                on_click(ev, window, cx)
                            })
                    })
                    .child(
                        div()
                            .flex_none()
                            .font_family(mlc_ui_theme::icons::FONT)
                            .text_size(px(16.))
                            .w(px(16.))
                            .text_color(if danger { c.danger } else { c.text_muted })
                            .children(icon),
                    )
                    .child(div().flex_1().min_w_0().truncate().child(label))
                    .when_some(hint, |d, h| {
                        d.child(
                            div()
                                .flex_none()
                                .text_size(t.metrics.text_xs)
                                .text_color(c.text_muted)
                                .child(h),
                        )
                    })
                    .into_any_element()
            }
            MenuEntry::Header(text) => div()
                .px(px(8.))
                .pt(px(8.))
                .pb(px(4.))
                .text_size(t.metrics.text_xs)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(c.text_muted)
                .child(text.to_uppercase())
                .into_any_element(),
            MenuEntry::Separator => div().my(px(4.)).h(px(1.)).bg(c.border).into_any_element(),
        });
        // A popover: `.occlude()` keeps the page behind it from scrolling, and the menu scrolls alone when it is
        // taller than the window (docs/specs/scroll.md).
        let menu = div()
            .occlude()
            .flex()
            .flex_col()
            .min_w(self.min_width.min(available_width))
            .max_w(available_width)
            .max_h((viewport.height - px(16.)).max(px(0.)))
            .p(px(4.))
            .text_size(t.metrics.text_sm)
            .font_family(t.fonts.ui.clone())
            .scroll_y(self.id)
            .role(gpui::Role::Menu)
            .when_some(dismiss, |d, f| d.on_mouse_down_out(move |_, window, cx| f(&(), window, cx)))
            .children(rows);
        crate::corner::surface(menu)
            .fill(c.elevated)
            .stroke(c.border_strong)
            .radius(t.metrics.radius)
            .shadow(crate::corner::shadow_lg())
    }
}

/// A modal is an occluding overlay with a scroll container of its own (the body), and forms inside it hold scroll
/// containers too (a text area): one wheel event moves one of them, and never the page behind the modal.
#[cfg(test)]
mod scroll_tests {
    use gpui::{AnyElement, App, ScrollHandle, TestAppContext, VisualTestContext, Window, div, prelude::*, px, size};

    use super::{Menu, Modal};
    use crate::ScrollExt;
    use crate::input::TextInput;
    use crate::test_scene::{a11y_top, open, pause, wheel, y};

    /// The page behind: a 900x700 window full of scrollable content, with `overlay` on top of it.
    fn behind<F: Fn(&mut Window, &mut App) -> AnyElement + 'static>(page: &ScrollHandle, overlay: F) -> impl Fn(&mut Window, &mut App) -> AnyElement + use<F> {
        let page = page.clone();
        move |w, cx| {
            div()
                .size_full()
                .child(div().size_full().scroll_y("page").track_scroll(&page).child(div().h(px(3000.))))
                .child(overlay(w, cx))
                .into_any_element()
        }
    }

    fn top_of(cx: &mut VisualTestContext, marker: &'static str) -> f32 {
        f32::from(cx.debug_bounds(marker).unwrap_or_else(|| panic!("{marker} is not drawn")).origin.y)
    }

    fn center_of(cx: &mut VisualTestContext, marker: &'static str) -> (f32, f32) {
        let b = cx.debug_bounds(marker).unwrap_or_else(|| panic!("{marker} is not drawn"));
        (f32::from(b.origin.x + b.size.width / 2.), f32::from(b.origin.y + b.size.height / 2.))
    }

    fn lines(n: usize) -> String {
        (0..n).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n")
    }

    /// The middle of the card (the modal is centred in the window).
    const CARD: (f32, f32) = (450., 350.);

    #[gpui::test]
    fn the_body_scrolls_alone_and_the_page_behind_never_moves(cx: &mut TestAppContext) {
        let page = ScrollHandle::new();
        let (_, cx) = open(
            cx,
            behind(&page, |_, _| {
                Modal::new("m")
                    .title("A long form")
                    .child(div().h(px(100.)).debug_selector(|| "top".into()))
                    .child(div().h(px(1500.)))
                    .footer("footer")
                    .into_any_element()
            }),
        );
        cx.simulate_resize(size(px(900.), px(700.)));
        let top = top_of(cx, "top");
        cx.simulate_event(wheel(CARD.0, CARD.1, -50.));
        assert_eq!((top_of(cx, "top") - top, y(&page)), (-50., 0.), "the body scrolls and the page behind does not");
        // To the end of the body, and then more: the page behind an occluding modal never scrolls.
        cx.simulate_event(wheel(CARD.0, CARD.1, -9000.));
        let end = top_of(cx, "top") - top;
        assert!(end < -1000., "the body is scrolled to its end ({end})");
        pause(cx);
        cx.simulate_event(wheel(CARD.0, CARD.1, -30.));
        assert_eq!((top_of(cx, "top") - top, y(&page)), (end, 0.), "at the end of the body the wheel goes nowhere");
        // Over the dimmed backdrop outside the card.
        pause(cx);
        cx.simulate_event(wheel(20., 20., -30.));
        assert_eq!(y(&page), 0., "the backdrop blocks the page behind it");
    }

    #[gpui::test]
    fn a_text_area_in_the_form_scrolls_alone_and_the_body_gets_the_wheel_at_its_end(cx: &mut TestAppContext) {
        let page = ScrollHandle::new();
        let input = cx.new(|cx| TextInput::multi_line(cx).rows(3, 3).with_text(lines(30)));
        input.update(cx, |i, cx| i.set_cursor(0, cx));
        let ta = input.clone();
        let (_, cx) = open(
            cx,
            behind(&page, move |_, _| {
                Modal::new("m")
                    .title("Compose")
                    .child(div().h(px(40.)).debug_selector(|| "top".into()))
                    .child(div().debug_selector(|| "ta".into()).child(ta.clone()))
                    .child(div().h(px(1500.)))
                    .into_any_element()
            }),
        );
        cx.simulate_resize(size(px(900.), px(700.)));
        let top = top_of(cx, "top");
        let over = center_of(cx, "ta");
        let text_y = |cx: &mut VisualTestContext| input.read_with(cx, |i, _| f32::from(i.scroll_offset().y));

        cx.simulate_event(wheel(over.0, over.1, -30.));
        assert_eq!((text_y(cx), top_of(cx, "top") - top, y(&page)), (30., 0., 0.), "only the text moves");
        cx.simulate_event(wheel(over.0, over.1, -5000.));
        let end = text_y(cx);
        assert!(end > 300., "the text is at its end ({end})");
        assert_eq!(top_of(cx, "top") - top, 0., "the body still has not moved");
        pause(cx);
        cx.simulate_event(wheel(over.0, over.1, -40.));
        assert_eq!((text_y(cx), y(&page)), (end, 0.), "the text stays at its end");
        assert_eq!(top_of(cx, "top") - top, -40., "and the body of the modal scrolls");
    }

    /// A header-less modal (the command palette) clips its body; the list inside it scrolls, alone.
    #[gpui::test]
    fn a_headerless_modal_clips_its_body_but_its_list_scrolls_and_the_page_behind_stays(cx: &mut TestAppContext) {
        let (page, list) = (ScrollHandle::new(), ScrollHandle::new());
        let l = list.clone();
        let (_, cx) = open(
            cx,
            behind(&page, move |_, _| {
                Modal::new("palette")
                    .show_close_button(false)
                    .child(div().h(px(40.)).debug_selector(|| "top".into()))
                    .child(div().h(px(200.)).w_full().scroll_y("results").track_scroll(&l).debug_selector(|| "results".into()).child(div().h(px(2000.))))
                    .child(div().h(px(1500.)))
                    .into_any_element()
            }),
        );
        cx.simulate_resize(size(px(900.), px(700.)));
        let top = top_of(cx, "top");
        let over = center_of(cx, "results");
        cx.simulate_event(wheel(over.0, over.1, -40.));
        assert_eq!((y(&list), y(&page), top_of(cx, "top") - top), (-40., 0., 0.), "the list scrolls, nothing else");
        cx.simulate_event(wheel(over.0, over.1, -9000.));
        pause(cx);
        let end = y(&list);
        cx.simulate_event(wheel(over.0, over.1, -40.));
        assert_eq!((y(&list), y(&page), top_of(cx, "top") - top), (end, 0., 0.), "at the end of the list: the body is clipped, the page is behind the modal");
        // The padding around the list is the body: it does not scroll either.
        pause(cx);
        cx.simulate_event(wheel(over.0, top + 4., -40.));
        assert_eq!((y(&page), top_of(cx, "top") - top), (0., 0.));
    }

    /// The menu is an occluding popover that scrolls when it is taller than the window.
    #[gpui::test]
    fn a_menu_scrolls_by_itself_and_the_page_behind_it_never_moves(cx: &mut TestAppContext) {
        let page = ScrollHandle::new();
        let (_, cx) = open(
            cx,
            behind(&page, |_, _| {
                let mut menu = Menu::new("menu").min_width(px(240.));
                for i in 0..60 {
                    menu = menu.item(format!("Item {i}"), |_, _, _| {});
                }
                // Placed by the caller, like every menu: a popover over the page.
                div().absolute().top(px(10.)).left(px(10.)).child(menu).into_any_element()
            }),
        );
        cx.simulate_resize(size(px(900.), px(400.)));
        let first = a11y_top(cx, "Item 0").expect("the first item is drawn");
        cx.simulate_event(wheel(100., 100., -60.));
        assert_eq!(y(&page), 0., "the page behind the menu does not move");
        assert_eq!(a11y_top(cx, "Item 0"), Some(first - 60.), "the menu scrolled");
        pause(cx);
        cx.simulate_event(wheel(100., 100., -9000.));
        pause(cx);
        let end = a11y_top(cx, "Item 0");
        cx.simulate_event(wheel(100., 100., -30.));
        assert_eq!((y(&page), a11y_top(cx, "Item 0")), (0., end), "not even at the end of the menu: it occludes the page");
        // Beside the menu the page scrolls as usual.
        pause(cx);
        cx.simulate_event(wheel(600., 100., -30.));
        assert_eq!(y(&page), -30.);
    }
}
