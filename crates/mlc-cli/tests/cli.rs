//! End-to-end tests: the real `mlc` binary against a fake `mlcd` and a fake
//! sub-zero, both speaking `mlc_protocol::wire` on temp Unix sockets.
//!
//! Every `mlc` runs with `MLC_HOME` and `HOME` pointed at the test's temp dir,
//! `MLC_SUBZERO=inproc` (the only test escape hatch; it is honoured only with
//! `MLC_HOME`) and `MLC_SUBZERO_SOCKET` at the fake sub-zero. Each child has a
//! timeout and is killed on drop.

use mlc_protocol::subzero::*;
use mlc_protocol::wire::{read_frame, write_frame};
use mlc_protocol::*;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};

/// Max run time of one `mlc` child.
const MLC_TIMEOUT: Duration = Duration::from_secs(60);

/// The `(icon, color)` of a `SetChannelIcon`: left out, reset (`Some(None)`) or a name.
type IconPatch = (Option<Option<String>>, Option<Option<String>>);

struct World {
    cat: Category,
    general: Channel,
    tasks: Channel,
    thread: ForumThread,
    agent: AgentInfo,
    history: Vec<Message>,
    perm: std::sync::Mutex<Option<PermissionRequest>>,
    memory_id: MemoryId,
    merges: std::sync::Mutex<Vec<PendingMerge>>,
    // C3: the fake sub-zero schedule list behind mlcd's proxy.
    schedules: std::sync::Mutex<Vec<mlc_protocol::schedule::Schedule>>,
    /// The icon and color of `#general`, which `SetChannelIcon` changes.
    look: std::sync::Mutex<(Option<String>, Option<String>)>,
    /// Every `SetChannelIcon` the fake received, as sent: `(icon, color)`.
    icon_requests: std::sync::Mutex<Vec<IconPatch>>,
}

