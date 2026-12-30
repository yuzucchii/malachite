//! In-memory fake `AgentEnv` for tests.
#![allow(dead_code)]

use anyhow::{anyhow, Result};
use mlc_agent::{
    AgentCtx, AgentEnv, ChannelListing, DelegateOutput, DelegateRequest, DirEntry, ExecOutput, ExecRequest, GeneratedMedia, PerceiveRequest, Perceived,
    PermissionPeek, ToolReply,
};
use mlc_llm::MediaInput;
use mlc_protocol::*;
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

pub type PermAsk = (PermissionRequest, oneshot::Sender<PermissionResolution>);

pub struct FakeEnv {
    pub workdir: PathBuf,
    pub events: Mutex<Vec<Event>>,
    event_tx: mpsc::UnboundedSender<Event>,
    pub files: Mutex<BTreeMap<PathBuf, Vec<u8>>>,
    pub committed: Mutex<BTreeMap<PathBuf, Vec<u8>>>,
    pub commits: Mutex<Vec<ChangesetInfo>>,
    perm_tx: mpsc::UnboundedSender<PermAsk>,
    /// (command prefix, decision); default Allow.
    pub decisions: Mutex<Vec<(String, PolicyDecision)>>,
    pub exec_log: Mutex<Vec<String>>,
    pub messages: Mutex<Vec<Message>>,
    pub repo_map_text: Mutex<String>,
    pub channels: Vec<ChannelListing>,
    pub agents: Mutex<Vec<AgentInfo>>,
    pub saved_session: Mutex<Option<String>>,
    pub category: CategoryId,
    /// `release_task` calls (agent state at the time of the call).
    pub released: Mutex<Vec<AgentId>>,
    /// `process_released` calls (idle release of an external backend process).
    pub processes_released: Mutex<Vec<AgentId>>,
    /// What `delegates()` reports (default: none).
    pub delegate_clis: Mutex<Vec<String>>,
    /// `delegate` calls.
    pub delegated: Mutex<Vec<DelegateRequest>>,
    /// Scripted answers of the skill, plan and media methods (docs/specs/skills.md).
    pub fake: FakeSkills,
    /// Attachments, helpers and what the media-in methods were asked (docs/specs/capabilities.md section 5).
    pub media: FakeMedia,
    /// What `save_requests` stored (a test takes it away to see a conversation from before it was kept).
    pub requests: Mutex<Option<String>>,
    /// What `save_waiting` stored.
    pub waiting: Mutex<Option<String>>,
    /// What `message_deleted` says yes to.
    pub deleted: Mutex<Vec<MessageId>>,
    /// What `request_withdrawn` says yes to.
    pub withdrawn: Mutex<Vec<MessageId>>,
    /// A limit holds the agent, as in the daemon ([`FakeHold`]).
    pub hold: Mutex<FakeHold>,
    /// Reading the room waits for this one, when a test sets it.
    pub slow_room: Mutex<Option<Arc<tokio::sync::Notify>>>,
}

/// Does a limit hold the agent, so that `spend_check` refuses every turn until a test says it is over?
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum FakeHold {
    /// Limits are not noted.
    #[default]
    Off,
    /// The next limit holds it.
    Armed,
    Held,
}

/// What the media-in methods of [`FakeEnv`] know and answer, and how often they were called.
#[derive(Default)]
pub struct FakeMedia {
    /// Stored attachments with their bytes ([`FakeMedia::attach`]).
    pub stored: Mutex<Vec<(Attachment, Vec<u8>)>>,
    /// The route a helper answers with ("Gemini 3.5 Flash (vision helper)"); `None`: no helper (perceive fails).
    pub helper: Mutex<Option<String>>,
    /// What `effective()` resolves (`None`: nothing, the agent falls back to its model's facts).
    pub caps: Mutex<Option<ResolvedCapabilities>>,
    /// How long a helper takes.
    pub delay: Mutex<Option<Duration>>,
    /// What `fs_size` says of a path that is not in `files` (a file too big to keep here).
    pub sizes: Mutex<BTreeMap<PathBuf, u64>>,
    /// Preparing a file for the model fails (a broken image, a PDF over the limits).
    pub prepare_fails: std::sync::atomic::AtomicBool,
    /// Calls in order: `attachment_media:shot.png`, `prepare_media:shot.png`, `perceive:shot.png?question#pages`,
    /// `by_handle:attachment:att_…`, `file:shot.png`.
    pub calls: Mutex<Vec<String>>,
}

