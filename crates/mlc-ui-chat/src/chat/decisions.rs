//! Plan, question and skill-grant cards (package U2, docs/specs/skills.md section 15.1).
//!
//! A card is a [`Decision`] kept in the store (`StoreState::decision`, updated by `Event::DecisionChanged` and
//! `ListDecisions`), so it survives restarts: the transcript only holds a pointer (`Part::Decision`) and the card is
//! drawn from the stored decision by id. While a card waits it is drawn above the composer (at most three, "+N
//! more"), where it stays visible when the transcript is scrolled away; the transcript row then shows a one-line stub
//! so the same inputs are never on screen twice. Resolved cards show their outcome in the transcript.
//!
//! * `decisions/logic.rs`: the pure rules (form draft and validation, plan draft, grant switches, badge, dedupe).
//! * `decisions/cards.rs`: drawing.
//!
//! What is typed into a card (form values, plan edits, a reject reason) lives here in [`CardUi`], keyed by the
//! decision id and dropped when the card is resolved. It is session state: after a restart the card is back with its
//! defaults, which is right for an unanswered question.

mod cards;
pub(crate) mod logic;

use std::collections::{HashMap, HashSet};

use super::*;
use mlc_protocol::decision::PromptRef;
pub(crate) use logic::{FormDraft, GrantDraft, PlanDraft};
pub use cards::option_selector;

/// How many waiting cards sit above the composer.
pub const PENDING_CARDS_SHOWN: usize = 3;

/// Debug selectors (`VisualTestContext::debug_bounds`).
pub const PLAN_APPROVE_SELECTOR: &str = "decision-plan-approve";
pub const PLAN_EDIT_SELECTOR: &str = "decision-plan-edit";
pub const PLAN_REJECT_SELECTOR: &str = "decision-plan-reject";
pub const FORM_SEND_SELECTOR: &str = "decision-form-send";
pub const FORM_SKIP_SELECTOR: &str = "decision-form-skip";
pub const GRANT_LOAD_SELECTOR: &str = "decision-grant-load";
pub const GRANT_REJECT_SELECTOR: &str = "decision-grant-reject";
pub const GRANT_NETWORK_SELECTOR: &str = "decision-grant-network";
pub const GRANT_CONFIRM_SELECTOR: &str = "decision-grant-confirm";
pub const REJECT_CONFIRM_SELECTOR: &str = "decision-reject-confirm";
pub const PLAN_GOAL_SELECTOR: &str = "decision-plan-goal";
pub const PENDING_CARDS_SELECTOR: &str = "chat-pending-cards";
/// The review panel and its close button.
pub const REVIEW_PANEL_SELECTOR: &str = "decision-review-panel";
pub const REVIEW_CLOSE_SELECTOR: &str = "decision-review-close";
/// The Review button of the bar of a waiting `plan`, `question` or `skill` card.
pub fn review_selector(kind: &str) -> String { format!("decision-review-{kind}") }

/// The three inputs of one step being edited.
pub(super) struct StepInputs {
    pub what: Entity<TextInput>,
    pub tools: Entity<TextInput>,
    pub files: Entity<TextInput>,
}

pub(super) struct PlanCard {
    pub editing: bool,
    pub rejecting: bool,
    pub goal: Option<Entity<TextInput>>,
    pub steps: Vec<StepInputs>,
    pub reason: Option<Entity<TextInput>>,
}

pub(super) struct FormCard {
    pub draft: FormDraft,
    /// Text and number questions by id.
    pub inputs: HashMap<String, Entity<TextInput>>,
}

pub(super) struct GrantCard {
    pub grants: GrantDraft,
    pub show_all_findings: bool,
    pub plan_open: bool,
    pub rejecting: bool,
    pub reason: Option<Entity<TextInput>>,
    /// The skill's name typed to confirm a harmful skill.
    pub confirm: Option<Entity<TextInput>>,
}

pub(super) enum CardKind {
    Plan(PlanCard),
    Form(FormCard),
    Grant(GrantCard),
}

pub(super) struct Card {
    pub kind: CardKind,
    /// Subscriptions of this card's inputs (dropped with it).
    pub subs: Vec<Subscription>,
}

/// What the cards of this widget are doing right now.
#[derive(Default)]
pub struct CardUi {
    pub(super) cards: HashMap<DecisionId, Card>,
    /// Answers in flight.
    pub(super) busy: HashSet<DecisionId>,
    /// The last answer that failed, shown on the card.
    pub(super) errors: HashMap<DecisionId, String>,
    /// `StoreState::decision_revision` each shown card was drawn at: a move re-measures its transcript row.
    pub(super) seen: HashMap<DecisionId, u64>,
    /// The card open in the review panel.
    pub(super) review: Option<DecisionId>,
}

