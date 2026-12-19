//! Backend registry (provider → `mlc_llm::Backend`), auth status and model lists.

use crate::config::DaemonConfig;
use crate::core::Core;
use mlc_auth::AuthManager;
use mlc_claude_code::ClaudeCodeBackend;
use mlc_llm::{Backend, mock::ScriptedChat};
use mlc_protocol::*;
use mlc_providers::CustomProviderConfig;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// Setting key holding `Vec<CustomProviderConfig>` (OpenAI-compatible endpoints).
pub const CUSTOM_PROVIDERS_SETTING: &str = "providers.custom";
/// `SetSetting { key: "auth.api_key.<provider>", value: "<key>" }` stores an
/// API key through the auth manager (never in the settings table).
pub const API_KEY_SETTING_PREFIX: &str = "auth.api_key.";

pub(crate) fn mock_provider() -> ProviderId { ProviderId::Custom("mock".into()) }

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
    b.sandbox(cfg.sandbox && mlc_policy::sandbox::sandbox_available() && std::env::var("MLC_CLAUDE_SANDBOX").map(|v| v != "0").unwrap_or(true))
        .deny_paths(deny)
        .deny_sockets(vec![cfg.socket.clone()])
}

pub(crate) fn build_backends(cfg: &DaemonConfig, auth: &AuthManager, custom: &[CustomProviderConfig]) -> HashMap<ProviderId, Backend> {
    let mut map = HashMap::new();
    for b in mlc_providers::registry_with_custom(auth, custom) {
        map.insert(b.provider(), b);
    }
    map.insert(ProviderId::ClaudeCode, Backend::Agent(Arc::new(claude_backend(cfg))));
    map.insert(mock_provider(), Backend::Chat(Arc::new(ScriptedChat::echo())));
    for b in &cfg.extra_backends {
        map.insert(b.provider(), b.clone());
    }
    map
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

/// Rebuild the backend map (after `providers.custom` changed).
pub(crate) fn reload_backends(core: &Core) {
    let custom = load_custom(&core.store);
    let map = build_backends(&core.cfg, &core.auth, &custom);
    *core.backends.write() = map;
}

pub(crate) fn auth_status(core: &Core) -> Vec<AuthStatus> {
    let mut out = core.auth.status();
    let detail = match claude_backend(&core.cfg).binary() {
        Some(p) => format!("Uses your own `claude` login ({}). Run `claude` in a terminal to sign in.", p.display()),
        None => "The `claude` CLI was not found. Install Claude Code and sign in with `claude`.".to_string(),
    };
    out.push(AuthStatus { provider: ProviderId::ClaudeCode, state: AuthState::External { detail } });
    let mut extra: Vec<ProviderId> = core
        .backends
        .read()
        .keys()
        .filter(|p| **p != ProviderId::ClaudeCode && !out.iter().any(|s| &s.provider == *p))
        .cloned()
        .collect();
    extra.sort_by_key(|p| p.to_string());
    for p in extra {
        out.push(AuthStatus { provider: p, state: AuthState::External { detail: "Built-in backend: no sign-in needed.".into() } });
    }
    out
}

fn fallback_models(p: &ProviderId) -> Vec<ModelInfo> {
    match p {
        ProviderId::OpenAi => mlc_providers::models::openai_models(),
        ProviderId::Xai => mlc_providers::models::xai_models(),
        ProviderId::ClaudeCode => ClaudeCodeBackend::model_list(),
        ProviderId::Custom(_) | ProviderId::OpenRouter | ProviderId::Hosted(_) => Vec::new(),
    }
}

pub(crate) async fn list_models(core: &Core, provider: Option<ProviderId>) -> Vec<ModelInfo> {
    let mut backends: Vec<(ProviderId, Backend)> = core
        .backends
        .read()
        .iter()
        .filter(|(p, _)| provider.as_ref().is_none_or(|want| want == *p))
        .map(|(p, b)| (p.clone(), b.clone()))
        .collect();
    backends.sort_by_key(|(p, _)| p.to_string());
    let futs = backends.into_iter().map(|(p, b)| async move {
        let r = match &b {
            Backend::Chat(c) => tokio::time::timeout(Duration::from_secs(5), c.models()).await,
            Backend::Agent(a) => tokio::time::timeout(Duration::from_secs(5), a.models()).await,
        };
        match r {
            Ok(Ok(m)) if !m.is_empty() => m,
            _ => fallback_models(&p),
        }
    });
    futures::future::join_all(futs).await.into_iter().flatten().collect()
}
