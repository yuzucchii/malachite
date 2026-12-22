//! Goals, nudges and watches in [`super::MockSource`] (docs/specs/autonomy.md §2.2, §3), and "Wait for me" (§5.5), so
//! the agent header chips, `/goal`, `/nudge`, `/goals`, `/nudges` and the card countdowns work in `malachite --mock` and
//! in tests.
//!
//! * Requests answer like mlcd: `GoalSet` stores a goal (one per agent, the old one is ended), posts the goal in the
//!   agent's room and answers the watch; `NudgeSet` checks the timetable (English or cron, repeating, at least 5 minutes
//!   apart; none means every 10 minutes) and replaces the agent's old nudge; `GoalClear` / `NudgeOff` answer `Ok`
//!   (also when there was none); `WatchList`, `WatchAdd`, `WatchRemove`, `WatchPause`, `WatchResume`. Every change is
//!   an `Event::WatchChanged` / `WatchRemoved`.
//! * Nothing fires by itself: the mock never nudges. [`MockSource::fire_watch`] does it once (tests, previews): the
//!   nudge is posted in the agent's room as the system with the template, and `WatchFired` is sent.
//! * `WaitForMe` clears a pending prompt's deadline and sends it again.
//! * The showcase: Quill has a goal with 4 nudges, Atlas a check-in every 10 minutes, and Bolt's permission card
//!   decides "Allow once" in 27 minutes.

use super::{Db, MockInner, MockSource, not_found, rpc_err};
use mlc_protocol::decision::{PromptRef, Recommended};
use mlc_protocol::watch::{text, Watch, WatchDo, WatchId, WatchKind, WatchOn, WatchState, DEFAULT_NUDGE_MINUTES, MIN_NUDGE_MINUTES};
use mlc_protocol::when::When;
use mlc_protocol::*;
use std::collections::BTreeMap;

const MINUTE_MS: u64 = 60_000;

#[derive(Default)]
pub(super) struct MockWatches {
    list: BTreeMap<WatchId, Watch>,
    next_id: u64,
}

impl MockWatches {
    fn next(&mut self) -> WatchId {
        self.next_id += 1;
        WatchId(self.next_id)
    }
}

fn bad(msg: impl Into<String>) -> String { rpc_err(ErrorCode::BadRequest, msg) }

/// A nudge's timetable: repeating and at least [`MIN_NUDGE_MINUTES`] apart. Answers the gap (for `next_ms`).
fn nudge_gap(when: &str, now: Millis) -> Result<u64, String> {
    match mlc_protocol::when::parse_local(when, now).map_err(|e| bad(e.0))? {
        When::Every(span) => {
            let mins = span.total(mlc_protocol::when::jiff::Unit::Minute).map_err(|e| bad(e.to_string()))? as u64;
            if mins < MIN_NUDGE_MINUTES as u64 {
                return Err(bad(format!("nudges are at least {MIN_NUDGE_MINUTES} minutes apart")));
            }
            Ok(mins * MINUTE_MS)
        }
        When::Calendar { .. } => Ok(60 * MINUTE_MS),
        When::Once { .. } => Err(bad("a nudge repeats: say how often, like \"every 10 minutes\" or \"every weekday at 9:30\"")),
    }
}

/// `until` in English: a one-time moment in the future.
fn until_ms(until: Option<&str>, now: Millis) -> Result<Option<Millis>, String> {
    let Some(u) = until.map(str::trim).filter(|u| !u.is_empty()) else { return Ok(None) };
    match mlc_protocol::when::parse_local(u, now).map_err(|e| bad(e.0))? {
        When::Once { at_ms } => Ok(Some(at_ms.max(0) as Millis)),
        _ => Err(bad("`until` is one moment, like \"tomorrow at 6pm\"")),
    }
}

