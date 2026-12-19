//! Bash daemons: `$MLC_HOME/daemons/<name>.bash`, enabled by a symlink in
//! `daemons/enabled/<name>`. Only enabled daemons may run without an end.
//!
//! Header (first comment block, any order):
//! ```bash
//! #!/usr/bin/env bash
//! # mlc: description="Malachite daemon" mem=2G cpu=2 restart=on-failure
//! exec "$MLC_BIN_DIR/mlcd" --socket "$MLC_HOME/mlcd.sock"
//! ```
//! Scripts run as `/bin/bash <script>` with `MLC_HOME`, `MLC_BIN_DIR`, `MLC_SZ_RUN`
//! and the tag env (`owner = daemon:<name>`, `lifetime = daemon`). Restart uses
//! exponential backoff (1s … 60s) and gives up after 5 failures in 2 minutes.
//!
//! Process handling: every daemon runs in its own process group. The runner
//! never reaps a daemon's leader before its group is empty (or SIGKILLed), so
//! the group id can't be reused while we may still signal it, and nothing the
//! script started in the background is left behind.
//!
//! ## `MLC_BIN_DIR` and stale daemons (docs/specs/updates.md §4.2, §9)
//! * `MLC_BIN_DIR` is resolved at **every** daemon start, never frozen: `releases/current/bin` (through the
//!   stable `current` link, not canonicalised to a versioned directory, so a later switch is picked up by the
//!   next start) when installed mode is in use, else the directory given to [`DaemonRunner::new`] (dev mode,
//!   exactly as before; it is never switched to installed mode implicitly).
//! * A daemon whose name is one of the release binaries (`mlcd`) records the executable it was started from
//!   (`DaemonInfo::binary`, canonical). It is **stale** while it runs and either that file is newer than the
//!   process start, or the binary a start would use now is a different file (`current` moved). A missing file
//!   is "unknown", never stale. One [`SzEvent::DaemonStale`] per stale episode (per process), not per scan.
//! * [`DaemonRunner::pause`] stops a daemon and keeps it down (release rollback restores the database while
//!   mlcd is not running); [`DaemonRunner::restart`] or [`DaemonRunner::resume`] ends the pause.

use anyhow::{Context, bail};
use mlc_protocol::Millis;
use mlc_protocol::subzero::*;
use mlc_release::manifest::BINARIES;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

/// Shipped `mlcd.bash` (written on install when missing, enabled with the user's OK).
pub const MLCD_SCRIPT: &str = include_str!("../assets/mlcd.bash");

/// First restart delay.
pub const BACKOFF_MIN_MS: u64 = 1_000;
/// Restart delay cap.
pub const BACKOFF_MAX_MS: u64 = 60_000;
/// Give up after this many failures within [`GIVE_UP_WINDOW_MS`].
pub const GIVE_UP_FAILURES: usize = 5;
pub const GIVE_UP_WINDOW_MS: u64 = 120_000;
/// TERM → KILL grace when a daemon is disabled / restarted / leaves leftovers.
pub const STOP_GRACE_MS: u64 = 5_000;
/// A daemon log is rotated to `<name>.log.1` once it grows past this.
pub const LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;
/// A daemon that ran this long before exiting starts its backoff over.
const STABLE_UPTIME_MS: u64 = 60_000;
/// How often a running daemon's log size is checked.
const LOG_CHECK_MS: u64 = 5_000;

const KNOWN_KEYS: &str = "description, mem, cpu, restart";

// ───────────────────────────── header ─────────────────────────────

/// Parse the `# mlc: key=value …` line(s) of the leading comment block.
/// No header → defaults. Values may be `"double quoted"` (with `\"` / `\\`
/// escapes) or `'single quoted'`.
pub fn parse_header(script: &str) -> anyhow::Result<DaemonHeader> {
    let mut h = DaemonHeader::default();
    let mut seen = BTreeSet::new();
    for (i, line) in script.lines().enumerate() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("#!") {
            continue;
        }
        let Some(comment) = t.strip_prefix('#') else { break };
        let body = comment.trim_start_matches('#').trim_start();
        let Some(rest) = body.strip_prefix("mlc:") else { continue };
        let pairs = split_pairs(rest).with_context(|| format!("daemon header, line {}", i + 1))?;
        for (k, v) in pairs {
            if !seen.insert(k.clone()) {
                bail!("daemon header, line {}: duplicate key `{k}`", i + 1);
            }
            apply_pair(&mut h, &k, &v).with_context(|| format!("daemon header, line {}", i + 1))?;
        }
    }
    Ok(h)
}

fn apply_pair(h: &mut DaemonHeader, k: &str, v: &str) -> anyhow::Result<()> {
    match k {
        "description" => h.description = Some(v.to_string()).filter(|s| !s.is_empty()),
        "mem" => h.mem_bytes = Some(parse_mem(v)?),
        "cpu" => {
            let c: f32 = v.parse().map_err(|_| anyhow::anyhow!("cpu=`{v}`: expected a number of cores, e.g. cpu=2 or cpu=0.5"))?;
            if !c.is_finite() || c <= 0.0 {
                bail!("cpu=`{v}`: must be a positive number of cores");
            }
            h.cpu_cores = Some(c);
        }
        "restart" => {
            h.restart = match v {
                "always" => RestartPolicy::Always,
                "on-failure" | "on_failure" => RestartPolicy::OnFailure,
                "never" | "no" => RestartPolicy::Never,
                _ => bail!("restart=`{v}`: expected always, on-failure or never"),
            }
        }
        _ => bail!("unknown key `{k}` (known keys: {KNOWN_KEYS})"),
    }
    Ok(())
}

