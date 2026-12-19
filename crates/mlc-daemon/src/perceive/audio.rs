//! Audio for a model's input (capabilities.md §5).
//!
//! WAV (16-bit PCM) and MP3 up to 20 MB and 420 seconds go as they are. Anything else (other WAV encodings, M4A/AAC,
//! AIFF, CAF, FLAC, the sound of a video, larger files) becomes 16 kHz mono 16-bit WAV with
//! `afconvert -f WAVE -d LEI16@16000 -c 1`; `ffmpeg` is used only when it is installed and afconvert cannot read the
//! format (Ogg, Opus, WebM). Audio over 420 seconds is refused with a clear message, never cut silently. The length
//! comes from the WAV header, or from `afinfo` for everything else.

use super::{PerceiveError, Runner, AFCONVERT, AFINFO, MAX_AUDIO_BYTES, MAX_AUDIO_SECONDS};
use mlc_protocol::attachment as att;
use mlc_protocol::media::{classify, sniff_media, MediaClass, HARD_MAX_BYTES};
use std::path::Path;

/// Largest WAV read back from a converter (420 s of 16 kHz mono 16-bit is 13.4 MB).
const MAX_CONVERTED_BYTES: u64 = 32 * 1024 * 1024;

/// Audio a model can take.
#[derive(Clone, PartialEq)]
pub struct PreparedAudio {
    /// `audio/wav` or `audio/mpeg`.
    pub mime: String,
    pub data: Vec<u8>,
    pub seconds: f64,
    /// What was done ("converted from M4A to 16 kHz mono WAV with afconvert"); `None` = the original bytes.
    pub note: Option<String>,
}

impl std::fmt::Debug for PreparedAudio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedAudio").field("mime", &self.mime).field("bytes", &self.data.len()).field("seconds", &self.seconds).field("note", &self.note).finish()
    }
}

/// What a WAV header says.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WavInfo {
    /// 1 = integer PCM (also when a `WAVE_FORMAT_EXTENSIBLE` header names PCM), 3 = float, ….
    pub format: u16,
    pub channels: u16,
    pub sample_rate: u32,
    pub bits: u16,
    /// Bytes of sound (the `data` chunk, or what is there when the header claims more).
    pub data_len: u64,
    pub seconds: f64,
}

impl WavInfo {
    /// Plain 16-bit PCM, mono or stereo: what every provider takes.
    pub fn is_plain_pcm16(&self) -> bool { self.format == 1 && self.bits == 16 && (1..=2).contains(&self.channels) && self.sample_rate > 0 }
}

/// Read a RIFF/WAVE header (`None` when it is not one or has no `fmt ` and `data` chunk).
pub fn wav_info(b: &[u8]) -> Option<WavInfo> {
    if !(b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WAVE")) {
        return None;
    }
    let u16_at = |i: usize| -> Option<u16> { Some(u16::from_le_bytes(b.get(i..i + 2)?.try_into().ok()?)) };
    let u32_at = |i: usize| -> Option<u32> { Some(u32::from_le_bytes(b.get(i..i + 4)?.try_into().ok()?)) };
    let mut i = 12;
    let mut fmt: Option<(u16, u16, u32, u32, u16, u16)> = None;
    while i + 8 <= b.len() {
        let id = &b[i..i + 4];
        let size = u32_at(i + 4)? as usize;
        let body = i + 8;
        if id == b"fmt " {
            let mut tag = u16_at(body)?;
            if tag == 0xFFFE && size >= 40 {
                tag = u16_at(body + 24)?; // the sub-format GUID starts with the real tag
            }
            fmt = Some((tag, u16_at(body + 2)?, u32_at(body + 4)?, u32_at(body + 8)?, u16_at(body + 12)?, u16_at(body + 14)?));
        } else if id == b"data" {
            let (format, channels, sample_rate, byte_rate, block, bits) = fmt?;
            let there = (b.len() - body) as u64;
            let data_len = if size as u64 > there || size == u32::MAX as usize { there } else { size as u64 };
            let rate = if byte_rate > 0 { byte_rate as u64 } else { sample_rate as u64 * block.max(1) as u64 };
            if rate == 0 {
                return None;
            }
            return Some(WavInfo { format, channels, sample_rate, bits, data_len, seconds: data_len as f64 / rate as f64 });
        }
        i = body.checked_add(size)?.checked_add(size & 1)?;
    }
    None
}

/// `7:05`.
fn clock(seconds: f64) -> String {
    let s = seconds.round() as u64;
    format!("{}:{:02}", s / 60, s % 60)
}

