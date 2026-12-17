//! Provider constants, kept in one table so they can be updated when a
//! provider changes its endpoints.
//!
//! OpenAI values were verified against `openai/codex` `codex-rs` (main branch,
//! December 2026):
//! * `login/src/auth/manager.rs`: `CLIENT_ID`, `REFRESH_TOKEN_URL`, JSON refresh encoding
//! * `login/src/server.rs`: issuer, port 1455 (fallback 1457), redirect
//!   `http://127.0.0.1:<port>/auth/callback`, scopes, extra authorize params
//! * `login/src/oauth/{pkce,authorization,client}.rs`: PKCE S256 with a 64-byte
//!   verifier, 32-byte state, form-encoded code exchange
//! * `login/src/auth/default_client.rs`: originator `codex_cli_rs`
//! * `model-provider-info/src/lib.rs`: `https://chatgpt.com/backend-api/codex`

/// OpenAI "Sign in with ChatGPT" (Codex CLI flow).
pub mod openai {
    pub const ISSUER: &str = "https://auth.openai.com";
    pub const AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
    pub const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
    /// Public client id of the Codex CLI.
    pub const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
    /// codex-rs binds and redirects to 127.0.0.1 (older builds used `localhost`).
    pub const REDIRECT_HOST: &str = "127.0.0.1";
    pub const REDIRECT_PORT: u16 = 1455;
    /// Used when 1455 is busy (e.g. a Codex CLI login is in progress).
    pub const FALLBACK_REDIRECT_PORT: u16 = 1457;
    pub const REDIRECT_PATH: &str = "/auth/callback";
    /// codex-rs main also requests `api.connectors.read api.connectors.invoke`;
    /// Malachite does not use connectors, so it requests the base set.
    pub const SCOPES: &[&str] = &["openid", "profile", "email", "offline_access"];
    pub const ORIGINATOR: &str = "codex_cli_rs";
    pub const EXTRA_AUTHORIZE_PARAMS: &[(&str, &str)] = &[
        ("id_token_add_organizations", "true"),
        ("codex_cli_simplified_flow", "true"),
        ("originator", ORIGINATOR),
    ];
    /// JWT claim object holding `chatgpt_account_id` / `chatgpt_plan_type`.
    pub const AUTH_CLAIM: &str = "https://api.openai.com/auth";
    pub const ACCOUNT_ID_CLAIM: &str = "chatgpt_account_id";
    /// ChatGPT-subscription Responses endpoint base.
    pub const CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
}

/// xAI (Grok). No public third-party subscription OAuth flow is confirmed, so
/// only API keys are used (stored with `set_api_key`, or the env var).
pub mod xai {
    pub const API_BASE: &str = "https://api.x.ai/v1";
    pub const API_KEY_ENV: &str = "XAI_API_KEY";
}

/// Refresh the access token this long before it expires.
pub const REFRESH_SKEW_MS: u64 = 120_000;

/// How long a login waits for the browser callback.
pub const LOGIN_TIMEOUT_SECS: u64 = 600;
