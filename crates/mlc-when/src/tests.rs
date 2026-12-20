//! The phrase table of autonomy.md §1.4, row by row, and the display rules of §1.5.

use super::*;
use jiff::civil::date;

/// Sunday 2026-12-20, 2:12 pm in New York.
fn now() -> Zoned { date(2026, 12, 20).at(14, 12, 0, 0).to_zoned(TimeZone::get("America/New_York").unwrap()).unwrap() }

fn p(s: &str) -> When { parse(s, &now()).unwrap_or_else(|e| panic!("{s:?}: {e}")) }

fn bad(s: &str) -> String { parse(s, &now()).expect_err(s).0 }

fn every(s: &str) -> i64 { p(s).every_minutes().unwrap_or_else(|| panic!("{s:?} is not a gap: {:?}", p(s))) }

fn cron(s: &str) -> String {
    match p(s) {
        When::Calendar { cron } => cron,
        other => panic!("{s:?} is not a timetable: {other:?}"),
    }
}

fn shown(s: &str) -> String { describe(&p(s), &now()) }

fn at(y: i16, mo: i8, d: i8, h: i8, mi: i8) -> i64 {
    date(y, mo, d).at(h, mi, 0, 0).to_zoned(now().time_zone().clone()).unwrap().timestamp().as_millisecond()
}

fn once(s: &str) -> i64 { p(s).once_at_ms().unwrap_or_else(|| panic!("{s:?} is not one-time: {:?}", p(s))) }

fn once_shown(s: &str) -> String { describe_at(once(s), &now()) }

#[test]
fn every_n_minutes() {
    for s in ["every 10 minutes", "every 10 min", "every 10m", "Every  10   Minutes", "each 10 mins"] {
        assert_eq!(every(s), 10, "{s}");
        assert_eq!(shown(s), "every 10 minutes", "{s}");
        assert_eq!(p(s).to_cron(&now()).unwrap(), "*/10 * * * *");
    }
    assert_eq!(every("every minute"), 1);
    assert_eq!(shown("every minute"), "every minute");
    assert_eq!(p("every minute").to_cron(&now()).unwrap(), "* * * * *");
}

#[test]
fn every_hours() {
    for s in ["every hour", "hourly"] {
        assert_eq!(every(s), 60, "{s}");
        assert_eq!(shown(s), "every hour");
        assert_eq!(p(s).to_cron(&now()).unwrap(), "0 * * * *");
    }
    assert_eq!(every("every 2 hours"), 120);
    assert_eq!(shown("every 2 hours"), "every 2 hours");
    assert_eq!(p("every 2 hours").to_cron(&now()).unwrap(), "0 */2 * * *");
}

#[test]
fn every_ninety_minutes_is_for_watches_only() {
    for s in ["every 90 minutes", "every 1h 30m", "every 1 hour and 30 minutes"] {
        assert_eq!(every(s), 90, "{s}");
        assert_eq!(shown(s), "every 1 hour 30 minutes");
        let e = p(s).to_cron(&now()).unwrap_err().0;
        assert!(e.contains("every 1–30 min that divides an hour, or every 1–12 hours that divides a day"), "{e}");
    }
    assert!(p("every 7 minutes").to_cron(&now()).is_err());
    assert!(p("every 5 hours").to_cron(&now()).is_err());
    assert_eq!(p("every 30 minutes").to_cron(&now()).unwrap(), "*/30 * * * *");
    assert_eq!(p("every 12 hours").to_cron(&now()).unwrap(), "0 */12 * * *");
}

