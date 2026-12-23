//! The effort slider of the composer (docs/specs/pragma.md §5): the levels of the model the message goes to, weakest
//! first, then Pragma. With room for it the slider stands in the control row; without, a chip there names the level and
//! opens the slider in a popover.
//!
//! * A level is stored at once ([`AppStore::set_effort`]); the thumb shows the new one while the daemon is asked, and
//!   goes back when it refuses (the reason is shown above the composer, as for a refused model).
//! * Pragma asks first, unless the owner switched the question off: a popover at the slider with the terms
//!   ([`StoreState::pragma_terms`]). Only its button switches Pragma on; anything else leaves the effort as it was.
//! * The picker's effort rows go through the same [`ChatWidget::choose_effort`].

use std::collections::HashMap;

use gpui::{ClickEvent, FocusHandle, MouseButton};
use mlc_protocol::pragma::{self, is_pragma};
use mlc_protocol::reasoning::ReasoningCaps;
use mlc_ui_kit::{Checkbox, EffortSlider, EffortStop};
use mlc_ui_state::{ManageAction, PragmaTerms, is_unsupported};

use super::*;

/// The slider's popover, the question before Pragma, and the change on its way.
pub(super) struct EffortUi {
    /// The chip's popover with the slider is open.
    open: bool,
    /// The question about Pragma is open for this agent: nothing is stored yet.
    asking: Option<AgentId>,
    /// "Don't ask again" is ticked (it counts only with "Turn on Pragma").
    dont_ask: bool,
    /// The newest change of each agent that the daemon has not answered yet.
    pending: HashMap<AgentId, Change>,
    changes: u64,
    /// `AppStore::spawn_on` last seen: Pragma is closed while it is off.
    pub(super) spawn_on: Option<bool>,
    /// Where the slider or the chip is in this frame: the popover hangs from it.
    pub(super) anchor: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Cancel of the question, else the chip's panel.
    focus: FocusHandle,
}

/// An effort that was chosen and is not in force yet.
struct Change {
    number: u64,
    effort: Option<String>,
    /// The keyboard may only be passing it: it is not sent before [`KEYS_REST`] is over, and never once something else is chosen.
    resting: bool,
}

/// How long the keyboard rests on a level before it is stored: the arrows pass through the levels between.
const KEYS_REST: std::time::Duration = std::time::Duration::from_millis(400);

impl EffortUi {
    pub(super) fn new(cx: &mut Context<ChatWidget>) -> Self {
        Self { open: false, asking: None, dont_ask: false, pending: HashMap::new(), changes: 0, spawn_on: None, anchor: Default::default(), focus: cx.focus_handle().tab_stop(true) }
    }

    /// The chip's slider or the question is shown.
    pub(super) fn is_open(&self) -> bool { self.open || self.asking.is_some() }

    /// Close both; an open question is answered with no.
    pub(super) fn close(&mut self) {
        self.open = false;
        self.asking = None;
        self.dont_ask = false;
    }
}

/// One choice of effort, for the slider and for the picker's rows.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct EffortOption {
    pub(super) label: &'static str,
    pub(super) selected: bool,
    /// What the model does when nothing is asked.
    pub(super) default: bool,
    /// What choosing it stores (`None`: the model's default).
    pub(super) stored: Option<String>,
    /// Why it cannot be chosen (Pragma only).
    pub(super) blocked: Option<&'static str>,
}

impl EffortOption {
    pub(super) fn is_pragma(&self) -> bool { is_pragma(self.stored.as_deref()) }
}

/// What the control row shows about the effort of `agent`.
pub(super) struct EffortView {
    agent: AgentId,
    options: Vec<EffortOption>,
    asking: bool,
    disabled: Option<&'static str>,
}

/// The widths of the three forms.
pub(super) struct EffortWidths {
    pub(super) icon: Pixels,
    /// What the level's name adds to the chip.
    pub(super) word: Pixels,
    /// The slider with the level's name before it.
    pub(super) slider: Pixels,
    /// The place of that name: as wide as the widest, so that the slider stays where it is while the thumb moves.
    name: Pixels,
}

