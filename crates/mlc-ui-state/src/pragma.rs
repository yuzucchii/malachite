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
use mlc_protocol::tuning::settings::{PRAGMA_ASK, PRAGMA_BUDGET_USD, PRAGMA_BUILDS, PRAGMA_MAX_AGENTS, PRAGMA_MAX_PARALLEL, PRAGMA_MODEL, PRAGMA_REVIEW_ROUNDS};
use mlc_protocol::{AgentId, AgentInfo, AgentPatch, HelperModel, ProviderId, Request, Response};
use serde_json::Value;
use std::collections::HashMap;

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

    /// Builds of workflow agents at once when the owner set no number; `None` while sub-zero has not said what this Mac is.
    pub fn automatic_builds(&self) -> Option<u8> {
        let mac = &self.subzero.budget.as_ref()?.hardware;
        Some(pragma::automatic_builds(mac.cores, mac.mem_bytes))
    }
}

/// The higher-usage terms every GUI place shows before an agent goes to Pragma: facts from the settings and the model
/// list, never invented multipliers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PragmaTerms {
    pub title: String,
    /// One sentence or two each, in order.
    pub lines: Vec<String>,
}

impl PragmaTerms {
    pub const ACCEPT: &'static str = "Turn on Pragma";
    pub const CANCEL: &'static str = "Cancel";
    pub const DONT_ASK: &'static str = "Don't ask again";
}

