//! Capability badges drawn in a headless window: every state with its selector and a Chip's height, the compact
//! square's accessible sentence, the tooltip on hover, unknown slugs and the legend.

use std::time::Duration;

use gpui::{
    Bounds, Context, IntoElement, Modifiers, Pixels, Point, Render, TestAppContext, VisualTestContext, Window, accesskit,
    div, point, prelude::*, px, size,
};
use mlc_ui_kit::*;

const FIX: &str = "Choose an audio helper in Settings → Models";

/// One badge per state, an unknown and an empty slug, a smaller square, a Chip to compare with and the legend.
struct Board {
    compact: bool,
}

impl Render for Board {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let compact = self.compact;
        div()
            .size_full()
            .p(px(20.))
            .flex()
            .flex_col()
            .items_start()
            .gap(px(12.))
            .child(div().debug_selector(|| "chip".into()).child(Chip::new("Tools")))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(CapBadge::new("image_in", CapState::Native).compact(compact))
                    .child(CapBadge::new("web_search", CapState::Provided).tool("web_search").note("Brave Search").compact(compact))
                    .child(CapBadge::new("audio_in", CapState::Unavailable).note(FIX).compact(compact))
                    .child(CapBadge::new("video_in", CapState::Provided).compact(compact))
                    .child(CapBadge::new("", CapState::Unavailable).compact(compact))
                    .child(CapBadge::new("tools", CapState::Native).compact(true).size(px(16.))),
            )
            .child(CapLegend::new())
    }
}

fn open(cx: &mut TestAppContext, compact: bool) -> &mut VisualTestContext {
    cx.update(mlc_ui_kit::init);
    let (_view, vcx) = cx.add_window_view(move |_, _| Board { compact });
    vcx.simulate_resize(size(px(900.), px(400.)));
    vcx.run_until_parked();
    redraw(vcx);
    vcx
}

