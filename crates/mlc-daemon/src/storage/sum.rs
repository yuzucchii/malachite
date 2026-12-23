//! From the index to numbers that are true: what becomes free when something goes, each block once.

use super::disk::Run;
use super::index::{Index, NONE, Rec, join};
use super::kind::{Spot, refills};
use mlc_protocol::{AgentId, CategoryId, Millis, StorageKind};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Sum {
    pub bytes: u64,
    pub files: u64,
}

impl std::ops::AddAssign for Sum {
    fn add_assign(&mut self, o: Sum) {
        self.bytes += o.bytes;
        self.files += o.files;
    }
}

pub(crate) type Kinds = [Sum; 10];

fn add(to: &mut Kinds, from: &Kinds) { to.iter_mut().zip(from).for_each(|(a, b)| *a += *b) }

fn less(from: &Kinds, minus: &Kinds) -> Kinds {
    std::array::from_fn(|i| Sum { bytes: from[i].bytes.saturating_sub(minus[i].bytes), files: from[i].files.saturating_sub(minus[i].files) })
}

pub(crate) fn total(k: &Kinds) -> Sum {
    let mut s = Sum::default();
    k.iter().for_each(|x| s += *x);
    s
}

/// A large file, shown under the smallest folder that holds everybody who shares it.
struct Thing {
    bytes: u64,
    kind: StorageKind,
    /// Its folder, and its place among the large files there.
    dir: u32,
    large: u32,
}

/// Several files, or names of one file, that have the same blocks.
struct Same {
    rec: Rec,
    read: u32,
    seen: u32,
    who: Who,
}

/// Those who hold the same blocks.
#[derive(Clone, Copy)]
struct Who {
    /// The smallest folder with all of them; the shelf (`cache/fp`) aside.
    holds: u32,
    shelf: u32,
    kind: StorageKind,
    /// One of them: folder and place.
    one: (u32, u32),
}

/// Blocks of one file, or of files that have all of them in common, that somebody else may have too.
struct Part<'a> {
    who: Who,
    bytes: u64,
    runs: &'a [Run],
    others: Others,
}

/// Who has the blocks of a [`Part`] too.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Others {
    /// All of them are in the index.
    Here,
    /// One of them is not.
    Outside,
    /// Only the places of the blocks say it.
    Unknown,
}

/// Which parts have blocks in common, and how many bytes: by their places in `parts`.
fn in_common(parts: &[Part]) -> BTreeMap<Vec<u32>, u64> {
    let mut edges: Vec<(u64, bool, u32)> = Vec::new();
    for (i, p) in parts.iter().enumerate() {
        edges.extend(p.runs.iter().flat_map(|(from, n)| [(*from, true, i as u32), (from + n, false, i as u32)]));
    }
    edges.sort_unstable();
    let mut out = BTreeMap::new();
    // How often each part has the block at `at`.
    let (mut here, mut at) = (BTreeMap::<u32, u32>::new(), 0);
    for (to, begins, i) in edges {
        if here.len() > 1 && to > at {
            *out.entry(here.keys().copied().collect()).or_default() += to - at;
        }
        at = to;
        let n = here.entry(i).or_default();
        *n = if begins { *n + 1 } else { n.saturating_sub(1) };
        if *n == 0 {
            here.remove(&i);
        }
    }
    out
}

/// What everything below each folder comes to.
pub(crate) struct Totals {
    /// By folder: everything below it that nobody outside of it shares.
    pub below: Vec<Kinds>,
    things: Vec<Vec<Thing>>,
    /// Blocks that no folder here can free: files elsewhere have them too.
    pub outside: u64,
}

struct Adding<'a> {
    index: &'a Index,
    depth: Vec<u32>,
    own: Totals,
}

