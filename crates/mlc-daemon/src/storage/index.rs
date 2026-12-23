//! What is where: every folder with the sizes of its files, kept between looks so that the next one reads only what
//! changed. No contents, and names only of folders and of large files.

use super::changes::Changed;
use super::disk::{Entry, Folder, What};
use super::kind::{self, Again, Spot};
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
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Dir {
    pub name: Box<str>,
    pub parent: u32,
    inode: u64,
    pub spot: Spot,
    /// What its parent takes it for (it may know better itself).
    given: Spot,
    /// It is the folder of a tool: how it can be made again, if it surely can.
    pub made: Option<Option<Again>>,
    /// The look that read it last: of two answers about the same blocks, the later one is true.
    pub read: u32,
    modified_ns: i64,
    ignore_ns: i64,
    pub files: Vec<Rec>,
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
    pub fn all(root: &Path, spot: Spot, tell: Tell) -> Result<Index, Stop> {
        let mut index = Index { look: 1, ..Default::default() };
        let folder = Folder::open(root).map_err(|e| Stop::Failed(format!("{}: {e}", root.display())))?;
        let id = index.add("", NONE, 0, spot, None);
        Look::new(root, &mut index, tell).walk(folder, id)?;
        Ok(index)
    }

    /// Is the folder `rel` of a working copy still one that can be made again? Only the folders on the way are read.
    pub fn can_be_made(copy: &Path, rel: &str) -> bool {
        let Ok(mut folder) = Folder::open(copy) else { return false };
        let mut index = Index { look: 1, ..Default::default() };
        let mut at = index.add("", NONE, 0, Spot::Copy, None);
        let mut always = |_: &SoFar| true;
        let mut look = Look::new(copy, &mut index, &mut always);
        for name in rel.split('/') {
            if look.read(&folder, at, &mut Shared::default()).is_err() {
                return false;
            }
            let (kid, known) = look.index.find(&join(&look.index.path(at), name));
            let Ok(next) = folder.open_in(name) else { return false };
            if !known {
                return false;
            }
            (at, folder) = (kid, next);
        }
        // It may say itself what it is.
        look.read(&folder, at, &mut Shared::default()).is_ok() && look.index.dirs[at as usize].made.flatten().is_some()
    }

    /// Look at what changed since this was made. `false`: that cannot be known, look at everything.
    pub fn again(&mut self, root: &Path, changed: Changed, tell: Tell) -> Result<bool, Stop> {
        let Changed::Folders(mut folders) = changed else { return Ok(false) };
        folders.sort();
        let top = Folder::open(root).map_err(|e| Stop::Failed(format!("{}: {e}", root.display())))?;
        self.look += 1;
        let look_no = self.look;
        // What shared its blocks with a file that came, went or changed says something else now, wherever it is.
        let mut touched = Shared::default();
        let mut look = Look::new(root, self, tell);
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
                Err(_) => {}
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
        Ok(true)
    }

    fn add(&mut self, name: &str, parent: u32, inode: u64, given: Spot, made: Option<Option<Again>>) -> u32 {
        let dir = Dir { name: name.into(), parent, inode, spot: given, given, made, read: 0, modified_ns: 0, ignore_ns: 0, files: Vec::new(), large: Vec::new(), dirs: Vec::new() };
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
            (d.files, d.large, d.name, d.parent, d.made, d.read) = (Vec::new(), Vec::new(), "".into(), NONE, None, 0);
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

/// What files elsewhere may say something else about now.
#[derive(Default)]
struct Shared {
    /// Blocks that several files had.
    clones: HashSet<u64>,
    /// Files with several names that got one, lost one or were written to.
    files: HashSet<u64>,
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
    }
}

struct Look<'a> {
    root: &'a Path,
    index: &'a mut Index,
    buf: Vec<u8>,
    ignore: HashMap<PathBuf, Option<ignore::gitignore::Gitignore>>,
    so_far: SoFar,
    tell: Tell<'a>,
}

