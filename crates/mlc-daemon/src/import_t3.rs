//! `Request::ImportT3` (`mlc_protocol::history`): the history of T3 Code into Malachite.
//!
//! * The T3 database is opened read only and never written.
//! * A T3 project goes to the project whose root is the same directory (after the path maps). With
//!   `create_projects`, a project is created for a root that exists here and has none yet; otherwise it is skipped.
//! * Each T3 thread that was not deleted becomes a post (tags: `t3`, the T3 provider, the model, `archived`,
//!   `subagent`): of the forum `#t3`, or of `#t3-subagents` when another thread started it. The project's main
//!   conversation ([`main_thread`]) goes into `#general` instead while that channel is empty.
//! * The agent's side is written by one offline agent per project, `@t3` (provider `custom:mock`, state `Stopped`):
//!   it is never brought online by a restart, owns no branch that exists, and its room is the forum itself, so a post
//!   in an imported thread does not reach it.
//! * T3 turn items become message parts: a user message is a person's message; reasoning, commands, file changes,
//!   tools, web searches and sub-agents are parts of the agent's message that the next assistant text closes;
//!   compactions and notices are system messages. Tool output is cut to [`OUTPUT_CAP`] (head and tail kept),
//!   diffs to [`DIFF_CAP`]; checkpoints are left out.
//! * Ids are derived from the T3 ids (time part = the T3 time), so a second run finds the posts it wrote and
//!   skips them, and history keeps its order.

use crate::core::{Core, RpcResult, blocking};
use crate::ops;
use mlc_protocol::history::{PathMap, T3ImportReport, T3ProjectReport};
use mlc_protocol::tuning::{AgentMeta, AgentTuning};
use mlc_protocol::*;
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The forum every project gets for its imported threads.
pub(crate) const FORUM: &str = "t3";
/// The forum of the threads that other threads started.
pub(crate) const SUB_FORUM: &str = "t3-subagents";
/// How many times longer than the next one a conversation must be to count as the project's main one.
const MAIN_RATIO: u32 = 5;
/// The name of the offline agent that signs the imported answers.
pub(crate) const AGENT: &str = "t3";
/// Tool output kept per call.
pub(crate) const OUTPUT_CAP: usize = 8 * 1024;
/// Diff kept per file change.
pub(crate) const DIFF_CAP: usize = 16 * 1024;
/// Text kept per message or prompt.
const TEXT_CAP: usize = 256 * 1024;

pub(crate) struct Opts {
    pub source: PathBuf,
    pub path_map: Vec<PathMap>,
    pub create_projects: bool,
    pub only: Vec<String>,
    pub dry_run: bool,
}

struct Project {
    title: String,
    root: String,
    threads: Vec<Thread>,
}

#[derive(Clone)]
struct Thread {
    id: String,
    title: String,
    tags: Vec<String>,
    created_ms: Millis,
    updated_ms: Millis,
    /// Started by another thread.
    subagent: bool,
    /// Turn items, to compare lengths.
    items: u32,
}

pub(crate) async fn run(core: &Arc<Core>, o: Opts) -> RpcResult<T3ImportReport> {
    if !o.source.is_file() {
        return Err(RpcError::bad_request(format!("{} is not a file", o.source.display())));
    }
    let source = o.source.clone();
    let projects = blocking(move || read_projects(&source).map_err(|e| RpcError::bad_request(format!("not a T3 database: {e}")))).await?;
    let mut report = T3ImportReport { dry_run: o.dry_run, projects: Vec::new() };
    for p in projects {
        if !o.only.is_empty() && !o.only.iter().any(|n| n.trim().eq_ignore_ascii_case(&p.title)) {
            continue;
        }
        let mut r = T3ProjectReport { title: p.title.clone(), source_root: p.root.clone(), ..Default::default() };
        if p.threads.is_empty() {
            r.skipped = Some("no threads".into());
            report.projects.push(r);
            continue;
        }
        let root = PathMap::apply(&o.path_map, &p.root).unwrap_or_else(|| PathBuf::from(&p.root));
        r.root = Some(root.clone());
        let Some(dir) = std::fs::canonicalize(&root).ok().filter(|d| d.is_dir()) else {
            r.skipped = Some(format!("{} is not a directory here", root.display()));
            report.projects.push(r);
            continue;
        };
        let existing = core.store.list_categories()?.into_iter().find(|c| c.root == dir).map(|c| c.id);
        let category = match existing {
            Some(id) => Some(id),
            None if !o.create_projects => {
                r.skipped = Some("no project has this root (create it, or pass --create-projects)".into());
                report.projects.push(r);
                continue;
            }
            None => {
                r.created = true;
                if o.dry_run {
                    None
                } else {
                    match ops::create_category(core, &p.title, dir).await {
                        Ok(cat) => Some(cat.id),
                        Err(e) => {
                            r.created = false;
                            r.skipped = Some(format!("could not create the project: {}", e.message));
                            report.projects.push(r);
                            continue;
                        }
                    }
                }
            }
        };
        r.category = category;
        let (c, src, dry) = (core.clone(), o.source.clone(), o.dry_run);
        let counts = blocking(move || import_project(&c, &src, category, &p.threads, dry)).await?;
        (r.threads, r.already, r.messages) = counts;
        report.projects.push(r);
    }
    Ok(report)
}

