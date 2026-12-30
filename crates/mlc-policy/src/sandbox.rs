//! Running commands in a sandbox: under macOS Seatbelt (`sandbox-exec`), described here, and on Linux in the namespaces
//! of bubblewrap (`mlc_policy::enclosed`), with the same rules.
//!
//! The generated SBPL profile allows reads everywhere except credential
//! locations, and writes only to the workdir, temp dirs, a few devices and a
//! private per-sandbox tool cache (package managers are pointed at it through
//! their environment variables, so the user's own `~/.cargo`, `~/.npm`, … can't
//! be poisoned). Network is limited to localhost unless `allow_network` is set.
//! Unix-domain sockets are reachable only inside the workdir and the sandbox's
//! private `$TMPDIR` (never the daemon's control socket, tmux, browsers, …).
//! Signals can only reach processes of the same sandbox, and LaunchServices /
//! Apple Events (`open`, `osascript`) are unavailable (which is also why browser
//! apps cannot start: commands get Playwright's headless shell, see [`crate::browsers`]).
//! The child runs in its own process group, which is killed on timeout (and
//! when background processes keep the output pipes open after the shell exits).
//!
//! Every command is tagged for sub-zero ([`subzero_env`]): `MLC_SZ` with its
//! owner, lifetime `bounded`, deadline = start + `timeout`, and the command's
//! policy signature, so even detached descendants are attributed and bounded.

use crate::pathutil::{home, lexical, secret_dirs};
use mlc_protocol::subzero::{parse_tag_value, tag_env_here, LifetimeKind, ProcOwner, ENV_RUN, ENV_TAG};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
pub const DEFAULT_MAX_OUTPUT: usize = 64 * 1024;

/// How long to wait for the output pipes after the shell exited before killing
/// whatever is left in its process group.
const PIPE_GRACE: Duration = Duration::from_millis(300);

/// The PATH of the owner's own login shell (`$SHELL -lic`), merged in front of the one this process inherited, computed
/// once. The daemon runs under a LaunchAgent with a bare PATH and commands run with `bash -lc`, which never reads
/// `~/.zshrc`: without this `node` (nvm, bun, fnm, volta), `cargo` and homebrew tools are "not found" and agents
/// go hunting through `~/.nvm`. Only absolute directories are taken. `None` in tests (`MLC_HOME` set) unless
/// `MLC_SHELL_HOME` asks for it, and when the shell does not answer within a few seconds.
pub fn login_path() -> Option<String> {
    static PATH: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        if std::env::var_os("MLC_HOME").is_some() && std::env::var_os("MLC_SHELL_HOME").is_none() {
            return None;
        }
        let shell = std::env::var("SHELL").ok().filter(|s| s.starts_with('/'));
        let shell = shell.unwrap_or_else(|| if cfg!(target_os = "linux") { "/bin/bash" } else { "/bin/zsh" }.into());
        let mine = path_of_shell(&shell, Duration::from_secs(6))?;
        Some(merge_paths(&mine, &std::env::var("PATH").unwrap_or_default()))
    })
    .clone()
}

/// `$PATH` as `shell -lic` sees it; `None` when it says nothing within `limit`. The shell runs in its own process group,
/// which is killed at the end: a program the owner's startup file leaves in the background holds the pipe open and
/// would otherwise be waited for without end.
fn path_of_shell(shell: &str, limit: Duration) -> Option<String> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    const MARK: &str = "__MLC_PATH__";
    const MAX: u64 = 1024 * 1024;
    let mut child = std::process::Command::new(shell)
        .args(["-lic", &format!("printf '{MARK}%s{MARK}' \"$PATH\"")])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;
    let _guard = GroupGuard(child.id() as i32);
    let out = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut out = out.take(MAX);
        while let Ok(n @ 1..) = out.read(&mut chunk) {
            buf.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&buf);
            let mut parts = text.split(MARK).skip(1);
            if let (Some(path), Some(_)) = (parts.next(), parts.next()) {
                let _ = tx.send(path.to_string());
                return;
            }
        }
    });
    let path = rx.recv_timeout(limit).ok();
    kill_group(child.id() as i32);
    let _ = child.wait();
    path
}

