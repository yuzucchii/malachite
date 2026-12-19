//! Updates in the store (docs/specs/updates.md §8, §9): the status reducer, the sub-zero release slice and
//! notices, the stale-daemon signal, and the update flows on the mock (gpui TestAppContext).

use futures::channel::{mpsc, oneshot};
use gpui::{Entity, Task, TestAppContext};
use mlc_protocol::subzero::*;
use mlc_protocol::*;
use mlc_ui_state::*;
use parking_lot::Mutex;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

fn status(phase: UpdatePhase) -> UpdateStatus { UpdateStatus { feed_configured: true, installed_mode: true, phase, ..Default::default() } }

fn release(id: &str, installed_ms: u64, active: bool, previous: bool) -> ReleaseInfo {
    ReleaseInfo {
        id: id.into(),
        version: id.split('+').next().unwrap().into(),
        commit: "c".into(),
        channel: "stable".into(),
        status: if active { ReleaseStatus::Active } else { ReleaseStatus::Good },
        active,
        previous,
        installed_ms,
        ..Default::default()
    }
}

fn mlcd(stale: bool) -> DaemonInfo {
    DaemonInfo {
        name: "mlcd".into(),
        path: PathBuf::from("/d/mlcd.bash"),
        enabled: true,
        header: DaemonHeader::default(),
        running: None,
        restarts: 0,
        last_exit: None,
        stale,
        binary: None,
    }
}

fn sz(ev: SzEvent) -> Event { Event::Subzero(ev) }

// ───────────────────────────── the plain state ─────────────────────────────

#[test]
fn update_changed_replaces_the_status_and_identical_ones_are_not_changes() {
    let mut s = StoreState::new();
    assert_eq!(s.update, UpdateStatus::default());
    assert!(!s.update_ready() && !s.update_busy());

    let rev = s.revision;
    s.apply(&Event::UpdateChanged(status(UpdatePhase::Checking)));
    assert!(s.revision > rev && s.update_busy());
    let meta = s.meta_revision;
    let rev = s.revision;
    s.apply(&Event::UpdateChanged(status(UpdatePhase::Checking)));
    assert_eq!(s.revision, rev, "the same status is not news");
    s.apply(&Event::UpdateChanged(status(UpdatePhase::Downloading { done: 1, total: 4 })));
    assert!(s.update_busy());
    assert_eq!(s.meta_revision, meta, "download progress does not wake the sidebar");

    let staged = ReleaseSummary { id: "0.2.0+a".into(), version: "0.2.0".into(), ..Default::default() };
    s.apply(&Event::UpdateChanged(UpdateStatus { staged: Some(staged.clone()), ..status(UpdatePhase::Staged) }));
    assert!(s.update_ready() && !s.update_busy());
    s.apply(&Event::UpdateChanged(UpdateStatus { staged: Some(staged), ..status(UpdatePhase::Applying) }));
    assert!(!s.update_ready() && s.update_busy(), "nothing to press while it applies");
}

#[test]
fn releases_are_listed_newest_first_with_one_active_and_one_previous() {
    let mut s = StoreState::new();
    s.apply(&sz(SzEvent::ReleaseChanged(release("0.1.0+a", 10, true, false))));
    assert_eq!(s.subzero.link, SubzeroLink::Connected);
    let rev = s.subzero.revision;
    s.apply(&sz(SzEvent::ReleaseChanged(release("0.1.0+a", 10, true, false))));
    assert_eq!(s.subzero.revision, rev, "an identical report is not a change");

    s.apply(&sz(SzEvent::ReleaseChanged(release("0.2.0+b", 20, true, false))));
    s.apply(&sz(SzEvent::ReleaseChanged(release("0.1.0+a", 10, false, true))));
    let ids: Vec<_> = s.subzero.releases.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["0.2.0+b", "0.1.0+a"]);
    assert_eq!(s.subzero.active_release().unwrap().id, "0.2.0+b");
    assert_eq!(s.subzero.previous_release().unwrap().id, "0.1.0+a");
    assert_eq!(s.subzero.releases.iter().filter(|r| r.active).count(), 1);

    // A newer activation takes both flags over.
    s.apply(&sz(SzEvent::ReleaseChanged(release("0.3.0+c", 30, true, false))));
    s.apply(&sz(SzEvent::ReleaseChanged(release("0.2.0+b", 20, false, true))));
    assert_eq!(s.subzero.active_release().unwrap().id, "0.3.0+c");
    assert_eq!(s.subzero.previous_release().unwrap().id, "0.2.0+b");
    assert!(!s.subzero.release("0.1.0+a").unwrap().previous);
}

