//! From the folders a [`Jail`] names to the list of mounts that `bwrap` makes.
//!
//! Every rule belongs to a path and speaks for all that lies below it, until a rule further down says otherwise. So the
//! mounts are made from the top to the bottom. Two kinds stand above that: nothing below something hidden is mounted (but
//! for [`Jail::reveal`]), and nothing below something frozen becomes writable.
//!
//! *Why a folder is sometimes rebuilt.* A mount over `~/.claude.json` hides the file only until the owner's own Claude
//! replaces it by a rename: the kernel then takes the mount away in every namespace, and the new file is there to read.
//! And a secret that does not exist yet has nothing to mount over. So a folder that holds a secret, and in which the owner's
//! programs can write, is shown as an empty one with its entries put in one by one. The secret is not among them, and what
//! comes later does not appear.

use crate::host;
use crate::{Folder, Jail, Refused, Rule};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// Where the parts of the sandbox that exist nowhere else are found inside.
pub const INSIDE: &str = "/run/malachite";

/// Most entries a folder may have to be rebuilt: bwrap takes 9000 arguments. A fuller folder keeps its plain mounts.
const MAX_ENTRIES: usize = 1500;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum What {
    /// An empty folder nobody can write in, or an empty file.
    Empty,
    /// Another folder in this place, writable (`/tmp`).
    Private(PathBuf),
    /// The rebuilt folder (index in `folders`).
    Folder,
    Read,
    Write,
    /// Read-only, whatever is writable around it.
    Frozen,
}

pub(crate) struct Machine {
    pub wsl: bool,
    pub mountinfo: String,
    pub sockets: Vec<PathBuf>,
}

impl Machine {
    pub fn here() -> Machine {
        Machine {
            wsl: host::is_wsl(),
            mountinfo: std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default(),
            sockets: host::socket_files(&std::fs::read("/proc/net/unix").unwrap_or_default()),
        }
    }
}

struct Plan {
    /// By depth, then by path: what is above comes first.
    ops: BTreeMap<(usize, PathBuf), What>,
    folders: BTreeMap<PathBuf, Folder>,
    hidden: BTreeSet<PathBuf>,
}

fn depth(p: &Path) -> usize { p.components().count() }

impl Plan {
    /// The rule that speaks for `p` (hidden places aside).
    fn over(&self, p: &Path) -> Option<(&Path, &What)> {
        self.ops.iter().rev().find(|((_, at), _)| p.starts_with(at)).map(|((_, at), w)| (at.as_path(), w))
    }

    /// Does the file of the host at `p` show inside?
    fn shows(&self, p: &Path) -> bool {
        match self.over(p) {
            None => true,
            Some((_, What::Empty | What::Private(_))) => false,
            Some((at, What::Folder)) if at != p => {
                let entry = p.strip_prefix(at).ok().and_then(|r| r.components().next()).map(|c| c.as_os_str().to_owned());
                self.folders.get(at).is_none_or(|f| f.from == at && entry.is_some_and(|e| !f.is_hidden(&e)))
            }
            Some(_) => true,
        }
    }

    fn is_hidden(&self, p: &Path) -> bool { self.hidden.iter().any(|h| p.starts_with(h)) }

    fn set(&mut self, p: PathBuf, w: What) {
        let slot = self.ops.entry((depth(&p), p)).or_insert_with(|| w.clone());
        if *slot < w {
            *slot = w;
        }
    }
}

impl Folder {
    fn is_hidden(&self, name: &OsStr) -> bool {
        self.hide.iter().any(|h| OsStr::new(h) == name || h.strip_suffix('*').is_some_and(|p| name.to_string_lossy().starts_with(p)))
    }
    fn is_writable(&self, name: &OsStr) -> bool { self.write.iter().any(|w| OsStr::new(w) == name) }
}

struct Args(Vec<OsString>);

impl Args {
    fn add<const N: usize>(&mut self, a: [&OsStr; N]) { self.0.extend(a.iter().map(|s| s.to_os_string())); }
    fn bind(&mut self, how: &str, from: &Path, to: &Path) { self.add([how.as_ref(), from.as_ref(), to.as_ref()]); }
    /// A folder with nothing in it. Mode 0 says "permission denied" where 0755 would say "no such file".
    fn empty_dir(&mut self, at: &Path, mode: &str) { self.add(["--perms".as_ref(), mode.as_ref(), "--tmpfs".as_ref(), at.as_ref()]); }
}

