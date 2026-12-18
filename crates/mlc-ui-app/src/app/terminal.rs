//! The terminal drawer below the dock: one per window, with a session per
//! project (folder, draft, transcript, history). The backend depends on the
//! data source (G9):
//! * mock → the simulated shell ([`shell`]) over the project's files as the
//!   store lists them; nothing reaches the host OS.
//! * daemon → real commands, one line at a time ([`runner`]): `$SHELL -lc`,
//!   starting in the project root, `cd` tracked per session, each command in
//!   its own process group, tagged for and registered with sub-zero (Bounded,
//!   30 minutes). Stop sends SIGINT → SIGTERM → SIGKILL to the group; ending a
//!   session (its project removed, "End session", the window closing or the
//!   app quitting) kills what is left and sends `ReleaseOwner`. No PTY.
//!   Sessions owned by an app process that died without ending them are
//!   released once, when the terminal first sees the daemon connected.
//!
//! The project root is touched only when the user acts: a submitted command
//! checks its folder first and is refused (the line stays in the input) when
//! the folder is missing or not readable. A command is never moved to another
//! folder. Following the selection and rendering never touch the file system.
//!
//! Entry points (wired from `app.rs`):
//! * [`Terminal::new`] — one entity per window, `MalachiteRoot::terminal`.
//! * [`Terminal::show`] — `MalachiteRoot::open_terminal(target)` calls it
//!   when the drawer opens: `target` is a project and folder to `cd` into
//!   (from the files widget / "Open terminal" menu rows), `None` keeps the
//!   current session; it focuses the command input.
//! * [`Terminal::shutdown`] — `MalachiteRoot::shutdown` (app quit) calls it.
//! * [`Collapse`] — emitted to hide the drawer (the root subscribes).
//! * `MalachiteRoot::{open_terminal, toggle_terminal, terminal_drawer}` below.
mod runner;
mod session;
mod shell;

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures::StreamExt as _;
use gpui::{
    AnyElement, App, ClipboardItem, DragMoveEvent, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, KeyDownEvent,
    ListHorizontalSizingBehavior, Role, SharedString, Subscription, Task, UniformListScrollHandle, Window, div, prelude::*, px,
    uniform_list,
};
use mlc_protocol::files::FileEntry;
use mlc_protocol::subzero::{LifetimeKind, ProcInfo, ProcOwner, ProcState, SzRequest, SzResponse};
use mlc_protocol::{CategoryId, ChangesetId, Request, Response};
use mlc_ui_chat::effective_category;
use mlc_ui_kit::{ButtonSize, IconButton, InputEvent, TextInput, icons};
use mlc_ui_state::{AppStore, DataSource, StoreState};
use mlc_ui_theme::{ActiveTheme as _, keys};

use super::MalachiteRoot;
use session::{Kind, Session};

/// Hide the drawer (emitted by the terminal: Escape, the hide button).
pub(super) struct Collapse;
impl EventEmitter<Collapse> for Terminal {}

enum Mode {
    /// Mock source: the simulated shell.
    Simulated,
    /// Daemon source: real commands through this shell.
    Process { shell: PathBuf },
}

/// A spawned command line (and, after the shell exits, any background
/// processes it left in its group).
struct Proc {
    job: runner::Job,
    exit: Option<runner::Exit>,
    _drain: Task<()>,
}

/// One project's session plus what its backend keeps.
#[derive(Default)]
struct Shell {
    session: Session,
    /// Simulated: the project's paths on `main`, and the main head they were listed at.
    files: Option<Arc<Vec<String>>>,
    listed_at: Option<Option<ChangesetId>>,
    /// Simulated: a folder to enter once the listing arrives.
    pending_folder: Option<String>,
    listing: Option<Task<()>>,
    /// Simulated: the `cat` / `grep` in flight.
    busy: Option<Task<()>>,
    /// Process: the sub-zero owner of this session's commands, once one ran.
    owner: Option<ProcOwner>,
    procs: Vec<Proc>,
}

impl Shell {
    fn running(&self) -> bool { self.busy.is_some() || self.procs.iter().any(|p| p.exit.is_none()) }
}

pub(super) struct Terminal {
    store: Entity<AppStore>,
    mode: Mode,
    /// The shown project.
    active: Option<CategoryId>,
    /// A folder opened from a pinned files widget can belong to another
    /// project than the selection: (selection then, project). Following the
    /// selection resumes on the next selection change.
    target: Option<(Option<CategoryId>, CategoryId)>,
    project: String,
    root: PathBuf,
    shells: HashMap<CategoryId, Shell>,
    input: Entity<TextInput>,
    list: UniformListScrollHandle,
    /// Widest transcript row of the shown session, for horizontal scrolling:
    /// (project, session revision, row).
    widest: Option<(CategoryId, u64, Option<usize>)>,
    copied: bool,
    /// Process mode: the sessions of dead app processes were released.
    swept: bool,
    _subscriptions: Vec<Subscription>,
}

