//! The gallery's viewer: one image in the pane over a chosen backdrop, its badge and prompt, stepping and the
//! verdict buttons.

use gpui::{AnyElement, ImageSource, ObjectFit, canvas, img, px};
use mlc_ui_kit::{Badge, Button, ButtonSize, Checkerboard, IconButton, Label, LabelColor, ScrollExt, Spinner};

use super::tiles::{decode_file, empty};
use super::*;

/// Space kept around a fitted image (logical px).
const FIT_MARGIN: f32 = 16.;

/// The scale that fits `natural` into `area` with a margin (any scale up or down; 1 for a degenerate size).
pub fn fit_scale(natural: (f32, f32), area: (f32, f32)) -> f32 {
    let (w, h) = natural;
    let (aw, ah) = ((area.0 - 2. * FIT_MARGIN).max(1.), (area.1 - 2. * FIT_MARGIN).max(1.));
    if w <= 0. || h <= 0. {
        return 1.;
    }
    (aw / w).min(ah / h)
}

impl GalleryWidget {
    /// Open the viewer on image `id`.
    pub fn show(&mut self, id: AttachmentId, cx: &mut Context<Self>) {
        let actual = self.viewer.as_ref().is_some_and(|v| v.actual);
        if let Some(old) = self.viewer.take()
            && let Some((_, image)) = old.full
        {
            cx.drop_image(image, None);
        }
        self.fresh.remove(&id);
        self.cursor = Some(id.clone());
        self.viewer = Some(Viewer { id, actual, full: None, full_error: None, token: 0 });
        self.decode_full(cx);
        cx.notify();
    }

    /// Back to the grid.
    pub fn close_viewer(&mut self, cx: &mut Context<Self>) {
        if let Some(v) = self.viewer.take() {
            if let Some((_, image)) = v.full {
                cx.drop_image(image, None);
            }
            if let Some(pos) = self.visible.iter().position(|i| *i == v.id) {
                self.list.scroll_to_item(pos / self.columns(), gpui::ScrollStrategy::Nearest);
            }
            self.note_open = false;
            cx.notify();
        }
    }

    /// Step to the previous (-1) or next (+1) image of the list. Returns whether it moved.
    pub fn step(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        let Some(v) = self.viewer.as_ref() else { return false };
        let Some(pos) = self.visible.iter().position(|i| *i == v.id) else {
            // The image left the list (a filter): go to the first one.
            return match self.visible.first().cloned() {
                Some(first) => {
                    self.show(first, cx);
                    true
                }
                None => false,
            };
        };
        let next = step_index(pos, delta, self.visible.len());
        if next == pos {
            return false;
        }
        self.show(self.visible[next].clone(), cx);
        true
    }

    /// 100% (`true`) or fit.
    pub fn set_actual(&mut self, actual: bool, cx: &mut Context<Self>) -> bool {
        let Some(v) = self.viewer.as_mut() else { return false };
        v.actual = actual;
        cx.notify();
        true
    }

