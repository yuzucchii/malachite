//! The real program is killed again and again while people push to it. Whatever
//! it confirmed must still be there afterwards. `CRASH_SEED` repeats a run (what
//! people do, not the exact moment of each kill).

use futures::TryStreamExt;
use futures::future::join_all;
use mlc_protocol::{Author, ChangesetId, now_ms};
use mlc_vcs::{Repo, RepoOptions};
use reqwest::{Body, Client, Method, Response};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tempfile::TempDir;
use tokio::time::sleep;

const SECRET: &str = "0123456789abcdef0123456789abcdef";
const NONE: ChangesetId = ChangesetId::NULL;
const ROUNDS: usize = 30;
const PROJECTS: usize = 3;
const PEOPLE: usize = 9;

/// The program, serving `data`.
struct Engine {
    child: Child,
    url: String,
}

impl Engine {
    fn start(data: &Path) -> Engine {
        let mut program = Command::new(env!("CARGO_BIN_EXE_mlc-engine"));
        program.arg("--data").arg(data).args(["--port", "0"]).env("MLC_ENGINE_SECRET", SECRET);
        let mut engine = Engine { child: program.stderr(Stdio::piped()).spawn().unwrap(), url: String::new() };
        let mut log = BufReader::new(engine.child.stderr.take().unwrap()).lines().map_while(Result::ok);
        let address = log.find_map(|line| Some(line.split_once(" on http://")?.1.trim().to_string()));
        engine.url = format!("http://{}/repos", address.expect("the engine does not start"));
        // From here on it only talks about what went wrong.
        std::thread::spawn(move || log.for_each(|line| eprintln!("{line}")));
        engine
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Clone)]
struct Hub {
    http: Client,
    url: String,
}

impl Hub {
    /// Fails only if the engine is gone: whatever it does answer must be a yes.
    async fn send(&self, method: Method, path: &str, body: impl Into<Body>) -> anyhow::Result<Response> {
        let req = self.http.request(method, format!("{}/{path}", self.url)).bearer_auth(SECRET);
        let res = req.body(body).send().await?;
        let status = res.status();
        assert!(status.is_success(), "{path}: {status} {:?}", res.text().await);
        Ok(res)
    }

    /// Download `want` into `repo`.
    async fn fetch(&self, project: &str, repo: &Repo, want: &[ChangesetId], have: &[ChangesetId]) -> anyhow::Result<()> {
        let body = json!({ "want": want, "have": have }).to_string();
        let res = self.send(Method::POST, &format!("{project}/fetch"), body).await?;
        repo.receive_pack(res.bytes_stream().map_err(std::io::Error::other)).await?;
        Ok(())
    }
}

struct Rng(blake3::OutputReader);

impl Rng {
    fn new(seed: u64, who: usize) -> Rng {
        Rng(blake3::Hasher::new().update(&seed.to_le_bytes()).update(&who.to_le_bytes()).finalize_xof())
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut bytes = vec![0; len];
        self.0.fill(&mut bytes);
        bytes
    }

    fn below(&mut self, n: u64) -> u64 {
        u64::from_le_bytes(self.bytes(8).try_into().unwrap()) % n
    }
}

/// Changes on their way to the engine.
enum Sent {
    /// Where the two branches go.
    Push([ChangesetId; 2]),
    /// The second branch into the first.
    Merge,
}

/// Has two branches of a project to themselves.
struct Person {
    repo: Repo,
    _home: TempDir,
    project: String,
    branches: [String; 2],
    rng: Rng,
    /// Heads of both branches as of the last answer.
    confirmed: [ChangesetId; 2],
    /// Sent since then.
    sent: Option<Sent>,
    answers: usize,
}

impl Person {
    /// A new changeset on `parent`, for one of the two branches.
    fn commit(&mut self, side: usize, parent: ChangesetId) -> ChangesetId {
        let branch = &self.branches[side];
        // From empty files to some that take several writes.
        let files: Vec<_> = (0..1 + self.rng.below(4))
            .map(|_| {
                let len = self.rng.below(64) << self.rng.below(11);
                (format!("{side}/{}", self.rng.below(8)), Some(self.rng.bytes(len as usize)))
            })
            .collect();
        self.repo.reset_branch(branch, parent).unwrap();
        self.repo.commit_files(branch, &files, Author::Human, "edit").unwrap().id
    }

    async fn step(&mut self, hub: &Hub) -> anyhow::Result<()> {
        let [a, b] = self.confirmed;
        // The engine made this one, by merging.
        if a != NONE && !self.repo.store().contains(&a.into()) {
            hub.fetch(&self.project, &self.repo, &[a], &[b]).await?;
        }
        // A deleted branch comes back with its history, or merging it would conflict.
        let on_b = if b == NONE { self.repo.head(&self.branches[1]).unwrap() } else { b };
        let action = self.rng.below(6);
        let next = match action {
            0 if a != NONE && b != NONE => return self.merge(hub).await,
            1 if a != NONE => {
                let before = self.repo.load_changeset(&a).unwrap().parents.first().copied();
                [self.commit(0, before.unwrap_or(NONE)), b]
            }
            2 if b != NONE => [a, NONE],
            3 => [a, self.commit(1, on_b)],
            4 => [self.commit(0, a), b],
            _ => [self.commit(0, a), self.commit(1, on_b)],
        };
        let objects = self.repo.objects(&self.repo.range(&next, &[a, b]).unwrap()).unwrap();
        let pack = Body::wrap_stream(self.repo.send_pack(objects));
        hub.send(Method::POST, &format!("{}/objects", self.project), pack).await?;

        let moves = self.branches.iter().zip([a, b].into_iter().zip(next)).filter(|(_, (old, new))| old != new);
        let updates = moves.map(|(branch, (old, new))| json!({ "branch": branch, "old": old, "new": new, "force": action == 1 }));
        let body = json!({ "updates": updates.collect::<Vec<_>>() }).to_string();
        self.sent = Some(Sent::Push(next));
        hub.send(Method::POST, &format!("{}/push", self.project), body).await?;
        self.answered(next);
        Ok(())
    }