/// `$3`, `$0.15`, `$0.075`.
fn usd(v: f64) -> String {
    let text = if v < 0.1 { format!("{v:.3}") } else { format!("{v:.2}") };
    format!("${}", if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.') } else { &text })
}

impl StoreState {
    /// The terms for an agent called `name` that runs on `provider` / `model`.
    pub fn pragma_terms(&self, name: &str, provider: &ProviderId, model: &str) -> PragmaTerms {
        let at = format!("@{}", mlc_protocol::mention::handle(name));
        let s = &self.pragma.settings;
        let (provider, model, whose) = match &s.model {
            Some(m) => (&m.provider, m.model.as_str(), "the model chosen in Settings".to_string()),
            None => (provider, model, format!("a copy of {at}'s own model")),
        };
        // "OpenAI (ChatGPT sign-in)" stands in brackets of its own.
        let runs_at = provider.display_name().replace(" (", ", ").replace(')', "");
        let known = self.models.iter().find(|m| m.provider == *provider && m.id == model);
        let price = known.and_then(|m| m.caps.price.as_ref()).filter(|p| p.input.is_some_and(f64::is_finite) && p.output.is_some_and(f64::is_finite));
        let pays = if !provider.uses_api_keys() {
            "Their work counts against the plan you are signed in with.".to_string()
        } else {
            match price {
                Some(p) if p.is_free() => "That model is free to use.".to_string(),
                Some(p) => {
                    format!("It costs {} in and {} out per million tokens, billed to your API key.", usd(p.input.unwrap_or_default()), usd(p.output.unwrap_or_default()))
                }
                None => "Its price is not known here.".to_string(),
            }
        };
        let checked = if s.review_rounds > 0 { ", fresh agents that check the work included" } else { "" };
        // mlcd counts what OpenRouter says a request cost, and tokens × price for every other key. Without either there is
        // nothing for a budget or a spend cap to stop at.
        let counted = !provider.uses_api_keys()
            || *provider == ProviderId::OpenRouter
            || known.and_then(|m| m.caps.price.as_ref()).is_some_and(|p| p.input.is_some() || p.output.is_some());
        let paid = match s.budget_micro_usd {
            _ if !counted => "What it costs on that model cannot be counted, so neither a budget nor a spend cap stops it".to_string(),
            Some(b) => format!("On API keys a workflow pauses at {} (Settings); your spend caps and usage limits still apply", usd(b as f64 / 1e6)),
            None => "On API keys no budget stops a workflow (Settings); your spend caps and usage limits still apply".to_string(),
        };
        PragmaTerms {
            title: format!("Turn on Pragma for {at}?"),
            lines: vec![
                format!(
                    "For real work {at} plans in phases and starts a swarm of agents for each one: up to {} at a time and up to {} in one workflow{checked}.",
                    s.max_parallel, s.max_agents
                ),
                format!("The agents run on {} ({runs_at}), {whose}. {pays}", known.map_or(model, |m| m.display_name.as_str())),
                format!("A swarm can use up a plan's limits or cost a lot. {paid}."),
                "To stop: Cancel on the running workflow in the chat. Moving the slider back starts no new swarms.".into(),
            ],
        }
    }
}

fn setting(r: Result<Response, String>) -> Result<Option<Value>, String> {
    match r? {
        Response::Setting(v) => Ok(v),
        other => Err(unexpected(other)),
    }
}

impl AppStore {
    /// Agents may spawn agents here, when the daemon said (`None`: not known).
    pub fn spawn_on(&self) -> Option<bool> { self.harness_services().filter(|_| !self.capabilities_estimated()).map(|s| s.spawn) }

    /// Why this agent cannot be on Pragma, in the daemon's words (`None`: it can).
    pub fn pragma_block(&self, agent: &AgentInfo) -> Option<Block> {
        let tools = self.models.iter().find(|m| m.provider == agent.spec.provider && m.id == agent.spec.model).and_then(|m| m.caps.tools);
        pragma::block(&agent.spec, &agent.meta, tools, self.spawn_on())
    }

    /// Ask the daemon for the Pragma settings and keep them. An mlcd without Pragma is not asked.
    pub fn refresh_pragma_settings(&mut self, cx: &mut Context<Self>) -> Task<Result<PragmaSettings, String>> {
        if !self.state.can_pragma() {
            return Task::ready(Ok(PragmaSettings::default()));
        }
        let calls: Vec<_> = PragmaSettings::KEYS.iter().map(|key| self.source.call(Request::GetSetting { key: (*key).into() })).collect();
        cx.spawn(async move |this, cx| {
            let mut held = HashMap::new();
            for (key, answer) in PragmaSettings::KEYS.iter().zip(futures::future::join_all(calls).await) {
                if let Some(value) = setting(answer)? {
                    held.insert(*key, value);
                }
            }
            let settings = PragmaSettings::read(|key| held.get(key).cloned());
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

    /// Workers at once (clamped to what the daemon takes).
    pub fn set_pragma_parallel(&mut self, n: u8, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let n = n.clamp(pragma::MIN_MAX_PARALLEL, pragma::MAX_MAX_PARALLEL);
        self.write_pragma(PRAGMA_MAX_PARALLEL, Value::from(n), move |s| s.max_parallel = n, cx)
    }

    /// Agents of one workflow in all (clamped to what the daemon takes).
    pub fn set_pragma_max_agents(&mut self, n: u16, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let n = n.clamp(pragma::MIN_MAX_AGENTS, pragma::MAX_MAX_AGENTS);
        self.write_pragma(PRAGMA_MAX_AGENTS, Value::from(n), move |s| s.max_agents = n, cx)
    }

    /// Micro-dollars one workflow may cost on API keys before it pauses; `None`: no limit (written as a word: a `null`
    /// would come back as "not set", which is the default of $50).
    pub fn set_pragma_budget(&mut self, micro_usd: Option<u64>, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let value = micro_usd.map_or(Value::from(pragma::NO_BUDGET), |m| Value::from(m as f64 / 1e6));
        self.write_pragma(PRAGMA_BUDGET_USD, value, move |s| s.budget_micro_usd = micro_usd, cx)
    }

    /// Most looks of a review; 0: nobody checks the work of a swarm.
    pub fn set_pragma_review_rounds(&mut self, n: u8, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let n = n.min(mlc_protocol::workflow::MAX_ROUNDS);
        self.write_pragma(PRAGMA_REVIEW_ROUNDS, Value::from(n), move |s| s.review_rounds = n, cx)
    }

    /// Builds of workflow agents at once; `None`: from the cores and the memory of the Mac.
    pub fn set_pragma_builds(&mut self, n: Option<u8>, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let n = n.map(|n| n.clamp(1, pragma::MAX_BUILDS));
        self.write_pragma(PRAGMA_BUILDS, n.map_or(Value::Null, Value::from), move |s| s.builds = n, cx)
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
