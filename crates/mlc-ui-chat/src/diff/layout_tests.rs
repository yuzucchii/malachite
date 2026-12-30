//! The layout of the diff inspector at every pane size: its parts stay in order, apart and inside the pane, in the FIRST
//! frame drawn at a new size as well as once the frames have settled.

use gpui::{TestAppContext, WeakEntity};
use mlc_ui_kit::sweep::{Findings, Region, Rig, mount_pane, sizes};
use mlc_ui_kit::test_scene::a11y_on;

use super::scroll_tests::project;
use super::*;
use crate::test_stage::{across, compare_frames, controls, pump};

const WIDTHS: [f32; 7] = [1400., 1000., 700., 500., 400., 336., 320.];
const HEIGHTS: [f32; 9] = [900., 700., 500., 470., 450., 400., 300., 230., 200.];

/// What the inspector shows.
#[derive(Clone, Copy, Debug)]
enum Look {
    Changes,
    History,
    /// The history could not be read again; what was read is still shown.
    Error,
    /// A search that finds nothing.
    Nothing,
    /// A branch with a long name, whose merge command is shown.
    Branch,
}

const LOOKS: [Look; 5] = [Look::Changes, Look::History, Look::Error, Look::Nothing, Look::Branch];
const BRANCH: &str = "agent/a-branch-with-quite-a-long-name-1a2b";

/// The inspector on the staged project, in a pane of 1000 by 700.
fn mount(cx: &mut TestAppContext, look: Look) -> (Rig<'_>, WeakEntity<DiffWidget>) {
    let (mut rig, diff) = mount_pane(cx, true, |window, cx| cx.new(|cx| DiffWidget::new(Value::Null, window, cx)));
    rig.resize(1000., 700.);
    pump(rig.cx, |cx| diff.read_with(cx, |d, _| d.log().len() == 40 && !d.diff_rows().is_empty()).unwrap());
    diff.update(rig.cx, |d, cx| {
        d.history_open = matches!(look, Look::History | Look::Error);
        if matches!(look, Look::Error) {
            d.error = Some("The daemon could not read the history of this project. ".repeat(12));
        }
        if matches!(look, Look::Nothing) {
            d.search.update(cx, |input, cx| input.set_text("no such commit", cx));
        }
        if matches!(look, Look::Branch) {
            d.set_branch(Some(BRANCH.into()), cx);
        }
        cx.notify();
    })
    .unwrap();
    pump(rig.cx, |cx| diff.read_with(cx, |d, _| d.log().len() == 40).unwrap());
    a11y_on(rig.cx);
    rig.resize(1001., 700.);
    rig.resize(1000., 700.);
    (rig, diff)
}

/// The parts that are drawn, top to bottom.
fn parts(rig: &mut Rig, diff: Option<&WeakEntity<DiffWidget>>) -> Vec<Region> {
    let mut parts = rig.regions(&["diff-search", MERGE_SELECTOR, "diff-error", "diff-current", "diff-empty"]);
    if let Some(diff) = diff {
        let (list, name) = diff
            .read_with(rig.cx, |d, _| if d.history_open { (d.log_list.clone(), "the history") } else { (d.diff_list.clone(), "the lines") })
            .unwrap();
        if rig.region("diff-empty").is_none() {
            parts.push(Region { name: name.into(), bounds: list.viewport_bounds() });
        }
    }
    parts
}

#[gpui::test]
fn the_parts_of_the_diff_stay_apart_and_in_the_pane_at_every_size(cx: &mut TestAppContext) {
    let _stage = project(cx);
    let mut found = Findings::default();
    for zoom in [0, 4] {
        cx.set_global(mlc_ui_theme::Theme::desktop(zoom, false));
        for look in LOOKS {
            let (mut rig, diff) = mount(cx, look);
            for (w, h) in sizes(&WIDTHS, &HEIGHTS) {
                rig.resize(w, h);
                let case = format!("{look:?} zoom {zoom} {w}x{h}");
                let root = rig.region("inspector").expect("the inspector is drawn");
                let parts = parts(&mut rig, Some(&diff));
                found.stacked(&case, &parts);
                for part in &parts {
                    found.inside(&case, part, &root);
                }
                let controls = controls(&mut rig);
                assert!(controls.len() >= 2, "{case}: {} controls", controls.len());
                for control in controls {
                    across(&mut found, &case, &control, &root);
                }
                let list = parts.last().unwrap();
                found.check("list", list.height() >= 40., || format!("{case}: only {:.1} px are left for {}", list.height(), list.describe()));
            }
        }
    }
    found.assert_clean("the diff, settled");
}

