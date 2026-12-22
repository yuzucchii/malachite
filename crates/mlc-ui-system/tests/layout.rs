//! Layout sweeps of the Processes widget: regions must stay ordered, disjoint and inside their
//! parents at every pane size, in the FIRST frame after a resize and once settled, through a
//! bare pane, a cached pane and a real dock (window resize and divider drag), with and without
//! "Needs you" cards, collapsed groups, the "Make daemon…" editor and larger text.

mod support;
#[path = "layout/daemons.rs"]
mod daemons;
#[path = "layout/gpui_facts.rs"]
mod gpui_facts;
#[path = "layout/scroll.rs"]
mod scroll;

use gpui::{AppContext as _, Entity, TestAppContext};
use mlc_protocol::subzero::*;
use mlc_protocol::*;
use mlc_ui_kit::panel::INSET;
use mlc_ui_state::{AppStore, MockOptions, MockSource};
use mlc_ui_system::*;
use mlc_ui_theme::{Appearance, Theme};
use serde_json::{Value, json};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use support::{Findings, Rig, TOL};

const WIDTHS: [f32; 9] = [1400., 1000., 700., 520., 440., 360., 300., 240., 180.];
const HEIGHTS: [f32; 6] = [900., 600., 420., 300., 220., 160.];

pub(crate) fn pump(cx: &mut TestAppContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
    for _ in 0..400 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| done(s)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("condition not reached");
}

/// What the store holds: the demo data (two "Needs you" items) plus `extra` unbounded
/// processes (more cards); `demo` false: only sub-zero, mlcd and the UI, nothing to attend to.
#[derive(Clone, Copy)]
struct Scenario {
    demo: bool,
    extra: usize,
    zoom: i8,
    collapsed: bool,
}

impl Scenario {
    const NONE: Scenario = Scenario { demo: false, extra: 0, zoom: 0, collapsed: false };
    const DEMO: Scenario = Scenario { demo: true, extra: 0, zoom: 0, collapsed: false };
    const MANY: Scenario = Scenario { demo: true, extra: 4, zoom: 0, collapsed: false };

    fn attention(&self) -> usize { usize::from(self.demo) * 2 + self.extra }

    fn label(&self, host: &str) -> String {
        format!("{host} attention={} zoom={}{}", self.attention(), self.zoom, if self.collapsed { " collapsed" } else { "" })
    }
}

/// A process with no predictable end (the `n`th): it needs attention.
fn endless(n: u32) -> ProcInfo {
    let started = now_ms() - (n as u64 + 1) * 90_000;
    let pid = 50_000 + n;
    ProcInfo {
        key: ProcKey { pid, start_us: started * 1000 + pid as u64 },
        ppid: 1,
        pgid: pid,
        owner: ProcOwner::Other(format!("tool-{n}")),
        argv: ["tail", "-f", "/var/log/malachite/a-rather-long-path/that/keeps/going/on/and/on/service.log"]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        signature: "tail -f".into(),
        started_ms: started,
        lifetime: LifetimeKind::Unbounded,
        estimate: EstimateSource::Unknown,
        deadline_ms: None,
        mem_bytes: 48 * 1024 * 1024,
        cpu_cores: 0.04,
        state: ProcState::Running,
        tracked_via: TrackedVia::Tag,
    }
}

/// Sets up the store (and the theme zoom) for `s`; returns it with the widget's saved state.
fn fixture(cx: &mut TestAppContext, s: Scenario) -> (Entity<AppStore>, Value) {
    let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: s.demo, permission_every: 0 });
    let store = cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        cx.set_global(Theme::desktop_for(Appearance::Dark, s.zoom, false));
        let store = AppStore::init(Arc::new(src.clone()), cx);
        mlc_ui_system::register(cx);
        store
    });
    pump(cx, &store, |st| st.subzero.is_connected() && !st.subzero.procs.is_empty());
    for n in 0..s.extra {
        src.emit(Event::Subzero(SzEvent::ProcStarted(endless(n as u32))));
    }
    pump(cx, &store, |st| st.subzero.attention().len() >= s.extra);
    let state = if s.collapsed {
        let tags: Vec<String> = store.read_with(cx, |st, _| st.subzero.by_owner().into_iter().map(|(o, _)| o.tag()).collect());
        json!({ "collapsed": tags })
    } else {
        Value::Null
    };
    (store, state)
}