impl CardUi {
    pub fn is_busy(&self, id: DecisionId) -> bool { self.busy.contains(&id) }
    pub fn error(&self, id: DecisionId) -> Option<&str> { self.errors.get(&id).map(String::as_str) }
    pub fn clear(&mut self) { *self = CardUi::default(); }
}

/// Which input of a card was submitted (Enter).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InputRole {
    /// A field of the form or the plan editor: Enter sends when it can.
    Field,
    /// The optional reject reason: Enter rejects.
    Reason,
    /// The typed skill name: Enter loads when it matches.
    Confirm,
}

impl ChatWidget {
    /// The card UI state (read only; tests and the toolbar badge use it).
    pub fn card_ui(&self) -> &CardUi { &self.cards }

    /// Waiting cards of this room, oldest first: the ones drawn above the composer and how many more there are.
    pub fn pending_cards(&self, cx: &App) -> (Vec<Decision>, usize) {
        let Some(room) = self.room else { return (Vec::new(), 0) };
        let s = self.store.read(cx);
        let (shown, more) = logic::pending_cards(s.pending_decisions_in(room), PENDING_CARDS_SHOWN);
        (shown.into_iter().cloned().collect(), more)
    }

    /// How many cards of the room's agent wait for the owner (its status shows "Waiting for you").
    pub fn agent_waiting(&self, cx: &App) -> usize {
        let Some(room) = self.room else { return 0 };
        let s = self.store.read(cx);
        s.agent_in_room(room).map_or(0, |a| s.pending_decisions_of(a.id).len())
    }

    /// The loose permission requests of this room, repeats folded into one card each.
    pub fn loose_permission_groups(&self, cx: &App) -> Vec<logic::PermissionGroup> { logic::dedupe_permissions(self.loose_permissions(cx)) }

    /// "Wait for me" on a prompt (docs/specs/autonomy.md §5.5): its deadline is removed; the change comes back as an
    /// event. `None` with an mlcd that has no approval timeouts.
    pub(in crate::chat) fn wait_handler(&self, prompt: PromptRef, cx: &Context<Self>) -> Option<parts::ClickHandler> {
        if !self.store.read(cx).can_wait_for_me() {
            return None;
        }
        let weak = cx.entity().downgrade();
        Some(std::rc::Rc::new(move |_, _, cx| {
            let _ = weak.update(cx, |this, cx| {
                this.store.update(cx, |s, cx| s.wait_for_me(prompt, cx)).detach();
            });
        }))
    }

    /// When the soonest deadline chip of this room changes its words next (a minute, or a second in the last minute).
    pub(in crate::chat) fn next_deadline_redraw(&self, now: Millis, cx: &App) -> Option<u64> {
        let room = self.room?;
        let s = self.store.read(cx);
        let agents: Vec<AgentId> = s.agents.values().filter(|a| a.room == room).map(|a| a.id).collect();
        let perms = s.permissions.values().filter(|p| p.resolution == PermissionResolution::Pending && agents.contains(&p.agent)).map(|p| p.deadline_ms);
        let cards = s.pending_decisions_in(room).into_iter().map(|d| d.deadline_ms);
        perms.chain(cards).flatten().filter_map(|d| mlc_ui_state::redraw_in(d.saturating_sub(now))).min()
    }

    /// Cards waiting in this room (all of them), for tests and badges.
    pub fn pending_card_count(&self, cx: &App) -> usize {
        self.room.map_or(0, |r| self.store.read(cx).pending_decisions_in(r).len())
    }

    // ─────────────────────────────── state ───────────────────────────────

    #[allow(clippy::too_many_arguments)]
    pub(super) fn new_input(&mut self, id: DecisionId, role: InputRole, placeholder: &str, text: &str, field: Option<&str>, multi: bool, mono: bool, cx: &mut Context<Self>) -> (Entity<TextInput>, Subscription) {
        let placeholder = placeholder.to_string();
        let text = text.to_string();
        let field = field.map(str::to_string);
        let input = cx.new(move |cx| {
            let mut i = if multi { TextInput::multi_line(cx).rows(1, 4).submit_on_enter(false).bordered(true) } else { TextInput::single_line(cx) };
            i = i.placeholder(placeholder).with_text(text).mono(mono);
            if let Some(f) = field {
                i = i.field(f);
            }
            i
        });
        let sub = cx.subscribe(&input, move |this, _, ev: &InputEvent, cx| match ev {
            InputEvent::Changed => this.card_changed(id, cx),
            InputEvent::Submit(_) => this.card_submit(id, role, cx),
        });
        (input, sub)
    }

