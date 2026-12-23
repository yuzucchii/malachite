//! Between places in a text and places on screen, for a text that was laid out ([`TextLayout`]).

use std::ops::Range;

use gpui::{Bounds, Pixels, Point, TextAlign, TextLayout, WrapAffinity, WrappedLineLayout, point, px};

use super::pick::floor;

/// How far a selection reaches past the end of a line whose break it includes.
const BREAK: Pixels = px(5.);

/// The hard lines of a text: where each begins (its byte, its top edge), and its layout.
fn lines(layout: &TextLayout) -> impl Iterator<Item = (usize, Pixels, std::sync::Arc<WrappedLineLayout>)> {
    let height = layout.line_height();
    let (mut start, mut top) = (0, layout.bounds().top());
    layout.line_layouts().into_iter().map(move |line| {
        let at = (start, top);
        start += line.len() + 1;
        top += line.size(height).height;
        (at.0, at.1, line)
    })
}

/// The place between two characters that is nearest to `p`.
pub(super) fn nearest(layout: &TextLayout, align: TextAlign, p: Point<Pixels>) -> usize {
    let (bounds, height) = (layout.bounds(), layout.line_height());
    if p.y < bounds.top() {
        return 0;
    }
    for (start, top, line) in lines(layout) {
        if p.y < top + line.size(height).height {
            let placed = line.placed(height, align, bounds.size.width);
            let (Ok(ix) | Err(ix)) = placed.closest_index_for_position(point(p.x - bounds.left(), p.y - top));
            return start + ix;
        }
    }
    layout.len()
}

/// The character at `p`: the one under it, beside a line the one next to it. And whether it is really under it.
pub(super) fn under(layout: &TextLayout, text: &str, p: Point<Pixels>) -> (usize, bool) {
    match layout.index_for_position(p) {
        Ok(ix) => (floor(text, ix), true),
        Err(ix) => {
            // To the right of a row that wraps, the index is that of the row below.
            let right = ix > 0 && layout.position_for_index(ix).is_some_and(|end| end.x <= p.x);
            (floor(text, if right { ix - 1 } else { ix }), false)
        }
    }
}

/// What to paint behind `range` of a text. `goes_on`: the selection does not end with this text.
pub(super) fn rects(layout: &TextLayout, align: TextAlign, range: Range<usize>, goes_on: bool) -> Vec<Bounds<Pixels>> {
    let (bounds, height) = (layout.bounds(), layout.line_height());
    let mut out = Vec::new();
    for (start, top, line) in lines(layout) {
        let end = start + line.len();
        if range.end < start || range.start > end {
            continue;
        }
        let breaks = range.end > end || (goes_on && end >= layout.len());
        let (from, to) = (range.start.max(start) - start, range.end.min(end) - start);
        if from >= to && !breaks {
            continue;
        }
        let placed = line.placed(height, align, bounds.size.width);
        let origin = point(bounds.left(), top);
        let (Some(a), Some(b)) = (placed.position_for_index(from, WrapAffinity::Downstream), placed.position_for_index(to, WrapAffinity::Upstream)) else {
            continue;
        };
        let more = if breaks { BREAK } else { px(0.) };
        let mut add = |left: Pixels, y: Pixels, right: Pixels| {
            if right > left {
                out.push(Bounds::from_corners(origin + point(left, y), origin + point(right, y + height)));
            }
        };
        if b.y <= a.y {
            add(a.x, a.y, b.x.max(a.x) + more);
            continue;
        }
        let full = bounds.size.width;
        add(a.x, a.y, full.max(a.x));
        let mut y = a.y + height;
        while y < b.y {
            add(px(0.), y, full);
            y += height;
        }
        add(px(0.), b.y, b.x + more);
    }
    out
}
