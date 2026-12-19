//! Per-skill, computed ONCE when the skill first appears (or its name/state changes) and cached by the
//! widget: dimensions, binding, colours, and the SVG documents for the spine title, emblem and notes.
//! Painting reads this struct and allocates nothing.

use super::model::{SkillState, SkillView};
use gpui::{Hsla, SharedString, hsla};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Binding {
    Leather,
    Cloth,
    Paperback,
}

/// Fonts for SVG text. gpui resolves SVG `font-family` through the text system, so system fonts work.
/// macOS has all of these; the last entry is embedded in the app and is always there.
pub const SPINE_FONT: &str = "Iowan Old Style, Palatino, Georgia, Geist";
pub const HAND_FONT: &str = "Bradley Hand, Noteworthy, Geist";
pub const STAMP_FONT: &str = "Geist";

pub struct Doc {
    pub key: SharedString,
    pub data: Arc<[u8]>,
}

pub struct BookLook {
    pub seed: u32,
    pub w: f32,
    pub h: f32,
    pub binding: Binding,
    pub base: Hsla,
    pub accent: Hsla,
    pub emblem: usize,
    pub title: Doc,
    /// Pre-rendered label/tag texts (empty docs when unused).
    pub tag: Option<Doc>,
    pub stamp: Option<Doc>,
    pub plate_label: Doc,
    pub label_len: f32,
    pub label_w: f32,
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

/// Truncate to what fits `len` px at font size `fs` (average advance 0.56 em for serif caps/lowers).
fn fit(s: &str, len: f32, fs: f32) -> String {
    let max = ((len / (fs * 0.50)).floor() as usize).max(3);
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max - 1).collect();
        t.push('…');
        t
    }
}

const TONES: [(f32, f32, f32); 10] = [
    (0.995, 0.55, 0.27), // oxblood
    (0.38, 0.38, 0.22),  // forest
    (0.60, 0.42, 0.27),  // navy
    (0.115, 0.62, 0.38), // mustard
    (0.50, 0.42, 0.27),  // teal
    (0.82, 0.28, 0.27),  // plum
    (0.075, 0.50, 0.33), // tan
    (0.58, 0.10, 0.23),  // charcoal
    (0.03, 0.58, 0.36),  // terracotta
    (0.62, 0.30, 0.38),  // slate
];

