//! The card a book opens into and the "add a skill" popover. Both are the app's ordinary surfaces: rounded, a hairline
//! border, normal text on `elevated`, kit buttons and chips. Nothing here is drawn by hand except a small swatch of
//! the book in the card header, which links the card to the book it came from.

use super::book::{glyph_of, grad90};
use super::model::{Risk, SkillState, SkillView};
use super::palette::{self, black};
use super::shelf::{Shelf, ShelfEvent};
use crate::button::{Button, ButtonSize, ButtonVariant, IconButton};
use crate::copy_button::CopyButton;
use crate::display::Chip;
use crate::risk_badge::{Risk as BadgeRisk, RiskBadge};
use crate::scroll::ScrollExt;
use gpui::prelude::*;
use gpui::*;
use mlc_ui_theme::{Appearance, Theme, icons};

/// Debug selectors of the card's scrolling body and of the content inside it (`VisualTestContext::debug_bounds`).
pub(crate) const CARD_BODY_SELECTOR: &str = "skill-card-body";
pub(crate) const CARD_CONTENT_SELECTOR: &str = "skill-card-content";

fn badge_risk(r: Risk) -> BadgeRisk {
    match r {
        Risk::Harmless => BadgeRisk::Harmless,
        Risk::Caution => BadgeRisk::Caution,
        Risk::Harmful => BadgeRisk::Harmful,
    }
}

fn state_color(t: &Theme, s: SkillState, risk: Risk) -> Hsla {
    let c = &t.colors;
    if s == SkillState::Blocked || risk == Risk::Harmful {
        return c.danger;
    }
    match s {
        SkillState::Loaded => c.success,
        SkillState::Held | SkillState::Proposed => c.warning,
        SkillState::Denied => c.text_faint,
        _ => c.text_muted,
    }
}

fn section(t: &Theme, title: &'static str) -> Div {
    div().flex().flex_col().gap(px(6.)).child(
        div().text_size(t.metrics.text_xs).font_weight(FontWeight::SEMIBOLD).text_color(t.colors.text_faint).child(title.to_uppercase()),
    )
}

/// The small book at the card's head: the same colours and glyph as on the shelf.
fn swatch(t: &Theme, sk: &SkillView) -> Div {
    let k = palette::colors(t, palette::tone_of(sk, super::look::hash_str(&sk.name)));
    div()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .w(px(30.))
        .h(px(40.))
        .rounded_tl(t.radius(px(7.)))
        .rounded_tr(t.radius(px(7.)))
        .rounded_bl(px(2.))
        .rounded_br(px(2.))
        .bg(grad90(k.lit, k.shade))
        .border_1()
        .border_color(k.edge)
        .shadow(vec![BoxShadow::new(px(0.), px(2.), k.shadow).blur_radius(px(4.))])
        .font_family(icons::FONT)
        .text_size(px(16.))
        .text_color(k.glyph)
        .child(glyph_of(sk))
}

