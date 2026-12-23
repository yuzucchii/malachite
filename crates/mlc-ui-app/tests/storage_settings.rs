//! Settings → Storage on the real `init` + `MalachiteRoot` (headless): the disk, the recommendations, the rows by type and
//! by project, their lists, a cleaning with one yes, the cleaning by itself, the keyboard, and no part cut off at any size.
//! "The daemon" is the mock behind a wrapper that records what was asked. Finder is never opened: the test platform has no
//! `reveal_path`; `open_with_system` it records.

use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use futures::channel::mpsc;
use gpui::{Entity, Modifiers, ScrollDelta, ScrollEvent, TestAppContext, VisualTestContext, point, px, size};
use mlc_protocol::storage::settings;
use mlc_protocol::*;
use mlc_ui_app::{MalachiteRoot, SettingsPage};
use mlc_ui_kit::sweep::{Findings, Rig, sizes};
use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, MockSource, SourceEvent};
use mlc_ui_theme::{Appearance, Theme};

#[path = "support/geist.rs"]
mod geist;

struct Daemon {
    mock: MockSource,
    asked: Mutex<Vec<Request>>,
    /// Without this capability.
    without: Mutex<Option<&'static str>>,
}

impl DataSource for Daemon {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        self.asked.lock().unwrap().push(request.clone());
        self.mock.call(request)
    }
    fn events(&self) -> mpsc::UnboundedReceiver<SourceEvent> { self.mock.events() }
    fn connection_state(&self) -> ConnectionState { self.mock.connection_state() }
    fn name(&self) -> &'static str { "mock" }
    fn daemon_build(&self) -> Option<BuildInfo> {
        self.mock.daemon_build().map(|mut b| {
            b.caps.retain(|c| *self.without.lock().unwrap() != Some(c.as_str()));
            b
        })
    }
}

impl Daemon {
    fn new(old: bool) -> Arc<Self> { Self::without(old.then_some(build::caps::STORAGE_V1)) }
    fn without(cap: Option<&'static str>) -> Arc<Self> { Arc::new(Self { mock: MockSource::new(), asked: Mutex::default(), without: cap.into() }) }
    fn count(&self, what: impl Fn(&Request) -> bool) -> usize { self.asked.lock().unwrap().iter().filter(|r| what(r)).count() }
}

const HEIGHT: f32 = 900.;

fn open<'a>(cx: &'a mut TestAppContext, daemon: &Arc<Daemon>, page: SettingsPage) -> (Entity<MalachiteRoot>, Entity<AppStore>, &'a mut VisualTestContext) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("mlc-ui-app-storage-tests-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test MLC_HOME");
        // SAFETY: set once, before any test of this binary reads the environment.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
    });
    cx.executor().allow_parking();
    let store: Entity<AppStore> = cx.update(|cx| mlc_ui_app::init(daemon.clone(), cx));
    for _ in 0..1000 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| s.agents.len() >= 4 && s.daemon_build.is_some()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    let (root, vcx) = cx.add_window_view(MalachiteRoot::new);
    vcx.simulate_resize(size(px(1200.), px(HEIGHT)));
    vcx.run_until_parked();
    root.update_in(vcx, |r, w, cx| r.open_settings(page, w, cx));
    vcx.run_until_parked();
    (root, store, vcx)
}

fn shown(cx: &mut VisualTestContext, selector: &'static str) -> bool {
    cx.run_until_parked();
    cx.debug_bounds(selector).is_some()
}

/// Scroll until `selector` can be clicked, and click it.
fn click(cx: &mut VisualTestContext, selector: &'static str) {
    cx.run_until_parked();
    let find = |cx: &mut VisualTestContext| cx.debug_bounds(selector).unwrap_or_else(|| panic!("`{selector}` not rendered"));
    let off = find(cx).center().y - px(HEIGHT / 2.);
    cx.simulate_event(ScrollEvent { position: point(px(600.), px(HEIGHT / 2.)), delta: ScrollDelta::Pixels(point(px(0.), -off)), ..Default::default() });
    cx.run_until_parked();
    let at = find(cx).center();
    cx.simulate_click(at, Modifiers::none());
    cx.run_until_parked();
}

/// A button acts when the key goes up.
fn press_return(cx: &mut VisualTestContext) {
    cx.simulate_keystrokes("enter");
    cx.simulate_event(gpui::KeyUpEvent { keystroke: gpui::Keystroke::parse("enter").unwrap() });
    cx.run_until_parked();
}