// ───────────────────────────── reading T3 ─────────────────────────────

fn open(source: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(db)
}

fn read_projects(source: &Path) -> rusqlite::Result<Vec<Project>> {
    let db = open(source)?;
    let mut projects: Vec<(String, Project)> = db
        .prepare("SELECT project_id, title, workspace_root FROM projection_projects ORDER BY created_at")?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, Project { title: r.get(1)?, root: r.get(2)?, threads: Vec::new() })))?
        .collect::<rusqlite::Result<_>>()?;
    let mut st = db.prepare(
        "SELECT thread_id, project_id, title, default_provider, created_at, updated_at, archived_at, payload_json,
                (SELECT COUNT(*) FROM orchestration_v2_projection_turn_items i WHERE i.thread_id = t.thread_id)
         FROM orchestration_v2_projection_threads t WHERE deleted_at IS NULL ORDER BY created_at",
    )?;
    let rows = st.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, Option<String>>(6)?,
            r.get::<_, Option<String>>(7)?,
            r.get::<_, u32>(8)?,
        ))
    })?;
    for row in rows {
        let (id, project, title, provider, created, updated, archived, payload, items) = row?;
        let Some((_, p)) = projects.iter_mut().find(|(pid, _)| *pid == project) else { continue };
        let payload: Value = payload.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null);
        let mut tags = vec!["t3".to_string()];
        if let Some(pv) = provider.as_deref().map(provider_tag).filter(|t| !t.is_empty()) {
            tags.push(pv);
        }
        if let Some(model) = payload.pointer("/modelSelection/model").and_then(Value::as_str).filter(|m| !m.is_empty()) {
            tags.push(model.to_string());
        }
        if archived.is_some() {
            tags.push("archived".into());
        }
        let subagent = is_subagent(&id, &payload);
        if subagent {
            tags.push("subagent".into());
        }
        let created_ms = parse_ms(&created).unwrap_or(0);
        let title = title.trim();
        p.threads.push(Thread {
            id,
            title: if title.is_empty() { "(untitled)".into() } else { truncate(title, 200) },
            tags,
            created_ms,
            updated_ms: parse_ms(&updated).unwrap_or(created_ms).max(created_ms),
            subagent,
            items,
        });
    }
    Ok(projects.into_iter().map(|(_, p)| p).collect())
}

/// Started by another thread: T3 records the parent in the lineage, whatever the shape of the id (delegated tasks and
/// the provider's own sub-agents are named differently).
fn is_subagent(id: &str, payload: &Value) -> bool {
    payload.pointer("/lineage/parentThreadId").and_then(Value::as_str).is_some_and(|p| !p.is_empty()) || id.starts_with("thread:delegated-task")
}

/// The project's main conversation: the only one a person started, or the one [`MAIN_RATIO`] times longer than the
/// next. `None` when no conversation stands out.
fn main_thread(threads: &[Thread]) -> Option<&Thread> {
    let mut own: Vec<&Thread> = threads.iter().filter(|t| !t.subagent).collect();
    own.sort_by_key(|t| std::cmp::Reverse(t.items));
    match own.as_slice() {
        [] => None,
        [only] => Some(only),
        [first, second, ..] => (first.items >= second.items.saturating_mul(MAIN_RATIO)).then_some(first),
    }
}

