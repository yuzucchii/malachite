//! The builds of agents on the disk (docs/specs/build-store.md): packed when nobody uses them, there again before the
//! next command that needs them, deleted only when the owner chose that (`storage.builds.*`).
//!
//! * A build belongs to one agent: its cargo target dir, or a folder in its working copy that a language preset names
//!   (`crate::languages`) and the version history does not have ([`builds_of`]). Folders no preset knows are looked at too
//!   while their agent rests: what commands build is learned (`mlc_buildstore::learn`).
//! * Whatever may use a build enters first ([`enter`]): a shell command, a workflow's check, a file tool that reaches into
//!   a packed folder, a tool of Claude Code before it is allowed. Entering stops a pack at work on this agent's build and
//!   unpacks what is packed. Commands that only look at files need no builds, or only those they would show ([`needs`]).
//! * Other agents that name a path in a build, or have a link to it, are served in the same way (`shared`).
//! * A packed folder that cannot be restored now (no room, an error of the disk) stays packed, and the command that needs it
//!   does not run: it would make another folder in its place. Only a damaged one is gone, and its agent's room is told.
//! * Everything else happens in [`pass`], once a minute and when an agent comes to rest, one build at a time, and never to an
//!   agent [`at_work`] or to a folder a program uses (`mlc_buildstore::in_use`).

use crate::agents::text_message;
use crate::core::{Core, RpcResult, blocking};
use mlc_agent::AgentCtx;
use mlc_agent::fs::real_path;
use mlc_buildstore::kinds::{self, Is, Kind};
use mlc_buildstore::learn::{By, Look, Run};
use mlc_buildstore::{Error, Job, Learner, Presets, Step, Store};
use mlc_protocol::buildstore::*;
use mlc_protocol::*;
use parking_lot::Mutex;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

mod shared;

/// How often builds are looked at.
const TICK: Duration = Duration::from_secs(60);
/// Below this much free disk, builds at rest are packed without waiting (nothing is lost by it).
const TIGHT: u64 = 20 << 30;
/// Packing a folder that frees less than this is not worth the wait of the next command …
const WORTH: u64 = 8 << 20;
/// … nor one that shares most of its files with others (clones and hard links of a package manager's store): one in this
/// many bytes has to be its own.
const OWN_SHARE: u64 = 4;
/// A folder smaller than this is not worth a line: a project can have hundreds (`__pycache__`).
const SMALL: u64 = 1 << 20;
/// What somebody asked to have restored is not packed by itself for this long, whatever the level.
const RESTORED: Millis = 3_600_000;
/// How many commands of an agent are remembered, to learn from ([`Mine::runs`]).
const RUNS: usize = 500;
/// What an estimate reads.
const SAMPLE: u64 = 128 << 20;

/// What the daemon knows about builds.
#[derive(Default)]
pub(crate) struct State {
    store: OnceLock<Option<Arc<Store>>>,
    agents: Mutex<HashMap<AgentId, Arc<Mine>>>,
    estimate: Mutex<Option<BuildEstimate>>,
    doing: Mutex<Option<String>>,
    wake: tokio::sync::Notify,
    /// One [`pass`] at a time, also when somebody asks for one.
    passing: tokio::sync::Mutex<()>,
    /// What is known about languages, as the files were read last (`Core::presets`).
    pub(crate) presets: Mutex<Option<Arc<Presets>>>,
    learner: OnceLock<Learner>,
}

impl State {
    /// Something changed that may make a build due (a setting), or mlcd stops.
    pub(crate) fn look_again(&self) { self.wake.notify_one(); }
}

/// The builds of one agent.
#[derive(Default)]
struct Mine {
    /// Shared by commands that may use them, alone while they are packed, unpacked or deleted.
    gate: Arc<tokio::sync::RwLock<()>>,
    /// How many wait to use them: a pack at work stops.
    wanted: AtomicUsize,
    /// The folders the store has.
    packed: Mutex<HashSet<PathBuf>>,
    /// The folders that are there, as they were found after the last use (when that was).
    found: Mutex<Option<(Millis, Vec<Found>)>>,
    /// The last use by a command; also one that belongs to no turn of the agent (a workflow's check).
    used: Mutex<Millis>,
    /// Its task is over, and nothing used a build since.
    ended: AtomicBool,
    /// "Smallest" deleted what there was, when it was last used and as the settings were: there is nothing new to look for.
    emptied: Mutex<Option<(Millis, BuildStoreSettings)>>,
    /// The commands since the daemon started, each with its number, and whatever else wrote files: what a file's time is
    /// compared with.
    runs: Mutex<(u64, VecDeque<(u64, Run)>)>,
    /// The files it wrote with its own tools.
    edits: Mutex<HashSet<PathBuf>>,
    /// Builds that cannot be packed, and when they were last used then: they are not read again and again for nothing.
    refused: Mutex<HashMap<PathBuf, Millis>>,
    /// Other agents that came for something in its working copy, and how many of their commands run ([`shared::Guest`]).
    guests: Mutex<HashMap<AgentId, usize>>,
    /// Where links in its working copy lead in those of others, and when it was last used then.
    links: Mutex<Option<(Millis, Arc<BTreeSet<PathBuf>>)>>,
    /// When somebody asked for its builds to be restored.
    restored: Mutex<Millis>,
}

impl Mine {
    fn just_restored(&self) -> bool { now_ms().saturating_sub(*self.restored.lock()) < RESTORED }

    /// Files are written from now until the answer is dropped.
    fn writes(self: &Arc<Self>, by: By) -> Writes {
        let mut r = self.runs.lock();
        r.0 += 1;
        let n = r.0;
        r.1.push_back((n, Run { by, from_ms: mlc_buildstore::learn::file_now_ms(), to_ms: None }));
        if r.1.len() > RUNS {
            r.1.pop_front();
        }
        Writes { mine: self.clone(), n }
    }
}

struct Writes {
    mine: Arc<Mine>,
    n: u64,
}

impl Drop for Writes {
    fn drop(&mut self) {
        if let Some((_, r)) = self.mine.runs.lock().1.iter_mut().find(|(n, _)| *n == self.n) {
            r.to_ms = Some(now_ms());
        }
    }
}

#[derive(Clone)]
struct Found {
    path: PathBuf,
    kind: Kind,
    /// Its bytes on the disk that nobody shares, and all of them.
    own: u64,
    all: u64,
}

impl Core {
    fn mine(&self, agent: AgentId) -> Arc<Mine> { self.builds.agents.lock().entry(agent).or_default().clone() }

    fn build_store(&self) -> Option<Arc<Store>> { self.builds.store.get().cloned().flatten() }

    pub(crate) fn learner(&self) -> &Learner { self.builds.learner.get_or_init(|| Learner::open(&self.cfg.languages_dir())) }

    fn build_settings(&self) -> BuildStoreSettings { BuildStoreSettings::read(|k| self.store.get_setting(k).ok().flatten()) }
}

/// Open the store and start looking after builds. Without a store (its folder cannot be made) builds stay as they are.
pub(crate) async fn start(core: &Arc<Core>) {
    let dir = core.cfg.builds_dir();
    let store = tokio::task::spawn_blocking(move || Store::open(&dir)).await;
    let store = match store {
        Ok(Ok(s)) => Some(Arc::new(s)),
        Ok(Err(e)) => {
            tracing::warn!("builds are not packed: {e}");
            None
        }
        Err(e) => {
            tracing::error!("builds are not packed: {e}");
            None
        }
    };
    for p in store.iter().filter_map(|s| s.packs().ok()).flatten() {
        if let Ok(agent) = p.owner.parse() {
            core.mine(agent).packed.lock().insert(p.folder);
        }
    }
    for l in store.iter().flat_map(|s| s.lost()) {
        tracing::warn!("the compressed build {} is lost: the index was damaged", l.folder.display());
        if let Some(info) = l.owner.parse().ok().and_then(|a| core.agent_info(a).ok()) {
            say_gone(core, &AgentCtx::from_info(&info), &l.folder, l.again);
        }
    }
    let there = store.is_some();
    let _ = core.builds.store.set(store);
    if !there {
        return;
    }
    let weak = Arc::downgrade(core);
    tokio::spawn(async move {
        loop {
            {
                let Some(core) = weak.upgrade() else { return };
                let woken = core.builds.wake.notified();
                tokio::select! {
                    () = woken => {}
                    () = tokio::time::sleep(TICK) => {}
                }
                if core.is_shutting_down() {
                    return;
                }
                if let Err(e) = pass(&core, None).await {
                    tracing::warn!("builds: {}", e.message);
                }
            }
        }
    });
}

