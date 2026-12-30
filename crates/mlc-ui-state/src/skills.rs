//! Skills, plans and questions in the store (docs/specs/skills.md section 15). **Owner: package U3.**
//!
//! * [`SkillsState`] (`StoreState::skills`): every agent's shelf (`Event::SkillsChanged`, `SkillList`), the cards
//!   (`Decision`: plan, question, skill grant; `Event::DecisionChanged`, `ListDecisions`), the detail views fetched
//!   with `SkillShow`, and the install in flight per agent.
//! * Derived, never fetched: the composer's `/skill:command` list ([`StoreState::skill_commands_for`]; loaded
//!   skills only), the pending counts that feed the status bar / sidebar / inbox, the "N skills" chip.
//! * Cards re-render only when their own revision moved ([`StoreState::decision_revision`]): a card reads its
//!   `Decision` by id and compares that number, so a streaming delta elsewhere costs it nothing.
//! * The actions of [`AppStore`] (`refresh_skills`, `skill_install`, `skill_load`, `skill_override`,
//!   `skill_remove`, `skill_show`, `refresh_decisions`, `answer_decision`, `fresh_agent_without_skills`).
//!
//! Pure view-model helpers (no gpui): [`SkillActions`] (what the owner may do per state), [`SkillChip`] (the state
//! chip words), [`ShelfSummary`] (the header chip) and [`override_enabled`] (the typed confirmation).

use crate::menu::Surface;
use crate::state::StoreState;
use crate::store::{AppStore, is_unsupported};
use mlc_protocol::build::caps;
use gpui::{Context, Task};
use mlc_protocol::*;
use std::collections::{HashMap, HashSet};

macro_rules! expect {
    ($pat:pat => $e:expr) => {
        |r: Response| match r {
            $pat => Ok($e),
            other => Err(crate::store::unexpected(other)),
        }
    };
}

/// Resolved cards kept in the store (pending ones are never dropped).
const MAX_RESOLVED_DECISIONS: usize = 300;

/// One install in flight (or the last one that failed), per agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallProgress {
    /// What the owner typed.
    pub source: String,
    pub started_ms: Millis,
    /// `Some` once it failed (the form shows it, the next attempt clears it).
    pub error: Option<String>,
    pub running: bool,
}

/// What the store knows about skills and cards.
#[derive(Clone, Debug, Default)]
pub struct SkillsState {
    shelves: HashMap<AgentId, Vec<SkillEntry>>,
    details: HashMap<(AgentId, String), SkillDetail>,
    decisions: HashMap<DecisionId, Decision>,
    decision_revs: HashMap<DecisionId, u64>,
    installs: HashMap<AgentId, InstallProgress>,
    /// `ListDecisions` was answered on this connection.
    decisions_loaded: bool,
    /// Agents whose `SkillList` was answered or whose shelf an event pushed.
    shelf_known: HashSet<AgentId>,
    /// Bumped on every change of anything above (a widget compares it).
    pub revision: u64,
    /// A daemon that answered "unsupported" to the skill requests: the UI hides the feature.
    unsupported: bool,
}

impl SkillsState {
    fn bump(&mut self) -> u64 {
        self.revision = self.revision.wrapping_add(1);
        self.revision
    }
}

fn sort_shelf(list: &mut [SkillEntry]) { list.sort_by(|a, b| a.name.cmp(&b.name)); }

impl StoreState {
    // ───────────────────────────── shelves ─────────────────────────────

    /// The agent's shelf, in name order (empty when unknown).
    pub fn skills_for(&self, agent: AgentId) -> &[SkillEntry] { self.skills.shelves.get(&agent).map(Vec::as_slice).unwrap_or(&[]) }

    pub fn skill(&self, agent: AgentId, name: &str) -> Option<&SkillEntry> { self.skills_for(agent).iter().find(|s| s.name == name) }

    /// Whether the shelf of `agent` was ever received (an empty shelf is not "unknown").
    pub fn shelf_known(&self, agent: AgentId) -> bool { self.skills.shelf_known.contains(&agent) }

    /// The "N skills" chip of an agent header.
    pub fn shelf_summary(&self, agent: AgentId) -> ShelfSummary { ShelfSummary::of(self.skills_for(agent)) }

    /// The composer's `/skill:command` list: the commands of the agent's loaded, untampered skills, derived from the
    /// shelf (no request). Sorted by skill then command.
    pub fn skill_commands_for(&self, agent: AgentId) -> Vec<SkillCommandInfo> {
        let mut out = Vec::new();
        for s in self.skills_for(agent).iter().filter(|s| s.state == SkillState::Loaded && !s.tampered) {
            for c in &s.commands {
                out.push(SkillCommandInfo {
                    skill: s.name.clone(),
                    command: c.name.clone(),
                    description: c.description.clone(),
                    args_hint: c.args_hint.clone(),
                    kind: match c.kind {
                        SkillCommandKind::Script { .. } => "script",
                        SkillCommandKind::Prompt { .. } => "prompt",
                        SkillCommandKind::Reference { .. } => "reference",
                    }
                    .into(),
                });
            }
        }
        out.sort_by(|a, b| (&a.skill, &a.command).cmp(&(&b.skill, &b.command)));
        out
    }

