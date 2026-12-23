//! A text system with the real advances of the embedded fonts (no kerning, no shaping): enough to tell whether a row
//! of labels fits. Everything it does not need comes from gpui's `NoopTextSystem`.

use std::borrow::Cow;

use gpui::{
    Bounds, DevicePixels, Font, FontId, FontMetrics, FontRun, GlyphId, LineLayout, NoopTextSystem, Pixels, PlatformTextSystem,
    RenderGlyphParams, ShapedGlyph, ShapedGlyphs, ShapedRun, Size, TextRenderingMode, point, px, size,
};
use mlc_ui_theme::assets::{GEIST_MEDIUM, GEIST_MONO_REGULAR, GEIST_REGULAR, GEIST_SEMIBOLD, PHOSPHOR};

/// One face: its units per em, vertical metrics, advances and character map (format 4).
struct Face {
    upem: f32,
    ascent: f32,
    descent: f32,
    advances: Vec<u16>,
    data: &'static [u8],
    /// Offset of the format 4 subtable.
    cmap: usize,
}

fn u16_at(d: &[u8], at: usize) -> u16 { u16::from_be_bytes([d[at], d[at + 1]]) }
fn i16_at(d: &[u8], at: usize) -> i16 { i16::from_be_bytes([d[at], d[at + 1]]) }
fn u32_at(d: &[u8], at: usize) -> u32 { u32::from_be_bytes([d[at], d[at + 1], d[at + 2], d[at + 3]]) }

impl Face {
    fn parse(data: &'static [u8]) -> Self {
        let tables = u16_at(data, 4) as usize;
        let table = |tag: &[u8; 4]| {
            (0..tables).map(|i| 12 + 16 * i).find(|r| &data[*r..*r + 4] == tag).map(|r| u32_at(data, r + 8) as usize).expect("font table")
        };
        let (head, hhea, hmtx, cmap) = (table(b"head"), table(b"hhea"), table(b"hmtx"), table(b"cmap"));
        let metrics = u16_at(data, hhea + 34) as usize;
        let advances = (0..metrics).map(|i| u16_at(data, hmtx + 4 * i)).collect();
        let subtables = u16_at(data, cmap + 2) as usize;
        let sub = (0..subtables)
            .map(|i| cmap + 4 + 8 * i)
            .find(|r| u16_at(data, *r) == 3 && u16_at(data, r + 2) == 1)
            .map(|r| cmap + u32_at(data, r + 4) as usize)
            .expect("a Windows Unicode BMP cmap");
        assert_eq!(u16_at(data, sub), 4, "cmap format 4");
        Face {
            upem: u16_at(data, head + 18) as f32,
            ascent: i16_at(data, hhea + 4) as f32,
            descent: i16_at(data, hhea + 6) as f32,
            advances,
            data,
            cmap: sub,
        }
    }

    fn glyph(&self, ch: char) -> Option<u16> {
        let c = u32::from(ch);
        if c > 0xFFFF {
            return None;
        }
        let (d, sub) = (self.data, self.cmap);
        let segs = u16_at(d, sub + 6) as usize / 2;
        let (ends, starts, deltas, ranges) = (sub + 14, sub + 16 + 2 * segs, sub + 16 + 4 * segs, sub + 16 + 6 * segs);
        let seg = (0..segs).find(|i| u16_at(d, ends + 2 * i) as u32 >= c)?;
        let start = u16_at(d, starts + 2 * seg) as u32;
        if start > c {
            return None;
        }
        let delta = u16_at(d, deltas + 2 * seg) as u32;
        let range = u16_at(d, ranges + 2 * seg) as usize;
        let glyph = if range == 0 {
            (c + delta) & 0xFFFF
        } else {
            let at = ranges + 2 * seg + range + 2 * (c - start) as usize;
            match u16_at(d, at) as u32 {
                0 => 0,
                g => (g + delta) & 0xFFFF,
            }
        };
        (glyph != 0).then_some(glyph as u16)
    }

