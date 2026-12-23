//! Scrolling and resizing the nav widgets, headless on the in-memory mock (docs/specs/scroll.md): one wheel event moves
//! one container, an open menu keeps the wheel off the list behind it, and a resize draws the right density at once.

use gpui::accesskit::Role;
use gpui::{
    AnyView, AppContext as _, Context, Entity, IntoElement, Modifiers, ParentElement as _, Render, Styled as _, TestAppContext, Window, div, point, px,
};
use mlc_protocol::*;
use mlc_ui_kit::sweep::{Findings, Region, Rig, TOL, mount_pane, sizes};
use mlc_ui_kit::test_scene::{a11y_on, a11y_rect, pause, wheel};
use mlc_ui_nav::*;
use mlc_ui_state::{AppStore, MockOptions, MockSource};
use mlc_ui_theme::{Appearance, Theme};
use mlc_ui_workspace::{Axis, Dock, LayoutSnapshot, TreeSnapshot, Widget, WidgetRegistry, WidgetSnapshot};
use serde_json::{Value, json};
use std::cell::Cell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

/// Every scroll container of this crate takes part in scroll arbitration (docs/specs/scroll.md).
#[test]
fn no_raw_scroll_containers() {
    mlc_ui_kit::scroll::lint::assert_no_raw_scrollers(env!("CARGO_MANIFEST_DIR"));
}

// ── the demo projects, and what is on screen ─────────────────────────────────────────────────────────────

fn pump(cx: &mut TestAppContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
    for _ in 0..400 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| done(s)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("condition not reached");
}

/// The demo projects in the store, and the source to send more events from.
fn demo(cx: &mut TestAppContext) -> (Entity<AppStore>, MockSource) {
    let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        let store = AppStore::init(Arc::new(src.clone()), cx);
        mlc_ui_nav::register(cx);
        store
    });
    pump(cx, &store, |s| s.categories.len() == 2 && s.agents.len() == 4 && s.threads.len() == 2 && !s.permissions.is_empty());
    (store, src)
}

/// The posts of the forum of the demo project "malachite".
fn posts(cx: &mut TestAppContext, store: &Entity<AppStore>) -> Vec<ForumThread> {
    store.read_with(cx, |s, _| {
        let cat = s.categories.iter().find(|c| c.name == "malachite").unwrap().id;
        let forum = s.channels_of(cat).iter().find(|c| c.kind == ChannelKind::Forum).unwrap().id;
        s.threads_of(forum).to_vec()
    })
}

/// A window that shows one view, a whole dock or a widget built through the registry.
struct Host(AnyView);

impl Render for Host {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.0.clone())
    }
}

fn region(rig: &mut Rig<'_>, name: &str) -> Region {
    rig.region(name).unwrap_or_else(|| panic!("`{name}` is not drawn"))
}

/// The middle of the element with this debug selector.
fn middle(rig: &mut Rig<'_>, name: &str) -> (f32, f32) {
    let r = region(rig, name);
    ((r.left() + r.right()) / 2., (r.top() + r.bottom()) / 2.)
}

/// Clicks the element assistive technology knows by this label.
fn click(rig: &mut Rig<'_>, role: Option<Role>, label: &str) {
    let (left, top, right, bottom) = a11y_rect(rig.cx, role, label).unwrap_or_else(|| panic!("`{label}` is not drawn"));
    click_at(rig, (left + right) / 2., (top + bottom) / 2.);
}

fn click_at(rig: &mut Rig<'_>, x: f32, y: f32) {
    rig.cx.simulate_click(point(px(x), px(y)), Modifiers::none());
    rig.cx.run_until_parked();
}

// ── resizing ─────────────────────────────────────────────────────────────────────────────────────────────

/// The debug selector of the time of a post that has one when the sidebar is wide (no agent, nothing unread).
fn quiet_post(cx: &mut TestAppContext, store: &Entity<AppStore>) -> String {
    let posts = posts(cx, store);
    let post = store.read_with(cx, |s, _| posts.iter().find(|t| s.agents.values().all(|a| a.room.thread != Some(t.id))).unwrap().id);
    format!("nav-time-th-{post}")
}

