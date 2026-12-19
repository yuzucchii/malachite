//! [`RiskBadge`]: the scan verdict of a skill, always a word plus a glyph plus a colour (never colour alone).
//!
//! Kept free of `mlc-protocol`: the caller maps its own risk type with [`Risk`] (the three levels are the whole
//! vocabulary: harmless, caution, harmful).

use gpui::{Hsla, SharedString, div, prelude::*, px};
use mlc_ui_theme::{ActiveTheme, icons};

/// How dangerous something looks. Ordered: `Harmless < Caution < Harmful`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Risk {
    Harmless,
    Caution,
    Harmful,
}

impl Risk {
    /// The word on the badge.
    pub fn word(self) -> &'static str {
        match self {
            Risk::Harmless => "Harmless",
            Risk::Caution => "Caution",
            Risk::Harmful => "Harmful",
        }
    }
    /// The glyph on the badge (so the level reads without colour).
    pub fn glyph(self) -> &'static str {
        match self {
            Risk::Harmless => icons::CHECK,
            Risk::Caution => icons::WARNING,
            Risk::Harmful => icons::ERROR,
        }
    }
    pub fn color(self, cx: &gpui::App) -> Hsla {
        let c = &cx.theme().colors;
        match self {
            Risk::Harmless => c.success,
            Risk::Caution => c.warning,
            Risk::Harmful => c.danger,
        }
    }
}

/// `RiskBadge::new(Risk::Caution)`, optionally with a findings count (`Caution · 3 findings`).
#[derive(IntoElement)]
pub struct RiskBadge {
    risk: Risk,
    findings: Option<u32>,
}

impl RiskBadge {
    pub fn new(risk: Risk) -> Self { Self { risk, findings: None } }
    pub fn findings(mut self, n: u32) -> Self {
        self.findings = Some(n);
        self
    }
    /// The accessible text.
    pub fn text(&self) -> SharedString {
        match self.findings {
            Some(0) | None => self.risk.word().into(),
            Some(1) => format!("{} · 1 finding", self.risk.word()).into(),
            Some(n) => format!("{} · {n} findings", self.risk.word()).into(),
        }
    }
}

impl RenderOnce for RiskBadge {
    fn render(self, _window: &mut gpui::Window, cx: &mut gpui::App) -> impl IntoElement {
        let t = cx.theme();
        let color = self.risk.color(cx);
        let text = self.text();
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(5.))
            .h(px(20.))
            .px(px(7.))
            .rounded_full()
            .border_1()
            .border_color(color.opacity(0.55))
            .bg(color.opacity(0.14))
            .text_color(color)
            .text_size(t.metrics.text_xs)
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .child(div().font_family(icons::FONT).text_size(px(12.)).child(self.risk.glyph()))
            .child(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_and_order() {
        assert!(Risk::Harmless < Risk::Caution && Risk::Caution < Risk::Harmful);
        assert_eq!(Risk::Harmful.word(), "Harmful");
        assert_ne!(Risk::Caution.glyph(), Risk::Harmless.glyph());
        assert_eq!(RiskBadge::new(Risk::Caution).findings(1).text(), "Caution · 1 finding");
        assert_eq!(RiskBadge::new(Risk::Caution).findings(3).text(), "Caution · 3 findings");
        assert_eq!(RiskBadge::new(Risk::Harmless).findings(0).text(), "Harmless");
    }
}
