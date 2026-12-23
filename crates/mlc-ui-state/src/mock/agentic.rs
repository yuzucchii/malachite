//! The agentic-UI requests in [`super::MockSource`] (docs/specs/agentic-ui.md):
//! agent on/off/status, posting with mentions, and attachments.
//!
//! * Lifecycle: `AgentOn` brings a stopped / failed agent back, delivering
//!   the message that mentioned it (every online agent counts as resident:
//!   its worker thread starts with its first turn); turning agents on past the
//!   setting `agents.max_online` (default 8) turns off the least recently
//!   active idle ones. `AgentOff` on a busy agent asks for confirmation; the
//!   Chordinator can't be turned off.
//! * The mock has no Chordinator agent: `@chordinator` is answered by name
//!   (refused off, "not in the mock" otherwise).
//! * `PostMessage` routes each mention like mlcd: online → the agent gets a
//!   turn on the body without the mention tokens; offline → "Bring online";
//!   unknown → an inline error. An unaddressed message goes to the room's
//!   own online agent, as `SendMessage` does.
//! * Attachments are kept in memory, limited by `attachments.max_bytes`.
//!   `ReadAttachment` answers the original path of a picked file; pasted
//!   content is written on first read to `$MLC_HOME/mock-attachments` when
//!   `MLC_HOME` is set (tests), else to the system temp dir.

use super::{Db, MockInner, not_found, rpc_err};
use mlc_protocol::attachment::{self as att, Attachment, AttachmentId, AttachmentSource};
use mlc_protocol::lifecycle::{CHORDINATOR, DEFAULT_MAX_ONLINE, MAX_ONLINE_SETTING};
use mlc_protocol::mention::{self, handle};
use mlc_protocol::subzero::ProcOwner;
use mlc_protocol::*;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;
use std::sync::Arc;

/// Mock state of the agentic UI.
#[derive(Default)]
pub(super) struct MockAgentic {
    /// Last time each agent was turned on or sent a message (LRU of the online cap).
    pub(super) last_active: HashMap<AgentId, Millis>,
    attachments: HashMap<AttachmentId, Stored>,
}

struct Stored {
    attachment: Attachment,
    /// The picked file, or the pasted bytes.
    source: Result<PathBuf, Vec<u8>>,
}

/// A 64-hex id from the name and content, like mlcd's (not BLAKE3: the mock
/// only needs it stable).
fn content_id(name: &str, data: &[u8]) -> AttachmentId {
    let mut hex = String::with_capacity(64);
    for seed in 0..4u64 {
        let mut h = DefaultHasher::new();
        seed.hash(&mut h);
        name.hash(&mut h);
        data.hash(&mut h);
        hex.push_str(&format!("{:016x}", h.finish()));
    }
    AttachmentId::parse(&hex).expect("64 hex chars")
}

fn first_line(s: &str) -> String { s.lines().next().unwrap_or("").trim().chars().take(120).collect() }

