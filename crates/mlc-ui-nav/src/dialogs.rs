//! Create and manage dialogs opened through [`crate::open_dialog`] and
//! rendered by the [`crate::NavOverlay`].

use crate::forms::*;
use crate::keys;
use crate::overlay::close_dialog;
use crate::status::{PERMISSION_MODES, PROVIDERS, permission_mode_index, permission_mode_label};
use gpui::prelude::*;
use gpui::{App, Context, Entity, FocusHandle, Focusable, PathPromptOptions, Subscription, Window, div, px};
use mlc_protocol::*;
use mlc_ui_kit::{
    Button, ButtonSize, Field, InputEvent, Modal, Select, SelectEvent, SelectOption, Tabs, TabsVariant, TextArea, TextInput,
    icons,
};
use mlc_ui_state::{AppStore, Surface};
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

// ───────────────────────────── spawn agent ─────────────────────────────

/// Spawn an agent: project, name, provider, model, placement (new channel or
/// new forum post), permission mode and an optional first prompt.
pub struct SpawnAgentDialog {
    category: Entity<Select>,
    name: Entity<TextInput>,
    /// Last auto-suggested name; replaced on project change while unedited.
    suggested_name: String,
    provider: Entity<Select>,
    model: Entity<TextInput>,
    default_model: String,
    in_forum: bool,
    forum: Entity<Select>,
    post_title: Entity<TextInput>,
    prompt: Entity<TextArea>,
    mode: PermissionMode,
    error: Feedback,
    busy: bool,
    _subs: Vec<Subscription>,
}

