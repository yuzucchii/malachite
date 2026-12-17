//! Pure formatting helpers for the system widgets (unit tested, gpui-free).

use mlc_protocol::Millis;
use mlc_protocol::subzero::{EnforceAction, EstimateSource, LifetimeKind, ProcInfo, ProcState};

const KIB: f64 = 1024.0;

/// `1.2 GiB`, `380 MiB`, `12 KiB`, `512 B`.
pub fn format_bytes(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= KIB * KIB * KIB {
        let g = b / (KIB * KIB * KIB);
        if g >= 100.0 { format!("{g:.0} GiB") } else { format!("{g:.1} GiB") }
    } else if b >= KIB * KIB {
        format!("{:.0} MiB", b / (KIB * KIB))
    } else if b >= KIB {
        format!("{:.0} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// `45s`, `12m`, `3m 05s` (under 10 minutes), `2h 10m`, `3d 4h`.
pub fn format_duration_ms(ms: u64) -> String {
    let s = ms / 1000;
    if s < 60 {
        format!("{s}s")
    } else if s < 600 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else if s < 86_400 {
        format!("{}h {:02}m", s / 3600, (s % 3600) / 60)
    } else {
        format!("{}d {}h", s / 86_400, (s % 86_400) / 3600)
    }
}

/// True when [`format_duration_ms`] shows seconds for `ms` (the view must
/// re-render every second while such a value is visible).
pub fn shows_seconds(ms: u64) -> bool { ms < 600_000 }

/// `2.4` cores → `2.4`, small values keep two decimals.
pub fn format_cores(cores: f32) -> String {
    if cores < 0.095 { format!("{cores:.2}") } else { format!("{cores:.1}") }
}

/// Shell-ish rendering of argv, truncated to `max` chars (with `…`).
pub fn format_argv(argv: &[String], max: usize) -> String {
    let joined = argv
        .iter()
        .map(|a| if a.is_empty() || a.contains(char::is_whitespace) { format!("'{a}'") } else { a.clone() })
        .collect::<Vec<_>>()
        .join(" ");
    truncate(&joined, max)
}

/// Truncate to `max` chars, appending `…` when cut.
pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

pub fn lifetime_label(l: LifetimeKind) -> &'static str {
    match l {
        LifetimeKind::Bounded => "bounded",
        LifetimeKind::Lease => "lease",
        LifetimeKind::Unbounded => "unbounded",
        LifetimeKind::Daemon => "daemon",
    }
}

pub fn state_label(s: &ProcState) -> String {
    match s {
        ProcState::Running => "running".into(),
        ProcState::Deprioritized => "background".into(),
        ProcState::Overdue => "overdue".into(),
        ProcState::Terminating => "stopping".into(),
        ProcState::Exited { code: Some(c), .. } => format!("exited {c}"),
        ProcState::Exited { signal: Some(s), .. } => format!("signal {s}"),
        ProcState::Exited { .. } => "exited".into(),
    }
}

pub fn enforce_label(a: &EnforceAction) -> &'static str {
    match a {
        EnforceAction::Deprioritize => "moved to background",
        EnforceAction::Term => "sent SIGTERM",
        EnforceAction::Kill => "killed",
        EnforceAction::Reaped => "reaped",
    }
}

/// Where the estimate came from, for tooltips.
pub fn estimate_label(e: &EstimateSource) -> String {
    match e {
        EstimateSource::Hint => "deadline set by the spawner".into(),
        EstimateSource::Rule { pattern } => format!("rule `{pattern}`"),
        EstimateSource::History { p95_ms, samples } => {
            format!("history: p95 {} over {samples} runs", format_duration_ms(*p95_ms))
        }
        EstimateSource::Unknown => "no estimate".into(),
    }
}

/// How the time column reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TimeTone {
    Normal,
    /// Close to (≤ 20 % of the budget left) or past the deadline.
    Warning,
    Danger,
}

/// The "time left / elapsed" column: `4m 10s left`, `over by 6m`, or the
/// elapsed time for processes without a deadline. Also whether the value
/// shows seconds (see [`shows_seconds`]).
pub fn time_column(p: &ProcInfo, now: Millis) -> (String, TimeTone, bool) {
    let elapsed = now.saturating_sub(p.started_ms);
    match p.deadline_ms {
        Some(d) if d > now => {
            let left = d - now;
            let total = d.saturating_sub(p.started_ms).max(1);
            let tone = if left * 5 <= total { TimeTone::Warning } else { TimeTone::Normal };
            (format!("{} left", format_duration_ms(left)), tone, shows_seconds(left))
        }
        Some(d) => {
            let over = now - d;
            (format!("over by {}", format_duration_ms(over)), TimeTone::Danger, shows_seconds(over))
        }
        None => {
            let tone = if p.state == ProcState::Overdue { TimeTone::Danger } else { TimeTone::Normal };
            (format_duration_ms(elapsed), tone, shows_seconds(elapsed))
        }
    }
}