/// `first` then the entries of `then` it does not have; absolute directories only, no duplicates.
fn merge_paths(first: &str, then: &str) -> String {
    let mut seen = std::collections::HashSet::new();
    first.split(':').chain(then.split(':')).filter(|d| d.starts_with('/') && seen.insert(*d)).collect::<Vec<_>>().join(":")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecRequest {
    /// Shell source, run with `/bin/bash -lc`.
    pub command: String,
    /// Working directory of the command.
    pub cwd: PathBuf,
    /// The agent workspace: writable inside the sandbox.
    pub workdir: PathBuf,
    pub allow_network: bool,
    pub timeout: Duration,
    /// Bytes of stdout and of stderr to keep (the tail). 0 = unlimited.
    pub max_output: usize,
    /// Additional writable directories (e.g. approved `write <dir>` signatures).
    pub extra_write_paths: Vec<PathBuf>,
    /// Extra environment variables for the child.
    pub env: Vec<(String, String)>,
    /// Run under `sandbox-exec` (default true). When false the command runs
    /// unconfined (still in its own process group with the timeout). On Linux
    /// this is not looked at: there every command is enclosed.
    pub sandboxed: bool,
    /// Folders the command needs to read that the sandbox would not show by
    /// itself: the project's root and other working copies when they are on a
    /// drive of Windows. macOS shows everything but secrets anyway.
    pub read_paths: Vec<PathBuf>,
    /// Unix-domain sockets that must never be reachable (the daemon's control
    /// socket when it is not at the default path). `paths::socket_path()` and
    /// `$MLC_SOCKET` are always denied.
    pub deny_unix_sockets: Vec<PathBuf>,
    /// Extra files/directories that can be neither read nor written (the
    /// daemon's actual auth dir and database when they are not at the default
    /// paths). The built-in credential list is always denied.
    pub secret_paths: Vec<PathBuf>,
    /// Root of the sandbox's private, writable state: tool caches
    /// (`cache/<tool>`) and `$TMPDIR` (`tmp/<workdir hash>`). `None` =
    /// `paths::data_dir()/sandbox`.
    pub state_dir: Option<PathBuf>,
}

impl Default for ExecRequest {
    fn default() -> Self {
        ExecRequest {
            command: String::new(),
            cwd: PathBuf::new(),
            workdir: PathBuf::new(),
            allow_network: false,
            timeout: DEFAULT_TIMEOUT,
            max_output: DEFAULT_MAX_OUTPUT,
            extra_write_paths: Vec::new(),
            env: Vec::new(),
            sandboxed: true,
            read_paths: Vec::new(),
            deny_unix_sockets: Vec::new(),
            secret_paths: Vec::new(),
            state_dir: None,
        }
    }
}

impl ExecRequest {
    /// `command` run in `workdir` with default limits.
    pub fn new(command: impl Into<String>, workdir: impl Into<PathBuf>) -> Self {
        let workdir = workdir.into();
        ExecRequest { command: command.into(), cwd: workdir.clone(), workdir, ..Default::default() }
    }
    pub fn timeout(mut self, t: Duration) -> Self {
        self.timeout = t;
        self
    }
    pub fn max_output(mut self, n: usize) -> Self {
        self.max_output = n;
        self
    }
    pub fn network(mut self, allow: bool) -> Self {
        self.allow_network = allow;
        self
    }
    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = cwd.into();
        self
    }
    /// Attribute the command (and its descendants) to `owner` for sub-zero:
    /// sets `MLC_SZ` in [`ExecRequest::env`] (an explicit tag there wins over
    /// the workdir-based default of [`subzero_owner`]).
    pub fn owner(mut self, owner: &ProcOwner) -> Self {
        self.env.retain(|(k, _)| k != ENV_TAG);
        let run = std::env::var(ENV_RUN).unwrap_or_default();
        self.env.push((ENV_TAG.to_string(), format!("{run}/{}", owner.tag())));
        self
    }
}

/// Who a command belongs to, for sub-zero: the owner of an `MLC_SZ` tag in
/// `req.env` if the spawner set one (see [`ExecRequest::owner`]); else the
/// agent whose working copy is the workdir (the daemon lays them out as
/// `…/work/<agent id>`); else `other:exec`.
pub fn subzero_owner(req: &ExecRequest) -> ProcOwner {
    if let Some((_, v)) = req.env.iter().rev().find(|(k, _)| k == ENV_TAG)
        && let Some((_, owner)) = parse_tag_value(v)
    {
        return owner;
    }
    let w = lexical(&req.workdir);
    if w.parent().and_then(|p| p.file_name()).is_some_and(|n| n == "work")
        && let Some(id) = w.file_name().and_then(|n| n.to_str()).and_then(|n| n.parse::<mlc_protocol::AgentId>().ok())
    {
        return ProcOwner::Agent(id);
    }
    ProcOwner::Other("exec".into())
}

/// Normalized signature of a command line for sub-zero's duration history
/// (the first simple command, e.g. `cargo test`). `None` if nothing parses.
pub fn command_signature(command: &str) -> Option<String> {
    let cmds = crate::parse::parse(command);
    let sig = crate::signature::signature(cmds.first()?);
    let sig = sig.trim();
    (!sig.is_empty()).then(|| sig.chars().take(120).collect())
}

