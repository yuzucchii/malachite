//! Google sign-in from Application Default Credentials (docs/specs/gemini.md §3, package P2).
//!
//! Every test uses a fake ADC file (`MLC_GOOGLE_ADC`) and a fake token endpoint on 127.0.0.1
//! (`MLC_GOOGLE_TOKEN_URL`), through an environment map handed to the manager, so tests never race on the process
//! environment and never read the developer's real sign-in.

use base64::Engine;
use mlc_auth::google_adc::{self, EnvLookup, SettingLookup};
use mlc_auth::{AuthError, AuthManager, CredentialKind, FileTokenStore, GoogleAdc};
use mlc_protocol::{AuthState, ProviderId};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const REFRESH: &str = "1//fake-refresh-token-REFR";
const REFRESH2: &str = "1//fake-refresh-token-NEWLOGIN";
const SECRET: &str = "fake-client-secret-SECR";
const CLIENT: &str = "fake-client.apps.googleusercontent.com";
const ACCESS_PREFIX: &str = "ya29.fake-access-ACCS";

// ───────────────────────────── fake token endpoint ─────────────────────────────

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Ok,
    InvalidGrant,
    /// 500 whose body echoes the secrets back (a misbehaving proxy).
    EchoError,
}

struct Fake {
    url: String,
    posts: Arc<AtomicUsize>,
    bodies: Arc<Mutex<Vec<String>>>,
    mode: Arc<Mutex<Mode>>,
    expires_in: Arc<AtomicU64>,
    delay_ms: Arc<AtomicU64>,
    email: Arc<Mutex<Option<String>>>,
}

impl Fake {
    fn posts(&self) -> usize { self.posts.load(Ordering::SeqCst) }
    fn set_mode(&self, m: Mode) { *self.mode.lock().unwrap() = m; }
}

fn id_token(email: &str) -> String {
    let enc = |v: serde_json::Value| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string());
    format!("{}.{}.sig", enc(serde_json::json!({"alg":"RS256"})), enc(serde_json::json!({"email": email, "sub": "1"})))
}

async fn fake_token_server() -> Fake {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let fake = Fake {
        url: format!("http://127.0.0.1:{port}/token"),
        posts: Default::default(),
        bodies: Default::default(),
        mode: Arc::new(Mutex::new(Mode::Ok)),
        expires_in: Arc::new(AtomicU64::new(3600)),
        delay_ms: Default::default(),
        email: Arc::new(Mutex::new(Some("you@example.com".into()))),
    };
    let (posts, bodies, mode, expires, delay, email) =
        (fake.posts.clone(), fake.bodies.clone(), fake.mode.clone(), fake.expires_in.clone(), fake.delay_ms.clone(), fake.email.clone());
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let (posts, bodies, mode, expires, delay, email) = (posts.clone(), bodies.clone(), mode.clone(), expires.clone(), delay.clone(), email.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let body = loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let len = text[..end]
                            .lines()
                            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                            .unwrap_or(0);
                        if buf.len() >= end + 4 + len {
                            break String::from_utf8_lossy(&buf[end + 4..end + 4 + len]).to_string();
                        }
                    }
                };
                let n = posts.fetch_add(1, Ordering::SeqCst) + 1;
                bodies.lock().unwrap().push(body);
                let d = delay.load(Ordering::SeqCst);
                if d > 0 {
                    tokio::time::sleep(Duration::from_millis(d)).await;
                }
                let m = *mode.lock().unwrap();
                let (status, payload) = match m {
                    Mode::Ok => {
                        let mut v = serde_json::json!({
                            "access_token": format!("{ACCESS_PREFIX}-{n}"),
                            "expires_in": expires.load(Ordering::SeqCst),
                            "scope": "https://www.googleapis.com/auth/cloud-platform",
                            "token_type": "Bearer",
                        });
                        if let Some(e) = email.lock().unwrap().clone() {
                            v["id_token"] = serde_json::Value::String(id_token(&e));
                        }
                        ("200 OK", v.to_string())
                    }
                    Mode::InvalidGrant => ("400 Bad Request", r#"{"error":"invalid_grant","error_description":"Token has been expired or revoked."}"#.to_string()),
                    Mode::EchoError => (
                        "500 Internal Server Error",
                        format!(r#"{{"error":"internal","error_description":"refresh_token={REFRESH} client_secret={SECRET} token={ACCESS_PREFIX}-1"}}"#),
                    ),
                };
                let resp = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}", payload.len());
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    fake
}

