//! What is where: every folder with the sizes of its files, kept between looks so that the next one reads only what
//! changed. No contents, and names only of folders and of large files.

use super::changes::Changed;
use super::disk::{Entry, Folder, Run, What};
use super::kind::Spot;
use crate::builds::Known;
use mlc_buildstore::kinds::Is;
use mlc_buildstore::presets::{SCRATCH, name_is};
use mlc_protocol::StorageKind;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Files from this size on keep their name: they may be shown.
pub(crate) const LARGE: u64 = 1 << 20;
/// Sizes are kept in these units.
const BLOCK: u64 = 512;
pub(crate) const NONE: u32 = u32::MAX;

/// One file.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) struct Rec {
    pub inode: u64,
    pub clone: u64,
    size: u32,
    own: u32,
    pub links: u32,
    /// Files with the same blocks, this one included.
    pub refs: u32,
    pub kind: StorageKind,
}

impl Rec {
    pub fn size(&self) -> u64 { u64::from(self.size) * BLOCK }
    pub fn own(&self) -> u64 { u64::from(self.own) * BLOCK }
    /// It shares blocks, but no other file has all the same ones: a clone, or what was cloned, after one of them changed.
    pub fn partly(&self) -> bool { self.refs <= 1 && self.own < self.size }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Dir {
    pub name: Box<str>,
    pub parent: u32,
    inode: u64,
    pub spot: Spot,
    /// What its parent takes it for (it may know better itself).
    given: Spot,
    /// In somebody's files. `Some(true)`: a preset knows it as a build. `Some(false)`: the project leaves it out, and nobody
    /// knows what makes it.
    pub made: Option<bool>,
    /// The look that read it last: of two answers about the same blocks, the later one is true.
    pub read: u32,
    pub modified_ns: i64,
    ignore_ns: i64,
    /// The newest of its files.
    pub newest_ns: i64,
    /// It could not be read: what is in it is not known, or only from an earlier look.
    pub shut: bool,
    pub files: Vec<Rec>,
    /// Where on the disk the blocks of some files are, by place in `files`: of all that are [`Rec::partly`] shared, and
    /// if there are any, of one file for each set of clones too. Only that tells who shares what with whom.
    pub runs: Vec<(u32, Box<[Run]>)>,
    /// Names of the large ones, by place in `files`.
    pub large: Vec<(u32, Box<str>)>,
    pub dirs: Vec<u32>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Index {
    pub dirs: Vec<Dir>,
    free: Vec<u32>,
    /// Files that had several names at some time since everything was looked at.
    named: HashSet<u64>,
    pub look: u32,
}

/// Numbers while a look runs: what was read so far, blocks of several files shared out among them.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SoFar {
    pub kinds: [(u64, u64); 10],
    pub files: u64,
}

/// `false`: stop.
pub(crate) type Tell<'a> = &'a mut dyn FnMut(&SoFar) -> bool;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    Asked,
    Failed(String),
}

impl Index {
    /// A first look at everything below `root`, which is a folder of the kind `spot`.
    pub fn all(known: &Known, root: &Path, spot: Spot, tell: Tell) -> Result<Index, Stop> {
        let mut index = Index { look: 1, ..Default::default() };
        let folder = Folder::open(root).map_err(|e| Stop::Failed(format!("{}: {e}", root.display())))?;
        let id = index.add("", NONE, 0, spot);
        let mut look = Look::new(known, root, &mut index, tell);
        look.walk(folder, id)?;
        look.places(&HashMap::new())?;
        Ok(index)
    }

