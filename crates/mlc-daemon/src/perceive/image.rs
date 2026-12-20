//! Images for a model's input (capabilities.md §5).
//!
//! PNG and JPEG inside the limits (longest edge 1568, 1.15 megapixels, 3.75 MB) go as they are, byte for byte, with
//! no tool run. Everything else goes through `sips` in a private scratch folder: shrunk to fit (never enlarged) and
//! written as PNG for screenshots, drawings and anything with transparency, or as JPEG quality 85 for photos (JPEG,
//! HEIC, AVIF, lossy WebP). GIF, WebP, HEIC, AVIF, TIFF, BMP and ICO always become PNG or JPEG: not every provider
//! takes them. A PNG still over the byte limit is tried as JPEG, then smaller.

use super::{PerceiveError, Runner, MAX_INPUT_IMAGE_BYTES, MAX_INPUT_IMAGE_EDGE, MAX_INPUT_IMAGE_PIXELS, SIPS};
use mlc_protocol::attachment as att;
use std::path::Path;

/// Largest image file Malachite prepares.
pub const MAX_IMAGE_INPUT_BYTES: usize = 64 * 1024 * 1024;
/// Largest image (in pixels) decoded to prepare it (the ImageMagick policy's limit too): a bigger one would take
/// gigabytes of memory.
pub const MAX_IMAGE_DECODE_PIXELS: u64 = 128_000_000;

/// An image a model can take.
#[derive(Clone, PartialEq, Eq)]
pub struct PreparedImage {
    /// `image/png` or `image/jpeg`.
    pub mime: String,
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// What was done, for the answer that names the route ("converted from HEIC, resized from 4032×3024 to
    /// 1237×928"); `None` = the original bytes.
    pub note: Option<String>,
}

impl std::fmt::Debug for PreparedImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedImage")
            .field("mime", &self.mime)
            .field("bytes", &self.data.len())
            .field("width", &self.width)
            .field("height", &self.height)
            .field("note", &self.note)
            .finish()
    }
}

/// What the bytes are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Src {
    Png,
    Jpeg,
    Gif,
    /// Lossy WebP without transparency (a photo).
    WebpPhoto,
    /// Lossless WebP, or WebP with transparency.
    Webp,
    Heic,
    Avif,
    Bmp,
    Tiff,
    Ico,
}

impl Src {
    fn label(self) -> &'static str {
        match self {
            Src::Png => "PNG",
            Src::Jpeg => "JPEG",
            Src::Gif => "GIF",
            Src::WebpPhoto | Src::Webp => "WebP",
            Src::Heic => "HEIC",
            Src::Avif => "AVIF",
            Src::Bmp => "BMP",
            Src::Tiff => "TIFF",
            Src::Ico => "ICO",
        }
    }
    fn ext(self) -> &'static str {
        match self {
            Src::Png => "png",
            Src::Jpeg => "jpg",
            Src::Gif => "gif",
            Src::WebpPhoto | Src::Webp => "webp",
            Src::Heic => "heic",
            Src::Avif => "avif",
            Src::Bmp => "bmp",
            Src::Tiff => "tiff",
            Src::Ico => "ico",
        }
    }
    /// Photos become JPEG; screenshots, drawings and transparency stay lossless.
    fn photo(self) -> bool { matches!(self, Src::Jpeg | Src::WebpPhoto | Src::Heic | Src::Avif) }
}

fn sniff(head: &[u8]) -> Option<Src> {
    let s = mlc_policy::media::sniff_input(head).ok()?;
    Some(match s.mime {
        "image/png" => Src::Png,
        "image/jpeg" => Src::Jpeg,
        "image/gif" => Src::Gif,
        "image/webp" => {
            // `VP8 ` is lossy; `VP8X` with the alpha flag, and `VP8L`, are not photos.
            let chunk = head.get(12..16).unwrap_or_default();
            let alpha = chunk == b"VP8X" && head.get(20).is_some_and(|f| f & 0x10 != 0);
            if chunk == b"VP8 " || (chunk == b"VP8X" && !alpha) { Src::WebpPhoto } else { Src::Webp }
        }
        "image/heic" => Src::Heic,
        "image/avif" => Src::Avif,
        "image/bmp" => Src::Bmp,
        "image/tiff" => Src::Tiff,
        "image/x-icon" => Src::Ico,
        _ => return None,
    })
}