/// `512M`, `2G`, `1.5GiB`, `4096` (bytes). Binary units (K = 1024).
pub fn parse_mem(v: &str) -> anyhow::Result<u64> {
    let err = || anyhow::anyhow!("mem=`{v}`: expected a size like 512M, 2G or 1.5G");
    let s = v.trim();
    let split = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: f64 = num.parse().map_err(|_| err())?;
    let mult: u64 = match unit.to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        "t" | "tb" | "tib" => 1 << 40,
        _ => return Err(err()),
    };
    let bytes = n * mult as f64;
    if !bytes.is_finite() || bytes < 1.0 || bytes > u64::MAX as f64 {
        return Err(err());
    }
    Ok(bytes as u64)
}

fn split_pairs(s: &str) -> anyhow::Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    let mut it = s.chars().peekable();
    loop {
        while it.peek().is_some_and(|c| c.is_whitespace()) {
            it.next();
        }
        if it.peek().is_none() {
            return Ok(out);
        }
        let mut key = String::new();
        while let Some(&c) = it.peek() {
            if c == '=' || c.is_whitespace() {
                break;
            }
            key.push(c);
            it.next();
        }
        if it.next() != Some('=') {
            bail!("expected key=value, got `{key}` (known keys: {KNOWN_KEYS})");
        }
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_lowercase() || c == '_' || c == '-') {
            bail!("invalid key `{key}` (known keys: {KNOWN_KEYS})");
        }
        let mut val = String::new();
        match it.peek().copied() {
            Some(q @ ('"' | '\'')) => {
                it.next();
                let mut closed = false;
                while let Some(c) = it.next() {
                    if c == q {
                        closed = true;
                        break;
                    }
                    if c == '\\' && q == '"' {
                        match it.next() {
                            Some(e) => val.push(e),
                            None => break,
                        }
                    } else {
                        val.push(c);
                    }
                }
                if !closed {
                    bail!("unterminated quote in value of `{key}`");
                }
                if it.peek().is_some_and(|c| !c.is_whitespace()) {
                    bail!("expected a space after the quoted value of `{key}`");
                }
            }
            _ => {
                while let Some(&c) = it.peek() {
                    if c.is_whitespace() {
                        break;
                    }
                    val.push(c);
                    it.next();
                }
            }
        }
        out.push((key, val));
    }
}

/// Quote `s` for bash (single quotes unless it is plainly safe).
pub fn shell_quote(s: &str) -> String {
    let safe = !s.is_empty()
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '=' | '+' | ',' | '@' | '%'));
    if safe { s.to_string() } else { format!("'{}'", s.replace('\'', r"'\''")) }
}

fn header_quote(s: &str) -> String {
    let one_line: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    format!("\"{}\"", one_line.replace('\\', r"\\").replace('"', "\\\""))
}

// ───────────────────────────── set ─────────────────────────────

pub struct DaemonSet {
    pub dir: PathBuf,
    pub enabled_dir: PathBuf,
}

impl DaemonSet {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        let dir = dir.into();
        Self { enabled_dir: dir.join("enabled"), dir }
    }

    /// All scripts with header + enabled flag (`running`/`restarts` filled by the runner).
    /// A script whose header doesn't parse is listed with the default header
    /// (see [`list_checked`](Self::list_checked) for the error).
    pub fn list(&self) -> anyhow::Result<Vec<DaemonInfo>> {
        Ok(self.list_checked()?.into_iter().map(|(i, _)| i).collect())
    }

    /// [`list`](Self::list) plus each script's header error, if any.
    pub fn list_checked(&self) -> anyhow::Result<Vec<(DaemonInfo, Option<String>)>> {
        let rd = match fs::read_dir(&self.dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", self.dir.display())),
        };
        let mut out = Vec::new();
        for entry in rd {
            let entry = entry?;
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str().and_then(|f| f.strip_suffix(".bash")) else { continue };
            if !valid_name(name) || !entry.path().is_file() {
                continue;
            }
            out.push(self.info_lenient(name));
        }
        out.sort_by(|a, b| a.0.name.cmp(&b.0.name));
        Ok(out)
    }

    pub fn enable(&self, name: &str) -> anyhow::Result<DaemonInfo> {
        let info = self.info_strict(name)?;
        fs::create_dir_all(&self.enabled_dir).with_context(|| format!("creating {}", self.enabled_dir.display()))?;
        let link = self.enabled_dir.join(name);
        let target = PathBuf::from(format!("../{name}.bash"));
        match fs::symlink_metadata(&link) {
            Ok(m) if m.file_type().is_symlink() && fs::read_link(&link).ok().as_ref() == Some(&target) => {}
            Ok(m) if m.is_dir() => bail!("{} is a directory, not an enable link", link.display()),
            Ok(_) => {
                fs::remove_file(&link)?;
                std::os::unix::fs::symlink(&target, &link)?;
            }
            Err(_) => std::os::unix::fs::symlink(&target, &link)
                .with_context(|| format!("creating {}", link.display()))?,
        }
        Ok(DaemonInfo { enabled: true, ..info })
    }

    /// Idempotent. Stopping the process is the runner's job (next tick).
    pub fn disable(&self, name: &str) -> anyhow::Result<DaemonInfo> {
        if !valid_name(name) {
            bail!("invalid daemon name `{name}` (expected [a-z0-9][a-z0-9_-]{{0,31}})");
        }
        let link = self.enabled_dir.join(name);
        match fs::symlink_metadata(&link) {
            Ok(m) if !m.is_dir() => fs::remove_file(&link).with_context(|| format!("removing {}", link.display()))?,
            _ => {}
        }
        if !self.script_path(name).is_file() {
            bail!("no daemon `{name}` ({} does not exist)", self.script_path(name).display());
        }
        Ok(DaemonInfo { enabled: false, ..self.info_lenient(name).0 })
    }

    /// Write `mlcd.bash` if missing (does not enable it). Never overwrites user edits.
    pub fn ensure_defaults(&self) -> anyhow::Result<()> {
        fs::create_dir_all(&self.dir).with_context(|| format!("creating {}", self.dir.display()))?;
        match write_new_executable(&self.script_path("mlcd"), MLCD_SCRIPT) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(e).context("writing mlcd.bash"),
        }
    }

    /// Write a disabled script that runs `argv` (PromoteToDaemon). Refuses to overwrite.
    pub fn write_promoted(&self, name: &str, argv: &[String]) -> anyhow::Result<PathBuf> {
        if !valid_name(name) {
            bail!("invalid daemon name `{name}` (expected [a-z0-9][a-z0-9_-]{{0,31}})");
        }
        if argv.is_empty() {
            bail!("cannot promote a process without an argv");
        }
        let cmdline = argv.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ");
        let mut summary: String = argv.join(" ");
        if summary.chars().count() > 80 {
            summary = summary.chars().take(77).collect::<String>() + "...";
        }
        let script = format!(
            "#!/usr/bin/env bash\n\
             # mlc: description={} restart=on-failure\n\
             #\n\
             # Promoted from a running process by sub-zero. Not enabled yet: enable it\n\
             # (daemons/enabled/{name}) to let it run without an end. Edit freely.\n\
             exec {cmdline}\n",
            header_quote(&format!("Promoted: {summary}")),
        );
        fs::create_dir_all(&self.dir).with_context(|| format!("creating {}", self.dir.display()))?;
        let path = self.script_path(name);
        write_new_executable(&path, &script).map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                anyhow::anyhow!("daemon `{name}` already exists ({}); pick another name", path.display())
            } else {
                anyhow::Error::new(e).context(format!("writing {}", path.display()))
            }
        })?;
        Ok(path)
    }

    pub fn script_path(&self, name: &str) -> PathBuf { self.dir.join(format!("{name}.bash")) }

    /// True when `daemons/enabled/<name>` exists (as a link or file).
    pub fn is_enabled(&self, name: &str) -> bool { fs::symlink_metadata(self.enabled_dir.join(name)).is_ok() }

    fn info_strict(&self, name: &str) -> anyhow::Result<DaemonInfo> {
        if !valid_name(name) {
            bail!("invalid daemon name `{name}` (expected [a-z0-9][a-z0-9_-]{{0,31}})");
        }
        let path = self.script_path(name);
        let text = fs::read_to_string(&path).with_context(|| format!("no daemon `{name}` ({})", path.display()))?;
        let header = parse_header(&text).with_context(|| format!("{}", path.display()))?;
        Ok(DaemonInfo {
            name: name.into(),
            enabled: self.is_enabled(name),
            path,
            header,
            running: None,
            restarts: 0,
            last_exit: None,
            stale: false,
            binary: None,
        })
    }

    fn info_lenient(&self, name: &str) -> (DaemonInfo, Option<String>) {
        match self.info_strict(name) {
            Ok(i) => (i, None),
            Err(e) => (DaemonInfo {
                name: name.into(),
                path: self.script_path(name),
                enabled: self.is_enabled(name),
                header: DaemonHeader::default(),
                running: None,
                restarts: 0,
                last_exit: None,
                stale: false,
                binary: None,
            }, Some(format!("{e:#}"))),
        }
    }
}