    /// Look at what changed since this was made. `false`: that cannot be known, look at everything.
    pub fn again(&mut self, known: &Known, root: &Path, changed: Changed, tell: Tell) -> Result<bool, Stop> {
        let Changed::Folders(mut folders) = changed else { return Ok(false) };
        folders.sort();
        let top = Folder::open(root).map_err(|e| Stop::Failed(format!("{}: {e}", root.display())))?;
        self.look += 1;
        let look_no = self.look;
        // What shared its blocks with a file that came, went or changed says something else now, wherever it is.
        let mut touched = Shared::default();
        let was = self.clone_places();
        let mut look = Look::new(known, root, self, tell);
        for (rel, deep) in folders {
            // The folder, or the nearest one above it that is known: that one has changed too then.
            let (id, known) = look.index.find(&rel);
            if look.index.dirs[id as usize].read == look_no && !(deep && known) {
                continue;
            }
            let at = look.index.path(id);
            match top.descend(&at) {
                Ok(f) if deep && known => {
                    look.index.each_below(id, &mut |d| touched.add(d));
                    look.walk(f, id)?;
                    look.index.each_below(id, &mut |d| touched.between(&[], &d.files));
                }
                Ok(f) => look.once(&f, id, &mut touched)?,
                // It is gone: its parent says so.
                Err(e) if gone(&e) => {}
                Err(_) => look.index.dirs[id as usize].shut = true,
            }
        }
        // Nobody says when a folder may be read again.
        let shut: Vec<u32> = (0..look.index.dirs.len() as u32).filter(|id| look.index.dirs[*id as usize].shut).collect();
        for id in shut {
            let d = &look.index.dirs[id as usize];
            if d.read != look_no
                && let Ok(f) = top.descend(&look.index.path(id))
            {
                look.once(&f, id, &mut touched)?;
            }
        }
        // A file with several names, now or once: macOS keeps one path per file, so the record may name the folder of
        // another name than the one that came or went. Folders with such files are asked whether something came or went.
        // A file that had two names only between two looks is not known as one: its folder may stay as it was read until
        // something else happens there, or everything is looked at again.
        let named = |d: &Dir| d.read != look_no && d.files.iter().any(|r| look.index.named.contains(&r.inode));
        let doubtful: Vec<u32> = (0..look.index.dirs.len() as u32).filter(|id| named(&look.index.dirs[*id as usize])).collect();
        for id in doubtful {
            let at = look.index.path(id);
            if top.modified_in(&at) != Some(look.index.dirs[id as usize].modified_ns)
                && let Ok(f) = top.descend(&at)
            {
                look.once(&f, id, &mut touched)?;
            }
        }
        // What one name of a file says is true of all of them.
        while !touched.files.is_empty() {
            let files = std::mem::take(&mut touched.files);
            let knew = |d: &Dir| d.read != look_no && d.files.iter().any(|r| files.contains(&r.inode));
            let ask: Vec<u32> = (0..look.index.dirs.len() as u32).filter(|id| knew(&look.index.dirs[*id as usize])).collect();
            for id in ask {
                if let Ok(f) = top.descend(&look.index.path(id)) {
                    look.once(&f, id, &mut touched)?;
                }
            }
        }
        // Blocks shared by several files: one of those that were not read is enough, all of them say the same.
        let mut told = HashSet::new();
        for r in look.index.dirs.iter().filter(|d| d.read == look_no).flat_map(|d| &d.files) {
            told.insert(r.clone);
            if r.refs > 1 {
                touched.clones.insert(r.clone);
            }
        }
        touched.clones.retain(|c| !told.contains(c));
        let mut ask = Vec::new();
        for (id, d) in look.index.dirs.iter().enumerate().filter(|(_, d)| d.read != look_no) {
            if !touched.clones.is_empty() && d.files.iter().any(|r| touched.clones.contains(&r.clone)) {
                ask.push(id as u32);
                for r in &d.files {
                    touched.clones.remove(&r.clone);
                }
            }
        }
        for id in ask {
            if let Ok(f) = top.descend(&look.index.path(id)) {
                look.once(&f, id, &mut Shared::default())?;
            }
        }
        look.places(&was.into_iter().filter(|(c, _)| touched.partly.contains(c)).collect())?;
        Ok(true)
    }

    /// Blocks whose places are known, by clone id.
    fn clone_places(&self) -> HashMap<u64, Box<[Run]>> {
        self.dirs.iter().flat_map(|d| d.runs.iter().map(|(i, r)| (d.files[*i as usize].clone, r.clone()))).collect()
    }

    /// Folders that could not be read.
    pub fn unread(&self) -> Vec<String> { (0..self.dirs.len() as u32).filter(|d| self.dirs[*d as usize].shut).map(|d| self.path(d)).collect() }

    fn add(&mut self, name: &str, parent: u32, inode: u64, given: Spot) -> u32 {
        let dir = Dir { name: name.into(), parent, inode, spot: given, given, made: None, read: 0, modified_ns: 0, ignore_ns: 0, newest_ns: 0, shut: false, files: Vec::new(), runs: Vec::new(), large: Vec::new(), dirs: Vec::new() };
        match self.free.pop() {
            Some(id) => {
                self.dirs[id as usize] = dir;
                id
            }
            None => {
                self.dirs.push(dir);
                self.dirs.len() as u32 - 1
            }
        }
    }