impl Terminal {
    pub(super) fn new(store: Entity<AppStore>, cx: &mut Context<Self>) -> Self {
        let mode = if store.read(cx).source_name() == "mock" { Mode::Simulated } else { Mode::Process { shell: runner::default_shell() } };
        let (field, placeholder) = match &mode {
            Mode::Simulated => ("Simulated terminal command", "Type a command or help"),
            Mode::Process { .. } => ("Terminal command", "Type a shell command"),
        };
        let input = cx.new(|cx| TextInput::single_line(cx).field(field).mono(true).placeholder(placeholder).bordered(false).clear_on_submit(false));
        let subscriptions = vec![
            cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
                if let InputEvent::Submit(line) = event {
                    this.submit(line, cx);
                }
            }),
            cx.observe(&store, |this, _, cx| this.sync(cx)),
            cx.on_release(|this, cx| this.end_all(cx)),
        ];
        let mut terminal = Terminal {
            store,
            mode,
            active: None,
            target: None,
            project: String::new(),
            root: PathBuf::new(),
            shells: HashMap::new(),
            input,
            list: UniformListScrollHandle::new(),
            widest: None,
            copied: false,
            swept: false,
            _subscriptions: subscriptions,
        };
        terminal.sync(cx);
        terminal
    }

    /// The drawer was opened: `cd` into `target` (project, project-relative
    /// folder) when given, then focus the input.
    pub(super) fn show(&mut self, target: Option<(CategoryId, String)>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((id, folder)) = target {
            self.target = Some((effective_category(self.store.read(cx), None), id));
            self.sync(cx);
            if self.active == Some(id) {
                self.enter_folder(id, &folder);
            }
        } else {
            self.sync(cx);
        }
        self.list.scroll_to_bottom();
        window.focus(&self.input.focus_handle(cx), cx);
        cx.notify();
    }

    /// The app quits: end every command and release sub-zero ownership.
    pub(super) fn shutdown(&mut self, cx: &mut Context<Self>) { self.end_all(cx); }

    /// Follow the selection (or the opened target), close the sessions of
    /// removed projects and keep the simulated listing current. Notifies only
    /// when the shown project changes.
    fn sync(&mut self, cx: &mut Context<Self>) {
        let (next, name, root, head, gone, source, connected) = {
            let store = self.store.read(cx);
            let state: &StoreState = store;
            let current = effective_category(state, None);
            self.target = self.target.filter(|(previous, id)| *previous == current && state.category(*id).is_some());
            let next = self.target.map(|(_, id)| id).or(current);
            let project = next.and_then(|id| state.category(id));
            let connected = store.connection().is_connected();
            // Sessions exist only for listed projects, and the list is replaced
            // only by a successful refetch: an empty list (the last project
            // removed) ends its session too.
            let gone: Vec<CategoryId> = if connected {
                self.shells.keys().copied().filter(|id| state.category(*id).is_none()).collect()
            } else {
                Vec::new()
            };
            (
                next,
                project.map(|p| p.name.clone()).unwrap_or_default(),
                project.map(|p| p.root.clone()).unwrap_or_default(),
                next.and_then(|id| main_head(state, id)),
                gone,
                store.source().clone(),
                connected,
            )
        };
        if connected && !self.swept && matches!(self.mode, Mode::Process { .. }) {
            self.swept = true;
            sweep_orphans(&source, cx);
        }
        for id in gone {
            if let Some(mut shell) = self.shells.remove(&id) {
                end_shells([&mut shell], &source, cx);
            }
        }
        if self.active == next && self.project == name {
            if let (Mode::Simulated, Some(id)) = (&self.mode, next) {
                self.refresh_files(id, head, cx);
            }
            return;
        }
        if let Some(shell) = self.active.and_then(|id| self.shells.get_mut(&id)) {
            shell.session.draft = self.input.read(cx).text().to_owned();
        }
        self.active = next;
        self.project = name;
        self.root = root;
        self.copied = false;
        self.list = UniformListScrollHandle::new();
        let draft = match next {
            Some(id) => {
                let shell = self.shell(id);
                std::mem::take(&mut shell.session.draft)
            }
            None => String::new(),
        };
        self.input.update(cx, |input, cx| {
            input.set_text(draft, cx);
            input.move_cursor_to_end(cx);
        });
        if let (Mode::Simulated, Some(id)) = (&self.mode, next) {
            self.refresh_files(id, head, cx);
        }
        self.list.scroll_to_bottom();
        cx.notify();
    }

    /// The session of `id`, created in the project root. No file-system
    /// access: a missing or unreadable root is reported when a command is
    /// submitted.
    fn shell(&mut self, id: CategoryId) -> &mut Shell {
        let root = self.root.clone();
        let process = matches!(self.mode, Mode::Process { .. });
        self.shells.entry(id).or_insert_with(|| {
            let mut shell = Shell::default();
            if process {
                shell.session.cwd = root.display().to_string();
            }
            shell
        })
    }

    /// "Open in terminal" on a project-relative folder. Process mode: a folder
    /// that is not in the project folder on disk (Malachite's files can have
    /// folders the user's checkout does not) keeps the current folder and
    /// says so.
    fn enter_folder(&mut self, id: CategoryId, folder: &str) {
        let (root, project) = (self.root.clone(), self.project.clone());
        let process = matches!(self.mode, Mode::Process { .. });
        let shell = self.shell(id);
        if process {
            let session = &mut shell.session;
            if folder.is_empty() {
                session.cwd = root.display().to_string();
                return;
            }
            let path = normalize(&root.join(folder));
            let staying = display_dir(&session.cwd, &root, &project);
            match probe(&path) {
                Probe::Dir => session.cwd = path.display().to_string(),
                Probe::Missing => session.push(
                    Kind::Note,
                    &format!("{folder} is not in {}: only Malachite's copy of the project has it. Staying in {staying}.", root.display()),
                ),
                Probe::Denied => {
                    session.push(Kind::Note, &format!("No permission to open {} (macOS privacy settings). Staying in {staying}.", path.display()))
                }
                Probe::Failed(e) => session.push(Kind::Note, &format!("Cannot open {}: {e}. Staying in {staying}.", path.display())),
            }
        } else {
            match &shell.files {
                Some(files) => shell::restore_folder(&mut shell.session, folder, files),
                None => shell.pending_folder = Some(folder.to_owned()),
            }
        }
    }

    /// Simulated: (re)list the project's files when its `main` head moved.
    fn refresh_files(&mut self, id: CategoryId, head: Option<ChangesetId>, cx: &mut Context<Self>) {
        let shell = self.shell(id);
        if shell.listed_at == Some(head) {
            return;
        }
        shell.listed_at = Some(head);
        let task = self.store.update(cx, |s, cx| s.list_files(id, None, cx));
        let listing = cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| this.files_listed(id, result, cx));
        });
        self.shell(id).listing = Some(listing);
    }

    fn files_listed(&mut self, id: CategoryId, result: Result<Vec<FileEntry>, String>, cx: &mut Context<Self>) {
        let Some(shell) = self.shells.get_mut(&id) else { return };
        shell.listing = None;
        let paths = match result {
            Ok(files) => files.into_iter().map(|f| f.path).collect(),
            Err(e) => {
                shell.session.push(Kind::Err, &format!("Could not list the project's files: {e}"));
                Vec::new()
            }
        };
        let folder = shell.pending_folder.take().unwrap_or_else(|| shell.session.cwd.clone());
        shell::restore_folder(&mut shell.session, &folder, &paths);
        shell.files = Some(Arc::new(paths));
        if self.active == Some(id) {
            cx.notify();
        }
    }

    fn submit(&mut self, line: &str, cx: &mut Context<Self>) {
        let Some(id) = self.active else { return };
        let line = line.trim().to_owned();
        if line.is_empty() {
            return;
        }
        let process = matches!(self.mode, Mode::Process { .. });
        let (root, project) = (self.root.clone(), self.project.clone());
        let shell = self.shell(id);
        if shell.running() {
            let note = if process {
                format!("A command is still running. Stop it first ({}).", keys::label("ctrl-c"))
            } else {
                "Still working on the previous command.".to_owned()
            };
            shell.session.push(Kind::Note, &note);
        } else if process
            && builtin(&line).is_none()
            && let Some(problem) = cannot_run_in(&shell.session.cwd, &root, &project)
        {
            // Never run it somewhere else: the line stays in the input.
            shell.session.push(Kind::Err, &problem);
        } else {
            self.input.update(cx, |input, cx| input.clear(cx));
            if process { self.run_process(id, &line, cx) } else { self.run_simulated(id, &line, cx) }
        }
        self.copied = false;
        self.list.scroll_to_bottom();
        cx.notify();
    }

    fn run_simulated(&mut self, id: CategoryId, line: &str, cx: &mut Context<Self>) {
        let shell = self.shell(id);
        let files = shell.files.clone();
        let outcome = shell::submit(&mut shell.session, line, files.as_deref().map(Vec::as_slice));
        let busy = match outcome {
            shell::Outcome::Done => return,
            shell::Outcome::Read(path) => {
                let task = self.store.update(cx, |s, cx| s.read_file(id, path.clone(), None, Some(shell::CAT_LIMIT), cx));
                cx.spawn(async move |this, cx| {
                    let result = task.await;
                    let _ = this.update(cx, |this, cx| this.finish(id, cx, |s| shell::read_output(s, &path, result)));
                })
            }
            shell::Outcome::Grep { query, folder } => {
                // Quiet: a failed search shows in the transcript, not the status bar.
                let request = Request::Grep { category: id, pattern: super::explorer::literal_pattern(&query), limit: shell::GREP_LIMIT };
                let call = self.store.read(cx).source().call(request);
                cx.spawn(async move |this, cx| {
                    let result = call.await.and_then(|r| match r {
                        Response::GrepHits(hits) => Ok(hits),
                        other => Err(format!("unexpected response {other:?}")),
                    });
                    let _ = this.update(cx, |this, cx| this.finish(id, cx, |s| shell::grep_output(s, &folder, result)));
                })
            }
        };
        self.shell(id).busy = Some(busy);
    }

    /// A simulated `cat` / `grep` answered.
    fn finish(&mut self, id: CategoryId, cx: &mut Context<Self>, write: impl FnOnce(&mut Session)) {
        let follow = self.following(id);
        let Some(shell) = self.shells.get_mut(&id) else { return };
        shell.busy = None;
        write(&mut shell.session);
        if self.active == Some(id) {
            if follow {
                self.list.scroll_to_bottom();
            }
            cx.notify();
        }
    }

    fn run_process(&mut self, id: CategoryId, line: &str, cx: &mut Context<Self>) {
        let Mode::Process { shell: program } = &self.mode else { return };
        let program = program.clone();
        let (root, project) = (self.root.clone(), self.project.clone());
        let source = self.store.read(cx).source().clone();
        let shell = self.shell(id);
        let session = &mut shell.session;
        session.remember(line);
        let prompt = format!("{} $ {line}", display_dir(&session.cwd, &root, &project));
        match builtin(line) {
            Some(Builtin::Clear) => return session.clear(),
            Some(Builtin::History) => {
                session.push(Kind::Prompt, &prompt);
                let history = session.history_text();
                return session.push(Kind::Out, &history);
            }
            Some(Builtin::Cd(arg)) => {
                session.push(Kind::Prompt, &prompt);
                match change_dir(&session.cwd, &arg, &root) {
                    Ok(dir) => session.cwd = dir,
                    Err(message) => session.push(Kind::Err, &message),
                }
                return;
            }
            None => session.push(Kind::Prompt, &prompt),
        }
        // `submit` checked the folder; it is never replaced by another one.
        let cwd = PathBuf::from(&session.cwd);
        let owner = shell.owner.get_or_insert_with(|| new_owner(&project)).clone();
        match runner::Job::spawn(&runner::Spec { shell: &program, line, cwd: &cwd, owner: &owner }) {
            Ok(mut job) => {
                // Registered right away: macOS hides a platform shell's environment from sub-zero's scan.
                let pid = job.pid;
                let register = source.call(Request::Subzero {
                    request: SzRequest::Register {
                        pid,
                        owner,
                        lifetime: LifetimeKind::Bounded,
                        deadline_ms: Some(job.deadline_ms),
                        signature: Some(job.signature.clone()),
                    },
                });
                cx.background_spawn(async move {
                    if let Err(e) = register.await {
                        tracing::warn!("terminal: sub-zero did not register pid {pid}: {e}");
                    }
                })
                .detach();
                let (wake, job_id) = (job.take_wake(), job.id);
                let drain = cx.spawn(async move |this, cx| {
                    let Some(mut wake) = wake else { return };
                    while wake.next().await.is_some() {
                        if !this.update(cx, |this, cx| this.drain(id, job_id, cx)).unwrap_or(false) {
                            break;
                        }
                    }
                });
                shell.procs.push(Proc { job, exit: None, _drain: drain });
            }
            Err(e) => shell.session.push(Kind::Err, &format!("Could not start {}: {e}", program.display())),
        }
    }

    /// Move a command's new output into its session. Returns whether to keep
    /// draining (false once the command and its group are gone). `job` is the
    /// job's unique id: a pid can come back for a later command.
    fn drain(&mut self, id: CategoryId, job: u64, cx: &mut Context<Self>) -> bool {
        let follow = self.following(id);
        let Some(shell) = self.shells.get_mut(&id) else { return false };
        let Some(ix) = shell.procs.iter().position(|p| p.job.id == job) else { return false };
        let proc = &mut shell.procs[ix];
        let drained = proc.job.drain();
        let session = &mut shell.session;
        let mut changed = !drained.chunks.is_empty();
        for (text, stderr) in &drained.chunks {
            session.stream(text, *stderr);
        }
        if drained.dropped > 0 {
            session.end_stream();
            session.push(Kind::Note, &format!("… {} KiB of output skipped.", drained.dropped.div_ceil(1024)));
            changed = true;
        }
        if let Some(exit) = drained.exit {
            session.end_stream();
            proc.exit = Some(exit);
            if proc.job.stopping() {
                session.push(Kind::Note, "Stopped.");
            } else {
                match exit {
                    runner::Exit::Code(0) => {}
                    runner::Exit::Code(code) => session.push(Kind::Err, &format!("exit {code}")),
                    runner::Exit::Signal(sig) => session.push(Kind::Err, &format!("Ended by signal {sig}.")),
                }
            }
            if proc.job.group_alive() {
                session.push(Kind::Note, "Background processes keep running until this session ends.");
            }
            changed = true;
        }
        let keep = proc.exit.is_none() || proc.job.group_alive();
        if !keep {
            shell.procs.remove(ix);
        }
        if changed && self.active == Some(id) {
            if follow {
                self.list.scroll_to_bottom();
            }
            cx.notify();
        }
        keep
    }

    /// Whether the shown session is scrolled to its end (new output keeps it there).
    fn following(&self, id: CategoryId) -> bool { self.active == Some(id) && self.list.is_scrolled_to_end().unwrap_or(true) }

    fn running(&self) -> bool { self.active.and_then(|id| self.shells.get(&id)).is_some_and(Shell::running) }

    /// Stop the shown session's command (a second Stop kills it).
    fn stop(&mut self, cx: &mut Context<Self>) {
        let Some(shell) = self.active.and_then(|id| self.shells.get_mut(&id)) else { return };
        if let Some(proc) = shell.procs.iter().find(|p| p.exit.is_none()) {
            let again = proc.job.stopping();
            proc.job.stop();
            shell.session.end_stream();
            shell.session.push(Kind::Note, if again { "Killing…" } else { "^C" });
        } else if shell.busy.take().is_some() {
            shell.session.push(Kind::Note, "Cancelled.");
        }
        cx.notify();
    }

    /// "End session": end its commands, release them and start over in the root.
    fn end_session(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.active else { return };
        let source = self.store.read(cx).source().clone();
        if let Some(mut shell) = self.shells.remove(&id) {
            end_shells([&mut shell], &source, cx);
            let draft = std::mem::take(&mut shell.session.draft);
            let new = self.shell(id);
            new.session.draft = draft;
        }
        self.copied = false;
        cx.notify();
    }

    /// End every session's commands (window closed, app quit).
    fn end_all(&mut self, cx: &mut App) {
        let source = self.store.read(cx).source().clone();
        end_shells(self.shells.values_mut(), &source, cx);
    }

    fn recall(&mut self, previous: bool, cx: &mut Context<Self>) {
        let Some(shell) = self.active.and_then(|id| self.shells.get_mut(&id)) else { return };
        if let Some(command) = shell.session.recall(previous, self.input.read(cx).text()) {
            self.input.update(cx, |input, cx| {
                input.set_text(command, cx);
                input.move_cursor_to_end(cx);
            });
        }
    }

    fn clear_output(&mut self, cx: &mut Context<Self>) {
        if let Some(shell) = self.active.and_then(|id| self.shells.get_mut(&id)) {
            shell.session.clear();
            self.copied = false;
            cx.notify();
        }
    }

    fn render_row(&self, ix: usize, cx: &App) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let Some(line) = self.active.and_then(|id| self.shells.get(&id)).and_then(|s| s.session.row(ix)) else {
            return div().into_any_element();
        };
        let color = match line.kind {
            Kind::Prompt => c.accent,
            Kind::Out => c.code_text,
            Kind::Err => c.danger,
            Kind::Note => c.text_muted,
        };
        let text: SharedString = if line.text.is_empty() { " ".into() } else { line.text };
        div()
            .h(t.metrics.text_sm + px(7.))
            .flex()
            .items_center()
            .pr(px(12.))
            .whitespace_nowrap()
            .text_color(color)
            .child(text)
            .into_any_element()
    }
}