fn by_project(cx: &mut VisualTestContext) {
    click(cx, "storage:by");
    let by = cx.debug_bounds("storage:by").unwrap();
    cx.simulate_click(point(by.right() - px(20.), by.center().y), Modifiers::none());
    cx.run_until_parked();
}

fn status(store: &Entity<AppStore>, cx: &mut VisualTestContext) -> StorageStatus { store.read_with(cx, |s, _| s.storage.status.clone().expect("known")) }

const KINDS: [&str; 10] = [
    "storage:row:images",
    "storage:row:video",
    "storage:row:audio",
    "storage:row:documents",
    "storage:row:code",
    "storage:row:builds",
    "storage:row:history",
    "storage:row:chats",
    "storage:row:caches",
    "storage:row:other",
];

#[gpui::test]
fn the_page_shows_the_disk_the_types_and_the_projects(cx: &mut TestAppContext) {
    let daemon = Daemon::new(false);
    let (_root, store, vcx) = open(cx, &daemon, SettingsPage::Usage);
    assert_eq!(daemon.count(|r| matches!(r, Request::Storage { .. })), 0, "nothing is counted for the other pages");
    vcx.simulate_keystrokes("secondary-8");
    assert!(shown(vcx, "settings-page:storage") && shown(vcx, "storage:disk") && shown(vcx, "storage:caption"));
    assert_eq!(daemon.count(|r| matches!(r, Request::Storage { refresh: false })), 1);
    assert!(KINDS.iter().all(|k| shown(vcx, k)));
    // The bar: every type that has something, the rest of the Mac, the free space at the end.
    for k in &status(&store, vcx).kinds {
        assert_eq!(vcx.debug_bounds(Box::leak(format!("segment:{}", k.kind.label()).into_boxed_str())).is_some(), k.bytes > 0, "{:?}", k.kind);
    }
    let (others, rest) = (vcx.debug_bounds("segment:Everything else on this computer").unwrap(), vcx.debug_bounds("segment:rest").unwrap());
    assert!(others.right() <= rest.left() && rest.size.height == px(40.));

    let at = vcx.debug_bounds("settings:refresh").unwrap().center();
    vcx.simulate_click(at, Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(daemon.count(|r| matches!(r, Request::Storage { refresh: true })), 1, "the header's button looks again");
}

#[gpui::test]
fn a_row_says_calculating_until_it_is_counted(cx: &mut TestAppContext) {
    let daemon = Daemon::new(false);
    let (_root, store, vcx) = open(cx, &daemon, SettingsPage::Storage);
    let done = status(&store, vcx);
    let mut first = done.clone();
    first.counted_ms = None;
    first.counting = Some(StorageCounting { since_ms: 1, files: 1_234 });
    (first.advice, first.projects) = (Vec::new(), Vec::new());
    first.kinds.iter_mut().for_each(|k| k.counting = true);
    daemon.mock.emit(Event::StorageChanged(first));
    vcx.run_until_parked();
    // The (i) of a row that is not counted opens nothing.
    click(vcx, "storage:info:images");
    assert!(!shown(vcx, "storage:list") && shown(vcx, "storage:row:images"));
    assert_eq!(daemon.count(|r| matches!(r, Request::StorageDetail { .. })), 0);
    daemon.mock.emit(Event::StorageChanged(done));
    vcx.run_until_parked();
    click(vcx, "storage:info:images");
    assert!(shown(vcx, "storage:list"));
}

/// The first look failed: no row says a size, and none says that somebody still counts.
#[gpui::test]
fn a_row_nobody_counted_says_so(cx: &mut TestAppContext) {
    let daemon = Daemon::new(false);
    let (_root, store, vcx) = open(cx, &daemon, SettingsPage::Storage);
    let mut st = status(&store, vcx);
    assert!(!shown(vcx, "storage:not-counted"));
    (st.counted_ms, st.counting, st.error, st.bytes) = (None, None, Some("it cannot be read".into()), 0);
    (st.advice, st.projects) = (Vec::new(), Vec::new());
    st.kinds.iter_mut().for_each(|k| (k.bytes, k.counting) = (0, true));
    daemon.mock.emit(Event::StorageChanged(st));
    assert!(shown(vcx, "storage:row:images") && shown(vcx, "storage:not-counted"));
    click(vcx, "storage:info:images");
    assert!(!shown(vcx, "storage:list"));
}

#[gpui::test]
fn an_older_daemon_is_told_from_an_empty_disk(cx: &mut TestAppContext) {
    let daemon = Daemon::new(true);
    let (_root, _store, vcx) = open(cx, &daemon, SettingsPage::Storage);
    assert!(shown(vcx, "settings-page:storage") && !shown(vcx, "storage:disk"));
    assert_eq!(daemon.count(|r| matches!(r, Request::Storage { .. })), 0);
}

#[gpui::test]
fn a_type_and_a_project_open_with_their_owners(cx: &mut TestAppContext) {
    let daemon = Daemon::new(false);
    let (root, _store, vcx) = open(cx, &daemon, SettingsPage::Storage);
    click(vcx, "storage:info:builds");
    assert_eq!(daemon.count(|r| matches!(r, Request::StorageDetail { kind: Some(StorageKind::Builds), category: None })), 1);
    // The largest owner is unfolded; the others on a click.
    assert!(shown(vcx, "storage:share:1") && shown(vcx, "storage:item:0:0") && !shown(vcx, "storage:item:1:0"));
    click(vcx, "storage:share:1");
    assert!(shown(vcx, "storage:item:1:0"));
    // Escape goes back first, and then closes the settings.
    vcx.simulate_keystrokes("escape");
    assert!(shown(vcx, "storage:disk") && !shown(vcx, "storage:list"));

    by_project(vcx);
    assert!(shown(vcx, "storage:info:itself") && !shown(vcx, "storage:row:images"));
    click(vcx, "storage:info:itself");
    assert!(shown(vcx, "storage:share:0") && !shown(vcx, "storage:share:1"), "only what belongs to no project");
    click(vcx, "storage:back");
    assert!(shown(vcx, "storage:info:itself"), "back to the same view");
    vcx.simulate_keystrokes("escape");
    assert!(!root.read_with(vcx, |r, _| r.is_settings_open()));
}

#[gpui::test]
fn a_cleaning_is_one_list_and_one_yes(cx: &mut TestAppContext) {
    let daemon = Daemon::new(false);
    let (_root, store, vcx) = open(cx, &daemon, SettingsPage::Storage);
    let before = status(&store, vcx);
    let plans = |d: &Daemon| d.count(|r| matches!(r, Request::PlanCleaning { .. }));
    let cleans = |d: &Daemon| d.count(|r| matches!(r, Request::CleanStorage { .. }));
    click(vcx, "storage:do:builds");
    assert!(shown(vcx, "storage:goes") && shown(vcx, "storage:clean"));
    assert_eq!((plans(&daemon), cleans(&daemon), status(&store, vcx).bytes), (1, 0, before.bytes), "a list removes nothing");
    let at = vcx.debug_bounds("storage:cancel").unwrap().center();
    vcx.simulate_click(at, Modifiers::none());
    assert!(shown(vcx, "storage:disk"));
    assert_eq!((cleans(&daemon), status(&store, vcx).bytes), (0, before.bytes));

    click(vcx, "storage:do:builds");
    let at = vcx.debug_bounds("storage:clean").unwrap().center();
    vcx.simulate_click(at, Modifiers::none());
    vcx.run_until_parked();
    assert!(shown(vcx, "storage:done") && !shown(vcx, "storage:clean"));
    assert_eq!((plans(&daemon), cleans(&daemon)), (2, 1));
    assert!(status(&store, vcx).bytes < before.bytes);
    // Return on the focused Back button.
    press_return(vcx);
    assert!(shown(vcx, "storage:disk") && !shown(vcx, "storage:advice:builds"));
}

#[gpui::test]
fn a_list_that_is_used_up_is_made_again(cx: &mut TestAppContext) {
    let daemon = Daemon::new(false);
    let (_root, _store, vcx) = open(cx, &daemon, SettingsPage::Storage);
    click(vcx, "storage:do:builds");
    // Another window makes its own list meanwhile.
    futures::executor::block_on(daemon.mock.call(Request::PlanCleaning { what: vec![CleanWhat::Caches], agents: Vec::new() })).unwrap();
    let at = vcx.debug_bounds("storage:clean").unwrap().center();
    vcx.simulate_click(at, Modifiers::none());
    assert!(shown(vcx, "storage:again") && !shown(vcx, "storage:done"));
    let at = vcx.debug_bounds("storage:again").unwrap().center();
    vcx.simulate_click(at, Modifiers::none());
    assert!(shown(vcx, "storage:goes") && shown(vcx, "storage:clean"));
}

#[gpui::test]
fn cleaning_by_itself_is_turned_on_from_its_recommendation(cx: &mut TestAppContext) {
    let daemon = Daemon::new(false);
    let (_root, store, vcx) = open(cx, &daemon, SettingsPage::Storage);
    assert!(!status(&store, vcx).auto.on && !shown(vcx, "storage:days:more"));
    click(vcx, "storage:all-advice");
    click(vcx, "storage:do:auto");
    let on = status(&store, vcx).auto;
    assert_eq!(on, AutoClean { on: true, ..AutoClean::default() });
    assert!(!shown(vcx, "storage:advice:auto"));
    click(vcx, "storage:days:more");
    click(vcx, "storage:free:less");
    let now = status(&store, vcx).auto;
    assert!(now.on && now.after_days > on.after_days && now.below_gb < on.below_gb, "{now:?}");
    click(vcx, "storage:auto");
    assert!(!status(&store, vcx).auto.on && !shown(vcx, "storage:days:more"));
    assert_eq!(daemon.count(|r| matches!(r, Request::SetSetting { key, .. } if key == settings::AUTO)), 2);
}

#[gpui::test]
fn the_keyboard_goes_from_row_to_row_and_returns(cx: &mut TestAppContext) {
    let daemon = Daemon::new(false);
    let (_root, _store, vcx) = open(cx, &daemon, SettingsPage::Storage);
    // Low: the last rows are below the fold.
    vcx.simulate_resize(size(px(1200.), px(630.)));
    click(vcx, "storage:info:images");
    vcx.simulate_keystrokes("escape");
    let first = vcx.update(|w, cx| w.focused(cx)).expect("the (i) that opened the list");
    let mut asked = vec![StorageKind::Images];
    for kind in &StorageKind::ALL[1..] {
        vcx.simulate_keystrokes("tab");
        vcx.run_until_parked();
        let info = vcx.debug_bounds(Box::leak(KINDS[*kind as usize].replace("row", "info").into_boxed_str())).unwrap();
        let dialog = vcx.debug_bounds("settings-dialog").unwrap();
        assert!(info.bottom() <= dialog.bottom() && info.top() >= dialog.top() + px(52.), "{kind:?} is in view");
        press_return(vcx);
        assert!(shown(vcx, "storage:list"), "{kind:?}");
        vcx.simulate_keystrokes("escape");
        assert!(shown(vcx, "storage:disk"), "{kind:?}");
        asked.push(*kind);
    }
    let seen: Vec<StorageKind> =
        daemon.asked.lock().unwrap().iter().filter_map(|r| if let Request::StorageDetail { kind, .. } = r { *kind } else { None }).collect();
    assert_eq!(seen, asked);
    assert_ne!(vcx.update(|w, cx| w.focused(cx)), Some(first));
}

/// How much the builds of agents may take is chosen here, and only there where the daemon has a build store.
#[gpui::test]
fn the_space_of_builds_is_chosen_on_the_page(cx: &mut TestAppContext) {
    let daemon = Daemon::new(false);
    let (_root, _store, vcx) = open(cx, &daemon, SettingsPage::Storage);
    let asked = |what: &str| daemon.count(|r| matches!(r, Request::Builds(_)) && format!("{r:?}").contains(what));
    assert!(shown(vcx, "storage:builds") && shown(vcx, "builds:about:small"), "with what each level would take");
    click(vcx, "builds:choose:small");
    assert_eq!(daemon.count(|r| matches!(r, Request::SetSetting { key, value } if key == buildstore::LEVEL_SETTING && value == "small")), 1);
    // It is part of the overview: it goes with it, and looks again when the page opens again.
    click(vcx, "storage:info:builds");
    assert!(!shown(vcx, "builds:row"));
    vcx.simulate_keystrokes("escape");
    assert!(shown(vcx, "builds:row"));
    let before = asked("Status");
    vcx.simulate_keystrokes("secondary-6");
    vcx.simulate_keystrokes("secondary-8");
    assert!(shown(vcx, "builds:row") && asked("Status") > before);
}

#[gpui::test]
fn a_daemon_without_a_build_store_has_the_rest_of_the_page(cx: &mut TestAppContext) {
    let daemon = Daemon::without(Some(build::caps::BUILDS_V1));
    let (_root, _store, vcx) = open(cx, &daemon, SettingsPage::Storage);
    assert!(shown(vcx, "storage:disk") && shown(vcx, "storage:auto") && !shown(vcx, "storage:builds"));
    assert_eq!(daemon.count(|r| matches!(r, Request::Builds(_))), 0);
}

#[gpui::test]
fn the_keyboard_reaches_the_choices_about_builds(cx: &mut TestAppContext) {
    let daemon = Daemon::new(false);
    let (_root, _store, vcx) = open(cx, &daemon, SettingsPage::Storage);
    vcx.simulate_resize(size(px(1200.), px(630.)));
    click(vcx, "storage:info:other");
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    let in_view = |vcx: &mut VisualTestContext, name: &'static str| {
        let (control, dialog) = (vcx.debug_bounds(name).unwrap(), vcx.debug_bounds("settings-dialog").unwrap());
        control.bottom() <= dialog.bottom() && control.top() >= dialog.top() + px(52.)
    };
    let mut seen = Vec::new();
    for _ in 0..12 {
        vcx.simulate_keystrokes("tab");
        vcx.run_until_parked();
        for name in ["builds:choose:fastest", "builds:choose:smallest", "builds:unfold", "storage:auto"] {
            if in_view(vcx, name) && !seen.contains(&name) {
                seen.push(name);
            }
        }
    }
    assert_eq!(seen, ["builds:choose:fastest", "builds:choose:smallest", "builds:unfold", "storage:auto"]);
}

