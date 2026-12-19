//! The daemon's update service (docs/specs/updates.md §8), end to end: an in-process daemon with a temp data
//! dir, a signed `file:///` feed built with `mlc_release::sign`, an installed release faked with
//! `Releases::import_local`, and a FAKE sub-zero on a temp socket (the real one is never contacted).
//!
//! The scheduler runs on test timings (environment, set once in [`home`]): a tick every 40 ms, the first check
//! 100 ms after start, a check about every 600 ms, a when-idle look every 100 ms.

use mlc_client::{Client, ClientError};
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_llm::Backend;
use mlc_llm::mock::ScriptedChat;
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::subzero::*;
use mlc_protocol::update::{ApplyPolicy, CheckEvery};
use mlc_protocol::*;
use mlc_release::keys::{TrustedKey, TrustedKeys};
use mlc_release::layout::Releases;
use mlc_release::manifest::{BINARIES, ReleaseId};
use mlc_release::sign::{ManifestParams, build_manifest, generate_keypair, manifest_bytes, sign_with, trusted_entry};
use parking_lot::Mutex;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::net::UnixListener;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;

const WAIT: Duration = Duration::from_secs(30);
const CHANNEL: &str = "stable";
/// Far above any serial the embedded key set will ever have.
const KEYS_SERIAL: u64 = 1_000_000;

/// One MLC_HOME per test binary and the scheduler's timings, set before any daemon starts.
fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcupd").tempdir().unwrap().keep();
        let dir = dir.canonicalize().unwrap();
        // SAFETY: set once, before any daemon starts, in this test binary only.
        unsafe {
            std::env::set_var("MLC_HOME", &dir);
            std::env::set_var("MLC_UPDATES_TICK_MS", "40");
            std::env::set_var("MLC_UPDATES_START_DELAY_MS", "100");
            std::env::set_var("MLC_UPDATES_INTERVAL_MS", "600");
            std::env::set_var("MLC_UPDATES_IDLE_POLL_MS", "100");
        }
        dir
    })
}

// ───────────────────────────── fake sub-zero ─────────────────────────────

type Responder = Arc<dyn Fn(&SzRequest) -> Result<SzResponse, RpcError> + Send + Sync>;

