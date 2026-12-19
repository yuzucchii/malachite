//! OAuth flow / refresh tests against a fake local token server (127.0.0.1, no internet).

use base64::Engine;
use mlc_auth::*;
use mlc_protocol::{AuthState, ProviderId};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone, Debug)]
struct Seen {
    path: String,
    content_type: String,
    body: String,
}

type Handler = Arc<dyn Fn(&Seen) -> (u16, String) + Send + Sync>;

struct FakeServer {
    url: String,
    hits: Arc<AtomicUsize>,
    seen: Arc<Mutex<Vec<Seen>>>,
}

async fn read_http(sock: &mut TcpStream) -> Seen {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let n = sock.read(&mut chunk).await.unwrap();
        assert!(n > 0, "eof before headers");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.lines();
    let path = lines.next().unwrap().split_whitespace().nth(1).unwrap().to_string();
    let mut len = 0usize;
    let mut content_type = String::new();
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            match k.trim().to_ascii_lowercase().as_str() {
                "content-length" => len = v.trim().parse().unwrap(),
                "content-type" => content_type = v.trim().to_string(),
                _ => {}
            }
        }
    }
    while buf.len() < header_end + len {
        let n = sock.read(&mut chunk).await.unwrap();
        assert!(n > 0);
        buf.extend_from_slice(&chunk[..n]);
    }
    Seen { path, content_type, body: String::from_utf8_lossy(&buf[header_end..header_end + len]).to_string() }
}

async fn fake_server(delay_ms: u64, handler: Handler) -> FakeServer {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (h2, s2) = (hits.clone(), seen.clone());
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = l.accept().await.unwrap();
            let (h, s, handler) = (h2.clone(), s2.clone(), handler.clone());
            tokio::spawn(async move {
                let req = read_http(&mut sock).await;
                h.fetch_add(1, Ordering::SeqCst);
                s.lock().unwrap().push(req.clone());
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                let (status, body) = handler(&req);
                let resp = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
            });
        }
    });
    FakeServer { url, hits, seen }
}

fn jwt(claims: serde_json::Value) -> String {
    format!("e30.{}.sig", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string()))
}

fn test_cfg(token_url: &str) -> OAuthConfig {
    let mut c = openai_config();
    c.token_url = format!("{token_url}/oauth/token");
    c.authorize_url = "https://auth.example.test/oauth/authorize".into();
    c.redirect_port = 0;
    c.fallback_ports = vec![];
    c
}

fn manager(cfg: OAuthConfig, store: Arc<dyn TokenStore>) -> AuthManager {
    AuthManager::with_options(
        vec![ProviderAuthConfig { provider: ProviderId::OpenAi, oauth: Some(cfg), api_key_env: None }],
        store,
        reqwest::Client::new(),
        120_000,
    )
}

fn refresh_ok_handler(counter: Arc<AtomicUsize>) -> Handler {
    Arc::new(move |_req: &Seen| {
        let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
        (200, serde_json::json!({"access_token": format!("at-{n}"), "refresh_token": format!("rt-{n}"), "expires_in": 3600}).to_string())
    })
}

