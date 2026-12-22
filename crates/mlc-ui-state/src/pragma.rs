//! Pragma in the store (docs/specs/pragma.md §2, §5, §7): the owner's settings, whether the daemon knows it, and why an
//! agent cannot be on it. **Owner: package E (`settings`).**
//!
//! The settings are read on every (re)connect and kept in [`StoreState::pragma`], because the chat needs them at once
//! when the thumb reaches Pragma (does it ask first? on which model do the workers run?). The setters write through the
//! daemon's settings table and answer when it took the value; a refusal is returned as text for the place that asked.

use crate::state::StoreState;
use crate::store::{AppStore, unexpected};
use gpui::{Context, Task};
use mlc_protocol::build::caps;
use mlc_protocol::pragma::{self, Block, PragmaSettings};
use mlc_protocol::tuning::settings::{PRAGMA_ASK, PRAGMA_MAX_PARALLEL, PRAGMA_MODEL};
use mlc_protocol::{AgentId, AgentInfo, AgentPatch, HelperModel, Request, Response};
use serde_json::Value;

/// The part of the store about Pragma.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PragmaState {
    /// What the daemon holds (the defaults until it answered).
    pub settings: PragmaSettings,
    /// The settings were read on this connection.
    pub loaded: bool,
}

impl StoreState {
    /// The daemon knows Pragma. Without it nothing in the UI offers the stop: an older mlcd would turn the value into
    /// another level.
    pub fn can_pragma(&self) -> bool { self.daemon_build.as_ref().is_some_and(|b| b.provides(caps::PRAGMA_V1)) }

    /// Why this agent cannot be on Pragma, in the daemon's words (`None`: it can).
    pub fn pragma_block(&self, agent: &AgentInfo) -> Option<Block> {
        let tools = self.models.iter().find(|m| m.provider == agent.spec.provider && m.id == agent.spec.model).and_then(|m| m.caps.tools);
        pragma::block(&agent.spec, &agent.meta, tools, None)
    }
}

fn setting(r: Result<Response, String>) -> Result<Option<Value>, String> {
    match r? {
        Response::Setting(v) => Ok(v),
        other => Err(unexpected(other)),
    }
}

impl AppStore {
    /// Ask the daemon for the Pragma settings and keep them. An mlcd without Pragma is not asked.
    pub fn refresh_pragma_settings(&mut self, cx: &mut Context<Self>) -> Task<Result<PragmaSettings, String>> {
        if !self.state.can_pragma() {
            return Task::ready(Ok(PragmaSettings::default()));
        }
        let get = |key: &str| self.source.call(Request::GetSetting { key: key.into() });
        let (model, parallel, ask) = (get(PRAGMA_MODEL), get(PRAGMA_MAX_PARALLEL), get(PRAGMA_ASK));
        cx.spawn(async move |this, cx| {
            let (model, parallel, ask) = futures::join!(model, parallel, ask);
            let (model, parallel, ask) = (setting(model)?, setting(parallel)?, setting(ask)?);
            let settings = PragmaSettings::from_values(model.as_ref(), parallel.as_ref(), ask.as_ref());
            let _ = this.update(cx, |s, cx| s.pragma_known(settings.clone(), cx));
            Ok(settings)
        })
    }

    fn pragma_known(&mut self, settings: PragmaSettings, cx: &mut Context<Self>) {
        let new = PragmaState { settings, loaded: true };
        if self.state.pragma != new {
            self.state.pragma = new;
            self.state.touch();
            cx.notify();
        }
    }

    /// The model workers run on; `None`: a copy of the agent's own.
    pub fn set_pragma_model(&mut self, model: Option<HelperModel>, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let value = model.as_ref().map_or(Value::Null, |m| serde_json::to_value(HelperModel::new(m.provider.clone(), m.model.clone())).unwrap_or(Value::Null));
        self.write_pragma(PRAGMA_MODEL, value, move |s| s.model = model, cx)
    }

    /// Workers at once (clamped to 1..=16).
    pub fn set_pragma_parallel(&mut self, n: u8, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let n = n.clamp(pragma::MIN_MAX_PARALLEL, pragma::MAX_MAX_PARALLEL);
        self.write_pragma(PRAGMA_MAX_PARALLEL, Value::from(n), move |s| s.max_parallel = n, cx)
    }

    /// Ask before an agent goes to Pragma.
    pub fn set_pragma_ask(&mut self, ask: bool, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.write_pragma(PRAGMA_ASK, Value::Bool(ask), move |s| s.ask = ask, cx)
    }

    fn write_pragma(&mut self, key: &str, value: Value, apply: impl FnOnce(&mut PragmaSettings) + 'static, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let call = self.source.call(Request::SetSetting { key: key.into(), value });
        cx.spawn(async move |this, cx| {
            match call.await? {
                Response::Ok => {}
                other => return Err(unexpected(other)),
            }
            let _ = this.update(cx, |s, cx| {
                let mut settings = s.state.pragma.settings.clone();
                apply(&mut settings);
                s.pragma_known(settings, cx);
            });
            Ok(())
        })
    }

    /// Store an effort (`None`: the model's default) for an agent. The same request as every other edit of an agent: a
    /// busy one refuses it, and the caller shows why.
    pub fn set_effort(&mut self, id: AgentId, effort: Option<String>, cx: &mut Context<Self>) -> Task<Result<AgentInfo, String>> {
        self.update_agent(id, AgentPatch { reasoning_effort: Some(effort), ..Default::default() }, cx)
    }
}
