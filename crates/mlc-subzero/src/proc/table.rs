//! Which processes are Malachite's, and what they are doing.
//!
//! A process is tracked when any of these hold:
//! 1. sub-zero launched it ([`ProcTable::adopt_launched`]),
//! 2. a spawner registered it ([`ProcTable::register`]),
//! 3. its environment carries `MLC_SZ` ([`mlc_protocol::subzero::ENV_TAG`]),
//! 4. its parent was tracked when it was first seen (ancestry; kept after it
//!    reparents to launchd).
//!
//! Identity is [`ProcKey`] (pid + start time), so pid reuse never confuses the table.
//! Lifetime/deadline/signature come from the env (`MLC_SZ_*`) or registration;
//! the supervisor fills in estimates for processes that carry none.
//!
//! Scope: only processes with our uid are looked at, never our own process, and
//! (when [`ProcTable::set_home`] is set) never a tagged process whose `MLC_HOME`
//! names a *different* Malachite data dir (another instance, e.g. a test run
//! inside an agent, or the real instance seen from a test).
//!
//! **Tags are not always visible.** macOS redacts the environment of Apple
//! platform binaries (`/bin/sh`, `/bin/sleep`, `/usr/bin/perl`, …) in
//! `KERN_PROCARGS2` for every caller but the process itself (seen on macOS 27),
//! so a tagged `bash` is found only through ancestry or registration. Hence:
//! sub-zero adopts what it launches, spawners should `Register` their direct
//! children, and the supervisor should `ProcWatcher::watch` every tracked pid
//! and call [`ProcTable::track_descendants`] on `Forked` notices.
//!
//! Every newly tracked process is reported exactly once in
//! [`ScanDelta::started`], including ones added through `adopt_launched` /
//! `register` (they show up in the next scan's delta).

use super::system::{self, BsdInfo, ProcArgs};
use mlc_protocol::subzero::*;
use mlc_protocol::Millis;
use std::collections::{HashMap, HashSet};

