//! Providers, keys, the catalog, firing and compaction in the store (docs/specs/providers.md §3–§6, §9, §11).
//! **Owner: package U1 (`ui-state-keys`).**
//!
//! `StoreState::providers` holds what `Request::ListProviders` answered and what `Event::ProviderChanged` /
//! `CatalogChanged` pushed; the `AppStore` actions below send the requests and return the daemon's error text to the
//! caller (a rejected key is shown next to the field, not toasted). The mock source (`mock/providers.rs`) serves a
//! believable catalog so `malachite --mock` shows the whole feature.
//!
//! * Key actions (`set_key`, `remove_key`, `use_key`, `use_detected_key`, `test_key`, `import_keys`, `set_provider_base_url`,
//!   `refresh_catalog`, `refresh_providers`) are *quiet*: the refusal text is only returned, with the error code
//!   stripped ("the key is empty", not "BadRequest: the key is empty"), because the caller shows it next to the
//!   field. `fire_agent`, `rehire_agent` and `summarize_agent` are one-click buttons whose caller may not look at the
//!   result, so they also toast a failure.
//! * A daemon that predates these requests answers "unsupported request": the actions return a friendly text
//!   ("Update mlcd to manage keys.") and [`StoreState::can_manage_keys`] turns false until `ListProviders` works.
//!   (`mlc_protocol::build::caps` has no `providers.v1`, so the answer itself is the capability.)
//! * An answer to `ListProviders` is never applied over a `ProviderChanged` event that arrived while it was in
//!   flight (it would roll the page back): the list is asked again, a bounded number of times.

use crate::state::StoreState;
use crate::store::{AppStore, is_unsupported, unexpected};
use gpui::{Context, Task};
use mlc_protocol::keys::{DEFAULT_KEY, key_id_from_label};
use mlc_protocol::{AgentId, CatalogStatus, KeyId, ProviderId, ProviderState, Request, Response};

/// What the store knows about providers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProvidersState {
    pub list: Vec<ProviderState>,
    pub catalog: Option<CatalogStatus>,
    /// `ListProviders` was answered at least once on this connection.
    pub loaded: bool,
    /// The connected mlcd answered a providers request with "unsupported request": it predates keys and providers.
    pub unsupported: bool,
    /// What the page last asked for; a reconnect asks for the same.
    pub include_non_chat: bool,
    /// `ProviderChanged` events applied so far: a `ListProviders` answer that raced one is asked again.
    events: u64,
}

impl StoreState {
    pub fn set_providers(&mut self, mut list: Vec<ProviderState>) -> bool {
        list.retain(|p| !self.hides(&p.id));
        let was_unsupported = std::mem::replace(&mut self.providers.unsupported, false);
        if self.providers.loaded && self.providers.list == list {
            if was_unsupported {
                self.touch();
            }
            return was_unsupported;
        }
        self.providers.list = list;
        self.providers.loaded = true;
        self.touch();
        true
    }

    /// Replace one provider's state (or add it).
    pub fn upsert_provider(&mut self, p: ProviderState) -> bool {
        self.providers.events = self.providers.events.wrapping_add(1);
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

    /// The connected mlcd knows the key and provider requests. True until one of them is answered "unsupported
    /// request" (an mlcd older than this client); true again once `ListProviders` works.
    pub fn can_manage_keys(&self) -> bool { !self.providers.unsupported }

    fn mark_keys_unsupported(&mut self) -> bool {
        if self.providers.unsupported {
            return false;
        }
        self.providers.unsupported = true;
        self.touch();
        true
    }
}

/// What the user reads when the daemon does not know a request.
const UPDATE_MLCD_KEYS: &str = "Update mlcd to manage keys.";
const UPDATE_MLCD_AGENTS: &str = "Update mlcd to let agents go or summarize them.";

/// The text of an error for people: an old daemon gets the friendly line, a refusal loses its `Code: ` prefix
/// (`RpcError`'s display) so it reads as a sentence next to a field.
fn shown(error: &str, unsupported_text: &str) -> String {
    if is_unsupported(error) {
        return unsupported_text.to_string();
    }
    const CODES: [&str; 7] = ["BadRequest: ", "NotFound: ", "Conflict: ", "Unauthorized: ", "PermissionDenied: ", "Unavailable: ", "Internal: "];
    CODES.iter().find_map(|c| error.strip_prefix(c)).unwrap_or(error).to_string()
}

fn ok_only(r: Response) -> Result<(), String> {
    match r {
        Response::Ok => Ok(()),
        other => Err(unexpected(other)),
    }
}

/// How often a `ListProviders` answer is asked again when a `ProviderChanged` event overtook it.
const LIST_ATTEMPTS: u32 = 3;

impl AppStore {
    /// Send one request. `on_ok` applies an answer to the store (notifying only on a real change). A failure is
    /// returned as text for people; `report` also toasts it. An "unsupported request" turns
    /// [`StoreState::can_manage_keys`] off.
    fn providers_call<T: 'static>(
        &mut self,
        request: Request,
        unsupported_text: &'static str,
        report: bool,
        cx: &mut Context<Self>,
        map: impl FnOnce(Response) -> Result<T, String> + 'static,
        on_ok: impl FnOnce(&mut StoreState, &T) + 'static,
    ) -> Task<Result<T, String>> {
        let fut = self.source.call(request);
        cx.spawn(async move |this, cx| {
            let res = fut.await.and_then(map);
            let text = res.as_ref().err().map(|e| shown(e, unsupported_text));
            let _ = this.update(cx, |store, cx| {
                let before = store.state.revision;
                match (&res, &text) {
                    (Ok(v), _) => on_ok(&mut store.state, v),
                    (Err(e), _) if is_unsupported(e) => {
                        store.state.mark_keys_unsupported();
                    }
                    _ => {}
                }
                if store.state.revision != before {
                    cx.notify();
                }
                if let (true, Some(t)) = (report, &text) {
                    store.report_error(t.clone(), cx);
                }
            });
            match (res, text) {
                (Ok(v), _) => Ok(v),
                (Err(_), Some(t)) => Err(t),
                (Err(e), None) => Err(e),
            }
        })
    }

