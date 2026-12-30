//! Orchestration widget (`"orchestration"`): pick a project's agents, a task
//! chat and a delivery mode, then hand the task to the client delivery queue
//! (`AppStore::enqueue`), the same queue the chat composer and the Delivery
//! queue panel use.
//!
//! Entry point: [`register`], called from `app::register_widgets` (in
//! `crate::init`). Dock traits (340×320, tool, keywords) and the tab icon
//! (`PROCESS_TREE`) live in `app::APP_KINDS`.
//!
//! The pane header says the project and the task chat, and has "New agent" and "Open the chat". The widget is a form: who,
//! which chat, how and what.
//!
//! Saved state: `{"category": "<id>"}` pins a project ("Orchestrate agents"
//! menu row, `WidgetTargets`); without it the widget follows the current
//! project. Unsent drafts (text, recipients, mode) are kept per project while
//! the widget lives.
//!
//! Modes ([`Plan::mode`]): one recipient → `ByAgent`; several → `Parallel`
//! (each gets the task) or `Route` ("In sequence": each reply goes to the
//! next agent in the chosen order). Offline agents can be chosen: the queue
//! brings them online with the task. Validation errors from `enqueue` are
//! shown inline under the prompt.
use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui::{
    App, AppContext as _, Bounds, Context, Div, Entity, FocusHandle, Focusable as _, FontWeight, IntoElement, Pixels, Render, Role,
    SharedString, Subscription, Window, div, point, prelude::*, px,
};
use mlc_protocol::{AgentId, AgentInfo, CategoryId, Lifecycle, Room};
use mlc_ui_kit::{
    Button, ButtonSize, IconButton, InputEvent, ScrollExt as _, Select, SelectEvent, SelectOption, TabItem, Tabs, TabsVariant, TextInput, Tooltip, icons,
    panel,
};
use mlc_ui_nav::{AgentActivity, DialogRequest, agent_label_long, open_dialog};
use mlc_ui_state::{AppStore, QueueMode, QueueSnapshot, StoreEvent, StoreState, Surface, show_menu};
use mlc_ui_theme::{ActiveTheme as _, keys};
use mlc_ui_workspace::{AnyWidget, Widget, WidgetAction, WidgetControls, WidgetRegistry};
use serde_json::{Value, json};

/// Register the `orchestration` widget kind.
pub(super) fn register(cx: &mut App) {
    cx.default_global::<WidgetRegistry>()
        .register("orchestration", "Orchestration", |state, _window, cx| AnyWidget::new(cx.new(|cx| Orchestration::new(state, cx))));
}

/// A task being prepared for one project.
#[derive(Default)]
struct Plan {
    /// The conversation the task belongs to (its delivery queue).
    origin: Option<Room>,
    /// Recipients, in route order.
    targets: Vec<AgentId>,
    /// "In sequence" chosen (only matters with several recipients).
    route: bool,
    /// Prompt text while another project is shown.
    draft: String,
}

fn is_chordinator(a: &AgentInfo) -> bool {
    mlc_protocol::mention::handle(&a.spec.name) == mlc_protocol::lifecycle::CHORDINATOR
}

impl Plan {
    /// The selected room when it is one of `rooms`, else the first; at most
    /// one recipient preselected: an online, idle agent, preferring the one in
    /// the origin room (never the built-in `@chordinator`).
    fn new(s: &StoreState, category: CategoryId, rooms: &[(Room, String)]) -> Self {
        let origin = s.selected_room.filter(|r| rooms.iter().any(|(room, _)| room == r)).or_else(|| rooms.first().map(|r| r.0));
        let targets = s
            .agents_sorted(Some(category))
            .into_iter()
            .filter(|a| a.state.lifecycle() == Lifecycle::OnlineIdle && !is_chordinator(a))
            .min_by_key(|a| (Some(a.room) != origin, a.spec.name.to_lowercase()))
            .map(|a| a.id)
            .into_iter()
            .collect();
        Self { origin, targets, ..Self::default() }
    }

    fn toggle(&mut self, id: AgentId) {
        if let Some(i) = self.targets.iter().position(|&a| a == id) {
            self.targets.remove(i);
        } else {
            self.targets.push(id);
        }
    }

