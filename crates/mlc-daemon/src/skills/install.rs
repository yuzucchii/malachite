//! `skill_install`: get a source onto the agent's shelf, scanned and pinned, running nothing (spec section 3.2).
//!
//! * a git URL (or `owner/repo`) is cloned by the DAEMON (never `bash` of the agent) through `mlc_policy::exec`:
//!   sandboxed, the staging directory the only writable root, network for that one process, hardened flags from
//!   `mlc_policy::git_clone::plan_git_clone`, 90 s, and a watchdog that kills the process group when the staging
//!   directory grows past 50 MiB,
//! * a folder of the agent's working copy is read in place (it must really lie inside the working copy),
//! * either way every skill found is COPIED into staging with the copy limits, scanned there, pinned, and only the
//!   copy goes to the shelf. The staging directory is deleted at the end, also on error.

use super::{State, move_to, publish_shelf, with_state};
use crate::core::{Core, RpcResult, blocking};
use mlc_policy::git_clone::{CloneRequest, plan_git_clone};
use mlc_protocol::skills::*;
use mlc_protocol::*;
use mlc_skills::{PrepareOptions, ShellAnalyzer, shelf};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// The daemon's shell analysis for the scanner: the command policy's parser and lists (`mlc_policy::scan_shell`).
pub(crate) struct PolicyAnalyzer;

impl ShellAnalyzer for PolicyAnalyzer {
    fn analyze(&self, script: &str) -> Vec<SkillFinding> { mlc_policy::scan_shell(script) }
}

pub(crate) struct Outcome {
    pub installed: Vec<SkillEntry>,
    /// Skills that could not be installed, one sentence each.
    pub failures: Vec<String>,
    /// Other things worth telling (a name mismatch, a command that was left out).
    pub notes: Vec<String>,
}

/// Deletes the staging directory when the call ends, however it ends.
struct Staging(PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        if let Err(e) = shelf::remove_tree(&self.0) {
            tracing::warn!("remove staging {}: {e}", self.0.display());
        }
    }
}

fn staging_id() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    format!("s{:x}x{:x}", now_ms(), N.fetch_add(1, Ordering::Relaxed))
}

/// `~` and `~/x` to the home directory (anything else unchanged).
fn expand_home(p: &str) -> PathBuf {
    match (p, std::env::var_os("HOME")) {
        ("~", Some(h)) => PathBuf::from(h),
        (p, Some(h)) if p.starts_with("~/") => PathBuf::from(h).join(&p[2..]),
        (p, _) => PathBuf::from(p),
    }
}

/// Skills are per agent and loaded for good; the Chordinator has no skill tools and no skill prompt, so a skill put on
/// its shelf could never be planned or used. Say that, and where to go instead.
pub(crate) fn refuse_coordinator(name: &str) -> RpcResult<()> {
    if mlc_protocol::mention::matches(name, mlc_protocol::lifecycle::CHORDINATOR) {
        return Err(RpcError::new(
            ErrorCode::Conflict,
            "The Chordinator does not run skills (it only coordinates). Add the skill to a worker agent: open that agent's room, then the Skills panel, or `mlc skills add @<worker> <folder or git url>`.",
        ));
    }
    Ok(())
}

