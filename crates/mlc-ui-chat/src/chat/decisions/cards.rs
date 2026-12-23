//! Drawing of the plan, question and skill-grant cards (state and actions: `decisions.rs`, rules: `logic.rs`).
//!
//! Text that came from an agent or a skill is shown as plain text or in a code block after
//! [`crate::attachment::sanitize`]; never as markdown, links or HTML.

use gpui::{ElementId, FontWeight, Hsla};
use mlc_ui_kit::{select, ButtonSize, ButtonVariant, Checkbox, LabelColor, CodeBlock, Collapsible, IconButton, Radio, RiskBadge, ScrollExt, Spinner, Switch};

use super::*;
use crate::attachment::sanitize;
use crate::parts::content_row;

fn eid(prefix: &'static str, id: DecisionId, n: usize) -> ElementId {
    let u = id.0.0;
    let h = (u as u64) ^ ((u >> 64) as u64).rotate_left(17) ^ (n as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    ElementId::NamedInteger(prefix.into(), h)
}

fn glyph(icon: &'static str) -> gpui::Div { div().flex_none().font_family(icons::FONT).text_size(px(16.)).child(icon) }

/// The card's deadline chip and "Wait for me" (docs/specs/autonomy.md §5.5), or nothing for a card without a deadline
/// or a recommendation.
fn deadline(this: &ChatWidget, d: &Decision, cx: &Context<ChatWidget>) -> Option<AnyElement> {
    let chip = mlc_ui_state::deadline_chip(d.deadline_ms, d.recommended.as_ref(), now_ms())?;
    let on_wait = this.wait_handler(mlc_protocol::decision::PromptRef::Decision(d.id), cx);
    Some(crate::parts::deadline_row(d.id.0.0, &chip, on_wait, cx))
}

/// Cut for a one-line header, on a character boundary.
fn short(s: &str, max: usize) -> String { crate::model::truncate_chars(crate::model::first_line(&sanitize(s)), max) }

/// The frame all cards share: a bordered surface, a header row, a body and a footer strip.
struct Shell {
    id: DecisionId,
    icon: &'static str,
    accent: Hsla,
    title: SharedString,
    chips: Vec<AnyElement>,
    /// Waiting for the owner: the border takes the accent.
    pending: bool,
}

fn shell(s: Shell, body: AnyElement, footer: Option<AnyElement>, cx: &App) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    // In the review panel the card fills the panel: its body is the one thing that scrolls and the answer buttons
    // stay pinned below it. Everywhere else it takes its natural height (the chat list is the only scroller).
    let fill_h = FILL_CARD.get();
    let fill = fill_h > 0.;
    let card = div()
            .id(eid("decision-card", s.id, 0))
            .flex()
            .flex_col()
            .min_w_0()
            .w_full()
            .when(fill, |d| d.max_h(px(fill_h)).min_h_0())
            .rounded(t.metrics.radius_lg)
            .border_1()
            .border_color(if s.pending { s.accent.opacity(0.5) } else { c.border })
            .bg(c.surface)
            .overflow_hidden()
            .child(select::scroller(
                eid("decision-card-along", s.id, 0),
                div()
                    .debug_selector(|| "decision-card-body".into())
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .min_h_0()
                    .when(fill, |d| d.flex_1())
                    .scroll_axes(eid("decision-card-body", s.id, 0), false, fill)
                    .gap(px(9.))
                    .p(px(12.))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.))
                            .min_w_0()
                            .child(glyph(s.icon).text_color(s.accent).text_size(px(18.)))
                            .child(div().min_w_0().child(Label::new(s.title).bold().size(t.metrics.prose_size())))
                            .children(s.chips),
                    )
                    .child(body),
            ))
            .children(footer.map(|f| div().flex_none().min_w_0().px(px(12.)).py(px(10.)).bg(c.code_bg).border_t_1().border_color(c.border).child(f)));
    let card = select::auto_area(eid("decision-select", s.id, 0), card);
    if fill { card.into_any_element() } else { content_row(card).into_any_element() }
}

thread_local! {
    /// While the review panel builds its card: the card's maximum height in pixels (0 = not in the panel; see `shell`).
    /// Per thread, as views are built on the thread of their app: a process-wide value let parallel tests' panels
    /// read each other's height.
    static FILL_CARD: std::cell::Cell<f32> = const { std::cell::Cell::new(0.) };
}

/// The first 12 characters of a content hash (the daemon sends the whole digest).
fn short_hash(h: &str) -> String { h.chars().take(12).collect() }

/// One line of muted explanatory text.
fn note(text: impl Into<SharedString>, cx: &App) -> gpui::Div {
    let t = cx.theme();
    div().min_w_0().text_size(t.metrics.text_sm).text_color(t.colors.text_muted).line_height((t.metrics.text_sm * 1.5).round()).child(select::words("note", text))
}

fn chip_row(chips: Vec<AnyElement>) -> gpui::Div { div().flex().flex_wrap().items_center().gap(px(5.)).children(chips) }

fn error_line(msg: &str, cx: &App) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(px(6.))
        .child(glyph(icons::ERROR).text_color(cx.theme().colors.danger))
        .child(div().min_w_0().child(Label::new(sanitize(msg)).color(LabelColor::Danger).small().selectable("error")))
        .into_any_element()
}

fn sending(id: DecisionId) -> AnyElement { Spinner::new(eid("decision-sending", id, 0)).label("Sending…").into_any_element() }