fn blank(id: WatchId, kind: WatchKind, agent: &AgentInfo, on: WatchOn, action: WatchDo, now: Millis) -> Watch {
    Watch {
        id,
        kind,
        agent: agent.id,
        category: agent.category,
        on,
        action,
        goal: None,
        until_ms: None,
        made_by: Author::Human,
        created_ms: now,
        fires: 0,
        last_fired_ms: None,
        next_ms: None,
        stalls: 0,
        state: WatchState::Active,
        by_coordinator: false,
        tied_to: None,
        waited_on: vec![],
    }
}

impl MockInner {
    fn watch_agent(db: &Db, agent: &AgentRef) -> Result<AgentInfo, String> {
        let id = Self::find_agent(db, agent)?;
        db.agents.iter().find(|a| a.id == id).cloned().ok_or_else(|| not_found("agent"))
    }

    fn save_watch(&self, db: &mut Db, w: Watch) -> Watch {
        db.watches.list.insert(w.id, w.clone());
        self.emit(Event::WatchChanged(w.clone()));
        w
    }

    fn drop_watch(&self, db: &mut Db, id: WatchId) -> Option<Watch> {
        let w = db.watches.list.remove(&id)?;
        self.emit(Event::WatchRemoved { id, category: w.category });
        Some(w)
    }

    /// End the agent's live watches of `kind` (a new goal or nudge replaces the old one).
    fn end_kind(&self, db: &mut Db, agent: AgentId, kind: WatchKind, why: &str) -> bool {
        let ids: Vec<WatchId> = db.watches.list.values().filter(|w| w.agent == agent && w.kind == kind && w.state.is_live()).map(|w| w.id).collect();
        for id in &ids {
            match kind {
                WatchKind::Goal => {
                    let mut w = db.watches.list[id].clone();
                    w.state = WatchState::Ended { why: why.to_string() };
                    self.save_watch(db, w);
                }
                _ => {
                    self.drop_watch(db, *id);
                }
            }
        }
        !ids.is_empty()
    }

    /// A message in the agent's room, as the system (the mock has no @chordinator).
    fn note(&self, db: &mut Db, agent: &AgentInfo, body: &str) {
        let msg = Message {
            id: MessageId::new(),
            category: agent.category,
            room: agent.room,
            author: Author::System,
            created_ms: now_ms(),
            parts: vec![Part::Text { text: body.to_string() }],
            status: MessageStatus::Complete,
            place: Default::default(),
        };
        self.insert_message(db, msg);
    }

