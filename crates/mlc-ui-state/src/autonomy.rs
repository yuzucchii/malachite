//! Goals, nudges, watches and approval deadlines in the store (docs/specs/autonomy.md §3.7, §5.5).
//!
//! * Watches. [`StoreState::autonomy`] keeps every watch the connected mlcd told about (`Event::WatchChanged`,
//!   `WatchRemoved`, the `WatchList` answer fetched on (re)connect from an mlcd with `watch.v1`) and the last few
//!   `WatchFired` lines per watch (the goal popover's history). Words for the surfaces: [`StoreState::autonomy_chips`]
//!   (the agent header's "Goal: finish the rig · 4 nudges · last 2 min ago" and "Nudged every 10 min · next in 4 min"),
//!   [`StoreState::is_nudge_message`] (a nudge renders as a compact row). Actions: `refresh_watches`, `goal_clear`,
//!   `nudge_off`, `watch_pause`, `watch_resume`, `watch_remove`.
//! * Deadlines. [`deadline_chip`] is the card chip "If you don't answer by 4:12 pm (27 min): Allow once" (once a
//!   minute, once a second in the last minute, "now" at 0) or "Recommended: Allow once" without a deadline, with when
//!   to draw it again. [`StoreState::soonest_deadline`] is the status bar's "next decides in 4 min". The action
//!   `wait_for_me` removes one prompt's deadline.
//!
//! Schedules and times are always shown in English, never as cron.

use crate::state::StoreState;
use crate::store::AppStore;
use gpui::{Context, Task};
use mlc_protocol::build::caps;
use mlc_protocol::decision::{PromptRef, Recommended, timeout_text};
use mlc_protocol::mention::handle;
use mlc_protocol::watch::{Watch, WatchId, WatchKind, WatchState, text};
use mlc_protocol::when::jiff::tz::TimeZone;
use mlc_protocol::when::{self, describe_at, time_of_day};
use mlc_protocol::*;
use std::collections::{BTreeMap, HashMap, VecDeque};

/// `WatchFired` lines kept per watch (the goal popover's history).
pub const MAX_FIRES_KEPT: usize = 20;

/// One `WatchFired` line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchFire {
    pub at_ms: Millis,
    /// "nudged @kitsune: Step done…".
    pub what: String,
}

/// Watches as the store knows them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AutonomyState {
    pub watches: BTreeMap<WatchId, Watch>,
    /// Newest last, at most [`MAX_FIRES_KEPT`] per watch.
    pub fired: HashMap<WatchId, VecDeque<WatchFire>>,
    /// The `WatchList` answer was applied since the last connect.
    pub loaded: bool,
    /// The [`StoreState::revision`] of the last change here (watch changes also move `meta_revision`).
    pub revision: u64,
}

/// A chip of the agent header (§3.7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutonomyChip {
    pub watch: WatchId,
    pub kind: WatchKind,
    /// "Goal: finish the rig · 4 nudges · last 2 min ago", "Nudged every 10 min · next when idle".
    pub text: String,
    /// Active, Paused, Met or Ended.
    pub state: &'static str,
    /// The full goal text, or the nudge's own message.
    pub detail: Option<String>,
    /// Why it is paused or ended, or the goal's evidence when met.
    pub why: Option<String>,
}

impl AutonomyChip {
    pub fn is_paused(&self) -> bool { self.state == "Paused" }
    pub fn is_live(&self) -> bool { matches!(self.state, "Active" | "Paused") }
}

impl StoreState {
    /// The connected mlcd keeps goals, nudges and watches (`watch.v1`).
    pub fn can_watch(&self) -> bool { self.daemon_build.as_ref().is_some_and(|b| b.provides(caps::WATCH_V1)) }

    /// The connected mlcd puts deadlines on prompts and takes "Wait for me" (`approvals.timeout.v1`).
    pub fn can_wait_for_me(&self) -> bool { self.daemon_build.as_ref().is_some_and(|b| b.provides(caps::APPROVALS_TIMEOUT_V1)) }

