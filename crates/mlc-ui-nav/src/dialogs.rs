//! Create dialogs (new project, channel/forum, post, spawn agent) and a
//! confirm dialog (delete / stop). Opened through [`crate::open_dialog`] and
//! rendered by the [`crate::NavOverlay`]. They read and write only through
//! [`AppStore`].

use crate::forms::*;
use crate::overlay::close_dialog;
use crate::status::{PERMISSION_MODES, PROVIDERS, permission_mode_index, permission_mode_label};
use gpui::prelude::*;
use gpui::{
    App, Context, Entity, FocusHandle, Focusable, PathPromptOptions, SharedString, Subscription, Window, div, px,
};
use mlc_protocol::*;
use mlc_ui_kit::{
    Button, ButtonSize, Chip, Field, InputEvent, Label, LabelColor, Modal, Select, SelectEvent, SelectOption, Tabs,
    TabsVariant, TextArea, TextInput, icons,
};
use mlc_ui_state::AppStore;
use mlc_ui_theme::ActiveTheme;

fn error_row(error: &Option<String>) -> Option<impl IntoElement> {
    error.as_ref().map(|e| {
        div().flex().gap(px(6.)).child(Label::new(icons::WARNING).color(LabelColor::Danger)).child(
            Label::new(e.clone()).color(LabelColor::Danger).small(),
        )
    })
}

fn footer<T: 'static>(
    primary_label: &'static str,
    busy: bool,
    danger: bool,
    cx: &Context<T>,
    on_primary: impl Fn(&mut T, &mut Context<T>) + 'static,
) -> impl IntoElement {
    let primary = if danger { Button::danger("nav-dialog-ok", primary_label) } else { Button::primary("nav-dialog-ok", primary_label) };
    div()
        .flex()
        .gap(px(8.))
        .child(Button::ghost("nav-dialog-cancel", "Cancel").on_click(|_, _, cx| close_dialog(cx)))
        .child(primary.disabled(busy).on_click(cx.listener(move |this, _, _, cx| on_primary(this, cx))))
}

/// Subscribe to an input: Enter submits, edits clear the error.
fn wire_input<T: 'static>(
    input: &Entity<TextInput>,
    cx: &mut Context<T>,
    clear_error: fn(&mut T) -> bool,
    submit: fn(&mut T, &mut Context<T>),
) -> Subscription {
    cx.subscribe(input, move |this, _, ev: &InputEvent, cx| match ev {
        InputEvent::Submit(_) => submit(this, cx),
        InputEvent::Changed => {
            if clear_error(this) {
                cx.notify();
            }
        }
    })
}

// ───────────────────────────── new category ─────────────────────────────

/// "Add project": root directory (absolute) + name (defaults to the dir name).
pub struct CategoryDialog {
    name: Entity<TextInput>,
    path: Entity<TextInput>,
    auto_name: String,
    error: Option<String>,
    busy: bool,
    _subs: Vec<Subscription>,
}