// ───────────────────────────────── use ─────────────────────────────────

/// While this lives, the agent's builds are there and stay.
pub(crate) struct Use {
    run: Running,
    _gate: tokio::sync::OwnedRwLockReadGuard<()>,
}

impl Use {
    /// Only that the command runs. Its builds stay because its agent is [`at_work`].
    pub(crate) fn running(self) -> Running { self.run }
}

/// A command runs until this is dropped.
pub(crate) struct Running {
    mine: Arc<Mine>,
    writes: Option<Writes>,
    /// What it uses of other agents.
    _guests: Vec<shared::Guest>,
}

impl Drop for Running {
    fn drop(&mut self) {
        // Before anybody looks at what it left.
        self.writes = None;
        // Whatever ran may have made or removed one: what was found before is out of date.
        *self.mine.used.lock() = now_ms();
        self.mine.ended.store(false, Ordering::SeqCst);
    }
}

/// Somebody wants to use the builds: a pack at work on them stops.
struct Wanted(Arc<Mine>);

impl Wanted {
    fn new(mine: &Arc<Mine>) -> Self {
        mine.wanted.fetch_add(1, Ordering::SeqCst);
        Self(mine.clone())
    }
}

impl Drop for Wanted {
    fn drop(&mut self) { self.0.wanted.fetch_sub(1, Ordering::SeqCst); }
}

/// `ctx.agent` is about to run `command` in `cwd` (`None`: nobody knows where): its builds, and those of other agents that
/// the command names or its working copy links to, are there when this returns. The error is for the agent.
pub(crate) async fn enter(core: &Arc<Core>, ctx: &AgentCtx, command: &str, cwd: Option<&Path>) -> anyhow::Result<Option<Use>> {
    if core.build_store().is_none() {
        return Ok(None);
    }
    let (text, at) = (command.to_string(), cwd.unwrap_or(&ctx.workdir).to_path_buf());
    let named = tokio::task::spawn_blocking(move || shared::named(&text, &at)).await?;
    let guests = shared::enter(core, ctx, command, cwd, &named).await?;
    let mine = core.mine(ctx.agent);
    let _wanted = Wanted::new(&mine);
    // What is packed changes only behind the gate: it is asked while this holds it.
    let mut gate = mine.gate.clone().read_owned().await;
    let needs = {
        let packed = mine.packed.lock().clone();
        if packed.is_empty() { Vec::new() } else { needs(command, cwd, &ctx.workdir, &packed, &named.paths) }
    };
    if !needs.is_empty() {
        drop(gate);
        gate = unpack(core, ctx.agent, &mine, Some(&needs)).await?;
    }
    let writes = made_by(command).map(|by| mine.writes(by));
    Ok(Some(Use { run: Running { mine, writes, _guests: guests }, _gate: gate }))
}

/// `agent` writes `path` with a tool of its own: no command makes that again.
pub(crate) fn edited(core: &Core, agent: AgentId, path: &Path) { core.mine(agent).edits.lock().insert(path.to_path_buf()); }

/// A file tool of `ctx.agent` is about to look at `path`: a packed folder it lies in, whose ever it is, by its name or
/// through a link, is there when this returns.
pub(crate) async fn reach(core: &Arc<Core>, ctx: &AgentCtx, path: &Path) -> anyhow::Result<()> {
    let real = real_path(path);
    fetch(core, ctx, path, |folder, at| path.starts_with(folder) || real.starts_with(at)).await
}

/// The same for whoever takes everything at `path`: also the packed folders in it.
pub(crate) async fn reach_all(core: &Arc<Core>, ctx: &AgentCtx, path: &Path) -> anyhow::Result<()> {
    let real = real_path(path);
    fetch(core, ctx, path, |folder, at| path.starts_with(folder) || folder.starts_with(path) || real.starts_with(at) || at.starts_with(&real)).await
}

/// The same for files that match `pattern` in `base`.
pub(crate) async fn reach_glob(core: &Arc<Core>, ctx: &AgentCtx, base: &Path, pattern: &str) -> anyhow::Result<()> {
    let (all, real) = (base.join(pattern), shared::below(base, pattern));
    fetch(core, ctx, &real, |folder, at| leads_into(&all, folder) || leads_into(&real, at) || real.starts_with(at)).await
}

/// `wanted` is asked with the name of a packed folder, and with its place without links.
async fn fetch(core: &Arc<Core>, ctx: &AgentCtx, path: &Path, wanted: impl Fn(&Path, &Path) -> bool) -> anyhow::Result<()> {
    if core.build_store().is_none() {
        return Ok(());
    }
    let _guest = shared::visit(core, ctx.agent, path);
    let mut folders: HashMap<AgentId, Vec<PathBuf>> = HashMap::new();
    for (owner, folder, real) in shared::all_packed(core) {
        if wanted(&folder, &real) {
            folders.entry(owner).or_default().push(folder);
        }
    }
    for (owner, folders) in folders {
        shared::fetch(core, owner, &folders).await?;
    }
    Ok(())
}

/// The names of the packed folders in `dir`: who lists it is told that they are there.
pub(crate) fn packed_in(core: &Core, dir: &Path) -> Vec<String> {
    let real = real_path(dir);
    let inside = |(_, folder, at): (AgentId, PathBuf, PathBuf)| (at.parent() == Some(&real)).then(|| folder.file_name()?.to_str().map(str::to_string)).flatten();
    shared::all_packed(core).into_iter().filter_map(inside).collect()
}

/// Can files in `folder` match `pattern`, which names the folder itself or stands for its name? A `**` that would only run
/// through it does not count: who looks for every `*.js` does not mean the packages.
fn leads_into(pattern: &Path, folder: &Path) -> bool {
    fn all(want: &[&str], names: &[&str]) -> bool {
        match (want.split_first(), names.split_first()) {
            // Something has to be left for the files in it.
            (_, None) => !want.is_empty(),
            (None, _) => false,
            (Some((&"**", rest)), Some((_, below))) => all(rest, names) || (!below.is_empty() && all(want, below)),
            // What these mean is not worked out here: they may mean it.
            (Some((w, rest)), Some((n, below))) => (w.contains(['{', '}', '[', '?']) || mlc_buildstore::presets::name_is(w, n)) && all(rest, below),
        }
    }
    let (Some(want), Some(names)) = (pattern.to_str(), folder.to_str()) else { return true };
    let mut want: Vec<&str> = want.split('/').collect();
    // Two of them say no more than one.
    want.dedup_by(|a, b| *a == "**" && *b == "**");
    all(&want, &names.split('/').collect::<Vec<_>>())
}

/// `again`: all of it can be made again.
fn say_gone(core: &Core, ctx: &AgentCtx, folder: &Path, again: bool) {
    let name = folder.file_name().unwrap_or_default().to_string_lossy();
    say(
        core,
        ctx,
        if again {
            format!("The compressed build in {name} was damaged and could not be restored, so it is built again; packages in it are installed again. No work is lost.")
        } else {
            format!("The compressed folder {} was damaged on the disk and could not be restored. A build is made again; finished files that were in it are lost.", folder.display())
        },
    );
}

/// Of a folder that came back, these files did not.
fn say_missing(core: &Core, ctx: &AgentCtx, folder: &Path, missing: &[PathBuf]) {
    const NAMED: usize = 10;
    let names: Vec<_> = missing.iter().take(NAMED).map(|m| m.strip_prefix(folder).unwrap_or(m).display().to_string()).collect();
    let more = if missing.len() > NAMED { format!(" and {} more", missing.len() - NAMED) } else { String::new() };
    let files = if missing.len() == 1 { "1 file" } else { &format!("{} files", missing.len()) };
    say(core, ctx, format!("The compressed folder {} was damaged on the disk: {files} in it could not be restored ({}{more}). Everything else in it is there.", folder.display(), names.join(", ")));
}

fn say(core: &Core, ctx: &AgentCtx, line: String) {
    core.publish(Event::MessageCreated(text_message(ctx.category, ctx.room, Author::System, &line)));
}

