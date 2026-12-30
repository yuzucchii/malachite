//! # mlc-engine — the repositories behind a hub
//!
//! A thin HTTP server over [`mlc_vcs`], one repository per project. The hub is
//! its only client: it decides who may do what, then asks here. So the engine
//! knows no users. It listens on loopback, wants the shared secret with every
//! request, and still trusts nothing that is sent to it: uploaded history is
//! checked before a branch moves to it.
//!
//! `rev` is a branch or a full changeset id. Answers for full ids never change.
//! Errors are `{"error":{"code","message"}}`, conflicts add `"paths"`.

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::http::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use futures::{TryStreamExt, stream};
use mlc_protocol::{Author, ChangesetId, now_ms};
use mlc_vcs::{Changeset, EntryKind, MAIN_BRANCH, PACK_TYPE, RefUpdate, Repo, RepoOptions, VcsError};
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::spawn_blocking;

/// Repositories kept open. Opening one again takes milliseconds.
const MAX_OPEN: usize = 64;
/// Requests of one project that work at the same time. The others wait in line,
/// without a thread: those are for all projects. What is uploaded is stored without
/// a turn, but the repository takes only two uploads at a time.
const TURNS: u32 = 4;
/// For [`RepoOptions::max_unpacked`]: a few megabytes could unpack to terabytes.
const MAX_UNPACKED: u64 = 4 << 30;
/// For [`RepoOptions::max_work`]: some seconds.
const MAX_WORK: u64 = 10_000_000_000;
/// Changesets that one comparison describes, in bytes.
const MAX_COMPARED: usize = 32 << 20;
/// Folders of deleted projects start with this until their files are gone.
const DELETED: &str = ".deleted-";

type Result<T, E = Error> = std::result::Result<T, E>;
type Ctx = State<Arc<Engine>>;

pub struct Engine {
    data: PathBuf,
    secret: blake3::Hash,
    /// Open repositories and when each was last used.
    open: Mutex<HashMap<String, (Repo, Instant)>>,
    /// The turns of every project that somebody works on or waits for.
    turns: Mutex<HashMap<String, Arc<Semaphore>>>,
    /// Two engines on one folder would not see each other's writes.
    _lock: File,
}

impl Engine {
    /// Serve the repositories in the folder `data`. If it is missing, it is
    /// created for this user only: private projects are in it.
    pub fn open(data: &FsPath, secret: &str) -> anyhow::Result<Arc<Engine>> {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(data)?;
        let lock = File::create(data.join("engine.lock"))?;
        lock.try_lock().map_err(|e| anyhow::anyhow!("{} is in use by another engine: {e}", data.display()))?;
        for e in std::fs::read_dir(data)? {
            let e = e?;
            if e.file_name().to_string_lossy().starts_with(DELETED) {
                remove(&e.path());
            }
        }
        let secret = blake3::hash(secret.as_bytes());
        Ok(Arc::new(Engine { data: data.to_path_buf(), secret, open: Mutex::default(), turns: Mutex::default(), _lock: lock }))
    }

    /// Save the index of every open project: the next start is fast. This is for
    /// the end of the program, when somebody may still be using them.
    pub fn close(&self) {
        let open: Vec<_> = self.open.lock().drain().collect();
        for (id, (repo, _)) in open {
            if repo.store().objects_since_checkpoint() > 0
                && let Err(e) = repo.store().checkpoint()
            {
                tracing::warn!("the index of project {id} is not saved: {e}");
            }
        }
    }

    /// Wait for `n` of a project's turns.
    async fn turns(&self, id: &str, n: u32) -> OwnedSemaphorePermit {
        let turns = {
            let mut all = self.turns.lock();
            all.retain(|_, turns| Arc::strong_count(turns) > 1);
            all.entry(id.to_string()).or_insert_with(|| Arc::new(Semaphore::new(TURNS as usize))).clone()
        };
        turns.acquire_many_owned(n).await.expect("nobody closes it")
    }

    /// Folder of a project. Its id is a UUID and nothing else gets near a path.
    fn dir(&self, id: &str) -> Result<PathBuf> {
        let ok = id.len() == 36 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'));
        if ok { Ok(self.data.join(id)) } else { Err(Error::bad_request("the project id is not a lowercase UUID")) }
    }

