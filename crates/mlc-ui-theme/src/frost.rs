//! Frost: translucency, vibrancy and the dim behind popups.
//!
//! # Investigation (owner: "the original UI blurred behind Settings and popups; this one does not, and the
//! # main screen is a fully solid screen")
//!
//! What exists:
//! * The window is already opened with `WindowBackgroundAppearance::Blurred` (`mlc-ui-app/src/lib.rs`) and
//!   `appearance::apply` keeps it `Blurred` unless contrast / reduce transparency make it `Opaque`. On macOS gpui
//!   backs that with an `NSVisualEffectView` (`BlurredView`, material `UnderWindowBackground`, blending
//!   `BehindWindow`; `gpui_platform_macos/src/window.rs`, `blurred_view_init_with_frame`). It blurs the
//!   *desktop behind the window* only, and gpui strips its tint and saturation.
//! * The root paints the frame as `sidebar.opacity(0.84)` (`Theme::frame`), so the vibrancy was only ever visible
//!   as a 16 % bleed in the gutters between panes.
//! * [`frost`] is a full-window layer under each popup. By default it is a black shade (DECISION 110). The
//!   scene-readback blur is behind the default-off `frost-blur` feature; no `Cargo.toml` enables it.
//!
//! Why the owner sees neither blur nor transparency:
//! 1. Opaque panes. Every theme surface was an opaque `c(0x…)`, and the pane frames paint
//!    `colors.background` (`mlc-ui-workspace/src/dock.rs`, `widget.rs`), so nothing of the vibrant window showed
//!    through the content. That is the "fully solid screen".
//! 2. No in-window blur by default. `frost-blur` is off (decision 110: it needs gpui's `test-support`, a CPU
//!    readback with `waitUntilCompleted` per popup, and would add a stall to every dialog), so popups only get the
//!    shade. This is a deliberate default, not a path lost in the port; the git history has one frost commit
//!    (the Desktop Preview port) and I cannot tell whether the preview ran with the feature enabled.
//! 3. A GPUI limit. The scene has no backdrop-filter primitive (the only blur in the renderer is a box
//!    shadow's `blur_radius`), and the only real blur API is the window-level vibrancy above, which cannot see
//!    the window's own content. Blurring what is behind a dialog needs the readback hack of (2).
//!
//! What this module does about it (everything here is evidence-based; what only a real window can show is marked):
//! * [`Translucency`] holds the user's choices: window tint opacity, widget opacity and the blur switch.
//!   [`Theme::with_translucency`] makes the pane surfaces (`background`, `sidebar`) translucent by those amounts,
//!   so the macOS vibrancy shows through them. `surface`, `elevated` and `code_bg` stay opaque: menus, popovers,
//!   cards and code sit on top of text and must stay legible.
//! * Each theme has a floor ([`Translucency::floors`]) below which a choice is clamped, computed so that the
//!   body text tiers keep 4.5:1 against the worst possible desktop (white under a dark theme, black under a light
//!   one); `tests/blur.rs` re-derives that from the theme colors.
//! * [`ReduceEffects`] (reduce transparency, high contrast) forces everything opaque and the window `Opaque`.
//! * Blur off keeps translucency but asks for `WindowBackgroundAppearance::Transparent` (the desktop shows
//!   sharp); blur on is `Blurred`. See [`Translucency::window_background`].
//! * The dim behind popups is stronger than before ([`shade_for`]) because the content below is now see-through;
//!   with the `frost-blur` feature it additionally blurs the previous frame as before.
//!
//! Only a real window shows the vibrancy itself (no offscreen renderer has an `NSVisualEffectView`); offscreen
//! checks cover the alpha values and layering only.
//!
//! # The blur feature
//! Default build: shade only (a black tint; stronger with [`ReduceEffects`]). With the
//! `frost-blur` feature the layer also holds a single, reduced-resolution, blurred image of the
//! previous frame per open popup. GPUI redraws the preceding scene into its own target, without
//! ever reading the desktop: `Window::render_to_image` (gpui `test-support`) →
//! `MacWindow::render_to_image` → `MetalRenderer::render_to_image` (offscreen texture,
//! `waitUntilCompleted`, CPU readback). It needs `gpui_platform/test-support` too; without it (and
//! in tests, where `TestWindow` has no renderer) the readback fails and the layer stays shade-only.
//! The image is freed (`drop_image`) when the popup closes.
use crate::{Appearance, Theme};
use gpui::{prelude::*, *};

/// `ReduceEffects(true)` (high contrast / reduce transparency) turns the blur off and darkens
/// the shade instead. Installed by the app; absent means `false`.
pub struct ReduceEffects(pub bool);
impl Global for ReduceEffects {}

/// The person's transparency choices. Install it as a global (`cx.set_global`) and call
/// [`refresh_surfaces`]; values outside the theme's floors are clamped when applied, so a saved value can
/// never make text unreadable.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Translucency {
    /// Opacity of the window frame tint over the macOS vibrancy (1.0 = solid). The slider shows `1 - window`.
    pub window: f32,
    /// Opacity of the pane surfaces (`background`, `sidebar`).
    pub widget: f32,
    /// Blur the desktop behind the window (vibrancy). Off: the window is transparent but sharp.
    pub blur: bool,
}

impl Global for Translucency {}

impl Default for Translucency {
    fn default() -> Self {
        Self::default_for(Appearance::Dark)
    }
}

/// Lowest opacities a theme accepts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Floors {
    pub window: f32,
    pub widget: f32,
}