    /// Fetch every provider with its keys (`ListProviders`), replacing the list. `include_non_chat` adds the
    /// providers that only make images, audio or video; the choice is remembered for reconnects. Quiet: the
    /// error is only returned.
    pub fn refresh_providers(&mut self, include_non_chat: bool, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.state.providers.include_non_chat = include_non_chat;
        let src = self.source.clone();
        cx.spawn(async move |this, cx| {
            let mut attempt = 0;
            loop {
                attempt += 1;
                let seen = this.read_with(cx, |s, _| s.state.providers.events).map_err(|e| e.to_string())?;
                let res = src
                    .call(Request::ListProviders { include_non_chat })
                    .await
                    .and_then(|r| match r {
                        Response::Providers(p) => Ok(p),
                        other => Err(unexpected(other)),
                    });
                let applied = this.update(cx, |store, cx| match res {
                    // An event that came meanwhile is at least as new as this answer; the last attempt gives in.
                    Ok(list) if store.state.providers.events == seen || attempt >= LIST_ATTEMPTS => {
                        if store.state.set_providers(list) {
                            cx.notify();
                        }
                        Some(Ok(()))
                    }
                    Ok(_) => None,
                    Err(e) => {
                        if is_unsupported(&e) && store.state.mark_keys_unsupported() {
                            cx.notify();
                        }
                        Some(Err(shown(&e, UPDATE_MLCD_KEYS)))
                    }
                });
                match applied {
                    Ok(Some(out)) => return out,
                    Ok(None) => continue,
                    Err(e) => return Err(e.to_string()),
                }
            }
        })
    }