/// One tracked process plus bookkeeping the wire type doesn't carry.
#[derive(Clone, Debug)]
pub struct Tracked {
    pub info: ProcInfo,
    /// Deadline given by the spawner (env / registration), before estimation.
    pub hinted_deadline_ms: Option<Millis>,
    /// Lease expiry for `LifetimeKind::Lease` processes.
    pub lease_until_ms: Option<Millis>,
    /// CPU nanoseconds at the previous sample (for `cpu_cores`).
    pub last_cpu_ns: u64,
    pub last_sample_ms: Millis,
    /// The human acknowledged it (Extend with `None`): stop flagging it.
    pub acknowledged: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ScanDelta {
    pub started: Vec<ProcKey>,
    pub exited: Vec<(ProcKey, ProcState)>,
    /// Tracked processes whose usage/state changed noticeably (±10% mem, state).
    pub updated: Vec<ProcKey>,
}

/// Table-private bookkeeping per tracked process.
#[derive(Clone, Debug)]
struct Meta {
    /// Run id from the `MLC_SZ` tag (inherited through ancestry), if known.
    run: Option<String>,
    /// Values last reported (started/updated), for change detection.
    reported_mem: u64,
    reported_cpu: f32,
    reported_state: ProcState,
    /// When the exit was observed.
    exited_ms: Option<Millis>,
    /// Command name last seen; a change means the process exec'd.
    comm: String,
}

/// Relative memory change that counts as an update.
const MEM_DELTA: f64 = 0.10;
/// Absolute CPU change (cores) that counts as an update.
const CPU_DELTA: f32 = 0.25;

/// The table. Owned by the supervisor (single writer).
pub struct ProcTable {
    /// Run id of this sub-zero (`MLC_SZ_RUN`); tags from other runs are orphans.
    pub run: String,
    procs: HashMap<ProcKey, Tracked>,
    meta: HashMap<ProcKey, Meta>,
    /// Same-uid processes already examined and found not to be ours, with the
    /// command name at that time (re-examined if it changes, i.e. after exec).
    ignored: HashMap<ProcKey, String>,
    /// Tracked via launch/registration but not yet reported in a scan delta.
    pending_started: Vec<ProcKey>,
    /// `MLC_HOME` of this instance (see module doc).
    home: Option<String>,
    uid: u32,
    self_pid: u32,
}

/// Decode a wait(2) status; negative = unknown.
pub fn exit_state(status: i32) -> ProcState {
    if status < 0 {
        ProcState::Exited { code: None, signal: None }
    } else if libc::WIFEXITED(status) {
        ProcState::Exited { code: Some(libc::WEXITSTATUS(status)), signal: None }
    } else if libc::WIFSIGNALED(status) {
        ProcState::Exited { code: None, signal: Some(libc::WTERMSIG(status)) }
    } else {
        ProcState::Exited { code: None, signal: None }
    }
}

fn is_exited(s: &ProcState) -> bool {
    matches!(s, ProcState::Exited { .. })
}

/// What the `MLC_SZ*` environment says about a process.
struct TagInfo {
    run: String,
    owner: ProcOwner,
    lifetime: LifetimeKind,
    deadline_ms: Option<Millis>,
    signature: Option<String>,
}

fn tag_of(args: &ProcArgs) -> Option<TagInfo> {
    let (run, owner) = parse_tag_value(args.env_get(ENV_TAG)?)?;
    Some(TagInfo {
        run,
        owner,
        lifetime: args.env_get(ENV_LIFETIME).and_then(LifetimeKind::parse).unwrap_or_default(),
        deadline_ms: args.env_get(ENV_DEADLINE).and_then(|v| v.trim().parse().ok()),
        signature: args.env_get(ENV_SIG).map(str::to_string).filter(|s| !s.is_empty()),
    })
}

/// Usage sample: (mem, cpu_ns, cpu_cores) given the previous sample.
fn sample(pid: u32, now: Millis, last_cpu_ns: u64, last_ms: Millis, started_ms: Millis, prev: f32) -> Option<(u64, u64, f32)> {
    let r = system::rusage(pid)?;
    let cores = if last_ms == 0 {
        // First sample: average since the process started.
        let wall = now.saturating_sub(started_ms);
        if wall == 0 { 0.0 } else { r.cpu_ns as f64 / (wall as f64 * 1e6) }
    } else if now > last_ms {
        r.cpu_ns.saturating_sub(last_cpu_ns) as f64 / ((now - last_ms) as f64 * 1e6)
    } else {
        prev as f64
    };
    Some((r.phys_footprint, r.cpu_ns, cores.max(0.0) as f32))
}

impl ProcTable {
    pub fn new(run: impl Into<String>) -> Self {
        Self {
            run: run.into(),
            procs: HashMap::new(),
            meta: HashMap::new(),
            ignored: HashMap::new(),
            pending_started: Vec::new(),
            home: std::env::var("MLC_HOME").ok().filter(|h| !h.is_empty()),
            // SAFETY: plain syscall.
            uid: unsafe { libc::getuid() },
            self_pid: std::process::id(),
        }
    }

    /// The `MLC_HOME` of this instance (defaults to `$MLC_HOME` at construction).
    /// Tagged processes whose own `MLC_HOME` differs belong to another instance
    /// and are never tracked. `None` disables the filter.
    pub fn set_home(&mut self, home: Option<String>) {
        self.home = home.filter(|h| !h.is_empty());
    }

    /// Run id from the process's `MLC_SZ` tag (inherited via ancestry), if known.
    pub fn run_of(&self, key: &ProcKey) -> Option<&str> {
        self.meta.get(key).and_then(|m| m.run.as_deref())
    }

    /// Number of tracked entries (exited ones included until pruned).
    pub fn len(&self) -> usize {
        self.procs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.procs.is_empty()
    }

    fn foreign_home(&self, args: &ProcArgs) -> bool {
        match (&self.home, args.env_get("MLC_HOME")) {
            (Some(ours), Some(theirs)) => theirs.trim_end_matches('/') != ours.trim_end_matches('/'),
            _ => false,
        }
    }

