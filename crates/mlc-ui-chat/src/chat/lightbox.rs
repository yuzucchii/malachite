//! The full-window image viewer (package U1, docs/specs/skills.md section 15.4).
//!
//! Clicking an image (or "View") opens it over the whole window: a dark scrim, the image fitted, a bar with the
//! name, position in the room's images, size, type and zoom, and buttons. Scroll or pinch zooms about the
//! pointer, a drag pans, `0` fits, `1` shows actual size, `+` / `-` zoom, left and right step through the
//! images of the room (also the arrow buttons), `Esc` or a click outside the image closes. The thumbnail shows at
//! once; the full image is decoded in the background and replaces it.
//!
//! The viewer is drawn by [`ChatWidget::render_lightbox`] as a `deferred` window-anchored overlay, the way the
//! composer's popovers are, and owns the keyboard while it is open.

use std::sync::Arc;

use gpui::{
    Anchor, AnchoredPositionMode, AnyElement, App, Context, FocusHandle, Focusable, ImageSource, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ObjectFit, PinchEvent, Pixels, RenderImage, ScrollEvent, Window, anchored, deferred, div, hsla, img,
    point, prelude::*, px,
};
use mlc_protocol::attachment::{Attachment, AttachmentId, human_size};
use mlc_protocol::media::MediaClass;
use mlc_protocol::*;
use mlc_ui_kit::{Button, ButtonSize, Checkerboard, IconButton, Label, Spinner, icons};
use mlc_ui_state::agentic::error_text;
use mlc_ui_theme::ActiveTheme;

use super::ChatWidget;
use super::attachments::{FileState, decode_image};
use super::media::{self, THUMB_MAX_SIDE};
use crate::attachment as view;

/// Debug selectors of the viewer.
pub const LIGHTBOX_SELECTOR: &str = "lightbox";
pub const LIGHTBOX_IMAGE_SELECTOR: &str = "lightbox-image";
/// The checkerboard behind the picture (drawn when the image has transparent pixels, so they show).
pub const LIGHTBOX_CHECKER_SELECTOR: &str = "lightbox-checker";

/// Height of the top bar and of the hint line (logical px).
const BAR_H: f32 = 52.;
const HINT_H: f32 = 30.;
/// Zoom limits relative to the fitted size.
pub const ZOOM_MIN: f32 = 0.2;
pub const ZOOM_MAX: f32 = 24.;
/// A press that moves less than this is a click.
const CLICK_SLOP: f32 = 4.;

/// Drag state of a pan.
#[derive(Clone, Copy, Debug)]
struct Drag {
    from: (f32, f32),
    pan0: (f32, f32),
    moved: bool,
}

/// An open viewer.
pub(super) struct Lightbox {
    items: Vec<Attachment>,
    index: usize,
    focus: FocusHandle,
    /// Relative to the fitted size (1.0 = fit).
    zoom: f32,
    pan: (f32, f32),
    /// The full-size decode of the current image: (id, image, pixel size).
    full: Option<(AttachmentId, Arc<RenderImage>, (u32, u32))>,
    full_error: Option<String>,
    /// Decodes of earlier images that finish late are ignored.
    token: u64,
    drag: Option<Drag>,
}

impl Lightbox {
    /// Release the full-size image.
    pub(super) fn release(mut self, cx: &mut App) {
        if let Some((_, image, _)) = self.full.take() {
            cx.drop_image(image, None);
        }
    }

    fn current(&self) -> &Attachment { &self.items[self.index] }
}

// ───────────────────────────── the maths (pure) ─────────────────────────────

/// The scale (screen px per image px) at which an image of `natural` px fits `area` with a small margin, never
/// above 1.0 (small images stay small).
pub fn fit_scale(natural: (f32, f32), area: (f32, f32)) -> f32 {
    if natural.0 <= 0. || natural.1 <= 0. || area.0 <= 0. || area.1 <= 0. {
        return 1.;
    }
    ((area.0 * 0.94) / natural.0).min((area.1 * 0.94) / natural.1).min(1.)
}

/// `pan` kept so that at least 48 px of the image stay in the area.
pub fn clamp_pan(pan: (f32, f32), shown: (f32, f32), area: (f32, f32)) -> (f32, f32) {
    let lim = |shown: f32, area: f32| ((shown + area) / 2. - 48.).max(0.);
    (pan.0.clamp(-lim(shown.0, area.0), lim(shown.0, area.0)), pan.1.clamp(-lim(shown.1, area.1), lim(shown.1, area.1)))
}