// ───────────────────────────── fixtures ─────────────────────────────

fn adc_json(refresh: &str, quota: Option<&str>, account: &str) -> String {
    let mut v = serde_json::json!({
        "type": "authorized_user",
        "client_id": CLIENT,
        "client_secret": SECRET,
        "refresh_token": refresh,
        "account": account,
        "universe_domain": "googleapis.com",
    });
    if let Some(q) = quota {
        v["quota_project_id"] = serde_json::Value::String(q.into());
    }
    v.to_string()
}

fn write_adc(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

struct Env {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    adc_path: PathBuf,
    vars: Arc<Mutex<HashMap<String, String>>>,
    mgr: AuthManager,
}

impl Env {
    fn adc(&self) -> GoogleAdc { self.mgr.google_adc() }
    fn set(&self, k: &str, v: &str) { self.vars.lock().unwrap().insert(k.into(), v.into()); }
    fn unset(&self, k: &str) { self.vars.lock().unwrap().remove(k); }
}

/// A manager whose Google sign-in sees only `vars`: `MLC_HOME` (a temp dir), `HOME` (a temp home), the fake ADC
/// file and the fake token URL.
fn env(fake: &Fake) -> Env {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let adc_path = root.join("adc/application_default_credentials.json");
    write_adc(&adc_path, &adc_json(REFRESH, Some("quota-proj"), ""));
    std::fs::create_dir_all(root.join("home")).unwrap();
    let vars: Arc<Mutex<HashMap<String, String>>> = Default::default();
    {
        let mut v = vars.lock().unwrap();
        v.insert("MLC_HOME".into(), root.join("data").display().to_string());
        v.insert("HOME".into(), root.join("home").display().to_string());
        v.insert("MLC_GOOGLE_ADC".into(), adc_path.display().to_string());
        v.insert("MLC_GOOGLE_TOKEN_URL".into(), fake.url.clone());
    }
    let mgr = AuthManager::new(vec![], Arc::new(FileTokenStore::new(root.join("auth"))));
    let lookup_vars = vars.clone();
    let lookup: EnvLookup = Arc::new(move |k: &str| lookup_vars.lock().unwrap().get(k).cloned());
    mgr.google_adc().set_env(Some(lookup));
    Env { _tmp: tmp, root, adc_path, vars, mgr }
}

fn signed_in_account(state: &AuthState) -> String {
    match state {
        AuthState::SignedIn { account, .. } => account.clone().unwrap_or_default(),
        other => panic!("not signed in: {other:?}"),
    }
}

// ───────────────────────────── tests ─────────────────────────────

#[tokio::test]
async fn refresh_once_then_cache() {
    let fake = fake_token_server().await;
    let e = env(&fake);
    assert!(matches!(e.adc().status(), AuthState::SignedIn { expires_ms: None, .. }), "no network for status");
    assert_eq!(fake.posts(), 0);

    let a = e.adc().credential().await.unwrap();
    let b = e.adc().credential().await.unwrap();
    assert_eq!(fake.posts(), 1, "two calls, one POST");
    assert_eq!(a.token, b.token);
    assert!(a.token.starts_with(ACCESS_PREFIX));
    assert_eq!((a.project.as_str(), a.quota_project.as_str()), ("quota-proj", "quota-proj"));

    let body = fake.bodies.lock().unwrap()[0].clone();
    assert!(body.contains("grant_type=refresh_token"), "{body}");
    assert!(body.contains("client_id=fake-client.apps.googleusercontent.com"));
    // The refresh token is form-encoded (`/` becomes `%2F`).
    assert!(body.contains("refresh_token=1%2F%2Ffake-refresh-token-REFR"), "{body}");

    match e.adc().status() {
        AuthState::SignedIn { account, expires_ms } => {
            assert_eq!(account.as_deref(), Some("you@example.com · project quota-proj"));
            assert!(expires_ms.is_some());
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn refreshes_120_seconds_before_expiry() {
    let fake = fake_token_server().await;
    let e = env(&fake);
    // 100 s left is inside the 120 s margin: every call refreshes.
    fake.expires_in.store(100, Ordering::SeqCst);
    let a = e.adc().credential().await.unwrap();
    let b = e.adc().credential().await.unwrap();
    assert_eq!(fake.posts(), 2);
    assert_ne!(a.token, b.token);
    // 200 s left is outside it: cached.
    fake.expires_in.store(200, Ordering::SeqCst);
    e.adc().credential().await.unwrap();
    e.adc().credential().await.unwrap();
    assert_eq!(fake.posts(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_flight_under_20_concurrent_calls() {
    let fake = fake_token_server().await;
    let e = env(&fake);
    fake.delay_ms.store(300, Ordering::SeqCst);
    let mut tasks = Vec::new();
    for _ in 0..20 {
        let adc = e.adc();
        tasks.push(tokio::spawn(async move { adc.credential().await.map(|c| c.token) }));
    }
    let mut tokens = Vec::new();
    for t in tasks {
        tokens.push(t.await.unwrap().unwrap());
    }
    assert_eq!(fake.posts(), 1, "one refresh for 20 callers");
    assert!(tokens.iter().all(|t| *t == tokens[0]));
}

#[tokio::test]
async fn a_changed_file_is_read_again() {
    let fake = fake_token_server().await;
    let e = env(&fake);
    let first = e.adc().credential().await.unwrap();
    assert_eq!(first.project, "quota-proj");

    // A new login: another refresh token and quota project, no mlcd restart.
    tokio::time::sleep(Duration::from_millis(20)).await;
    write_adc(&e.adc_path, &adc_json(REFRESH2, Some("other-proj"), "me@corp.example"));
    let second = e.adc().credential().await.unwrap();
    assert_eq!(fake.posts(), 2, "the new refresh token is used at once");
    assert!(fake.bodies.lock().unwrap()[1].contains("NEWLOGIN"));
    assert_eq!(second.project, "other-proj");
    assert_ne!(first.token, second.token);
}

#[tokio::test]
async fn invalid_grant_signs_out_until_a_new_login() {
    let fake = fake_token_server().await;
    let e = env(&fake);
    fake.set_mode(Mode::InvalidGrant);
    let err = e.adc().credential().await.unwrap_err();
    assert!(matches!(err, AuthError::Unauthorized(_)), "{err:?}");
    assert!(err.needs_login());
    assert!(err.to_string().contains("your Google sign-in expired"), "{err}");
    assert_eq!(fake.posts(), 1, "the file did not change: no second try");
    assert_eq!(e.adc().status(), AuthState::Error { message: google_adc::EXPIRED.into() });

    // Unchanged file: no network, still signed out.
    assert!(e.adc().credential().await.is_err());
    assert_eq!(fake.posts(), 1);

    // A new login writes the file: signed in again.
    fake.set_mode(Mode::Ok);
    tokio::time::sleep(Duration::from_millis(20)).await;
    write_adc(&e.adc_path, &adc_json(REFRESH2, Some("quota-proj"), ""));
    assert!(e.adc().credential().await.is_ok());
    assert!(matches!(e.adc().status(), AuthState::SignedIn { .. }));
}

#[tokio::test]
async fn a_test_home_never_reads_the_real_sign_in() {
    let fake = fake_token_server().await;
    let e = env(&fake);
    // A decoy sign-in in the (fake) home: the well-known file and a shell export.
    let home = e.root.join("home");
    write_adc(&home.join(google_adc::WELL_KNOWN_FILE), &adc_json(REFRESH, Some("decoy"), ""));
    std::fs::write(home.join(".zshrc"), format!("export GOOGLE_APPLICATION_CREDENTIALS=\"{}\"\n", home.join("x.json").display())).unwrap();
    e.unset("MLC_GOOGLE_ADC");
    e.set("GOOGLE_APPLICATION_CREDENTIALS", &home.join(google_adc::WELL_KNOWN_FILE).display().to_string());

    assert_eq!(e.adc().source(), None);
    assert_eq!(e.adc().source_path(), None);
    assert_eq!(e.adc().status(), AuthState::SignedOut);
    assert_eq!(e.mgr.status_of(&google_adc::provider()).state, AuthState::SignedOut);
    assert!(matches!(e.adc().credential().await, Err(AuthError::NotSignedIn(_))));
    assert_eq!(fake.posts(), 0);

    // Control: opting in with MLC_SHELL_HOME makes the same home count (so the decoy would have been found).
    e.unset("GOOGLE_APPLICATION_CREDENTIALS");
    e.set("MLC_SHELL_HOME", &home.display().to_string());
    let src = e.adc().source().unwrap();
    assert_eq!(src.origin, mlc_auth::AdcOrigin::ShellFile("~/.zshrc".into()));
    std::fs::remove_file(home.join(".zshrc")).unwrap();
    // The shell scan is cached for a few seconds; a fresh manager sees the well-known file.
    e.adc().set_env(Some({
        let vars = e.vars.clone();
        Arc::new(move |k: &str| vars.lock().unwrap().get(k).cloned())
    }));
    assert_eq!(e.adc().source().unwrap().origin, mlc_auth::AdcOrigin::WellKnown);
}

#[tokio::test]
async fn other_file_types_are_refused_with_the_sentence() {
    let fake = fake_token_server().await;
    let e = env(&fake);
    write_adc(&e.adc_path, &format!(r#"{{"type":"service_account","private_key":"-----BEGIN {SECRET}","client_email":"sa@p.iam"}}"#));
    let want = "Malachite signs in with a user account. This file is a service_account";
    match e.adc().status() {
        AuthState::Error { message } => {
            assert!(message.starts_with(want), "{message}");
            assert!(message.contains("run `gcloud auth application-default login` or `agents-cli login -i`."));
            assert!(!message.contains(SECRET));
        }
        other => panic!("{other:?}"),
    }
    assert!(e.adc().credential().await.unwrap_err().to_string().contains(want));
    assert_eq!(fake.posts(), 0);
}

#[tokio::test]
async fn who_is_signed_in() {
    let fake = fake_token_server().await;
    let e = env(&fake);
    // Before a refresh: the file's account, else "Google account".
    assert_eq!(signed_in_account(&e.adc().status()), "Google account · project quota-proj");
    write_adc(&e.adc_path, &adc_json(REFRESH, Some("quota-proj"), "file@example.com"));
    assert_eq!(signed_in_account(&e.adc().status()), "file@example.com · project quota-proj");
    // After a refresh: the id_token's email wins.
    let c = e.adc().credential().await.unwrap();
    assert_eq!(c.account, "you@example.com");
    assert_eq!(signed_in_account(&e.adc().status()), "you@example.com · project quota-proj");
}

#[tokio::test]
async fn project_order_and_missing_project() {
    let fake = fake_token_server().await;
    let e = env(&fake);
    write_adc(&e.adc_path, &adc_json(REFRESH, None, ""));
    assert_eq!(e.adc().status(), AuthState::Error { message: google_adc::NO_PROJECT.into() });
    assert!(e.adc().credential().await.unwrap_err().to_string().contains("No Google Cloud project"));
    assert_eq!(fake.posts(), 0, "no network without a project");

    e.set("GOOGLE_CLOUD_PROJECT", "env-proj");
    let c = e.adc().credential().await.unwrap();
    assert_eq!((c.project.as_str(), c.quota_project.as_str()), ("env-proj", "env-proj"));

    let setting: SettingLookup = Arc::new(|k: &str| (k == "project").then(|| "setting-proj".to_string()));
    e.adc().set_settings(Some(setting));
    write_adc(&e.adc_path, &adc_json(REFRESH, Some("quota-proj"), ""));
    let c = e.adc().credential().await.unwrap();
    assert_eq!((c.project.as_str(), c.quota_project.as_str()), ("setting-proj", "quota-proj"));
}

#[tokio::test]
async fn force_refresh_replaces_only_the_rejected_token() {
    let fake = fake_token_server().await;
    let e = env(&fake);
    let a = e.adc().credential().await.unwrap();
    let b = e.adc().force_refresh(&a.token).await.unwrap();
    assert_eq!(fake.posts(), 2);
    assert_ne!(a.token, b.token);
    // A stale rejection (someone already refreshed): no new POST.
    let c = e.mgr.force_refresh(&google_adc::provider(), &a.token).await.unwrap();
    assert_eq!(fake.posts(), 2);
    assert_eq!(c.token, b.token);
}

#[tokio::test]
async fn the_manager_serves_the_row_without_keys() {
    let fake = fake_token_server().await;
    let e = env(&fake);
    let p = google_adc::provider();
    assert_eq!(p, ProviderId::Hosted("google-cloud".into()));
    let c = e.mgr.credential_slot(&p, None).await.unwrap();
    assert_eq!(c.kind, CredentialKind::OAuth);
    assert_eq!(c.account_id.as_deref(), Some("quota-proj"));
    assert!(c.token.starts_with(ACCESS_PREFIX));

    let err = e.mgr.set_api_key(&p, "AIzaSyFAKEFAKEFAKEFAKEFAKEFAKEFAKEFAKE00").unwrap_err();
    assert_eq!(err.to_string(), format!("config: {}", google_adc::SET_KEY_REFUSED));
    let err = e.mgr.set_key(&p, None, None, "AQ.fakefakefakefakefake", true).unwrap_err();
    assert!(err.to_string().contains("uses your Google sign-in, not a key"));

    let keys = e.mgr.key_slots(&p);
    assert!(keys.slots.is_empty());
    assert!(keys.signin_available);
    assert!(keys.signed_in.is_some());
    assert!(matches!(e.mgr.status_of(&p).state, AuthState::SignedIn { .. }));
}

#[tokio::test]
async fn the_token_url_override_needs_a_test_home() {
    let fake = fake_token_server().await;
    let e = env(&fake);
    assert_eq!(e.adc().token_url(), fake.url);
    e.set("MLC_GOOGLE_TOKEN_URL", "http://evil.example/token");
    assert_eq!(e.adc().token_url(), google_adc::DEFAULT_TOKEN_URL);
    e.set("MLC_GOOGLE_TOKEN_URL", &fake.url);
    e.unset("MLC_HOME");
    assert_eq!(e.adc().token_url(), google_adc::DEFAULT_TOKEN_URL);
}

#[tokio::test]
async fn bad_files_are_refused() {
    let fake = fake_token_server().await;
    let e = env(&fake);
    let status_msg = |e: &Env| match e.adc().status() {
        AuthState::Error { message } => message,
        other => panic!("{other:?}"),
    };
    std::fs::write(&e.adc_path, vec![b'x'; 70 * 1024]).unwrap();
    assert!(status_msg(&e).contains("too big"));
    std::fs::write(&e.adc_path, format!("{{ \"type\": \"authorized_user\", \"refresh_token\": \"{REFRESH}\" ")).unwrap();
    let m = status_msg(&e);
    assert!(m.contains("not valid JSON") && !m.contains(REFRESH), "{m}");
    write_adc(&e.adc_path, &adc_json(REFRESH, Some("p"), "").replace("googleapis.com", "example.test"));
    assert!(status_msg(&e).contains("example.test"));
    // A link out of the home folder is not followed.
    let outside = e.root.join("outside.json");
    write_adc(&outside, &adc_json(REFRESH, Some("p"), ""));
    let link = e.root.join("home/link.json");
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    e.set("MLC_GOOGLE_ADC", &link.display().to_string());
    assert!(status_msg(&e).contains("link to outside your home folder"));
    e.set("MLC_GOOGLE_ADC", &e.root.join("missing.json").display().to_string());
    assert!(status_msg(&e).contains("does not exist"));
}

#[tokio::test]
async fn no_secret_in_debug_or_errors() {
    let fake = fake_token_server().await;
    let e = env(&fake);
    let mut seen: Vec<String> = Vec::new();

    let c = e.adc().credential().await.unwrap();
    let access = c.token.clone();
    seen.push(format!("{c:?}"));
    seen.push(format!("{:?}", e.mgr.credential_slot(&google_adc::provider(), None).await.unwrap()));
    seen.push(format!("{:?}", mlc_auth::AdcFile::parse(&adc_json(REFRESH, Some("p"), "")).unwrap()));
    seen.push(format!("{:?}", e.adc().status()));
    seen.push(format!("{:?}", e.mgr.key_slots(&google_adc::provider())));

    // A token endpoint that echoes the secrets back in its error.
    fake.set_mode(Mode::EchoError);
    let err = e.adc().force_refresh(&access).await.unwrap_err();
    seen.push(err.to_string());
    seen.push(format!("{err:?}"));

    // An expired grant.
    fake.set_mode(Mode::InvalidGrant);
    let err = e.adc().force_refresh(&access).await.unwrap_err();
    seen.push(err.to_string());
    seen.push(format!("{err:?}"));
    seen.push(format!("{:?}", e.adc().status()));

    for s in &seen {
        for secret in [REFRESH, SECRET, access.as_str(), ACCESS_PREFIX] {
            assert!(!s.contains(secret), "secret {secret:?} leaked into {s:?}");
        }
    }
    assert!(seen.iter().any(|s| s.contains("internal")), "the echo error is still reported: {seen:?}");
}