/// Unpack `only` these folders of `owner`, or all it has. They stay while the answer lives.
async fn unpack(core: &Arc<Core>, owner: AgentId, mine: &Arc<Mine>, only: Option<&[PathBuf]>) -> anyhow::Result<tokio::sync::OwnedRwLockReadGuard<()>> {
    let alone = mine.gate.clone().write_owned().await;
    let Some(store) = core.build_store() else { return Ok(alone.downgrade()) };
    let mut folders: Vec<PathBuf> = mine.packed.lock().iter().filter(|f| only.is_none_or(|o| o.contains(f))).cloned().collect();
    folders.sort();
    let some = !folders.is_empty();
    // Of an agent that is gone there may be packs, and no room to tell.
    let ctx = core.agent_info(owner).ok().map(|i| AgentCtx::from_info(&i));
    *mine.found.lock() = None;
    // The files are written now, and were made by whatever made them before.
    let _writes = some.then(|| mine.writes(By::Nobody));
    for folder in folders {
        let (s, f, cores) = (store.clone(), folder.clone(), core.cfg.mac.cores());
        let started = std::time::Instant::now();
        match tokio::task::spawn_blocking(move || {
            let again = s.again(&f).unwrap_or(false);
            (s.unpack(&f, cores), s.has(&f).unwrap_or(false), again)
        })
        .await {
            // It stays packed: the part of the project it belongs to is not laid out, or a file or a link has its name.
            Ok((Ok(None), true, _)) => {}
            Ok((Ok(back), ..)) => {
                if let Some(b) = back {
                    tracing::info!("unpacked {} of {owner}: {} files, {} MB in {} ms", folder.display(), b.files, b.len / 1_000_000, started.elapsed().as_millis());
                    if !b.missing.is_empty() {
                        tracing::warn!("{} files of {} are lost: their pack was damaged", b.missing.len(), folder.display());
                        if let Some(ctx) = &ctx {
                            say_missing(core, ctx, &folder, &b.missing);
                        }
                    }
                }
                mine.packed.lock().remove(&folder);
            }
            Ok((Err(Error::NoSpace { needs, free }), ..)) => anyhow::bail!(
                "the build in {} is compressed to save space, and restoring it needs {:.1} GB while {:.1} GB are free on this disk. Nothing was run. Tell the owner: they make room, or delete this build with `mlc storage builds delete {}`, and it is built again",
                folder.display(),
                gb(needs),
                gb(free),
                owner
            ),
            // The store has let it go.
            Ok((Err(e @ Error::Damaged { .. }), _, again)) => {
                tracing::warn!("unpack {}: {e}", folder.display());
                mine.packed.lock().remove(&folder);
                if let Some(ctx) = &ctx {
                    say_gone(core, ctx, &folder, again);
                }
            }
            // That says nothing about the pack, which may be the only copy.
            Ok((Err(e), ..)) => anyhow::bail!(
                "the build in {} is compressed and could not be restored just now: {e}. Nothing was run, and the build is not lost. Try again; if this stays, tell the owner: they correct the cause, or restart Malachite",
                folder.display()
            ),
            Err(e) => anyhow::bail!("restoring {} failed: {e}", folder.display()),
        }
    }
    if some {
        // Nobody waits for the rest: the files reach the disk, and the pieces go.
        tokio::task::spawn_blocking(move || store.settle().unwrap_or_else(|e| tracing::warn!("build store: {e}")));
    }
    Ok(alone.downgrade())
}

fn gb(bytes: u64) -> f64 { bytes as f64 / 1e9 }

/// Programs that look at files or print something.
const LOOKS: &[&str] = &[
    "ls", "cat", "head", "tail", "wc", "nl", "file", "stat", "echo", "printf", "pwd", "date", "true", "false", "test", "[", "cd", "sort", "uniq", "cut", "tr", "sleep", "basename", "dirname", "realpath", "which", "type",
    "whoami", "uname", "jq", "diff", "cmp", "rg", "grep", "egrep", "fgrep", "sed", "column",
];

/// Does every part of the command only look at files that it names, or print something?
fn only_looks(parsed: &mlc_policy::parse::Parsed) -> bool {
    !parsed.syntax_error
        && parsed.commands.iter().all(|c| {
            let recursive = || c.args().iter().any(|a| a == "--recursive" || (a.starts_with('-') && !a.starts_with("--") && a.contains(['r', 'R'])));
            // `rg` leaves out what the project ignores, unless told otherwise.
            let everything = || c.args().iter().any(|a| a.starts_with("--no-ignore") || a.starts_with("-u"));
            c.opaque.is_none() && c.redirects.iter().all(|r| !r.dynamic) && LOOKS.contains(&c.name()) && !(recursive() && c.name() != "sort") && !(c.name() == "rg" && everything())
        })
}

/// Which of the `packed` builds in `workdir` does `command` need? One that only looks at files or prints something needs those
/// it would show, or show to be missing; any other may need all. `named`: the paths in it, without links.
fn needs(command: &str, cwd: Option<&Path>, workdir: &Path, packed: &HashSet<PathBuf>, named: &[PathBuf]) -> Vec<PathBuf> {
    let all = || packed.iter().cloned().collect();
    // By name, or through the variable that says where cargo builds.
    let by_name = |f: &PathBuf| f.file_name().and_then(|n| n.to_str()).is_none_or(|n| command.contains(n));
    if ["CARGO_TARGET_DIR", "*", "env"].iter().any(|w| command.contains(w)) || packed.iter().any(by_name) {
        return all();
    }
    let parsed = mlc_policy::parse::parse_full(command);
    if !only_looks(&parsed) {
        return all();
    }
    let mut out = shown(&parsed, cwd, workdir, packed);
    // Through a link that has another name.
    out.extend(packed.iter().filter(|f| named.iter().any(|n| n.starts_with(real_path(f)))).cloned());
    out.sort();
    out.dedup();
    out
}

/// The packed folders that would be missing in what `ls` prints.
fn shown(parsed: &mlc_policy::parse::Parsed, cwd: Option<&Path>, workdir: &Path, packed: &HashSet<PathBuf>) -> Vec<PathBuf> {
    let lists: Vec<_> = parsed.commands.iter().filter(|c| c.name() == "ls").collect();
    if lists.is_empty() {
        return Vec::new();
    }
    let unsure = |a: &String| a.contains(['?', '[', '{', '$', '~']);
    let known = cwd.filter(|_| !parsed.commands.iter().any(|c| c.name() == "cd") && !lists.iter().any(|c| c.dynamic.contains(&true) || c.args().iter().any(unsure)));
    let Some(cwd) = known else { return packed.iter().filter(|f| f.starts_with(workdir)).cloned().collect() };
    let shown: HashSet<PathBuf> = lists
        .iter()
        .flat_map(|c| {
            let of: Vec<PathBuf> = c.args().iter().filter(|a| !a.starts_with('-')).map(|a| real_path(&cwd.join(a))).collect();
            if of.is_empty() { vec![real_path(cwd)] } else { of }
        })
        .collect();
    packed.iter().filter(|f| f.parent().is_some_and(|p| shown.contains(&real_path(p)))).cloned().collect()
}

/// What the files say that `command` writes: `None` when it writes none. The program and the first thing it is told
/// (`kc build`) are what makes a build again; whatever copies, fetches or writes files for the agent makes none.
fn made_by(command: &str) -> Option<By> {
    const HANDS: &[&str] = &[
        "cp", "mv", "rsync", "ditto", "install", "ln", "touch", "tee", "dd", "tar", "unzip", "gunzip", "git", "hg", "svn", "curl", "wget", "scp", "sftp", "patch", "ed", "ex", "vi", "vim", "truncate", "split", "osascript", "open", "xargs",
    ];
    let parsed = mlc_policy::parse::parse_full(command);
    if parsed.syntax_error {
        return Some(By::Unsure);
    }
    let mut told: Vec<String> = Vec::new();
    let mut folders = false;
    for c in &parsed.commands {
        let (name, args) = (c.name(), c.args());
        let writes = c.redirects.iter().any(|r| r.kind.writes() && !r.target.starts_with("/dev/"));
        let in_place = match name {
            "sed" => args.iter().any(|a| a.starts_with("-i") || a.starts_with("--in-place")),
            "sort" => args.iter().any(|a| a.starts_with("-o") || a.starts_with("--output")),
            _ => false,
        };
        // A program that comes with the command itself, not from a file of the project.
        let typed = c.stdin_piped || c.redirects.iter().any(|r| matches!(r.kind, mlc_policy::parse::RedirectKind::Heredoc | mlc_policy::parse::RedirectKind::Herestring));
        let inline = typed && args.is_empty() || args.iter().any(|a| matches!(a.as_str(), "-c" | "-e" | "-" | "--eval" | "-p" | "-E"));
        if c.opaque.is_some() || writes || in_place || HANDS.contains(&name) || args.iter().any(|a| a.contains(mlc_buildstore::presets::SCRATCH)) {
            return Some(By::Unsure);
        }
        match name {
            "mkdir" => folders = true,
            n if LOOKS.contains(&n) => {}
            n if inline && mlc_buildstore::learn::is_interpreter(n) => return Some(By::Unsure),
            n => {
                let words = args.iter().zip(c.dynamic.iter().skip(1)).filter(|(a, _)| !a.starts_with('-'));
                let mut key = n.to_string();
                for (word, dynamic) in words {
                    if *dynamic {
                        return Some(By::Unsure);
                    }
                    key = format!("{key} {word}");
                    if !matches!(word.as_str(), "run" | "exec" | "x") {
                        break;
                    }
                }
                if !told.contains(&key) {
                    told.push(key);
                }
            }
        }
    }
    match (told.is_empty(), folders) {
        (false, _) => Some(By::Command(told.join(" && "))),
        (true, true) => Some(By::Nobody),
        (true, false) => None,
    }
}

