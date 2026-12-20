//! # mlc-when — times in plain English (docs/specs/autonomy.md §1)
//!
//! People type and read times in English: "every weekday at 9:30", "in 2 hours", "tomorrow at 3pm". Cron is still
//! accepted as input, but [`describe_cron`] never hands a raw cron string back to a person.
//!
//! * [`parse`] turns text into a [`When`]: a fixed gap ([`When::Every`]), a calendar timetable stored as a 5-field cron
//!   string ([`When::Calendar`]) or one instant ([`When::Once`]).
//! * [`describe`], [`describe_cron`], [`describe_span`], [`describe_at`] and [`relative`] turn them back into English.
//!
//! A small front end of our own reads the common phrases (the table in autonomy.md §1.4 is the test table below);
//! `hron` reads the rest of the repeating timetables and describes unusual cron strings, and `interim` reads the rest of
//! the one-time moments. hron is never used to compute a next time (its `next_from` answers in UTC): the evaluator of
//! repeating timetables is `mlc_protocol::cron::CronExpr`, which re-exports this crate as `mlc_protocol::when` and
//! checks every [`When::Calendar`] it produces.
//!
//! Every time means the zone of the `now` passed in (the Mac's zone in practice). An explicit zone ("in
//! America/New_York") is refused. Errors ([`WhenError`]) are one sentence each, meant for people.

use jiff::civil::{Date, Weekday};
use jiff::tz::TimeZone;
use jiff::{Span, SpanTotal, Timestamp, ToSpan, Unit, Zoned};
use std::fmt;

pub use jiff;

/// When something happens.
#[derive(Clone, Debug)]
pub enum When {
    /// A fixed gap, measured from the last fire ("every 10 minutes"). Watches only; schedules compile it to cron
    /// ([`When::to_cron`]). Always at least one minute.
    Every(Span),
    /// A calendar timetable ("every weekday at 9:30"). Stored and evaluated as a 5-field cron string.
    Calendar { cron: String },
    /// Once, at an absolute instant ("in 2 hours", "tomorrow at 3pm"), in epoch milliseconds.
    Once { at_ms: i64 },
}

impl PartialEq for When {
    fn eq(&self, other: &When) -> bool {
        match (self, other) {
            (When::Every(a), When::Every(b)) => span_minutes(*a) == span_minutes(*b),
            (When::Calendar { cron: a }, When::Calendar { cron: b }) => a == b,
            (When::Once { at_ms: a }, When::Once { at_ms: b }) => a == b,
            _ => false,
        }
    }
}

impl When {
    /// The gap of an [`When::Every`] in whole minutes.
    pub fn every_minutes(&self) -> Option<i64> {
        match self {
            When::Every(s) => span_minutes(*s),
            _ => None,
        }
    }

    /// The instant of a [`When::Once`].
    pub fn once_at_ms(&self) -> Option<i64> {
        match self {
            When::Once { at_ms } => Some(*at_ms),
            _ => None,
        }
    }

    pub fn is_once(&self) -> bool { matches!(self, When::Once { .. }) }

    /// The 5-field cron string a schedule stores. An [`When::Every`] compiles only when the gap divides an hour
    /// (1–30 minutes) or a day (1–12 hours); a [`When::Once`] becomes the matching yearly cron (`M H D Mo *`) in the
    /// zone of `now`, so a store reader that knows nothing of one-time runs can still parse it.
    pub fn to_cron(&self, now: &Zoned) -> Result<String, WhenError> {
        match self {
            When::Calendar { cron } => Ok(cron.clone()),
            When::Once { at_ms } => {
                let z = zoned_at(*at_ms, now.time_zone())?;
                Ok(format!("{} {} {} {} *", z.minute(), z.hour(), z.day(), z.month()))
            }
            When::Every(s) => {
                let t = span_minutes(*s).unwrap_or(0);
                if (1..=30).contains(&t) && 60 % t == 0 {
                    return Ok(if t == 1 { "* * * * *".into() } else { format!("*/{t} * * * *") });
                }
                if t >= 60 && t % 60 == 0 {
                    let h = t / 60;
                    if h <= 12 && 24 % h == 0 {
                        return Ok(if h == 1 { "0 * * * *".into() } else { format!("0 */{h} * * *") });
                    }
                }
                Err(WhenError(SCHEDULE_GAP.into()))
            }
        }
    }
}

/// What a schedule says about a gap it can't repeat on.
pub const SCHEDULE_GAP: &str =
    "A schedule can repeat every 1–30 min that divides an hour, or every 1–12 hours that divides a day; try 'every day at 9am' for other timetables.";

/// Why some text could not be read: one sentence for people.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WhenError(pub String);

