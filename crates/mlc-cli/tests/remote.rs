//! Projects on a hub (docs/specs/remotes.md): the real `mlc` in a shell, real daemons in this process, and a stand-in for
//! the hub's web server (tokens, signatures, passing on) with the real engine behind it.
//!
//! Everything lives in a temp dir, and sub-zero is a fake that says hello.

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Request as HttpRequest, State};
use axum::http::StatusCode;
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, LOCATION};
use axum::response::{IntoResponse, Response as HttpResponse};
use axum::{Json, Router};
use futures::StreamExt;
use mlc_daemon::{Daemon, DaemonConfig, DaemonHandle};
use mlc_protocol::*;
use mlc_vcs::{Changeset, ObjectKind, Repo};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::net::Ipv4Addr;
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

const SECRET: &str = "the secret between hub and engine";
const TOKEN: &str = "ann-and-bobs-token";
const ID: &str = "7f3c1a52-0d6e-4f7a-9c55-1be2a4c3d901";
const WAIT: Duration = Duration::from_secs(60);

// ───────────────────────────── a hub ─────────────────────────────

type Answer = Box<dyn Fn(&str) -> Option<HttpResponse> + Send>;

struct Hub {
    engine: String,
    http: reqwest::Client,
    /// Address of the only project.
    url: String,
    /// Every request: what for and with which token.
    seen: Mutex<Vec<(String, String)>>,
    signatures: Mutex<Vec<Value>>,
    /// What the last download was to leave out.
    have: Mutex<Vec<String>>,
    /// Answers instead of the engine, given what is asked for.
    lie: Mutex<Option<Answer>>,
}

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    url
}

impl Hub {
    async fn start(tmp: &TempDir) -> Arc<Hub> {
        let engine = mlc_engine::Engine::open(&tmp.path().join("engine"), SECRET).unwrap();
        let engine = format!("{}/repos/{ID}", serve(mlc_engine::router(engine)).await);
        let (http, slot) = (reqwest::Client::builder().no_proxy().build().unwrap(), Arc::new(OnceLock::<Arc<Hub>>::new()));
        let url = serve(Router::new().fallback(handle).with_state(slot.clone())).await + "/ann/app";
        let (seen, signatures, have, lie) = Default::default();
        let hub = Arc::new(Hub { engine, http, url, seen, signatures, have, lie });
        slot.set(hub.clone()).ok().unwrap();
        hub.project(reqwest::Method::PUT).await;
        hub
    }

    /// Create or delete the project.
    async fn project(&self, method: reqwest::Method) {
        assert!(self.http.request(method, &self.engine).bearer_auth(SECRET).send().await.unwrap().status().is_success());
    }

