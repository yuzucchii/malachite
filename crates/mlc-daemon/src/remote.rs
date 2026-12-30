//! A project on a hub: clone, push and pull (docs/specs/remotes.md).
//!
//! The setting `vcs.remote.<category>` remembers which project it is ([`Remote`]); the token store keeps one access token
//! per hub. What a branch has on the hub is the branch `hub/<name>` here, and goes into ours like every other branch
//! (`crate::merges`). A hub is not trusted: its history is checked before a branch moves to it ([`Repo::push`]), its words
//! cannot do anything to a terminal, and a token goes to the hub it belongs to and nowhere else, encrypted.

use crate::core::{Core, RpcResult, blocking, vcs_err};
use crate::handlers::detached;
use crate::ops::{self, NewCategory};
use crate::{chordinator, git_sync, merges};
use futures::{StreamExt, TryStreamExt};
use mlc_auth::TokenSet;
use mlc_protocol::*;
use mlc_vcs::{MAIN_BRANCH, PACK_TYPE, RefUpdate, Repo, VcsError};
use reqwest::header::{CONTENT_TYPE, HeaderValue, LOCATION};
use reqwest::{Body, RequestBuilder, StatusCode, Url, redirect};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot::{self, error::TryRecvError};

/// Time for an answer that needs no big transfer.
const ANSWER: Duration = Duration::from_secs(120);
/// Size of such an answer.
const MAX_ANSWER: usize = 16 << 20;
/// Changes that a hub lets us name as known.
const MAX_HAVE: usize = 10_000;

/// The project on a hub that a category belongs to.
#[derive(Default, Serialize, Deserialize)]
struct Remote {
    /// `https://host/<owner>/<project>`
    url: String,
    /// Where each branch was on the hub when we last pushed or pulled anything, if a branch of ours has that, too. After
    /// that every place that it had left behind by then, because somebody dropped history.
    #[serde(default)]
    seen: HashMap<String, Vec<ChangesetId>>,
}

impl Remote {
    fn seen(&self, branch: &str) -> Vec<ChangesetId> { self.seen.get(branch).cloned().unwrap_or_default() }

    /// The branches of the hub are at `heads` now.
    fn saw(&mut self, repo: &Repo, heads: &HashMap<String, ChangesetId>) {
        let mut new = heads.clone();
        new.retain(|branch, head| self.seen(branch).first() != Some(&*head) && repo.load_changeset(head).is_ok());
        let ours: Vec<ChangesetId> = repo.branches().into_iter().map(|b| b.head).collect();
        let theirs: Vec<ChangesetId> = new.values().copied().collect();
        // If a hub has left out a part of their history, none of them is on a branch of ours.
        let not_ours = HashSet::<ChangesetId>::from_iter(repo.range(&theirs, &ours).unwrap_or(theirs));
        for (branch, head) in new.into_iter().filter(|(_, head)| !not_ours.contains(head)) {
            let seen = self.seen.entry(branch).or_default();
            // If the branch went on from there it left nothing behind. One place too many does no harm.
            if seen.first().is_some_and(|last| repo.is_ancestor(last, &head).unwrap_or(false)) {
                seen.remove(0);
            }
            seen.insert(0, head);
        }
    }

    /// What need not travel again when `branch` is pulled; its own last head comes first. All of this was on a branch of
    /// ours, so whatever it needs is here, too.
    fn have(&self, branch: &str) -> Vec<ChangesetId> {
        let mut named = HashSet::new();
        let seen = self.seen.get(branch).into_iter().chain(self.seen.values()).flatten().copied();
        seen.filter(|id| named.insert(*id)).take(MAX_HAVE).collect()
    }
}

pub(crate) fn setting(category: CategoryId) -> String { format!("vcs.remote.{category}") }

fn load(core: &Core, category: CategoryId) -> RpcResult<Option<Remote>> {
    Ok(core.store.get_setting(&setting(category))?.and_then(|v| serde_json::from_value(v).ok()))
}