fn too_long(shown: &str, seconds: f64) -> PerceiveError {
    PerceiveError::Input(format!(
        "{shown} is {} long; audio up to {} ({MAX_AUDIO_SECONDS} s) can be heard. Cut it first: convert_media with max_seconds {MAX_AUDIO_SECONDS} keeps the start",
        clock(seconds),
        clock(MAX_AUDIO_SECONDS as f64)
    ))
}

/// Allow for rounding in headers and `afinfo` (a 7:00.3 recording is still 7 minutes).
fn over(seconds: f64) -> bool { seconds > MAX_AUDIO_SECONDS as f64 + 0.5 }

/// The audio kinds the content shows, with a label for messages.
fn label(mime: Option<&str>, name: &str) -> &'static str {
    match mime {
        Some("audio/mpeg") => "MP3",
        Some("audio/wav") => "WAV",
        Some("audio/ogg") => "Ogg",
        Some("audio/flac") => "FLAC",
        Some("audio/aiff") => "AIFF",
        Some("audio/mp4") => "M4A",
        Some("video/mp4") => "MP4 video",
        Some("video/quicktime") => "QuickTime video",
        Some("video/webm") => "WebM",
        Some("video/x-msvideo") => "AVI video",
        _ => match name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).as_deref() {
            Some("caf") => "CAF",
            Some("aac") => "AAC",
            Some("opus") => "Opus",
            Some("m4a") => "M4A",
            _ => "audio",
        },
    }
}

/// Make `bytes` (audio named `name`, for messages) fit for a model: WAV/MP3 within the limits as they are, else
/// 16 kHz mono WAV. Over 420 seconds is an error that says how to cut it.
pub async fn prepare_audio(run: &Runner, bytes: Vec<u8>, name: &str) -> Result<PreparedAudio, PerceiveError> {
    let shown = att::clean_name(name, "the audio");
    if bytes.is_empty() {
        return Err(PerceiveError::Input(format!("{shown} is empty")));
    }
    if bytes.len() as u64 > HARD_MAX_BYTES {
        return Err(PerceiveError::Input(format!("{shown} is {}; Malachite prepares audio up to {}", att::human_size(bytes.len() as u64), att::human_size(HARD_MAX_BYTES))));
    }
    let head = &bytes[..bytes.len().min(4096)];
    let mime = sniff_media(head);
    let kind = match mime {
        Some(m) => classify(m, ""),
        // Formats the sniffer does not know (CAF, raw AAC) are tried by name; never text or images.
        None if att::sniff_mime(head).is_none() => classify("", name),
        None => MediaClass::Other,
    };
    if !matches!(kind, MediaClass::Audio | MediaClass::Video) {
        return Err(PerceiveError::Input(format!("{shown} is not audio Malachite can read; the file name is not trusted")));
    }
    let small = bytes.len() <= MAX_AUDIO_BYTES;

    if mime == Some("audio/wav")
        && let Some(info) = wav_info(&bytes)
    {
        if over(info.seconds) {
            return Err(too_long(&shown, info.seconds));
        }
        if info.data_len == 0 {
            return Err(PerceiveError::Input(format!("{shown} has no sound in it")));
        }
        if small && info.is_plain_pcm16() {
            return Ok(PreparedAudio { mime: "audio/wav".into(), data: bytes, seconds: info.seconds, note: None });
        }
    }

    let dir = run.scratch()?;
    let ext = match mime {
        Some(m) => mlc_protocol::media::extension_for_mime(m).unwrap_or("bin"),
        None => name.rsplit_once('.').map(|(_, e)| e).filter(|e| !e.is_empty() && e.len() <= 5 && e.chars().all(|c| c.is_ascii_alphanumeric())).unwrap_or("bin"),
    };
    let input = dir.write(&format!("in.{}", ext.to_ascii_lowercase()), &bytes).await?;
    // Length first: refuse a long recording before converting it.
    let length = afinfo_seconds(run, &dir, &input).await;
    if let Some(s) = length
        && over(s)
    {
        return Err(too_long(&shown, s));
    }
    if mime == Some("audio/mpeg")
        && small
        && let Some(s) = length
    {
        return Ok(PreparedAudio { mime: "audio/mpeg".into(), data: bytes, seconds: s, note: None });
    }

    let af_args: Vec<String> = vec![
        "-f".into(),
        "WAVE".into(),
        "-d".into(),
        "LEI16@16000".into(),
        "-c".into(),
        "1".into(),
        input.to_string_lossy().into_owned(),
        dir.file(OUT).to_string_lossy().into_owned(),
    ];
    let (tool, data, info) = match convert(run, &dir, "afconvert", Path::new(AFCONVERT), &af_args).await {
        Ok((data, info)) => ("afconvert", data, info),
        Err(af) => {
            let _ = tokio::fs::remove_file(dir.file(OUT)).await;
            let Some(ffmpeg) = run.ffmpeg_path().await else {
                return Err(match af {
                    PerceiveError::Failed { tool, message } => PerceiveError::Failed {
                        tool,
                        message: format!("it cannot read {shown} ({}) ({message}). With ffmpeg installed (`brew install ffmpeg`) Malachite reads more formats", label(mime, name)),
                    },
                    other => other,
                });
            };
            // The converter planner's safe ffmpeg form: files only, no filters, one input, one output, bounded length.
            let mut ff_args: Vec<String> = ["-hide_banner", "-nostdin", "-loglevel", "error", "-protocol_whitelist", "file", "-max_alloc", "1073741824", "-i"].map(String::from).to_vec();
            ff_args.push(format!("file:{}", input.display()));
            ff_args.extend(["-vn", "-sn", "-dn", "-ac", "1", "-ar", "16000", "-c:a", "pcm_s16le", "-t"].map(String::from));
            ff_args.extend([(MAX_AUDIO_SECONDS + 1).to_string(), "-f".into(), "wav".into(), "-y".into(), format!("file:{}", dir.file(OUT).display())]);
            match convert(run, &dir, "ffmpeg", &ffmpeg, &ff_args).await {
                Ok((data, info)) => ("ffmpeg", data, info),
                Err(ff) => return Err(PerceiveError::Failed { tool: "ffmpeg", message: format!("neither afconvert nor ffmpeg could read {shown} ({af}; {ff})") }),
            }
        }
    };
    if over(info.seconds) {
        return Err(too_long(&shown, length.unwrap_or(info.seconds).max(info.seconds)));
    }
    if info.data_len == 0 {
        return Err(PerceiveError::Input(format!("{shown} has no sound in it")));
    }
    let note = format!("converted from {} to 16 kHz mono WAV with {tool}", label(mime, name));
    Ok(PreparedAudio { mime: "audio/wav".into(), data, seconds: info.seconds, note: Some(note) })
}