#[gpui::test]
fn scratch_files_are_only_shown(cx: &mut TestAppContext) {
    let daemon = Daemon::new(false);
    let (_root, store, vcx) = open(cx, &daemon, SettingsPage::Storage);
    let folder = status(&store, vcx).advice.into_iter().find_map(|a| if let AdviceAction::Look { path, .. } = a.action { Some(path) } else { None });
    click(vcx, "storage:do:look");
    assert_eq!(vcx.opened_path(), folder);
    assert!(folder.is_some() && daemon.count(|r| matches!(r, Request::PlanCleaning { .. })) == 0);
}

/// Nothing is cut off, overlaps or leaves the dialog, with the real glyph widths, from the smallest window
/// (`window_min_size` in `lib.rs`) and below it to a large one, light and dark, and with the largest text.
#[gpui::test]
fn no_part_is_cut_off_at_any_size(cx: &mut TestAppContext) {
    let mut cx = TestAppContext::build_with_text_system(cx.dispatcher.clone(), None, Arc::new(geist::Fonts::new()));
    let daemon = Daemon::new(false);
    {
        let (_root, _store, vcx) = open(&mut cx, &daemon, SettingsPage::Storage);
        let mut found = Findings::default();
        for (look, zoom) in [(Appearance::Light, 0), (Appearance::Dark, 0), (Appearance::Dark, 4)] {
            vcx.update(|w, cx| {
                cx.set_global(Theme::desktop_for(look, zoom, false));
                w.refresh();
            });
            for (width, height) in sizes(&[560., 760., 1050., 1300., 1700.], &[630., 1000.]) {
                let case = format!("{width}x{height} zoom {zoom}");
                let mut rig = Rig::new(vcx);
                rig.resize(width, height);
                let dialog = rig.region("settings-dialog").unwrap();
                let disk = rig.region("storage:disk").unwrap();
                let across = |found: &mut Findings, inner: &mlc_ui_kit::sweep::Region, outer: &mlc_ui_kit::sweep::Region| {
                    found.check("width", inner.left() >= outer.left() && inner.right() <= outer.right(), || {
                        format!("{case}: {} leaves {}", inner.describe(), outer.describe())
                    });
                };
                across(&mut found, &disk, &dialog);
                let legend = rig.region("storage:legend").unwrap();
                found.inside(&case, &legend, &disk);
                let names: Vec<String> = StorageKind::ALL.iter().map(|k| format!("segment:{}", k.label())).chain(["segment:Everything else on this computer".into(), "segment:rest".into()]).collect();
                let bar = rig.regions(&names.iter().map(String::as_str).collect::<Vec<_>>());
                found.beside(&case, &bar);
                bar.iter().for_each(|s| found.inside(&case, s, &disk));
                let rows = rig.regions(&KINDS);
                found.check("rows", rows.len() == KINDS.len(), || format!("{case}: {} rows", rows.len()));
                found.stacked(&case, &rows);
                for (row, kind) in rows.iter().zip(KINDS) {
                    across(&mut found, row, &disk);
                    let info = rig.region(&kind.replace("row", "info")).unwrap();
                    found.inside(&case, &info, row);
                }
                let builds = rig.region("storage:builds").unwrap();
                across(&mut found, &builds, &disk);
                found.inside(&case, &rig.region("builds:row").unwrap(), &builds);
                for advice in ["builds", "look", "caches"] {
                    let (row, button) = (rig.region(&format!("storage:advice:{advice}")).unwrap(), rig.region(&format!("storage:do:{advice}")).unwrap());
                    across(&mut found, &row, &disk);
                    found.inside(&case, &button, &row);
                }
            }
        }
        found.assert_clean("Settings → Storage");
    }
    cx.quit();
}