impl Adding<'_> {
    /// The smallest folder with both.
    fn holds(&self, mut a: u32, mut b: u32) -> u32 {
        while a != b {
            if self.depth[a as usize] < self.depth[b as usize] {
                b = self.index.dirs[b as usize].parent;
            } else {
                a = self.index.dirs[a as usize].parent;
            }
        }
        a
    }

    fn who(&self, dir: u32, one: (u32, u32), kind: StorageKind) -> Who {
        let shelf = self.index.dirs[dir as usize].spot == Spot::Shelf;
        Who { holds: if shelf { NONE } else { dir }, shelf: if shelf { dir } else { NONE }, kind, one }
    }

    fn both(&self, a: Who, b: Who) -> Who {
        let shelf = if a.shelf == NONE { b.shelf } else { a.shelf };
        match (a.holds, b.holds) {
            (NONE, _) => Who { shelf, ..b },
            (_, NONE) => Who { shelf, ..a },
            (x, y) => Who { holds: self.holds(x, y), shelf, kind: a.kind.min(b.kind), one: a.one },
        }
    }

    fn join(&self, s: &mut Same, dir: u32, one: (u32, u32), kind: StorageKind) {
        let who = self.who(dir, one, kind);
        s.who = if s.seen == 0 { who } else { self.both(s.who, who) };
        s.seen += 1;
    }

    /// Where the blocks of `s` belong. A file that is on the shelf too stays there when an agent goes: that is the
    /// project's, not the agent's.
    fn place(&self, s: &Who) -> (u32, StorageKind) {
        if s.holds == NONE {
            return (s.shelf, StorageKind::Caches);
        }
        let mut at = s.holds;
        while s.shelf != NONE && !matches!(self.index.dirs[at as usize].spot, Spot::Project | Spot::Projects | Spot::Root) {
            at = self.index.dirs[at as usize].parent;
        }
        (at, s.kind)
    }

    fn bytes(&mut self, at: u32, kind: StorageKind, bytes: u64, one: (u32, u32)) {
        self.own.below[at as usize][kind as usize].bytes += bytes;
        if bytes >= super::index::LARGE
            && let Ok(large) = self.index.dirs[one.0 as usize].large.binary_search_by_key(&one.1, |(i, _)| *i)
        {
            self.own.things[at as usize].push(Thing { bytes, kind, dir: one.0, large: large as u32 });
        }
    }
}

