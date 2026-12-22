//! The "Apply new UI" card and the "UI rolled back" toast line.
//!
//! One global [`SystemOverlay`] entity; the app renders it once in its root
//! view (`.child(mlc_ui_system::overlay(cx))`). It draws as a deferred,
//! window-anchored element in the bottom-right corner, so where it sits in
//! the tree does not matter. It sits above the app's status bar
//! ([`status_bar_height`]) unless the app asks for another inset
//! ([`SystemOverlay::set_bottom_inset`], e.g. while a bottom drawer is open).
//! It re-renders only when the candidate build, the rollback notice or the
//! inset changes.

use crate::format::format_duration_ms;
use crate::glyph;
use gpui::prelude::*;
use gpui::{
    Anchor, AnchoredPositionMode, App, Context, Entity, FontWeight, Global, MouseButton, Pixels, Subscription,
    Window, anchored, deferred, div, point, px,
};
use mlc_protocol::now_ms;
use mlc_protocol::subzero::UiBuild;
use mlc_ui_kit::{Button, ButtonSize, IconButton, icons};
use mlc_ui_state::{AppStore, RollbackNotice};
use mlc_ui_theme::{ActiveTheme, Theme};

/// Width of the card.
const CARD_WIDTH: f32 = 380.;
/// Gap between the card and the window's right edge / the status bar.
const MARGIN: f32 = 12.;

/// Height of the app's status bar for `theme` (the Desktop Preview bar is one control
/// high plus 5 px). The overlay keeps its card above it.
pub fn status_bar_height(theme: &Theme) -> Pixels { theme.metrics.control_height() + px(5.) }

pub struct SystemOverlay {
    store: Entity<AppStore>,
    candidate: Option<UiBuild>,
    rollback: Option<RollbackNotice>,
    /// Build an Apply was sent for (the UI restarts shortly after).
    applying: Option<String>,
    error: Option<String>,
    /// Distance kept free at the bottom of the window (`None`: the status bar).
    bottom_inset: Option<Pixels>,
    _sub: Subscription,
}

struct GlobalSystemOverlay(Entity<SystemOverlay>);
impl Global for GlobalSystemOverlay {}

impl SystemOverlay {
    fn new(cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let (candidate, rollback) = Self::snapshot(store.read(cx));
        let sub = cx.observe(&store, |this, store, cx| {
            let (candidate, rollback) = Self::snapshot(store.read(cx));
            if candidate != this.candidate || rollback != this.rollback {
                if candidate.as_ref().map(|b| &b.id) != this.applying.as_ref() {
                    this.applying = None;
                    this.error = None;
                }
                this.candidate = candidate;
                this.rollback = rollback;
                cx.notify();
            }
        });
        Self { store, candidate, rollback, applying: None, error: None, bottom_inset: None, _sub: sub }
    }

    fn snapshot(s: &mlc_ui_state::StoreState) -> (Option<UiBuild>, Option<RollbackNotice>) {
        (s.subzero.candidate_build().cloned(), s.subzero.rollback.clone())
    }

    /// The candidate build the card shows, if any.
    pub fn candidate(&self) -> Option<&UiBuild> { self.candidate.as_ref() }

    /// The rollback notice shown, if any.
    pub fn rollback(&self) -> Option<&RollbackNotice> { self.rollback.as_ref() }

    pub fn is_visible(&self) -> bool { self.candidate.is_some() || self.rollback.is_some() }

    /// Keep `inset` free at the bottom of the window (status bar plus, e.g., an open
    /// terminal drawer). `None` restores the default: the status bar ([`status_bar_height`]).
    pub fn set_bottom_inset(&mut self, inset: Option<Pixels>, cx: &mut Context<Self>) {
        if self.bottom_inset != inset {
            self.bottom_inset = inset;
            if self.is_visible() {
                cx.notify();
            }
        }
    }

    /// The space kept free at the bottom of the window for `theme`.
    pub fn bottom_inset(&self, theme: &Theme) -> Pixels { self.bottom_inset.unwrap_or_else(|| status_bar_height(theme)) }

