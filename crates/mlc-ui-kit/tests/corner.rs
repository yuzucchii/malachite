//! The continuous-corner outline is a closed, symmetric curve that stays inside its rectangle.
use mlc_ui_kit::corner::{SMOOTHING, Seg, outline};
use mlc_ui_theme::{CornerStyle, Theme};
use gpui::px;

/// Dense samples along the outline (control points of lines are the points themselves).
fn samples(segs: &[Seg]) -> Vec<(f32, f32)> {
    let mut out = Vec::new();
    let mut cur = (0., 0.);
    for seg in segs {
        match *seg {
            Seg::Move(p) | Seg::Line(p) => {
                if let Seg::Line(_) = seg {
                    for i in 1..=8 {
                        let t = i as f32 / 8.;
                        out.push((cur.0 + (p.0 - cur.0) * t, cur.1 + (p.1 - cur.1) * t));
                    }
                } else {
                    out.push(p);
                }
                cur = p;
            }
            Seg::Quad(c, p) => {
                for i in 1..=24 {
                    let t = i as f32 / 24.;
                    let u = 1. - t;
                    out.push((u * u * cur.0 + 2. * u * t * c.0 + t * t * p.0, u * u * cur.1 + 2. * u * t * c.1 + t * t * p.1));
                }
                cur = p;
            }
            Seg::Close => {}
        }
    }
    out
}

fn nearest(points: &[(f32, f32)], q: (f32, f32)) -> f32 {
    points.iter().map(|p| ((p.0 - q.0).powi(2) + (p.1 - q.1).powi(2)).sqrt()).fold(f32::MAX, f32::min)
}

const CASES: [(f32, f32, f32); 7] = [
    (200., 120., 18.),
    (200., 120., 4.),
    (64., 64., 12.),
    (80., 30., 14.),   // radius close to half the short side
    (80., 30., 40.),   // radius larger than half the short side
    (30., 300., 100.), // tall and narrow
    (10., 10., 3.),
];

#[test]
fn outline_is_closed_and_inside_the_rectangle() {
    for (w, h, r) in CASES {
        let segs = outline(w, h, r, SMOOTHING);
        assert_eq!(segs.first().map(|s| matches!(s, Seg::Move(_))), Some(true), "{w}x{h} r{r}");
        assert_eq!(segs.last(), Some(&Seg::Close));
        // One contour: a single Move.
        assert_eq!(segs.iter().filter(|s| matches!(s, Seg::Move(_))).count(), 1);
        // Closed: the last drawn point is the start (a Line/Quad to the start, or Close does it).
        let start = match segs[0] {
            Seg::Move(p) => p,
            _ => unreachable!(),
        };
        let end = segs
            .iter()
            .rev()
            .find_map(|s| match *s {
                Seg::Line(p) | Seg::Quad(_, p) => Some(p),
                _ => None,
            })
            .unwrap();
        assert!(((end.0 - start.0).powi(2) + (end.1 - start.1).powi(2)).sqrt() < 1e-3, "{w}x{h} r{r}: ends at {end:?}, starts at {start:?}");
        let eps = 1e-3;
        for seg in &segs {
            let pts: Vec<(f32, f32)> = match *seg {
                Seg::Move(p) | Seg::Line(p) => vec![p],
                Seg::Quad(c, p) => vec![c, p],
                Seg::Close => vec![],
            };
            for (x, y) in pts {
                assert!(x >= -eps && x <= w + eps && y >= -eps && y <= h + eps, "{w}x{h} r{r}: ({x}, {y}) outside");
            }
        }
        for (x, y) in samples(&segs) {
            assert!(x >= -eps && x <= w + eps && y >= -eps && y <= h + eps, "{w}x{h} r{r}: sample ({x}, {y}) outside");
        }
    }
}

#[test]
fn outline_is_symmetric_on_both_axes() {
    for (w, h, r) in CASES {
        let pts = samples(&outline(w, h, r, SMOOTHING));
        for &(x, y) in pts.iter().step_by(3) {
            for mirrored in [(w - x, y), (x, h - y)] {
                let d = nearest(&pts, mirrored);
                assert!(d < 0.15, "{w}x{h} r{r}: ({x}, {y}) has no mirror, off by {d}");
            }
        }
    }
}

#[test]
fn bad_sizes_give_no_outline_and_zero_radius_a_rectangle() {
    assert!(outline(0., 10., 4., SMOOTHING).is_empty());
    assert!(outline(10., f32::NAN, 4., SMOOTHING).is_empty());
    assert!(outline(10., 10., f32::INFINITY, SMOOTHING).is_empty());
    let rect = outline(10., 6., 0., SMOOTHING);
    assert_eq!(rect.len(), 5);
}

#[test]
fn smooth_corner_leaves_the_edge_further_out_than_a_circular_arc() {
    // The point of G2: the curve starts (1 + smoothing) * r from the corner instead of r.
    let segs = outline(100., 100., 10., SMOOTHING);
    assert_eq!(segs[0], Seg::Move((10. * (1. + SMOOTHING), 0.)));
}

#[test]
fn default_style_is_smooth_and_square_clamps_to_two_pixels() {
    assert_eq!(CornerStyle::default(), CornerStyle::Smooth);
    assert_eq!(Theme::dark().corner, CornerStyle::Smooth);
    for token in [1., 2., 9., 11., 18., 22.] {
        let r = CornerStyle::Square.radius(px(token));
        assert!(r <= px(2.) && r <= px(token));
    }
    assert_eq!(CornerStyle::Square.radius(px(18.)), px(2.));
}
