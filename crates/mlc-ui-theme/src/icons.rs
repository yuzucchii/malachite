//! Phosphor Regular 2.1.2 code points (private use area), embedded in the application
//! (`assets/fonts/Phosphor.ttf`, MIT). They render only in the [`FONT`] family: kit components
//! set it themselves; plain strings need the fallback from `Theme::ui_font()` on their render root.
//! Names follow the UI meaning, not Phosphor's glyph names. `mlc_ui_kit::icons` re-exports this
//! module.

/// Family name of the embedded icon font (Phosphor Regular 2.1.2).
pub const FONT: &str = "Phosphor";

pub const PLUS: &str = "\u{e3d4}";
pub const CLOSE: &str = "\u{e4f6}";
pub const CHECK: &str = "\u{e182}";
pub const CHEVRON_DOWN: &str = "\u{e136}";
pub const CHEVRON_LEFT: &str = "\u{e138}";
pub const CHEVRON_RIGHT: &str = "\u{e13a}";
pub const CARET_DOWN: &str = "\u{e136}";
pub const CARET_RIGHT: &str = "\u{e13a}";
pub const HASH: &str = "\u{e2a2}";
pub const FORUM: &str = "\u{e17e}";
pub const THREAD: &str = "\u{e172}";
pub const AGENT: &str = "\u{e68e}";
pub const USER: &str = "\u{e4c2}";
pub const GEAR: &str = "\u{e272}";
pub const SEARCH: &str = "\u{e30c}";
pub const COPY: &str = "\u{e1ca}";
pub const SEND: &str = "\u{e08e}";
pub const STOP: &str = "\u{e46c}";
pub const PAUSE: &str = "\u{e39e}";
pub const PLAY: &str = "\u{e3d0}";
pub const REFRESH: &str = "\u{e094}";
pub const TOOL: &str = "\u{eae8}";
pub const COMMIT: &str = "\u{e27a}";
pub const BRANCH: &str = "\u{e278}";
pub const DIFF: &str = "\u{e27c}";
pub const LOCK: &str = "\u{e308}";
pub const WARNING: &str = "\u{e412}";
pub const ERROR: &str = "\u{e4f8}";
pub const INFO: &str = "\u{e2ce}";
pub const MORE: &str = "\u{e1fe}";
pub const FOLDER: &str = "\u{e25a}";
pub const FOLDER_OPEN: &str = "\u{e256}";
pub const ROBOT: &str = "\u{e762}";
pub const POST: &str = "\u{e17a}";
pub const FILE: &str = "\u{e23a}";
pub const SYMBOL: &str = "\u{e860}";
pub const SPARK: &str = "\u{e6a2}";
pub const BRAIN: &str = "\u{e74e}";
pub const CONTEXT: &str = "\u{e466}";
pub const EXTERNAL: &str = "\u{e092}";
pub const SPLIT_H: &str = "\u{e546}";
pub const SPLIT_V: &str = "\u{e5a2}";
pub const LOGO: &str = "\u{e42c}";
pub const BOLT: &str = "\u{e2de}";
pub const ATLAS: &str = "\u{e7d2}";
pub const QUILL: &str = "\u{e0aa}";
pub const IRIS: &str = "\u{e652}";
pub const SIDEBAR: &str = "\u{ec24}";
pub const CHAT: &str = "\u{e16e}";
pub const SHIELD: &str = "\u{e40c}";
pub const ADD_FOLDER: &str = "\u{e25e}";
pub const PROJECT_OPTIONS: &str = "\u{e434}";
pub const COLLAPSE_ALL: &str = "\u{e532}";
pub const EXPAND_ALL: &str = "\u{e536}";
pub const PENCIL: &str = "\u{e3b4}";
pub const CHECK_BOX: &str = "\u{e186}";
pub const BOX: &str = "\u{e45e}";
pub const MINUS: &str = "\u{e32a}";
pub const LAYOUT: &str = "\u{e6d6}";
pub const UP: &str = "\u{e08e}";
pub const DOWN: &str = "\u{e03e}";
pub const BELL: &str = "\u{e0ce}";
pub const GAUGE: &str = "\u{e628}";
pub const MIC: &str = "\u{e326}";
pub const ATTACH: &str = "\u{e39a}";
pub const CLOCK: &str = "\u{e19a}";

