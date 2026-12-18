//! Build compatibility, the banner and capability gating (docs/specs/updates.md §3, §9): the plain state
//! (matrix), and the store on gpui's TestAppContext with a daemon whose build changes between connections.

use futures::channel::mpsc;
use gpui::{Entity, TestAppContext};
use mlc_protocol::build::{self, caps};
use mlc_protocol::subzero::{DaemonHeader, DaemonInfo, SzEvent};
use mlc_protocol::*;
use mlc_ui_state::*;
use parking_lot::Mutex;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

fn daemon(api: u32, min_peer_api: u32, provides: &[&str]) -> BuildInfo {
    BuildInfo { api, min_peer_api, caps: provides.iter().map(|c| c.to_string()).collect(), ..build::current("mlcd") }
}

fn app(api: u32, min_peer_api: u32) -> BuildInfo { BuildInfo { api, min_peer_api, ..build::current("malachite-ui") } }

fn connected(daemon_build: Option<BuildInfo>) -> StoreState {
    let mut s = StoreState::new();
    assert!(s.set_connection(ConnectionState::Connected));
    s.learn_daemon_build(daemon_build);
    s
}

const TEN: [ManageAction; 10] = [
    ManageAction::RenameThread,
    ManageAction::DeleteThread,
    ManageAction::DeleteMessage,
    ManageAction::ClearRoom,
    ManageAction::UpdateAgent,
    ManageAction::RemoveAgent,
    ManageAction::ForkRoom,
    ManageAction::ListFiles,
    ManageAction::ReadFile,
    ManageAction::Outline,
];