/// The sub-zero tag variables for `req`: owner ([`subzero_owner`]), lifetime
/// `bounded`, deadline `started_ms + timeout`, signature. Variables the spawner
/// already put in `req.env` (other than the tag itself) are kept as given.
pub fn subzero_env(req: &ExecRequest, started_ms: mlc_protocol::Millis) -> Vec<(String, String)> {
    let owner = subzero_owner(req);
    let deadline = started_ms.saturating_add(req.timeout.as_millis().min(u64::MAX as u128) as u64);
    let sig = command_signature(&req.command);
    let mut env = tag_env_here(&owner, LifetimeKind::Bounded, Some(deadline), sig.as_deref());
    // Keep a run id the spawner chose explicitly.
    if let Some((_, v)) = req.env.iter().rev().find(|(k, _)| k == ENV_TAG) {
        env[0].1 = v.clone();
    }
    env.retain(|(k, _)| k == ENV_TAG || !req.env.iter().any(|(rk, _)| rk == k));
    env
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExecOutput {
    /// Exit status; `128 + signal` when killed by a signal (137 after a timeout kill).
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    /// stdout or stderr exceeded `max_output` and only the tail was kept.
    pub truncated: bool,
    pub duration: Duration,
}

#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    #[error("sandbox-exec is not available at {SANDBOX_EXEC}")]
    SandboxUnavailable,
    /// Linux: why this machine cannot enclose the command, for the owner.
    #[error("{0}")]
    Refused(String),
    #[error("working directory {0} does not exist")]
    NoCwd(PathBuf),
    #[error("refusing to sandbox with workdir {0:?}: it must be an absolute path below $HOME or a data dir, not / or $HOME")]
    BadWorkdir(PathBuf),
    #[error("spawning the command: {0}")]
    Spawn(#[from] std::io::Error),
}

/// Can commands be enclosed on this machine: is Seatbelt there, or on Linux, does a program really stay inside?
pub fn sandbox_available() -> bool {
    #[cfg(target_os = "linux")]
    return mlc_jail::ready().is_ok();
    #[cfg(not(target_os = "linux"))]
    Path::new(SANDBOX_EXEC).exists()
}

/// For the tests of every crate: is there a sandbox to try? Where Seatbelt is missing on another system they skip. On
/// Linux a missing sandbox is a failure, because agents would not run there either.
#[doc(hidden)]
pub fn there_for_a_test() -> bool {
    #[cfg(target_os = "linux")]
    if let Err(why) = mlc_jail::ready() {
        panic!("{why}");
    }
    let there = sandbox_available();
    if !there {
        eprintln!("sandbox-exec not available; skipping");
    }
    there
}

fn sbpl_str(p: &Path) -> String {
    let s = p.to_string_lossy();
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// A path and its canonical form (Seatbelt matches resolved paths, e.g. /private/var/…).
fn both_forms(p: &Path) -> Vec<PathBuf> {
    let lex = lexical(p);
    let mut v = vec![lex.clone()];
    if let Ok(c) = std::fs::canonicalize(&lex)
        && c != lex {
            v.push(c);
        }
    let s = lex.to_string_lossy().to_string();
    for (a, b) in [("/var/", "/private/var/"), ("/tmp", "/private/tmp"), ("/etc/", "/private/etc/")] {
        if let Some(rest) = s.strip_prefix(a) {
            let alt = PathBuf::from(format!("{b}{rest}"));
            if !v.contains(&alt) {
                v.push(alt);
            }
        }
    }
    v
}

/// Toolchain caches that builds need to write and that have no environment
/// override. Everything else (cargo, npm, go, gradle, pip, …) is redirected to
/// the private state dir by [`tool_env`] instead of writing to `$HOME`.
fn cache_dirs() -> Vec<PathBuf> {
    let Some(h) = home() else { return Vec::new() };
    [
        ".swiftpm",
        "Library/org.swift.swiftpm",
        "Library/Caches/org.swift.swiftpm",
        "Library/Developer/Xcode/DerivedData",
        "Library/Developer/CoreSimulator/Caches",
        ".dartServer",
    ]
    .iter()
    .map(|d| h.join(d))
    .collect()
}

/// The sandbox's private state directory.
pub fn state_dir(req: &ExecRequest) -> PathBuf {
    req.state_dir.clone().unwrap_or_else(|| mlc_protocol::paths::data_dir().join("sandbox"))
}

/// The private `$TMPDIR` of a workdir's sandbox (short: socket paths are limited to 104 bytes).
pub fn private_tmp(req: &ExecRequest) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    lexical(&req.workdir).hash(&mut h);
    state_dir(req).join("tmp").join(format!("{:012x}", h.finish() & 0xffff_ffff_ffff))
}

/// Environment that points package managers and build tools at the private
/// cache (`<state>/cache/<tool>`), so nothing in the user's own toolchain
/// directories (which other programs execute later) can be modified.
pub fn tool_env(req: &ExecRequest) -> Vec<(String, String)> {
    let cache = state_dir(req).join("cache");
    let c = |sub: &str| cache.join(sub).to_string_lossy().into_owned();
    let mut env: Vec<(String, String)> = [
        ("CARGO_HOME", "cargo"),
        ("npm_config_cache", "npm"),
        ("npm_config_devdir", "node-gyp"),
        // pnpm reads the first from version 11 on, the second before.
        ("pnpm_config_store_dir", "pnpm-store"),
        ("npm_config_store_dir", "pnpm-store"),
        ("YARN_CACHE_FOLDER", "yarn"),
        ("YARN_GLOBAL_FOLDER", "yarn-global"),
        ("BUN_INSTALL_CACHE_DIR", "bun"),
        ("DENO_DIR", "deno"),
        ("GOPATH", "go"),
        ("GOMODCACHE", "go/pkg/mod"),
        ("GOCACHE", "go-build"),
        ("PIP_CACHE_DIR", "pip"),
        ("UV_CACHE_DIR", "uv"),
        ("POETRY_CACHE_DIR", "poetry"),
        ("PIPENV_CACHE_DIR", "pipenv"),
        ("GRADLE_USER_HOME", "gradle"),
        ("XDG_CACHE_HOME", "xdg"),
        ("SCCACHE_DIR", "sccache"),
        ("CCACHE_DIR", "ccache"),
        ("HOMEBREW_CACHE", "homebrew"),
        ("NUGET_PACKAGES", "nuget"),
        ("PUB_CACHE", "pub"),
        ("GEM_SPEC_CACHE", "gem-specs"),
        ("BUNDLE_USER_HOME", "bundle"),
        ("TURBO_CACHE_DIR", "turbo"),
        ("PRE_COMMIT_HOME", "pre-commit"),
    ]
    .iter()
    .map(|(k, d)| (k.to_string(), c(d)))
    .collect();
    let m2 = format!("-Dmaven.repo.local={}", c("m2"));
    let maven = match std::env::var("MAVEN_OPTS") {
        Ok(v) if !v.is_empty() => format!("{v} {m2}"),
        _ => m2,
    };
    env.push(("MAVEN_OPTS".into(), maven));
    let tmp = private_tmp(req);
    let mut t = tmp.to_string_lossy().into_owned();
    t.push('/');
    env.push(("TMPDIR".into(), t));
    // Playwright / Puppeteer: the private browser registry and the headless Chromium launcher (`browsers.rs`).
    env.extend(crate::browsers::env(&state_dir(req)));
    env
}

/// Create the private dirs, carry over the user's cargo configuration
/// (registries, linkers: the copy is private, so editing it changes nothing
/// outside the sandbox) and prepare the headless Chromium ([`crate::browsers::prepare`]).
pub(crate) fn prepare_state(req: &ExecRequest) {
    let cache = state_dir(req).join("cache");
    let cargo = cache.join("cargo");
    let _ = std::fs::create_dir_all(&cargo);
    let _ = std::fs::create_dir_all(private_tmp(req));
    if let Some(h) = home() {
        let user_cargo = std::env::var_os("CARGO_HOME").map(PathBuf::from).unwrap_or_else(|| h.join(".cargo"));
        for f in ["config.toml", "config"] {
            let src = user_cargo.join(f);
            if src.is_file() && !crate::pathutil::is_secret_path(&src) {
                let _ = std::fs::copy(&src, cargo.join(f));
            }
        }
    }
    crate::browsers::prepare(&state_dir(req));
}

/// A directory that may be made writable: absolute, not `/`, not `$HOME` itself.
pub(crate) fn is_safe_writable_root(p: &Path) -> bool {
    if !p.is_absolute() {
        return false;
    }
    let l = lexical(p);
    l != Path::new("/") && home().is_none_or(|h| l != h)
}

/// Build the Seatbelt profile for a request.
pub fn profile(req: &ExecRequest) -> String {
    profile_guarded(req, &[])
}

/// [`profile`] plus `read_only` paths: directories (all their spellings) that can be read but never written, even
/// when a writable root (the workdir, a granted path) contains them. Used for a skill's pinned copy on the shelf.
pub fn profile_guarded(req: &ExecRequest, read_only: &[PathBuf]) -> String {
    let mut writable: Vec<PathBuf> = Vec::new();
    let add = |p: &Path, out: &mut Vec<PathBuf>| {
        if !is_safe_writable_root(p) {
            return;
        }
        for f in both_forms(p) {
            if !out.contains(&f) {
                out.push(f);
            }
        }
    };
    add(&req.workdir, &mut writable);
    if let Some(t) = std::env::var_os("TMPDIR") {
        let t = PathBuf::from(t);
        add(&t, &mut writable);
        // Per-user cache dir next to $TMPDIR (…/T → …/C), used by clang & co.
        if (t.file_name().is_some_and(|n| n == "T") || t.to_string_lossy().ends_with("/T/"))
            && let Some(parent) = lexical(&t).parent() {
                add(&parent.join("C"), &mut writable);
            }
    }
    add(Path::new("/private/tmp"), &mut writable);
    add(Path::new("/private/var/tmp"), &mut writable);
    let state = state_dir(req);
    add(&state.join("cache"), &mut writable);
    add(&state.join("tmp"), &mut writable);
    for c in cache_dirs() {
        add(&c, &mut writable);
    }
    for p in &req.extra_write_paths {
        add(p, &mut writable);
    }

    // Unix sockets: only those the command could have created itself.
    let mut sockets: Vec<PathBuf> = Vec::new();
    add(&req.workdir, &mut sockets);
    add(&private_tmp(req), &mut sockets);
    for p in &req.extra_write_paths {
        add(p, &mut sockets);
    }

    let mut sb = String::with_capacity(8192);
    sb.push_str("(version 1)\n(allow default)\n");
    // Writes: deny everywhere, then allow the workspace & co (later rules win).
    sb.push_str("(deny file-write*)\n(allow file-write*\n");
    for w in &writable {
        sb.push_str(&format!("  (subpath {})\n", sbpl_str(w)));
    }
    sb.push_str(
        "  (literal \"/dev/null\") (literal \"/dev/zero\") (literal \"/dev/stdout\") (literal \"/dev/stderr\")\n  \
         (literal \"/dev/dtracehelper\") (literal \"/dev/tty\") (regex #\"^/dev/fd/\"))\n",
    );
    // Git hooks of the workspace run later outside the sandbox (when the user commits).
    for w in both_forms(&req.workdir) {
        sb.push_str(&format!("(deny file-write* (subpath {}))\n", sbpl_str(&w.join(".git/hooks"))));
    }
    // Read-only guards (a skill's shelf): later rule, so it wins over every writable root above.
    let mut guarded: Vec<PathBuf> = Vec::new();
    for g in read_only {
        add_forms(g, &mut guarded);
    }
    if !guarded.is_empty() {
        sb.push_str("(deny file-write*\n");
        for g in &guarded {
            sb.push_str(&format!("  (subpath {})\n", sbpl_str(g)));
        }
        sb.push_str(")\n");
    }
    // Other terminals: no keystroke snooping or output injection.
    sb.push_str("(deny file-read* file-write* (regex #\"^/dev/(ttys|pty|tty[p-w])\"))\n");
    // Processes outside the sandbox (the daemon, the user's apps) can't be signalled.
    sb.push_str("(deny signal)\n(allow signal (target same-sandbox))\n");
    // No LaunchServices / Apple Events: `open`, `osascript` & co would run
    // programs or scripts outside the sandbox.
    sb.push_str(
        "(deny appleevent-send)\n\
         (deny mach-lookup\n  \
           (global-name \"com.apple.coreservices.launchservicesd\")\n  \
           (global-name \"com.apple.coreservices.appleevents\")\n  \
           (global-name \"com.apple.coreservices.quarantine-resolver\")\n  \
           (global-name-regex #\"^com\\.apple\\.lsd\\.\"))\n\
         (deny process-exec (literal \"/usr/bin/open\") (literal \"/usr/bin/osascript\") (literal \"/usr/bin/automator\")\n  \
           (literal \"/usr/bin/shortcuts\") (literal \"/usr/bin/lsappinfo\"))\n",
    );
    // Network.
    if !req.allow_network {
        sb.push_str("(deny network-outbound)\n(allow network-outbound (remote ip \"localhost:*\"))\n");
    }
    sb.push_str(
        "(deny network-outbound (remote unix-socket))\n\
         (allow network-outbound (remote unix-socket (path-literal \"/private/var/run/mDNSResponder\")))\n\
         (allow network-outbound (remote unix-socket (path-literal \"/private/var/run/syslog\")))\n",
    );
    for s in &sockets {
        sb.push_str(&format!("(allow network-outbound (remote unix-socket (subpath {})))\n", sbpl_str(s)));
    }
    // Never the daemon's control socket (an agent could approve itself), even
    // when it lives somewhere sockets are otherwise allowed.
    let mut deny_socks: Vec<PathBuf> = vec![mlc_protocol::paths::socket_path()];
    if let Some(s) = std::env::var_os("MLC_SOCKET") {
        deny_socks.push(PathBuf::from(s));
    }
    deny_socks.extend(req.deny_unix_sockets.iter().cloned());
    let mut denied: Vec<PathBuf> = Vec::new();
    for d in &deny_socks {
        add_forms(d, &mut denied);
    }
    for s in &denied {
        sb.push_str(&format!("(deny network-outbound (remote unix-socket (path-literal {})))\n", sbpl_str(s)));
    }
    // Credentials: no reads, no writes. Last, so they win over everything above.
    let mut secrets: Vec<PathBuf> = Vec::new();
    for s in secret_dirs().iter().chain(req.secret_paths.iter()) {
        add_forms(s, &mut secrets);
    }
    let mut dbs = vec![mlc_protocol::paths::db_path()];
    dbs.extend(req.secret_paths.iter().filter(|p| p.extension().is_some_and(|e| e == "db")).cloned());
    sb.push_str("(deny file-read* file-write*\n");
    for s in &secrets {
        sb.push_str(&format!("  (subpath {})\n", sbpl_str(s)));
    }
    for db in &dbs {
        for f in both_forms(db) {
            for suffix in ["-wal", "-shm", "-journal"] {
                sb.push_str(&format!("  (literal {})\n", sbpl_str(Path::new(&format!("{}{suffix}", f.display())))));
            }
        }
    }
    // The control socket file itself (no hard links / renames of it).
    for s in &denied {
        sb.push_str(&format!("  (literal {})\n", sbpl_str(s)));
    }
    sb.push_str(")\n");
    sb
}

/// `p` in all its spellings (lexical, canonical, /private aliases), deduplicated into `out`.
fn add_forms(p: &Path, out: &mut Vec<PathBuf>) {
    if !p.is_absolute() {
        return;
    }
    for f in both_forms(p) {
        if !out.contains(&f) {
            out.push(f);
        }
    }
}

/// Environment variables that look like credentials are not passed to commands.
pub fn is_secret_env(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    mlc_protocol::keys::is_credential_env(&n) || n == "SSH_AUTH_SOCK" || n.starts_with("MLC_SOCKET")
}

/// Keeps the last `max` bytes written to it.
struct Tail {
    buf: Vec<u8>,
    max: usize,
    total: usize,
}

impl Tail {
    fn new(max: usize) -> Self {
        Tail { buf: Vec::new(), max, total: 0 }
    }
    fn push(&mut self, data: &[u8]) {
        self.total += data.len();
        self.buf.extend_from_slice(data);
        if self.max > 0 && self.buf.len() > self.max.saturating_mul(2).max(8192) {
            let cut = self.buf.len() - self.max;
            self.buf.drain(..cut);
        }
    }
    fn finish(mut self) -> (String, bool) {
        let truncated = self.max > 0 && self.total > self.max;
        if truncated && self.buf.len() > self.max {
            let cut = self.buf.len() - self.max;
            self.buf.drain(..cut);
        }
        // Don't start in the middle of a UTF-8 sequence.
        if truncated {
            let skip = self.buf.iter().take(4).take_while(|b| (**b & 0xC0) == 0x80).count();
            self.buf.drain(..skip);
        }
        let body = String::from_utf8_lossy(&self.buf).into_owned();
        if truncated {
            (format!("[… {} bytes truncated …]\n{body}", self.total - self.buf.len()), true)
        } else {
            (body, false)
        }
    }
}

async fn read_tail<R: AsyncRead + Unpin>(mut r: R, max: usize) -> Tail {
    let mut tail = Tail::new(max);
    let mut chunk = vec![0u8; 16 * 1024];
    loop {
        match r.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => tail.push(&chunk[..n]),
        }
    }
    tail
}