/// The width decides whether the posts show their time. It used to be measured after layout and applied by rendering
/// again, so every resize drew one frame with the rows of the old width.
#[gpui::test]
fn the_sidebar_has_the_right_density_in_the_frame_that_resizes_it(cx: &mut TestAppContext) {
    let (store, _) = demo(cx);
    let time = quiet_post(cx, &store);
    for (from, to, shown) in [(400., 250., false), (250., 400., true)] {
        for cached in [true, false] {
            let (mut rig, _) = mount_pane(cx, cached, |window, cx| cx.new(|cx| SidebarWidget::new(Value::Null, window, cx)));
            rig.resize(from, 600.);
            assert_eq!(rig.region(&time).is_some(), !shown, "cached={cached}: settled at {from}");
            rig.resize_first_frame(to, 600.);
            assert_eq!(rig.region(&time).is_some(), shown, "cached={cached}: the first frame at {to}");
        }
    }
}

#[gpui::test]
fn a_resize_does_not_make_the_sidebar_render_itself_again(cx: &mut TestAppContext) {
    let (store, _) = demo(cx);
    let time = quiet_post(cx, &store);
    let (mut rig, sidebar) = mount_pane(cx, true, |window, cx| cx.new(|cx| SidebarWidget::new(Value::Null, window, cx)));
    let notified = Rc::new(Cell::new(0));
    let count = notified.clone();
    let _watch = rig.cx.update(|_, cx| cx.observe(&sidebar.upgrade().unwrap(), move |_, _| count.set(count.get() + 1)));
    for (width, shown) in [(400., true), (250., false), (300., true), (260., false), (900., true)] {
        rig.resize(width, 600.);
        assert_eq!(rig.region(&time).is_some(), shown, "at {width}");
    }
    assert_eq!(notified.get(), 0, "the width is known while the tree is laid out: nothing to draw twice");
}

/// The controls of the last frame, as assistive technology sees them: the children of every node, in window pixels.
fn controls(rig: &mut Rig<'_>) -> Vec<Vec<Region>> {
    let (scale, tree) = rig.cx.update(|window, _| (window.scale_factor(), window.last_a11y_tree_update().cloned().expect("accessibility is on")));
    let nodes: HashMap<_, _> = tree.nodes.iter().map(|(id, node)| (*id, node)).collect();
    let region = |id| {
        let node = nodes.get(id)?;
        let b = node.bounds()?;
        let at = |v: f64| px(v as f32 / scale);
        Some(Region { name: node.label()?.to_string(), bounds: gpui::Bounds::from_corners(point(at(b.x0), at(b.y0)), point(at(b.x1), at(b.y1))) })
    };
    nodes.values().map(|node| node.children().iter().filter_map(region).collect()).collect()
}

/// From the smallest pane the dock gives a widget up to a wide one, no control covers another and none sticks out of the
/// pane, at both ends of the text sizes.
#[gpui::test]
fn the_controls_stay_apart_and_inside_the_pane_at_every_size(cx: &mut TestAppContext) {
    demo(cx);
    let mut found = Findings::default();
    let agents = |view: &str| ("agents", json!({ "scope": "all", "sort": "name", "view": view }));
    for (kind, state) in [
        ("sidebar", Value::Null),
        ("sidebar", json!({ "filter": "live" })),
        ("forum", Value::Null),
        ("forum", json!({ "filter": "i" })),
        agents("list"),
        agents("grid"),
        agents("cards"),
    ] {
        for zoom in [0, 4] {
            // What the dock never goes below: the kind's own minimum, more for larger text (its height with the pane's header).
            let (width, height) = cx.update(|cx| {
                cx.set_global(Theme::desktop_for(Appearance::Dark, zoom, false));
                let (w, h) = cx.global::<WidgetRegistry>().traits(kind).min_size.unwrap();
                let more = (f32::from(cx.global::<Theme>().metrics.text_base) - 15.).max(0.);
                (w + 6. * more, h + 8. * more - 50.)
            });
            let build = state.clone();
            let (_, vcx) = cx.add_window_view(|window, cx| Host(WidgetRegistry::build(kind, build, window, cx).view()));
            let mut rig = Rig::new(vcx);
            a11y_on(rig.cx);
            // The first agent shows its details: the row with the most buttons.
            rig.resize(900., 700.);
            if kind == "agents" && state["view"] != "grid" {
                click(&mut rig, None, &format!("Model, capabilities, usage and permissions · {}", mlc_ui_theme::keys::label("alt-d")));
            }
            for (w, h) in sizes(&[width, width + 40., 520., 900.], &[height, 420., 700.]) {
                rig.resize(w, h);
                let case = format!("{kind} {state} zoom {zoom} {w}x{h}");
                for siblings in controls(&mut rig) {
                    found.disjoint(&case, &siblings);
                    for r in &siblings {
                        found.check("pane", r.left() >= -TOL && r.right() <= w + TOL, || format!("{case}: {} is not in the pane", r.describe()));
                    }
                }
            }
        }
    }
    found.assert_clean("the nav widgets");
}

