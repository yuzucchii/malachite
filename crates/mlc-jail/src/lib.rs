#![cfg(target_os = "linux")]
//! The sandbox around everything an agent runs on Linux: the commands of the policy, `claude`, the ADK runner, the
//! programs of `delegate`, the readers of untrusted files. What `sandbox-exec` with its profiles does on macOS, a
//! [`Jail`] does here, with four parts of the kernel:
//!
//! * **bubblewrap** (`bwrap`) builds namespaces without root. *Mounts*: the whole machine read-only, the agent's folders
//!   writable, secrets covered ([`mod@plan`]). *Processes*: an agent sees and signals its own only, and all of them end with
//!   the command. *Network*: without the permission there is only an empty `localhost`.
//! * **seccomp** ([`mod@seccomp`]) shuts the calls with which a program could undo that or go around it.
//! * **Landlock** keeps it from the *abstract* Unix sockets of the machine. They have no file that a mount could cover, and a
//!   program with network shares them with everybody.
//! * **`no_new_privs`** and an empty set of capabilities: `sudo` and other setuid programs gain nothing.
//!
//! There is no weaker mode. Where a part is missing, [`Jail::command`] and [`ready`] answer with one sentence for the
//! owner and nothing is started. [`prove`] tries the sandbox from inside; the daemon does so before the first agent.

mod host;
mod plan;
mod probe;
mod seccomp;

pub use host::is_wsl;
pub use plan::INSIDE;
pub use probe::{probe_main, prove, PROBE_FLAG};

use std::ffi::{OsStr, OsString};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

/// Why nothing may start here: one sentence for the owner, with what to do about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.0) }
}

impl std::error::Error for Refused {}

impl From<Refused> for std::io::Error {
    fn from(r: Refused) -> Self { std::io::Error::other(r.0) }
}

/// What one program may do. Everything not named here is readable and not writable.
///
/// Later fields win over earlier ones, whatever the order of the paths: [`Jail::hide`] beats all but
/// [`Jail::reveal`].
#[derive(Clone, Debug)]
pub struct Jail {
    /// The working folder.
    pub cwd: PathBuf,
    /// The network of this machine. Without it: none, and a `localhost` of its own.
    pub network: bool,
    /// May it start other programs?
    pub fork: bool,
    /// Shown as `/tmp` and `/var/tmp`, and writable at its own path too. Without it both are empty and read-only.
    pub tmp: Option<PathBuf>,
    /// Writable folders (made when missing) and files.
    pub write: Vec<PathBuf>,
    /// Stays readable where a place is otherwise not shown: a folder on a drive of Windows, a file in `/tmp`.
    pub read: Vec<PathBuf>,
    /// Never writable, even inside a writable folder.
    pub freeze: Vec<PathBuf>,
    /// Working copies: their `.git/hooks` are frozen.
    pub git: Vec<PathBuf>,
    /// Folders of which only a part is shown.
    pub folders: Vec<Folder>,
    /// Neither readable nor writable, existing or not.
    pub hide: Vec<PathBuf>,
    /// Single files inside hidden places that stay readable.
    pub reveal: Vec<PathBuf>,
    /// Single files shown at another place, or writable at their own. They win over every other rule. A program can write
    /// into such a file, not replace it by a rename.
    pub lent: Vec<Lent>,
    /// Folders in which Unix sockets can be used (the private temporary folder is one).
    pub sockets: Vec<PathBuf>,
    /// The Docker daemon for agents ([`agent_docker`]), shown as [`DOCKER_SOCKET`].
    pub docker: Option<PathBuf>,
    /// Rules left out, to see that the tests notice.
    #[cfg(test)]
    without: Vec<Rule>,
}

/// One file of the machine for a program that needs it to do its work. It is left out while it does not exist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lent {
    /// Its place inside, in a folder that is there.
    pub at: PathBuf,
    pub from: PathBuf,
    pub write: bool,
}

