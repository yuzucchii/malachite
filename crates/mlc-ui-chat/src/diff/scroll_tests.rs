//! The wheel over the diff inspector in the real dock (docs/specs/scroll.md): its lists or the dock, one at a time.

use gpui::{TestAppContext, VisualTestContext};
use mlc_ui_kit::test_scene::{a11y_on, a11y_rect, pause, swipe, wheel};

use super::*;
use crate::test_stage::{Docked, Stage, assert_the_list_or_the_dock, dock, pump, refresh, start};

fn commit(i: u8) -> ChangesetInfo {
    ChangesetInfo {
        id: ChangesetId([i + 1; 32]),
        parents: vec![],
        author: Author::Human,
        branch: "main".into(),
        message: format!("change {i}"),
        created_ms: 1_700_000_000_000 - i as u64 * 60_000,
        files_changed: 1,
    }
}

/// A project with 40 commits, the newest of which changed 120 lines.
pub(super) fn project(cx: &mut TestAppContext) -> std::sync::Arc<Stage> { project_with(cx, |_| None).1 }

/// [`project`], where `answer` comes first.
fn project_with(
    cx: &mut TestAppContext,
    answer: impl Fn(&Request) -> Option<Result<Response, String>> + Send + Sync + 'static,
) -> (Entity<AppStore>, std::sync::Arc<Stage>) {
    let (store, stage) = start(cx);
    stage.answer(answer);
    stage.answer(|request| match request {
        Request::Log { .. } => Some(Ok(Response::Log((0..40).map(commit).collect()))),
        Request::Diff { .. } => {
            let lines: String = (0..60).map(|i| format!("-old {i}\n+new {i}\n")).collect();
            let change = FileChange { path: "src/lib.rs".into(), kind: FileChangeKind::Modified, diff: Some(format!("@@ -1,60 +1,60 @@\n{lines}")) };
            Some(Ok(Response::Diff(vec![change])))
        }
        _ => None,
    });
    (store, stage)
}

/// The inspector in a dock of this size, on [`project`].
pub(super) fn open(cx: &mut TestAppContext, width: f32, height: f32) -> Docked<'_, DiffWidget> {
    project(cx);
    inspect(cx, width, height)
}

fn inspect(cx: &mut TestAppContext, width: f32, height: f32) -> Docked<'_, DiffWidget> {
    let pane = dock::<DiffWidget>(cx, crate::DIFF_KIND, Value::Null, width, height);
    let diff = pane.widget.clone();
    pump(pane.cx, |cx| diff.read_with(cx, |d, _| d.log().len() == 40 && !d.diff_rows().is_empty()));
    refresh(pane.cx);
    pane
}

/// A point in the part of `list` that the window shows, and the reader of its position.
fn over(list: &ListState, height: f32) -> ((f32, f32), impl Fn(&mut VisualTestContext) -> f32 + use<>) {
    let view = list.viewport_bounds();
    let (top, bottom) = (f32::from(view.top()), f32::from(view.bottom()).min(height));
    assert!(bottom - top > 10., "the list is in view: {view:?}");
    let list = list.clone();
    ((f32::from(view.center().x), (top + bottom) / 2.), move |_| f32::from(list.scroll_px_offset_for_scrollbar().y))
}

#[gpui::test]
fn the_changed_lines_or_the_dock(cx: &mut TestAppContext) {
    let mut pane = open(cx, 700., 220.);
    let list = pane.widget.read_with(pane.cx, |d, _| d.diff_list.clone());
    let (at, position) = over(&list, 220.);
    assert_the_list_or_the_dock(&mut pane, at, position);
}

#[gpui::test]
fn the_history_or_the_dock(cx: &mut TestAppContext) {
    let mut pane = open(cx, 700., 230.);
    pane.widget.update(pane.cx, |d, cx| {
        d.history_open = true;
        cx.notify();
    });
    refresh(pane.cx);
    let list = pane.widget.read_with(pane.cx, |d, _| d.log_list.clone());
    let (at, position) = over(&list, 230.);
    assert_the_list_or_the_dock(&mut pane, at, position);
}

