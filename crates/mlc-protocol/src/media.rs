//! Media out: images, audio, video and other files that agents put into the chat (docs/specs/skills.md; capability
//! `media.v1`).
//!
//! Generated or converted media travels as the existing `Part::Attachment` (`crate::attachment`), stored
//! content-addressed by the daemon. [`AttachmentKind`](crate::AttachmentKind) is unchanged (audio and video stay
//! `Binary`, so older peers keep working); what a client draws is decided by [`classify`] from mime and name.
//! This module also holds the syntax of the two media tools and the pure rules both sides share: which converter may
//! do which conversion, in which order, and how raw PCM becomes a WAV file.

use serde::{Deserialize, Serialize};

/// What the chat draws for a file. The UI switches on this, never on `AttachmentKind` alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaClass {
    /// Inline image with a lightbox.
    Image,
    /// Player bar: play, stop, duration, open.
    Audio,
    /// Poster frame, duration, open in the system player.
    Video,
    Pdf,
    Markdown,
    Csv,
    Json,
    /// Source code (highlighted preview).
    Code,
    /// Plain text.
    Text,
    /// zip, tar, gz, 7z …: a file card with size and mime.
    Archive,
    /// Office and similar documents: a file card.
    Document,
    /// Never rendered.
    Html,
    Other,
}

impl MediaClass {
    pub fn label(self) -> &'static str {
        match self {
            MediaClass::Image => "Image",
            MediaClass::Audio => "Audio",
            MediaClass::Video => "Video",
            MediaClass::Pdf => "PDF",
            MediaClass::Markdown => "Markdown",
            MediaClass::Csv => "CSV",
            MediaClass::Json => "JSON",
            MediaClass::Code => "Code",
            MediaClass::Text => "Text",
            MediaClass::Archive => "Archive",
            MediaClass::Document => "Document",
            MediaClass::Html => "Web page (download only)",
            MediaClass::Other => "File",
        }
    }
    /// Does the chat show content inline (a preview) rather than a card?
    pub fn previews_inline(self) -> bool {
        matches!(self, MediaClass::Image | MediaClass::Pdf | MediaClass::Markdown | MediaClass::Csv | MediaClass::Json | MediaClass::Code | MediaClass::Text)
    }
}

fn ext_of(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name).to_ascii_lowercase();
    match base.rsplit_once('.') {
        Some((stem, e)) if !stem.is_empty() => e.to_string(),
        _ => String::new(),
    }
}

/// Classify by mime first, then by extension.
pub fn classify(mime: &str, name: &str) -> MediaClass {
    let m = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    let e = ext_of(name);
    if m == "text/html" || m == "application/xhtml+xml" || matches!(e.as_str(), "html" | "htm" | "xhtml" | "mhtml") {
        return MediaClass::Html;
    }
    if m.starts_with("image/") {
        return MediaClass::Image;
    }
    if m.starts_with("audio/") {
        return MediaClass::Audio;
    }
    if m.starts_with("video/") {
        return MediaClass::Video;
    }
    match m.as_str() {
        "application/pdf" => return MediaClass::Pdf,
        "text/markdown" => return MediaClass::Markdown,
        "text/csv" | "text/tab-separated-values" => return MediaClass::Csv,
        "application/json" | "application/x-ndjson" => return MediaClass::Json,
        "application/zip" | "application/gzip" | "application/x-gzip" | "application/x-tar" | "application/x-7z-compressed" | "application/x-bzip2" | "application/x-xz" | "application/vnd.rar" => {
            return MediaClass::Archive
        }
        _ => {}
    }
    match e.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "tif" | "tiff" | "ico" | "svg" | "heic" | "avif" => MediaClass::Image,
        "mp3" | "wav" | "ogg" | "oga" | "opus" | "flac" | "m4a" | "aac" | "aif" | "aiff" | "caf" => MediaClass::Audio,
        "mp4" | "mov" | "m4v" | "webm" | "mkv" | "avi" => MediaClass::Video,
        "pdf" => MediaClass::Pdf,
        "md" | "markdown" => MediaClass::Markdown,
        "csv" | "tsv" => MediaClass::Csv,
        "json" | "jsonl" | "ndjson" => MediaClass::Json,
        "zip" | "gz" | "tgz" | "tar" | "bz2" | "xz" | "7z" | "rar" => MediaClass::Archive,
        "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "odp" | "rtf" | "pages" | "numbers" | "key" | "epub" => MediaClass::Document,
        "rs" | "py" | "js" | "mjs" | "ts" | "tsx" | "jsx" | "go" | "c" | "h" | "cc" | "cpp" | "hpp" | "swift" | "java" | "kt" | "rb" | "php" | "cs" | "sh" | "bash" | "zsh" | "sql" | "css" | "lua"
        | "toml" | "yaml" | "yml" | "xml" | "kdl" | "diff" | "patch" => MediaClass::Code,
        "txt" | "log" | "ini" | "cfg" | "conf" | "env" => MediaClass::Text,
        _ if m.starts_with("text/") => MediaClass::Text,
        _ => MediaClass::Other,
    }
}

