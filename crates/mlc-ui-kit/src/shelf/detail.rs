//! The pulled-out book (open book / index card), the install drawer (card-catalog drawer) and the
//! empty-shelf note. Text sits on a clean paper tone: skeuomorphic frame, readable content.

use super::book::{BRASS_DK, BRASS_HI, BRASS_LO, PAPER, alpha, black, lit, white};
use super::case::PLANK_FACE;
use super::look::HAND_FONT;
use super::model::{Risk, SkillState};
use super::pen::{Pen, grad, lg};
use super::shelf::{Shelf, ShelfEvent};
use gpui::*;
use mlc_ui_theme::Theme;
use std::sync::OnceLock;

pub const INK: Hsla = Hsla { h: 0.08, s: 0.45, l: 0.13, a: 1.0 };
pub const PEN_BLUE: Hsla = Hsla { h: 0.62, s: 0.55, l: 0.27, a: 1.0 };
const SERIF: &str = "Iowan Old Style";
const HAND: &str = "Bradley Hand";

fn paper_canvas(tex: &'static super::texture::Textures, edge_l: f32, edge_r: f32, radius: f32) -> impl IntoElement {
    canvas(|_, _, _| (), move |b, _, win, cx| {
        let mut p = Pen::new(win, cx, point(b.origin.x, b.origin.y + b.size.height), 0.0, 1.0);
        let (w, h) = (f32::from(b.size.width), f32::from(b.size.height));
        p.rect(0.0, 0.0, w, h, grad(180.0, PAPER, lit(PAPER, -0.04)), radius);
        p.texture(0.0, 0.0, w, h, &tex.fibre, 256.0, 256.0, (13.0, 7.0), radius);
        // page curl toward the gutter
        if edge_l > 0.0 {
            p.rect(0.0, 0.0, edge_l, h, grad(90.0, black(0.28), black(0.0)), radius);
        }
        if edge_r > 0.0 {
            p.rect(w - edge_r, 0.0, edge_r, h, grad(90.0, black(0.0), black(0.30)), radius);
        }
        p.inset_shadow(0.0, 0.0, w, h, radius, 0.0, 0.0, 3.0, 0.0, black(0.10));
    })
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

fn cover_canvas(tex: &'static super::texture::Textures, base: Hsla) -> impl IntoElement {
    canvas(|_, _, _| (), move |b, _, win, cx| {
        let mut p = Pen::new(win, cx, point(b.origin.x, b.origin.y + b.size.height), 0.0, 1.0);
        let (w, h) = (f32::from(b.size.width), f32::from(b.size.height));
        p.shadow(0.0, 0.0, w, h, 10.0, 0.0, -10.0, 26.0, 0.0, black(0.55));
        p.shadow(0.0, 0.0, w, h, 10.0, 0.0, -2.0, 4.0, 0.0, black(0.5));
        p.rect(0.0, 0.0, w, h, grad(160.0, lit(base, 0.06), lit(base, -0.08)), 10.0);
        p.texture(0.0, 0.0, w, h, &tex.leather, 128.0, 128.0, (3.0, 3.0), 10.0);
        p.rect_border(0.0, 0.0, w, h, hsla(0.0, 0.0, 0.0, 0.0), 10.0, 1.0, black(0.55));
        p.rect_border(5.0, 5.0, w - 10.0, h - 10.0, hsla(0.0, 0.0, 0.0, 0.0), 6.0, 0.8, hsla(0.125, 0.6, 0.62, 0.55)); // gold tooling
        // page block seen from the edge: stacked sheets
        for i in 0..4 {
            let o = 6.0 + i as f32 * 1.1;
            p.rect(o, o - 3.0 + 3.0 * 0.0, w - 2.0 * o, h - 2.0 * o + 2.0, lit(PAPER, -0.10 - i as f32 * 0.03), 4.0);
        }
    })
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

fn caps(t: &str, color: Hsla) -> Div {
    div().text_size(px(10.0)).font_weight(FontWeight::BOLD).text_color(color).child(t.to_uppercase()).tracking()
}
trait Tracking {
    fn tracking(self) -> Self;
}
impl Tracking for Div {
    fn tracking(self) -> Self {
        self
    }
}

fn stamp(text: &str, color: Hsla) -> Div {
    div()
        .px(px(7.0))
        .py(px(2.0))
        .border_2()
        .border_color(alpha(color, 0.85))
        .rounded(px(3.0))
        .text_size(px(10.5))
        .font_weight(FontWeight::BOLD)
        .text_color(alpha(color, 0.9))
        .child(text.to_uppercase())
}

fn tape(text: SharedString) -> impl IntoElement {
    div()
        .relative()
        .px(px(9.0))
        .py(px(4.0))
        .rounded(px(2.5))
        .bg(lg(180.0, hsla(0.0, 0.0, 0.20, 1.0), hsla(0.0, 0.0, 0.08, 1.0)))
        .border_1()
        .border_color(black(0.7))
        .shadow(vec![BoxShadow::new(px(0.), px(1.), white(0.35)), BoxShadow::new(px(0.), px(1.), white(0.18)).inset()])
        .font_family("Geist Mono")
        .text_size(px(11.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(white(0.92))
        .child(text)
}

fn note(sev: Risk, text: SharedString) -> impl IntoElement {
    let mark = match sev {
        Risk::Harmless => "✓ ",
        Risk::Caution => "! ",
        Risk::Harmful => "✗ ",
    };
    let line = div().font_family(HAND).text_size(px(15.0)).text_color(PEN_BLUE).line_height(px(21.0));
    match sev {
        Risk::Harmless => line.child(format!("{mark}{text}")),
        // amber highlighter pen
        Risk::Caution => line.child(div().px(px(3.0)).rounded(px(3.0)).bg(hsla(0.13, 0.95, 0.60, 0.42)).child(format!("{mark}{text}"))),
        // red pen, underlined twice
        Risk::Harmful => line.child(div().border_b_2().border_color(hsla(0.995, 0.8, 0.45, 0.85)).text_color(hsla(0.99, 0.7, 0.34, 1.0)).child(format!("{mark}{text}"))),
    }
}

pub fn phys_button(id: &'static str, label: &str, hue: Hsla, enabled: bool) -> Stateful<Div> {
    let (top, bot, edge) = (lit(hue, 0.13), lit(hue, -0.07), lit(hue, -0.26));
    let b = div()
        .id(id)
        .h(px(34.0))
        .px(px(20.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(9.0))
        .bg(lg(180.0, top, bot))
        .border_1()
        .border_color(edge)
        .text_size(px(13.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(white(0.97))
        .child(label.to_string())
        .aria_label(SharedString::from(label.to_string()));
    if enabled {
        b.cursor_pointer()
            .role(Role::Button)
            .shadow(vec![
                BoxShadow::new(px(0.), px(3.), lit(hue, -0.32)),
                BoxShadow::new(px(0.), px(6.), black(0.40)).blur_radius(px(6.)),
                BoxShadow::new(px(0.), px(1.), white(0.50)).inset(),
            ])
            .hover(move |s| s.bg(lg(180.0, lit(top, 0.05), lit(bot, 0.05))))
            .active(move |s| s.mt(px(2.0)).shadow(vec![BoxShadow::new(px(0.), px(1.), lit(hue, -0.32)), BoxShadow::new(px(0.), px(2.), black(0.4)).blur_radius(px(2.)), BoxShadow::new(px(0.), px(2.), black(0.25)).inset()]))
    } else {
        b.opacity(0.42).bg(lg(180.0, hsla(0.08, 0.05, 0.62, 1.0), hsla(0.08, 0.05, 0.48, 1.0))).shadow(vec![BoxShadow::new(px(0.), px(1.), black(0.3))])
    }
}

pub fn detail_overlay(shelf: &Shelf, sel: usize, t: &Theme, cx: &mut Context<Shelf>) -> impl IntoElement {
    let sk = shelf.skills[sel].clone();
    let look = &shelf.looks[sel];
    let tex = shelf.tex;
    let wide = shelf.width >= 560.0;
    let cw = if wide { 640.0f32.min(shelf.width - 28.0) } else { (shelf.width - 20.0).max(240.0) };
    let state_col = match sk.state {
        SkillState::Loaded => hsla(0.12, 0.7, 0.32, 1.0),
        SkillState::Held => hsla(0.08, 0.7, 0.35, 1.0),
        SkillState::Denied | SkillState::Blocked => hsla(0.995, 0.7, 0.38, 1.0),
        _ => hsla(0.58, 0.5, 0.30, 1.0),
    };
    let risk_col = match sk.risk {
        Risk::Harmless => hsla(0.36, 0.55, 0.26, 1.0),
        Risk::Caution => hsla(0.08, 0.85, 0.34, 1.0),
        Risk::Harmful => hsla(0.995, 0.75, 0.38, 1.0),
    };
    let id = sk.id.clone();
    let (can_a, can_d, can_l) = (sk.can_approve(), sk.can_deny(), sk.can_load());

    let head = div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(div().font_family(SERIF).text_size(px(23.0)).font_weight(FontWeight::BOLD).text_color(INK).line_height(px(27.0)).child(sk.name.clone()))
        .child(div().flex().flex_row().flex_wrap().gap(px(6.0)).child(stamp(sk.state.label(), state_col)).child(stamp(sk.risk.label(), risk_col)));
    let desc = div().font_family(SERIF).text_size(px(13.5)).line_height(px(20.0)).text_color(INK).child(sk.description.clone());
    let source = div().flex().flex_col().gap(px(3.0)).child(caps("Brought from", alpha(INK, 0.6))).child(div().font_family("Geist Mono").text_size(px(11.0)).text_color(alpha(INK, 0.85)).child(sk.source.clone()));

    let mut cmds = div().flex().flex_col().items_start().gap(px(6.0)).child(caps("What it can do", alpha(INK, 0.6)));
    for c in &sk.commands {
        cmds = cmds.child(tape(c.clone()));
    }
    let mut notes = div().flex().flex_col().gap(px(2.0)).child(caps("Notes from the scan", alpha(INK, 0.6)));
    if sk.findings.is_empty() {
        notes = notes.child(div().font_family(HAND).text_size(px(15.0)).text_color(PEN_BLUE).child("Nothing found yet."));
    }
    for f in &sk.findings {
        notes = notes.child(note(f.severity, f.text.clone()));
    }

    let buttons = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(10.0))
        .items_center()
        .child(phys_button("approve", "Approve", hsla(0.38, 0.55, 0.40, 1.0), can_a).on_click({
            let id = id.clone();
            cx.listener(move |_, _, _, cx| cx.emit(ShelfEvent::Approve(id.clone())))
        }))
        .child(phys_button("deny", "Deny", hsla(0.995, 0.62, 0.44, 1.0), can_d).on_click({
            let id = id.clone();
            cx.listener(move |_, _, _, cx| cx.emit(ShelfEvent::Deny(id.clone())))
        }))
        .child(if sk.state == SkillState::Blocked {
            div().flex().flex_col().items_start().gap(px(2.0)).child(phys_button("override", "Override...", hsla(0.0, 0.0, 0.30, 1.0), true).on_click({
                let id = id.clone();
                cx.listener(move |_, _, _, cx| cx.emit(ShelfEvent::Override(id.clone())))
            }))
            .child(div().font_family(HAND).text_size(px(11.5)).text_color(alpha(INK, 0.7)).child("you type the name to confirm"))
        } else {
            div().flex().flex_col().items_start().gap(px(2.0)).child(phys_button("load", "Load for good", hsla(0.115, 0.62, 0.42, 1.0), can_l).on_click({
                let id = id.clone();
                cx.listener(move |_, _, _, cx| cx.emit(ShelfEvent::Load(id.clone())))
            }))
            .child(div().font_family(HAND).text_size(px(11.5)).text_color(alpha(INK, 0.7)).child("can't be undone"))
        });

    let close = div()
        .id("close-book")
        .absolute()
        .top(px(-10.0))
        .right(px(26.0))
        .w(px(18.0))
        .h(px(52.0))
        .cursor_pointer()
        .role(Role::Button)
        .aria_label("Put the book back")
        .child(canvas(|_, _, _| (), |b, _, win, cx| {
            let mut p = Pen::new(win, cx, point(b.origin.x, b.origin.y + b.size.height), 0.0, 1.0);
            let (w, h) = (f32::from(b.size.width), f32::from(b.size.height));
            let pts = [(0.0, h), (w, h), (w, 0.0), (w * 0.5, 7.0), (0.0, 0.0)];
            let sh: Vec<(f32, f32)> = pts.iter().map(|&(a, b)| (a + 1.5, b - 1.2)).collect();
            p.poly(&sh, black(0.35));
            p.poly(&pts, grad(90.0, hsla(0.995, 0.72, 0.46, 1.0), hsla(0.99, 0.78, 0.30, 1.0)));
            p.rect(1.5, 8.0, 1.0, h - 8.0, white(0.35), 0.0);
        }).size_full())
        .on_click(cx.listener(|s, _, _, cx| s.select(None, cx)));

    let page = |c: Div, el: Div| -> Div { el.relative().w_full().p(px(20.0)).child(c) };
    let book = if wide {
        let left = page(div().flex().flex_col().gap(px(14.0)).child(head).child(desc).child(source), div().min_w(px(0.0)));
        let right = page(div().flex().flex_col().gap(px(14.0)).child(cmds).child(notes).child(buttons), div().min_w(px(0.0)));
        div()
            .relative()
            .w(px(cw))
            .p(px(12.0))
            .child(cover_canvas(tex, look.base))
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_row()
                    .child(div().relative().flex_1().min_w(px(0.0)).overflow_hidden().child(paper_canvas(tex, 0.0, 26.0, 3.0)).child(left))
                    .child(div().w(px(1.5)).bg(black(0.5)))
                    .child(div().relative().flex_1().min_w(px(0.0)).overflow_hidden().child(paper_canvas(tex, 26.0, 0.0, 3.0)).child(right)),
            )
            .child(close)
    } else {
        let card = div().relative().p(px(16.0)).pl(px(40.0)).flex().flex_col().gap(px(12.0)).child(head).child(desc).child(cmds).child(notes).child(source).child(buttons);
        div()
            .relative()
            .w(px(cw))
            .p(px(8.0))
            .child(cover_canvas(tex, look.base))
            .child(div().relative().max_h(px((shelf.height - 80.0).max(200.0))).overflow_hidden().child(paper_canvas(tex, 0.0, 0.0, 4.0)).child(ruled_lines()).child(card))
            .child(close)
    };

    div()
        .id("detail-backdrop")
        .absolute()
        .size_full()
        .top_0()
        .left_0()
        .flex()
        .items_center()
        .justify_center()
        .bg(hsla(0.07, 0.4, 0.04, if t.appearance == mlc_ui_theme::Appearance::Dark { 0.66 } else { 0.50 }))
        .on_click(cx.listener(|s, _, _, cx| s.select(None, cx)))
        .child(div().id("book-card").occlude().role(Role::Dialog).aria_label(SharedString::from(format!("Details of {}", sk.name))).on_click(|_, _, cx| cx.stop_propagation()).child(book))
}

fn ruled_lines() -> impl IntoElement {
    canvas(|_, _, _| (), |b, _, win, cx| {
        let mut p = Pen::new(win, cx, point(b.origin.x, b.origin.y + b.size.height), 0.0, 1.0);
        let (w, h) = (f32::from(b.size.width), f32::from(b.size.height));
        p.rect(30.0, 0.0, 1.0, h, hsla(0.99, 0.7, 0.5, 0.32), 0.0); // margin line
        let mut y = h - 30.0;
        while y > 4.0 {
            p.rect(0.0, y, w, 0.8, hsla(0.58, 0.5, 0.5, 0.16), 0.0);
            y -= 21.0;
        }
    })
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

pub fn install_drawer(shelf: &Shelf, t: &Theme, cx: &mut Context<Shelf>) -> impl IntoElement {
    let tex = shelf.tex;
    let prog = shelf.anim.borrow().drawer.clamp(0.0, 1.2);
    let w = (shelf.width - 24.0).clamp(250.0, 540.0);
    let h = 290.0;
    let kinds = ["Git URL", "owner/repo", "Folder"];
    let hint = ["https://github.com/owner/repo.git", "owner/repo", "~/skills/my-skill"];
    let kind = shelf.install_kind;
    let text = shelf.install_text.clone();
    let shown = if text.is_empty() { SharedString::from(hint[kind]) } else { text.clone() };
    let progress = shelf.install_progress;

    let mut tabs = div().flex().flex_row().items_end().gap(px(3.0)).pl(px(14.0));
    for (i, k) in kinds.iter().enumerate() {
        let sel = i == kind;
        tabs = tabs.child(
            div()
                .id(("kind", i))
                .px(px(12.0))
                .pt(px(if sel { 5.0 } else { 3.0 }))
                .pb(px(if sel { 5.0 } else { 3.0 }))
                .rounded_t(px(5.0))
                .cursor_pointer()
                .role(Role::Tab)
                .aria_label(SharedString::from(*k))
                .bg(lg(180.0, if sel { lit(PAPER, 0.04) } else { lit(PAPER, -0.14) }, if sel { PAPER } else { lit(PAPER, -0.22) }))
                .border_1()
                .border_b_0()
                .border_color(black(0.45))
                .font_family(SERIF)
                .text_size(px(12.0))
                .font_weight(if sel { FontWeight::BOLD } else { FontWeight::NORMAL })
                .text_color(if sel { INK } else { alpha(INK, 0.7) })
                .mt(px(if sel { 0.0 } else { 5.0 }))
                .child(*k)
                .on_click(cx.listener(move |s, _, _, cx| {
                    s.install_kind = i;
                    cx.notify();
                })),
        );
    }

    let field = div()
        .flex()
        .flex_row()
        .items_center()
        .h(px(34.0))
        .px(px(10.0))
        .rounded(px(3.0))
        .bg(hsla(0.12, 0.5, 0.97, 1.0))
        .border_1()
        .border_color(alpha(INK, 0.35))
        .shadow(vec![BoxShadow::new(px(0.), px(1.), black(0.18)).blur_radius(px(2.)).inset()])
        .font_family("Geist Mono")
        .text_size(px(12.0))
        .text_color(if text.is_empty() { alpha(INK, 0.45) } else { INK })
        .child(shown)
        .child(div().ml(px(1.0)).w(px(1.5)).h(px(16.0)).bg(INK));
    let field: AnyElement = match shelf.install_field.clone() {
        Some(input) => div().relative().w_full().h(px(34.0)).child(input).into_any_element(),
        None => field.into_any_element(),
    };

    let bar = canvas(|_, _, _| (), move |b, _, win, cx| {
        let mut p = Pen::new(win, cx, point(b.origin.x, b.origin.y + b.size.height), 0.0, 1.0);
        let (w, _h) = (f32::from(b.size.width), f32::from(b.size.height));
        let pr = progress.unwrap_or(0.0);
        p.rect(0.0, 6.0, w, 2.0, alpha(INK, 0.35), 1.0);
        for i in 0..=10 {
            p.rect(i as f32 * (w - 1.0) / 10.0, 4.0, 1.0, 6.0, alpha(INK, 0.4), 0.0);
        }
        if progress.is_some() {
            p.rect(0.0, 6.0, w * pr, 2.0, BRASS_LO, 1.0);
            // The bookmark ribbon slides along the rule.
            let x = (w - 10.0) * pr;
            let pts = [(x, 28.0), (x + 9.0, 28.0), (x + 9.0, 0.0 + 4.0), (x + 4.5, 7.5), (x, 4.0)];
            let sh: Vec<(f32, f32)> = pts.iter().map(|&(a, b)| (a + 1.3, b - 1.0)).collect();
            p.poly(&sh, black(0.3));
            p.poly(&pts, grad(90.0, hsla(0.118, 0.97, 0.64, 1.0), hsla(0.085, 0.95, 0.40, 1.0)));
            p.rect(x + 1.0, 8.0, 1.0, 20.0, white(0.35), 0.0);
        }
    })
    .w_full()
    .h(px(30.0));

    let card = div()
        .relative()
        .p(px(16.0))
        .pt(px(14.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(paper_canvas(tex, 0.0, 0.0, 3.0))
        .child(div().relative().font_family(SERIF).text_size(px(14.0)).font_weight(FontWeight::BOLD).text_color(INK).child("Where does the skill live?"))
        .child(field)
        .child(div().relative().child(bar))
        .child(
            div()
                .relative()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(div().font_family(HAND).text_size(px(13.0)).text_color(PEN_BLUE).child(if progress.is_some() { "Fetching and scanning..." } else { "It is read and scanned first. Nothing runs yet." }))
                .child(phys_button("shelve", "Shelve it", hsla(0.115, 0.62, 0.42, 1.0), true).on_click(cx.listener(|s, _, _, cx| {
                    let (k, src) = (s.install_kind, s.install_text.clone());
                    cx.emit(ShelfEvent::Install { kind: k, source: src });
                }))),
        );

    // The drawer: dark interior tray with dividers + card on top, wooden front below.
    let front = canvas(|_, _, _| (), {
        move |b, _, win, cx| {
            let mut p = Pen::new(win, cx, point(b.origin.x, b.origin.y + b.size.height), 0.0, 1.0);
            let (w, h) = (f32::from(b.size.width), f32::from(b.size.height));
            let wood = hsla(0.07, 0.5, 0.30, 1.0);
            p.rect(0.0, 0.0, w, h, grad(180.0, lit(wood, 0.07), lit(wood, -0.07)), 4.0);
            p.texture(0.0, 0.0, w, h, &tex.grain_h, 512.0, 128.0, (90.0, 40.0), 4.0);
            p.rect(0.0, h - 1.4, w, 1.4, white(0.34), 0.0);
            p.rect_border(0.0, 0.0, w, h, hsla(0.0, 0.0, 0.0, 0.0), 4.0, 1.0, black(0.6));
            // label holder
            let (lx, ly, lw, lh) = (w * 0.5 - 62.0, h * 0.5 - 8.0, 124.0, 19.0);
            p.shadow(lx, ly, lw, lh, 2.0, 0.6, -1.0, 2.0, 0.0, black(0.5));
            p.rect(lx, ly, lw, lh, grad(180.0, BRASS_HI, BRASS_LO), 2.0);
            p.rect_border(lx, ly, lw, lh, hsla(0.0, 0.0, 0.0, 0.0), 2.0, 0.7, BRASS_DK);
            p.rect(lx + 2.5, ly + 2.5, lw - 5.0, lh - 5.0, PAPER, 0.5);
            p.inset_shadow(lx + 2.5, ly + 2.5, lw - 5.0, lh - 5.0, 0.5, 0.0, -1.0, 1.4, 0.0, black(0.4));
            let d = &super::case::slot_docs().0;
            p.svg(lx + lw * 0.5 - 22.0, ly + lh * 0.5 - 5.5, 44.0, 11.0, &d.key, &d.data, hsla(0.08, 0.5, 0.16, 1.0));
            // cup pulls either side
            for cxp in [w * 0.5 - 100.0, w * 0.5 + 100.0] {
                p.shadow(cxp - 14.0, h * 0.5 - 5.0, 28.0, 11.0, 5.0, 0.8, -1.5, 3.0, 0.0, black(0.55));
                p.rect(cxp - 14.0, h * 0.5 - 5.0, 28.0, 11.0, grad(180.0, BRASS_HI, BRASS_LO), 5.0);
                p.rect(cxp - 14.0, h * 0.5 + 0.5, 28.0, 5.5, grad(180.0, white(0.25), white(0.0)), 5.0);
                p.rect_border(cxp - 14.0, h * 0.5 - 5.0, 28.0, 11.0, hsla(0.0, 0.0, 0.0, 0.0), 5.0, 0.7, BRASS_DK);
            }
        }
    })
    .w_full()
    .h(px(46.0));

    let tray = div()
        .relative()
        .flex()
        .flex_col()
        .child(div().h(px(30.0)).flex().items_end().child(tabs))
        .child(div().relative().rounded_t(px(4.0)).border_1().border_color(black(0.5)).child(card));

    let panel = div()
        .id("drawer-panel")
        .relative()
        .w(px(w))
        .flex()
        .flex_col()
        .child(
            div()
                .relative()
                .px(px(10.0))
                .pt(px(8.0))
                .rounded_t(px(6.0))
                .bg(lg(180.0, hsla(0.06, 0.45, 0.07, 1.0), hsla(0.06, 0.45, 0.13, 1.0)))
                .shadow(vec![BoxShadow::new(px(0.), px(2.), black(0.7)).blur_radius(px(8.)).inset()])
                .child(tray),
        )
        .child(front)
        .shadow(vec![BoxShadow::new(px(0.), px(-4.), black(0.5)).blur_radius(px(24.))])
        .role(Role::Dialog)
        .aria_label("Install a skill");

    let rise = (1.0 - prog.min(1.0)) * (h + 40.0);
    div()
        .id("drawer-backdrop")
        .absolute()
        .size_full()
        .top_0()
        .left_0()
        .flex()
        .flex_col()
        .justify_end()
        .items_center()
        .bg(hsla(0.07, 0.4, 0.04, (if t.appearance == mlc_ui_theme::Appearance::Dark { 0.62 } else { 0.46 }) * prog.min(1.0)))
        .on_click(cx.listener(|s, _, _, cx| {
            s.drawer_open = false;
            cx.notify();
        }))
        .child(div().id("drawer-body").occlude().mb(px(-rise)).on_click(|_, _, cx| cx.stop_propagation()).child(panel))
}

static NOTE: OnceLock<(SharedString, Vec<u8>)> = OnceLock::new();

pub fn paint_empty_note(win: &mut Window, cx: &App, base: Point<Pixels>) {
    let (key, data) = NOTE.get_or_init(|| {
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="128" height="52" viewBox="0 0 128 52"><g font-family="{HAND_FONT}" fill="black" font-size="11"><text x="6" y="18">Nothing shelved yet.</text><text x="6" y="39">Add a skill down here</text></g></svg>"#
        );
        ("shelf/empty-note".into(), svg.into_bytes())
    });
    let mut p = Pen::pivoted(win, cx, point(base.x + px(10.0), base.y), (10.0, 0.0), -0.06, 1.0);
    let (w, h) = (134.0, 70.0);
    p.shadow(10.0, 0.0, w, h, 1.0, 2.0, -1.0, 5.0, 0.0, black(0.5));
    p.rect(10.0, 0.0, w, h, grad(170.0, lit(PAPER, 0.04), lit(PAPER, -0.06)), 1.5);
    p.rect(10.0 + 3.0, 0.0, 0.8, h, hsla(0.99, 0.7, 0.5, 0.45), 0.0);
    for i in 0..4 {
        p.rect(10.0, 14.0 + i as f32 * 14.0, w, 0.7, hsla(0.58, 0.5, 0.5, 0.2), 0.0);
    }
    p.svg(10.0 + 5.0, 8.0, 128.0, 52.0, key, data, PEN_BLUE);
    let _ = PLANK_FACE;
}
