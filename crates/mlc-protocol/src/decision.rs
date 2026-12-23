//! Plans, forms and skill grants: the cards that wait for the owner (docs/specs/skills.md; capability `plan.v1`).
//!
//! The model never writes UI code. `submit_plan` and `ask_user` give it small declarative JSON ([`PlanInput`],
//! [`Form`]); the harness validates it strictly ([`PlanInput::from_tool_input`], [`Form::from_tool_input`] answer a
//! short corrective message), turns it into a [`Decision`] (persisted by the daemon, so it survives restarts), the UI
//! shows a card, and the owner's [`DecisionAnswer`] reaches the agent as a system input that resumes it. None of the
//! tools block: they answer at once with a `HELD:` text (`crate::skills::hold`).

use crate::ids::{AgentId, CategoryId, DecisionId};
use crate::model::Room;
use crate::skills::{SkillCommand, SkillFinding, SkillGrants, SkillRisk};
use crate::Millis;
use serde::{Deserialize, Serialize};

// ──────────────────────────────────── plans ──────────────────────────────────

pub const PLAN_GOAL_MAX: usize = 300;
pub const PLAN_STEP_MAX: usize = 300;
pub const PLAN_MAX_STEPS: usize = 12;
pub const PLAN_LIST_MAX: usize = 8;
pub const PLAN_ITEM_MAX: usize = 200;

/// A short plan: what the agent will do, with which tools and files. Token-lean on purpose.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PlanInput {
    /// The skill this plan is for (a `skill_load` waits for it). Absent for a general plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<String>,
    pub goal: String,
    pub steps: Vec<PlanStep>,
    /// The plan needs the network.
    #[serde(default)]
    pub network: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PlanStep {
    pub what: String,
    /// Tools and skill commands it will use (`skill_run:extract`, `write_file`, `bash`).
    #[serde(default)]
    pub tools: Vec<String>,
    /// Files or folders it will read or change.
    #[serde(default)]
    pub files: Vec<String>,
}

fn clip_ok(s: &str, max: usize) -> bool { !s.trim().is_empty() && s.chars().count() <= max && !s.contains('\0') }

impl PlanInput {
    /// Parse and validate the model's tool arguments. `Err` is a message for the model that names the fault.
    pub fn from_tool_input(v: &serde_json::Value) -> Result<PlanInput, String> {
        let plan: PlanInput = serde_json::from_value(v.clone())
            .map_err(|e| format!("invalid plan: {e}. Send {{\"goal\":str,\"steps\":[{{\"what\":str,\"tools\":[str]?,\"files\":[str]?}}],\"skill\":str?,\"network\":bool?}}"))?;
        plan.validate()?;
        Ok(plan)
    }

    pub fn validate(&self) -> Result<(), String> {
        if !clip_ok(&self.goal, PLAN_GOAL_MAX) {
            return Err(format!(
                "goal must be 1 to {PLAN_GOAL_MAX} characters (yours has {}): say it in one sentence and put the details in the steps",
                self.goal.chars().count()
            ));
        }
        if self.steps.is_empty() || self.steps.len() > PLAN_MAX_STEPS {
            return Err(format!("a plan has 1 to {PLAN_MAX_STEPS} steps, you sent {}", self.steps.len()));
        }
        if let Some(s) = &self.skill {
            if !crate::skills::valid_skill_name(s) {
                return Err(format!("skill `{s}` is not a skill name"));
            }
        }
        for (i, st) in self.steps.iter().enumerate() {
            let n = i + 1;
            if !clip_ok(&st.what, PLAN_STEP_MAX) {
                return Err(format!("step {n}: `what` must be 1 to {PLAN_STEP_MAX} characters"));
            }
            for (label, list) in [("tools", &st.tools), ("files", &st.files)] {
                if list.len() > PLAN_LIST_MAX || list.iter().any(|x| !clip_ok(x, PLAN_ITEM_MAX)) {
                    return Err(format!("step {n}: `{label}` takes at most {PLAN_LIST_MAX} short strings"));
                }
            }
        }
        Ok(())
    }

