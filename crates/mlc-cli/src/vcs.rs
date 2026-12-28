//! `mlc vcs status` and `mlc vcs commit -m "..."`: a person commits their own changes.
//!
//! What a commit holds, and why it is safe next to agents' work, is decided in the daemon
//! (`mlc-daemon/src/vcs_human.rs`). This side words it: a message is required and is never written in an
//! editor, paths are made relative to the project folder, and the answer says in plain sentences what landed,
//! or which files wait for a decision (exit code 2, like `mlc vcs merge`).
//!
//! `mlc vcs sync`: `main` and the person's git branch are kept the same (`mlc-daemon/src/git_sync.rs`).

use crate::cli::VcsCmd;
use crate::commands::Ctx;
use crate::format::*;
use crate::room::{Directory, find_category, unexpected};
use crate::style::*;
use crate::{out_json, outln};
use anyhow::{Result, anyhow, bail};
use mlc_client::Client;
use mlc_protocol::*;
use std::path::{Component, Path, PathBuf};

pub async fn cmd(ctx: &Ctx, c: &Client, cmd: VcsCmd) -> Result<i32> {
    match cmd {
        VcsCmd::Status { project, branch } => {
            let (cat, _) = project_and_paths(c, project, vec![]).await?;
            let Response::FolderChanges(s) = c
                .call(Request::VcsStatus {
                    category: cat.id,
                    branch,
                })
                .await?
            else {
                bail!("unexpected response from mlcd");
            };
            if ctx.json {
                out_json(&s);
            } else {
                print_status(&cat, &s);
            }
            Ok(0)
        }
        // `--all` is the default; it is accepted so a person can say it.
        VcsCmd::Commit {
            message,
            branch,
            project,
            paths,
            ..
        } => {
            let message = join_message(&message)?;
            let (cat, paths) = project_and_paths(c, project, paths).await?;
            let r = c
                .call(Request::VcsCommit {
                    category: cat.id,
                    branch,
                    message,
                    paths,
                })
                .await?;
            let Response::PersonCommitted(done) = r else {
                return Err(unexpected(&r));
            };
            if ctx.json {
                out_json(&done);
            } else {
                print_commit(&cat, &done);
                if done.branch == "main"
                    && done.landed.is_some()
                    && let Some(line) = in_git(c, &cat).await
                {
                    outln(&line);
                }
            }
            // Files waiting for a decision: like a merge that waits.
            Ok(if done.waiting.is_empty() { 0 } else { 2 })
        }
        VcsCmd::Sync { project, branch, off } => {
            let (cat, _) = project_and_paths(c, project, vec![]).await?;
            let sync = format!("mlc vcs sync {}", word(&cat.name));
            let follow = match branch {
                Some(name) => GitFollow::Branch { name },
                None if off => GitFollow::Off,
                None => GitFollow::On,
            };
            let r = c.call(Request::SyncGit { category: cat.id, follow: Some(follow) }).await?;
            let Response::GitSynced(now) = r else { return Err(unexpected(&r)) };
            if ctx.json {
                out_json(&now);
            } else {
                match (&now.branch, &now.waits) {
                    (_, Some(why)) => outln(&yellow(why)),
                    (Some(git), None) => outln(&format!("{} and your git branch {} have the same files. That stays so by itself.", bold("main"), bold(git))),
                    (None, None) if off => outln(&format!("main and your git repository go their own ways from now on. `{sync}` brings them together again.")),
                    (None, None) => bail!("the git branch that went with main is gone: `{sync} --branch NAME` says which one does from now on"),
                }
            }
            Ok(if now.waits.is_none() { 0 } else { 2 })
        }
        _ => Err(anyhow!("not a status, commit or sync command")),
    }
}

/// What became of new work on `main` in the person's git branch, if one goes with it.
pub(crate) async fn in_git(c: &Client, cat: &Category) -> Option<String> {
    match c.call(Request::SyncGit { category: cat.id, follow: None }).await {
        Ok(Response::GitSynced(GitSync { waits: Some(why), .. })) => Some(yellow(&why)),
        Ok(Response::GitSynced(GitSync { branch: Some(git), .. })) => Some(dim(&format!("It is in your git branch {git}, too."))),
        _ => None,
    }
}

// ───────────────────────────── arguments ─────────────────────────────

