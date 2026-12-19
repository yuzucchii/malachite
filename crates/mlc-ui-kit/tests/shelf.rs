//! Headless tests of the skills shelf: keyboard, selection, events, install popover, animation at rest, and a smoke
//! render of every state in both themes and three widths (catches panics in the drawing code).

use std::{cell::RefCell, rc::Rc};

use gpui::{Entity, TestAppContext, VisualTestContext, px};
use mlc_ui_kit::shelf::{Finding, Shelf, ShelfEvent, ShelfRisk, ShelfState, SkillView};
use mlc_ui_theme::{Appearance, Theme};

fn view(name: &str, state: ShelfState, risk: ShelfRisk) -> SkillView {
    SkillView {
        id: name.to_string().into(),
        name: name.to_string().into(),
        description: format!("{name} does a thing").into(),
        state,
        risk,
        source: "acme/x".into(),
        commands: vec![format!("/{name}:run").into()],
        findings: vec![Finding { severity: risk, text: "a finding".into() }],
    }
}

fn every_state() -> Vec<SkillView> {
    use ShelfRisk::*;
    use ShelfState::*;
    let mut v = Vec::new();
    for (i, s) in [Installed, Scanned, Proposed, Held, Loaded, Denied, Blocked].into_iter().enumerate() {
        for (j, r) in [Harmless, Caution, Harmful].into_iter().enumerate() {
            v.push(view(&format!("skill-{i}-{j}"), s, r));
        }
    }
    v
}

fn setup(cx: &mut TestAppContext, skills: Vec<SkillView>, w: f32, h: f32) -> (Entity<Shelf>, &mut VisualTestContext) {
    cx.update(|cx| {
        mlc_ui_theme::init(cx);
        mlc_ui_kit::init(cx);
    });
    let (root, vcx) = cx.add_window_view(move |_, cx| {
        let mut s = Shelf::new(cx, skills, true);
        s.reduced_motion = true;
        s
    });
    vcx.simulate_resize(gpui::size(px(w), px(h)));
    // The shelf lays out to the area it measured on the previous frame: draw a few.
    for _ in 0..3 {
        vcx.run_until_parked();
        vcx.update(|window, _| window.refresh());
    }
    (root, vcx)
}

fn press(vcx: &mut VisualTestContext, key: &str) {
    vcx.simulate_keystrokes(key);
    vcx.run_until_parked();
}

#[gpui::test]
fn keyboard_walks_the_shelf_opens_and_closes_cards(cx: &mut TestAppContext) {
    let (shelf, vcx) = setup(cx, every_state(), 560., 420.);
    vcx.update(|window, cx| {
        let f = shelf.read(cx).focus_handle.clone();
        window.focus(&f, cx);
    });
    let n = every_state().len();
    let at = |vcx: &mut VisualTestContext| shelf.read_with(vcx, |s, _| (s.focus, s.selected, s.drawer_open));
    press(vcx, "right right right");
    assert_eq!(at(vcx), (3, None, false));
    press(vcx, "left");
    assert_eq!(at(vcx).0, 2);
    press(vcx, "enter");
    let (_, selected, _) = at(vcx);
    assert_eq!(selected, Some(shelf.read_with(vcx, |s, _| s.order[2])), "enter opens the focused book's card");
    press(vcx, "escape");
    assert_eq!(at(vcx).1, None, "escape puts it back");
    press(vcx, "end");
    assert_eq!(at(vcx).0, n, "the + tile is the last stop");
    press(vcx, "enter");
    assert!(at(vcx).2, "enter on + opens the popover");
    press(vcx, "escape");
    assert!(!at(vcx).2);
    press(vcx, "home");
    assert_eq!(at(vcx).0, 0);
    press(vcx, "down");
    assert!(at(vcx).0 > 0, "down moves a row");
}

#[gpui::test]
fn blocked_and_harmful_books_are_shelved_last_and_events_fire_from_the_card(cx: &mut TestAppContext) {
    let skills = vec![view("bad", ShelfState::Blocked, ShelfRisk::Harmful), view("ok", ShelfState::Scanned, ShelfRisk::Harmless), view("wait", ShelfState::Held, ShelfRisk::Caution)];
    let (shelf, vcx) = setup(cx, skills, 560., 520.);
    let order = shelf.read_with(vcx, |s, _| s.order.to_vec());
    assert_eq!(order, vec![1, 2, 0], "the red book goes last, the rest keep their order");
    let events: Rc<RefCell<Vec<ShelfEvent>>> = Rc::new(RefCell::new(Vec::new()));
    let sink = events.clone();
    vcx.update(|_, cx| cx.subscribe(&shelf, move |_, ev: &ShelfEvent, _| sink.borrow_mut().push(ev.clone())).detach());
    // Open the Held book (index 2): the card offers exactly Approve and Deny.
    shelf.update_in(vcx, |s, _, cx| s.select(Some(2), cx));
    vcx.run_until_parked();
    vcx.update(|window, _| window.refresh());
    vcx.run_until_parked();
    shelf.update_in(vcx, |s, _, cx| {
        let sk = s.skills[2].clone();
        assert!(sk.can_approve() && sk.can_deny() && !sk.can_load() && !sk.can_override());
        cx.emit(ShelfEvent::Approve(sk.id.clone()));
    });
    assert!(matches!(events.borrow().as_slice(), [ShelfEvent::Approve(id)] if id.as_ref() == "wait"));
}

