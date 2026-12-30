//! Providers, keys, firing and summaries in [`super::MockSource`] (docs/specs/providers.md §3, §6, §11), so the
//! Providers page, the model picker and the Fire button work in `malachite --mock`.
//!
//! The mock lists every provider of the embedded catalog plus the ChatGPT sign-in, the claude CLI and the
//! `custom:mock` endpoint, and starts with a believable situation: OpenRouter has a key *detected* in `~/.zshrc`
//! (not saved yet), DeepSeek holds a "personal" and a "work" key, Groq's key failed its last check, Together has a
//! key from the environment, Brave Search is detected, Firecrawl is stored and checked ("1,482 credits left").
//! Every request works on that state and pushes the events the daemon would (`ProviderChanged`,
//! `CatalogChanged`, `AgentUpserted`). Nothing leaves the process and no key value is kept: only its hint. A key
//! that contains "invalid" or "bad-key" is the one the mock's provider will reject when tested.
//!
//! The Google sign-in (`google-cloud`, docs/specs/gemini.md §2, §6) starts signed in as `you@example.com · project
//! demo-project`; it takes no key (`SetKey` is refused with the daemon's sentence) and its test is "test sign-in".
//! The ADK agent row (`google-adk`) waits for its runtime ("Install the ADK runtime: `mlc adk install`").
//!
//! The state lives in the mock's settings table under [`STATE_KEY`] (the table is the one place a source module
//! may keep data without touching `Db`), as JSON of [`Stored`].

use super::{Db, MockInner, not_found, rpc_err};
use mlc_protocol::keys::{AUTO_SHELL_KEYS, DEFAULT_KEY, SignIn, key_id_from_label, mask_hint, valid_key_id};
use mlc_protocol::providers::{self, ProviderEntry, ProviderKind};
use mlc_protocol::reasoning::{FastCaps, FastKind, ModelCaps, ModelPrice, ReasoningCaps};
use mlc_protocol::*;
use mlc_protocol::subzero::ProcOwner;
use serde_json::{Value, json};
use std::collections::BTreeSet;

const STATE_KEY: &str = "mock.providers";
/// What a rotated key looks like to the mock provider.
const REJECTED_MARKERS: [&str; 2] = ["invalid", "bad-key"];
/// A key is a short token; this keeps a pasted file out of the mock's state.
const MAX_KEY_LEN: usize = 1024;
const DAY_MS: u64 = 86_400_000;
/// Models OpenRouter's snapshot holds (the daemon's catalog says the same).
const OPENROUTER_MODELS: u32 = 477;
/// Who the mock's Google sign-in is (the daemon's `SignIn::account`: "<email> · project <p>").
pub(super) const GOOGLE_ACCOUNT: &str = "you@example.com · project demo-project";
/// The daemon's refusal of a key on a Google sign-in row (gemini.md §2).
const GOOGLE_NO_KEY: &str = "uses your Google sign-in, not a key. Run `agents-cli login -i` or `gcloud auth application-default login`.";
/// What the ADK row says until its runtime is installed (gemini.md §9).
const ADK_INSTALL: &str = "Install the ADK runtime: `mlc adk install`";

/// Does this row sign in with Google instead of a key?
fn google_signin(p: &ProviderState) -> bool { p.entry.as_ref().is_some_and(ProviderEntry::uses_google_adc) }

struct Stored {
    providers: Vec<ProviderState>,
    /// `provider/slot` of keys the mock provider rejects when tested.
    rejected: BTreeSet<String>,
    catalog: CatalogStatus,
}

fn system_notice(category: CategoryId, room: Room, text: String) -> Message {
    Message { id: MessageId::new(), category, room, author: Author::System, created_ms: now_ms(), parts: vec![Part::Text { text }], status: MessageStatus::Complete, place: Default::default() }
}

impl Stored {
    /// Through JSON: this crate has no direct `serde` dependency to derive with.
    fn to_json(&self) -> Option<Value> {
        Some(json!({ "providers": serde_json::to_value(&self.providers).ok()?, "rejected": self.rejected, "catalog": serde_json::to_value(&self.catalog).ok()? }))
    }

    fn from_json(v: &Value) -> Option<Stored> {
        Some(Stored {
            providers: serde_json::from_value(v.get("providers")?.clone()).ok()?,
            rejected: v.get("rejected")?.as_array()?.iter().filter_map(|s| s.as_str().map(str::to_string)).collect(),
            catalog: serde_json::from_value(v.get("catalog")?.clone()).ok()?,
        })
    }
}

fn rejected_key(provider: &ProviderId, slot: &str) -> String { format!("{provider}/{slot}") }

fn state_of(e: &ProviderEntry) -> ProviderState {
    ProviderState { id: ProviderId::from_slug(&e.slug), name: e.name.clone(), kind: e.kind, entry: Some(e.clone()), keys: ProviderKeys::default(), reach: Reach::Unavailable, models: None, note: None }
}

fn built_in(id: ProviderId, kind: ProviderKind, reach: Reach, note: &str) -> ProviderState {
    ProviderState { name: id.display_name(), id, kind, entry: None, keys: ProviderKeys::default(), reach, models: None, note: Some(note.into()) }
}

fn slot(id: &str, label: &str, source: KeySource, hint: &str, created_ms: Millis) -> KeySlot {
    KeySlot { id: id.into(), label: label.into(), source, hint: hint.into(), created_ms, last_used_ms: None, last_check: None }
}

fn check(ok: bool, message: &str, detail: Option<&str>, checked_ms: Millis) -> KeyCheck {
    KeyCheck { ok, message: message.into(), checked_ms, detail: detail.map(str::to_string) }
}

/// The slot a shell-file key becomes while it is switched on (the daemon lists it among the slots then, and only then).
fn shell_slot(var: &str, file: &str, hint: &str, now: Millis) -> KeySlot {
    let id: String = var.to_lowercase().replace('_', "-").chars().take(32).collect();
    slot(&id, var, KeySource::ShellRc { var: var.into(), file: file.into() }, hint, now)
}

