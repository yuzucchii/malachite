//! The terminal of `mlc merge`: single keys, the screen, and the editor. The terminal is always put back as it was,
//! however the command ends.

use super::session::Key;
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::io::{IsTerminal, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::task::JoinHandle;

/// Can a person press keys here and see a screen?
pub fn is_interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal() && std::env::var("TERM").is_ok_and(|t| !t.is_empty() && t != "dumb")
}

/// Columns and rows of the terminal.
pub fn size() -> Option<(usize, usize)> {
    // SAFETY: ioctl only fills `ws`, which we own.
    let ws = unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        (libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) == 0).then_some(ws)
    }?;
    (ws.ws_col > 0 && ws.ws_row > 0).then_some((ws.ws_col as usize, ws.ws_row as usize))
}

/// Single keys instead of lines, until dropped. `screen`: on a screen of its own, which leaves no trace.
pub struct Raw {
    before: libc::termios,
    raw: libc::termios,
    screen: bool,
}

impl Raw {
    pub fn enter(screen: bool) -> Result<Raw> {
        // SAFETY: tcgetattr only fills `t`, which we own.
        let before = unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut t) != 0 {
                return Err(std::io::Error::last_os_error()).context("cannot read the terminal's settings");
            }
            t
        };
        let mut raw = before;
        // Ctrl-C arrives as a key too, so that the choices are saved and the screen is put back.
        raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG | libc::IEXTEN);
        raw.c_iflag &= !libc::IXON;
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        if !set(&raw) {
            return Err(std::io::Error::last_os_error()).context("cannot set the terminal to single keys");
        }
        if screen {
            put(OPEN);
        }
        Ok(Raw { before, raw, screen })
    }

    /// Run `f` with the terminal as it was before: for an editor.
    pub fn outside<T>(&self, f: impl FnOnce() -> T) -> T {
        self.close();
        let r = f();
        set(&self.raw);
        if self.screen {
            put(OPEN);
        }
        r
    }

    fn close(&self) {
        if self.screen {
            put("\x1b[?25h\x1b[?1049l");
        }
        set(&self.before);
    }
}

/// A screen of its own, without a cursor.
const OPEN: &str = "\x1b[?1049h\x1b[?25l";

fn set(t: &libc::termios) -> bool {
    // SAFETY: tcsetattr only reads `t`, which came from tcgetattr.
    unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, t) == 0 }
}

impl Drop for Raw {
    fn drop(&mut self) { self.close(); }
}

fn put(s: &str) {
    let mut out = std::io::stdout().lock();
    // A terminal that is gone is noticed by the next key.
    let _ = out.write_all(s.as_bytes()).and_then(|()| out.flush());
}

/// Show `lines` as the whole screen, in one piece.
pub fn show(lines: &[String]) {
    let mut s = String::from("\x1b[?2026h\x1b[H");
    for (i, l) in lines.iter().enumerate() {
        if i > 0 {
            s.push_str("\r\n");
        }
        s.push_str(l);
        s.push_str("\x1b[K");
    }
    s.push_str("\x1b[J\x1b[?2026l");
    put(&s);
}

/// The keys in what a terminal sent.
fn keys(bytes: &[u8]) -> Vec<Key> {
    let mut out = Vec::new();
    let text = String::from_utf8_lossy(bytes);
    let mut rest = text.as_ref();
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        let key = match c {
            '\r' | '\n' => Key::Enter,
            '\x7f' | '\x08' => Key::Backspace,
            '\x03' | '\x04' => Key::Quit,
            '\x1b' => match rest.strip_prefix(['[', 'O']) {
                None => Key::Esc,
                Some(seq) => {
                    // Up to and with the letter (or ~) that ends it.
                    let end = seq.find(|c: char| ('@'..='~').contains(&c)).map_or(seq.len(), |i| i + 1);
                    let (seq, after) = seq.split_at(end);
                    rest = after;
                    match seq {
                        "A" => Key::Up,
                        "B" => Key::Down,
                        "C" => Key::Right,
                        "D" => Key::Left,
                        "5~" => Key::PageUp,
                        "6~" => Key::PageDown,
                        _ => continue,
                    }
                }
            },
            c if c.is_control() => continue,
            c => Key::Char(c),
        };
        out.push(key);
    }
    out
}

/// What the person does next.
pub enum Input {
    Key(Key),
    /// The window has another size: draw again.
    Resized,
    /// The command is asked to end.
    End,
}

/// Reads keys. One reader at a time, and none while an editor has the terminal.
pub struct Keys {
    queue: VecDeque<Key>,
    reading: Option<JoinHandle<std::io::Result<Vec<u8>>>>,
    resized: Signal,
    end: [Signal; 2],
}

impl Keys {
    pub fn new() -> Result<Keys> {
        Ok(Keys { queue: VecDeque::new(), reading: None, resized: signal(SignalKind::window_change())?, end: [signal(SignalKind::terminate())?, signal(SignalKind::hangup())?] })
    }