fn world() -> World {
    let cat = Category {
        id: CategoryId::new(),
        name: "demo".into(),
        root: PathBuf::from("/tmp/demo"),
        position: 0,
        created_ms: now_ms(),
    };
    let general = Channel {
        id: ChannelId::new(),
        category: cat.id,
        name: "general".into(),
        kind: ChannelKind::Text,
        topic: None,
        position: 0,
        created_ms: now_ms(),
        icon: None,
        icon_color: None,
    };
    let tasks = Channel {
        id: ChannelId::new(),
        category: cat.id,
        name: "tasks".into(),
        kind: ChannelKind::Forum,
        topic: None,
        position: 1,
        created_ms: now_ms(),
        icon: None,
        icon_color: None,
    };
    let thread = ForumThread {
        id: ThreadId::new(),
        channel: tasks.id,
        category: cat.id,
        title: "fix bug".into(),
        tags: vec![],
        created_ms: now_ms(),
        updated_ms: now_ms(),
    };
    let agent = AgentInfo {
        id: AgentId::new(),
        category: cat.id,
        room: Room::channel(general.id),
        spec: AgentSpec {
            name: "coder".into(),
            provider: ProviderId::Custom("mock".into()),
            model: "echo".into(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: Default::default(),
        },
        state: AgentState::Idle,
        branch: "agent/coder-abcd".into(),
        workdir: PathBuf::from("/tmp/w"),
        input_tokens: 10,
        output_tokens: 5,
        created_ms: now_ms(),
        meta: Default::default(),
    };
    let history = vec![Message {
        id: MessageId::new(),
        category: cat.id,
        room: Room::thread(tasks.id, thread.id),
        author: Author::Human,
        created_ms: now_ms(),
        parts: vec![Part::Text {
            text: "the flaky test is in parser.rs".into(),
        }],
        status: MessageStatus::Complete,
        place: Default::default(),
    }];
    World {
        merges: std::sync::Mutex::new(vec![fake_merge(&agent)]),
        schedules: std::sync::Mutex::new(vec![]),
        look: Default::default(),
        icon_requests: Default::default(),
        cat,
        general,
        tasks,
        thread,
        agent,
        history,
        perm: Default::default(),
        memory_id: MemoryId::new(),
    }
}

impl World {
    /// `#general` with the icon and color set so far.
    fn general_now(&self) -> Channel {
        let (icon, icon_color) = self.look.lock().unwrap().clone();
        Channel { icon, icon_color, ..self.general.clone() }
    }
}

/// The fake's agent as a status row: busy with a task, or offline.
fn fake_status(w: &World, busy: bool) -> lifecycle::AgentStatusEntry {
    let mut agent = w.agent.clone();
    agent.state = if busy {
        AgentState::Thinking
    } else {
        AgentState::Stopped
    };
    lifecycle::AgentStatusEntry {
        lifecycle: agent.state.lifecycle(),
        agent,
        current_task: busy.then(|| "fix the parser".into()),
        last_active_ms: now_ms(),
        resident: busy,
        builtin: false,
    }
}

/// One merge of the agent's branch into main, waiting on `notes.txt`.
fn fake_merge(agent: &AgentInfo) -> PendingMerge {
    let change = |byte: u8, author: Author, branch: &str, message: &str| ChangesetInfo {
        id: ChangesetId([byte; 32]),
        parents: vec![],
        author,
        branch: branch.into(),
        message: message.into(),
        created_ms: now_ms() - 60_000,
        files_changed: 1,
    };
    let cand = |side, change| ConflictCandidate { side, kind: CandidateKind::File, change: Some(change) };
    PendingMerge {
        id: "0123456789abcdef".into(),
        into: "main".into(),
        from: Some(agent.branch.clone()),
        ours: ChangesetId([0x11; 32]),
        theirs: ChangesetId([0x22; 32]),
        author: Author::Human,
        message: format!("merge {} into main", agent.branch),
        created_ms: now_ms() - 60_000,
        files: vec![ConflictFile {
            path: "notes.txt".into(),
            candidates: vec![
                cand(CandidateSide::Ours, change(0x11, Author::Human, "main", "your note")),
                cand(CandidateSide::Theirs, change(0x22, Author::Agent(agent.id), &agent.branch, "coder's note")),
            ],
            decision: None,
            question: Some(ConflictQuestion { by: Author::Agent(agent.id), text: "keep both?".into(), asked_ms: now_ms() }),
        }],
        combined: vec![],
    }
}

fn fake_merge_answer(w: &World, req: Request) -> Result<Response, RpcError> {
    let mut merges = w.merges.lock().unwrap();
    let find = |merges: &mut Vec<PendingMerge>, id: &str| {
        merges.iter().position(|m| m.id == id).ok_or_else(|| RpcError::not_found(format!("a merge `{id}` waiting for decisions")))
    };
    match req {
        Request::PendingMerges { .. } => Ok(Response::PendingMerges(merges.clone())),
        Request::ResolveFile { merge, path, pick, why, .. } => {
            let i = find(&mut merges, &merge)?;
            let f = merges[i].files.iter_mut().find(|f| f.path == path).ok_or_else(|| RpcError::not_found(path.clone()))?;
            let pick = match pick {
                ConflictChoice::Undecided => None,
                ConflictChoice::Side { side } => Some(ConflictPick::Side { side }),
                ConflictChoice::Change { change } => Some(ConflictPick::Side {
                    side: f.candidate_by_change(&change).map_err(RpcError::bad_request)?.side,
                }),
                ConflictChoice::Draft { .. } | ConflictChoice::ToAgent => None,
                ConflictChoice::Combined { .. } | ConflictChoice::Parts { .. } | ConflictChoice::File { .. } => Some(ConflictPick::Combined),
            };
            f.decision = pick.map(|pick| ConflictDecision { pick, result: CandidateKind::File, by: Author::Human, why, decided_ms: now_ms() });
            Ok(Response::PendingMerge(merges[i].clone()))
        }
        Request::ShowVersion { merge, path, candidate, .. } => {
            let i = find(&mut merges, &merge)?;
            let side = match candidate {
                CandidateRef::Side { side } => Some(side),
                CandidateRef::Change { change } => Some(merges[i].files[0].candidate_by_change(&change).map_err(RpcError::bad_request)?.side),
                CandidateRef::Decided => None,
            };
            let text = format!("{} text of {path}\n", side.map(|s| s.label()).unwrap_or("decided"));
            Ok(Response::VersionContents(VersionContents {
                path,
                side,
                change: None,
                kind: CandidateKind::File,
                size: text.len() as u64,
                text: Some(text),
                truncated: false,
            }))
        }
        Request::FinishMerge { merge, .. } => {
            let i = find(&mut merges, &merge)?;
            if !merges[i].is_ready() {
                return Err(RpcError::new(ErrorCode::Conflict, "the merge still waits for a decision on notes.txt"));
            }
            merges.remove(i);
            Ok(Response::Merged { head: ChangesetId([0x33; 32]), conflicts: vec![], merge: None })
        }
        Request::AbortMerge { merge, .. } => {
            let i = find(&mut merges, &merge)?;
            merges.remove(i);
            Ok(Response::Ok)
        }
        other => Err(RpcError::bad_request(format!("not a merge request: {other:?}"))),
    }
}

async fn send(w: &mut tokio::net::unix::OwnedWriteHalf, f: ServerFrame) {
    write_frame(w, &f).await.unwrap();
}

async fn ev(w: &mut tokio::net::unix::OwnedWriteHalf, subscribed: bool, event: Event) {
    if subscribed {
        send(w, ServerFrame::Event { event }).await;
    }
}

async fn serve_conn(stream: UnixStream, w: Arc<World>) {
    let (mut rd, mut wr) = stream.into_split();
    let mut subscribed = false;
    while let Ok(Some(frame)) = read_frame::<_, ClientFrame>(&mut rd).await {
        let id = frame.id;
        let mut after: Vec<Event> = vec![];
        let asks_who = matches!(frame.request, Request::PostMessage { .. });
        let result: Result<Response, RpcError> = match frame.request {
            Request::Hello { .. } => Ok(Response::Hello {
                protocol_version: PROTOCOL_VERSION,
                daemon_version: "0.1.0-fake".into(),
                build: None,
            }),
            Request::Subscribe { .. } => {
                subscribed = true;
                Ok(Response::Ok)
            }
            Request::ListCategories => Ok(Response::Categories(vec![w.cat.clone()])),
            Request::ListChannels { category } if category == w.cat.id => {
                Ok(Response::Channels(vec![w.general_now(), w.tasks.clone()]))
            }
            // Like mlcd: a forum refuses, only the parts sent are checked and changed, the answer is
            // the channel as stored.
            Request::SetChannelIcon { id, icon, color } if id == w.general.id => {
                use mlc_protocol::appearance::{check_color, check_icon};
                w.icon_requests.lock().unwrap().push((icon.clone(), color.clone()));
                let icon = icon.map(|n| check_icon(n.as_deref())).transpose();
                let color = color.map(|n| check_color(n.as_deref())).transpose();
                match (icon, color) {
                    (Ok(icon), Ok(color)) => {
                        let mut look = w.look.lock().unwrap();
                        if let Some(icon) = icon {
                            look.0 = icon;
                        }
                        if let Some(color) = color {
                            look.1 = color;
                        }
                        drop(look);
                        Ok(Response::Channel(w.general_now()))
                    }
                    (Err(e), _) | (_, Err(e)) => Err(RpcError::bad_request(e)),
                }
            }
            Request::SetChannelIcon { id, .. } if id == w.tasks.id => Err(RpcError::bad_request(
                "only text channels can have their icon changed: a forum keeps its own",
            )),
            Request::ListChannels { .. } => Ok(Response::Channels(vec![])),
            Request::ListThreads { forum } if forum == w.tasks.id => {
                Ok(Response::Threads(vec![w.thread.clone()]))
            }
            Request::ListThreads { .. } => Ok(Response::Threads(vec![])),
            Request::ListAgents { .. } => Ok(Response::Agents(vec![w.agent.clone()])),
            // ── C1 lifecycle: the fake's agent is busy with one task ──
            Request::AgentStatus { .. } => Ok(Response::AgentStatuses(vec![fake_status(&w, true)])),
            Request::AgentOn { .. } => Ok(Response::AgentSwitched(lifecycle::AgentSwitch {
                status: fake_status(&w, true),
                outcome: lifecycle::SwitchOutcome::Unchanged,
            })),
            Request::AgentOff {
                confirm_busy: false,
                ..
            } => Ok(Response::AgentSwitched(lifecycle::AgentSwitch {
                status: fake_status(&w, true),
                outcome: lifecycle::SwitchOutcome::NeedsConfirm {
                    reason: "@coder is busy with \"fix the parser\"".into(),
                },
            })),
            Request::AgentOff { .. } => Ok(Response::AgentSwitched(lifecycle::AgentSwitch {
                status: fake_status(&w, false),
                outcome: lifecycle::SwitchOutcome::Done { evicted: vec![] },
            })),
            Request::History { room, .. } => Ok(Response::Messages(
                w.history
                    .iter()
                    .filter(|m| m.room == room)
                    .cloned()
                    .collect(),
            )),
            Request::ListPermissions { .. } => Ok(Response::Permissions(vec![])),
            // Never answered: one-shot deadlines and the MCP drain grace.
            Request::RepoMap { .. } | Request::InvokeTool { .. } => {
                std::future::pending::<Result<Response, RpcError>>().await
            }
            Request::AuthStatus => Ok(Response::AuthStatus(vec![AuthStatus {
                provider: ProviderId::Xai,
                state: AuthState::SignedOut,
            }])),
            Request::CheckCommand { command, .. } => {
                Ok(Response::Decision(if command.starts_with("rm") {
                    PolicyDecision::Deny {
                        reason: "rm is hard-locked".into(),
                    }
                } else {
                    PolicyDecision::Allow
                }))
            }
            Request::SendMessage { room, text } | Request::PostMessage { room, text, .. } => {
                let human = Message {
                    id: MessageId::new(),
                    category: w.cat.id,
                    room,
                    author: Author::Human,
                    created_ms: now_ms(),
                    parts: vec![Part::Text { text: text.clone() }],
                    status: MessageStatus::Complete,
                    place: Default::default(),
                };
                after.push(Event::MessageCreated(human.clone()));
                if text == "deploy" {
                    let req = PermissionRequest {
                        id: PermissionId::new(),
                        agent: w.agent.id,
                        category: w.cat.id,
                        subject: PermissionSubject::Command {
                            command: "./deploy.sh".into(),
                            cwd: "/tmp/w".into(),
                        },
                        reason: "unknown binary".into(),
                        signature: "./deploy.sh".into(),
                        resolution: PermissionResolution::Pending,
                        created_ms: now_ms(),
                        deadline_ms: None,
                        decided_by_timeout: false,
                        recommended: None,
                    };
                    *w.perm.lock().unwrap() = Some(req.clone());
                    after.push(Event::PermissionRequested(req));
                } else if room == w.agent.room {
                    let reply = Message {
                        id: MessageId::new(),
                        category: w.cat.id,
                        room,
                        author: Author::Agent(w.agent.id),
                        created_ms: now_ms(),
                        parts: vec![],
                        status: MessageStatus::Streaming,
                        place: Default::default(),
                    };
                    let d = |delta: PartDelta| Event::MessageDelta {
                        id: reply.id,
                        category: w.cat.id,
                        room,
                        delta,
                    };
                    after.push(Event::MessageCreated(reply.clone()));
                    after.push(d(PartDelta::Reasoning {
                        index: 0,
                        text: "pondering".into(),
                    }));
                    after.push(d(PartDelta::Text {
                        index: 1,
                        text: "echo: ".into(),
                    }));
                    after.push(d(PartDelta::Text {
                        index: 1,
                        text: text.clone(),
                    }));
                    after.push(d(PartDelta::Push {
                        part: Part::ToolCall {
                            call_id: "c1".into(),
                            name: "bash".into(),
                            input: serde_json::json!({ "command": "cargo test" }),
                        },
                    }));
                    after.push(Event::MessageFinished {
                        id: reply.id,
                        category: w.cat.id,
                        room,
                        status: MessageStatus::Complete,
                    });
                }
                let route = RouteOutcome::DefaultAgent { agent: w.agent.id, name: w.agent.spec.name.clone() };
                Ok(match asks_who {
                    true => Response::Posted(PostResult { message: human, mentions: vec![], route }),
                    false => Response::Message(human),
                })
            }
            Request::ResolvePermission {
                id,
                allow,
                scope,
                reason,
            } => {
                let req = w.perm.lock().unwrap().take();
                match req {
                    Some(mut req) if req.id == id => {
                        req.resolution = if allow {
                            PermissionResolution::Allowed { scope }
                        } else {
                            PermissionResolution::Denied { reason }
                        };
                        after.push(Event::PermissionResolved(req));
                        after.push(Event::MessageCreated(Message {
                            id: MessageId::new(),
                            category: w.cat.id,
                            room: w.agent.room,
                            author: Author::Agent(w.agent.id),
                            created_ms: now_ms(),
                            parts: vec![Part::Text {
                                text: if allow {
                                    "deployed".into()
                                } else {
                                    "not deploying".into()
                                },
                            }],
                            status: MessageStatus::Complete,
                            place: Default::default(),
                        }));
                        Ok(Response::Ok)
                    }
                    _ => Err(RpcError::not_found("permission")),
                }
            }
            Request::UndoChange { branch, change, .. } => {
                let branch = branch.unwrap_or_else(|| "main".into());
                Ok(Response::Undone { head: fake_change(&branch, &format!("undo {change}")) })
            }
            Request::VcsUndo { branch, .. } => {
                let branch = branch.unwrap_or_else(|| "main".into());
                if branch == "fresh" {
                    Err(RpcError::new(
                        ErrorCode::Conflict,
                        "nothing more to undo on fresh",
                    ))
                } else {
                    Ok(Response::Undone {
                        head: fake_change(&branch, "import the project"),
                    })
                }
            }
            Request::DeletedBranches { .. } => Ok(Response::DeletedBranches(vec![
                DeletedBranch {
                    name: "agent/old-1a2b".into(),
                    deleted_ms: now_ms() - 2 * 3_600_000,
                    owner: Some(w.agent.id),
                    last_change: Some(fake_change("agent/old-1a2b", "add the parser\nmore")),
                },
                DeletedBranch {
                    name: "scratch".into(),
                    deleted_ms: now_ms() - 10 * 60_000,
                    owner: None,
                    last_change: None,
                },
            ])),
            Request::RecoverBranch { name, .. } if name == "agent/old-1a2b" => {
                Ok(Response::BranchRecovered(BranchInfo {
                    head: fake_change(&name, "add the parser").id,
                    name,
                    owner: Some(w.agent.id),
                }))
            }
            Request::RecoverBranch { name, .. } => Err(RpcError::new(
                ErrorCode::NotFound,
                format!("{name} can no longer be recovered"),
            )),
            // ── memory ──
            Request::MemorySearch { category, queries, limit, .. } => {
                assert_eq!(category, Some(w.cat.id));
                assert_eq!(limit, 3);
                Ok(Response::MemoryResults(MemorySearchResult {
                    groups: queries
                        .into_iter()
                        .map(|q| {
                            if q == "wal" {
                                let r = fake_memory(&w);
                                MemoryResultGroup {
                                    query: q,
                                    expanded: vec!["write-ahead log".into()],
                                    hits: vec![MemoryHit {
                                        id: r.id,
                                        kind: r.kind,
                                        category: r.category,
                                        title: r.title.clone(),
                                        snippet: "The database runs in WAL mode.".into(),
                                        score: 1.0,
                                        provenance: MemoryProvenance {
                                            author: r.author,
                                            created_ms: r.created_ms,
                                            changeset: r.changeset,
                                            pins: r.pins.clone(),
                                            session: None,
                                        },
                                        stale: true,
                                        stale_paths: vec!["src/db.rs".into()],
                                        needs_review: true,
                                        low_confidence: false,
                                    }],
                                    ..Default::default()
                                }
                            } else {
                                MemoryResultGroup {
                                    hint: Some(format!("Nothing matches `{q}`.")),
                                    suggestions: vec!["write-ahead log".into()],
                                    query: q,
                                    ..Default::default()
                                }
                            }
                        })
                        .collect(),
                    ..Default::default()
                }))
            }
            Request::MemoryGet { id } if id == fake_memory(&w).id => {
                Ok(Response::MemoryRecord(fake_memory(&w)))
            }
            Request::MemoryGet { .. } => Err(RpcError::not_found("memory record")),
            Request::MemoryWrite { record } => Ok(Response::MemoryRecord(MemoryRecord {
                id: MemoryId::new(),
                category: record.category,
                tier: record.tier,
                kind: record.kind,
                title: record.title,
                body: record.body,
                tags: record.tags,
                author: Author::Human,
                session: None,
                created_ms: now_ms(),
                changeset: None,
                pins: record
                    .paths
                    .into_iter()
                    .map(|path| MemoryPin { path, version: "abc".into() })
                    .collect(),
                needs_review: false,
                derived_from: record.derived_from,
                depends_on: record.depends_on,
                messages: record.messages,
            })),
            Request::MemoryReview { category, accept, reject } => {
                assert_eq!(category, Some(w.cat.id));
                let r = fake_memory(&w);
                match (accept.as_slice(), reject.as_slice()) {
                    ([], []) => Ok(Response::MemoryRecords(vec![r])),
                    ([a], []) if *a == r.id => Ok(Response::MemoryRecords(vec![])),
                    _ => Err(RpcError::bad_request("not awaiting review")),
                }
            }
            Request::MemorySeedAliases { category } => {
                assert_eq!(category, None);
                Ok(Response::MemoryAliasProposal {
                    path: PathBuf::from("/data/memory/aliases.proposed.toml"),
                    entries: 2,
                })
            }
            req @ (Request::PendingMerges { .. }
            | Request::ResolveFile { .. }
            | Request::ShowVersion { .. }
            | Request::FinishMerge { .. }
            | Request::AbortMerge { .. }) => fake_merge_answer(&w, req),
            // C3 schedules.
            Request::Subzero { request } if fake_is_schedule(&request) => fake_schedule_answer(&w, request).map(Response::Subzero),
            other => Err(RpcError::bad_request(format!(
                "fake mlcd does not handle {other:?}"
            ))),
        };
        send(&mut wr, ServerFrame::Response { id, result }).await;
        for e in after {
            ev(&mut wr, subscribed, e).await;
        }
    }
}

// ───────────────────────── C3: fake schedules ─────────────────────────

fn fake_is_schedule(r: &SzRequest) -> bool {
    matches!(
        r,
        SzRequest::ScheduleAdd { .. }
            | SzRequest::ScheduleList
            | SzRequest::ScheduleRemove { .. }
            | SzRequest::SchedulePause { .. }
            | SzRequest::ScheduleResume { .. }
    )
}

/// sub-zero's schedule answers, in memory (no runs).
fn fake_schedule_answer(w: &World, req: SzRequest) -> Result<SzResponse, RpcError> {
    use mlc_protocol::schedule::*;
    let mut list = w.schedules.lock().unwrap();
    let find = |list: &mut Vec<Schedule>, id: ScheduleId| -> Result<usize, RpcError> {
        list.iter().position(|s| s.id == id).ok_or_else(|| RpcError::not_found(format!("schedule {id} not found")))
    };
    match req {
        SzRequest::ScheduleAdd { schedule: new } => {
            new.validate().map_err(|e| RpcError::bad_request(format!("invalid schedule: {e}")))?;
            if let Some(s) = list.iter().find(|s| s.same_job(&new)) {
                return Err(RpcError::new(ErrorCode::Conflict, format!("schedule {} already runs this command", s.id)));
            }
            let s = Schedule {
                id: ScheduleId(list.iter().map(|s| s.id.0).max().unwrap_or(0) + 1),
                cron: new.cron,
                command: new.command,
                target: new.target,
                label: new.label,
                enabled: true,
                created_ms: now_ms(),
                last_run_ms: Some(now_ms() - 120_000),
                last_status: Some(RunStatus { exit_code: Some(2), signal: None, duration_ms: 1500, ok: false, error: None }),
                next_run_ms: Some(now_ms() + 60_000),
                once_at_ms: None,
                when_text: None,
            };
            list.push(s.clone());
            Ok(SzResponse::Schedule(s))
        }
        SzRequest::ScheduleList => Ok(SzResponse::Schedules(list.clone())),
        SzRequest::ScheduleRemove { id } => {
            let i = find(&mut list, id)?;
            list.remove(i);
            Ok(SzResponse::Ok)
        }
        SzRequest::SchedulePause { id } | SzRequest::ScheduleResume { id } => {
            let i = find(&mut list, id)?;
            let on = matches!(req, SzRequest::ScheduleResume { .. });
            list[i].enabled = on;
            list[i].next_run_ms = on.then(|| now_ms() + 60_000);
            Ok(SzResponse::Schedule(list[i].clone()))
        }
        other => Err(RpcError::bad_request(format!("fake sub-zero does not handle {other:?}"))),
    }
}

/// The one memory record the fake mlcd knows (fixed id per world).
fn fake_memory(w: &World) -> MemoryRecord {
    MemoryRecord {
        id: w.memory_id,
        category: Some(w.cat.id),
        tier: MemoryTier::Searchable,
        kind: MemoryKind::Decision,
        title: "Database journal mode".into(),
        body: "The database runs in WAL mode.".into(),
        tags: vec!["store".into()],
        author: Author::Agent(w.agent.id),
        session: None,
        created_ms: now_ms() - 7_200_000,
        changeset: Some(ChangesetId([0xab; 32])),
        pins: vec![MemoryPin { path: "src/db.rs".into(), version: "0123456789abcdef".into() }],
        needs_review: true,
        derived_from: vec![],
        depends_on: vec![],
        messages: vec![],
    }
}

fn fake_change(branch: &str, message: &str) -> ChangesetInfo {
    ChangesetInfo {
        id: ChangesetId([0xab; 32]),
        parents: vec![],
        author: Author::System,
        branch: branch.into(),
        message: message.into(),
        created_ms: now_ms(),
        files_changed: 1,
    }
}

fn start_fake_mlcd(sock: &Path) -> Arc<World> {
    let listener = UnixListener::bind(sock).unwrap();
    let w = Arc::new(world());
    let w2 = w.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(serve_conn(s, w2.clone()));
        }
    });
    w
}