impl BookLook {
    pub fn new(s: &SkillView) -> Self {
        let seed = hash_str(&s.name);
        let h = 98.0 + ((seed >> 8) % 5) as f32 * 5.5;
        let binding = if s.is_chained() { Binding::Leather } else { match (seed >> 4) % 3 {
            0 => Binding::Leather,
            1 => Binding::Cloth,
            _ => Binding::Paperback,
        } };
        let (th, ts, tl) = TONES[(seed % 10) as usize];
        let mut base = hsla(th, ts, tl, 1.0);
        if s.state == SkillState::Denied {
            base = hsla(th, ts * 0.18, tl * 0.62, 1.0);
        }
        if s.is_chained() {
            base = hsla(0.99, 0.48, 0.20, 1.0);
        }
        let accent = hsla(0.125, 0.68, 0.62, 1.0); // gold foil
        let w = (19.0 + ((seed >> 14) % 6) as f32 * 3.6).max(19.0);
        let label_len = h * 0.54;
        // Biggest font that fits the whole name on the label (never below 7.4 px), else truncate.
        let chars = s.name.chars().count().max(1) as f32;
        let fs = (w * 0.36).clamp(8.0, 11.5).min((label_len - 5.0) / (chars * 0.52)).max(7.4);
        let title_txt = fit(&s.name, label_len - 5.0, fs);
        let label_w = w;
        // Spine text reads top to bottom (rotate 90 = clockwise), tops of letters to the right.
        let doc = |text: &str, font: &str, fs: f32, weight: &str, ww: f32, hh: f32, extra: &str| {
            let tx = ww * 0.5 - fs * 0.34;
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="{ww}" height="{hh}" viewBox="0 0 {ww} {hh}"><text transform="translate({tx:.2} {ty:.2}) rotate(90)" text-anchor="middle" font-family="{font}" font-size="{fs}" font-weight="{weight}" fill="black" {extra}>{t}</text></svg>"#,
                ty = hh * 0.5,
                t = xml(text)
            )
        };
        let title = Doc {
            key: format!("shelf/title/{}/{}", s.id, hash_str(&title_txt)).into(),
            data: doc(&title_txt, SPINE_FONT, fs, "700", label_w, label_len, r#"letter-spacing="0.4""#).into_bytes().into(),
        };
        let tag = (s.state == SkillState::Held).then(|| {
            let note = "owner to decide";
            let svg = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="14" viewBox="0 0 40 14"><text x="20" y="9.6" text-anchor="middle" font-family="{HAND_FONT}" font-size="8.4" fill="black">{note}</text></svg>"#
            );
            Doc { key: "shelf/tag/held".into(), data: svg.into_bytes().into() }
        });
        let stamp = (s.state == SkillState::Denied).then(|| {
            let svg = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="{lh}" height="{ww}" viewBox="0 0 {lh} {ww}"><text x="{cx}" y="{cy}" text-anchor="middle" font-family="{STAMP_FONT}" font-size="9.5" font-weight="700" letter-spacing="1.2" fill="black">DENIED</text></svg>"#,
                lh = 44,
                ww = 14,
                cx = 22,
                cy = 10.6
            );
            Doc { key: "shelf/stamp/denied".into(), data: svg.into_bytes().into() }
        });
        let plate_label = Doc {
            key: format!("shelf/plate/{}", s.id).into(),
            data: {
                let t = xml(&fit(&s.name, 118.0, 9.0));
                format!(
                    r#"<svg xmlns="http://www.w3.org/2000/svg" width="130" height="14" viewBox="0 0 130 14"><text x="65" y="10" text-anchor="middle" font-family="{SPINE_FONT}" font-size="9.5" font-weight="700" letter-spacing="0.5" fill="black">{t}</text></svg>"#
                )
                .into_bytes()
                .into()
            },
        };
        BookLook { seed, w, h, binding, base, accent, emblem: ((seed >> 20) % EMBLEMS.len() as u32) as usize, title, tag, stamp, plate_label, label_len, label_w }
    }

    /// The width a book takes on the shelf (a chained, tilted book leans over its neighbour's space).
    pub fn footprint(&self, s: &SkillView) -> f32 {
        if s.is_chained() { self.w + self.h * 0.14 + 2.0 } else { self.w }
    }
}

/// Embossed emblems: simple solid shapes in a 10x10 box (monochrome SVG masks, tinted at paint time).
pub const EMBLEMS: [(&str, &str); 6] = [
    ("shelf/emblem/star", r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><path d="M5 .6l1.3 2.9 3.1.3-2.3 2.1.7 3.1L5 7.4 2.2 9l.7-3.1L.6 3.8l3.1-.3z"/></svg>"#),
    ("shelf/emblem/leaf", r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><path d="M1.2 8.8C1 4 4 1 9 1c0 5-2.8 8-7.2 7.6L5.6 4.6 1.2 8.8z"/></svg>"#),
    ("shelf/emblem/bolt", r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><path d="M6 .5L1.8 5.6h2.6L3.6 9.5 8.2 4.1H5.5z"/></svg>"#),
    ("shelf/emblem/shield", r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><path d="M5 .6L8.8 2v3.2C8.8 7.4 7.2 8.8 5 9.5 2.8 8.8 1.2 7.4 1.2 5.2V2z"/></svg>"#),
    ("shelf/emblem/gear", r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><path fill-rule="evenodd" d="M4.2.6h1.6l.3 1.2.9.4 1-.7 1.1 1.1-.7 1 .4.9 1.2.3v1.6l-1.2.3-.4.9.7 1-1.1 1.1-1-.7-.9.4-.3 1.2H4.2l-.3-1.2-.9-.4-1 .7L.9 8l.7-1-.4-.9L0 5.8V4.2l1.2-.3.4-.9-.7-1L2 .9l1 .7.9-.4zM5 3.4a1.6 1.6 0 100 3.2 1.6 1.6 0 000-3.2z"/></svg>"#),
    ("shelf/emblem/drop", r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><path d="M5 .5C6.6 3 8.6 4.8 8.6 6.6A3.6 3.6 0 011.4 6.6C1.4 4.8 3.4 3 5 .5z"/></svg>"#),
];