/// `claudePersonal` → `claude`, `acpRegistry_opencode_acp` → `opencode`.
fn provider_tag(p: &str) -> String {
    let p = p.to_ascii_lowercase();
    if p.starts_with("claude") {
        "claude".into()
    } else if p.contains("opencode") {
        "opencode".into()
    } else {
        p.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect()
    }
}

/// One T3 turn item, in thread order.
struct Item {
    id: String,
    kind: String,
    status: String,
    at: Option<Millis>,
    p: Value,
}

fn read_items(db: &Connection, thread: &str) -> rusqlite::Result<Vec<Item>> {
    let mut st = db.prepare_cached(
        "SELECT turn_item_id, type, status, payload_json FROM orchestration_v2_projection_turn_items
         WHERE thread_id = ?1 ORDER BY ordinal",
    )?;
    let rows = st.query_map(params![thread], |r| {
        let p: Value = serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or(Value::Null);
        let at = p.get("startedAt").or_else(|| p.get("updatedAt")).and_then(Value::as_str).and_then(parse_ms);
        Ok(Item { id: r.get(0)?, kind: r.get(1)?, status: r.get::<_, Option<String>>(2)?.unwrap_or_default(), at, p })
    })?;
    rows.collect()
}

/// User messages T3 kept outside its turn items (queued and steering messages, prompts of delegated threads).
fn read_user_messages(db: &Connection, thread: &str) -> rusqlite::Result<Vec<(String, Millis, Value)>> {
    let mut st = db.prepare_cached(
        "SELECT message_id, created_at, payload_json FROM orchestration_v2_projection_messages
         WHERE thread_id = ?1 AND role = 'user' ORDER BY created_at",
    )?;
    let rows = st.query_map(params![thread], |r| {
        let at = parse_ms(&r.get::<_, String>(1)?).unwrap_or(0);
        Ok((r.get(0)?, at, serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or(Value::Null)))
    })?;
    rows.collect()
}

// ───────────────────────────── writing ─────────────────────────────

/// (threads imported, threads already there, messages written)
fn import_project(core: &Core, source: &Path, category: Option<CategoryId>, threads: &[Thread], dry_run: bool) -> RpcResult<(u32, u32, u32)> {
    let db = open(source).map_err(|e| RpcError::internal(format!("{}: {e}", source.display())))?;
    let target = match category {
        Some(c) if !dry_run => {
            let forum = ensure_forum(core, c, FORUM, "Conversations imported from T3 Code")?;
            Some((c, forum, ensure_agent(core, c, forum)?))
        }
        _ => None,
    };
    let sub_forum = match target {
        Some((c, ..)) if threads.iter().any(|t| t.subagent) => {
            Some(ensure_forum(core, c, SUB_FORUM, "Sub-agent conversations imported from T3 Code")?)
        }
        _ => None,
    };
    let main = main_thread(threads).map(|t| t.id.as_str());
    let (mut imported, mut already, mut messages) = (0, 0, 0);
    for t in threads {
        let id = ThreadId(det("thread", &t.id, t.created_ms));
        if category.is_some() && core.store.get_thread(id)?.is_some() {
            already += 1;
            continue;
        }
        let items = read_items(&db, &t.id).map_err(|e| RpcError::internal(format!("thread {}: {e}", t.id)))?;
        let extra = read_user_messages(&db, &t.id).map_err(|e| RpcError::internal(format!("thread {}: {e}", t.id)))?;
        let (cat, forum, agent) = target.unwrap_or((CategoryId::nil(), ChannelId::nil(), AgentId::nil()));
        let forum = sub_forum.filter(|_| t.subagent).unwrap_or(forum);
        let mut msgs = convert(cat, Room::thread(forum, id), agent, t.created_ms, &items, &extra);
        let is_main = main == Some(t.id.as_str());
        // The main conversation has no post to find: its first message tells whether an earlier run wrote it.
        if is_main
            && category.is_some()
            && let Some(first) = msgs.first()
            && core.store.get_message(first.id)?.is_some()
        {
            already += 1;
            continue;
        }
        imported += 1;
        messages += msgs.len() as u32;
        if target.is_none() {
            continue;
        }
        if is_main && let Some(general) = empty_general(core, cat)? {
            msgs.iter_mut().for_each(|m| m.room = general);
            core.store.insert_messages(&msgs)?;
            continue;
        }
        let updated_ms = msgs.last().map_or(t.updated_ms, |m| m.created_ms.max(t.updated_ms));
        let th = ForumThread { id, channel: forum, category: cat, title: t.title.clone(), tags: t.tags.clone(), created_ms: t.created_ms, updated_ms };
        core.store.insert_thread(&th)?;
        core.store.insert_messages(&msgs)?;
        core.publish(Event::ThreadUpserted(th));
    }
    Ok((imported, already, messages))
}

