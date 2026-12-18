//! Buttons: [`Button`] (label + optional icon) and [`IconButton`].

use std::rc::Rc;

use gpui::{App, ClickEvent, ElementId, FontWeight, Hsla, Pixels, SharedString, Window, div, prelude::*, px};
use mlc_ui_theme::{ActiveTheme, Appearance};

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
            ButtonSize::Xs => px(24.),
            ButtonSize::Sm => px(28.),
            ButtonSize::Md => px(32.),
            ButtonSize::Lg => px(40.),
        }
    }
    fn pad_x(self) -> Pixels {
        match self {
            ButtonSize::Xs => px(4.),
            ButtonSize::Sm => px(8.),
            ButtonSize::Md => px(12.),
            ButtonSize::Lg => px(16.),
        }
    }
}

/// Inset so focus survives clipped rows and never changes the layout.
pub(crate) fn focus_ring(color: Hsla) -> Vec<gpui::BoxShadow> {
    vec![gpui::BoxShadow::new(px(0.), px(0.), color).spread_radius(px(2.)).inset()]
}

fn glyph(icon: SharedString, size: ButtonSize) -> impl IntoElement {
    let side = match size {
        ButtonSize::Xs => px(14.),
        ButtonSize::Sm | ButtonSize::Md => px(16.),
        ButtonSize::Lg => px(20.),
    };
    div()
        .flex_none()
        .font_family(mlc_ui_theme::icons::FONT)
        .font_weight(FontWeight::NORMAL)
        .text_size(side)
        .line_height(side)
        .child(icon)
}

pub(crate) struct VariantColors {
    pub bg: Hsla,
    pub hover: Hsla,
    pub text: Hsla,
    pub border: Option<Hsla>,
}

impl VariantColors {
    fn pressed(&self, filled: bool, cx: &App) -> Hsla {
        let c = &cx.theme().colors;
        if filled {
            self.hover.blend(c.text.opacity(0.12))
        } else {
            c.selected
        }
    }
}