/// The arguments of `bwrap` for the mounts of `jail`, and the working folder inside.
pub(crate) fn mounts(jail: &Jail, machine: &Machine) -> Result<Vec<OsString>, Refused> {
    let on = |r: Rule| jail.keeps(r);
    let mut plan = Plan { ops: BTreeMap::new(), folders: BTreeMap::new(), hidden: BTreeSet::new() };

    // Places that belong to this machine and not to an agent: the sockets of all services, other users' temporary files,
    // the X11 sockets.
    if on(Rule::Run) {
        plan.set("/run".into(), What::Empty);
        if Path::new("/var/run").is_dir() && host::real(Path::new("/var/run")) == Path::new("/var/run") {
            plan.set("/var/run".into(), What::Empty);
        }
    }
    if let Some(tmp) = &jail.tmp {
        let tmp = made(tmp)?;
        if on(Rule::Tmp) {
            for t in ["/tmp", "/var/tmp"] {
                if Path::new(t).is_dir() {
                    plan.set(host::real(Path::new(t)), What::Private(tmp.clone()));
                }
            }
        }
        plan.set(tmp, What::Write);
    } else if on(Rule::Tmp) {
        for t in ["/tmp", "/var/tmp"] {
            plan.set(host::real(Path::new(t)), What::Empty);
        }
    }

    // Windows around this Linux: its drives, and `/init`, which starts its programs.
    if machine.wsl && on(Rule::Drives) {
        let drives = host::windows_drives(&machine.mountinfo);
        // The whole of /mnt, so that a drive which Windows adds later does not show up. Its other entries stay.
        let hide = drives.iter().filter(|d| d.parent() == Some(Path::new("/mnt"))).filter_map(|d| d.file_name()).map(|n| n.to_string_lossy().into_owned());
        let hide = hide.chain(["wsl".into(), "wslg".into()]).collect();
        if Path::new("/mnt").is_dir() {
            plan.set("/mnt".into(), What::Folder);
            plan.folders.insert("/mnt".into(), Folder { at: "/mnt".into(), from: "/mnt".into(), hide, ..Folder::default() });
        }
        for d in drives {
            plan.set(d, What::Empty);
        }
        if Path::new("/init").is_file() {
            plan.set("/init".into(), What::Empty);
        }
    }

    // What the agent may write and see.
    for w in &jail.write {
        // The shared temporary folders and /run stay the private ones, also for a grant that names them.
        if ["/tmp", "/var/tmp", "/run"].iter().any(|p| host::real(w) == Path::new(p)) {
            continue;
        }
        plan.set(made(w)?, What::Write);
    }
    let mut read: Vec<PathBuf> = jail.read.iter().filter(|p| p.exists()).map(|p| host::real(p)).collect();
    // Name resolution: on many systems /etc/resolv.conf is a link into /run (or, in WSL, into /mnt/wsl).
    read.extend(["/etc/resolv.conf", "/run/current-system"].iter().map(Path::new).filter(|p| p.exists()).map(host::real));
    let mut frozen: Vec<PathBuf> = jail.freeze.iter().filter(|p| p.exists()).map(|p| host::real(p)).collect();
    if on(Rule::Hooks) {
        for w in &jail.git {
            let (git, hooks) = hooks_of(w)?;
            if let Some(git) = git {
                plan.set(git, What::Write); // a mount point cannot be renamed away
            }
            frozen.push(hooks);
        }
    }
    for f in &frozen {
        let inside: Vec<_> = plan.ops.iter().filter(|((_, p), w)| p.starts_with(f) && matches!(w, What::Write)).map(|(k, _)| k.clone()).collect();
        for k in inside {
            plan.ops.remove(&k);
        }
        plan.set(f.clone(), What::Frozen);
    }
    for r in read {
        if !plan.shows(&r) {
            plan.set(r, What::Read);
        }
    }
    for f in &jail.folders {
        let mut f = f.clone();
        f.at = if f.at.starts_with(INSIDE) { f.at.clone() } else { host::real(&f.at) };
        f.from = host::real(&f.from);
        plan.set(f.at.clone(), if f.whole { What::Write } else { What::Folder });
        plan.folders.insert(f.at.clone(), f);
    }

    // What nobody inside gets, whatever was said above.
    if on(Rule::Secrets) {
        let reveal: Vec<PathBuf> = jail.reveal.iter().map(|p| host::real(p)).collect();
        plan.hidden = jail.hide.iter().filter(|p| p.is_absolute()).map(|p| host::real(p)).filter(|p| !reveal.contains(p)).collect();
        for h in plan.hidden.clone() {
            rebuild_around(&mut plan, &h);
        }
    }
    let cwd = host::real(&jail.cwd);
    let closed = !plan.shows(&cwd) && plan.over(&cwd).is_some_and(|(at, _)| at != cwd);
    if plan.is_hidden(&cwd) || closed {
        return Err(Refused(format!("{} is closed to agents, so nothing runs in it.", cwd.display())));
    }
    let gone: Vec<_> = plan.ops.keys().filter(|(_, p)| plan.is_hidden(p)).cloned().collect();
    for k in gone {
        plan.ops.remove(&k);
        plan.folders.remove(&k.1);
    }

    let reveal: Vec<PathBuf> = jail.reveal.iter().filter(|p| p.is_file()).map(|p| host::real(p)).collect();
    // A hidden folder with something visible further down must let one through, without a list of what it holds.
    let passes: Vec<PathBuf> = reveal.iter().cloned().chain(plan.ops.keys().map(|(_, p)| p.clone())).collect();
    let mode = |h: &Path| if passes.iter().any(|r| r != h && r.starts_with(h)) { "0111" } else { "0000" };
    let talks: Vec<PathBuf> = jail.sockets.iter().chain(&jail.tmp).map(|p| host::real(p)).collect();
    let mut args = Args(Vec::new());
    let mut read_only: Vec<PathBuf> = Vec::new(); // the empty folders, once everything is mounted in them

    args.bind(if on(Rule::Writes) { "--ro-bind" } else { "--bind" }, Path::new("/"), Path::new("/"));
    args.add(["--proc".as_ref(), "/proc".as_ref(), "--dev".as_ref(), "/dev".as_ref()]);
    for ((_, at), what) in &plan.ops {
        match what {
            What::Empty if at.is_file() => args.bind("--ro-bind", Path::new("/dev/null"), at),
            What::Empty => {
                args.empty_dir(at, "0755");
                read_only.push(at.clone());
            }
            What::Private(from) => args.bind("--bind", from, at),
            What::Read | What::Frozen => args.bind("--ro-bind", at, at),
            What::Write => match plan.folders.get(at) {
                Some(f) => whole(&mut args, f, &mut read_only),
                None => args.bind("--bind", at, at),
            },
            What::Folder => {
                args.empty_dir(at, "0755");
                read_only.push(at.clone());
                if let Some(f) = plan.folders.get(at) {
                    entries(&mut args, &plan, f, &talks, &mode);
                }
            }
        }
    }
    for h in &plan.hidden {
        // Below another hidden place, in a part that is not shown at all, or already left out of a rebuilt folder.
        let above = h.parent().is_some_and(|p| plan.is_hidden(p));
        if above || !plan.shows(h) || matches!(plan.over(h), Some((at, What::Folder)) if h.parent() == Some(at)) {
            continue;
        }
        match std::fs::symlink_metadata(h) {
            Ok(m) if m.is_dir() => {
                args.empty_dir(h, mode(h));
                read_only.push(h.clone());
            }
            Ok(_) => args.bind("--ro-bind", Path::new("/dev/null"), h),
            Err(_) => {}
        }
    }
    if on(Rule::PathSockets) {
        // A read-only mount does not stop anybody from talking to a socket. Those that are there now are covered; where
        // the agent makes its own they stay.
        for s in &machine.sockets {
            let s = host::real(s);
            let covered = plan.is_hidden(&s) || talks.iter().any(|o| s.starts_with(o)) || !plan.shows(&s);
            if !covered && s.exists() && !matches!(plan.over(&s), Some((at, What::Folder)) if s.parent() == Some(at)) {
                args.bind("--ro-bind", Path::new("/dev/null"), &s);
            }
        }
    }
    for r in &reveal {
        if plan.is_hidden(r) {
            args.bind("--ro-bind", r, r);
        }
    }
    for l in jail.lent.iter().filter(|l| l.from.is_file()) {
        let at = if l.at.starts_with(INSIDE) { l.at.clone() } else { host::real(&l.at) };
        args.bind(if l.write { "--bind" } else { "--ro-bind" }, &host::real(&l.from), &at);
    }
    if let Some(docker) = &jail.docker {
        args.bind("--bind", docker, Path::new(crate::DOCKER_SOCKET));
    }
    for r in read_only.iter().rev() {
        args.add(["--remount-ro".as_ref(), r.as_ref()]);
    }
    args.add(["--chdir".as_ref(), cwd.as_ref()]);
    Ok(args.0)
}