impl CategoryDialog {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| TextInput::single_line(cx).placeholder("my-project"));
        let path = cx.new(|cx| TextInput::single_line(cx).placeholder("/Users/me/src/my-project").mono(true));
        let mut subs = vec![
            wire_input(&name, cx, |t| t.error.take().is_some(), Self::submit),
            wire_input(&path, cx, |t| t.error.take().is_some(), Self::submit),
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
        Self { name, path, auto_name: String::new(), error: None, busy: false, _subs: subs }
    }

    pub fn name_input(&self) -> &Entity<TextInput> { &self.name }
    pub fn path_input(&self) -> &Entity<TextInput> { &self.path }
    pub fn error(&self) -> Option<&str> { self.error.as_deref() }
    pub fn is_busy(&self) -> bool { self.busy }
    pub fn initial_focus(&self, cx: &App) -> FocusHandle { self.path.focus_handle(cx) }

    fn browse(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose project".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(p) = paths.into_iter().next() {
                    let _ = this.update(cx, |this, cx| this.path.update(cx, |i, cx| i.set_text(p.display().to_string(), cx)));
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
                self.error = Some(e);
                cx.notify();
                return;
            }
        };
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
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for CategoryDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        Modal::new("nav-new-category")
            .title("Add project")
            .description("A project is a root directory with its own channels, VCS history and code index.")
            .on_close(|_, _, cx| close_dialog(cx))
            .on_confirm(cx.listener(|this, _, _, cx| this.submit(cx)))
            .child(
                Field::new("Root directory").required(true).hint("Absolute path (~ is expanded). The files are imported, never modified.").child(
                    div()
                        .flex()
                        .gap(px(6.))
                        .items_center()
                        .child(div().flex_1().min_w_0().child(self.path.clone()))
                        .child(Button::subtle("nav-browse", "Browse…").on_click(cx.listener(|this, _, _, cx| this.browse(cx)))),
                ),
            )
            .child(Field::new("Name").child(self.name.clone()))
            .children(error_row(&self.error))
            .footer(footer("Add project", self.busy, false, cx, Self::submit))
    }
}

// ───────────────────────────── new channel / forum ─────────────────────────────

/// New text channel or forum in a category.
pub struct ChannelDialog {
    category: CategoryId,
    kind: ChannelKind,
    name: Entity<TextInput>,
    topic: Entity<TextInput>,
    error: Option<String>,
    busy: bool,
    _subs: Vec<Subscription>,
}

impl ChannelDialog {
    pub fn new(category: CategoryId, kind: ChannelKind, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| TextInput::single_line(cx).placeholder("new-channel"));
        let topic = cx.new(|cx| TextInput::single_line(cx).placeholder("What is this channel about? (optional)"));
        let subs = vec![
            wire_input(&name, cx, |t| t.error.take().is_some() || true, Self::submit),
            wire_input(&topic, cx, |t| t.error.take().is_some(), Self::submit),
        ];
        Self { category, kind, name, topic, error: None, busy: false, _subs: subs }
    }

    pub fn kind(&self) -> ChannelKind { self.kind }
    pub fn set_kind(&mut self, kind: ChannelKind, cx: &mut Context<Self>) {
        self.kind = kind;
        cx.notify();
    }
    pub fn name_input(&self) -> &Entity<TextInput> { &self.name }
    pub fn topic_input(&self) -> &Entity<TextInput> { &self.topic }
    pub fn error(&self) -> Option<&str> { self.error.as_deref() }
    pub fn initial_focus(&self, cx: &App) -> FocusHandle { self.name.focus_handle(cx) }

    pub fn submit(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let (name, topic) = match validate_channel(self.name.read(cx).text(), self.topic.read(cx).text()) {
            Ok(v) => v,
            Err(e) => {
                self.error = Some(e);
                cx.notify();
                return;
            }
        };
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
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for ChannelDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let cat_name = AppStore::global(cx).read(cx).category(self.category).map(|c| c.name.clone()).unwrap_or_default();
        let preview = normalize_channel_name(self.name.read(cx).text());
        let forum = self.kind == ChannelKind::Forum;
        let (title, desc) = if forum {
            ("New forum", "Each post in a forum is its own room — handy for one agent per task.")
        } else {
            ("New text channel", "A room where you and agents talk.")
        };
        Modal::new("nav-new-channel")
            .title(title)
            .description(format!("{desc} In {cat_name}."))
            .on_close(|_, _, cx| close_dialog(cx))
            .on_confirm(cx.listener(|this, _, _, cx| this.submit(cx)))
            .child(
                Tabs::new("nav-channel-kind")
                    .variant(TabsVariant::Segmented)
                    .tab(format!("{} Text channel", icons::HASH))
                    .tab(format!("{} Forum", icons::FORUM))
                    .selected(forum as usize)
                    .on_select(cx.listener(|this, ix: &usize, _, cx| {
                        let kind = if *ix == 1 { ChannelKind::Forum } else { ChannelKind::Text };
                        this.set_kind(kind, cx);
                    })),
            )
            .child(
                Field::new("Name")
                    .required(true)
                    .when(!preview.is_empty(), |f| {
                        f.hint(format!("Will be created as {}{preview}", if forum { "▤ " } else { "#" }))
                    })
                    .child(self.name.clone()),
            )
            .child(Field::new("Topic").child(self.topic.clone()))
            .children(error_row(&self.error))
            .footer(footer(if forum { "Create forum" } else { "Create channel" }, self.busy, false, cx, Self::submit))
    }
}