fn build(state: Value) -> impl FnOnce(&mut gpui::Window, &mut gpui::App) -> Entity<ProcessesWidget> {
    move |window, cx| cx.new(|cx| ProcessesWidget::new(state, window, cx))
}

// ───────────────────────── what the widget must look like ─────────────────────────

/// Row height and the pane height a dock never goes below, at the active theme's text size.
fn theme_numbers(rig: &mut Rig<'_>) -> (f32, f32) {
    rig.cx.update(|_, cx| {
        let m = &cx.global::<Theme>().metrics;
        let row = ROW_HEIGHT.max(f32::from(m.text_sm) + 19.);
        // `processes_traits().min_size` is 280 incl. the 50 px tab bar, growing 8 px per px of text above 15.
        let dock_min = processes_traits().min_size.unwrap().1 - 50. + 8. * (f32::from(m.text_base) - 15.).max(0.);
        (row, dock_min)
    })
}

/// Check every invariant of one frame of the widget and record violations under `case`.
fn check_frame(rig: &mut Rig<'_>, case: &str, found: &mut Findings) {
    let Some(root) = rig.region("sz-processes") else {
        found.push("missing", format!("{case}: the widget did not render"));
        return;
    };
    let (row_h, dock_min) = theme_numbers(rig);
    // The page: header, then "Needs you", then the process table (or the empty state).
    let body = if rig.region("sz-body").is_some() { "sz-body" } else { "sz-empty" };
    let page = rig.regions(&["sz-header", "sz-attention", body]);
    found.stacked(case, &page);
    found.disjoint(case, &page);
    for part in &page {
        found.inside(case, part, &root);
    }

    // The header: summary, meter and the connection banner stack inside it.
    if let Some(header) = rig.region("sz-header") {
        let parts = rig.regions(&["sz-summary", "sz-meter", "sz-banner"]);
        found.stacked(&format!("{case} header"), &parts);
        for part in &parts {
            found.inside(&format!("{case} header"), part, &header);
        }
    }
    // The meter: three columns side by side, each holding its label, value and bar.
    if let Some(budget) = rig.region("sz-budget") {
        let cols = rig.regions(&["sz-meter-cpu", "sz-meter-ram", "sz-meter-gpu"]);
        found.beside(&format!("{case} meter"), &cols);
        found.disjoint(&format!("{case} meter"), &cols);
        for col in &cols {
            found.inside(&format!("{case} meter"), col, &budget);
            let key = col.name.trim_start_matches("sz-meter-").to_string();
            let label = rig.region(&format!("sz-meter-{key}-label")).unwrap();
            let value = rig.region(&format!("sz-meter-{key}-value")).unwrap();
            found.inside(&format!("{case} meter {key} label"), &label, col);
            found.inside(&format!("{case} meter {key} value"), &value, col);
            found.beside(&format!("{case} meter {key}"), &[label, value]);
        }
    }
    // "Needs you": the cards stack inside the section's width; each card's parts stack inside it.
    if let Some(att) = rig.region("sz-attention") {
        let title = rig.region("sz-att-title").unwrap();
        let cards = rig.indexed("sz-att-card-", 64);
        let mut stack = vec![title];
        stack.extend(cards.iter().cloned());
        found.stacked(&format!("{case} attention"), &stack);
        for card in &cards {
            let ix = card.name.trim_start_matches("sz-att-card-").to_string();
            let c = format!("{case} card {ix}");
            let inner = rig.regions(&[
                &format!("sz-att-head-{ix}"),
                &format!("sz-att-why-{ix}"),
                &format!("sz-att-cmd-{ix}"),
                &format!("sz-att-actions-{ix}"),
            ]);
            found.stacked(&c, &inner);
            for part in &inner {
                found.inside(&c, part, card);
            }
            // Horizontally every card sits inside the section (vertically the section scrolls).
            found.check("inside", card.left() >= att.left() - TOL && card.right() <= att.right() + TOL, || {
                format!("{c}: {} sticks out of the section {}", card.describe(), att.describe())
            });
        }
    }
    // The table: column header above the list box, both inside the body.
    if let Some(body) = rig.region("sz-body") {
        let head = rig.region("sz-colhead").unwrap();
        let list = rig.region("sz-list-box").unwrap();
        found.stacked(&format!("{case} table"), &[head.clone(), list.clone()]);
        found.inside(&format!("{case} table"), &head, &body);
        found.inside(&format!("{case} table"), &list, &body);
        let l = rig.region("sz-list").unwrap();
        found.check("inside", (l.top() - list.top()).abs() <= TOL && (l.bottom() - list.bottom()).abs() <= TOL, || {
            format!("{case}: the list {} is not its box {}", l.describe(), list.describe())
        });
        // The table is never squeezed away: a row fits at any height down to 160 px, two rows at
        // the pane height the dock itself never goes below.
        let height = root.height();
        if height >= 160. {
            found.check("squeezed", list.height() >= row_h - TOL, || {
                format!("{case}: the list box {} has no room for one row ({row_h} px)", list.describe())
            });
        }
        if height >= dock_min {
            found.check("squeezed", list.height() >= 2. * row_h - TOL, || {
                format!("{case}: the list box {} has no room for two rows ({} px)", list.describe(), 2. * row_h)
            });
        }

        // Column header cells: side by side inside the header.
        let heads = rig.regions(&[
            "sz-col-dot",
            "sz-col-command",
            "sz-col-lifetime",
            "sz-col-time",
            "sz-col-mem",
            "sz-col-cpu",
            "sz-col-state",
            "sz-col-kill",
        ]);
        found.beside(&format!("{case} colhead"), &heads);
        for h in &heads {
            found.inside(&format!("{case} colhead"), h, &head);
        }

        // Rows: visible ones stack, sit inside the list box horizontally, and their cells stay
        // side by side inside the row and line up with the column header.
        let rows = rig.indexed("sz-row-", 200);
        found.stacked(&format!("{case} rows"), &rows);
        found.disjoint(&format!("{case} rows"), &rows);
        // A list box with room for a row has one on screen (the sweep cannot pass by drawing nothing).
        if list.height() >= row_h {
            found.check("rows", rows.first().is_some_and(|r| r.top() < list.bottom()), || {
                format!("{case}: the list box {} has room for a row but none was drawn", list.describe())
            });
        }
        for row in &rows {
            let ix = row.name.trim_start_matches("sz-row-").to_string();
            if row.top() >= list.bottom() - TOL {
                continue; // below the list box: rendered, but clipped
            }
            let c = format!("{case} row {ix}");
            found.check("inside", row.left() >= list.left() - TOL && row.right() <= list.right() + TOL, || {
                format!("{c}: {} sticks out of the list box {} horizontally", row.describe(), list.describe())
            });
            let kinds = ["dot", "command", "lifetime", "time", "mem", "cpu", "state", "kill"];
            let cells: Vec<_> = kinds.iter().filter_map(|k| rig.region(&format!("sz-cell-{ix}-{k}"))).collect();
            found.beside(&c, &cells);
            found.disjoint(&c, &cells);
            // An owner row has no lifetime or time cell: its label cell runs through those
            // columns, so only its left edge lines up with the "Command" header.
            let owner = rig.region(&format!("sz-group-{ix}")).is_some();
            // The row's own box (its hover background) holds the cells; the scrollbar's track is
            // the last INSET px of the list, and nothing of a row may run under it.
            let boxed = rig.region(&format!("sz-{}-{ix}", if owner { "group" } else { "rowbox" })).expect("a row has its box");
            for cell in &cells {
                found.inside(&c, cell, row);
                found.inside(&c, cell, &boxed);
                found.check("scrollbar", cell.right() <= list.right() - INSET + TOL, || {
                    format!("{c}: {} runs under the scrollbar track of {}", cell.describe(), list.describe())
                });
            }
            for cell in &cells {
                let kind = cell.name.rsplit('-').next().unwrap();
                let Some(h) = heads.iter().find(|h| h.name == format!("sz-col-{kind}")) else {
                    found.check("aligned", false, || format!("{c}: cell {} has a column the header hides", cell.describe()));
                    continue;
                };
                let left = (h.left() - cell.left()).abs() <= TOL;
                let right = (h.right() - cell.right()).abs() <= TOL;
                let ok = if owner && kind == "command" { left } else { left && right };
                found.check("aligned", ok, || format!("{c}: cell {} is not under its column header {}", cell.describe(), h.describe()));
            }
        }
    }
}