impl Totals {
    /// Of the whole index, or as if only the folders in `only` were to go.
    pub fn of(index: &Index, only: Option<&[bool]>) -> Totals {
        let n = index.dirs.len();
        // Parents before children.
        let (mut order, mut depth) = (vec![0u32], vec![0u32; n]);
        let mut at = 0;
        while at < order.len() {
            for d in &index.dirs[order[at] as usize].dirs {
                depth[*d as usize] = depth[order[at] as usize] + 1;
                order.push(*d);
            }
            at += 1;
        }
        let empty = Totals { below: vec![Kinds::default(); n], things: (0..n).map(|_| Vec::new()).collect(), outside: 0 };
        let mut a = Adding { index, depth, own: empty };
        let chosen: Vec<u32> = order.iter().copied().filter(|d| only.is_none_or(|o| o[*d as usize])).collect();
        let files = || chosen.iter().flat_map(|d| index.dirs[*d as usize].files.iter().enumerate().map(move |(i, r)| (*d, i as u32, r)));

        // Which blocks have several owners. The latest answer counts: another file may have been cloned since.
        let (mut links, mut clones): (HashMap<u64, Same>, HashMap<u64, Same>) = (HashMap::new(), HashMap::new());
        let same = |r: &Rec, read: u32| Same { rec: *r, read, seen: 0, who: Who { holds: NONE, shelf: NONE, kind: r.kind, one: (NONE, 0) } };
        for (d, _, r) in files() {
            let read = index.dirs[d as usize].read;
            for (map, key, several) in [(&mut links, r.inode, r.links > 1), (&mut clones, r.clone, r.refs > 1)] {
                if several {
                    let s = map.entry(key).or_insert_with(|| same(r, read));
                    if s.read < read {
                        (s.rec, s.read) = (*r, read);
                    }
                }
            }
        }
        for (d, _, r) in files() {
            let read = index.dirs[d as usize].read;
            for (map, key, several) in [(&mut links, r.inode, r.links > 1), (&mut clones, r.clone, r.refs > 1)] {
                if !several && let Some(s) = map.get_mut(&key) && s.read < read {
                    (s.rec, s.read) = (*r, read);
                }
            }
        }

        // Where the blocks of files are that share some of theirs, and of one file of each set of clones.
        let mut of_file: HashMap<(u32, u32), &[Run]> = HashMap::new();
        let mut of_clones: HashMap<u64, &[Run]> = HashMap::new();
        for d in &order {
            let it = &index.dirs[*d as usize];
            for (i, runs) in &it.runs {
                of_file.insert((*d, *i), runs);
                of_clones.insert(it.files[*i as usize].clone, runs);
            }
        }
        let mut parts: Vec<Part> = Vec::new();

        // A file: what is its own goes with it, the rest with the last of those who share it.
        let mut file = |a: &mut Adding, dir: u32, one: (u32, u32), r: &Rec, kind: StorageKind| {
            if let Some(s) = clones.get_mut(&r.clone).filter(|s| s.rec.refs > 1 && r.clone != 0) {
                a.join(s, dir, one, kind);
                a.bytes(dir, kind, s.rec.own(), one);
            } else {
                a.bytes(dir, kind, r.own(), one);
                if r.partly() {
                    let runs = of_file.get(&one).copied().unwrap_or_default();
                    parts.push(Part { who: a.who(dir, one, kind), bytes: r.size().saturating_sub(r.own()), runs, others: Others::Unknown });
                }
            }
        };
        for (d, i, r) in files() {
            a.own.below[d as usize][r.kind as usize].files += 1;
            match links.get_mut(&r.inode).filter(|s| s.rec.links > 1) {
                Some(s) => a.join(s, d, (d, i), r.kind),
                None => file(&mut a, d, (d, i), r, r.kind),
            }
        }
        for s in links.values().filter(|s| s.rec.links > 1) {
            if s.seen >= s.rec.links {
                let (dir, kind) = a.place(&s.who);
                file(&mut a, dir, s.who.one, &s.rec, kind);
            } else {
                a.own.outside += s.rec.own();
            }
        }
        for s in clones.values().filter(|s| s.rec.refs > 1) {
            let runs = of_clones.get(&s.rec.clone).copied().unwrap_or_default();
            let others = if s.seen >= s.rec.refs { Others::Here } else { Others::Outside };
            parts.push(Part { who: s.who, bytes: s.rec.size().saturating_sub(s.rec.own()), runs, others });
        }
        // Files that do not go with the chosen folders hold their blocks like files outside.
        for d in order.iter().filter(|d| only.is_some_and(|o| !o[**d as usize])) {
            let it = &index.dirs[*d as usize];
            for (i, runs) in &it.runs {
                let r = &it.files[*i as usize];
                if r.partly() || !clones.contains_key(&r.clone) {
                    parts.push(Part { who: a.who(*d, (*d, *i), r.kind), bytes: 0, runs, others: Others::Outside });
                }
            }
        }
        // Blocks that several of them have count once, where all of them are. (That a file outside has these too, macOS
        // does not say.) What a file shares with none of them it shares with one outside.
        for (who, bytes) in in_common(&parts) {
            let all = who.iter().map(|i| parts[*i as usize].who).reduce(|x, y| a.both(x, y));
            who.iter().for_each(|i| parts[*i as usize].bytes = parts[*i as usize].bytes.saturating_sub(bytes));
            if let Some(all) = all.filter(|_| who.iter().all(|i| parts[*i as usize].others != Others::Outside)) {
                let (dir, kind) = a.place(&all);
                a.bytes(dir, kind, bytes, all.one);
            } else {
                a.own.outside += bytes;
            }
        }
        for p in &parts {
            if p.others == Others::Here {
                let (dir, kind) = a.place(&p.who);
                a.bytes(dir, kind, p.bytes, p.who.one);
            } else {
                a.own.outside += p.bytes;
            }
        }
        let mut own = a.own;
        for d in order.iter().rev().filter(|d| **d != 0) {
            let k = own.below[*d as usize];
            add(&mut own.below[index.dirs[*d as usize].parent as usize], &k);
        }
        own
    }
}

/// What goes when all of `dirs` (none of them inside another) go.
pub(crate) fn freed(index: &Index, dirs: &[u32]) -> Sum {
    let mut only = vec![false; index.dirs.len()];
    let mut stack = dirs.to_vec();
    while let Some(d) = stack.pop() {
        only[d as usize] = true;
        stack.extend(&index.dirs[d as usize].dirs);
    }
    total(&Totals::of(index, Some(&only)).below[0])
}