/// A folder shown with a selection of its entries. New entries do not appear while the program runs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Folder {
    /// Its place inside.
    pub at: PathBuf,
    pub from: PathBuf,
    /// Writable entries. The others can be read.
    pub write: Vec<String>,
    /// Entries nobody inside can read. `x*` is every name that begins with `x`.
    pub hide: Vec<String>,
    /// The folder itself is writable, so files can be made and replaced by a rename in it, and every entry that is there now
    /// is hidden but for `write` (where `x*` works too).
    pub whole: bool,
}

/// The rules of the sandbox, one by one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum Rule {
    Writes,
    Hooks,
    Secrets,
    Run,
    Tmp,
    Drives,
    PathSockets,
    AbstractSockets,
    Processes,
    Network,
    Session,
    Ptrace,
    Mount,
    Namespaces,
    Bpf,
    Keyrings,
    IoUring,
    Tiocsti,
    SocketKinds,
}

/// Where the Docker socket of [`Jail::docker`] is found inside.
pub const DOCKER_SOCKET: &str = "/run/malachite-docker.sock";

/// The setting with the socket of a Docker daemon that agents may use.
pub const AGENT_DOCKER_ENV: &str = "MLC_AGENT_DOCKER";

/// Variables that name a way out: the message bus, the desktop, the Windows side, the keys of `ssh`, the owner's Docker. The
/// sockets behind them are out of reach anyway; without the names programs do not even try.
const NAMES_OF_WAYS_OUT: &[&str] = &[
    "DBUS_SESSION_BUS_ADDRESS", "DBUS_SYSTEM_BUS_ADDRESS", "XDG_RUNTIME_DIR", "DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET", "XAUTHORITY", "PULSE_SERVER",
    "WSL_INTEROP", "WSLENV", "SSH_AUTH_SOCK", "SSH_AGENT_PID", "GPG_AGENT_INFO", "DOCKER_HOST", "DOCKER_CONTEXT", "NOTIFY_SOCKET", "LISTEN_FDS", "LISTEN_PID",
    "TMUX", "STY", "SESSION_MANAGER",
];

impl Default for Jail {
    fn default() -> Self {
        Jail {
            cwd: "/".into(),
            network: false,
            fork: true,
            tmp: None,
            write: Vec::new(),
            read: Vec::new(),
            freeze: Vec::new(),
            git: Vec::new(),
            folders: Vec::new(),
            hide: Vec::new(),
            reveal: Vec::new(),
            lent: Vec::new(),
            sockets: Vec::new(),
            docker: None,
            #[cfg(test)]
            without: Vec::new(),
        }
    }
}

impl Jail {
    #[cfg(not(test))]
    pub(crate) fn keeps(&self, _: Rule) -> bool { true }
    #[cfg(test)]
    pub(crate) fn keeps(&self, r: Rule) -> bool { !self.without.contains(&r) }

    /// The command that runs `program` in this sandbox: add arguments, variables and pipes as to any other.
    ///
    /// It is the leader of a new session, and so of a new process group, whose number is its pid. So the caller must *not*
    /// call `process_group(0)`: a leader of a group cannot start a session. SIGKILL to the group ends all of it, whatever a
    /// program inside did to get away. A signal that is meant for the program itself goes through [`signal_inside`]: the
    /// process the caller sees is bubblewrap.
    ///
    /// Its working folder is [`Jail::cwd`]; `current_dir` of the result has no effect.
    ///
    /// Where the sandbox does not hold ([`ready`]) there is no command. That is asked here and not only by those who start
    /// agents, so that nobody can forget it.
    pub fn command(&self, program: impl AsRef<OsStr>) -> Result<Command, Refused> {
        ready()?;
        self.untried(program)
    }

