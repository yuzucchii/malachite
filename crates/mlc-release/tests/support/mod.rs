//! Shared fixtures of the `updater_*` tests (work package H): a signer made with ring, a builder for signed
//! releases laid out as a feed tree, a hand-rolled HTTP/1.1 server on `127.0.0.1:0` that can misbehave in the
//! ways a hostile or broken server does, and a temp home with the stored trusted keys.
//!
//! Nothing here touches the real data dir: everything lives in a `tempfile` directory.
#![allow(dead_code)]

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use mlc_protocol::BuildInfo;
use mlc_protocol::build::{BLOB_END, BLOB_START};
use mlc_release::feed::{Feed, FileFeed, HttpFeed};
use mlc_release::keys::{KeyStatement, SigEntry, SignatureFile, TrustedKey, TrustedKeys, key_id};
use mlc_release::layout::Releases;
use mlc_release::manifest::{Artifact, ArtifactKind, BINARIES, Manifest};
use mlc_release::state::UpdateState;
use mlc_release::updater::Updater;
use mlc_release::verify::sha256_hex;
use ring::signature::{Ed25519KeyPair, KeyPair};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// "Now" of every test: 2001-09-09, far from 0 and from `u64::MAX`.
pub const NOW: u64 = 1_000_000_000_000;
pub const HOUR: u64 = 3_600_000;
pub const DAY: u64 = 24 * HOUR;
pub const PLATFORM: &str = "macos-aarch64";
pub const CHANNEL: &str = "stable";
/// The serial of the stored key set in a fresh [`World`]: far above whatever the embedded set will ever have.
pub const STORED_SERIAL: u64 = 1_000_000;

pub fn fixed_now() -> u64 {
    NOW
}

// ───────────────────────────────────── keys ─────────────────────────────────────

/// An Ed25519 key pair made with ring.
pub struct Signer {
    pair: Ed25519KeyPair,
    pub public: [u8; 32],
    pub keyid: String,
}

impl Signer {
    pub fn new() -> Self {
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("generate");
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("parse pkcs8");
        let mut public = [0u8; 32];
        public.copy_from_slice(pair.public_key().as_ref());
        let keyid = key_id(&public);
        Self { pair, public, keyid }
    }

    pub fn sign(&self, bytes: &[u8]) -> String {
        B64.encode(self.pair.sign(bytes).as_ref())
    }

    pub fn trusted(&self) -> TrustedKey {
        TrustedKey { keyid: self.keyid.clone(), alg: "ed25519".into(), public: B64.encode(self.public), not_before_ms: 0, not_after_ms: None, comment: "test".into() }
    }

    /// A signature file with one entry by this key over `bytes`.
    pub fn sig_file(&self, bytes: &[u8]) -> Vec<u8> {
        serde_json::to_vec(&SignatureFile { format: 1, signatures: vec![SigEntry { keyid: self.keyid.clone(), alg: "ed25519".into(), sig: self.sign(bytes) }] }).unwrap()
    }
}

pub fn trusted_set(signers: &[&Signer], serial: u64) -> TrustedKeys {
    TrustedKeys { format: 1, serial, threshold: 1, keys: signers.iter().map(|s| s.trusted()).collect() }
}

// ───────────────────────────────────── releases ─────────────────────────────────────

/// A binary with a crafted embedded identity (what `embed_build_info!` leaves in a real one): `pad` filler
/// bytes derived from `salt`, the blob, a tail.
pub fn binary(component: &str, version: &str, salt: &str, pad: usize) -> Vec<u8> {
    let mut out = filler(salt, pad);
    out.extend_from_slice(
        format!("{BLOB_START}{{\"product\":\"malachite\",\"component\":\"{component}\",\"version\":\"{version}\",\"commit\":\"abc\",\"channel\":\"stable\",\"api\":1,\"min_peer_api\":1}}{BLOB_END}").as_bytes(),
    );
    out.extend_from_slice(b"\0tail");
    out
}

/// A binary that carries no identity (so it can be identical across versions).
pub fn plain_binary(salt: &str, len: usize) -> Vec<u8> {
    filler(salt, len)
}

