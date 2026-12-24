//! Settings → MCP servers on the real `init` + `MalachiteRoot` (headless, the mock as the daemon): a
//! server is added through the form, switched, trusted and removed.

use std::sync::{Arc, Once};
use std::time::Duration;

use gpui::{Entity, Modifiers, ScrollDelta, ScrollEvent, TestAppContext, TouchPhase, VisualTestContext, point, px, size};
use mlc_protocol::{McpServerStatus, McpTransport, Request, Response};
use mlc_ui_app::{MalachiteRoot, SettingsPage};
use mlc_ui_state::{AppStore, DataSource, MockSource};

fn test_home() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("mlc-ui-app-mcp-tests-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test MLC_HOME");
        // SAFETY: set once, before any test of this binary reads the environment.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
    });
}

fn servers(mock: &MockSource) -> Vec<McpServerStatus> {
    match futures::executor::block_on(mock.call(Request::McpServers)) {
        Ok(Response::McpServers(s)) => s,
        other => panic!("{other:?}"),
    }
}

fn until(cx: &mut VisualTestContext, what: &str, mut done: impl FnMut(&mut VisualTestContext) -> bool) {
    for _ in 0..600 {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("never: {what}");
}

/// Scroll the page until `selector` is in it, then click it.
fn click(cx: &mut VisualTestContext, selector: &'static str) {
    until(cx, selector, |cx| cx.debug_bounds(selector).is_some());
    for _ in 0..80 {
        let page = cx.debug_bounds("settings-page:mcp").expect("the page is open");
        let b = cx.debug_bounds(selector).unwrap();
        let below = b.bottom() > page.bottom() - px(24.);
        if !below && b.top() >= page.top() + px(24.) {
            cx.simulate_click(b.center(), Modifiers::none());
            cx.run_until_parked();
            return;
        }
        let delta = if below { px(-120.) } else { px(120.) };
        let position = point(page.left() + px(6.), page.center().y);
        cx.simulate_event(ScrollEvent { position, delta: ScrollDelta::Pixels(point(px(0.), delta)), touch_phase: TouchPhase::Moved, ..Default::default() });
        cx.run_until_parked();
    }
    panic!("`{selector}` cannot be scrolled into view");
}

fn type_into(cx: &mut VisualTestContext, selector: &'static str, text: &str) {
    click(cx, selector);
    cx.simulate_input(text);
    cx.run_until_parked();
}

fn click_tab(cx: &mut VisualTestContext) {
    let b = cx.debug_bounds("settings-tab:mcp").expect("the tab");
    cx.simulate_click(b.center(), Modifiers::none());
    cx.run_until_parked();
}

#[gpui::test]
fn a_server_is_added_switched_and_removed(cx: &mut TestAppContext) {
    test_home();
    cx.executor().allow_parking();
    let mock = Arc::new(MockSource::new());
    let store: Entity<AppStore> = cx.update(|cx| mlc_ui_app::init(mock.clone(), cx));
    until_store(cx, &store);
    let (root, vcx) = cx.add_window_view(MalachiteRoot::new);
    vcx.simulate_resize(size(px(1500.), px(900.)));
    vcx.run_until_parked();
    root.update_in(vcx, |r, w, cx| r.open_settings(SettingsPage::Usage, w, cx));
    vcx.run_until_parked();
    click_tab(vcx);
    until(vcx, "the empty page", |cx| cx.debug_bounds("mcp:empty").is_some());
    assert_eq!(root.read_with(vcx, |r, _| r.settings_page()), Some(SettingsPage::Mcp));

    click(vcx, "mcp:add");
    // Nothing filled in: it says what is missing and sends nothing.
    click(vcx, "mcp:save");
    until(vcx, "the note", |cx| cx.debug_bounds("mcp:note").is_some());
    assert!(servers(&mock).is_empty());

    type_into(vcx, "mcp:name", "files");
    type_into(vcx, "mcp:target", "npx -y \"my server\"");
    click(vcx, "mcp:save");
    until(vcx, "the server", |cx| cx.debug_bounds("mcp:server:files").is_some() && cx.debug_bounds("mcp:form").is_none());
    let s = servers(&mock).remove(0);
    assert_eq!(s.transport, McpTransport::Stdio { command: "npx".into(), args: vec!["-y".into(), "my server".into()] });
    assert!(s.enabled && !s.trust && s.sandbox);

    click(vcx, "mcp:trust:files");
    until(vcx, "trusted", |_| servers(&mock)[0].trust);
    click(vcx, "mcp:on:files");
    until(vcx, "off", |_| !servers(&mock)[0].enabled);
    click(vcx, "mcp:remove:files");
    until(vcx, "removed", |cx| cx.debug_bounds("mcp:empty").is_some());
    assert!(servers(&mock).is_empty());
}

fn until_store(cx: &mut TestAppContext, store: &Entity<AppStore>) {
    for _ in 0..1000 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| s.connection.is_connected() && !s.categories.is_empty()) {
            return;
        }
        std::thread::sleep(Duration::from_millis(3));
    }
    panic!("the mock never connected");
}