    fn drop_tree(&mut self, id: u32, touched: &mut Shared) {
        let mut stack = vec![id];
        while let Some(id) = stack.pop() {
            let d = &mut self.dirs[id as usize];
            touched.add(d);
            stack.append(&mut d.dirs);
            (d.files, d.runs, d.large, d.name, d.parent, d.made, d.read, d.shut) = (Vec::new(), Vec::new(), Vec::new(), "".into(), NONE, None, 0, false);
            self.free.push(id);
        }
    }

    fn each_below(&self, id: u32, f: &mut dyn FnMut(&Dir)) {
        let mut stack = vec![id];
        while let Some(id) = stack.pop() {
            f(&self.dirs[id as usize]);
            stack.extend(&self.dirs[id as usize].dirs);
        }
    }

    /// The folder at `rel` (`true`), or the nearest known one above it.
    pub fn find(&self, rel: &str) -> (u32, bool) {
        let mut at = 0;
        for name in rel.split('/').filter(|n| !n.is_empty()) {
            match self.dirs[at as usize].dirs.iter().find(|d| *self.dirs[**d as usize].name == *name) {
                Some(d) => at = *d,
                None => return (at, false),
            }
        }
        (at, true)
    }

    /// Path below the root.
    pub fn path(&self, mut id: u32) -> String {
        let mut names = Vec::new();
        while id != 0 {
            names.push(&*self.dirs[id as usize].name);
            id = self.dirs[id as usize].parent;
        }
        names.reverse();
        names.join("/")
    }
}

pub(crate) fn join(dir: &str, name: &str) -> String { if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") } }

/// The folder is not there any more (as opposed to: it may not be read).
fn gone(e: &std::io::Error) -> bool { matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) || e.raw_os_error() == Some(libc::ELOOP) }

/// What files elsewhere may say something else about now.
#[derive(Default)]
struct Shared {
    /// Blocks that several files had.
    clones: HashSet<u64>,
    /// Files with several names that got one, lost one or were written to.
    files: HashSet<u64>,
    /// Clone ids of files that shared some blocks and went or changed.
    partly: HashSet<u64>,
}

impl Shared {
    /// `d` is gone.
    fn add(&mut self, d: &Dir) {
        for r in &d.files {
            if r.refs > 1 {
                self.clones.insert(r.clone);
            }
            if r.links > 1 {
                self.files.insert(r.inode);
            }
            if r.own < r.size {
                self.partly.insert(r.clone);
            }
        }
    }

    /// A folder had `before` in it and has `after` now.
    fn between(&mut self, before: &[Rec], after: &[Rec]) {
        let says = |r: &Rec| (r.links, r.refs, r.clone, r.size, r.own);
        let was: HashMap<u64, _> = before.iter().map(|r| (r.inode, says(r))).collect();
        let is: HashSet<u64> = after.iter().map(|r| r.inode).collect();
        self.clones.extend(before.iter().filter(|r| r.refs > 1).map(|r| r.clone));
        self.files.extend(before.iter().filter(|r| r.links > 1 && !is.contains(&r.inode)).map(|r| r.inode));
        self.files.extend(after.iter().filter(|r| was.get(&r.inode) != Some(&says(r))).map(|r| r.inode));
        let now: HashMap<u64, _> = after.iter().map(|r| (r.inode, says(r))).collect();
        self.partly.extend(before.iter().filter(|r| r.own < r.size && now.get(&r.inode) != Some(&says(r))).map(|r| r.clone));
    }
}

struct Look<'a> {
    known: &'a Known<'a>,
    root: &'a Path,
    index: &'a mut Index,
    buf: Vec<u8>,
    ignore: HashMap<PathBuf, Option<ignore::gitignore::Gitignore>>,
    so_far: SoFar,
    tell: Tell<'a>,
}

impl<'a> Look<'a> {
    fn new(known: &'a Known<'a>, root: &'a Path, index: &'a mut Index, tell: Tell<'a>) -> Self {
        Self { known, root, index, buf: Vec::new(), ignore: HashMap::new(), so_far: SoFar::default(), tell }
    }

