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
            SkillState::Installed => "Just added",
            SkillState::Scanned => "Not loaded",
            SkillState::Proposed => "Agent is planning",
            SkillState::Held => "Waiting for your OK",
            SkillState::Loaded => "Loaded",
            SkillState::Denied => "Denied",
            SkillState::Blocked => "Blocked",
        }
    }

    /// One plain sentence for the card: what this state means for the owner.
    pub fn explain(self) -> &'static str {
        match self {
            SkillState::Installed => "Just added. It is being read and scanned; nothing runs.",
            SkillState::Scanned => "Not loaded. Nothing of it runs or enters the agent's prompt until you ask the agent to load it.",
            SkillState::Proposed => "The agent is writing a plan for using this skill. Nothing runs yet.",
            SkillState::Held => "The agent made a plan and is paused until you say OK. Nothing runs until then.",
            SkillState::Loaded => "Loaded for good. It can only be removed by making a new agent.",
            SkillState::Denied => "You said no to loading this version. The agent will not try again.",
            SkillState::Blocked => "The scan found something harmful. Only a typed override moves it on.",
        }
    }
}
impl Risk {
    pub fn label(self) -> &'static str {
        match self {
            Risk::Harmless => "Harmless",
            Risk::Caution => "Caution",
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
    /// Blocked and harmful skills are shelved at the very end (red books).
    pub fn sorts_last(&self) -> bool {
        self.state == SkillState::Blocked || self.risk == Risk::Harmful
    }
    /// Screen-reader label: state and risk in words (colour is never the only carrier).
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
