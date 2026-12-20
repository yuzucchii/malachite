//! Standard 5-field cron expressions (docs/specs/agentic-ui.md, Part 4).
//!
//! Pure and dependency-free: the composer and the CLI validate with
//! [`CronExpr::parse`] when a schedule is added; sub-zero evaluates with
//! [`CronExpr::matches`] / [`CronExpr::next_after`] on local civil time
//! ([`CivilTime::from_unix`] takes the UTC offset, which sub-zero gets from
//! `localtime_r`).
//!
//! `minute hour day-of-month month day-of-week`, each a comma list of `*`,
//! `n`, `a-b`, `*/s`, `a-b/s` or `a/s` (= `a-max/s`). Months take `jan`…`dec`,
//! weekdays `sun`…`sat` (0 and 7 are Sunday). Numbers are plain digits, and a
//! step is at most the field's largest value. As in Vixie cron, a day field
//! that starts with `*` (`*`, `*/2`) counts as unrestricted: when neither day
//! field does, a day matching **either** fires; otherwise a day must match
//! **both** (`0 0 */2 * mon` = odd-numbered Mondays). Errors are sentences meant
//! for people.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Why an expression was rejected.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct CronError(pub String);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    Minute,
    Hour,
    Dom,
    Month,
    Dow,
}

impl Field {
    const ALL: [Field; 5] = [Field::Minute, Field::Hour, Field::Dom, Field::Month, Field::Dow];
    fn name(self) -> &'static str {
        match self {
            Field::Minute => "minute",
            Field::Hour => "hour",
            Field::Dom => "day of month",
            Field::Month => "month",
            Field::Dow => "day of week",
        }
    }
    fn range(self) -> (u32, u32) {
        match self {
            Field::Minute => (0, 59),
            Field::Hour => (0, 23),
            Field::Dom => (1, 31),
            Field::Month => (1, 12),
            Field::Dow => (0, 7),
        }
    }
    fn names(self) -> &'static [&'static str] {
        match self {
            Field::Month => &["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"],
            Field::Dow => &["sun", "mon", "tue", "wed", "thu", "fri", "sat"],
            _ => &[],
        }
    }
}

/// A parsed expression. Each field is a bit set of allowed values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CronExpr {
    source: String,
    minutes: u64,
    hours: u32,
    dom: u32,
    months: u16,
    /// Bit 0..=6, Sunday = 0.
    dow: u8,
    /// The field starts with `*` (Vixie's `DOM_STAR` / `DOW_STAR`).
    dom_any: bool,
    dow_any: bool,
    /// The minute / hour field starts with `*` (Vixie's `MIN_STAR` / `HR_STAR`).
    minute_any: bool,
    hour_any: bool,
}

impl fmt::Display for CronExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(&self.source) }
}

fn err(field: Field, msg: impl fmt::Display) -> CronError { CronError(format!("{}: {msg}", field.name())) }

/// Plain decimal digits only (no sign, no spaces). `Err(())` = not a number;
/// `Ok(None)` = digits too large for a `u32`.
fn digits(s: &str) -> Result<Option<u32>, ()> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(());
    }
    Ok(s.parse().ok())
}

fn value(field: Field, s: &str) -> Result<u32, CronError> {
    let (lo, hi) = field.range();
    if let Some(i) = field.names().iter().position(|n| s.eq_ignore_ascii_case(n)) {
        return Ok(i as u32 + if field == Field::Month { 1 } else { 0 });
    }
    let v = digits(s).map_err(|_| {
        if field.names().is_empty() {
            err(field, format!("`{s}` is not a number"))
        } else {
            err(field, format!("`{s}` is not a number or a name like `{}`", field.names()[0]))
        }
    })?;
    match v {
        Some(v) if (lo..=hi).contains(&v) => Ok(v),
        _ => Err(err(field, format!("{s} is out of range {lo}–{hi}"))),
    }
}

