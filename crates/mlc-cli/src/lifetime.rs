//! Create-wait-delete: every `mlc` invocation has a defined end.
//!
//! * **One-shot** commands (almost all of them) must finish within
//!   [`ONE_SHOT_DEADLINE`], counted from process start and including the
//!   connection to sub-zero and mlcd. Time spent waiting for you to answer a
//!   prompt (`[y/N]`, a message typed on stdin) does not count; such a prompt
//!   waits at most [`IDLE_LIMIT`] for the answer. The one exception is
//!   `subzero install|uninstall`, whose `subzero` child may take up to
//!   [`SUBZERO_CMD_TIMEOUT`] (it loads a LaunchAgent / stops supervised processes).
//! * **Follow** and REPL modes (`tail -f`, `chat`, `send --wait`, `login`
//!   waiting for the browser, `agent spawn --chat`) end after [`IDLE_LIMIT`]
//!   with no activity: no event shown and no line typed.
//! * `--for <duration>` (at most [`MAX_FOR`]; there is no "forever") replaces
//!   both: the command then ends after exactly that total duration.
//! * `mlc mcp` is tethered instead (see [`crate::mcp`]): it ends with its stdin,
//!   its parent process or its mlcd connection.
//!
//! Tests shrink the limits with `MLC_CLI_IDLE_MS` / `MLC_CLI_DEADLINE_MS`. Both
//! are honoured only when `MLC_HOME` is set, so they can't leak into real use.

use crate::cli::{AgentCmd, CatCmd, Cmd, SubzeroCmd, VcsCmd};
use crate::subzero::SUBZERO_CMD_TIMEOUT;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;

/// Follow and REPL modes end after this long without activity. The one place
/// this number lives.
pub const IDLE_LIMIT: Duration = Duration::from_secs(10 * 60);
/// Deadline of a one-shot command (whole run, including connecting).
pub const ONE_SHOT_DEADLINE: Duration = Duration::from_secs(30);
/// Upper bound of `--for`.
pub const MAX_FOR: Duration = Duration::from_secs(24 * 3600);
/// Test-only override of [`IDLE_LIMIT`] in milliseconds (needs `MLC_HOME`).
pub const IDLE_ENV: &str = "MLC_CLI_IDLE_MS";
/// Test-only override of [`ONE_SHOT_DEADLINE`] in milliseconds (needs `MLC_HOME`).
pub const DEADLINE_ENV: &str = "MLC_CLI_DEADLINE_MS";
/// Extra time `subzero install|uninstall` get over their child's timeout.
const SUBZERO_HEADROOM: Duration = Duration::from_secs(10);
/// Exit code of a command that hit its deadline (like timeout(1)).
pub const EXIT_TIMED_OUT: i32 = 124;

/// clap value parser for `--for`: `30s`, `5m`, `2h`, `1h30m` (a bare number is
/// seconds), between 1 s and 24 h.
pub fn parse_for(s: &str) -> Result<Duration, String> {
    let t = s.trim().to_ascii_lowercase();
    if matches!(
        t.as_str(),
        "forever" | "inf" | "infinite" | "infinity" | "never" | "none" | "unlimited" | "0"
    ) {
        return Err(format!(
            "`{s}` is not allowed: every command needs an end (use a duration up to 24h, e.g. 30s, 5m, 2h)"
        ));
    }
    let ms = crate::cli::parse_duration_ms(&t)?;
    let d = Duration::from_millis(ms);
    if d < Duration::from_secs(1) {
        return Err(format!("`{s}` is too short (minimum 1s)"));
    }
    if d > MAX_FOR {
        return Err(format!("`{s}` is too long (maximum 24h)"));
    }
    Ok(d)
}

/// `500ms`, `45s`, `10m`, `1h30m`, `24h`.
pub fn human(d: Duration) -> String {
    let ms = d.as_millis() as u64;
    if ms < 1000 || (ms < 60_000 && !ms.is_multiple_of(1000)) {
        return format!("{ms}ms");
    }
    let s = ms / 1000;
    let (h, m, s) = (s / 3600, (s % 3600) / 60, s % 60);
    let mut out = String::new();
    if h > 0 {
        out.push_str(&format!("{h}h"));
    }
    if m > 0 {
        out.push_str(&format!("{m}m"));
    }
    if s > 0 {
        out.push_str(&format!("{s}s"));
    }
    out
}

