//! Settings → Permissions on the real `init` + `MalachiteRoot` (headless, the mock as the daemon): cmd-6 opens it,
//! a critical row shows a lock and its switch can't turn it off, a non-critical default can be unblocked, an
//! "Instead" text round-trips through `SetBlocks` and can be reset, a block can be added and removed, a command can be
//! approved ahead of time and revoked, and the approval timeout box suggests 30 minutes. "The daemon" is the mock
//! behind a wrapper that records every `SetBlocks`.

use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use futures::channel::mpsc;
use gpui::{Entity, Modifiers, ScrollDelta, ScrollEvent, TestAppContext, TouchPhase, VisualTestContext, point, px, size};
use mlc_protocol::locks::{Block, PolicyView};
use mlc_protocol::tuning::settings::APPROVALS_TIMEOUT;
use mlc_protocol::{Request, Response};
use mlc_ui_app::{MalachiteRoot, SettingsPage};
use mlc_ui_state::{AppStore, BoxFuture, ConnectionState, DataSource, MockSource, SourceEvent};
use serde_json::{Value, json};

fn test_home() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("mlc-ui-app-permissions-tests-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test MLC_HOME");
        // SAFETY: set once, before any test of this binary reads the environment.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
    });
}

struct Daemon {
    mock: MockSource,
    /// Every `SetBlocks`, in order.
    sets: Mutex<Vec<(Vec<Block>, Vec<String>)>>,
}

impl DataSource for Daemon {
    fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
        if let Request::SetBlocks { blocks, unblocked } = &request {
            self.sets.lock().unwrap().push((blocks.clone(), unblocked.clone()));
        }
        self.mock.call(request)
    }
    fn events(&self) -> mpsc::UnboundedReceiver<SourceEvent> { self.mock.events() }
    fn connection_state(&self) -> ConnectionState { self.mock.connection_state() }
    fn name(&self) -> &'static str { "mock" }
}

impl Daemon {
    fn new() -> Arc<Self> { Arc::new(Daemon { mock: MockSource::new(), sets: Mutex::new(Vec::new()) }) }
    fn sets(&self) -> usize { self.sets.lock().unwrap().len() }
    fn policy(&self) -> PolicyView {
        match futures::executor::block_on(self.mock.call(Request::GetPolicy)) {
            Ok(Response::Policy(v)) => v,
            other => panic!("GetPolicy: {other:?}"),
        }
    }
    fn stored(&self, key: &str) -> Option<Value> {
        match futures::executor::block_on(self.mock.call(Request::GetSetting { key: key.into() })) {
            Ok(Response::Setting(v)) => v,
            other => panic!("GetSetting: {other:?}"),
        }
    }
}

fn open<'a>(cx: &'a mut TestAppContext, daemon: &Arc<Daemon>) -> (Entity<MalachiteRoot>, &'a mut VisualTestContext) {
    test_home();
    cx.executor().allow_parking();
    let store: Entity<AppStore> = cx.update(|cx| mlc_ui_app::init(daemon.clone(), cx));
    for _ in 0..1000 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| s.connection.is_connected() && !s.categories.is_empty()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    let (root, vcx) = cx.add_window_view(MalachiteRoot::new);
    vcx.simulate_resize(size(px(1500.), px(900.)));
    vcx.run_until_parked();
    root.update_in(vcx, |r, w, cx| r.open_settings(SettingsPage::Usage, w, cx));
    vcx.run_until_parked();
    // cmd-6 is the Permissions page.
    vcx.simulate_keystrokes("secondary-6");
    wait(vcx, "permissions:row:rm");
    (root, vcx)
}

