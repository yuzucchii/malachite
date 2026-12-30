//! Live rendering of daemon events for one room (used by `tail -f`,
//! `send --wait` and `chat`). [`LiveRenderer::on_event`] turns an [`Event`]
//! into the text to print, so it can be tested without a terminal.

use crate::format::*;
use crate::style::*;
use mlc_protocol::*;
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Seg {
    None,
    Text,
    Reasoning,
}

pub struct LiveRenderer {
    room: Option<Room>,
    category: Option<CategoryId>,
    pub names: Names,
    room_agents: HashSet<AgentId>,
    /// Agents of `room_agents` that can no longer answer.
    silent: HashSet<AgentId>,
    msgs: HashMap<MessageId, Message>,
    /// The message whose lines are at the bottom of the output.
    current: Option<MessageId>,
    /// Running turns of which something was printed: below other output they go on as "(continued)".
    begun: HashSet<MessageId>,
    line_start: bool,
    seg: Seg,
    shown_perms: HashSet<PermissionId>,
    resolved_perms: HashSet<PermissionId>,
    pending: VecDeque<PermissionRequest>,
    own_texts: VecDeque<String>,
    interactive: bool,
    json: bool,
    agent_msgs_seen: u64,
    agent_msgs_finished: u64,
}

impl LiveRenderer {
    /// Render events of `room` (or of a whole `category` when `room` is None).
    /// `agents` seeds names and which agents live in the room.
    pub fn new(room: Option<Room>, category: Option<CategoryId>, agents: &[AgentInfo]) -> Self {
        let mut r = LiveRenderer {
            room,
            category,
            names: Names::new(agents),
            room_agents: HashSet::new(),
            silent: HashSet::new(),
            msgs: HashMap::new(),
            current: None,
            begun: HashSet::new(),
            line_start: true,
            seg: Seg::None,
            shown_perms: HashSet::new(),
            resolved_perms: HashSet::new(),
            pending: VecDeque::new(),
            own_texts: VecDeque::new(),
            interactive: false,
            json: false,
            agent_msgs_seen: 0,
            agent_msgs_finished: 0,
        };
        for a in agents {
            r.track_agent(a);
        }
        r
    }

    /// Show the `[y]/[a]/[n]` hint under permission prompts.
    pub fn interactive(mut self, on: bool) -> Self {
        self.interactive = on;
        self
    }

    /// Print relevant events as JSON lines instead of text.
    pub fn json(mut self, on: bool) -> Self {
        self.json = on;
        self
    }

    /// A message with this text is about to be posted by us: don't echo it.
    pub fn expect_own(&mut self, text: &str) {
        self.own_texts.push_back(text.to_string());
        if self.own_texts.len() > 32 {
            self.own_texts.pop_front();
        }
    }

    /// Oldest unanswered permission request in scope.
    pub fn pending_permission(&self) -> Option<&PermissionRequest> {
        self.pending.front()
    }

    pub fn pending_permissions(&self) -> impl Iterator<Item = &PermissionRequest> {
        self.pending.iter()
    }

    /// Remove a permission from the local queue (after answering it).
    pub fn forget_permission(&mut self, id: PermissionId) {
        self.pending.retain(|p| p.id != id);
    }

    /// Ids of messages still streaming in scope.
    pub fn streaming(&self) -> Vec<MessageId> {
        let mut v: Vec<&Message> = self
            .msgs
            .values()
            .filter(|m| m.status == MessageStatus::Streaming)
            .collect();
        v.sort_by_key(|m| m.created_ms);
        v.into_iter().map(|m| m.id).collect()
    }

    /// Agents living in the room.
    /// Agents in scope that can still answer (not finished/stopped/failed).
    pub fn answering_agents(&self) -> Vec<AgentId> {
        self.room_agents().into_iter().filter(|a| !self.silent.contains(a)).collect()
    }

    pub fn room_agents(&self) -> Vec<AgentId> {
        let mut v: Vec<AgentId> = self.room_agents.iter().copied().collect();
        v.sort();
        v
    }