fn test_override(var: &str) -> Option<Duration> {
    std::env::var_os("MLC_HOME").filter(|h| !h.is_empty())?;
    let ms: u64 = std::env::var(var).ok()?.trim().parse().ok()?;
    (ms > 0).then(|| Duration::from_millis(ms))
}

/// [`IDLE_LIMIT`], or the test override.
pub fn idle_limit() -> Duration {
    test_override(IDLE_ENV).unwrap_or(IDLE_LIMIT)
}

/// [`ONE_SHOT_DEADLINE`], or the test override.
pub fn one_shot_deadline() -> Duration {
    test_override(DEADLINE_ENV).unwrap_or(ONE_SHOT_DEADLINE)
}

/// How a command ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Must finish within this deadline (or `--for`).
    OneShot(Duration),
    /// Setup is a one-shot; then it follows until idle (or `--for`).
    Follow,
    /// `mlc mcp`: tethered to stdin, parent and mlcd (and `--for` if given).
    Mcp,
}

/// Classify a parsed command.
pub fn kind_of(cmd: &Cmd) -> Kind {
    match cmd {
        Cmd::Mcp { .. } => Kind::Mcp,
        Cmd::Tail { follow: true, .. }
        | Cmd::Chat { .. }
        | Cmd::Send { wait: true, .. }
        | Cmd::Login {
            api_key: None,
            no_wait: false,
            ..
        } => Kind::Follow,
        Cmd::Agent {
            cmd: AgentCmd::Spawn(a),
        } if a.chat => Kind::Follow,
        // These stop sub-zero's supervised processes or load a LaunchAgent: the
        // `subzero` child has its own hard timeout, which fires first.
        Cmd::Subzero {
            cmd: SubzeroCmd::Install { .. } | SubzeroCmd::Uninstall { .. },
        } => Kind::OneShot(SUBZERO_CMD_TIMEOUT + SUBZERO_HEADROOM),
        // Google may take up to about 2 minutes to turn an API on; the confirmation waits on top.
        Cmd::Providers {
            cmd: crate::cli::ProvidersCmd::EnableApi { .. },
        } => Kind::OneShot(ENABLE_API_TIMEOUT),
        // An import of a large history takes minutes; --for still bounds it.
        Cmd::Import { .. } => Kind::OneShot(IMPORT_TIMEOUT),
        // A large project over a slow connection, too. mlcd gives up when the hub falls silent.
        Cmd::Cat { cmd: CatCmd::Clone { .. } }
        | Cmd::Vcs { cmd: VcsCmd::Push { .. } | VcsCmd::Pull { .. } } => Kind::OneShot(TRANSFER_TIMEOUT),
        // Connecting may fetch the server first (`npx`, `uvx`); mlcd gives up after two minutes a step.
        Cmd::McpServers { .. } => Kind::OneShot(ENABLE_API_TIMEOUT + ENABLE_API_TIMEOUT),
        _ => Kind::OneShot(one_shot_deadline()),
    }
}

/// `mlc import`: copying a long history (T3 Code: about a thousand threads) runs for minutes.
pub const IMPORT_TIMEOUT: Duration = Duration::from_secs(2 * 3600);

/// `mlc cat clone`, `mlc vcs push` and `pull`: the whole history of a project may travel.
pub const TRANSFER_TIMEOUT: Duration = Duration::from_secs(12 * 3600);

/// `mlc providers enable-api`: the daemon follows Google's operation for up to 2 minutes.
pub const ENABLE_API_TIMEOUT: Duration = Duration::from_secs(180);

/// A command ran out of time.
#[derive(Clone, Debug)]
pub struct TimedOut {
    pub limit: Duration,
    /// The limit came from `--for`.
    pub by_for: bool,
}

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.by_for {
            write!(f, "gave up after --for {}", human(self.limit))
        } else {
            write!(
                f,
                "gave up after {} without finishing (one-shot deadline; pass --for <duration>, e.g. --for 5m, up to 24h, to allow longer)",
                human(self.limit)
            )
        }
    }
}

impl std::error::Error for TimedOut {}

