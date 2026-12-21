//! "Customize header": the popover under a pane's header that edits [`PaneHeaderPrefs`] (one row per
//! button with a switch and move up / down, the double-click option, "Reset to default") and the
//! live preview strip the Settings page shares. Every edit applies to all headers at once and is
//! announced as [`DockEvent::HeaderPrefsChanged`] so the app saves it.
//!
//! It opens from the pane menu's "Customize header…" row ([`Dock::open_header_editor`]) and from a
//! secondary click on the header of an empty pane. Escape, a click outside and moving focus elsewhere
//! close it; focus goes back to where it was.

use gpui::{ElementId, Hsla, Role, Toggled};

use super::*;
use crate::dock::header_prefs::{HeaderButton, PaneHeaderPrefs};

/// The open editor.
pub(super) struct HeaderEditor {
    pub(super) pane: PaneId,
    focus: FocusHandle,
    return_focus: Option<FocusHandle>,
    _focus_out: gpui::Subscription,
    _focus_lost: gpui::Subscription,
}

const EDITOR_WIDTH: f32 = 396.;
const ROW_HEIGHT: f32 = 32.;

/// Identity of an editor control: its element id, accessible name and test selector.
struct Spec {
    id: ElementId,
    label: String,
    selector: String,
}

impl Spec {
    fn new(id: impl Into<ElementId>, label: impl Into<String>, selector: impl Into<String>) -> Self {
        Self { id: id.into(), label: label.into(), selector: selector.into() }
    }
}

/// The ring around a focused control (inside it, so a clipped row still shows it).
fn focus_ring(color: Hsla) -> Vec<gpui::BoxShadow> {
    vec![gpui::BoxShadow::new(px(0.), px(0.), color).spread_radius(px(2.)).inset()]
}

