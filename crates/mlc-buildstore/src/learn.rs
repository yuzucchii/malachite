//! Builds of tools nobody wrote a preset for: learned from what commands do.
//!
//! A folder of a working copy the project ignores is a build when commands wrote everything in it, and
//!
//! * the same command wrote in it again: then a preset is written that lets it be packed, which loses nothing;
//! * it was gone, or an agent's fresh copy never had it, and the same command made it again, much like before: then the
//!   preset also says so ([`Kind::again`](crate::Kind)), and the owner's settings may delete it.
//!
//! What proves it is the time each file was last changed ([`Run`]): the system sets it, whatever a program does. One file
//! that no command, or one that only fetches or copies, was running for, and nothing is learned from that copy; nothing in
//! that copy is deleted either ([`Learner::sure_of`]).
//!
//! What was learned is a file in the owner's folder (`learned-<program>.toml`). One that the owner changed is not written
//! again, and what one said that the owner deleted is not learned again.

use crate::{Result, at, tree};
use mlc_protocol::Millis;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// A command of an agent, or something else that wrote files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    pub by: By,
    pub from_ms: Millis,
    /// `None`: it still runs.
    pub to_ms: Option<Millis>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum By {
    /// The program and what it was told to do (`kc build`).
    Command(String),
    /// It says nothing about what is in a folder (the store restored it; `mkdir`).
    Nobody,
    /// What it writes cannot be made again by running it, or nobody can tell.
    Unsure,
}

/// A folder in the working copy of an agent at rest.
pub struct Look<'a> {
    pub project: &'a str,
    pub project_name: &'a str,
    /// Whose copy it is.
    pub owner: &'a str,
    pub root: &'a Path,
    /// Below `root`.
    pub folder: &'a str,
    pub runs: &'a [Run],
    /// Files the agent wrote itself.
    pub edits: &'a HashSet<PathBuf>,
}

pub struct Learner {
    dir: PathBuf,
    memory: Mutex<Memory>,
}

/// What was seen so far (`.learned.toml` in the same folder).
#[derive(Default, Serialize, Deserialize)]
struct Memory {
    /// The files it wrote, and what was in them.
    #[serde(default)]
    files: BTreeMap<String, String>,
    #[serde(default)]
    folders: Vec<Seen>,
}

#[derive(Serialize, Deserialize)]
struct Seen {
    project: String,
    path: String,
    /// The owner deleted what was learned about it.
    #[serde(default)]
    never: bool,
    /// The preset that says it.
    #[serde(default)]
    file: Option<String>,
    /// How often it was made again from nothing.
    back: u32,
    /// Its bytes and some of the names in it, always the same ones of the same names.
    bytes: u64,
    names: Vec<u64>,
    last_ms: Millis,
    #[serde(default)]
    project_name: String,
    /// Runs that wrote in it, by command.
    #[serde(default)]
    by: BTreeMap<String, u32>,
    /// The copies in which commands wrote everything.
    #[serde(default)]
    copies: BTreeMap<String, OneCopy>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct OneCopy {
    /// When the folder was made.
    born: Millis,
    /// Everything changed until then was looked at.
    until: Millis,
}

/// How many names are remembered, and folders.
const NAMES: usize = 128;
const FOLDERS: usize = 1000;
const MEMORY: &str = ".learned.toml";

impl Learner {
    /// `dir`: the folder of the owner's presets.
    pub fn open(dir: &Path) -> Learner {
        let text = std::fs::read_to_string(dir.join(MEMORY)).unwrap_or_default();
        let memory = toml::from_str(&text).unwrap_or_else(|e| {
            tracing::warn!("what was learned about builds cannot be read: {e}");
            Memory::default()
        });
        Learner { dir: dir.to_path_buf(), memory: Mutex::new(memory) }
    }

