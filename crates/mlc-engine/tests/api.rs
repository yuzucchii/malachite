//! The engine over real HTTP, used the way the hub uses it.

use futures::{StreamExt, TryStreamExt, stream};
use mlc_engine::{Engine, router};
use mlc_protocol::{Author, ChangesetId};
use mlc_vcs::Repo;
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use std::fs::{File, Permissions};
use std::net::Ipv4Addr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::time::timeout;

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const PROJECT: &str = "7f3c1a52-0d6e-4f7a-9c55-1be2a4c3d901";
const NONE: ChangesetId = ChangesetId::NULL;

#[derive(Clone)]
struct Hub {
    tmp: Arc<TempDir>,
    http: Client,
    base: String,
}

struct Slow {
    index: PathBuf,
    _pipe: File,
}

impl Drop for Slow {
    fn drop(&mut self) {
        // Before the pipe is closed: whoever opened it only then would wait for ever.
        let _ = std::fs::remove_file(&self.index);
    }
}

/// An engine with one empty project.
async fn hub() -> Hub {
    let tmp = tempfile::tempdir().unwrap();
    let engine = Engine::open(&tmp.path().join("data"), SECRET).unwrap();
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let base = format!("http://{}/repos/{PROJECT}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router(engine)).await });
    let hub = Hub { tmp: Arc::new(tmp), http: Client::new(), base };
    assert_eq!(hub.call(Method::PUT, "", Value::Null).await.0, 200);
    hub
}

impl Hub {
    /// Another project of the same engine. It does not exist yet.
    fn other(&self, n: usize) -> Hub {
        Hub { base: self.base.replace(PROJECT, &format!("00000000-0000-4000-8000-{n:012}")), ..self.clone() }
    }

    fn data(&self) -> PathBuf {
        self.tmp.path().join("data")
    }

    /// The project's folder.
    fn dir(&self) -> PathBuf {
        self.data().join(self.base.rsplit('/').next().unwrap())
    }

    /// Make a project that takes until the returned value is dropped to open:
    /// where its index should be is a pipe, and nothing comes out of it.
    fn slow_to_open(&self) -> Slow {
        let index = self.dir().join("objects/index.ckpt");
        std::fs::create_dir_all(index.parent().unwrap()).unwrap();
        assert!(std::process::Command::new("mkfifo").arg(&index).status().unwrap().success());
        Slow { _pipe: File::options().read(true).write(true).open(&index).unwrap(), index }
    }

    async fn call(&self, method: Method, path: &str, body: Value) -> (u16, Value) {
        let req = self.http.request(method, format!("{}{path}", self.base)).bearer_auth(SECRET);
        let res = if body.is_null() { req } else { req.json(&body) }.send().await.unwrap();
        (res.status().as_u16(), res.json().await.unwrap())
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        self.call(Method::GET, path, Value::Null).await
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        self.call(Method::POST, path, body).await
    }

    /// Upload what `repo` has of `new` beyond `have`, then move `branch`.
    async fn push(&self, repo: &Repo, branch: &str, old: ChangesetId, new: ChangesetId, have: &[ChangesetId]) -> (u16, Value) {
        let objects = repo.objects(&repo.range(&[new], have).unwrap()).unwrap();
        let count = objects.len();
        let body = reqwest::Body::wrap_stream(repo.send_pack(objects));
        let res = self.http.post(format!("{}/objects", self.base)).bearer_auth(SECRET).body(body).send().await.unwrap();
        assert_eq!(res.json::<Value>().await.unwrap(), json!({ "received": count }));
        self.post("/push", json!({ "updates": [{ "branch": branch, "old": old, "new": new }] })).await
    }

    async fn download(&self, want: ChangesetId, have: &[ChangesetId]) -> reqwest::Response {
        let body = json!({ "want": [want], "have": have });
        let res = self.http.post(format!("{}/fetch", self.base)).bearer_auth(SECRET).json(&body).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()["content-type"], mlc_vcs::PACK_TYPE);
        res
    }

    /// Download `want` into `repo`.
    async fn fetch(&self, repo: &Repo, want: ChangesetId, have: &[ChangesetId]) -> u64 {
        let chunks = self.download(want, have).await.bytes_stream().map_err(std::io::Error::other);
        repo.receive_pack(chunks).await.unwrap()
    }
}