    /// Replace one agent's shelf (`SkillList` answer or `Event::SkillsChanged`). True when it changed what is shown.
    pub fn set_shelf(&mut self, agent: AgentId, mut skills: Vec<SkillEntry>) -> bool {
        sort_shelf(&mut skills);
        let known = !self.skills.shelf_known.insert(agent);
        let old = self.skills.shelves.get(&agent).map(Vec::as_slice).unwrap_or(&[]);
        if known && old == skills.as_slice() {
            return false;
        }
        // A cached detail is stale once its entry changed or went away.
        self.skills.details.retain(|(a, name), d| *a != agent || skills.iter().any(|s| s.name == *name && s == &d.entry));
        if skills.is_empty() {
            self.skills.shelves.remove(&agent);
        } else {
            self.skills.shelves.insert(agent, skills);
        }
        self.skills.bump();
        self.touch_meta();
        true
    }

    /// Cached `SkillShow` answer.
    pub fn skill_detail(&self, agent: AgentId, name: &str) -> Option<&SkillDetail> { self.skills.details.get(&(agent, name.to_string())) }

    pub(crate) fn set_skill_detail(&mut self, agent: AgentId, detail: SkillDetail) {
        let key = (agent, detail.entry.name.clone());
        if self.skills.details.get(&key) != Some(&detail) {
            self.skills.details.insert(key, detail);
            self.skills.bump();
            self.touch();
        }
    }

    /// The install in flight (or the last failure) of an agent.
    pub fn skill_install_progress(&self, agent: AgentId) -> Option<&InstallProgress> { self.skills.installs.get(&agent) }

    pub(crate) fn set_install(&mut self, agent: AgentId, p: Option<InstallProgress>) {
        let changed = match p {
            Some(p) => self.skills.installs.insert(agent, p.clone()).as_ref() != Some(&p),
            None => self.skills.installs.remove(&agent).is_some(),
        };
        if changed {
            self.skills.bump();
            self.touch();
        }
    }

    /// The daemon does not implement the skill requests (older mlcd, or one built without `skills.v1`).
    pub fn skills_available(&self) -> bool {
        !self.skills.unsupported && self.daemon_build.as_ref().is_none_or(|b| b.provides(caps::SKILLS_V1))
    }

    /// The daemon implements plans and questions.
    pub fn decisions_available(&self) -> bool { self.daemon_build.as_ref().is_none_or(|b| b.provides(caps::PLAN_V1)) }

    pub(crate) fn mark_skills_unsupported(&mut self) {
        if !self.skills.unsupported {
            self.skills.unsupported = true;
            self.skills.bump();
            self.touch_meta();
        }
    }

    /// An agent went away: its shelf, cached details, install and cards go too.
    pub(crate) fn forget_agent_skills(&mut self, agent: AgentId) -> bool {
        let mut changed = self.skills.shelves.remove(&agent).is_some();
        changed |= self.skills.shelf_known.remove(&agent);
        changed |= self.skills.installs.remove(&agent).is_some();
        let n = self.skills.details.len();
        self.skills.details.retain(|(a, _), _| *a != agent);
        changed |= self.skills.details.len() != n;
        let gone: Vec<DecisionId> = self.skills.decisions.values().filter(|d| d.agent == agent).map(|d| d.id).collect();
        for id in &gone {
            self.skills.decisions.remove(id);
            self.skills.decision_revs.remove(id);
        }
        changed |= !gone.is_empty();
        if changed {
            self.skills.bump();
            self.touch_meta();
        }
        changed
    }

    // ───────────────────────────── cards ─────────────────────────────

    pub fn decision(&self, id: DecisionId) -> Option<&Decision> { self.skills.decisions.get(&id) }

    /// A number that moves whenever this card changed (0: unknown). Cards compare it before re-rendering.
    pub fn decision_revision(&self, id: DecisionId) -> u64 { self.skills.decision_revs.get(&id).copied().unwrap_or(0) }

    /// Replace the cards with a `ListDecisions` answer (all of them: it is only asked for everything). True on change.
    pub fn set_decisions(&mut self, list: Vec<Decision>) -> bool {
        let same = self.skills.decisions_loaded
            && list.len() == self.skills.decisions.len()
            && list.iter().all(|d| self.skills.decisions.get(&d.id) == Some(d));
        if same {
            return false;
        }
        self.skills.decisions_loaded = true;
        let mut kept = HashMap::new();
        for d in list {
            kept.insert(d.id, d);
        }
        let rev = self.skills.bump();
        // Revisions only move for the cards that differ: a card that is unchanged keeps its old number.
        let old = std::mem::take(&mut self.skills.decisions);
        let mut revs = HashMap::new();
        for (id, d) in &kept {
            let r = if old.get(id) == Some(d) { self.skills.decision_revs.get(id).copied().unwrap_or(rev) } else { rev };
            revs.insert(*id, r);
        }
        self.skills.decisions = kept;
        self.skills.decision_revs = revs;
        self.trim_resolved_decisions();
        self.touch_meta();
        true
    }