fn connected(core: &Core, category: CategoryId) -> RpcResult<Remote> {
    load(core, category)?.ok_or_else(|| RpcError::bad_request("this project is not on a hub yet. Connect it: `mlc vcs remote <project> https://<hub>/<owner>/<project>`"))
}

/// Unless the project was deleted meanwhile. Nobody can do that while `cats` is locked.
fn save(core: &Core, category: CategoryId, remote: &Remote) -> RpcResult<()> {
    let cats = core.cats.read();
    if cats.contains_key(&category) {
        core.store.set_setting(&setting(category), &json!(remote))?;
    }
    Ok(())
}

/// The address of a hub, or of a project there.
fn parse(url: &str) -> RpcResult<Url> {
    let url = Url::parse(url.trim()).ok().filter(|u| u.has_host());
    let mut url = url.ok_or_else(|| RpcError::bad_request("that is not the address of a hub: it looks like https://hub.example.com"))?;
    if url.scheme() != "https" && !(url.scheme() == "http" && is_local(&url)) {
        return Err(RpcError::bad_request("a hub's address starts with https://: anybody on the way could read your access token otherwise"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(RpcError::bad_request("leave the name and password out of the address and use `mlc login <hub>`"));
    }
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

/// The address of a project, also if it is that of a page in it (`…/pulls/3`).
fn parse_project(url: &str) -> RpcResult<Url> {
    let mut url = parse(url)?;
    let path = url.path().split('/').filter(|n| !n.is_empty()).take(2).collect::<Vec<_>>().join("/");
    if !path.contains('/') {
        return Err(RpcError::bad_request("a project's address looks like https://host/owner/project"));
    }
    url.set_path(&path);
    Ok(url)
}

fn is_local(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
    host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Where the token store keeps the token for the hub of `url`. One that was given for https never goes out over http.
fn account(url: &Url) -> ProviderId { ProviderId::Custom(format!("hub:{}", url.origin().ascii_serialization())) }

pub(crate) fn login(core: &Core, url: &str, token: &str) -> RpcResult<()> {
    let account = account(&parse(url)?);
    let token = token.trim();
    let stored = if token.is_empty() {
        core.auth.logout(&account).map(|_| ())
    } else if token.bytes().all(|b| b.is_ascii_graphic()) {
        core.auth.store_tokens(&account, TokenSet::api_key(token))
    } else {
        return Err(RpcError::bad_request("that does not look like an access token"));
    };
    stored.map_err(RpcError::internal)
}

pub(crate) async fn remote(core: &Core, category: CategoryId, url: Option<String>) -> RpcResult<Option<String>> {
    let rt = core.cat_rt(category)?;
    if let Some(url) = url {
        let _one = rt.exchange.lock().await;
        if url.trim().is_empty() {
            core.store.delete_setting(&setting(category))?;
        } else {
            // The project may only have moved, so we still know what was dropped there.
            let known = load(core, category)?.unwrap_or_default();
            save(core, category, &Remote { url: address(&parse_project(&url)?), ..known })?;
        }
    }
    Ok(load(core, category)?.map(|r| r.url))
}

fn address(url: &Url) -> String { url.as_str().trim_end_matches('/').to_string() }

// ───────────────────────────── talking to a hub ─────────────────────────────

/// One project on a hub.
struct Hub {
    http: reqwest::Client,
    url: Url,
    token: Option<String>,
}

impl Hub {
    async fn new(core: &Core, url: &str) -> RpcResult<Hub> {
        let url = parse_project(url)?;
        let http = reqwest::Client::builder()
            .user_agent(concat!("malachite/", env!("CARGO_PKG_VERSION")))
            .redirect(redirect::Policy::none()) // it would take the token somewhere else
            .connect_timeout(Duration::from_secs(20))
            .tcp_keepalive(Duration::from_secs(30));
        // A proxy could read what goes to this machine without encryption.
        let http = if is_local(&url) { http.no_proxy() } else { http };
        // Public projects can be read without one.
        let token = core.auth.credential(&account(&url)).await.ok().map(|c| c.token);
        Ok(Hub { http: http.build().map_err(RpcError::internal)?, url, token })
    }

    fn at(&self, op: &str) -> String { format!("{}/vcs/{op}", address(&self.url)) }

    fn origin(&self) -> String { self.url.origin().ascii_serialization() }

    async fn send(&self, req: RequestBuilder) -> RpcResult<reqwest::Response> {
        let req = if let Some(t) = &self.token { req.bearer_auth(t) } else { req };
        req.send().await.map_err(unreachable)
    }

    /// `res`, or why the hub refuses.
    async fn accepted(&self, res: reqwest::Response) -> RpcResult<reqwest::Response> {
        let status = res.status();
        if status.is_success() {
            return Ok(res);
        }
        let moved = |to: &HeaderValue| Some(self.url.join(to.to_str().ok()?).ok()?.as_str().strip_suffix("/vcs/refs")?.to_string());
        let moved = res.headers().get(LOCATION).and_then(moved);
        let error = body::<Value>(res).await.unwrap_or_default()["error"].take();
        let said = match (moved, error["code"].as_str(), error["message"].as_str()) {
            (Some(to), ..) => format!("the project has moved to {to}: use that address if you trust it"),
            (_, Some("stale"), _) => "somebody else pushed to this branch at the same moment, so yours was not taken: pull, then push again".into(),
            (.., Some(message)) => harmless(message),
            _ if status.is_client_error() => format!("the hub refused that and changed nothing ({status})"),
            _ => format!("the hub failed ({status})"),
        };
        let code = match status {
            StatusCode::UNAUTHORIZED => ErrorCode::Unauthorized,
            StatusCode::FORBIDDEN => ErrorCode::PermissionDenied,
            StatusCode::NOT_FOUND => ErrorCode::NotFound,
            StatusCode::CONFLICT => ErrorCode::Conflict,
            s if s.is_client_error() => ErrorCode::BadRequest,
            _ => ErrorCode::Unavailable,
        };
        let sign_in = if code == ErrorCode::Unauthorized { format!(" (sign in: `mlc login {}`)", self.origin()) } else { String::new() };
        Err(RpcError::new(code, said + &sign_in))
    }

    /// For what moves no branch.
    async fn ask(&self, req: RequestBuilder) -> RpcResult<reqwest::Response> {
        let res = async { self.accepted(self.send(req).await?).await };
        res.await.map_err(unchanged)
    }

    async fn branches(&self) -> RpcResult<HashMap<String, ChangesetId>> {
        #[derive(Deserialize)]
        struct Refs {
            branches: HashMap<String, ChangesetId>,
        }
        let refs = async { body::<Refs>(self.accepted(self.send(self.http.get(self.at("refs")).timeout(ANSWER)).await?).await?).await };
        let refs = refs.await.map_err(|e| match e.code {
            ErrorCode::NotFound => {
                let (url, origin) = (address(&self.url), self.origin());
                RpcError::new(e.code, format!("there is no Malachite project at {url}. Check the address; if the project is private, sign in first: `mlc login {origin}`"))
            }
            _ => unchanged(e),
        });
        let mut branches = refs?.branches;
        // The null id means "no branch". Taken for a head it would delete ours.
        branches.retain(|_, head| *head != ChangesetId::NULL);
        Ok(branches)
    }

    /// Ask for what `theirs` has and `have` does not: the answer is a pack.
    async fn fetch(&self, theirs: ChangesetId, have: Vec<ChangesetId>) -> RpcResult<reqwest::Response> {
        let req = self.http.post(self.at("fetch")).json(&json!({ "want": [theirs], "have": have }));
        let res = tokio::time::timeout(ANSWER, self.ask(req)).await;
        let res = res.unwrap_or_else(|_| Err(RpcError::new(ErrorCode::Unavailable, "the hub does not answer. Nothing was changed")));
        res.map_err(|e| match e.code {
            ErrorCode::NotFound => RpcError::new(e.code, "the branch changed on the hub at the same moment. Nothing was changed here: try again"),
            _ => e,
        })
    }
}

/// A JSON answer. Whatever answers there could send anything, and for ever.
async fn body<T: serde::de::DeserializeOwned>(mut res: reqwest::Response) -> RpcResult<T> {
    let mut body = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(unreachable)? {
        body.extend(chunk);
        if body.len() > MAX_ANSWER {
            return Err(RpcError::new(ErrorCode::Unavailable, "the answer of the hub is too long"));
        }
    }
    serde_json::from_slice(&body).map_err(|_| RpcError::not_found("a Malachite hub"))
}

/// What a hub says, without what would steer a terminal or turn the direction of writing.
fn harmless(said: &str) -> String {
    let steers = |c: char| {
        c.is_control() || matches!(c, '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{e0000}'..='\u{e007f}')
    };
    said.chars().map(|c| if steers(c) { ' ' } else { c }).take(500).collect()
}

fn unreachable(e: reqwest::Error) -> RpcError {
    let host = e.url().map(|url| url.authority().to_string()).unwrap_or_default();
    let is_connect = e.is_connect();
    let e = anyhow::Error::new(e);
    let cause = e.root_cause();
    let what = if is_connect {
        format!("cannot reach the hub at {host} ({cause}): check your network and the address")
    } else {
        format!("the connection to the hub broke off ({cause})")
    };
    RpcError::new(ErrorCode::Unavailable, what)
}

/// `e`, and what it means if that is no answer of the hub.
fn unanswered(e: RpcError, so: &str) -> RpcError {
    if e.code == ErrorCode::Unavailable { RpcError::new(e.code, format!("{}. {so}", e.message.trim_end_matches('.'))) } else { e }
}

fn unchanged(e: RpcError) -> RpcError { unanswered(e, "Nothing was changed") }

/// Why nothing came of what the hub sent: because of what it is, or of our own disk.
fn unusable(e: VcsError) -> RpcError {
    if let VcsError::Io { source, .. } | VcsError::IoPlain(source) = &e {
        return RpcError::internal(format!("what the hub sent cannot be stored here, so nothing was changed: {source}"));
    }
    let e = vcs_err(e);
    RpcError::new(e.code, format!("what the hub sent cannot be used, so nothing was changed: {}", e.message))
}

/// The branch here that has what `branch` has on the hub.
fn on_hub(branch: &str) -> String { format!("hub/{branch}") }

/// `branch` is at `head` on the hub. Fails if that history is not complete and safe.
fn track(repo: &Repo, branch: &str, head: ChangesetId) -> Result<(), VcsError> {
    let branch = on_hub(branch);
    let old = repo.head(&branch).unwrap_or(ChangesetId::NULL);
    if old == head { Ok(()) } else { repo.push(&[RefUpdate { branch, old, new: head, force: true }]).map(drop) }
}

/// Fails if the hub has dropped history of `branch` that `ours` still has, or has again since an older branch was merged:
/// it must not come back by accident. `seen` is where the branch was there, `theirs` is where it is now.
fn check_dropped(repo: &Repo, branch: &str, mut seen: Vec<ChangesetId>, ours: ChangesetId, theirs: ChangesetId) -> RpcResult<()> {
    let only_ours = |there: &[ChangesetId]| repo.range(&[ours], there).map_err(vcs_err);
    let not_there = only_ours(&[theirs])?;
    seen.push(theirs);
    let never_there: HashSet<ChangesetId> = only_ours(&seen)?.into_iter().collect();
    let Some(id) = not_there.iter().find(|id| !never_there.contains(id)) else { return Ok(()) };
    let message = format!(
        "the hub dropped changes of `{branch}` that yours still has, like {} (somebody used push --force, or this is another copy of the project). Yours was not changed",
        id.short()
    );
    Err(RpcError::new(ErrorCode::Dropped, message))
}

// ───────────────────────────── push ─────────────────────────────

pub(crate) async fn push(core: &Core, category: CategoryId, branch: String, changeset: ChangesetId, force: bool, signature: Option<Signature>) -> RpcResult<Response> {
    let rt = core.cat_rt(category)?;
    let _one = rt.exchange.lock().await;
    let mut remote = connected(core, category)?;
    let hub = Hub::new(core, &remote.url).await?;
    let heads = hub.branches().await?;
    let old = heads.get(&branch).copied().unwrap_or(ChangesetId::NULL);
    // What the branches had last time is known there too, even if somebody moved them since.
    let known = heads.values().chain(remote.seen.values().flatten()).copied().collect();
    let (repo, name, now) = (rt.repo.clone(), branch.clone(), heads.clone());
    // The hub checks that too, but only after the upload.
    let check = move || {
        let drops = match repo.is_ancestor(&old, &changeset) {
            Err(e) if e.is_not_found() => true, // we do not even have what the hub has
            has_all => !has_all.map_err(vcs_err)?,
        };
        if drops && !force {
            return Err(RpcError::new(ErrorCode::Conflict, "the hub has changes that this branch does not have: pull first, or use --force to drop them there"));
        }
        // A branch that is not there is made anew.
        if !force && old != ChangesetId::NULL {
            check_dropped(&repo, &name, remote.seen(&name), changeset, old)?;
        }
        remote.saw(&repo, &now);
        remote.saw(&repo, &HashMap::from([(name, changeset)])); // forgotten again if the hub does not take it
        Ok((drops, remote))
    };
    let (dropped, remote) = blocking(check).await?;

    let (mut changes, mut unverified) = (0, false);
    // Somebody may have pushed it without a signature.
    if old != changeset || signature.is_some() {
        let signatures: Vec<Value> = signature.iter().map(|s| json!({ "changeset": changeset, "format": s.format, "signature": s.signature })).collect();
        let update = json!({ "updates": [RefUpdate { branch: branch.clone(), old, new: changeset, force }], "signatures": signatures });
        let unsure = |e| unanswered(e, &format!("It is not certain whether `{branch}` has changed there: push again to find out"));
        let push = async |known| {
            let (changes, lacks) = upload(&hub, &rt.repo, changeset, known).await?;
            let answer = match lacks {
                Some(refusal) => refusal,
                None => hub.send(hub.http.post(hub.at("push")).timeout(ANSWER).json(&update)).await.map_err(unsure)?,
            };
            RpcResult::Ok((changes, answer))
        };
        let (sent, answer) = match push(known).await? {
            // It lost history that it had: now only its branches count.
            (_, lacks) if lacks.status() == StatusCode::UNPROCESSABLE_ENTITY => push(heads.values().copied().collect()).await?,
            done => done,
        };
        changes = sent;
        let said: Value = body(hub.accepted(answer).await.map_err(unsure)?).await.unwrap_or_default();
        unverified = said["unverified"].as_array().is_some_and(|ids| ids.contains(&json!(changeset)));
    }
    let repo = rt.repo.clone();
    blocking(move || track(&repo, &branch, changeset).map_err(vcs_err)).await?;
    save(core, category, &remote)?;
    Ok(Response::Pushed { old, new: changeset, changes, dropped, unverified })
}

/// Send what `changeset` has on top of `known`. Returns how many changes that are, and the hub's refusal if it lacks
/// something that they build on.
async fn upload(hub: &Hub, repo: &Repo, changeset: ChangesetId, known: Vec<ChangesetId>) -> RpcResult<(u32, Option<reqwest::Response>)> {
    let r = repo.clone();
    let (changes, objects) = blocking(move || {
        let new = r.range(&[changeset], &known).map_err(vcs_err)?;
        Ok((new.len() as u32, r.objects(&new).map_err(vcs_err)?))
    })
    .await?;
    if !objects.is_empty() {
        let pack = Body::wrap_stream(repo.send_pack(objects));
        let answer = hub.send(hub.http.post(hub.at("objects")).header(CONTENT_TYPE, PACK_TYPE).body(pack)).await.map_err(unchanged)?;
        if answer.status() == StatusCode::UNPROCESSABLE_ENTITY {
            return Ok((changes, Some(answer)));
        }
        hub.accepted(answer).await.map_err(unchanged)?;
    }
    Ok((changes, None))
}

// ───────────────────────────── pull and clone ─────────────────────────────

pub(crate) async fn pull(core: &Arc<Core>, category: CategoryId, branch: String, force: bool) -> RpcResult<Response> {
    let rt = core.cat_rt(category)?;
    let one = rt.exchange.clone().lock_owned().await;
    let mut remote = connected(core, category)?;
    let hub = Hub::new(core, &remote.url).await?;
    let heads = hub.branches().await?;
    let theirs = heads.get(&branch).copied().ok_or_else(|| {
        let nothing = "the project on the hub is empty: there is nothing to pull yet".into();
        RpcError::new(ErrorCode::NotFound, if heads.is_empty() { nothing } else { format!("the hub has no branch `{branch}` (merged and deleted?)") })
    })?;
    let repo = rt.repo.clone();
    let is_here = move || {
        let ours: Vec<ChangesetId> = repo.branches().into_iter().map(|b| b.head).collect();
        // It may have come before without its files, so look for them, too.
        Ok(repo.range(&[theirs], &ours).and_then(|new| repo.objects(&new)).is_ok())
    };
    if !blocking(is_here).await? {
        let sent = hub.fetch(theirs, remote.have(&branch)).await?.bytes_stream();
        rt.repo.receive_pack(sent.map_err(io::Error::other)).await.map_err(unusable)?;
    }

    // Here branches move. So this runs to its end, even if nobody waits for it any more.
    let core = core.clone();
    detached(async move {
        let _one = one;
        let (repo, name) = (rt.repo.clone(), branch.clone());
        let begin = move || {
            track(&repo, &name, theirs).map_err(unusable)?;
            if !repo.has_branch(&name) {
                repo.create_empty_branch(&name, None).map_err(vcs_err)?;
            }
            Ok(())
        };
        blocking(begin).await?;
        // Git still has what is dropped here.
        let _git = if force && branch == MAIN_BRANCH { Some(git_sync::replace(&core, category, theirs).await?) } else { None };
        let (repo, name) = (rt.repo.clone(), branch.clone());
        let work = blocking(move || {
            let old = repo.head(&name).map_err(vcs_err)?;
            let count = |of, not_in| repo.range(&[of], &[not_in]).map(|found| found.len() as u32).map_err(vcs_err);
            // Of a branch that is new here, what `main` has did not come now.
            let had = if old == ChangesetId::NULL { repo.head(MAIN_BRANCH).unwrap_or(old) } else { old };
            let (changes, mut dropped) = (count(theirs, had)?, 0);
            if !force {
                check_dropped(&repo, &name, remote.seen(&name), old, theirs)?;
            } else if old != theirs {
                dropped = count(old, theirs)?;
                repo.push(&[RefUpdate { branch: name, old, new: theirs, force }]).map_err(vcs_err)?;
            }
            remote.saw(&repo, &heads);
            Ok((old, changes, dropped, remote))
        });
        let (old, changes, dropped, remote) = work.await?;
        save(&core, category, &remote)?;
        if force {
            if old != theirs {
                core.publish(Event::Committed { category, changeset: rt.repo.changeset(&theirs).map_err(vcs_err)? });
            }
            // There is nothing left to merge, and nothing to decide in a merge that waited.
            let ran = merges::run_merge(&core, category, &on_hub(&branch), &branch, Author::Human, None).await?;
            return Ok(Response::Pulled { old, new: ran.outcome.head, changes, dropped, conflicts: vec![], merge: None });
        }
        match merges::merge(&core, category, on_hub(&branch), Some(branch)).await? {
            Response::Merged { head: new, conflicts, merge } => Ok(Response::Pulled { old, new, changes, dropped, conflicts, merge }),
            other => Err(RpcError::internal(format!("not the answer to a merge: {other:?}"))),
        }
    })
    .await
}

pub(crate) async fn clone(core: &Arc<Core>, url: &str, root: PathBuf) -> RpcResult<Category> {
    let hub = Hub::new(core, url).await?;
    let root = ops::absolute(root)?;
    has_no_files(&root)?;
    let heads = hub.branches().await?;
    let theirs = heads.get(MAIN_BRANCH).copied();
    let sent = match theirs {
        Some(theirs) => Some(hub.fetch(theirs, vec![]).await?.bytes_stream()),
        None => None,
    };

    // From here on there are files to clean up. So this comes to an end of its own, even if nobody waits for it any more:
    // `gone` then says that it is not worth going on.
    let (_client, mut gone) = oneshot::channel::<()>();
    let core = core.clone();
    detached(async move {
        let new = NewCategory::new(&core); // before `repo`, so that it goes last and cleans up
        let (c, id) = (core.clone(), new.id);
        let repo = blocking(move || ops::open_repo(&c, id)).await?;
        if let Some(sent) = sent {
            repo.receive_pack(sent.map_err(io::Error::other).take_until(&mut gone)).await.map_err(unusable)?;
        }
        let name = hub.url.path().rsplit('/').next().unwrap_or_default().to_string();
        let mut remote = Remote { url: address(&hub.url), ..Remote::default() };
        let work = blocking(move || {
            match theirs {
                Some(theirs) => {
                    track(&repo, MAIN_BRANCH, theirs).map_err(unusable)?;
                    repo.create_branch(MAIN_BRANCH, &theirs.to_hex(), None).map_err(vcs_err)?;
                    remote.saw(&repo, &heads);
                }
                None => drop(repo.create_empty_branch(MAIN_BRANCH, None).map_err(vcs_err)?),
            }
            if gone.try_recv() == Err(TryRecvError::Closed) {
                return Err(RpcError::internal("nobody waits for this clone any more"));
            }
            let root = std::fs::create_dir_all(&root).and_then(|_| root.canonicalize()).map_err(|e| folder_err(&root, e))?;
            repo.start_git(&root).map_err(|e| RpcError::new(ErrorCode::Unavailable, format!("{} cannot become a git repository: {e}", root.display())))?;
            Ok((remote, root))
        });
        let (remote, root) = work.await?;
        let category = ops::add_category(&core, new, name, root, None, core.cfg.create_general_channel).await?;
        save(&core, category.id, &remote)?;
        // The files. If that fails the project is told why, and it is tried again.
        if let Err(e) = git_sync::run(&core, category.id).await {
            tracing::warn!("the files of a new clone: {}", e.message);
        }
        chordinator::welcome(&core, &category).await;
        Ok(category)
    })
    .await
}

fn folder_err(root: &Path, e: io::Error) -> RpcError { RpcError::bad_request(format!("{}: {e}", root.display())) }

/// Nothing may be there yet: what we write must not mix with other files.
fn has_no_files(root: &Path) -> RpcResult<()> {
    match std::fs::read_dir(root).map(|mut files| files.next().is_none()) {
        Ok(true) => Ok(()),
        Ok(false) => Err(RpcError::bad_request(format!("{} is not empty: clone into a new folder", root.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(folder_err(root, e)),
    }
}
