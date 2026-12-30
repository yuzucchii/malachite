//! `main` and a branch of the project's git repository are kept the same (docs/specs/git-sync.md).
//!
//! `mlc_vcs::Repo::sync_git` does the work. This decides when, merges what came from git into `main` as every other
//! branch is merged, and tells the project what waits for the person.

use crate::core::{Core, RpcResult, blocking, has_plumbing_term, vcs_err};
use crate::handlers::vcs_human::lock_of;
use crate::landing::named;
use crate::merges;
use mlc_protocol::*;
use mlc_vcs::{GIT_BRANCH, GitSync as Step, MAIN_BRANCH, VcsError};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::OwnedMutexGuard;

/// What git refused is tried again after this. A commit of the person is seen at the next look.
const AGAIN: Duration = Duration::from_secs(30);

/// A project at the last look.
#[derive(Default)]
struct Seen {
    state: Option<String>,
    now: GitSync,
    told: bool,
    again: Option<Instant>,
}

/// Look at every project as long as mlcd runs.
pub(crate) fn start(core: &Arc<Core>) {
    mlc_vcs::find_git_in(mlc_policy::sandbox::login_path);
    let weak = Arc::downgrade(core);
    let mut shutdown = core.shutdown_tx.subscribe();
    let mut tick = tokio::time::interval(core.cfg.git_look);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tokio::spawn(async move {
        let mut seen: HashMap<CategoryId, Seen> = HashMap::new();
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = shutdown.wait_for(|stop| *stop) => return,
            }
            let Some(core) = weak.upgrade() else { return };
            let projects: Vec<CategoryId> = core.cats.read().keys().copied().collect();
            seen.retain(|id, _| projects.contains(id));
            for id in projects {
                if core.is_shutting_down() || crate::quiesce::is_quiesced(&core) {
                    break;
                }
                look(&core, id, seen.entry(id).or_default()).await;
            }
        }
    });
}

async fn look(core: &Arc<Core>, category: CategoryId, seen: &mut Seen) {
    let Ok(rt) = core.cat_rt(category) else { return };
    let state = match blocking(move || rt.repo.git_state(&rt.root).map_err(vcs_err)).await {
        Ok(state) => state,
        Err(e) => return tracing::debug!("git of category {category}: {}", e.message),
    };
    let again = seen.again.is_some_and(|at| at <= Instant::now());
    if state == seen.state && !again {
        return;
    }
    let now = match run(core, category).await {
        Ok(now) => now,
        Err(e) => GitSync { branch: seen.now.branch.clone(), waits: Some(e.message), merge: None },
    };
    // What git refuses may be over in a moment (the person is committing). A merge waits for somebody.
    let same = seen.now == now;
    if now.waits.is_some() && (same || now.merge.is_some()) && !(same && seen.told) {
        crate::manage::tell_project(core, category, now.waits.as_deref().unwrap_or_default());
        seen.told = true;
    } else if !same {
        seen.told = false;
    }
    seen.again = (now.waits.is_some() && now.merge.is_none()).then(|| Instant::now() + AGAIN);
    // Taken before: whatever moved since is seen at the next look.
    (seen.state, seen.now) = (state, now);
}

/// `Request::SyncGit`.
pub(crate) async fn handle(core: &Arc<Core>, category: CategoryId, follow: Option<GitFollow>) -> RpcResult<Response> {
    if let Some(follow) = follow {
        let rt = core.cat_rt(category)?;
        let set = move || match follow {
            GitFollow::On => rt.repo.follow_git(&rt.root, Some("")),
            GitFollow::Branch { name } => rt.repo.follow_git(&rt.root, Some(name.trim())),
            GitFollow::Off => rt.repo.follow_git(&rt.root, None),
        };
        let _one_at_a_time = lock_of(category).lock_owned().await;
        blocking(move || set().map_err(vcs_err)).await?;
    }
    run(core, category).await.map(Response::GitSynced)
}

/// Bring both to the same state now.
pub(crate) async fn run(core: &Arc<Core>, category: CategoryId) -> RpcResult<GitSync> {
    let _one_at_a_time = lock_of(category).lock_owned().await;
    run_locked(core, category).await
}

