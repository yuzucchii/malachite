//! Backend registry (provider → `mlc_llm::Backend`), auth status and model lists (docs/specs/providers.md §3, §4).
//!
//! The registry holds the built-in backends (ChatGPT sign-in, xAI, OpenRouter, the claude CLI, the mock), the
//! user's custom endpoints and one backend per catalog provider that has its own API *and* a key we can use. It is
//! rebuilt by [`reload_backends`] whenever a key or a setting changes.

use crate::config::DaemonConfig;
use crate::core::Core;
use mlc_auth::{AuthManager, ProviderAuthConfig};
use mlc_claude_code::ClaudeCodeBackend;
use mlc_llm::{Backend, mock::ScriptedChat};
use mlc_protocol::providers::ProviderEntry;
use mlc_protocol::*;
use mlc_providers::CustomProviderConfig;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// Setting key holding `Vec<CustomProviderConfig>` (OpenAI-compatible endpoints).
pub const CUSTOM_PROVIDERS_SETTING: &str = "providers.custom";
/// `SetSetting { key: "auth.api_key.<provider>", value: "<key>" }` stores an
/// API key through the auth manager (never in the settings table).
pub const API_KEY_SETTING_PREFIX: &str = "auth.api_key.";

pub(crate) fn mock_provider() -> ProviderId { ProviderId::Custom("mock".into()) }

/// Setting holding another API root for a catalog provider (a proxy, a regional endpoint).
pub(crate) fn base_url_setting(slug: &str) -> String { format!("providers.{slug}.base_url") }

pub(crate) fn claude_backend(cfg: &DaemonConfig) -> ClaudeCodeBackend {
    let b = match &cfg.claude_binary {
        Some(p) => ClaudeCodeBackend::with_binary(p),
        None => ClaudeCodeBackend::new(),
    };
    // The claude process tree (its Bash tool, the MCP bridge) runs confined,
    // without access to credentials or to the socket this daemon serves.
    let mut deny = mlc_policy::secret_dirs();
    deny.push(cfg.auth_dir());
    deny.push(cfg.db_path());
    b.sandbox(cfg.enclosed())
        .deny_paths(deny)
        .deny_sockets(vec![cfg.socket.clone()])
}

/// What the catalog part of the registry looks at. Production reads the process environment, the shell files of
/// the user's home and the settings table; tests substitute all three.
pub(crate) struct Sources<'a> {
    pub rows: &'static [ProviderEntry],
    /// Value of an environment variable.
    pub env: &'a dyn Fn(&str) -> Option<String>,
    /// Home directory whose shell files may hold keys (`None`: do not look).
    pub home: Option<PathBuf>,
    /// The `providers.<slug>.base_url` override of a row.
    pub base_url: &'a dyn Fn(&str) -> Option<String>,
}

/// Registry without settings: no base-URL overrides. [`reload_backends`] is the full version; the daemon calls it
/// right after start (`catalog::start`), so overrides apply from the first minute.
pub(crate) fn build_backends(cfg: &DaemonConfig, auth: &AuthManager, custom: &[CustomProviderConfig]) -> HashMap<ProviderId, Backend> {
    sandbox_env_keys(cfg, auth);
    build_backends_with(cfg, auth, custom, &Sources { rows: mlc_protocol::providers::catalog(), env: &env_var, home: auth.shell_home(), base_url: &|_| None })
}

/// Escape hatch for a test (or a person) that wants a sandbox daemon to read provider keys from the environment.
pub const ENV_KEYS_VARIABLE: &str = "MLC_ENV_KEYS";

/// A daemon whose data directory is not the user's own is a sandbox (tests, a scratch daemon): it ignores the provider
/// keys of the process environment as it ignores the shell files, so the machine it runs on does not decide which
/// provider is the default or whether the web tools exist. `MLC_ENV_KEYS=1` turns them back on. Called once at start.
fn sandbox_env_keys(cfg: &DaemonConfig, auth: &AuthManager) {
    let forced = std::env::var(ENV_KEYS_VARIABLE).is_ok_and(|v| v.trim() == "1");
    auth.set_process_env_keys(forced || mlc_auth::keys::is_default_data_dir(&cfg.data_dir));
}

