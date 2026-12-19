//! [`MediaCard`]: the card of a file that is not shown inline (video, PDF, archive, document, unknown): a
//! poster or a type glyph, a title, meta lines, an optional problem note and a row of actions. The whole card
//! can take a click (the chat opens or saves with it). Stateless; the caller owns every behaviour.

use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, ClickEvent, ElementId, ImageSource, ObjectFit, Pixels, RenderImage, SharedString, Window, div, img, prelude::*, px,
};
use mlc_ui_theme::ActiveTheme;

use crate::display::Label;
use crate::display::LabelColor;

type ClickHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// A file card. See the module documentation.
#[derive(IntoElement)]
pub struct MediaCard {
    id: ElementId,
    glyph: SharedString,
    tag: SharedString,
    poster: Option<Arc<RenderImage>>,
    title: SharedString,
    lines: Vec<SharedString>,
    note: Option<(SharedString, bool)>,
    actions: Vec<AnyElement>,
    on_click: Option<ClickHandler>,
    selector: Option<SharedString>,
    max_width: Pixels,
    poster_size: (f32, f32),
}

impl MediaCard {
    pub fn new(id: impl Into<ElementId>, title: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            glyph: SharedString::default(),
            tag: SharedString::default(),
            poster: None,
            title: title.into(),
            lines: Vec::new(),
            note: None,
            actions: Vec::new(),
            on_click: None,
            selector: None,
            max_width: px(520.),
            poster_size: (96., 64.),
        }
    }
    /// The type icon (an icon-font glyph) and a short label under it (`ZIP`).
    pub fn glyph(mut self, glyph: impl Into<SharedString>, tag: impl Into<SharedString>) -> Self {
        self.glyph = glyph.into();
        self.tag = tag.into();
        self
    }
    /// A decoded first frame / page, drawn instead of the glyph.
    pub fn poster(mut self, poster: Option<Arc<RenderImage>>) -> Self {
        self.poster = poster;
        self
    }
    pub fn line(mut self, text: impl Into<SharedString>) -> Self {
        self.lines.push(text.into());
        self
    }
    /// A note under the lines; `problem` draws it as an error.
    pub fn note(mut self, text: impl Into<SharedString>, problem: bool) -> Self {
        self.note = Some((text.into(), problem));
        self
    }
    pub fn action(mut self, action: impl IntoElement) -> Self {
        self.actions.push(action.into_any_element());
        self
    }
    pub fn on_click(mut self, handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_click = Some(Rc::new(handler));
        self
    }
    /// A debug selector on the card (`VisualTestContext::debug_bounds`).
    pub fn selector(mut self, selector: impl Into<SharedString>) -> Self {
        self.selector = Some(selector.into());
        self
    }
    pub fn max_width(mut self, w: Pixels) -> Self {
        self.max_width = w;
        self
    }
}

impl RenderOnce for MediaCard {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let (pw, ph) = self.poster_size;
        let tile: AnyElement = match self.poster {
            Some(image) => div()
                .flex_none()
                .w(px(pw))
                .h(px(ph))
                .rounded(t.metrics.radius_sm)
                .overflow_hidden()
                .bg(c.code_bg)
                .child(img(ImageSource::Render(image)).size_full().object_fit(ObjectFit::Cover))
                .into_any_element(),
            None => div()
                .flex_none()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .w(px(48.))
                .h(px(ph.min(52.)))
                .rounded(t.metrics.radius_sm)
                .bg(c.accent_subtle)
                .child(div().font_family(mlc_ui_theme::icons::FONT).text_size(t.metrics.text_xl).text_color(c.accent).child(self.glyph))
                .child(div().text_size(t.metrics.text_xs).text_color(c.text_faint).child(self.tag))
                .into_any_element(),
        };
        let clickable = self.on_click.is_some();
        let selector = self.selector;
        let handler = self.on_click;
        div()
            .id(self.id)
            .when_some(selector, |d, s| d.debug_selector(move || s.to_string()))
            .flex()
            .items_center()
            .gap(px(12.))
            .max_w(self.max_width)
            .px(px(10.))
            .py(px(8.))
            .rounded(t.metrics.radius)
            .border_1()
            .border_color(c.border)
            .bg(c.surface)
            .when(clickable, |d| d.cursor_pointer().hover(|s| s.border_color(c.border_strong).bg(c.elevated)))
            .when_some(handler, |d, h| d.on_click(move |e, w, cx| h(e, w, cx)))
            .child(tile)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(div().truncate().text_color(c.text).text_size(t.metrics.text_sm).child(self.title))
                    .children(self.lines.into_iter().map(|l| Label::faint(l).small().truncate()))
                    .when_some(self.note, |d, (n, problem)| {
                        d.child(Label::new(n).color(if problem { LabelColor::Danger } else { LabelColor::Faint }).small())
                    })
                    .when(!self.actions.is_empty(), |d| d.child(div().flex().items_center().gap(px(2.)).pt(px(4.)).children(self.actions))),
            )
    }
}