fn mlcd_info(stale: bool) -> DaemonInfo {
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

// ───────────────────────────── the plain state ─────────────────────────────

#[test]
fn this_builds_daemon_fits_and_says_nothing() {
    let s = connected(Some(build::current("mlcd")));
    assert_eq!(s.compat(), Compat::Ok);
    assert_eq!(s.compat_banner(), None);
    assert_eq!(s.self_build().component, "malachite-ui", "the default identity is this app's");
}

#[test]
fn the_banner_matrix() {
    // (the app, the daemon) -> compat, banner action
    let cases: Vec<(BuildInfo, Option<BuildInfo>, &str, BannerAction)> = vec![
        // The daemon predates the handshake.
        (app(1, 1), None, "unknown", BannerAction::RestartDaemon),
        // It is older than this app tolerates.
        (app(2, 2), Some(daemon(1, 1, caps::DAEMON)), "too_old_peer", BannerAction::RestartDaemon),
        // This app is older than the daemon tolerates.
        (app(1, 1), Some(daemon(3, 3, caps::DAEMON)), "too_old_self", BannerAction::RelaunchUi),
        // Both windows hold, features are missing.
        (app(1, 1), Some(daemon(1, 1, &[caps::MANAGE_V1])), "degraded", BannerAction::RestartDaemon),
    ];
    for (me, peer, kind, action) in cases {
        let mut s = connected(peer);
        s.set_self_build(me);
        let compat = s.compat();
        let got = match &compat {
            Compat::PeerUnknown => "unknown",
            Compat::PeerTooOld { .. } => "too_old_peer",
            Compat::SelfTooOld { .. } => "too_old_self",
            Compat::Degraded { .. } => "degraded",
            Compat::Ok => "ok",
        };
        assert_eq!(got, kind);
        let banner = s.compat_banner().unwrap_or_else(|| panic!("{kind}: a banner"));
        assert_eq!(banner.action, action, "{kind}");
        assert_eq!(banner.severity, BannerSeverity::Warning, "{kind}");
        assert_eq!(Some(banner.message), compat.summary("mlcd"), "{kind}: the text is Compat::summary");
    }
}

#[test]
fn a_degraded_banner_names_what_is_missing() {
    let s = connected(Some(daemon(1, 1, &[caps::MANAGE_V1, caps::BUILD_INFO])));
    let banner = s.compat_banner().unwrap();
    for cap in [caps::CHANNEL_ICONS, caps::UPDATES_V1] {
        assert!(banner.message.contains(cap), "{}", banner.message);
    }
    assert!(!banner.message.contains(caps::MANAGE_V1));
}

#[test]
fn no_banner_without_a_connection() {
    let mut s = StoreState::new();
    s.learn_daemon_build(None);
    assert_eq!(s.compat(), Compat::PeerUnknown);
    assert_eq!(s.compat_banner(), None, "nobody to be incompatible with while connecting");
    s.set_connection(ConnectionState::Connected);
    assert!(s.compat_banner().is_some());
    s.set_connection(ConnectionState::Disconnected { error: "gone".into() });
    assert_eq!(s.compat_banner(), None);
}

#[test]
fn a_stale_daemon_gets_an_info_banner_only_when_everything_else_fits() {
    let mut s = connected(Some(build::current("mlcd")));
    s.apply(&Event::Subzero(SzEvent::DaemonChanged(mlcd_info(true))));
    let banner = s.compat_banner().unwrap();
    assert_eq!((banner.severity, banner.action), (BannerSeverity::Info, BannerAction::RestartDaemon));
    assert!(banner.message.contains("restart"), "{}", banner.message);

    // A compatibility problem outranks it (and restarting fixes both).
    s.learn_daemon_build(Some(daemon(1, 1, &[])));
    assert_eq!(s.compat_banner().unwrap().severity, BannerSeverity::Warning);

    // The restart reports a fresh daemon: the banner goes away.
    s.learn_daemon_build(Some(build::current("mlcd")));
    s.apply(&Event::Subzero(SzEvent::DaemonChanged(mlcd_info(false))));
    assert_eq!(s.compat_banner(), None);
}

#[test]
fn banner_for_is_a_pure_function() {
    assert_eq!(banner_for(&Compat::Ok, false), None);
    assert_eq!(banner_for(&Compat::SelfTooOld { need: 2, have: 1 }, true).unwrap().action, BannerAction::RelaunchUi);
    assert_eq!(banner_for(&Compat::Ok, true).unwrap().severity, BannerSeverity::Info);
}

#[test]
fn setting_the_self_build_changes_the_verdict_once() {
    let mut s = connected(Some(build::current("mlcd")));
    let rev = s.revision;
    assert!(!s.set_self_build(build::current("malachite-ui")), "the default is not news");
    assert_eq!(s.revision, rev);
    assert!(s.set_self_build(app(9, 9)));
    assert!(s.revision > rev);
    assert_eq!(s.compat(), Compat::PeerTooOld { need: 9, have: 1 });
    assert!(!s.set_self_build(app(9, 9)));
}

#[test]
fn learning_the_same_build_again_is_not_a_change() {
    let mut s = connected(Some(build::current("mlcd")));
    let (rev, meta) = (s.revision, s.meta_revision);
    assert!(!s.learn_daemon_build(Some(build::current("mlcd"))));
    assert_eq!((s.revision, s.meta_revision), (rev, meta));
    assert!(s.learn_daemon_build(None));
    assert!(s.meta_revision > meta);
}

// ───────────────────────────── capability gating ─────────────────────────────

#[test]
fn a_daemon_with_a_build_is_believed() {
    // Everything the daemon provides.
    let s = connected(Some(build::current("mlcd")));
    assert!(ManageAction::ALL.iter().all(|a| s.can(*a)));

    // The ten but not the later icons.
    let s = connected(Some(daemon(1, 1, &[caps::MANAGE_V1])));
    assert!(TEN.iter().all(|a| s.can(*a)));
    assert!(!s.can(ManageAction::SetChannelIcon));

    // Icons without the ten (odd, but the capabilities are independent).
    let s = connected(Some(daemon(1, 1, &[caps::CHANNEL_ICONS])));
    assert!(TEN.iter().all(|a| !s.can(*a)));
    assert!(s.can(ManageAction::SetChannelIcon));

    // Nothing.
    let s = connected(Some(daemon(1, 1, &[])));
    assert!(ManageAction::ALL.iter().all(|a| !s.can(*a)));
}

#[test]
fn the_capability_of_each_action() {
    for a in TEN {
        assert_eq!(a.capability(), caps::MANAGE_V1, "{a:?}");
    }
    assert_eq!(ManageAction::SetChannelIcon.capability(), caps::CHANNEL_ICONS);
}

#[test]
fn a_daemon_without_a_build_keeps_the_old_optimistic_default() {
    let s = connected(None);
    assert!(ManageAction::ALL.iter().all(|a| s.can(*a)), "until a probe or a refusal says otherwise");
    assert!(StoreState::new().can(ManageAction::ForkRoom));
}

#[test]
fn updates_are_offered_only_by_a_daemon_that_provides_them() {
    assert!(connected(Some(build::current("mlcd"))).can_update());
    assert!(!connected(Some(daemon(1, 1, &[caps::MANAGE_V1]))).can_update());
    assert!(!connected(None).can_update());
}

#[test]
fn an_older_daemons_update_status_does_not_linger() {
    let mut s = connected(Some(build::current("mlcd")));
    s.apply(&Event::UpdateChanged(UpdateStatus { feed_configured: true, ..Default::default() }));
    assert!(s.update.feed_configured);
    s.learn_daemon_build(Some(daemon(1, 1, &[caps::MANAGE_V1])));
    assert_eq!(s.update, UpdateStatus::default());
}

// ───────────────────────────── the store, across connections ─────────────────────────────

/// A daemon (the mock's data) whose reported build can change, and that counts the capability probes
/// (`ListFiles`) it receives.
struct Switchable {
    inner: MockSource,
    build: Mutex<Option<BuildInfo>>,
    subs: Mutex<Vec<mpsc::UnboundedSender<SourceEvent>>>,
    probes: AtomicUsize,
    update_status: AtomicUsize,
}

impl Switchable {
    fn new(build: Option<BuildInfo>) -> Arc<Self> {
        let inner = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
        Arc::new(Self { inner, build: Mutex::new(build), subs: Default::default(), probes: AtomicUsize::new(0), update_status: AtomicUsize::new(0) })
    }

    fn send(&self, ev: SourceEvent) {
        for tx in self.subs.lock().iter() {
            let _ = tx.unbounded_send(ev.clone());
        }
    }

    /// The daemon went away and came back as `build`.
    fn reconnect_as(&self, build: Option<BuildInfo>) {
        self.send(SourceEvent::Connection(ConnectionState::Disconnected { error: "gone".into() }));
        *self.build.lock() = build;
        self.send(SourceEvent::Connection(ConnectionState::Connected));
    }
}

impl DataSource for Switchable {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        match &request {
            Request::ListFiles { .. } => {
                self.probes.fetch_add(1, Ordering::SeqCst);
            }
            Request::UpdateStatus => {
                self.update_status.fetch_add(1, Ordering::SeqCst);
            }
            _ => {}
        }
        self.inner.call(request)
    }
    fn events(&self) -> mpsc::UnboundedReceiver<SourceEvent> {
        let (tx, rx) = mpsc::unbounded();
        let _ = tx.unbounded_send(SourceEvent::Connection(ConnectionState::Connected));
        self.subs.lock().push(tx);
        rx
    }
    fn connection_state(&self) -> ConnectionState { ConnectionState::Connected }
    fn name(&self) -> &'static str { "switchable" }
    fn daemon_build(&self) -> Option<BuildInfo> { self.build.lock().clone() }
}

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

