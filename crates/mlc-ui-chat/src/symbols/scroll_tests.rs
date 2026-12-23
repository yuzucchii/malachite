//! The wheel over the symbol search in the real dock (docs/specs/scroll.md): its lists or the dock, one at a time.

use gpui::{TestAppContext, VisualTestContext};
use mlc_ui_kit::test_scene::{a11y_on, a11y_rect, pause, swipe, wheel};

use super::*;
use crate::test_stage::{Docked, assert_the_list_or_the_dock, at, bounds, click, dock, refresh, start};

/// An index with 40 functions whose signatures have many lines, found with "parse".
pub(super) fn index(cx: &mut TestAppContext) {
    let (_, stage) = start(cx);
    stage.answer(|request| match request {
        Request::SearchSymbols { query, .. } if query == "parse" => {
            let hit = |i: u32| SymbolHit {
                name: format!("parse_{i}"),
                kind: SymbolKind::Function,
                path: format!("src/file_{i}.rs"),
                line: i,
                signature: format!("fn parse_{i}(\n{})", (0..12).map(|a| format!("    argument_{a}: u32,\n")).collect::<String>()),
                scope: None,
                score: 100 - i,
            };
            Some(Ok(Response::Symbols((0..40).map(hit).collect())))
        }
        Request::SearchSymbols { .. } => Some(Ok(Response::Symbols(vec![]))),
        _ => None,
    });
}

/// Searches for `query` and waits for the answer; no symbol is open afterwards.
pub(super) fn search_for(symbols: &gpui::WeakEntity<SymbolSearchWidget>, cx: &mut VisualTestContext, query: &str) {
    symbols.update(cx, |s, cx| s.set_query(query, cx)).unwrap();
    // The search waits for a pause in the typing.
    for _ in 0..200 {
        cx.executor().advance_clock(Duration::from_millis(50));
        cx.run_until_parked();
        if symbols.read_with(cx, |s, _| s.shown_query == query && !s.loading).unwrap() {
            break;
        }
    }
    assert_eq!(symbols.read_with(cx, |s, _| s.shown_query.clone()).unwrap(), query);
    symbols
        .update(cx, |s, cx| {
            s.details_open = false;
            cx.notify();
        })
        .unwrap();
    refresh(cx);
}

/// The search in a dock of this size, on [`index`].
fn open<'a>(cx: &'a mut TestAppContext, width: f32, height: f32, query: &str) -> Docked<'a, SymbolSearchWidget> {
    index(cx);
    let pane = dock::<SymbolSearchWidget>(cx, crate::SYMBOLS_KIND, Value::Null, width, height);
    search_for(&pane.widget.downgrade(), pane.cx, query);
    pane
}

fn position(symbols: &Entity<SymbolSearchWidget>) -> impl Fn(&mut VisualTestContext) -> f32 + use<> {
    let symbols = symbols.clone();
    move |cx| symbols.read_with(cx, |s, _| f32::from(s.list.0.borrow().base_handle.offset().y))
}

#[gpui::test]
fn the_results_or_the_dock(cx: &mut TestAppContext) {
    let mut pane = open(cx, 600., 190., "parse");
    let first = bounds(pane.cx, "symbol-hit-0");
    let over = (f32::from(first.center().x), f32::from(first.top()) + 10.);
    let position = position(&pane.widget);
    assert_the_list_or_the_dock(&mut pane, over, position);
}

/// GPUI would scroll the results down for a swipe to the side. It is the dock's.
#[gpui::test]
fn a_sideways_swipe_over_the_results_pans_the_dock(cx: &mut TestAppContext) {
    let mut pane = open(cx, 250., 500., "parse");
    let first = bounds(pane.cx, "symbol-hit-0");
    let position = position(&pane.widget);
    pane.cx.simulate_event(swipe(100., f32::from(first.center().y), -20.));
    assert_eq!((position(pane.cx), pane.dock_scroll()), (0., (-20., 0.)));
}

/// The definition of the selected symbol, beside its list: five lines of it show, the rest is scrolled to, and the
/// results stay where they are.
#[gpui::test]
fn the_definition_scrolls_alone(cx: &mut TestAppContext) {
    let mut pane = open(cx, 600., 700., "parse");
    click(pane.cx, "symbol-hit-1");
    refresh(pane.cx);
    a11y_on(pane.cx);
    // The row with the file is under the signature, out of view at first.
    let file = |cx: &mut VisualTestContext| a11y_rect(cx, None, "Copy file and line").map(|r| r.1);
    let (back, row) = (a11y_rect(pane.cx, None, "Copy signature").expect("the head of the definition"), at(pane.cx, "symbol-hit-1"));
    let (x, y) = (100., back.3 + 40.);
    pane.cx.simulate_event(swipe(x, y, -5000.));
    assert_eq!(file(pane.cx).filter(|y| *y < 700.), None, "a swipe to the side does not scroll it down");
    pane.cx.simulate_event(wheel(x, y, -60.));
    let results = position(&pane.widget);
    let before = file(pane.cx);
    pane.cx.simulate_event(wheel(x, y, -20.));
    if let (Some(before), Some(after)) = (before, file(pane.cx)) {
        assert_eq!(after - before, -20.);
    }
    pane.cx.simulate_event(wheel(x, y, -5000.));
    let end = file(pane.cx).expect("the file's row is in view at the end");
    assert!(end > back.3 && end < 700.);
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, -30.));
    assert_eq!((file(pane.cx), results(pane.cx), at(pane.cx, "symbol-hit-1"), pane.dock_scroll()), (Some(end), 0., row, (0., 0.)));
}

/// Nothing found, in a pane a little too low for the notice and its button: it scrolls, and only then does the dock.
#[gpui::test]
fn the_notice_of_an_empty_search_scrolls_before_the_dock_does(cx: &mut TestAppContext) {
    let mut pane = open(cx, 420., 160., "absent");
    a11y_on(pane.cx);
    let button = |cx: &mut VisualTestContext| a11y_rect(cx, None, "Clear search").expect("the notice has a button").1;
    let home = button(pane.cx);
    pane.cx.simulate_event(wheel(200., 152., -100.));
    pane.cx.simulate_event(wheel(200., 152., -10.));
    let end = button(pane.cx);
    assert!(end < home, "the notice moves");
    assert_eq!(pane.dock_scroll(), (0., 0.), "and takes the flick, the dock does not move");
    pause(pane.cx);
    pane.cx.simulate_event(wheel(200., 152., -10.));
    assert_eq!((button(pane.cx), pane.dock_scroll()), (end - 10., (0., -10.)), "then the dock, with the notice in it");
}

/// Stepping through the results with the keys keeps the selected one in view.
#[gpui::test]
fn the_arrow_keys_scroll_the_selected_result_into_view(cx: &mut TestAppContext) {
    let pane = open(cx, 600., 500., "parse");
    let symbols = pane.widget.clone();
    pane.cx.update(|window, cx| {
        let input = symbols.read(cx).input.read(cx).focus_handle(cx);
        window.focus(&input, cx)
    });
    assert!(pane.cx.debug_bounds("symbol-hit-14").is_none());
    for _ in 0..14 {
        pane.cx.simulate_keystrokes("down");
    }
    refresh(pane.cx);
    assert_eq!(symbols.read_with(pane.cx, |s, _| s.selected), Some(14));
    let (row, first) = (bounds(pane.cx, "symbol-hit-14"), symbols.read_with(pane.cx, |s, _| s.list.0.borrow().base_handle.bounds()));
    assert!(row.top() >= first.top() && row.bottom() <= first.bottom(), "{row:?} in {first:?}");
}