/// Mime from the first bytes of audio, video and archive files (what `attachment::sniff_mime` does not know).
/// `None` when not recognized: fall back to `attachment::sniff_mime`, then to the name.
pub fn sniff_media(head: &[u8]) -> Option<&'static str> {
    let starts = |p: &[u8]| head.starts_with(p);
    let at = |o: usize, p: &[u8]| head.len() >= o + p.len() && &head[o..o + p.len()] == p;
    if starts(b"ID3") || (head.len() >= 2 && head[0] == 0xFF && head[1] & 0xE0 == 0xE0 && head[1] & 0x06 != 0x00 && head[1] & 0x18 != 0x08) {
        return Some("audio/mpeg");
    }
    if starts(b"RIFF") && at(8, b"WAVE") {
        return Some("audio/wav");
    }
    if starts(b"OggS") {
        return Some("audio/ogg");
    }
    if starts(b"fLaC") {
        return Some("audio/flac");
    }
    if starts(b"FORM") && (at(8, b"AIFF") || at(8, b"AIFC")) {
        return Some("audio/aiff");
    }
    if starts(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Some("video/webm");
    }
    if at(4, b"ftyp") {
        return Some(if at(8, b"M4A ") || at(8, b"M4B ") { "audio/mp4" } else if at(8, b"qt  ") { "video/quicktime" } else { "video/mp4" });
    }
    if starts(b"RIFF") && at(8, b"AVI ") {
        return Some("video/x-msvideo");
    }
    if starts(b"PK\x03\x04") || starts(b"PK\x05\x06") {
        return Some("application/zip");
    }
    if starts(&[0x1F, 0x8B]) {
        return Some("application/gzip");
    }
    if starts(b"7z\xBC\xAF\x27\x1C") {
        return Some("application/x-7z-compressed");
    }
    if head.len() >= 262 && at(257, b"ustar") {
        return Some("application/x-tar");
    }
    None
}

/// A file extension (no dot) for a mime, for naming generated media.
pub fn extension_for_mime(mime: &str) -> Option<&'static str> {
    Some(match mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/bmp" => "bmp",
        "image/tiff" => "tiff",
        "image/heic" => "heic",
        "image/svg+xml" => "svg",
        "audio/mpeg" => "mp3",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/ogg" => "ogg",
        "audio/flac" => "flac",
        "audio/mp4" => "m4a",
        "audio/aiff" => "aiff",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/quicktime" => "mov",
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        "application/json" => "json",
        "text/plain" => "txt",
        "text/markdown" => "md",
        "text/csv" => "csv",
        _ => return None,
    })
}

// ─────────────────────────────── limits and tools ────────────────────────────

/// Whatever `attachments.max_bytes` says (default 25 MiB) applies; this is the ceiling no setting can lift.
pub const HARD_MAX_BYTES: u64 = 200 * 1024 * 1024;
/// Provider output: most media items one reply may carry and the size of each (bytes).
pub const MAX_ITEMS_PER_REPLY: usize = 8;
pub const MAX_ITEM_BYTES: usize = 20 * 1024 * 1024;
/// `send_media` caption length.
pub const CAPTION_MAX: usize = 500;

/// `send_media`: put a file of the agent's working copy into the chat.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendMediaInput {
    /// Working-copy-relative (or absolute inside it). Symlinks that leave the working copy and secret locations are refused.
    pub path: String,
    /// Shown above the file (markdown, at most [`CAPTION_MAX`] characters).
    #[serde(default)]
    pub caption: Option<String>,
    /// File name to show (default: the file's name).
    #[serde(default)]
    pub name: Option<String>,
}

/// `convert_media`: convert a file with ImageMagick, sips or ffmpeg (whichever exists, see [`engine_order`]).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConvertInput {
    pub input: String,
    /// Where the result goes (working-copy-relative, no `..`). The extension picks the format.
    pub output: String,
    /// Images: `800x600` (fit inside), `800x` (width), `x600` (height) or `50%`. Video: the same, scaled.
    #[serde(default)]
    pub resize: Option<String>,
    /// 1 to 100 for lossy image formats and audio/video encoders.
    #[serde(default)]
    pub quality: Option<u8>,
    /// Video to image: seconds into the video of the frame (a poster), default 1.
    #[serde(default)]
    pub at_seconds: Option<f64>,
    /// Audio/video: seconds to keep from the start (at most 3600).
    #[serde(default)]
    pub max_seconds: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaEngine {
    Magick,
    Sips,
    Ffmpeg,
}

impl MediaEngine {
    pub fn label(self) -> &'static str {
        match self {
            MediaEngine::Magick => "ImageMagick",
            MediaEngine::Sips => "sips",
            MediaEngine::Ffmpeg => "ffmpeg",
        }
    }
}

/// A converter found on this machine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaTool {
    pub engine: MediaEngine,
    /// Absolute path of the binary (`magick`, `sips`, `ffmpeg`).
    pub path: String,
    #[serde(default)]
    pub version: Option<String>,
}

/// What `Request::MediaTools` answers: which converters are installed. Detected at run time (search order:
/// `/opt/homebrew/bin`, `/usr/local/bin`, `/usr/bin`, then PATH); nothing is assumed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MediaTools {
    pub tools: Vec<MediaTool>,
}

impl MediaTools {
    pub fn find(&self, e: MediaEngine) -> Option<&MediaTool> { self.tools.iter().find(|t| t.engine == e) }
    /// One line for the tool's error text and the settings page.
    pub fn summary(&self) -> String {
        let mut have: Vec<&str> = self.tools.iter().map(|t| t.engine.label()).collect();
        have.sort();
        if have.is_empty() { "no converters found (install ImageMagick or ffmpeg with Homebrew)".into() } else { format!("available: {}", have.join(", ")) }
    }
}