/// A shell-file key as the daemon shows it: an entry of `detected`, and, while it is switched on, a slot with a
/// source tag. A provider the owner did not ask for (anything but `AUTO_SHELL_KEYS`) starts switched off: such a key
/// is not a sign-in and is not used behind the person's back.
fn detect(p: &mut ProviderState, var: &str, file: &str, hint: &str, now: Millis, enabled: bool) {
    let s = shell_slot(var, file, hint, now);
    p.keys.detected.push(DetectedKey { var: var.into(), provider: p.id.clone(), source: s.source.clone(), hint: hint.into(), saved: false, enabled });
    if enabled {
        p.keys.active.get_or_insert_with(|| s.id.clone());
        p.keys.slots.push(s);
    }
}

fn auto_shell_key(p: &ProviderState) -> bool { p.id.catalog_slug().is_some_and(|s| AUTO_SHELL_KEYS.contains(&s)) }

fn seed() -> Stored {
    let now = now_ms();
    let mut list: Vec<ProviderState> = Vec::new();
    for e in providers::catalog() {
        list.push(state_of(e));
    }
    // The gateway first, then what signs in or runs locally, then search, then the rest by name.
    let rank = |p: &ProviderState| match (&p.id, p.kind) {
        (ProviderId::OpenRouter, _) => 0,
        (_, ProviderKind::Search) => 3,
        _ => 4,
    };
    list.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    list.insert(1.min(list.len()), built_in(ProviderId::ClaudeCode, ProviderKind::Chat, Reach::Cli, "Runs through the claude CLI with your Claude subscription."));
    list.insert(2.min(list.len()), built_in(ProviderId::OpenAi, ProviderKind::Chat, Reach::Subscription, "Signed in with ChatGPT."));
    list.insert(3.min(list.len()), built_in(ProviderId::Custom("mock".into()), ProviderKind::Chat, Reach::Custom, "The mock endpoint: answers without a network."));

    let mut rejected = BTreeSet::new();
    let at = |list: &mut Vec<ProviderState>, slug: &str| list.iter().position(|p| p.id == ProviderId::from_slug(slug));
    if let Some(i) = at(&mut list, "openrouter") {
        let p = &mut list[i];
        let var = p.entry.as_ref().and_then(|e| e.key_env.first().cloned()).unwrap_or_else(|| "OPEN_ROUTER_API_KEY".into());
        let on = auto_shell_key(p);
        detect(p, &var, "~/.zshrc", "…9c2e", now, on);
        // OpenRouter documents a sign-in: the page offers it before any key.
        p.keys.signin_available = true;
    }
    if let Some(i) = at(&mut list, "deepseek") {
        let p = &mut list[i];
        let mut personal = slot("personal", "Personal", KeySource::Stored, "…41ab", now - 20 * DAY_MS);
        personal.last_used_ms = Some(now - 90_000);
        personal.last_check = Some(check(true, "Key accepted", Some("12 models listed"), now - 3 * DAY_MS));
        p.keys.slots = vec![personal, slot("work", "Work", KeySource::Stored, "…77d0", now - 6 * DAY_MS)];
        p.keys.active = Some("personal".into());
        // DeepSeek's key sits in the shell file too: found, not used until the switch is turned on.
        let var = p.entry.as_ref().and_then(|e| e.key_env.first().cloned()).unwrap_or_else(|| "DEEPSEEK_API_KEY".into());
        let on = auto_shell_key(p);
        detect(p, &var, "~/.zshrc", "…d3a8", now, on);
    }
    if let Some(i) = at(&mut list, "groq") {
        let p = &mut list[i];
        let mut s = slot(DEFAULT_KEY, "Default", KeySource::Stored, "…e5f1", now - 40 * DAY_MS);
        s.last_check = Some(check(false, "401: the provider rejected this key", None, now - 2 * 3_600_000));
        rejected.insert(rejected_key(&p.id, DEFAULT_KEY));
        p.keys.slots = vec![s];
        p.keys.active = Some(DEFAULT_KEY.into());
    }
    if let Some(i) = at(&mut list, "together") {
        let p = &mut list[i];
        let var = p.entry.as_ref().and_then(|e| e.key_env.first().cloned()).unwrap_or_else(|| "TOGETHER_API_KEY".into());
        let id = var.to_lowercase().replace('_', "-");
        p.keys.slots = vec![slot(&id, &var, KeySource::Env { var: var.clone() }, "…b208", now)];
        p.keys.active = Some(id);
    }
    if let Some(i) = at(&mut list, "brave-search") {
        let p = &mut list[i];
        let var = p.entry.as_ref().and_then(|e| e.key_env.first().cloned()).unwrap_or_else(|| "BRAVE_SEARCH_API_KEY".into());
        let on = auto_shell_key(p);
        detect(p, &var, "~/.zshrc", "…c4d7", now, on);
    }
    if let Some(i) = at(&mut list, "firecrawl") {
        let p = &mut list[i];
        let var = p.entry.as_ref().and_then(|e| e.key_env.first().cloned()).unwrap_or_else(|| "FIRECRAWL_API_KEY".into());
        let on = auto_shell_key(p);
        detect(p, &var, "~/.zshrc", "…58aa", now, on);
        if let Some(s) = p.keys.slots.first_mut() {
            s.last_used_ms = Some(now - 3_600_000);
            s.last_check = Some(check(true, "Key accepted", Some("1,482 credits left"), now - 3_600_000));
        }
    }
    // Every provider with a documented sign-in offers it.
    for p in list.iter_mut().filter(|p| p.entry.as_ref().is_some_and(|e| e.oauth.is_some())) {
        p.keys.signin_available = true;
    }
    // The Google sign-in: signed in, no key slots (gemini.md §2). The ADK row needs its runtime first.
    for p in list.iter_mut().filter(|p| google_signin(p)) {
        p.keys.signin_available = true;
        if p.entry.as_ref().is_some_and(ProviderEntry::is_adk_backend) {
            p.reach = Reach::Cli;
            p.note = Some(ADK_INSTALL.into());
        } else {
            p.reach = Reach::Subscription;
            p.keys.signed_in = Some(SignIn { account: Some(GOOGLE_ACCOUNT.into()), expires_ms: None });
            p.models = Some(direct_models("google-cloud").len() as u32);
        }
    }
    for p in list.iter_mut().filter(|p| p.id.is_grok_cli()) {
        p.reach = Reach::Cli;
        p.note = Some("Grok is not signed in. Run `grok login` in a terminal.".into());
    }
    recompute(&mut list);
    let catalog = CatalogStatus { providers: providers::catalog().len() as u32, models: OPENROUTER_MODELS, source: CatalogSource::Snapshot, fetched_ms: None, error: None };
    Stored { providers: list, rejected, catalog }
}