    /// Look at a folder that is a candidate, or was learned. `true`: the presets changed.
    pub fn look(&self, l: &Look) -> Result<bool> {
        let folder = l.root.join(l.folder);
        let born = born(&std::fs::symlink_metadata(&folder).map_err(at(&folder))?);
        let mut m = self.memory.lock();
        self.deleted_by_owner(&mut m);
        let at = m.folders.iter().position(|s| s.project == l.project && s.path == l.folder);
        let known = at.map(|i| &m.folders[i]);
        if known.is_some_and(|s| s.never) {
            return Ok(false);
        }
        let copy = known.and_then(|s| s.copies.get(l.owner)).filter(|c| c.born == born).copied();
        let real = folder.canonicalize().unwrap_or_else(|_| folder.clone());
        let found = if l.edits.iter().any(|e| (e.starts_with(&folder) || e.starts_with(&real)) && e.exists()) { None } else { examine(&folder, l.runs, copy.map_or(0, |c| c.until)) };
        let i = match (at, &found) {
            (None, None) => return Ok(false),
            (Some(i), None) => {
                // It has something in it now that no command makes.
                if m.folders[i].copies.remove(l.owner).is_some() {
                    self.keep(&m)?;
                }
                return Ok(false);
            }
            (Some(i), Some(f)) if copy.is_some() && f.wrote.is_empty() && m.folders[i].file.is_some() => return Ok(false),
            (Some(i), Some(_)) => i,
            (None, Some(_)) => {
                m.folders.push(Seen {
                    project: l.project.into(),
                    path: l.folder.into(),
                    never: false,
                    file: None,
                    back: 0,
                    bytes: 0,
                    names: Vec::new(),
                    last_ms: 0,
                    project_name: String::new(),
                    by: BTreeMap::new(),
                    copies: BTreeMap::new(),
                });
                m.folders.len() - 1
            }
        };
        let Some(f) = found else { return Ok(false) };
        let s = &mut m.folders[i];
        if copy.is_none() && at.is_some() {
            if f.wrote.keys().any(|k| s.by.contains_key(k)) && alike(s, &f) {
                s.back += 1;
            } else if s.file.is_none() {
                // Another thing of the same name: what was seen before says nothing about it.
                s.by.clear();
            }
        }
        for (k, n) in &f.wrote {
            *s.by.entry(k.clone()).or_default() += n;
        }
        (s.bytes, s.names, s.last_ms) = (f.bytes, f.names, mlc_protocol::now_ms());
        s.project_name = l.project_name.into();
        s.copies.insert(l.owner.into(), OneCopy { born, until: f.newest });
        if s.file.is_none() && (s.back > 0 || s.by.values().any(|n| *n > 1)) {
            s.file = Some(file_name(s.command()));
        }
        // Folders nobody saw for the longest are forgotten; what was learned stays.
        while m.folders.len() > FOLDERS {
            let Some(old) = (0..m.folders.len()).filter(|i| m.folders[*i].file.is_none()).min_by_key(|i| m.folders[*i].last_ms) else { break };
            m.folders.remove(old);
        }
        let changed = self.write(&mut m)?;
        self.keep(&m)?;
        Ok(changed)
    }

    /// Is everything in this copy of a learned folder what its command makes? The owner's word goes before what was seen:
    /// for a file they changed the answer is yes.
    pub fn sure_of(&self, preset: &str, project: &str, folder: &str, owner: &str) -> bool {
        let m = self.memory.lock();
        let ours = m.files.get(preset);
        ours.is_some_and(|text| std::fs::read_to_string(self.path(preset)).is_ok_and(|now| mark(&now) != *text))
            || m.folders.iter().any(|s| s.project == project && s.path == folder && s.copies.contains_key(owner))
    }

    /// The agent is gone, with its copies.
    pub fn forget_owner(&self, owner: &str) -> Result<()> {
        let mut m = self.memory.lock();
        let had = m.folders.iter_mut().filter_map(|s| s.copies.remove(owner)).count();
        if had > 0 { self.keep(&m) } else { Ok(()) }
    }

    /// The project is gone, with everything that was learned in it.
    pub fn forget(&self, project: &str) -> Result<()> {
        let mut m = self.memory.lock();
        self.deleted_by_owner(&mut m);
        m.folders.retain(|s| s.project != project);
        self.write(&mut m)?;
        self.keep(&m)
    }

    fn path(&self, preset: &str) -> PathBuf { self.dir.join(format!("{preset}.toml")) }