// ── a scroll container inside another ────────────────────────────────────────────────────────────────────

/// `agent` asks to run a command of `lines` lines. Returns the id of the request.
fn ask(src: &MockSource, agent: &AgentInfo, lines: usize) -> PermissionId {
    let id = PermissionId::new();
    src.emit(Event::PermissionRequested(PermissionRequest {
        id,
        agent: agent.id,
        category: agent.category,
        subject: PermissionSubject::Command {
            command: (0..lines).map(|i| format!("echo step {i}")).collect::<Vec<_>>().join("\n"),
            cwd: PathBuf::from("/w"),
        },
        reason: String::new(),
        signature: "echo *".into(),
        resolution: PermissionResolution::Pending,
        created_ms: 1,
        deadline_ms: None,
        decided_by_timeout: false,
        recommended: None,
    }));
    id
}

/// The command an agent asks to run scrolls inside its card; the cards scroll as a list, a grid or cards.
#[gpui::test]
fn a_long_command_scrolls_in_its_card_alone_and_the_agents_get_the_wheel_at_its_end(cx: &mut TestAppContext) {
    let (store, src) = demo(cx);
    let agent = store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == "Atlas").unwrap().clone());
    let id = ask(&src, &agent, 40);
    pump(cx, &store, |s| s.permissions.contains_key(&id));
    let (command, text, card) = (format!("request-{id}"), format!("request-text-{id}"), format!("agent-card-{}", agent.id));

    for view in ["list", "grid", "cards"] {
        let state = json!({ "scope": "all", "view": view, "sort": "name" });
        let (mut rig, _) = mount_pane(cx, true, |window, cx| cx.new(|cx| AgentsWidget::new(state, window, cx)));
        rig.resize(420., 420.);
        assert_eq!(region(&mut rig, &command).height(), 112., "{view}: the command is cut to its viewport");
        let over = middle(&mut rig, &command);
        // Where the command's text and the card are, from where they started.
        let start = (region(&mut rig, &text).top(), region(&mut rig, &card).top());
        let moved = |rig: &mut Rig<'_>| (region(rig, &text).top() - start.0, region(rig, &card).top() - start.1);

        rig.cx.simulate_event(wheel(over.0, over.1, -30.));
        assert_eq!(moved(&mut rig), (-30., 0.), "{view}: only the command moves");
        // To the end of the command and beyond, in one gesture: the agents stay where they are.
        for _ in 0..10 {
            rig.cx.simulate_event(wheel(over.0, over.1, -200.));
        }
        let (end, list) = moved(&mut rig);
        assert!(end < -300., "{view}: the command is at its end ({end})");
        assert_eq!(list, 0., "{view}: the rest of the flick does not leak into the agents");
        pause(rig.cx);
        rig.cx.simulate_event(wheel(over.0, over.1, -20.));
        assert_eq!(moved(&mut rig), (end - 20., -20.), "{view}: a new flick at the end moves the agents, and the command with its card");
    }
}