/// Install from `source` for `agent`. `by` is `agent` or `owner` (for the history of each record).
pub(crate) async fn install(core: &Arc<Core>, agent: AgentId, source: &str, subdir: Option<&str>, by: &str) -> RpcResult<Outcome> {
    let info = core.agent_info(agent)?;
    refuse_coordinator(&info.spec.name)?;
    let workdir = info.workdir.clone();
    let exists = |p: &str| clean_rel_path(p).map(|c| !c.is_empty() && workdir.join(c).is_dir()).unwrap_or(false);
    // A GitHub page of the skill (`…/blob/main/skills/x/SKILL.md`, `…/tree/main/skills/x`): the repository at that
    // revision, and the folder as the subdirectory (agents paste these; the clone then failed as "not found").
    let web = github_web_url(source);
    let (source, subdir) = match &web {
        Some((repo, rev, dir)) => (format!("{repo}#{rev}"), subdir.or((!dir.is_empty()).then_some(dir.as_str()))),
        None => (source.to_string(), subdir),
    };
    let mut src = SkillSource::parse(&source, &exists).map_err(RpcError::bad_request)?;
    // An absolute folder. The owner may point at any folder of the disk (a skill in their own project, in
    // `~/.claude/skills`, ...): the copy is still scanned and pinned. An agent may only name a folder of the project it
    // works in, which is turned into the same folder of its working copy.
    if let SkillSource::Local { path } = &src {
        let abs = expand_home(path);
        if by == "owner" {
            if !abs.is_dir() {
                return Err(RpcError::bad_request(format!("{} is not a folder", abs.display())));
            }
        } else {
            let root = core.category(info.category)?.root;
            let rel = abs.strip_prefix(&root).ok().or_else(|| abs.strip_prefix(mlc_agent::fs::real_path(&root)).ok()).map(|r| r.to_string_lossy().into_owned());
            let Some(rel) = rel else {
                return Err(RpcError::bad_request(format!(
                    "{} is outside your project. You may install a folder of your workspace (a relative path such as .agents/skills/<name>) or a git URL. For a folder elsewhere on the disk, tell the owner to add it from the Skills panel or with `mlc skills add @{} {}`.",
                    abs.display(), info.spec.name, abs.display()
                )));
            };
            let rel = clean_rel_path(&rel).map_err(RpcError::bad_request)?;
            if !workdir.join(&rel).is_dir() {
                return Err(RpcError::bad_request(format!(
                    "{} is in the project but not in your working copy ({rel} is missing there). Ask the owner to import the project again, or to add the skill from the Skills panel.",
                    abs.display()
                )));
            }
            src = SkillSource::Path { path: rel };
        }
    }
    if super::read_shelf(core, agent)?.len() >= MAX_SKILLS_PER_AGENT {
        return Err(RpcError::new(ErrorCode::Conflict, format!("the shelf is full ({MAX_SKILLS_PER_AGENT} skills): remove one first")));
    }
    let id = staging_id();
    let stage_dir = {
        let (data, id) = (core.cfg.data_dir.clone(), id.clone());
        blocking(move || shelf::new_staging_dir(&data, agent, &id).map_err(|e| RpcError::internal(format!("create staging: {e}")))).await?
    };
    let _staging = Staging(stage_dir.clone());

    // 1. Where the skills are.
    let mut origin = SkillOrigin::default();
    let (root, label, repo_name): (PathBuf, String, String) = match &src {
        SkillSource::Git { url, rev } => {
            let (repo, commit) = clone(core, &stage_dir, url, rev.as_deref(), subdir).await.map_err(RpcError::bad_request)?;
            origin.url = Some(url.clone());
            origin.rev = rev.clone();
            origin.commit = commit;
            let name = url.trim_end_matches('/').rsplit('/').next().unwrap_or("repo").trim_end_matches(".git").to_string();
            (repo, url.clone(), name)
        }
        SkillSource::Local { path } => {
            let abs = mlc_agent::fs::real_path(&expand_home(path));
            if core.is_secret(&abs) || abs.components().any(|c| c.as_os_str() == ".git") {
                return Err(RpcError::bad_request("that folder is not available as a skill source"));
            }
            origin.path = Some(abs.display().to_string());
            let name = abs.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "skill".into());
            (abs.clone(), abs.display().to_string(), name)
        }
        SkillSource::Path { path } => {
            let wd = mlc_agent::fs::real_path(&workdir);
            let abs = mlc_agent::fs::real_path(&workdir.join(path));
            if abs != wd && !abs.starts_with(&wd) {
                return Err(RpcError::bad_request("that folder is outside your working copy"));
            }
            if core.is_secret(&abs) || abs.components().any(|c| c.as_os_str() == ".git") {
                return Err(RpcError::bad_request("that folder is not available as a skill source"));
            }
            origin.path = Some(path.clone());
            let name = abs.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "skill".into());
            (abs, if path.is_empty() { "your working copy".to_string() } else { path.clone() }, name)
        }
    };
    let (root2, sub2, label2) = (root.clone(), subdir.map(str::to_string), label.clone());
    let found = blocking(move || mlc_skills::find_skills(&root2, sub2.as_deref(), &label2).map_err(RpcError::bad_request)).await?;
    if found.is_empty() {
        return Err(RpcError::bad_request(format!("no SKILL.md found in {label} (looked 3 levels deep)")));
    }

    // 2. Copy, scan and pin each skill.
    let out_dir = stage_dir.join("out");
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut prepared = Vec::new();
    let mut failures = Vec::new();
    for f in found {
        let dir_name = f.rel_dir.rsplit('/').next().filter(|s| !s.is_empty()).map(str::to_string).unwrap_or_else(|| repo_name.clone());
        let (src_dir, out, home, now) = (f.dir.clone(), out_dir.clone(), home.clone(), now_ms());
        let res = blocking(move || {
            std::fs::create_dir_all(&out).map_err(|e| RpcError::internal(format!("create staging: {e}")))?;
            let opts = PrepareOptions { analyzer: Some(&PolicyAnalyzer), now_ms: now, home: home.as_deref(), dir_name: Some(&dir_name), ..Default::default() };
            Ok(mlc_skills::prepare_skill(&src_dir, &out, &opts).map_err(|e| e.to_string()))
        })
        .await?;
        match res {
            Ok(p) => prepared.push((p, f.rel_dir)),
            Err(e) => failures.push(format!("{}: {e}", if f.rel_dir.is_empty() { "the root".to_string() } else { f.rel_dir.clone() })),
        }
    }

    // 3. Place them on the shelf and write the records.
    let data_dir = core.cfg.data_dir.clone();
    let mut notes = Vec::new();
    let by = by.to_string();
    let (installed, mut more_failures) = blocking({
        let (core, origin) = (core.clone(), origin.clone());
        move || {
            with_state(&core, agent, |shelf_recs, _| {
                let mut installed = Vec::new();
                let mut failed = Vec::new();
                for (p, rel_dir) in prepared {
                    let name = p.name.clone();
                    if let Some(old) = shelf_recs.iter().find(|r| r.entry.name == name) {
                        let same = !p.scan.hash.is_empty() && old.scan.hash == p.scan.hash;
                        if same || matches!(old.entry.state, SkillState::Loaded | SkillState::Held | SkillState::Proposed) {
                            if same {
                                installed.push(old.entry.clone());
                            } else {
                                failed.push(format!("skill `{name}` is {} on this shelf and cannot be replaced{}", old.entry.state.label(), if old.entry.state == SkillState::Loaded { ". A loaded skill is permanent: make a new agent to use another version" } else { "" }));
                            }
                            if let Some(d) = &p.dir {
                                let _ = shelf::remove_tree(d);
                            }
                            continue;
                        }
                    } else if shelf_recs.len() >= MAX_SKILLS_PER_AGENT {
                        failed.push(format!("skill `{name}`: the shelf is full ({MAX_SKILLS_PER_AGENT} skills)"));
                        if let Some(d) = &p.dir {
                            let _ = shelf::remove_tree(d);
                        }
                        continue;
                    }
                    let to = shelf::skill_dir(&data_dir, agent, &name).map_err(RpcError::bad_request)?;
                    match &p.dir {
                        Some(staged) => shelf::install_dir(staged, &to).map_err(|e| RpcError::internal(format!("place skill `{name}`: {e}")))?,
                        None => shelf::remove_tree(&to).map_err(|e| RpcError::internal(format!("clear skill `{name}`: {e}")))?,
                    }
                    let blocked = p.blocked();
                    let reason = p.block_reason();
                    let mut rec_origin = origin.clone();
                    rec_origin.subdir = rel_dir;
                    let mut rec = SkillRecord {
                        entry: SkillEntry {
                            name: name.clone(),
                            description: p.meta.description.clone(),
                            state: SkillState::Installed,
                            risk: p.scan.risk,
                            findings: p.scan.total_findings,
                            hash: mlc_skills::short_pin(&p.scan.hash),
                            origin: rec_origin,
                            commands: p.commands.clone(),
                            requested: p.requested.grants.clone(),
                            granted: SkillGrants::default(),
                            installed_ms: now_ms(),
                            loaded_ms: None,
                            decision: None,
                            tampered: false,
                            reason: reason.clone(),
                        },
                        scan: p.scan.clone(),
                        plan: None,
                        overrides: Vec::new(),
                        history: Vec::new(),
                    };
                    let (to_state, note) = if blocked { (SkillState::Blocked, reason.unwrap_or_default()) } else { (SkillState::Scanned, "scanned".to_string()) };
                    move_to(&mut rec, to_state, &by, note)?;
                    shelf_recs.retain(|r| r.entry.name != name);
                    installed.push(rec.entry.clone());
                    for n in &p.notes {
                        failed.push(format!("note for `{name}`: {n}"));
                    }
                    shelf_recs.push(rec);
                }
                Ok((installed, failed))
            })
        }
    })
    .await?;
    // `note for` lines are not failures.
    let (kept, real): (Vec<String>, Vec<String>) = more_failures.drain(..).partition(|s| s.starts_with("note for "));
    notes.extend(kept);
    failures.extend(real);
    if !installed.is_empty() {
        publish_shelf(core, agent);
    }
    Ok(Outcome { installed, failures, notes })
}

