//! The gallery's grid: decoding thumbnails off the main thread (with the alpha scan), the byte budget and
//! the tiles.

use std::io::Read as _;
use std::path::Path;

use gpui::{Div, ImageDecodeLimits, ImageDecoder, ImageFrame, ImageSource, ObjectFit, SvgRenderer, img, px, uniform_list};
use mlc_ui_kit::{Badge, Button, ButtonSize, Checkerboard, Label, ScrollExt, Spinner, UniformListScrollExt};

use super::*;
use crate::model::relative_time;

/// Space between tiles and around the grid (logical px).
pub(crate) const TILE_GAP: f32 = 10.;
pub(crate) const GRID_PAD: f32 = 12.;
/// Height of a grid row: the picture and two lines under it.
const ROW_H: f32 = TILE + 46. + TILE_GAP;
/// `flex_shrink` of what gives way to the tiles and to the viewer's stage in a low pane. Those have 1: in effect they shrink
/// when nothing else can any more. (Not less than 1: factors that add up to less take up only that part of what is missing.)
pub(crate) const GIVES_WAY: f32 = 1000.;
/// Decoding limits: decoded (BGRA) bytes of a still image and of each frame of an animation.
const LIMITS: ImageDecodeLimits = ImageDecodeLimits { max_image_bytes: 128 << 20, max_frame_bytes: 32 << 20 };
/// Stored images larger than this are not decoded.
pub const MAX_IMAGE_FILE_BYTES: u64 = 64 << 20;
/// A pixel this opaque or more counts as opaque.
const OPAQUE_FROM: u8 = 250;

/// A decoded image: the image, its original pixel size and its alpha.
pub type Decoded = (Arc<RenderImage>, (u32, u32), Alpha);

/// `Transparent` when any pixel of `bgra` (4 bytes per pixel, alpha last) is below [`OPAQUE_FROM`], with the share.
pub fn alpha_of(bgra: &[u8]) -> Alpha {
    let total = bgra.len() / 4;
    let clear = bgra.as_chunks::<4>().0.iter().filter(|p| p[3] < OPAQUE_FROM).count();
    if clear == 0 || total == 0 {
        return Alpha::Opaque;
    }
    Alpha::Transparent { percent: ((clear * 100 + total / 2) / total).clamp(1, 100) as u8 }
}

