//! The layout of the symbol search at every pane size: its parts stay in order, apart and inside the pane, in the FIRST frame
//! drawn at a new size as well as once the frames have settled.

use gpui::{TestAppContext, WeakEntity};
use mlc_ui_kit::sweep::{Findings, Region, Rig, mount_pane, sizes};
use mlc_ui_kit::test_scene::a11y_on;

use super::scroll_tests::{index, search_for};
use super::*;
use crate::test_stage::{across, compare_frames, controls, refresh};

const WIDTHS: [f32; 7] = [1400., 1000., 700., 500., 400., 336., 320.];
const HEIGHTS: [f32; 9] = [900., 700., 500., 470., 450., 400., 300., 230., 200.];

/// What the search shows besides its results.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Look {
    Results,
    /// The definition of the selected symbol.
    Details,
    /// The same with one file kept.
    File,
    /// A search that finds nothing.
    Nothing,
}

const LOOKS: [Look; 4] = [Look::Results, Look::Details, Look::File, Look::Nothing];

/// The search on the staged index, in a pane of 1000 by 700.
fn mount(cx: &mut TestAppContext, look: Look) -> (Rig<'_>, WeakEntity<SymbolSearchWidget>) {
    let (mut rig, symbols) = mount_pane(cx, true, |window, cx| cx.new(|cx| SymbolSearchWidget::new(Value::Null, window, cx)));
    rig.resize(1000., 700.);
    search_for(&symbols, rig.cx, if look == Look::Nothing { "absent" } else { "parse" });
    a11y_on(rig.cx);
    rig.resize(1001., 700.);
    rig.resize(1000., 700.);
    show(&mut rig, &symbols, look);
    (rig, symbols)
}

fn show(rig: &mut Rig, symbols: &WeakEntity<SymbolSearchWidget>, look: Look) {
    symbols
        .update(rig.cx, |s, cx| {
            s.details_open = matches!(look, Look::Details | Look::File);
            if look == Look::File {
                s.file = Some("src/file_0.rs".into());
            }
            cx.notify();
        })
        .unwrap();
    refresh(rig.cx);
}

/// The parts that are drawn, top to bottom.
fn parts(rig: &mut Rig) -> Vec<Region> { rig.regions(&["sym-search", "sym-body", "sym-details"]) }

#[gpui::test]
fn the_parts_of_the_symbols_stay_apart_and_in_the_pane_at_every_size(cx: &mut TestAppContext) {
    index(cx);
    let mut found = Findings::default();
    for zoom in [0, 4] {
        cx.set_global(mlc_ui_theme::Theme::desktop(zoom, false));
        for look in LOOKS {
            let (mut rig, symbols) = mount(cx, look);
            for (w, h) in sizes(&WIDTHS, &HEIGHTS) {
                rig.resize(w, h);
                // Opened again where the pane got low (it closes then, so that the list is in view).
                show(&mut rig, &symbols, look);
                let case = format!("{look:?} zoom {zoom} {w}x{h}");
                let root = rig.region("inspector").expect("the inspector is drawn");
                let parts = parts(&mut rig);
                found.stacked(&case, &parts);
                for part in &parts {
                    found.inside(&case, part, &root);
                }
                let controls = controls(&mut rig);
                assert!(controls.len() >= 3, "{case}: {} controls", controls.len());
                for control in controls {
                    across(&mut found, &case, &control, &root);
                }
                if let Some(body) = rig.region("sym-body") {
                    found.check("list", body.height() >= 40., || format!("{case}: only {:.1} px are left for {}", body.height(), body.describe()));
                }
                if let (Some(details), Some(text)) = (rig.region("sym-details"), rig.region("sym-definition")) {
                    found.inside(&case, &text, &details);
                }
            }
        }
    }
    found.assert_clean("the symbols, settled");
}