pub const IMAGE_OUT: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff", "heic", "ico"];
pub const AUDIO_OUT: &[&str] = &["wav", "mp3", "ogg", "opus", "flac", "m4a", "aac", "aiff"];
pub const VIDEO_OUT: &[&str] = &["mp4", "mov", "webm", "mkv", "gif"];
/// Formats `sips` can write (it cannot write webp).
const SIPS_OUT: &[&str] = &["png", "jpg", "jpeg", "gif", "bmp", "tif", "tiff", "heic", "ico"];
/// Formats `ffmpeg` can write for a still image.
const FFMPEG_IMAGE_OUT: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff"];

/// Which engines may do `input -> output`, best first. Empty: the pair is not supported by any engine.
///
/// * image to image: ImageMagick, then sips (when it can write the format), then ffmpeg.
/// * video to image (a poster frame): ffmpeg only.
/// * audio to audio, video to video or audio, anything with audio: ffmpeg only.
///
/// The caller keeps only the engines that are installed ([`MediaTools::find`]) and reports a missing one by name.
pub fn engine_order(input_name: &str, output_name: &str) -> Vec<MediaEngine> {
    let i = ext_of(input_name);
    let o = ext_of(output_name);
    let ci = classify("", input_name);
    let out_image = IMAGE_OUT.contains(&o.as_str());
    let out_audio = AUDIO_OUT.contains(&o.as_str());
    let out_video = VIDEO_OUT.contains(&o.as_str()) && o != "gif";
    let mut v = Vec::new();
    match ci {
        // SVG input is refused (it can reference other files); no engine is offered for it.
        MediaClass::Image if i != "svg" && out_image => {
            v.push(MediaEngine::Magick);
            if SIPS_OUT.contains(&o.as_str()) {
                v.push(MediaEngine::Sips);
            }
            if FFMPEG_IMAGE_OUT.contains(&o.as_str()) {
                v.push(MediaEngine::Ffmpeg);
            }
        }
        MediaClass::Video if out_image || o == "gif" || out_video || out_audio => v.push(MediaEngine::Ffmpeg),
        MediaClass::Audio if out_audio => v.push(MediaEngine::Ffmpeg),
        _ => {}
    }
    v
}

impl ConvertInput {
    /// Syntax checks that need no file system: paths are relative and clean, the extensions are known, the numbers
    /// are in range, `resize` is one of the four shapes. Returns the cleaned input. (The planner still resolves
    /// symlinks and refuses outputs outside the working copy.)
    pub fn validate(&self) -> Result<ConvertInput, String> {
        let input = crate::skills::clean_rel_path(&self.input).map_err(|e| format!("input: {e}"))?;
        let output = crate::skills::clean_rel_path(&self.output).map_err(|e| format!("output: {e}"))?;
        if input.is_empty() || output.is_empty() {
            return Err("give an input and an output path".into());
        }
        if input.starts_with('-') || output.starts_with('-') || input.contains(':') || output.contains(':') || input.contains('@') || output.contains('@') {
            return Err("paths may not start with `-` or contain `:` or `@` (these are converter options and coders)".into());
        }
        if input == output {
            return Err("the output must be a different file than the input".into());
        }
        let oe = ext_of(&output);
        if !(IMAGE_OUT.contains(&oe.as_str()) || AUDIO_OUT.contains(&oe.as_str()) || VIDEO_OUT.contains(&oe.as_str())) {
            return Err(format!("`.{oe}` is not an output format (images: {}; audio: {}; video: {})", IMAGE_OUT.join(" "), AUDIO_OUT.join(" "), VIDEO_OUT.join(" ")));
        }
        if let Some(r) = &self.resize {
            let ok = match r.strip_suffix('%') {
                Some(n) => n.parse::<u32>().is_ok_and(|n| (1..=1000).contains(&n)),
                None => match r.split_once('x') {
                    Some((w, h)) => {
                        let dim = |s: &str| s.is_empty() || s.parse::<u32>().is_ok_and(|n| (1..=16_384).contains(&n));
                        dim(w) && dim(h) && !(w.is_empty() && h.is_empty())
                    }
                    None => false,
                },
            };
            if !ok {
                return Err("resize is `800x600`, `800x`, `x600` or `50%` (sizes 1 to 16384)".into());
            }
        }
        if self.quality.is_some_and(|q| !(1..=100).contains(&q)) {
            return Err("quality is 1 to 100".into());
        }
        for (name, v, max) in [("at_seconds", self.at_seconds, 86_400.0), ("max_seconds", self.max_seconds, 3600.0)] {
            if v.is_some_and(|x| !x.is_finite() || x < 0.0 || x > max) {
                return Err(format!("{name} is 0 to {max}"));
            }
        }
        Ok(ConvertInput { input, output, ..self.clone() })
    }
}

// ───────────────────────────── raw audio from models ─────────────────────────

/// Wrap raw little-endian signed 16-bit PCM in a WAV container (some chat models stream `pcm16` with no header:
/// OpenAI-style audio is 24000 Hz mono). The result sniffs as `audio/wav`.
pub fn pcm16_to_wav(pcm: &[u8], sample_rate: u32, channels: u16) -> Vec<u8> {
    let data_len = pcm.len() as u32 - (pcm.len() as u32 % 2);
    let block = channels as u32 * 2;
    let mut w = Vec::with_capacity(44 + data_len as usize);
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + data_len).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&channels.to_le_bytes());
    w.extend_from_slice(&sample_rate.to_le_bytes());
    w.extend_from_slice(&(sample_rate * block).to_le_bytes());
    w.extend_from_slice(&(block as u16).to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&data_len.to_le_bytes());
    w.extend_from_slice(&pcm[..data_len as usize]);
    w
}

