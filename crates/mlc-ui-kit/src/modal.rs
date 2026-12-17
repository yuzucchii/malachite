//! Overlay surfaces: [`Modal`] (backdrop + centered card) and [`Menu`]
//! (popover list, place inside `deferred(anchored())`).

use std::rc::Rc;

use gpui::{
    AnchoredPositionMode, AnyElement, App, ClickEvent, ElementId, FontWeight, Hsla, MouseButton,
    Pixels, SharedString, Window, actions, anchored, deferred, div, point, prelude::*, px,
};
use mlc_ui_theme::ActiveTheme;

use crate::button::IconButton;

actions!(mlc_kit, [Cancel, Confirm]);

/// Key context set on modal cards (escape → [`Cancel`], cmd-enter → [`Confirm`]).
pub const MODAL_CONTEXT: &str = "MlcModal";

type Handler = Rc<dyn Fn(&(), &mut Window, &mut App)>;
type ClickHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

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
            width: px(460.),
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
        let t = cx.theme();
        let c = &t.colors;
        let viewport = window.viewport_size();
        let backdrop_close = self.on_close.clone().filter(|_| self.close_on_backdrop);
        let esc_close = self.on_close.clone();
        let btn_close = self.on_close.clone();
        let confirm = self.on_confirm.clone();
        let close_id = ElementId::NamedChild(std::sync::Arc::new(self.id.clone()), "close".into());
        let card = div()
            .id(self.id.clone())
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
            .max_w(viewport.width - px(32.))
            .max_h(viewport.height - px(96.))
            .bg(c.surface)
            .border_1()
            .border_color(c.border_strong)
            .rounded(t.metrics.radius_lg)
            .shadow_lg()
            .text_color(c.text)
            .text_size(t.metrics.text_base)
            .font_family(t.fonts.ui.clone())
            .when(self.title.is_some() || self.show_close, |d| {
                d.child(
                    div()
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap(t.metrics.gap)
                        .px(px(18.))
                        .pt(px(16.))
                        .pb(px(6.))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .when_some(self.title, |d, title| {
                                    d.child(
                                        div()
                                            .text_size(t.metrics.text_lg)
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(title),
                                    )
                                })
                                .when_some(self.description, |d, desc| {
                                    d.child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(desc))
                                }),
                        )
                        .when(self.show_close && btn_close.is_some(), |d| {
                            d.child(IconButton::new(close_id, "✕").tooltip("Close").on_click(move |_, window, cx| {
                                if let Some(f) = &btn_close {
                                    f(&(), window, cx);
                                }
                            }))
                        }),
                )
            })
            .child(
                div()
                    .id("modal-body")
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .px(px(18.))
                    .py(px(10.))
                    .overflow_y_scroll()
                    .children(self.children),
            )
            .when_some(self.footer, |d, footer| {
                d.child(
                    div()
                        .flex()
                        .justify_end()
                        .items_center()
                        .gap(t.metrics.gap)
                        .px(px(18.))
                        .pt(px(8.))
                        .pb(px(16.))
                        .child(footer),
                )
            });

        let backdrop = div()
            .id("mlc-modal-backdrop")
            .w(viewport.width)
            .h(viewport.height)
            .bg(gpui::black().opacity(0.55))
            .occlude()
            .flex()
            .flex_col()
            .items_center()
            .pt((viewport.height * 0.12).max(px(24.)))
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                if let Some(f) = &backdrop_close {
                    f(&(), window, cx);
                }
            })
            .child(card);

        deferred(
            anchored()
                .position_mode(AnchoredPositionMode::Window)
                .position(point(px(0.), px(0.)))
                .child(backdrop),
        )
        .priority(10)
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
        Self { id: id.into(), entries: Vec::new(), min_width: px(180.), on_dismiss: None }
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
        self.entries.push(MenuEntry::Item { label: label.into(), icon, hint, danger: false, disabled: false, on_click: Rc::new(f) });
        self
    }
    /// Destructive item (danger color).
    pub fn danger_item(mut self, label: impl Into<SharedString>, f: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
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
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let hover = c.hover;
        let dismiss = self.on_dismiss.clone();
        let menu_id = self.id.clone();
        let rows = self.entries.into_iter().enumerate().map(|(ix, e)| match e {
            MenuEntry::Item { label, icon, hint, danger, disabled, on_click } => {
                let color: Hsla = if danger { c.danger } else { c.text };
                div()
                    .id(ElementId::NamedChild(std::sync::Arc::new(menu_id.clone()), format!("item-{ix}").into()))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .h(px(28.))
                    .px(px(8.))
                    .rounded(t.metrics.radius_sm + px(2.))
                    .text_color(color)
                    .when(disabled, |d| d.opacity(0.45))
                    .when(!disabled, |d| {
                        d.cursor_pointer().hover(move |s| s.bg(hover)).on_click(move |ev, window, cx| {
                            cx.stop_propagation();
                            on_click(ev, window, cx)
                        })
                    })
                    .child(div().flex_none().w(px(14.)).text_color(c.text_muted).children(icon))
                    .child(div().flex_1().min_w_0().truncate().child(label))
                    .when_some(hint, |d, h| d.child(div().flex_none().text_size(t.metrics.text_xs).text_color(c.text_faint).child(h)))
                    .into_any_element()
            }
            MenuEntry::Header(text) => div()
                .px(px(8.))
                .pt(px(6.))
                .pb(px(2.))
                .text_size(t.metrics.text_xs)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(c.text_faint)
                .child(text.to_uppercase())
                .into_any_element(),
            MenuEntry::Separator => div().my(px(4.)).h(px(1.)).bg(c.border).into_any_element(),
        });
        div()
            .id(self.id)
            .occlude()
            .flex()
            .flex_col()
            .min_w(self.min_width)
            .p(px(4.))
            .bg(c.elevated)
            .border_1()
            .border_color(c.border_strong)
            .rounded(t.metrics.radius)
            .shadow_lg()
            .text_size(t.metrics.text_sm)
            .font_family(t.fonts.ui.clone())
            .when_some(dismiss, |d, f| d.on_mouse_down_out(move |_, window, cx| f(&(), window, cx)))
            .children(rows)
    }
}