/// Run until `selector` is drawn (the mock answers from its own thread).
fn wait(cx: &mut VisualTestContext, selector: &'static str) {
    for _ in 0..400 {
        cx.run_until_parked();
        if cx.debug_bounds(selector).is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("`{selector}` never shown");
}

/// Run until `done` holds.
fn until(cx: &mut VisualTestContext, mut done: impl FnMut() -> bool) {
    for _ in 0..400 {
        cx.run_until_parked();
        if done() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("condition not reached");
}

fn shown(cx: &mut VisualTestContext, selector: &'static str) -> bool {
    cx.run_until_parked();
    cx.debug_bounds(selector).is_some()
}

/// Scroll the page until `selector` is inside it (rows below the fold are not hit by a click).
fn reveal(cx: &mut VisualTestContext, selector: &'static str) {
    for _ in 0..80 {
        cx.run_until_parked();
        let page = cx.debug_bounds("settings-page:permissions").expect("the Permissions page is open");
        let b = cx.debug_bounds(selector).unwrap_or_else(|| panic!("`{selector}` not rendered"));
        let below = b.bottom() > page.bottom() - px(24.);
        let above = b.top() < page.top() + px(24.);
        if !below && !above {
            return;
        }
        let at = point(page.left() + px(6.), page.center().y);
        let delta = if below { px(-120.) } else { px(120.) };
        cx.simulate_event(ScrollEvent { position: at, delta: ScrollDelta::Pixels(point(px(0.), delta)), touch_phase: TouchPhase::Moved, ..Default::default() });
    }
    panic!("`{selector}` cannot be scrolled into view");
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    reveal(cx, selector);
    let b = cx.debug_bounds(selector).unwrap();
    cx.simulate_click(b.center(), Modifiers::none());
    cx.run_until_parked();
}

/// Replace the text of the input under `selector` and press Enter.
fn type_into(cx: &mut VisualTestContext, selector: &'static str, text: &str) {
    click(cx, selector);
    cx.simulate_keystrokes("secondary-a backspace");
    cx.simulate_input(text);
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
}

fn row<'a>(v: &'a PolicyView, name: &str) -> &'a mlc_protocol::locks::LockRow { v.locks.iter().find(|r| r.names[0] == name).unwrap() }

#[gpui::test]
fn a_critical_row_is_locked_and_a_plain_one_can_be_unblocked(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (root, vcx) = open(cx, &daemon);
    assert_eq!(root.read_with(vcx, |r, _| r.settings_page()), Some(SettingsPage::Permissions));
    assert!(shown(vcx, "permissions:lock:rm") && shown(vcx, "permissions:lock:kill") && shown(vcx, "permissions:lock:sudo"));
    assert!(!shown(vcx, "permissions:lock:defaults"), "defaults is not critical");

    // The critical switch does nothing: no write, still blocked.
    click(vcx, "permissions:toggle:rm");
    click(vcx, "permissions:toggle:kill");
    assert_eq!(daemon.sets(), 0, "a critical row can't be switched off");
    assert!(!row(&daemon.policy(), "rm").unblocked);

    // A plain default can be unblocked and blocked again.
    click(vcx, "permissions:toggle:defaults");
    until(vcx, || daemon.policy().unblocked == ["defaults"]);
    assert!(row(&daemon.policy(), "defaults").unblocked);
    click(vcx, "permissions:toggle:defaults");
    until(vcx, || daemon.policy().unblocked.is_empty());
    assert!(!shown(vcx, "permissions:note"), "no error line");
}

/// The table is long: a word finds the group that has the command, and a group shows all of its commands once it is open.
#[gpui::test]
fn a_command_is_found_and_its_group_opens(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (_root, vcx) = open(cx, &daemon);
    assert!(!shown(vcx, "permissions:instead:rm") && !shown(vcx, "permissions:names:rm"), "groups are closed at first");
    click(vcx, "permissions:filter");
    vcx.simulate_input("pkill");
    assert!(shown(vcx, "permissions:row:kill") && !shown(vcx, "permissions:row:rm"));
    click(vcx, "permissions:open:kill");
    assert!(shown(vcx, "permissions:names:kill") && shown(vcx, "permissions:instead:kill"));
    click(vcx, "permissions:open:kill");
    assert!(!shown(vcx, "permissions:instead:kill"));
    click(vcx, "permissions:filter");
    vcx.simulate_input("zz");
    assert!(shown(vcx, "permissions:none") && !shown(vcx, "permissions:row:kill"));
}

#[gpui::test]
fn an_instead_text_round_trips_and_resets(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (_root, vcx) = open(cx, &daemon);
    assert!(!shown(vcx, "permissions:reset:kill"), "the built-in text needs no reset");

    click(vcx, "permissions:open:kill");
    type_into(vcx, "permissions:instead:kill", "Use fire_child for helpers; nothing else.");
    until(vcx, || row(&daemon.policy(), "kill").instead == "Use fire_child for helpers; nothing else.");
    assert_eq!(daemon.policy().blocks, vec![Block { pattern: "kill".into(), instead: "Use fire_child for helpers; nothing else.".into() }]);
    wait(vcx, "permissions:reset:kill");

    click(vcx, "permissions:reset:kill");
    until(vcx, || daemon.policy().blocks.is_empty());
    let v = daemon.policy();
    assert_eq!(row(&v, "kill").instead, row(&v, "kill").default_instead);
    assert_eq!(daemon.sets(), 2);
}

#[gpui::test]
fn a_block_is_added_and_removed(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (_root, vcx) = open(cx, &daemon);
    click(vcx, "permissions:add");
    wait(vcx, "permissions:add-pattern");
    click(vcx, "permissions:add-pattern");
    vcx.simulate_input("git push --force*");
    click(vcx, "permissions:add-instead");
    vcx.simulate_input("Push normally.");
    click(vcx, "permissions:add-save");
    until(vcx, || daemon.policy().locks.iter().any(|r| r.custom && r.names[0] == "git push --force*"));
    wait(vcx, "permissions:remove:git push --force*");
    assert!(!shown(vcx, "permissions:add-pattern"), "the form closes once saved");

    click(vcx, "permissions:remove:git push --force*");
    until(vcx, || daemon.policy().blocks.is_empty());

    // A default name is refused on the page, with one line.
    click(vcx, "permissions:add");
    click(vcx, "permissions:add-pattern");
    vcx.simulate_input("rm");
    click(vcx, "permissions:add-save");
    wait(vcx, "permissions:note");
}

#[gpui::test]
fn a_command_is_approved_ahead_and_revoked(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (_root, vcx) = open(cx, &daemon);
    assert!(shown(vcx, "permissions:approvals-empty"));
    type_into(vcx, "permissions:approve-input", "cargo publish");
    until(vcx, || daemon.policy().approvals.len() == 1);
    assert_eq!(daemon.policy().approvals[0].signature, "cargo publish");
    wait(vcx, "permissions:approval:0");

    // A blocked command can't be approved: the daemon's line is shown.
    type_into(vcx, "permissions:approve-input", "sudo make install");
    wait(vcx, "permissions:approvals-note");
    assert_eq!(daemon.policy().approvals.len(), 1);

    click(vcx, "permissions:revoke:0");
    until(vcx, || daemon.policy().approvals.is_empty());
    wait(vcx, "permissions:approvals-empty");
}

#[gpui::test]
fn the_timeout_box_suggests_30_minutes(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (_root, vcx) = open(cx, &daemon);
    assert!(!shown(vcx, "permissions:timeout-input"), "off by default: no box");
    assert_eq!(daemon.stored(APPROVALS_TIMEOUT), None);

    click(vcx, "permissions:timeout-switch");
    until(vcx, || daemon.stored(APPROVALS_TIMEOUT) == Some(json!("30 minutes")));
    wait(vcx, "permissions:timeout-input");

    // Another length, then too short (refused on the page), then off.
    type_into(vcx, "permissions:timeout-input", "1 hour");
    until(vcx, || daemon.stored(APPROVALS_TIMEOUT) == Some(json!("1 hour")));
    type_into(vcx, "permissions:timeout-input", "2 minutes");
    wait(vcx, "permissions:timeout-note");
    assert_eq!(daemon.stored(APPROVALS_TIMEOUT), Some(json!("1 hour")));

    click(vcx, "permissions:timeout-switch");
    until(vcx, || daemon.stored(APPROVALS_TIMEOUT) == Some(json!("none")));
    assert!(!shown(vcx, "permissions:timeout-input"));
}

/// `mlc setting` in the terminal while the page is open: it shows what holds.
#[gpui::test]
fn a_timeout_written_elsewhere_is_shown(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (_root, vcx) = open(cx, &daemon);
    assert!(!shown(vcx, "permissions:timeout-input"));
    let write = |v: Value| futures::executor::block_on(daemon.mock.call(Request::SetSetting { key: APPROVALS_TIMEOUT.into(), value: v })).unwrap();
    write(json!("45 minutes"));
    wait(vcx, "permissions:timeout-input");
    write(json!("none"));
    for _ in 0..400 {
        if !shown(vcx, "permissions:timeout-input") {
            return;
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    panic!("the timeout that was taken away is still shown");
}

/// Offscreen layout check: in a wide and a small dialog every part of a row and of the timeout box stays inside the
/// page, and the critical row's lock sits left of its switch.
#[gpui::test]
fn the_page_fits_wide_and_small_dialogs(cx: &mut TestAppContext) {
    let daemon = Daemon::new();
    let (_root, vcx) = open(cx, &daemon);
    click(vcx, "permissions:timeout-switch");
    wait(vcx, "permissions:timeout-input");
    click(vcx, "permissions:open:kill");
    for width in [1600., 900.] {
        vcx.simulate_resize(size(px(width), px(800.)));
        vcx.run_until_parked();
        let page = vcx.debug_bounds("settings-page:permissions").unwrap();
        for part in [
            "permissions:row:kill",
            "permissions:toggle:kill",
            "permissions:instead:kill",
            "permissions:row:defaults",
            "permissions:approve-input",
            "permissions:approve-add",
            "permissions:timeout-input",
            "permissions:edit-file",
        ] {
            reveal(vcx, part);
            let b = vcx.debug_bounds(part).unwrap_or_else(|| panic!("{width}: `{part}`"));
            assert!(b.left() >= page.left() && b.right() <= page.right(), "{width}: `{part}` sticks out: {b:?} of {page:?}");
        }
        reveal(vcx, "permissions:lock:kill");
        let (lock, switch) = (vcx.debug_bounds("permissions:lock:kill").unwrap(), vcx.debug_bounds("permissions:toggle:kill").unwrap());
        assert!(lock.right() < switch.left(), "{width}: the lock is left of the switch");
        let (row, input) = (vcx.debug_bounds("permissions:row:kill").unwrap(), vcx.debug_bounds("permissions:instead:kill").unwrap());
        assert!(input.size.width > row.size.width * 0.5, "{width}: the Instead box takes most of the row: {input:?} of {row:?}");
    }
}