impl FakeMedia {
    /// Store a file as an attachment; its handle is `attachment:att_<12hex>` of its id.
    pub fn attach(&self, name: &str, mime: &str, data: &[u8]) -> Attachment {
        let mut stored = self.stored.lock();
        let n = stored.len() as u64 + 1;
        let kind = match mime {
            m if m.starts_with("image/") => AttachmentKind::Image,
            "application/pdf" => AttachmentKind::Pdf,
            m if m.starts_with("text/") => AttachmentKind::Text,
            _ => AttachmentKind::Binary,
        };
        let id = AttachmentId::parse(&format!("{:012x}{}", 0x3f9a_12bc_4500 + n, "0".repeat(52))).unwrap();
        let att = Attachment { id, name: name.into(), size: data.len() as u64, mime: mime.into(), kind, language: None };
        stored.push((att.clone(), data.to_vec()));
        att
    }
    pub fn count(&self, prefix: &str) -> usize { self.calls.lock().iter().filter(|c| c.starts_with(prefix)).count() }
    pub fn calls(&self) -> Vec<String> { self.calls.lock().clone() }
    fn bytes_of(&self, a: &Attachment) -> Option<Vec<u8>> { self.stored.lock().iter().find(|(s, _)| s.id == a.id).map(|(_, b)| b.clone()) }
}

/// A PNG header of `w`x`h` and some bytes (enough for the size and the type to be read).
pub fn png(w: u32, h: u32) -> Vec<u8> {
    let mut v = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    v.extend_from_slice(&w.to_be_bytes());
    v.extend_from_slice(&h.to_be_bytes());
    v.extend_from_slice(&[0x08, 0x06, 0, 0, 0, 0xff, 0xfe, 0xfd]);
    v
}

/// What the skill, plan, ask and media methods of [`FakeEnv`] answer, and what they were asked.
#[derive(Default)]
pub struct FakeSkills {
    pub skills_on: std::sync::atomic::AtomicBool,
    pub decisions_on: std::sync::atomic::AtomicBool,
    pub media_on: std::sync::atomic::AtomicBool,
    /// Calls in order: `skill_run:pdf/extract:a b`, `submit_plan:pdf`, `send_media:out/a.png`, ...
    pub calls: Mutex<Vec<String>>,
    /// Answer per method name (`skill_run`, `skill_load`, ...); a method without one answers `ToolReply::done("ok")`.
    pub replies: Mutex<std::collections::HashMap<&'static str, ToolReply>>,
    /// The loaded-skills block `loaded_skills_prompt` answers.
    pub prompt: Mutex<Option<String>>,
    /// What `peek_permission` answers (`None`: Fresh).
    pub peek: Mutex<Option<PermissionPeek>>,
    pub peeks: Mutex<Vec<String>>,
    pub tier: Mutex<Option<FormTier>>,
    pub stored: Mutex<Vec<GeneratedMedia>>,
    pub permission_calls: std::sync::atomic::AtomicU32,
    /// Guardrail preset `effective()` reports (`None`: the default, Basic).
    pub preset: Mutex<Option<GuardrailPreset>>,
    /// Set as the `loaded_skills_prompt` once `submit_plan` has been called (a load that completes with the plan).
    pub block_after_plan: Mutex<Option<String>>,
}