/// The steps of a plan, numbered, with tool and file chips.
fn steps_view(id: DecisionId, plan: &PlanInput, cx: &App) -> AnyElement {
    let t = cx.theme();
    let c = &t.colors;
    let mut col = div().flex().flex_col().gap(px(7.)).min_w_0();
    if let Some(skill) = &plan.skill {
        col = col.child(chip_row(vec![Chip::new(format!("Skill {skill}")).icon(icons::SPARK).into_any_element()]));
    }
    col = col.child(div().min_w_0().text_size(t.metrics.prose_size()).text_color(c.text).child(select::words("goal", sanitize(&plan.goal))));
    for (i, st) in plan.steps.iter().enumerate() {
        let mut chips: Vec<AnyElement> = Vec::new();
        for tool in &st.tools {
            chips.push(Chip::new(sanitize(tool)).icon(icons::TOOL).into_any_element());
        }
        for file in &st.files {
            chips.push(Chip::new(sanitize(file)).icon(icons::FILE).into_any_element());
        }
        col = col.child(
            div()
                .flex()
                .items_start()
                .gap(px(8.))
                .min_w_0()
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(20.))
                        .rounded_full()
                        .bg(c.accent_subtle)
                        .text_color(c.accent)
                        .text_size(t.metrics.text_xs)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child((i + 1).to_string()),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .min_w_0()
                        .flex_1()
                        .child(div().min_w_0().text_size(t.metrics.text_base).text_color(c.text).child(select::words(("what", i), sanitize(&st.what))))
                        .when(!chips.is_empty(), |d| d.child(chip_row(chips))),
                ),
        );
    }
    if plan.network {
        col = col.child(chip_row(vec![Chip::new("Uses the network").icon(icons::WEB).color(c.warning).into_any_element()]));
    }
    div().id(eid("decision-steps", id, 0)).child(col).into_any_element()
}

/// Debug selector of option `ix` of question `qid` (choice and multi rows; for yes_no 0 is Yes and 1 is No).
pub fn option_selector(qid: &str, ix: usize) -> String { format!("decision-option-{qid}-{ix}") }

