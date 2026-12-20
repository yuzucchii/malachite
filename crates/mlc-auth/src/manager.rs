//! [`AuthManager`]: per-provider credentials with automatic, single-flight refresh.

use crate::oauth::{self, BoxFut, CancelHandle, OAuthConfig};
use crate::store::{TokenSet, TokenStore};
use crate::{AuthError, consts};
use mlc_protocol::{AuthState, AuthStatus, ProviderId};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// How a provider authenticates.
#[derive(Clone, Debug)]
pub struct ProviderAuthConfig {
    pub provider: ProviderId,
    /// Subscription OAuth, if the provider has one.
    pub oauth: Option<OAuthConfig>,
    /// Env var holding an API key, used when nothing is stored (fallback).
    pub api_key_env: Option<String>,
}

impl ProviderAuthConfig {
    /// ChatGPT subscription (OAuth only).
    pub fn openai() -> Self { Self { provider: ProviderId::OpenAi, oauth: Some(oauth::openai_config()), api_key_env: None } }

    /// xAI: API key (stored via `set_api_key`, else `XAI_API_KEY`).
    pub fn xai() -> Self { Self { provider: ProviderId::Xai, oauth: None, api_key_env: Some(consts::xai::API_KEY_ENV.into()) } }

    /// Any provider that only uses API keys.
    pub fn api_key_only(provider: ProviderId, env: Option<&str>) -> Self { Self { provider, oauth: None, api_key_env: env.map(str::to_string) } }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialKind {
    /// OAuth access token (subscription).
    OAuth,
    /// API key stored with `set_api_key`.
    ApiKey,
    /// API key from the provider's env var (only when that detected key is switched on, see [`crate::keys`]).
    EnvApiKey,
    /// API key found as a literal `export` line in one of the user's shell files (never stored by Malachite; only
    /// when that detected key is switched on).
    ShellKey,
}

/// What a provider needs to authenticate one request.
#[derive(Clone, PartialEq, Eq)]
pub struct Credential {
    /// Bearer token (OAuth access token or API key).
    pub token: String,
    pub account_id: Option<String>,
    pub kind: CredentialKind,
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credential").field("token", &"<redacted>").field("account_id", &self.account_id).field("kind", &self.kind).finish()
    }
}

/// A login waiting for the browser. Spawn `fut`; it resolves to the new status
/// once tokens are saved (emit `Event::AuthChanged` with it).
pub struct PendingLogin {
    pub provider: ProviderId,
    pub url: String,
    pub fut: BoxFut<Result<AuthStatus, AuthError>>,
    pub cancel: CancelHandle,
}

pub(crate) struct Inner {
    pub(crate) configs: Mutex<HashMap<ProviderId, ProviderAuthConfig>>,
    pub(crate) order: Mutex<Vec<ProviderId>>,
    pub(crate) store: Arc<dyn TokenStore>,
    pub(crate) http: reqwest::Client,
    pub(crate) skew_ms: u64,
    /// `None` = known absent; missing key = not loaded yet.
    pub(crate) cache: Mutex<HashMap<ProviderId, Option<TokenSet>>>,
    pub(crate) flights: Mutex<HashMap<ProviderId, Arc<tokio::sync::Mutex<()>>>>,
    pub(crate) logins: Mutex<HashMap<ProviderId, CancelHandle>>,
    pub(crate) errors: Mutex<HashMap<ProviderId, String>>,
    /// Named key slots, the active slot and the shell-file detection (see [`crate::keys`]).
    pub(crate) keys: crate::keys::KeyBook,
    /// The Google ADC sign-in of `hosted:google-cloud` (see [`crate::google_adc`]).
    pub(crate) google: crate::google_adc::Shared,
}

/// Cheap to clone; share one per process.
#[derive(Clone)]
pub struct AuthManager {
    pub(crate) inner: Arc<Inner>,
}

impl AuthManager {
    pub fn new(configs: Vec<ProviderAuthConfig>, store: Arc<dyn TokenStore>) -> Self {
        Self::with_options(configs, store, oauth::http_client(), consts::REFRESH_SKEW_MS)
    }