fn local(tmp: &TempDir, name: &str) -> Repo {
    Repo::init_or_open(tmp.path().join(name)).unwrap()
}

fn commit(repo: &Repo, branch: &str, files: &[(&str, &str)]) -> ChangesetId {
    if !repo.has_branch(branch) {
        repo.create_empty_branch(branch, None).unwrap();
    }
    let files: Vec<_> = files.iter().map(|(p, c)| (p.to_string(), Some(c.as_bytes().to_vec()))).collect();
    repo.commit_files(branch, &files, Author::Human, "edit").unwrap().id
}

/// A changeset with 32 MB that do not compress, so they fill every buffer on the way.
fn commit_noise(repo: &Repo) -> ChangesetId {
    let mut noise = vec![0; 32 << 20];
    blake3::Hasher::new().finalize_xof().fill(&mut noise);
    repo.create_empty_branch("noise", None).unwrap();
    repo.commit_files("noise", &[("big".into(), Some(noise))], Author::Human, "big").unwrap().id
}

fn code(answer: &(u16, Value)) -> (u16, &str) {
    (answer.0, answer.1["error"]["code"].as_str().unwrap_or("no error"))
}

#[tokio::test]
async fn a_project_is_pushed_fetched_and_browsed() {
    let hub = hub().await;
    assert_eq!(hub.get("/refs").await, (200, json!({ "default_branch": "main", "branches": {} })));
    let a = local(&hub.tmp, "a");
    let one = commit(&a, "main", &[("src/lib.rs", "one\n"), ("README", "hi\n")]);
    let two = commit(&a, "main", &[("src/lib.rs", "two\n")]);
    assert_eq!(hub.push(&a, "main", NONE, two, &[]).await, (200, json!({ "ok": true })));
    assert_eq!(hub.get("/refs").await.1["branches"], json!({ "main": two }));

    let b = local(&hub.tmp, "b");
    assert!(hub.fetch(&b, two, &[]).await > 0);
    assert_eq!(b.read_file(&two, "src/lib.rs").unwrap(), b"two\n");
    assert_eq!(hub.fetch(&b, two, &[two]).await, 0);

    let (_, log) = hub.get("/log?rev=main&limit=1").await;
    assert_eq!(log["changesets"][0]["id"], json!(two));
    assert_eq!(log["changesets"][0]["author"], "human");
    assert_eq!(log["changesets"][0]["parents"], json!([one]));
    let next = log["next"].as_str().unwrap();
    let (_, log) = hub.get(&format!("/log?rev=main&limit=1&before={next}")).await;
    assert_eq!((&log["changesets"][0]["id"], &log["next"]), (&json!(one), &Value::Null));

    let (_, tree) = hub.get(&format!("/tree?rev={two}")).await;
    assert_eq!(tree["entries"][0], json!({ "name": "README", "kind": "file", "exec": false, "size": 3 }));
    assert_eq!(tree["entries"][1], json!({ "name": "src", "kind": "dir", "exec": false, "size": 0 }));
    let (_, tree) = hub.get("/tree?rev=main&path=src").await;
    assert_eq!(tree["entries"][0]["name"], "lib.rs");
    let blob = hub.http.get(format!("{}/blob?rev={one}&path=src/lib.rs", hub.base)).bearer_auth(SECRET).send().await.unwrap();
    assert_eq!((&blob.headers()["content-type"], &blob.headers()["content-length"]), (&"application/octet-stream".parse().unwrap(), &"4".parse().unwrap()));
    assert_eq!(blob.bytes().await.unwrap(), "one\n");

    let (_, c) = hub.get(&format!("/changeset/{two}")).await;
    assert_eq!((&c["changeset"]["id"], &c["files"][0]["path"]), (&json!(two), &json!("src/lib.rs")));
    assert_eq!(c["files"][0]["kind"], "modified");
    assert!(c["files"][0]["diff"].as_str().unwrap().contains("+two"));
}