/// Output modalities a model must declare before a provider may ask it for that kind (`modalities` in the request).
/// A text-only model rejects the field with a 404, so `text` is the only default.
pub fn wants_modality(output_modalities: &[String], kind: &str) -> bool { output_modalities.iter().any(|m| m.eq_ignore_ascii_case(kind)) }

// ──────────────────────── media in (docs/specs/capabilities.md §5) ────────────────────────

/// Longest edge of an image sent to a model (larger ones are scaled down first).
pub const MAX_INPUT_IMAGE_EDGE: u32 = 1568;
/// Most pixels of an image sent to a model (about 1,600 tokens).
pub const MAX_INPUT_IMAGE_PIXELS: u64 = 1_150_000;
/// Largest image sent to a model, in bytes (Anthropic's 5 MB limit after base64).
pub const MAX_INPUT_IMAGE_BYTES: usize = 3_750_000;
/// Most media items in one request.
pub const MAX_INPUT_MEDIA_PER_REQUEST: usize = 8;
/// Most media bytes in one request (before base64).
pub const MAX_INPUT_MEDIA_BYTES_PER_REQUEST: usize = 12 * 1024 * 1024;
/// Longest PDF a model reads natively, in pages; longer ones go through text extraction.
pub const MAX_NATIVE_PDF_PAGES: u32 = 100;
/// Largest PDF a model reads natively, in bytes.
pub const MAX_NATIVE_PDF_BYTES: usize = 20 * 1024 * 1024;
/// Longest audio a model hears or a helper transcribes, in seconds.
pub const MAX_AUDIO_SECONDS: u32 = 420;
/// Extracted text up to this many characters goes inline into the answer; longer text is paged.
pub const PDF_TEXT_INLINE_CHARS: usize = 30_000;
/// Longest edge of an image sent to a model that makes images (it edits what it is given, so it gets more detail).
pub const MAX_INPUT_IMAGE_EDGE_MEDIA: u32 = 2048;
/// Most pixels of an image sent to a model that makes images.
pub const MAX_INPUT_IMAGE_PIXELS_MEDIA: u64 = 4_000_000;

/// The (edge, pixels) limits of an input image for a model; `makes_media`: the model outputs images.
pub fn input_image_limits(makes_media: bool) -> (u32, u64) {
    if makes_media { (MAX_INPUT_IMAGE_EDGE_MEDIA, MAX_INPUT_IMAGE_PIXELS_MEDIA) } else { (MAX_INPUT_IMAGE_EDGE, MAX_INPUT_IMAGE_PIXELS) }
}

// ──────────────────────── background removal (`remove_background`, capability `media.cutout`) ────────────────────────

/// Largest image `remove_background` takes, in pixels.
pub const CUTOUT_MAX_PIXELS: u64 = 100_000_000;
/// Smallest region side `remove_background` works on, in pixels.
pub const CUTOUT_MIN_REGION: u32 = 16;

/// A rectangle of an image in pixels, origin top left (EXIF orientation applied).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// `remove_background`: cut the subjects of an image out onto transparency (Apple Vision, run by the daemon).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveBackgroundInput {
    /// Working-copy path of the image.
    pub input: String,
    /// Where the PNG goes (working-copy-relative, ends in `.png`). May overwrite; the VCS keeps the old one.
    pub output: String,
    /// `all` (default), `largest`, `each` (one file per subject) or subject numbers like `1,3` (reading order).
    #[serde(default)]
    pub subjects: Option<String>,
    /// Cut the output down to what it keeps (default false: the input's size).
    #[serde(default)]
    pub crop: Option<bool>,
    /// Work only on this part of the image (a panel of a sheet).
    #[serde(default)]
    pub region: Option<Region>,
}

/// Which subjects a cutout keeps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubjectPick {
    All,
    Largest,
    Each,
    /// Subject numbers, from 1, in the order given, without repeats.
    Numbers(Vec<u32>),
}

impl SubjectPick {
    /// `all`, `largest`, `each` or comma-separated numbers from 1.
    pub fn parse(s: &str) -> Result<SubjectPick, String> {
        let t = s.trim();
        match t.to_ascii_lowercase().as_str() {
            "" | "all" => return Ok(SubjectPick::All),
            "largest" => return Ok(SubjectPick::Largest),
            "each" => return Ok(SubjectPick::Each),
            _ => {}
        }
        let mut out = Vec::new();
        for part in t.split(',') {
            let n: u32 = part.trim().parse().ok().filter(|n| *n >= 1).ok_or_else(|| {
                format!("subjects must be all, largest, each or numbers like 1,3 (got \"{}\").", t.chars().take(40).collect::<String>())
            })?;
            if !out.contains(&n) {
                out.push(n);
            }
        }
        Ok(SubjectPick::Numbers(out))
    }
    /// The form the cutout script takes (`all`, `largest`, `each`, `1,3`).
    pub fn arg(&self) -> String {
        match self {
            SubjectPick::All => "all".into(),
            SubjectPick::Largest => "largest".into(),
            SubjectPick::Each => "each".into(),
            SubjectPick::Numbers(v) => v.iter().map(u32::to_string).collect::<Vec<_>>().join(","),
        }
    }
}

