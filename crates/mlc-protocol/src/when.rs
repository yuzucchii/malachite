//! Plain-English times (docs/specs/autonomy.md §1): [`mlc_when`] re-exported, plus the glue to [`CronExpr`].
//!
//! * [`parse_local`] reads what a person typed in the Mac's time zone and checks every [`When::Calendar`] with
//!   [`CronExpr::parse`], so the two parsers can never disagree.
//! * [`describe_cron_local`] is [`describe_cron`] that, for a timetable nobody can put in words, adds the next two
//!   times ("on a custom timetable (next: Mon Dec 21 at 9:30 am, then Tue Dec 22 at 9:30 am)"). A raw cron string never
//!   reaches a person (§1.5).
//! * [`next_line`] is the "next: tomorrow at 9:30 am (in 7h 40m) · last: 12 min ago, ok" of a schedule row.

pub use mlc_when::*;

use crate::cron::CronExpr;
use crate::Millis;
use mlc_when::jiff::tz::TimeZone;
use mlc_when::jiff::{Timestamp, Zoned};

/// `now_ms` in the Mac's time zone (`TimeZone::system()`, the zone `localtime_r` gives sub-zero).
pub fn local(now_ms: Millis) -> Zoned { in_zone(now_ms, TimeZone::system()) }

/// `ms` in a given zone (tests pin one).
pub fn in_zone(ms: Millis, tz: TimeZone) -> Zoned {
    Timestamp::from_millisecond(ms as i64).unwrap_or(Timestamp::UNIX_EPOCH).to_zoned(tz)
}

/// [`parse`] in the Mac's zone, with a [`When::Calendar`] checked by [`CronExpr::parse`].
pub fn parse_local(text: &str, now_ms: Millis) -> Result<When, WhenError> { parse_at(text, &local(now_ms)) }

/// [`parse`] with a [`When::Calendar`] checked by [`CronExpr::parse`], normalized the way it parses.
pub fn parse_at(text: &str, now: &Zoned) -> Result<When, WhenError> {
    match parse(text, now)? {
        When::Calendar { cron } => {
            let e = CronExpr::parse(&cron).map_err(|e| WhenError(e.0))?;
            Ok(When::Calendar { cron: e.as_str().to_string() })
        }
        other => Ok(other),
    }
}

/// [`describe_cron`] in the Mac's zone, with the next two times added when the timetable has no words.
pub fn describe_cron_local(cron: &str, now_ms: Millis) -> String { describe_cron_at(cron, &local(now_ms)) }

/// [`describe_cron_local`] in the zone of `now`.
pub fn describe_cron_at(cron: &str, now: &Zoned) -> String {
    let text = describe_cron(cron);
    if text != CUSTOM {
        return text;
    }
    let Ok(e) = CronExpr::parse(cron) else { return text };
    let now_ms = now.timestamp().as_millisecond().max(0) as Millis;
    let Some(a) = e.next_fire_in(now.time_zone(), now_ms) else { return text };
    let first = describe_at(a as i64, now);
    match e.next_fire_in(now.time_zone(), a) {
        Some(b) => format!("{text} (next: {first}, then {})", describe_at(b as i64, now)),
        None => format!("{text} (next: {first})"),
    }
}

/// [`describe_at`] and [`relative`] in the Mac's zone: "tomorrow at 9:30 am (in 7h 40m)".
pub fn at_local(at_ms: Millis, now_ms: Millis) -> String {
    let now = local(now_ms);
    format!("{} ({})", describe_at(at_ms as i64, &now), relative(at_ms as i64, &now))
}

/// [`relative`] in the Mac's zone: "in 7 min", "12 min ago".
pub fn relative_local(at_ms: Millis, now_ms: Millis) -> String { relative(at_ms as i64, &local(now_ms)) }

/// The next/last line of a schedule or watch row: "next: tomorrow at 9:30 am (in 7h 40m) · last: 12 min ago, ok".
/// `last_ok`: how the last run went, when there was one.
pub fn next_line(next_ms: Option<Millis>, last_ms: Option<Millis>, last_ok: Option<bool>, now: &Zoned) -> String {
    let mut parts = Vec::new();
    if let Some(n) = next_ms {
        parts.push(format!("next: {} ({})", describe_at(n as i64, now), relative(n as i64, now)));
    }
    if let Some(l) = last_ms {
        let how = match last_ok {
            Some(true) => ", ok",
            Some(false) => ", failed",
            None => "",
        };
        parts.push(format!("last: {}{how}", relative(l as i64, now)));
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_when::jiff::civil::date;

    fn ny() -> Zoned { date(2026, 12, 20).at(14, 12, 0, 0).to_zoned(TimeZone::get("America/New_York").unwrap()).unwrap() }

    #[test]
    fn calendars_are_checked_by_the_cron_parser() {
        assert_eq!(parse_at("every weekday at 9:30", &ny()).unwrap(), When::Calendar { cron: "30 9 * * 1-5".into() });
        assert_eq!(parse_at("0  9 * * *", &ny()).unwrap(), When::Calendar { cron: "0 9 * * *".into() });
        // A 5-field string mlc-when accepts but cron refuses: the cron parser's sentence.
        assert_eq!(parse_at("61 * * * *", &ny()).unwrap_err().0, "minute: 61 is out of range 0–59");
        assert!(parse_at("0 0 30 2 *", &ny()).unwrap_err().0.contains("never fires"));
        assert!(parse_local("every 10 minutes", crate::now_ms()).is_ok());
    }

    #[test]
    fn custom_timetables_show_their_next_times() {
        // Every other day at 9 from the 1st, in odd months: no words for it.
        let c = "0 9 */2 1-11/2 *";
        let d = describe_cron_at(c, &ny());
        assert!(!d.contains('*'), "{d}");
        if d.starts_with(CUSTOM) {
            assert!(d.contains("next: ") && d.contains(", then "), "{d}");
        }
        assert_eq!(describe_cron_at("30 9 * * 1-5", &ny()), "every weekday at 9:30 am");
    }

    #[test]
    fn next_and_last() {
        let now = ny();
        let n = now.timestamp().as_millisecond() as Millis;
        let line = next_line(Some(n + (7 * 60 + 40) * 60_000), Some(n - 12 * 60_000), Some(true), &now);
        assert_eq!(line, "next: today at 9:52 pm (in 7h 40m) · last: 12 min ago, ok");
    }
}