#[test]
fn a_release_rollback_leaves_a_notice_and_goes_back() {
    let mut s = StoreState::new();
    s.apply(&sz(SzEvent::ReleaseChanged(release("0.1.0+a", 10, false, true))));
    s.apply(&sz(SzEvent::ReleaseChanged(release("0.2.0+b", 20, true, false))));
    assert!(s.subzero.release_rollback.is_none());

    s.apply(&sz(SzEvent::ReleaseRolledBack { from: "0.2.0+b".into(), to: "0.1.0+a".into(), reason: "mlcd did not come up".into() }));
    let n = s.subzero.release_rollback.clone().unwrap();
    assert_eq!((n.from.as_str(), n.to.as_str(), n.reason.as_str()), ("0.2.0+b", "0.1.0+a", "mlcd did not come up"));
    assert_eq!(s.subzero.active_release().unwrap().id, "0.1.0+a");
    assert_eq!(s.subzero.release("0.2.0+b").unwrap().status, ReleaseStatus::Bad);
    assert!(!s.subzero.release("0.2.0+b").unwrap().active);

    assert!(s.update_subzero(|z| z.clear_release_rollback()));
    assert!(s.subzero.release_rollback.is_none());
    assert!(!s.update_subzero(|z| z.clear_release_rollback()), "dismissing twice changes nothing");
}

#[test]
fn a_rollback_of_a_release_nobody_listed_is_still_a_notice() {
    let mut s = StoreState::new();
    s.apply(&sz(SzEvent::ReleaseRolledBack { from: "x".into(), to: "y".into(), reason: "r".into() }));
    assert!(s.subzero.release_rollback.is_some());
    assert!(s.subzero.releases.is_empty());
}

#[test]
fn a_custom_ui_that_fell_back_is_announced_until_dismissed() {
    let mut s = StoreState::new();
    s.apply(&sz(SzEvent::UiFellBack { from: "custom".into(), to: "shipped".into(), reason: "needs api 3".into() }));
    let n = s.subzero.ui_fallback.clone().unwrap();
    assert_eq!((n.from.as_str(), n.to.as_str(), n.reason.as_str()), ("custom", "shipped", "needs api 3"));
    assert!(s.update_subzero(|z| z.clear_ui_fallback()));
    assert!(s.subzero.ui_fallback.is_none());
}

#[test]
fn a_stale_daemon_is_noticed_from_an_event_or_the_list_and_cleared_by_a_restart() {
    let mut s = StoreState::new();
    assert!(!s.daemon_is_stale());

    // From the list.
    s.update_subzero(|z| z.set_daemons(vec![mlcd(true)]));
    assert!(s.daemon_is_stale());
    s.update_subzero(|z| z.set_daemons(vec![mlcd(false)]));
    assert!(!s.daemon_is_stale());

    // From an event, for a daemon in the list: both agree.
    s.apply(&sz(SzEvent::DaemonStale { name: "mlcd".into(), running_since_ms: 1, binary_mtime_ms: 2 }));
    assert!(s.daemon_is_stale());
    assert!(s.subzero.daemon("mlcd").unwrap().stale);
    let rev = s.subzero.revision;
    s.apply(&sz(SzEvent::DaemonStale { name: "mlcd".into(), running_since_ms: 1, binary_mtime_ms: 2 }));
    assert_eq!(s.subzero.revision, rev, "the same notice twice is one change");

    // The restart: sub-zero reports the daemon without the flag.
    s.apply(&sz(SzEvent::DaemonChanged(mlcd(false))));
    assert!(!s.daemon_is_stale());
    assert!(s.subzero.stale_daemons.is_empty());

    // An event for a daemon the list does not have yet (the list is fetched later) still counts.
    let mut fresh = StoreState::new();
    fresh.apply(&sz(SzEvent::DaemonStale { name: "mlcd".into(), running_since_ms: 1, binary_mtime_ms: 2 }));
    assert!(fresh.daemon_is_stale());
    // ... and the list, when it arrives, is authoritative.
    fresh.update_subzero(|z| z.set_daemons(vec![mlcd(false)]));
    assert!(!fresh.daemon_is_stale());

    // Other daemons do not make mlcd stale.
    let mut other = StoreState::new();
    other.apply(&sz(SzEvent::DaemonStale { name: "docs-preview".into(), running_since_ms: 1, binary_mtime_ms: 2 }));
    assert!(!other.daemon_is_stale());
}

