//! The "Apply new UI" card and the "UI rolled back" toast line.
//!
//! One global [`SystemOverlay`] entity; the app renders it once in its root
//! view (`.child(mlc_ui_system::overlay(cx))`). It draws as a deferred,
//! window-anchored element in the bottom-right corner, so where it sits in
//! the tree does not matter. It re-renders only when the candidate build or
//! the rollback notice changes.

use crate::format::format_duration_ms;
use gpui::prelude::*;
use gpui::{
    Anchor, AnchoredPositionMode, App, Context, Entity, FontWeight, Global, MouseButton, Subscription,
    Window, anchored, deferred, div, point, px,
};
use mlc_protocol::now_ms;
use mlc_protocol::subzero::UiBuild;
use mlc_ui_kit::{Button, ButtonSize, IconButton, icons};
use mlc_ui_state::{AppStore, RollbackNotice};
use mlc_ui_theme::ActiveTheme;

/// Width of the card.
const CARD_WIDTH: f32 = 380.;

pub struct SystemOverlay {
    store: Entity<AppStore>,
    candidate: Option<UiBuild>,
    rollback: Option<RollbackNotice>,
    /// Build an Apply was sent for (the UI restarts shortly after).
    applying: Option<String>,
    error: Option<String>,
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
        Self { store, candidate, rollback, applying: None, error: None, _sub: sub }
    }

    fn snapshot(s: &mlc_ui_state::StoreState) -> (Option<UiBuild>, Option<RollbackNotice>) {
        (s.subzero.candidate_build().cloned(), s.subzero.rollback.clone())
    }

    /// The candidate build the card shows, if any.
    pub fn candidate(&self) -> Option<&UiBuild> { self.candidate.as_ref() }

    /// The rollback notice shown, if any.
    pub fn rollback(&self) -> Option<&RollbackNotice> { self.rollback.as_ref() }

    pub fn is_visible(&self) -> bool { self.candidate.is_some() || self.rollback.is_some() }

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

        let toast = self.rollback.as_ref().map(|r| {
            div()
                .id("sz-rollback-toast")
                .flex()
                .items_center()
                .gap(px(8.))
                .w(px(CARD_WIDTH))
                .px(px(10.))
                .py(px(8.))
                .rounded(t.metrics.radius)
                .border_1()
                .border_color(c.warning.opacity(0.7))
                .bg(c.elevated)
                .shadow_lg()
                .text_size(t.metrics.text_sm)
                .child(div().text_color(c.warning).child(icons::WARNING))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(format!("UI rolled back to {}: {}", r.to, r.reason)),
                )
                .child(
                    IconButton::new("sz-rollback-dismiss", icons::CLOSE)
                        .size(ButtonSize::Xs)
                        .tooltip("Dismiss")
                        .on_click(cx.listener(|o, _, _, cx| o.dismiss_rollback(cx))),
                )
        });

        let card = self.candidate.as_ref().map(|b| {
            let applying = self.applying.as_ref() == Some(&b.id);
            let age = format_duration_ms(now.saturating_sub(b.created_ms));
            div()
                .id("sz-apply-ui")
                .flex()
                .flex_col()
                .gap(px(8.))
                .w(px(CARD_WIDTH))
                .p(px(12.))
                .rounded(t.metrics.radius_lg)
                .border_1()
                .border_color(c.accent.opacity(0.7))
                .bg(c.surface)
                .shadow_lg()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(div().text_color(c.accent).child(icons::SPARK))
                        .child(div().font_weight(FontWeight::SEMIBOLD).child("New UI build ready"))
                        .child(div().flex_1())
                        .child(div().text_size(t.metrics.text_xs).text_color(c.text_faint).child(format!("staged {age} ago"))),
                )
                .when_some(b.note.clone(), |d, note| d.child(div().text_size(t.metrics.text_sm).child(note)))
                .child(
                    div()
                        .text_size(t.metrics.text_xs)
                        .text_color(c.text_faint)
                        .child(format!(
                            "Build {}. The UI restarts; agents keep running. A crash within 30 s rolls back automatically.",
                            b.id
                        )),
                )
                .when_some(self.error.clone(), |d, e| d.child(div().text_size(t.metrics.text_xs).text_color(c.danger).child(e)))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(div().flex_1())
                        .child(
                            Button::ghost("sz-apply-dismiss", "Dismiss")
                                .size(ButtonSize::Sm)
                                .on_click(cx.listener(|o, _, _, cx| o.dismiss(cx))),
                        )
                        .child(
                            div().debug_selector(|| "sz-apply-go".into()).child(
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
                .position(point(viewport.width - px(16.), viewport.height - px(16.)))
                .child(
                    div()
                        .id("sz-overlay")
                        .occlude()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .flex()
                        .flex_col()
                        .items_end()
                        .gap(px(8.))
                        .text_color(c.text)
                        .font_family(t.fonts.ui.clone())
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