    /// Move a recipient earlier (`-1`) or later (`1`) in the route; never wraps.
    fn shift(&mut self, id: AgentId, offset: isize) {
        if let Some(i) = self.targets.iter().position(|&a| a == id)
            && let Some(j) = i.checked_add_signed(offset).filter(|j| *j < self.targets.len())
        {
            self.targets.swap(i, j);
        }
    }

    fn routing(&self) -> bool {
        self.route && self.targets.len() > 1
    }

    /// The project's agents, route order first, then by name.
    fn recipients<'a>(&self, state: &'a StoreState, project: CategoryId) -> Vec<&'a AgentInfo> {
        let mut agents = state.agents_sorted(Some(project));
        let order: HashMap<_, _> =
            if self.routing() { self.targets.iter().copied().enumerate().map(|(i, id)| (id, i)).collect() } else { HashMap::new() };
        agents.sort_by_cached_key(|a| (order.get(&a.id).copied().unwrap_or(usize::MAX), a.spec.name.to_lowercase()));
        agents
    }

    /// One recipient is addressed directly, never through the origin room's
    /// default agent.
    fn mode(&self) -> QueueMode {
        if self.targets.len() == 1 {
            QueueMode::ByAgent
        } else if self.routing() {
            QueueMode::Route
        } else {
            QueueMode::Parallel
        }
    }
}

struct Orchestration {
    store: Entity<AppStore>,
    /// Project from the saved state (else the widget follows the selection).
    pinned: Option<CategoryId>,
    /// Project shown.
    active: Option<CategoryId>,
    /// The project's conversations: (room, title).
    rooms: Vec<(Room, String)>,
    origin: Entity<Select>,
    prompt: Entity<TextInput>,
    plan: Plan,
    /// Plans of the other projects.
    drafts: HashMap<CategoryId, Plan>,
    /// The queue's answer to the last send (inline).
    error: Option<String>,
    /// `(meta_revision, queue_revision)` last synced.
    seen: (u64, u64),
    _subs: Vec<Subscription>,
}

impl Orchestration {
    fn new(state: Value, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let pinned = state["category"].as_str().and_then(|id| id.parse().ok());
        let origin = cx.new(|cx| Select::new(vec![], cx).field("Task chat").placeholder("Choose chat"));
        let prompt = cx.new(|cx| {
            TextInput::multi_line(cx)
                .field("Instructions for selected agents")
                .placeholder("What should the team do?")
                .rows(3, 7)
                .submit_on_enter(false)
                .clear_on_submit(false)
        });
        let subs = vec![
            // Rooms, agents and selection are navigation metadata; the queue has its own revision.
            cx.observe(&store, |this: &mut Self, store, cx| {
                let s = store.read(cx);
                let now = (s.meta_revision, s.queue_revision());
                if now != this.seen {
                    this.sync(cx);
                }
            }),
            cx.subscribe(&origin, |this, _, event: &SelectEvent, cx| {
                let SelectEvent::Changed(i, _) = event;
                this.plan.origin = this.rooms.get(*i).map(|room| room.0);
                this.error = None;
                cx.notify();
            }),
            // Cmd+Enter submits (Enter adds a line).
            cx.subscribe(&prompt, |this, _, event: &InputEvent, cx| match event {
                InputEvent::Submit(_) => this.send(cx),
                InputEvent::Changed => {
                    if this.error.take().is_some() {
                        cx.notify();
                    }
                }
            }),
        ];
        let mut this = Self {
            store,
            pinned,
            active: None,
            origin,
            prompt,
            rooms: vec![],
            plan: Plan::default(),
            drafts: HashMap::new(),
            error: None,
            seen: (u64::MAX, u64::MAX),
            _subs: subs,
        };
        this.sync(cx);
        this
    }