/// Bits allowed by one field; also whether it starts with `*` (Vixie's
/// "star" flag: `*` and `*/n` both count as unrestricted for the day rule).
fn parse_field(field: Field, s: &str) -> Result<(u64, bool), CronError> {
    let (lo, hi) = field.range();
    let mut bits = 0u64;
    let any = s.starts_with('*');
    for item in s.split(',') {
        if item.is_empty() {
            return Err(err(field, format!("empty item in `{s}`")));
        }
        let (range, step) = match item.split_once('/') {
            Some((r, st)) => {
                let st = match digits(st) {
                    Err(()) => return Err(err(field, format!("step `{st}` is not a number"))),
                    Ok(Some(0)) => return Err(err(field, "a step must be at least 1")),
                    Ok(Some(n)) if n <= hi => n,
                    Ok(_) => return Err(err(field, format!("step {st} is larger than {hi}"))),
                };
                (r, Some(st))
            }
            None => (item, None),
        };
        let (a, b) = if range == "*" {
            (lo, hi)
        } else if let Some((a, b)) = range.split_once('-') {
            let (a, b) = (value(field, a)?, value(field, b)?);
            if a > b {
                return Err(err(field, format!("range `{range}` goes backwards")));
            }
            (a, b)
        } else {
            let a = value(field, range)?;
            (a, if step.is_some() { hi } else { a })
        };
        // Values are at most 59 and steps at most `hi`, so this can't overflow.
        let step = step.unwrap_or(1);
        let mut v = a;
        while v <= b {
            bits |= 1 << v;
            v += step;
        }
    }
    Ok((bits, any))
}

impl CronExpr {
    /// Parse and validate. Rejects anything that is not exactly five fields,
    /// out-of-range values, backwards ranges, zero steps, and dates that never
    /// occur (`0 0 30 2 *`).
    pub fn parse(s: &str) -> Result<CronExpr, CronError> {
        let fields: Vec<&str> = s.split_whitespace().collect();
        if fields.len() != 5 {
            let hint = if s.trim_start().starts_with('@') { " (shortcuts like @daily are not supported)" } else { "" };
            return Err(CronError(format!(
                "a schedule needs 5 fields (minute hour day-of-month month day-of-week), got {}{hint}",
                fields.len()
            )));
        }
        let mut parsed = [(0u64, false); 5];
        for (i, f) in Field::ALL.into_iter().enumerate() {
            parsed[i] = parse_field(f, fields[i])?;
        }
        let dow = parsed[4].0;
        let e = CronExpr {
            minute_any: parsed[0].1,
            hour_any: parsed[1].1,
            source: fields.join(" "),
            minutes: parsed[0].0,
            hours: parsed[1].0 as u32,
            dom: parsed[2].0 as u32,
            months: parsed[3].0 as u16,
            dow: ((dow | (dow >> 7)) & 0x7f) as u8,
            dom_any: parsed[2].1,
            dow_any: parsed[4].1,
        };
        // When the day fields combine with AND, a day of month must exist in some
        // allowed month (the weekday then comes round in some year).
        if e.days_and() {
            let possible = (1..=12u32)
                .filter(|m| e.months & (1 << m) != 0)
                .any(|m| (1..=days_in_month(2000, m)).any(|d| e.dom & (1 << d) != 0));
            if !possible {
                return Err(CronError(format!("`{}` never fires: no allowed month has that day", e.source)));
            }
        }
        Ok(e)
    }

    /// The expression, normalized to single spaces.
    pub fn as_str(&self) -> &str { &self.source }

    /// Vixie's day rule: AND when either day field starts with `*`, else OR.
    fn days_and(&self) -> bool { self.dom_any || self.dow_any }

    fn day_matches(&self, t: &CivilTime) -> bool {
        let dom = self.dom & (1 << t.day) != 0;
        let dow = self.dow & (1 << t.weekday) != 0;
        if self.days_and() { dom && dow } else { dom || dow }
    }

    /// The minute or hour field starts with `*` (Vixie's "wildcard" jobs, as
    /// opposed to fixed-time ones). Across a daylight-saving change a fixed-time
    /// job runs once for a repeated hour and at the change for a skipped one; a
    /// wildcard job follows the clock.
    pub fn wildcard_time(&self) -> bool { self.minute_any || self.hour_any }