    /// Apply `Event::DecisionChanged` or an `AnswerDecision` answer. True on change.
    pub fn upsert_decision(&mut self, d: Decision) -> bool {
        if self.skills.decisions.get(&d.id) == Some(&d) {
            return false;
        }
        let rev = self.skills.bump();
        self.skills.decision_revs.insert(d.id, rev);
        self.skills.decisions.insert(d.id, d);
        self.trim_resolved_decisions();
        self.touch_meta();
        true
    }

    fn trim_resolved_decisions(&mut self) {
        let resolved = self.skills.decisions.values().filter(|d| !d.state.is_pending()).count();
        if resolved <= MAX_RESOLVED_DECISIONS {
            return;
        }
        let mut old: Vec<(Millis, DecisionId)> =
            self.skills.decisions.values().filter(|d| !d.state.is_pending()).map(|d| (d.resolved_ms.unwrap_or(d.created_ms), d.id)).collect();
        old.sort();
        for (_, id) in old.into_iter().take(resolved - MAX_RESOLVED_DECISIONS) {
            self.skills.decisions.remove(&id);
            self.skills.decision_revs.remove(&id);
        }
    }

    /// Cards waiting for the owner, oldest first; optionally of one project.
    pub fn pending_decisions(&self, category: Option<CategoryId>) -> Vec<&Decision> {
        let mut v: Vec<&Decision> = self.skills.decisions.values().filter(|d| d.state.is_pending() && category.is_none_or(|c| d.category == c)).collect();
        v.sort_by_key(|d| (d.created_ms, d.id));
        v
    }

    /// Pending cards of one agent, oldest first.
    pub fn pending_decisions_of(&self, agent: AgentId) -> Vec<&Decision> {
        let mut v: Vec<&Decision> = self.skills.decisions.values().filter(|d| d.state.is_pending() && d.agent == agent).collect();
        v.sort_by_key(|d| (d.created_ms, d.id));
        v
    }

    /// Pending cards living in `room` (the sidebar highlight and the cards above the composer).
    pub fn pending_decisions_in(&self, room: Room) -> Vec<&Decision> {
        let mut v: Vec<&Decision> = self.skills.decisions.values().filter(|d| d.state.is_pending() && d.room == room).collect();
        v.sort_by_key(|d| (d.created_ms, d.id));
        v
    }

    /// Every card of one agent, oldest first (resolved included).
    pub fn decisions_of(&self, agent: AgentId) -> Vec<&Decision> {
        let mut v: Vec<&Decision> = self.skills.decisions.values().filter(|d| d.agent == agent).collect();
        v.sort_by_key(|d| (d.created_ms, d.id));
        v
    }

    /// A card of `room`'s agent waits for the owner.
    pub(crate) fn skills_have_pending_in(&self, room: Room) -> bool { self.skills.decisions.values().any(|d| d.state.is_pending() && d.room == room) }

    /// The badge number: pending permissions plus pending cards (the status bar and the inbox). The same request
    /// asked again by one agent is one card in the chat (the gate joins it), so it counts once here too.
    pub fn pending_attention_count(&self, category: Option<CategoryId>) -> usize {
        let mut seen = std::collections::HashSet::new();
        let asks = self.pending_permissions(category).into_iter().filter(|p| seen.insert(p.ask())).count();
        asks + self.pending_decisions(category).len()
    }

    /// The pending skill-grant card of a held skill.
    pub fn skill_card(&self, agent: AgentId, name: &str) -> Option<&Decision> {
        let id = self.skill(agent, name)?.decision?;
        self.decision(id).filter(|d| d.state.is_pending())
    }
}

// ───────────────────────────────── view-model ───────────────────────────────

/// What the owner can do with one shelf entry (the rules of docs/specs/skills.md section 15.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct SkillActions {
    /// Ask the agent to load it (`SkillLoad`): scanned, or denied and offered again; never harmful.
    pub load: bool,
    /// Blocked: the typed override.
    pub override_block: bool,
    /// Held: open its card.
    pub open_card: bool,
    /// Take it off the shelf (everything but loaded).
    pub remove: bool,
    /// Loaded: its commands can be copied as `/skill:command`.
    pub copy_commands: bool,
}

impl SkillActions {
    pub fn of(e: &SkillEntry) -> SkillActions {
        let harmful = e.risk == SkillRisk::Harmful;
        SkillActions {
            load: matches!(e.state, SkillState::Scanned | SkillState::Denied) && !harmful,
            override_block: e.state == SkillState::Blocked,
            open_card: e.state == SkillState::Held && e.decision.is_some(),
            remove: e.state.removable(),
            copy_commands: e.state == SkillState::Loaded && !e.tampered && !e.commands.is_empty(),
        }
    }
}