/// The text areas of the create dialogs sit in a form that scrolls when the window is short.
#[gpui::test]
fn a_text_area_in_a_dialog_scrolls_alone_and_the_form_gets_the_wheel_at_its_end(cx: &mut TestAppContext) {
    let (store, _) = demo(cx);
    let forum = posts(cx, &store)[0].channel;
    let cat = store.read_with(cx, |s, _| s.channel(forum).unwrap().category);
    let (mut rig, _) = mount_pane(cx, true, |_, cx| overlay(cx));
    rig.resize(620., 420.);
    a11y_on(rig.cx);
    let spawn = || DialogRequest::SpawnAgent { category: Some(cat), forum: None };
    // The dialog, its text area, and another field of the form.
    for (request, area, field) in [
        (DialogRequest::NewPost { forum }, "First message", "Title"),
        (spawn(), "First prompt", "Agent name"),
        (spawn(), "Soul", "Agent name"),
    ] {
        rig.cx.update(|_, cx| open_dialog(request, cx));
        rig.cx.run_until_parked();
        let input = rig.cx.update(|window, cx| {
            let input = match active_dialog(cx) {
                Some(ActiveDialog::Post(d)) => d.read(cx).message_input().clone(),
                Some(ActiveDialog::Spawn(d)) if area == "Soul" => d.read(cx).soul_input(cx),
                Some(ActiveDialog::Spawn(d)) => d.read(cx).prompt_input().clone(),
                _ => panic!("the dialog is open"),
            };
            input.update(cx, |i, cx| {
                i.set_text((0..60).map(|n| format!("line {n}")).collect::<Vec<_>>().join("\n"), cx);
                i.set_cursor(0, cx);
                // Focused now, so that a click in the text below does not make the form bring the field into view.
                i.focus(window, cx);
            });
            input
        });
        rig.cx.run_until_parked();
        let at = |rig: &mut Rig<'_>, label: &str| a11y_rect(rig.cx, Some(Role::TextInput), label).unwrap_or_else(|| panic!("`{label}` is not drawn"));
        // The wheel on the margin of the form brings the top of the text area into view (the form keeps some way to go).
        while at(&mut rig, area).1 > 300. {
            rig.cx.simulate_event(wheel(16., 200., -20.));
        }
        pause(rig.cx);
        let (left, top, ..) = at(&mut rig, area);
        let (x, y) = (left + 200., top + 40.);
        let start = at(&mut rig, field).1;
        // The line of the text a click at the top of the area lands on.
        let line = |rig: &mut Rig<'_>| {
            click_at(rig, left + 60., top + 16.);
            input.read_with(rig.cx, |i, _| i.text()[..i.cursor_offset()].matches('\n').count())
        };
        assert_eq!(line(&mut rig), 0, "{area}: the text starts at its top");

        rig.cx.simulate_event(wheel(x, y, -60.));
        assert_eq!(at(&mut rig, field).1, start, "{area}: the form stays where it is");
        let after = line(&mut rig);
        assert!((2..=4).contains(&after), "{area}: the text moved ({after} lines)");
        for _ in 0..8 {
            rig.cx.simulate_event(wheel(x, y, -400.));
        }
        assert_eq!(at(&mut rig, field).1, start, "{area}: the rest of the flick does not leak into the form");
        let end = line(&mut rig);
        assert!(end > 50, "{area}: the text is at its end (line {end})");
        pause(rig.cx);
        rig.cx.simulate_event(wheel(x, y, -10.));
        assert_eq!(at(&mut rig, field).1, start - 10., "{area}: a new flick at the end of the text moves the form");
        assert_eq!(line(&mut rig), end, "{area}: and not the text");
        rig.cx.update(|_, cx| close_dialog(cx));
        rig.cx.run_until_parked();
    }
}

// ── an open menu ─────────────────────────────────────────────────────────────────────────────────────────

