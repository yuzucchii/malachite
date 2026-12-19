//! `mlc version`, `mlc update …` and `mlc daemon --restart` (docs/specs/updates.md §9): the real `mlc`
//! binary against a fake mlcd and a fake sub-zero on temp Unix sockets, and signed release feeds made with
//! `mlc_release::sign` as directories (`MLC_UPDATE_FEED_DIR`).
//!
//! Every `mlc` runs with `MLC_HOME` and `HOME` in the test's temp dir, `MLC_SUBZERO=inproc` (honoured only
//! with `MLC_HOME`) and the sub-zero socket in that dir. The release key of every test is made on the spot
//! and stored as a rotated key set with a serial far above the embedded one, so no real key is involved and
//! nothing outside the temp dir is read or written. The helpers are copied from `tests/cli.rs`, which this
//! file does not touch.

use mlc_protocol::build::{BLOB_END, BLOB_START};
use mlc_protocol::subzero::*;
use mlc_protocol::wire::{read_frame, write_frame};
use mlc_protocol::*;
use mlc_release::layout::Releases;
use mlc_release::manifest::{ReleaseId, current_platform};
use mlc_release::sign::{self, KeyPair, ManifestParams};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc};

/// Max run time of one `mlc` child.
const MLC_TIMEOUT: Duration = Duration::from_secs(60);
const DAY: u64 = 86_400_000;
/// The serial of the key set every test stores: far above the embedded one.
const STORED_SERIAL: u64 = 1_000_000;

// ───────────────────────────────────── running mlc ─────────────────────────────────────

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Out {
    fn json(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| {
            panic!(
                "stdout is not JSON ({e}): {}\nstderr: {}",
                self.stdout, self.stderr
            )
        })
    }
}

/// `mlc` confined to the temp dir. No update variable leaks in from the real environment, and PATH holds
/// nothing, so no real `codesign` or `gpg` runs unless a test puts one there.
fn mlc_cmd(home: &Path) -> tokio::process::Command {
    let empty_path = home.join("no-tools");
    std::fs::create_dir_all(&empty_path).unwrap();
    let mut c = tokio::process::Command::new(env!("CARGO_BIN_EXE_mlc"));
    c.env("MLC_HOME", home)
        .env("HOME", home)
        .env("MLC_SUBZERO", "inproc")
        .env("MLC_SUBZERO_SOCKET", home.join("sz.sock"))
        .env("MLC_SOCKET", home.join("mlcd.sock"))
        .env("PATH", empty_path)
        .env_remove("MLC_NO_AUTOSTART")
        .env_remove("SUBZERO_BIN")
        .env_remove("MLCD_BIN")
        .env_remove("MLC_UPDATE_URL")
        .env_remove("MLC_UPDATE_FEED_DIR")
        .env_remove("MLC_UPDATE_CHANNEL")
        .env_remove("MLC_UPDATE_ALLOW_LOCALHOST_HTTP")
        .env("NO_COLOR", "1")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    c
}

async fn run(mut c: tokio::process::Command) -> Out {
    let o = tokio::time::timeout(MLC_TIMEOUT, c.output())
        .await
        .expect("mlc timed out")
        .unwrap();
    Out {
        code: o.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
}

/// `mlc --no-autostart <args>` with extra environment.
async fn mlc_env(home: &Path, env: &[(&str, &Path)], args: &[&str]) -> Out {
    let mut c = mlc_cmd(home);
    c.arg("--no-autostart").args(args);
    for (k, v) in env {
        c.env(k, v);
    }
    run(c).await
}

async fn mlc(home: &Path, args: &[&str]) -> Out {
    mlc_env(home, &[], args).await
}

// ───────────────────────────────────── fake binaries, signed feeds ─────────────────────────────────────

/// A fake binary with the identity `embed_build_info!` leaves in a real one.
fn fake_binary(component: &str, version: &str, commit: &str, channel: &str, salt: &str) -> Vec<u8> {
    let mut out = format!("fake {component} {salt}\n").repeat(40).into_bytes();
    out.extend_from_slice(
        format!(
            "{BLOB_START}{{\"product\":\"malachite\",\"component\":\"{component}\",\"version\":\"{version}\",\"commit\":\"{commit}\",\"channel\":\"{channel}\",\"api\":1,\"min_peer_api\":1}}{BLOB_END}"
        )
        .as_bytes(),
    );
    out
}

fn write_bins(dir: &Path, version: &str, commit: &str, channel: &str, salt: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).unwrap();
    for name in ["mlcd", "mlc", "malachite", "malachite-ui", "subzero"] {
        let p = dir.join(name);
        std::fs::write(&p, fake_binary(name, version, commit, channel, salt)).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// A release key, trusted by `home` as a stored rotation.
fn trust(home: &Path, pairs: &[&KeyPair]) {
    use std::os::unix::fs::PermissionsExt;
    let keys = mlc_release::keys::TrustedKeys {
        format: 1,
        serial: STORED_SERIAL,
        threshold: 1,
        keys: pairs
            .iter()
            .map(|p| sign::trusted_entry(&p.public, "test key", 0, None))
            .collect(),
    };
    let dir = home.join("updates");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        dir.join("trusted-keys.json"),
        sign::trusted_bytes(&keys).unwrap(),
    )
    .unwrap();
}

struct Feed {
    /// The feed root (`MLC_UPDATE_FEED_DIR`).
    root: PathBuf,
    /// `<root>/stable/<platform>`.
    dir: PathBuf,
}

/// Publish `version` (`commit`) to a feed under `base`, signed with `key`.
fn publish(
    base: &Path,
    key: &KeyPair,
    version: &str,
    commit: &str,
    published_ms: u64,
    expires_ms: u64,
) -> Feed {
    let root = base.join("feed");
    let platform = current_platform();
    let dir = root.join("stable").join(&platform);
    let scratch = base.join(format!("build-{version}"));
    write_bins(&scratch.join("bin"), version, commit, "stable", version);
    let params = ManifestParams {
        channel: "stable".into(),
        platform: platform.clone(),
        version: version.into(),
        commit: commit.into(),
        notes: "- faster restarts\n- a fix\x1b[31m".into(),
        published_ms,
        expires_ms,
        store_schema: 4,
    };
    let manifest = sign::build_manifest(&scratch.join("bin"), None, &params).unwrap();
    let bytes = sign::manifest_bytes(&manifest).unwrap();
    let sig = sign::sign_with(&[key.secret_pkcs8_b64.as_str()], &bytes).unwrap();
    std::fs::create_dir_all(dir.join("files").join(version).join("bin")).unwrap();
    for name in ["mlcd", "mlc", "malachite", "malachite-ui", "subzero"] {
        std::fs::copy(
            scratch.join("bin").join(name),
            dir.join("files").join(version).join("bin").join(name),
        )
        .unwrap();
    }
    std::fs::write(dir.join("release.json"), &bytes).unwrap();
    std::fs::write(dir.join("release.json.sig"), &sig).unwrap();
    Feed { root, dir }
}

fn fresh_publish(base: &Path, key: &KeyPair, version: &str, commit: &str) -> Feed {
    let now = now_ms();
    publish(base, key, version, commit, now - 3_600_000, now + 30 * DAY)
}

/// A home with a trusted key and one release published in a feed.
struct Site {
    dir: tempfile::TempDir,
    key: KeyPair,
    feed: Feed,
}

impl Site {
    fn new() -> Site {
        Site::with("9.0.0", "abc1234def56")
    }

    fn with(version: &str, commit: &str) -> Site {
        let dir = tempfile::tempdir().unwrap();
        let key = sign::generate_keypair().unwrap();
        trust(dir.path(), &[&key]);
        let feed = fresh_publish(dir.path(), &key, version, commit);
        Site { dir, key, feed }
    }

    fn home(&self) -> &Path {
        self.dir.path()
    }

    async fn mlc(&self, args: &[&str]) -> Out {
        mlc_env(
            self.home(),
            &[("MLC_UPDATE_FEED_DIR", &self.feed.root)],
            args,
        )
        .await
    }

    fn id(&self) -> String {
        "9.0.0+abc1234def56".into()
    }
}

// ───────────────────────────────────── fake mlcd ─────────────────────────────────────

struct FakeMlcd {
    build: Option<BuildInfo>,
    settings: Mutex<HashMap<String, Value>>,
    /// AgentStatus answers "busy" this many times, then "idle".
    busy_polls: u32,
    polls: AtomicU32,
    update_status: Option<UpdateStatus>,
    agent: AgentInfo,
}

fn daemon_build(mutate: impl FnOnce(&mut BuildInfo)) -> BuildInfo {
    let mut b = mlc_protocol::build::current("mlcd");
    b.store_schema = 4;
    mutate(&mut b);
    b
}

fn fake_agent() -> AgentInfo {
    let cat = CategoryId::new();
    AgentInfo {
        id: AgentId::new(),
        category: cat,
        room: Room::channel(ChannelId::new()),
        spec: AgentSpec {
            name: "coder".into(),
            provider: ProviderId::Custom("mock".into()),
            model: "echo".into(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: Default::default(),
        },
        state: AgentState::Thinking,
        branch: "agent/coder-abcd".into(),
        workdir: PathBuf::from("/tmp/w"),
        input_tokens: 0,
        output_tokens: 0,
        created_ms: now_ms(),
        meta: Default::default(),
    }
}

impl FakeMlcd {
    fn new(build: Option<BuildInfo>) -> FakeMlcd {
        FakeMlcd {
            build,
            settings: Mutex::new(HashMap::new()),
            busy_polls: 0,
            polls: AtomicU32::new(0),
            update_status: None,
            agent: fake_agent(),
        }
    }
    fn setting(self, key: &str, v: Value) -> Self {
        self.settings.lock().unwrap().insert(key.into(), v);
        self
    }
}

fn start_mlcd(dir: &Path, fake: FakeMlcd) -> Arc<FakeMlcd> {
    let listener = UnixListener::bind(dir.join("mlcd.sock")).unwrap();
    let fake = Arc::new(fake);
    let f2 = fake.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(serve_mlcd(s, f2.clone()));
        }
    });
    fake
}

