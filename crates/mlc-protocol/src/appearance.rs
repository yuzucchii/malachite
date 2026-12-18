//! How a text channel looks: its icon and the icon's color.
//!
//! A text channel shows `#` in the sidebar's default tone. A person can pick another icon and a color
//! for it ([`crate::Request::SetChannelIcon`]). Both are stored as *names*, never as glyphs or RGB
//! values, so every client draws them its own way: the GUI maps an icon name to a Phosphor glyph and a
//! color name to the shade that suits the active theme, the CLI prints the names.
//!
//! * `None` is the default: the `#` icon, no color. It is not a name in the catalogs below.
//! * The catalogs may only grow. A name this build doesn't know (a newer client wrote it) is drawn as
//!   the default instead of failing, and [`check_icon`] / [`check_color`] refuse to *store* one.
//! * Forums keep their own icon; only text channels have these fields set.
//!
//! The GUI keeps the glyph and shade of every name in `mlc-ui-theme` (`icons::CHANNEL_ICONS`,
//! `Theme::channel_color`); `mlc-ui-nav` has a test that the two sides list the same names in the same
//! order.

/// Icons a text channel can show instead of `#`, in the order the picker lists them: Phosphor icon
/// names (regular weight), grouped as code and systems, AI, thinking, planning, documents and design,
/// communication, then personal ones.
pub const CHANNEL_ICONS: [&str; 39] = [
    "code",
    "terminal-window",
    "bug",
    "git-branch",
    "database",
    "cloud",
    "cpu",
    "package",
    "wrench",
    "gear-six",
    "rocket-launch",
    "flask",
    "shield-check",
    "puzzle-piece",
    "lightning",
    "brain",
    "robot",
    "sparkle",
    "lightbulb",
    "magnifying-glass",
    "target",
    "check-square",
    "calendar-blank",
    "flag",
    "chart-bar",
    "book-open",
    "note-pencil",
    "palette",
    "folder-simple",
    "megaphone",
    "envelope-simple",
    "globe",
    "house",
    "heart",
    "star",
    "fire",
    "plant",
    "music-notes",
    "game-controller",
];

/// Colors an icon can take, in the order the picker lists them (a hue wheel). The default tone
/// ("no color") is `None`, not a name.
pub const CHANNEL_COLORS: [&str; 9] = ["red", "orange", "yellow", "green", "teal", "sky", "blue", "purple", "pink"];

/// Whether `name` is an icon of [`CHANNEL_ICONS`].
pub fn is_channel_icon(name: &str) -> bool {
    CHANNEL_ICONS.contains(&name)
}

/// Whether `name` is a color of [`CHANNEL_COLORS`].
pub fn is_channel_color(name: &str) -> bool {
    CHANNEL_COLORS.contains(&name)
}

/// Check one name against its catalog: trimmed and lower-cased, an empty one is `None` (the default).
fn one(what: &str, raw: Option<&str>, known: &[&str]) -> Result<Option<String>, String> {
    let Some(name) = raw.map(|n| n.trim().to_lowercase()).filter(|n| !n.is_empty()) else {
        return Ok(None);
    };
    if known.contains(&name.as_str()) {
        Ok(Some(name))
    } else {
        Err(format!("unknown channel {what} {name:?}"))
    }
}

/// Check an icon name sent in a [`crate::Request::SetChannelIcon`] and return it as it is stored:
/// trimmed and lower-cased, blank = the default (`None`). The error names what is unknown.
pub fn check_icon(raw: Option<&str>) -> Result<Option<String>, String> {
    one("icon", raw, &CHANNEL_ICONS)
}

/// [`check_icon`] for a color name.
pub fn check_color(raw: Option<&str>) -> Result<Option<String>, String> {
    one("color", raw, &CHANNEL_COLORS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn catalogs_are_unique_lowercase_slugs() {
        for (what, names) in [("icon", &CHANNEL_ICONS[..]), ("color", &CHANNEL_COLORS[..])] {
            let unique: HashSet<_> = names.iter().collect();
            assert_eq!(unique.len(), names.len(), "duplicate {what}");
            for name in names {
                assert!(
                    !name.is_empty() && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                    "{what} {name:?} is not a lowercase slug"
                );
            }
        }
        // `#` is the default, so it must not also be a pickable icon.
        assert!(!is_channel_icon("hash") && !is_channel_icon("none"));
    }

    #[test]
    fn names_are_trimmed_lowercased_and_checked() {
        assert_eq!(check_icon(None), Ok(None));
        assert_eq!(check_icon(Some("")), Ok(None), "blank is the default");
        assert_eq!(check_color(Some("  ")), Ok(None));
        assert_eq!(check_icon(Some(" Rocket-Launch ")), Ok(Some("rocket-launch".into())));
        assert_eq!(check_color(Some("TEAL")), Ok(Some("teal".into())));
        let e = check_icon(Some("rocket")).unwrap_err();
        assert!(e.contains("icon") && e.contains("rocket"), "{e}");
        let e = check_color(Some("beige")).unwrap_err();
        assert!(e.contains("color") && e.contains("beige"), "{e}");
        // The two catalogs don't mix, and `#` can't be stored as an icon: the default is `None`.
        assert!(check_icon(Some("teal")).is_err() && check_color(Some("bug")).is_err());
        assert!(check_icon(Some("hash")).is_err());
    }

    #[test]
    fn every_listed_name_is_accepted() {
        for icon in CHANNEL_ICONS {
            assert_eq!(check_icon(Some(icon)), Ok(Some(icon.into())));
        }
        for color in CHANNEL_COLORS {
            assert_eq!(check_color(Some(color)), Ok(Some(color.into())));
        }
    }
}
