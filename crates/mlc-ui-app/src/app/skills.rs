//! The Skills panel (`"skills"`): one agent's shelf. **Owner: package U3** (docs/specs/skills.md section 15.2).
//!
//! Entry point: [`register`] (from `app::register_widgets`). Dock traits and the tab icon live in `app::APP_KINDS`.
//!
//! * Saved state: `{"agent": "<id>", "view": "grid"}`. Without `agent` the panel follows the selected room's agent
//!   (so one panel beside the chat always shows the agent you talk to); the launcher lists every agent as a target
//!   and the agent's context menu opens a panel pinned to it.
//! * Pane header: how many skills there are and how many wait for you, **Add skill**, and in the menu the four views
//!   (Shelf, List, Grid, Cards) and **New agent without skills**. **Add skill** opens the install box (a git URL,
//!   `owner/repo` or a folder of the working copy, with **Load after install**), with progress and the daemon's
//!   refusal in place.
//! * Body: one card per skill (name, state chip, risk badge with the findings count, description, hash, origin,
//!   command count, the one thing its state asks for: **Load**, **Override...** or **Review**, and for a loaded skill its
//!   `/skill:command`s as copy chips; all its actions are in its right-click menu). A click opens the detail (SKILL.md, scan, grants,
//!   files, the agent's plan, history) in place; there a held skill is approved or rejected with the whole bundle in
//!   view. A blocked skill is overridden only by typing its exact name.
//! * Everything state-related is the store's (`mlc_ui_state::skills`): this view only draws it and sends requests. It
//!   re-renders when the shelf revision or the navigation metadata moved, never on message deltas.
//! * Loading is permanent: the copy says so wherever a load can start, and **New agent without skills** is the only
//!   way back (it copies the agent, not the shelf).

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;

use gpui::{
    Focusable as _, AnyElement, App, AppContext as _, ClipboardItem, Context, Div, Entity, FocusHandle, FontWeight, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, Pixels, Point, Render, SharedString, Subscription, Task, Window, div, prelude::*, px,
};
use mlc_protocol::{AgentId, DecisionAnswer, SkillDetail, SkillEntry, SkillFinding, SkillGrants, SkillOrigin, SkillRisk, SkillState};
use mlc_ui_kit::shelf::{Finding, Shelf, ShelfEvent, ShelfRisk, ShelfState, SkillView};
use mlc_ui_kit::{
    Button, ButtonSize, ButtonVariant, Chip, InputEvent, ItemCollection, ItemView, Menu, Risk, RiskBadge, ScrollExt as _, Spinner, Switch, TextInput,
    icons, items, panel,
};
use mlc_ui_state::{AppStore, ChipTone, SkillActions, SkillChip, SourceHint, override_enabled, source_hint};
use mlc_ui_theme::ActiveTheme as _;
use mlc_ui_workspace::{AnyWidget, MenuChoice, MenuGroup, Widget, WidgetAction, WidgetControls, WidgetRegistry};
use serde_json::{Value, json};

pub(super) const KIND: &str = "skills";
/// Phosphor `book-open` (it is in the embedded font: the channel icon table uses it).
pub(super) const ICON: &str = "\u{e0e6}";

const LOADING_IS_PERMANENT: &str = "Loading is permanent for this agent. To remove a skill later you create a new agent.";
const EMPTY: &str = "A skill teaches the agent something new: a folder with a SKILL.md. It is scanned first, the agent says how it will use it, and you approve it.";

/// Register the `skills` widget kind.
pub(super) fn register(cx: &mut App) {
    cx.default_global::<WidgetRegistry>().register(KIND, "Skills", |state, window, cx| AnyWidget::new(cx.new(|cx| SkillsPanel::new(state, window, cx))));
}

// ───────────────────────────── pure view-model ─────────────────────────────

fn kit_risk(r: SkillRisk) -> Risk {
    match r {
        SkillRisk::Harmless => Risk::Harmless,
        SkillRisk::Caution => Risk::Caution,
        SkillRisk::Harmful => Risk::Harmful,
    }
}

/// What a skill asked for (or was given), one line per item.
pub(super) fn grant_lines(g: &SkillGrants) -> Vec<String> {
    let mut v = Vec::new();
    if g.network {
        v.push("Network access for its scripts".to_string());
    }
    v.extend(g.tools.iter().map(|t| format!("Use {t} without asking")));
    v.extend(g.paths.iter().map(|p| format!("Write to {p}")));
    v
}

/// Where the skill came from, as text.
pub(super) fn origin_text(o: &SkillOrigin) -> String {
    let rev = o.rev.as_deref().map(|r| format!(" @ {r}")).unwrap_or_default();
    match (&o.url, &o.path) {
        (Some(url), _) => {
            let url = url.trim_start_matches("https://");
            if o.subdir.is_empty() { format!("{url}{rev}") } else { format!("{url}{rev} / {}", o.subdir) }
        }
        (None, Some(p)) if p.starts_with('/') => format!("from the folder {p}"),
        (None, Some(p)) => format!("from the working copy: {p}"),
        (None, None) => "unknown source".into(),
    }
}

pub(super) fn human_bytes(n: u64) -> String {
    match n {
        0..=1023 => format!("{n} B"),
        1024..=1_048_575 => format!("{:.1} KiB", n as f64 / 1024.),
        _ => format!("{:.1} MiB", n as f64 / 1_048_576.),
    }
}

/// The agent a panel shows: the pinned one when it still exists, else the agent of the selected room.
pub(super) fn resolve_agent(s: &mlc_ui_state::StoreState, pinned: Option<AgentId>) -> Option<AgentId> {
    match pinned {
        Some(id) => s.agents.contains_key(&id).then_some(id),
        None => s.selected_room.and_then(|room| s.agent_in_room(room)).map(|a| a.id),
    }
}

/// The skeuomorphic shelf's view of an entry (`detail` supplies the findings once it was fetched).
pub(super) fn shelf_view_of(e: &SkillEntry, detail: Option<&SkillDetail>) -> SkillView {
    let risk = |r: SkillRisk| match r {
        SkillRisk::Harmless => ShelfRisk::Harmless,
        SkillRisk::Caution => ShelfRisk::Caution,
        SkillRisk::Harmful => ShelfRisk::Harmful,
    };
    let mut findings: Vec<Finding> = detail.map(|d| d.scan.findings.iter().map(|f| Finding { severity: risk(f.risk), text: f.why.clone().into() }).collect()).unwrap_or_default();
    if findings.is_empty() && e.findings > 0 {
        findings.push(Finding { severity: risk(e.risk), text: format!("{} finding(s) in the scan. Open the list view to read them.", e.findings).into() });
    }
    if e.tampered {
        findings.insert(0, Finding { severity: ShelfRisk::Harmful, text: "The files on disk no longer match what was loaded.".into() });
    }
    if let Some(why) = e.reason.clone().filter(|_| matches!(e.state, SkillState::Blocked | SkillState::Denied)) {
        findings.insert(0, Finding { severity: risk(e.risk), text: why.into() });
    }
    SkillView {
        id: e.name.clone().into(),
        name: e.name.clone().into(),
        description: e.description.clone().into(),
        state: match e.state {
            SkillState::Installed => ShelfState::Installed,
            SkillState::Scanned => ShelfState::Scanned,
            SkillState::Proposed => ShelfState::Proposed,
            SkillState::Held => ShelfState::Held,
            SkillState::Loaded => ShelfState::Loaded,
            SkillState::Denied => ShelfState::Denied,
            SkillState::Blocked => ShelfState::Blocked,
        },
        risk: risk(e.risk),
        source: origin_text(&e.origin).into(),
        commands: e.commands.iter().map(|c| format!("/{}:{}", e.name, c.name).into()).collect(),
        findings,
    }
}

/// The text a Folder tab hands the daemon: always a path, never read as `owner/repo`.
pub(super) fn folder_source(text: &str) -> String {
    let t = text.trim();
    if t.starts_with("./") || t.starts_with('/') || t.starts_with("~/") || t.starts_with("../") || t == "." { t.to_string() } else { format!("./{t}") }
}

fn tone_color(tone: ChipTone, cx: &App) -> Option<gpui::Hsla> {
    let c = &cx.theme().colors;
    match tone {
        ChipTone::Neutral => None,
        ChipTone::Good => Some(c.success),
        ChipTone::Warn => Some(c.warning),
        ChipTone::Bad => Some(c.danger),
        ChipTone::Info => Some(c.info),
    }
}