// ───────────────────────────── the store on the mock ─────────────────────────────

fn pump(cx: &mut TestAppContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
    for _ in 0..1000 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| done(s)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("condition not reached");
}

fn run<T: 'static>(cx: &mut TestAppContext, t: Task<T>) -> T {
    cx.run_until_parked();
    let out = cx.foreground_executor().block_test(t);
    cx.run_until_parked();
    out
}

fn mock() -> Arc<MockSource> { Arc::new(MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 })) }

fn ready(cx: &mut TestAppContext, src: Arc<MockSource>) -> Entity<AppStore> {
    // The mock finishes its fake work on threads of its own and wakes the scheduler from them.
    cx.executor().allow_parking();
    let store = cx.update(|cx| AppStore::init(src, cx));
    // The status is fetched on connect.
    pump(cx, &store, |s| s.connection.is_connected() && s.update.installed.is_some() && s.subzero.is_connected());
    store
}

#[gpui::test]
fn the_mock_starts_with_an_installed_release_settings_and_nothing_to_do(cx: &mut TestAppContext) {
    let store = ready(cx, mock());
    store.read_with(cx, |s, _| {
        assert!(s.can_update());
        assert!(s.update.installed_mode && s.update.feed_configured);
        assert_eq!(s.update.phase, UpdatePhase::Idle);
        assert!(s.update.available.is_none() && s.update.staged.is_none() && s.update.last_check_ms.is_none());
        let settings = s.update.settings.as_ref().unwrap();
        assert!(settings.url.is_some());
        assert_eq!((settings.channel.as_str(), settings.drain_minutes), ("stable", 10));
        // sub-zero lists the installed release, active.
        let active = s.subzero.active_release().unwrap();
        assert_eq!(Some(&active.id), s.update.installed.as_ref().map(|i| &i.id));
        assert!(!s.update_ready() && !s.update_busy());
        assert!(!s.daemon_is_stale());
    });
}

#[gpui::test]
fn check_download_and_apply_walk_through_the_flow(cx: &mut TestAppContext) {
    let store = ready(cx, mock());

    // Check: an available 0.2.0 with notes and what restarts.
    let t = store.update(cx, |s, cx| s.update_check(cx));
    run(cx, t).unwrap();
    pump(cx, &store, |s| s.update.available.is_some());
    store.read_with(cx, |s, _| {
        let a = s.update.available.as_ref().unwrap();
        assert_eq!(a.version, "0.2.0");
        assert!(a.notes.contains("0.2.0") && a.signed && a.download_bytes > 0);
        assert_eq!(a.changes, ["mlcd", "malachite-ui"]);
        assert_eq!(s.update.phase, UpdatePhase::Idle);
        assert!(s.update.last_check_ms.is_some());
        assert!(!s.update_ready());
    });

    // Download: progress, then staged and no longer "available".
    let t = store.update(cx, |s, cx| s.update_download(cx));
    run(cx, t).unwrap();
    pump(cx, &store, |s| s.update.phase == UpdatePhase::Staged);
    store.read_with(cx, |s, _| {
        assert_eq!(s.update.staged.as_ref().unwrap().version, "0.2.0");
        assert!(s.update.available.is_none());
        assert!(s.update_ready());
    });

    // Apply: the new release is installed, the old one is previous, the outcome says Applied.
    let installed_before = store.read_with(cx, |s, _| s.update.installed.clone().unwrap());
    let t = store.update(cx, |s, cx| s.update_apply(ApplyWhen::Now, cx));
    run(cx, t).unwrap();
    pump(cx, &store, |s| matches!(s.update.last_outcome, Some(UpdateOutcome::Applied { .. })));
    store.read_with(cx, |s, _| {
        assert_eq!(s.update.phase, UpdatePhase::Idle);
        assert_eq!(s.update.installed.as_ref().unwrap().version, "0.2.0");
        assert!(s.update.staged.is_none() && !s.update_ready());
        let Some(UpdateOutcome::Applied { id, .. }) = &s.update.last_outcome else { panic!("applied") };
        assert_eq!(id, &s.update.installed.as_ref().unwrap().id);
        assert_eq!(s.subzero.active_release().unwrap().version, "0.2.0");
        assert_eq!(s.subzero.previous_release().unwrap().id, installed_before.id);
    });

    // A second check finds nothing newer.
    let t = store.update(cx, |s, cx| s.update_check(cx));
    run(cx, t).unwrap();
    pump(cx, &store, |s| s.update.phase == UpdatePhase::Idle && s.update.last_check_ms.is_some());
    assert!(store.read_with(cx, |s, _| s.update.available.is_none()));
}

