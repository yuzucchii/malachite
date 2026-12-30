//! Create and manage dialogs opened through [`crate::open_dialog`] and
//! rendered by the [`crate::NavOverlay`].

use crate::capabilities::CapabilitiesBlock;
use crate::forms::*;
use crate::keys;
use crate::overlay::close_dialog;
use crate::status::{AgentActivity, PERMISSION_MODES, PROVIDERS, permission_mode_index, permission_mode_label, provider_label};
use gpui::prelude::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use gpui::{App, Context, Entity, FocusHandle, Focusable, PathPromptOptions, Subscription, Window, div, px};
use mlc_protocol::pragma::{self, Block, is_pragma};
use mlc_protocol::tuning::SOUL_MAX_CHARS;
use mlc_protocol::*;
use mlc_ui_kit::{
    Button, ButtonSize, Checkbox, Collapsible, Field, InputEvent, Modal, Select, SelectEvent, SelectOption, Slider, Switch, Tabs, TabsVariant,
    TextArea, TextInput, Tooltip, icons,
};
use mlc_ui_state::{AppStore, PragmaTerms, Surface};
use mlc_ui_theme::ActiveTheme;

/// A preview shares the same columns, inset and truncation rules as the form.
fn preview(glyph: &'static str, label: &'static str, value: String, cx: &App) -> gpui::Div {
    let t = cx.theme();
    div()
        .flex()
        .w_full()
        .min_w_0()
        .gap(px(12.))
        .p(px(14.))
        .items_center()
        .bg(t.colors.background)
        .rounded(px(12.))
        .child(
            div()
                .font_family(icons::FONT)
                .text_size(t.metrics.text_lg)
                .text_color(t.colors.text_muted)
                .child(glyph),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap(px(3.))
                .child(
                    div()
                        .text_size(t.metrics.text_xs)
                        .text_color(t.colors.text_muted)
                        .child(label),
                )
                .child(
                    div()
                        .id(label)
                        .truncate()
                        .text_ellipsis_middle()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .tooltip(mlc_ui_kit::Tooltip::text(value.clone()))
                        .child(value),
                ),
        )
}

// Stacked fields need separate rows so the modal can scroll to each control.
fn pair(stacked: bool, left: Field, right: Field) -> Vec<gpui::AnyElement> {
    if stacked {
        return vec![left.into_any_element(), right.into_any_element()];
    }
    vec![
        div()
            .flex()
            .gap(px(16.))
            .w_full()
            .min_w_0()
            .child(div().flex_1().min_w_0().child(left))
            .child(div().flex_1().min_w_0().child(right))
            .into_any_element(),
    ]
}

/// Show validation next to the affected control and service errors in the footer.
#[derive(Default)]
struct Feedback {
    message: Option<String>,
    invalid: Option<FocusHandle>,
    pending_focus: bool,
}

impl Feedback {
    fn clear(&mut self) {
        *self = Self::default();
    }

    fn show(&mut self, message: String, invalid: Option<FocusHandle>) {
        self.message = Some(message);
        self.pending_focus = invalid.is_some();
        self.invalid = invalid;
    }

    fn focus_once(&mut self, window: &mut Window, cx: &mut App) {
        if std::mem::take(&mut self.pending_focus)
            && let Some(handle) = self.invalid.clone()
        {
            window.defer(cx, move |w, cx| w.focus(&handle, cx));
        }
    }

    fn field(&self, control: &impl Focusable, cx: &App) -> Option<String> {
        self.message
            .as_ref()
            .filter(|_| self.invalid.as_ref() == Some(&control.focus_handle(cx)))
            .cloned()
    }

    fn banner(&self) -> Option<&str> {
        self.message.as_deref().filter(|_| self.invalid.is_none())
    }
}

pub(crate) fn footer<T: 'static>(
    primary_label: &'static str,
    busy: bool,
    danger: bool,
    window: &Window,
    cx: &Context<T>,
    on_primary: impl Fn(&mut T, &mut Context<T>) + 'static,
) -> impl IntoElement {
    let compact = window.viewport_size().width < px(440.);
    let size = if compact || window.viewport_size().height < px(420.) {
        ButtonSize::Md
    } else {
        ButtonSize::Lg
    };
    let label = if busy { "Working…" } else { primary_label };
    let primary = if danger {
        Button::danger("nav-dialog-ok", label)
    } else {
        Button::primary("nav-dialog-ok", label)
    };
    let t = cx.theme();
    div()
        .debug_selector(|| "nav-dialog-footer".into())
        .flex()
        .w_full()
        .items_center()
        .gap(px(8.))
        .min_w_0()
        .when(!danger && !compact, |d| {
            d.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .text_size(t.metrics.text_xs)
                    .text_color(t.colors.text_muted)
                    .child(mlc_ui_kit::Kbd::new(keys::label("secondary-enter"))),
            )
        })
        .child(div().flex_1())
        .child(
            Button::ghost("nav-dialog-cancel", "Cancel")
                .size(size)
                .on_click(|_, _, cx| close_dialog(cx)),
        )
        .child(
            primary
                .size(size)
                .disabled(busy)
                .on_click(cx.listener(move |this, _, _, cx| on_primary(this, cx))),
        )
}

/// Subscribe to an input: Enter submits, edits clear the error.
fn wire_input<T: 'static>(
    input: &Entity<TextInput>,
    cx: &mut Context<T>,
    clear_error: fn(&mut T),
    submit: fn(&mut T, &mut Context<T>),
) -> Subscription {
    cx.subscribe(input, move |this, _, ev: &InputEvent, cx| match ev {
        InputEvent::Submit(_) => submit(this, cx),
        InputEvent::Changed => {
            clear_error(this);
            cx.notify();
        }
    })
}

// ───────────────────────────── new category ─────────────────────────────

/// "Add project": root directory (absolute) + name (defaults to the dir name).
pub struct CategoryDialog {
    name: Entity<TextInput>,
    path: Entity<TextInput>,
    auto_name: String,
    error: Feedback,
    busy: bool,
    _subs: Vec<Subscription>,
}

impl CategoryDialog {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| TextInput::single_line(cx).field("Project name").placeholder("my-project"));
        let path = cx.new(|cx| {
            TextInput::single_line(cx)
                .field("Root directory")
                .placeholder("/Users/me/src/my-project")
                .mono(true)
        });
        let mut subs = vec![
            wire_input(&name, cx, |t| t.error.clear(), Self::submit),
            wire_input(&path, cx, |t| t.error.clear(), Self::submit),
        ];
        // Keep the name in sync with the directory until the user edits it.
        subs.push(cx.subscribe(&path, |this, path, ev: &InputEvent, cx| {
            if *ev != InputEvent::Changed {
                return;
            }
            let dir = dir_name(&expand_home(path.read(cx).text())).unwrap_or_default();
            if this.name.read(cx).text() == this.auto_name && dir != this.auto_name {
                this.auto_name = dir.clone();
                this.name.update(cx, |n, cx| n.set_text(dir, cx));
            }
        }));
        Self {
            name,
            path,
            auto_name: String::new(),
            error: Feedback::default(),
            busy: false,
            _subs: subs,
        }
    }

    pub fn name_input(&self) -> &Entity<TextInput> {
        &self.name
    }
    pub fn path_input(&self) -> &Entity<TextInput> {
        &self.path
    }
    pub fn error(&self) -> Option<&str> {
        self.error.message.as_deref()
    }
    pub fn is_busy(&self) -> bool {
        self.busy
    }
    pub fn initial_focus(&self, cx: &App) -> FocusHandle {
        self.path.focus_handle(cx)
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
                let _ = this.update(cx, |this, cx| {
                    this.path.update(cx, |i, cx| i.set_text(p.display().to_string(), cx))
                });
            }
        })
        .detach();
    }

    pub fn submit(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let (name, root) = match validate_category(self.name.read(cx).text(), self.path.read(cx).text()) {
            Ok(v) => v,
            Err(e) => {
                let target = if expand_home(self.path.read(cx).text()).is_absolute() {
                    self.name.focus_handle(cx)
                } else {
                    self.path.focus_handle(cx)
                };
                self.error.show(e, Some(target));
                cx.notify();
                return;
            }
        };
        self.error.clear();
        self.busy = true;
        cx.notify();
        let task = AppStore::global(cx).update(cx, |s, cx| s.create_category(name, root, cx));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match res {
                    Ok(cat) => {
                        AppStore::global(cx).update(cx, |s, cx| s.select_category(Some(cat.id), cx));
                        close_dialog(cx);
                    }
                    Err(e) => this.error.show(e, None),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for CategoryDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.error.focus_once(window, cx);
        Modal::new("nav-new-category")
            .title("Add project")
            .icon(icons::ADD_FOLDER)
            .description("Choose a folder on this computer.")
            .on_close(|_, _, cx| close_dialog(cx))
            .on_confirm(cx.listener(|this, _, _, cx| this.submit(cx)))
            .child(
                Field::new("Root directory")
                    .required(true)
                    .error(self.error.field(&self.path, cx))
                    .child(
                        div()
                            .flex()
                            .min_w_0()
                            .gap(px(8.))
                            .items_center()
                            .child(div().flex_1().min_w_0().child(self.path.clone()))
                            .child(
                                Button::subtle("nav-browse", "Browse")
                                    .when(window.viewport_size().width >= px(400.), |b| b.icon(icons::FOLDER))
                                    .size(ButtonSize::Lg)
                                    .disabled(self.busy)
                                    .on_click(cx.listener(|this, _, _, cx| this.browse(cx))),
                            ),
                    ),
            )
            .child(
                Field::new("Project name")
                    .optional()
                    .hint("Leave blank to use the folder name.")
                    .error(self.error.field(&self.name, cx))
                    .child(self.name.clone()),
            )
            .when_some(
                validate_category(self.name.read(cx).text(), self.path.read(cx).text()).ok(),
                |m, (name, root)| {
                    m.child(preview(
                        icons::FOLDER,
                        "Workspace preview",
                        format!("{name}  ·  {}", root.display()),
                        cx,
                    ))
                },
            )
            .error(self.error.banner())
            .footer(footer("Add project", self.busy, false, window, cx, Self::submit))
    }
}

// ───────────────────────────── new channel / forum ─────────────────────────────

fn name_error(kind: ChannelKind, raw: &str, error: String) -> String {
    if !raw.trim().is_empty() && normalize_channel_name(raw).is_empty() {
        return "Include a letter, number or underscore.".into();
    }
    if kind == ChannelKind::Forum {
        error.replace("Channel", "Forum").replace("channel", "forum")
    } else {
        error
    }
}

/// New text channel or forum in a category.
pub struct ChannelDialog {
    category: CategoryId,
    kind: ChannelKind,
    name: Entity<TextInput>,
    topic: Entity<TextInput>,
    error: Feedback,
    busy: bool,
    _subs: Vec<Subscription>,
}

impl ChannelDialog {
    pub fn new(category: CategoryId, kind: ChannelKind, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| TextInput::single_line(cx).field("Name").placeholder("design-review"));
        let topic = cx.new(|cx| TextInput::single_line(cx).field("Topic").placeholder("What belongs here?"));
        let subs = vec![
            wire_input(&name, cx, |t| t.error.clear(), Self::submit),
            wire_input(&topic, cx, |t| t.error.clear(), Self::submit),
        ];
        Self {
            category,
            kind,
            name,
            topic,
            error: Feedback::default(),
            busy: false,
            _subs: subs,
        }
    }

    pub fn kind(&self) -> ChannelKind {
        self.kind
    }
    pub fn set_kind(&mut self, kind: ChannelKind, cx: &mut Context<Self>) {
        self.kind = kind;
        self.error.clear();
        cx.notify();
    }
    pub fn name_input(&self) -> &Entity<TextInput> {
        &self.name
    }
    pub fn topic_input(&self) -> &Entity<TextInput> {
        &self.topic
    }
    pub fn error(&self) -> Option<&str> {
        self.error.message.as_deref()
    }
    pub fn initial_focus(&self, cx: &App) -> FocusHandle {
        self.name.focus_handle(cx)
    }

    pub fn submit(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let (name, topic) = match validate_channel(self.name.read(cx).text(), self.topic.read(cx).text()) {
            Ok(v) => v,
            Err(e) => {
                let message = name_error(self.kind, self.name.read(cx).text(), e);
                self.error.show(message, Some(self.name.focus_handle(cx)));
                cx.notify();
                return;
            }
        };
        self.error.clear();
        self.busy = true;
        cx.notify();
        let (category, kind) = (self.category, self.kind);
        let task = AppStore::global(cx).update(cx, |s, cx| s.create_channel(category, name, kind, topic, cx));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match res {
                    Ok(_) => close_dialog(cx),
                    Err(e) => this.error.show(e, None),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for ChannelDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.error.focus_once(window, cx);
        let cat_name = AppStore::global(cx)
            .read(cx)
            .category(self.category)
            .map(|c| c.name.clone())
            .unwrap_or_default();
        let raw = self.name.read(cx).text();
        let preview = normalize_channel_name(raw);
        let error = self.error.field(&self.name, cx).or_else(|| {
            if raw.trim().is_empty() {
                return None;
            }
            validate_channel(raw, "").err().map(|e| name_error(self.kind, raw, e))
        });
        let forum = self.kind == ChannelKind::Forum;
        Modal::new("nav-new-channel")
            .title(if forum { "New forum" } else { "New channel" })
            .icon(if forum { icons::FORUM } else { icons::HASH })
            .when(!cat_name.is_empty(), |m| m.description(cat_name))
            .on_close(|_, _, cx| close_dialog(cx))
            .on_confirm(cx.listener(|this, _, _, cx| this.submit(cx)))
            .child(
                Tabs::new("nav-channel-kind")
                    .label("Channel type")
                    .variant(TabsVariant::Segmented)
                    .full_width()
                    .item(mlc_ui_kit::TabItem::new("Text channel").icon(icons::HASH))
                    .item(mlc_ui_kit::TabItem::new("Forum").icon(icons::FORUM))
                    .selected(forum as usize)
                    .on_select(cx.listener(|this, ix: &usize, _, cx| {
                        let kind = if *ix == 1 { ChannelKind::Forum } else { ChannelKind::Text };
                        this.set_kind(kind, cx);
                    })),
            )
            .child(
                Field::new("Name")
                    .required(true)
                    .error(error)
                    .hint(if !preview.is_empty() && preview != raw {
                        format!("Shown as {}{preview}", if forum { "" } else { "#" })
                    } else {
                        "Up to 100 characters. Spaces become hyphens.".to_owned()
                    })
                    .child(self.name.clone()),
            )
            .child(Field::new("Topic").optional().child(self.topic.clone()))
            .error(self.error.banner())
            .footer(footer(
                if forum { "Create forum" } else { "Create channel" },
                self.busy,
                false,
                window,
                cx,
                Self::submit,
            ))
    }
}

