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

/// The wheel's finger stays this far from the edges: iOS takes a touch from an edge as a system gesture.
const EDGE: f32 = 0.05;
/// Wheel travel below this many points moves no finger.
const SLOP_PT: f32 = 12.0;
/// How much of the screen a scroll has ahead of it at least, when it starts near an edge.
const ROOM: f32 = 0.25;

/// Whether `travel` (in screen parts) is so short on a screen of `screen` points that a touch making it is a tap.
pub fn is_tap(travel: (f32, f32), screen: (f32, f32)) -> bool {
    (travel.0 * screen.0).hypot(travel.1 * screen.1) < SLOP_PT
}

/// `at`, kept off the edges.
pub fn on_screen(at: (f32, f32)) -> (f32, f32) {
    (at.0.clamp(EDGE, 1.0 - EDGE), at.1.clamp(EDGE, 1.0 - EDGE))
}

/// Where the wheel's finger goes down for a scroll along `travel` that the pointer began `at`: there, unless that
/// leaves it no room on the way it mainly goes.
pub fn wheel_start(at: (f32, f32), travel: (f32, f32)) -> (f32, f32) {
    let mut start = on_screen(at);
    let (value, way) = if travel.0.abs() > travel.1.abs() { (&mut start.0, travel.0) } else { (&mut start.1, travel.1) };
    *value = if way > 0.0 { value.min(1.0 - EDGE - ROOM) } else { value.max(EDGE + ROOM) };
    start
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
    fn a_wheel_finger_starts_with_room_and_off_the_edges() {
        assert!(is_tap((0.0, 0.01), (402.0, 874.0)) && !is_tap((0.0, 0.02), (402.0, 874.0)));
        // Near the bottom and going down: moved up to have room. The other axis stays where the pointer is.
        assert_eq!(wheel_start((0.8, 0.99), (0.001, 0.02)), (0.8, 1.0 - EDGE - ROOM));
        assert_eq!(wheel_start((0.8, 0.01), (0.0, -0.02)), (0.8, EDGE + ROOM));
        assert_eq!(wheel_start((0.0, 0.5), (0.02, 0.0)), (EDGE, 0.5));
    }
}