/// The person's switch for a detected key lives in the settings table (`providers.<slug>.use_shell_key`, a boolean).
/// The auth manager asks through this function whenever it meets a key in the environment or a shell file.
pub(crate) fn install_shell_key_policy(auth: &AuthManager, store: &mlc_store::Store) {
    let store = store.clone();
    auth.set_shell_key_policy(Arc::new(move |name| match store.get_setting(&mlc_protocol::tuning::settings::use_shell_key(name)) {
        Ok(Some(serde_json::Value::Bool(b))) => Some(b),
        Ok(Some(serde_json::Value::String(s))) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "on" | "yes" | "1" => Some(true),
            "false" | "off" | "no" | "0" => Some(false),
            _ => None,
        },
        _ => None,
    }));
}

/// The key variable of a catalog row is registered with the auth manager, so credentials resolve for its backend and
/// the provider is listed in the auth status.
fn ensure_auth_config(auth: &AuthManager, provider: &ProviderId, row: &ProviderEntry) {
    let env = row.key_env.first().map(String::as_str);
    if auth.config(provider).is_none_or(|c| c.api_key_env.as_deref() != env) {
        auth.add_config(ProviderAuthConfig::api_key_only(provider.clone(), env));
    }
}

/// From the start of the daemon every catalog provider that has a usable key (a stored one, or a detected one that
/// is switched on) has its auth config. A disabled detected key registers nothing.
fn register_keyed_providers(auth: &AuthManager, src: &Sources<'_>) {
    for row in src.rows {
        let provider = ProviderId::from_slug(&row.slug);
        if matches!(provider, ProviderId::Xai) || !has_usable_key(auth, &provider, row, src) {
            continue;
        }
        ensure_auth_config(auth, &provider, row);
    }
}

pub(crate) fn build_backends_with(cfg: &DaemonConfig, auth: &AuthManager, custom: &[CustomProviderConfig], src: &Sources<'_>) -> HashMap<ProviderId, Backend> {
    register_keyed_providers(auth, src);
    let mut map = HashMap::new();
    for b in mlc_providers::registry_with_custom(auth, custom) {
        map.insert(b.provider(), b);
    }
    // OpenRouter with a base-URL override (a proxy or a test server), by the same rules as the catalog rows.
    if let Some(url) = (src.base_url)("openrouter").and_then(|u| accepted_base_url(&u)) {
        map.insert(ProviderId::OpenRouter, Backend::Chat(Arc::new(mlc_providers::OpenRouterChat::with_base(auth.clone(), Some(url)))));
    }
    for (provider, b) in hosted_backends(auth, src) {
        map.insert(provider, b);
    }
    map.insert(ProviderId::ClaudeCode, Backend::Agent(Arc::new(claude_backend(cfg))));
    // ADK agents (gemini.md Part 2): always registered; a start says what is missing (sign-in, runtime).
    let adk = crate::adk::backend(cfg, auth, map.get(&crate::google::provider()));
    map.insert(crate::adk::provider(), adk);
    map.insert(crate::grok::provider(), crate::grok::backend(cfg));
    map.insert(mock_provider(), Backend::Chat(Arc::new(ScriptedChat::echo())));
    for b in &cfg.extra_backends {
        map.insert(b.provider(), b.clone());
    }
    map
}

fn env_var(name: &str) -> Option<String> { std::env::var(name).ok() }

/// One backend per catalog provider that has its own chat API and a key.
fn hosted_backends(auth: &AuthManager, src: &Sources<'_>) -> Vec<(ProviderId, Backend)> {
    let mut out = Vec::new();
    for row in src.rows {
        let Some(direct) = row.direct.as_ref() else { continue };
        if !row.kind.has_agent_models() {
            continue;
        }
        // xAI and OpenRouter have their own backends, which a catalog row must not shadow.
        let provider = ProviderId::from_slug(&row.slug);
        if !matches!(provider, ProviderId::Hosted(_)) {
            continue;
        }
        if row.uses_google_adc() {
            // The Google sign-in (gemini.md §5): registered while signed in, never because of a key. No network here.
            if row.is_adk_backend() || !crate::google::signed_in(auth) {
                continue;
            }
        } else if !has_usable_key(auth, &provider, row, src) {
            continue;
        } else {
            ensure_auth_config(auth, &provider, row);
        }
        let entry = match (src.base_url)(&row.slug).and_then(|u| accepted_base_url(&u)) {
            Some(url) if url != direct.base_url => with_base_url(row, url),
            _ => row,
        };
        if let Some(b) = mlc_providers::hosted::backend(auth, entry) {
            out.push((provider, b));
        }
    }
    out
}

