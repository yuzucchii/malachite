//! Folders that are builds: what a preset says about one ([`Kind`]), finding them in a working copy, deleting one.

use crate::presets::{Presets, name_is};
use crate::sys;
use crate::tree::{self, What, is_exactly};
use crate::{Error, Result, Store, at};
use serde::Deserialize;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// What a folder is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Is {
    /// What the tool makes of the source.
    Build,
    /// Packages of others.
    Dependencies,
    /// What only makes the next run faster.
    Cache,
    /// Something finished that people use: it counts as a build, and is neither packed nor deleted.
    Result,
}

/// A folder of a preset (`[[folder]]`).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Kind {
    /// The name of its preset.
    #[serde(skip)]
    pub language: String,
    /// Its name, or a path below the project (`vendor/bundle`); a `*` is any part of a name.
    pub path: String,
    pub is: Is,
    /// It is one when any of these is beside it, in the project's folder (missing: the preset's `project`; empty: it does
    /// not matter), …
    #[serde(default)]
    pub beside: Option<Vec<String>>,
    /// … any of these is in it (empty: it does not matter), …
    #[serde(default)]
    pub inside: Vec<String>,
    /// … and none of these: then somebody builds in the middle of the source.
    #[serde(default)]
    pub unless: Vec<String>,
    /// Only in this project (its id), and only at exactly this path. What was learned.
    #[serde(default)]
    pub only_in: Option<String>,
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
    /// How it comes back, in words. A folder without this is packed and never deleted.
    #[serde(default)]
    pub again: Option<String>,
    /// It comes back only when one of these is beside it: what to make it from.
    #[serde(default)]
    pub again_needs: Vec<String>,
    /// How strongly it is compressed, instead of what the level says: 1 for files that are compressed already.
    #[serde(default)]
    pub compression: Option<u8>,
}

impl Kind {
    /// The project's folder, when `path` ends as this kind is called.
    pub(crate) fn ends<'p>(&self, path: &'p str) -> Option<&'p str> {
        let (mut rest, mut whole) = (path, false);
        for want in self.path.rsplit('/') {
            if whole {
                return None;
            }
            let (dir, name) = rest.rsplit_once('/').unwrap_or_else(|| {
                whole = true;
                ("", rest)
            });
            if !name_is(want, name) {
                return None;
            }
            rest = dir;
        }
        Some(rest)
    }

    pub(crate) fn fits(&self, project: &str, path: &str, has: &dyn Fn(&str, &str) -> bool) -> bool {
        if self.only_in.as_ref().is_some_and(|p| p != project || self.path != path) {
            return false;
        }
        let Some(dir) = self.ends(path) else { return false };
        let one = |folder: &str, names: &[String]| names.is_empty() || names.iter().any(|n| has(folder, n));
        one(dir, self.beside.as_deref().unwrap_or_default()) && one(path, &self.inside) && !self.unless.iter().any(|n| has(path, n))
    }

    /// Can `folder`, which is one of these, be made again?
    pub fn deletable(&self, folder: &Path) -> bool {
        let beside = folder.ancestors().nth(self.path.split('/').count()).unwrap_or(folder);
        self.again.is_some() && (self.again_needs.is_empty() || self.again_needs.iter().any(|n| beside.join(n).exists()))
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

/// The names in a folder, and which are folders (a link is none).
type Listing = Rc<Vec<(String, bool)>>;

/// The names in the folders of a working copy; each folder is read once.
struct Names<'r> {
    root: &'r Path,
    read: RefCell<HashMap<String, Listing>>,
}

impl Names<'_> {
    fn of(&self, rel: &str) -> Listing {
        if let Some(n) = self.read.borrow().get(rel) {
            return n.clone();
        }
        let all = std::fs::read_dir(self.root.join(rel)).into_iter().flatten().flatten();
        let names: Listing = Rc::new(all.filter_map(|e| Some((e.file_name().to_str()?.to_string(), e.file_type().is_ok_and(|t| t.is_dir())))).collect());
        self.read.borrow_mut().insert(rel.to_string(), names.clone());
        names
    }

    fn has(&self, folder: &str, name: &str) -> bool {
        match name.rsplit_once('/') {
            Some((dir, last)) => self.has(&below(folder, dir), last),
            None => self.of(folder).iter().any(|(n, _)| name_is(name, n)),
        }
    }
}

fn below(folder: &str, name: &str) -> String { if folder.is_empty() { name.to_string() } else { format!("{folder}/{name}") } }

/// The folders in `root` that the presets know, none inside of another; `project` is the id of the project. `kept(rel)`:
/// the project's history has or would take something of that folder, so it is no build, whatever it is called.
pub fn find<'k>(root: &Path, presets: &'k Presets, project: &str, kept: &dyn Fn(&str) -> bool) -> Vec<(PathBuf, &'k Kind)> { look(root, presets, project, kept).0 }

/// [`find`], and the outermost folders (below `root`) that the project leaves out and no preset knows: what may be learned.
/// None of them has a build or a repository in it.
pub fn look<'k>(root: &Path, presets: &'k Presets, project: &str, kept: &dyn Fn(&str) -> bool) -> (Vec<(PathBuf, &'k Kind)>, Vec<String>) {
    let names = Names { root, read: RefCell::default() };
    let mut out = Vec::new();
    let mut unknown: Vec<(String, bool)> = Vec::new();
    // A folder to read, and the unknown one it is in.
    let mut open = vec![(String::new(), None::<usize>)];
    while let Some((rel, within)) = open.pop() {
        for (name, folder) in names.of(&rel).iter() {
            if name == ".git" {
                within.iter().for_each(|i| unknown[*i].1 = false);
                continue;
            }
            if !folder {
                continue;
            }
            let path = below(&rel, name);
            let kind = presets.what_is(project, &path, &|f, n| names.has(f, n));
            let left_out = (within.is_none() || kind.is_some()).then(|| !kept(&path));
            match kind {
                Some(k) if left_out == Some(true) => {
                    within.iter().for_each(|i| unknown[*i].1 = false);
                    out.push((root.join(&path), k));
                }
                // Where agents try things out nothing is learned, but a build is one there too.
                _ if left_out == Some(true) || name == crate::presets::SCRATCH => {
                    unknown.push((path.clone(), name != crate::presets::SCRATCH));
                    open.push((path, Some(unknown.len() - 1)));
                }
                _ => open.push((path, within)),
            }
        }
        names.read.borrow_mut().remove(&rel);
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    (out, unknown.into_iter().filter(|(_, alone)| *alone).map(|(p, _)| p).collect())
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
