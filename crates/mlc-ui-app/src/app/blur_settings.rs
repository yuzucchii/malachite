//! Settings > Layout & appearance > Transparency: the window and widget see-through sliders and the blur switch.
//!
//! The choice lives in the theme crate's [`Translucency`] global (the theme derives the pane colors and the
//! frame tint from it, clamped to a floor that keeps text readable) and is persisted under its own setting,
//! `ui.translucency`, next to `ui.appearance`. Reduce transparency and high contrast (the [`ReduceEffects`]
//! global) override it: panes and window go solid, the sliders are disabled and say why.
//!
//! Wiring: [`load`] runs once when the root is built (installs the defaults, so a first launch is already
//! translucent, loads the saved choice and re-applies the surfaces whenever `ReduceEffects` changes, which is
//! also how a zoom or contrast change, which rebuilds the theme from solid colors, gets its translucency back).
//! [`section`] is the one block `layout_view` shows.
//!
//! The module is declared in `chrome.rs` (`#[path]`) because `app.rs` is not part of this package.

use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{App, Context, Div, FontWeight, Global, InteractiveElement as _, ParentElement as _, Styled as _, Task, div, px};
use mlc_ui_kit::{Slider, Switch};
use mlc_ui_state::AppStore;
use mlc_ui_theme::{ActiveTheme as _, ReduceEffects, Translucency, refresh_surfaces};
use serde_json::Value;

use super::super::MalachiteRoot;
use super::super::settings::{ROW_INSET, SECTION_INNER, line, stack, table};

/// Setting key the choice is persisted under.
pub const TRANSLUCENCY_SETTING: &str = "ui.translucency";

/// The person changed a value before the saved one arrived: theirs wins (same rule as `ui.appearance`).
struct Touched;
impl Global for Touched {}

/// The observer is installed once per process.
struct Installed;
impl Global for Installed {}