    /// The same for the examination itself, which is what [`ready`] waits for.
    pub(crate) fn untried(&self, program: impl AsRef<OsStr>) -> Result<Command, Refused> {
        let bwrap = bwrap()?;
        let abi = host::landlock_abi();
        if abi < 6 {
            return Err(Refused(
                "Agents cannot run here: this Linux is too old to keep them away from the abstract sockets of other programs (Landlock version 6, Linux 6.12 or newer, is needed).".into(),
            ));
        }
        let mut args = Vec::new();
        let mut flag = |on: bool, f: &str| {
            if on {
                args.push(OsString::from(f));
            }
        };
        flag(true, "--unshare-user");
        flag(true, "--unshare-ipc");
        flag(true, "--unshare-uts");
        flag(true, "--unshare-cgroup-try");
        flag(self.keeps(Rule::Processes), "--unshare-pid");
        flag(!self.network && self.keeps(Rule::Network), "--unshare-net");
        args.extend(["--cap-drop".into(), "ALL".into()]);
        args.extend(plan::mounts(self, &plan::Machine::here())?);

        let filter = memfile("mlc-seccomp", &seccomp::filter(self.doors())).map_err(cannot)?;
        let mut bytes = Vec::new();
        for a in &args {
            bytes.extend_from_slice(a.as_bytes());
            bytes.push(0);
        }
        // In a file: the list is long, and `ps` would show the owner's folders to everybody.
        let list = memfile("mlc-mounts", &bytes).map_err(cannot)?;
        let domain = if self.keeps(Rule::AbstractSockets) { Some(landlock().map_err(cannot)?) } else { None };

        let mut cmd = Command::new(bwrap);
        cmd.arg("--args").arg(list.as_raw_fd().to_string());
        cmd.arg("--seccomp").arg(filter.as_raw_fd().to_string());
        cmd.arg("--").arg(program.as_ref());
        // The path of the owner's working folder may not exist inside, and bwrap has its own way to get there.
        cmd.current_dir("/");
        for name in NAMES_OF_WAYS_OUT {
            cmd.env_remove(name);
        }
        if self.docker.is_some() {
            cmd.env("DOCKER_HOST", format!("unix://{DOCKER_SOCKET}"));
        }
        let session = self.keeps(Rule::Session);
        // SAFETY: between fork and exec only plain system calls on numbers that were made before; the files live in the
        // closure, so as long as the command.
        unsafe {
            cmd.pre_exec(move || {
                let ok = |r: i64| if r < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) };
                if session {
                    ok(libc::setsid().into())?;
                } else {
                    ok(libc::setpgid(0, 0).into())?;
                }
                for fd in [list.as_raw_fd(), filter.as_raw_fd()] {
                    // A command can be spawned more than once, and the place in the file is shared.
                    ok(libc::lseek(fd, 0, libc::SEEK_SET))?;
                    ok(libc::fcntl(fd, libc::F_SETFD, 0).into())?;
                }
                ok(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0).into())?;
                if let Some(d) = &domain {
                    ok(libc::syscall(libc::SYS_landlock_restrict_self, d.as_raw_fd(), 0u32))?;
                }
                Ok(())
            });
        }
        Ok(cmd)
    }

    fn doors(&self) -> seccomp::Doors {
        seccomp::Doors {
            ptrace: self.keeps(Rule::Ptrace),
            mount: self.keeps(Rule::Mount),
            namespaces: self.keeps(Rule::Namespaces),
            bpf: self.keeps(Rule::Bpf),
            keyrings: self.keeps(Rule::Keyrings),
            io_uring: self.keeps(Rule::IoUring),
            tiocsti: self.keeps(Rule::Tiocsti),
            sockets: self.keeps(Rule::SocketKinds),
            fork: self.fork,
        }
    }
}

fn cannot(e: std::io::Error) -> Refused { Refused(format!("Agents cannot run here: the sandbox could not be prepared ({e}).")) }

/// A file in memory, closed on exec until the child says otherwise.
fn memfile(name: &str, bytes: &[u8]) -> std::io::Result<OwnedFd> {
    use std::io::Write;
    let name = std::ffi::CString::new(name)?;
    // SAFETY: a NUL-terminated name; the new descriptor belongs to nobody else.
    let fd = unsafe {
        let fd = libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        OwnedFd::from_raw_fd(fd)
    };
    let mut f = std::fs::File::from(fd);
    f.write_all(bytes)?;
    Ok(f.into())
}