// ───────────────────────────── new forum post ─────────────────────────────

/// New post (thread) in a forum, with an optional first message.
pub struct PostDialog {
    forum: ChannelId,
    title: Entity<TextInput>,
    tags: Entity<TextInput>,
    message: Entity<TextArea>,
    error: Feedback,
    busy: bool,
    _subs: Vec<Subscription>,
}

impl PostDialog {
    pub fn new(forum: ChannelId, cx: &mut Context<Self>) -> Self {
        let title = cx.new(|cx| TextInput::single_line(cx).field("Title").placeholder("What’s the topic?"));
        let tags = cx.new(|cx| {
            TextInput::single_line(cx)
                .field("Tags")
                .placeholder("bug, performance, testing")
        });
        let message = cx.new(|cx| {
            TextArea::multi_line(cx)
                .field("First message")
                .placeholder("Add details or ask a question")
                .bordered(true)
                .rows(3, 6)
                .submit_on_enter(false)
        });
        let subs = vec![
            wire_input(&title, cx, |t| t.error.clear(), Self::submit),
            wire_input(&tags, cx, |t| t.error.clear(), Self::submit),
            wire_input(&message, cx, |t| t.error.clear(), Self::submit),
        ];
        Self {
            forum,
            title,
            tags,
            message,
            error: Feedback::default(),
            busy: false,
            _subs: subs,
        }
    }

    pub fn title_input(&self) -> &Entity<TextInput> {
        &self.title
    }
    pub fn tags_input(&self) -> &Entity<TextInput> {
        &self.tags
    }
    pub fn message_input(&self) -> &Entity<TextArea> {
        &self.message
    }
    pub fn error(&self) -> Option<&str> {
        self.error.message.as_deref()
    }
    pub fn initial_focus(&self, cx: &App) -> FocusHandle {
        self.title.focus_handle(cx)
    }

    pub fn submit(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let (title, tags) = match validate_post(self.title.read(cx).text(), self.tags.read(cx).text()) {
            Ok(v) => v,
            Err(e) => {
                self.error.show(e, Some(self.title.focus_handle(cx)));
                cx.notify();
                return;
            }
        };
        let message = self.message.read(cx).text().trim().to_string();
        self.error.clear();
        self.busy = true;
        cx.notify();
        let forum = self.forum;
        let store = AppStore::global(cx);
        let task = store.update(cx, |s, cx| s.create_thread(forum, title, tags, cx));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match res {
                    Ok(thread) => {
                        if !message.is_empty() {
                            let room = Room::thread(forum, thread.id);
                            store.update(cx, |s, cx| s.send_message(room, message, cx)).detach();
                        }
                        close_dialog(cx);
                    }
                    Err(e) => this.error.show(e, None),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for PostDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.error.focus_once(window, cx);
        let store = AppStore::global(cx);
        let s = store.read(cx);
        let destination = s
            .channel(self.forum)
            .map(|ch| {
                s.category(ch.category)
                    .map(|project| format!("{} / {}", project.name, ch.name))
                    .unwrap_or_else(|| ch.name.clone())
            })
            .unwrap_or_else(|| "Forum".into());
        Modal::new("nav-new-post")
            .title("New post")
            .icon(icons::FORUM)
            .description(destination)
            .on_close(|_, _, cx| close_dialog(cx))
            .on_confirm(cx.listener(|this, _, _, cx| this.submit(cx)))
            .child(
                Field::new("Title")
                    .required(true)
                    .error(self.error.field(&self.title, cx))
                    .child(self.title.clone()),
            )
            .child(
                Field::new("Tags")
                    .optional()
                    .hint("Separate tags with commas or spaces.")
                    .child(self.tags.clone()),
            )
            .child(Field::new("First message").optional().child(self.message.clone()))
            .error(self.error.banner())
            .footer(footer("Create post", self.busy, false, window, cx, Self::submit))
    }
}

// ───────────────────────────── model, effort and tuning (shared) ─────────────────────────────

fn provider_options(cx: &App) -> Vec<SelectOption> {
    let store = AppStore::global(cx);
    let s = store.read(cx);
    let mock = s.source_name() == "mock";
    let builtin: Vec<_> = PROVIDERS.iter().copied().filter(|(v, _)| mock || *v != "custom:mock").collect();
    provider_choices(&s.providers.list, &builtin)
        .into_iter()
        .map(|c| {
            let sign_in = c.value.parse::<ProviderId>().ok().and_then(|p| s.auth_for(&p)).map(|a| match &a.state {
                AuthState::SignedIn { .. } => "signed in",
                AuthState::SignedOut => "signed out",
                AuthState::External { .. } => "external",
                AuthState::Error { .. } => "error",
            });
            let detail = sign_in.map(str::to_owned).or(c.detail);
            let o = SelectOption::new(c.value, c.label);
            match detail {
                Some(d) => o.detail(d),
                None => o,
            }
        })
        .collect()
}

/// Provider select, model field and what goes with them (model suggestions, a note about the provider's account):
/// shared by the spawn dialog and the agent editor.
struct ModelFields {
    provider: Entity<Select>,
    model: Entity<TextInput>,
    /// The model an untouched field follows when the provider changes.
    default_model: String,
    /// `ListModels` answers for providers whose models the store's list does not hold (the store keeps the list of
    /// every provider's models only when the daemon sends one; OpenRouter's has hundreds). An empty entry: asked for.
    fetched: Rc<RefCell<HashMap<ProviderId, Vec<ModelInfo>>>>,
}

impl ModelFields {
    fn new<T: 'static>(provider: &ProviderId, model: String, cx: &mut Context<T>) -> Self {
        let value = provider.to_string();
        let mut opts = provider_options(cx);
        // A provider the agent already runs on stays selectable even when the list no longer offers it.
        if !opts.iter().any(|o| o.value.as_ref() == value) {
            opts.push(SelectOption::new(value.clone(), provider_label(provider)));
        }
        let ix = opts.iter().position(|o| o.value.as_ref() == value);
        Self {
            provider: cx.new(|cx| Select::new(opts, cx).field("Provider").selected_index(ix)),
            model: cx.new(|cx| TextInput::single_line(cx).field("Model").with_text(model.clone()).mono(true)),
            default_model: model,
            fetched: Rc::default(),
        }
    }

    /// Run `f` on the models of `provider`: the store's list when it has them, else what `ListModels` answered.
    fn with_models<R>(&self, provider: &ProviderId, cx: &App, f: impl FnOnce(&[ModelInfo]) -> R) -> R {
        let store = AppStore::global(cx);
        let s = store.read(cx);
        if s.models.iter().any(|m| &m.provider == provider) {
            return f(&s.models);
        }
        let fetched = self.fetched.borrow();
        f(fetched.get(provider).map_or(&[], Vec::as_slice))
    }

    /// Ask for the selected provider's models when the store has none; `then` runs once they arrive.
    fn fetch<T: 'static>(&self, then: fn(&mut T, &mut Context<T>), cx: &mut Context<T>) {
        let Some(provider) = self.selected_provider(cx) else { return };
        let known = AppStore::global(cx).read(cx).models.iter().any(|m| m.provider == provider);
        if known || self.fetched.borrow().contains_key(&provider) {
            return;
        }
        self.fetched.borrow_mut().insert(provider.clone(), Vec::new());
        let task = AppStore::global(cx).update(cx, |s, cx| s.list_models(Some(provider.clone()), cx));
        let fetched = self.fetched.clone();
        cx.spawn(async move |this, cx| {
            // A refusal leaves the typed model unchecked, as before: the field still takes any id.
            if let Ok(models) = task.await {
                fetched.borrow_mut().insert(provider, models);
                let _ = this.update(cx, then);
            }
        })
        .detach();
    }

    fn selected_provider(&self, cx: &App) -> Option<ProviderId> {
        self.provider.read(cx).selected_value().and_then(|v| v.parse().ok())
    }

    /// The selected provider and what the store knows about the typed model.
    fn target(&self, cx: &App) -> (Option<ProviderId>, Option<ModelCaps>) {
        let provider = self.selected_provider(cx);
        let caps = provider
            .as_ref()
            .and_then(|p| self.with_models(p, cx, |models| model_caps(models, p, self.model.read(cx).text()).cloned()));
        (provider, caps)
    }

    /// A Capabilities block that starts on the chosen model. `agent`: the agent being edited (its route).
    fn capabilities_block<T>(
        &self,
        agent: Option<AgentId>,
        provider: Option<ProviderId>,
        caps: Option<ModelCaps>,
        cx: &mut Context<T>,
    ) -> Entity<CapabilitiesBlock> {
        let model = self.model.read(cx).text().to_string();
        cx.new(|cx| {
            let mut block = CapabilitiesBlock::new(agent, cx);
            block.set_target(provider, &model, caps, cx);
            block
        })
    }

    /// Hand the chosen model to the Capabilities block (nothing happens when it did not change).
    fn follow(&self, block: &Entity<CapabilitiesBlock>, provider: Option<ProviderId>, caps: Option<ModelCaps>, cx: &mut App) {
        let model = self.model.read(cx).text().to_string();
        block.update(cx, |b, cx| b.set_target(provider, &model, caps, cx));
    }

    /// The provider select was changed: an untouched model follows the provider's default.
    fn provider_changed(&mut self, cx: &mut App) {
        let Some(provider) = self.selected_provider(cx) else { return };
        let new_default = self.with_models(&provider, cx, |models| default_model_for(&provider, models));
        let current = self.model.read(cx).text().trim().to_string();
        if current.is_empty() || current == self.default_model {
            self.model.update(cx, |m, cx| m.set_text(new_default.clone(), cx));
        }
        self.default_model = new_default;
    }

    /// The provider list arrives after the dialog opens (and changes with the keys): refresh the options.
    fn sync_options(&self, cx: &mut App) {
        let mut opts = provider_options(cx);
        let selected = self.provider.read(cx).selected_option().cloned();
        if let Some(sel) = selected
            && !opts.iter().any(|o| o.value == sel.value)
        {
            opts.push(sel);
        }
        if self.provider.read(cx).options() != opts.as_slice() {
            self.provider.update(cx, |p, cx| p.set_options(opts, cx));
        }
    }

    /// Provider and model side by side, the matching models as chips, and a note about the account.
    fn render(&self, stacked: bool, busy: bool, errors: (Option<String>, Option<String>), cx: &App) -> Vec<gpui::AnyElement> {
        let t = cx.theme();
        let provider = self.selected_provider(cx);
        let current_model = self.model.read(cx).text().to_string();
        let store = AppStore::global(cx);
        let s = store.read(cx);
        let suggestions: Vec<(String, String)> = provider
            .as_ref()
            .map(|p| {
                self.with_models(p, cx, |models| {
                    model_matches(models, p, &current_model, 8)
                        .into_iter()
                        .map(|m| (m.id.clone(), m.display_name.clone()))
                        .collect()
                })
            })
            .unwrap_or_default();
        let note = provider.as_ref().and_then(|p| {
            let account = s.auth_for(p).and_then(|a| match &a.state {
                AuthState::SignedOut => Some("Sign in from Settings → Providers.".to_owned()),
                AuthState::External { .. } if s.source_name() == "mock" => Some("This preview uses a simulated account.".to_owned()),
                AuthState::External { detail } => Some(detail.clone()),
                AuthState::Error { message } => Some(message.clone()),
                AuthState::SignedIn { .. } => None,
            });
            account.or_else(|| s.provider(p).filter(|st| st.reach == Reach::Unavailable).and_then(|st| st.note.clone()))
        });
        let mut out = pair(
            stacked,
            Field::new("Provider")
                .required(true)
                .error(errors.0)
                .child(self.provider.clone()),
            Field::new("Model")
                .required(true)
                .when(provider.as_ref().is_some_and(|p| *p == ProviderId::OpenRouter), |f| {
                    f.hint("Type to search every OpenRouter model.")
                })
                .error(errors.1)
                .child(self.model.clone()),
        );
        if suggestions.iter().any(|(id, _)| id != &current_model) {
            let model = self.model.clone();
            out.push(
                div()
                    .flex()
                    .flex_wrap()
                    .w_full()
                    .min_w_0()
                    .gap(t.metrics.gap_sm)
                    .children(suggestions.into_iter().enumerate().map(|(ix, (id, label))| {
                        let selected = id == current_model;
                        let label = if label.trim().is_empty() { id.clone() } else { label };
                        let model = model.clone();
                        div().min_w_0().max_w(gpui::relative(1.)).child(
                            Button::subtle(("nav-model-sugg", ix), label)
                                .size(ButtonSize::Sm)
                                .selected(selected)
                                .tooltip(id.clone())
                                .disabled(busy)
                                .on_click(move |_, _, cx| model.update(cx, |m, cx| m.set_text(id.clone(), cx))),
                        )
                    }))
                    .into_any_element(),
            );
        }
        if let Some(note) = note {
            out.push(
                div()
                    .id("provider-note")
                    .role(gpui::Role::Status)
                    .aria_label(note.clone())
                    .tooltip(mlc_ui_kit::Tooltip::text(note.clone()))
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap(t.metrics.gap)
                    .text_size(t.metrics.text_sm)
                    .line_height(px(20.))
                    .text_color(t.colors.text_muted)
                    .child(
                        div()
                            .flex_none()
                            .font_family(icons::FONT)
                            .text_size(t.metrics.text_lg)
                            .text_color(t.colors.info)
                            .child(icons::INFO),
                    )
                    .child(div().flex_1().min_w_0().line_clamp(2).child(note))
                    .into_any_element(),
            );
        }
        out
    }
}