/// Kill the sessions' process groups (one shared grace period) and release
/// their sub-zero owners.
fn end_shells<'a>(shells: impl IntoIterator<Item = &'a mut Shell>, source: &Arc<dyn DataSource>, cx: &mut App) {
    let shells: Vec<&mut Shell> = shells.into_iter().collect();
    runner::kill_all(shells.iter().flat_map(|s| s.procs.iter().map(|p| &p.job)));
    for shell in shells {
        shell.procs.clear();
        shell.busy = None;
        if let Some(owner) = shell.owner.take() {
            let release = source.call(Request::Subzero { request: SzRequest::ReleaseOwner { owner } });
            cx.background_spawn(async move {
                if let Err(e) = release.await {
                    tracing::warn!("terminal: sub-zero did not release a session: {e}");
                }
            })
            .detach();
        }
    }
}

/// The newest `main` commit of a project the store has seen.
fn main_head(state: &StoreState, id: CategoryId) -> Option<ChangesetId> {
    state.commits.get(&id)?.iter().find(|c| c.branch == "main").map(|c| c.id)
}

/// Release the terminal sessions of app processes that died without ending
/// them (a crash, SIGKILL): their background commands would otherwise run on,
/// owned by nobody. Quiet like the registrations: failures are only logged.
fn sweep_orphans(source: &Arc<dyn DataSource>, cx: &mut App) {
    let list = source.call(Request::Subzero { request: SzRequest::ListProcs { owner: None } });
    let source = source.clone();
    cx.background_spawn(async move {
        let procs = match list.await {
            Ok(Response::Subzero(SzResponse::Procs(procs))) => procs,
            Ok(other) => return tracing::debug!("terminal: unexpected sub-zero answer {other:?}"),
            Err(e) => return tracing::debug!("terminal: no sub-zero process list: {e}"),
        };
        for owner in orphaned_owners(&procs, std::process::id(), pid_alive) {
            tracing::info!("terminal: releasing {owner}, left by an app process that is gone");
            if let Err(e) = source.call(Request::Subzero { request: SzRequest::ReleaseOwner { owner: owner.clone() } }).await {
                tracing::warn!("terminal: sub-zero did not release {owner}: {e}");
            }
        }
    })
    .detach();
}