/// A swipe to the side over the lines is the dock's.
#[gpui::test]
fn a_sideways_swipe_over_the_changed_lines_pans_the_dock(cx: &mut TestAppContext) {
    let mut pane = open(cx, 300., 500.);
    let list = pane.widget.read_with(pane.cx, |d, _| d.diff_list.clone());
    let ((x, y), position) = over(&list, 500.);
    pane.cx.simulate_event(swipe(x, y, -20.));
    assert_eq!((position(pane.cx), pane.dock_scroll()), (0., (-20., 0.)));
}

/// An error over the history is a strip of its own (66 px at most): a long one is read by scrolling it, and only then does
/// the dock get the wheel.
#[gpui::test]
fn a_long_error_scrolls_before_the_dock_does(cx: &mut TestAppContext) {
    let mut pane = open(cx, 420., 220.);
    pane.widget.update(pane.cx, |d, cx| {
        d.error = Some("The daemon could not read the history of this project. ".repeat(12));
        cx.notify();
    });
    refresh(pane.cx);
    let list = pane.widget.read_with(pane.cx, |d, _| d.diff_list.clone());
    // The strip is right under the toolbar, which ends with the History button.
    a11y_on(pane.cx);
    let (_, _, _, toolbar) = a11y_rect(pane.cx, None, "History").expect("the toolbar");
    let (x, y) = (200., toolbar + 30.);
    let mut flicks = 0;
    while pane.dock_scroll() == (0., 0.) {
        assert!(flicks < 100, "the dock never got the wheel");
        pause(pane.cx);
        pane.cx.simulate_event(wheel(x, y, -10.));
        flicks += 1;
    }
    assert!(flicks > 5, "the strip took the first flicks ({flicks})");
    assert_eq!((pane.dock_scroll(), f32::from(list.scroll_px_offset_for_scrollbar().y)), ((0., -10.), 0.));
}

/// Nothing found, in a pane too low for the notice: its button is scrolled to, and only then does the dock get the wheel.
#[gpui::test]
fn the_notice_of_an_empty_history_scrolls_before_the_dock_does(cx: &mut TestAppContext) {
    let mut pane = open(cx, 420., 220.);
    let search = pane.widget.read_with(pane.cx, |d, _| d.search.clone());
    search.update(pane.cx, |input, cx| input.set_text("no such commit", cx));
    pane.cx.run_until_parked();
    assert!(pane.widget.read_with(pane.cx, |d, _| d.history_open && d.matching.is_empty()));
    a11y_on(pane.cx);
    let button = |cx: &mut VisualTestContext| a11y_rect(cx, None, "Clear search").expect("the notice has a button").1;
    let home = button(pane.cx);
    assert!(home > 220., "the button is below the window ({home})");
    // The last lines of the window: what is under the toolbar, the search and the branches is the notice.
    let (x, y) = (200., 212.);
    pane.cx.simulate_event(wheel(x, y, -10.));
    assert_eq!((button(pane.cx) - home, pane.dock_scroll()), (-10., (0., 0.)), "the notice moves, the dock does not");
    pane.cx.simulate_event(wheel(x, y, -5000.));
    pane.cx.simulate_event(wheel(x, y, -10.));
    let end = button(pane.cx);
    assert_eq!(pane.dock_scroll(), (0., 0.), "to its end, alone");
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, -10.));
    assert_eq!((button(pane.cx), pane.dock_scroll()), (end - 10., (0., -10.)), "then the dock, with the notice in it");
}

/// Stepping through the commits with the keys keeps the selected one in view.
#[gpui::test]
fn the_arrow_keys_scroll_the_selected_commit_into_view(cx: &mut TestAppContext) {
    let pane = open(cx, 700., 600.);
    let diff = pane.widget.clone();
    pane.cx.update(|window, cx| diff.update(cx, |d, cx| window.focus(&d.search.focus_handle(cx), cx)));
    pane.cx.simulate_keystrokes("enter");
    refresh(pane.cx);
    let list = diff.read_with(pane.cx, |d, _| d.log_list.clone());
    let shown = |ix: usize| {
        let (row, view) = (list.bounds_for_item(ix), list.viewport_bounds());
        row.is_some_and(|row| row.top() >= view.top() - px(1.) && row.bottom() <= view.bottom() + px(1.))
    };
    assert!(shown(0) && !shown(15));
    for _ in 0..3 {
        pane.cx.simulate_keystrokes("pagedown");
    }
    refresh(pane.cx);
    assert!(diff.read_with(pane.cx, |d, _| d.selected_changeset() == Some(d.log()[15].id)));
    assert!(shown(15), "fifteen down: the commit is in view");
}