    /// Follow the project, its rooms and agents.
    fn sync(&mut self, cx: &mut Context<Self>) {
        let s = self.store.read(cx);
        self.seen = (s.meta_revision, s.queue_revision());
        // An unavailable pinned project must never redirect a draft to another project.
        let category = self.pinned.or_else(|| mlc_ui_chat::effective_category(s, None)).filter(|id| s.category(*id).is_some());
        let rooms: Vec<_> = category.into_iter().flat_map(|id| s.rooms_of(id)).map(|r| (r, s.room_title(r))).collect();
        let changed = self.active != category;
        if changed {
            if let Some(previous) = self.active {
                self.plan.draft = self.prompt.read(cx).text().to_owned();
                self.drafts.insert(previous, std::mem::take(&mut self.plan));
            }
            self.active = category;
            self.error = None;
        }
        if let Some(id) = category {
            if changed || (self.rooms.is_empty() && self.plan.origin.is_none() && !rooms.is_empty()) {
                self.plan = self.drafts.remove(&id).unwrap_or_else(|| Plan::new(s, id, &rooms));
            }
            self.plan.targets.retain(|target| s.agents.get(target).is_some_and(|a| a.category == id));
        }
        if changed {
            let text = std::mem::take(&mut self.plan.draft);
            self.prompt.update(cx, |input, cx| {
                input.clear(cx);
                input.set_text(text, cx);
            });
        }
        // Agent updates must not close the dropdown while a room is being chosen.
        if changed || self.rooms != rooms {
            self.rooms = rooms;
            let selected = self.rooms.iter().position(|r| Some(r.0) == self.plan.origin);
            self.plan.origin = selected.map(|i| self.rooms[i].0);
            let options = self.rooms.iter().enumerate().map(|(i, (_, label))| SelectOption::new(i.to_string(), label.clone())).collect();
            self.origin.update(cx, |picker, cx| {
                picker.set_options(options, cx);
                picker.set_selected(selected, cx);
            });
        }
        cx.notify();
    }

    /// Queue the task; the queue's validation error (if any) shows inline.
    fn send(&mut self, cx: &mut Context<Self>) {
        let Some(room) = self.plan.origin else {
            self.error = Some("Choose a chat for this task.".into());
            cx.notify();
            return;
        };
        let prompt = self.prompt.read(cx).text().trim().to_owned();
        let (mode, targets) = (self.plan.mode(), self.plan.targets.clone());
        match self.store.update(cx, |s, cx| s.enqueue(room, prompt, vec![], mode, targets, cx)) {
            Ok(()) => {
                self.prompt.update(cx, |input, cx| input.clear(cx));
                self.error = None;
            }
            Err(message) => self.error = Some(message),
        }
        cx.notify();
    }