#[gpui::test]
fn a_rollback_goes_back_and_says_so(cx: &mut TestAppContext) {
    let store = ready(cx, mock());
    let old = store.read_with(cx, |s, _| s.update.installed.clone().unwrap());
    for step in 0..3 {
        let t = match step {
            0 => store.update(cx, |s, cx| s.update_check(cx)),
            1 => {
                pump(cx, &store, |s| s.update.available.is_some());
                store.update(cx, |s, cx| s.update_download(cx))
            }
            _ => {
                pump(cx, &store, |s| s.update_ready());
                store.update(cx, |s, cx| s.update_apply(ApplyWhen::Now, cx))
            }
        };
        run(cx, t).unwrap();
    }
    pump(cx, &store, |s| s.update.installed.as_ref().is_some_and(|i| i.version == "0.2.0") && s.update.phase == UpdatePhase::Idle);

    let t = store.update(cx, |s, cx| s.update_rollback(cx));
    run(cx, t).unwrap();
    store.read_with(cx, |s, _| {
        assert_eq!(s.update.installed.as_ref().unwrap().id, old.id);
        assert!(matches!(&s.update.last_outcome, Some(UpdateOutcome::RolledBack { to, .. }) if *to == old.id));
        assert_eq!(s.subzero.active_release().unwrap().id, old.id);
        assert_eq!(s.subzero.release_rollback.as_ref().unwrap().to, old.id);
    });

    // What sub-zero does: the release that was left is `previous` again, and marked bad, so there is nothing
    // safe to go back to: an error, reported (and `Roll back` is not offered, see the app's tests).
    store.read_with(cx, |s, _| {
        let previous = s.subzero.previous_release().expect("the release that was left");
        assert_eq!((previous.version.as_str(), previous.status), ("0.2.0", ReleaseStatus::Bad));
    });
    let t = store.update(cx, |s, cx| s.update_rollback(cx));
    let err = run(cx, t).unwrap_err();
    assert!(err.contains("marked bad"), "{err}");
    assert!(store.read_with(cx, |s, _| s.last_error.as_deref().is_some_and(|e| e.contains("marked bad"))));
}

#[gpui::test]
fn the_wrong_step_is_refused_and_reported(cx: &mut TestAppContext) {
    let store = ready(cx, mock());
    let t = store.update(cx, |s, cx| s.update_download(cx));
    let err = run(cx, t).unwrap_err();
    assert!(err.contains("no release is available to download"), "{err}");
    assert!(store.read_with(cx, |s, _| s.last_error.is_some()), "a download that cannot start is a toast");
    store.update(cx, |s, cx| s.clear_error(cx));
    let t = store.update(cx, |s, cx| s.update_apply(ApplyWhen::Now, cx));
    assert!(run(cx, t).unwrap_err().contains("no release is staged"));
    assert_eq!(store.read_with(cx, |s, _| s.update.phase.clone()), UpdatePhase::Idle);
}