    /// `id` and everything below it, new.
    fn walk(&mut self, folder: Folder, id: u32) -> Result<(), Stop> {
        // The way down: an open folder and those in it that were not looked at yet.
        let mut way = vec![(folder, vec![])];
        self.read(&way[0].0, id, &mut Shared::default())?;
        way[0].1 = self.index.dirs[id as usize].dirs.clone();
        while let Some((folder, left)) = way.last_mut() {
            let Some(next) = left.pop() else {
                way.pop();
                continue;
            };
            let f = match folder.open_in(&self.index.dirs[next as usize].name) {
                Ok(f) => f,
                Err(e) => {
                    self.index.dirs[next as usize].shut = !gone(&e);
                    continue;
                }
            };
            self.read(&f, next, &mut Shared::default())?;
            way.push((f, self.index.dirs[next as usize].dirs.clone()));
        }
        Ok(())
    }

    /// `id` again, and what is new in it.
    fn once(&mut self, folder: &Folder, id: u32, touched: &mut Shared) -> Result<(), Stop> {
        let before = self.index.dirs[id as usize].files.clone();
        let new = self.read(folder, id, touched)?;
        touched.between(&before, &self.index.dirs[id as usize].files);
        for new in new {
            match folder.open_in(&self.index.dirs[new as usize].name) {
                Ok(f) => {
                    self.walk(f, new)?;
                    self.index.each_below(new, &mut |d| touched.between(&[], &d.files));
                }
                Err(e) => self.index.dirs[new as usize].shut = !gone(&e),
            }
        }
        Ok(())
    }

    /// Read one folder. Returns the folders in it that have to be looked at from scratch.
    fn read(&mut self, folder: &Folder, id: u32, touched: &mut Shared) -> Result<Vec<u32>, Stop> {
        // Asked first: what comes while it is read is seen next time.
        let modified_ns = folder.modified_in("").unwrap_or(0);
        // A folder that went away is empty; one that may not be read is said to be.
        let (entries, shut) = match folder.read(&mut self.buf) {
            Ok(e) => (e, false),
            Err(e) => (Vec::new(), !gone(&e)),
        };
        let (given, before) = (self.index.dirs[id as usize].given, self.index.dirs[id as usize].spot);
        let (parent, was) = (self.index.dirs[id as usize].parent, self.index.dirs[id as usize].made);
        let (mut spot, mut made) = (given, None);
        if given == Spot::Files && parent != NONE && self.index.dirs[parent as usize].spot.is_files() {
            let name = self.index.dirs[id as usize].name.clone();
            (spot, made) = self.what(parent, &name, Some(&entries), None);
        }
        self.index.dirs[id as usize].made = made;
        let ignore_ns = entries.iter().find(|e| e.name == ".gitignore").map_or(0, |e| e.modified_ns);
        let d = &mut self.index.dirs[id as usize];
        let afresh = d.read == 0 || (spot, made) != (before, was) || d.ignore_ns != ignore_ns;
        let mut old: HashMap<Box<str>, u32> = std::mem::take(&mut d.dirs).into_iter().map(|k| (self.index.dirs[k as usize].name.clone(), k)).collect();
        let (mut files, mut runs, mut large, mut dirs, mut new) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for e in &entries {
            match e.what {
                What::File => {
                    if e.size >= LARGE {
                        large.push((files.len() as u32, e.name.as_str().into()));
                    }
                    let r = rec(e, spot.file(&e.name));
                    if r.links > 1 {
                        self.index.named.insert(r.inode);
                    }
                    self.so_far.add(&r);
                    if r.partly()
                        && let Ok(at) = folder.runs(&e.name)
                    {
                        runs.push((files.len() as u32, at.into()));
                    }
                    files.push(r);
                }
                What::Folder => {
                    let given = spot.below(&e.name).unwrap_or(Spot::Files);
                    // Another folder of the same name is another folder.
                    let same = old.get(e.name.as_str()).copied().filter(|k| {
                        let d = &self.index.dirs[*k as usize];
                        !afresh && d.inode == e.inode && d.given == given
                    });
                    // What came or went beside it may have made a build of it, or none.
                    let same = same.filter(|k| {
                        let (is, made) = (self.index.dirs[*k as usize].spot, self.index.dirs[*k as usize].made);
                        !spot.is_files() || self.what(id, &e.name, None, Some(&entries)) == (is, made)
                    });
                    dirs.push(match same {
                        Some(k) => {
                            old.remove(e.name.as_str());
                            k
                        }
                        None => {
                            let k = self.index.add(&e.name, id, e.inode, given);
                            new.push(k);
                            k
                        }
                    });
                }
                What::Else => {}
            }
        }
        // What is left is gone, or is looked at from scratch.
        for (_, gone) in old {
            self.index.drop_tree(gone, touched);
        }
        let look = self.index.look;
        let d = &mut self.index.dirs[id as usize];
        (d.files, d.runs, d.large, d.dirs, d.spot, d.modified_ns, d.ignore_ns, d.read) = (files, runs, large, dirs, spot, modified_ns, ignore_ns, look);
        d.newest_ns = entries.iter().filter(|e| e.what != What::Folder).map(|e| e.modified_ns).max().unwrap_or(0);
        d.shut = shut;
        if !(self.tell)(&self.so_far) {
            return Err(Stop::Asked);
        }
        Ok(new)
    }