    fn open(&self, room: Room, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            if s.selected_room == Some(room) {
                cx.emit(StoreEvent::SelectionChanged(Some(room)));
            } else {
                s.select_room(Some(room), cx);
            }
        });
    }

    fn agent_row(&self, a: &AgentInfo, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let id = a.id;
        let room = a.room;
        let name = &a.spec.name;
        let pos = self.plan.targets.iter().position(|&i| i == id);
        let selected = pos.is_some();
        let (activity, status) = row_status(a);
        let tint = match activity {
            AgentActivity::Waiting => c.warning,
            AgentActivity::Error => c.danger,
            AgentActivity::Busy => c.accent,
            AgentActivity::Stopped => c.text_faint,
            AgentActivity::Idle => c.text_muted,
        };
        let title = self.store.read(cx).room_title(room);
        let info = if activity == AgentActivity::Idle { title.clone() } else { format!("{status} · {title}") };
        let tip = if a.state.lifecycle() == Lifecycle::Offline {
            format!("{name} · {status} · {title} · Brought online with the task")
        } else {
            format!("{name} · {status} · {title}")
        };
        let key = |action: &str| SharedString::from(format!("route-{action}-{id}"));
        let (hover, accent) = (c.hover, c.focus);
        // The toggle's bounds (this frame's): Shift+F10 opens the agent menu under it.
        let anchor: Rc<Cell<Option<Bounds<Pixels>>>> = Rc::default();
        let group = key("row");
        row()
            .group(group.clone())
            .py(px(2.))
            .on_children_prepainted({
                let anchor = anchor.clone();
                move |bounds, _, _| anchor.set(bounds.first().copied())
            })
            .child(
                row()
                    .id(key("toggle"))
                    .debug_selector(move || format!("route-toggle-{id}"))
                    .role(Role::CheckBox)
                    .aria_label(tip.clone())
                    .aria_toggled(selected.into())
                    .flex_1()
                    .min_w_0()
                    .gap(px(10.))
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(t.metrics.radius)
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .when(selected, |d| d.bg(c.accent_subtle))
                    .tooltip(Tooltip::text(tip))
                    .focusable()
                    .tab_stop(true)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .focus_visible(move |s| s.border_1().border_color(accent))
                    .on_mouse_down(gpui::MouseButton::Right, move |ev, w, cx| {
                        cx.stop_propagation();
                        show_menu(Surface::Agent(id), ev.position, w, cx);
                    })
                    .on_key_down(cx.listener(move |this, ev: &gpui::KeyDownEvent, w, cx| {
                        let m = ev.keystroke.modifiers;
                        if let (true, false, "up" | "down") = (m.alt, m.shift || m.control || m.platform, ev.keystroke.key.as_str())
                            && this.plan.routing()
                        {
                            cx.stop_propagation();
                            this.plan.shift(id, if ev.keystroke.key == "up" { -1 } else { 1 });
                            cx.notify();
                        } else if super::chrome::context_key(ev) {
                            cx.stop_propagation();
                            // Under the focused row (like the nav lists), not at the pointer.
                            let position = anchor.get().map_or_else(|| w.viewport_size().center(), |row| point(row.left() + px(28.), row.bottom()));
                            show_menu(Surface::Agent(id), position, w, cx);
                        }
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.plan.toggle(id);
                        this.error = None;
                        cx.notify();
                    }))
                    .child(mlc_ui_kit::Avatar::new(name.clone()).size(px(36.)).status(Some(activity.dot())))
                    .child(
                        column()
                            .flex_1()
                            .gap(px(3.))
                            .child(div().truncate().font_weight(FontWeight::SEMIBOLD).child(match pos.filter(|_| self.plan.routing()) {
                                Some(i) => format!("{}. {name}", i + 1),
                                None => name.to_string(),
                            }))
                            .child(div().truncate().text_size(t.metrics.text_sm).text_color(tint).child(info)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .font_family(icons::FONT)
                            .text_size(px(19.))
                            .text_color(if selected { c.text } else { c.text_faint })
                            .child(if selected { icons::CHECK_BOX } else { icons::BOX }),
                    ),
            )
            .when_some(pos.filter(|_| self.plan.routing()), |el, index| {
                el.child(panel::row_actions(group, false).children(
                    [(-1, icons::UP, "earlier", "alt-up", index == 0), (1, icons::DOWN, "later", "alt-down", index + 1 == self.plan.targets.len())].map(
                        |(delta, glyph, direction, keys, edge)| {
                            IconButton::new(key(direction), glyph)
                                .size(ButtonSize::Sm)
                                .disabled(edge)
                                .tooltip(format!("Move {name} {direction} · {}", keys::label(keys)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.plan.shift(id, delta);
                                    cx.notify();
                                }))
                        },
                    ),
                ))
            })
            // Asking, failed or on hold: its chat says what it needs (an approval, an error, Resume now).
            .when(matches!(activity, AgentActivity::Waiting | AgentActivity::Error), |d| {
                d.child(
                    div().debug_selector(move || format!("route-chat-{id}")).child(
                        IconButton::new(key("chat"), icons::CHAT)
                            .size(ButtonSize::Sm)
                            .tooltip(format!("Review {name} in {title}"))
                            .on_click(cx.listener(move |this, _, _, cx| this.open(room, cx))),
                    ),
                )
            })
    }

    /// The task chat's queue: state, the first jobs and recent replies.
    fn queue(&self, room: Room, queue: &QueueSnapshot, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let s = self.store.read(cx);
        let paused = queue.paused;
        let name = |id: &AgentId| s.agents.get(id).map(|a| a.spec.name.as_str()).unwrap_or("Agent");
        let running = queue.jobs.iter().filter(|j| j.running).count();
        let waiting = queue.jobs.len() - running;
        column()
            .flex_none()
            .gap(px(6.))
            .child(
                row()
                    .child(div().flex_1().truncate().font_weight(FontWeight::MEDIUM).child(if paused {
                        "Queue paused".to_owned()
                    } else if queue.jobs.is_empty() {
                        "Recent replies".to_owned()
                    } else {
                        format!("{running} running · {waiting} queued")
                    }))
                    .when(paused || !queue.jobs.is_empty(), |d| {
                        d.child(
                            IconButton::new("pause-origin", if paused { icons::PLAY } else { icons::PAUSE })
                                .size(ButtonSize::Sm)
                                .tooltip(if paused { "Resume this chat queue" } else { "Pause new deliveries from this chat" })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.store.update(cx, |s, cx| s.pause_queue(room, !paused, cx));
                                })),
                        )
                    }),
            )
            .children(queue.jobs.iter().take(4).map(|job| {
                let path = job.targets.iter().map(name).collect::<Vec<_>>().join(" → ");
                let path = if path.is_empty() { s.room_title(room) } else { path };
                row()
                    .text_size(t.metrics.text_sm)
                    .child(div().flex_none().text_color(if job.running { c.accent } else { c.text_muted }).child(if job.running {
                        "Running"
                    } else {
                        "Queued"
                    }))
                    .child(
                        div()
                            .id(SharedString::from(format!("route-job-{}", job.id.0)))
                            .flex_1()
                            .truncate()
                            .tooltip(Tooltip::text(format!("{path} · {}", job.text)))
                            .child(path),
                    )
            }))
            .when(queue.jobs.len() > 4, |d| {
                d.child(div().text_color(c.text_muted).text_size(t.metrics.text_xs).child(format!("{} more in Delivery queue", queue.jobs.len() - 4)))
            })
            .children(queue.recent.iter().take(3).enumerate().map(|(i, reply)| {
                let dest = reply.room;
                let agent = name(&reply.agent);
                row()
                    .text_size(t.metrics.text_sm)
                    .child(div().text_color(if reply.failed { c.danger } else { c.accent }).child(if reply.failed { "Failed" } else { "Replied" }))
                    .child(div().flex_1().truncate().child(format!("{agent}  ·  {}", s.room_title(dest))))
                    .child(
                        IconButton::new(("route-result", i), icons::EXTERNAL)
                            .size(ButtonSize::Sm)
                            .tooltip(format!("Open reply from {agent}"))
                            .on_click(cx.listener(move |this, _, _, cx| this.open(dest, cx))),
                    )
            }))
    }
}

