//! The delivery panel and the queue strip: how a message from this room is
//! delivered (one by one here, a copy to each agent, a route through agents,
//! or one agent's chat) and the room's queue, over the store's queue
//! (`AppStore::enqueue`, `pause_queue`, `move_job`, `take_job`; client-side
//! and session-only, decision G5). Routes are per room and per widget.
use super::assist::Panel;
use super::*;
use mlc_ui_state::QueueJobId;

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Route {
    pub(super) mode: QueueMode,
    pub(super) targets: Vec<AgentId>,
}

impl Route {
    /// `{"mode", "targets"}` for `save_state` (`QueueMode` isn't serde).
    pub(super) fn to_json(&self) -> Value {
        let mode = match self.mode {
            QueueMode::Serial => "serial",
            QueueMode::Parallel => "parallel",
            QueueMode::Route => "route",
            QueueMode::ByAgent => "by_agent",
        };
        json!({ "mode": mode, "targets": self.targets })
    }

    /// The route saved by [`Self::to_json`]; `None` for Serial (the default)
    /// or anything else.
    pub(super) fn from_json(value: &Value) -> Option<Route> {
        let mode = match value.get("mode")?.as_str()? {
            "parallel" => QueueMode::Parallel,
            "route" => QueueMode::Route,
            "by_agent" => QueueMode::ByAgent,
            _ => return None,
        };
        let mut targets: Vec<AgentId> = serde_json::from_value(value.get("targets")?.clone()).ok()?;
        if mode == QueueMode::ByAgent {
            targets.truncate(1);
        }
        Some(Route { mode, targets })
    }

    fn select(&mut self, target: AgentId) {
        if self.mode == QueueMode::ByAgent {
            self.targets = vec![target]
        } else if self.targets.contains(&target) {
            self.targets.retain(|id| *id != target);
        } else {
            self.targets.push(target);
        }
    }
}

const MODES: [QueueMode; 4] = [QueueMode::Serial, QueueMode::Parallel, QueueMode::Route, QueueMode::ByAgent];

fn label(mode: QueueMode) -> (&'static str, &'static str, &'static str) {
    match mode {
        QueueMode::Serial => (ic::CLOCK, "One by one", "Send in order here. Each message waits for the previous reply."),
        QueueMode::Parallel => (ic::FORK, "Parallel", "Send a copy to each selected agent in their own chat."),
        QueueMode::Route => (ic::PROCESS_TREE, "Route", "Select in order. Each agent gets the previous reply and your prompt."),
        QueueMode::ByAgent => (ic::AGENT, "By agent", "Send to one agent’s chat. Other agents can work independently."),
    }
}

impl ChatWidget {
    /// The composer's placeholder: the room, or where the route sends to.
    pub(in crate::chat) fn refresh_placeholder(&mut self, cx: &mut Context<Self>) {
        let placeholder = match self.room {
            None if self.pin_deleted() => "This conversation was deleted".to_string(),
            None => "Select a channel to chat".to_string(),
            Some(room) => {
                let store = self.store.read(cx);
                let route = self.compose.route(room);
                match route.mode {
                    QueueMode::Serial => format!("Message {}", store.room_title(room)),
                    _ if route.targets.is_empty() => "Choose a recipient in Delivery".to_string(),
                    QueueMode::Parallel => crate::model::truncate_chars(&format!("Send to {}", self.target_names(&route.targets, route.mode, cx)), 46),
                    QueueMode::Route => crate::model::truncate_chars(&format!("Route via {}", self.target_names(&route.targets, route.mode, cx)), 46),
                    QueueMode::ByAgent => self.delivery_agent(cx).map_or_else(
                        || "Choose a recipient in Delivery".into(),
                        |a| crate::model::truncate_chars(&format!("Message {} in {}", a.spec.name, store.room_title(a.room)), 46),
                    ),
                }
            }
        };
        if self.placeholder != placeholder {
            self.placeholder = placeholder.clone();
            self.composer.update(cx, |c, cx| c.set_placeholder(placeholder, cx));
        }
    }