/// Every size, shrinking first, then growing back (a resize is not only ever a shrink).
fn sweep(rig: &mut Rig<'_>, label: &str, found: &mut Findings) {
    let all = support::sizes(&WIDTHS, &HEIGHTS);
    for (w, h) in all.iter().copied().chain(all.iter().rev().copied()) {
        rig.resize(w, h);
        check_frame(rig, &format!("{label} {w}x{h}"), found);
    }
}

// ───────────────────────────── settled layout ─────────────────────────────

fn settled(cx: &mut TestAppContext, s: Scenario, host: &str) -> Findings {
    let (_store, state) = fixture(cx, s);
    let mut found = Findings::default();
    let mut rig = match host {
        "pane" => support::mount_pane(cx, false, build(state)).0,
        "cached" => support::mount_pane(cx, true, build(state)).0,
        _ => support::mount_dock(cx, "processes", state).0,
    };
    sweep(&mut rig, &s.label(host), &mut found);
    found
}

#[gpui::test]
fn pane_without_attention_stays_ordered_at_every_size(cx: &mut TestAppContext) {
    settled(cx, Scenario::NONE, "pane").assert_clean("the Processes widget in a pane");
}

#[gpui::test]
fn pane_with_demo_attention_stays_ordered_at_every_size(cx: &mut TestAppContext) {
    settled(cx, Scenario::DEMO, "pane").assert_clean("the Processes widget in a pane");
}