impl RemoveBackgroundInput {
    /// Checks what can be checked without the files. Answers in words for the agent.
    pub fn validate(&self) -> Result<SubjectPick, String> {
        let input = self.input.trim();
        let output = self.output.trim();
        if input.is_empty() {
            return Err("Give the image to cut out as input.".into());
        }
        if !output.to_ascii_lowercase().ends_with(".png") || output.len() <= 4 {
            return Err("output must be a .png file (only PNG keeps the transparency).".into());
        }
        if output == input && !input.to_ascii_lowercase().ends_with(".png") {
            return Err("output cannot replace an input that is not a PNG: give a new .png name.".into());
        }
        if let Some(r) = self.region {
            if r.w < CUTOUT_MIN_REGION || r.h < CUTOUT_MIN_REGION {
                return Err(format!("region must be at least {CUTOUT_MIN_REGION} x {CUTOUT_MIN_REGION} pixels."));
            }
        }
        SubjectPick::parse(self.subjects.as_deref().unwrap_or("all"))
    }
}

/// One subject Vision found, numbered in reading order (rows, then columns), from 1.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Subject {
    pub n: u32,
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    /// Its part of all subjects' area, 0 to 1.
    pub share: f32,
}

/// A PNG `remove_background` wrote.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CutFile {
    /// Working-copy-relative.
    pub path: String,
    /// The subject it holds; 0 for one combined output.
    pub subject: u32,
    /// What it holds, in pixels of the input.
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    /// Where its top-left corner sits in the input (non-zero when cropped or a region was given).
    pub offset_x: u32,
    pub offset_y: u32,
}

/// What `remove_background` did.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RemoveBackgroundReport {
    pub files: Vec<CutFile>,
    pub subjects: Vec<Subject>,
    /// The part of the input's pixels kept, 0 to 1.
    pub kept: f32,
    #[serde(default)]
    pub warnings: Vec<String>,
    /// The cut PNGs as chat attachments.
    #[serde(default)]
    pub attachments: Vec<crate::Attachment>,
}

/// What kind of input a file is for a model: what decides the native route or the helper.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputKind {
    /// A raster image (PNG, JPEG, GIF, WebP, HEIC, TIFF, …).
    Image,
    Pdf,
    Audio,
    /// Word, Excel, PowerPoint, OpenDocument, RTF, Pages, … (text through `textutil`).
    Office,
    /// Anything a model reads as text (source, Markdown, CSV, JSON, HTML, SVG).
    Text,
    /// Video, archives and unknown binaries.
    Other,
}

/// Classify a file for input, by mime first, then by name (see [`classify`]). SVG is text (its XML is what a model
/// can read); video is [`InputKind::Other`] (no model input route in this round).
pub fn input_kind(mime: &str, name: &str) -> InputKind {
    let m = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    let e = ext_of(name);
    if m == "image/svg+xml" || e == "svg" {
        return InputKind::Text;
    }
    let office_mime = m == "application/msword"
        || m == "application/rtf"
        || m == "text/rtf"
        || m.starts_with("application/vnd.openxmlformats-officedocument.")
        || m.starts_with("application/vnd.ms-")
        || m.starts_with("application/vnd.oasis.opendocument.")
        || m.starts_with("application/vnd.apple.");
    if office_mime {
        return InputKind::Office;
    }
    match classify(&m, name) {
        MediaClass::Image => InputKind::Image,
        MediaClass::Pdf => InputKind::Pdf,
        MediaClass::Audio => InputKind::Audio,
        MediaClass::Document => InputKind::Office,
        MediaClass::Markdown | MediaClass::Csv | MediaClass::Json | MediaClass::Code | MediaClass::Text | MediaClass::Html => InputKind::Text,
        MediaClass::Video | MediaClass::Archive | MediaClass::Other => InputKind::Other,
    }
}