    /// Decode the viewer's image at full size, unless its thumbnail already is all of it.
    fn decode_full(&mut self, cx: &mut Context<Self>) {
        let Some(v) = self.viewer.as_mut() else { return };
        v.token += 1;
        let token = v.token;
        let id = v.id.clone();
        let whole = matches!(self.thumbs.get(&id), Some(ThumbState::Ready { dims: (w, h), .. }) if (*w).max(*h) <= TILE_MAX_SIDE);
        if whole {
            return;
        }
        let task = self.store.update(cx, |s, cx| s.read_attachment(id.clone(), cx));
        let decoder = cx.image_decoder().clone();
        let svg = cx.svg_renderer();
        cx.spawn(async move |this, cx| {
            let res = match task.await {
                Err(e) => Err(mlc_ui_state::agentic::error_text(&e).to_string()),
                Ok((path, _)) => cx.background_spawn(async move { decode_file(&path, &*decoder, &svg, None) }).await,
            };
            let _ = this.update(cx, |this, cx| {
                let Some(v) = this.viewer.as_mut().filter(|v| v.token == token && v.id == id) else {
                    if let Ok((image, ..)) = res {
                        cx.drop_image(image, None);
                    }
                    return;
                };
                match res {
                    Ok((image, dims, alpha)) => {
                        v.full = Some((id.clone(), image));
                        // Keep what the scan found even when the thumbnail was dropped.
                        if !matches!(this.thumbs.get(&id), Some(ThumbState::Ready { .. })) {
                            if this.viewer_facts.len() >= 256 {
                                this.viewer_facts.clear();
                            }
                            this.viewer_facts.insert(id.clone(), (dims, alpha));
                        }
                    }
                    Err(e) => v.full_error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Pixel size and alpha of image `id`, once decoded.
    pub fn image_facts(&self, id: &AttachmentId) -> Option<((u32, u32), Alpha)> {
        match self.thumbs.get(id) {
            Some(ThumbState::Ready { dims, alpha, .. }) => Some((*dims, *alpha)),
            _ => self.viewer_facts.get(id).copied(),
        }
    }

    pub(crate) fn render_viewer(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(v) = self.viewer.as_ref() else { return div().into_any_element() };
        let id = v.id.clone();
        let actual = v.actual;
        let full_error = v.full_error.clone();
        let Some(item) = self.item(&id, cx).cloned() else {
            return div()
                .size_full()
                .flex()
                .flex_col()
                .child(empty(icons::IMAGE, "This image is no longer in the gallery", "", cx))
                .child(div().flex().justify_center().child(Button::subtle("gallery-back", "Back to the grid").on_click(cx.listener(|this, _, _, cx| this.close_viewer(cx)))))
                .into_any_element();
        };
        // The thumbnail is drawn until the full image is decoded.
        let image: Option<Arc<RenderImage>> = match &v.full {
            Some((fid, image)) if *fid == id => Some(image.clone()),
            _ => match self.thumbs.get(&id) {
                Some(ThumbState::Ready { image, .. }) => Some(image.clone()),
                _ => None,
            },
        };
        if image.is_none() {
            // Opened from a filter or a key before its tile was drawn.
            self.ensure_thumb(&item.attachment, cx);
        }
        let facts = self.image_facts(&id);
        let pos = self.visible.iter().position(|i| *i == id);
        let count = self.visible.len();
        let s = self.store.read(cx);
        let author = item.author().map(|a| s.author_name(*a)).unwrap_or_else(|| "Someone".into());
        let rooms: Vec<(usize, String)> = {
            let mut seen = Vec::new();
            for (n, c) in item.copies.iter().enumerate() {
                if !seen.iter().any(|(_, r): &(usize, Room)| *r == c.room) {
                    seen.push((n, c.room));
                }
            }
            seen.into_iter().map(|(n, r)| (n, s.room_title(r))).collect()
        };
        let t = cx.theme();
        let c = &t.colors;
        let backdrop = self.backdrop;

        let alpha_badge = facts.map(|(_, a)| {
            let (text, color) = match a {
                Alpha::Transparent { .. } => (a.label(), c.success),
                Alpha::Opaque => (a.label(), c.warning),
            };
            div().debug_selector(move || format!("{ALPHA_SELECTOR}-{}", a.word())).child(Badge::new(text).color(color))
        });
        let verdict_word = match &item.verdict {
            Some(Verdict::Approved) => Some(("Approved, waiting to be sent".to_string(), c.success)),
            Some(Verdict::Rejected { note: Some(n) }) => Some((format!("Rejected: {n}"), c.danger)),
            Some(Verdict::Rejected { note: None }) => Some(("Rejected".to_string(), c.danger)),
            None => None,
        };
        let approved_and_sent = matches!(item.verdict, Some(Verdict::Approved)) && !self.approval_waiting(&item.attachment.id, cx);
        let verdict_word = if approved_and_sent { Some(("Approved".to_string(), c.success)) } else { verdict_word };

        let bar = div()
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.))
            .px(px(10.))
            .py(px(6.))
            .border_b_1()
            .border_color(c.border)
            .child(IconButton::new("gallery-back", icons::CHEVRON_LEFT).tooltip("Back to the grid (Esc)").on_click(cx.listener(|this, _, _, cx| this.close_viewer(cx))))
            .child(
                div()
                    .flex_1()
                    .min_w(px(120.))
                    .flex()
                    .flex_col()
                    .child(Label::new(format!("{}   {}", describe(&item.attachment, facts.map(|f| f.0)), match pos {
                        Some(p) => format!("{}/{count}", p + 1),
                        None => format!("–/{count}"),
                    }))
                    .small()
                    .truncate())
                    .child(Label::faint(format!("{author} · {}", rooms.first().map(|r| r.1.as_str()).unwrap_or(""))).small().truncate()),
            )
            .children(alpha_badge)
            .child(Button::ghost("gallery-fit", "Fit").size(ButtonSize::Xs).selected(!actual).tooltip("Fit the pane (0)").on_click(cx.listener(|this, _, _, cx| {
                this.set_actual(false, cx);
            })))
            .child(Button::ghost("gallery-100", "100%").size(ButtonSize::Xs).selected(actual).tooltip("Actual size (1)").on_click(cx.listener(|this, _, _, cx| {
                this.set_actual(true, cx);
            })))
            .children(Backdrop::ALL.into_iter().map(|b| {
                Button::ghost(("gallery-backdrop", b as usize), b.label())
                    .size(ButtonSize::Xs)
                    .selected(backdrop == b)
                    .tooltip("Backdrop behind the image (B)")
                    .on_click(cx.listener(move |this, _, _, cx| this.set_backdrop(b, cx)))
            }));

        // The stage: the image fitted (or at 100%, scrolling) over the backdrop.
        let stage_cell = self.stage.clone();
        let weak = cx.entity().downgrade();
        let measure = canvas(
            move |b, _, cx| {
                let size = (f32::from(b.size.width), f32::from(b.size.height));
                let old = stage_cell.get();
                if (old.0 - size.0).abs() > 0.5 || (old.1 - size.1).abs() > 0.5 {
                    stage_cell.set(size);
                    let weak = weak.clone();
                    cx.defer(move |cx| {
                        let _ = weak.update(cx, |_, cx| cx.notify());
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();
        let natural = facts.map(|((w, h), _)| (w as f32, h as f32)).or_else(|| {
            image.as_ref().map(|i| {
                let s = i.size(0);
                (s.width.0 as f32, s.height.0 as f32)
            })
        });
        let area = self.stage.get();
        let picture: AnyElement = match (&image, natural) {
            (Some(image), Some(n)) if n.0 > 0. && n.1 > 0. => {
                let scale = if actual { 1. } else { fit_scale(n, area) };
                let (w, h) = (n.0 * scale, n.1 * scale);
                let framed = div()
                    .relative()
                    .flex_none()
                    .w(px(w))
                    .h(px(h))
                    .debug_selector(|| VIEWER_IMAGE_SELECTOR.to_string())
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full()
                            .debug_selector(move || format!("{BACKDROP_SELECTOR}-{}", backdrop.as_str()))
                            .child(match backdrop {
                                Backdrop::Checker => Checkerboard::new().into_any_element(),
                                other => other.element(),
                            }),
                    )
                    .child(img(ImageSource::Render(image.clone())).absolute().top_0().left_0().size_full().object_fit(ObjectFit::Fill));
                if actual {
                    // What scrolls is as large as the image with its margin, and at least the stage, where a small image is
                    // centered. (As a plain block it was only as wide as the stage: a wider image stuck out of it on both
                    // sides, and there was no way to scroll to its left and right parts.)
                    div()
                        .flex()
                        .items_start()
                        .size_full()
                        .scroll_xy("gallery-actual")
                        .child(div().flex_none().p(px(FIT_MARGIN)).flex().min_w_full().min_h_full().items_center().justify_center().child(framed))
                        .into_any_element()
                } else {
                    div().size_full().flex().items_center().justify_center().child(framed).into_any_element()
                }
            }
            _ => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(match (&full_error, self.thumbs.get(&id)) {
                    (Some(e), _) | (None, Some(ThumbState::Failed(e))) => Label::new(format!("Could not open this image: {e}")).color(LabelColor::Danger).into_any_element(),
                    _ => Spinner::new("gallery-viewer-spin").label("Loading…").into_any_element(),
                })
                .into_any_element(),
        };
        let arrow = |sel: &'static str, glyph: &'static str, delta: isize, enabled: bool, left: bool, cx: &mut Context<Self>| {
            div()
                .absolute()
                .top(px((area.1 / 2. - 14.).max(0.)))
                .when(left, |d| d.left(px(8.)))
                .when(!left, |d| d.right(px(8.)))
                .debug_selector(move || sel.to_string())
                .child(
                    IconButton::new(sel, glyph)
                        .disabled(!enabled)
                        .tooltip(if delta < 0 { "Newer image (←)" } else { "Older image (→)" })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.step(delta, cx);
                        })),
                )
        };
        let prev = arrow("gallery-prev", icons::CHEVRON_LEFT, -1, pos.is_some_and(|p| p > 0), true, cx);
        let next = arrow(NEXT_SELECTOR, icons::CHEVRON_RIGHT, 1, pos.is_some_and(|p| p + 1 < count), false, cx);
        let stage = div().relative().flex_1().min_h_0().overflow_hidden().child(measure).child(picture).child(prev).child(next);

        // Under the image: the prompt and the verdict buttons.
        let t = cx.theme();
        let c = &t.colors;
        let caption = (!item.caption.is_empty()).then(|| {
            div()
                .max_h(px(88.))
                .scroll_y("gallery-caption")
                .text_size(t.metrics.text_sm)
                .child(
                    div()
                        .debug_selector(|| CAPTION_SELECTOR.to_string())
                        .flex()
                        .gap(px(6.))
                        .child(Label::faint(if item.caption_is_prompt { "Prompt" } else { "Message" }).small().bold())
                        .child(div().flex_1().min_w_0().child(item.caption.clone())),
                )
        });
        let note_open = self.note_open;
        let actions = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.))
            .child(
                div().debug_selector(|| APPROVE_SELECTOR.to_string()).child(
                    Button::new("gallery-approve", "Approve")
                        .size(ButtonSize::Sm)
                        .icon(icons::CHECK)
                        .tooltip("Approve (A). Approvals go with the next reject, or with Send approvals.")
                        .on_click(cx.listener({
                            let id = id.clone();
                            move |this, _, _, cx| this.approve(&id, cx)
                        })),
                ),
            )
            .child(
                div().debug_selector(|| REJECT_SELECTOR.to_string()).child(
                    Button::danger("gallery-reject", "Reject…")
                        .size(ButtonSize::Sm)
                        .icon(icons::CLOSE)
                        .tooltip("Reject (R), with a note for the agent. It is sent at once.")
                        .on_click(cx.listener(|this, _, window, cx| this.start_reject(window, cx))),
                ),
            )
            .children(rooms.iter().take(2).map(|(n, title)| {
                let relayed = *n > 0;
                let id = id.clone();
                div().when(!relayed, |d| d.debug_selector(|| OPEN_ROOM_SELECTOR.to_string())).child(
                    Button::ghost(("gallery-open-room", *n), format!("Open in {title}"))
                        .size(ButtonSize::Sm)
                        .icon(icons::CHAT)
                        .tooltip(if relayed { "Show the room it was passed on to" } else { "Show the room it was made in" })
                        .on_click(cx.listener(move |this, _, _, cx| this.open_in_room(&id, relayed, cx))),
                )
            }))
            .child(div().flex_1())
            .when_some(verdict_word, |d, (w, color)| d.child(Label::new(w).small().color(LabelColor::Custom(color)).truncate()));
        let note_row = note_open.then(|| {
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(div().flex_1().min_w_0().child(self.note.clone()))
                .child(
                    div().debug_selector(|| REJECT_SEND_SELECTOR.to_string()).child(
                        Button::danger("gallery-reject-send", "Send reject")
                            .size(ButtonSize::Sm)
                            .on_click(cx.listener(|this, _, window, cx| {
                                let note = this.note.read(cx).text().to_string();
                                this.reject_current(Some(note), window, cx);
                            })),
                    ),
                )
                .child(Button::ghost("gallery-reject-cancel", "Cancel").size(ButtonSize::Sm).on_click(cx.listener(|this, _, window, cx| this.cancel_reject(window, cx))))
        });
        let footer = div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(6.))
            .px(px(10.))
            .py(px(8.))
            .border_t_1()
            .border_color(c.border)
            .children(caption)
            .child(actions)
            .children(note_row)
            .when_some(self.error.clone(), |d, e| d.child(Label::new(e).small().color(LabelColor::Danger)))
            .child(Label::faint("← → step · A approve · R reject · B backdrop · 0 fit · 1 100% · Esc grid").small().truncate());

        div()
            .id(VIEWER_SELECTOR)
            .debug_selector(|| VIEWER_SELECTOR.to_string())
            .size_full()
            .flex()
            .flex_col()
            .min_h_0()
            .child(bar)
            .child(stage)
            .child(footer)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_scales_both_ways_with_a_margin() {
        let s = fit_scale((100., 50.), (232., 1000.));
        assert!((s - 2.).abs() < 1e-4, "{s}");
        let s = fit_scale((4000., 2000.), (1032., 800.));
        assert!((s - 0.25).abs() < 1e-4, "{s}");
        assert_eq!(fit_scale((0., 9.), (100., 100.)), 1.);
    }
}