/// Fake mlcd plus a fake sub-zero (with the mlcd daemon enabled and running).
async fn start_fake(dir: &Path) -> (PathBuf, Arc<World>) {
    let sock = dir.join("mlcd.sock");
    let w = start_fake_mlcd(&sock);
    start_fake_sz(dir, true);
    (sock, w)
}

// ───────────────────────────── fake sub-zero ─────────────────────────────

struct FakeSz {
    procs: Vec<ProcInfo>,
    /// Enabled flag of the `mlcd` daemon.
    mlcd_enabled: Mutex<bool>,
    /// Where EnableDaemon("mlcd") starts the fake mlcd (when not yet running).
    mlcd_sock: PathBuf,
    mlcd_running: Mutex<bool>,
    /// Every request after Hello.
    log: Mutex<Vec<SzRequest>>,
}

fn sz_proc(
    pid: u32,
    owner: ProcOwner,
    argv: &[&str],
    lifetime: LifetimeKind,
    deadline_ms: Option<Millis>,
    state: ProcState,
) -> ProcInfo {
    ProcInfo {
        key: ProcKey {
            pid,
            start_us: 1_000 + pid as u64,
        },
        ppid: 1,
        pgid: pid,
        owner,
        argv: argv.iter().map(|s| s.to_string()).collect(),
        signature: argv.first().copied().unwrap_or("").to_string(),
        started_ms: now_ms() - 3_600_000,
        lifetime,
        estimate: EstimateSource::Unknown,
        deadline_ms,
        mem_bytes: 64 << 20,
        cpu_cores: 0.25,
        state,
        tracked_via: TrackedVia::Tag,
    }
}

fn fake_procs() -> Vec<ProcInfo> {
    let agent = ProcOwner::Agent(AgentId::new());
    vec![
        sz_proc(
            4101,
            ProcOwner::Daemon("mlcd".into()),
            &["/bin/bash", "mlcd.bash"],
            LifetimeKind::Daemon,
            None,
            ProcState::Running,
        ),
        sz_proc(
            4202,
            agent.clone(),
            &["cargo", "test"],
            LifetimeKind::Bounded,
            Some(now_ms() - 300_000),
            ProcState::Overdue,
        ),
        sz_proc(
            4303,
            agent.clone(),
            &["tail", "-f", "build.log"],
            LifetimeKind::Unbounded,
            None,
            ProcState::Running,
        ),
        sz_proc(
            4404,
            agent,
            &["cargo", "build"],
            LifetimeKind::Bounded,
            Some(now_ms() + 600_000),
            ProcState::Running,
        ),
    ]
}

fn mlcd_daemon(fake: &FakeSz) -> DaemonInfo {
    let running = *fake.mlcd_running.lock().unwrap();
    DaemonInfo {
        name: "mlcd".into(),
        path: PathBuf::from("/tmp/daemons/mlcd.bash"),
        enabled: *fake.mlcd_enabled.lock().unwrap(),
        header: DaemonHeader {
            description: Some("Malachite daemon".into()),
            mem_bytes: None,
            cpu_cores: None,
            restart: RestartPolicy::Always,
        },
        running: running.then_some(ProcKey {
            pid: 4101,
            start_us: 5101,
        }),
        restarts: 0,
        last_exit: None,
        stale: false,
        binary: None,
    }
}