    fn touch_autonomy(&mut self) {
        self.touch_meta();
        self.autonomy.revision = self.revision;
    }

    /// `Event::WatchChanged` or an answer carrying a watch.
    pub(crate) fn apply_watch(&mut self, w: Watch) -> bool {
        if self.autonomy.watches.get(&w.id) == Some(&w) {
            return false;
        }
        // A goal or nudge replaces the agent's old one: mlcd sends the new one; an old one it ended is sent too.
        self.autonomy.watches.insert(w.id, w);
        self.touch_autonomy();
        true
    }

    /// `Event::WatchRemoved`.
    pub(crate) fn remove_watch(&mut self, id: WatchId) -> bool {
        self.autonomy.fired.remove(&id);
        if self.autonomy.watches.remove(&id).is_none() {
            return false;
        }
        self.touch_autonomy();
        true
    }

    /// `Event::WatchFired`.
    pub(crate) fn note_watch_fired(&mut self, id: WatchId, what: &str, at_ms: Millis) {
        let list = self.autonomy.fired.entry(id).or_default();
        list.push_back(WatchFire { at_ms, what: what.to_string() });
        while list.len() > MAX_FIRES_KEPT {
            list.pop_front();
        }
        self.touch_autonomy();
    }

    /// The `WatchList` answer for `category` / `agent` (both `None`: every watch): what it does not list in that scope
    /// is gone.
    pub(crate) fn set_watches(&mut self, category: Option<CategoryId>, agent: Option<AgentId>, list: Vec<Watch>) -> bool {
        let in_scope = |w: &Watch| category.is_none_or(|c| w.category == c) && agent.is_none_or(|a| w.agent == a);
        let before = self.autonomy.watches.clone();
        self.autonomy.watches.retain(|id, w| !in_scope(w) || list.iter().any(|n| n.id == *id));
        for w in list {
            self.autonomy.watches.insert(w.id, w);
        }
        let known: std::collections::HashSet<WatchId> = self.autonomy.watches.keys().copied().collect();
        self.autonomy.fired.retain(|id, _| known.contains(id));
        let changed = before != self.autonomy.watches || (!self.autonomy.loaded && category.is_none() && agent.is_none());
        if category.is_none() && agent.is_none() {
            self.autonomy.loaded = true;
        }
        if changed {
            self.touch_autonomy();
        }
        changed
    }

    /// Forget every watch (an mlcd without `watch.v1`).
    pub(crate) fn clear_watches(&mut self) -> bool {
        if self.autonomy == AutonomyState::default() {
            return false;
        }
        self.autonomy = AutonomyState::default();
        self.touch_autonomy();
        true
    }

    pub fn watch(&self, id: WatchId) -> Option<&Watch> { self.autonomy.watches.get(&id) }

    /// Every watch of an agent, goal first, then nudge, then the others by id.
    pub fn watches_of(&self, agent: AgentId) -> Vec<&Watch> {
        let mut v: Vec<&Watch> = self.autonomy.watches.values().filter(|w| w.agent == agent).collect();
        v.sort_by_key(|w| (kind_rank(w.kind), w.id));
        v
    }

    /// Every watch of a project of `kind`, live ones first, then by agent name.
    pub fn watches_in(&self, category: CategoryId, kind: WatchKind) -> Vec<&Watch> {
        let mut v: Vec<&Watch> = self.autonomy.watches.values().filter(|w| w.category == category && w.kind == kind).collect();
        v.sort_by_key(|w| (!w.state.is_live(), self.agent_handle(w.agent), w.id));
        v
    }

    /// The agent's goal: the live one, else the latest one it met (an ended one is not shown).
    pub fn goal_of(&self, agent: AgentId) -> Option<&Watch> {
        let goals = || self.autonomy.watches.values().filter(move |w| w.agent == agent && w.kind == WatchKind::Goal);
        goals().filter(|w| w.state.is_live()).max_by_key(|w| w.id).or_else(|| goals().filter(|w| matches!(w.state, WatchState::Met { .. })).max_by_key(|w| w.id))
    }