#[gpui::test]
fn pane_with_many_cards_stays_ordered_at_every_size(cx: &mut TestAppContext) {
    settled(cx, Scenario::MANY, "pane").assert_clean("the Processes widget in a pane");
}

#[gpui::test]
fn cached_pane_stays_ordered_at_every_size(cx: &mut TestAppContext) {
    settled(cx, Scenario::DEMO, "cached").assert_clean("the Processes widget in a cached pane");
}

#[gpui::test]
fn dock_pane_stays_ordered_when_the_window_resizes(cx: &mut TestAppContext) {
    settled(cx, Scenario::DEMO, "dock").assert_clean("the Processes widget in a dock");
}

#[gpui::test]
fn collapsed_groups_stay_ordered_at_every_size(cx: &mut TestAppContext) {
    settled(cx, Scenario { collapsed: true, ..Scenario::DEMO }, "pane").assert_clean("the Processes widget with collapsed groups");
}

#[gpui::test]
fn larger_text_stays_ordered_at_every_size(cx: &mut TestAppContext) {
    settled(cx, Scenario { zoom: 4, ..Scenario::DEMO }, "pane").assert_clean("the Processes widget at the largest text size");
}

#[gpui::test]
fn dock_pane_stays_ordered_when_its_divider_moves(cx: &mut TestAppContext) {
    let (_store, state) = fixture(cx, Scenario::DEMO);
    let mut found = Findings::default();
    let (mut rig, dock) = support::mount_dock(cx, "processes", state);
    for height in [800., 560., 420.] {
        rig.resize(1400., height);
        // Drag the divider left, then right again: the pane is resized by its neighbour.
        let drags = [1000., 800., 640., 520., 440., 400., 360., 330., 480., 760., 1100.];
        for x in drags {
            support::drag_divider(&mut rig, &dock, x);
            let w = rig.region("sz-processes").map(|r| r.width()).unwrap_or(0.);
            check_frame(&mut rig, &format!("dock divider -> x {x} (pane {w:.0} wide) x {height}"), &mut found);
        }
    }
    found.assert_clean("the Processes widget while its dock divider moves");
}