    /// Files that share only some of their blocks. Those that had blocks in common with a file that went or changed
    /// (`before`: where its blocks were) are read again, wherever they are: how much is their own is something else now.
    /// Then, as long as there are any, the places of the blocks of all clones are asked for: they may be the others.
    fn places(&mut self, before: &HashMap<u64, Box<[Run]>>) -> Result<(), Stop> {
        let look = self.index.look;
        let top = Folder::open(self.root).map_err(|e| Stop::Failed(format!("{}: {e}", self.root.display())))?;
        if !before.is_empty() {
            let mut taken: Vec<Run> = before.values().flat_map(|r| r.iter().copied()).collect();
            taken.sort_unstable();
            // Runs that share a beginning or lie in each other are one here.
            taken.dedup_by(|b, a| {
                let one = b.0 < a.0 + a.1;
                if one {
                    a.1 = a.1.max(b.0 + b.1 - a.0);
                }
                one
            });
            let meets = |r: &Run| taken.get(taken.partition_point(|t| t.0 + t.1 <= r.0)).is_some_and(|t| t.0 < r.0 + r.1);
            let had = |d: &Dir| d.read != look && d.runs.iter().any(|(_, runs)| runs.iter().any(meets));
            let ask: Vec<u32> = (0..self.index.dirs.len() as u32).filter(|id| had(&self.index.dirs[*id as usize])).collect();
            for id in ask {
                if let Ok(f) = top.descend(&self.index.path(id)) {
                    self.once(&f, id, &mut Shared::default())?;
                }
            }
        }
        if !self.index.dirs.iter().any(|d| d.files.iter().any(Rec::partly)) {
            self.index.dirs.iter_mut().for_each(|d| d.runs = Vec::new());
            return Ok(());
        }
        let mut known: HashSet<u64> = self.index.clone_places().into_keys().collect();
        for id in 0..self.index.dirs.len() {
            let d = &self.index.dirs[id];
            let mut ask: HashMap<u64, u32> = d.files.iter().enumerate().filter(|(_, r)| r.refs > 1 && known.insert(r.clone)).map(|(i, r)| (r.inode, i as u32)).collect();
            if ask.is_empty() {
                continue;
            }
            // Its name is not kept.
            let Ok(folder) = top.descend(&self.index.path(id as u32)) else { continue };
            for e in folder.read(&mut self.buf).unwrap_or_default() {
                if let Some(i) = ask.remove(&e.inode)
                    && e.clone.0 == self.index.dirs[id].files[i as usize].clone
                    && let Ok(at) = folder.runs(&e.name)
                {
                    self.index.dirs[id].runs.push((i, at.into()));
                }
            }
            if !(self.tell)(&self.so_far) {
                return Err(Stop::Asked);
            }
        }
        Ok(())
    }