// ───────────────────────────── cloning ─────────────────────────────

/// `https://github.com/<o>/<r>/(blob|tree)/<rev>[/<path>]` as (repository URL, revision, folder): a `blob` path is a
/// file, so its folder is taken. A branch with a `/` in its name cannot be told from the path; the first part is taken.
fn github_web_url(s: &str) -> Option<(String, String, String)> {
    let rest = s.trim().strip_prefix("https://github.com/")?;
    let rest = rest.split(['?', '#']).next()?.trim_end_matches('/');
    let mut parts = rest.splitn(5, '/');
    let (owner, repo, kind, rev) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    let path = parts.next().unwrap_or("");
    if owner.is_empty() || repo.is_empty() || rev.is_empty() || !matches!(kind, "blob" | "tree") {
        return None;
    }
    let dir = if kind == "blob" { path.rsplit_once('/').map(|(d, _)| d).unwrap_or("") } else { path };
    Some((format!("https://github.com/{owner}/{repo}"), rev.to_string(), dir.to_string()))
}

/// Clone `url` into `<staging>/repo` through the sandbox. Returns the checkout and its commit. With `subdir`, only that
/// folder is fetched (a sparse partial clone), so a skill in a large repository stays under the size cap.
async fn clone(core: &Arc<Core>, stage: &Path, url: &str, rev: Option<&str>, subdir: Option<&str>) -> Result<(PathBuf, Option<String>), String> {
    let skills_root = core.cfg.skills_dir();
    let plan = plan_git_clone(&CloneRequest { url, rev, staging: stage, allowed_root: &skills_root, git: None, sparse: subdir })?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut commit = None;
    let cap = mlc_skills::git::CLONE_MAX_BYTES;
    let local = local_override(core, url);
    for step in &plan.steps {
        let step = &with_local_source(step, url, local.as_deref());
        let mut req = step.exec_request(stage);
        req.sandboxed = core.cfg.sandbox;
        req.state_dir = Some(core.cfg.sandbox_state_dir());
        req.secret_paths = vec![core.cfg.auth_dir(), core.cfg.db_path()];
        req.deny_unix_sockets = vec![core.cfg.socket.clone()];
        req.read_paths = local.iter().cloned().collect();
        let out = {
            let watch = overgrown(stage.to_path_buf(), cap);
            tokio::select! {
                r = run_step(&core.skills, req) => r,
                _ = watch => Err(format!(
                    "{url} is larger than {} MiB: not cloned.{}",
                    cap / (1024 * 1024),
                    if subdir.is_none() { " Give the skill's folder as `subdir` (or paste the GitHub URL of that folder): then only that folder is fetched." } else { "" }
                )),
            }
        }
        .map_err(|e| if e.contains("larger than") { e } else { mlc_skills::clone_error(url, &e, home.as_deref()) })?;
        if out.timed_out {
            return Err(format!("could not clone {url}: no answer after {} s", mlc_skills::git::CLONE_TIMEOUT_SECS));
        }
        if out.exit_code != 0 {
            return Err(mlc_skills::clone_error(url, &out.stderr, home.as_deref()));
        }
        commit = mlc_skills::git::parse_commit(&out.stdout).or(commit);
    }
    Ok((plan.dest, commit))
}