    /// Create the interactive state of a pending card the first time it is drawn.
    pub(super) fn ensure_card(&mut self, d: &Decision, cx: &mut Context<Self>) {
        if self.cards.cards.contains_key(&d.id) || !d.state.is_pending() {
            return;
        }
        let id = d.id;
        let mut subs = Vec::new();
        let kind = match &d.kind {
            DecisionKind::Plan { .. } => CardKind::Plan(PlanCard { editing: false, rejecting: false, goal: None, steps: Vec::new(), reason: None }),
            DecisionKind::Form { form } => {
                let draft = FormDraft::new(form);
                let mut inputs = HashMap::new();
                for q in &form.questions {
                    let initial = match draft.get(&q.id) {
                        logic::Field::Text(t) => t.clone(),
                        _ => String::new(),
                    };
                    match q.kind {
                        QuestionKind::Text => {
                            let (i, s) = self.new_input(id, InputRole::Field, "Your answer", &initial, Some(&q.label), true, false, cx);
                            inputs.insert(q.id.clone(), i);
                            subs.push(s);
                        }
                        QuestionKind::Number => {
                            let hint = logic::range_hint(q).map_or_else(|| "A number".to_string(), |h| format!("A number, {h}"));
                            let (i, s) = self.new_input(id, InputRole::Field, &hint, &initial, Some(&q.label), false, true, cx);
                            inputs.insert(q.id.clone(), i);
                            subs.push(s);
                        }
                        _ => {}
                    }
                }
                CardKind::Form(FormCard { draft, inputs })
            }
            DecisionKind::SkillGrant { card } => {
                let confirm = if card.risk == SkillRisk::Harmful {
                    let (i, s) = self.new_input(id, InputRole::Confirm, "Type the skill's name", "", Some("Type the skill name to confirm"), false, true, cx);
                    subs.push(s);
                    Some(i)
                } else {
                    None
                };
                CardKind::Grant(GrantCard { grants: GrantDraft::new(&card.requested), show_all_findings: false, plan_open: false, rejecting: false, reason: None, confirm })
            }
        };
        self.cards.cards.insert(id, Card { kind, subs });
    }

    /// The input of the optional reject reason, created on demand.
    pub(super) fn reason_input(&mut self, id: DecisionId, cx: &mut Context<Self>) -> Option<Entity<TextInput>> {
        let existing = match &self.cards.cards.get(&id)?.kind {
            CardKind::Plan(p) => p.reason.clone(),
            CardKind::Grant(g) => g.reason.clone(),
            CardKind::Form(_) => return None,
        };
        if existing.is_some() {
            return existing;
        }
        let (input, sub) = self.new_input(id, InputRole::Reason, "Reason (optional)", "", Some("Reason for rejecting"), false, false, cx);
        let card = self.cards.cards.get_mut(&id)?;
        card.subs.push(sub);
        match &mut card.kind {
            CardKind::Plan(p) => p.reason = Some(input.clone()),
            CardKind::Grant(g) => g.reason = Some(input.clone()),
            CardKind::Form(_) => {}
        }
        Some(input)
    }

    /// An input of the card changed: draw again (the Send state or the error line may have moved).
    fn card_changed(&mut self, id: DecisionId, cx: &mut Context<Self>) {
        self.sync_form_inputs(id, cx);
        self.cards.errors.remove(&id);
        self.remeasure_card(id, cx);
    }

    /// Copy the typed text of a form's inputs into its draft.
    fn sync_form_inputs(&mut self, id: DecisionId, cx: &mut Context<Self>) {
        let Some(Card { kind: CardKind::Form(f), .. }) = self.cards.cards.get_mut(&id) else { return };
        for (qid, input) in &f.inputs {
            let text = input.read(cx).text().to_string();
            f.draft.set_text(qid, text);
        }
    }

    fn card_submit(&mut self, id: DecisionId, role: InputRole, cx: &mut Context<Self>) {
        match role {
            InputRole::Reason => self.reject_card(id, cx),
            InputRole::Confirm => self.approve_grant(id, cx),
            InputRole::Field => {
                let class = self.store.read(cx).decision(id).map(|d| d.kind.class());
                match class {
                    Some(DecisionClass::Form) => self.send_form(id, cx),
                    Some(DecisionClass::Plan) => self.send_plan_edits(id, cx),
                    _ => {}
                }
            }
        }
    }

