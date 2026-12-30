//! Provider and key requests (docs/specs/providers.md §3–§6). **Owner: package N1 (`key-rpcs`).**
//!
//! `ListProviders`, `SetKey`, `RemoveKey`, `UseKey`, `TestKey`, `SetProviderConfig`, `ImportDetectedKeys`,
//! `UseDetectedKey`: built on
//! `mlc_auth` (key slots, shell-file detection) and the catalog in `mlc_protocol::providers`. After every change the
//! affected provider's state is pushed as `Event::ProviderChanged` and the backends are rebuilt
//! (`crate::backends::reload_backends`).
//!
//! A key value exists in this module in exactly three places: the `SetKey` request on its way into
//! `AuthManager::set_key`, the credential read for one `TestKey` call, and the comparison of a detected key against
//! the stored ones during an import. It is never put in a response, an event, a log line or an error message
//! (every error text that could carry it goes through [`redact`]).
//!
//! Settings written here (the table is the daemon's own, not the key store):
//! * `providers.<name>.base_url`: another API root for the provider (the backend registry reads it too);
//! * `providers.<name>.check.<slot>`: the last [`KeyCheck`] of a slot;
//! * `providers.<name>.use_shell_key`: the person's switch for a key found in the environment or a shell file
//!   (`UseDetectedKey`). A key found there is listed but is not used, and is not a sign-in, until it is switched on;
//!   only OpenRouter, Brave Search and Firecrawl start on (`mlc_protocol::keys::AUTO_SHELL_KEYS`).
//!
//! `<name>` is the catalog slug (`openrouter`, `xai`, `groq`).