fn row() -> Div {
    div().flex().items_center().flex_none().min_w_0().gap(px(6.))
}

fn column() -> Div {
    div().flex().flex_col().min_w_0()
}

impl Widget for Orchestration {
    fn kind(&self) -> SharedString {
        "orchestration".into()
    }
    fn title(&self, cx: &App) -> SharedString {
        self.pinned
            .and_then(|id| self.store.read(cx).category(id))
            .map(|cat| format!("Orchestration · {}", cat.name).into())
            .unwrap_or_else(|| "Orchestration".into())
    }
    fn icon(&self, _: &App) -> Option<SharedString> {
        Some(icons::PROCESS_TREE.into())
    }
    fn save_state(&self, _: &App) -> Value {
        self.pinned.map(|id| json!({"category": id.to_string()})).unwrap_or(Value::Null)
    }
    fn focus_handle(&self, cx: &App) -> Option<FocusHandle> {
        let id = self.active?;
        let prompt = self.prompt.read(cx);
        let available = self.store.read(cx).agents.values().any(|a| a.category == id);
        (available || !prompt.text().is_empty()).then(|| prompt.focus_handle(cx))
    }
    fn controls(this: &Entity<Self>, cx: &App) -> WidgetControls {
        let me = this.read(cx);
        let s = me.store.read(cx);
        let Some(project) = me.active.and_then(|id| s.category(id)) else { return WidgetControls::default() };
        let id = project.id;
        let chat = me.plan.origin.map(|room| s.room_title(room));
        let project = me.pinned.is_none().then(|| project.name.clone());
        let context = project.into_iter().chain(chat.clone()).collect::<Vec<_>>().join(" · ");
        let mut actions = vec![
            WidgetAction::new("route-add", icons::PLUS, "New agent", move |_, cx| {
                open_dialog(DialogRequest::SpawnAgent { category: Some(id), forum: None }, cx)
            })
            .keys(keys::label("secondary-n")),
        ];
        if let (Some(room), Some(chat)) = (me.plan.origin.filter(|room| Some(*room) != s.selected_room), chat) {
            actions.push(WidgetAction::new("route-origin", icons::EXTERNAL, format!("Open {chat}"), WidgetControls::on(this, move |this, _, cx| this.open(room, cx))));
        }
        WidgetControls { context: (!context.is_empty()).then(|| context.into()), actions, menu: Vec::new() }
    }
}