impl FakeSkills {
    pub fn enable(&self, skills: bool, decisions: bool, media: bool) {
        use std::sync::atomic::Ordering::SeqCst;
        self.skills_on.store(skills, SeqCst);
        self.decisions_on.store(decisions, SeqCst);
        self.media_on.store(media, SeqCst);
    }
    pub fn reply(&self, method: &'static str, r: ToolReply) { self.replies.lock().insert(method, r); }
    pub fn calls(&self) -> Vec<String> { self.calls.lock().clone() }
    pub fn count(&self, prefix: &str) -> usize { self.calls.lock().iter().filter(|c| c.starts_with(prefix)).count() }
    fn answer(&self, method: &'static str, call: String) -> ToolReply {
        self.calls.lock().push(call);
        self.replies.lock().get(method).cloned().unwrap_or_else(|| ToolReply::done("ok"))
    }
}

pub struct Harness {
    pub env: Arc<FakeEnv>,
    pub events: mpsc::UnboundedReceiver<Event>,
    pub perms: mpsc::UnboundedReceiver<PermAsk>,
    pub info: AgentInfo,
}

pub fn harness() -> Harness {
    let category = CategoryId::new();
    let general = Channel {
        id: ChannelId::new(),
        category,
        name: "general".into(),
        kind: ChannelKind::Text,
        topic: Some("main room".into()),
        position: 0,
        created_ms: 0,
        icon: None,
        icon_color: None,
    };
    let forum = Channel {
        id: ChannelId::new(),
        category,
        name: "tasks".into(),
        kind: ChannelKind::Forum,
        topic: None,
        position: 1,
        created_ms: 0,
        icon: None,
        icon_color: None,
    };
    let thread = ForumThread {
        id: ThreadId::new(),
        channel: forum.id,
        category,
        title: "port parser".into(),
        tags: vec![],
        created_ms: 0,
        updated_ms: 0,
    };
    let workdir = PathBuf::from("/fake/work/agent");
    let info = AgentInfo {
        id: AgentId::new(),
        category,
        room: Room::channel(general.id),
        spec: AgentSpec {
            name: "builder".into(),
            provider: ProviderId::Custom("mock".into()),
            model: "mock".into(),
            system_prompt: Some("You build things.".into()),
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: Default::default(),
        },
        state: AgentState::Idle,
        branch: "agent/builder-abcd".into(),
        workdir: workdir.clone(),
        input_tokens: 0,
        output_tokens: 0,
        created_ms: 0,
        meta: Default::default(),
    };
    let (event_tx, events) = mpsc::unbounded_channel();
    let (perm_tx, perms) = mpsc::unbounded_channel();
    let env = Arc::new(FakeEnv {
        workdir,
        events: Mutex::new(vec![]),
        event_tx,
        files: Mutex::new(BTreeMap::new()),
        committed: Mutex::new(BTreeMap::new()),
        commits: Mutex::new(vec![]),
        perm_tx,
        decisions: Mutex::new(vec![]),
        exec_log: Mutex::new(vec![]),
        messages: Mutex::new(vec![]),
        repo_map_text: Mutex::new("src/\n  main.rs: fn main()\n".into()),
        channels: vec![
            ChannelListing { channel: general, threads: vec![] },
            ChannelListing { channel: forum, threads: vec![thread] },
        ],
        agents: Mutex::new(vec![info.clone()]),
        saved_session: Mutex::new(None),
        category,
        released: Mutex::new(vec![]),
        processes_released: Mutex::new(vec![]),
        delegate_clis: Mutex::new(vec![]),
        delegated: Mutex::new(vec![]),
        fake: FakeSkills::default(),
        media: FakeMedia::default(),
        requests: Mutex::new(None),
        waiting: Mutex::new(None),
        deleted: Mutex::new(vec![]),
        withdrawn: Mutex::new(vec![]),
        hold: Default::default(),
        slow_room: Default::default(),
    });
    Harness { env, events, perms, info }
}

impl FakeEnv {
    fn rel(&self, p: &Path) -> String { p.strip_prefix(&self.workdir).unwrap_or(p).to_string_lossy().into_owned() }

    fn changes(&self) -> Vec<FileChange> {
        let files = self.files.lock();
        let base = self.committed.lock();
        let mut out = vec![];
        for (p, data) in files.iter() {
            match base.get(p) {
                None => out.push(FileChange { path: self.rel(p), kind: FileChangeKind::Added, diff: Some(format!("+++ {}\n", self.rel(p))) }),
                Some(old) if old != data => out.push(FileChange { path: self.rel(p), kind: FileChangeKind::Modified, diff: Some(format!("@@ {} @@\n", self.rel(p))) }),
                _ => {}
            }
        }
        for p in base.keys() {
            if !files.contains_key(p) {
                out.push(FileChange { path: self.rel(p), kind: FileChangeKind::Removed, diff: None });
            }
        }
        out
    }

    pub fn file(&self, rel: &str) -> Option<String> {
        self.files.lock().get(&self.workdir.join(rel)).map(|b| String::from_utf8_lossy(b).into_owned())
    }