    /// (agent messages created, agent messages finished) since construction.
    pub fn agent_message_counts(&self) -> (u64, u64) {
        (self.agent_msgs_seen, self.agent_msgs_finished)
    }

    /// Track a message loaded from history (no output): a still-streaming
    /// message keeps rendering as deltas arrive; permission parts are marked seen.
    pub fn adopt(&mut self, m: &Message) {
        for p in &m.parts {
            if let Part::Permission { request } = p {
                self.shown_perms.insert(request.id);
                if request.resolution != PermissionResolution::Pending {
                    self.resolved_perms.insert(request.id);
                }
            }
        }
        if m.status == MessageStatus::Streaming {
            if matches!(m.author, Author::Agent(_)) {
                self.agent_msgs_seen += 1;
            }
            self.msgs.insert(m.id, m.clone());
            self.begun.insert(m.id);
        }
    }

    /// End any partial line (call before printing something else). A running turn goes on under a new header.
    pub fn flush_line(&mut self) -> String {
        let mut out = String::new();
        self.break_line(&mut out);
        self.current = None;
        out
    }

    /// Render one event. Returns what to print (possibly empty).
    pub fn on_event(&mut self, ev: &Event) -> String {
        let (relevant, text) = self.dispatch(ev);
        if self.json {
            if relevant {
                let mut s = serde_json::to_string(ev).unwrap_or_default();
                s.push('\n');
                return s;
            }
            return String::new();
        }
        text
    }

    fn in_scope(&self, room: &Room, category: CategoryId) -> bool {
        match self.room {
            Some(r) => r == *room,
            None => self.category.is_none_or(|c| c == category),
        }
    }

    fn perm_in_scope(&self, p: &PermissionRequest) -> bool {
        match self.room {
            Some(_) => self.room_agents.contains(&p.agent),
            None => self.category.is_none_or(|c| c == p.category),
        }
    }

    fn track_agent(&mut self, a: &AgentInfo) {
        self.names.insert(a);
        let inside = match self.room {
            Some(r) => a.room == r,
            None => self.category.is_none_or(|c| c == a.category),
        };
        if inside {
            self.room_agents.insert(a.id);
            // A finished/stopped/failed agent never replies: `send --wait`
            // must not wait for it.
            if matches!(a.state, AgentState::Finished { .. } | AgentState::Stopped | AgentState::Failed { .. }) {
                self.silent.insert(a.id);
            } else {
                self.silent.remove(&a.id);
            }
        }
    }

    fn dispatch(&mut self, ev: &Event) -> (bool, String) {
        match ev {
            Event::MessageCreated(m) if self.in_scope(&m.room, m.category) => {
                (true, self.on_created(m))
            }
            Event::MessageDelta {
                id,
                category,
                room,
                delta,
            } if self.in_scope(room, *category) => (true, self.on_delta(*id, delta)),
            Event::MessageFinished {
                id,
                category,
                room,
                status,
            } if self.in_scope(room, *category) => (true, self.on_finished(*id, status)),
            Event::MessageCut { id, category, room, keep, cut } if self.in_scope(room, *category) => {
                // Nothing to print: the newcomer ends the line, and the turn's next output comes below it.
                if let Some(m) = self.msgs.get_mut(id) {
                    m.place.apply_cut(*keep, cut);
                }
                (true, String::new())
            }
            Event::PermissionRequested(p) if self.perm_in_scope(p) => (true, self.on_perm(p)),
            Event::PermissionResolved(p) if self.perm_in_scope(p) => (true, self.on_perm(p)),
            Event::AgentUpserted(a) => {
                let was_in = self.room_agents.contains(&a.id);
                self.track_agent(a);
                let inside = self.room_agents.contains(&a.id);
                if !inside {
                    return (false, String::new());
                }
                let mut out = String::new();
                match &a.state {
                    AgentState::Stopped | AgentState::Failed { .. } => {
                        self.break_line(&mut out);
                        out.push_str(&dim(&format!(
                            "· {} is {}",
                            a.spec.name,
                            state_name(&a.state)
                        )));
                        out.push('\n');
                    }
                    _ if !was_in => {
                        self.break_line(&mut out);
                        out.push_str(&dim(&format!(
                            "· {} joined ({}, {})",
                            a.spec.name,
                            agent_model(&a.spec),
                            mode_name(a.spec.permission_mode)
                        )));
                        out.push('\n');
                    }
                    _ => {}
                }
                (true, out)
            }
            Event::AgentRemoved { id, .. } => {
                let had = self.room_agents.remove(id);
                (had, String::new())
            }
            Event::Lagged { skipped } => {
                let mut out = String::new();
                self.break_line(&mut out);
                out.push_str(&yellow(&format!(
                    "· missed {skipped} events (connection too slow)"
                )));
                out.push('\n');
                (true, out)
            }
            _ => (false, String::new()),
        }
    }