    /// Route targets that are gone (removed, or moved to another project) are dropped.
    ///
    /// Only once the store's lists are loaded (a route restored from
    /// `save_state` waits for them): a room or agent that isn't listed yet is
    /// not gone.
    pub(in crate::chat) fn retain_live_targets(&mut self, cx: &App) {
        let store = self.store.read(cx);
        if !crate::chat::lists_loaded(store) {
            return;
        }
        self.compose.routes.retain(|room, route| {
            let category = store.category_of_room(*room);
            route.targets.retain(|id| store.agents.get(id).is_some_and(|a| Some(a.category) == category));
            category.is_some()
        });
    }

    /// The agent the model picker edits: the room's agent, or the single
    /// recipient of a non-Serial route.
    pub(super) fn delivery_agent<'a>(&self, cx: &'a App) -> Option<&'a AgentInfo> {
        let room = self.room?;
        let store = self.store.read(cx);
        match self.compose.routes.get(&room) {
            Some(r) if r.mode != QueueMode::Serial => {
                let [id] = r.targets.as_slice() else { return None };
                // Stopped or finished: no longer a recipient (as in `recipients`).
                store.agents.get(id).filter(|a| a.state.lifecycle() != Lifecycle::Offline)
            }
            _ => store.agent_in_room(room),
        }
    }

    /// Follow the store's queue for the shown room. Returns whether what is
    /// drawn changed (the queue revision moves for every room).
    pub(in crate::chat) fn sync_queue(&mut self, cx: &App) -> bool {
        let store = self.store.read(cx);
        let revision = store.queue_revision();
        let view = &mut self.compose.queue;
        if view.room == self.room && view.revision == Some(revision) {
            return false;
        }
        view.revision = Some(revision);
        let (snapshot, latest) = match self.room {
            Some(room) => (store.queue(room), store.latest_delivery(room).cloned()),
            None => Default::default(),
        };
        let changed = view.room != self.room || view.snapshot != snapshot || view.latest != latest;
        view.room = self.room;
        view.snapshot = snapshot;
        view.latest = latest;
        changed
    }

    /// The shown room's queue (as of the last store change).
    pub(super) fn queue_snapshot(&self) -> Option<&QueueSnapshot> {
        let room = self.room?;
        (self.compose.queue.room == Some(room)).then_some(&self.compose.queue.snapshot)
    }

    /// Jobs queued from this widget's room (running steps included).
    pub fn queued_messages(&self) -> Vec<String> { self.queue_snapshot().map(|q| q.jobs.iter().map(|j| j.text.clone()).collect()).unwrap_or_default() }

    /// Open or close the delivery panel (⌘⇧D).
    pub fn toggle_delivery(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.room.is_some() {
            self.toggle_popover(Panel::Queue, window, cx);
        }
    }

    /// Whether the delivery panel is open.
    pub fn is_delivery_open(&self) -> bool { self.compose.popover.panel == Some(Panel::Queue) }

    /// Choose how messages from the shown room are delivered. Switching mode
    /// picks its default recipients: every agent of the project (Parallel),
    /// the room's agent or the first one (By agent), none (Route, Serial).
    pub fn set_delivery_mode(&mut self, mode: QueueMode, cx: &mut Context<Self>) {
        let Some(room) = self.room else { return };
        let store = self.store.read(cx);
        let all: Vec<AgentId> = self.recipients(room, cx).iter().map(|a| a.id).collect();
        let here = store.agent_in_room(room).map(|a| a.id).filter(|id| all.contains(id));
        let r = self.compose.routes.entry(room).or_default();
        if r.mode == mode {
            return;
        }
        r.mode = mode;
        r.targets = match mode {
            QueueMode::Parallel => all,
            QueueMode::ByAgent => here.or_else(|| all.first().copied()).into_iter().collect(),
            _ => vec![],
        };
        if mode == QueueMode::Serial {
            self.compose.routes.remove(&room);
        }
        self.error = None;
        self.refresh_placeholder(cx);
        cx.notify();
    }

    /// Add `agent` to the route's recipients, or take it out (By agent: replace).
    pub fn toggle_recipient(&mut self, agent: AgentId, cx: &mut Context<Self>) {
        let Some(room) = self.room else { return };
        let r = self.compose.routes.entry(room).or_default();
        if r.mode == QueueMode::Serial {
            return;
        }
        r.select(agent);
        self.error = None;
        self.refresh_placeholder(cx);
        cx.notify();
    }

    /// How the shown room delivers and to whom.
    pub fn delivery_route(&self) -> (QueueMode, Vec<AgentId>) {
        let route = self.room.map(|r| self.compose.route(r)).unwrap_or_default();
        (route.mode, route.targets)
    }

    /// Agents a route can go through: those of the project that aren't
    /// offline (stopped or finished), the room's own first.
    fn recipients<'a>(&self, room: Room, cx: &'a App) -> Vec<&'a AgentInfo> {
        let store = self.store.read(cx);
        let category = store.category_of_room(room);
        let mut agents = store.agents_sorted(category);
        agents.retain(|a| a.state.lifecycle() != Lifecycle::Offline && Some(a.category) == category);
        agents.sort_by_key(|a| (a.room != room, a.spec.name.to_lowercase()));
        agents
    }

    fn show_result(&mut self, room: Room, cx: &mut Context<Self>) {
        self.compose.popover.close();
        if self.pinned.is_some() {
            self.set_pinned_room(Some(room), cx)
        } else {
            self.store.update(cx, |s, cx| s.select_room(Some(room), cx));
        }
        self.list.set_follow_mode(gpui::FollowMode::Tail);
        cx.notify();
    }

    /// A waiting job goes back to the editor with its route and attachments.
    pub fn return_job_to_editor(&mut self, id: QueueJobId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(room) = self.room else { return };
        let Some(job) = self.store.update(cx, |s, cx| s.take_job(room, id, cx)) else { return };
        if job.mode == QueueMode::Serial {
            self.compose.routes.remove(&room);
        } else {
            self.compose.routes.insert(room, Route { mode: job.mode, targets: job.targets.clone() });
        }
        let missing = self.readd_attachments(&job.attachments, cx);
        if missing > 0 {
            self.error = Some(format!("{missing} attachment(s) of the queued message could not be restored"));
        }
        self.refresh_placeholder(cx);
        // As written, before anything typed since (like a failed send).
        self.restore_unsent(&job.text, cx);
        self.compose.popover.close();
        window.focus(&self.composer.focus_handle(cx), cx);
        cx.notify();
    }

    fn target_names(&self, ids: &[AgentId], mode: QueueMode, cx: &App) -> String {
        let store = self.store.read(cx);
        if ids.is_empty() {
            return if mode == QueueMode::Serial { "This chat" } else { "Choose agents" }.into();
        }
        ids.iter()
            .map(|id| store.agents.get(id).map_or("Unavailable", |a| a.spec.name.as_str()))
            .collect::<Vec<_>>()
            .join(if mode == QueueMode::Route { " → " } else { ", " })
    }

    fn pause_button(&self, room: Room, paused: bool, compact: bool, cx: &Context<Self>) -> Stateful<Div> {
        let c = &cx.theme().colors;
        let name = if paused { "Resume" } else { "Pause" };
        control(if compact { "queue-toggle-quick" } else { "queue-toggle" }, format!("{name} queue"), cx)
            .h(px(28.))
            .rounded_full()
            .text_size(cx.theme().metrics.text_xs)
            .aria_selected(paused)
            .when(paused, |d| d.bg(c.accent_subtle).text_color(c.accent))
            .child(icon(if paused { ic::PLAY } else { ic::PAUSE }).text_size(px(15.)))
            .when(!compact, |d| d.child(name))
            .tooltip(Tooltip::text(if paused { "Resume queued messages" } else { "Hold pending messages" }))
            .on_click(cx.listener(move |this, _, _, cx| this.store.update(cx, |s, cx| s.pause_queue(room, !paused, cx))))
    }

    /// The strip above the card while the queue is in use.
    pub(super) fn queue_summary(&self, q: &QueueSnapshot, route: &Route, cx: &Context<Self>) -> AnyElement {
        let Some(room) = self.room else { return div().into_any_element() };
        let c = &cx.theme().colors;
        let store = self.store.read(cx);
        let (glyph, mode, _) = label(route.mode);
        let targets = self.target_names(&route.targets, route.mode, cx);
        let waiting = q.jobs.iter().filter(|j| !j.running).count();
        let active = q.jobs.len() - waiting;
        let approvals = q
            .jobs
            .iter()
            .filter(|j| j.targets.first().and_then(|id| store.agents.get(id)).is_some_and(|agent| matches!(agent.state, AgentState::AwaitingPermission { .. })))
            .count();
        let mut status = Vec::new();
        if approvals > 0 {
            status.push(format!("Approval · {approvals}"))
        }
        if q.paused {
            status.push("Paused".into())
        }
        if active > 0 && (approvals == 0 || !self.compact_header) {
            status.push(format!("{active} active"))
        }
        if waiting > 0 && (approvals == 0 || !self.compact_header) {
            status.push(format!("{waiting} queued"))
        }
        let name = if route.mode == QueueMode::Serial { mode.into() } else { format!("{mode}  ·  {targets}") };
        let latest = self.compose.queue.latest.as_ref().filter(|d| q.jobs.is_empty() && d.room != room && route.mode != QueueMode::Serial);
        row()
            .w_full()
            .gap(px(5.))
            .mb(px(7.))
            .text_size(cx.theme().metrics.text_xs)
            .child(
                control("outbox-status", "View delivery and queue", cx)
                    .flex_1()
                    .min_w_0()
                    .gap(px(8.))
                    .bg(c.surface)
                    .rounded(px(12.))
                    .px(px(10.))
                    .child(icon(glyph).text_color(c.accent))
                    .tooltip(Tooltip::with_meta(name.clone(), keys::label(DELIVERY_KEYS)))
                    .child(div().flex_1().min_w_0().truncate().text_color(c.text).font_weight(FontWeight::MEDIUM).child(name))
                    .child(div().truncate().text_color(if q.paused || approvals > 0 { c.warning } else { c.text_muted }).child(status.join("  ·  ")))
                    .child(icon(ic::CARET_UP).text_size(px(12.)))
                    .on_click(cx.listener(|this, _, w, cx| this.toggle_popover(Panel::Queue, w, cx))),
            )
            .when_some(latest, |row, d| {
                let dest = d.room;
                let name = self.target_names(&[d.agent], QueueMode::ByAgent, cx);
                row.child(
                    control("latest-delivery", "Go to latest reply", cx)
                        .max_w(px(156.))
                        .bg(c.accent_subtle)
                        .text_color(c.accent)
                        .child(icon(if d.failed { ic::WARNING } else { ic::CHECK }).text_size(px(14.)))
                        .child(div().min_w_0().truncate().child(name))
                        .child(icon(ic::EXTERNAL).text_size(px(14.)))
                        .on_click(cx.listener(move |this, _, _, cx| this.show_result(dest, cx))),
                )
            })
            .child(self.pause_button(room, q.paused, true, cx))
            .into_any_element()
    }

    /// The delivery panel: mode, recipients, the queue and recent replies.
    pub(super) fn queue_panel(&self, q: &QueueSnapshot, height: Pixels, cx: &Context<Self>) -> AnyElement {
        let Some(room) = self.room else { return div().into_any_element() };
        let t = cx.theme();
        let c = &t.colors;
        let store = self.store.read(cx);
        let route = self.compose.route(room);
        let agents = self.recipients(room, cx);
        let head = row()
            .h(px(53.))
            .px(px(14.))
            .flex_none()
            .gap(px(9.))
            .child(icon(ic::PROCESS_TREE).text_color(c.accent).text_size(px(19.)))
            .child(div().text_size(t.metrics.text_base).font_weight(FontWeight::SEMIBOLD).child("Delivery"))
            .child(space())
            .child(self.pause_button(room, q.paused, false, cx))
            .child(control("queue-close", "Close delivery", cx).child(icon(ic::CLOSE)).on_click(cx.listener(|this, _, w, cx| {
                this.compose.popover.close();
                w.focus(&this.composer.focus_handle(cx), cx);
                cx.notify()
            })));
        let mut modes = row().w_full().flex_none().p(px(4.)).bg(c.background).rounded(px(13.)).gap(px(2.));
        for (i, mode) in MODES.into_iter().enumerate() {
            let (glyph, name, hint) = label(mode);
            let active = route.mode == mode;
            modes = modes.child(
                control(("delivery-mode", i), name, cx)
                    .min_w_0()
                    .flex_1()
                    .px(px(3.))
                    .text_size(t.metrics.text_xs)
                    .rounded(px(10.))
                    .aria_selected(active)
                    .when(active, |d| d.bg(c.elevated).text_color(c.text).shadow_sm())
                    .child(icon(glyph).text_size(px(15.)).when(active, |d| d.text_color(c.accent)))
                    .child(div().truncate().child(name))
                    .tooltip(Tooltip::text(hint))
                    .on_click(cx.listener(move |this, _, _, cx| this.set_delivery_mode(mode, cx))),
            );
        }
        let mut body = column()
            .id("delivery-options")
            .overflow_y_scroll()
            .max_h(height - px(61.))
            .px(px(12.))
            .pb(px(12.))
            .child(modes)
            .child(div().px(px(5.)).py(px(10.)).text_color(c.text_muted).line_height(px(19.)).child(label(route.mode).2));
        if route.mode != QueueMode::Serial {
            if agents.is_empty() {
                body = body.child(div().p(px(8.)).text_color(c.warning).child("Add an agent to this project first."));
            }
            for (i, a) in agents.iter().enumerate() {
                let id = a.id;
                let rank = route.targets.iter().position(|t| *t == id);
                let chosen = rank.is_some();
                let pending = matches!(a.state, AgentState::AwaitingPermission { .. });
                let mark = if let Some(index) = rank
                    && route.mode == QueueMode::Route
                {
                    div().text_size(t.metrics.text_xs).font_weight(FontWeight::SEMIBOLD).child((index + 1).to_string())
                } else {
                    icon(if chosen { ic::CHECK_BOX } else { ic::BOX })
                };
                body = body.child(
                    control(("recipient", i), format!("Select {}", a.spec.name), cx)
                        .w_full()
                        .h(px(40.))
                        .gap(px(10.))
                        .px(px(9.))
                        .aria_selected(chosen)
                        .child(row().w(px(21.)).justify_center().text_color(if chosen { c.accent } else { c.text_muted }).child(mark))
                        .child(row().flex_none().justify_center().child(provider_icon(&a.spec.provider, 18., cx)))
                        .child(div().max_w(px(128.)).truncate().font_weight(FontWeight::MEDIUM).text_color(c.text).child(a.spec.name.clone()))
                        .child(div().flex_1().min_w_0().truncate().text_size(t.metrics.text_xs).child(store.room_title(a.room)))
                        .when(pending, |d| d.child(div().text_size(t.metrics.text_xs).text_color(c.warning).child("Approval needed")))
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_recipient(id, cx))),
                );
            }
        }
        body = body.child(
            row()
                .flex_none()
                .px(px(6.))
                .mt(px(8.))
                .h(px(37.))
                .gap(px(8.))
                .border_t_1()
                .border_color(c.border)
                .child(div().font_weight(FontWeight::SEMIBOLD).child(format!("Queue  ·  {}", q.jobs.len())))
                .child(space())
                .child(div().text_size(t.metrics.text_xs).text_color(if q.paused { c.warning } else { c.text_muted }).child(if q.paused { "Paused" } else { "Automatic" })),
        );
        if q.jobs.is_empty() {
            body = body.child(div().rounded(px(11.)).px(px(12.)).py(px(12.)).bg(c.background).text_color(c.text_muted).child(if q.paused {
                "Send a draft to add it here. Resume when you’re ready."
            } else {
                "Queue is empty. Pause to collect drafts before sending."
            }));
        }
        let first_pending = q.jobs.iter().position(|j| !j.running);
        let last_pending = q.jobs.iter().rposition(|j| !j.running);
        let editor_free = self.composer.read(cx).is_empty() && self.assist.attachments.is_empty();
        for (i, j) in q.jobs.iter().enumerate() {
            let id = j.id;
            let target = j.targets.first().and_then(|id| store.agents.get(id));
            let waiting = target.is_some_and(|a| matches!(a.state, AgentState::AwaitingPermission { .. }));
            let status = if waiting {
                "Approval needed"
            } else if j.running {
                "Running"
            } else {
                "Queued"
            };
            let subtitle = format!("{status}  ·  {}  ·  {}", label(j.mode).1, self.target_names(&j.targets, j.mode, cx));
            let mut item = row()
                .id(("queue-job", i))
                .flex_none()
                .gap(px(3.))
                .px(px(7.))
                .h(px(59.))
                .mb(px(3.))
                .rounded(px(11.))
                .bg(c.background)
                .child(icon(if waiting {
                    ic::SHIELD
                } else if j.running {
                    ic::PULSE
                } else {
                    ic::CLOCK
                })
                .text_color(if waiting {
                    c.warning
                } else if j.running {
                    c.accent
                } else {
                    c.text_muted
                }))
                .child(
                    column()
                        .ml(px(5.))
                        .flex_1()
                        .min_w_0()
                        .gap(px(2.))
                        .child(div().truncate().child(j.text.lines().next().unwrap_or_default().to_owned()))
                        .child(div().truncate().text_size(t.metrics.text_xs).text_color(c.text_muted).child(subtitle)),
                );
            if let Some(agent) = target
                && (waiting || j.running)
            {
                let dest = agent.room;
                item = item.child(
                    control(("queue-open", i), "Go to conversation", cx)
                        .child(icon(ic::EXTERNAL))
                        .tooltip(Tooltip::text("Go to conversation"))
                        .on_click(cx.listener(move |this, _, _, cx| this.show_result(dest, cx))),
                );
            }
            if !j.running {
                for (up, glyph, name) in [(true, ic::UP, "Move up"), (false, ic::DOWN, "Move down")] {
                    if Some(i) == if up { first_pending } else { last_pending } {
                        continue;
                    }
                    item = item.child(
                        control((name, i), name, cx)
                            .w(px(27.))
                            .child(icon(glyph).text_size(px(15.)))
                            .tooltip(Tooltip::text(name))
                            .on_click(cx.listener(move |this, _, _, cx| this.store.update(cx, |s, cx| s.move_job(room, id, up, cx)))),
                    );
                }
                if editor_free {
                    item = item.child(
                        control(("queue-edit", i), "Return to editor", cx)
                            .w(px(28.))
                            .child(icon(ic::PENCIL))
                            .tooltip(Tooltip::text("Return to editor"))
                            .on_click(cx.listener(move |this, _, w, cx| this.return_job_to_editor(id, w, cx))),
                    );
                }
                item = item.child(
                    control(("queue-delete", i), "Remove from queue", cx)
                        .w(px(28.))
                        .child(icon(ic::TRASH))
                        .tooltip(Tooltip::text("Remove from queue"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.store.update(cx, |s, cx| s.remove_job(room, id, cx));
                        })),
                );
            }
            body = body.child(item);
        }
        if !q.recent.is_empty() {
            body = body.child(div().flex_none().px(px(6.)).pt(px(12.)).pb(px(4.)).text_size(t.metrics.text_xs).text_color(c.text_muted).child("Recent replies"));
            for (i, receipt) in q.recent.iter().enumerate() {
                let dest = receipt.room;
                let name = self.target_names(&[receipt.agent], QueueMode::ByAgent, cx);
                body = body.child(
                    control(("open-reply", i), format!("View reply from {name}"), cx)
                        .w_full()
                        .gap(px(9.))
                        .child(icon(if receipt.failed { ic::WARNING } else { ic::CHECK }).text_color(if receipt.failed { c.warning } else { c.accent }))
                        .child(div().truncate().max_w(px(126.)).text_color(c.text).child(name))
                        .child(div().flex_1().min_w_0().truncate().child(store.room_title(dest)))
                        .child(icon(ic::EXTERNAL))
                        .on_click(cx.listener(move |this, _, _, cx| this.show_result(dest, cx))),
                );
            }
        }
        column().min_h_0().child(head).child(body).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{AgentId, QueueMode, Route};
    #[test]
    fn route_order_is_explicit_and_agent_mode_replaces() {
        let (a, b) = (AgentId::new(), AgentId::new());
        let mut r = Route { mode: QueueMode::Route, targets: vec![] };
        for id in [b, a, b, b] {
            r.select(id)
        }
        assert_eq!(r.targets, [a, b]);
        r.mode = QueueMode::ByAgent;
        r.select(b);
        assert_eq!(r.targets, [b]);
    }
}