use crate::core::{Core, RpcResult, blocking};
use mlc_auth::{AuthError, ProviderAuthConfig};
use mlc_claude_code::ClaudeCodeBackend;
use mlc_llm::Backend;
use mlc_protocol::keys::{key_id_from_label, valid_key_id};
use mlc_protocol::providers::{AuthStyle, catalog, entry_of, find};
use mlc_protocol::*;
use mlc_providers::CustomProviderConfig;
use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// How long a key test may take.
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a model count may take in a list (a slow provider shows the catalog's count rather than a slow page).
const COUNT_TIMEOUT: Duration = Duration::from_secs(2);
/// Largest answer a key test reads.
const CHECK_BODY_CAP: usize = 64 * 1024;
const MAX_KEY_BYTES: usize = 4096;
const MAX_LABEL_CHARS: usize = 40;
const MAX_URL_BYTES: usize = 2048;
const OPENROUTER_BASE: &str = "https://openrouter.ai/api/v1";

pub(crate) async fn handle(core: &Arc<Core>, req: Request) -> RpcResult<Response> {
    match req {
        Request::ListProviders { include_non_chat } => list(core, include_non_chat).await,
        Request::SetKey { provider, slot, label, key, activate } => set_key(core, provider, slot, label, key, activate).await,
        Request::RemoveKey { provider, slot } => remove_key(core, provider, slot).await,
        Request::UseKey { provider, slot } => use_key(core, provider, slot).await,
        Request::TestKey { provider, slot } => test_key(core, provider, slot).await,
        Request::SetProviderConfig { provider, base_url } => set_config(core, provider, base_url).await,
        Request::ImportDetectedKeys { vars } => import(core, vars).await,
        Request::UseDetectedKey { provider, enabled } => use_detected_key(core, provider, enabled).await,
        _ => Err(RpcError::internal("not a provider request")),
    }
}

// ───────────────────────────── settings ─────────────────────────────

/// How a provider is named inside setting keys: its catalog slug (`groq`, `openrouter`, `xai`), the same name the
/// backend registry reads `providers.<slug>.base_url` under; `custom:<name>` for custom endpoints.
fn setting_name(p: &ProviderId) -> String { p.catalog_slug().map_or_else(|| p.to_string(), str::to_string) }

fn base_url_setting(p: &ProviderId) -> String { crate::backends::base_url_setting(&setting_name(p)) }

fn check_setting(p: &ProviderId, slot: &str) -> String { format!("providers.{}.check.{slot}", setting_name(p)) }

/// Everything a list needs from the settings table, read once.
#[derive(Default)]
struct Settings {
    base_urls: HashMap<String, String>,
    /// provider name (see [`setting_name`]) -> slot -> last check
    checks: HashMap<String, HashMap<String, KeyCheck>>,
}

impl Settings {
    fn load(core: &Core) -> Self {
        let mut s = Settings::default();
        let rows = core.store.list_settings("providers.").unwrap_or_default();
        for (key, value) in rows {
            let Some(rest) = key.strip_prefix("providers.") else { continue };
            if let Some(provider) = rest.strip_suffix(".base_url") {
                if let Some(url) = value.as_str() {
                    s.base_urls.insert(provider.to_string(), url.to_string());
                }
            } else if let Some((provider, slot)) = rest.rsplit_once(".check.")
                && let Ok(check) = serde_json::from_value::<KeyCheck>(value)
            {
                s.checks.entry(provider.to_string()).or_default().insert(slot.to_string(), check);
            }
        }
        s
    }
}

// ───────────────────────────── what is listed ─────────────────────────────

/// One provider as the catalog and the built-ins describe it, before keys and reach are looked at.
struct Spec {
    id: ProviderId,
    name: String,
    kind: ProviderKind,
    entry: Option<&'static ProviderEntry>,
}

fn spec_of_entry(e: &'static ProviderEntry) -> Spec { Spec { id: ProviderId::from_slug(&e.slug), name: e.name.clone(), kind: e.kind, entry: Some(e) } }

fn plain_spec(id: ProviderId, name: String) -> Spec { Spec { id, name, kind: ProviderKind::Chat, entry: None } }

/// The spec of a provider id, `None` when the daemon does not know it.
fn spec_of(id: &ProviderId, custom: &[CustomProviderConfig]) -> Option<Spec> {
    match id {
        ProviderId::OpenAi | ProviderId::ClaudeCode => Some(plain_spec(id.clone(), id.display_name())),
        ProviderId::Custom(n) => (is_mock(id) || custom.iter().any(|c| &c.name == n)).then(|| plain_spec(id.clone(), n.clone())),
        other => entry_of(other).map(spec_of_entry),
    }
}

fn is_mock(id: &ProviderId) -> bool { *id == crate::backends::mock_provider() }

/// Everything listed, in no particular order.
fn all_specs(core: &Core, custom: &[CustomProviderConfig], include_non_chat: bool) -> Vec<Spec> {
    let mut seen: HashSet<ProviderId> = HashSet::new();
    let mut out: Vec<Spec> = Vec::new();
    let mut push = |s: Spec| {
        if seen.insert(s.id.clone()) {
            out.push(s);
        }
    };
    if let Some(e) = find("openrouter") {
        push(spec_of_entry(e));
    }
    for e in catalog() {
        if matches!(e.kind, ProviderKind::Chat | ProviderKind::Gateway | ProviderKind::Search) || include_non_chat {
            push(spec_of_entry(e));
        }
    }
    for id in [ProviderId::OpenAi, ProviderId::ClaudeCode] {
        push(plain_spec(id.clone(), id.display_name()));
    }
    for c in custom {
        push(plain_spec(ProviderId::Custom(c.name.clone()), c.name.clone()));
    }
    if core.backends.read().contains_key(&crate::backends::mock_provider()) {
        push(plain_spec(crate::backends::mock_provider(), "mock".into()));
    }
    out
}

/// What the state of every provider depends on, gathered once per request.
struct Ctx {
    settings: Settings,
    custom: Vec<CustomProviderConfig>,
    /// An OpenRouter key is usable (stored, or detected and switched on): providers without a key of their own are reached through it.
    openrouter_key: bool,
}

impl Ctx {
    fn load(core: &Core) -> Self {
        let or = core.auth.key_slots(&ProviderId::OpenRouter);
        Ctx { settings: Settings::load(core), custom: crate::backends::load_custom(&core.store), openrouter_key: or.has_key() || or.detected.iter().any(|d| d.enabled) }
    }
}

/// The state of one provider without asking the network anything. `models` is the OpenRouter catalog's count; the
/// caller refines it with the live list for providers that are called directly ([`fill_models`]).
fn build_state(core: &Core, ctx: &Ctx, spec: &Spec) -> ProviderState {
    let id = &spec.id;
    let has_keys = id.uses_api_keys() && !is_mock(id);
    let mut keys = if has_keys { core.auth.key_slots(id) } else { ProviderKeys::default() };
    if let Some(checks) = ctx.settings.checks.get(&setting_name(id)) {
        for s in &mut keys.slots {
            if let Some(c) = checks.get(&s.id) {
                s.last_check = Some(c.clone());
            }
        }
    }
    keys.base_url = ctx.settings.base_urls.get(&setting_name(id)).cloned();
    if let ProviderId::Custom(n) = id
        && let Some(c) = ctx.custom.iter().find(|c| &c.name == n)
    {
        keys.base_url = Some(c.base_url.clone());
    }

    // A key that merely sits in the environment or a shell file counts only when it is switched on.
    let usable_key = keys.has_key() || keys.detected.iter().any(|d| d.enabled);
    let has_direct = spec.entry.is_some_and(|e| e.is_direct()) || *id == ProviderId::Xai;
    // A search provider with another API root (self-hosted Firecrawl) works without a key.
    let self_hosted = spec.kind == ProviderKind::Search && ctx.settings.base_urls.contains_key(&setting_name(id));
    let reach = match id {
        ProviderId::OpenAi => Reach::Subscription,
        ProviderId::ClaudeCode => Reach::Cli,
        ProviderId::Custom(_) => Reach::Custom,
        // The Google sign-in (gemini.md §2, G2): a sign-in, never a key.
        id if crate::google::is_google_cloud(id) => Reach::Subscription,
        // ADK agents run as a local process, like the `claude` CLI (gemini.md §11).
        id if crate::adk::is_adk(id) || id.is_grok_cli() => Reach::Cli,
        _ if has_direct && (usable_key || self_hosted) => Reach::Direct,
        _ if spec.kind.has_agent_models() && ctx.openrouter_key => Reach::Gateway,
        _ => Reach::Unavailable,
    };
    let mut note = note_for(core, spec, reach, &keys, has_direct);
    if !keys.detected.is_empty() && !keys.detected.iter().any(|d| d.enabled) {
        note.push_str(" A key was found in your environment or shell files; it is not used until you switch it on.");
    }
    ProviderState { id: id.clone(), name: spec.name.clone(), kind: spec.kind, entry: spec.entry.cloned(), keys, reach, models: catalog_count(spec), note: Some(note) }
}

fn note_for(core: &Core, spec: &Spec, reach: Reach, keys: &ProviderKeys, has_direct: bool) -> String {
    let name = &spec.name;
    match (&spec.id, reach) {
        (ProviderId::OpenAi, _) => match core.auth.status_of(&ProviderId::OpenAi).state {
            AuthState::SignedIn { .. } => "Signed in with ChatGPT. An OpenAI API key is a separate provider (hosted:openai).".into(),
            _ => "ChatGPT sign-in: sign in from Settings. An OpenAI API key is a separate provider (hosted:openai).".into(),
        },
        (ProviderId::ClaudeCode, _) => "Runs through the official `claude` CLI and your own `claude` login. An Anthropic API key is a separate provider (hosted:anthropic).".into(),
        (ProviderId::Custom(_), _) => "A custom OpenAI-compatible endpoint.".into(),
        (id, _) if crate::google::is_google_cloud(id) => crate::google::note(&core.auth),
        (id, _) if crate::adk::is_adk(id) => crate::adk::note(core),
        (id, _) if id.is_grok_cli() => crate::grok::note(),
        _ if matches!(spec.kind, ProviderKind::Media | ProviderKind::Embedding | ProviderKind::Other) => {
            "Keys can be kept here; agents do not run on this provider's models.".into()
        }
        (_, Reach::Direct) if spec.kind == ProviderKind::Search => "Used by agents for web search and page reading.".into(),
        (_, Reach::Direct) => format!("Requests go to {name} itself with the active key."),
        (_, Reach::Gateway) if has_direct => format!("Reached through OpenRouter. Add a key for {name} to call it directly."),
        (_, Reach::Gateway) => "Reached through OpenRouter: no public API of its own that Malachite knows.".into(),
        // The gateway itself: "add an OpenRouter key, or an OpenRouter key" says nothing.
        (ProviderId::OpenRouter, _) => "Add an OpenRouter key to use it: one key reaches every provider and model it lists.".into(),
        _ if spec.kind == ProviderKind::Search => format!("Add a key for {name} to let agents use it."),
        _ if keys.has_key() && !has_direct => format!("A key is kept, but Malachite knows no public API of {name}: add an OpenRouter key to reach it."),
        _ if has_direct => format!("Add a key for {name}, or an OpenRouter key, to use it."),
        _ => "No public API of its own that Malachite knows: add an OpenRouter key to reach it.".into(),
    }
}

/// How many models of this provider the OpenRouter catalog snapshot has (the vendor prefixes its own models are
/// published under). The whole catalog for OpenRouter itself. `None` for providers it lists nothing for.
fn catalog_count(spec: &Spec) -> Option<u32> {
    let cat = mlc_providers::catalog::current();
    let n = match (&spec.id, spec.entry) {
        (ProviderId::OpenRouter, _) => cat.models.len(),
        (ProviderId::ClaudeCode, _) => ClaudeCodeBackend::model_list().len(),
        (id, _) if id.is_grok_cli() => mlc_grok::known_models().len(),
        (_, Some(e)) if spec.kind.has_agent_models() => cat.models.iter().filter(|m| m.vendor == e.slug || e.vendor_ids.contains(&m.vendor)).count(),
        _ => 0,
    };
    (n > 0).then(|| u32::try_from(n).unwrap_or(u32::MAX))
}

/// Replace the catalog count with the provider's own list for the providers whose backend is called directly. Each
/// call is bounded; a provider that is slow or has no list keeps the catalog count.
async fn fill_models(core: &Core, states: &mut [ProviderState]) {
    let mut jobs: Vec<(usize, Backend)> = Vec::new();
    {
        let backends = core.backends.read();
        for (i, s) in states.iter().enumerate() {
            let live = matches!(s.reach, Reach::Direct | Reach::Custom | Reach::Subscription);
            if live && let Some(b) = backends.get(&s.id) {
                jobs.push((i, b.clone()));
            }
        }
    }
    let counts = futures::future::join_all(jobs.into_iter().map(|(i, b)| async move {
        let r = match &b {
            Backend::Chat(c) => tokio::time::timeout(COUNT_TIMEOUT, c.models()).await,
            Backend::Agent(a) => tokio::time::timeout(COUNT_TIMEOUT, a.models()).await,
        };
        match r {
            Ok(Ok(m)) if !m.is_empty() => Some((i, u32::try_from(m.len()).unwrap_or(u32::MAX))),
            _ => None,
        }
    }))
    .await;
    for (i, n) in counts.into_iter().flatten() {
        if let Some(s) = states.get_mut(i) {
            s.models = Some(n);
        }
    }
}

/// Is this provider something the person has set up: a key, a sign-in, the CLI or a custom endpoint?
fn is_configured(core: &Core, s: &ProviderState) -> bool {
    match s.reach {
        Reach::Cli | Reach::Custom => true,
        Reach::Subscription => matches!(core.auth.status_of(&s.id).state, AuthState::SignedIn { .. }),
        _ => s.keys.has_key() || s.keys.detected.iter().any(|d| d.enabled),
    }
}

async fn list(core: &Arc<Core>, include_non_chat: bool) -> RpcResult<Response> {
    // A Google sign-in made since the last look registers its backend now (gemini.md §5).
    crate::google::recheck(core);
    let c = core.clone();
    let mut states = blocking(move || {
        let ctx = Ctx::load(&c);
        Ok(all_specs(&c, &ctx.custom, include_non_chat).iter().map(|s| build_state(&c, &ctx, s)).collect::<Vec<_>>())
    })
    .await?;
    fill_models(core, &mut states).await;
    // OpenRouter first, then what the person has set up, then the rest; by name inside each group.
    let mut keyed: Vec<(u8, String, ProviderState)> = states
        .into_iter()
        .map(|s| {
            let group = if s.id == ProviderId::OpenRouter {
                0
            } else if is_configured(core, &s) {
                1
            } else {
                2
            };
            (group, s.name.to_lowercase(), s)
        })
        .collect();
    keyed.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    Ok(Response::Providers(keyed.into_iter().map(|(_, _, s)| s).collect()))
}

/// The state of one provider, with its live model count, for an event.
async fn state_of(core: &Arc<Core>, id: &ProviderId) -> RpcResult<ProviderState> {
    let c = core.clone();
    let id = id.clone();
    let mut states = blocking(move || {
        let ctx = Ctx::load(&c);
        let spec = spec_of(&id, &ctx.custom).ok_or_else(|| RpcError::not_found(format!("provider {id}")))?;
        Ok(vec![build_state(&c, &ctx, &spec)])
    })
    .await?;
    fill_models(core, &mut states).await;
    states.pop().ok_or_else(|| RpcError::internal("no provider state"))
}

/// After a change: the backends see the new keys, and everybody is told.
pub(crate) async fn changed(core: &Arc<Core>, id: &ProviderId) {
    crate::backends::reload_backends(core);
    // Usage is booked per key: the active one may be another now.
    crate::usage::forget_accounts(core, id);
    match state_of(core, id).await {
        Ok(state) => core.publish(Event::ProviderChanged(state)),
        Err(e) => tracing::warn!("the state of provider {id} could not be built: {e}"),
    }
    // The older sign-in page still shows xAI's key from the auth status.
    if *id == ProviderId::Xai {
        core.publish(Event::AuthChanged(core.auth.status_of(id)));
    }
}

// ───────────────────────────── validation ─────────────────────────────

fn redact(text: &str, secret: &str) -> String { if secret.is_empty() { text.to_string() } else { text.replace(secret, "…") } }

/// Auth errors as RPC errors. `secret` is scrubbed from the text in case a lower layer ever echoes it.
fn auth_err(e: AuthError, secret: &str) -> RpcError {
    let code = match &e {
        AuthError::NotConfigured(_) | AuthError::NotSignedIn(_) => ErrorCode::NotFound,
        AuthError::NoOAuth { .. } | AuthError::Config(_) => ErrorCode::BadRequest,
        AuthError::Unauthorized(_) => ErrorCode::Unauthorized,
        _ => ErrorCode::Internal,
    };
    RpcError::new(code, redact(&e.to_string(), secret))
}

fn clean_key(raw: &str) -> RpcResult<&str> {
    let k = raw.trim();
    if k.is_empty() {
        return Err(RpcError::bad_request("the key is empty"));
    }
    if k.len() >= MAX_KEY_BYTES {
        return Err(RpcError::bad_request(format!("the key is {MAX_KEY_BYTES} bytes or longer: that is not an API key")));
    }
    if !k.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err(RpcError::bad_request("an API key is printable ASCII without spaces or line breaks: check what was pasted"));
    }
    Ok(k)
}

fn clean_label(label: Option<String>) -> RpcResult<Option<String>> {
    let Some(label) = label else { return Ok(None) };
    let label = label.trim();
    if label.is_empty() {
        return Ok(None);
    }
    if label.chars().count() >= MAX_LABEL_CHARS {
        return Err(RpcError::bad_request(format!("a key label is under {MAX_LABEL_CHARS} characters")));
    }
    if label.chars().any(char::is_control) {
        return Err(RpcError::bad_request("a key label is one line of text"));
    }
    Ok(Some(label.to_string()))
}

/// Providers that take an API key a person stores: the catalog, OpenRouter, xAI and custom endpoints. The ChatGPT
/// sign-in and the claude CLI have their own login and are refused with the way to do what was meant.
fn keyed_spec(core: &Core, id: &ProviderId) -> RpcResult<Spec> {
    match id {
        ProviderId::OpenAi => Err(RpcError::bad_request(
            "ChatGPT uses a sign-in, not an API key: sign in from Settings. An OpenAI API key goes to the provider `hosted:openai`.",
        )),
        ProviderId::ClaudeCode => Err(RpcError::bad_request(
            "Claude Code uses your own `claude` login and has no API key here. An Anthropic API key goes to the provider `hosted:anthropic`.",
        )),
        id if id.is_grok_cli() => Err(RpcError::bad_request(crate::grok::SET_KEY_REFUSED)),
        id if is_mock(id) => Err(RpcError::bad_request("the mock provider needs no key")),
        id => {
            let custom = crate::backends::load_custom(&core.store);
            spec_of(id, &custom).ok_or_else(|| RpcError::not_found(format!("provider `{id}` (see the list of providers)")))
        }
    }
}

/// Give the provider a key-only auth config in the manager (Hosted providers are registered on first use).
fn ensure_config(core: &Core, spec: &Spec) {
    if spec.id.uses_api_keys() && core.auth.config(&spec.id).is_none() {
        let env = match (&spec.id, spec.entry) {
            (_, Some(e)) => e.key_env.first().cloned(),
            (ProviderId::Custom(n), None) => crate::backends::load_custom(&core.store).into_iter().find(|c| &c.name == n).and_then(|c| c.api_key_env),
            _ => None,
        };
        core.auth.add_config(ProviderAuthConfig::api_key_only(spec.id.clone(), env.as_deref()));
    }
}

/// `https://host[:port][/path]`, or `http://` for this machine only. No user name or password (the key travels in a
/// header, and a URL with credentials ends up in logs), no query, no fragment. The result has no trailing slash.
fn clean_base_url(raw: &str) -> Result<String, String> {
    let u = raw.trim();
    if u.is_empty() {
        return Err("the address is empty".into());
    }
    if u.len() > MAX_URL_BYTES {
        return Err("the address is too long".into());
    }
    if !u.is_ascii() || u.bytes().any(|b| b <= 0x20 || b == 0x7f || b == b'\\') {
        return Err("the address has spaces, control characters or letters outside ASCII".into());
    }
    let lower = u.to_ascii_lowercase();
    let (scheme, rest) = if lower.starts_with("https://") {
        ("https", u.get(8..))
    } else if lower.starts_with("http://") {
        ("http", u.get(7..))
    } else {
        return Err("the address must start with https://".into());
    };
    let rest = rest.ok_or("the address has no host")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    if path.contains(['?', '#']) {
        return Err("the address must not have a query or a fragment".into());
    }
    if authority.contains('@') {
        return Err("the address must not carry a user name or password: the key is sent in a header".into());
    }
    let bracketed = authority.starts_with('[');
    let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
        let (h, after) = inner.split_once(']').ok_or("an IPv6 address needs a closing ]")?;
        let port = if after.is_empty() { None } else { Some(after.strip_prefix(':').ok_or("unexpected text after the IPv6 address")?) };
        (h, port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        }
    };
    if port.is_some_and(|p| p.parse::<u16>().map_or(true, |n| n == 0)) {
        return Err("the port is not a number from 1 to 65535".into());
    }
    if host.is_empty() {
        return Err("the address has no host".into());
    }
    let ip: Option<IpAddr> = if bracketed {
        Some(IpAddr::V6(host.parse::<Ipv6Addr>().map_err(|_| "that is not a valid IPv6 address".to_string())?))
    } else if host.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        Some(IpAddr::V4(host.parse::<Ipv4Addr>().map_err(|_| "that is not a valid IPv4 address".to_string())?))
    } else {
        let name_ok = host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
            && !host.starts_with(['.', '-'])
            && !host.ends_with(['.', '-'])
            && !host.contains("..");
        if !name_ok {
            return Err("that is not a valid host name".into());
        }
        None
    };
    let loopback = host.eq_ignore_ascii_case("localhost") || ip.is_some_and(|i| i.is_loopback());
    if scheme == "http" && !loopback {
        return Err("http:// is only accepted for this machine (localhost); use https://".into());
    }
    Ok(format!("{scheme}://{authority}{}", path.trim_end_matches('/')))
}

