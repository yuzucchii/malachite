//! [`EffortSlider`]: how hard an agent thinks, from the weakest level its model has to the strongest, then Pragma, set
//! apart as the last stop (docs/specs/pragma.md §5, §6). **Owner: package C (`slider`).**
//!
//! * The stops are the caller's (`mlc_protocol::pragma::effort_stops`): the kit knows nothing of models. At most one stop
//!   is the fire stop ([`EffortStop::fire`]), and it is the last.
//! * Controlled: [`EffortSlider::selected`] is what is in force. While a press lasts the thumb follows the pointer from
//!   stop to stop by itself; [`EffortSlider::on_choose`] is called **once**, with the index of the stop, when the press
//!   ends on another stop than the selected one, or for each key that moves it. The caller stores the choice (or asks
//!   first) and passes the new `selected`; when it does not, the thumb goes back.
//! * [`EffortSlider::asking`]: the thumb rests on the fire stop while a question is open and nothing is stored yet: it
//!   glows, it does not burn.
//! * With the fire stop selected and not asking, the track and the thumb burn (`flames.rs`).
//!
//! PLACEHOLDER from the contracts package: the body is a plain [`crate::Slider`] with the stops as markers. The public
//! items keep their signatures.

use std::rc::Rc;

use gpui::{App, ElementId, Pixels, SharedString, Window, div, prelude::*, px};

use crate::Slider;

/// One stop of the slider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffortStop {
    /// "Low", "Extra high", "Pragma".
    pub label: SharedString,
    /// The stop that burns (Pragma): drawn apart from the others.
    pub fire: bool,
    /// Why it cannot be chosen (shown as its tooltip and read out); `None`: it can.
    pub blocked: Option<SharedString>,
}

impl EffortStop {
    pub fn new(label: impl Into<SharedString>) -> Self { Self { label: label.into(), fire: false, blocked: None } }
    /// The last stop, which burns.
    pub fn fire(label: impl Into<SharedString>) -> Self { Self { label: label.into(), fire: true, blocked: None } }
    pub fn blocked(mut self, reason: Option<impl Into<SharedString>>) -> Self {
        self.blocked = reason.map(Into::into);
        self
    }
}

type ChooseHandler = Rc<dyn Fn(&usize, &mut Window, &mut App)>;

/// See the module documentation. As wide as its container; [`EffortSlider::least_width`] is what it needs.
#[derive(IntoElement)]
pub struct EffortSlider {
    id: ElementId,
    stops: Vec<EffortStop>,
    selected: Option<usize>,
    asking: bool,
    disabled: Option<SharedString>,
    labels: bool,
    on_choose: Option<ChooseHandler>,
}

impl EffortSlider {
    pub fn new(id: impl Into<ElementId>, stops: Vec<EffortStop>) -> Self {
        Self { id: id.into(), stops, selected: None, asking: false, disabled: None, labels: false, on_choose: None }
    }
    /// The stop in force; `None`: the model's own default, which nothing names (a hollow thumb at the start).
    pub fn selected(mut self, selected: Option<usize>) -> Self {
        self.selected = selected;
        self
    }
    /// The thumb waits on the fire stop for the answer to a question (nothing is stored yet).
    pub fn asking(mut self, asking: bool) -> Self {
        self.asking = asking;
        self
    }
    /// The effort cannot be changed: the slider is dimmed and shows why.
    pub fn disabled(mut self, reason: Option<impl Into<SharedString>>) -> Self {
        self.disabled = reason.map(Into::into);
        self
    }
    /// Show every stop's label under the track (the roomy form); without, only the one the thumb is on is named.
    pub fn labels(mut self, labels: bool) -> Self {
        self.labels = labels;
        self
    }
    /// Called with the index of the stop the person chose: once when a press ends, once per key that moves the thumb.
    /// Never for the selected stop and never for a blocked one.
    pub fn on_choose(mut self, f: impl Fn(&usize, &mut Window, &mut App) + 'static) -> Self {
        self.on_choose = Some(Rc::new(f));
        self
    }
    /// The least width that keeps `stops` stops apart enough to press (without labels).
    pub fn least_width(stops: usize) -> Pixels { px(24. + 18. * stops.max(1) as f32) }
}

impl RenderOnce for EffortSlider {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let Self { id, stops, selected, asking, disabled, labels, on_choose } = self;
        let last = stops.len().saturating_sub(1);
        let at = if asking { last } else { selected.unwrap_or(0).min(last) };
        let markers: Vec<(f32, SharedString)> = if labels { stops.iter().enumerate().map(|(i, s)| (i as f32, s.label.clone())).collect() } else { Vec::new() };
        let name = stops.get(at).map(|s| s.label.clone()).unwrap_or_default();
        let blocked: Vec<bool> = stops.iter().map(|s| s.blocked.is_some()).collect();
        let mut slider = Slider::new(id)
            .range(0., last as f32)
            .step(1.)
            .value(at as f32)
            .markers(markers)
            .aria_label(format!("Effort, {name}"))
            .disabled(disabled.is_some());
        if let Some(f) = on_choose.filter(|_| disabled.is_none()) {
            slider = slider.on_change(|_, _, _| {}).on_release(move |v, window, cx| {
                let to = v.round().max(0.) as usize;
                if Some(to) != selected && !blocked.get(to).copied().unwrap_or(true) {
                    f(&to, window, cx)
                }
            });
        }
        div().w_full().min_w_0().child(slider)
    }
}