#[gpui::test]
fn a_check_without_a_feed_returns_the_error_and_does_not_toast(cx: &mut TestAppContext) {
    let src = mock();
    let store = ready(cx, src);
    let t = store.update(cx, |s, cx| s.set_setting("updates.url".into(), serde_json::json!(""), cx));
    run(cx, t).unwrap();
    let t = store.update(cx, |s, cx| s.update_check(cx));
    let err = run(cx, t).unwrap_err();
    assert!(err.contains("no update feed is configured") && err.contains("updates.url"), "{err}");
    store.read_with(cx, |s, _| assert!(s.last_error.is_none(), "returned to the caller, not toasted: {:?}", s.last_error));

    // The status says so too, and has no settings url.
    let t = store.update(cx, |s, cx| s.update_status(cx));
    run(cx, t).unwrap();
    store.read_with(cx, |s, _| {
        assert!(!s.update.feed_configured);
        assert!(s.update.settings.as_ref().unwrap().url.is_none());
    });
}

#[gpui::test]
fn cancel_stops_a_check(cx: &mut TestAppContext) {
    // Slow enough that the check is still running when it is cancelled.
    let src = Arc::new(MockSource::with_options(MockOptions { word_delay: Duration::from_millis(100), seed_demo: true, permission_every: 0 }));
    let store = ready(cx, src);
    let t = store.update(cx, |s, cx| s.update_check(cx));
    run(cx, t).unwrap();
    assert_eq!(store.read_with(cx, |s, _| s.update.phase.clone()), UpdatePhase::Checking);
    let t = store.update(cx, |s, cx| s.update_cancel(cx));
    run(cx, t).unwrap();
    assert_eq!(store.read_with(cx, |s, _| s.update.phase.clone()), UpdatePhase::Idle);
    // The cancelled check never reports a release.
    std::thread::sleep(Duration::from_millis(700));
    cx.run_until_parked();
    store.read_with(cx, |s, _| assert!(s.update.available.is_none() && s.update.last_check_ms.is_none()));
}

