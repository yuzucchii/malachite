//! [`AudioBar`]: a player bar for an audio file: play / pause, a seek bar, `elapsed / total` and the file name,
//! with room for actions. Stateless: the caller passes whether it is playing and how far, and takes the clicks.
//! Without a way to play (`on_toggle` unset) the bar shows the name and the actions only.

use std::rc::Rc;

use gpui::{AnyElement, App, ClickEvent, ElementId, SharedString, Window, div, prelude::*, px};
use mlc_ui_theme::ActiveTheme;

use crate::button::{ButtonSize, ButtonVariant, IconButton};
use crate::display::{Label, LabelColor};
use crate::slider::Slider;
use crate::icons;

type ToggleHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;
type SeekHandler = Rc<dyn Fn(f64, &mut Window, &mut App)>;

/// Seconds as `m:ss` / `h:mm:ss`.
pub fn clock(secs: f64) -> String {
    if !secs.is_finite() || secs < 0. {
        return "--:--".into();
    }
    let s = secs.round() as u64;
    let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

/// A player bar. See the module documentation.
#[derive(IntoElement)]
pub struct AudioBar {
    id: ElementId,
    name: SharedString,
    detail: Option<SharedString>,
    playing: bool,
    elapsed: f64,
    total: Option<f64>,
    on_toggle: Option<ToggleHandler>,
    on_seek: Option<SeekHandler>,
    note: Option<SharedString>,
    actions: Vec<AnyElement>,
}

impl AudioBar {
    pub fn new(id: impl Into<ElementId>, name: impl Into<SharedString>) -> Self {
        Self { id: id.into(), name: name.into(), detail: None, playing: false, elapsed: 0., total: None, on_toggle: None, on_seek: None, note: None, actions: Vec::new() }
    }
    /// Text after the name (size, type).
    pub fn detail(mut self, detail: impl Into<SharedString>) -> Self {
        self.detail = Some(detail.into());
        self
    }
    pub fn playing(mut self, playing: bool) -> Self {
        self.playing = playing;
        self
    }
    pub fn progress(mut self, elapsed: f64, total: Option<f64>) -> Self {
        self.elapsed = elapsed;
        self.total = total;
        self
    }
    pub fn on_toggle(mut self, f: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_toggle = Some(Rc::new(f));
        self
    }
    /// Seeking (the bar is read-only without it). Called with the new position in seconds.
    pub fn on_seek(mut self, f: impl Fn(f64, &mut Window, &mut App) + 'static) -> Self {
        self.on_seek = Some(Rc::new(f));
        self
    }
    pub fn note(mut self, note: impl Into<SharedString>) -> Self {
        self.note = Some(note.into());
        self
    }
    pub fn action(mut self, action: impl IntoElement) -> Self {
        self.actions.push(action.into_any_element());
        self
    }
}

impl RenderOnce for AudioBar {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let can_play = self.on_toggle.is_some();
        let total = self.total.filter(|d| d.is_finite() && *d > 0.);
        let elapsed = if let Some(d) = total { self.elapsed.clamp(0., d) } else { self.elapsed.max(0.) };
        let time = match total {
            Some(d) => format!("{} / {}", clock(elapsed), clock(d)),
            None if self.playing => clock(elapsed),
            None => "--:--".to_string(),
        };
        let toggle_id = ElementId::from((self.id.clone(), "toggle"));
        let seek_id = ElementId::from((self.id.clone(), "seek"));
        let on_toggle = self.on_toggle;
        let on_seek = self.on_seek;
        div()
            .id(self.id)
            .flex()
            .flex_col()
            .gap(px(4.))
            .max_w(px(520.))
            .px(px(10.))
            .py(px(8.))
            .rounded(t.metrics.radius)
            .border_1()
            .border_color(c.border)
            .bg(c.surface)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div().flex_none().font_family(icons::FONT).text_color(c.accent).text_size(t.metrics.text_lg).child(icons::AUDIO),
                    )
                    .child(div().flex_1().min_w_0().truncate().text_size(t.metrics.text_sm).text_color(c.text).child(self.name))
                    .when_some(self.detail, |d, s| d.child(Label::faint(s).small())),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        {
                            let mut b = IconButton::new(toggle_id, if self.playing { icons::PAUSE } else { icons::PLAY })
                                .variant(ButtonVariant::Subtle)
                                .size(ButtonSize::Sm)
                                .disabled(!can_play)
                                .tooltip(if self.playing { "Pause" } else { "Play" });
                            if let Some(f) = on_toggle {
                                b = b.on_click(move |e, w, cx| f(e, w, cx));
                            }
                            b
                        },
                    )
                    .child(
                        div().flex_1().min_w(px(80.)).child(
                            {
                                let mut s = Slider::new(seek_id)
                                    .range(0., total.unwrap_or(1.) as f32)
                                    .step(0.)
                                    .value(if total.is_some() { elapsed as f32 } else { 0. })
                                    .disabled(on_seek.is_none() || total.is_none())
                                    .aria_label("Playback position");
                                if let Some(f) = on_seek {
                                    s = s.on_release(move |v, w, cx| f(*v as f64, w, cx));
                                }
                                s
                            },
                        ),
                    )
                    .child(div().flex_none().w(px(84.)).child(Label::faint(time).small()))
                    .children(self.actions),
            )
            .when_some(self.note, |d, n| d.child(Label::new(n).color(LabelColor::Faint).small()))
    }
}

#[cfg(test)]
mod tests {
    use super::clock;

    #[test]
    fn clock_formats() {
        assert_eq!(clock(0.), "0:00");
        assert_eq!(clock(59.6), "1:00");
        assert_eq!(clock(3600.), "1:00:00");
        assert_eq!(clock(f64::INFINITY), "--:--");
    }
}