impl Render for Orchestration {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let s = self.store.read(cx);
        let root = mlc_ui_kit::panel::body(cx).scroll_y("orchestration").role(Role::Group).aria_label("Agent orchestration");
        let Some(project) = self.active.and_then(|id| s.category(id)) else {
            return root.child(if self.pinned.is_some() {
                panel::empty(icons::PROCESS_TREE, "This project is not here", "It was removed, or its Malachite is not connected. Close this view, or choose another project.", cx)
            } else {
                panel::empty(icons::PROCESS_TREE, "No project yet", "Here you give one task to several agents of a project.", cx).child(
                    Button::primary("route-project", "Add a project")
                        .size(ButtonSize::Sm)
                        .icon(icons::PLUS)
                        .on_click(|_, _, cx| open_dialog(DialogRequest::NewCategory, cx)),
                )
            });
        };
        let id = project.id;
        let agents = self.plan.recipients(s, id);
        let count = self.plan.targets.len();
        let route = self.plan.routing();
        let origin = self.plan.origin;
        let queue = origin.map(|r| s.queue(r)).unwrap_or_default();
        let caption = |label: String| div().flex_none().text_size(t.metrics.text_sm).text_color(c.text_muted).child(label);
        let room_picker = self.rooms.len() > 1 || (origin.is_none() && !self.rooms.is_empty());
        let show_prompt = !agents.is_empty() || !self.prompt.read(cx).text().is_empty();
        let send_label = if queue.paused {
            "Add to queue".to_owned()
        } else if count <= 1 {
            "Send".to_owned()
        } else if route {
            "Start route".to_owned()
        } else {
            format!("Send to {count}")
        };
        root.when(agents.is_empty(), |d| {
            d.child(
                panel::empty(icons::AGENT, "No agents in this project", "Here you give one task to several agents, all at once or one after the other.", cx).child(
                    Button::primary("route-first-agent", "New agent")
                        .size(ButtonSize::Sm)
                        .icon(icons::PLUS)
                        .on_click(move |_, _, cx| open_dialog(DialogRequest::SpawnAgent { category: Some(id), forum: None }, cx)),
                ),
            )
        })
            .when(!agents.is_empty(), |d| {
                d.child(
                    column()
                        .flex_none()
                        // The rows' text and hover stand 10 px in: out here they line up with the rest.
                        .mx(px(-10.))
                        .when(count == 0, |d| d.child(caption("Choose who gets the task.".into()).px(px(10.)).pb(px(4.))))
                        .children(agents.into_iter().map(|a| self.agent_row(a, cx))),
                )
            })
            .when(count > 1, |d| {
                d.child(
                    Tabs::new("delivery-mode")
                        .label("Delivery mode")
                        .variant(TabsVariant::Segmented)
                        .item(TabItem::new("Parallel"))
                        .item(TabItem::new("In sequence"))
                        .full_width()
                        .selected(route as usize)
                        .on_select(cx.listener(|this, index: &usize, _, cx| {
                            this.plan.route = *index == 1;
                            cx.notify();
                        })),
                )
            })
            .when(show_prompt, |d| {
                d.child(
                    column()
                        .flex_none()
                        .gap(px(10.))
                        .when(room_picker, |d| {
                            d.child(
                                row()
                                    .gap(px(10.))
                                    .debug_selector(|| "route-room".into())
                                    .child(caption("Task chat".into()))
                                    .child(div().flex_1().min_w_0().child(self.origin.clone())),
                            )
                        })
                        .child(self.prompt.clone())
                        .when_some(self.error.clone(), |d, error| {
                            d.child(div().id("route-error").role(Role::Alert).text_color(c.danger).text_size(t.metrics.text_sm).child(mlc_ui_kit::select::words("text", error)))
                        })
                        .child(
                            row().justify_between().child(caption(keys::label("secondary-enter"))).child(
                                div().debug_selector(|| "dispatch-plan".into()).child(
                                    Button::primary("dispatch-plan", send_label)
                                        .icon(icons::SEND)
                                        .tooltip(if route {
                                            "Pass each reply to the next agent"
                                        } else if count > 1 {
                                            "Send this task to each selected agent"
                                        } else {
                                            "Send this task"
                                        })
                                        .disabled(origin.is_none())
                                        .on_click(cx.listener(|this, _, _, cx| this.send(cx))),
                                ),
                            ),
                        ),
                )
            })
            .when_some(origin.filter(|_| queue.paused || !queue.jobs.is_empty() || !queue.recent.is_empty()), |d, room| {
                d.child(self.queue(room, &queue, cx))
            })
    }
}

