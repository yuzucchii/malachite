//! Real line-mode command runner for daemon mode (G9). Each submitted line runs
//! as `$SHELL -lc <line>` (default `/bin/zsh`) in the session's folder, in its
//! own process group (`process_group(0)`), tagged for sub-zero with
//! [`tag_env_here`] (owner `other:terminal:…`, Bounded, 30-minute deadline).
//! The terminal registers the pid with sub-zero through the store and sends
//! `ReleaseOwner` when the session ends. Stop is SIGINT → SIGTERM → SIGKILL on
//! the whole group. Stdin is `/dev/null` and there is no PTY: interactive
//! programs see end of input. A human's terminal is not an agent, so no agent
//! policy applies.
//!
//! Plain std + libc: two reader threads per job fill a bounded buffer and one
//! waiter thread records the exit; the UI drains the buffer when woken through
//! [`Job::take_wake`] (at most one wake is queued at a time).
//!
//! A group can outlive its shell (background jobs). The waiter keeps watching
//! it until it is empty, marks the job's group gone and wakes the UI once more.
//! A gone group is never signalled again: its id may already belong to an
//! unrelated group. Jobs carry a unique [`Job::id`] because pids are reused.
use std::io::Read;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use futures::channel::mpsc;
use mlc_protocol::subzero::{LifetimeKind, ProcOwner, tag_env_here};

/// Sub-zero flags a terminal command as overdue after this (G9).
pub(super) const DEADLINE: Duration = Duration::from_secs(30 * 60);
/// Stop: SIGINT at once, SIGTERM after `TERM_AFTER`, SIGKILL after `KILL_AFTER`.
const TERM_AFTER: Duration = Duration::from_secs(2);
const KILL_AFTER: Duration = Duration::from_secs(5);
/// Output waiting for the UI beyond this is dropped, oldest first (bytes).
const PENDING_LIMIT: usize = 1 << 20;
/// After the shell exits, wait this long for its pipes to drain before
/// reporting the exit (a background child may keep them open).
const DRAIN_GRACE: Duration = Duration::from_millis(150);
/// How often the waiter checks a group whose shell has exited.
const GROUP_POLL: Duration = Duration::from_millis(250);

/// `$SHELL` when it is an absolute path that exists, else `/bin/zsh`.
pub(super) fn default_shell() -> PathBuf {
    std::env::var_os("SHELL")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.exists())
        .unwrap_or_else(|| PathBuf::from("/bin/zsh"))
}

/// Normalized command signature for sub-zero's duration history: the program
/// and, when it looks like one, its subcommand (`cargo test`, `ls`).
pub(super) fn signature(line: &str) -> String {
    let mut words = line.split_whitespace().filter(|w| !w.contains('='));
    let program = words.next().unwrap_or_default();
    let program = program.rsplit('/').next().unwrap_or(program);
    match words.next() {
        Some(sub) if sub.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') && !sub.starts_with('-') => {
            format!("{program} {sub}")
        }
        _ => program.to_owned(),
    }
}

/// How the shell ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Exit {
    Code(i32),
    Signal(i32),
}

/// What a job produced since the last [`Job::drain`].
#[derive(Debug, Default)]
pub(super) struct Drained {
    /// Text in arrival order, with whether it came from stderr.
    pub chunks: Vec<(String, bool)>,
    /// Bytes dropped because the UI fell behind.
    pub dropped: usize,
    /// The shell's exit, reported once.
    pub exit: Option<Exit>,
}

#[derive(Default)]
struct Pending {
    chunks: Vec<(String, bool)>,
    bytes: usize,
    dropped: usize,
    exit: Option<Exit>,
    exit_reported: bool,
    open_pipes: u8,
}

struct Shared {
    pending: Mutex<Pending>,
    /// Signalled when a pipe closes (the waiter waits for the pipes to drain).
    closed: Condvar,
    /// Whether a wake is queued and not yet drained.
    woken: AtomicBool,
    wake: mpsc::UnboundedSender<()>,
    /// The waiter saw the group empty after the shell exited: its id is free
    /// for reuse, so it must not be signalled any more.
    group_gone: AtomicBool,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Pending> { self.pending.lock().unwrap_or_else(|e| e.into_inner()) }