// ───────────────────────────────── the widget ────────────────────────────────

/// A question the owner must answer in place before something happens.
enum Confirm {
    /// Typed override of a block.
    Override { skill: String, input: Entity<TextInput> },
    /// A copy of the agent without the shelf.
    Fresh,
}

struct Notice {
    text: String,
    error: bool,
}

pub(super) struct SkillsPanel {
    store: Entity<AppStore>,
    pinned: Option<AgentId>,
    view: ItemView,
    /// Draw the shelf as a bookcase (the default) instead of the List / Grid / Cards.
    shelf_mode: bool,
    shelf: Entity<Shelf>,
    /// The install box is open (the bookcase has a drawer of its own for it).
    adding: bool,
    /// The right-click menu of a skill: where, and which one.
    menu: Option<(Point<Pixels>, String)>,
    /// What the shelf was last given (it only re-lays-out when this changes).
    pushed: Vec<(SkillEntry, usize)>,
    /// Skill whose detail is open.
    detail: Option<String>,
    show_all_findings: bool,
    show_all_files: bool,
    show_full_body: bool,
    source: Entity<TextInput>,
    load_after: bool,
    confirm: Option<Confirm>,
    notice: Option<Notice>,
    /// Keys of requests in flight (`load:name`, `remove:name`, `approve`, `fresh`, ...).
    busy: HashSet<String>,
    /// The agent whose shelf was last asked for.
    fetched: Option<AgentId>,
    cursor: usize,
    width: Rc<Cell<f32>>,
    focus: FocusHandle,
    scroll: gpui::ScrollHandle,
    /// `(meta_revision, skills.revision)` last rendered.
    seen: (u64, u64),
    _subs: Vec<Subscription>,
}

impl Widget for SkillsPanel {
    fn kind(&self) -> SharedString { KIND.into() }
    fn title(&self, cx: &App) -> SharedString {
        let s = self.store.read(cx);
        match resolve_agent(s, self.pinned).and_then(|id| s.agents.get(&id)) {
            Some(a) => format!("Skills · {}", a.spec.name).into(),
            None => "Skills".into(),
        }
    }
    fn icon(&self, _: &App) -> Option<SharedString> { Some(ICON.into()) }
    fn save_state(&self, _: &App) -> Value {
        let mut state = match self.pinned {
            Some(id) => json!({ "agent": id.to_string() }),
            None => json!({}),
        };
        self.view.save_into(&mut state);
        if !self.shelf_mode {
            state["shelf"] = json!(false);
        }
        state
    }
    fn focus_handle(&self, _: &App) -> Option<FocusHandle> { Some(self.focus.clone()) }
    fn controls(this: &Entity<Self>, cx: &App) -> WidgetControls {
        let me = this.read(cx);
        let s = me.store.read(cx);
        let Some(agent) = me.agent(cx).filter(|a| s.skills_available() && s.agents.contains_key(a)) else { return WidgetControls::default() };
        let summary = s.shelf_summary(agent);
        let waiting = s.pending_decisions_of(agent).len();
        let context: Vec<String> = summary
            .chip()
            .into_iter()
            .chain((summary.loaded > 0).then(|| format!("{} loaded", summary.loaded)))
            .chain((waiting > 0).then(|| format!("{waiting} waiting for you")))
            .collect();
        let view = |id: &'static str, label: &'static str, on: bool, pick: Option<ItemView>| {
            MenuChoice::choose(id, label, on, WidgetControls::on(this, move |this, _, cx| this.show_as(pick, cx)))
        };
        let views = [("view-list", ItemView::List), ("view-grid", ItemView::Grid), ("view-cards", ItemView::Cards)];
        let mut looks = vec![view("view-shelf", "Bookcase", me.shelf_mode, None)];
        looks.extend(views.map(|(id, v)| view(id, v.label(), !me.shelf_mode && me.view == v, Some(v))));
        let fresh = MenuChoice::act("fresh-agent", icons::FORK, "New agent without skills…", WidgetControls::on(this, |this, _, cx| {
            this.confirm = Some(Confirm::Fresh);
            cx.notify();
        }));
        WidgetControls {
            context: (!context.is_empty()).then(|| context.join(" · ").into()),
            actions: vec![WidgetAction::new("shelf-add", icons::PLUS, "Add skill", WidgetControls::on(this, Self::toggle_add)).selected(me.adding(cx))],
            menu: vec![MenuGroup::new("View", looks), MenuGroup::new("", vec![fresh.disabled(me.busy.contains("fresh"))])],
        }
    }
}

impl SkillsPanel {
    fn new(state: Value, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let pinned = state["agent"].as_str().and_then(|id| id.parse().ok());
        let source = cx.new(|cx| TextInput::single_line(cx).field("Skill source").placeholder("https://github.com/owner/repo, owner/repo or a folder").mono(true));
        let dark = cx.theme().appearance == mlc_ui_theme::Appearance::Dark;
        let shelf = cx.new(|cx| Shelf::new(cx, Vec::new(), dark));
        shelf.update(cx, |sh, _| sh.install_field = Some(source.clone().into()));
        let subs = vec![
            cx.subscribe_in(&shelf, window, |this: &mut Self, _, ev: &ShelfEvent, window, cx| this.on_shelf_event(ev.clone(), window, cx)),
            // Opening a book fetches its scan once, so the pages can list the findings.
            cx.observe(&shelf, |this: &mut Self, shelf, cx| {
                let selected = shelf.read(cx).selected.and_then(|i| shelf.read(cx).skills.get(i).map(|v| v.id.to_string()));
                if let (Some(name), Some(agent)) = (selected, this.agent(cx))
                    && this.store.read(cx).skill_detail(agent, &name).is_none()
                    && !this.busy.contains("show")
                {
                    let n = name.clone();
                    let task = this.store.update(cx, |s, cx| s.skill_show(agent, n, cx));
                    this.track("show".into(), task, None, cx);
                }
            }),
            cx.observe(&store, |this: &mut Self, store, cx| {
                let s = store.read(cx);
                let now = (s.meta_revision, s.skills.revision);
                if now != this.seen {
                    this.sync(cx);
                }
            }),
            cx.subscribe(&source, |this: &mut Self, _, ev: &InputEvent, cx| match ev {
                InputEvent::Submit(_) => this.install(cx),
                InputEvent::Changed => {
                    // Typing again clears the last refusal.
                    if let Some(agent) = this.agent(cx) {
                        this.store.update(cx, |s, cx| s.dismiss_install_error(agent, cx));
                    }
                    cx.notify();
                }
            }),
        ];
        let mut this = Self {
            store,
            pinned,
            view: ItemView::from_state(&state),
            shelf_mode: state.get("shelf").and_then(Value::as_bool).unwrap_or(true),
            shelf,
            adding: false,
            menu: None,
            pushed: Vec::new(),
            detail: None,
            show_all_findings: false,
            show_all_files: false,
            show_full_body: false,
            source,
            load_after: false,
            confirm: None,
            notice: None,
            busy: HashSet::new(),
            fetched: None,
            cursor: 0,
            width: Rc::new(Cell::new(0.)),
            focus: cx.focus_handle(),
            scroll: gpui::ScrollHandle::new(),
            seen: (u64::MAX, u64::MAX),
            _subs: subs,
        };
        this.sync(cx);
        this
    }

    fn agent(&self, cx: &App) -> Option<AgentId> { resolve_agent(self.store.read(cx), self.pinned) }

    /// Follow the store: fetch the shelf of a newly shown agent, close what no longer exists.
    fn sync(&mut self, cx: &mut Context<Self>) {
        let (meta, skills) = {
            let s = self.store.read(cx);
            (s.meta_revision, s.skills.revision)
        };
        self.seen = (meta, skills);
        let agent = self.agent(cx);
        if agent != self.fetched {
            self.fetched = agent;
            self.detail = None;
            self.confirm = None;
            self.notice = None;
            self.cursor = 0;
            self.busy.clear();
            if let Some(agent) = agent {
                let s = self.store.read(cx);
                if s.skills_available() && !s.shelf_known(agent) {
                    self.store.update(cx, |s, cx| s.refresh_skills(agent, cx)).detach();
                }
            }
        }
        if let (Some(agent), Some(name)) = (agent, self.detail.clone())
            && self.store.read(cx).skill(agent, &name).is_none()
        {
            self.detail = None;
        }
        let n = agent.map(|a| self.store.read(cx).skills_for(a).len()).unwrap_or(0);
        self.cursor = self.cursor.min(n.saturating_sub(1));
        self.push_shelf(agent, cx);
        cx.notify();
    }

