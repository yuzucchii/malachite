//! Settings > Layout > "New widgets open as": the placement style that decides only where a NEW
//! widget lands when it is opened (split, Fibonacci, master and stack, columns, rows, carousel,
//! tabbed). It never rearranges widgets that already exist; those move by drag and the four
//! arrows. Persisted under `ui.placement`; the dock applies it (`Dock::set_placement`).
use std::sync::atomic::{AtomicBool, Ordering};

use gpui::{ClickEvent, Context, Div, FontWeight, Role, StatefulInteractiveElement as _, Window, div, prelude::*, px};
use mlc_ui_theme::ActiveTheme as _;
use mlc_ui_workspace::PlacementStyle;
use serde_json::{Value, json};

use super::MalachiteRoot;
use super::settings::{SECTION_INNER, line, stack, table};

/// Setting key the choice is persisted under.
pub const PLACEMENT_SETTING: &str = "ui.placement";

/// The person picked a style in this run: a slower `get_setting` answer must not undo it.
static CHOSEN: AtomicBool = AtomicBool::new(false);

/// Lenient parse of the saved value: anything unknown keeps the default (`Split`).
pub fn style_from_value(value: &Value) -> Option<PlacementStyle> {
    value.get("style").and_then(Value::as_str).map(PlacementStyle::from_key)
}

/// The "New widgets open as" block of the Layout page.
pub(super) fn section(current: PlacementStyle, cx: &Context<MalachiteRoot>) -> Div {
    let t = cx.theme();
    let c = &t.colors;
    let (hover, accent) = (c.hover, c.accent);
    let rows = PlacementStyle::ALL.into_iter().enumerate().map(|(i, style)| {
        let selected = style == current;
        // "[A|B/C]  text": the pictogram in a fixed-width column, then the sentence.
        let (picto, text) = style.description().split_once("  ").unwrap_or(("", style.description()));
        line()
            .id(("placement-style", i))
            .role(Role::RadioButton)
            .aria_label(format!("{}: {text}", style.label()))
            .aria_selected(selected)
            .debug_selector(move || format!("settings:placement:{}", style.key()))
            .focusable()
            .tab_stop(true)
            .cursor_pointer()
            .gap(px(12.))
            .px(px(14.))
            .py(px(9.))
            .border_t_1()
            .border_color(c.border)
            .bg(if selected { c.accent_subtle } else { gpui::transparent_black() })
            .hover(move |s| s.bg(hover))
            .focus_visible(move |s| s.border_color(accent))
            .child(
                div()
                    .w(px(96.))
                    .flex_none()
                    .font_family(t.mono_font().family.clone())
                    .text_size(t.metrics.text_sm)
                    .text_color(if selected { c.accent } else { c.text_faint })
                    .child(picto.to_string()),
            )
            .child(
                stack()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.))
                    .child(div().font_weight(if selected { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM }).child(style.label()))
                    .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(text.to_string())),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| this.set_placement(style, window, cx)))
    });
    stack()
        .flex_none()
        .gap(px(SECTION_INNER))
        .child(line().h(px(32.)).font_weight(FontWeight::SEMIBOLD).text_size(t.metrics.text_lg).child("New widgets open as"))
        .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(
            "Decides only where a NEW widget lands. Widgets that are already open never move because of it; drag them or use the arrows.",
        ))
        .child(table(c).children(rows))
}

impl MalachiteRoot {
    /// Change the placement style: applied to the dock at once and persisted (`ui.placement`).
    pub(super) fn set_placement(&mut self, style: PlacementStyle, _window: &mut Window, cx: &mut Context<Self>) {
        CHOSEN.store(true, Ordering::Relaxed);
        self.dock.update(cx, |d, cx| d.set_placement(style, cx));
        self.store.update(cx, |s, cx| s.set_setting(PLACEMENT_SETTING.into(), json!({ "style": style.key() }), cx)).detach();
        cx.notify();
    }

    /// Fetch `ui.placement` and apply it unless the person already picked a style.
    pub(super) fn load_placement(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let task = self.store.update(cx, |s, cx| s.get_setting(PLACEMENT_SETTING.into(), cx));
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, _, cx| match result {
                Ok(Some(value)) if !CHOSEN.load(Ordering::Relaxed) => {
                    if let Some(style) = style_from_value(&value) {
                        this.dock.update(cx, |d, cx| d.set_placement(style, cx));
                        cx.notify();
                    }
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("could not load the saved placement style: {e}"),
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
        assert_eq!(style_from_value(&json!({"style": "fibonacci"})), Some(PlacementStyle::Fibonacci));
        assert_eq!(style_from_value(&json!({"style": "blob"})), Some(PlacementStyle::Split));
        assert_eq!(style_from_value(&json!("tabbed")), None);
        assert_eq!(style_from_value(&json!({})), None);
    }
}