    pub(super) fn handle_watches(&self, db: &mut Db, req: Request) -> Result<Response, String> {
        let now = now_ms();
        Ok(match req {
            Request::GoalSet { agent, text: goal, until } => {
                let a = Self::watch_agent(db, &agent)?;
                let goal = goal.trim().to_string();
                if goal.is_empty() {
                    return Err(bad("say the goal"));
                }
                let until = until_ms(until.as_deref(), now)?;
                self.end_kind(db, a.id, WatchKind::Goal, "replaced by a new goal");
                let id = db.watches.next();
                let mut w = blank(id, WatchKind::Goal, &a, WatchOn::AgentIdle, WatchDo::Nudge { text: None }, now);
                w.goal = Some(goal.clone());
                w.until_ms = until;
                let w = self.save_watch(db, w);
                self.note(db, &a, &text::goal_set(&goal));
                Response::Watch(w)
            }
            Request::GoalClear { agent } => {
                let a = Self::watch_agent(db, &agent)?;
                self.end_kind(db, a.id, WatchKind::Goal, text::CLEARED);
                Response::Ok
            }
            Request::NudgeSet { agent, every, message } => {
                let a = Self::watch_agent(db, &agent)?;
                let when = every.map(|e| e.trim().to_string()).filter(|e| !e.is_empty()).unwrap_or_else(|| format!("every {DEFAULT_NUDGE_MINUTES} minutes"));
                let gap = nudge_gap(&when, now)?;
                self.end_kind(db, a.id, WatchKind::Nudge, text::CLEARED);
                let id = db.watches.next();
                let message = message.map(|m| m.trim().to_string()).filter(|m| !m.is_empty());
                let mut w = blank(id, WatchKind::Nudge, &a, WatchOn::Timetable { when }, WatchDo::Nudge { text: message }, now);
                w.next_ms = Some(now + gap);
                Response::Watch(self.save_watch(db, w))
            }
            Request::NudgeOff { agent } => {
                let a = Self::watch_agent(db, &agent)?;
                self.end_kind(db, a.id, WatchKind::Nudge, text::CLEARED);
                Response::Ok
            }
            Request::WatchList { category, agent } => {
                let agent = match agent {
                    Some(r) => Some(Self::watch_agent(db, &r)?.id),
                    None => None,
                };
                Response::Watches(db.watches.list.values().filter(|w| category.is_none_or(|c| w.category == c) && agent.is_none_or(|a| w.agent == a)).cloned().collect())
            }
            Request::WatchAdd { agent, on, action, kind, goal, until } => match kind {
                WatchKind::Goal => return self.handle_watches(db, Request::GoalSet { agent, text: goal.unwrap_or_default(), until }),
                WatchKind::Nudge => {
                    let WatchOn::Timetable { when } = on else { return Err(bad("a nudge runs on a timetable, like \"every 10 minutes\"")) };
                    let message = match action {
                        WatchDo::Nudge { text } => text,
                        _ => None,
                    };
                    return self.handle_watches(db, Request::NudgeSet { agent, every: Some(when), message });
                }
                kind => {
                    let a = Self::watch_agent(db, &agent)?;
                    let until = until_ms(until.as_deref(), now)?;
                    let id = db.watches.next();
                    let mut w = blank(id, kind, &a, on, action, now);
                    w.until_ms = until;
                    Response::Watch(self.save_watch(db, w))
                }
            },
            Request::WatchRemove { id } => {
                self.drop_watch(db, id).ok_or_else(|| not_found(format!("watch #{id}")))?;
                Response::Ok
            }
            Request::WatchPause { id } | Request::WatchResume { id } => {
                let pause = matches!(req, Request::WatchPause { .. });
                let mut w = db.watches.list.get(&id).cloned().ok_or_else(|| not_found(format!("watch #{id}")))?;
                if !w.state.is_live() {
                    return Err(rpc_err(ErrorCode::Conflict, format!("watch #{id} is over")));
                }
                if pause {
                    w.state = WatchState::Paused { why: "paused by the owner".into() };
                } else {
                    w.state = WatchState::Active;
                    w.stalls = 0;
                }
                Response::Watch(self.save_watch(db, w))
            }
            Request::WaitForMe { prompt } => {
                match prompt {
                    PromptRef::Permission(id) => {
                        let p = db.permissions.iter_mut().find(|p| p.id == id).ok_or_else(|| not_found(format!("permission {id}")))?;
                        if p.deadline_ms.take().is_some() {
                            let p = p.clone();
                            self.patch_permission_parts(db, &p);
                            self.emit(Event::PermissionRequested(p));
                        }
                    }
                    PromptRef::Decision(id) => {
                        let d = db.skills.decisions.iter_mut().find(|d| d.id == id).ok_or_else(|| not_found(format!("decision {id}")))?;
                        if !d.state.is_pending() {
                            return Err(rpc_err(ErrorCode::Conflict, "this card was already answered"));
                        }
                        if d.deadline_ms.take().is_some() {
                            let d = d.clone();
                            self.emit_decision(&d);
                        }
                    }
                }
                Response::Ok
            }
            other => return Err(rpc_err(ErrorCode::Unavailable, format!("not a watch request: {other:?}"))),
        })
    }

    /// Keep the transcript's copy of a permission in step with the request.
    fn patch_permission_parts(&self, db: &mut Db, p: &PermissionRequest) {
        for msgs in db.messages.values_mut() {
            for m in msgs.iter_mut() {
                for part in m.parts.iter_mut() {
                    if let Part::Permission { request } = part
                        && request.id == p.id
                    {
                        *request = p.clone();
                    }
                }
            }
        }
    }
}