/// The state chip: a word, never colour alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkillChip {
    pub word: &'static str,
    pub tone: ChipTone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChipTone {
    Neutral,
    Good,
    Warn,
    Bad,
    Info,
}

impl SkillChip {
    pub fn of(e: &SkillEntry) -> SkillChip {
        if e.tampered {
            return SkillChip { word: "changed on disk", tone: ChipTone::Bad };
        }
        let (word, tone) = match e.state {
            SkillState::Installed => ("installed", ChipTone::Neutral),
            SkillState::Scanned => ("installed", ChipTone::Neutral),
            SkillState::Proposed => ("plan needed", ChipTone::Info),
            SkillState::Held => ("waiting for you", ChipTone::Warn),
            SkillState::Loaded => ("loaded", ChipTone::Good),
            SkillState::Denied => ("denied", ChipTone::Bad),
            SkillState::Blocked => ("blocked", ChipTone::Bad),
        };
        SkillChip { word, tone }
    }
}

/// The word and tone of a risk badge.
pub fn risk_word(r: SkillRisk) -> &'static str {
    match r {
        SkillRisk::Harmless => "Harmless",
        SkillRisk::Caution => "Caution",
        SkillRisk::Harmful => "Harmful",
    }
}

/// The override modal enables its button only on an exact match of the skill's name.
pub fn override_enabled(skill: &str, typed: &str) -> bool { !skill.is_empty() && typed == skill }

/// The agent header chip: "3 skills" (+ how many wait for the owner).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct ShelfSummary {
    pub total: usize,
    pub loaded: usize,
    pub waiting: usize,
    pub blocked: usize,
}

impl ShelfSummary {
    pub fn of(list: &[SkillEntry]) -> ShelfSummary {
        let mut s = ShelfSummary { total: list.len(), ..Default::default() };
        for e in list {
            match e.state {
                SkillState::Loaded => s.loaded += 1,
                SkillState::Held | SkillState::Proposed => s.waiting += 1,
                SkillState::Blocked => s.blocked += 1,
                _ => {}
            }
        }
        s
    }

    /// `None` when the shelf is empty (no chip).
    pub fn chip(&self) -> Option<String> {
        (self.total > 0).then(|| if self.total == 1 { "1 skill".to_string() } else { format!("{} skills", self.total) })
    }
}

/// How the install box reads what was typed (the daemon parses it again: this only labels the field).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceHint {
    Empty,
    /// A git repository, with the URL it resolves to.
    Git(String),
    /// A folder of the agent's working copy.
    Folder(String),
    Invalid(String),
}

pub fn source_hint(input: &str) -> SourceHint {
    if input.trim().is_empty() {
        return SourceHint::Empty;
    }
    match SkillSource::parse(input, &|_| false) {
        Ok(SkillSource::Git { url, .. }) => SourceHint::Git(url),
        Ok(SkillSource::Path { path } | SkillSource::Local { path }) => SourceHint::Folder(path),
        Err(e) => SourceHint::Invalid(e),
    }
}

// ───────────────────────────────── actions ──────────────────────────────────