/// The pan that keeps the image point under `cursor` (relative to the area's center) fixed when the zoom goes
/// from `old` to `new`.
pub fn zoom_about(old: f32, new: f32, pan: (f32, f32), cursor: (f32, f32)) -> (f32, f32) {
    let k = if old > 0. { new / old } else { 1. };
    (cursor.0 - (cursor.0 - pan.0) * k, cursor.1 - (cursor.1 - pan.1) * k)
}

/// The index after stepping `delta` from `index` among `len` images (clamped; no wrap).
pub fn step_index(index: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    (index as isize + delta).clamp(0, len as isize - 1) as usize
}

// ───────────────────────────── behaviour ─────────────────────────────

impl ChatWidget {
    /// The images of the room shown, in order, each once.
    fn room_images(&self, cx: &App) -> Vec<Attachment> {
        let Some(room) = self.room else { return Vec::new() };
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for m in self.store.read(cx).messages(room) {
            for p in &m.parts {
                if let Part::Attachment { attachment } = p
                    && view::media_class(attachment) == MediaClass::Image
                    && seen.insert(attachment.id.clone())
                {
                    out.push(attachment.clone());
                }
            }
        }
        out
    }

    /// Open the viewer on `a`.
    pub fn open_lightbox(&mut self, a: Attachment, window: &mut Window, cx: &mut Context<Self>) {
        let mut items = self.room_images(cx);
        let index = match items.iter().position(|i| i.id == a.id) {
            Some(i) => i,
            None => {
                items.push(a);
                items.len() - 1
            }
        };
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        if let Some(old) = self.attachments.lightbox.take() {
            old.release(cx);
        }
        self.attachments.lightbox = Some(Lightbox { items, index, focus, zoom: 1., pan: (0., 0.), full: None, full_error: None, token: 0, drag: None });
        self.decode_full(cx);
        cx.notify();
    }

    /// Close the viewer and give the keyboard back to the composer.
    pub fn close_lightbox(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(lb) = self.attachments.lightbox.take() {
            lb.release(cx);
            window.focus(&self.composer.focus_handle(cx), cx);
            cx.notify();
        }
    }

    /// The viewer's state: (index, images in the room, zoom).
    pub fn lightbox_state(&self) -> Option<(usize, usize, f32)> {
        self.attachments.lightbox.as_ref().map(|l| (l.index, l.items.len(), l.zoom))
    }

    /// Pixel size of the full-size decode of the current image, once it is there.
    pub fn lightbox_full_size(&self) -> Option<(u32, u32)> {
        let lb = self.attachments.lightbox.as_ref()?;
        lb.full.as_ref().filter(|(id, _, _)| *id == lb.current().id).map(|(_, _, d)| *d)
    }

