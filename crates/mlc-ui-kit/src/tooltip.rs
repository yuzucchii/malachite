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
        move |_, cx| cx.new(|_| Tooltip { text: text.clone(), meta: None }).into()
    }

    /// Tooltip with a secondary hint, e.g. `Tooltip::with_meta("Palette", "⌘K")`.
    pub fn with_meta(
        text: impl Into<SharedString>,
        meta: impl Into<SharedString>,
    ) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
        let text = text.into();
        let meta = meta.into();
        move |_, cx| cx.new(|_| Tooltip { text: text.clone(), meta: Some(meta.clone()) }).into()
    }
}

impl Render for Tooltip {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        div()
            .pl(px(8.))
            .pt(px(6.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(t.metrics.gap)
                    .px(px(8.))
                    .py(px(4.))
                    .rounded(t.metrics.radius_sm + px(2.))
                    .bg(t.colors.elevated)
                    .border_1()
                    .border_color(t.colors.border_strong)
                    .shadow_md()
                    .text_size(t.metrics.text_sm)
                    .text_color(t.colors.text)
                    .font_family(t.fonts.ui.clone())
                    .child(self.text.clone())
                    .when_some(self.meta.clone(), |d, m| {
                        d.child(div().text_color(t.colors.text_faint).child(m))
                    }),
            )
    }
}