struct FakeSz {
    socket: PathBuf,
    requests: Arc<Mutex<Vec<SzRequest>>>,
    responder: Arc<Mutex<Responder>>,
    events: broadcast::Sender<SzEvent>,
    task: JoinHandle<()>,
    conns: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

fn release_info(id: &str) -> ReleaseInfo {
    ReleaseInfo { id: id.into(), ..Default::default() }
}

impl FakeSz {
    fn start(socket: PathBuf) -> FakeSz {
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).expect("bind fake sub-zero");
        let requests: Arc<Mutex<Vec<SzRequest>>> = Arc::default();
        let default: Responder = Arc::new(|req| match req {
            SzRequest::ActivateRelease { id, .. } => Ok(SzResponse::Release(release_info(id))),
            SzRequest::RollbackRelease => Ok(SzResponse::Release(release_info("previous"))),
            SzRequest::ListReleases => Ok(SzResponse::Releases(Vec::new())),
            _ => Ok(SzResponse::Ok),
        });
        let responder = Arc::new(Mutex::new(default));
        let (events, _) = broadcast::channel(64);
        let conns: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::default();
        let (reqs, resp, conns_a, evs) = (requests.clone(), responder.clone(), conns.clone(), events.clone());
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                conns_a.lock().push(tokio::spawn(serve(stream, reqs.clone(), resp.clone(), evs.clone())));
            }
        });
        FakeSz { socket, requests, responder, events, task, conns }
    }

    fn requests(&self) -> Vec<SzRequest> {
        self.requests.lock().clone()
    }

    fn emit(&self, ev: SzEvent) {
        let _ = self.events.send(ev);
    }

    fn respond_with(&self, f: impl Fn(&SzRequest) -> Result<SzResponse, RpcError> + Send + Sync + 'static) {
        *self.responder.lock() = Arc::new(f);
    }

    fn activations(&self) -> Vec<(String, u64)> {
        self.requests()
            .into_iter()
            .filter_map(|r| match r {
                SzRequest::ActivateRelease { id, drain_ms } => Some((id, drain_ms)),
                _ => None,
            })
            .collect()
    }

    async fn wait_request(&self, what: &str, f: impl Fn(&SzRequest) -> bool) {
        let deadline = tokio::time::Instant::now() + WAIT;
        while !self.requests.lock().iter().any(&f) {
            assert!(tokio::time::Instant::now() < deadline, "timed out waiting for sub-zero request {what}: {:?}", self.requests());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn wait_subscribed(&self) {
        self.wait_request("Subscribe", |r| matches!(r, SzRequest::Subscribe)).await
    }
}

impl Drop for FakeSz {
    fn drop(&mut self) {
        self.task.abort();
        for c in self.conns.lock().drain(..) {
            c.abort();
        }
        let _ = std::fs::remove_file(&self.socket);
    }
}

async fn serve(stream: tokio::net::UnixStream, reqs: Arc<Mutex<Vec<SzRequest>>>, responder: Arc<Mutex<Responder>>, evs: broadcast::Sender<SzEvent>) {
    let (mut rd, mut wr) = stream.into_split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<SzServerFrame>();
    let writer = tokio::spawn(async move {
        while let Some(f) = out_rx.recv().await {
            if wire::write_frame(&mut wr, &f).await.is_err() {
                break;
            }
        }
    });
    let mut pump: Option<JoinHandle<()>> = None;
    while let Ok(Some(frame)) = wire::read_frame::<_, SzClientFrame>(&mut rd).await {
        reqs.lock().push(frame.request.clone());
        let result = match &frame.request {
            SzRequest::Subscribe => {
                let mut rx = evs.subscribe();
                let out = out_tx.clone();
                pump.get_or_insert_with(|| {
                    tokio::spawn(async move {
                        while let Ok(event) = rx.recv().await {
                            if out.send(SzServerFrame::Event { event }).is_err() {
                                break;
                            }
                        }
                    })
                });
                Ok(SzResponse::Ok)
            }
            SzRequest::Hello { .. } => Ok(SzResponse::Hello { protocol_version: SUBZERO_PROTOCOL_VERSION, version: "fake".into(), build: None }),
            other => {
                let f = responder.lock().clone();
                f(other)
            }
        };
        if out_tx.send(SzServerFrame::Response { id: frame.id, result }).is_err() {
            break;
        }
    }
    if let Some(p) = pump {
        p.abort();
    }
    writer.abort();
}

// ───────────────────────────── fixtures: releases, keys, feed ─────────────────────────────

/// What a fake binary says about itself (the blob `embed_build_info!` writes), plus padding and a salt that
/// makes two releases differ.
fn binary_bytes(component: &str, version: &str, commit: &str, channel: &str, salt: &str) -> Vec<u8> {
    use mlc_protocol::build::{BLOB_END, BLOB_START};
    let info = json!({
        "product": "malachite", "component": component, "version": version, "commit": commit, "channel": channel,
        "api": mlc_protocol::build::API_LEVEL, "min_peer_api": mlc_protocol::build::MIN_PEER_API,
    });
    let mut out = vec![0xcf, 0xfa, 0xed, 0xfe];
    out.extend(std::iter::repeat_n(0u8, 2000));
    out.extend_from_slice(BLOB_START.as_bytes());
    out.extend_from_slice(info.to_string().as_bytes());
    out.extend_from_slice(BLOB_END.as_bytes());
    out.extend(std::iter::repeat_n(7u8, 3000));
    out.extend_from_slice(salt.as_bytes());
    out
}

fn write_bins(dir: &Path, version: &str, commit: &str, channel: &str, salt: &str) {
    std::fs::create_dir_all(dir).unwrap();
    for name in BINARIES {
        std::fs::write(dir.join(name), binary_bytes(name, version, commit, channel, salt)).unwrap();
    }
}

struct Signer {
    secret: String,
    entry: TrustedKey,
}

impl Signer {
    fn new() -> Self {
        let pair = generate_keypair().unwrap();
        Signer { entry: trusted_entry(&pair.public, "test", 0, None), secret: pair.secret_pkcs8_b64 }
    }
}

/// Make `signers` the stored trusted key set of the data dir (a rotation that was accepted earlier).
fn trust(data: &Path, signers: &[&Signer]) {
    let dir = data.join("updates");
    std::fs::create_dir_all(&dir).unwrap();
    let set = TrustedKeys { format: 1, serial: KEYS_SERIAL, threshold: 1, keys: signers.iter().map(|s| s.entry.clone()).collect() };
    std::fs::write(dir.join("trusted-keys.json"), serde_json::to_vec_pretty(&set).unwrap()).unwrap();
}

/// A release as the feed publishes it.
#[derive(Clone)]
struct Pub {
    version: String,
    commit: String,
    channel: String,
    notes: String,
    published_ms: u64,
    expires_ms: u64,
    salt: String,
}

impl Pub {
    fn new(version: &str) -> Self {
        let now = now_ms();
        Pub {
            version: version.into(),
            commit: "a1b2c3d4e5f6".into(),
            channel: CHANNEL.into(),
            notes: format!("Notes of {version}."),
            published_ms: now - 3_600_000,
            expires_ms: now + 30 * 86_400_000,
            salt: version.into(),
        }
    }
    fn id(&self) -> String {
        format!("{}+{}", self.version, self.commit)
    }
}

struct FeedDir {
    root: PathBuf,
    scratch: PathBuf,
}

impl FeedDir {
    fn new(env: &TestEnv) -> Self {
        let root = env.dir.join("feed");
        std::fs::create_dir_all(&root).unwrap();
        FeedDir { root, scratch: env.dir.join("scratch") }
    }

    fn url(&self) -> String {
        format!("file://{}", self.root.display())
    }

    fn platform_dir(&self, channel: &str) -> PathBuf {
        self.root.join(channel).join(mlc_release::manifest::current_platform())
    }

    /// Publish `p`, signed by `signer`.
    fn publish(&self, signer: &Signer, p: &Pub) {
        let bins = self.scratch.join(format!("{}-{}", p.version, p.salt));
        write_bins(&bins, &p.version, &p.commit, &p.channel, &p.salt);
        let params = ManifestParams {
            channel: p.channel.clone(),
            platform: mlc_release::manifest::current_platform(),
            version: p.version.clone(),
            commit: p.commit.clone(),
            notes: p.notes.clone(),
            published_ms: p.published_ms,
            expires_ms: p.expires_ms,
            store_schema: mlc_store::SCHEMA_VERSION,
        };
        let manifest = build_manifest(&bins, None, &params).unwrap();
        let bytes = manifest_bytes(&manifest).unwrap();
        let sig = sign_with(&[signer.secret.as_str()], &bytes).unwrap();
        let dir = self.platform_dir(&p.channel);
        let files = dir.join("files").join(&p.version).join("bin");
        std::fs::create_dir_all(&files).unwrap();
        for name in BINARIES {
            std::fs::copy(bins.join(name), files.join(name)).unwrap();
        }
        std::fs::write(dir.join("release.json"), &bytes).unwrap();
        std::fs::write(dir.join("release.json.sig"), &sig).unwrap();
    }

    fn manifest_path(&self, channel: &str) -> PathBuf {
        self.platform_dir(channel).join("release.json")
    }
}

/// Fake the installed release: import a local build and make it `current` (installed mode).
fn install_current(data: &Path, salt: &str) -> ReleaseId {
    let bins = data.join(format!("installed-bins-{salt}"));
    write_bins(&bins, "0.1.0", "dev", "dev", salt);
    let releases = Releases::new(data);
    let _lock = releases.lock().unwrap();
    let info = releases.import_local(&bins).unwrap();
    let id = ReleaseId::parse(&info.id).unwrap();
    releases.switch_current(&id).unwrap();
    id
}

// ───────────────────────────── harness ─────────────────────────────

struct TestEnv {
    dir: PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let dir = tempfile::Builder::new().prefix("t").tempdir_in(home()).unwrap().keep();
        TestEnv { dir }
    }

    fn data(&self) -> PathBuf {
        self.dir.join("h")
    }

    fn sz_socket(&self) -> PathBuf {
        self.dir.join("sz.sock")
    }

    fn config(&self, extra: Vec<Backend>, subzero: bool) -> DaemonConfig {
        let mut cfg = DaemonConfig::with_data_dir(self.data());
        cfg.extra_backends = extra;
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = subzero;
        cfg.subzero_socket = Some(self.sz_socket());
        cfg.checkpoint_interval = Duration::from_millis(200);
        cfg.claude_binary = Some(self.dir.join("no-claude-here"));
        cfg.chordinator = false;
        cfg
    }

    async fn start(&self) -> (DaemonHandle, Client) {
        self.start_cfg(self.config(Vec::new(), false)).await
    }

    async fn start_with_sz(&self) -> (DaemonHandle, Client, FakeSz) {
        let sz = FakeSz::start(self.sz_socket());
        let (d, c) = self.start_cfg(self.config(Vec::new(), true)).await;
        sz.wait_subscribed().await;
        (d, c, sz)
    }

    async fn start_cfg(&self, cfg: DaemonConfig) -> (DaemonHandle, Client) {
        let d = Daemon::start(cfg).await.expect("daemon starts");
        let c = Client::connect(d.socket_path(), "updates-test").await.expect("client connects");
        c.call(Request::Subscribe { category: None }).await.unwrap();
        (d, c)
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn code(e: &ClientError) -> ErrorCode {
    match e {
        ClientError::Rpc(r) => r.code,
        other => panic!("not an RPC error: {other}"),
    }
}

fn message(e: &ClientError) -> String {
    match e {
        ClientError::Rpc(r) => r.message.clone(),
        other => panic!("not an RPC error: {other}"),
    }
}

async fn status(c: &Client) -> UpdateStatus {
    match c.call(Request::UpdateStatus).await.unwrap() {
        Response::Update(s) => s,
        other => panic!("{other:?}"),
    }
}

async fn call_status(c: &Client, req: Request) -> Result<UpdateStatus, ClientError> {
    match c.call(req).await? {
        Response::Update(s) => Ok(s),
        other => panic!("{other:?}"),
    }
}

async fn set(c: &Client, key: &str, value: serde_json::Value) {
    c.call_ok(Request::SetSetting { key: key.into(), value }).await.unwrap();
}

/// Poll the status until `f` holds.
async fn wait_status(c: &Client, what: &str, f: impl Fn(&UpdateStatus) -> bool) -> UpdateStatus {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let s = status(c).await;
        if f(&s) {
            return s;
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}; last status: {s:#?}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Settings of a manual-check test: the feed, but no automatic checks (so that only the test's requests reach it).
async fn manual(c: &Client, feed: &FeedDir) {
    set(c, "updates.check", json!("never")).await;
    set(c, "updates.url", json!(feed.url())).await;
}

/// Settings of a scheduler test: the feed and the default (daily) schedule.
async fn automatic(c: &Client, feed: &FeedDir) {
    set(c, "updates.url", json!(feed.url())).await;
}

fn is_staged(id: &str) -> impl Fn(&UpdateStatus) -> bool + '_ {
    move |s| s.phase == UpdatePhase::Staged && s.staged.as_ref().is_some_and(|r| r.id == id)
}

/// An installed daemon with trusted keys and a feed: the common start of most tests.
struct World {
    env: TestEnv,
    signer: Signer,
    feed: FeedDir,
    installed: ReleaseId,
}

impl World {
    fn new() -> Self {
        let env = TestEnv::new();
        let signer = Signer::new();
        trust(&env.data(), &[&signer]);
        let installed = install_current(&env.data(), "installed");
        let feed = FeedDir::new(&env);
        World { env, signer, feed, installed }
    }
}

fn slow(delay: Duration) -> Backend {
    let mut s = ScriptedChat::echo().with_delay(delay);
    s.provider = ProviderId::Custom("slow".into());
    Backend::Chat(Arc::new(s))
}

// ───────────────────────────── status and settings ─────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn status_in_dev_mode() {
    let env = TestEnv::new();
    let (d, c) = env.start().await;
    let s = status(&c).await;
    assert!(!s.installed_mode && s.installed.is_none(), "{s:#?}");
    assert!(!s.feed_configured && s.available.is_none() && s.staged.is_none());
    assert_eq!(s.phase, UpdatePhase::Idle);
    assert_eq!(s.settings, Some(UpdateSettings::default()));
    assert_eq!((s.last_check_ms, s.last_outcome.as_ref(), s.last_error.as_deref()), (None, None, None));
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn installed_status_names_the_installed_release() {
    let w = World::new();
    let (d, c) = w.env.start().await;
    let s = status(&c).await;
    assert!(s.installed_mode);
    let installed = s.installed.expect("the installed release");
    assert_eq!(installed.id, w.installed.to_string());
    assert!(!installed.signed && installed.signed_by.is_empty(), "a local import is unsigned: {installed:#?}");
    assert_eq!(s.trusted_keys, 1);
    assert!(!s.feed_configured);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn check_without_a_feed_is_unavailable() {
    for installed in [false, true] {
        let env = TestEnv::new();
        if installed {
            install_current(&env.data(), "x");
        }
        let (d, c) = env.start().await;
        for req in [Request::UpdateCheck, Request::UpdateDownload] {
            let e = c.call(req).await.unwrap_err();
            assert_eq!(code(&e), ErrorCode::Unavailable, "{e}");
            assert_eq!(message(&e), "no update feed is configured: set updates.url");
        }
        d.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dev_build_does_not_check_or_apply_remote_updates() {
    let env = TestEnv::new();
    let signer = Signer::new();
    trust(&env.data(), &[&signer]);
    let feed = FeedDir::new(&env);
    feed.publish(&signer, &Pub::new("9.0.0"));
    let (d, c) = env.start().await;
    manual(&c, &feed).await;
    for req in [Request::UpdateCheck, Request::UpdateApply { when: ApplyWhen::Now }, Request::UpdateRollback] {
        let e = c.call(req).await.unwrap_err();
        assert_eq!(code(&e), ErrorCode::Unavailable, "{e}");
        assert!(message(&e).contains("development build"), "{e}");
    }
    let s = status(&c).await;
    assert!(s.feed_configured && !s.installed_mode && s.last_check_ms.is_none(), "{s:#?}");
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unusable_settings_fall_back_and_are_reported() {
    let w = World::new();
    let (d, c) = w.env.start().await;
    set(&c, "updates.url", json!("http://updates.example.com")).await;
    set(&c, "updates.channel", json!("nightly")).await;
    set(&c, "updates.check", json!("sometimes")).await;
    set(&c, "updates.apply", json!(7)).await;
    set(&c, "updates.drain_minutes", json!("lots")).await;
    let s = status(&c).await;
    assert_eq!(s.settings, Some(UpdateSettings::default()), "every value falls back to its default");
    assert!(!s.feed_configured, "plain http is never accepted");
    let err = s.last_error.expect("reported");
    for key in ["updates.url", "updates.channel", "updates.check", "updates.apply", "updates.drain_minutes"] {
        assert!(err.contains(key), "{key} is named in {err:?}");
    }
    assert!(err.contains("plain http"), "{err}");
    // The request that needs the feed says what is wrong with it.
    let e = c.call(Request::UpdateCheck).await.unwrap_err();
    assert_eq!(code(&e), ErrorCode::Unavailable);
    assert!(message(&e).starts_with("no update feed is configured: set updates.url"), "{e}");
    assert!(message(&e).contains("plain http"), "{e}");

    // Good values are read back, with the spelling variants people use.
    set(&c, "updates.url", json!("https://updates.example.com/malachite")).await;
    set(&c, "updates.channel", json!("Beta")).await;
    set(&c, "updates.check", json!("startup")).await;
    set(&c, "updates.apply", json!("when_idle")).await;
    set(&c, "updates.drain_minutes", json!(3)).await;
    let s = status(&c).await;
    assert_eq!(
        s.settings,
        Some(UpdateSettings {
            url: Some("https://updates.example.com/malachite".into()),
            channel: "beta".into(),
            check: CheckEvery::Startup,
            apply: ApplyPolicy::WhenIdle,
            drain_minutes: 3,
        })
    );
    assert!(s.feed_configured);
    d.shutdown().await;
}

// ───────────────────────────── check, stage ─────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_scheduler_checks_stages_and_announces() {
    let w = World::new();
    let pubd = Pub::new("9.0.0");
    w.feed.publish(&w.signer, &pubd);
    let (d, c) = w.env.start().await;
    let mut events = c.events();
    automatic(&c, &w.feed).await;

    let s = wait_status(&c, "the release to be staged", is_staged(&pubd.id())).await;
    let staged = s.staged.clone().unwrap();
    assert_eq!((staged.version.as_str(), staged.commit.as_str(), staged.channel.as_str()), ("9.0.0", "a1b2c3d4e5f6", "stable"));
    assert_eq!(staged.notes, "Notes of 9.0.0.");
    assert!(staged.signed && staged.signed_by == vec![w.signer.entry.keyid.clone()], "{staged:#?}");
    for bin in ["mlcd", "mlc", "malachite", "malachite-ui", "subzero"] {
        assert!(staged.changes.iter().any(|c| c == bin), "{bin} differs from the installed release: {:?}", staged.changes);
    }
    assert!(s.available.is_none(), "staged, so no longer merely available");
    assert!(s.last_check_ms.is_some() && s.last_error.is_none(), "{s:#?}");
    assert_eq!(s.installed.as_ref().map(|i| i.id.clone()), Some(w.installed.to_string()), "the installed release is untouched");

    // On disk: staged, verified, and `current` has not moved.
    let releases = Releases::new(&w.env.data());
    assert_eq!(releases.current(), Some(w.installed.clone()));
    let info = releases.get(&ReleaseId::parse(&pubd.id()).unwrap()).unwrap();
    assert_eq!(info.status, ReleaseStatus::Staged);
    releases.reverify(&ReleaseId::parse(&pubd.id()).unwrap()).unwrap();
    // The state file remembers it and the release was announced.
    let st = mlc_release::state::UpdateState::load(&w.env.data()).unwrap();
    assert_eq!((st.staged.as_deref(), st.notified.as_deref()), (Some(pubd.id().as_str()), Some("9.0.0")));
    assert_eq!(st.highest_seen("stable").map(|v| v.to_string()), Some("9.0.0".into()));

    // Events: every change was pushed, in the order of the machine.
    let mut phases = Vec::new();
    while let Ok(ev) = events.try_recv() {
        if let Event::UpdateChanged(st) = ev {
            phases.push(st);
        }
    }
    assert!(phases.iter().any(|s| s.phase == UpdatePhase::Checking), "Checking was announced");
    assert!(phases.iter().any(|s| matches!(s.phase, UpdatePhase::Downloading { .. })), "Downloading was announced");
    let last = phases.last().expect("events");
    assert!(is_staged(&pubd.id())(last), "the last event is the staged status: {last:#?}");
    let first_download = phases.iter().position(|s| matches!(s.phase, UpdatePhase::Downloading { .. })).unwrap();
    let staged_at = phases.iter().position(|s| s.phase == UpdatePhase::Staged && s.staged.is_some()).unwrap();
    assert!(first_download < staged_at);
    assert!(phases.iter().all(|s| s.settings.is_some()));
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_manual_check_finds_and_stages_in_the_background() {
    let w = World::new();
    let (d, c) = w.env.start().await;
    manual(&c, &w.feed).await;
    // Nothing published yet: the feed has no manifest. A refusal of the updater is state, not a failed request.
    let s = call_status(&c, Request::UpdateCheck).await.unwrap();
    assert!(s.last_error.as_deref().is_some_and(|e| e.contains("release.json")), "{s:#?}");
    assert!(s.available.is_none() && s.staged.is_none() && s.phase == UpdatePhase::Idle);

    let pubd = Pub::new("9.0.0");
    w.feed.publish(&w.signer, &pubd);
    let s = call_status(&c, Request::UpdateCheck).await.unwrap();
    assert!(s.last_error.is_none(), "a good answer clears the error: {s:#?}");
    wait_status(&c, "staged", is_staged(&pubd.id())).await;

    // Asking again changes nothing and does not stage twice.
    let s = call_status(&c, Request::UpdateCheck).await.unwrap();
    assert!(s.available.is_none(), "already staged: not offered again");
    let s = call_status(&c, Request::UpdateDownload).await.unwrap();
    assert!(is_staged(&pubd.id())(&s));

    // A newer release replaces the staged one once it is staged.
    let newer = Pub::new("9.1.0");
    w.feed.publish(&w.signer, &newer);
    call_status(&c, Request::UpdateCheck).await.unwrap();
    wait_status(&c, "the newer release", is_staged(&newer.id())).await;
    assert_eq!(Releases::new(&w.env.data()).current(), Some(w.installed.clone()));
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn download_without_anything_available_is_not_found() {
    let w = World::new();
    let (d, c) = w.env.start().await;
    manual(&c, &w.feed).await;
    let e = c.call(Request::UpdateDownload).await.unwrap_err();
    assert_eq!(code(&e), ErrorCode::NotFound, "{e}");
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn up_to_date_feeds_offer_nothing() {
    let w = World::new();
    let mut same = Pub::new("0.1.0");
    same.commit = "0000000aaaaa".into();
    w.feed.publish(&w.signer, &same);
    let (d, c) = w.env.start().await;
    manual(&c, &w.feed).await;
    let s = call_status(&c, Request::UpdateCheck).await.unwrap();
    assert!(s.available.is_none() && s.staged.is_none() && s.last_error.is_none(), "{s:#?}");
    assert!(s.last_check_ms.is_some());
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn policy_ask_leaves_a_staged_release_alone() {
    let w = World::new();
    let pubd = Pub::new("9.0.0");
    w.feed.publish(&w.signer, &pubd);
    let (d, c, sz) = w.env.start_with_sz().await;
    automatic(&c, &w.feed).await;
    wait_status(&c, "staged", is_staged(&pubd.id())).await;
    // Many when-idle looks (every 100 ms) and no agent busy: still nothing is asked of sub-zero.
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(sz.activations().is_empty(), "{:?}", sz.requests());
    assert!(is_staged(&pubd.id())(&status(&c).await));
    d.shutdown().await;
}

// ───────────────────────────── apply and rollback ─────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn apply_forwards_the_activation_and_answers_applying() {
    let w = World::new();
    let pubd = Pub::new("9.0.0");
    w.feed.publish(&w.signer, &pubd);
    let (d, c, sz) = w.env.start_with_sz().await;
    manual(&c, &w.feed).await;
    call_status(&c, Request::UpdateCheck).await.unwrap();
    wait_status(&c, "staged", is_staged(&pubd.id())).await;

    let s = call_status(&c, Request::UpdateApply { when: ApplyWhen::Now }).await.unwrap();
    assert_eq!(s.phase, UpdatePhase::Applying);
    assert!(s.staged.is_some(), "still staged until the new mlcd reports");
    // The default drain is ten minutes.
    assert_eq!(sz.activations(), vec![(pubd.id(), 600_000)]);
    // The marker for the next mlcd.
    let marker: serde_json::Value = serde_json::from_slice(&std::fs::read(w.env.data().join("updates/applying.json")).unwrap()).unwrap();
    assert_eq!((marker["id"].as_str(), marker["kind"].as_str(), marker["from"].as_str()), (Some(pubd.id().as_str()), Some("apply"), Some(w.installed.to_string().as_str())));
    // A second apply while switching is refused, and checks wait.
    let e = c.call(Request::UpdateApply { when: ApplyWhen::Now }).await.unwrap_err();
    assert_eq!(code(&e), ErrorCode::Conflict, "{e}");
    let e = c.call(Request::UpdateCheck).await.unwrap_err();
    assert_eq!(code(&e), ErrorCode::Conflict, "{e}");
    assert_eq!(sz.activations().len(), 1);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_drain_follows_the_setting_without_a_restart() {
    let w = World::new();
    let pubd = Pub::new("9.0.0");
    w.feed.publish(&w.signer, &pubd);
    let (d, c, sz) = w.env.start_with_sz().await;
    manual(&c, &w.feed).await;
    call_status(&c, Request::UpdateCheck).await.unwrap();
    wait_status(&c, "staged", is_staged(&pubd.id())).await;
    set(&c, "updates.drain_minutes", json!(3)).await;
    call_status(&c, Request::UpdateApply { when: ApplyWhen::Now }).await.unwrap();
    assert_eq!(sz.activations(), vec![(pubd.id(), 180_000)]);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn apply_needs_a_staged_release_and_sub_zero() {
    let w = World::new();
    let pubd = Pub::new("9.0.0");
    w.feed.publish(&w.signer, &pubd);
    // No sub-zero at all.
    let (d, c) = w.env.start().await;
    let e = c.call(Request::UpdateApply { when: ApplyWhen::Now }).await.unwrap_err();
    assert_eq!(code(&e), ErrorCode::NotFound, "nothing staged: {e}");
    let e = c.call(Request::UpdateApply { when: ApplyWhen::WhenIdle }).await.unwrap_err();
    assert_eq!(code(&e), ErrorCode::NotFound, "{e}");
    manual(&c, &w.feed).await;
    call_status(&c, Request::UpdateCheck).await.unwrap();
    wait_status(&c, "staged", is_staged(&pubd.id())).await;
    let e = c.call(Request::UpdateApply { when: ApplyWhen::Now }).await.unwrap_err();
    assert_eq!(code(&e), ErrorCode::Unavailable, "{e}");
    assert!(message(&e).contains("sub-zero is not connected"), "{e}");
    let s = status(&c).await;
    assert!(s.staged.is_some(), "the staged release is kept: {s:#?}");
    assert!(matches!(s.phase, UpdatePhase::Failed { .. }), "{s:#?}");
    assert!(!w.env.data().join("updates/applying.json").exists(), "no marker for a request that never left");
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_of_sub_zero_reaches_the_caller_and_can_be_retried() {
    let w = World::new();
    let pubd = Pub::new("9.0.0");
    w.feed.publish(&w.signer, &pubd);
    let (d, c, sz) = w.env.start_with_sz().await;
    manual(&c, &w.feed).await;
    call_status(&c, Request::UpdateCheck).await.unwrap();
    wait_status(&c, "staged", is_staged(&pubd.id())).await;

    sz.respond_with(|req| match req {
        SzRequest::ActivateRelease { .. } => Err(RpcError::new(ErrorCode::Conflict, "release is not staged")),
        _ => Ok(SzResponse::Ok),
    });
    let e = c.call(Request::UpdateApply { when: ApplyWhen::Now }).await.unwrap_err();
    assert_eq!((code(&e), message(&e).as_str()), (ErrorCode::Conflict, "release is not staged"));
    let s = status(&c).await;
    assert!(s.last_error.as_deref().is_some_and(|m| m.contains("release is not staged")), "{s:#?}");
    assert_eq!(s.phase, UpdatePhase::Failed { message: "release is not staged".into() });
    assert!(s.staged.is_some());
    assert!(!w.env.data().join("updates/applying.json").exists());

    // sub-zero is fine now: the same request goes through from the Failed phase.
    sz.respond_with(|req| match req {
        SzRequest::ActivateRelease { id, .. } => Ok(SzResponse::Release(release_info(id))),
        _ => Ok(SzResponse::Ok),
    });
    let s = call_status(&c, Request::UpdateApply { when: ApplyWhen::Now }).await.unwrap();
    assert_eq!(s.phase, UpdatePhase::Applying);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn when_idle_waits_for_a_busy_agent_and_then_applies() {
    let w = World::new();
    let pubd = Pub::new("9.0.0");
    w.feed.publish(&w.signer, &pubd);
    let sz = FakeSz::start(w.env.sz_socket());
    let (d, c) = w.env.start_cfg(w.env.config(vec![slow(Duration::from_millis(1500))], true)).await;
    sz.wait_subscribed().await;

    // A busy agent: its turn takes several seconds.
    let project = w.env.dir.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let cat = match c.call(Request::CreateCategory { name: "demo".into(), root: project }).await.unwrap() {
        Response::Category(cat) => cat,
        other => panic!("{other:?}"),
    };
    let agent = match c
        .call(Request::SpawnAgent {
            category: cat.id,
            spec: AgentSpec {
                name: "slowpoke".into(),
                provider: "custom:slow".parse().unwrap(),
                model: "mock".into(),
                system_prompt: None,
                permission_mode: PermissionMode::WorkspaceWrite,
                reasoning_effort: None,
                tuning: Default::default(),
            },
            placement: AgentPlacement::NewChannel,
            initial_prompt: None,
        })
        .await
        .unwrap()
    {
        Response::Agent(a) => a,
        other => panic!("{other:?}"),
    };
    c.call(Request::SendMessage { room: agent.room, text: "take your time".into() }).await.unwrap();
    let mut events = c.events();

    // The feed and the policy arrive while it works; the release is staged but not applied.
    set(&c, "updates.apply", json!("when-idle")).await;
    automatic(&c, &w.feed).await;
    wait_status(&c, "staged", is_staged(&pubd.id())).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let nothing_yet = sz.activations();
    let still_busy = match c.call(Request::ListAgents { category: Some(cat.id) }).await.unwrap() {
        Response::Agents(a) => a.iter().any(|x| x.id == agent.id && x.state.lifecycle() == Lifecycle::Busy),
        other => panic!("{other:?}"),
    };
    assert!(still_busy, "the turn is still running");
    assert!(nothing_yet.is_empty(), "no apply while an agent is busy: {nothing_yet:?}");

    // Once the turn ends, the next look applies it.
    let finished = tokio::time::timeout(WAIT, async {
        loop {
            match events.recv().await {
                Ok(Event::MessageFinished { room, .. }) if room == agent.room => return,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("{e}"),
            }
        }
    })
    .await;
    assert!(finished.is_ok(), "the turn ends");
    sz.wait_request("ActivateRelease", |r| matches!(r, SzRequest::ActivateRelease { .. })).await;
    assert_eq!(sz.activations(), vec![(pubd.id(), 600_000)]);
    wait_status(&c, "applying", |s| s.phase == UpdatePhase::Applying).await;
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_armed_when_idle_apply_fires_when_nothing_is_busy() {
    let w = World::new();
    let pubd = Pub::new("9.0.0");
    w.feed.publish(&w.signer, &pubd);
    let (d, c, sz) = w.env.start_with_sz().await;
    manual(&c, &w.feed).await;
    call_status(&c, Request::UpdateCheck).await.unwrap();
    wait_status(&c, "staged", is_staged(&pubd.id())).await;
    // No agent is busy: `WhenIdle` has nothing to wait for.
    let s = call_status(&c, Request::UpdateApply { when: ApplyWhen::WhenIdle }).await.unwrap();
    assert_eq!(s.phase, UpdatePhase::Applying);
    assert_eq!(sz.activations().len(), 1);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_automatic_apply_is_not_retried_every_minute() {
    let w = World::new();
    let pubd = Pub::new("9.0.0");
    w.feed.publish(&w.signer, &pubd);
    let (d, c, sz) = w.env.start_with_sz().await;
    sz.respond_with(|req| match req {
        SzRequest::ActivateRelease { .. } => Err(RpcError::new(ErrorCode::Conflict, "schema too old")),
        _ => Ok(SzResponse::Ok),
    });
    set(&c, "updates.apply", json!("when-idle")).await;
    automatic(&c, &w.feed).await;
    wait_status(&c, "the refusal", |s| matches!(s.phase, UpdatePhase::Failed { .. })).await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(sz.activations().len(), 1, "asked once, refused once: {:?}", sz.requests());
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rollback_asks_sub_zero_for_the_previous_release() {
    let env = TestEnv::new();
    let first = install_current(&env.data(), "first");
    let second = install_current(&env.data(), "second");
    assert_ne!(first, second);
    assert_eq!(Releases::new(&env.data()).previous(), Some(first.clone()));
    let (d, c, sz) = env.start_with_sz().await;
    let s = call_status(&c, Request::UpdateRollback).await.unwrap();
    assert_eq!(s.phase, UpdatePhase::Applying);
    assert!(sz.requests().iter().any(|r| matches!(r, SzRequest::RollbackRelease)));
    let marker: serde_json::Value = serde_json::from_slice(&std::fs::read(env.data().join("updates/applying.json")).unwrap()).unwrap();
    assert_eq!((marker["id"].as_str(), marker["kind"].as_str()), (Some(first.to_string().as_str()), Some("rollback")));
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rollback_without_a_previous_release_or_sub_zero() {
    // One release only: nothing to go back to.
    let env = TestEnv::new();
    install_current(&env.data(), "only");
    let (d, c, _sz) = env.start_with_sz().await;
    let e = c.call(Request::UpdateRollback).await.unwrap_err();
    assert_eq!(code(&e), ErrorCode::Conflict, "{e}");
    assert_eq!(status(&c).await.phase, UpdatePhase::Idle);
    d.shutdown().await;

    // Two releases but no sub-zero.
    let env = TestEnv::new();
    install_current(&env.data(), "first");
    install_current(&env.data(), "second");
    let (d, c) = env.start().await;
    let e = c.call(Request::UpdateRollback).await.unwrap_err();
    assert_eq!(code(&e), ErrorCode::Unavailable, "{e}");
    assert!(message(&e).contains("sub-zero is not connected"), "{e}");
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rollback_announced_by_sub_zero_is_the_outcome() {
    let w = World::new();
    let pubd = Pub::new("9.0.0");
    w.feed.publish(&w.signer, &pubd);
    let (d, c, sz) = w.env.start_with_sz().await;
    manual(&c, &w.feed).await;
    call_status(&c, Request::UpdateCheck).await.unwrap();
    wait_status(&c, "staged", is_staged(&pubd.id())).await;
    call_status(&c, Request::UpdateApply { when: ApplyWhen::Now }).await.unwrap();
    // sub-zero's event (forwarded by the link) settles the phase and the outcome without a restart.
    sz.emit(SzEvent::ReleaseRolledBack { from: pubd.id(), to: w.installed.to_string(), reason: "the UI crashed twice".into() });
    let s = wait_status(&c, "the outcome", |s| s.last_outcome.is_some()).await;
    assert_eq!(
        s.last_outcome,
        Some(UpdateOutcome::RolledBack { from: pubd.id(), to: w.installed.to_string(), reason: "the UI crashed twice".into(), at_ms: match &s.last_outcome {
            Some(UpdateOutcome::RolledBack { at_ms, .. }) => *at_ms,
            _ => unreachable!(),
        } })
    );
    assert!(s.staged.is_none() && s.phase == UpdatePhase::Idle, "the release that failed is not staged any more: {s:#?}");
    assert!(!w.env.data().join("updates/applying.json").exists());
    d.shutdown().await;
}

// ───────────────────────────── refusals of the updater ─────────────────────────────

/// Publish a good release, stage it, and return the world (manual checks only).
async fn with_a_staged_release() -> (World, DaemonHandle, Client, Pub) {
    let w = World::new();
    let good = Pub::new("9.0.0");
    w.feed.publish(&w.signer, &good);
    let (d, c) = w.env.start().await;
    manual(&c, &w.feed).await;
    call_status(&c, Request::UpdateCheck).await.unwrap();
    wait_status(&c, "staged", is_staged(&good.id())).await;
    (w, d, c, good)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tampered_manifest_is_reported_and_keeps_the_good_state() {
    let (w, d, c, good) = with_a_staged_release().await;
    // A byte flipped after signing: the version changes, the signature does not.
    let path = w.feed.manifest_path("stable");
    let text = std::fs::read_to_string(&path).unwrap().replace("\"9.0.0\"", "\"9.0.1\"");
    std::fs::write(&path, text).unwrap();
    let s = call_status(&c, Request::UpdateCheck).await.unwrap();
    assert!(s.last_error.as_deref().is_some_and(|e| e.contains("signature")), "{s:#?}");
    assert!(is_staged(&good.id())(&s), "the staged release survives: {s:#?}");
    assert!(s.available.is_none());
    let st = mlc_release::state::UpdateState::load(&w.env.data()).unwrap();
    assert_eq!(st.highest_seen("stable").map(|v| v.to_string()), Some("9.0.0".into()), "the floor did not move for an unverified manifest");
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_expired_manifest_is_reported() {
    let w = World::new();
    let mut old = Pub::new("9.0.0");
    old.published_ms = now_ms() - 2 * 86_400_000;
    old.expires_ms = now_ms() - 86_400_000;
    w.feed.publish(&w.signer, &old);
    let (d, c) = w.env.start().await;
    manual(&c, &w.feed).await;
    let s = call_status(&c, Request::UpdateCheck).await.unwrap();
    assert!(s.last_error.as_deref().is_some_and(|e| e.contains("expired")), "{s:#?}");
    assert!(s.available.is_none() && s.staged.is_none() && s.phase == UpdatePhase::Idle);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_manifest_signed_by_an_untrusted_key_is_reported() {
    let w = World::new();
    let stranger = Signer::new();
    w.feed.publish(&stranger, &Pub::new("9.0.0"));
    let (d, c) = w.env.start().await;
    manual(&c, &w.feed).await;
    let s = call_status(&c, Request::UpdateCheck).await.unwrap();
    assert!(s.last_error.as_deref().is_some_and(|e| e.contains("signature")), "{s:#?}");
    assert!(s.available.is_none() && s.staged.is_none());
    assert!(!w.env.data().join("releases/9.0.0+a1b2c3d4e5f6").exists(), "nothing was installed");
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_release_than_one_seen_is_refused() {
    let (w, d, c, _good) = with_a_staged_release().await;
    let mut older = Pub::new("8.0.0");
    older.salt = "older".into();
    // Newer than installed (0.1.0) but older than the 9.0.0 this installation has seen.
    w.feed.publish(&w.signer, &older);
    let s = call_status(&c, Request::UpdateCheck).await.unwrap();
    assert!(s.last_error.as_deref().is_some_and(|e| e.contains("refusing to go back")), "{s:#?}");
    assert!(s.staged.as_ref().is_some_and(|r| r.version == "9.0.0"));
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_feed_that_cannot_be_read_is_an_error_in_the_status_not_a_crash() {
    let w = World::new();
    let (d, c) = w.env.start().await;
    manual(&c, &w.feed).await;
    // The feed directory is empty.
    let s = call_status(&c, Request::UpdateCheck).await.unwrap();
    assert!(s.last_error.is_some(), "{s:#?}");
    // A manifest that is garbage.
    let dir = w.feed.platform_dir("stable");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("release.json"), b"\xff\xfenot json").unwrap();
    std::fs::write(dir.join("release.json.sig"), b"{}").unwrap();
    let s = call_status(&c, Request::UpdateCheck).await.unwrap();
    assert!(s.last_error.is_some() && s.available.is_none(), "{s:#?}");
    d.shutdown().await;
}

// ───────────────────────────── cancel ─────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_stops_a_download_and_leaves_nothing_behind() {
    let w = World::new();
    let pubd = Pub::new("9.0.0");
    w.feed.publish(&w.signer, &pubd);
    let (d, c) = w.env.start().await;
    manual(&c, &w.feed).await;
    set(&c, "updates.debug.stage_delay_ms", json!(20_000)).await;
    call_status(&c, Request::UpdateCheck).await.unwrap();
    wait_status(&c, "the download", |s| matches!(s.phase, UpdatePhase::Downloading { .. })).await;

    let s = call_status(&c, Request::UpdateCancel).await.unwrap();
    let s = if s.phase == UpdatePhase::Idle { s } else { wait_status(&c, "idle after cancel", |s| s.phase == UpdatePhase::Idle).await };
    assert!(s.staged.is_none() && s.available.is_some(), "the release is still on offer: {s:#?}");
    assert!(s.last_error.is_none(), "a cancel is not an error: {s:#?}");
    let releases = w.env.data().join("releases");
    let leftovers: Vec<_> = std::fs::read_dir(&releases)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .filter(|n| n.contains("9.0.0"))
        .collect();
    assert!(leftovers.is_empty(), "no staging directory or release: {leftovers:?}");

    // The same request works once nothing holds it back.
    set(&c, "updates.debug.stage_delay_ms", json!(0)).await;
    let s = call_status(&c, Request::UpdateDownload).await.unwrap();
    assert!(is_staged(&pubd.id())(&s), "{s:#?}");
    // Cancel with nothing running is fine.
    let s = call_status(&c, Request::UpdateCancel).await.unwrap();
    assert!(is_staged(&pubd.id())(&s));
    d.shutdown().await;
}

// ───────────────────────────── the scheduler ─────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_scheduler_stays_idle_when_updates_are_not_enabled() {
    // 1. No feed.
    let w = World::new();
    w.feed.publish(&w.signer, &Pub::new("9.0.0"));
    let (d, c) = w.env.start().await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    let s = status(&c).await;
    assert!(s.last_check_ms.is_none() && s.next_check_ms.is_none() && s.staged.is_none(), "{s:#?}");

    // 2. A feed, but `check = never`.
    set(&c, "updates.check", json!("never")).await;
    set(&c, "updates.url", json!(w.feed.url())).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    let s = status(&c).await;
    assert!(s.last_check_ms.is_none() && s.next_check_ms.is_none() && s.staged.is_none(), "{s:#?}");
    d.shutdown().await;

    // 3. A feed and a schedule, but no trusted key: off, and it says why.
    let env = TestEnv::new();
    install_current(&env.data(), "x");
    let feed = FeedDir::new(&env);
    feed.publish(&Signer::new(), &Pub::new("9.0.0"));
    let (d, c) = env.start().await;
    automatic(&c, &feed).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    let s = status(&c).await;
    assert_eq!(s.trusted_keys, 0);
    assert!(s.last_check_ms.is_none() && s.staged.is_none(), "{s:#?}");
    assert!(s.last_error.as_deref().is_some_and(|e| e.contains("no trusted release key")), "{s:#?}");
    // A manual check reports the updater's own refusal.
    let s = call_status(&c, Request::UpdateCheck).await.unwrap();
    assert!(s.last_error.as_deref().is_some_and(|e| e.contains("no trusted release key")), "{s:#?}");
    d.shutdown().await;

    // 4. A feed and keys, but a dev build (no `releases/current`).
    let env = TestEnv::new();
    let signer = Signer::new();
    trust(&env.data(), &[&signer]);
    let feed = FeedDir::new(&env);
    feed.publish(&signer, &Pub::new("9.0.0"));
    let (d, c) = env.start().await;
    automatic(&c, &feed).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    let s = status(&c).await;
    assert!(s.last_check_ms.is_none() && s.staged.is_none(), "{s:#?}");
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn settings_take_effect_without_a_restart() {
    let w = World::new();
    let mut beta = Pub::new("9.0.0");
    beta.channel = "beta".into();
    w.feed.publish(&w.signer, &beta);
    let (d, c) = w.env.start().await;
    // Off, then on: the feed and the channel are read as they change.
    set(&c, "updates.channel", json!("beta")).await;
    automatic(&c, &w.feed).await;
    wait_status(&c, "the beta release", is_staged(&beta.id())).await;
    assert_eq!(status(&c).await.settings.unwrap().channel, "beta");

    // The channel without a release: the next check reports it and the staged release stays.
    set(&c, "updates.channel", json!("stable")).await;
    let s = wait_status(&c, "an error from the empty channel", |s| s.last_error.is_some()).await;
    assert!(is_staged(&beta.id())(&s), "{s:#?}");

    // Turning the schedule off: no further checks.
    set(&c, "updates.check", json!("never")).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let at = status(&c).await.last_check_ms;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let s = status(&c).await;
    assert_eq!(s.last_check_ms, at, "no check with check=never");
    assert_eq!(s.next_check_ms, None);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn daily_checks_repeat_and_startup_checks_do_not() {
    let w = World::new();
    w.feed.publish(&w.signer, &Pub::new("9.0.0"));
    let (d, c) = w.env.start().await;
    automatic(&c, &w.feed).await;
    let first = wait_status(&c, "the first check", |s| s.last_check_ms.is_some()).await;
    assert!(first.next_check_ms.is_some(), "the next check is scheduled: {first:#?}");
    let again = wait_status(&c, "a second check", |s| s.last_check_ms > first.last_check_ms).await;
    assert!(again.next_check_ms > again.last_check_ms);
    d.shutdown().await;

    let w = World::new();
    w.feed.publish(&w.signer, &Pub::new("9.0.0"));
    let (d, c) = w.env.start().await;
    set(&c, "updates.check", json!("startup")).await;
    automatic(&c, &w.feed).await;
    let first = wait_status(&c, "the startup check", |s| s.last_check_ms.is_some()).await;
    tokio::time::sleep(Duration::from_millis(1800)).await;
    let s = status(&c).await;
    assert_eq!(s.last_check_ms, first.last_check_ms, "only one check at start");
    assert_eq!(s.next_check_ms, None);
    d.shutdown().await;
}

// ───────────────────────────── restarts ─────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_restores_the_staged_release() {
    let w = World::new();
    let pubd = Pub::new("9.0.0");
    w.feed.publish(&w.signer, &pubd);
    let (d, c) = w.env.start().await;
    manual(&c, &w.feed).await;
    call_status(&c, Request::UpdateCheck).await.unwrap();
    let before = wait_status(&c, "staged", is_staged(&pubd.id())).await;
    d.shutdown().await;
    drop(c);

    let (d, c) = w.env.start().await;
    let after = status(&c).await;
    assert_eq!(after.staged, before.staged, "the staged release, notes included, is back");
    assert_eq!(after.phase, UpdatePhase::Staged);
    assert_eq!(after.last_check_ms, before.last_check_ms);
    assert!(after.installed_mode && after.feed_configured);
    d.shutdown().await;
    drop(c);

    // A staged release that failed (marked Bad) or is gone is forgotten, in memory and in the state file.
    let releases = Releases::new(&w.env.data());
    releases.set_status(&ReleaseId::parse(&pubd.id()).unwrap(), ReleaseStatus::Bad).unwrap();
    let (d, c) = w.env.start().await;
    let s = status(&c).await;
    assert!(s.staged.is_none() && s.phase == UpdatePhase::Idle, "{s:#?}");
    assert_eq!(mlc_release::state::UpdateState::load(&w.env.data()).unwrap().staged, None);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bad_release_is_not_staged_again() {
    let w = World::new();
    let pubd = Pub::new("9.0.0");
    w.feed.publish(&w.signer, &pubd);
    let (d, c) = w.env.start().await;
    manual(&c, &w.feed).await;
    call_status(&c, Request::UpdateCheck).await.unwrap();
    wait_status(&c, "staged", is_staged(&pubd.id())).await;
    d.shutdown().await;
    drop(c);
    Releases::new(&w.env.data()).set_status(&ReleaseId::parse(&pubd.id()).unwrap(), ReleaseStatus::Bad).unwrap();

    let (d, c) = w.env.start().await;
    let s = call_status(&c, Request::UpdateCheck).await.unwrap();
    // Offered by the feed, but it failed here before: not downloaded, not staged, and the reason is shown.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let s2 = status(&c).await;
    assert!(s.staged.is_none() && s2.staged.is_none(), "{s2:#?}");
    assert!(s2.last_error.as_deref().is_some_and(|e| e.contains("rolled back")), "{s2:#?}");
    d.shutdown().await;
}

fn write_json(path: &Path, v: serde_json::Value) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, serde_json::to_vec_pretty(&v).unwrap()).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_outcome_of_the_last_activation_is_reported_once_and_cleared() {
    // Applied: sub-zero's file names the release that went live.
    let w = World::new();
    let pubd = Pub::new("9.0.0");
    w.feed.publish(&w.signer, &pubd);
    let (d, c) = w.env.start().await;
    manual(&c, &w.feed).await;
    call_status(&c, Request::UpdateCheck).await.unwrap();
    wait_status(&c, "staged", is_staged(&pubd.id())).await;
    d.shutdown().await;
    drop(c);

    let releases = Releases::new(&w.env.data());
    {
        let _lock = releases.lock().unwrap();
        releases.switch_current(&ReleaseId::parse(&pubd.id()).unwrap()).unwrap();
    }
    let last = w.env.data().join("releases/last-activation.json");
    write_json(&last, json!({"id": pubd.id(), "outcome": "applied", "reason": "healthy", "ms": 1234}));
    write_json(&w.env.data().join("updates/applying.json"), json!({"id": pubd.id(), "from": w.installed.to_string(), "kind": "apply", "at_ms": 1}));
    let (d, c) = w.env.start().await;
    let s = status(&c).await;
    assert_eq!(s.last_outcome, Some(UpdateOutcome::Applied { id: pubd.id(), at_ms: 1234 }), "{s:#?}");
    assert!(!last.exists(), "the report is cleared");
    assert!(!w.env.data().join("updates/applying.json").exists(), "and so is the marker");
    assert!(s.staged.is_none() && s.phase == UpdatePhase::Idle, "what went live is no longer staged: {s:#?}");
    assert_eq!(s.installed.as_ref().map(|i| i.id.clone()), Some(pubd.id()));
    d.shutdown().await;
    drop(c);

    // Not reported twice.
    let (d, c) = w.env.start().await;
    assert_eq!(status(&c).await.last_outcome, None);
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rolled_back_activation_carries_its_reason() {
    let w = World::new();
    write_json(
        &w.env.data().join("releases/last-activation.json"),
        json!({"id": "9.0.0+a1b2c3d4e5f6", "outcome": "rolled_back", "reason": "mlcd did not answer the health check", "ms": 99, "to": w.installed.to_string()}),
    );
    let (d, c) = w.env.start().await;
    assert_eq!(
        status(&c).await.last_outcome,
        Some(UpdateOutcome::RolledBack {
            from: "9.0.0+a1b2c3d4e5f6".into(),
            to: w.installed.to_string(),
            reason: "mlcd did not answer the health check".into(),
            at_ms: 99
        })
    );
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn garbage_activation_files_are_ignored_and_removed() {
    let w = World::new();
    let last = w.env.data().join("releases/last-activation.json");
    std::fs::write(&last, b"\xff not json").unwrap();
    std::fs::write(w.env.data().join("updates/applying.json"), b"{").unwrap();
    let (d, c) = w.env.start().await;
    let s = status(&c).await;
    assert!(s.last_outcome.is_none() && s.phase == UpdatePhase::Idle, "{s:#?}");
    assert!(!last.exists());
    // An outcome nobody knows is dropped too.
    write_json(&last, json!({"id": "1.0.0+aaaaaaa", "outcome": "exploded", "ms": 1}));
    d.shutdown().await;
    let (d, c) = w.env.start().await;
    assert!(status(&c).await.last_outcome.is_none());
    assert!(!last.exists());
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_marker_alone_settles_an_applied_or_rolled_back_request() {
    // The new release is current: applied.
    let w = World::new();
    write_json(&w.env.data().join("updates/applying.json"), json!({"id": w.installed.to_string(), "from": null, "kind": "apply", "at_ms": 1}));
    let (d, c) = w.env.start().await;
    assert!(matches!(status(&c).await.last_outcome, Some(UpdateOutcome::Applied { ref id, .. }) if *id == w.installed.to_string()));
    d.shutdown().await;

    // The request was never carried out (still on the release it started from): nothing to report.
    let w = World::new();
    write_json(&w.env.data().join("updates/applying.json"), json!({"id": "9.0.0+a1b2c3d4e5f6", "from": w.installed.to_string(), "kind": "apply", "at_ms": 1}));
    let (d, c) = w.env.start().await;
    assert_eq!(status(&c).await.last_outcome, None);
    assert!(!w.env.data().join("updates/applying.json").exists());
    d.shutdown().await;

    // A rollback that took effect.
    let env = TestEnv::new();
    let first = install_current(&env.data(), "first");
    let second = install_current(&env.data(), "second");
    {
        let releases = Releases::new(&env.data());
        let _lock = releases.lock().unwrap();
        releases.switch_current(&first).unwrap();
    }
    write_json(&env.data().join("updates/applying.json"), json!({"id": first.to_string(), "from": second.to_string(), "kind": "rollback", "at_ms": 1}));
    let (d, c) = env.start().await;
    match status(&c).await.last_outcome {
        Some(UpdateOutcome::RolledBack { from, to, .. }) => assert_eq!((from, to), (second.to_string(), first.to_string())),
        other => panic!("{other:?}"),
    }
    d.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_marker_is_resolved_through_list_releases_when_no_file_can() {
    // Neither the file nor the current release say what happened: sub-zero knows.
    let w = World::new();
    let target = "9.0.0+a1b2c3d4e5f6";
    write_json(&w.env.data().join("updates/applying.json"), json!({"id": target, "from": null, "kind": "apply", "at_ms": 1}));
    let sz = FakeSz::start(w.env.sz_socket());
    sz.respond_with(move |req| match req {
        SzRequest::ListReleases => Ok(SzResponse::Releases(vec![ReleaseInfo { id: target.into(), status: ReleaseStatus::Bad, ..Default::default() }])),
        _ => Ok(SzResponse::Ok),
    });
    let (d, c) = w.env.start_cfg(w.env.config(Vec::new(), true)).await;
    let s = wait_status(&c, "the outcome", |s| s.last_outcome.is_some()).await;
    match s.last_outcome {
        Some(UpdateOutcome::RolledBack { from, to, .. }) => assert_eq!((from.as_str(), to), (target, w.installed.to_string())),
        other => panic!("{other:?}"),
    }
    assert!(!w.env.data().join("updates/applying.json").exists());
    d.shutdown().await;
}

// ───────────────────────────── regressions of the integration review ─────────────────────────────

/// Publish `p` and make the daemon of `w` look at the feed by hand only.
async fn staged_world() -> (World, Pub) {
    let w = World::new();
    let pubd = Pub::new("9.0.0");
    w.feed.publish(&w.signer, &pubd);
    (w, pubd)
}

/// A client that asks for a download and goes away while it runs (the person closes the app, the connection
/// flaps) must not leave the service in `Downloading` for ever: spec §8 has one state machine, and `Apply` is
/// refused and `Check` is disabled in that phase.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_whose_client_goes_away_does_not_leave_the_service_downloading() {
    let (w, pubd) = staged_world().await;
    let (d, c) = w.env.start().await;
    manual(&c, &w.feed).await;
    // A pause before every download, so the test can reach the middle of one.
    set(&c, "updates.debug.stage_delay_ms", json!(4_000)).await;
    // The check finds the release and starts the background download; cancel it, the release stays on offer.
    call_status(&c, Request::UpdateCheck).await.unwrap();
    wait_status(&c, "the background download", |s| matches!(s.phase, UpdatePhase::Downloading { .. })).await;
    call_status(&c, Request::UpdateCancel).await.unwrap();
    wait_status(&c, "idle after the cancel", |s| s.phase == UpdatePhase::Idle && s.available.is_some()).await;

    // A second client asks for the download itself: the request is answered when the download ends.
    let a = Client::connect(d.socket_path(), "short-lived").await.unwrap();
    let a2 = a.clone();
    let asking = tokio::spawn(async move { a2.call(Request::UpdateDownload).await });
    wait_status(&c, "the requested download", |s| matches!(s.phase, UpdatePhase::Downloading { .. })).await;

    // The client goes away: mlcd drops its pending requests.
    asking.abort();
    drop(a);
    // The pause is 4 s: a download that were still running would be staged (or failed) by now.
    tokio::time::sleep(Duration::from_secs(8)).await;

    let s = status(&c).await;
    assert!(
        !matches!(s.phase, UpdatePhase::Downloading { .. } | UpdatePhase::Checking),
        "nothing is downloading any more, but the status still says so (Apply is refused, Check is disabled): {s:#?}"
    );
    let _ = pubd;
    d.shutdown().await;
}

/// `ActivateRelease` is answered by sub-zero only after it has drained busy agents (up to `drain_ms`, ten
/// minutes by default), but mlcd waits for the answer for 30 seconds only. A slow drain must not turn into
/// "The update failed" while sub-zero is still working (and about to restart mlcd).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_drain_is_not_reported_as_a_failed_activation() {
    let (w, pubd) = staged_world().await;
    let (d, c, sz) = w.env.start_with_sz().await;
    manual(&c, &w.feed).await;
    call_status(&c, Request::UpdateCheck).await.unwrap();
    wait_status(&c, "staged", is_staged(&pubd.id())).await;
    // sub-zero is draining busy agents: it answers after 38 s.
    let finish = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let finish_in_sz = finish.clone();
    sz.respond_with(move |req| match req {
        SzRequest::ActivateRelease { id, .. } => {
            let until = std::time::Instant::now() + Duration::from_secs(38);
            while std::time::Instant::now() < until && !finish_in_sz.load(std::sync::atomic::Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(SzResponse::Release(release_info(id)))
        }
        _ => Ok(SzResponse::Ok),
    });
    let s = call_status(&c, Request::UpdateApply { when: ApplyWhen::Now }).await.unwrap();
    assert_eq!(s.phase, UpdatePhase::Applying);
    // 33 s later sub-zero is still inside its drain (the default drain is 600 s).
    tokio::time::sleep(Duration::from_secs(33)).await;
    let s = status(&c).await;
    assert_eq!(
        s.phase,
        UpdatePhase::Applying,
        "sub-zero has not answered and has not refused: the activation is still running, mlcd must not give up on it: {s:#?}"
    );
    finish.store(true, std::sync::atomic::Ordering::Relaxed);
    d.shutdown().await;
}

/// An agent that works for `turn` (so a when-idle apply has to wait), a staged release `9.0.0` and a fake sub-zero.
async fn busy_world(turn: Duration) -> (World, DaemonHandle, Client, FakeSz, Pub, Room) {
    let (w, pubd) = staged_world().await;
    let sz = FakeSz::start(w.env.sz_socket());
    let (d, c) = w.env.start_cfg(w.env.config(vec![slow(turn)], true)).await;
    sz.wait_subscribed().await;
    let project = w.env.dir.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let cat = match c.call(Request::CreateCategory { name: "demo".into(), root: project }).await.unwrap() {
        Response::Category(cat) => cat,
        other => panic!("{other:?}"),
    };
    let agent = match c
        .call(Request::SpawnAgent {
            category: cat.id,
            spec: AgentSpec {
                name: "slowpoke".into(),
                provider: "custom:slow".parse().unwrap(),
                model: "mock".into(),
                system_prompt: None,
                permission_mode: PermissionMode::WorkspaceWrite,
                reasoning_effort: None,
                tuning: Default::default(),
            },
            placement: AgentPlacement::NewChannel,
            initial_prompt: None,
        })
        .await
        .unwrap()
    {
        Response::Agent(a) => a,
        other => panic!("{other:?}"),
    };
    manual(&c, &w.feed).await;
    call_status(&c, Request::UpdateCheck).await.unwrap();
    wait_status(&c, "staged", is_staged(&pubd.id())).await;
    c.call(Request::SendMessage { room: agent.room, text: "take your time".into() }).await.unwrap();
    let mut busy = false;
    for _ in 0..100 {
        busy = match c.call(Request::ListAgents { category: Some(cat.id) }).await.unwrap() {
            Response::Agents(a) => a.iter().any(|x| x.id == agent.id && x.state.lifecycle() == Lifecycle::Busy),
            other => panic!("{other:?}"),
        };
        if busy {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(busy, "the agent is working");
    (w, d, c, sz, pubd, agent.room)
}

/// Wait until the turn in `room` ends.
async fn turn_ends(c: &Client, room: Room, events: &mut broadcast::Receiver<Event>) {
    let finished = tokio::time::timeout(WAIT, async {
        loop {
            match events.recv().await {
                Ok(Event::MessageFinished { room: r, .. }) if r == room => return,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("{e}"),
            }
        }
    })
    .await;
    assert!(finished.is_ok(), "the turn ends");
    let _ = c;
}

/// "Apply when idle" is for the release the person saw. When a newer release replaces the staged one while the
/// agents are busy, the request is withdrawn: the new release is not applied behind the person's back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_when_idle_apply_is_withdrawn_when_another_release_replaces_the_staged_one() {
    let (w, d, c, sz, _first, room) = busy_world(Duration::from_millis(5000)).await;
    let mut events = c.events();
    call_status(&c, Request::UpdateApply { when: ApplyWhen::WhenIdle }).await.unwrap();
    assert!(sz.activations().is_empty(), "nothing is applied while the agent is busy");
    let newer = Pub::new("9.1.0");
    w.feed.publish(&w.signer, &newer);
    call_status(&c, Request::UpdateCheck).await.unwrap();
    wait_status(&c, "the newer release staged", is_staged(&newer.id())).await;
    turn_ends(&c, room, &mut events).await;
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert!(sz.activations().is_empty(), "the request was for the first release: {:?}", sz.requests());
    d.shutdown().await;
}

/// `UpdateCancel` withdraws a pending "apply when idle".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_withdraws_a_when_idle_apply() {
    let (_w, d, c, sz, _pubd, room) = busy_world(Duration::from_millis(3000)).await;
    let mut events = c.events();
    call_status(&c, Request::UpdateApply { when: ApplyWhen::WhenIdle }).await.unwrap();
    call_status(&c, Request::UpdateCancel).await.unwrap();
    turn_ends(&c, room, &mut events).await;
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert!(sz.activations().is_empty(), "{:?}", sz.requests());
    d.shutdown().await;
}

/// A rollback to a release that failed an earlier activation is refused before anything is attempted: sub-zero
/// would refuse it, and the service must not claim `Applying` (and then "The update failed") for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rollback_to_a_bad_release_is_refused_without_an_attempt() {
    let env = TestEnv::new();
    let first = install_current(&env.data(), "first");
    install_current(&env.data(), "second");
    Releases::new(&env.data()).set_status(&first, ReleaseStatus::Bad).unwrap();
    let (d, c, sz) = env.start_with_sz().await;
    let e = c.call(Request::UpdateRollback).await.unwrap_err();
    assert_eq!(code(&e), ErrorCode::Conflict, "{e}");
    assert!(message(&e).contains("marked bad"), "{e}");
    let s = status(&c).await;
    assert_eq!(s.phase, UpdatePhase::Idle, "nothing was attempted, nothing failed: {s:#?}");
    assert!(s.last_error.is_none(), "{s:#?}");
    assert!(!sz.requests().iter().any(|r| matches!(r, SzRequest::RollbackRelease)));
    assert!(!env.data().join("updates/applying.json").exists());
    d.shutdown().await;
}

/// `Event::UpdateChanged` is "every change" of the service (module docs); the page shows the settings and
/// "Remote updates are off". Setting `updates.url` on a build that ships no trusted key (today's repository)
/// changes `feed_configured` but nothing tells the clients.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changing_the_feed_setting_is_announced_to_clients() {
    let env = TestEnv::new();
    install_current(&env.data(), "installed");
    let (d, c) = env.start().await;
    let mut events = c.events();
    assert!(!status(&c).await.feed_configured);
    set(&c, "updates.url", json!("https://updates.example.com/malachite")).await;
    assert!(status(&c).await.feed_configured, "a request sees the new setting");
    let seen = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match events.recv().await {
                Ok(Event::UpdateChanged(s)) if s.feed_configured => return s,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("{e}"),
            }
        }
    })
    .await;
    assert!(seen.is_ok(), "no UpdateChanged event followed the change of updates.url: an open Updates page keeps saying remote updates are off");
    d.shutdown().await;
}

/// The default `routing.toml` is now kept current (replaced, merged or left with a `.new` beside it); its
/// header must not promise the opposite to everybody who reads it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_default_routing_file_does_not_say_it_is_never_changed() {
    let env = TestEnv::new();
    let (d, _c) = env.start().await;
    let text = std::fs::read_to_string(env.data().join("routing.toml")).unwrap();
    assert!(
        !text.contains("never changes it") && !text.contains("wrote this file once"),
        "the header of a file that updates now merge into says the opposite:\n{}",
        text.lines().take(3).collect::<Vec<_>>().join("\n")
    );
    d.shutdown().await;
}