#[tokio::test]
async fn a_pull_request_is_compared_and_merged() {
    let hub = hub().await;
    let a = local(&hub.tmp, "a");
    let base = commit(&a, "main", &[("f", "1\n2\n3\n"), ("g", "g\n")]);
    for topic in ["good", "bad"] {
        a.create_branch(topic, "main", None).unwrap();
    }
    let main = commit(&a, "main", &[("f", "1\nmain\n3\n")]);
    let good = commit(&a, "good", &[("g", "better\n")]);
    let bad = commit(&a, "bad", &[("f", "1\nbad\n3\n")]);
    hub.push(&a, "main", NONE, main, &[]).await;
    hub.push(&a, "good", NONE, good, &[main]).await;
    hub.push(&a, "bad", NONE, bad, &[main]).await;

    let (_, c) = hub.get("/compare?base=main&head=good").await;
    assert_eq!((&c["merge_base"], &c["conflicts"]), (&json!(base), &json!([])));
    assert_eq!((c["changesets"].as_array().unwrap().len(), &c["files"][0]["path"]), (1, &json!("g")));
    assert_eq!(hub.get("/compare?base=main&head=bad").await.1["conflicts"], json!(["f"]));

    let merge = |source: ChangesetId, expected: ChangesetId| {
        hub.post("/merge", json!({ "source": source, "into": "main", "expected": expected, "message": "merge it" }))
    };
    let refused = merge(bad, main).await;
    assert_eq!((code(&refused), &refused.1["error"]["paths"]), ((409, "conflict"), &json!(["f"])));
    assert_eq!(code(&merge(good, base).await), (409, "stale"));
    assert_eq!(hub.get("/refs").await.1["branches"]["main"], json!(main));
    let (status, merged) = merge(good, main).await;
    assert_eq!((status, &merged["fast_forward"]), (200, &json!(false)));
    assert_eq!(hub.get("/refs").await.1["branches"]["main"], merged["head"]);
}

/// 34 messages of 1 MB take 10 KB to send.
#[tokio::test]
async fn a_comparison_does_not_describe_more_than_32_mb() {
    let hub = hub().await;
    let a = local(&hub.tmp, "a");
    a.create_empty_branch("main", None).unwrap();
    let message = "m".repeat(1_000_000);
    let commit = |n: u8| a.commit_files("main", &[("f".into(), Some(vec![n]))], Author::Human, &message).unwrap().id;
    let ids: Vec<ChangesetId> = (0..35).map(commit).collect();
    assert_eq!(hub.push(&a, "main", NONE, ids[34], &[]).await.0, 200);
    let (status, c) = hub.get(&format!("/compare?base={}&head=main", ids[1])).await;
    assert_eq!((status, c["changesets"].as_array().unwrap().len()), (200, 33));
    assert_eq!(code(&hub.get(&format!("/compare?base={}&head=main", ids[0])).await), (413, "too_large"));
    // Six of these fit in 1 MB each, but not in an answer: there every character takes six.
    let message = "\x01".repeat(1_000_000);
    for n in 0..6 {
        a.commit_files("main", &[("g".into(), Some(vec![n]))], Author::Human, &message).unwrap();
    }
    assert_eq!(hub.push(&a, "main", ids[34], a.head("main").unwrap(), &[ids[34]]).await.0, 200);
    assert_eq!(code(&hub.get(&format!("/compare?base={}&head=main", ids[34])).await), (413, "too_large"));
    assert_eq!(hub.get("/refs").await.0, 200);
}