/// The save waiting out its debounce; replacing it cancels the older one.
struct PendingSave(#[allow(dead_code)] Task<()>);
impl Global for PendingSave {}

/// Lenient parse of the persisted value: anything unusable is the default for the theme.
pub fn from_value(value: &Value, default: Translucency) -> Translucency {
    let num = |k: &str, d: f32| value.get(k).and_then(Value::as_f64).map(|v| v as f32).unwrap_or(d);
    Translucency {
        window: num("window", default.window),
        widget: num("widget", default.widget),
        blur: value.get("blur").and_then(Value::as_bool).unwrap_or(default.blur),
    }
}

fn to_value(t: Translucency) -> Value {
    serde_json::json!({ "window": t.window, "widget": t.widget, "blur": t.blur })
}

fn reduced(cx: &App) -> bool {
    cx.try_global::<ReduceEffects>().is_some_and(|r| r.0)
}

/// The choice in force (clamped to the theme's floors), whatever Reduce Effects says.
fn current(cx: &App) -> Translucency {
    let appearance = cx.theme().appearance;
    cx.try_global::<Translucency>().copied().unwrap_or_else(|| Translucency::default_for(appearance)).clamped(appearance)
}

/// Re-derive the theme surfaces and the window background from the choice and Reduce Effects.
fn apply(cx: &mut App) {
    refresh_surfaces(cx);
    let background = current(cx).window_background(reduced(cx));
    for handle in cx.windows() {
        // A window that is closing or mid-update is skipped; it asks for its background again when it opens.
        let _ = handle.update(cx, |_, window, _| window.set_background_appearance(background));
    }
    cx.refresh_windows();
}

/// Install the defaults, the observer and the saved choice. Call once per root, after the store exists.
pub(in crate::app) fn load(cx: &mut App) {
    if cx.try_global::<Installed>().is_none() {
        cx.set_global(Installed);
        cx.set_global(Translucency::default_for(cx.theme().appearance));
        // Fires after `appearance::apply` (it sets the global last), so the window background and the pane
        // colors it just reset are corrected before the next frame.
        cx.observe_global::<ReduceEffects>(apply).detach();
    }
    apply(cx);
    let store = AppStore::global(cx);
    let task = store.update(cx, |s, cx| s.get_setting(TRANSLUCENCY_SETTING.into(), cx));
    cx.spawn(async move |cx| match task.await {
        Ok(Some(value)) => cx.update(|cx| {
            if cx.try_global::<Touched>().is_none() {
                let saved = from_value(&value, Translucency::default_for(cx.theme().appearance));
                cx.set_global(saved);
                apply(cx);
            }
        }),
        Ok(None) => {}
        Err(e) => tracing::warn!("could not load the saved transparency: {e}"),
    })
    .detach();
}

/// Change the choice: applied at once, saved after a short pause (a drag fires once per step).
fn change(cx: &mut App, edit: impl FnOnce(&mut Translucency)) {
    let mut t = current(cx);
    edit(&mut t);
    cx.set_global(Touched);
    cx.set_global(t);
    apply(cx);
    let saving = cx.spawn(async move |cx| {
        cx.background_executor().timer(Duration::from_millis(350)).await;
        cx.update(|cx| {
            let value = to_value(current(cx));
            let store = AppStore::global(cx);
            store.update(cx, |s, cx| s.set_setting(TRANSLUCENCY_SETTING.into(), value, cx)).detach();
        });
    });
    cx.set_global(PendingSave(saving));
}

fn row(title: &'static str, description: String, control: impl gpui::IntoElement, first: bool, cx: &Context<MalachiteRoot>) -> Div {
    let t = cx.theme();
    stack()
        .gap(px(8.))
        .py(px(12.))
        .px(px(ROW_INSET))
        .when(!first, |r| r.border_t_1().border_color(t.colors.border))
        .child(
            line()
                .gap(px(16.))
                .child(
                    stack()
                        .flex_1()
                        .min_w_0()
                        .gap(px(3.))
                        .child(div().font_weight(FontWeight::MEDIUM).child(title))
                        .child(div().text_size(t.metrics.text_sm).text_color(t.colors.text_muted).child(description)),
                )
                .child(control),
        )
}

/// The "Transparency" block of the Layout & appearance page.
pub(in crate::app) fn section(cx: &Context<MalachiteRoot>) -> Div {
    let t = cx.theme();
    let c = &t.colors;
    let solid = reduced(cx);
    let tr = current(cx);
    let floors = Translucency::floors(t.appearance);
    let transparency = ((1. - tr.window) * 100.).round();
    let max_transparency = ((1. - floors.window) * 100.).round();
    let opacity = (tr.widget * 100.).round();
    let off = |on: &str| if solid { "Off while Reduce transparency or High contrast is on.".to_string() } else { on.to_string() };
    let readout = |text: String| div().w(px(48.)).text_right().font_weight(FontWeight::MEDIUM).child(text);

    let window = row(
        "Window transparency",
        off("How much of the desktop shows through the window frame."),
        line()
            .gap(px(10.))
            .debug_selector(|| "settings:transparency:window".into())
            .child(
                div().w(px(180.)).child(
                    Slider::new("translucency-window")
                        .value(transparency)
                        .range(0., max_transparency)
                        .step(1.)
                        .disabled(solid)
                        .aria_label("Window transparency, percent")
                        .on_change(|v: &f32, _, cx| change(cx, |t| t.window = 1. - *v / 100.)),
                ),
            )
            .child(readout(format!("{transparency}%"))),
        true,
        cx,
    );
    let widgets = row(
        "Widget opacity",
        off(&format!("How solid panes and the sidebar are. Never below {}% so text stays readable.", (floors.widget * 100.).round())),
        line()
            .gap(px(10.))
            .debug_selector(|| "settings:transparency:widget".into())
            .child(
                div().w(px(180.)).child(
                    Slider::new("translucency-widget")
                        .value(opacity)
                        .range((floors.widget * 100.).round(), 100.)
                        .step(1.)
                        .disabled(solid)
                        .aria_label("Widget opacity, percent")
                        .on_change(|v: &f32, _, cx| change(cx, |t| t.widget = *v / 100.)),
                ),
            )
            .child(readout(format!("{opacity}%"))),
        false,
        cx,
    );
    let blur = row(
        "Blur",
        off("Blur the desktop behind the window. Off keeps it see-through but sharp."),
        div().debug_selector(|| "settings:switch:translucency-blur".into()).child(
            Switch::new("translucency-blur", tr.blur && !solid)
                .aria_label("Blur")
                .disabled(solid)
                .on_change(|on: &bool, _, cx| change(cx, |t| t.blur = *on)),
        ),
        false,
        cx,
    );
    stack()
        .flex_none()
        .gap(px(SECTION_INNER))
        .child(line().h(px(32.)).font_weight(FontWeight::SEMIBOLD).text_size(t.metrics.text_lg).child("Transparency"))
        .child(table(c).child(window).child(widgets).child(blur))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_value_is_lenient_and_the_theme_clamps_it() {
        let d = Translucency::default_for(mlc_ui_theme::Appearance::Dark);
        assert_eq!(from_value(&serde_json::json!("nope"), d), d);
        let v = from_value(&serde_json::json!({ "widget": 0.9, "blur": false }), d);
        assert_eq!((v.window, v.widget, v.blur), (d.window, 0.9, false));
        // A hand-edited out-of-range value cannot make text unreadable: applying clamps it.
        let wild = from_value(&serde_json::json!({ "window": 0.0, "widget": 0.0 }), d);
        let clamped = wild.clamped(mlc_ui_theme::Appearance::Dark);
        assert!(clamped.window >= 0.6 && clamped.widget >= 0.6);
        assert_eq!(from_value(&to_value(d), d), d);
    }
}