/// Deterministic, salted, incompressible-looking filler.
pub fn filler(salt: &str, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 32);
    let mut block = sha256_hex(salt.as_bytes()).into_bytes();
    while out.len() < len {
        out.extend_from_slice(&block);
        block = sha256_hex(&block).into_bytes();
    }
    out.truncate(len);
    out
}

/// What is published for one release: the manifest, its exact bytes and its signature file.
#[derive(Clone)]
pub struct Published {
    pub manifest: Manifest,
    pub manifest_bytes: Vec<u8>,
    pub sig_bytes: Vec<u8>,
}

/// A release under construction: its manifest fields and the bytes of every artifact.
#[derive(Clone)]
pub struct Release {
    pub version: String,
    pub commit: String,
    pub channel: String,
    pub platform: String,
    pub published_ms: u64,
    pub expires_ms: u64,
    pub min_updater: Option<String>,
    pub notes: String,
    pub api: u32,
    pub store_schema: u32,
    /// `(name, bytes)` of the five binaries.
    pub binaries: Vec<(String, Vec<u8>)>,
    /// `(path, bytes, mode)`.
    pub assets: Vec<(String, Vec<u8>, u32)>,
}

impl Release {
    /// Every binary carries its identity (version included), 3 KiB of filler each.
    pub fn new(version: &str) -> Self {
        let binaries = BINARIES.iter().map(|name| ((*name).to_owned(), binary(name, version, &format!("{name}-{version}"), 3000))).collect();
        Self {
            version: version.into(),
            commit: sha256_hex(version.as_bytes())[..12].to_owned(),
            channel: CHANNEL.into(),
            platform: PLATFORM.into(),
            published_ms: NOW - HOUR,
            expires_ms: NOW + 30 * DAY,
            min_updater: None,
            notes: format!("notes of {version}"),
            api: 1,
            store_schema: 4,
            binaries,
            assets: Vec::new(),
        }
    }

    pub fn binary(mut self, name: &str, bytes: Vec<u8>) -> Self {
        self.binaries.iter_mut().find(|(n, _)| n == name).expect("known binary").1 = bytes;
        self
    }

    pub fn asset(mut self, path: &str, bytes: Vec<u8>) -> Self {
        self.assets.push((path.into(), bytes, 0o644));
        self
    }

    /// `(path, bytes)` of every artifact, binaries first.
    pub fn files(&self) -> Vec<(String, &[u8])> {
        let mut out: Vec<(String, &[u8])> = self.binaries.iter().map(|(n, b)| (format!("bin/{n}"), b.as_slice())).collect();
        out.extend(self.assets.iter().map(|(p, b, _)| (p.clone(), b.as_slice())));
        out
    }

    pub fn manifest(&self) -> Manifest {
        let mut artifacts: Vec<Artifact> = self
            .binaries
            .iter()
            .map(|(name, bytes)| Artifact {
                name: name.clone(),
                kind: ArtifactKind::Binary,
                path: format!("bin/{name}"),
                size: bytes.len() as u64,
                sha256: sha256_hex(bytes),
                mode: 0o755,
                url: None,
            })
            .collect();
        artifacts.extend(self.assets.iter().map(|(path, bytes, mode)| Artifact {
            name: path.strip_prefix("assets/").unwrap_or(path).to_owned(),
            kind: ArtifactKind::Asset,
            path: path.clone(),
            size: bytes.len() as u64,
            sha256: sha256_hex(bytes),
            mode: *mode,
            url: None,
        }));
        Manifest {
            format: 1,
            product: "malachite".into(),
            channel: self.channel.clone(),
            platform: self.platform.clone(),
            version: self.version.clone(),
            commit: self.commit.clone(),
            published_ms: self.published_ms,
            expires_ms: self.expires_ms,
            api: self.api,
            min_peer_api: 1,
            store_schema: self.store_schema,
            min_updater: self.min_updater.clone(),
            notes: self.notes.clone(),
            artifacts,
        }
    }

    /// Write the feed tree for this release under `feed_root` (manifest, signature, artifact files) and return
    /// what was published.
    pub fn publish(&self, feed_root: &Path, signer: &Signer) -> Published {
        let manifest = self.manifest();
        let manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        let sig_bytes = signer.sig_file(&manifest_bytes);
        let dir = feed_root.join(&self.channel).join(&self.platform);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("release.json"), &manifest_bytes).unwrap();
        std::fs::write(dir.join("release.json.sig"), &sig_bytes).unwrap();
        for (path, bytes) in self.files() {
            let file = dir.join("files").join(&self.version).join(&path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, bytes).unwrap();
        }
        Published { manifest, manifest_bytes, sig_bytes }
    }
}