/// The largest things of somebody.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Item {
    /// Below the data folder.
    pub path: String,
    pub name: String,
    pub folder: bool,
    pub sum: Sum,
}

/// What one agent, one project beside its agents, or Malachite itself holds.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Share {
    pub category: Option<CategoryId>,
    pub agent: Option<AgentId>,
    /// `None`: every kind together.
    pub kind: Option<StorageKind>,
    pub sum: Sum,
    pub items: Vec<Item>,
}

/// A build in an agent's files, or a folder that the project leaves out and nobody knows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Tool {
    pub path: String,
    pub category: CategoryId,
    pub agent: AgentId,
    /// Path in the agent's folder.
    pub name: String,
    /// Next to the working copy (`CARGO_TARGET_DIR`), not in it.
    pub room: bool,
    /// How it comes back, in a sentence. `None`: something may be in it that is nowhere else.
    pub again: Option<String>,
    /// A file in it (path in the agent's folder) that the project does not ignore: a commit records it, so it is work.
    pub ours: Option<String>,
    /// The bytes of finished results in it: they stay.
    pub results: u64,
    /// Another number as soon as something in it changes.
    pub mark: u64,
    pub sum: Sum,
}

impl Tool {
    /// Cleaning may remove it.
    pub fn goes(&self) -> bool { self.again.is_some() && self.ours.is_none() }
    /// What a cleaning wins.
    pub fn frees(&self) -> u64 { if self.goes() { self.sum.bytes.saturating_sub(self.results) } else { 0 } }
}

/// The working copy of an agent.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Copy {
    pub category: CategoryId,
    pub agent: AgentId,
    /// Without what counts as shared.
    pub sum: Sum,
    /// Another number as soon as something in it changes.
    pub mark: u64,
}

/// Everything a page needs, for as long as nobody looks again.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Counted {
    pub at_ms: Millis,
    pub outside: u64,
    pub kinds: Kinds,
    /// By project; `None` is Malachite itself.
    pub projects: Vec<(Option<CategoryId>, Kinds)>,
    pub shares: Vec<Share>,
    pub tools: Vec<Tool>,
    /// Scratch folders of agents: in no version, never cleaned.
    pub scratch: Vec<(CategoryId, AgentId, String, Sum)>,
    pub copies: Vec<Copy>,
    /// The build store: builds at rest, each piece once for all agents.
    pub compressed: Sum,
    /// What fills again by itself: caches of the agents' tools, and copies of files that no working copy uses.
    pub caches: Vec<(String, Sum)>,
    /// What else is in the folders of those tools: programs that agents installed, settings.
    pub installed: Vec<(String, Sum)>,
    /// Folders that could not be read: what is in them is missing here.
    pub unread: Vec<String>,
    pub releases: Vec<(String, Sum)>,
}

/// The files every working copy is cloned from.
pub(crate) const SHELF: &str = "cache/fp";
/// Shown per owner and kind.
const ITEMS: usize = 12;

/// An id as it is in a folder's name.
pub(crate) fn id<T: serde::de::DeserializeOwned>(name: &str) -> Option<T> { serde_json::from_value(serde_json::Value::String(name.into())).ok() }

