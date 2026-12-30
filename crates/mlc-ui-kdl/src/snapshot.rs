//! The read-only JSON snapshot of `AppStore` that KDL bindings read.
//!
//! Messages are deliberately left out (they are big and change on every
//! streamed token); everything here is small and stable, so the snapshot
//! hash only changes when something a widget could show changed.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use mlc_protocol::subzero::{LifetimeKind, ProcInfo, ProcState, UiBuildStatus};
use mlc_protocol::{AgentInfo, AgentState, ChannelKind, PermissionSubject, Room};
use mlc_ui_state::{AttentionReason, StoreState, SubzeroLink};
use serde_json::{Map, Value, json};

use crate::action::room_id;

/// Short status word for an agent state (also a color name for `dot`).
pub fn agent_status(s: &AgentState) -> &'static str {
    match s {
        AgentState::Idle => "idle",
        AgentState::Thinking => "thinking",
        AgentState::RunningTool { .. } => "running_tool",
        AgentState::AwaitingPermission { .. } => "awaiting_permission",
        AgentState::Stopped => "stopped",
        AgentState::Failed { .. } => "failed",
        AgentState::Finished { .. } => "finished",
    }
}

fn agent_detail(s: &AgentState) -> String {
    match s {
        AgentState::RunningTool { name } => name.clone(),
        AgentState::Failed { error } => error.clone(),
        AgentState::Finished { summary } => summary.clone(),
        _ => String::new(),
    }
}

/// Short word for a process state (also a color name).
pub fn proc_state(s: &ProcState) -> &'static str {
    match s {
        ProcState::Running => "running",
        ProcState::Deprioritized => "deprioritized",
        ProcState::Overdue => "overdue",
        ProcState::Terminating => "terminating",
        ProcState::Exited { .. } => "exited",
    }
}

fn attention_word(r: AttentionReason) -> &'static str {
    match r {
        AttentionReason::Overdue => "overdue",
        AttentionReason::Unbounded => "unbounded",
        AttentionReason::Flagged => "flagged",
    }
}

fn frac(used: f64, total: f64) -> f64 { if total > 0.0 { (used / total).clamp(0.0, 100.0) } else { 0.0 } }

fn finite(f: f32) -> f64 { if f.is_finite() { f as f64 } else { 0.0 } }

fn room_json(s: &StoreState, room: Room) -> Value {
    let cat = s.category_of_room(room);
    let agent = s.agent_in_room(room);
    json!({
        "id": room_id(room),
        "channel": room.channel.to_string(),
        "thread": room.thread.map(|t| t.to_string()),
        "kind": if room.thread.is_some() { "thread" } else { "channel" },
        "title": s.room_title(room),
        "category": cat.map(|c| c.to_string()),
        "category_name": cat.and_then(|c| s.category(c)).map(|c| c.name.clone()),
        "unread": s.unread.get(&room).copied().unwrap_or(0),
        "attention": s.room_needs_attention(room),
        "selected": s.selected_room == Some(room),
        "agent": agent.map(|a| a.id.to_string()),
        "agent_name": agent.map(|a| a.spec.name.clone()),
        "agent_status": agent.map(|a| agent_status(&a.state)),
    })
}

fn agent_json(s: &StoreState, a: &AgentInfo) -> Value {
    let pending = s.permissions.values().filter(|p| p.agent == a.id).count();
    let status = agent_status(&a.state);
    json!({
        "id": a.id.to_string(),
        "name": a.spec.name,
        "category": a.category.to_string(),
        "category_name": s.category(a.category).map(|c| c.name.clone()),
        "room": room_id(a.room),
        "room_title": s.room_title(a.room),
        "state": status,
        "status": status,
        "detail": agent_detail(&a.state),
        "busy": matches!(a.state, AgentState::Thinking | AgentState::RunningTool { .. }),
        "waiting": matches!(a.state, AgentState::AwaitingPermission { .. }),
        "active": !matches!(a.state, AgentState::Stopped | AgentState::Finished { .. } | AgentState::Failed { .. }),
        "provider": a.spec.provider.to_string(),
        "model": a.spec.model,
        "mode": serde_json::to_value(a.spec.permission_mode).unwrap_or(Value::Null),
        "branch": a.branch,
        "input_tokens": a.input_tokens,
        "output_tokens": a.output_tokens,
        "tokens": a.input_tokens + a.output_tokens,
        "created_ms": a.created_ms,
        "pending_permissions": pending,
        "selected": s.selected_room == Some(a.room),
    })
}