/// A pane that gets low drops the selected commit's row, and one that gets high shows it again: in the first frame.
#[gpui::test]
fn the_first_frame_of_a_new_height_is_already_right(cx: &mut TestAppContext) {
    let _stage = project(cx);
    let mut found = Findings::default();
    for look in LOOKS {
        for (from, to) in [((1000., 700.), (1000., 300.)), ((1000., 700.), (400., 420.)), ((1000., 300.), (1000., 700.)), ((400., 230.), (700., 500.))] {
            let settled = {
                let (mut rig, _diff) = mount(cx, look);
                rig.resize(from.0, from.1);
                rig.resize(to.0, to.1);
                parts(&mut rig, None)
            };
            let (mut rig, _) = mount(cx, look);
            rig.resize(from.0, from.1);
            rig.resize_first_frame(to.0, to.1);
            compare_frames(&format!("{look:?} {from:?} -> {to:?}"), &settled, &parts(&mut rig, None), &mut found);
        }
    }
    found.assert_clean("the diff, first frame");
}

#[gpui::test]
fn the_row_of_the_selected_commit_shows_only_in_a_pane_that_is_high_enough(cx: &mut TestAppContext) {
    let _stage = project(cx);
    let (mut rig, diff) = mount(cx, Look::Changes);
    let entity = diff.upgrade().unwrap();
    let count = std::rc::Rc::new(std::cell::Cell::new(0));
    let seen = count.clone();
    let _watch = rig.cx.update(|_, cx| cx.observe(&entity, move |_, _| seen.set(seen.get() + 1)));
    for (h, shown) in [(700., true), (459., false), (461., true), (300., false), (900., true)] {
        rig.resize(700., h);
        assert_eq!(rig.region("diff-current").is_some(), shown, "at {h}");
        assert_eq!(count.get(), 0, "a resize is no reason to draw once more");
    }
}

/// Everything the bars had is in the pane header: the body starts with the commit, and has a search field only while the
/// commits are searched.
#[gpui::test]
fn the_header_has_every_control(cx: &mut TestAppContext) {
    let _stage = project(cx);
    let (mut rig, diff) = mount(cx, Look::Changes);
    let diff = diff.upgrade().unwrap();
    let controls = |rig: &mut Rig| {
        rig.resize(999., 700.);
        rig.resize(1000., 700.);
        let controls = rig.cx.update(|_, cx| DiffWidget::controls(&diff, cx));
        assert_eq!(controls.problems(), Vec::<String>::new());
        controls
    };
    let press = |rig: &mut Rig, id: &str| {
        let run = controls(rig).run(id).unwrap_or_else(|| panic!("no `{id}`"));
        rig.cx.update(|window, cx| run(window, cx));
    };
    assert!(rig.region("diff-search").is_none(), "no bar over the changes");
    press(&mut rig, "diff-context");
    let shown = controls(&mut rig);
    assert!(shown.choice("diff-context").unwrap().chosen == Some(true) && shown.context.unwrap().ends_with("changed lines only"));
    press(&mut rig, "diff-context");
    if diff.read_with(rig.cx, |d, _| d.summary.starts.len() > 1) {
        for id in ["diff-next", "diff-prev", "diff-fold"] {
            press(&mut rig, id);
        }
        assert!(diff.read_with(rig.cx, |d, _| d.folded.len() == d.summary.starts.len()));
        press(&mut rig, "diff-fold");
    }
    for (id, open) in [("diff-history", true), ("diff-history", false), ("diff-commits", true), ("diff-changes", false)] {
        press(&mut rig, id);
        assert_eq!(controls(&mut rig).actions[0].selected, open, "{id}");
        assert_eq!(rig.region("diff-search").is_some(), open, "{id}");
    }
    assert!(controls(&mut rig).run("diff-refresh").is_some());
    diff.update(rig.cx, |d, cx| d.set_branch(Some(BRANCH.into()), cx));
    let shown = controls(&mut rig);
    assert!(shown.context.as_ref().unwrap().contains(BRANCH), "the filter is said: {:?}", shown.context);
    press(&mut rig, "diff-all-branches");
    assert_eq!(controls(&mut rig).choice("diff-all-branches").unwrap().chosen, Some(true));
}

/// The diff is read only: where a branch is read, one line names the command that merges it. Not for `main`, nor for all
/// branches together.
#[gpui::test]
fn a_branch_shows_the_command_that_merges_it(cx: &mut TestAppContext) {
    let _stage = project(cx);
    let (mut rig, diff) = mount(cx, Look::Branch);
    let copy = rig.region(merge::COPY_SELECTOR).expect("the button").bounds.center();
    rig.cx.simulate_click(copy, gpui::Modifiers::default());
    assert_eq!(rig.cx.read_from_clipboard().and_then(|c| c.text()), Some(format!("mlc merge {BRANCH}")));
    for (branch, shown) in [(Some("main"), false), (None, false), (Some(BRANCH), true)] {
        diff.update(rig.cx, |d, cx| d.set_branch(branch.map(Into::into), cx)).unwrap();
        rig.resize(999., 700.);
        rig.resize(1000., 700.);
        assert_eq!(rig.region(MERGE_SELECTOR).is_some(), shown, "{branch:?}");
    }
}