    /// Rows of the transcript that show this card (usually one).
    fn card_rows(&self, id: DecisionId, cx: &App) -> Vec<usize> {
        let Some(room) = self.room else { return Vec::new() };
        let msgs = self.store.read(cx).messages(room);
        self.rows
            .iter()
            .enumerate()
            .filter_map(|(ix, r)| match r.kind {
                RowKind::Part { msg_ix, part_ix, row: PartRow::Decision } => match msgs.get(msg_ix)?.parts.get(part_ix)? {
                    Part::Decision { decision, .. } if *decision == id => Some(ix),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    /// The card's height may have changed: measure its transcript row again and draw.
    pub(super) fn remeasure_card(&mut self, id: DecisionId, cx: &mut Context<Self>) {
        for ix in self.card_rows(id, cx) {
            self.list.remeasure_items(ix..ix + 1);
        }
        cx.notify();
    }

    /// After the store's cards moved: re-measure the rows of cards whose revision changed and forget the state of
    /// cards that are no longer waiting.
    pub(super) fn sync_cards(&mut self, cx: &mut Context<Self>) {
        let moved: Vec<DecisionId> = {
            let s = self.store.read(cx);
            self.cards.seen.iter().filter(|(id, rev)| s.decision_revision(**id) != **rev).map(|(id, _)| *id).collect()
        };
        if moved.is_empty() {
            return;
        }
        for id in moved {
            let (rev, pending) = {
                let s = self.store.read(cx);
                (s.decision_revision(id), s.decision(id).is_some_and(|d| d.state.is_pending()))
            };
            self.cards.seen.insert(id, rev);
            if !pending {
                self.cards.cards.remove(&id);
                self.cards.busy.remove(&id);
            }
            for ix in self.card_rows(id, cx) {
                self.list.remeasure_items(ix..ix + 1);
            }
        }
    }

    // ─────────────────────────────── answers ───────────────────────────────

    /// Send the owner's answer and keep the card busy until the daemon replies.
    fn answer_card(&mut self, id: DecisionId, answer: DecisionAnswer, cx: &mut Context<Self>) {
        if !self.cards.busy.insert(id) {
            return;
        }
        self.cards.errors.remove(&id);
        self.remeasure_card(id, cx);
        let task = self.store.update(cx, |s, cx| s.answer_decision(id, answer, cx));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                this.cards.busy.remove(&id);
                match res {
                    Ok(_) => {
                        // The store holds the resolved card now; the rest follows its revision.
                        this.cards.cards.remove(&id);
                    }
                    Err(e) => {
                        this.cards.errors.insert(id, e);
                    }
                }
                this.remeasure_card(id, cx);
            });
        })
        .detach();
    }

    fn reason_of(&self, id: DecisionId, cx: &App) -> Option<String> {
        let input = match &self.cards.cards.get(&id)?.kind {
            CardKind::Plan(p) => p.reason.as_ref()?,
            CardKind::Grant(g) => g.reason.as_ref()?,
            CardKind::Form(_) => return None,
        };
        let t = input.read(cx).text().trim().to_string();
        (!t.is_empty()).then(|| t.chars().take(300).collect())
    }

    /// Open or close the reject-reason row of a plan or grant card.
    pub(super) fn toggle_rejecting(&mut self, id: DecisionId, cx: &mut Context<Self>) {
        let open = match self.cards.cards.get_mut(&id).map(|c| &mut c.kind) {
            Some(CardKind::Plan(p)) => {
                p.rejecting = !p.rejecting;
                p.rejecting
            }
            Some(CardKind::Grant(g)) => {
                g.rejecting = !g.rejecting;
                g.rejecting
            }
            _ => return,
        };
        if open {
            self.reason_input(id, cx);
        }
        self.remeasure_card(id, cx);
    }

    pub(super) fn approve_plan(&mut self, id: DecisionId, cx: &mut Context<Self>) {
        self.answer_card(id, DecisionAnswer::Approve { edited_plan: None, grants: None, note: None }, cx);
    }

    /// Reject a plan, question or grant (a question's Skip is a rejection with the reason "skipped").
    pub(super) fn reject_card(&mut self, id: DecisionId, cx: &mut Context<Self>) {
        let reason = self.reason_of(id, cx);
        self.answer_card(id, DecisionAnswer::Reject { reason }, cx);
    }