/// The commit message from the `-m` values: each is a paragraph. Refused when there is none, with the way to
/// give one; Malachite never opens an editor.
fn join_message(parts: &[String]) -> Result<String> {
    let paragraphs: Vec<&str> = parts
        .iter()
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect();
    if paragraphs.is_empty() {
        if parts.is_empty() {
            bail!(
                "a commit needs a message: mlc vcs commit -m \"what you changed\" [project] [paths...]\n\
                 Malachite never opens an editor. `mlc vcs status` shows what would be committed."
            );
        }
        bail!(
            "the message is empty: say what you changed, e.g. mlc vcs commit -m \"fix the login redirect\""
        );
    }
    let message = paragraphs.join("\n\n");
    if message.len() > COMMIT_MESSAGE_MAX {
        bail!("the message is longer than {COMMIT_MESSAGE_MAX} bytes; keep a commit message short");
    }
    Ok(message)
}

/// The project whose root contains `cwd` (the deepest, when projects nest).
pub(crate) fn project_of(cats: &[Category], cwd: &Path) -> Option<Category> {
    let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    cats.iter()
        .filter(|k| {
            cwd.starts_with(&k.root) || k.root.canonicalize().is_ok_and(|r| cwd.starts_with(r))
        })
        .max_by_key(|k| k.root.components().count())
        .cloned()
}

/// The project to act in and the paths, made relative to its folder. The first word is a project when it
/// names one; otherwise it is the first path, and the project is the one the current directory belongs to.
async fn project_and_paths(
    c: &Client,
    project: Option<String>,
    mut paths: Vec<String>,
) -> Result<(Category, Vec<String>)> {
    let cats = c.categories().await?;
    let cwd = std::env::current_dir().ok();
    let here = cwd.as_deref().and_then(|d| project_of(&cats, d));
    let cat = match project {
        Some(p) => match find_category(&cats, &p) {
            Ok(cat) => cat.clone(),
            Err(e) => match here {
                // `mlc vcs commit -m msg src/lib.rs`: no project named, a path first.
                Some(h) if cats.iter().all(|k| !k.name.eq_ignore_ascii_case(&p)) => {
                    paths.insert(0, p);
                    h
                }
                _ => return Err(e),
            },
        },
        None => here.ok_or_else(|| anyhow!("this directory is not inside a project; name one: `mlc vcs status <project>` (see `mlc ls`)"))?,
    };
    let mut out = Vec::new();
    for p in &paths {
        match relative_to(&cat.root, cwd.as_deref(), p)? {
            // The folder itself: everything.
            None => return Ok((cat, vec![])),
            Some(rel) => out.push(rel),
        }
    }
    Ok((cat, out))
}

/// `p` as a path relative to the project folder `root`: absolute paths are cut down to it, relative ones are
/// taken from `cwd` when that is inside the project and from the folder itself otherwise. `None` is the folder
/// itself. Purely lexical (nothing is read from disk but the two canonical roots).
fn relative_to(root: &Path, cwd: Option<&Path>, p: &str) -> Result<Option<String>> {
    let root_real = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let cwd_real = cwd.map(|d| d.canonicalize().unwrap_or_else(|_| d.to_path_buf()));
    let given = Path::new(p);
    let abs = if given.is_absolute() {
        given.to_path_buf()
    } else {
        match cwd_real {
            Some(d) if d.starts_with(&root_real) => d.join(given),
            _ => root_real.join(given),
        }
    };
    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    let mut anchor = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => anchor.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop();
            }
            Component::Normal(s) => parts.push(s.to_os_string()),
        }
    }
    let mut full = anchor;
    full.extend(&parts);
    let outside = || anyhow!("`{p}` is outside the project folder {}", tilde(root));
    let rel = full
        .strip_prefix(&root_real)
        .or_else(|_| full.strip_prefix(root))
        .map_err(|_| outside())?;
    if rel.as_os_str().is_empty() {
        return Ok(None);
    }
    Ok(Some(
        rel.to_str()
            .ok_or_else(|| anyhow!("`{p}` is not a valid path"))?
            .to_string(),
    ))
}

// ───────────────────────────── words ─────────────────────────────

fn files(n: u32) -> String { mlc_protocol::plural(n as usize, "file") }

