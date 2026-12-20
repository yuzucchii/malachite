//! `hosted:google-cloud` through the daemon (docs/specs/gemini.md §5): the backend exists only while signed in and
//! follows a sign-in made after start; the status lines; the settings; `SetKey` refused; "test sign-in"; the helper
//! and image-maker order; and an image child on the signed-in provider that posts its picture.
//!
//! Everything is fake: the ADC file (`MLC_GOOGLE_ADC`), Google's token endpoint (`MLC_GOOGLE_TOKEN_URL`) and Vertex AI
//! (the row's base URL) are on this machine. The real `~/.config/gcloud` is never read: `MLC_HOME` is set and
//! `MLC_SHELL_HOME` is not. The tests share the process environment, so they take turns.

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_protocol::tuning::settings;
use mlc_protocol::*;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const REFRESH: &str = "fake-refresh-1//0gZZtopsecretREFRESH";
const SECRET: &str = "fake-client-secret-GOCSPX-zzzz";
const ACCESS: &str = "ya29.fake-access-token-QQQQ";
const PROJECT: &str = "fake-project-1";
const EMAIL: &str = "you@example.com";
const IMAGE_MODEL: &str = "gemini-3.1-flash-image";

/// The tests change process-wide variables (`MLC_GOOGLE_ADC`, `MLC_GOOGLE_TOKEN_URL`): one at a time.
fn serial() -> &'static tokio::sync::Mutex<()> {
    static M: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    M.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// One MLC_HOME per test binary, and no Google variable of the machine running the tests.
fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcgcloud").tempdir().unwrap().keep().canonicalize().unwrap();
        // SAFETY: set once before any daemon starts; the tests take turns (`serial`).
        unsafe {
            std::env::set_var("MLC_HOME", dir.join("mlc"));
            for v in ["MLC_SHELL_HOME", "MLC_GOOGLE_ADC", "MLC_GOOGLE_TOKEN_URL", "MLC_GOOGLE_SERVICE_USAGE_URL", "GOOGLE_APPLICATION_CREDENTIALS", "GOOGLE_CLOUD_PROJECT", "GOOGLE_CLOUD_LOCATION"] {
                std::env::remove_var(v);
            }
        }
        dir
    })
}

fn set_env(k: &str, v: Option<&str>) {
    // SAFETY: under `serial`, no other test of this binary reads the environment meanwhile.
    unsafe {
        match v {
            Some(v) => std::env::set_var(k, v),
            None => std::env::remove_var(k),
        }
    }
}

// ───────────────────────────── base64 for the fakes ─────────────────────────────