    pub fn put_file(&self, rel: &str, content: &str) { self.files.lock().insert(self.workdir.join(rel), content.as_bytes().to_vec()); }

    pub fn decide(&self, prefix: &str, d: PolicyDecision) { self.decisions.lock().push((prefix.to_string(), d)); }
}

#[async_trait::async_trait]
impl AgentEnv for FakeEnv {
    fn emit(&self, event: Event) {
        self.events.lock().push(event.clone());
        let _ = self.event_tx.send(event);
    }

    async fn history(&self, _ctx: &AgentCtx, room: Room, limit: u32) -> Result<Vec<Message>> {
        let wait = self.slow_room.lock().take();
        if let Some(w) = wait {
            w.notified().await;
        }
        let msgs: Vec<Message> = self.messages.lock().iter().filter(|m| m.room == room).cloned().collect();
        let skip = msgs.len().saturating_sub(limit as usize);
        Ok(msgs[skip..].to_vec())
    }

    async fn save_backend_session(&self, _ctx: &AgentCtx, session: &str) -> Result<()> {
        *self.saved_session.lock() = Some(session.to_string());
        Ok(())
    }

    async fn load_backend_session(&self, _ctx: &AgentCtx) -> Result<Option<String>> { Ok(self.saved_session.lock().clone()) }

    async fn fs_read(&self, _ctx: &AgentCtx, path: &Path) -> Result<Vec<u8>> {
        self.files.lock().get(path).cloned().ok_or_else(|| anyhow!("{}: no such file", path.display()))
    }
    async fn fs_size(&self, _ctx: &AgentCtx, path: &Path) -> Option<u64> {
        self.files.lock().get(path).map(|b| b.len() as u64).or_else(|| self.media.sizes.lock().get(path).copied())
    }
    async fn fs_write(&self, _ctx: &AgentCtx, path: &Path, data: &[u8]) -> Result<()> {
        self.files.lock().insert(path.to_path_buf(), data.to_vec());
        Ok(())
    }
    async fn fs_list(&self, _ctx: &AgentCtx, path: &Path) -> Result<Vec<DirEntry>> {
        let mut out: BTreeMap<String, DirEntry> = BTreeMap::new();
        for (p, data) in self.files.lock().iter() {
            if let Ok(rest) = p.strip_prefix(path) {
                let mut comps = rest.components();
                let first = comps.next().unwrap().as_os_str().to_string_lossy().into_owned();
                let is_dir = comps.next().is_some();
                out.entry(first.clone()).or_insert(DirEntry { name: first, is_dir, size: if is_dir { 0 } else { data.len() as u64 } });
            }
        }
        Ok(out.into_values().collect())
    }

    async fn check_command(&self, _ctx: &AgentCtx, command: &str) -> PolicyDecision {
        for (prefix, d) in self.decisions.lock().iter() {
            if command.starts_with(prefix.as_str()) { return d.clone(); }
        }
        PolicyDecision::Allow
    }

    async fn request_permission(&self, request: PermissionRequest) -> PermissionResolution {
        self.fake.permission_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.emit(Event::PermissionRequested(request.clone()));
        let _ = self.perm_tx.send((request, tx));
        rx.await.unwrap_or(PermissionResolution::Denied { reason: Some("dropped".into()) })
    }

    async fn exec(&self, _ctx: &AgentCtx, req: ExecRequest) -> Result<ExecOutput> {
        self.exec_log.lock().push(req.command.clone());
        Ok(ExecOutput { exit_code: 0, stdout: format!("ran: {}\n", req.command), ..Default::default() })
    }

    async fn search_symbols(&self, _ctx: &AgentCtx, query: &str, _limit: u32) -> Result<Vec<SymbolHit>> {
        Ok(vec![SymbolHit { name: query.into(), kind: SymbolKind::Function, path: "src/main.rs".into(), line: 3, signature: format!("fn {query}()"), scope: None, score: 1 }])
    }
    async fn grep(&self, _ctx: &AgentCtx, _pattern: &str, _limit: u32) -> Result<Vec<GrepHit>> {
        Ok(vec![GrepHit { path: "src/main.rs".into(), line: 1, text: "fn main() {}".into() }])
    }
    async fn repo_map(&self, _ctx: &AgentCtx, _budget: u32, _focus: Option<&str>) -> Result<(String, u32)> {
        let t = self.repo_map_text.lock().clone();
        let n = mlc_llm::estimate_tokens(&t);
        Ok((t, n))
    }
    async fn outline(&self, _ctx: &AgentCtx, path: &str) -> Result<Vec<SymbolHit>> {
        Ok(vec![SymbolHit { name: "main".into(), kind: SymbolKind::Function, path: path.into(), line: 1, signature: "fn main()".into(), scope: None, score: 0 }])
    }