// ───────────────────────────────── rest ─────────────────────────────────

/// Does the agent work, or may it go on any moment?
pub(crate) fn at_work(core: &Core, agent: AgentId) -> bool {
    core.agent_rt(agent).is_some_and(|rt| rt.handle.is_alive() && (rt.handle.has_pending_input() || rt.handle.info().state.lifecycle() == Lifecycle::Busy))
        || crate::workflow::keeps_build(core, agent)
        || crate::build_slots::waits(core, agent)
}

/// The agent's task is over, or it went offline: the next [`pass`] does what the owner's settings say about its builds.
pub(crate) async fn rest(core: &Arc<Core>, ctx: &AgentCtx) {
    let worker = core.agent_info(ctx.agent).is_ok_and(|i| i.meta.workflow.is_some());
    // A worker of a workflow never builds again: its work is merged, and built where it went. And builds nobody packs
    // would fill the disk.
    if worker || core.build_store().is_none() {
        delete_cargo(core, ctx).await;
        return;
    }
    core.mine(ctx.agent).ended.store(true, Ordering::SeqCst);
    core.builds.look_again();
}

/// The agent goes for good: its builds, packed or not, and their results. (Its working copy is the caller's.) `kept`: its
/// working copy stays, so what of it is packed is unpacked first. The answer: what could not be, and stays in the store for
/// this place.
pub(crate) async fn forget(core: &Arc<Core>, ctx: &AgentCtx, kept: bool) -> Vec<PathBuf> {
    if kept && let Err(e) = reach_all(core, ctx, &ctx.workdir).await {
        tracing::warn!("the builds of {} in its kept working copy: {e:#}", ctx.name);
    }
    delete_cargo(core, ctx).await;
    let mine = core.mine(ctx.agent);
    let _alone = mine.gate.clone().write_owned().await;
    let (still, folders): (HashSet<PathBuf>, HashSet<PathBuf>) = mine.packed.lock().drain().partition(|f| kept && f.starts_with(&ctx.workdir));
    if let Some(store) = core.build_store() {
        let _ = blocking(move || {
            for f in folders {
                store.drop_pack(&f).unwrap_or_else(|e| {
                    tracing::warn!("build store: {e}");
                    false
                });
            }
            Ok(())
        })
        .await;
    }
    if still.is_empty() {
        core.builds.agents.lock().remove(&ctx.agent);
    } else {
        *mine.packed.lock() = still.clone();
    }
    core.learner().forget_owner(&ctx.agent.to_string()).unwrap_or_else(|e| tracing::warn!("what was learned about builds: {e}"));
    core.builds.look_again();
    still.into_iter().collect()
}

/// A project was deleted with everything in its folder: nobody unpacks its builds any more.
pub(crate) fn forget_project(core: &Core, project: CategoryId) {
    core.learner().forget(&project.to_string()).unwrap_or_else(|e| tracing::warn!("what was learned about builds: {e}"));
    let Some(store) = core.build_store() else { return };
    let gone: Vec<_> = store.packs().unwrap_or_default().into_iter().filter(|p| p.project == project.to_string()).collect();
    for p in gone {
        if let Err(e) = store.drop_pack(&p.folder) {
            tracing::warn!("build store: {e}");
        }
        if let Ok(agent) = p.owner.parse() {
            core.builds.agents.lock().remove(&agent);
        }
    }
    core.builds.look_again();
}

/// The cargo target dir of the agent goes with all that is in it.
async fn delete_cargo(core: &Arc<Core>, ctx: &AgentCtx) {
    let mine = core.mine(ctx.agent);
    let _alone = mine.gate.clone().write_owned().await;
    let target = core.cfg.target_dir(ctx.category, ctx.agent);
    mine.packed.lock().remove(&target);
    *mine.found.lock() = None;
    let store = core.build_store();
    let _ = blocking(move || {
        if let Some(Err(e)) = store.map(|s| s.drop_pack(&target)) {
            tracing::warn!("build store: {e}");
        }
        match std::fs::remove_dir_all(&target) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => tracing::warn!("release {}: {e}", target.display()),
            _ => {}
        }
        Ok(())
    })
    .await;
}

/// The build folders of an agent that are there (not the packed ones, and no finished results).
async fn builds_of(core: &Arc<Core>, info: &AgentInfo) -> RpcResult<Vec<Found>> {
    let (mine, used) = (core.mine(info.id), last_used(core, info));
    if let Some((at, f)) = mine.found.lock().clone()
        && at == used
    {
        return Ok(f);
    }
    let rests = !at_work(core, info.id);
    let (c, m, i) = (core.clone(), mine.clone(), info.clone());
    let found = blocking(move || {
        let mut found = scan(&c, &i);
        // What is only half done says nothing.
        if rests && learn(&c, &m, &i, &found) {
            found = scan(&c, &i);
        }
        Ok(found.0)
    })
    .await?;
    if rests && !at_work(core, info.id) {
        *mine.found.lock() = Some((used, found.clone()));
    }
    Ok(found)
}

/// The builds of an agent, and the folders in its working copy that may be some no preset knows.
fn scan(core: &Core, info: &AgentInfo) -> (Vec<Found>, Vec<String>) {
    let (presets, workdir) = (core.presets(), &info.workdir);
    let mut out: Vec<(PathBuf, Kind)> = Vec::new();
    let target = core.cfg.target_dir(info.category, info.id);
    if let Some(rust) = presets.cargo()
        && std::fs::read_dir(&target).is_ok_and(|d| d.flatten().next().is_some())
    {
        out.push((target, rust.clone()));
    }
    let mut unknown = Vec::new();
    if let Some(tracked) = tracked(core, info).filter(|_| workdir.is_dir()) {
        let folders = folders_of(&tracked);
        let (known, rest) = kinds::look(workdir, &presets, &info.category.to_string(), &|rel| kept(info, &folders, rel));
        out.extend(known.into_iter().filter(|(_, k)| k.is != Is::Result));
        unknown = rest;
    }
    let sized = out.into_iter().map(|(path, kind)| {
        let (own, all) = mlc_buildstore::sizes(&path);
        Found { path, kind, own, all }
    });
    (sized.filter(|f| f.all >= SMALL).collect(), unknown)
}

/// The files the agent's branch has. Without an answer nothing is a build.
fn tracked(core: &Core, info: &AgentInfo) -> Option<Vec<String>> { core.cat_rt(info.category).ok().and_then(|c| c.repo.head(&info.branch).and_then(|h| c.repo.list_files(&h)).ok()) }

fn folders_of(files: &[String]) -> HashSet<&str> { files.iter().flat_map(|t| t.match_indices('/').map(|(i, _)| &t[..i])).collect() }

/// Has the version history something of the folder `rel`, whatever the ignore files say, or would it take something? What
/// cannot be read counts as if it would.
fn kept(info: &AgentInfo, folders: &HashSet<&str>, rel: &str) -> bool { folders.contains(rel) || mlc_vcs::recorded_in(&info.workdir, &[rel]) != [None] }

/// Look at what no preset knows, and again at what was learned: is it (still) what commands make? `true`: the presets
/// changed.
fn learn(core: &Core, mine: &Mine, info: &AgentInfo, (found, unknown): &(Vec<Found>, Vec<String>)) -> bool {
    let presets = core.presets();
    let learned = found.iter().filter(|f| is_learned(&presets, &f.kind)).filter_map(|f| below(info, &f.path));
    let large = unknown.iter().filter(|u| mlc_buildstore::sizes(&info.workdir.join(u)).0 >= WORTH).cloned();
    let folders: Vec<String> = learned.chain(large).collect();
    if folders.is_empty() {
        return false;
    }
    let runs: Vec<Run> = mine.runs.lock().1.iter().map(|(_, r)| r.clone()).collect();
    let edits = mine.edits.lock().clone();
    let (project, owner) = (info.category.to_string(), info.id.to_string());
    let project_name = core.category(info.category).map(|c| c.name).unwrap_or_default();
    let mut changed = false;
    for folder in &folders {
        let look = Look { project: &project, project_name: &project_name, owner: &owner, root: &info.workdir, folder, runs: &runs, edits: &edits };
        match core.learner().look(&look) {
            Ok(c) => {
                if c {
                    tracing::info!("learned about the builds of {project_name}: {folder}");
                }
                changed |= c;
            }
            Err(e) => tracing::debug!("learn about {folder}: {e}"),
        }
    }
    changed
}