    /// Give the bookcase the agent's shelf (only when it changed, so its animations are not reset).
    fn push_shelf(&mut self, agent: Option<AgentId>, cx: &mut Context<Self>) {
        let s = self.store.read(cx);
        let now: Vec<(SkillEntry, usize)> = agent
            .map(|a| s.skills_for(a).iter().map(|e| (e.clone(), s.skill_detail(a, &e.name).map_or(0, |d| d.scan.findings.len() + 1))).collect())
            .unwrap_or_default();
        let running = agent.and_then(|a| s.skill_install_progress(a)).is_some_and(|p| p.running);
        let views: Vec<SkillView> =
            agent.map(|a| now.iter().map(|(e, _)| shelf_view_of(e, s.skill_detail(a, &e.name))).collect()).unwrap_or_default();
        let changed = now != self.pushed;
        let first = self.pushed.is_empty();
        self.pushed = now;
        self.shelf.update(cx, |sh, cx| {
            if changed {
                // New books slide in, except when the whole shelf appears at once.
                sh.set_skills(views, !first);
            }
            let progress = running.then_some(0.5);
            if sh.install_progress != progress {
                sh.install_progress = progress;
            }
            cx.notify();
        });
    }

    fn on_shelf_event(&mut self, ev: ShelfEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(agent) = self.agent(cx) else { return };
        let approve = matches!(ev, ShelfEvent::Approve(_));
        match ev {
            ShelfEvent::Load(name) => self.load(name.to_string(), cx),
            // The typed confirmation is drawn above the bookcase.
            ShelfEvent::Override(name) => self.start_override(name.to_string(), window, cx),
            ShelfEvent::Approve(name) | ShelfEvent::Deny(name) => {
                if let Some(id) = self.store.read(cx).skill_card(agent, &name).map(|d| d.id) {
                    if approve {
                        self.answer("approve", id, DecisionAnswer::Approve { edited_plan: None, grants: None, note: None }, "Approved. The agent resumes.", cx);
                    } else {
                        self.answer("reject", id, DecisionAnswer::Reject { reason: Some("rejected on the skills shelf".into()) }, "Rejected.", cx);
                    }
                }
            }
            ShelfEvent::Install { kind, .. } => {
                // The drawer's field is our TextInput. A Folder tab means a path, never `owner/repo`.
                if kind == 2 {
                    let typed = folder_source(self.source.read(cx).text());
                    if !self.source.read(cx).text().trim().is_empty() {
                        self.source.update(cx, |i, cx| i.set_text(typed, cx));
                    }
                }
                self.install(cx);
                self.shelf.update(cx, |sh, cx| {
                    sh.drawer_open = false;
                    cx.notify();
                });
            }
        }
    }

    /// As the bookcase (`None`), or as a list, a grid or cards. A skill that is open is closed: the view is of all of them.
    fn show_as(&mut self, view: Option<ItemView>, cx: &mut Context<Self>) {
        let adding = self.adding(cx);
        self.shelf_mode = view.is_none();
        self.view = view.unwrap_or(self.view);
        self.detail = None;
        self.set_adding(adding, cx);
    }

    /// The field for a new skill is open: the drawer of the bookcase, or the box over the list.
    fn adding(&self, cx: &App) -> bool {
        self.detail.is_none() && if self.shelf_mode { self.shelf.read(cx).drawer_open } else { self.adding }
    }

    fn set_adding(&mut self, on: bool, cx: &mut Context<Self>) {
        self.adding = on && !self.shelf_mode;
        let drawer = on && self.shelf_mode;
        self.shelf.update(cx, |sh, cx| {
            sh.drawer_open = drawer;
            cx.notify();
        });
        cx.notify();
    }

    fn toggle_add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let on = !self.adding(cx);
        self.detail = None;
        self.set_adding(on, cx);
        let focus = if on { self.source.read(cx).focus_handle(cx) } else { self.focus.clone() };
        window.focus(&focus, cx);
    }

    /// Run a request, track it as busy and show its outcome.
    fn track<T: 'static>(&mut self, key: String, task: Task<Result<T, String>>, success: Option<String>, cx: &mut Context<Self>) {
        self.busy.insert(key.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy.remove(&key);
                match res {
                    Ok(_) => {
                        if let Some(text) = success {
                            this.notice = Some(Notice { text, error: false });
                        }
                    }
                    Err(text) => this.notice = Some(Notice { text, error: true }),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn install(&mut self, cx: &mut Context<Self>) {
        let Some(agent) = self.agent(cx) else { return };
        let text = self.source.read(cx).text().trim().to_string();
        if text.is_empty() || self.store.read(cx).skill_install_progress(agent).is_some_and(|p| p.running) {
            return;
        }
        let load = self.load_after;
        let task = self.store.update(cx, |s, cx| s.skill_install(agent, text, None, load, cx));
        self.notice = None;
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                if let Ok(list) = &res {
                    this.source.update(cx, |i, cx| i.clear(cx));
                    let names: Vec<&str> = list.iter().map(|e| e.name.as_str()).collect();
                    let text = match (list.len(), load) {
                        (0, _) => "No SKILL.md was found in that source.".to_string(),
                        (_, true) => format!("Shelved {} and asked the agent to plan the load.", names.join(", ")),
                        (_, false) => format!("Shelved {}. Load it when you are ready.", names.join(", ")),
                    };
                    this.notice = Some(Notice { text, error: list.is_empty() });
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn load(&mut self, name: String, cx: &mut Context<Self>) {
        let Some(agent) = self.agent(cx) else { return };
        let n = name.clone();
        let task = self.store.update(cx, |s, cx| s.skill_load(agent, n, cx));
        self.track(format!("load:{name}"), task, Some(format!("Asked the agent to plan the load of {name}.")), cx);
    }

    fn remove(&mut self, name: String, cx: &mut Context<Self>) {
        let Some(agent) = self.agent(cx) else { return };
        let n = name.clone();
        let task = self.store.update(cx, |s, cx| s.skill_remove(agent, n, cx));
        if self.detail.as_deref() == Some(&name) {
            self.detail = None;
        }
        self.track(format!("remove:{name}"), task, Some(format!("Removed {name}.")), cx);
    }

    fn start_override(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| TextInput::single_line(cx).field("Skill name").placeholder(name.clone()).mono(true));
        cx.subscribe(&input, |this: &mut Self, _, ev: &InputEvent, cx| match ev {
            InputEvent::Submit(_) => this.finish_override(cx),
            InputEvent::Changed => cx.notify(),
        })
        .detach();
        let focus = input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        self.confirm = Some(Confirm::Override { skill: name, input });
        cx.notify();
    }

    fn finish_override(&mut self, cx: &mut Context<Self>) {
        let Some(Confirm::Override { skill, input }) = &self.confirm else { return };
        let typed = input.read(cx).text().to_string();
        if !override_enabled(skill, &typed) {
            return;
        }
        let skill = skill.clone();
        self.confirm = None;
        let Some(agent) = self.agent(cx) else { return };
        let n = skill.clone();
        let task = self.store.update(cx, |s, cx| s.skill_override(agent, n, typed, cx));
        self.track(format!("override:{skill}"), task, Some(format!("Block on {skill} overridden (logged). Load it when you are ready.")), cx);
    }

    fn answer(&mut self, key: &str, id: mlc_protocol::DecisionId, answer: DecisionAnswer, done: &str, cx: &mut Context<Self>) {
        let task = self.store.update(cx, |s, cx| s.answer_decision(id, answer, cx));
        self.track(key.to_string(), task, Some(done.to_string()), cx);
    }

    fn fresh(&mut self, with_history: bool, cx: &mut Context<Self>) {
        let Some(agent) = self.agent(cx) else { return };
        self.confirm = None;
        // Selecting the copy reveals it (the store does that); errors show here.
        let task = self.store.update(cx, |s, cx| s.fresh_agent_without_skills(agent, with_history, cx));
        self.track("fresh".into(), task, Some("Created a new agent without these skills.".into()), cx);
    }

    fn open_agent_room(&self, agent: AgentId, cx: &mut Context<Self>) {
        let Some(room) = self.store.read(cx).agents.get(&agent).map(|a| a.room) else { return };
        self.store.update(cx, |s, cx| s.select_room(Some(room), cx));
    }

    fn open_detail(&mut self, name: String, cx: &mut Context<Self>) {
        let Some(agent) = self.agent(cx) else { return };
        self.show_all_findings = false;
        self.show_all_files = false;
        self.show_full_body = false;
        let n = name.clone();
        self.detail = Some(name);
        let task = self.store.update(cx, |s, cx| s.skill_show(agent, n, cx));
        self.track("show".into(), task, None, cx);
    }

    fn copy(&mut self, text: String, what: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.notice = Some(Notice { text: format!("Copied {what}."), error: false });
        cx.notify();
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if ev.keystroke.modifiers.modified() {
            return;
        }
        let key = ev.keystroke.key.as_str();
        if key == "escape" {
            if self.menu.take().is_some() || self.confirm.take().is_some() || self.detail.take().is_some() || std::mem::take(&mut self.adding) {
                window.focus(&self.focus, cx);
                cx.stop_propagation();
                cx.notify();
            }
            return;
        }
        let Some(agent) = self.agent(cx) else { return };
        if self.shelf_mode || self.detail.is_some() || self.confirm.is_some() || self.source.read(cx).is_focused(window) {
            return;
        }
        let names: Vec<String> = self.ordered(agent, cx).into_iter().map(|e| e.name).collect();
        if key == "enter" {
            if let Some(name) = names.get(self.cursor).cloned() {
                self.open_detail(name, cx);
                cx.stop_propagation();
            }
            return;
        }
        let cols = items::columns(self.view, self.width.get());
        if let Some(next) = items::step(self.view, key, false, false, self.cursor, names.len(), cols) {
            self.cursor = next;
            self.scroll.scroll_to_item(next);
            cx.stop_propagation();
            cx.notify();
        }
    }

    /// The shelf in display order: blocked and harmful last (the order of the daemon otherwise).
    fn ordered(&self, agent: AgentId, cx: &App) -> Vec<SkillEntry> {
        let mut v = self.store.read(cx).skills_for(agent).to_vec();
        v.sort_by_key(|e| e.state == SkillState::Blocked || e.risk == SkillRisk::Harmful);
        v
    }
}

// ───────────────────────────────── rendering ────────────────────────────────

fn column() -> Div { div().flex().flex_col().min_w_0() }
fn row() -> Div { div().flex().items_center().min_w_0().gap(px(6.)) }

impl Render for SkillsPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let agent = self.agent(cx);
        let body = match agent {
            None => panel::empty(ICON, "No agent chosen", "Open the chat of an agent to see its skills here.", cx).into_any_element(),
            Some(_) if !self.store.read(cx).skills_available() => {
                panel::empty(ICON, "No skills here yet", "The Malachite service is older than this app. Update it in Settings, Updates.", cx).into_any_element()
            }
            Some(agent) => match &self.detail {
                Some(name) => self.detail_view(agent, name.clone(), cx),
                None => self.shelf_view(agent, window, cx),
            },
        };
        let mut root = mlc_ui_kit::panel::body(cx)
            .id("skills-panel")
            .debug_selector(|| "skills-panel".into())
            .key_context("SkillsPanel")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .gap(px(10.));
        if let Some(agent) = agent.filter(|a| self.store.read(cx).skills_available() && self.store.read(cx).agents.contains_key(a)) {
            if let Some(confirm) = self.confirm_strip(agent, cx) {
                root = root.child(confirm);
            }
            // Open while somebody adds one, while one is being added, and when that failed.
            let busy = self.store.read(cx).skill_install_progress(agent).is_some_and(|p| p.running || p.error.is_some());
            if self.detail.is_none() && !self.shelf_mode && (self.adding || busy) {
                root = root.child(self.install_box(agent, cx));
            }
            // The bookcase has its own install drawer: a refusal still shows here.
            if self.shelf_mode
                && let Some(e) = self.store.read(cx).skill_install_progress(agent).and_then(|p| p.error.clone())
            {
                root = root.child(self.notice_strip(&Notice { text: format!("Could not add it: {e}"), error: true }, cx));
            }
            if let Some(n) = &self.notice {
                root = root.child(self.notice_strip(n, cx));
            }
        }
        root.child(body).children(self.skill_menu(cx))
    }
}

