//! The terminal as a dock widget: several instances, the toggle, saved state, hidden tabs and
//! the old layouts. On the mock source, so nothing here spawns a process (the process-backed
//! lifetime test lives next to the code, in `app/terminal/tests.rs`).

use std::sync::{Arc, Once};
use std::time::Duration;

use gpui::{Entity, TestAppContext, VisualTestContext};
use mlc_ui_app::{MalachiteRoot, ResetLayout, ShowTerminal, ToggleTerminal};
use mlc_ui_state::{AppStore, MockOptions, MockSource};
use mlc_ui_workspace::{LayoutSnapshot, TreeSnapshot, WidgetSnapshot, WidgetRegistry};
use serde_json::{Value, json};

fn test_home() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("mlc-ui-app-terminal-widget-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("test MLC_HOME");
        // SAFETY: set once, before any test of this binary reads the environment.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
    });
}

fn open_root(cx: &mut TestAppContext) -> (Entity<MalachiteRoot>, &mut VisualTestContext) {
    test_home();
    let store = cx.update(|cx| {
        let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
        mlc_ui_app::init(Arc::new(src), cx)
    });
    for _ in 0..400 {
        cx.run_until_parked();
        if store.read_with(cx, |s: &AppStore, _| s.categories.len() == 2 && !s.agents.is_empty()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let (root, vcx) = cx.add_window_view(MalachiteRoot::new);
    vcx.run_until_parked();
    (root, vcx)
}

/// (tab id, live) of every terminal tab.
fn terminals(root: &Entity<MalachiteRoot>, cx: &mut VisualTestContext) -> Vec<(mlc_ui_workspace::TabId, bool)> {
    cx.update(|_, cx| {
        let dock = root.read(cx).dock().clone();
        dock.read(cx).tabs().into_iter().filter(|t| t.kind_str() == "terminal").map(|t| (t.id(), t.is_live())).collect()
    })
}

fn terminal_state(root: &Entity<MalachiteRoot>, tab: mlc_ui_workspace::TabId, cx: &mut VisualTestContext) -> Value {
    cx.update(|_, cx| root.read(cx).dock().read(cx).tab(tab).map(|t| t.save_state(cx)).unwrap_or(Value::Null))
}

fn terminal_focused(root: &Entity<MalachiteRoot>, cx: &mut VisualTestContext) -> bool {
    cx.update(|window, cx| {
        let dock = root.read(cx).dock().clone();
        let focused = dock.read(cx).active_widget().and_then(|w| w.focus_handle(cx)).is_some_and(|h| h.contains_focused(window, cx));
        focused && dock.read(cx).active_widget().is_some_and(|w| w.kind(cx) == "terminal")
    })
}

#[gpui::test]
fn the_terminal_is_a_registered_widget_kind(cx: &mut TestAppContext) {
    let (_root, cx) = open_root(cx);
    cx.update(|_, cx| {
        let registry = cx.global::<WidgetRegistry>();
        assert!(registry.contains("terminal"));
        let traits = registry.traits("terminal");
        assert!(traits.keep_alive && traits.min_size.is_some());
    });
}

#[gpui::test]
fn the_toggle_opens_a_terminal_then_goes_back_without_closing_it(cx: &mut TestAppContext) {
    let (root, cx) = open_root(cx);
    assert!(terminals(&root, cx).is_empty(), "no terminal in the default layout");
    let before = cx.update(|_, cx| root.read(cx).dock().read(cx).active_pane());

    cx.simulate_keystrokes("secondary-shift-t");
    cx.run_until_parked();
    assert_eq!(terminals(&root, cx).len(), 1);
    assert!(terminal_focused(&root, cx), "the new terminal has focus");
    assert!(cx.update(|_, cx| root.read(cx).is_terminal_open()));

    // From inside the terminal the toggle goes back to the pane it came from; nothing closes.
    cx.simulate_keystrokes("secondary-shift-t");
    cx.run_until_parked();
    assert_eq!(terminals(&root, cx).len(), 1);
    assert!(!terminal_focused(&root, cx));
    assert_eq!(cx.update(|_, cx| root.read(cx).dock().read(cx).active_pane()), before);

    // From elsewhere it focuses the same terminal again instead of opening another.
    cx.dispatch_action(ToggleTerminal);
    cx.dispatch_action(ShowTerminal);
    cx.run_until_parked();
    assert_eq!(terminals(&root, cx).len(), 1);
    assert!(terminal_focused(&root, cx));

    // Reset Layout replaces the layout: the terminal goes with it.
    cx.dispatch_action(ResetLayout);
    cx.run_until_parked();
    assert!(terminals(&root, cx).is_empty());
}

#[gpui::test]
fn several_terminals_can_be_open(cx: &mut TestAppContext) {
    let (root, cx) = open_root(cx);
    cx.update(|window, cx| root.update(cx, |r, cx| r.show_terminal(window, cx)));
    cx.simulate_keystrokes("secondary-alt-t");
    cx.run_until_parked();
    cx.update(|window, cx| root.update(cx, |r, cx| r.new_terminal(window, cx)));
    cx.run_until_parked();
    let all = terminals(&root, cx);
    assert_eq!(all.len(), 3, "{all:?}");
    assert!(terminal_focused(&root, cx), "the newest one has focus");

    // `ShowTerminal` reuses one instead of adding another.
    cx.dispatch_action(ShowTerminal);
    cx.run_until_parked();
    assert_eq!(terminals(&root, cx).len(), 3);

    // "Open terminal" for a project: a terminal pinned to it, found again the next time.
    let project = cx.update(|_, cx| AppStore::global(cx).read(cx).categories[1].id);
    cx.update(|window, cx| root.update(cx, |r, cx| r.open_terminal_in(project, String::new(), window, cx)));
    cx.run_until_parked();
    cx.update(|window, cx| root.update(cx, |r, cx| r.open_terminal_in(project, "crates".into(), window, cx)));
    cx.run_until_parked();
    let all = terminals(&root, cx);
    let pinned: Vec<_> = all.iter().filter(|(tab, _)| terminal_state(&root, *tab, cx).get("category") == Some(&json!(project.to_string()))).collect();
    assert_eq!(pinned.len(), 1, "one terminal pinned to the project, reused: {all:?}");
}

#[gpui::test]
fn a_terminal_saves_its_history_and_folder_and_restores_them(cx: &mut TestAppContext) {
    let (root, cx) = open_root(cx);
    cx.update(|window, cx| root.update(cx, |r, cx| r.show_terminal(window, cx)));
    cx.run_until_parked();
    cx.simulate_input("echo hi");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.simulate_input("half typed");
    let (tab, _) = terminals(&root, cx)[0];
    let state = terminal_state(&root, tab, cx);
    assert_eq!(state["v"], json!(1));
    let session = &state["sessions"][0];
    assert_eq!(session["history"], json!(["echo hi"]), "{state}");
    assert_eq!(session["draft"], json!("half typed"));
    assert!(state.get("transcript").is_none() && !state.to_string().contains("\"hi\""), "the transcript is never saved: {state}");

    // The whole layout round-trips: a fresh window restores the terminal with its history.
    let layout = cx.update(|_, cx| root.read(cx).dock().read(cx).snapshot(cx).to_json());
    cx.update(|window, cx| {
        root.update(cx, |r, cx| {
            r.dock().clone().update(cx, |dock, cx| {
                let snap = LayoutSnapshot::from_json(layout).expect("valid layout");
                dock.restore(snap, window, cx);
            })
        })
    });
    cx.run_until_parked();
    let (tab, live) = terminals(&root, cx)[0];
    // Hidden or shown, the saved state is the same; shown, the history is back in the widget.
    let again = terminal_state(&root, tab, cx);
    assert_eq!(again["sessions"][0]["history"], json!(["echo hi"]), "live={live} {again}");
    assert_eq!(again["sessions"][0]["draft"], json!("half typed"));
}

#[gpui::test]
fn a_hidden_terminal_stays_alive(cx: &mut TestAppContext) {
    let (root, cx) = open_root(cx);
    cx.update(|window, cx| root.update(cx, |r, cx| r.show_terminal(window, cx)));
    cx.run_until_parked();
    let (tab, _) = terminals(&root, cx)[0];
    let entity = cx.update(|_, cx| root.read(cx).dock().read(cx).tab(tab).and_then(|t| t.entity_id()).expect("live"));

    // Another view takes its place in the pane: the terminal is hidden, not discarded.
    let (pane, ix) = cx.update(|_, cx| root.read(cx).dock().read(cx).locate_tab(tab).expect("located"));
    cx.update(|window, cx| {
        root.update(cx, |r, cx| {
            r.dock().clone().update(cx, |dock, cx| {
                let files = WidgetRegistry::build("files", Value::Null, window, cx);
                dock.add_widget(files, Some(pane), window, cx);
            })
        })
    });
    cx.run_until_parked();
    let (visible, _) = cx.update(|_, cx| {
        let dock = root.read(cx).dock().read(cx);
        (dock.is_tab_visible(tab), ix)
    });
    assert!(!visible, "the terminal is behind the new tab");
    assert_eq!(terminals(&root, cx), vec![(tab, true)], "still a live widget");
    let same = cx.update(|_, cx| root.read(cx).dock().read(cx).tab(tab).and_then(|t| t.entity_id()));
    assert_eq!(same, Some(entity), "the very same entity, so its commands were not killed");

    // Closing its tab is what releases it.
    cx.update(|window, cx| root.update(cx, |r, cx| r.dock().clone().update(cx, |d, cx| d.close_tab(tab, window, cx))));
    cx.run_until_parked();
    assert!(terminals(&root, cx).is_empty());
}

#[gpui::test]
fn an_older_layout_with_a_terminal_tab_gets_a_live_terminal(cx: &mut TestAppContext) {
    let (root, cx) = open_root(cx);
    let layout = LayoutSnapshot::new(TreeSnapshot::tabs(vec![WidgetSnapshot::kind("chat"), WidgetSnapshot::kind("terminal")]));
    cx.update(|window, cx| root.update(cx, |r, cx| r.dock().clone().update(cx, |d, cx| d.restore(layout, window, cx))));
    cx.run_until_parked();
    let (tab, _) = terminals(&root, cx)[0];
    cx.update(|window, cx| root.update(cx, |r, cx| r.dock().clone().update(cx, |d, cx| d.activate_tab(tab, window, cx))));
    cx.run_until_parked();
    assert_eq!(terminals(&root, cx), vec![(tab, true)]);
    // A `null` state follows the selection: nothing is pinned.
    assert_eq!(terminal_state(&root, tab, cx).get("category"), None);
}

#[gpui::test]
fn escape_clears_the_line_and_then_leaves_the_terminal(cx: &mut TestAppContext) {
    let (root, cx) = open_root(cx);
    cx.update(|window, cx| root.update(cx, |r, cx| r.show_terminal(window, cx)));
    cx.run_until_parked();
    cx.simulate_input("unsent");
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(terminal_focused(&root, cx), "the first Escape only clears the line");
    let (tab, _) = terminals(&root, cx)[0];
    assert_eq!(terminal_state(&root, tab, cx)["sessions"][0]["draft"], json!(""));
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(!terminal_focused(&root, cx), "the second one goes back to the previous pane");
    assert_eq!(terminals(&root, cx).len(), 1, "and nothing is closed");
}