impl Translucency {
    /// What a theme is built with: translucent window frame, solid panes (what [`Theme::dark`] / [`Theme::light`]
    /// carry, so crates that only read colors see solid surfaces).
    pub const SOLID: Translucency = Translucency { window: 0.84, widget: 1.0, blur: true };

    /// The conservative defaults: a little see-through on dark, less on light (dark text suffers more).
    pub fn default_for(appearance: Appearance) -> Self {
        Translucency { window: 0.84, widget: if appearance == Appearance::Dark { 0.78 } else { 0.82 }, blur: true }
    }

    /// Lowest window / widget opacity per theme: body text (the tiers that pass 4.5:1 on the solid theme)
    /// keeps 4.5:1 against the worst desktop. Checked in `tests/blur.rs`.
    pub fn floors(appearance: Appearance) -> Floors {
        match appearance {
            Appearance::Dark => Floors { window: 0.60, widget: 0.60 },
            Appearance::Light => Floors { window: 0.70, widget: 0.80 },
        }
    }

    /// The values a theme of `appearance` will use: non-finite numbers fall back to the default, everything is
    /// clamped between the floor and 1.
    pub fn clamped(self, appearance: Appearance) -> Self {
        let d = Self::default_for(appearance);
        let f = Self::floors(appearance);
        let fix = |v: f32, default: f32, floor: f32| if v.is_finite() { v.clamp(floor, 1.) } else { default };
        Translucency { window: fix(self.window, d.window, f.window), widget: fix(self.widget, d.widget, f.widget), blur: self.blur }
    }

    /// Fully solid, no vibrancy: what Reduce Effects forces.
    pub const OPAQUE: Translucency = Translucency { window: 1.0, widget: 1.0, blur: false };

    /// The window background to ask the OS for.
    pub fn window_background(self, reduced: bool) -> WindowBackgroundAppearance {
        if reduced {
            WindowBackgroundAppearance::Opaque
        } else if self.blur {
            WindowBackgroundAppearance::Blurred
        } else {
            WindowBackgroundAppearance::Transparent
        }
    }
}

impl Theme {
    /// This theme with the pane surfaces made translucent by `tr` (clamped to the floors), or solid when
    /// `reduced` (Reduce Effects). Idempotent: alpha is set from the solid base color, never multiplied.
    pub fn with_translucency(mut self, tr: Translucency, reduced: bool) -> Self {
        let tr = if reduced { Translucency::OPAQUE } else { tr.clamped(self.appearance) };
        for color in [&mut self.colors.background, &mut self.colors.sidebar] {
            color.a = tr.widget;
        }
        self.translucency = tr;
        self
    }
}

/// Re-derive the theme's surfaces from the [`Translucency`] global (default if absent) and [`ReduceEffects`].
/// Call after anything that replaced the `Theme` global (zoom, contrast) or changed either input.
pub fn refresh_surfaces(cx: &mut App) {
    let Some(theme) = cx.try_global::<Theme>().cloned() else { return };
    let reduced = cx.try_global::<ReduceEffects>().is_some_and(|r| r.0);
    let tr = cx.try_global::<Translucency>().copied().unwrap_or_else(|| Translucency::default_for(theme.appearance));
    cx.set_global(theme.with_translucency(tr, reduced));
}

/// Opacity of the black dim under a popup at `priority` (9 and 10: dialogs and Settings; others: popovers
/// and menus). Stronger than a plain dim would need to be because the surfaces below are translucent, and
/// stronger still when Reduce Effects removed the vibrancy.
pub fn shade_for(priority: usize, reduced: bool) -> f32 {
    if reduced {
        0.5
    } else if priority == 9 || priority == 10 {
        0.42
    } else {
        0.18
    }
}

/// What goes behind a popup that has no layer of its own (menus, popovers, the launcher): [`frost`], which also keeps the
/// pointer from what it dims.
///
/// The dim alone is only paint: the wheel would still scroll the widgets and the dock behind it, the pointer would light
/// them up, and the press that closes the popup would also press what is there (the title that opened the popup would open
/// it again). The popup closes itself on a press outside it: `on_mouse_down_out` goes by where the press is, not by what it
/// hits. Below `bottom` everything stays sharp and in use.
///
/// Dialogs that close on a press beside them have a layer with that press on it, and take the bare [`frost`].
pub fn backdrop(priority: usize, bottom: Option<Pixels>) -> AnyElement {
    layer(Frost { priority, bottom, blocks: true })
}

/// Place just below a deferred popup: `priority` is the layer's `deferred` priority, typically
/// one less than the popup's (it also keys the per-popup snapshot). The editor can remain sharp below `bottom`.
pub fn frost(priority: usize, bottom: Option<Pixels>) -> AnyElement {
    layer(Frost { priority, bottom, blocks: false })
}

fn layer(frost: Frost) -> AnyElement {
    let priority = frost.priority;
    deferred(anchored().position_mode(AnchoredPositionMode::Window).position(point(px(0.), px(0.))).child(frost))
        .priority(priority)
        .into_any_element()
}

#[derive(IntoElement)]
struct Frost {
    priority: usize,
    bottom: Option<Pixels>,
    /// It occludes what it covers.
    blocks: bool,
}

impl RenderOnce for Frost {
    fn render(self, w: &mut Window, cx: &mut App) -> impl IntoElement {
        let size = w.viewport_size();
        let reduced = cx.try_global::<ReduceEffects>().is_some_and(|r| r.0);
        let layer = div()
            .relative()
            .overflow_hidden()
            .when(self.blocks, |d| d.debug_selector(|| "popover-dim".into()).occlude())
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
        let shade = shade_for(self.priority, reduced);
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
