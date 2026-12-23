//! Importing conversation history from another harness (capability [`crate::build::caps::IMPORT_T3`]).
//!
//! T3 Code keeps its projects, threads and their turns in one SQLite file (`statev2.sqlite`). `Request::ImportT3`
//! reads it (never writes it) and copies the history into Malachite:
//! * a T3 project goes to the project whose root is the same directory (after `path_map`), or, with
//!   `create_projects`, to a new project for that directory when it exists;
//! * each T3 thread becomes a post of the project's forum `#t3`, or of `#t3-subagents` when another thread started it;
//!   the project's main conversation goes into its empty `#general` instead;
//! * the agent's side of a thread is written by one offline agent per project, `@t3`, that never runs by itself.
//!
//! Imported rows have ids derived from the T3 ids, so running the import again skips what is already there.

use crate::ids::CategoryId;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Rewrites the start of a T3 root, e.g. `D:\projects` → `/projects` when T3 ran on Windows and mlcd on Linux.
/// The comparison ignores case and treats `\` and `/` alike.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathMap {
    pub from: String,
    pub to: PathBuf,
}

impl PathMap {
    /// `FROM=TO`, as the command line takes it.
    pub fn parse(s: &str) -> Result<Self, String> {
        let (from, to) = s.split_once('=').ok_or_else(|| format!("`{s}` is not FROM=TO"))?;
        if from.trim().is_empty() || to.trim().is_empty() {
            return Err(format!("`{s}`: both sides of FROM=TO are needed"));
        }
        Ok(Self { from: from.trim().to_string(), to: PathBuf::from(to.trim()) })
    }

    /// `root` rewritten by the first map whose `from` is a whole-component prefix of it; `None` when none matches.
    pub fn apply(maps: &[PathMap], root: &str) -> Option<PathBuf> {
        let norm = |s: &str| s.replace('\\', "/").trim_end_matches('/').to_lowercase();
        let r = root.replace('\\', "/");
        let low = norm(root);
        for m in maps {
            let from = norm(&m.from);
            if low == from {
                return Some(m.to.clone());
            }
            if low.starts_with(&format!("{from}/")) {
                let rest = &r[from.len() + 1..];
                let mut out = m.to.clone();
                for part in rest.split('/').filter(|p| !p.is_empty()) {
                    out.push(part);
                }
                return Some(out);
            }
        }
        None
    }
}

/// What `Request::ImportT3` did, or with `dry_run` would do, per T3 project.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct T3ImportReport {
    pub dry_run: bool,
    pub projects: Vec<T3ProjectReport>,
}

impl T3ImportReport {
    pub fn threads(&self) -> u32 { self.projects.iter().map(|p| p.threads).sum() }
    pub fn messages(&self) -> u32 { self.projects.iter().map(|p| p.messages).sum() }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct T3ProjectReport {
    /// The T3 project's title.
    pub title: String,
    /// Its root as T3 stored it.
    pub source_root: String,
    /// The root after `path_map`.
    pub root: Option<PathBuf>,
    /// The Malachite project it went (or would go) to.
    pub category: Option<CategoryId>,
    /// A project was created for it (or would be).
    pub created: bool,
    /// Threads imported now (or that would be).
    pub threads: u32,
    /// Threads already imported by an earlier run, left as they are.
    pub already: u32,
    /// Messages written (or that would be).
    pub messages: u32,
    /// Why nothing was imported for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_windows_roots_by_whole_components() {
        let maps = vec![PathMap::parse(r"D:\projects=/projects").unwrap()];
        assert_eq!(PathMap::apply(&maps, r"D:\projects\jorge\inbox"), Some(PathBuf::from("/projects/jorge/inbox")));
        assert_eq!(PathMap::apply(&maps, r"d:/Projects"), Some(PathBuf::from("/projects")));
        assert_eq!(PathMap::apply(&maps, r"D:\projects-old\x"), None);
        assert_eq!(PathMap::apply(&maps, r"G:\x"), None);
        assert!(PathMap::parse("nothing").is_err());
        assert!(PathMap::parse("=/x").is_err());
    }
}
