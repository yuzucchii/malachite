//! Theme, accent, text size, reading width, high contrast and reduced transparency: persisted in the
//! `ui.appearance` setting and applied to the theme, the frost layers and the
//! window background.
use gpui::{App, Context, Window, WindowBackgroundAppearance};
use mlc_ui_theme::{Accent, ReadingWidth, ReduceEffects, Theme, set_accent, set_reading_width};
use serde_json::{Value, json};

use super::MalachiteRoot;

/// Setting key the appearance is persisted under.
pub const APPEARANCE_SETTING: &str = "ui.appearance";
/// Text size steps (see [`Theme::desktop_for`]).
pub const ZOOM_RANGE: std::ops::RangeInclusive<i8> = -1..=4;

/// The person's appearance choices (one per window; the theme global follows
/// the window that changed it last).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Appearance {
    /// Type-scale steps, clamped to [`ZOOM_RANGE`].
    pub zoom: i8,
    pub contrast: bool,
    pub reduce_transparency: bool,
    /// The light theme instead of the dark one.
    pub light: bool,
    pub accent: Accent,
    /// How long a line of a conversation gets.
    pub width: ReadingWidth,
}

impl Appearance {
    /// Paint the window solid (no desktop blur behind the frame).
    pub fn opaque(&self) -> bool {
        self.contrast || self.reduce_transparency
    }

    /// Lenient parse of the persisted value: missing or bad fields keep their default.
    pub fn from_value(value: &Value) -> Self {
        Appearance {
            zoom: value.get("zoom").and_then(Value::as_i64).map(|z| z.clamp(-1, 4) as i8).unwrap_or(0),
            contrast: value.get("contrast").and_then(Value::as_bool).unwrap_or(false),
            reduce_transparency: value.get("reduce_transparency").and_then(Value::as_bool).unwrap_or(false),
            light: value.get("theme").and_then(Value::as_str) == Some("light"),
            accent: value.get("accent").and_then(Value::as_str).and_then(Accent::from_id).unwrap_or_default(),
            width: value.get("reading_width").and_then(Value::as_str).and_then(ReadingWidth::from_id).unwrap_or_default(),
        }
    }

    pub fn to_value(self) -> Value {
        json!({
            "zoom": self.zoom,
            "contrast": self.contrast,
            "reduce_transparency": self.reduce_transparency,
            "theme": if self.light { "light" } else { "dark" },
            "accent": self.accent.id(),
            "reading_width": self.width.id(),
        })
    }

    /// The same appearance with `zoom` moved by `step` (clamped).
    pub fn zoomed(self, step: i8) -> Self {
        Appearance { zoom: (self.zoom + step).clamp(*ZOOM_RANGE.start(), *ZOOM_RANGE.end()), ..self }
    }
}

/// Install `a` app-wide: the theme with its accent, metrics and contrast, the
/// frost shade and the window background.
pub(super) fn apply(a: Appearance, window: &mut Window, cx: &mut App) {
    let base = if a.light { mlc_ui_theme::Appearance::Light } else { mlc_ui_theme::Appearance::Dark };
    set_accent(a.accent);
    set_reading_width(a.width);
    cx.set_global(Theme::desktop_for(base, a.zoom, a.contrast));
    cx.set_global(ReduceEffects(a.opaque()));
    window.set_background_appearance(if a.opaque() { WindowBackgroundAppearance::Opaque } else { WindowBackgroundAppearance::Blurred });
    #[cfg(target_os = "macos")]
    window.set_traffic_light_position(super::titlebar::traffic_light_position(mlc_ui_theme::ActiveTheme::theme(cx).metrics.caption_height()));
    cx.refresh_windows();
}

impl MalachiteRoot {
    /// The window's appearance.
    pub fn appearance(&self) -> Appearance {
        self.appearance
    }

    /// Change the appearance: applied at once and persisted (`ui.appearance`).
    pub fn set_appearance(&mut self, a: Appearance, window: &mut Window, cx: &mut Context<Self>) {
        let a = a.zoomed(0);
        self.user_changed_appearance = true;
        if a == self.appearance {
            return;
        }
        self.appearance = a;
        apply(a, window, cx);
        self.store.update(cx, |s, cx| s.set_setting(APPEARANCE_SETTING.into(), a.to_value(), cx)).detach();
        cx.notify();
    }

    /// Text size: `step` 0 resets it.
    pub fn zoom(&mut self, step: i8, window: &mut Window, cx: &mut Context<Self>) {
        let a = if step == 0 { Appearance { zoom: 0, ..self.appearance } } else { self.appearance.zoomed(step) };
        self.set_appearance(a, window, cx);
    }

    pub fn toggle_contrast(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let a = Appearance { contrast: !self.appearance.contrast, ..self.appearance };
        self.set_appearance(a, window, cx);
    }

    pub fn toggle_reduce_transparency(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let a = Appearance { reduce_transparency: !self.appearance.reduce_transparency, ..self.appearance };
        self.set_appearance(a, window, cx);
    }

    /// Fetch `ui.appearance` and apply it unless the user already changed it.
    pub(super) fn load_appearance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let task = self.store.update(cx, |s, cx| s.get_setting(APPEARANCE_SETTING.into(), cx));
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(Some(value)) if !this.user_changed_appearance => {
                    let a = Appearance::from_value(&value);
                    if a != this.appearance {
                        this.appearance = a;
                        apply(a, window, cx);
                        cx.notify();
                    }
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("could not load the saved appearance: {e}"),
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appearance_round_trips_and_clamps() {
        let a = Appearance {
            zoom: 3,
            contrast: true,
            reduce_transparency: false,
            light: true,
            accent: Accent::Teal,
            width: ReadingWidth::Wide,
        };
        assert_eq!(Appearance::from_value(&a.to_value()), a);
        assert!(a.opaque());
        assert_eq!(Appearance::from_value(&json!({"zoom": 99})).zoom, 4);
        assert_eq!(Appearance::from_value(&json!("nope")), Appearance::default());
        // What an older version saved, and a colour this one does not know.
        assert_eq!(Appearance::from_value(&json!({"zoom": 1, "accent": "beige"})), Appearance { zoom: 1, ..Default::default() });
        assert_eq!(Appearance::default().zoomed(-5).zoom, -1);
        assert_eq!(Appearance::default().zoomed(9).zoom, 4);
        assert!(!Appearance::default().opaque());
    }
}