#[gpui::test]
fn the_mock_is_a_complete_daemon_and_nothing_is_probed(cx: &mut TestAppContext) {
    let src = Switchable::new(Some(build::current("mlcd")));
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.connection.is_connected() && s.categories.len() == 2);
    cx.run_until_parked();
    store.read_with(cx, |s, _| {
        assert!(s.daemon_build.is_some());
        assert_eq!(s.compat_banner(), None);
        assert!(ManageAction::ALL.iter().all(|a| s.can(*a)));
        assert!(s.can_update());
    });
    assert_eq!(src.probes.load(Ordering::SeqCst), 0, "a daemon that reported its build is not probed");
    assert_eq!(src.update_status.load(Ordering::SeqCst), 1, "the update status is fetched on connect");
}

#[gpui::test]
fn a_real_mock_source_reports_full_capabilities(cx: &mut TestAppContext) {
    let src = Arc::new(MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 }));
    let store = cx.update(|cx| AppStore::init(src, cx));
    pump(cx, &store, |s| s.connection.is_connected() && s.daemon_build.is_some());
    store.read_with(cx, |s, _| {
        let b = s.daemon_build.as_ref().unwrap();
        assert!(caps::DAEMON.iter().all(|c| b.provides(c)));
        assert_eq!(b.store_schema, 4);
        assert_eq!(s.compat_banner(), None);
    });
}