/// The command that undoes `change` on `branch` of `project`.
pub(crate) fn undo_command(project: &str, branch: &str, change: &ChangesetId) -> String {
    let branch = if branch == "main" { String::new() } else { format!(" {}", word(branch)) };
    format!("mlc vcs undo {}{branch} --change {}", word(project), change.short())
}

/// A project name as one shell word, for the next step a message suggests.
pub(crate) fn word(name: &str) -> String {
    if !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
    {
        name.to_string()
    } else {
        format!("'{}'", name.replace('\'', "'\\''"))
    }
}

/// "1 added, 2 modified" with only the kinds that happened.
fn counts(added: u32, modified: u32, deleted: u32) -> String {
    let parts: Vec<String> = [
        (added, "added"),
        (modified, "modified"),
        (deleted, "deleted"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, w)| format!("{n} {w}"))
    .collect();
    parts.join(", ")
}

fn print_status(cat: &Category, s: &FolderChanges) {
    let project = word(&cat.name);
    if s.total() == 0 {
        outln(&format!(
            "Nothing to commit: {} matches what you last committed.",
            tilde(&cat.root)
        ));
    } else {
        outln(&format!(
            "Changes in {} that a commit onto {} would hold:",
            tilde(&cat.root),
            bold(&s.branch)
        ));
        let shared = |p: &String| {
            if s.shared.contains(p) {
                dim("  (also changed on the branch)")
            } else {
                String::new()
            }
        };
        let block = |tag: &str, color: &str, what: &str, list: &[String], count: u32| {
            for p in list {
                outln(&format!("  {} {p}{}", paint(color, tag), shared(p)));
            }
            let more = (count as usize).saturating_sub(list.len());
            if more > 0 {
                outln(&dim(&format!("  … and {more} more {what}")));
            }
        };
        block("A", "32", "added", &s.added, s.added_count);
        block("M", "33", "modified", &s.modified, s.modified_count);
        block("D", "31", "deleted", &s.deleted, s.deleted_count);
        outln(&format!(
            "{} ({})",
            counts(s.added_count, s.modified_count, s.deleted_count),
            files(s.total())
        ));
        if !s.shared.is_empty() {
            outln(&dim(
                "Where you and the agents both changed a file, Malachite combines the changes when it can and asks you to decide when it cannot; nothing is overwritten.",
            ));
        }
        outln(&dim(&format!(
            "commit with: mlc vcs commit -m \"what you changed\" {project} [paths...]"
        )));
    }
    if s.earlier_missing {
        match &s.waiting_merge {
            Some(_) => outln(&yellow(&format!(
                "Your last commit is waiting for a decision before it reaches {}: see mlc merge --project {project}",
                s.branch
            ))),
            None => outln(&yellow(&format!(
                "Your last commit is not on {} (it was undone, or never landed). Bring it back with: mlc vcs merge {project} human --into {}",
                s.branch, s.branch
            ))),
        }
    }
    if s.skipped > 0 {
        outln(&dim(&format!(
            "{} too large or unreadable to compare, left out.",
            files(s.skipped)
        )));
    }
}