fn be16(b: &[u8], i: usize) -> Option<u32> { Some(u16::from_be_bytes([*b.get(i)?, *b.get(i + 1)?]) as u32) }
fn le16(b: &[u8], i: usize) -> Option<u32> { Some(u16::from_le_bytes([*b.get(i)?, *b.get(i + 1)?]) as u32) }
fn le24(b: &[u8], i: usize) -> Option<u32> { Some(u32::from_le_bytes([*b.get(i)?, *b.get(i + 1)?, *b.get(i + 2)?, 0])) }
fn be32(b: &[u8], i: usize) -> Option<u32> { Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?)) }

/// Width and height from the header of a PNG, JPEG, GIF, WebP or BMP file (`None` for other formats or a damaged
/// header). JPEG needs the bytes up to its frame header, which can follow a large EXIF block.
pub fn dims(b: &[u8]) -> Option<(u32, u32)> {
    if b.starts_with(b"\x89PNG\r\n\x1a\n") && b.get(12..16) == Some(b"IHDR") {
        return Some((be32(b, 16)?, be32(b, 20)?));
    }
    if b.starts_with(&[0xFF, 0xD8]) {
        let mut i = 2;
        while i + 1 < b.len() {
            if b[i] != 0xFF {
                return None;
            }
            let m = b[i + 1];
            if m == 0xFF {
                i += 1; // fill byte
                continue;
            }
            if m == 0x01 || m == 0xD8 || (0xD0..=0xD7).contains(&m) {
                i += 2; // no length
                continue;
            }
            let len = be16(b, i + 2)? as usize;
            if (0xC0..=0xCF).contains(&m) && !matches!(m, 0xC4 | 0xC8 | 0xCC) {
                return Some((be16(b, i + 7)?, be16(b, i + 5)?));
            }
            if len < 2 {
                return None;
            }
            i += 2 + len;
        }
        return None;
    }
    if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        return Some((le16(b, 6)?, le16(b, 8)?));
    }
    if b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WEBP") {
        return match b.get(12..16)? {
            b"VP8 " if b.get(23..26) == Some(&[0x9D, 0x01, 0x2A]) => Some((le16(b, 26)? & 0x3FFF, le16(b, 28)? & 0x3FFF)),
            b"VP8L" if b.get(20) == Some(&0x2F) => {
                let bits = u32::from_le_bytes(b.get(21..25)?.try_into().ok()?);
                Some(((bits & 0x3FFF) + 1, ((bits >> 14) & 0x3FFF) + 1))
            }
            b"VP8X" => Some((le24(b, 24)? + 1, le24(b, 27)? + 1)),
            _ => None,
        };
    }
    if b.starts_with(b"BM") && b.len() >= 26 {
        let w = i32::from_le_bytes(b.get(18..22)?.try_into().ok()?);
        let h = i32::from_le_bytes(b.get(22..26)?.try_into().ok()?);
        return Some((w.unsigned_abs(), h.unsigned_abs()));
    }
    None
}

/// Does a GIF have more than one frame? (Walks the blocks; a damaged file counts as one frame.)
fn gif_animated(b: &[u8]) -> bool {
    let Some(&flags) = b.get(10) else { return false };
    let mut i = 13 + if flags & 0x80 != 0 { 3 * (2usize << (flags & 7)) } else { 0 };
    let skip_blocks = |mut i: usize| -> Option<usize> {
        loop {
            let n = *b.get(i)? as usize;
            i += 1 + n;
            if n == 0 {
                return Some(i);
            }
        }
    };
    let mut frames = 0;
    while let Some(&tag) = b.get(i) {
        match tag {
            0x2C => {
                frames += 1;
                if frames > 1 {
                    return true;
                }
                let Some(&f) = b.get(i + 9) else { return false };
                i += 10 + if f & 0x80 != 0 { 3 * (2usize << (f & 7)) } else { 0 };
                i += 1; // LZW minimum code size
                match skip_blocks(i) {
                    Some(n) => i = n,
                    None => return false,
                }
            }
            0x21 => match skip_blocks(i + 2) {
                Some(n) => i = n,
                None => return false,
            },
            _ => return false,
        }
    }
    false
}

/// An animated WebP (the `VP8X` animation flag).
fn webp_animated(b: &[u8]) -> bool { b.get(12..16) == Some(b"VP8X") && b.get(20).is_some_and(|f| f & 0x02 != 0) }

/// The default (edge, pixels) limits of an input image; models that make images get [`super::image_limits`]'s larger ones.
pub const DEFAULT_LIMITS: (u32, u64) = (MAX_INPUT_IMAGE_EDGE, MAX_INPUT_IMAGE_PIXELS);

/// Inside every model input limit.
pub fn within_limits(width: u32, height: u32, bytes: usize) -> bool { within(width, height, bytes, DEFAULT_LIMITS) }

