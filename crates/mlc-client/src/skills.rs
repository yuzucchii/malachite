//! Typed helpers for skills, plans and media (docs/specs/skills.md; capabilities `skills.v1`, `plan.v1`, `media.v1`).
//! Additive: each wraps one request and checks the shape of the answer.

use crate::{Client, ClientError, Result};
use mlc_protocol::decision::{Decision, DecisionAnswer};
use mlc_protocol::*;

fn unexpected<T>(r: Response) -> Result<T> { Err(ClientError::Unexpected(Box::new(r))) }

impl Client {
    /// `SkillList`: the agent's shelf.
    pub async fn skill_list(&self, agent: AgentId) -> Result<Vec<SkillEntry>> {
        match self.call(Request::SkillList { agent }).await? {
            Response::Skills(v) => Ok(v),
            other => unexpected(other),
        }
    }

    /// `SkillShow`: one skill with scan, body, files, plan and history.
    pub async fn skill_show(&self, agent: AgentId, name: impl Into<String>) -> Result<SkillDetail> {
        match self.call(Request::SkillShow { agent, name: name.into() }).await? {
            Response::SkillDetail(d) => Ok(*d),
            other => unexpected(other),
        }
    }

    /// `SkillInstall`: copy and scan skills from a git URL, `owner/repo` or a working-copy folder. Nothing runs.
    pub async fn skill_install(&self, agent: AgentId, source: impl Into<String>, subdir: Option<String>, load: bool) -> Result<Vec<SkillEntry>> {
        match self.call(Request::SkillInstall { agent, source: source.into(), subdir, load }).await? {
            Response::Skills(v) => Ok(v),
            other => unexpected(other),
        }
    }

    /// `SkillLoad`: request a load (the agent is asked for a plan). Irreversible once approved.
    pub async fn skill_load(&self, agent: AgentId, name: impl Into<String>) -> Result<SkillEntry> {
        match self.call(Request::SkillLoad { agent, name: name.into() }).await? {
            Response::Skill(e) => Ok(e),
            other => unexpected(other),
        }
    }

    /// `SkillOverride`: lift the block of a harmful skill; `typed` must be the skill's name.
    pub async fn skill_override(&self, agent: AgentId, name: impl Into<String>, typed: impl Into<String>) -> Result<SkillEntry> {
        match self.call(Request::SkillOverride { agent, name: name.into(), typed: typed.into() }).await? {
            Response::Skill(e) => Ok(e),
            other => unexpected(other),
        }
    }

    /// `SkillRemove`: take a not-loaded skill off the shelf.
    pub async fn skill_remove(&self, agent: AgentId, name: impl Into<String>) -> Result<()> { self.call_ok(Request::SkillRemove { agent, name: name.into() }).await }

    /// `SkillCommands`: the `/skill:command` list of the agent's loaded skills.
    pub async fn skill_commands(&self, agent: AgentId) -> Result<Vec<SkillCommandInfo>> {
        match self.call(Request::SkillCommands { agent }).await? {
            Response::SkillCommands(v) => Ok(v),
            other => unexpected(other),
        }
    }

    /// `ListDecisions`: plans, forms and skill grants of an agent or a category.
    pub async fn list_decisions(&self, category: Option<CategoryId>, agent: Option<AgentId>, pending_only: bool) -> Result<Vec<Decision>> {
        match self.call(Request::ListDecisions { category, agent, pending_only }).await? {
            Response::OwnerDecisions(v) => Ok(v),
            other => unexpected(other),
        }
    }

    /// `AnswerDecision`: approve, reject or answer a card.
    pub async fn answer_decision(&self, id: DecisionId, answer: DecisionAnswer) -> Result<Decision> {
        match self.call(Request::AnswerDecision { id, answer }).await? {
            Response::OwnerDecision(d) => Ok(d),
            other => unexpected(other),
        }
    }

    /// `MediaTools`: which converters this machine has.
    pub async fn media_tools(&self) -> Result<MediaTools> {
        match self.call(Request::MediaTools).await? {
            Response::MediaTools(t) => Ok(t),
            other => unexpected(other),
        }
    }
}