/// The converters' output file.
const OUT: &str = "out.wav";

/// Run a converter that writes [`OUT`] and check what it wrote: a WAV with a header (a converter can exit 0 and
/// write nothing usable).
async fn convert(run: &Runner, dir: &super::Scratch, tool: &'static str, program: &Path, args: &[String]) -> Result<(Vec<u8>, WavInfo), PerceiveError> {
    run.run(tool, program, args, dir).await?;
    let data = dir.read(tool, OUT, MAX_CONVERTED_BYTES).await?;
    match wav_info(&data) {
        Some(info) => Ok((data, info)),
        None => Err(PerceiveError::Failed { tool, message: "it did not write a valid WAV file".into() }),
    }
}

/// The length `afinfo` reports (`estimated duration: 12.3 sec`); `None` when it cannot read the file.
async fn afinfo_seconds(run: &Runner, dir: &super::Scratch, input: &Path) -> Option<f64> {
    let ran = run.run("afinfo", Path::new(AFINFO), &[input.to_string_lossy().into_owned()], dir).await.ok()?;
    ran.stdout.lines().find_map(|l| {
        let v = l.trim().strip_prefix("estimated duration:")?.trim().strip_suffix("sec")?.trim().parse::<f64>().ok()?;
        (v.is_finite() && v >= 0.0).then_some(v)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::media::pcm16_to_wav;

    #[test]
    fn wav_headers_give_the_length() {
        let w = pcm16_to_wav(&vec![0u8; 32000], 16000, 1);
        let i = wav_info(&w).unwrap();
        assert_eq!((i.format, i.channels, i.sample_rate, i.bits, i.data_len), (1, 1, 16000, 16, 32000));
        assert!((i.seconds - 1.0).abs() < 1e-9);
        assert!(i.is_plain_pcm16());
        // A header that claims more data than there is (a stream cut short) counts what is there.
        let mut cut = w.clone();
        cut.truncate(44 + 16000);
        assert!((wav_info(&cut).unwrap().seconds - 0.5).abs() < 1e-9);
        // Float samples are not plain PCM.
        let mut f = w.clone();
        f[20] = 3;
        f[34] = 32;
        assert!(!wav_info(&f).unwrap().is_plain_pcm16());
        assert!(wav_info(b"RIFF\0\0\0\0WAVEjunk").is_none());
        assert!(wav_info(b"not a wav").is_none());
    }

    #[test]
    fn lengths_read_as_a_clock() {
        assert_eq!(clock(425.2), "7:05");
        assert_eq!(clock(59.6), "1:00");
        assert!(!over(420.4) && over(421.0));
        let e = too_long("talk.m4a", 600.0).to_string();
        assert!(e.starts_with("talk.m4a is 10:00 long; audio up to 7:00 (420 s)"), "{e}");
    }
}
