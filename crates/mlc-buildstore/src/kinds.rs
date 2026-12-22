//! Which folders are builds: data (`kinds.toml`), not code.

use crate::sys;
use crate::tree::{self, What, is_exactly};
use crate::{Error, Result, Store, at};
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// A kind of build folder.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Kind {
    /// `rust`, `node` …: what the settings per language go by.
    pub language: String,
    /// The name of the folder.
    pub folder: String,
    /// It is one when any of these files is beside it or in it.
    pub known_by: Vec<String>,
    /// Parts that only make building again faster (patterns below the folder, [`crate::matches`]).
    #[serde(default)]
    pub speed: Vec<String>,
    /// Finished results in it: they stay when the build is deleted (patterns of the files themselves; `dist/**` is
    /// everything in `dist`).
    #[serde(default)]
    pub results: Vec<String>,
    /// Only the executable files among the results.
    #[serde(default)]
    pub results_run: bool,
    /// How it comes back, in words. A kind without one is packed and never deleted.
    #[serde(default)]
    pub again: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    kind: Vec<Kind>,
}

/// The kinds that come with the program.
pub fn shipped() -> &'static [Kind] {
    static KINDS: std::sync::OnceLock<Vec<Kind>> = std::sync::OnceLock::new();
    KINDS.get_or_init(|| toml::from_str::<File>(include_str!("kinds.toml")).expect("kinds.toml is tested").kind)
}

impl Kind {
    fn is(&self, folder: &Path) -> bool {
        let beside = folder.parent().unwrap_or(folder);
        folder.file_name().is_some_and(|n| n == self.folder.as_str()) && self.known_by.iter().any(|f| beside.join(f).is_file() || folder.join(f).is_file())
    }

    fn is_result(&self, rel: &str, md: &std::fs::Metadata) -> bool {
        use std::os::unix::fs::PermissionsExt;
        self.results.iter().any(|p| is_exactly(p, rel)) && (!self.results_run || (md.is_file() && md.permissions().mode() & 0o111 != 0))
    }

    /// The finished results in `folder`, by their place in it, and the bytes they take.
    pub fn results_in(&self, folder: &Path) -> (Vec<String>, u64) {
        let (mut out, mut bytes, mut seen) = (Vec::new(), 0, std::collections::HashSet::new());
        self.look(folder, String::new(), &mut |rel, md| {
            use std::os::unix::fs::MetadataExt;
            if seen.insert(md.ino()) {
                bytes += md.blocks() * 512;
            }
            out.push(rel);
        });
        (out, bytes)
    }

    fn look(&self, folder: &Path, rel: String, found: &mut dyn FnMut(String, &std::fs::Metadata)) {
        if self.results.is_empty() {
            return;
        }
        for e in std::fs::read_dir(folder.join(&rel)).into_iter().flatten().flatten() {
            let Some(name) = e.file_name().to_str().map(str::to_string) else { continue };
            let rel = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            let Ok(md) = e.path().symlink_metadata() else { continue };
            if md.is_dir() {
                self.look(folder, rel, found);
            } else if self.is_result(&rel, &md) {
                found(rel, &md);
            }
        }
    }
}

