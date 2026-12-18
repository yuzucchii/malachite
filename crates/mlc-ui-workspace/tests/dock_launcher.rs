//! The view launcher (Cmd+T): opening kinds, drilling into instances (hidden tabs included),
//! app targets, app commands, and focus restoration.

mod support;

use gpui::App;
use mlc_ui_workspace::{DockEvent, KindTraits, LauncherCommand, LauncherCommands, LayoutSnapshot, TreeSnapshot, WidgetTarget, WidgetTargets};
use serde_json::{Value, json};
use support::{ShowTerminal, cmd, setup, snap};

fn kinds() -> Vec<(&'static str, &'static str, KindTraits)> {
    vec![
        ("counted", "Counted", KindTraits::default()),
        ("notes", "Notes", KindTraits { keywords: "jot scratch".into(), ..Default::default() }),
        ("rail", "Projects", KindTraits { hidden_from_launcher: true, frameless: true, ..Default::default() }),
    ]
}

fn row(label: &str) -> String {
    format!("dock-launcher-row:{label}")
}

#[gpui::test]
fn cmd_t_opens_the_launcher_and_enter_opens_a_new_kind(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), LayoutSnapshot::new(TreeSnapshot::tabs(vec![snap("counted", "a")])), 800., 500.);
    f.keys(&cmd("t"));
    assert!(f.launcher_open());
    assert!(f.bounds(row("Counted")).is_some(), "registered kinds are listed");
    assert!(f.bounds(row("Notes")).is_some());
    assert!(f.bounds(row("Projects")).is_none(), "hidden_from_launcher kinds are not");

    // Keywords are searchable.
    f.keys("j o t");
    assert!(f.bounds(row("Notes")).is_some());
    assert!(f.bounds(row("Counted")).is_none(), "filtered out");
    let (events, _sub) = f.record_events();
    f.keys("enter");
    assert!(!f.launcher_open());
    assert_eq!(f.read(|d, cx| d.active_widget().map(|w| w.kind(cx).to_string())), Some("notes".into()));
    assert_eq!(f.panes(), vec![vec!["a #0".to_string(), "? #0".to_string()]]);
    assert_eq!(f.probe.live.get(), 1, "one live widget per pane");
    assert_eq!(*events.borrow(), vec![DockEvent::LayoutChanged]);

    // The toggle closes it again.
    f.keys(&cmd("t"));
    assert!(f.launcher_open());
    f.keys(&cmd("t"));
    assert!(!f.launcher_open());
}

#[gpui::test]
fn instances_include_hidden_tabs_and_choosing_one_rebuilds_it(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), LayoutSnapshot::default(), 800., 500.);
    for label in ["a", "b", "c"] {
        f.update(|d, window, cx| {
            d.open_kind("counted", json!({"label": label}), None, window, cx);
        });
    }
    assert_eq!((f.probe.built.get(), f.probe.live.get()), (3, 1));
    f.keys(&cmd("t"));
    f.keys("c o u n t e d");
    f.keys("enter");
    assert!(f.launcher_open(), "three tabs of the kind: choose one");
    for title in ["a #0", "b #0", "c #0"] {
        assert!(f.bounds(row(title)).is_some(), "{title} listed (hidden or not)");
    }

    let (events, _sub) = f.record_events();
    f.keys("home enter");
    assert!(!f.launcher_open());
    assert_eq!(f.active_title().as_deref(), Some("a #0"));
    assert_eq!(f.probe.built.get(), 4, "the hidden tab is rebuilt from its saved state");
    assert_eq!(f.probe.live.get(), 1, "the tab it replaces is discarded");
    assert_eq!(*events.borrow(), vec![DockEvent::LayoutChanged]);
    assert_eq!(f.live_tabs(), vec![("a #0".into(), true), ("b #0".into(), false), ("c #0".into(), false)]);
    // Focus moved back into the dock: its shortcuts work again.
    f.keys(&cmd("t"));
    assert!(f.launcher_open());
}