#[tokio::test]
async fn a_bad_push_is_refused_with_its_reason() {
    let hub = hub().await;
    let a = local(&hub.tmp, "a");
    let one = commit(&a, "main", &[("f", "1")]);
    let two = commit(&a, "main", &[("f", "2")]);
    let update = |old, new| json!({ "updates": [{ "branch": "main", "old": old, "new": new }] });
    assert_eq!(code(&hub.post("/push", update(NONE, two)).await), (422, "incomplete"));
    assert_eq!(code(&hub.post("/inspect", update(NONE, two)).await), (422, "incomplete"));
    hub.push(&a, "main", NONE, two, &[]).await;
    assert_eq!(code(&hub.post("/push", update(NONE, two)).await), (409, "stale"));
    assert_eq!(code(&hub.post("/push", update(two, one)).await), (409, "not_fast_forward"));
    let (_, seen) = hub.post("/inspect", update(two, one)).await;
    assert_eq!(seen, json!({ "updates": [{ "branch": "main", "fast_forward": false, "changesets": [] }] }));
    let (_, seen) = hub.post("/inspect", json!({ "updates": [{ "branch": "new", "old": one, "new": two }] })).await;
    assert_eq!(seen["error"]["code"], "stale");
    let many: Vec<_> = (0..21).map(|n| json!({ "branch": format!("b{n}"), "old": NONE, "new": two })).collect();
    for path in ["/inspect", "/push"] {
        assert_eq!(code(&hub.post(path, json!({ "updates": many })).await), (413, "too_large"));
    }

    // Dropped history is no longer for download, even for somebody who knows its id.
    let forced = json!({ "updates": [{ "branch": "main", "old": two, "new": one, "force": true }] });
    assert_eq!(hub.post("/push", forced).await.0, 200);
    assert_eq!(code(&hub.post("/fetch", json!({ "want": [two] })).await), (404, "not_found"));

    let junk = hub.http.post(format!("{}/objects", hub.base)).bearer_auth(SECRET).body("junk").send().await.unwrap();
    assert_eq!(junk.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn every_error_is_json_and_nobody_gets_in_without_the_secret() {
    let hub = hub().await;
    for path in ["/refs", "/log?rev=main", "/nope", ""] {
        for secret in [None, Some(""), Some("wrong"), Some(&SECRET[1..])] {
            let req = hub.http.get(format!("{}{path}", hub.base));
            let res = secret.map_or(req.try_clone().unwrap(), |s| req.bearer_auth(s)).send().await.unwrap();
            assert_eq!((res.status(), res.json::<Value>().await.unwrap()["error"]["code"].clone()), (StatusCode::UNAUTHORIZED, json!("unauthorized")));
        }
    }
    let cases = [
        ("/log?rev=main", 404),
        ("/log?rev=main&limit=x", 400),
        ("/log?before=zz", 400),
        ("/tree", 400),
        ("/tree?rev=main&path=../x", 404),
        ("/changeset/zz", 404),
        ("/nope", 404),
    ];
    for (path, status) in cases {
        let (got, body) = hub.get(path).await;
        assert_eq!(got, status, "{path}: {body}");
        assert!(body["error"]["message"].is_string(), "{path}: {body}");
    }
    assert_eq!(code(&hub.post("/push", json!({ "updates": "x" })).await), (400, "bad_request"));

    // A project id never becomes a path.
    let root = hub.base.trim_end_matches(PROJECT);
    for id in ["..%2F..%2Fetc", "x", &PROJECT.to_uppercase(), "%2e%2e"] {
        let res = hub.http.get(format!("{root}{id}/refs")).bearer_auth(SECRET).send().await.unwrap();
        assert!(res.status().is_client_error(), "{id}: {}", res.status());
    }
}

#[tokio::test]
async fn a_deleted_project_is_gone_and_can_be_created_again() {
    let hub = hub().await;
    let a = local(&hub.tmp, "a");
    let one = commit(&a, "main", &[("f", "1")]);
    hub.push(&a, "main", NONE, one, &[]).await;
    // Creating it again changes nothing.
    assert_eq!(hub.call(Method::PUT, "", Value::Null).await.0, 200);
    assert_eq!(hub.get("/refs").await.1["branches"]["main"], json!(one));

    for _ in 0..2 {
        assert_eq!(hub.call(Method::DELETE, "/", Value::Null).await, (200, json!({ "ok": true })));
        assert_eq!(code(&hub.get("/refs").await), (404, "not_found"));
    }
    let left: Vec<_> = std::fs::read_dir(hub.tmp.path().join("data")).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left, ["engine.lock"]);
    hub.call(Method::PUT, "", Value::Null).await;
    assert_eq!(hub.get("/refs").await.1["branches"], json!({}));
}

/// Somebody still downloads the old project when there is a new one with its id.
#[tokio::test]
async fn a_new_project_has_nothing_of_the_one_deleted_before_it() {
    let hub = hub().await;
    let a = local(&hub.tmp, "a");
    let old = commit_noise(&a);
    let new = commit(&a, "new", &[("f", "new")]);
    assert_eq!(hub.push(&a, "main", NONE, old, &[]).await.0, 200);

    let mut slow = hub.download(old, &[]).await;
    slow.chunk().await.unwrap();
    assert_eq!(hub.call(Method::DELETE, "", Value::Null).await.0, 200);
    assert_eq!(hub.call(Method::PUT, "", Value::Null).await.0, 200);
    assert_eq!(hub.get("/refs").await.1["branches"], json!({}));
    assert_eq!(hub.push(&a, "main", NONE, new, &[]).await.0, 200);
    drop(slow);
    assert_eq!(hub.get("/refs").await.1["branches"], json!({ "main": new }));
    assert_eq!(code(&hub.get(&format!("/changeset/{old}")).await), (404, "not_found"));
}

/// More than are kept open, so they are closed and opened all the time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_projects_are_used_at_once() {
    let hub = hub().await;
    let a = local(&hub.tmp, "a");
    let projects: Vec<(Hub, String, ChangesetId)> = (0..150)
        .map(|n| {
            let branch = format!("b{n}");
            let id = commit(&a, &branch, &[("n", &branch)]);
            (hub.other(n), branch, id)
        })
        .collect();
    let push = async |(hub, branch, id): &(Hub, String, ChangesetId)| {
        assert_eq!(hub.call(Method::PUT, "", Value::Null).await.0, 200);
        assert_eq!(hub.push(&a, branch, NONE, *id, &[]).await, (200, json!({ "ok": true })));
    };
    // macOS resets connections when more than 128 wait to be accepted.
    stream::iter(&projects).for_each_concurrent(100, push).await;
    // The index of what was pushed is saved when a project is closed.
    let open = projects.iter().filter(|(hub, ..)| !hub.dir().join("objects/index.ckpt").exists()).count();
    assert!((1..=64).contains(&open), "{open} projects are open");
    let read = async |(hub, branch, id): &(Hub, String, ChangesetId)| {
        assert_eq!(hub.get("/refs").await.1["branches"], json!({ branch.as_str(): id }));
        assert_eq!(hub.get(&format!("/changeset/{id}")).await.1["files"][0]["path"], "n");
    };
    stream::iter(projects.iter().chain(&projects)).for_each_concurrent(100, read).await;
}