    /// Full control (tests use a custom skew / client).
    pub fn with_options(configs: Vec<ProviderAuthConfig>, store: Arc<dyn TokenStore>, http: reqwest::Client, refresh_skew_ms: u64) -> Self {
        let order = configs.iter().map(|c| c.provider.clone()).collect();
        let keys = crate::keys::KeyBook::new(store.keys_dir());
        let configs = configs.into_iter().map(|c| (c.provider.clone(), c)).collect();
        Self {
            inner: Arc::new(Inner {
                configs: Mutex::new(configs),
                order: Mutex::new(order),
                store,
                http,
                skew_ms: refresh_skew_ms,
                cache: Mutex::new(HashMap::new()),
                flights: Mutex::new(HashMap::new()),
                logins: Mutex::new(HashMap::new()),
                errors: Mutex::new(HashMap::new()),
                keys,
                google: crate::google_adc::Shared::new(),
            }),
        }
    }

    /// OpenAI + xAI with [`crate::default_store`].
    pub fn with_defaults() -> Self { Self::new(vec![ProviderAuthConfig::openai(), ProviderAuthConfig::xai()], crate::store::default_store()) }

    /// Adds or replaces a provider config (e.g. a user-defined custom provider).
    pub fn add_config(&self, cfg: ProviderAuthConfig) {
        let p = cfg.provider.clone();
        let mut order = self.inner.order.lock().unwrap();
        if !order.contains(&p) {
            order.push(p.clone());
        }
        self.inner.configs.lock().unwrap().insert(p, cfg);
    }

    pub fn providers(&self) -> Vec<ProviderId> { self.inner.order.lock().unwrap().clone() }

    pub fn config(&self, provider: &ProviderId) -> Option<ProviderAuthConfig> { self.inner.configs.lock().unwrap().get(provider).cloned() }

    pub fn store(&self) -> &Arc<dyn TokenStore> { &self.inner.store }

    pub(crate) fn cached(&self, provider: &ProviderId) -> Result<Option<TokenSet>, AuthError> {
        if let Some(t) = self.inner.cache.lock().unwrap().get(provider) {
            return Ok(t.clone());
        }
        let t = self.inner.store.load(provider)?;
        self.inner.cache.lock().unwrap().insert(provider.clone(), t.clone());
        Ok(t)
    }

    pub(crate) fn put(&self, provider: &ProviderId, tokens: Option<TokenSet>) -> Result<(), AuthError> {
        match &tokens {
            Some(t) => self.inner.store.save(provider, t)?,
            None => self.inner.store.delete(provider)?,
        }
        self.inner.cache.lock().unwrap().insert(provider.clone(), tokens);
        Ok(())
    }

    /// Saves tokens for a provider (import, tests).
    pub fn store_tokens(&self, provider: &ProviderId, tokens: TokenSet) -> Result<(), AuthError> {
        self.inner.errors.lock().unwrap().remove(provider);
        self.put(provider, Some(tokens))
    }

    /// Drops the in-memory cache so the next call re-reads the store.
    pub fn reload(&self) {
        self.inner.cache.lock().unwrap().clear();
        self.inner.keys.forget_shell_scan();
    }

    /// Status of every configured provider, in configuration order.
    pub fn status(&self) -> Vec<AuthStatus> { self.providers().iter().map(|p| self.status_of(p)).collect() }

    /// Signed in means a stored key or an OAuth sign-in. A key in the environment or in a shell file is not a
    /// sign-in, switched on or not: the provider stays signed out, with no account text.
    pub fn status_of(&self, provider: &ProviderId) -> AuthStatus {
        if crate::google_adc::is_google_cloud(provider) {
            return AuthStatus { provider: provider.clone(), state: self.google_adc().status() };
        }
        let state = (|| {
            if let Some(msg) = self.inner.errors.lock().unwrap().get(provider) {
                return AuthState::Error { message: msg.clone() };
            }
            match self.cached(provider) {
                Err(e) => AuthState::Error { message: e.to_string() },
                Ok(Some(t)) if t.is_api_key() => AuthState::SignedIn { account: Some("API key".into()), expires_ms: None },
                Ok(Some(t)) => AuthState::SignedIn {
                    account: t.email().map(str::to_string).or_else(|| t.account_id.clone()),
                    expires_ms: t.expires_at_ms,
                },
                Ok(None) => match self.key_status(provider) {
                    Some(account) => AuthState::SignedIn { account: Some(account), expires_ms: None },
                    None => AuthState::SignedOut,
                },
            }
        })();
        AuthStatus { provider: provider.clone(), state }
    }