/// How each provider is reached and what the page says about it, from the keys now held.
fn recompute(list: &mut [ProviderState]) {
    let gateway_key = list.iter().any(|p| p.id == ProviderId::OpenRouter && p.keys.has_key());
    for p in list.iter_mut() {
        let direct = p.entry.as_ref().is_some_and(|e| e.is_direct());
        let has_key = p.keys.has_key();
        let agent_models = p.kind.has_agent_models();
        match &p.id {
            ProviderId::ClaudeCode | ProviderId::OpenAi | ProviderId::Custom(_) => continue,
            // Reached by the sign-in, not by keys: set once in the seed.
            _ if google_signin(p) || p.id.is_grok_cli() => continue,
            _ => {}
        }
        let (reach, note) = if has_key && (direct || p.kind == ProviderKind::Search || p.id == ProviderId::OpenRouter) {
            (Reach::Direct, None)
        } else if gateway_key && agent_models {
            let note = if direct { "Reached through OpenRouter until it has a key of its own." } else { "Reached through OpenRouter: this provider has no API of its own that we know of." };
            (Reach::Gateway, Some(note))
        } else if agent_models {
            let note = if direct { "Add a key to use it." } else { "Needs an OpenRouter key: this provider has no API of its own that we know of." };
            (Reach::Unavailable, Some(note))
        } else {
            (Reach::Unavailable, None)
        };
        p.reach = reach;
        p.note = note.map(str::to_string);
        p.models = match (&p.id, reach) {
            (ProviderId::OpenRouter, _) => Some(OPENROUTER_MODELS),
            (_, Reach::Direct | Reach::Gateway) if agent_models => Some(models_of(&p.id)),
            _ => None,
        };
    }
}

/// A stable, believable model count per provider.
fn models_of(id: &ProviderId) -> u32 {
    let sum = id.to_string().bytes().fold(7u32, |a, b| a.wrapping_mul(31).wrapping_add(u32::from(b)));
    3 + sum % 60
}

impl MockInner {
    fn load_providers(&self, db: &Db) -> Stored {
        db.settings.get(STATE_KEY).and_then(Stored::from_json).unwrap_or_else(seed)
    }

    /// The name of the provider of catalog slug `slug` while it holds a key in use (`brave-search` → its name), for
    /// what `web_search` would use (`mock/capabilities.rs`).
    pub(super) fn keyed_provider(&self, db: &Db, slug: &str) -> Option<String> {
        let id = ProviderId::from_slug(slug);
        self.load_providers(db).providers.into_iter().find(|p| p.id == id && p.keys.has_key()).map(|p| p.name)
    }

    fn save_providers(&self, db: &mut Db, mut stored: Stored, before: &[ProviderState]) {
        recompute(&mut stored.providers);
        for p in stored.providers.iter().filter(|p| before.iter().find(|b| b.id == p.id) != Some(p)) {
            self.emit(Event::ProviderChanged(p.clone()));
        }
        if let Some(v) = stored.to_json() {
            db.settings.insert(STATE_KEY.into(), v);
        }
    }

