//! The Google sign-in target (`hosted:google-cloud`) against a local fake Vertex AI and a fake token endpoint
//! (docs/specs/gemini.md §4, package P3). The ADC file is made up and handed over with `MLC_GOOGLE_ADC` through an
//! environment map, under a temp `MLC_HOME`: the real sign-in is never read and Google is never called.

use super::vertex::*;
use super::*;
use mlc_auth::MemoryTokenStore;
use mlc_llm::Turn;
use mlc_protocol::providers::{ProviderKind, ReasoningDialect};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const REFRESH: &str = "1//fake-refresh-token-P3REFR";
const SECRET: &str = "fake-client-secret-P3SECR";
const CLIENT: &str = "fake-client.apps.googleusercontent.com";
const ACCESS: &str = "ya29.fake-access-P3-";
const PROJECT: &str = "my-proj";
const QUOTA: &str = "quota-proj";
const CHAT_PATH: &str = "/projects/{project}/locations/{location}/publishers/google/models/{model}:streamGenerateContent?alt=sse";

#[derive(Clone, Debug)]
struct Seen {
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

/// What the fake answers: status, extra headers, content type, body.
struct Answer {
    status: u16,
    headers: Vec<(&'static str, String)>,
    ctype: &'static str,
    body: String,
}

fn ok_sse(chunks: &[Value]) -> Answer { Answer { status: 200, headers: vec![], ctype: "text/event-stream", body: chunks.iter().map(|c| format!("data: {c}\r\n\r\n")).collect() } }

fn google_error(code: u16, status: &str, msg: &str, details: Value) -> Answer {
    Answer { status: code, headers: vec![], ctype: "application/json", body: json!({"error":{"code":code,"message":msg,"status":status,"details":details}}).to_string() }
}

fn hello() -> Answer { ok_sse(&[json!({"candidates":[{"content":{"role":"model","parts":[{"text":"Hello"}]},"finishReason":"STOP"}]})]) }

async fn read_req(sock: &mut TcpStream) -> Option<Seen> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let end = loop {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(chunk.get(..n)?);
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p + 4;
        }
    };
    let head = String::from_utf8_lossy(buf.get(..end)?).to_string();
    let mut lines = head.lines();
    let mut first = lines.next()?.split_whitespace();
    let (_method, path) = (first.next()?.to_string(), first.next()?.to_string());
    let headers: HashMap<String, String> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
    let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    while buf.len() < end + len {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(chunk.get(..n)?);
    }
    Some(Seen { path, headers, body: String::from_utf8_lossy(buf.get(end..).unwrap_or_default()).to_string() })
}

/// A fake Google: `/token` hands out `ya29.fake-access-P3-<n>`; everything else goes to `handler`, which sees the
/// requests made so far (this one included). Returns the base URL, the Vertex requests and the token count.
struct Fake {
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
    tokens: Arc<AtomicUsize>,
}

impl Fake {
    fn seen(&self) -> Vec<Seen> { self.seen.lock().unwrap().clone() }
    fn paths(&self) -> Vec<String> { self.seen().into_iter().map(|s| s.path).collect() }
}