/// The test hook of `DaemonConfig::skill_clone_overrides`: the local repository that stands in for `url`.
fn local_override(core: &Core, url: &str) -> Option<PathBuf> {
    std::env::var_os("MLC_HOME")?;
    core.cfg.skill_clone_overrides.iter().find(|(u, _)| u == url).map(|(_, p)| p.clone())
}

/// `step` with the URL replaced by the local repository and the `file` transport allowed (test hook only; every
/// other hardening flag stays).
fn with_local_source(step: &mlc_policy::git_clone::GitStep, url: &str, local: Option<&Path>) -> mlc_policy::git_clone::GitStep {
    let mut step = step.clone();
    let Some(local) = local else { return step };
    for a in step.argv.iter_mut() {
        if a == url {
            *a = format!("file://{}", local.display());
        } else if a == "protocol.allow=never" {
            *a = "protocol.allow=always".into();
        }
    }
    for (k, v) in step.env.iter_mut() {
        if k == "GIT_ALLOW_PROTOCOL" {
            *v = "https:file".into();
        }
    }
    step
}

async fn run_step(state: &State, req: mlc_policy::ExecRequest) -> Result<mlc_policy::ExecOutput, String> {
    let runner = state.runner.read().clone();
    match runner {
        Some(r) => r(req).await,
        None => mlc_policy::exec(req).await.map_err(|e| e.to_string()),
    }
}