    pub(super) fn handle_providers(&self, db: &mut Db, request: Request) -> Result<Response, String> {
        let mut stored = self.load_providers(db);
        let before = stored.providers.clone();
        let find = |stored: &Stored, id: &ProviderId| stored.providers.iter().position(|p| &p.id == id).ok_or_else(|| not_found(format!("provider {id}")));
        let out = match request {
            Request::ListProviders { include_non_chat } => {
                let list = stored.providers.iter().filter(|p| include_non_chat || p.kind.has_agent_models() || p.kind == ProviderKind::Search).cloned().collect();
                // Seeded once, kept: a later list shows what the requests did.
                self.save_providers(db, stored, &before);
                return Ok(Response::Providers(list));
            }
            Request::SetKey { provider, slot: slot_id, label, key, activate } => {
                let i = find(&stored, &provider)?;
                let p = &mut stored.providers[i];
                if google_signin(p) {
                    let name = p.name.trim_end_matches(" (signed in)");
                    return Err(rpc_err(ErrorCode::BadRequest, format!("{name} {GOOGLE_NO_KEY}")));
                }
                if !p.id.uses_api_keys() {
                    return Err(rpc_err(ErrorCode::BadRequest, format!("{} signs in with its own app, not with an API key", p.name)));
                }
                let key = key.trim();
                if key.is_empty() {
                    return Err(rpc_err(ErrorCode::BadRequest, "the key is empty"));
                }
                if key.len() > MAX_KEY_LEN || key.chars().any(char::is_control) {
                    return Err(rpc_err(ErrorCode::BadRequest, "that does not look like an API key"));
                }
                let stored_any = p.keys.slots.iter().any(|s| s.source == KeySource::Stored);
                let id = match slot_id {
                    Some(s) if valid_key_id(&s) => s,
                    Some(s) => return Err(rpc_err(ErrorCode::BadRequest, format!("`{s}` is not a valid key name: use lowercase letters, digits and dashes"))),
                    None if !stored_any => DEFAULT_KEY.to_string(),
                    None => label.as_deref().and_then(key_id_from_label).ok_or_else(|| rpc_err(ErrorCode::BadRequest, "give the key a label to name it"))?,
                };
                if p.keys.slots.iter().any(|s| s.id == id && s.source != KeySource::Stored) {
                    return Err(rpc_err(ErrorCode::Conflict, format!("`{id}` is a key from your environment or shell: pick another name")));
                }
                let label = label.map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).unwrap_or_else(|| id.clone());
                let new = slot(&id, &label, KeySource::Stored, &mask_hint(key), now_ms());
                match p.keys.slots.iter_mut().find(|s| s.id == id) {
                    Some(old) => *old = new,
                    None => p.keys.slots.push(new),
                }
                if activate || !stored_any || p.keys.active.is_none() {
                    p.keys.active = Some(id.clone());
                }
                let lower = key.to_lowercase();
                let marker = rejected_key(&p.id, &id);
                if REJECTED_MARKERS.iter().any(|m| lower.contains(m)) {
                    stored.rejected.insert(marker);
                } else {
                    stored.rejected.remove(&marker);
                }
                Response::Ok
            }
            Request::RemoveKey { provider, slot: slot_id } => {
                let i = find(&stored, &provider)?;
                let p = &mut stored.providers[i];
                let Some(s) = p.keys.slots.iter().find(|s| s.id == slot_id) else {
                    return Err(not_found(format!("key `{slot_id}` of {}", p.name)));
                };
                match &s.source {
                    KeySource::Stored => {}
                    KeySource::Env { var } => return Err(rpc_err(ErrorCode::Conflict, format!("`{slot_id}` comes from the environment variable {var}; Malachite does not delete it"))),
                    KeySource::ShellRc { var, file } => {
                        return Err(rpc_err(ErrorCode::Conflict, format!("`{slot_id}` comes from {var} in {file}; remove the line there, Malachite does not edit your shell files")));
                    }
                }
                p.keys.slots.retain(|s| s.id != slot_id);
                if p.keys.active.as_deref() == Some(slot_id.as_str()) {
                    p.keys.active = p.keys.slots.first().map(|s| s.id.clone());
                }
                stored.rejected.remove(&rejected_key(&provider, &slot_id));
                Response::Ok
            }
            Request::UseKey { provider, slot: slot_id } => {
                let i = find(&stored, &provider)?;
                let p = &mut stored.providers[i];
                if !p.keys.slots.iter().any(|s| s.id == slot_id) {
                    return Err(not_found(format!("key `{slot_id}` of {}", p.name)));
                }
                p.keys.active = Some(slot_id);
                Response::Ok
            }
            // "Turn on the Vertex AI API" (gemini.md §17): on at once when signed in.
            Request::EnableProviderApi { provider } => {
                let i = find(&stored, &provider)?;
                let p = &stored.providers[i];
                if !google_signin(p) {
                    return Err(rpc_err(ErrorCode::BadRequest, format!("{provider} has no Google API to turn on")));
                }
                let (outcome, message) = match &p.keys.signed_in {
                    Some(_) => (keys::ApiEnableOutcome::Done, "The Vertex AI API is on in project demo-project. Gemini requests work now.".to_string()),
                    None => (keys::ApiEnableOutcome::NotSignedIn, "You are not signed in with Google. Run `agents-cli login -i`, then try again.".to_string()),
                };
                return Ok(Response::ApiEnabled(keys::ApiEnable { outcome, message, service: "aiplatform.googleapis.com".into(), project: "demo-project".into(), link: None }));
            }
            Request::TestKey { provider, slot: slot_id } => {
                let i = find(&stored, &provider)?;
                let rejected = stored.rejected.clone();
                let p = &mut stored.providers[i];
                // "Test sign-in" (gemini.md §4): one refresh and a free countTokens. Shown, not stored on a slot.
                if google_signin(p) {
                    let result = match &p.keys.signed_in {
                        Some(si) => check(true, "Signed in", si.account.as_deref(), now_ms()),
                        None => check(false, "Not signed in", p.note.as_deref(), now_ms()),
                    };
                    return Ok(Response::KeyChecked(result));
                }
                let Some(id) = slot_id.or_else(|| p.keys.active_slot().map(|s| s.id.clone())) else {
                    return Err(rpc_err(ErrorCode::BadRequest, format!("{} has no key to test: add one first", p.name)));
                };
                let (pid, name) = (p.id.clone(), p.name.clone());
                let Some(s) = p.keys.slots.iter_mut().find(|s| s.id == id) else {
                    return Err(not_found(format!("key `{id}` of {name}")));
                };
                let result = if rejected.contains(&rejected_key(&pid, &id)) {
                    check(false, "401: the provider rejected this key", None, now_ms())
                } else {
                    let detail = match pid.catalog_slug() {
                        Some("openrouter") => "$4.10 of credit left".to_string(),
                        Some("firecrawl") => "1,482 credits left".to_string(),
                        Some("brave-search") => "1 of 2,000 monthly searches used".to_string(),
                        _ => format!("{} models listed", models_of(&pid)),
                    };
                    check(true, "Key accepted", Some(&detail), now_ms())
                };
                s.last_check = Some(result.clone());
                if result.ok {
                    s.last_used_ms = Some(result.checked_ms);
                }
                self.save_providers(db, stored, &before);
                return Ok(Response::KeyChecked(result));
            }
            Request::SetProviderConfig { provider, base_url } => {
                let i = find(&stored, &provider)?;
                if let Some(url) = base_url {
                    let url = match url.map(|u| u.trim().trim_end_matches('/').to_string()).filter(|u| !u.is_empty()) {
                        Some(u) if !u.starts_with("https://") || u.len() > 2048 || u.chars().any(|c| c.is_whitespace() || c.is_control()) => {
                            return Err(rpc_err(ErrorCode::BadRequest, "the base URL must start with https:// and contain no spaces"));
                        }
                        other => other,
                    };
                    stored.providers[i].keys.base_url = url;
                }
                Response::Ok
            }
            Request::UseDetectedKey { provider, enabled } => {
                let i = find(&stored, &provider)?;
                let p = &mut stored.providers[i];
                if !p.keys.detected.iter().any(|d| !d.saved) {
                    return Err(rpc_err(ErrorCode::BadRequest, format!("no key for {} was found in your environment or shell files", p.name)));
                }
                for d in 0..p.keys.detected.len() {
                    if p.keys.detected[d].saved {
                        continue;
                    }
                    p.keys.detected[d].enabled = enabled;
                    let det = p.keys.detected[d].clone();
                    let listed = p.keys.slots.iter().position(|s| s.source == det.source);
                    match (enabled, listed) {
                        (true, None) => {
                            let file = match &det.source {
                                KeySource::ShellRc { file, .. } => file.clone(),
                                _ => "the environment".to_string(),
                            };
                            let s = shell_slot(&det.var, &file, &det.hint, now_ms());
                            p.keys.active.get_or_insert_with(|| s.id.clone());
                            p.keys.slots.push(s);
                        }
                        (false, Some(at)) => {
                            let gone = p.keys.slots.remove(at);
                            if p.keys.active.as_deref() == Some(gone.id.as_str()) {
                                p.keys.active = p.keys.slots.first().map(|s| s.id.clone());
                            }
                        }
                        _ => {}
                    }
                }
                Response::Ok
            }
            Request::ImportDetectedKeys { vars } => {
                let mut report = ImportReport::default();
                for p in stored.providers.iter_mut() {
                    for d in 0..p.keys.detected.len() {
                        let var = p.keys.detected[d].var.clone();
                        if p.keys.detected[d].saved || !(vars.is_empty() || vars.contains(&var)) {
                            continue;
                        }
                        let from = p.keys.slots.iter().position(|s| matches!(&s.source, KeySource::ShellRc { var: v, .. } | KeySource::Env { var: v } if *v == var));
                        let first = !p.keys.slots.iter().any(|s| s.source == KeySource::Stored);
                        let wanted = if first { DEFAULT_KEY.to_string() } else { key_id_from_label(&var).unwrap_or_else(|| "imported".into()) };
                        let mut id = wanted.clone();
                        let mut n = 2;
                        while p.keys.slots.iter().any(|s| s.id == id && s.source == KeySource::Stored) {
                            id = format!("{wanted}-{n}");
                            n += 1;
                        }
                        match from {
                            Some(from) => {
                                let old = p.keys.slots[from].id.clone();
                                p.keys.slots[from].id = id.clone();
                                p.keys.slots[from].source = KeySource::Stored;
                                if p.keys.active.as_deref() == Some(old.as_str()) {
                                    p.keys.active = Some(id.clone());
                                }
                            }
                            // Switched off: saving it still copies the key into the store.
                            None => {
                                let hint = p.keys.detected[d].hint.clone();
                                p.keys.slots.push(slot(&id, &var, KeySource::Stored, &hint, now_ms()));
                                p.keys.active.get_or_insert(id.clone());
                            }
                        }
                        p.keys.detected[d].saved = true;
                        report.imported.push((p.id.clone(), id));
                    }
                }
                for v in vars.iter().filter(|v| !stored.providers.iter().any(|p| p.keys.detected.iter().any(|d| &d.var == *v))) {
                    report.skipped.push((v.clone(), "no such key was found in your environment or shell files".into()));
                }
                Response::Imported(report)
            }
            Request::RefreshCatalog => {
                stored.catalog = CatalogStatus { source: CatalogSource::Live, fetched_ms: Some(now_ms()), error: None, ..stored.catalog.clone() };
                self.emit(Event::CatalogChanged(stored.catalog.clone()));
                Response::Catalog(stored.catalog.clone())
            }
            Request::FireAgent { agent, reason } => {
                let a = db.agents.iter().find(|a| a.id == agent).ok_or_else(|| not_found("agent"))?;
                if let Some(f) = &a.meta.fired {
                    return Err(rpc_err(ErrorCode::Conflict, format!("{} was already let go: {}", a.spec.name, f.reason)));
                }
                let reason = reason.map(|r| r.trim().to_string()).filter(|r| !r.is_empty()).unwrap_or_else(|| "Let go.".into());
                // A running turn ends as cancelled, queued turns are dropped, the agent's processes are released.
                self.cancel_reply(db, agent, "agent was let go");
                Self::stop_worker(db, agent);
                self.sz_release(db, &ProcOwner::Agent(agent));
                let a = db.agents.iter_mut().find(|a| a.id == agent).ok_or_else(|| not_found("agent"))?;
                a.state = AgentState::Stopped;
                a.meta.fired = Some(Fired { reason: reason.clone(), by: Some("you".into()), ms: now_ms() });
                let a = a.clone();
                self.emit(Event::AgentUpserted(a.clone()));
                self.insert_message(db, system_notice(a.category, a.room, format!("{} was let go: {reason}", a.spec.name)));
                Response::Ok
            }
            Request::RehireAgent { agent } => {
                let a = db.agents.iter_mut().find(|a| a.id == agent).ok_or_else(|| not_found("agent"))?;
                if a.meta.fired.take().is_none() {
                    return Err(rpc_err(ErrorCode::Conflict, format!("{} was not let go", a.spec.name)));
                }
                a.state = AgentState::Idle;
                let a = a.clone();
                self.emit(Event::AgentUpserted(a.clone()));
                self.insert_message(db, system_notice(a.category, a.room, format!("{} was hired back.", a.spec.name)));
                Response::Ok
            }
            Request::SummarizeAgent { agent } => {
                let seen = db.messages.get(&db.agents.iter().find(|a| a.id == agent).ok_or_else(|| not_found("agent"))?.room).map_or(0, |m| m.len());
                let a = db.agents.iter_mut().find(|a| a.id == agent).ok_or_else(|| not_found("agent"))?;
                if a.meta.fired.is_some() {
                    return Err(rpc_err(ErrorCode::Conflict, format!("{} was let go: hire it back first", a.spec.name)));
                }
                if seen < 2 {
                    return Err(rpc_err(ErrorCode::Conflict, "there is nothing to summarize yet"));
                }
                a.meta.stats.compactions += 1;
                a.meta.stats.saved_tokens += 180 * seen as u64;
                let a = a.clone();
                self.emit(Event::AgentUpserted(a.clone()));
                let text = format!("Earlier conversation ({seen} messages) summarized for {}. The messages are kept; only the model's view is shorter.", a.spec.name);
                self.insert_message(db, system_notice(a.category, a.room, text));
                Response::Ok
            }
            other => return Err(rpc_err(ErrorCode::Internal, format!("not a provider request: {other:?}"))),
        };
        self.save_providers(db, stored, &before);
        Ok(out)
    }
}