fn print_commit(cat: &Category, r: &PersonCommit) {
    let project = word(&cat.name);
    if !r.committed {
        outln(&format!(
            "Nothing to commit: {} matches what you last committed.",
            tilde(&cat.root)
        ));
        return;
    }
    let what = counts(r.added, r.modified, r.deleted);
    if !r.waiting.is_empty() {
        // The merge waits for a decision per file; the branch did not move.
        outln(&yellow(&format!(
            "Recorded your changes ({what}), but {} also changed on {} and wait{} for your decision; {} is unchanged:",
            files(r.waiting.len() as u32),
            bold(&r.branch),
            if r.waiting.len() == 1 { "s" } else { "" },
            bold(&r.branch),
        )));
        for f in &r.waiting {
            outln(&format!("  {} {f}", paint("1;31", "C")));
        }
        outln(&dim(&format!("settle it with: mlc merge {} --project {project}", r.merge.as_deref().unwrap_or_default())));
        return;
    }
    match &r.landed {
        Some(cs) => {
            outln(&format!(
                "Committed {} on {} → {}  {}",
                files(r.added + r.modified + r.deleted),
                bold(&r.branch),
                yellow(&cs.id.short()),
                headline(&cs.message, 72)
            ));
            outln(&dim(&what));
        }
        // Already there: nothing new reached the branch.
        None => outln(&format!(
            "Recorded your changes ({what}); {} already had them.",
            bold(&r.branch)
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use clap::Parser;

    fn m(parts: &[&str]) -> Result<String> {
        join_message(&parts.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn messages_join_as_paragraphs_and_none_is_refused_with_the_way_out() {
        assert_eq!(
            m(&["Fix login", "  The redirect looped.\n"]).unwrap(),
            "Fix login\n\nThe redirect looped."
        );
        assert_eq!(m(&["", "Only this"]).unwrap(), "Only this");
        let none = m(&[]).unwrap_err().to_string();
        assert!(
            none.contains("-m") && none.contains("never opens an editor"),
            "{none}"
        );
        assert!(m(&["  ", ""]).unwrap_err().to_string().contains("empty"));
    }

    #[test]
    fn paths_are_taken_from_where_you_are_or_the_folder() {
        let root = Path::new("/nonexistent-project");
        // Inside the project: relative to the current directory.
        let cwd = Path::new("/nonexistent-project/src");
        // cwd does not exist, so it cannot be canonicalised: treated as given, and it is inside the root.
        assert_eq!(
            relative_to(root, Some(cwd), "lib.rs").unwrap().as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(
            relative_to(root, Some(cwd), "../README.md")
                .unwrap()
                .as_deref(),
            Some("README.md")
        );
        assert_eq!(
            relative_to(root, Some(cwd), "./a/../b").unwrap().as_deref(),
            Some("src/b")
        );
        // Elsewhere: relative to the project folder.
        assert_eq!(
            relative_to(root, Some(Path::new("/tmp")), "src/lib.rs")
                .unwrap()
                .as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(relative_to(root, None, "x").unwrap().as_deref(), Some("x"));
        // Absolute, and the folder itself.
        assert_eq!(
            relative_to(root, None, "/nonexistent-project/a/b.rs")
                .unwrap()
                .as_deref(),
            Some("a/b.rs")
        );
        assert_eq!(relative_to(root, Some(cwd), "..").unwrap(), None);
        assert_eq!(relative_to(root, None, ".").unwrap(), None);
        // Out of the project: refused, however it is spelled.
        for bad in ["/etc/passwd", "../../etc", "/nonexistent-project/../other"] {
            assert!(
                relative_to(root, Some(cwd), bad)
                    .unwrap_err()
                    .to_string()
                    .contains("outside"),
                "{bad}"
            );
        }
    }

    #[test]
    fn the_command_line_reads_as_documented() {
        let parse = |args: &[&str]| {
            let mut v = vec!["mlc", "vcs"];
            v.extend(args);
            Cli::try_parse_from(v)
        };
        let Ok(c) = parse(&["commit", "-m", "one", "-m", "two", "demo", "a.rs", "b/"]) else {
            panic!("parses")
        };
        let crate::cli::Cmd::Vcs {
            cmd:
                VcsCmd::Commit {
                    message,
                    project,
                    paths,
                    all,
                    ..
                },
        } = c.cmd
        else {
            panic!("commit")
        };
        assert_eq!(
            (message, project.as_deref(), paths, all),
            (
                vec!["one".to_string(), "two".into()],
                Some("demo"),
                vec!["a.rs".to_string(), "b/".into()],
                false
            )
        );
        // A message may start with a dash, and `status` needs no project.
        assert!(parse(&["commit", "-m", "-fix the thing"]).is_ok());
        assert!(parse(&["status"]).is_ok());
        // Everything, or some paths: not both.
        assert!(parse(&["commit", "-m", "x", "--all", "demo", "a.rs"]).is_err());
        assert!(parse(&["commit", "-m", "x", "--all"]).is_ok());
    }

    #[test]
    fn shell_words_and_counts() {
        assert_eq!(word("demo-1"), "demo-1");
        assert_eq!(word("my project"), "'my project'");
        assert_eq!(word("it's"), "'it'\\''s'");
        assert_eq!(counts(1, 0, 2), "1 added, 2 deleted");
        assert_eq!(
            (files(1), files(3)),
            ("1 file".to_string(), "3 files".to_string())
        );
    }
}