    /// The agent's live `/nudge`.
    pub fn nudge_of(&self, agent: AgentId) -> Option<&Watch> {
        self.autonomy.watches.values().filter(|w| w.agent == agent && w.kind == WatchKind::Nudge && w.state.is_live()).max_by_key(|w| w.id)
    }

    /// What a watch did, newest last.
    pub fn watch_fires(&self, id: WatchId) -> Vec<&WatchFire> { self.autonomy.fired.get(&id).map(|l| l.iter().collect()).unwrap_or_default() }

    /// `kitsune` (the handle), or "a removed agent".
    fn agent_handle(&self, agent: AgentId) -> String { self.agents.get(&agent).map(|a| handle(&a.spec.name)).unwrap_or_else(|| "a removed agent".into()) }

    /// `@kitsune`.
    pub fn at_agent(&self, agent: AgentId) -> String {
        match self.agents.get(&agent) {
            Some(a) => format!("@{}", handle(&a.spec.name)),
            None => "a removed agent".into(),
        }
    }

    /// The header chips of an agent at `now`: its goal, then its nudge. `busy`: the agent is working (a nudge then
    /// reads "next when idle").
    pub fn autonomy_chips(&self, agent: AgentId, now: Millis) -> Vec<AutonomyChip> {
        let busy = self.agents.get(&agent).is_some_and(|a| a.state.lifecycle() == Lifecycle::Busy);
        self.goal_of(agent).into_iter().chain(self.nudge_of(agent)).map(|w| chip_of(w, now, busy)).collect()
    }

    /// The soonest deadline of a pending prompt (a permission, plan or question card) in `category` (`None`: every
    /// project), for the status bar's "next decides in 4 min".
    pub fn soonest_deadline(&self, category: Option<CategoryId>) -> Option<Millis> {
        let perms = self.permissions.values().filter(|p| p.resolution == PermissionResolution::Pending && category.is_none_or(|c| p.category == c)).filter_map(|p| p.deadline_ms);
        let cards = self.pending_decisions(category).into_iter().filter_map(|d| d.deadline_ms);
        perms.chain(cards).min()
    }

    /// A message the harness posted to keep an agent going (§3.3): written by the project's @chordinator (or the
    /// system, when it has none) in another agent's room, with the text of a nudge template, or the owner's own
    /// `/nudge` message for that agent. It renders as a compact row with a "nudge" badge.
    pub fn is_nudge_message(&self, m: &Message) -> bool {
        let by_coordinator = match m.author {
            Author::System => true,
            Author::Agent(a) => self.agents.get(&a).is_some_and(|i| crate::store::is_builtin(i) && i.room != m.room),
            Author::Human => false,
        };
        if !by_coordinator {
            return false;
        }
        let [Part::Text { text: body }] = m.parts.as_slice() else { return false };
        let body = body.trim();
        if NUDGE_PREFIXES.with(|p| p.iter().any(|p| body.starts_with(p.as_str()))) {
            return true;
        }
        // The owner's `/nudge … "message"` for the agent of this room.
        let Some(agent) = self.agents.values().find(|a| a.room == m.room && !crate::store::is_builtin(a)) else { return false };
        self.autonomy.watches.values().any(|w| {
            w.agent == agent.id
                && w.kind == WatchKind::Nudge
                && matches!(&w.action, mlc_protocol::watch::WatchDo::Nudge { text: Some(t) } if t.trim() == body)
        })
    }
}

thread_local! {
    /// The fixed start of every nudge template (`mlc_protocol::watch::text`), read from the templates themselves.
    static NUDGE_PREFIXES: Vec<String> = {
        const MARK: &str = "\u{1}";
        [text::goal_set(MARK), text::idle(MARK), text::step_done(MARK), text::waiting(MARK, MARK), text::check_in(None)]
            .into_iter()
            .map(|t| t.split(MARK).next().unwrap_or("").trim_end_matches(['*', ' ']).to_string())
            .filter(|p| p.len() >= 8)
            .collect()
    };
}

