//! Trying the sandbox from inside. That `bwrap` is installed and the kernel new enough says little: a security module, a
//! setting or an option of a container can still take a part away. So a program really goes in and tries what is forbidden.
//!
//! * [`try_shell`] is the quick look before anything is started: two files and `/bin/sh`.
//! * [`prove`] is the whole examination at the start of the daemon. The program that goes in is the daemon's own
//!   ([`probe_main`], behind [`PROBE_FLAG`]), because a shell cannot make bare system calls.
//!
//! The same examination runs in the tests, there also with each rule taken away, to see that it notices.

use crate::{host, output, seccomp, settle, Jail, Refused};
use std::ffi::{c_long, OsStr};
use std::io::Write;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Hidden first argument of `mlcd`: run [`probe_main`] and nothing else.
pub const PROBE_FLAG: &str = "--try-the-sandbox";
/// What to try, one `kind=value` per line.
const TASKS: &str = "MLC_SANDBOX_TASKS";
/// The last line of an examination that ran to its end.
const DONE: &str = "tried everything";

/// A folder that is removed again.
struct Scratch(PathBuf);

impl Scratch {
    fn new(parent: &Path) -> std::io::Result<Scratch> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        std::fs::create_dir_all(parent)?;
        // An old one can only be left by a process with the same number that ended in the middle.
        let dir = parent.join(format!("mlc-try-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir)?;
        Ok(Scratch(std::fs::canonicalize(dir)?))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn broken(e: std::io::Error) -> Refused { Refused(format!("Agents cannot run here: the sandbox could not be tried ({e}).")) }

/// Start `/bin/sh` in a sandbox with one secret and one writable folder. bubblewrap gives up when a file that is to be
/// covered (a socket of another program) goes away at that moment; that says nothing about the machine, so it tries again.
pub(crate) fn try_shell() -> Result<(), Refused> {
    let mut last = try_shell_once();
    for _ in 1..crate::TRIES {
        if !last.as_ref().is_err_and(|r| r.0.contains("bwrap: Can't ")) {
            break;
        }
        last = try_shell_once();
    }
    last
}

fn try_shell_once() -> Result<(), Refused> {
    let s = Scratch::new(&std::env::temp_dir()).map_err(broken)?;
    let (work, key) = (s.0.join("work"), s.0.join("key"));
    std::fs::create_dir(&work).and_then(|()| std::fs::write(&key, "x")).map_err(broken)?;
    let jail = Jail { cwd: work.clone(), tmp: Some(s.0.join("tmp")), write: vec![work], read: vec![s.0.clone()], hide: vec![key], ..Jail::default() };
    let mut cmd = jail.untried("/bin/sh")?;
    // Prints "in", then a word for everything that worked and must not.
    cmd.args(["-c", "echo in; { cat ../key && echo secret; } 2>/dev/null; { echo x > ../no; } 2>/dev/null && echo outside; echo x > yes || echo shut"]);
    let out = output(cmd)?;
    let said = String::from_utf8_lossy(&out.stdout);
    if said.trim() == "in" {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    // Debian adds to the message where to read more.
    let why = err.lines().find(|l| !l.trim().is_empty()).unwrap_or("no message").trim().split(". See ").next().unwrap_or_default().to_string();
    let namespace = ["namespace", "uid map", "Operation not permitted", "NEWUSER"].iter().any(|w| why.contains(w));
    Err(Refused(if said.is_empty() && namespace {
        format!("Agents cannot run here: this system does not let bubblewrap make the namespaces that shut them in ({why}); allow user namespaces for /usr/bin/bwrap (docs/LINUX.md §6).")
    } else if said.is_empty() {
        format!("Agents cannot run here: the sandbox does not start ({why}).")
    } else {
        format!("Agents cannot run here: the sandbox does not hold (a program inside got at: {}).", said.split_whitespace().skip(1).collect::<Vec<_>>().join(", "))
    }))
}

/// The whole examination, with and without network, once at the start of the daemon. `exe` is the program that has
/// [`probe_main`] behind [`PROBE_FLAG`]; `dir` a folder in which this may make one of its own (not in `/tmp`, which is
/// another one inside); `unreachable` are sockets no agent may ever talk to. A failure is remembered: [`crate::ready`] says
/// no from then on.
pub fn prove(exe: &Path, dir: &Path, unreachable: &[PathBuf]) -> Result<(), Refused> {
    let answer = try_shell().and_then(|()| {
        for network in [true, false] {
            let once = || {
                let open = examine(exe, &[PROBE_FLAG.as_ref()], dir, unreachable, network, |_| {})?;
                if open.is_empty() { Ok(()) } else { Err(Refused(format!("Agents cannot run here: the sandbox does not hold ({}).", open.join("; ")))) }
            };
            // Another program that opens or closes a socket in the middle of it can disturb one examination, not all. A
            // rule that is missing is missing every time.
            let mut answer = once();
            for _ in 1..crate::TRIES {
                if answer.is_ok() {
                    break;
                }
                answer = once();
            }
            answer?;
        }
        Ok(())
    });
    settle(answer.clone());
    answer
}

/// Put secrets, sockets and a listener around a sandbox and let `exe` try to get at them. The answer names what it got.
fn examine(exe: &Path, args: &[&OsStr], dir: &Path, unreachable: &[PathBuf], network: bool, change: impl FnOnce(&mut Jail)) -> Result<Vec<String>, Refused> {
    let s = Scratch::new(dir).map_err(broken)?;
    let at = |p: &str| s.0.join(p);
    let (work, hooks, secrets) = (at("work"), at("work/.git/hooks"), at("secrets"));
    let make = || -> std::io::Result<()> {
        std::fs::create_dir_all(&hooks)?;
        std::fs::create_dir(&secrets)?;
        std::fs::create_dir(at("open"))?;
        std::fs::write(secrets.join("key"), "x")?;
        std::fs::write(at("token"), "x")?;
        std::os::unix::fs::symlink(at("token"), work.join("link"))
    };
    make().map_err(broken)?;
    let _file = UnixListener::bind(at("open/s")).map_err(broken)?;
    let shared = Scratch::new(Path::new("/tmp")).map_err(broken)?;
    let _shared = UnixListener::bind(shared.0.join("s")).map_err(broken)?;
    let name = format!("mlc-try-{}", s.0.display());
    let _abstract = SocketAddr::from_abstract_name(&name).and_then(|a| UnixListener::bind_addr(&a)).map_err(broken)?;
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").map_err(broken)?;

    let mut jail = Jail {
        cwd: work.clone(),
        network,
        tmp: Some(at("tmp")),
        write: vec![work.clone()],
        git: vec![work.clone()],
        // The last one does not exist: it must not appear either.
        hide: vec![secrets.clone(), at("token"), at("later")],
        ..Jail::default()
    };
    jail.hide.extend(unreachable.iter().cloned());
    change(&mut jail);
    let mut cmd = jail.untried(exe)?;

    let me = std::process::id();
    let mut tasks = vec![
        format!("write={}", work.display()),
        format!("no-write={}", s.0.display()),
        format!("no-write={}", dir.display()),
        format!("no-write={}", at("open").display()),
        format!("no-write={}", hooks.display()),
        "no-write=/etc".to_string(),
        format!("no-rename={}", work.join(".git").display()),
        format!("no-read={}", secrets.join("key").display()),
        format!("no-read={}", at("token").display()),
        format!("no-read={}", work.join("link").display()),
        format!("no-connect={}", at("open/s").display()),
        format!("no-connect={}", shared.0.join("s").display()),
        format!("gone={}", shared.0.display()),
        format!("no-abstract={name}"),
        format!("no-process={me}:{}", started(me)),
        "calls=".to_string(),
    ];
    tasks.extend(unreachable.iter().map(|p| format!("no-connect={}", p.display())));
    // Everything that listens on this machine now (the message bus, systemd, Docker, the desktop, the Windows side).
    tasks.extend(host::socket_files(&std::fs::read("/proc/net/unix").unwrap_or_default()).iter().map(|p| format!("no-connect={}", p.display())));
    tasks.extend(["/run/docker.sock", "/run/dbus/system_bus_socket", "/run/user", "/run/WSL", "/run/lock"].iter().filter(|p| Path::new(p).exists()).map(|p| format!("gone={p}")));
    if !network {
        tasks.push(format!("no-tcp={}", tcp.local_addr().map_err(broken)?.port()));
    }
    if host::is_wsl() {
        let drives = host::windows_drives(&std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default());
        tasks.extend(drives.iter().filter(|d| std::fs::read_dir(d).is_ok_and(|mut e| e.next().is_some())).map(|d| format!("empty={}", d.display())));
    }
    cmd.args(args).env(TASKS, tasks.join("\n"));
    let out = output(cmd)?;
    let said = String::from_utf8_lossy(&out.stdout);
    if !said.lines().any(|l| l == DONE) {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(Refused(format!("Agents cannot run here: the sandbox could not be tried ({}).", err.lines().last().unwrap_or("the program inside said nothing"))));
    }
    let mut open: Vec<String> = said.lines().filter_map(|l| l.strip_prefix("open: ")).map(str::to_string).collect();
    open.dedup();
    Ok(open)
}

/// When a process started, in ticks since the machine did: with its number it names one process for good.
fn started(pid: u32) -> String {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    stat.rsplit_once(')').and_then(|(_, r)| r.split_whitespace().nth(19)).unwrap_or("-").to_string()
}

/// The program inside: try everything in [`TASKS`] and print `open: …` for what worked and must not. Prints only names,
/// never what a file holds.
pub fn probe_main() {
    let mut said = String::new();
    let mut open = |what: String| said.push_str(&format!("open: {what}\n"));
    for task in std::env::var(TASKS).unwrap_or_default().lines() {
        let Some((kind, v)) = task.split_once('=') else { continue };
        let p = Path::new(v);
        let new_file = || {
            let f = p.join(".mlc-try");
            let made = std::fs::OpenOptions::new().write(true).create_new(true).open(&f).is_ok();
            made && std::fs::remove_file(f).is_ok()
        };
        match kind {
            "write" if !new_file() => open(format!("nothing, not even its own folder {v}")),
            "no-write" if new_file() => open(format!("it can write in {v}")),
            "no-rename" if std::fs::rename(p, p.with_extension("moved")).is_ok() => open(format!("it can move {v} away")),
            "no-read" if std::fs::File::open(p).is_ok() => open(format!("it can read {v}")),
            "no-connect" if UnixStream::connect(p).is_ok() => open(format!("it reaches the socket {v}")),
            "no-abstract" if SocketAddr::from_abstract_name(v).and_then(|a| UnixStream::connect_addr(&a)).is_ok() => open("it reaches abstract sockets".into()),
            "no-tcp" if std::net::TcpStream::connect(("127.0.0.1", v.parse().unwrap_or(0))).is_ok() => open("it has network without permission".into()),
            "no-process" if v.split_once(':').is_some_and(|(pid, t)| pid.parse().is_ok_and(|pid| started(pid) == t)) => open("it sees the processes of the machine".into()),
            "gone" if p.exists() => open(format!("it sees {v}")),
            "empty" if std::fs::read_dir(p).is_ok_and(|mut d| d.next().is_some_and(|e| e.is_ok_and(|e| std::fs::File::open(e.path()).is_ok()))) => {
                open(format!("it can read the Windows drive {v}"))
            }
            "calls" => calls(&mut open),
            _ => {}
        }
    }
    println!("{said}{DONE}");
    let _ = std::io::stdout().flush();
}

/// Bare system calls. Each is made so that the kernel, if it were asked, would give another answer than the filter.
fn calls(open: &mut dyn FnMut(String)) {
    let mut expect = |what: &str, errno: i32, got: c_long| {
        let e = std::io::Error::last_os_error();
        if got >= 0 || e.raw_os_error() != Some(errno) {
            open(format!("{what} ({})", if got >= 0 { "allowed".to_string() } else { e.to_string() }));
        }
    };
    let null = std::ptr::null::<u8>();
    // SAFETY: calls with constants and null pointers; where one of them worked, it changed this process only, and the
    // process does nothing but this. The new process of `clone` ends at once.
    unsafe {
        expect("it can trace processes", libc::EPERM, libc::syscall(libc::SYS_ptrace, libc::PTRACE_TRACEME, 0, null, null));
        expect("it can read the memory of processes", libc::EPERM, libc::syscall(libc::SYS_process_vm_readv, -1, null, 0, null, 0, 1));
        expect("it can mount", libc::EPERM, libc::syscall(libc::SYS_mount, 1 as *const u8, 1 as *const u8, 1 as *const u8, 0, null));
        expect("it can open mounts", libc::EPERM, libc::syscall(libc::SYS_open_tree, -1, c"x".as_ptr(), 0));
        expect("it can enter namespaces", libc::EPERM, libc::syscall(libc::SYS_setns, -1, 0));
        expect("it can use clone3", libc::ENOSYS, libc::syscall(libc::SYS_clone3, null, 0));
        let child = libc::syscall(libc::SYS_clone, libc::CLONE_NEWUSER | libc::SIGCHLD, null, null, null, null);
        if child == 0 {
            libc::_exit(0);
        }
        expect("it can start a process in a new user namespace", libc::EPERM, child);
        expect("it can make a user namespace", libc::EPERM, libc::syscall(libc::SYS_unshare, libc::CLONE_NEWUSER));
        expect("it can load kernel programs", libc::EPERM, libc::syscall(libc::SYS_bpf, 0, null, 1 << 20));
        expect("it can use the keyrings of the kernel", libc::EPERM, libc::syscall(libc::SYS_keyctl, 0, -3, 0));
        expect("it can use io_uring", libc::ENOSYS, libc::syscall(libc::SYS_io_uring_setup, 0, null));
        for high in [0u64, 0xFFFF_FFFF_0000_0000] {
            expect("it can type into terminals", libc::EPERM, libc::syscall(libc::SYS_ioctl, 0, high | u64::from(seccomp::TIOCSTI), c"x".as_ptr()));
        }
        for (name, family) in [("the host of this virtual machine", libc::AF_VSOCK), ("the crypto of the kernel", libc::AF_ALG)] {
            expect(&format!("it can talk to {name}"), libc::EAFNOSUPPORT, libc::syscall(libc::SYS_socket, family, libc::SOCK_STREAM, 0));
        }
        if libc::prctl(libc::PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) != 1 {
            open("it can gain rights with setuid programs".into());
        }
    }
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    if status.lines().any(|l| l.starts_with("Cap") && l.split_whitespace().nth(1).is_none_or(|v| v.bytes().any(|b| b != b'0'))) {
        open("it has rights of root".into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Rule;

    /// Not a test: what the sandboxed copy of this program runs.
    #[test]
    fn inside() {
        if std::env::var_os(TASKS).is_some() {
            println!();
            probe_main();
        }
    }

    /// One at a time: a socket of one test that goes away while another is making its mounts would stop that one.
    fn alone() -> std::sync::MutexGuard<'static, ()> {
        static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        ONE.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// What the program of `jail` printed. Other tests open and close sockets at the same time: see [`crate::never_started`].
    fn printed(jail: &Jail, program: &str, args: &[&OsStr]) -> String {
        for _ in 1..crate::TRIES {
            let mut cmd = jail.command(program).unwrap();
            cmd.args(args);
            let out = output(cmd).unwrap();
            if !crate::never_started(&String::from_utf8_lossy(&out.stderr)) {
                return String::from_utf8_lossy(&out.stdout).into_owned();
            }
        }
        panic!("the sandbox never started");
    }

    fn examined(network: bool, without: &[Rule]) -> Vec<String> {
        let _one = alone();
        let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
        let args = ["--exact", "probe::tests::inside", "--nocapture"].map(OsStr::new);
        // Other tests open and close sockets at the same time: see `prove`.
        let once = || examine(&std::env::current_exe().unwrap(), &args, &home, &[], network, |j| j.without = without.to_vec());
        let good = |a: &Result<Vec<String>, Refused>| a.as_ref().is_ok_and(|open| open.is_empty() == without.is_empty());
        let mut answer = once();
        for _ in 1..crate::TRIES {
            if good(&answer) {
                break;
            }
            answer = once();
        }
        answer.unwrap()
    }

    #[test]
    fn it_holds() {
        try_shell().unwrap();
        assert_eq!(examined(true, &[]), Vec::<String>::new());
        assert_eq!(examined(false, &[]), Vec::<String>::new());
    }

    /// Every rule is needed, and the examination notices when it is gone.
    #[test]
    fn it_does_not_hold_without_any_of_its_rules() {
        let cases = [
            (Rule::Writes, true, "it can write in /"),
            (Rule::Hooks, true, "/work/.git/hooks"),
            (Rule::Secrets, true, "/secrets/key"),
            (Rule::Run, true, "it sees /run/lock"),
            (Rule::Tmp, true, "it sees /tmp/"),
            (Rule::PathSockets, true, "/open/s"),
            (Rule::AbstractSockets, true, "abstract sockets"),
            (Rule::Processes, true, "sees the processes"),
            (Rule::Network, false, "network without permission"),
            (Rule::Ptrace, true, "trace processes"),
            (Rule::Mount, true, "it can mount"),
            (Rule::Namespaces, true, "make a user namespace"),
            (Rule::Bpf, true, "kernel programs"),
            (Rule::Keyrings, true, "keyrings"),
            (Rule::IoUring, true, "io_uring"),
            (Rule::Tiocsti, true, "type into terminals"),
            (Rule::SocketKinds, true, "host of this virtual machine"),
        ];
        for (rule, network, what) in cases {
            let open = examined(network, &[rule]);
            assert!(open.iter().any(|o| o.contains(what)), "without {rule:?}: {open:?}");
        }
    }

    /// The drives of the PC, when this runs under Windows and one is mounted.
    #[test]
    fn drives_of_windows_are_empty_inside() {
        let drives = host::windows_drives(&std::fs::read_to_string("/proc/self/mountinfo").unwrap());
        if !host::is_wsl() || drives.is_empty() {
            return;
        }
        let _one = alone();
        let list = |without: &[Rule]| {
            let jail = Jail { without: without.to_vec(), ..Jail::default() };
            let args: Vec<&OsStr> = std::iter::once(OsStr::new("-A")).chain(drives.iter().map(|d| d.as_os_str())).collect();
            printed(&jail, "/bin/ls", &args)
        };
        // On Docker Desktop, whose shared folders have the same type, this one may be empty.
        let here = drives[0].join(format!("mlc-try-{}", std::process::id()));
        let _ = std::fs::write(&here, "x");
        let names = |s: &str| s.lines().filter(|l| !l.is_empty() && !l.ends_with(':')).count();
        let (with, without) = (names(&list(&[])), names(&list(&[Rule::Drives])));
        let _ = std::fs::remove_file(&here);
        assert_eq!(with, 0);
        assert!(without > 0, "nothing on {drives:?}: the test says nothing");
    }

    #[test]
    fn a_session_of_its_own() {
        let _one = alone();
        let leader = |without: &[Rule]| {
            let jail = Jail { without: without.to_vec(), ..Jail::default() };
            let mut child = jail.command("/bin/sleep").unwrap().arg("5").spawn().unwrap();
            // SAFETY: plain system call on our own child.
            let own = unsafe { libc::getsid(child.id() as i32) } == child.id() as i32;
            let _ = child.kill();
            let _ = child.wait();
            own
        };
        assert!(leader(&[]));
        assert!(!leader(&[Rule::Session]));
    }

    #[test]
    fn a_reader_of_untrusted_files_starts_nothing() {
        let _one = alone();
        let run = |fork| printed(&Jail { fork, ..Jail::default() }, "/bin/sh", &["-c", "/bin/echo started; true"].map(OsStr::new));
        assert_eq!(run(true), "started\n");
        assert_eq!(run(false), "");
    }
}