pub const FORK: &str = "\u{e27e}";
pub const UNDO: &str = "\u{e038}";
pub const REDO: &str = "\u{e036}";
pub const CUT: &str = "\u{eae0}";
pub const PASTE: &str = "\u{e196}";
pub const SELECT: &str = "\u{e746}";
pub const TRASH: &str = "\u{e4a6}";
pub const CONTRAST: &str = "\u{e18c}";
pub const PIN: &str = "\u{e3e2}";
pub const UNPIN: &str = "\u{e3e4}";
pub const MEMORY: &str = "\u{e9c4}";
pub const DISK: &str = "\u{e29e}";
pub const TERMINAL: &str = "\u{e47e}";
pub const PROCESS_TREE: &str = "\u{e67c}";
pub const CARET_UP: &str = "\u{e13c}";
pub const PULSE: &str = "\u{e000}";
pub const USAGE: &str = "\u{e154}";
pub const PLUG: &str = "\u{e946}";
pub const STAR: &str = "\u{e46a}";
pub const REPLY: &str = "\u{e026}";
pub const SHIELD_SLASH: &str = "\u{e410}";
pub const WAVEFORM: &str = "\u{e802}";
pub const SHAPES: &str = "\u{ec5e}"; // "Change icon…"
pub const PROHIBIT: &str = "\u{e3de}"; // the "no color" swatch

// Providers and agent tuning (docs/specs/providers.md). Brand marks are Phosphor's own logo glyphs (2.1.2).
pub const X_LOGO: &str = "\u{e4bc}"; // x-logo: xAI (Grok)
pub const OPENAI_LOGO: &str = "\u{e7d2}"; // open-ai-logo (the same glyph as ATLAS)
pub const GOOGLE_LOGO: &str = "\u{e292}"; // google-logo
pub const META_LOGO: &str = "\u{ed02}"; // meta-logo
pub const AMAZON_LOGO: &str = "\u{e96c}"; // amazon-logo
pub const KEY: &str = "\u{e2d6}"; // key
pub const FIRE_AGENT: &str = "\u{e4ce}"; // user-minus: let an agent go
pub const PRESET_BASIC: &str = "\u{e3fc}"; // rocket: the agent roams free
pub const PRESET_MODERATE: &str = "\u{e40c}"; // shield-check: guarded
pub const PRESET_HIGH: &str = "\u{ec34}"; // shield-star: guarded, with the full harness guide
pub const COMPACT: &str = "\u{e532}"; // arrows-in-line-vertical: compaction
pub const SPAWN: &str = "\u{e27e}"; // git-fork: spawned agents
pub const WEB: &str = "\u{e288}"; // globe: web search and fetch
pub const FAST: &str = "\u{e2de}"; // lightning: fast mode (BOLT is the same glyph; it is not a provider mark any more)
pub const SLIDERS: &str = "\u{e434}"; // sliders-horizontal: per-agent tuning

// Attachment kinds (HEAD C4/C5: mlc-ui-chat attachment.rs / chat/attachments.rs).
pub const IMAGE: &str = "\u{e2ca}"; // image (alt: file-image ea24)
pub const DOCUMENT: &str = "\u{eb1e}"; // file-doc (FILE is file-text e23a; alt: file-pdf e702)
pub const ARCHIVE: &str = "\u{e958}"; // file-zip (alt: archive e00c)
pub const AUDIO: &str = "\u{ea20}"; // file-audio
pub const VIDEO: &str = "\u{ea22}"; // file-video
pub const CODE: &str = "\u{e914}"; // file-code (alt: code e1bc)
pub const PROGRAM: &str = "\u{e5da}"; // app-window (alt: binary ee60)
pub const DOWNLOAD: &str = "\u{e20c}"; // download-simple (alt: download e20a)

/// The icons a text channel can show instead of [`HASH`], as `(name, glyph)` in the picker's order.
/// The names are those of `mlc_protocol::appearance::CHANNEL_ICONS` (a test in `mlc-ui-nav` holds the
/// two lists together); the glyphs are Phosphor Regular 2.1.2 code points, named after Phosphor's own
/// icon names. The default `#` is not in the table: it is "no icon chosen".
pub const CHANNEL_ICONS: [(&str, &str); 39] = [
    ("code", "\u{e1bc}"),
    ("terminal-window", "\u{eae8}"),
    ("bug", "\u{e5f4}"),
    ("git-branch", "\u{e278}"),
    ("database", "\u{e1de}"),
    ("cloud", "\u{e1aa}"),
    ("cpu", "\u{e610}"),
    ("package", "\u{e390}"),
    ("wrench", "\u{e5d4}"),
    ("gear-six", "\u{e272}"),
    ("rocket-launch", "\u{e3fe}"),
    ("flask", "\u{e79e}"),
    ("shield-check", "\u{e40c}"),
    ("puzzle-piece", "\u{e596}"),
    ("lightning", "\u{e2de}"),
    ("brain", "\u{e74e}"),
    ("robot", "\u{e762}"),
    ("sparkle", "\u{e6a2}"),
    ("lightbulb", "\u{e2dc}"),
    ("magnifying-glass", "\u{e30c}"),
    ("target", "\u{e47c}"),
    ("check-square", "\u{e186}"),
    ("calendar-blank", "\u{e10a}"),
    ("flag", "\u{e244}"),
    ("chart-bar", "\u{e150}"),
    ("book-open", "\u{e0e6}"),
    ("note-pencil", "\u{e34c}"),
    ("palette", "\u{e6c8}"),
    ("folder-simple", "\u{e25a}"),
    ("megaphone", "\u{e324}"),
    ("envelope-simple", "\u{e218}"),
    ("globe", "\u{e288}"),
    ("house", "\u{e2c2}"),
    ("heart", "\u{e2a8}"),
    ("star", "\u{e46a}"),
    ("fire", "\u{e242}"),
    ("plant", "\u{ebae}"),
    ("music-notes", "\u{e340}"),
    ("game-controller", "\u{e26e}"),
];