/// A rotation statement installing `keys` as serial `serial`, signed by `signer`: `(bytes, signature)`.
pub fn statement(signer: &Signer, serial: u64, issued_ms: u64, keys: &[&Signer]) -> (Vec<u8>, Vec<u8>) {
    let st = KeyStatement { format: 1, serial, issued_ms, threshold: 1, keys: keys.iter().map(|s| s.trusted()).collect() };
    let bytes = serde_json::to_vec(&st).unwrap();
    let sig = signer.sig_file(&bytes);
    (bytes, sig)
}

// ───────────────────────────────────── the world ─────────────────────────────────────

/// A temp data dir (with the stored trusted key set), a feed tree, and the key that signs for it.
pub struct World {
    pub tmp: tempfile::TempDir,
    pub home: PathBuf,
    pub feed: PathBuf,
    pub signer: Signer,
}

impl World {
    pub fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let feed = tmp.path().join("feed");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&feed).unwrap();
        let world = Self { tmp, home, feed, signer: Signer::new() };
        world.trust(&[&world.signer], STORED_SERIAL);
        world
    }

    /// Store `signers` as the rotated key set `updates/trusted-keys.json`.
    pub fn trust(&self, signers: &[&Signer], serial: u64) {
        let dir = self.home.join("updates");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("trusted-keys.json"), serde_json::to_vec_pretty(&trusted_set(signers, serial)).unwrap()).unwrap();
    }

    pub fn publish(&self, release: &Release) -> Published {
        release.publish(&self.feed, &self.signer)
    }

    /// Publish a rotation statement into the feed root (`keys.json` and, unless `signature` is `None`, `keys.json.sig`).
    pub fn publish_statement(&self, bytes: &[u8], signature: Option<&[u8]>) {
        std::fs::write(self.feed.join("keys.json"), bytes).unwrap();
        match signature {
            Some(sig) => std::fs::write(self.feed.join("keys.json.sig"), sig).unwrap(),
            None => {
                let _ = std::fs::remove_file(self.feed.join("keys.json.sig"));
            }
        }
    }

    pub fn installed(version: &str) -> BuildInfo {
        BuildInfo {
            product: "malachite".into(),
            component: "mlcd".into(),
            version: version.into(),
            commit: "000000000000".into(),
            channel: CHANNEL.into(),
            api: 1,
            min_peer_api: 1,
            store_schema: 4,
            caps: Vec::new(),
            wants: Vec::new(),
        }
    }

    /// An updater on this world's home with the given feed: installed 0.2.0, channel `stable`, clock at [`NOW`].
    pub fn updater(&self, feed: Box<dyn Feed>) -> Updater {
        let mut updater = Updater::new(&self.home, feed, Self::installed("0.2.0"), CHANNEL);
        updater.platform = PLATFORM.into();
        updater.now_ms = fixed_now;
        updater
    }

    pub fn file_updater(&self) -> Updater {
        self.updater(Box::new(FileFeed::new(&self.feed)))
    }

    /// An HTTP feed on `server` (plain http: the localhost switch is on, by argument, not by environment).
    pub fn http_feed(&self, server: &TestServer) -> HttpFeed {
        HttpFeed::new_with(&server.base(), true).unwrap()
    }

    pub fn http_updater(&self, server: &TestServer) -> Updater {
        self.updater(Box::new(self.http_feed(server)))
    }

    pub fn releases(&self) -> Releases {
        Releases::new(&self.home)
    }

    pub fn state(&self) -> UpdateState {
        UpdateState::load(&self.home).unwrap()
    }

    /// Names of the entries of `releases/` that are not release directories or links (leftover staging etc.).
    pub fn staging_leftovers(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(rd) = std::fs::read_dir(self.home.join("releases")) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with(".staging-") || name.starts_with(".removing-") {
                    out.push(name);
                }
            }
        }
        out
    }

    /// Ids of the installed release directories.
    pub fn installed_ids(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(rd) = std::fs::read_dir(self.home.join("releases")) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if !name.starts_with('.') && name != "current" && name != "previous" {
                    out.push(name);
                }
            }
        }
        out.sort();
        out
    }
}

