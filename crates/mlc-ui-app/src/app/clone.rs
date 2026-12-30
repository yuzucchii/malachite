//! "Clone project" / "Fork project with history": ask for the folder the copy
//! uses, then `AppStore::clone_project`. Malachite never copies files.
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, IntoElement, ParentElement as _,
    PathPromptOptions, Render, Styled as _, Subscription, Window, div, px,
};
use mlc_protocol::CategoryId;
use mlc_ui_kit::{Button, ButtonSize, Field, InputEvent, Modal, TextInput, icons};
use mlc_ui_nav::expand_home;
use mlc_ui_state::AppStore;
use mlc_ui_theme::ActiveTheme as _;

use super::MalachiteRoot;

pub(super) struct CloneProjectDialog {
    source: CategoryId,
    history: bool,
    name: String,
    path: Entity<TextInput>,
    error: Option<String>,
    busy: bool,
    _subs: Vec<Subscription>,
}

impl EventEmitter<DismissEvent> for CloneProjectDialog {}

impl CloneProjectDialog {
    pub(super) fn new(source: CategoryId, history: bool, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let (name, root) =
            store.read(cx).category(source).map(|c| (c.name.clone(), mlc_ui_state::local_path(&c.root).display().to_string())).unwrap_or_default();
        let path = cx.new(|cx| TextInput::single_line(cx).field("Folder").mono(true).with_text(root));
        let sub = cx.subscribe(&path, |this, _, ev: &InputEvent, cx| match ev {
            InputEvent::Submit(_) => this.submit(cx),
            InputEvent::Changed => {
                if this.error.take().is_some() {
                    cx.notify();
                }
            }
        });
        CloneProjectDialog { source, history, name, path, error: None, busy: false, _subs: vec![sub] }
    }

    fn browse(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose folder".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(p) = paths.into_iter().next()
            {
                let _ = this.update(cx, |this, cx| this.path.update(cx, |i, cx| i.set_text(p.display().to_string(), cx)));
            }
        })
        .detach();
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let raw = self.path.read(cx).text().trim().to_string();
        let root = expand_home(&raw);
        if raw.is_empty() || !root.is_absolute() {
            self.error = Some("Enter an absolute folder path.".into());
            cx.notify();
            return;
        }
        self.busy = true;
        self.error = None;
        cx.notify();
        let (source, history) = (self.source, self.history);
        let task = AppStore::global(cx).update(cx, |s, cx| s.clone_project(source, root, history, cx));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(_) => cx.emit(DismissEvent),
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Focusable for CloneProjectDialog {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.path.focus_handle(cx)
    }
}

impl Render for CloneProjectDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        let (title, icon) = if self.history { ("Fork project with history", icons::FORK) } else { ("Clone project", icons::COPY) };
        Modal::new("clone-project")
            .title(title)
            .icon(icon)
            .description(format!("Copy “{}” (channels, posts and agents) into a new project.", self.name))
            .error(self.error.as_deref())
            .on_close(cx.listener(|_, _, _, cx| cx.emit(DismissEvent)))
            .on_confirm(cx.listener(|this, _, _, cx| this.submit(cx)))
            .footer(
                div()
                    .flex()
                    .gap(px(8.))
                    .child(Button::ghost("clone-cancel", "Cancel").on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))))
                    .child(
                        Button::primary("clone-confirm", if self.history { "Fork project" } else { "Clone project" })
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
                    ),
            )
            .child(
                Field::new("Folder").required(true).child(
                    div()
                        .flex()
                        .min_w_0()
                        .gap(px(8.))
                        .items_center()
                        .child(div().flex_1().min_w_0().child(self.path.clone()))
                        .child(
                            Button::subtle("clone-browse", "Browse")
                                .when(window.viewport_size().width >= px(400.), |b| b.icon(icons::FOLDER))
                                .size(ButtonSize::Lg)
                                .disabled(self.busy)
                                .on_click(cx.listener(|this, _, _, cx| this.browse(cx))),
                        ),
                ),
            )
            .child(div().text_size(t.metrics.text_sm).text_color(t.colors.text_muted).child(
                "Malachite copies channels, posts and agents, not files. If both projects use the same folder, both export to it.",
            ))
    }
}

impl MalachiteRoot {
    /// Ask for the folder of a copy of project `id` (`history`: with conversations).
    pub(super) fn open_clone_dialog(&mut self, id: CategoryId, history: bool, window: &mut Window, cx: &mut Context<Self>) {
        let dialog = cx.new(|cx| CloneProjectDialog::new(id, history, cx));
        let previous = window.focused(cx);
        let sub = cx.subscribe_in(&dialog, window, move |this, _, _: &DismissEvent, window, cx| {
            this.clone_dialog = None;
            if let Some(prev) = &previous {
                window.focus(prev, cx);
            }
            this.chrome_changed(cx);
            cx.notify();
        });
        window.focus(&dialog.focus_handle(cx), cx);
        self.clone_dialog = Some((dialog, sub));
        self.chrome_changed(cx);
        cx.notify();
    }

    /// Whether the clone-project dialog is open.
    pub fn is_clone_dialog_open(&self) -> bool {
        self.clone_dialog.is_some()
    }
}