// ───────────────────────────── Pragma: the higher-usage terms ─────────────────────────────

/// The flame that marks Pragma ("fire" in the icon font).
pub(crate) const PRAGMA_ICON: &str = "\u{e242}";

/// The question a dialog asks before it stores Pragma (docs/specs/pragma.md §7), shown in place of its form.
struct PragmaAsk {
    terms: PragmaTerms,
    /// The model the terms were written for: agreeing counts for it alone.
    target: (ProviderId, String),
    dont_ask: bool,
    /// Around the Cancel button, where the focus starts.
    focus: FocusHandle,
    pending_focus: bool,
}

/// A dialog that can store Pragma.
trait AsksPragma: Sized + 'static {
    /// The open question, and the model the owner agreed to it for.
    fn pragma_ask(&mut self) -> (&mut Option<PragmaAsk>, &mut Option<(ProviderId, String)>);
    fn form_focus(&self, cx: &App) -> FocusHandle;
    fn send(&mut self, cx: &mut Context<Self>);

    /// Pragma is about to be stored for `name`: open the question unless it is off or answered. True: it is open now.
    fn ask_pragma(&mut self, name: &str, provider: &ProviderId, model: &str, cx: &mut Context<Self>) -> bool {
        let target = (provider.clone(), model.to_owned());
        let store = AppStore::global(cx);
        let terms = {
            let s = store.read(cx);
            s.pragma.settings.ask.then(|| s.pragma_terms(name, provider, model))
        };
        let focus = cx.focus_handle();
        let (ask, agreed) = self.pragma_ask();
        let Some(terms) = terms.filter(|_| agreed.as_ref() != Some(&target)) else { return false };
        *ask = Some(PragmaAsk { terms, target, dont_ask: false, focus, pending_focus: true });
        cx.notify();
        true
    }

    fn accept_pragma(&mut self, cx: &mut Context<Self>) {
        let (ask, agreed) = self.pragma_ask();
        let Some(ask) = ask.take() else { return };
        *agreed = Some(ask.target);
        if ask.dont_ask {
            AppStore::global(cx).update(cx, |s, cx| s.set_pragma_ask(false, cx)).detach();
        }
        cx.notify();
        self.send(cx);
    }

    /// Back to the form: nothing is stored, the tick neither.
    fn refuse_pragma(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        *self.pragma_ask().0 = None;
        let focus = self.form_focus(cx);
        window.defer(cx, move |w, cx| w.focus(&focus, cx));
        cx.notify();
    }

    /// The question, while it is open.
    fn render_pragma_ask(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<Modal> {
        let ask = self.pragma_ask().0.as_mut()?;
        if std::mem::take(&mut ask.pending_focus) {
            let focus = ask.focus.clone();
            // The handle sits right before Cancel in the tab order.
            window.defer(cx, move |w, cx| {
                w.focus(&focus, cx);
                w.focus_next(cx);
            });
        }
        let (title, lines, dont_ask, focus) = (ask.terms.title.clone(), ask.terms.lines.clone(), ask.dont_ask, ask.focus.clone());
        let compact = window.viewport_size().width < px(440.) || window.viewport_size().height < px(420.);
        let size = if compact { ButtonSize::Md } else { ButtonSize::Lg };
        let color = cx.theme().colors.text;
        Some(
            Modal::new("nav-pragma-terms")
                .title(title)
                .icon(PRAGMA_ICON)
                .on_close(cx.listener(|this, _, window, cx| this.refuse_pragma(window, cx)))
                .children(lines.into_iter().map(|line| div().w_full().min_w_0().line_height(px(22.)).text_color(color).child(line)))
                .child(
                    Checkbox::new("nav-pragma-dont-ask", dont_ask)
                        .label(PragmaTerms::DONT_ASK)
                        .on_change(cx.listener(|this, on: &bool, _, cx| {
                            if let Some(ask) = this.pragma_ask().0.as_mut() {
                                ask.dont_ask = *on;
                            }
                            cx.notify();
                        })),
                )
                .footer(
                    div()
                        .flex()
                        .w_full()
                        .min_w_0()
                        .items_center()
                        .justify_end()
                        .gap(px(8.))
                        .child(
                            div().flex_none().track_focus(&focus).child(
                                Button::ghost("nav-pragma-cancel", PragmaTerms::CANCEL)
                                    .size(size)
                                    .on_click(cx.listener(|this, _, window, cx| this.refuse_pragma(window, cx))),
                            ),
                        )
                        .child(
                            Button::primary("nav-pragma-accept", PragmaTerms::ACCEPT)
                                .size(size)
                                .on_click(cx.listener(|this, _, _, cx| this.accept_pragma(cx))),
                        ),
                ),
        )
    }
}

/// [`AppStore::spawn_on`].
/// What an agent may do in a mode, under the dialog's permission field.
fn mode_words(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::ReadOnly => "Reads and runs commands that change nothing. Asks before every change.",
        PermissionMode::WorkspaceWrite => "Can edit workspace files. Risky commands need approval.",
        PermissionMode::FullAuto => "Runs allowed commands without asking for approval.",
    }
}

fn spawn_on(cx: &App) -> Option<bool> { AppStore::global(cx).read(cx).spawn_on() }

/// The rows of the effort picker. Of them only Pragma has a detail that says why it cannot be chosen: it is greyed out then.
fn effort_options(rows: Vec<(String, &'static str, Option<&'static str>)>) -> Vec<SelectOption> {
    rows.into_iter()
        .map(|(value, label, detail)| {
            let blocked = is_pragma(Some(&value)) && detail.is_some();
            let o = SelectOption::new(value, label).disabled(blocked);
            match detail {
                Some(d) => o.detail(d),
                None => o,
            }
        })
        .collect()
}

fn key_options(choices: Vec<KeyChoice>) -> Vec<SelectOption> {
    choices
        .into_iter()
        .map(|c| {
            let o = SelectOption::new(c.value, c.label);
            if c.detail.is_empty() { o } else { o.detail(c.detail) }
        })
        .collect()
}

/// A small muted line under a control.
fn note_line(text: impl Into<gpui::SharedString>, cx: &App) -> gpui::Div {
    let t = cx.theme();
    div()
        .min_w_0()
        .text_size(t.metrics.text_xs)
        .line_height(px(16.))
        .text_color(t.colors.text_muted)
        .line_clamp(2)
        .child(text.into())
}

/// The choices that depend on the model, as controls: effort, thinking, fast, guardrails, and (collapsed by default)
/// summaries, API key and spawning. The dialogs hand it the model they have; it keeps the form.
struct TuningPanel {
    form: TuningForm,
    /// Whose tuning this is: the agent's name and bookkeeping (empty for a new agent). They decide about Pragma.
    who: (String, AgentMeta),
    provider: Option<ProviderId>,
    caps: Option<ModelCaps>,
    effort: Entity<Select>,
    key: Entity<Select>,
    /// The soul, free text of the person's own.
    soul: Entity<TextArea>,
    /// The soul text the form and the field last agreed on. Store updates re-sync the panel often; a keystroke whose
    /// `Changed` has not arrived yet must not be taken for a change of the form and written back over.
    soul_seen: String,
    advanced_open: bool,
    _subs: Vec<Subscription>,
}

impl TuningPanel {
    fn new(form: TuningForm, who: (String, AgentMeta), provider: Option<ProviderId>, caps: Option<ModelCaps>, cx: &mut Context<Self>) -> Self {
        let effort = cx.new(|cx| Select::new(Vec::new(), cx).field("Effort").placeholder("Not available"));
        let key = cx.new(|cx| Select::new(Vec::new(), cx).field("API key").placeholder("No keys"));
        // Empty unless the agent has a soul; the placeholder is a hint and never a value.
        let soul_text = form.soul.clone();
        let soul = cx.new(|cx| {
            TextArea::multi_line(cx)
                .field("Soul")
                .placeholder(SOUL_PLACEHOLDER)
                .with_text(soul_text)
                .bordered(true)
                .rows(3, 6)
                .submit_on_enter(false)
        });
        let store = AppStore::global(cx);
        let subs = vec![
            cx.subscribe(&soul, |this, input, ev: &InputEvent, cx| {
                if *ev != InputEvent::Changed {
                    return;
                }
                let text = input.read(cx).text().to_owned();
                // Over the limit (typed or pasted): cut it, which comes back here as one more change.
                if let Some(capped) = soul_cap(&text) {
                    input.update(cx, |i, cx| i.set_text(capped, cx));
                    return;
                }
                this.soul_seen.clone_from(&text);
                this.form.soul = text;
                cx.notify();
            }),
            cx.subscribe(&effort, |this, _, ev: &SelectEvent, cx| {
                let SelectEvent::Changed(_, value) = ev;
                // The row is greyed out while something blocks it; a list from before that must not store it either.
                if !is_pragma(Some(value)) || this.pragma_block(cx).is_none() {
                    this.form.set_effort(value);
                }
                this.sync(cx);
                cx.notify();
            }),
            cx.subscribe(&key, |this, _, ev: &SelectEvent, cx| {
                let SelectEvent::Changed(_, value) = ev;
                this.form.key = Some(value.to_string()).filter(|v| !v.is_empty());
                cx.notify();
            }),
            // Keys and the model list arrive and change after the dialog opens.
            cx.observe(&store, |this, _, cx| this.sync(cx)),
        ];
        let soul_seen = form.soul.clone();
        let mut panel = Self { form, who, provider, caps, effort, key, soul, soul_seen, advanced_open: false, _subs: subs };
        panel.sync(cx);
        panel
    }

    /// The model (or provider) changed. What no longer applies is dropped from the form; the key goes with the provider.
    fn set_target(&mut self, provider: Option<ProviderId>, caps: Option<ModelCaps>, cx: &mut Context<Self>) {
        if self.provider == provider && self.caps == caps {
            return;
        }
        if self.provider != provider {
            self.form.key = None;
        }
        self.provider = provider;
        self.caps = caps;
        self.form.retarget(self.caps.as_ref());
        self.sync(cx);
        cx.notify();
    }