pub fn card_overlay(shelf: &Shelf, sel: usize, t: &Theme, cx: &mut Context<Shelf>) -> impl IntoElement {
    let sk = shelf.skills[sel].clone();
    let c = &t.colors;
    let cw = 440.0f32.min(shelf.width - 24.0).max(250.0);
    let max_h = (shelf.height - 24.0).max(200.0);
    let id = sk.id.clone();
    let tint = state_color(t, sk.state, sk.risk);

    let head = div()
        .flex()
        .items_center()
        .gap(px(12.))
        .child(swatch(t, &sk))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(5.))
                .child(div().truncate().text_size(t.metrics.text_lg).font_weight(FontWeight::SEMIBOLD).text_color(c.text).child(sk.name.clone()))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .child(Chip::new(sk.state.label()).color(tint))
                        .child(RiskBadge::new(badge_risk(sk.risk))),
                ),
        )
        .child(IconButton::new("close-card", icons::CLOSE).tooltip("Close").on_click(cx.listener(|s, _, _, cx| s.select(None, cx))));

    let mut body = div()
        .flex()
        .flex_col()
        .gap(px(14.))
        .child(div().text_size(t.metrics.text_sm).line_height(px(19.)).text_color(c.text_muted).child(sk.state.explain()))
        .child(div().text_size(t.metrics.text_base).line_height(px(21.)).text_color(c.text).child(sk.description.clone()));

    let mut notes = section(t, "What the scan found");
    if sk.findings.is_empty() {
        notes = notes.child(div().text_size(t.metrics.text_sm).text_color(c.text_faint).child("Nothing found yet."));
    }
    for f in &sk.findings {
        let (glyph, col) = match f.severity {
            Risk::Harmless => (icons::CHECK, c.success),
            Risk::Caution => (icons::WARNING, c.warning),
            Risk::Harmful => (icons::ERROR, c.danger),
        };
        notes = notes.child(
            div()
                .flex()
                .items_start()
                .gap(px(8.))
                .child(div().flex_none().mt(px(2.)).font_family(icons::FONT).text_size(px(14.)).text_color(col).child(glyph))
                .child(div().flex_1().min_w_0().text_size(t.metrics.text_sm).line_height(px(19.)).text_color(c.text).child(f.text.clone())),
        );
    }
    body = body.child(notes);
    if !sk.commands.is_empty() {
        let mut cmds = section(t, "Commands");
        for (i, cmd) in sk.commands.iter().enumerate() {
            cmds = cmds.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .h(px(28.))
                    .pl(px(10.))
                    .pr(px(2.))
                    .rounded(t.metrics.radius_sm)
                    .bg(c.code_bg)
                    .border_1()
                    .border_color(c.border)
                    .child(div().flex_1().min_w_0().truncate().font_family(t.fonts.mono.clone()).text_size(t.metrics.text_xs).text_color(c.code_text).child(cmd.clone()))
                    .child(CopyButton::new(("copy-cmd", i), cmd.clone()).tooltip("Copy command")),
            );
        }
        body = body.child(cmds);
    }


    body = body.child(section(t, "Source").child(div().font_family(t.fonts.mono.clone()).text_size(t.metrics.text_xs).text_color(c.text_muted).child(sk.source.clone())));

    let mut actions = div().flex().flex_wrap().items_center().justify_end().gap(px(8.));
    if sk.can_deny() {
        let id = id.clone();
        actions = actions.child(Button::subtle("deny", "Deny").on_click(cx.listener(move |_, _, _, cx| cx.emit(ShelfEvent::Deny(id.clone())))));
    }
    if sk.can_approve() {
        let id = id.clone();
        actions = actions.child(Button::primary("approve", "Approve").icon(icons::CHECK).on_click(cx.listener(move |_, _, _, cx| cx.emit(ShelfEvent::Approve(id.clone())))));
    }
    if sk.can_load() {
        let id = id.clone();
        actions = actions
            .child(div().flex_1().text_size(t.metrics.text_xs).text_color(c.text_faint).child("Loading cannot be undone."))
            .child(Button::primary("load", "Load\u{2026}").on_click(cx.listener(move |_, _, _, cx| cx.emit(ShelfEvent::Load(id.clone())))));
    }
    if sk.can_override() {
        let id = id.clone();
        actions = actions
            .child(div().flex_1().text_size(t.metrics.text_xs).text_color(c.text_faint).child("You type the name to confirm."))
            .child(Button::danger("override", "Override\u{2026}").on_click(cx.listener(move |_, _, _, cx| cx.emit(ShelfEvent::Override(id.clone())))));
    }

    let dark = t.appearance == Appearance::Dark;
    // The scrim is modal: it occludes the shelf behind it, so the wheel over the dimmed books scrolls neither the
    // rows nor the panel around the shelf (and they do not light up under the pointer either). A click on it still
    // closes the card.
    div()
        .id("card-backdrop")
        .occlude()
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(c.background.opacity(if dark { 0.62 } else { 0.55 }))
        .on_click(cx.listener(|s, _, _, cx| s.select(None, cx)))
        .child(
            div()
                .id("skill-card")
                .occlude()
                .role(Role::Dialog)
                .aria_label(SharedString::from(format!("Details of {}", sk.name)))
                .on_click(|_, _, cx| cx.stop_propagation())
                .w(px(cw))
                .max_h(px(max_h))
                .flex()
                .flex_col()
                .gap(px(14.))
                .p(px(16.))
                .rounded(t.metrics.radius_lg)
                .bg(c.elevated)
                .border_1()
                .border_color(c.border_strong)
                .shadow(vec![BoxShadow::new(px(0.), px(12.), black(if dark { 0.5 } else { 0.18 })).blur_radius(px(32.)), BoxShadow::new(px(0.), px(2.), black(if dark { 0.35 } else { 0.08 })).blur_radius(px(4.))])
                .child(head)
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .scroll_y("skill-card-body")
                        .debug_selector(|| CARD_BODY_SELECTOR.into())
                        .child(body.debug_selector(|| CARD_CONTENT_SELECTOR.into())),
                )
                .when(sk.can_approve() || sk.can_deny() || sk.can_load() || sk.can_override(), |d| d.child(actions)),
        )
}

const KINDS: [&str; 3] = ["Git URL", "owner/repo", "Folder"];
const HINTS: [&str; 3] = ["https://github.com/owner/repo.git", "owner/repo", "~/skills/my-skill"];