/// While a menu is open the window behind it is dimmed and out of reach: the wheel does not scroll the list away from
/// under its menu, a click beside the menu only closes it, and the menu itself is as reachable as before.
fn menu_over_list<V: Render + Widget>(
    cx: &mut TestAppContext,
    build: impl FnOnce(&mut Window, &mut Context<V>) -> V,
    store: &Entity<AppStore>,
    (button, row, item): (&str, &str, &str),
    sort: &str,
) {
    let (mut rig, view) = mount_pane(cx, true, |window, cx| cx.new(|cx| build(window, cx)));
    let what = view.upgrade().map(|v| rig.cx.update(|_, cx| v.read(cx).kind())).unwrap();
    let saved = |rig: &mut Rig<'_>| rig.cx.update(|_, cx| view.upgrade().unwrap().read(cx).save_state(cx));
    let open = |rig: &mut Rig<'_>| a11y_rect(rig.cx, Some(Role::MenuItem), item).is_some();
    // Wide and short: the menu opens at its button on the right, the list on the left has more rows than fit.
    rig.resize(900., 220.);
    a11y_on(rig.cx);
    store.update(rig.cx, |s, cx| s.select_room(None, cx));
    rig.cx.run_until_parked();
    let top = region(&mut rig, row).top();
    // Beside the menu, on the first line of the row.
    let over = (500., top + 22.);

    click(&mut rig, Some(Role::Button), button);
    assert!(open(&mut rig), "{what}: the menu is open");
    rig.cx.simulate_event(wheel(over.0, over.1, -10.));
    assert_eq!(region(&mut rig, row).top(), top, "{what}: the list behind the menu does not scroll");
    assert!(open(&mut rig), "{what}: and the wheel does not close the menu");

    // Beside the menu a click closes it and nothing else.
    click_at(&mut rig, over.0, over.1);
    assert!(!open(&mut rig), "{what}: a click outside closes the menu");
    assert_eq!(store.read_with(rig.cx, |s, _| s.selected_room), None, "{what}: and does not reach the row behind it");
    // With the menu gone the list takes the wheel and the click again.
    pause(rig.cx);
    rig.cx.simulate_event(wheel(over.0, over.1, -10.));
    assert_eq!(region(&mut rig, row).top(), top - 10., "{what}: the list scrolls");
    click_at(&mut rig, over.0, over.1 - 10.);
    assert!(store.read_with(rig.cx, |s, _| s.selected_room).is_some(), "{what}: the row opens its room");

    // The menu's own rows get the pointer.
    rig.resize(900., 700.);
    click(&mut rig, Some(Role::Button), button);
    click(&mut rig, Some(Role::MenuItem), item);
    assert_eq!(saved(&mut rig).get("sort"), Some(&Value::from(sort)), "{what}: a menu row does what it says");
    assert!(!open(&mut rig), "{what}: and closes the menu");
}

#[gpui::test]
fn the_sidebar_behind_its_open_menu_is_out_of_reach(cx: &mut TestAppContext) {
    let (store, _) = demo(cx);
    // Row 1 is the first channel of the first project.
    let menu = ("Project actions, sorting and filters", "nav-row-1", "Newest first");
    menu_over_list(cx, |window, cx| SidebarWidget::new(Value::Null, window, cx), &store, menu, "newest");
}

#[gpui::test]
fn the_posts_behind_the_open_forum_menu_are_out_of_reach(cx: &mut TestAppContext) {
    let (store, _) = demo(cx);
    let card = format!("forum-card-{}", posts(cx, &store)[0].id);
    let menu = ("Forum actions, filters and sorting", card.as_str(), "Title");
    menu_over_list(cx, |window, cx| ForumWidget::new(Value::Null, window, cx), &store, menu, "title");
}

#[gpui::test]
fn the_agents_behind_their_open_menu_are_out_of_reach(cx: &mut TestAppContext) {
    let (store, _) = demo(cx);
    let first = store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == "Atlas").unwrap().id);
    let card = format!("agent-card-{first}");
    let menu = ("Project scope, filters and sorting", card.as_str(), "Newest");
    let state = json!({ "scope": "all", "sort": "name" });
    menu_over_list(cx, |window, cx| AgentsWidget::new(state, window, cx), &store, menu, "newest");
}