/// Box-filter `src` (`w` x `h`, 4 bytes per pixel) so its long side is at most `max`. Returns the pixels and size
/// (`src` itself when it already fits).
pub fn shrink_bgra(src: &[u8], w: u32, h: u32, max: u32) -> (Vec<u8>, u32, u32) {
    let long = w.max(h);
    if long <= max || w == 0 || h == 0 || src.len() != (w as usize) * (h as usize) * 4 {
        return (src.to_vec(), w, h);
    }
    let scale = f64::from(max) / f64::from(long);
    let (nw, nh) = (((f64::from(w) * scale).round() as u32).max(1), ((f64::from(h) * scale).round() as u32).max(1));
    let (w, h, nwu, nhu) = (w as usize, h as usize, nw as usize, nh as usize);
    let mut out = vec![0u8; nwu * nhu * 4];
    for y in 0..nhu {
        let y0 = y * h / nhu;
        let y1 = ((y + 1) * h / nhu).max(y0 + 1).min(h);
        for x in 0..nwu {
            let x0 = x * w / nwu;
            let x1 = ((x + 1) * w / nwu).max(x0 + 1).min(w);
            let mut acc = [0u32; 4];
            for sy in y0..y1 {
                for p in src[(sy * w + x0) * 4..(sy * w + x1) * 4].as_chunks::<4>().0 {
                    for (a, v) in acc.iter_mut().zip(p) {
                        *a += u32::from(*v);
                    }
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            let o = (y * nwu + x) * 4;
            for c in 0..4 {
                out[o + c] = (acc[c] / n) as u8;
            }
        }
    }
    (out, nw, nh)
}

/// Decode image `bytes` (raster through GPUI's decoder, else an SVG drawn from these bytes alone), scan its alpha
/// and, with `max_side`, shrink a still image to fit. Returns the image, its original pixel size and the alpha.
pub fn decode_bytes(bytes: &[u8], decoder: &dyn ImageDecoder, svg: &SvgRenderer, max_side: Option<u32>) -> Result<Decoded, String> {
    let image = match decoder.decode(bytes, None, LIMITS) {
        Ok(Some(image)) if image.frame_count() > 0 => Arc::new(image),
        Ok(_) => svg.render_single_frame(bytes, 1.0).map_err(|_| "can't show this image".to_string())?,
        Err(e) => return Err(format!("can't show this image ({e})")),
    };
    let size = image.size(0);
    let (w, h) = (size.width.0.max(0) as u32, size.height.0.max(0) as u32);
    let alpha = image.as_bytes(0).map_or(Alpha::Opaque, alpha_of);
    let Some(max) = max_side.filter(|m| w.max(h) > *m && image.frame_count() == 1) else { return Ok((image, (w, h), alpha)) };
    let Some(src) = image.as_bytes(0) else { return Ok((image, (w, h), alpha)) };
    let (pixels, nw, nh) = shrink_bgra(src, w, h, max);
    match ImageFrame::from_bgra(nw, nh, pixels, std::time::Duration::ZERO) {
        Ok(frame) => Ok((Arc::new(RenderImage::from_frames([frame])), (w, h), alpha)),
        Err(_) => Ok((image, (w, h), alpha)),
    }
}

/// [`decode_bytes`] of the file at `path` (refused past [`MAX_IMAGE_FILE_BYTES`]).
pub(crate) fn decode_file(path: &Path, decoder: &dyn ImageDecoder, svg: &SvgRenderer, max_side: Option<u32>) -> Result<Decoded, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("can't read the file: {e}"))?;
    let mut bytes = Vec::new();
    file.take(MAX_IMAGE_FILE_BYTES + 1).read_to_end(&mut bytes).map_err(|e| format!("can't read the file: {e}"))?;
    if bytes.len() as u64 > MAX_IMAGE_FILE_BYTES {
        return Err("too large to preview".into());
    }
    decode_bytes(&bytes, decoder, svg, max_side)
}

/// Decoded bytes of an image (all frames).
fn image_bytes(image: &RenderImage) -> usize {
    (0..image.frame_count()).map(|i| image.size(i)).map(|s| s.width.0.max(0) as usize * s.height.0.max(0) as usize * 4).sum()
}

