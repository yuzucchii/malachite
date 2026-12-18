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

// Attachment kinds (HEAD C4/C5: mlc-ui-chat attachment.rs / chat/attachments.rs).
pub const IMAGE: &str = "\u{e2ca}"; // image (alt: file-image ea24)
pub const DOCUMENT: &str = "\u{eb1e}"; // file-doc (FILE is file-text e23a; alt: file-pdf e702)
pub const ARCHIVE: &str = "\u{e958}"; // file-zip (alt: archive e00c)
pub const AUDIO: &str = "\u{ea20}"; // file-audio
pub const VIDEO: &str = "\u{ea22}"; // file-video
pub const CODE: &str = "\u{e914}"; // file-code (alt: code e1bc)
pub const PROGRAM: &str = "\u{e5da}"; // app-window (alt: binary ee60)
pub const DOWNLOAD: &str = "\u{e20c}"; // download-simple (alt: download e20a)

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
}