    fn lies(&self, answer: impl Fn(&str) -> Option<HttpResponse> + Send + 'static) { *self.lie.lock().unwrap() = Some(Box::new(answer)); }

    fn is_honest(&self) { *self.lie.lock().unwrap() = None; }

    fn origin(&self) -> &str { self.url.strip_suffix("/ann/app").unwrap() }

    /// Where its branches are.
    async fn heads(&self) -> HashMap<String, ChangesetId> {
        let refs = self.http.get(format!("{}/refs", self.engine)).bearer_auth(SECRET).send().await.unwrap();
        serde_json::from_value(refs.json::<Value>().await.unwrap()["branches"].take()).unwrap()
    }

    fn count(&self, op: &str) -> usize { self.seen.lock().unwrap().iter().filter(|(o, _)| o == op).count() }
}

fn refuse(status: StatusCode, message: &str) -> HttpResponse { (status, Json(json!({ "error": { "code": "x", "message": message } }))).into_response() }

async fn handle(State(hub): State<Arc<OnceLock<Arc<Hub>>>>, req: HttpRequest) -> HttpResponse {
    let hub = hub.get().unwrap().clone();
    let (parts, body) = req.into_parts();
    let token = parts.headers.get(AUTHORIZATION).map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
    let Some(op) = parts.uri.path().strip_prefix("/ann/app/vcs/") else { return refuse(StatusCode::NOT_FOUND, "no such project") };
    hub.seen.lock().unwrap().push((op.to_string(), token.clone()));
    // Before any refusal, as web servers do: who is still sending when the connection closes may miss the answer.
    let mut body = to_bytes(body, usize::MAX).await.unwrap();
    if let Some(answer) = hub.lie.lock().unwrap().as_ref().and_then(|lie| lie(op)) {
        return answer;
    }
    if token != format!("Bearer {TOKEN}") {
        return refuse(StatusCode::UNAUTHORIZED, "wrong or missing access token");
    }
    let mut signatures = vec![];
    if op == "push" {
        let push: Value = serde_json::from_slice(&body).unwrap();
        signatures = push["signatures"].as_array().unwrap().clone();
        body = json!({ "updates": push["updates"] }).to_string().into();
    } else if op == "fetch" {
        let have: Vec<String> = serde_json::from_value(serde_json::from_slice::<Value>(&body).unwrap()["have"].take()).unwrap();
        if have.len() > 10_000 || have.iter().collect::<HashSet<_>>().len() < have.len() {
            return refuse(StatusCode::BAD_REQUEST, "`have` is a list of at most 10,000 different ids");
        }
        *hub.have.lock().unwrap() = have;
    }
    let res = hub.http.request(parts.method, format!("{}/{op}", hub.engine)).bearer_auth(SECRET).body(body).send().await.unwrap();
    if res.status().is_success() {
        hub.signatures.lock().unwrap().extend(signatures);
    }
    (res.status(), [(CONTENT_TYPE, res.headers()[CONTENT_TYPE].clone())], Body::from_stream(res.bytes_stream())).into_response()
}

/// An answer that never ends, although nothing comes after `sent`.
fn unfinished(sent: Vec<Bytes>) -> HttpResponse {
    let sent = futures::stream::iter(sent).map(Ok::<_, std::io::Error>);
    Body::from_stream(sent.chain(futures::stream::pending())).into_response()
}

/// An answer that is complete when `go` says so.
fn later(go: &Arc<Notify>, answer: Value) -> HttpResponse {
    let go = go.clone();
    let answer = async move {
        go.notified().await;
        std::io::Result::Ok(answer.to_string())
    };
    Body::from_stream(futures::stream::once(answer)).into_response()
}

// ───────────────────────────── people ─────────────────────────────

/// Somebody with a daemon of their own, and a shell in their home folder.
struct User {
    name: &'static str,
    home: PathBuf,
    daemon: DaemonHandle,
}

fn fake_subzero(sock: PathBuf) {
    use mlc_protocol::subzero::*;
    let listener = tokio::net::UnixListener::bind(sock).unwrap();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut rd, mut wr) = s.into_split();
                while let Ok(Some(f)) = wire::read_frame::<_, SzClientFrame>(&mut rd).await {
                    let result = match f.request {
                        SzRequest::Hello { .. } => Ok(SzResponse::Hello { protocol_version: SUBZERO_PROTOCOL_VERSION, version: "fake".into(), build: None }),
                        _ => Ok(SzResponse::Ok),
                    };
                    if wire::write_frame(&mut wr, &SzServerFrame::Response { id: f.id, result }).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
}

/// What the daemons in this process find: nothing of the person who runs the tests.
fn environment() {
    static HOME: OnceLock<()> = OnceLock::new();
    HOME.get_or_init(|| {
        let home = tempfile::Builder::new().prefix("mlchub-home").tempdir().unwrap().keep();
        let shell = home.join("shell");
        program(&shell, "exec /bin/sh -c \"$2\"");
        // SAFETY: set once, before the first daemon starts; nothing here reads another value.
        unsafe {
            std::env::set_var("MLC_HOME", &home);
            std::env::set_var("MLC_SHELL_HOME", &home);
            std::env::set_var("SHELL", shell);
            std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
            // It takes nothing, and what goes to this machine must not go through it.
            std::env::set_var("http_proxy", "http://127.0.0.1:1");
        }
    });
}

fn program(path: &Path, script: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

impl User {
    async fn new(tmp: &TempDir, name: &'static str) -> User {
        environment();
        let home = tmp.path().join(name);
        std::fs::create_dir_all(&home).unwrap();
        fake_subzero(home.join("sz.sock"));
        let mut cfg = DaemonConfig::with_data_dir(home.join("h"));
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        (cfg.index_watch, cfg.sandbox, cfg.allow_network, cfg.subzero) = (false, false, false, false);
        cfg.claude_binary = Some(home.join("no-claude-here"));
        cfg.git_look = Duration::from_secs(3600); // the tests say when
        User { daemon: Daemon::start(cfg).await.unwrap(), home, name }
    }

    async fn signed_in(tmp: &TempDir, name: &'static str, hub: &Hub) -> User {
        let user = User::new(tmp, name).await;
        user.ask(Request::HubLogin { url: hub.url.clone(), token: TOKEN.into() }).await.unwrap();
        user
    }

    /// `program` with what `mlc` needs to find this user's daemon.
    fn command(&self, program: &str) -> Command {
        let mlc = Path::new(env!("CARGO_BIN_EXE_mlc")).parent().unwrap();
        // Programs that stand in for others are in `bin`, next to the homes.
        let path = format!("{}:{}:{}", self.home.with_file_name("bin").display(), mlc.display(), std::env::var("PATH").unwrap());
        let mut c = Command::new(program);
        c.current_dir(&self.home)
            .envs([("MLC_HOME", &self.home), ("MLC_SUBZERO_SOCKET", &self.home.join("sz.sock"))])
            .env("HOME", self.home.canonicalize().unwrap())
            .envs([("PATH", &*path), ("MLC_SUBZERO", "inproc"), ("MLC_NO_AUTOSTART", "1"), ("TERM", "xterm-256color")])
            .env("MLC_SOCKET", self.daemon.socket_path());
        for v in ["NO_COLOR", "CLICOLOR_FORCE"] {
            c.env_remove(v);
        }
        c
    }

    /// Type `line` into the shell. Returns the exit code and what is printed.
    async fn types(&self, line: &str) -> (i32, String) {
        let mut shell = self.command("/bin/sh");
        shell.args(["-c", &format!("exec 2>&1\n{line}")]).stdin(Stdio::null());
        let mut shell = tokio::process::Command::from(shell);
        let out = tokio::time::timeout(WAIT, shell.kill_on_drop(true).output()).await.expect("it ends").unwrap();
        (out.status.code().unwrap_or(-1), String::from_utf8(out.stdout).unwrap())
    }

    /// The same, and it works.
    #[track_caller]
    fn does(&self, line: &str) -> impl Future<Output = String> {
        let at = std::panic::Location::caller();
        async move {
            let (code, said) = self.types(line).await;
            assert_eq!(code, 0, "{at}: {line}: {said}");
            said
        }
    }

    /// The same, and it fails.
    #[track_caller]
    fn fails(&self, code: i32, line: &str) -> impl Future<Output = String> {
        let at = std::panic::Location::caller();
        async move {
            let (ended, said) = self.types(line).await;
            assert_eq!(ended, code, "{at}: {line}: {said}");
            said
        }
    }

    async fn ask(&self, req: Request) -> Result<Response, RpcError> { self.daemon.request(req).await }

    /// Make a project of a new folder with `files`.
    async fn project(&self, files: &[(&str, &str)]) -> Category {
        let root = self.home.join("project");
        write(&root, files);
        match self.ask(Request::CreateCategory { name: "app".into(), root }).await.unwrap() {
            Response::Category(c) => c,
            other => panic!("{other:?}"),
        }
    }

    async fn clone(&self, hub: &Hub, folder: &str) -> Result<Category, RpcError> {
        match self.ask(Request::CloneCategory { url: hub.url.clone(), root: self.home.join(folder) }).await? {
            Response::Category(c) => Ok(c),
            other => panic!("{other:?}"),
        }
    }

    async fn projects(&self) -> Vec<Category> {
        match self.ask(Request::ListCategories).await.unwrap() {
            Response::Categories(all) => all,
            other => panic!("{other:?}"),
        }
    }

    /// What the daemon remembers about the project on the hub.
    async fn remote(&self, c: &Category) -> Value {
        match self.ask(Request::GetSetting { key: format!("vcs.remote.{}", c.id) }).await.unwrap() {
            Response::Setting(remote) => remote.unwrap_or_default(),
            other => panic!("{other:?}"),
        }
    }

    /// The live repository of a project, to commit like an agent would.
    fn repo(&self, c: &Category) -> Repo { Repo::init_or_open(self.home.join("h/categories").join(c.id.to_string()).join("vcs")).unwrap() }

    /// Push the head of `branch`. How many changes were new to the hub?
    async fn push(&self, c: &Category, branch: &str, force: bool) -> Result<u32, RpcError> {
        let changeset = self.repo(c).head(branch).unwrap();
        let push = Request::Push { category: c.id, branch: branch.into(), changeset, force, signature: None };
        match self.ask(push).await? {
            Response::Pushed { new, changes, dropped, .. } if new == changeset && (force || !dropped) => Ok(changes),
            other => panic!("{other:?}"),
        }
    }

    /// Pull `branch`: how many changes came, and which files wait for a decision?
    async fn pull(&self, c: &Category, branch: &str) -> Result<(u32, Vec<String>), RpcError> {
        match self.ask(Request::Pull { category: c.id, branch: branch.into(), force: false }).await? {
            Response::Pulled { old, new, changes, dropped: 0, conflicts, merge } => {
                assert_eq!(self.repo(c).head(branch).unwrap(), new);
                assert!(merge.is_some() != conflicts.is_empty() && (merge.is_none() || old == new));
                self.folder_follows(c).await;
                Ok((changes, conflicts))
            }
            other => panic!("{other:?}"),
        }
    }

    /// Take the hub's `main`, whatever ours has: how many changes came, how many were dropped?
    async fn take(&self, c: &Category) -> (u32, u32) {
        match self.ask(Request::Pull { category: c.id, branch: "main".into(), force: true }).await.unwrap() {
            Response::Pulled { changes, dropped, conflicts, merge: None, .. } if conflicts.is_empty() => {
                self.folder_follows(c).await;
                (changes, dropped)
            }
            other => panic!("{other:?}"),
        }
    }

    /// Do what the daemon does by itself a moment later.
    async fn folder_follows(&self, c: &Category) {
        match self.ask(Request::SyncGit { category: c.id, follow: None }).await.unwrap() {
            Response::GitSynced(GitSync { waits: None, .. }) => {}
            other => panic!("{other:?}"),
        }
    }
}

fn write(root: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        std::fs::write(root.join(path), text).unwrap();
    }
}

fn commit(repo: &Repo, branch: &str, files: &[(&str, &str)]) -> ChangesetId {
    let files: Vec<_> = files.iter().map(|(p, c)| (p.to_string(), Some(c.as_bytes().to_vec()))).collect();
    repo.commit_files(branch, &files, Author::Human, "edit").unwrap().id
}

fn read(root: &Path, path: &str) -> String { std::fs::read_to_string(root.join(path)).unwrap_or_default() }

fn git(folder: &Path, line: &[&str]) -> String {
    let out = Command::new("git").args(["-c", "user.name=T", "-c", "user.email=t@t"]).args(line).current_dir(folder).output().unwrap();
    assert!(out.status.success(), "git {line:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim_end().into()
}

/// Let `task` work until something has happened, which it should not end before.
async fn until<T>(task: &JoinHandle<T>, happened: impl Fn() -> bool) {
    loop {
        let ended = task.is_finished();
        if happened() {
            return;
        }
        assert!(!ended, "it ended too early");
        tokio::task::yield_now().await;
    }
}

/// Ann pushes a project of hers with `files`, Bob clones it to `app`.
async fn ann_and_bob(tmp: &TempDir, hub: &Hub, files: &[(&str, &str)]) -> (User, Category, User, Category) {
    let (ann, bob) = (User::signed_in(tmp, "ann", hub).await, User::signed_in(tmp, "bob", hub).await);
    let a = ann.project(files).await;
    ann.ask(Request::Remote { category: a.id, url: Some(hub.url.clone()) }).await.unwrap();
    ann.push(&a, "main", false).await.unwrap();
    let b = bob.clone(hub, "app").await.unwrap();
    (ann, a, bob, b)
}

// ───────────────────────────── working together ─────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_people_work_on_one_project() {
    let tmp = tempfile::tempdir().unwrap();
    let hub = Hub::start(&tmp).await;
    let (ann, bob) = (User::signed_in(&tmp, "ann", &hub).await, User::signed_in(&tmp, "bob", &hub).await);

    // Ann connects a project she has and pushes it, Bob gets it.
    let a = ann.project(&[("src/lib.rs", "one\n"), ("README", "hi\n")]).await;
    let not_connected = ann.push(&a, "main", false).await.unwrap_err();
    assert!(not_connected.message.contains("not on a hub"), "{not_connected}");
    let set = ann.ask(Request::Remote { category: a.id, url: Some(format!("{}/pulls/3?tab=code#top", hub.url)) }).await;
    assert_eq!(set.unwrap(), Response::Remote(Some(hub.url.clone())));
    assert_eq!(ann.push(&a, "main", false).await.unwrap(), 1);
    let mut events = bob.daemon.subscribe();
    let b = bob.clone(&hub, "work/app").await.unwrap();
    assert_eq!((b.name.as_str(), &b.root), ("app", &bob.home.join("work/app").canonicalize().unwrap()));
    assert_eq!((read(&b.root, "src/lib.rs").as_str(), read(&b.root, "README").as_str()), ("one\n", "hi\n"));
    assert!(matches!(events.recv().await.unwrap(), Event::CategoryUpserted(c) if c.id == b.id));

    // A change travels alone and reaches Bob's folder, where he has a file of his own.
    let (ra, rb) = (ann.repo(&a), bob.repo(&b));
    write(&b.root, &[("notes", "Bob's\n")]);
    let two = commit(&ra, "main", &[("src/lib.rs", "two\n")]);
    assert_eq!(ann.push(&a, "main", false).await.unwrap(), 1);
    let objects = rb.store().len();
    let Response::Pulled { new, changes: 1, .. } = bob.ask(Request::Pull { category: b.id, branch: "main".into(), force: false }).await.unwrap() else { panic!() };
    assert_eq!((new, rb.store().len() - objects), (two, 5), "the file and its version, two directories and the change");
    bob.folder_follows(&b).await;
    assert_eq!((read(&b.root, "src/lib.rs").as_str(), read(&b.root, "notes").as_str()), ("two\n", "Bob's\n"));
    let committed = async { while !matches!(events.recv().await, Ok(Event::Committed { changeset, .. }) if changeset.id == two) {} };
    tokio::time::timeout(WAIT, committed).await.unwrap();
    assert_eq!(bob.pull(&b, "main").await.unwrap(), (0, vec![]));
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(event, Event::Committed { .. }), "nothing was new");
    }

    // Both go on. Whoever is second has to pull first, and gets a merge.
    commit(&ra, "main", &[("README", "from Ann\n")]);
    commit(&rb, "main", &[("src/lib.rs", "from Bob\n")]);
    ann.push(&a, "main", false).await.unwrap();
    let second = bob.push(&b, "main", false).await.unwrap_err();
    assert_eq!((second.code, second.message.contains("pull first")), (ErrorCode::Conflict, true), "{second}");
    assert_eq!(bob.pull(&b, "main").await.unwrap(), (1, vec![]));
    assert_eq!((read(&b.root, "src/lib.rs").as_str(), read(&b.root, "README").as_str()), ("from Bob\n", "from Ann\n"));
    assert_eq!(bob.push(&b, "main", false).await.unwrap(), 2);
    assert_eq!(ann.pull(&a, "main").await.unwrap(), (2, vec![]));
    assert_eq!(ra.head("main").unwrap(), rb.head("main").unwrap());
    assert_eq!(read(&a.root, "README"), "hi\n", "a folder without git is left alone");

    // The same line on both sides waits for Bob, like every other merge.
    commit(&ra, "main", &[("README", "Ann again\n")]);
    commit(&rb, "main", &[("README", "Bob again\n")]);
    ann.push(&a, "main", false).await.unwrap();
    assert_eq!(bob.pull(&b, "main").await.unwrap(), (1, vec!["README".to_string()]));
    assert_eq!(read(&b.root, "README"), "Bob again\n");
    bob.does("mlc merge hub/main --project app --current README --continue").await;
    assert_eq!(bob.pull(&b, "main").await.unwrap(), (0, vec![]));

    // Ann wants none of that: with --force the hub drops it. Nothing has to be sent for that, although she does not know
    // the changes the hub has now.
    bob.push(&b, "main", false).await.unwrap();
    let (ours, theirs) = (ra.head("main").unwrap(), rb.head("main").unwrap());
    assert_eq!(ann.push(&a, "main", false).await.unwrap_err().code, ErrorCode::Conflict);
    let uploads = hub.count("objects");
    let push = Request::Push { category: a.id, branch: "main".into(), changeset: ours, force: true, signature: None };
    assert_eq!(ann.ask(push).await.unwrap(), Response::Pushed { old: theirs, new: ours, changes: 0, dropped: true, unverified: false });
    assert_eq!(hub.count("objects"), uploads);
    assert_eq!(ann.pull(&a, "main").await.unwrap(), (0, vec![]));
    assert_eq!(ra.head("main").unwrap(), ours);
    // Bob has all of it, and what she dropped. He wants none of that either.
    assert_eq!(bob.pull(&b, "main").await.unwrap_err().code, ErrorCode::Dropped);
    assert_eq!(bob.take(&b).await, (0, 2));
    assert_eq!((rb.head("main").unwrap(), read(&b.root, "README").as_str()), (ours, "Ann again\n"));

    // Another branch, while the hub's main has moved on. Nothing is sent twice.
    ra.create_branch("topic", "main", None).unwrap();
    let topic = commit(&ra, "topic", &[("t", "t\n")]);
    commit(&rb, "main", &[("elsewhere", "x\n")]);
    bob.push(&b, "main", false).await.unwrap();
    assert_eq!(ann.push(&a, "topic", false).await.unwrap(), 1);
    let uploads = hub.count("objects");
    assert_eq!(ann.push(&a, "topic", false).await.unwrap(), 0);
    assert_eq!(hub.count("objects"), uploads);
    assert_eq!(bob.pull(&b, "topic").await.unwrap(), (1, vec![]));
    assert_eq!((rb.head("topic").unwrap(), rb.head("hub/topic").unwrap()), (topic, topic));
    assert_eq!(read(&b.root, "t"), "", "the folder has main");
    assert_eq!(bob.pull(&b, "nope").await.unwrap_err().code, ErrorCode::NotFound);

    // Disconnected and deleted projects leave no setting behind.
    assert_eq!(ann.ask(Request::Remote { category: a.id, url: Some(String::new()) }).await.unwrap(), Response::Remote(None));
    bob.ask(Request::DeleteCategory { id: b.id }).await.unwrap();
    assert_eq!((ann.remote(&a).await, bob.remote(&b).await), (Value::Null, Value::Null));
    assert_eq!(read(&b.root, "notes"), "Bob's\n");
}