    pub(super) fn skip_form(&mut self, id: DecisionId, cx: &mut Context<Self>) {
        self.answer_card(id, DecisionAnswer::Reject { reason: Some("skipped".into()) }, cx);
    }

    /// Switch the plan card into its editor (the steps become inputs) or back.
    pub(super) fn toggle_plan_edit(&mut self, id: DecisionId, cx: &mut Context<Self>) {
        let Some(plan) = self.store.read(cx).decision(id).and_then(|d| match &d.kind {
            DecisionKind::Plan { plan } => Some(plan.clone()),
            _ => None,
        }) else {
            return;
        };
        let editing = matches!(self.cards.cards.get(&id).map(|c| &c.kind), Some(CardKind::Plan(p)) if p.editing);
        if editing {
            if let Some(Card { kind: CardKind::Plan(p), .. }) = self.cards.cards.get_mut(&id) {
                p.editing = false;
            }
        } else {
            let draft = PlanDraft::from_plan(&plan);
            let (goal, gs) = self.new_input(id, InputRole::Field, "What the plan achieves", &draft.goal, Some("Goal"), false, false, cx);
            let mut subs = vec![gs];
            let mut steps = Vec::new();
            for s in &draft.steps {
                let (inputs, mut ss) = self.step_inputs(id, s, cx);
                steps.push(inputs);
                subs.append(&mut ss);
            }
            if let Some(card) = self.cards.cards.get_mut(&id)
                && let CardKind::Plan(p) = &mut card.kind
            {
                p.editing = true;
                p.goal = Some(goal);
                p.steps = steps;
                card.subs.extend(subs);
            }
        }
        self.remeasure_card(id, cx);
    }

    fn step_inputs(&mut self, id: DecisionId, s: &logic::StepDraft, cx: &mut Context<Self>) -> (StepInputs, Vec<Subscription>) {
        let (what, a) = self.new_input(id, InputRole::Field, "What this step does", &s.what, Some("Step"), false, false, cx);
        let (tools, b) = self.new_input(id, InputRole::Field, "Tools, comma separated", &s.tools, Some("Tools of this step"), false, true, cx);
        let (files, c) = self.new_input(id, InputRole::Field, "Files, comma separated", &s.files, Some("Files of this step"), false, true, cx);
        (StepInputs { what, tools, files }, vec![a, b, c])
    }

    /// The plan as the editor shows it now.
    pub(super) fn plan_draft(&self, id: DecisionId, base: &PlanInput, cx: &App) -> Option<PlanDraft> {
        let Some(Card { kind: CardKind::Plan(p), .. }) = self.cards.cards.get(&id) else { return None };
        if !p.editing {
            return None;
        }
        Some(PlanDraft {
            skill: base.skill.clone(),
            goal: p.goal.as_ref().map(|g| g.read(cx).text().to_string()).unwrap_or_default(),
            steps: p
                .steps
                .iter()
                .map(|s| logic::StepDraft { what: s.what.read(cx).text().to_string(), tools: s.tools.read(cx).text().to_string(), files: s.files.read(cx).text().to_string() })
                .collect(),
            network: base.network,
        })
    }

    pub(super) fn add_plan_step(&mut self, id: DecisionId, cx: &mut Context<Self>) {
        let count = match self.cards.cards.get(&id).map(|c| &c.kind) {
            Some(CardKind::Plan(p)) => p.steps.len(),
            _ => return,
        };
        if count >= mlc_protocol::decision::PLAN_MAX_STEPS {
            return;
        }
        let (inputs, subs) = self.step_inputs(id, &logic::StepDraft::default(), cx);
        if let Some(card) = self.cards.cards.get_mut(&id)
            && let CardKind::Plan(p) = &mut card.kind
        {
            p.steps.push(inputs);
            card.subs.extend(subs);
        }
        self.remeasure_card(id, cx);
    }

    pub(super) fn remove_plan_step(&mut self, id: DecisionId, ix: usize, cx: &mut Context<Self>) {
        if let Some(Card { kind: CardKind::Plan(p), .. }) = self.cards.cards.get_mut(&id)
            && p.steps.len() > 1
            && ix < p.steps.len()
        {
            p.steps.remove(ix);
        }
        self.remeasure_card(id, cx);
    }

    pub(super) fn move_plan_step(&mut self, id: DecisionId, ix: usize, delta: isize, cx: &mut Context<Self>) {
        if let Some(Card { kind: CardKind::Plan(p), .. }) = self.cards.cards.get_mut(&id) {
            logic::reorder(&mut p.steps, ix, delta);
        }
        self.remeasure_card(id, cx);
    }

