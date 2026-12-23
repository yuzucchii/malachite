//! The chat's media backend (docs/specs/skills.md section 15.4): plays audio with `afplay` and inspects media
//! with `afinfo`, `ffmpeg` and Quick Look (`qlmanage -t`), all optional and found at run time. `mlc-ui-chat`
//! has no process code; this is what it calls.
//!
//! Every process started here is tagged for sub-zero ([`tag_env_here`], owner `ui`, Bounded with a deadline),
//! in its own process group, with stdin on `/dev/null`, and ends: playback ends with the file or by [`stop`]
//! (SIGTERM to the group, SIGKILL after a moment); probes are killed after [`PROBE_TIMEOUT`]. Paths are always
//! absolute (never read as options) and ffmpeg is told to read local files only.
//!
//! `afplay` cannot start in the middle of a file, so the seek bar is read-only ([`MediaBackend::can_seek`]).
//!
//! [`stop`]: MediaBackend::stop

#[cfg(windows)]
use crate::winshim as libc;
#[cfg(windows)]
use crate::winshim::CommandExt as _;
use std::io::Read as _;
#[cfg(unix)]
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mlc_protocol::media::MediaClass;
use mlc_protocol::subzero::{LifetimeKind, ProcOwner, tag_env_here};
use mlc_ui_chat::chat::{MediaBackend, MediaProbe};

/// A probe (duration, poster) that takes longer is killed.
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
/// Sub-zero flags playback as overdue after this.
const PLAY_DEADLINE: Duration = Duration::from_secs(3 * 3600);
/// What a probe reads of the tool's output.
const OUTPUT_CAP: u64 = 256 * 1024;

type Done = Box<dyn FnOnce(bool) + Send>;

struct Play {
    id: u64,
    pgid: i32,
    done: Done,
}

#[derive(Default)]
struct State {
    next: u64,
    current: Option<Play>,
}

/// The installed backend.
pub(crate) struct SystemMedia {
    state: Arc<Mutex<State>>,
    posters: PathBuf,
}

/// The backend the app installs.
pub(crate) fn system() -> Arc<dyn MediaBackend> {
    Arc::new(SystemMedia { state: Arc::new(Mutex::new(State::default())), posters: mlc_protocol::paths::ui_dir().join("posters") })
}

fn now_ms() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64) }

/// An executable by name: `PATH`, then the usual Homebrew and system places.
fn find_tool(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"].map(PathBuf::from))
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

fn command(tool: &Path, deadline: Duration, signature: &str) -> Command {
    let mut c = Command::new(tool);
    c.stdin(Stdio::null())
        .envs(tag_env_here(&ProcOwner::Ui, LifetimeKind::Bounded, Some(now_ms() + deadline.as_millis() as u64), Some(signature)))
        .process_group(0);
    c
}

fn kill_group(pgid: i32, sig: i32) {
    if pgid > 1 {
        // SAFETY: signalling a process group this module created and has not yet reaped.
        unsafe { libc::killpg(pgid, sig) };
    }
}

/// Run `cmd`, capture at most [`OUTPUT_CAP`] bytes of stdout and stderr together, kill it after
/// [`PROBE_TIMEOUT`]. `None` when it could not start.
fn run_capped(mut cmd: Command) -> Option<String> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().ok()?;
    let pgid = child.id() as i32;
    let mut readers = Vec::new();
    if let Some(o) = child.stdout.take() {
        readers.push(std::thread::spawn(move || read_capped(o)));
    }
    if let Some(e) = child.stderr.take() {
        readers.push(std::thread::spawn(move || read_capped(e)));
    }
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() < PROBE_TIMEOUT => std::thread::sleep(Duration::from_millis(40)),
            _ => {
                kill_group(pgid, libc::SIGKILL);
                let _ = child.wait();
                break;
            }
        }
    }
    // A background grandchild must not keep the pipes (and this thread) alive.
    kill_group(pgid, libc::SIGKILL);
    let mut out = String::new();
    for r in readers {
        out.push_str(&r.join().unwrap_or_default());
        out.push('\n');
    }
    Some(out)
}

fn read_capped(mut r: impl std::io::Read) -> String {
    let mut buf = Vec::new();
    let _ = (&mut r).take(OUTPUT_CAP).read_to_end(&mut buf);
    // Drain the rest so the tool never blocks on a full pipe.
    let _ = std::io::copy(&mut r, &mut std::io::sink());
    String::from_utf8_lossy(&buf).into_owned()
}

/// `estimated duration: 12.345678 sec` from `afinfo`.
pub(crate) fn parse_afinfo_duration(out: &str) -> Option<f64> {
    out.lines().find_map(|l| l.trim().strip_prefix("estimated duration:")).and_then(|r| r.trim().trim_end_matches("sec").trim().parse().ok()).filter(|d: &f64| d.is_finite() && *d >= 0.)
}