/// Which feed a scenario runs against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Http,
    File,
}

/// A world with an updater on a feed of the given kind (and the server, for HTTP), so a scenario can be run
/// unchanged against both.
pub struct Rig {
    pub world: World,
    pub updater: Updater,
    pub server: Option<TestServer>,
    pub kind: Kind,
}

impl Rig {
    pub async fn new(kind: Kind) -> Self {
        let world = World::new();
        let server = match kind {
            Kind::Http => Some(TestServer::start(&world.feed).await),
            Kind::File => None,
        };
        let updater = match &server {
            Some(server) => world.http_updater(server),
            None => world.file_updater(),
        };
        Self { world, updater, server, kind }
    }

    /// Make the feed deliver `rel` (a path under the feed root) with one byte changed: the server flips it on the
    /// way out, a file feed has it flipped on disk. Call again with [`Rig::unflip`] to undo.
    pub fn flip(&self, rel: &str) {
        match &self.server {
            Some(server) => server.rule(&format!("/{rel}"), Rule::Flip),
            None => flip_file(&self.world.feed.join(rel)),
        }
    }

    pub fn unflip(&self, rel: &str) {
        match &self.server {
            Some(server) => server.remove_rule(&format!("/{rel}")),
            None => flip_file(&self.world.feed.join(rel)),
        }
    }

    /// Artifact requests the server has seen (always 0 for a file feed).
    pub fn artifact_requests(&self) -> usize {
        self.server.as_ref().map_or(0, |s| s.artifact_hits().len())
    }
}

/// XOR one bit of the middle byte of a file (applying it twice restores the file).
pub fn flip_file(path: &Path) {
    let mut bytes = std::fs::read(path).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0x01;
    std::fs::write(path, bytes).unwrap();
}

/// Path of an artifact under the feed root.
pub fn feed_artifact(version: &str, path: &str) -> String {
    format!("{CHANNEL}/{PLATFORM}/files/{version}/{path}")
}

/// Collects `(artifact, done, total)` progress reports.
#[derive(Default)]
pub struct ProgressLog(pub Mutex<Vec<(String, u64, u64)>>);

impl ProgressLog {
    pub fn report(&self) -> impl Fn(&str, u64, u64) + Send + Sync + '_ {
        move |name, done, total| self.0.lock().unwrap().push((name.to_owned(), done, total))
    }

    pub fn entries(&self) -> Vec<(String, u64, u64)> {
        self.0.lock().unwrap().clone()
    }

    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for (n, _, _) in self.entries() {
            if !names.contains(&n) {
                names.push(n);
            }
        }
        names
    }
}

// ───────────────────────────────────── the server ─────────────────────────────────────

/// How the test server answers a particular request path instead of serving the file in the feed tree.
#[derive(Clone, Debug)]
pub enum Rule {
    /// The real file with one byte changed (right length, right headers).
    Flip,
    /// These bytes, as a normal 200.
    Body(Vec<u8>),
    /// The real file, but `Content-Length` says this many bytes.
    Length(u64),
    /// The real file followed by this many extra bytes, as a chunked body (no `Content-Length`).
    ChunkedPlus(usize),
    /// A chunked body that never ends.
    Endless,
    /// `Content-Length` of the real file, but only this many bytes are sent before the connection is closed.
    Cut(usize),
    /// The request is read and never answered.
    Hang,
    /// The real file with its true `Content-Length`, but one byte every this many milliseconds.
    Drip(u64),
    /// These bytes with `Content-Encoding: gzip` (the server transforms the body).
    Encoded(Vec<u8>),
    /// 302 to this `Location`.
    Redirect(String),
    /// This status with a short body.
    Status(u16),
    /// Wait this many milliseconds, then serve the real file.
    Delay(u64),
}

/// One request as the server saw it.
#[derive(Clone, Debug)]
pub struct Hit {
    pub method: String,
    pub path: String,
    /// Header names are lowercased.
    pub headers: Vec<(String, String)>,
}

impl Hit {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }
}

