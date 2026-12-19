//! Settings > Layout & appearance > Corners: how rounded corners are drawn (G2 smooth by default,
//! G1 round, or square with barely rounded corners). Persisted under `ui.corners`; the choice is
//! a process-wide theme preference (`mlc_ui_theme::set_corner_style`), so it survives zoom,
//! contrast and light/dark rebuilds of the theme.
use std::sync::atomic::{AtomicBool, Ordering};

use gpui::{ClickEvent, Context, Div, FontWeight, Role, StatefulInteractiveElement as _, Window, div, prelude::*, px};
use mlc_ui_kit::corner::{CornerStyle, surface};
use mlc_ui_theme::{ActiveTheme as _, corner_style, set_corner_style};
use serde_json::{Value, json};

use super::MalachiteRoot;
use super::settings::{ROW_HEIGHT, ROW_INSET, line, stack};

/// Setting key the choice is persisted under.
pub const CORNER_SETTING: &str = "ui.corners";

/// The person picked a style in this run: a slower `get_setting` answer must not undo it.
static CHOSEN: AtomicBool = AtomicBool::new(false);

/// Lenient parse of the persisted value: anything unknown keeps the default.
pub fn style_from_value(value: &Value) -> Option<CornerStyle> {
    value.get("style").and_then(Value::as_str).and_then(CornerStyle::from_id)
}

fn blurb(style: CornerStyle) -> &'static str {
    match style {
        CornerStyle::Smooth => "Continuous curve that eases into the edge",
        CornerStyle::Round => "Plain circular arcs",
        CornerStyle::Square => "Square, with barely rounded corners",
    }
}

/// The settings row: title, and one choice per style with a tiny preview of its shape.
pub(super) fn row(cx: &Context<MalachiteRoot>) -> Div {
    let t = cx.theme();
    let c = &t.colors;
    let current = corner_style();
    let choices = CornerStyle::ALL.into_iter().enumerate().map(|(i, style)| {
        let selected = style == current;
        // The preview is drawn in its own style, whatever is active, with a fixed radius token.
        let preview = surface(div().w(px(36.)).h(px(24.)))
            .style(style)
            .radius(px(10.))
            .fill(if selected { c.accent_subtle } else { c.hover })
            .stroke(if selected { c.accent } else { c.border_strong });
        let (hover, accent) = (c.hover, c.accent);
        line()
            .id(("corner-style", i))
            .role(Role::RadioButton)
            .aria_label(format!("{} corners: {}", style.label(), blurb(style)))
            .aria_selected(selected)
            .debug_selector(move || format!("settings:corners:{}", style.id()))
            .focusable()
            .tab_stop(true)
            .cursor_pointer()
            .flex_col()
            .gap(px(6.))
            .px(px(10.))
            .py(px(8.))
            .rounded(t.metrics.radius_sm)
            .border_1()
            .border_color(if selected { c.border_strong } else { gpui::transparent_black() })
            .hover(move |s| s.bg(hover))
            .focus_visible(move |s| s.border_color(accent))
            .child(preview)
            .child(
                div()
                    .text_size(t.metrics.text_xs)
                    .font_weight(if selected { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                    .text_color(if selected { c.text } else { c.text_muted })
                    .child(style.label()),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| this.set_corners(style, window, cx)))
            .tooltip(mlc_ui_kit::Tooltip::text(blurb(style)))
    });
    line()
        .min_h(px(ROW_HEIGHT + 10.))
        .gap(px(16.))
        .py(px(12.))
        .px(px(ROW_INSET))
        .border_t_1()
        .border_color(c.border)
        .child(
            stack()
                .flex_1()
                .min_w_0()
                .gap(px(3.))
                .child(div().font_weight(FontWeight::MEDIUM).child("Corners"))
                .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(blurb(current))),
        )
        .child(line().gap(px(6.)).children(choices))
}

impl MalachiteRoot {
    /// Change the corner style: applied at once and persisted (`ui.corners`).
    pub(super) fn set_corners(&mut self, style: CornerStyle, _window: &mut Window, cx: &mut Context<Self>) {
        CHOSEN.store(true, Ordering::Relaxed);
        if style == corner_style() {
            return;
        }
        set_corner_style(style, cx);
        cx.refresh_windows();
        self.store.update(cx, |s, cx| s.set_setting(CORNER_SETTING.into(), json!({ "style": style.id() }), cx)).detach();
        cx.notify();
    }

    /// Fetch `ui.corners` and apply it unless the person already picked a style.
    pub(super) fn load_corners(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let task = self.store.update(cx, |s, cx| s.get_setting(CORNER_SETTING.into(), cx));
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |_, _, cx| match result {
                Ok(Some(value)) if !CHOSEN.load(Ordering::Relaxed) => {
                    if let Some(style) = style_from_value(&value)
                        && style != corner_style()
                    {
                        set_corner_style(style, cx);
                        cx.refresh_windows();
                        cx.notify();
                    }
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("could not load the saved corner style: {e}"),
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_value_parses_leniently() {
        assert_eq!(style_from_value(&json!({"style": "round"})), Some(CornerStyle::Round));
        assert_eq!(style_from_value(&json!({"style": "blob"})), None);
        assert_eq!(style_from_value(&json!("square")), None);
        assert_eq!(style_from_value(&json!({})), None);
    }
}