impl MockSource {
    /// Fire a nudge watch once, as mlcd would when its agent goes idle or its timetable comes due: the template (or
    /// the owner's message) is posted in the agent's room and `WatchFired` is sent. `false`: no such live watch.
    pub fn fire_watch(&self, id: WatchId) -> bool {
        let inner = &self.inner;
        let mut guard = inner.db.lock();
        let db = &mut *guard;
        let Some(mut w) = db.watches.list.get(&id).cloned().filter(|w| w.state.is_active()) else { return false };
        let Some(a) = db.agents.iter().find(|a| a.id == w.agent).cloned() else { return false };
        let body = match (&w.kind, &w.action) {
            (WatchKind::Goal, _) => text::idle(w.goal.as_deref().unwrap_or("")),
            (_, WatchDo::Nudge { text: t }) => text::check_in(t.as_deref()),
            _ => return false,
        };
        let now = now_ms();
        w.fires += 1;
        w.last_fired_ms = Some(now);
        if let WatchOn::Timetable { when } = &w.on {
            w.next_ms = nudge_gap(when, now).ok().map(|g| now + g);
        }
        inner.save_watch(db, w.clone());
        inner.note(db, &a, &body);
        let name = mlc_protocol::mention::handle(&a.spec.name);
        inner.emit(Event::WatchFired { id, agent: a.id, category: a.category, what: format!("nudged @{name}: {}", body.chars().take(120).collect::<String>()) });
        true
    }
}

/// The showcase's autonomy: Quill's goal, Atlas's check-in and a 27-minute deadline on Bolt's card.
pub(super) fn seed_showcase(db: &mut Db, quill: AgentId, atlas: AgentId, bolt: AgentId) {
    let now = now_ms();
    let find = |db: &Db, id: AgentId| db.agents.iter().find(|a| a.id == id).cloned();
    if let Some(q) = find(db, quill) {
        let id = db.watches.next();
        let mut w = blank(id, WatchKind::Goal, &q, WatchOn::AgentIdle, WatchDo::Nudge { text: None }, now - 3 * 60 * MINUTE_MS);
        w.goal = Some("finish the xargs-aware parser and get every policy test green".into());
        w.fires = 4;
        w.last_fired_ms = Some(now - 2 * MINUTE_MS);
        db.watches.list.insert(id, w);
        let msg = Message {
            id: MessageId::new(),
            category: q.category,
            room: q.room,
            author: Author::System,
            created_ms: now - 2 * MINUTE_MS,
            parts: vec![Part::Text { text: text::step_done("finish the xargs-aware parser and get every policy test green") }],
            status: MessageStatus::Complete,
            place: Default::default(),
        };
        db.messages.entry(q.room).or_default().push(msg);
    }
    if let Some(a) = find(db, atlas) {
        let id = db.watches.next();
        let mut w = blank(id, WatchKind::Nudge, &a, WatchOn::Timetable { when: "every 10 minutes".into() }, WatchDo::Nudge { text: None }, now - 60 * MINUTE_MS);
        w.fires = 5;
        w.last_fired_ms = Some(now - 6 * MINUTE_MS);
        w.next_ms = Some(now + 4 * MINUTE_MS);
        db.watches.list.insert(id, w);
    }
    let deadline = Some(now + 27 * MINUTE_MS);
    let mut patched = None;
    for p in db.permissions.iter_mut().filter(|p| p.agent == bolt) {
        p.deadline_ms = deadline;
        p.recommended = Some(Recommended::AllowOnce);
        patched = Some(p.clone());
    }
    if let Some(p) = patched {
        for msgs in db.messages.values_mut() {
            for part in msgs.iter_mut().flat_map(|m| m.parts.iter_mut()) {
                if let Part::Permission { request } = part
                    && request.id == p.id
                {
                    *request = p.clone();
                }
            }
        }
    }
}
