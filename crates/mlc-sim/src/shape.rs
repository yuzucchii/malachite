//! The outline of a device, to draw it around the picture (numbers from `data/devices.json`).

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

/// The shape of a device type by its name. A type the table does not know gets a plain phone or tablet. Not written yet.
pub fn for_device_type(name: &str) -> Shape {
    let pad = name.starts_with("iPad");
    Shape {
        screen: if pad { (820.0, 1180.0) } else { (402.0, 874.0) },
        screen_radius: if pad { 18.0 } else { 62.0 },
        bezel: [18.0; 4],
        body_radius: if pad { 36.0 } else { 80.0 },
        cutout: Cutout::None,
        home_button: false,
    }
}
