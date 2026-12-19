//! Providers, keys, the catalog, firing and compaction in the store (docs/specs/providers.md §3–§6, §9, §11).
//! **Owner: package U1 (`ui-state-keys`).**
//!
//! `StoreState::providers` holds what `Request::ListProviders` answered and what `Event::ProviderChanged` /
//! `CatalogChanged` pushed; the `AppStore` actions below send the requests and return the daemon's error text to the
//! caller (a rejected key is shown next to the field, not toasted). Phase-0 state: the state holders are real, the
//! actions are stubs; the mock source (`mock/providers.rs`, U1) serves a believable catalog.

use crate::state::StoreState;
use crate::store::AppStore;
use gpui::{Context, Task};
use mlc_protocol::{AgentId, CatalogStatus, KeyId, ProviderId, ProviderState};

/// What the store knows about providers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProvidersState {
    pub list: Vec<ProviderState>,
    pub catalog: Option<CatalogStatus>,
    /// `ListProviders` was answered at least once on this connection.
    pub loaded: bool,
}

impl StoreState {
    pub fn set_providers(&mut self, list: Vec<ProviderState>) -> bool {
        if self.providers.loaded && self.providers.list == list {
            return false;
        }
        self.providers.list = list;
        self.providers.loaded = true;
        self.touch();
        true
    }

    /// Replace one provider's state (or add it).
    pub fn upsert_provider(&mut self, p: ProviderState) -> bool {
        match self.providers.list.iter_mut().find(|x| x.id == p.id) {
            Some(x) if *x == p => return false,
            Some(x) => *x = p,
            None => self.providers.list.push(p),
        }
        self.touch();
        true
    }

    pub fn set_catalog(&mut self, c: CatalogStatus) -> bool {
        if self.providers.catalog.as_ref() == Some(&c) {
            return false;
        }
        self.providers.catalog = Some(c);
        self.touch();
        true
    }

    pub fn provider(&self, id: &ProviderId) -> Option<&ProviderState> { self.providers.list.iter().find(|p| &p.id == id) }
}

fn todo_task<T: 'static>(what: &str) -> Task<Result<T, String>> { Task::ready(Err(format!("{what} is not implemented yet"))) }

impl AppStore {
    /// Fetch every provider with its keys (`ListProviders`).
    pub fn refresh_providers(&mut self, _include_non_chat: bool, _cx: &mut Context<Self>) -> Task<Result<(), String>> { todo_task("provider list") }

    /// Store a key; `slot` `None` adds one (named from `label`). Returns the slot.
    pub fn set_key(&mut self, _provider: ProviderId, _slot: Option<KeyId>, _label: Option<String>, _key: String, _activate: bool, _cx: &mut Context<Self>) -> Task<Result<KeyId, String>> {
        todo_task("storing a key")
    }

    pub fn remove_key(&mut self, _provider: ProviderId, _slot: KeyId, _cx: &mut Context<Self>) -> Task<Result<(), String>> { todo_task("removing a key") }

    pub fn use_key(&mut self, _provider: ProviderId, _slot: KeyId, _cx: &mut Context<Self>) -> Task<Result<(), String>> { todo_task("choosing a key") }

    /// Ask the provider whether the key works; the answer is the message for the user.
    pub fn test_key(&mut self, _provider: ProviderId, _slot: Option<KeyId>, _cx: &mut Context<Self>) -> Task<Result<String, String>> { todo_task("testing a key") }

    /// Copy detected keys (environment, shell files) into the store; `vars` empty: all.
    pub fn import_keys(&mut self, _vars: Vec<String>, _cx: &mut Context<Self>) -> Task<Result<usize, String>> { todo_task("importing keys") }

    /// Another API root for a provider; `None` clears it.
    pub fn set_provider_base_url(&mut self, _provider: ProviderId, _base_url: Option<String>, _cx: &mut Context<Self>) -> Task<Result<(), String>> { todo_task("setting a base URL") }

    pub fn refresh_catalog(&mut self, _cx: &mut Context<Self>) -> Task<Result<(), String>> { todo_task("refreshing the catalog") }

    /// Let an agent go.
    pub fn fire_agent(&mut self, _agent: AgentId, _reason: Option<String>, _cx: &mut Context<Self>) -> Task<Result<(), String>> { todo_task("firing an agent") }

    pub fn rehire_agent(&mut self, _agent: AgentId, _cx: &mut Context<Self>) -> Task<Result<(), String>> { todo_task("rehiring an agent") }

    /// Summarize an agent's earlier conversation now.
    pub fn summarize_agent(&mut self, _agent: AgentId, _cx: &mut Context<Self>) -> Task<Result<(), String>> { todo_task("summarizing an agent") }
}