    /// Plain text for the agent's record and the card's copy button.
    pub fn render(&self) -> String {
        let mut s = format!("Goal: {}\n", self.goal.trim());
        for (i, st) in self.steps.iter().enumerate() {
            s.push_str(&format!("{}. {}", i + 1, st.what.trim()));
            if !st.tools.is_empty() {
                s.push_str(&format!(" [tools: {}]", st.tools.join(", ")));
            }
            if !st.files.is_empty() {
                s.push_str(&format!(" [files: {}]", st.files.join(", ")));
            }
            s.push('\n');
        }
        if self.network {
            s.push_str("Uses the network.\n");
        }
        s
    }
}

// ──────────────────────────────────── forms ──────────────────────────────────

pub const FORM_TITLE_MAX: usize = 80;
pub const QUESTION_LABEL_MAX: usize = 200;
pub const QUESTION_HELP_MAX: usize = 300;
pub const OPTION_MAX: usize = 80;
pub const OPTIONS_MIN: usize = 2;
pub const OPTIONS_MAX: usize = 12;
pub const TEXT_ANSWER_MAX: usize = 2000;

/// How much a model may ask: strong models get `Open`, mid models `Standard` (docs/specs/round3-plan.md section P;
/// the Guided tier is not built).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FormTier {
    /// At most 3 questions of type choice, yes_no or text.
    Standard,
    /// At most 6 questions, every type.
    #[default]
    Open,
}

