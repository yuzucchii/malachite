//! The harness guide of the High preset (docs/specs/providers.md §7.1): how to build widgets and the GUI.
//!
//! The text lives in `prompts/high/*.md` and is embedded with `include_str!`, in file order. The guide is one
//! stable block (same bytes on every call), so providers can cache it as part of the prefix. It describes the UI
//! crates, so the tests below keep it honest: every repository path it names must exist, and the code names it
//! tells an agent to open must still be there.

/// The guide's files in reading order: `(file name, text)`.
pub const GUIDE_FILES: &[(&str, &str)] = &[
    ("01-overview.md", include_str!("../prompts/high/01-overview.md")),
    ("02-widgets.md", include_str!("../prompts/high/02-widgets.md")),
    ("03-gui-components.md", include_str!("../prompts/high/03-gui-components.md")),
    ("04-state-and-data.md", include_str!("../prompts/high/04-state-and-data.md")),
    ("05-build-and-stage.md", include_str!("../prompts/high/05-build-and-stage.md")),
    ("06-checking-layout.md", include_str!("../prompts/high/06-checking-layout.md")),
    ("07-pitfalls.md", include_str!("../prompts/high/07-pitfalls.md")),
    ("08-orchestration.md", include_str!("../prompts/high/08-orchestration.md")),
];

const HEADER: &str = "# Harness guide: building Malachite's widgets and GUI\n\
For changes to Malachite's own UI. Paths are relative to the Malachite source root. Names were checked against the source when this guide was written; where the code disagrees, trust the code and say so in your note.\n\n";

/// The guide as one stable block (deterministic: same text every call, so providers can cache it).
pub fn harness_guide() -> String {
    let mut out = String::with_capacity(HEADER.len() + GUIDE_FILES.iter().map(|(_, t)| t.len() + 2).sum::<usize>());
    out.push_str(HEADER);
    for (_, text) in GUIDE_FILES {
        out.push_str(text.trim_end());
        out.push_str("\n\n");
    }
    out.truncate(out.trim_end().len());
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn root() -> PathBuf {
        // crates/mlc-agent -> the repository root.
        Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).expect("repo root").to_path_buf()
    }

    fn is_path_char(c: char) -> bool {
        c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-')
    }

    /// Every token that starts with one of `prefixes` at a word boundary: the longest run of path characters,
    /// without sentence punctuation at its end.
    fn paths_in<'a>(text: &'a str, prefixes: &[&str]) -> Vec<&'a str> {
        let mut found = Vec::new();
        for (at, _) in text.char_indices() {
            let rest = &text[at..];
            if !prefixes.iter().any(|p| rest.starts_with(p)) {
                continue;
            }
            if text[..at].chars().next_back().is_some_and(is_path_char) {
                continue; // inside a longer path (`gpui/crates/...`, `<repo>/crates/...` is split by `>`)
            }
            let len = rest.find(|c: char| !is_path_char(c)).unwrap_or(rest.len());
            let token = rest[..len].trim_end_matches(['.', '-']);
            if token.contains('/') {
                found.push(token);
            }
        }
        found
    }

    #[test]
    fn guide_is_stable_and_fits_its_budget() {
        let guide = harness_guide();
        assert_eq!(guide, harness_guide(), "the guide is one cacheable block: no clocks, no environment");
        let tokens = mlc_llm::estimate_tokens(&guide);
        assert!((4000..=10000).contains(&tokens), "the guide is {tokens} estimated tokens; keep it within 4000..=10000");
        // Every file is present, in order, once.
        let mut from = 0;
        for (name, text) in GUIDE_FILES {
            let heading = text.lines().next().expect("a heading");
            assert!(heading.starts_with("## "), "{name} starts with a section heading");
            let at = guide[from..].find(heading).unwrap_or_else(|| panic!("{name} is missing or out of order"));
            from += at + heading.len();
        }
    }

    #[test]
    fn every_path_the_guide_names_exists() {
        let root = root();
        let guide = harness_guide();
        // The gpui checkout is a submodule: only check it where it is initialised.
        let gpui = root.join("gpui/crates/gpui").is_dir();
        let prefixes: &[&str] = if gpui { &["crates/", "docs/", "gpui/"] } else { &["crates/", "docs/"] };
        let paths = paths_in(&guide, prefixes);
        assert!(paths.len() > 40, "the scan found only {} paths: is it broken?", paths.len());
        let missing: Vec<_> = paths.iter().filter(|p| !root.join(p).exists()).collect();
        assert!(missing.is_empty(), "the guide names paths that do not exist: {missing:?}");
    }

    /// Names the guide tells an agent to open or call. A rename must not leave the guide lying.
    #[test]
    fn the_code_names_the_guide_relies_on_still_exist() {
        let needles: &[(&str, &str)] = &[
            ("crates/mlc-ui-workspace/src/widget.rs", "pub struct KindTraits"),
            ("crates/mlc-ui-workspace/src/widget.rs", "pub fn register_with"),
            ("crates/mlc-ui-workspace/src/dock.rs", "pub fn open_kind"),
            ("crates/mlc-ui-workspace/src/dock.rs", "pub fn activate_or_open_kind"),
            ("crates/mlc-ui-app/src/app.rs", "const APP_KINDS"),
            ("crates/mlc-ui-app/src/app.rs", "fn register_widgets"),
            ("crates/mlc-ui-app/src/app.rs", "fn show_kind"),
            ("crates/mlc-ui-app/src/lib.rs", "fn install_globals"),
            ("crates/mlc-ui-app/src/lib.rs", "fn register_actions"),
            ("crates/mlc-ui-app/src/lib.rs", "fn bind_keys"),
            ("crates/mlc-ui-app/src/layout.rs", "pub fn default_layout"),
            ("crates/mlc-ui-app/src/layout.rs", "pub fn parse_saved_layout"),
            ("crates/mlc-ui-kit/src/button.rs", "fn focus_ring"),
            ("crates/mlc-ui-kit/src/panel.rs", "pub fn body"),
            ("crates/mlc-ui-state/src/store.rs", "pub fn set_channel_icon"),
            ("crates/mlc-ui-state/src/store.rs", "pub fn watch_room"),
            ("crates/mlc-ui-state/src/mock.rs", "pub fn showcase"),
            ("crates/mlc-ui-state/src/state.rs", "pub enum ManageAction"),
            ("crates/mlc-ui-theme/src/lib.rs", "pub fn desktop_for"),
            ("crates/mlc-ui-theme/src/keys.rs", "pub fn label"),
            ("crates/mlc-ui-theme/src/assets.rs", "pub struct Assets"),
            ("crates/mlc-daemon/src/handlers.rs", "Request::SetChannelIcon"),
            ("crates/mlc-protocol/src/build.rs", "pub const UI_WANTS"),
            ("crates/mlc-agent/src/tools.rs", "\"stage_ui_build\""),
            ("crates/mlc-ui-kdl/src/action.rs", "pub const ACTIONS"),
        ];
        let root = root();
        for (file, needle) in needles {
            let src = std::fs::read_to_string(root.join(file)).unwrap_or_else(|e| panic!("{file}: {e}"));
            assert!(src.contains(needle), "{file} no longer contains `{needle}`: update prompts/high/*.md");
        }
    }
}
