//! One book: a slim, tall, rounded tile standing on the ledge. Built from ordinary elements (a gradient quad with a
//! hairline and stacked shadows) plus one tiny `canvas` for the two things a div cannot draw: the rotated title and
//! the ribbon. No textures, no per-state ornaments: state is mostly the colour (see `palette`), plus one glyph.

use super::look::{BookLook, GLYPH_SLOT, TAIL};
use super::model::{Risk, SkillState, SkillView};
use super::palette::{BookColors, black, mix};
use gpui::{
    BoxShadow, Hsla, Pixels, TransformationMatrix, canvas, div, hsla, linear_color_stop, linear_gradient, point, prelude::*, px, size,
    Bounds, PathBuilder,
};
use mlc_ui_theme::icons;

const BOOK_OPEN: &str = "\u{e0e6}";
const NOTE_PENCIL: &str = "\u{e34c}";

/// The one glyph on the spine. It is the redundant, colour-free carrier of the state (colour-blind owners).
pub fn glyph_of(sk: &SkillView) -> &'static str {
    match (sk.state, sk.risk) {
        (SkillState::Blocked, _) | (_, Risk::Harmful) => icons::PROHIBIT,
        (SkillState::Held, _) => icons::LOCK,
        (SkillState::Proposed, _) => NOTE_PENCIL,
        (SkillState::Loaded, _) => icons::CHECK,
        (SkillState::Denied, _) => icons::CLOSE,
        _ => BOOK_OPEN,
    }
}

/// Everything the visual needs, so painting reads values and allocates nothing but the element tree.
pub struct BookView<'a> {
    pub look: &'a BookLook,
    pub colors: BookColors,
    pub glyph: &'static str,
    /// Amber ribbon (the Caution cue) in the theme's warning colour.
    pub ribbon: Option<Hsla>,
    /// Pixels the book is lifted off the ledge (hover, focus, selection).
    pub lift: f32,
    pub focus_ring: Option<Hsla>,
    pub top_radius: Pixels,
}

pub(super) fn grad90(a: Hsla, b: Hsla) -> gpui::Background {
    linear_gradient(90., linear_color_stop(a, 0.), linear_color_stop(b, 1.))
}

/// The visual of one book, `look.w` by `look.h`, to be placed by the caller (absolute, bottom on the ledge).
pub fn book(v: BookView) -> gpui::Div {
    let (w, h) = (v.look.w, v.look.h);
    let k = v.colors;
    let title = (v.look.title.key.clone(), v.look.title.data.clone());
    let ribbon = v.ribbon;
    let mut shadows = vec![
        // contact shadow: tight, dark, it is what sits the book on the ledge
        BoxShadow::new(px(0.), px(1.), k.shadow).blur_radius(px(2.)),
        // ambient: grows with the lift
        BoxShadow::new(px(0.), px(3. + v.lift * 1.2), k.shadow.opacity(0.55)).blur_radius(px(6. + v.lift * 1.6)),
    ];
    if let Some(ring) = v.focus_ring {
        shadows.push(BoxShadow::new(px(0.), px(0.), ring).spread_radius(px(2.)));
    }
    div()
        .absolute()
        .w(px(w))
        .h(px(h))
        .rounded_tl(v.top_radius)
        .rounded_tr(v.top_radius)
        .rounded_bl(px(2.))
        .rounded_br(px(2.))
        .bg(grad90(k.lit, k.shade))
        .border_1()
        .border_color(k.edge)
        .shadow(shadows)
        // the light edge of the spine
        .child(div().absolute().left(px(2.)).top(px(6.)).bottom(px(6.)).w(px(1.)).rounded_full().bg(k.highlight))
        // head and tail bands, barely there
        .child(div().absolute().left(px(3.)).right(px(3.)).top(px(GLYPH_SLOT - 5.)).h(px(1.)).bg(k.band))
        .child(div().absolute().left(px(3.)).right(px(3.)).bottom(px(TAIL - 5.)).h(px(1.)).bg(k.band))
        .child(
            div()
                .absolute()
                .top(px(14.))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .font_family(icons::FONT)
                .text_size(px(15.))
                .line_height(px(16.))
                .text_color(k.glyph)
                .child(v.glyph),
        )
        .child(
            canvas(
                |_, _, _| (),
                move |b: Bounds<Pixels>, _, win, cx| {
                    // the canvas sits inside the 1 px border; the document is the full book
                    let full = Bounds { origin: point(b.origin.x - px(1.), b.origin.y - px(1.)), size: size(px(w), px(h)) };
                    let _ = win.paint_svg(full, title.0.clone(), Some(&title.1), TransformationMatrix::unit(), k.text, cx);
                    if let Some(c) = ribbon {
                        // A bookmark ribbon sticking out of the head of the book, with a forked tail.
                        let cxm = f32::from(b.origin.x) - 1. + w * 0.5;
                        let y0 = f32::from(b.origin.y) - 1.;
                        let pts = [(cxm - 4., y0 - 9.), (cxm + 4., y0 - 9.), (cxm + 4., y0 + 12.), (cxm, y0 + 8.), (cxm - 4., y0 + 12.)];
                        let mut p = PathBuilder::fill();
                        let pts: Vec<_> = pts.iter().map(|&(x, y)| point(px(x), px(y))).collect();
                        p.add_polygon(&pts, true);
                        if let Ok(path) = p.build() {
                            win.paint_path(path, linear_gradient(90., linear_color_stop(mix(c, hsla(0., 0., 1., 1.), 0.12), 0.), linear_color_stop(mix(c, black(1.), 0.18), 1.)));
                        }
                    }
                },
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full(),
        )
}
