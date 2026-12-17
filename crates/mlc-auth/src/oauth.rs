//! Generic OAuth 2.0 authorization-code + PKCE engine with a one-shot
//! localhost callback server, plus token exchange and refresh.

use crate::pkce::{Pkce, generate_state, jwt_claims, jwt_expiry_ms};
use crate::store::TokenSet;
use crate::{AuthError, consts};
use mlc_protocol::ProviderId;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// How the token endpoint expects its parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenEncoding {
    /// `application/x-www-form-urlencoded` (RFC 6749).
    Form,
    /// `application/json` (ChatGPT refresh).
    Json,
}

/// Where to find the provider account id in the id_token (or access token) claims:
/// `claims[object_claim][field]`, or `claims[field]` when `object_claim` is `None`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountClaim {
    pub object_claim: Option<String>,
    pub field: String,
}

#[derive(Clone, Debug)]
pub struct OAuthConfig {
    pub provider: ProviderId,
    pub authorize_url: String,
    pub token_url: String,
    pub client_id: String,
    pub scopes: Vec<String>,
    /// Host used in the redirect URI and bound by the callback server
    /// (`127.0.0.1` or `localhost`; the server always binds 127.0.0.1).
    pub redirect_host: String,
    pub redirect_port: u16,
    /// Ports tried, in order, when `redirect_port` is busy.
    pub fallback_ports: Vec<u16>,
    pub redirect_path: String,
    pub extra_authorize_params: Vec<(String, String)>,
    /// Encoding of the authorization-code exchange.
    pub code_encoding: TokenEncoding,
    /// Encoding of the refresh-token grant.
    pub refresh_encoding: TokenEncoding,
    pub account_claim: Option<AccountClaim>,
}

impl OAuthConfig {
    pub fn redirect_uri_for_port(&self, port: u16) -> String {
        format!("http://{}:{}{}", self.redirect_host, port, self.redirect_path)
    }

    pub fn redirect_uri(&self) -> String { self.redirect_uri_for_port(self.redirect_port) }

    /// The full authorization URL.
    pub fn authorize_url(&self, redirect_uri: &str, pkce: &Pkce, state: &str) -> Result<String, AuthError> {
        let mut url = url::Url::parse(&self.authorize_url).map_err(|e| AuthError::Config(format!("authorize_url: {e}")))?;
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("response_type", "code");
            q.append_pair("client_id", &self.client_id);
            q.append_pair("redirect_uri", redirect_uri);
            if !self.scopes.is_empty() {
                q.append_pair("scope", &self.scopes.join(" "));
            }
            q.append_pair("code_challenge", &pkce.challenge);
            q.append_pair("code_challenge_method", "S256");
            q.append_pair("state", state);
            for (k, v) in &self.extra_authorize_params {
                q.append_pair(k, v);
            }
        }
        Ok(url.into())
    }
}

/// "Sign in with ChatGPT", mirroring the Codex CLI.
pub fn openai_config() -> OAuthConfig {
    use consts::openai as c;
    OAuthConfig {
        provider: ProviderId::OpenAi,
        authorize_url: c::AUTHORIZE_URL.into(),
        token_url: c::TOKEN_URL.into(),
        client_id: c::CLIENT_ID.into(),
        scopes: c::SCOPES.iter().map(|s| s.to_string()).collect(),
        redirect_host: c::REDIRECT_HOST.into(),
        redirect_port: c::REDIRECT_PORT,
        fallback_ports: vec![c::FALLBACK_REDIRECT_PORT],
        redirect_path: c::REDIRECT_PATH.into(),
        extra_authorize_params: c::EXTRA_AUTHORIZE_PARAMS.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        code_encoding: TokenEncoding::Form,
        refresh_encoding: TokenEncoding::Json,
        account_claim: Some(AccountClaim { object_claim: Some(c::AUTH_CLAIM.into()), field: c::ACCOUNT_ID_CLAIM.into() }),
    }
}

// ───────────────────────────── callback parsing ──────────────────────────────

/// Query parameters of the redirect.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct CallbackParams {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
}