pub struct ServerState {
    root: PathBuf,
    rules: Mutex<HashMap<String, Rule>>,
    log: Mutex<Vec<Hit>>,
    /// Bytes the endless rule got into the socket.
    pub endless_sent: AtomicU64,
    /// Connections of the endless rule that ended (the client went away).
    pub endless_ended: AtomicU64,
}

/// A hand-rolled HTTP/1.1 server (one request per connection, `Connection: close`) serving a feed tree on
/// `127.0.0.1:0`. Dropping it stops it.
pub struct TestServer {
    pub addr: SocketAddr,
    pub state: Arc<ServerState>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl TestServer {
    pub async fn start(root: &Path) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(ServerState {
            root: root.to_path_buf(),
            rules: Mutex::new(HashMap::new()),
            log: Mutex::new(Vec::new()),
            endless_sent: AtomicU64::new(0),
            endless_ended: AtomicU64::new(0),
        });
        let st = Arc::clone(&state);
        let task = tokio::spawn(async move {
            // Dropping the set (when this task is aborted) aborts every connection.
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        if let Ok((sock, _)) = accepted {
                            connections.spawn(handle(Arc::clone(&st), sock));
                        }
                    }
                    Some(_) = connections.join_next() => {}
                }
            }
        });
        Self { addr, state, task }
    }

    pub fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.addr.port())
    }

    /// Answer requests for `path` (e.g. `/stable/macos-aarch64/release.json`) by `rule`.
    pub fn rule(&self, path: &str, rule: Rule) {
        self.state.rules.lock().unwrap().insert(path.to_owned(), rule);
    }

    pub fn clear_rules(&self) {
        self.state.rules.lock().unwrap().clear();
    }

    pub fn remove_rule(&self, path: &str) {
        self.state.rules.lock().unwrap().remove(path);
    }

    pub fn hits(&self) -> Vec<Hit> {
        self.state.log.lock().unwrap().clone()
    }

    /// Requests whose path contains `needle`.
    pub fn hits_for(&self, needle: &str) -> Vec<Hit> {
        self.hits().into_iter().filter(|h| h.path.contains(needle)).collect()
    }

    /// Requests for artifact files (`.../files/...`).
    pub fn artifact_hits(&self) -> Vec<Hit> {
        self.hits_for("/files/")
    }

    /// Wait (up to `secs`) until `n` requests containing `needle` have arrived.
    pub async fn wait_for_hits(&self, needle: &str, n: usize, secs: u64) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
        while tokio::time::Instant::now() < deadline {
            if self.hits_for(needle).len() >= n {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

async fn read_head(sock: &mut TcpStream) -> Option<Hit> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 1024];
    let end = loop {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(end) = find(&buf, b"\r\n\r\n") {
            break end;
        }
        if buf.len() > 16 * 1024 {
            return None;
        }
    };
    let text = String::from_utf8_lossy(&buf[..end]).into_owned();
    let mut lines = text.split("\r\n");
    let mut request = lines.next()?.split(' ');
    let method = request.next()?.to_owned();
    let path = request.next()?.to_owned();
    let headers = lines.filter_map(|l| l.split_once(':')).map(|(n, v)| (n.trim().to_ascii_lowercase(), v.trim().to_owned())).collect();
    Some(Hit { method, path, headers })
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        302 => "Found",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "Status",
    }
}

async fn send_head(sock: &mut TcpStream, status: u16, headers: &[(&str, String)]) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {status} {}\r\nConnection: close\r\n", reason(status));
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    sock.write_all(head.as_bytes()).await
}

async fn send_whole(sock: &mut TcpStream, status: u16, body: &[u8]) {
    if send_head(sock, status, &[("Content-Length", body.len().to_string())]).await.is_ok() {
        let _ = sock.write_all(body).await;
    }
    let _ = sock.shutdown().await;
}

async fn send_chunk(sock: &mut TcpStream, data: &[u8]) -> std::io::Result<()> {
    sock.write_all(format!("{:x}\r\n", data.len()).as_bytes()).await?;
    sock.write_all(data).await?;
    sock.write_all(b"\r\n").await
}