/// A miniature header with the buttons as the preferences have them: the grip, a title chip, then the
/// shown buttons in order. Not interactive. Used by the editor and by Settings > Layout, so what you
/// change is visible in both places before you close either.
pub fn header_preview(prefs: &PaneHeaderPrefs, cx: &App) -> gpui::Div {
    let t = cx.theme();
    let c = &t.colors;
    let tile = |button: HeaderButton| -> gpui::Div {
        let el = if button == HeaderButton::WidgetTools {
            div()
                .flex()
                .items_center()
                .gap(px(4.))
                .px(px(7.))
                .h(px(22.))
                .rounded_full()
                .border_1()
                .border_color(c.border_strong)
                .text_size(t.metrics.text_xs)
                .child(glyph(button.icon(), 12.))
                .child("Tools")
        } else {
            div().flex().items_center().justify_center().size(px(22.)).rounded(t.metrics.radius_sm).child(glyph(button.icon(), 14.))
        };
        el.flex_none().text_color(c.text_muted).debug_selector(move || format!("dock-preview:{}", button.key()))
    };
    div()
        .debug_selector(|| "dock-header-preview".to_string())
        .flex()
        .items_center()
        .gap(px(2.))
        .h(px(40.))
        .px(px(8.))
        .rounded(t.metrics.radius)
        .border_1()
        .border_color(c.border)
        .bg(c.background)
        .overflow_hidden()
        .when(prefs.is_visible(HeaderButton::DragGrip), |d| d.child(tile(HeaderButton::DragGrip).text_color(c.text_faint)))
        .child(
            div()
                .flex()
                .items_center()
                .flex_1()
                .min_w_0()
                .gap(px(6.))
                .pl(px(4.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(t.metrics.text_base)
                .text_color(c.text)
                .child(glyph(ic::CHAT, 16.).text_color(c.accent))
                .child(div().truncate().child("Chat"))
                .child(glyph(ic::CARET_DOWN, 12.).text_color(c.text_muted)),
        )
        .children(prefs.visible_right().into_iter().map(tile))
}

impl Dock {
    /// Opens the header editor under the header of `pane`. Returns false for a pane that is gone.
    pub fn open_header_editor(&mut self, pane: PaneId, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.layout.pane(pane).is_none() {
            return false;
        }
        // One popover at a time.
        self.drop_launcher(window, cx);
        let return_focus = self.header_editor.take().and_then(|e| e.return_focus).or_else(|| window.focused(cx));
        let focus = cx.focus_handle();
        // Focus moved on (a click in a view, a shortcut): the popover has done its job.
        let focus_out = cx.on_focus_out(&focus, window, |this, _, _, cx| {
            this.header_editor = None;
            cx.notify();
        });
        // A control that was focused can disappear under the pointer (a disabled "Reset"): keep
        // Escape working by taking the focus back.
        let focus_lost = cx.on_focus_lost(window, |this, window, cx| {
            if let Some(editor) = &this.header_editor {
                window.focus(&editor.focus, cx);
            }
        });
        window.focus(&focus, cx);
        self.header_editor = Some(HeaderEditor { pane, focus, return_focus, _focus_out: focus_out, _focus_lost: focus_lost });
        cx.notify();
        true
    }

    /// Closes the header editor (if open) and gives focus back to where it was.
    pub fn close_header_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.header_editor.take() else { return };
        match editor.return_focus {
            Some(handle) => window.focus(&handle, cx),
            None => self.focus_active(window, cx),
        }
        cx.notify();
    }

    /// The pane whose header the editor is open under.
    pub fn header_editor_pane(&self) -> Option<PaneId> {
        self.header_editor.as_ref().map(|e| e.pane)
    }

    /// A switch in the editor (the kit's look; the workspace crate has only the theme).
    fn editor_switch(
        &self,
        spec: Spec,
        on: bool,
        t: &Theme,
        change: impl Fn(&mut Dock, &mut Window, &mut Context<Dock>) + 'static,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let c = &t.colors;
        let (accent, hover) = (c.accent, c.hover);
        let Spec { id, label, selector } = spec;
        div()
            .id(id)
            .debug_selector(move || selector.clone())
            .role(Role::Switch)
            .aria_label(label)
            .aria_toggled(Toggled::from(on))
            .focusable()
            .tab_stop(true)
            .flex()
            .flex_none()
            .items_center()
            .w(px(42.))
            .h(px(25.))
            .p(px(2.))
            .rounded_full()
            .bg(if on { accent } else { c.border_strong })
            .when(on, |d| d.justify_end())
            .cursor_pointer()
            .hover(move |s| s.opacity(0.9).bg(if on { accent } else { hover }))
            .focus_visible(move |s| s.shadow(focus_ring(accent)))
            .child(div().size(px(21.)).rounded_full().bg(gpui::white()))
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                change(this, window, cx);
            }))
    }

    /// A small icon button of a row ("Move up").
    fn editor_step(
        &self,
        spec: Spec,
        icon: &'static str,
        enabled: bool,
        t: &Theme,
        change: impl Fn(&mut Dock, &mut Window, &mut Context<Dock>) + 'static,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let c = &t.colors;
        let (accent, hover, text) = (c.accent, c.hover, c.text);
        let Spec { id, label, selector } = spec;
        div()
            .id(id)
            .debug_selector(move || selector.clone())
            .role(Role::Button)
            .aria_label(label.clone())
            .aria_disabled(!enabled)
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(px(26.))
            .rounded(t.metrics.radius_sm)
            .text_color(if enabled { c.text_muted } else { c.text_faint })
            .when(!enabled, |d| d.opacity(0.4))
            .when(enabled, |d| {
                d.focusable()
                    .tab_stop(true)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover).text_color(text))
                    .focus_visible(move |s| s.bg(hover).text_color(accent).border_1().border_color(accent))
                    .tooltip(move |_, cx| cx.new(|_| DockTip(label.clone().into())).into())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        change(this, window, cx);
                    }))
            })
            .child(glyph(icon, 14.))
    }

    /// One row: switch, glyph, name (the sentence about it in the tooltip), move up and down.
    fn editor_row(&self, button: HeaderButton, visible: bool, prefs: &PaneHeaderPrefs, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let c = &t.colors;
        let key = button.key();
        let ix = HeaderButton::ALL.iter().position(|b| *b == button).unwrap_or(0);
        let description = SharedString::from(button.description());
        let (can_up, can_down) = (prefs.can_move_up(button), prefs.can_move_down(button));
        div()
            .id(("header-row", ix))
            .role(Role::ListItem)
            .aria_label(button.label())
            .flex()
            .items_center()
            .gap(px(9.))
            .h(px(ROW_HEIGHT))
            .px(px(8.))
            .rounded(t.metrics.radius_sm)
            .child(self.editor_switch(
                Spec::new(("header-show", ix), format!("Show {}", button.label()), format!("dock-editor:show:{key}")),
                visible,
                t,
                move |this, _, cx| this.edit_header_prefs(|p| p.set_visible(button, !visible), cx),
                cx,
            ))
            .child(glyph(button.icon(), 16.).text_color(if visible { c.text_muted } else { c.text_faint }))
            .child(
                div()
                    .id(("header-name", ix))
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(if visible { c.text } else { c.text_muted })
                    .tooltip(move |_, cx| cx.new(|_| DockTip(description.clone())).into())
                    .child(button.label()),
            )
            .when(!button.is_grip(), |d| {
                d.child(self.editor_step(
                    Spec::new(("header-up", ix), format!("Move {} up", button.label()), format!("dock-editor:up:{key}")),
                    ic::UP,
                    can_up,
                    t,
                    move |this, _, cx| this.edit_header_prefs(|p| p.move_up(button), cx),
                    cx,
                ))
                .child(self.editor_step(
                    Spec::new(("header-down", ix), format!("Move {} down", button.label()), format!("dock-editor:down:{key}")),
                    ic::DOWN,
                    can_down,
                    t,
                    move |this, _, cx| this.edit_header_prefs(|p| p.move_down(button), cx),
                    cx,
                ))
            })
            // The grip stays at the left edge: keep its row aligned with the others.
            .when(button.is_grip(), |d| d.child(div().flex_none().w(px(26. * 2. + 9.))))
            .into_any_element()
    }

    /// The popover itself, anchored under the header of `pane`.
    pub(super) fn render_header_editor(&self, pane: PaneId, t: &Theme, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(editor) = self.header_editor.as_ref().filter(|e| e.pane == pane) else { return gpui::Empty.into_any_element() };
        let c = &t.colors;
        let (hover, accent) = (c.hover, c.accent);
        let prefs = self.header.clone();
        let viewport = window.viewport_size();
        let rows: Vec<AnyElement> = prefs.buttons.iter().map(|(button, visible)| self.editor_row(*button, *visible, &prefs, t, cx)).collect();
        let list_max = (viewport.height - px(250.)).max(px(120.));
        let double_click = prefs.double_click_fullscreen;
        let menu = div()
            .id(("header-editor", pane.0))
            .debug_selector(|| "dock-header-editor".to_string())
            .role(Role::Dialog)
            .aria_label("Customize header")
            .key_context("ContextMenu")
            .occlude()
            .track_focus(&editor.focus)
            .capture_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, window, cx| {
                if ev.keystroke.key == "escape" && !ev.keystroke.modifiers.modified() {
                    cx.stop_propagation();
                    this.close_header_editor(window, cx);
                }
            }))
            .on_mouse_down_out(cx.listener(|this, _, window, cx| this.close_header_editor(window, cx)))
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .flex()
            .flex_col()
            .gap(px(8.))
            .w(px(EDITOR_WIDTH))
            .p(px(12.))
            .rounded(t.metrics.radius_lg)
            .border_1()
            .border_color(c.border_strong)
            .bg(c.surface)
            .shadow_lg()
            .font(t.ui_font())
            .text_size(t.metrics.text_base)
            .text_color(c.text)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(glyph(ic::SLIDERS, 18.).text_color(c.accent))
                    .child(div().flex_1().font_weight(FontWeight::SEMIBOLD).text_size(t.metrics.text_lg).child("Customize header"))
                    .child(
                        div()
                            .id("header-editor-close")
                            .debug_selector(|| "dock-editor:close".to_string())
                            .role(Role::Button)
                            .aria_label("Close the header editor")
                            .aria_keyshortcuts("Escape")
                            .focusable()
                            .tab_stop(true)
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(26.))
                            .rounded(t.metrics.radius_sm)
                            .text_color(c.text_muted)
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover))
                            .focus_visible(move |s| s.bg(hover).border_1().border_color(accent))
                            .child(glyph(ic::CLOSE, 14.))
                            .on_click(cx.listener(|this, _, window, cx| {
                                cx.stop_propagation();
                                this.close_header_editor(window, cx);
                            })),
                    ),
            )
            .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child("Applies to the header of every widget, at once."))
            .child(header_preview(&prefs, cx))
            .child(
                div()
                    .id("header-editor-rows")
                    .role(Role::List)
                    .aria_label("Header buttons")
                    .flex()
                    .flex_col()
                    .max_h(list_max)
                    .overflow_y_scroll()
                    .children(rows),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(9.))
                    .h(px(ROW_HEIGHT))
                    .px(px(8.))
                    .border_t_1()
                    .border_color(c.border)
                    .child(self.editor_switch(
                        Spec::new("header-double-click", "Double-click the header to toggle fullscreen", "dock-editor:double-click"),
                        double_click,
                        t,
                        move |this, _, cx| this.edit_header_prefs(|p| p.set_double_click_fullscreen(!double_click), cx),
                        cx,
                    ))
                    .child(div().flex_1().min_w_0().truncate().child("Double-click the header to toggle fullscreen")),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(8.))
                    .child(
                        div()
                            .id("header-editor-reset")
                            .debug_selector(|| "dock-editor:reset".to_string())
                            .role(Role::Button)
                            .aria_label("Reset header to default")
                            .aria_disabled(prefs.is_default())
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .h(px(30.))
                            .px(px(12.))
                            .rounded(t.metrics.radius_sm)
                            .border_1()
                            .border_color(c.border_strong)
                            .text_color(if prefs.is_default() { c.text_faint } else { c.text })
                            .when(prefs.is_default(), |d| d.opacity(0.6))
                            .when(!prefs.is_default(), |d| {
                                d.focusable()
                                    .tab_stop(true)
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(hover))
                                    .focus_visible(move |s| s.shadow(focus_ring(accent)))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.edit_header_prefs(|p| p.reset(), cx);
                                    }))
                            })
                            .child(glyph(ic::UNDO, 14.))
                            .child("Reset to default"),
                    )
                    .child(
                        div()
                            .id("header-editor-done")
                            .debug_selector(|| "dock-editor:done".to_string())
                            .role(Role::Button)
                            .aria_label("Done")
                            .focusable()
                            .tab_stop(true)
                            .flex()
                            .items_center()
                            .h(px(30.))
                            .px(px(14.))
                            .rounded(t.metrics.radius_sm)
                            .bg(accent)
                            .text_color(c.accent_text)
                            .font_weight(FontWeight::SEMIBOLD)
                            .cursor_pointer()
                            .focus_visible(move |s| s.shadow(focus_ring(c.accent_text)))
                            .child("Done")
                            .on_click(cx.listener(|this, _, window, cx| {
                                cx.stop_propagation();
                                this.close_header_editor(window, cx);
                            })),
                    ),
            );
        div()
            .absolute()
            .top(px(46.))
            .left(px(10.))
            .child(mlc_ui_theme::frost(7, None))
            .child(deferred(anchored().snap_to_window_with_margin(px(10.)).child(menu)).priority(9))
            .into_any_element()
    }
}