    /// Build a fresh entry (with a first usage sample).
    #[allow(clippy::too_many_arguments)]
    fn make(
        &self,
        bsd: &BsdInfo,
        args: Option<&ProcArgs>,
        owner: ProcOwner,
        lifetime: LifetimeKind,
        hinted: Option<Millis>,
        signature: Option<String>,
        via: TrackedVia,
        now: Millis,
    ) -> Tracked {
        let started_ms = bsd.start_us / 1000;
        let argv = match args {
            Some(a) if !a.argv.is_empty() => a.argv.clone(),
            _ => vec![bsd.comm.clone()],
        };
        let (mem, cpu_ns, cores) = sample(bsd.pid, now, 0, 0, started_ms, 0.0).unwrap_or((0, 0, 0.0));
        Tracked {
            info: ProcInfo {
                key: ProcKey { pid: bsd.pid, start_us: bsd.start_us },
                ppid: bsd.ppid,
                pgid: bsd.pgid,
                owner,
                argv,
                signature: signature.unwrap_or_default(),
                started_ms,
                lifetime,
                estimate: if hinted.is_some() { EstimateSource::Hint } else { EstimateSource::Unknown },
                deadline_ms: if lifetime == LifetimeKind::Bounded { hinted } else { None },
                mem_bytes: mem,
                cpu_cores: cores,
                state: ProcState::Running,
                tracked_via: via,
            },
            hinted_deadline_ms: hinted,
            lease_until_ms: None,
            last_cpu_ns: cpu_ns,
            last_sample_ms: now,
            acknowledged: false,
        }
    }

    fn insert(&mut self, t: Tracked, run: Option<String>) -> ProcKey {
        let key = t.info.key;
        self.ignored.remove(&key);
        self.meta.insert(
            key,
            Meta {
                run,
                reported_mem: t.info.mem_bytes,
                reported_cpu: t.info.cpu_cores,
                reported_state: t.info.state.clone(),
                exited_ms: None,
                comm: String::new(),
            },
        );
        self.procs.insert(key, t);
        key
    }

    fn adopt_tagged(&mut self, b: &BsdInfo, args: Option<&ProcArgs>, tag: TagInfo, now: Millis) -> ProcKey {
        let t = self.make(b, args, tag.owner, tag.lifetime, tag.deadline_ms, tag.signature, TrackedVia::Tag, now);
        self.insert(t, Some(tag.run))
    }

    /// Track `b` as a descendant of the tracked process `pkey`: same owner,
    /// lifetime, deadline (and its source) and lease.
    fn adopt_child(&mut self, b: &BsdInfo, args: Option<ProcArgs>, pkey: ProcKey, now: Millis) -> Option<ProcKey> {
        let p = self.procs.get(&pkey)?;
        let (owner, lifetime, hinted, deadline, estimate, lease) = (
            p.info.owner.clone(),
            p.info.lifetime,
            p.hinted_deadline_ms,
            p.info.deadline_ms,
            p.info.estimate.clone(),
            p.lease_until_ms,
        );
        let args = args.or_else(|| system::proc_args(b.pid));
        let sig = args.as_ref().and_then(|a| a.env_get(ENV_SIG)).map(str::to_string).filter(|s| !s.is_empty());
        let mut t = self.make(b, args.as_ref(), owner, lifetime, hinted, sig, TrackedVia::Ancestry, now);
        t.info.deadline_ms = deadline;
        t.info.estimate = estimate;
        t.lease_until_ms = lease;
        let run = self.meta.get(&pkey).and_then(|m| m.run.clone());
        Some(self.insert(t, run))
    }

    /// Track the not-yet-tracked descendants of the live tracked process `pid`
    /// right now (walking `child_pids`). Call it on a
    /// [`ProcNotice::Forked`](super::ProcNotice) so short-lived
    /// intermediates (`sh -c 'daemon &'`) cannot hide a grandchild by exiting
    /// before the next scan. New keys are returned and also reported in the next
    /// scan's [`ScanDelta::started`]; watch them too.
    pub fn track_descendants(&mut self, pid: u32) -> Vec<ProcKey> {
        let Some(root) = self
            .procs
            .iter()
            .filter(|(k, t)| k.pid == pid && !is_exited(&t.info.state))
            .map(|(k, _)| *k)
            .max_by_key(|k| k.start_us)
        else {
            return Vec::new();
        };
        let now = mlc_protocol::now_ms();
        let mut out = Vec::new();
        let mut stack = vec![root];
        let mut seen = HashSet::new();
        while let Some(parent) = stack.pop() {
            if !seen.insert(parent) {
                continue;
            }
            for c in system::child_pids(parent.pid) {
                if c <= 1 || c == self.self_pid {
                    continue;
                }
                let Some((b, zombie)) = system::bsd_info_ext(c) else { continue };
                if zombie.is_some() || b.uid != self.uid || b.ppid != parent.pid || b.start_us < parent.start_us {
                    continue;
                }
                let key = ProcKey { pid: c, start_us: b.start_us };
                if let Some(t) = self.procs.get(&key) {
                    if !is_exited(&t.info.state) {
                        stack.push(key);
                    }
                    continue;
                }
                let args = system::proc_args(c);
                if args.as_ref().is_some_and(|a| self.foreign_home(a) && a.env_get(ENV_TAG).is_some()) {
                    continue;
                }
                let tagged = match args.as_ref().and_then(tag_of) {
                    Some(tag) => Some(self.adopt_tagged(&b, args.as_ref(), tag, now)),
                    None => self.adopt_child(&b, args, parent, now),
                };
                if let Some(k) = tagged {
                    self.pending_started.push(k);
                    out.push(k);
                    stack.push(k);
                }
            }
        }
        out
    }