impl GalleryWidget {
    /// Ask for the thumbnail of `a` once; it is decoded in the background.
    pub(crate) fn ensure_thumb(&mut self, a: &Attachment, cx: &mut Context<Self>) {
        self.drawn.insert(a.id.clone(), self.frame);
        if self.thumbs.contains_key(&a.id) {
            return;
        }
        self.thumbs.insert(a.id.clone(), ThumbState::Loading);
        let id = a.id.clone();
        let task = self.store.update(cx, |s, cx| s.read_attachment(id.clone(), cx));
        let decoder = cx.image_decoder().clone();
        let svg = cx.svg_renderer();
        cx.spawn(async move |this, cx| {
            let state = match task.await {
                Err(e) => ThumbState::Failed(mlc_ui_state::agentic::error_text(&e).to_string()),
                Ok((path, _)) => match cx.background_spawn(async move { decode_file(&path, &*decoder, &svg, Some(TILE_MAX_SIDE)) }).await {
                    Ok((image, dims, alpha)) => ThumbState::Ready { image, dims, alpha },
                    Err(e) => ThumbState::Failed(e),
                },
            };
            let _ = this.update(cx, |this, cx| {
                // Dropped meanwhile (another project, evicted): don't keep it.
                if this.thumbs.get(&id) != Some(&ThumbState::Loading) {
                    if let ThumbState::Ready { image, .. } = state {
                        cx.drop_image(image, None);
                    }
                    return;
                }
                if let ThumbState::Ready { image, .. } = &state {
                    this.thumb_bytes += image_bytes(image);
                }
                this.thumbs.insert(id, state);
                this.evict(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Drop the least recently drawn thumbnails until under the budget; ones drawn in the last frame stay.
    pub(crate) fn evict(&mut self, cx: &mut Context<Self>) {
        if self.thumb_bytes <= self.budget {
            return;
        }
        let mut ready: Vec<(u64, AttachmentId)> = self
            .thumbs
            .iter()
            .filter(|(_, s)| matches!(s, ThumbState::Ready { .. }))
            .map(|(id, _)| (self.drawn.get(id).copied().unwrap_or(0), id.clone()))
            .filter(|(f, _)| *f < self.frame)
            .collect();
        ready.sort();
        for (_, id) in ready {
            if self.thumb_bytes <= self.budget {
                break;
            }
            self.drop_thumb(&id, cx);
        }
    }

    pub(crate) fn drop_thumb(&mut self, id: &AttachmentId, cx: &mut Context<Self>) {
        self.drawn.remove(id);
        if let Some(ThumbState::Ready { image, .. }) = self.thumbs.remove(id) {
            self.thumb_bytes = self.thumb_bytes.saturating_sub(image_bytes(&image));
            cx.drop_image(image, None);
        }
    }

    pub(crate) fn clear_thumbs(&mut self, cx: &mut Context<Self>) {
        let ids: Vec<AttachmentId> = self.thumbs.keys().cloned().collect();
        for id in ids {
            self.drop_thumb(&id, cx);
        }
        self.thumbs.clear();
        self.thumb_bytes = 0;
        if let Some(v) = self.viewer.as_mut()
            && let Some((_, image)) = v.full.take()
        {
            cx.drop_image(image, None);
        }
    }

    // ───────────────────────────── drawing ─────────────────────────────

    /// The tiles in a pane of `size`, under the error of the last verdict when there is one. The filters are in the menu of the
    /// pane header.
    pub(crate) fn render_grid(&mut self, size: Size<Pixels>, cx: &mut Context<Self>) -> AnyElement {
        let line = small_line(cx);
        // In a low pane it gives way to the grid, down to a line that scrolls.
        let error = self.error.clone().map(|e| {
            div().debug_selector(|| "gallery-notice".into()).flex_shrink(GIVES_WAY).min_h(px(line + 16.)).flex().flex_col().px(px(GRID_PAD)).py(px(8.)).child(
                div()
                    .debug_selector(|| "gallery-error".into())
                    .flex_shrink(1.)
                    .min_h(px(line))
                    .scroll_y("gallery-error")
                    .child(Label::new(e).small().color(mlc_ui_kit::LabelColor::Danger).selectable("error")),
            )
        });
        let body: AnyElement = if self.category.is_none() {
            empty(icons::FOLDER, "No project selected", "Choose a project in Agents to see its images.", cx)
        } else if self.visible.is_empty() && self.counts[0] == 0 {
            empty(icons::IMAGE, "No images yet", "Images that agents make or send in this project show up here as they arrive.", cx)
        } else if self.visible.is_empty() {
            let words = div()
                .debug_selector(|| "gallery-words".into())
                .flex()
                .flex_col()
                .items_center()
                .gap(px(8.))
                .child(notice(icons::IMAGE, "No image like this", "The menu of this pane chooses which images are shown.", cx))
                .child(Button::subtle("gallery-show-all", "Show all").size(ButtonSize::Sm).on_click(cx.listener(|this, _, _, cx| this.show_all(cx))));
            div().size_full().scroll_y("gallery-words").child(words).into_any_element()
        } else {
            let cols = self.columns;
            uniform_list(
                "gallery-rows",
                rows_for(self.visible.len(), cols),
                cx.processor(move |this, range: std::ops::Range<usize>, _, cx| range.map(|row| this.render_row(row, cols, cx)).collect::<Vec<_>>()),
            )
            .guard_scroll(&self.list)
            .with_decoration(mlc_ui_kit::ListScrollbar::new(cx.entity_id(), &self.list))
            .size_full()
            .into_any_element()
        };
        // The grid takes what the error leaves. In a low pane it keeps a row, or half of the pane.
        let least = ROW_H.min(f32::from(size.height) / 2.);
        let grid = div().debug_selector(|| "gallery-grid".into()).relative().flex_grow_1().flex_basis(px(least)).flex_shrink(1.).min_h_0().child(body);
        div().size_full().flex().flex_col().children(error).child(grid).into_any_element()
    }

    fn render_row(&mut self, row: usize, cols: usize, cx: &mut Context<Self>) -> AnyElement {
        let start = row * cols;
        let end = (start + cols).min(self.visible.len());
        let tiles: Vec<AnyElement> = (start..end).map(|ix| self.render_tile(ix, cx)).collect();
        div().h(px(ROW_H)).px(px(GRID_PAD)).pt(px(TILE_GAP)).flex().gap(px(TILE_GAP)).children(tiles).into_any_element()
    }

    fn render_tile(&mut self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let id = self.visible[ix].clone();
        let Some(item) = self.item(&id, cx).cloned() else { return div().into_any_element() };
        self.ensure_thumb(&item.attachment, cx);
        let s = self.store.read(cx);
        let author = item.author().map(|a| s.author_name(*a)).unwrap_or_else(|| "Someone".into());
        let when = match relative_time(item.created_ms, now_ms()).as_str() {
            "now" => "just now".to_string(),
            t => format!("{t} ago"),
        };
        let room = s.room_title(item.room());
        let t = cx.theme();
        let c = &t.colors;
        let selected = self.cursor.as_ref() == Some(&id);
        let fresh = self.fresh.contains(&id) || (item.live && self.is_unseen(&item, cx));
        let (picture, alpha): (AnyElement, Option<Alpha>) = match self.thumbs.get(&id) {
            Some(ThumbState::Ready { image, alpha, .. }) => (
                img(ImageSource::Render(image.clone())).size_full().object_fit(ObjectFit::Contain).into_any_element(),
                Some(*alpha),
            ),
            Some(ThumbState::Failed(e)) => (Label::faint(format!("Can't show it: {e}")).small().into_any_element(), None),
            _ => (Spinner::new(("gallery-tile-spin", ix)).into_any_element(), None),
        };
        let verdict = match &item.verdict {
            Some(Verdict::Approved) => Some((icons::CHECK, c.success, "Approved")),
            Some(Verdict::Rejected { .. }) => Some((icons::CLOSE, c.danger, "Rejected")),
            None => None,
        };
        let caption = if item.caption.is_empty() { crate::attachment::display_name(&item.attachment) } else { item.caption.clone() };
        let open = id.clone();
        div()
            .id(("gallery-tile", ix))
            .debug_selector(move || format!("{TILE_SELECTOR}-{ix}"))
            .w(px(TILE))
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(3.))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                window.focus(&this.focus, cx);
                this.cursor = Some(open.clone());
                this.show(open.clone(), cx);
            }))
            .child(
                div()
                    .relative()
                    .size(px(TILE))
                    .rounded(t.metrics.radius)
                    .overflow_hidden()
                    .border_2()
                    .border_color(if selected { c.accent } else { c.border })
                    .hover(|d| d.border_color(c.border_strong))
                    // Behind a picture with nothing to see through, the squares would only look like transparency.
                    .when(alpha.is_some_and(|a| a != Alpha::Opaque), |d| {
                        d.child(div().absolute().top_0().left_0().size_full().debug_selector(move || format!("gallery-checker-{ix}")).child(Checkerboard::new().cell(8.)))
                    })
                    .child(div().absolute().top_0().left_0().size_full().flex().items_center().justify_center().child(picture))
                    .when(fresh, |d| {
                        d.child(div().absolute().top(px(6.)).left(px(6.)).size(px(9.)).rounded_full().bg(c.accent).border_1().border_color(c.surface))
                    })
                    .when_some(verdict, |d, (glyph, color, word)| {
                        d.child(
                            div()
                                .absolute()
                                .top(px(4.))
                                .right(px(4.))
                                .px(px(5.))
                                .rounded(t.metrics.radius_sm)
                                .bg(color)
                                .text_color(c.accent_text)
                                .text_size(t.metrics.text_xs)
                                .flex()
                                .gap(px(3.))
                                .child(div().font_family(icons::FONT).child(glyph))
                                .child(word),
                        )
                    })
                    .when_some(alpha.filter(|a| *a != Alpha::Opaque), |d, a| {
                        d.child(div().absolute().bottom(px(4.)).left(px(4.)).child(Badge::new(a.label()).color(c.info)))
                    }),
            )
            .child(Label::new(format!("{author} · {when}")).small().truncate())
            .child(Label::faint(if room.is_empty() { caption } else { format!("{room} · {caption}") }).small().truncate())
            .into_any_element()
    }

    /// Whether `item` is newer than what the owner has seen (the store keeps the mark; the newest live items are new).
    fn is_unseen(&self, item: &MediaItem, cx: &App) -> bool {
        let s = self.store.read(cx);
        let n = s.media_new_count(item.category);
        s.media_items(item.category).iter().filter(|i| i.live).take(n).any(|i| i.id() == item.id())
    }
}

/// The height of a line of small text ([`Label::small`]).
pub(crate) fn small_line(cx: &App) -> f32 { (f32::from(cx.theme().metrics.text_sm) * std::f32::consts::GOLDEN_RATIO).floor() }

/// A notice: glyph, title, detail.
fn notice(icon: &'static str, title: &str, detail: &str, cx: &App) -> Div {
    let t = cx.theme();
    div()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .p(px(24.))
        .child(div().font_family(icons::FONT).text_size(px(28.)).text_color(t.colors.text_faint).child(icon))
        .child(Label::new(title.to_string()).bold())
        .when(!detail.is_empty(), |d| d.child(Label::faint(detail.to_string()).small()))
}

/// A [`notice`] in the middle of its place, which scrolls when it is too low for it.
pub(crate) fn empty(icon: &'static str, title: &str, detail: &str, cx: &App) -> AnyElement {
    let words = notice(icon, title, detail, cx).debug_selector(|| "gallery-empty".into()).min_h_full();
    div().size_full().scroll_y("gallery-empty").child(words).into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alpha_scan_counts_see_through_pixels() {
        assert_eq!(alpha_of(&[1, 2, 3, 255, 4, 5, 6, 255]), Alpha::Opaque);
        assert_eq!(alpha_of(&[]), Alpha::Opaque);
        assert_eq!(alpha_of(&[0, 0, 0, 0, 0, 0, 0, 255]), Alpha::Transparent { percent: 50 });
        // Near-opaque noise does not count; one clear pixel in many still shows (at least 1%).
        let mut px = [9u8, 9, 9, 252].repeat(1000);
        assert_eq!(alpha_of(&px), Alpha::Opaque);
        px[3] = 0;
        assert_eq!(alpha_of(&px), Alpha::Transparent { percent: 1 });
    }

    #[test]
    fn shrinking_averages_and_keeps_the_aspect() {
        let src = [[0u8, 0, 0, 0], [200, 100, 50, 255]].concat().repeat(4); // 4x2, columns alternate
        let (out, w, h) = shrink_bgra(&src, 4, 2, 2);
        assert_eq!((w, h), (2, 1));
        assert_eq!(&out[..4], &[100, 50, 25, 127]);
        let (same, w, h) = shrink_bgra(&src, 4, 2, 8);
        assert_eq!((same.len(), w, h), (src.len(), 4, 2));
    }
}
