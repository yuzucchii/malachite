//! # mlc-auth — OAuth 2.0 (PKCE) engine and token store
//!
//! * [`oauth`]: generic authorization-code + PKCE (S256) flow with a one-shot
//!   localhost callback server ([`begin_login`]), code exchange and refresh.
//! * [`store`]: [`TokenSet`], the [`TokenStore`] trait, [`FileTokenStore`]
//!   (0600 files under `paths::auth_dir()`, the default), `KeychainTokenStore`
//!   (macOS, opt-in with `MLC_TOKEN_STORE=keychain`) and [`MemoryTokenStore`].
//! * [`manager`]: [`AuthManager`]: status / login / logout / set_api_key /
//!   access_token with automatic single-flight refresh 120s before expiry.
//! * [`google_adc`]: Google sign-in from Application Default Credentials (`hosted:google-cloud`).
//! * [`consts`]: provider endpoints and client ids in one table.

pub mod consts;
pub mod google_adc;
pub mod keys;
pub mod manager;
pub mod oauth;
pub mod pkce;
pub mod shellenv;
pub mod store;

pub use google_adc::{AccessToken, AdcFile, AdcOrigin, AdcSource, GoogleAdc, GoogleCredential};
pub use manager::{AuthManager, Credential, CredentialKind, PendingLogin, ProviderAuthConfig};
pub use oauth::{
    AccountClaim, CallbackParams, CancelHandle, LoginFlow, OAuthConfig, TokenEncoding, begin_login, begin_login_with, exchange_code,
    openai_config, refresh_tokens,
};
pub use pkce::Pkce;
#[cfg(target_os = "macos")]
pub use store::KeychainTokenStore;
pub use store::{FileTokenStore, MemoryTokenStore, TokenSet, TokenStore, default_store};

use mlc_protocol::ProviderId;

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("provider {0} is not configured")]
    NotConfigured(ProviderId),
    #[error("not signed in to {0}")]
    NotSignedIn(ProviderId),
    #[error("{provider} has no subscription sign-in; {hint}")]
    NoOAuth { provider: ProviderId, hint: String },
    /// The refresh token / API key was rejected: the user must sign in again.
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    #[error("OAuth state mismatch")]
    StateMismatch,
    /// The provider redirected back with `error=…`.
    #[error("sign-in failed: {0}")]
    Provider(String),
    #[error("invalid callback: {0}")]
    Callback(String),
    #[error("sign-in timed out")]
    Timeout,
    #[error("sign-in cancelled")]
    Cancelled,
    #[error("token endpoint http {status}: {body}")]
    Http { status: u16, body: String },
    #[error("transport: {0}")]
    Transport(String),
    #[error("io: {0}")]
    Io(String),
    #[error("token store: {0}")]
    Store(String),
    #[error("config: {0}")]
    Config(String),
    #[error("{0}")]
    Other(String),
}

impl AuthError {
    /// True when the user has to (re)authenticate.
    pub fn needs_login(&self) -> bool { matches!(self, AuthError::NotSignedIn(_) | AuthError::Unauthorized(_)) }
}