/// The folder of a clone is a git repository. What Bob commits there gets to the hub, what is on the hub gets there, and
/// what he has not committed is his.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_goes_along() {
    let tmp = tempfile::tempdir().unwrap();
    let hub = Hub::start(&tmp).await;
    let (ann, a, bob, b) = ann_and_bob(&tmp, &hub, &[("README", "hi\n"), ("run", "one\n")]).await;
    let (ra, rb, app) = (ann.repo(&a), bob.repo(&b), &*b.root);
    assert_eq!((git(app, &["branch", "--show-current"]), git(app, &["status", "--porcelain"])), ("main".into(), String::new()));
    assert_eq!(git(app, &["log", "--format=%s"]), "Import app\nAn empty project");

    // In his folder he need not say which project he means.
    write(app, &[("README", "Bob's\n"), ("src/new", "Bob's\n")]);
    git(app, &["add", "-A"]);
    git(app, &["commit", "-qm", "Bob's words"]);
    assert!(bob.does("cd app/src && mlc vcs push").await.starts_with("pushed main → "));
    assert_eq!(ann.pull(&a, "main").await.unwrap(), (1, vec![]));
    assert_eq!(ra.read_file(&ra.head("main").unwrap(), "src/new").unwrap(), b"Bob's\n");
    assert_eq!(ra.log("main", 1).unwrap()[0].message, "Bob's words");

    commit(&ra, "main", &[("run", "Ann's\n")]);
    ann.push(&a, "main", false).await.unwrap();
    let said = bob.does("cd app && mlc vcs pull").await;
    assert!(said.contains("It is in your git branch main, too."), "{said}");
    assert_eq!((read(app, "run"), git(app, &["status", "--porcelain"])), ("Ann's\n".into(), String::new()));

    // He is typing in a file that Ann changes. He is told, and goes on when he likes.
    write(app, &[("run", "Bob is typing\n")]);
    commit(&ra, "main", &[("run", "Ann was faster\n")]);
    ann.push(&a, "main", false).await.unwrap();
    let said = bob.does("mlc vcs pull app").await;
    assert!(said.contains("because of files you have not committed: `run`"), "{said}");
    assert_eq!(read(app, "run"), "Bob is typing\n");
    // Nor does he lose it when he takes the hub's version.
    let ours = commit(&rb, "main", &[("bob", "1\n")]);
    let said = bob.fails(1, "mlc vcs pull app --force").await;
    assert!(said.contains("files that you have not committed are in the way: `run`"), "{said}");
    assert_eq!((rb.head("main").unwrap(), read(app, "run").as_str()), (ours, "Bob is typing\n"));

    // Now both have changed the same line. Nothing moves until he has decided.
    git(app, &["commit", "-qam", "typed"]);
    let typed = git(app, &["rev-parse", "HEAD"]);
    let waits = bob.fails(2, "mlc vcs sync app").await;
    assert!(waits.contains("changed the same lines in `run`"), "{waits}");
    // With --force there is nothing to decide. All that he had is in git still, and none of it comes back.
    bob.does("mlc vcs pull app --force").await;
    assert_eq!(rb.head("main").unwrap(), ra.head("main").unwrap());
    assert_eq!((read(app, "run"), app.join("bob").exists(), git(app, &["status", "--porcelain"])), ("Ann was faster\n".into(), false, String::new()));
    git(app, &["merge-base", "--is-ancestor", &typed, "main"]);
    bob.does("mlc vcs sync app").await;
    assert_eq!(rb.head("main").unwrap(), ra.head("main").unwrap());
    assert!(rb.pending_merges().unwrap().is_empty());
    assert!(bob.does("mlc vcs push app").await.contains("nothing to push"));

    // A clone in a folder that is there already, and one that nobody has pushed to.
    std::fs::create_dir(bob.home.join("there")).unwrap();
    bob.does(&format!("mlc cat clone {} there", hub.url)).await;
    assert_eq!(read(&bob.home, "there/run"), "Ann was faster\n");
}

/// Bob has never pulled `main` while the password was there. But it came with a branch, and when he pulled that, `main` had
/// it, too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_was_dropped_does_not_come_back_with_another_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let hub = Hub::start(&tmp).await;
    let (ann, a, bob, b) = ann_and_bob(&tmp, &hub, &[("README", "hi\n")]).await;
    let (ra, rb) = (ann.repo(&a), bob.repo(&b));
    let start = ra.head("main").unwrap();
    let password = commit(&ra, "main", &[("password", "secret\n")]);
    ra.create_branch("topic", "main", None).unwrap();
    commit(&ra, "topic", &[("t", "t\n")]);
    // First only the branch: then `main` never had it, and that Bob merges it is up to him.
    ann.push(&a, "topic", false).await.unwrap();
    bob.pull(&b, "topic").await.unwrap();
    assert_eq!(bob.remote(&b).await["seen"]["main"], json!([start]));
    ann.push(&a, "main", false).await.unwrap();
    // He gets nothing new now, but learns where `main` is. A push tells him, too.
    for push in [false, true] {
        if push {
            commit(&rb, "topic", &[("bob", "1\n")]);
            bob.push(&b, "topic", false).await.unwrap();
        } else {
            bob.pull(&b, "topic").await.unwrap();
        }
        assert_eq!(bob.remote(&b).await["seen"]["main"], json!([password]));
        rb.merge("topic", "main").unwrap();
        ra.reset_branch("main", start).unwrap();
        ann.push(&a, "main", true).await.unwrap();
        for refused in [bob.pull(&b, "main").await.unwrap_err(), bob.push(&b, "main", false).await.unwrap_err()] {
            assert_eq!(refused.code, ErrorCode::Dropped, "{refused}");
        }
        assert_eq!(hub.heads().await["main"], start);
        // Again from the beginning, for the push.
        bob.ask(Request::Remote { category: b.id, url: Some(String::new()) }).await.unwrap();
        bob.ask(Request::Remote { category: b.id, url: Some(hub.url.clone()) }).await.unwrap();
        rb.reset_branch("main", start).unwrap();
        ra.reset_branch("main", password).unwrap();
        ann.push(&a, "main", true).await.unwrap();
    }
}