    /// Do the two expressions fire at exactly the same minutes? (`0 9 * * 1-5`
    /// and `0 9 * * mon-fri`, `*/1 * * * *` and `* * * * *`.)
    pub fn same_times(&self, other: &CronExpr) -> bool {
        const ALL_DOM: u32 = 0xFFFF_FFFE; // days 1–31
        const ALL_DOW: u8 = 0x7F;
        // The set of days, canonically: OR with a full side is every day.
        let days = |e: &CronExpr| {
            if !e.days_and() && (e.dom == ALL_DOM || e.dow == ALL_DOW) { (true, ALL_DOM, ALL_DOW) } else { (e.days_and(), e.dom, e.dow) }
        };
        self.minutes == other.minutes && self.hours == other.hours && self.months == other.months && days(self) == days(other)
    }

    /// Does the expression fire at minute `t`?
    pub fn matches(&self, t: &CivilTime) -> bool {
        self.minutes & (1 << t.minute) != 0
            && self.hours & (1 << t.hour) != 0
            && self.months & (1 << t.month) != 0
            && self.day_matches(t)
    }

    /// First minute strictly after `t` at which the expression fires (searches
    /// up to 8 years ahead; `None` beyond, e.g. `0 0 29 2 *` across a gap).
    pub fn next_after(&self, t: &CivilTime) -> Option<CivilTime> {
        let mut day = CivilTime { hour: 0, minute: 0, ..*t };
        let mut first = true;
        for _ in 0..(366 * 8) {
            if self.months & (1 << day.month) != 0 && self.day_matches(&day) {
                for h in 0..24u32 {
                    if self.hours & (1 << h) == 0 || (first && h < t.hour) {
                        continue;
                    }
                    for m in 0..60u32 {
                        if self.minutes & (1 << m) == 0 || (first && h == t.hour && m <= t.minute) {
                            continue;
                        }
                        return Some(CivilTime { hour: h, minute: m, ..day });
                    }
                }
            }
            first = false;
            day = day.next_day();
        }
        None
    }

    /// Catch-up policy: did a run fall in `(last, now]`? sub-zero then runs the
    /// command **once**, however many runs were missed.
    pub fn missed(&self, last: &CivilTime, now: &CivilTime) -> bool { self.next_after(last).is_some_and(|n| n <= *now) }
}

// ─────────────────────── next fire time in a real time zone ───────────────────────
//
// Moved from sub-zero's `ScheduleClock::next_fire` (autonomy.md §1.1) so mlcd evaluates nudge timetables with the same
// tested, daylight-saving-safe code. Sub-zero keeps a thin wrapper that passes its clock's offsets.

/// Largest daylight-saving shift handled exactly (Vixie cron's bound too).
const MAX_SHIFT_SECS: i64 = 3 * 3600;

/// The instants (Unix seconds) at which local time reads a given minute.
#[derive(Debug, PartialEq, Eq)]
enum LocalMinute {
    /// Once, or twice (in the hour repeated when clocks go back), earliest first.
    At(Vec<i64>),
    /// Never: skipped when clocks went forward. The moment of the change.
    Skipped(i64),
}

/// When local time reads `l`, given the UTC offset (seconds) at a Unix second.
fn local_minute(off: &dyn Fn(i64) -> i64, l: &CivilTime) -> LocalMinute {
    let base = l.to_unix(0);
    // The offsets a day either side cover any change near `l`.
    let (before, after) = (off(base - 86_400), off(base + 86_400));
    let mut at: Vec<i64> = [before, after].into_iter().map(|o| base - o).filter(|u| base - off(*u) == *u).collect();
    at.sort_unstable();
    at.dedup();
    if !at.is_empty() {
        return LocalMinute::At(at);
    }
    // Skipped: the change lies between the two readings; find it.
    let (mut lo, mut hi) = (base - before.max(after), base - before.min(after));
    let off_lo = off(lo);
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if off(mid) == off_lo { lo = mid } else { hi = mid }
    }
    LocalMinute::Skipped(hi + (60 - hi.rem_euclid(60)) % 60)
}