// ───────────────────────────────── models ─────────────────────────────────

struct M {
    id: &'static str,
    name: &'static str,
    ctx: u32,
    /// (mandatory, efforts, can switch off). Empty efforts with `Some` is a plain switch.
    reasoning: Option<(bool, &'static [&'static str], bool)>,
    tools: bool,
    vision: bool,
    price: Option<(f64, f64)>,
    intelligence: Option<f32>,
    fast: Option<FastKind>,
    /// What it reads and makes besides text, as OpenRouter's catalog lists it (`text`, `image`, `file`, `audio`).
    input: &'static [&'static str],
    output: &'static [&'static str],
}

const ALL: &[&str] = &["low", "medium", "high", "xhigh", "max"];
const THREE: &[&str] = &["low", "medium", "high"];
const NO_LEVELS: &[&str] = &[];

const TEXT: &[&str] = &["text"];
const TEXT_IMAGE: &[&str] = &["text", "image"];
const TEXT_IMAGE_FILE: &[&str] = &["text", "image", "file"];
const EVERYTHING_IN: &[&str] = &["text", "image", "file", "audio"];

/// Facts the catalog's parameters and Malachite's table add (docs/specs/capabilities.md §3): structured output
/// where the catalog lists `structured_outputs`, and Perplexity's Sonar searching the web on every answer.
fn stated_facts(id: &str) -> NativeFacts {
    let mut facts = NativeFacts::new();
    const STRUCTURED: [&str; 5] = ["openai/", "google/gemini", "anthropic/", "x-ai/", "mistralai/"];
    if STRUCTURED.iter().any(|p| id.starts_with(p)) && !id.contains("-image") {
        facts.set(Capability::StructuredOutput, NativeFact::yes(FactSource::Catalog));
    }
    if id.starts_with("perplexity/sonar") {
        facts.set(Capability::WebSearch, NativeFact::yes(FactSource::Override).with_via("always on"));
    }
    facts
}