    fn advance(&self, glyph: u16) -> f32 {
        let i = (glyph as usize).min(self.advances.len() - 1);
        self.advances[i] as f32
    }
}

pub struct Fonts {
    faces: [Face; 5],
}

impl Fonts {
    pub fn new() -> Self {
        Fonts { faces: [GEIST_REGULAR, GEIST_MEDIUM, GEIST_SEMIBOLD, GEIST_MONO_REGULAR, PHOSPHOR].map(Face::parse) }
    }

    fn face(&self, id: FontId) -> &Face { &self.faces[id.0.min(4)] }
}

impl PlatformTextSystem for Fonts {
    fn add_fonts(&self, _fonts: Vec<Cow<'static, [u8]>>) -> anyhow::Result<()> { Ok(()) }

    fn all_font_names(&self) -> Vec<String> { vec!["Geist".into(), "Geist Mono".into(), "Phosphor".into()] }

    fn font_id(&self, font: &Font) -> anyhow::Result<FontId> {
        Ok(FontId(match font.family.as_ref() {
            "Phosphor" => 4,
            "Geist Mono" => 3,
            _ if font.weight.0 >= 550. => 2,
            _ if font.weight.0 >= 450. => 1,
            _ => 0,
        }))
    }

    fn font_metrics(&self, id: FontId) -> FontMetrics {
        let face = self.face(id);
        let mut m = NoopTextSystem.font_metrics(id);
        m.units_per_em = face.upem as u32;
        m.ascent = face.ascent;
        m.descent = face.descent;
        m
    }

    fn typographic_bounds(&self, id: FontId, glyph: GlyphId) -> anyhow::Result<Bounds<f32>> { NoopTextSystem.typographic_bounds(id, glyph) }

    fn advance(&self, id: FontId, glyph: GlyphId) -> anyhow::Result<Size<f32>> { Ok(size(self.face(id).advance(glyph.0 as u16), 0.)) }

    fn glyph_for_char(&self, id: FontId, ch: char) -> Option<GlyphId> { self.face(id).glyph(ch).map(|g| GlyphId(g as u32)) }

    fn glyph_raster_bounds(&self, _params: &RenderGlyphParams) -> anyhow::Result<Bounds<DevicePixels>> { Ok(Bounds::default()) }

    fn rasterize_glyph(&self, params: &RenderGlyphParams, bounds: Bounds<DevicePixels>) -> anyhow::Result<(Size<DevicePixels>, Vec<u8>)> {
        NoopTextSystem.rasterize_glyph(params, bounds)
    }

    fn layout_line(&self, text: &str, font_size: Pixels, runs: &[FontRun]) -> LineLayout {
        let mut x = px(0.);
        let mut shaped = Vec::new();
        let mut at = 0;
        let mut first = None;
        for run in runs {
            let face = self.face(run.font_id);
            first.get_or_insert(face);
            let end = (at + run.len).min(text.len());
            let mut glyphs = Vec::new();
            for (i, ch) in text[at..end].char_indices() {
                let glyph = face.glyph(ch).unwrap_or(0);
                glyphs.push(ShapedGlyph { id: GlyphId(glyph as u32), position: point(x, px(0.)), index: at + i, is_emoji: false });
                x += font_size * (face.advance(glyph) / face.upem);
            }
            shaped.push(ShapedRun { font_id: run.font_id, glyphs: ShapedGlyphs::from_vec(glyphs) });
            at = end;
        }
        let face = first.unwrap_or(&self.faces[0]);
        LineLayout {
            font_size,
            width: x,
            ascent: font_size * (face.ascent / face.upem),
            descent: font_size * (face.descent / face.upem),
            runs: shaped,
            len: text.len(),
        }
    }

    fn recommended_rendering_mode(&self, id: FontId, font_size: Pixels) -> TextRenderingMode { NoopTextSystem.recommended_rendering_mode(id, font_size) }
}
