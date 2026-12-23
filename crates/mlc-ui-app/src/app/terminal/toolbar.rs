//! The terminal's tab-strip toolbar (`Widget::toolbar`): the shown folder, the shell's badge and
//! the stop / copy / clear / new-session buttons. It is its
//! own entity and re-renders only when what it shows changes, not for every output line.
use gpui::{ClipboardItem, Entity, WeakEntity};
use mlc_ui_kit::{ButtonSize, IconButton, icons};

use super::*;

/// Everything the toolbar displays.
#[derive(PartialEq)]
struct ToolbarKey {
    location: Option<String>,
    badge: SharedString,
    running: bool,
    has_output: bool,
    copied: bool,
    /// Process mode, with a shell: "New session" has something to end.
    live: bool,
}

impl ToolbarKey {
    fn of(terminal: &Terminal) -> Self {
        let shell = terminal.active.and_then(|id| terminal.shells.get(&id));
        Self {
            location: terminal.location(),
            badge: shell.and_then(|s| s.title.clone()).map_or_else(|| terminal.badge(), Into::into),
            running: shell.is_some_and(Shell::running),
            has_output: shell.is_some_and(|s| s.live.is_some() || !s.session.is_empty()),
            copied: terminal.copied,
            live: shell.is_some_and(|s| s.live.is_some()),
        }
    }
}

pub(super) struct TerminalToolbar {
    terminal: WeakEntity<Terminal>,
    shown: Option<ToolbarKey>,
    _watch: Subscription,
}

impl TerminalToolbar {
    pub(super) fn new(owner: &Entity<Terminal>, cx: &mut Context<Self>) -> Self {
        let watch = cx.observe(owner, |this: &mut Self, terminal, cx| {
            let key = ToolbarKey::of(terminal.read(cx));
            if this.shown.as_ref() != Some(&key) {
                this.shown = Some(key);
                cx.notify();
            }
        });
        Self { terminal: owner.downgrade(), shown: None, _watch: watch }
    }
}

impl Render for TerminalToolbar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(owner) = self.terminal.upgrade() else { return div().into_any_element() };
        let key = ToolbarKey::of(owner.read(cx));
        let t = cx.theme();
        let c = &t.colors;
        let button = |id: &'static str, icon: &'static str, tip: SharedString| IconButton::new(id, icon).size(ButtonSize::Sm).tooltip(tip);
        // Each action runs on the terminal, then gives focus back to its input.
        let act = |terminal: WeakEntity<Terminal>, f: fn(&mut Terminal, &mut Context<Terminal>)| {
            move |_: &gpui::ClickEvent, window: &mut Window, cx: &mut App| {
                let _ = terminal.update(cx, |this, cx| {
                    f(this, cx);
                    window.focus(&this.target(cx), cx);
                });
            }
        };
        let weak = self.terminal.clone();
        div()
            .flex_none()
            .flex()
            .items_center()
            .ml(px(8.))
            .mr(px(8.))
            .gap(px(6.))
            .child(div().min_w_0().max_w(px(260.)).truncate().text_size(t.metrics.text_sm).text_color(c.text_muted).child(key.location.clone().unwrap_or_default()))
            .child(div().min_w_0().max_w(px(260.)).truncate().text_size(t.metrics.text_xs).text_color(c.text_faint).child(key.badge.clone()))
            .when(key.running, |bar| {
                bar.child(button("stop-command", icons::STOP, format!("Stop · {}", keys::label("ctrl-c")).into()).on_click(act(weak.clone(), Terminal::stop)))
            })
            .when(key.has_output, |bar| {
                let copied = key.copied;
                bar.child(
                    button("copy-output", if copied { icons::CHECK } else { icons::COPY }, if copied { "Copied".into() } else if key.live { "Copy the selection, or everything".into() } else { "Copy transcript".into() }).on_click({
                        let weak = weak.clone();
                        move |_, _, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                if matches!(this.mode, Mode::Process { .. }) {
                                    return this.copy_output(cx);
                                }
                                if let Some(shell) = this.active.and_then(|id| this.shells.get(&id)) {
                                    cx.write_to_clipboard(ClipboardItem::new_string(shell.session.transcript()));
                                    this.copied = true;
                                    cx.notify();
                                }
                            });
                        }
                    }),
                )
                .child(button("clear-output", icons::TRASH, format!("Clear output · {}", keys::label("ctrl-l")).into()).on_click(act(weak.clone(), Terminal::clear_output)))
            })
            .when(key.live, |bar| {
                bar.child(button("new-session", icons::REFRESH, "New session: end this shell and start another one".into()).on_click(act(weak.clone(), Terminal::restart)))
            })
            .into_any_element()
    }
}