    /// What the folder `name` in `parent`, which is somebody's files, is taken for: what the presets say of its names, and
    /// whether the project leaves it out. Whether a commit would record something in it is asked besides, once for each
    /// that is a build ([`super::sum::Tool::ours`]). `own` and `beside`: what is in it and in `parent`, if it was just read.
    fn what(&mut self, parent: u32, name: &str, own: Option<&[Entry]>, beside: Option<&[Entry]>) -> (Spot, Option<bool>) {
        let (top, project) = self.top(parent);
        let copy = self.root.join(self.index.path(top));
        let dir = {
            let (all, top) = (self.index.path(parent), self.index.path(top));
            all.strip_prefix(&top).unwrap_or(&all).trim_start_matches('/').to_string()
        };
        let path = join(&dir, name);
        let has = |folder: &str, n: &str| {
            let (folder, n) = n.rsplit_once('/').map_or((folder.to_string(), n), |(d, last)| (join(folder, d), last));
            let among = |all: &[Entry], n: &str| all.iter().any(|e| name_is(n, &e.name));
            match (own, beside) {
                (Some(own), _) if folder == path => return among(own, n),
                (Some(own), _) if folder.strip_prefix(&path).and_then(|r| r.strip_prefix('/')).is_some_and(|r| !among(own, r.split('/').next().unwrap_or(r))) => return false,
                (_, Some(beside)) if folder == dir => return among(beside, n),
                _ => {}
            }
            let folder = copy.join(folder);
            if n.contains('*') {
                std::fs::read_dir(folder).into_iter().flatten().flatten().any(|e| e.file_name().to_str().is_some_and(|e| name_is(n, e)))
            } else {
                folder.join(n).symlink_metadata().is_ok()
            }
        };
        let kind = self.known.presets.what_is(&project, &path, &has);
        // `dist` and `build` are also what people call their own folders: a result is one that the project leaves out.
        match kind {
            Some(k) if k.is != Is::Result || self.ignored(parent, name) => (Spot::All(StorageKind::Builds), Some(true)),
            _ if name != SCRATCH && !self.left_out(parent) && self.ignored(parent, name) => (Spot::Files, Some(false)),
            _ => (Spot::Files, None),
        }
    }

    /// The working copy that `id` is in (or whatever else holds somebody's files), and the project's id.
    fn top(&self, mut id: u32) -> (u32, String) {
        let dir = |id: u32| &self.index.dirs[id as usize];
        while dir(id).given != Spot::Copy && dir(id).parent != NONE && dir(dir(id).parent).spot.is_files() {
            id = dir(id).parent;
        }
        // `categories/<project>/work/<agent>`.
        let project = Some(dir(id).parent).filter(|p| *p != NONE).map(|p| dir(p).parent).filter(|p| *p != NONE);
        (id, project.map(|p| dir(p).name.to_string()).or_else(|| self.known.project.clone()).unwrap_or_default())
    }

    /// Is `id` a folder that the project leaves out, or in one?
    fn left_out(&self, mut id: u32) -> bool {
        while id != NONE {
            if self.index.dirs[id as usize].made.is_some() {
                return true;
            }
            id = self.index.dirs[id as usize].parent;
        }
        false
    }

    /// Does the project ignore the folder `name` in `parent`?
    fn ignored(&mut self, parent: u32, name: &str) -> bool {
        // The folders from the working copy down to `parent`.
        let mut above = Vec::new();
        let mut at = parent;
        loop {
            above.push(at);
            let d = &self.index.dirs[at as usize];
            if d.given != Spot::Files || d.parent == NONE {
                break;
            }
            at = d.parent;
        }
        let path = self.root.join(self.index.path(parent)).join(name);
        // The nearest file that says something decides; a folder in an ignored folder is ignored.
        for id in above {
            let dir = self.root.join(self.index.path(id));
            let rules = self.ignore.entry(dir.clone()).or_insert_with(|| {
                let file = dir.join(".gitignore");
                file.is_file().then(|| ignore::gitignore::Gitignore::new(file).0)
            });
            if let Some(rules) = rules {
                match rules.matched_path_or_any_parents(&path, true) {
                    ignore::Match::Ignore(_) => return true,
                    ignore::Match::Whitelist(_) => return false,
                    ignore::Match::None => {}
                }
            }
        }
        false
    }
}

impl SoFar {
    fn add(&mut self, r: &Rec) {
        let (links, refs) = (u64::from(r.links.max(1)), u64::from(r.refs.max(1)));
        let k = &mut self.kinds[r.kind as usize];
        k.0 += (r.own() + r.size().saturating_sub(r.own()) / refs) / links;
        k.1 += 1;
        self.files += 1;
    }
}

fn rec(e: &Entry, kind: StorageKind) -> Rec {
    let blocks = |n: u64| u32::try_from(n / BLOCK).unwrap_or(u32::MAX);
    let (clone, refs) = if e.clone.0 == 0 { (0, 1) } else { e.clone };
    Rec { inode: e.inode, clone, size: blocks(e.size), own: blocks(e.own), links: e.links.max(1), refs: refs.max(1), kind }
}