async fn serve_mlcd(stream: UnixStream, fake: Arc<FakeMlcd>) {
    let (mut rd, mut wr) = stream.into_split();
    while let Ok(Some(frame)) = read_frame::<_, ClientFrame>(&mut rd).await {
        let result: Result<Response, RpcError> = match frame.request {
            Request::Hello { .. } => Ok(Response::Hello {
                protocol_version: PROTOCOL_VERSION,
                daemon_version: "0.1.0-fake".into(),
                build: fake.build.clone(),
            }),
            Request::Subscribe { .. } => Ok(Response::Ok),
            Request::ListCategories => Ok(Response::Categories(vec![])),
            Request::GetSetting { key } => Ok(Response::Setting(
                fake.settings.lock().unwrap().get(&key).cloned(),
            )),
            Request::AgentStatus { .. } => {
                let n = fake.polls.fetch_add(1, Ordering::SeqCst);
                let rows = if n < fake.busy_polls {
                    vec![lifecycle::AgentStatusEntry {
                        lifecycle: Lifecycle::Busy,
                        agent: fake.agent.clone(),
                        current_task: Some("fix the parser".into()),
                        last_active_ms: now_ms(),
                        resident: true,
                        builtin: false,
                    }]
                } else {
                    vec![]
                };
                Ok(Response::AgentStatuses(rows))
            }
            Request::UpdateStatus => match &fake.update_status {
                Some(s) => Ok(Response::Update(s.clone())),
                None => Err(RpcError::bad_request(
                    "unsupported request: older than the client",
                )),
            },
            other => Err(RpcError::bad_request(format!(
                "fake mlcd does not handle {other:?}"
            ))),
        };
        if write_frame(
            &mut wr,
            &ServerFrame::Response {
                id: frame.id,
                result,
            },
        )
        .await
        .is_err()
        {
            break;
        }
    }
}

// ───────────────────────────────────── fake sub-zero ─────────────────────────────────────

#[derive(Clone)]
enum Scenario {
    /// The switch is committed, then the release passes its probation.
    Good,
    /// The switch is committed, then the release is rolled back.
    RollsBack(String),
    /// sub-zero refuses the request.
    Refuse(String),
}

struct FakeSz {
    build: Option<BuildInfo>,
    scenario: Scenario,
    /// Every request after Hello, in order.
    log: Mutex<Vec<SzRequest>>,
    events: broadcast::Sender<SzEvent>,
    mlcd_pid: AtomicU32,
}

fn release_info(id: &str, status: ReleaseStatus, active: bool) -> ReleaseInfo {
    ReleaseInfo {
        id: id.into(),
        version: id.split('+').next().unwrap_or_default().into(),
        commit: id.split('+').nth(1).unwrap_or_default().into(),
        channel: "stable".into(),
        status,
        active,
        previous: false,
        installed_ms: now_ms(),
        activated_ms: Some(now_ms()),
        api: 1,
        store_schema: 4,
        signed: true,
        signed_by: vec!["feedfacefeedface".into()],
        subzero_differs: false,
    }
}

fn start_sz(dir: &Path, scenario: Scenario, build: Option<BuildInfo>) -> Arc<FakeSz> {
    let listener = UnixListener::bind(dir.join("sz.sock")).unwrap();
    let (events, _) = broadcast::channel(64);
    let fake = Arc::new(FakeSz {
        build,
        scenario,
        log: Mutex::new(vec![]),
        events,
        mlcd_pid: AtomicU32::new(100),
    });
    let f2 = fake.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(serve_sz(s, f2.clone()));
        }
    });
    fake
}

fn mlcd_daemon(fake: &FakeSz) -> DaemonInfo {
    DaemonInfo {
        name: "mlcd".into(),
        path: PathBuf::from("/tmp/daemons/mlcd.bash"),
        enabled: true,
        header: DaemonHeader {
            description: None,
            mem_bytes: None,
            cpu_cores: None,
            restart: RestartPolicy::Always,
        },
        running: Some(ProcKey {
            pid: fake.mlcd_pid.load(Ordering::SeqCst),
            start_us: 5101,
        }),
        restarts: 0,
        last_exit: None,
        stale: false,
        binary: None,
    }
}

async fn serve_sz(stream: UnixStream, fake: Arc<FakeSz>) {
    let (mut rd, mut wr) = stream.into_split();
    let (tx, mut rx) = mpsc::unbounded_channel::<SzServerFrame>();
    tokio::spawn(async move {
        while let Some(f) = rx.recv().await {
            if write_frame(&mut wr, &f).await.is_err() {
                break;
            }
        }
    });
    let mut subscribed = false;
    while let Ok(Some(frame)) = read_frame::<_, SzClientFrame>(&mut rd).await {
        let id = frame.id;
        let respond = |result: Result<SzResponse, RpcError>| {
            let _ = tx.send(SzServerFrame::Response { id, result });
        };
        if !matches!(frame.request, SzRequest::Hello { .. }) {
            fake.log.lock().unwrap().push(frame.request.clone());
        }
        match frame.request {
            SzRequest::Hello { .. } => respond(Ok(SzResponse::Hello {
                protocol_version: SUBZERO_PROTOCOL_VERSION,
                version: "0.1.0-fakesz".into(),
                build: fake.build.clone(),
            })),
            SzRequest::Subscribe => {
                if !subscribed {
                    subscribed = true;
                    let mut ev = fake.events.subscribe();
                    let tx2 = tx.clone();
                    tokio::spawn(async move {
                        while let Ok(event) = ev.recv().await {
                            if tx2.send(SzServerFrame::Event { event }).is_err() {
                                break;
                            }
                        }
                    });
                }
                respond(Ok(SzResponse::Ok));
            }
            SzRequest::ListDaemons => respond(Ok(SzResponse::Daemons(vec![mlcd_daemon(&fake)]))),
            SzRequest::RestartDaemon { name } if name == "mlcd" => {
                fake.mlcd_pid.fetch_add(1, Ordering::SeqCst);
                respond(Ok(SzResponse::Daemon(mlcd_daemon(&fake))));
            }
            SzRequest::ActivateRelease { id: release, .. } => match fake.scenario.clone() {
                Scenario::Refuse(why) => respond(Err(RpcError::new(ErrorCode::Conflict, why))),
                scenario => {
                    respond(Ok(SzResponse::Release(release_info(
                        &release,
                        ReleaseStatus::Active,
                        true,
                    ))));
                    let events = fake.events.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        let _ = events.send(SzEvent::ReleaseChanged(release_info(
                            &release,
                            ReleaseStatus::Active,
                            true,
                        )));
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        match scenario {
                            Scenario::RollsBack(reason) => {
                                let _ = events.send(SzEvent::ReleaseChanged(release_info(
                                    &release,
                                    ReleaseStatus::Bad,
                                    false,
                                )));
                                let _ = events.send(SzEvent::ReleaseRolledBack {
                                    from: release,
                                    to: "0.1.0+0f0f0f0f0f0f".into(),
                                    reason,
                                });
                            }
                            _ => {
                                let _ = events.send(SzEvent::ReleaseChanged(release_info(
                                    &release,
                                    ReleaseStatus::Good,
                                    true,
                                )));
                            }
                        }
                    });
                }
            },
            SzRequest::RollbackRelease => respond(Ok(SzResponse::Release(release_info(
                "0.1.0+0f0f0f0f0f0f",
                ReleaseStatus::Good,
                true,
            )))),
            other => respond(Err(RpcError::bad_request(format!(
                "fake sub-zero does not handle {other:?}"
            )))),
        }
    }
}

