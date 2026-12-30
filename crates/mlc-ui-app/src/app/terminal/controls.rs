//! What the terminal puts in its pane header (`Widget::controls`): the shown folder and what the shell calls itself, Stop
//! and Copy as buttons, and in the menu Clear and a new session.
use gpui::ClipboardItem;
use mlc_ui_workspace::{MenuChoice, MenuGroup, WidgetAction, WidgetControls};

use super::*;

pub(super) fn of(this: &Entity<Terminal>, cx: &App) -> WidgetControls {
    let me = this.read(cx);
    let shell = me.active.and_then(|id| me.shells.get(&id));
    let badge = shell.and_then(|s| s.title.clone()).map_or_else(|| me.badge(), Into::into);
    let context: Vec<String> = me.location().into_iter().chain([badge.to_string()]).filter(|part| !part.is_empty()).collect();
    let live = shell.is_some_and(|s| s.live.is_some());
    let has_output = live || shell.is_some_and(|s| !s.session.is_empty());
    // Each one runs on the terminal, then gives the keyboard back to it.
    let act = |f: fn(&mut Terminal, &mut Context<Terminal>)| {
        WidgetControls::on(this, move |this, window, cx| {
            f(this, cx);
            window.focus(&this.target(cx), cx);
        })
    };
    let mut actions = Vec::new();
    if shell.is_some_and(Shell::running) {
        actions.push(WidgetAction::new("stop-command", icons::STOP, "Stop", act(Terminal::stop)).keys(keys::label("ctrl-c")));
    }
    if has_output {
        let (icon, label) = match (me.copied, live) {
            (true, _) => (icons::CHECK, "Copied"),
            (_, true) => (icons::COPY, "Copy the selection, or everything"),
            _ => (icons::COPY, "Copy everything"),
        };
        actions.push(WidgetAction::new("copy-output", icon, label, act(Terminal::copy_all)));
    }
    let clear = MenuChoice::act("clear-output", icons::TRASH, "Clear", act(Terminal::clear_output)).keys(keys::label("ctrl-l")).disabled(!has_output);
    let mut acts = vec![clear];
    if matches!(me.mode, Mode::Process { .. }) {
        acts.push(MenuChoice::act("new-session", icons::REFRESH, "End this shell and start another", act(Terminal::restart)).disabled(!live));
    }
    WidgetControls {
        context: (!context.is_empty()).then(|| context.join(" · ").into()),
        actions,
        menu: if shell.is_some() { vec![MenuGroup::new("", acts)] } else { Vec::new() },
    }
}

impl Terminal {
    /// The selection of a live screen, or all of it; the whole transcript of a simulated one.
    fn copy_all(&mut self, cx: &mut Context<Self>) {
        if matches!(self.mode, Mode::Process { .. }) {
            return self.copy_output(cx);
        }
        if let Some(shell) = self.active.and_then(|id| self.shells.get(&id)) {
            cx.write_to_clipboard(ClipboardItem::new_string(shell.session.transcript()));
            self.copied = true;
            cx.notify();
        }
    }
}