fn kind_rank(k: WatchKind) -> u8 {
    match k {
        WatchKind::Goal => 0,
        WatchKind::Nudge => 1,
        WatchKind::Custom => 2,
        WatchKind::Subscription => 3,
    }
}

fn chip_of(w: &Watch, now: Millis, busy: bool) -> AutonomyChip {
    let why = match &w.state {
        WatchState::Active => None,
        WatchState::Paused { why } | WatchState::Ended { why } => Some(why.clone()),
        WatchState::Met { evidence } => Some(evidence.clone()),
    };
    let detail = match (&w.kind, &w.action) {
        (WatchKind::Goal, _) => w.goal.clone(),
        (_, mlc_protocol::watch::WatchDo::Nudge { text }) => text.clone(),
        _ => None,
    };
    AutonomyChip { watch: w.id, kind: w.kind, text: w.chip(now, busy), state: w.state.word(), detail, why }
}

// ───────────────────────────── deadlines (§5.5) ─────────────────────────────

/// The chip of a card that waits for the owner.
#[derive(Clone, Debug, PartialEq)]
pub struct DeadlineChip {
    /// "If you don't answer by 4:12 pm (27 min): Allow once", or "Recommended: Allow once".
    pub text: String,
    /// The recommended option's words ("Allow once", "Deny", "Approve as written", …): the button to highlight.
    pub label: &'static str,
    /// Time left before the harness takes it (`None`: no deadline).
    pub left_ms: Option<u64>,
    /// The last minute.
    pub urgent: bool,
    /// When the text changes next (`None`: never by itself).
    pub redraw_in_ms: Option<u64>,
    /// What a recommended Deny tells the agent to do instead.
    pub instead: Option<String>,
}

impl DeadlineChip {
    /// The text before the option's words ("If you don't answer by 4:12 pm (27 min):", "Recommended:"), for a
    /// surface that draws the option in bold on its own (the approvals inbox).
    pub fn lead(&self) -> &str { self.text.strip_suffix(self.label).unwrap_or(&self.text).trim_end() }
}

/// The chip for a prompt with `deadline` and `recommended` at `now` in the Mac's time zone. `None`: nothing to show
/// (no recommended option, e.g. a skill grant).
pub fn deadline_chip(deadline: Option<Millis>, recommended: Option<&Recommended>, now: Millis) -> Option<DeadlineChip> {
    deadline_chip_in(deadline, recommended, now, &TimeZone::system())
}

/// [`deadline_chip`] in a given zone (tests pin one).
pub fn deadline_chip_in(deadline: Option<Millis>, recommended: Option<&Recommended>, now: Millis, tz: &TimeZone) -> Option<DeadlineChip> {
    let rec = recommended?;
    let label = rec.label();
    let instead = match rec {
        Recommended::Deny { instead } => instead.clone().filter(|s| !s.trim().is_empty()),
        _ => None,
    };
    let Some(deadline) = deadline else {
        return Some(DeadlineChip { text: plain(&timeout_text::recommended(label)), label, left_ms: None, urgent: false, redraw_in_ms: None, instead });
    };
    let left = deadline.saturating_sub(now);
    let now_z = when::in_zone(now, tz.clone());
    let at = when::in_zone(deadline, tz.clone());
    let by = if at.date() == now_z.date() { time_of_day(at.hour() as u32, at.minute() as u32) } else { describe_at(deadline as i64, &now_z) };
    let text = plain(&timeout_text::chip(&by, &timeout_text::left(left), label));
    Some(DeadlineChip { text, label, left_ms: Some(left), urgent: left < 60_000, redraw_in_ms: redraw_in(left), instead })
}