/// Resolves when `dir` holds more than `cap` bytes (never otherwise).
async fn overgrown(dir: PathBuf, cap: u64) {
    loop {
        tokio::time::sleep(Duration::from_millis(400)).await;
        let d = dir.clone();
        if tokio::task::spawn_blocking(move || tree_bytes(&d, cap)).await.unwrap_or(0) > cap {
            return;
        }
    }
}

/// Bytes under `dir` (no symlink followed), counting stops past `cap`.
pub(crate) fn tree_bytes(dir: &Path, cap: u64) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(md) = e.metadata() else { continue };
            if md.is_dir() {
                stack.push(e.path());
            } else if md.is_file() {
                total += md.len();
                if total > cap {
                    return total;
                }
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_pages_become_repo_rev_and_folder() {
        let g = github_web_url;
        let repo = "https://github.com/Misakago/langcore-live2d-studio".to_string();
        assert_eq!(
            g("https://github.com/Misakago/langcore-live2d-studio/blob/main/.agents/skills/nb3-live2d-studio/SKILL.md"),
            Some((repo.clone(), "main".into(), ".agents/skills/nb3-live2d-studio".into()))
        );
        assert_eq!(g("https://github.com/Misakago/langcore-live2d-studio/tree/v2/skills/x/"), Some((repo.clone(), "v2".into(), "skills/x".into())));
        assert_eq!(g("https://github.com/Misakago/langcore-live2d-studio/tree/main"), Some((repo.clone(), "main".into(), String::new())));
        assert_eq!(g("https://github.com/o/r/blob/main/SKILL.md?plain=1"), Some(("https://github.com/o/r".into(), "main".into(), String::new())));
        for not in ["https://github.com/o/r", "https://github.com/o/r.git", "https://github.com/o/r/issues/3", "https://gitlab.com/o/r/blob/main/x", "o/r"] {
            assert_eq!(g(not), None, "{not}");
        }
    }

    #[test]
    fn tree_bytes_counts_and_stops() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join("a/b")).unwrap();
        std::fs::write(t.path().join("a/b/f"), vec![0u8; 1000]).unwrap();
        std::fs::write(t.path().join("g"), vec![0u8; 500]).unwrap();
        assert_eq!(tree_bytes(t.path(), u64::MAX), 1500);
        assert!(tree_bytes(t.path(), 600) > 600, "stops once past the cap");
        std::os::unix::fs::symlink("/etc", t.path().join("l")).unwrap();
        assert_eq!(tree_bytes(t.path(), u64::MAX), 1500, "a symlink is not followed");
    }

    #[test]
    fn staging_ids_are_valid_and_unique() {
        let a = staging_id();
        assert!(a.bytes().all(|b| b.is_ascii_alphanumeric()) && a.len() <= 40, "{a}");
        assert_ne!(a, staging_id());
    }
}