/// A key is usable when the auth manager lists a slot for the provider (a stored key, or one from the environment or a
/// shell file that is switched on), or a detected key is switched on. A key that merely sits in the environment or in
/// a shell file of a provider the person did not switch on is not usable.
fn has_usable_key(auth: &AuthManager, provider: &ProviderId, row: &ProviderEntry, src: &Sources<'_>) -> bool {
    let keys = auth.key_slots(provider);
    if keys.has_key() || keys.detected.iter().any(|d| d.enabled) {
        return true;
    }
    // A variable shared by two providers (Google's) counts only for the one whose key shape it holds.
    let fits = |k: &str| !k.trim().is_empty() && mlc_protocol::keys::key_fits(&row.slug, k.trim());
    if auth.process_env_allowed(provider) && auth.detected_key_enabled(provider, true) && row.key_env.iter().any(|v| (src.env)(v).is_some_and(|k| fits(&k))) {
        return true;
    }
    src.home.as_deref().is_some_and(|h| auth.detected_keys(provider, h).iter().any(|d| d.enabled))
}

/// `https` anywhere, plain `http` only to this machine (a local proxy): the key travels in every request.
fn accepted_base_url(url: &str) -> Option<String> {
    let u = url.trim().trim_end_matches('/');
    if u.is_empty() || u.len() > 512 || u.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    if u.strip_prefix("https://").is_some_and(|r| !r.is_empty() && !r.starts_with('/')) {
        return Some(u.to_string());
    }
    let rest = u.strip_prefix("http://")?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    let name = if let Some(v6) = host.strip_prefix('[') { v6.split(']').next().unwrap_or("") } else { host.split(':').next().unwrap_or("") };
    (host == host.trim() && !host.contains('@') && matches!(name, "localhost" | "127.0.0.1" | "::1")).then(|| u.to_string())
}

/// Backends keep a `&'static ProviderEntry`. Catalog rows already are; an overridden copy is leaked once per
/// distinct (slug, URL) so rebuilding the registry again and again does not grow memory.
fn with_base_url(row: &ProviderEntry, url: String) -> &'static ProviderEntry {
    static COPIES: OnceLock<Mutex<HashMap<(String, String), &'static ProviderEntry>>> = OnceLock::new();
    let mut map = COPIES.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    map.entry((row.slug.clone(), url.clone()))
        .or_insert_with(|| {
            let mut copy = row.clone();
            if let Some(d) = copy.direct.as_mut() {
                d.base_url = url;
            }
            Box::leak(Box::new(copy))
        })
}

pub(crate) fn load_custom(store: &mlc_store::Store) -> Vec<CustomProviderConfig> {
    match store.get_setting(CUSTOM_PROVIDERS_SETTING) {
        Ok(Some(v)) => serde_json::from_value(v).unwrap_or_else(|e| {
            tracing::warn!("setting {CUSTOM_PROVIDERS_SETTING} is invalid: {e}");
            Vec::new()
        }),
        _ => Vec::new(),
    }
}

/// Rebuild the backend map (after `providers.custom`, a key or a base URL changed).
pub(crate) fn reload_backends(core: &Core) {
    install_shell_key_policy(&core.auth, &core.store);
    crate::google::install_settings(&core.auth, &core.store);
    let custom = load_custom(&core.store);
    let base_url = |slug: &str| match core.store.get_setting(&base_url_setting(slug)) {
        Ok(Some(serde_json::Value::String(s))) => Some(s),
        _ => None,
    };
    let src = Sources { rows: mlc_protocol::providers::catalog(), env: &env_var, home: core.auth.shell_home(), base_url: &base_url };
    let map = build_backends_with(&core.cfg, &core.auth, &custom, &src);
    *core.backends.write() = map;
    // Effort clamping reads the model list: keys, base URLs and the catalog all change it.
    crate::tuning::forget_models(core);
}