    async fn merge(&mut self, hub: &Hub) -> anyhow::Result<()> {
        let [a, b] = self.confirmed;
        let body = json!({ "source": b, "into": self.branches[0], "expected": a, "message": "merge" }).to_string();
        self.sent = Some(Sent::Merge);
        let mut merged: Value = hub.send(Method::POST, &format!("{}/merge", self.project), body).await?.json().await?;
        self.answered([serde_json::from_value(merged["head"].take())?, b]);
        Ok(())
    }

    fn answered(&mut self, heads: [ChangesetId; 2]) {
        (self.confirmed, self.sent) = (heads, None);
        self.answers += 1;
    }
}

/// Both branches of everybody are where they were confirmed, or both where they
/// were sent since then. All of their history can be downloaded and read.
async fn check(hub: &Hub, project: &str, people: &mut [Person]) {
    let mut refs: Value = hub.send(Method::GET, &format!("{project}/refs"), "").await.unwrap().json().await.unwrap();
    let branches: BTreeMap<String, ChangesetId> = serde_json::from_value(refs["branches"].take()).unwrap();
    let heads: Vec<ChangesetId> = branches.values().copied().collect();
    let (_tmp, copy) = local();
    hub.fetch(project, &copy, &heads, &[]).await.unwrap();
    for id in copy.objects(&copy.range(&heads, &[]).unwrap()).unwrap() {
        assert!(copy.store().verify(&id).unwrap());
    }
    for p in people.iter_mut().filter(|p| p.project == project) {
        let now = p.branches.each_ref().map(|b| branches.get(b).copied().unwrap_or(NONE));
        let arrived = match p.sent.take() {
            Some(Sent::Push(heads)) => now == heads,
            Some(Sent::Merge) => now[1] == p.confirmed[1] && copy.load_changeset(&now[0]).is_ok_and(|cs| cs.parents == p.confirmed),
            None => false,
        };
        assert!(arrived || now == p.confirmed, "{:?} are at {now:?}, confirmed was {:?}", p.branches, p.confirmed);
        p.confirmed = now;
    }
}

/// An empty repository. It need not survive a crash.
fn local() -> (TempDir, Repo) {
    let tmp = tempfile::tempdir().unwrap();
    let repo = Repo::open_with(tmp.path().join("vcs"), RepoOptions { fsync: false, ..Default::default() }).unwrap();
    (tmp, repo)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn whatever_was_confirmed_survives_a_crash() {
    let seed = std::env::var("CRASH_SEED").map_or_else(|_| now_ms(), |seed| seed.parse().unwrap());
    println!("CRASH_SEED={seed}");
    let mut rng = Rng::new(seed, PEOPLE);
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let http = Client::new();
    let start = || {
        let engine = Engine::start(&data);
        let hub = Hub { http: http.clone(), url: engine.url.clone() };
        (engine, hub)
    };
    let projects: Vec<String> = (0..PROJECTS).map(|n| format!("00000000-0000-4000-8000-{n:012}")).collect();
    let mut people: Vec<Person> = (0..PEOPLE)
        .map(|n| {
            let (_home, repo) = local();
            let branches = ["a", "b"].map(|side| format!("person{n}/{side}"));
            branches.iter().for_each(|b| drop(repo.create_empty_branch(b, None).unwrap()));
            let project = projects[n % PROJECTS].clone();
            Person { repo, _home, project, branches, rng: Rng::new(seed, n), confirmed: [NONE; 2], sent: None, answers: 0 }
        })
        .collect();

    let (engine, hub) = start();
    for project in &projects {
        hub.send(Method::PUT, project, "").await.unwrap();
    }
    drop(engine);
    for round in 0..ROUNDS {
        let (mut engine, hub) = start();
        for project in &projects {
            check(&hub, project, &mut people).await;
        }
        let working = people.into_iter().map(|mut p| {
            let hub = hub.clone();
            tokio::spawn(async move {
                while p.step(&hub).await.is_ok() {}
                p
            })
        });
        let working: Vec<_> = working.collect();
        sleep(Duration::from_millis(rng.below(60))).await;
        assert!(!working.iter().any(|w| w.is_finished()), "somebody lost the engine before it was killed");
        if round % 3 == 2 {
            // Asked to stop it saves its index, which the next start relies on.
            // Sometimes the kill comes in the middle of that.
            // SAFETY: a signal to our own child, which was not waited for yet.
            unsafe { libc::kill(engine.child.id() as i32, libc::SIGTERM) };
            sleep(Duration::from_millis(rng.below(30))).await;
        }
        engine.child.kill().unwrap();
        people = join_all(working).await.into_iter().map(Result::unwrap).collect();
        let (answers, open) = (people.iter().map(|p| p.answers).sum::<usize>(), people.iter().filter(|p| p.sent.is_some()).count());
        println!("round {round}: {answers} answers so far, {open} still open");
    }

    let (_engine, hub) = start();
    for project in &projects {
        check(&hub, project, &mut people).await;
        for p in people.iter_mut().filter(|p| p.project == *project) {
            p.step(&hub).await.unwrap();
        }
        check(&hub, project, &mut people).await;
    }
}