/// Inside the (edge, pixels) limits and the byte limit.
pub fn within(width: u32, height: u32, bytes: usize, (edge, pixels): (u32, u64)) -> bool {
    width > 0 && height > 0 && width <= edge && height <= edge && width as u64 * height as u64 <= pixels && bytes <= MAX_INPUT_IMAGE_BYTES
}

/// The largest size with the same shape inside the edge and pixel limits (and never larger than the image).
pub fn fit(width: u32, height: u32) -> (u32, u32) { fit_scaled(width, height, 1.0, DEFAULT_LIMITS) }

/// [`fit`] inside other (edge, pixels) limits.
pub fn fit_within(width: u32, height: u32, limits: (u32, u64)) -> (u32, u32) { fit_scaled(width, height, 1.0, limits) }

fn fit_scaled(width: u32, height: u32, extra: f64, (edge, pixels): (u32, u64)) -> (u32, u32) {
    let (w, h) = (width.max(1) as f64, height.max(1) as f64);
    let s = (edge as f64 / w.max(h)).min((pixels as f64 / (w * h)).sqrt()).min(1.0) * extra;
    // The epsilon keeps an edge-limited side at the limit exactly (1568/3000*3000 is 1567.999… in floating point).
    let mut tw = ((w * s + 1e-6).floor() as u32).max(1);
    let mut th = ((h * s + 1e-6).floor() as u32).max(1);
    while tw as u64 * th as u64 > pixels {
        // Floating point at the edge of the limit.
        if tw >= th { tw -= 1 } else { th -= 1 }
    }
    (tw.min(width.max(1)), th.min(height.max(1)))
}

fn not_an_image(shown: &str, head: &[u8]) -> PerceiveError {
    let svg = shown.to_ascii_lowercase().ends_with(".svg") || String::from_utf8_lossy(&head[..head.len().min(512)]).contains("<svg");
    if svg {
        return PerceiveError::Input(format!("{shown} is an SVG drawing, which is text: read it as text, or turn it into a PNG first"));
    }
    match mlc_policy::media::sniff_input(head) {
        Ok(s) => PerceiveError::Input(format!("{shown} is {}, not an image", s.mime)),
        Err(_) => PerceiveError::Input(format!("{shown} is not an image Malachite can read (PNG, JPEG, GIF, WebP, HEIC, AVIF, TIFF, BMP or ICO); the file name is not trusted")),
    }
}

/// Make `bytes` (an image named `name`, for messages) fit for a model: unchanged when it is a PNG or JPEG inside the
/// limits, else converted and shrunk by `sips` (see the module documentation).
pub async fn prepare_image(run: &Runner, bytes: Vec<u8>, name: &str) -> Result<PreparedImage, PerceiveError> {
    prepare_image_within(run, bytes, name, DEFAULT_LIMITS).await
}

