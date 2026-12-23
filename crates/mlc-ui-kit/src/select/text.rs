//! [`SelectText`]: a text that can be selected.

use std::{ops::Range, rc::Rc};

use gpui::{
    App, Bounds, CursorStyle, Element, ElementId, GlobalElementId, Hitbox, HitboxBehavior, InspectorElementId, IntoElement, LayoutId, Pixels,
    SharedString, StyledText, Window, accesskit, fill,
};
use mlc_ui_theme::ActiveTheme;

use super::{
    Piece,
    area::{Laid, auto_area, ground},
    shape, store,
};

pub(super) type LinkHandler = Rc<dyn Fn(usize, &mut Window, &mut App)>;

/// A text that can be selected, inside of an [`area`](super::area). It takes the font, size and color of its parent, like
/// any text. Not for text that is cut with an ellipsis: what is drawn has to be what the [`Piece`] says.
pub struct SelectText {
    piece: Piece,
    styled: StyledText,
    id: Option<ElementId>,
    links: Vec<Range<usize>>,
    on_link: Option<LinkHandler>,
}

impl SelectText {
    pub fn new(piece: Piece) -> Self {
        let styled = StyledText::new(piece.text.clone());
        Self { piece, styled, id: None, links: Vec::new(), on_link: None }
    }

    /// Fonts and colors of parts of it.
    pub fn styled(mut self, style: impl FnOnce(StyledText) -> StyledText) -> Self {
        self.styled = style(self.styled);
        self
    }

    /// Links: a click (not a drag) on `ranges[i]` calls `on_link(i)`. `id` names the text for assistive technology.
    pub fn links(mut self, id: impl Into<ElementId>, ranges: Vec<Range<usize>>, on_link: impl Fn(usize, &mut Window, &mut App) + 'static) -> Self {
        self.id = Some(id.into());
        self.links = ranges;
        self.on_link = Some(Rc::new(on_link));
        self
    }
}

/// `text` as a paragraph of its own: an error, a note. Selectable wherever it stands.
pub fn words(id: impl Into<ElementId>, text: impl Into<SharedString>) -> impl IntoElement {
    auto_area(id, ground(SelectText::new(Piece::new(text))))
}

#[doc(hidden)]
pub struct Drawn {
    hitbox: Hitbox,
    links: Vec<Hitbox>,
    /// Its number in the frame of its area; `None` outside of one.
    ix: Option<usize>,
}

impl Element for SelectText {
    type RequestLayoutState = ();
    type PrepaintState = Drawn;

    fn id(&self) -> Option<ElementId> {
        self.id.clone()
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn a11y_role(&self) -> Option<accesskit::Role> {
        self.id.is_some().then_some(accesskit::Role::Label)
    }

    fn write_a11y_info(&self, node: &mut accesskit::Node) {
        node.set_value(self.piece.text.to_string());
    }

    fn request_layout(&mut self, _: Option<&GlobalElementId>, inspector: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, ()) {
        if let Some(texts) = store(cx).building.borrow_mut().as_mut() {
            texts.push(self.piece.clone());
        }
        self.styled.request_layout(None, inspector, window, cx)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        inspector: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Drawn {
        self.styled.prepaint(None, inspector, bounds, &mut (), window, cx);
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let (layout, align) = (self.styled.layout().clone(), window.text_style().text_align);
        let links = self
            .links
            .iter()
            .flat_map(|range| shape::rects(&layout, align, range.clone(), false))
            .map(|rect| window.insert_hitbox(rect, HitboxBehavior::Normal))
            .collect();
        let area = store(cx).drawing.borrow().last().cloned();
        let ix = area.and_then(|area| {
            area.saw(Laid {
                piece: self.piece.clone(),
                layout,
                align,
                hitbox: hitbox.clone(),
                links: std::mem::take(&mut self.links),
                on_link: self.on_link.take(),
            })
        });
        Drawn { hitbox, links, ix }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        inspector: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        drawn: &mut Drawn,
        window: &mut Window,
        cx: &mut App,
    ) {
        let marked = drawn.ix.and_then(|ix| store(cx).drawing.borrow().last().and_then(|area| area.marked(ix)));
        if drawn.ix.is_some() {
            window.set_cursor_style(CursorStyle::IBeam, &drawn.hitbox);
        }
        for link in &drawn.links {
            window.set_cursor_style(CursorStyle::PointingHand, link);
        }
        let Some((range, goes_on)) = marked else {
            return self.styled.paint(None, inspector, bounds, &mut (), &mut (), window, cx);
        };
        // Behind the letters and in front of the background of inline code, as in an input.
        let (layout, align) = (self.styled.layout().clone(), window.text_style().text_align);
        let color = cx.theme().colors.accent.opacity(0.32);
        let _ = layout.paint_background(window, cx);
        for rect in shape::rects(&layout, align, range, goes_on) {
            window.paint_quad(fill(rect, color));
        }
        let _ = layout.paint_foreground(window, cx);
    }
}