    /// What keeps the agent, as the form has it, off Pragma.
    fn pragma_block(&self, cx: &App) -> Option<Block> {
        let spec = AgentSpec {
            name: self.who.0.clone(),
            provider: self.provider.clone().unwrap_or(ProviderId::OpenAi),
            model: String::new(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: AgentTuning { spawn: self.form.spawn.option(), ..Default::default() },
        };
        pragma::block(&spec, &self.who.1, self.caps.as_ref().and_then(|c| c.tools), spawn_on(cx))
    }

    /// Whether the picker lists Pragma (the daemon knows it, or the agent is on it), and what blocks it.
    fn pragma_offer(&self, cx: &App) -> Option<Option<Block>> {
        let listed = is_pragma(self.form.effort.as_deref()) || AppStore::global(cx).read(cx).can_pragma();
        listed.then(|| self.pragma_block(cx))
    }

    /// Bring the two selects in line with the form, the model and the stored keys.
    fn sync(&mut self, cx: &mut Context<Self>) {
        let view = effort_view(self.caps.as_ref(), self.form.effort.as_deref());
        let (rows, selected) = effort_choices(&view, self.pragma_offer(cx));
        let mut changed = sync_select(&self.effort, effort_options(rows), &selected, cx);
        let store = AppStore::global(cx);
        let choices = {
            let s = store.read(cx);
            key_choices(self.provider.as_ref().and_then(|p| s.provider(p)), self.form.key.as_deref())
        };
        let options = choices.map(key_options).unwrap_or_default();
        changed |= sync_select(&self.key, options, self.form.key.as_deref().unwrap_or(""), cx);
        // The form was changed from outside the field (tests, callers that drive the dialog without a pointer).
        if self.form.soul != self.soul_seen {
            let text = self.form.soul.clone();
            self.soul_seen.clone_from(&text);
            self.soul.update(cx, |i, cx| i.set_text(text, cx));
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }
}

/// Set a select's options and selection; true when something changed.
fn sync_select(select: &Entity<Select>, options: Vec<SelectOption>, selected: &str, cx: &mut App) -> bool {
    select.update(cx, |s, cx| {
        let mut changed = false;
        if s.options() != options.as_slice() {
            s.set_options(options, cx);
            changed = true;
        }
        if !s.options().is_empty() && s.selected_value().as_deref() != Some(selected) {
            changed |= s.set_selected_value(selected, cx);
        }
        changed
    })
}

impl Render for TuningPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let caps = self.caps.as_ref();
        let stacked = window.viewport_size().width < px(520.);
        let view = effort_view(caps, self.form.effort.as_deref());

        // Effort, Thinking and Fast.
        let on_pragma = is_pragma(self.form.effort.as_deref());
        let blocked = if on_pragma { self.pragma_block(cx) } else { None };
        let effort = Field::new("Effort")
            .map(|f| match (view.picker_note, view.default_level) {
                _ if on_pragma => f.hint(PRAGMA_HINT),
                (Some(note), _) => f.hint(note),
                (None, Some(level)) => f.hint(format!("Model default: {level}")),
                (None, None) => f,
            })
            .error(blocked.map(Block::reason))
            .child(self.effort.clone());
        let (can_switch, reason) = match view.thinking {
            ThinkingControl::Switch => (true, None),
            ThinkingControl::Locked(why) | ThinkingControl::Unavailable(why) => (false, Some(why)),
        };
        let thinking = div()
            .id("nav-thinking-row")
            .flex()
            .flex_col()
            .min_w_0()
            .when_some(reason, |d, why| d.tooltip(Tooltip::text(why)))
            .child(
                Switch::new("nav-thinking", view.thinking_on)
                    .label("Thinking")
                    .disabled(!can_switch)
                    .on_change(cx.listener(|this, on: &bool, _, cx| {
                        this.form.set_thinking(this.caps.as_ref(), *on);
                        this.sync(cx);
                        cx.notify();
                    })),
            )
            .when_some(reason, |d, why| d.child(note_line(why, cx).pl(px(4.))));
        let fast = fast_of(caps).map(|f| {
            div()
                .id("nav-fast-row")
                .flex()
                .flex_col()
                .min_w_0()
                .child(
                    Switch::new("nav-fast", self.form.fast)
                        .label("Fast")
                        .on_change(cx.listener(|this, on: &bool, _, cx| {
                            this.form.fast = *on;
                            cx.notify();
                        })),
                )
                .when_some(f.note.clone(), |d, note| d.child(note_line(note, cx).pl(px(4.))))
        });
        let switches = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .min_w_0()
            .flex_1()
            .when(!stacked, |d| d.pt(px(26.)))
            .child(thinking)
            .children(fast);
        let reasoning = if stacked {
            div().flex().flex_col().gap(px(12.)).w_full().child(effort).child(switches)
        } else {
            div()
                .flex()
                .gap(px(16.))
                .w_full()
                .min_w_0()
                .child(div().flex_1().min_w_0().child(effort))
                .child(switches)
        };

        // Guardrails: Automatic, then the three presets.
        let effective = self.form.guardrails.unwrap_or_else(|| default_preset(caps));
        let guardrails = Field::new("Guardrails").hint(effective.blurb()).child(
            Tabs::new("nav-guardrails")
                .label("Guardrails")
                .variant(TabsVariant::Segmented)
                .full_width()
                .item(mlc_ui_kit::TabItem::new("Automatic"))
                .items(
                    GuardrailPreset::ALL
                        .iter()
                        .map(|p| mlc_ui_kit::TabItem::new(p.label()).icon(preset_icon(*p))),
                )
                .selected(guardrail_index(self.form.guardrails))
                .on_select(cx.listener(|this, ix: &usize, _, cx| {
                    this.form.guardrails = guardrail_at(*ix);
                    cx.notify();
                })),
        );
        let guardrails = guardrails.child(note_line(default_preset_hint(caps), cx));

        // Soul: the agent's personality, in the person's own words.
        let soul_len = self.form.soul.chars().count();
        let soul_full = soul_len >= SOUL_MAX_CHARS;
        let soul = Field::new("Soul").optional().child(self.soul.clone()).child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .min_w_0()
                .child(div().flex_1().min_w_0().child(note_line(SOUL_NOTE, cx)))
                .child(
                    div()
                        .id("nav-soul-counter")
                        .flex_none()
                        .text_size(t.metrics.text_xs)
                        .text_color(if soul_full { t.colors.warning } else { t.colors.text_muted })
                        .child(soul_counter(&self.form.soul)),
                )
                .child(
                    Button::ghost("nav-soul-clear", "Clear")
                        .size(ButtonSize::Sm)
                        .disabled(soul_len == 0)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.form.soul.clear();
                            this.soul_seen.clear();
                            this.soul.update(cx, |i, cx| i.clear(cx));
                            cx.notify();
                        })),
                ),
        );

        // Tuning: summaries, key, spawning.
        let automatic = self.form.automatic_threshold(caps);
        let summaries_off = self.form.summaries == Tri::No;
        let threshold = self.form.threshold.unwrap_or(automatic);
        let threshold_line = if summaries_off {
            "Summaries are off: the model sees the whole conversation until its window is full.".to_owned()
        } else if self.form.threshold.is_some() {
            format!("Summarize at {threshold}% of the model's window")
        } else {
            format!("Automatic: {automatic}% of the window ({} preset)", effective.label())
        };
        let summaries = Field::new("Summaries")
            .hint("Older turns are summarized for the model. The chat keeps every message.")
            .child(
                Tabs::new("nav-summaries")
                    .label("Summaries")
                    .variant(TabsVariant::Segmented)
                    .full_width()
                    .items(["Automatic", "On", "Off"].map(mlc_ui_kit::TabItem::new))
                    .selected(self.form.summaries.index())
                    .on_select(cx.listener(|this, ix: &usize, _, cx| {
                        this.form.summaries = Tri::ALL.get(*ix).copied().unwrap_or_default();
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .min_w_0()
                    .child(div().flex_1().min_w_0().text_size(t.metrics.text_sm).text_color(t.colors.text).child(threshold_line))
                    .when(self.form.threshold.is_some() && !summaries_off, |d| {
                        d.child(Button::ghost("nav-threshold-auto", "Automatic").size(ButtonSize::Sm).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.form.threshold = None;
                                cx.notify();
                            },
                        )))
                    }),
            )
            .child(
                div().w_full().px(px(8.)).pb(px(20.)).child(
                    Slider::new("nav-threshold")
                        .range(f32::from(THRESHOLD_MIN), f32::from(THRESHOLD_MAX))
                        .step(1.)
                        .value(f32::from(threshold))
                        .markers(vec![(10., "10%"), (50., "50%"), (70., "70%"), (95., "95%")])
                        .disabled(summaries_off)
                        .aria_label("Summarize at this share of the context window")
                        .on_change(cx.listener(|this, v: &f32, _, cx| {
                            this.form.set_threshold(*v);
                            cx.notify();
                        })),
                ),
            );
        let key = (!self.key.read(cx).options().is_empty()).then(|| {
            Field::new("API key")
                .hint("Use this key for the agent instead of the provider's active one.")
                .child(self.key.clone())
        });
        let spawn_hint = match self.form.spawn {
            Tri::Auto => "Follows the spawn limits in Settings.",
            Tri::Yes => "May start other agents, within the spawn limits in Settings.",
            Tri::No => "Cannot start other agents.",
        };
        let spawning = Field::new("May spawn agents").hint(spawn_hint).child(
            Tabs::new("nav-spawn-permission")
                .label("May spawn agents")
                .variant(TabsVariant::Segmented)
                .full_width()
                .items(["Automatic", "Yes", "No"].map(mlc_ui_kit::TabItem::new))
                .selected(self.form.spawn.index())
                .on_select(cx.listener(|this, ix: &usize, _, cx| {
                    this.form.spawn = Tri::ALL.get(*ix).copied().unwrap_or_default();
                    // Pragma is made of spawned agents.
                    this.sync(cx);
                    cx.notify();
                })),
        );
        let set = self.form.advanced_summary();
        let tuning = Collapsible::text("nav-tuning", "Tuning")
            .open(self.advanced_open)
            .on_toggle(cx.listener(|this, open: &bool, _, cx| {
                this.advanced_open = *open;
                cx.notify();
            }))
            .when(!set.is_empty(), |c| {
                c.header_end(div().text_size(t.metrics.text_xs).text_color(t.colors.text_muted).child(set))
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .w_full()
                    .min_w_0()
                    .pt(px(8.))
                    .child(summaries)
                    .children(key)
                    .child(spawning),
            );

        div()
            .flex()
            .flex_col()
            .gap(px(14.))
            .w_full()
            .min_w_0()
            .child(reasoning)
            .child(guardrails)
            .child(soul)
            .child(tuning)
    }
}

/// Hand the form's "May spawn agents" to the Capabilities block: making images needs a spawned image model.
fn follow_spawn_choice(tuning: &Entity<TuningPanel>, block: &Entity<CapabilitiesBlock>, cx: &mut App) {
    let choice = tuning.read(cx).form.spawn.option();
    block.update(cx, |b, cx| b.set_spawn(choice, cx));
}

// ───────────────────────────── spawn agent ─────────────────────────────

/// Spawn an agent: project, name, provider, model, effort and the other tuning choices, placement (new channel or
/// new forum post), permission mode and an optional first prompt.
pub struct SpawnAgentDialog {
    category: Entity<Select>,
    name: Entity<TextInput>,
    /// Last auto-suggested name; replaced on project change while unedited.
    suggested_name: String,
    fields: ModelFields,
    tuning: Entity<TuningPanel>,
    /// What the chosen model can do, right after the tuning controls.
    capabilities: Entity<CapabilitiesBlock>,
    in_forum: bool,
    forum: Entity<Select>,
    post_title: Entity<TextInput>,
    prompt: Entity<TextArea>,
    mode: PermissionMode,
    ask: Option<PragmaAsk>,
    agreed: Option<(ProviderId, String)>,
    error: Feedback,
    busy: bool,
    _subs: Vec<Subscription>,
}

impl AsksPragma for SpawnAgentDialog {
    fn pragma_ask(&mut self) -> (&mut Option<PragmaAsk>, &mut Option<(ProviderId, String)>) { (&mut self.ask, &mut self.agreed) }
    fn form_focus(&self, cx: &App) -> FocusHandle { self.tuning.read(cx).effort.focus_handle(cx) }
    fn send(&mut self, cx: &mut Context<Self>) { self.submit(cx) }
}

fn category_options(cx: &App) -> Vec<SelectOption> {
    let store = AppStore::global(cx);
    let s = store.read(cx);
    s.categories
        .iter()
        .map(|c| SelectOption::new(c.id.to_string(), c.name.clone()).detail(mlc_ui_state::local_path(&c.root).display().to_string()))
        .collect()
}

fn forum_options(category: Option<CategoryId>, cx: &App) -> Vec<SelectOption> {
    let Some(category) = category else { return Vec::new() };
    let store = AppStore::global(cx);
    let s = store.read(cx);
    s.channels_of(category)
        .iter()
        .filter(|c| c.kind == ChannelKind::Forum)
        .map(|c| SelectOption::new(c.id.to_string(), c.name.clone()))
        .collect()
}

/// Provider preselected in the spawn dialog: the mock provider on mock data,
/// else the first provider the user is signed in to, else Claude Code when it
/// is available (delegated login), else OpenAI.
pub fn default_provider(state: &mlc_ui_state::StoreState, source_name: &str) -> &'static str {
    if source_name == "mock" {
        return "custom:mock";
    }
    let auth = |v: &str| {
        v.parse::<ProviderId>()
            .ok()
            .and_then(|p| state.auth_for(&p).map(|a| a.state.clone()))
    };
    if let Some((v, _)) = PROVIDERS
        .iter()
        .find(|(v, _)| matches!(auth(v), Some(AuthState::SignedIn { .. })))
    {
        return v;
    }
    if matches!(auth("claude-code"), Some(AuthState::External { .. })) {
        return "claude-code";
    }
    "openai"
}

fn agent_names_in(category: Option<CategoryId>, cx: &App) -> Vec<String> {
    let store = AppStore::global(cx);
    let s = store.read(cx);
    s.agents_sorted(category).iter().map(|a| a.spec.name.clone()).collect()
}