/// Default name offered by "Make daemon…": the signature, slugged
/// (`vite dev` → `vite-dev`).
pub fn suggest_daemon_name(p: &ProcInfo) -> String {
    let base = if p.signature.trim().is_empty() { p.argv.first().cloned().unwrap_or_default() } else { p.signature.clone() };
    let mut out = String::new();
    for c in base.rsplit('/').next().unwrap_or(&base).chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-').to_string();
    if out.is_empty() { "daemon".into() } else { out }
}

/// Daemon names accepted by sub-zero: letters, digits, `-` and `_`.
pub fn validate_daemon_name(name: &str) -> Result<(), &'static str> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Name the daemon");
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err("Use letters, digits, '-' and '_'");
    }
    Ok(())
}

/// Fraction for a meter bar, clamped to `0..=1` (`None` budget → 0).
pub fn fraction(used: f64, budget: f64) -> f32 {
    if budget <= 0.0 { 0.0 } else { (used / budget).clamp(0.0, 1.0) as f32 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::subzero::{ProcKey, ProcOwner, TrackedVia};

    fn proc(started: u64, deadline: Option<u64>) -> ProcInfo {
        ProcInfo {
            key: ProcKey { pid: 1, start_us: 1 },
            ppid: 1,
            pgid: 1,
            owner: ProcOwner::Cli,
            argv: vec!["node".into(), "node_modules/.bin/vite".into(), "dev".into()],
            signature: "vite dev".into(),
            started_ms: started,
            lifetime: LifetimeKind::Bounded,
            estimate: EstimateSource::Unknown,
            deadline_ms: deadline,
            mem_bytes: 0,
            cpu_cores: 0.0,
            state: ProcState::Running,
            tracked_via: TrackedVia::Tag,
        }
    }

    #[test]
    fn bytes_and_durations() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(380 * 1024 * 1024), "380 MiB");
        assert_eq!(format_bytes(12 << 30), "12.0 GiB");
        assert_eq!(format_duration_ms(45_000), "45s");
        assert_eq!(format_duration_ms(185_000), "3m 05s");
        assert_eq!(format_duration_ms(25 * 60_000), "25m");
        assert_eq!(format_duration_ms(130 * 60_000), "2h 10m");
        assert_eq!(format_duration_ms(100 * 3_600_000), "4d 4h");
        assert_eq!(format_cores(0.02), "0.02");
        assert_eq!(format_cores(3.12), "3.1");
    }

    #[test]
    fn argv_truncation() {
        let argv: Vec<String> = ["bash", "-lc", "cargo test -p x"].iter().map(|s| s.to_string()).collect();
        assert_eq!(format_argv(&argv, 100), "bash -lc 'cargo test -p x'");
        assert_eq!(format_argv(&argv, 10), "bash -lc …");
        assert_eq!(format_argv(&argv, 10).chars().count(), 10);
        assert_eq!(truncate("abc", 3), "abc");
    }

    #[test]
    fn time_columns() {
        let now = 100_000_000;
        let (s, tone, secs) = time_column(&proc(now - 10_000, Some(now + 90_000)), now);
        assert_eq!((s.as_str(), tone, secs), ("1m 30s left", TimeTone::Normal, true));
        let (_, tone, _) = time_column(&proc(now - 90_000, Some(now + 10_000)), now);
        assert_eq!(tone, TimeTone::Warning);
        let (s, tone, _) = time_column(&proc(now - 900_000, Some(now - 360_000)), now);
        assert_eq!((s.as_str(), tone), ("over by 6m 00s", TimeTone::Danger));
        let (s, _, secs) = time_column(&proc(now - 25 * 60_000, None), now);
        assert_eq!((s.as_str(), secs), ("25m", false));
    }

    #[test]
    fn daemon_names() {
        assert_eq!(suggest_daemon_name(&proc(0, None)), "vite-dev");
        let mut p = proc(0, None);
        p.signature = String::new();
        p.argv = vec!["/usr/local/bin/mdbook".into()];
        assert_eq!(suggest_daemon_name(&p), "mdbook");
        assert!(validate_daemon_name("vite-dev").is_ok());
        assert!(validate_daemon_name("  ").is_err());
        assert!(validate_daemon_name("a b").is_err());
        assert_eq!(fraction(5.0, 10.0), 0.5);
        assert_eq!(fraction(15.0, 10.0), 1.0);
        assert_eq!(fraction(1.0, 0.0), 0.0);
    }
}