/// Between the level's name and the slider.
const NAME_GAP: f32 = 4.;

impl EffortWidths {
    fn track(&self) -> Pixels { self.slider - self.name - px(NAME_GAP) }
}

/// How the row shows it, by the room there is.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum EffortForm {
    Icon,
    Word,
    Slider,
}

impl EffortView {
    fn selected(&self) -> Option<usize> { self.options.iter().position(|o| o.selected) }

    fn burns(&self) -> bool { self.selected().is_some_and(|i| self.options[i].is_pragma()) }

    /// The name of the level in force; the model's own default may have none.
    fn word(&self) -> &'static str { self.selected().map_or("Effort", |i| self.options[i].label) }

    pub(super) fn widths(&self, window: &Window, cx: &App) -> EffortWidths {
        let width = |text: &str| text_width(text, cx.theme().metrics.text_sm, FontWeight::MEDIUM, window).ceil();
        let word = width(self.word());
        let name = self.options.iter().map(|o| width(o.label)).fold(word, |widest, w| widest.max(w));
        let track = EffortSlider::least_width(self.options.len()).max(px(132.));
        EffortWidths { icon: px(32.), word: px(4.) + word, slider: name + px(NAME_GAP) + track, name }
    }
}

fn effort_error(e: &str) -> String {
    if is_unsupported(e) { "Changing the reasoning effort isn't available yet".into() } else { format!("Could not change the effort: {}", error_text(e)) }
}

/// The fire of Pragma where the slider is not shown.
pub(super) fn flame() -> Div { icon(icons::channel_icon(Some("fire"))) }

impl ChatWidget {
    /// The stored effort of `a`, or the one on its way to the daemon.
    pub(super) fn effort_of<'a>(&'a self, a: &'a AgentInfo) -> Option<&'a str> {
        match self.compose.effort.pending.get(&a.id) {
            Some(change) => change.effort.as_deref(),
            None => a.spec.reasoning_effort.as_deref(),
        }
    }

    /// What `a` can be set to: the choices of its model, then Pragma when the daemon knows it (an agent that is on it
    /// always has it). Empty when the model is not known and its levels would be a guess.
    pub(super) fn effort_options(&self, a: &AgentInfo, cx: &App) -> Vec<EffortOption> {
        let s = self.store.read(cx);
        let effort = self.effort_of(a);
        let on = is_pragma(effort);
        let model = s.models.iter().find(|m| m.provider == a.spec.provider && m.id == a.spec.model);
        let caps = match model {
            Some(m) => picker::reasoning_of(m),
            None if on || (effort.is_none() && !s.models.is_empty()) => ReasoningCaps::none(),
            None => return Vec::new(),
        };
        let block = s.pragma_block(a).filter(|_| !on);
        let default = caps.current(None).unwrap_or_default();
        let stops = pragma::effort_stops(&caps, effort, s.can_pragma());
        let selected = stops.selected;
        stops
            .stops
            .into_iter()
            .enumerate()
            .map(|(i, c)| EffortOption {
                label: c.label,
                selected: selected == Some(i),
                default: c.value == default,
                stored: pragma::stored_effort(&caps, &c.value),
                blocked: block.filter(|_| is_pragma(Some(&c.value))).map(|b| b.reason()),
            })
            .collect()
    }

    /// `None` when there is nothing to choose between.
    pub(super) fn effort_view(&self, a: &AgentInfo, cx: &App) -> Option<EffortView> {
        let options = self.effort_options(a, cx);
        if options.len() < 2 {
            return None;
        }
        let s = self.store.read(cx);
        let disabled = if !s.connection.is_connected() {
            Some("Not connected")
        } else if !s.can(ManageAction::UpdateAgent) {
            Some("Update mlcd to change this")
        } else {
            None
        };
        Some(EffortView { agent: a.id, options, asking: self.compose.effort.asking == Some(a.id), disabled })
    }