fn open_weight(id: &str) -> bool {
    const OPEN: [&str; 9] = ["meta-llama/", "qwen/", "deepseek", "z-ai/", "glm-", "moonshotai/", "mistralai/", "nvidia/", "gpt-oss"];
    id.contains("gpt-oss") || id.contains("gemma") || OPEN.iter().any(|o| id.starts_with(o))
}

fn model(provider: &ProviderId, m: &M) -> ModelInfo {
    let reasoning = match m.reasoning {
        None => ReasoningCaps::none(),
        Some((mandatory, efforts, can_off)) => {
            let mut levels: Vec<String> = efforts.iter().map(|e| e.to_string()).collect();
            if can_off {
                levels.push("none".into());
            }
            let default = efforts.iter().find(|e| **e == "medium").or(efforts.first()).copied();
            ReasoningCaps::from_levels(true, mandatory, Some(true), &levels, default, false)
        }
    };
    let vendor = m.id.split('/').next().filter(|_| m.id.contains('/')).map(str::to_string);
    ModelInfo {
        provider: provider.clone(),
        id: m.id.into(),
        display_name: m.name.into(),
        context_window: m.ctx,
        supports_reasoning: reasoning.supported,
        caps: ModelCaps {
            reasoning,
            tools: Some(m.tools),
            vision: m.vision,
            max_output: Some(if m.ctx >= 500_000 { 64_000 } else { 16_384 }),
            price: m.price.map(|(input, output)| ModelPrice { input: Some(input), output: Some(output), cache_read: Some(input / 10.0) }),
            vendor,
            intelligence: m.intelligence,
            fast: m.fast.map(|kind| FastCaps {
                kind,
                note: Some(match kind {
                    FastKind::ServiceTier => "about 2x faster, higher price".to_string(),
                    _ => "routes to the fastest provider".to_string(),
                }),
            }),
            open_weight: open_weight(m.id),
            input_modalities: m.input.iter().map(|s| s.to_string()).collect(),
            output_modalities: m.output.iter().map(|s| s.to_string()).collect(),
            native: stated_facts(m.id),
        },
    }
}