/// The file `request_path` names inside `root`, if it is a plain file (the server is for tests, but it
/// still refuses `..`).
async fn file_for(root: &Path, request_path: &str) -> Option<Vec<u8>> {
    let rel = request_path.split('?').next()?.trim_start_matches('/');
    if rel.split('/').any(|c| c == ".." || c.is_empty()) {
        return None;
    }
    tokio::fs::read(root.join(rel)).await.ok()
}

async fn handle(state: Arc<ServerState>, mut sock: TcpStream) {
    let Some(hit) = read_head(&mut sock).await else { return };
    state.log.lock().unwrap().push(hit.clone());
    let rule = state.rules.lock().unwrap().get(&hit.path).cloned();
    if hit.method != "GET" {
        send_whole(&mut sock, 500, b"GET only").await;
        return;
    }
    match rule {
        None => serve_file(&state, &mut sock, &hit.path, None).await,
        Some(Rule::Flip) => serve_file(&state, &mut sock, &hit.path, Some(Rule::Flip)).await,
        Some(Rule::Body(bytes)) => send_whole(&mut sock, 200, &bytes).await,
        Some(Rule::Length(len)) => {
            let body = file_for(&state.root, &hit.path).await.unwrap_or_default();
            if send_head(&mut sock, 200, &[("Content-Length", len.to_string())]).await.is_ok() {
                let _ = sock.write_all(&body).await;
            }
            let _ = sock.shutdown().await;
        }
        Some(Rule::ChunkedPlus(extra)) => {
            let body = file_for(&state.root, &hit.path).await.unwrap_or_default();
            if send_head(&mut sock, 200, &[("Transfer-Encoding", "chunked".into())]).await.is_ok() {
                let _ = send_chunk(&mut sock, &body).await;
                let _ = send_chunk(&mut sock, &vec![b'Z'; extra]).await;
                let _ = sock.write_all(b"0\r\n\r\n").await;
            }
            let _ = sock.shutdown().await;
        }
        Some(Rule::Endless) => {
            if send_head(&mut sock, 200, &[("Transfer-Encoding", "chunked".into())]).await.is_ok() {
                let block = vec![b'A'; 16 * 1024];
                while send_chunk(&mut sock, &block).await.is_ok() {
                    state.endless_sent.fetch_add(block.len() as u64, Ordering::Relaxed);
                }
            }
            state.endless_ended.fetch_add(1, Ordering::Relaxed);
        }
        Some(Rule::Cut(n)) => {
            let body = file_for(&state.root, &hit.path).await.unwrap_or_default();
            if send_head(&mut sock, 200, &[("Content-Length", body.len().to_string())]).await.is_ok() {
                let _ = sock.write_all(&body[..n.min(body.len())]).await;
            }
            let _ = sock.shutdown().await;
        }
        Some(Rule::Hang) => tokio::time::sleep(Duration::from_secs(3600)).await,
        Some(Rule::Drip(ms)) => {
            let body = file_for(&state.root, &hit.path).await.unwrap_or_default();
            if send_head(&mut sock, 200, &[("Content-Length", body.len().to_string())]).await.is_ok() {
                for byte in &body {
                    if sock.write_all(&[*byte]).await.is_err() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                }
            }
        }
        Some(Rule::Encoded(bytes)) => {
            if send_head(&mut sock, 200, &[("Content-Length", bytes.len().to_string()), ("Content-Encoding", "gzip".into())]).await.is_ok() {
                let _ = sock.write_all(&bytes).await;
            }
            let _ = sock.shutdown().await;
        }
        Some(Rule::Redirect(location)) => {
            let _ = send_head(&mut sock, 302, &[("Location", location), ("Content-Length", "0".into())]).await;
            let _ = sock.shutdown().await;
        }
        Some(Rule::Status(code)) => send_whole(&mut sock, code, b"nope").await,
        Some(Rule::Delay(ms)) => {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            serve_file(&state, &mut sock, &hit.path, None).await;
        }
    }
}

async fn serve_file(state: &ServerState, sock: &mut TcpStream, path: &str, rule: Option<Rule>) {
    match file_for(&state.root, path).await {
        Some(mut bytes) => {
            if matches!(rule, Some(Rule::Flip)) && !bytes.is_empty() {
                let mid = bytes.len() / 2;
                bytes[mid] ^= 0x01;
            }
            send_whole(sock, 200, &bytes).await;
        }
        None => send_whole(sock, 404, b"not found").await,
    }
}