    fn effort_slider(&self, id: &'static str, v: &EffortView, in_popover: bool, cx: &Context<Self>) -> EffortSlider {
        let stops = v.options.iter().map(|o| if o.is_pragma() { EffortStop::fire(o.label).blocked(o.blocked) } else { EffortStop::new(o.label) }).collect();
        let agent = v.agent;
        let stored: Vec<Option<String>> = v.options.iter().map(|o| o.stored.clone()).collect();
        let slider = EffortSlider::new(id, stops).selected(v.selected()).asking(v.asking).disabled(v.disabled);
        let slider = match &self.fire {
            Some(fire) => slider.fire_layer(fire, in_popover),
            None => slider,
        };
        slider.on_choose(cx.listener(move |this, ix: &usize, w, cx| {
            if let Some(effort) = stored.get(*ix) {
                this.choose_effort(agent, effort.clone(), w, cx);
            }
        }))
    }

    /// The slider or the chip in the control row.
    pub(super) fn effort_control(&self, v: &EffortView, form: EffortForm, widths: &EffortWidths, show_tips: bool, cx: &Context<Self>) -> AnyElement {
        let anchor = self.compose.effort.anchor.clone();
        let place = div().flex_none().on_children_prepainted(move |bounds, _, _| anchor.set(bounds.first().copied()));
        let t = cx.theme();
        let c = &t.colors;
        let (word, burns) = (v.word(), v.burns());
        if form == EffortForm::Slider {
            let name = div()
                .id("effort-name")
                .flex_none()
                .w(widths.name)
                .text_right()
                .whitespace_nowrap()
                .text_size(t.metrics.text_sm)
                .font_weight(FontWeight::MEDIUM)
                .text_color(if burns { c.warning } else { c.text_muted })
                .when(show_tips && v.selected().is_none(), |d| d.tooltip(Tooltip::text("The model's own default")))
                .child(word);
            return place
                .child(
                    row()
                        .debug_selector(|| "chat-effort".into())
                        .w(widths.slider)
                        .h(px(CONTROL_ROW))
                        .gap(px(NAME_GAP))
                        .child(name)
                        .child(div().flex_none().w(widths.track()).child(self.effort_slider("effort-slider", v, false, cx))),
                )
                .into_any_element();
        }
        let open = self.compose.effort.is_open();
        let glyph = if burns { flame().text_color(c.warning) } else { icon(ic::BRAIN) };
        let chip = control("chat-effort-chip", format!("Change the effort · {word}"), cx)
            .px(px(6.))
            .gap(px(4.))
            .justify_start()
            .overflow_hidden()
            .w(widths.icon + if form == EffortForm::Word { widths.word } else { px(0.) })
            .aria_expanded(open)
            .when(open, |d| d.bg(c.selected))
            .when(show_tips, |d| d.tooltip(Tooltip::text(format!("Effort · {word}"))))
            .child(glyph.w(px(18.)))
            .when(form == EffortForm::Word, |d| {
                d.child(
                    div().flex_none().whitespace_nowrap().text_size(t.metrics.text_sm).font_weight(FontWeight::MEDIUM).when(burns, |d| d.text_color(c.warning)).child(word),
                )
            })
            .on_click(cx.listener(|this, _: &ClickEvent, w, cx| {
                if this.compose.effort.is_open() {
                    this.close_effort(w, cx);
                    return;
                }
                this.compose.picker = None;
                this.compose.popover.close();
                this.compose.effort.open = true;
                w.focus(&this.compose.effort.focus, cx);
                cx.notify();
            }));
        place.child(chip).into_any_element()
    }

    /// Close the slider's popover and the question; the keyboard goes back to the text.
    fn close_effort(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.compose.effort.close();
        w.focus(&self.composer.focus_handle(cx), cx);
        cx.notify();
    }