/// `Duration: 00:01:02.50,` and the first `1280x720` of the video stream, from `ffmpeg -i` output.
pub(crate) fn parse_ffmpeg_info(out: &str) -> (Option<f64>, Option<(u32, u32)>) {
    let duration = out.lines().find_map(|l| {
        let rest = l.trim().strip_prefix("Duration:")?;
        let t = rest.split(',').next()?.trim();
        let mut parts = t.split(':');
        let (h, m, s): (f64, f64, f64) = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
        Some(h * 3600. + m * 60. + s)
    });
    let dims = out.lines().filter(|l| l.contains("Video:")).find_map(|l| {
        l.split(|c: char| !(c.is_ascii_digit() || c == 'x')).find_map(|w| {
            let (a, b) = w.split_once('x')?;
            let (a, b): (u32, u32) = (a.parse().ok()?, b.parse().ok()?);
            (a >= 16 && b >= 16 && a < 20000 && b < 20000).then_some((a, b))
        })
    });
    (duration.filter(|d| d.is_finite()), dims)
}

impl SystemMedia {
    fn poster_path(&self, path: &Path) -> PathBuf {
        let dir = path.parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "x".into());
        let stem = path.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let stem: String = stem.chars().filter(|c| c.is_ascii_alphanumeric()).take(24).collect();
        self.posters.join(format!("{dir}-{stem}.png"))
    }

    /// A frame of a video through ffmpeg, else Quick Look.
    fn poster(&self, path: &Path, class: MediaClass) -> Option<PathBuf> {
        let out = self.poster_path(path);
        if out.is_file() {
            return Some(out);
        }
        std::fs::create_dir_all(&self.posters).ok()?;
        if class == MediaClass::Video
            && let Some(ff) = find_tool("ffmpeg")
        {
            let mut c = command(&ff, PROBE_TIMEOUT, "ffmpeg poster");
            c.args(["-nostdin", "-hide_banner", "-loglevel", "error", "-protocol_whitelist", "file", "-y", "-ss", "1", "-i"])
                .arg(path)
                .args(["-frames:v", "1", "-vf", "scale=480:-2"])
                .arg(&out);
            run_capped(c);
            if out.is_file() {
                return Some(out);
            }
            // A clip shorter than a second has no frame at 1 s.
            let mut c = command(&ff, PROBE_TIMEOUT, "ffmpeg poster");
            c.args(["-nostdin", "-hide_banner", "-loglevel", "error", "-protocol_whitelist", "file", "-y", "-i"])
                .arg(path)
                .args(["-frames:v", "1", "-vf", "scale=480:-2"])
                .arg(&out);
            run_capped(c);
            if out.is_file() {
                return Some(out);
            }
        }
        // Quick Look writes `<file name>.png` into the folder it is given.
        let ql = find_tool("qlmanage")?;
        let tmp = self.posters.join(format!("ql-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).ok()?;
        let mut c = command(&ql, PROBE_TIMEOUT, "qlmanage thumbnail");
        c.args(["-t", "-s", "480", "-o"]).arg(&tmp).arg(path);
        run_capped(c);
        let produced = std::fs::read_dir(&tmp).ok()?.flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|e| e == "png"));
        let moved = produced.and_then(|p| std::fs::rename(&p, &out).ok().map(|_| out.clone()));
        let _ = std::fs::remove_dir_all(&tmp);
        moved
    }
}