impl fmt::Display for WhenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(&self.0) }
}

impl std::error::Error for WhenError {}

fn gibberish(text: &str) -> WhenError {
    WhenError(format!("I couldn't read '{}'. Try 'every 10 minutes', 'every weekday at 9:30' or 'tomorrow at 3pm'.", text.trim()))
}

fn passed() -> WhenError { WhenError("That time has passed.".into()) }

// ─────────────────────────────── spans ───────────────────────────────

/// Whole minutes of a span (days count as 24 hours). `None` for calendar units (months, years) or an error.
fn span_minutes(s: Span) -> Option<i64> {
    if s.get_months() != 0 || s.get_years() != 0 {
        return None;
    }
    s.total(SpanTotal::from(Unit::Minute).days_are_24_hours()).ok().map(|m| m.floor() as i64)
}

fn span_seconds(s: Span) -> Option<f64> {
    if s.get_months() != 0 || s.get_years() != 0 {
        return None;
    }
    s.total(SpanTotal::from(Unit::Second).days_are_24_hours()).ok()
}

/// A length of time: "30 minutes", "1h 30m", "2 hours", "an hour", "1 hour and 30 minutes", "P1D". Must be more than
/// zero.
pub fn parse_duration(text: &str) -> Result<Span, WhenError> {
    let t = normalize(text);
    if t.is_empty() {
        return Err(WhenError("Say how long, like '30 minutes' or '2 hours'.".into()));
    }
    let mut words: Vec<String> = t.split(' ').filter(|w| *w != "and").map(str::to_string).collect();
    if let Some(first) = words.first_mut()
        && (first == "a" || first == "an")
    {
        *first = "1".into();
    }
    if words.first().is_some_and(|w| w == "half") && words.get(1).is_some_and(|w| w == "an" || w == "a") && words.get(2).is_some_and(|w| w == "hour") {
        return Ok(30.minutes());
    }
    let joined = words.join(" ");
    let iso = joined.to_ascii_uppercase();
    let span: Span = joined.parse().or_else(|_| iso.parse()).map_err(|_| {
        WhenError(format!("I couldn't read '{}' as a length of time. Try '30 minutes', '2 hours' or '1h 30m'.", text.trim()))
    })?;
    if span.is_negative() {
        return Err(WhenError("A length of time can't be negative.".into()));
    }
    if span.is_zero() {
        return Err(WhenError("A length of time must be more than zero.".into()));
    }
    Ok(span)
}

/// A gap in plain English: "1 hour 30 minutes", "10 minutes", "2 days".
pub fn describe_span(s: Span) -> String {
    let Some(secs) = span_seconds(s) else { return format!("{s:#}") };
    let secs = secs.round() as i64;
    if secs < 60 {
        return plural(secs, "second");
    }
    let mins = secs / 60;
    let (d, h, m) = (mins / 1440, mins % 1440 / 60, mins % 60);
    let mut parts = Vec::new();
    if d > 0 {
        parts.push(plural(d, "day"));
    }
    if h > 0 {
        parts.push(plural(h, "hour"));
    }
    if m > 0 {
        parts.push(plural(m, "minute"));
    }
    parts.join(" ")
}

fn plural(n: i64, unit: &str) -> String { if n == 1 { format!("1 {unit}") } else { format!("{n} {unit}s") } }

/// A span made of whole minutes, balanced into days, hours and minutes.
fn minutes_span(t: i64) -> Span {
    let (d, h, m) = (t / 1440, t % 1440 / 60, t % 60);
    Span::new().days(d).hours(h).minutes(m)
}

// ─────────────────────────────── text ───────────────────────────────

/// Lowercase, single spaces, no trailing period, `9 am` → `9am`, `a.m.` → `am`.
fn normalize(text: &str) -> String {
    let lower = text.to_lowercase().replace("a.m.", "am").replace("p.m.", "pm").replace(", ", " , ");
    let lower = lower.trim().trim_end_matches(['.', ',']).to_string();
    let mut out: Vec<String> = Vec::new();
    for w in lower.split_whitespace() {
        if w == "," {
            out.push(",".into());
            continue;
        }
        if (w == "am" || w == "pm") && out.last().is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit() || b == b':')) {
            out.last_mut().unwrap().push_str(w);
            continue;
        }
        out.push(w.to_string());
    }
    // Drop commas that are not part of a cron list.
    out.retain(|w| w != ",");
    out.join(" ")
}

