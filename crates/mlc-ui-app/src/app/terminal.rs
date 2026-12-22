//! The terminal widget (kind `terminal`): a dock tab like any other, with several instances.
//! Each instance has a session per project (folder, draft, transcript, history) and either
//! follows the selected project or is pinned to one (`{"category": id}`). The backend depends
//! on the data source (G9):
//! * mock → the simulated shell ([`shell`]) over the project's files as the
//!   store lists them; nothing reaches the host OS.
//! * daemon → real commands, one line at a time ([`runner`]): `$SHELL -lc`,
//!   starting in the project root, `cd` tracked per session, each command in
//!   its own process group, tagged for and registered with sub-zero (Bounded,
//!   30 minutes). Stop sends SIGINT → SIGTERM → SIGKILL to the group; ending a
//!   session (its project removed, "End session", its tab closed or the app
//!   quitting) kills what is left and sends `ReleaseOwner`. No PTY.
//!   Sessions owned by an app process that died without ending them are
//!   released once, when a terminal first sees the daemon connected.
//!
//! The project root is touched only when the user acts: a submitted command
//! checks its folder first and is refused (the line stays in the input) when
//! the folder is missing or not readable. A command is never moved to another
//! folder. Following the selection, rendering and restoring never touch the file system.
//!
//! Lifetime: the kind is `keep_alive`, so the dock keeps a hidden terminal tab's widget (and
//! the commands it runs); the widget is released when its tab closes or the layout is replaced,
//! and that ends its sessions. What is saved with the layout is in [`state`]; the tab-strip
//! controls are in [`toolbar`].
//!
//! Entry points (wired from `app.rs`):
//! * [`register`] / [`kind_traits`] — the widget kind.
//! * [`Terminal::show`] — `MalachiteRoot::open_terminal(target)` calls it: `target` is a
//!   project and folder to `cd` into (from the files widget / "Open terminal" menu rows),
//!   `None` keeps the current session; it focuses the command input.
//! * [`Terminal::shutdown`] — `MalachiteRoot::shutdown` (app quit) calls it.
//! * `MalachiteRoot::{open_terminal, new_terminal, toggle_terminal}` below.
mod runner;
mod session;
mod shell;
mod state;
mod toolbar;

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures::StreamExt as _;
use gpui::{
    AnyElement, AnyView, App, Entity, FocusHandle, Focusable, KeyDownEvent, ListHorizontalSizingBehavior, Role, SharedString, Subscription,
    Task, UniformListScrollHandle, Window, div, prelude::*, px, uniform_list,
};
use mlc_protocol::files::FileEntry;
use mlc_protocol::subzero::{LifetimeKind, ProcInfo, ProcOwner, ProcState, SzRequest, SzResponse};
use mlc_protocol::{CategoryId, ChangesetId, Request, Response};
use mlc_ui_chat::effective_category;
use mlc_ui_kit::{ButtonSize, InputEvent, TextInput, UniformListScrollExt as _, icons};
use mlc_ui_state::{AppStore, DataSource, StoreState};
use mlc_ui_theme::{ActiveTheme as _, keys};
use mlc_ui_workspace::{AnyWidget, Direction, KindTraits, PaneId, TabId, Widget, WidgetRegistry};
use serde_json::{Value, json};

use super::{MalachiteRoot, ToggleTerminal};
use session::{Kind, Session};

/// The widget kind.
pub(super) const KIND: &str = "terminal";

/// Dock facts of the kind: it needs room for a few rows and an input, and its hidden tabs stay
/// alive (a discarded terminal would kill the command it runs).
pub(super) fn kind_traits() -> KindTraits {
    KindTraits { min_size: Some((220., 96.)), tool: true, keep_alive: true, keywords: "shell console command line".into(), ..Default::default() }
}