fn category_options(cx: &App) -> Vec<SelectOption> {
    let store = AppStore::global(cx);
    let s = store.read(cx);
    s.categories
        .iter()
        .map(|c| SelectOption::new(c.id.to_string(), c.name.clone()).detail(c.root.display().to_string()))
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

fn provider_options(cx: &App) -> Vec<SelectOption> {
    let store = AppStore::global(cx);
    let s = store.read(cx);
    PROVIDERS
        .iter()
        .map(|(value, label)| {
            let mut o = SelectOption::new(*value, *label);
            if let Some(a) = value.parse::<ProviderId>().ok().and_then(|p| s.auth_for(&p)) {
                o = o.detail(match &a.state {
                    AuthState::SignedIn { .. } => "signed in",
                    AuthState::SignedOut => "signed out",
                    AuthState::External { .. } => "external",
                    AuthState::Error { .. } => "error",
                });
            }
            o
        })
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
        let default_provider = {
            let s = store.read(cx);
            s.prefs
                .preferred_provider
                .as_ref()
                .map(ToString::to_string)
                .filter(|p| PROVIDERS.iter().any(|(v, _)| *v == p.as_str()))
                .unwrap_or_else(|| default_provider(s.state(), s.source_name()).to_owned())
        };
        let prov_opts = provider_options(cx);
        let prov_ix = prov_opts.iter().position(|o| o.value.as_ref() == default_provider);
        let provider = cx.new(|cx| Select::new(prov_opts, cx).field("Provider").selected_index(prov_ix));
        let default_model = default_provider
            .parse::<ProviderId>()
            .map(|p| default_model_for(&p, &models))
            .unwrap_or_default();

        let name_text = suggest_agent_name(&agent_names_in(category, cx));
        let name = cx.new(|cx| TextInput::single_line(cx).field("Agent name").with_text(name_text.clone()));
        let model = cx.new(|cx| {
            TextInput::single_line(cx)
                .field("Model")
                .with_text(default_model.clone())
                .mono(true)
        });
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

        let mut subs = vec![
            wire_input(&model, cx, |t| t.error.clear(), Self::submit),
            wire_input(&post_title, cx, |t| t.error.clear(), Self::submit),
            wire_input(&prompt, cx, |t| t.error.clear(), Self::submit),
            wire_input(&name, cx, |t| t.error.clear(), Self::submit),
        ];
        subs.push(cx.subscribe(&category_sel, |this, _, ev: &SelectEvent, cx| {
            let SelectEvent::Changed(..) = ev;
            this.on_category_changed(cx);
        }));
        subs.push(cx.subscribe(&provider, |this, _, ev: &SelectEvent, cx| {
            let SelectEvent::Changed(..) = ev;
            this.on_provider_changed(cx);
        }));
        subs.push(cx.subscribe(&forum_sel, |this, _, _: &SelectEvent, cx| {
            this.error.clear();
            cx.notify();
        }));

        Self {
            category: category_sel,
            name,
            suggested_name: name_text,
            provider,
            model,
            default_model,
            in_forum: forum.is_some(),
            forum: forum_sel,
            post_title,
            prompt,
            mode: PermissionMode::WorkspaceWrite,
            error: Feedback::default(),
            busy: false,
            _subs: subs,
        }
    }

    pub fn category_select(&self) -> &Entity<Select> {
        &self.category
    }
    pub fn provider_select(&self) -> &Entity<Select> {
        &self.provider
    }
    pub fn forum_select(&self) -> &Entity<Select> {
        &self.forum
    }
    pub fn name_input(&self) -> &Entity<TextInput> {
        &self.name
    }
    pub fn model_input(&self) -> &Entity<TextInput> {
        &self.model
    }
    pub fn post_title_input(&self) -> &Entity<TextInput> {
        &self.post_title
    }
    pub fn prompt_input(&self) -> &Entity<TextArea> {
        &self.prompt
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
        let Some(provider) = self
            .provider
            .read(cx)
            .selected_value()
            .and_then(|v| v.parse::<ProviderId>().ok())
        else {
            return;
        };
        let models = AppStore::global(cx).read(cx).models.clone();
        let new_default = default_model_for(&provider, &models);
        let current = self.model.read(cx).text().trim().to_string();
        if current.is_empty() || current == self.default_model {
            self.model.update(cx, |m, cx| m.set_text(new_default.clone(), cx));
        }
        self.default_model = new_default;
        self.error.clear();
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
                .provider
                .read(cx)
                .selected_value()
                .map(|v| v.to_string())
                .unwrap_or_default(),
            model: self.model.read(cx).text().to_string(),
            in_forum: self.in_forum,
            forum: self.forum.read(cx).selected_value().and_then(|v| v.parse().ok()),
            post_title: self.post_title.read(cx).text().to_string(),
            prompt: self.prompt.read(cx).text().to_string(),
            mode: self.mode,
        }
    }

    pub fn submit(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let form = self.form(cx);
        let req = match build_spawn(&form) {
            Ok(r) => r,
            Err(e) => {
                let target = if form.category.is_none() {
                    self.category.focus_handle(cx)
                } else if form.name.trim().is_empty() {
                    self.name.focus_handle(cx)
                } else if form.provider.parse::<ProviderId>().is_err() {
                    self.provider.focus_handle(cx)
                } else if form.model.trim().is_empty() {
                    self.model.focus_handle(cx)
                } else {
                    self.forum.focus_handle(cx)
                };
                self.error.show(e, Some(target));
                cx.notify();
                return;
            }
        };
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
        self.error.focus_once(window, cx);
        let t = cx.theme().clone();
        let stacked = window.viewport_size().width < px(520.);
        let has_projects = !self.category.read(cx).options().is_empty();
        let has_forums = !self.forum.read(cx).options().is_empty();
        let provider = self
            .provider
            .read(cx)
            .selected_value()
            .and_then(|v| v.parse::<ProviderId>().ok());
        let store = AppStore::global(cx);
        let (suggestions, auth_note): (Vec<(String, String)>, Option<String>) = {
            let s = store.read(cx);
            let sugg = provider
                .as_ref()
                .map(|p| {
                    s.models
                        .iter()
                        .filter(|m| &m.provider == p)
                        .take(6)
                        .map(|m| (m.id.clone(), m.display_name.clone()))
                        .collect()
                })
                .unwrap_or_default();
            let note = provider.as_ref().and_then(|p| s.auth_for(p)).and_then(|a| match &a.state {
                AuthState::SignedOut => Some("Sign in from Settings → Providers & subscriptions.".to_owned()),
                AuthState::External { .. } if s.source_name() == "mock" => {
                    Some("This preview uses a simulated account.".to_owned())
                }
                AuthState::External { detail } => Some(detail.clone()),
                AuthState::Error { message } => Some(message.clone()),
                AuthState::SignedIn { .. } => None,
            });
            (sugg, note)
        };
        let current_model = self.model.read(cx).text().to_string();

        let has_suggestions = suggestions.iter().any(|(id, _)| id != &current_model);
        let suggestions =
            div()
                .flex()
                .flex_wrap()
                .w_full()
                .min_w_0()
                .gap(t.metrics.gap_sm)
                .children(suggestions.into_iter().enumerate().map(|(ix, (id, label))| {
                    let selected = id == current_model;
                    let label = if label.trim().is_empty() { id.clone() } else { label };
                    div().min_w_0().max_w(gpui::relative(1.)).child(
                        Button::subtle(("nav-model-sugg", ix), label)
                            .size(ButtonSize::Sm)
                            .selected(selected)
                            .tooltip(id.clone())
                            .disabled(self.busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.model.update(cx, |m, cx| m.set_text(id.clone(), cx));
                            })),
                    )
                }));
        let permissions = match self.mode {
            PermissionMode::ReadOnly => "Can read files and rooms. Cannot edit files or run commands.",
            PermissionMode::WorkspaceWrite => "Can edit workspace files. Risky commands need approval.",
            PermissionMode::FullAuto => "Runs allowed commands without asking for approval.",
        };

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
            .children(pair(
                stacked,
                Field::new("Provider")
                    .required(true)
                    .error(self.error.field(&self.provider, cx))
                    .child(self.provider.clone()),
                Field::new("Model")
                    .required(true)
                    .error(self.error.field(&self.model, cx))
                    .child(self.model.clone()),
            ))
            .when(has_suggestions, |m| m.child(suggestions))
            .when_some(auth_note, |m, note| {
                m.child(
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
                        .child(div().flex_1().min_w_0().line_clamp(2).child(note)),
                )
            })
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