// ───────────────────────────── key requests ─────────────────────────────

async fn set_key(core: &Arc<Core>, provider: ProviderId, slot: Option<KeyId>, label: Option<String>, key: String, activate: bool) -> RpcResult<Response> {
    if crate::google::is_google_cloud(&provider) {
        return Err(RpcError::bad_request(mlc_auth::google_adc::SET_KEY_REFUSED));
    }
    if crate::adk::is_adk(&provider) {
        return Err(RpcError::bad_request(crate::adk::SET_KEY_REFUSED));
    }
    let spec = keyed_spec(core, &provider)?;
    let key = clean_key(&key)?.to_string();
    let label = clean_label(label)?;
    if let Some(s) = &slot
        && !valid_key_id(s)
    {
        return Err(RpcError::bad_request("a key slot is named with lowercase letters, digits and dashes (at most 32)"));
    }
    ensure_config(core, &spec);
    let c = core.clone();
    let (p, k) = (provider.clone(), key);
    let id = blocking(move || c.auth.set_key(&p, slot.as_deref(), label.as_deref(), &k, activate).map_err(|e| auth_err(e, &k))).await?;
    // Whatever was learned about the key this slot held before says nothing about the new one.
    let _ = core.store.delete_setting(&check_setting(&provider, &id));
    changed(core, &provider).await;
    Ok(Response::Ok)
}