fn write_new_executable(path: &Path, contents: &str) -> io::Result<()> {
    let mut f = OpenOptions::new().write(true).create_new(true).mode(0o755).open(path)?;
    f.write_all(contents.as_bytes())?;
    // `mode` is filtered by the umask; make sure it's executable as documented.
    f.set_permissions(fs::Permissions::from_mode(0o755))?;
    f.sync_all()
}

/// Names are `[a-z0-9][a-z0-9_-]{0,31}`.
pub fn valid_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 32
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|&c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-')
}

// ───────────────────────────── runner ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StopReason {
    /// Disabled (or its script was removed).
    Disabled,
    /// Manual restart: start again right after it's gone.
    Restart,
    /// The leader exited on its own; cleaning up what it left in its group.
    Leftovers,
}

struct Stop {
    reason: StopReason,
    /// Filled by the next tick when the stop was requested outside of one.
    kill_at: Option<Millis>,
    /// TERM sent to the group.
    termed: bool,
    killed: bool,
}

/// A spawned leader that has not been reaped yet.
struct Live {
    child: Child,
    key: ProcKey,
    started_ms: Millis,
    /// Leader exited (still a zombie: its pid/pgid can't be reused).
    exit: Option<ProcState>,
    exit_ms: Option<Millis>,
    stop: Option<Stop>,
    log_path: PathBuf,
    log_checked_ms: Millis,
    /// The executable this process was started from (canonical), for the release binaries only.
    binary: Option<PathBuf>,
}

#[derive(Default)]
struct Slot {
    live: Option<Live>,
    started_once: bool,
    restarts: u32,
    last_exit: Option<ProcState>,
    consecutive: u32,
    failures: VecDeque<Millis>,
    next_start: Option<Millis>,
    gave_up: bool,
    /// Exited and the policy says not to restart (until re-enabled / restarted).
    finished: bool,
    was_enabled: bool,
    start_now: bool,
    /// Last header error seen (warned once per change).
    header_error: Option<String>,
    /// Kept down on purpose ([`DaemonRunner::pause`]): never started until `resume` / `restart`.
    paused: bool,
    /// The process whose stale episode was already announced.
    stale_for: Option<ProcKey>,
}

impl Slot {
    fn reset_policy(&mut self) {
        self.gave_up = false;
        self.finished = false;
        self.consecutive = 0;
        self.failures.clear();
        self.next_start = None;
    }
}

/// Runs enabled daemons and restarts them per policy. Driven by the supervisor's tick.
pub struct DaemonRunner {
    set: DaemonSet,
    bin_dir: PathBuf,
    run: String,
    data_dir: PathBuf,
    slots: BTreeMap<String, Slot>,
    /// After `stop_all`: never start anything again.
    halted: bool,
}