    /// Starts the OAuth flow. A previous unfinished login for the same provider is cancelled.
    pub async fn login(&self, provider: &ProviderId) -> Result<PendingLogin, AuthError> {
        let cfg = self.config(provider).ok_or_else(|| AuthError::NotConfigured(provider.clone()))?;
        let Some(oauth_cfg) = cfg.oauth.clone() else {
            return Err(AuthError::NoOAuth {
                provider: provider.clone(),
                hint: match &cfg.api_key_env {
                    Some(v) => format!("set an API key with `set_api_key` or the {v} environment variable"),
                    None => "set an API key with `set_api_key`".into(),
                },
            });
        };
        let prev = self.inner.logins.lock().unwrap().remove(provider);
        if let Some(prev) = prev {
            prev.cancel();
            // Give the aborted task a moment to release the port.
            tokio::task::yield_now().await;
        }
        let mut flow = None;
        let mut last = None;
        for _ in 0..10 {
            match oauth::begin_login_with(&oauth_cfg, self.inner.http.clone(), std::time::Duration::from_secs(consts::LOGIN_TIMEOUT_SECS)).await {
                Ok(f) => {
                    flow = Some(f);
                    break;
                }
                Err(e @ AuthError::Io(_)) => {
                    last = Some(e);
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                Err(e) => return Err(e),
            }
        }
        let flow = match flow {
            Some(f) => f,
            None => return Err(last.unwrap_or(AuthError::Other("login failed".into()))),
        };
        self.inner.logins.lock().unwrap().insert(provider.clone(), flow.cancel.clone());
        let this = self.clone();
        let p = provider.clone();
        let inner_fut = flow.fut;
        let fut: BoxFut<Result<AuthStatus, AuthError>> = Box::pin(async move {
            let res = inner_fut.await;
            this.inner.logins.lock().unwrap().remove(&p);
            let tokens = res?;
            this.store_tokens(&p, tokens)?;
            Ok(this.status_of(&p))
        });
        Ok(PendingLogin { provider: provider.clone(), url: flow.url, fut, cancel: flow.cancel })
    }

    /// Forgets stored credentials (OAuth tokens and stored API keys) and cancels a pending login.
    pub fn logout(&self, provider: &ProviderId) -> Result<AuthStatus, AuthError> {
        if let Some(prev) = self.inner.logins.lock().unwrap().remove(provider) {
            prev.cancel();
        }
        self.inner.errors.lock().unwrap().remove(provider);
        self.put(provider, None)?;
        // Signed out means no stored key is left: the named slots go with the legacy one.
        self.inner.keys.remove_all(provider)?;
        Ok(self.status_of(provider))
    }

    /// Stores an API key for providers without subscription OAuth (xAI, custom) in slot `default`
    /// (the first key of a provider also becomes its active one). An empty key removes that slot.
    pub fn set_api_key(&self, provider: &ProviderId, key: &str) -> Result<AuthStatus, AuthError> {
        if key.trim().is_empty() {
            self.reject_oauth(provider)?;
            self.remove_key(provider, mlc_protocol::keys::DEFAULT_KEY)?;
        } else {
            self.set_key(provider, Some(mlc_protocol::keys::DEFAULT_KEY), None, key, false)?;
        }
        Ok(self.status_of(provider))
    }

    /// Providers with a subscription sign-in take no API keys.
    pub(crate) fn reject_oauth(&self, provider: &ProviderId) -> Result<(), AuthError> {
        if crate::google_adc::is_google_cloud(provider) {
            return Err(AuthError::Config(crate::google_adc::SET_KEY_REFUSED.into()));
        }
        match self.config(provider) {
            Some(cfg) if cfg.oauth.is_some() => Err(AuthError::Config(format!("{provider} uses subscription sign-in; API keys are not accepted"))),
            _ => Ok(()),
        }
    }

    /// A valid bearer token for `provider`, refreshing it if it expires soon.
    pub async fn access_token(&self, provider: &ProviderId) -> Result<String, AuthError> { Ok(self.credential(provider).await?.token) }

    fn flight(&self, provider: &ProviderId) -> Arc<tokio::sync::Mutex<()>> {
        self.inner.flights.lock().unwrap().entry(provider.clone()).or_default().clone()
    }

    /// `hosted:google-cloud` as a plain [`Credential`]: the access token, the project as the account id.
    pub(crate) fn google_credential(g: crate::google_adc::GoogleCredential) -> Credential {
        Credential { token: g.token, account_id: Some(g.project), kind: CredentialKind::OAuth }
    }

    fn to_credential(t: &TokenSet) -> Credential {
        Credential {
            token: t.access_token.clone(),
            account_id: t.account_id.clone(),
            kind: if t.is_api_key() { CredentialKind::ApiKey } else { CredentialKind::OAuth },
        }
    }

    /// Token + account id of the active key (or the sign-in). OAuth tokens are refreshed
    /// [`consts::REFRESH_SKEW_MS`] before expiry; concurrent callers share one refresh per provider.
    pub async fn credential(&self, provider: &ProviderId) -> Result<Credential, AuthError> { self.credential_slot(provider, None).await }

    /// The stored subscription tokens of `provider`, refreshed when they expire soon.
    pub(crate) async fn oauth_credential(&self, provider: &ProviderId) -> Result<Credential, AuthError> {
        let tokens = self.cached(provider)?.ok_or_else(|| AuthError::NotSignedIn(provider.clone()))?;
        if tokens.is_api_key() || !tokens.needs_refresh(mlc_protocol::now_ms(), self.inner.skew_ms) {
            return Ok(Self::to_credential(&tokens));
        }
        self.refresh_locked(provider, None).await
    }

    /// Refreshes after the server rejected `rejected_token` (HTTP 401). If another
    /// caller already replaced that token, the current one is returned without a
    /// new refresh.
    pub async fn force_refresh(&self, provider: &ProviderId, rejected_token: &str) -> Result<Credential, AuthError> {
        if crate::google_adc::is_google_cloud(provider) {
            return self.google_adc().force_refresh(rejected_token).await.map(Self::google_credential);
        }
        // Keys (stored in any slot, from the environment or the shell files) cannot be refreshed.
        if self.config(provider).is_none_or(|c| c.oauth.is_none()) {
            return Err(AuthError::Unauthorized(format!("{provider} rejected the API key")));
        }
        self.refresh_locked(provider, Some(rejected_token)).await
    }

    async fn refresh_locked(&self, provider: &ProviderId, rejected: Option<&str>) -> Result<Credential, AuthError> {
        let lock = self.flight(provider);
        let _guard = lock.lock().await;
        // Re-check under the lock: another caller may have refreshed already.
        let current = self.cached(provider)?.ok_or_else(|| AuthError::NotSignedIn(provider.clone()))?;
        let now = mlc_protocol::now_ms();
        let needed = match rejected {
            Some(tok) => current.access_token == tok,
            None => current.needs_refresh(now, self.inner.skew_ms),
        };
        if !needed {
            return Ok(Self::to_credential(&current));
        }
        if current.is_api_key() {
            return Err(AuthError::Unauthorized(format!("{provider} rejected the API key")));
        }
        let oauth_cfg = self.config(provider).and_then(|c| c.oauth).ok_or_else(|| AuthError::NotConfigured(provider.clone()))?;
        match oauth::refresh_tokens(&self.inner.http, &oauth_cfg, &current).await {
            Ok(new) => {
                tracing::debug!(%provider, "refreshed access token");
                self.store_tokens(provider, new.clone())?;
                Ok(Self::to_credential(&new))
            }
            Err(e @ AuthError::Unauthorized(_)) => {
                self.inner.errors.lock().unwrap().insert(provider.clone(), format!("session expired, sign in again ({e})"));
                Err(e)
            }
            Err(e) => {
                tracing::warn!(%provider, error = %e, "token refresh failed");
                // Transient failure: keep using the old token while it is still valid.
                let still_valid = current.expires_at_ms.is_some_and(|exp| exp > now) && rejected.is_none();
                if still_valid { Ok(Self::to_credential(&current)) } else { Err(e) }
            }
        }
    }
}