/// The slot `slot` of `provider`, or the reason there is none.
fn find_slot(core: &Core, provider: &ProviderId, slot: &str) -> RpcResult<KeySlot> {
    core.auth.key_slots(provider).slots.into_iter().find(|s| s.id == slot).ok_or_else(|| RpcError::not_found(format!("key `{slot}` of {provider}")))
}

async fn remove_key(core: &Arc<Core>, provider: ProviderId, slot: KeyId) -> RpcResult<Response> {
    let spec = keyed_spec(core, &provider)?;
    match find_slot(core, &provider, &slot)?.source {
        KeySource::Stored => {}
        KeySource::Env { var } => {
            return Err(RpcError::bad_request(format!("this key comes from the environment variable {var}, which is not Malachite's to delete")));
        }
        KeySource::ShellRc { var, file } => {
            return Err(RpcError::bad_request(format!("this key is the line `{var}` in {file}, which is not Malachite's to edit")));
        }
    }
    ensure_config(core, &spec);
    let c = core.clone();
    let (p, s) = (provider.clone(), slot.clone());
    blocking(move || c.auth.remove_key(&p, &s).map_err(|e| auth_err(e, ""))).await?;
    let _ = core.store.delete_setting(&check_setting(&provider, &slot));
    changed(core, &provider).await;
    Ok(Response::Ok)
}