#[rustfmt::skip]
fn openrouter_models() -> Vec<M> {
    let t = Some(FastKind::Throughput);
    vec![
        M { id: "anthropic/claude-opus-5.5", name: "Claude Opus 5.5", ctx: 1_000_000, reasoning: Some((false, ALL, true)), tools: true, vision: true, price: Some((15.0, 75.0)), intelligence: Some(61.0), fast: t, input: TEXT_IMAGE_FILE, output: TEXT },
        M { id: "anthropic/claude-sonnet-5", name: "Claude Sonnet 5", ctx: 1_000_000, reasoning: Some((false, ALL, true)), tools: true, vision: true, price: Some((3.0, 15.0)), intelligence: Some(55.0), fast: t, input: TEXT_IMAGE_FILE, output: TEXT },
        M { id: "anthropic/claude-haiku-5", name: "Claude Haiku 5", ctx: 200_000, reasoning: Some((false, THREE, true)), tools: true, vision: true, price: Some((0.8, 4.0)), intelligence: Some(38.0), fast: None, input: TEXT_IMAGE_FILE, output: TEXT },
        M { id: "openai/gpt-6.3-astra", name: "GPT-6.3 Astra", ctx: 400_000, reasoning: Some((false, ALL, true)), tools: true, vision: true, price: Some((5.0, 30.0)), intelligence: Some(63.0), fast: Some(FastKind::ServiceTier), input: TEXT_IMAGE_FILE, output: TEXT },
        M { id: "openai/gpt-6.1-terra", name: "GPT-6.1 Terra", ctx: 400_000, reasoning: Some((false, THREE, true)), tools: true, vision: true, price: Some((1.5, 10.0)), intelligence: Some(47.0), fast: Some(FastKind::ServiceTier), input: TEXT_IMAGE_FILE, output: TEXT },
        M { id: "openai/o4-pro", name: "o4 Pro", ctx: 200_000, reasoning: Some((true, THREE, false)), tools: true, vision: true, price: Some((20.0, 80.0)), intelligence: Some(52.0), fast: None, input: TEXT_IMAGE_FILE, output: TEXT },
        M { id: "openai/gpt-oss-120b", name: "gpt-oss 120B", ctx: 131_072, reasoning: Some((false, THREE, false)), tools: true, vision: false, price: Some((0.1, 0.5)), intelligence: Some(33.0), fast: t, input: TEXT, output: TEXT },
        M { id: "openai/gpt-oss-20b:free", name: "gpt-oss 20B (free)", ctx: 131_072, reasoning: Some((false, THREE, false)), tools: true, vision: false, price: Some((0.0, 0.0)), intelligence: Some(24.0), fast: None, input: TEXT, output: TEXT },
        M { id: "google/gemini-3-pro", name: "Gemini 3 Pro", ctx: 1_048_576, reasoning: Some((false, THREE, true)), tools: true, vision: true, price: Some((2.0, 12.0)), intelligence: Some(57.0), fast: t, input: EVERYTHING_IN, output: TEXT },
        M { id: "google/gemini-3-flash", name: "Gemini 3 Flash", ctx: 1_048_576, reasoning: Some((false, THREE, true)), tools: true, vision: true, price: Some((0.3, 2.5)), intelligence: Some(41.0), fast: t, input: EVERYTHING_IN, output: TEXT },
        M { id: "google/gemma-3-27b-it", name: "Gemma 3 27B", ctx: 131_072, reasoning: None, tools: false, vision: true, price: Some((0.1, 0.2)), intelligence: Some(14.0), fast: None, input: TEXT_IMAGE, output: TEXT },
        M { id: "google/gemini-3-pro-image", name: "Gemini 3 Pro Image", ctx: 65_536, reasoning: None, tools: false, vision: true, price: Some((2.0, 120.0)), intelligence: None, fast: None, input: TEXT_IMAGE, output: TEXT_IMAGE },
        M { id: "x-ai/grok-4.1-fast", name: "Grok 4.1 Fast", ctx: 2_000_000, reasoning: Some((false, NO_LEVELS, true)), tools: true, vision: true, price: Some((0.2, 0.5)), intelligence: Some(39.0), fast: t, input: TEXT_IMAGE, output: TEXT },
        M { id: "x-ai/grok-4.5", name: "Grok 4.5", ctx: 256_000, reasoning: Some((true, THREE, false)), tools: true, vision: true, price: Some((3.0, 15.0)), intelligence: Some(53.0), fast: None, input: TEXT_IMAGE, output: TEXT },
        M { id: "deepseek/deepseek-v4", name: "DeepSeek V4", ctx: 163_840, reasoning: Some((false, NO_LEVELS, true)), tools: true, vision: false, price: Some((0.3, 0.9)), intelligence: Some(42.0), fast: t, input: TEXT, output: TEXT },
        M { id: "deepseek/deepseek-v4-flash", name: "DeepSeek V4 Flash", ctx: 163_840, reasoning: Some((false, NO_LEVELS, true)), tools: true, vision: false, price: Some((0.1, 0.3)), intelligence: Some(30.0), fast: t, input: TEXT, output: TEXT },
        M { id: "deepseek/deepseek-r2", name: "DeepSeek R2", ctx: 163_840, reasoning: Some((true, NO_LEVELS, false)), tools: true, vision: false, price: Some((0.5, 2.2)), intelligence: Some(46.0), fast: None, input: TEXT, output: TEXT },
        M { id: "z-ai/glm-5.2", name: "GLM 5.2", ctx: 202_752, reasoning: Some((false, NO_LEVELS, true)), tools: true, vision: false, price: Some((0.6, 2.2)), intelligence: Some(45.0), fast: t, input: TEXT, output: TEXT },
        M { id: "moonshotai/kimi-k3", name: "Kimi K3", ctx: 262_144, reasoning: Some((false, NO_LEVELS, true)), tools: true, vision: true, price: Some((0.6, 2.5)), intelligence: Some(48.0), fast: t, input: TEXT_IMAGE, output: TEXT },
        M { id: "qwen/qwen3.5-coder-480b", name: "Qwen3.5 Coder 480B", ctx: 262_144, reasoning: None, tools: true, vision: false, price: Some((0.3, 1.2)), intelligence: Some(36.0), fast: t, input: TEXT, output: TEXT },
        M { id: "qwen/qwen3.5-9b", name: "Qwen3.5 9B", ctx: 131_072, reasoning: Some((false, NO_LEVELS, true)), tools: true, vision: false, price: Some((0.05, 0.15)), intelligence: Some(17.0), fast: None, input: TEXT, output: TEXT },
        M { id: "qwen/qwen3.5-72b:free", name: "Qwen3.5 72B (free)", ctx: 65_536, reasoning: Some((false, NO_LEVELS, true)), tools: true, vision: false, price: Some((0.0, 0.0)), intelligence: Some(26.0), fast: None, input: TEXT, output: TEXT },
        M { id: "meta-llama/llama-4.5-maverick", name: "Llama 4.5 Maverick", ctx: 1_048_576, reasoning: None, tools: true, vision: true, price: Some((0.2, 0.6)), intelligence: Some(32.0), fast: t, input: TEXT_IMAGE, output: TEXT },
        M { id: "meta-llama/llama-3.2-1b-instruct", name: "Llama 3.2 1B", ctx: 60_000, reasoning: None, tools: false, vision: false, price: Some((0.01, 0.01)), intelligence: Some(5.0), fast: None, input: TEXT, output: TEXT },
        M { id: "mistralai/mistral-medium-4", name: "Mistral Medium 4", ctx: 131_072, reasoning: Some((false, THREE, true)), tools: true, vision: true, price: Some((0.4, 2.0)), intelligence: Some(34.0), fast: t, input: TEXT_IMAGE, output: TEXT },
        M { id: "mistralai/devstral-2", name: "Devstral 2", ctx: 262_144, reasoning: None, tools: true, vision: false, price: Some((0.4, 2.0)), intelligence: Some(31.0), fast: None, input: TEXT, output: TEXT },
        M { id: "minimax/minimax-m3", name: "MiniMax M3", ctx: 204_800, reasoning: Some((true, NO_LEVELS, false)), tools: true, vision: false, price: Some((0.3, 1.2)), intelligence: Some(43.0), fast: t, input: TEXT, output: TEXT },
        M { id: "nvidia/nemotron-ultra-253b", name: "Nemotron Ultra 253B", ctx: 131_072, reasoning: Some((false, NO_LEVELS, true)), tools: true, vision: false, price: Some((0.6, 1.8)), intelligence: Some(35.0), fast: None, input: TEXT, output: TEXT },
        M { id: "cohere/command-a-plus", name: "Command A+", ctx: 256_000, reasoning: None, tools: true, vision: false, price: Some((2.5, 10.0)), intelligence: Some(28.0), fast: None, input: TEXT, output: TEXT },
        M { id: "perplexity/sonar-reasoning-pro", name: "Sonar Reasoning Pro", ctx: 128_000, reasoning: Some((true, NO_LEVELS, false)), tools: false, vision: false, price: Some((2.0, 8.0)), intelligence: None, fast: None, input: TEXT, output: TEXT },
        M { id: "amazon/nova-premier-2", name: "Nova Premier 2", ctx: 1_000_000, reasoning: Some((false, THREE, true)), tools: true, vision: true, price: Some((2.5, 12.5)), intelligence: Some(37.0), fast: None, input: TEXT_IMAGE_FILE, output: TEXT },
    ]
}