/// When "27 min" / "59 s" next changes: at the next whole minute, or the next second in the last minute.
pub fn redraw_in(left_ms: u64) -> Option<u64> {
    if left_ms == 0 {
        return None;
    }
    let step = if left_ms <= 60_000 { 1_000 } else { 60_000 };
    let shown = left_ms.div_ceil(step);
    Some((left_ms - (shown - 1) * step).max(1))
}

/// The protocol's texts mark the option in bold for chat; a chip shows plain words.
fn plain(s: &str) -> String { s.replace("**", "") }

// ───────────────────────────── actions ─────────────────────────────

fn unexpected(r: Response) -> String { format!("unexpected response: {r:?}") }

const WATCH_TOO_OLD: &str = "this mlcd has no goals or nudges yet (it lacks watch.v1): update Malachite, or restart mlcd";

impl AppStore {
    /// Send one watch request; a `Watch` answer is applied. Quiet: the error is returned for the surface to show.
    fn watch_call(&mut self, req: Request, cx: &mut Context<Self>) -> Task<Result<Option<Watch>, String>> {
        if !self.state.can_watch() {
            return Task::ready(Err(WATCH_TOO_OLD.into()));
        }
        let fut = self.source.call(req);
        cx.spawn(async move |this, cx| {
            let res = fut.await.and_then(|r| match r {
                Response::Watch(w) => Ok(Some(w)),
                Response::Ok => Ok(None),
                other => Err(unexpected(other)),
            });
            let _ = this.update(cx, |s, cx| {
                if let Ok(Some(w)) = &res
                    && s.state.apply_watch(w.clone())
                {
                    cx.notify();
                }
            });
            res.map_err(|e| crate::agentic::error_text(&e).to_string())
        })
    }

    /// Fetch every watch (on connect, after a lag). Quiet. An mlcd without `watch.v1` is not asked: what an earlier
    /// one said is dropped.
    pub fn refresh_watches(&mut self, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        if !self.state.can_watch() {
            if self.state.clear_watches() {
                cx.notify();
            }
            return Task::ready(Ok(()));
        }
        let fut = self.source.call(Request::WatchList { category: None, agent: None });
        cx.spawn(async move |this, cx| {
            let list = fut.await.and_then(|r| match r {
                Response::Watches(v) => Ok(v),
                other => Err(unexpected(other)),
            })?;
            let _ = this.update(cx, |s, cx| {
                if s.state.set_watches(None, None, list) {
                    cx.notify();
                }
            });
            Ok(())
        })
    }

    /// End an agent's goal ("cleared by the owner").
    pub fn goal_clear(&mut self, agent: AgentId, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let t = self.watch_call(Request::GoalClear { agent: AgentRef::Id { id: agent } }, cx);
        cx.spawn(async move |_, _| t.await.map(|_| ()))
    }

    /// Stop an agent's `/nudge`.
    pub fn nudge_off(&mut self, agent: AgentId, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let t = self.watch_call(Request::NudgeOff { agent: AgentRef::Id { id: agent } }, cx);
        cx.spawn(async move |_, _| t.await.map(|_| ()))
    }

    /// Pause a watch (the owner's pause).
    pub fn watch_pause(&mut self, id: WatchId, cx: &mut Context<Self>) -> Task<Result<Option<Watch>, String>> { self.watch_call(Request::WatchPause { id }, cx) }

    /// Resume a paused watch (a goal paused for no progress starts again with its count at 0).
    pub fn watch_resume(&mut self, id: WatchId, cx: &mut Context<Self>) -> Task<Result<Option<Watch>, String>> { self.watch_call(Request::WatchResume { id }, cx) }

    /// Remove a watch.
    pub fn watch_remove(&mut self, id: WatchId, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let t = self.watch_call(Request::WatchRemove { id }, cx);
        cx.spawn(async move |this, cx| {
            t.await?;
            let _ = this.update(cx, |s, cx| {
                if s.state.remove_watch(id) {
                    cx.notify();
                }
            });
            Ok(())
        })
    }