impl MediaBackend for SystemMedia {
    fn play(&self, path: &Path, _start: f64, done: Done) -> Result<(), String> {
        let afplay = find_tool("afplay").ok_or("afplay is not available on this system")?;
        if !path.is_absolute() {
            return Err("not an absolute path".into());
        }
        // One at a time: stop what plays now (its `done` gets false).
        self.stop();
        let mut cmd = command(&afplay, PLAY_DEADLINE, "afplay");
        cmd.arg(path).stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = cmd.spawn().map_err(|e| format!("can't start afplay: {e}"))?;
        let pgid = child.id() as i32;
        let id = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.next += 1;
            let id = st.next;
            st.current = Some(Play { id, pgid, done });
            id
        };
        let state = self.state.clone();
        std::thread::spawn(move || {
            let ok = child.wait().map(|s| s.success()).unwrap_or(false);
            kill_group(pgid, libc::SIGKILL);
            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
            if st.current.as_ref().is_some_and(|p| p.id == id)
                && let Some(p) = st.current.take()
            {
                drop(st);
                (p.done)(ok);
            }
        });
        Ok(())
    }

    fn stop(&self) {
        let play = self.state.lock().unwrap_or_else(|e| e.into_inner()).current.take();
        if let Some(p) = play {
            kill_group(p.pgid, libc::SIGTERM);
            let pgid = p.pgid;
            // A player that ignores TERM is killed a moment later.
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(2));
                kill_group(pgid, libc::SIGKILL);
            });
            (p.done)(false);
        }
    }

    fn probe(&self, path: &Path, class: MediaClass) -> MediaProbe {
        let mut probe = MediaProbe::default();
        if !path.is_absolute() {
            return probe;
        }
        match class {
            MediaClass::Audio => {
                if let Some(t) = find_tool("afinfo") {
                    let mut c = command(&t, PROBE_TIMEOUT, "afinfo");
                    c.arg(path);
                    probe.duration = run_capped(c).and_then(|o| parse_afinfo_duration(&o));
                }
                if probe.duration.is_none()
                    && let Some(ff) = find_tool("ffmpeg")
                {
                    let mut c = command(&ff, PROBE_TIMEOUT, "ffmpeg info");
                    c.args(["-nostdin", "-hide_banner", "-protocol_whitelist", "file", "-i"]).arg(path);
                    probe.duration = run_capped(c).and_then(|o| parse_ffmpeg_info(&o).0);
                }
            }
            MediaClass::Video => {
                if let Some(ff) = find_tool("ffmpeg") {
                    let mut c = command(&ff, PROBE_TIMEOUT, "ffmpeg info");
                    c.args(["-nostdin", "-hide_banner", "-protocol_whitelist", "file", "-i"]).arg(path);
                    if let Some(o) = run_capped(c) {
                        (probe.duration, probe.dims) = parse_ffmpeg_info(&o);
                    }
                }
                probe.poster = self.poster(path, class);
            }
            MediaClass::Pdf => probe.poster = self.poster(path, class),
            _ => {}
        }
        probe
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn afinfo_durations() {
        let out = "File:           /tmp/a.wav\nData format:    1 ch,  8000 Hz\nestimated duration: 12.500000 sec\n";
        assert_eq!(parse_afinfo_duration(out), Some(12.5));
        assert_eq!(parse_afinfo_duration("estimated duration: nan sec"), None);
        assert_eq!(parse_afinfo_duration("no such file"), None);
    }

    #[test]
    fn ffmpeg_info() {
        let out = "Input #0, mov,mp4, from 'a.mp4':\n  Duration: 00:01:02.50, start: 0.000000, bitrate: 900 kb/s\n  Stream #0:0: Video: h264 (High), yuv420p, 1280x720 [SAR 1:1 DAR 16:9], 25 fps\n  Stream #0:1: Audio: aac, 44100 Hz\n";
        let (d, dims) = parse_ffmpeg_info(out);
        assert_eq!(d, Some(62.5));
        assert_eq!(dims, Some((1280, 720)));
        assert_eq!(parse_ffmpeg_info("Duration: N/A, bitrate: N/A"), (None, None));
        // The hex of a codec tag is not a size.
        assert_eq!(parse_ffmpeg_info("Stream #0:0: Video: h264 (avc1 / 0x31637661), yuv420p, 640x360").1, Some((640, 360)));
    }

    #[test]
    fn a_missing_tool_is_an_error_not_a_panic() {
        let m = SystemMedia { state: Arc::new(Mutex::new(State::default())), posters: std::env::temp_dir().join("never-created-posters") };
        assert_eq!(m.probe(Path::new("relative.mp4"), MediaClass::Video), MediaProbe::default(), "relative paths are never handed to a tool");
        m.stop();
    }

    /// The real tools, when this machine has them: a generated clip is probed and gets a poster; a WAV a duration.
    #[test]
    fn real_tools_when_installed() {
        let Some(ff) = find_tool("ffmpeg") else { return };
        let dir = std::env::temp_dir().join(format!("media-backend-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("clip.mp4");
        let wav = dir.join("tone.wav");
        let mut c = command(&ff, PROBE_TIMEOUT, "ffmpeg test");
        c.args(["-nostdin", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=duration=2:size=320x240:rate=10", "-pix_fmt", "yuv420p"]).arg(&video);
        run_capped(c);
        let mut c = command(&ff, PROBE_TIMEOUT, "ffmpeg test");
        c.args(["-nostdin", "-loglevel", "error", "-f", "lavfi", "-i", "sine=frequency=440:duration=1.5"]).arg(&wav);
        run_capped(c);
        let m = SystemMedia { state: Arc::new(Mutex::new(State::default())), posters: dir.join("posters") };
        if video.is_file() {
            let p = m.probe(&video, MediaClass::Video);
            assert_eq!(p.dims, Some((320, 240)), "{p:?}");
            assert!(p.duration.is_some_and(|d| (1.5..2.5).contains(&d)), "{p:?}");
            assert!(p.poster.as_ref().is_some_and(|p| std::fs::metadata(p).is_ok_and(|m| m.len() > 100)), "{p:?}");
        }
        if wav.is_file() && find_tool("afinfo").is_some() {
            let p = m.probe(&wav, MediaClass::Audio);
            assert!(p.duration.is_some_and(|d| (1.2..1.8).contains(&d)), "{p:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