async fn use_key(core: &Arc<Core>, provider: ProviderId, slot: KeyId) -> RpcResult<Response> {
    let spec = keyed_spec(core, &provider)?;
    find_slot(core, &provider, &slot)?;
    ensure_config(core, &spec);
    let c = core.clone();
    let p = provider.clone();
    blocking(move || c.auth.use_key(&p, &slot).map_err(|e| auth_err(e, ""))).await?;
    changed(core, &provider).await;
    Ok(Response::Ok)
}

/// Switch the use of a key found in the environment or a shell file on or off for one provider. The switch is the
/// setting `providers.<name>.use_shell_key`; the backends are rebuilt so the change counts at once.
async fn use_detected_key(core: &Arc<Core>, provider: ProviderId, enabled: bool) -> RpcResult<Response> {
    let spec = keyed_spec(core, &provider)?;
    let c = core.clone();
    let p = provider.clone();
    let found = blocking(move || Ok(!c.auth.key_slots(&p).detected.is_empty())).await?;
    if !found {
        return Err(RpcError::bad_request(format!(
            "no key of {} was found in the environment or in your shell files: there is nothing to switch",
            spec.name
        )));
    }
    if enabled {
        // The backend resolves credentials through the auth config, which is made when the key is first used.
        ensure_config(core, &spec);
    }
    core.store.set_setting(&mlc_protocol::tuning::settings::use_shell_key(&setting_name(&provider)), &serde_json::Value::Bool(enabled))?;
    changed(core, &provider).await;
    Ok(Response::Ok)
}

async fn set_config(core: &Arc<Core>, provider: ProviderId, base_url: Option<Option<String>>) -> RpcResult<Response> {
    let spec = keyed_spec(core, &provider)?;
    if matches!(provider, ProviderId::Custom(_)) {
        return Err(RpcError::bad_request("a custom endpoint's address is part of its definition (the `providers.custom` setting)"));
    }
    let Some(base_url) = base_url else { return Ok(Response::Ok) };
    match base_url {
        None => {
            core.store.delete_setting(&base_url_setting(&provider))?;
        }
        Some(url) => {
            let url = clean_base_url(&url).map_err(|e| RpcError::bad_request(format!("{}: {e}", spec.name)))?;
            core.store.set_setting(&base_url_setting(&provider), &serde_json::Value::String(url))?;
        }
    }
    changed(core, &provider).await;
    Ok(Response::Ok)
}

// ───────────────────────────── testing a key ─────────────────────────────

/// One GET with the key, answer capped. Errors are one fixed line each: never the transport's own text, which names
/// URLs, and never the body, which some providers fill with a piece of the key they just refused.
async fn http_get(url: &str, auth: &AuthStyle, extra_headers: &[(String, String)], key: &str) -> Result<(u16, Vec<u8>), String> { http_send(url, auth, extra_headers, key, None).await }

/// A GET, or a POST of `body` (JSON), with the key; the status and the first bytes of the answer.
async fn http_send(url: &str, auth: &AuthStyle, extra_headers: &[(String, String)], key: &str, body: Option<&serde_json::Value>) -> Result<(u16, Vec<u8>), String> {
    let client = mlc_search::http_client_no_redirect();
    let mut req = match body {
        Some(b) => client.post(url).json(b),
        None => client.get(url),
    };
    req = req.timeout(CHECK_TIMEOUT).header("Accept", "application/json");
    req = match auth {
        AuthStyle::Bearer => req.bearer_auth(key),
        AuthStyle::Header { name } => req.header(name.as_str(), key),
    };
    for (k, v) in extra_headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let mut resp = req.send().await.map_err(|e| {
        if e.is_timeout() {
            "The provider did not answer within 15 seconds".to_string()
        } else if e.is_connect() {
            "Could not connect to the provider".to_string()
        } else {
            "The request to the provider failed".to_string()
        }
    })?;
    let status = resp.status().as_u16();
    let mut body = Vec::new();
    while body.len() < CHECK_BODY_CAP {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                let room = CHECK_BODY_CAP.saturating_sub(body.len());
                body.extend(chunk.iter().take(room));
            }
            _ => break,
        }
    }
    Ok((status, body))
}

fn money(v: &serde_json::Value) -> Option<String> { v.as_f64().filter(|n| n.is_finite()).map(|n| format!("${:.2}", n.max(0.0))) }

/// Detail line of OpenRouter's `/key`: what is left, or what was used when there is no limit.
fn openrouter_detail(body: &[u8]) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    let data = v.get("data")?;
    if let Some(left) = data.get("limit_remaining").and_then(money) {
        return Some(format!("{left} left"));
    }
    data.get("usage").and_then(money).map(|used| format!("no spending limit, {used} used so far"))
}

/// The line that answers an HTTP status.
fn status_message(status: u16) -> (bool, String) {
    match status {
        200..=299 => (true, "Key accepted".into()),
        401 | 403 => (false, format!("The provider rejected this key (HTTP {status})")),
        402 => (false, "The provider says the account is out of credit (HTTP 402)".into()),
        404 => (false, "The provider has no such endpoint at this address (HTTP 404): is the base URL right?".into()),
        429 => (false, "The provider is rate limiting this key (HTTP 429): try again in a minute".into()),
        s => (false, format!("Unexpected answer from the provider (HTTP {s})")),
    }
}

fn search_error_message(e: &mlc_search::SearchError, key: &str) -> String {
    use mlc_search::SearchError as E;
    match e {
        E::Unauthorized(_) => "The provider rejected this key".into(),
        E::RateLimited { .. } => "The provider is rate limiting this key: try again in a minute".into(),
        E::Quota(_) => "The account is out of credit or quota".into(),
        E::Refused(m) => format!("Refused: {}", redact(m, key)),
        E::Transport(_) => "Could not reach the provider".into(),
        E::Http { status, .. } => format!("Unexpected answer from the provider (HTTP {status})"),
        E::Protocol(_) | E::Other(_) => "The provider's answer was not understood".into(),
    }
}

/// What a key is tested against.
enum Probe {
    OpenRouter { base: String },
    Brave { base: Option<String> },
    Firecrawl { base: Option<String> },
    Get { url: String, auth: AuthStyle, headers: Vec<(String, String)> },
    /// Google's Gemini API without a model list (Vertex AI Express): `countTokens` of a known model, which costs
    /// nothing. Google answers a bad key with 400.
    GeminiCount { url: String, auth: AuthStyle, headers: Vec<(String, String)> },
}