// ── the widgets in a dock that scrolls itself ────────────────────────────────────────────────────────────

/// Where the rows with these debug selectors are (`None`: not on screen, a list draws only the rows in view).
fn tops(rig: &mut Rig<'_>, rows: &[String]) -> Vec<Option<f32>> {
    rows.iter().map(|row| rig.region(row).map(|r| r.top())).collect()
}

/// How far the rows moved between two calls of [`tops`], by those on screen both times.
fn moved(before: &[Option<f32>], now: &[Option<f32>]) -> f32 {
    let by: Vec<f32> = before.iter().zip(now).filter_map(|(a, b)| Some((*b)? - (*a)?)).collect();
    assert!(!by.is_empty(), "no row stayed on screen: {before:?}, then {now:?}");
    assert!(by.iter().all(|d| (d - by[0]).abs() < 0.01), "the rows move together: {by:?}, {before:?} then {now:?}");
    by[0]
}

/// Agents start and stop all the time, and the list sorts who works to the top. What the reader looks at stays where it
/// is, also when the group of its row begins right there.
#[gpui::test]
fn agents_that_start_and_stop_do_not_move_the_list_that_is_read(cx: &mut TestAppContext) {
    let (store, src) = demo(cx);
    let atlas = store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == "Atlas").unwrap().clone());
    let set = |i: usize, id: AgentId, state: AgentState| {
        let mut agent = atlas.clone();
        (agent.id, agent.state) = (id, state);
        (agent.spec.name, agent.created_ms) = (format!("Agent {i:02}"), i as Millis);
        src.emit(Event::AgentUpserted(agent));
    };
    let ids: Vec<AgentId> = (0..30).map(|_| AgentId::new()).collect();
    for (i, id) in ids.iter().enumerate() {
        set(i, *id, if i < 6 { AgentState::Thinking } else { AgentState::Idle });
    }
    pump(cx, &store, |s| s.agents.len() == 34);
    let (mut rig, _) = mount_pane(cx, true, |window, cx| cx.new(|cx| AgentsWidget::new(json!({ "scope": "all" }), window, cx)));
    rig.resize(420., 420.);
    let cards: Vec<String> = ids.iter().map(|id| format!("agent-card-{id}")).collect();
    let (view_top, before) = (100., tops(&mut rig, &cards));
    for _ in 0..12 {
        rig.cx.simulate_event(wheel(200., 300., -195.));
        rig.cx.run_until_parked();
    }
    pause(rig.cx);
    let seen = |rig: &mut Rig<'_>| -> Vec<usize> { (0..30).filter(|i| rig.region(&cards[*i]).is_some_and(|r| r.top() < 420. && r.bottom() > view_top)).collect() };
    let first = seen(&mut rig)[0];
    assert!(before[first].is_none(), "the list is scrolled well down, to agent {first}");

    // Out of sight above: one starts, one stops, and one that is listed below starts.
    for (i, state) in [(first - 3, AgentState::Thinking), (2, AgentState::Idle), (29, AgentState::Thinking), (first - 3, AgentState::Idle)] {
        let before = tops(&mut rig, &cards);
        set(i, ids[i], state);
        rig.cx.run_until_parked();
        assert_eq!(moved(&before, &tops(&mut rig, &cards)), 0., "agent {i} changed");
    }
    // The first one in view goes up to those who work: the others stay.
    let before = tops(&mut rig, &cards);
    set(first, ids[first], AgentState::Thinking);
    rig.cx.run_until_parked();
    assert_eq!(moved(&before, &tops(&mut rig, &cards)), 0., "the first one in view left");
}

