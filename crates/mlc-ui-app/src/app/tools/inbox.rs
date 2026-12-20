//! Approvals (`"approvals"`: pending permission requests across projects) and
//! the delivery queue (`"outbox"`: queued messages of every conversation).
//!
//! Entry point: [`register`] (from `tools::register`). Approvals read the
//! store's real permissions and answer them with `resolve_permission`
//! ("Allow once" / "Deny"; "Always allow" lives in the chat and the agents
//! panel). The outbox reads the client delivery queue (`active_queues`) and
//! edits it with `pause_queue`, `move_job` and `remove_job`; recent replies
//! come from each conversation's `QueueSnapshot::recent`.
//!
//! Both re-render only when what they show can have changed: approvals on
//! the store's `meta_revision` (permissions, agents, selection), the outbox
//! also on `queue_revision`. Streamed message text never re-renders them.
//!
//! Approval timeouts (docs/specs/autonomy.md §5.5): a request with a deadline
//! says "If you don't answer by 4:12 pm (27 min): **Allow once**" and offers
//! **Wait for me** (`Request::WaitForMe`, which removes that one deadline);
//! without a deadline it says "Recommended: Allow once". The recommended
//! button is the highlighted one. While a deadline is pending the list
//! re-renders once a minute, and once a second in the last minute.
use gpui::{
    AnyElement, App, AppContext as _, Context, Div, Entity, FocusHandle, FontWeight, IntoElement, Render, SharedString, Subscription, Task,
    Window, div, prelude::*, px,
};
use mlc_protocol::decision::{PromptRef, Recommended, timeout_text};
use mlc_protocol::{Millis, PermissionId, PermissionScope, PermissionSubject, Request, Room};
use mlc_ui_kit::{Button, ButtonSize, IconButton, icons};
use mlc_ui_state::{AppStore, QueueJobId, QueueMode, StoreEvent};
use mlc_ui_theme::{ActiveTheme as _, keys};
use mlc_ui_workspace::{AnyWidget, Widget, WidgetRegistry};

use super::{column, panel, row};

/// Register the `approvals` and `outbox` widget kinds.
pub(super) fn register(registry: &mut WidgetRegistry) {
    for (kind, title, glyph) in [("approvals", "Approvals", icons::SHIELD), ("outbox", "Delivery queue", icons::PROCESS_TREE)] {
        registry.register(kind, title, move |_, _, cx| AnyWidget::new(cx.new(|cx| Inbox::new(kind, title, glyph, cx))));
    }
}

/// What a re-render depends on (see the module docs).
fn revisions(kind: &str, s: &AppStore) -> (u64, u64) {
    (s.meta_revision, if kind == "outbox" { s.queue_revision() } else { 0 })
}

struct Inbox {
    store: Entity<AppStore>,
    kind: &'static str,
    title: &'static str,
    glyph: &'static str,
    /// Only the current project (else all projects).
    project_only: bool,
    focus: FocusHandle,
    scroll: gpui::ScrollHandle,
    seen: (u64, u64),
    _sub: Subscription,
    /// Re-renders the deadline chips while one is pending (approvals only).
    _tick: Option<Task<()>>,
}

impl Widget for Inbox {
    fn kind(&self) -> SharedString {
        self.kind.into()
    }
    fn title(&self, _: &App) -> SharedString {
        self.title.into()
    }
    fn icon(&self, _: &App) -> Option<SharedString> {
        Some(self.glyph.into())
    }
    fn focus_handle(&self, _: &App) -> Option<FocusHandle> {
        Some(self.focus.clone())
    }
}

/// The request as one line of text (what the copy button copies).
fn subject(s: &PermissionSubject) -> String {
    match s {
        PermissionSubject::Command { command, .. } => command.clone(),
        PermissionSubject::Network { host } => format!("Connect to {host}"),
        PermissionSubject::WriteOutside { path } => format!("Write to {}", path.display()),
        PermissionSubject::Tool { name, input } => format!("{name}  {input}"),
    }
}