    // ── output primitives ──

    fn break_line(&mut self, out: &mut String) {
        if !self.line_start {
            out.push('\n');
            self.line_start = true;
        }
        self.seg = Seg::None;
    }

    fn emit(&mut self, out: &mut String, text: &str, seg: Seg) {
        let text = &readable(text);
        if self.seg != seg && self.seg != Seg::None {
            self.break_line(out);
        }
        self.seg = seg;
        for (i, piece) in text.split('\n').enumerate() {
            if i > 0 {
                out.push('\n');
                self.line_start = true;
            }
            if piece.is_empty() {
                continue;
            }
            if self.line_start {
                out.push_str(INDENT);
                if seg == Seg::Reasoning {
                    out.push_str(&reasoning("┆ "));
                }
                self.line_start = false;
            }
            out.push_str(&if seg == Seg::Reasoning {
                reasoning(piece)
            } else {
                piece.to_string()
            });
        }
    }

    fn line(&mut self, out: &mut String, l: &str) {
        self.break_line(out);
        out.push_str(INDENT);
        out.push_str(l);
        out.push('\n');
    }

    fn header(&mut self, out: &mut String, m: &Message) {
        self.break_line(out);
        out.push_str(&format!(
            "{} {}",
            dim(&clock(m.created_ms)),
            self.names.author(&m.author)
        ));
        out.push('\n');
        self.current = Some(m.id);
    }

    /// Put a running turn at the bottom again: its header and the tool calls that are still open.
    fn resume(&mut self, out: &mut String, m: &Message) {
        if !self.begun.contains(&m.id) {
            self.header(out, m);
            return;
        }
        self.break_line(out);
        let ms = m.place.cuts.last().map_or_else(now_ms, |c| c.ms);
        out.push_str(&format!("{} {}{}\n", dim(&clock(ms)), self.names.author(&m.author), dim(CONTINUED)));
        self.current = Some(m.id);
        for i in open_calls(m) {
            self.render_part(out, &m.parts[i]);
        }
    }

    /// Whether `delta` shows anything that is worth putting its turn at the bottom again.
    fn worth_resuming(&self, m: &Message, delta: &PartDelta) -> bool {
        match delta {
            PartDelta::Text { text, .. } | PartDelta::Reasoning { text, .. } => !text.trim().is_empty(),
            PartDelta::Push { part } => match part {
                Part::Text { text } | Part::Reasoning { text } => !text.trim().is_empty(),
                Part::Permission { request } => self.perm_is_news(request),
                Part::Usage { .. } => false,
                // The result of a call that stays above (the one that posted the newcomer) says nothing new.
                Part::ToolResult { call_id, .. } => {
                    let is_call = |p: &Part| matches!(p, Part::ToolCall { call_id: c, .. } if c == call_id);
                    !m.parts.iter().any(is_call) || open_calls(m).into_iter().any(|i| is_call(&m.parts[i]))
                }
                _ => true,
            },
            PartDelta::Replace { part: Part::Permission { request }, .. } => self.perm_is_news(request),
            PartDelta::Replace { .. } => false,
        }
    }

    /// Whether [`Self::perm_text`] would print anything.
    fn perm_is_news(&self, p: &PermissionRequest) -> bool {
        !self.resolved_perms.contains(&p.id) && (p.resolution != PermissionResolution::Pending || !self.shown_perms.contains(&p.id))
    }