/// The UTC offset (seconds) of `tz` at a Unix second.
fn tz_offset(tz: &mlc_when::jiff::tz::TimeZone, secs: i64) -> i64 {
    mlc_when::jiff::Timestamp::from_second(secs).map(|t| i64::from(tz.to_offset(t).seconds())).unwrap_or(0)
}

impl CronExpr {
    /// First fire time (epoch ms) strictly after the minute of `after_ms`, in the Mac's local time zone
    /// (`TimeZone::system()`, the zone `localtime_r` gives). See [`CronExpr::next_fire_with`] for daylight saving.
    pub fn next_fire_local(&self, after_ms: crate::Millis) -> Option<crate::Millis> {
        self.next_fire_in(&mlc_when::jiff::tz::TimeZone::system(), after_ms)
    }

    /// [`CronExpr::next_fire_local`] in a given zone.
    pub fn next_fire_in(&self, tz: &mlc_when::jiff::tz::TimeZone, after_ms: crate::Millis) -> Option<crate::Millis> {
        self.next_fire_with(after_ms, |ms| tz_offset(tz, (ms / 1000) as i64))
    }

    /// First fire time (epoch ms) strictly after the minute of `after_ms`, where `utc_offset_secs(at_ms)` is the UTC
    /// offset of local time at an instant. Daylight saving is handled as Vixie cron does:
    /// * Clocks go forward (a local hour is skipped): a fixed-time job ([`CronExpr::wildcard_time`] false) due in the
    ///   skipped hour runs once at the change; a wildcard job (`*` minute or hour) skips those times.
    /// * Clocks go back (a local hour repeats): a fixed-time job runs at the first occurrence only; a wildcard job runs
    ///   at both.
    pub fn next_fire_with(&self, after_ms: crate::Millis, utc_offset_secs: impl Fn(crate::Millis) -> i64) -> Option<crate::Millis> {
        let off = |secs: i64| utc_offset_secs(secs.max(0) as u64 * 1000);
        let after = (after_ms / 1000) as i64;
        let after = after - after.rem_euclid(60);
        let fixed = !self.wildcard_time();
        let now_off = off(after);
        // Clocks going back soon: local times before now's come round again.
        let lookback = if off(after + MAX_SHIFT_SECS) < now_off { MAX_SHIFT_SECS } else { 0 };
        let mut local = CivilTime::from_unix(after - lookback, now_off);
        let mut best: Option<i64> = None;
        for _ in 0..10_000 {
            let Some(l) = self.next_after(&local) else { break };
            local = l;
            if let Some(b) = best {
                // A later local minute can only be earlier in time if clocks
                // went back shortly before `b`, and then by at most the shift.
                let back_before_b = off(b - MAX_SHIFT_SECS) > off(b);
                if !back_before_b || l.to_unix(0) - off(b) - MAX_SHIFT_SECS >= b {
                    break;
                }
            }
            let candidates = match local_minute(&off, &l) {
                LocalMinute::At(at) if fixed => at.into_iter().take(1).collect(),
                LocalMinute::At(at) => at,
                LocalMinute::Skipped(change) if fixed => vec![change],
                LocalMinute::Skipped(_) => Vec::new(),
            };
            if let Some(u) = candidates.into_iter().find(|u| *u > after) {
                best = Some(best.map_or(u, |b| b.min(u)));
            }
        }
        best.map(|u| u.max(0) as u64 * 1000)
    }
}

/// A local wall-clock minute. Ordered chronologically.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CivilTime {
    pub year: i32,
    /// 1–12.
    pub month: u32,
    /// 1–31.
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    /// 0 = Sunday. Derived from the date (kept last so ordering ignores it).
    pub weekday: u32,
}

fn is_leap(y: i32) -> bool { (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 }

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        2 if is_leap(y) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since 1970-01-01 → (year, month, day). Howard Hinnant's algorithm.
fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = (yoe + era * 400 + if m <= 2 { 1 } else { 0 }) as i32;
    (y, m, d)
}

fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = i64::from(y) - if m <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