/// The deadline line of a request: ("If you don't answer by 4:12 pm (27 min):", "Allow once"), or without a
/// deadline ("Recommended:", "Allow once"). `None` when nothing is recommended and nothing will be decided.
pub(crate) fn deadline_text(deadline: Option<Millis>, recommended: Option<&Recommended>, now_ms: Millis, now: &mlc_protocol::when::jiff::Zoned) -> Option<(String, String)> {
    let label = recommended.map(Recommended::label);
    match deadline {
        Some(at) => {
            let label = label.unwrap_or("Deny");
            let by = mlc_protocol::when::describe_at(at as i64, now);
            let by = by.strip_prefix("today at ").map(str::to_string).unwrap_or(by);
            let left = timeout_text::left(at.saturating_sub(now_ms));
            let chip = timeout_text::chip(&by, &left, label);
            // The label is drawn bold on its own.
            let lead = chip.strip_suffix(&format!("**{label}**")).unwrap_or(&chip).trim_end().to_string();
            Some((lead, label.to_string()))
        }
        None => label.map(|l| ("Recommended:".to_string(), l.to_string())),
    }
}

fn mode_label(mode: QueueMode) -> &'static str {
    match mode {
        QueueMode::Serial => "One by one",
        QueueMode::Route => "In sequence",
        QueueMode::ByAgent => "By agent",
        QueueMode::Parallel => "Parallel",
    }
}

impl Inbox {
    fn new(kind: &'static str, title: &'static str, glyph: &'static str, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let seen = revisions(kind, store.read(cx));
        let sub = cx.observe(&store, |this: &mut Self, store, cx| {
            let now = revisions(this.kind, store.read(cx));
            if now != this.seen {
                this.seen = now;
                cx.notify();
            }
        });
        let tick = (kind == "approvals").then(|| {
            cx.spawn(async move |this, cx| {
                loop {
                    let Ok(wait) = this.update(cx, |inbox, cx| {
                        let deadlines: Vec<Millis> = inbox.store.read(cx).pending_permissions(None).iter().filter_map(|p| p.deadline_ms).collect();
                        let wait = crate::app::status::deadline_tick(&deadlines, mlc_protocol::now_ms());
                        if !deadlines.is_empty() {
                            cx.notify();
                        }
                        wait
                    }) else {
                        return;
                    };
                    cx.background_executor().timer(wait).await;
                }
            })
        });
        Inbox {
            store,
            kind,
            title,
            glyph,
            project_only: false,
            focus: cx.focus_handle(),
            scroll: gpui::ScrollHandle::new(),
            seen,
            _sub: sub,
            _tick: tick,
        }
    }