#[gpui::test]
fn make_daemon_editor_stays_ordered_at_every_size(cx: &mut TestAppContext) {
    let (store, state) = fixture(cx, Scenario::DEMO);
    let vite = store.read_with(cx, |st, _| st.subzero.procs.values().find(|p| p.lifetime == LifetimeKind::Unbounded).unwrap().key);
    let (mut rig, widget) = support::mount_pane(cx, true, build(state));
    rig.cx.update(|window, cx| {
        let widget = widget.upgrade().expect("mounted");
        widget.update(cx, |w, cx| w.begin_promote(vite, window, cx));
    });
    rig.cx.run_until_parked();
    let mut found = Findings::default();
    sweep(&mut rig, "editor", &mut found);
    found.assert_clean("the Processes widget with the Make daemon editor open");
}

/// However short the pane is, "Needs you" keeps the line of its title (the cards scroll under it).
#[gpui::test]
fn needs_you_keeps_its_title_in_the_shortest_pane(cx: &mut TestAppContext) {
    let (_store, state) = fixture(cx, Scenario::DEMO);
    let (mut rig, _) = support::mount_pane(cx, true, build(state));
    for height in [140., 120., 90., 60.] {
        rig.resize(700., height);
        let (section, title) = (rig.region("sz-attention").unwrap(), rig.region("sz-att-title").unwrap());
        assert!(title.height() > 0. && title.bottom() <= section.bottom() + TOL, "{height} px: {} is not in {}", title.describe(), section.describe());
        assert!(section.height() >= 32. - TOL, "{height} px: {}", section.describe());
    }
}

// ───────────────────────────── scrolling still works ─────────────────────────────

fn wheel(at: gpui::Point<gpui::Pixels>, dy: f32) -> gpui::ScrollEvent {
    gpui::ScrollEvent {
        position: at,
        delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), gpui::px(dy))),
        modifiers: gpui::Modifiers::none(),
        touch_phase: gpui::TouchPhase::Moved,
        ..Default::default()
    }
}