    fn render_part(&mut self, out: &mut String, part: &Part) {
        match part {
            Part::Text { text } => self.emit(out, text, Seg::Text),
            Part::Reasoning { text } => self.emit(out, text, Seg::Reasoning),
            Part::Permission { request } => {
                let s = self.perm_text(request);
                out.push_str(&s);
            }
            Part::Usage {
                input_tokens,
                output_tokens,
                cached_tokens,
            } => {
                let l = usage_line(*input_tokens, *output_tokens, *cached_tokens);
                self.line(out, &l);
            }
            other => {
                for l in part_lines(other, false) {
                    self.line(out, &l);
                }
            }
        }
    }

    // ── events ──

    fn on_created(&mut self, m: &Message) -> String {
        let mut out = String::new();
        if m.author == Author::Human {
            let text = m.text();
            if let Some(pos) = self.own_texts.iter().position(|t| *t == text) {
                self.own_texts.remove(pos);
                if self.interactive {
                    // It stands where it was typed: a running turn goes on below it.
                    return self.flush_line();
                }
                return out;
            }
        }
        if matches!(m.author, Author::Agent(_)) {
            self.agent_msgs_seen += 1;
        }
        if m.status == MessageStatus::Streaming {
            self.header(&mut out, m);
            self.msgs.insert(
                m.id,
                Message {
                    parts: vec![],
                    ..m.clone()
                },
            );
            for p in &m.parts {
                self.render_part(&mut out, p);
            }
            if let Some(slot) = self.msgs.get_mut(&m.id) {
                slot.parts = m.parts.clone();
            }
            if !m.parts.is_empty() {
                self.begun.insert(m.id);
            }
        } else {
            self.break_line(&mut out);
            self.current = None;
            for p in &m.parts {
                if let Part::Permission { request } = p {
                    self.shown_perms.insert(request.id);
                    if request.resolution != PermissionResolution::Pending {
                        self.resolved_perms.insert(request.id);
                    }
                }
            }
            if matches!(m.author, Author::Agent(_)) {
                self.agent_msgs_finished += 1;
            }
            out.push_str(&message_block(m, &self.names, false));
        }
        out
    }

    fn on_delta(&mut self, id: MessageId, delta: &PartDelta) -> String {
        let mut out = String::new();
        let Some(m) = self.msgs.get(&id) else {
            return out; // started before we subscribed
        };
        let nparts = m.parts.len();
        let same_kind = |idx: usize, text: bool| match m.parts.get(idx) {
            Some(Part::Text { .. }) => text,
            Some(Part::Reasoning { .. }) => !text,
            _ => false,
        };
        let new_part = match delta {
            PartDelta::Text { index, .. } => *index >= nparts || !same_kind(*index, true),
            PartDelta::Reasoning { index, .. } => *index >= nparts || !same_kind(*index, false),
            _ => true,
        };
        let mut resumed = false;
        if self.current != Some(id) {
            if !self.worth_resuming(m, delta) {
                if let Some(m) = self.msgs.get_mut(&id) {
                    m.apply(delta);
                }
                return out;
            }
            let m = m.clone();
            resumed = self.begun.contains(&id);
            self.resume(&mut out, &m);
        }
        self.begun.insert(id);
        match delta {
            PartDelta::Text { text, .. } => {
                if new_part {
                    self.break_line(&mut out);
                }
                let text = if resumed { continuation(text) } else { text };
                self.emit(&mut out, text, Seg::Text);
            }
            PartDelta::Reasoning { text, .. } => {
                if new_part {
                    self.break_line(&mut out);
                }
                let text = if resumed { continuation(text) } else { text };
                self.emit(&mut out, text, Seg::Reasoning);
            }
            PartDelta::Push { part } => self.render_part(&mut out, part),
            PartDelta::Replace {
                part: Part::Permission { request },
                ..
            } => {
                let s = self.perm_text(request);
                out.push_str(&s);
            }
            PartDelta::Replace { .. } => {}
        }
        if let Some(m) = self.msgs.get_mut(&id) {
            m.apply(delta);
        }
        out
    }