#[test]
fn every_day_at() {
    assert_eq!(cron("every day at 9"), "0 9 * * *");
    assert_eq!(shown("every day at 9"), "every day at 9:00 am");
    assert_eq!(cron("daily at 9:30"), "30 9 * * *");
    assert_eq!(shown("daily at 9:30"), "every day at 9:30 am");
    assert_eq!(cron("every day at 3pm"), "0 15 * * *");
    assert_eq!(shown("every day at 3pm"), "every day at 3:00 pm");
    assert_eq!(cron("every day at 3 PM"), "0 15 * * *");
    assert_eq!(cron("every day at noon"), "0 12 * * *");
    assert_eq!(shown("every day at noon"), "every day at 12:00 pm");
    assert_eq!(cron("every day at midnight"), "0 0 * * *");
    assert_eq!(shown("every day at midnight"), "every day at 12:00 am");
    assert_eq!(cron("every day at 9am and 5pm"), "0 9,17 * * *");
    assert_eq!(shown("every day at 9am and 5pm"), "every day at 9:00 am and 5:00 pm");
}

#[test]
fn weekdays_and_weekends() {
    for s in ["every weekday at 9:30", "weekdays at 9:30am", "every weekday at 9:30 a.m."] {
        assert_eq!(cron(s), "30 9 * * 1-5", "{s}");
        assert_eq!(shown(s), "every weekday at 9:30 am");
    }
    assert_eq!(cron("every weekend at 10am"), "0 10 * * 0,6");
    assert_eq!(shown("every weekend at 10am"), "every weekend at 10:00 am");
}

#[test]
fn named_days() {
    assert_eq!(cron("every monday at 9"), "0 9 * * 1");
    assert_eq!(shown("every monday at 9"), "every Monday at 9:00 am");
    assert_eq!(cron("every mon and fri at 5pm"), "0 17 * * 1,5");
    assert_eq!(shown("every mon and fri at 5pm"), "every Monday and Friday at 5:00 pm");
    assert_eq!(cron("every mon, wed and fri at 5pm"), "0 17 * * 1,3,5");
    assert_eq!(shown("every sunday and monday at 8am"), "every Monday and Sunday at 8:00 am");
}

#[test]
fn hours_in_a_window() {
    assert_eq!(cron("every 2 hours from 9am to 5pm"), "0 9-17/2 * * *");
    assert_eq!(shown("every 2 hours from 9am to 5pm"), "every 2 hours from 9:00 am to 5:00 pm");
}

#[test]
fn monthly() {
    assert_eq!(cron("every month on the 1st at 9am"), "0 9 1 * *");
    assert_eq!(shown("every month on the 1st at 9am"), "every month on the 1st at 9:00 am");
    assert_eq!(cron("monthly on the 15th at 6pm"), "0 18 15 * *");
}

#[test]
fn any_cron_is_accepted_and_described() {
    assert_eq!(cron("30 9 * * 1-5"), "30 9 * * 1-5");
    assert_eq!(shown("30 9 * * 1-5"), "every weekday at 9:30 am");
    assert_eq!(cron("0 9 * * mon-fri"), "0 9 * * mon-fri");
    assert_eq!(shown("0 9 * * mon-fri"), "every weekday at 9:00 am");
}

#[test]
fn in_a_span() {
    let n = now().timestamp().as_millisecond();
    assert_eq!(once("in 10 minutes"), n + 10 * 60_000);
    assert_eq!(once("in 2 hours"), n + 2 * 3_600_000);
    assert_eq!(shown("in 2 hours"), "today at 4:12 pm (in 2 hours)");
    assert_eq!(once("in 1h 30m"), n + 90 * 60_000);
    assert_eq!(once("in 3 days"), at(2026, 12, 23, 14, 12));
    assert_eq!(once("in an hour"), n + 3_600_000);
}

#[test]
fn at_a_time_today_or_tomorrow() {
    for s in ["at 3pm", "3pm", "15:00", "at 15:00"] {
        assert_eq!(once(s), at(2026, 12, 20, 15, 0), "{s}");
        assert_eq!(once_shown(s), "today at 3:00 pm");
    }
    assert_eq!(once("today at 6pm"), at(2026, 12, 20, 18, 0));
    // Already passed today: tomorrow.
    assert_eq!(once("at 9am"), at(2026, 12, 21, 9, 0));
    assert_eq!(once_shown("at 9am"), "tomorrow at 9:00 am");
    // An explicit "today" that has passed is refused.
    assert_eq!(bad("today at 9am"), "That time has passed.");
}