/// The terminal owners of live processes in `procs` whose app process is
/// neither `me` nor `alive`.
fn orphaned_owners(procs: &[ProcInfo], me: u32, alive: impl Fn(u32) -> bool) -> Vec<ProcOwner> {
    let mut owners: Vec<ProcOwner> = Vec::new();
    for p in procs {
        let ProcOwner::Other(tag) = &p.owner else { continue };
        if matches!(p.state, ProcState::Exited { .. }) || owners.contains(&p.owner) {
            continue;
        }
        if owner_pid(tag).is_some_and(|pid| pid != me && !alive(pid)) {
            owners.push(p.owner.clone());
        }
    }
    owners
}

/// The app pid in a terminal owner `terminal:<project>:<pid>-<n>` (see [`new_owner`]).
fn owner_pid(owner: &str) -> Option<u32> {
    let (_, session) = owner.strip_prefix("terminal:")?.rsplit_once(':')?;
    let (pid, n) = session.split_once('-')?;
    n.parse::<u64>().ok()?;
    pid.parse().ok()
}

/// Whether a process with this pid exists (whoever owns it).
fn pid_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else { return false };
    // SAFETY: signal 0 sends nothing; pid > 0 names one process, never a group.
    pid > 0 && (unsafe { libc::kill(pid, 0) } == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH))
}