impl std::fmt::Debug for CallbackParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallbackParams")
            .field("code", &self.code.as_ref().map(|_| "<redacted>"))
            .field("state", &self.state.as_ref().map(|_| "<redacted>"))
            .field("error", &self.error)
            .field("error_description", &self.error_description)
            .finish()
    }
}

impl CallbackParams {
    /// Parses the query string of a request target such as `/auth/callback?code=…&state=…`.
    pub fn from_target(target: &str) -> Self {
        let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
        let query = query.split('#').next().unwrap_or("");
        let mut p = Self::default();
        for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
            match k.as_ref() {
                "code" => p.code = Some(v.into_owned()),
                "state" => p.state = Some(v.into_owned()),
                "error" => p.error = Some(v.into_owned()),
                "error_description" => p.error_description = Some(v.into_owned()),
                _ => {}
            }
        }
        p
    }

    /// Checks `state` first, then provider errors, then returns the code.
    pub fn validate(&self, expected_state: &str) -> Result<&str, AuthError> {
        if self.state.as_deref() != Some(expected_state) {
            return Err(AuthError::StateMismatch);
        }
        if let Some(err) = &self.error {
            return Err(AuthError::Provider(match &self.error_description {
                Some(d) => format!("{err}: {d}"),
                None => err.clone(),
            }));
        }
        self.code.as_deref().filter(|c| !c.is_empty()).ok_or_else(|| AuthError::Callback("missing code".into()))
    }
}

/// Splits `GET /path?query HTTP/1.1` into (method, target).
pub fn parse_request_line(line: &str) -> Option<(&str, &str)> {
    let mut it = line.split_whitespace();
    let method = it.next()?;
    let target = it.next()?;
    it.next()?.starts_with("HTTP/").then_some((method, target))
}

// ──────────────────────────────── login flow ─────────────────────────────────

pub type BoxFut<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// A started login: open `url` in a browser; `fut` resolves when the callback
/// has been received and the code exchanged. Dropping `fut` does not stop the
/// server; call [`LoginFlow::cancel`] (or [`CancelHandle::cancel`]).
pub struct LoginFlow {
    pub url: String,
    pub redirect_uri: String,
    pub fut: BoxFut<Result<TokenSet, AuthError>>,
    pub cancel: CancelHandle,
}

impl LoginFlow {
    pub fn cancel(&self) { self.cancel.cancel() }
}

/// Aborts the callback server of a login.
#[derive(Clone, Debug)]
pub struct CancelHandle(tokio::task::AbortHandle);

impl CancelHandle {
    pub fn cancel(&self) { self.0.abort() }
    pub fn is_finished(&self) -> bool { self.0.is_finished() }
}

/// Binds the callback server and returns the authorization URL. Uses a default
/// HTTP client and [`consts::LOGIN_TIMEOUT_SECS`].
pub async fn begin_login(cfg: &OAuthConfig) -> Result<LoginFlow, AuthError> {
    begin_login_with(cfg, http_client(), Duration::from_secs(consts::LOGIN_TIMEOUT_SECS)).await
}