impl SpawnAgentDialog {
    pub fn new(category: Option<CategoryId>, forum: Option<ChannelId>, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let (category, models) = {
            let s = store.read(cx);
            let cat = category
                .or_else(|| forum.and_then(|f| s.channel(f)).map(|c| c.category))
                .or(s.selected_category)
                .or_else(|| s.categories.first().map(|c| c.id));
            (cat, s.models.clone())
        };
        let cat_opts = category_options(cx);
        let cat_ix = category.and_then(|c| cat_opts.iter().position(|o| o.value.as_ref() == c.to_string()));
        let category_sel = cx.new(|cx| {
            Select::new(cat_opts, cx)
                .field("Project")
                .selected_index(cat_ix)
                .placeholder("No projects yet")
        });
        let forum_opts = forum_options(category, cx);
        let forum_ix = forum
            .and_then(|f| forum_opts.iter().position(|o| o.value.as_ref() == f.to_string()))
            .or(if forum_opts.is_empty() { None } else { Some(0) });
        let forum_sel = cx.new(|cx| {
            Select::new(forum_opts, cx)
                .field("Forum")
                .selected_index(forum_ix)
                .placeholder("No forums in this project")
        });

        // Honor the provider chosen in settings (a persisted preference).
        // Only a provider the select lists can be preselected: a stored preference for
        // anything else (an unlisted custom provider, a malformed `custom:`) falls back
        // to the usual default instead of leaving the select empty or panicking.
        let listed = provider_options(cx);
        let default_provider = {
            let s = store.read(cx);
            s.prefs
                .preferred_provider
                .as_ref()
                .map(ToString::to_string)
                .filter(|p| listed.iter().any(|o| o.value.as_ref() == p.as_str()))
                .unwrap_or_else(|| default_provider(s.state(), s.source_name()).to_owned())
        };
        let provider = default_provider.parse::<ProviderId>().unwrap_or(ProviderId::OpenAi);
        let default_model = default_model_for(&provider, &models);
        let fields = ModelFields::new(&provider, default_model, cx);

        let name_text = suggest_agent_name(&agent_names_in(category, cx));
        let name = cx.new(|cx| TextInput::single_line(cx).field("Agent name").with_text(name_text.clone()));
        let post_title = cx.new(|cx| {
            TextInput::single_line(cx)
                .field("Post title")
                .placeholder("Use the first line of the prompt")
        });
        let prompt = cx.new(|cx| {
            TextArea::multi_line(cx)
                .field("First prompt")
                .placeholder("What should the agent do first?")
                .bordered(true)
                .rows(3, 6)
                .submit_on_enter(false)
        });
        fields.fetch(Self::on_model_changed, cx);
        let (target_provider, caps) = fields.target(cx);
        let capabilities = fields.capabilities_block(None, target_provider.clone(), caps.clone(), cx);
        let tuning = cx.new(|cx| TuningPanel::new(TuningForm::default(), Default::default(), target_provider, caps, cx));
        follow_spawn_choice(&tuning, &capabilities, cx);

        let mut subs = vec![
            wire_input(&fields.model, cx, |t| t.error.clear(), Self::submit),
            wire_input(&post_title, cx, |t| t.error.clear(), Self::submit),
            wire_input(&prompt, cx, |t| t.error.clear(), Self::submit),
            wire_input(&name, cx, |t| t.error.clear(), Self::submit),
        ];
        subs.push(cx.subscribe(&fields.model, |this, _, ev: &InputEvent, cx| {
            if *ev == InputEvent::Changed {
                this.on_model_changed(cx);
            }
        }));
        subs.push(cx.subscribe(&category_sel, |this, _, ev: &SelectEvent, cx| {
            let SelectEvent::Changed(..) = ev;
            this.on_category_changed(cx);
        }));
        subs.push(cx.subscribe(&fields.provider, |this, _, ev: &SelectEvent, cx| {
            let SelectEvent::Changed(..) = ev;
            this.on_provider_changed(cx);
        }));
        subs.push(cx.subscribe(&forum_sel, |this, _, _: &SelectEvent, cx| {
            this.error.clear();
            cx.notify();
        }));
        subs.push(crate::observe_meta_with(&store, cx, |this, cx| {
            this.fields.sync_options(cx);
            this.on_model_changed(cx);
        }));
        subs.push(cx.observe(&tuning, |this, tuning, cx| follow_spawn_choice(&tuning, &this.capabilities, cx)));

        Self {
            category: category_sel,
            name,
            suggested_name: name_text,
            fields,
            tuning,
            capabilities,
            in_forum: forum.is_some(),
            forum: forum_sel,
            post_title,
            prompt,
            mode: PermissionMode::WorkspaceWrite,
            ask: None,
            agreed: None,
            error: Feedback::default(),
            busy: false,
            _subs: subs,
        }
    }

    pub fn category_select(&self) -> &Entity<Select> {
        &self.category
    }
    pub fn provider_select(&self) -> &Entity<Select> {
        &self.fields.provider
    }
    pub fn forum_select(&self) -> &Entity<Select> {
        &self.forum
    }
    pub fn name_input(&self) -> &Entity<TextInput> {
        &self.name
    }
    pub fn model_input(&self) -> &Entity<TextInput> {
        &self.fields.model
    }
    pub fn post_title_input(&self) -> &Entity<TextInput> {
        &self.post_title
    }
    /// The soul field.
    pub fn soul_input(&self, cx: &App) -> Entity<TextArea> {
        self.tuning.read(cx).soul.clone()
    }
    pub fn prompt_input(&self) -> &Entity<TextArea> {
        &self.prompt
    }
    /// The Capabilities block (what the chosen model can do).
    pub fn capabilities(&self) -> &Entity<CapabilitiesBlock> {
        &self.capabilities
    }
    pub fn error(&self) -> Option<&str> {
        self.error.message.as_deref()
    }
    pub fn is_busy(&self) -> bool {
        self.busy
    }
    pub fn initial_focus(&self, cx: &App) -> FocusHandle {
        self.prompt.focus_handle(cx)
    }

    pub fn set_in_forum(&mut self, in_forum: bool, cx: &mut Context<Self>) {
        self.in_forum = in_forum;
        self.error.clear();
        cx.notify();
    }
    pub fn set_mode(&mut self, mode: PermissionMode, cx: &mut Context<Self>) {
        self.mode = mode;
        cx.notify();
    }

    fn selected_category(&self, cx: &App) -> Option<CategoryId> {
        self.category.read(cx).selected_value().and_then(|v| v.parse().ok())
    }

    /// Selecting a provider via [`Select::set_selected_value`] does not emit;
    /// call this afterwards (the UI path does it automatically).
    pub fn on_provider_changed(&mut self, cx: &mut Context<Self>) {
        self.fields.provider_changed(cx);
        self.fields.fetch(Self::on_model_changed, cx);
        self.on_model_changed(cx);
        self.error.clear();
        cx.notify();
    }

    /// The model text or provider changed: the effort levels, the Fast switch and the key list follow the model.
    fn on_model_changed(&mut self, cx: &mut Context<Self>) {
        let (provider, caps) = self.fields.target(cx);
        self.fields.follow(&self.capabilities, provider.clone(), caps.clone(), cx);
        self.tuning.update(cx, |p, cx| p.set_target(provider, caps, cx));
        cx.notify();
    }

    /// Refresh project-dependent fields (forums, suggested name).
    pub fn on_category_changed(&mut self, cx: &mut Context<Self>) {
        let cat = self.selected_category(cx);
        let opts = forum_options(cat, cx);
        let first = (!opts.is_empty()).then_some(0);
        self.forum.update(cx, |f, cx| {
            f.set_options(opts, cx);
            if f.selected().is_none() {
                f.set_selected(first, cx);
            }
        });
        if self.name.read(cx).text() == self.suggested_name {
            let name = suggest_agent_name(&agent_names_in(cat, cx));
            self.suggested_name = name.clone();
            self.name.update(cx, |n, cx| n.set_text(name, cx));
        }
        self.error.clear();
        cx.notify();
    }

    /// Current raw form values.
    pub fn form(&self, cx: &App) -> SpawnForm {
        SpawnForm {
            category: self.selected_category(cx),
            name: self.name.read(cx).text().to_string(),
            provider: self
                .fields
                .provider
                .read(cx)
                .selected_value()
                .map(|v| v.to_string())
                .unwrap_or_default(),
            model: self.fields.model.read(cx).text().to_string(),
            in_forum: self.in_forum,
            forum: self.forum.read(cx).selected_value().and_then(|v| v.parse().ok()),
            post_title: self.post_title.read(cx).text().to_string(),
            prompt: self.prompt.read(cx).text().to_string(),
            mode: self.mode,
            tuning: self.tuning.read(cx).form.clone(),
            caps: self.fields.target(cx).1,
        }
    }

    /// The tuning controls, for tests and callers that drive the dialog without a pointer.
    pub fn tuning_form(&self, cx: &App) -> TuningForm {
        self.tuning.read(cx).form.clone()
    }

    /// Change the tuning choices as the controls would.
    pub fn edit_tuning(&mut self, edit: impl FnOnce(&mut TuningForm, Option<&ModelCaps>), cx: &mut Context<Self>) {
        self.tuning.update(cx, |p, cx| {
            edit(&mut p.form, p.caps.as_ref());
            p.sync(cx);
            cx.notify();
        });
    }