pub(crate) fn auth_status(core: &Core) -> Vec<AuthStatus> {
    let mut out = core.auth.status();
    // A catalog provider that has an auth config from the start says where its key comes from, never "signed out"
    // while it is being used with a key found in the environment or a shell file.
    for s in &mut out {
        if matches!(s.provider, ProviderId::OpenRouter | ProviderId::Hosted(_)) {
            s.state = keyed_state(core, &s.provider);
        }
    }
    let detail = match claude_backend(&core.cfg).binary() {
        Some(p) => format!("Uses your own `claude` login ({}). Run `claude` in a terminal to sign in.", p.display()),
        None => "The `claude` CLI was not found. Install Claude Code and sign in with `claude`.".to_string(),
    };
    out.push(AuthStatus { provider: ProviderId::ClaudeCode, state: AuthState::External { detail } });
    // The Google sign-in is listed whether or not it is there: signed in as "you@x · project p", signed out, or what
    // is wrong with the file or the project (gemini.md §5).
    let google = crate::google::provider();
    out.retain(|s| s.provider != google);
    out.push(core.auth.status_of(&google));
    // The ADK agent row: signed in once the sign-in and the runtime are both there, else what to do (gemini.md §9).
    let adk = crate::adk::provider();
    out.retain(|s| s.provider != adk);
    out.push(AuthStatus { provider: adk, state: crate::adk::auth_state(&core.cfg, &core.auth) });
    let grok = crate::grok::provider();
    out.retain(|s| s.provider != grok);
    out.push(AuthStatus { provider: grok, state: crate::grok::auth_state() });
    let mut extra: Vec<ProviderId> = core
        .backends
        .read()
        .keys()
        .filter(|p| **p != ProviderId::ClaudeCode && !out.iter().any(|s| &s.provider == *p))
        .cloned()
        .collect();
    extra.sort_by_key(|p| p.to_string());
    for p in extra {
        // The gateway and the catalog providers run on a key: say whether there is one (a stored slot, the environment, a
        // shell file), never "no sign-in needed". OpenRouter's backend always exists, its key config only after a key
        // request of this daemon's lifetime, so without this a fresh or restarted daemon called it ready to use.
        let state = match &p {
            ProviderId::OpenRouter | ProviderId::Hosted(_) => keyed_state(core, &p),
            _ => AuthState::External { detail: "Built-in backend: no sign-in needed.".into() },
        };
        out.push(AuthStatus { provider: p, state });
    }
    out
}

/// A stored key is a sign-in. A key that sits in the environment or a shell file and is switched on is used but is not
/// one: say where it comes from instead of "signed in".
fn keyed_state(core: &Core, p: &ProviderId) -> AuthState {
    let state = core.auth.status_of(p).state;
    if state != AuthState::SignedOut {
        return state;
    }
    let found = core.auth.key_slots(p).slots.into_iter().find_map(|s| match s.source {
        KeySource::Env { var } => Some(format!("${var}")),
        KeySource::ShellRc { var, file } => Some(format!("${var} in {file}")),
        KeySource::Stored => None,
    });
    match found {
        Some(from) => AuthState::External { detail: format!("Uses the key found in {from} (a key found there is not a sign-in).") },
        None => AuthState::SignedOut,
    }
}

fn fallback_models(p: &ProviderId) -> Vec<ModelInfo> {
    match p {
        ProviderId::OpenAi => mlc_providers::models::openai_models(),
        ProviderId::Xai => mlc_providers::models::xai_models(),
        ProviderId::ClaudeCode => ClaudeCodeBackend::model_list(),
        ProviderId::OpenRouter => openrouter_models(),
        p if p.is_grok_cli() => mlc_grok::known_models(),
        // A provider whose `/models` failed (or timed out) shows no models rather than an error.
        ProviderId::Custom(_) | ProviderId::Hosted(_) => Vec::new(),
    }
}