    async fn list_channels(&self, _ctx: &AgentCtx) -> Result<Vec<ChannelListing>> { Ok(self.channels.clone()) }
    async fn list_agents(&self, _ctx: &AgentCtx) -> Result<Vec<AgentInfo>> { Ok(self.agents.lock().clone()) }
    async fn post_message(&self, ctx: &AgentCtx, room: Room, text: &str) -> Result<Message> {
        let m = Message {
            id: MessageId::new(),
            category: ctx.category,
            room,
            author: Author::Agent(ctx.agent),
            created_ms: now_ms(),
            parts: vec![Part::Text { text: text.into() }],
            status: MessageStatus::Complete,
            place: Default::default(),
        };
        self.messages.lock().push(m.clone());
        Ok(m)
    }

    async fn vcs_status(&self, _ctx: &AgentCtx) -> Result<Vec<FileChange>> {
        Ok(self.changes().into_iter().map(|mut c| { c.diff = None; c }).collect())
    }
    async fn vcs_diff(&self, _ctx: &AgentCtx, path: Option<&str>) -> Result<Vec<FileChange>> {
        Ok(self.changes().into_iter().filter(|c| path.is_none_or(|p| c.path == p)).collect())
    }
    async fn commit(&self, ctx: &AgentCtx, message: &str) -> Result<Option<ChangesetInfo>> {
        let changes = self.changes();
        if changes.is_empty() { return Ok(None); }
        *self.committed.lock() = self.files.lock().clone();
        let mut commits = self.commits.lock();
        let n = commits.len() as u8 + 1;
        let cs = ChangesetInfo {
            id: ChangesetId([n; 32]),
            parents: vec![],
            author: Author::Agent(ctx.agent),
            branch: ctx.branch.clone(),
            message: message.into(),
            created_ms: now_ms(),
            files_changed: changes.len() as u32,
        };
        commits.push(cs.clone());
        Ok(Some(cs))
    }
    fn daemon_socket(&self) -> PathBuf { PathBuf::from("/fake/mlcd.sock") }
    fn mlc_binary(&self) -> PathBuf { PathBuf::from("/fake/bin/mlc") }

    async fn release_task(&self, ctx: &AgentCtx) -> Result<()> {
        self.released.lock().push(ctx.agent);
        Ok(())
    }

    async fn process_released(&self, ctx: &AgentCtx) { self.processes_released.lock().push(ctx.agent); }

    fn delegates(&self) -> Vec<String> { self.delegate_clis.lock().clone() }

    async fn delegate(&self, _ctx: &AgentCtx, req: DelegateRequest) -> Result<DelegateOutput> {
        let cli = req.cli.clone().unwrap_or_default();
        let text = format!("delegated answer to: {}", req.prompt);
        self.delegated.lock().push(req);
        Ok(DelegateOutput { cli, text, exit_code: 0, timed_out: false })
    }

    async fn delete_file(&self, _ctx: &AgentCtx, path: &str) -> Result<()> {
        self.files.lock().remove(&self.workdir.join(path)).map(|_| ()).ok_or_else(|| anyhow!("{path}: no such file"))
    }

    async fn effective(&self, _ctx: &AgentCtx) -> EffectiveTuning {
        let capabilities = self.media.caps.lock().clone();
        match *self.fake.preset.lock() {
            Some(preset) => EffectiveTuning { preset, compaction: CompactionPolicy::for_preset(preset), capabilities, ..Default::default() },
            None => EffectiveTuning { capabilities, ..Default::default() },
        }
    }