impl FormTier {
    pub fn max_questions(self) -> usize { match self { FormTier::Standard => 3, FormTier::Open => 6 } }
    pub fn allows(self, kind: QuestionKind) -> bool {
        match self {
            FormTier::Open => true,
            FormTier::Standard => matches!(kind, QuestionKind::Choice | QuestionKind::YesNo | QuestionKind::Text),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionKind {
    /// Pick one of `options`.
    Choice,
    /// Pick any of `options` (none allowed unless `required`).
    Multi,
    YesNo,
    /// Free text, a line or a few.
    Text,
    Number,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Question {
    /// `[a-z][a-z0-9_]{0,23}`, unique in the form.
    pub id: String,
    #[serde(rename = "type")]
    pub kind: QuestionKind,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    /// For `choice` and `multi`: 2 to 12 short strings (the value is the string).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    /// The recommended answer (autonomy.md §5.2 calls it `recommended`; both names are read). A timeout takes it.
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "recommended")]
    pub default: Option<AnswerValue>,
    /// `number` bounds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    /// Default true. A not-required question may stay empty.
    #[serde(default = "yes")]
    pub required: bool,
}

fn yes() -> bool { true }

/// `s` cut at `max` characters with an ellipsis.
fn clip(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max { s.to_string() } else { format!("{}…", s.chars().take(max.saturating_sub(1)).collect::<String>()) }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct Form {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub questions: Vec<Question>,
}

/// One answered value. The JSON shape is the bare value: `true`, `3`, `"text"`, `["a","b"]`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AnswerValue {
    Bool(bool),
    Num(f64),
    Text(String),
    Many(Vec<String>),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FormAnswer {
    pub id: String,
    pub value: AnswerValue,
}

fn valid_qid(s: &str) -> bool {
    let mut b = s.bytes();
    s.len() <= 24 && b.next().is_some_and(|c| c.is_ascii_lowercase()) && b.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

impl Form {
    /// Parse and validate the model's `ask_user` arguments for `tier`.
    pub fn from_tool_input(v: &serde_json::Value, tier: FormTier) -> Result<Form, String> {
        let form: Form = serde_json::from_value(v.clone()).map_err(|e| {
            format!("invalid form: {e}. Send {{\"title\":str?,\"questions\":[{{\"id\":\"snake\",\"type\":\"choice|multi|yes_no|text|number\",\"label\":str,\"options\":[str]?,\"help\":str?,\"required\":bool?}}]}}")
        })?;
        form.validate(tier)?;
        Ok(form)
    }

    pub fn validate(&self, tier: FormTier) -> Result<(), String> {
        if let Some(t) = &self.title {
            if t.chars().count() > FORM_TITLE_MAX {
                return Err(format!("title is longer than {FORM_TITLE_MAX} characters"));
            }
        }
        if self.questions.is_empty() || self.questions.len() > tier.max_questions() {
            return Err(format!("a form has 1 to {} questions, you sent {}", tier.max_questions(), self.questions.len()));
        }
        let mut seen = std::collections::HashSet::new();
        for q in &self.questions {
            let id = &q.id;
            if !valid_qid(id) {
                return Err(format!("question id `{id}` must be lowercase letters, digits and _, starting with a letter (max 24)"));
            }
            if !seen.insert(id.as_str()) {
                return Err(format!("question id `{id}` is used twice"));
            }
            if !tier.allows(q.kind) {
                return Err(format!("question `{id}`: type {:?} is not available to you (use choice, yes_no or text)", q.kind));
            }
            if !clip_ok(&q.label, QUESTION_LABEL_MAX) {
                return Err(format!("question `{id}`: label must be 1 to {QUESTION_LABEL_MAX} characters"));
            }
            if q.help.as_ref().is_some_and(|h| h.chars().count() > QUESTION_HELP_MAX) {
                return Err(format!("question `{id}`: help is longer than {QUESTION_HELP_MAX} characters"));
            }
            let has_options = matches!(q.kind, QuestionKind::Choice | QuestionKind::Multi);
            if has_options {
                let n = q.options.len();
                if !(OPTIONS_MIN..=OPTIONS_MAX).contains(&n) {
                    return Err(format!("question `{id}`: {:?} needs {OPTIONS_MIN} to {OPTIONS_MAX} options, you sent {n}", q.kind));
                }
                let mut o = std::collections::HashSet::new();
                if q.options.iter().any(|x| !clip_ok(x, OPTION_MAX) || !o.insert(x.as_str())) {
                    return Err(format!("question `{id}`: options must be distinct strings of 1 to {OPTION_MAX} characters"));
                }
            } else if !q.options.is_empty() {
                return Err(format!("question `{id}`: only choice and multi take options"));
            }
            if q.kind == QuestionKind::Number {
                if q.min.zip(q.max).is_some_and(|(a, b)| a > b) || [q.min, q.max].iter().flatten().any(|x| !x.is_finite()) {
                    return Err(format!("question `{id}`: min is above max"));
                }
            } else if q.min.is_some() || q.max.is_some() {
                return Err(format!("question `{id}`: only number takes min and max"));
            }
            if let Some(d) = &q.default {
                self.check_one(q, d).map_err(|e| format!("question `{id}`: default is invalid ({e})"))?;
            }
        }
        Ok(())
    }

    fn check_one(&self, q: &Question, v: &AnswerValue) -> Result<(), String> {
        match (q.kind, v) {
            (QuestionKind::YesNo, AnswerValue::Bool(_)) => Ok(()),
            (QuestionKind::Number, AnswerValue::Num(n)) => {
                if !n.is_finite() || q.min.is_some_and(|m| *n < m) || q.max.is_some_and(|m| *n > m) {
                    Err("number out of range".into())
                } else {
                    Ok(())
                }
            }
            (QuestionKind::Text, AnswerValue::Text(t)) => {
                if t.chars().count() > TEXT_ANSWER_MAX || t.contains('\0') { Err(format!("text is longer than {TEXT_ANSWER_MAX} characters")) } else { Ok(()) }
            }
            (QuestionKind::Choice, AnswerValue::Text(t)) => q.options.contains(t).then_some(()).ok_or_else(|| "not one of the options".into()),
            (QuestionKind::Multi, AnswerValue::Many(list)) => {
                let mut seen = std::collections::HashSet::new();
                if list.iter().all(|t| q.options.contains(t) && seen.insert(t.as_str())) { Ok(()) } else { Err("not a set of the options".into()) }
            }
            _ => Err("wrong kind of value".into()),
        }
    }

    /// Validate the owner's answers against the form and return them in question order, defaults filled in.
    /// An unanswered optional question is left out. `Err` is a message for the UI.
    pub fn check_answers(&self, answers: &[FormAnswer]) -> Result<Vec<FormAnswer>, String> {
        if let Some(a) = answers.iter().find(|a| !self.questions.iter().any(|q| q.id == a.id)) {
            return Err(format!("`{}` is not a question of this form", a.id));
        }
        let mut out = Vec::new();
        for q in &self.questions {
            let given = answers.iter().rev().find(|a| a.id == q.id).map(|a| a.value.clone()).or_else(|| q.default.clone());
            let empty = match &given {
                None => true,
                Some(AnswerValue::Text(t)) => t.trim().is_empty() && q.kind == QuestionKind::Text,
                Some(AnswerValue::Many(l)) => l.is_empty(),
                _ => false,
            };
            if empty {
                if q.required {
                    return Err(format!("answer \"{}\"", q.label));
                }
                continue;
            }
            let v = given.unwrap_or(AnswerValue::Bool(false));
            self.check_one(q, &v).map_err(|e| format!("\"{}\": {e}", q.label))?;
            out.push(FormAnswer { id: q.id.clone(), value: v });
        }
        Ok(out)
    }

    /// The answers as text for the agent's input and the transcript: one `label: answer` line each.
    pub fn render_answers(&self, answers: &[FormAnswer]) -> String {
        let mut s = String::new();
        for q in &self.questions {
            let a = answers.iter().find(|a| a.id == q.id);
            let text = match a.map(|a| &a.value) {
                None => "(no answer)".to_string(),
                Some(AnswerValue::Bool(b)) => if *b { "yes".into() } else { "no".into() },
                Some(AnswerValue::Num(n)) => if n.fract() == 0.0 && n.abs() < 1e15 { format!("{}", *n as i64) } else { format!("{n}") },
                Some(AnswerValue::Text(t)) => t.clone(),
                Some(AnswerValue::Many(l)) => l.join(", "),
            };
            s.push_str(&format!("{}: {}\n", q.label.trim(), text));
        }
        s
    }
}

// ───────────────────────────────── decisions ─────────────────────────────────

/// Which card a [`Decision`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionClass {
    Plan,
    Form,
    SkillGrant,
}

/// The bundle a skill load shows the owner: scan, requested grants and the agent's plan, in one card.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillGrantCard {
    pub skill: String,
    /// First 12 hex chars of the pinned hash.
    pub hash: String,
    pub description: String,
    pub risk: SkillRisk,
    /// The scan's findings (at most [`crate::skills::MAX_FINDINGS_SHOWN`]) and the whole count.
    pub findings: Vec<SkillFinding>,
    pub total_findings: u32,
    pub requested: SkillGrants,
    pub commands: Vec<SkillCommand>,
    pub plan: PlanInput,
    /// The block of a harmful skill was overridden by a typed confirmation (shown in red).
    #[serde(default)]
    pub overridden: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum DecisionKind {
    Plan { plan: PlanInput },
    Form { form: Form },
    SkillGrant { card: Box<SkillGrantCard> },
}

impl DecisionKind {
    pub fn class(&self) -> DecisionClass {
        match self {
            DecisionKind::Plan { .. } => DecisionClass::Plan,
            DecisionKind::Form { .. } => DecisionClass::Form,
            DecisionKind::SkillGrant { .. } => DecisionClass::SkillGrant,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum DecisionState {
    Pending,
    /// A plan or grant was approved. `edited`: the owner changed the plan; `grants`: what a skill grant approved.
    Approved {
        #[serde(default)]
        edited: bool,
        #[serde(default)]
        grants: Option<SkillGrants>,
    },
    Rejected { reason: Option<String> },
    /// A form was answered.
    Answered { answers: Vec<FormAnswer> },
    /// The agent or the shelf entry is gone, or a newer card replaced this one.
    Expired { why: String },
}

impl DecisionState {
    pub fn is_pending(&self) -> bool { matches!(self, DecisionState::Pending) }
}

/// A card waiting for (or already given) the owner's answer. Persisted by the daemon per agent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Decision {
    pub id: DecisionId,
    pub agent: AgentId,
    pub category: CategoryId,
    /// The agent's room, where the card shows in the transcript.
    pub room: Room,
    pub created_ms: Millis,
    #[serde(default)]
    pub resolved_ms: Option<Millis>,
    pub kind: DecisionKind,
    pub state: DecisionState,
    /// The outcome was delivered to the agent as an input (the daemon sets it; an offline agent gets it on `agent on`).
    #[serde(default)]
    pub delivered: bool,
    /// When the harness takes [`Decision::recommended`] if the owner has not answered (autonomy.md §5; `None`: never).
    /// Never set for a skill grant.
    #[serde(default)]
    pub deadline_ms: Option<Millis>,
    /// The option the card highlights and a timeout takes (`None` for a skill grant).
    #[serde(default)]
    pub recommended: Option<Recommended>,
    /// The state was set by the timeout, not by the owner.
    #[serde(default)]
    pub decided_by_timeout: bool,
}

// ─────────────────────────── approval timeouts (docs/specs/autonomy.md §5) ───────────────────────────

/// The option a card recommends, and the one a timeout takes (§5.2).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum Recommended {
    /// A command asked in Workspace-write.
    AllowOnce,
    /// Strict commands, `schedule_add`, writes outside the workspace, network, unknown tools. `instead`: the "Instead"
    /// line when there is one.
    Deny {
        #[serde(default)]
        instead: Option<String>,
    },
    /// A plan: approve as written.
    Approve,
    /// A plan whose agent set `if_no_answer: "reject"`.
    Reject,
    /// A form: each question's recommended answer, or the first option, or "No answer: decide yourself …".
    Answers { answers: Vec<FormAnswer> },
}

impl Recommended {
    /// The button's words: "Allow once", "Deny", "Approve as written", "Reject", "Recommended answers".
    pub fn label(&self) -> &'static str {
        match self {
            Recommended::AllowOnce => "Allow once",
            Recommended::Deny { .. } => "Deny",
            Recommended::Approve => "Approve as written",
            Recommended::Reject => "Reject",
            Recommended::Answers { .. } => "Recommended answers",
        }
    }
}

/// The text of a free-text question with no recommended answer when it times out.
pub const NO_ANSWER_TEXT: &str = "No answer: decide yourself and say what you assumed.";

/// A plan's `if_no_answer` (the `submit_plan` input; the daemon turns it into [`Decision::recommended`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IfNoAnswer {
    #[default]
    Approve,
    Reject,
}

/// Which prompt a request is about (`Request::WaitForMe`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type", content = "id")]
pub enum PromptRef {
    Permission(crate::ids::PermissionId),
    Decision(DecisionId),
}

/// Pre-approval of an agent's plans (setting `agent.<id>.plans`, §5.6).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanApproval {
    /// Make a card and wait (the default).
    #[default]
    Ask,
    /// Approve the next plan, then go back to Ask.
    Next,
    /// Approve every plan (each is still posted as a card marked "pre-approved").
    Always,
}

impl std::str::FromStr for PlanApproval {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim().to_lowercase().as_str() {
            "ask" => Ok(PlanApproval::Ask),
            "next" => Ok(PlanApproval::Next),
            "always" => Ok(PlanApproval::Always),
            other => Err(format!("`{other}` is not ask, next or always")),
        }
    }
}