fn expired_tokens() -> TokenSet {
    TokenSet {
        access_token: "old".into(),
        refresh_token: Some("rt-0".into()),
        expires_at_ms: Some(mlc_protocol::now_ms() + 30_000), // within the 120s skew
        account_id: Some("acc".into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn refresh_when_near_expiry_uses_json_and_persists() {
    let tmp = tempfile::tempdir().unwrap();
    let srv = fake_server(0, refresh_ok_handler(Arc::new(AtomicUsize::new(0)))).await;
    let store = Arc::new(FileTokenStore::new(tmp.path().join("auth")));
    let m = manager(test_cfg(&srv.url), store.clone());
    m.store_tokens(&ProviderId::OpenAi, expired_tokens()).unwrap();

    let cred = m.credential(&ProviderId::OpenAi).await.unwrap();
    assert_eq!(cred.token, "at-1");
    assert_eq!(cred.account_id.as_deref(), Some("acc"));
    assert_eq!(cred.kind, CredentialKind::OAuth);
    assert_eq!(srv.hits.load(Ordering::SeqCst), 1);
    let req = srv.seen.lock().unwrap()[0].clone();
    assert_eq!(req.path, "/oauth/token");
    assert!(req.content_type.starts_with("application/json"));
    let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
    assert_eq!(body["grant_type"], "refresh_token");
    assert_eq!(body["refresh_token"], "rt-0");
    assert_eq!(body["client_id"], consts::openai::CLIENT_ID);

    // Persisted, and a fresh token is not refreshed again.
    let on_disk = store.load(&ProviderId::OpenAi).unwrap().unwrap();
    assert_eq!(on_disk.refresh_token.as_deref(), Some("rt-1"));
    assert_eq!(m.access_token(&ProviderId::OpenAi).await.unwrap(), "at-1");
    assert_eq!(srv.hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn refresh_is_single_flight() {
    let srv = fake_server(150, refresh_ok_handler(Arc::new(AtomicUsize::new(0)))).await;
    let m = manager(test_cfg(&srv.url), Arc::new(MemoryTokenStore::new()));
    m.store_tokens(&ProviderId::OpenAi, expired_tokens()).unwrap();
    let mut tasks = Vec::new();
    for _ in 0..16 {
        let m = m.clone();
        tasks.push(tokio::spawn(async move { m.access_token(&ProviderId::OpenAi).await.unwrap() }));
    }
    for t in tasks {
        assert_eq!(t.await.unwrap(), "at-1");
    }
    assert_eq!(srv.hits.load(Ordering::SeqCst), 1);

    // force_refresh after a 401: concurrent callers with the same rejected token share one refresh.
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let m = m.clone();
        tasks.push(tokio::spawn(async move { m.force_refresh(&ProviderId::OpenAi, "at-1").await.unwrap().token }));
    }
    for t in tasks {
        assert_eq!(t.await.unwrap(), "at-2");
    }
    assert_eq!(srv.hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn refresh_rejected_needs_login() {
    let srv = fake_server(0, Arc::new(|_: &Seen| (400, r#"{"error":"invalid_grant","error_description":"expired"}"#.to_string()))).await;
    let m = manager(test_cfg(&srv.url), Arc::new(MemoryTokenStore::new()));
    let mut t = expired_tokens();
    t.expires_at_ms = Some(1); // fully expired
    m.store_tokens(&ProviderId::OpenAi, t).unwrap();
    let err = m.access_token(&ProviderId::OpenAi).await.unwrap_err();
    assert!(err.needs_login(), "{err:?}");
    assert!(matches!(m.status_of(&ProviderId::OpenAi).state, AuthState::Error { .. }));
    // Logging out clears the error.
    m.logout(&ProviderId::OpenAi).unwrap();
    assert_eq!(m.status_of(&ProviderId::OpenAi).state, AuthState::SignedOut);
    assert!(matches!(m.access_token(&ProviderId::OpenAi).await, Err(AuthError::NotSignedIn(_))));
}

#[tokio::test]
async fn transient_refresh_failure_keeps_valid_token() {
    let srv = fake_server(0, Arc::new(|_: &Seen| (503, "{}".to_string()))).await;
    let m = manager(test_cfg(&srv.url), Arc::new(MemoryTokenStore::new()));
    m.store_tokens(&ProviderId::OpenAi, expired_tokens()).unwrap();
    assert_eq!(m.access_token(&ProviderId::OpenAi).await.unwrap(), "old");
}

async fn browser_get(port: u16, target: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    s.write_all(format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    out
}

#[tokio::test]
async fn full_login_flow_with_pkce() {
    let tmp = tempfile::tempdir().unwrap();
    let id_token = jwt(serde_json::json!({"email":"dev@example.com","https://api.openai.com/auth":{"chatgpt_account_id":"acc-42"}}));
    let idt = id_token.clone();
    let srv = fake_server(
        0,
        Arc::new(move |req: &Seen| {
            let form: std::collections::HashMap<String, String> = url::form_urlencoded::parse(req.body.as_bytes()).into_owned().collect();
            if form.get("grant_type").map(String::as_str) != Some("authorization_code") || form.get("code").map(String::as_str) != Some("the-code") {
                return (400, r#"{"error":"invalid_request"}"#.into());
            }
            // Echo the verifier back inside the access token so the test can check PKCE.
            let at = format!("at|{}|{}", form["code_verifier"], form["redirect_uri"]);
            (200, serde_json::json!({"access_token": at, "refresh_token":"rt","id_token": idt, "expires_in": 3600}).to_string())
        }),
    )
    .await;
    let m = manager(test_cfg(&srv.url), Arc::new(FileTokenStore::new(tmp.path())));
    let pending = m.login(&ProviderId::OpenAi).await.unwrap();
    let u = url::Url::parse(&pending.url).unwrap();
    let q: std::collections::HashMap<String, String> = u.query_pairs().into_owned().collect();
    let redirect = url::Url::parse(&q["redirect_uri"]).unwrap();
    let port = redirect.port().unwrap();
    assert_eq!(redirect.path(), "/auth/callback");
    let fut = tokio::spawn(pending.fut);

    // Unknown path → 404; wrong state → 400 and the server keeps waiting.
    assert!(browser_get(port, "/favicon.ico").await.starts_with("HTTP/1.1 404"));
    assert!(browser_get(port, "/auth/callback?code=the-code&state=forged").await.starts_with("HTTP/1.1 400"));
    let ok = browser_get(port, &format!("/auth/callback?code=the-code&state={}", q["state"])).await;
    assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
    assert!(ok.contains("close this tab"));

    let status = fut.await.unwrap().unwrap();
    assert_eq!(status.state, AuthState::SignedIn { account: Some("dev@example.com".into()), expires_ms: status_expiry(&status) });
    let cred = m.credential(&ProviderId::OpenAi).await.unwrap();
    assert_eq!(cred.account_id.as_deref(), Some("acc-42"));
    let parts: Vec<&str> = cred.token.split('|').collect();
    assert_eq!(pkce::s256_challenge(parts[1]), q["code_challenge"]);
    assert_eq!(parts[2], q["redirect_uri"]);
    assert!(srv.seen.lock().unwrap()[0].content_type.starts_with("application/x-www-form-urlencoded"));
}

fn status_expiry(s: &mlc_protocol::AuthStatus) -> Option<u64> {
    match &s.state {
        AuthState::SignedIn { expires_ms, .. } => *expires_ms,
        _ => None,
    }
}

#[tokio::test]
async fn login_provider_error_and_cancel() {
    let cfg = test_cfg("http://127.0.0.1:9");
    let flow = begin_login(&cfg).await.unwrap();
    let q: std::collections::HashMap<String, String> = url::Url::parse(&flow.url).unwrap().query_pairs().into_owned().collect();
    let port = url::Url::parse(&flow.redirect_uri).unwrap().port().unwrap();
    let fut = tokio::spawn(flow.fut);
    let resp = browser_get(port, &format!("/auth/callback?error=access_denied&state={}", q["state"])).await;
    assert!(resp.starts_with("HTTP/1.1 400"));
    assert!(matches!(fut.await.unwrap(), Err(AuthError::Provider(m)) if m == "access_denied"));

    let flow = begin_login(&cfg).await.unwrap();
    flow.cancel();
    assert!(matches!(flow.fut.await, Err(AuthError::Cancelled)));
}

#[tokio::test]
async fn api_keys_and_env_fallback() {
    let var = "MLC_AUTH_TEST_KEY_7F3A";
    let p = ProviderId::Custom("acme".into());
    let m = AuthManager::with_options(
        vec![ProviderAuthConfig::openai(), ProviderAuthConfig::api_key_only(p.clone(), Some(var))],
        Arc::new(MemoryTokenStore::new()),
        reqwest::Client::new(),
        120_000,
    );
    assert_eq!(m.status_of(&p).state, AuthState::SignedOut);
    assert!(matches!(m.login(&p).await, Err(AuthError::NoOAuth { .. })));
    // SAFETY: this test is the only user of this variable.
    unsafe { std::env::set_var(var, "env-key") };
    let c = m.credential(&p).await.unwrap();
    assert_eq!((c.token.as_str(), c.kind), ("env-key", CredentialKind::EnvApiKey));
    // An environment key is used but is not a sign-in.
    assert_eq!(m.status_of(&p).state, AuthState::SignedOut);
    // A stored key wins over the env var.
    m.set_api_key(&p, " stored-key ").unwrap();
    let c = m.credential(&p).await.unwrap();
    assert_eq!((c.token.as_str(), c.kind), ("stored-key", CredentialKind::ApiKey));
    assert!(matches!(m.force_refresh(&p, "stored-key").await, Err(AuthError::Unauthorized(_))));
    m.set_api_key(&p, "").unwrap();
    assert_eq!(m.access_token(&p).await.unwrap(), "env-key");
    unsafe { std::env::remove_var(var) };
    // OpenAI refuses API keys (subscription only).
    assert!(m.set_api_key(&ProviderId::OpenAi, "sk").is_err());
    assert_eq!(m.status().len(), 2);
}