#[test]
fn a_restart_finishes_deletions_and_a_second_engine_stays_out() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".deleted-x/objects")).unwrap();
    let engine = Engine::open(tmp.path(), SECRET).unwrap();
    assert!(!tmp.path().join(".deleted-x").exists());
    assert!(Engine::open(tmp.path(), SECRET).is_err());
    drop(engine);
    Engine::open(tmp.path(), SECRET).unwrap();
}

/// Requests that wait for something slow must not take the threads of all.
#[test]
fn a_busy_project_holds_up_nobody_else() {
    // So few threads that 20 requests are more than enough to take them all.
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).max_blocking_threads(8).enable_all().build();
    runtime.unwrap().block_on(async {
        let hub = hub().await;
        let [busy, deleted, third] = [1, 2, 3].map(|n| hub.other(n));
        for project in [&deleted, &third] {
            std::fs::create_dir(project.dir()).unwrap();
        }
        let slow = busy.slow_to_open();
        let mut waiting = tokio::task::JoinSet::new();
        for _ in 0..20 {
            let busy = busy.clone();
            waiting.spawn(async move { busy.get("/compare?base=main&head=main").await });
        }
        let soon = Duration::from_secs(1);
        for _ in 0..20 {
            assert_eq!(timeout(soon, hub.get("/refs")).await.expect("no thread is left").0, 200);
        }
        // Nor does it hold up who deletes another project, or opens a third one.
        let deletion = timeout(soon, deleted.call(Method::DELETE, "", Value::Null));
        assert_eq!(deletion.await.expect("a deletion waits for another project").0, 200);
        assert_eq!(timeout(soon, third.get("/refs")).await.expect("opening waits for another project").0, 200);
        drop(slow);
    });
}