    fn notify(&self) {
        if !self.woken.swap(true, Ordering::AcqRel) {
            let _ = self.wake.unbounded_send(());
        }
    }

    fn push(&self, text: String, stderr: bool) {
        {
            let mut p = self.lock();
            p.bytes += text.len();
            p.chunks.push((text, stderr));
            let mut cut = 0;
            while p.bytes > PENDING_LIMIT && cut + 1 < p.chunks.len() {
                let len = p.chunks[cut].0.len();
                p.bytes -= len;
                p.dropped += len;
                cut += 1;
            }
            p.chunks.drain(..cut);
        }
        self.notify();
    }
}

/// A command line to run.
pub(super) struct Spec<'a> {
    pub shell: &'a Path,
    pub line: &'a str,
    pub cwd: &'a Path,
    pub owner: &'a ProcOwner,
}

/// One running (or finished) command: the shell's pid, which is also the
/// process group id.
pub(super) struct Job {
    /// Unique among this process's jobs (a pid can come back for a later job).
    pub id: u64,
    pub pid: u32,
    pub deadline_ms: u64,
    pub signature: String,
    shared: Arc<Shared>,
    wake: Option<mpsc::UnboundedReceiver<()>>,
    stopping: Arc<AtomicBool>,
}

impl Job {
    /// Start `spec.line`. The child gets the sub-zero tag, its own process
    /// group, `/dev/null` as stdin and `TERM=dumb`.
    pub(super) fn spawn(spec: &Spec) -> std::io::Result<Job> {
        let deadline_ms = mlc_protocol::now_ms() + DEADLINE.as_millis() as u64;
        let signature = signature(spec.line);
        let mut cmd = Command::new(spec.shell);
        cmd.arg("-lc")
            .arg(spec.line)
            .current_dir(spec.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("TERM", "dumb")
            .env("PAGER", "cat")
            .env("GIT_PAGER", "cat")
            .env("MALACHITE_TERMINAL", "1")
            .envs(tag_env_here(spec.owner, LifetimeKind::Bounded, Some(deadline_ms), Some(&signature)))
            .process_group(0);
        let mut child = cmd.spawn()?;
        let pid = child.id();
        let (tx, rx) = mpsc::unbounded();
        let shared = Arc::new(Shared {
            pending: Mutex::new(Pending { open_pipes: 2, ..Pending::default() }),
            closed: Condvar::new(),
            woken: AtomicBool::new(false),
            wake: tx,
            group_gone: AtomicBool::new(false),
        });
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        for (pipe, stderr) in [(stdout.map(|p| Box::new(p) as Box<dyn Read + Send>), false), (stderr.map(|p| Box::new(p) as _), true)] {
            let reader = shared.clone();
            let spawned = std::thread::Builder::new().name("terminal-pipe".into()).spawn(move || read_pipe(pipe, stderr, &reader));
            if spawned.is_err() {
                pipe_closed(&shared);
            }
        }
        let waiter = shared.clone();
        let spawned = std::thread::Builder::new().name("terminal-wait".into()).spawn(move || {
            let exit = match child.wait() {
                Ok(status) => status.code().map(Exit::Code).or(status.signal().map(Exit::Signal)).unwrap_or(Exit::Code(-1)),
                Err(_) => Exit::Code(-1),
            };
            {
                let p = waiter.lock();
                let (mut p, _) = waiter.closed.wait_timeout_while(p, DRAIN_GRACE, |p| p.open_pipes > 0).unwrap_or_else(|e| e.into_inner());
                p.exit = Some(exit);
            }
            waiter.notify();
            // Background processes keep the group (and its id) alive: watch it
            // until it is empty, then tell the UI so the job is dropped.
            while group_alive(pid) {
                std::thread::sleep(GROUP_POLL);
            }
            waiter.group_gone.store(true, Ordering::Release);
            waiter.notify();
        });
        if let Err(e) = spawned {
            // Nothing would reap the shell: end it now.
            signal_group(pid, libc::SIGKILL);
            return Err(e);
        }
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        Ok(Job { id, pid, deadline_ms, signature, shared, wake: Some(rx), stopping: Arc::new(AtomicBool::new(false)) })
    }

    /// The wake channel: an item arrives when there is something to drain.
    pub(super) fn take_wake(&mut self) -> Option<mpsc::UnboundedReceiver<()>> { self.wake.take() }

    /// Take the output gathered so far (and the exit, once).
    pub(super) fn drain(&self) -> Drained {
        self.shared.woken.store(false, Ordering::Release);
        let mut p = self.shared.lock();
        let exit = if p.exit_reported { None } else { p.exit };
        p.exit_reported |= exit.is_some();
        let drained = Drained { chunks: std::mem::take(&mut p.chunks), dropped: std::mem::take(&mut p.dropped), exit };
        p.bytes = 0;
        drained
    }

    /// Whether the shell has exited (its exit may not be drained yet).
    #[cfg(test)]
    pub(super) fn exited(&self) -> bool { self.shared.lock().exit.is_some() }

    /// Whether any process of the group is still alive (the shell, or children
    /// it left running in the background). False for good once the waiter saw
    /// the group empty, even if its id was reused since.
    pub(super) fn group_alive(&self) -> bool { live_group(self.pid, &self.shared) }

    /// Whether the waiter saw the group empty (after the shell exited).
    #[cfg(test)]
    pub(super) fn group_gone(&self) -> bool { self.shared.group_gone.load(Ordering::Acquire) }

    /// Whether Stop was requested.
    pub(super) fn stopping(&self) -> bool { self.stopping.load(Ordering::Acquire) }

    /// Send `sig` to the group, unless it is gone.
    fn signal(&self, sig: libc::c_int) { signal_live_group(self.pid, &self.shared, sig) }

    /// Stop the command: SIGINT to the group now, SIGTERM after 2 s and
    /// SIGKILL after 5 s if it is still alive. A second Stop sends SIGKILL.
    pub(super) fn stop(&self) {
        if self.stopping.swap(true, Ordering::AcqRel) {
            self.signal(libc::SIGKILL);
            return;
        }
        self.signal(libc::SIGINT);
        let (pid, shared) = (self.pid, self.shared.clone());
        let _ = std::thread::Builder::new().name("terminal-stop".into()).spawn(move || {
            let start = Instant::now();
            for (after, sig) in [(TERM_AFTER, libc::SIGTERM), (KILL_AFTER, libc::SIGKILL)] {
                while start.elapsed() < after {
                    if !live_group(pid, &shared) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                signal_live_group(pid, &shared, sig);
            }
        });
    }
}

/// End every job's process group now: SIGTERM, up to 100 ms to exit, then
/// SIGKILL. Blocks the caller for at most that long. Gone groups are skipped.
pub(super) fn kill_all<'a>(jobs: impl IntoIterator<Item = &'a Job>) {
    let jobs: Vec<&Job> = jobs.into_iter().filter(|j| j.group_alive()).collect();
    if jobs.is_empty() {
        return;
    }
    for job in &jobs {
        job.signal(libc::SIGTERM);
    }
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(100) && jobs.iter().any(|j| j.group_alive()) {
        std::thread::sleep(Duration::from_millis(5));
    }
    for job in &jobs {
        job.signal(libc::SIGKILL);
    }
}

fn group_alive(pid: u32) -> bool {
    // SAFETY: killpg with signal 0 only checks that the group exists and is ours.
    pid > 1 && unsafe { libc::killpg(pid as libc::pid_t, 0) } == 0
}

/// A job's group exists and is still the one it started (not seen empty).
fn live_group(pid: u32, shared: &Shared) -> bool { !shared.group_gone.load(Ordering::Acquire) && group_alive(pid) }

fn signal_live_group(pid: u32, shared: &Shared, sig: libc::c_int) {
    if live_group(pid, shared) {
        // SAFETY: `pid` is the group id of a shell this process spawned with
        // `process_group(0)`. The group exists, and the waiter has not seen it
        // empty, so the id has not been handed to anyone else.
        unsafe { libc::killpg(pid as libc::pid_t, sig) };
    }
}

/// Kill a group that was just created (no waiter thread watches it yet).
fn signal_group(pid: u32, sig: libc::c_int) {
    if group_alive(pid) {
        // SAFETY: `pid` is the group id of the shell spawned a moment ago with
        // `process_group(0)` and not reaped yet, so the id is still ours.
        unsafe { libc::killpg(pid as libc::pid_t, sig) };
    }
}

fn pipe_closed(shared: &Shared) {
    {
        let mut p = shared.lock();
        p.open_pipes = p.open_pipes.saturating_sub(1);
    }
    shared.closed.notify_all();
    shared.notify();
}

fn read_pipe(pipe: Option<Box<dyn Read + Send>>, stderr: bool, shared: &Shared) {
    if let Some(mut pipe) = pipe {
        let mut buf = [0u8; 8192];
        let mut carry: Vec<u8> = Vec::new();
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    carry.extend_from_slice(&buf[..n]);
                    let text = take_utf8(&mut carry);
                    if !text.is_empty() {
                        shared.push(text, stderr);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        if !carry.is_empty() {
            shared.push(String::from_utf8_lossy(&carry).into_owned(), stderr);
        }
    }
    pipe_closed(shared);
}

/// Decode the UTF-8 in `carry`, keeping an incomplete trailing character for
/// the next read. Invalid bytes become U+FFFD.
fn take_utf8(carry: &mut Vec<u8>) -> String {
    match std::str::from_utf8(carry) {
        Ok(s) => {
            let s = s.to_owned();
            carry.clear();
            s
        }
        Err(e) if e.error_len().is_none() => {
            let valid = e.valid_up_to();
            let s = String::from_utf8_lossy(&carry[..valid]).into_owned();
            carry.drain(..valid);
            s
        }
        Err(_) => {
            let s = String::from_utf8_lossy(carry).into_owned();
            carry.clear();
            s
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner() -> ProcOwner { ProcOwner::Other(format!("terminal:test:{}", std::process::id())) }

    fn spawn(line: &str, cwd: &Path) -> Job {
        Job::spawn(&Spec { shell: Path::new("/bin/sh"), line, cwd, owner: &owner() }).expect("spawn /bin/sh")
    }

    /// Drain until the exit is reported (or `limit` passes): (stdout, stderr, exit).
    fn wait(job: &Job, limit: Duration) -> (String, String, Option<Exit>) {
        let start = Instant::now();
        let (mut out, mut err) = (String::new(), String::new());
        loop {
            let d = job.drain();
            for (text, is_err) in d.chunks {
                if is_err { err.push_str(&text) } else { out.push_str(&text) }
            }
            if d.exit.is_some() || start.elapsed() > limit {
                return (out, err, d.exit);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn echo_streams_output_and_exit_code() {
        let dir = std::env::temp_dir();
        let mut job = spawn("echo hi; echo oops >&2; exit 3", &dir);
        assert!(job.take_wake().is_some());
        let (out, err, exit) = wait(&job, Duration::from_secs(10));
        assert_eq!(out, "hi\n");
        assert_eq!(err, "oops\n");
        assert_eq!(exit, Some(Exit::Code(3)));
        assert!(job.exited());
        assert!(job.drain().exit.is_none(), "the exit is reported once");
        assert!(!job.group_alive());
    }

    #[test]
    fn child_is_tagged_and_leads_its_own_group() {
        let dir = std::env::temp_dir();
        let job = spawn("echo \"$MLC_SZ|$MLC_SZ_LIFETIME|$MLC_SZ_SIG|$TERM|$MALACHITE_TERMINAL\"; ps -o pgid= -p $$; pwd -P", &dir);
        let (out, _, exit) = wait(&job, Duration::from_secs(10));
        assert_eq!(exit, Some(Exit::Code(0)));
        let mut lines = out.lines();
        let tag = lines.next().unwrap();
        assert!(tag.contains(&format!("/other:terminal:test:{}", std::process::id())), "{tag}");
        assert!(tag.contains("|bounded|echo|dumb|1"), "{tag}");
        assert_eq!(lines.next().unwrap().trim(), job.pid.to_string(), "the shell leads its process group");
        assert_eq!(Path::new(lines.next().unwrap()), dir.canonicalize().unwrap());
        assert!(job.deadline_ms > mlc_protocol::now_ms() + DEADLINE.as_millis() as u64 - 60_000);
    }

    #[test]
    fn stop_interrupts_a_long_command() {
        let job = spawn("sleep 30", &std::env::temp_dir());
        std::thread::sleep(Duration::from_millis(100));
        assert!(job.group_alive());
        let start = Instant::now();
        job.stop();
        assert!(job.stopping());
        let (_, _, exit) = wait(&job, Duration::from_secs(10));
        assert!(exit.is_some(), "stopped");
        assert!(start.elapsed() < Duration::from_secs(3), "SIGINT ends sleep at once: {:?}", start.elapsed());
        assert!(!job.group_alive());
    }

    #[test]
    fn stop_escalates_when_sigint_is_ignored() {
        let job = spawn("trap '' INT; sleep 30; echo survived", &std::env::temp_dir());
        std::thread::sleep(Duration::from_millis(100));
        let start = Instant::now();
        job.stop();
        let (out, _, exit) = wait(&job, Duration::from_secs(10));
        assert!(exit.is_some());
        assert!(start.elapsed() >= TERM_AFTER - Duration::from_millis(100), "SIGTERM comes after the grace");
        assert!(!out.contains("survived"));
        assert!(!job.group_alive());
    }

    #[test]
    fn kill_all_ends_background_children() {
        let job = spawn("sleep 30 & sleep 30 & echo started; wait", &std::env::temp_dir());
        let start = Instant::now();
        while job.drain().chunks.is_empty() && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(10));
        }
        kill_all([&job]);
        assert!(!job.group_alive());
        let (_, _, exit) = wait(&job, Duration::from_secs(5));
        assert!(exit.is_some());
    }

    /// A background job that does not hold the pipes: once it ends, the waiter
    /// marks the group gone and wakes the UI, and the job's id is never
    /// signalled again (here it stands for a pid reused by another group).
    #[test]
    fn an_emptied_group_is_marked_gone_and_never_signalled() {
        let dir = std::env::temp_dir();
        let mut job = spawn("sleep 30 >/dev/null 2>&1 &", &dir);
        let mut wake = job.take_wake().unwrap();
        let (_, _, exit) = wait(&job, Duration::from_secs(10));
        assert_eq!(exit, Some(Exit::Code(0)));
        assert!(job.group_alive() && !job.group_gone(), "the background sleep keeps the group");
        // Forget the wakes so far: the next one comes from the waiter.
        job.drain();
        while wake.try_recv().is_ok() {}
        // SAFETY: the test's own background group (checked alive just above).
        unsafe { libc::killpg(job.pid as libc::pid_t, libc::SIGKILL) };
        let start = Instant::now();
        while !job.group_gone() && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(job.group_gone() && !job.group_alive(), "the waiter saw the group empty");
        assert!(wake.try_recv().is_ok(), "and woke the UI to drop the job");

        // Pretend the id now belongs to another live group: it is left alone.
        let other = spawn("sleep 30", &dir);
        std::thread::sleep(Duration::from_millis(50));
        job.pid = other.pid;
        job.stop();
        kill_all([&job]);
        assert!(other.group_alive(), "a gone group's id is never signalled");
        kill_all([&other]);
        assert!(!other.group_alive());
    }

    #[test]
    fn signatures_and_utf8_boundaries() {
        assert_eq!(signature("cargo test -p x"), "cargo test");
        assert_eq!(signature("/usr/bin/ls -la"), "ls");
        assert_eq!(signature("RUST_LOG=debug cargo run"), "cargo run");
        assert_eq!(signature(""), "");
        let mut carry = "é".as_bytes()[..1].to_vec();
        assert_eq!(take_utf8(&mut carry), "");
        carry.extend_from_slice(&"é".as_bytes()[1..]);
        assert_eq!(take_utf8(&mut carry), "é");
        assert!(carry.is_empty());
    }
}