fn kill_group(pgid: i32) {
    if pgid > 0 {
        // SAFETY: plain syscall; the group was created for this child (process_group(0)).
        unsafe {
            libc::killpg(pgid, libc::SIGKILL);
        }
    }
}

/// Kills the group of a command whose future is dropped before its end (the agent was cancelled or stopped):
/// `kill_on_drop` reaches the shell only, not what it started.
struct GroupGuard(i32);

impl GroupGuard {
    /// The command ended by itself: what it left running on purpose is not this guard's business.
    fn disarm(mut self) {
        self.0 = 0;
    }
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        kill_group(self.0);
    }
}

/// Run a command (sandboxed unless `req.sandboxed` is false).
pub async fn exec(req: ExecRequest) -> Result<ExecOutput, ExecError> {
    exec_guarded(req, &[]).await
}

/// [`exec`] with `read_only` directories the command can read but not write (see [`profile_guarded`]).
pub async fn exec_guarded(req: ExecRequest, read_only: &[PathBuf]) -> Result<ExecOutput, ExecError> {
    #[cfg(target_os = "linux")]
    {
        let mut last = String::new();
        for _ in 0..mlc_jail::TRIES {
            let out = run(&req, read_only).await?;
            if out.exit_code != 1 || out.timed_out || !out.stdout.is_empty() || !mlc_jail::never_started(&out.stderr) {
                return Ok(out);
            }
            last = out.stderr;
        }
        Err(ExecError::Refused(format!("The sandbox of the command did not start ({}).", last.trim())))
    }
    #[cfg(not(target_os = "linux"))]
    run(&req, read_only).await
}