/// What has begun goes on, even if nobody waits for the answer any more.
#[tokio::test]
async fn nobody_deletes_a_project_under_a_request() {
    let hub = hub().await.other(1);
    let slow = hub.slow_to_open();
    assert!(timeout(Duration::from_secs(1), hub.get("/refs")).await.is_err()); // hangs up
    let mut deletion = Box::pin(hub.call(Method::DELETE, "", Value::Null));
    assert!(timeout(Duration::from_millis(300), &mut deletion).await.is_err(), "deleted all the same");
    drop(slow);
    assert_eq!(deletion.await.0, 200);
    assert_eq!(code(&hub.get("/refs").await), (404, "not_found"));
}

#[tokio::test]
async fn an_upload_to_a_project_that_is_deleted_meanwhile_finds_nothing() {
    let hub = hub().await;
    let a = local(&hub.tmp, "a");
    let small = commit(&a, "main", &[("f", "1")]);
    let big = commit_noise(&a);
    // Nothing of `small` has to be stored, so that cannot fail.
    for (upload, created_again) in [(small, false), (small, true), (big, false), (big, true)] {
        assert_eq!(hub.call(Method::DELETE, "", Value::Null).await.0, 200);
        assert_eq!(hub.call(Method::PUT, "", Value::Null).await.0, 200);
        assert_eq!(hub.push(&a, "main", NONE, small, &[]).await.0, 200);
        // Everything has been sent, and the engine waits for the end of it.
        let deleting = hub.clone();
        let delete = async move {
            assert_eq!(deleting.call(Method::DELETE, "", Value::Null).await.0, 200);
            if created_again {
                assert_eq!(deleting.call(Method::PUT, "", Value::Null).await.0, 200);
            }
            Ok(Default::default())
        };
        let pack = a.send_pack(a.objects(&a.range(&[upload], &[]).unwrap()).unwrap());
        let body = reqwest::Body::wrap_stream(pack.chain(stream::once(delete)));
        let res = hub.http.post(format!("{}/objects", hub.base)).bearer_auth(SECRET).body(body).send().await.unwrap();
        let answer = (res.status().as_u16(), res.json().await.unwrap());
        assert_eq!(code(&answer), (404, "not_found"), "created again: {created_again}");
    }
}

#[tokio::test]
async fn files_that_cannot_be_removed_stop_neither_a_deletion_nor_a_start() {
    let hub = hub().await;
    let objects = hub.dir().join("objects");
    std::fs::write(objects.join("stuck"), "").unwrap();
    std::fs::set_permissions(&objects, Permissions::from_mode(0o500)).unwrap();
    assert_eq!(hub.call(Method::DELETE, "", Value::Null).await, (200, json!({ "ok": true })));
    assert_eq!(code(&hub.get("/refs").await), (404, "not_found"));

    let data = hub.tmp.path().join("other");
    std::fs::create_dir_all(data.join(".deleted-x/objects/stuck")).unwrap();
    std::fs::set_permissions(data.join(".deleted-x/objects"), Permissions::from_mode(0o500)).unwrap();
    drop(Engine::open(&data, SECRET).unwrap());
    // The temporary folder has to go, too.
    for stuck in [hub.data(), data].iter().flat_map(|d| std::fs::read_dir(d).unwrap()).map(|e| e.unwrap().path().join("objects")) {
        let _ = std::fs::set_permissions(stuck, Permissions::from_mode(0o700));
    }
}