    /// "Wait for me": remove one prompt's deadline. The prompt's change comes back as an event.
    pub fn wait_for_me(&mut self, prompt: PromptRef, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        if !self.state.can_wait_for_me() {
            return Task::ready(Err("this mlcd has no approval timeouts (it lacks approvals.timeout.v1)".into()));
        }
        let fut = self.source.call(Request::WaitForMe { prompt });
        cx.spawn(async move |this, cx| {
            let res = fut.await.and_then(|r| match r {
                Response::Ok => Ok(()),
                other => Err(unexpected(other)),
            });
            if let Err(e) = &res {
                let e = crate::agentic::error_text(e).to_string();
                let _ = this.update(cx, |s, cx| s.report_error(e, cx));
            }
            res
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::watch::{WatchDo, WatchOn};

    fn ny() -> TimeZone { TimeZone::get("America/New_York").unwrap() }

    /// 2026-12-20 at 3:45 pm in New York.
    fn at_345() -> Millis {
        use mlc_protocol::when::jiff::civil::date;
        date(2026, 12, 20).at(15, 45, 0, 0).to_zoned(ny()).unwrap().timestamp().as_millisecond() as Millis
    }

    #[test]
    fn countdown_reads_minutes_then_seconds_then_now() {
        let now = at_345();
        let allow = Recommended::AllowOnce;
        let c = deadline_chip_in(Some(now + 27 * 60_000), Some(&allow), now, &ny()).unwrap();
        assert_eq!(c.text, "If you don't answer by 4:12 pm (27 min): Allow once");
        assert_eq!((c.label, c.urgent, c.redraw_in_ms), ("Allow once", false, Some(60_000)));
        assert_eq!(c.lead(), "If you don't answer by 4:12 pm (27 min):");
        let c = deadline_chip_in(Some(now + 59_000), Some(&allow), now, &ny()).unwrap();
        assert_eq!(c.text, "If you don't answer by 3:45 pm (59 s): Allow once");
        assert_eq!((c.urgent, c.redraw_in_ms), (true, Some(1_000)));
        let c = deadline_chip_in(Some(now), Some(&allow), now, &ny()).unwrap();
        assert_eq!(c.text, "If you don't answer by 3:45 pm (now): Allow once");
        assert_eq!(c.redraw_in_ms, None);
        // Past the deadline it still says now (the sweeper takes it within 15 s).
        assert!(deadline_chip_in(Some(now - 5_000), Some(&allow), now, &ny()).unwrap().text.contains("(now)"));
        // Without a deadline: only the recommendation.
        let deny = Recommended::Deny { instead: Some("Use delete_file.".into()) };
        let c = deadline_chip_in(None, Some(&deny), now, &ny()).unwrap();
        assert_eq!(c.text, "Recommended: Deny");
        assert_eq!(c.lead(), "Recommended:");
        assert_eq!(c.instead.as_deref(), Some("Use delete_file."));
        // A skill grant recommends nothing.
        assert_eq!(deadline_chip_in(Some(now + 1), None, now, &ny()), None);
        // Tomorrow's deadline names the day.
        let c = deadline_chip_in(Some(now + 10 * 3_600_000), Some(&Recommended::Approve), now, &ny()).unwrap();
        assert_eq!(c.text, "If you don't answer by tomorrow at 1:45 am (600 min): Approve as written");
    }

    #[test]
    fn redraws_line_up_with_the_shown_number() {
        assert_eq!(redraw_in(27 * 60_000), Some(60_000));
        assert_eq!(redraw_in(26 * 60_000 + 1), Some(1));
        assert_eq!(redraw_in(90_000), Some(30_000));
        assert_eq!(redraw_in(60_000), Some(1_000));
        assert_eq!(redraw_in(59_500), Some(500));
        assert_eq!(redraw_in(0), None);
    }

    fn agent(cat: CategoryId, name: &str, room: Room) -> AgentInfo {
        AgentInfo {
            id: AgentId::new(),
            category: cat,
            spec: AgentSpec {
                name: name.into(),
                provider: ProviderId::Custom("mock".into()),
                model: "echo".into(),
                system_prompt: None,
                permission_mode: PermissionMode::WorkspaceWrite,
                reasoning_effort: None,
                tuning: Default::default(),
            },
            room,
            branch: String::new(),
            workdir: Default::default(),
            state: AgentState::Idle,
            created_ms: 1,
            input_tokens: 0,
            output_tokens: 0,
            meta: Default::default(),
        }
    }

    fn goal(id: u64, a: &AgentInfo, state: WatchState) -> Watch {
        Watch {
            id: WatchId(id),
            kind: WatchKind::Goal,
            agent: a.id,
            category: a.category,
            on: WatchOn::AgentIdle,
            action: WatchDo::Nudge { text: None },
            goal: Some("finish the rig".into()),
            until_ms: None,
            made_by: Author::Human,
            created_ms: 1,
            fires: 4,
            last_fired_ms: Some(1_000_000),
            next_ms: None,
            stalls: 0,
            state,
            by_coordinator: false,
            tied_to: None,
            waited_on: vec![],
        }
    }

    #[test]
    fn chips_goal_first_and_nudges_are_recognized() {
        let cat = CategoryId::new();
        let room = Room::channel(ChannelId::new());
        let mut s = StoreState::new();
        let kit = agent(cat, "kitsune", room);
        let coord = agent(cat, "chordinator", Room::channel(ChannelId::new()));
        s.upsert_agent(kit.clone());
        s.upsert_agent(coord.clone());
        assert!(s.apply_watch(goal(1, &kit, WatchState::Ended { why: "time ran out".into() })));
        assert!(s.goal_of(kit.id).is_none(), "an ended goal is not shown");
        s.apply_watch(goal(2, &kit, WatchState::Active));
        let nudge = Watch {
            id: WatchId(3),
            kind: WatchKind::Nudge,
            on: WatchOn::Timetable { when: "every 10 minutes".into() },
            action: WatchDo::Nudge { text: Some("check CI and report".into()) },
            goal: None,
            next_ms: Some(1_000_000 + 4 * 60_000),
            ..goal(3, &kit, WatchState::Active)
        };
        s.apply_watch(nudge);
        let chips = s.autonomy_chips(kit.id, 1_000_000 + 2 * 60_000);
        assert_eq!(chips.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(), ["Goal: finish the rig · 4 nudges · last 2 min ago", "Nudged every 10 min · next in 2 min"]);
        assert_eq!(chips[0].detail.as_deref(), Some("finish the rig"));

        let msg = |author: Author, text: &str| Message {
            id: MessageId::new(),
            category: cat,
            room,
            author,
            created_ms: 1,
            parts: vec![Part::Text { text: text.into() }],
            status: MessageStatus::Complete,
            place: Default::default(),
        };
        assert!(s.is_nudge_message(&msg(Author::Agent(coord.id), &text::idle("finish the rig"))));
        assert!(s.is_nudge_message(&msg(Author::Agent(coord.id), &text::step_done("finish the rig"))));
        assert!(s.is_nudge_message(&msg(Author::System, &text::check_in(None))));
        assert!(s.is_nudge_message(&msg(Author::Agent(coord.id), "check CI and report")), "the owner's /nudge message");
        assert!(!s.is_nudge_message(&msg(Author::Agent(coord.id), "Please also look at the parser.")), "a tailored message is a normal row");
        assert!(!s.is_nudge_message(&msg(Author::Human, &text::idle("x"))));
        assert!(!s.is_nudge_message(&msg(Author::Agent(kit.id), &text::idle("x"))));

        s.note_watch_fired(WatchId(2), "nudged @kitsune: Keep going", 5);
        assert_eq!(s.watch_fires(WatchId(2)).len(), 1);
        assert!(s.remove_watch(WatchId(2)));
        assert!(s.watch_fires(WatchId(2)).is_empty());
        // The list answer for the project replaces what it covers.
        assert!(s.set_watches(Some(cat), None, vec![]));
        assert!(s.watches_of(kit.id).is_empty());
    }
}
