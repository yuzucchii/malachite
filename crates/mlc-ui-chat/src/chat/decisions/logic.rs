//! The pure part of the cards: no GPUI here, so every rule is unit-tested.
//!
//! * [`FormDraft`]: what the owner has typed or picked so far, turned into [`FormAnswer`]s and checked with the same
//!   [`Form::check_answers`] the daemon uses, so "Send" is enabled exactly when the daemon would accept the answers.
//! * [`PlanDraft`]: the editable copy of a plan (goal, steps with comma-separated tool and file lists), validated with
//!   [`PlanInput::validate`].
//! * [`GrantDraft`]: the grant switches of a skill card. Turning a switch off narrows the request; nothing here can
//!   widen it ([`SkillGrants::within`] holds for every draft).
//! * [`pending_badge`], [`badge_label`]: the notification count over permissions and decisions.
//! * [`dedupe_permissions`]: one card per repeated pending permission request.

use std::collections::HashMap;

use mlc_protocol::{
    AnswerValue, Decision, DecisionClass, DecisionState, Form, FormAnswer, PermissionRequest, PermissionResolution, PlanInput, PlanStep, Question,
    QuestionKind, SkillFinding, SkillGrants, SkillRisk,
};
use mlc_ui_kit::Risk;

// ──────────────────────────────────── forms ──────────────────────────────────

/// One field's current value, as the widgets hold it (numbers stay text until sent).
#[derive(Clone, Debug, PartialEq)]
pub enum Field {
    /// Nothing chosen yet (yes/no and choice without a default).
    Unset,
    Bool(bool),
    One(String),
    Many(Vec<String>),
    /// `text` and `number` questions.
    Text(String),
}

/// The owner's in-progress answers to a [`Form`].
#[derive(Clone, Debug, PartialEq)]
pub struct FormDraft {
    fields: HashMap<String, Field>,
}

impl FormDraft {
    /// Start from the form's defaults.
    pub fn new(form: &Form) -> Self {
        let mut fields = HashMap::new();
        for q in &form.questions {
            let init = match (&q.kind, &q.default) {
                (QuestionKind::YesNo, Some(AnswerValue::Bool(b))) => Field::Bool(*b),
                (QuestionKind::Choice, Some(AnswerValue::Text(t))) => Field::One(t.clone()),
                (QuestionKind::Multi, Some(AnswerValue::Many(l))) => Field::Many(l.clone()),
                (QuestionKind::Text, Some(AnswerValue::Text(t))) => Field::Text(t.clone()),
                (QuestionKind::Number, Some(AnswerValue::Num(n))) => Field::Text(number_text(*n)),
                (QuestionKind::YesNo | QuestionKind::Choice | QuestionKind::Multi, _) => Field::Unset,
                (QuestionKind::Text | QuestionKind::Number, _) => Field::Text(String::new()),
            };
            fields.insert(q.id.clone(), init);
        }
        FormDraft { fields }
    }

    pub fn get(&self, id: &str) -> &Field { self.fields.get(id).unwrap_or(&Field::Unset) }

    pub fn set_bool(&mut self, id: &str, v: bool) { self.fields.insert(id.into(), Field::Bool(v)); }

    pub fn set_one(&mut self, id: &str, option: &str) { self.fields.insert(id.into(), Field::One(option.into())); }

    pub fn set_text(&mut self, id: &str, text: impl Into<String>) { self.fields.insert(id.into(), Field::Text(text.into())); }

    /// Tick or untick one option of a `multi` question (kept in the form's option order on send).
    pub fn toggle_option(&mut self, id: &str, option: &str) {
        let cur = match self.fields.get(id) {
            Some(Field::Many(l)) => l.clone(),
            _ => Vec::new(),
        };
        let next: Vec<String> = if cur.iter().any(|o| o == option) { cur.into_iter().filter(|o| o != option).collect() } else { cur.into_iter().chain([option.to_string()]).collect() };
        self.fields.insert(id.into(), Field::Many(next));
    }