    /// The person chose an effort for agent `id`, on the slider or in the picker. Pragma is not switched on here while
    /// the owner wants to be asked: that opens the question at the slider.
    pub(super) fn choose_effort(&mut self, id: AgentId, effort: Option<String>, w: &mut Window, cx: &mut Context<Self>) {
        let ui = &mut self.compose.effort;
        ui.asking = None;
        if ui.pending.get(&id).is_some_and(|c| c.resting) {
            ui.pending.remove(&id);
        }
        if is_pragma(effort.as_deref()) {
            let s = self.store.read(cx);
            let Some(a) = s.agents.get(&id) else { return };
            if is_pragma(self.effort_of(a)) {
                cx.notify();
                return;
            }
            if let Some(block) = s.pragma_block(a) {
                self.error = Some(block.reason().into());
                cx.notify();
                return;
            }
            if s.pragma.settings.ask {
                let ui = &mut self.compose.effort;
                (ui.asking, ui.dont_ask) = (Some(id), false);
                self.compose.picker = None;
                self.compose.popover.close();
                w.focus(&self.compose.effort.focus, cx);
                cx.notify();
                return;
            }
        }
        // A click is meant; a key may only pass this level.
        let rest = w.last_input_was_keyboard() && !is_pragma(effort.as_deref());
        self.store_effort(id, effort, rest, cx);
    }

    /// "Turn on Pragma".
    fn accept_pragma(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let ui = &self.compose.effort;
        let (asking, dont_ask) = (ui.asking, ui.dont_ask);
        self.close_effort(w, cx);
        let Some(id) = asking else { return };
        if dont_ask {
            let task = self.store.update(cx, |s, cx| s.set_pragma_ask(false, cx));
            cx.spawn(async move |this, cx| {
                if let Err(e) = task.await {
                    let _ = this.update(cx, |this, cx| {
                        this.error = Some(format!("Could not save \"{}\": {}", PragmaTerms::DONT_ASK, error_text(&e)));
                        cx.notify();
                    });
                }
            })
            .detach();
        }
        self.store_effort(id, Some(pragma::PRAGMA.into()), false, cx);
    }