fn probe_for(spec: &Spec, ctx: &Ctx) -> RpcResult<Probe> {
    let over = ctx.settings.base_urls.get(&setting_name(&spec.id)).cloned();
    let direct = spec.entry.and_then(|e| e.direct.as_ref());
    match &spec.id {
        ProviderId::OpenRouter => Ok(Probe::OpenRouter { base: over.or_else(|| direct.map(|d| d.base_url.clone())).unwrap_or_else(|| OPENROUTER_BASE.into()) }),
        ProviderId::Hosted(s) if s == "brave-search" => Ok(Probe::Brave { base: over }),
        ProviderId::Hosted(s) if s == "firecrawl" => Ok(Probe::Firecrawl { base: over }),
        ProviderId::Custom(n) => {
            let cfg = ctx.custom.iter().find(|c| &c.name == n).ok_or_else(|| RpcError::not_found(format!("provider `{n}`")))?;
            Ok(Probe::Get { url: format!("{}/models", cfg.base_url.trim_end_matches('/')), auth: AuthStyle::Bearer, headers: Vec::new() })
        }
        id => {
            let (base, models_path, auth, headers) = match direct {
                Some(d) => (over.unwrap_or_else(|| d.base_url.clone()), d.models_path.clone(), d.auth.clone(), d.headers.clone()),
                // xAI is built in: its API root and `/models` are known even when the catalog row says nothing.
                None if *id == ProviderId::Xai => (over.unwrap_or_else(|| mlc_auth::consts::xai::API_BASE.into()), Some("/models".into()), AuthStyle::Bearer, Vec::new()),
                None => {
                    return Err(RpcError::bad_request(format!(
                        "{} has no API of its own that Malachite knows: it is reached through OpenRouter, so test your OpenRouter key instead",
                        spec.name
                    )));
                }
            };
            if models_path.is_none() && direct.is_some_and(|d| d.api == mlc_protocol::providers::ApiStyle::GeminiGenerateContent) {
                let model = mlc_providers::gemini::VERTEX_EXPRESS_MODELS.first().copied().unwrap_or("gemini-3.5-flash");
                return Ok(Probe::GeminiCount { url: format!("{}/models/{model}:countTokens", base.trim_end_matches('/')), auth, headers });
            }
            let path = models_path.ok_or_else(|| RpcError::new(ErrorCode::Unavailable, format!("{} has no model list to test a key against", spec.name)))?;
            Ok(Probe::Get { url: format!("{}{}", base.trim_end_matches('/'), path), auth, headers })
        }
    }
}

async fn run_probe(probe: Probe, key: &str) -> KeyCheck {
    let (ok, message, detail) = match probe {
        Probe::OpenRouter { base } => match http_get(&format!("{}/key", base.trim_end_matches('/')), &AuthStyle::Bearer, &[], key).await {
            Ok((status, body)) => {
                let (ok, msg) = status_message(status);
                (ok, msg, if ok { openrouter_detail(&body) } else { None })
            }
            Err(m) => (false, m, None),
        },
        Probe::Get { url, auth, headers } => match http_get(&url, &auth, &headers, key).await {
            Ok((status, _)) => {
                let (ok, msg) = status_message(status);
                (ok, msg, None)
            }
            Err(m) => (false, m, None),
        },
        Probe::GeminiCount { url, auth, headers } => {
            let body = serde_json::json!({"contents": [{"role": "user", "parts": [{"text": "ok"}]}]});
            match http_send(&url, &auth, &headers, key, Some(&body)).await {
                Ok((400, body)) if String::from_utf8_lossy(&body).contains("API_KEY_INVALID") || String::from_utf8_lossy(&body).contains("API key not valid") => {
                    (false, "The provider rejected this key (HTTP 400: API key not valid)".into(), None)
                }
                Ok((status, _)) => {
                    let (ok, msg) = status_message(status);
                    (ok, msg, None)
                }
                Err(m) => (false, m, None),
            }
        }
        Probe::Brave { base } => search_outcome(tokio::time::timeout(CHECK_TIMEOUT, mlc_search::Brave::new(key, base).check()).await, key),
        Probe::Firecrawl { base } => search_outcome(tokio::time::timeout(CHECK_TIMEOUT, mlc_search::Firecrawl::new(key, base).check()).await, key),
    };
    KeyCheck { ok, message, checked_ms: now_ms(), detail }
}

fn search_outcome(r: Result<mlc_search::Result<String>, tokio::time::error::Elapsed>, key: &str) -> (bool, String, Option<String>) {
    match r {
        // The clients phrase it as "<Name> key accepted: 1,482 credits left": what follows the colon is the detail.
        Ok(Ok(line)) => (true, "Key accepted".into(), line.split_once(": ").map(|(_, rest)| redact(rest.trim(), key)).filter(|d| !d.is_empty())),
        Ok(Err(e)) => (false, search_error_message(&e, key), None),
        Err(_) => (false, "The provider did not answer within 15 seconds".into(), None),
    }
}

async fn test_key(core: &Arc<Core>, provider: ProviderId, slot: Option<KeyId>) -> RpcResult<Response> {
    if crate::google::is_google_cloud(&provider) {
        // "Test sign-in" (gemini.md §4): shown, not stored on a slot (the row has none).
        return Ok(Response::KeyChecked(crate::google::test_sign_in(core).await));
    }
    let spec = keyed_spec(core, &provider)?;
    let c = core.clone();
    let ctx = blocking(move || Ok(Ctx::load(&c))).await?;
    let probe = probe_for(&spec, &ctx)?;
    ensure_config(core, &spec);

    let slot_id = match slot {
        Some(s) => Some(find_slot(core, &provider, &s)?.id),
        None => core.auth.key_slots(&provider).active_slot().map(|s| s.id.clone()),
    };
    let credential = core.auth.credential_slot(&provider, slot_id.as_deref()).await.map_err(|e| match e {
        // Not `RpcError::not_found`, which appends " not found" to the text.
        AuthError::NotConfigured(_) | AuthError::NotSignedIn(_) => RpcError::new(ErrorCode::NotFound, format!("{} has no key to test: add one first", spec.name)),
        other => auth_err(other, ""),
    })?;
    let check = run_probe(probe, &credential.token).await;
    if let Some(id) = &slot_id
        && let Ok(v) = serde_json::to_value(&check)
    {
        core.store.set_setting(&check_setting(&provider, id), &v)?;
    }
    changed(core, &provider).await;
    Ok(Response::KeyChecked(check))
}