fn is_learned(presets: &Presets, kind: &Kind) -> bool { kind.only_in.is_some() && presets.get(&kind.language).is_some_and(|l| l.origin == mlc_buildstore::presets::Origin::Learned) }

/// The path of a folder below the working copy.
fn below(info: &AgentInfo, folder: &Path) -> Option<String> { folder.strip_prefix(&info.workdir).ok()?.to_str().map(str::to_string) }

/// Can this build, there or packed, be made again? Without an answer it is not deleted.
fn deletable(core: &Core, store: &Store, info: &AgentInfo, folder: &Path, kind: &Kind) -> bool {
    let known = core.known_builds();
    let sure = || below(info, folder).is_none_or(|rel| known.sure(kind, &info.category.to_string(), &info.id.to_string(), &rel));
    store.deletable(folder, kind).unwrap_or(false) && sure()
}

/// What says which folders are builds, for whoever else asks (`crate::storage`): the same as here.
#[derive(Default)]
pub(crate) struct Known<'a> {
    pub presets: Arc<Presets>,
    pub learner: Option<&'a Learner>,
    /// Asked about one working copy: whose. Else its place says it.
    pub project: Option<String>,
}

impl Core {
    pub(crate) fn known_builds(&self) -> Known<'_> { Known { presets: self.presets(), learner: Some(self.learner()), project: None } }
}

impl Known<'_> {
    /// Only what comes with Malachite.
    #[cfg(test)]
    pub fn shipped() -> Known<'static> { Known { presets: Arc::new(Presets::load(Path::new("/nowhere"))), learner: None, project: None } }

    /// A folder that was learned goes only when nothing else came into this copy of it.
    fn sure(&self, kind: &Kind, project: &str, agent: &str, rel: &str) -> bool {
        !is_learned(&self.presets, kind) || self.learner.is_some_and(|l| l.sure_of(&kind.language, project, rel, agent))
    }

    /// The folder `rel` in the working copy of `agent`, when it is a build that can be made again.
    pub fn made_again(&self, copy: &Path, project: &str, agent: &str, rel: &str) -> Option<Kind> {
        kinds::one(copy, &self.presets, project, rel).filter(|k| k.deletable(&copy.join(rel)) && self.sure(k, project, agent, rel))
    }
}

/// Nobody uses, packs or restores the builds of this agent while the answer lives.
pub(crate) async fn alone(core: &Core, agent: AgentId) -> impl Drop + use<> {
    let mine = core.mine(agent);
    let _wanted = Wanted::new(&mine);
    let gate = mine.gate.clone().write_owned().await;
    *mine.found.lock() = None;
    gate
}

/// What stands against deleting a build that is there, whoever wants it gone; asked right before. `None`: it can go.
fn stays(core: &Core, info: &AgentInfo, folder: &Path) -> Option<String> {
    if folder != core.cfg.target_dir(info.category, info.id) {
        let Some(rel) = below(info, folder) else { return Some("It is not in the agent's folder.".into()) };
        let Some(tracked) = tracked(core, info) else { return Some("The version history cannot be read just now.".into()) };
        if folders_of(&tracked).contains(rel.as_str()) {
            return Some("Files in it are part of the project.".into());
        }
        if let Some(Some(file)) = mlc_vcs::recorded_in(&info.workdir, &[&rel]).pop() {
            return Some(crate::storage::not_ignored(&file));
        }
    }
    crate::storage::locked_in(folder).err()
}

/// Delete one build of an agent at rest because it was on a list that somebody agreed to (`crate::storage`). Everything is
/// asked again; its finished results stay. The error says why it is still there.
pub(crate) fn delete_one(core: &Core, info: &AgentInfo, folder: &Path) -> Result<(), String> {
    let store = core.build_store().ok_or("The build store could not be opened (see mlcd.log).")?;
    let mine = core.mine(info.id);
    let Ok(_alone) = mine.gate.clone().try_write_owned() else { return Err("The agent is using it.".into()) };
    if let Some(why) = core.at_work(info) {
        return Err(why.into());
    }
    let kind = if folder == core.cfg.target_dir(info.category, info.id) {
        core.presets().cargo().cloned()
    } else {
        below(info, folder).and_then(|rel| kinds::one(&info.workdir, &core.presets(), &info.category.to_string(), &rel))
    };
    let kind = kind.filter(|k| deletable(core, &store, info, folder, k)).ok_or("It is no longer a folder that can be made again.")?;
    shared::look_at_links(core, &core.list_agents(None).map_err(|e| e.message)?);
    if let Some(who) = shared::user_name(core, info.id, Some(folder)) {
        return Err(format!("{who} is at work and uses it."));
    }
    if mlc_buildstore::in_use(&[&info.workdir, folder]).is_some() {
        return Err("A program still runs there.".into());
    }
    if let Some(why) = stays(core, info, folder) {
        return Err(why);
    }
    // Its finished results move.
    let _writes = mine.writes(By::Nobody);
    let done = store.delete(folder, &kind, true).map(drop).map_err(|e| e.to_string());
    *mine.found.lock() = None;
    done
}

/// When the agent last used its builds, as far as anybody saw.
fn last_used(core: &Core, info: &AgentInfo) -> Millis { core.activity.last_active(info).max(*core.mine(info.id).used.lock()) }

// ───────────────────────────────── the pass ─────────────────────────────────

/// Do what is due. `now_for`: pack the builds of these agents without waiting for their time (`Some(None)`: of all). What
/// was asked for and stayed as it is, in a sentence each.
async fn pass(core: &Arc<Core>, now_for: Option<Option<AgentId>>) -> RpcResult<Vec<String>> {
    let mut kept = Vec::new();
    let Some(store) = core.build_store() else { return Ok(kept) };
    let _one = core.builds.passing.lock().await;
    let settings = core.build_settings();
    let agents = core.list_agents(None)?;
    look_at_links(core, &agents).await?;
    let tight = core.cfg.mac.disk_free(&core.cfg.data_dir).is_some_and(|f| f < TIGHT);
    let mut due: Vec<(Millis, AgentInfo, Found, BuildPolicy)> = Vec::new();
    for info in &agents {
        if core.is_shutting_down() {
            return Ok(kept);
        }
        let asked = now_for.is_some_and(|a| a.is_none_or(|a| a == info.id));
        if at_work(core, info.id) {
            if asked {
                kept.push(format!("{} is at work: its builds are compressed when it rests.", info.spec.name));
            }
            continue;
        }
        let used = last_used(core, info);
        // "When its agent stops": its task is over, or it is off.
        let over = || core.agent_rt(info.id).is_none() || core.mine(info.id).ended.load(Ordering::SeqCst);
        let smallest = |language: &str| core.build_settings().policy(info.category, language).level == BuildLevel::Smallest;
        let now = Some((used, settings.clone()));
        let mine = core.mine(info.id);
        let restored = now_for.is_none() && mine.just_restored();
        if over() && !restored && shared::user(core, info.id, None).is_none() && now_for.is_none() && settings.chooses(BuildLevel::Smallest) && *mine.emptied.lock() != now {
            // Asked again when its builds are known: it may have got a new task meanwhile.
            match delete_builds(core, info, &|_, l| smallest(l) && over()).await {
                Ok((n, _)) => {
                    *mine.emptied.lock() = now;
                    if n > 0 {
                        tracing::info!("deleted the builds of {}, whose task is over: {} MB", info.spec.name, n / 1_000_000);
                    }
                }
                Err(e) => tracing::debug!("builds of {}: {}", info.spec.name, e.message),
            }
        }
        for f in builds_of(core, info).await.unwrap_or_default() {
            let p = settings.policy(info.category, &f.kind.language);
            let after = p.compress_after_min.map(|m| if tight { 0 } else { u64::from(m) });
            if let Some(who) = shared::user_name(core, info.id, Some(&f.path)) {
                if asked {
                    kept.push(format!("The {} build of {} stays as it is: {who} is at work and uses it.", f.kind.language, info.spec.name));
                }
                continue;
            }
            let idle_min = now_ms().saturating_sub(used.max(shared::linked_use(core, info.id, &f.path))) / 60_000;
            if !asked && (restored || after.is_none_or(|m| idle_min < m) || mine.refused.lock().get(&f.path) == Some(&used)) {
                continue;
            }
            if f.own >= WORTH && f.own >= f.all / OWN_SHARE {
                due.push((used, info.clone(), f, p));
            } else if asked {
                let why = if f.all < WORTH { "it takes less than 8 MB" } else { "most of it is shared with other files, so little would be freed" };
                kept.push(format!("The {} build of {} stays as it is: {why}.", f.kind.language, info.spec.name));
            }
        }
    }
    due.sort_by(|a, b| (a.0, &a.2.path).cmp(&(b.0, &b.2.path)));
    for (used, info, f, p) in due {
        if core.is_shutting_down() {
            return Ok(kept);
        }
        // Meanwhile somebody asked for it, its agent worked again, or the settings that made it due changed (they wake the
        // next pass).
        if now_for.is_none() && (core.mine(info.id).just_restored() || last_used(core, &info) != used || core.build_settings() != settings) {
            continue;
        }
        *core.builds.doing.lock() = Some(format!("compresses the {} build of {}", f.kind.language, info.spec.name));
        if let Err(e) = pack(core, &store, &info, &f, &p, used).await {
            tracing::debug!("pack {}: {e}", f.path.display());
            // It is as it is until its agent does something with it.
            if matches!(e, Error::Refused(_) | Error::Io { .. }) {
                core.mine(info.id).refused.lock().insert(f.path.clone(), used);
            }
            if now_for.is_some() {
                let why = match e {
                    Error::Stopped => "its agent or a program is using it".to_string(),
                    e => e.to_string(),
                };
                kept.push(format!("The {} build of {} was not compressed: {why}.", f.kind.language, info.spec.name));
            }
        }
        *core.builds.doing.lock() = None;
    }
    delete_old(core, &store, &settings, &agents).await;
    let s = store.clone();
    let weak = Arc::downgrade(core);
    let tidied = tokio::task::spawn_blocking(move || s.tidy(&|_| weak.upgrade().is_some_and(|c| !c.is_shutting_down()))).await;
    match tidied {
        Ok(Ok(0)) | Ok(Err(Error::Stopped)) | Err(_) => {}
        Ok(Ok(won)) => tracing::info!("build store: {} MB won back", won / 1_000_000),
        Ok(Err(e)) => tracing::warn!("build store: {e}"),
    }
    Ok(kept)
}