    /// Show `effort` and store it, with `rest` only once no other choice followed for [`KEYS_REST`].
    fn store_effort(&mut self, id: AgentId, effort: Option<String>, rest: bool, cx: &mut Context<Self>) {
        let ui = &mut self.compose.effort;
        ui.changes += 1;
        let change = ui.changes;
        ui.pending.insert(id, Change { number: change, effort: effort.clone(), resting: rest });
        cx.spawn(async move |this, cx| {
            if rest {
                cx.background_executor().timer(KEYS_REST).await;
            }
            let task = this.update(cx, |this, cx| {
                if rest {
                    this.compose.effort.pending.get_mut(&id).filter(|c| c.number == change)?.resting = false;
                }
                Some(this.store.update(cx, |s, cx| s.set_effort(id, effort, cx)))
            });
            let Ok(Some(task)) = task else { return };
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                // A later change is still on its way: the thumb stays with that one.
                if this.compose.effort.pending.get(&id).is_some_and(|c| c.number == change) {
                    this.compose.effort.pending.remove(&id);
                }
                if let Err(e) = res {
                    this.error = Some(effort_error(&e));
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The popover at the slider: the question about Pragma, and under it the slider itself when the row has only the
    /// chip.
    pub(super) fn effort_panel(&self, w: &Window, cx: &Context<Self>) -> Option<AnyElement> {
        let ui = &self.compose.effort;
        if !ui.is_open() {
            return None;
        }
        let a = self.delivery_agent(cx)?;
        let view = self.effort_view(a, cx)?;
        if !ui.open && !view.asking {
            return None;
        }
        let t = cx.theme();
        let c = &t.colors;
        let viewport = w.viewport_size();
        let zoom = (t.metrics.text_base - px(14.)).max(px(0.));
        let width = px(if view.asking { 400. } else { (view.options.len() as f32 * 58.).clamp(260., 440.) }) + zoom * 16.;
        let chip = ui.open;
        let anchor = ui.anchor.clone();
        let label = if view.asking { "Turn on Pragma" } else { "Effort" };
        let mut panel = column()
            .id("effort-panel")
            .debug_selector(|| "effort-panel".into())
            .when(!view.asking, |d| d.track_focus(&ui.focus))
            .tab_group()
            .role(Role::Dialog)
            .aria_label(label)
            .occlude()
            .w(width.min(viewport.width - px(20.)))
            .max_h(viewport.height - px(20.))
            .rounded(t.metrics.radius_lg)
            .bg(c.surface)
            .border_1()
            .border_color(c.border_strong)
            .shadow_lg()
            .overflow_hidden()
            .text_color(c.text)
            .text_size(t.metrics.text_sm)
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, w, cx| {
                if ev.keystroke.key == "escape" {
                    this.close_effort(w, cx);
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down_out(cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                // The chip closes its own popover.
                if chip && anchor.get().is_some_and(|b| b.contains(&ev.position)) {
                    return;
                }
                this.compose.effort.close();
                cx.notify();
            }))
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation());
        if view.asking {
            let terms = self.store.read(cx).pragma_terms(&a.spec.name, &a.spec.provider, &a.spec.model);
            let lines = terms.lines.into_iter().map(|line| div().w_full().line_height(t.metrics.text_sm * 1.45).text_color(c.text_muted).child(line));
            panel = panel
                .child(
                    row()
                        .flex_none()
                        .px(px(14.))
                        .pt(px(12.))
                        .gap(px(8.))
                        .child(flame().text_color(c.warning))
                        .child(div().flex_1().min_w_0().text_size(t.metrics.text_base).font_weight(FontWeight::SEMIBOLD).child(terms.title)),
                )
                .child(div().min_h_0().px(px(14.)).py(px(8.)).scroll_y("pragma-terms").child(column().w_full().gap(px(8.)).children(lines)))
                .child(
                    row()
                        .flex_none()
                        .flex_wrap()
                        .px(px(10.))
                        .py(px(10.))
                        .gap(px(6.))
                        .border_t_1()
                        .border_color(c.border)
                        .child(Checkbox::new("pragma-dont-ask", ui.dont_ask).label(PragmaTerms::DONT_ASK).on_change(cx.listener(|this, on: &bool, _, cx| {
                            this.compose.effort.dont_ask = *on;
                            cx.notify();
                        })))
                        // The two answers stay next to each other, also below the checkbox in a narrow pane.
                        .child(
                            row()
                                .debug_selector(|| "pragma-answers".into())
                                .flex_none()
                                .ml_auto()
                                .gap(px(6.))
                                // The keyboard starts here: Return never switches Pragma on by itself.
                                .child(
                                    control("pragma-cancel", PragmaTerms::CANCEL, cx)
                                        .track_focus(&ui.focus)
                                        .px(px(10.))
                                        .child(PragmaTerms::CANCEL)
                                        .on_click(cx.listener(|this, _: &ClickEvent, w, cx| this.close_effort(w, cx))),
                                )
                                .child(Button::primary("pragma-accept", PragmaTerms::ACCEPT).on_click(cx.listener(|this, _, w, cx| this.accept_pragma(w, cx)))),
                        ),
                );
        }
        if chip {
            let name = view.selected().map_or("The model's default", |i| view.options[i].label);
            panel = panel.child(
                column()
                    .flex_none()
                    .px(px(14.))
                    .py(px(12.))
                    .gap(px(10.))
                    .when(view.asking, |d| d.border_t_1().border_color(c.border))
                    .when(!view.asking, |d| {
                        d.child(row().w_full().child(div().font_weight(FontWeight::MEDIUM).child("Effort")).child(space()).child(div().text_color(c.text_muted).child(name)))
                    })
                    .child(self.effort_slider("effort-slider-panel", &view, true, cx).labels(true)),
            );
        }
        let origin = self.compose.popover.origin.get();
        let (at, corner) = picker::picker_origin(ui.anchor.get(), None, origin, viewport);
        // The composer stays sharp: the thumb waits there for the answer.
        Some(popover(at, corner, origin.map(|o| o.y), panel))
    }
}