    /// Safe to drop while it waits: no key is lost.
    pub async fn next(&mut self) -> Input {
        loop {
            if let Some(k) = self.queue.pop_front() {
                return Input::Key(k);
            }
            let reading = self.reading.get_or_insert_with(|| {
                tokio::task::spawn_blocking(|| {
                    let mut buf = [0u8; 256];
                    loop {
                        // SAFETY: read fills at most `buf.len()` bytes of `buf`.
                        let n = unsafe { libc::read(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), buf.len()) };
                        if n >= 0 {
                            return Ok(buf[..n as usize].to_vec());
                        }
                        let e = std::io::Error::last_os_error();
                        if e.kind() != std::io::ErrorKind::Interrupted {
                            return Err(e);
                        }
                    }
                })
            });
            let [term, hup] = &mut self.end;
            tokio::select! {
                got = reading => {
                    self.reading = None;
                    match got {
                        Ok(Ok(bytes)) if !bytes.is_empty() => self.queue.extend(keys(&bytes)),
                        _ => return Input::Key(Key::Quit),
                    }
                }
                _ = self.resized.recv() => return Input::Resized,
                _ = term.recv() => return Input::End,
                _ = hup.recv() => return Input::End,
            }
        }
    }
}

/// Editors that open a file at a line given as `+N`.
const PLUS_LINE: &[&str] = &["vi", "vim", "nvim", "view", "nano", "pico", "emacs", "emacsclient", "micro", "kak", "joe", "mg", "ne", "jed"];

/// The person's editor, as git finds it: a command line for the shell.
fn editor() -> String {
    ["VISUAL", "EDITOR"].into_iter().filter_map(|v| std::env::var(v).ok()).find(|v| !v.trim().is_empty()).unwrap_or_else(|| "vi".into())
}

/// Open `text` in the editor and wait for it; `name` is the file's name (its ending chooses the colours). `None`: the
/// editor failed, and nothing counts. Call it outside of [`Raw`].
pub fn edit(name: &str, text: &str, line: usize) -> Result<Option<String>> {
    let dir = own_dir()?;
    let r = edit_in(&dir, name, text, line);
    let _ = std::fs::remove_dir_all(&dir);
    r
}

/// A new folder that only the person may read.
fn own_dir() -> Result<PathBuf> {
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!("mlc-merge-{}-{}-{}", std::process::id(), mlc_protocol::now_ms(), N.fetch_add(1, Ordering::Relaxed)));
    std::fs::DirBuilder::new().mode(0o700).create(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    Ok(dir)
}

fn file_in(dir: &Path, name: &str) -> PathBuf { dir.join(Path::new(name).file_name().unwrap_or(std::ffi::OsStr::new("merge"))) }

/// Put what a person wrote for `name` in a file of its own, which stays.
pub fn keep(name: &str, text: &str) -> Result<PathBuf> {
    let file = file_in(&own_dir()?, name);
    std::fs::write(&file, text).with_context(|| format!("cannot write {}", file.display()))?;
    Ok(file)
}

fn edit_in(dir: &Path, name: &str, text: &str, line: usize) -> Result<Option<String>> {
    use mlc_protocol::subzero::{LifetimeKind, ProcOwner, tag_env_here};
    let file = file_in(dir, name);
    std::fs::write(&file, text).with_context(|| format!("cannot write {}", file.display()))?;
    let editor = editor();
    let program = editor.split_whitespace().next().and_then(|p| p.rsplit('/').next()).unwrap_or("");
    let mut cmd = Command::new("/bin/sh");
    // The shell reads the variable, as with git: EDITOR="code --wait" works.
    cmd.arg("-c").arg(format!("{editor} \"$@\"")).arg("editor");
    if PLUS_LINE.contains(&program) {
        cmd.arg(format!("+{line}"));
    }
    // It stays in mlc's process group: only that one may use the terminal, and it ends with it.
    cmd.arg(&file).envs(tag_env_here(&ProcOwner::Cli, LifetimeKind::Unbounded, None, Some("mlc merge: editor")));
    let status = cmd.status().with_context(|| format!("cannot start the editor `{editor}`"))?;
    if !status.success() {
        return Ok(None);
    }
    let bytes = std::fs::read(&file).with_context(|| format!("cannot read {} back", file.display()))?;
    String::from_utf8(bytes).map(Some).context("the edited file is not UTF-8 text")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_terminal_sends_becomes_keys() {
        assert_eq!(keys(b"cb\r?"), [Key::Char('c'), Key::Char('b'), Key::Enter, Key::Char('?')]);
        assert_eq!(keys(b"\x1b[A\x1b[B\x1bOC\x1b[D\x1b[5~\x1b[6~"), [Key::Up, Key::Down, Key::Right, Key::Left, Key::PageUp, Key::PageDown]);
        assert_eq!(keys(b"\x1b"), [Key::Esc]);
        assert_eq!(keys(b"\x03"), [Key::Quit]);
        assert_eq!(keys(b"a\x7f"), [Key::Char('a'), Key::Backspace]);
        // A key nobody knows here is no letter: Delete and F5 choose nothing.
        assert_eq!(keys(b"\x1b[3~\x1b[15~\x1b[1;5Cn"), [Key::Char('n')]);
        assert_eq!(keys("ü".as_bytes()), [Key::Char('ü')]);
    }
}
