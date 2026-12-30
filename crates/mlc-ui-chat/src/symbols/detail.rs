use super::*;
use mlc_ui_kit::select::{Piece, SelectText, auto_area, ground};

impl SymbolSearchWidget {
    fn kind_color(kind: SymbolKind, cx: &App) -> Hsla {
        let c = &cx.theme().colors;
        match kind {
            SymbolKind::Function | SymbolKind::Method => c.info,
            SymbolKind::Struct | SymbolKind::Class | SymbolKind::Enum | SymbolKind::Type | SymbolKind::Interface | SymbolKind::Trait => {
                c.success
            }
            SymbolKind::Constant | SymbolKind::Variable | SymbolKind::Field => c.warning,
            SymbolKind::Macro => c.danger,
            SymbolKind::Module | SymbolKind::Other => c.text_muted,
        }
    }

    fn highlights(&self, index: usize) -> Vec<usize> {
        let (Some(hit), Some(cell)) = (self.hits().get(index), self.matches.get(index)) else { return Vec::new() };
        cell.get_or_init(|| {
            // Reject oversized fuzzy matrices, including pasted paths.
            if self.shown_query.is_empty() || self.shown_query.len().saturating_mul(hit.name.len()) > 65536 {
                return vec![];
            }
            fuzzy_match(&self.shown_query, &hit.name).map(|m| m.positions).unwrap_or_default()
        })
        .clone()
    }