pub fn install_popover(shelf: &Shelf, t: &Theme, cx: &mut Context<Shelf>) -> impl IntoElement {
    let c = &t.colors;
    let p = shelf.anim.borrow().drawer.clamp(0.0, 1.0);
    let w = (shelf.width - 24.0).clamp(250.0, 400.0);
    let kind = shelf.install_kind;
    let dark = t.appearance == Appearance::Dark;
    let progress = shelf.install_progress;

    let mut seg = div().id("kind-seg").flex().items_center().gap(px(1.)).p(px(2.)).rounded(t.metrics.radius).bg(c.hover.opacity(0.6)).role(Role::RadioGroup).aria_label("Where the skill lives");
    for (i, label) in KINDS.iter().enumerate() {
        let active = i == kind;
        let (text, muted, hover, sel) = (c.text, c.text_muted, c.hover, c.selected);
        seg = seg.child(
            div()
                .id(("kind", i))
                .role(Role::RadioButton)
                .aria_label(SharedString::from(*label))
                .aria_selected(active)
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .h(px(24.))
                .px(px(8.))
                .rounded(t.metrics.radius_sm)
                .cursor_pointer()
                .text_size(t.metrics.text_xs)
                .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                .text_color(if active { text } else { muted })
                .when(active, |d| d.bg(sel))
                .when(!active, |d| d.hover(move |s| s.bg(hover).text_color(text)))
                .child(*label)
                .on_click(cx.listener(move |s, _, _, cx| {
                    s.install_kind = i;
                    cx.notify();
                })),
        );
    }

    let field: AnyElement = match shelf.install_field.clone() {
        Some(input) => div().w_full().child(input).into_any_element(),
        None => {
            let shown = if shelf.install_text.is_empty() { SharedString::from(HINTS[kind]) } else { shelf.install_text.clone() };
            div()
                .flex()
                .items_center()
                .h(px(34.))
                .px(px(10.))
                .rounded(t.metrics.radius)
                .bg(c.background.opacity(0.45))
                .border_1()
                .border_color(c.border_strong)
                .font_family(t.fonts.mono.clone())
                .text_size(t.metrics.text_sm)
                .text_color(if shelf.install_text.is_empty() { c.text_faint } else { c.text })
                .child(shown)
                .into_any_element()
        }
    };

    let bar = progress.map(|pr| {
        div().h(px(3.)).w_full().rounded_full().bg(c.border).overflow_hidden().child(div().h_full().w(relative(pr.clamp(0.05, 1.0))).rounded_full().bg(c.accent))
    });

    let card = div()
        .id("install-popover")
        .occlude()
        .role(Role::Dialog)
        .aria_label("Add a skill")
        .on_click(|_, _, cx| cx.stop_propagation())
        .absolute()
        .bottom(px(14.0 - (1.0 - p) * 10.0))
        .left(px(((shelf.width - w) * 0.5).max(0.0)))
        .w(px(w))
        .opacity(p)
        .flex()
        .flex_col()
        .gap(px(12.))
        .p(px(14.))
        .rounded(t.metrics.radius_lg)
        .bg(c.elevated)
        .border_1()
        .border_color(c.border_strong)
        .shadow(vec![BoxShadow::new(px(0.), px(12.), black(if dark { 0.5 } else { 0.18 })).blur_radius(px(32.)), BoxShadow::new(px(0.), px(2.), black(if dark { 0.35 } else { 0.08 })).blur_radius(px(4.))])
        .child(
            div()
                .flex()
                .items_center()
                .child(div().flex_1().text_size(t.metrics.text_base).font_weight(FontWeight::SEMIBOLD).text_color(c.text).child("Add a skill"))
                .child(IconButton::new("close-popover", icons::CLOSE).tooltip("Close").on_click(cx.listener(|s, _, _, cx| {
                    s.drawer_open = false;
                    cx.notify();
                }))),
        )
        .child(seg)
        .child(field)
        .when_some(bar, |d, b| d.child(b))
        .child(div().text_size(t.metrics.text_xs).line_height(px(16.)).text_color(c.text_faint).child(if progress.is_some() {
            "Fetching and scanning\u{2026}"
        } else {
            "It is read and scanned first. Nothing runs until you load it."
        }))
        .child(
            div()
                .flex()
                .justify_end()
                .gap(px(8.))
                .child(Button::ghost("cancel-install", "Cancel").on_click(cx.listener(|s, _, _, cx| {
                    s.drawer_open = false;
                    cx.notify();
                })))
                .child(Button::new("add-skill", "Add skill").variant(ButtonVariant::Primary).size(ButtonSize::Md).icon(icons::PLUS).on_click(cx.listener(|s, _, _, cx| {
                    let (k, src) = (s.install_kind, s.install_text.clone());
                    cx.emit(ShelfEvent::Install { kind: k, source: src });
                }))),
        );

    div()
        .id("popover-backdrop")
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .on_click(cx.listener(|s, _, _, cx| {
            s.drawer_open = false;
            cx.notify();
        }))
        .child(card)
}