#[gpui::test]
fn a_download_reports_progress_before_it_is_staged(cx: &mut TestAppContext) {
    let src = Arc::new(MockSource::with_options(MockOptions { word_delay: Duration::from_millis(15), seed_demo: true, permission_every: 0 }));
    let store = ready(cx, src);
    let t = store.update(cx, |s, cx| s.update_check(cx));
    run(cx, t).unwrap();
    pump(cx, &store, |s| s.update.available.is_some());
    let t = store.update(cx, |s, cx| s.update_download(cx));
    run(cx, t).unwrap();
    let mut seen = Vec::new();
    for _ in 0..2000 {
        cx.run_until_parked();
        let phase = store.read_with(cx, |s, _| s.update.phase.clone());
        if let UpdatePhase::Downloading { done, total } = phase {
            assert!(done <= total);
            if seen.last() != Some(&done) {
                seen.push(done);
            }
        }
        if phase == UpdatePhase::Staged {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(seen.len() >= 2, "progress was visible: {seen:?}");
    assert!(seen.windows(2).all(|w| w[0] < w[1]), "monotonic: {seen:?}");
    assert_eq!(store.read_with(cx, |s, _| s.update.phase.clone()), UpdatePhase::Staged);
}

/// The mock, except that the answer to `UpdateCheck` is held until the test lets it go (and is made up by
/// the test): to make an answer arrive after a newer event.
struct Gate {
    inner: Arc<MockSource>,
    held: Mutex<Option<(oneshot::Receiver<()>, UpdateStatus)>>,
}

impl DataSource for Gate {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        if matches!(request, Request::UpdateCheck)
            && let Some((rx, late)) = self.held.lock().take()
        {
            return Box::pin(async move {
                let _ = rx.await;
                Ok(Response::Update(late))
            });
        }
        self.inner.call(request)
    }
    fn events(&self) -> mpsc::UnboundedReceiver<SourceEvent> { self.inner.events() }
    fn connection_state(&self) -> ConnectionState { self.inner.connection_state() }
    fn name(&self) -> &'static str { "gate" }
    fn daemon_build(&self) -> Option<BuildInfo> { self.inner.daemon_build() }
}

#[gpui::test]
fn a_late_answer_never_rolls_the_status_back(cx: &mut TestAppContext) {
    let inner = mock();
    let (open, rx) = oneshot::channel();
    let late = status(UpdatePhase::Checking);
    let src = Arc::new(Gate { inner: inner.clone(), held: Mutex::new(Some((rx, late))) });
    let store = cx.update(|cx| AppStore::init(src, cx));
    pump(cx, &store, |s| s.connection.is_connected() && s.update.installed.is_some());

    let t = store.update(cx, |s, cx| s.update_check(cx));
    cx.run_until_parked();
    // While the answer is on its way, the daemon says it is further along.
    let newer = UpdateStatus { last_check_ms: Some(123), ..status(UpdatePhase::Idle) };
    inner.emit(Event::UpdateChanged(newer.clone()));
    pump(cx, &store, |s| s.update.last_check_ms == Some(123));
    open.send(()).unwrap();
    run(cx, t).unwrap();
    store.read_with(cx, |s, _| assert_eq!(s.update, newer, "the older answer was dropped"));
}

#[gpui::test]
fn an_answer_with_nothing_newer_is_applied(cx: &mut TestAppContext) {
    let inner = mock();
    let (open, rx) = oneshot::channel();
    let late = UpdateStatus { last_check_ms: Some(77), ..status(UpdatePhase::Idle) };
    let src = Arc::new(Gate { inner, held: Mutex::new(Some((rx, late.clone()))) });
    let store = cx.update(|cx| AppStore::init(src, cx));
    pump(cx, &store, |s| s.connection.is_connected() && s.update.installed.is_some());
    let t = store.update(cx, |s, cx| s.update_check(cx));
    open.send(()).unwrap();
    run(cx, t).unwrap();
    store.read_with(cx, |s, _| assert_eq!(s.update, late));
}

#[gpui::test]
fn restart_daemon_goes_to_sub_zero_as_a_restart_of_mlcd(cx: &mut TestAppContext) {
    let src = mock();
    let store = ready(cx, src);
    let before = store.read_with(cx, |s, _| s.subzero.daemon("mlcd").unwrap().restarts);
    let t = store.update(cx, |s, cx| s.restart_daemon(cx));
    run(cx, t).unwrap();
    store.read_with(cx, |s, _| {
        assert!(s.last_error.is_none());
        assert_eq!(s.subzero.daemon("mlcd").unwrap().restarts, before + 1, "sub-zero restarted mlcd, not another daemon");
        assert_eq!(s.subzero.daemon("docs-preview").unwrap().restarts, 0);
    });
}

#[gpui::test]
fn notices_can_be_dismissed_through_the_store(cx: &mut TestAppContext) {
    let src = mock();
    let store = ready(cx, src.clone());
    src.emit(Event::Subzero(SzEvent::UiFellBack { from: "a".into(), to: "b".into(), reason: "r".into() }));
    src.emit(Event::Subzero(SzEvent::ReleaseRolledBack { from: "a".into(), to: "b".into(), reason: "r".into() }));
    pump(cx, &store, |s| s.subzero.ui_fallback.is_some() && s.subzero.release_rollback.is_some());
    store.update(cx, |s, cx| {
        s.dismiss_ui_fallback(cx);
        s.dismiss_release_rollback(cx);
    });
    store.read_with(cx, |s, _| assert!(s.subzero.ui_fallback.is_none() && s.subzero.release_rollback.is_none()));
}

// ───────────────────────────── the mock answers like mlcd ─────────────────────────────

fn mock_without_agents() -> Arc<MockSource> {
    Arc::new(MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: false, permission_every: 0 }))
}

fn refusal(src: &MockSource, request: Request) -> String {
    match futures::executor::block_on(src.call(request)) {
        Err(e) => e,
        Ok(r) => panic!("expected a refusal, got {r:?}"),
    }
}

/// mlcd (tests `download_without_anything_available_is_not_found` and `apply_needs_a_staged_release_and_sub_zero`
/// in mlc-daemon): nothing to download and nothing staged are `NotFound`, the code the store's `is_not_found`
/// looks for.
#[test]
fn nothing_to_download_and_nothing_staged_are_not_found_like_in_the_daemon() {
    let src = mock();
    for request in [Request::UpdateDownload, Request::UpdateApply { when: ApplyWhen::Now }, Request::UpdateApply { when: ApplyWhen::WhenIdle }] {
        let e = refusal(&src, request.clone());
        assert!(is_not_found(&e), "the daemon answers NotFound to {request:?}, the mock answered: {e}");
    }
}