/// A Landlock rule set with one rule: no abstract Unix socket that was made outside. It says nothing about files, because
/// a process with rules about files may not mount any more, and bubblewrap comes after it.
fn landlock() -> std::io::Result<OwnedFd> {
    const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1;
    let attr: [u64; 3] = [0, 0, SCOPE_ABSTRACT_UNIX_SOCKET];
    // SAFETY: `attr` has the size that is passed; the new descriptor (closed on exec) belongs to nobody else.
    unsafe {
        let fd = libc::syscall(libc::SYS_landlock_create_ruleset, attr.as_ptr(), std::mem::size_of_val(&attr), 0u32);
        if fd < 0 { Err(std::io::Error::last_os_error()) } else { Ok(OwnedFd::from_raw_fd(fd as RawFd)) }
    }
}

fn bwrap() -> Result<PathBuf, Refused> {
    let fixed = ["/usr/bin/bwrap", "/bin/bwrap", "/usr/local/bin/bwrap", "/run/current-system/sw/bin/bwrap"].map(PathBuf::from);
    let on_path = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).filter(|d| d.is_absolute()).map(|d| d.join("bwrap")).collect::<Vec<_>>());
    fixed
        .into_iter()
        .chain(on_path.unwrap_or_default())
        .find(|p| p.is_file())
        .ok_or_else(|| Refused("Agents cannot run here: the program `bwrap` that shuts them in is missing. Install the package `bubblewrap`, then start Malachite again.".into()))
}

/// Can agents run on this machine? A small program is really started in the sandbox and must not see a secret or write
/// outside. The answer "yes" is kept, and also a "no" of [`prove`]; any other "no" is asked again the next time.
pub fn ready() -> Result<(), Refused> {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    match &*state {
        Some(answer) => answer.clone(),
        None => {
            let answer = probe::try_shell();
            if answer.is_ok() {
                *state = Some(Ok(()));
            }
            answer
        }
    }
}

static STATE: Mutex<Option<Result<(), Refused>>> = Mutex::new(None);

/// Remember the answer of a whole examination. One that failed stays: what does not hold once is not trusted again before a
/// restart.
pub(crate) fn settle(answer: Result<(), Refused>) {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if !matches!(&*state, Some(Err(_))) {
        *state = Some(answer);
    }
}

/// The socket in [`AGENT_DOCKER_ENV`], when it is one that agents may get. Never the Docker of the machine: who can talk to
/// that is root here.
pub fn agent_docker() -> Option<PathBuf> {
    let p = std::env::var_os(AGENT_DOCKER_ENV).filter(|v| !v.is_empty()).map(PathBuf::from)?;
    agent_docker_at(&p).ok()
}

/// Is `p` a socket that agents may get as their Docker? Why not, in one sentence.
pub fn agent_docker_at(p: &Path) -> Result<PathBuf, Refused> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let refused = |why: &str| Err(Refused(format!("{AGENT_DOCKER_ENV}={} is not used: {why}.", p.display())));
    if !p.is_absolute() {
        return refused("it must be a full path");
    }
    let real = host::real(p);
    let Ok(meta) = std::fs::metadata(&real) else { return refused("there is no such socket") };
    if !meta.file_type().is_socket() {
        return refused("it is not a socket");
    }
    let of_the_machine = ["/run/docker.sock", "/var/run/docker.sock", "/run/podman/podman.sock"];
    let same = |other: &str| std::fs::metadata(other).is_ok_and(|m| (m.dev(), m.ino()) == (meta.dev(), meta.ino()));
    if of_the_machine.iter().any(|o| real == Path::new(o) || same(o)) {
        return refused("that is the Docker of the whole machine, which means root; agents need a separate, rootless one");
    }
    Ok(real)
}

/// Is this all that a sandbox said before it ended with 1? Then bubblewrap gave up while it built it, and the program was
/// never started: a file that was to be covered (a socket of another program) went away between the look and the mount.
/// Making the [`Jail::command`] anew looks again; [`TRIES`] times is enough even next to a program that does nothing but open and close sockets.
pub fn never_started(stderr: &str) -> bool { stderr.starts_with("bwrap: Can't ") && stderr.trim_end().lines().count() == 1 }