fn sz_answer(fake: &FakeSz, req: SzRequest) -> Result<SzResponse, RpcError> {
    let start_mlcd = |fake: &FakeSz| {
        let mut running = fake.mlcd_running.lock().unwrap();
        if !*running {
            *running = true;
            start_fake_mlcd(&fake.mlcd_sock);
        }
    };
    Ok(match req {
        SzRequest::Hello { .. } => SzResponse::Hello {
            protocol_version: SUBZERO_PROTOCOL_VERSION,
            version: "0.1.0-fakesz".into(),
            build: None,
        },
        SzRequest::Status => SzResponse::Status(SzStatus {
            version: "0.1.0-fakesz".into(),
            run: "run1".into(),
            pid: 4000,
            started_ms: now_ms() - 7_200_000,
            launchd: false,
            procs: fake.procs.len() as u32,
            overdue: 1,
            unbounded: 1,
        }),
        SzRequest::ListProcs { owner } => SzResponse::Procs(
            fake.procs
                .iter()
                .filter(|p| owner.as_ref().is_none_or(|o| &p.owner == o))
                .cloned()
                .collect(),
        ),
        SzRequest::Budget => {
            let share = Budget {
                cpu_cores: 2.0,
                mem_bytes: 4 << 30,
                gpu_mem_bytes: 12 << 30,
                disk_bytes: None,
            };
            SzResponse::Budget(BudgetUsage {
                hardware: Hardware {
                    cpu_model: "Fake M9".into(),
                    cores: 8,
                    perf_cores: 4,
                    efficiency_cores: 4,
                    mem_bytes: 16 << 30,
                },
                budget: Budget {
                    cpu_cores: 8.0,
                    mem_bytes: 12 << 30,
                    gpu_mem_bytes: 12 << 30,
                    disk_bytes: None,
                },
                cpu_cores: 1.0,
                mem_bytes: 1 << 30,
                per_owner: vec![OwnerUsage {
                    owner: ProcOwner::Daemon("mlcd".into()),
                    share,
                    cpu_cores: 0.5,
                    mem_bytes: 256 << 20,
                    procs: 1,
                }],
            })
        }
        SzRequest::ListDaemons => SzResponse::Daemons(vec![mlcd_daemon(fake)]),
        SzRequest::EnableDaemon { name } if name == "mlcd" => {
            *fake.mlcd_enabled.lock().unwrap() = true;
            start_mlcd(fake);
            SzResponse::Daemon(mlcd_daemon(fake))
        }
        SzRequest::RestartDaemon { name } if name == "mlcd" => {
            start_mlcd(fake);
            SzResponse::Daemon(mlcd_daemon(fake))
        }
        SzRequest::DisableDaemon { name } if name == "mlcd" => {
            *fake.mlcd_enabled.lock().unwrap() = false;
            SzResponse::Daemon(mlcd_daemon(fake))
        }
        SzRequest::EnableDaemon { .. }
        | SzRequest::RestartDaemon { .. }
        | SzRequest::DisableDaemon { .. } => {
            return Err(RpcError::not_found("daemon"));
        }
        SzRequest::Kill { key } | SzRequest::Extend { key, .. } => {
            match fake.procs.iter().find(|p| p.key == key) {
                Some(p) => SzResponse::Proc(p.clone()),
                None => return Err(RpcError::not_found("process")),
            }
        }
        SzRequest::ListUiBuilds => SzResponse::UiBuilds(vec![UiBuild {
            id: "b42".into(),
            path: PathBuf::from("/tmp/ui/builds/b42"),
            created_ms: now_ms() - 60_000,
            status: UiBuildStatus::Good,
            current: true,
            previous: false,
            note: Some("staged by an agent".into()),
            origin: Default::default(),
            built_against: None,
            release: None,
            behind_release: None,
        }]),
        other => {
            return Err(RpcError::bad_request(format!(
                "fake sub-zero does not handle {other:?}"
            )));
        }
    })
}

async fn serve_sz(stream: UnixStream, fake: Arc<FakeSz>) {
    let (mut rd, mut wr) = stream.into_split();
    while let Ok(Some(frame)) = read_frame::<_, SzClientFrame>(&mut rd).await {
        if !matches!(frame.request, SzRequest::Hello { .. }) {
            fake.log.lock().unwrap().push(frame.request.clone());
        }
        let result = sz_answer(&fake, frame.request);
        if write_frame(
            &mut wr,
            &SzServerFrame::Response {
                id: frame.id,
                result,
            },
        )
        .await
        .is_err()
        {
            break;
        }
    }
}

/// Fake sub-zero at `<dir>/sz.sock`. `mlcd_up`: mlcd is enabled and running
/// (the caller started the fake mlcd); otherwise EnableDaemon starts it.
fn start_fake_sz(dir: &Path, mlcd_up: bool) -> Arc<FakeSz> {
    let listener = UnixListener::bind(dir.join("sz.sock")).unwrap();
    let fake = Arc::new(FakeSz {
        procs: fake_procs(),
        mlcd_enabled: Mutex::new(mlcd_up),
        mlcd_sock: dir.join("mlcd.sock"),
        mlcd_running: Mutex::new(mlcd_up),
        log: Mutex::new(vec![]),
    });
    let f2 = fake.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(serve_sz(s, f2.clone()));
        }
    });
    fake
}

// ───────────────────────────── running mlc ─────────────────────────────

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

/// `mlc` confined to the temp dir: MLC_HOME and HOME there, inproc sub-zero at `<home>/sz.sock`.
fn mlc_cmd(home: &Path) -> tokio::process::Command {
    confined(
        tokio::process::Command::new(env!("CARGO_BIN_EXE_mlc")),
        home,
    )
}

/// The environment of [`mlc_cmd`] on any command (e.g. a shell that runs `mlc`).
fn confined(mut c: tokio::process::Command, home: &Path) -> tokio::process::Command {
    c.env("MLC_HOME", home)
        .env("HOME", home)
        .env("MLC_SUBZERO", "inproc")
        .env("MLC_SUBZERO_SOCKET", home.join("sz.sock"))
        .env_remove("MLC_SOCKET")
        .env_remove("MLC_NO_AUTOSTART")
        .env_remove("SUBZERO_BIN")
        .env_remove("MLCD_BIN")
        .env("NO_COLOR", "1")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    c
}