/// A sub-zero owner unique to one session of this app process:
/// `other:terminal:<project>:<pid>-<n>`.
fn new_owner(project: &str) -> ProcOwner {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let name: String = project.chars().map(|c| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '-' }).collect();
    ProcOwner::Other(format!("terminal:{name}:{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)))
}

fn home_dir() -> PathBuf { std::env::var_os("HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| PathBuf::from("/")) }

/// Commands the drawer answers itself in process mode.
#[derive(Debug, PartialEq)]
enum Builtin {
    Clear,
    History,
    /// `cd` with one plain (or quoted) argument; anything fancier goes to the shell.
    Cd(String),
}

fn builtin(line: &str) -> Option<Builtin> {
    match line {
        "clear" => Some(Builtin::Clear),
        "history" => Some(Builtin::History),
        "cd" => Some(Builtin::Cd(String::new())),
        _ => unquote(line.strip_prefix("cd ")?.trim()).map(Builtin::Cd),
    }
}

/// One shell word without expansions: plain, `'quoted'`, `"quoted"` (no `$`,
/// backquote or backslash inside) or with backslash-escaped characters.
fn unquote(word: &str) -> Option<String> {
    const SPECIAL: &str = " \t;&|<>()$`*?[]{}!#'\"\\";
    if let Some(inner) = word.strip_prefix('\'').and_then(|w| w.strip_suffix('\'')) {
        return (!inner.contains('\'')).then(|| inner.to_owned());
    }
    if let Some(inner) = word.strip_prefix('"').and_then(|w| w.strip_suffix('"')) {
        return (!inner.contains(['"', '$', '`', '\\'])).then(|| inner.to_owned());
    }
    let mut out = String::new();
    let mut chars = word.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push(chars.next()?),
            c if SPECIAL.contains(c) => return None,
            c => out.push(c),
        }
    }
    (!out.is_empty()).then_some(out)
}

/// The folder `cd arg` goes to from `cwd`: bare `cd` is the project root
/// (never another folder), `~` the home folder. Paths are resolved lexically
/// (like the shell's `cd`).
fn change_dir(cwd: &str, arg: &str, root: &Path) -> Result<String, String> {
    let target = if arg.is_empty() {
        root.to_path_buf()
    } else if arg == "~" {
        home_dir()
    } else if let Some(rest) = arg.strip_prefix("~/") {
        home_dir().join(rest)
    } else {
        Path::new(cwd).join(arg)
    };
    let target = normalize(&target);
    match probe(&target) {
        Probe::Dir => Ok(target.display().to_string()),
        Probe::Missing if arg.is_empty() => Err(format!("cd: the project folder {} is missing", root.display())),
        Probe::Missing => Err(format!("cd: no such folder: {arg}")),
        Probe::Denied => Err(format!("cd: no permission to open {} (macOS privacy settings)", target.display())),
        Probe::Failed(e) => Err(format!("cd: cannot open {}: {e}", target.display())),
    }
}

/// What a folder is to the terminal.
enum Probe {
    Dir,
    /// Not there, or not a folder.
    Missing,
    /// There, but not readable by this app (permissions, macOS privacy settings).
    Denied,
    Failed(String),
}

/// One `stat` of `path`; only ever called when the user acts.
fn probe(path: &Path) -> Probe {
    use std::io::ErrorKind;
    match std::fs::metadata(path) {
        Ok(m) if m.is_dir() => Probe::Dir,
        Ok(_) => Probe::Missing,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Probe::Missing,
        Err(e) if e.kind() == ErrorKind::PermissionDenied => Probe::Denied,
        Err(e) => Probe::Failed(e.to_string()),
    }
}

/// Why a command cannot run in `cwd` (`None`: it can). The command is then
/// refused, never moved to another folder.
fn cannot_run_in(cwd: &str, root: &Path, project: &str) -> Option<String> {
    let path = Path::new(cwd);
    match probe(path) {
        Probe::Dir => None,
        Probe::Missing if path == root => Some(format!("The project folder {} is missing. Use cd to pick another folder.", root.display())),
        Probe::Missing => {
            Some(format!("{} no longer exists. Use cd to pick a folder (bare cd = project root).", display_dir(cwd, root, project)))
        }
        Probe::Denied => Some(format!("No permission to open {cwd} (macOS privacy settings).")),
        Probe::Failed(e) => Some(format!("Cannot open {cwd}: {e}")),
    }
}

/// Remove `.` and resolve `..` without touching the file system.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// How the prompt and header name a folder: inside the project as
/// `project/rel`, under the home folder as `~/rel`, else absolute.
fn display_dir(cwd: &str, root: &Path, project: &str) -> String {
    let path = Path::new(cwd);
    if !root.as_os_str().is_empty()
        && let Ok(rel) = path.strip_prefix(root)
    {
        return if rel.as_os_str().is_empty() { project.to_owned() } else { format!("{project}/{}", rel.display()) };
    }
    if let Ok(rel) = path.strip_prefix(home_dir())
        && home_dir().as_path() != Path::new("/")
    {
        return if rel.as_os_str().is_empty() { "~".to_owned() } else { format!("~/{}", rel.display()) };
    }
    cwd.to_owned()
}

impl Focusable for Terminal {
    fn focus_handle(&self, cx: &App) -> FocusHandle { self.input.focus_handle(cx) }
}

impl Render for Terminal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let c = &t.colors;
        let process = matches!(self.mode, Mode::Process { .. });
        if let Some(id) = self.active
            && let Some(shell) = self.shells.get(&id)
            && self.widest.is_none_or(|(i, revision, _)| (i, revision) != (id, shell.session.revision))
        {
            self.widest = Some((id, shell.session.revision, shell.session.widest_row()));
        }
        let shell = self.active.and_then(|id| self.shells.get(&id));
        let has_output = shell.is_some_and(|s| !s.session.is_empty());
        let running = shell.is_some_and(Shell::running);
        let ended = shell.is_some_and(|s| s.owner.is_some());
        let focused = self.input.read(cx).is_focused(window);
        let location = shell.map(|s| match self.mode {
            Mode::Simulated if s.session.cwd.is_empty() => self.project.clone(),
            Mode::Simulated => format!("{}/{}", self.project, s.session.cwd),
            Mode::Process { .. } => display_dir(&s.session.cwd, &self.root, &self.project),
        });
        let badge: SharedString = match &self.mode {
            Mode::Simulated => "Simulated".into(),
            Mode::Process { shell } => shell.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default().into(),
        };
        let tool = |id: &'static str, icon: &'static str, tip: SharedString| IconButton::new(id, icon).size(ButtonSize::Sm).tooltip(tip);
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .h(px(40.))
            .child(
                div()
                    .font_family(icons::FONT)
                    .text_size(px(17.))
                    .text_color(if focused { c.accent } else { c.text_muted })
                    .child(icons::TERMINAL),
            )
            .child(div().font_weight(FontWeight::SEMIBOLD).child("Terminal"))
            .child(div().flex_1().min_w_0().truncate().text_color(c.text_muted).child(location.unwrap_or_default()))
            .child(div().flex_none().text_size(t.metrics.text_xs).text_color(c.text_faint).child(badge))
            .when(running, |bar| {
                bar.child(tool("stop-command", icons::STOP, format!("Stop · {}", keys::label("ctrl-c")).into()).on_click(cx.listener(
                    |this, _, window, cx| {
                        this.stop(cx);
                        window.focus(&this.input.focus_handle(cx), cx);
                    },
                )))
            })
            .when(has_output, |bar| {
                bar.child(
                    tool("copy-output", if self.copied { icons::CHECK } else { icons::COPY }, if self.copied { "Copied".into() } else { "Copy transcript".into() })
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(shell) = this.active.and_then(|id| this.shells.get(&id)) {
                                cx.write_to_clipboard(ClipboardItem::new_string(shell.session.transcript()));
                                this.copied = true;
                                cx.notify();
                            }
                        })),
                )
                .child(tool("clear-output", icons::TRASH, format!("Clear output · {}", keys::label("ctrl-l")).into()).on_click(cx.listener(
                    |this, _, window, cx| {
                        this.clear_output(cx);
                        window.focus(&this.input.focus_handle(cx), cx);
                    },
                )))
            })
            .when(process && ended, |bar| {
                bar.child(tool("end-session", icons::CLOSE, "End session: stop its processes and start over".into()).on_click(cx.listener(
                    |this, _, window, cx| {
                        this.end_session(cx);
                        window.focus(&this.input.focus_handle(cx), cx);
                    },
                )))
            })
            .child(tool("hide-terminal", icons::CARET_DOWN, format!("Hide terminal · {}", keys::label("escape")).into()).on_click(
                cx.listener(|_, _, _, cx| cx.emit(Collapse)),
            ));
        let panel = div()
            .id("terminal-panel")
            .role(Role::Group)
            .aria_label("Terminal")
            .size_full()
            .flex()
            .flex_col()
            .px(px(mlc_ui_kit::panel::INSET))
            .pb(px(8.))
            .bg(c.background)
            .rounded(t.metrics.radius)
            .text_color(c.text)
            .text_size(t.metrics.text_sm)
            .font_family(t.fonts.ui.clone())
            .on_click(cx.listener(|this, _, window, cx| window.focus(&this.input.focus_handle(cx), cx)))
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                let key = ev.keystroke.key.as_str();
                let m = ev.keystroke.modifiers;
                let ctrl_only = m.control && !m.shift && !m.alt && !m.platform;
                if key == "escape" {
                    // Hiding the drawer keeps the draft and the running command.
                    cx.emit(Collapse);
                } else if this.input.read(cx).is_focused(window) {
                    // The single-line input leaves Up / Down and these Ctrl keys unbound.
                    match key {
                        "up" | "down" if !m.modified() => this.recall(key == "up", cx),
                        "l" if ctrl_only => this.clear_output(cx),
                        "c" if ctrl_only && this.running() => this.stop(cx),
                        _ => return,
                    }
                } else {
                    return;
                }
                cx.stop_propagation();
            }))
            .child(header);
        let Some(shell) = shell else {
            // The input is not mounted: keep Escape reachable through the
            // handle `show` focuses.
            return panel.track_focus(&self.input.focus_handle(cx)).child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .text_color(c.text_muted)
                    .child("The terminal needs a project.")
                    .child(mlc_ui_kit::Button::subtle("terminal-add-project", "Add project").size(ButtonSize::Sm).on_click(|_, _, cx| {
                        cx.stop_propagation();
                        mlc_ui_nav::open_dialog(mlc_ui_nav::DialogRequest::NewCategory, cx)
                    })),
            );
        };
        let rows = shell.session.rows();
        let widest = self.widest.and_then(|(_, _, widest)| widest);
        let output = div().flex_1().min_h_0().min_w_0().font_family(t.fonts.mono.clone()).child(
            uniform_list("terminal-output", rows, cx.processor(|this, range: std::ops::Range<usize>, _, cx| range.map(|ix| this.render_row(ix, cx)).collect::<Vec<_>>()))
                .track_scroll(&self.list)
                .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
                .with_width_from_item(widest)
                .size_full(),
        );
        let command = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.))
            .h(t.metrics.control_height())
            .border_t_1()
            .border_color(c.border)
            .child(div().font_family(icons::FONT).text_color(if running { c.text_faint } else { c.accent }).child(icons::CHEVRON_RIGHT))
            .child(div().flex_1().min_w_0().child(self.input.clone()));
        panel.child(output).child(command)
    }
}

