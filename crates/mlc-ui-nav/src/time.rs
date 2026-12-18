//! Relative time formatting for sidebar rows and forum cards (pure).

use mlc_protocol::Millis;

const SEC: u64 = 1_000;
const MIN: u64 = 60 * SEC;
const HOUR: u64 = 60 * MIN;
const DAY: u64 = 24 * HOUR;
const WEEK: u64 = 7 * DAY;
const MONTH: u64 = 30 * DAY;
const YEAR: u64 = 365 * DAY;

/// Compact form used in dense rows: `now`, `5m`, `3h`, `2d`, `3w`, `4mo`, `1y`.
/// Times in the future (clock skew) read as `now`.
pub fn format_relative(now_ms: Millis, then_ms: Millis) -> String {
    let d = now_ms.saturating_sub(then_ms);
    if d < MIN {
        "now".into()
    } else if d < HOUR {
        format!("{}m", d / MIN)
    } else if d < DAY {
        format!("{}h", d / HOUR)
    } else if d < WEEK {
        format!("{}d", d / DAY)
    } else if d < MONTH {
        format!("{}w", d / WEEK)
    } else if d < YEAR {
        format!("{}mo", d / MONTH)
    } else {
        format!("{}y", d / YEAR)
    }
}

/// Long form used on cards: `just now`, `1 minute ago`, `5 hours ago`,
/// `yesterday`, `3 days ago`, `2 weeks ago`, `4 months ago`, `1 year ago`.
pub fn format_relative_long(now_ms: Millis, then_ms: Millis) -> String {
    let d = now_ms.saturating_sub(then_ms);
    fn unit(n: u64, name: &str) -> String {
        if n == 1 {
            format!("1 {name} ago")
        } else {
            format!("{n} {name}s ago")
        }
    }
    if d < MIN {
        "just now".into()
    } else if d < HOUR {
        unit(d / MIN, "minute")
    } else if d < DAY {
        unit(d / HOUR, "hour")
    } else if d < 2 * DAY {
        "yesterday".into()
    } else if d < WEEK {
        unit(d / DAY, "day")
    } else if d < MONTH {
        unit(d / WEEK, "week")
    } else if d < YEAR {
        unit(d / MONTH, "month")
    } else {
        unit(d / YEAR, "year")
    }
}

/// `12.3k`, `1.2M`, `950` — token counters.
pub fn format_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 10_000 {
        format!("{}k", n / 1_000)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_700_000_000_000;

    #[test]
    fn compact() {
        assert_eq!(format_relative(NOW, NOW), "now");
        assert_eq!(format_relative(NOW, NOW + 5 * MIN), "now", "future clamps");
        assert_eq!(format_relative(NOW, NOW - 59 * SEC), "now");
        assert_eq!(format_relative(NOW, NOW - MIN), "1m");
        assert_eq!(format_relative(NOW, NOW - 59 * MIN), "59m");
        assert_eq!(format_relative(NOW, NOW - HOUR), "1h");
        assert_eq!(format_relative(NOW, NOW - 23 * HOUR), "23h");
        assert_eq!(format_relative(NOW, NOW - DAY), "1d");
        assert_eq!(format_relative(NOW, NOW - 6 * DAY), "6d");
        assert_eq!(format_relative(NOW, NOW - 8 * DAY), "1w");
        assert_eq!(format_relative(NOW, NOW - 40 * DAY), "1mo");
        assert_eq!(format_relative(NOW, NOW - 400 * DAY), "1y");
        assert_eq!(format_relative(NOW, 0), "53y");
    }

    #[test]
    fn long() {
        assert_eq!(format_relative_long(NOW, NOW - 10 * SEC), "just now");
        assert_eq!(format_relative_long(NOW, NOW - MIN), "1 minute ago");
        assert_eq!(format_relative_long(NOW, NOW - 5 * MIN), "5 minutes ago");
        assert_eq!(format_relative_long(NOW, NOW - 2 * HOUR), "2 hours ago");
        assert_eq!(format_relative_long(NOW, NOW - 30 * HOUR), "yesterday");
        assert_eq!(format_relative_long(NOW, NOW - 3 * DAY), "3 days ago");
        assert_eq!(format_relative_long(NOW, NOW - 14 * DAY), "2 weeks ago");
        assert_eq!(format_relative_long(NOW, NOW - 65 * DAY), "2 months ago");
        assert_eq!(format_relative_long(NOW, NOW - 365 * DAY), "1 year ago");
    }

    #[test]
    fn counts() {
        assert_eq!(format_count(950), "950");
        assert_eq!(format_count(1_234), "1.2k");
        assert_eq!(format_count(45_600), "45k");
        assert_eq!(format_count(2_500_000), "2.5M");
    }
}