/// OpenRouter's models from the freshest catalog (the daemon refreshes it, `crate::catalog`), nothing hidden:
/// the owner allows Anthropic's models through the gateway too. Only models that produce text can drive an agent.
pub(crate) fn openrouter_models() -> Vec<ModelInfo> { mlc_providers::catalog::openrouter_models() }

pub(crate) async fn list_models(core: &Core, provider: Option<ProviderId>) -> Vec<ModelInfo> {
    let backends: Vec<(ProviderId, Backend)> = core
        .backends
        .read()
        .iter()
        .filter(|(p, _)| provider.as_ref().is_none_or(|want| want == *p))
        .map(|(p, b)| (p.clone(), b.clone()))
        .collect();
    merge_models(backends).await
}

/// What the guardrail resolver assumes for every Claude Code model (it has no table row of its own).
const CLAUDE_CODE_INTELLIGENCE: f32 = 60.0;

/// A model the provider lists without a score still gets the one the guardrails use, so `mlc models --detail`
/// and the pickers show it instead of "?". A score the backend or the catalog already gave is kept.
fn fill_intelligence(m: &mut ModelInfo) {
    if m.caps.intelligence.is_some() {
        return;
    }
    m.caps.intelligence = if m.provider == ProviderId::ClaudeCode {
        Some(CLAUDE_CODE_INTELLIGENCE)
    } else {
        let price = m.caps.price.as_ref().and_then(|p| p.input);
        mlc_providers::intelligence::of(&m.id, price, m.caps.open_weight)
    };
}

