//! `mlcd.log`: a daemon that runs for months must not fill the disk with it, and a task that dies must be in it.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Size at which the log starts anew. One older file is kept (`mlcd.log.1`), so both take at most twice this.
pub const MAX_LOG_BYTES: u64 = 32 * 1024 * 1024;

/// An append-only log file that moves itself to `<name>.1` when it is full.
pub struct LogFile {
    path: PathBuf,
    file: File,
    len: u64,
    max: u64,
}

impl LogFile {
    pub fn open(path: &Path) -> std::io::Result<Self> { Self::with_limit(path, MAX_LOG_BYTES) }

    fn with_limit(path: &Path, max: u64) -> std::io::Result<Self> {
        let file = append(path)?;
        let len = file.metadata()?.len();
        Ok(Self { path: path.to_path_buf(), file, len, max })
    }

    fn start_anew(&mut self) {
        // Counted from here even when it fails (a full or read-only disk): logging goes on in the old file, and the
        // next try comes only after as many bytes again.
        self.len = 0;
        let mut old = self.path.clone().into_os_string();
        old.push(".1");
        if std::fs::rename(&self.path, &old).is_ok()
            && let Ok(f) = append(&self.path)
        {
            self.file = f;
        }
    }
}

fn append(path: &Path) -> std::io::Result<File> { OpenOptions::new().create(true).append(true).mode(0o600).open(path) }

impl Write for LogFile {
    /// One call is one line of the log: it is never split between the two files.
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.len > 0 && self.len + buf.len() as u64 > self.max {
            self.start_anew();
        }
        let n = self.file.write(buf)?;
        self.len += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> { self.file.flush() }
}

/// Panics go to the log too. Without this a background task that dies says so on stderr only, which nobody keeps on a
/// machine where mlcd was not started from a terminal.
pub fn log_panics() {
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let at = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
        tracing::error!("a task panicked at {at}: {}", panic_text(info.payload()));
        before(info);
    }));
}

/// What a panic said: one line, shortened.
fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    let text = payload.downcast_ref::<&str>().copied().or_else(|| payload.downcast_ref::<String>().map(String::as_str)).unwrap_or("no message");
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_full_log_starts_anew_and_keeps_one_older_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mlcd.log");
        let line = |i: usize| format!("line {i:04}\n");
        let mut log = LogFile::with_limit(&path, 100).unwrap();
        for i in 0..25 {
            log.write_all(line(i).as_bytes()).unwrap();
        }
        let read = |p: &Path| std::fs::read_to_string(p).unwrap();
        let old = dir.path().join("mlcd.log.1");
        assert_eq!(read(&path), (20..25).map(line).collect::<String>());
        assert_eq!(read(&old), (10..20).map(line).collect::<String>());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);

        // The size a daemon before this one left counts.
        drop(log);
        let mut log = LogFile::with_limit(&path, 55).unwrap();
        log.write_all(line(25).as_bytes()).unwrap();
        assert_eq!(read(&path), line(25));
        assert_eq!(read(&old), (20..25).map(line).collect::<String>());
    }

    #[test]
    fn a_panic_is_told_in_one_short_line() {
        let said = std::panic::catch_unwind(|| panic!("first\n  second {}", "x".repeat(900))).unwrap_err();
        let text = panic_text(&*said);
        assert!(text.starts_with("first second xxx") && text.chars().count() == 300, "{text}");
        let said = std::panic::catch_unwind(|| std::panic::panic_any(7u8)).unwrap_err();
        assert_eq!(panic_text(&*said), "no message");
    }
}