pub(crate) fn variant_colors(variant: ButtonVariant, selected: bool, cx: &App) -> VariantColors {
    let c = &cx.theme().colors;
    let transparent = gpui::transparent_black();
    let light = cx.theme().appearance == Appearance::Light;
    match variant {
        ButtonVariant::Primary => VariantColors {
            // The lighter blue accent is too pale for small white labels.
            bg: if light { c.accent_hover } else { c.accent },
            hover: if light {
                c.accent_hover.blend(c.text.opacity(0.12))
            } else {
                c.accent_hover
            },
            text: c.accent_text,
            border: None,
        },
        ButtonVariant::Danger => VariantColors {
            bg: c.danger,
            hover: c.danger.blend(c.text.opacity(0.12)),
            text: c.accent_text,
            border: None,
        },
        ButtonVariant::Subtle => VariantColors {
            bg: if selected { c.accent_subtle } else { c.elevated },
            hover: if selected { c.selected } else { c.hover },
            text: c.text,
            border: Some(if selected { c.accent } else { c.border }),
        },
        ButtonVariant::Outline => VariantColors {
            bg: if selected { c.accent_subtle } else { transparent },
            hover: if selected { c.selected } else { c.hover },
            text: c.text,
            border: Some(if selected { c.accent } else { c.border_strong }),
        },
        ButtonVariant::Ghost => VariantColors {
            bg: if selected { c.accent_subtle } else { transparent },
            hover: if selected { c.selected } else { c.hover },
            text: if selected { c.text } else { c.text_muted },
            border: selected.then_some(c.accent),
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
    selected: Option<bool>,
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
            selected: None,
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
        self.selected = Some(selected);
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
        let vc = variant_colors(self.variant, self.selected.unwrap_or(false), cx);
        let filled = matches!(self.variant, ButtonVariant::Primary | ButtonVariant::Danger);
        let focus = if filled { vc.text } else { cx.theme().colors.accent };
        let text_size = match self.size {
            ButtonSize::Xs => m.text_xs,
            ButtonSize::Sm => m.text_sm,
            ButtonSize::Md => m.text_base,
            ButtonSize::Lg => m.text_base,
        };
        let disabled = self.disabled;
        let hover = vc.hover;
        let pressed = vc.pressed(filled, cx);
        let hover_text = if filled { vc.text } else { theme.colors.text };
        let on_click = self.on_click;
        div()
            .id(self.id)
            .role(gpui::Role::Button)
            .aria_disabled(disabled)
            .when_some(self.selected, |d, selected| d.aria_toggled(selected.into()))
            .aria_label(if self.label.is_empty() {
                self.tooltip.clone().unwrap_or_else(|| "Action".into())
            } else {
                self.label.clone()
            })
            .when(!disabled, |d| {
                d.focusable().tab_stop(true).focus_visible(|s| s.shadow(focus_ring(focus)))
            })
            .flex()
            .min_w_0()
            .max_w(gpui::relative(1.))
            .items_center()
            .justify_center()
            .gap(match self.size {
                ButtonSize::Xs | ButtonSize::Sm => m.gap_sm,
                ButtonSize::Md | ButtonSize::Lg => m.gap,
            })
            .h(self.size.height())
            .px(self.size.pad_x())
            .rounded(m.radius)
            .bg(vc.bg)
            .text_color(vc.text)
            .text_size(text_size)
            .line_height(px(20.))
            .font_weight(if filled { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
            .whitespace_nowrap()
            .border_1()
            .border_color(vc.border.unwrap_or_else(gpui::transparent_black))
            .when(self.full_width, |d| d.w_full())
            .when(disabled, |d| d.opacity(0.6).cursor_not_allowed())
            .when(!disabled, |d| {
                d.cursor_pointer()
                    .hover(move |s| s.bg(hover).text_color(hover_text))
                    .active(move |s| s.bg(pressed))
            })
            .when_some(self.icon, |d, icon| d.child(glyph(icon, self.size)))
            .when(!self.label.is_empty(), |d| {
                d.child(div().min_w_0().truncate().child(self.label))
            })
            .when_some(self.icon_end, |d, icon| d.child(glyph(icon, self.size)))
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
    selected: Option<bool>,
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
            selected: None,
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
        self.selected = Some(selected);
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
        let vc = variant_colors(self.variant, self.selected.unwrap_or(false), cx);
        let filled = matches!(self.variant, ButtonVariant::Primary | ButtonVariant::Danger);
        let focus = if filled { vc.text } else { cx.theme().colors.accent };
        let side = self.size.height();
        let disabled = self.disabled;
        let hover = vc.hover;
        let pressed = vc.pressed(filled, cx);
        let hover_text = self.color.unwrap_or(if filled { vc.text } else { cx.theme().colors.text });
        let on_click = self.on_click;
        div()
            .id(self.id)
            .role(gpui::Role::Button)
            .aria_disabled(disabled)
            .when_some(self.selected, |d, selected| d.aria_toggled(selected.into()))
            .aria_label(self.tooltip.clone().unwrap_or_else(|| "Action".into()))
            .when(!disabled, |d| {
                d.focusable().tab_stop(true).focus_visible(|s| s.shadow(focus_ring(focus)))
            })
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(side)
            .rounded(m.radius)
            .bg(vc.bg)
            .text_color(self.color.unwrap_or(vc.text))
            .border_1()
            .border_color(vc.border.unwrap_or_else(gpui::transparent_black))
            .when(disabled, |d| d.opacity(0.6).cursor_not_allowed())
            .when(!disabled, |d| {
                d.cursor_pointer()
                    .hover(move |s| s.bg(hover).text_color(hover_text))
                    .active(move |s| s.bg(pressed))
            })
            .child(glyph(self.icon, self.size))
            .when_some(self.tooltip, |d, t| d.tooltip(Tooltip::text(t)))
            .when_some(on_click.filter(|_| !disabled), |d, handler| {
                d.on_click(move |ev, window, cx| {
                    cx.stop_propagation();
                    handler(ev, window, cx)
                })
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luminance(color: Hsla) -> f32 {
        let linear = |v: f32| {
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        let rgb = color.to_rgb();
        0.2126 * linear(rgb.r) + 0.7152 * linear(rgb.g) + 0.0722 * linear(rgb.b)
    }

    #[gpui::test]
    fn filled_labels_keep_contrast_in_both_themes(cx: &mut App) {
        use mlc_ui_theme::Theme;
        for theme in [Theme::dark(), Theme::light()] {
            cx.set_global(theme);
            for variant in [ButtonVariant::Primary, ButtonVariant::Danger] {
                let colors = variant_colors(variant, false, cx);
                let text = luminance(colors.text);
                for fill in [colors.bg, colors.hover, colors.pressed(true, cx)] {
                    let bg = luminance(fill);
                    let ratio = (bg.max(text) + 0.05) / (bg.min(text) + 0.05);
                    assert!(ratio >= 4.5, "{variant:?} contrast is {ratio}");
                }
            }
        }
    }

    #[test]
    fn control_sizes_match_the_grid_and_form_inputs() {
        let sizes = [ButtonSize::Xs, ButtonSize::Sm, ButtonSize::Md, ButtonSize::Lg];
        assert_eq!(sizes.map(ButtonSize::height), [px(24.), px(28.), px(32.), px(40.)]);
        let line = (mlc_ui_theme::Metrics::default().text_base * 1.45).round();
        assert_eq!(ButtonSize::Lg.height(), line + px(20.));
    }
}