#[gpui::test]
fn a_reconnect_reevaluates_the_banner_and_the_capabilities(cx: &mut TestAppContext) {
    // Connected to a daemon that has the ten requests but not the icons.
    let src = Switchable::new(Some(daemon(1, 1, &[caps::BUILD_INFO, caps::MANAGE_V1])));
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.connection.is_connected() && s.daemon_build.is_some());
    store.read_with(cx, |s, _| {
        assert!(s.can(ManageAction::ForkRoom) && !s.can(ManageAction::SetChannelIcon));
        let banner = s.compat_banner().unwrap();
        assert_eq!(banner.action, BannerAction::RestartDaemon);
        assert!(banner.message.contains(caps::CHANNEL_ICONS));
        assert!(!s.can_update());
    });
    assert_eq!(src.update_status.load(Ordering::SeqCst), 0, "no update service, no question");

    // Restarted from a newer binary: the banner is gone, icons and updates are on.
    src.reconnect_as(Some(build::current("mlcd")));
    pump(cx, &store, |s| s.connection.is_connected() && s.can(ManageAction::SetChannelIcon));
    store.read_with(cx, |s, _| {
        assert_eq!(s.compat_banner(), None);
        assert!(s.can_update());
    });
    assert_eq!(src.update_status.load(Ordering::SeqCst), 1);

    // Replaced by one that predates the handshake: unknown, and probed the old way (the mock answers NotFound).
    src.reconnect_as(None);
    pump(cx, &store, |s| s.connection.is_connected() && s.daemon_build.is_none() && s.compat_banner().is_some());
    store.read_with(cx, |s, _| {
        assert_eq!(s.compat(), Compat::PeerUnknown);
        assert_eq!(s.compat_banner().unwrap().action, BannerAction::RestartDaemon);
        assert!(ManageAction::ALL.iter().all(|a| s.can(*a)), "optimistic until a refusal says otherwise");
        assert!(!s.can_update());
    });
    pump(cx, &store, |_| src.probes.load(Ordering::SeqCst) == 1);
}

#[gpui::test]
fn a_daemon_that_is_too_new_for_the_app_asks_for_a_newer_app(cx: &mut TestAppContext) {
    let src = Switchable::new(Some(daemon(5, 5, caps::DAEMON)));
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.connection.is_connected() && s.daemon_build.is_some());
    store.read_with(cx, |s, _| {
        assert!(matches!(s.compat(), Compat::SelfTooOld { need: 5, have: 1 }));
        assert_eq!(s.compat_banner().unwrap().action, BannerAction::RelaunchUi);
    });
    // The app tells the store who it is (the build it runs): a newer one fits.
    store.update(cx, |s, cx| s.set_self_build(app(5, 1), cx));
    store.read_with(cx, |s, _| assert_eq!(s.compat_banner(), None));
}

#[gpui::test]
fn restarting_the_daemon_asks_sub_zero_and_the_new_connection_is_judged_again(cx: &mut TestAppContext) {
    let src = Switchable::new(None);
    let store = cx.update(|cx| AppStore::init(src.clone(), cx));
    pump(cx, &store, |s| s.connection.is_connected() && s.compat_banner().is_some());
    let t = store.update(cx, |s, cx| s.restart_daemon(cx));
    cx.run_until_parked();
    cx.foreground_executor().block_test(t).unwrap();
    // The mock's sub-zero restarted its `mlcd` daemon; the app would now reconnect to the upgraded daemon.
    src.reconnect_as(Some(build::current("mlcd")));
    pump(cx, &store, |s| s.connection.is_connected() && s.compat_banner().is_none());
}