impl SkillsPanel {
    /// Everything a skill can do, in its right-click menu.
    fn skill_menu(&self, cx: &Context<Self>) -> Option<Div> {
        let (pos, name) = self.menu.clone()?;
        let entry = self.store.read(cx).skill(self.agent(cx)?, &name)?;
        let (actions, commands) = (SkillActions::of(entry), entry.commands.clone());
        let busy = |what: &str| self.busy.contains(&format!("{what}:{name}"));
        type Act = fn(&mut SkillsPanel, String, &mut Window, &mut Context<SkillsPanel>);
        let act = |text: String, f: Act| {
            cx.listener(move |this, _: &gpui::ClickEvent, window, cx| {
                this.menu = None;
                f(this, text.clone(), window, cx);
                cx.notify();
            })
        };
        let mut menu = Menu::new("skill-menu").min_width(px(220.)).on_dismiss(cx.listener(|this, _, _, cx| {
            this.menu = None;
            cx.notify();
        }));
        let look = if actions.open_card { "Review and decide" } else { "Inspect" };
        menu = menu.item_with(Some(icons::DOCUMENT.into()), look, None, act(name.clone(), |this, name, _, cx| this.open_detail(name, cx)));
        if actions.load && !busy("load") {
            menu = menu.item_with(Some(icons::PLUS.into()), "Load…", None, act(name.clone(), |this, name, _, cx| this.load(name, cx)));
        }
        if actions.copy_commands {
            menu = menu.header("Commands");
            for command in &commands {
                let slash = format!("/{name}:{}", command.name);
                menu = menu.item_with(Some(icons::COPY.into()), format!("Copy {slash}"), None, act(slash, |this, text, _, cx| this.copy(text, "the command", cx)));
            }
        }
        if actions.override_block || (actions.remove && !busy("remove")) {
            menu = menu.separator();
        }
        if actions.override_block {
            menu = menu.danger_item("Override the block…", act(name.clone(), |this, name, window, cx| this.start_override(name, window, cx)));
        }
        if actions.remove && !busy("remove") {
            menu = menu.danger_item("Remove", act(name.clone(), |this, name, _, cx| this.remove(name, cx)));
        }
        Some(panel::over(menu, pos))
    }

    fn install_box(&self, agent: AgentId, cx: &Context<Self>) -> AnyElement {
        let s = self.store.read(cx);
        let t = cx.theme();
        let c = &t.colors;
        let progress = s.skill_install_progress(agent);
        let running = progress.is_some_and(|p| p.running);
        let text = self.source.read(cx).text().to_string();
        let hint = source_hint(&text);
        let (hint_text, hint_bad) = match &hint {
            SourceHint::Empty => (format!("A git URL, owner/repo, or a folder of {}'s working copy. Nothing runs: it is copied and scanned.", s.agents.get(&agent).map(|a| a.spec.name.as_str()).unwrap_or("the agent")), false),
            SourceHint::Git(url) => (format!("Will clone {url} (sandboxed) and scan every SKILL.md found."), false),
            SourceHint::Folder(p) => (format!("Will copy ./{p} from the working copy and scan it."), false),
            SourceHint::Invalid(e) => (e.clone(), true),
        };
        let error = progress.and_then(|p| p.error.clone());
        column()
            .debug_selector(|| "skill-install-box".into())
            .flex_none()
            .gap(px(8.))
            .p(px(12.))
            .rounded(t.metrics.radius)
            .border_1()
            .border_color(c.border)
            .bg(c.surface)
            .child(
                row()
                    .child(div().flex_1().min_w_0().child(self.source.clone()))
                    .child(
                        Button::primary("skill-add", if running { "Adding..." } else { "Add skill" })
                            .icon(icons::PLUS)
                            .disabled(running || matches!(hint, SourceHint::Empty | SourceHint::Invalid(_)))
                            .on_click(cx.listener(|this, _, _, cx| this.install(cx))),
                    ),
            )
            .child(
                row()
                    .flex_wrap()
                    .child(
                        Switch::new("skill-load-after", self.load_after)
                            .label("Load after install")
                            .on_change({
                                let this = cx.entity().downgrade();
                                move |on, _, cx| {
                                    let on = *on;
                                    let _ = this.update(cx, |p, cx| {
                                        p.load_after = on;
                                        cx.notify();
                                    });
                                }
                            }),
                    )
                    .child(div().text_size(t.metrics.text_xs).text_color(c.text_faint).child("The agent must submit a plan first; you approve it.")),
            )
            .child(match (running, error) {
                (true, _) => Spinner::new("skill-install").label("Cloning and scanning. Nothing from it runs.").into_any_element(),
                (_, Some(e)) => div().text_size(t.metrics.text_sm).text_color(c.danger).child(mlc_ui_kit::select::words("skill-install-error", format!("Could not add it: {e}"))).into_any_element(),
                _ => div()
                    .text_size(t.metrics.text_xs)
                    .text_color(if hint_bad { c.danger } else { c.text_muted })
                    .child(hint_text)
                    .into_any_element(),
            })
            .into_any_element()
    }