/// The schema the mock's releases claim is the real one (the mock cannot depend on the store itself).
#[test]
fn the_mock_claims_the_schema_of_the_real_store() {
    let src = mock();
    let Ok(Response::Update(st)) = futures::executor::block_on(src.call(Request::UpdateStatus)) else { panic!() };
    assert_eq!(st.installed.unwrap().store_schema, mlc_store::SCHEMA_VERSION);
}

/// The states a fresh mock cannot show are reachable through two settings.
#[test]
fn a_development_build_and_a_build_without_keys_can_be_shown_on_the_mock() {
    let src = mock();
    let status = |src: &MockSource| match futures::executor::block_on(src.call(Request::UpdateStatus)) {
        Ok(Response::Update(st)) => st,
        other => panic!("{other:?}"),
    };
    let fresh = status(&src);
    assert!(fresh.installed_mode && fresh.trusted_keys == 1 && fresh.feed_configured, "documented defaults: {fresh:?}");
    let set = |key: &str, value: serde_json::Value| futures::executor::block_on(src.call(Request::SetSetting { key: key.into(), value })).unwrap();
    set("mock.trusted_keys", serde_json::json!(0));
    assert_eq!(status(&src).trusted_keys, 0);
    set("mock.dev_build", serde_json::json!(true));
    let dev = status(&src);
    assert!(!dev.installed_mode && dev.installed.is_none(), "{dev:?}");
    for request in [Request::UpdateCheck, Request::UpdateDownload, Request::UpdateApply { when: ApplyWhen::Now }, Request::UpdateRollback] {
        let e = refusal(&src, request.clone());
        assert!(e.starts_with("Unavailable:") && e.contains("development build"), "{request:?}: {e}");
    }
}

/// `Apply { WhenIdle }` honours the agents: with a busy one nothing happens (like mlcd), `Cancel` withdraws the
/// request, and with none busy it applies at once.
#[gpui::test]
fn apply_when_idle_waits_for_busy_agents_and_cancel_withdraws_it(cx: &mut TestAppContext) {
    let src = mock();
    let store = ready(cx, src);
    assert!(store.read_with(cx, |s, _| s.agents.values().any(|a| a.state.lifecycle() == mlc_protocol::lifecycle::Lifecycle::Busy)), "the demo has a busy agent");
    for step in 0..2 {
        let t = if step == 0 {
            store.update(cx, |s, cx| s.update_check(cx))
        } else {
            pump(cx, &store, |s| s.update.available.is_some());
            store.update(cx, |s, cx| s.update_download(cx))
        };
        run(cx, t).unwrap();
    }
    pump(cx, &store, |s| s.update_ready());
    let t = store.update(cx, |s, cx| s.update_apply(ApplyWhen::WhenIdle, cx));
    run(cx, t).unwrap();
    std::thread::sleep(Duration::from_millis(400));
    cx.run_until_parked();
    assert_eq!(store.read_with(cx, |s, _| s.update.phase.clone()), UpdatePhase::Staged, "a busy agent keeps it waiting");
    let t = store.update(cx, |s, cx| s.update_cancel(cx));
    run(cx, t).unwrap();
    std::thread::sleep(Duration::from_millis(400));
    cx.run_until_parked();
    assert!(store.read_with(cx, |s, _| s.update.installed.as_ref().is_some_and(|i| i.version != "0.2.0")), "withdrawn: nothing was applied");
}

#[gpui::test]
fn apply_when_idle_applies_at_once_when_no_agent_is_busy(cx: &mut TestAppContext) {
    let store = ready(cx, mock_without_agents());
    for step in 0..2 {
        let t = if step == 0 {
            store.update(cx, |s, cx| s.update_check(cx))
        } else {
            pump(cx, &store, |s| s.update.available.is_some());
            store.update(cx, |s, cx| s.update_download(cx))
        };
        run(cx, t).unwrap();
    }
    pump(cx, &store, |s| s.update_ready());
    let t = store.update(cx, |s, cx| s.update_apply(ApplyWhen::WhenIdle, cx));
    run(cx, t).unwrap();
    pump(cx, &store, |s| s.update.installed.as_ref().is_some_and(|i| i.version == "0.2.0") && s.update.phase == UpdatePhase::Idle);
}