pub async fn begin_login_with(cfg: &OAuthConfig, http: reqwest::Client, timeout: Duration) -> Result<LoginFlow, AuthError> {
    let mut last_err = None;
    let mut bound = None;
    for port in std::iter::once(cfg.redirect_port).chain(cfg.fallback_ports.iter().copied()) {
        match TcpListener::bind(("127.0.0.1", port)).await {
            Ok(l) => {
                bound = Some(l);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let listener = match bound {
        Some(l) => l,
        None => {
            return Err(AuthError::Io(format!(
                "cannot bind the OAuth callback port {} ({}); is another login in progress?",
                cfg.redirect_port,
                last_err.map(|e| e.to_string()).unwrap_or_default()
            )));
        }
    };
    let port = listener.local_addr().map_err(|e| AuthError::Io(e.to_string()))?.port();
    let redirect_uri = cfg.redirect_uri_for_port(port);
    let pkce = Pkce::generate();
    let state = generate_state();
    let url = cfg.authorize_url(&redirect_uri, &pkce, &state)?;

    let cfg2 = cfg.clone();
    let redirect2 = redirect_uri.clone();
    let task = tokio::spawn(async move {
        let code = tokio::time::timeout(timeout, serve_callback(listener, &cfg2.redirect_path, &state))
            .await
            .map_err(|_| AuthError::Timeout)??;
        exchange_code(&http, &cfg2, &code, &redirect2, &pkce).await
    });
    let cancel = CancelHandle(task.abort_handle());
    let fut: BoxFut<Result<TokenSet, AuthError>> = Box::pin(async move {
        match task.await {
            Ok(r) => r,
            Err(e) if e.is_cancelled() => Err(AuthError::Cancelled),
            Err(e) => Err(AuthError::Other(format!("login task failed: {e}"))),
        }
    });
    Ok(LoginFlow { url, redirect_uri, fut, cancel })
}

const PAGE_OK: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Malachite</title></head>\
<body style=\"font-family:-apple-system,system-ui,sans-serif;background:#0f1412;color:#e6efe9;display:flex;\
align-items:center;justify-content:center;height:100vh;margin:0\"><div style=\"text-align:center\">\
<h2 style=\"color:#3ddc97\">Signed in to Malachite</h2><p>You can close this tab.</p></div></body></html>";

fn page_err(msg: &str) -> String {
    let esc = msg.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Malachite</title></head>\
<body style=\"font-family:-apple-system,system-ui,sans-serif\"><h2>Sign-in failed</h2><p>{esc}</p>\
<p>Return to Malachite and try again.</p></body></html>"
    )
}

/// Accepts connections until a valid callback (matching `state`) arrives.
/// Requests with a wrong state get a 400 and the server keeps waiting (stale
/// tabs); a provider error with the right state ends the flow.
async fn serve_callback(listener: TcpListener, path: &str, state: &str) -> Result<String, AuthError> {
    loop {
        let (mut sock, _) = listener.accept().await.map_err(|e| AuthError::Io(e.to_string()))?;
        let target = match read_request_target(&mut sock).await {
            Some(t) => t,
            None => continue,
        };
        let req_path = target.split('?').next().unwrap_or("");
        if req_path != path {
            let _ = respond(&mut sock, "404 Not Found", "text/plain", "not found").await;
            continue;
        }
        let params = CallbackParams::from_target(&target);
        match params.validate(state) {
            Ok(code) => {
                let code = code.to_string();
                let _ = respond(&mut sock, "200 OK", "text/html; charset=utf-8", PAGE_OK).await;
                return Ok(code);
            }
            Err(AuthError::StateMismatch) => {
                let _ = respond(&mut sock, "400 Bad Request", "text/html; charset=utf-8", &page_err("State mismatch (stale or forged request).")).await;
            }
            Err(e) => {
                let _ = respond(&mut sock, "400 Bad Request", "text/html; charset=utf-8", &page_err(&e.to_string())).await;
                return Err(e);
            }
        }
    }
}

async fn read_request_target(sock: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let read = async {
        loop {
            let n = sock.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 16 * 1024 {
                break;
            }
        }
        Some(())
    };
    tokio::time::timeout(Duration::from_secs(10), read).await.ok()??;
    let text = String::from_utf8_lossy(&buf);
    let line = text.lines().next()?;
    let (method, target) = parse_request_line(line)?;
    (method == "GET").then(|| target.to_string())
}

async fn respond(sock: &mut TcpStream, status: &str, ctype: &str, body: &str) -> std::io::Result<()> {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n{body}",
        body.len()
    );
    sock.write_all(resp.as_bytes()).await?;
    sock.flush().await?;
    let _ = sock.shutdown().await;
    Ok(())
}

// ───────────────────────────── token endpoint ────────────────────────────────

pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(45))
        .user_agent(concat!("malachite/", env!("CARGO_PKG_VERSION")))
        .build()
        .unwrap_or_default()
}

#[derive(serde::Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
}