/// The login shell under `sandbox-exec`.
#[cfg(not(target_os = "linux"))]
fn enclosed_shell(req: &ExecRequest, read_only: &[PathBuf], _cwd: &Path) -> Result<Command, ExecError> {
    if !sandbox_available() {
        return Err(ExecError::SandboxUnavailable);
    }
    prepare_state(req);
    let mut c = Command::new(SANDBOX_EXEC);
    c.arg("-p").arg(profile_guarded(req, read_only)).arg("/bin/bash").arg("-lc").arg(&req.command);
    Ok(c)
}

#[cfg(target_os = "linux")]
fn enclosed_shell(req: &ExecRequest, read_only: &[PathBuf], cwd: &Path) -> Result<Command, ExecError> {
    mlc_jail::ready()?;
    prepare_state(req);
    crate::enclosed::command(req, read_only, cwd)
}

async fn run(req: &ExecRequest, read_only: &[PathBuf]) -> Result<ExecOutput, ExecError> {
    let started = Instant::now();
    let sandboxed = req.sandboxed || cfg!(target_os = "linux");
    let cwd = if req.cwd.as_os_str().is_empty() { req.workdir.clone() } else { req.cwd.clone() };
    if !cwd.is_dir() {
        return Err(ExecError::NoCwd(cwd));
    }
    if sandboxed && !is_safe_writable_root(&req.workdir) {
        return Err(ExecError::BadWorkdir(req.workdir.clone()));
    }
    let mut cmd = if sandboxed {
        let mut c = enclosed_shell(req, read_only, &cwd)?;
        for (k, v) in tool_env(req) {
            c.env(k, v);
        }
        c
    } else {
        let mut c = Command::new("/bin/bash");
        c.arg("-lc").arg(&req.command);
        c
    };
    for (k, _) in std::env::vars_os() {
        let k = k.to_string_lossy();
        if is_secret_env(&k) {
            cmd.env_remove(k.as_ref());
        }
    }
    if !req.env.iter().any(|(k, _)| k == "PATH") {
        let path = tokio::task::spawn_blocking(login_path).await.ok().flatten();
        // The headless Chromium launcher (`chrome-headless-shell`) is a plain command.
        let launcher = crate::browsers::launcher(&state_dir(req));
        match (sandboxed && launcher.is_file(), path) {
            (true, path) => {
                let rest = path.or_else(|| std::env::var("PATH").ok()).unwrap_or_default();
                let dir = launcher.parent().unwrap_or(Path::new("/")).to_string_lossy().into_owned();
                cmd.env("PATH", merge_paths(&dir, &rest));
            }
            (false, Some(path)) => {
                cmd.env("PATH", path);
            }
            (false, None) => {}
        }
    }
    for (k, v) in &req.env {
        cmd.env(k, v);
    }
    // sub-zero attribution (after req.env: the computed tag is authoritative).
    let started_ms = mlc_protocol::now_ms();
    for (k, v) in subzero_env(req, started_ms) {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    // On Linux the sandbox has said both: the command leads a new session, and so a group with its own number.
    #[cfg(not(target_os = "linux"))]
    cmd.current_dir(&cwd).process_group(0);

    tracing::debug!(command = %req.command, cwd = %cwd.display(), sandboxed, network = req.allow_network, "exec");
    let mut child = cmd.spawn()?;
    let pgid = child.id().map(|p| p as i32).unwrap_or(0);
    let guard = GroupGuard(pgid);
    // The env tag of platform binaries (sandbox-exec, bash) is invisible to
    // other processes on macOS: report the child explicitly.
    if pgid > 0 {
        mlc_protocol::subzero::report_spawn(mlc_protocol::subzero::Spawned {
            pid: pgid as u32,
            owner: subzero_owner(req),
            lifetime: LifetimeKind::Bounded,
            deadline_ms: Some(started_ms.saturating_add(req.timeout.as_millis().min(u64::MAX as u128) as u64)),
            signature: command_signature(&req.command),
        });
    }
    let out_task = child.stdout.take().map(|s| tokio::spawn(read_tail(s, req.max_output)));
    let err_task = child.stderr.take().map(|s| tokio::spawn(read_tail(s, req.max_output)));

    let (status, timed_out) = match tokio::time::timeout(req.timeout, child.wait()).await {
        Ok(Ok(st)) => (Some(st), false),
        Ok(Err(e)) => return Err(ExecError::Spawn(e)), // the guard kills the group
        Err(_) => {
            kill_group(pgid);
            (child.wait().await.ok(), true)
        }
    };

    // Collect output. Background processes may hold the pipes open: give them a
    // short grace period, then kill the rest of the group.
    let collect = async |task: Option<tokio::task::JoinHandle<Tail>>, max: usize| -> Tail {
        let Some(mut task) = task else { return Tail::new(max) };
        match tokio::time::timeout(PIPE_GRACE, &mut task).await {
            Ok(Ok(t)) => t,
            Ok(Err(_)) => Tail::new(max),
            Err(_) => {
                kill_group(pgid);
                match tokio::time::timeout(Duration::from_secs(2), &mut task).await {
                    Ok(Ok(t)) => t,
                    _ => {
                        task.abort();
                        let mut t = Tail::new(max);
                        t.push(b"[output pipe held open by a process outside the group]\n");
                        t
                    }
                }
            }
        }
    };
    let (stdout_tail, stderr_tail) = tokio::join!(collect(out_task, req.max_output), collect(err_task, req.max_output));
    let (stdout, t1) = stdout_tail.finish();
    let (stderr, t2) = stderr_tail.finish();
    guard.disarm();

    let exit_code = match status {
        Some(st) => st.code().unwrap_or_else(|| 128 + st.signal().unwrap_or(0)),
        None => -1,
    };
    if timed_out {
        tracing::warn!(command = %req.command, timeout = ?req.timeout, "command timed out; process group killed");
    }
    Ok(ExecOutput {
        exit_code,
        stdout,
        stderr,
        timed_out,
        truncated: t1 || t2,
        duration: started.elapsed(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_keeps_the_end() {
        let mut t = Tail::new(10);
        for _ in 0..5000 {
            t.push(b"0123456789");
        }
        t.push(b"abcdefghij");
        let (s, tr) = t.finish();
        assert!(tr);
        assert!(s.ends_with("\nabcdefghij"), "{s}");
        let mut t = Tail::new(0);
        t.push(b"hello");
        assert_eq!(t.finish(), ("hello".to_string(), false));
    }

    #[test]
    fn profile_shape() {
        let req = ExecRequest::new("true", "/tmp/w");
        let p = profile(&req);
        assert!(p.starts_with("(version 1)"));
        assert!(p.contains("(subpath \"/private/tmp/w\")"));
        assert!(p.contains("(deny network-outbound)"));
        assert!(p.contains(".ssh"));
        assert!(p.contains("(deny signal)"));
        assert!(p.contains("(deny appleevent-send)"));
        assert!(p.contains("(deny network-outbound (remote unix-socket))"));
        assert!(!p.contains(".rustup"));
        assert!(!p.contains("\"/Users/") || !p.contains(".cargo/registry"));
        let p = profile(&req.clone().network(true));
        assert!(!p.contains("(deny network-outbound)\n"));
        assert!(p.contains("(deny network-outbound (remote unix-socket))"));
        let mut r = req.clone();
        r.deny_unix_sockets = vec![PathBuf::from("/opt/x/mlcd.sock")];
        r.secret_paths = vec![PathBuf::from("/opt/x/auth"), PathBuf::from("/opt/x/m.db")];
        let p = profile(&r);
        assert!(p.contains("(path-literal \"/opt/x/mlcd.sock\")"));
        assert!(p.contains("(subpath \"/opt/x/auth\")"));
        assert!(p.contains("(literal \"/opt/x/m.db-wal\")"));
    }

    #[test]
    fn merged_paths_keep_order_and_drop_relative_entries() {
        assert_eq!(merge_paths("/a:/b:.:bin:/c", "/b:/d:/a"), "/a:/b:/c:/d");
    }

    /// Is any process of this group left? A killed one that nobody waited for yet does not count.
    fn group_lives(pgid: i32) -> bool {
        let out = std::process::Command::new("ps").args(["-eo", "pgid=,stat="]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).lines().any(|l| {
            let mut w = l.split_whitespace();
            w.next() == Some(&pgid.to_string()) && w.next().is_some_and(|s| !s.starts_with('Z'))
        })
    }

    fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !f() {
            assert!(Instant::now() < end, "{what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// An agent stopped in the middle of a command: what the shell started goes too, not only the shell.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dropped_command_takes_its_whole_group_with_it() {
        let dir = tempfile::tempdir().unwrap();
        // Inside a sandbox of Linux `$$` is a number of its own. The group is the session, which the outside sees.
        let command = if cfg!(target_os = "linux") { "touch pid; sleep 297.5 & sleep 297.5; true" } else { "echo $$ > pid; sleep 300 & sleep 300; true" };
        let mut req = ExecRequest::new(command, dir.path());
        req.sandboxed = false;
        req.env.push(("PATH".into(), std::env::var("PATH").unwrap()));
        let run = tokio::spawn(exec(req));
        let file = dir.path().join("pid");
        #[cfg(target_os = "linux")]
        let group_of_sleep = || {
            let out = std::process::Command::new("ps").args(["-eo", "pgid=,args="]).output().unwrap();
            let s = String::from_utf8_lossy(&out.stdout).into_owned();
            s.lines().find(|l| l.ends_with("sleep 297.5") && !l.contains("bash")).and_then(|l| l.split_whitespace().next()?.parse().ok())
        };
        #[cfg(not(target_os = "linux"))]
        let group_of_sleep = || std::fs::read_to_string(&file).ok().and_then(|s| s.trim().parse().ok());
        let mut pgid = 0;
        wait_until("the command started", || {
            pgid = group_of_sleep().unwrap_or(0);
            pgid > 0 && file.exists()
        });
        assert!(group_lives(pgid));
        run.abort();
        let _ = run.await;
        wait_until("the group is gone", || !group_lives(pgid));
    }

    #[test]
    fn a_login_shell_with_a_program_in_the_background_still_answers() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let script = |name: &str, body: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p.display().to_string()
        };
        let started = Instant::now();
        let talks = script("talks", "sleep 300 & echo hello; PATH=/one:/two; eval \"$2\"");
        assert_eq!(path_of_shell(&talks, Duration::from_secs(20)).as_deref(), Some("/one:/two"));
        let mute = script("mute", "echo $$ > \"$0.pid\"; sleep 300 & sleep 300");
        assert_eq!(path_of_shell(&mute, Duration::from_secs(1)), None);
        assert!(started.elapsed() < Duration::from_secs(15), "{:?}", started.elapsed());
        let pgid: i32 = std::fs::read_to_string(format!("{mute}.pid")).unwrap().trim().parse().unwrap();
        wait_until("nothing of the shell is left", || !group_lives(pgid));
    }

    #[test]
    fn secret_env_names() {
        assert!(is_secret_env("OPENAI_API_KEY"));
        assert!(is_secret_env("GITHUB_TOKEN"));
        assert!(is_secret_env("TOKEN") && is_secret_env("SSH_AUTH_SOCK") && is_secret_env("MLC_SOCKET"));
        assert!(!is_secret_env("PATH"));
        assert!(!is_secret_env("CARGO_HOME"));
    }
}