// ───────────────────────────── new forum post ─────────────────────────────

/// New post (thread) in a forum, with an optional first message.
pub struct PostDialog {
    forum: ChannelId,
    title: Entity<TextInput>,
    tags: Entity<TextInput>,
    message: Entity<TextArea>,
    error: Option<String>,
    busy: bool,
    _subs: Vec<Subscription>,
}

impl PostDialog {
    pub fn new(forum: ChannelId, cx: &mut Context<Self>) -> Self {
        let title = cx.new(|cx| TextInput::single_line(cx).placeholder("Fix the flaky reconnect test"));
        let tags = cx.new(|cx| TextInput::single_line(cx).placeholder("bug, perf (optional)"));
        let message = cx.new(|cx| {
            TextArea::multi_line(cx)
                .placeholder("First message (optional) — ⌘↩ to create")
                .bordered(true)
                .rows(3, 8)
                .submit_on_enter(false)
        });
        let subs = vec![
            wire_input(&title, cx, |t| t.error.take().is_some(), Self::submit),
            wire_input(&tags, cx, |t| t.error.take().is_some(), Self::submit),
            wire_input(&message, cx, |t| t.error.take().is_some(), Self::submit),
        ];
        Self { forum, title, tags, message, error: None, busy: false, _subs: subs }
    }

    pub fn title_input(&self) -> &Entity<TextInput> { &self.title }
    pub fn tags_input(&self) -> &Entity<TextInput> { &self.tags }
    pub fn message_input(&self) -> &Entity<TextArea> { &self.message }
    pub fn error(&self) -> Option<&str> { self.error.as_deref() }
    pub fn initial_focus(&self, cx: &App) -> FocusHandle { self.title.focus_handle(cx) }