/// The project's `#general` when nothing was written in it yet: imported history must come before anything newer.
fn empty_general(core: &Core, category: CategoryId) -> RpcResult<Option<Room>> {
    let general = core.store.list_channels(category)?.into_iter().find(|c| c.kind == ChannelKind::Text && c.name.eq_ignore_ascii_case("general"));
    let Some(room) = general.map(|c| Room::channel(c.id)) else { return Ok(None) };
    Ok(core.store.history(room, None, 1)?.is_empty().then_some(room))
}

fn ensure_forum(core: &Core, category: CategoryId, name: &str, topic: &str) -> RpcResult<ChannelId> {
    if let Some(ch) = core.store.list_channels(category)?.into_iter().find(|c| c.name.eq_ignore_ascii_case(name)) {
        if ch.kind != ChannelKind::Forum {
            return Err(RpcError::bad_request(format!("#{name} exists and is not a forum; rename it to import")));
        }
        return Ok(ch.id);
    }
    Ok(ops::create_channel(core, category, name, ChannelKind::Forum, Some(topic.into()))?.id)
}

/// The offline agent that signs the imported answers: reused when the forum already has one.
fn ensure_agent(core: &Core, category: CategoryId, forum: ChannelId) -> RpcResult<AgentId> {
    let agents = core.store.list_agents(Some(category))?;
    if let Some(a) = agents.iter().find(|a| a.room == Room::channel(forum) && a.spec.provider == crate::backends::mock_provider()) {
        return Ok(a.id);
    }
    let taken = |n: &str| agents.iter().any(|a| mention::handle(&a.spec.name) == mention::handle(n));
    let name = [AGENT.to_string(), format!("{AGENT}-import")]
        .into_iter()
        .chain((2..100).map(|i| format!("{AGENT}-import-{i}")))
        .find(|n| !taken(n))
        .ok_or_else(|| RpcError::internal("no free name for the import agent"))?;
    let info = AgentInfo {
        id: AgentId::new(),
        category,
        room: Room::channel(forum),
        spec: AgentSpec {
            name,
            provider: crate::backends::mock_provider(),
            model: "mock".into(),
            system_prompt: Some("History imported from T3 Code. This agent only signs the imported answers.".into()),
            permission_mode: PermissionMode::ReadOnly,
            reasoning_effort: None,
            tuning: AgentTuning::default(),
        },
        state: AgentState::Stopped,
        branch: "t3-import".into(),
        workdir: PathBuf::new(),
        input_tokens: 0,
        output_tokens: 0,
        created_ms: now_ms(),
        meta: AgentMeta::default(),
    };
    core.store.insert_agent(&info)?;
    core.publish(Event::AgentUpserted(info.clone()));
    Ok(info.id)
}

// ───────────────────────────── converting ─────────────────────────────