    /// Full scan: discover new Malachite processes (tag/ancestry), refresh usage
    /// (`rusage`), detect exits. `now` in epoch ms.
    pub fn scan(&mut self, now: Millis) -> ScanDelta {
        let mut delta = ScanDelta { started: std::mem::take(&mut self.pending_started), ..Default::default() };

        // Same-uid processes alive right now: pid → (info, zombie status).
        let mut live: HashMap<u32, (BsdInfo, Option<i32>)> = HashMap::new();
        for pid in system::list_pids() {
            if pid <= 1 || pid == self.self_pid {
                continue;
            }
            if let Some((b, z)) = system::bsd_info_ext(pid)
                && b.uid == self.uid
            {
                live.insert(pid, (b, z));
            }
        }

        // 1. Exits (vanished, pid reused, or zombie).
        for (key, t) in self.procs.iter_mut() {
            if is_exited(&t.info.state) {
                continue;
            }
            let state = match live.get(&key.pid) {
                Some((b, None)) if b.start_us == key.start_us => continue,
                Some((b, Some(status))) if b.start_us == key.start_us => exit_state(*status),
                _ => exit_state(-1),
            };
            t.info.state = state.clone();
            if let Some(m) = self.meta.get_mut(key) {
                m.exited_ms = Some(now);
                m.reported_state = state.clone();
            }
            delta.exited.push((*key, state));
        }

        // Live tracked pids (for ancestry), with start times.
        let mut tracked_live: HashMap<u32, ProcKey> = self
            .procs
            .iter()
            .filter(|(_, t)| !is_exited(&t.info.state))
            .map(|(k, _)| (k.pid, *k))
            .collect();

        // 2. Discovery by tag; collect the rest as ancestry candidates.
        let mut candidates: Vec<(BsdInfo, Option<ProcArgs>)> = Vec::new();
        let mut pids: Vec<&u32> = live.keys().collect();
        pids.sort_unstable();
        for pid in pids {
            let (b, zombie) = &live[pid];
            let key = ProcKey { pid: *pid, start_us: b.start_us };
            if zombie.is_some() || self.procs.contains_key(&key) {
                continue;
            }
            if self.ignored.get(&key) == Some(&b.comm) {
                candidates.push((b.clone(), None));
                continue;
            }
            let args = system::proc_args(*pid);
            let tag = args.as_ref().filter(|a| !self.foreign_home(a)).and_then(tag_of);
            match tag {
                Some(tag) => {
                    self.adopt_tagged(b, args.as_ref(), tag, now);
                    tracked_live.insert(*pid, key);
                    delta.started.push(key);
                }
                None => {
                    // Unreadable (it is just starting its program): look again next time.
                    if args.is_some() {
                        self.ignored.insert(key, b.comm.clone());
                    }
                    // A process of another instance is never adopted by ancestry either.
                    if !args.as_ref().is_some_and(|a| self.foreign_home(a) && a.env_get(ENV_TAG).is_some()) {
                        candidates.push((b.clone(), args));
                    }
                }
            }
        }

        // 3. Ancestry, to a fixpoint (a whole new subtree in one scan).
        loop {
            let mut progressed = false;
            let mut rest = Vec::with_capacity(candidates.len());
            for (b, args) in candidates {
                let parent = tracked_live.get(&b.ppid).copied().filter(|p| p.start_us <= b.start_us);
                let Some(pkey) = parent else {
                    rest.push((b, args));
                    continue;
                };
                let Some(key) = self.adopt_child(&b, args, pkey, now) else {
                    continue;
                };
                tracked_live.insert(b.pid, key);
                delta.started.push(key);
                progressed = true;
            }
            candidates = rest;
            if !progressed {
                break;
            }
        }

        // 4. Usage and parentage of everything live that was known before this scan.
        let fresh: HashSet<ProcKey> = delta.started.iter().copied().collect();
        for (key, t) in self.procs.iter_mut() {
            if is_exited(&t.info.state) {
                continue;
            }
            let Some(m) = self.meta.get_mut(key) else { continue };
            let mut execd = false;
            if let Some((b, _)) = live.get(&key.pid) {
                t.info.ppid = b.ppid;
                t.info.pgid = b.pgid;
                // exec(2) keeps pid and start time but replaces argv (a bash
                // daemon script that `exec`s mlcd): refresh it.
                if m.comm != b.comm {
                    execd = !m.comm.is_empty();
                    m.comm = b.comm.clone();
                    if execd
                        && let Some(a) = system::proc_args(key.pid)
                        && !a.argv.is_empty()
                    {
                        t.info.argv = a.argv;
                    }
                }
            }
            if fresh.contains(key) && t.last_sample_ms == now {
                continue;
            }
            if let Some((mem, cpu_ns, cores)) =
                sample(key.pid, now, t.last_cpu_ns, t.last_sample_ms, t.info.started_ms, t.info.cpu_cores)
            {
                t.info.mem_bytes = mem;
                t.info.cpu_cores = cores;
                t.last_cpu_ns = cpu_ns;
                t.last_sample_ms = now;
            }
            if fresh.contains(key) {
                continue;
            }
            let mem_changed = if m.reported_mem == 0 {
                t.info.mem_bytes > 0
            } else {
                (t.info.mem_bytes as f64 - m.reported_mem as f64).abs() > m.reported_mem as f64 * MEM_DELTA
            };
            let cpu_changed = (t.info.cpu_cores - m.reported_cpu).abs() >= CPU_DELTA;
            if execd || mem_changed || cpu_changed || t.info.state != m.reported_state {
                m.reported_mem = t.info.mem_bytes;
                m.reported_cpu = t.info.cpu_cores;
                m.reported_state = t.info.state.clone();
                delta.updated.push(*key);
            }
        }

        // Forget examined processes that are gone.
        self.ignored.retain(|k, _| live.get(&k.pid).is_some_and(|(b, _)| b.start_us == k.start_us));
        // Launched/registered processes that already exited before this scan
        // stay in `started` (reported once) and also show in `exited`.
        delta
    }