async fn merge_models(mut backends: Vec<(ProviderId, Backend)>) -> Vec<ModelInfo> {
    backends.sort_by_key(|(p, _)| p.to_string());
    let futs = backends.into_iter().map(|(p, b)| async move {
        // The gateway's list is the catalog, not a request: it must not depend on the backend's own idea of it.
        if p == ProviderId::OpenRouter {
            return openrouter_models();
        }
        let r = match &b {
            Backend::Chat(c) => tokio::time::timeout(Duration::from_secs(5), c.models()).await,
            Backend::Agent(a) => tokio::time::timeout(Duration::from_secs(5), a.models()).await,
        };
        match r {
            Ok(Ok(m)) if !m.is_empty() => m,
            _ => fallback_models(&p),
        }
    });
    let mut all: Vec<ModelInfo> = futures::future::join_all(futs).await.into_iter().flatten().collect();
    for m in &mut all {
        fill_intelligence(m);
        // Malachite's capability table (capabilities §3): applied here once, so every list carries the same facts.
        mlc_providers::apply_overrides(m);
    }
    all.sort_by_cached_key(|m| (m.provider.to_string(), m.display_name.to_lowercase(), m.id.clone()));
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream::BoxStream;
    use mlc_auth::MemoryTokenStore;
    use mlc_llm::{ChatBackend, ChatEvent, ChatRequest, LlmError, LlmResult};
    use mlc_protocol::providers::{ApiStyle, AuthStyle, DirectApi, ProviderKind, ReasoningDialect};

    fn auth() -> AuthManager { AuthManager::new(vec![ProviderAuthConfig::openai(), ProviderAuthConfig::xai()], Arc::new(MemoryTokenStore::new())) }

    fn row(slug: &str, kind: ProviderKind, key_env: &str, direct: bool, api: ApiStyle) -> ProviderEntry {
        ProviderEntry {
            slug: slug.into(),
            name: slug.into(),
            kind,
            key_env: vec![key_env.into()],
            direct: direct.then(|| DirectApi {
                base_url: format!("https://api.{slug}.example/v1"),
                api,
                auth: AuthStyle::Bearer,
                models_path: Some("/models".into()),
                chat_path: None,
                dialect: ReasoningDialect::None,
                headers: vec![],
                docs_url: None,
                notes: None,
            }),
            ..ProviderEntry::default()
        }
    }

    fn rows() -> &'static [ProviderEntry] {
        Box::leak(
            vec![
                row("keyed-oai", ProviderKind::Chat, "N2_KEYED_OAI_KEY", true, ApiStyle::OpenAiChat),
                row("keyed-anth", ProviderKind::Chat, "N2_KEYED_ANTH_KEY", true, ApiStyle::AnthropicMessages),
                row("no-key", ProviderKind::Chat, "N2_NO_KEY", true, ApiStyle::OpenAiChat),
                row("only-via-or", ProviderKind::Chat, "N2_ONLY_VIA_OR_KEY", false, ApiStyle::OpenAiChat),
                row("images", ProviderKind::Media, "N2_IMAGES_KEY", true, ApiStyle::OpenAiChat),
                // Built-ins that a catalog row must never replace.
                row("x-ai", ProviderKind::Chat, "N2_XAI_KEY", true, ApiStyle::OpenAiChat),
                row("openrouter", ProviderKind::Gateway, "N2_OR_KEY", true, ApiStyle::OpenAiChat),
            ]
            .into_boxed_slice(),
        )
    }

    fn build(env: &'static [(&'static str, &'static str)], base: Option<(&'static str, &'static str)>) -> (HashMap<ProviderId, Backend>, AuthManager) {
        let a = auth();
        // The person switched every provider's key on: these tests are about what the registry does with a key.
        a.set_shell_key_policy(Arc::new(|_| Some(true)));
        let cfg = DaemonConfig::with_data_dir(std::env::temp_dir().join("mlc-n2-unused"));
        let env_fn = |n: &str| env.iter().find(|(k, _)| *k == n).map(|(_, v)| v.to_string());
        let base_fn = |slug: &str| base.filter(|(s, _)| *s == slug).map(|(_, u)| u.to_string());
        let src = Sources { rows: rows(), env: &env_fn, home: None, base_url: &base_fn };
        (build_backends_with(&cfg, &a, &[], &src), a)
    }

    #[test]
    fn a_catalog_provider_gets_a_backend_only_with_a_key_and_its_own_chat_api() {
        let (map, a) = build(&[("N2_KEYED_OAI_KEY", "k1"), ("N2_KEYED_ANTH_KEY", "k2"), ("N2_IMAGES_KEY", "k3"), ("N2_ONLY_VIA_OR_KEY", "k4"), ("N2_XAI_KEY", "k5"), ("N2_OR_KEY", "k6")], None);
        let hosted = |s: &str| map.contains_key(&ProviderId::Hosted(s.into()));
        assert!(hosted("keyed-oai") && hosted("keyed-anth"));
        assert!(!hosted("no-key"), "no key, no backend");
        assert!(!hosted("only-via-or"), "a provider without its own API is reached through OpenRouter");
        assert!(!hosted("images"), "media providers have no agent models");
        // xAI and OpenRouter keep their own backends: the catalog rows must not take their place.
        assert!(!map.contains_key(&ProviderId::Hosted("x-ai".into())) && !map.contains_key(&ProviderId::Hosted("openrouter".into())));
        assert!(map.contains_key(&ProviderId::Xai) && map.contains_key(&ProviderId::OpenRouter) && map.contains_key(&ProviderId::ClaudeCode));
        // The key variable is registered with the auth manager so credentials resolve for the backend.
        let cfg = a.config(&ProviderId::Hosted("keyed-oai".into())).expect("auth config");
        assert_eq!(cfg.api_key_env.as_deref(), Some("N2_KEYED_OAI_KEY"));
        assert!(a.config(&ProviderId::Hosted("no-key".into())).is_none());
    }

    #[test]
    fn a_key_that_merely_sits_in_the_environment_is_not_used_unless_switched_on() {
        let a = auth();
        let cfg = DaemonConfig::with_data_dir(std::env::temp_dir().join("mlc-n2-unused"));
        let env_fn = |n: &str| (n == "N2_KEYED_OAI_KEY" || n == "N2_OR_KEY").then(|| "k".to_string());
        let src = Sources { rows: rows(), env: &env_fn, home: None, base_url: &|_| None };
        let hosted = ProviderId::Hosted("keyed-oai".into());
        // No switch: no backend and no auth config.
        let map = build_backends_with(&cfg, &a, &[], &src);
        assert!(!map.contains_key(&hosted));
        assert!(a.config(&hosted).is_none(), "a disabled detected key registers nothing");
        // The person switches it on.
        a.set_shell_key_policy(Arc::new(|n| (n == "keyed-oai").then_some(true)));
        assert!(build_backends_with(&cfg, &a, &[], &src).contains_key(&hosted));
        assert!(a.config(&hosted).is_some());
        // A sandbox daemon does not look at the environment at all, switched on or not.
        a.set_process_env_keys(false);
        assert!(!build_backends_with(&cfg, &a, &[], &src).contains_key(&hosted));
    }

    /// An auth manager whose Google sign-in reads only `adc` (a fake file) and never the machine's own.
    fn google_auth(adc: Option<&std::path::Path>) -> AuthManager {
        let a = auth();
        let adc = adc.map(|p| p.display().to_string());
        a.google_adc().set_env(Some(Arc::new(move |k: &str| match k {
            "MLC_HOME" => Some("/nonexistent/mlc-test-home".into()),
            "MLC_GOOGLE_ADC" => adc.clone(),
            _ => None,
        })));
        a
    }

    #[test]
    fn the_google_sign_in_registers_its_backend_only_while_signed_in() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("adc.json");
        std::fs::write(&file, r#"{"type":"authorized_user","client_id":"cid","client_secret":"fake-secret","refresh_token":"fake-refresh","quota_project_id":"fake-project-1"}"#).unwrap();
        let cfg = DaemonConfig::with_data_dir(dir.path().join("h"));
        let src = |a: &AuthManager| build_backends_with(&cfg, a, &[], &Sources { rows: mlc_protocol::providers::catalog(), env: &|_| None, home: None, base_url: &|_| None });
        let cloud = crate::google::provider();
        let adk = ProviderId::Hosted(mlc_protocol::providers::GOOGLE_ADK.into());

        let signed_in = google_auth(Some(&file));
        assert!(crate::google::signed_in(&signed_in));
        let map = src(&signed_in);
        assert!(matches!(map.get(&cloud), Some(Backend::Chat(_))), "signed in: Gemini on Vertex AI");
        assert!(matches!(map.get(&adk), Some(Backend::Agent(_))), "the ADK agent row is an agent backend, not a chat one");
        assert!(signed_in.config(&cloud).is_none(), "no key config for a sign-in");

        // No file at all (a sandbox without the override): signed out, no backend.
        let out = google_auth(None);
        assert_eq!(out.google_adc().status(), AuthState::SignedOut);
        assert!(!src(&out).contains_key(&cloud));
        // A file that is not a user sign-in: an error, no backend.
        let sa = dir.path().join("sa.json");
        std::fs::write(&sa, r#"{"type":"service_account","client_email":"x@y","private_key":"k"}"#).unwrap();
        let bad = google_auth(Some(&sa));
        assert!(matches!(bad.google_adc().status(), AuthState::Error { .. }));
        assert!(!src(&bad).contains_key(&cloud));
    }

    #[test]
    fn a_blank_variable_is_not_a_key() {
        let (map, _) = build(&[("N2_KEYED_OAI_KEY", "  \n")], None);
        assert!(!map.contains_key(&ProviderId::Hosted("keyed-oai".into())));
    }

    #[test]
    fn rebuilding_with_a_base_url_override_does_not_leak_a_copy_each_time() {
        for _ in 0..3 {
            let (map, _) = build(&[("N2_KEYED_OAI_KEY", "k")], Some(("keyed-oai", "https://proxy.example/v1/")));
            assert!(map.contains_key(&ProviderId::Hosted("keyed-oai".into())));
        }
        let copies = with_base_url(&rows()[0], "https://proxy.example/v1".into());
        let again = with_base_url(&rows()[0], "https://proxy.example/v1".into());
        assert!(std::ptr::eq(copies, again));
        assert_eq!(copies.direct.as_ref().map(|d| d.base_url.as_str()), Some("https://proxy.example/v1"));
    }

    #[test]
    fn a_base_url_override_never_sends_a_key_over_plain_http_to_another_machine() {
        for ok in ["https://proxy.example/v1", "https://proxy.example/v1/", "http://localhost:11434/v1", "http://127.0.0.1:8080", "http://[::1]:8080/v1"] {
            assert!(accepted_base_url(ok).is_some(), "{ok}");
        }
        for bad in [
            "http://proxy.example/v1",
            "http://localhost.evil.example/v1",
            "http://127.0.0.1.evil.example/",
            "http://localhost@evil.example/v1",
            "http://evil.example#@localhost/",
            "ftp://localhost/",
            "https://",
            "https:///x",
            "https://a b.example",
            "",
            "javascript:alert(1)",
        ] {
            assert!(accepted_base_url(bad).is_none(), "{bad}");
        }
    }

    /// `None`: its `/models` answer fails.
    struct Fixed(ProviderId, Option<Vec<ModelInfo>>);

    #[async_trait::async_trait]
    impl ChatBackend for Fixed {
        fn provider(&self) -> ProviderId { self.0.clone() }
        async fn models(&self) -> LlmResult<Vec<ModelInfo>> { self.1.clone().ok_or_else(|| LlmError::Other("HTTP 503".into())) }
        async fn stream(&self, _r: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> { Err(LlmError::Other("unused".into())) }
    }

    fn info(p: &ProviderId, id: &str, name: &str) -> ModelInfo {
        ModelInfo { provider: p.clone(), id: id.into(), display_name: name.into(), context_window: 1, supports_reasoning: false, caps: Default::default() }
    }

    #[tokio::test]
    async fn openrouter_lists_its_catalog_including_anthropic_and_a_failing_provider_is_just_empty() {
        let _turn = crate::catalog::test_support::SERIAL.lock().await;
        let hosted = ProviderId::Hosted("keyed-oai".into());
        let broken = ProviderId::Hosted("broken".into());
        let backends = vec![
            (ProviderId::OpenRouter, Backend::Chat(Arc::new(mlc_providers::OpenRouterChat::new(auth())))),
            (hosted.clone(), Backend::Chat(Arc::new(Fixed(hosted.clone(), Some(vec![info(&hosted, "z", "Zed"), info(&hosted, "a", "alpha")]))))),
            (broken.clone(), Backend::Chat(Arc::new(Fixed(broken.clone(), None)))),
        ];
        let all = merge_models(backends).await;
        let or: Vec<&ModelInfo> = all.iter().filter(|m| m.provider == ProviderId::OpenRouter).collect();
        assert_eq!(or.len(), openrouter_models().len());
        assert!(or.iter().any(|m| m.id.starts_with("anthropic/")), "nothing is hidden from the gateway's list");
        assert!(all.iter().all(|m| m.provider != broken), "a failing /models answer is an empty list, not an error");
        // Sorted by provider, then name (case-insensitively).
        let keys: Vec<(String, String)> = all.iter().map(|m| (m.provider.to_string(), m.display_name.to_lowercase())).collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
        let own: Vec<&str> = all.iter().filter(|m| m.provider == hosted).map(|m| m.id.as_str()).collect();
        assert_eq!(own, ["a", "z"]);
    }

    #[tokio::test]
    async fn every_list_carries_malachites_capability_table_and_keeps_what_the_provider_said() {
        use mlc_protocol::capability::{Capability, FactSource, NativeFact};
        let vertex = ProviderId::Hosted("google-vertex".into());
        let mut said = info(&vertex, "gemini-3.8-flash", "Gemini 3.8 Flash");
        said.caps.native.set(Capability::StructuredOutput, NativeFact::no(FactSource::ProviderApi));
        let listed = vec![info(&vertex, "gemini-3.5-flash", "Gemini 3.5 Flash"), said, info(&vertex, "imagen-9", "Imagen 9")];
        let all = merge_models(vec![(vertex.clone(), Backend::Chat(Arc::new(Fixed(vertex.clone(), Some(listed)))))]).await;
        let fact = |id: &str| all.iter().find(|m| m.id == id).unwrap().caps.native.get(Capability::StructuredOutput).cloned();
        assert_eq!(fact("gemini-3.5-flash").map(|f| (f.has, f.source)), Some((true, FactSource::Override)));
        assert_eq!(fact("gemini-3.8-flash").map(|f| (f.has, f.source)), Some((false, FactSource::ProviderApi)), "the provider's own answer stays");
        assert_eq!(fact("imagen-9"), None);
    }
}