async fn look_at_links(core: &Arc<Core>, agents: &[AgentInfo]) -> RpcResult<()> {
    let (c, agents) = (core.clone(), agents.to_vec());
    blocking(move || {
        shared::look_at_links(&c, &agents);
        Ok(())
    })
    .await
}

/// Pack one build, unless its agent wants it meanwhile.
async fn pack(core: &Arc<Core>, store: &Arc<Store>, info: &AgentInfo, f: &Found, p: &BuildPolicy, used: Millis) -> Result<(), Error> {
    let mine = core.mine(info.id);
    // Somebody put something in its place while it was packed: first it is one folder again.
    if mine.packed.lock().contains(&f.path) {
        let _wanted = Wanted::new(&mine);
        unpack(core, info.id, &mine, Some(std::slice::from_ref(&f.path))).await.map_err(|e| Error::Refused(format!("{e:#}")))?;
        return Err(Error::Changed(f.path.clone()));
    }
    let (s, m, c, path, kind) = (store.clone(), mine.clone(), core.clone(), f.path.clone(), f.kind.clone());
    let (owner, project, agent, workdir) = (info.id.to_string(), info.category.to_string(), info.id, info.workdir.clone());
    let compression = core.build_settings().compression(info.category, &kind.language, kind.compression);
    let (level, threads) = (i32::from(compression), (core.cfg.mac.cores() / 2).max(1));
    // What only speeds up goes, so it is asked for like whatever goes.
    let again = deletable(core, store, info, &f.path, &f.kind);
    let leave_out = if p.level >= BuildLevel::Small && again { kind.speed.clone() } else { Vec::new() };
    let work = move || {
        // Reading needs no gate: whoever wants the build stops this, and what changed meanwhile is not taken.
        let go = |_: Step| m.wanted.load(Ordering::SeqCst) == 0 && !c.is_shutting_down();
        let unused = || !at_work(&c, agent) && shared::user(&c, agent, Some(&path)).is_none();
        let quiet = || unused() && mlc_buildstore::in_use(&[&workdir, &path]).is_none();
        if !quiet() {
            return Err(Error::Stopped);
        }
        let job = Job {
            folder: &path,
            owner: &owner,
            project: &project,
            language: &kind.language,
            level,
            leave_out: &leave_out,
            // Its finished results stay whatever happens to the rest.
            again: again && kind.results_in(&path).0.is_empty(),
            threads,
            used_ms: used,
        };
        let packed = s.pack(&job, &go)?;
        let Ok(_alone) = m.gate.clone().try_write_owned() else {
            s.drop_pack(&path)?;
            return Err(Error::Stopped);
        };
        if !go(Step::Working) || !quiet() {
            s.drop_pack(&path)?;
            return Err(Error::Stopped);
        }
        // Known as packed before it is gone: a file tool that looks for it in between waits for the gate.
        m.packed.lock().insert(path.clone());
        let swapped = s.swap(&packed, &|step| step != Step::Aside || (go(step) && unused()));
        if swapped.is_err() {
            m.packed.lock().remove(&path);
        }
        swapped?;
        m.refused.lock().remove(&path);
        *m.found.lock() = None;
        tracing::info!("packed {}: {} MB on the disk, {} MB more in the store", path.display(), packed.freed / 1_000_000, packed.added / 1_000_000);
        Ok(())
    };
    tokio::task::spawn_blocking(work).await.map_err(|e| Error::Refused(e.to_string()))?
}

/// What the owner's days and limit say has to go: the builds unused the longest first.
async fn delete_old(core: &Arc<Core>, store: &Arc<Store>, settings: &BuildStoreSettings, agents: &[AgentInfo]) {
    let ages = settings.languages.values().chain(settings.projects.values()).chain([&settings.all]).any(|r| r.delete_after_days.is_some());
    if !ages && settings.limit_gb.is_none() {
        return;
    }
    let mut left: Vec<(Millis, &AgentInfo, Place)> = Vec::new();
    for info in agents.iter().filter(|i| !at_work(core, i.id)) {
        let used = last_used(core, info);
        left.extend(all_of(core, store, info).await.into_iter().map(|p| (used, info, p)));
    }
    left.sort_by(|a, b| (a.0, &a.2.path).cmp(&(b.0, &b.2.path)));
    let limit = settings.limit_gb.map(|g| u64::from(g) * 1_000_000_000);
    // What is not packed, per agent: those at work count, and stay.
    let mut beside: HashMap<AgentId, u64> = HashMap::new();
    if limit.is_some() {
        for info in agents {
            beside.insert(info.id, own_of(core, info).await);
        }
    }
    let mut over = limit.is_some();
    for (used, info, place) in left {
        let days = settings.policy(info.category, &place.language).delete_after_days;
        let old = days.is_some_and(|d| now_ms().saturating_sub(used) >= u64::from(d) * 86_400_000);
        if let Some(l) = limit.filter(|_| over && !old) {
            let (s, c, beside) = (store.clone(), core.clone(), beside.values().sum());
            match blocking(move || s.over(l, beside, &|_| !c.is_shutting_down()).map_err(|e| RpcError::internal(e.to_string()))).await {
                Ok(still) => over = still,
                // Without an answer nothing is deleted.
                Err(e) => return tracing::warn!("the limit for builds: {}", e.message),
            }
        }
        if old || over {
            match delete_builds(core, info, &|p, _| p == place.path).await {
                Ok((freed, _)) if freed > 0 => tracing::info!("deleted the {} build of {}: {} MB", place.language, info.spec.name, freed / 1_000_000),
                Ok(_) => continue,
                Err(e) => {
                    tracing::warn!("delete {}: {}", place.path.display(), e.message);
                    continue;
                }
            }
            if limit.is_some() {
                beside.insert(info.id, own_of(core, info).await);
            }
        }
    }
}

/// What the builds of an agent take that are not packed.
async fn own_of(core: &Arc<Core>, info: &AgentInfo) -> u64 { builds_of(core, info).await.unwrap_or_default().iter().map(|f| f.own).sum() }

/// Where a build is, and what it was found or packed as. `kind`: of one that is there.
struct Place {
    path: PathBuf,
    language: String,
    kind: Option<Kind>,
}