/// The clock of one `mlc` run: its start, `--for`, and the current deadline
/// (shared, so prompts can pause it and follow modes can take over).
#[derive(Clone, Debug)]
pub struct Clock {
    start: Instant,
    for_: Option<Duration>,
    idle: Duration,
    /// Deadline enforced by [`Clock::bound`]; `None` = none (follow loops
    /// enforce their own, prompts pause it).
    deadline: Arc<watch::Sender<Option<Instant>>>,
    /// The limit the current deadline came from (for the message).
    limit: Arc<std::sync::Mutex<Duration>>,
}

impl Clock {
    pub fn new(for_: Option<Duration>) -> Self {
        Self::with_idle(for_, idle_limit())
    }

    /// [`Clock::new`] with an explicit idle limit.
    pub fn with_idle(for_: Option<Duration>, idle: Duration) -> Self {
        let (tx, _) = watch::channel(None);
        Clock {
            start: Instant::now(),
            for_,
            idle,
            deadline: Arc::new(tx),
            limit: Arc::new(std::sync::Mutex::new(Duration::ZERO)),
        }
    }

    pub fn for_(&self) -> Option<Duration> {
        self.for_
    }

    pub fn idle(&self) -> Duration {
        self.idle
    }

    /// The deadline of a command of this kind, counted from the start. A
    /// follow command's setup gets the one-shot deadline (capped by `--for`).
    pub fn arm(&self, kind: Kind) {
        let limit = match (kind, self.for_) {
            (Kind::Mcp, None) => {
                self.deadline.send_replace(None);
                return;
            }
            (_, Some(f)) if !matches!(kind, Kind::Follow) => f,
            (Kind::OneShot(d), _) => d,
            (_, f) => f.map_or(one_shot_deadline(), |f| f.min(one_shot_deadline())),
        };
        *self.limit.lock().unwrap_or_else(|e| e.into_inner()) = limit;
        self.deadline.send_replace(Some(self.start + limit));
    }

    /// Run `fut` until it finishes or the (possibly moving) deadline passes.
    pub async fn bound<T, F: Future<Output = T>>(&self, fut: F) -> Result<T, TimedOut> {
        let mut rx = self.deadline.subscribe();
        tokio::pin!(fut);
        loop {
            let d = *rx.borrow_and_update();
            tokio::select! {
                biased;
                r = &mut fut => return Ok(r),
                _ = sleep_until_opt(d) => {
                    if rx.borrow().is_some_and(|d| d <= Instant::now()) {
                        let limit = *self.limit.lock().unwrap_or_else(|e| e.into_inner());
                        return Err(TimedOut { limit, by_for: self.for_.is_some() });
                    }
                }
                _ = rx.changed() => {}
            }
        }
    }

    /// Setup is done: a follow loop enforces idle / `--for` from here on.
    pub fn enter_follow(&self) -> Follow {
        self.deadline.send_replace(None);
        let now = Instant::now();
        Follow {
            end: self.for_.map(|f| self.start + f),
            for_: self.for_,
            idle: self.idle,
            last: now,
        }
    }

    /// Wait for a human answer from blocking code (reading stdin). The
    /// one-shot deadline is paused meanwhile; the wait itself ends after the
    /// idle limit.
    pub async fn prompt<T, F>(&self, f: F) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let paused = self.pause();
        let r = tokio::time::timeout(self.idle, tokio::task::spawn_blocking(f)).await;
        drop(paused);
        match r {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(anyhow::anyhow!("reading the answer failed: {e}")),
            Err(_) => Err(anyhow::anyhow!(
                "no answer within {}, giving up",
                human(self.idle)
            )),
        }
    }

    /// Stop the deadline until the guard is dropped; it then moves out by the
    /// time spent paused.
    pub fn pause(&self) -> Paused {
        Paused {
            at: Instant::now(),
            old: self.deadline.send_replace(None),
            deadline: self.deadline.clone(),
        }
    }
}

/// See [`Clock::pause`].
pub struct Paused {
    at: Instant,
    old: Option<Instant>,
    deadline: Arc<watch::Sender<Option<Instant>>>,
}

impl Drop for Paused {
    fn drop(&mut self) {
        if let Some(d) = self.old {
            self.deadline.send_replace(Some(d + self.at.elapsed()));
        }
    }
}