async fn fake(handler: impl Fn(&Seen, usize) -> Answer + Send + Sync + 'static) -> Fake {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let tokens = Arc::new(AtomicUsize::new(0));
    let (s2, t2, handler) = (seen.clone(), tokens.clone(), Arc::new(handler));
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = l.accept().await else { return };
            let (seen, tokens, handler) = (s2.clone(), t2.clone(), handler.clone());
            tokio::spawn(async move {
                let Some(req) = read_req(&mut sock).await else { return };
                let a = if req.path == "/token" {
                    assert!(req.body.contains("grant_type=refresh_token"), "{}", req.path);
                    let n = tokens.fetch_add(1, Ordering::SeqCst) + 1;
                    Answer { status: 200, headers: vec![], ctype: "application/json", body: json!({"access_token": format!("{ACCESS}{n}"), "expires_in": 3600}).to_string() }
                } else {
                    let n = {
                        let mut s = seen.lock().unwrap();
                        s.push(req.clone());
                        s.len()
                    };
                    handler(&req, n)
                };
                let extra: String = a.headers.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
                let resp = format!("HTTP/1.1 {} X\r\nContent-Type: {}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{}", a.status, a.ctype, a.body.len(), a.body);
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    Fake { url, seen, tokens }
}

fn cloud_row(base: &str) -> &'static ProviderEntry {
    Box::leak(Box::new(ProviderEntry {
        slug: "google-cloud".into(),
        name: "Google Cloud (signed in)".into(),
        kind: ProviderKind::Chat,
        vendor_ids: vec!["google".into()],
        credentials: Some("google_adc".into()),
        direct: Some(DirectApi {
            base_url: base.into(),
            api: ApiStyle::GeminiGenerateContent,
            auth: AuthStyle::Bearer,
            models_path: None,
            chat_path: Some(CHAT_PATH.into()),
            dialect: ReasoningDialect::GeminiThinking,
            headers: vec![],
            docs_url: None,
            notes: None,
        }),
        ..Default::default()
    }))
}

/// A signed-in manager: a fake ADC file under a temp `MLC_HOME`, the token endpoint on the fake, the project set.
struct Signed {
    _dir: tempfile::TempDir,
    auth: AuthManager,
    settings: Arc<Mutex<HashMap<String, String>>>,
}

impl Signed {
    fn set(&self, k: &str, v: &str) { self.settings.lock().unwrap().insert(k.into(), v.into()); }
}

fn signed_in(fake: &Fake) -> Signed {
    let dir = tempfile::tempdir().unwrap();
    let adc = dir.path().join("adc.json");
    std::fs::write(
        &adc,
        json!({"type":"authorized_user","client_id":CLIENT,"client_secret":SECRET,"refresh_token":REFRESH,"quota_project_id":QUOTA,"account":"you@example.com"}).to_string(),
    )
    .unwrap();
    let env: HashMap<String, String> = [
        ("MLC_HOME", dir.path().join("data").display().to_string()),
        ("HOME", dir.path().display().to_string()),
        ("MLC_GOOGLE_ADC", adc.display().to_string()),
        ("MLC_GOOGLE_TOKEN_URL", format!("{}/token", fake.url)),
        ("MLC_GOOGLE_SERVICE_USAGE_URL", format!("{}/su/v1", fake.url)),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    let auth = AuthManager::new(vec![], Arc::new(MemoryTokenStore::new()));
    let g = auth.google_adc();
    g.set_env(Some(Arc::new(move |k: &str| env.get(k).cloned())));
    let settings = Arc::new(Mutex::new(HashMap::from([("project".to_string(), PROJECT.to_string())])));
    let s2 = settings.clone();
    g.set_settings(Some(Arc::new(move |k: &str| s2.lock().unwrap().get(k).cloned())));
    Signed { _dir: dir, auth, settings }
}

fn chat_for(fake: &Fake, s: &Signed) -> GeminiChat { GeminiChat::new(cloud_row(&format!("{}/v1", fake.url)), s.auth.clone()) }

fn req(model: &str) -> ChatRequest {
    ChatRequest {
        model: model.into(),
        system: "You are a test.".into(),
        turns: vec![Turn::user("hi")],
        tools: vec![],
        reasoning_effort: None,
        max_output_tokens: None,
        session_key: Some("s1".into()),
        extras: Default::default(),
    }
}

async fn run(chat: &GeminiChat, r: ChatRequest) -> Vec<LlmResult<ChatEvent>> { chat.stream(r).await.unwrap().collect().await }

async fn err(chat: &GeminiChat, r: ChatRequest) -> LlmError {
    match chat.stream(r).await {
        Err(e) => e,
        Ok(_) => panic!("expected an error"),
    }
}

fn waits(chat: &GeminiChat) -> Vec<Duration> { chat.clock.waits.lock().unwrap().clone() }

/// No secret of the fake sign-in in `text`.
fn assert_clean(text: &str) {
    for s in [REFRESH, SECRET, ACCESS] {
        assert!(!text.contains(s), "a secret leaked: {text}");
    }
}

fn path_location(path: &str) -> String { path.split("/locations/").nth(1).and_then(|r| r.split('/').next()).unwrap_or_default().to_string() }

// ───────────────────────────── addresses and headers ─────────────────────────────

#[test]
fn the_url_for_global_and_for_a_region() {
    let base = "https://aiplatform.googleapis.com/v1";
    assert_eq!(
        chat_url(base, CHAT_PATH, PROJECT, "global", "gemini-3.5-flash"),
        "https://aiplatform.googleapis.com/v1/projects/my-proj/locations/global/publishers/google/models/gemini-3.5-flash:streamGenerateContent?alt=sse"
    );
    assert_eq!(
        chat_url(base, CHAT_PATH, PROJECT, "us-central1", "gemini-3.5-flash"),
        "https://us-central1-aiplatform.googleapis.com/v1/projects/my-proj/locations/us-central1/publishers/google/models/gemini-3.5-flash:streamGenerateContent?alt=sse"
    );
    // A regional base goes back to the global host for `global`; another host (a proxy, a test) is left alone.
    assert_eq!(base_for_location("https://europe-west4-aiplatform.googleapis.com/v1", "global"), "https://aiplatform.googleapis.com/v1");
    assert_eq!(base_for_location("http://127.0.0.1:9/v1", "us-central1"), "http://127.0.0.1:9/v1");
    assert_eq!(base_for_location("https://evil.example/aiplatform.googleapis.com", "us-central1"), "https://evil.example/aiplatform.googleapis.com");
}

#[tokio::test]
async fn a_turn_goes_to_the_project_and_location_with_the_bearer_and_the_quota_project() {
    let f = fake(|_, _| hello()).await;
    let s = signed_in(&f);
    let chat = chat_for(&f, &s);
    assert_eq!(chat.provider(), ProviderId::Hosted("google-cloud".into()));
    let out = run(&chat, req("gemini-3.5-flash")).await;
    assert!(out.iter().any(|e| matches!(e, Ok(ChatEvent::TextDelta { text }) if text == "Hello")), "{out:?}");
    let seen = f.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/v1/projects/my-proj/locations/global/publishers/google/models/gemini-3.5-flash:streamGenerateContent?alt=sse");
    assert_eq!(seen[0].headers.get("authorization").map(String::as_str), Some(format!("Bearer {ACCESS}1").as_str()));
    assert_eq!(seen[0].headers.get("x-goog-user-project").map(String::as_str), Some(QUOTA));
    assert_eq!(seen[0].headers.get("accept").map(String::as_str), Some("text/event-stream"));
    assert!(!seen[0].headers.contains_key("x-goog-api-key"));
    assert!(seen[0].body.contains("\"contents\""));

    // A second turn reuses the token; a location setting changes the path.
    s.set("location", "europe-west4");
    run(&chat, req("gemini-3.5-flash")).await;
    assert_eq!(f.tokens.load(Ordering::SeqCst), 1, "one refresh for two turns");
    assert_eq!(path_location(&f.paths()[1]), "europe-west4");
    // A location that could change the host is ignored.
    s.set("location", "x.evil/");
    run(&chat, req("gemini-3.5-flash")).await;
    assert_eq!(path_location(&f.paths()[2]), "global");
}

#[tokio::test]
async fn signed_out_says_how_to_sign_in() {
    let f = fake(|_, _| hello()).await;
    let dir = tempfile::tempdir().unwrap();
    let auth = AuthManager::new(vec![], Arc::new(MemoryTokenStore::new()));
    let home = dir.path().display().to_string();
    auth.google_adc().set_env(Some(Arc::new(move |k: &str| match k {
        "MLC_HOME" => Some(format!("{home}/data")),
        "HOME" => Some(home.clone()),
        _ => None,
    })));
    let chat = GeminiChat::new(cloud_row(&format!("{}/v1", f.url)), auth);
    assert!(matches!(err(&chat, req("gemini-3.5-flash")).await, LlmError::Unauthorized(m) if m.contains("agents-cli login -i")));
    assert!(f.seen().is_empty());
}

// ───────────────────────────── 429 ─────────────────────────────

fn busy(retry_delay: Option<&str>) -> Answer {
    let details = match retry_delay {
        Some(d) => json!([{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay": d}]),
        None => json!([]),
    };
    google_error(429, "RESOURCE_EXHAUSTED", "Resource exhausted, please try again later.", details)
}

#[tokio::test]
async fn two_429s_then_an_answer_wait_what_google_says() {
    let f = fake(|_, n| match n {
        1 => Answer { headers: vec![("Retry-After", "3".into())], ..busy(None) },
        2 => busy(Some("5s")),
        _ => hello(),
    })
    .await;
    let s = signed_in(&f);
    let chat = chat_for(&f, &s);
    let out = run(&chat, req("gemini-3.5-flash")).await;
    assert!(out.iter().any(|e| matches!(e, Ok(ChatEvent::TextDelta { .. }))));
    assert_eq!(f.seen().len(), 3);
    assert_eq!(waits(&chat), [Duration::from_secs(3), Duration::from_secs(5)]);
}

#[tokio::test]
async fn without_a_hint_the_backoff_is_2_4_8_seconds_then_rate_limited() {
    let f = fake(|_, _| busy(None)).await;
    let s = signed_in(&f);
    let chat = chat_for(&f, &s);
    let e = err(&chat, req("gemini-3.5-flash")).await;
    assert!(matches!(&e, LlmError::RateLimited { message, retry_after_ms: Some(_) } if message.contains("busy (429)") && message.contains("retried 3 times")), "{e:?}");
    assert_eq!(f.seen().len(), 4, "the first try and three retries");
    let w = waits(&chat);
    assert_eq!(w.len(), 3);
    for (got, base) in w.iter().zip([2.0, 4.0, 8.0]) {
        let s = got.as_secs_f64();
        assert!(s >= base * 0.75 - 1e-6 && s <= base * 1.25 + 1e-6, "{s} not within 25% of {base}");
    }
}

#[tokio::test]
async fn a_wait_past_45_seconds_goes_to_the_agent_loop() {
    let f = fake(|_, _| Answer { headers: vec![("Retry-After", "60".into())], ..busy(None) }).await;
    let s = signed_in(&f);
    let chat = chat_for(&f, &s);
    let e = err(&chat, req("gemini-3.5-flash")).await;
    assert!(matches!(&e, LlmError::RateLimited { retry_after_ms: Some(60_000), message } if message.contains("busy (429)") && !message.contains("retried")), "{e:?}");
    assert_eq!(f.seen().len(), 1);
    assert!(waits(&chat).is_empty());

    // Waits of 25 s: the second would pass 45 s in all.
    let f = fake(|_, _| busy(Some("25s"))).await;
    let s = signed_in(&f);
    let chat = chat_for(&f, &s);
    assert!(matches!(err(&chat, req("gemini-3.5-flash")).await, LlmError::RateLimited { retry_after_ms: Some(25_000), message } if message.contains("retried once")));
    assert_eq!(waits(&chat), [Duration::from_secs(25)]);
}

#[tokio::test]
async fn a_stream_that_sent_text_is_never_retried() {
    let f = fake(|_, _| {
        let mut a = ok_sse(&[json!({"candidates":[{"content":{"role":"model","parts":[{"text":"Half"}]}}]})]);
        a.body.push_str(&format!("data: {}\r\n\r\n", json!({"error":{"code":429,"message":"Resource exhausted","status":"RESOURCE_EXHAUSTED"}})));
        a
    })
    .await;
    let s = signed_in(&f);
    let chat = chat_for(&f, &s);
    let out = run(&chat, req("gemini-3.5-flash")).await;
    assert!(matches!(out.first(), Some(Ok(ChatEvent::TextDelta { text })) if text == "Half"));
    assert!(matches!(out.last(), Some(Err(LlmError::RateLimited { .. }))), "{out:?}");
    assert_eq!(f.seen().len(), 1);
    assert!(waits(&chat).is_empty());
}

#[tokio::test]
async fn key_rows_retry_429s_too() {
    let f = fake(|_, n| if n == 1 { busy(Some("1s")) } else { hello() }).await;
    let row = key_row(&f.url);
    let auth = AuthManager::new(vec![], Arc::new(MemoryTokenStore::new()));
    auth.set_api_key(&ProviderId::from_slug("google-ai-studio"), "AIzaSyMadeUpStudioKeyForTheTests012345").unwrap();
    let chat = GeminiChat::new(row, auth);
    run(&chat, req("gemini-3.5-flash")).await;
    assert_eq!(f.seen().len(), 2);
    assert_eq!(waits(&chat), [Duration::from_secs(1)]);
    assert!(f.seen()[1].headers.contains_key("x-goog-api-key"));
}

fn key_row(base: &str) -> &'static ProviderEntry {
    Box::leak(Box::new(ProviderEntry {
        slug: "google-ai-studio".into(),
        name: "Google AI Studio".into(),
        kind: ProviderKind::Chat,
        vendor_ids: vec!["google".into()],
        direct: Some(DirectApi {
            base_url: base.into(),
            api: ApiStyle::GeminiGenerateContent,
            auth: AuthStyle::Header { name: "x-goog-api-key".into() },
            models_path: None,
            chat_path: None,
            dialect: ReasoningDialect::GeminiThinking,
            headers: vec![],
            docs_url: None,
            notes: None,
        }),
        ..Default::default()
    }))
}

// ───────────────────────────── 401 and 404 ─────────────────────────────

#[tokio::test]
async fn a_401_refreshes_the_token_and_tries_once_more() {
    let f = fake(|r, _| {
        if r.headers.get("authorization").is_some_and(|a| a.ends_with("P3-1")) {
            google_error(401, "UNAUTHENTICATED", "Request had invalid authentication credentials.", json!([]))
        } else {
            hello()
        }
    })
    .await;
    let s = signed_in(&f);
    let chat = chat_for(&f, &s);
    let out = run(&chat, req("gemini-3.5-flash")).await;
    assert!(out.iter().any(|e| matches!(e, Ok(ChatEvent::TextDelta { .. }))));
    assert_eq!(f.tokens.load(Ordering::SeqCst), 2);
    let auths: Vec<String> = f.seen().iter().map(|s| s.headers["authorization"].clone()).collect();
    assert_eq!(auths, [format!("Bearer {ACCESS}1"), format!("Bearer {ACCESS}2")]);

    // Refused twice: the sign-in sentence, no third try.
    let f = fake(|_, _| google_error(401, "UNAUTHENTICATED", &format!("bad token {ACCESS}9"), json!([]))).await;
    let s = signed_in(&f);
    let chat = chat_for(&f, &s);
    let e = err(&chat, req("gemini-3.5-flash")).await;
    assert!(matches!(&e, LlmError::Unauthorized(m) if m == SIGN_IN_REFUSED), "{e:?}");
    assert_eq!(f.seen().len(), 2);
    assert_clean(&format!("{e} {e:?}"));
}

#[tokio::test]
async fn a_model_not_served_in_global_goes_to_the_fallback_region_and_is_remembered() {
    let f = fake(|r, _| {
        if path_location(&r.path) == "global" {
            google_error(404, "NOT_FOUND", "Publisher Model `projects/123456789012/locations/global/publishers/google/models/gemini-x` was not found or your project does not have access to it.", json!([]))
        } else {
            hello()
        }
    })
    .await;
    let s = signed_in(&f);
    let chat = chat_for(&f, &s);
    run(&chat, req("gemini-2.5-flash-image")).await;
    run(&chat, req("gemini-2.5-flash-image")).await;
    let locs: Vec<String> = f.paths().iter().map(|p| path_location(p)).collect();
    assert_eq!(locs, ["global", "us-central1", "us-central1"], "the second turn goes to the region directly");

    // A fallback setting is used; a 404 there too is the sentence with the known models.
    let f = fake(|_, _| google_error(404, "NOT_FOUND", "Publisher Model `projects/123456789012/locations/x` was not found.", json!([]))).await;
    let s = signed_in(&f);
    s.set("fallback_location", "europe-west1");
    let chat = chat_for(&f, &s);
    let e = err(&chat, req("gemini-9-nope")).await;
    assert!(
        matches!(&e, LlmError::Http { status: 404, body } if body.starts_with("`gemini-9-nope` is not available in europe-west1 for project my-proj.") && body.contains("gemini-3.1-pro") && !body.contains("123456789012")),
        "{e:?}"
    );
    assert_eq!(f.seen().len(), 2);

    // A region the person chose is not left for another.
    let f = fake(|_, _| google_error(404, "NOT_FOUND", "not found", json!([]))).await;
    let s = signed_in(&f);
    s.set("location", "asia-northeast1");
    let chat = chat_for(&f, &s);
    assert!(matches!(err(&chat, req("gemini-3.5-flash")).await, LlmError::Http { status: 404, body } if body.contains("in asia-northeast1")));
    assert_eq!(f.seen().len(), 1);
}

// ───────────────────────────── 403 sentences ─────────────────────────────

#[tokio::test]
async fn google_403s_become_sentences_that_say_what_to_do() {
    let f = fake(|r, _| {
        let model = r.path.split("/models/").nth(1).and_then(|m| m.split(':').next()).unwrap_or_default().to_string();
        match model.as_str() {
            "m-disabled" => google_error(
                403,
                "PERMISSION_DENIED",
                "Vertex AI API has not been used in project 123456789012 before or it is disabled.",
                json!([{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"SERVICE_DISABLED","domain":"googleapis.com","metadata":{"service":"aiplatform.googleapis.com","consumer":"projects/123456789012"}}]),
            ),
            "m-quota" => google_error(
                403,
                "PERMISSION_DENIED",
                "Caller does not have required permission to use project quota-proj. Grant the caller the roles/serviceusage.serviceUsageConsumer role.",
                json!([{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"USER_PROJECT_DENIED"}]),
            ),
            "m-iam" => google_error(
                403,
                "PERMISSION_DENIED",
                "Permission 'aiplatform.endpoints.predict' denied on resource '//aiplatform.googleapis.com/projects/my-proj/locations/global/publishers/google/models/m-iam'.",
                json!([{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"IAM_PERMISSION_DENIED"}]),
            ),
            "m-billing" => google_error(403, "PERMISSION_DENIED", "This API method requires billing to be enabled.", json!([{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"BILLING_DISABLED"}])),
            _ => google_error(403, "PERMISSION_DENIED", "Permission denied on resource projects/123456789012.", json!([])),
        }
    })
    .await;
    let s = signed_in(&f);
    let chat = chat_for(&f, &s);
    let body = |e: LlmError| match e {
        LlmError::Http { status: 403, body } => body,
        other => panic!("{other:?}"),
    };
    let off = body(err(&chat, req("m-disabled")).await);
    assert_eq!(off, "The Vertex AI API is off in project my-proj. Turn it on: https://console.cloud.google.com/apis/library/aiplatform.googleapis.com?project=my-proj");
    // The provider page reads the service and project from it to offer "Turn it on".
    assert_eq!(mlc_protocol::keys::disabled_api_in(&off), Some(("aiplatform.googleapis.com".into(), "my-proj".into())));
    assert_eq!(body(err(&chat, req("m-quota")).await), "Your account may not bill project my-proj. Ask for the Service Usage Consumer role, or pick another project.");
    assert_eq!(body(err(&chat, req("m-iam")).await), "Your account lacks the Vertex AI User role (roles/aiplatform.user) in project my-proj.");
    assert_eq!(body(err(&chat, req("m-billing")).await), "Billing is off for project my-proj.");
    let other = body(err(&chat, req("m-other")).await);
    assert!(other.contains("my-proj") && !other.contains("123456789012") && !other.contains("key"), "{other}");
    assert_clean(&other);
}

// ───────────────────────────── models ─────────────────────────────

#[tokio::test]
async fn the_model_list_is_paged_filtered_and_falls_back_to_the_curated_one() {
    let f = fake(|r, _| {
        let page = |models: &[&str], next: Option<&str>| {
            let items: Vec<Value> = models.iter().map(|m| json!({"name": format!("publishers/google/models/{m}"), "versionId": "001"})).collect();
            let mut v = json!({"publisherModels": items});
            if let Some(n) = next {
                v["nextPageToken"] = json!(n);
            }
            Answer { status: 200, headers: vec![], ctype: "application/json", body: v.to_string() }
        };
        if r.path.contains("pageToken=p2") {
            page(&["gemini-3.1-flash-image", "gemini-3.5-flash", "gemini-2.5-flash-preview-tts"], None)
        } else {
            page(&["gemini-3.5-flash", "gemini-embedding-001", "imagen-4.0-generate-001", "veo-3.0-generate-001", "gemini-live-2.5-flash", "text-bison"], Some("p2"))
        }
    })
    .await;
    let s = signed_in(&f);
    let chat = chat_for(&f, &s);
    let list = chat.models().await.unwrap();
    assert_eq!(list.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["gemini-3.5-flash", "gemini-3.1-flash-image"]);
    assert!(list.iter().all(|m| m.provider == ProviderId::Hosted("google-cloud".into())));
    let img = &list[1];
    assert!(img.caps.output_modalities.iter().any(|m| m == "image") && img.caps.output_modalities.iter().any(|m| m == "text") && img.caps.tools == Some(false));
    assert_eq!(list[0].caps.tools, Some(true));
    assert_eq!(f.paths(), ["/v1beta1/publishers/google/models?pageSize=200", "/v1beta1/publishers/google/models?pageSize=200&pageToken=p2"]);
    assert_eq!(f.seen()[0].headers.get("x-goog-user-project").map(String::as_str), Some(QUOTA));
    // Cached: no new request.
    chat.models().await.unwrap();
    assert_eq!(f.seen().len(), 2);

    // Refused: the curated list, never empty, and not cached.
    let f = fake(|_, _| google_error(403, "PERMISSION_DENIED", "nope", json!([]))).await;
    let s = signed_in(&f);
    let chat = chat_for(&f, &s);
    let list = chat.models().await.unwrap();
    assert_eq!(list.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), VERTEX_MODELS);
    assert!(VERTEX_MODELS.contains(&"gemini-3.1-pro"));
    chat.models().await.unwrap();
    assert_eq!(f.seen().len(), 2, "a failure is not cached");
}

// ───────────────────────────── images ─────────────────────────────

#[tokio::test]
async fn an_image_model_answer_becomes_media() {
    let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    png.extend_from_slice(b"\0\0\0\rIHDR rest of a made-up image");
    let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &png);
    let f = fake(move |_, _| {
        ok_sse(&[json!({"candidates":[{"content":{"role":"model","parts":[{"text":"Here it is."},{"inlineData":{"mimeType":"image/png","data": b64}}]},"finishReason":"STOP"}]})])
    })
    .await;
    let s = signed_in(&f);
    let chat = chat_for(&f, &s);
    let out = run(&chat, req("gemini-3.1-flash-image")).await;
    assert!(out.iter().any(|e| matches!(e, Ok(ChatEvent::Media { .. }))), "{out:?}");
    let body: Value = serde_json::from_str(&f.seen()[0].body).unwrap();
    assert_eq!(body["generationConfig"]["responseModalities"], json!(["TEXT", "IMAGE"]));
    assert!(body.get("tools").is_none());
}

// ───────────────────────────── test sign-in ─────────────────────────────

#[tokio::test]
async fn test_sign_in_counts_tokens_and_says_who() {
    let f = fake(|r, _| {
        if r.path.ends_with(":countTokens") {
            Answer { status: 200, headers: vec![], ctype: "application/json", body: json!({"totalTokens": 1}).to_string() }
        } else {
            google_error(500, "INTERNAL", "unexpected", json!([]))
        }
    })
    .await;
    let s = signed_in(&f);
    let row = cloud_row(&format!("{}/v1", f.url));
    let said = test_sign_in(&s.auth, row).await.unwrap();
    assert!(said.contains("you@example.com") && said.contains("project my-proj") && said.contains("global"), "{said}");
    assert_clean(&said);
    assert_eq!(f.paths(), ["/v1/projects/my-proj/locations/global/publishers/google/models/gemini-3.8-flash:countTokens"]);
    assert_eq!(f.tokens.load(Ordering::SeqCst), 1);

    let f = fake(|_, _| google_error(403, "PERMISSION_DENIED", "billing", json!([{"reason":"BILLING_DISABLED"}]))).await;
    let s = signed_in(&f);
    let e = test_sign_in(&s.auth, cloud_row(&format!("{}/v1", f.url))).await.unwrap_err();
    assert!(matches!(&e, LlmError::Http { body, .. } if body == "Billing is off for project my-proj."));
}

// ───────────────────────────── turning the Vertex AI API on ─────────────────────────────

mod enable_api {
    use super::*;
    use crate::gemini::service_usage::{EnableOptions, enable_vertex_api};
    use mlc_protocol::keys::ApiEnableOutcome as O;

    const SERVICE: &str = "/su/v1/projects/my-proj/services/aiplatform.googleapis.com";

    fn quick() -> EnableOptions { EnableOptions { poll_every: Duration::from_millis(20), give_up_after: Duration::from_millis(400) } }

    fn json_answer(status: u16, v: Value) -> Answer { Answer { status, headers: vec![], ctype: "application/json", body: v.to_string() } }

    #[tokio::test]
    async fn already_on_asks_nothing_more() {
        let f = fake(|r, _| if r.path == SERVICE { json_answer(200, json!({"state":"ENABLED"})) } else { google_error(500, "INTERNAL", "unexpected", json!([])) }).await;
        let s = signed_in(&f);
        let a = enable_vertex_api(&s.auth, quick()).await;
        assert_eq!(a.outcome, O::AlreadyOn, "{a:?}");
        assert_eq!((a.service.as_str(), a.project.as_str()), ("aiplatform.googleapis.com", "my-proj"));
        assert_eq!(f.paths(), [SERVICE]);
    }

    #[tokio::test]
    async fn enable_then_follow_the_operation_until_done() {
        let polls = Arc::new(AtomicUsize::new(0));
        let p2 = polls.clone();
        let f = fake(move |r, _| match r.path.as_str() {
            SERVICE => json_answer(200, json!({"state":"DISABLED"})),
            p if p == format!("{SERVICE}:enable") => json_answer(200, json!({"name":"operations/acf.p2-123","done":false})),
            "/su/v1/operations/acf.p2-123" => {
                let n = p2.fetch_add(1, Ordering::SeqCst) + 1;
                json_answer(200, json!({"name":"operations/acf.p2-123","done": n >= 2, "response": {"service": {"state":"ENABLED"}}}))
            }
            _ => google_error(500, "INTERNAL", "unexpected", json!([])),
        })
        .await;
        let s = signed_in(&f);
        let a = enable_vertex_api(&s.auth, quick()).await;
        assert_eq!(a.outcome, O::Done, "{a:?}");
        assert!(a.is_on() && a.message.contains("is on in project my-proj"), "{}", a.message);
        assert_clean(&a.message);
        let seen = f.seen();
        assert_eq!(seen.iter().map(|s| s.path.as_str()).collect::<Vec<_>>(), [
            SERVICE,
            &format!("{SERVICE}:enable"),
            "/su/v1/operations/acf.p2-123",
            "/su/v1/operations/acf.p2-123"
        ]);
        let post = &seen[1];
        assert_eq!(post.headers.get("x-goog-user-project").map(String::as_str), Some(QUOTA));
        assert!(post.headers.get("authorization").is_some_and(|h| h.starts_with(&format!("Bearer {ACCESS}"))));
    }

    #[tokio::test]
    async fn permission_denied_names_the_role() {
        let f = fake(|_, _| google_error(403, "PERMISSION_DENIED", "Permission denied to enable service [aiplatform.googleapis.com]", json!([{"reason":"AUTH_PERMISSION_DENIED"}]))).await;
        let s = signed_in(&f);
        let a = enable_vertex_api(&s.auth, quick()).await;
        assert_eq!(a.outcome, O::PermissionDenied, "{a:?}");
        assert!(a.message.contains("roles/serviceusage.serviceUsageAdmin") && a.message.contains("my-proj"), "{}", a.message);
        assert!(a.link.as_deref().is_some_and(|l| l.contains("apis/library/aiplatform.googleapis.com?project=my-proj")));
    }

    #[tokio::test]
    async fn billing_needed_links_the_billing_page() {
        let f = fake(|r, _| match r.path.as_str() {
            SERVICE => json_answer(200, json!({"state":"DISABLED"})),
            _ => google_error(400, "FAILED_PRECONDITION", "Billing must be enabled for activation of service 'aiplatform.googleapis.com'.", json!([])),
        })
        .await;
        let s = signed_in(&f);
        let a = enable_vertex_api(&s.auth, quick()).await;
        assert_eq!(a.outcome, O::BillingNeeded, "{a:?}");
        assert_eq!(a.link.as_deref(), Some("https://console.cloud.google.com/billing/linkedaccount?project=my-proj"));

        // The same said by a finished operation.
        let f = fake(|r, _| match r.path.as_str() {
            SERVICE => json_answer(200, json!({"state":"DISABLED"})),
            _ => json_answer(200, json!({"name":"operations/x","done":true,"error":{"code":9,"message":"Billing account for project is not found."}})),
        })
        .await;
        let s = signed_in(&f);
        assert_eq!(enable_vertex_api(&s.auth, quick()).await.outcome, O::BillingNeeded);
    }

    #[tokio::test]
    async fn a_slow_operation_is_left_with_a_sentence() {
        let f = fake(|r, _| match r.path.as_str() {
            SERVICE => json_answer(200, json!({"state":"DISABLED"})),
            _ => json_answer(200, json!({"name":"operations/slow","done":false})),
        })
        .await;
        let s = signed_in(&f);
        let started = Instant::now();
        let a = enable_vertex_api(&s.auth, quick()).await;
        assert_eq!(a.outcome, O::StillWorking, "{a:?}");
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(a.message.contains("Try again in a minute"), "{}", a.message);
    }

    #[tokio::test]
    async fn signed_out_asks_google_nothing() {
        let f = fake(|_, _| google_error(500, "INTERNAL", "unexpected", json!([]))).await;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().display().to_string();
        let auth = AuthManager::new(vec![], Arc::new(MemoryTokenStore::new()));
        auth.google_adc().set_env(Some(Arc::new(move |k: &str| (k == "MLC_HOME").then(|| home.clone()))));
        let a = enable_vertex_api(&auth, quick()).await;
        assert_eq!(a.outcome, O::NotSignedIn, "{a:?}");
        assert!(a.message.contains("agents-cli login -i"));
        assert!(f.paths().is_empty() && f.tokens.load(Ordering::SeqCst) == 0);
    }

    #[test]
    fn the_service_usage_url_is_overridden_only_under_mlc_home() {
        let auth = AuthManager::new(vec![], Arc::new(MemoryTokenStore::new()));
        let g = auth.google_adc();
        g.set_env(Some(Arc::new(|k: &str| (k == "MLC_GOOGLE_SERVICE_USAGE_URL").then(|| "http://127.0.0.1:9/su".to_string()))));
        assert_eq!(g.service_usage_url(), "https://serviceusage.googleapis.com/v1");
        g.set_env(Some(Arc::new(|k: &str| match k {
            "MLC_HOME" => Some("/tmp/x".into()),
            "MLC_GOOGLE_SERVICE_USAGE_URL" => Some("http://example.com/su".into()),
            _ => None,
        })));
        assert_eq!(g.service_usage_url(), "https://serviceusage.googleapis.com/v1", "plain http elsewhere is refused");
        g.set_env(Some(Arc::new(|k: &str| match k {
            "MLC_HOME" => Some("/tmp/x".into()),
            "MLC_GOOGLE_SERVICE_USAGE_URL" => Some("http://127.0.0.1:9/su/".into()),
            _ => None,
        })));
        assert_eq!(g.service_usage_url(), "http://127.0.0.1:9/su");
    }
}