/// The glyph of the channel icon `name`: [`HASH`] for `None` (nothing chosen) and for a name this
/// build doesn't know (a newer client chose it), so a channel is never drawn without an icon.
pub fn channel_icon(name: Option<&str>) -> &'static str {
    name.and_then(|name| CHANNEL_ICONS.iter().find(|(known, _)| *known == name)).map_or(HASH, |&(_, glyph)| glyph)
}

/// Every icon constant as `(name, glyph)`, parsed from this file so a new constant can't be
/// forgotten. Test-only: the font test checks each glyph against Phosphor's cmap.
#[cfg(test)]
pub(crate) fn all() -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in include_str!("icons.rs").lines() {
        let Some(rest) = line.strip_prefix("pub const ") else { continue };
        let Some((name, rest)) = rest.split_once(": &str = \"") else { continue };
        let Some((literal, _)) = rest.split_once("\";") else { continue };
        if name == "FONT" {
            continue;
        }
        let mut glyph = String::new();
        let mut chars = literal.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                assert_eq!(chars.next(), Some('u'), "{name}: only \\u{{..}} escapes");
                assert_eq!(chars.next(), Some('{'), "{name}: only \\u{{..}} escapes");
                let hex: String = chars.by_ref().take_while(|c| *c != '}').collect();
                glyph.push(char::from_u32(u32::from_str_radix(&hex, 16).unwrap()).unwrap());
            } else {
                glyph.push(ch);
            }
        }
        out.push((name.to_string(), glyph));
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn icons_are_single_pua_chars() {
        let all = super::all();
        assert!(all.len() >= 96, "parsed only {} icons", all.len());
        for (name, glyph) in &all {
            let mut chars = glyph.chars();
            let ch = chars.next().unwrap_or_else(|| panic!("{name} is empty"));
            assert!(chars.next().is_none(), "{name} is more than one char");
            assert!(('\u{e000}'..='\u{f8ff}').contains(&ch), "{name} = {:x} is outside the PUA", ch as u32);
        }
        // The parser reads the same values the constants hold.
        let find = |n: &str| all.iter().find(|(name, _)| name == n).map(|(_, g)| g.clone()).unwrap();
        assert_eq!(find("PLUS"), super::PLUS);
        assert_eq!(find("DOWNLOAD"), super::DOWNLOAD);
        assert_eq!(find("WAVEFORM"), super::WAVEFORM);
    }

    #[test]
    fn channel_icons_are_distinct_single_pua_chars() {
        use std::collections::HashSet;
        let table = super::CHANNEL_ICONS;
        let names: HashSet<_> = table.iter().map(|(name, _)| name).collect();
        let glyphs: HashSet<_> = table.iter().map(|(_, glyph)| glyph).collect();
        assert_eq!((names.len(), glyphs.len()), (table.len(), table.len()), "a name or a glyph is listed twice");
        for (name, glyph) in table {
            let mut chars = glyph.chars();
            let ch = chars.next().unwrap_or_else(|| panic!("{name} is empty"));
            assert!(chars.next().is_none(), "{name} is more than one char");
            assert!(('\u{e000}'..='\u{f8ff}').contains(&ch), "{name} = {:x} is outside the PUA", ch as u32);
            assert_ne!(glyph, super::HASH, "{name} would look like the default");
        }
    }

    #[test]
    fn channel_icon_falls_back_to_the_hash() {
        assert_eq!(super::channel_icon(None), super::HASH);
        assert_eq!(super::channel_icon(Some("")), super::HASH);
        assert_eq!(super::channel_icon(Some("an-icon-from-the-future")), super::HASH);
        assert_eq!(super::channel_icon(Some("rocket-launch")), "\u{e3fe}");
        for (name, glyph) in super::CHANNEL_ICONS {
            assert_eq!(super::channel_icon(Some(name)), glyph);
        }
    }
}