/// The messages of one thread, oldest first.
fn convert(category: CategoryId, room: Room, agent: AgentId, start_ms: Millis, items: &[Item], extra_user: &[(String, Millis, Value)]) -> Vec<Message> {
    let mut out: Vec<Message> = Vec::new();
    let mut seen_user: HashSet<&str> = HashSet::new();
    // The agent's message being built: (first item id, time, parts).
    let mut pending: Option<(String, Millis, Vec<Part>)> = None;
    let mut last = start_ms;
    let msg = |key: &str, at: Millis, author: Author, parts: Vec<Part>| Message {
        id: MessageId(det("message", key, at)),
        category,
        room,
        author,
        created_ms: at,
        parts,
        status: MessageStatus::Complete,
        place: Default::default(),
    };
    let flush = |pending: &mut Option<(String, Millis, Vec<Part>)>, out: &mut Vec<Message>| {
        if let Some((key, at, parts)) = pending.take().filter(|(_, _, p)| !p.is_empty()) {
            out.push(msg(&key, at, Author::Agent(agent), parts));
        }
    };
    for it in items {
        let at = it.at.unwrap_or(last).max(start_ms);
        last = at;
        let s = |k: &str| it.p.get(k).and_then(Value::as_str).unwrap_or("");
        let mut add = |parts: Vec<Part>| {
            pending.get_or_insert_with(|| (it.id.clone(), at, Vec::new())).2.extend(parts);
        };
        let failed = !matches!(it.status.as_str(), "completed" | "");
        match it.kind.as_str() {
            "user_message" => {
                flush(&mut pending, &mut out);
                if let Some(m) = it.p.get("messageId").and_then(Value::as_str) {
                    seen_user.insert(m);
                }
                out.push(msg(&it.id, at, Author::Human, user_parts(&it.p)));
            }
            "assistant_message" => {
                let text = s("text").trim();
                if !text.is_empty() {
                    add(vec![Part::Text { text: truncate(text, TEXT_CAP) }]);
                }
                flush(&mut pending, &mut out);
            }
            "reasoning" => {
                let text = s("text").trim();
                if !text.is_empty() {
                    add(vec![Part::Reasoning { text: truncate(text, TEXT_CAP) }]);
                }
            }
            "command_execution" => {
                let mut output = cap(s("output"), OUTPUT_CAP);
                let code = it.p.get("exitCode").and_then(Value::as_i64);
                if let Some(c) = code.filter(|c| *c != 0) {
                    output.push_str(&format!("\n[exit code {c}]"));
                }
                if output.trim().is_empty() && failed {
                    output = format!("[{}]", it.status);
                }
                add(tool(&it.id, "shell", json!({ "command": s("input") }), output, failed || code.is_some_and(|c| c != 0)));
            }
            "file_change" => {
                let input = json!({ "path": s("fileName"), "changes": it.p.get("changes").cloned().unwrap_or(Value::Null) });
                add(tool(&it.id, "edit_file", input, cap(s("diffStr"), DIFF_CAP), failed));
            }
            "dynamic_tool" => {
                let name = Some(s("toolName")).filter(|n| !n.is_empty()).unwrap_or("tool");
                let input = match it.p.get("input") {
                    Some(Value::String(t)) => serde_json::from_str(t).unwrap_or_else(|_| json!({ "input": t })),
                    Some(v) => v.clone(),
                    None => Value::Null,
                };
                let output = match it.p.get("output") {
                    Some(Value::String(t)) => cap(t, OUTPUT_CAP),
                    Some(Value::Null) | None if !s("viewedImagePath").is_empty() => format!("[viewed image {}]", s("viewedImagePath")),
                    Some(Value::Null) | None => String::new(),
                    Some(v) => cap(&v.to_string(), OUTPUT_CAP),
                };
                add(tool(&it.id, name, input, output, failed));
            }
            "web_search" => {
                let results: Vec<String> = it
                    .p
                    .get("results")
                    .and_then(Value::as_array)
                    .map(|rs| rs.iter().map(|r| format!("{} — {}", r.get("title").and_then(Value::as_str).unwrap_or(""), r.get("url").and_then(Value::as_str).unwrap_or(""))).collect())
                    .unwrap_or_default();
                let input = json!({ "queries": it.p.get("patterns").cloned().unwrap_or(Value::Null) });
                add(tool(&it.id, "web_search", input, cap(&results.join("\n"), OUTPUT_CAP), failed));
            }
            "subagent" => {
                let input = json!({ "title": s("title"), "driver": s("driver"), "prompt": truncate(s("prompt"), TEXT_CAP) });
                add(tool(&it.id, "subagent", input, cap(s("result"), OUTPUT_CAP), failed));
            }
            "compaction" => {
                flush(&mut pending, &mut out);
                let mut text = "Context compacted".to_string();
                if let (Some(b), Some(a)) = (it.p.get("beforeTokenCount").and_then(Value::as_u64), it.p.get("afterTokenCount").and_then(Value::as_u64)) {
                    text.push_str(&format!(" ({b} → {a} tokens)"));
                }
                if !s("summary").trim().is_empty() {
                    text.push_str(&format!(":\n\n{}", truncate(s("summary").trim(), TEXT_CAP)));
                }
                out.push(msg(&it.id, at, Author::System, vec![Part::Text { text }]));
            }
            "notification" | "system_notice" => {
                let text = [s("summary"), s("message"), s("detail")].into_iter().map(str::trim).filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n\n");
                if !text.is_empty() {
                    flush(&mut pending, &mut out);
                    out.push(msg(&it.id, at, Author::System, vec![Part::Text { text: truncate(&text, TEXT_CAP) }]));
                }
            }
            // checkpoint, run_interrupt_result and kinds this importer does not know: nothing to show.
            _ => {}
        }
    }
    flush(&mut pending, &mut out);
    for (id, at, p) in extra_user.iter().filter(|(id, _, _)| !seen_user.contains(id.as_str())) {
        let parts = user_parts(p);
        if parts.iter().any(|p| matches!(p, Part::Text { text } if !text.trim().is_empty())) {
            out.push(msg(id, (*at).max(start_ms), Author::Human, parts));
        }
    }
    // Stable: items keep their T3 order; the extra user messages fall in by time.
    out.sort_by_key(|m| m.created_ms);
    out
}