    pub fn submit(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let (title, tags) = match validate_post(self.title.read(cx).text(), self.tags.read(cx).text()) {
            Ok(v) => v,
            Err(e) => {
                self.error = Some(e);
                cx.notify();
                return;
            }
        };
        let message = self.message.read(cx).text().trim().to_string();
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
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for PostDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let forum_name = AppStore::global(cx).read(cx).channel(self.forum).map(|c| c.name.clone()).unwrap_or_default();
        Modal::new("nav-new-post")
            .title("New post")
            .description(format!("In {} {forum_name}. Each post is its own room.", icons::FORUM))
            .width(px(500.))
            .on_close(|_, _, cx| close_dialog(cx))
            .on_confirm(cx.listener(|this, _, _, cx| this.submit(cx)))
            .child(Field::new("Title").required(true).child(self.title.clone()))
            .child(Field::new("Tags").hint("Comma separated").child(self.tags.clone()))
            .child(Field::new("First message").child(self.message.clone()))
            .children(error_row(&self.error))
            .footer(footer("Create post", self.busy, false, cx, Self::submit))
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
    error: Option<String>,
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
        .map(|c| SelectOption::new(c.id.to_string(), format!("{} {}", icons::FORUM, c.name)))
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
    let auth = |v: &str| v.parse::<ProviderId>().ok().and_then(|p| state.auth_for(&p).map(|a| a.state.clone()));
    if let Some((v, _)) = PROVIDERS.iter().find(|(v, _)| matches!(auth(v), Some(AuthState::SignedIn { .. }))) {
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
        let category_sel = cx.new(|cx| Select::new(cat_opts, cx).selected_index(cat_ix).placeholder("No projects yet"));
        let forum_opts = forum_options(category, cx);
        let forum_ix = forum.and_then(|f| forum_opts.iter().position(|o| o.value.as_ref() == f.to_string())).or(if forum_opts.is_empty() { None } else { Some(0) });
        let forum_sel = cx.new(|cx| Select::new(forum_opts, cx).selected_index(forum_ix).placeholder("No forums in this project"));

        // Provider: the mock provider when running on mock data, else OpenAI.
        let default_provider = {
            let s = store.read(cx);
            default_provider(s.state(), s.source_name())
        };
        let prov_opts = provider_options(cx);
        let prov_ix = prov_opts.iter().position(|o| o.value.as_ref() == default_provider);
        let provider = cx.new(|cx| Select::new(prov_opts, cx).selected_index(prov_ix));
        let default_model = default_model_for(&default_provider.parse().expect("known provider"), &models);

        let name_text = suggest_agent_name(&agent_names_in(category, cx));
        let name = cx.new(|cx| TextInput::single_line(cx).with_text(name_text.clone()));
        let model = cx.new(|cx| TextInput::single_line(cx).with_text(default_model.clone()).mono(true));
        let post_title = cx.new(|cx| TextInput::single_line(cx).placeholder("Defaults to the first line of the prompt"));
        let prompt = cx.new(|cx| {
            TextArea::multi_line(cx)
                .placeholder("What should the agent do first? (optional) — ⌘↩ to spawn")
                .bordered(true)
                .rows(3, 10)
                .submit_on_enter(false)
        });

        let mut subs = vec![
            wire_input(&model, cx, |t| t.error.take().is_some(), Self::submit),
            wire_input(&post_title, cx, |t| t.error.take().is_some(), Self::submit),
            wire_input(&prompt, cx, |t| t.error.take().is_some(), Self::submit),
            wire_input(&name, cx, |t| t.error.take().is_some(), Self::submit),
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
            this.error = None;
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
            error: None,
            busy: false,
            _subs: subs,
        }
    }

    pub fn category_select(&self) -> &Entity<Select> { &self.category }
    pub fn provider_select(&self) -> &Entity<Select> { &self.provider }
    pub fn forum_select(&self) -> &Entity<Select> { &self.forum }
    pub fn name_input(&self) -> &Entity<TextInput> { &self.name }
    pub fn model_input(&self) -> &Entity<TextInput> { &self.model }
    pub fn post_title_input(&self) -> &Entity<TextInput> { &self.post_title }
    pub fn prompt_input(&self) -> &Entity<TextArea> { &self.prompt }
    pub fn error(&self) -> Option<&str> { self.error.as_deref() }
    pub fn is_busy(&self) -> bool { self.busy }
    pub fn initial_focus(&self, cx: &App) -> FocusHandle { self.prompt.focus_handle(cx) }

    pub fn set_in_forum(&mut self, in_forum: bool, cx: &mut Context<Self>) {
        self.in_forum = in_forum;
        self.error = None;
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
        let Some(provider) = self.provider.read(cx).selected_value().and_then(|v| v.parse::<ProviderId>().ok()) else { return };
        let models = AppStore::global(cx).read(cx).models.clone();
        let new_default = default_model_for(&provider, &models);
        let current = self.model.read(cx).text().trim().to_string();
        if current.is_empty() || current == self.default_model {
            self.model.update(cx, |m, cx| m.set_text(new_default.clone(), cx));
        }
        self.default_model = new_default;
        self.error = None;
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
        self.error = None;
        cx.notify();
    }

    /// Current raw form values.
    pub fn form(&self, cx: &App) -> SpawnForm {
        SpawnForm {
            category: self.selected_category(cx),
            name: self.name.read(cx).text().to_string(),
            provider: self.provider.read(cx).selected_value().map(|v| v.to_string()).unwrap_or_default(),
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
        let req = match build_spawn(&self.form(cx)) {
            Ok(r) => r,
            Err(e) => {
                self.error = Some(e);
                cx.notify();
                return;
            }
        };
        self.busy = true;
        cx.notify();
        let task = AppStore::global(cx).update(cx, |s, cx| s.spawn_agent(req.category, req.spec, req.placement, req.initial_prompt, cx));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match res {
                    Ok(_) => close_dialog(cx),
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for SpawnAgentDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme().clone();
        let has_forums = !self.forum.read(cx).options().is_empty();
        let provider = self.provider.read(cx).selected_value().and_then(|v| v.parse::<ProviderId>().ok());
        let store = AppStore::global(cx);
        let (suggestions, auth_note): (Vec<(String, String)>, Option<String>) = {
            let s = store.read(cx);
            let sugg = provider
                .as_ref()
                .map(|p| s.models.iter().filter(|m| &m.provider == p).take(6).map(|m| (m.id.clone(), m.display_name.clone())).collect())
                .unwrap_or_default();
            let note = provider.as_ref().and_then(|p| s.auth_for(p)).and_then(|a| match &a.state {
                AuthState::SignedOut => Some("Not signed in to this provider — sign in from the sidebar's account row.".to_string()),
                AuthState::External { detail } => Some(detail.clone()),
                AuthState::Error { message } => Some(message.clone()),
                AuthState::SignedIn { .. } => None,
            });
            (sugg, note)
        };
        let current_model = self.model.read(cx).text().to_string();

        let chips = div().flex().flex_wrap().gap(px(4.)).children(suggestions.into_iter().enumerate().map(|(ix, (id, label))| {
            let selected = id == current_model;
            Chip::new(label).id(("nav-model-sugg", ix)).selected(selected).tooltip(id.clone()).on_click(cx.listener(
                move |this, _, _, cx| {
                    let id = id.clone();
                    this.model.update(cx, |m, cx| m.set_text(id, cx));
                },
            ))
        }));

        Modal::new("nav-spawn-agent")
            .title("New agent")
            .description("Agents work on their own VCS branch and can read every room of their project.")
            .width(px(540.))
            .on_close(|_, _, cx| close_dialog(cx))
            .on_confirm(cx.listener(|this, _, _, cx| this.submit(cx)))
            .child(Field::new("Project").required(true).child(self.category.clone()))
            .child(
                div()
                    .flex()
                    .gap(px(10.))
                    .child(div().flex_1().child(Field::new("Name").required(true).child(self.name.clone())))
                    .child(div().flex_1().child(Field::new("Provider").required(true).child(self.provider.clone()))),
            )
            .child(
                Field::new("Model")
                    .required(true)
                    .hint("Any model id the provider accepts")
                    .child(self.model.clone())
                    .child(chips),
            )
            .when_some(auth_note, |m, note| {
                m.child(div().text_size(t.metrics.text_xs).text_color(t.colors.warning).child(note))
            })
            .child(
                Field::new("Placement").child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .child(
                            Tabs::new("nav-spawn-placement")
                                .variant(TabsVariant::Segmented)
                                .tab(format!("{} New channel", icons::HASH))
                                .tab(format!("{} New forum post", icons::FORUM))
                                .selected(self.in_forum as usize)
                                .on_select(cx.listener(|this, ix: &usize, _, cx| this.set_in_forum(*ix == 1, cx))),
                        )
                        .when(self.in_forum, |d| {
                            d.child(
                                div()
                                    .flex()
                                    .gap(px(10.))
                                    .child(div().w(px(190.)).flex_none().child(self.forum.clone()))
                                    .child(div().flex_1().min_w_0().child(self.post_title.clone())),
                            )
                            .when(!has_forums, |d| {
                                d.child(Label::new("This project has no forum yet — create one from the project's + menu.").small().color(LabelColor::Warning))
                            })
                        }),
                ),
            )
            .child(
                Field::new("Permissions").child(
                    Tabs::new("nav-spawn-mode")
                        .variant(TabsVariant::Segmented)
                        .items(PERMISSION_MODES.iter().map(|m| mlc_ui_kit::TabItem::new(permission_mode_label(*m))))
                        .selected(permission_mode_index(self.mode))
                        .on_select(cx.listener(|this, ix: &usize, _, cx| this.set_mode(PERMISSION_MODES[*ix], cx))),
                ),
            )
            .child(Field::new("First prompt").child(self.prompt.clone()))
            .children(error_row(&self.error))
            .footer(
                div()
                    .flex()
                    .gap(px(8.))
                    .child(Button::ghost("nav-dialog-cancel", "Cancel").on_click(|_, _, cx| close_dialog(cx)))
                    .child(
                        Button::primary("nav-dialog-ok", if self.busy { "Spawning…" } else { "Spawn agent" })
                            .icon(icons::SPARK)
                            .size(ButtonSize::Md)
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
                    ),
            )
    }
}

// ───────────────────────────── confirm ─────────────────────────────

/// Confirmation for destructive actions (delete category/channel, stop agent).
pub struct ConfirmDialog {
    request: DialogRequest,
    focus: FocusHandle,
    error: Option<String>,
    busy: bool,
}

impl Focusable for ConfirmDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle { self.focus.clone() }
}

impl ConfirmDialog {
    pub fn new(request: DialogRequest, cx: &mut Context<Self>) -> Self {
        Self { request, focus: cx.focus_handle(), error: None, busy: false }
    }