/// A pane that gets low closes the definition, which would take the place of the list: in the
/// first frame.
#[gpui::test]
fn the_first_frame_of_a_new_height_is_already_right(cx: &mut TestAppContext) {
    index(cx);
    let mut found = Findings::default();
    for look in LOOKS {
        for (from, to) in [((1000., 700.), (1000., 300.)), ((1000., 700.), (400., 420.)), ((1000., 300.), (1000., 700.)), ((400., 230.), (700., 500.))] {
            let settled = {
                let (mut rig, _symbols) = mount(cx, look);
                rig.resize(from.0, from.1);
                rig.resize(to.0, to.1);
                parts(&mut rig)
            };
            let (mut rig, _) = mount(cx, look);
            rig.resize(from.0, from.1);
            rig.resize_first_frame(to.0, to.1);
            compare_frames(&format!("{look:?} {from:?} -> {to:?}"), &settled, &parts(&mut rig), &mut found);
        }
    }
    found.assert_clean("the symbols, first frame");
}

#[gpui::test]
fn a_pane_that_gets_low_shows_the_list_and_not_the_definition(cx: &mut TestAppContext) {
    index(cx);
    let (mut rig, symbols) = mount(cx, Look::Details);
    assert_eq!(parts(&mut rig).len(), 3, "the search, the list and the definition under it");
    let entity = symbols.upgrade().unwrap();
    let count = std::rc::Rc::new(std::cell::Cell::new(0));
    let seen = count.clone();
    let _watch = rig.cx.update(|_, cx| cx.observe(&entity, move |_, _| seen.set(seen.get() + 1)));
    rig.resize(700., 300.);
    assert!(!symbols.read_with(rig.cx, |s, _| s.details_open()).unwrap());
    assert_eq!(parts(&mut rig).len(), 2, "the search and the list");
    // Opened there, it takes the place of the list; the keys and the pointer find it.
    symbols
        .update(rig.cx, |s, cx| {
            s.details_open = true;
            cx.notify();
        })
        .unwrap();
    refresh(rig.cx);
    assert!(rig.region("sym-body").is_none() && rig.region("sym-details").is_some());
    count.set(0);
    rig.resize(700., 320.);
    assert!(rig.region("sym-details").is_some(), "a resize that stays low leaves it open");
    rig.resize(700., 700.);
    assert_eq!(count.get(), 0, "a resize is no reason to draw once more");
}

/// The kinds, the file and the order are in the menu of the pane header, which says what is left out.
#[gpui::test]
fn the_header_has_every_control(cx: &mut TestAppContext) {
    index(cx);
    let (mut rig, symbols) = mount(cx, Look::Results);
    let symbols = symbols.upgrade().unwrap();
    let controls = |rig: &mut Rig| {
        refresh(rig.cx);
        let controls = rig.cx.update(|_, cx| SymbolSearchWidget::controls(&symbols, cx));
        assert_eq!(controls.problems(), Vec::<String>::new());
        controls
    };
    let press = |rig: &mut Rig, id: &str| {
        let run = controls(rig).run(id).unwrap_or_else(|| panic!("no `{id}`"));
        rig.cx.update(|window, cx| run(window, cx));
    };
    for (id, label) in &FILTERS[1..] {
        press(&mut rig, &format!("sym-kind:{id}"));
        let shown = controls(&mut rig);
        assert!(shown.context.as_ref().unwrap().contains(label), "{:?}", shown.context);
    }
    press(&mut rig, "sym-kind:all");
    for (id, _) in ORDERS.iter().rev() {
        press(&mut rig, &format!("sym-order:{id}"));
        assert_eq!(symbols.read_with(rig.cx, |s, _| s.order), *id);
    }
    let file = symbols.read_with(rig.cx, |s, _| s.selected_hit().unwrap().path.clone());
    for kept in [Some(file.as_str()), None] {
        press(&mut rig, "sym-file");
        assert_eq!(symbols.read_with(rig.cx, |s, _| s.file().map(str::to_owned)).as_deref(), kept);
        assert_eq!(controls(&mut rig).context.unwrap().contains(file_parts(&file).0), kept.is_some());
    }
    press(&mut rig, "sym-refresh");
}