#[test]
fn tomorrow() {
    for s in ["tomorrow at 3pm", "tomorrow 3pm", "Tomorrow at 3 pm"] {
        assert_eq!(once(s), at(2026, 12, 21, 15, 0), "{s}");
        assert_eq!(once_shown(s), "tomorrow at 3:00 pm");
    }
    assert_eq!(once("tomorrow"), at(2026, 12, 21, 9, 0));
    assert_eq!(once_shown("tomorrow"), "tomorrow at 9:00 am");
}

#[test]
fn weekdays_once() {
    for s in ["next friday at 8pm", "friday at 8pm", "on friday 8pm", "fri 8pm"] {
        assert_eq!(once(s), at(2026, 12, 25, 20, 0), "{s}");
        assert_eq!(once_shown(s), "Fri Dec 25 at 8:00 pm");
    }
    // Today is Sunday: "sunday at 6pm" is today, "next sunday" a week on.
    assert_eq!(once("sunday at 6pm"), at(2026, 12, 20, 18, 0));
    assert_eq!(once("next sunday at 6pm"), at(2026, 12, 27, 18, 0));
    assert_eq!(once("sunday at 9am"), at(2026, 12, 27, 9, 0));
}

#[test]
fn dates_once() {
    for s in ["on dec 24 at 9am", "2026-12-24 09:00", "dec 24 9am", "24 dec at 9am", "December 24th at 9am"] {
        assert_eq!(once(s), at(2026, 12, 24, 9, 0), "{s}");
        assert_eq!(once_shown(s), "Thu Dec 24 at 9:00 am");
    }
    // A date that passed this year means next year.
    assert_eq!(once("jan 5 at 9am"), at(2027, 1, 5, 9, 0));
    assert_eq!(once_shown("jan 5 at 9am"), "Tue Jan 5 2027 at 9:00 am");
    assert_eq!(bad("2026-12-01 09:00"), "That time has passed.");
}

#[test]
fn refusals() {
    assert_eq!(bad("5 hours ago"), "That time has passed.");
    assert!(bad("every 0 minutes").contains("never repeats"));
    assert!(bad("every 0m").contains("never repeats"));
    assert_eq!(bad("every 30 seconds"), "The shortest gap is 1 minute.");
    assert_eq!(bad("whenever"), "I couldn't read 'whenever'. Try 'every 10 minutes', 'every weekday at 9:30' or 'tomorrow at 3pm'.");
    assert!(bad("every banana").starts_with("I couldn't read 'every banana'"));
    assert!(bad("").starts_with("Say when"));
    let zone = bad("every monday at 9am in America/New_York");
    assert_eq!(zone, "Times are always in your Mac's time zone (Eastern Time); leave out 'in …'.");
    assert!(bad("tomorrow at 3pm in UTC").contains("leave out 'in …'"));
}

#[test]
fn durations() {
    let m = |s: &str| span_minutes(parse_duration(s).unwrap()).unwrap();
    assert_eq!(m("30 minutes"), 30);
    assert_eq!(m("1h 30m"), 90);
    assert_eq!(m("2 hours"), 120);
    assert_eq!(m("an hour"), 60);
    assert_eq!(m("half an hour"), 30);
    assert_eq!(m("1 hour and 30 minutes"), 90);
    assert_eq!(m("P1D"), 1440);
    assert!(parse_duration("0 minutes").is_err());
    assert!(parse_duration("soon").is_err());
    assert_eq!(describe_span(parse_duration("90 min").unwrap()), "1 hour 30 minutes");
    assert_eq!(describe_span(parse_duration("1 day 2 hours").unwrap()), "1 day 2 hours");
    assert_eq!(describe_span(parse_duration("1 minute").unwrap()), "1 minute");
}