    /// Track (or re-attribute) a live same-uid process outside a scan.
    #[allow(clippy::too_many_arguments)]
    fn track_now(
        &mut self,
        pid: u32,
        owner: ProcOwner,
        lifetime: LifetimeKind,
        deadline_ms: Option<Millis>,
        signature: Option<String>,
        via: TrackedVia,
        run: Option<String>,
    ) -> Option<ProcKey> {
        if pid <= 1 || pid == self.self_pid {
            return None;
        }
        let (b, zombie) = system::bsd_info_ext(pid)?;
        if zombie.is_some() || b.uid != self.uid {
            return None;
        }
        let key = ProcKey { pid, start_us: b.start_us };
        if let Some(t) = self.procs.get_mut(&key) {
            if is_exited(&t.info.state) {
                return None;
            }
            t.info.owner = owner;
            t.info.lifetime = lifetime;
            t.info.tracked_via = via;
            if deadline_ms.is_some() {
                t.hinted_deadline_ms = deadline_ms;
                t.info.estimate = EstimateSource::Hint;
            }
            t.info.deadline_ms = if lifetime == LifetimeKind::Bounded { t.hinted_deadline_ms.or(t.info.deadline_ms) } else { None };
            if let Some(s) = signature.filter(|s| !s.is_empty()) {
                t.info.signature = s;
            }
            if let (Some(r), Some(m)) = (run, self.meta.get_mut(&key)) {
                m.run = Some(r);
            }
            return Some(key);
        }
        let args = system::proc_args(pid);
        let tag = args.as_ref().and_then(tag_of);
        let signature = signature.filter(|s| !s.is_empty()).or_else(|| tag.as_ref().and_then(|t| t.signature.clone()));
        let run = run.or_else(|| tag.map(|t| t.run));
        let now = mlc_protocol::now_ms();
        let t = self.make(&b, args.as_ref(), owner, lifetime, deadline_ms, signature, via, now);
        let key = self.insert(t, run);
        self.pending_started.push(key);
        Some(key)
    }

