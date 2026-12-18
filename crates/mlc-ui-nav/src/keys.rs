//! Platform shortcut notation for nav. Labels come from [`mlc_ui_theme::keys`]
//! ("⌘K" on macOS, "Ctrl+K" elsewhere). The secondary modifier is ⌘ on macOS
//! and Ctrl elsewhere: on macOS Ctrl stays a text editing key (ctrl-f moves
//! the caret in text fields), so nav's own shortcuts never take it.

use gpui::Modifiers;

pub(crate) use mlc_ui_theme::keys::label;

/// Whether the secondary modifier (⌘ on macOS, Ctrl elsewhere) is held.
pub(crate) fn secondary(m: &Modifiers) -> bool {
    if cfg!(target_os = "macos") { m.platform } else { m.control }
}

/// Whether a palette command's detail is a shortcut label (drawn as a key chip).
pub(crate) fn is_shortcut(detail: &str) -> bool {
    if cfg!(target_os = "macos") {
        detail.starts_with(['⌃', '⌥', '⌘', '⇧'])
    } else {
        ["Ctrl+", "Alt+", "Shift+", "Super+"].iter().any(|p| detail.starts_with(p))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcut_details() {
        assert!(is_shortcut(&label("secondary-n")));
        assert!(is_shortcut(&label("secondary-shift-n")));
        assert!(!is_shortcut("malachite"));
        assert!(!is_shortcut(""));
        assert!(!is_shortcut("Diff"));
    }

    #[test]
    fn secondary_modifier() {
        let cmd = Modifiers { platform: true, ..Default::default() };
        let ctrl = Modifiers { control: true, ..Default::default() };
        assert_eq!(secondary(&cmd), cfg!(target_os = "macos"));
        assert_eq!(secondary(&ctrl), !cfg!(target_os = "macos"));
    }
}