    fn repo(&self, id: &str, create: bool) -> Result<Repo> {
        let dir = self.dir(id)?;
        if let Some((repo, used)) = self.open.lock().get_mut(id) {
            *used = Instant::now();
            return Ok(repo.clone());
        }
        if !create && !dir.is_dir() {
            return Err(VcsError::NotFound(format!("project {id}")).into());
        }
        let repo = Repo::open_with(dir, RepoOptions { max_unpacked: MAX_UNPACKED, max_work: MAX_WORK, ..RepoOptions::default() })?;
        let mut open = self.open.lock();
        open.insert(id.to_string(), (repo.clone(), Instant::now()));
        let oldest = open.iter().min_by_key(|(_, (_, used))| *used).map(|(id, _)| id.clone());
        let closed = oldest.filter(|_| open.len() > MAX_OPEN).and_then(|id| open.remove(&id));
        drop(open);
        drop(closed); // writes its index, which others need not wait for
        Ok(repo)
    }

    /// Needs all turns of the project, so nobody opens it meanwhile.
    fn delete(&self, id: &str) -> Result<()> {
        let dir = self.dir(id)?;
        let gone = self.data.join(format!("{DELETED}{id}-{}", now_ms()));
        // In one step it is no project any more. Then its files go, one by one.
        // Who is still reading keeps what is open.
        let open = self.open.lock().remove(id);
        let renamed = std::fs::rename(&dir, &gone);
        drop(open);
        if let Err(e) = renamed
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(VcsError::IoPlain(e).into());
        }
        self.sync()?;
        remove(&gone);
        Ok(())
    }

    /// Which projects there are is on disk before anybody is told.
    fn sync(&self) -> Result<()> {
        Ok(File::open(&self.data).and_then(|data| data.sync_all()).map_err(VcsError::IoPlain)?)
    }
}

/// Remove the files of a deleted project. What stays is for the next start.
fn remove(gone: &FsPath) {
    if let Err(e) = std::fs::remove_dir_all(gone)
        && e.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!("{} is not removed yet: {e}", gone.display());
    }
}

/// Every route of the engine.
pub fn router(engine: Arc<Engine>) -> Router {
    let project = put(create).delete(delete);
    Router::new()
        .route("/repos/{id}", project.clone())
        .route("/repos/{id}/", project)
        .route("/repos/{id}/refs", get(refs))
        .route("/repos/{id}/fetch", post(fetch))
        .route("/repos/{id}/objects", post(objects))
        .route("/repos/{id}/inspect", post(inspect))
        .route("/repos/{id}/push", post(push))
        .route("/repos/{id}/merge", post(merge))
        .route("/repos/{id}/log", get(log))
        .route("/repos/{id}/tree", get(tree))
        .route("/repos/{id}/blob", get(blob))
        .route("/repos/{id}/changeset/{changeset}", get(changeset))
        .route("/repos/{id}/compare", get(compare))
        .layer(from_fn_with_state(engine.clone(), guard))
        .with_state(engine)
}

/// Lets nobody in without the secret, and gives axum's own refusals (malformed
/// query, unknown route) the shape of ours.
async fn guard(State(engine): Ctx, req: Request, next: Next) -> Response {
    let token = req.headers().get(AUTHORIZATION).and_then(|v| v.as_bytes().strip_prefix(b"Bearer "));
    // Comparing hashes takes the same time wherever they differ.
    if token.is_none_or(|t| blake3::hash(t) != engine.secret) {
        return Error::new(StatusCode::UNAUTHORIZED, "unauthorized", "wrong or missing secret").into_response();
    }
    let res = next.run(req).await;
    if !res.status().is_client_error() || res.headers().get(CONTENT_TYPE).is_some_and(|t| t == "application/json") {
        return res;
    }
    let status = res.status();
    let text = to_bytes(res.into_body(), 4096).await.unwrap_or_default();
    let code = if status == StatusCode::NOT_FOUND { "not_found" } else { "bad_request" };
    Error::new(status, code, format!("{status}: {}", String::from_utf8_lossy(&text))).into_response()
}

/// Work on a project off the async threads, once it is its turn.
async fn in_turn<T: Send + 'static>(
    engine: Arc<Engine>,
    id: String,
    turns: u32,
    work: impl FnOnce(&Engine, &str) -> Result<T> + Send + 'static,
) -> Result<T> {
    let turns = engine.turns(&id, turns).await;
    let work = move || {
        let _turns = turns; // until the work ends, even if nobody waits for it any more
        work(&engine, &id)
    };
    spawn_blocking(work).await?
}