    /// Record a process sub-zero itself just spawned. Reported in the next
    /// scan's [`ScanDelta::started`].
    pub fn adopt_launched(&mut self, pid: u32, owner: ProcOwner, lifetime: LifetimeKind) -> Option<ProcKey> {
        let run = Some(self.run.clone());
        self.track_now(pid, owner, lifetime, None, None, TrackedVia::Launched, run)
    }

    /// Explicit registration from a spawner (`SzRequest::Register`). Only live
    /// processes with our uid. Reported in the next scan's [`ScanDelta::started`]
    /// (unless it was already tracked; then it is re-attributed in place).
    pub fn register(
        &mut self,
        pid: u32,
        owner: ProcOwner,
        lifetime: LifetimeKind,
        deadline_ms: Option<Millis>,
        signature: Option<String>,
    ) -> Option<ProcKey> {
        self.track_now(pid, owner, lifetime, deadline_ms, signature, TrackedVia::Registered, None)
    }

    /// Mark a pid as exited right away (a notice of the watcher) with its wait status
    /// (negative = unknown). The next scan does not report it again.
    pub fn mark_exited(&mut self, pid: u32, status: i32) -> Option<(ProcKey, ProcState)> {
        let key = self
            .procs
            .iter()
            .filter(|(k, t)| k.pid == pid && !is_exited(&t.info.state))
            .map(|(k, _)| *k)
            .max_by_key(|k| k.start_us)?;
        let state = exit_state(status);
        if let Some(t) = self.procs.get_mut(&key) {
            t.info.state = state.clone();
        }
        if let Some(m) = self.meta.get_mut(&key) {
            m.exited_ms = Some(mlc_protocol::now_ms());
            m.reported_state = state.clone();
        }
        Some((key, state))
    }