fn redraw(cx: &mut VisualTestContext) {
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

fn bounds(cx: &mut VisualTestContext, selector: &'static str) -> Bounds<Pixels> {
    cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not drawn"))
}

fn center(b: Bounds<Pixels>) -> Point<Pixels> { point(b.origin.x + b.size.width / 2., b.origin.y + b.size.height / 2.) }

fn close(a: Pixels, b: Pixels) -> bool { (f32::from(a) - f32::from(b)).abs() <= 0.5 }

const STATES: [&str; 5] = ["cap-image_in", "cap-web_search", "cap-audio_in", "cap-video_in", "cap-"];

#[gpui::test]
fn every_state_draws_with_its_selector_as_tall_as_a_chip(cx: &mut TestAppContext) {
    let cx = open(cx, false);
    let chip = bounds(cx, "chip").size.height;
    assert!(f32::from(chip) >= 18., "the chip is {chip:?} tall");
    for selector in STATES {
        let b = bounds(cx, selector);
        assert!(close(b.size.height, chip), "{selector} is {:?} tall, a chip {chip:?}", b.size.height);
        assert!(b.size.width > b.size.height * 2., "{selector} shows a glyph, a name and a word: {:?}", b.size);
    }
    // The unknown and the empty slug still say their state.
    assert!(bounds(cx, "cap-video_in").size.width > px(60.));
}

#[gpui::test]
fn compact_badges_are_chip_tall_squares(cx: &mut TestAppContext) {
    let cx = open(cx, true);
    let chip = bounds(cx, "chip").size.height;
    for selector in STATES {
        let b = bounds(cx, selector);
        assert!(close(b.size.height, chip) && close(b.size.width, chip), "{selector} is {:?}, a chip {chip:?} tall", b.size);
    }
    let small = bounds(cx, "cap-tools");
    assert!(close(small.size.width, px(16.)) && close(small.size.height, px(16.)), "size(16) gave {:?}", small.size);
}

/// Every accessibility node as (role, label, value, description).
fn a11y_nodes(cx: &mut VisualTestContext) -> Vec<(accesskit::Role, String, String, String)> {
    cx.simulate_accessibility_activation();
    redraw(cx);
    let update = cx.update(|window, _| window.last_a11y_tree_update().cloned()).expect("an accessibility tree");
    let text = |s: Option<&str>| s.unwrap_or_default().to_string();
    update.nodes.iter().map(|(_, n)| (n.role(), text(n.label()), text(n.value()), text(n.description()))).collect()
}

#[gpui::test]
fn compact_badges_carry_the_sentence_for_screen_readers(cx: &mut TestAppContext) {
    let cx = open(cx, true);
    let nodes = a11y_nodes(cx);
    let find = |label: &str| {
        nodes
            .iter()
            .find(|(role, l, _, _)| *role == accesskit::Role::Image && l == label)
            .unwrap_or_else(|| panic!("no image labelled {label:?} in {nodes:#?}"))
    };
    assert_eq!(find("Web search: provided by Malachite (web_search)").3, "Brave Search");
    assert_eq!(find("Audio: unavailable").3, FIX);
    assert_eq!(find("Images: native").3, CapState::Native.meaning());
    find("Video in: provided by Malachite");
    find("Capability: unavailable");
    find("Tools: native");
    // The glyphs (private-use characters) are not read out.
    assert!(!nodes.iter().any(|(_, l, v, _)| l.chars().chain(v.chars()).any(|c| ('\u{e000}'..='\u{f8ff}').contains(&c))));
}

#[gpui::test]
fn full_badges_read_as_one_sentence(cx: &mut TestAppContext) {
    let cx = open(cx, false);
    let nodes = a11y_nodes(cx);
    let found = nodes.iter().find(|(role, _, v, _)| *role == accesskit::Role::Label && v == "Audio: unavailable");
    assert_eq!(found.map(|n| n.3.as_str()), Some(FIX), "{nodes:#?}");
    // The legend names each state with what it means.
    for (state, meaning) in [("Native", "the model does it itself"), ("Malachite", "malachite fills the gap with a tool"), ("Unavailable", "nobody can do it")] {
        let label = format!("{state}: {meaning}");
        assert!(nodes.iter().any(|(role, l, _, _)| *role == accesskit::Role::ListItem && *l == label), "no legend item {label:?}");
    }
}

#[gpui::test]
fn hovering_a_compact_badge_shows_its_tooltip(cx: &mut TestAppContext) {
    let cx = open(cx, true);
    assert!(cx.debug_bounds("cap-tip").is_none());
    let badge = bounds(cx, "cap-audio_in");
    cx.simulate_mouse_move(center(badge), None, Modifiers::none());
    cx.executor().advance_clock(Duration::from_secs(1));
    redraw(cx);
    let tip = cx.debug_bounds("cap-tip").expect("the tooltip shows after a hover");
    // Two lines: the sentence and the fix.
    assert!(tip.size.height > badge.size.height, "the tooltip is {:?}", tip.size);
    cx.simulate_mouse_move(point(px(880.), px(380.)), None, Modifiers::none());
    cx.executor().advance_clock(Duration::from_secs(1));
    redraw(cx);
    assert!(cx.debug_bounds("cap-tip").is_none(), "the tooltip goes away when the pointer leaves");
}

#[gpui::test]
fn the_legend_shows_the_three_states(cx: &mut TestAppContext) {
    let cx = open(cx, false);
    let legend = bounds(cx, "cap-legend");
    let items: Vec<_> = ["cap-legend-native", "cap-legend-provided", "cap-legend-unavailable"].map(|s| bounds(cx, s)).into();
    for pair in items.windows(2) {
        assert!(pair[0].origin.x < pair[1].origin.x, "the legend reads left to right: {items:?}");
    }
    assert!(items.iter().all(|b| legend.contains(&b.origin)));
}

#[gpui::test]
fn badges_draw_in_the_light_theme(cx: &mut TestAppContext) {
    cx.update(|cx| {
        mlc_ui_kit::init(cx);
        cx.set_global(mlc_ui_theme::Theme::light());
    });
    let (_view, cx) = cx.add_window_view(|_, _| Board { compact: true });
    cx.run_until_parked();
    redraw(cx);
    for selector in STATES {
        bounds(cx, selector);
    }
}