    fn deleted_by_owner(&self, m: &mut Memory) {
        let gone: Vec<String> = m.files.keys().filter(|f| !self.path(f).exists()).cloned().collect();
        for f in gone {
            m.files.remove(&f);
            for s in m.folders.iter_mut().filter(|s| s.file.as_ref() == Some(&f)) {
                (s.never, s.file) = (true, None);
            }
        }
    }

    /// Write the presets that say something new. Never one that is not as it was left.
    fn write(&self, m: &mut Memory) -> Result<bool> {
        let mut changed = false;
        let names: BTreeSet<String> = m.files.keys().cloned().chain(m.folders.iter().filter_map(|s| s.file.clone())).collect();
        for name in names {
            let path = self.path(&name);
            let there = std::fs::read_to_string(&path).ok().map(|t| mark(&t));
            if there != m.files.get(&name).cloned() {
                continue;
            }
            let of: Vec<&Seen> = m.folders.iter().filter(|s| s.file.as_ref() == Some(&name)).collect();
            if of.is_empty() {
                std::fs::remove_file(&path).map_err(at(&path))?;
                m.files.remove(&name);
                changed = true;
                continue;
            }
            let text = text(&name, &of);
            if there.as_ref() != Some(&mark(&text)) {
                crate::presets::parse(&text).map_err(crate::Error::Refused)?;
                put(&path, &text)?;
                m.files.insert(name, mark(&text));
                changed = true;
            }
        }
        Ok(changed)
    }

