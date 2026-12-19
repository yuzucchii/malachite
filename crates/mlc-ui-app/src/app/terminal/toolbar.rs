//! The terminal's tab-strip toolbar (`Widget::toolbar`): the shown folder, the shell's badge and
//! the stop / copy / clear / end-session buttons that the old drawer's header held. It is its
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
    /// Process mode, with commands the session owns: "End session" has something to end.
    ended: bool,
}

impl ToolbarKey {
    fn of(terminal: &Terminal) -> Self {
        let shell = terminal.active.and_then(|id| terminal.shells.get(&id));
        Self {
            location: terminal.location(),
            badge: terminal.badge(),
            running: shell.is_some_and(Shell::running),
            has_output: shell.is_some_and(|s| !s.session.is_empty()),
            copied: terminal.copied,
            ended: matches!(terminal.mode, Mode::Process { .. }) && shell.is_some_and(|s| s.owner.is_some()),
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
                    window.focus(&this.input.focus_handle(cx), cx);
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
            .child(div().flex_none().text_size(t.metrics.text_xs).text_color(c.text_faint).child(key.badge.clone()))
            .when(key.running, |bar| {
                bar.child(button("stop-command", icons::STOP, format!("Stop · {}", keys::label("ctrl-c")).into()).on_click(act(weak.clone(), Terminal::stop)))
            })
            .when(key.has_output, |bar| {
                let copied = key.copied;
                bar.child(
                    button("copy-output", if copied { icons::CHECK } else { icons::COPY }, if copied { "Copied".into() } else { "Copy transcript".into() }).on_click({
                        let weak = weak.clone();
                        move |_, _, cx| {
                            let _ = weak.update(cx, |this, cx| {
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
            .when(key.ended, |bar| {
                bar.child(button("end-session", icons::CLOSE, "End session: stop its processes and start over".into()).on_click(act(weak.clone(), Terminal::end_session)))
            })
            .into_any_element()
    }
}