    pub fn get(&self, key: &ProcKey) -> Option<&Tracked> { self.procs.get(key) }
    pub fn get_mut(&mut self, key: &ProcKey) -> Option<&mut Tracked> { self.procs.get_mut(key) }
    /// The live entry for `pid` if any, else the most recent exited one.
    pub fn by_pid(&self, pid: u32) -> Option<&Tracked> {
        self.procs
            .values()
            .filter(|t| t.info.key.pid == pid)
            .max_by_key(|t| (!is_exited(&t.info.state), t.info.key.start_us))
    }
    pub fn iter(&self) -> impl Iterator<Item = &Tracked> { self.procs.values() }
    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut Tracked> { self.procs.values_mut() }
    pub fn owned_by<'a>(&'a self, owner: &'a ProcOwner) -> impl Iterator<Item = &'a Tracked> + 'a {
        self.procs.values().filter(move |t| &t.info.owner == owner)
    }
    /// Live (not exited) processes tagged by a *different* run, or whose owner
    /// is gone: candidates for startup reaping.
    ///
    /// The table only knows runs: a process whose tag run is empty (spawner
    /// outside any sub-zero) or unknown is never reported (when unsure, keep).
    /// "Owner is gone" is the supervisor's call.
    pub fn orphans_of_other_runs(&self) -> Vec<ProcKey> {
        let mut v: Vec<ProcKey> = self
            .procs
            .iter()
            .filter(|(_, t)| !is_exited(&t.info.state))
            .filter(|(k, _)| {
                self.meta
                    .get(k)
                    .and_then(|m| m.run.as_deref())
                    .is_some_and(|r| !r.is_empty() && r != self.run)
            })
            .map(|(k, _)| *k)
            .collect();
        v.sort_unstable();
        v
    }
    /// Drop exited entries older than `keep_ms`.
    pub fn prune(&mut self, now: Millis, keep_ms: u64) {
        let meta = &mut self.meta;
        self.procs.retain(|k, t| {
            if !is_exited(&t.info.state) {
                return true;
            }
            let at = meta.get(k).and_then(|m| m.exited_ms).unwrap_or(now);
            let keep = now.saturating_sub(at) < keep_ms;
            if !keep {
                meta.remove(k);
            }
            keep
        });
        self.pending_started.retain(|k| self.procs.contains_key(k));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    struct Kid(Child);
    impl Drop for Kid {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Not a real test: the body of the helper child spawned by [`sleeper`].
    #[test]
    fn helper_sleep() {
        if let Ok(secs) = std::env::var("MLC_SZ_TEST_SLEEP") {
            std::thread::sleep(Duration::from_secs(secs.parse::<u64>().unwrap_or(1).min(30)));
        }
    }

    /// A child that sleeps (≤ 30 s). Not `/bin/sleep`: macOS redacts the
    /// environment of Apple platform binaries in `KERN_PROCARGS2`, so a tag on
    /// one is invisible. Our own (ad-hoc signed) test binary keeps it readable.
    fn sleeper(env: &[(String, String)]) -> Kid {
        let exe = std::env::current_exe().expect("current exe");
        let mut c = Command::new(exe);
        c.args(["--exact", "proc::table::tests::helper_sleep", "--test-threads=1"])
            .env("MLC_SZ_TEST_SLEEP", "30")
            .env_remove(ENV_TAG)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        c.envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        Kid(c.spawn().expect("spawn sleeper"))
    }

    fn scan_until(t: &mut ProcTable, mut f: impl FnMut(&ProcTable, &ScanDelta) -> bool) -> bool {
        let end = Instant::now() + Duration::from_secs(5);
        while Instant::now() < end {
            let d = t.scan(mlc_protocol::now_ms());
            if f(t, &d) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    #[test]
    fn exit_status_decoding() {
        assert_eq!(exit_state(-1), ProcState::Exited { code: None, signal: None });
        assert_eq!(exit_state(3 << 8), ProcState::Exited { code: Some(3), signal: None });
        assert_eq!(exit_state(9), ProcState::Exited { code: None, signal: Some(9) });
    }

    #[test]
    fn pid_reuse_is_a_different_process() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path().to_string_lossy().into_owned();
        let mut env = tag_env("reuse-run", &ProcOwner::Other("reuse".into()), LifetimeKind::Bounded, None, None);
        env.push(("MLC_HOME".into(), h.clone()));
        let kid = sleeper(&env);
        let pid = kid.0.id();
        let mut t = ProcTable::new("reuse-run");
        t.set_home(Some(h));
        // A stale entry for the same pid with an older start time: a previous
        // process that held this pid.
        let b = system::bsd_info(pid).unwrap();
        let mut stale = t.make(&b, None, ProcOwner::Cli, LifetimeKind::Bounded, None, None, TrackedVia::Registered, 1);
        let stale_key = ProcKey { pid, start_us: b.start_us - 1 };
        stale.info.key = stale_key;
        t.insert(stale, None);

        let real_key = ProcKey { pid, start_us: b.start_us };
        let d = t.scan(mlc_protocol::now_ms());
        assert!(d.exited.iter().any(|(k, _)| *k == stale_key), "stale identity reported exited");
        assert!(d.started.contains(&real_key), "new process with the reused pid tracked separately");
        assert_eq!(t.get(&real_key).unwrap().info.owner, ProcOwner::Other("reuse".into()));
        assert_eq!(t.get(&stale_key).unwrap().info.owner, ProcOwner::Cli);
        assert_eq!(t.by_pid(pid).unwrap().info.key, real_key);
        // mark_exited picks the live one.
        assert_eq!(t.mark_exited(pid, 0).map(|(k, _)| k), Some(real_key));
        drop(kid);
        t.prune(mlc_protocol::now_ms() + 10, 0);
        // Not `is_empty`: a tagged process of another test that names no `MLC_HOME` is in the table too.
        assert!(t.get(&real_key).is_none() && t.get(&stale_key).is_none());
    }

    #[test]
    fn foreign_home_is_ignored_and_orphans_detected() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path().to_string_lossy().into_owned();
        let owner = ProcOwner::Other("foreign".into());
        let mut env_other = tag_env("other-home-run", &owner, LifetimeKind::Bounded, None, None);
        env_other.push(("MLC_HOME".into(), format!("{h}/not-ours")));
        let mut env_old = tag_env("old-run", &owner, LifetimeKind::Unbounded, None, None);
        env_old.push(("MLC_HOME".into(), h.clone()));
        let a = sleeper(&env_other);
        let b = sleeper(&env_old);
        let mut t = ProcTable::new("this-run");
        t.set_home(Some(h));
        assert!(scan_until(&mut t, |t, _| t.by_pid(b.0.id()).is_some()));
        assert!(t.by_pid(a.0.id()).is_none(), "other instance's process must not be tracked");
        let bk = t.by_pid(b.0.id()).unwrap().info.key;
        assert_eq!(t.run_of(&bk), Some("old-run"));
        assert!(t.orphans_of_other_runs().contains(&bk));
        assert_eq!(t.get(&bk).unwrap().info.lifetime, LifetimeKind::Unbounded);
        assert_eq!(t.get(&bk).unwrap().info.deadline_ms, None);
    }
}