    /// "Apply": make the candidate current (sub-zero restarts the UI).
    pub fn apply(&mut self, cx: &mut Context<Self>) {
        let Some(b) = self.candidate.clone() else { return };
        if self.applying.as_ref() == Some(&b.id) {
            return;
        }
        self.applying = Some(b.id.clone());
        self.error = None;
        let task = self.store.update(cx, |s, cx| s.ui_apply(b.id.clone(), cx));
        cx.spawn(async move |this, cx| {
            if let Err(e) = task.await {
                let _ = this.update(cx, |o, cx| {
                    o.applying = None;
                    o.error = Some(e);
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }

    /// "Dismiss": hide the card for this candidate.
    pub fn dismiss(&mut self, cx: &mut Context<Self>) {
        let Some(b) = self.candidate.as_ref() else { return };
        let id = b.id.clone();
        self.store.update(cx, |s, cx| s.ui_dismiss(&id, cx));
    }

    pub fn dismiss_rollback(&mut self, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| s.dismiss_rollback_notice(cx));
    }
}

impl Render for SystemOverlay {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.is_visible() {
            return div().into_any_element();
        }
        let t = cx.theme().clone();
        let c = &t.colors;
        let now = now_ms();
        let viewport = window.viewport_size();
        // The card is as wide as it wants to be unless the window is narrower: then it keeps its
        // margins (a card wider than the window runs off the edge, taking its buttons with it).
        let width = px(CARD_WIDTH).min((viewport.width - px(2. * MARGIN)).max(px(0.)));

        let toast = self.rollback.as_ref().map(|r| {
            div()
                .id("sz-rollback-toast")
                .debug_selector(|| "sz-rollback-toast".into())
                .role(gpui::Role::Alert)
                .flex()
                .items_center()
                .gap(px(10.))
                .w(width)
                .pl(px(12.))
                .pr(px(6.))
                .py(px(8.))
                .rounded(t.metrics.radius)
                .border_1()
                .border_color(c.border_strong)
                .bg(c.elevated)
                .shadow_lg()
                .text_size(t.metrics.text_sm)
                .child(glyph(icons::UNDO, px(16.)).text_color(c.warning))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .gap(px(2.))
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(format!("UI rolled back to {}", r.to)))
                        .child(div().text_size(t.metrics.text_xs).text_color(c.text_muted).child(r.reason.clone())),
                )
                .child(
                    IconButton::new("sz-rollback-dismiss", icons::CLOSE)
                        .size(ButtonSize::Sm)
                        .tooltip("Dismiss")
                        .on_click(cx.listener(|o, _, _, cx| o.dismiss_rollback(cx))),
                )
        });

        let card = self.candidate.as_ref().map(|b| {
            let applying = self.applying.as_ref() == Some(&b.id);
            let age = format_duration_ms(now.saturating_sub(b.created_ms));
            div()
                .id("sz-apply-ui")
                .debug_selector(|| "sz-apply-ui".into())
                .role(gpui::Role::Dialog)
                .aria_label("New UI build ready")
                .flex()
                .flex_col()
                .gap(px(12.))
                .w(width)
                .p(px(14.))
                .rounded(t.metrics.radius_lg)
                .border_1()
                .border_color(c.border_strong)
                .bg(c.elevated)
                .shadow_lg()
                .child(
                    div()
                        .flex()
                        .items_start()
                        .gap(px(12.))
                        .child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_center()
                                .size(px(32.))
                                .rounded(t.metrics.radius)
                                .bg(c.accent.opacity(0.11))
                                .text_color(c.accent)
                                .child(glyph(icons::SPARK, px(18.))),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.))
                                        .child(div().flex_1().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child("New UI build ready"))
                                        .child(
                                            div()
                                                .flex_none()
                                                .text_size(t.metrics.text_xs)
                                                .text_color(c.text_faint)
                                                .child(format!("staged {age} ago")),
                                        ),
                                )
                                .when_some(b.note.clone(), |d, note| d.child(div().text_size(t.metrics.text_sm).child(note)))
                                .child(
                                    div()
                                        .text_size(t.metrics.text_xs)
                                        .text_color(c.text_muted)
                                        .child(format!(
                                            "Build {}. The UI restarts; agents keep running. A crash within 30 s rolls back automatically.",
                                            b.id
                                        )),
                                ),
                        ),
                )
                .when_some(self.error.clone(), |d, e| {
                    d.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(t.metrics.text_xs)
                            .text_color(c.danger)
                            .child(glyph(icons::WARNING, px(14.)))
                            .child(div().flex_1().min_w_0().child(mlc_ui_kit::select::words("overlay-error", e))),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(div().flex_1())
                        .child(
                            Button::subtle("sz-apply-dismiss", "Dismiss")
                                .size(ButtonSize::Sm)
                                .on_click(cx.listener(|o, _, _, cx| o.dismiss(cx))),
                        )
                        .child(
                            div().flex_none().debug_selector(|| "sz-apply-go".into()).child(
                                Button::primary("sz-apply-go", if applying { "Applying…" } else { "Apply" })
                                    .size(ButtonSize::Sm)
                                    .disabled(applying)
                                    .on_click(cx.listener(|o, _, _, cx| o.apply(cx))),
                            ),
                        ),
                )
        });

        deferred(
            anchored()
                .position_mode(AnchoredPositionMode::Window)
                .anchor(Anchor::BottomRight)
                .position(point(viewport.width - px(MARGIN), viewport.height - self.bottom_inset(&t) - px(MARGIN)))
                .child(
                    div()
                        .id("sz-overlay")
                        .occlude()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .flex()
                        .flex_col()
                        .items_end()
                        .gap(px(8.))
                        .font(t.ui_font())
                        .text_color(c.text)
                        .text_size(t.metrics.text_base)
                        .children(toast)
                        .children(card),
                ),
        )
        .priority(8)
        .into_any_element()
    }
}

pub(crate) fn overlay_entity(cx: &mut App) -> Entity<SystemOverlay> {
    if let Some(g) = cx.try_global::<GlobalSystemOverlay>() {
        return g.0.clone();
    }
    let e = cx.new(SystemOverlay::new);
    cx.set_global(GlobalSystemOverlay(e.clone()));
    e
}

/// The overlay entity for the app's root view: render it once
/// (`.child(mlc_ui_system::overlay(cx))`). Requires [`AppStore::init`].
pub fn overlay(cx: &mut App) -> Entity<SystemOverlay> { overlay_entity(cx) }