/// What the runner wants the supervisor to know after a tick.
#[derive(Clone, Debug, Default)]
pub struct RunnerDelta {
    /// (name, pid) of daemons just (re)started — adopt them in the proc table.
    pub started: Vec<(String, u32)>,
    pub changed: Vec<DaemonInfo>,
    /// Events the runner raises itself (`SzEvent::DaemonStale`): the supervisor publishes them.
    pub events: Vec<SzEvent>,
}

impl DaemonRunner {
    /// `bin_dir` = directory holding `mlcd`, `mlc`, … : what `MLC_BIN_DIR` is in **dev mode**. In installed mode
    /// (`releases/current` exists) every start exports `releases/current/bin` instead ([`resolved_bin_dir`](Self::resolved_bin_dir)).
    pub fn new(set: DaemonSet, bin_dir: PathBuf, run: String) -> Self {
        let data_dir = set.dir.parent().map(Path::to_path_buf).unwrap_or_else(|| set.dir.clone());
        Self { set, bin_dir, run, data_dir, slots: BTreeMap::new(), halted: false }
    }

    /// Start missing enabled daemons, restart exited ones (policy + backoff),
    /// stop disabled ones (graduated: TERM, KILL after 5s).
    pub fn tick(&mut self, now: Millis) -> RunnerDelta {
        let mut delta = RunnerDelta::default();
        let mut changed = BTreeSet::new();

        // What's on disk. On a read error keep the previous decisions (don't stop everything).
        let listed: Option<BTreeMap<String, DaemonInfo>> = match self.set.list_checked() {
            Ok(v) => {
                for (i, err) in &v {
                    let slot = self.slots.entry(i.name.clone()).or_default();
                    if *err != slot.header_error {
                        if let Some(e) = err {
                            tracing::warn!("daemon {}: {e}; using the default header", i.name);
                        }
                        slot.header_error = err.clone();
                    }
                }
                Some(v.into_iter().map(|(i, _)| (i.name.clone(), i)).collect())
            }
            Err(e) => {
                tracing::warn!("daemons: {e:#}");
                None
            }
        };
        if let Some(listed) = &listed {
            for (name, info) in listed {
                let slot = self.slots.entry(name.clone()).or_default();
                if info.enabled && !slot.was_enabled {
                    slot.reset_policy();
                }
                if info.enabled != slot.was_enabled {
                    changed.insert(name.clone());
                }
                slot.was_enabled = info.enabled;
            }
            for (name, slot) in self.slots.iter_mut() {
                if !listed.contains_key(name) && slot.was_enabled {
                    slot.was_enabled = false;
                    changed.insert(name.clone());
                }
            }
        }

        let names: Vec<String> = self.slots.keys().cloned().collect();
        for name in names {
            let paused = self.slots.get(&name).is_some_and(|s| s.paused);
            let (desired, header) = match &listed {
                Some(l) => match l.get(&name) {
                    Some(i) => (i.enabled && !self.halted && !paused, i.header.clone()),
                    None => (false, DaemonHeader::default()),
                },
                None => {
                    let s = &self.slots[&name];
                    (s.was_enabled && !self.halted && !paused, self.set.info_lenient(&name).0.header)
                }
            };
            if self.step_live(&name, now, desired, &header) {
                changed.insert(name.clone());
            }
            let slot = self.slots.get_mut(&name).expect("slot");
            let due = slot.next_start.is_none_or(|t| now >= t);
            if slot.live.is_none() && desired && (slot.start_now || (!slot.gave_up && !slot.finished && due)) {
                let path = self.set.script_path(&name);
                // Resolved at every start: a switched `current` is picked up by the next one.
                let bin_dir = self.resolved_bin_dir();
                match spawn_daemon(&name, &path, &self.data_dir, &bin_dir, &self.run, now) {
                    Ok(live) => {
                        let slot = self.slots.get_mut(&name).expect("slot");
                        if slot.started_once {
                            slot.restarts += 1;
                        }
                        slot.started_once = true;
                        slot.start_now = false;
                        slot.next_start = None;
                        delta.started.push((name.clone(), live.key.pid));
                        tracing::info!("daemon {name}: started pid {}", live.key.pid);
                        slot.live = Some(live);
                    }
                    Err(e) => {
                        tracing::warn!("daemon {name}: failed to start: {e:#}");
                        let slot = self.slots.get_mut(&name).expect("slot");
                        slot.start_now = false;
                        let exit = ProcState::Exited { code: Some(127), signal: None };
                        slot.last_exit = Some(exit);
                        record_failure(&name, slot, now, now);
                    }
                }
                changed.insert(name.clone());
            }
            if self.note_staleness(&name, &mut delta.events) {
                changed.insert(name.clone());
            }
        }

        // Forget scripts that are gone and no longer running.
        if let Some(listed) = &listed {
            self.slots.retain(|n, s| listed.contains_key(n) || s.live.is_some());
        }

        delta.changed = self.info().into_iter().filter(|i| changed.contains(&i.name)).collect();
        delta
    }

