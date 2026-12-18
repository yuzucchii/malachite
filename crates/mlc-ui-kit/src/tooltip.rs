//! Simple text tooltip view usable with any stateful element's `.tooltip(..)`.

use gpui::{AnyView, App, Context, SharedString, Window, div, prelude::*, px};
use mlc_ui_theme::ActiveTheme;

/// A small dark bubble with text (and an optional keybinding hint).
pub struct Tooltip {
    text: SharedString,
    meta: Option<SharedString>,
}

impl Tooltip {
    /// Builder for `.tooltip(Tooltip::text("Copy"))`.
    pub fn text(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
        let text = text.into();
        move |_, cx| {
            cx.new(|_| Tooltip {
                text: text.clone(),
                meta: None,
            })
            .into()
        }
    }

    /// Tooltip with a secondary hint, e.g. `Tooltip::with_meta("Palette", "⌘K")`.
    pub fn with_meta(
        text: impl Into<SharedString>,
        meta: impl Into<SharedString>,
    ) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
        let text = text.into();
        let meta = meta.into();
        move |_, cx| {
            cx.new(|_| Tooltip {
                text: text.clone(),
                meta: Some(meta.clone()),
            })
            .into()
        }
    }
}

impl Render for Tooltip {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // A delayed hover tip from the invoking control must not cover menu actions.
        if window.context_stack().iter().any(|key| key.contains("ContextMenu")) {
            return div();
        }
        let t = cx.theme();
        div().pl(px(8.)).pt(px(6.)).child(
            div()
                .flex()
                .max_w(px(380.))
                .items_center()
                .gap(t.metrics.gap)
                .px(px(10.))
                .py(px(6.))
                .rounded(t.metrics.radius_sm + px(2.))
                .bg(t.colors.elevated)
                .border_1()
                .border_color(t.colors.border_strong)
                .shadow_md()
                .text_size(t.metrics.text_sm)
                .text_color(t.colors.text)
                .font(t.ui_font())
                .child(div().min_w_0().child(self.text.clone()))
                .when_some(self.meta.clone(), |d, m| {
                    d.child(
                        div()
                            .flex_none()
                            .text_size(t.metrics.text_xs)
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(t.colors.text_faint)
                            .child(m),
                    )
                }),
        )
    }
}