async fn run(mut c: tokio::process::Command) -> Out {
    let o = tokio::time::timeout(MLC_TIMEOUT, c.output())
        .await
        .expect("mlc timed out")
        .unwrap();
    Out {
        code: o.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
}

async fn mlc(home: &Path, sock: &Path, args: &[&str]) -> Out {
    let mut c = mlc_cmd(home);
    c.arg("--socket").arg(sock).arg("--no-autostart").args(args);
    run(c).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn channel_icons_are_set_kept_reset_and_listed() {
    let dir = tempfile::tempdir().unwrap();
    let (sock, w) = start_fake(dir.path()).await;
    let show = |o: &Out| format!("{}{}", o.stdout, o.stderr);
    let sent = |w: &World| w.icon_requests.lock().unwrap().clone();
    let name = |s: &str| Some(Some(s.to_owned()));

    // The names, without a daemon in the way.
    let o = mlc(dir.path(), &sock, &["ch", "icon", "--list"]).await;
    assert_eq!(o.code, 0, "{}", show(&o));
    for name in ["rocket-launch", "terminal-window", "teal", "pink", "default"] {
        assert!(o.stdout.contains(name), "{name} in {}", o.stdout);
    }
    let o = mlc(dir.path(), &sock, &["--json", "ch", "icon", "--list"]).await;
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["icons"].as_array().unwrap().len(), mlc_protocol::appearance::CHANNEL_ICONS.len());
    assert_eq!(v["colors"][0], "red");
    assert!(sent(&w).is_empty());

    // Both at once.
    let o = mlc(dir.path(), &sock, &["ch", "icon", "demo/#general", "rocket-launch", "--color", "teal"]).await;
    assert_eq!(o.code, 0, "{}", show(&o));
    assert!(o.stdout.contains("rocket-launch") && o.stdout.contains("teal"), "{}", o.stdout);
    assert_eq!(sent(&w), vec![(name("rocket-launch"), name("teal"))]);
    let o = mlc(dir.path(), &sock, &["ls"]).await;
    assert!(o.stdout.contains("# general") && o.stdout.contains("[rocket-launch · teal]"), "{}", o.stdout);
    let o = mlc(dir.path(), &sock, &["--json", "ls"]).await;
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v[0]["channels"][0]["channel"]["icon"], "rocket-launch");

    // A part left out is left out of the request too (so it stays whatever it is at mlcd by then):
    // only the color changes, then only the icon.
    let o = mlc(dir.path(), &sock, &["--json", "ch", "icon", "demo/general", "--color", "pink"]).await;
    assert_eq!(o.code, 0, "{}", show(&o));
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!((v["icon"].as_str(), v["icon_color"].as_str()), (Some("rocket-launch"), Some("pink")));
    assert_eq!(sent(&w).last().unwrap(), &(None, name("pink")));
    let o = mlc(dir.path(), &sock, &["--json", "ch", "icon", "demo/general", "bug"]).await;
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!((v["icon"].as_str(), v["icon_color"].as_str()), (Some("bug"), Some("pink")));
    assert_eq!(sent(&w).last().unwrap(), &(name("bug"), None));

    // `default` clears one part, `--reset` both.
    let o = mlc(dir.path(), &sock, &["--json", "ch", "icon", "demo/general", "--color", "default"]).await;
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!((v["icon"].as_str(), v["icon_color"].as_str()), (Some("bug"), None));
    assert_eq!(sent(&w).last().unwrap(), &(None, Some(None)));
    let o = mlc(dir.path(), &sock, &["ch", "icon", "demo/general", "--reset"]).await;
    assert_eq!(o.code, 0, "{}", show(&o));
    assert!(o.stdout.contains("default # icon"), "{}", o.stdout);
    assert_eq!(sent(&w).last().unwrap(), &(Some(None), Some(None)));
    let o = mlc(dir.path(), &sock, &["ls"]).await;
    assert!(o.stdout.contains("# general") && !o.stdout.contains('['), "back to the plain row: {}", o.stdout);

    // Mistakes say what is wrong and where the names are, and send nothing.
    let before = sent(&w).len();
    let o = mlc(dir.path(), &sock, &["ch", "icon", "demo/general", "rocket"]).await;
    assert_ne!(o.code, 0);
    assert!(o.stderr.contains("unknown channel icon") && o.stderr.contains("--list"), "{}", o.stderr);
    let o = mlc(dir.path(), &sock, &["ch", "icon", "demo/general", "--color", "beige"]).await;
    assert!(o.stderr.contains("unknown channel color"), "{}", o.stderr);
    let o = mlc(dir.path(), &sock, &["ch", "icon", "demo/tasks", "bug"]).await;
    assert_ne!(o.code, 0);
    assert!(o.stderr.contains("forum"), "{}", o.stderr);
    let o = mlc(dir.path(), &sock, &["ch", "icon", "demo/general"]).await;
    assert_ne!(o.code, 0);
    assert!(o.stderr.contains("nothing to change"), "{}", o.stderr);
    let o = mlc(dir.path(), &sock, &["ch", "icon", "demo/general", "bug", "--reset"]).await;
    assert_ne!(o.code, 0, "--reset takes no names");
    let o = mlc(dir.path(), &sock, &["ch", "icon"]).await;
    assert_ne!(o.code, 0, "a channel is required without --list");
    assert_eq!(sent(&w).len(), before, "no mistake reached mlcd");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listings() {
    let dir = tempfile::tempdir().unwrap();
    let (sock, w) = start_fake(dir.path()).await;

    let o = mlc(dir.path(), &sock, &["cat", "ls"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("demo"), "{}", o.stdout);
    assert!(o.stdout.contains(&format!("cat_{}", w.cat.id)));

    let o = mlc(dir.path(), &sock, &["ls"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("# general"), "{}", o.stdout);
    assert!(o.stdout.contains("▤ tasks"));
    assert!(o.stdout.contains("fix bug"));
    assert!(o.stdout.contains("coder idle"), "{}", o.stdout);

    let o = mlc(dir.path(), &sock, &["--json", "agent", "ls"]).await;
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v[0]["spec"]["name"], "coder");

    let o = mlc(dir.path(), &sock, &["agent", "ls"]).await;
    assert!(o.stdout.contains("demo/#general"), "{}", o.stdout);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_on_off_status() {
    let dir = tempfile::tempdir().unwrap();
    let (sock, w) = start_fake(dir.path()).await;

    let o = mlc(dir.path(), &sock, &["agent", "status"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("STATE") && o.stdout.contains("TASK"), "{}", o.stdout);
    assert!(o.stdout.contains("busy") && o.stdout.contains("fix the parser"), "{}", o.stdout);
    assert!(o.stdout.contains("demo/#general"), "{}", o.stdout);
    let o = mlc(dir.path(), &sock, &["--json", "agent", "status", "demo"]).await;
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v[0]["current_task"], "fix the parser");

    let o = mlc(dir.path(), &sock, &["agent", "on", "@coder"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "coder is already online\n");

    let o = mlc(dir.path(), &sock, &["agent", "off", "coder"]).await;
    assert_eq!(o.code, 1, "needs confirmation: {}", o.stdout);
    assert!(o.stdout.contains("busy with \"fix the parser\"") && o.stdout.contains("--confirm"), "{}", o.stdout);
    let o = mlc(dir.path(), &sock, &["agent", "off", "coder", "--confirm"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "coder is now offline\n");
    let o = mlc(dir.path(), &sock, &["--json", "agent", "off", &format!("ag_{}", w.agent.id), "--confirm"]).await;
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["status"]["lifecycle"], "offline", "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vcs_undo_deleted_and_recover() {
    let dir = tempfile::tempdir().unwrap();
    let (sock, _w) = start_fake(dir.path()).await;

    let o = mlc(dir.path(), &sock, &["vcs", "undo", "demo"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(
        o.stdout,
        "undid the last change on main → abababababab  import the project\n"
    );
    let o = mlc(dir.path(), &sock, &["vcs", "undo", "demo", "agent/x"]).await;
    assert!(
        o.stdout.starts_with("undid the last change on agent/x → "),
        "{}",
        o.stdout
    );
    let o = mlc(dir.path(), &sock, &["vcs", "undo", "demo", "--change", "4f2a"]).await;
    assert_eq!((o.code, o.stdout.as_str()), (0, "undid change 4f2a on main → abababababab  undo 4f2a\nBring it back: mlc vcs undo demo --change abababababab\n"), "{}", o.stderr);
    let o = mlc(dir.path(), &sock, &["vcs", "undo", "demo", "fresh"]).await;
    assert_eq!(o.code, 1);
    assert!(
        o.stderr.contains("nothing more to undo on fresh"),
        "{}",
        o.stderr
    );
    let o = mlc(dir.path(), &sock, &["--json", "vcs", "undo", "demo"]).await;
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["branch"], "main");

    let o = mlc(dir.path(), &sock, &["vcs", "deleted", "demo"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let lines: Vec<&str> = o.stdout.lines().collect();
    assert!(
        lines[0].starts_with("BRANCH")
            && lines[0].contains("DELETED")
            && lines[0].contains("LAST CHANGE"),
        "{}",
        o.stdout
    );
    assert!(
        lines[1].starts_with("agent/old-1a2b")
            && lines[1].contains("2h ago")
            && lines[1].ends_with("abababababab  add the parser"),
        "{}",
        o.stdout
    );
    assert!(
        lines[2].starts_with("scratch")
            && lines[2].contains("10m ago")
            && lines[2].ends_with("no changes"),
        "{}",
        o.stdout
    );
    assert_eq!(
        lines[3],
        "bring one back with: mlc vcs recover demo <branch>"
    );
    let o = mlc(dir.path(), &sock, &["--json", "vcs", "deleted", "demo"]).await;
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v[0]["name"], "agent/old-1a2b");
    assert_eq!(v[1]["last_change"], serde_json::Value::Null);

    let o = mlc(
        dir.path(),
        &sock,
        &["vcs", "recover", "demo", "agent/old-1a2b"],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "recovered agent/old-1a2b at abababababab\n");
    let o = mlc(dir.path(), &sock, &["vcs", "recover", "demo", "gone"]).await;
    assert_eq!(o.code, 1);
    assert!(
        o.stderr.contains("gone can no longer be recovered"),
        "{}",
        o.stderr
    );

    // The storage upkeep commands are gone.
    for args in [["vcs", "gc", "demo"], ["vcs", "fsck", "demo"]] {
        let o = mlc(dir.path(), &sock, &args).await;
        assert_eq!(o.code, 2, "{args:?} must not parse: {}", o.stdout);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn vcs_merge_decisions() {
    let dir = tempfile::tempdir().unwrap();
    let (sock, _w) = start_fake(dir.path()).await;

    // The list shows versions as changes (author, message), never contents.
    let o = mlc(dir.path(), &sock, &["vcs", "conflicts", "demo"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let lines: Vec<&str> = o.stdout.lines().collect();
    assert!(lines[0].starts_with("merge 0123456789abcdef agent/coder-abcd into main  0/1 decided"), "{}", o.stdout);
    assert_eq!(lines[1], "  notes.txt  UNDECIDED");
    assert!(lines[2].starts_with("      target    111111111111  you  your note  "), "{}", o.stdout);
    assert!(lines[3].starts_with("      incoming  222222222222  coder  coder's note  "), "{}", o.stdout);
    assert_eq!(lines[4], "      ? coder asks: keep both?");
    assert_eq!(lines[5], "");
    assert!(lines[6].starts_with("decide with: mlc vcs pick demo <file>"), "{}", o.stdout);
    assert!(!o.stdout.contains("text of"), "{}", o.stdout);

    // Finishing before deciding fails with the reason.
    let o = mlc(dir.path(), &sock, &["vcs", "finish", "demo"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("still waits for a decision on notes.txt"), "{}", o.stderr);

    // Show code on request.
    let o = mlc(dir.path(), &sock, &["vcs", "show", "demo", "notes.txt", "incoming"]).await;
    assert_eq!((o.code, o.stdout.as_str()), (0, "incoming text of notes.txt\n"), "{}", o.stderr);
    let o = mlc(dir.path(), &sock, &["vcs", "show", "demo", "notes.txt", "1111"]).await;
    assert_eq!(o.stdout, "target text of notes.txt\n");
    let o = mlc(dir.path(), &sock, &["vcs", "show", "demo", "other.txt"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("no waiting merge has a decision to take on other.txt"), "{}", o.stderr);
    let o = mlc(dir.path(), &sock, &["vcs", "show", "demo", "notes.txt", "xyz"]).await;
    assert!(o.code != 0 && o.stderr.contains("is not a version"), "{}", o.stderr);

    // Pick by change id with a why; then take it back; then pick a side.
    let o = mlc(dir.path(), &sock, &["vcs", "pick", "demo", "notes.txt", "2222", "--why", "coder's is newer"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(
        o.stdout,
        "notes.txt keeps the incoming version 222222222222 (chosen by you: \"coder's is newer\")\n\
         every file is decided; land it with: mlc vcs finish demo\n"
    );
    let o = mlc(dir.path(), &sock, &["vcs", "pick", "demo", "notes.txt", "none"]).await;
    assert_eq!(o.stdout, "notes.txt waits for a decision again\n1 file still waits for a decision\n");
    let o = mlc(dir.path(), &sock, &["--json", "vcs", "pick", "demo", "notes.txt", "target", "--merge", "0123"]).await;
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["files"][0]["decision"]["pick"], serde_json::json!({"kind": "side", "side": "ours"}));
    let o = mlc(dir.path(), &sock, &["vcs", "pick", "demo", "notes.txt", "combined"]).await;
    assert!(o.code != 0 && o.stderr.contains("--from"), "{}", o.stderr);

    let o = mlc(dir.path(), &sock, &["vcs", "finish", "demo"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "landed the merge into main → 333333333333\n");
    let o = mlc(dir.path(), &sock, &["vcs", "conflicts", "demo"]).await;
    assert_eq!(o.stdout, "no merge is waiting for a decision\n");
    let o = mlc(dir.path(), &sock, &["vcs", "abort", "demo"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("no merge is waiting"), "{}", o.stderr);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_and_wait_streams_the_reply() {
    let dir = tempfile::tempdir().unwrap();
    let (sock, _w) = start_fake(dir.path()).await;
    let o = mlc(
        dir.path(),
        &sock,
        &["send", "demo/#general", "hello", "world", "--wait"],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("coder\n"), "{}", o.stdout);
    assert!(o.stdout.contains("  ┆ pondering\n"), "{}", o.stdout);
    assert!(o.stdout.contains("  echo: hello world\n"), "{}", o.stdout);
    assert!(o.stdout.contains("  ⚙ bash cargo test\n"), "{}", o.stdout);
    assert!(
        !o.stdout.contains(" you\n"),
        "own message echoed: {}",
        o.stdout
    );

    // without --wait: a one-line confirmation
    let o = mlc(dir.path(), &sock, &["send", "@coder", "hi"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.starts_with("sent to demo/#general (msg_"),
        "{}",
        o.stdout
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tail_policy_and_errors() {
    let dir = tempfile::tempdir().unwrap();
    let (sock, w) = start_fake(dir.path()).await;

    let o = mlc(dir.path(), &sock, &["tail", "demo/tasks/fix"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout
            .contains(" you\n  the flaky test is in parser.rs\n"),
        "{}",
        o.stdout
    );

    let o = mlc(
        dir.path(),
        &sock,
        &["--json", "tail", &format!("th_{}", w.thread.id)],
    )
    .await;
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1);

    let o = mlc(
        dir.path(),
        &sock,
        &["--json", "policy", "check", "demo", "rm", "-rf", "/"],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["decision"], "deny");
    let o = mlc(
        dir.path(),
        &sock,
        &["policy", "check", "demo", "cargo test"],
    )
    .await;
    assert_eq!(o.stdout, "allow\n");

    let o = mlc(dir.path(), &sock, &["send", "demo/#nope", "hi"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("no channel named `nope`"), "{}", o.stderr);

    let o = mlc(dir.path(), &sock, &["tail", "demo/#tasks"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("is a forum"), "{}", o.stderr);

    let o = mlc(dir.path(), &sock, &["status"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("mlcd 0.1.0-fake"), "{}", o.stdout);
    assert!(
        o.stdout.contains("1 project · 1 agent running"),
        "{}",
        o.stdout
    );

    let o = mlc(dir.path(), &dir.path().join("nothing.sock"), &["status"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stdout.contains("not running"), "{}", o.stdout);

    let o = mlc(dir.path(), &dir.path().join("nothing.sock"), &["cat", "ls"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("cannot connect to mlcd"), "{}", o.stderr);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_answers_permissions_inline() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir().unwrap();
    let (sock, _w) = start_fake(dir.path()).await;
    let mut child = mlc_cmd(dir.path())
        .arg("--socket")
        .arg(&sock)
        .args(["--no-autostart", "chat", "demo/#general"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let buf = Arc::new(tokio::sync::Mutex::new(String::new()));
    let b2 = buf.clone();
    tokio::spawn(async move {
        let mut chunk = [0u8; 4096];
        while let Ok(n) = stdout.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            b2.lock()
                .await
                .push_str(&String::from_utf8_lossy(&chunk[..n]));
        }
    });
    async fn wait_for(buf: &tokio::sync::Mutex<String>, needle: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if buf.lock().await.contains(needle) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {needle:?} in:\n{}",
                buf.lock().await
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }
    // Wait until the REPL is attached (stdin is read only after subscribing).
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    stdin.write_all(b"hello\n").await.unwrap();
    wait_for(&buf, "echo: hello").await;
    stdin.write_all(b"deploy\n").await.unwrap();
    wait_for(&buf, "[y] once").await;
    assert!(
        buf.lock()
            .await
            .contains("? coder wants to run `./deploy.sh`")
    );
    stdin.write_all(b"a\n").await.unwrap();
    wait_for(&buf, "allowed (always, in this project)").await;
    wait_for(&buf, "  deployed").await;
    stdin.write_all(b"/quit\n").await.unwrap();
    let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success());
}

// ───────────────────────────── sub-zero ─────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refuses_to_run_without_subzero() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("mlcd.sock");
    let _w = start_fake_mlcd(&sock);
    // Real mode (no MLC_SUBZERO), HOME = temp dir: neither LaunchAgent nor systemd service is there. On a Mac that is
    // enough; on Linux a sub-zero that a person started counts if it answers (below), so here none does.
    if !cfg!(target_os = "linux") {
        start_fake_sz(dir.path(), true);
    }
    for args in [
        &["cat", "ls"][..],
        &["status"],
        &["daemon"],
        &["sz", "ps"],
        &["send", "@coder", "hi"],
    ] {
        let mut c = mlc_cmd(dir.path());
        c.env_remove("MLC_SUBZERO")
            .arg("--socket")
            .arg(&sock)
            .args(args);
        let o = run(c).await;
        assert_eq!(o.code, 1, "{args:?}: {}", o.stdout);
        assert!(
            o.stderr.contains("refuses to run without sub-zero"),
            "{args:?}: {}",
            o.stderr
        );
        assert!(o.stderr.contains("mlc subzero install"), "{}", o.stderr);
        assert!(
            o.stderr.contains(if cfg!(target_os = "linux") { "malachite.service" } else { "dev.malachite.subzero.plist" }),
            "{}",
            o.stderr
        );
        assert!(o.stdout.is_empty(), "{args:?} ran anyway: {}", o.stdout);
    }
    // --help never needs sub-zero.
    let mut c = mlc_cmd(dir.path());
    c.env_remove("MLC_SUBZERO").arg("--help");
    let o = run(c).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("subzero"), "{}", o.stdout);

    // The foreground debug path needs an explicit --unsupervised outside tests.
    let mut c = mlc_cmd(dir.path());
    c.env_remove("MLC_SUBZERO").args(["daemon", "--foreground"]);
    let o = run(c).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("--unsupervised"), "{}", o.stderr);

    if cfg!(target_os = "linux") {
        start_fake_sz(dir.path(), true);
        let mut c = mlc_cmd(dir.path());
        c.env_remove("MLC_SUBZERO").arg("--socket").arg(&sock).args(["cat", "ls"]);
        let o = run(c).await;
        assert_eq!(o.code, 0, "a sub-zero nothing installed: {}", o.stderr);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refuses_when_subzero_does_not_answer() {
    // Inproc mode skips the plist check, but a socket must still answer.
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("mlcd.sock");
    let _w = start_fake_mlcd(&sock);
    let o = mlc(dir.path(), &sock, &["cat", "ls"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("not answering"), "{}", o.stderr);
    assert!(o.stdout.is_empty(), "{}", o.stdout);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sz_commands_against_fake_subzero() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("mlcd.sock");
    let fake = start_fake_sz(dir.path(), true);

    let o = mlc(dir.path(), &sock, &["sz", "ps"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let lines: Vec<&str> = o.stdout.lines().collect();
    assert!(
        lines[0].contains("PID") && lines[0].contains("ENDS"),
        "{}",
        o.stdout
    );
    let row = |pid: &str| {
        lines
            .iter()
            .find(|l| l.contains(pid))
            .copied()
            .unwrap_or_else(|| panic!("no {pid} in {}", o.stdout))
    };
    assert!(row("4202").starts_with('!'), "{}", o.stdout);
    assert!(
        row("4202").contains("OVERDUE") && row("4202").contains("over by 5m"),
        "{}",
        o.stdout
    );
    assert!(
        row("4303").starts_with('∞') && row("4303").contains("∞ unbounded"),
        "{}",
        o.stdout
    );
    assert!(
        row("4101").contains("daemon:mlcd") && row("4101").contains("daemon"),
        "{}",
        o.stdout
    );
    assert!(
        row("4404").contains("in 9m") || row("4404").contains("in 10m"),
        "{}",
        o.stdout
    );
    assert!(
        o.stdout.contains("4 processes · 1 overdue · 1 unbounded"),
        "{}",
        o.stdout
    );
    assert!(o.stdout.contains("mlc sz extend <pid>"), "{}", o.stdout);

    let o = mlc(dir.path(), &sock, &["sz", "ps", "--attention"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.contains("4202") && o.stdout.contains("4303"),
        "{}",
        o.stdout
    );
    assert!(
        !o.stdout.contains("4404") && !o.stdout.contains("4101"),
        "{}",
        o.stdout
    );

    let o = mlc(
        dir.path(),
        &sock,
        &["--json", "sz", "ps", "--owner", "mlcd"],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1);
    assert_eq!(v[0]["key"]["pid"], 4101);
    assert!(fake.log.lock().unwrap().iter().any(
        |r| matches!(r, SzRequest::ListProcs { owner: Some(ProcOwner::Daemon(n)) } if n == "mlcd")
    ));

    let o = mlc(dir.path(), &sock, &["sz", "extend", "4202", "--by", "5m"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("extended pid 4202 by 5m"), "{}", o.stdout);
    let o = mlc(dir.path(), &sock, &["sz", "ack", "4303"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let o = mlc(dir.path(), &sock, &["sz", "kill", "4202"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    {
        let log = fake.log.lock().unwrap();
        assert!(log.iter().any(|r| matches!(r, SzRequest::Extend { key, by_ms: Some(300_000) } if key.pid == 4202 && key.start_us == 5202)), "{log:?}");
        assert!(
            log.iter()
                .any(|r| matches!(r, SzRequest::Extend { key, by_ms: None } if key.pid == 4303)),
            "{log:?}"
        );
        assert!(
            log.iter()
                .any(|r| matches!(r, SzRequest::Kill { key } if key.pid == 4202)),
            "{log:?}"
        );
    }
    // Unknown pids are refused before anything is sent.
    let before = fake.log.lock().unwrap().len();
    let o = mlc(dir.path(), &sock, &["sz", "kill", "1"]).await;
    assert_eq!(o.code, 1);
    assert!(
        o.stderr.contains("not a process sub-zero supervises"),
        "{}",
        o.stderr
    );
    assert!(
        !fake.log.lock().unwrap()[before..]
            .iter()
            .any(|r| matches!(r, SzRequest::Kill { .. }))
    );

    let o = mlc(dir.path(), &sock, &["sz", "status"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout
            .contains("sub-zero 0.1.0-fakesz · pid 4000 · run run1"),
        "{}",
        o.stdout
    );
    let o = mlc(dir.path(), &sock, &["sz", "budget"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.contains("Fake M9 · 8 cores (4P + 4E)"),
        "{}",
        o.stdout
    );
    assert!(o.stdout.contains("daemon:mlcd"), "{}", o.stdout);
    let o = mlc(dir.path(), &sock, &["sz", "daemons"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.contains("mlcd") && o.stdout.contains("running (pid 4101)"),
        "{}",
        o.stdout
    );
    let o = mlc(dir.path(), &sock, &["sz", "ui", "builds"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout.contains("b42") && o.stdout.contains("current"),
        "{}",
        o.stdout
    );
    let o = mlc(dir.path(), &sock, &["sz", "enable", "nope"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("not found"), "{}", o.stderr);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_asks_subzero_to_enable_mlcd() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("mlcd.sock");
    let fake = start_fake_sz(dir.path(), false);

    let o = mlc(dir.path(), &sock, &["daemon"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stdout
            .contains("mlcd 0.1.0-fake enabled and started by sub-zero"),
        "{}",
        o.stdout
    );
    assert!(
        fake.log
            .lock()
            .unwrap()
            .iter()
            .any(|r| matches!(r, SzRequest::EnableDaemon { name } if name == "mlcd"))
    );

    let o = mlc(dir.path(), &sock, &["daemon"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("already running"), "{}", o.stdout);

    let o = mlc(dir.path(), &sock, &["status"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("sub-zero 0.1.0-fakesz"), "{}", o.stdout);
    assert!(o.stdout.contains("mlcd 0.1.0-fake"), "{}", o.stdout);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commands_autostart_mlcd_through_subzero() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("mlcd.sock");
    let fake = start_fake_sz(dir.path(), false);
    let mut c = mlc_cmd(dir.path());
    c.arg("--socket").arg(&sock).args(["cat", "ls"]);
    let o = run(c).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stderr.contains("asking sub-zero to start it"),
        "{}",
        o.stderr
    );
    assert!(o.stdout.contains("demo"), "{}", o.stdout);
    assert!(
        fake.log
            .lock()
            .unwrap()
            .iter()
            .any(|r| matches!(r, SzRequest::EnableDaemon { name } if name == "mlcd"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subzero_install_confirms_and_runs_the_binary() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("subzero");
    std::fs::write(&bin, "#!/bin/sh\necho \"fake subzero $*\"\n").unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let sock = dir.path().join("mlcd.sock");

    // No --yes and no terminal: explain, refuse, run nothing.
    let mut c = mlc_cmd(dir.path());
    c.env("SUBZERO_BIN", &bin)
        .env_remove("MLC_SUBZERO")
        .args(["subzero", "install"]);
    let o = run(c).await;
    assert_eq!(o.code, 1);
    assert!(
        o.stderr.contains(if cfg!(target_os = "linux") {
            "systemd/user/malachite.service"
        } else {
            "Library/LaunchAgents/dev.malachite.subzero.plist"
        }),
        "{}",
        o.stderr
    );
    assert!(o.stderr.contains("--yes"), "{}", o.stderr);
    assert!(!o.stdout.contains("fake subzero"), "{}", o.stdout);

    let mut c = mlc_cmd(dir.path());
    c.env("SUBZERO_BIN", &bin)
        .env_remove("MLC_SUBZERO")
        .args(["subzero", "install", "--yes"]);
    let o = run(c).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "fake subzero install\n");

    let mut c = mlc_cmd(dir.path());
    c.env("SUBZERO_BIN", &bin)
        .env_remove("MLC_SUBZERO")
        .args(["subzero", "status"]);
    let o = run(c).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "fake subzero status\n");

    // --json: the built-in report (no binary needed).
    let _fake = start_fake_sz(dir.path(), true);
    let _w = start_fake_mlcd(&sock);
    let o = mlc(dir.path(), &sock, &["--json", "subzero", "status"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["installed"], false);
    assert_eq!(v["inproc"], true);
    assert_eq!(v["status"]["version"], "0.1.0-fakesz");
}

// ───────────────────────────── lifetimes (create-wait-delete) ─────────────────────────────

/// Run `c` (stdin stays an open pipe, so only the idle limit can end it) and
/// return its output and wall time.
async fn run_open_stdin(mut c: tokio::process::Command) -> (Out, Duration) {
    let t0 = std::time::Instant::now();
    let child = c
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let o = tokio::time::timeout(MLC_TIMEOUT, child.wait_with_output())
        .await
        .expect("mlc did not end on its own")
        .unwrap();
    (
        Out {
            code: o.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        },
        t0.elapsed(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn follow_modes_exit_when_idle() {
    let dir = tempfile::tempdir().unwrap();
    let (sock, _w) = start_fake(dir.path()).await;

    // tail -f: nothing happens in the room, so it leaves after the (shrunk) idle limit.
    let mut c = mlc_cmd(dir.path());
    c.env("MLC_CLI_IDLE_MS", "700")
        .arg("--socket")
        .arg(&sock)
        .args(["--no-autostart", "tail", "demo/#general", "-f"]);
    let (o, took) = run_open_stdin(c).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(
        o.stderr.contains("ends after 700ms without activity"),
        "{}",
        o.stderr
    );
    assert!(
        o.stderr
            .contains("stopped following demo/#general: no activity for 700ms"),
        "{}",
        o.stderr
    );
    assert!(o.stderr.contains("--for"), "{}", o.stderr);
    assert!(took >= Duration::from_millis(700), "{took:?}");

    // chat: typing counts as activity and pushes the end out.
    let mut child = mlc_cmd(dir.path())
        .env("MLC_CLI_IDLE_MS", "1000")
        .arg("--socket")
        .arg(&sock)
        .args(["--no-autostart", "chat", "demo/#general"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let t0 = std::time::Instant::now();
    let mut stdin = child.stdin.take().unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    {
        use tokio::io::AsyncWriteExt;
        stdin.write_all(b"/help\n").await.unwrap();
    }
    let o = tokio::time::timeout(MLC_TIMEOUT, child.wait_with_output())
        .await
        .expect("chat did not end on its own")
        .unwrap();
    let took = t0.elapsed();
    drop(stdin);
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success(), "{stderr}");
    assert!(
        stderr.contains("left demo/#general: no activity for 1s (pass --for"),
        "{stderr}"
    );
    assert!(
        took >= Duration::from_millis(1600),
        "typing didn't count: {took:?}"
    );

    // --for: a total, overriding the idle limit.
    let mut c = mlc_cmd(dir.path());
    c.env("MLC_CLI_IDLE_MS", "100")
        .arg("--socket")
        .arg(&sock)
        .args([
            "--no-autostart",
            "tail",
            "demo/#general",
            "-f",
            "--for",
            "2s",
        ]);
    let (o, took) = run_open_stdin(c).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stderr.contains("--for 2s is up"), "{}", o.stderr);
    assert!(took >= Duration::from_secs(2), "{took:?}");

    // "forever" and more than 24h are refused up front.
    for bad in ["forever", "25h", "0"] {
        let o = mlc(
            dir.path(),
            &sock,
            &["tail", "demo/#general", "-f", "--for", bad],
        )
        .await;
        assert_eq!(o.code, 2, "--for {bad}: {}", o.stderr);
        assert!(o.stderr.contains("--for"), "{}", o.stderr);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_shot_commands_have_a_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let (sock, _w) = start_fake(dir.path()).await;

    // The fake never answers RepoMap.
    let mut c = mlc_cmd(dir.path());
    c.env("MLC_CLI_DEADLINE_MS", "800")
        .arg("--socket")
        .arg(&sock)
        .args(["--no-autostart", "map", "demo"]);
    let (o, took) = run_open_stdin(c).await;
    assert_eq!(o.code, 124, "{}", o.stderr);
    assert!(o.stderr.contains("gave up after 800ms"), "{}", o.stderr);
    assert!(o.stderr.contains("one-shot deadline"), "{}", o.stderr);
    assert!(o.stderr.contains("--for <duration>"), "{}", o.stderr);
    assert!(took < Duration::from_secs(10), "{took:?}");

    let o = mlc(dir.path(), &sock, &["--for", "1s", "map", "demo"]).await;
    assert_eq!(o.code, 124, "{}", o.stderr);
    assert!(o.stderr.contains("gave up after --for 1s"), "{}", o.stderr);

    // Commands that finish in time are unaffected.
    let o = mlc(dir.path(), &sock, &["--for", "5s", "cat", "ls"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
}

// ───────────────────────────── mlc mcp never lingers ─────────────────────────────

const PING: &[u8] = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n";

fn pid_alive(pid: i32) -> bool {
    // SAFETY: signal 0 sends nothing.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Wait until `pid` is gone; SIGKILL it (we spawned it) and fail if it lingers.
async fn assert_exits(pid: i32, within: Duration) {
    let t0 = std::time::Instant::now();
    while pid_alive(pid) {
        if t0.elapsed() > within {
            // SAFETY: plain kill(2) of a process this test started.
            unsafe { libc::kill(pid, libc::SIGKILL) };
            panic!("mlc mcp (pid {pid}) still running after {within:?}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn read_line_timeout<R: tokio::io::AsyncBufRead + Unpin>(r: &mut R) -> String {
    use tokio::io::AsyncBufReadExt;
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(10), r.read_line(&mut line))
        .await
        .expect("no line within 10s")
        .unwrap();
    line
}

fn spawn_mcp(home: &Path, sock: &Path, agent: &AgentId) -> tokio::process::Child {
    mlc_cmd(home)
        .arg("--socket")
        .arg(sock)
        .args(["mcp", "--agent", &agent.to_string()])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_ends_on_stdin_eof() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
    let dir = tempfile::tempdir().unwrap();
    let (sock, w) = start_fake(dir.path()).await;

    // Plain EOF: answers, then exits 0 right away.
    let mut child = spawn_mcp(dir.path(), &sock, &w.agent.id);
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    stdin.write_all(PING).await.unwrap();
    let line = read_line_timeout(&mut stdout).await;
    assert!(line.contains("\"id\":1"), "{line}");
    let t0 = std::time::Instant::now();
    drop(stdin);
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("mlc mcp lingered after stdin EOF")
        .unwrap();
    assert!(status.success());
    assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());

    // EOF with a request stuck in mlcd: answered requests are not waited on forever.
    let mut child = spawn_mcp(dir.path(), &sock, &w.agent.id);
    let mut stdin = child.stdin.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"read_file\",\"arguments\":{}}}\n")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(stdin);
    let status = tokio::time::timeout(Duration::from_secs(15), child.wait())
        .await
        .expect("mlc mcp lingered with a stuck request after stdin EOF")
        .unwrap();
    assert!(status.success());
    let mut err = String::new();
    stderr.read_to_string(&mut err).await.unwrap();
    assert!(err.contains("stdin closed; dropped requests"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_ends_when_its_parent_dies() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
    let dir = tempfile::tempdir().unwrap();
    let (sock, w) = start_fake(dir.path()).await;
    // A shell parent (standing in for `claude`) runs mlc mcp in the background
    // on the shell's own stdin, prints its pid and waits. The copy on 3 is for
    // dash, where 0 of a command in the background is already /dev/null.
    let mut sh = confined(tokio::process::Command::new("/bin/sh"), dir.path());
    sh.arg("-c")
        .arg("exec 3<&0; \"$0\" \"$@\" <&3 3<&- & echo $!; wait")
        .arg(env!("CARGO_BIN_EXE_mlc"))
        .arg("--socket")
        .arg(&sock)
        .args(["mcp", "--agent", &w.agent.id.to_string()])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut shell = sh.spawn().unwrap();
    let mut stdin = shell.stdin.take().unwrap();
    let mut stdout = BufReader::new(shell.stdout.take().unwrap());
    let mut stderr = shell.stderr.take().unwrap();
    let pid: i32 = read_line_timeout(&mut stdout).await.trim().parse().unwrap();
    // It really is serving our pipe (not a /dev/null stdin that would EOF at once).
    stdin.write_all(PING).await.unwrap();
    let line = read_line_timeout(&mut stdout).await;
    assert!(line.contains("\"id\":1"), "{line}");

    shell.kill().await.unwrap(); // SIGKILL + reap: mlc mcp is orphaned
    // stdin stays open on our side: only the parent watch can end it.
    assert_exits(pid, Duration::from_secs(5)).await;
    drop(stdin);
    let mut err = String::new();
    tokio::time::timeout(Duration::from_secs(5), stderr.read_to_string(&mut err))
        .await
        .expect("stderr still open")
        .unwrap();
    assert!(err.contains("parent process"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_ends_when_mlcd_hangs_up() {
    let dir = tempfile::tempdir().unwrap();
    // An mlcd that says hello, then closes the connection.
    let sock = dir.path().join("mlcd.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut rd, mut wr) = s.into_split();
                if let Ok(Some(f)) = read_frame::<_, ClientFrame>(&mut rd).await {
                    let hello = ServerFrame::Response {
                        id: f.id,
                        result: Ok(Response::Hello {
                            protocol_version: PROTOCOL_VERSION,
                            daemon_version: "0.1.0-fake".into(),
                            build: None,
                        }),
                    };
                    write_frame(&mut wr, &hello).await.unwrap();
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            });
        }
    });
    let mut child = spawn_mcp(dir.path(), &sock, &AgentId::new());
    let stdin = child.stdin.take(); // held open
    let o = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .expect("mlc mcp lingered after mlcd hung up")
        .unwrap();
    drop(stdin);
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "{err}");
    assert!(err.contains("connection to mlcd closed"), "{err}");
}

// ───────────────────────────── memory ─────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_commands() {
    let dir = tempfile::tempdir().unwrap();
    let (sock, w) = start_fake(dir.path()).await;
    let id = format!("{:?}", w.memory_id);

    let o = mlc(dir.path(), &sock, &["memory", "search", "demo", "-n", "3", "wal", "colours"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("wal (also: write-ahead log)"), "{}", o.stdout);
    assert!(o.stdout.contains(&format!("{id}  decision  Database journal mode  stale: src/db.rs changed unreviewed")), "{}", o.stdout);
    assert!(o.stdout.contains("    The database runs in WAL mode.\n"), "{}", o.stdout);
    assert!(o.stdout.contains("Nothing matches `colours`.\ntry: write-ahead log\n"), "{}", o.stdout);

    let o = mlc(dir.path(), &sock, &["memory", "get", "demo", &id]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    for want in ["Database journal mode", "project · ", "2h ago · change abababababab", "unreviewed", "tags: store", "about: src/db.rs (version 0123456789ab)", "\nThe database runs in WAL mode.\n"] {
        assert!(o.stdout.contains(want), "{want}: {}", o.stdout);
    }
    let o = mlc(dir.path(), &sock, &["memory", "show", "demo", "nope"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("not a memory record id"), "{}", o.stderr);
    // The record belongs to `demo`: asking the global tier for it says so.
    let o = mlc(dir.path(), &sock, &["memory", "get", "global", &id]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("belongs to a project, not the global tier"), "{}", o.stderr);
    let o = mlc(dir.path(), &sock, &["memory", "get", "nosuchproject", &id]).await;
    assert_eq!(o.code, 1, "{}", o.stdout);

    let o = mlc(
        dir.path(),
        &sock,
        &["--json", "memory", "add", "demo", "--title", "Readers are query only", "--kind", "constraint", "--tag", "store", "--about", "src/db.rs", "--depends-on", &id, "So readers never write."],
    )
    .await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let r: MemoryRecord = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!((r.category, r.kind, r.tier), (Some(w.cat.id), MemoryKind::Constraint, MemoryTier::Searchable));
    assert_eq!((r.body.as_str(), r.pins[0].path.as_str()), ("So readers never write.", "src/db.rs"));
    assert_eq!(r.depends_on, [w.memory_id]);
    let o = mlc(dir.path(), &sock, &["memory", "add", "global", "--title", "t", "--kind", "rumour"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("rumour"), "{}", o.stderr);

    let o = mlc(dir.path(), &sock, &["memory", "add", "global", "--title", "t", "--unindexed", "--message", "nope"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("not a message id"), "{}", o.stderr);
    let msg = MessageId::new();
    let o = mlc(dir.path(), &sock, &["--json", "memory", "add", "global", "--title", "Long thread", "--unindexed", "--message", &format!("{msg:?}")]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let r: MemoryRecord = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!((r.category, r.tier, r.messages.as_slice()), (None, MemoryTier::Unindexed, [msg].as_slice()));

    // Review: the queue, then accepting empties it.
    let o = mlc(dir.path(), &sock, &["memory", "review", "demo"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.starts_with(&format!("1 waiting for review\n{id}  decision  Database journal mode\n")), "{}", o.stdout);
    assert!(o.stdout.contains("about src/db.rs") && o.stdout.contains("--accept <id>"), "{}", o.stdout);
    let o = mlc(dir.path(), &sock, &["memory", "review", "demo", "--accept", &id]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "accepted 1\nnothing waiting for review\n");
    let o = mlc(dir.path(), &sock, &["--json", "memory", "review", "demo"]).await;
    let v: Vec<MemoryRecord> = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v[0].id, w.memory_id);
    let o = mlc(dir.path(), &sock, &["memory", "review", "demo", "--reject", &id]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("not awaiting review"), "{}", o.stderr);

    let o = mlc(dir.path(), &sock, &["memory", "seed-aliases", "global"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(
        o.stdout,
        "2 proposed aliases in /data/memory/aliases.proposed.toml\nNothing is used until you copy entries into aliases.toml next to it.\n"
    );
}

// ───────────────────────────── C3: schedules ─────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn schedule_commands() {
    use mlc_protocol::schedule::*;
    let dir = tempfile::tempdir().unwrap();
    let (sock, w) = start_fake(dir.path()).await;

    let o = mlc(dir.path(), &sock, &["schedule", "list"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.starts_with("No schedules."), "{}", o.stdout);

    // A channel target by address, an agent by @name, none.
    let o = mlc(dir.path(), &sock, &["schedule", "add", "0 9 * * 1-5", "cargo test", "--to", "demo/#general", "--label", "tests"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.starts_with("1  every weekday at 9:00 am  tests  → demo/#general\n    $ cargo test\n    next: "), "{}", o.stdout);
    assert!(o.stdout.contains("last: exit 2, 1.5 s, 2m ago"), "{}", o.stdout);
    let o = mlc(dir.path(), &sock, &["--json", "schedule", "add", "*/5 * * * *", "uptime", "--to", "@coder"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let s: Schedule = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(s.target, ScheduleTarget::Agent { agent: AgentRef::Id { id: w.agent.id } });
    assert_eq!(s.label, "uptime");
    let o = mlc(dir.path(), &sock, &["schedule", "add", "@hourly", "date"]).await;
    assert_eq!(o.code, 1, "{}", o.stdout);
    assert!(o.stderr.contains("invalid schedule"), "{}", o.stderr);
    let o = mlc(dir.path(), &sock, &["schedule", "add", "0 * * * *", "date"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("→ #schedules"), "{}", o.stdout);
    let o = mlc(dir.path(), &sock, &["schedule", "add", "0  *  * * *", "date"]).await;
    assert_eq!(o.code, 1, "{}", o.stdout);
    assert!(o.stderr.contains("already runs this command"), "{}", o.stderr);
    let o = mlc(dir.path(), &sock, &["schedule", "add", "0 * * * *", "date", "--to", "demo/#nope"]).await;
    assert_eq!(o.code, 1, "{}", o.stdout);

    let o = mlc(dir.path(), &sock, &["schedule", "ls"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("2  every 5 minutes  uptime  → @coder\n"), "{}", o.stdout);
    assert!(o.stdout.contains("3  every hour  date  → #schedules\n"), "{}", o.stdout);
    // English only: no cron reaches a person, unless asked for with --cron.
    assert!(!o.stdout.contains('*'), "{}", o.stdout);
    let o = mlc(dir.path(), &sock, &["schedule", "ls", "--cron"]).await;
    assert!(o.stdout.contains("every 5 minutes  [*/5 * * * *]  uptime"), "{}", o.stdout);

    let o = mlc(dir.path(), &sock, &["schedule", "pause", "#2"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("→ @coder  paused\n") && o.stdout.contains("not running"), "{}", o.stdout);
    let o = mlc(dir.path(), &sock, &["schedule", "resume", "2"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(!o.stdout.contains("paused") && o.stdout.contains("next: "), "{}", o.stdout);
    let o = mlc(dir.path(), &sock, &["schedule", "rm", "1"]).await;
    assert_eq!((o.code, o.stdout.as_str()), (0, "removed schedule 1\n"), "{}", o.stderr);
    let o = mlc(dir.path(), &sock, &["schedule", "remove", "1"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("schedule 1 not found"), "{}", o.stderr);
    let o = mlc(dir.path(), &sock, &["schedule", "pause", "one"]).await;
    assert_eq!(o.code, 1);
    assert!(o.stderr.contains("not a schedule number"), "{}", o.stderr);
    // English without quotes: the words before the last argument are the time.
    let o = mlc(dir.path(), &sock, &["--json", "schedule", "add", "every", "weekday", "at", "9:30", "echo standup"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let s: Schedule = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!((s.cron.as_str(), s.command.as_str()), ("30 9 * * 1-5", "echo standup"));
    let o = mlc(dir.path(), &sock, &["schedule", "add", "whenever", "date"]).await;
    assert_eq!(o.code, 1, "{}", o.stdout);
    assert!(o.stderr.contains("I couldn't read 'whenever'"), "{}", o.stderr);
    assert_eq!(w.schedules.lock().unwrap().len(), 3);
}