    async fn save_requests(&self, _ctx: &AgentCtx, requests: String) { *self.requests.lock() = Some(requests); }
    async fn save_waiting(&self, _ctx: &AgentCtx, waiting: Option<String>) { *self.waiting.lock() = waiting; }
    async fn load_waiting(&self, _ctx: &AgentCtx) -> Option<String> { self.waiting.lock().clone() }
    async fn spend_check(&self, _ctx: &AgentCtx) -> Option<String> { (*self.hold.lock() == FakeHold::Held).then(|| "Paused: a limit.".into()) }
    async fn limit_reached(&self, _ctx: &AgentCtx, _req: mlc_agent::HoldRequest) {
        let mut h = self.hold.lock();
        if *h == FakeHold::Armed {
            *h = FakeHold::Held;
        }
    }
    async fn load_requests(&self, _ctx: &AgentCtx) -> Option<String> { self.requests.lock().clone() }
    async fn message_deleted(&self, _ctx: &AgentCtx, message: MessageId) -> bool { self.deleted.lock().contains(&message) }
    async fn request_withdrawn(&self, _ctx: &AgentCtx, message: MessageId) -> bool { self.withdrawn.lock().contains(&message) }

    // ── media in ──
    async fn attachment_media(&self, _ctx: &AgentCtx, a: &Attachment) -> Result<MediaInput> {
        self.media.calls.lock().push(format!("attachment_media:{}", a.name));
        if self.media.prepare_fails.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(anyhow!("the image could not be decoded"));
        }
        let data = self.media.bytes_of(a).ok_or_else(|| anyhow!("{}: not stored", a.name))?;
        Ok(MediaInput::new(a.mime.clone(), a.name.clone(), data).with_tokens(900))
    }
    async fn prepare_media(&self, _ctx: &AgentCtx, name: &str, data: Vec<u8>) -> Result<MediaInput> {
        self.media.calls.lock().push(format!("prepare_media:{name}"));
        if self.media.prepare_fails.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(anyhow!("the image could not be decoded"));
        }
        let mime = attachment::sniff_mime(&data).unwrap_or("application/octet-stream");
        Ok(MediaInput::new(mime, name, data).with_tokens(900))
    }
    async fn perceive(&self, _ctx: &AgentCtx, req: PerceiveRequest) -> Result<Perceived> {
        self.media.calls.lock().push(format!("perceive:{}?{}#{}", req.name, req.question.clone().unwrap_or_default(), req.pages.clone().unwrap_or_default()));
        let delay = *self.media.delay.lock();
        if let Some(d) = delay {
            tokio::time::sleep(d).await;
        }
        let Some(route) = self.media.helper.lock().clone() else { return Err(anyhow!("no helper is set up")) };
        Ok(Perceived { text: format!("A red Save button on a grey dialog ({}, {} bytes).", req.name, req.data.len()), route, tokens: 25, cached: false })
    }
    async fn attachment_by_handle(&self, _ctx: &AgentCtx, handle: &str) -> Result<(Attachment, Vec<u8>)> {
        self.media.calls.lock().push(format!("by_handle:{handle}"));
        let h = handle.strip_prefix("attachment:").unwrap_or(handle);
        self.media.stored.lock().iter().find(|(a, _)| format!("{:?}", a.id) == h).cloned().ok_or_else(|| anyhow!("no attachment {handle} in this project"))
    }
    async fn attachment_file(&self, ctx: &AgentCtx, a: &Attachment) -> Result<PathBuf> {
        self.media.calls.lock().push(format!("file:{}", a.name));
        Ok(PathBuf::from(format!("/fake/inbox/{}/{}", ctx.agent, a.name)))
    }
    async fn read_dirs(&self, ctx: &AgentCtx) -> Vec<PathBuf> { vec![PathBuf::from(format!("/fake/inbox/{}", ctx.agent))] }

    // ── skills, plans, forms and media ──
    fn skills_enabled(&self) -> bool { self.fake.skills_on.load(std::sync::atomic::Ordering::SeqCst) }
    fn decisions_enabled(&self) -> bool { self.fake.decisions_on.load(std::sync::atomic::Ordering::SeqCst) }
    fn media_enabled(&self) -> bool { self.fake.media_on.load(std::sync::atomic::Ordering::SeqCst) }
    fn form_tier(&self) -> FormTier { self.fake.tier.lock().unwrap_or_default() }
    async fn skill_install(&self, _ctx: &AgentCtx, source: &str, subdir: Option<&str>) -> Result<ToolReply> {
        Ok(self.fake.answer("skill_install", format!("skill_install:{source}:{}", subdir.unwrap_or(""))))
    }
    async fn skill_list(&self, _ctx: &AgentCtx) -> Result<ToolReply> { Ok(self.fake.answer("skill_list", "skill_list".into())) }
    async fn skill_load(&self, _ctx: &AgentCtx, name: &str) -> Result<ToolReply> { Ok(self.fake.answer("skill_load", format!("skill_load:{name}"))) }
    async fn skill_run(&self, _ctx: &AgentCtx, run: SkillInvocation) -> Result<ToolReply> {
        Ok(self.fake.answer("skill_run", format!("skill_run:{}/{}:{}", run.skill, run.command, run.args)))
    }
    async fn submit_plan(&self, _ctx: &AgentCtx, plan: PlanInput) -> Result<ToolReply> {
        if let Some(b) = self.fake.block_after_plan.lock().take() { *self.fake.prompt.lock() = Some(b); }
        Ok(self.fake.answer("submit_plan", format!("submit_plan:{}", plan.skill.clone().unwrap_or_default())))
    }
    async fn ask_user(&self, _ctx: &AgentCtx, form: Form) -> Result<ToolReply> {
        Ok(self.fake.answer("ask_user", format!("ask_user:{}", form.questions.len())))
    }
    async fn loaded_skills_prompt(&self, _ctx: &AgentCtx) -> Option<String> { self.fake.prompt.lock().clone() }
    async fn peek_permission(&self, _ctx: &AgentCtx, signature: &str, _subject: &PermissionSubject) -> PermissionPeek {
        self.fake.peeks.lock().push(signature.to_string());
        self.fake.peek.lock().clone().unwrap_or(PermissionPeek::Fresh)
    }
    async fn send_media(&self, _ctx: &AgentCtx, req: SendMediaInput) -> Result<ToolReply> {
        Ok(self.fake.answer("send_media", format!("send_media:{}", req.path)))
    }
    async fn convert_media(&self, _ctx: &AgentCtx, req: ConvertInput) -> Result<ToolReply> {
        Ok(self.fake.answer("convert_media", format!("convert_media:{}>{}", req.input, req.output)))
    }
    async fn store_media(&self, _ctx: &AgentCtx, media: GeneratedMedia) -> Result<Attachment> {
        let n = self.fake.stored.lock().len();
        let att = Attachment {
            id: AttachmentId::parse(&format!("{:064x}", n + 1)).unwrap(),
            name: media.name.clone().unwrap_or_else(|| "generated".into()),
            size: media.data.len() as u64,
            mime: media.mime.clone(),
            kind: AttachmentKind::Binary,
            language: None,
        };
        // As the daemon does: what the model made is an attachment like any other.
        self.media.stored.lock().push((att.clone(), media.data.clone()));
        self.fake.stored.lock().push(media);
        Ok(att)
    }
}

