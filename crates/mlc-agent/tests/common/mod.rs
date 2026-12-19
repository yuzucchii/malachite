//! In-memory fake `AgentEnv` for tests.
#![allow(dead_code)]

use anyhow::{anyhow, Result};
use mlc_agent::{AgentCtx, AgentEnv, ChannelListing, DelegateOutput, DelegateRequest, DirEntry, ExecOutput, ExecRequest};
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
        let msgs: Vec<Message> = self.messages.lock().iter().filter(|m| m.room == room).cloned().collect();
        let skip = msgs.len().saturating_sub(limit as usize);
        Ok(msgs[skip..].to_vec())
    }

    async fn save_backend_session(&self, _ctx: &AgentCtx, session: &str) -> Result<()> {
        *self.saved_session.lock() = Some(session.to_string());
        Ok(())
    }

    async fn fs_read(&self, _ctx: &AgentCtx, path: &Path) -> Result<Vec<u8>> {
        self.files.lock().get(path).cloned().ok_or_else(|| anyhow!("{}: no such file", path.display()))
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
