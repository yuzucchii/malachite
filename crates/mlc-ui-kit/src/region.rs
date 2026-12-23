//! Sizes and counts written the way this Mac writes numbers: units as in the Finder (1 GB is 1,000,000,000 bytes), the
//! decimal and the grouping mark of the region chosen in System Settings.

use std::sync::OnceLock;

/// The two marks of a region.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Region {
    pub decimal: String,
    pub grouping: String,
}

impl Default for Region {
    fn default() -> Self { Self { decimal: ".".into(), grouping: ",".into() } }
}

impl Region {
    /// This Mac's, read once.
    pub fn current() -> &'static Region {
        static CURRENT: OnceLock<Region> = OnceLock::new();
        CURRENT.get_or_init(|| read().unwrap_or_default())
    }

    /// `36.34 GB`, `7.6 GB`, `812 MB`, `4 KB`, `Zero KB`: at most two decimals from GB on and one for MB, no zeros at the
    /// end, as in System Settings → Storage. No line breaks between the number and its unit.
    pub fn size(&self, bytes: u64) -> String {
        if bytes == 0 {
            return "Zero\u{a0}KB".into();
        }
        if bytes < 1_000 {
            return format!("{bytes}\u{a0}{}", if bytes == 1 { "byte" } else { "bytes" });
        }
        let mut v = bytes as f64 / 1e3;
        for (unit, places) in [("KB", 0), ("MB", 1), ("GB", 2), ("TB", 2)] {
            let text = format!("{v:.places$}");
            // 999.96 MB is written as 1 GB.
            if unit == "TB" || text.parse::<f64>().is_ok_and(|shown| shown < 1e3) {
                let text = if places > 0 { text.trim_end_matches('0').trim_end_matches('.') } else { &text };
                let (whole, part) = text.split_once('.').unwrap_or((text, ""));
                let part = if part.is_empty() { String::new() } else { format!("{}{part}", self.decimal) };
                return format!("{}{part}\u{a0}{unit}", self.group(whole));
            }
            v /= 1e3;
        }
        unreachable!("TB takes everything")
    }

    /// `410,910`.
    pub fn count(&self, n: u64) -> String { self.group(&n.to_string()) }

    fn group(&self, digits: &str) -> String {
        let mut out = String::with_capacity(digits.len() + 4);
        for (i, d) in digits.chars().enumerate() {
            if i > 0 && (digits.len() - i).is_multiple_of(3) {
                out.push_str(&self.grouping);
            }
            out.push(d);
        }
        out
    }
}

/// [`Region::size`] in this Mac's region.
pub fn size(bytes: u64) -> String { Region::current().size(bytes) }

/// [`Region::count`] in this Mac's region.
pub fn count(n: u64) -> String { Region::current().count(n) }

#[cfg(target_os = "macos")]
fn read() -> Option<Region> {
    use objc2_core_foundation::{CFLocale, CFLocaleKey, CFString, kCFLocaleDecimalSeparator, kCFLocaleGroupingSeparator};
    let locale = CFLocale::current()?;
    let text = |key: Option<&'static CFLocaleKey>| Some(locale.value(key)?.downcast::<CFString>().ok()?.to_string());
    // SAFETY: constants of Core Foundation, set before any code of the program runs and never changed.
    let (decimal, grouping) = unsafe { (kCFLocaleDecimalSeparator, kCFLocaleGroupingSeparator) };
    Some(Region { decimal: text(decimal)?, grouping: text(grouping)? })
}

#[cfg(not(target_os = "macos"))]
fn read() -> Option<Region> { None }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_written_as_the_system_settings_write_them() {
        let r = Region::default();
        for (n, text) in [
            (0, "Zero KB"),
            (1, "1 byte"),
            (999, "999 bytes"),
            (4_096, "4 KB"),
            (999_600, "1 MB"),
            (82_340_000, "82.3 MB"),
            (999_960_000, "1 GB"),
            (36_340_000_000, "36.34 GB"),
            (7_600_000_000, "7.6 GB"),
            (120_000_000_000, "120 GB"),
            (994_610_000_000, "994.61 GB"),
            (4_000_000_000_000, "4 TB"),
            (1_234_560_000_000_000, "1,234.56 TB"),
        ] {
            assert_eq!(r.size(n), text.replace(' ', "\u{a0}"));
        }
    }

    #[test]
    fn numbers_follow_the_region() {
        let german = Region { decimal: ",".into(), grouping: ".".into() };
        assert_eq!((german.size(848_410_000_000).as_str(), german.count(1_410_910).as_str()), ("848,41\u{a0}GB", "1.410.910"));
        let swiss = Region { decimal: ".".into(), grouping: "’".into() };
        assert_eq!((swiss.count(410_910).as_str(), swiss.count(999).as_str()), ("410’910", "999"));
    }

    #[test]
    fn this_macs_region_is_read() {
        let r = Region::current();
        assert!(!r.decimal.is_empty() && r.decimal != r.grouping, "{r:?}");
        assert_eq!(size(1_500_000_000), format!("1{}5\u{a0}GB", r.decimal));
    }
}