/// Work on a project's repository.
async fn with<T: Send + 'static>(
    State(engine): Ctx,
    Path(id): Path<String>,
    work: impl FnOnce(&Repo) -> mlc_vcs::Result<T> + Send + 'static,
) -> Result<T> {
    in_turn(engine, id, 1, |engine, id| Ok(work(&engine.repo(id, false)?)?)).await
}

/// Like [`with`], for an answer in JSON. A long one takes time to write, so that
/// is part of the work.
async fn answer<T: Serialize>(
    ctx: Ctx,
    id: Path<String>,
    work: impl FnOnce(&Repo) -> mlc_vcs::Result<T> + Send + 'static,
) -> Result<Response> {
    with(ctx, id, |repo| Ok(Json(work(repo)?).into_response())).await
}

fn parse<T: DeserializeOwned>(body: &[u8]) -> Result<T> {
    serde_json::from_slice(body).map_err(|e| Error::bad_request(e.to_string()))
}

fn done() -> Json<Value> {
    Json(json!({ "ok": true }))
}

// ───────────────────────────── projects ─────────────────────────────

async fn create(State(engine): Ctx, Path(id): Path<String>) -> Result<Json<Value>> {
    in_turn(engine, id, 1, |engine, id| engine.repo(id, true).and_then(|_| engine.sync())).await?;
    Ok(done())
}

async fn delete(State(engine): Ctx, Path(id): Path<String>) -> Result<Json<Value>> {
    in_turn(engine, id, TURNS, Engine::delete).await?;
    Ok(done())
}

// ───────────────────────────── exchange ─────────────────────────────

fn heads(repo: &Repo) -> BTreeMap<String, ChangesetId> {
    repo.branches().into_iter().filter(|b| b.head != ChangesetId::NULL).map(|b| (b.name, b.head)).collect()
}

async fn refs(ctx: Ctx, id: Path<String>) -> Result<Response> {
    answer(ctx, id, |repo| Ok(json!({ "default_branch": MAIN_BRANCH, "branches": heads(repo) }))).await
}

#[derive(Deserialize)]
struct Fetch {
    want: Vec<ChangesetId>,
    #[serde(default)]
    have: Vec<ChangesetId>,
}

async fn fetch(ctx: Ctx, id: Path<String>, body: Bytes) -> Result<Response> {
    let Fetch { want, have } = parse(&body)?;
    let pack = with(ctx, id, move |repo| {
        // What no branch reaches was dropped, or never accepted: not for download.
        let heads: Vec<ChangesetId> = heads(repo).into_values().collect();
        if let Some(id) = repo.range(&want, &heads)?.first() {
            return Err(VcsError::NotFound(format!("changeset {id} on any branch")));
        }
        Ok(repo.send_pack(repo.objects(&repo.range(&want, &have)?)?))
    });
    Ok(([(CONTENT_TYPE, PACK_TYPE)], Body::from_stream(pack.await?)).into_response())
}

async fn objects(ctx: Ctx, Path(id): Path<String>, body: Body) -> Result<Json<Value>> {
    let repo = with(ctx.clone(), Path(id.clone()), |repo| Ok(repo.clone())).await?;
    let received = repo.receive_pack(body.into_data_stream().map_err(io::Error::other)).await;
    // If the project was deleted meanwhile, that is the answer, even if there is
    // a new one with its id.
    let same = with(ctx, Path(id), move |now| Ok(std::ptr::eq(now.store(), repo.store()))).await?;
    if !same {
        return Err(VcsError::NotFound("the project was deleted".into()).into());
    }
    Ok(Json(json!({ "received": received? })))
}

#[derive(Deserialize)]
struct Updates {
    updates: Vec<RefUpdate>,
}

async fn inspect(ctx: Ctx, id: Path<String>, body: Bytes) -> Result<Response> {
    let Updates { updates } = parse(&body)?;
    answer(ctx, id, move |repo| Ok(BTreeMap::from([("updates", repo.inspect(&updates)?)]))).await
}