pub(super) fn register(cx: &mut App) {
    cx.default_global::<WidgetRegistry>().register(KIND, "Terminal", |state, _window, cx| {
        let store = AppStore::global(cx);
        AnyWidget::new(cx.new(|cx| Terminal::from_state(store, &state, cx)))
    });
}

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
    /// Pinned to one project (`{"category": id}`); `None` follows the selection.
    pinned: Option<CategoryId>,
    /// Projects with a session, most recently used first (the order they are saved in).
    recent: Vec<CategoryId>,
    /// Saved sessions of projects not visited yet; each is used when its session is created
    /// and kept in the saved state until then.
    saved: Vec<state::Saved>,
    /// Tab-strip controls (stop, copy, clear, end session, folder).
    toolbar: Entity<toolbar::TerminalToolbar>,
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
    #[cfg(test)]
    pub(super) fn new(store: Entity<AppStore>, cx: &mut Context<Self>) -> Self { Self::from_state(store, &Value::Null, cx) }

    /// A terminal from its saved state (`null` for a fresh one).
    pub(super) fn from_state(store: Entity<AppStore>, saved: &Value, cx: &mut Context<Self>) -> Self {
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
        let restored = state::parse(saved, matches!(mode, Mode::Process { .. }));
        let owner = cx.entity();
        let toolbar = cx.new(|cx| toolbar::TerminalToolbar::new(&owner, cx));
        let mut terminal = Terminal {
            store,
            mode,
            pinned: restored.pinned,
            recent: Vec::new(),
            saved: restored.sessions,
            toolbar,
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

    /// The terminal was opened or focused: `cd` into `target` (project, project-relative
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
            // A pinned project that was removed turns the terminal into a follower.
            if self.pinned.is_some_and(|id| state.category(id).is_none()) && !state.categories.is_empty() {
                self.pinned = None;
            }
            let current = effective_category(state, self.pinned);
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
        if let Some(id) = next {
            self.touch(id);
        }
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
        let project = self.project.clone();
        let process = matches!(self.mode, Mode::Process { .. });
        let saved = if self.shells.contains_key(&id) { None } else { self.saved.iter().position(|s| s.category == Some(id)).map(|ix| self.saved.remove(ix)) };
        self.shells.entry(id).or_insert_with(|| {
            let mut shell = Shell::default();
            if process {
                shell.session.cwd = root.display().to_string();
            }
            if let Some(saved) = saved {
                restore(&mut shell, saved, process, &root, &project);
            }
            shell
        })
    }

    /// `id` is now the most recently used session.
    fn touch(&mut self, id: CategoryId) {
        self.recent.retain(|r| *r != id);
        self.recent.insert(0, id);
    }

    /// The sessions as saved: live ones (most recently used first), then saved ones not visited yet.
    fn saved_sessions(&self, cx: &App) -> Vec<state::Saved> {
        let active_draft = self.active.map(|id| (id, self.input.read(cx).text().to_owned()));
        let live = self.recent.iter().filter_map(|id| {
            let shell = self.shells.get(id)?;
            let draft = match &active_draft {
                Some((active, text)) if active == id => text.clone(),
                _ => shell.session.draft.clone(),
            };
            Some(state::Saved {
                category: Some(*id),
                cwd: shell.session.cwd.clone(),
                history: shell.session.history_entries().cloned().collect(),
                draft,
            })
        });
        live.chain(self.saved.iter().cloned()).take(state::MAX_SESSIONS).collect()
    }

    /// What the tab strip shows for the shown session's folder.
    fn location(&self) -> Option<String> {
        let shell = self.active.and_then(|id| self.shells.get(&id))?;
        Some(match self.mode {
            Mode::Simulated if shell.session.cwd.is_empty() => self.project.clone(),
            Mode::Simulated => format!("{}/{}", self.project, shell.session.cwd),
            Mode::Process { .. } => display_dir(&shell.session.cwd, &self.root, &self.project),
        })
    }

    /// The mode's badge: "Simulated" on the mock, else the shell's file name.
    fn badge(&self) -> SharedString {
        match &self.mode {
            Mode::Simulated => "Simulated".into(),
            Mode::Process { shell } => shell.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default().into(),
        }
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

/// Commands the terminal answers itself in process mode.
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

/// Apply a saved session to a new one: its history and draft, and its folder (process mode: used
/// as saved, probed only when a command is submitted; simulated: entered once the listing arrives).
fn restore(shell: &mut Shell, saved: state::Saved, process: bool, root: &Path, project: &str) {
    let worth = !saved.cwd.is_empty() || !saved.history.is_empty() || !saved.draft.is_empty();
    shell.session.load_history(saved.history);
    shell.session.draft = saved.draft;
    let place = if process {
        if !saved.cwd.is_empty() {
            shell.session.cwd = saved.cwd;
        }
        display_dir(&shell.session.cwd, root, project)
    } else {
        let place = if saved.cwd.is_empty() { project.to_owned() } else { format!("{project}/{}", saved.cwd) };
        if !saved.cwd.is_empty() {
            shell.pending_folder = Some(saved.cwd);
        }
        place
    };
    if worth {
        // The scrollback is not saved: say so instead of showing an empty terminal.
        shell.session.push(Kind::Note, &format!("Restored in {place}"));
    }
}

impl Focusable for Terminal {
    fn focus_handle(&self, cx: &App) -> FocusHandle { self.input.focus_handle(cx) }
}

impl Widget for Terminal {
    fn kind(&self) -> SharedString { KIND.into() }

    /// `Terminal`, with the project's name when pinned. The folder is in the toolbar, which is
    /// reactive (the dock reads titles only when it renders).
    fn title(&self, cx: &App) -> SharedString {
        match self.pinned.and_then(|id| self.store.read(cx).category(id)) {
            Some(project) => format!("Terminal · {}", project.name).into(),
            None => "Terminal".into(),
        }
    }

    fn icon(&self, _: &App) -> Option<SharedString> { Some(icons::TERMINAL.into()) }

    fn save_state(&self, cx: &App) -> Value { state::encode(self.pinned, &self.saved_sessions(cx)) }

    fn focus_handle(&self, cx: &App) -> Option<FocusHandle> { Some(self.input.focus_handle(cx)) }

    fn toolbar(&self) -> Option<AnyView> { Some(self.toolbar.clone().into()) }
}

impl Render for Terminal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let c = &t.colors;
        if let Some(id) = self.active
            && let Some(shell) = self.shells.get(&id)
            && self.widest.is_none_or(|(i, revision, _)| (i, revision) != (id, shell.session.revision))
        {
            self.widest = Some((id, shell.session.revision, shell.session.widest_row()));
        }
        let shell = self.active.and_then(|id| self.shells.get(&id));
        let running = shell.is_some_and(Shell::running);
        let panel = div()
            .id("terminal-panel")
            .role(Role::Group)
            .aria_label("Terminal")
            .size_full()
            .flex()
            .flex_col()
            .px(px(mlc_ui_kit::panel::INSET))
            .py(px(4.))
            .bg(c.background)
            .text_color(c.text)
            .text_size(t.metrics.text_sm)
            .font_family(t.fonts.ui.clone())
            .on_click(cx.listener(|this, _, window, cx| window.focus(&this.input.focus_handle(cx), cx)))
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                let key = ev.keystroke.key.as_str();
                let m = ev.keystroke.modifiers;
                let ctrl_only = m.control && !m.shift && !m.alt && !m.platform;
                if !this.input.read(cx).is_focused(window) {
                    return;
                }
                // The single-line input leaves Up / Down and these Ctrl keys unbound.
                match key {
                    // Escape clears the unsent line; with none, focus goes back to the pane it came from.
                    "escape" if !m.modified() => {
                        if this.input.read(cx).is_empty() {
                            window.dispatch_action(Box::new(ToggleTerminal), cx);
                        } else {
                            this.input.update(cx, |input, cx| input.clear(cx));
                        }
                    }
                    "up" | "down" if !m.modified() => this.recall(key == "up", cx),
                    "l" if ctrl_only => this.clear_output(cx),
                    "c" if ctrl_only && this.running() => this.stop(cx),
                    _ => return,
                }
                cx.stop_propagation();
            }));
        let Some(shell) = shell else {
            // The input is not mounted: keep Escape and focus reachable through its handle.
            return panel.track_focus(&self.input.focus_handle(cx)).child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .h(px(40.))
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
                .guard_scroll(&self.list)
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

/// A terminal widget with its tab, in the order the dock lists them.
struct TerminalTab {
    id: TabId,
    /// The project it is pinned to (`None`: follows the selection).
    pinned: Option<CategoryId>,
}

impl MalachiteRoot {
    /// Every terminal tab (shown, hidden or not built yet), in dock order.
    fn terminal_tabs(&self, cx: &App) -> Vec<TerminalTab> {
        let dock = self.dock.read(cx);
        dock.tabs()
            .into_iter()
            .filter(|t| t.kind_str() == KIND)
            .map(|t| TerminalTab { id: t.id(), pinned: t.save_state(cx).get("category").and_then(Value::as_str).and_then(|s| s.parse().ok()) })
            .collect()
    }

    /// Whether a terminal tab exists.
    pub(super) fn has_terminal(&self, cx: &App) -> bool { self.dock.read(cx).find_tab_by_kind(KIND).is_some() }

    /// The terminal whose input has focus, if any.
    fn focused_terminal(&self, window: &Window, cx: &App) -> Option<Entity<Terminal>> {
        self.dock
            .read(cx)
            .widgets()
            .into_iter()
            .filter_map(|w| w.downcast::<Terminal>())
            .find(|t| t.read(cx).input.focus_handle(cx).contains_focused(window, cx))
    }

    pub(super) fn terminal_has_focus(&self, window: &Window, cx: &App) -> bool { self.focused_terminal(window, cx).is_some() }

    /// The tab a request for `project` should reuse: one pinned to it, or one that follows the
    /// selection when `project` is the selected one; with no project, the last used terminal.
    fn terminal_tab_for(&self, project: Option<CategoryId>, cx: &App) -> Option<TabId> {
        let tabs = self.terminal_tabs(cx);
        match project {
            Some(id) => tabs.iter().find(|t| t.pinned == Some(id)).or_else(|| {
                let selected = effective_category(self.store.read(cx), None);
                tabs.iter().find(|t| t.pinned.is_none() && selected == Some(id))
            }),
            None => self.last_terminal.and_then(|last| tabs.iter().find(|t| t.id == last)).or(tabs.first()),
        }
        .map(|t| t.id)
    }

    /// Remember the pane to go back to when the terminal takes focus.
    fn remember_return_pane(&mut self, window: &Window, cx: &App) {
        if !self.terminal_has_focus(window, cx) {
            self.terminal_return = Some(self.dock.read(cx).active_pane());
        }
    }

    /// A new terminal in the chat's pane's lower part (a tab of that pane when a split would
    /// not fit), focused.
    fn spawn_terminal(&mut self, state: Value, w: &mut Window, cx: &mut Context<Self>) -> Option<(TabId, Entity<Terminal>)> {
        let widget = WidgetRegistry::build(KIND, state, w, cx);
        let pane: Option<PaneId> = self.content_pane(cx);
        self.dock.update(cx, |dock, cx| dock.add_widget_placed(widget.clone(), pane, Some(Direction::Down), w, cx));
        let id = self.dock.read(cx).tabs().into_iter().find(|t| t.entity_id() == Some(widget.entity_id())).map(|t| t.id())?;
        Some((id, widget.downcast::<Terminal>()?))
    }

    /// Show a terminal and focus it: `target` = project and folder to open (the project's own
    /// terminal, else one following the selection, else a new one pinned to it); `None` = the
    /// last used terminal, else a new one that follows the selection.
    pub(super) fn open_terminal(&mut self, target: Option<(CategoryId, String)>, w: &mut Window, cx: &mut Context<Self>) {
        self.remember_return_pane(w, cx);
        let project = target.as_ref().map(|(id, _)| *id);
        let found = match self.terminal_tab_for(project, cx) {
            Some(tab) => {
                self.dock.update(cx, |dock, cx| dock.activate_tab(tab, w, cx));
                self.dock.read(cx).tab(tab).and_then(|t| t.widget()).and_then(|widget| widget.downcast::<Terminal>()).map(|t| (tab, t))
            }
            None => self.spawn_terminal(project.map_or(Value::Null, |id| json!({ "category": id.to_string() })), w, cx),
        };
        if let Some((tab, terminal)) = found {
            self.last_terminal = Some(tab);
            terminal.update(cx, |terminal, cx| terminal.show(target, w, cx));
        }
        cx.notify();
    }

    /// "Open terminal" in `category`, in `folder` (project relative; `""` = the root).
    pub fn open_terminal_in(&mut self, category: CategoryId, folder: String, w: &mut Window, cx: &mut Context<Self>) {
        self.open_terminal(Some((category, folder)), w, cx);
    }

    /// "New terminal": another instance, following the selection (`NewTerminal`).
    pub fn new_terminal(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.remember_return_pane(w, cx);
        if let Some((tab, terminal)) = self.spawn_terminal(Value::Null, w, cx) {
            self.last_terminal = Some(tab);
            terminal.update(cx, |terminal, cx| terminal.show(None, w, cx));
        }
        cx.notify();
    }

    /// `ToggleTerminal`: no terminal opens one; focus elsewhere goes to the last used one; focus
    /// inside one goes back to the pane it came from. Nothing is ever closed or hidden.
    pub(super) fn toggle_terminal(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.terminal_has_focus(w, cx) {
            self.focus_previous_pane(w, cx);
        } else {
            self.open_terminal(None, w, cx);
        }
    }

    /// Focus the pane the terminal was reached from, else the chat's, else any other one.
    fn focus_previous_pane(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let dock = self.dock.read(cx);
        let here = dock.active_pane();
        let panes = dock.layout().pane_ids();
        let target = self
            .terminal_return
            .filter(|p| *p != here && panes.contains(p))
            .or_else(|| self.content_pane(cx).filter(|p| *p != here))
            .or_else(|| panes.iter().copied().find(|p| *p != here));
        if let Some(pane) = target {
            self.dock.update(cx, |dock, cx| dock.focus_pane(pane, w, cx));
        }
    }

    /// App quit: end every terminal's commands and release their sub-zero owners.
    pub(super) fn end_terminals(&mut self, cx: &mut Context<Self>) {
        let terminals: Vec<Entity<Terminal>> = self.dock.read(cx).widgets().into_iter().filter_map(|w| w.downcast::<Terminal>()).collect();
        for terminal in terminals {
            terminal.update(cx, |t, cx| t.shutdown(cx));
        }
    }
}

#[cfg(test)]
mod tests;