#[gpui::test]
fn the_agents_at_their_top_show_the_one_that_comes_in(cx: &mut TestAppContext) {
    let (store, src) = demo(cx);
    let state = json!({ "scope": "all", "sort": "newest" });
    let (mut rig, _) = mount_pane(cx, true, |window, cx| cx.new(|cx| AgentsWidget::new(state, window, cx)));
    rig.resize(420., 420.);
    let mut agent = store.read_with(rig.cx, |s, _| s.agents.values().find(|a| a.spec.name == "Atlas").unwrap().clone());
    (agent.id, agent.created_ms) = (AgentId::new(), now_ms() + 60_000);
    let card = format!("agent-card-{}", agent.id);
    src.emit(Event::AgentUpserted(agent));
    pump(rig.cx, &store, |s| s.agents.len() == 5);
    assert!(rig.region(&card).is_some_and(|r| r.top() < 200.), "{:?}", rig.region(&card));
}

/// A window shorter than the smallest pane of a widget makes the dock itself scroll: then every list is a scroller in
/// a scroller.
#[gpui::test]
fn a_list_in_a_dock_that_is_too_small_scrolls_alone_and_the_dock_gets_the_wheel_at_its_end(cx: &mut TestAppContext) {
    let (store, _) = demo(cx);
    let cards: Vec<String> = posts(cx, &store).iter().map(|t| format!("forum-card-{}", t.id)).collect();
    let agents: Vec<String> = store.read_with(cx, |s, _| s.agents.keys().map(|id| format!("agent-card-{id}")).collect());
    let numbered = |name: &str| (0..60).map(|i| format!("{name}-{i}")).collect::<Vec<_>>();
    let pane = |kind: &str, state: Value| TreeSnapshot::tabs(vec![WidgetSnapshot::new(kind, state)]);
    let all = || json!({ "scope": "all", "sort": "name" });
    // The layout, the rows of its (left) widget, and something in that widget that does not scroll with them.
    for (kind, layout, rows, still) in [
        ("sidebar", pane("sidebar", Value::Null), numbered("nav-row"), "Search projects by name or path"),
        ("forum", pane("forum", Value::Null), cards, "Forum actions, filters and sorting"),
        ("agents", pane("agents", all()), agents, "Project scope, filters and sorting"),
        // The palette fits in any window worth the name; beside a taller widget it is in a dock that does not.
        (
            "palette",
            TreeSnapshot::split(Axis::Horizontal, vec![(0.5, pane("palette", Value::Null)), (0.5, pane("agents", all()))]),
            numbered("palette-row"),
            "Search workspace",
        ),
    ] {
        let layout = LayoutSnapshot::new(layout);
        let (_, vcx) = cx.add_window_view(|window, cx| Host(cx.new(|cx| Dock::from_snapshot(layout, window, cx)).into()));
        let mut rig = Rig::new(vcx);
        rig.resize(if kind == "palette" { 760. } else { 380. }, 200.);
        a11y_on(rig.cx);
        let still = |rig: &mut Rig<'_>| a11y_rect(rig.cx, None, still).unwrap_or_else(|| panic!("{kind}: `{still}` is not drawn")).1;
        let top = still(&mut rig);
        // Scrolls by `dy` over the list: how far that moved the rows, and how far the widget is from where it started.
        let step = |rig: &mut Rig<'_>, dy: f32| {
            let before = tops(rig, &rows);
            rig.cx.simulate_event(wheel(150., 185., dy));
            (moved(&before, &tops(rig, &rows)), still(rig) - top)
        };
        assert_eq!(step(&mut rig, -20.), (-20., 0.), "{kind}: only the list moves");
        // To the end of the list and beyond, in one gesture (small steps, so that some rows stay on screen).
        for _ in 0..60 {
            assert_eq!(step(&mut rig, -40.).1, 0., "{kind}: the rest of the flick does not leak into the dock");
        }
        assert_eq!(step(&mut rig, -20.), (0., 0.), "{kind}: the list is at its end");
        pause(rig.cx);
        assert_eq!(step(&mut rig, -20.), (-20., -20.), "{kind}: a new flick at the end moves the dock with everything in it");
    }
}