fn proc_json(s: &StoreState, p: &ProcInfo) -> Value {
    let reason = s.subzero.attention_reason(p);
    json!({
        "pid": p.key.pid,
        "start_us": p.key.start_us,
        "ppid": p.ppid,
        "owner": p.owner.tag(),
        "owner_name": s.owner_name(&p.owner),
        "agent": match &p.owner { mlc_protocol::subzero::ProcOwner::Agent(a) => Some(a.to_string()), _ => None },
        "argv": p.argv,
        "command": p.argv.join(" "),
        "signature": p.signature,
        "lifetime": p.lifetime.as_str(),
        "state": proc_state(&p.state),
        "started_ms": p.started_ms,
        "deadline_ms": p.deadline_ms,
        "mem_bytes": p.mem_bytes,
        "cpu_cores": finite(p.cpu_cores),
        "overdue": p.state == ProcState::Overdue,
        "unbounded": p.lifetime == LifetimeKind::Unbounded,
        "needs_attention": reason.is_some(),
        "attention": reason.map(attention_word),
    })
}

/// Build the snapshot. See the crate docs for the field reference.
pub fn build_snapshot(s: &StoreState, source: &str) -> Value {
    let mut root = Map::new();

    let (conn, conn_err) = match &s.connection {
        mlc_ui_state::ConnectionState::Connecting => ("connecting", None),
        mlc_ui_state::ConnectionState::Connected => ("connected", None),
        mlc_ui_state::ConnectionState::Disconnected { error } => ("disconnected", Some(error.clone())),
    };
    root.insert("connection".into(), json!(conn));
    root.insert("connected".into(), json!(s.connection.is_connected()));
    root.insert("connection_error".into(), json!(conn_err));
    root.insert("source".into(), json!(source));

    // Categories, channels, threads, rooms (sidebar order).
    let mut categories = Vec::new();
    let mut channels = Vec::new();
    let mut threads = Vec::new();
    let mut rooms = Vec::new();
    for c in &s.categories {
        let chans = s.channels_of(c.id);
        let agents = s.agents.values().filter(|a| a.category == c.id).count();
        categories.push(json!({
            "id": c.id.to_string(),
            "name": c.name,
            "root": c.root.display().to_string(),
            "channels": chans.len(),
            "agents": agents,
            "selected": s.selected_category == Some(c.id),
        }));
        for ch in chans {
            let room = Room::channel(ch.id);
            channels.push(json!({
                "id": ch.id.to_string(),
                "category": c.id.to_string(),
                "category_name": c.name,
                "name": ch.name,
                "kind": match ch.kind { ChannelKind::Text => "text", ChannelKind::Forum => "forum" },
                "topic": ch.topic,
                "room": if ch.kind == ChannelKind::Text { Some(room_id(room)) } else { None },
                "unread": s.unread.get(&room).copied().unwrap_or(0),
                "selected": s.selected_room.is_some_and(|r| r.channel == ch.id),
            }));
            if ch.kind == ChannelKind::Forum {
                for t in s.threads_of(ch.id) {
                    let room = Room::thread(ch.id, t.id);
                    threads.push(json!({
                        "id": t.id.to_string(),
                        "channel": ch.id.to_string(),
                        "channel_name": ch.name,
                        "category": c.id.to_string(),
                        "title": t.title,
                        "tags": t.tags,
                        "room": room_id(room),
                        "updated_ms": t.updated_ms,
                        "unread": s.unread.get(&room).copied().unwrap_or(0),
                        "selected": s.selected_room == Some(room),
                    }));
                }
            }
        }
        for r in s.rooms_of(c.id) {
            rooms.push(room_json(s, r));
        }
    }
    root.insert("categories".into(), Value::Array(categories));
    root.insert("channels".into(), Value::Array(channels));
    root.insert("threads".into(), Value::Array(threads));
    root.insert("rooms".into(), Value::Array(rooms));

    // Agents (oldest first) and pending permissions.
    let agents: Vec<Value> = s.agents_sorted(None).into_iter().map(|a| agent_json(s, a)).collect();
    let active = agents.iter().filter(|a| a["active"] == json!(true)).count();
    let busy = agents.iter().filter(|a| a["busy"] == json!(true)).count();
    root.insert("agents".into(), Value::Array(agents));
    let perms: Vec<Value> = s
        .pending_permissions(None)
        .into_iter()
        .map(|p| {
            let (kind, summary) = match &p.subject.shown() {
                PermissionSubject::Command { command, .. } => ("command", command.clone()),
                PermissionSubject::WriteOutside { path } => ("write_outside", path.display().to_string()),
                PermissionSubject::Network { host } => ("network", host.clone()),
                PermissionSubject::Tool { name, .. } => ("tool", name.clone()),
            };
            let agent = s.agents.get(&p.agent);
            json!({
                "id": p.id.to_string(),
                "agent": p.agent.to_string(),
                "agent_name": agent.map(|a| a.spec.name.clone()),
                "room": agent.map(|a| room_id(a.room)),
                "category": p.category.to_string(),
                "kind": kind,
                "summary": summary,
                "reason": p.reason,
                "signature": p.signature,
                "created_ms": p.created_ms,
            })
        })
        .collect();
    let n_perms = perms.len();
    root.insert("permissions".into(), Value::Array(perms));

    // Selection.
    let sel_room = s.selected_room;
    let sel_cat = s.selected_category;
    root.insert(
        "selection".into(),
        json!({
            "room": sel_room.map(room_id),
            "room_title": sel_room.map(|r| s.room_title(r)),
            "category": sel_cat.map(|c| c.to_string()),
            "category_name": sel_cat.and_then(|c| s.category(c)).map(|c| c.name.clone()),
            "agent": sel_room.and_then(|r| s.agent_in_room(r)).map(|a| agent_json(s, a)),
        }),
    );

    // sub-zero slice.
    let sz = &s.subzero;
    let (link, link_reason) = match &sz.link {
        SubzeroLink::Unknown => ("unknown", None),
        SubzeroLink::Connected => ("connected", None),
        SubzeroLink::Unavailable(r) => ("unavailable", Some(r.clone())),
    };
    root.insert("subzero".into(), json!({ "connected": sz.is_connected(), "link": link, "reason": link_reason }));
    let mut procs: Vec<&ProcInfo> = sz.procs.values().collect();
    procs.sort_by_key(|p| (p.started_ms, p.key));
    let procs_json: Vec<Value> = procs.iter().map(|p| proc_json(s, p)).collect();
    let n_procs = procs_json.len();
    root.insert("procs".into(), Value::Array(procs_json));
    let attention: Vec<Value> = sz.attention().into_iter().map(|p| proc_json(s, p)).collect();
    let n_attention = attention.len();
    root.insert("attention".into(), Value::Array(attention));
    let budget = sz.budget.as_ref().map(|b| {
        let mut v = serde_json::to_value(b).unwrap_or(Value::Null);
        if let Value::Object(m) = &mut v {
            m.insert("cpu_frac".into(), json!(frac(finite(b.cpu_cores), finite(b.budget.cpu_cores))));
            m.insert("mem_frac".into(), json!(frac(b.mem_bytes as f64, b.budget.mem_bytes as f64)));
            if let Some(Value::Array(owners)) = m.get_mut("per_owner") {
                for (o, src) in owners.iter_mut().zip(&b.per_owner) {
                    if let Value::Object(om) = o {
                        om.insert("owner".into(), json!(src.owner.tag()));
                        om.insert("owner_name".into(), json!(s.owner_name(&src.owner)));
                        om.insert("mem_frac".into(), json!(frac(src.mem_bytes as f64, src.share.mem_bytes as f64)));
                        om.insert("cpu_frac".into(), json!(frac(finite(src.cpu_cores), finite(src.share.cpu_cores))));
                    }
                }
            }
        }
        v
    });
    root.insert("budget".into(), budget.unwrap_or(Value::Null));
    let daemons: Vec<Value> = sz
        .daemons
        .iter()
        .map(|d| {
            let mut v = serde_json::to_value(d).unwrap_or(Value::Null);
            if let Value::Object(m) = &mut v {
                m.insert("path".into(), json!(d.path.display().to_string()));
                m.insert("running_pid".into(), json!(d.running.map(|k| k.pid)));
                m.insert(
                    "status".into(),
                    json!(match (&d.running, d.enabled) {
                        (Some(_), _) => "running",
                        (None, true) => "starting",
                        (None, false) => "stopped",
                    }),
                );
                m.insert("description".into(), json!(d.header.description));
            }
            v
        })
        .collect();
    root.insert("daemons".into(), Value::Array(daemons));
    let builds: Vec<Value> = sz
        .ui_builds
        .iter()
        .map(|b| {
            json!({
                "id": b.id,
                "path": b.path.display().to_string(),
                "created_ms": b.created_ms,
                "status": match b.status { UiBuildStatus::Candidate => "candidate", UiBuildStatus::Good => "good", UiBuildStatus::Bad => "bad", UiBuildStatus::Stale => "stale" },
                "current": b.current,
                "previous": b.previous,
                "note": b.note,
            })
        })
        .collect();
    root.insert("ui_builds".into(), Value::Array(builds));

    root.insert(
        "counts".into(),
        json!({
            "categories": s.categories.len(),
            "agents": s.agents.len(),
            "active_agents": active,
            "busy_agents": busy,
            "permissions": n_perms,
            "procs": n_procs,
            "attention": n_attention,
            "unread": s.unread.values().map(|n| *n as u64).sum::<u64>(),
        }),
    );
    Value::Object(root)
}

/// Stable hash of a snapshot (for memoization).
pub fn snapshot_hash(v: &Value) -> u64 {
    let mut h = DefaultHasher::new();
    hash_value(v, &mut h);
    h.finish()
}

fn hash_value(v: &Value, h: &mut DefaultHasher) {
    match v {
        Value::Null => 0u8.hash(h),
        Value::Bool(b) => (1u8, b).hash(h),
        Value::Number(n) => {
            2u8.hash(h);
            n.to_string().hash(h)
        }
        Value::String(s) => (3u8, s).hash(h),
        Value::Array(a) => {
            (4u8, a.len()).hash(h);
            for x in a {
                hash_value(x, h);
            }
        }
        Value::Object(m) => {
            (5u8, m.len()).hash(h);
            for (k, x) in m {
                k.hash(h);
                hash_value(x, h);
            }
        }
    }
}