/// See [`never_started`].
pub const TRIES: usize = 40;

/// Send `signal` to the program inside the sandbox whose outer process (the one that [`Jail::command`] started) is
/// `outer`; with `all`, to everything inside. bubblewrap itself gets none: it would end at once, and its end is taken for
/// the end of the program. False when there is nobody.
pub fn signal_inside(outer: u32, signal: i32, all: bool) -> bool {
    let children = children_of_all();
    let of = |p: u32| children.iter().filter(move |(_, parent)| *parent == p).map(|(pid, _)| *pid);
    let Some(init) = of(outer).next() else { return false };
    let mut targets: Vec<u32> = of(init).take(if all { usize::MAX } else { 1 }).collect();
    let mut i = 0;
    while all && i < targets.len() {
        targets.extend(of(targets[i]));
        i += 1;
    }
    // SAFETY: plain system calls. The pids were read just now; pids are not reused that fast.
    targets.iter().filter(|p| unsafe { libc::kill(**p as i32, signal) } == 0).count() > 0
}

/// Has the program inside the sandbox of `outer` begun? `None`: it is still being built. `Some(false)`: all is over.
fn began(outer: u32) -> Option<bool> {
    let stat = |pid: u32| std::fs::read_to_string(format!("/proc/{pid}/stat")).ok();
    if stat(outer).is_none_or(|s| s.rsplit_once(") ").is_none_or(|(_, rest)| rest.starts_with(['Z', 'X']))) {
        return Some(false);
    }
    let children = children_of_all();
    let of = |p: u32| children.iter().find(move |(_, parent)| *parent == p).map(|(pid, _)| *pid);
    let program = of(of(outer)?)?;
    // Between fork and exec it still has the name of bubblewrap.
    stat(program)?.split_once('(').is_some_and(|(_, name)| !name.starts_with("bwrap)")).then_some(true)
}

/// Start the program of a [`Jail::command`] that will run for long, and wait until it really runs: `make` is asked again when
/// the sandbox [never started](never_started). Both the program and the first piece of what it said on a piped stderr, if it
/// has ended already.
pub async fn spawn<E: From<std::io::Error>>(mut make: impl FnMut() -> Result<tokio::process::Command, E>) -> Result<(tokio::process::Child, Vec<u8>), E> {
    use tokio::io::AsyncReadExt;
    let mut n = 0;
    loop {
        n += 1;
        let mut child = make()?.spawn()?;
        let Some(pid) = child.id() else { return Ok((child, Vec::new())) };
        while began(pid).is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(3)).await;
        }
        let mut said = Vec::new();
        if began(pid) == Some(false)
            && let Some(err) = &mut child.stderr
        {
            said.resize(4096, 0);
            let read = tokio::time::timeout(std::time::Duration::from_millis(200), err.read(&mut said)).await;
            said.truncate(read.ok().and_then(Result::ok).unwrap_or(0));
        }
        if n == TRIES || !never_started(&String::from_utf8_lossy(&said)) {
            return Ok((child, said));
        }
        let _ = child.wait().await;
    }
}

/// Is `p` on a drive of Windows? Those are closed to agents, but for the folders of their project and what the owner grants.
pub fn on_windows_drive(p: &Path) -> bool {
    if !is_wsl() {
        return false;
    }
    let p = host::real(p);
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    host::windows_drives(&mounts).iter().any(|d| p.starts_with(d))
}

/// `(pid, parent)` of every process, by pid.
fn children_of_all() -> Vec<(u32, u32)> {
    let mut v: Vec<(u32, u32)> = std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let pid: u32 = e.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(e.path().join("stat")).ok()?;
            // The name stands in brackets and may hold anything: what follows the last one counts.
            let parent = stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()?;
            Some((pid, parent))
        })
        .collect();
    v.sort_unstable();
    v
}

/// The login shell of the policy and the tests: output of `command` and whether it ended well.
pub(crate) fn output(mut cmd: Command) -> Result<std::process::Output, Refused> {
    cmd.stdin(Stdio::null()).output().map_err(cannot)
}