    pub fn submit(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.ask.is_some() {
            return;
        }
        let form = self.form(cx);
        let req = match build_spawn(&form) {
            Ok(r) => r,
            Err(e) => {
                let target = if form.category.is_none() {
                    Some(self.category.focus_handle(cx))
                } else if form.name.trim().is_empty() {
                    Some(self.name.focus_handle(cx))
                } else if form.provider.parse::<ProviderId>().is_err() {
                    Some(self.fields.provider.focus_handle(cx))
                } else if form.model.trim().is_empty() {
                    Some(self.fields.model.focus_handle(cx))
                } else if form.tuning.validate().is_err() {
                    None
                } else {
                    Some(self.forum.focus_handle(cx))
                };
                self.error.show(e, target);
                cx.notify();
                return;
            }
        };
        if is_pragma(req.spec.reasoning_effort.as_deref()) {
            if let Some(block) = pragma::block(&req.spec, &AgentMeta::default(), form.caps.as_ref().and_then(|c| c.tools), spawn_on(cx)) {
                self.error.show(block.reason().into(), None);
                cx.notify();
                return;
            }
            if self.ask_pragma(&req.spec.name, &req.spec.provider, &req.spec.model, cx) {
                return;
            }
        }
        self.error.clear();
        self.busy = true;
        cx.notify();
        let task = AppStore::global(cx).update(cx, |s, cx| {
            s.spawn_agent(req.category, req.spec, req.placement, req.initial_prompt, cx)
        });
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match res {
                    Ok(_) => close_dialog(cx),
                    Err(e) => this.error.show(e, None),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for SpawnAgentDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(question) = self.render_pragma_ask(window, cx) {
            return question;
        }
        self.error.focus_once(window, cx);
        let stacked = window.viewport_size().width < px(520.);
        let has_projects = !self.category.read(cx).options().is_empty();
        let has_forums = !self.forum.read(cx).options().is_empty();
        let model_fields = self.fields.render(
            stacked,
            self.busy,
            (self.error.field(&self.fields.provider, cx), self.error.field(&self.fields.model, cx)),
            cx,
        );
        let permissions = mode_words(self.mode);

        Modal::new("nav-spawn-agent")
            .title("New agent")
            .icon(icons::AGENT)
            .description("Agents work on a separate branch and can read all project rooms.")
            .on_close(|_, _, cx| close_dialog(cx))
            .on_confirm(cx.listener(|this, _, _, cx| this.submit(cx)))
            .children(pair(
                stacked,
                Field::new("Project")
                    .required(true)
                    .when(!has_projects, |f| f.hint("Add a project before creating an agent."))
                    .error(self.error.field(&self.category, cx))
                    .child(self.category.clone()),
                Field::new("Agent name")
                    .required(true)
                    .error(self.error.field(&self.name, cx))
                    .child(self.name.clone()),
            ))
            .child(Field::new("First prompt").optional().child(self.prompt.clone()))
            .children(model_fields)
            .child(self.tuning.clone())
            .child(self.capabilities.clone())
            .child(
                Field::new("Open in").child(
                    Tabs::new("nav-spawn-placement")
                        .label("Open in")
                        .variant(TabsVariant::Segmented)
                        .full_width()
                        .item(mlc_ui_kit::TabItem::new("New channel").icon(icons::HASH))
                        .item(mlc_ui_kit::TabItem::new("New forum post").icon(icons::FORUM))
                        .selected(self.in_forum as usize)
                        .on_select(cx.listener(|this, ix: &usize, _, cx| this.set_in_forum(*ix == 1, cx))),
                ),
            )
            .when(self.in_forum, |m| {
                let forum = Field::new("Forum")
                    .required(true)
                    .when(!has_forums, |f| f.hint("Choose New channel or create a forum first."))
                    .error(self.error.field(&self.forum, cx))
                    .child(self.forum.clone());
                if !has_forums {
                    return m.child(forum);
                }
                let name = self.name.read(cx).text().trim();
                let auto_title = self.post_title.read(cx).text().trim().is_empty() && !name.is_empty();
                m.children(pair(
                    stacked,
                    forum,
                    Field::new("Post title")
                        .optional()
                        .when(auto_title, |f| {
                            let preview = derive_post_title(self.prompt.read(cx).text(), name);
                            f.hint(format!("Default title · {preview}"))
                        })
                        .child(self.post_title.clone()),
                ))
            })
            .child(
                Field::new("Permissions").hint(permissions).child(
                    Tabs::new("nav-spawn-mode")
                        .label("Permissions")
                        .variant(TabsVariant::Segmented)
                        .full_width()
                        .items(
                            PERMISSION_MODES
                                .iter()
                                .map(|mode| mlc_ui_kit::TabItem::new(permission_mode_label(*mode))),
                        )
                        .selected(permission_mode_index(self.mode))
                        .on_select(cx.listener(|this, ix: &usize, _, cx| this.set_mode(PERMISSION_MODES[*ix], cx))),
                ),
            )
            .error(self.error.banner())
            .footer(footer("Create agent", self.busy, false, window, cx, Self::submit))
    }
}

// ───────────────────────────── edit agent ─────────────────────────────

/// Change the model, effort and tuning of an existing agent. Only what differs from the agent as it was when the
/// dialog opened is sent (`UpdateAgent`); mlcd refuses any change while the agent is working, so the dialog says so.
pub struct AgentEditDialog {
    agent: AgentId,
    /// The agent when the dialog opened; `None` when it no longer exists.
    original: Option<AgentSpec>,
    fields: ModelFields,
    tuning: Entity<TuningPanel>,
    /// What the chosen model can do on this agent's route, right after the tuning controls.
    capabilities: Entity<CapabilitiesBlock>,
    ask: Option<PragmaAsk>,
    agreed: Option<(ProviderId, String)>,
    error: Feedback,
    busy: bool,
    _subs: Vec<Subscription>,
}

impl AsksPragma for AgentEditDialog {
    fn pragma_ask(&mut self) -> (&mut Option<PragmaAsk>, &mut Option<(ProviderId, String)>) { (&mut self.ask, &mut self.agreed) }
    fn form_focus(&self, cx: &App) -> FocusHandle { self.tuning.read(cx).effort.focus_handle(cx) }
    fn send(&mut self, cx: &mut Context<Self>) { self.submit(cx) }
}

impl AgentEditDialog {
    pub fn new(agent: AgentId, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let (original, meta) = store.read(cx).agents.get(&agent).map(|a| (a.spec.clone(), a.meta.clone())).unzip();
        let spec = original.clone().unwrap_or_else(|| AgentSpec {
            name: String::new(),
            provider: ProviderId::OpenAi,
            model: String::new(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: Default::default(),
        });
        let fields = ModelFields::new(&spec.provider, spec.model.clone(), cx);
        fields.fetch(Self::on_model_changed, cx);
        let (provider, caps) = fields.target(cx);
        let capabilities = fields.capabilities_block(original.as_ref().map(|_| agent), provider.clone(), caps.clone(), cx);
        let tuning = cx.new(|cx| TuningPanel::new(TuningForm::from_spec(&spec), (spec.name.clone(), meta.unwrap_or_default()), provider, caps, cx));
        follow_spawn_choice(&tuning, &capabilities, cx);
        let mut subs = vec![wire_input(&fields.model, cx, |t| t.error.clear(), Self::submit)];
        subs.push(cx.subscribe(&fields.model, |this, _, ev: &InputEvent, cx| {
            if *ev == InputEvent::Changed {
                this.on_model_changed(cx);
            }
        }));
        subs.push(cx.subscribe(&fields.provider, |this, _, ev: &SelectEvent, cx| {
            let SelectEvent::Changed(..) = ev;
            this.on_provider_changed(cx);
        }));
        subs.push(crate::observe_meta_with(&store, cx, |this, cx| {
            this.fields.sync_options(cx);
            this.on_model_changed(cx);
        }));
        subs.push(cx.observe(&tuning, |this, tuning, cx| follow_spawn_choice(&tuning, &this.capabilities, cx)));
        Self { agent, original, fields, tuning, capabilities, ask: None, agreed: None, error: Feedback::default(), busy: false, _subs: subs }
    }

    pub fn provider_select(&self) -> &Entity<Select> {
        &self.fields.provider
    }
    pub fn model_input(&self) -> &Entity<TextInput> {
        &self.fields.model
    }
    /// The soul field.
    pub fn soul_input(&self, cx: &App) -> Entity<TextArea> {
        self.tuning.read(cx).soul.clone()
    }
    /// The Capabilities block (what the chosen model can do on this agent's route).
    pub fn capabilities(&self) -> &Entity<CapabilitiesBlock> {
        &self.capabilities
    }
    pub fn error(&self) -> Option<&str> {
        self.error.message.as_deref()
    }
    pub fn is_busy(&self) -> bool {
        self.busy
    }
    pub fn initial_focus(&self, cx: &App) -> FocusHandle {
        self.fields.model.focus_handle(cx)
    }

    pub fn on_provider_changed(&mut self, cx: &mut Context<Self>) {
        self.fields.provider_changed(cx);
        self.fields.fetch(Self::on_model_changed, cx);
        self.on_model_changed(cx);
        self.error.clear();
        cx.notify();
    }

    fn on_model_changed(&mut self, cx: &mut Context<Self>) {
        let (provider, caps) = self.fields.target(cx);
        self.fields.follow(&self.capabilities, provider.clone(), caps.clone(), cx);
        self.tuning.update(cx, |p, cx| p.set_target(provider, caps, cx));
        cx.notify();
    }

    pub fn form(&self, cx: &App) -> EditForm {
        EditForm {
            provider: self.fields.provider.read(cx).selected_value().map(|v| v.to_string()).unwrap_or_default(),
            model: self.fields.model.read(cx).text().to_string(),
            tuning: self.tuning.read(cx).form.clone(),
            caps: self.fields.target(cx).1,
        }
    }

    /// Change the tuning choices as the controls would.
    pub fn edit_tuning(&mut self, edit: impl FnOnce(&mut TuningForm, Option<&ModelCaps>), cx: &mut Context<Self>) {
        self.tuning.update(cx, |p, cx| {
            edit(&mut p.form, p.caps.as_ref());
            p.sync(cx);
            cx.notify();
        });
    }

    pub fn submit(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.ask.is_some() {
            return;
        }
        let Some(original) = self.original.clone() else {
            self.error.show("This agent is no longer available.".into(), None);
            cx.notify();
            return;
        };
        let form = self.form(cx);
        let patch = match build_patch(&original, &form) {
            Ok(p) => p,
            Err(e) => {
                let target = if form.provider.parse::<ProviderId>().is_err() {
                    Some(self.fields.provider.focus_handle(cx))
                } else if form.model.trim().is_empty() {
                    Some(self.fields.model.focus_handle(cx))
                } else {
                    None
                };
                self.error.show(e, target);
                cx.notify();
                return;
            }
        };
        if patch.is_empty() {
            close_dialog(cx);
            return;
        }
        // Only a change to Pragma is checked and asked about: an agent that is on it already keeps it without a word.
        if patch.reasoning_effort.as_ref().is_some_and(|e| is_pragma(e.as_deref())) {
            if let Some(block) = self.tuning.read(cx).pragma_block(cx) {
                self.error.show(block.reason().into(), None);
                cx.notify();
                return;
            }
            let provider = patch.provider.as_ref().unwrap_or(&original.provider);
            let model = patch.model.as_ref().unwrap_or(&original.model);
            if self.ask_pragma(&original.name, provider, model, cx) {
                return;
            }
        }
        self.error.clear();
        self.busy = true;
        cx.notify();
        let agent = self.agent;
        let task = AppStore::global(cx).update(cx, |s, cx| s.update_agent(agent, patch, cx));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match res {
                    Ok(_) => close_dialog(cx),
                    Err(e) => this.error.show(e, None),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for AgentEditDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(question) = self.render_pragma_ask(window, cx) {
            return question;
        }
        self.error.focus_once(window, cx);
        let stacked = window.viewport_size().width < px(520.);
        let store = AppStore::global(cx);
        let (name, working) = {
            let s = store.read(cx);
            let agent = s.agents.get(&self.agent);
            (
                agent.map(|a| a.spec.name.clone()).unwrap_or_default(),
                agent.is_some_and(|a| matches!(AgentActivity::of(&a.state), AgentActivity::Busy | AgentActivity::Waiting)),
            )
        };
        let model_fields = self.fields.render(
            stacked,
            self.busy,
            (self.error.field(&self.fields.provider, cx), self.error.field(&self.fields.model, cx)),
            cx,
        );
        let t = cx.theme().clone();
        Modal::new("nav-edit-agent")
            .title("Edit agent")
            .icon(icons::AGENT)
            .when(!name.is_empty(), |m| m.description(name))
            .on_close(|_, _, cx| close_dialog(cx))
            .on_confirm(cx.listener(|this, _, _, cx| this.submit(cx)))
            .when(self.original.is_none(), |m| {
                m.child(note_line("This agent is no longer available.", cx).text_color(t.colors.danger))
            })
            .when(working, |m| {
                m.child(note_line("This agent is working. Changes are refused until its turn ends: stop it first, or wait.", cx))
            })
            .children(model_fields)
            .child(self.tuning.clone())
            .child(self.capabilities.clone())
            .error(self.error.banner())
            .footer(footer("Save changes", self.busy, false, window, cx, Self::submit))
    }
}

// ───────────────────────────── rename ─────────────────────────────

/// Why `target` can't be renamed (`rename`) or removed here: `@chordinator`
/// is built in, and an older mlcd may not implement the request
/// ([`AppStore::can_rename`], [`AppStore::can_remove`]).
fn unavailable(target: &Surface, s: &AppStore, rename: bool) -> Option<String> {
    let allowed = if rename { s.can_rename(target) } else { s.can_remove(target) };
    if allowed {
        return None;
    }
    let verb = if rename { "renamed" } else { "removed" };
    Some(match target {
        Surface::Agent(id)
            if s.agents
                .get(id)
                .is_some_and(|a| mlc_protocol::mention::handle(&a.spec.name) == mlc_protocol::lifecycle::CHORDINATOR) =>
        {
            format!("@{} can't be {verb}.", mlc_protocol::lifecycle::CHORDINATOR)
        }
        Surface::Agent(_) | Surface::Room(_) | Surface::Message(..) => {
            format!("This can't be {verb} yet: the running mlcd does not support it.")
        }
        _ => format!("This item can't be {verb}."),
    })
}

/// Why clearing a conversation can't be offered, when the running mlcd has
/// answered `ClearRoom` as unsupported.
fn clear_unavailable(s: &AppStore) -> Option<String> {
    (!s.can(mlc_ui_state::ManageAction::ClearRoom))
        .then(|| "History can't be cleared yet: the running mlcd does not support it.".to_owned())
}

/// Rename a project, channel, forum, post or agent through
/// [`AppStore::rename`]; errors from the source (a taken agent name, an
/// unsupported request) are shown in the dialog.
pub struct RenameDialog {
    original: String,
    target: Surface,
    title: &'static str,
    name: Entity<TextInput>,
    error: Option<String>,
    busy: bool,
    _sub: Subscription,
}

impl RenameDialog {
    pub fn new(target: Surface, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let s = store.read(cx);
        let (title, current) = match &target {
            Surface::Project(id) => ("Rename project", s.category(*id).map(|c| &c.name)),
            Surface::Forum(id) => ("Rename forum", s.channel(*id).map(|c| &c.name)),
            Surface::Room(room) => match room.thread {
                Some(id) => ("Rename post", s.thread(room.channel, id).map(|t| &t.title)),
                None => ("Rename channel", s.channel(room.channel).map(|c| &c.name)),
            },
            Surface::Agent(id) => ("Rename agent", s.agents.get(id).map(|a| &a.spec.name)),
            _ => ("Rename", None),
        };
        let error = if current.is_none() {
            Some("This item is no longer available.".into())
        } else {
            unavailable(&target, s, true)
        };
        let current = current.cloned().unwrap_or_default();
        let name = cx.new(|cx| TextInput::single_line(cx).field(title).with_text(current.clone()));
        name.update(cx, |i, cx| i.select_all_text(cx));
        let sub = wire_input(&name, cx, |t| t.error = None, Self::submit);
        Self {
            original: current,
            target,
            title,
            name,
            error,
            busy: false,
            _sub: sub,
        }
    }

    pub fn target(&self) -> &Surface {
        &self.target
    }

    pub fn is_busy(&self) -> bool {
        self.busy
    }

    pub fn initial_focus(&self, cx: &App) -> FocusHandle {
        self.name.focus_handle(cx)
    }

    pub fn name_input(&self) -> &Entity<TextInput> {
        &self.name
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn submit(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let raw = self.name.read(cx).text();
        // An unchanged name is no change, as mlcd sees it: an agent keeps a
        // name it could not be given today (one with nothing to @-mention).
        if matches!(self.target, Surface::Agent(_)) && !self.original.is_empty() && raw.trim() == self.original {
            close_dialog(cx);
            return;
        }
        let name = match validate_rename(&self.target, raw).map_err(|e| match self.target {
            Surface::Forum(_) => name_error(ChannelKind::Forum, raw, e),
            Surface::Room(Room { thread: None, .. }) => name_error(ChannelKind::Text, raw, e),
            _ => e,
        }) {
            Ok(name) => name,
            Err(e) => {
                self.error = Some(e);
                cx.notify();
                return;
            }
        };
        if name == self.original {
            close_dialog(cx);
            return;
        }
        let store = AppStore::global(cx);
        if let Some(e) = unavailable(&self.target, store.read(cx), true) {
            self.error = Some(e);
            cx.notify();
            return;
        }
        let target = self.target.clone();
        let task = store.update(cx, |s, cx| s.rename(&target, name, cx));
        self.busy = true;
        self.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match res {
                    Ok(()) => close_dialog(cx),
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for RenameDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let raw = self.name.read(cx).text();
        let field = match self.target {
            Surface::Room(Room { thread: Some(_), .. }) => Field::new("Title"),
            Surface::Project(_) => Field::new("Name").hint("The project folder will keep its name."),
            Surface::Forum(_) | Surface::Room(_) => {
                let preview = normalize_channel_name(raw);
                Field::new("Name").when(!preview.is_empty() && preview != raw, |field| {
                    let prefix = if matches!(self.target, Surface::Forum(_)) { "" } else { "#" };
                    field.hint(format!("Shown as {prefix}{preview}"))
                })
            }
            _ => Field::new("Name"),
        };
        Modal::new("nav-rename")
            .title(self.title)
            .icon(icons::PENCIL)
            .on_close(|_, _, cx| close_dialog(cx))
            .on_confirm(cx.listener(|this, _, _, cx| this.submit(cx)))
            .child(preview(icons::PENCIL, "Current name", self.original.clone(), cx))
            .child(field.required(true).child(self.name.clone()))
            .when_some(
                validate_rename(&self.target, raw)
                    .ok()
                    .filter(|value| value != &self.original),
                |m, name| m.child(preview(icons::CHECK, "After renaming", name, cx)),
            )
            .error(self.error.as_deref())
            .footer(footer("Rename", self.busy, false, window, cx, Self::submit))
    }
}

// ───────────────────────────── confirm ─────────────────────────────

/// Confirmation for destructive actions.
pub struct ConfirmDialog {
    request: DialogRequest,
    focus: FocusHandle,
    error: Option<String>,
    busy: bool,
}

impl Focusable for ConfirmDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ConfirmDialog {
    pub fn new(request: DialogRequest, cx: &mut Context<Self>) -> Self {
        let error = match &request {
            DialogRequest::Remove(target) => unavailable(target, AppStore::global(cx).read(cx), false),
            DialogRequest::ClearRoom(_) => clear_unavailable(AppStore::global(cx).read(cx)),
            _ => None,
        };
        Self {
            request,
            focus: cx.focus_handle(),
            error,
            busy: false,
        }
    }

    pub fn request(&self) -> &DialogRequest {
        &self.request
    }
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    fn texts(&self, cx: &App) -> (String, String, &'static str) {
        let store = AppStore::global(cx);
        let s = store.read(cx);
        // `Remove` of a project, forum or channel reads like its delete request.
        let request = match &self.request {
            DialogRequest::Remove(Surface::Project(id)) => DialogRequest::DeleteCategory(*id),
            DialogRequest::Remove(Surface::Forum(id) | Surface::Room(Room { channel: id, thread: None })) => {
                DialogRequest::DeleteChannel(*id)
            }
            other => other.clone(),
        };
        match &request {
            DialogRequest::DeleteCategory(id) => {
                let name = s.category(*id).map(|c| c.name.clone()).unwrap_or_default();
                (
                    name,
                    "This removes all channels, forums, messages and agents from the project. Files on disk stay intact.".into(),
                    "Delete project",
                )
            }
            DialogRequest::DeleteChannel(id) => {
                let (name, forum) = s
                    .channel(*id)
                    .map(|c| (c.name.clone(), c.kind == ChannelKind::Forum))
                    .unwrap_or_default();
                (
                    if forum {
                        name
                    } else {
                        format!("#{name}")
                    },
                    "All of its messages (and posts) are deleted.".into(),
                    if forum { "Delete forum" } else { "Delete channel" },
                )
            }
            DialogRequest::StopAgent(id) => {
                let name = s.agents.get(id).map(|a| a.spec.name.clone()).unwrap_or_default();
                (
                    name,
                    "The agent will stop immediately. Its conversation, branch and history will remain available.".into(),
                    "Stop agent",
                )
            }
            DialogRequest::ClearRoom(room) => (
                s.room_title(*room),
                "This cancels active replies and removes all messages and pending approvals from this conversation. Its agents stay available.".into(),
                "Clear history",
            ),
            DialogRequest::Remove(Surface::Room(room)) if room.thread.is_some() => (
                s.room_title(*room),
                "This removes the post, its messages and its agents. Files on disk stay intact.".into(),
                "Delete post",
            ),
            DialogRequest::Remove(Surface::Agent(id)) => {
                let name = s.agents.get(id).map(|a| a.spec.name.as_str()).unwrap_or("agent");
                (
                    name.to_string(),
                    "This stops the agent and dismisses its pending approvals. The conversation, branch and files stay intact.".into(),
                    "Remove agent",
                )
            }
            DialogRequest::Remove(Surface::Message(room, id)) => {
                let preview = s.message(*room, *id).map(|m| truncate_chars(m.text().trim(), 120)).unwrap_or_default();
                let body = if preview.is_empty() {
                    "This removes the message and all its parts.".into()
                } else {
                    format!("This removes the entire message, including “{preview}”.")
                };
                (s.room_title(*room), body, "Delete message")
            }
            _ => ("Are you sure?".into(), String::new(), "Confirm"),
        }
    }

    pub fn confirm(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let store = AppStore::global(cx);
        let task = match self.request.clone() {
            DialogRequest::DeleteCategory(id) => store.update(cx, |s, cx| s.delete_category(id, cx)),
            DialogRequest::DeleteChannel(id) => store.update(cx, |s, cx| s.delete_channel(id, cx)),
            DialogRequest::StopAgent(id) => store.update(cx, |s, cx| s.stop_agent(id, cx)),
            DialogRequest::ClearRoom(room) => {
                if let Some(e) = clear_unavailable(store.read(cx)) {
                    self.error = Some(e);
                    cx.notify();
                    return;
                }
                store.update(cx, |s, cx| s.clear_room(room, cx))
            }
            DialogRequest::Remove(target) => {
                if let Some(e) = unavailable(&target, store.read(cx), false) {
                    self.error = Some(e);
                    cx.notify();
                    return;
                }
                store.update(cx, |s, cx| s.remove(&target, cx))
            }
            _ => {
                close_dialog(cx);
                return;
            }
        };
        self.busy = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match res {
                    Ok(()) => close_dialog(cx),
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for ConfirmDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (current, body, action) = self.texts(cx);
        Modal::new("nav-confirm")
            .title(action)
            .child(preview(icons::WARNING, "Affected item", current, cx))
            .icon(if matches!(self.request, DialogRequest::StopAgent(_)) {
                icons::STOP
            } else {
                icons::TRASH
            })
            .destructive()
            .on_close(|_, _, cx| close_dialog(cx))
            .on_confirm(cx.listener(|this, _, _, cx| this.confirm(cx)))
            .child(
                div()
                    .track_focus(&self.focus)
                    .line_height(px(22.))
                    .text_color(cx.theme().colors.text_muted)
                    .child(body),
            )
            .error(self.error.as_deref())
            .footer(footer(action, self.busy, true, window, cx, Self::confirm))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_ui_state::StoreState;

    /// The dialog said that a read-only agent cannot run commands or edit at all.
    #[test]
    fn read_only_is_described_as_the_policy_treats_it() {
        let words = mode_words(PermissionMode::ReadOnly);
        assert!(words.contains("commands that change nothing") && words.contains("Asks before every change") && !words.contains("Cannot"), "{words}");
    }

    #[gpui::test]
    fn missing_directory_targets_the_path_and_service_errors_stay_global(cx: &mut App) {
        let dialog = cx.new(CategoryDialog::new);
        dialog.update(cx, |d, cx| {
            d.submit(cx);
            assert!(d.error.field(d.path_input(), cx).is_some());
            assert!(d.error.field(d.name_input(), cx).is_none());
            assert!(d.error.banner().is_none());
            assert!(d.error.pending_focus);
            assert!(!d.is_busy());

            d.error.show("Folder unavailable".into(), None);
            assert_eq!(d.error.banner(), Some("Folder unavailable"));
            assert!(d.error.field(d.path_input(), cx).is_none());
            assert!(!d.error.pending_focus);
        });
    }

    #[test]
    fn forum_feedback_uses_the_normalized_name_and_correct_noun() {
        let invalid = |raw: &str| {
            let error = validate_channel(raw, "").unwrap_err();
            name_error(ChannelKind::Forum, raw, error)
        };
        assert_eq!(invalid("  "), "Enter a forum name.");
        assert_eq!(invalid("## !"), "Include a letter, number or underscore.");
        assert!(validate_channel(&format!("#{}---", "界".repeat(100)), "").is_ok());
        assert_eq!(invalid(&"界".repeat(101)), "Forum names are at most 100 characters.");
    }

    #[test]
    fn provider_preselection() {
        let mut s = StoreState::new();
        assert_eq!(default_provider(&s, "mock"), "custom:mock");
        assert_eq!(default_provider(&s, "daemon"), "openai");
        s.set_auth(vec![
            AuthStatus {
                provider: ProviderId::OpenAi,
                state: AuthState::SignedOut,
            },
            AuthStatus {
                provider: ProviderId::ClaudeCode,
                state: AuthState::External { detail: "claude".into() },
            },
        ]);
        assert_eq!(default_provider(&s, "daemon"), "claude-code");
        s.set_auth(vec![
            AuthStatus {
                provider: ProviderId::Xai,
                state: AuthState::SignedIn {
                    account: None,
                    expires_ms: None,
                },
            },
            AuthStatus {
                provider: ProviderId::ClaudeCode,
                state: AuthState::External { detail: "claude".into() },
            },
        ]);
        assert_eq!(default_provider(&s, "daemon"), "xai");
    }
}

/// The dialogs against a mock source: the controls, the model's effect on them, and what reaches the store.
#[cfg(test)]
mod tuning_dialogs {
    use super::*;
    use crate::overlay::{ActiveDialog, active_dialog, open_dialog};
    use gpui::{TestAppContext, VisualTestContext};
    use mlc_ui_state::{MockOptions, MockSource};
    use std::sync::Arc;
    use std::time::Duration;

    struct Host(Entity<crate::NavOverlay>);
    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(self.0.clone())
        }
    }

    fn setup(cx: &mut TestAppContext) -> (Entity<AppStore>, &mut VisualTestContext) {
        let store = cx.update(|cx| {
            mlc_ui_theme::init(cx);
            mlc_ui_kit::init(cx);
            let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
            AppStore::init(Arc::new(src), cx)
        });
        pump(cx, &store, |s| !s.categories.is_empty());
        store.update(cx, |s, cx| s.refresh_providers(true, cx).detach());
        pump(cx, &store, |s| s.providers.loaded);
        let (_, cx) = cx.add_window_view(|_, cx| Host(crate::overlay(cx)));
        cx.run_until_parked();
        (store, cx)
    }

    fn pump(cx: &mut TestAppContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
        for _ in 0..400 {
            cx.run_until_parked();
            if store.read_with(cx, |s, _| done(s)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("condition not reached");
    }

    fn spawn_dialog(cx: &mut VisualTestContext, store: &Entity<AppStore>) -> Entity<SpawnAgentDialog> {
        let cat = store.read_with(cx, |s, _| s.categories[0].id);
        cx.update(|_, cx| open_dialog(DialogRequest::SpawnAgent { category: Some(cat), forum: None }, cx));
        cx.run_until_parked();
        let Some(ActiveDialog::Spawn(dlg)) = cx.update(|_, cx| active_dialog(cx)) else { panic!("spawn dialog") };
        dlg
    }

    /// Pick a provider and a model the way the controls do, then wait for the provider's models to arrive.
    fn choose(cx: &mut VisualTestContext, dlg: &Entity<SpawnAgentDialog>, provider: &str, model: &str) {
        dlg.update(cx, |d, cx| {
            d.provider_select().update(cx, |p, cx| assert!(p.set_selected_value(provider, cx), "{provider} is offered"));
            d.on_provider_changed(cx);
            d.model_input().update(cx, |m, cx| m.set_text(model, cx));
        });
        for _ in 0..200 {
            cx.run_until_parked();
            if dlg.read_with(cx, |d, cx| d.form(cx).caps.is_some()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("{model} did not become known");
    }

    #[gpui::test]
    fn the_spawn_dialog_offers_the_gateway_and_keyed_providers_and_follows_the_model(cx: &mut TestAppContext) {
        let (store, cx) = setup(cx);
        let dlg = spawn_dialog(cx, &store);
        let offered: Vec<String> = dlg.read_with(cx, |d, cx| d.provider_select().read(cx).options().iter().map(|o| o.value.to_string()).collect());
        assert!(offered.iter().any(|v| v == "openrouter"), "{offered:?}");
        assert!(offered.iter().any(|v| v == "hosted:deepseek"), "a provider with keys of its own is offered: {offered:?}");
        assert!(offered.iter().any(|v| v == "claude-code") && offered.iter().any(|v| v == "custom:mock"));
        // A provider without a key is reached through OpenRouter: a vendor there, not a provider of its own.
        let keyless = store.read_with(cx, |s, _| {
            s.providers.list.iter().filter(|p| matches!(p.id, ProviderId::Hosted(_)) && !p.keys.has_key()).map(|p| p.id.to_string()).collect::<Vec<_>>()
        });
        assert!(!keyless.is_empty());
        assert!(keyless.iter().all(|v| !offered.contains(v)), "{offered:?}");

        // Sonnet: five effort levels, a fast tier. The levels are the model's own.
        choose(cx, &dlg, "openrouter", "anthropic/claude-sonnet-5");
        let (efforts, fast) = dlg.read_with(cx, |d, cx| {
            let caps = d.form(cx).caps.unwrap();
            (caps.reasoning.efforts.clone(), caps.fast.is_some())
        });
        assert_eq!(efforts, ["low", "medium", "high", "xhigh", "max"]);
        assert!(fast);
        dlg.update(cx, |d, cx| {
            d.edit_tuning(
                |t, caps| {
                    t.set_effort("max");
                    t.fast = true;
                    assert!(caps.is_some());
                },
                cx,
            )
        });
        // Haiku has three levels and no fast tier: "max" becomes "high", Fast is off.
        dlg.update(cx, |d, cx| d.model_input().update(cx, |m, cx| m.set_text("anthropic/claude-haiku-5", cx)));
        cx.run_until_parked();
        let t = dlg.read_with(cx, |d, cx| d.tuning_form(cx));
        assert_eq!(t.effort.as_deref(), Some("high"));
        assert!(!t.fast);
        // A model that is not listed: nothing about it is known, so nothing is kept.
        dlg.update(cx, |d, cx| d.model_input().update(cx, |m, cx| m.set_text("anthropic/not-a-model", cx)));
        cx.run_until_parked();
        let form = dlg.read_with(cx, |d, cx| d.form(cx));
        assert!(form.caps.is_none());
        assert_eq!(form.tuning.effort, None);
    }

    #[gpui::test]
    fn spawning_sends_the_chosen_tuning_and_an_untouched_dialog_sends_none(cx: &mut TestAppContext) {
        let (store, cx) = setup(cx);
        let before = store.read_with(cx, |s, _| s.agents.len());

        // Everything automatic.
        let dlg = spawn_dialog(cx, &store);
        dlg.update(cx, |d, cx| {
            d.name_input().update(cx, |n, cx| n.set_text("Plain", cx));
            d.submit(cx);
        });
        pump(cx, &store, |s| s.agents.len() == before + 1);
        let plain = store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == "Plain").unwrap().spec.clone());
        assert_eq!(plain.tuning, AgentTuning::default());
        assert_eq!(plain.reasoning_effort, None);

        // High preset, fast, a threshold, a pinned key and spawning forbidden, on a model that has all of it.
        let dlg = spawn_dialog(cx, &store);
        choose(cx, &dlg, "openrouter", "anthropic/claude-sonnet-5");
        dlg.update(cx, |d, cx| {
            d.name_input().update(cx, |n, cx| n.set_text("Builder", cx));
            d.edit_tuning(
                |t, _| {
                    t.set_effort("xhigh");
                    t.fast = true;
                    t.guardrails = Some(GuardrailPreset::High);
                    t.set_threshold(80.0);
                    t.key = Some("openrouter-api-key".into());
                    t.spawn = Tri::No;
                },
                cx,
            );
            d.submit(cx);
        });
        pump(cx, &store, |s| s.agents.len() == before + 2);
        let a = store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == "Builder").unwrap().spec.clone());
        assert_eq!((a.provider.to_string().as_str(), a.model.as_str()), ("openrouter", "anthropic/claude-sonnet-5"));
        assert_eq!(a.reasoning_effort.as_deref(), Some("xhigh"));
        assert_eq!(
            a.tuning,
            AgentTuning {
                guardrails: Some(GuardrailPreset::High),
                speed: Some(Speed::Fast),
                compact: Some(CompactTuning { enabled: None, threshold_pct: Some(80), model: None }),
                key: Some("openrouter-api-key".into()),
                spawn: Some(false),
                route: None,
                soul: None,
            }
        );
    }

    /// The mock starts agents whatever the settings say, so what keeps this one off Pragma is its own switch.
    #[gpui::test]
    fn a_blocked_pragma_row_is_greyed_out_and_cannot_be_chosen(cx: &mut TestAppContext) {
        let (store, cx) = setup(cx);
        let dlg = spawn_dialog(cx, &store);
        choose(cx, &dlg, "openrouter", "anthropic/claude-sonnet-5");
        let effort = dlg.read_with(cx, |d, cx| d.tuning.read(cx).effort.clone());
        let row = |cx: &mut VisualTestContext| effort.read_with(cx, |s, _| s.options().iter().find(|o| is_pragma(Some(&o.value))).cloned().expect("mlcd knows Pragma"));
        assert_eq!((row(cx).disabled, row(cx).detail), (false, None));

        dlg.update(cx, |d, cx| d.edit_tuning(|t, _| t.spawn = Tri::No, cx));
        cx.run_until_parked();
        let blocked = row(cx);
        assert_eq!((blocked.disabled, blocked.detail.as_deref()), (true, Some(Block::SpawnOffForAgent.reason())), "greyed out, with the reason");
        assert!(effort.read_with(cx, |s, _| s.options().iter().all(|o| o.disabled == is_pragma(Some(&o.value)))), "the levels stay");

        // End goes to the strongest level, not to Pragma.
        cx.update(|window, cx| window.focus(&effort.focus_handle(cx), cx));
        cx.simulate_keystrokes("down end enter");
        assert_eq!(dlg.read_with(cx, |d, cx| d.tuning_form(cx).effort).as_deref(), Some("max"));

        // An agent that is on it when it becomes blocked keeps showing it.
        dlg.update(cx, |d, cx| d.edit_tuning(|t, _| (t.spawn, t.effort) = (Tri::Yes, Some(pragma::PRAGMA.into())), cx));
        dlg.update(cx, |d, cx| d.edit_tuning(|t, _| t.spawn = Tri::No, cx));
        cx.run_until_parked();
        assert!(row(cx).disabled);
        assert_eq!(effort.read_with(cx, |s, _| s.selected_value()).as_deref(), Some(pragma::PRAGMA));
    }

    #[gpui::test]
    fn changing_the_provider_drops_the_pinned_key(cx: &mut TestAppContext) {
        let (store, cx) = setup(cx);
        let dlg = spawn_dialog(cx, &store);
        choose(cx, &dlg, "openrouter", "anthropic/claude-sonnet-5");
        dlg.update(cx, |d, cx| d.edit_tuning(|t, _| t.key = Some("openrouter-api-key".into()), cx));
        assert!(dlg.read_with(cx, |d, cx| d.tuning_form(cx).key.is_some()));
        choose(cx, &dlg, "hosted:deepseek", "deepseek-chat");
        assert_eq!(dlg.read_with(cx, |d, cx| d.tuning_form(cx).key), None, "a slot of another provider means nothing here");
    }

    #[gpui::test]
    fn the_editor_starts_from_the_agent_and_sends_only_what_changed(cx: &mut TestAppContext) {
        let (store, cx) = setup(cx);
        let cat = store.read_with(cx, |s, _| s.categories[0].id);
        let spec = AgentSpec {
            name: "Edith".into(),
            provider: ProviderId::OpenRouter,
            model: "anthropic/claude-sonnet-5".into(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: Some("high".into()),
            tuning: AgentTuning { guardrails: Some(GuardrailPreset::Moderate), speed: Some(Speed::Fast), ..Default::default() },
        };
        store.update(cx, |s, cx| s.spawn_agent(cat, spec.clone(), AgentPlacement::NewChannel, None, cx).detach());
        pump_visual(cx, &store, |s| s.agents.values().any(|a| a.spec.name == "Edith"));
        let agent = store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == "Edith").unwrap().id);
        let (dlg, cx) = cx.add_window_view(|_, cx| AgentEditDialog::new(agent, cx));
        for _ in 0..200 {
            cx.run_until_parked();
            if dlg.read_with(cx, |d, cx| d.form(cx).caps.is_some()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let form = dlg.read_with(cx, |d, cx| d.form(cx));
        assert_eq!(form.tuning.guardrails, Some(GuardrailPreset::Moderate));
        assert!(form.tuning.fast);
        assert_eq!(form.tuning.effort.as_deref(), Some("high"));
        assert_eq!(build_patch(&spec, &form).map(|p| p.is_empty()), Ok(true), "opening and saving changes nothing");

        // Another model: the effort and the speed are re-checked against it and reach the agent.
        dlg.update(cx, |d, cx| d.model_input().update(cx, |m, cx| m.set_text("anthropic/claude-haiku-5", cx)));
        cx.run_until_parked();
        dlg.update(cx, |d, cx| d.submit(cx));
        pump_visual(cx, &store, |s| s.agents.get(&agent).is_some_and(|a| a.spec.model == "anthropic/claude-haiku-5"));
        let a = store.read_with(cx, |s, _| s.agents.get(&agent).unwrap().spec.clone());
        assert_eq!(a.reasoning_effort.as_deref(), Some("high"));
        assert!(!dlg.read_with(cx, |d, cx| d.form(cx).tuning.fast), "haiku has no fast tier");
    }

    #[gpui::test]
    fn the_spawn_dialog_starts_without_a_soul_counts_it_and_caps_it(cx: &mut TestAppContext) {
        let (store, cx) = setup(cx);
        let before = store.read_with(cx, |s, _| s.agents.len());
        let dlg = spawn_dialog(cx, &store);
        let soul = dlg.read_with(cx, |d, cx| d.soul_input(cx));
        assert_eq!(soul.read_with(cx, |i, _| i.text().to_owned()), "", "nothing is pre-filled; the hint is only a placeholder");
        assert_eq!(dlg.read_with(cx, |d, cx| d.tuning_form(cx).soul), "");

        soul.update(cx, |i, cx| i.set_text("Dry, terse. Allergic to hype.", cx));
        cx.run_until_parked();
        assert_eq!(dlg.read_with(cx, |d, cx| d.tuning_form(cx).soul), "Dry, terse. Allergic to hype.");

        // A paste past the limit is cut where the counter stops.
        soul.update(cx, |i, cx| i.set_text("x".repeat(SOUL_MAX_CHARS + 100), cx));
        cx.run_until_parked();
        assert_eq!(soul.read_with(cx, |i, _| i.text().chars().count()), SOUL_MAX_CHARS);
        assert_eq!(dlg.read_with(cx, |d, cx| d.tuning_form(cx).soul.chars().count()), SOUL_MAX_CHARS);

        soul.update(cx, |i, cx| i.set_text("  Dry, terse.  ", cx));
        cx.run_until_parked();
        dlg.update(cx, |d, cx| {
            d.name_input().update(cx, |n, cx| n.set_text("Souled", cx));
            d.submit(cx);
        });
        pump(cx, &store, |s| s.agents.len() == before + 1);
        let a = store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == "Souled").unwrap().spec.clone());
        assert_eq!(a.tuning.soul.as_deref(), Some("Dry, terse."));
    }

    #[gpui::test]
    fn the_editor_shows_the_soul_and_sends_a_patch_only_for_a_changed_one(cx: &mut TestAppContext) {
        let (store, cx) = setup(cx);
        let cat = store.read_with(cx, |s, _| s.categories[0].id);
        let spec = AgentSpec {
            name: "Edith".into(),
            provider: ProviderId::OpenRouter,
            model: "anthropic/claude-sonnet-5".into(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: Some("high".into()),
            tuning: AgentTuning { guardrails: Some(GuardrailPreset::Moderate), soul: Some("Calm. Exact.".into()), ..Default::default() },
        };
        store.update(cx, |s, cx| s.spawn_agent(cat, spec.clone(), AgentPlacement::NewChannel, None, cx).detach());
        pump_visual(cx, &store, |s| s.agents.values().any(|a| a.spec.name == "Edith"));
        let agent = store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == "Edith").unwrap().id);
        let (dlg, cx) = cx.add_window_view(|_, cx| AgentEditDialog::new(agent, cx));
        cx.run_until_parked();
        let soul = dlg.read_with(cx, |d, cx| d.soul_input(cx));
        assert_eq!(soul.read_with(cx, |i, _| i.text().to_owned()), "Calm. Exact.");
        let current = store.read_with(cx, |s, _| s.agents[&agent].spec.clone());
        assert_eq!(build_patch(&current, &dlg.read_with(cx, |d, cx| d.form(cx))).map(|p| p.is_empty()), Ok(true), "opening and saving changes nothing");

        // Cleared: the soul goes, the guardrails stay.
        soul.update(cx, |i, cx| i.clear(cx));
        cx.run_until_parked();
        dlg.update(cx, |d, cx| d.submit(cx));
        pump_visual(cx, &store, |s| s.agents.get(&agent).is_some_and(|a| a.spec.tuning.soul.is_none()));
        let a = store.read_with(cx, |s, _| s.agents[&agent].spec.clone());
        assert_eq!(a.tuning.guardrails, Some(GuardrailPreset::Moderate));
    }

    fn pump_visual(cx: &mut VisualTestContext, store: &Entity<AppStore>, mut done: impl FnMut(&AppStore) -> bool) {
        for _ in 0..400 {
            cx.run_until_parked();
            if store.read_with(cx, |s, _| done(s)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("condition not reached");
    }
}