/// Ann pushed a password and took it back with `push --force`. Whoever had pulled it must not put it there again without
/// knowing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_was_dropped_on_the_hub_does_not_come_back() {
    let tmp = tempfile::tempdir().unwrap();
    let hub = Hub::start(&tmp).await;
    let (ann, a, bob, b) = ann_and_bob(&tmp, &hub, &[("README", "hi\n")]).await;
    let (ra, rb) = (ann.repo(&a), bob.repo(&b));
    let start = ra.head("main").unwrap();
    let password = commit(&ra, "main", &[("password", "secret\n")]);
    let more = commit(&ra, "main", &[("README", "more\n")]);
    ann.push(&a, "main", false).await.unwrap();
    bob.pull(&b, "main").await.unwrap();
    let cat = User::signed_in(&tmp, "cat", &hub).await;
    let c = cat.clone(&hub, "app").await.unwrap();
    write(&b.root, &[("notes", "Bob's\n")]);
    rb.create_branch("agent", &password.to_string(), None).unwrap();
    commit(&rb, "agent", &[("work", "done\n")]);
    let is_told = |e: RpcError, dropped: ChangesetId| {
        assert_eq!(e.code, ErrorCode::Dropped);
        for says in ["the hub dropped changes of `main`", &dropped.short(), "Yours was not changed"] {
            assert!(e.message.contains(says), "{says}: {e}");
        }
    };

    // The hub has nothing now that Bob has not, so his push would look harmless. He is told every time, also after he got
    // another branch.
    ra.reset_branch("main", start).unwrap();
    ann.push(&a, "main", true).await.unwrap();
    ra.create_branch("topic", "main", None).unwrap();
    commit(&ra, "topic", &[("t", "t\n")]);
    ann.push(&a, "topic", false).await.unwrap();
    let bobs = rb.head("main").unwrap();
    for _ in 0..2 {
        is_told(bob.push(&b, "main", false).await.unwrap_err(), more);
        is_told(bob.pull(&b, "main").await.unwrap_err(), more);
        assert_eq!((rb.head("main").unwrap(), read(&b.root, "password").as_str()), (bobs, "secret\n"));
        bob.pull(&b, "topic").await.unwrap();
    }
    // Cat had only cloned it.
    is_told(cat.push(&c, "main", false).await.unwrap_err(), more);
    is_told(cat.pull(&c, "main").await.unwrap_err(), more);
    // The project may move, so another address of the same project is no way out by accident.
    let moved = hub.url.replace("127.0.0.1", "localhost");
    cat.ask(Request::HubLogin { url: moved.clone(), token: TOKEN.into() }).await.unwrap();
    cat.ask(Request::Remote { category: c.id, url: Some(moved) }).await.unwrap();
    is_told(cat.push(&c, "main", false).await.unwrap_err(), more);

    // The same when both have gone on. Bob takes the hub's version, which he need not download twice: his is gone, but no
    // file of his own.
    commit(&ra, "main", &[("README", "Ann's\n")]);
    ann.push(&a, "main", false).await.unwrap();
    commit(&rb, "main", &[("bob", "1\n")]);
    is_told(bob.pull(&b, "main").await.unwrap_err(), more);
    let downloads = hub.count("fetch");
    assert_eq!((bob.take(&b).await, hub.count("fetch")), ((1, 3), downloads));
    assert_eq!(rb.head("main").unwrap(), ra.head("main").unwrap());
    assert_eq!(["README", "notes", "password", "bob"].map(|file| read(&b.root, file)), ["Ann's\n", "Bob's\n", "", ""]);

    // His agent has begun before that, so its branch still has the password.
    rb.merge("agent", "main").unwrap();
    is_told(bob.push(&b, "main", false).await.unwrap_err(), password);
    is_told(bob.pull(&b, "main").await.unwrap_err(), password);
    assert_eq!(bob.take(&b).await, (0, 3));
    assert_eq!(rb.head("main").unwrap(), ra.head("main").unwrap());

    // Everything else is as usual.
    let good = commit(&rb, "main", &[("bob", "2\n")]);
    assert_eq!(bob.push(&b, "main", false).await.unwrap(), 1);
    assert_eq!(ann.pull(&a, "main").await.unwrap(), (1, vec![]));
    assert!(ra.read_file(&good, "password").is_err());

    // The other way out: Bob drops too much, and Ann puts hers back.
    rb.reset_branch("main", start).unwrap();
    bob.push(&b, "main", true).await.unwrap();
    is_told(ann.pull(&a, "main").await.unwrap_err(), good);
    ann.push(&a, "main", true).await.unwrap();
    assert_eq!(bob.pull(&b, "main").await.unwrap(), (2, vec![]));
    assert_eq!(rb.head("main").unwrap(), good);
}

/// Whoever types what a refusal says gets just that, and nothing else is dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_ways_out_are_whole_commands() {
    let tmp = tempfile::tempdir().unwrap();
    let hub = Hub::start(&tmp).await;
    let (ann, a, bob, b) = ann_and_bob(&tmp, &hub, &[("README", "hi\n")]).await;
    let (ra, rb) = (ann.repo(&a), bob.repo(&b));
    let (start, topic) = (ra.head("main").unwrap(), "bob's/$topic");
    ra.create_branch(topic, "main", None).unwrap();
    let draft = commit(&ra, topic, &[("draft", "1\n")]);
    ann.push(&a, topic, false).await.unwrap();
    bob.pull(&b, topic).await.unwrap();
    ra.reset_branch(topic, start).unwrap();
    // Both have work on main that the other one does not know.
    let anns = commit(&ra, "main", &[("ann", "1\n")]);
    ann.push(&a, "main", false).await.unwrap();
    let bobs = commit(&rb, "main", &[("bob", "1\n")]);

    bob.does("mlc cat rename app 'my app'").await;
    for (tried, way, at) in [("pull", "Take", start), ("push", "Put", draft)] {
        ann.push(&a, topic, true).await.unwrap();
        rb.reset_branch(topic, draft).unwrap();
        let refused = bob.fails(1, &format!("mlc vcs {tried} 'my app' -b \"bob's/\\$topic\"")).await;
        let command = refused.lines().find(|line| line.starts_with(way)).and_then(|line| line.split_once(": ")).expect(&refused).1;
        bob.does(command).await;
        assert_eq!((rb.head(topic).unwrap(), rb.head("main").unwrap()), (at, bobs), "Bob after {command}");
        assert_eq!(hub.heads().await, [(topic.into(), at), ("main".into(), anns)].into(), "the hub after {command}");
    }
}

/// People copy addresses from the page they are looking at.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_of_a_project_leads_to_the_project() {
    let tmp = tempfile::tempdir().unwrap();
    let hub = Hub::start(&tmp).await;
    let ann = User::signed_in(&tmp, "ann", &hub).await;
    for (i, page) in ["", "/", "/pulls/3", "/tree/main/src?tab=code#L1"].iter().enumerate() {
        let request = Request::CloneCategory { url: format!("{}{page}", hub.url), root: ann.home.join(i.to_string()) };
        let Response::Category(c) = ann.ask(request).await.unwrap() else { panic!() };
        assert_eq!((c.name.as_str(), &ann.remote(&c).await["url"]), ("app", &json!(hub.url)), "{page}");
    }
}

/// The website takes at most 10,000 ids, each once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pull_does_not_name_too_much_of_what_is_known() {
    let tmp = tempfile::tempdir().unwrap();
    let hub = Hub::start(&tmp).await;
    let (ann, a, bob, b) = ann_and_bob(&tmp, &hub, &[("README", "hi\n")]).await;
    let rb = bob.repo(&b);
    let main = rb.head("main").unwrap();
    // As if Bob had pulled that many branches. Some of them are at the same change.
    let other = |i: u32| {
        let changeset = Changeset { message: format!("{}", i / 2), ..(*rb.load_changeset(&main).unwrap()).clone() };
        rb.store().put(ObjectKind::Changeset, &changeset.encode()).unwrap().into()
    };
    let mut seen: HashMap<String, [ChangesetId; 1]> = (0..20_100).map(|i| (format!("b{i}"), [other(i)])).collect();
    seen.extend([("main".into(), [main]), ("same".into(), [main])]);
    let value = json!({ "url": hub.url, "seen": seen });
    bob.ask(Request::SetSetting { key: format!("vcs.remote.{}", b.id), value }).await.unwrap();

    commit(&ann.repo(&a), "main", &[("README", "two\n")]);
    ann.push(&a, "main", false).await.unwrap();
    assert_eq!(bob.pull(&b, "main").await.unwrap(), (1, vec![]));
    let have = hub.have.lock().unwrap();
    assert_eq!((have.len(), &have[0]), (10_000, &main.to_string()));
}