    /// The answers in the daemon's shape, or why they do not parse. Unanswered optional questions are left out.
    /// This does not enforce `required`, ranges or options: [`Self::check`] does (through `Form::check_answers`).
    pub fn answers(&self, form: &Form) -> Result<Vec<FormAnswer>, String> {
        let mut out = Vec::new();
        for q in &form.questions {
            let value = match (q.kind, self.get(&q.id)) {
                (_, Field::Unset) => continue,
                (QuestionKind::YesNo, Field::Bool(b)) => AnswerValue::Bool(*b),
                (QuestionKind::Choice, Field::One(s)) => AnswerValue::Text(s.clone()),
                (QuestionKind::Multi, Field::Many(l)) => {
                    // Option order, not click order: the agent reads a stable list.
                    AnswerValue::Many(q.options.iter().filter(|o| l.contains(o)).cloned().collect())
                }
                (QuestionKind::Text, Field::Text(t)) => AnswerValue::Text(t.trim().to_string()),
                (QuestionKind::Number, Field::Text(t)) => {
                    let t = t.trim();
                    if t.is_empty() {
                        continue;
                    }
                    match parse_number(t) {
                        Some(n) => AnswerValue::Num(n),
                        None => return Err(format!("\"{}\": enter a number", q.label.trim())),
                    }
                }
                _ => return Err(format!("\"{}\": wrong kind of value", q.label.trim())),
            };
            out.push(FormAnswer { id: q.id.clone(), value });
        }
        Ok(out)
    }

    /// The checked answers, or the message to show (the first thing missing or wrong).
    pub fn check(&self, form: &Form) -> Result<Vec<FormAnswer>, String> { form.check_answers(&self.answers(form)?) }

    /// "Send" is enabled exactly when the daemon would accept [`Self::check`]'s answers.
    pub fn can_send(&self, form: &Form) -> bool { self.check(form).is_ok() }

    /// What is wrong, for the line under the form (`None` when it can be sent).
    pub fn problem(&self, form: &Form) -> Option<String> { self.check(form).err() }

    /// Questions that cannot be sent yet and are the cause: the ids, in form order (for marking fields).
    pub fn invalid_ids(&self, form: &Form) -> Vec<String> {
        form.questions
            .iter()
            .filter(|q| {
                let one = Form { title: None, questions: vec![(*q).clone()] };
                match self.answers(&one) {
                    Err(_) => true,
                    Ok(a) => one.check_answers(&a).is_err(),
                }
            })
            .map(|q| q.id.clone())
            .collect()
    }
}

/// `3` for 3.0, `2.5` for 2.5.
pub fn number_text(n: f64) -> String { if n.fract() == 0.0 && n.abs() < 1e15 { format!("{}", n as i64) } else { format!("{n}") } }

/// A finite decimal number typed by a person (`3`, `-2.5`, `1e3`); never `NaN` or infinity.
pub fn parse_number(t: &str) -> Option<f64> { t.trim().parse::<f64>().ok().filter(|n| n.is_finite()) }

/// `1 to 5`, `at least 1`, `at most 5` for a number question, `None` without bounds.
pub fn range_hint(q: &Question) -> Option<String> {
    match (q.min, q.max) {
        (Some(a), Some(b)) => Some(format!("{} to {}", number_text(a), number_text(b))),
        (Some(a), None) => Some(format!("at least {}", number_text(a))),
        (None, Some(b)) => Some(format!("at most {}", number_text(b))),
        (None, None) => None,
    }
}

// ──────────────────────────────────── plans ──────────────────────────────────

/// One editable step: the tool and file lists are comma-separated text while editing.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct StepDraft {
    pub what: String,
    pub tools: String,
    pub files: String,
}

/// An editable copy of a plan.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct PlanDraft {
    pub skill: Option<String>,
    pub goal: String,
    pub steps: Vec<StepDraft>,
    pub network: bool,
}

/// `"a, b ,,c"` into `["a","b","c"]`.
pub fn split_list(s: &str) -> Vec<String> { s.split(',').map(str::trim).filter(|x| !x.is_empty()).map(String::from).collect() }

impl PlanDraft {
    pub fn from_plan(p: &PlanInput) -> Self {
        PlanDraft {
            skill: p.skill.clone(),
            goal: p.goal.clone(),
            steps: p.steps.iter().map(|s| StepDraft { what: s.what.clone(), tools: s.tools.join(", "), files: s.files.join(", ") }).collect(),
            network: p.network,
        }
    }

    /// The plan as the daemon wants it, validated like a model's plan.
    pub fn to_plan(&self) -> Result<PlanInput, String> {
        let plan = PlanInput {
            skill: self.skill.clone(),
            goal: self.goal.trim().to_string(),
            steps: self
                .steps
                .iter()
                .map(|s| PlanStep { what: s.what.trim().to_string(), tools: split_list(&s.tools), files: split_list(&s.files) })
                .collect(),
            network: self.network,
        };
        plan.validate()?;
        Ok(plan)
    }

    /// Did the owner change anything against `original`? (Whitespace and empty list items do not count.)
    pub fn differs_from(&self, original: &PlanInput) -> bool { self.to_plan().map_or(true, |p| &p != original) }