#[gpui::test]
fn escape_restores_focus_and_close_tab_closes_the_launcher_first(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), LayoutSnapshot::new(TreeSnapshot::tabs(vec![snap("counted", "a"), snap("notes", "b")])), 800., 500.);
    let dock_focus = f.read(gpui::Focusable::focus_handle);
    let focused = |f: &mut support::Fixture| f.vcx.update(|window, _| dock_focus.is_focused(window));
    assert!(focused(&mut f));

    f.keys(&cmd("t"));
    assert!(f.launcher_open());
    assert!(!focused(&mut f), "the launcher takes focus");
    f.keys("escape");
    assert!(!f.launcher_open());
    assert!(focused(&mut f), "focus goes back where it was");

    // Escape first clears the query, then closes.
    f.keys(&cmd("t"));
    f.keys("x");
    f.keys("escape");
    assert!(f.launcher_open());
    f.keys("escape");
    assert!(!f.launcher_open());

    // Close-tab while the launcher is open closes the launcher, not the tab.
    f.keys(&cmd("t"));
    f.keys(&cmd("w"));
    assert!(!f.launcher_open());
    assert_eq!(f.tab_ids().len(), 2);
    assert!(focused(&mut f));
    f.keys(&cmd("w"));
    assert_eq!(f.tab_ids().len(), 1, "with the launcher closed it closes the tab");
}

fn targets(kind: &str, _cx: &App) -> Vec<WidgetTarget> {
    if kind != "counted" {
        return Vec::new();
    }
    let target = |label: &str, detail: &str, state: Value| WidgetTarget { label: label.into(), detail: detail.into(), state };
    vec![
        target("Follow selection", "Selected project", Value::Null),
        target("Alpha", "Project", json!({"label": "a"})),
        target("Beta", "Project", json!({"label": "b"})),
    ]
}

#[gpui::test]
fn targets_label_open_tabs_and_offer_the_unused_ones(cx: &mut gpui::TestAppContext) {
    let mut f = setup(
        cx,
        &kinds(),
        LayoutSnapshot::new(TreeSnapshot::Tabs { widgets: vec![snap("counted", "a"), snap("counted", "z")], active: 1 }),
        800.,
        500.,
    );
    f.vcx.update(|_, cx| cx.set_global(WidgetTargets(targets)));
    f.keys(&cmd("t"));
    f.keys("c o u n t e d");
    f.keys("enter");
    assert!(f.launcher_open());
    // a matches Alpha, z matches no pinned target (unpinned), Beta isn't open yet.
    for label in ["Alpha", "Follow selection", "Beta"] {
        assert!(f.bounds(row(label)).is_some(), "{label} listed");
    }
    f.keys("end enter");
    assert!(!f.launcher_open());
    assert_eq!(f.active_title().as_deref(), Some("b #0"), "opened with the target's state");
    assert_eq!(f.tab_ids().len(), 3);

    // Back in the instance list, the root filter and cursor were kept for "left".
    f.keys(&cmd("t"));
    f.keys("c o u n t e d");
    f.keys("enter");
    f.keys("left");
    assert!(f.launcher_open());
    assert!(f.bounds(row("Counted")).is_some(), "back to the root list");
    f.keys("escape escape");
    assert!(!f.launcher_open());
}

#[gpui::test]
fn launcher_commands_dispatch_their_action(cx: &mut gpui::TestAppContext) {
    let mut f = setup(cx, &kinds(), LayoutSnapshot::new(TreeSnapshot::tabs(vec![snap("counted", "a")])), 800., 500.);
    f.vcx.update(|_, cx| {
        cx.set_global(LauncherCommands(vec![LauncherCommand {
            label: "Terminal".into(),
            icon: mlc_ui_theme::icons::TERMINAL.into(),
            keywords: "shell console".into(),
            action: Box::new(ShowTerminal),
        }]))
    });
    let terminal = f.shell.read_with(f.vcx, |s, _| s.terminal.clone());
    f.keys(&cmd("t"));
    assert!(f.bounds(row("Terminal")).is_some(), "commands follow the kinds");
    f.keys("s h e l l");
    f.keys("enter");
    assert!(!f.launcher_open());
    assert_eq!(terminal.get(), 1, "the action reached the app root");
    assert_eq!(f.tab_ids().len(), 1, "no view was opened");
}