fn b64(data: &[u8], url: bool) -> String {
    let abc: &[u8] = if url { b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_" } else { b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/" };
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let n = (chunk[0] as u32) << 16 | (*chunk.get(1).unwrap_or(&0) as u32) << 8 | *chunk.get(2).unwrap_or(&0) as u32;
        for i in 0..=chunk.len() {
            out.push(abc[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
        if !url {
            for _ in chunk.len()..3 {
                out.push('=');
            }
        }
    }
    out
}

/// A 1x1 PNG, built by hand.
fn tiny_png() -> Vec<u8> {
    fn crc(data: &[u8]) -> u32 {
        let mut c = 0xFFFF_FFFFu32;
        for b in data {
            c ^= *b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
        }
        !c
    }
    fn chunk(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = (body.len() as u32).to_be_bytes().to_vec();
        let mut i = kind.to_vec();
        i.extend_from_slice(body);
        v.extend_from_slice(&i);
        v.extend_from_slice(&crc(&i).to_be_bytes());
        v
    }
    let raw = [0u8, 30, 120, 200];
    let mut z = vec![0x78, 0x01, 1, 4, 0, !4u8, 0xFF];
    z.extend_from_slice(&raw);
    let (mut a, mut b) = (1u32, 0u32);
    for x in raw {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    z.extend_from_slice(&((b << 16) | a).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    out.extend(chunk(b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]));
    out.extend(chunk(b"IDAT", &z));
    out.extend(chunk(b"IEND", &[]));
    out
}

// ───────────────────────────── the fake Google ─────────────────────────────

#[derive(Clone, Debug)]
struct Seen {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> { self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str()) }
}

/// The token endpoint and Vertex AI on one local port. Every request is remembered.
struct Google {
    base: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Google {
    async fn start() -> Google {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let log = log.clone();
                tokio::spawn(async move {
                    let Some(req) = read_request(&mut sock).await else { return };
                    let (status, ctype, body) = answer(&req);
                    log.lock().unwrap().push(req);
                    let head = format!("HTTP/1.1 {status}\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(body.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        Google { base, seen }
    }

    fn token_url(&self) -> String { format!("{}/token", self.base) }
    fn vertex_base(&self) -> String { format!("{}/v1", self.base) }
    fn seen(&self) -> Vec<Seen> { self.seen.lock().unwrap().clone() }
    fn calls(&self, what: &str) -> Vec<Seen> { self.seen().into_iter().filter(|s| s.path.contains(what)).collect() }
}

async fn read_request(sock: &mut tokio::net::TcpStream) -> Option<Seen> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    let head_end = loop {
        let n = tokio::time::timeout(Duration::from_secs(10), sock.read(&mut tmp)).await.ok()?.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let (method, path) = (first.next()?.to_string(), first.next()?.to_string());
    let headers: Vec<(String, String)> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
    let len: usize = headers.iter().find(|(k, _)| k == "content-length").and_then(|(_, v)| v.parse().ok()).unwrap_or(0);
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < len {
        let n = tokio::time::timeout(Duration::from_secs(10), sock.read(&mut tmp)).await.ok()?.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    Some(Seen { method, path, headers, body: String::from_utf8_lossy(&body).to_string() })
}

fn answer(req: &Seen) -> (&'static str, &'static str, String) {
    if req.path == "/token" {
        let id_token = format!("{}.{}.sig", b64(br#"{"alg":"none"}"#, true), b64(json!({"email": EMAIL}).to_string().as_bytes(), true));
        return ("200 OK", "application/json", json!({"access_token": ACCESS, "expires_in": 3600, "id_token": id_token, "token_type": "Bearer"}).to_string());
    }
    if req.path.starts_with("/v1beta1/publishers/google/models") {
        let models: Vec<Value> = ["gemini-3.5-flash", IMAGE_MODEL, "gemini-embedding-9"].iter().map(|m| json!({"name": format!("publishers/google/models/{m}")})).collect();
        return ("200 OK", "application/json", json!({"publisherModels": models}).to_string());
    }
    // Service Usage (`MLC_GOOGLE_SERVICE_USAGE_URL` = `{base}/su/v1`): the API is off, turning it on takes one poll.
    if req.path == format!("/su/v1/projects/{PROJECT}/services/aiplatform.googleapis.com") {
        return ("200 OK", "application/json", json!({"state": "DISABLED"}).to_string());
    }
    if req.path == format!("/su/v1/projects/{PROJECT}/services/aiplatform.googleapis.com:enable") && req.method == "POST" {
        return ("200 OK", "application/json", json!({"name": "operations/acf.enable-1", "done": false}).to_string());
    }
    if req.path == "/su/v1/operations/acf.enable-1" {
        return ("200 OK", "application/json", json!({"name": "operations/acf.enable-1", "done": true, "response": {}}).to_string());
    }
    if req.path.contains(":countTokens") {
        return ("200 OK", "application/json", json!({"totalTokens": 2}).to_string());
    }
    if req.path.contains(":streamGenerateContent") {
        let img = b64(&tiny_png(), false);
        let chunks = [
            json!({"candidates":[{"content":{"role":"model","parts":[{"text":"A blue square."}]}}]}),
            json!({"candidates":[{"content":{"role":"model","parts":[{"inlineData":{"mimeType":"image/png","data":img}}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":1290}}),
        ];
        return ("200 OK", "text/event-stream", chunks.iter().map(|c| format!("data: {c}\r\n\r\n")).collect());
    }
    ("404 Not Found", "application/json", json!({"error":{"code":404,"message":"not here","status":"NOT_FOUND"}}).to_string())
}

// ───────────────────────────── the daemon ─────────────────────────────

struct Env {
    dir: tempfile::TempDir,
    daemon: DaemonHandle,
    c: Client,
    category: CategoryId,
    events: Arc<Mutex<Vec<String>>>,
}

async fn daemon() -> Env {
    let dir = tempfile::Builder::new().prefix("t").tempdir_in(home()).unwrap();
    let project = dir.path().join("proj");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("notes.txt"), "base\n").unwrap();
    let mut cfg = DaemonConfig::with_data_dir(dir.path().join("h"));
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = false;
    cfg.allow_network = false;
    cfg.subzero = false;
    cfg.chordinator = false;
    cfg.restore_agents = false;
    cfg.claude_binary = Some(dir.path().join("no-claude-here"));
    let daemon = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(daemon.socket_path(), "google-cloud").await.unwrap();
    c.call(Request::Subscribe { category: None }).await.unwrap();
    let events: Arc<Mutex<Vec<String>>> = Arc::default();
    let (mut rx, log) = (c.events(), events.clone());
    tokio::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            log.lock().unwrap().push(serde_json::to_string(&ev).unwrap_or_default());
        }
    });
    let Response::Category(cat) = c.call(Request::CreateCategory { name: "g".into(), root: project }).await.unwrap() else { panic!() };
    Env { dir, daemon, c, category: cat.id, events }
}

fn cloud() -> ProviderId { ProviderId::Hosted("google-cloud".into()) }

impl Env {
    /// A fake ADC file in this test's directory, named by `MLC_GOOGLE_ADC`.
    fn sign_in(&self, json: &str) -> PathBuf {
        let p = self.dir.path().join("adc.json");
        std::fs::write(&p, json).unwrap();
        set_env("MLC_GOOGLE_ADC", Some(p.to_str().unwrap()));
        p
    }

    async fn providers(&self) -> Vec<ProviderState> {
        let Response::Providers(list) = self.c.call(Request::ListProviders { include_non_chat: false }).await.unwrap() else { panic!() };
        list
    }

    async fn row(&self) -> ProviderState { self.providers().await.into_iter().find(|p| p.id == cloud()).expect("the google-cloud row") }

    async fn status(&self) -> AuthState {
        let Response::AuthStatus(list) = self.c.call(Request::AuthStatus).await.unwrap() else { panic!() };
        list.into_iter().find(|s| s.provider == cloud()).expect("google-cloud in the auth status").state
    }

    async fn models(&self) -> Vec<String> {
        let Response::Models(list) = self.c.call(Request::ListModels { provider: Some(cloud()) }).await.unwrap() else { panic!() };
        list.into_iter().map(|m| m.id).collect()
    }

    async fn set(&self, key: &str, value: Value) -> Result<(), String> { self.c.call(Request::SetSetting { key: key.into(), value }).await.map(|_| ()).map_err(|e| e.to_string()) }

    async fn agent(&self, name: &str) -> AgentInfo {
        let spec = AgentSpec { name: name.into(), provider: ProviderId::Custom("mock".into()), model: String::new(), system_prompt: None, permission_mode: PermissionMode::WorkspaceWrite, reasoning_effort: None, tuning: Default::default() };
        let Response::Agent(a) = self.c.call(Request::SpawnAgent { category: self.category, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await.unwrap() else { panic!() };
        a
    }

    /// No secret of the fake sign-in anywhere the daemon spoke.
    fn assert_no_secret(&self, also: &[String]) {
        let mut all = self.events.lock().unwrap().clone();
        all.extend(also.iter().cloned());
        for text in &all {
            for s in [REFRESH, SECRET, ACCESS] {
                assert!(!text.contains(s), "a secret leaked: {text}");
            }
        }
    }
}

fn adc(project: Option<&str>) -> String {
    let mut v = json!({"type": "authorized_user", "client_id": "fake-client.apps.googleusercontent.com", "client_secret": SECRET, "refresh_token": REFRESH, "universe_domain": "googleapis.com", "account": ""});
    if let Some(p) = project {
        v["quota_project_id"] = json!(p);
    }
    v.to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_backend_follows_the_sign_in_and_the_row_says_where_it_stands() {
    home();
    let _turn = serial().lock().await;
    let g = Google::start().await;
    set_env("MLC_GOOGLE_TOKEN_URL", Some(&g.token_url()));
    set_env("MLC_GOOGLE_ADC", None);
    let env = daemon().await;
    env.c.call(Request::SetProviderConfig { provider: cloud(), base_url: Some(Some(g.vertex_base())) }).await.unwrap();
    let mut said: Vec<String> = Vec::new();

    // Signed out: no backend, the row says how to sign in, nothing is called.
    assert_eq!(env.status().await, AuthState::SignedOut);
    let row = env.row().await;
    assert_eq!(row.reach, Reach::Subscription, "a sign-in, never a key");
    assert!(row.keys.slots.is_empty() && row.keys.signin_available && row.keys.signed_in.is_none());
    assert!(row.note.as_deref().unwrap().contains("agents-cli login -i"), "{:?}", row.note);
    assert!(env.models().await.is_empty(), "no backend while signed out");

    // A login after start: the next list registers the backend (no restart, no 5-minute wait).
    env.sign_in(&adc(Some(PROJECT)));
    let row = env.row().await;
    assert_eq!(row.reach, Reach::Subscription);
    let note = row.note.clone().unwrap();
    assert!(note.contains(&format!("project {PROJECT}")) && note.starts_with("Signed in as"), "{note}");
    let who = row.keys.signed_in.as_ref().and_then(|s| s.account.clone()).expect("keys.signed_in is set for the UI");
    assert!(who.contains(&format!("project {PROJECT}")), "{who}");
    let models = env.models().await;
    assert!(models.contains(&"gemini-3.5-flash".to_string()) && models.contains(&IMAGE_MODEL.to_string()), "{models:?}");
    assert!(!models.iter().any(|m| m.contains("embedding")), "{models:?}");
    let list = g.calls("/v1beta1/publishers/google/models");
    assert!(!list.is_empty());
    assert_eq!(list[0].header("authorization"), Some(format!("Bearer {ACCESS}").as_str()));
    assert_eq!(list[0].header("x-goog-user-project"), Some(PROJECT));
    // After the first refresh the e-mail of the id token names the account.
    match env.status().await {
        AuthState::SignedIn { account: Some(a), .. } => assert_eq!(a, format!("{EMAIL} · project {PROJECT}")),
        other => panic!("{other:?}"),
    }

    // Helpers and images go to the signed-in provider first.
    let Response::HarnessServices(s) = env.c.call(Request::HarnessServices).await.unwrap() else { panic!() };
    let maker = s.image_maker.expect("an image maker");
    assert_eq!((maker.provider.clone(), maker.model.as_str()), (cloud(), IMAGE_MODEL));
    let vision = s.vision_helper.expect("a vision helper");
    assert_eq!((vision.provider, vision.model.as_str()), (cloud(), "gemini-3.5-flash"));

    // Keys are refused with the way to sign in.
    let e = env.c.call(Request::SetKey { provider: cloud(), slot: None, label: None, key: "AQ.Ab8RN6notakey0123456789".into(), activate: true }).await.unwrap_err().to_string();
    assert!(e.contains("uses your Google sign-in, not a key") && e.contains("agents-cli login -i"), "{e}");
    said.push(e);

    // The project setting: checked, then used (the quota project stays the file's).
    let e = env.set(settings::GOOGLE_CLOUD_PROJECT, json!("Not A Project")).await.unwrap_err();
    assert!(e.contains("not a Google Cloud project id"), "{e}");
    assert!(env.set(settings::GOOGLE_CLOUD_LOCATION, json!("Mars")).await.unwrap_err().contains("not a Vertex AI location"));
    env.set(settings::GOOGLE_CLOUD_PROJECT, json!("other-proj-2")).await.unwrap();
    match env.status().await {
        AuthState::SignedIn { account: Some(a), .. } => assert!(a.ends_with("project other-proj-2"), "{a}"),
        other => panic!("{other:?}"),
    }
    let announced = env.events.lock().unwrap().iter().any(|e| e.contains("provider_changed") && e.contains("other-proj-2"));
    assert!(announced, "the row is announced after the setting changed");

    // Test sign-in: a free countTokens call on the chosen project, shown and not stored.
    let Response::KeyChecked(check) = env.c.call(Request::TestKey { provider: cloud(), slot: None }).await.unwrap() else { panic!() };
    assert!(check.ok, "{check:?}");
    assert!(check.message.contains(EMAIL) && check.message.contains("other-proj-2"), "{}", check.message);
    let count = g.calls(":countTokens");
    assert_eq!(count.len(), 1);
    assert!(count[0].path.starts_with("/v1/projects/other-proj-2/locations/global/publishers/google/models/"), "{}", count[0].path);
    assert_eq!(count[0].header("x-goog-user-project"), Some(PROJECT));
    said.push(check.message.clone());
    env.set(settings::GOOGLE_CLOUD_PROJECT, Value::Null).await.unwrap();

    // A file that is no user sign-in: an error in words, no backend.
    env.sign_in(r#"{"type":"service_account","client_email":"bot@x.iam.gserviceaccount.com","private_key":"-----BEGIN PRIVATE KEY-----"}"#);
    match env.status().await {
        AuthState::Error { message } => {
            assert!(message.contains("service_account") && message.contains("user account"), "{message}");
            said.push(message);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(env.row().await.reach, Reach::Subscription);
    assert!(env.models().await.is_empty(), "the list dropped the backend");

    // No project anywhere: an error that says how to set one.
    env.sign_in(&adc(None));
    match env.status().await {
        AuthState::Error { message } => assert!(message.contains("mlc providers set google-cloud project"), "{message}"),
        other => panic!("{other:?}"),
    }

    // Signed out again (the override is gone): the next list drops the backend.
    set_env("MLC_GOOGLE_ADC", None);
    let row = env.row().await;
    assert!(row.note.unwrap().contains("agents-cli login -i"));
    assert!(env.models().await.is_empty());
    assert_eq!(env.status().await, AuthState::SignedOut);

    env.assert_no_secret(&said);
    set_env("MLC_GOOGLE_TOKEN_URL", None);
    env.daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_image_child_on_the_google_sign_in_posts_its_picture() {
    home();
    let _turn = serial().lock().await;
    let g = Google::start().await;
    set_env("MLC_GOOGLE_TOKEN_URL", Some(&g.token_url()));
    let env = daemon().await;
    env.sign_in(&adc(Some(PROJECT)));
    env.c.call(Request::SetProviderConfig { provider: cloud(), base_url: Some(Some(g.vertex_base())) }).await.unwrap();

    let ann = env.agent("Ann").await;
    let work = env.daemon.workdir(env.category, ann.id);
    let args = json!({"task": "A blue square.", "name": "pix", "model": format!("hosted:google-cloud:{IMAGE_MODEL}"), "save_as": "art/square.png", "wait": true});
    let r = env.c.call(Request::InvokeTool { agent: ann.id, name: "spawn_agent".into(), input: args }).await;
    let Ok(Response::ToolOutput(o)) = r else { panic!("{r:?}") };
    assert!(!o.is_error, "{o:?}");
    assert!(o.output.contains("art/square.png"), "{}", o.output);
    assert_eq!(std::fs::read(work.join("art/square.png")).unwrap(), tiny_png(), "the picture Vertex sent");

    // One call, to the global endpoint of the project, with the token and the quota project.
    let calls = g.calls(":streamGenerateContent");
    assert_eq!(calls.len(), 1, "{calls:?}");
    let call = &calls[0];
    assert_eq!(call.method, "POST");
    assert_eq!(call.path, format!("/v1/projects/{PROJECT}/locations/global/publishers/google/models/{IMAGE_MODEL}:streamGenerateContent?alt=sse"));
    assert_eq!(call.header("authorization"), Some(format!("Bearer {ACCESS}").as_str()));
    assert_eq!(call.header("x-goog-user-project"), Some(PROJECT));
    assert!(call.header("x-goog-api-key").is_none(), "no key header on a sign-in");
    assert!(call.body.contains("A blue square."), "{}", call.body);
    // The token endpoint got the refresh grant (once for the whole run).
    let tokens = g.calls("/token");
    assert!(!tokens.is_empty() && tokens.iter().all(|t| t.body.contains("grant_type=refresh_token")));

    // The report in Ann's room carries the picture.
    let Response::Messages(msgs) = env.c.call(Request::History { room: ann.room, before: None, limit: 50 }).await.unwrap() else { panic!() };
    let shown = msgs.iter().flat_map(|m| m.parts.iter()).any(|p| matches!(p, Part::Attachment { attachment } if attachment.mime == "image/png"));
    assert!(shown, "{msgs:?}");
    let texts: Vec<String> = msgs.iter().map(|m| m.text()).collect();
    env.assert_no_secret(&[o.output.clone(), texts.join("\n")]);

    set_env("MLC_GOOGLE_ADC", None);
    set_env("MLC_GOOGLE_TOKEN_URL", None);
    env.daemon.shutdown().await;
}

/// "Turn on the Vertex AI API for me" (gemini.md §13): only for the Google rows, with the owner's sign-in, against a
/// fake Service Usage; the answer is a sentence with no secret, and the row is announced again once it is on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_owner_turns_the_vertex_api_on() {
    home();
    let _turn = serial().lock().await;
    let g = Google::start().await;
    set_env("MLC_GOOGLE_TOKEN_URL", Some(&g.token_url()));
    set_env("MLC_GOOGLE_SERVICE_USAGE_URL", Some(&format!("{}/su/v1", g.base)));
    set_env("MLC_GOOGLE_ADC", None);
    let env = daemon().await;

    // Signed out: a sentence, nothing called.
    let Response::ApiEnabled(a) = env.c.call(Request::EnableProviderApi { provider: cloud() }).await.unwrap() else { panic!() };
    assert_eq!(a.outcome, keys::ApiEnableOutcome::NotSignedIn, "{a:?}");
    assert!(g.calls("/su/").is_empty());
    // Not a Google row: refused.
    let e = env.c.call(Request::EnableProviderApi { provider: ProviderId::OpenRouter }).await.unwrap_err().to_string();
    assert!(e.contains("no Google API to turn on"), "{e}");

    env.sign_in(&adc(Some(PROJECT)));
    let announced_before = env.events.lock().unwrap().iter().filter(|e| e.contains("provider_changed") && e.contains("google-cloud")).count();
    let Response::ApiEnabled(a) = env.c.call(Request::EnableProviderApi { provider: cloud() }).await.unwrap() else { panic!() };
    assert_eq!(a.outcome, keys::ApiEnableOutcome::Done, "{a:?}");
    assert_eq!((a.service.as_str(), a.project.as_str()), ("aiplatform.googleapis.com", PROJECT));
    let enable = g.calls(":enable");
    assert_eq!(enable.len(), 1);
    assert_eq!(enable[0].header("authorization"), Some(format!("Bearer {ACCESS}").as_str()));
    assert_eq!(enable[0].header("x-goog-user-project"), Some(PROJECT));
    assert_eq!(g.calls("/su/v1/operations/acf.enable-1").len(), 1);
    // The row is announced again.
    let started = std::time::Instant::now();
    while env.events.lock().unwrap().iter().filter(|e| e.contains("provider_changed") && e.contains("google-cloud")).count() <= announced_before {
        assert!(started.elapsed() < Duration::from_secs(10), "the row was not announced");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    env.assert_no_secret(&[serde_json::to_string(&a).unwrap()]);
    set_env("MLC_GOOGLE_SERVICE_USAGE_URL", None);
    set_env("MLC_GOOGLE_ADC", None);
    drop(env.daemon);
}