/// Usage (docs/specs/usage.md §3): OpenRouter's `GET /key` for its active key, the one usage endpoint Malachite asks.
/// Answers the key slot and its meter (credits left, the limit, everything spent); `None` without a key.
pub(crate) async fn openrouter_credits(core: &Arc<Core>) -> RpcResult<Option<(KeyId, mlc_protocol::usage::UsageMeter)>> {
    let id = ProviderId::OpenRouter;
    let c = core.clone();
    let (ctx, active) = blocking(move || Ok((Ctx::load(&c), c.auth.key_slots(&ProviderId::OpenRouter).active_slot().map(|s| s.id.clone())))).await?;
    let spec = spec_of(&id, &ctx.custom).ok_or_else(|| RpcError::internal("OpenRouter is missing from the provider list"))?;
    let Probe::OpenRouter { base } = probe_for(&spec, &ctx)? else { return Err(RpcError::internal("OpenRouter has no /key endpoint")) };
    ensure_config(core, &spec);
    let credential = match core.auth.credential_slot(&id, active.as_deref()).await {
        Ok(c) => c,
        Err(AuthError::NotConfigured(_) | AuthError::NotSignedIn(_)) => return Ok(None),
        Err(e) => return Err(auth_err(e, "")),
    };
    let key = credential.token.as_str();
    let (status, body) = http_get(&format!("{}/key", base.trim_end_matches('/')), &AuthStyle::Bearer, &[], key)
        .await
        .map_err(|m| RpcError::new(ErrorCode::Unavailable, format!("OpenRouter's credit could not be read: {}", redact(&m, key))))?;
    let (ok, message) = status_message(status);
    if !ok {
        return Err(RpcError::new(ErrorCode::Unavailable, format!("OpenRouter's credit could not be read: {message}")));
    }
    let value: serde_json::Value =
        serde_json::from_slice(&body).map_err(|_| RpcError::new(ErrorCode::Unavailable, "OpenRouter's credit could not be read: its answer was not understood"))?;
    let account = active.unwrap_or_else(|| mlc_protocol::keys::DEFAULT_KEY.to_string());
    Ok(mlc_providers::limits::openrouter_key(&value).map(|m| (account, m)))
}

// ───────────────────────────── importing detected keys ─────────────────────────────

/// Every provider keys are looked for (catalog rows with variable names, xAI, custom endpoints) and all the names.
fn importable(custom: &[CustomProviderConfig]) -> (Vec<Spec>, Vec<String>) {
    let mut specs: Vec<Spec> = Vec::new();
    let mut names: Vec<String> = vec![mlc_auth::consts::xai::API_KEY_ENV.to_string()];
    let mut seen = HashSet::new();
    for e in catalog() {
        if (!e.key_env.is_empty() || e.slug == "xai") && seen.insert(ProviderId::from_slug(&e.slug)) {
            names.extend(e.key_env.iter().cloned());
            specs.push(spec_of_entry(e));
        }
    }
    for c in custom {
        let id = ProviderId::Custom(c.name.clone());
        if seen.insert(id.clone()) {
            names.extend(c.api_key_env.iter().cloned());
            specs.push(plain_spec(id, c.name.clone()));
        }
    }
    names.sort();
    names.dedup();
    (specs, names)
}

/// One detected key with its value, for the length of one import.
struct Candidate {
    spec: usize,
    key: DetectedKey,
    value: Option<String>,
}

/// Detected keys of every provider, with the values read from where each was found. Without a shell home only the
/// environment is looked at.
fn gather(core: &Core, specs: &[Spec], names: &[String], home: Option<&Path>, filter: &[String]) -> Vec<Candidate> {
    // Values of the shell-file assignments, read once for all names.
    let found = home.map(|h| mlc_auth::shellenv::scan(h, names)).unwrap_or_default();
    let home = home.unwrap_or(Path::new(""));
    let mut out = Vec::new();
    for (i, spec) in specs.iter().enumerate() {
        for d in core.auth.detected_keys(&spec.id, home) {
            if !filter.is_empty() && !filter.contains(&d.var) {
                continue;
            }
            let value = match &d.source {
                KeySource::ShellRc { var, file } => found.iter().find(|x| &x.var == var && &x.file == file).map(|x| x.value().to_string()),
                KeySource::Env { var } => std::env::var(var).ok(),
                KeySource::Stored => None,
            };
            out.push(Candidate { spec: i, key: d, value });
        }
    }
    out
}