    pub fn add_step(&mut self) {
        if self.steps.len() < mlc_protocol::decision::PLAN_MAX_STEPS {
            self.steps.push(StepDraft::default());
        }
    }

    /// Remove step `ix`; the last remaining step stays.
    pub fn remove_step(&mut self, ix: usize) -> bool {
        if self.steps.len() <= 1 || ix >= self.steps.len() {
            return false;
        }
        self.steps.remove(ix);
        true
    }

    pub fn move_step(&mut self, ix: usize, delta: isize) -> Option<usize> { reorder(&mut self.steps, ix, delta) }
}

/// Move item `ix` by `delta` places (clamped at the ends is refused: `None`). Returns the new index.
pub fn reorder<T>(items: &mut [T], ix: usize, delta: isize) -> Option<usize> {
    let to = ix as isize + delta;
    if ix >= items.len() || to < 0 || to as usize >= items.len() || delta == 0 {
        return None;
    }
    items.swap(ix, to as usize);
    Some(to as usize)
}

// ──────────────────────────────────── grants ─────────────────────────────────

/// A tool entry the harness can approve by name. `bash` and `Bash(git:*)` patterns are information only: each shell
/// command keeps its own policy (docs/specs/skills.md section 0, item 5).
pub fn grantable_tool(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty() && !n.contains('(') && !n.contains('*') && !n.eq_ignore_ascii_case("bash") && !n.eq_ignore_ascii_case("shell")
}

/// The switches of a skill-grant card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantDraft {
    requested: SkillGrants,
    pub network: bool,
    pub tools: Vec<(String, bool)>,
    pub paths: Vec<(String, bool)>,
}

impl GrantDraft {
    /// Everything requested is on (the card's default); entries that cannot be granted are listed but never on.
    pub fn new(requested: &SkillGrants) -> Self {
        GrantDraft {
            requested: requested.clone(),
            network: requested.network,
            tools: requested.tools.iter().map(|t| (t.clone(), grantable_tool(t))).collect(),
            paths: requested.paths.iter().map(|p| (p.clone(), true)).collect(),
        }
    }

    pub fn requested(&self) -> &SkillGrants { &self.requested }

    pub fn toggle_network(&mut self) {
        if self.requested.network {
            self.network = !self.network;
        }
    }

    pub fn toggle_tool(&mut self, ix: usize) {
        if let Some((name, on)) = self.tools.get_mut(ix)
            && grantable_tool(name)
        {
            *on = !*on;
        }
    }

    pub fn toggle_path(&mut self, ix: usize) {
        if let Some((_, on)) = self.paths.get_mut(ix) {
            *on = !*on;
        }
    }

    /// What the owner approves: the request narrowed to the switches that are on.
    pub fn to_grants(&self) -> SkillGrants {
        SkillGrants {
            network: self.network && self.requested.network,
            tools: self.tools.iter().filter(|(n, on)| *on && grantable_tool(n)).map(|(n, _)| n.clone()).collect(),
            paths: self.paths.iter().filter(|(_, on)| *on).map(|(p, _)| p.clone()).collect(),
        }
    }

    /// Anything switched off compared to the default (shown as "narrowed").
    pub fn narrowed(&self) -> bool { self.to_grants() != GrantDraft::new(&self.requested).to_grants() }

    /// Nothing is requested at all (the card shows "No extra permissions").
    pub fn nothing_requested(&self) -> bool { self.requested.is_empty() }
}

/// The skill's name typed to confirm loading a harmful skill. Surrounding whitespace (a pasted newline) is ignored,
/// everything else must match exactly.
pub fn typed_matches(name: &str, typed: &str) -> bool { !name.is_empty() && typed.trim() == name }

/// Map the protocol's risk to the kit's badge.
pub fn risk_of(r: SkillRisk) -> Risk {
    match r {
        SkillRisk::Harmless => Risk::Harmless,
        SkillRisk::Caution => Risk::Caution,
        SkillRisk::Harmful => Risk::Harmful,
    }
}

/// How many findings a card lists before "show all": the top five, always the most severe first.
pub const FINDINGS_SHOWN: usize = 5;

/// The findings to list, and how many are hidden. `total` is the scan's whole count (it can exceed what the card carries).
pub fn visible_findings(findings: &[SkillFinding], total: u32, show_all: bool) -> (&[SkillFinding], usize) {
    let shown = if show_all { findings.len() } else { findings.len().min(FINDINGS_SHOWN) };
    let hidden = (total as usize).max(findings.len()).saturating_sub(shown);
    (&findings[..shown], hidden)
}

// ───────────────────────────────── badge and dedupe ──────────────────────────