    /// Approve the plan with the owner's changes (or plainly when nothing changed).
    pub(super) fn send_plan_edits(&mut self, id: DecisionId, cx: &mut Context<Self>) {
        let Some(base) = self.store.read(cx).decision(id).and_then(|d| match &d.kind {
            DecisionKind::Plan { plan } => Some(plan.clone()),
            _ => None,
        }) else {
            return;
        };
        let Some(draft) = self.plan_draft(id, &base, cx) else { return };
        match draft.to_plan() {
            Ok(plan) if plan == base => self.approve_plan(id, cx),
            Ok(plan) => self.answer_card(id, DecisionAnswer::Approve { edited_plan: Some(plan), grants: None, note: None }, cx),
            Err(e) => {
                self.cards.errors.insert(id, e);
                self.remeasure_card(id, cx);
            }
        }
    }

    // forms

    pub(super) fn form_choose(&mut self, id: DecisionId, qid: &str, option: &str, cx: &mut Context<Self>) {
        if let Some(Card { kind: CardKind::Form(f), .. }) = self.cards.cards.get_mut(&id) {
            f.draft.set_one(qid, option);
        }
        self.card_changed(id, cx);
    }

    pub(super) fn form_toggle(&mut self, id: DecisionId, qid: &str, option: &str, cx: &mut Context<Self>) {
        if let Some(Card { kind: CardKind::Form(f), .. }) = self.cards.cards.get_mut(&id) {
            f.draft.toggle_option(qid, option);
        }
        self.card_changed(id, cx);
    }

    pub(super) fn form_yes_no(&mut self, id: DecisionId, qid: &str, yes: bool, cx: &mut Context<Self>) {
        if let Some(Card { kind: CardKind::Form(f), .. }) = self.cards.cards.get_mut(&id) {
            f.draft.set_bool(qid, yes);
        }
        self.card_changed(id, cx);
    }

    /// Send the answers when they pass the daemon's own check.
    pub(super) fn send_form(&mut self, id: DecisionId, cx: &mut Context<Self>) {
        self.sync_form_inputs(id, cx);
        let Some(form) = self.store.read(cx).decision(id).and_then(|d| match &d.kind {
            DecisionKind::Form { form } => Some(form.clone()),
            _ => None,
        }) else {
            return;
        };
        let Some(Card { kind: CardKind::Form(f), .. }) = self.cards.cards.get(&id) else { return };
        match f.draft.check(&form) {
            Ok(answers) => self.answer_card(id, DecisionAnswer::Answers { answers }, cx),
            Err(e) => {
                self.cards.errors.insert(id, e);
                self.remeasure_card(id, cx);
            }
        }
    }

    // grants

    pub(super) fn grant_toggle(&mut self, id: DecisionId, what: GrantSwitch, cx: &mut Context<Self>) {
        if let Some(Card { kind: CardKind::Grant(g), .. }) = self.cards.cards.get_mut(&id) {
            match what {
                GrantSwitch::Network => g.grants.toggle_network(),
                GrantSwitch::Tool(i) => g.grants.toggle_tool(i),
                GrantSwitch::Path(i) => g.grants.toggle_path(i),
                GrantSwitch::Findings => g.show_all_findings = !g.show_all_findings,
                GrantSwitch::Plan => g.plan_open = !g.plan_open,
            }
        }
        self.remeasure_card(id, cx);
    }

    /// "Load skill": approve the plan and the (possibly narrowed) grants. A harmful skill needs its name typed.
    pub(super) fn approve_grant(&mut self, id: DecisionId, cx: &mut Context<Self>) {
        let Some(DecisionKind::SkillGrant { card }) = self.store.read(cx).decision(id).map(|d| d.kind.clone()) else { return };
        let Some(Card { kind: CardKind::Grant(g), .. }) = self.cards.cards.get(&id) else { return };
        if card.risk == SkillRisk::Harmful {
            let typed = g.confirm.as_ref().map(|i| i.read(cx).text().to_string()).unwrap_or_default();
            if !logic::typed_matches(&card.skill, &typed) {
                return;
            }
        }
        let grants = g.grants.to_grants();
        self.answer_card(id, DecisionAnswer::Approve { edited_plan: None, grants: Some(grants), note: None }, cx);
    }
}

/// A toggle of a skill-grant card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GrantSwitch {
    Network,
    Tool(usize),
    Path(usize),
    Findings,
    Plan,
}