fn with_selector(el: impl IntoElement, selector: &'static str) -> AnyElement { div().self_start().debug_selector(|| selector.into()).child(el).into_any_element() }

impl ChatWidget {
    /// A callback into this widget for controls that take `Fn(&mut Window, &mut App)`.
    fn call(cx: &Context<Self>, f: impl Fn(&mut ChatWidget, &mut Context<ChatWidget>) + 'static) -> impl Fn(&mut Window, &mut App) + 'static {
        let weak = cx.entity().downgrade();
        move |_, cx| {
            let _ = weak.update(cx, |this, cx| f(this, cx));
        }
    }

    // ───────────────────────────── entry points ─────────────────────────────

    /// The row of a `Part::Decision`: the live card, a one-line stub while the same card is open above the composer,
    /// the outcome once answered, or the title and "(expired)" when the store does not know it.
    pub(in crate::chat) fn render_decision_part(&mut self, id: DecisionId, title: SharedString, cx: &mut Context<Self>) -> AnyElement {
        let Some(d) = self.store.read(cx).decision(id).cloned() else {
            return self.missing_card(id, &title, cx);
        };
        let rev = self.store.read(cx).decision_revision(id);
        self.cards.seen.insert(id, rev);
        if !d.state.is_pending() {
            return self.resolved_card(&d, cx);
        }
        if self.shown_above(id, cx) {
            return self.stub_card(&d, cx);
        }
        self.ensure_card(&d, cx);
        self.pending_card(&d, cx)
    }

    fn shown_above(&self, id: DecisionId, cx: &App) -> bool { self.pending_cards(cx).0.iter().any(|d| d.id == id) }

    /// The waiting cards above the composer: one slim bar each (what waits, a Review button), never a scroller and
    /// never taller than a few lines. The whole card opens in the review panel ([`Self::render_review`]), where it
    /// has the window to itself and is the only thing that scrolls.
    pub(in crate::chat) fn render_pending_cards(&mut self, column_width: Pixels, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (cards, more) = self.pending_cards(cx);
        if cards.is_empty() {
            return None;
        }
        let (warning, radius) = (cx.theme().colors.warning, cx.theme().metrics.radius);
        let mut col = div()
            .id(PENDING_CARDS_SELECTOR)
            .debug_selector(|| PENDING_CARDS_SELECTOR.into())
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(6.))
            .w_full()
            .min_w_0()
            .max_w(column_width)
            .pt(px(4.));
        for d in &cards {
            let rev = self.store.read(cx).decision_revision(d.id);
            self.cards.seen.insert(d.id, rev);
            let id = d.id;
            let (icon, what, kind) = match &d.kind {
                DecisionKind::Plan { .. } => (icons::CHECK_BOX, "Plan", "plan"),
                DecisionKind::Form { .. } => (icons::CHAT, "Question", "question"),
                DecisionKind::SkillGrant { .. } => (icons::SHIELD, "Load skill", "skill"),
            };
            col = col.child(
                div()
                    .id(eid("decision-bar", id, 0))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .min_w_0()
                    .px(px(10.))
                    .py(px(5.))
                    .rounded(radius)
                    .border_1()
                    .border_color(warning.opacity(0.4))
                    .bg(warning.opacity(0.07))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| this.open_review(id, cx)))
                    .child(glyph(icon).text_color(warning))
                    .child(div().min_w_0().flex_1().child(Label::new(short(&d.title(), 80)).small().truncate()))
                    .child(Label::faint(what).small())
                    .child(
                        div().flex_none().debug_selector(move || review_selector(kind)).child(
                            Button::new(eid("decision-review", id, 0), "Review")
                                .size(ButtonSize::Sm)
                                .on_click(cx.listener(move |this, _, _, cx| this.open_review(id, cx))),
                        ),
                    ),
            );
        }
        if more > 0 {
            col = col.child(div().px(px(16.)).child(Label::faint(format!("+{more} more waiting for you")).small()));
        }
        Some(col.into_any_element())
    }

    /// Open the review panel on a waiting card.
    pub fn open_review(&mut self, id: DecisionId, cx: &mut Context<Self>) {
        self.cards.review = Some(id);
        cx.notify();
    }

    /// Close the review panel (the card stays waiting).
    pub fn close_review(&mut self, cx: &mut Context<Self>) {
        if self.cards.review.take().is_some() {
            cx.notify();
        }
    }

    /// Open the first waiting card (the way in for the keyboard and for tests).
    pub fn review_first(&mut self, cx: &mut Context<Self>) {
        if let Some(d) = self.pending_cards(cx).0.first() {
            self.open_review(d.id, cx);
        }
    }

    /// The card the review panel shows, if open.
    pub fn review_open(&self) -> Option<DecisionId> { self.cards.review }

    /// The review panel: a window-sized overlay with one live card in it, sized to the window (not to the pane), the
    /// card's body scrolling and its answer buttons pinned. Escape, the close button or a click outside closes it;
    /// answering the card closes it too.
    pub(in crate::chat) fn render_review(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let id = self.cards.review?;
        let Some(d) = self.store.read(cx).decision(id).cloned().filter(|d| d.state.is_pending()) else {
            self.cards.review = None;
            return None;
        };
        self.ensure_card(&d, cx);
        let viewport = window.viewport_size();
        let (vw, vh) = (f32::from(viewport.width), f32::from(viewport.height));
        // The panel leaves a margin around it and a row for the close button; the card takes the rest at most.
        let (panel_w, card_h) = ((vw - 48.).clamp(260., 760.), (vh - 80. - 40.).max(140.));
        FILL_CARD.set(card_h);
        let card = self.pending_card(&d, cx);
        FILL_CARD.set(0.);
        let weak = cx.entity().downgrade();
        let close = {
            let weak = weak.clone();
            move |_: &gpui::ClickEvent, _: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| this.close_review(cx));
            }
        };
        let panel = div()
            .id("decision-review-panel")
            .debug_selector(|| REVIEW_PANEL_SELECTOR.into())
            .flex()
            .flex_col()
            .gap(px(6.))
            .w(px(panel_w))
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div().flex_none().flex().items_center().justify_end().child(
                    div().debug_selector(|| REVIEW_CLOSE_SELECTOR.into()).child(IconButton::new("decision-review-close", icons::CLOSE).tooltip("Close (Esc)").on_click(close)),
                ),
            )
            .child(card);
        let overlay = div()
            .id("decision-review")
            .occlude()
            .w(px(vw))
            .h(px(vh))
            .flex()
            .items_center()
            .justify_center()
            .bg(gpui::hsla(0., 0., 0., 0.55))
            .on_mouse_down(gpui::MouseButton::Left, cx.listener(|this, _, _, cx| this.close_review(cx)))
            .child(panel);
        Some(
            gpui::deferred(
                gpui::anchored()
                    .position_mode(gpui::AnchoredPositionMode::Window)
                    .anchor(gpui::Anchor::TopLeft)
                    .position(gpui::point::<Pixels>(px(0.), px(0.)))
                    .child(overlay),
            )
            .priority(8)
            .into_any_element(),
        )
    }

    fn missing_card(&self, id: DecisionId, title: &str, cx: &App) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        shell(
            Shell { id, icon: icons::INFO, accent: c.text_muted, title: short(title, 90).into(), chips: vec![Chip::new("Expired").into_any_element()], pending: false },
            note("This card is no longer available.", cx).into_any_element(),
            None,
            cx,
        )
    }

    /// The transcript row of a card that is waiting above the composer.
    fn stub_card(&self, d: &Decision, cx: &App) -> AnyElement {
        let c = &cx.theme().colors;
        let what = match &d.kind {
            DecisionKind::Plan { .. } => "plan",
            DecisionKind::Form { .. } => "question",
            DecisionKind::SkillGrant { .. } => "skill load",
        };
        content_row(
            div()
                .id(eid("decision-stub", d.id, 0))
                .flex()
                .items_center()
                .gap(px(8.))
                .min_w_0()
                .px(px(10.))
                .py(px(6.))
                .rounded(cx.theme().metrics.radius)
                .border_1()
                .border_color(c.warning.opacity(0.4))
                .bg(c.warning.opacity(0.07))
                .child(glyph(icons::BELL).text_color(c.warning))
                .child(div().min_w_0().flex_1().child(Label::new(format!("{}: waiting for you, answer below", short(&d.title(), 80))).small().truncate()))
                .child(Label::faint(what).small()),
        )
        .into_any_element()
    }

    fn pending_card(&mut self, d: &Decision, cx: &mut Context<Self>) -> AnyElement {
        match &d.kind {
            DecisionKind::Plan { plan } => self.plan_card(d, plan, cx),
            DecisionKind::Form { form } => self.form_card(d, form, cx),
            DecisionKind::SkillGrant { card } => self.grant_card(d, card, cx),
        }
    }

    fn resolved_card(&self, d: &Decision, cx: &App) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let line = logic::resolved_line(d).unwrap_or_default();
        let line = if d.decided_by_timeout { format!("{line} (decided by timeout)") } else { line };
        let (accent, icon) = match &d.state {
            DecisionState::Approved { .. } | DecisionState::Answered { .. } => (c.success, icons::CHECK),
            DecisionState::Rejected { .. } => (c.danger, icons::CLOSE),
            _ => (c.text_muted, icons::INFO),
        };
        let outcome = Chip::new(sanitize(&line)).icon(icon).color(accent).into_any_element();
        match &d.kind {
            DecisionKind::Plan { plan } => {
                let steps = Collapsible::new(eid("decision-resolved-steps", d.id, 0), Label::muted(format!("{} steps", plan.steps.len())).small())
                    .accessible_name("plan steps")
                    .child(steps_view(d.id, plan, cx));
                shell(Shell { id: d.id, icon: icons::CHECK_BOX, accent, title: short(&format!("Plan: {}", plan.goal), 90).into(), chips: vec![outcome], pending: false }, steps.into_any_element(), None, cx)
            }
            DecisionKind::Form { form } => {
                let mut body = div().flex().flex_col().gap(px(3.)).min_w_0();
                if let DecisionState::Answered { answers } = &d.state {
                    for text in form.render_answers(answers).lines() {
                        body = body.child(div().min_w_0().text_size(t.metrics.text_sm).text_color(c.text).child(select::words("answer", sanitize(text))));
                    }
                } else {
                    for q in &form.questions {
                        body = body.child(Label::muted(sanitize(&q.label)).small().selectable("question"));
                    }
                }
                shell(Shell { id: d.id, icon: icons::CHAT, accent, title: short(&d.title(), 90).into(), chips: vec![outcome], pending: false }, body.into_any_element(), None, cx)
            }
            DecisionKind::SkillGrant { card } => {
                let granted = match &d.state {
                    DecisionState::Approved { grants: Some(g), .. } => Some(g.clone()),
                    DecisionState::Approved { grants: None, .. } => Some(card.requested.clone()),
                    _ => None,
                };
                let mut body = div().flex().flex_col().gap(px(5.)).min_w_0().child(note(sanitize(&card.description), cx));
                if let Some(g) = granted {
                    body = body.child(Label::muted(grant_summary(&g)).small());
                }
                let chips = vec![RiskBadge::new(logic::risk_of(card.risk)).findings(card.total_findings).into_any_element(), outcome];
                shell(Shell { id: d.id, icon: icons::SHIELD, accent, title: format!("Skill {} · {}", card.skill, short_hash(&card.hash)).into(), chips, pending: false }, body.into_any_element(), None, cx)
            }
        }
    }

    // ───────────────────────────────── plan ─────────────────────────────────

    fn plan_card(&mut self, d: &Decision, plan: &PlanInput, cx: &mut Context<Self>) -> AnyElement {
        let id = d.id;
        let theme = cx.theme().clone();
        let t = &theme;
        let c = &t.colors;
        let (editing, rejecting) = match self.cards.cards.get(&id).map(|c| &c.kind) {
            Some(CardKind::Plan(p)) => (p.editing, p.rejecting),
            _ => (false, false),
        };
        let busy = self.cards.is_busy(id);
        let error = self.cards.error(id).map(str::to_string);
        let body = if editing { self.plan_editor(id, plan, cx) } else { steps_view(id, plan, cx) };
        let reject_first = matches!(d.recommended, Some(mlc_protocol::decision::Recommended::Reject));
        let mut foot = div().flex().flex_col().gap(px(8.)).min_w_0();
        if let Some(e) = &error {
            foot = foot.child(error_line(e, cx));
        }
        if !busy && !editing {
            foot = foot.children(deadline(self, d, cx));
        }
        if busy {
            foot = foot.child(sending(id));
        } else if editing {
            let draft = self.plan_draft(id, plan, cx);
            let problem = draft.as_ref().and_then(|d| d.to_plan().err());
            let changed = draft.as_ref().is_some_and(|d| d.differs_from(plan));
            foot = foot
                .when_some(problem.clone(), |d, p| d.child(Label::muted(p).small()))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.))
                        .child(with_selector(
                            Button::primary(eid("decision-send-edits", id, 0), if changed { "Send edits" } else { "Approve" })
                                .size(ButtonSize::Sm)
                                .icon(icons::CHECK)
                                .disabled(problem.is_some())
                                .on_click(cx.listener(move |this, _, _, cx| this.send_plan_edits(id, cx))),
                            PLAN_APPROVE_SELECTOR,
                        ))
                        .child(
                            Button::new(eid("decision-add-step", id, 0), "Add step")
                                .variant(ButtonVariant::Outline)
                                .size(ButtonSize::Sm)
                                .icon(icons::PLUS)
                                .on_click(cx.listener(move |this, _, _, cx| this.add_plan_step(id, cx))),
                        )
                        .child(div().flex_1())
                        .child(
                            Button::ghost(eid("decision-cancel-edit", id, 0), "Cancel")
                                .size(ButtonSize::Sm)
                                .on_click(cx.listener(move |this, _, _, cx| this.toggle_plan_edit(id, cx))),
                        ),
                );
        } else {
            foot = foot.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .child(with_selector(
                        Button::new(eid("decision-approve", id, 0), "Approve")
                            .variant(if reject_first { ButtonVariant::Outline } else { ButtonVariant::Primary })
                            .size(ButtonSize::Sm)
                            .icon(icons::CHECK)
                            .on_click(cx.listener(move |this, _, _, cx| this.approve_plan(id, cx))),
                        PLAN_APPROVE_SELECTOR,
                    ))
                    .child(with_selector(
                        Button::new(eid("decision-edit", id, 0), "Edit")
                            .variant(ButtonVariant::Outline)
                            .size(ButtonSize::Sm)
                            .icon(icons::PENCIL)
                            .on_click(cx.listener(move |this, _, _, cx| this.toggle_plan_edit(id, cx))),
                        PLAN_EDIT_SELECTOR,
                    ))
                    .child(div().flex_1())
                    .child(with_selector(
                        Button::new(eid("decision-reject", id, 0), "Reject")
                            .variant(if reject_first && !rejecting { ButtonVariant::Danger } else { ButtonVariant::Ghost })
                            .size(ButtonSize::Sm)
                            .selected(rejecting)
                            .on_click(cx.listener(move |this, _, _, cx| this.toggle_rejecting(id, cx))),
                        PLAN_REJECT_SELECTOR,
                    )),
            );
            if rejecting {
                foot = foot.child(self.reject_row(id, cx));
            }
        }
        let chips = vec![Chip::new("Waiting for you").icon(icons::BELL).color(c.warning).into_any_element()];
        shell(Shell { id, icon: icons::CHECK_BOX, accent: c.warning, title: short(&d.title(), 90).into(), chips, pending: true }, body, Some(foot.into_any_element()), cx)
    }

    fn reject_row(&mut self, id: DecisionId, cx: &mut Context<Self>) -> AnyElement {
        let input = self.reason_input(id, cx);
        div()
            .flex()
            .items_center()
            .gap(px(8.))
            .min_w_0()
            .children(input.map(|i| div().flex_1().min_w_0().child(i)))
            .child(with_selector(
                Button::danger(eid("decision-reject-confirm", id, 0), "Reject")
                    .size(ButtonSize::Sm)
                    .on_click(cx.listener(move |this, _, _, cx| this.reject_card(id, cx))),
                REJECT_CONFIRM_SELECTOR,
            ))
            .into_any_element()
    }

    fn plan_editor(&mut self, id: DecisionId, plan: &PlanInput, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let t = &theme;
        let c = &t.colors;
        #[allow(clippy::type_complexity)]
        let (goal, steps): (Option<Entity<TextInput>>, Vec<(Entity<TextInput>, Entity<TextInput>, Entity<TextInput>)>) = match self.cards.cards.get(&id).map(|c| &c.kind) {
            Some(CardKind::Plan(p)) => (p.goal.clone(), p.steps.iter().map(|s| (s.what.clone(), s.tools.clone(), s.files.clone())).collect()),
            _ => (None, Vec::new()),
        };
        let count = steps.len();
        let mut col = div().flex().flex_col().gap(px(9.)).min_w_0();
        col = col.child(
            div()
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(Label::muted("Goal").small())
                .children(goal.map(|g| div().debug_selector(|| PLAN_GOAL_SELECTOR.into()).child(g))),
        );
        for (i, (what, tools, files)) in steps.into_iter().enumerate() {
            col = col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .min_w_0()
                    .p(px(8.))
                    .rounded(t.metrics.radius)
                    .border_1()
                    .border_color(c.border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .min_w_0()
                            .child(Label::faint(format!("{}", i + 1)).small())
                            .child(div().flex_1().min_w_0().child(what))
                            .child(
                                IconButton::new(eid("decision-step-up", id, i), icons::UP)
                                    .tooltip("Move up")
                                    .disabled(i == 0)
                                    .on_click(cx.listener(move |this, _, _, cx| this.move_plan_step(id, i, -1, cx))),
                            )
                            .child(
                                IconButton::new(eid("decision-step-down", id, i), icons::DOWN)
                                    .tooltip("Move down")
                                    .disabled(i + 1 == count)
                                    .on_click(cx.listener(move |this, _, _, cx| this.move_plan_step(id, i, 1, cx))),
                            )
                            .child(
                                IconButton::new(eid("decision-step-remove", id, i), icons::TRASH)
                                    .tooltip("Remove this step")
                                    .disabled(count <= 1)
                                    .on_click(cx.listener(move |this, _, _, cx| this.remove_plan_step(id, i, cx))),
                            ),
                    )
                    .child(div().flex().gap(px(6.)).min_w_0().child(div().flex_1().min_w_0().child(tools)).child(div().flex_1().min_w_0().child(files))),
            );
        }
        if plan.network {
            col = col.child(chip_row(vec![Chip::new("Uses the network").icon(icons::WEB).color(c.warning).into_any_element()]));
        }
        col.into_any_element()
    }

    // ───────────────────────────────── form ─────────────────────────────────

    fn form_card(&mut self, d: &Decision, form: &Form, cx: &mut Context<Self>) -> AnyElement {
        let id = d.id;
        let theme = cx.theme().clone();
        let t = &theme;
        let c = &t.colors;
        let busy = self.cards.is_busy(id);
        let error = self.cards.error(id).map(str::to_string);
        // The typed text is read at draw time so Send follows every keystroke.
        self.sync_form_text(id, cx);
        let (draft, inputs) = match self.cards.cards.get(&id).map(|c| &c.kind) {
            Some(CardKind::Form(f)) => (f.draft.clone(), f.inputs.clone()),
            _ => (FormDraft::new(form), HashMap::new()),
        };
        let problem = draft.problem(form);
        let mut body = div().flex().flex_col().gap(px(12.)).min_w_0();
        for (qi, q) in form.questions.iter().enumerate() {
            let mut qcol = div().flex().flex_col().gap(px(4.)).min_w_0();
            qcol = qcol.child(
                div()
                    .flex()
                    .items_baseline()
                    .gap(px(4.))
                    .min_w_0()
                    .child(Label::new(sanitize(&q.label)).bold().selectable("question"))
                    .when(q.required, |d| d.child(Label::new("*").color(LabelColor::Danger)))
                    .when(!q.required, |d| d.child(Label::faint("optional").small())),
            );
            if let Some(h) = &q.help {
                qcol = qcol.child(Label::muted(sanitize(h)).small().selectable("help"));
            }
            let qid = q.id.clone();
            qcol = qcol.child(match q.kind {
                QuestionKind::Choice => {
                    let cur = match draft.get(&q.id) {
                        logic::Field::One(s) => Some(s.clone()),
                        _ => None,
                    };
                    let mut col = div().flex().flex_col().gap(px(2.));
                    for (oi, o) in q.options.iter().enumerate() {
                        let (qid, o2) = (qid.clone(), o.clone());
                        let sel = option_selector(&qid, oi);
                        col = col.child(
                            div().debug_selector(move || sel).child(
                                Radio::new(eid("decision-radio", id, qi * 64 + oi), cur.as_deref() == Some(o.as_str()))
                                    .label(sanitize(o))
                                    .on_select(Self::call(cx, move |this, cx| this.form_choose(id, &qid, &o2, cx))),
                            ),
                        );
                    }
                    col.into_any_element()
                }
                QuestionKind::Multi => {
                    let cur = match draft.get(&q.id) {
                        logic::Field::Many(l) => l.clone(),
                        _ => Vec::new(),
                    };
                    let mut col = div().flex().flex_col().gap(px(2.));
                    for (oi, o) in q.options.iter().enumerate() {
                        let (qid, o2) = (qid.clone(), o.clone());
                        let sel = option_selector(&qid, oi);
                        col = col.child(
                            div().debug_selector(move || sel).child(
                                Checkbox::new(eid("decision-check", id, qi * 64 + oi), cur.contains(o))
                                    .label(sanitize(o))
                                    .on_change(Self::call_bool(cx, move |this, _, cx| this.form_toggle(id, &qid, &o2, cx))),
                            ),
                        );
                    }
                    col.into_any_element()
                }
                QuestionKind::YesNo => {
                    let cur = match draft.get(&q.id) {
                        logic::Field::Bool(b) => Some(*b),
                        _ => None,
                    };
                    let (q1, q2) = (qid.clone(), qid.clone());
                    let (sel_yes, sel_no) = (option_selector(&qid, 0), option_selector(&qid, 1));
                    div()
                        .flex()
                        .gap(px(8.))
                        .child(
                            div().debug_selector(move || sel_yes).child(
                                Button::new(eid("decision-yes", id, qi), "Yes")
                                    .variant(ButtonVariant::Outline)
                                    .size(ButtonSize::Sm)
                                    .selected(cur == Some(true))
                                    .on_click(cx.listener(move |this, _, _, cx| this.form_yes_no(id, &q1, true, cx))),
                            ),
                        )
                        .child(
                            div().debug_selector(move || sel_no).child(
                                Button::new(eid("decision-no", id, qi), "No")
                                    .variant(ButtonVariant::Outline)
                                    .size(ButtonSize::Sm)
                                    .selected(cur == Some(false))
                                    .on_click(cx.listener(move |this, _, _, cx| this.form_yes_no(id, &q2, false, cx))),
                            ),
                        )
                        .into_any_element()
                }
                QuestionKind::Text | QuestionKind::Number => {
                    let hint = (q.kind == QuestionKind::Number).then(|| logic::range_hint(q)).flatten();
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .children(inputs.get(&q.id).cloned())
                        .when_some(hint, |d, h| d.child(Label::faint(format!("Between {h}")).small()))
                        .into_any_element()
                }
            });
            body = body.child(qcol);
        }
        let can_send = problem.is_none();
        let mut foot = div().flex().flex_col().gap(px(8.)).min_w_0();
        if let Some(e) = &error {
            foot = foot.child(error_line(e, cx));
        } else if let Some(p) = &problem {
            foot = foot.child(Label::muted(sanitize(p)).small());
        }
        if !busy {
            foot = foot.children(deadline(self, d, cx));
        }
        foot = foot.child(if busy {
            sending(id)
        } else {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .child(with_selector(
                    Button::primary(eid("decision-send", id, 0), "Send")
                        .size(ButtonSize::Sm)
                        .icon(icons::SEND)
                        .disabled(!can_send)
                        .on_click(cx.listener(move |this, _, _, cx| this.send_form(id, cx))),
                    FORM_SEND_SELECTOR,
                ))
                .child(div().flex_1())
                .child(with_selector(
                    Button::ghost(eid("decision-skip", id, 0), "Skip")
                        .size(ButtonSize::Sm)
                        .tooltip("Do not answer: the agent is told you skipped")
                        .on_click(cx.listener(move |this, _, _, cx| this.skip_form(id, cx))),
                    FORM_SKIP_SELECTOR,
                ))
                .into_any_element()
        });
        let chips = vec![Chip::new("Question").icon(icons::BELL).color(c.warning).into_any_element()];
        shell(Shell { id, icon: icons::CHAT, accent: c.warning, title: short(&d.title(), 90).into(), chips, pending: true }, body.into_any_element(), Some(foot.into_any_element()), cx)
    }

    fn sync_form_text(&mut self, id: DecisionId, cx: &mut Context<Self>) {
        let Some(Card { kind: CardKind::Form(f), .. }) = self.cards.cards.get_mut(&id) else { return };
        for (qid, input) in &f.inputs {
            let text = input.read(cx).text().to_string();
            f.draft.set_text(qid, text);
        }
    }

    /// Like [`Self::call`] for `Fn(&bool, …)` controls.
    fn call_bool(cx: &Context<Self>, f: impl Fn(&mut ChatWidget, bool, &mut Context<ChatWidget>) + 'static) -> impl Fn(&bool, &mut Window, &mut App) + 'static {
        let weak = cx.entity().downgrade();
        move |v, _, cx| {
            let v = *v;
            let _ = weak.update(cx, |this, cx| f(this, v, cx));
        }
    }

    // ───────────────────────────── skill grant ─────────────────────────────

    fn grant_card(&mut self, d: &Decision, card: &SkillGrantCard, cx: &mut Context<Self>) -> AnyElement {
        let id = d.id;
        let theme = cx.theme().clone();
        let t = &theme;
        let c = &t.colors;
        let busy = self.cards.is_busy(id);
        let error = self.cards.error(id).map(str::to_string);
        let (grants, show_all, plan_open, rejecting, confirm) = match self.cards.cards.get(&id).map(|c| &c.kind) {
            Some(CardKind::Grant(g)) => (g.grants.clone(), g.show_all_findings, g.plan_open, g.rejecting, g.confirm.clone()),
            _ => (GrantDraft::new(&card.requested), false, false, false, None),
        };
        let harmful = card.risk == SkillRisk::Harmful;
        let risk_color = logic::risk_of(card.risk).color(cx);
        let mut body = div().flex().flex_col().gap(px(10.)).min_w_0();
        if card.overridden {
            body = body.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(t.metrics.radius)
                    .border_1()
                    .border_color(c.danger)
                    .bg(c.danger.opacity(0.12))
                    .child(glyph(icons::ERROR).text_color(c.danger))
                    .child(Label::new("The scan blocked this skill and you overrode the block.").color(LabelColor::Danger).small().bold()),
            );
        }
        body = body.child(note(sanitize(&card.description), cx));

        // Findings.
        let (shown, hidden) = logic::visible_findings(&card.findings, card.total_findings, show_all);
        if card.findings.is_empty() {
            body = body.child(div().flex().items_center().gap(px(6.)).child(glyph(icons::CHECK).text_color(c.success)).child(Label::muted("The scan found nothing to worry about.").small()));
        } else {
            let mut col = div().flex().flex_col().gap(px(7.)).min_w_0();
            col = col.child(Label::muted("What the scan found").small().bold());
            for (i, f) in shown.iter().enumerate() {
                let fc = logic::risk_of(f.risk).color(cx);
                col = col.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.))
                        .min_w_0()
                        .pl(px(8.))
                        .border_l_2()
                        .border_color(fc)
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(6.))
                                .min_w_0()
                                .child(div().text_color(fc).text_size(t.metrics.text_xs).font_weight(FontWeight::SEMIBOLD).child(logic::risk_of(f.risk).word()))
                                .child(Label::new(sanitize(&f.rule)).mono().small())
                                .child(Label::faint(match f.line {
                                    Some(l) => format!("{}:{l}", sanitize(&f.file)),
                                    None => sanitize(&f.file),
                                })
                                .small()),
                        )
                        .when(!f.excerpt.trim().is_empty(), |d| {
                            d.child(CodeBlock::new(eid("decision-finding", id, i), sanitize(&f.excerpt)).max_height(px(72.)))
                        })
                        .when(!f.why.trim().is_empty(), |d| d.child(Label::muted(sanitize(&f.why)).small().selectable("why"))),
                );
            }
            if hidden > 0 || show_all && card.findings.len() > logic::FINDINGS_SHOWN {
                col = col.child(
                    div().child(
                        Button::ghost(eid("decision-findings-toggle", id, 0), if show_all { "Show fewer".to_string() } else { format!("Show all {}", card.total_findings.max(card.findings.len() as u32)) })
                            .size(ButtonSize::Xs)
                            .on_click(cx.listener(move |this, _, _, cx| this.grant_toggle(id, GrantSwitch::Findings, cx))),
                    ),
                );
            }
            body = body.child(col);
        }

        // Permissions.
        let mut perms = div().flex().flex_col().gap(px(2.)).min_w_0();
        perms = perms.child(Label::muted("Permissions it asks for").small().bold());
        if grants.nothing_requested() {
            perms = perms.child(Label::faint("No extra permissions: its scripts run without network and write only in the working copy.").small());
        } else {
            if grants.requested().network {
                perms = perms.child(with_selector(
                    Switch::new(eid("decision-grant-net", id, 0), grants.network)
                        .label("Network for its scripts")
                        .on_change(Self::call_bool(cx, move |this, _, cx| this.grant_toggle(id, GrantSwitch::Network, cx))),
                    GRANT_NETWORK_SELECTOR,
                ));
            }
            for (i, (tool, on)) in grants.tools.iter().enumerate() {
                let ok = logic::grantable_tool(tool);
                perms = perms.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .min_w_0()
                        .child(
                            Switch::new(eid("decision-grant-tool", id, i), *on && ok)
                                .label(format!("Tool {}", sanitize(tool)))
                                .disabled(!ok)
                                .on_change(Self::call_bool(cx, move |this, _, cx| this.grant_toggle(id, GrantSwitch::Tool(i), cx))),
                        )
                        .when(!ok, |d| d.child(Label::faint("asks each time").small())),
                );
            }
            for (i, (path, on)) in grants.paths.iter().enumerate() {
                perms = perms.child(
                    Switch::new(eid("decision-grant-path", id, i), *on)
                        .label(format!("Write to {}", sanitize(path)))
                        .on_change(Self::call_bool(cx, move |this, _, cx| this.grant_toggle(id, GrantSwitch::Path(i), cx))),
                );
            }
            if grants.narrowed() {
                perms = perms.child(Label::faint("You are approving less than it asked for.").small());
            }
        }
        body = body.child(perms);

        // Commands.
        if !card.commands.is_empty() {
            let chips: Vec<AnyElement> = card.commands.iter().take(12).map(|cmd| Chip::new(format!("/{}:{}", card.skill, cmd.name)).into_any_element()).collect();
            body = body.child(div().flex().flex_col().gap(px(4.)).child(Label::muted("Commands you get").small().bold()).child(chip_row(chips)));
        }

        // The agent's plan.
        body = body.child(
            Collapsible::new(eid("decision-grant-plan", id, 0), Label::muted("The agent's plan").small().bold())
                .accessible_name("the agent's plan")
                .open(plan_open)
                .on_toggle(Self::call_bool_ref(cx, move |this, cx| this.grant_toggle(id, GrantSwitch::Plan, cx)))
                .child(steps_view(id, &card.plan, cx)),
        );
        body = body.child(Label::faint("Loading is permanent for this agent. To remove a skill later you create a new agent.").small());

        // Footer.
        let typed_ok = confirm.as_ref().is_none_or(|i| logic::typed_matches(&card.skill, i.read(cx).text()));
        let mut foot = div().flex().flex_col().gap(px(8.)).min_w_0();
        if let Some(e) = &error {
            foot = foot.child(error_line(e, cx));
        }
        if busy {
            foot = foot.child(sending(id));
        } else {
            if harmful && let Some(i) = confirm {
                foot = foot.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(Label::new(format!("This skill is harmful. Type {} to load it anyway.", sanitize(&card.skill))).color(LabelColor::Danger).small())
                        .child(div().w_full().debug_selector(|| GRANT_CONFIRM_SELECTOR.into()).child(i)),
                );
            }
            foot = foot.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .child(with_selector(
                        {
                            let b = if harmful { Button::danger(eid("decision-load", id, 0), "Load skill") } else { Button::primary(eid("decision-load", id, 0), "Load skill") };
                            b.size(ButtonSize::Sm).icon(icons::CHECK).disabled(!typed_ok).on_click(cx.listener(move |this, _, _, cx| this.approve_grant(id, cx)))
                        },
                        GRANT_LOAD_SELECTOR,
                    ))
                    .child(div().flex_1())
                    .child(with_selector(
                        Button::ghost(eid("decision-grant-reject", id, 0), "Reject")
                            .size(ButtonSize::Sm)
                            .selected(rejecting)
                            .on_click(cx.listener(move |this, _, _, cx| this.toggle_rejecting(id, cx))),
                        GRANT_REJECT_SELECTOR,
                    )),
            );
            if rejecting {
                foot = foot.child(self.reject_row(id, cx));
            }
        }
        let chips = vec![RiskBadge::new(logic::risk_of(card.risk)).findings(card.total_findings).into_any_element(), Chip::new("Waiting for you").icon(icons::BELL).color(c.warning).into_any_element()];
        let title: SharedString = format!("Load skill {} · {}", sanitize(&card.skill), short_hash(&sanitize(&card.hash))).into();
        shell(Shell { id, icon: icons::SHIELD, accent: if harmful { risk_color } else { c.warning }, title, chips, pending: true }, body.into_any_element(), Some(foot.into_any_element()), cx)
    }

    fn call_bool_ref(cx: &Context<Self>, f: impl Fn(&mut ChatWidget, &mut Context<ChatWidget>) + 'static) -> impl Fn(&bool, &mut Window, &mut App) + 'static {
        let weak = cx.entity().downgrade();
        move |_, _, cx| {
            let _ = weak.update(cx, |this, cx| f(this, cx));
        }
    }
}

/// "network, tools write_file, paths /x" for a resolved grant card.
fn grant_summary(g: &SkillGrants) -> String {
    if g.is_empty() {
        return "Approved with no extra permissions".into();
    }
    let mut parts = Vec::new();
    if g.network {
        parts.push("network".to_string());
    }
    if !g.tools.is_empty() {
        parts.push(format!("tools {}", g.tools.join(", ")));
    }
    if !g.paths.is_empty() {
        parts.push(format!("write {}", g.paths.join(", ")));
    }
    format!("Granted: {}", sanitize(&parts.join("; ")))
}