/// [`prepare_image`] for a model with other (edge, pixels) limits (a model that makes images takes larger ones).
pub async fn prepare_image_within(run: &Runner, bytes: Vec<u8>, name: &str, limits: (u32, u64)) -> Result<PreparedImage, PerceiveError> {
    let shown = att::clean_name(name, "the image");
    if bytes.is_empty() {
        return Err(PerceiveError::Input(format!("{shown} is empty")));
    }
    if bytes.len() > MAX_IMAGE_INPUT_BYTES {
        return Err(PerceiveError::Input(format!(
            "{shown} is {}; Malachite prepares images up to {}. Make it smaller first (convert_media with resize)",
            att::human_size(bytes.len() as u64),
            att::human_size(MAX_IMAGE_INPUT_BYTES as u64)
        )));
    }
    let head = &bytes[..bytes.len().min(4096)];
    let Some(src) = sniff(head) else { return Err(not_an_image(&shown, head)) };
    let known = dims(&bytes);
    if let Some((w, h)) = known
        && matches!(src, Src::Png | Src::Jpeg)
        && within(w, h, bytes.len(), limits)
    {
        let mime = if src == Src::Png { "image/png" } else { "image/jpeg" };
        return Ok(PreparedImage { mime: mime.into(), data: bytes, width: w, height: h, note: None });
    }

    let dir = run.scratch()?;
    let input = dir.write(&format!("in.{}", src.ext()), &bytes).await?;
    let (w, h) = match known {
        Some(d) => d,
        None => sips_dims(run, &dir, &input, &shown).await?,
    };
    if w == 0 || h == 0 {
        return Err(PerceiveError::Input(format!("{shown} has no pixels")));
    }
    if w as u64 * h as u64 > MAX_IMAGE_DECODE_PIXELS {
        return Err(PerceiveError::Input(format!("{shown} is {w}×{h} pixels, too large to prepare. Make it smaller first (convert_media with resize)")));
    }
    // Lossless first unless it is a photo (a badly compressed screenshot shrinks a lot as a fresh PNG); then JPEG.
    let mut tries: Vec<(bool, u8, f64)> = Vec::new(); // (png, jpeg quality, extra scale)
    if !src.photo() {
        tries.push((true, 0, 1.0));
    }
    tries.extend([(false, 85, 1.0), (false, 70, 0.75), (false, 60, 0.5)]);
    let mut last_size = 0usize;
    for (png, quality, extra) in tries {
        let (tw, th) = fit_scaled(w, h, extra, limits);
        let out_name = if png { "out.png" } else { "out.jpg" };
        let mut args: Vec<String> = vec!["-s".into(), "format".into(), if png { "png" } else { "jpeg" }.into()];
        if !png {
            args.extend(["-s".into(), "formatOptions".into(), quality.to_string()]);
        }
        if (tw, th) != (w, h) {
            // `-z` takes height then width, exactly (`-Z` would enlarge a small image).
            args.extend(["-z".into(), th.to_string(), tw.to_string()]);
        }
        args.extend([input.to_string_lossy().into_owned(), "--out".into(), dir.file(out_name).to_string_lossy().into_owned()]);
        run.run("sips", Path::new(SIPS), &args, &dir).await?;
        let data = dir.read("sips", out_name, MAX_IMAGE_INPUT_BYTES as u64).await?;
        let want = if png { "image/png" } else { "image/jpeg" };
        if att::sniff_mime(&data[..data.len().min(64)]) != Some(want) {
            return Err(PerceiveError::Failed { tool: "sips", message: format!("it did not write a valid {} file", if png { "PNG" } else { "JPEG" }) });
        }
        let Some((ow, oh)) = dims(&data) else {
            return Err(PerceiveError::Failed { tool: "sips", message: "its output has no readable size".into() });
        };
        if within(ow, oh, data.len(), limits) {
            return Ok(PreparedImage { mime: want.into(), width: ow, height: oh, note: Some(note(src, &bytes, png, (w, h), (ow, oh))), data });
        }
        last_size = data.len();
        let _ = tokio::fs::remove_file(dir.file(out_name)).await;
    }
    Err(PerceiveError::Failed {
        tool: "sips",
        message: format!("{shown} is still {} after shrinking, over the {} limit", mb(last_size), mb(MAX_INPUT_IMAGE_BYTES)),
    })
}

/// "converted from GIF (first frame of an animation), resized from 4000×3000 to 1237×928".
fn note(src: Src, bytes: &[u8], png: bool, from: (u32, u32), to: (u32, u32)) -> String {
    let mut parts: Vec<String> = Vec::new();
    match src {
        Src::Png | Src::Jpeg => {
            if png != (src == Src::Png) {
                parts.push(format!("converted from {} to {}", src.label(), if png { "PNG" } else { "JPEG" }));
            }
        }
        _ => {
            let anim = (src == Src::Gif && gif_animated(bytes)) || (matches!(src, Src::Webp | Src::WebpPhoto) && webp_animated(bytes));
            parts.push(format!("converted from {}{}", src.label(), if anim { " (first frame of an animation)" } else { "" }));
        }
    }
    if from != to {
        parts.push(format!("resized from {}×{} to {}×{}", from.0, from.1, to.0, to.1));
    } else if parts.is_empty() {
        parts.push(format!("re-encoded as {} to fit {}", if png { "PNG" } else { "JPEG" }, mb(MAX_INPUT_IMAGE_BYTES)));
    }
    parts.join(", ")
}

/// `3.75 MB` (decimal, as the limits are stated).
fn mb(bytes: usize) -> String {
    let v = format!("{:.2}", bytes as f64 / 1_000_000.0);
    format!("{} MB", v.trim_end_matches('0').trim_end_matches('.'))
}