#[test]
fn relative_times() {
    let n = now().timestamp().as_millisecond();
    assert_eq!(relative(n + 7 * 60_000, &now()), "in 7 min");
    assert_eq!(relative(n - 12 * 60_000, &now()), "12 min ago");
    assert_eq!(relative(n + 2 * 3_600_000, &now()), "in 2 hours");
    assert_eq!(relative(n + 7 * 3_600_000 + 40 * 60_000, &now()), "in 7h 40m");
    assert_eq!(relative(n + 3 * 86_400_000, &now()), "in 3 days");
    assert_eq!(relative(n + 10_000, &now()), "in less than a minute");
    assert_eq!(relative(n - 10_000, &now()), "just now");
    assert_eq!(describe_at(at(2026, 12, 19, 9, 0), &now()), "yesterday at 9:00 am");
    assert_eq!(describe_at(at(2026, 12, 21, 9, 30), &now()), "tomorrow at 9:30 am");
    assert_eq!(describe_at(at(2026, 12, 22, 9, 30), &now()), "Tue Dec 22 at 9:30 am");
}

#[test]
fn time_of_day_is_twelve_hour() {
    assert_eq!(time_of_day(0, 0), "12:00 am");
    assert_eq!(time_of_day(9, 5), "9:05 am");
    assert_eq!(time_of_day(12, 0), "12:00 pm");
    assert_eq!(time_of_day(23, 59), "11:59 pm");
}

#[test]
fn once_compiles_to_a_yearly_cron() {
    assert_eq!(p("tomorrow at 3pm").to_cron(&now()).unwrap(), "0 15 21 12 *");
    assert_eq!(describe_cron("0 15 21 12 *"), "every year on Dec 21 at 3:00 pm");
}

/// `describe_cron` is English for every sample: never the cron, never a `*`.
#[test]
fn thirty_crons_read_as_english() {
    let samples = [
        "* * * * *",
        "*/5 * * * *",
        "*/10 * * * *",
        "*/15 * * * *",
        "*/30 * * * *",
        "0 * * * *",
        "15 * * * *",
        "0 */2 * * *",
        "0 */6 * * *",
        "0 9 * * *",
        "30 9 * * *",
        "0 0 * * *",
        "0 12 * * *",
        "30 9 * * 1-5",
        "0 9 * * mon-fri",
        "0 10 * * 0,6",
        "0 10 * * sat,sun",
        "0 9 * * 1",
        "0 17 * * 1,5",
        "0 9 * * 7",
        "0 9-17/2 * * *",
        "0 9 1 * *",
        "0 9 1,15 * *",
        "0 9,17 * * *",
        "0 15 21 12 *",
        "0 9 24 dec *",
        "*/10 9-17 * * 1-5",
        "0 8 * * 2-4",
        "45 23 * * *",
        "5 4 * * sun",
    ];
    assert_eq!(samples.len(), 30);
    for c in samples {
        let d = describe_cron(c);
        assert!(!d.contains('*') && d != c && !d.is_empty(), "{c} -> {d}");
        assert!(!d.contains(':') || d.contains(" am") || d.contains(" pm"), "{c} -> {d}: times are 12-hour");
    }
    // A timetable nobody can describe still never shows its cron.
    assert_eq!(describe_cron("not a cron"), CUSTOM);
}

#[test]
fn english_round_trips_through_cron() {
    for s in [
        "every day at 9",
        "every weekday at 9:30",
        "every weekend at 10am",
        "every monday at 9",
        "every mon and fri at 5pm",
        "every 2 hours from 9am to 5pm",
        "every month on the 1st at 9am",
    ] {
        let c = cron(s);
        assert_eq!(cron(&c), c, "{s}");
        assert!(!describe_cron(&c).contains('*'));
    }
}