    /// Advance one live daemon's state. Returns true when something visible changed.
    fn step_live(&mut self, name: &str, now: Millis, desired: bool, header: &DaemonHeader) -> bool {
        let slot = self.slots.get_mut(name).expect("slot");
        let Some(live) = slot.live.as_mut() else { return false };
        let mut changed = false;
        let pgid = live.key.pid;

        if live.exit.is_none() {
            live.exit = peek_exit(pgid);
            changed |= live.exit.is_some();
        }
        if live.exit.is_some() && live.exit_ms.is_none() {
            live.exit_ms = Some(now);
        }
        if let Some(stop) = live.stop.as_mut()
            && stop.kill_at.is_none()
        {
            stop.kill_at = Some(now + STOP_GRACE_MS);
        }

        if live.exit.is_none() {
            // Leader alive.
            if !desired && live.stop.is_none() {
                tracing::info!("daemon {name}: disabled, stopping (TERM)");
                signal_group(pgid, libc::SIGTERM);
                live.stop = Some(Stop {
                    reason: StopReason::Disabled,
                    kill_at: Some(now + STOP_GRACE_MS),
                    termed: true,
                    killed: false,
                });
                changed = true;
            }
            if let Some(stop) = live.stop.as_mut()
                && !stop.killed
                && stop.kill_at.is_some_and(|t| now >= t)
            {
                tracing::warn!("daemon {name}: still running {STOP_GRACE_MS} ms after TERM, sending KILL");
                signal_group(pgid, libc::SIGKILL);
                stop.killed = true;
            }
            if now.saturating_sub(live.log_checked_ms) >= LOG_CHECK_MS {
                live.log_checked_ms = now;
                truncate_log_if_big(&live.log_path);
            }
            return changed;
        }

        // Leader exited: make sure its group is empty before reaping.
        if group_alive(pgid) {
            let stop = live.stop.get_or_insert(Stop {
                reason: StopReason::Leftovers,
                kill_at: Some(now + STOP_GRACE_MS),
                termed: false,
                killed: false,
            });
            if !stop.termed {
                tracing::info!("daemon {name}: exited, terminating what it left in its process group");
                signal_group(pgid, libc::SIGTERM);
                stop.termed = true;
                return changed;
            }
            if !stop.kill_at.is_some_and(|t| now >= t) {
                return changed;
            }
            signal_group(pgid, libc::SIGKILL);
        }

        // Reap.
        let mut live = slot.live.take().expect("live");
        let _ = live.child.try_wait();
        let exit = live.exit.clone().expect("exited");
        let exit_ms = live.exit_ms.unwrap_or(now);
        slot.last_exit = Some(exit.clone());
        let reason = live.stop.as_ref().map(|s| s.reason);
        tracing::info!("daemon {name}: exited {exit:?}");
        match reason {
            Some(StopReason::Disabled) => {}
            Some(StopReason::Restart) => {
                slot.reset_policy();
                slot.start_now = true;
            }
            None | Some(StopReason::Leftovers) => {
                if desired {
                    let failed = !matches!(exit, ProcState::Exited { code: Some(0), signal: None });
                    let restart = match header.restart {
                        RestartPolicy::Always => true,
                        RestartPolicy::OnFailure => failed,
                        RestartPolicy::Never => false,
                    };
                    if restart {
                        if exit_ms.saturating_sub(live.started_ms) >= STABLE_UPTIME_MS {
                            slot.consecutive = 0;
                        }
                        record_failure(name, slot, now, exit_ms);
                    } else {
                        slot.finished = true;
                    }
                }
            }
        }
        true
    }

    /// A daemon's process exited (from the proc table / kqueue). Only notes
    /// it; the next tick cleans up its group, reaps it and applies the policy.
    pub fn on_exit(&mut self, pid: u32, _state: &ProcState) {
        for slot in self.slots.values_mut() {
            if let Some(live) = slot.live.as_mut()
                && live.key.pid == pid
                && live.exit.is_none()
            {
                live.exit = peek_exit(pid);
            }
        }
    }

    /// Stop (TERM, KILL after 5s) and start again, clearing backoff / give-up.
    pub fn restart(&mut self, name: &str) -> anyhow::Result<()> {
        if !self.set.script_path(name).is_file() {
            bail!("no daemon `{name}`");
        }
        if !self.set.is_enabled(name) {
            bail!("daemon `{name}` is not enabled; enable it first");
        }
        if self.halted {
            bail!("sub-zero is shutting down");
        }
        let slot = self.slots.entry(name.to_string()).or_default();
        slot.reset_policy();
        slot.paused = false;
        match slot.live.as_mut() {
            Some(live) if live.exit.is_none() => match live.stop.as_mut() {
                Some(stop) => stop.reason = StopReason::Restart,
                None => {
                    signal_group(live.key.pid, libc::SIGTERM);
                    live.stop = Some(Stop { reason: StopReason::Restart, kill_at: None, termed: true, killed: false });
                }
            },
            Some(live) => match live.stop.as_mut() {
                Some(stop) => stop.reason = StopReason::Restart,
                None => {
                    live.stop = Some(Stop { reason: StopReason::Restart, kill_at: None, termed: false, killed: false })
                }
            },
            None => slot.start_now = true,
        }
        Ok(())
    }