    /// Store a key. `slot` `None` adds one, named from `label` (the first key of a provider is `default`); an
    /// existing slot is replaced. Returns the slot the key went into, or the daemon's refusal.
    pub fn set_key(
        &mut self,
        provider: ProviderId,
        slot: Option<KeyId>,
        label: Option<String>,
        key: String,
        activate: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<KeyId, String>> {
        let before: Vec<KeyId> = self.state.provider(&provider).map(|p| p.keys.slots.iter().map(|s| s.id.clone()).collect()).unwrap_or_default();
        let guess = slot.clone().or_else(|| if before.is_empty() { Some(DEFAULT_KEY.to_string()) } else { label.as_deref().and_then(key_id_from_label) });
        let request = Request::SetKey { provider: provider.clone(), slot: slot.clone(), label, key, activate };
        let sent = self.providers_call(request, UPDATE_MLCD_KEYS, false, cx, ok_only, |_, _| {});
        let src = self.source.clone();
        cx.spawn(async move |this, cx| {
            sent.await?;
            if let Some(slot) = slot {
                return Ok(slot);
            }
            // The new state comes as an event; when it has not been applied yet, ask for it.
            let find = |this: &gpui::WeakEntity<AppStore>, cx: &mut gpui::AsyncApp| {
                this.read_with(cx, |s, _| {
                    let p = s.state.provider(&provider)?;
                    p.keys.slots.iter().find(|x| !before.contains(&x.id)).map(|x| x.id.clone())
                })
                .ok()
                .flatten()
            };
            if let Some(id) = find(&this, cx) {
                return Ok(id);
            }
            if let Ok(Response::Providers(list)) = src.call(Request::ListProviders { include_non_chat: true }).await {
                let _ = this.update(cx, |s, cx| {
                    for p in list.into_iter().filter(|p| p.id == provider) {
                        if s.state.upsert_provider(p) {
                            cx.notify();
                        }
                    }
                });
                if let Some(id) = find(&this, cx) {
                    return Ok(id);
                }
            }
            // The key replaced a slot of the same name.
            guess.ok_or_else(|| "The key was stored, but its slot is not known yet.".to_string())
        })
    }

    pub fn remove_key(&mut self, provider: ProviderId, slot: KeyId, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.providers_call(Request::RemoveKey { provider, slot }, UPDATE_MLCD_KEYS, false, cx, ok_only, |_, _| {})
    }

    pub fn use_key(&mut self, provider: ProviderId, slot: KeyId, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.providers_call(Request::UseKey { provider, slot }, UPDATE_MLCD_KEYS, false, cx, ok_only, |_, _| {})
    }

    /// Switch the use of a key found in the environment or a shell file on or off for one provider. The daemon
    /// answers `Ok` and pushes the new state as `ProviderChanged`; its refusal comes back as text. Quiet, like the
    /// other key actions: the page shows the answer next to the switch.
    pub fn use_detected_key(&mut self, provider: ProviderId, enabled: bool, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.providers_call(Request::UseDetectedKey { provider, enabled }, UPDATE_MLCD_KEYS, false, cx, ok_only, |_, _| {})
    }

    /// Ask the provider whether the key works. A key it accepts answers `Ok` with the message for the user
    /// ("Key accepted · $4.10 of credit left"); a key it rejects answers `Err` with that message, so a caller that
    /// colours the answer by `Ok` / `Err` is right either way. The result is also recorded on the slot
    /// (`KeySlot::last_check`), which the daemon pushes as `ProviderChanged`.
    pub fn test_key(&mut self, provider: ProviderId, slot: Option<KeyId>, cx: &mut Context<Self>) -> Task<Result<String, String>> {
        let t = self.providers_call(
            Request::TestKey { provider, slot },
            UPDATE_MLCD_KEYS,
            false,
            cx,
            |r| match r {
                Response::KeyChecked(c) => Ok(c),
                other => Err(unexpected(other)),
            },
            |_, _| {},
        );
        cx.spawn(async move |_, _| {
            let check = t.await?;
            let text = match check.detail.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
                Some(d) => format!("{} · {d}", check.message),
                None => check.message,
            };
            if check.ok { Ok(text) } else { Err(text) }
        })
    }

    /// Copy detected keys (environment, shell files) into the store; `vars` empty: all. Returns how many were saved.
    pub fn import_keys(&mut self, vars: Vec<String>, cx: &mut Context<Self>) -> Task<Result<usize, String>> {
        self.providers_call(
            Request::ImportDetectedKeys { vars },
            UPDATE_MLCD_KEYS,
            false,
            cx,
            |r| match r {
                Response::Imported(report) => Ok(report.imported.len()),
                other => Err(unexpected(other)),
            },
            |_, _| {},
        )
    }

    /// Another API root for a provider; `None` clears it.
    pub fn set_provider_base_url(&mut self, provider: ProviderId, base_url: Option<String>, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let base_url = Some(base_url.map(|u| u.trim().to_string()).filter(|u| !u.is_empty()));
        self.providers_call(Request::SetProviderConfig { provider, base_url }, UPDATE_MLCD_KEYS, false, cx, ok_only, |_, _| {})
    }

    /// Fetch OpenRouter's provider and model lists now.
    pub fn refresh_catalog(&mut self, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let t = self.providers_call(
            Request::RefreshCatalog,
            UPDATE_MLCD_KEYS,
            false,
            cx,
            |r| match r {
                Response::Catalog(c) => Ok(c),
                other => Err(unexpected(other)),
            },
            |state, c| {
                state.set_catalog(c.clone());
            },
        );
        cx.spawn(async move |_, _| t.await.map(|_| ()))
    }

    /// Let an agent go. The agent comes back as `AgentUpserted` with `meta.fired` set.
    pub fn fire_agent(&mut self, agent: AgentId, reason: Option<String>, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let reason = reason.map(|r| r.trim().to_string()).filter(|r| !r.is_empty());
        self.providers_call(Request::FireAgent { agent, reason }, UPDATE_MLCD_AGENTS, true, cx, ok_only, |_, _| {})
    }

    pub fn rehire_agent(&mut self, agent: AgentId, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.providers_call(Request::RehireAgent { agent }, UPDATE_MLCD_AGENTS, true, cx, ok_only, |_, _| {})
    }

    /// Summarize an agent's earlier conversation now (the conversation itself is never deleted).
    pub fn summarize_agent(&mut self, agent: AgentId, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.providers_call(Request::SummarizeAgent { agent }, UPDATE_MLCD_AGENTS, true, cx, ok_only, |_, _| {})
    }
}