/// The wheel moves the table's rows and the "Needs you" cards, each only when the pointer is over
/// it, in a plain pane, a cached pane and a dock (the table is a container query's child, drawn
/// through the dock's cached view).
#[gpui::test]
fn the_wheel_scrolls_the_table_and_the_cards(cx: &mut TestAppContext) {
    let (_store, state) = fixture(cx, Scenario::DEMO);
    for host in ["pane", "cached", "dock"] {
        let mut rig = match host {
            "pane" => support::mount_pane(cx, false, build(state.clone())).0,
            "cached" => support::mount_pane(cx, true, build(state.clone())).0,
            _ => support::mount_dock(cx, "processes", state.clone()).0,
        };
        // 600 px high: the cards need more than their half, the table more than its box.
        rig.resize(900., 600.);
        let list = rig.region("sz-list-box").unwrap();
        let row = |rig: &mut Rig<'_>| {
            let row = rig.region("sz-row-0").unwrap_or_else(|| panic!("{host}: row 0 is not drawn"));
            row.top() - rig.region("sz-list-box").unwrap().top()
        };
        let card = |rig: &mut Rig<'_>| {
            let card = rig.region("sz-att-card-0").unwrap_or_else(|| panic!("{host}: card 0 is not drawn"));
            card.top() - rig.region("sz-attention").unwrap().top()
        };
        assert_eq!(row(&mut rig), 0., "{host}: the table starts at its first row");
        let before_card = card(&mut rig);

        // Less than a row (32 px): row 0 is still drawn (the list only draws the rows in view).
        rig.cx.simulate_event(wheel(list.bounds.center(), -20.));
        rig.cx.run_until_parked();
        assert_eq!(row(&mut rig), -20., "{host}: the wheel over the table moved its rows");
        assert_eq!(card(&mut rig), before_card, "{host}: ... and not the cards");

        let att = rig.region("sz-attention").unwrap();
        rig.cx.simulate_event(wheel(att.bounds.center(), -30.));
        rig.cx.run_until_parked();
        assert_eq!(card(&mut rig), before_card - 30., "{host}: the wheel over the cards moved the cards");
        assert_eq!(row(&mut rig), -20., "{host}: ... and not the table");
    }
}

// ───────────────────────────── the first frame after a resize ─────────────────────────────

/// The first frame drawn at the new size must already be right: nothing may wait for a measurement
/// of that frame and a re-render on the next one. Mount at one width, resize to another and read
/// the very first frame at the new size.
fn first_frames(cx: &mut TestAppContext, s: Scenario, cached: bool) -> Findings {
    let (_store, state) = fixture(cx, s);
    let mut found = Findings::default();
    for from in [1400., 180.] {
        for to in WIDTHS.into_iter().filter(|w| *w != from) {
            for height in [900., 420., 300.] {
                let (mut rig, _) = support::mount_pane(cx, cached, build(state.clone()));
                rig.resize(from, height);
                rig.resize_first_frame(to, height);
                check_frame(&mut rig, &format!("first frame {from}->{to}x{height}"), &mut found);
            }
        }
    }
    found
}

#[gpui::test]
fn first_frame_after_a_resize_is_already_laid_out(cx: &mut TestAppContext) {
    first_frames(cx, Scenario::DEMO, false).assert_clean("the first frame of the Processes widget after a resize");
}

#[gpui::test]
fn first_frame_after_a_resize_is_already_laid_out_in_a_cached_pane(cx: &mut TestAppContext) {
    first_frames(cx, Scenario::DEMO, true).assert_clean("the first frame of the Processes widget after a resize (cached pane)");
}

#[gpui::test]
fn first_frame_with_larger_text_is_already_laid_out(cx: &mut TestAppContext) {
    first_frames(cx, Scenario { zoom: 4, ..Scenario::DEMO }, true).assert_clean("the first frame at the largest text size");
}

/// Resizing changes nothing the widget owns: it must not need to render itself again to follow
/// its box (`notify`), at any width, in either direction.
#[gpui::test]
fn resizing_never_asks_the_widget_to_render_again(cx: &mut TestAppContext) {
    let (_store, state) = fixture(cx, Scenario::DEMO);
    for cached in [false, true] {
        let (mut rig, widget) = support::mount_pane(cx, cached, build(state.clone()));
        let notifies = Rc::new(Cell::new(0));
        let n = notifies.clone();
        let _sub = rig.cx.update(|_, cx| {
            let widget: Entity<ProcessesWidget> = widget.upgrade().expect("mounted");
            cx.observe(&widget, move |_, _| n.set(n.get() + 1))
        });
        let sequence = [1400., 1000., 700., 600., 520., 440., 400., 360., 300., 240., 180., 240., 360., 520., 700., 1000., 1400.];
        for w in sequence {
            rig.resize(w, 600.);
            assert_eq!(
                notifies.get(),
                0,
                "cached={cached}: the widget re-rendered itself after a resize to {w} px wide (a measurement fed back into its state)"
            );
        }
    }
}