impl FakeSz {
    fn requests(&self) -> Vec<SzRequest> {
        self.log.lock().unwrap().clone()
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
}

fn status_of(home: &Path) -> UpdateState {
    mlc_release::state::UpdateState::load(home).unwrap()
}
type UpdateState = mlc_release::state::UpdateState;

// ───────────────────────────────────── --version, --build-info, version ─────────────────────────────────────

#[tokio::test]
async fn version_and_build_info_answer_without_anything_running() {
    let dir = tempfile::tempdir().unwrap();
    let o = mlc_env(dir.path(), &[], &["--version"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.starts_with("mlc 0.1.0 (")
            || o.stdout
                .starts_with(&format!("mlc {} (", env!("CARGO_PKG_VERSION"))),
        "{}",
        o.stdout
    );

    let mut c = mlc_cmd(dir.path());
    c.arg("--build-info");
    let o = run(c).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let v = o.json();
    assert_eq!(
        (v["product"].as_str(), v["component"].as_str()),
        (Some("malachite"), Some("mlc"))
    );
    assert_eq!(v["api"], mlc_protocol::build::API_LEVEL);
    assert!(
        v["wants"]
            .as_array()
            .is_some_and(|w| w.iter().any(|c| c == "manage.v1"))
    );

    // The same identity can be read from the file without running it.
    let embedded = mlc_protocol::build::read_embedded(Path::new(env!("CARGO_BIN_EXE_mlc")))
        .expect("mlc embeds its identity");
    assert_eq!(
        (embedded.component.as_str(), embedded.version.as_str()),
        ("mlc", env!("CARGO_PKG_VERSION"))
    );

    // Words after the options are text, not flags.
    let o = mlc_env(dir.path(), &[], &["send", "room", "--version"]).await;
    assert_ne!(o.code, 0);
    assert!(!o.stdout.starts_with("mlc "), "{}", o.stdout);
}

/// `--version` and `--build-info` are answered before anything is parsed, also after a global option that takes
/// a value: its value is not the first word.
#[tokio::test]
async fn build_info_is_answered_after_a_global_option_with_a_value() {
    let dir = tempfile::tempdir().unwrap();
    for leading in [["--socket", "/tmp/not-used.sock"], ["--for", "5m"]] {
        let mut c = mlc_cmd(dir.path());
        c.args(leading).arg("--build-info");
        let o = run(c).await;
        assert_eq!(o.code, 0, "`mlc {leading:?} --build-info`: {}", o.stderr);
        assert_eq!(o.json()["component"], "mlc");
    }
}

#[tokio::test]
async fn the_version_line_is_the_same_after_a_global_option_with_a_value() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = mlc_cmd(dir.path());
    c.arg("--version");
    let first = run(c).await;
    let first = first.stdout.trim().to_string();
    assert!(first.starts_with("mlc ") && first.contains('('), "control: {first}");
    let mut c = mlc_cmd(dir.path());
    c.args(["--for", "5m", "--version"]);
    let o = run(c).await;
    assert_eq!(
        o.stdout.trim(),
        first,
        "every Malachite binary prints `<component> <version> (<commit>)`; clap's own line has no commit"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn version_shows_this_build_mlcd_and_subzero_when_they_fit() {
    let dir = tempfile::tempdir().unwrap();
    start_mlcd(dir.path(), FakeMlcd::new(Some(daemon_build(|_| {}))));
    start_sz(
        dir.path(),
        Scenario::Good,
        Some(mlc_protocol::build::current("subzero")),
    );
    let o = mlc(dir.path(), &["version"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    for want in ["mlc ", "mlcd ", "sub-zero ", "compatible", "schema 4"] {
        assert!(o.stdout.contains(want), "missing {want:?} in {}", o.stdout);
    }
    assert!(!o.stdout.contains("warning"), "{}", o.stdout);

    let o = mlc(dir.path(), &["--json", "version"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let v = o.json();
    assert_eq!(v["mlc"]["component"], "mlc");
    assert_eq!(v["mlcd"]["running"], true);
    assert_eq!(v["mlcd"]["build"]["component"], "mlcd");
    assert_eq!(v["mlcd"]["build"]["store_schema"], 4);
    assert_eq!(v["mlcd"]["compat"]["state"], "ok");
    assert_eq!(v["mlcd"]["version"], "0.1.0-fake");
    assert!(v["mlcd"]["summary"].is_null());
    assert_eq!(v["subzero"]["running"], true);
    assert_eq!(v["subzero"]["build"]["component"], "subzero");
    assert_eq!(v["subzero"]["version"], "0.1.0-fakesz");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn version_says_when_mlcd_lacks_features_or_is_too_old() {
    // Degraded: it works, but lacks capabilities this mlc uses.
    let dir = tempfile::tempdir().unwrap();
    start_mlcd(
        dir.path(),
        FakeMlcd::new(Some(daemon_build(|b| b.caps.clear()))),
    );
    let o = mlc(dir.path(), &["version"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("degraded"), "{}", o.stdout);
    assert!(
        o.stdout.contains("lacks features") && o.stdout.contains("manage.v1"),
        "{}",
        o.stdout
    );
    let v = mlc(dir.path(), &["--json", "version"]).await.json();
    assert_eq!(v["mlcd"]["compat"]["state"], "degraded");
    assert!(
        v["mlcd"]["compat"]["missing"]
            .as_array()
            .is_some_and(|m| !m.is_empty())
    );

    // Too old: its api is below what this mlc accepts.
    let dir = tempfile::tempdir().unwrap();
    start_mlcd(dir.path(), FakeMlcd::new(Some(daemon_build(|b| b.api = 0))));
    let o = mlc(dir.path(), &["version"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("too old"), "{}", o.stdout);
    let v = mlc(dir.path(), &["--json", "version"]).await.json();
    assert_eq!(v["mlcd"]["compat"]["state"], "peer_too_old");

    // A daemon from before the handshake sends no build at all.
    let dir = tempfile::tempdir().unwrap();
    start_mlcd(dir.path(), FakeMlcd::new(None));
    let o = mlc(dir.path(), &["version"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.contains("0.1.0-fake") && o.stdout.contains("no build information"),
        "{}",
        o.stdout
    );
    assert!(
        o.stdout.contains("predates version reporting"),
        "{}",
        o.stdout
    );
    let v = mlc(dir.path(), &["--json", "version"]).await.json();
    assert_eq!(v["mlcd"]["compat"]["state"], "peer_unknown");
    assert!(v["mlcd"]["build"].is_null());
}

#[tokio::test]
async fn version_shows_just_this_build_when_nothing_answers() {
    let dir = tempfile::tempdir().unwrap();
    let o = mlc(dir.path(), &["version"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("not running"), "{}", o.stdout);
    let v = mlc(dir.path(), &["--json", "version"]).await.json();
    assert_eq!(v["mlc"]["component"], "mlc");
    assert_eq!(
        (
            v["mlcd"]["running"].as_bool(),
            v["subzero"]["running"].as_bool()
        ),
        (Some(false), Some(false))
    );
    assert!(v["mlcd"]["build"].is_null() && v["subzero"]["build"].is_null());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commands_warn_once_on_stderr_about_an_mlcd_that_does_not_fit() {
    for (name, build, warns) in [
        ("fits", Some(daemon_build(|_| {})), None),
        (
            "degraded",
            Some(daemon_build(|b| b.caps.clear())),
            Some("lacks features"),
        ),
        (
            "too old",
            Some(daemon_build(|b| b.api = 0)),
            Some("too old"),
        ),
        ("no build", None, Some("predates version reporting")),
    ] {
        let dir = tempfile::tempdir().unwrap();
        start_mlcd(dir.path(), FakeMlcd::new(build));
        start_sz(dir.path(), Scenario::Good, None);
        let o = mlc(dir.path(), &["cat", "ls"]).await;
        assert_eq!(o.code, 0, "{name}: {}", o.stderr);
        match warns {
            None => assert!(!o.stderr.contains("warning"), "{name}: {}", o.stderr),
            Some(w) => {
                let lines: Vec<&str> = o
                    .stderr
                    .lines()
                    .filter(|l| l.contains("warning:"))
                    .collect();
                assert_eq!(lines.len(), 1, "{name}: one line expected: {}", o.stderr);
                assert!(
                    lines[0].contains(w) && lines[0].contains("mlcd"),
                    "{name}: {}",
                    lines[0]
                );
            }
        }
    }
}

// ───────────────────────────────────── status ─────────────────────────────────────

#[tokio::test]
async fn status_in_dev_mode_works_with_nothing_running() {
    let site = Site::new();
    let o = mlc(site.home(), &["update", "status"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("dev"), "{}", o.stdout);
    assert!(o.stdout.contains("trusted keys: 1"), "{}", o.stdout);
    assert!(o.stdout.contains("staged:       nothing"), "{}", o.stdout);
    assert!(o.stdout.contains("never"), "{}", o.stdout);
    assert!(o.stdout.contains("mlcd is not running"), "{}", o.stdout);
    assert!(
        o.stdout.contains("unknown: mlcd is not running"),
        "{}",
        o.stdout
    );

    let v = mlc(site.home(), &["--json", "update", "status"])
        .await
        .json();
    assert_eq!(v["mode"], "dev");
    assert_eq!(v["installed_mode"], false);
    assert_eq!(v["trusted_keys"], 1);
    assert_eq!(v["feed_configured"], false);
    assert_eq!(v["mlcd_running"], false);
    assert_eq!(v["source"], "files");
    assert_eq!(v["keys_serial"], STORED_SERIAL);
    assert!(v["installed"].is_null() && v["staged"].is_null());

    // A feed given through the environment counts as configured, even with mlcd down.
    let o = site.mlc(&["--json", "update", "status"]).await;
    assert_eq!(o.json()["feed_configured"], true);
}

#[tokio::test]
async fn status_in_installed_mode_names_the_release_staged_one_and_last_check() {
    let site = Site::new();
    // Install a signed release 9.0.0 and make it current; then publish 9.1.0 and stage it.
    let o = site.mlc(&["update", "download"]).await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let releases = Releases::new(site.home());
    releases
        .switch_current(&ReleaseId::parse(&site.id()).unwrap())
        .unwrap();
    let feed2 = fresh_publish(site.home(), &site.key, "9.1.0", "def5678abc90");
    assert_eq!(feed2.root, site.feed.root);
    let o = site.mlc(&["update", "download"]).await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);

    let o = mlc(site.home(), &["update", "status"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.contains("installed 9.0.0+abc1234def56"),
        "{}",
        o.stdout
    );
    assert!(o.stdout.contains("signed by "), "{}", o.stdout);
    assert!(
        o.stdout.contains("staged:       9.1.0+def5678abc90"),
        "{}",
        o.stdout
    );
    assert!(
        !o.stdout.contains("never"),
        "a check was made: {}",
        o.stdout
    );

    let v = mlc(site.home(), &["--json", "update", "status"])
        .await
        .json();
    assert_eq!(v["mode"], "installed");
    assert_eq!(v["installed"]["id"], "9.0.0+abc1234def56");
    let keyid = sign::trusted_entry(&site.key.public, "", 0, None).keyid;
    assert_eq!(v["installed"]["signed_by"][0], keyid.as_str());
    assert_eq!(v["staged"]["id"], "9.1.0+def5678abc90");
    assert_eq!(v["staged"]["signed"], true);
    assert!(v["last_check_ms"].as_u64().is_some());
    assert_eq!(v["highest_seen"]["stable"], "9.1.0");
    assert_eq!(v["releases"].as_array().map(Vec::len), Some(2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_adds_what_a_new_enough_mlcd_knows_and_says_so_for_an_old_one() {
    let site = Site::new();
    let mut fake = FakeMlcd::new(Some(daemon_build(|_| {}))).setting(
        "updates.url",
        Value::String("https://example.invalid/feed".into()),
    );
    fake.update_status = Some(UpdateStatus {
        feed_configured: true,
        phase: UpdatePhase::Downloading {
            done: 1 << 20,
            total: 4 << 20,
        },
        available: Some(ReleaseSummary {
            id: "9.5.0+aaaaaaaaaaaa".into(),
            version: "9.5.0".into(),
            signed: true,
            signed_by: vec!["1111222233334444".into()],
            download_bytes: 2 << 20,
            ..Default::default()
        }),
        last_outcome: Some(UpdateOutcome::RolledBack {
            from: "9.4.0+x".into(),
            to: "9.3.0+y".into(),
            reason: "mlcd crashed".into(),
            at_ms: now_ms(),
        }),
        settings: Some(UpdateSettings {
            url: Some("https://example.invalid/feed".into()),
            ..UpdateSettings::default()
        }),
        ..UpdateStatus::default()
    });
    start_mlcd(site.home(), fake);
    let o = mlc(site.home(), &["update", "status"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.contains("https://example.invalid/feed"),
        "{}",
        o.stdout
    );
    assert!(
        o.stdout.contains("downloading 1.0 MiB of 4.0 MiB"),
        "{}",
        o.stdout
    );
    assert!(
        o.stdout.contains("available:    9.5.0+aaaaaaaaaaaa"),
        "{}",
        o.stdout
    );
    assert!(
        o.stdout.contains("rolled back 9.4.0+x to 9.3.0+y") && o.stdout.contains("mlcd crashed"),
        "{}",
        o.stdout
    );
    let v = mlc(site.home(), &["--json", "update", "status"])
        .await
        .json();
    assert_eq!(v["source"], "files+mlcd");
    assert_eq!(v["phase"]["state"], "downloading");
    assert_eq!(v["feed_configured"], true);

    // An mlcd without the updates capability is not asked for update status.
    let site = Site::new();
    start_mlcd(
        site.home(),
        FakeMlcd::new(Some(daemon_build(|b| b.caps.retain(|c| c != "updates.v1")))),
    );
    let o = mlc(site.home(), &["update", "status"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.contains("too old to report update progress"),
        "{}",
        o.stdout
    );
    // This mlc does not use `updates.v1` itself, so the daemon still fits it.
    assert!(!o.stdout.contains("warning:"), "{}", o.stdout);
    assert_eq!(
        mlc(site.home(), &["--json", "update", "status"])
            .await
            .json()["source"],
        "files"
    );
}

#[tokio::test]
async fn status_reports_a_damaged_state_file_instead_of_hiding_it() {
    let site = Site::new();
    std::fs::write(site.home().join("updates").join("state.json"), "{ not json").unwrap();
    let o = mlc(site.home(), &["update", "status"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.contains("problem:") && o.stdout.contains("state.json"),
        "{}",
        o.stdout
    );
    let v = mlc(site.home(), &["--json", "update", "status"])
        .await
        .json();
    assert!(v["problems"].as_array().is_some_and(|p| !p.is_empty()));
    // And the file was left exactly as it was.
    assert_eq!(
        std::fs::read_to_string(site.home().join("updates").join("state.json")).unwrap(),
        "{ not json"
    );
}

// ───────────────────────────────────── check / download ─────────────────────────────────────

#[tokio::test]
async fn check_reports_an_available_release_without_needing_mlcd_or_subzero() {
    let site = Site::new();
    let o = site.mlc(&["update", "check"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.contains("update available:") && o.stdout.contains("9.0.0+abc1234def56"),
        "{}",
        o.stdout
    );
    assert!(o.stdout.contains("signed by "), "{}", o.stdout);
    assert!(o.stdout.contains("download "), "{}", o.stdout);
    assert!(
        o.stdout
            .contains("restarts: mlcd, mlc, malachite, malachite-ui, subzero"),
        "{}",
        o.stdout
    );
    assert!(o.stdout.contains("- faster restarts"), "{}", o.stdout);
    assert!(
        !o.stdout.contains('\x1b'),
        "terminal escapes in notes must not reach the terminal: {:?}",
        o.stdout
    );

    let v = site.mlc(&["--json", "update", "check"]).await.json();
    assert_eq!(v["outcome"], "available");
    assert_eq!(v["release"]["id"], "9.0.0+abc1234def56");
    assert_eq!(v["release"]["signed"], true);
    assert_eq!(v["release"]["signed_by"].as_array().map(Vec::len), Some(1));
    assert_eq!(v["release"]["store_schema"], 4);
    assert!(
        v["release"]["download_bytes"]
            .as_u64()
            .is_some_and(|b| b > 0)
    );
    assert_eq!(v["release"]["changes"].as_array().map(Vec::len), Some(5));
    assert_eq!(v["channel"], "stable");
    // The check is remembered.
    assert!(status_of(site.home()).last_check_ms.is_some());
    assert_eq!(
        status_of(site.home())
            .highest_seen("stable")
            .map(|v| v.to_string()),
        Some("9.0.0".into())
    );
}

#[tokio::test]
async fn check_says_up_to_date_when_the_feed_has_nothing_newer() {
    let site = Site::with(env!("CARGO_PKG_VERSION"), "abc1234def56");
    let o = site.mlc(&["update", "check"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("up to date"), "{}", o.stdout);
    let v = site.mlc(&["--json", "update", "check"]).await.json();
    assert_eq!(v["outcome"], "up_to_date");
    assert_eq!(v["feed_version"], env!("CARGO_PKG_VERSION"));
    // Nothing to download either, and nothing is installed.
    let o = site.mlc(&["update", "download"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("nothing to download"), "{}", o.stdout);
    assert!(
        !site
            .home()
            .join("releases")
            .join(format!("{}+abc1234def56", env!("CARGO_PKG_VERSION")))
            .exists()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn check_takes_the_feed_and_channel_from_mlcd_settings_when_the_environment_has_none() {
    let site = Site::new();
    // No environment: only mlcd's settings can name the feed. A directory is not a URL, so this fails, but
    // the message must show that the setting was read (it names the https requirement of the URL feed).
    start_mlcd(
        site.home(),
        FakeMlcd::new(Some(daemon_build(|_| {}))).setting(
            "updates.url",
            Value::String("http://example.invalid/feed".into()),
        ),
    );
    let o = mlc(site.home(), &["update", "check"]).await;
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stderr.contains("https") || o.stderr.contains("http"),
        "{}",
        o.stderr
    );
    assert!(
        !o.stderr.contains("no update feed is configured"),
        "{}",
        o.stderr
    );

    // With nothing set anywhere: a clear answer, exit 1.
    let site = Site::new();
    start_mlcd(site.home(), FakeMlcd::new(Some(daemon_build(|_| {}))));
    let o = mlc(site.home(), &["update", "check"]).await;
    assert_eq!(o.code, 1, "{}", o.stderr);
    assert!(
        o.stderr.contains("no update feed is configured") && o.stderr.contains("updates.url"),
        "{}",
        o.stderr
    );
}

#[tokio::test]
async fn check_without_a_feed_or_a_trusted_key_explains_what_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let o = mlc(dir.path(), &["update", "check"]).await;
    assert_eq!(o.code, 1);
    assert!(
        o.stderr.contains("no update feed is configured"),
        "{}",
        o.stderr
    );

    // A feed but no trusted key (the embedded set is empty): refused before any request.
    let dir = tempfile::tempdir().unwrap();
    let key = sign::generate_keypair().unwrap();
    let feed = fresh_publish(dir.path(), &key, "9.0.0", "abc1234def56");
    let o = mlc_env(
        dir.path(),
        &[("MLC_UPDATE_FEED_DIR", &feed.root)],
        &["update", "check"],
    )
    .await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("no trusted release key"), "{}", o.stderr);
}

#[tokio::test]
async fn check_refuses_what_does_not_verify() {
    // A tampered manifest: the signature no longer matches the bytes.
    let site = Site::new();
    let path = site.feed.dir.join("release.json");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, text.replace("a fix", "a backdoor")).unwrap();
    let o = site.mlc(&["update", "check"]).await;
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(o.stderr.contains("signature"), "{}", o.stderr);
    assert!(!o.stdout.contains("update available"), "{}", o.stdout);
    // The refusal is remembered for status.
    assert!(
        status_of(site.home())
            .last_error
            .is_some_and(|e| e.contains("signature"))
    );
    assert!(
        status_of(site.home()).highest_seen("stable").is_none(),
        "nothing unverified moves the rollback floor"
    );

    // Signed by a key nobody trusts.
    let site = Site::new();
    let stranger = sign::generate_keypair().unwrap();
    let _ = fresh_publish(site.home(), &stranger, "9.0.0", "abc1234def56");
    let o = site.mlc(&["update", "check"]).await;
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(o.stderr.contains("signature"), "{}", o.stderr);

    // Expired.
    let site = Site::new();
    let now = now_ms();
    let _ = publish(
        site.home(),
        &site.key,
        "9.0.0",
        "abc1234def56",
        now - 3 * DAY,
        now - DAY,
    );
    let o = site.mlc(&["update", "check"]).await;
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(o.stderr.contains("expired"), "{}", o.stderr);
}

#[tokio::test]
async fn download_stages_a_verified_release_and_records_it() {
    let site = Site::new();
    let o = site.mlc(&["update", "download"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.contains("staged")
            && o.stdout.contains("9.0.0+abc1234def56")
            && o.stdout.contains("mlc update apply"),
        "{}",
        o.stdout
    );
    assert!(
        o.stderr.contains("bin/mlcd") || o.stderr.contains("mlcd"),
        "progress goes to stderr: {}",
        o.stderr
    );

    let dir = site.home().join("releases").join(site.id());
    for f in [
        "release.json",
        "release.json.sig",
        "meta.json",
        "bin/mlcd",
        "bin/subzero",
    ] {
        assert!(dir.join(f).is_file(), "{f} is missing");
    }
    // Staged, not activated: `current` is untouched.
    assert!(!site.home().join("releases").join("current").exists());
    let info = Releases::new(site.home())
        .get(&ReleaseId::parse(&site.id()).unwrap())
        .unwrap();
    assert_eq!(info.status, ReleaseStatus::Staged);
    assert!(info.signed && !info.active);
    assert_eq!(
        status_of(site.home()).staged.as_deref(),
        Some(site.id().as_str())
    );

    // Doing it again is safe and gives the same release.
    let v = site.mlc(&["--json", "update", "download"]).await.json();
    assert_eq!(v["outcome"], "staged");
    assert_eq!(v["release"]["id"], "9.0.0+abc1234def56");
    assert_eq!(v["release"]["signed"], true);
}

#[tokio::test]
async fn download_refuses_an_artifact_that_does_not_match_the_signed_manifest() {
    let site = Site::new();
    let mlcd = site.feed.dir.join("files/9.0.0/bin/mlcd");
    let mut bytes = std::fs::read(&mlcd).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    std::fs::write(&mlcd, bytes).unwrap();
    let o = site.mlc(&["update", "download"]).await;
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(o.stderr.contains("mlcd"), "{}", o.stderr);
    // Nothing was installed or recorded.
    assert!(!site.home().join("releases").join(site.id()).exists());
    assert!(status_of(site.home()).staged.is_none());
    let leftovers: Vec<_> = std::fs::read_dir(site.home().join("releases"))
        .map(|d| d.flatten().map(|e| e.file_name()).collect())
        .unwrap_or_default();
    assert!(
        leftovers
            .iter()
            .all(|n: &std::ffi::OsString| !n.to_string_lossy().starts_with(".staging-")),
        "{leftovers:?}"
    );
}

// ───────────────────────────────────── apply / rollback ─────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_activates_the_staged_release_and_waits_for_the_probation() {
    let site = Site::new();
    assert_eq!(site.mlc(&["update", "download"]).await.code, 0);
    let sz = start_sz(site.home(), Scenario::Good, None);
    let o = mlc(site.home(), &["update", "apply"]).await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stdout.contains("applied") && o.stdout.contains("9.0.0+abc1234def56"),
        "{}",
        o.stdout
    );
    assert!(
        o.stderr.contains("activating 9.0.0+abc1234def56"),
        "{}",
        o.stderr
    );
    // The default drain is ten minutes.
    assert_eq!(
        sz.activations(),
        vec![("9.0.0+abc1234def56".to_string(), 10 * 60_000)]
    );

    let o = mlc(
        site.home(),
        &["update", "apply", "--drain-minutes", "2", "--json"],
    )
    .await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let v = o.json();
    assert_eq!(v["result"], "applied");
    assert_eq!(v["release"]["id"], "9.0.0+abc1234def56");
    assert_eq!(v["release"]["status"], "good");
    assert_eq!(sz.activations().last().map(|a| a.1), Some(2 * 60_000));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_uses_the_drain_setting_of_mlcd_and_the_newest_local_import() {
    // A local import is staged too; with nothing named in state.json the newest waiting release is chosen.
    let dir = tempfile::tempdir().unwrap();
    let bins = dir.path().join("target-release");
    write_bins(&bins, "0.1.0", "1111111aaaaa", "dev", "local");
    assert_eq!(
        mlc(
            dir.path(),
            &["update", "install-local", bins.to_str().unwrap()]
        )
        .await
        .code,
        0
    );
    start_mlcd(
        dir.path(),
        FakeMlcd::new(Some(daemon_build(|_| {})))
            .setting("updates.drain_minutes", serde_json::json!(3)),
    );
    let sz = start_sz(dir.path(), Scenario::Good, None);
    let o = mlc(dir.path(), &["update", "apply"]).await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let acts = sz.activations();
    assert_eq!(acts.len(), 1);
    assert!(acts[0].0.starts_with("0.1.0+"), "{acts:?}");
    assert_eq!(acts[0].1, 3 * 60_000);
    assert!(o.stderr.contains("local build, not signed"), "{}", o.stderr);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_fails_when_the_release_is_rolled_back() {
    let site = Site::new();
    assert_eq!(site.mlc(&["update", "download"]).await.code, 0);
    start_sz(
        site.home(),
        Scenario::RollsBack("mlcd did not answer the health check".into()),
        None,
    );
    let o = mlc(site.home(), &["update", "apply"]).await;
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stderr.contains("did not stay") && o.stderr.contains("rolled back to 0.1.0+0f0f0f0f0f0f"),
        "{}",
        o.stderr
    );
    assert!(
        o.stderr.contains("did not answer the health check"),
        "the reason must be shown: {}",
        o.stderr
    );
    assert!(!o.stdout.contains("applied"), "{}", o.stdout);

    let o = mlc(site.home(), &["update", "apply", "--json"]).await;
    assert_eq!(o.code, 1);
    let v = o.json();
    assert_eq!(v["result"], "rolled_back");
    assert_eq!(v["reason"], "mlcd did not answer the health check");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_shows_why_subzero_refused() {
    let site = Site::new();
    assert_eq!(site.mlc(&["update", "download"]).await.code, 0);
    start_sz(
        site.home(),
        Scenario::Refuse("another activation is running".into()),
        None,
    );
    let o = mlc(site.home(), &["update", "apply"]).await;
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stderr.contains("another activation is running"),
        "{}",
        o.stderr
    );
}

#[tokio::test]
async fn apply_needs_something_staged_and_subzero() {
    let dir = tempfile::tempdir().unwrap();
    let o = mlc(dir.path(), &["update", "apply"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("no release is staged"), "{}", o.stderr);

    // Something staged, but sub-zero is not there: Malachite's usual refusal.
    let site = Site::new();
    assert_eq!(site.mlc(&["update", "download"]).await.code, 0);
    let o = mlc(site.home(), &["update", "apply"]).await;
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(o.stderr.contains("sub-zero"), "{}", o.stderr);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apply_when_idle_waits_for_the_agents_before_asking_subzero() {
    let site = Site::new();
    assert_eq!(site.mlc(&["update", "download"]).await.code, 0);
    let mut fake = FakeMlcd::new(Some(daemon_build(|_| {})));
    fake.busy_polls = 3;
    let mlcd = start_mlcd(site.home(), fake);
    let sz = start_sz(site.home(), Scenario::Good, None);
    let mut c = mlc_cmd(site.home());
    c.env("MLC_UPDATE_POLL_MS", "40")
        .arg("--no-autostart")
        .args(["update", "apply", "--when-idle"]);
    let o = run(c).await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stderr.contains("waiting for 1 busy agent(s): coder"),
        "{}",
        o.stderr
    );
    assert!(
        mlcd.polls.load(Ordering::SeqCst) >= 4,
        "polled until idle: {}",
        mlcd.polls.load(Ordering::SeqCst)
    );
    assert_eq!(sz.activations().len(), 1);

    // Without --when-idle the agents are not even asked about.
    let before = mlcd.polls.load(Ordering::SeqCst);
    assert_eq!(mlc(site.home(), &["update", "apply"]).await.code, 0);
    assert_eq!(mlcd.polls.load(Ordering::SeqCst), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rollback_asks_subzero_to_go_back() {
    let dir = tempfile::tempdir().unwrap();
    let sz = start_sz(dir.path(), Scenario::Good, None);
    let o = mlc(dir.path(), &["update", "rollback"]).await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stdout.contains("rolled back to 0.1.0+0f0f0f0f0f0f")
            && o.stdout.contains("signed by feedfacefeedface"),
        "{}",
        o.stdout
    );
    assert!(
        sz.requests()
            .iter()
            .any(|r| matches!(r, SzRequest::RollbackRelease))
    );
    let v = mlc(dir.path(), &["--json", "update", "rollback"])
        .await
        .json();
    assert_eq!(v["result"], "rolled_back");
    assert_eq!(v["release"]["id"], "0.1.0+0f0f0f0f0f0f");
}

// ───────────────────────────────────── install-local ─────────────────────────────────────

#[tokio::test]
async fn install_local_imports_a_build_directory_as_an_unsigned_release() {
    let dir = tempfile::tempdir().unwrap();
    let bins = dir.path().join("target-release");
    write_bins(&bins, "0.1.0", "1111111aaaaa", "dev", "local");
    let o = mlc(
        dir.path(),
        &["update", "install-local", bins.to_str().unwrap()],
    )
    .await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stdout.contains("imported")
            && o.stdout.contains("local build, not signed")
            && o.stdout.contains("mlc update apply"),
        "{}",
        o.stdout
    );
    let list = Releases::new(dir.path()).list().unwrap();
    assert_eq!(list.len(), 1);
    assert!(!list[0].signed && list[0].signed_by.is_empty());
    assert_eq!(list[0].status, ReleaseStatus::Staged);
    assert!(
        !dir.path().join("releases").join("current").exists(),
        "importing never activates"
    );

    // It shows up as the staged release, and as unsigned.
    let v = mlc(dir.path(), &["--json", "update", "status"])
        .await
        .json();
    assert_eq!(v["staged"]["signed"], false);
    assert_eq!(v["staged"]["id"], list[0].id.as_str());

    // Any single rebuilt binary makes another release (the id covers all five).
    write_bins(&bins, "0.1.0", "1111111aaaaa", "dev", "rebuilt");
    let v = mlc(
        dir.path(),
        &["--json", "update", "install-local", bins.to_str().unwrap()],
    )
    .await
    .json();
    assert_ne!(v["id"], list[0].id.as_str());
    assert_eq!(Releases::new(dir.path()).list().unwrap().len(), 2);
}

#[tokio::test]
async fn install_local_refuses_anything_that_is_not_a_local_directory() {
    let dir = tempfile::tempdir().unwrap();
    for url in [
        "https://example.invalid/mlc.tar",
        "file:///tmp/build",
        "http://127.0.0.1/x",
    ] {
        let o = mlc(dir.path(), &["update", "install-local", url]).await;
        assert_eq!(o.code, 1, "{url}");
        assert!(o.stderr.contains("never a URL"), "{url}: {}", o.stderr);
    }
    let o = mlc(
        dir.path(),
        &[
            "update",
            "install-local",
            dir.path().join("missing").to_str().unwrap(),
        ],
    )
    .await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("no such directory"), "{}", o.stderr);

    let file = dir.path().join("a-file");
    std::fs::write(&file, "x").unwrap();
    let o = mlc(
        dir.path(),
        &["update", "install-local", file.to_str().unwrap()],
    )
    .await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("not a directory"), "{}", o.stderr);

    // A directory without the five binaries, and one where a binary is a symlink.
    let empty = dir.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    let o = mlc(
        dir.path(),
        &["update", "install-local", empty.to_str().unwrap()],
    )
    .await;
    assert_eq!(o.code, 1, "{}", o.stdout);
    let bins = dir.path().join("linked");
    write_bins(&bins, "0.1.0", "1111111aaaaa", "dev", "x");
    std::fs::remove_file(bins.join("mlcd")).unwrap();
    std::os::unix::fs::symlink(empty.join("elsewhere"), bins.join("mlcd")).unwrap();
    let o = mlc(
        dir.path(),
        &["update", "install-local", bins.to_str().unwrap()],
    )
    .await;
    assert_eq!(o.code, 1, "{}", o.stdout);
    assert!(
        Releases::new(dir.path()).list().unwrap().is_empty(),
        "nothing was imported"
    );
}

// ───────────────────────────────────── verify ─────────────────────────────────────

/// A tools directory holding the given executable shell scripts; use as PATH.
fn tools(home: &Path, scripts: &[(&str, &str)]) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let dir = home.join("fake-tools");
    std::fs::create_dir_all(&dir).unwrap();
    for (name, body) in scripts {
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    dir
}

#[tokio::test]
async fn verify_accepts_a_good_feed_directory_and_an_installed_release() {
    let site = Site::new();
    let o = mlc(
        site.home(),
        &["update", "verify", site.feed.dir.to_str().unwrap()],
    )
    .await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stdout.contains("OK:") && o.stdout.contains("release 9.0.0+abc1234def56"),
        "{}",
        o.stdout
    );
    assert!(o.stdout.contains("signed by "), "{}", o.stdout);
    assert!(o.stdout.contains("5 artifacts"), "{}", o.stdout);
    assert!(
        o.stdout.contains("expires in 2")
            || o.stdout.contains("expires in 29")
            || o.stdout.contains("expires in 30"),
        "{}",
        o.stdout
    );

    let v = mlc(
        site.home(),
        &[
            "--json",
            "update",
            "verify",
            site.feed.dir.to_str().unwrap(),
        ],
    )
    .await
    .json();
    assert_eq!(v["ok"], true);
    assert_eq!(v["artifacts"], 5);
    assert_eq!(v["keys_serial"], STORED_SERIAL);
    assert_eq!(v["signed_by"].as_array().map(Vec::len), Some(1));
    assert_eq!(v["problems"].as_array().map(Vec::len), Some(0));

    // An installed release keeps its files next to release.json.
    assert_eq!(site.mlc(&["update", "download"]).await.code, 0);
    let installed = site.home().join("releases").join(site.id());
    let o = mlc(
        site.home(),
        &["update", "verify", installed.to_str().unwrap()],
    )
    .await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(o.stdout.contains("OK:"), "{}", o.stdout);
}

#[tokio::test]
async fn verify_refuses_tampered_expired_and_wrongly_signed_releases() {
    // A tampered artifact.
    let site = Site::new();
    let subzero = site.feed.dir.join("files/9.0.0/bin/subzero");
    let mut bytes = std::fs::read(&subzero).unwrap();
    bytes.push(b'!');
    std::fs::write(&subzero, bytes).unwrap();
    let o = mlc(
        site.home(),
        &["update", "verify", site.feed.dir.to_str().unwrap()],
    )
    .await;
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stdout.contains("FAILED:")
            && o.stdout.contains("problem:")
            && o.stdout.contains("subzero"),
        "{}",
        o.stdout
    );
    let v = mlc(
        site.home(),
        &[
            "--json",
            "update",
            "verify",
            site.feed.dir.to_str().unwrap(),
        ],
    )
    .await;
    assert_eq!(v.code, 1);
    assert_eq!(v.json()["ok"], false);
    assert!(
        v.json()["problems"]
            .as_array()
            .is_some_and(|p| p.len() == 1)
    );

    // A tampered manifest.
    let site = Site::new();
    let path = site.feed.dir.join("release.json");
    std::fs::write(
        &path,
        std::fs::read_to_string(&path)
            .unwrap()
            .replace("a fix", "evil"),
    )
    .unwrap();
    let o = mlc(
        site.home(),
        &["update", "verify", site.feed.dir.to_str().unwrap()],
    )
    .await;
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(o.stderr.contains("signature"), "{}", o.stderr);
    let v = mlc(
        site.home(),
        &[
            "--json",
            "update",
            "verify",
            site.feed.dir.to_str().unwrap(),
        ],
    )
    .await;
    assert_eq!(
        (v.code, v.json()["ok"].clone(), v.json()["stage"].clone()),
        (1, false.into(), "manifest".into())
    );

    // Expired.
    let site = Site::new();
    let now = now_ms();
    let past = publish(
        site.home(),
        &site.key,
        "9.0.0",
        "abc1234def56",
        now - 3 * DAY,
        now - DAY,
    );
    let o = mlc(
        site.home(),
        &["update", "verify", past.dir.to_str().unwrap()],
    )
    .await;
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(o.stderr.contains("expired"), "{}", o.stderr);

    // Signed by a key that is not trusted.
    let site = Site::new();
    let stranger = sign::generate_keypair().unwrap();
    let theirs = fresh_publish(
        &site.home().join("other"),
        &stranger,
        "9.0.0",
        "abc1234def56",
    );
    let o = mlc(
        site.home(),
        &["update", "verify", theirs.dir.to_str().unwrap()],
    )
    .await;
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(o.stderr.contains("signature"), "{}", o.stderr);

    // Not a release directory at all.
    let o = mlc(
        site.home(),
        &["update", "verify", site.home().to_str().unwrap()],
    )
    .await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("release.json"), "{}", o.stderr);
}

#[tokio::test]
async fn verify_judges_an_installed_release_as_of_its_installation_not_today() {
    // The manifest was fresh for one day in the past and expired yesterday; the release was installed in between.
    let site = Site::new();
    let now = now_ms();
    let past = publish(
        &site.home().join("expired"),
        &site.key,
        "9.0.0",
        "abc1234def56",
        now - 3 * DAY,
        now - DAY,
    );
    let id = "9.0.0+abc1234def56";
    let installed = site.home().join("releases").join(id);
    std::fs::create_dir_all(installed.join("bin")).unwrap();
    for name in ["mlcd", "mlc", "malachite", "malachite-ui", "subzero"] {
        std::fs::copy(
            past.dir.join("files/9.0.0/bin").join(name),
            installed.join("bin").join(name),
        )
        .unwrap();
    }
    for name in ["release.json", "release.json.sig"] {
        std::fs::copy(past.dir.join(name), installed.join(name)).unwrap();
    }
    let meta = mlc_release::layout::ReleaseMeta {
        id: id.into(),
        status: ReleaseStatus::Staged,
        installed_ms: now - 2 * DAY,
        activated_ms: None,
        source: mlc_release::layout::Source::Signed {
            keyids: vec!["0123456789abcdef".into()],
        },
        manifest_sha256: None,
        signature_sha256: None,
    };
    std::fs::write(
        installed.join("meta.json"),
        serde_json::to_vec(&meta).unwrap(),
    )
    .unwrap();

    let o = mlc(
        site.home(),
        &["update", "verify", installed.to_str().unwrap()],
    )
    .await;
    assert_eq!(o.code, 0, "an installed release must not fail for its age: {}{}", o.stdout, o.stderr);
    assert!(o.stdout.contains("OK:") && o.stdout.contains("as of its installation"), "{}", o.stdout);
    let v = mlc(
        site.home(),
        &["--json", "update", "verify", installed.to_str().unwrap()],
    )
    .await
    .json();
    assert_eq!(v["ok"], true);
    assert_eq!(v["installed_ms"], now - 2 * DAY);

    // The same bytes outside an installed release directory are judged today, and are expired.
    let o = mlc(
        site.home(),
        &["update", "verify", past.dir.to_str().unwrap()],
    )
    .await;
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(o.stderr.contains("expired"), "{}", o.stderr);
}

#[tokio::test]
async fn verify_treats_codesign_as_a_warning_only() {
    let site = Site::new();
    let dir = site.feed.dir.to_str().unwrap().to_owned();

    // codesign complains: authenticity still stands (the signature above is ours), so exit 0 and a warning.
    let bad = tools(
        site.home(),
        &[(
            "codesign",
            "echo 'code object is not signed at all' >&2; exit 1",
        )],
    );
    let o = mlc_env(site.home(), &[("PATH", &bad)], &["update", "verify", &dir]).await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(o.stdout.contains("OK:"), "{}", o.stdout);
    assert!(
        o.stdout.contains("warning:") && o.stdout.contains("not signed at all"),
        "{}",
        o.stdout
    );
    let v = mlc_env(
        site.home(),
        &[("PATH", &bad)],
        &["--json", "update", "verify", &dir],
    )
    .await
    .json();
    assert_eq!(v["ok"], true);
    assert_eq!(v["codesign"]["state"], "warning");
    assert_eq!(
        v["warnings"].as_array().map(Vec::len),
        Some(5),
        "one per binary"
    );

    // codesign is happy.
    let good = tools(site.home(), &[("codesign", "exit 0")]);
    let o = mlc_env(site.home(), &[("PATH", &good)], &["update", "verify", &dir]).await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stdout.contains("codesign: 5 binaries verified") && !o.stdout.contains("warning"),
        "{}",
        o.stdout
    );

    // codesign missing: skipped, no warning.
    let o = mlc(site.home(), &["--json", "update", "verify", &dir]).await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(o.json()["codesign"]["state"], "skipped");
}

#[tokio::test]
async fn verify_gpg_is_a_second_check_that_needs_the_right_key() {
    let site = Site::new();
    let dir = site.feed.dir.to_str().unwrap().to_owned();
    let fpr = "0123456789ABCDEF0123456789ABCDEF01234567";
    let other = "FEDCBA9876543210FEDCBA9876543210FEDCBA98";
    let fp_file = site.home().join("maintainer.fpr");
    std::fs::write(&fp_file, format!("# maintainer key\n{fpr}\n")).unwrap();
    let fp_arg = fp_file.to_str().unwrap().to_owned();
    std::fs::write(
        site.feed.dir.join("release.json.asc"),
        "-----BEGIN PGP SIGNATURE-----\n",
    )
    .unwrap();
    let gpg_ok = |fp: &str| {
        format!(
            "echo '[GNUPG:] GOODSIG 99 Maintainer'; echo '[GNUPG:] VALIDSIG {fp} 2026-01-01 1 0 4 0 1 10 00 {fp}'; exit 0"
        )
    };

    // Signed by the maintainer's key.
    let t = tools(site.home(), &[("gpg", &gpg_ok(fpr))]);
    let o = mlc_env(
        site.home(),
        &[("PATH", &t)],
        &["update", "verify", &dir, "--gpg", &fp_arg],
    )
    .await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stdout.contains("gpg: signature valid") && o.stdout.contains(fpr),
        "{}",
        o.stdout
    );

    // A valid GPG signature by some other key is not good enough.
    let t = tools(site.home(), &[("gpg", &gpg_ok(other))]);
    let o = mlc_env(
        site.home(),
        &[("PATH", &t)],
        &["update", "verify", &dir, "--gpg", &fp_arg],
    )
    .await;
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stdout.contains("gpg:") && o.stdout.contains("not one of the fingerprints"),
        "{}",
        o.stdout
    );

    // gpg rejects the signature.
    let t = tools(
        site.home(),
        &[("gpg", "echo '[GNUPG:] BADSIG 99 Maintainer'; exit 1")],
    );
    let o = mlc_env(
        site.home(),
        &[("PATH", &t)],
        &["--json", "update", "verify", &dir, "--gpg", &fp_arg],
    )
    .await;
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert_eq!(o.json()["gpg"]["state"], "failed");
    assert_eq!(o.json()["ok"], false);

    // gpg is not installed: the check is skipped with a warning, the Ed25519 verdict stands.
    let o = mlc(site.home(), &["update", "verify", &dir, "--gpg", &fp_arg]).await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stdout.contains("OK:") && o.stdout.contains("gpg is not installed"),
        "{}",
        o.stdout
    );

    // A missing .asc or a bad fingerprint file is a failure of the check that was asked for.
    std::fs::remove_file(site.feed.dir.join("release.json.asc")).unwrap();
    let t = tools(site.home(), &[("gpg", &gpg_ok(fpr))]);
    let o = mlc_env(
        site.home(),
        &[("PATH", &t)],
        &["update", "verify", &dir, "--gpg", &fp_arg],
    )
    .await;
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stdout.contains("release.json.asc is missing"),
        "{}",
        o.stdout
    );
    std::fs::write(&fp_file, "not a fingerprint\n").unwrap();
    let o = mlc_env(
        site.home(),
        &[("PATH", &t)],
        &["update", "verify", &dir, "--gpg", &fp_arg],
    )
    .await;
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);

    // GPG alone never makes a release good: a bad Ed25519 signature fails even with a perfect GPG answer.
    std::fs::write(&fp_file, format!("{fpr}\n")).unwrap();
    std::fs::write(site.feed.dir.join("release.json.asc"), "x").unwrap();
    let path = site.feed.dir.join("release.json");
    std::fs::write(
        &path,
        std::fs::read_to_string(&path)
            .unwrap()
            .replace("a fix", "evil"),
    )
    .unwrap();
    let o = mlc_env(
        site.home(),
        &[("PATH", &t)],
        &["update", "verify", &dir, "--gpg", &fp_arg],
    )
    .await;
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(o.stderr.contains("signature"), "{}", o.stderr);
}

// ───────────────────────────────────── keys ─────────────────────────────────────

#[tokio::test]
async fn keys_lists_ids_fingerprints_and_the_serial() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (
        sign::generate_keypair().unwrap(),
        sign::generate_keypair().unwrap(),
    );
    trust(dir.path(), &[&a, &b]);
    let o = mlc(dir.path(), &["update", "keys"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    for k in [&a, &b] {
        let id = sign::trusted_entry(&k.public, "", 0, None).keyid;
        assert!(o.stdout.contains(&id), "{id} in {}", o.stdout);
        let fp = sign::fingerprint_spaced(&k.public);
        assert!(o.stdout.contains(&fp), "{fp} in {}", o.stdout);
    }
    assert!(
        o.stdout
            .contains("2 trusted release key(s), serial 1000000"),
        "{}",
        o.stdout
    );
    assert!(o.stdout.contains("rotated set"), "{}", o.stdout);

    let v = mlc(dir.path(), &["--json", "update", "keys"]).await.json();
    assert_eq!(v["serial"], STORED_SERIAL);
    assert_eq!(v["source"], "rotated");
    assert_eq!(v["keys"].as_array().map(Vec::len), Some(2));
    assert_eq!(
        v["keys"][0]["keyid"],
        sign::trusted_entry(&a.public, "", 0, None).keyid.as_str()
    );
    assert_eq!(
        v["keys"][0]["fingerprint"],
        sign::fingerprint(&a.public).as_str()
    );
    assert_eq!(v["keys"][0]["valid_now"], true);
}

#[tokio::test]
async fn keys_without_any_key_and_with_a_damaged_key_file() {
    let dir = tempfile::tempdir().unwrap();
    let o = mlc(dir.path(), &["update", "keys"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.contains("no release key is trusted"),
        "{}",
        o.stdout
    );
    let v = mlc(dir.path(), &["--json", "update", "keys"]).await.json();
    assert_eq!(
        (v["source"].as_str(), v["keys"].as_array().map(Vec::len)),
        (Some("embedded"), Some(0))
    );

    // A damaged stored set is an error, never a silent fall back to the embedded one.
    std::fs::create_dir_all(dir.path().join("updates")).unwrap();
    std::fs::write(
        dir.path().join("updates").join("trusted-keys.json"),
        "garbage",
    )
    .unwrap();
    let o = mlc(dir.path(), &["update", "keys"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("trusted-keys.json"), "{}", o.stderr);
}

#[tokio::test]
async fn keys_marks_an_expired_key() {
    let dir = tempfile::tempdir().unwrap();
    let k = sign::generate_keypair().unwrap();
    let keys = mlc_release::keys::TrustedKeys {
        format: 1,
        serial: STORED_SERIAL,
        threshold: 1,
        keys: vec![sign::trusted_entry(&k.public, "old key", 0, Some(1_000))],
    };
    std::fs::create_dir_all(dir.path().join("updates")).unwrap();
    std::fs::write(
        dir.path().join("updates").join("trusted-keys.json"),
        sign::trusted_bytes(&keys).unwrap(),
    )
    .unwrap();
    let o = mlc(dir.path(), &["update", "keys"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.contains("expired") && o.stdout.contains("old key"),
        "{}",
        o.stdout
    );
    assert_eq!(
        mlc(dir.path(), &["--json", "update", "keys"]).await.json()["keys"][0]["valid_now"],
        false
    );
    assert_eq!(
        mlc(dir.path(), &["--json", "update", "status"])
            .await
            .json()["trusted_keys"],
        0,
        "an expired key is not an effective key"
    );
}

// ───────────────────────────────────── daemon --restart ─────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_restart_asks_subzero_and_waits_for_the_new_mlcd() {
    let dir = tempfile::tempdir().unwrap();
    start_mlcd(dir.path(), FakeMlcd::new(Some(daemon_build(|_| {}))));
    let sz = start_sz(dir.path(), Scenario::Good, None);
    let o = mlc(dir.path(), &["daemon", "--restart"]).await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(o.stdout.contains("restarted by sub-zero"), "{}", o.stdout);
    let restarts = sz
        .requests()
        .iter()
        .filter(|r| matches!(r, SzRequest::RestartDaemon { name } if name == "mlcd"))
        .count();
    assert_eq!(restarts, 1);

    let v = mlc(dir.path(), &["--json", "daemon", "--restart"])
        .await
        .json();
    assert_eq!(v["running"], true);
    assert_eq!(v["started"], true);
    assert_eq!(v["how"], "restarted by sub-zero");
    assert_eq!(v["build"]["component"], "mlcd");
    assert_eq!(
        sz.requests()
            .iter()
            .filter(|r| matches!(r, SzRequest::RestartDaemon { .. }))
            .count(),
        2
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_restart_warns_when_the_new_mlcd_still_does_not_fit() {
    let dir = tempfile::tempdir().unwrap();
    start_mlcd(dir.path(), FakeMlcd::new(None));
    start_sz(dir.path(), Scenario::Good, None);
    let o = mlc(dir.path(), &["daemon", "--restart"]).await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stderr.contains("warning:") && o.stderr.contains("predates version reporting"),
        "{}",
        o.stderr
    );
}
