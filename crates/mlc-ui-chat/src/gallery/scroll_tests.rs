//! The wheel over the gallery in the real dock (docs/specs/scroll.md): the grid, the image at 100% and its prompt, or the
//! dock, one at a time.

use gpui::{TestAppContext, VisualTestContext};
use mlc_protocol::attachment::AttachmentSource;
use mlc_ui_kit::test_scene::{pause, swipe, wheel};

use super::*;
use crate::test_stage::{Docked, assert_the_list_or_the_dock, at, bounds, channel, dock, png, pump, refresh, start};

/// The gallery in a dock of this size, with `n` images of `size` and a long prompt each.
fn open(cx: &mut TestAppContext, (width, height): (f32, f32), n: usize, size: (u32, u32)) -> Docked<'_, GalleryWidget> {
    cx.executor().allow_parking();
    let (store, stage) = start(cx);
    let (category, room) = channel(&store, &stage, cx);
    for i in 0..n {
        let source = AttachmentSource::Bytes { name: format!("image-{i}.png"), data: png(size.0 + i as u32, size.1) };
        let Ok(Response::Attachment(a)) = stage.mock.handle(Request::AddAttachment { category, source }) else { panic!("no attachment") };
        let text = format!("Prompt: {}", "a red card on a flat light background, ".repeat(20));
        stage.mock.handle(Request::PostMessage { room, text, attachments: vec![a.id] }).unwrap();
    }
    let pane = dock::<GalleryWidget>(cx, crate::GALLERY_KIND, json!({ "category": category.to_string() }), width, height);
    let gallery = pane.widget.clone();
    pump(pane.cx, |cx| gallery.read_with(cx, |g, _| g.visible().len() >= n));
    refresh(pane.cx);
    pane
}

fn position(gallery: &Entity<GalleryWidget>) -> impl Fn(&mut VisualTestContext) -> f32 + use<> {
    let gallery = gallery.clone();
    move |cx| gallery.read_with(cx, |g, _| f32::from(g.list.0.borrow().base_handle.offset().y))
}

#[gpui::test]
fn the_grid_or_the_dock(cx: &mut TestAppContext) {
    let mut pane = open(cx, (600., 240.), 16, (40, 30));
    let tile = bounds(pane.cx, "gallery-tile-0");
    let position = position(&pane.widget);
    assert_the_list_or_the_dock(&mut pane, (f32::from(tile.center().x), f32::from(tile.top()) + 20.), position);
}

#[gpui::test]
fn a_sideways_swipe_over_the_grid_pans_the_dock(cx: &mut TestAppContext) {
    let mut pane = open(cx, (260., 500.), 16, (40, 30));
    let tile = bounds(pane.cx, "gallery-tile-0");
    let position = position(&pane.widget);
    pane.cx.simulate_event(swipe(f32::from(tile.center().x), f32::from(tile.center().y), -20.));
    assert_eq!((position(pane.cx), pane.dock_scroll()), (0., (-20., 0.)));
}