impl MockInner {
    /// Answer one of the agentic-UI requests.
    pub(super) fn handle_agentic(&self, this: &Arc<MockInner>, db: &mut Db, request: Request) -> Result<Response, String> {
        Ok(match request {
            Request::AgentStatus { category } => {
                let mut v: Vec<AgentStatusEntry> =
                    db.agents.iter().filter(|a| category.is_none_or(|c| a.category == c)).map(|a| Self::status_entry(db, a)).collect();
                v.sort_by_key(|a| (a.lifecycle, handle(&a.agent.spec.name)));
                Response::AgentStatuses(v)
            }
            Request::AgentOn { agent, deliver } => Response::AgentSwitched(self.agent_on(this, db, agent, deliver)?),
            Request::AgentOff { agent, confirm_busy } => Response::AgentSwitched(self.agent_off(db, agent, confirm_busy)?),
            Request::PostMessage { room, text, attachments } => Response::Posted(self.post(this, db, room, text, attachments)?),
            Request::AddAttachment { category, source } => {
                if !db.categories.iter().any(|c| c.id == category) {
                    return Err(not_found("category"));
                }
                Response::Attachment(Self::add_attachment(db, source)?)
            }
            Request::ReadAttachment { id } => {
                let s = db.agentic.attachments.get(&id).ok_or_else(|| not_found("attachment"))?;
                let path = match &s.source {
                    Ok(p) => p.clone(),
                    Err(bytes) => {
                        let dir = match std::env::var_os("MLC_HOME") {
                            Some(home) => PathBuf::from(home).join("mock-attachments"),
                            None => std::env::temp_dir().join("malachite-mock-attachments"),
                        };
                        let p = dir.join(id.as_str());
                        if !p.is_file() {
                            std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&p, bytes)).map_err(|e| rpc_err(ErrorCode::Internal, e.to_string()))?;
                        }
                        p
                    }
                };
                Response::AttachmentFile { path, size: s.attachment.size }
            }
            other => return Err(rpc_err(ErrorCode::Internal, format!("not an agentic request: {other:?}"))),
        })
    }

    fn status_entry(db: &Db, a: &AgentInfo) -> AgentStatusEntry {
        let lifecycle = a.state.lifecycle();
        let current_task = (lifecycle == Lifecycle::Busy)
            .then(|| db.messages.get(&a.room)?.iter().rev().find(|m| m.author == Author::Human).map(|m| first_line(&m.text())))
            .flatten();
        AgentStatusEntry {
            agent: a.clone(),
            lifecycle,
            current_task,
            last_active_ms: db.agentic.last_active.get(&a.id).copied().unwrap_or(a.created_ms),
            resident: lifecycle.is_online(),
            builtin: handle(&a.spec.name) == CHORDINATOR,
        }
    }

    pub(super) fn find_agent(db: &Db, agent: &AgentRef) -> Result<AgentId, String> {
        match agent {
            AgentRef::Id { id } => db.agents.iter().find(|a| a.id == *id).map(|a| a.id).ok_or_else(|| not_found("agent")),
            AgentRef::Name { category, name } => db
                .agents
                .iter()
                .filter(|a| a.category == *category && mention::matches(&a.spec.name, name))
                .min_by_key(|a| a.state.lifecycle() == Lifecycle::Offline)
                .map(|a| a.id)
                .ok_or_else(|| {
                    if handle(name) == CHORDINATOR {
                        rpc_err(ErrorCode::Unavailable, "the mock has no Chordinator")
                    } else {
                        rpc_err(ErrorCode::NotFound, format!("no agent named @{} in this project", handle(name)))
                    }
                }),
        }
    }

    fn set_state(&self, db: &mut Db, id: AgentId, state: AgentState) -> AgentInfo {
        let a = db.agents.iter_mut().find(|a| a.id == id).expect("known agent");
        a.state = state;
        let a = a.clone();
        self.emit(Event::AgentUpserted(a.clone()));
        a
    }

    fn agent_on(&self, this: &Arc<MockInner>, db: &mut Db, agent: AgentRef, deliver: Option<MessageId>) -> Result<AgentSwitch, String> {
        let id = Self::find_agent(db, &agent)?;
        let info = db.agents.iter().find(|a| a.id == id).cloned().expect("found");
        let outcome = if info.state.lifecycle().is_online() {
            SwitchOutcome::Unchanged
        } else {
            self.set_state(db, id, AgentState::Idle);
            db.agentic.last_active.insert(id, now_ms());
            SwitchOutcome::Done { evicted: self.enforce_cap(db, id) }
        };
        if let Some(msg) = deliver {
            let (prompt, text) = db
                .messages
                .values()
                .flatten()
                .find(|m| m.id == msg)
                .map(|m| ((m.room, m.id), mention::parse(&m.text()).body))
                .ok_or_else(|| not_found("message"))?;
            self.queue_turn(this, db, id, Some(prompt), text);
        }
        let a = db.agents.iter().find(|a| a.id == id).expect("found");
        Ok(AgentSwitch { status: Self::status_entry(db, a), outcome })
    }

    /// Turn off least recently active idle agents (never `keep`, a busy one or
    /// the Chordinator) until at most `agents.max_online` are online.
    fn enforce_cap(&self, db: &mut Db, keep: AgentId) -> Vec<AgentId> {
        let max = db.settings.get(MAX_ONLINE_SETTING).and_then(|v| v.as_u64()).unwrap_or(DEFAULT_MAX_ONLINE as u64).max(1) as usize;
        let online = db.agents.iter().filter(|a| a.state.lifecycle().is_online()).count();
        let mut idle: Vec<(Millis, AgentId)> = db
            .agents
            .iter()
            .filter(|a| a.id != keep && a.state.lifecycle() == Lifecycle::OnlineIdle && handle(&a.spec.name) != CHORDINATOR)
            .map(|a| (db.agentic.last_active.get(&a.id).copied().unwrap_or(a.created_ms), a.id))
            .collect();
        idle.sort();
        let evicted: Vec<AgentId> = idle.into_iter().take(online.saturating_sub(max)).map(|(_, id)| id).collect();
        for id in &evicted {
            Self::stop_worker(db, *id);
            self.set_state(db, *id, AgentState::Stopped);
            self.sz_release(db, &ProcOwner::Agent(*id));
        }
        evicted
    }

    fn agent_off(&self, db: &mut Db, agent: AgentRef, confirm_busy: bool) -> Result<AgentSwitch, String> {
        if let AgentRef::Name { name, .. } = &agent
            && handle(name) == CHORDINATOR
            && Self::find_agent(db, &agent).is_err()
        {
            return Err(rpc_err(ErrorCode::BadRequest, "@chordinator can't be turned off"));
        }
        let id = Self::find_agent(db, &agent)?;
        let info = db.agents.iter().find(|a| a.id == id).cloned().expect("found");
        let lifecycle = info.state.lifecycle();
        let outcome = if handle(&info.spec.name) == CHORDINATOR {
            SwitchOutcome::Refused { reason: "@chordinator can't be turned off".into() }
        } else if lifecycle == Lifecycle::Offline {
            SwitchOutcome::Unchanged
        } else if lifecycle == Lifecycle::Busy && !confirm_busy {
            let doing = match &info.state {
                AgentState::RunningTool { name } => format!("running {name}"),
                AgentState::AwaitingPermission { .. } => "waiting for a permission answer".into(),
                _ => "thinking".into(),
            };
            SwitchOutcome::NeedsConfirm { reason: format!("@{} is busy ({doing}); turning it off cancels its current turn", handle(&info.spec.name)) }
        } else {
            Self::stop_worker(db, id);
            // Withdraw what it was waiting on.
            let pending: Vec<PermissionId> = db.permissions.iter().filter(|p| p.agent == id).map(|p| p.id).collect();
            for p in pending {
                let _ = self.resolve_permission(db, p, PermissionResolution::Denied { reason: Some("agent turned off".into()) });
            }
            self.set_state(db, id, AgentState::Stopped);
            self.sz_release(db, &ProcOwner::Agent(id));
            SwitchOutcome::Done { evicted: vec![] }
        };
        let a = db.agents.iter().find(|a| a.id == id).expect("found");
        Ok(AgentSwitch { status: Self::status_entry(db, a), outcome })
    }

    fn post(&self, this: &Arc<MockInner>, db: &mut Db, room: Room, text: String, attachments: Vec<AttachmentId>) -> Result<PostResult, String> {
        let category = Self::room_category(db, room).ok_or_else(|| not_found("room"))?;
        if text.trim().is_empty() && attachments.is_empty() {
            return Err(rpc_err(ErrorCode::BadRequest, "the message is empty"));
        }
        let mut parts = Vec::new();
        if !text.trim().is_empty() {
            parts.push(Part::Text { text: text.clone() });
        }
        for id in &attachments {
            let s = db.agentic.attachments.get(id).ok_or_else(|| not_found("attachment"))?;
            parts.push(Part::Attachment { attachment: s.attachment.clone() });
        }
        let message =
            Message { id: MessageId::new(), category, room, author: Author::Human, created_ms: now_ms(), parts, status: MessageStatus::Complete, place: Default::default() };
        let message = self.insert_message(db, message);
        self.live_turn_posted(this, db, room);
        let parsed = mention::parse(&text);
        let mut mentions = Vec::new();
        for name in parsed.names() {
            let found = db
                .agents
                .iter()
                .filter(|a| a.category == category && mention::matches(&a.spec.name, name))
                .min_by_key(|a| a.state.lifecycle() == Lifecycle::Offline)
                .cloned();
            mentions.push(match found {
                Some(a) if a.state.lifecycle().is_online() => {
                    self.queue_turn(this, db, a.id, Some((room, message.id)), parsed.body.clone());
                    db.agentic.last_active.insert(a.id, now_ms());
                    MentionOutcome::Routed { agent: a.id, name: a.spec.name.clone() }
                }
                Some(a) => MentionOutcome::Offline { agent: a.id, name: a.spec.name.clone(), lifecycle: a.state.lifecycle() },
                None if handle(name) == CHORDINATOR => {
                    MentionOutcome::Unknown { name: name.to_string(), error: "the mock has no Chordinator; it is installed by mlcd".into() }
                }
                None => MentionOutcome::Unknown { name: name.to_string(), error: format!("no agent named @{} in this project", handle(name)) },
            });
        }
        let route = if !mentions.is_empty() {
            RouteOutcome::Addressed
        } else {
            match db.agents.iter().find(|a| a.room == room && a.state.lifecycle().is_online()).cloned() {
                Some(a) if !text.trim().is_empty() => {
                    self.queue_turn(this, db, a.id, Some((room, message.id)), text);
                    db.agentic.last_active.insert(a.id, now_ms());
                    RouteOutcome::DefaultAgent { agent: a.id, name: a.spec.name.clone() }
                }
                _ => RouteOutcome::Chat,
            }
        };
        Ok(PostResult { message, mentions, route })
    }

    pub(super) fn add_attachment(db: &mut Db, source: AttachmentSource) -> Result<Attachment, String> {
        let max = db.settings.get(att::MAX_BYTES_SETTING).and_then(|v| v.as_u64()).filter(|n| *n > 0).unwrap_or(att::DEFAULT_MAX_BYTES);
        let too_large = |name: &str, size: u64| rpc_err(ErrorCode::BadRequest, att::too_large(name, size, max));
        let (name, data, from) = match source {
            AttachmentSource::Bytes { name, data } => {
                let name = att::clean_name(&name, "pasted");
                if data.len() as u64 > max {
                    return Err(too_large(&name, data.len() as u64));
                }
                (name, data, None)
            }
            AttachmentSource::Path { path } => {
                let name = att::clean_name(&path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), "file");
                let meta = std::fs::metadata(&path).map_err(|_| not_found(format!("file {}", path.display())))?;
                if !meta.is_file() {
                    return Err(rpc_err(ErrorCode::BadRequest, format!("{name} is not a regular file")));
                }
                if meta.len() > max {
                    return Err(too_large(&name, meta.len()));
                }
                let data = std::fs::read(&path).map_err(|e| rpc_err(ErrorCode::Internal, format!("can't read {}: {e}", path.display())))?;
                (name, data, Some(path))
            }
        };
        let id = content_id(&name, &data);
        let (mut mime, kind, language) = att::describe(&name, &data);
        // Audio, video and archives: the content wins, like on the daemon (`media::sniff_media`).
        if let Some(m) = mlc_protocol::media::sniff_media(&data[..data.len().min(att::SNIFF_BYTES)]) {
            mime = m.to_string();
        }
        let attachment = Attachment { id: id.clone(), name, size: data.len() as u64, mime, kind, language };
        let source = match from {
            Some(p) => Ok(p),
            None => Err(data),
        };
        db.agentic.attachments.insert(id, Stored { attachment: attachment.clone(), source });
        Ok(attachment)
    }
}