impl AppStore {
    fn skill_request<T: 'static>(
        &self,
        agent: AgentId,
        req: Request,
        cx: &mut Context<Self>,
        map: impl FnOnce(Response) -> Result<T, String> + 'static,
        on_ok: impl FnOnce(&mut Self, &T, &mut Context<Self>) + 'static,
    ) -> Task<Result<T, String>> {
        let _ = agent;
        let task = self.request(req, cx, map, on_ok);
        cx.spawn(async move |this, cx| {
            let res = task.await;
            if let Err(e) = &res
                && is_unsupported(e)
            {
                let _ = this.update(cx, |s, cx| {
                    s.state.mark_skills_unsupported();
                    cx.notify();
                });
            }
            res
        })
    }

    /// Fetch one agent's shelf (quiet: an old mlcd turns the feature off instead of raising an error).
    pub fn refresh_skills(&mut self, agent: AgentId, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        let fut = self.source.call(Request::SkillList { agent });
        cx.spawn(async move |this, cx| {
            let res = fut.await.and_then(expect!(Response::Skills(s) => s));
            let _ = this.update(cx, |s, cx| match &res {
                Ok(list) => {
                    if s.state.set_shelf(agent, list.clone()) {
                        cx.notify();
                    }
                }
                Err(e) if is_unsupported(e) => {
                    s.state.mark_skills_unsupported();
                    cx.notify();
                }
                Err(_) => {}
            });
            res.map(|_| ())
        })
    }

    /// Fetch the shelves of every agent we know (on connect), applied together: the views wake once, not once per
    /// agent. Quiet.
    pub(crate) fn refresh_all_shelves(&mut self, cx: &mut Context<Self>) {
        if !self.state.skills_available() {
            return;
        }
        let asked = futures::future::join_all(self.state.agents.keys().map(|&agent| {
            let shelf = self.source.call(Request::SkillList { agent });
            async move { (agent, shelf.await) }
        }));
        cx.spawn(async move |this, cx| {
            let shelves = asked.await;
            let _ = this.update(cx, |s, cx| {
                let before = s.state.revision;
                for (agent, shelf) in shelves {
                    match shelf {
                        // Removed while the answers were on their way: its shelf went with it.
                        Ok(Response::Skills(list)) if s.state.agents.contains_key(&agent) => {
                            s.state.set_shelf(agent, list);
                        }
                        Err(e) if is_unsupported(&e) => s.state.mark_skills_unsupported(),
                        _ => {}
                    }
                }
                if s.state.revision != before {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Fetch every card (quiet).
    pub fn refresh_decisions(&mut self, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        if !self.state.decisions_available() {
            return Task::ready(Ok(()));
        }
        let fut = self.source.call(Request::ListDecisions { category: None, agent: None, pending_only: false });
        cx.spawn(async move |this, cx| {
            let res = fut.await.and_then(expect!(Response::OwnerDecisions(d) => d));
            let _ = this.update(cx, |s, cx| {
                if let Ok(list) = &res
                    && s.state.set_decisions(list.clone())
                {
                    cx.notify();
                }
            });
            res.map(|_| ())
        })
    }

    /// Install from a git URL / `owner/repo` / a folder of the agent's working copy. The daemon clones and scans
    /// (long: [`StoreState::skill_install_progress`] tells the form it is running); the answer is the new entries
    /// and the shelf event follows. With `load`, a load is requested for each result.
    pub fn skill_install(&mut self, agent: AgentId, source: String, subdir: Option<String>, load: bool, cx: &mut Context<Self>) -> Task<Result<Vec<SkillEntry>, String>> {
        let source = source.trim().to_string();
        if let SourceHint::Invalid(e) = source_hint(&source) {
            self.state.set_install(agent, Some(InstallProgress { source, started_ms: now_ms(), error: Some(e.clone()), running: false }));
            cx.notify();
            return Task::ready(Err(e));
        }
        if matches!(source_hint(&source), SourceHint::Empty) {
            return Task::ready(Err("give a git URL, owner/repo or a folder".into()));
        }
        self.state.set_install(agent, Some(InstallProgress { source: source.clone(), started_ms: now_ms(), error: None, running: true }));
        cx.notify();
        let req = Request::SkillInstall { agent, source: source.clone(), subdir, load };
        let fut = self.source.call(req);
        cx.spawn(async move |this, cx| {
            let res = fut.await.and_then(expect!(Response::Skills(s) => s));
            let _ = this.update(cx, |s, cx| {
                match &res {
                    Ok(_) => s.state.set_install(agent, None),
                    Err(e) => {
                        if is_unsupported(e) {
                            s.state.mark_skills_unsupported();
                        }
                        s.state.set_install(agent, Some(InstallProgress { source, started_ms: now_ms(), error: Some(e.clone()), running: false }));
                    }
                }
                // The shelf event may have raced: fetch the whole shelf once so the panel is right.
                cx.notify();
            });
            if res.is_ok() {
                let t = this.update(cx, |s, cx| s.refresh_skills(agent, cx));
                if let Ok(t) = t {
                    let _ = t.await;
                }
            }
            res
        })
    }

    pub fn dismiss_install_error(&mut self, agent: AgentId, cx: &mut Context<Self>) {
        if self.state.skill_install_progress(agent).is_some_and(|p| !p.running) {
            self.state.set_install(agent, None);
            cx.notify();
        }
    }

    /// Ask the agent to load a skill (it must submit a plan first).
    pub fn skill_load(&mut self, agent: AgentId, name: String, cx: &mut Context<Self>) -> Task<Result<SkillEntry, String>> {
        self.skill_request(agent, Request::SkillLoad { agent, name }, cx, expect!(Response::Skill(s) => s), move |s, e, _| apply_entry(s, agent, e))
    }

    /// Override a block: `typed` must equal the skill's name.
    pub fn skill_override(&mut self, agent: AgentId, name: String, typed: String, cx: &mut Context<Self>) -> Task<Result<SkillEntry, String>> {
        if !override_enabled(&name, &typed) {
            return Task::ready(Err(format!("type {name} exactly to override the block")));
        }
        self.skill_request(agent, Request::SkillOverride { agent, name, typed }, cx, expect!(Response::Skill(s) => s), move |s, e, _| apply_entry(s, agent, e))
    }

    pub fn skill_remove(&mut self, agent: AgentId, name: String, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        if self.state.skill(agent, &name).is_some_and(|e| !e.state.removable()) {
            return Task::ready(Err("A loaded skill cannot be removed. Make a new agent without it.".into()));
        }
        let n = name.clone();
        self.skill_request(agent, Request::SkillRemove { agent, name }, cx, expect!(Response::Ok => ()), move |s, _, _| {
            let rest: Vec<SkillEntry> = s.state.skills_for(agent).iter().filter(|e| e.name != n).cloned().collect();
            s.state.set_shelf(agent, rest);
        })
    }

    /// The detail view: body, scan, files, plan, history. Cached in the store.
    pub fn skill_show(&mut self, agent: AgentId, name: String, cx: &mut Context<Self>) -> Task<Result<SkillDetail, String>> {
        self.skill_request(agent, Request::SkillShow { agent, name }, cx, expect!(Response::SkillDetail(d) => *d), move |s, d, _| {
            s.state.set_skill_detail(agent, d.clone())
        })
    }

    /// Ask the app to show the Skills panel of `agent` (nav widgets cannot open a panel themselves: they only
    /// talk to the store).
    pub fn show_skills(&mut self, agent: AgentId, cx: &mut Context<Self>) { cx.emit(crate::StoreEvent::ShowSkills(agent)); }

    /// Approve / reject / answer a card. The answer is the updated card (the event follows).
    pub fn answer_decision(&mut self, id: DecisionId, answer: DecisionAnswer, cx: &mut Context<Self>) -> Task<Result<Decision, String>> {
        self.request(Request::AnswerDecision { id, answer }, cx, expect!(Response::OwnerDecision(d) => d), |s, d, _| {
            s.state.upsert_decision(d.clone());
        })
    }

    /// "New agent without these skills": a copy of the agent (same model, settings and soul) with a new room and
    /// no shelf. `with_history` copies the conversation too.
    pub fn fresh_agent_without_skills(&mut self, agent: AgentId, with_history: bool, cx: &mut Context<Self>) -> Task<Result<Room, String>> {
        self.replicate(&Surface::Agent(agent), with_history, cx)
    }
}

fn apply_entry(s: &mut AppStore, agent: AgentId, entry: &SkillEntry) {
    let mut list: Vec<SkillEntry> = s.state.skills_for(agent).iter().filter(|e| e.name != entry.name).cloned().collect();
    list.push(entry.clone());
    s.state.set_shelf(agent, list);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, state: SkillState, risk: SkillRisk) -> SkillEntry {
        SkillEntry {
            name: name.into(),
            description: format!("{name} skill"),
            state,
            risk,
            findings: 0,
            hash: "0123456789ab".into(),
            origin: SkillOrigin::default(),
            commands: vec![],
            requested: SkillGrants::default(),
            granted: SkillGrants::default(),
            installed_ms: 1,
            loaded_ms: None,
            decision: None,
            tampered: false,
            reason: None,
        }
    }

    fn command(name: &str) -> SkillCommand {
        SkillCommand { name: name.into(), description: "does it".into(), args_hint: Some("<file>".into()), kind: SkillCommandKind::Script { path: format!("scripts/{name}.sh") } }
    }

    fn plan_decision(agent: AgentId, created: Millis, state: DecisionState) -> Decision {
        Decision {
            id: DecisionId::new(),
            agent,
            category: CategoryId::nil(),
            room: Room::channel(ChannelId::nil()),
            created_ms: created,
            resolved_ms: None,
            kind: DecisionKind::Plan { plan: PlanInput { goal: "g".into(), steps: vec![], ..Default::default() } },
            state,
            delivered: false,
            deadline_ms: None,
            decided_by_timeout: false,
            recommended: None,
        }
    }

    #[test]
    fn shelves_are_per_agent_sorted_and_only_real_changes_count() {
        let (a, b) = (AgentId::new(), AgentId::new());
        let mut s = StoreState::default();
        assert!(s.skills_for(a).is_empty() && !s.shelf_known(a));
        assert!(s.set_shelf(a, vec![entry("zip", SkillState::Scanned, SkillRisk::Harmless), entry("alpha", SkillState::Loaded, SkillRisk::Caution)]));
        assert_eq!(s.skills_for(a).iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["alpha", "zip"]);
        assert!(s.skills_for(b).is_empty(), "the other agent's shelf is its own");
        let rev = s.revision;
        assert!(!s.set_shelf(a, vec![entry("alpha", SkillState::Loaded, SkillRisk::Caution), entry("zip", SkillState::Scanned, SkillRisk::Harmless)]));
        assert_eq!(s.revision, rev, "an identical shelf changes nothing");
        assert!(s.set_shelf(b, vec![]), "the first (empty) answer is news: the shelf is now known");
        assert!(s.shelf_known(b) && s.skills_for(b).is_empty());
        assert!(!s.set_shelf(b, vec![]));
    }

    #[test]
    fn events_fill_the_slices_and_removing_an_agent_forgets_them() {
        let a = AgentId::new();
        let mut s = StoreState::default();
        s.apply(&Event::SkillsChanged { agent: a, category: CategoryId::nil(), skills: vec![entry("pdf", SkillState::Held, SkillRisk::Caution)] });
        assert_eq!(s.skills_for(a).len(), 1);
        let d = plan_decision(a, 5, DecisionState::Pending);
        let id = d.id;
        s.apply(&Event::DecisionChanged(d));
        assert_eq!(s.pending_decisions(None).len(), 1);
        assert!(s.decision_revision(id) > 0);
        assert!(s.forget_agent_skills(a));
        assert!(s.skills_for(a).is_empty() && s.decision(id).is_none() && !s.shelf_known(a));
        assert!(!s.forget_agent_skills(a));
    }

    #[test]
    fn a_card_revision_moves_only_when_that_card_changed() {
        let a = AgentId::new();
        let mut s = StoreState::default();
        let d1 = plan_decision(a, 1, DecisionState::Pending);
        let d2 = plan_decision(a, 2, DecisionState::Pending);
        let (i1, i2) = (d1.id, d2.id);
        s.upsert_decision(d1.clone());
        s.upsert_decision(d2.clone());
        let (r1, r2) = (s.decision_revision(i1), s.decision_revision(i2));
        assert!(!s.upsert_decision(d1.clone()), "an identical card is not a change");
        let mut d2b = d2;
        d2b.state = DecisionState::Rejected { reason: Some("no".into()) };
        assert!(s.upsert_decision(d2b));
        assert_eq!(s.decision_revision(i1), r1, "the other card keeps its number");
        assert!(s.decision_revision(i2) > r2);
        // A full list keeps the numbers of the cards that did not differ.
        let rejected = s.decision(i2).unwrap().clone();
        assert!(s.set_decisions(vec![d1, rejected.clone(), plan_decision(a, 3, DecisionState::Pending)]));
        assert_eq!(s.decision_revision(i1), r1);
        assert!(!s.set_decisions(s.skills.decisions.values().cloned().collect()), "the same list again is no change");
        assert_eq!(s.pending_decisions(None).len(), 2);
    }

    #[test]
    fn pending_counts_feed_the_badge_and_are_ordered_oldest_first() {
        let (a, b) = (AgentId::new(), AgentId::new());
        let mut s = StoreState::default();
        s.upsert_decision(plan_decision(a, 30, DecisionState::Pending));
        s.upsert_decision(plan_decision(b, 10, DecisionState::Pending));
        s.upsert_decision(plan_decision(a, 20, DecisionState::Expired { why: "gone".into() }));
        let pend: Vec<Millis> = s.pending_decisions(None).iter().map(|d| d.created_ms).collect();
        assert_eq!(pend, [10, 30]);
        assert_eq!(s.pending_decisions_of(a).len(), 1);
        assert_eq!(s.decisions_of(a).len(), 2, "resolved cards stay listed");
        assert_eq!(s.pending_attention_count(None), 2);
        assert_eq!(s.pending_decisions_in(Room::channel(ChannelId::nil())).len(), 2);
    }

    #[test]
    fn resolved_cards_are_bounded_pending_ones_never() {
        let a = AgentId::new();
        let mut s = StoreState::default();
        let pending = plan_decision(a, 0, DecisionState::Pending);
        let pid = pending.id;
        s.upsert_decision(pending);
        for i in 0..(MAX_RESOLVED_DECISIONS as u64 + 20) {
            let mut d = plan_decision(a, i + 1, DecisionState::Rejected { reason: None });
            d.resolved_ms = Some(i + 1);
            s.upsert_decision(d);
        }
        assert_eq!(s.skills.decisions.values().filter(|d| !d.state.is_pending()).count(), MAX_RESOLVED_DECISIONS);
        assert!(s.decision(pid).is_some());
    }

    #[test]
    fn composer_commands_come_only_from_loaded_untampered_skills() {
        let a = AgentId::new();
        let mut loaded = entry("pdf", SkillState::Loaded, SkillRisk::Harmless);
        loaded.commands = vec![command("extract"), command("fill")];
        let mut held = entry("held", SkillState::Held, SkillRisk::Caution);
        held.commands = vec![command("nope")];
        let mut tampered = entry("crooked", SkillState::Loaded, SkillRisk::Harmless);
        tampered.commands = vec![command("nope")];
        tampered.tampered = true;
        let mut s = StoreState::default();
        s.set_shelf(a, vec![held, loaded, tampered]);
        let cmds: Vec<String> = s.skill_commands_for(a).iter().map(|c| c.slash()).collect();
        assert_eq!(cmds, ["/pdf:extract", "/pdf:fill"]);
        assert_eq!(s.skill_commands_for(a)[0].kind, "script");
        assert!(s.skill_commands_for(AgentId::new()).is_empty());
    }

    #[test]
    fn actions_follow_the_state_and_never_offer_load_for_harmful() {
        let act = |st, r| SkillActions::of(&entry("x", st, r));
        assert!(act(SkillState::Scanned, SkillRisk::Harmless).load && act(SkillState::Denied, SkillRisk::Caution).load);
        assert!(!act(SkillState::Scanned, SkillRisk::Harmful).load, "a harmful skill is overridden first");
        assert!(!act(SkillState::Loaded, SkillRisk::Harmless).load && !act(SkillState::Loaded, SkillRisk::Harmless).remove);
        assert!(act(SkillState::Blocked, SkillRisk::Harmful).override_block && act(SkillState::Blocked, SkillRisk::Harmful).remove);
        assert!(!act(SkillState::Held, SkillRisk::Caution).open_card, "no card id, no card to open");
        let mut held = entry("x", SkillState::Held, SkillRisk::Caution);
        held.decision = Some(DecisionId::new());
        assert!(SkillActions::of(&held).open_card && SkillActions::of(&held).remove);
        let mut l = entry("x", SkillState::Loaded, SkillRisk::Harmless);
        assert!(!SkillActions::of(&l).copy_commands);
        l.commands = vec![command("a")];
        assert!(SkillActions::of(&l).copy_commands);
        l.tampered = true;
        assert!(!SkillActions::of(&l).copy_commands);
    }

    #[test]
    fn chips_use_words_and_the_override_needs_the_exact_name() {
        assert_eq!(SkillChip::of(&entry("x", SkillState::Held, SkillRisk::Caution)).word, "waiting for you");
        assert_eq!(SkillChip::of(&entry("x", SkillState::Blocked, SkillRisk::Harmful)).tone, ChipTone::Bad);
        let mut t = entry("x", SkillState::Loaded, SkillRisk::Harmless);
        t.tampered = true;
        assert_eq!(SkillChip::of(&t).word, "changed on disk");
        assert_eq!(risk_word(SkillRisk::Harmless), "Harmless");
        assert!(override_enabled("pdf-tools", "pdf-tools"));
        for typed in ["", "pdf-tool", "PDF-tools", " pdf-tools", "pdf-tools "] {
            assert!(!override_enabled("pdf-tools", typed), "{typed:?}");
        }
        assert!(!override_enabled("", ""));
    }

    #[test]
    fn the_header_chip_counts_the_shelf() {
        assert_eq!(ShelfSummary::of(&[]).chip(), None);
        let list = vec![
            entry("a", SkillState::Loaded, SkillRisk::Harmless),
            entry("b", SkillState::Held, SkillRisk::Caution),
            entry("c", SkillState::Blocked, SkillRisk::Harmful),
        ];
        let s = ShelfSummary::of(&list);
        assert_eq!((s.total, s.loaded, s.waiting, s.blocked), (3, 1, 1, 1));
        assert_eq!(s.chip().as_deref(), Some("3 skills"));
        assert_eq!(ShelfSummary::of(&list[..1]).chip().as_deref(), Some("1 skill"));
    }

    #[test]
    fn the_install_box_labels_its_input() {
        assert_eq!(source_hint("  "), SourceHint::Empty);
        assert_eq!(source_hint("acme/pdf-skill"), SourceHint::Git("https://github.com/acme/pdf-skill".into()));
        assert!(matches!(source_hint("https://example.com/a/b.git#v1"), SourceHint::Git(_)));
        assert!(matches!(source_hint("./skills/mine"), SourceHint::Folder(p) if p == "skills/mine"));
        // The owner may name any folder of the disk (the daemon refuses it for an agent outside its project).
        assert!(matches!(source_hint("/Users/me/p/.agents/skills/x"), SourceHint::Folder(p) if p == "/Users/me/p/.agents/skills/x"));
        assert!(matches!(source_hint("~/skills/x"), SourceHint::Folder(_)));
        for bad in ["http://example.com/a/b", "https://localhost/a/b", "https://user@example.com/a/b", "../x", "/a/../etc", "a b c"] {
            assert!(matches!(source_hint(bad), SourceHint::Invalid(_)), "{bad}");
        }
    }

    #[test]
    fn availability_follows_the_daemon_caps_or_assumes_yes() {
        let mut s = StoreState::default();
        assert!(s.skills_available() && s.decisions_available(), "an unknown daemon (mock, handshake pending) is believed");
        s.mark_skills_unsupported();
        assert!(!s.skills_available());
        let mut old = StoreState::default();
        let mut build = mlc_protocol::build::current("mlcd");
        build.caps.retain(|c| c != caps::SKILLS_V1 && c != caps::PLAN_V1);
        old.daemon_build = Some(build);
        assert!(!old.skills_available() && !old.decisions_available());
    }

    #[test]
    fn a_changed_entry_drops_its_cached_detail() {
        let a = AgentId::new();
        let mut s = StoreState::default();
        let e = entry("pdf", SkillState::Held, SkillRisk::Caution);
        s.set_shelf(a, vec![e.clone()]);
        let detail = SkillDetail { entry: e.clone(), scan: SkillScan::default(), body: "b".into(), files: vec![], plan: None, history: vec![] };
        s.set_skill_detail(a, detail);
        assert!(s.skill_detail(a, "pdf").is_some());
        s.set_shelf(a, vec![entry("pdf", SkillState::Loaded, SkillRisk::Caution)]);
        assert!(s.skill_detail(a, "pdf").is_none(), "the entry moved on, so the cached detail is stale");
    }
}