    pub fn request(&self) -> &DialogRequest { &self.request }
    pub fn error(&self) -> Option<&str> { self.error.as_deref() }

    fn texts(&self, cx: &App) -> (String, String, &'static str) {
        let store = AppStore::global(cx);
        let s = store.read(cx);
        match &self.request {
            DialogRequest::DeleteCategory(id) => {
                let name = s.category(*id).map(|c| c.name.clone()).unwrap_or_default();
                (
                    format!("Delete project “{name}”?"),
                    "Its channels, forums, messages and agents are removed from Malachite. Files on disk are not touched.".into(),
                    "Delete project",
                )
            }
            DialogRequest::DeleteChannel(id) => {
                let (name, forum) = s.channel(*id).map(|c| (c.name.clone(), c.kind == ChannelKind::Forum)).unwrap_or_default();
                (
                    if forum { format!("Delete forum “{name}”?") } else { format!("Delete channel “#{name}”?") },
                    "All of its messages (and posts) are deleted.".into(),
                    if forum { "Delete forum" } else { "Delete channel" },
                )
            }
            DialogRequest::StopAgent(id) => {
                let name = s.agents.get(id).map(|a| a.spec.name.clone()).unwrap_or_default();
                (format!("Stop {name}?"), "It stops working right away. Its room, branch and history are kept.".into(), "Stop agent")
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
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (title, body, action) = self.texts(cx);
        Modal::new("nav-confirm")
            .title(title)
            .width(px(420.))
            .on_close(|_, _, cx| close_dialog(cx))
            .on_confirm(cx.listener(|this, _, _, cx| this.confirm(cx)))
            .child(div().track_focus(&self.focus).child(Label::muted(SharedString::from(body))))
            .children(error_row(&self.error))
            .footer(footer(action, self.busy, true, cx, Self::confirm))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_ui_state::StoreState;

    #[test]
    fn provider_preselection() {
        let mut s = StoreState::new();
        assert_eq!(default_provider(&s, "mock"), "custom:mock");
        assert_eq!(default_provider(&s, "daemon"), "openai");
        s.set_auth(vec![
            AuthStatus { provider: ProviderId::OpenAi, state: AuthState::SignedOut },
            AuthStatus { provider: ProviderId::ClaudeCode, state: AuthState::External { detail: "claude".into() } },
        ]);
        assert_eq!(default_provider(&s, "daemon"), "claude-code");
        s.set_auth(vec![
            AuthStatus { provider: ProviderId::Xai, state: AuthState::SignedIn { account: None, expires_ms: None } },
            AuthStatus { provider: ProviderId::ClaudeCode, state: AuthState::External { detail: "claude".into() } },
        ]);
        assert_eq!(default_provider(&s, "daemon"), "xai");
    }
}
