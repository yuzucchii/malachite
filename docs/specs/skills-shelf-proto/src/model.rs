//! What the shelf needs to know about a skill. In the app this is a thin projection of the protocol's skill
//! record (`SkillView::from(&protocol::Skill)`), so the drawing code never sees protocol types.

use gpui::SharedString;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SkillState {
    Installed,
    Scanned,
    Proposed,
    Held,
    Loaded,
    Denied,
    Blocked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Risk {
    Harmless,
    Caution,
    Harmful,
}

impl SkillState {
    pub fn label(self) -> &'static str {
        match self {
            SkillState::Installed => "Installed",
            SkillState::Scanned => "Scanned",
            SkillState::Proposed => "Plan proposed",
            SkillState::Held => "Waiting for the owner",
            SkillState::Loaded => "Loaded for good",
            SkillState::Denied => "Denied",
            SkillState::Blocked => "Blocked",
        }
    }
}
impl Risk {
    pub fn label(self) -> &'static str {
        match self {
            Risk::Harmless => "Harmless",
            Risk::Caution => "Use caution",
            Risk::Harmful => "Harmful",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Finding {
    pub severity: Risk,
    pub text: SharedString,
}

#[derive(Clone, Debug)]
pub struct SkillView {
    pub id: SharedString,
    pub name: SharedString,
    pub description: SharedString,
    pub state: SkillState,
    pub risk: Risk,
    pub source: SharedString,
    pub commands: Vec<SharedString>,
    pub findings: Vec<Finding>,
}

impl SkillView {
    /// Blocked and harmful skills are shelved at the very end, chained, so nothing else leans on them.
    pub fn sorts_last(&self) -> bool {
        self.state == SkillState::Blocked || self.risk == Risk::Harmful
    }
    pub fn is_chained(&self) -> bool {
        self.sorts_last()
    }
    /// Screen-reader label: state and risk in words, since the cues are physical.
    pub fn aria(&self) -> String {
        format!("{}, {}, {}", self.name, self.state.label(), self.risk.label())
    }
    /// Held: the owner's decision card is open, so Approve / Deny resolve it.
    pub fn can_approve(&self) -> bool {
        self.state == SkillState::Held
    }
    pub fn can_deny(&self) -> bool {
        self.state == SkillState::Held
    }
    /// Scanned (or Denied, to offer it again): the owner asks the agent to load it, which starts the plan.
    pub fn can_load(&self) -> bool {
        matches!(self.state, SkillState::Scanned | SkillState::Denied) && self.risk != Risk::Harmful
    }
    /// Blocked: only a typed override moves it on.
    pub fn can_override(&self) -> bool {
        self.state == SkillState::Blocked
    }
}