/// `p`, created if it is missing, in its real spelling.
fn made(p: &Path) -> Result<PathBuf, Refused> {
    if !p.is_absolute() || p == Path::new("/") {
        return Err(Refused(format!("{} cannot be a writable folder of an agent.", p.display())));
    }
    if !p.exists() {
        std::fs::create_dir_all(p).map_err(|e| Refused(format!("The agent's folder {} cannot be made: {e}.", p.display())))?;
    }
    Ok(host::real(p))
}

/// Make the folder around the hidden `h` a rebuilt one, if the owner's programs can write in it.
fn rebuild_around(plan: &mut Plan, h: &Path) {
    let Some(parent) = h.ancestors().skip(1).find(|p| p.is_dir()) else { return };
    let Some(name) = h.strip_prefix(parent).ok().and_then(|r| r.components().next()).map(|c| c.as_os_str().to_string_lossy().into_owned()) else { return };
    if let Some(f) = plan.folders.get_mut(parent) {
        f.hide.push(name);
        return;
    }
    let writable_there = matches!(plan.over(parent), Some((_, What::Write | What::Private(_) | What::Empty)));
    if parent == Path::new("/") || writable_there || !plan.shows(parent) || !host::can_write(parent) {
        return;
    }
    if std::fs::read_dir(parent).map_or(0, |d| d.count()) > MAX_ENTRIES {
        return;
    }
    plan.set(parent.to_path_buf(), What::Folder);
    // `set` keeps the stronger rule: a frozen folder stays one, and its secret gets a plain mount.
    if plan.ops.get(&(depth(parent), parent.to_path_buf())) == Some(&What::Folder) {
        plan.folders.insert(parent.to_path_buf(), Folder { at: parent.into(), from: parent.into(), hide: vec![name], ..Folder::default() });
    }
}