async fn push(ctx: Ctx, id: Path<String>, body: Bytes) -> Result<Json<Value>> {
    let Updates { updates } = parse(&body)?;
    with(ctx, id, move |repo| repo.push(&updates)).await?;
    Ok(done())
}

#[derive(Deserialize)]
struct Merge {
    source: ChangesetId,
    into: String,
    expected: ChangesetId,
    message: String,
}

async fn merge(ctx: Ctx, id: Path<String>, body: Bytes) -> Result<Response> {
    let m: Merge = parse(&body)?;
    let merge = move |repo: &Repo| {
        let merged = repo.merge_clean(&m.source, &m.into, m.expected, Author::Human, &m.message)?;
        Ok(json!({ "head": merged.head, "fast_forward": merged.fast_forward }))
    };
    answer(ctx, id, merge).await
}

// ───────────────────────────── browsing ─────────────────────────────

fn describe(id: &ChangesetId, cs: &Changeset) -> Value {
    json!({
        "id": id,
        "parents": cs.parents,
        "author": cs.author,
        "branch": cs.branch,
        "message": cs.message,
        "time_ms": cs.time_ms,
        "files_changed": cs.files_changed,
    })
}

#[derive(Deserialize)]
struct LogQuery {
    #[serde(default)]
    rev: String,
    limit: Option<usize>,
    /// `next` of the page before.
    before: Option<String>,
}

async fn log(ctx: Ctx, id: Path<String>, Query(q): Query<LogQuery>) -> Result<Response> {
    let log = move |repo: &Repo| {
        let from = match q.before.as_deref().filter(|b| !b.is_empty()) {
            Some(ids) => ids.split(',').map(ChangesetId::from_hex).collect::<Option<Vec<_>>>(),
            None => Some(vec![repo.resolve(&q.rev)?]),
        };
        let from = from.ok_or_else(|| VcsError::Invalid("`before` is not a `next` of ours".into()))?;
        let page = repo.log_page(&from, q.limit.unwrap_or(50).clamp(1, 500))?;
        let changesets: Vec<Value> = page.changesets.iter().map(|(id, cs)| describe(id, cs)).collect();
        let next = page.next.iter().map(ChangesetId::to_hex).collect::<Vec<_>>().join(",");
        Ok(json!({ "changesets": changesets, "next": (!next.is_empty()).then_some(next) }))
    };
    answer(ctx, id, log).await
}

#[derive(Deserialize)]
struct At {
    rev: String,
    #[serde(default)]
    path: String,
}

#[derive(Serialize)]
struct Entry {
    name: String,
    kind: &'static str,
    exec: bool,
    size: u64,
}

async fn tree(ctx: Ctx, id: Path<String>, Query(at): Query<At>) -> Result<Response> {
    let describe = |(e, size): (mlc_vcs::TreeEntry, u64)| {
        let kind = match e.kind {
            EntryKind::File => "file",
            EntryKind::Dir => "dir",
            EntryKind::Symlink => "symlink",
        };
        Entry { name: e.name, kind, exec: e.exec, size }
    };
    let list = move |repo: &Repo| {
        let entries = repo.list_dir(&repo.resolve(&at.rev)?, &at.path)?;
        Ok(BTreeMap::from([("entries", entries.into_iter().map(describe).collect::<Vec<_>>())]))
    };
    answer(ctx, id, list).await
}

async fn blob(ctx: Ctx, id: Path<String>, Query(at): Query<At>) -> Result<Response> {
    let (size, file) = with(ctx, id, move |repo| repo.open_file(&repo.resolve(&at.rev)?, &at.path)).await?;
    // Piece by piece: a slow reader of a big file costs neither a thread nor much memory.
    let pieces = stream::try_unfold(file, |mut file| async {
        let read = move || {
            let mut piece = Vec::new();
            file.by_ref().take(256 << 10).read_to_end(&mut piece).map(|n| (n > 0).then_some((piece, file)))
        };
        spawn_blocking(read).await.map_err(io::Error::other)?
    });
    Ok(([(CONTENT_TYPE, "application/octet-stream".to_string()), (CONTENT_LENGTH, size.to_string())], Body::from_stream(pieces)).into_response())
}