/// The build folders in `root`, none inside of another. `kept(rel)`: the project's history has or would take something of
/// that folder, so it is no build, whatever it is called.
pub fn find<'k>(root: &Path, kinds: &'k [Kind], kept: &dyn Fn(&str) -> bool) -> Vec<(PathBuf, &'k Kind)> {
    let mut out = Vec::new();
    let mut open = vec![String::new()];
    while let Some(rel) = open.pop() {
        for e in std::fs::read_dir(root.join(&rel)).into_iter().flatten().flatten() {
            if !e.file_type().is_ok_and(|t| t.is_dir()) || e.file_name() == ".git" {
                continue;
            }
            let Some(name) = e.file_name().to_str().map(str::to_string) else { continue };
            let below = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            match kinds.iter().find(|k| k.is(&e.path())) {
                Some(k) if !kept(&below) => out.push((e.path(), k)),
                _ => open.push(below),
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

impl Store {
    /// Delete a build and leave its finished results where they are. Returns the bytes that freed. `keep_results` is off
    /// when the agent itself is gone.
    pub fn delete(&self, folder: &Path, kind: &Kind, keep_results: bool) -> Result<u64> {
        let results = if keep_results { kind.results_in(folder).0 } else { Vec::new() };
        let (_, before) = tree::weigh(folder);
        let aside = self.making();
        if results.is_empty() {
            crate::pack::take_out(folder, &aside)?;
        } else {
            for r in &results {
                let (from, to) = (folder.join(r), aside.join(r));
                let parent = to.parent().unwrap_or(&aside);
                std::fs::create_dir_all(parent).map_err(at(parent))?;
                std::fs::hard_link(&from, &to).map_err(at(&from))?;
            }
            // At once: the results are never missing.
            sys::exchange(folder, &aside).map_err(at(folder))?;
        }
        tree::remove(&aside).map_err(at(&aside))?;
        Ok(before.saturating_sub(tree::weigh(folder).1))
    }
}

impl Store {
    /// The bytes of the finished results in a pack.
    pub fn results_in_pack(&self, folder: &Path, kind: &Kind) -> Result<u64> {
        let runs = |mode: u32| !kind.results_run || mode & 0o111 != 0;
        let is = |path: &[u8]| std::str::from_utf8(path).is_ok_and(|p| kind.results.iter().any(|r| is_exactly(r, p)));
        let entries = self.entries_of(folder)?;
        // One of several names of a file is enough.
        let mut files: Vec<usize> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| runs(e.mode) && is(&e.path))
            .filter_map(|(i, e)| match e.what {
                What::File { .. } => Some(i),
                What::Same(first) => Some(first as usize),
                What::Folder | What::Link(_) => None,
            })
            .collect();
        files.sort_unstable();
        files.dedup();
        Ok(files.into_iter().filter_map(|i| if let What::File { len, .. } = entries.get(i)?.what { Some(len) } else { None }).sum())
    }

    /// Delete a packed build. Its finished results have to come out of the store first.
    pub fn delete_packed(&self, folder: &Path, kind: &Kind, threads: usize) -> Result<u64> {
        let before = self.totals()?.disk;
        if kind.results.is_empty() {
            self.drop_pack(folder)?;
        } else if self.unpack(folder, threads)?.is_some() {
            self.delete(folder, kind, true)?;
        } else {
            return Err(Error::Refused(format!("{} cannot be looked at now", folder.display())));
        }
        self.settle()?;
        Ok(before.saturating_sub(self.totals()?.disk + tree::weigh(folder).1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(p: &Path, text: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    #[test]
    fn the_shipped_kinds_are_read() {
        assert!(shipped().iter().any(|k| k.language == "rust" && k.folder == "target"));
        assert!(shipped().iter().all(|k| !k.known_by.is_empty() && (k.again.is_some() || k.results.is_empty())));
    }

    #[test]
    fn a_folder_is_a_build_by_what_is_beside_it() {
        let t = tempfile::tempdir().unwrap();
        for f in ["Cargo.toml", "target/debug/app", "docs/target/page.md", "web/package.json", "web/node_modules/a/package.json", "web/node_modules/a/node_modules/b/x.js", "lib/package.json", "lib/node_modules/kept.js", "py/.venv/pyvenv.cfg"] {
            write(&t.path().join(f), "x");
        }
        let found = find(t.path(), shipped(), &|rel| rel == "lib/node_modules");
        let found: Vec<(String, &str)> = found.iter().map(|(p, k)| (p.strip_prefix(t.path()).unwrap().display().to_string(), k.language.as_str())).collect();
        assert_eq!(found, [("py/.venv".to_string(), "python"), ("target".to_string(), "rust"), ("web/node_modules".to_string(), "node")]);
    }
}