/// Words for the approval texts.
pub mod timeout_text {
    /// "The owner didn't answer within 30 minutes, so the harness chose: **Allow once**."
    pub fn decided(waited: &str, label: &str) -> String { format!("The owner didn't answer within {waited}, so the harness chose: **{label}**.") }
    /// What a tool call still waiting after `approvals.detach_after` returns (§5.4).
    pub fn held(what: &str, card: &str) -> String {
        format!("HELD: waiting for the owner to approve `{what}` (card {card}). Don't ask again; you'll get a message when it is answered. Keep working on other parts.")
    }
    /// Said in the room when the owner allows a held call later.
    pub fn allowed_later(what: &str) -> String { format!("The owner allowed `{what}`; the agent runs it if its task still needs it.") }
    /// What the agent is told then: the whole call, because the answer may come hours later and after a compaction.
    pub fn allowed_call(what: &str) -> String {
        format!("The owner allowed a call you were waiting for. If your task still needs it, run it now exactly as it was; if not, do nothing and do not repeat finished work.\n{what}")
    }
    /// The card chip with a deadline: "If you don't answer by 4:12 pm (27 min): **Allow once**".
    pub fn chip(by: &str, left: &str, label: &str) -> String { format!("If you don't answer by {by} ({left}): **{label}**") }
    /// The card chip without a deadline.
    pub fn recommended(label: &str) -> String { format!("Recommended: {label}") }
    /// The time left on a chip: "27 min" (once a minute), "59 s" in the last minute, "now" at 0.
    pub fn left(ms: u64) -> String {
        if ms == 0 {
            "now".into()
        } else if ms < 60_000 {
            format!("{} s", ms.div_ceil(1000))
        } else {
            format!("{} min", ms.div_ceil(60_000))
        }
    }
}