async fn post_token(http: &reqwest::Client, url: &str, enc: TokenEncoding, params: &[(&str, &str)]) -> Result<TokenResponse, AuthError> {
    let req = http.post(url).header("Accept", "application/json");
    let req = match enc {
        TokenEncoding::Form => {
            let body = url::form_urlencoded::Serializer::new(String::new()).extend_pairs(params.iter().copied()).finish();
            req.header("Content-Type", "application/x-www-form-urlencoded").body(body)
        }
        TokenEncoding::Json => {
            let map: serde_json::Map<String, serde_json::Value> = params.iter().map(|(k, v)| (k.to_string(), serde_json::Value::String(v.to_string()))).collect();
            req.json(&map)
        }
    };
    let resp = req.send().await.map_err(|e| AuthError::Transport(e.to_string()))?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| AuthError::Transport(e.to_string()))?;
    if !status.is_success() {
        let code = serde_json::from_str::<serde_json::Value>(&text).ok().and_then(|v| {
            let e = v.get("error")?;
            e.as_str().map(str::to_string).or_else(|| e.get("code").and_then(|c| c.as_str()).map(str::to_string))
        });
        let body: String = text.chars().take(2000).collect();
        // invalid_grant / 401 mean the refresh token is dead: the user must sign in again.
        if status.as_u16() == 401 || code.as_deref().is_some_and(|c| c == "invalid_grant" || c.starts_with("refresh_token_")) {
            return Err(AuthError::Unauthorized(format!("token endpoint rejected the grant ({status}): {body}")));
        }
        return Err(AuthError::Http { status: status.as_u16(), body });
    }
    serde_json::from_str(&text).map_err(|e| AuthError::Other(format!("invalid token response: {e}")))
}

fn account_from_claims(cfg: &OAuthConfig, claims: &serde_json::Value) -> Option<String> {
    let ac = cfg.account_claim.as_ref()?;
    let obj = match &ac.object_claim {
        Some(o) => claims.get(o)?,
        None => claims,
    };
    obj.get(&ac.field)?.as_str().map(str::to_string)
}

/// Builds a [`TokenSet`] from a token response, keeping fields of `prev`
/// that the response omits (refresh responses often skip refresh/id tokens).
fn to_token_set(cfg: &OAuthConfig, r: TokenResponse, prev: Option<&TokenSet>) -> TokenSet {
    let now = mlc_protocol::now_ms();
    let expires_at_ms = r.expires_in.map(|s| now + s * 1000).or_else(|| jwt_expiry_ms(&r.access_token));
    let id_token = r.id_token.or_else(|| prev.and_then(|p| p.id_token.clone()));
    let mut extra = prev.map(|p| p.extra.clone()).unwrap_or_default();
    let mut account_id = None;
    if let Some(claims) = id_token.as_deref().and_then(jwt_claims) {
        account_id = account_from_claims(cfg, &claims);
        if let Some(email) = claims.get("email").and_then(|v| v.as_str()) {
            extra.insert("email".into(), email.into());
        }
        if let Some(plan) = cfg
            .account_claim
            .as_ref()
            .and_then(|a| a.object_claim.as_ref())
            .and_then(|o| claims.get(o))
            .and_then(|o| o.get("chatgpt_plan_type"))
            .and_then(|v| v.as_str())
        {
            extra.insert("plan".into(), plan.into());
        }
    }
    if account_id.is_none() {
        account_id = jwt_claims(&r.access_token).and_then(|c| account_from_claims(cfg, &c));
    }
    let account_id = account_id.or_else(|| prev.and_then(|p| p.account_id.clone()));
    TokenSet {
        access_token: r.access_token,
        refresh_token: r.refresh_token.or_else(|| prev.and_then(|p| p.refresh_token.clone())),
        id_token,
        expires_at_ms,
        account_id,
        extra,
    }
}

/// Authorization-code grant with the PKCE verifier.
pub async fn exchange_code(http: &reqwest::Client, cfg: &OAuthConfig, code: &str, redirect_uri: &str, pkce: &Pkce) -> Result<TokenSet, AuthError> {
    let params = [
        ("grant_type", "authorization_code"),
        ("client_id", cfg.client_id.as_str()),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("code_verifier", pkce.verifier.as_str()),
    ];
    let r = post_token(http, &cfg.token_url, cfg.code_encoding, &params).await?;
    Ok(to_token_set(cfg, r, None))
}