/// `9`, `9:30`, `09:00`, `3pm`, `9:30am`, `noon`, `midnight` → (hour, minute) in 24-hour time.
fn parse_time(w: &str) -> Option<(i8, i8)> {
    match w {
        "noon" | "midday" => return Some((12, 0)),
        "midnight" => return Some((0, 0)),
        _ => {}
    }
    let (body, half) = if let Some(b) = w.strip_suffix("am") {
        (b, Some(false))
    } else if let Some(b) = w.strip_suffix("pm") {
        (b, Some(true))
    } else {
        (w, None)
    };
    let (h, m) = match body.split_once(':') {
        Some((h, m)) if m.len() == 2 => (h, m),
        Some(_) => return None,
        None => (body, "0"),
    };
    if h.is_empty() || h.len() > 2 || !h.bytes().all(|b| b.is_ascii_digit()) || !m.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (h, m): (i8, i8) = (h.parse().ok()?, m.parse().ok()?);
    if m > 59 {
        return None;
    }
    match half {
        Some(pm) => {
            if !(1..=12).contains(&h) {
                return None;
            }
            Some((if pm { h % 12 + 12 } else { h % 12 }, m))
        }
        None if h <= 23 => Some((h, m)),
        None => None,
    }
}

fn weekday_of(w: &str) -> Option<Weekday> {
    let w = w.strip_suffix('s').filter(|b| b.len() >= 5).unwrap_or(w); // "mondays"
    Some(match w {
        "monday" | "mon" => Weekday::Monday,
        "tuesday" | "tue" | "tues" => Weekday::Tuesday,
        "wednesday" | "wed" | "weds" => Weekday::Wednesday,
        "thursday" | "thu" | "thur" | "thurs" => Weekday::Thursday,
        "friday" | "fri" => Weekday::Friday,
        "saturday" | "sat" => Weekday::Saturday,
        "sunday" | "sun" => Weekday::Sunday,
        _ => return None,
    })
}

const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
const MONTH_NAMES: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
const DAY_NAMES: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];

fn month_of(w: &str) -> Option<i8> {
    let full = ["january", "february", "march", "april", "may", "june", "july", "august", "september", "october", "november", "december"];
    if w == "sept" {
        return Some(9);
    }
    MONTHS.iter().position(|m| *m == w).or_else(|| full.iter().position(|m| *m == w)).map(|i| i as i8 + 1)
}

/// `24`, `24th`, `1st`, `2nd`, `3rd` → 1–31.
fn day_number(w: &str) -> Option<i8> {
    let d = w.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let suffix = &w[d.len()..];
    if !matches!(suffix, "" | "st" | "nd" | "rd" | "th") || d.is_empty() || d.len() > 2 || !d.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: i8 = d.parse().ok()?;
    (1..=31).contains(&n).then_some(n)
}