/// Ask sips for the size of a format whose header Malachite does not read (HEIC, AVIF, TIFF, ICO).
async fn sips_dims(run: &Runner, dir: &super::Scratch, input: &Path, shown: &str) -> Result<(u32, u32), PerceiveError> {
    let args: Vec<String> = vec!["-g".into(), "pixelWidth".into(), "-g".into(), "pixelHeight".into(), input.to_string_lossy().into_owned()];
    let ran = run.run("sips", Path::new(SIPS), &args, dir).await?;
    let value = |key: &str| -> Option<u32> {
        ran.stdout.lines().find_map(|l| l.trim().strip_prefix(key).and_then(|v| v.trim().parse().ok()))
    };
    match (value("pixelWidth:"), value("pixelHeight:")) {
        (Some(w), Some(h)) => Ok((w, h)),
        _ => Err(PerceiveError::Input(format!("{shown} could not be read as an image (sips found no size)"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_fit_every_limit_and_never_grow() {
        for (w, h) in [(4000, 3000), (1568, 1568), (100, 50), (30000, 10), (10, 30000), (1, 1), (1919, 1080), (1072, 1072), (1073, 1073)] {
            let (tw, th) = fit(w, h);
            assert!(tw <= w && th <= h, "{w}x{h} -> {tw}x{th}");
            assert!(tw <= MAX_INPUT_IMAGE_EDGE && th <= MAX_INPUT_IMAGE_EDGE, "{w}x{h} -> {tw}x{th}");
            assert!(tw as u64 * th as u64 <= MAX_INPUT_IMAGE_PIXELS, "{w}x{h} -> {tw}x{th}");
            assert!(tw >= 1 && th >= 1);
        }
        assert_eq!(fit(100, 50), (100, 50));
        // A 4:3 photo is held by the pixel limit, not the edge.
        let (tw, th) = fit(4000, 3000);
        assert!(tw < 1568 && tw as u64 * th as u64 > 1_100_000, "{tw}x{th}");
        // A wide strip is held by the edge, exactly.
        assert_eq!(fit(30000, 10).0, 1568);
        assert_eq!(fit(3000, 40), (1568, 20));
        // A model that makes images takes the 1888x1248 character sheet as it is, and more pixels of a big one.
        let media = mlc_protocol::media::input_image_limits(true);
        assert!(within(1888, 1248, 1_000_000, media) && !within_limits(1888, 1248, 1_000_000));
        assert_eq!(fit_within(1888, 1248, media), (1888, 1248));
        assert_eq!(fit_within(4000, 3000, media), (2048, 1536), "held by the edge");
        let (tw, th) = fit_within(3000, 3000, media);
        assert!(tw == th && tw < 2048 && tw as u64 * th as u64 <= 4_000_000 && tw as u64 * th as u64 > 3_900_000, "held by the pixels: {tw}x{th}");
        assert_eq!(fit_within(30000, 10, media).0, 2048);
        assert_eq!(mb(3_750_000), "3.75 MB");
        assert_eq!(mb(4_000_000), "4 MB");
    }

    #[test]
    fn headers_give_the_size() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend(640u32.to_be_bytes());
        png.extend(480u32.to_be_bytes());
        assert_eq!(dims(&png), Some((640, 480)));
        // JPEG: SOI, an APP1 block, then SOF0 (length, precision, height, width).
        let mut jpg = vec![0xFF, 0xD8, 0xFF, 0xE1, 0x00, 0x04, 0xAA, 0xBB, 0xFF, 0xC0, 0x00, 0x11, 0x08];
        jpg.extend(300u16.to_be_bytes());
        jpg.extend(200u16.to_be_bytes());
        assert_eq!(dims(&jpg), Some((200, 300)));
        let gif = b"GIF89a\x20\x03\x58\x02\x00\x00\x00";
        assert_eq!(dims(gif), Some((800, 600)));
        let mut bmp = b"BM".to_vec();
        bmp.resize(18, 0);
        bmp.extend(120i32.to_le_bytes());
        bmp.extend((-80i32).to_le_bytes());
        assert_eq!(dims(&bmp), Some((120, 80)));
        let mut vp8x = b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0\x10\0\0\0".to_vec();
        vp8x.extend([0x1F, 0x03, 0x00, 0x57, 0x02, 0x00]); // 800 x 600 (minus one, 24-bit)
        assert_eq!(dims(&vp8x), Some((800, 600)));
        assert_eq!(sniff(&vp8x), Some(Src::Webp), "the alpha flag keeps it lossless");
        assert_eq!(dims(b"\xFF\xD8\xFF"), None);
        assert_eq!(dims(b"hello"), None);
    }

    #[test]
    fn an_animated_gif_is_told_apart() {
        // Header, no global table, then one or two 1x1 frames with a one-byte data block.
        let frame: &[u8] = &[0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0x00, 0x02, 0x01, 0x44, 0x00];
        let mut one = b"GIF89a\x01\x00\x01\x00\x00\x00\x00".to_vec();
        one.extend([0x21, 0xF9, 0x04, 0, 0, 0, 0, 0x00]);
        one.extend(frame);
        let mut two = one.clone();
        two.extend(frame);
        one.push(0x3B);
        two.push(0x3B);
        assert!(!gif_animated(&one));
        assert!(gif_animated(&two));
    }
}