#[tokio::test]
async fn a_project_is_neither_created_nor_deleted_before_that_is_on_disk() {
    let hub = hub().await;
    let set_mode = |mode| std::fs::set_permissions(hub.data(), Permissions::from_mode(mode)).unwrap();
    // The folder can be changed, but not opened, so it cannot be synced.
    set_mode(0o300);
    if File::open(hub.data()).is_ok() {
        return; // root may open everything
    }
    // What cannot be moved away is still there.
    set_mode(0o500);
    assert_eq!(code(&hub.call(Method::DELETE, "", Value::Null).await), (500, "internal"));
    assert_eq!(hub.get("/refs").await.0, 200);
    set_mode(0o300);
    // Asking again does not help: the first time may have changed everything but the disk.
    for method in [Method::PUT, Method::PUT, Method::DELETE, Method::DELETE] {
        assert_eq!(code(&hub.call(method, "", Value::Null).await), (500, "internal"));
    }
    set_mode(0o700);
    assert_eq!(hub.call(Method::DELETE, "", Value::Null).await.0, 200);
    assert_eq!(code(&hub.get("/refs").await), (404, "not_found"));
}

#[test]
fn only_its_owner_can_read_a_new_data_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let (new, old) = (tmp.path().join("a/new"), tmp.path().join("old"));
    std::fs::create_dir(&old).unwrap();
    std::fs::set_permissions(&old, Permissions::from_mode(0o750)).unwrap();
    let mode = |dir: &Path| {
        Engine::open(dir, SECRET).unwrap();
        dir.metadata().unwrap().permissions().mode() & 0o777
    };
    assert_eq!((mode(&new), mode(&old)), (0o700, 0o750));
}

#[tokio::test]
async fn it_stops_when_told_to_and_saves_the_index() {
    tokio::join!(it_stops_on(libc::SIGTERM), it_stops_on(libc::SIGINT));
}

/// The real program, with somebody who does not go on reading and a request that never ends.
async fn it_stops_on(signal: i32) {
    let tmp = Arc::new(tempfile::tempdir().unwrap());
    let mut program = tokio::process::Command::new(env!("CARGO_BIN_EXE_mlc-engine"));
    program.arg("--data").arg(tmp.path().join("data")).args(["--port", "0"]).env("MLC_ENGINE_SECRET", SECRET);
    let mut engine = program.stderr(Stdio::piped()).kill_on_drop(true).spawn().unwrap();
    let mut log = BufReader::new(engine.stderr.take().unwrap()).lines();
    let line = log.next_line().await.unwrap().expect("the engine does not start");
    let address = line.split_once(" on http://").expect("the engine does not start").1.trim();
    let hub = Hub { tmp, http: Client::new(), base: format!("http://{address}/repos/{PROJECT}") };

    let a = local(&hub.tmp, "a");
    let id = commit_noise(&a);
    assert_eq!(hub.call(Method::PUT, "", Value::Null).await.0, 200);
    assert_eq!(hub.push(&a, "main", NONE, id, &[]).await.0, 200);
    let mut download = hub.download(id, &[]).await;
    download.chunk().await.unwrap();
    let stuck = hub.other(1);
    let _slow = stuck.slow_to_open();
    assert!(timeout(Duration::from_millis(300), stuck.get("/refs")).await.is_err());

    let index = hub.dir().join("objects/index.ckpt");
    assert!(!index.exists());
    // SAFETY: a signal to our own child, which was not waited for yet.
    unsafe { libc::kill(engine.id().unwrap() as i32, signal) };
    let ended = timeout(Duration::from_secs(10), engine.wait()).await.expect("it does not stop");
    assert!(ended.unwrap().success());
    assert!(index.exists());
}