/// From the moment at which the branch moves a pull runs to its end, also if its client is gone by then. Until that is done
/// nobody else gets to talk to the hub about this project. There is only one thread here, so the client leaves in that very
/// moment.
#[tokio::test]
async fn a_pull_runs_to_its_end_without_its_client() {
    let tmp = tempfile::tempdir().unwrap();
    let hub = Hub::start(&tmp).await;
    let (ann, a, bob, b) = ann_and_bob(&tmp, &hub, &[("README", "hi\n")]).await;
    let (ra, rb) = (ann.repo(&a), bob.repo(&b));
    commit(&rb, "main", &[("bob", "1\n")]);
    for round in 0..5 {
        for i in 0..100 {
            commit(&ra, "main", &[("ann", &format!("{round}/{i}\n"))]);
        }
        ann.push(&a, "main", false).await.unwrap();
        let (before, theirs) = (rb.head("main").unwrap(), ra.head("main").unwrap());
        let mut events = bob.daemon.subscribe();
        let (daemon, request) = (bob.daemon.clone(), Request::Pull { category: b.id, branch: "main".into(), force: false });
        let client = tokio::spawn(async move { daemon.request(request).await });
        until(&client, || rb.head("hub/main").unwrap() == theirs).await;
        client.abort();
        assert!(client.await.unwrap_err().is_cancelled());

        bob.ask(Request::Remote { category: b.id, url: Some(hub.url.clone()) }).await.unwrap();
        let new = rb.head("main").unwrap();
        assert_ne!(new, before);
        assert!(matches!(events.try_recv(), Ok(Event::Committed { changeset, .. }) if changeset.id == new), "the event");
        assert_eq!(bob.remote(&b).await["seen"]["main"], json!([theirs]), "what we know about the hub");
        bob.folder_follows(&b).await;
        assert_eq!(read(&b.root, "ann"), format!("{round}/99\n"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_project_and_one_that_was_reset() {
    let tmp = tempfile::tempdir().unwrap();
    let hub = Hub::start(&tmp).await;
    let bob = User::signed_in(&tmp, "bob", &hub).await;
    let b = bob.clone(&hub, "app").await.unwrap();
    assert_eq!(git(&b.root, &["log", "--format=%s"]), "An empty project");
    let nothing = bob.pull(&b, "main").await.unwrap_err();
    assert_eq!((nothing.code, nothing.message.contains("is empty")), (ErrorCode::NotFound, true), "{nothing}");
    // The first thing in it can come from git.
    write(&b.root, &[("a", "1\n")]);
    git(&b.root, &["add", "a"]);
    git(&b.root, &["commit", "-qm", "first"]);
    bob.folder_follows(&b).await;
    let repo = bob.repo(&b);
    let first = repo.head("main").unwrap();
    assert_eq!(bob.push(&b, "main", false).await.unwrap(), 1);
    assert_eq!(bob.pull(&b, "main").await.unwrap(), (0, vec![]));

    // The hub lost everything and got something else. Did somebody want that? We can't know.
    let ann = User::signed_in(&tmp, "ann", &hub).await;
    let a = ann.project(&[("b", "2\n")]).await;
    hub.project(reqwest::Method::DELETE).await;
    hub.project(reqwest::Method::PUT).await;
    ann.ask(Request::Remote { category: a.id, url: Some(hub.url.clone()) }).await.unwrap();
    ann.push(&a, "main", false).await.unwrap();
    assert_eq!(bob.push(&b, "main", false).await.unwrap_err().code, ErrorCode::Conflict);
    assert_eq!(bob.pull(&b, "main").await.unwrap_err().code, ErrorCode::Dropped);
    // Connected anew, it is a hub like any other: the two are merged.
    for url in ["", &hub.url] {
        bob.ask(Request::Remote { category: b.id, url: Some(url.into()) }).await.unwrap();
    }
    assert_eq!(bob.pull(&b, "main").await.unwrap(), (1, vec![]));
    assert_eq!((read(&b.root, "a").as_str(), read(&b.root, "b").as_str()), ("1\n", "2\n"));
    assert_eq!(bob.push(&b, "main", false).await.unwrap(), 2);
    ann.pull(&a, "main").await.unwrap();
    assert_eq!(ann.repo(&a).read_file(&first, "a").unwrap(), b"1\n");

    // The same for a push: all three changes and the merge go up again.
    hub.project(reqwest::Method::DELETE).await;
    hub.project(reqwest::Method::PUT).await;
    let uploads = hub.count("objects");
    commit(&repo, "main", &[("a", "3\n")]);
    assert_eq!(bob.push(&b, "main", false).await.unwrap(), 4);
    assert_eq!(hub.count("objects") - uploads, 2);
    assert_eq!(ann.pull(&a, "main").await.unwrap(), (1, vec![]));
}

// ───────────────────────────── when something is wrong ─────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_goes_to_its_hub_and_nowhere_else() {
    let tmp = tempfile::tempdir().unwrap();
    let hub = Hub::start(&tmp).await;
    let ann = User::new(&tmp, "ann").await;
    let login = async |url: &str, token: &str| ann.ask(Request::HubLogin { url: url.into(), token: token.into() }).await;
    let origin = hub.origin();

    // One that was given for https does not go out over http.
    login(&origin.replace("http:", "https:"), TOKEN).await.unwrap();
    assert_eq!(ann.clone(&hub, "x").await.unwrap_err().code, ErrorCode::Unauthorized);
    // Without one, or with a wrong one, the hub's answer comes with what to do about it.
    for token in ["", "wrong"] {
        login(origin, token).await.unwrap();
        let e = ann.clone(&hub, "x").await.unwrap_err();
        assert_eq!(e.code, ErrorCode::Unauthorized);
        assert_eq!(e.message, format!("wrong or missing access token (sign in: `mlc login {origin}`)"));
    }
    login(origin, &format!("  {TOKEN}\n")).await.unwrap();
    assert_eq!(hub.seen.lock().unwrap().iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(), ["", "", "Bearer wrong"]);
    let c = ann.clone(&hub, "x").await.unwrap();

    // It can't be read back, and it isn't listed as a provider.
    let remote = ann.remote(&c).await;
    assert_eq!(remote["url"], hub.url);
    let status = format!("{:?}", ann.ask(Request::AuthStatus).await.unwrap());
    assert!(!format!("{remote}{status}").contains(TOKEN) && !status.contains("hub:"), "{status}");

    // A hub that sends us somewhere else does not get it there.
    let other = tempfile::tempdir().unwrap();
    let elsewhere = Hub::start(&other).await;
    let target = format!("{}/vcs/refs", elsewhere.url);
    hub.lies(move |_| Some((StatusCode::TEMPORARY_REDIRECT, [(LOCATION, target.clone())]).into_response()));
    let e = ann.pull(&c, "main").await.unwrap_err();
    assert!(e.message.contains(&format!("the project has moved to {}", elsewhere.url)), "{e}");
    // Another hub on the same machine is another hub.
    let e = ann.clone(&elsewhere, "y").await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Unauthorized);
    assert_eq!(elsewhere.seen.lock().unwrap().as_slice(), [("refs".to_string(), String::new())]);

    for url in ["http://localhost:3000", "http://127.0.0.2:3000", "http://[::1]:3000", "https://example.com"] {
        login(url, TOKEN).await.unwrap();
    }
    for url in ["http://example.com/a/b", "http://10.0.0.1/a/b", "http://[::2]/a/b", "http://localhost.example.com/a/b", "ftp://localhost/a/b", "example.com/a/b", "file:///a/b", ""] {
        let e = login(url, TOKEN).await.unwrap_err();
        assert!(e.code == ErrorCode::BadRequest && e.message.contains("https://"), "{url}: {e}");
        assert!(ann.ask(Request::CloneCategory { url: url.into(), root: ann.home.join("z") }).await.is_err(), "{url}");
    }
    let e = login("https://ann:hunter2@example.com", TOKEN).await.unwrap_err();
    assert!(e.message.contains("mlc login") && !e.message.contains("hunter2"), "{e}");
    assert!(login("https://example.com", "two\nlines").await.is_err());
    assert!(ann.ask(Request::Remote { category: c.id, url: Some("https://example.com/only".into()) }).await.is_err());
}

/// A token is typed or pasted where nobody can read it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_is_not_shown() {
    let tmp = tempfile::tempdir().unwrap();
    let hub = Hub::start(&tmp).await;
    let ann = User::new(&tmp, "ann").await;
    for (keys, code) in [(format!("{TOKEN}xy\x7f\x7f\r"), 0), (format!("{TOKEN}\x03"), 1), ("\r".into(), 1)] {
        ann.ask(Request::HubLogin { url: hub.url.clone(), token: String::new() }).await.unwrap();
        let mut command = ann.command(env!("CARGO_BIN_EXE_mlc"));
        command.args(["login", &hub.url]);
        let (ended, screen) = tokio::task::spawn_blocking(move || at_a_terminal(command, "Access token for", &keys)).await.unwrap();
        assert_eq!(ended, code, "{screen}");
        // The address has her name in it, too.
        assert!(!screen.replace(&hub.url, "").contains(&TOKEN[..3]), "{screen}");
        assert_eq!(ann.clone(&hub, &format!("app{code}")).await.is_ok(), code == 0);
    }
    // From a script it is read, too. None at all is a mistake there, not a way to sign out.
    assert!(ann.fails(1, &format!("mlc login {}", hub.url)).await.contains("no access token given"));
    ann.does(&format!("echo {TOKEN} | mlc login {}", hub.url)).await;
    ann.clone(&hub, "piped").await.unwrap();
}

/// Run `command` at a terminal of its own, where `keys` are typed when it has asked. Returns its exit code and the screen.
fn at_a_terminal(mut command: Command, asks: &str, keys: &str) -> (i32, String) {
    let (mut ours, mut theirs) = (0, 0);
    // SAFETY: openpty fills both numbers when it returns 0, and they belong to nobody else.
    let (mut ours, theirs) = unsafe {
        use std::ptr::null_mut;
        assert_eq!(libc::openpty(&mut ours, &mut theirs, null_mut(), null_mut(), null_mut()), 0);
        (File::from_raw_fd(ours), OwnedFd::from_raw_fd(theirs))
    };
    command.stdin(theirs.try_clone().unwrap()).stdout(theirs.try_clone().unwrap()).stderr(theirs);
    let mut child = command.spawn().unwrap();
    drop(command); // our copies of its side, or the end is never seen
    let (mut screen, mut keys) = (String::new(), Some(keys));
    let mut piece = [0; 4096];
    while let Ok(n @ 1..) = ours.read(&mut piece) {
        screen.push_str(&String::from_utf8_lossy(&piece[..n]));
        if screen.contains(asks)
            && let Some(keys) = keys.take()
        {
            ours.write_all(keys.as_bytes()).unwrap();
        }
    }
    (child.wait().unwrap().code().unwrap_or(-1), screen)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_that_lies_changes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let hub = Hub::start(&tmp).await;
    let ann = User::signed_in(&tmp, "ann", &hub).await;
    let c = ann.project(&[("f", "mine\n")]).await;
    ann.ask(Request::Remote { category: c.id, url: Some(hub.url.clone()) }).await.unwrap();
    let head = ann.repo(&c).head("main").unwrap();

    let refs = |id: String| Json(json!({ "branches": { "main": id } })).into_response();
    let lies: Vec<(&str, Answer, &str)> = vec![
        ("no hub at all", Box::new(|_| Some("<html>hello</html>".into_response())), "no Malachite project at"),
        ("an endless answer", Box::new(|_| Some(Body::from_stream(futures::stream::repeat_with(|| Ok::<_, std::io::Error>("x".repeat(1 << 16)))).into_response())), "too long. Nothing was changed"),
        ("an id that is none", Box::new(move |_| Some(refs("../../etc".into()))), "no Malachite project at"),
        ("the id that means nothing", Box::new(move |_| Some(refs("0".repeat(64)))), "is empty"),
        ("history it does not have", Box::new(move |op| (op == "refs").then(|| refs("7".repeat(64)))), "Nothing was changed"),
        (
            "a broken transfer",
            Box::new(move |op| Some(if op == "refs" { refs("7".repeat(64)) } else { "MLCPACK1junk".into_response() })),
            "what the hub sent cannot be used, so nothing was changed: the transfer broke off",
        ),
        (
            "a transfer without what was asked for",
            Box::new(move |op| Some(if op == "refs" { refs("7".repeat(64)) } else { b"MLCPACK1\0\0\0\0\0\0\0\0".into_response() })),
            "what the hub sent cannot be used, so nothing was changed: changeset 777777777777 is missing",
        ),
        ("a long message", Box::new(|_| Some(refuse(StatusCode::FORBIDDEN, &"no way ".repeat(1000)))), "no way"),
        ("a status only", Box::new(|_| Some(StatusCode::BAD_GATEWAY.into_response())), "502 Bad Gateway). Nothing was changed"),
    ];
    for (i, (what, lie, says)) in lies.into_iter().enumerate() {
        hub.lies(lie);
        let e = ann.pull(&c, "main").await.unwrap_err();
        assert!(e.message.contains(says), "{what}: {e}");
        assert!(e.message.len() <= 500, "{what}: {e:?}");
        assert_eq!(ann.repo(&c).head("main").unwrap(), head, "{what}");
        assert!(!ann.repo(&c).has_branch("hub/main"), "{what}");
        let clone = ann.clone(&hub, &format!("copy{i}")).await;
        assert!(clone.map_or_else(|e| e.message.contains(says), |_| what == "the id that means nothing"), "a clone: {what}");
    }
}

/// Neither half a change from the hub nor a problem with our own disk is for ever, and nobody is blamed for the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pull_that_failed_can_be_tried_again() {
    let tmp = tempfile::tempdir().unwrap();
    let hub = Hub::start(&tmp).await;
    let (ann, a, bob, b) = ann_and_bob(&tmp, &hub, &[("README", "hi\n")]).await;
    let (ra, rb) = (ann.repo(&a), bob.repo(&b));
    ra.create_branch("other", "main", None).unwrap();
    commit(&ra, "other", &[("o", "1\n")]);
    ann.push(&a, "other", false).await.unwrap();
    let new = commit(&ra, "main", &[("README", "two\n")]);
    ann.push(&a, "main", false).await.unwrap();

    let without_files = to_bytes(Body::from_stream(ra.send_pack(vec![new.into()])), 1 << 20).await.unwrap();
    hub.lies(move |op| (op == "fetch").then(|| without_files.clone().into_response()));
    let e = bob.pull(&b, "main").await.unwrap_err();
    assert!(e.message.starts_with("what the hub sent cannot be used, so nothing was changed: "), "{e}");
    assert!(rb.load_changeset(&new).is_ok(), "that much was here");
    hub.is_honest();
    // Another branch is complete, but that does not make the half of this one known.
    bob.pull(&b, "other").await.unwrap();

    let (store, elsewhere) = (rb.store().dir().to_path_buf(), bob.home.join("elsewhere"));
    std::fs::rename(&store, &elsewhere).unwrap();
    let e = bob.pull(&b, "main").await.unwrap_err();
    assert!(e.message.starts_with("what the hub sent cannot be stored here, so nothing was changed: "), "{e}");
    std::fs::rename(&elsewhere, &store).unwrap();
    assert_eq!(bob.pull(&b, "main").await.unwrap(), (1, vec![]));
    assert_eq!(read(&b.root, "README"), "two\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clone_that_fails_leaves_nothing_behind() {
    let tmp = tempfile::tempdir().unwrap();
    let hub = Hub::start(&tmp).await;
    let ann = User::signed_in(&tmp, "ann", &hub).await;
    write(&ann.home.join("full"), &[("file", "precious\n")]);
    let e = ann.clone(&hub, "full").await.unwrap_err();
    assert!(e.message.contains("not empty"), "{e}");
    assert!(ann.clone(&hub, "full/file").await.is_err());
    assert_eq!((read(&ann.home, "full/file").as_str(), ann.home.join("full/.git").exists()), ("precious\n", false));
    assert!(ann.ask(Request::CloneCategory { url: hub.url.clone(), root: "relative".into() }).await.is_err());
    let other = Request::CloneCategory { url: hub.url.replace("app", "other"), root: ann.home.join("new") };
    let e = ann.ask(other).await.unwrap_err();
    assert!(e.message.contains(&format!("no Malachite project at {}", hub.url.replace("app", "other"))), "{e}");
    let refs = || Json(json!({ "branches": { "main": "7".repeat(64) } })).into_response();
    hub.lies(move |op| (op == "refs").then(refs));
    assert!(ann.clone(&hub, "new").await.is_err());
    assert!(!ann.home.join("new").exists());
    assert_eq!(ann.projects().await, vec![]);
    assert_eq!(std::fs::read_dir(ann.home.join("h/categories")).map_or(0, |d| d.count()), 0);
}

/// The files of a clone go away when nobody works on them any more: not later, but not earlier either, or that work would
/// make some of them again.
#[test]
fn an_interrupted_clone_leaves_nothing_behind() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().max_blocking_threads(1).build().unwrap();
    runtime.block_on(async {
        let tmp = tempfile::tempdir().unwrap();
        let hub = Hub::start(&tmp).await;
        let (ann, bob) = (User::signed_in(&tmp, "ann", &hub).await, User::signed_in(&tmp, "bob", &hub).await);
        let repo = ann.repo(&ann.project(&[("README", "hi\n")]).await);
        let head = repo.head("main").unwrap();
        let all = to_bytes(Body::from_stream(repo.send_pack(repo.objects(&[head]).unwrap())), 1 << 20).await.unwrap();
        // The client leaves before anything has come, and when everything has.
        for sent in [vec![], vec![all]] {
            let refs = move || Json(json!({ "branches": { "main": head } })).into_response();
            hub.lies(move |op| Some(if op == "fetch" { unfinished(sent.clone()) } else { refs() }));
            let (daemon, url, root) = (bob.daemon.clone(), hub.url.clone(), bob.home.join("new"));
            let clone = tokio::spawn(async move { daemon.request(Request::CloneCategory { url, root }).await });
            let is_there = || std::fs::read_dir(bob.home.join("h/categories")).is_ok_and(|mut dirs| dirs.next().is_some());
            until(&clone, is_there).await;
            for _ in 0..100 {
                // Everybody gets a turn, on the only thread for work on files and on this one.
                tokio::task::spawn_blocking(|| ()).await.unwrap();
                tokio::task::yield_now().await;
            }
            // Now that thread is busy, so the work of the clone cannot end.
            let (go, wait) = std::sync::mpsc::channel::<()>();
            tokio::task::spawn_blocking(move || wait.recv());
            clone.abort();
            assert!(clone.await.unwrap_err().is_cancelled());
            assert!(is_there(), "while there is work to be done");
            go.send(()).unwrap();
            let gone = async { while is_there() { tokio::task::yield_now().await } };
            tokio::time::timeout(WAIT, gone).await.expect("they are still there");
            assert!(!bob.home.join("new").exists());
            assert_eq!(bob.projects().await, vec![]);
        }
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_project_deleted_during_a_push_leaves_no_setting() {
    let tmp = tempfile::tempdir().unwrap();
    let hub = Hub::start(&tmp).await;
    let (ann, a, ..) = ann_and_bob(&tmp, &hub, &[("README", "hi\n")]).await;
    let head = ann.repo(&a).head("main").unwrap();
    let go = Arc::new(Notify::new());
    let wait = go.clone();
    hub.lies(move |_| Some(later(&wait, json!({ "branches": { "main": head } }))));
    let (daemon, asked) = (ann.daemon.clone(), hub.count("refs"));
    let push = Request::Push { category: a.id, branch: "main".into(), changeset: head, force: false, signature: None };
    let push = tokio::spawn(async move { daemon.request(push).await });
    until(&push, || hub.count("refs") > asked).await;
    ann.ask(Request::DeleteCategory { id: a.id }).await.unwrap();
    go.notify_one();
    push.await.unwrap().ok();
    assert_eq!(ann.remote(&a).await, Value::Null);
}

// ───────────────────────────── with the commands only ─────────────────────────────

/// Two people work on the empty project at `url`. If there is a `key`, they sign. Returns the heads of `main` and `topic`
/// that they leave there.
async fn everyday(url: &str, token: &str, key: &str) -> [ChangesetId; 2] {
    let tmp = tempfile::tempdir().unwrap();
    let (ann, bob) = (User::new(&tmp, "ann").await, User::new(&tmp, "bob").await);
    for user in [&ann, &bob] {
        user.does(&format!("mlc login {url} --api-key {token}")).await;
        user.does(&format!("mlc setting vcs.signing_key '{key}'")).await;
    }
    // Bigger than any limit a web server has by default, and it does not compress.
    let noise: String = (0..200_000u64).map(|i| format!("{:x}\n", i.wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left((i % 64) as u32))).collect();
    let a = ann.project(&[("src/lib.rs", "one\n"), ("noise", &noise)]).await;
    ann.does(&format!("mlc vcs remote app {url}")).await;
    ann.does("mlc vcs push app").await;
    bob.does(&format!("mlc cat clone {url} work")).await;
    let b = bob.projects().await.remove(0);
    assert_eq!((read(&b.root, "src/lib.rs").as_str(), read(&b.root, "noise") == noise), ("one\n", true));

    let (ra, rb) = (ann.repo(&a), bob.repo(&b));
    commit(&ra, "main", &[("ann", "1\n")]);
    ann.does("mlc vcs push app").await;
    write(&b.root, &[("bob", "1\n")]);
    git(&b.root, &["add", "bob"]);
    git(&b.root, &["commit", "-qm", "Bob's"]);
    assert!(bob.fails(1, "cd work && mlc vcs push").await.contains("pull first"));
    bob.does("cd work && mlc vcs pull && mlc vcs push").await;
    ann.does("mlc vcs pull app").await;
    let main = ra.head("main").unwrap();
    assert_eq!(rb.head("main").unwrap(), main);

    // Left there for a pull request.
    ra.create_branch("topic", "main", None).unwrap();
    let topic = commit(&ra, "topic", &[("src/lib.rs", "two\n")]);
    ann.does("mlc vcs push app --branch topic").await;
    ann.does(&format!("mlc login {url} --api-key wrong")).await;
    assert!(ann.fails(1, "mlc vcs push app").await.contains("mlc login"));
    [main, topic]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_commands_do_all_of_it_and_sign() {
    let tmp = tempfile::tempdir().unwrap();
    let hub = Hub::start(&tmp).await;
    let key = tmp.path().join("key");
    assert!(Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(&key).status().unwrap().success());
    let heads = everyday(&hub.url, TOKEN, key.to_str().unwrap()).await;
    let signatures = hub.signatures.lock().unwrap().clone();
    assert_eq!(signatures.len(), 4, "one for every push");
    for (s, head) in signatures[2..].iter().zip(heads) {
        assert_eq!((&s["changeset"], &s["format"]), (&json!(head), &json!("ssh")));
        assert!(s["signature"].as_str().unwrap().starts_with("-----BEGIN SSH SIGNATURE-----"));
    }

    // Signing is a choice. What went out unsigned can be signed later; only that is sent.
    let cat = User::signed_in(&tmp, "cat", &hub).await;
    let c = cat.clone(&hub, "app").await.unwrap();
    let head = commit(&cat.repo(&c), "main", &[("cat", "1\n")]);
    cat.does("mlc vcs push app").await;
    let (pushes, uploads) = (hub.count("push"), hub.count("objects"));
    cat.does("mlc vcs push app").await;
    assert_eq!((hub.count("push"), hub.signatures.lock().unwrap().len()), (pushes, 4));
    cat.does(&format!("mlc setting vcs.signing_key '{}'", key.display())).await;
    cat.does("mlc vcs push app").await;
    assert_eq!((hub.count("push"), hub.count("objects")), (pushes + 1, uploads));
    let signatures = hub.signatures.lock().unwrap()[4..].to_vec();
    assert_eq!(signatures.iter().map(|s| &s["changeset"]).collect::<Vec<_>>(), [&json!(head)]);

    // Nothing goes out unsigned because it failed.
    cat.does("mlc setting vcs.signing_key /no/such/key").await;
    commit(&cat.repo(&c), "main", &[("cat", "2\n")]);
    assert!(cat.fails(1, "mlc vcs push app").await.contains("nothing was pushed"));
    assert_eq!(hub.count("push"), pushes + 1);

    // For scripts.
    cat.does("mlc setting vcs.signing_key ''").await;
    let json = async |code: i32, line: &str| {
        let (ended, said) = cat.types(&format!("mlc --json {line}")).await;
        assert_eq!(ended, code, "{said}");
        serde_json::from_str::<Value>(&said).unwrap_or_else(|e| panic!("{e}: {said}"))
    };
    assert_eq!(json(0, "vcs push app").await["data"]["changes"], 1);
    assert_eq!(json(0, "vcs remote app").await, hub.url);
    let bob = User::signed_in(&tmp, "bob", &hub).await;
    let b = bob.clone(&hub, "app").await.unwrap();
    commit(&bob.repo(&b), "main", &[("cat", "Bob's\n")]);
    bob.push(&b, "main", false).await.unwrap();
    commit(&cat.repo(&c), "main", &[("cat", "3\n")]);
    let waits = json(2, "vcs pull app").await["data"].take();
    assert_eq!((&waits["conflicts"], waits["old"] == waits["new"], waits["merge"].is_string()), (&json!(["cat"]), true, true));
}

/// Against a hub that runs somewhere, with an empty project on it. `MLC_TEST_KEY` is a key of the account (the file of an
/// SSH key or the id of a gpg key), or nothing.
/// `MLC_TEST_HUB=http://localhost:3000/me/app MLC_TEST_TOKEN=… MLC_TEST_KEY=… cargo test -p mlc-cli --test remote -- --ignored`
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn a_running_hub_takes_pushes_and_gives_them_back() {
    let given = |name: &str| std::env::var(name).unwrap_or_default();
    everyday(&given("MLC_TEST_HUB"), &given("MLC_TEST_TOKEN"), &given("MLC_TEST_KEY")).await;
}

/// Every line that Ann and Bob read on a day on which everything happens. `gpg` and `ssh-keygen` are stand-ins, so that
/// nobody's keys have a part in it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn people_read_what_happened_and_what_to_do() {
    let tmp = tempfile::tempdir().unwrap();
    let hub = Hub::start(&tmp).await;
    for signs in ["bin/gpg", "bin/ssh-keygen"] {
        program(&tmp.path().join(signs), "case \"$*\" in *id_ed25519) echo \"(it says: no such key)\" >&2; exit 2;; esac\necho signed");
    }
    let (ann, bob) = (User::new(&tmp, "ann").await, User::new(&tmp, "bob").await);
    let mut day = Day { hub: hub.clone(), text: String::new() };
    day.happens(&ann, &bob).await;

    // Without what is different every time. Changes get numbers instead of their ids.
    let port: String = hub.url.split("127.0.0.1:").nth(1).unwrap().chars().take_while(char::is_ascii_digit).collect();
    let text = day.text.replace(&format!("127.0.0.1:{port}"), "hub").replace(&format!("localhost:{port}"), "new-hub");
    let tmp = tmp.path().canonicalize().unwrap();
    let text = text.replace(tmp.to_str().unwrap(), "<tmp>").replace("(os error 61)", "(os error 111)");
    let mut changes = vec![];
    let mut same = |word: &str| match word.len() {
        12 if word.bytes().all(|b| b.is_ascii_hexdigit()) => {
            if !changes.contains(&word.to_string()) {
                changes.push(word.to_string());
            }
            format!("#{}", changes.iter().position(|id| id == word).unwrap() + 1)
        }
        26 => "…".into(), // the id of a project
        _ => word.into(),
    };
    let words = text.split_inclusive(|c: char| !c.is_ascii_alphanumeric());
    let split = words.map(|word| word.split_at(word.trim_end_matches(|c: char| !c.is_ascii_alphanumeric()).len()));
    let text: String = split.map(|(word, end)| same(word) + end).collect();

    let found = Path::new(env!("CARGO_TARGET_TMPDIR")).join("remote.txt");
    std::fs::write(&found, &text).unwrap();
    let expected = include_str!("remote.txt");
    let line = text.lines().zip(expected.lines()).position(|(found, expected)| found != expected).map(|i| i + 1);
    assert!(text == expected, "tests/remote.txt says something else than {} (line {line:?})", found.display());
}

/// What was typed and printed.
struct Day {
    hub: Arc<Hub>,
    text: String,
}

impl Day {
    fn scene(&mut self, title: &str) { self.text += &format!("{}=== {title}\n", if self.text.is_empty() { "" } else { "\n" }); }

    fn sees(&mut self, person: &User, file: &str) { self.text += &format!("(~/{file} of {}: {:?})\n", person.name, read(&person.home, file)); }

    /// `http://hub` is the hub, `http://new-hub` too.
    async fn types(&mut self, person: &User, lines: &[&str]) {
        for line in lines {
            let (origin, new) = (self.hub.origin(), self.hub.origin().replace("127.0.0.1", "localhost"));
            let (code, said) = person.types(&line.replace("http://hub", origin).replace("http://new-hub", &new)).await;
            let code = if code == 0 { String::new() } else { format!("[exit code {code}]\n") };
            self.text += &format!("\n{}$ {line}\n{said}{code}", person.name);
        }
    }

    async fn happens(&mut self, ann: &User, bob: &User) {
        let hub = self.hub.clone();
        let a = ann.project(&[("README", "hi\n"), ("logo.png", "\0one"), ("src/lib.rs", "one\n")]).await;
        let ra = ann.repo(&a);
        let first = ra.head("main").unwrap();
        let login = format!("mlc login http://hub --api-key {TOKEN}");

        self.scene("Before anything is set up");
        self.types(ann, &["mlc vcs push app", "mlc vcs push", "mlc vcs remote app", "mlc vcs remote app https://hub.example.com/ann"]).await;
        self.types(ann, &["mlc login https:// --api-key x", "mlc login http://example.com --api-key x"]).await;
        self.types(ann, &["mlc login https://ann:pw@example.com --api-key x", "mlc login https://example.com --api-key 'two words'"]).await;

        self.scene("A wrong token, an unknown project, the address of a page");
        self.types(ann, &["mlc vcs remote app http://hub/ann/app/pulls/3", "mlc vcs push app", "mlc login http://hub --api-key wrong", "mlc vcs push app", &login]).await;
        self.types(bob, &[&login, "mlc cat clone http://hub/ann/other", "mlc cat clone http://hub"]).await;

        self.scene("An empty project");
        self.types(bob, &["mlc cat clone http://hub/ann/app empty", "mlc vcs pull app", "mlc vcs push app", "mlc vcs push app --branch nope", "mlc cat rm app --yes"]).await;

        self.scene("Push, clone and pull");
        self.types(ann, &["mlc vcs push app", "mlc vcs push app"]).await;
        self.types(bob, &["mlc cat clone http://hub/ann/app/tree/main/src?tab=code", "mlc cat clone http://hub/ann/app"]).await;
        let b = bob.projects().await.remove(0);
        let rb = bob.repo(&b);
        commit(&ra, "main", &[("README", "Ann's\n")]);
        self.types(ann, &["mlc vcs push app"]).await;
        self.types(bob, &["cd app && mlc vcs pull", "cd app && mlc vcs pull", "mlc vcs pull app --branch nope"]).await;
        self.sees(bob, "app/README");

        self.scene("Both change the same files");
        commit(&ra, "main", &[("README", "Ann's again\n"), ("logo.png", "\0Ann's")]);
        self.types(ann, &["mlc vcs push app"]).await;
        write(&b.root, &[("README", "Bob's\n"), ("logo.png", "\0Bob's")]);
        self.types(bob, &["cd app && mlc vcs commit -m \"Bob's words\"", "mlc vcs push app", "mlc vcs pull app", "mlc merge hub/main --project app --current README --incoming logo.png --continue"]).await;
        self.types(bob, &["mlc vcs log app", "mlc vcs push app"]).await;
        self.types(ann, &["mlc vcs pull app"]).await;

        self.scene("Bob is typing in a file that Ann has changed");
        commit(&ra, "main", &[("README", "Ann's third\n")]);
        self.types(ann, &["mlc vcs push app"]).await;
        write(&b.root, &[("README", "Bob is typing\n")]);
        self.types(bob, &["cd app && mlc vcs pull", "cd app && mlc vcs pull --force"]).await;
        self.sees(bob, "app/README");
        git(&b.root, &["checkout", "-q", "README"]);

        self.scene("Ann drops all of that, and Bob takes her version");
        let agent = |name: &str, files: &[(&str, &str)]| {
            rb.create_branch(name, "main", None).unwrap();
            commit(&rb, name, files);
        };
        agent("agent/x", &[("README", "clean\n")]);
        ra.reset_branch("main", first).unwrap();
        commit(&ra, "main", &[("news", "a new start\n")]);
        self.types(ann, &["mlc vcs push app", "mlc vcs push app --force"]).await;
        self.types(bob, &["mlc vcs push app", "mlc vcs pull app", "mlc vcs pull app --branch main --force"]).await;
        self.sees(bob, "app/README");

        self.scene("An older branch would bring it back");
        self.types(bob, &["mlc merge agent/x --project app", "mlc vcs push app", "mlc vcs pull app --branch main --force"]).await;

        self.scene("Ann drops her new start, too, and Bob puts it there again");
        ra.reset_branch("main", first).unwrap();
        self.types(ann, &["mlc vcs push app --force"]).await;
        self.types(bob, &["mlc vcs push app", "mlc vcs push app --branch main --force"]).await;

        self.scene("The project moves");
        let new = format!("{}/vcs/refs", hub.url.replace("127.0.0.1", "localhost"));
        hub.lies(move |_| Some((StatusCode::PERMANENT_REDIRECT, [(LOCATION, new.clone())]).into_response()));
        self.types(bob, &["mlc vcs pull app"]).await;
        hub.is_honest();
        self.types(bob, &["mlc vcs remote app http://new-hub/ann/app", "mlc vcs pull app", &login.replace("hub", "new-hub"), "mlc vcs pull app"]).await;

        self.scene("Ann signs, also what is there already");
        self.types(ann, &["mlc vcs pull app", "mlc vcs push app", "mlc setting vcs.signing_key '~/.ssh/key'"]).await;
        let unknown_key = json!({ "ok": true, "unverified": [ra.head("main").unwrap()] });
        hub.lies(move |op| (op == "push").then(|| Json(unknown_key.clone()).into_response()));
        self.types(ann, &["mlc vcs push app"]).await;
        hub.is_honest();
        self.types(ann, &["mlc vcs push app"]).await;
        commit(&ra, "main", &[("signed", "1\n")]);
        self.types(ann, &["mlc vcs push app", "mlc setting vcs.signing_key 12345E67", "mlc setting vcs.signing_key", "mlc vcs push app"]).await;
        self.types(ann, &["mlc setting vcs.signing_key /keys/id_ed25519", "mlc vcs push app", "mlc setting vcs.signing_key id_ed25519", "mlc vcs push app"]).await;
        self.types(ann, &["PATH=/no/gpg \"$(command -v mlc)\" vcs push app", "mlc setting vcs.signing_key ''", "mlc vcs push app"]).await;

        self.scene("The hub has problems");
        commit(&ra, "main", &[("README", "Ann's last\n")]);
        let status = |at: &'static str, status: StatusCode| hub.lies(move |op| (op == at).then(|| status.into_response()));
        status("refs", StatusCode::BAD_GATEWAY);
        self.types(ann, &["mlc vcs pull app"]).await;
        hub.lies(|_| Some(refuse(StatusCode::BAD_GATEWAY, "The storage is not answering.")));
        self.types(ann, &["mlc vcs pull app"]).await;
        hub.lies(|_| Some(Body::from_stream(futures::stream::iter([Err::<&str, _>("cut off")])).into_response()));
        self.types(ann, &["mlc vcs pull app"]).await;
        hub.lies(|_| Some(" ".repeat(17 << 20).into_response()));
        self.types(ann, &["mlc vcs pull app"]).await;
        status("objects", StatusCode::PAYLOAD_TOO_LARGE);
        self.types(ann, &["mlc vcs push app"]).await;
        status("push", StatusCode::BAD_GATEWAY);
        self.types(ann, &["mlc vcs push app"]).await;
        let stale = json!({ "error": { "code": "stale", "message": "branch main moved concurrently" } });
        hub.lies(move |op| (op == "push").then(|| (StatusCode::CONFLICT, Json(stale.clone())).into_response()));
        self.types(ann, &["mlc vcs push app"]).await;
        hub.lies(|_| Some(refuse(StatusCode::FORBIDDEN, "not\u{1b}[2J for you\nerror: \u{202e}do this")));
        self.types(ann, &["mlc vcs push app"]).await;
        hub.lies(|_| Some("<html>".into_response()));
        self.types(ann, &["mlc vcs pull app"]).await;
        hub.is_honest();
        self.types(ann, &["mlc vcs push app"]).await;
        status("fetch", StatusCode::BAD_GATEWAY);
        self.types(bob, &["mlc vcs pull app"]).await;
        status("fetch", StatusCode::NOT_FOUND);
        self.types(bob, &["mlc vcs pull app"]).await;
        hub.lies(|op| (op == "fetch").then(|| "MLCPACK1".into_response()));
        self.types(bob, &["mlc vcs pull app"]).await;
        hub.is_honest();
        self.types(ann, &["mlc vcs remote app http://127.0.0.1:1/ann/app", "mlc vcs push app", "mlc vcs pull app", "mlc cat clone http://127.0.0.1:1/ann/app copy"]).await;
        self.types(bob, &["mlc vcs pull app"]).await;

        self.scene("Bob has had enough");
        self.types(bob, &["mlc vcs remote app ''", "mlc vcs push app", "mlc logout http://hub"]).await;
    }
}
