//! Shared harness of the `activate_*` tests: tiny fake releases, a fake mlcd on a real socket, and an
//! in-process sub-zero supervising a "daemon" that is a script.
//!
//! * A release's `bin/mlcd` is a script: it appends its **tag** to `$MLC_HOME/starts.log` and then `exec sleep`.
//!   The daemon script (`daemons/mlcd.bash`) appends `$MLC_BIN_DIR` to `bindirs.log` and execs
//!   `$MLC_BIN_DIR/mlcd`. So the two logs say, for every start, which binary ran and through which directory.
//! * The fake mlcd is a thread listening on `$MLC_HOME/mlcd.sock` that answers `Hello`, `Quiesce` and `Resume`.
//!   Which build it reports is decided by the **last tag in `starts.log`**, so the old build keeps answering until
//!   the daemon really restarted, exactly as a real mlcd would.
//! * Nothing here touches the real data dir, sockets or processes; every process is started by the sub-zero of
//!   the test, in its own process group, and stopped when the test ends.
#![allow(dead_code)]

use mlc_protocol::build::{BLOB_END, BLOB_START, BuildInfo, caps};
use mlc_protocol::subzero::*;
use mlc_protocol::{ClientFrame, ErrorCode, Request, Response, RpcError, ServerFrame};
use mlc_release::layout::{Releases, Source};
use mlc_release::manifest::{Artifact, ArtifactKind, BINARIES, Manifest, ReleaseId};
use mlc_subzero::releases::ReleaseTuning;
use mlc_subzero::{Config, SubZero, SubZeroHandle};
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const WAIT: Duration = Duration::from_secs(20);

pub fn now_ms() -> u64 { mlc_protocol::now_ms() }

// ───────────────────────────── releases ─────────────────────────────

/// A release to build by hand.
#[derive(Clone, Debug)]
pub struct RelSpec {
    pub version: String,
    pub commit: String,
    /// Written into the release's `bin/mlcd` start line: which release's mlcd ran.
    pub tag: String,
    pub store_schema: u32,
    pub api: u32,
    pub min_peer_api: u32,
    /// What the release's `bin/mlcd` does after logging its tag (default: `exec sleep 60`).
    pub mlcd_body: String,
}

impl RelSpec {
    pub fn new(version: &str, tag: &str) -> Self {
        Self {
            version: version.into(),
            commit: mlc_release::verify::sha256_hex(tag.as_bytes())[..12].to_string(),
            tag: tag.into(),
            store_schema: 4,
            api: 1,
            min_peer_api: 1,
            mlcd_body: "exec sleep 60".into(),
        }
    }
    pub fn schema(mut self, s: u32) -> Self {
        self.store_schema = s;
        self
    }
    pub fn api(mut self, api: u32, min_peer_api: u32) -> Self {
        self.api = api;
        self.min_peer_api = min_peer_api;
        self
    }
    pub fn mlcd(mut self, body: &str) -> Self {
        self.mlcd_body = body.into();
        self
    }
    pub fn id(&self) -> ReleaseId { ReleaseId::new(&self.version, &self.commit).unwrap() }
}

pub const PROGRAM_MAGIC: [u8; 4] = if cfg!(target_os = "macos") { [0xcf, 0xfa, 0xed, 0xfe] } else { *b"\x7fELF" };

pub fn identity_blob(component: &str, version: &str, commit: &str, api: u32, min_peer_api: u32) -> Vec<u8> {
    let json = serde_json::json!({
        "product": "malachite", "component": component, "version": version, "commit": commit,
        "channel": "dev", "api": api, "min_peer_api": min_peer_api,
    });
    format!("{BLOB_START}{json}{BLOB_END}").into_bytes()
}

/// A fake UI binary: the first bytes of a program of this system, a tag, and an embedded identity.
pub fn fake_ui(tag: &str, version: &str, api: u32, min_peer_api: u32) -> Vec<u8> {
    let mut b = PROGRAM_MAGIC.to_vec();
    b.extend_from_slice(format!("\0fake ui {tag}\0").as_bytes());
    b.extend(identity_blob("malachite-ui", version, "0123456789ab", api, min_peer_api));
    b.extend_from_slice(&[0u8; 64]);
    b
}