/// The entries of a rebuilt folder.
fn entries(args: &mut Args, plan: &Plan, f: &Folder, talks: &[PathBuf], mode: &dyn Fn(&Path) -> &'static str) {
    use std::os::unix::fs::FileTypeExt;
    let Ok(dir) = std::fs::read_dir(&f.from) else { return };
    let mut all: Vec<_> = dir.flatten().collect();
    all.sort_by_key(|e| e.file_name());
    for e in all {
        let (name, from) = (e.file_name(), e.path());
        let to = f.at.join(&name);
        let Ok(kind) = e.file_type() else { continue };
        if f.is_hidden(&name) || plan.hidden.contains(&to) {
            if kind.is_dir() {
                args.add(["--perms".as_ref(), mode(&to).as_ref(), "--dir".as_ref(), to.as_ref()]);
            } else if !kind.is_symlink() {
                args.bind("--ro-bind", Path::new("/dev/null"), &to);
            }
        } else if plan.ops.contains_key(&(depth(&to), to.clone())) || (kind.is_socket() && !talks.iter().any(|t| from.starts_with(t))) {
            // It has its own rule, or nobody inside may talk to it.
        } else if kind.is_symlink() {
            if let Ok(target) = std::fs::read_link(&from) {
                args.add(["--symlink".as_ref(), target.as_ref(), to.as_ref()]);
            }
        } else if f.is_writable(&name) {
            args.bind("--bind", &from, &to);
        } else {
            args.bind("--ro-bind-try", &from, &to);
        }
    }
}

/// The folder itself, writable, with all its entries but [`Folder::write`] covered.
fn whole(args: &mut Args, f: &Folder, read_only: &mut Vec<PathBuf>) {
    args.bind("--bind", &f.from, &f.at);
    for e in std::fs::read_dir(&f.from).into_iter().flatten().flatten() {
        let name = e.file_name();
        if f.is_writable(&name) || f.write.iter().any(|w| w.strip_suffix('*').is_some_and(|p| name.to_string_lossy().starts_with(p))) {
            continue;
        }
        let to = f.at.join(&name);
        // A link has nothing to mount over, and its target is not in here.
        match e.file_type() {
            Ok(t) if t.is_dir() => {
                args.empty_dir(&to, "0000");
                read_only.push(to);
            }
            Ok(t) if !t.is_symlink() => args.bind("--ro-bind", Path::new("/dev/null"), &to),
            _ => {}
        }
    }
}

/// `.git` and `.git/hooks` of a working copy, which git runs later outside the sandbox. They are made when they are
/// missing, because only what exists can be mounted, and an agent could otherwise make them itself. A `.git` that is a
/// file (a worktree of git) is frozen as it is.
fn hooks_of(work: &Path) -> Result<(Option<PathBuf>, PathBuf), Refused> {
    let git = host::real(work).join(".git");
    let hooks = git.join("hooks");
    let kind = |p: &Path| std::fs::symlink_metadata(p).ok().map(|m| m.file_type());
    let link = |p: &Path| Err(Refused(format!("{} is a link, so its hooks cannot be protected from agents: put the folder itself there.", p.display())));
    match kind(&git) {
        Some(t) if t.is_symlink() => return link(&git),
        Some(t) if !t.is_dir() => return Ok((None, git)),
        _ => {}
    }
    if kind(&hooks).is_some_and(|t| t.is_symlink()) {
        return link(&hooks);
    }
    std::fs::create_dir_all(&hooks).map_err(|e| Refused(format!("{} cannot be made: {e}.", hooks.display())))?;
    Ok((Some(git), hooks))
}
