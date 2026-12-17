//! Buttons: [`Button`] (label + optional icon) and [`IconButton`].

use std::rc::Rc;

use gpui::{
    App, ClickEvent, ElementId, FontWeight, Hsla, Pixels, SharedString, Window, div,
    prelude::*, px,
};
use mlc_ui_theme::ActiveTheme;

use crate::tooltip::Tooltip;

type ClickHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ButtonVariant {
    /// Filled accent.
    Primary,
    /// Transparent, hover background.
    #[default]
    Ghost,
    /// Low-emphasis filled (elevated surface + border).
    Subtle,
    /// Filled danger.
    Danger,
    /// Transparent with border.
    Outline,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ButtonSize {
    Xs,
    Sm,
    #[default]
    Md,
    Lg,
}

impl ButtonSize {
    fn height(self) -> Pixels {
        match self {
            ButtonSize::Xs => px(20.),
            ButtonSize::Sm => px(24.),
            ButtonSize::Md => px(30.),
            ButtonSize::Lg => px(38.),
        }
    }
    fn pad_x(self) -> Pixels {
        match self {
            ButtonSize::Xs => px(6.),
            ButtonSize::Sm => px(8.),
            ButtonSize::Md => px(12.),
            ButtonSize::Lg => px(16.),
        }
    }
}

pub(crate) struct VariantColors {
    pub bg: Hsla,
    pub hover: Hsla,
    pub text: Hsla,
    pub border: Option<Hsla>,
}

pub(crate) fn variant_colors(variant: ButtonVariant, selected: bool, cx: &App) -> VariantColors {
    let c = &cx.theme().colors;
    let transparent = gpui::transparent_black();
    match variant {
        ButtonVariant::Primary => VariantColors { bg: c.accent, hover: c.accent_hover, text: c.accent_text, border: None },
        ButtonVariant::Danger => VariantColors {
            bg: c.danger,
            hover: c.danger.opacity(0.85),
            text: c.accent_text,
            border: None,
        },
        ButtonVariant::Subtle => VariantColors {
            bg: if selected { c.selected } else { c.elevated },
            hover: c.hover,
            text: c.text,
            border: Some(c.border),
        },
        ButtonVariant::Outline => VariantColors {
            bg: if selected { c.selected } else { transparent },
            hover: c.hover,
            text: c.text,
            border: Some(c.border_strong),
        },
        ButtonVariant::Ghost => VariantColors {
            bg: if selected { c.selected } else { transparent },
            hover: c.hover,
            text: if selected { c.text } else { c.text_muted },
            border: None,
        },
    }
}

/// A text button. `Button::new("save", "Save").variant(ButtonVariant::Primary).on_click(…)`.
#[derive(IntoElement)]
pub struct Button {
    id: ElementId,
    label: SharedString,
    icon: Option<SharedString>,
    icon_end: Option<SharedString>,
    variant: ButtonVariant,
    size: ButtonSize,
    disabled: bool,
    selected: bool,
    full_width: bool,
    tooltip: Option<SharedString>,
    on_click: Option<ClickHandler>,
}

impl Button {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            icon: None,
            icon_end: None,
            variant: ButtonVariant::default(),
            size: ButtonSize::default(),
            disabled: false,
            selected: false,
            full_width: false,
            tooltip: None,
            on_click: None,
        }
    }
    pub fn primary(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self::new(id, label).variant(ButtonVariant::Primary)
    }
    pub fn ghost(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self::new(id, label).variant(ButtonVariant::Ghost)
    }
    pub fn subtle(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self::new(id, label).variant(ButtonVariant::Subtle)
    }
    pub fn danger(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self::new(id, label).variant(ButtonVariant::Danger)
    }
    pub fn variant(mut self, variant: ButtonVariant) -> Self {
        self.variant = variant;
        self
    }
    pub fn size(mut self, size: ButtonSize) -> Self {
        self.size = size;
        self
    }
    /// Leading unicode glyph, e.g. "+" or "⟳".
    pub fn icon(mut self, glyph: impl Into<SharedString>) -> Self {
        self.icon = Some(glyph.into());
        self
    }
    /// Trailing glyph, e.g. "▾".
    pub fn icon_end(mut self, glyph: impl Into<SharedString>) -> Self {
        self.icon_end = Some(glyph.into());
        self
    }
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }
    pub fn full_width(mut self) -> Self {
        self.full_width = true;
        self
    }
    pub fn tooltip(mut self, text: impl Into<SharedString>) -> Self {
        self.tooltip = Some(text.into());
        self
    }
    pub fn on_click(mut self, handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_click = Some(Rc::new(handler));
        self
    }
}