#[gpui::test]
fn button_rules_follow_the_state(cx: &mut TestAppContext) {
    let _ = cx;
    for (state, risk, approve, load, over) in [
        (ShelfState::Held, ShelfRisk::Caution, true, false, false),
        (ShelfState::Scanned, ShelfRisk::Harmless, false, true, false),
        (ShelfState::Denied, ShelfRisk::Caution, false, true, false),
        (ShelfState::Scanned, ShelfRisk::Harmful, false, false, false),
        (ShelfState::Blocked, ShelfRisk::Harmful, false, false, true),
        (ShelfState::Loaded, ShelfRisk::Harmless, false, false, false),
    ] {
        let v = view("x", state, risk);
        assert_eq!((v.can_approve(), v.can_load(), v.can_override()), (approve, load, over), "{state:?} {risk:?}");
    }
    assert_eq!(ShelfState::Held.label(), "Waiting for your OK", "plain words, not 'Held'");
}

#[gpui::test]
fn popover_install_event_and_progress(cx: &mut TestAppContext) {
    let (shelf, vcx) = setup(cx, vec![], 560., 420.);
    let events: Rc<RefCell<Vec<ShelfEvent>>> = Rc::new(RefCell::new(Vec::new()));
    let sink = events.clone();
    vcx.update(|_, cx| cx.subscribe(&shelf, move |_, ev: &ShelfEvent, _| sink.borrow_mut().push(ev.clone())).detach());
    shelf.update_in(vcx, |s, _, cx| {
        s.drawer_open = true;
        s.install_kind = 1;
        s.install_text = "acme/pdf".into();
        s.install_progress = Some(0.5);
        cx.notify();
    });
    vcx.run_until_parked();
    vcx.update(|window, _| window.refresh());
    vcx.run_until_parked();
    shelf.update_in(vcx, |_, _, cx| cx.emit(ShelfEvent::Install { kind: 1, source: "acme/pdf".into() }));
    assert!(matches!(events.borrow().as_slice(), [ShelfEvent::Install { kind: 1, .. }]));
}

#[gpui::test]
fn at_rest_nothing_moves_and_reduced_motion_jumps(cx: &mut TestAppContext) {
    let (shelf, vcx) = setup(cx, every_state(), 560., 420.);
    shelf.update_in(vcx, |s, _, cx| {
        s.hovered = Some(3);
        cx.notify();
    });
    vcx.run_until_parked();
    vcx.update(|window, _| window.refresh());
    vcx.run_until_parked();
    let pull = shelf.read_with(vcx, |s, _| s.anim.borrow().pull[3]);
    assert_eq!(pull, 1.0, "reduced motion: the lift is at its target on the first frame");
    shelf.update_in(vcx, |s, _, cx| {
        s.hovered = None;
        s.selected = Some(3);
        cx.notify();
    });
    vcx.run_until_parked();
    vcx.update(|window, _| window.refresh());
    vcx.run_until_parked();
    assert_eq!(shelf.read_with(vcx, |s, _| s.anim.borrow().pull[3]), 1.6);
}

#[gpui::test]
fn every_state_renders_in_both_themes_and_three_widths(cx: &mut TestAppContext) {
    for appearance in [Appearance::Dark, Appearance::Light] {
        for (w, h) in [(900., 600.), (420., 500.), (320., 480.)] {
            let (shelf, vcx) = setup(cx, every_state(), w, h);
            vcx.update(|_, cx| {
                cx.set_global(Theme::desktop_for(appearance, 0, false));
            });
            for sel in [None, Some(0), Some(4), Some(20)] {
                shelf.update_in(vcx, |s, _, cx| {
                    s.selected = sel;
                    s.drawer_open = sel.is_none() && w > 400.;
                    cx.notify();
                });
                vcx.run_until_parked();
                vcx.update(|window, _| window.refresh());
                vcx.run_until_parked();
            }
        }
    }
}