async fn import(core: &Arc<Core>, vars: Vec<String>) -> RpcResult<Response> {
    let filter: Vec<String> = vars.iter().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).collect();
    let (c, f) = (core.clone(), filter.clone());
    let (specs, candidates) = blocking(move || {
        let (specs, names) = importable(&crate::backends::load_custom(&c.store));
        let candidates = gather(&c, &specs, &names, c.auth.shell_home().as_deref(), &f);
        Ok((specs, candidates))
    })
    .await?;

    let mut report = ImportReport::default();
    let mut touched: Vec<ProviderId> = Vec::new();
    let mut matched: HashSet<String> = HashSet::new();
    for cand in candidates {
        let Some(spec) = specs.get(cand.spec) else { continue };
        let var = cand.key.var.clone();
        matched.insert(var.clone());
        let mut skip = |why: String| report.skipped.push((var.clone(), why));
        let Some(value) = cand.value.as_deref().map(str::trim).filter(|v| !v.is_empty()) else {
            skip(format!("its value could not be read ({})", spec.name));
            continue;
        };
        if cand.key.saved {
            skip(format!("already saved for {}", spec.name));
            continue;
        }
        if clean_key(value).is_err() {
            skip(format!("not shaped like an API key ({})", spec.name));
            continue;
        }
        ensure_config(core, spec);
        let stored = core.auth.key_slots(&spec.id).slots;
        let mut same = None;
        for s in stored.iter().filter(|s| s.source == KeySource::Stored) {
            // Compared in memory only; the stored value is dropped right away.
            if core.auth.credential_slot(&spec.id, Some(&s.id)).await.is_ok_and(|c| c.token == value) {
                same = Some(s.id.clone());
                break;
            }
        }
        if let Some(id) = same {
            skip(format!("already saved for {} (slot `{id}`)", spec.name));
            continue;
        }
        let origin = match &cand.key.source {
            KeySource::ShellRc { file, .. } => format!("from {file}"),
            _ => "from the environment".to_string(),
        };
        // A slot is named from its label, and a different key from the same file must not replace the first one.
        let taken = |label: &str| key_id_from_label(label).is_none_or(|id| stored.iter().any(|s| s.id == id));
        let label = if taken(&origin) { format!("{origin} ({var})") } else { origin };
        if taken(&label) {
            skip(format!("a key named `{label}` already exists for {}", spec.name));
            continue;
        }
        let (c, p, v, l) = (core.clone(), spec.id.clone(), value.to_string(), label);
        match blocking(move || c.auth.set_key(&p, None, Some(&l), &v, false).map_err(|e| auth_err(e, &v))).await {
            Ok(slot) => {
                report.imported.push((spec.id.clone(), slot));
                if !touched.contains(&spec.id) {
                    touched.push(spec.id.clone());
                }
            }
            Err(e) => skip(format!("{} refused it: {}", spec.name, e.message)),
        }
    }
    for v in &filter {
        if !matched.contains(v) {
            report.skipped.push((v.clone(), "no key with this name was found in the environment or in your shell files".into()));
        }
    }
    for p in &touched {
        changed(core, p).await;
    }
    Ok(Response::Imported(report))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A local HTTP server answering every request with `status` and `body`, remembering the request heads.
    async fn serve(status: u16, body: Vec<u8>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let (log, body) = (log.clone(), body.clone());
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                    log.lock().unwrap().push(String::from_utf8_lossy(&head).to_lowercase());
                    let reply = format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                    let _ = sock.write_all(reply.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });
        (url, seen)
    }

    #[test]
    fn a_base_url_is_https_or_this_machine_and_never_carries_credentials() {
        for ok in ["https://api.example.com/v1/", "HTTPS://Example.com", "http://localhost:11434/v1", "http://127.0.0.1:8080", "http://[::1]:9/v1", "https://[2001:db8::1]:8443/x"] {
            assert!(clean_base_url(ok).is_ok(), "{ok} should be accepted");
        }
        assert_eq!(clean_base_url(" https://api.example.com/v1// ").unwrap(), "https://api.example.com/v1");
        for bad in [
            "http://example.com",
            "http://127.0.0.1.evil.com",
            "http://localhost.evil.com",
            "http://0x7f.1",
            "http://127.1",
            "https://user:pw@example.com",
            "https://example.com@evil.com",
            "https://example.com?x=1",
            "https://example.com/v1#frag",
            "ftp://example.com",
            "example.com",
            "https://",
            "https://:443",
            "https://exa mple.com",
            "https://example.com\\v1",
            "https://h\u{e9}llo.com",
            "https://example.com:0",
            "https://example.com:99999",
            "https://[::1",
            "https://[::1]x",
            "https://.example.com",
            "https://a..b",
            "",
        ] {
            assert!(clean_base_url(bad).is_err(), "{bad:?} should be refused");
        }
    }

    #[test]
    fn a_key_is_printable_ascii_without_whitespace_and_the_refusal_never_repeats_it() {
        assert_eq!(clean_key("  sk-or-v1-abc123 \n").unwrap(), "sk-or-v1-abc123");
        for bad in ["", "   ", "two parts", "tab\there", "line\nbreak", "caf\u{e9}-key", "nul\0byte", &"k".repeat(MAX_KEY_BYTES)] {
            let e = clean_key(bad).expect_err(bad);
            assert!(bad.trim().is_empty() || !e.message.contains(bad.trim()), "the refusal repeats the key");
        }
        assert!(clean_key(&"k".repeat(MAX_KEY_BYTES - 1)).is_ok());
        assert!(clean_label(Some("x".repeat(40))).is_err() && clean_label(Some("x".repeat(39))).is_ok());
        assert_eq!(clean_label(Some("  ".into())).unwrap(), None);
    }

    #[test]
    fn openrouter_credit_is_read_from_the_key_endpoint_and_junk_gives_nothing() {
        let left = br#"{"data":{"limit":10,"limit_remaining":4.1,"usage":5.9}}"#;
        assert_eq!(openrouter_detail(left).as_deref(), Some("$4.10 left"));
        let unlimited = br#"{"data":{"limit":null,"limit_remaining":null,"usage":0.5}}"#;
        assert_eq!(openrouter_detail(unlimited).as_deref(), Some("no spending limit, $0.50 used so far"));
        let overdrawn = br#"{"data":{"limit_remaining":-3.0}}"#;
        assert_eq!(openrouter_detail(overdrawn).as_deref(), Some("$0.00 left"));
        for junk in [&b""[..], b"<html>", br#"{"data":"x"}"#, br#"{"data":{"usage":"lots"}}"#, br#"[1]"#] {
            assert_eq!(openrouter_detail(junk), None);
        }
    }

    #[tokio::test]
    async fn the_key_goes_in_the_header_the_provider_names_and_nowhere_else() {
        let (url, seen) = serve(200, b"{}".to_vec()).await;
        let (status, _) = http_get(&format!("{url}/v1/models"), &AuthStyle::Bearer, &[], "sk-test-key-1").await.unwrap();
        assert_eq!(status, 200);
        let headers = vec![("anthropic-version".to_string(), "2023-06-01".to_string())];
        http_get(&format!("{url}/v1/models"), &AuthStyle::Header { name: "x-api-key".into() }, &headers, "sk-test-key-2").await.unwrap();
        let seen = seen.lock().unwrap();
        assert!(seen[0].starts_with("get /v1/models http/1.1") && seen[0].contains("authorization: bearer sk-test-key-1"), "{}", seen[0]);
        assert!(!seen[0].contains("x-api-key"));
        assert!(seen[1].contains("x-api-key: sk-test-key-2") && seen[1].contains("anthropic-version: 2023-06-01") && !seen[1].contains("authorization"), "{}", seen[1]);
        assert!(!seen.iter().any(|h| h.lines().next().is_some_and(|l| l.contains("sk-test"))), "the key must not be in the URL");
    }

    #[tokio::test]
    async fn an_answer_is_read_up_to_a_cap_and_failures_are_one_fixed_line() {
        let (url, _) = serve(200, vec![b'x'; CHECK_BODY_CAP * 4]).await;
        let (_, body) = http_get(&url, &AuthStyle::Bearer, &[], "k").await.unwrap();
        assert_eq!(body.len(), CHECK_BODY_CAP);
        // A port nobody listens on: the message names neither the address nor the key.
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let e = http_get(&format!("{dead}/models"), &AuthStyle::Bearer, &[], "sk-secret-value").await.unwrap_err();
        assert_eq!(e, "Could not connect to the provider");
    }

    #[test]
    fn a_status_is_told_in_words_and_never_with_the_providers_own_text() {
        assert_eq!(status_message(200), (true, "Key accepted".into()));
        for (status, needle) in [(401, "rejected"), (403, "rejected"), (402, "credit"), (404, "base URL"), (429, "rate limiting"), (500, "HTTP 500")] {
            let (ok, msg) = status_message(status);
            assert!(!ok && msg.contains(needle), "{status}: {msg}");
        }
    }

    #[test]
    fn a_search_error_is_scrubbed_of_the_key_it_might_echo() {
        use mlc_search::SearchError as E;
        let m = search_error_message(&E::Refused("address of sk-live-123 refused".into()), "sk-live-123");
        assert!(!m.contains("sk-live-123"), "{m}");
        let m = search_error_message(&E::Http { status: 400, body: "bad key sk-live-123".into() }, "sk-live-123");
        assert!(!m.contains("sk-live-123") && m.contains("400"), "{m}");
    }
}
