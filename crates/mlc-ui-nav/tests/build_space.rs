//! The row about the space of builds, on the mock: a level is chosen with a click and written, its estimate is there before,
//! details are chosen per language, a refusal is said, and nothing leaves the row in a narrow window.

use futures::channel::mpsc;
use gpui::{AppContext as _, Entity, Modifiers, ScrollHandle, TestAppContext, point, px};
use mlc_protocol::buildstore::*;
use mlc_protocol::{BuildInfo, BuildLevel, BuildRule, BuildsRequest, BuildsStatus, Request, Response};
use mlc_ui_kit::sweep::{Findings, Rig, mount_pane};
use mlc_ui_nav::BuildSpace;
use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, MockOptions, MockSource, SourceEvent};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

struct Daemon {
    mock: MockSource,
    refuse: AtomicBool,
}

impl DataSource for Daemon {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        if matches!(request, Request::SetSetting { .. }) && self.refuse.load(Ordering::SeqCst) {
            return Box::pin(async { Err("the settings table is read-only".to_string()) });
        }
        self.mock.call(request)
    }
    fn events(&self) -> mpsc::UnboundedReceiver<SourceEvent> { self.mock.events() }
    fn connection_state(&self) -> ConnectionState { self.mock.connection_state() }
    fn name(&self) -> &'static str { "mock" }
    fn daemon_build(&self) -> Option<BuildInfo> { self.mock.daemon_build() }
}

impl Daemon {
    fn status(&self) -> BuildsStatus {
        match futures::executor::block_on(self.mock.call(Request::Builds(BuildsRequest::Status))).unwrap() {
            Response::Builds(s) => s,
            other => panic!("{other:?}"),
        }
    }
}

fn start(cx: &mut TestAppContext) -> (Arc<Daemon>, Entity<AppStore>) {
    let mock = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let daemon = Arc::new(Daemon { mock, refuse: AtomicBool::new(false) });
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        AppStore::init(daemon.clone(), cx)
    });
    for _ in 0..600 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| s.can_compress_builds() && !s.agents.is_empty() && !s.categories.is_empty()) {
            return (daemon, store);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("not connected");
}

fn click(rig: &mut Rig<'_>, name: &str) {
    let r = rig.region(name).unwrap_or_else(|| panic!("`{name}` is not there"));
    rig.cx.simulate_click(point(r.bounds.origin.x + px(20.), r.bounds.center().y), Modifiers::none());
    rig.cx.run_until_parked();
}

/// The control of a detail is at the right of its row (or under its words).
fn pick(rig: &mut Rig<'_>, detail: &str, keys: &str) {
    let r = rig.region(&format!("builds:detail:{detail}")).unwrap_or_else(|| panic!("no `{detail}`"));
    rig.cx.simulate_click(point(r.bounds.right() - px(30.), r.bounds.center().y), Modifiers::none());
    rig.cx.run_until_parked();
    rig.cx.simulate_keystrokes(keys);
    rig.cx.run_until_parked();
}

#[gpui::test]
fn a_level_is_chosen_with_its_estimate_in_view(cx: &mut TestAppContext) {
    let (daemon, store) = start(cx);
    let (mut rig, _row) = mount_pane(cx, false, |_, cx| cx.new(|cx| BuildSpace::new(store.clone(), &ScrollHandle::new(), cx)));
    rig.resize(760., 900.);
    // It was not asked for: the row does, before anything is chosen.
    let e = daemon.status().estimate.expect("an estimate");
    assert!(e.bytes[0] > 0);
    for level in BuildLevel::ALL {
        assert!(rig.region(&format!("builds:about:{level}")).is_some(), "{level}");
    }
    assert_eq!(daemon.status().settings, BuildStoreSettings::default(), "looking changes nothing");

    click(&mut rig, "builds:level:small");
    assert_eq!(daemon.status().settings.all.level, Some(BuildLevel::Small));
    click(&mut rig, "builds:compress");
    assert!(daemon.status().saved() > 0);
    assert!(rig.region("builds:compress").is_none(), "nothing is left to compress");
    assert!(rig.region("builds:restore").is_some(), "how they come back is said");

    // Refused: said in a line, and the row shows what holds.
    daemon.refuse.store(true, Ordering::SeqCst);
    click(&mut rig, "builds:level:smallest");
    assert!(rig.region("builds:note").is_some());
    assert_eq!(daemon.status().settings.all.level, Some(BuildLevel::Small));
    daemon.refuse.store(false, Ordering::SeqCst);
    click(&mut rig, "builds:level:smallest");
    assert!(rig.region("builds:note").is_none());
    assert_eq!(daemon.status().settings.all.level, Some(BuildLevel::Smallest));
}

#[gpui::test]
fn details_are_chosen_for_all_builds_and_for_one_language(cx: &mut TestAppContext) {
    let (daemon, store) = start(cx);
    let (mut rig, _row) = mount_pane(cx, false, |_, cx| cx.new(|cx| BuildSpace::new(store.clone(), &ScrollHandle::new(), cx)));
    rig.resize(760., 1200.);
    assert!(rig.region("builds:detail:Limit").is_none(), "folded away");
    click(&mut rig, "builds:details");
    assert!(rig.region("builds:detail:Level").is_none(), "for all builds it is the level above");
    pick(&mut rig, "Limit", "down down enter");
    assert_eq!(daemon.status().settings.limit_gb, Some(20));
    pick(&mut rig, "DeleteAfter", "down enter");
    assert_eq!(daemon.status().settings.all.delete_after_days, Some(1));

    // "Language: rust", then the level "Fastest": nothing is left to choose about compressing.
    pick(&mut rig, "Scope", "down down down down enter");
    assert!(rig.region("builds:detail:Limit").is_none(), "a limit is for all builds together");
    pick(&mut rig, "Level", "down enter");
    let s = daemon.status().settings;
    assert_eq!(s.languages.get("rust"), Some(&BuildRule { level: Some(BuildLevel::Fastest), ..Default::default() }), "{s:?}");
    assert_eq!(s.level(), BuildLevel::Balanced);
    assert!(rig.region("builds:detail:CompressAfter").is_none() && rig.region("builds:detail:DeleteAfter").is_some());
}

#[gpui::test]
fn nothing_leaves_the_row(cx: &mut TestAppContext) {
    let (_daemon, store) = start(cx);
    let (mut rig, _row) = mount_pane(cx, false, |_, cx| cx.new(|cx| BuildSpace::new(store.clone(), &ScrollHandle::new(), cx)));
    rig.resize(760., 1600.);
    click(&mut rig, "builds:details");
    let mut found = Findings::default();
    for width in [320., 420., 560., 760., 1100.] {
        rig.resize(width, 1600.);
        let case = format!("{width}");
        let row = rig.region("builds:row").unwrap();
        let levels = rig.regions(&["builds:now", "builds:level:fastest", "builds:level:balanced", "builds:level:small", "builds:level:smallest", "builds:estimate", "builds:details"]);
        assert_eq!(levels.len(), 7);
        found.stacked(&case, &levels);
        let mut all = levels;
        all.extend(BuildLevel::ALL.iter().filter_map(|l| rig.region(&format!("builds:about:{l}"))));
        all.extend(rig.regions(&["builds:compress", "builds:estimate-again", "builds:detail:Scope", "builds:detail:CompressAfter", "builds:detail:Limit"]));
        assert_eq!(all.len(), 16);
        for part in &all {
            found.inside(&case, part, &row);
        }
        found.check("width", row.right() <= width + 0.5, || format!("{case}: {}", row.describe()));
    }
    found.assert_clean("the row about builds");
}
