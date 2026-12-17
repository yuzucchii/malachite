//! File watching: notify events → debounce → incremental refresh of changed paths.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use notify::{RecommendedWatcher, RecursiveMode, Watcher};

use crate::index::{CodeIndex, RefreshReport};
use crate::Result;

/// Quiet period after the last event before refreshing.
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(250);
/// Above this many changed paths in one batch, do a full refresh instead.
const FULL_REFRESH_THRESHOLD: usize = 512;

/// Running watcher. Dropping it stops watching (the worker thread exits shortly after).
pub struct IndexWatcher {
    watcher: Option<RecommendedWatcher>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl IndexWatcher {
    /// Stop watching and wait for the worker thread to finish any in-flight refresh.
    pub fn stop(mut self) {
        self.shutdown(true);
    }

    fn shutdown(&mut self, join: bool) {
        self.stop.store(true, Ordering::SeqCst);
        self.watcher.take();
        if let Some(t) = self.thread.take()
            && join {
                let _ = t.join();
            }
    }
}

impl Drop for IndexWatcher {
    fn drop(&mut self) {
        self.shutdown(false);
    }
}

impl CodeIndex {
    /// Watch the project root and refresh changed paths after [`DEFAULT_DEBOUNCE`] of quiet.
    /// `on_update` runs on the watcher thread after every refresh that changed something.
    pub fn watch<F>(&self, on_update: F) -> Result<IndexWatcher>
    where
        F: Fn(&RefreshReport) + Send + 'static,
    {
        self.watch_with(DEFAULT_DEBOUNCE, on_update)
    }

    pub fn watch_with<F>(&self, debounce: Duration, on_update: F) -> Result<IndexWatcher>
    where
        F: Fn(&RefreshReport) + Send + 'static,
    {
        let (tx, rx) = mpsc::channel::<notify::Result<notify::Event>>();
        let mut watcher = notify::recommended_watcher(tx)?;
        watcher.watch(self.root(), RecursiveMode::Recursive)?;
        let stop = Arc::new(AtomicBool::new(false));
        let index = self.clone();
        let stop2 = stop.clone();
        let thread = std::thread::Builder::new()
            .name("mlc-index-watch".into())
            .spawn(move || watch_loop(index, rx, stop2, debounce, on_update))
            .map_err(|e| crate::IndexError::io(self.root(), e))?;
        Ok(IndexWatcher { watcher: Some(watcher), stop, thread: Some(thread) })
    }
}

fn watch_loop<F: Fn(&RefreshReport)>(
    index: CodeIndex,
    rx: mpsc::Receiver<notify::Result<notify::Event>>,
    stop: Arc<AtomicBool>,
    debounce: Duration,
    on_update: F,
) {
    let poll = Duration::from_millis(200);
    let max_wait = debounce * 8;
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let first = match rx.recv_timeout(poll) {
            Ok(ev) => ev,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let mut pending: HashSet<PathBuf> = HashSet::new();
        let mut rescan = false;
        let mut absorb = |ev: notify::Result<notify::Event>, pending: &mut HashSet<PathBuf>| match ev {
            Ok(ev) => {
                if ev.need_rescan() {
                    rescan = true;
                }
                if matches!(ev.kind, notify::EventKind::Access(_)) {
                    return;
                }
                pending.extend(ev.paths);
            }
            Err(_) => rescan = true,
        };
        absorb(first, &mut pending);
        let started = Instant::now();
        let mut disconnected = false;
        loop {
            match rx.recv_timeout(debounce) {
                Ok(ev) => absorb(ev, &mut pending),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
            if started.elapsed() >= max_wait {
                break;
            }
        }
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let index_dir = index.index_dir().to_path_buf();
        let paths: Vec<PathBuf> = pending
            .into_iter()
            .filter(|p| !p.starts_with(&index_dir))
            .filter(|p| {
                !p.components().any(|c| {
                    matches!(c.as_os_str().to_str(), Some(".git" | ".hg" | "node_modules" | "__pycache__"))
                })
            })
            .collect();
        if paths.is_empty() && !rescan {
            if disconnected {
                return;
            }
            continue;
        }
        // Directory events (renames/moves of whole dirs) need a walk.
        let has_dir = paths.iter().any(|p| p.is_dir());
        let result = if rescan || has_dir || paths.len() > FULL_REFRESH_THRESHOLD {
            index.refresh_report()
        } else {
            index.refresh_paths(&paths)
        };
        match result {
            Ok(report) if report.changed() => on_update(&report),
            Ok(_) => {}
            Err(e) => tracing::warn!("mlc-index: watch refresh failed: {e}"),
        }
        if disconnected {
            return;
        }
    }
}