/// Pending permission requests plus pending decisions: the number the status bar, the sidebar and the inbox show.
pub fn pending_badge<'a>(permissions: impl IntoIterator<Item = &'a PermissionRequest>, decisions: impl IntoIterator<Item = &'a Decision>) -> usize {
    let p = permissions.into_iter().filter(|p| p.resolution == PermissionResolution::Pending).count();
    let d = decisions.into_iter().filter(|d| d.state.is_pending()).count();
    p + d
}

/// `None` for zero, `"3"`, `"9+"` over nine.
pub fn badge_label(n: usize) -> Option<String> {
    match n {
        0 => None,
        1..=9 => Some(n.to_string()),
        _ => Some("9+".into()),
    }
}

/// One permission request and how many identical pending ones it stands for.
#[derive(Clone, Debug, PartialEq)]
pub struct PermissionGroup {
    pub request: PermissionRequest,
    /// Other pending requests of the same agent and signature that were folded into this one.
    pub repeats: usize,
}

/// Fold pending requests with the same `(agent, signature)` into the oldest one. The daemon joins repeats itself (one
/// card per key); this keeps the transcript clean for cards stored before that, and for a signature-less request it
/// never merges anything. Resolved requests are untouched. Order: oldest first.
pub fn dedupe_permissions(mut requests: Vec<PermissionRequest>) -> Vec<PermissionGroup> {
    requests.sort_by_key(|p| (p.created_ms, p.id));
    let mut out: Vec<PermissionGroup> = Vec::new();
    for r in requests {
        let foldable = r.resolution == PermissionResolution::Pending && !r.signature.trim().is_empty();
        if foldable && let Some(g) = out.iter_mut().find(|g| g.request.resolution == PermissionResolution::Pending && g.request.agent == r.agent && g.request.signature == r.signature) {
            g.repeats += 1;
            continue;
        }
        out.push(PermissionGroup { request: r, repeats: 0 });
    }
    out
}

/// Is `request` a pending repeat of an older pending request of the same agent and signature? (The transcript then
/// shows a one-line stub instead of a second card for the same thing.)
pub fn is_pending_twin<'a>(request: &PermissionRequest, all: impl IntoIterator<Item = &'a PermissionRequest>) -> bool {
    request.resolution == PermissionResolution::Pending
        && !request.signature.trim().is_empty()
        && all.into_iter().any(|o| {
            o.id != request.id
                && o.resolution == PermissionResolution::Pending
                && o.agent == request.agent
                && o.signature == request.signature
                && (o.created_ms, o.id) < (request.created_ms, request.id)
        })
}

/// The sentence under a resolved, owner-denied permission: the agent will not retry it.
pub fn remembered_denial(resolution: &PermissionResolution) -> Option<&'static str> {
    match resolution {
        PermissionResolution::Denied { reason } if mlc_protocol::skills::hold::is_owner_denial(reason.as_deref()) => {
            Some("Remembered: the agent will not ask again until you write to it")
        }
        _ => None,
    }
}

// ───────────────────────────── decision cards: lists ─────────────────────────

/// Pending decisions first (oldest first), at most `max`, and how many more there are.
pub fn pending_cards<'a>(decisions: impl IntoIterator<Item = &'a Decision>, max: usize) -> (Vec<&'a Decision>, usize) {
    let mut v: Vec<&Decision> = decisions.into_iter().filter(|d| d.state.is_pending()).collect();
    v.sort_by_key(|d| (d.created_ms, d.id));
    let more = v.len().saturating_sub(max);
    v.truncate(max);
    (v, more)
}

/// One-line outcome of a resolved card: "Approved", "Approved with changes", "Rejected: reason", "Answered", "Expired: why".
pub fn resolved_line(d: &Decision) -> Option<String> {
    Some(match &d.state {
        DecisionState::Pending => return None,
        DecisionState::Approved { edited, .. } => {
            let base = if d.kind.class() == DecisionClass::SkillGrant { "Loaded" } else { "Approved" };
            if *edited { format!("{base} with changes") } else { base.to_string() }
        }
        DecisionState::Rejected { reason } => match reason.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
            Some(r) => format!("Rejected: {r}"),
            None => "Rejected".into(),
        },
        DecisionState::Answered { .. } => "Answered".into(),
        DecisionState::Expired { why } => format!("Expired: {why}"),
    })
}