    pub fn info(&self) -> Vec<DaemonInfo> {
        let mut out: Vec<DaemonInfo> = self.set.list().unwrap_or_default();
        for (name, slot) in &self.slots {
            if slot.live.is_some() && !out.iter().any(|i| &i.name == name) {
                out.push(DaemonInfo {
                    name: name.clone(),
                    path: self.set.script_path(name),
                    enabled: false,
                    header: DaemonHeader::default(),
                    running: None,
                    restarts: 0,
                    last_exit: None,
                    stale: false,
                    binary: None,
                });
            }
        }
        let bin_dir = self.resolved_bin_dir();
        for info in &mut out {
            let slot = self.slots.get(&info.name);
            if let Some(slot) = slot {
                info.running = slot.live.as_ref().filter(|l| l.exit.is_none()).map(|l| l.key);
                info.restarts = slot.restarts;
                info.last_exit = slot.live.as_ref().and_then(|l| l.exit.clone()).or_else(|| slot.last_exit.clone());
            }
            // The executable of a live process is the one it was started from; otherwise the one a start would use.
            let live = slot.and_then(|s| s.live.as_ref()).filter(|l| l.exit.is_none());
            info.binary = match live {
                Some(l) => l.binary.clone(),
                None => canonical_binary(&bin_dir, &info.name).or_else(|| BINARIES.contains(&info.name.as_str()).then(|| bin_dir.join(&info.name))),
            };
            info.stale = live.is_some_and(|l| self.staleness(&info.name, l).is_some());
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// The directory a daemon started now gets as `MLC_BIN_DIR`: `releases/current/bin` (through the `current`
    /// link) in installed mode, else the directory given at construction (dev mode). Looked up on every call.
    pub fn resolved_bin_dir(&self) -> PathBuf {
        mlc_release::layout::current_bin_dir(&self.data_dir).unwrap_or_else(|| self.bin_dir.clone())
    }

    /// Why `live` (daemon `name`) runs outdated code, if it does: its executable is newer than the process, or a
    /// start now would use another file. Unknown (no recorded binary, file gone) is not stale.
    fn staleness(&self, name: &str, live: &Live) -> Option<Staleness> {
        // A process that is already on its way out (a restart or a stop was requested) is being replaced: that is
        // the cure, not a state to announce.
        if live.exit.is_some() || live.stop.is_some() {
            return None;
        }
        let started_from = live.binary.as_ref()?;
        let mtime_us = mtime_us_of(started_from)?;
        let since_us = if live.key.start_us > 0 { live.key.start_us } else { live.started_ms.saturating_mul(1000) };
        let replaced = mtime_us > since_us;
        let now_resolved = canonical_binary(&self.resolved_bin_dir(), name);
        let moved = now_resolved.as_ref().is_some_and(|p| p != started_from);
        if !replaced && !moved {
            return None;
        }
        let shown_us = if moved { now_resolved.as_deref().and_then(mtime_us_of).unwrap_or(mtime_us) } else { mtime_us };
        Some(Staleness { running_since_ms: since_us / 1000, binary_mtime_ms: shown_us / 1000 })
    }

    /// Track the stale episode of `name`'s current process: one event when it begins, the episode ends when the
    /// process goes away (or stops being stale). True when the visible state changed.
    fn note_staleness(&mut self, name: &str, events: &mut Vec<SzEvent>) -> bool {
        let found = self
            .slots
            .get(name)
            .and_then(|slot| slot.live.as_ref())
            .and_then(|live| self.staleness(name, live).map(|s| (live.key, s)));
        let Some(slot) = self.slots.get_mut(name) else { return false };
        match found {
            Some((key, s)) if slot.stale_for != Some(key) => {
                slot.stale_for = Some(key);
                tracing::warn!("daemon {name}: runs a binary that was replaced on disk; restart it to run the current one");
                events.push(SzEvent::DaemonStale { name: name.to_string(), running_since_ms: s.running_since_ms, binary_mtime_ms: s.binary_mtime_ms });
                true
            }
            None if slot.stale_for.is_some() => {
                slot.stale_for = None;
                true
            }
            _ => false,
        }
    }

    /// Stop `name` (TERM, KILL after the grace, like a disable; the enable link is untouched) and keep it down
    /// until [`resume`](Self::resume) or [`restart`](Self::restart). Idempotent.
    pub fn pause(&mut self, name: &str) {
        let slot = self.slots.entry(name.to_string()).or_default();
        slot.paused = true;
        slot.start_now = false;
        if let Some(live) = slot.live.as_mut()
            && let Some(stop) = live.stop.as_mut()
        {
            // A restart already under way must not start it again after it is gone.
            stop.reason = StopReason::Disabled;
        }
    }

    /// Undo [`pause`](Self::pause): start `name` again now (policy and backoff reset).
    pub fn resume(&mut self, name: &str) -> anyhow::Result<()> {
        if !self.slots.get(name).is_some_and(|s| s.paused) {
            return Ok(());
        }
        self.restart(name)
    }

    /// No process of `name` is left (leader reaped, group empty).
    pub fn is_down(&self, name: &str) -> bool {
        self.slots.get(name).is_none_or(|s| s.live.is_none())
    }

    /// True when `name` crashed too often and is no longer restarted (until
    /// `restart` or re-enable). Its last exit is in `DaemonInfo::last_exit`.
    pub fn gave_up(&self, name: &str) -> bool { self.slots.get(name).is_some_and(|s| s.gave_up) }

    /// `<data_dir>/subzero/<name>.log`: the daemon's stdout + stderr.
    pub fn log_path(&self, name: &str) -> PathBuf { log_path(&self.data_dir, name) }

    /// TERM every daemon, KILL after `grace` (shutdown). Blocks at most
    /// `grace` + ~2s. Afterwards the runner never starts anything again.
    pub fn stop_all(&mut self, grace: Duration) {
        self.halted = true;
        let start = Instant::now();
        for (name, slot) in &mut self.slots {
            if let Some(live) = slot.live.as_mut() {
                tracing::info!("daemon {name}: stopping (shutdown)");
                signal_group(live.key.pid, libc::SIGTERM);
            }
        }
        loop {
            self.reap_finished_groups();
            if self.slots.values().all(|s| s.live.is_none()) || start.elapsed() >= grace {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut pending = false;
        for (name, slot) in &mut self.slots {
            if let Some(live) = slot.live.as_mut() {
                tracing::warn!("daemon {name}: still running after {grace:?}, sending KILL");
                signal_group(live.key.pid, libc::SIGKILL);
                pending = true;
            }
        }
        if pending {
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(2) {
                self.reap_finished_groups();
                if self.slots.values().all(|s| s.live.is_none()) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            // KILLed leaders that are already gone: reap even if a member is stuck in the kernel.
            for slot in self.slots.values_mut() {
                if let Some(live) = slot.live.as_mut()
                    && let Some(exit) = peek_exit(live.key.pid)
                {
                    let _ = live.child.try_wait();
                    slot.last_exit = Some(exit);
                    slot.live = None;
                }
            }
        }
    }

    fn reap_finished_groups(&mut self) {
        for slot in self.slots.values_mut() {
            let Some(live) = slot.live.as_mut() else { continue };
            if live.exit.is_none() {
                live.exit = peek_exit(live.key.pid);
            }
            if let Some(exit) = live.exit.clone()
                && !group_alive(live.key.pid)
            {
                let _ = live.child.try_wait();
                slot.last_exit = Some(exit);
                slot.live = None;
            }
        }
    }

    pub fn set(&self) -> &DaemonSet { &self.set }
}

impl Drop for DaemonRunner {
    /// Never leave a daemon behind: a dropped runner stops what it started.
    fn drop(&mut self) {
        if self.slots.values().any(|s| s.live.is_some()) {
            self.stop_all(Duration::from_secs(2));
        }
    }
}

fn record_failure(name: &str, slot: &mut Slot, now: Millis, exit_ms: Millis) {
    slot.consecutive += 1;
    slot.failures.push_back(exit_ms);
    while slot.failures.front().is_some_and(|&t| now.saturating_sub(t) > GIVE_UP_WINDOW_MS) {
        slot.failures.pop_front();
    }
    if slot.failures.len() >= GIVE_UP_FAILURES {
        tracing::warn!(
            "daemon {name}: {} failures within {} s, giving up (restart it manually once fixed)",
            slot.failures.len(),
            GIVE_UP_WINDOW_MS / 1000
        );
        slot.gave_up = true;
        slot.next_start = None;
    } else {
        let shift = (slot.consecutive - 1).min(16);
        let delay = (BACKOFF_MIN_MS << shift).min(BACKOFF_MAX_MS);
        slot.next_start = Some(now + delay);
    }
}

fn log_path(data_dir: &Path, name: &str) -> PathBuf { data_dir.join("subzero").join(format!("{name}.log")) }

fn spawn_daemon(name: &str, script: &Path, data_dir: &Path, bin_dir: &Path, run: &str, now: Millis) -> anyhow::Result<Live> {
    let log_path = log_path(data_dir, name);
    if let Some(dir) = log_path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    rotate_log_if_big(&log_path);
    let mut log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("opening {}", log_path.display()))?;
    let _ = writeln!(log, "[sub-zero] starting {} (epoch ms {now})", script.display());
    let mut cmd = Command::new("/bin/bash");
    cmd.arg(script)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .env("MLC_HOME", data_dir)
        .env("MLC_BIN_DIR", bin_dir)
        .env(ENV_RUN, run)
        .env_remove(ENV_DEADLINE)
        .env_remove(ENV_SIG)
        .process_group(0);
    if data_dir.is_dir() {
        cmd.current_dir(data_dir);
    }
    for (k, v) in tag_env(run, &ProcOwner::Daemon(name.to_string()), LifetimeKind::Daemon, None, None) {
        cmd.env(k, v);
    }
    let child = cmd.spawn().with_context(|| format!("spawning /bin/bash {}", script.display()))?;
    let pid = child.id();
    Ok(Live {
        child,
        key: ProcKey { pid, start_us: start_us(pid).unwrap_or(0) },
        started_ms: now,
        exit: None,
        exit_ms: None,
        stop: None,
        log_path,
        log_checked_ms: now,
        binary: canonical_binary(bin_dir, name),
    })
}

/// Before a start: move a too-big log to `<name>.log.1`.
fn rotate_log_if_big(path: &Path) {
    if fs::metadata(path).is_ok_and(|m| m.len() > LOG_MAX_BYTES) {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        let _ = fs::rename(path, PathBuf::from(old));
    }
}

/// While running (the child holds the fd, `O_APPEND`): copy to `.1`, truncate in place.
fn truncate_log_if_big(path: &Path) {
    if !fs::metadata(path).is_ok_and(|m| m.len() > LOG_MAX_BYTES) {
        return;
    }
    let mut old = path.as_os_str().to_owned();
    old.push(".1");
    let _ = fs::copy(path, PathBuf::from(old));
    if let Ok(mut f) = OpenOptions::new().write(true).open(path) {
        let _ = f.set_len(0);
        let _ = writeln!(f, "[sub-zero] log truncated (over {} MiB); previous content in .log.1", LOG_MAX_BYTES >> 20);
    }
}

/// Did our child `pid` exit? Doesn't reap it (`WNOWAIT`), so its pid / pgid stay reserved.
fn peek_exit(pid: u32) -> Option<ProcState> {
    // SAFETY: plain syscall with a zeroed out-parameter.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let r = libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT);
        if r != 0 || info.si_pid != pid as libc::pid_t {
            return None;
        }
        Some(match info.si_code {
            libc::CLD_EXITED => ProcState::Exited { code: Some(info.si_status), signal: None },
            _ => ProcState::Exited { code: None, signal: Some(info.si_status) },
        })
    }
}

/// Does the group still have a live member? (A group holding only our zombie
/// leader answers EPERM on macOS, so any error means "no".)
fn group_alive(pgid: u32) -> bool {
    // SAFETY: signal 0 only probes.
    unsafe { libc::killpg(pgid as libc::pid_t, 0) == 0 }
}

fn signal_group(pgid: u32, sig: i32) {
    if pgid > 1 {
        // SAFETY: only called on groups led by our own unreaped child.
        unsafe {
            libc::killpg(pgid as libc::pid_t, sig);
        }
    }
}

/// Process start time (µs since the epoch), for [`ProcKey`].
fn start_us(pid: u32) -> Option<u64> {
    // SAFETY: proc_pidinfo writes at most `size` bytes into `info`.
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let r = libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut _ as *mut libc::c_void,
            size,
        );
        (r == size).then(|| info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
    }
}

/// Why a running daemon is stale (see [`DaemonRunner::staleness`]).
struct Staleness {
    running_since_ms: Millis,
    binary_mtime_ms: Millis,
}

/// The file a daemon named `name` runs from `bin_dir`, canonical; only for the release binaries (`mlcd`), whose
/// script is `exec "$MLC_BIN_DIR/mlcd"`. Other daemons are arbitrary scripts: nothing is known about them.
fn canonical_binary(bin_dir: &Path, name: &str) -> Option<PathBuf> {
    if !BINARIES.contains(&name) {
        return None;
    }
    fs::canonicalize(bin_dir.join(name)).ok()
}

fn mtime_us_of(path: &Path) -> Option<u64> {
    let t = fs::metadata(path).ok()?.modified().ok()?;
    u64::try_from(t.duration_since(UNIX_EPOCH).ok()?.as_micros()).ok()
}

pub fn bin_dir_of_current_exe() -> Option<PathBuf> {
    std::env::current_exe().ok().and_then(|p| p.canonicalize().ok()).and_then(|p| p.parent().map(Path::to_path_buf))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_full() {
        let s = "#!/usr/bin/env bash\n# mlc: description=\"Malachite \\\"daemon\\\"\" mem=2G cpu=1.5 restart=always\nexec true\n";
        let h = parse_header(s).unwrap();
        assert_eq!(h.description.as_deref(), Some("Malachite \"daemon\""));
        assert_eq!(h.mem_bytes, Some(2 << 30));
        assert_eq!(h.cpu_cores, Some(1.5));
        assert_eq!(h.restart, RestartPolicy::Always);
    }

    #[test]
    fn header_defaults_and_scope() {
        assert_eq!(parse_header("#!/bin/bash\necho hi\n").unwrap(), DaemonHeader::default());
        // Only the leading comment block counts.
        let h = parse_header("#!/bin/bash\n# hello\n\nset -e\n# mlc: restart=never\n").unwrap();
        assert_eq!(h.restart, RestartPolicy::OnFailure);
        let h = parse_header("# mlc: mem=512M\n## mlc: description='single quoted' restart=never\n").unwrap();
        assert_eq!(h.mem_bytes, Some(512 << 20));
        assert_eq!(h.description.as_deref(), Some("single quoted"));
        assert_eq!(h.restart, RestartPolicy::Never);
                assert_eq!(parse_header(MLCD_SCRIPT).unwrap().restart, RestartPolicy::Always);
    }

    #[test]
    fn header_errors() {
        let e = format!("{:#}", parse_header("# mlc: memory=2G\n").unwrap_err());
        assert!(e.contains("unknown key `memory`") && e.contains("known keys"), "{e}");
        assert!(parse_header("# mlc: restart=sometimes\n").is_err());
        assert!(parse_header("# mlc: mem=lots\n").is_err());
        assert!(parse_header("# mlc: mem=0\n").is_err());
        assert!(parse_header("# mlc: cpu=-1\n").is_err());
        assert!(parse_header("# mlc: description=\"open\n").is_err());
        assert!(parse_header("# mlc: restart\n").is_err());
        assert!(parse_header("# mlc: cpu=1 cpu=2\n").is_err());
    }

    #[test]
    fn mem_sizes() {
        assert_eq!(parse_mem("4096").unwrap(), 4096);
        assert_eq!(parse_mem("1k").unwrap(), 1024);
        assert_eq!(parse_mem("1.5G").unwrap(), 3 << 29);
        assert_eq!(parse_mem("2GiB").unwrap(), 2 << 30);
        assert_eq!(parse_mem("1T").unwrap(), 1 << 40);
        assert!(parse_mem("1X").is_err());
        assert!(parse_mem("").is_err());
    }

    #[test]
    fn names() {
        for ok in ["mlcd", "a", "0x", "web-server_2", &"a".repeat(32)] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", "-a", "_a", "Mlcd", "a.b", "a/b", "..", &"a".repeat(33), "a b"] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("cargo"), "cargo");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("$HOME"), "'$HOME'");
    }

    #[test]
    fn set_enable_disable_promote() {
        let tmp = tempfile::tempdir().unwrap();
        let set = DaemonSet::new(tmp.path().join("daemons"));
        assert!(set.list().unwrap().is_empty());
        set.ensure_defaults().unwrap();
        let p = set.script_path("mlcd");
        assert_eq!(fs::read_to_string(&p).unwrap(), MLCD_SCRIPT);
        assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o755);
        // Never overwrites user edits.
        fs::write(&p, "#!/bin/bash\n# mlc: restart=never\nexec sleep 1\n").unwrap();
        set.ensure_defaults().unwrap();
        assert!(fs::read_to_string(&p).unwrap().contains("restart=never"));

        let l = set.list().unwrap();
        assert_eq!(l.len(), 1);
        assert!(!l[0].enabled);
        let i = set.enable("mlcd").unwrap();
        assert!(i.enabled);
        assert_eq!(fs::read_link(set.enabled_dir.join("mlcd")).unwrap(), PathBuf::from("../mlcd.bash"));
        assert!(set.enable("mlcd").unwrap().enabled, "idempotent");
        assert!(set.list().unwrap()[0].enabled);
        assert!(!set.disable("mlcd").unwrap().enabled);
        assert!(!set.disable("mlcd").unwrap().enabled, "idempotent");
        assert!(set.enable("nope").is_err());
        assert!(set.enable("../x").is_err());

        // Broken header: listed with defaults, but can't be enabled.
        fs::write(set.script_path("broken"), "# mlc: bogus=1\n").unwrap();
        assert_eq!(set.list().unwrap().len(), 2);
        let e = format!("{:#}", set.enable("broken").unwrap_err());
        assert!(e.contains("bogus"), "{e}");

        let argv = vec!["python3".to_string(), "-m".into(), "http.server".into(), "it's 8000".into()];
        let path = set.write_promoted("web", &argv).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("exec python3 -m http.server 'it'\\''s 8000'\n"), "{text}");
        let h = parse_header(&text).unwrap();
        assert_eq!(h.restart, RestartPolicy::OnFailure);
        assert!(h.description.unwrap().contains("http.server"));
        assert!(!set.is_enabled("web"));
        assert!(set.write_promoted("web", &argv).is_err(), "refuses to overwrite");
        assert!(set.write_promoted("Bad Name", &argv).is_err());
        assert!(set.write_promoted("empty", &[]).is_err());
    }
}