impl CivilTime {
    /// A date and time; the weekday is computed. Panics on an invalid date.
    pub fn new(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> CivilTime {
        assert!((1..=12).contains(&month) && day >= 1 && day <= days_in_month(year, month) && hour < 24 && minute < 60);
        let days = days_from_civil(year, month, day);
        CivilTime { year, month, day, hour, minute, weekday: (days + 4).rem_euclid(7) as u32 }
    }

    /// Local time of a Unix timestamp (seconds), given the UTC offset in seconds
    /// (`tm_gmtoff`). Seconds are dropped.
    pub fn from_unix(secs: i64, utc_offset_secs: i64) -> CivilTime {
        let local = secs + utc_offset_secs;
        let days = local.div_euclid(86_400);
        let rem = local.rem_euclid(86_400);
        let (y, m, d) = civil_from_days(days);
        CivilTime {
            year: y,
            month: m,
            day: d,
            hour: (rem / 3600) as u32,
            minute: (rem % 3600 / 60) as u32,
            weekday: (days + 4).rem_euclid(7) as u32,
        }
    }

    /// Unix seconds of this local minute, given the UTC offset in seconds.
    pub fn to_unix(&self, utc_offset_secs: i64) -> i64 {
        days_from_civil(self.year, self.month, self.day) * 86_400 + i64::from(self.hour) * 3600 + i64::from(self.minute) * 60
            - utc_offset_secs
    }

    fn next_day(&self) -> CivilTime {
        let (mut y, mut m, mut d) = (self.year, self.month, self.day + 1);
        if d > days_in_month(y, m) {
            d = 1;
            m += 1;
            if m > 12 {
                m = 1;
                y += 1;
            }
        }
        CivilTime { year: y, month: m, day: d, hour: 0, minute: 0, weekday: (self.weekday + 1) % 7 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> CivilTime { CivilTime::new(y, mo, d, h, mi) }
    fn e(s: &str) -> CronExpr { CronExpr::parse(s).unwrap() }
    fn bad(s: &str) -> String { CronExpr::parse(s).unwrap_err().0 }

    #[test]
    fn rejects_malformed_with_clear_messages() {
        assert!(bad("* * * *").contains("needs 5 fields"), "{}", bad("* * * *"));
        assert!(bad("* * * * * *").contains("got 6"));
        assert!(bad("@daily").contains("@daily are not supported"));
        assert_eq!(bad("61 * * * *"), "minute: 61 is out of range 0–59");
        assert_eq!(bad("* 24 * * *"), "hour: 24 is out of range 0–23");
        assert_eq!(bad("* * 0 * *"), "day of month: 0 is out of range 1–31");
        assert_eq!(bad("* * * 13 *"), "month: 13 is out of range 1–12");
        assert_eq!(bad("* * * * 8"), "day of week: 8 is out of range 0–7");
        assert_eq!(bad("*/0 * * * *"), "minute: a step must be at least 1");
        assert_eq!(bad("*/x * * * *"), "minute: step `x` is not a number");
        assert_eq!(bad("5-1 * * * *"), "minute: range `5-1` goes backwards");
        assert_eq!(bad("1,,2 * * * *"), "minute: empty item in `1,,2`");
        assert_eq!(bad("a * * * *"), "minute: `a` is not a number");
        assert_eq!(bad("* * * foo *"), "month: `foo` is not a number or a name like `jan`");
        assert!(bad("0 0 30 2 *").contains("never fires"));
        assert!(bad("0 0 31 apr,jun *").contains("never fires"));
        assert!(CronExpr::parse("0 0 29 2 *").is_ok());
        assert!(CronExpr::parse("0 0 31 2 mon").is_ok(), "either day field may match");
    }

    #[test]
    fn huge_steps_and_signs_are_rejected_not_overflowed() {
        // Used to panic (debug) or wrap (release) in the step loop.
        assert_eq!(bad("1/4294967295 * * * *"), "minute: step 4294967295 is larger than 59");
        assert_eq!(bad("*/99999999999 * * * *"), "minute: step 99999999999 is larger than 59");
        assert_eq!(bad("0 */24 * * *"), "hour: step 24 is larger than 23");
        assert!(CronExpr::parse("*/59 * * * *").is_ok());
        assert_eq!(bad("+5 * * * *"), "minute: `+5` is not a number");
        assert_eq!(bad("*/+5 * * * *"), "minute: step `+5` is not a number");
        assert_eq!(bad("99999999999 * * * *"), "minute: 99999999999 is out of range 0–59");
    }

    #[test]
    fn starred_day_fields_combine_like_vixie() {
        // `*/2` counts as unrestricted, so the day fields combine with AND.
        let odd_mondays = e("0 0 */2 * mon");
        assert!(odd_mondays.matches(&t(2026, 12, 7, 0, 0))); // Monday the 7th
        assert!(!odd_mondays.matches(&t(2026, 12, 14, 0, 0))); // Monday the 14th
        assert!(!odd_mondays.matches(&t(2026, 12, 9, 0, 0))); // Wednesday the 9th
        let every_other_day = e("0 0 */2 * *");
        assert!(every_other_day.matches(&t(2026, 12, 9, 0, 0)) && !every_other_day.matches(&t(2026, 12, 10, 0, 0)));
        // Weekdays restricted with a starred day of month: AND as well.
        assert!(!e("0 0 */2 * */2").matches(&t(2026, 12, 7, 0, 0))); // odd day, Monday (1)
        assert!(e("0 0 */2 * */2").matches(&t(2026, 12, 1, 0, 0))); // odd day, Tuesday (2)
        // AND that can never happen is refused.
        assert!(bad("0 0 30 2 */2").contains("never fires"));
    }

    #[test]
    fn same_times_ignores_spelling() {
        assert!(e("0 9 * * 1-5").same_times(&e("0 9 * * mon-fri")));
        assert!(e("*/1 * * * *").same_times(&e("* * * * *")));
        assert!(e("0 0 1-31 * *").same_times(&e("0 0 * * *")));
        assert!(e("0 0 1-31 * mon").same_times(&e("0 0 * * *")), "OR with a full side is every day");
        assert!(e("0 0 * jan-dec 0-6").same_times(&e("0 0 * * 7,1-6")));
        assert!(!e("0 0 * * mon").same_times(&e("0 0 * * *")));
        assert!(!e("0 0 1 * mon").same_times(&e("0 0 1 * *")));
        assert!(!e("0 9 * * *").same_times(&e("0 10 * * *")));
    }

    #[test]
    fn wildcard_time_follows_the_star_flags() {
        assert!(e("* * * * *").wildcard_time() && e("*/5 * * * *").wildcard_time() && e("0 * * * *").wildcard_time());
        assert!(e("0 */2 * * *").wildcard_time());
        assert!(!e("30 2 * * *").wildcard_time() && !e("0,30 1-3 * * *").wildcard_time());
    }

    #[test]
    fn accepts_standard_forms() {
        for s in ["* * * * *", "*/5 * * * *", "0 9 * * mon-fri", "30 2 1,15 * *", "0 0 * jan-mar/2 0,7", "5/15 * * * *", "0 12 * * 7"] {
            assert!(CronExpr::parse(s).is_ok(), "{s}");
        }
        assert_eq!(e("  */5   *  * * *").as_str(), "*/5 * * * *");
    }

    #[test]
    fn matches_minutes_and_days() {
        let every5 = e("*/5 * * * *");
        assert!(every5.matches(&t(2026, 12, 17, 10, 35)));
        assert!(!every5.matches(&t(2026, 12, 17, 10, 36)));
        let weekdays = e("0 9 * * mon-fri");
        assert!(weekdays.matches(&t(2026, 12, 17, 9, 0))); // Thursday
        assert!(!weekdays.matches(&t(2026, 12, 19, 9, 0))); // Saturday
        let sunday = e("0 12 * * 7");
        assert!(sunday.matches(&t(2026, 12, 20, 12, 0)));
        // dom OR dow when both are restricted.
        let either = e("0 0 1 * fri");
        assert!(either.matches(&t(2026, 12, 1, 0, 0))); // Tuesday the 1st
        assert!(either.matches(&t(2026, 12, 18, 0, 0))); // Friday
        assert!(!either.matches(&t(2026, 12, 17, 0, 0)));
        let stepped = e("5/15 * * * *");
        assert!([5, 20, 35, 50].iter().all(|&m| stepped.matches(&t(2026, 1, 1, 0, m))));
        assert!(!stepped.matches(&t(2026, 1, 1, 0, 0)));
    }

    #[test]
    fn next_after_crosses_hours_days_and_years() {
        assert_eq!(e("*/5 * * * *").next_after(&t(2026, 12, 17, 10, 35)), Some(t(2026, 12, 17, 10, 40)));
        assert_eq!(e("*/5 * * * *").next_after(&t(2026, 12, 17, 10, 57)), Some(t(2026, 12, 17, 11, 0)));
        assert_eq!(e("0 9 * * mon-fri").next_after(&t(2026, 12, 18, 9, 0)), Some(t(2026, 12, 21, 9, 0)));
        assert_eq!(e("0 0 1 1 *").next_after(&t(2026, 12, 31, 23, 59)), Some(t(2027, 1, 1, 0, 0)));
        assert_eq!(e("0 0 29 2 *").next_after(&t(2026, 3, 1, 0, 0)), Some(t(2028, 2, 29, 0, 0)));
        assert_eq!(e("30 8 * * *").next_after(&t(2026, 12, 17, 8, 29)), Some(t(2026, 12, 17, 8, 30)));
    }

    #[test]
    fn catch_up_is_a_single_yes() {
        let hourly = e("0 * * * *");
        assert!(hourly.missed(&t(2026, 12, 17, 8, 0), &t(2026, 12, 17, 12, 30)));
        assert!(!hourly.missed(&t(2026, 12, 17, 8, 0), &t(2026, 12, 17, 8, 59)));
        assert!(hourly.missed(&t(2026, 12, 17, 8, 0), &t(2026, 12, 17, 9, 0)));
    }

    const EST: i64 = -5 * 3600;
    const EDT: i64 = -4 * 3600;

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> crate::Millis { CivilTime::new(y, mo, d, h, mi).to_unix(0) as u64 * 1000 }

    /// The DST rules (moved from sub-zero's schedule tests), checked against any `next` in New York's zone.
    fn check_new_york(next_fire: &dyn Fn(&CronExpr, crate::Millis) -> Option<crate::Millis>) {
        let next = |cron: &str, at: crate::Millis| next_fire(&e(cron), at).unwrap();
        // Spring forward, 2027-03-14 07:00Z: 02:00 EST → 03:00 EDT.
        // Never at or before the time it is asked from.
        for cron in ["0 * * * *", "0 2 * * *", "30 2 * * *", "*/5 * * * *", "* * * * *", "45 1 * * *", "59 2 * * *"] {
            for m in 0..60 {
                let now = utc(2027, 3, 14, 6, m) + 30_000;
                assert!(next(cron, now) > now, "{cron} from 06:{m:02}:30Z");
            }
        }
        // Fixed times in the skipped hour run once, at the change.
        assert_eq!(next("30 2 * * *", utc(2027, 3, 13, 12, 0)), utc(2027, 3, 14, 7, 0));
        assert_eq!(next("30 2 * * *", utc(2027, 3, 14, 6, 59)), utc(2027, 3, 14, 7, 0));
        assert_eq!(next("30 2 * * *", utc(2027, 3, 14, 7, 0)), utc(2027, 3, 15, 6, 30));
        // Wildcard times follow the clock: 01:00 EST, then 03:00 EDT.
        assert_eq!(next("0 * * * *", utc(2027, 3, 14, 5, 30)), utc(2027, 3, 14, 6, 0));
        assert_eq!(next("0 * * * *", utc(2027, 3, 14, 6, 0)), utc(2027, 3, 14, 7, 0));
        assert_eq!(next("0 * * * *", utc(2027, 3, 14, 7, 0)), utc(2027, 3, 14, 8, 0));
        assert_eq!(next("*/5 * * * *", utc(2027, 3, 14, 6, 55)), utc(2027, 3, 14, 7, 0));
        assert_eq!(next("*/5 * * * *", utc(2027, 3, 14, 7, 0)), utc(2027, 3, 14, 7, 5));
        assert_eq!(next("* 2 * * *", utc(2027, 3, 14, 6, 59)), utc(2027, 3, 15, 6, 0));
        // Fall back, 2026-11-01 06:00Z: 02:00 EDT → 01:00 EST. A fixed time in the repeated hour runs once.
        assert_eq!(next("30 1 * * *", utc(2026, 10, 31, 12, 0)), utc(2026, 11, 1, 5, 30));
        assert_eq!(next("30 1 * * *", utc(2026, 11, 1, 5, 30)), utc(2026, 11, 2, 6, 30));
        assert_eq!(next("30 1 * * *", utc(2026, 11, 1, 6, 0)), utc(2026, 11, 2, 6, 30), "not again at 01:30 EST");
        assert_eq!(next("30 1 * * *", utc(2026, 11, 1, 6, 15)), utc(2026, 11, 2, 6, 30));
        // Wildcard times run in both.
        assert_eq!(next("*/30 * * * *", utc(2026, 11, 1, 5, 0)), utc(2026, 11, 1, 5, 30));
        assert_eq!(next("*/30 * * * *", utc(2026, 11, 1, 5, 30)), utc(2026, 11, 1, 6, 0));
        assert_eq!(next("*/30 * * * *", utc(2026, 11, 1, 6, 0)), utc(2026, 11, 1, 6, 30));
        assert_eq!(next("*/30 * * * *", utc(2026, 11, 1, 6, 30)), utc(2026, 11, 1, 7, 0));
        assert_eq!(next("0 * * * *", utc(2026, 11, 1, 5, 0)), utc(2026, 11, 1, 6, 0));
        assert_eq!(next("* * * * *", utc(2026, 11, 1, 5, 59)), utc(2026, 11, 1, 6, 0));
        // Ordinary days are untouched.
        assert_eq!(next("0 9 * * *", utc(2026, 12, 17, 10, 0)), utc(2026, 12, 17, 14, 0));
        assert_eq!(next("0 9 * * *", utc(2026, 7, 1, 10, 0)), utc(2026, 7, 1, 13, 0));
    }

    #[test]
    fn next_fire_handles_daylight_saving_with_given_offsets() {
        // The table of sub-zero's ManualClock: offsets that change at the 2026/2027 transitions.
        let zone = [(0, EST), (utc(2026, 3, 8, 7, 0), EDT), (utc(2026, 11, 1, 6, 0), EST), (utc(2027, 3, 14, 7, 0), EDT)];
        let off = move |ms: crate::Millis| zone.iter().take_while(|(from, _)| *from <= ms).last().map_or(0, |(_, o)| *o);
        check_new_york(&|e, at| e.next_fire_with(at, off));
    }

    #[test]
    fn next_fire_handles_daylight_saving_in_new_york() {
        let tz = mlc_when::jiff::tz::TimeZone::get("America/New_York").unwrap();
        check_new_york(&|e, at| e.next_fire_in(&tz, at));
    }

    #[test]
    fn next_fire_local_is_in_the_future() {
        let now = crate::now_ms();
        let n = e("*/5 * * * *").next_fire_local(now).unwrap();
        assert!(n > now && n - now <= 5 * 60_000);
    }

    #[test]
    fn civil_time_roundtrips_unix() {
        let c = CivilTime::from_unix(0, 0);
        assert_eq!(c, t(1970, 1, 1, 0, 0));
        assert_eq!(c.weekday, 4);
        let secs = t(2026, 12, 17, 10, 35).to_unix(0);
        assert_eq!(CivilTime::from_unix(secs + 59, 0), t(2026, 12, 17, 10, 35));
        // UTC+1: local 11:35.
        assert_eq!(CivilTime::from_unix(secs, 3600), t(2026, 12, 17, 11, 35));
        assert_eq!(t(2026, 12, 17, 11, 35).to_unix(3600), secs);
        assert_eq!(t(2026, 12, 17, 0, 0).weekday, 4); // Thursday
        assert_eq!(CivilTime::from_unix(-86_400, 0), t(1969, 12, 31, 0, 0));
    }
}