async fn sleep_until_opt(d: Option<Instant>) {
    match d {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

/// Idle / `--for` tracking of a follow or REPL loop.
#[derive(Clone, Debug)]
pub struct Follow {
    end: Option<Instant>,
    for_: Option<Duration>,
    idle: Duration,
    last: Instant,
}

impl Follow {
    /// Something happened (an event was shown, a line was typed).
    pub fn touch(&mut self) {
        self.last = Instant::now();
    }

    /// Print `s` (if any) and count it as activity.
    pub fn show(&mut self, s: &str) {
        if !s.is_empty() {
            self.touch();
            crate::out(s);
        }
    }

    /// When the loop must end.
    pub fn deadline(&self) -> Instant {
        self.end.unwrap_or(self.last + self.idle)
    }

    /// Sleep until [`deadline`](Self::deadline) (re-create it every loop turn).
    pub async fn expired(&self) {
        tokio::time::sleep_until(self.deadline()).await
    }

    /// Why the loop ended, one line.
    pub fn reason(&self) -> String {
        match self.for_ {
            Some(f) => format!("--for {} is up", human(f)),
            None => format!(
                "no activity for {} (pass --for <duration>, e.g. --for 2h, up to 24h, to stay longer)",
                human(self.idle)
            ),
        }
    }

    /// Shown when a follow mode starts: how it will end.
    pub fn ends_hint(&self) -> String {
        match self.for_ {
            Some(f) => format!("ends after {}", human(f)),
            None => format!(
                "ends after {} without activity; --for to change",
                human(self.idle)
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn for_durations() {
        assert_eq!(parse_for("30s"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_for("5m"), Ok(Duration::from_secs(300)));
        assert_eq!(parse_for("2h"), Ok(Duration::from_secs(7200)));
        assert_eq!(parse_for("1h30m"), Ok(Duration::from_secs(5400)));
        assert_eq!(parse_for("90"), Ok(Duration::from_secs(90)));
        assert_eq!(parse_for("24h"), Ok(MAX_FOR));
        assert_eq!(parse_for("1d"), Ok(MAX_FOR));
        assert!(parse_for("24h1s").is_err());
        assert!(parse_for("2d").is_err());
        assert!(parse_for("forever").unwrap_err().contains("not allowed"));
        assert!(parse_for("Forever").is_err());
        assert!(parse_for("inf").is_err());
        assert!(parse_for("0").is_err());
        assert!(parse_for("0s").is_err());
        assert!(parse_for("500ms").is_err());
        assert!(parse_for("").is_err());
        assert!(parse_for("5x").is_err());
    }

    #[test]
    fn human_durations() {
        assert_eq!(human(Duration::from_millis(500)), "500ms");
        assert_eq!(human(Duration::from_millis(1500)), "1500ms");
        assert_eq!(human(Duration::from_secs(30)), "30s");
        assert_eq!(human(IDLE_LIMIT), "10m");
        assert_eq!(human(Duration::from_secs(5430)), "1h30m30s");
        assert_eq!(human(MAX_FOR), "24h");
    }

    #[test]
    fn kinds() {
        use crate::cli::Cli;
        use clap::Parser;
        let k = |args: &[&str]| kind_of(&Cli::parse_from(args).cmd);
        assert_eq!(k(&["mlc", "tail", "r", "-f"]), Kind::Follow);
        assert!(matches!(k(&["mlc", "tail", "r"]), Kind::OneShot(_)));
        assert_eq!(k(&["mlc", "chat", "r"]), Kind::Follow);
        assert_eq!(k(&["mlc", "send", "r", "x", "--wait"]), Kind::Follow);
        assert!(matches!(k(&["mlc", "send", "r", "x"]), Kind::OneShot(_)));
        assert_eq!(k(&["mlc", "login", "openai"]), Kind::Follow);
        assert!(matches!(
            k(&["mlc", "login", "openai", "--no-wait"]),
            Kind::OneShot(_)
        ));
        assert!(matches!(
            k(&["mlc", "login", "xai", "--api-key", "k"]),
            Kind::OneShot(_)
        ));
        assert_eq!(
            k(&["mlc", "agent", "spawn", "p", "-p", "mock", "--chat"]),
            Kind::Follow
        );
        assert_eq!(k(&["mlc", "mcp", "--agent", "a"]), Kind::Mcp);
        assert_eq!(
            k(&["mlc", "subzero", "install", "--yes"]),
            Kind::OneShot(SUBZERO_CMD_TIMEOUT + SUBZERO_HEADROOM)
        );
        assert!(matches!(k(&["mlc", "vcs", "log", "p"]), Kind::OneShot(_)));
        assert_eq!(k(&["mlc", "vcs", "push"]), Kind::OneShot(TRANSFER_TIMEOUT));
    }

    const MS: fn(u64) -> Duration = Duration::from_millis;

    /// `elapsed` is within [want, want + slack).
    fn about(elapsed: Duration, want: Duration) {
        assert!(
            elapsed >= want && elapsed < want + MS(400),
            "elapsed {elapsed:?}, wanted ~{want:?}"
        );
    }

    #[tokio::test]
    async fn one_shot_deadlines() {
        // Times out at the deadline.
        let c = Clock::new(None);
        c.arm(Kind::OneShot(MS(200)));
        let t0 = Instant::now();
        let r = c.bound(std::future::pending::<()>()).await.unwrap_err();
        about(t0.elapsed(), MS(200));
        assert_eq!(r.limit, MS(200));
        assert!(!r.by_for);
        assert!(r.to_string().contains("--for"), "{r}");

        // --for replaces the one-shot deadline.
        let c = Clock::new(Some(MS(300)));
        c.arm(Kind::OneShot(MS(100)));
        let t0 = Instant::now();
        let r = c.bound(std::future::pending::<()>()).await.unwrap_err();
        about(t0.elapsed(), MS(300));
        assert!(r.by_for);
        assert_eq!(r.to_string(), "gave up after --for 300ms");

        // Finishing in time.
        let c = Clock::new(None);
        c.arm(Kind::OneShot(MS(200)));
        assert_eq!(c.bound(async { 7 }).await.unwrap(), 7);

        // Mcp without --for: no deadline of its own.
        let c = Clock::new(None);
        c.arm(Kind::Mcp);
        let r = tokio::time::timeout(MS(300), c.bound(std::future::pending::<()>())).await;
        assert!(r.is_err(), "mcp must not have a deadline of its own");
    }

    #[tokio::test]
    async fn follow_idle_and_for() {
        // Follow: the loop owns the end once setup is done; activity extends it.
        let c = Clock::with_idle(None, MS(300));
        c.arm(Kind::Follow);
        let c2 = c.clone();
        let t0 = Instant::now();
        let reason = c
            .bound(async move {
                let mut f = c2.enter_follow();
                tokio::time::sleep(MS(200)).await;
                f.touch();
                f.expired().await;
                f.reason()
            })
            .await
            .unwrap();
        about(t0.elapsed(), MS(500));
        assert!(reason.starts_with("no activity for 300ms"), "{reason}");
        assert!(reason.contains("--for"), "{reason}");

        // --for: ends after the total, activity or not.
        let c = Clock::with_idle(Some(MS(400)), MS(100));
        c.arm(Kind::Follow);
        let t0 = c.start;
        let mut f = c.enter_follow();
        for _ in 0..5 {
            tokio::time::sleep(MS(50)).await;
            f.touch();
        }
        f.expired().await;
        about(t0.elapsed(), MS(400));
        assert_eq!(f.reason(), "--for 400ms is up");
        assert_eq!(f.ends_hint(), "ends after 400ms");
    }

    #[tokio::test]
    async fn prompts_pause_the_deadline() {
        let c = Clock::new(None);
        c.arm(Kind::OneShot(MS(300)));
        let c2 = c.clone();
        let t0 = Instant::now();
        let r = c
            .bound(async move {
                tokio::time::sleep(MS(100)).await;
                // A slow human: 400 ms at the prompt.
                let answer = c2
                    .prompt(|| {
                        std::thread::sleep(MS(400));
                        42
                    })
                    .await
                    .unwrap();
                assert_eq!(answer, 42);
                std::future::pending::<()>().await
            })
            .await
            .unwrap_err();
        // 300 ms of deadline + 400 ms paused.
        about(t0.elapsed(), MS(700));
        assert!(!r.by_for);

        // The prompt itself ends after the idle limit.
        let c = Clock::with_idle(None, MS(100));
        let e = c.prompt(|| std::thread::sleep(MS(300))).await.unwrap_err();
        assert!(e.to_string().contains("no answer within 100ms"), "{e}");
    }
}