impl<'a> Look<'a> {
    fn new(root: &'a Path, index: &'a mut Index, tell: Tell<'a>) -> Self {
        Self { root, index, buf: Vec::new(), ignore: HashMap::new(), so_far: SoFar::default(), tell }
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
            let Ok(f) = folder.open_in(&self.index.dirs[next as usize].name) else { continue };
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
            if let Ok(f) = folder.open_in(&self.index.dirs[new as usize].name) {
                self.walk(f, new)?;
                self.index.each_below(new, &mut |d| touched.between(&[], &d.files));
            }
        }
        Ok(())
    }

    /// Read one folder. Returns the folders in it that have to be looked at from scratch.
    fn read(&mut self, folder: &Folder, id: u32, touched: &mut Shared) -> Result<Vec<u32>, Stop> {
        // Asked first: what comes while it is read is seen next time.
        let modified_ns = folder.modified_in("").unwrap_or(0);
        // A folder that went away, or that may not be read, is empty for us.
        let entries = folder.read(&mut self.buf).unwrap_or_default();
        let has = |n: &str| match n.strip_prefix('*') {
            Some(end) => entries.iter().any(|e| e.name.ends_with(end)),
            None => entries.iter().any(|e| e.name == n),
        };
        let (given, before) = (self.index.dirs[id as usize].given, self.index.dirs[id as usize].spot);
        let mut spot = given;
        if given == Spot::Files {
            let d = &self.index.dirs[id as usize];
            let parent = if d.parent == NONE { String::new() } else { self.index.path(d.parent) };
            let listed = || kind::PYTHON_LISTS.iter().any(|l| self.root.join(&parent).join(l).exists());
            let found = kind::by_contents(&d.name, &has, &listed);
            if let Some(f) = found {
                spot = Spot::All(f.kind);
            }
            self.index.dirs[id as usize].made = found.map(|f| f.again);
        }
        let ignore_ns = entries.iter().find(|e| e.name == ".gitignore").map_or(0, |e| e.modified_ns);
        let d = &mut self.index.dirs[id as usize];
        let afresh = d.read == 0 || spot != before || d.ignore_ns != ignore_ns;
        let mut old: HashMap<Box<str>, u32> = std::mem::take(&mut d.dirs).into_iter().map(|k| (self.index.dirs[k as usize].name.clone(), k)).collect();
        let (mut files, mut large, mut dirs, mut new) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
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
                    files.push(r);
                }
                What::Folder => {
                    let (given, made) = self.folder(id, spot, &e.name, &has);
                    // Another folder of the same name is another folder.
                    let same = old.get(e.name.as_str()).copied().filter(|k| {
                        let d = &self.index.dirs[*k as usize];
                        !afresh && d.inode == e.inode && d.given == given
                    });
                    dirs.push(match same {
                        Some(k) => {
                            old.remove(e.name.as_str());
                            if made.is_some() {
                                self.index.dirs[k as usize].made = made;
                            }
                            k
                        }
                        None => {
                            let k = self.index.add(&e.name, id, e.inode, given, made);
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
        (d.files, d.large, d.dirs, d.spot, d.modified_ns, d.ignore_ns, d.read) = (files, large, dirs, spot, modified_ns, ignore_ns, look);
        if !(self.tell)(&self.so_far) {
            return Err(Stop::Asked);
        }
        Ok(new)
    }

    fn folder(&mut self, parent: u32, spot: Spot, name: &str, has: &dyn Fn(&str) -> bool) -> (Spot, Option<Option<Again>>) {
        if let Some(s) = spot.below(name) {
            return (s, None);
        }
        let ignored = std::cell::OnceCell::new();
        let me = std::cell::RefCell::new(&mut *self);
        let ignored = || *ignored.get_or_init(|| me.borrow_mut().ignored(parent, name));
        match kind::folder(name, has, &ignored) {
            Some(f) => (Spot::All(f.kind), Some(f.again)),
            None => (Spot::Files, None),
        }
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