/// [`run`] for whoever holds the project's lock.
pub(crate) async fn run_locked(core: &Arc<Core>, category: CategoryId) -> RpcResult<GitSync> {
    let first = !core.cat_rt(category)?.repo.knows_git().map_err(vcs_err)?;
    if first && !core.cfg.git_sync {
        return Ok(GitSync::default());
    }
    loop {
        let rt = core.cat_rt(category)?;
        let waits = |branch: String, why: String| GitSync { branch: Some(branch), waits: Some(why), merge: None };
        let now = match blocking(move || Ok(rt.repo.sync_git(&rt.root))).await? {
            Ok(Step::Off) => GitSync::default(),
            Ok(Step::Same { branch, moved }) => {
                if let Some(was) = moved.filter(|_| first) {
                    crate::manage::tell_project(core, category, &they_met(&branch, was.get(..12).unwrap_or(&was)));
                }
                GitSync { branch: Some(branch), ..Default::default() }
            }
            Ok(Step::Merge { branch }) => match merge_in(core, category).await? {
                None => continue,
                Some(m) => {
                    let files: Vec<String> = m.files.iter().map(|f| f.path.clone()).collect();
                    let why = format!(
                        "Your git branch `{branch}` and `{MAIN_BRANCH}` here changed the same lines in {}. `mlc merge {GIT_BRANCH}` settles it, or ask an agent to bring `{GIT_BRANCH}` into `{MAIN_BRANCH}`. Until then neither gets what is new on the other.",
                        named(&files)
                    );
                    GitSync { merge: Some(m.id), ..waits(branch, why) }
                }
            },
            Ok(Step::Refused { branch, files, why }) => {
                let why = match files.is_empty() {
                    true => format!("What is new on `{MAIN_BRANCH}` can't go into your git branch `{branch}` yet. Git says: {}. It is tried again by itself.", in_words(&why)),
                    false => format!(
                        "What is new on `{MAIN_BRANCH}` can't go into your git branch `{branch}` yet, because of files you have not committed: {}. Commit them or put them aside (`git stash -u`); the rest happens by itself.",
                        named(&files)
                    ),
                };
                waits(branch, why)
            }
            Err(VcsError::Git(why)) => return Err(RpcError::new(ErrorCode::Unavailable, format!("`{MAIN_BRANCH}` and git can't be kept the same right now. Git says: {}", in_words(&why)))),
            Err(e) => return Err(vcs_err(e)),
        };
        return Ok(now);
    }
}

/// `main` is about to become `new` and to drop what it has besides. git's branch gets that first, or nothing is to
/// change. Until the answer is dropped nobody brings the two together, and with that the dropped changes back.
pub(crate) async fn replace(core: &Arc<Core>, category: CategoryId, new: ChangesetId) -> RpcResult<OwnedMutexGuard<()>> {
    let alone = lock_of(category).lock_owned().await;
    run_locked(core, category).await?; // what is new in git is dropped, too
    let rt = core.cat_rt(category)?;
    match blocking(move || rt.repo.replace_in_git(&rt.root, new).map_err(vcs_err)).await? {
        Step::Refused { branch, files, why } => {
            let why = match files.is_empty() {
                true => format!("your git branch `{branch}` can't take that. Git says: {}", in_words(&why)),
                false => format!("files that you have not committed are in the way: {}. Commit them or put them aside (`git stash -u`), then try again", named(&files)),
            };
            Err(RpcError::new(ErrorCode::Conflict, format!("{why}. Nothing was changed")))
        }
        _ => Ok(alone),
    }
}

/// A project from before has met its git branch, which was at the commit `was` and got something.
fn they_met(git: &str, was: &str) -> String {
    format!(
        "`{MAIN_BRANCH}` and your git branch `{git}` are the same now and stay so by themselves: what lands here goes into git, what you commit there comes here. `{git}` was at `{was}` before. If you do not want that: `mlc vcs sync --off`, then `git switch {git} && git reset --keep {was}`."
    )
}

/// What git says, if a person can do something with it.
fn in_words(why: &str) -> &str {
    if has_plumbing_term(why) {
        tracing::warn!("git: {why}");
        return "there is a problem with the repository (details in mlcd.log)";
    }
    why
}

/// Merge what came from git into `main`. `Some`: it waits for decisions.
async fn merge_in(core: &Arc<Core>, category: CategoryId) -> RpcResult<Option<PendingMerge>> {
    let rt = core.cat_rt(category)?;
    let waiting = blocking(move || {
        let head = rt.repo.head(GIT_BRANCH).map_err(vcs_err)?;
        let all = rt.repo.pending_merges().map_err(vcs_err)?;
        // Somebody has begun to decide: what came since is merged after that.
        Ok(all.into_iter().find(|m| m.brings(GIT_BRANCH, MAIN_BRANCH) && (m.theirs == head || m.chosen)).map(merges::present))
    })
    .await?;
    if waiting.is_some() {
        return Ok(waiting);
    }
    let ran = merges::run_merge(core, category, GIT_BRANCH, MAIN_BRANCH, Author::Human, None).await?;
    if let Some(merge) = ran.waiting.clone() {
        core.publish(Event::MergePending { category, merge });
    }
    if let Some((before, after)) = ran.moved {
        merges::arrived(core, category, GIT_BRANCH, MAIN_BRANCH, before, after).await;
    }
    Ok(ran.waiting)
}