/// An agent's activity and what its row says it does. An agent on hold waits (for a limit's reset, the owner or a
/// raised cap): never Idle, Failed or Stopped.
fn row_status(a: &AgentInfo) -> (AgentActivity, String) { (AgentActivity::of_agent(a), agent_label_long(a)) }

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tools::testing::mock_store;
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use mlc_protocol::ProviderId;
    use mlc_protocol::usage::{HoldReason, SUBSCRIPTION, UsageHold};

    fn click(vcx: &mut VisualTestContext, selector: String) {
        vcx.run_until_parked();
        let bounds = vcx.debug_bounds(Box::leak(selector.clone().into_boxed_str())).unwrap_or_else(|| panic!("{selector} not rendered"));
        vcx.simulate_click(bounds.center(), Modifiers::none());
        vcx.run_until_parked();
    }

    /// A route and a parallel task land in the origin chat's queue, in order;
    /// an empty prompt is refused inline.
    #[gpui::test]
    fn orchestration_enqueues_a_route_on_the_mock(cx: &mut TestAppContext) {
        let (store, _mock) = mock_store(cx);
        let (category, atlas, quill, bolt) = store.read_with(cx, |s, _| {
            let find = |name: &str| s.agents.values().find(|a| a.spec.name == name).unwrap();
            let atlas = find("Atlas");
            (atlas.category, atlas.room, find("Quill").id, find("Bolt").id)
        });
        // The task chat is Atlas's; pause its queue so nothing is dispatched.
        store.update(cx, |s, cx| {
            s.select_room(Some(atlas), cx);
            s.pause_queue(atlas, true, cx);
        });
        cx.run_until_parked();
        let pinned = json!({"category": category.to_string()});
        let (widget, vcx) = cx.add_window_view(|_, cx| Orchestration::new(pinned, cx));
        vcx.run_until_parked();

        let (origin, preselected) = widget.read_with(vcx, |w, _| (w.plan.origin, w.plan.targets.clone()));
        assert_eq!(origin, Some(atlas));
        let atlas_id = store.read_with(vcx, |s, _| s.agent_in_room(atlas).unwrap().id);
        assert_eq!(preselected, [atlas_id], "the origin room's idle agent is preselected");
        assert_eq!(widget.read_with(vcx, |w, cx| w.save_state(cx)), json!({"category": category.to_string()}));

        // Empty prompt: the queue's error shows inline, nothing is queued.
        click(vcx, "dispatch-plan".into());
        assert_eq!(widget.read_with(vcx, |w, _| w.error.clone()).as_deref(), Some("Enter a message before adding it to the queue."));
        assert!(store.read_with(vcx, |s, _| s.queue(atlas).jobs.is_empty()));

        // Atlas then Quill, in sequence.
        click(vcx, format!("route-toggle-{quill}"));
        widget.update(vcx, |w, cx| {
            w.plan.route = true;
            w.prompt.update(cx, |p, cx| p.set_text("Review the parser", cx));
        });
        assert!(widget.read_with(vcx, |w, _| w.error.is_none()), "typing clears the error");
        click(vcx, "dispatch-plan".into());
        assert!(widget.read_with(vcx, |w, cx| w.error.is_none() && w.prompt.read(cx).text().is_empty()));

        // The same two in parallel.
        widget.update(vcx, |w, cx| {
            w.plan.route = false;
            w.prompt.update(cx, |p, cx| p.set_text("Compare", cx));
            w.send(cx);
        });
        vcx.run_until_parked();
        let queue = store.read_with(vcx, |s, _| s.queue(atlas));
        assert!(queue.paused);
        let jobs: Vec<_> = queue.jobs.iter().map(|j| (j.text.as_str(), j.mode, j.targets.clone())).collect();
        assert_eq!(
            jobs,
            [
                ("Review the parser", QueueMode::Route, vec![atlas_id, quill]),
                ("Compare", QueueMode::Parallel, vec![atlas_id]),
                ("Compare", QueueMode::Parallel, vec![quill]),
            ]
        );
        assert!(queue.jobs.iter().all(|j| !j.targets.contains(&bolt)));

        // An agent of another project is refused inline.
        let other = store.read_with(vcx, |s, _| s.agents.values().find(|a| a.category != category).map(|a| a.id));
        if let Some(other) = other {
            widget.update(vcx, |w, cx| {
                w.plan.targets = vec![other];
                w.prompt.update(cx, |p, cx| p.set_text("Elsewhere", cx));
            });
            vcx.run_until_parked();
            widget.update(vcx, |w, cx| w.send(cx));
            assert_eq!(widget.read_with(vcx, |w, _| w.error.clone()).as_deref(), Some("Choose agents from this project."));
        }
    }

    /// What was in the bar is in the header, which says the project and the task chat; the chat is chosen in the form.
    #[gpui::test]
    fn the_header_has_every_control(cx: &mut TestAppContext) {
        let (store, _mock) = mock_store(cx);
        let atlas = store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == "Atlas").unwrap().room);
        store.update(cx, |s, cx| s.select_room(Some(atlas), cx));
        cx.run_until_parked();
        let (widget, vcx) = cx.add_window_view(|_, cx| Orchestration::new(json!({}), cx));
        vcx.run_until_parked();
        let controls = vcx.update(|_, cx| Orchestration::controls(&widget, cx));
        assert_eq!(controls.problems(), Vec::<String>::new());
        let title = store.read_with(vcx, |s, _| s.room_title(atlas));
        assert_eq!(controls.context, Some(format!("malachite · {title}").into()));
        assert!(controls.run("route-add").is_some() && controls.run("route-origin").is_none(), "its chat is the one that is open");
        assert!(vcx.debug_bounds("route-room").is_some());
        // Another chat is open: this one is a click away.
        let other = store.read_with(vcx, |s, _| s.rooms_of(s.agent_in_room(atlas).unwrap().category).into_iter().find(|r| *r != atlas).unwrap());
        let origin = widget.read_with(vcx, |w, _| w.plan.origin);
        store.update(vcx, |s, cx| s.select_room(Some(other), cx));
        vcx.run_until_parked();
        assert_eq!(widget.read_with(vcx, |w, _| w.plan.origin), origin);
        let open = vcx.update(|_, cx| Orchestration::controls(&widget, cx)).run("route-origin").expect("a way to the chat");
        vcx.update(|window, cx| open(window, cx));
        assert_eq!(store.read_with(vcx, |s, _| s.selected_room), Some(atlas));
    }

    /// An agent on hold says what it waits for, with the Waiting dot, and offers its chat (where Resume now is).
    #[gpui::test]
    fn a_held_agent_waits_in_its_row(cx: &mut TestAppContext) {
        let (store, mock) = mock_store(cx);
        let quill = store.read_with(cx, |s, _| s.agents.values().find(|a| a.spec.name == "Quill").unwrap().clone());
        assert_eq!(row_status(&quill).0, AgentActivity::Idle);
        let mut hold = UsageHold::new(ProviderId::ClaudeCode, SUBSCRIPTION, HoldReason::LimitReached, 1);
        hold.until_ms = Some(u64::MAX / 2);
        mock.set_hold(quill.id, Some(hold));
        cx.run_until_parked();
        let held = store.read_with(cx, |s, _| s.agents[&quill.id].clone());
        assert_eq!(row_status(&held), (AgentActivity::Waiting, "Waiting for its usage limit to reset".to_string()));
        let pinned = json!({"category": quill.category.to_string()});
        let (_widget, vcx) = cx.add_window_view(|_, cx| Orchestration::new(pinned, cx));
        vcx.run_until_parked();
        assert!(vcx.debug_bounds(Box::leak(format!("route-chat-{}", quill.id).into_boxed_str())).is_some(), "its chat is one click away");
    }

    #[test]
    fn selection_preserves_order_and_never_wraps() {
        let [a, b, c] = [AgentId::new(), AgentId::new(), AgentId::new()];
        let mut plan = Plan::default();
        for id in [a, b, c] {
            plan.toggle(id);
        }
        plan.shift(a, -1);
        plan.shift(c, 1);
        assert_eq!(plan.targets, [a, b, c]);
        plan.shift(c, -1);
        assert_eq!(plan.targets, [a, c, b]);
        plan.toggle(c);
        plan.toggle(c);
        assert_eq!(plan.targets, [a, b, c]);
    }

    #[test]
    fn a_single_recipient_never_uses_the_origin_rooms_default_agent() {
        let mut plan = Plan::default();
        plan.toggle(AgentId::new());
        assert_eq!(plan.mode(), QueueMode::ByAgent);
        plan.toggle(AgentId::new());
        assert_eq!(plan.mode(), QueueMode::Parallel);
        plan.route = true;
        assert_eq!(plan.mode(), QueueMode::Route);
        assert!(plan.routing());
        plan.targets.pop();
        assert!(!plan.routing());
        assert_eq!(plan.mode(), QueueMode::ByAgent);
    }
}