impl Decision {
    /// A one-line title for the card header, the badge list and `Part::Decision`.
    pub fn title(&self) -> String {
        match &self.kind {
            DecisionKind::Plan { plan } => format!("Plan: {}", clip(&plan.goal, 80)),
            DecisionKind::Form { form } => form.title.clone().unwrap_or_else(|| clip(&form.questions.first().map(|q| q.label.clone()).unwrap_or_default(), 80)),
            DecisionKind::SkillGrant { card } => format!("Load skill {}", card.skill),
        }
    }
}

/// What the owner sends with `Request::AnswerDecision`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum DecisionAnswer {
    /// Approve a plan or a skill grant. `edited_plan`: the owner's changed plan (the agent gets it as the approved
    /// one). `grants`: for a skill grant, the part of the request that is approved (default: all of it; it can only
    /// narrow the request, see [`SkillGrants::within`]).
    Approve {
        #[serde(default)]
        edited_plan: Option<PlanInput>,
        #[serde(default)]
        grants: Option<SkillGrants>,
        #[serde(default)]
        note: Option<String>,
    },
    Reject {
        #[serde(default)]
        reason: Option<String>,
    },
    /// Answers to a form.
    Answers { answers: Vec<FormAnswer> },
}

/// The text delivered to the agent as a system input when a decision is made (the daemon posts it as
/// `Author::System` and sends it with `AgentCommand::UserMessage`). Owner-typed text is quoted, not interpreted.
pub fn outcome_text(d: &Decision) -> String {
    match (&d.kind, &d.state) {
        (DecisionKind::Plan { plan }, DecisionState::Approved { edited, .. }) => {
            if *edited { format!("The owner approved your plan with changes. Follow this version:\n{}", plan.render()) } else { "The owner approved your plan. Go ahead.".into() }
        }
        (DecisionKind::SkillGrant { card }, DecisionState::Approved { grants, .. }) => {
            let g = grants.clone().unwrap_or_else(|| card.requested.clone());
            let net = if g.network { "network allowed for its scripts" } else { "no network" };
            format!("The owner approved loading skill `{}`. It is loaded now and stays loaded. Grants: {net}; tools: {}; paths: {}. Use its commands with skill_run.",
                card.skill, if g.tools.is_empty() { "none".into() } else { g.tools.join(", ") }, if g.paths.is_empty() { "none".into() } else { g.paths.join(", ") })
        }
        (DecisionKind::SkillGrant { card }, DecisionState::Rejected { reason }) => {
            crate::skills::hold::denied_message(&format!("loading skill `{}`", card.skill), reason.as_deref())
        }
        (_, DecisionState::Rejected { reason }) => crate::skills::hold::denied_message("your plan or question", reason.as_deref()),
        (DecisionKind::Form { form }, DecisionState::Answered { answers }) => format!("The owner answered your questions:\n{}", form.render_answers(answers)),
        (_, DecisionState::Expired { why }) => format!("The card expired: {why}."),
        (_, DecisionState::Pending) => String::new(),
        (_, DecisionState::Approved { .. }) | (_, DecisionState::Answered { .. }) => "The owner answered.".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plan_validation() {
        let ok = json!({"goal":"extract text","steps":[{"what":"run extract on a.pdf","tools":["skill_run:extract"],"files":["out/"]}]});
        let p = PlanInput::from_tool_input(&ok).unwrap();
        assert!(p.render().contains("1. run extract") && p.render().contains("skill_run:extract"));
        assert!(PlanInput::from_tool_input(&json!({"goal":"","steps":[]})).is_err());
        assert!(PlanInput::from_tool_input(&json!({"goal":"x","steps":[]})).is_err());
        assert!(PlanInput::from_tool_input(&json!({"goal":"x","steps":[{"what":""}]})).is_err());
        let thirteen: Vec<_> = (0..13).map(|_| json!({"what":"s"})).collect();
        assert!(PlanInput::from_tool_input(&json!({"goal":"x","steps":thirteen})).is_err());
        assert!(PlanInput::from_tool_input(&json!({"goal":"x","skill":"Bad Name","steps":[{"what":"s"}]})).is_err());
        assert!(PlanInput::from_tool_input(&json!("nope")).unwrap_err().contains("invalid plan"));
    }

    fn form() -> Form {
        Form::from_tool_input(
            &json!({"title":"Setup","questions":[
                {"id":"db","type":"choice","label":"Which database?","options":["postgres","sqlite"]},
                {"id":"feat","type":"multi","label":"Features","options":["a","b","c"],"required":false},
                {"id":"tests","type":"yes_no","label":"Write tests?","default":true},
                {"id":"note","type":"text","label":"Anything else?","required":false},
                {"id":"n","type":"number","label":"How many?","min":1,"max":5}
            ]}),
            FormTier::Open,
        )
        .unwrap()
    }

    #[test]
    fn form_limits_by_tier() {
        let six: Vec<_> = (0..6).map(|i| json!({"id":format!("q{i}"),"type":"yes_no","label":"?"})).collect();
        assert!(Form::from_tool_input(&json!({"questions":six}), FormTier::Open).is_ok());
        assert!(Form::from_tool_input(&json!({"questions":six}), FormTier::Standard).is_err());
        let seven: Vec<_> = (0..7).map(|i| json!({"id":format!("q{i}"),"type":"yes_no","label":"?"})).collect();
        assert!(Form::from_tool_input(&json!({"questions":seven}), FormTier::Open).is_err());
        let n = json!({"questions":[{"id":"n","type":"number","label":"?"}]});
        assert!(Form::from_tool_input(&n, FormTier::Open).is_ok());
        assert!(Form::from_tool_input(&n, FormTier::Standard).unwrap_err().contains("not available"));
    }

    #[test]
    fn form_rejects_bad_shapes() {
        let bad = [
            json!({"questions":[]}),
            json!({"questions":[{"id":"A","type":"text","label":"?"}]}),
            json!({"questions":[{"id":"a","type":"text","label":"?"},{"id":"a","type":"text","label":"?"}]}),
            json!({"questions":[{"id":"a","type":"choice","label":"?","options":["only"]}]}),
            json!({"questions":[{"id":"a","type":"choice","label":"?","options":["x","x"]}]}),
            json!({"questions":[{"id":"a","type":"text","label":"?","options":["x","y"]}]}),
            json!({"questions":[{"id":"a","type":"number","label":"?","min":5,"max":1}]}),
            json!({"questions":[{"id":"a","type":"text","label":"?","min":1}]}),
            json!({"questions":[{"id":"a","type":"choice","label":"?","options":["x","y"],"default":"z"}]}),
            json!({"questions":[{"id":"a","type":"dropdown","label":"?"}]}),
            json!({"questions":[{"id":"a","type":"text","label":" "}]}),
        ];
        for b in bad {
            assert!(Form::from_tool_input(&b, FormTier::Open).is_err(), "{b}");
        }
    }

    #[test]
    fn answers_are_checked_and_rendered() {
        let f = form();
        let a = |id: &str, v: AnswerValue| FormAnswer { id: id.into(), value: v };
        let ok = f
            .check_answers(&[a("db", AnswerValue::Text("sqlite".into())), a("n", AnswerValue::Num(3.0)), a("feat", AnswerValue::Many(vec!["a".into(), "c".into()]))])
            .unwrap();
        assert_eq!(ok.len(), 4, "the default of tests is filled in, note is optional");
        let text = f.render_answers(&ok);
        assert!(text.contains("Which database?: sqlite") && text.contains("Write tests?: yes") && text.contains("How many?: 3") && text.contains("Features: a, c"));
        assert!(f.check_answers(&[a("n", AnswerValue::Num(3.0))]).unwrap_err().contains("Which database?"), "required missing");
        assert!(f.check_answers(&[a("db", AnswerValue::Text("mysql".into())), a("n", AnswerValue::Num(3.0))]).is_err());
        assert!(f.check_answers(&[a("db", AnswerValue::Text("sqlite".into())), a("n", AnswerValue::Num(9.0))]).is_err());
        assert!(f.check_answers(&[a("db", AnswerValue::Text("sqlite".into())), a("n", AnswerValue::Num(f64::NAN))]).is_err());
        assert!(f.check_answers(&[a("zzz", AnswerValue::Bool(true))]).is_err());
        assert!(f.check_answers(&[a("db", AnswerValue::Bool(true)), a("n", AnswerValue::Num(2.0))]).is_err(), "wrong kind of value");
    }

    #[test]
    fn timeout_fields_default_and_question_recommended_alias() {
        let d = Decision {
            id: DecisionId::new(),
            agent: AgentId::new(),
            category: CategoryId::new(),
            room: Room::channel(crate::ChannelId::new()),
            created_ms: 1,
            resolved_ms: None,
            kind: DecisionKind::Plan { plan: PlanInput { goal: "g".into(), steps: vec![PlanStep { what: "w".into(), ..Default::default() }], ..Default::default() } },
            state: DecisionState::Pending,
            delivered: false,
            deadline_ms: Some(5),
            recommended: Some(Recommended::Approve),
            decided_by_timeout: true,
        };
        let mut v = serde_json::to_value(&d).unwrap();
        for k in ["deadline_ms", "recommended", "decided_by_timeout"] {
            v.as_object_mut().unwrap().remove(k);
        }
        let old: Decision = serde_json::from_value(v).unwrap();
        assert_eq!((old.deadline_ms, old.recommended, old.decided_by_timeout), (None, None, false));
        let q: Question = serde_json::from_str(r#"{"id":"a","type":"text","label":"L","recommended":"x"}"#).unwrap();
        assert_eq!(q.default, Some(AnswerValue::Text("x".into())));
        assert_eq!(timeout_text::decided("30 minutes", Recommended::AllowOnce.label()), "The owner didn't answer within 30 minutes, so the harness chose: **Allow once**.");
        assert_eq!(timeout_text::left(27 * 60_000), "27 min");
        assert_eq!(timeout_text::left(59_000), "59 s");
        assert_eq!(timeout_text::left(0), "now");
        assert_eq!("Next".parse::<PlanApproval>(), Ok(PlanApproval::Next));
        assert_eq!(serde_json::to_string(&PromptRef::Decision(d.id)).unwrap(), format!(r#"{{"type":"decision","id":"{}"}}"#, d.id));
    }

    #[test]
    fn answer_value_wire_shape() {
        assert_eq!(serde_json::to_string(&AnswerValue::Bool(true)).unwrap(), "true");
        assert_eq!(serde_json::from_str::<AnswerValue>("[\"a\"]").unwrap(), AnswerValue::Many(vec!["a".into()]));
        assert_eq!(serde_json::from_str::<AnswerValue>("2").unwrap(), AnswerValue::Num(2.0));
        assert_eq!(serde_json::from_str::<AnswerValue>("\"x\"").unwrap(), AnswerValue::Text("x".into()));
    }

    #[test]
    fn outcome_texts() {
        let plan = PlanInput { goal: "g".into(), steps: vec![PlanStep { what: "w".into(), ..Default::default() }], ..Default::default() };
        let mut d = Decision {
            id: DecisionId::new(),
            agent: AgentId::new(),
            category: CategoryId::new(),
            room: Room::channel(crate::ChannelId::new()),
            created_ms: 1,
            resolved_ms: None,
            kind: DecisionKind::Plan { plan },
            state: DecisionState::Pending,
            delivered: false,
            deadline_ms: None,
            recommended: Some(Recommended::Approve),
            decided_by_timeout: false,
        };
        assert_eq!(outcome_text(&d), "");
        d.state = DecisionState::Rejected { reason: Some("too broad".into()) };
        let t = outcome_text(&d);
        assert!(t.starts_with(crate::skills::hold::DENIED_PREFIX) && t.contains("too broad"));
        d.state = DecisionState::Approved { edited: true, grants: None };
        assert!(outcome_text(&d).contains("Goal: g"));
        assert_eq!(d.kind.class(), DecisionClass::Plan);
        let j = serde_json::to_string(&d).unwrap();
        assert_eq!(serde_json::from_str::<Decision>(&j).unwrap(), d);
    }
}