/// Every build of an agent, there or packed.
async fn all_of(core: &Arc<Core>, store: &Arc<Store>, info: &AgentInfo) -> Vec<Place> {
    let there = builds_of(core, info).await.unwrap_or_default().into_iter().map(|f| Place { path: f.path, language: f.kind.language.clone(), kind: Some(f.kind) });
    let owner = info.id.to_string();
    let packed = store.packs().unwrap_or_default().into_iter().filter(|p| p.owner == owner).map(|p| Place { path: p.folder, language: p.language, kind: None });
    there.chain(packed).collect()
}

/// What a packed folder is, asked as [`scan`] asks about one that is there. `None`: nothing says any more that it is a build.
fn kind_of_packed(core: &Core, store: &Store, info: &AgentInfo, folder: &Path) -> mlc_buildstore::Result<Option<Kind>> {
    let presets = core.presets();
    if folder == core.cfg.target_dir(info.category, info.id) {
        return Ok(presets.cargo().cloned());
    }
    let (Some(rel), Some(tracked)) = (below(info, folder), tracked(core, info)) else { return Ok(None) };
    if kept(info, &folders_of(&tracked), &rel) {
        return Ok(None);
    }
    store.what_is(folder, &info.workdir, &presets, &info.category.to_string())
}

/// Delete the builds of an agent at rest that can be made again; their finished results stay. `which`: of the path and the
/// language. The bytes that freed, and what went wrong, in a sentence each.
async fn delete_builds(core: &Arc<Core>, info: &AgentInfo, which: &(dyn Fn(&Path, &str) -> bool + Sync)) -> RpcResult<(u64, Vec<String>)> {
    let Some(store) = core.build_store() else { return Err(RpcError::new(ErrorCode::Unavailable, "the build store could not be opened (see mlcd.log)")) };
    if let Some(why) = core.at_work(info) {
        return Err(RpcError::new(ErrorCode::Conflict, format!("nothing of {} was deleted. {why}", info.spec.name)));
    }
    look_at_links(core, &core.list_agents(None)?).await?;
    let mine = core.mine(info.id);
    let places: Vec<Place> = all_of(core, &store, info).await.into_iter().filter(|p| which(&p.path, &p.language)).collect();
    if places.is_empty() {
        return Ok((0, Vec::new()));
    }
    let Ok(_alone) = mine.gate.clone().try_write_owned() else {
        return Err(RpcError::new(ErrorCode::Conflict, format!("{} is using its build", info.spec.name)));
    };
    let (c, m, info, cores) = (core.clone(), mine.clone(), info.clone(), core.cfg.mac.cores());
    blocking(move || {
        let (mut freed, mut problems) = (0, Vec::new());
        // Its finished results move.
        let _writes = m.writes(By::Nobody);
        for Place { path, language, kind } in places {
            if let Some(who) = shared::user_name(&c, info.id, Some(&path)) {
                problems.push(format!("The {language} build of {} was not deleted: {who} is at work and uses it.", info.spec.name));
                continue;
            }
            let packed = kind.is_none();
            let kind = kind.map_or_else(|| kind_of_packed(&c, &store, &info, &path), |k| Ok(Some(k)));
            let done = match kind {
                Ok(Some(k)) if deletable(&c, &store, &info, &path, &k) => {
                    if let Some((pid, used)) = mlc_buildstore::in_use(&[&info.workdir, &path]) {
                        return Err(RpcError::new(ErrorCode::Conflict, format!("a program of {} (process {pid}) uses {}", info.spec.name, used.display())));
                    }
                    if packed {
                        store.delete_packed(&path, &k, cores)
                    } else if let Some(why) = stays(&c, &info, &path) {
                        problems.push(format!("The {language} build of {} was not deleted. {why}", info.spec.name));
                        continue;
                    } else {
                        store.delete(&path, &k, true)
                    }
                }
                Ok(_) => continue,
                Err(e) => Err(e),
            };
            match done {
                Ok(n) => freed += n,
                Err(e) => {
                    tracing::warn!("delete {}: {e}", path.display());
                    problems.push(format!("The {language} build of {} was not deleted: {e}.", info.spec.name));
                }
            }
            if packed && !store.has(&path).unwrap_or(true) {
                m.packed.lock().remove(&path);
            }
        }
        *m.found.lock() = None;
        Ok((freed, problems))
    })
    .await
}

// ───────────────────────────────── requests ─────────────────────────────────

pub(crate) async fn handle(core: &Arc<Core>, req: BuildsRequest) -> RpcResult<Response> {
    let Some(store) = core.build_store() else {
        return Err(RpcError::new(ErrorCode::Unavailable, "the build store could not be opened (see mlcd.log)"));
    };
    let mut kept = Vec::new();
    match req {
        BuildsRequest::Status => {}
        BuildsRequest::Estimate => estimate(core, &store).await?,
        BuildsRequest::Compress { agent } => {
            if let Some(a) = agent {
                let info = core.agent_info(a)?;
                if at_work(core, a) {
                    return Err(RpcError::new(ErrorCode::Conflict, format!("{} is at work: its build is compressed when it rests", info.spec.name)));
                }
            }
            kept = pass(core, Some(agent)).await?;
        }
        BuildsRequest::Restore { agent, folder } => kept = restore(core, agent, folder.as_deref()).await?,
        BuildsRequest::Delete { agents } => {
            let infos: Vec<AgentInfo> = agents.into_iter().map(|a| core.agent_info(a)).collect::<RpcResult<_>>()?;
            if let Some(i) = infos.iter().find(|i| at_work(core, i.id)) {
                return Err(RpcError::new(ErrorCode::Conflict, format!("{} is at work: nothing was deleted", i.spec.name)));
            }
            for i in &infos {
                kept.extend(delete_builds(core, i, &|_, _| true).await?.1);
            }
        }
    }
    status(core, &store).await.map(|st| Response::Builds(BuildsStatus { kept, ..st }))
}

/// Restore what is packed, of `agent` or in, at or around `folder`; of both `None`: everything, also of agents that are gone.
/// What stays packed, in a sentence each.
async fn restore(core: &Arc<Core>, agent: Option<AgentId>, folder: Option<&Path>) -> RpcResult<Vec<String>> {
    let real = folder.map(real_path);
    let wanted = || -> Vec<(AgentId, PathBuf)> {
        let all = shared::all_packed(core).into_iter();
        let there = |at: &Path| real.as_ref().is_none_or(|r| at.starts_with(r) || r.starts_with(at));
        all.filter(|(owner, _, at)| agent.is_none_or(|a| a == *owner) && there(at)).map(|(owner, folder, _)| (owner, folder)).collect()
    };
    let mut hosts: HashSet<AgentId> = wanted().into_iter().map(|(owner, _)| owner).collect();
    if let Some(a) = agent.filter(|a| !hosts.contains(a)) {
        core.agent_info(a)?;
        hosts.insert(a);
    }
    if agent.is_none() && folder.is_none() {
        hosts.extend(core.list_agents(None)?.iter().map(|i| i.id));
    }
    let hosts: Vec<Arc<Mine>> = hosts.into_iter().map(|id| core.mine(id)).collect();
    // It counts as used, and stays for a while: the next pass would pack it again.
    let now = || hosts.iter().for_each(|m| (*m.used.lock(), *m.restored.lock()) = (now_ms(), now_ms()));
    now();
    let _wanted: Vec<Wanted> = hosts.iter().map(Wanted::new).collect();
    // Whatever is on its way into the store stops, and nothing follows it.
    let _one = core.builds.passing.lock().await;
    let mut folders: HashMap<AgentId, Vec<PathBuf>> = HashMap::new();
    wanted().into_iter().for_each(|(owner, f)| folders.entry(owner).or_default().push(f));
    if folders.is_empty()
        && let Some(f) = folder
    {
        return Ok(vec![format!("Nothing at {} is compressed.", f.display())]);
    }
    let mut problems = Vec::new();
    // One that fails is no reason to leave the others.
    for (owner, folders) in &folders {
        for f in folders {
            if let Err(e) = shared::fetch(core, *owner, std::slice::from_ref(f)).await {
                problems.push(format!("{e:#}"));
            }
        }
    }
    now();
    if !problems.is_empty() {
        return Err(RpcError::internal(problems.join("\n")));
    }
    Ok(wanted().into_iter().map(|(_, f)| format!("{} stays compressed: a file or a link has its place, or the folder it was in is gone.", f.display())).collect())
}

