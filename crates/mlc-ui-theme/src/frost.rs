//! Frost: a full-window layer just below a deferred popup that dims what's behind it.
//!
//! Default build: shade only (a black tint; stronger with [`ReduceEffects`]). With the
//! `frost-blur` feature the layer also holds a single, reduced-resolution, blurred image of the
//! previous frame per open popup. GPUI redraws the preceding scene into its own target, without
//! ever reading the desktop: `Window::render_to_image` (gpui `test-support`) →
//! `MacWindow::render_to_image` → `MetalRenderer::render_to_image` (offscreen texture,
//! `waitUntilCompleted`, CPU readback). It needs `gpui_platform/test-support` too; without it (and
//! in tests, where `TestWindow` has no renderer) the readback fails and the layer stays shade-only.
//! The image is freed (`drop_image`) when the popup closes.
use gpui::{prelude::*, *};

/// `ReduceEffects(true)` (high contrast / reduce transparency) turns the blur off and darkens
/// the shade instead. Installed by the app; absent means `false`.
pub struct ReduceEffects(pub bool);
impl Global for ReduceEffects {}

/// Place just below a deferred popup: `priority` is the layer's `deferred` priority, typically
/// one less than the popup's (it also keys the per-popup snapshot). The editor can remain sharp below `bottom`.
pub fn frost(priority: usize, bottom: Option<Pixels>) -> AnyElement {
    deferred(
        anchored()
            .position_mode(AnchoredPositionMode::Window)
            .position(point(px(0.), px(0.)))
            .child(Frost { priority, bottom }),
    )
    .priority(priority)
    .into_any_element()
}

#[derive(IntoElement)]
struct Frost {
    priority: usize,
    bottom: Option<Pixels>,
}

impl RenderOnce for Frost {
    fn render(self, w: &mut Window, cx: &mut App) -> impl IntoElement {
        let size = w.viewport_size();
        let reduced = cx.try_global::<ReduceEffects>().is_some_and(|r| r.0);
        let layer = div()
            .relative()
            .overflow_hidden()
            .w(size.width)
            .h(self.bottom.unwrap_or(size.height).clamp(px(0.), size.height));
        #[cfg(feature = "frost-blur")]
        let layer = if !reduced {
            use std::sync::Arc;
            let state = w.use_keyed_state(
                ("frozen-scene", self.priority),
                cx,
                |w, cx: &mut Context<Option<Arc<RenderImage>>>| {
                    cx.on_release(|snapshot, cx| {
                        if let Some(image) = snapshot.take() {
                            cx.drop_image(image, None);
                        }
                    })
                    .detach();
                    let scene = w.render_to_image().ok()?;
                    let (width, height) = (scene.size().width.0 as usize, scene.size().height.0 as usize);
                    let step = (w.scale_factor() * 3.).round().clamp(3., 8.) as usize;
                    let (cols, rows, data) = soften(scene.pixels(), width, height, step);
                    let frame = ImageFrame::from_bgra(cols as u32, rows as u32, data, std::time::Duration::ZERO).ok()?;
                    Some(Arc::new(RenderImage::from_frames([frame])))
                },
            );
            if let Some(image) = state.read(cx).clone() {
                layer.child(
                    img(image)
                        .absolute()
                        .top_0()
                        .left_0()
                        .w(size.width)
                        .h(size.height)
                        .object_fit(ObjectFit::Fill),
                )
            } else {
                layer
            }
        } else {
            layer
        };
        let shade = if reduced {
            0.40
        } else if self.priority == 9 || self.priority == 10 {
            0.32
        } else {
            0.15
        };
        layer.child(div().absolute().inset_0().bg(black().opacity(shade)))
    }
}

#[cfg(any(feature = "frost-blur", test))]
fn soften(source: &[[u8; 4]], width: usize, height: usize, step: usize) -> (usize, usize, Vec<u8>) {
    let cols = width.div_ceil(step);
    let rows = height.div_ceil(step);
    let mut low = vec![[0u8; 4]; cols * rows];
    // Area average first so thin glyphs and marks don't alias into the blur.
    for (y, band) in source.chunks(width * step).enumerate() {
        for (x, out) in low[y * cols..][..cols].iter_mut().enumerate() {
            let mut sum = [0u32; 3];
            let start = x * step;
            let end = (start + step).min(width);
            for line in band.chunks_exact(width) {
                for p in &line[start..end] {
                    for k in 0..3 {
                        sum[k] += p[k] as u32;
                    }
                }
            }
            let count = ((end - start) * (band.len() / width)) as u32;
            for k in 0..3 {
                out[k] = (sum[k] / count) as u8;
            }
            out[3] = 255;
        }
    }
    let mut temp = low.clone();
    for vertical in [false, true] {
        for y in 0..rows {
            for x in 0..cols {
                let ix = y * cols + x;
                let a = if vertical {
                    y.saturating_sub(1) * cols + x
                } else {
                    y * cols + x.saturating_sub(1)
                };
                let b = if vertical {
                    (y + 1).min(rows - 1) * cols + x
                } else {
                    y * cols + (x + 1).min(cols - 1)
                };
                for k in 0..3 {
                    temp[ix][k] = ((low[a][k] as u16 + 2 * low[ix][k] as u16 + low[b][k] as u16) / 4) as u8;
                }
            }
        }
        std::mem::swap(&mut low, &mut temp);
    }
    (cols, rows, low.into_flattened())
}

#[cfg(test)]
mod tests {
    use super::soften;
    #[test]
    fn uneven_edges_are_opaque_and_keep_flat_colors() {
        let (w, h, p) = soften(&[[24, 32, 48, 111]; 35], 7, 5, 3);
        assert_eq!((w, h), (3, 2));
        assert!(p.as_chunks::<4>().0.iter().all(|v| *v == [24, 32, 48, 255]));
    }
    #[test]
    fn blur_is_symmetric_in_both_directions() {
        let mut src = [[0; 4]; 9];
        src[4] = [255; 4];
        let (_, _, p) = soften(&src, 3, 3, 1);
        assert!(p[16] > p[4] && p[4] > p[0]);
        assert_eq!(p[4], p[12]);
        assert_eq!(p[4], p[28]);
    }
}
