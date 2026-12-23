//! A live shell: a program on a pseudoconsole (ConPTY on Windows, a pty elsewhere) and the screen it draws.
//!
//! `alacritty_terminal` does both: its thread reads what the program writes into a [`Term`] (the grid, the scrollback,
//! colours, modes) and says when there is something new; the widget draws the grid ([`super::screen`]) and sends keys
//! ([`super::wire`]). Dropping a [`Pty`] closes the pseudoconsole, and the system ends what is attached to it.
use std::borrow::Cow;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{Config, Osc52};
use alacritty_terminal::tty;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};

/// Lines kept above the screen.
const SCROLLBACK: usize = 5000;

/// The Bash of Git for Windows, next to the `git` on the search path, else PowerShell.
#[cfg(windows)]
pub(super) fn default_shell() -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .filter(|dir| dir.join("git.exe").is_file())
        .find_map(|dir| dir.ancestors().take(3).map(|d| d.join("bin").join("bash.exe")).find(|bash| bash.is_file()))
        .unwrap_or_else(|| PathBuf::from("powershell.exe"))
}

/// `$SHELL` when it is an absolute path that exists, else `/bin/zsh`. A test never runs the person's own shell setup.
#[cfg(not(windows))]
pub(super) fn default_shell() -> PathBuf {
    if cfg!(test) {
        return PathBuf::from("/bin/sh");
    }
    std::env::var_os("SHELL")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.exists())
        .unwrap_or_else(|| PathBuf::from("/bin/zsh"))
}

/// The program's arguments and what it needs in its environment.
fn launch(shell: &Path) -> (Vec<String>, HashMap<String, String>) {
    let mut env: HashMap<String, String> =
        [("TERM", "xterm-256color"), ("COLORTERM", "truecolor"), ("TERM_PROGRAM", "malachite")].map(|(k, v)| (k.into(), v.into())).into();
    if !cfg!(windows) {
        return (vec!["-l".into()], env);
    }
    if shell.file_stem().is_some_and(|n| n.eq_ignore_ascii_case("bash")) {
        // Its profile would go to the home folder otherwise.
        env.insert("CHERE_INVOKING".into(), "1".into());
        return match startup_file() {
            Ok(file) => (vec!["--rcfile".into(), file.display().to_string().replace('\\', "/"), "-i".into()], env),
            Err(e) => {
                tracing::warn!("terminal: no startup file for bash: {e}");
                (vec!["--login".into(), "-i".into()], env)
            }
        };
    }
    (vec!["-NoLogo".into()], env)
}

/// What Git Bash reads at its start (`bashrc.sh`), written where the app keeps its files.
fn startup_file() -> io::Result<PathBuf> {
    let file = mlc_protocol::paths::ui_dir().join("terminal.bashrc");
    let text = include_str!("bashrc.sh").replace("\r\n", "\n");
    if std::fs::read_to_string(&file).ok().as_deref() != Some(&text) {
        std::fs::create_dir_all(mlc_protocol::paths::ui_dir())?;
        std::fs::write(&file, text)?;
    }
    Ok(file)
}

/// Rows and columns, and the size of a cell in pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Size {
    pub lines: usize,
    pub columns: usize,
    pub cell: (u16, u16),
}

impl Size {
    /// A program (and ConPTY) cannot draw on less than this.
    pub fn new(lines: usize, columns: usize, cell: (u16, u16)) -> Self { Self { lines: lines.clamp(2, 1000), columns: columns.clamp(8, 1000), cell } }

    fn window(self) -> WindowSize {
        WindowSize { num_lines: self.lines as u16, num_cols: self.columns as u16, cell_width: self.cell.0, cell_height: self.cell.1 }
    }
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize { self.lines }
    fn screen_lines(&self) -> usize { self.lines }
    fn columns(&self) -> usize { self.columns }
}

/// Passes what the screen and its program say on to the widget.
#[derive(Clone)]
pub(super) struct Proxy(UnboundedSender<Event>);