fn binary_bytes(name: &str, s: &RelSpec) -> Vec<u8> {
    match name {
        "mlcd" => format!("#!/bin/bash\necho {} >> \"$MLC_HOME/starts.log\"\n{}\n", s.tag, s.mlcd_body).into_bytes(),
        "malachite-ui" => fake_ui(&s.tag, &s.version, s.api, s.min_peer_api),
        other => format!("#!/bin/bash\n# {other} {}\n", s.tag).into_bytes(),
    }
}

fn write_exec(path: &Path, bytes: &[u8]) {
    std::fs::write(path, bytes).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Install a release as a signed-source release (committed by hand, exactly like the updater does).
pub fn commit_release(home: &Path, s: &RelSpec) -> ReleaseInfo {
    let releases = Releases::new(home);
    let _lock = lock(&releases);
    let staging = releases.begin_staging(&s.id()).unwrap();
    std::fs::create_dir_all(staging.dir().join("bin")).unwrap();
    let mut artifacts = Vec::new();
    for name in BINARIES {
        let bytes = binary_bytes(name, s);
        write_exec(&staging.dir().join("bin").join(name), &bytes);
        artifacts.push(Artifact {
            name: name.to_string(),
            kind: ArtifactKind::Binary,
            path: format!("bin/{name}"),
            size: bytes.len() as u64,
            sha256: mlc_release::verify::sha256_hex(&bytes),
            mode: 0o755,
            url: None,
        });
    }
    let now = now_ms();
    let m = Manifest {
        format: 1,
        product: "malachite".into(),
        channel: "stable".into(),
        platform: mlc_release::manifest::current_platform(),
        version: s.version.clone(),
        commit: s.commit.clone(),
        published_ms: now,
        expires_ms: now + 1_000_000_000,
        api: s.api,
        min_peer_api: s.min_peer_api,
        store_schema: s.store_schema,
        min_updater: None,
        notes: String::new(),
        artifacts,
    };
    let bytes = serde_json::to_vec_pretty(&m).unwrap();
    staging
        .commit(&releases, &m, &bytes, br#"{"format":1,"signatures":[]}"#, Source::Signed { keyids: vec!["0123456789abcdef".into()] })
        .unwrap()
}

/// The lock on `releases/`. A program that another test of this process starts at the same moment holds a copy of the open file
/// until its `exec`, so wait a little, like sub-zero does.
fn lock(releases: &Releases) -> mlc_release::layout::ReleaseLock {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        match releases.lock() {
            Err(mlc_release::ReleaseError::Locked) if Instant::now() < end => std::thread::sleep(Duration::from_millis(10)),
            other => return other.unwrap(),
        }
    }
}

/// A local (unsigned) release imported from a build directory, like `mlc update install-local`. Its manifest
/// carries `store_schema` 0 and the digest as commit; its `mlcd` embeds the version `version` and commit `dev`.
pub fn import_local(home: &Path, version: &str, tag: &str) -> ReleaseInfo {
    let dir = home.join(format!("localbuild-{tag}"));
    std::fs::create_dir_all(&dir).unwrap();
    let spec = RelSpec::new(version, tag);
    for name in BINARIES {
        let mut bytes = binary_bytes(name, &spec);
        if name == "mlcd" {
            // The blob goes after the `exec`: bash never reads that far.
            bytes.extend(identity_blob("mlcd", version, "dev", 1, 1));
        }
        write_exec(&dir.join(name), &bytes);
    }
    let releases = Releases::new(home);
    let _lock = lock(&releases);
    releases.import_local(&dir).unwrap()
}

/// Make `id` the current release (as an earlier activation would have left it).
pub fn make_current(home: &Path, id: &ReleaseId) {
    let releases = Releases::new(home);
    let _lock = lock(&releases);
    releases.switch_current(id).unwrap();
    releases.set_status(id, ReleaseStatus::Good).unwrap();
}

// ───────────────────────────── the fake mlcd ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelloMode {
    Normal,
    /// Accepts the connection and never answers.
    Silent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuiesceMode {
    Answer,
    /// Answers with an error, like an mlcd that predates `Quiesce`.
    Refuse,
}

/// What the fake reports while the daemon runs the build tagged so.
#[derive(Clone, Debug)]
pub struct Persona {
    pub version: String,
    pub commit: String,
    pub api: u32,
    pub store_schema: u32,
    pub hello: HelloMode,
    pub quiesce: QuiesceMode,
    /// `(from, to)`: the first `Hello` after this tag started "migrates the database" (snapshot, new bytes,
    /// `last-migration.json`), like `Store::open` does.
    pub migrate: Option<(u32, u32)>,
}

impl Persona {
    pub fn of(s: &RelSpec) -> Self {
        Self { version: s.version.clone(), commit: s.commit.clone(), api: s.api, store_schema: s.store_schema, hello: HelloMode::Normal, quiesce: QuiesceMode::Answer, migrate: None }
    }
    pub fn commit(mut self, c: &str) -> Self {
        self.commit = c.into();
        self
    }
    pub fn migrating(mut self, from: u32, to: u32) -> Self {
        self.migrate = Some((from, to));
        self
    }
    pub fn silent(mut self) -> Self {
        self.hello = HelloMode::Silent;
        self
    }
    pub fn refusing_quiesce(mut self) -> Self {
        self.quiesce = QuiesceMode::Refuse;
        self
    }
    pub fn schema(mut self, s: u32) -> Self {
        self.store_schema = s;
        self
    }
}

pub const OLD_DB: &[u8] = b"SQLite format 3\0 the database as the old release wrote it \x01\x02\x03\xff\xfe";
pub const MIGRATED_DB: &[u8] = b"SQLite format 3\0 the database after the new release migrated it \x09\x08\x07";

struct Fake {
    home: PathBuf,
    fallback_tag: String,
    personas: Mutex<BTreeMap<String, Persona>>,
    quiesces: Mutex<Vec<u64>>,
    resumes: AtomicU32,
    hellos: AtomicU32,
    migrated: Mutex<Vec<String>>,
    stop: AtomicBool,
}

impl Fake {
    fn current_tag(&self) -> String {
        std::fs::read_to_string(self.home.join("starts.log"))
            .ok()
            .and_then(|s| s.lines().rev().find(|l| !l.trim().is_empty()).map(|l| l.trim().to_string()))
            .unwrap_or_else(|| self.fallback_tag.clone())
    }

    fn maybe_migrate(&self, tag: &str, p: &Persona) {
        let Some((from, to)) = p.migrate else { return };
        {
            let mut done = self.migrated.lock();
            if done.iter().any(|t| t == tag) {
                return;
            }
            done.push(tag.to_string());
        }
        let ms = now_ms();
        let backups = self.home.join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        let backup = backups.join(format!("malachite-v{from}-{ms}.db"));
        std::fs::copy(self.home.join("malachite.db"), &backup).unwrap();
        std::fs::write(self.home.join("malachite.db"), MIGRATED_DB).unwrap();
        std::fs::write(self.home.join("malachite.db-wal"), b"wal of the migrated database").unwrap();
        std::fs::write(self.home.join("malachite.db-shm"), b"shm of the migrated database").unwrap();
        let marker = serde_json::json!({"from": from, "to": to, "backup": std::fs::canonicalize(&backup).unwrap(), "ms": ms});
        std::fs::write(backups.join("last-migration.json"), marker.to_string()).unwrap();
    }

    fn answer(&self, stream: &mut UnixStream, frame: ClientFrame) -> bool {
        let tag = self.current_tag();
        let persona = self.personas.lock().get(&tag).cloned();
        let result: Result<Response, RpcError> = match frame.request {
            Request::Hello { .. } => {
                self.hellos.fetch_add(1, Ordering::SeqCst);
                let Some(p) = persona else {
                    return false; // an unknown build: stay silent
                };
                if p.hello == HelloMode::Silent {
                    return true; // keep the connection open, say nothing
                }
                self.maybe_migrate(&tag, &p);
                Ok(Response::Hello {
                    protocol_version: mlc_protocol::PROTOCOL_VERSION,
                    daemon_version: p.version.clone(),
                    build: Some(BuildInfo {
                        product: "malachite".into(),
                        component: "mlcd".into(),
                        version: p.version,
                        commit: p.commit,
                        channel: "stable".into(),
                        api: p.api,
                        min_peer_api: 1,
                        store_schema: p.store_schema,
                        caps: caps::DAEMON.iter().map(|c| c.to_string()).collect(),
                        wants: vec![],
                    }),
                })
            }
            Request::Quiesce { deadline_ms } => {
                self.quiesces.lock().push(deadline_ms);
                if persona.is_some_and(|p| p.quiesce == QuiesceMode::Refuse) {
                    Err(RpcError::new(ErrorCode::BadRequest, "unsupported request: this mlcd is older than the client"))
                } else {
                    Ok(Response::Quiesced { busy_agents: 0, waited_ms: 0 })
                }
            }
            Request::Resume => {
                self.resumes.fetch_add(1, Ordering::SeqCst);
                Ok(Response::Ok)
            }
            _ => Err(RpcError::new(ErrorCode::Unavailable, "the fake mlcd only answers Hello, Quiesce and Resume")),
        };
        mlc_protocol::wire::write_frame_blocking(stream, &ServerFrame::Response { id: frame.id, result }).is_ok()
    }

    fn serve(self: &Arc<Self>, mut stream: UnixStream) {
        stream.set_nonblocking(false).ok();
        stream.set_read_timeout(Some(Duration::from_millis(50))).ok();
        while !self.stop.load(Ordering::SeqCst) {
            match mlc_protocol::wire::read_frame_blocking::<_, ClientFrame>(&mut stream) {
                Ok(Some(frame)) => {
                    if !self.answer(&mut stream, frame) {
                        return;
                    }
                }
                Ok(None) => return,
                Err(mlc_protocol::wire::WireError::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(_) => return,
            }
        }
    }
}

pub struct FakeMlcd {
    fake: Arc<Fake>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl FakeMlcd {
    pub fn start(home: &Path, fallback_tag: &str, personas: BTreeMap<String, Persona>) -> Self {
        let socket = home.join("mlcd.sock");
        let listener = UnixListener::bind(&socket).expect("bind the fake mlcd socket");
        listener.set_nonblocking(true).unwrap();
        let fake = Arc::new(Fake {
            home: home.to_path_buf(),
            fallback_tag: fallback_tag.into(),
            personas: Mutex::new(personas),
            quiesces: Mutex::new(Vec::new()),
            resumes: AtomicU32::new(0),
            hellos: AtomicU32::new(0),
            migrated: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
        });
        let f = fake.clone();
        let thread = std::thread::spawn(move || {
            let mut conns = Vec::new();
            while !f.stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((s, _)) => {
                        let f2 = f.clone();
                        conns.push(std::thread::spawn(move || f2.serve(s)));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(5)),
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
            for c in conns {
                let _ = c.join();
            }
        });
        Self { fake, thread: Some(thread) }
    }

    pub fn set_persona(&self, tag: &str, p: Persona) { self.fake.personas.lock().insert(tag.into(), p); }
    pub fn quiesces(&self) -> Vec<u64> { self.fake.quiesces.lock().clone() }
    pub fn resumes(&self) -> u32 { self.fake.resumes.load(Ordering::SeqCst) }
    pub fn hellos(&self) -> u32 { self.fake.hellos.load(Ordering::SeqCst) }
}

impl Drop for FakeMlcd {
    fn drop(&mut self) {
        self.fake.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_file(self.fake.home.join("mlcd.sock"));
    }
}

// ───────────────────────────── the world ─────────────────────────────

/// The daemon script: records which `MLC_BIN_DIR` it got, then runs the release's `mlcd`.
pub const MLCD_BASH: &str = "#!/usr/bin/env bash\n# mlc: description=\"test mlcd\" restart=always\necho \"$MLC_BIN_DIR\" >> \"$MLC_HOME/bindirs.log\"\nexec \"$MLC_BIN_DIR/mlcd\"\n";

/// Short timings: a whole activation takes well under two seconds.
pub fn fast_tuning() -> ReleaseTuning {
    ReleaseTuning {
        // Long enough for a quiesce that answers at once, short enough to see a slow drain not hold the caller.
        accept_window: Duration::from_millis(700),
        health_timeout: Duration::from_millis(2_500),
        health_stable: Duration::from_millis(300),
        probation: Duration::from_millis(700),
        poll: Duration::from_millis(40),
        mlcd_io_timeout: Duration::from_millis(400),
        quiesce_margin: Duration::from_millis(1_000),
        stop_timeout: Duration::from_secs(5),
        lock_wait: Duration::from_millis(1_000),
        rollback_drain_ms: 50,
        subzero_exe: None,
    }
}

#[derive(Clone)]
pub struct Opts {
    /// sub-zero runs daemons (and so supervises mlcd).
    pub daemons: bool,
    /// sub-zero owns the UI supervisor (it is never launched: nothing here starts a UI).
    pub ui: bool,
    /// A dev-mode fallback `bin` directory with its own `mlcd` (tag `DEV`).
    pub dev_bin: bool,
    pub tuning: ReleaseTuning,
}

impl Default for Opts {
    fn default() -> Self { Self { daemons: true, ui: false, dev_bin: false, tuning: fast_tuning() } }
}

/// A temp `MLC_HOME` before sub-zero starts: build releases, set the stage.
pub struct Home {
    pub tmp: tempfile::TempDir,
    pub home: PathBuf,
    pub personas: BTreeMap<String, Persona>,
    pub specs: Vec<RelSpec>,
    /// The tag the fake answers as before any start was logged: the build that runs first.
    pub first_tag: String,
}

impl Home {
    pub fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(home.join("daemons")).unwrap();
        std::fs::write(home.join("daemons/mlcd.bash"), MLCD_BASH).unwrap();
        std::fs::set_permissions(home.join("daemons/mlcd.bash"), std::fs::Permissions::from_mode(0o755)).unwrap();
        mlc_subzero::daemons::DaemonSet::new(home.join("daemons")).enable("mlcd").unwrap();
        std::fs::write(home.join("malachite.db"), OLD_DB).unwrap();
        Self { tmp, home, personas: BTreeMap::new(), specs: Vec::new(), first_tag: String::new() }
    }

    /// Install a release; the fake mlcd answers as that release's build while its tag is the running one.
    pub fn release(&mut self, spec: RelSpec) -> ReleaseId {
        commit_release(&self.home, &spec);
        self.personas.insert(spec.tag.clone(), Persona::of(&spec));
        let id = spec.id();
        self.specs.push(spec);
        id
    }

    /// Change how the fake answers while `tag` runs.
    pub fn persona(&mut self, tag: &str, f: impl FnOnce(Persona) -> Persona) {
        let p = self.personas.remove(tag).unwrap_or_else(|| panic!("no persona {tag}"));
        self.personas.insert(tag.into(), f(p));
    }

    /// A local (unsigned) release; its `mlcd` reports version `version` and commit `dev`, like a dev build.
    pub fn local_release(&mut self, version: &str, tag: &str) -> ReleaseId {
        let info = import_local(&self.home, version, tag);
        self.personas.insert(
            tag.into(),
            Persona { version: version.into(), commit: "dev".into(), api: 1, store_schema: 4, hello: HelloMode::Normal, quiesce: QuiesceMode::Answer, migrate: None },
        );
        ReleaseId::parse(&info.id).unwrap()
    }

    /// Make `id` current and Good before sub-zero starts; its mlcd is the one that runs first.
    pub fn current(&mut self, id: &ReleaseId) {
        make_current(&self.home, id);
        if let Some(s) = self.specs.iter().find(|s| s.id() == *id) {
            self.first_tag = s.tag.clone();
        }
    }

    pub async fn start(self, opts: Opts) -> World {
        let Home { tmp, home, mut personas, specs: _, first_tag } = self;
        let mut fallback = first_tag;
        if opts.dev_bin {
            let dev = home.join("devbin");
            std::fs::create_dir_all(&dev).unwrap();
            write_exec(&dev.join("mlcd"), b"#!/bin/bash\necho DEV >> \"$MLC_HOME/starts.log\"\nexec sleep 60\n");
            personas.insert(
                "DEV".into(),
                Persona { version: "0.0.1".into(), commit: "dev".into(), api: 1, store_schema: 4, hello: HelloMode::Normal, quiesce: QuiesceMode::Answer, migrate: None },
            );
            fallback = "DEV".into();
        }
        let fake = FakeMlcd::start(&home, &fallback, personas);
        let mut cfg = Config::for_tests(&home);
        cfg.run_daemons = opts.daemons;
        cfg.run_ui = opts.ui;
        cfg.reap_orphans = false;
        cfg.scan_interval = Duration::from_millis(60);
        if opts.dev_bin {
            cfg.bin_dir = Some(home.join("devbin"));
        }
        let sz = SubZero::start(cfg).await.expect("start sub-zero");
        sz.set_release_tuning(opts.tuning);
        let log: Arc<Mutex<Vec<SzEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let mut rx = sz.subscribe();
        let sink = log.clone();
        let collector = tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(ev) => sink.lock().push(ev),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        World { _tmp: tmp, home, sz: Some(sz), fake, log, collector }
    }
}

pub struct World {
    pub _tmp: tempfile::TempDir,
    pub home: PathBuf,
    pub sz: Option<SubZeroHandle>,
    pub fake: FakeMlcd,
    pub log: Arc<Mutex<Vec<SzEvent>>>,
    collector: tokio::task::JoinHandle<()>,
}

impl World {
    pub fn sz(&self) -> &SubZeroHandle { self.sz.as_ref().unwrap() }

    pub async fn call(&self, req: SzRequest) -> Result<SzResponse, RpcError> {
        tokio::time::timeout(Duration::from_secs(30), self.sz().request(req.clone()))
            .await
            .unwrap_or_else(|_| panic!("{req:?} timed out"))
    }

    pub async fn activate(&self, id: &ReleaseId) -> Result<ReleaseInfo, RpcError> {
        match self.call(SzRequest::ActivateRelease { id: id.to_string(), drain_ms: 100 }).await? {
            SzResponse::Release(i) => Ok(i),
            other => panic!("unexpected {other:?}"),
        }
    }

    pub async fn rollback(&self) -> Result<ReleaseInfo, RpcError> {
        match self.call(SzRequest::RollbackRelease).await? {
            SzResponse::Release(i) => Ok(i),
            other => panic!("unexpected {other:?}"),
        }
    }

    pub async fn releases(&self) -> Vec<ReleaseInfo> {
        match self.call(SzRequest::ListReleases).await.unwrap() {
            SzResponse::Releases(v) => v,
            other => panic!("unexpected {other:?}"),
        }
    }

    pub async fn release(&self, id: &ReleaseId) -> ReleaseInfo {
        self.releases().await.into_iter().find(|r| r.id == id.as_str()).unwrap_or_else(|| panic!("{id} is not listed"))
    }

    pub async fn daemons(&self) -> Vec<DaemonInfo> {
        match self.call(SzRequest::ListDaemons).await.unwrap() {
            SzResponse::Daemons(v) => v,
            other => panic!("unexpected {other:?}"),
        }
    }

    /// Wait until `cond(events)` holds; panics after [`WAIT`] with the events so far.
    pub async fn wait(&self, what: &str, cond: impl Fn(&[SzEvent]) -> bool) {
        let end = Instant::now() + WAIT;
        loop {
            if cond(&self.log.lock()) {
                return;
            }
            assert!(Instant::now() < end, "timed out waiting for {what}; events: {:#?}", self.log.lock());
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    pub async fn wait_status(&self, id: &ReleaseId, status: ReleaseStatus) {
        let end = Instant::now() + WAIT;
        loop {
            let r = self.release(id).await;
            if r.status == status {
                return;
            }
            assert!(Instant::now() < end, "timed out waiting for {id} to be {status:?}; it is {:?}; events: {:#?}", r.status, self.log.lock());
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    /// Wait until mlcd has been started `n` times and the runner says it runs.
    pub async fn wait_mlcd_start(&self, n: usize) {
        let end = Instant::now() + WAIT;
        loop {
            if self.starts().len() >= n && self.daemons().await.iter().any(|d| d.name == "mlcd" && d.running.is_some()) {
                return;
            }
            assert!(Instant::now() < end, "timed out waiting for mlcd start #{n}; starts: {:?}", self.starts());
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    pub fn rolled_back(&self) -> Vec<(String, String, String)> {
        self.log
            .lock()
            .iter()
            .filter_map(|e| match e {
                SzEvent::ReleaseRolledBack { from, to, reason } => Some((from.clone(), to.clone(), reason.clone())),
                _ => None,
            })
            .collect()
    }

    pub fn has_status_event(&self, id: &ReleaseId, status: ReleaseStatus) -> bool {
        self.log.lock().iter().any(|e| matches!(e, SzEvent::ReleaseChanged(r) if r.id == id.as_str() && r.status == status))
    }

    pub fn starts(&self) -> Vec<String> { lines(&self.home.join("starts.log")) }
    pub fn bindirs(&self) -> Vec<String> { lines(&self.home.join("bindirs.log")) }
    pub fn db(&self) -> Vec<u8> { std::fs::read(self.home.join("malachite.db")).unwrap() }
    pub fn migrated_files(&self) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(&self.home)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("malachite.db.migrated-")))
            .collect();
        v.sort();
        v
    }
    pub fn releases_dir(&self) -> PathBuf { self.home.join("releases") }
    pub fn current(&self) -> Option<ReleaseId> { Releases::new(&self.home).current() }
    pub fn previous(&self) -> Option<ReleaseId> { Releases::new(&self.home).previous() }
    pub fn stable_bin(&self) -> String { self.home.join("releases/current/bin").to_string_lossy().into_owned() }

    pub async fn shutdown(&mut self) {
        if let Some(sz) = self.sz.take() {
            tokio::time::timeout(Duration::from_secs(30), sz.shutdown()).await.expect("shutdown timed out");
        }
        self.collector.abort();
    }
}

impl Drop for World {
    fn drop(&mut self) {
        // A failing test: dropping the handle starts the shutdown sequence.
        self.sz.take();
        self.collector.abort();
    }
}

fn lines(p: &Path) -> Vec<String> {
    std::fs::read_to_string(p).map(|s| s.lines().map(str::to_string).filter(|l| !l.is_empty()).collect()).unwrap_or_default()
}

/// Run `f` while holding `releases/.lock` of `home` (another process would be in the same position).
pub fn hold_lock(home: &Path) -> mlc_release::layout::ReleaseLock { Releases::new(home).lock().expect("take the releases lock") }

/// Take `releases/.lock`, waiting for a holder that is about to let go (an activation recording `Good`).
pub fn lock_wait(home: &Path) -> mlc_release::layout::ReleaseLock {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        match Releases::new(home).lock() {
            Ok(l) => return l,
            Err(e) => assert!(Instant::now() < end, "the releases lock stayed taken: {e}"),
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