    /// "Wait for me": remove this request's deadline.
    fn wait_for_me(&mut self, id: PermissionId, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| s.call(Request::WaitForMe { prompt: PromptRef::Permission(id) }, cx)).detach();
    }

    fn change_scope(&mut self, project_only: bool, cx: &mut Context<Self>) {
        self.project_only = project_only;
        self.scroll.set_offset(Default::default());
        cx.notify();
    }

    /// Home / End / Page Up / Page Down / arrows scroll the list.
    fn navigate(&mut self, ev: &gpui::KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        if ev.keystroke.modifiers.modified() {
            return;
        }
        let row = cx.theme().metrics.row_height;
        let page = (self.scroll.bounds().size.height - row).max(row);
        let max = self.scroll.max_offset().y;
        let current = -self.scroll.offset().y;
        let next = match ev.keystroke.key.as_str() {
            "home" => px(0.),
            "end" => max,
            "pageup" => current - page,
            "pagedown" => current + page,
            "up" => current - row,
            "down" => current + row,
            _ => return,
        };
        self.scroll.set_offset(gpui::point(px(0.), -next.clamp(px(0.), max)));
        w.refresh();
        cx.stop_propagation();
    }

    /// Show `room`'s chat (re-revealed when it already is the selection).
    fn open(&self, room: Room, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| {
            if s.selected_room == Some(room) {
                cx.emit(StoreEvent::SelectionChanged(Some(room)));
            } else {
                s.select_room(Some(room), cx)
            }
        })
    }

    /// Answer a permission request once (allow or deny).
    fn resolve(&mut self, id: PermissionId, allow: bool, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| s.resolve_permission(id, allow, PermissionScope::Once, None, cx)).detach();
    }

    fn pause(&mut self, room: Room, paused: bool, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| s.pause_queue(room, paused, cx));
    }

    fn move_job(&mut self, room: Room, id: QueueJobId, earlier: bool, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| s.move_job(room, id, earlier, cx));
    }

    fn remove_job(&mut self, room: Room, id: QueueJobId, cx: &mut Context<Self>) {
        self.store.update(cx, |s, cx| s.remove_job(room, id, cx));
    }

    /// The project shown when scoped to one.
    fn project(&self, cx: &App) -> Option<mlc_protocol::CategoryId> {
        mlc_ui_chat::effective_category(self.store.read(cx), None)
    }

    /// Pending requests in view, oldest first.
    #[cfg(test)]
    fn requests(&self, cx: &App) -> Vec<PermissionId> {
        let s = self.store.read(cx);
        let project = self.project(cx);
        s.pending_permissions(None).into_iter().filter(|p| !self.project_only || project == Some(p.category)).map(|p| p.id).collect()
    }

    /// The header of a card: the conversation (with its project when showing
    /// all projects) and a button that opens it.
    fn card(&self, room: Room, ix: usize, cx: &Context<Self>) -> Div {
        let s = self.store.read(cx);
        let name = s.category_of_room(room).and_then(|id| s.category(id)).map(|p| p.name.as_str()).unwrap_or("Workspace");
        let t = cx.theme();
        let label = if self.project_only { s.room_title(room) } else { format!("{name}  /  {}", s.room_title(room)) };
        column()
            .flex_none()
            .when(ix > 0, |d| d.pt(px(12.)).border_t_1().border_color(t.colors.border))
            .gap(px(10.))
            .child(
                row()
                    .child(div().flex_1().min_w_0().truncate().text_size(t.metrics.text_sm).text_color(t.colors.text_muted).child(label.clone()))
                    .child(
                        IconButton::new("source", icons::EXTERNAL)
                            .size(ButtonSize::Sm)
                            .tooltip(format!("Open {label}"))
                            .on_click(cx.listener(move |this, _, _, cx| this.open(room, cx))),
                    ),
            )
    }

    fn approvals(&self, cx: &Context<Self>) -> Vec<AnyElement> {
        let s = self.store.read(cx);
        let t = cx.theme();
        let c = &t.colors;
        let project = self.project(cx);
        let mut cards = Vec::new();
        // Notices, not cards (autonomy.md §3.7): a goal that paused (no progress, out of credit, the hourly cap).
        let mut paused: Vec<_> = s
            .agents
            .values()
            .filter(|a| !self.project_only || project == s.category_of_room(a.room))
            .filter_map(|a| s.goal_of(a.id).filter(|w| matches!(w.state, mlc_protocol::watch::WatchState::Paused { .. })).map(|w| (a.room, a.spec.name.clone(), w.id, w.state.clone())))
            .collect();
        paused.sort_by_key(|(_, _, id, _)| *id);
        for (room, name, watch, state) in paused {
            let why = match &state {
                mlc_protocol::watch::WatchState::Paused { why } => why.clone(),
                _ => String::new(),
            };
            let card = self
                .card(room, cards.len(), cx)
                .child(
                    row()
                        .child(div().font_family(icons::FONT).text_color(c.warning).child(icons::CLOCK))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .debug_selector(move || format!("goal-paused-{}", watch.0))
                                .child(format!("@{name}'s goal is paused: {why}.")),
                        ),
                )
                .child(row().child(Button::subtle("goal-resume", "Resume goal").size(ButtonSize::Sm).on_click(cx.listener(move |this, _, _, cx| {
                    this.store.update(cx, |s, cx| s.watch_resume(watch, cx)).detach();
                }))));
            cards.push(card.id(SharedString::from(format!("goal-notice-{}", watch.0))).into_any_element());
        }
        // The same request asked again by one agent is one card (the gate joins them).
        let mut seen = std::collections::HashSet::new();
        for p in s.pending_permissions(None) {
            if self.project_only && project != Some(p.category) {
                continue;
            }
            if !seen.insert((p.agent, p.signature.as_str())) {
                continue;
            }
            let Some(agent) = s.agents.get(&p.agent) else { continue };
            let id = p.id;
            let request = subject(&p.subject);
            let cwd = match &p.subject {
                PermissionSubject::Command { cwd, .. } => Some(cwd.display().to_string()),
                _ => None,
            };
            let card = self
                .card(agent.room, cards.len(), cx)
                .child(
                    row()
                        .child(div().font_family(icons::FONT).text_color(c.warning).child(icons::SHIELD))
                        .child(div().flex_1().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(agent.spec.name.clone())),
                )
                .when(!p.reason.is_empty(), |d| d.child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(p.reason.clone())))
                .child(
                    row()
                        .items_start()
                        .pl(px(10.))
                        .pr(px(4.))
                        .py(px(6.))
                        .bg(c.code_bg)
                        .rounded(t.metrics.radius_sm)
                        .child(
                            div()
                                .id("permission-body")
                                .flex_1()
                                .min_w_0()
                                .pt(px(4.))
                                .overflow_x_scroll()
                                .font_family(t.fonts.mono.clone())
                                .text_size(t.metrics.text_sm)
                                .child(request.clone()),
                        )
                        .child(
                            IconButton::new("copy-request", icons::COPY)
                                .size(ButtonSize::Sm)
                                .tooltip("Copy request")
                                .on_click(move |_, _, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(request.clone()))),
                        ),
                )
                .when_some(cwd, |d, path| {
                    d.child(
                        row()
                            .text_color(c.text_muted)
                            .text_size(t.metrics.text_xs)
                            .child(div().font_family(icons::FONT).text_size(t.metrics.text_base).child(icons::FOLDER))
                            .child(div().flex_1().min_w_0().truncate().text_ellipsis_middle().child(path.clone()))
                            .child(
                                IconButton::new("copy-workdir", icons::COPY)
                                    .size(ButtonSize::Sm)
                                    .tooltip(format!("Copy folder · {path}"))
                                    .on_click(move |_, _, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(path.clone()))),
                            ),
                    )
                })
                .when_some(deadline_text(p.deadline_ms, p.recommended.as_ref(), mlc_protocol::now_ms(), &mlc_protocol::when::local(mlc_protocol::now_ms())), |d, (lead, label)| {
                    let timed = p.deadline_ms.is_some();
                    d.child(
                        row()
                            .flex_wrap()
                            .debug_selector(move || format!("deadline-{id}"))
                            .text_size(t.metrics.text_sm)
                            .text_color(if timed { c.warning } else { c.text_muted })
                            .child(div().font_family(icons::FONT).child(if timed { icons::CLOCK } else { icons::CHECK }))
                            .child(div().child(lead))
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(label))
                            .when(timed, |d| {
                                d.child(div().debug_selector(move || format!("wait-for-me-{id}")).child(
                                    Button::ghost("wait-for-me", "Wait for me")
                                        .size(ButtonSize::Sm)
                                        .tooltip("Keep this request open until you answer it")
                                        .on_click(cx.listener(move |this, _, _, cx| this.wait_for_me(id, cx))),
                                ))
                            }),
                    )
                })
                .child(row().flex_wrap().children([(true, "Allow once"), (false, "Deny")].into_iter().map(|(allow, label)| {
                    // The recommended answer is the highlighted one (Allow once when nothing is recommended).
                    let deny_recommended = matches!(p.recommended, Some(Recommended::Deny { .. }));
                    let button = if allow != deny_recommended { Button::primary(if allow { "allow" } else { "deny" }, label) } else { Button::subtle(if allow { "allow" } else { "deny" }, label) };
                    div().debug_selector(move || format!("{}-{id}", if allow { "allow" } else { "deny" })).child(button.size(ButtonSize::Sm).on_click(
                        cx.listener(move |this, _, window, cx| {
                            // The card goes away: keep the focus in the list.
                            window.focus(&this.focus, cx);
                            this.resolve(id, allow, cx);
                        }),
                    ))
                })));
            // Keep button state tied to a request when other requests disappear.
            cards.push(card.id(SharedString::from(format!("request-{id}"))).into_any_element());
        }
        cards
    }

    fn outbox(&self, cx: &Context<Self>) -> Vec<AnyElement> {
        let s = self.store.read(cx);
        let t = cx.theme();
        let c = &t.colors;
        let project = self.project(cx);
        let mut lanes = Vec::new();
        for (room, q) in s.active_queues() {
            if self.project_only && s.category_of_room(room) != project {
                continue;
            }
            let paused = q.paused;
            let lane_key = format!("lane-{}-{}", room.channel, room.thread.map(|t| t.to_string()).unwrap_or_default());
            let messages = if q.jobs.len() == 1 { "message" } else { "messages" };
            let mut card = self.card(room, lanes.len(), cx).child(
                row()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if paused { c.warning } else { c.accent })
                            .child(format!("{} · {} {messages}", if paused { "Paused" } else { "Active" }, q.jobs.len())),
                    )
                    .child(
                        div().debug_selector({
                            let key = lane_key.clone();
                            move || format!("{key}-pause")
                        }).child(
                            Button::subtle("pause-lane", if paused { "Resume" } else { "Pause" })
                                .icon(if paused { icons::PLAY } else { icons::PAUSE })
                                .size(ButtonSize::Sm)
                                .tooltip(if paused { "Resume deliveries from this conversation" } else { "Hold new deliveries from this conversation" })
                                .on_click(cx.listener(move |this, _, _, cx| this.pause(room, !paused, cx))),
                        ),
                    ),
            );
            let first = q.jobs.iter().position(|j| !j.running);
            let last = q.jobs.iter().rposition(|j| !j.running);
            for (position, job) in q.jobs.iter().enumerate() {
                let id = job.id;
                let mode = mode_label(job.mode);
                let names = job.targets.iter().filter_map(|id| s.agents.get(id)).map(|a| a.spec.name.as_str()).collect::<Vec<_>>().join(" → ");
                let dest = job.targets.first().and_then(|id| s.agents.get(id)).map(|a| a.room).unwrap_or(room);
                let (status, tint) = if job.running && s.room_needs_attention(dest) {
                    ("Needs review", c.warning)
                } else if job.running {
                    ("Running", c.accent)
                } else {
                    ("Waiting", c.text_muted)
                };
                let delivery = if names.is_empty() { mode.to_owned() } else { format!("{mode} · {names}") };
                let text = if job.text.trim().is_empty() && !job.attachments.is_empty() {
                    format!("{} attachment{}", job.attachments.len(), if job.attachments.len() == 1 { "" } else { "s" })
                } else {
                    job.text.clone()
                };
                card = card.child(
                    row()
                        .id(SharedString::from(format!("job-{}", id.0)))
                        .py(px(4.))
                        .child(
                            column()
                                .flex_1()
                                .gap(px(4.))
                                .child(div().line_clamp(2).child(text))
                                .child(
                                    row()
                                        .text_size(t.metrics.text_xs)
                                        .child(div().flex_none().text_color(tint).child(status))
                                        .child(div().flex_none().text_color(c.text_faint).child("·"))
                                        .child(div().flex_1().min_w_0().truncate().text_color(c.text_muted).child(delivery)),
                                ),
                        )
                        .when(!job.running && Some(position) != first, |d| {
                            let selector = format!("{lane_key}-job-{}-earlier", id.0);
                            d.child(
                                div().debug_selector(move || selector).child(
                                    IconButton::new("advance-job", icons::UP)
                                        .size(ButtonSize::Sm)
                                        .tooltip("Move earlier")
                                        .on_click(cx.listener(move |this, _, _, cx| this.move_job(room, id, true, cx))),
                                ),
                            )
                        })
                        .when(!job.running && Some(position) != last, |d| {
                            d.child(
                                IconButton::new("delay-job", icons::DOWN)
                                    .size(ButtonSize::Sm)
                                    .tooltip("Move later")
                                    .on_click(cx.listener(move |this, _, _, cx| this.move_job(room, id, false, cx))),
                            )
                        })
                        .when(!job.running, |d| {
                            d.child(
                                IconButton::new("remove-job", icons::TRASH)
                                    .size(ButtonSize::Sm)
                                    .tooltip("Remove from the queue")
                                    .on_click(cx.listener(move |this, _, _, cx| this.remove_job(room, id, cx))),
                            )
                        })
                        .child(
                            IconButton::new("visit-job", icons::CHAT)
                                .size(ButtonSize::Sm)
                                .tooltip("Open destination")
                                .on_click(cx.listener(move |this, _, _, cx| this.open(dest, cx))),
                        ),
                );
            }
            for (i, reply) in q.recent.iter().enumerate() {
                let dest = reply.room;
                let agent = s.agents.get(&reply.agent).map(|a| a.spec.name.as_str()).unwrap_or("Agent");
                card = card.child(
                    row()
                        .text_size(t.metrics.text_sm)
                        .child(div().flex_none().text_color(if reply.failed { c.danger } else { c.accent }).child(if reply.failed { "Failed" } else { "Replied" }))
                        .child(div().flex_1().min_w_0().truncate().child(format!("{agent}  ·  {}", s.room_title(dest))))
                        .child(
                            IconButton::new(("open-reply", i), icons::EXTERNAL)
                                .size(ButtonSize::Sm)
                                .tooltip(format!("Open reply from {agent}"))
                                .on_click(cx.listener(move |this, _, _, cx| this.open(dest, cx))),
                        ),
                );
            }
            lanes.push(card.id(SharedString::from(lane_key)).into_any_element());
        }
        lanes
    }
}