async fn status(core: &Arc<Core>, store: &Arc<Store>) -> RpcResult<BuildsStatus> {
    let agents = core.list_agents(None)?;
    let packs = store.packs().map_err(|e| RpcError::internal(e.to_string()))?;
    let mut builds = Vec::new();
    for info in &agents {
        let entry = |language: &str, path: PathBuf, state, bytes| AgentBuild {
            agent: info.id,
            agent_name: info.spec.name.clone(),
            project: info.category,
            language: language.to_string(),
            path,
            state,
            bytes,
            last_used_ms: last_used(core, info),
        };
        builds.extend(builds_of(core, info).await?.into_iter().map(|f| entry(&f.kind.language, f.path, BuildState::Plain, f.own)));
        let owner = info.id.to_string();
        builds.extend(packs.iter().filter(|p| p.owner == owner).map(|p| entry(&p.language, p.folder.clone(), BuildState::Compressed, p.freed)));
    }
    // Of an agent that is gone, whose working copy was kept.
    for p in &packs {
        if let (Ok(agent), Ok(project)) = (p.owner.parse(), p.project.parse())
            && !agents.iter().any(|i| i.id == agent)
        {
            builds.push(AgentBuild { agent, agent_name: "a removed agent".into(), project, language: p.language.clone(), path: p.folder.clone(), state: BuildState::Compressed, bytes: p.freed, last_used_ms: p.used_ms });
        }
    }
    let t = store.totals().map_err(|e| RpcError::internal(e.to_string()))?;
    let settings = core.build_settings();
    let languages: BTreeSet<String> = builds.iter().map(|b| b.language.clone()).chain(settings.languages.keys().cloned()).collect();
    Ok(BuildsStatus {
        settings,
        builds,
        compressed_from: t.freed,
        // An index of nothing is no space builds take.
        compressed_to: if t.packs == 0 { 0 } else { t.disk },
        estimate: core.builds.estimate.lock().clone(),
        doing: core.builds.doing.lock().clone(),
        kept: Vec::new(),
        languages: languages.into_iter().collect(),
    })
}

/// See [`BuildEstimate`]. What is packed counts with what it really takes.
async fn estimate(core: &Arc<Core>, store: &Arc<Store>) -> RpcResult<()> {
    let (mut found, agents) = (Vec::new(), core.list_agents(None)?);
    for info in &agents {
        found.extend(builds_of(core, info).await?.into_iter().map(|f| (deletable(core, store, info, &f.path, &f.kind), f)));
    }
    let c = core.clone();
    let (s, threads) = (store.clone(), (core.cfg.mac.cores() / 2).max(1));
    let e = blocking(move || {
        let internal = |e: Error| RpcError::internal(e.to_string());
        let folders: Vec<mlc_buildstore::Folder> = found.iter().map(|(again, f)| mlc_buildstore::Folder { path: &f.path, speed: if *again { &f.kind.speed } else { &[] } }).collect();
        // The compression of the two levels that pack.
        let level = |l: BuildLevel| i32::from(l.defaults().compression);
        let sample = mlc_buildstore::estimate(&folders, SAMPLE, (level(BuildLevel::Balanced), level(BuildLevel::Small)), threads).map_err(internal)?;
        let own: u64 = found.iter().map(|(_, f)| f.own).sum();
        let share = |n: u64| if sample.len == 0 { 0 } else { (own as f64 * (n as f64 / sample.len as f64)) as u64 };
        let t = s.totals().map_err(internal)?;
        let packed_now = if t.packs == 0 { 0 } else { t.disk };
        // What nobody can make again stays, in the end compressed.
        let mut stays = share(sample.small);
        if own > 0 {
            stays = (stays as f64 * (found.iter().filter(|(again, _)| !again).map(|(_, f)| f.own).sum::<u64>() as f64 / own as f64)) as u64;
        }
        // Finished results stay too, and are compressed like any build of that size.
        let rests = |results: u64, to: u64, of: u64| if results < WORTH || of == 0 { results } else { (results as f64 * (to as f64 / of as f64)) as u64 };
        stays += found.iter().filter(|(again, _)| *again).map(|(_, f)| rests(f.kind.results_in(&f.path).1, sample.small, sample.len)).sum::<u64>();
        for p in s.packs().map_err(internal)? {
            let info = agents.iter().find(|a| a.id.to_string() == p.owner);
            let kind = info.and_then(|i| Some((i, kind_of_packed(&c, &s, i, &p.folder).ok().flatten()?)));
            stays += match kind {
                Some((i, k)) if deletable(&c, &s, i, &p.folder, &k) => rests(s.results_in_pack(&p.folder, &k).map_err(internal)?, packed_now, t.freed),
                _ => (packed_now as f64 * (p.freed as f64 / t.freed.max(1) as f64)) as u64,
            };
        }
        Ok(BuildEstimate { at_ms: now_ms(), bytes: [own + t.freed, share(sample.fast) + packed_now, share(sample.small) + packed_now, stays], sampled: sample.read })
    })
    .await?;
    *core.builds.estimate.lock() = Some(e);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_that_only_looks_at_files_needs_no_build_but_the_ones_it_shows() {
        let packages = [PathBuf::from("/x/work/a/web/node_modules")];
        let packed = HashSet::from([PathBuf::from("/x/target/01ABC"), packages[0].clone()]);
        let work = Path::new("/x/work/a");
        let needs = |c: &str, cwd: Option<&Path>| needs(c, cwd, work, &packed, &shared::named(c, cwd.unwrap_or(work)).paths);
        for (c, cwd) in [("ls web", Some("")), ("ls -la ./web/ src", Some("")), ("ls", Some("web")), ("cat a && ls ..", Some("web/src")), ("cd web && ls", Some("")), ("ls \"$X\"", Some("")), ("ls we?", Some("")), ("ls", None), ("ls /x/work/a/web", None)] {
            assert_eq!(needs(c, cwd.map(|d| work.join(d)).as_deref()), packages, "{c}");
        }
        let only_looks = |c: &str| needs(c, Some(work)).is_empty();
        for c in ["ls", "ls -la src", "cat README.md | head -20", "echo hello", "grep -n 'fn main' src/main.rs", "rg TODO", "sed -n 1,20p a.rs && wc -l a.rs", "cd web; pwd"] {
            assert!(only_looks(c), "{c}");
        }
        for c in [
            "cargo test",
            "ls /x/target/01ABC/debug",
            "ls node_modules",
            "ls \"$CARGO_TARGET_DIR\"",
            "grep -rn foo .",
            "rg --no-ignore foo",
            "find . -name '*.rlib'",
            "./run.sh",
            "python3 tool.py",
            "npm test",
            "du -sh .",
            "ls */",
            "cat $(find . -name x)",
            "echo x | sh",
        ] {
            assert_eq!(needs(c, Some(work)).len(), 2, "{c}");
        }
    }

    #[test]
    fn a_pattern_that_names_a_packed_folder_leads_into_it() {
        let into = |p: &str| leads_into(&Path::new("/w").join(p), Path::new("/w/web/node_modules"));
        for p in ["web/node_modules/left-pad/*.png", "**/node_modules/**/*.js", "web/*/left-pad/*.js", "w*/node_modules/a.js", "{web,src}/node_modules/*", "**/**/node_modules/x"] {
            assert!(into(p), "{p}");
        }
        for p in ["**/*.js", "web/*.js", "web/**/*.ts", "src/node_modules/x", "web/node_modules", "*", "**/*"] {
            assert!(!into(p), "{p}");
        }
    }

    #[test]
    fn what_a_command_leaves_says_what_makes_it_again() {
        let of = |c: &str| made_by(c);
        for (command, by) in [
            ("kc build -O2 src/main.kl", "kc build"),
            ("cd web && npm run build 2>&1 | tail -5", "npm run build"),
            ("sh tools/build.sh", "sh tools/build.sh"),
            ("mkdir -p out && kc --out out a.kl", "kc out"),
            ("./configure && make -j8 > /dev/null", "configure && make"),
            ("LANG=C kc build", "kc build"),
        ] {
            assert_eq!(of(command), Some(By::Command(by.into())), "{command}");
        }
        for c in ["ls -la", "cat a | grep b", "echo hello"] {
            assert_eq!(of(c), None, "{c}");
        }
        assert_eq!(of("mkdir -p out"), Some(By::Nobody));
        for c in [
            "curl -o out/x https://example.org/x",
            "cp a out/a && make",
            "echo x > out/x",
            "sed -i '' s/a/b/ out/x",
            "python3 -c 'open(\"out/x\",\"w\")'",
            "cat gen.py | python3",
            "python3 <<'EOF'\nopen('out/x', 'w')\nEOF",
            "python3 .scratch/code/a.py",
            "make \"$TARGET\"",
            "git checkout -- out",
            "sort -o out/x a",
        ] {
            assert_eq!(of(c), Some(By::Unsure), "{c}");
        }
    }
}
