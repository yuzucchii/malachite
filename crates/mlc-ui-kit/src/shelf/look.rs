//! Per-book geometry and the spine title, computed once when a skill appears (never per frame): the size comes from the
//! name's hash (slightly varied, so a row reads as books, not as a table), the title is a one-colour SVG mask
//! (GPUI cannot rotate text; an SVG `<text>` rotated by 90 degrees can, and it takes the colour at paint time, so one
//! document serves both themes).

use super::model::SkillView;
use gpui::SharedString;
use std::sync::Arc;

/// Space between neighbouring books.
pub const GAP: f32 = 5.0;
/// Top of the spine used by the glyph slot, before the title starts.
pub const GLYPH_SLOT: f32 = 36.0;
pub const TAIL: f32 = 12.0;
pub const TITLE_PX: f32 = 12.0;

pub struct Doc {
    pub key: SharedString,
    pub data: Arc<[u8]>,
}

pub struct BookLook {
    pub w: f32,
    pub h: f32,
    pub title: Doc,
}

pub fn hash_str(s: &str) -> u32 {
    let mut h: u32 = 0x811C_9DC5;
    for b in s.bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Cut `s` to what fits `len` px at `fs` px (Geist averages about 0.5 em per character at weight 600).
pub fn fit(s: &str, len: f32, fs: f32) -> String {
    let max = ((len / (fs * 0.5)).floor() as usize).max(3);
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max - 1).collect();
        t.push('…');
        t
    }
}

impl BookLook {
    pub fn new(sk: &SkillView) -> Self {
        let seed = hash_str(&sk.name);
        let w = 32.0 + (seed % 4) as f32 * 2.0; // 32, 34, 36, 38
        let h = 112.0 + ((seed >> 8) % 4) as f32 * 5.0; // 112 to 127
        let len = h - GLYPH_SLOT - TAIL;
        let text = fit(&sk.name, len, TITLE_PX);
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}"><text transform="translate({tx:.2} {ty:.2}) rotate(90)" font-family="Geist" font-size="{TITLE_PX}" font-weight="600" fill="black">{t}</text></svg>"#,
            tx = w * 0.5 - TITLE_PX * 0.36,
            ty = GLYPH_SLOT,
            t = xml(&text)
        );
        let key: SharedString = format!("shelf/title/{w}x{h}/{text}").into();
        BookLook { w, h, title: Doc { key, data: svg.into_bytes().into() } }
    }

    /// Room a book takes on the ledge.
    pub fn footprint(&self) -> f32 {
        self.w + GAP
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shelf::model::{Risk, SkillState};

    fn view(name: &str) -> SkillView {
        SkillView {
            id: name.to_string().into(),
            name: name.to_string().into(),
            description: "".into(),
            state: SkillState::Scanned,
            risk: Risk::Harmless,
            source: "".into(),
            commands: vec![],
            findings: vec![],
        }
    }

    #[test]
    fn hash_and_size_are_stable_across_runs() {
        assert_eq!(hash_str("git-helper"), hash_str("git-helper"));
        let (a, b) = (BookLook::new(&view("git-helper")), BookLook::new(&view("git-helper")));
        assert_eq!((a.w, a.h), (b.w, b.h));
        // A pinned value: a book keeps its size across restarts and versions.
        assert_eq!(hash_str("a"), 0xE40C_292C);
        assert!(a.w >= 32. && a.w <= 38. && a.h >= 112. && a.h <= 127.);
    }

    #[test]
    fn titles_are_never_empty_and_are_escaped() {
        assert_eq!(fit("pdf", 60., 12.), "pdf");
        let long = fit("a-very-long-skill-name-indeed", 58., 12.);
        assert!(long.ends_with('…') && long.chars().count() < 14, "{long}");
        assert!(fit("", 58., 12.).is_empty()); // the caller always has a non-empty name; no panic
        let l = BookLook::new(&view("a&b<c>\"d\""));
        let doc = String::from_utf8(l.title.data.to_vec()).unwrap();
        assert!(doc.contains("a&amp;b&lt;c&gt;&quot;d&quot;"), "{doc}");
    }

    #[test]
    fn different_titles_get_different_atlas_keys() {
        assert_ne!(BookLook::new(&view("one")).title.key, BookLook::new(&view("two")).title.key);
    }
}