    fn on_finished(&mut self, id: MessageId, status: &MessageStatus) -> String {
        let mut out = String::new();
        let Some(m) = self.msgs.remove(&id) else {
            return out;
        };
        if matches!(m.author, Author::Agent(_)) {
            self.agent_msgs_finished += 1;
        }
        if let Some(l) = status_line(status) {
            if self.current != Some(id) {
                self.resume(&mut out, &m);
            }
            self.line(&mut out, &l);
        } else if self.current == Some(id) {
            self.break_line(&mut out);
        }
        self.begun.remove(&id);
        if self.current == Some(id) {
            self.current = None;
        }
        out
    }

    fn on_perm(&mut self, p: &PermissionRequest) -> String {
        self.perm_text(p)
    }

    /// Prompt for a new request, or a one-liner for a resolution (deduplicated).
    fn perm_text(&mut self, p: &PermissionRequest) -> String {
        let mut out = String::new();
        match &p.resolution {
            PermissionResolution::Pending => {
                if !self.shown_perms.insert(p.id) || self.resolved_perms.contains(&p.id) {
                    return out;
                }
                self.pending.push_back(p.clone());
                let who = self.names.agent(p.agent);
                self.line(
                    &mut out,
                    &format!(
                        "{} {} wants to {}",
                        paint("1;33", "?"),
                        bold(&who),
                        subject_summary(&p.subject)
                    ),
                );
                for l in subject_in_full(&p.subject) {
                    self.line(&mut out, &format!("  │ {l}"));
                }
                let mut detail = one_line(&p.reason);
                if !p.signature.is_empty() {
                    detail.push_str(&format!(" · signature `{}`", one_line(&p.signature)));
                }
                self.line(&mut out, &format!("  {}", dim(&detail)));
                if self.interactive {
                    self.line(
                        &mut out,
                        &format!(
                            "  {} once  {} always (project)  {} global  {} deny",
                            bold("[y]"),
                            bold("[a]"),
                            bold("[g]"),
                            bold("[n]")
                        ),
                    );
                }
            }
            res => {
                self.pending.retain(|x| x.id != p.id);
                if !self.resolved_perms.insert(p.id) {
                    return out;
                }
                self.shown_perms.insert(p.id);
                let mark = if matches!(res, PermissionResolution::Allowed { .. }) {
                    green("✓")
                } else {
                    red("✗")
                };
                self.line(
                    &mut out,
                    &format!(
                        "{mark} {} · {}",
                        subject_summary(&p.subject),
                        resolution_text(res)
                    ),
                );
            }
        }
        out
    }
}

/// The tool calls of `m` that wait for their result, without those its last cut left above.
fn open_calls(m: &Message) -> Vec<usize> {
    let answered: HashSet<&str> =
        m.parts.iter().filter_map(|p| if let Part::ToolResult { call_id, .. } = p { Some(call_id.as_str()) } else { None }).collect();
    let cut = m.place.cuts.last();
    let below = |i: usize| cut.is_none_or(|c| i >= c.part || c.open.contains(&i));
    let open = |(i, p): (usize, &Part)| match p {
        Part::ToolCall { call_id, .. } if !answered.contains(call_id.as_str()) && below(i) => Some(i),
        _ => None,
    };
    m.parts.iter().enumerate().filter_map(open).collect()
}

