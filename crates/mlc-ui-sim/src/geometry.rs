//! Where everything of the device goes, and what a pointer position means. No GPUI here.

use mlc_sim::shape::{Cutout, EdgeButton, Shape, Side};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// The device as drawn inside an area, in the area's pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    pub scale: f32,
    pub body: Rect,
    pub body_radius: f32,
    pub screen: Rect,
    pub screen_radius: f32,
    /// Island or notch.
    pub cutout: Option<Rect>,
    pub notch: bool,
    pub buttons: Vec<Rect>,
    pub home: Option<Rect>,
}

/// Fits the device into `area`, centred. `screen` is the screen in points as it is turned now: wider than tall draws the
/// body turned a quarter counterclockwise (its top to the left).
pub fn fit(shape: &Shape, buttons: &[EdgeButton], screen: (f32, f32), area: (f32, f32)) -> Layout {
    let landscape = screen.0 > screen.1;
    // The upright device, in points.
    let (sw, sh) = if landscape { (screen.1, screen.0) } else { screen };
    let [top, right, bottom, left] = shape.bezel;
    let (bw, bh) = (sw + left + right, sh + top + bottom);
    let out = buttons.iter().map(|b| b.protrude).fold(0.0, f32::max);
    let (tw, th) = (bw + 2.0 * out, bh + 2.0 * out);
    let (tw, th) = if landscape { (th, tw) } else { (tw, th) };
    let scale = (area.0 / tw).min(area.1 / th).max(0.0);
    let origin = ((area.0 - tw * scale) / 2.0, (area.1 - th * scale) / 2.0);
    // From a rectangle of the upright body (origin at its top left) to the area.
    let place = |r: Rect| {
        let r = if landscape { Rect { x: r.y, y: bw - r.x - r.w, w: r.h, h: r.w } } else { r };
        Rect { x: origin.0 + (r.x + out) * scale, y: origin.1 + (r.y + out) * scale, w: r.w * scale, h: r.h * scale }
    };
    let cutout = match shape.cutout {
        Cutout::None => None,
        Cutout::Notch { width, height } => Some(Rect { x: left + (sw - width) / 2.0, y: top, w: width, h: height }),
        Cutout::Island { width, height, top: down } => Some(Rect { x: left + (sw - width) / 2.0, y: top + down, w: width, h: height }),
    };
    // Half of a button's thickness stays under the body.
    let buttons = buttons
        .iter()
        .map(|b| {
            let t = b.protrude * 2.0 + 2.0;
            place(match b.side {
                Side::Left => Rect { x: -b.protrude, y: b.offset, w: t, h: b.length },
                Side::Right => Rect { x: bw + b.protrude - t, y: b.offset, w: t, h: b.length },
                Side::Top => Rect { x: b.offset, y: -b.protrude, w: b.length, h: t },
            })
        })
        .collect();
    let home = shape.home_button.then(|| {
        let d = bottom * 0.66;
        place(Rect { x: left + (sw - d) / 2.0, y: top + sh + (bottom - d) / 2.0, w: d, h: d })
    });
    Layout {
        scale,
        body: place(Rect { x: 0.0, y: 0.0, w: bw, h: bh }),
        body_radius: shape.body_radius * scale,
        screen: place(Rect { x: left, y: top, w: sw, h: sh }),
        screen_radius: shape.screen_radius * scale,
        cutout: cutout.map(place),
        notch: matches!(shape.cutout, Cutout::Notch { .. }),
        buttons,
        home,
    }
}

/// A pointer position as 0..=1 of the screen. Outside is pulled to the edge: a drag that leaves the screen goes on.
pub fn normalized(screen: Rect, x: f32, y: f32) -> (f32, f32) {
    let part = |v: f32, from: f32, len: f32| if len > 0.0 { ((v - from) / len).clamp(0.0, 1.0) } else { 0.0 };
    (part(x, screen.x, screen.w), part(y, screen.y, screen.h))
}

/// Swipes stay this far from the edges: iOS takes a swipe from an edge as a system gesture.
const EDGE: f32 = 0.05;

/// One swipe for a burst of scrolling: the pointer was at `at` (0..=1) and the wheel moved `delta` (also in screen
/// parts; content, and so the finger, moves along it). The start is moved so that the whole travel fits on the screen.
pub fn swipe(at: (f32, f32), delta: (f32, f32)) -> Option<((f32, f32), (f32, f32))> {
    let room = 1.0 - 2.0 * EDGE;
    let axis = |at: f32, d: f32| {
        let d = d.clamp(-room, room);
        let from = at.clamp(EDGE + (-d).max(0.0), 1.0 - EDGE - d.max(0.0));
        (from, from + d)
    };
    if delta.0.abs() < 0.002 && delta.1.abs() < 0.002 {
        return None;
    }
    let (x, y) = (axis(at.0, delta.0), axis(at.1, delta.1));
    Some(((x.0, y.0), (x.1, y.1)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_sim::shape;

    fn inside(outer: Rect, inner: Rect) -> bool {
        inner.x >= outer.x - 0.01 && inner.y >= outer.y - 0.01 && inner.x + inner.w <= outer.x + outer.w + 0.01 && inner.y + inner.h <= outer.y + outer.h + 0.01
    }

    #[test]
    fn everything_fits_the_area_upright_and_turned() {
        for name in ["iPhone 17 Pro", "iPhone 14", "iPad Pro 13-inch (M5)", "iPhone SE (3rd generation)"] {
            let s = shape::for_device_type(name);
            let b = shape::edge_buttons(name);
            for screen in [s.screen, (s.screen.1, s.screen.0)] {
                for area in [(280.0, 300.0), (900.0, 500.0), (300.0, 900.0)] {
                    let l = fit(&s, &b, screen, area);
                    let all = Rect { x: 0.0, y: 0.0, w: area.0, h: area.1 };
                    assert!(inside(all, l.body) && inside(l.body, l.screen), "{name} {screen:?} {area:?}");
                    assert!(l.buttons.iter().all(|r| inside(all, *r)), "{name}");
                    assert!(l.cutout.is_none_or(|c| inside(l.screen, c)), "{name}");
                    assert!((l.screen.w / l.screen.h - screen.0 / screen.1).abs() < 0.001);
                }
            }
        }
    }

    #[test]
    fn the_island_turns_to_the_left() {
        let s = shape::for_device_type("iPhone 17 Pro");
        let l = fit(&s, &[], (874.0, 402.0), (910.0, 438.0));
        let c = l.cutout.unwrap();
        assert!(c.h > c.w && c.x < l.screen.x + l.screen.w * 0.1);
    }

    #[test]
    fn positions_are_parts_of_the_screen() {
        let r = Rect { x: 10.0, y: 20.0, w: 100.0, h: 200.0 };
        assert_eq!(normalized(r, 60.0, 70.0), (0.5, 0.25));
        assert_eq!(normalized(r, -5.0, 900.0), (0.0, 1.0));
    }

    #[test]
    fn a_swipe_keeps_its_travel_and_stays_off_the_edges() {
        let (from, to) = swipe((0.5, 0.95), (0.0, 0.4)).unwrap();
        assert!((to.1 - from.1 - 0.4).abs() < 1e-6 && to.1 <= 1.0 - EDGE + 1e-6 && from.0 == 0.5);
        let (from, to) = swipe((0.5, 0.0), (0.0, -3.0)).unwrap();
        assert!(from.1 <= 1.0 - EDGE + 1e-6 && to.1 >= EDGE - 1e-6);
        assert_eq!(swipe((0.5, 0.5), (0.0, 0.0)), None);
    }
}