fn user_parts(p: &Value) -> Vec<Part> {
    let mut text = truncate(p.get("text").and_then(Value::as_str).unwrap_or("").trim(), TEXT_CAP);
    let files: Vec<String> = p
        .get("attachments")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|f| f.get("name").and_then(Value::as_str)).map(|n| format!("📎 {n}")).collect())
        .unwrap_or_default();
    if !files.is_empty() {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&files.join("\n"));
        text.push_str("\n(attachments were not imported)");
    }
    vec![Part::Text { text }]
}

fn tool(id: &str, name: &str, input: Value, output: String, is_error: bool) -> Vec<Part> {
    vec![Part::ToolCall { call_id: id.to_string(), name: name.to_string(), input }, Part::ToolResult { call_id: id.to_string(), output, is_error }]
}

// ───────────────────────────── helpers ─────────────────────────────

/// A ULID whose time is `ms` and whose random part comes from the T3 key: the same T3 row gives the same id.
fn det(kind: &str, key: &str, ms: Millis) -> ulid::Ulid {
    let h = blake3::hash(format!("t3-import\0{kind}\0{key}").as_bytes());
    let mut b = [0u8; 16];
    b.copy_from_slice(&h.as_bytes()[..16]);
    ulid::Ulid::from_parts(ms, u128::from_le_bytes(b))
}

/// At most `max` bytes: the head and the tail, with how much was left out between them.
pub(crate) fn cap(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let head = floor(s, max * 2 / 3);
    let tail_start = ceil(s, s.len() - (max - head.len()));
    format!("{head}\n… [{} bytes left out] …\n{}", tail_start - head.len(), &s[tail_start..])
}

/// At most `max` bytes, cut at a character boundary, with an ellipsis when cut.
fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max { s.to_string() } else { format!("{}…", floor(s, max)) }
}

fn floor(s: &str, mut i: usize) -> &str {
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    &s[..i]
}

