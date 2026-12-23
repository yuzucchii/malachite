//! What changed since the last look, from the system's own record (FSEvents). It is kept while Malachite does not run
//! too, so a look after a restart is as short as any other. Where there is no such record, everything is looked at.

use serde::{Deserialize, Serialize};
use std::path::Path;

/// A place in the record of one volume.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Mark {
    volume: String,
    id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Changed {
    /// Nobody knows: look at everything.
    Unknown,
    /// Folders (relative to the root) in which something changed; `true`: also anywhere below.
    Folders(Vec<(String, bool)>),
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn mark(_device: u64) -> Option<Mark> { None }

#[cfg(not(target_os = "macos"))]
pub(crate) fn since(_root: &Path, _mark: &Mark, _room: &Path) -> Changed { Changed::Unknown }

#[cfg(target_os = "macos")]
pub(crate) use mac::{mark, since};

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use objc2_core_foundation as cf;
    use objc2_core_services as fs;
    use std::collections::HashMap;
    use std::ffi::{CStr, c_void};
    use std::ptr::NonNull;
    use std::time::{Duration, Instant};

    /// Reading the record longer than this is no gain over looking at everything.
    const PATIENCE: Duration = Duration::from_secs(20);

    /// Where the record of the volume is now. Everything written before is in it.
    pub(crate) fn mark(device: u64) -> Option<Mark> {
        let device = libc::dev_t::try_from(device).ok()?;
        // SAFETY: plain questions to the system; the UUID is released with its owner.
        unsafe {
            let uuid = fs::FSEventsCopyUUIDForDevice(device)?;
            let volume = cf::CFUUID::new_string(None, Some(&uuid))?.to_string();
            Some(Mark { volume, id: fs::FSEventsGetCurrentEventId() })
        }
    }

    struct Heard {
        root: String,
        /// The folder made last (see [`since`]) until the record names it.
        last: Option<String>,
        folders: HashMap<String, bool>,
        lost: bool,
        done: bool,
    }

    impl Heard {
        fn event(&mut self, path: &[u8], flags: u32) {
            if flags & fs::kFSEventStreamEventFlagHistoryDone != 0 {
                self.done = true;
                return;
            }
            const LOST: u32 = fs::kFSEventStreamEventFlagUserDropped
                | fs::kFSEventStreamEventFlagKernelDropped
                | fs::kFSEventStreamEventFlagEventIdsWrapped
                | fs::kFSEventStreamEventFlagRootChanged
                | fs::kFSEventStreamEventFlagMount
                | fs::kFSEventStreamEventFlagUnmount;
            let deep = flags & fs::kFSEventStreamEventFlagMustScanSubDirs != 0;
            let Ok(path) = std::str::from_utf8(path) else {
                self.lost = true;
                return;
            };
            let below = path.trim_end_matches('/').strip_prefix(self.root.as_str()).filter(|r| r.is_empty() || r.starts_with('/'));
            match below {
                _ if flags & LOST != 0 => self.lost = true,
                Some(rel) if self.last.as_deref() == Some(rel.trim_start_matches('/')) => self.last = None,
                Some(rel) => *self.folders.entry(rel.trim_start_matches('/').to_string()).or_default() |= deep,
                // Something above the root: that is about the root only when everything below is meant.
                None => self.lost |= deep,
            }
        }
    }

    unsafe extern "C-unwind" fn hear(
        _stream: fs::ConstFSEventStreamRef,
        info: *mut c_void,
        n: usize,
        paths: NonNull<c_void>,
        flags: NonNull<fs::FSEventStreamEventFlags>,
        _ids: NonNull<fs::FSEventStreamEventId>,
    ) {
        // SAFETY: `info` is the `Heard` of `since`, which outlives the stream and is touched by nobody else while the run
        // loop of the same thread runs; the arrays have `n` entries.
        unsafe {
            let heard = &mut *info.cast::<Heard>();
            let paths = paths.as_ptr().cast::<*const libc::c_char>();
            for i in 0..n {
                heard.event(CStr::from_ptr(*paths.add(i)).to_bytes(), *flags.as_ptr().add(i));
            }
        }
    }

    /// A folder made now, gone again however the look ends. Something is in it: the record names the folder in which
    /// something happened.
    struct Last(std::path::PathBuf);

    impl Last {
        /// It and its path below `root`.
        fn new(root: &Path, room: &Path) -> Option<(Last, String)> {
            let last = Last(room.join(format!("at-{}", mlc_protocol::AgentId::new())));
            let rel = last.0.strip_prefix(root).ok()?.to_str()?.to_string();
            std::fs::create_dir(&last.0).and_then(|()| std::fs::write(last.0.join("x"), "")).ok()?;
            Some((last, rel))
        }
    }

    impl Drop for Last {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    /// What changed below `root` since `then`. Takes the calling thread's run loop: call it on a thread of its own.
    ///
    /// The record is written a moment after things happen, in batches that have no order inside. So a folder is made in
    /// `room` (below `root`) now, and the record is read until it names that one; then another, which can only be in a
    /// later batch. When that one is named, everything from before the first is there.
    pub(crate) fn since(root: &Path, then: &Mark, room: &Path) -> Changed {
        // The record has real paths (`/private/var`, never `/var`).
        let (Ok(root), Ok(room)) = (root.canonicalize(), room.canonicalize()) else { return Changed::Unknown };
        let (Some(name), Ok(md)) = (root.to_str(), std::fs::metadata(&root)) else { return Changed::Unknown };
        #[allow(clippy::cast_sign_loss)]
        let device = std::os::unix::fs::MetadataExt::dev(&md);
        if mark(device).is_none_or(|now| now.volume != then.volume || now.id < then.id) {
            return Changed::Unknown;
        }
        let Some((_first, rel)) = Last::new(&root, &room) else { return Changed::Unknown };
        let mut heard = Heard { root: name.to_string(), last: Some(rel), folders: HashMap::new(), lost: false, done: false };
        let mut second = None;
        // SAFETY: the stream is made, run and released here, on this thread's run loop; `heard` lives until after the
        // release and is reached only through the context's pointer while the loop runs.
        unsafe {
            let info: *mut Heard = &raw mut heard;
            let mut context = fs::FSEventStreamContext { version: 0, info: info.cast(), retain: None, release: None, copyDescription: None };
            let path = cf::CFString::from_str(name);
            let paths = cf::CFArray::from_objects(&[&*path]);
            let stream = fs::FSEventStreamCreate(
                None,
                Some(hear),
                &raw mut context,
                paths.as_opaque(),
                then.id,
                0.0,
                fs::kFSEventStreamCreateFlagNoDefer | fs::kFSEventStreamCreateFlagWatchRoot,
            );
            if stream.is_null() {
                return Changed::Unknown;
            }
            let (Some(run), Some(mode)) = (cf::CFRunLoop::current(), cf::kCFRunLoopDefaultMode) else {
                fs::FSEventStreamRelease(stream);
                return Changed::Unknown;
            };
            // A dispatch queue would need a second thread and a lock for the same few milliseconds.
            #[allow(deprecated)]
            fs::FSEventStreamScheduleWithRunLoop(stream, &run, mode);
            if fs::FSEventStreamStart(stream) {
                let end = Instant::now() + PATIENCE;
                while !(*info).lost && Instant::now() < end {
                    cf::CFRunLoop::run_in_mode(Some(mode), 0.05, true);
                    if !(*info).done || (*info).last.is_some() {
                        continue;
                    }
                    if second.is_some() {
                        break;
                    }
                    let Some((folder, rel)) = Last::new(&root, &room) else { break };
                    (second, (*info).last) = (Some(folder), Some(rel));
                }
                fs::FSEventStreamStop(stream);
            }
            fs::FSEventStreamInvalidate(stream);
            fs::FSEventStreamRelease(stream);
        }
        if heard.lost || !heard.done || heard.last.is_some() || second.is_none() { Changed::Unknown } else { Changed::Folders(heard.folders.into_iter().collect()) }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn now(p: &Path) -> Mark { mark(std::os::unix::fs::MetadataExt::dev(&std::fs::metadata(p).unwrap())).unwrap() }

        #[test]
        fn the_record_names_the_folders_that_changed() {
            let t = tempfile::tempdir().unwrap();
            for d in ["a/b", "c", "quiet"] {
                std::fs::create_dir_all(t.path().join(d)).unwrap();
            }
            std::thread::sleep(Duration::from_millis(300));
            let then = now(t.path());
            std::fs::write(t.path().join("a/b/new"), "x").unwrap();
            std::fs::write(t.path().join("c/old"), "x").unwrap();
            let changed = since(t.path(), &then, t.path());
            let Changed::Folders(f) = changed else { panic!("{changed:?}") };
            assert!(f.iter().any(|(p, _)| p == "a/b") && f.iter().any(|(p, _)| p == "c"), "{f:?}");
            assert!(!f.iter().any(|(p, _)| p == "quiet"), "{f:?}");
        }

        #[test]
        fn another_volume_or_a_lost_record_is_unknown() {
            let t = tempfile::tempdir().unwrap();
            let there = now(t.path());
            assert_eq!(since(t.path(), &Mark { volume: "another".into(), ..there.clone() }, t.path()), Changed::Unknown);
            assert_eq!(since(t.path(), &Mark { id: u64::MAX / 2, ..there }, t.path()), Changed::Unknown);
            let mut h = Heard { root: "/d".into(), last: Some("at".into()), folders: HashMap::new(), lost: false, done: false };
            h.event(b"/d/x/", 0);
            h.event(b"/d/x", fs::kFSEventStreamEventFlagMustScanSubDirs);
            h.event(b"/dx/y/", 0);
            assert_eq!((h.folders.clone(), h.lost), (HashMap::from([("x".to_string(), true)]), false));
            h.event(b"/", fs::kFSEventStreamEventFlagMustScanSubDirs | fs::kFSEventStreamEventFlagKernelDropped);
            assert!(h.lost);
        }
    }
}