/// Opens the first image at 100% and waits until it is decoded.
fn show_actual(pane: &mut Docked<GalleryWidget>, width: f32) {
    let gallery = pane.widget.clone();
    gallery.update(pane.cx, |g, cx| {
        let first = g.visible()[0].clone();
        g.show(first, cx);
        g.set_actual(true, cx);
    });
    for _ in 0..2000 {
        refresh(pane.cx);
        if pane.cx.debug_bounds(VIEWER_IMAGE_SELECTOR).is_some_and(|b| b.size.width == gpui::px(width)) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    panic!("the image was never drawn at its size");
}

/// At 100% an image larger than the pane is scrolled both ways, to each of its edges.
#[gpui::test]
fn an_image_at_full_size_scrolls_both_ways(cx: &mut TestAppContext) {
    let mut pane = open(cx, (600., 560.), 1, (900, 700));
    show_actual(&mut pane, 900.);
    let view = bounds(pane.cx, VIEWER_SELECTOR);
    let home = at(pane.cx, VIEWER_IMAGE_SELECTOR);
    let moved = |pane: &mut Docked<GalleryWidget>| {
        let now = at(pane.cx, VIEWER_IMAGE_SELECTOR);
        ((now.0 - home.0, now.1 - home.1), pane.dock_scroll())
    };
    assert!(home.0 >= f32::from(view.left()) && home.1 >= f32::from(view.top()), "it starts at its upper left corner: {home:?}");
    let (x, y) = (300., 200.);
    pane.cx.simulate_event(wheel(x, y, -30.));
    assert_eq!(moved(&mut pane), ((0., -30.), (0., 0.)));
    pane.cx.simulate_event(swipe(x, y, -40.));
    assert_eq!(moved(&mut pane), ((-40., -30.), (0., 0.)));
    pane.cx.simulate_event(swipe(x, y, -5000.));
    let right = bounds(pane.cx, VIEWER_IMAGE_SELECTOR).right();
    assert!(right <= view.right() && right > view.right() - gpui::px(60.), "its right edge comes into view: {right:?} of {view:?}");
    let sideways = moved(&mut pane).0.0;
    pane.cx.simulate_event(wheel(x, y, -5000.));
    let (image, prompt) = (bounds(pane.cx, VIEWER_IMAGE_SELECTOR), bounds(pane.cx, CAPTION_SELECTOR));
    assert!(image.bottom() < prompt.top() && image.bottom() > prompt.top() - gpui::px(60.), "and its lower edge: {image:?} over {prompt:?}");
    assert_eq!((moved(&mut pane).0.0, pane.dock_scroll()), (sideways, (0., 0.)));
}

/// In a dock that is narrower than the gallery needs: the image pans, to its edge, and then the dock.
#[gpui::test]
fn an_image_at_full_size_scrolls_before_the_dock_does(cx: &mut TestAppContext) {
    let mut pane = open(cx, (280., 560.), 1, (900, 700));
    show_actual(&mut pane, 900.);
    let image = |cx: &mut VisualTestContext| at(cx, VIEWER_IMAGE_SELECTOR).0;
    let home = image(pane.cx);
    let (x, y) = (140., at(pane.cx, VIEWER_IMAGE_SELECTOR).1 + 40.);
    pane.cx.simulate_event(swipe(x, y, -10.));
    assert_eq!((image(pane.cx) - home, pane.dock_scroll()), (-10., (0., 0.)), "the image moves, the dock does not");
    pane.cx.simulate_event(swipe(x, y, -5000.));
    pane.cx.simulate_event(swipe(x, y, -10.));
    let end = image(pane.cx) - home;
    assert_eq!(pane.dock_scroll(), (0., 0.));
    pause(pane.cx);
    pane.cx.simulate_event(swipe(x, y, -10.));
    assert_eq!((image(pane.cx) - home, pane.dock_scroll()), (end - 10., (-10., 0.)), "then the dock, with the image in it");
}

/// One that is smaller than the pane is in the middle of the stage, as when it is fitted.
#[gpui::test]
fn a_small_image_at_full_size_is_centered(cx: &mut TestAppContext) {
    let mut pane = open(cx, (600., 560.), 1, (60, 40));
    pane.widget.update(pane.cx, |g, cx| {
        let first = g.visible()[0].clone();
        g.show(first, cx);
    });
    refresh(pane.cx);
    let fitted = bounds(pane.cx, VIEWER_IMAGE_SELECTOR).center();
    show_actual(&mut pane, 60.);
    let actual = bounds(pane.cx, VIEWER_IMAGE_SELECTOR);
    let off = actual.center() - fitted;
    assert!(off.x.abs() < gpui::px(1.) && off.y.abs() < gpui::px(1.), "{actual:?} around {fitted:?}");
    pane.cx.simulate_event(wheel(300., 200., -30.));
    pane.cx.simulate_event(swipe(300., 200., -30.));
    assert_eq!(bounds(pane.cx, VIEWER_IMAGE_SELECTOR), actual, "there is nothing to scroll to");
}

/// The prompt under the image (88 px at most) scrolls alone; at its end the dock gets the wheel.
#[gpui::test]
fn a_long_prompt_scrolls_before_the_dock_does(cx: &mut TestAppContext) {
    // Lower than the gallery needs, so that the dock scrolls; the prompt is under the stage, near the bottom.
    let mut pane = open(cx, (420., 270.), 1, (60, 40));
    pane.widget.update(pane.cx, |g, cx| {
        let first = g.visible()[0].clone();
        g.show(first, cx);
    });
    refresh(pane.cx);
    let text = bounds(pane.cx, CAPTION_SELECTOR);
    assert!(text.size.height > gpui::px(100.), "the prompt is longer than its box: {text:?}");
    let (x, y) = (f32::from(text.center().x), f32::from(text.top()) + 10.);
    let home = f32::from(text.top());
    pane.cx.simulate_event(wheel(x, y, -10.));
    assert_eq!((at(pane.cx, CAPTION_SELECTOR).1 - home, pane.dock_scroll()), (-10., (0., 0.)), "the prompt moves, the dock does not");
    pane.cx.simulate_event(wheel(x, y, -5000.));
    let end = at(pane.cx, CAPTION_SELECTOR).1 - home;
    pane.cx.simulate_event(wheel(x, y, -10.));
    assert_eq!((at(pane.cx, CAPTION_SELECTOR).1 - home, pane.dock_scroll()), (end, (0., 0.)));
    pause(pane.cx);
    pane.cx.simulate_event(wheel(x, y, -5.));
    assert_eq!((at(pane.cx, CAPTION_SELECTOR).1 - home, pane.dock_scroll()), (end - 5., (0., -5.)), "then the dock, with the prompt in it");
}