async fn changeset(ctx: Ctx, Path((id, changeset)): Path<(String, String)>) -> Result<Response> {
    let show = move |repo: &Repo| {
        let id = repo.resolve(&changeset)?;
        let cs = repo.load_changeset(&id)?;
        let before = cs.parents.first().copied().unwrap_or(ChangesetId::NULL);
        Ok(json!({ "changeset": describe(&id, &cs), "files": repo.list_changes(&before, &id)? }))
    };
    answer(ctx, Path(id), show).await
}

#[derive(Deserialize)]
struct Compare {
    base: String,
    head: String,
}

async fn compare(ctx: Ctx, id: Path<String>, Query(q): Query<Compare>) -> Result<Response> {
    let compare = move |repo: &Repo| {
        let c = repo.compare(&repo.resolve(&q.base)?, &repo.resolve(&q.head)?)?;
        let mut size = 0;
        let describe = |id: &ChangesetId| {
            let cs = repo.load_changeset(id)?;
            let escaped = 5 * cs.message.bytes().filter(|b| *b < b' ').count(); // `\u0001` in JSON
            size += 300 + cs.author.len() + cs.branch.len() + cs.message.len() + escaped;
            if size > MAX_COMPARED {
                return Err(VcsError::TooLarge("more changesets or longer messages than one comparison can show".into()));
            }
            Ok(describe(id, &cs))
        };
        let changesets = c.changesets.iter().map(describe).collect::<mlc_vcs::Result<Vec<_>>>()?;
        Ok(json!({ "merge_base": c.merge_base, "changesets": changesets, "files": c.files, "conflicts": c.conflicts }))
    };
    answer(ctx, id, compare).await
}

// ───────────────────────────── errors ─────────────────────────────

pub struct Error {
    status: StatusCode,
    code: &'static str,
    message: String,
    /// Conflicting files, if that is the problem.
    paths: Option<Vec<String>>,
}

impl Error {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Error { status, code, message: message.into(), paths: None }
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", message)
    }

    fn internal(e: impl std::fmt::Display) -> Self {
        // The details (paths on this machine) are for the log only.
        tracing::error!("{e}");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "the engine failed; its log has the details")
    }
}

impl From<VcsError> for Error {
    fn from(e: VcsError) -> Self {
        let (status, code) = match &e {
            VcsError::NotFound(_) | VcsError::NoSuchBranch(_) | VcsError::NoLongerAvailable(_) => (StatusCode::NOT_FOUND, "not_found"),
            VcsError::Stale { .. } => (StatusCode::CONFLICT, "stale"),
            VcsError::NotFastForward(_) => (StatusCode::CONFLICT, "not_fast_forward"),
            VcsError::Conflict(_) => (StatusCode::CONFLICT, "conflict"),
            VcsError::Incomplete(_) => (StatusCode::UNPROCESSABLE_ENTITY, "incomplete"),
            VcsError::TooLarge(_) => (StatusCode::PAYLOAD_TOO_LARGE, "too_large"),
            VcsError::Invalid(_) | VcsError::InvalidPath(_) | VcsError::InvalidBranchName(_) => {
                (StatusCode::BAD_REQUEST, "bad_request")
            }
            _ => return Self::internal(e),
        };
        let message = e.to_string();
        let paths = if let VcsError::Conflict(paths) = e { Some(paths) } else { None };
        Error { paths, ..Self::new(status, code, message) }
    }
}

impl From<tokio::task::JoinError> for Error {
    fn from(e: tokio::task::JoinError) -> Self {
        Self::internal(e)
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let mut error = json!({ "code": self.code, "message": self.message });
        if let Some(paths) = self.paths {
            error["paths"] = json!(paths);
        }
        (self.status, Json(json!({ "error": error }))).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_projects_in_use_have_turns() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = Engine::open(tmp.path(), "").unwrap();
        let _held = engine.turns("held", 1).await;
        for n in 0..100 {
            drop(engine.turns(&n.to_string(), 1).await);
        }
        let turns = engine.turns.lock();
        assert_eq!((turns.len(), turns["held"].available_permits()), (2, 3));
    }

    #[test]
    fn nothing_that_is_sent_works_without_end() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = Engine::open(tmp.path(), "").unwrap().repo("7f3c1a52-0d6e-4f7a-9c55-1be2a4c3d901", true);
        let options = repo.ok().unwrap().options().clone();
        assert_eq!((options.max_unpacked, options.max_work), (MAX_UNPACKED, MAX_WORK));
    }
}