    pub(super) fn render_hit(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(hit) = self.visible.get(ix).and_then(|&index| self.hits().get(index)) else {
            return div().into_any_element();
        };
        let index = self.visible[ix];
        let t = cx.theme();
        let c = &t.colors;
        let selected = self.selected == Some(ix);
        let location = format!("{}:{}", hit.path, hit.line);
        let label = format!("{} · {} · {}", hit.name, model::symbol_kind_label(hit.kind), location);
        let surface = Surface::Symbol(hit.name.clone(), location.clone());
        let color = Self::kind_color(hit.kind, cx);
        let hover = c.hover;
        let title = row()
            .gap(px(8.))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .font_family(t.fonts.mono.clone())
                    .font_weight(FontWeight::MEDIUM)
                    .child(HighlightedLabel::new(hit.name.clone(), self.highlights(index))),
            )
            .when_some(hit.scope.as_ref().filter(|s| !s.is_empty()), |d, scope| d.child(caption(scope.clone(), cx).max_w(gpui::relative(0.28))));
        let location_row = row().child(file_location(ElementId::named_usize("sym-file", ix), &hit.path, Some(hit.line), cx));
        let kind = div()
            .flex_none()
            .w((t.metrics.text_xs * 4.).round())
            .flex()
            .justify_start()
            .font_family(t.fonts.mono.clone())
            .text_size(t.metrics.text_xs)
            .line_height(px(24.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(if selected { color } else { c.text_muted })
            .child(model::symbol_kind_label(hit.kind));
        let group = SharedString::from(format!("sym-row-{ix}"));
        let item = row()
            .group(group.clone())
            .debug_selector(move || format!("{HIT_SELECTOR}-{ix}"))
            .id(ElementId::named_usize("sym", ix))
            .role(gpui::Role::Button)
            .aria_label(label.clone())
            .tooltip(Tooltip::text(label))
            .w_full()
            .h(px(HIT_HEIGHT - 4.))
            .pl(px(10.))
            .pr(px(8.))
            .gap(px(10.))
            .rounded(t.metrics.radius_sm)
            .cursor_pointer()
            .when(selected, |d| d.bg(c.hover))
            .when(!selected, |d| d.hover(move |s| s.bg(hover)))
            .on_mouse_down(MouseButton::Right, move |ev, w, cx| show_menu(surface.clone(), ev.position, w, cx))
            .on_click(cx.listener(move |this, _, w, cx| {
                this.details_open = this.selected != Some(ix) || !this.details_open;
                this.selected = Some(ix);
                w.focus(&this.input.focus_handle(cx), cx);
                cx.notify();
            }))
            .child(kind)
            .child(column().flex_1().gap(px(4.)).line_height(t.metrics.text_base + px(5.)).child(title).child(location_row))
            .child(mlc_ui_kit::panel::row_actions(group, false).child(
                IconButton::new(ElementId::named_usize("sym-copy", ix), icons::COPY).tooltip("Copy file and line").on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    cx.write_to_clipboard(ClipboardItem::new_string(location.clone()));
                }),
            ));
        div().pl(px(8.)).pr(px(mlc_ui_kit::panel::INSET)).py(px(2.)).h(px(HIT_HEIGHT)).child(item).into_any_element()
    }

    pub(super) fn render_selection(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let ix = self.selected?;
        let hit = self.hits().get(*self.visible.get(ix)?)?;
        let t = cx.theme();
        let c = &t.colors;
        let signature = if hit.signature.is_empty() { hit.name.clone() } else { hit.signature.clone() };
        let path = format!("{}:{}", hit.path, hit.line);
        // "Only in this file" is in the menu of the header, the signature's copy in the right-click menu of the code.
        let controls = row()
            .flex_none()
            .gap(px(2.))
            .child(caption(format!("{} / {}", ix + 1, self.visible.len()), cx).flex_1())
            .child(
                IconButton::new("sym-prev", icons::CARET_UP)
                    .tooltip(format!("Previous symbol · {}", keys::label("up")))
                    .disabled(ix == 0)
                    .on_click(cx.listener(|this, _, _, cx| this.navigate(-1, cx))),
            )
            .child(
                IconButton::new("sym-next", icons::CARET_DOWN)
                    .tooltip(format!("Next symbol · {}", keys::label("down")))
                    .disabled(ix + 1 == self.visible.len())
                    .on_click(cx.listener(|this, _, _, cx| this.navigate(1, cx))),
            )
            .child(
                IconButton::new("sym-back", icons::CLOSE).tooltip(format!("Back to symbols · {}", keys::label("escape"))).on_click(cx.listener(
                    |this, _, w, cx| {
                        this.details_open = false;
                        w.focus(&this.input.focus_handle(cx), cx);
                        cx.notify();
                    },
                )),
            );
        // The signature is highlighted like code of its file (by extension).
        let spans = mlc_ui_kit::highlight(&signature, mlc_ui_kit::fence_language(&hit.path));
        let code = SelectText::new(Piece::code(signature.clone()))
            .styled(|text| text.with_highlights(spans.into_iter().map(|(r, tok)| (r, mlc_ui_kit::highlight::token_style(tok, t)))));
        let menu_text: SharedString = signature.into();
        let definition = column()
            .debug_selector(|| "sym-definition".into())
            .scroll_y(ElementId::named_usize("sym-definition", self.visible[ix]))
            .px(px(2.))
            .py(px(8.))
            .gap(px(8.))
            .max_h((t.metrics.text_sm + px(6.)) * 5. + px(32.))
            .child(
                div()
                    .flex_none()
                    .font_family(t.fonts.mono.clone())
                    .text_size(t.metrics.text_sm)
                    .text_color(c.code_text)
                    .line_height(t.metrics.text_sm + px(6.))
                    .on_mouse_down(MouseButton::Right, move |ev, w, cx| show_menu(Surface::Code(menu_text.clone(), false), ev.position, w, cx))
                    .child(auto_area("sym-signature-text", ground(code))),
            )
            .child(
                row()
                    .debug_selector(|| "sym-place".into())
                    .flex_none()
                    .gap(px(5.))
                    .child(glyph(icons::FILE, c.text_muted))
                    .child(file_location("sym-location".into(), &hit.path, Some(hit.line), cx))
                    .child(
                        IconButton::new("sym-location-copy", icons::COPY)
                            .tooltip("Copy file and line")
                            .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(path.clone()))),
                    ),
            );
        Some(
            column()
                .debug_selector(|| "sym-details".into())
                .mt(px(5.))
                .border_t_1()
                .border_color(c.border)
                .px(px(16.))
                .pt(px(6.))
                .pb(px(12.))
                .gap(px(5.))
                .when(self.compact, |d| d.flex_1())
                .when(!self.compact, |d| d.flex_none())
                .child(controls)
                .child(definition)
                .into_any_element(),
        )
    }
}