/// A fingerprint of the card's visible state: the transcript row is re-measured when it moves.
pub fn card_revision(d: &Decision) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    match &d.state {
        DecisionState::Pending => 0u8.hash(&mut h),
        DecisionState::Approved { edited, .. } => (1u8, *edited).hash(&mut h),
        DecisionState::Rejected { reason } => (2u8, reason).hash(&mut h),
        DecisionState::Answered { answers } => (3u8, answers.len()).hash(&mut h),
        DecisionState::Expired { why } => (4u8, why).hash(&mut h),
    }
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::{AgentId, CategoryId, ChannelId, DecisionKind, FormTier, PermissionId, PermissionSubject, Room};
    use serde_json::json;

    fn form() -> Form {
        Form::from_tool_input(
            &json!({"title":"Setup","questions":[
                {"id":"db","type":"choice","label":"Which database?","options":["postgres","sqlite"]},
                {"id":"feat","type":"multi","label":"Features","options":["a","b","c"],"required":false},
                {"id":"tests","type":"yes_no","label":"Write tests?"},
                {"id":"note","type":"text","label":"Anything else?","required":false},
                {"id":"n","type":"number","label":"How many?","min":1,"max":5}
            ]}),
            FormTier::Open,
        )
        .unwrap()
    }

    #[test]
    fn send_is_enabled_exactly_when_the_daemon_accepts() {
        let f = form();
        let mut d = FormDraft::new(&f);
        assert!(!d.can_send(&f));
        assert_eq!(d.problem(&f).unwrap(), "answer \"Which database?\"");
        d.set_one("db", "sqlite");
        assert_eq!(d.problem(&f).unwrap(), "answer \"Write tests?\"", "yes/no has no default and must be picked");
        d.set_bool("tests", false);
        assert!(d.problem(&f).unwrap().contains("How many?"));
        d.set_text("n", "9");
        assert!(d.problem(&f).unwrap().contains("out of range"), "{:?}", d.problem(&f));
        d.set_text("n", "abc");
        assert_eq!(d.problem(&f).unwrap(), "\"How many?\": enter a number");
        d.set_text("n", " 3 ");
        assert!(d.can_send(&f));
        // Whatever the draft says, the checked answers are what the daemon's check returns for them.
        let checked = d.check(&f).unwrap();
        assert_eq!(checked, f.check_answers(&d.answers(&f).unwrap()).unwrap());
        assert_eq!(checked.len(), 3, "optional multi and text stay out when empty");
    }

    #[test]
    fn nan_inf_and_garbage_numbers_never_pass() {
        let f = form();
        let mut d = FormDraft::new(&f);
        d.set_one("db", "sqlite");
        d.set_bool("tests", true);
        for bad in ["NaN", "inf", "-inf", "1,5", "0x3", "", "  ", "3 4", "--3"] {
            d.set_text("n", bad);
            assert!(!d.can_send(&f), "{bad:?} must not send");
        }
        for good in ["1", "5", "2.5", "+3", "1e0"] {
            d.set_text("n", good);
            assert!(d.can_send(&f), "{good:?} must send: {:?}", d.problem(&f));
        }
        d.set_text("n", "5.01");
        assert!(!d.can_send(&f));
        d.set_text("n", "0.99");
        assert!(!d.can_send(&f));
    }

    #[test]
    fn multi_toggles_and_keeps_option_order() {
        let f = form();
        let mut d = FormDraft::new(&f);
        d.toggle_option("feat", "c");
        d.toggle_option("feat", "a");
        d.set_one("db", "postgres");
        d.set_bool("tests", true);
        d.set_text("n", "1");
        let a = d.check(&f).unwrap();
        let feat = a.iter().find(|a| a.id == "feat").unwrap();
        assert_eq!(feat.value, AnswerValue::Many(vec!["a".into(), "c".into()]));
        d.toggle_option("feat", "c");
        d.toggle_option("feat", "a");
        assert!(!d.check(&f).unwrap().iter().any(|a| a.id == "feat"), "all unticked and optional: no answer");
    }

    #[test]
    fn defaults_prefill_and_required_multi_needs_a_tick() {
        let f = Form::from_tool_input(
            &json!({"questions":[
                {"id":"x","type":"yes_no","label":"x?","default":true},
                {"id":"c","type":"choice","label":"c?","options":["p","q"],"default":"q"},
                {"id":"m","type":"multi","label":"m?","options":["p","q"]},
                {"id":"n","type":"number","label":"n?","default":2}
            ]}),
            FormTier::Open,
        )
        .unwrap();
        let mut d = FormDraft::new(&f);
        assert_eq!(d.get("n"), &Field::Text("2".into()));
        assert_eq!(d.get("c"), &Field::One("q".into()));
        assert_eq!(d.invalid_ids(&f), vec!["m".to_string()]);
        d.toggle_option("m", "p");
        assert!(d.can_send(&f));
        assert!(d.invalid_ids(&f).is_empty());
    }

    #[test]
    fn text_answers_are_trimmed_and_bounded() {
        let f = Form::from_tool_input(&json!({"questions":[{"id":"t","type":"text","label":"t?"}]}), FormTier::Standard).unwrap();
        let mut d = FormDraft::new(&f);
        d.set_text("t", "   ");
        assert!(!d.can_send(&f), "required text cannot be blank");
        d.set_text("t", "  hello \n");
        assert_eq!(d.check(&f).unwrap()[0].value, AnswerValue::Text("hello".into()));
        d.set_text("t", "x".repeat(mlc_protocol::decision::TEXT_ANSWER_MAX + 1));
        assert!(!d.can_send(&f));
    }

    #[test]
    fn range_hints() {
        let f = form();
        assert_eq!(range_hint(f.questions.last().unwrap()).unwrap(), "1 to 5");
        assert_eq!(range_hint(&f.questions[0]), None);
        assert_eq!(number_text(2.5), "2.5");
        assert_eq!(number_text(-3.0), "-3");
    }

    fn plan() -> PlanInput {
        PlanInput {
            skill: Some("pdf-tools".into()),
            goal: "extract text".into(),
            steps: vec![
                PlanStep { what: "run extract".into(), tools: vec!["skill_run:extract".into()], files: vec!["a.pdf".into(), "out/".into()] },
                PlanStep { what: "write notes".into(), tools: vec![], files: vec![] },
            ],
            network: true,
        }
    }

    #[test]
    fn plan_roundtrip_is_the_identity() {
        let p = plan();
        let d = PlanDraft::from_plan(&p);
        assert_eq!(d.steps[0].files, "a.pdf, out/");
        assert_eq!(d.to_plan().unwrap(), p);
        assert!(!d.differs_from(&p));
    }

    #[test]
    fn plan_edits_are_validated_like_a_models_plan() {
        let p = plan();
        let mut d = PlanDraft::from_plan(&p);
        d.steps[1].what = "  ".into();
        assert!(d.to_plan().unwrap_err().contains("step 2"));
        d.steps[1].what = "write notes ".into();
        assert!(!d.differs_from(&p), "whitespace is not a change");
        d.steps[0].tools = "a, b, ,c".into();
        assert!(d.differs_from(&p));
        assert_eq!(d.to_plan().unwrap().steps[0].tools, vec!["a", "b", "c"]);
        d.steps[0].tools = (0..9).map(|i| format!("t{i}")).collect::<Vec<_>>().join(",");
        assert!(d.to_plan().is_err(), "at most 8 tools");
        d.goal = String::new();
        assert!(d.to_plan().unwrap_err().contains("goal"));
    }

    #[test]
    fn plan_step_operations() {
        let mut d = PlanDraft::from_plan(&plan());
        assert_eq!(d.move_step(0, 1), Some(1));
        assert_eq!(d.steps[1].what, "run extract");
        assert_eq!(d.move_step(1, 1), None, "past the end");
        assert_eq!(d.move_step(0, -1), None, "before the start");
        assert!(d.remove_step(0));
        assert!(!d.remove_step(0), "the last step stays");
        for _ in 0..20 {
            d.add_step();
        }
        assert_eq!(d.steps.len(), mlc_protocol::decision::PLAN_MAX_STEPS);
        assert!(d.to_plan().is_err(), "blank added steps do not validate");
    }

    #[test]
    fn reorder_generic() {
        let mut v = vec![1, 2, 3];
        assert_eq!(reorder(&mut v, 2, -2), Some(0));
        assert_eq!(v, vec![3, 2, 1]);
        assert_eq!(reorder(&mut v, 5, 1), None);
        assert_eq!(reorder(&mut v, 0, 0), None);
    }

    fn requested() -> SkillGrants {
        SkillGrants { network: true, tools: vec!["write_file".into(), "Bash(git:*)".into(), "web_fetch".into()], paths: vec!["/Users/me/out".into()] }
    }

    #[test]
    fn grant_switches_only_narrow() {
        let r = requested();
        let mut g = GrantDraft::new(&r);
        let full = g.to_grants();
        assert!(full.network);
        assert_eq!(full.tools, vec!["write_file", "web_fetch"], "Bash patterns are information only, never granted");
        assert!(full.within(&r));
        assert!(!g.narrowed());
        g.toggle_network();
        g.toggle_tool(0);
        g.toggle_tool(1);
        g.toggle_path(0);
        let narrow = g.to_grants();
        assert_eq!(narrow, SkillGrants { network: false, tools: vec!["web_fetch".into()], paths: vec![] });
        assert!(narrow.within(&r));
        assert!(g.narrowed());
        g.toggle_network();
        assert!(g.network);
    }

    #[test]
    fn a_switch_cannot_grant_what_was_not_asked() {
        let r = SkillGrants::default();
        let mut g = GrantDraft::new(&r);
        g.toggle_network();
        g.toggle_tool(3);
        g.toggle_path(0);
        assert!(g.to_grants().is_empty());
        assert!(g.nothing_requested());
        // Even a forced field value is clamped by the request.
        g.network = true;
        assert!(!g.to_grants().network);
    }

    #[test]
    fn bash_is_never_grantable() {
        for t in ["bash", "Bash", "BASH", "Bash(*)", "Bash(rm:*)", "shell", "*", " ", ""] {
            assert!(!grantable_tool(t), "{t:?}");
        }
        for t in ["write_file", "edit_file", "web_fetch", "Read"] {
            assert!(grantable_tool(t), "{t:?}");
        }
        let r = SkillGrants { network: false, tools: vec!["bash".into()], paths: vec![] };
        let mut g = GrantDraft::new(&r);
        g.toggle_tool(0);
        assert!(g.to_grants().is_empty(), "toggling a non-grantable row does nothing");
    }

    #[test]
    fn typed_confirmation_is_exact() {
        assert!(typed_matches("pdf-tools", "pdf-tools"));
        assert!(typed_matches("pdf-tools", " pdf-tools\n"));
        for bad in ["", "pdf-tool", "PDF-TOOLS", "pdf tools", "pdf-tools x", "pdf-toolsx"] {
            assert!(!typed_matches("pdf-tools", bad), "{bad:?}");
        }
        assert!(!typed_matches("", ""), "an empty name never matches");
    }

    fn finding(n: u32, risk: SkillRisk) -> SkillFinding {
        SkillFinding { rule: format!("r{n}"), risk, file: "a".into(), line: Some(n), excerpt: String::new(), why: String::new() }
    }

    #[test]
    fn findings_top_five_then_all() {
        let f: Vec<_> = (0..8).map(|i| finding(i, SkillRisk::Caution)).collect();
        let (shown, hidden) = visible_findings(&f, 8, false);
        assert_eq!((shown.len(), hidden), (5, 3));
        let (shown, hidden) = visible_findings(&f, 8, true);
        assert_eq!((shown.len(), hidden), (8, 0));
        // The scan counted more than the card carries: the count stays honest.
        let (shown, hidden) = visible_findings(&f, 40, true);
        assert_eq!((shown.len(), hidden), (8, 32));
        assert_eq!(visible_findings(&[], 0, false).1, 0);
        assert_eq!(risk_of(SkillRisk::Harmful), Risk::Harmful);
    }

    fn perm(sig: &str, agent: AgentId, ms: u64, res: PermissionResolution) -> PermissionRequest {
        PermissionRequest {
            id: PermissionId::new(),
            agent,
            category: CategoryId::new(),
            subject: PermissionSubject::Network { host: "x".into() },
            reason: String::new(),
            signature: sig.into(),
            resolution: res,
            created_ms: ms,
        }
    }

    #[test]
    fn identical_pending_requests_fold_into_the_oldest() {
        let (a, b) = (AgentId::new(), AgentId::new());
        let reqs = vec![
            perm("curl x", a, 30, PermissionResolution::Pending),
            perm("curl x", a, 10, PermissionResolution::Pending),
            perm("curl x", b, 20, PermissionResolution::Pending),
            perm("curl x", a, 40, PermissionResolution::Pending),
            perm("", a, 50, PermissionResolution::Pending),
            perm("", a, 51, PermissionResolution::Pending),
            perm("curl x", a, 5, PermissionResolution::Denied { reason: None }),
        ];
        let g = dedupe_permissions(reqs);
        assert_eq!(g.len(), 5, "{g:?}");
        let first_pending = g.iter().find(|g| g.request.agent == a && g.request.signature == "curl x" && g.request.resolution == PermissionResolution::Pending).unwrap();
        assert_eq!(first_pending.request.created_ms, 10);
        assert_eq!(first_pending.repeats, 2);
        assert_eq!(g.iter().filter(|g| g.request.signature.is_empty()).count(), 2, "no signature, no folding");
        assert!(g.iter().any(|g| g.request.agent == b && g.repeats == 0), "another agent is never folded");
        assert!(g.windows(2).all(|w| w[0].request.created_ms <= w[1].request.created_ms));
    }

    #[test]
    fn a_pending_repeat_is_a_twin_of_the_older_one() {
        let a = AgentId::new();
        let old = perm("curl x", a, 10, PermissionResolution::Pending);
        let new = perm("curl x", a, 20, PermissionResolution::Pending);
        let other = perm("curl y", a, 5, PermissionResolution::Pending);
        let all = vec![old.clone(), new.clone(), other.clone()];
        assert!(is_pending_twin(&new, &all));
        assert!(!is_pending_twin(&old, &all), "the oldest keeps its card");
        assert!(!is_pending_twin(&other, &all));
        let resolved = perm("curl x", a, 1, PermissionResolution::Denied { reason: None });
        assert!(!is_pending_twin(&new, [&new, &resolved]), "a resolved request is not a card to join");
        let unsigned = perm("", a, 30, PermissionResolution::Pending);
        assert!(!is_pending_twin(&unsigned, [&unsigned, &perm("", a, 1, PermissionResolution::Pending)]));
    }

    #[test]
    fn remembered_denials_are_only_owner_denials() {
        let owner = PermissionResolution::Denied { reason: Some("no".into()) };
        let none = PermissionResolution::Denied { reason: None };
        let cancelled = PermissionResolution::Denied { reason: Some("cancelled: the agent's turn ended before an answer".into()) };
        let expired = PermissionResolution::Denied { reason: Some("expired: the daemon restarted".into()) };
        assert!(remembered_denial(&owner).is_some() && remembered_denial(&none).is_some());
        assert!(remembered_denial(&cancelled).is_none() && remembered_denial(&expired).is_none());
        assert!(remembered_denial(&PermissionResolution::Pending).is_none());
    }

    fn decision(state: DecisionState, ms: u64) -> Decision {
        Decision {
            id: mlc_protocol::DecisionId::new(),
            agent: AgentId::new(),
            category: CategoryId::new(),
            room: Room::channel(ChannelId::new()),
            created_ms: ms,
            resolved_ms: None,
            kind: DecisionKind::Plan { plan: plan() },
            state,
            delivered: false,
        }
    }

    #[test]
    fn badge_counts_permissions_and_decisions_together() {
        let a = AgentId::new();
        let perms = vec![perm("a", a, 1, PermissionResolution::Pending), perm("b", a, 2, PermissionResolution::Denied { reason: None })];
        let decs = vec![decision(DecisionState::Pending, 1), decision(DecisionState::Rejected { reason: None }, 2), decision(DecisionState::Pending, 3)];
        assert_eq!(pending_badge(&perms, &decs), 3);
        assert_eq!(pending_badge(&perms[1..], &decs[1..2]), 0);
        assert_eq!(badge_label(0), None);
        assert_eq!(badge_label(3).as_deref(), Some("3"));
        assert_eq!(badge_label(9).as_deref(), Some("9"));
        assert_eq!(badge_label(10).as_deref(), Some("9+"));
    }

    #[test]
    fn pending_cards_cap_and_count_the_rest() {
        let decs: Vec<_> = [5u64, 1, 4, 2, 3].iter().map(|m| decision(DecisionState::Pending, *m)).chain([decision(DecisionState::Rejected { reason: None }, 0)]).collect();
        let (shown, more) = pending_cards(&decs, 3);
        assert_eq!(shown.iter().map(|d| d.created_ms).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert_eq!(more, 2);
        let (shown, more) = pending_cards(&decs[..0], 3);
        assert!(shown.is_empty() && more == 0);
    }

    #[test]
    fn resolved_lines_and_revisions() {
        let mk = |s| decision(s, 1);
        assert_eq!(resolved_line(&mk(DecisionState::Pending)), None);
        assert_eq!(resolved_line(&mk(DecisionState::Approved { edited: false, grants: None })).unwrap(), "Approved");
        assert_eq!(resolved_line(&mk(DecisionState::Approved { edited: true, grants: None })).unwrap(), "Approved with changes");
        assert_eq!(resolved_line(&mk(DecisionState::Rejected { reason: Some(" too broad ".into()) })).unwrap(), "Rejected: too broad");
        assert_eq!(resolved_line(&mk(DecisionState::Rejected { reason: Some("  ".into()) })).unwrap(), "Rejected");
        assert_eq!(resolved_line(&mk(DecisionState::Expired { why: "replaced by a newer plan".into() })).unwrap(), "Expired: replaced by a newer plan");
        let (p, r) = (mk(DecisionState::Pending), mk(DecisionState::Rejected { reason: None }));
        assert_ne!(card_revision(&p), card_revision(&r));
        assert_eq!(card_revision(&p), card_revision(&mk(DecisionState::Pending)));
    }
}