/// Text that goes on right under a header: without the line breaks or the space that separated it from what is above.
fn continuation(text: &str) -> &str {
    let rest = text.trim_start_matches('\n');
    if rest.len() < text.len() { rest } else { text.trim_start_matches(' ') }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Fx {
        cat: CategoryId,
        room: Room,
        agent: AgentInfo,
    }

    fn fx() -> Fx {
        let cat = CategoryId::new();
        let room = Room::channel(ChannelId::new());
        let agent = AgentInfo {
            id: AgentId::new(),
            category: cat,
            room,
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
            branch: "agent/coder".into(),
            workdir: PathBuf::from("/w"),
            input_tokens: 0,
            output_tokens: 0,
            created_ms: 0,
            meta: Default::default(),
        };
        Fx { cat, room, agent }
    }

    fn msg(f: &Fx, author: Author, parts: Vec<Part>, status: MessageStatus) -> Message {
        Message {
            id: MessageId::new(),
            category: f.cat,
            room: f.room,
            author,
            created_ms: now_ms(),
            parts,
            status,
            place: Default::default(),
        }
    }

    fn strip_header(s: &str) -> String {
        // header is "<clock> <name>\n"; replace the clock for stable assertions
        s.lines()
            .map(|l| {
                if l.starts_with(|c: char| c.is_ascii_digit()) {
                    l.split_once(' ').map(|x| x.1).unwrap_or(l)
                } else {
                    l
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn streams_text_reasoning_tools() {
        let f = fx();
        let mut r = LiveRenderer::new(Some(f.room), Some(f.cat), std::slice::from_ref(&f.agent));
        let m = msg(
            &f,
            Author::Agent(f.agent.id),
            vec![],
            MessageStatus::Streaming,
        );
        let id = m.id;
        let ev = |delta: PartDelta| Event::MessageDelta {
            id,
            category: f.cat,
            room: f.room,
            delta,
        };
        let mut out = String::new();
        out += &r.on_event(&Event::MessageCreated(m.clone()));
        out += &r.on_event(&ev(PartDelta::Reasoning {
            index: 0,
            text: "let me ".into(),
        }));
        out += &r.on_event(&ev(PartDelta::Reasoning {
            index: 0,
            text: "think".into(),
        }));
        out += &r.on_event(&ev(PartDelta::Text {
            index: 1,
            text: "Hello ".into(),
        }));
        out += &r.on_event(&ev(PartDelta::Text {
            index: 1,
            text: "world\nline two".into(),
        }));
        out += &r.on_event(&ev(PartDelta::Push {
            part: Part::ToolCall {
                call_id: "c".into(),
                name: "bash".into(),
                input: serde_json::json!({"command": "cargo test"}),
            },
        }));
        out += &r.on_event(&ev(PartDelta::Push {
            part: Part::ToolResult {
                call_id: "c".into(),
                output: "ok\n".into(),
                is_error: false,
            },
        }));
        out += &r.on_event(&ev(PartDelta::Text {
            index: 4,
            text: "done".into(),
        }));
        assert_eq!(r.streaming(), vec![id]);
        out += &r.on_event(&Event::MessageFinished {
            id,
            category: f.cat,
            room: f.room,
            status: MessageStatus::Complete,
        });
        assert_eq!(
            strip_header(&out),
            "coder\n  ┆ let me think\n  Hello world\n  line two\n  ⚙ bash cargo test\n    ↳ ok\n  done"
        );
        assert!(out.ends_with("done\n"));
        assert!(r.streaming().is_empty());
        assert_eq!(r.agent_message_counts(), (1, 1));
    }

    #[test]
    fn skips_own_messages_and_other_rooms() {
        let f = fx();
        let mut r = LiveRenderer::new(Some(f.room), Some(f.cat), std::slice::from_ref(&f.agent));
        r.expect_own("hi there");
        let mine = msg(
            &f,
            Author::Human,
            vec![Part::Text {
                text: "hi there".into(),
            }],
            MessageStatus::Complete,
        );
        assert_eq!(r.on_event(&Event::MessageCreated(mine.clone())), "");
        // the same text again (from another client) is shown
        let s = r.on_event(&Event::MessageCreated(Message {
            id: MessageId::new(),
            ..mine.clone()
        }));
        assert!(s.ends_with("you\n  hi there\n"), "{s}");
        let elsewhere = Message {
            room: Room::channel(ChannelId::new()),
            ..mine
        };
        assert_eq!(r.on_event(&Event::MessageCreated(elsewhere)), "");
    }

    #[test]
    fn permission_prompts_dedupe_and_resolve() {
        let f = fx();
        let mut r = LiveRenderer::new(Some(f.room), Some(f.cat), std::slice::from_ref(&f.agent))
            .interactive(true);
        let req = PermissionRequest {
            id: PermissionId::new(),
            agent: f.agent.id,
            category: f.cat,
            subject: PermissionSubject::Command {
                command: "docker ps".into(),
                cwd: "/w".into(),
            },
            reason: "unknown binary".into(),
            signature: "docker ps".into(),
            resolution: PermissionResolution::Pending,
            created_ms: 0,
            deadline_ms: None,
            decided_by_timeout: false,
            recommended: None,
        };
        let s = r.on_event(&Event::PermissionRequested(req.clone()));
        assert!(s.contains("? coder wants to run `docker ps`"), "{s}");
        assert!(s.contains("unknown binary · signature `docker ps`"));
        assert!(s.contains("[y] once"));
        assert_eq!(r.pending_permission().map(|p| p.id), Some(req.id));
        // the same request shown again as a message part is not repeated
        let m = msg(
            &f,
            Author::Agent(f.agent.id),
            vec![],
            MessageStatus::Streaming,
        );
        r.on_event(&Event::MessageCreated(m.clone()));
        let s = r.on_event(&Event::MessageDelta {
            id: m.id,
            category: f.cat,
            room: f.room,
            delta: PartDelta::Push {
                part: Part::Permission {
                    request: req.clone(),
                },
            },
        });
        assert!(!s.contains("wants to"), "{s}");
        let done = PermissionRequest {
            resolution: PermissionResolution::Allowed {
                scope: PermissionScope::Category,
            },
            ..req.clone()
        };
        let s = r.on_event(&Event::PermissionResolved(done.clone()));
        assert_eq!(s, "  ✓ run `docker ps` · allowed (always, in this project)\n");
        assert!(r.pending_permission().is_none());
        assert_eq!(r.on_event(&Event::PermissionResolved(done)), "");
        // other agents' permissions are out of scope
        let other = PermissionRequest {
            id: PermissionId::new(),
            agent: AgentId::new(),
            ..req
        };
        assert_eq!(r.on_event(&Event::PermissionRequested(other)), "");
    }

    #[test]
    fn failure_and_json_mode() {
        let f = fx();
        let mut r = LiveRenderer::new(Some(f.room), Some(f.cat), std::slice::from_ref(&f.agent));
        let m = msg(
            &f,
            Author::Agent(f.agent.id),
            vec![Part::Text { text: "par".into() }],
            MessageStatus::Streaming,
        );
        let s = r.on_event(&Event::MessageCreated(m.clone()));
        assert!(s.ends_with("coder\n  par"), "{s:?}");
        let s = r.on_event(&Event::MessageFinished {
            id: m.id,
            category: f.cat,
            room: f.room,
            status: MessageStatus::Failed {
                error: "429".into(),
            },
        });
        assert_eq!(s, "\n  ✗ this turn failed: 429\n");

        let mut j =
            LiveRenderer::new(Some(f.room), Some(f.cat), std::slice::from_ref(&f.agent)).json(true);
        let s = j.on_event(&Event::MessageCreated(m.clone()));
        let v: serde_json::Value = serde_json::from_str(s.trim()).unwrap();
        assert_eq!(v["event"], "message_created");
        assert_eq!(
            j.on_event(&Event::AuthChanged(AuthStatus {
                provider: ProviderId::Xai,
                state: AuthState::SignedOut
            })),
            ""
        );
    }

    #[test]
    fn agent_state_changes() {
        let f = fx();
        let mut r = LiveRenderer::new(Some(f.room), Some(f.cat), &[]);
        let s = r.on_event(&Event::AgentUpserted(f.agent.clone()));
        assert_eq!(s, "· coder joined (custom:mock echo, workspace-write)\n");
        assert_eq!(r.room_agents(), vec![f.agent.id]);
        let s = r.on_event(&Event::AgentUpserted(AgentInfo {
            state: AgentState::Thinking,
            ..f.agent.clone()
        }));
        assert_eq!(s, "");
        let s = r.on_event(&Event::AgentUpserted(AgentInfo {
            state: AgentState::Stopped,
            ..f.agent.clone()
        }));
        assert_eq!(s, "· coder is stopped\n");
        assert_eq!(r.room_agents(), vec![f.agent.id]);
        assert!(r.answering_agents().is_empty(), "a stopped agent never answers");
    }
}