/// Drag payload of the drawer's resize handle.
struct Resize;
impl Render for Resize {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement { div() }
}

/// Drawer height for a window `window` px tall, given the preferred height.
pub(super) fn drawer_height(window: f32, preferred: f32) -> f32 {
    // Keep space for the title, status, composer and the dock's minimum height.
    preferred.clamp(132., (window - 448.).clamp(132., window.max(264.) * 0.55))
}

impl MalachiteRoot {
    /// Show the drawer (optionally in `target` = project + folder) and focus it.
    pub(super) fn open_terminal(&mut self, target: Option<(CategoryId, String)>, w: &mut Window, cx: &mut Context<Self>) {
        self.terminal_visible = true;
        self.terminal.update(cx, |terminal, cx| terminal.show(target, w, cx));
        cx.notify();
    }

    /// Hide the drawer (focus returns to the dock) or show it.
    pub(super) fn toggle_terminal(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.terminal_visible {
            self.terminal_visible = false;
            self.dock.update(cx, |dock, cx| dock.focus_active(w, cx));
            cx.notify();
        } else {
            self.open_terminal(None, w, cx);
        }
    }

    pub(super) fn terminal_drawer(&self, w: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let height = drawer_height(f32::from(w.viewport_size().height), self.terminal_height);
        let accent = cx.theme().colors.accent;
        div()
            .w_full()
            .flex_none()
            .h(px(height))
            .flex()
            .flex_col()
            .px(px(6.))
            // The content's bounds anchor keyboard-opened menus (`keyboard_anchor`).
            .on_children_prepainted({
                let drawer = self.anchors.drawer.clone();
                move |bounds, _, _| drawer.set(bounds.last().copied())
            })
            .on_drag_move(cx.listener(|this, ev: &DragMoveEvent<Resize>, w, cx| {
                this.terminal_height =
                    drawer_height(f32::from(w.viewport_size().height), f32::from(ev.bounds.bottom() - ev.event.position.y));
                cx.notify();
            }))
            .child(
                div()
                    .id("shell-resize")
                    .flex_none()
                    .w_full()
                    .h(px(6.))
                    .cursor_row_resize()
                    .hover(move |s| s.bg(accent.opacity(0.45)))
                    .on_drag(Resize, |_, _, _, cx| cx.new(|_| Resize)),
            )
            .child(div().flex_1().min_h_0().child(self.terminal.clone()))
    }
}

#[cfg(test)]
mod tests;
