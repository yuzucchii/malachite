//! The outline of a device, to draw it around the picture (numbers from `data/devices.json`).

use std::sync::OnceLock;

use serde::Deserialize;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cutout {
    None,
    /// Width and height in points, at the top of the screen.
    Notch { width: f32, height: f32 },
    /// Width, height and distance from the top of the screen, in points.
    Island { width: f32, height: f32, top: f32 },
}

/// All in points, portrait.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shape {
    pub screen: (f32, f32),
    pub screen_radius: f32,
    /// Top, right, bottom, left.
    pub bezel: [f32; 4],
    pub body_radius: f32,
    pub cutout: Cutout,
    pub home_button: bool,
}

/// The edge of the body (held upright) that a hardware button sticks out of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
    Top,
}

/// A hardware button on an edge, in points of the body held upright.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EdgeButton {
    pub side: Side,
    /// Where it starts along its edge: from the top for left and right, from the left for top.
    pub offset: f32,
    pub length: f32,
    /// How far it sticks out of the body.
    pub protrude: f32,
}

#[derive(Deserialize)]
struct Catalog {
    devices: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    name: String,
    screen: Screen,
    corner_radius_pt: f32,
    bezel: Bezel,
    device_corner_radius_pt: f32,
    cutout: CutoutEntry,
    home_button: bool,
    buttons: Vec<ButtonEntry>,
}

#[derive(Deserialize)]
struct Screen {
    width_pt: f32,
    height_pt: f32,
}

#[derive(Deserialize)]
struct Bezel {
    top: f32,
    right: f32,
    bottom: f32,
    left: f32,
}

#[derive(Deserialize)]
struct CutoutEntry {
    kind: String,
    #[serde(default)]
    y_pt: f32,
    #[serde(default)]
    width_pt: f32,
    #[serde(default)]
    height_pt: f32,
}

#[derive(Deserialize)]
struct ButtonEntry {
    side: String,
    #[serde(default)]
    offset_pt: f32,
    #[serde(default)]
    length_pt: f32,
    #[serde(default)]
    protrude_pt: f32,
}

fn catalog() -> &'static [Entry] {
    static CATALOG: OnceLock<Vec<Entry>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        // Compiled in and read by a test: a file that does not parse is a broken build.
        serde_json::from_str::<Catalog>(include_str!("../data/devices.json")).expect("data/devices.json").devices
    })
}

fn entry(name: &str) -> Option<&'static Entry> {
    catalog().iter().find(|e| e.name == name)
}

/// The shape of a device type by its name. A type the table does not know gets a plain phone or tablet.
pub fn for_device_type(name: &str) -> Shape {
    let Some(e) = entry(name) else {
        let pad = name.starts_with("iPad");
        return Shape {
            screen: if pad { (820.0, 1180.0) } else { (402.0, 874.0) },
            screen_radius: if pad { 18.0 } else { 62.0 },
            bezel: [18.0; 4],
            body_radius: if pad { 36.0 } else { 80.0 },
            cutout: Cutout::None,
            home_button: false,
        };
    };
    let c = &e.cutout;
    Shape {
        screen: (e.screen.width_pt, e.screen.height_pt),
        screen_radius: e.corner_radius_pt,
        bezel: [e.bezel.top, e.bezel.right, e.bezel.bottom, e.bezel.left],
        body_radius: e.device_corner_radius_pt,
        cutout: match c.kind.as_str() {
            "notch" => Cutout::Notch { width: c.width_pt, height: c.height_pt },
            "island" => Cutout::Island { width: c.width_pt, height: c.height_pt, top: c.y_pt },
            _ => Cutout::None,
        },
        home_button: e.home_button,
    }
}

/// The buttons on the edges of a device type; none for a type the table does not know.
pub fn edge_buttons(name: &str) -> Vec<EdgeButton> {
    let Some(e) = entry(name) else { return Vec::new() };
    e.buttons
        .iter()
        .filter_map(|b| {
            let side = match b.side.as_str() {
                "left" => Side::Left,
                "right" => Side::Right,
                "top" => Side::Top,
                _ => return None,
            };
            Some(EdgeButton { side, offset: b.offset_pt, length: b.length_pt, protrude: b.protrude_pt.max(0.0) })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_entry_of_the_table_is_a_drawable_shape() {
        assert!(catalog().len() >= 90);
        for e in catalog() {
            let s = for_device_type(&e.name);
            assert!(s.screen.0 > 0.0 && s.screen.1 > s.screen.0, "{}", e.name);
            assert!(s.bezel.iter().all(|b| *b > 0.0), "{}", e.name);
        }
    }

    #[test]
    fn known_and_unknown_names() {
        assert_eq!(for_device_type("iPhone 17 Pro").cutout, Cutout::Island { width: 126.0, height: 37.0, top: 14.0 });
        assert!(matches!(for_device_type("iPhone 14").cutout, Cutout::Notch { .. }));
        assert!(!edge_buttons("iPhone 14").is_empty());
        assert_eq!(for_device_type("iPad of the future").screen, (820.0, 1180.0));
        assert!(edge_buttons("iPad of the future").is_empty());
    }
}