#[rustfmt::skip]
fn direct_models(slug: &str) -> Vec<M> {
    match slug {
        "deepseek" => vec![
            M { id: "deepseek-chat", name: "DeepSeek V4", ctx: 163_840, reasoning: Some((false, NO_LEVELS, true)), tools: true, vision: false, price: Some((0.3, 0.9)), intelligence: Some(42.0), fast: None, input: TEXT, output: TEXT },
            M { id: "deepseek-reasoner", name: "DeepSeek R2", ctx: 163_840, reasoning: Some((true, NO_LEVELS, false)), tools: true, vision: false, price: Some((0.5, 2.2)), intelligence: Some(46.0), fast: None, input: TEXT, output: TEXT },
        ],
        "z-ai" => vec![
            M { id: "glm-5.2", name: "GLM 5.2", ctx: 202_752, reasoning: Some((false, NO_LEVELS, true)), tools: true, vision: false, price: Some((0.6, 2.2)), intelligence: Some(45.0), fast: None, input: TEXT, output: TEXT },
            M { id: "glm-5.2-air", name: "GLM 5.2 Air", ctx: 131_072, reasoning: Some((false, NO_LEVELS, true)), tools: true, vision: false, price: Some((0.2, 1.1)), intelligence: Some(31.0), fast: None, input: TEXT, output: TEXT },
        ],
        "google-cloud" => vec![
            M { id: "gemini-3.5-flash", name: "Gemini 3.5 Flash", ctx: 1_048_576, reasoning: Some((false, THREE, true)), tools: true, vision: true, price: Some((0.3, 2.5)), intelligence: Some(44.0), fast: None, input: EVERYTHING_IN, output: TEXT },
            M { id: "gemini-3.1-pro", name: "Gemini 3.1 Pro", ctx: 1_048_576, reasoning: Some((false, THREE, false)), tools: true, vision: true, price: Some((2.0, 12.0)), intelligence: Some(57.0), fast: None, input: EVERYTHING_IN, output: TEXT },
            M { id: "gemini-3.1-flash-image", name: "Gemini 3.1 Flash Image", ctx: 65_536, reasoning: None, tools: false, vision: true, price: Some((0.3, 30.0)), intelligence: None, fast: None, input: TEXT_IMAGE, output: TEXT_IMAGE },
        ],
        _ => Vec::new(),
    }
}

/// `ListModels { provider: Some(p) }` for the providers this module knows: OpenRouter's models and three direct
/// providers' (DeepSeek, Z.AI, the Google sign-in). Anything else, and `None` (all), is empty: the caller adds the seed's own models.
pub(super) fn models(provider: Option<&ProviderId>) -> Vec<ModelInfo> {
    let mut out = Vec::new();
    let Some(want) = provider else { return out };
    if *want == ProviderId::OpenRouter {
        out.extend(openrouter_models().iter().map(|m| model(&ProviderId::OpenRouter, m)));
    }
    for slug in ["deepseek", "z-ai", "google-cloud"] {
        let id = ProviderId::Hosted(slug.into());
        if *want == id {
            out.extend(direct_models(slug).iter().map(|m| model(&id, m)));
        }
    }
    out
}
