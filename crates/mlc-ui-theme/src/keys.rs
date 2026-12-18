//! Shortcut labels in the platform's notation: "⌘⇧P" on macOS, "Ctrl+Shift+P" elsewhere.
//!
//! Write the spec the way the `KeyBinding` is written ("secondary-shift-p", "cmd-k",
//! "ctrl-enter", "alt-left", "cmd-k cmd-s" for a sequence) so labels and bindings can't drift
//! apart. `secondary` is cmd on macOS and ctrl elsewhere, like gpui's `secondary-` bindings.
//!
//! ```ignore
//! Kbd::new(keys::label("secondary-k"))                    // "⌘K"
//! Tooltip::with_meta("Settings", keys::label("secondary-,")) // "⌘,"
//! ```

/// The secondary modifier's label: "⌘" on macOS, "Ctrl" elsewhere.
pub const SECONDARY: &str = if cfg!(target_os = "macos") { "⌘" } else { "Ctrl" };

/// Convert a gpui keystroke spec to a label for this platform.
///
/// macOS: modifiers as ⌃⌥⌘⇧ (in that order, no separators), named keys as symbols
/// (↩ ⌫ ⌦ ⇥ ← → ↑ ↓ ⇞ ⇟ ↖ ↘, `esc`, `Space`), letters uppercased. Elsewhere: "Ctrl+Alt+Shift+Super+Key"
/// with named keys capitalized ("Enter", "PageUp"). Sequences keep a space between keystrokes. As in
/// gpui, a single uppercase letter implies shift ("cmd-K" is ⌘⇧K).
pub fn label(spec: &str) -> String {
    label_for(spec, cfg!(target_os = "macos"))
}

fn label_for(spec: &str, mac: bool) -> String {
    spec.split_whitespace().map(|keystroke| keystroke_label(keystroke, mac)).collect::<Vec<_>>().join(" ")
}

#[derive(Default)]
struct Mods {
    control: bool,
    alt: bool,
    shift: bool,
    platform: bool,
    function: bool,
}

fn keystroke_label(keystroke: &str, mac: bool) -> String {
    let mut mods = Mods::default();
    let mut rest = keystroke;
    // Strip "<modifier>-" prefixes; what remains is the key (which may itself be "-", "+", "=").
    while let Some((head, tail)) = rest.split_once('-') {
        if tail.is_empty() && head.is_empty() {
            break; // the key is "-" itself
        }
        match head.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods.control = true,
            "alt" | "option" | "opt" => mods.alt = true,
            "shift" => mods.shift = true,
            "cmd" | "command" | "super" | "win" | "platform" => mods.platform = true,
            "fn" => mods.function = true,
            "secondary" => {
                if mac {
                    mods.platform = true
                } else {
                    mods.control = true
                }
            }
            _ => break,
        }
        rest = tail;
    }
    let mut key = rest.to_string();
    if key.len() == 1 && key.as_bytes()[0].is_ascii_uppercase() {
        mods.shift = true;
    }
    if key.chars().count() == 1 {
        key = key.to_uppercase();
    } else {
        key = key_name(&key.to_ascii_lowercase(), mac);
    }

    let mut out = String::new();
    if mac {
        for (on, symbol) in [(mods.function, "fn"), (mods.control, "⌃"), (mods.alt, "⌥"), (mods.platform, "⌘"), (mods.shift, "⇧")] {
            if on {
                out.push_str(symbol);
            }
        }
        out.push_str(&key);
    } else {
        for (on, name) in [(mods.control, "Ctrl"), (mods.alt, "Alt"), (mods.shift, "Shift"), (mods.platform, "Super"), (mods.function, "Fn")] {
            if on {
                out.push_str(name);
                out.push('+');
            }
        }
        out.push_str(&key);
    }
    out
}

fn key_name(key: &str, mac: bool) -> String {
    let symbol = |mac_symbol: &str, other: &str| if mac { mac_symbol.to_string() } else { other.to_string() };
    match key {
        "enter" | "return" => symbol("↩", "Enter"),
        "backspace" => symbol("⌫", "Backspace"),
        "delete" => symbol("⌦", "Delete"),
        "escape" | "esc" => symbol("esc", "Esc"),
        "tab" => symbol("⇥", "Tab"),
        "space" => "Space".to_string(),
        "left" => symbol("←", "Left"),
        "right" => symbol("→", "Right"),
        "up" => symbol("↑", "Up"),
        "down" => symbol("↓", "Down"),
        "pageup" => symbol("⇞", "PageUp"),
        "pagedown" => symbol("⇟", "PageDown"),
        "home" => symbol("↖", "Home"),
        "end" => symbol("↘", "End"),
        "insert" => "Insert".to_string(),
        f if f.len() > 1 && f.starts_with('f') && f[1..].bytes().all(|b| b.is_ascii_digit()) => f.to_ascii_uppercase(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => String::new(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_labels() {
        assert_eq!(label_for("secondary-shift-p", true), "⌘⇧P");
        assert_eq!(label_for("shift-secondary-p", true), "⌘⇧P");
        assert_eq!(label_for("ctrl-l", true), "⌃L");
        assert_eq!(label_for("cmd-k", true), "⌘K");
        assert_eq!(label_for("secondary-enter", true), "⌘↩");
        assert_eq!(label_for("alt-left", true), "⌥←");
        assert_eq!(label_for("secondary-,", true), "⌘,");
        assert_eq!(label_for("secondary--", true), "⌘-");
        assert_eq!(label_for("secondary-=", true), "⌘=");
        assert_eq!(label_for("cmd-backspace", true), "⌘⌫");
        assert_eq!(label_for("escape", true), "esc");
        assert_eq!(label_for("f2", true), "F2");
        assert_eq!(label_for("shift-f10", true), "⇧F10");
        assert_eq!(label_for("cmd-K", true), "⌘⇧K");
        assert_eq!(label_for("ctrl-alt-shift-cmd-x", true), "⌃⌥⌘⇧X");
        assert_eq!(label_for("cmd-k cmd-s", true), "⌘K ⌘S");
        assert_eq!(label_for("cmd-[", true), "⌘[");
        assert_eq!(label_for("-", true), "-");
    }

    #[test]
    fn other_platform_labels() {
        assert_eq!(label_for("secondary-shift-p", false), "Ctrl+Shift+P");
        assert_eq!(label_for("ctrl-l", false), "Ctrl+L");
        assert_eq!(label_for("secondary-enter", false), "Ctrl+Enter");
        assert_eq!(label_for("alt-left", false), "Alt+Left");
        assert_eq!(label_for("secondary-,", false), "Ctrl+,");
        assert_eq!(label_for("secondary--", false), "Ctrl+-");
        assert_eq!(label_for("pagedown", false), "PageDown");
        assert_eq!(label_for("escape", false), "Esc");
        assert_eq!(label_for("cmd-space", false), "Super+Space");
    }

    #[test]
    fn this_platform() {
        if cfg!(target_os = "macos") {
            assert_eq!(SECONDARY, "⌘");
            assert_eq!(label("secondary-shift-p"), "⌘⇧P");
            assert_eq!(label("ctrl-l"), "⌃L");
        } else {
            assert_eq!(SECONDARY, "Ctrl");
            assert_eq!(label("secondary-shift-p"), "Ctrl+Shift+P");
        }
    }
}