fn ceil(s: &str, mut i: usize) -> usize {
    while !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// `2026-12-17T04:57:25.650Z` (or with an offset) → Unix milliseconds.
pub(crate) fn parse_ms(s: &str) -> Option<Millis> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b' ') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, se) = (n(0..4)?, n(5..7)?, n(8..10)?, n(11..13)?, n(14..16)?, n(17..19)?);
    let mut i = 19;
    let mut frac = 0i64;
    if b.get(i) == Some(&b'.') {
        i += 1;
        let start = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        let digits = &s[start..i];
        frac = format!("{:0<3}", &digits[..digits.len().min(3)]).parse().ok()?;
    }
    let offset_min = match b.get(i) {
        None | Some(b'Z') | Some(b'z') => 0,
        Some(c @ (b'+' | b'-')) => {
            let sign = if *c == b'+' { 1 } else { -1 };
            sign * (n(i + 1..i + 3)? * 60 + n(i + 4..i + 6)?)
        }
        _ => return None,
    };
    // Days from the civil date (Howard Hinnant's algorithm).
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * (mo + if mo > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let ms = ((days * 86_400 + h * 3600 + mi * 60 + se - offset_min * 60) * 1000) + frac;
    u64::try_from(ms).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_t3_times() {
        assert_eq!(parse_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_ms("2026-12-17T04:57:25.650Z"), Some(1_797_483_445_650));
        assert_eq!(parse_ms("2026-12-17T05:57:25.65+01:00"), Some(1_797_483_445_650));
        assert_eq!(parse_ms("2000-02-29T12:00:00.000Z"), Some(951_825_600_000));
        assert_eq!(parse_ms("yesterday"), None);
    }

    #[test]
    fn caps_keep_head_and_tail_on_char_boundaries() {
        let s = "é".repeat(5000);
        let c = cap(&s, 1000);
        assert!(c.len() < 1100 && c.starts_with('é') && c.ends_with('é') && c.contains("bytes left out"));
        assert_eq!(cap("short", 10), "short");
        assert_eq!(truncate("ééé", 3), "é…");
    }

    #[test]
    fn same_t3_row_gives_same_id_in_time_order() {
        assert_eq!(det("thread", "a", 5), det("thread", "a", 5));
        assert_ne!(det("thread", "a", 5), det("thread", "b", 5));
        assert!(det("message", "z", 1) < det("message", "a", 2));
        assert_eq!(det("thread", "a", 1_797_483_445_650).timestamp_ms(), 1_797_483_445_650);
    }

    fn thread(id: &str, subagent: bool, items: u32) -> Thread {
        Thread { id: id.into(), title: id.into(), tags: vec![], created_ms: 0, updated_ms: 0, subagent, items }
    }

    #[test]
    fn the_lineage_tells_a_subagent_whatever_its_id() {
        let child = json!({ "lineage": { "parentThreadId": "import:claude:x", "relationshipToParent": "subagent" } });
        assert!(is_subagent("thread:provider:1", &child));
        assert!(is_subagent("thread:delegated-task:1", &Value::Null));
        assert!(!is_subagent("import:claude:x", &json!({ "lineage": { "parentThreadId": null } })));
        assert!(!is_subagent("import:claude:x", &Value::Null));
    }

    #[test]
    fn the_main_thread_is_the_only_one_or_stands_out() {
        let main = |t: &[Thread]| main_thread(t).map(|t| t.id.clone());
        assert_eq!(main(&[]), None);
        assert_eq!(main(&[thread("s", true, 900)]), None, "a sub-agent is never the main one");
        assert_eq!(main(&[thread("a", false, 3), thread("s", true, 900)]), Some("a".into()));
        assert_eq!(main(&[thread("a", false, 284), thread("b", false, 15464)]), Some("b".into()));
        assert_eq!(main(&[thread("a", false, 811), thread("b", false, 1201)]), None);
    }

    fn item(id: &str, kind: &str, at: Millis, p: Value) -> Item { Item { id: id.into(), kind: kind.into(), status: "completed".into(), at: Some(at), p } }

    #[test]
    fn turns_become_messages() {
        let items = vec![
            item("u1", "user_message", 10, json!({ "messageId": "m1", "text": "hola", "attachments": [{ "name": "a.png" }] })),
            item("r1", "reasoning", 11, json!({ "text": "thinking" })),
            item("c1", "command_execution", 12, json!({ "input": "ls", "output": "x", "exitCode": 2 })),
            item("k1", "checkpoint", 12, json!({})),
            item("a1", "assistant_message", 13, json!({ "text": "done" })),
            item("p1", "compaction", 14, json!({ "beforeTokenCount": 100, "afterTokenCount": 10 })),
            item("a2", "assistant_message", 15, json!({ "text": "more" })),
        ];
        let extra = vec![("m1".to_string(), 10, json!({ "text": "hola" })), ("m2".to_string(), 14, json!({ "text": "steer" }))];
        let (cat, ch, th, ag) = (CategoryId::new(), ChannelId::new(), ThreadId::new(), AgentId::new());
        let msgs = convert(cat, Room::thread(ch, th), ag, 0, &items, &extra);
        let shape: Vec<(Author, usize)> = msgs.iter().map(|m| (m.author, m.parts.len())).collect();
        assert_eq!(shape, vec![(Author::Human, 1), (Author::Agent(ag), 4), (Author::System, 1), (Author::Human, 1), (Author::Agent(ag), 1)]);
        assert!(matches!(&msgs[0].parts[0], Part::Text { text } if text.contains("📎 a.png")));
        assert!(matches!(&msgs[1].parts[2], Part::ToolResult { is_error: true, output, .. } if output.contains("exit code 2")));
        assert!(matches!(&msgs[2].parts[0], Part::Text { text } if text == "Context compacted (100 → 10 tokens)"));
        assert!(matches!(&msgs[3].parts[0], Part::Text { text } if text == "steer"));
        // A second conversion gives the same ids.
        let again = convert(cat, Room::thread(ch, th), ag, 0, &items, &extra);
        assert_eq!(msgs.iter().map(|m| m.id).collect::<Vec<_>>(), again.iter().map(|m| m.id).collect::<Vec<_>>());
    }
}