pub(crate) fn count(index: &Index, at_ms: Millis) -> Counted {
    let t = Totals::of(index, None);
    let mut c = Counted { at_ms, outside: t.outside, kinds: t.below[0], unread: index.unread(), ..Default::default() };
    let kids = |d: u32| index.dirs[d as usize].dirs.iter().copied();
    let named = |d: u32, name: &str| kids(d).find(|k| &*index.dirs[*k as usize].name == name);
    let name = |d: u32| &*index.dirs[d as usize].name;

    let projects: Vec<u32> = named(0, "categories").into_iter().flat_map(kids).collect();
    let mut malachite = t.below[0];
    for p in projects {
        let sums = t.below[p as usize];
        let Some(category) = id::<CategoryId>(name(p)) else { continue };
        malachite = less(&malachite, &sums);
        c.projects.push((Some(category), sums));
        let mut agents: HashMap<AgentId, Vec<u32>> = HashMap::new();
        for room in ["work", "target"].iter().filter_map(|r| named(p, r)) {
            for d in kids(room) {
                if let Some(a) = id(name(d)) {
                    agents.entry(a).or_default().push(d);
                }
            }
        }
        let mut beside = sums;
        let mut theirs = Vec::new();
        for (agent, dirs) in agents {
            let mut k = Kinds::default();
            dirs.iter().for_each(|d| add(&mut k, &t.below[*d as usize]));
            beside = less(&beside, &k);
            shares(index, &t, &mut c.shares, (Some(category), Some(agent)), &k, &dirs, &[]);
            for d in &dirs {
                tools(index, &t, *d, category, agent, &mut c.tools);
                if index.dirs[*d as usize].spot == Spot::Copy {
                    c.copies.push(Copy { category, agent, sum: total(&t.below[*d as usize]), mark: mark(index, *d) });
                    if let Some(s) = named(*d, mlc_agent::SCRATCH_DIR) {
                        c.scratch.push((category, agent, index.path(s), total(&t.below[s as usize])));
                    }
                }
            }
            theirs.extend(dirs);
        }
        shares(index, &t, &mut c.shares, (Some(category), None), &beside, &[p], &theirs);
    }
    let one = |d: u32| (index.path(d), total(&t.below[d as usize]));
    if let (d, true) = index.find("builds") {
        c.compressed = one(d).1;
    }
    if let (d, true) = index.find("releases") {
        c.releases.extend(kids(d).map(one));
    }
    if let (room, true) = index.find("sandbox/cache") {
        for tool in kids(room) {
            let (path, mut rest) = one(tool);
            for part in refills(name(tool)).unwrap_or_default() {
                if let (d, true) = index.find(&format!("{path}/{part}")) {
                    let (path, sum) = one(d);
                    rest = Sum { bytes: rest.bytes.saturating_sub(sum.bytes), files: rest.files.saturating_sub(sum.files) };
                    c.caches.push((path, sum));
                }
            }
            if rest.files > 0 {
                c.installed.push((path, rest));
            }
        }
    }
    if let (d, true) = index.find(SHELF) {
        c.caches.push((SHELF.into(), total(&t.below[d as usize])));
    }
    c.projects.push((None, malachite));
    shares(index, &t, &mut c.shares, (None, None), &malachite, &[0], &named(0, "categories").into_iter().collect::<Vec<_>>());
    c.projects.retain(|(_, k)| total(k).files > 0);
    c.projects.sort_by_key(|(_, k)| Reverse(total(k).bytes));
    c.shares.sort_by_key(|s| Reverse(s.sum.bytes));
    c.tools.sort_by_key(|m| Reverse(m.sum.bytes));
    c.scratch.sort_by_key(|s| Reverse(s.3.bytes));
    c
}

/// Of all that is below `dir`, whatever the order it was read in.
fn mark(index: &Index, dir: u32) -> u64 {
    use std::hash::{Hash, Hasher};
    let (mut sum, mut stack) = (0u64, vec![dir]);
    while let Some(d) = stack.pop() {
        let it = &index.dirs[d as usize];
        let mut h = std::hash::DefaultHasher::new();
        (&it.name, it.modified_ns, it.newest_ns, it.files.len()).hash(&mut h);
        sum = sum.wrapping_add(h.finish());
        stack.extend(&it.dirs);
    }
    sum
}

/// The builds below `dir`, the outermost ones, and folders that nobody knows and that hold no build and no repository.
/// How they come back is not said yet ([`super::judge`]).
fn tools(index: &Index, t: &Totals, dir: u32, category: CategoryId, agent: AgentId, out: &mut Vec<Tool>) {
    let room = index.dirs[dir as usize].spot == Spot::All(StorageKind::Builds);
    let top = index.path(dir);
    let kids = |d: u32| index.dirs[d as usize].dirs.iter().copied();
    let alone = |d: u32| {
        let mut stack: Vec<u32> = kids(d).collect();
        while let Some(d) = stack.pop() {
            if index.dirs[d as usize].made == Some(true) || &*index.dirs[d as usize].name == ".git" {
                return false;
            }
            stack.extend(kids(d));
        }
        true
    };
    let mut stack = vec![dir];
    while let Some(d) = stack.pop() {
        let it = &index.dirs[d as usize];
        if room || it.made == Some(true) || (it.made == Some(false) && alone(d)) {
            let path = index.path(d);
            let name = if room { "Build folder".into() } else { path[top.len() + 1..].to_string() };
            out.push(Tool { path, category, agent, name, room, again: None, ours: None, results: 0, mark: mark(index, d), sum: total(&t.below[d as usize]) });
        } else if it.spot.is_files() {
            stack.extend(&it.dirs);
        }
    }
}

