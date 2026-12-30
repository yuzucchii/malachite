//! File watching: notify events → debounce → incremental refresh of changed paths.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use notify::{RecommendedWatcher, RecursiveMode, Watcher};

use crate::index::{CodeIndex, RefreshReport};
use crate::Result;

/// Quiet period after the last event before refreshing.
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(250);
/// The snapshot is written when nothing changed for this long, and when the watcher stops: it holds the whole index, which
/// is megabytes for each file somebody saves. It only spares the next start the reading of files; what it does not know
/// is read then.
const SAVE_AFTER: Duration = Duration::from_secs(30);
/// While files change all the time it is written this often.
const SAVE_AT_LEAST: Duration = Duration::from_secs(600);
/// Above this many changed paths in one batch, do a full refresh instead.
const FULL_REFRESH_THRESHOLD: usize = 512;

/// Running watcher. Dropping it stops watching (the worker thread exits shortly after).
pub struct IndexWatcher {
    watcher: Option<RecommendedWatcher>,
    /// Wakes the worker, which sleeps until something changes.
    wake: Sender<notify::Result<notify::Event>>,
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
        let _ = self.wake.send(Ok(notify::Event::default()));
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
        self.watch_saving(debounce, SAVE_AFTER, on_update)
    }

    fn watch_saving<F>(&self, debounce: Duration, save_after: Duration, on_update: F) -> Result<IndexWatcher>
    where
        F: Fn(&RefreshReport) + Send + 'static,
    {
        let (tx, rx) = mpsc::channel::<notify::Result<notify::Event>>();
        let wake = tx.clone();
        let mut watcher = notify::recommended_watcher(tx)?;
        watcher.watch(self.root(), RecursiveMode::Recursive)?;
        let stop = Arc::new(AtomicBool::new(false));
        let index = self.clone();
        let stop2 = stop.clone();
        let thread = std::thread::Builder::new()
            .name("mlc-index-watch".into())
            .spawn(move || {
                let mut unsaved = None;
                watch_loop(&index, rx, stop2, debounce, save_after, &mut unsaved, on_update);
                if unsaved.is_some() {
                    save(&index);
                }
            })
            .map_err(|e| crate::IndexError::io(self.root(), e))?;
        Ok(IndexWatcher { watcher: Some(watcher), wake, stop, thread: Some(thread) })
    }
}

fn save(index: &CodeIndex) {
    // Its folder is gone with the project.
    if !index.index_dir().is_dir() {
        return;
    }
    if let Err(e) = index.save() {
        tracing::warn!("mlc-index: failed to save snapshot: {e}");
    }
}

/// `unsaved`: the first and the last change the snapshot does not have.
fn watch_loop<F: Fn(&RefreshReport)>(
    index: &CodeIndex,
    rx: mpsc::Receiver<notify::Result<notify::Event>>,
    stop: Arc<AtomicBool>,
    debounce: Duration,
    save_after: Duration,
    unsaved: &mut Option<(Instant, Instant)>,
    on_update: F,
) {
    let max_wait = debounce * 8;
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let first = match *unsaved {
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some((first, last)) => {
                let due = (last + save_after).min(first + SAVE_AT_LEAST);
                rx.recv_timeout(due.saturating_duration_since(Instant::now()))
            }
        };
        let first = match first {
            Ok(ev) => ev,
            Err(RecvTimeoutError::Timeout) => {
                *unsaved = None;
                save(index);
                continue;
            }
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
        let whole = rescan || has_dir || paths.len() > FULL_REFRESH_THRESHOLD;
        let result = if whole { index.refresh_report() } else { index.update_paths(&paths, false) };
        match result {
            Ok(report) if report.changed() => {
                if whole {
                    // It saved what it found.
                    *unsaved = None;
                } else {
                    let now = Instant::now();
                    *unsaved = Some((unsaved.map_or(now, |(first, _)| first), now));
                }
                on_update(&report)
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("mlc-index: watch refresh failed: {e}"),
        }
        if disconnected {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SNAPSHOT_FILE;

    /// Files saved one after the other are in the index at once; the snapshot, which is all of the index, is written when
    /// it is quiet and at the end.
    #[test]
    fn the_snapshot_waits_until_it_is_quiet() {
        let home = tempfile::tempdir().unwrap();
        let (root, dir) = (home.path().join("p"), home.path().join("index"));
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a.rs"), "fn start() {}").unwrap();
        let index = CodeIndex::open(&dir, &root).unwrap();
        index.refresh().unwrap();
        let saved = || std::fs::read(dir.join(SNAPSHOT_FILE)).unwrap();
        let known = |name: &str| CodeIndex::open(&dir, &root).unwrap().search_symbols(name, 1).iter().any(|h| h.name == name);
        let (tx, rx) = mpsc::channel();
        let write = |name: &str| {
            std::fs::write(root.join("a.rs"), format!("fn {name}() {{}}")).unwrap();
            while !index.search_symbols(name, 1).iter().any(|h| h.name == name) {
                rx.recv_timeout(Duration::from_secs(20)).expect("the change is seen");
            }
        };

        let before = saved();
        let told = tx.clone();
        let watcher = index.watch_saving(Duration::from_millis(20), Duration::from_secs(600), move |_| told.send(()).unwrap()).unwrap();
        for name in ["one", "two", "three"] {
            write(name);
            assert!(saved() == before, "not written for each file");
        }
        watcher.stop();
        assert!(known("three"), "written at the end");

        let watcher = index.watch_saving(Duration::from_millis(20), Duration::from_millis(100), move |_| tx.send(()).unwrap()).unwrap();
        write("four");
        let until = Instant::now() + Duration::from_secs(20);
        while !known("four") {
            assert!(Instant::now() < until, "written when it is quiet");
            std::thread::sleep(Duration::from_millis(20));
        }
        watcher.stop();
    }
}