/// Width and height of a PNG, JPEG, GIF or WebP from its first bytes (`None`: another format, or `head` is too
/// short). A JPEG's size can sit after large metadata: pass the first 64 KiB or the whole file.
pub fn image_dims(head: &[u8]) -> Option<(u32, u32)> {
    let u16le = |o: usize| head.get(o..o + 2).map(|b| u16::from_le_bytes([b[0], b[1]]) as u32);
    let u24le = |o: usize| head.get(o..o + 3).map(|b| u32::from_le_bytes([b[0], b[1], b[2], 0]));
    let u32be = |o: usize| head.get(o..o + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    let at = |o: usize, p: &[u8]| head.get(o..o + p.len()) == Some(p);
    let dims = if at(0, b"\x89PNG\r\n\x1a\n") && at(12, b"IHDR") {
        (u32be(16)?, u32be(20)?)
    } else if at(0, b"GIF87a") || at(0, b"GIF89a") {
        (u16le(6)?, u16le(8)?)
    } else if at(0, b"RIFF") && at(8, b"WEBP") {
        if at(12, b"VP8 ") && at(23, &[0x9D, 0x01, 0x2A]) {
            (u16le(26)? & 0x3FFF, u16le(28)? & 0x3FFF)
        } else if at(12, b"VP8L") && at(20, &[0x2F]) {
            let b = head.get(21..25)?;
            let bits = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            ((bits & 0x3FFF) + 1, ((bits >> 14) & 0x3FFF) + 1)
        } else if at(12, b"VP8X") {
            (u24le(24)? + 1, u24le(27)? + 1)
        } else {
            return None;
        }
    } else if at(0, &[0xFF, 0xD8]) {
        jpeg_dims(head)?
    } else {
        return None;
    };
    (dims.0 > 0 && dims.1 > 0).then_some(dims)
}

/// Walk the JPEG segments to the first start-of-frame marker.
fn jpeg_dims(b: &[u8]) -> Option<(u32, u32)> {
    let mut i = 2;
    loop {
        // Markers start with 0xFF; any number of 0xFF fill bytes may precede one.
        while *b.get(i)? != 0xFF {
            i += 1;
        }
        while *b.get(i)? == 0xFF {
            i += 1;
        }
        let marker = *b.get(i)?;
        i += 1;
        match marker {
            // Stand-alone markers: no length.
            0x01 | 0xD0..=0xD9 => continue,
            // Start of scan before any frame header: not a JPEG we can measure.
            0xDA => return None,
            // Start of frame (baseline, progressive, …; not DHT, JPG or DAC): length, precision, height, width.
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => {
                let seg = b.get(i..i + 7)?;
                let h = u16::from_be_bytes([seg[3], seg[4]]) as u32;
                let w = u16::from_be_bytes([seg[5], seg[6]]) as u32;
                return Some((w, h));
            }
            _ => {
                let len = u16::from_be_bytes([*b.get(i)?, *b.get(i + 1)?]) as usize;
                if len < 2 {
                    return None;
                }
                i += len;
            }
        }
    }
}

/// Estimated input tokens of one media item, for budgets and compaction (never its base64 length): an image is
/// `w*h/750` tokens up to 1,600 (1,600 when its size is unknown), a PDF 1,500 per page, audio 32 per second;
/// anything else or an unknown count is 1,600.
pub fn estimate_input_tokens(kind: InputKind, dims: Option<(u32, u32)>, pages: Option<u32>, seconds: Option<u32>) -> u32 {
    const FALLBACK: u32 = 1_600;
    match kind {
        InputKind::Image => match dims {
            Some((w, h)) => ((w as u64 * h as u64) / 750).clamp(1, FALLBACK as u64) as u32,
            None => FALLBACK,
        },
        InputKind::Pdf => pages.filter(|p| *p > 0).map_or(FALLBACK, |p| p.saturating_mul(1_500)),
        InputKind::Audio => seconds.filter(|s| *s > 0).map_or(FALLBACK, |s| s.saturating_mul(32)),
        InputKind::Office | InputKind::Text | InputKind::Other => FALLBACK,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification() {
        assert_eq!(classify("image/png", "a.png"), MediaClass::Image);
        assert_eq!(classify("application/octet-stream", "song.MP3"), MediaClass::Audio);
        assert_eq!(classify("video/mp4", "x"), MediaClass::Video);
        assert_eq!(classify("text/html", "x.txt"), MediaClass::Html, "html wins over the name");
        assert_eq!(classify("application/octet-stream", "page.html"), MediaClass::Html);
        assert_eq!(classify("application/pdf", "a"), MediaClass::Pdf);
        assert_eq!(classify("text/plain", "data.csv"), MediaClass::Csv);
        assert_eq!(classify("application/octet-stream", "a.zip"), MediaClass::Archive);
        assert_eq!(classify("application/octet-stream", "deck.pptx"), MediaClass::Document);
        assert_eq!(classify("text/plain", "main.rs"), MediaClass::Code);
        assert_eq!(classify("text/plain", "notes"), MediaClass::Text);
        assert_eq!(classify("application/octet-stream", "blob"), MediaClass::Other);
        assert_eq!(classify("audio/wav; codecs=1", "x"), MediaClass::Audio);
    }

    #[test]
    fn sniffing() {
        assert_eq!(sniff_media(b"ID3\x04\x00rest"), Some("audio/mpeg"));
        assert_eq!(sniff_media(&[0xFF, 0xFB, 0x90, 0x00]), Some("audio/mpeg"));
        assert_eq!(sniff_media(b"RIFF\x24\x00\x00\x00WAVEfmt "), Some("audio/wav"));
        assert_eq!(sniff_media(b"OggS\x00"), Some("audio/ogg"));
        assert_eq!(sniff_media(b"\x00\x00\x00\x18ftypmp42"), Some("video/mp4"));
        assert_eq!(sniff_media(b"\x00\x00\x00\x14ftypM4A "), Some("audio/mp4"));
        assert_eq!(sniff_media(b"\x00\x00\x00\x14ftypqt  "), Some("video/quicktime"));
        assert_eq!(sniff_media(&[0x1A, 0x45, 0xDF, 0xA3, 0]), Some("video/webm"));
        assert_eq!(sniff_media(b"PK\x03\x04"), Some("application/zip"));
        assert_eq!(sniff_media(b"\x89PNG\r\n\x1a\n"), None, "images are not this function's business");
        assert_eq!(sniff_media(b"hello"), None);
        assert_eq!(sniff_media(&[0xFF, 0xE1]), None, "layer bits 00 are reserved, not an MPEG frame");
    }

    #[test]
    fn engines() {
        use MediaEngine::*;
        assert_eq!(engine_order("a.heic", "b.png"), vec![Magick, Sips, Ffmpeg]);
        assert_eq!(engine_order("a.png", "b.webp"), vec![Magick, Ffmpeg], "sips cannot write webp");
        assert_eq!(engine_order("a.svg", "b.png"), Vec::<MediaEngine>::new(), "svg input is refused");
        assert_eq!(engine_order("a.mp4", "poster.png"), vec![Ffmpeg]);
        assert_eq!(engine_order("a.wav", "a.mp3"), vec![Ffmpeg]);
        assert_eq!(engine_order("a.wav", "a.png"), Vec::<MediaEngine>::new());
        assert_eq!(engine_order("a.png", "a.mp3"), Vec::<MediaEngine>::new());
        assert_eq!(engine_order("a.mov", "a.gif"), vec![Ffmpeg]);
    }

    fn conv(input: &str, output: &str) -> ConvertInput {
        ConvertInput { input: input.into(), output: output.into(), resize: None, quality: None, at_seconds: None, max_seconds: None }
    }

    #[test]
    fn convert_validation() {
        assert_eq!(conv("./in/a.png", "out//b.jpg").validate().unwrap().output, "out/b.jpg");
        for (i, o) in [("a.png", "msl:b.png"), ("a.png", "../b.png"), ("/a.png", "b.png"), ("a.png", "-b.png"), ("url:x.png", "b.png"), ("@list", "b.png"), ("a.png", "a.png"), ("a.png", "b.exe"), ("a.png", ""), ("a.png", "b.txt"), ("a.png", "https://x/b.png"), ("a.png", "ephemeral:b.png")] {
            assert!(conv(i, o).validate().is_err(), "{i} -> {o}");
        }
        let mut c = conv("a.png", "b.png");
        for ok in ["800x600", "800x", "x600", "50%"] {
            c.resize = Some(ok.into());
            assert!(c.validate().is_ok(), "{ok}");
        }
        for bad in ["x", "0x0", "99999x1", "0%", "-5%", "10x10!", "50", "1x1>"] {
            c.resize = Some(bad.into());
            assert!(c.validate().is_err(), "{bad}");
        }
        c.resize = None;
        c.quality = Some(0);
        assert!(c.validate().is_err());
        c.quality = Some(80);
        c.at_seconds = Some(f64::NAN);
        assert!(c.validate().is_err());
    }

    #[test]
    fn wav_wrapper_sniffs_as_wav() {
        let w = pcm16_to_wav(&[0, 0, 1, 0, 2], 24000, 1);
        assert_eq!(sniff_media(&w), Some("audio/wav"));
        assert_eq!(w.len(), 44 + 4, "an odd trailing byte is dropped");
        assert_eq!(u32::from_le_bytes(w[24..28].try_into().unwrap()), 24000);
        assert_eq!(u32::from_le_bytes(w[40..44].try_into().unwrap()), 4);
    }

    #[test]
    fn modalities_and_tools() {
        let m = vec!["text".to_string(), "Image".to_string()];
        assert!(wants_modality(&m, "image") && !wants_modality(&m, "audio"));
        let t = MediaTools { tools: vec![MediaTool { engine: MediaEngine::Sips, path: "/usr/bin/sips".into(), version: None }] };
        assert!(t.find(MediaEngine::Sips).is_some() && t.find(MediaEngine::Magick).is_none());
        assert!(t.summary().contains("sips"));
        assert!(MediaTools::default().summary().contains("no converters"));
    }
    #[test]
    fn input_kinds() {
        assert_eq!(input_kind("image/png", "a.png"), InputKind::Image);
        assert_eq!(input_kind("application/octet-stream", "scan.HEIC"), InputKind::Image);
        assert_eq!(input_kind("image/svg+xml", "logo.svg"), InputKind::Text, "SVG is read as text");
        assert_eq!(input_kind("application/pdf", "x"), InputKind::Pdf);
        assert_eq!(input_kind("", "talk.m4a"), InputKind::Audio);
        assert_eq!(input_kind("application/vnd.openxmlformats-officedocument.wordprocessingml.document", "x"), InputKind::Office);
        assert_eq!(input_kind("text/rtf", "notes"), InputKind::Office);
        assert_eq!(input_kind("", "deck.pptx"), InputKind::Office);
        assert_eq!(input_kind("text/plain", "a.rs"), InputKind::Text);
        assert_eq!(input_kind("text/html", "page.html"), InputKind::Text);
        assert_eq!(input_kind("video/mp4", "clip.mp4"), InputKind::Other);
        assert_eq!(input_kind("application/zip", "a.zip"), InputKind::Other);
    }

    #[test]
    fn image_dims_of_every_format() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend_from_slice(&640u32.to_be_bytes());
        png.extend_from_slice(&480u32.to_be_bytes());
        assert_eq!(image_dims(&png), Some((640, 480)));
        assert_eq!(image_dims(&png[..20]), None, "too short");
        assert_eq!(image_dims(b"GIF89a\x20\x03\x58\x02"), Some((800, 600)));
        // WebP lossy: frame tag, then 14-bit width and height.
        let mut vp8 = b"RIFF\0\0\0\0WEBPVP8 \0\0\0\0\0\0\0\x9d\x01\x2a".to_vec();
        vp8.extend_from_slice(&1024u16.to_le_bytes());
        vp8.extend_from_slice(&768u16.to_le_bytes());
        assert_eq!(image_dims(&vp8), Some((1024, 768)));
        // WebP lossless: 14 bits of width-1, 14 bits of height-1.
        let bits: u32 = (100 - 1) | ((50 - 1) << 14);
        let mut vp8l = b"RIFF\0\0\0\0WEBPVP8L\0\0\0\0\x2f".to_vec();
        vp8l.extend_from_slice(&bits.to_le_bytes());
        assert_eq!(image_dims(&vp8l), Some((100, 50)));
        // WebP extended: 24-bit canvas width-1 and height-1.
        let mut vp8x = b"RIFF\0\0\0\0WEBPVP8X\0\0\0\0\0\0\0\0".to_vec();
        vp8x.extend_from_slice(&[0xCF, 0x07, 0x00, 0x37, 0x04, 0x00]);
        assert_eq!(image_dims(&vp8x), Some((2000, 1080)));
        // JPEG: an APP0 segment, fill bytes, then a progressive frame header (SOF2).
        let mut jpg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        jpg.extend_from_slice(&[0; 14]);
        jpg.extend_from_slice(&[0xFF, 0xFF, 0xC2, 0x00, 0x11, 0x08, 0x02, 0xD0, 0x05, 0x00]);
        assert_eq!(image_dims(&jpg), Some((1280, 720)));
        // A Huffman table (0xC4) is not a frame header.
        let mut dht = vec![0xFF, 0xD8, 0xFF, 0xC4, 0x00, 0x04, 0x00, 0x00];
        dht.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08, 0x00, 0x10, 0x00, 0x20]);
        assert_eq!(image_dims(&dht), Some((32, 16)));
        assert_eq!(image_dims(&[0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02]), None, "scan before frame");
        assert_eq!(image_dims(&[0xFF, 0xD8, 0xFF, 0xE1, 0x40, 0x00]), None, "metadata longer than the head");
        assert_eq!(image_dims(b"%PDF-1.7"), None);
        assert_eq!(image_dims(b""), None);
    }

    #[test]
    fn input_token_estimates() {
        assert_eq!(estimate_input_tokens(InputKind::Image, Some((1000, 750)), None, None), 1000);
        assert_eq!(estimate_input_tokens(InputKind::Image, Some((4000, 3000)), None, None), 1600, "capped");
        assert_eq!(estimate_input_tokens(InputKind::Image, Some((10, 10)), None, None), 1, "never zero (zero means unknown)");
        assert_eq!(estimate_input_tokens(InputKind::Image, None, None, None), 1600);
        assert_eq!(estimate_input_tokens(InputKind::Pdf, None, Some(3), None), 4500);
        assert_eq!(estimate_input_tokens(InputKind::Audio, None, None, Some(60)), 1920);
        assert_eq!(estimate_input_tokens(InputKind::Audio, None, None, None), 1600);
        assert_eq!(estimate_input_tokens(InputKind::Office, None, None, None), 1600);
        const { assert!(MAX_INPUT_IMAGE_BYTES * 4 / 3 <= 5_000_000, "fits Anthropic's 5 MB after base64") };
        assert_eq!(MAX_INPUT_MEDIA_BYTES_PER_REQUEST, 12 * 1024 * 1024);
    }

    #[test]
    fn media_models_get_larger_input_images() {
        assert_eq!(input_image_limits(false), (MAX_INPUT_IMAGE_EDGE, MAX_INPUT_IMAGE_PIXELS));
        assert_eq!(input_image_limits(true), (2048, 4_000_000));
    }

    #[test]
    fn remove_background_input_is_checked() {
        let ok = RemoveBackgroundInput { input: "art/fox.jpg".into(), output: "art/fox.png".into(), ..Default::default() };
        assert_eq!(ok.validate(), Ok(SubjectPick::All));
        let not_png = RemoveBackgroundInput { output: "art/fox.webp".into(), ..ok.clone() };
        assert!(not_png.validate().unwrap_err().contains(".png"));
        let same = RemoveBackgroundInput { input: "a.PNG".into(), output: "a.PNG".into(), ..Default::default() };
        assert!(same.validate().is_ok(), "a PNG may be cut in place");
        let same_jpg = RemoveBackgroundInput { input: "a.png.jpg".into(), output: "a.png.jpg".into(), ..Default::default() };
        assert!(same_jpg.validate().is_err());
        let tiny = RemoveBackgroundInput { region: Some(Region { x: 0, y: 0, w: 15, h: 100 }), ..ok.clone() };
        assert!(tiny.validate().unwrap_err().contains("16"));
        let region = RemoveBackgroundInput { region: Some(Region { x: 10, y: 10, w: 16, h: 16 }), ..ok.clone() };
        assert!(region.validate().is_ok());
        for (s, want) in [("largest", SubjectPick::Largest), ("Each", SubjectPick::Each), (" all ", SubjectPick::All), ("1, 3,1", SubjectPick::Numbers(vec![1, 3]))] {
            assert_eq!(RemoveBackgroundInput { subjects: Some(s.into()), ..ok.clone() }.validate(), Ok(want));
        }
        for bad in ["0", "two", "1,,2", "-1", "biggest"] {
            assert!(RemoveBackgroundInput { subjects: Some(bad.into()), ..ok.clone() }.validate().is_err(), "{bad}");
        }
        assert_eq!(SubjectPick::Numbers(vec![2, 5]).arg(), "2,5");
        assert_eq!(SubjectPick::Each.arg(), "each");
    }

    #[test]
    fn old_and_minimal_cutout_json_parses() {
        let i: RemoveBackgroundInput = serde_json::from_str(r#"{"input":"a.jpg","output":"a.png"}"#).unwrap();
        assert!(i.subjects.is_none() && i.crop.is_none() && i.region.is_none());
        let r: RemoveBackgroundReport = serde_json::from_str(r#"{"files":[{"path":"a.png","subject":0,"x":0,"y":0,"w":10,"h":10,"offset_x":0,"offset_y":0}],"subjects":[{"n":1,"x":0,"y":0,"w":10,"h":10,"share":1.0}],"kept":0.4}"#).unwrap();
        assert!(r.warnings.is_empty() && r.attachments.is_empty());
        assert_eq!(serde_json::from_str::<RemoveBackgroundReport>(&serde_json::to_string(&r).unwrap()).unwrap(), r);
    }
}