/// Somebody commits while the history is read: the new commits come in above, what is in view stays, the branch list that
/// is open stays open, and the selected commit (out of view) stays selected. At its top the history shows what is new.
#[gpui::test]
fn a_commit_does_not_move_the_history_or_close_the_branches(cx: &mut TestAppContext) {
    let newer = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
    let count = newer.clone();
    let (store, stage) = project_with(cx, move |request| match request {
        Request::Log { .. } => {
            let newer = count.load(std::sync::atomic::Ordering::SeqCst);
            Some(Ok(Response::Log((0..newer).rev().map(|i| commit(100 + i)).chain((0..40).map(commit)).collect())))
        }
        Request::Branches { .. } => {
            let newer = count.load(std::sync::atomic::Ordering::SeqCst);
            let names = std::iter::once("main".to_string()).chain((0..20 + newer).map(|i| format!("agent/{i:02}")));
            Some(Ok(Response::Branches(names.map(|name| BranchInfo { name, head: commit(0).id, owner: None }).collect())))
        }
        _ => None,
    });
    let category = store.read_with(cx, |s, _| s.categories.first().unwrap().id);
    let pane = inspect(cx, 700., 600.);
    let diff = pane.widget.clone();
    diff.update(pane.cx, |d, cx| {
        d.set_pinned_category(Some(category), cx);
        d.history_open = true;
        cx.notify();
    });
    pump(pane.cx, |cx| diff.read_with(cx, |d, _| d.log().len() == 40 && d.branches().len() == 21));
    refresh(pane.cx);
    let list = diff.read_with(pane.cx, |d, _| d.log_list.clone());
    let selected = diff.read_with(pane.cx, |d, _| d.selected_changeset());
    let land = |cx: &mut VisualTestContext, n: u8| {
        newer.store(n, std::sync::atomic::Ordering::SeqCst);
        stage.mock.emit(Event::Committed { category, changeset: commit(100 + n - 1) });
        pump(cx, |cx| diff.read_with(cx, |d, _| d.log().len() == 40 + n as usize && d.branches().len() == 21 + n as usize));
        refresh(cx);
    };
    let seen = |cx: &mut VisualTestContext| {
        let top = list.logical_scroll_top();
        (diff.read_with(cx, |d, _| d.log()[top.item_ix].id), top.offset_in_item)
    };
    land(pane.cx, 1);
    assert_eq!(seen(pane.cx), (commit(100).id, px(0.)), "at the top the new commit shows");

    let ((x, y), _) = over(&list, 600.);
    for _ in 0..4 {
        pane.cx.simulate_event(wheel(x, y, -200.));
        refresh(pane.cx);
    }
    let reading = seen(pane.cx);
    assert!(list.logical_scroll_top().item_ix > 5);
    let branches = diff.read_with(pane.cx, |d, _| d.branch_select.clone());
    a11y_on(pane.cx);
    let open = |cx: &mut VisualTestContext| a11y_rect(cx, Some(gpui::Role::ListBox), "Select").is_some();
    pane.cx.update(|window, cx| window.focus(&branches.focus_handle(cx), cx));
    pane.cx.simulate_keystrokes("down");
    refresh(pane.cx);
    assert!(open(pane.cx), "the branches are listed");
    land(pane.cx, 3);
    assert_eq!(seen(pane.cx), reading, "what was in view is in view");
    assert!(open(pane.cx), "and the branches are still listed");
    assert_eq!(diff.read_with(pane.cx, |d, _| d.selected_changeset()), selected);
}