    fn keep(&self, m: &Memory) -> Result<()> { put(&self.dir.join(MEMORY), &toml::to_string(m).map_err(|e| crate::Error::Refused(e.to_string()))?) }
}

impl Seen {
    /// The command that wrote in it most often.
    fn command(&self) -> &str { self.by.iter().max_by_key(|(_, n)| **n).map_or("", |(k, _)| k) }
}

fn mark(text: &str) -> String { blake3::hash(text.as_bytes()).to_hex()[..32].to_string() }

/// The whole file at once.
fn put(path: &Path, text: &str) -> Result<()> {
    let dir = path.parent().unwrap_or(path);
    std::fs::create_dir_all(dir).map_err(at(dir))?;
    let new = path.with_extension("new");
    std::fs::write(&new, text).map_err(at(&new))?;
    std::fs::rename(&new, path).map_err(at(path))
}

/// They run a program that they are given: a script, the command line or what comes through a pipe.
const INTERPRETERS: &[&str] = &["sh", "bash", "zsh", "python", "node", "ruby", "perl", "php", "lua", "deno", "bun", "osascript", "awk", "Rscript", "julia"];

/// Is this program (`python3.13`) one that runs another?
pub fn is_interpreter(program: &str) -> bool { INTERPRETERS.contains(&program.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.')) }

/// `kc build` → `learned-kc`, `sh tools/kc.sh` → `learned-kc`.
fn file_name(command: &str) -> String {
    let mut words = command.split(' ');
    let first = words.next().unwrap_or_default();
    let script = words.next().filter(|_| is_interpreter(first)).and_then(|w| Path::new(w).file_stem()?.to_str());
    let program = script.unwrap_or(first).to_lowercase();
    let plain: String = program.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).take(40).collect();
    format!("learned-{}", plain.trim_matches('-'))
}

fn text(name: &str, folders: &[&Seen]) -> String {
    let quoted = |s: &str| toml::Value::String(s.to_string()).to_string();
    let line = |s: &str| s.replace(|c: char| c.is_control(), " ");
    let title = name.strip_prefix("learned-").unwrap_or(name);
    let mut t = format!(
        "# Malachite learned this from what commands of agents did. Change it, and it is yours and never written again; delete it, and it is not learned again.\n\
         name = {}\ntitle = {}\nchecked = \"learned\"\n",
        quoted(name),
        quoted(&format!("{title} (learned)"))
    );
    for s in folders {
        t += &format!(
            "\n# In {}: `{}` writes it.{}\n[[folder]]\npath = {}\nis = \"build\"\nonly_in = {}\nprograms = [\"*\", \"*/*\", \"bin/**\"]\n",
            line(&s.project_name),
            line(s.command()),
            if s.back > 0 { " It was gone and came back the same way." } else { " Nobody saw yet that it comes back, so it is never deleted." },
            quoted(&s.path),
            quoted(&s.project)
        );
        if s.back > 0 {
            t += &format!("again = {}\n", quoted(&format!("{} makes it again", s.command())));
        }
    }
    t
}

/// Now, by the clock that stamps files: where a run starts. On Linux that clock goes in steps of up to 10 ms, so a file made
/// right after `now_ms()` can be older than it.
pub fn file_now_ms() -> Millis {
    #[cfg(target_os = "linux")]
    {
        let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: `t` is there for as long as the call takes.
        if unsafe { libc::clock_gettime(libc::CLOCK_REALTIME_COARSE, &mut t) } == 0 {
            return ms(t.tv_sec, t.tv_nsec);
        }
    }
    mlc_protocol::now_ms()
}

fn ms(s: i64, ns: i64) -> Millis { Millis::try_from(s.saturating_mul(1000) + ns / 1_000_000).unwrap_or(0) }

fn born(md: &std::fs::Metadata) -> Millis {
    let since = md.created().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    since.and_then(|d| Millis::try_from(d.as_millis()).ok()).unwrap_or(0)
}

struct Examined {
    bytes: u64,
    names: Vec<u64>,
    newest: Millis,
    /// How many runs of each command wrote what is new.
    wrote: BTreeMap<String, u32>,
}

/// Did commands write everything in `folder` that changed after `until`? `None`: not everything.
fn examine(folder: &Path, runs: &[Run], until: Millis) -> Option<Examined> {
    let mut x = Examined { bytes: tree::sizes(folder).1, names: Vec::new(), newest: until, wrote: BTreeMap::new() };
    let (mut names, mut wrote) = (BTreeSet::new(), BTreeSet::new());
    let mut open = vec![folder.to_path_buf()];
    let mut check = |md: &std::fs::Metadata| {
        let changed = ms(md.ctime(), md.ctime_nsec());
        x.newest = x.newest.max(changed);
        if changed <= until {
            return true;
        }
        let mut of = runs.iter().enumerate().filter(|(_, r)| r.from_ms <= changed && r.to_ms.is_none_or(|t| changed <= t)).peekable();
        let there = of.peek().is_some();
        let (mut by, mut several) = (None, false);
        for (i, r) in of {
            match &r.by {
                By::Unsure => return false,
                By::Nobody => {}
                By::Command(c) => {
                    several |= by.is_some_and(|(_, b)| b != c);
                    by = Some((i, c));
                }
            }
        }
        // Two commands at once: one of them wrote it, nobody knows which.
        if let Some(b) = by.filter(|_| !several) {
            wrote.insert(b);
        }
        there
    };
    if !check(&std::fs::symlink_metadata(folder).ok()?) {
        return None;
    }
    while let Some(dir) = open.pop() {
        for e in std::fs::read_dir(&dir).ok()?.flatten() {
            let (path, md) = (e.path(), e.metadata().ok()?);
            if !check(&md) {
                return None;
            }
            let hash = blake3::hash(path.strip_prefix(folder).ok()?.as_os_str().as_encoded_bytes());
            // TOML has no larger numbers.
            names.insert(u64::from_le_bytes(hash.as_bytes()[..8].try_into().ok()?) >> 1);
            if names.len() > NAMES {
                names.pop_last();
            }
            if md.is_dir() {
                open.push(path);
            }
        }
    }
    x.names = names.into_iter().collect();
    for (_, c) in wrote {
        *x.wrote.entry(c.clone()).or_default() += 1;
    }
    Some(x)
}

/// Is it much like before: at least half of the names, and not half or twice the size?
fn alike(before: &Seen, now: &Examined) -> bool {
    let all: BTreeSet<u64> = before.names.iter().chain(&now.names).copied().collect();
    let some: Vec<u64> = all.into_iter().take(NAMES).collect();
    let both = some.iter().filter(|n| before.names.contains(n) && now.names.contains(n)).count();
    both * 2 >= some.len() && now.bytes <= before.bytes.saturating_mul(2) && before.bytes <= now.bytes.saturating_mul(2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Presets;
    use crate::presets::Origin;
    use std::time::Duration;

    struct Rig {
        _t: tempfile::TempDir,
        dir: PathBuf,
        runs: Vec<Run>,
        edits: HashSet<PathBuf>,
        learner: Learner,
    }

    impl Rig {
        fn new() -> Rig {
            let t = tempfile::tempdir().unwrap();
            let dir = t.path().join("languages");
            Rig { runs: Vec::new(), edits: HashSet::new(), learner: Learner::open(&dir), dir, _t: t }
        }

        fn root(&self, agent: &str) -> PathBuf { self._t.path().join(agent) }

        /// `by` writes these files into `out` of the agent's copy.
        fn run(&mut self, agent: &str, by: By, files: &[&str]) {
            std::thread::sleep(Duration::from_millis(12));
            let from_ms = file_now_ms();
            for f in files {
                let p = self.root(agent).join("out").join(f);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, "made").unwrap();
            }
            self.runs.push(Run { by, from_ms, to_ms: Some(mlc_protocol::now_ms()) });
            std::thread::sleep(Duration::from_millis(12));
        }

        fn kc(&mut self, agent: &str, files: &[&str]) { self.run(agent, By::Command("kc build".into()), files) }

        fn look(&self, agent: &str) -> bool {
            let l = Look { project: "p1", project_name: "Demo", owner: agent, root: &self.root(agent), folder: "out", runs: &self.runs, edits: &self.edits };
            self.learner.look(&l).unwrap()
        }

        /// What the presets say about `out`: `Some(can it be made again)`.
        fn knows(&self) -> Option<bool> { Presets::load(&self.dir).what_is("p1", "out", &|_, _| false).map(|k| k.again.is_some()) }
    }

    const FILES: &[&str] = &["a.kx", "b/c.kx", "b/d.kx"];

    #[test]
    fn a_folder_the_same_command_writes_again_is_packed_and_one_that_came_back_may_go() {
        let mut r = Rig::new();
        r.kc("ada", FILES);
        assert!(!r.look("ada") && r.knows().is_none(), "once is not enough");
        assert!(!r.look("ada") && r.knows().is_none(), "looking again is not running again");
        r.kc("ada", &["b/c.kx"]);
        assert!(r.look("ada"));
        assert_eq!(r.knows(), Some(false), "nobody saw it come back");
        let all = Presets::load(&r.dir);
        let l = all.get("learned-kc").unwrap();
        assert!(l.origin == Origin::Learned && l.text.contains("In Demo: `kc build` writes it.") && all.problems().is_empty(), "{}", l.text);

        std::fs::remove_dir_all(r.root("ada").join("out")).unwrap();
        r.kc("ada", FILES);
        assert!(r.look("ada"));
        assert_eq!(r.knows(), Some(true));
        assert!(r.learner.sure_of("learned-kc", "p1", "out", "ada") && !r.learner.sure_of("learned-kc", "p1", "out", "bob"));
        // It is remembered by the next daemon.
        r.learner = Learner::open(&r.dir);
        assert!(r.learner.sure_of("learned-kc", "p1", "out", "ada"));
        assert!(!r.look("ada"));
    }

    #[test]
    fn a_file_is_never_older_than_the_run_that_made_it() {
        let t = tempfile::tempdir().unwrap();
        for i in 0..300 {
            let from = file_now_ms();
            let f = t.path().join(i.to_string());
            std::fs::write(&f, "x").unwrap();
            let md = std::fs::metadata(&f).unwrap();
            let made = ms(md.ctime(), md.ctime_nsec());
            assert!(from <= made && made <= mlc_protocol::now_ms(), "{from} {made}");
            std::thread::sleep(Duration::from_micros(300));
        }
    }

    #[test]
    fn a_file_is_called_like_what_makes_the_build() {
        for (command, name) in [("kc build", "learned-kc"), ("sh tools/kc.sh", "learned-kc"), ("python3.13 make_all.py", "learned-make-all"), ("configure && make", "learned-configure"), ("bash", "learned-bash")] {
            assert_eq!(file_name(command), name);
        }
    }

    #[test]
    fn the_same_command_in_a_fresh_copy_proves_it_too() {
        let mut r = Rig::new();
        r.kc("ada", FILES);
        r.look("ada");
        r.kc("bob", FILES);
        assert!(r.look("bob"));
        assert_eq!(r.knows(), Some(true));
        // Something quite different under this name is none.
        let mut r = Rig::new();
        r.kc("ada", FILES);
        r.look("ada");
        r.kc("bob", &["x", "y", "z", "u/v", "w"]);
        assert!(!r.look("bob") && r.knows().is_none());
    }

    #[test]
    fn what_no_command_wrote_is_not_learned_and_never_deleted() {
        // A file nobody was running for: the user's.
        let mut r = Rig::new();
        r.kc("ada", FILES);
        std::fs::write(r.root("ada").join("out/notes.md"), "mine").unwrap();
        r.kc("ada", &["a.kx"]);
        assert!(!r.look("ada") && r.knows().is_none());
        // A download, also while a build ran at the same time.
        let mut r = Rig::new();
        r.kc("ada", FILES);
        r.run("ada", By::Unsure, &["data.bin"]);
        let last = r.runs.last().unwrap().clone();
        r.runs.push(Run { by: By::Command("kc build".into()), ..last });
        r.kc("ada", &["a.kx"]);
        assert!(!r.look("ada") && r.knows().is_none());
        // A file the agent wrote itself, even in the middle of a command.
        let mut r = Rig::new();
        r.kc("ada", FILES);
        r.kc("ada", FILES);
        r.edits.insert(r.root("ada").join("out/a.kx"));
        assert!(!r.look("ada") && r.knows().is_none());
        // It was learned; then somebody puts something into one copy: that one is not deleted any more.
        let mut r = Rig::new();
        for agent in ["ada", "bob"] {
            r.kc(agent, FILES);
            r.look(agent);
        }
        std::fs::write(r.root("ada").join("out/notes.md"), "mine").unwrap();
        assert!(!r.look("ada"));
        assert_eq!(r.knows(), Some(true));
        assert!(!r.learner.sure_of("learned-kc", "p1", "out", "ada") && r.learner.sure_of("learned-kc", "p1", "out", "bob"));
    }

    #[test]
    fn restoring_a_build_is_nobodys_writing() {
        let mut r = Rig::new();
        r.kc("ada", FILES);
        r.look("ada");
        r.run("ada", By::Nobody, FILES);
        assert!(!r.look("ada") && r.knows().is_none(), "it proves nothing");
        r.kc("ada", &["a.kx"]);
        assert!(r.look("ada"), "and it breaks nothing");
    }

    #[test]
    fn the_owner_has_the_last_word() {
        let mut r = Rig::new();
        r.kc("ada", FILES);
        r.kc("ada", FILES);
        assert!(r.look("ada"));
        // Changed: not written again, though more is known now.
        let file = r.dir.join("learned-kc.toml");
        let theirs = std::fs::read_to_string(&file).unwrap().replace("(learned)", "is mine");
        std::fs::write(&file, &theirs).unwrap();
        r.kc("bob", FILES);
        assert!(!r.look("bob"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), theirs);
        assert!(r.learner.sure_of("learned-kc", "p1", "out", "anybody"), "what they wrote holds");
        // Deleted: not learned again.
        std::fs::remove_file(&file).unwrap();
        r.kc("ada", FILES);
        r.kc("ada", FILES);
        assert!(!r.look("ada") && !file.exists());
        // A file of that name that is theirs from the start.
        let mut r = Rig::new();
        std::fs::create_dir_all(&r.dir).unwrap();
        std::fs::write(r.dir.join("learned-kc.toml"), "name = \"learned-kc\"\ntitle = \"Mine\"\n").unwrap();
        r.kc("ada", FILES);
        r.kc("ada", FILES);
        assert!(!r.look("ada") && r.knows().is_none());
    }

    #[test]
    fn a_deleted_project_takes_along_what_was_learned_in_it() {
        let mut r = Rig::new();
        r.kc("ada", FILES);
        r.kc("ada", FILES);
        r.look("ada");
        r.learner.forget("p2").unwrap();
        r.learner.forget_owner("ada").unwrap();
        assert!(!r.learner.sure_of("learned-kc", "p1", "out", "ada"));
        assert!(r.knows().is_some());
        r.learner.forget("p1").unwrap();
        assert!(r.knows().is_none() && !r.dir.join("learned-kc.toml").exists());
    }
}