    fn notice_strip(&self, n: &Notice, cx: &Context<Self>) -> AnyElement {
        let t = cx.theme();
        let color = if n.error { t.colors.danger } else { t.colors.success };
        row()
            .flex_none()
            .px(px(10.))
            .py(px(6.))
            .rounded(t.metrics.radius_sm)
            .border_1()
            .border_color(color.opacity(0.4))
            .bg(color.opacity(0.1))
            .child(div().flex_1().min_w_0().text_size(t.metrics.text_sm).child(n.text.clone()))
            .child(Button::ghost("notice-x", "").icon(icons::CLOSE).size(ButtonSize::Xs).tooltip("Dismiss").on_click(cx.listener(|this, _, _, cx| {
                this.notice = None;
                cx.notify();
            })))
            .into_any_element()
    }

    /// The inline question above the list (typed override, or the new-agent explanation).
    fn confirm_strip(&self, agent: AgentId, cx: &Context<Self>) -> Option<AnyElement> {
        let t = cx.theme();
        let c = &t.colors;
        let frame = |color: gpui::Hsla| {
            column().flex_none().gap(px(8.)).p(px(12.)).rounded(t.metrics.radius).border_1().border_color(color.opacity(0.5)).bg(color.opacity(0.08))
        };
        match self.confirm.as_ref()? {
            Confirm::Override { skill, input } => {
                let typed = input.read(cx).text().to_string();
                let ok = override_enabled(skill, &typed);
                let reason = self.store.read(cx).skill(agent, skill).and_then(|e| e.reason.clone()).unwrap_or_default();
                Some(
                    frame(c.danger)
                        .child(div().font_weight(FontWeight::SEMIBOLD).text_color(c.danger).child(format!("Override the block on {skill}?")))
                        .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(
                            "The scan found something harmful. Overriding is logged. The skill still needs a plan and your approval before it loads, and the card shows the findings again.",
                        ))
                        .when(!reason.is_empty(), |d| d.child(div().text_size(t.metrics.text_sm).child(reason)))
                        .child(div().text_size(t.metrics.text_sm).child(format!("Type {skill} to confirm.")))
                        .child(input.clone())
                        .child(
                            row()
                                .child(div().flex_1())
                                .child(Button::ghost("override-cancel", "Cancel").on_click(cx.listener(|this, _, _, cx| {
                                    this.confirm = None;
                                    cx.notify();
                                })))
                                .child(
                                    Button::new("override-go", "Override block")
                                        .variant(ButtonVariant::Danger)
                                        .disabled(!ok)
                                        .on_click(cx.listener(|this, _, _, cx| this.finish_override(cx))),
                                ),
                        )
                        .into_any_element(),
                )
            }
            Confirm::Fresh => {
                let name = self.store.read(cx).agents.get(&agent).map(|a| a.spec.name.clone()).unwrap_or_default();
                Some(
                    frame(c.accent)
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(format!("New agent without {name}'s skills")))
                        .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(format!(
                            "{LOADING_IS_PERMANENT} This copies {name} (model, tuning, soul) into a new room with an empty shelf. {name} keeps its skills."
                        )))
                        .child(
                            row()
                                .flex_wrap()
                                .child(div().flex_1())
                                .child(Button::ghost("fresh-cancel", "Cancel").on_click(cx.listener(|this, _, _, cx| {
                                    this.confirm = None;
                                    cx.notify();
                                })))
                                .child(Button::subtle("fresh-history", "Copy with conversation").on_click(cx.listener(|this, _, _, cx| this.fresh(true, cx))))
                                .child(Button::primary("fresh-go", "Create clean agent").on_click(cx.listener(|this, _, _, cx| this.fresh(false, cx)))),
                        )
                        .into_any_element(),
                )
            }
        }
    }

    // ───────────────────────────── the shelf ─────────────────────────────

    fn shelf_view(&self, agent: AgentId, _window: &mut Window, cx: &Context<Self>) -> AnyElement {
        if self.shelf_mode {
            return div().flex_1().min_h_0().min_w_0().child(self.shelf.clone()).into_any_element();
        }
        let entries = self.ordered(agent, cx);
        if entries.is_empty() {
            if !self.store.read(cx).shelf_known(agent) {
                return Spinner::new("skills-loading").label("Reading the skills…").into_any_element();
            }
            return panel::empty(ICON, "No skills yet", EMPTY, cx)
                .when(!self.adding, |d| {
                    d.child(Button::primary("skills-first", "Add skill").size(ButtonSize::Sm).icon(icons::PLUS).on_click(cx.listener(|this, _, window, cx| this.toggle_add(window, cx))))
                })
                .into_any_element();
        }
        let items: Vec<AnyElement> = entries.iter().enumerate().map(|(ix, e)| self.skill_card(e, ix, cx)).collect();
        ItemCollection::new("skills-items", self.view, items).measure(self.width.clone()).track_scroll(&self.scroll).into_any_element()
    }

    fn skill_card(&self, e: &SkillEntry, ix: usize, cx: &Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let chip = SkillChip::of(e);
        let actions = SkillActions::of(e);
        let name = e.name.clone();
        let selected = ix == self.cursor;
        let busy = |what: &str| self.busy.contains(&format!("{what}:{name}"));
        let compact = self.view == ItemView::Grid;
        let open = {
            let n = name.clone();
            cx.listener(move |this, _, _, cx| {
                this.cursor = ix;
                this.open_detail(n.clone(), cx)
            })
        };
        let hover = c.accent;
        column()
            .id(("skill-card", ix))
            .debug_selector({
                let n = name.clone();
                move || format!("skill-card:{n}")
            })
            .role(gpui::Role::ListItem)
            .aria_label(format!("{}, {}, {}", e.name, chip.word, kit_risk(e.risk).word()))
            .gap(px(6.))
            .p(px(12.))
            .rounded(t.metrics.radius)
            .border_1()
            .border_color(if selected { c.accent } else { c.border })
            .bg(c.surface)
            .on_mouse_down(MouseButton::Right, {
                let n = name.clone();
                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.cursor = ix;
                    this.menu = Some((ev.position, n.clone()));
                    cx.notify();
                })
            })
            .when(e.state == SkillState::Loaded && !e.tampered, |d| d.border_l_2().border_color(c.success))
            .when(e.state == SkillState::Blocked || e.tampered, |d| d.border_color(c.danger.opacity(0.6)))
            .child(
                row()
                    .id(("skill-head", ix))
                    .debug_selector({
                        let n = name.clone();
                        move || format!("skill-head:{n}")
                    })
                    .cursor_pointer()
                    .hover(move |s| s.text_color(hover))
                    .tooltip(mlc_ui_kit::Tooltip::text("Open it: what it asks for, the scan and its files"))
                    .on_click(open)
                    .child(div().flex_1().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(e.name.clone()))
                    .child(match tone_color(chip.tone, cx) {
                        Some(color) => Chip::new(chip.word).color(color),
                        None => Chip::new(chip.word),
                    }),
            )
            .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).line_clamp(if compact { 2 } else { 3 }).child(e.description.clone()))
            .child(row().flex_wrap().child(RiskBadge::new(kit_risk(e.risk)).findings(e.findings)).child(
                div().text_size(t.metrics.text_xs).text_color(c.text_faint).font_family(t.fonts.mono.clone()).child(e.hash.clone()),
            ))
            .when(!compact, |d| {
                d.child(
                    div()
                        .text_size(t.metrics.text_xs)
                        .text_color(c.text_faint)
                        .truncate()
                        .child(format!("{} · {} command{}", origin_text(&e.origin), e.commands.len(), if e.commands.len() == 1 { "" } else { "s" })),
                )
            })
            .when_some(e.reason.clone().filter(|_| matches!(e.state, SkillState::Blocked | SkillState::Denied)), |d, why| {
                d.child(div().text_size(t.metrics.text_xs).text_color(c.danger).child(why))
            })
            .when(actions.copy_commands, |d| {
                d.child(row().flex_wrap().gap(px(4.)).children(e.commands.iter().enumerate().map(|(ci, cmd)| {
                    let slash = format!("/{}:{}", e.name, cmd.name);
                    let copy = slash.clone();
                    Chip::new(slash.clone())
                        .id(("skill-cmd", ix * 100 + ci))
                        .tooltip(format!("{} Click to copy.", cmd.description))
                        .on_click(cx.listener(move |this, _, _, cx| this.copy(copy.clone(), "the command", cx)))
                })))
            })
            // What its state asks for; the rest is in the right-click menu.
            .when(actions.load || actions.open_card || actions.override_block, |d| d.child(
                row()
                    .flex_wrap()
                    .gap(px(6.))
                    .when(actions.load, |d| {
                        let n = name.clone();
                        d.child(
                            Button::primary(("skill-load", ix), "Load…")
                                .size(ButtonSize::Sm)
                                .disabled(busy("load"))
                                .tooltip(LOADING_IS_PERMANENT)
                                .on_click(cx.listener(move |this, _, _, cx| this.load(n.clone(), cx))),
                        )
                    })
                    .when(actions.open_card, |d| {
                        let n = name.clone();
                        let review = Button::subtle(("skill-review", ix), "Review and decide").size(ButtonSize::Sm);
                        d.child(review.on_click(cx.listener(move |this, _, _, cx| this.open_detail(n.clone(), cx))))
                    })
                    .when(actions.override_block, |d| {
                        let n = name.clone();
                        d.child(
                            Button::new(("skill-override", ix), "Override…")
                                .variant(ButtonVariant::Danger)
                                .size(ButtonSize::Sm)
                                .on_click(cx.listener(move |this, _, window, cx| this.start_override(n.clone(), window, cx))),
                        )
                    }),
            ))
            .into_any_element()
    }

    // ───────────────────────────── the detail ─────────────────────────────

    fn detail_view(&self, agent: AgentId, name: String, cx: &Context<Self>) -> AnyElement {
        let s = self.store.read(cx);
        let t = cx.theme();
        let c = &t.colors;
        let back = || {
            Button::ghost("detail-back", "All skills").icon(icons::CHEVRON_LEFT).size(ButtonSize::Sm).on_click(cx.listener(|this, _, _, cx| {
                this.detail = None;
                cx.notify();
            }))
        };
        let Some(entry) = s.skill(agent, &name).cloned() else {
            return panel::empty(ICON, "This skill is gone", "It was removed from the shelf of this agent.", cx).child(back()).into_any_element();
        };
        let detail: Option<SkillDetail> = s.skill_detail(agent, &name).cloned();
        let actions = SkillActions::of(&entry);
        let chip = SkillChip::of(&entry);
        let card = s.skill_card(agent, &name).cloned();
        let busy = |k: &str| self.busy.contains(k);

        let heading = |text: &'static str| div().mt(px(6.)).text_size(t.metrics.text_xs).font_weight(FontWeight::SEMIBOLD).text_color(c.text_muted).child(text);
        let mono = || div().font_family(t.fonts.mono.clone()).text_size(t.metrics.text_xs);

        let mut view = column()
            .flex_1()
            .min_h_0()
            .scroll_y("skill-detail")
            .gap(px(6.))
            .pb(px(12.))
            // A ghost button has 8 px of its own: its words line up with the text under it.
            .child(row().ml(px(-8.)).child(back()))
            .child(
                row()
                    .flex_wrap()
                    .child(div().text_size(t.metrics.text_lg).font_weight(FontWeight::SEMIBOLD).child(entry.name.clone()))
                    .child(match tone_color(chip.tone, cx) {
                        Some(color) => Chip::new(chip.word).color(color),
                        None => Chip::new(chip.word),
                    })
                    .child(RiskBadge::new(kit_risk(entry.risk)).findings(entry.findings))
                    .child(mono().text_color(c.text_faint).child(entry.hash.clone())),
            )
            .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(entry.description.clone()))
            .child(div().text_size(t.metrics.text_xs).text_color(c.text_faint).child(origin_text(&entry.origin)));
        if entry.tampered {
            view = view.child(
                div().text_size(t.metrics.text_sm).text_color(c.danger).child("The files on disk no longer match what was loaded. Its commands refuse and its text is not given to the agent."),
            );
        }
        if let Some(why) = entry.reason.clone().filter(|_| matches!(entry.state, SkillState::Blocked | SkillState::Denied)) {
            view = view.child(div().text_size(t.metrics.text_sm).text_color(c.danger).child(mlc_ui_kit::select::words("skill-reason", why)));
        }

        // The decision: the whole bundle is on screen before the buttons.
        let requested = grant_lines(&entry.requested);
        if !requested.is_empty() || card.is_some() {
            view = view.child(heading("ASKS FOR")).children(requested.iter().map(|l| row().text_size(t.metrics.text_sm).child(div().font_family(icons::FONT).text_color(c.text_muted).child(icons::CHECK)).child(l.clone())));
            if requested.is_empty() {
                view = view.child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child("No extra permissions."));
            }
        }
        if let Some(d) = &card {
            let id = d.id;
            view = view.child(
                column()
                    .gap(px(6.))
                    .p(px(10.))
                    .rounded(t.metrics.radius)
                    .border_1()
                    .border_color(c.warning.opacity(0.5))
                    .bg(c.warning.opacity(0.08))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Waiting for your decision"))
                    .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(format!(
                        "Until you decide, its commands do nothing and the agent works on something else. {LOADING_IS_PERMANENT}"
                    )))
                    .child(
                        row()
                            .flex_wrap()
                            .child(
                                Button::primary("approve-skill", "Approve and load for good")
                                    .disabled(busy("approve"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.answer("approve", id, DecisionAnswer::Approve { edited_plan: None, grants: None, note: None }, "Approved. The agent resumes.", cx)
                                    })),
                            )
                            .child(Button::new("reject-skill", "Reject").variant(ButtonVariant::Danger).disabled(busy("reject")).on_click(
                                cx.listener(move |this, _, _, cx| {
                                    this.answer("reject", id, DecisionAnswer::Reject { reason: Some("rejected in the Skills panel".into()) }, "Rejected.", cx)
                                }),
                            ))
                            .child(Button::ghost("open-room", "Open the chat card").on_click(cx.listener(move |this, _, _, cx| this.open_agent_room(agent, cx)))),
                    ),
            );
        } else if entry.state == SkillState::Proposed {
            view = view.child(div().text_size(t.metrics.text_sm).text_color(c.info).child("Waiting for the agent to submit its plan."));
        }
        if actions.load || actions.override_block || actions.remove {
            let n = entry.name.clone();
            view = view.child(
                row()
                    .flex_wrap()
                    .when(actions.load, |d| {
                        let n = n.clone();
                        d.child(Button::primary("detail-load", "Load...").tooltip(LOADING_IS_PERMANENT).disabled(busy(&format!("load:{n}"))).on_click(
                            cx.listener(move |this, _, _, cx| this.load(n.clone(), cx)),
                        ))
                    })
                    .when(actions.override_block, |d| {
                        let n = n.clone();
                        d.child(Button::new("detail-override", "Override...").variant(ButtonVariant::Danger).on_click(
                            cx.listener(move |this, _, window, cx| this.start_override(n.clone(), window, cx)),
                        ))
                    })
                    .when(actions.remove, |d| {
                        let n = n.clone();
                        d.child(Button::ghost("detail-remove", "Remove").on_click(cx.listener(move |this, _, _, cx| this.remove(n.clone(), cx))))
                    }),
            );
        }
        if entry.state == SkillState::Loaded {
            let granted = grant_lines(&entry.granted);
            view = view.child(heading("GRANTED")).child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(if granted.is_empty() {
                "No extra permissions: tools ask as usual.".to_string()
            } else {
                granted.join(" · ")
            }));
        }

        // Commands.
        if !entry.commands.is_empty() {
            let loaded = actions.copy_commands;
            view = view.child(heading(if loaded { "COMMANDS (click to copy)" } else { "COMMANDS (after loading)" })).children(entry.commands.iter().enumerate().map(|(ci, cmd)| {
                let slash = format!("/{}:{}", entry.name, cmd.name);
                let copy = slash.clone();
                row()
                    .id(("detail-cmd", ci))
                    .when(loaded, |d| d.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| this.copy(copy.clone(), "the command", cx))))
                    .child(mono().text_color(if loaded { c.text } else { c.text_muted }).child(format!("{slash}{}", cmd.args_hint.as_deref().map(|h| format!(" {h}")).unwrap_or_default())))
                    .child(div().flex_1().min_w_0().truncate().text_size(t.metrics.text_xs).text_color(c.text_faint).child(cmd.description.clone()))
            }));
        }

        match detail {
            None => {
                view = view.child(if busy("show") {
                    Spinner::new("detail-loading").label("Loading the scan and files...").into_any_element()
                } else {
                    div().text_size(t.metrics.text_sm).text_color(c.text_muted).child("The scan report could not be read. Go back to all skills and open this one again.").into_any_element()
                });
            }
            Some(d) => {
                // The agent's plan.
                if let Some(plan) = &d.plan {
                    view = view.child(heading("THE AGENT'S PLAN")).child(div().text_size(t.metrics.text_sm).child(plan.goal.clone())).children(
                        plan.steps.iter().enumerate().map(|(i, step)| {
                            column()
                                .child(div().text_size(t.metrics.text_sm).child(format!("{}. {}", i + 1, step.what)))
                                .when(!step.tools.is_empty() || !step.files.is_empty(), |d| {
                                    d.child(mono().pl(px(14.)).text_color(c.text_faint).child(step.tools.iter().chain(step.files.iter()).cloned().collect::<Vec<_>>().join("  ")))
                                })
                        }),
                    );
                }
                // The scan.
                let total = d.scan.total_findings.max(d.scan.findings.len() as u32);
                view = view.child(heading("SCAN")).child(div().text_size(t.metrics.text_xs).text_color(c.text_faint).child(format!(
                    "{}, {}, scanned statically (nothing was run). {} finding{}.",
                    mlc_protocol::plural(d.scan.files as usize, "file"),
                    human_bytes(d.scan.bytes),
                    total,
                    if total == 1 { "" } else { "s" }
                )));
                let shown = if self.show_all_findings { d.scan.findings.len() } else { d.scan.findings.len().min(5) };
                view = view.children(d.scan.findings.iter().take(shown).enumerate().map(|(i, f)| self.finding(f, i, cx)));
                if d.scan.findings.len() > shown {
                    view = view.child(Button::ghost("more-findings", format!("Show all {total}")).size(ButtonSize::Xs).on_click(cx.listener(|this, _, _, cx| {
                        this.show_all_findings = true;
                        cx.notify();
                    })));
                }
                // The files.
                view = view.child(heading("FILES"));
                let nfiles = if self.show_all_files { d.files.len() } else { d.files.len().min(10) };
                view = view.children(d.files.iter().take(nfiles).map(|f| {
                    row()
                        .child(mono().flex_1().min_w_0().truncate().child(f.path.clone()))
                        .when(f.executable, |d| d.child(Chip::new("exec").color(c.warning)))
                        .child(mono().text_color(c.text_faint).child(human_bytes(f.size)))
                }));
                if d.files.len() > nfiles {
                    view = view.child(Button::ghost("more-files", format!("{} more", d.files.len() - nfiles)).size(ButtonSize::Xs).on_click(cx.listener(|this, _, _, cx| {
                        this.show_all_files = true;
                        cx.notify();
                    })));
                }
                // SKILL.md, as code: it is untrusted text, never markdown.
                view = view.child(heading("SKILL.MD"));
                let lines: Vec<&str> = d.body.lines().collect();
                let cut = if self.show_full_body { lines.len() } else { lines.len().min(24) };
                view = view.child(
                    column().p(px(8.)).rounded(t.metrics.radius_sm).bg(c.code_bg).text_color(c.code_text).gap(px(1.)).children(
                        lines.iter().take(cut).map(|l| mono().whitespace_normal().child(if l.is_empty() { " ".to_string() } else { l.to_string() })),
                    ),
                );
                if lines.len() > cut {
                    view = view.child(Button::ghost("more-body", format!("Show the other {} lines", lines.len() - cut)).size(ButtonSize::Xs).on_click(cx.listener(|this, _, _, cx| {
                        this.show_full_body = true;
                        cx.notify();
                    })));
                }
                // History.
                if !d.history.is_empty() {
                    view = view.child(heading("HISTORY")).children(d.history.iter().rev().take(12).map(|h| {
                        div().text_size(t.metrics.text_xs).text_color(c.text_muted).child(format!(
                            "{} -> {} by {}{}",
                            h.from.label(),
                            h.to.label(),
                            h.by,
                            if h.note.is_empty() { String::new() } else { format!(": {}", h.note) }
                        ))
                    }));
                }
            }
        }
        view.into_any_element()
    }

    fn finding(&self, f: &SkillFinding, i: usize, cx: &Context<Self>) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let risk = kit_risk(f.risk);
        let place = match f.line {
            Some(l) => format!("{}:{l}", f.file),
            None => f.file.clone(),
        };
        column()
            .id(("finding", i))
            .gap(px(2.))
            .p(px(8.))
            .rounded(t.metrics.radius_sm)
            .border_1()
            .border_color(c.border)
            .child(
                row()
                    .flex_wrap()
                    .child(RiskBadge::new(risk))
                    .child(div().font_family(t.fonts.mono.clone()).text_size(t.metrics.text_xs).child(f.rule.clone()))
                    .child(div().font_family(t.fonts.mono.clone()).text_size(t.metrics.text_xs).text_color(c.text_faint).child(place)),
            )
            .child(div().text_size(t.metrics.text_sm).child(f.why.clone()))
            .when(!f.excerpt.is_empty(), |d| {
                d.child(
                    div()
                        .p(px(6.))
                        .rounded(t.metrics.radius_sm)
                        .bg(c.code_bg)
                        .text_color(c.code_text)
                        .font_family(t.fonts.mono.clone())
                        .text_size(t.metrics.text_xs)
                        .whitespace_normal()
                        .child(f.excerpt.clone()),
                )
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::tools::testing::{mock_store, pump};
    use gpui::{TestAppContext, VisualTestContext};
    use mlc_protocol::*;

    fn entry(name: &str, state: SkillState, risk: SkillRisk) -> SkillEntry {
        SkillEntry {
            name: name.into(),
            description: format!("{name} does a thing"),
            state,
            risk,
            findings: if risk == SkillRisk::Harmless { 0 } else { 2 },
            hash: "0123456789ab".into(),
            origin: SkillOrigin { url: Some("https://github.com/acme/skills".into()), subdir: name.into(), ..Default::default() },
            commands: vec![SkillCommand {
                name: "run".into(),
                description: "run it".into(),
                args_hint: None,
                kind: SkillCommandKind::Script { path: "scripts/run.sh".into() },
            }],
            requested: SkillGrants { network: true, tools: vec!["write_file".into()], paths: vec![] },
            granted: SkillGrants::default(),
            installed_ms: 1,
            loaded_ms: None,
            decision: None,
            tampered: false,
            reason: (state == SkillState::Blocked).then(|| "curl | sh in scripts/setup.sh".to_string()),
        }
    }

    #[test]
    fn grants_and_origins_read_as_sentences() {
        let g = SkillGrants { network: true, tools: vec!["write_file".into()], paths: vec!["/tmp/out".into()] };
        assert_eq!(grant_lines(&g), ["Network access for its scripts", "Use write_file without asking", "Write to /tmp/out"]);
        assert!(grant_lines(&SkillGrants::default()).is_empty());
        let o = SkillOrigin { url: Some("https://github.com/a/b".into()), rev: Some("v1".into()), subdir: "pdf".into(), ..Default::default() };
        assert_eq!(origin_text(&o), "github.com/a/b @ v1 / pdf");
        assert_eq!(origin_text(&SkillOrigin { path: Some("skills/x".into()), ..Default::default() }), "from the working copy: skills/x");
        assert_eq!(origin_text(&SkillOrigin::default()), "unknown source");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(2048), "2.0 KiB");
        assert_eq!(human_bytes(3 * 1_048_576), "3.0 MiB");
    }

    #[gpui::test]
    fn the_panel_shows_each_agents_own_shelf_and_follows_events(cx: &mut TestAppContext) {
        let (store, src) = mock_store(cx);
        let agents: Vec<AgentId> = store.read_with(cx, |s, _| s.agents_sorted(None).into_iter().map(|a| a.id).take(2).collect());
        let (a, b) = (agents[0], agents[1]);
        let window = cx.add_window(|window, cx| SkillsPanel::new(json!({"agent": a.to_string(), "shelf": false}), window, cx));
        let panel = window.root(cx).unwrap();
        let mut vcx = VisualTestContext::from_window(window.into(), cx);
        vcx.run_until_parked();
        // The mock answers an empty shelf first; then the daemon pushes one.
        src.emit(Event::SkillsChanged {
            agent: a,
            category: CategoryId::nil(),
            skills: vec![entry("pdf-tools", SkillState::Loaded, SkillRisk::Harmless), entry("sketchy", SkillState::Blocked, SkillRisk::Harmful)],
        });
        pump(&mut vcx, &store, |s| s.skills_for(a).len() == 2);
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            assert!(panel.read(cx).store.read(cx).skills_for(b).is_empty(), "the other agent has its own shelf");
        });
        assert!(vcx.debug_bounds("skill-card:pdf-tools").is_some(), "a card per skill");
        assert!(vcx.debug_bounds("skill-card:sketchy").is_some());
        // The views, the field for a new one and "New agent without skills" are in the header.
        let controls = |vcx: &mut VisualTestContext| {
            vcx.run_until_parked();
            vcx.update(|_, cx| SkillsPanel::controls(&panel, cx))
        };
        let press = |id: &str, vcx: &mut VisualTestContext| {
            let run = controls(vcx).run(id).unwrap_or_else(|| panic!("no `{id}`"));
            vcx.update(|window, cx| run(window, cx));
            assert_eq!(controls(vcx).problems(), Vec::<String>::new());
        };
        assert_eq!(controls(&mut vcx).context.as_deref(), Some("2 skills · 1 loaded"));
        for (id, shelf, view) in [("view-shelf", true, ItemView::List), ("view-grid", false, ItemView::Grid), ("view-cards", false, ItemView::Cards), ("view-list", false, ItemView::List)] {
            press(id, &mut vcx);
            assert_eq!(panel.read_with(&vcx, |p, _| (p.shelf_mode, p.view)), (shelf, view), "{id}");
            assert_eq!(controls(&mut vcx).choice(id).unwrap().chosen, Some(true));
        }
        assert!(vcx.debug_bounds("skill-install-box").is_none(), "no box until somebody adds one");
        press("shelf-add", &mut vcx);
        assert!(controls(&mut vcx).actions[0].selected && vcx.debug_bounds("skill-install-box").is_some());
        press("view-shelf", &mut vcx);
        assert!(panel.read_with(&vcx, |p, cx| p.shelf.read(cx).drawer_open), "the bookcase has it in its drawer");
        press("shelf-add", &mut vcx);
        press("view-list", &mut vcx);
        assert!(vcx.debug_bounds("skill-install-box").is_none());
        press("fresh-agent", &mut vcx);
        assert!(panel.read_with(&vcx, |p, _| matches!(p.confirm, Some(Confirm::Fresh))));
        // All that a skill can do is in its right-click menu.
        let head = vcx.debug_bounds("skill-head:sketchy").unwrap();
        vcx.simulate_mouse_down(head.center(), MouseButton::Right, gpui::Modifiers::none());
        assert_eq!(panel.read_with(&vcx, |p, _| p.menu.as_ref().map(|m| m.1.clone())).as_deref(), Some("sketchy"));
        vcx.update(|_, cx| {
            let p = panel.read(cx);
            assert_eq!(p.ordered(a, cx).iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["pdf-tools", "sketchy"], "blocked sorts last");
            assert_eq!(p.save_state(cx)["agent"], a.to_string());
        });
    }

    #[gpui::test]
    fn a_held_skill_is_approved_from_the_detail_with_the_whole_bundle(cx: &mut TestAppContext) {
        let (store, src) = mock_store(cx);
        let a: AgentId = store.read_with(cx, |s, _| s.agents_sorted(None)[0].id);
        let mut held = entry("pdf-tools", SkillState::Held, SkillRisk::Caution);
        let dec = DecisionId::new();
        held.decision = Some(dec);
        let window = cx.add_window(|window, cx| SkillsPanel::new(json!({"agent": a.to_string(), "view": "cards", "shelf": false}), window, cx));
        let panel = window.root(cx).unwrap();
        let mut vcx = VisualTestContext::from_window(window.into(), cx);
        vcx.run_until_parked();
        src.emit(Event::SkillsChanged { agent: a, category: CategoryId::nil(), skills: vec![held] });
        pump(&mut vcx, &store, |s| s.skills_for(a).len() == 1);
        let _ = panel.update(&mut vcx, |p, cx| p.open_detail("pdf-tools".into(), cx));
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let p = panel.read(cx);
            assert_eq!(p.detail.as_deref(), Some("pdf-tools"));
            assert_eq!(p.view, ItemView::Cards, "the saved view mode is restored");
        });
        assert!(vcx.debug_bounds("skill-card:pdf-tools").is_none(), "the detail replaces the list");
    }

    #[gpui::test]
    fn the_bookcase_fills_the_panel_and_shows_the_agents_books(cx: &mut TestAppContext) {
        let (store, src) = mock_store(cx);
        let a: AgentId = store.read_with(cx, |s, _| s.agents_sorted(None)[0].id);
        let window = cx.add_window(|window, cx| SkillsPanel::new(json!({"agent": a.to_string()}), window, cx));
        let panel = window.root(cx).unwrap();
        let mut vcx = VisualTestContext::from_window(window.into(), cx);
        vcx.run_until_parked();
        let mut held = entry("db-migrate", SkillState::Held, SkillRisk::Caution);
        held.decision = Some(DecisionId::new());
        src.emit(Event::SkillsChanged {
            agent: a,
            category: CategoryId::nil(),
            skills: vec![entry("pdf-tools", SkillState::Loaded, SkillRisk::Harmless), held, entry("sketchy", SkillState::Blocked, SkillRisk::Harmful)],
        });
        pump(&mut vcx, &store, |s| s.skills_for(a).len() == 3);
        for _ in 0..4 {
            vcx.run_until_parked();
            vcx.simulate_resize(gpui::size(gpui::px(600.), gpui::px(700.)));
        }
        let outer = vcx.debug_bounds("skills-panel").expect("the panel is laid out");
        vcx.update(|_, cx| {
            let p = panel.read(cx);
            assert!(p.shelf_mode, "the bookcase is the default look");
            assert_eq!(p.save_state(cx).get("shelf"), None, "the default is not written");
            let shelf = p.shelf.read(cx);
            assert_eq!(shelf.skills.len(), 3, "one book per skill");
            let want = f32::from(outer.size.width) - 36.;
            assert!((shelf.width - want).abs() < 2., "the case is as wide as the panel's content: {} vs {want}", shelf.width);
            assert!(shelf.height > 150. && shelf.height < f32::from(outer.size.height), "and fits the height: {}", shelf.height);
            assert_eq!(shelf.skills.iter().filter(|v| v.sorts_last()).count(), 1, "the blocked one is shelved last");
        });
    }

    #[test]
    fn the_bookcase_gets_states_findings_and_an_unambiguous_folder() {
        let mut e = entry("sketchy", SkillState::Blocked, SkillRisk::Harmful);
        let v = shelf_view_of(&e, None);
        assert_eq!((v.state, v.risk), (ShelfState::Blocked, ShelfRisk::Harmful));
        assert!(v.sorts_last() && !v.can_load() && v.can_override(), "a blocked book is chained: only the typed override moves it");
        assert_eq!(v.findings[0].text.as_ref(), "curl | sh in scripts/setup.sh", "the block reason comes first");
        assert_eq!(v.commands[0].as_ref(), "/sketchy:run");
        e = entry("held", SkillState::Held, SkillRisk::Caution);
        let v = shelf_view_of(&e, None);
        assert!(v.can_approve() && v.can_deny());
        assert_eq!(v.findings.len(), 1, "a count of findings reads as one note until the detail arrives");
        e.tampered = true;
        e.state = SkillState::Loaded;
        assert_eq!(shelf_view_of(&e, None).findings[0].severity, ShelfRisk::Harmful, "a loaded skill changed on disk is flagged");
        assert_eq!(folder_source("skills/x"), "./skills/x");
        assert_eq!(folder_source(" ./skills/x "), "./skills/x");
        assert_eq!(folder_source("/abs"), "/abs");
        assert!(matches!(mlc_ui_state::source_hint(&folder_source("acme/pdf")), SourceHint::Folder(_)), "a Folder tab never turns into owner/repo");
    }
}