impl EventListener for Proxy {
    fn send_event(&self, event: Event) { let _ = self.0.unbounded_send(event); }
}

pub(super) type Screen = Term<Proxy>;

pub(super) struct Pty {
    pub pid: u32,
    term: Arc<FairMutex<Screen>>,
    tx: EventLoopSender,
    size: Size,
}

impl Pty {
    /// Start `shell` in `cwd`. Takes tens of milliseconds: not for the main thread.
    pub fn spawn(shell: &Path, cwd: &Path, size: Size, tags: Vec<(String, String)>) -> io::Result<(Self, UnboundedReceiver<Event>)> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let (args, mut env) = launch(shell);
        env.extend(tags);
        let options = tty::Options {
            shell: Some(tty::Shell::new(shell.display().to_string(), args)),
            working_directory: Some(cwd.to_path_buf()),
            drain_on_exit: true,
            env,
            #[cfg(windows)]
            escape_args: true,
        };
        let pty = tty::new(&options, size.window(), id)?;
        #[cfg(windows)]
        let pid = pty.child_watcher().pid().map_or(0, |pid| pid.get());
        #[cfg(not(windows))]
        let pid = pty.child().id();
        let (tx, events) = unbounded();
        let proxy = Proxy(tx);
        // A program neither reads nor writes the clipboard: what is in it is the person's.
        let config = Config { scrolling_history: SCROLLBACK, osc52: Osc52::Disabled, ..Default::default() };
        let term = Arc::new(FairMutex::new(Term::new(config, &size, proxy.clone())));
        let reader = EventLoop::new(term.clone(), proxy, pty, true, false)?;
        let tx = reader.channel();
        reader.spawn();
        Ok((Self { pid, term, tx, size }, events))
    }

    pub fn send(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        let bytes = bytes.into();
        if !bytes.is_empty() {
            let _ = self.tx.send(Msg::Input(bytes));
        }
    }

    #[cfg(test)]
    pub fn size(&self) -> Size { self.size }

    pub fn window(&self) -> WindowSize { self.size.window() }

    pub fn resize(&mut self, size: Size) {
        if self.size != size {
            self.size = size;
            self.term.lock().resize(size);
            let _ = self.tx.send(Msg::Resize(size.window()));
        }
    }

    pub fn screen(&self) -> impl std::ops::DerefMut<Target = Screen> + '_ { self.term.lock() }

    /// Everything that is there, the lines above the screen included.
    pub fn text(&self) -> String {
        let screen = self.screen();
        let start = alacritty_terminal::index::Point::new(screen.topmost_line(), alacritty_terminal::index::Column(0));
        let end = alacritty_terminal::index::Point::new(screen.bottommost_line(), screen.last_column());
        screen.bounds_to_string(start, end).trim_end().to_owned()
    }
}

/// The folder a process is in. A shell other than our Bash does not say it.
#[cfg(target_os = "linux")]
pub(super) fn folder_of(pid: u32) -> Option<PathBuf> { std::fs::read_link(format!("/proc/{pid}/cwd")).ok() }

#[cfg(target_os = "macos")]
pub(super) fn folder_of(pid: u32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;
    let mut info = std::mem::MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    // SAFETY: the kernel writes at most `size` bytes into `info`, for which all zeroes is a value too.
    let info = unsafe {
        if libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDVNODEPATHINFO, 0, info.as_mut_ptr().cast(), size) != size {
            return None;
        }
        info.assume_init()
    };
    let path: Vec<u8> = info.pvi_cdir.vip_path.iter().flatten().map(|c| *c as u8).take_while(|c| *c != 0).collect();
    (!path.is_empty()).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(&path)))
}

#[cfg(windows)]
pub(super) fn folder_of(_: u32) -> Option<PathBuf> { None }

impl Drop for Pty {
    fn drop(&mut self) { let _ = self.tx.send(Msg::Shutdown); }
}