fn ordinal(n: u32) -> String {
    let suffix = match (n % 10, n % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

const ZONE_WORDS: [&str; 16] =
    ["utc", "gmt", "est", "edt", "cst", "cdt", "mst", "mdt", "pst", "pdt", "cet", "cest", "bst", "jst", "ist", "z"];

fn looks_like_zone(w: &str) -> bool { w.contains('/') || ZONE_WORDS.contains(&w) || w.starts_with("utc+") || w.starts_with("utc-") }

/// A friendly name for a zone ("Eastern Time"), or its IANA name.
pub fn zone_name(tz: &TimeZone) -> String {
    let iana = tz.iana_name().unwrap_or("");
    let friendly = match iana {
        "America/New_York" | "America/Detroit" | "America/Toronto" | "US/Eastern" => "Eastern Time",
        "America/Chicago" | "US/Central" | "America/Winnipeg" => "Central Time",
        "America/Denver" | "US/Mountain" | "America/Edmonton" => "Mountain Time",
        "America/Phoenix" => "Arizona Time",
        "America/Los_Angeles" | "US/Pacific" | "America/Vancouver" => "Pacific Time",
        "America/Anchorage" => "Alaska Time",
        "Pacific/Honolulu" => "Hawaii Time",
        "Europe/London" => "UK Time",
        "Europe/Paris" | "Europe/Berlin" | "Europe/Madrid" | "Europe/Rome" | "Europe/Amsterdam" => "Central European Time",
        "Asia/Tokyo" => "Japan Time",
        "UTC" | "Etc/UTC" => "UTC",
        "" => "your local time",
        other => other,
    };
    friendly.to_string()
}

fn zone_refused(now: &Zoned) -> WhenError {
    WhenError(format!("Times are always in your Mac's time zone ({}); leave out 'in …'.", zone_name(now.time_zone())))
}

fn zoned_at(at_ms: i64, tz: &TimeZone) -> Result<Zoned, WhenError> {
    Timestamp::from_millisecond(at_ms).map(|t| t.to_zoned(tz.clone())).map_err(|_| WhenError("That time is out of range.".into()))
}

fn at_ms(z: &Zoned) -> i64 { z.timestamp().as_millisecond() }

// ─────────────────────────────── parse ───────────────────────────────

/// Read a time typed by a person, relative to `now` (and in its zone). See the module docs and autonomy.md §1.4.
pub fn parse(text: &str, now: &Zoned) -> Result<When, WhenError> {
    let t = normalize(text);
    if t.is_empty() {
        return Err(WhenError("Say when, like 'every 10 minutes', 'every weekday at 9:30' or 'tomorrow at 3pm'.".into()));
    }
    let words: Vec<&str> = t.split(' ').collect();
    // An explicit zone at the end ("… in America/New_York", "… utc").
    if words.len() >= 3 && words[words.len() - 2] == "in" && looks_like_zone(words[words.len() - 1]) {
        return Err(zone_refused(now));
    }
    if let Some(cron) = as_cron(&words) {
        return Ok(When::Calendar { cron });
    }
    let first = words[0];
    let rewritten: Option<Vec<&str>> = match first {
        "every" | "each" => Some(words[1..].to_vec()),
        "daily" => Some([&["day"][..], &words[1..]].concat()),
        "hourly" => Some([&["hour"][..], &words[1..]].concat()),
        "weekdays" => Some([&["weekday"][..], &words[1..]].concat()),
        "weekends" => Some([&["weekend"][..], &words[1..]].concat()),
        "weekly" => Some([&["week"][..], &words[1..]].concat()),
        "monthly" => Some([&["month"][..], &words[1..]].concat()),
        _ => None,
    };
    if let Some(rest) = rewritten {
        return parse_every(&rest, text, now);
    }
    parse_once(&words, text, now)
}

/// Five fields of cron characters (the first three digits, `*`, `/`, `,`, `-` only).
fn as_cron(words: &[&str]) -> Option<String> {
    if words.len() != 5 {
        return None;
    }
    let plain = |w: &str| !w.is_empty() && w.bytes().all(|b| b.is_ascii_digit() || b"*/,-".contains(&b));
    let named = |w: &str| !w.is_empty() && w.bytes().all(|b| b.is_ascii_alphanumeric() || b"*/,-".contains(&b));
    (words[..3].iter().all(|w| plain(w)) && words[3..].iter().all(|w| named(w)) && words.iter().any(|w| w.contains('*') || w.bytes().any(|b| b.is_ascii_digit())))
        .then(|| words.join(" "))
}

fn parse_every(rest: &[&str], original: &str, now: &Zoned) -> Result<When, WhenError> {
    if rest.is_empty() {
        return Err(gibberish(original));
    }
    if rest == ["minute"] {
        return Ok(When::Every(1.minute()));
    }
    if rest == ["hour"] {
        return Ok(When::Every(1.hour()));
    }
    if rest.contains(&"from") || rest.contains(&"between") {
        return via_hron(rest, original, now);
    }
    // "every 0 …" never repeats.
    if rest[0].trim_start_matches('0').is_empty()
        || (rest[0].starts_with('0') && rest[0].trim_start_matches('0').bytes().next().is_some_and(|b| b.is_ascii_alphabetic()))
    {
        return Err(WhenError("'every 0 …' never repeats; use a gap of at least 1 minute.".into()));
    }
    // A gap: "10 minutes", "10m", "1h 30m", "2 hours", "day"? (no: "every day" is a calendar).
    if rest[0].bytes().next().is_some_and(|b| b.is_ascii_digit())
        && let Ok(span) = parse_duration(&rest.join(" "))
    {
        let Some(secs) = span_seconds(span) else {
            return Err(WhenError("Use days, hours or minutes for a gap; for monthly timetables try 'every month on the 1st at 9am'.".into()));
        };
        if secs < 60.0 {
            return Err(WhenError("The shortest gap is 1 minute.".into()));
        }
        let mins = (secs / 60.0).floor() as i64;
        return Ok(When::Every(minutes_span(mins)));
    }
    if let Some(cron) = calendar(rest) {
        return Ok(When::Calendar { cron });
    }
    via_hron(rest, original, now)
}

/// `<days> [at <times>]` or `month on the <day> [at <times>]` → cron.
fn calendar(rest: &[&str]) -> Option<String> {
    let at = rest.iter().position(|w| *w == "at");
    let (days, times) = match at {
        Some(i) => (&rest[..i], &rest[i + 1..]),
        None => {
            // "every day 9am": a trailing time without "at".
            match rest.last().and_then(|w| parse_time(w).filter(|_| w.ends_with('m') || w.contains(':') || *w == "noon" || *w == "midnight")) {
                Some(_) => (&rest[..rest.len() - 1], &rest[rest.len() - 1..]),
                None => (rest, &[][..]),
            }
        }
    };
    let times: Vec<(i8, i8)> = if times.is_empty() {
        vec![(9, 0)]
    } else {
        times.iter().filter(|w| **w != "and").map(|w| parse_time(w)).collect::<Option<Vec<_>>>()?
    };
    let minute = times[0].1;
    if times.iter().any(|t| t.1 != minute) {
        return None;
    }
    let mut hours: Vec<i8> = times.iter().map(|t| t.0).collect();
    hours.sort_unstable();
    hours.dedup();
    let hours = hours.iter().map(|h| h.to_string()).collect::<Vec<_>>().join(",");
    let (dom, dow) = match days {
        ["day"] | ["days"] => ("*".to_string(), "*".to_string()),
        ["weekday"] | ["weekdays"] => ("*".into(), "1-5".into()),
        ["weekend"] | ["weekends"] => ("*".into(), "0,6".into()),
        ["month", rest @ ..] => {
            let rest: Vec<&str> = rest.iter().copied().filter(|w| !matches!(*w, "on" | "the" | "and")).collect();
            let ds = rest.iter().map(|w| day_number(w)).collect::<Option<Vec<_>>>()?;
            if ds.is_empty() {
                return None;
            }
            (ds.iter().map(|d| d.to_string()).collect::<Vec<_>>().join(","), "*".into())
        }
        list => {
            let mut ds: Vec<i8> = list
                .iter()
                .filter(|w| !matches!(**w, "and" | "&" | "on"))
                .map(|w| weekday_of(w).map(|d| d.to_sunday_zero_offset()))
                .collect::<Option<Vec<_>>>()?;
            if ds.is_empty() {
                return None;
            }
            ds.sort_unstable();
            ds.dedup();
            ("*".into(), ds.iter().map(|d| d.to_string()).collect::<Vec<_>>().join(","))
        }
    };
    Some(format!("{minute} {hours} {dom} * {dow}"))
}

/// Times rewritten to `HH:MM` for hron (it knows no am/pm), then hron reads it.
fn via_hron(rest: &[&str], original: &str, now: &Zoned) -> Result<When, WhenError> {
    let words: Vec<String> = rest
        .iter()
        .map(|w| match parse_time(w) {
            Some((h, m)) if w.ends_with('m') || w.contains(':') || *w == "noon" || *w == "midnight" => format!("{h:02}:{m:02}"),
            _ => match *w {
                "minutes" | "mins" | "minute" => "min".to_string(),
                "between" => "from".to_string(),
                "and" if rest.contains(&"between") => "to".to_string(),
                other => other.to_string(),
            },
        })
        .collect();
    // A bare hour after from/to ("from 9 to 5" is too ambiguous; hron needs HH:MM).
    let text = format!("every {}", words.join(" "));
    let s = hron::Schedule::parse(&text).map_err(|_| gibberish(original))?;
    if s.timezone().is_some() {
        return Err(zone_refused(now));
    }
    let cron = s.to_cron().map_err(|_| WhenError(format!("'{}' is too complex for a timetable; try 'every weekday at 9:30'.", original.trim())))?;
    Ok(When::Calendar { cron })
}

/// One-time moments.
fn parse_once(words: &[&str], original: &str, now: &Zoned) -> Result<When, WhenError> {
    if words[0] == "in" && words.len() > 1 {
        let span = parse_duration(&words[1..].join(" ")).map_err(|_| gibberish(original))?;
        let at = now.checked_add(span).map_err(|_| WhenError("That time is too far away.".into()))?;
        return Ok(When::Once { at_ms: at_ms(&at) });
    }
    if let Some(r) = once_ours(words, now) {
        return r;
    }
    // interim reads the rest ("5 hours ago", "next week", …); a lone "at" after a day word is dropped for it.
    let mut ws: Vec<&str> = words.to_vec();
    if ws.first() == Some(&"on") || ws.first() == Some(&"at") {
        ws.remove(0);
    }
    let ws: Vec<&str> = ws.into_iter().filter(|w| *w != "at").collect();
    match interim::parse_date_string(&ws.join(" "), now.clone(), interim::Dialect::Us) {
        Ok(z) if z.timestamp() <= now.timestamp() => Err(passed()),
        Ok(z) => Ok(When::Once { at_ms: at_ms(&z) }),
        Err(_) => Err(gibberish(original)),
    }
}

enum DayWord {
    Today,
    Tomorrow,
    Weekday { day: Weekday, next: bool },
    Date { date: Date, year_given: bool },
}

/// `[on|at] [today|tomorrow|[next] <weekday>|<month> <day> [year]|<day> <month>|YYYY-MM-DD] [at] [<time>]`.
/// `None` when the words don't have that shape (interim gets them).
fn once_ours(words: &[&str], now: &Zoned) -> Option<Result<When, WhenError>> {
    let mut i = 0;
    if matches!(words.first(), Some(&"on") | Some(&"at")) {
        i = 1;
    }
    let today = now.date();
    let mut day: Option<DayWord> = None;
    match words.get(i).copied() {
        Some("today") | Some("tonight") => {
            day = Some(DayWord::Today);
            i += 1;
        }
        Some("tomorrow") => {
            day = Some(DayWord::Tomorrow);
            i += 1;
        }
        Some("next") => {
            let d = weekday_of(words.get(i + 1)?)?;
            day = Some(DayWord::Weekday { day: d, next: true });
            i += 2;
        }
        Some(w) if weekday_of(w).is_some() => {
            day = Some(DayWord::Weekday { day: weekday_of(w)?, next: false });
            i += 1;
        }
        Some(w) if month_of(w).is_some() => {
            let m = month_of(w)?;
            let d = day_number(words.get(i + 1)?)?;
            i += 2;
            let (year, given) = match words.get(i).and_then(|y| (y.len() == 4).then(|| y.parse::<i16>().ok()).flatten()) {
                Some(y) => {
                    i += 1;
                    (y, true)
                }
                None => (today.year(), false),
            };
            let Ok(date) = Date::new(year, m, d) else { return Some(Err(WhenError(format!("{} {d} is not a date.", MONTH_NAMES[m as usize - 1])))) };
            day = Some(DayWord::Date { date, year_given: given });
        }
        Some(w) if day_number(w).is_some() && words.get(i + 1).and_then(|m| month_of(m)).is_some() => {
            let d = day_number(w)?;
            let m = month_of(words[i + 1])?;
            i += 2;
            let Ok(date) = Date::new(today.year(), m, d) else { return Some(Err(WhenError(format!("{} {d} is not a date.", MONTH_NAMES[m as usize - 1])))) };
            day = Some(DayWord::Date { date, year_given: false });
        }
        Some(w) if w.len() == 10 && w.as_bytes()[4] == b'-' => {
            let date: Date = w.parse().ok()?;
            day = Some(DayWord::Date { date, year_given: true });
            i += 1;
        }
        _ => {}
    }
    if words.get(i) == Some(&"at") {
        i += 1;
    }
    let time = match words.get(i) {
        Some(w) => {
            let t = parse_time(w)?;
            // A bare number with no day word is not a time ("5"), unless it came after "at".
            if day.is_none() && !(w.ends_with('m') || w.contains(':') || *w == "noon" || *w == "midnight" || words.first() == Some(&"at")) {
                return None;
            }
            i += 1;
            Some(t)
        }
        None => None,
    };
    if i != words.len() || (day.is_none() && time.is_none()) {
        return None;
    }
    let (h, m) = time.unwrap_or((9, 0));
    let tz = now.time_zone().clone();
    let at = |d: Date| d.at(h, m, 0, 0).to_zoned(tz.clone()).ok();
    let later = |z: &Zoned| z.timestamp() > now.timestamp();
    let result = match day {
        None => {
            // Today, or tomorrow if that time has already passed.
            let z = at(today)?;
            if later(&z) { z } else { at(today.tomorrow().ok()?)? }
        }
        Some(DayWord::Today) => {
            if time.is_none() {
                return Some(Err(WhenError("Say what time today, like 'today at 6pm'.".into())));
            }
            let z = at(today)?;
            if !later(&z) {
                return Some(Err(passed()));
            }
            z
        }
        Some(DayWord::Tomorrow) => at(today.tomorrow().ok()?)?,
        Some(DayWord::Weekday { day, next }) => {
            let mut d = today;
            let mut tries = 0;
            loop {
                if d.weekday() == day && (d != today || !next) {
                    let z = at(d)?;
                    if later(&z) {
                        break z;
                    }
                }
                d = d.tomorrow().ok()?;
                tries += 1;
                if tries > 14 {
                    return None;
                }
            }
        }
        Some(DayWord::Date { date, year_given }) => {
            let z = at(date)?;
            if later(&z) {
                z
            } else if year_given {
                return Some(Err(passed()));
            } else {
                let next_year = Date::new(date.year() + 1, date.month(), date.day()).ok()?;
                at(next_year)?
            }
        }
    };
    Some(Ok(When::Once { at_ms: at_ms(&result) }))
}

// ─────────────────────────────── describe ───────────────────────────────

/// `9:30 am`, `12:00 pm`, `12:00 am`.
pub fn time_of_day(h: u32, m: u32) -> String {
    let half = if h < 12 { "am" } else { "pm" };
    let h12 = if h.is_multiple_of(12) { 12 } else { h % 12 };
    format!("{h12}:{m:02} {half}")
}

/// Always English.
pub fn describe(w: &When, now: &Zoned) -> String {
    match w {
        When::Every(s) => match span_minutes(*s) {
            Some(1) => "every minute".into(),
            Some(60) => "every hour".into(),
            _ => format!("every {}", describe_span(*s)),
        },
        When::Calendar { cron } => describe_cron(cron),
        When::Once { at_ms } => format!("{} ({})", describe_at(*at_ms, now), relative(*at_ms, now)),
    }
}

/// An instant: "today at 4:12 pm", "tomorrow at 3:00 pm", "yesterday at 9:00 am", "Fri Dec 25 at 8:00 pm" (with the
/// year when it is not this year).
pub fn describe_at(at_ms: i64, now: &Zoned) -> String {
    let Ok(z) = zoned_at(at_ms, now.time_zone()) else { return "at an unknown time".into() };
    let (d, today) = (z.date(), now.date());
    let time = time_of_day(z.hour() as u32, z.minute() as u32);
    if d == today {
        format!("today at {time}")
    } else if today.tomorrow().is_ok_and(|t| t == d) {
        format!("tomorrow at {time}")
    } else if today.yesterday().is_ok_and(|y| y == d) {
        format!("yesterday at {time}")
    } else if d.year() == today.year() {
        format!("{} at {time}", day_label(d))
    } else {
        format!("{} {} at {time}", day_label(d), d.year())
    }
}

/// `Mon Dec 21`.
pub fn day_label(d: Date) -> String {
    let wd = &DAY_NAMES[d.weekday().to_sunday_zero_offset() as usize][..3];
    format!("{wd} {} {}", MONTH_NAMES[d.month() as usize - 1], d.day())
}

/// How far away an instant is: "in 7 min", "12 min ago", "in 2 hours", "in 7h 40m", "in 3 days", "in less than a
/// minute", "just now".
pub fn relative(at_ms: i64, now: &Zoned) -> String {
    let diff = at_ms - at_ms_now(now);
    let mins = (diff.abs() + 30_000) / 60_000;
    let body = if mins == 0 {
        return if diff >= 0 { "in less than a minute".into() } else { "just now".into() };
    } else if mins < 60 {
        format!("{mins} min")
    } else if mins < 1440 {
        let (h, m) = (mins / 60, mins % 60);
        if m == 0 { plural(h, "hour") } else { format!("{h}h {m}m") }
    } else {
        let (d, h) = (mins / 1440, mins % 1440 / 60);
        if h == 0 { plural(d, "day") } else { format!("{d}d {h}h") }
    };
    if diff >= 0 { format!("in {body}") } else { format!("{body} ago") }
}

fn at_ms_now(now: &Zoned) -> i64 { now.timestamp().as_millisecond() }

/// A cron string in English. Never the cron itself: anything this crate and hron can't describe reads "on a custom
/// timetable" (`mlc_protocol::when` adds the next two times to that).
pub fn describe_cron(cron: &str) -> String {
    ours(cron).or_else(|| by_hron(cron)).unwrap_or_else(|| CUSTOM.to_string())
}

/// What [`describe_cron`] says when neither we nor hron can describe a timetable.
pub const CUSTOM: &str = "on a custom timetable";

fn num(s: &str) -> Option<u32> { (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().ok()).flatten() }

fn nums(s: &str) -> Option<Vec<u32>> { s.split(',').map(num).collect() }

/// A day-of-week field as a set of 0–6 (Sunday = 0). Names, numbers, ranges and `7`.
fn dow_set(s: &str) -> Option<Vec<u32>> {
    let one = |v: &str| -> Option<u32> {
        let names = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];
        names.iter().position(|n| v.eq_ignore_ascii_case(n)).map(|i| i as u32).or_else(|| num(v).filter(|n| *n <= 7).map(|n| n % 7))
    };
    let mut out = Vec::new();
    for item in s.split(',') {
        match item.split_once('-') {
            Some((a, b)) => {
                let (a, b) = (one(a)?, one(b)?);
                let b = if b == 0 && a > 0 { 7 } else { b };
                if a > b {
                    return None;
                }
                out.extend((a..=b).map(|d| d % 7));
            }
            None => out.push(one(item)?),
        }
    }
    out.sort_unstable();
    out.dedup();
    Some(out)
}

fn month_num(s: &str) -> Option<u32> {
    MONTHS.iter().position(|n| s.eq_ignore_ascii_case(n)).map(|i| i as u32 + 1).or_else(|| num(s).filter(|m| (1..=12).contains(m)))
}

fn and_list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

fn times_at(m: u32, hours: &[u32]) -> String { and_list(&hours.iter().map(|h| time_of_day(*h, m)).collect::<Vec<_>>()) }

/// Our own wording for the shapes in the §1.4 table.
fn ours(cron: &str) -> Option<String> {
    let f: Vec<&str> = cron.split_whitespace().collect();
    if f.len() != 5 {
        return None;
    }
    let (mi, ho, dom, mon, dow) = (f[0], f[1], f[2], f[3], f[4]);
    let every_n = |s: &str| s.strip_prefix("*/").and_then(num);
    if dom == "*" && mon == "*" && dow == "*" {
        match (mi, ho) {
            ("*", "*") => return Some("every minute".into()),
            (m, "*") if every_n(m).is_some() => {
                let n = every_n(m)?;
                return Some(if n == 1 { "every minute".into() } else { format!("every {n} minutes") });
            }
            (m, "*") if num(m).is_some() => {
                let m = num(m)?;
                return Some(if m == 0 { "every hour".into() } else { format!("every hour at {m} minutes past") });
            }
            (m, h) if num(m).is_some() && every_n(h).is_some() => {
                let (m, n) = (num(m)?, every_n(h)?);
                let base = if n == 1 { "every hour".to_string() } else { format!("every {n} hours") };
                return Some(if m == 0 { base } else { format!("{base} at {m} minutes past") });
            }
            (m, h) if num(m).is_some() && h.contains('/') && !h.contains(',') => {
                let (range, step) = h.split_once('/')?;
                let (a, b) = range.split_once('-')?;
                let (m, a, b, n) = (num(m)?, num(a)?, num(b)?, num(step)?);
                if a > b || n == 0 || b > 23 {
                    return None;
                }
                let last = a + (b - a) / n * n;
                let gap = if n == 1 { "every hour".to_string() } else { format!("every {n} hours") };
                return Some(format!("{gap} from {} to {}", time_of_day(a, m), time_of_day(last, m)));
            }
            _ => {}
        }
    }
    let m = num(mi).filter(|m| *m < 60)?;
    let hours = nums(ho).filter(|h| !h.is_empty() && h.iter().all(|h| *h < 24))?;
    let at = times_at(m, &hours);
    if mon == "*" {
        if dom == "*" {
            let days = if dow == "*" { (0..7).collect() } else { dow_set(dow)? };
            return Some(match days.as_slice() {
                [0, 1, 2, 3, 4, 5, 6] => format!("every day at {at}"),
                [1, 2, 3, 4, 5] => format!("every weekday at {at}"),
                [0, 6] => format!("every weekend at {at}"),
                list => {
                    // Monday first, Sunday last.
                    let mut l: Vec<u32> = list.to_vec();
                    l.sort_by_key(|d| (d + 6) % 7);
                    format!("every {} at {at}", and_list(&l.iter().map(|d| DAY_NAMES[*d as usize].to_string()).collect::<Vec<_>>()))
                }
            });
        }
        if dow == "*" {
            let days = nums(dom).filter(|d| d.iter().all(|d| (1..=31).contains(d)))?;
            return Some(format!("every month on the {} at {at}", and_list(&days.iter().map(|d| ordinal(*d)).collect::<Vec<_>>())));
        }
        return None;
    }
    if dow == "*" && hours.len() == 1 {
        let d = num(dom).filter(|d| (1..=31).contains(d))?;
        let mo = month_num(mon)?;
        return Some(format!("every year on {} {d} at {at}", MONTH_NAMES[mo as usize - 1]));
    }
    None
}

/// hron's description with its `HH:MM` times rewritten to 12-hour and day and month names capitalized.
fn by_hron(cron: &str) -> Option<String> {
    let s = hron::Schedule::from_cron(cron).ok()?.to_string();
    let words: Vec<String> = s
        .split(' ')
        .map(|w| {
            let (core, tail) = w.find(',').map_or((w, ""), |i| (&w[..i], &w[i..]));
            let out = if let Some((h, m)) = core.split_once(':').and_then(|(h, m)| Some((num(h)?, num(m)?))) {
                time_of_day(h, m)
            } else if let Some(d) = weekday_of(core) {
                DAY_NAMES[d.to_sunday_zero_offset() as usize].to_string()
            } else if let Some(mo) = month_of(core) {
                MONTH_NAMES[mo as usize - 1].to_string()
            } else {
                core.to_string()
            };
            out + tail
        })
        .collect();
    let out = words.join(" ");
    (!out.contains('*') && !out.trim().is_empty()).then_some(out)
}

#[cfg(test)]
mod tests;