fn shares(index: &Index, t: &Totals, out: &mut Vec<Share>, (category, agent): (Option<CategoryId>, Option<AgentId>), kinds: &Kinds, tops: &[u32], not: &[u32]) {
    let all = total(kinds);
    if all.files == 0 && all.bytes == 0 {
        return;
    }
    let mut one = |kind: Option<StorageKind>, sum: Sum| out.push(Share { category, agent, kind, sum, items: items(index, t, tops, not, kind, sum.bytes) });
    one(None, all);
    for k in StorageKind::ALL {
        let sum = kinds[k as usize];
        if sum.files > 0 || sum.bytes > 0 {
            one(Some(k), sum);
        }
    }
}

/// The largest things below `tops` without `not`: folders are opened as long as that says more. One that is mostly one
/// thing says less than that thing.
fn items(index: &Index, t: &Totals, tops: &[u32], not: &[u32], kind: Option<StorageKind>, of: u64) -> Vec<Item> {
    #[derive(Clone, Copy)]
    enum At {
        Dir(u32),
        File(u32, u32),
    }
    let sum = |d: u32| match kind {
        Some(k) => t.below[d as usize][k as usize],
        None => total(&t.below[d as usize]),
    };
    let inside = |d: u32| {
        let it = &index.dirs[d as usize];
        let dirs = it.dirs.iter().filter(|k| !not.contains(k)).map(|k| (sum(*k), At::Dir(*k)));
        let files = t.things[d as usize].iter().filter(|x| kind.is_none_or(|k| k == x.kind)).map(|x| (Sum { bytes: x.bytes, files: 1 }, At::File(x.dir, x.large)));
        let mut v: Vec<(Sum, At)> = dirs.chain(files).filter(|(s, _)| s.bytes > 0).collect();
        v.sort_by_key(|(s, _)| Reverse(s.bytes));
        v.truncate(ITEMS);
        v
    };
    // The rooms the data folder keeps its things in say nothing to anybody.
    let room = |d: u32| matches!(index.dirs[d as usize].spot, Spot::Copies | Spot::BuildRoom | Spot::CacheRoom | Spot::Ui);
    let mut found: Vec<(Sum, At)> = Vec::new();
    for top in tops {
        if index.dirs[*top as usize].spot == Spot::All(StorageKind::Builds) {
            found.push((sum(*top), At::Dir(*top)));
        } else {
            found.extend(inside(*top));
        }
    }
    let mut closed: Vec<u32> = Vec::new();
    loop {
        found.sort_by_key(|(s, _)| Reverse(s.bytes));
        found.truncate(ITEMS);
        let open = found.iter().enumerate().find_map(|(i, (s, at))| match at {
            At::Dir(d) if !closed.contains(d) => Some((i, *s, *d)),
            _ => None,
        });
        let Some((i, s, d)) = open else { break };
        let kids = if index.dirs[d as usize].spot.is_files() || room(d) { inside(d) } else { Vec::new() };
        let most = kids.first().map_or(0, |(k, _)| k.bytes);
        if room(d) || (most > 0 && (most * 5 >= s.bytes * 2 || (s.bytes * 4 > of && most * 10 >= s.bytes))) {
            found.remove(i);
            found.extend(kids);
        } else {
            closed.push(d);
        }
    }
    let top = tops.first().map(|d| index.path(*d)).unwrap_or_default();
    found
        .into_iter()
        .filter(|(s, _)| s.bytes > 0)
        .map(|(sum, at)| {
            let (path, folder) = match at {
                At::Dir(d) => (index.path(d), true),
                At::File(d, n) => {
                    let dir = index.path(d);
                    (join(&dir, &index.dirs[d as usize].large[n as usize].1), false)
                }
            };
            let name = if tops.contains(&index.find(&path).0) && folder {
                "Build folder".to_string()
            } else {
                path.strip_prefix(&top).unwrap_or(&path).trim_start_matches('/').to_string()
            };
            Item { path, name, folder, sum }
        })
        .collect()
}