impl Render for Inbox {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        let c = &t.colors;
        let project = self.project(cx);
        let s = self.store.read(cx);
        let scope = if self.project_only {
            project.and_then(|id| s.category(id)).map(|p| p.name.clone()).unwrap_or_else(|| "Current project".into())
        } else {
            "All projects".into()
        };
        let items = if self.kind == "approvals" { self.approvals(cx) } else { self.outbox(cx) };
        let empty = items.is_empty();
        panel(cx)
            .track_focus(&self.focus)
            .track_scroll(&self.scroll)
            .on_key_down(cx.listener(Self::navigate))
            .child(
                mlc_ui_kit::panel::context(scope, cx).child(
                    IconButton::new("project-scope", icons::PROJECT_OPTIONS)
                        .size(ButtonSize::Sm)
                        .selected(self.project_only)
                        .disabled(!self.project_only && project.is_none())
                        .tooltip(if self.project_only { "Show all projects" } else { "Only show this project" })
                        .on_click(cx.listener(|this, _, _, cx| this.change_scope(!this.project_only, cx))),
                ),
            )
            .children(items)
            .when(empty, |d| {
                let (title, detail) = if self.kind == "outbox" {
                    ("Queue is empty", format!("Press {} in a chat to schedule messages.", keys::label("secondary-shift-d")))
                } else {
                    ("No pending approvals", "Access requests will appear here.".to_owned())
                };
                d.child(
                    column()
                        .flex_none()
                        .items_center()
                        .gap(px(8.))
                        .py(px(32.))
                        .text_center()
                        .child(div().font_family(icons::FONT).text_color(c.text_muted).text_size(px(20.)).child(self.glyph))
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
                        .child(div().text_center().text_size(t.metrics.text_sm).text_color(c.text_muted).child(detail))
                        .when(self.project_only, |d| {
                            d.child(Button::subtle("inbox-show-all", "Show all projects").size(ButtonSize::Sm).on_click(cx.listener(|this, _, w, cx| {
                                this.change_scope(false, cx);
                                w.focus(&this.focus, cx);
                            })))
                        }),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tools::testing::{mock_store, pump};
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use mlc_protocol::{AgentState, ChangesetId, ChangesetInfo, Event};
    use std::cell::Cell;
    use std::rc::Rc;

    fn open<'a>(kind: &'static str, cx: &'a mut TestAppContext) -> (Entity<Inbox>, &'a mut VisualTestContext) {
        let (glyph, title) = if kind == "outbox" { (icons::PROCESS_TREE, "Delivery queue") } else { (icons::SHIELD, "Approvals") };
        let (inbox, vcx) = cx.add_window_view(|_, cx| Inbox::new(kind, title, glyph, cx));
        vcx.run_until_parked();
        (inbox, vcx)
    }

    /// Click the element tagged `selector` in the last frame.
    fn click(vcx: &mut VisualTestContext, selector: String) {
        vcx.run_until_parked();
        let bounds = vcx.debug_bounds(Box::leak(selector.clone().into_boxed_str())).unwrap_or_else(|| panic!("{selector} not rendered"));
        vcx.simulate_click(bounds.center(), Modifiers::none());
        vcx.run_until_parked();
    }

    /// The chip at 27 minutes, 59 seconds and 0 for a fixed clock, and the line without a deadline.
    #[test]
    fn deadline_lines() {
        use mlc_protocol::when::{in_zone, jiff::tz::TimeZone};
        // 2026-12-20 15:45:00 UTC.
        let now_ms: Millis = 1_797_781_500_000;
        let now = in_zone(now_ms, TimeZone::UTC);
        let at = now_ms + 27 * 60_000;
        let (lead, label) = deadline_text(Some(at), Some(&Recommended::AllowOnce), now_ms, &now).unwrap();
        assert_eq!((lead.as_str(), label.as_str()), ("If you don't answer by 4:12 pm (27 min):", "Allow once"));
        let (lead, _) = deadline_text(Some(at), Some(&Recommended::AllowOnce), at - 59_000, &now).unwrap();
        assert_eq!(lead, "If you don't answer by 4:12 pm (59 s):");
        let (lead, label) = deadline_text(Some(at), Some(&Recommended::Deny { instead: None }), at, &now).unwrap();
        assert_eq!((lead.as_str(), label.as_str()), ("If you don't answer by 4:12 pm (now):", "Deny"));
        // Tomorrow's deadline names the day.
        let (lead, _) = deadline_text(Some(now_ms + 12 * 3_600_000), Some(&Recommended::AllowOnce), now_ms, &now).unwrap();
        assert!(lead.starts_with("If you don't answer by tomorrow at 3:45 am"), "{lead}");
        assert_eq!(deadline_text(None, Some(&Recommended::AllowOnce), now_ms, &now), Some(("Recommended:".into(), "Allow once".into())));
        assert_eq!(deadline_text(None, None, now_ms, &now), None);
    }

    /// A request with a deadline shows the chip and "Wait for me".
    #[gpui::test]
    fn approvals_show_the_deadline(cx: &mut TestAppContext) {
        let (store, mock) = mock_store(cx);
        let (_inbox, vcx) = open("approvals", cx);
        let mut p = store.read_with(vcx, |s, _| s.pending_permissions(None)[0].clone());
        let id = p.id;
        assert!(vcx.debug_bounds(Box::leak(format!("wait-for-me-{id}").into_boxed_str())).is_none());
        p.deadline_ms = Some(mlc_protocol::now_ms() + 27 * 60_000);
        p.recommended = Some(Recommended::AllowOnce);
        mock.emit(Event::PermissionRequested(p));
        pump(vcx, &store, |s| s.pending_permissions(None).iter().any(|p| p.deadline_ms.is_some()));
        vcx.run_until_parked();
        assert!(vcx.debug_bounds(Box::leak(format!("deadline-{id}").into_boxed_str())).is_some(), "the chip is shown");
        assert!(vcx.debug_bounds(Box::leak(format!("wait-for-me-{id}").into_boxed_str())).is_some(), "Wait for me is offered");
    }

    /// A goal that paused is a notice in the inbox (autonomy.md §3.7), with Resume.
    #[gpui::test]
    fn a_paused_goal_is_a_notice(cx: &mut TestAppContext) {
        use mlc_protocol::watch::{Watch, WatchDo, WatchId, WatchKind, WatchOn, WatchState};
        let (store, mock) = mock_store(cx);
        let (_inbox, vcx) = open("approvals", cx);
        let (agent, category) = store.read_with(vcx, |s, _| {
            let p = s.pending_permissions(None)[0];
            (p.agent, p.category)
        });
        let mut goal = Watch {
            id: WatchId(41),
            kind: WatchKind::Goal,
            agent,
            category,
            on: WatchOn::AgentIdle,
            action: WatchDo::Nudge { text: None },
            goal: Some("finish the rig".into()),
            until_ms: None,
            made_by: mlc_protocol::Author::Human,
            created_ms: mlc_protocol::now_ms(),
            fires: 6,
            last_fired_ms: None,
            next_ms: None,
            stalls: 6,
            state: WatchState::Active,
            by_coordinator: false,
            tied_to: None,
            waited_on: vec![],
        };
        mock.emit(Event::WatchChanged(goal.clone()));
        pump(vcx, &store, |s| s.goal_of(agent).is_some());
        vcx.run_until_parked();
        assert!(vcx.debug_bounds("goal-paused-41").is_none(), "an active goal is no notice");
        goal.state = WatchState::Paused { why: "no progress after 6 nudges".into() };
        mock.emit(Event::WatchChanged(goal));
        pump(vcx, &store, |s| s.goal_of(agent).is_some_and(|w| matches!(w.state, WatchState::Paused { .. })));
        vcx.run_until_parked();
        assert!(vcx.debug_bounds("goal-paused-41").is_some(), "the notice is shown");
    }

    #[test]
    fn requests_read_as_one_line() {
        assert_eq!(subject(&PermissionSubject::Network { host: "crates.io".into() }), "Connect to crates.io");
        assert_eq!(subject(&PermissionSubject::WriteOutside { path: "/etc/hosts".into() }), "Write to /etc/hosts");
        assert_eq!(mode_label(QueueMode::Route), "In sequence");
    }

    /// "Allow once" on Bolt's seeded request answers it through the store;
    /// unrelated store changes don't re-render the list.
    #[gpui::test]
    fn approvals_resolve_a_mock_permission(cx: &mut TestAppContext) {
        let (store, mock) = mock_store(cx);
        let (inbox, vcx) = open("approvals", cx);
        let (id, bolt) = store.read_with(vcx, |s, _| {
            let p = s.pending_permissions(None)[0];
            (p.id, p.agent)
        });
        assert_eq!(inbox.read_with(vcx, |i, cx| i.requests(cx)), vec![id]);
        assert_eq!(store.read_with(vcx, |s, _| s.agents[&bolt].spec.name.clone()), "Bolt");

        let notified = Rc::new(Cell::new(0usize));
        let n = notified.clone();
        let _sub = vcx.update(|_, cx| cx.observe(&inbox, move |_, _| n.set(n.get() + 1)));
        let (category, rev) = store.read_with(vcx, |s, _| (s.agents[&bolt].category, s.revision));
        mock.emit(Event::Committed {
            category,
            changeset: ChangesetInfo {
                id: ChangesetId::from_hex(&"ab".repeat(32)).unwrap(),
                parents: vec![],
                author: mlc_protocol::Author::Human,
                branch: "main".into(),
                message: "unrelated".into(),
                created_ms: 1,
                files_changed: 1,
            },
        });
        pump(vcx, &store, |s| s.revision > rev);
        assert_eq!(notified.get(), 0, "re-rendered for a commit");

        click(vcx, format!("allow-{id}"));
        pump(vcx, &store, |s| s.permissions.is_empty());
        assert!(!matches!(store.read_with(vcx, |s, _| s.agents[&bolt].state.clone()), AgentState::AwaitingPermission { .. }));
        assert!(inbox.read_with(vcx, |i, cx| i.requests(cx)).is_empty());
        assert!(notified.get() > 0);
    }

    /// Jobs reorder within their conversation, the lane pauses and resumes,
    /// and waiting jobs can be removed.
    #[gpui::test]
    fn outbox_reorders_and_pauses(cx: &mut TestAppContext) {
        let (store, _mock) = mock_store(cx);
        let (inbox, vcx) = open("outbox", cx);
        // Bolt waits for a permission, so nothing is dispatched to it.
        let (room, bolt) = store.read_with(vcx, |s, _| {
            let bolt = s.agents.values().find(|a| a.spec.name == "Bolt").unwrap();
            (bolt.room, bolt.id)
        });
        store.update(vcx, |s, cx| {
            for text in ["first", "second", "third"] {
                s.enqueue(room, text.into(), vec![], QueueMode::ByAgent, vec![bolt], cx).unwrap();
            }
        });
        vcx.run_until_parked();
        let texts = |vcx: &mut VisualTestContext| store.read_with(vcx, |s, _| s.queue(room).jobs.iter().map(|j| j.text.clone()).collect::<Vec<_>>());
        assert_eq!(texts(vcx), ["first", "second", "third"]);
        let lane = format!("lane-{}-{}", room.channel, room.thread.map(|t| t.to_string()).unwrap_or_default());
        let third = store.read_with(vcx, |s, _| s.queue(room).jobs[2].id);

        click(vcx, format!("{lane}-job-{}-earlier", third.0));
        assert_eq!(texts(vcx), ["first", "third", "second"]);

        click(vcx, format!("{lane}-pause"));
        assert!(store.read_with(vcx, |s, _| s.is_queue_paused(room)));
        click(vcx, format!("{lane}-pause"));
        assert!(!store.read_with(vcx, |s, _| s.is_queue_paused(room)));

        inbox.update(vcx, |i, cx| i.remove_job(room, third, cx));
        assert_eq!(texts(vcx), ["first", "second"]);
    }
}