/// Wait (max 5s) for an event matching `pred`.
pub async fn wait_event(rx: &mut mpsc::UnboundedReceiver<Event>, mut pred: impl FnMut(&Event) -> bool) -> Event {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let ev = rx.recv().await.expect("event channel closed");
            if pred(&ev) { return ev; }
        }
    })
    .await
    .expect("timed out waiting for event")
}

pub async fn wait_finished(rx: &mut mpsc::UnboundedReceiver<Event>) -> MessageStatus {
    match wait_event(rx, |e| matches!(e, Event::MessageFinished { .. })).await {
        Event::MessageFinished { status, .. } => status,
        _ => unreachable!(),
    }
}

/// Rebuild the agent's messages from the event log.
pub fn messages_from_events(events: &[Event]) -> Vec<Message> {
    let mut out: Vec<Message> = vec![];
    for e in events {
        match e {
            Event::MessageCreated(m) => out.push(m.clone()),
            Event::MessageDelta { id, delta, .. } => {
                if let Some(m) = out.iter_mut().find(|m| m.id == *id) { m.apply(delta); }
            }
            Event::MessageFinished { id, status, .. } => {
                if let Some(m) = out.iter_mut().find(|m| m.id == *id) { m.status = status.clone(); }
            }
            _ => {}
        }
    }
    out
}
