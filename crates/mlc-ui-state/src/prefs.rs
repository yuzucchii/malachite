//! UI preferences kept in [`crate::StoreState::prefs`]: preferred provider,
//! model accounts and their assignment to agents, "fast" agents and favorite
//! models. Change them through the `AppStore` setters
//! (`set_preferred_provider`, `set_model_accounts`, `assign_account`,
//! `set_fast`, `toggle_favorite_model`).
//!
//! The preferred provider and the favorite models are persisted as settings
//! ([`PREFERRED_PROVIDER_SETTING`], [`FAVORITE_MODELS_SETTING`]) and read
//! back on every (re)connect; the rest is session-only.

use mlc_protocol::{AgentId, AgentInfo, AuthState, AuthStatus, ProviderId};
use std::collections::{HashMap, HashSet};

/// Setting holding the provider preselected when spawning (a `ProviderId`).
pub const PREFERRED_PROVIDER_SETTING: &str = "ui.spawn.default_provider";
/// Setting holding the favorite models (`[model id, …]`, as in `ListModels`).
pub const FAVORITE_MODELS_SETTING: &str = "ui.models.favorites";

/// An account an agent's model runs on. In daemon mode there is one per
/// signed-in provider (see [`ModelAccount::from_auth`]); the mock and the app's
/// fixtures may list more.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelAccount {
    pub id: usize,
    pub provider: ProviderId,
    pub label: String,
}

impl ModelAccount {
    /// One account per provider that is signed in (`SignedIn { account }`)
    /// or delegated (`External`, e.g. the `claude` CLI), ids from 0 in order.
    pub fn from_auth(auth: &[AuthStatus]) -> Vec<ModelAccount> {
        auth.iter()
            .filter_map(|a| match &a.state {
                AuthState::SignedIn { account, .. } => Some((a.provider.clone(), account.clone().unwrap_or_else(|| a.provider.to_string()))),
                // What is missing for it: the program or its sign-in.
                AuthState::External { .. } if a.provider.is_grok_cli() => None,
                AuthState::External { detail } => Some((a.provider.clone(), detail.clone())),
                _ => None,
            })
            .enumerate()
            .map(|(id, (provider, label))| ModelAccount { id, provider, label })
            .collect()
    }
}

/// Client-side UI preferences (see the module docs).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UiPrefs {
    /// Provider preselected when spawning an agent.
    pub preferred_provider: Option<ProviderId>,
    pub model_accounts: Vec<ModelAccount>,
    /// Account chosen per agent (a [`ModelAccount::id`]); unassigned agents
    /// use the first account of their provider.
    pub agent_accounts: HashMap<AgentId, usize>,
    /// Agents set to "fast" in the model picker.
    pub fast_agents: HashSet<AgentId>,
    /// Favorite model ids, in the order they were added. Empty by default.
    pub favorite_models: Vec<String>,
}

impl UiPrefs {
    /// The account `agent` runs on: its assigned account when that is of the
    /// agent's provider, else the first account of the provider.
    pub fn account_for(&self, agent: &AgentInfo) -> Option<&ModelAccount> {
        let provider = &agent.spec.provider;
        self.agent_accounts
            .get(&agent.id)
            .and_then(|id| self.model_accounts.iter().find(|a| a.id == *id && &a.provider == provider))
            .or_else(|| self.model_accounts.iter().find(|a| &a.provider == provider))
    }

    /// Replace the account list, dropping assignments to accounts that are gone.
    pub(crate) fn set_model_accounts(&mut self, accounts: Vec<ModelAccount>) {
        self.agent_accounts.retain(|_, id| accounts.iter().any(|a| a.id == *id));
        self.model_accounts = accounts;
    }

    /// Add `model` to the favorites, or remove it. Returns whether it is a favorite now.
    pub(crate) fn toggle_favorite(&mut self, model: &str) -> bool {
        match self.favorite_models.iter().position(|m| m == model) {
            Some(i) => {
                self.favorite_models.remove(i);
                false
            }
            None => {
                self.favorite_models.push(model.to_string());
                true
            }
        }
    }

    /// Forget per-agent entries of a removed agent.
    pub(crate) fn forget_agent(&mut self, id: AgentId) {
        self.agent_accounts.remove(&id);
        self.fast_agents.remove(&id);
    }

    /// Apply persisted settings (values that don't parse are ignored).
    pub(crate) fn load_settings(&mut self, provider: Option<serde_json::Value>, favorites: Option<serde_json::Value>) {
        if let Some(v) = provider {
            self.preferred_provider = serde_json::from_value::<Option<ProviderId>>(v).unwrap_or(self.preferred_provider.clone());
        }
        if let Some(v) = favorites
            && let Ok(list) = serde_json::from_value::<Vec<String>>(v)
        {
            self.favorite_models = list;
        }
    }
}