/// A flick that scrolls the dock brings the lists under the resting pointer. They are not what the person is scrolling:
/// they stay where they are while the dock goes by.
#[gpui::test]
fn a_list_that_slides_under_the_pointer_while_the_dock_scrolls_stays_put(cx: &mut TestAppContext) {
    let (store, _) = demo(cx);
    let agents: Vec<String> = store.read_with(cx, |s, _| s.agents.keys().map(|id| format!("agent-card-{id}")).collect());
    let pane = |kind: &str, state: Value| TreeSnapshot::tabs(vec![WidgetSnapshot::new(kind, state)]);
    let below = pane("agents", json!({ "scope": "all", "sort": "name" }));
    let layout = LayoutSnapshot::new(TreeSnapshot::split(Axis::Vertical, vec![(0.5, pane("forum", Value::Null)), (0.5, below)]));
    let (_, vcx) = cx.add_window_view(|window, cx| Host(cx.new(|cx| Dock::from_snapshot(layout, window, cx)).into()));
    let mut rig = Rig::new(vcx);
    rig.resize(380., 160.);
    a11y_on(rig.cx);
    let toolbar = |rig: &mut Rig<'_>| a11y_rect(rig.cx, None, "Project scope, filters and sorting").expect("the agents are in the dock").1;
    // The cards by their distance to the toolbar above them: what their own list scrolled.
    let cards = |rig: &mut Rig<'_>| {
        let top = toolbar(rig);
        tops(rig, &agents).into_iter().map(|t| t.map(|t| t - top)).collect::<Vec<_>>()
    };
    let (start, first) = (cards(&mut rig), toolbar(&mut rig));
    // On the topic line of the forum, which does not scroll.
    let mut over = 0;
    for _ in 0..30 {
        rig.cx.simulate_event(wheel(190., 110., -20.));
        assert_eq!(moved(&start, &cards(&mut rig)), 0., "the agents scroll with the dock and not in their list");
        over += usize::from(toolbar(&mut rig) < 60.);
    }
    assert!(first - toolbar(&mut rig) > 300., "the dock scrolled");
    assert!(over > 5, "with the agents' list under the pointer for a while ({over} events)");
}

/// Keys and a dragged row move the list through its handle, next to the wheel.
#[gpui::test]
fn the_keys_and_a_dragged_row_scroll_the_projects_and_the_wheel_goes_on_from_there(cx: &mut TestAppContext) {
    demo(cx);
    let (mut rig, sidebar) = mount_pane(cx, true, |window, cx| cx.new(|cx| SidebarWidget::new(Value::Null, window, cx)));
    rig.resize(300., 260.);
    let rows: Vec<String> = (0..9).map(|i| format!("nav-row-{i}")).collect();
    let first = region(&mut rig, "nav-row-0").top();
    rig.cx.update(|window, cx| {
        let list = sidebar.upgrade().unwrap().read(cx).focus_handle(cx).unwrap();
        window.focus(&list, cx);
    });

    rig.cx.simulate_keystrokes("end");
    assert_eq!(region(&mut rig, "nav-row-8").bottom(), 260., "end shows the last row");
    let end = tops(&mut rig, &rows);
    rig.cx.simulate_event(wheel(100., 150., 30.));
    assert_eq!(moved(&end, &tops(&mut rig, &rows)), 30., "the wheel goes on from the end");
    rig.cx.simulate_keystrokes("home");
    assert_eq!(region(&mut rig, "nav-row-0").top(), first, "home shows the first row");
    rig.cx.simulate_keystrokes("down");
    assert_eq!(region(&mut rig, "nav-row-1").top(), first, "down moves by one row");
    rig.cx.simulate_keystrokes("home");

    // A row dragged to the lower edge scrolls the list a little with every move.
    let start = tops(&mut rig, &rows);
    let (x, y) = middle(&mut rig, "nav-row-1");
    let left = gpui::MouseButton::Left;
    rig.cx.simulate_mouse_down(point(px(x), px(y)), left, Modifiers::none());
    for i in 0..4 {
        rig.cx.simulate_mouse_move(point(px(x), px(246. + i as f32)), left, Modifiers::none());
    }
    let by = moved(&start, &tops(&mut rig, &rows));
    assert!((-48.0..=-24.0).contains(&by), "the dragged row scrolls the list ({by})");
    rig.cx.simulate_mouse_up(point(px(x), px(250.)), left, Modifiers::none());
}