impl RenderOnce for Button {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let m = &theme.metrics;
        let vc = variant_colors(self.variant, self.selected, cx);
        let text_size = match self.size {
            ButtonSize::Xs => m.text_xs,
            ButtonSize::Sm => m.text_sm,
            ButtonSize::Md => m.text_base,
            ButtonSize::Lg => m.text_base,
        };
        let disabled = self.disabled;
        let hover = vc.hover;
        let on_click = self.on_click.clone();
        div()
            .id(self.id)
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .gap(m.gap_sm + px(2.))
            .h(self.size.height())
            .px(self.size.pad_x())
            .rounded(m.radius)
            .bg(vc.bg)
            .text_color(vc.text)
            .text_size(text_size)
            .font_weight(FontWeight::MEDIUM)
            .whitespace_nowrap()
            .when_some(vc.border, |d, b| d.border_1().border_color(b))
            .when(self.full_width, |d| d.w_full())
            .when(disabled, |d| d.opacity(0.5).cursor_not_allowed())
            .when(!disabled, |d| {
                d.cursor_pointer().hover(move |s| s.bg(hover)).active(|s| s.opacity(0.85))
            })
            .when_some(self.icon, |d, icon| d.child(div().flex_none().child(icon)))
            .when(!self.label.is_empty(), |d| d.child(self.label))
            .when_some(self.icon_end, |d, icon| d.child(div().flex_none().opacity(0.8).child(icon)))
            .when_some(self.tooltip, |d, t| d.tooltip(Tooltip::text(t)))
            .when_some(on_click.filter(|_| !disabled), |d, handler| {
                d.on_click(move |ev, window, cx| {
                    cx.stop_propagation();
                    handler(ev, window, cx)
                })
            })
    }
}

/// A square glyph button, e.g. `IconButton::new("close", "✕")`.
#[derive(IntoElement)]
pub struct IconButton {
    id: ElementId,
    icon: SharedString,
    variant: ButtonVariant,
    size: ButtonSize,
    disabled: bool,
    selected: bool,
    color: Option<Hsla>,
    tooltip: Option<SharedString>,
    on_click: Option<ClickHandler>,
}

impl IconButton {
    pub fn new(id: impl Into<ElementId>, icon: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            icon: icon.into(),
            variant: ButtonVariant::Ghost,
            size: ButtonSize::Sm,
            disabled: false,
            selected: false,
            color: None,
            tooltip: None,
            on_click: None,
        }
    }
    pub fn variant(mut self, variant: ButtonVariant) -> Self {
        self.variant = variant;
        self
    }
    pub fn size(mut self, size: ButtonSize) -> Self {
        self.size = size;
        self
    }
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }
    /// Override the glyph color.
    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }
    pub fn tooltip(mut self, text: impl Into<SharedString>) -> Self {
        self.tooltip = Some(text.into());
        self
    }
    pub fn on_click(mut self, handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_click = Some(Rc::new(handler));
        self
    }
}

impl RenderOnce for IconButton {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let m = &cx.theme().metrics;
        let vc = variant_colors(self.variant, self.selected, cx);
        let side = self.size.height();
        let text_size = match self.size {
            ButtonSize::Xs => m.text_xs,
            ButtonSize::Sm => m.text_sm,
            _ => m.text_base,
        };
        let disabled = self.disabled;
        let hover = vc.hover;
        let hover_text = cx.theme().colors.text;
        let on_click = self.on_click.clone();
        div()
            .id(self.id)
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(side)
            .rounded(m.radius_sm + px(2.))
            .bg(vc.bg)
            .text_size(text_size)
            .text_color(self.color.unwrap_or(vc.text))
            .when_some(vc.border, |d, b| d.border_1().border_color(b))
            .when(disabled, |d| d.opacity(0.4).cursor_not_allowed())
            .when(!disabled, |d| {
                d.cursor_pointer().hover(move |s| s.bg(hover).text_color(hover_text))
            })
            .child(self.icon)
            .when_some(self.tooltip, |d, t| d.tooltip(Tooltip::text(t)))
            .when_some(on_click.filter(|_| !disabled), |d, handler| {
                d.on_click(move |ev, window, cx| {
                    cx.stop_propagation();
                    handler(ev, window, cx)
                })
            })
    }
}