    /// Step to the previous (-1) or next (+1) image of the room.
    pub fn lightbox_step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(lb) = self.attachments.lightbox.as_mut() else { return };
        let next = step_index(lb.index, delta, lb.items.len());
        if next == lb.index {
            return;
        }
        lb.index = next;
        lb.zoom = 1.;
        lb.pan = (0., 0.);
        lb.drag = None;
        if let Some((_, image, _)) = lb.full.take() {
            cx.drop_image(image, None);
        }
        lb.full_error = None;
        self.decode_full(cx);
        cx.notify();
    }

    fn lightbox_area(window: &Window) -> (f32, f32) {
        let v = window.viewport_size();
        (f32::from(v.width), (f32::from(v.height) - BAR_H - HINT_H).max(1.))
    }

    /// The pixel size of the current image: the full decode, else the thumbnail's recorded original size.
    fn lightbox_natural(&self) -> Option<(f32, f32)> {
        let lb = self.attachments.lightbox.as_ref()?;
        let id = &lb.current().id;
        if let Some((fid, _, (w, h))) = &lb.full
            && fid == id
        {
            return Some((*w as f32, *h as f32));
        }
        match self.attachments.files.get(id)? {
            FileState::Ready { dims: Some((w, h)), .. } => Some((*w as f32, *h as f32)),
            FileState::Ready { image: Some(i), .. } => {
                let s = i.size(0);
                Some((s.width.0 as f32, s.height.0 as f32))
            }
            _ => None,
        }
    }

    fn lightbox_set_zoom(&mut self, new: f32, cursor: (f32, f32), window: &Window, cx: &mut Context<Self>) {
        let Some(natural) = self.lightbox_natural() else { return };
        let area = Self::lightbox_area(window);
        let Some(lb) = self.attachments.lightbox.as_mut() else { return };
        let new = new.clamp(ZOOM_MIN, ZOOM_MAX);
        lb.pan = zoom_about(lb.zoom, new, lb.pan, cursor);
        lb.zoom = new;
        let s = fit_scale(natural, area) * new;
        lb.pan = clamp_pan(lb.pan, (natural.0 * s, natural.1 * s), area);
        cx.notify();
    }

    /// Fit the image (zoom 1, centered).
    pub fn lightbox_fit(&mut self, cx: &mut Context<Self>) {
        if let Some(lb) = self.attachments.lightbox.as_mut() {
            lb.zoom = 1.;
            lb.pan = (0., 0.);
            cx.notify();
        }
    }

    /// Show the image at actual size (one image pixel per logical pixel).
    pub fn lightbox_actual(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(natural) = self.lightbox_natural() else { return };
        let fit = fit_scale(natural, Self::lightbox_area(window));
        self.lightbox_set_zoom(1. / fit, (0., 0.), window, cx);
    }

    /// Decode the current image at full size (when the thumbnail is not already all of it).
    fn decode_full(&mut self, cx: &mut Context<Self>) {
        let Some(lb) = self.attachments.lightbox.as_mut() else { return };
        lb.token += 1;
        let token = lb.token;
        let a = lb.current().clone();
        let thumb_is_whole = matches!(
            self.attachments.files.get(&a.id),
            Some(FileState::Ready { dims: Some((w, h)), image: Some(_), .. }) if (*w).max(*h) <= THUMB_MAX_SIDE
        );
        if thumb_is_whole {
            return;
        }
        let id = a.id.clone();
        let task = self.store.update(cx, |s, cx| s.read_attachment(id.clone(), cx));
        let decoder = cx.image_decoder().clone();
        let svg = cx.svg_renderer();
        cx.spawn(async move |this, cx| {
            let result = match task.await {
                Err(e) => Err(error_text(&e).to_string()),
                Ok((path, _)) => cx
                    .background_spawn(async move {
                        decode_image(&path, &*decoder, &svg).map(|image| {
                            let s = image.size(0);
                            (image, (s.width.0.max(0) as u32, s.height.0.max(0) as u32))
                        })
                    })
                    .await,
            };
            let _ = this.update(cx, |this, cx| {
                let current = this.attachments.lightbox.as_ref().is_some_and(|l| l.token == token);
                match (current, result) {
                    (true, Ok((image, dims))) => {
                        if let Some(lb) = this.attachments.lightbox.as_mut() {
                            lb.full = Some((id, image, dims));
                        }
                    }
                    (true, Err(e)) => {
                        if let Some(lb) = this.attachments.lightbox.as_mut() {
                            lb.full_error = Some(e);
                        }
                    }
                    (false, Ok((image, _))) => cx.drop_image(image, None),
                    (false, Err(_)) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    // ───────────────────────────── drawing ─────────────────────────────

    /// The viewer as a window-wide overlay, or `None` when closed.
    pub(super) fn render_lightbox(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let lb = self.attachments.lightbox.as_ref()?;
        let a = lb.current().clone();
        let (index, count, zoom, pan) = (lb.index, lb.items.len(), lb.zoom, lb.pan);
        let focus = lb.focus.clone();
        let full_error = lb.full_error.clone();
        let image: Option<Arc<RenderImage>> = match &lb.full {
            Some((id, image, _)) if *id == a.id => Some(image.clone()),
            _ => match self.attachments.files.get(&a.id) {
                Some(FileState::Ready { image: Some(i), .. }) => Some(i.clone()),
                _ => None,
            },
        };
        let natural = self.lightbox_natural();
        let viewport = window.viewport_size();
        let (vw, vh) = (f32::from(viewport.width), f32::from(viewport.height));
        let area = Self::lightbox_area(window);
        let t = cx.theme();
        let c = &t.colors;
        let weak = cx.entity().downgrade();

        let (shown, scale) = match natural {
            Some(n) => {
                let s = fit_scale(n, area) * zoom;
                ((n.0 * s, n.1 * s), s)
            }
            None => ((0., 0.), 1.),
        };
        let pan = clamp_pan(pan, shown, area);
        let left = (area.0 - shown.0) / 2. + pan.0;
        let top = (area.1 - shown.1) / 2. + pan.1;
        let name = view::display_name(&a);
        let dims = natural.map(|(w, h)| format!(" · {}×{}", w as u32, h as u32)).unwrap_or_default();
        let alpha = self.attachment_alpha(&a.id);
        let see_through = matches!(alpha, Some(crate::gallery::Alpha::Transparent { .. }));
        let alpha_word = match alpha {
            Some(crate::gallery::Alpha::Transparent { percent }) => format!(" · transparent ({percent}%)"),
            Some(crate::gallery::Alpha::Opaque) => " · opaque".to_string(),
            None => String::new(),
        };
        let meta = format!(
            "{} · {}{dims}{alpha_word} · {}%",
            human_size(a.size),
            view::sanitize(&a.mime).chars().take(40).collect::<String>(),
            (scale * 100.).round() as u32
        );

        let act = |f: fn(&mut ChatWidget, Attachment, &mut Window, &mut Context<ChatWidget>)| {
            let weak = weak.clone();
            let a = a.clone();
            move |_: &gpui::ClickEvent, window: &mut Window, cx: &mut App| {
                let a = a.clone();
                let _ = weak.update(cx, |this, cx| f(this, a, window, cx));
            }
        };
        let simple = |f: fn(&mut ChatWidget, &mut Window, &mut Context<ChatWidget>)| {
            let weak = weak.clone();
            move |_: &gpui::ClickEvent, window: &mut Window, cx: &mut App| {
                let _ = weak.update(cx, |this, cx| f(this, window, cx));
            }
        };
        let id_a = a.id.clone();
        let _ = id_a;

        let bar = div()
            .flex_none()
            .h(px(BAR_H))
            .w_full()
            .flex()
            .items_center()
            .gap(px(8.))
            .px(px(14.))
            .bg(c.surface)
            .border_b_1()
            .border_color(c.border)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(div().truncate().text_size(t.metrics.text_sm).text_color(c.text).child(format!(
                        "{}   {}/{}",
                        view::truncate_middle(&name, 60),
                        index + 1,
                        count
                    )))
                    .child(Label::faint(meta).small().truncate()),
            )
            .child(Button::ghost("lb-fit", "Fit").size(ButtonSize::Xs).tooltip("Fit to the window (0)").on_click(simple(|this, _, cx| this.lightbox_fit(cx))))
            .child(Button::ghost("lb-100", "100%").size(ButtonSize::Xs).tooltip("Actual size (1)").on_click(simple(|this, w, cx| this.lightbox_actual(w, cx))))
            .child(
                Button::ghost("lb-open", "Open")
                    .size(ButtonSize::Xs)
                    .tooltip("Open with the default app")
                    .on_click(act(|this, a, _, cx| this.open_attachment(a, false, cx))),
            )
            .child(
                Button::ghost("lb-reveal", "Reveal")
                    .size(ButtonSize::Xs)
                    .icon(icons::FOLDER_OPEN)
                    .tooltip("Show in Finder")
                    .on_click(act(|this, a, _, cx| this.open_attachment(a, true, cx))),
            )
            .child(
                Button::ghost("lb-save", "Save…")
                    .size(ButtonSize::Xs)
                    .icon(icons::DOWNLOAD)
                    .tooltip("Save a copy")
                    .on_click(act(|this, a, _, cx| this.save_attachment(a, cx))),
            )
            .when(media::clipboard_format(&a).is_some(), |d| {
                d.child(
                    Button::ghost("lb-copy", "Copy")
                        .size(ButtonSize::Xs)
                        .icon(icons::COPY)
                        .tooltip("Copy the image")
                        .on_click(act(|this, a, _, cx| this.copy_attachment_image(a, cx))),
                )
            })
            .child(IconButton::new("lb-close", icons::CLOSE).tooltip("Close (Esc)").on_click(simple(|this, w, cx| this.close_lightbox(w, cx))));

        let picture: AnyElement = match (&image, shown.0 > 0.) {
            (Some(image), true) => div()
                .absolute()
                .left(px(left))
                .top(px(top))
                .w(px(shown.0))
                .h(px(shown.1))
                .debug_selector(|| LIGHTBOX_IMAGE_SELECTOR.to_string())
                .when(see_through, |d| {
                    d.child(
                        div().absolute().top_0().left_0().size_full().debug_selector(|| LIGHTBOX_CHECKER_SELECTOR.to_string()).child(Checkerboard::new()),
                    )
                })
                .child(img(ImageSource::Render(image.clone())).size_full().object_fit(ObjectFit::Fill))
                .into_any_element(),
            _ => div()
                .absolute()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(match &full_error {
                    Some(e) => Label::new(format!("Could not open this image: {e}")).color(mlc_ui_kit::LabelColor::Danger).into_any_element(),
                    None => Spinner::new("lb-spin").label("Loading…").into_any_element(),
                })
                .into_any_element(),
        };

        let nav = |id: &'static str, glyph: &'static str, delta: isize, enabled: bool, side_left: bool| {
            let weak = weak.clone();
            div()
                .absolute()
                .top(px(area.1 / 2. - 20.))
                .when(side_left, |d| d.left(px(12.)))
                .when(!side_left, |d| d.right(px(12.)))
                .child(
                    IconButton::new(id, glyph)
                        .disabled(!enabled)
                        .tooltip(if delta < 0 { "Previous image (←)" } else { "Next image (→)" })
                        .on_click(move |_, _, cx| {
                            let _ = weak.update(cx, |this, cx| this.lightbox_step(delta, cx));
                        }),
                )
        };

        let stage = div()
            .id("lb-stage")
            .relative()
            .flex_none()
            .w_full()
            .h(px(area.1))
            .overflow_hidden()
            .cursor(if image.is_some() { gpui::CursorStyle::OpenHand } else { gpui::CursorStyle::Arrow })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _, _| {
                    if let Some(lb) = this.attachments.lightbox.as_mut() {
                        lb.drag = Some(Drag { from: (f32::from(ev.position.x), f32::from(ev.position.y)), pan0: lb.pan, moved: false });
                    }
                }),
            )
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                let area = Self::lightbox_area(window);
                let natural = this.lightbox_natural();
                let Some(lb) = this.attachments.lightbox.as_mut() else { return };
                let Some(d) = lb.drag.as_mut() else { return };
                if ev.pressed_button != Some(MouseButton::Left) {
                    lb.drag = None;
                    return;
                }
                let (dx, dy) = (f32::from(ev.position.x) - d.from.0, f32::from(ev.position.y) - d.from.1);
                if dx.abs() + dy.abs() > CLICK_SLOP {
                    d.moved = true;
                }
                if d.moved {
                    let pan = (d.pan0.0 + dx, d.pan0.1 + dy);
                    lb.pan = match natural {
                        Some(n) => {
                            let s = fit_scale(n, area) * lb.zoom;
                            clamp_pan(pan, (n.0 * s, n.1 * s), area)
                        }
                        None => (0., 0.),
                    };
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseUpEvent, window, cx| {
                    let area = Self::lightbox_area(window);
                    let natural = this.lightbox_natural();
                    let Some(lb) = this.attachments.lightbox.as_mut() else { return };
                    let Some(d) = lb.drag.take() else { return };
                    if d.moved {
                        return;
                    }
                    // A click: outside the picture closes the viewer.
                    let inside = natural.is_some_and(|n| {
                        let s = fit_scale(n, area) * lb.zoom;
                        let (w, h) = (n.0 * s, n.1 * s);
                        let (l, t) = ((area.0 - w) / 2. + lb.pan.0, BAR_H + (area.1 - h) / 2. + lb.pan.1);
                        let (x, y) = (f32::from(ev.position.x), f32::from(ev.position.y));
                        x >= l && x <= l + w && y >= t && y <= t + h
                    });
                    if !inside {
                        this.close_lightbox(window, cx);
                    }
                }),
            )
            .on_scroll(cx.listener(|this, ev: &ScrollEvent, window, cx| {
                let dy = f32::from(ev.delta.pixel_delta(px(16.)).y);
                if dy == 0. {
                    return;
                }
                let area = Self::lightbox_area(window);
                let cursor = (f32::from(ev.position.x) - area.0 / 2., f32::from(ev.position.y) - BAR_H - area.1 / 2.);
                let zoom = this.attachments.lightbox.as_ref().map_or(1., |l| l.zoom);
                this.lightbox_set_zoom(zoom * (dy / 120.).exp(), cursor, window, cx);
                cx.stop_propagation();
            }))
            .on_pinch(cx.listener(|this, ev: &PinchEvent, window, cx| {
                let area = Self::lightbox_area(window);
                let cursor = (f32::from(ev.position.x) - area.0 / 2., f32::from(ev.position.y) - BAR_H - area.1 / 2.);
                let zoom = this.attachments.lightbox.as_ref().map_or(1., |l| l.zoom);
                this.lightbox_set_zoom(zoom * (1. + ev.delta).max(0.1), cursor, window, cx);
                cx.stop_propagation();
            }))
            .child(picture)
            .child(nav("lb-prev", icons::CHEVRON_LEFT, -1, index > 0, true))
            .child(nav("lb-next", icons::CHEVRON_RIGHT, 1, index + 1 < count, false));

        let hint = div()
            .flex_none()
            .h(px(HINT_H))
            .w_full()
            .flex()
            .items_center()
            .justify_center()
            .child(Label::faint("← → step  ·  scroll or pinch to zoom  ·  drag to pan  ·  0 fit  ·  1 actual size  ·  Esc close").small());

        let overlay = div()
            .id(LIGHTBOX_SELECTOR)
            .debug_selector(|| LIGHTBOX_SELECTOR.to_string())
            .track_focus(&focus)
            .occlude()
            .w(px(vw))
            .h(px(vh))
            .flex()
            .flex_col()
            .bg(hsla(0., 0., 0.03, 0.94))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                let m = ev.keystroke.modifiers;
                if m.platform || m.control || m.alt {
                    return;
                }
                let area = Self::lightbox_area(window);
                let zoom = this.attachments.lightbox.as_ref().map_or(1., |l| l.zoom);
                match ev.keystroke.key.as_str() {
                    "escape" => this.close_lightbox(window, cx),
                    "left" => this.lightbox_step(-1, cx),
                    "right" => this.lightbox_step(1, cx),
                    "0" => this.lightbox_fit(cx),
                    "1" => this.lightbox_actual(window, cx),
                    "+" | "=" => this.lightbox_set_zoom(zoom * 1.25, (0., 0.), window, cx),
                    "-" => this.lightbox_set_zoom(zoom / 1.25, (0., 0.), window, cx),
                    _ => return,
                }
                let _ = area;
                cx.stop_propagation();
            }))
            .child(bar)
            .child(stage)
            .child(hint);

        Some(
            deferred(
                anchored()
                    .position_mode(AnchoredPositionMode::Window)
                    .anchor(Anchor::TopLeft)
                    .position(point::<Pixels>(px(0.), px(0.)))
                    .child(overlay),
            )
            .priority(9)
            .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_never_enlarges_and_leaves_a_margin() {
        assert_eq!(fit_scale((100., 50.), (1000., 800.)), 1.);
        let s = fit_scale((4000., 2000.), (1000., 800.));
        assert!((s - 0.235).abs() < 1e-3, "{s}");
        assert!(4000. * s <= 1000. && 2000. * s <= 800.);
        assert_eq!(fit_scale((0., 10.), (100., 100.)), 1.);
        assert_eq!(fit_scale((10., 10.), (0., 100.)), 1.);
    }

    #[test]
    fn pan_stays_reachable() {
        // A small image cannot be dragged off the stage.
        let p = clamp_pan((9999., -9999.), (100., 100.), (800., 600.));
        assert_eq!(p, (402., -302.));
        assert_eq!(clamp_pan((0., 0.), (100., 100.), (800., 600.)), (0., 0.));
        // A huge zoomed image pans far but keeps 48 px visible.
        let p = clamp_pan((-99999., 0.), (8000., 6000.), (800., 600.));
        assert_eq!(p.0, -(8000. + 800.) / 2. + 48.);
        // A degenerate stage does not panic or flip signs.
        assert_eq!(clamp_pan((5., 5.), (0., 0.), (0., 0.)), (0., 0.));
    }

    #[test]
    fn zoom_keeps_the_point_under_the_cursor() {
        // Image point under the cursor: (cursor - pan) / zoom; unchanged by the zoom.
        let (old, new, pan, cur) = (1.0, 2.5, (30., -10.), (120., 80.));
        let p2 = zoom_about(old, new, pan, cur);
        let before = ((cur.0 - pan.0) / old, (cur.1 - pan.1) / old);
        let after = ((cur.0 - p2.0) / new, (cur.1 - p2.1) / new);
        assert!((before.0 - after.0).abs() < 1e-4 && (before.1 - after.1).abs() < 1e-4);
        // Zooming about the center is a plain scale of the pan.
        assert_eq!(zoom_about(1., 2., (10., 4.), (0., 0.)), (20., 8.));
        assert_eq!(zoom_about(0., 2., (10., 4.), (3., 3.)), (10., 4.), "a zero zoom is ignored");
    }

    #[test]
    fn stepping_clamps() {
        assert_eq!(step_index(0, -1, 5), 0);
        assert_eq!(step_index(4, 1, 5), 4);
        assert_eq!(step_index(2, 1, 5), 3);
        assert_eq!(step_index(0, 1, 0), 0);
        assert_eq!(step_index(1, -5, 3), 0);
    }
}