/// Refresh-token grant. Fields missing from the response are kept from `prev`.
pub async fn refresh_tokens(http: &reqwest::Client, cfg: &OAuthConfig, prev: &TokenSet) -> Result<TokenSet, AuthError> {
    let Some(rt) = prev.refresh_token.as_deref() else {
        return Err(AuthError::Unauthorized("no refresh token; sign in again".into()));
    };
    let params = [("grant_type", "refresh_token"), ("client_id", cfg.client_id.as_str()), ("refresh_token", rt)];
    let r = post_token(http, &cfg.token_url, cfg.refresh_encoding, &params).await?;
    Ok(to_token_set(cfg, r, Some(prev)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_authorize_url() {
        let cfg = openai_config();
        let pkce = Pkce::from_verifier("v".repeat(50));
        let url = cfg.authorize_url(&cfg.redirect_uri(), &pkce, "st8").unwrap();
        let u = url::Url::parse(&url).unwrap();
        assert_eq!(u.host_str(), Some("auth.openai.com"));
        assert_eq!(u.path(), "/oauth/authorize");
        let q: std::collections::HashMap<String, String> = u.query_pairs().into_owned().collect();
        assert_eq!(q["response_type"], "code");
        assert_eq!(q["client_id"], "app_EMoamEEZ73f0CkXaXp7hrann");
        assert_eq!(q["redirect_uri"], "http://127.0.0.1:1455/auth/callback");
        assert_eq!(q["scope"], "openid profile email offline_access");
        assert_eq!(q["code_challenge"], pkce.challenge);
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!(q["state"], "st8");
        assert_eq!(q["id_token_add_organizations"], "true");
        assert_eq!(q["codex_cli_simplified_flow"], "true");
        assert_eq!(q["originator"], "codex_cli_rs");
    }

    #[test]
    fn callback_parsing() {
        let p = CallbackParams::from_target("/auth/callback?code=abc%2F1&state=xyz&scope=openid");
        assert_eq!(p.code.as_deref(), Some("abc/1"));
        assert_eq!(p.validate("xyz").unwrap(), "abc/1");
        assert!(matches!(p.validate("other"), Err(AuthError::StateMismatch)));

        let e = CallbackParams::from_target("/auth/callback?error=access_denied&error_description=User+said+no&state=xyz");
        match e.validate("xyz") {
            Err(AuthError::Provider(m)) => assert_eq!(m, "access_denied: User said no"),
            other => panic!("{other:?}"),
        }
        // A provider error with a wrong state is reported as a state mismatch.
        assert!(matches!(e.validate("nope"), Err(AuthError::StateMismatch)));
        let missing = CallbackParams::from_target("/auth/callback?state=xyz&code=");
        assert!(matches!(missing.validate("xyz"), Err(AuthError::Callback(_))));
        assert_eq!(CallbackParams::from_target("/auth/callback"), CallbackParams::default());

        assert_eq!(parse_request_line("GET /auth/callback?code=1 HTTP/1.1"), Some(("GET", "/auth/callback?code=1")));
        assert_eq!(parse_request_line("garbage"), None);
    }

    #[test]
    fn token_set_from_response_extracts_account() {
        use base64::Engine;
        let enc = |v: serde_json::Value| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string());
        let id = format!(
            "h.{}.s",
            enc(serde_json::json!({"email":"me@x.io","https://api.openai.com/auth":{"chatgpt_account_id":"acc-1","chatgpt_plan_type":"plus"}}))
        );
        let at = format!("h.{}.s", enc(serde_json::json!({"exp": 2_000_000_000u64})));
        let cfg = openai_config();
        let t = to_token_set(&cfg, TokenResponse { access_token: at, refresh_token: Some("r1".into()), id_token: Some(id), expires_in: None }, None);
        assert_eq!(t.account_id.as_deref(), Some("acc-1"));
        assert_eq!(t.email(), Some("me@x.io"));
        assert_eq!(t.extra["plan"], "plus");
        assert_eq!(t.expires_at_ms, Some(2_000_000_000_000));
        // A refresh response with only an access token keeps the rest.
        let t2 = to_token_set(&cfg, TokenResponse { access_token: "opaque".into(), refresh_token: None, id_token: None, expires_in: Some(60) }, Some(&t));
        assert_eq!(t2.refresh_token.as_deref(), Some("r1"));
        assert_eq!(t2.account_id.as_deref(), Some("acc-1"));
        assert!(t2.expires_at_ms.unwrap() > mlc_protocol::now_ms());
    }
}
