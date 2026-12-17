//! Flatten the store's category → channel → thread hierarchy into the rows the
//! sidebar renders (pure, unit tested).

use crate::status::AgentActivity;
use mlc_protocol::*;
use mlc_ui_state::StoreState;
use std::collections::HashSet;

/// Default number of threads shown under a forum before "Show N more".
pub const DEFAULT_THREAD_LIMIT: usize = 5;

/// View options of the tree (persisted by the sidebar).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeOptions {
    pub collapsed_categories: HashSet<CategoryId>,
    /// Forums whose thread list is hidden.
    pub collapsed_forums: HashSet<ChannelId>,
    /// Forums showing all threads instead of the first `thread_limit`.
    pub expanded_forums: HashSet<ChannelId>,
    pub thread_limit: usize,
}

impl Default for TreeOptions {
    fn default() -> Self {
        Self {
            collapsed_categories: HashSet::new(),
            collapsed_forums: HashSet::new(),
            expanded_forums: HashSet::new(),
            thread_limit: DEFAULT_THREAD_LIMIT,
        }
    }
}

/// Agent living in a room, summarized for a row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentBrief {
    pub id: AgentId,
    pub name: String,
    pub activity: AgentActivity,
    pub state_label: String,
}

impl AgentBrief {
    fn of(a: &AgentInfo) -> Self {
        Self {
            id: a.id,
            name: a.spec.name.clone(),
            activity: AgentActivity::of(&a.state),
            state_label: crate::status::agent_state_short(&a.state),
        }
    }
}

/// Room-level flags shared by channel and thread rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomFlags {
    pub selected: bool,
    pub unread: u32,
    /// A pending permission request from an agent in this room.
    pub attention: bool,
    pub agent: Option<AgentBrief>,
}

/// One rendered sidebar row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NavRow {
    Category { id: CategoryId, name: String, collapsed: bool, attention: bool, live_agents: usize },
    Channel { id: ChannelId, category: CategoryId, name: String, flags: RoomFlags },
    Forum {
        id: ChannelId,
        category: CategoryId,
        name: String,
        collapsed: bool,
        thread_count: usize,
        /// Sum of unread counts of its threads (shown when collapsed).
        unread: u32,
        /// Any thread needs attention.
        attention: bool,
        /// A thread of this forum is selected.
        contains_selection: bool,
    },
    Thread { id: ThreadId, forum: ChannelId, category: CategoryId, title: String, updated_ms: Millis, flags: RoomFlags },
    /// "Show N more" under a truncated forum.
    MoreThreads { forum: ChannelId, hidden: usize },
    /// Placeholder under a category with no channels.
    EmptyCategory { category: CategoryId },
}

impl NavRow {
    /// The room this row opens, if any.
    pub fn room(&self) -> Option<Room> {
        match self {
            NavRow::Channel { id, .. } => Some(Room::channel(*id)),
            NavRow::Thread { id, forum, .. } => Some(Room::thread(*forum, *id)),
            _ => None,
        }
    }

    /// Stable string key (element ids, tests).
    pub fn key(&self) -> String {
        match self {
            NavRow::Category { id, .. } => format!("cat-{id}"),
            NavRow::Channel { id, .. } => format!("ch-{id}"),
            NavRow::Forum { id, .. } => format!("forum-{id}"),
            NavRow::Thread { id, .. } => format!("th-{id}"),
            NavRow::MoreThreads { forum, .. } => format!("more-{forum}"),
            NavRow::EmptyCategory { category } => format!("empty-{category}"),
        }
    }
}

fn flags(state: &StoreState, room: Room) -> RoomFlags {
    RoomFlags {
        selected: state.selected_room == Some(room),
        unread: state.unread.get(&room).copied().unwrap_or(0),
        attention: state.room_needs_attention(room),
        agent: state.agent_in_room(room).map(AgentBrief::of),
    }
}

/// Threads of `forum`, most recently active first (ties: newest created first).
pub fn sorted_threads(state: &StoreState, forum: ChannelId) -> Vec<&ForumThread> {
    let mut v: Vec<&ForumThread> = state.threads_of(forum).iter().collect();
    v.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then(b.created_ms.cmp(&a.created_ms)));
    v
}

/// Build the rows for every category, in store order (position, created).
/// Channels keep their store order (position, created); forum threads are
/// sorted by recent activity and truncated to `thread_limit` unless expanded,
/// but the selected thread and threads needing attention are always shown.
pub fn flatten_tree(state: &StoreState, opts: &TreeOptions) -> Vec<NavRow> {
    let mut rows = Vec::new();
    for cat in &state.categories {
        let collapsed = opts.collapsed_categories.contains(&cat.id);
        let rooms = state.rooms_of(cat.id);
        let attention = rooms.iter().any(|r| state.room_needs_attention(*r));
        let live_agents = state.agents_sorted(Some(cat.id)).iter().filter(|a| AgentActivity::of(&a.state).is_live()).count();
        rows.push(NavRow::Category { id: cat.id, name: cat.name.clone(), collapsed, attention, live_agents });
        let channels = state.channels_of(cat.id);
        if collapsed {
            // Keep the selected room reachable even when its category is folded.
            if let Some(sel) = state.selected_room
                && let Some(ch) = channels.iter().find(|c| c.id == sel.channel) {
                    push_selected_only(state, ch, sel, &mut rows);
                }
            continue;
        }
        if channels.is_empty() {
            rows.push(NavRow::EmptyCategory { category: cat.id });
            continue;
        }
        for ch in channels {
            match ch.kind {
                ChannelKind::Text => rows.push(NavRow::Channel {
                    id: ch.id,
                    category: cat.id,
                    name: ch.name.clone(),
                    flags: flags(state, Room::channel(ch.id)),
                }),
                ChannelKind::Forum => push_forum(state, opts, ch, &mut rows),
            }
        }
    }
    rows
}

fn forum_row(state: &StoreState, ch: &Channel, collapsed: bool) -> NavRow {
    let threads = state.threads_of(ch.id);
    let mut unread = 0;
    let mut attention = false;
    let mut contains_selection = false;
    for t in threads {
        let room = Room::thread(ch.id, t.id);
        unread += state.unread.get(&room).copied().unwrap_or(0);
        attention |= state.room_needs_attention(room);
        contains_selection |= state.selected_room == Some(room);
    }
    NavRow::Forum {
        id: ch.id,
        category: ch.category,
        name: ch.name.clone(),
        collapsed,
        thread_count: threads.len(),
        unread,
        attention,
        contains_selection,
    }
}

fn thread_row(state: &StoreState, ch: &Channel, t: &ForumThread) -> NavRow {
    NavRow::Thread {
        id: t.id,
        forum: ch.id,
        category: ch.category,
        title: t.title.clone(),
        updated_ms: t.updated_ms,
        flags: flags(state, Room::thread(ch.id, t.id)),
    }
}

fn push_forum(state: &StoreState, opts: &TreeOptions, ch: &Channel, rows: &mut Vec<NavRow>) {
    let collapsed = opts.collapsed_forums.contains(&ch.id);
    rows.push(forum_row(state, ch, collapsed));
    let threads = sorted_threads(state, ch.id);
    if collapsed {
        if let Some(sel) = state.selected_room.filter(|r| r.channel == ch.id)
            && let Some(t) = sel.thread.and_then(|tid| threads.iter().find(|t| t.id == tid)) {
                rows.push(thread_row(state, ch, t));
            }
        return;
    }
    let limit = if opts.expanded_forums.contains(&ch.id) { usize::MAX } else { opts.thread_limit };
    let mut hidden = 0;
    for (i, t) in threads.iter().enumerate() {
        let room = Room::thread(ch.id, t.id);
        let pinned = state.selected_room == Some(room) || state.room_needs_attention(room);
        if i < limit || pinned {
            rows.push(thread_row(state, ch, t));
        } else {
            hidden += 1;
        }
    }
    if hidden > 0 {
        rows.push(NavRow::MoreThreads { forum: ch.id, hidden });
    }
}

fn push_selected_only(state: &StoreState, ch: &Channel, sel: Room, rows: &mut Vec<NavRow>) {
    match (ch.kind, sel.thread) {
        (ChannelKind::Text, _) => rows.push(NavRow::Channel {
            id: ch.id,
            category: ch.category,
            name: ch.name.clone(),
            flags: flags(state, sel),
        }),
        (ChannelKind::Forum, Some(tid)) => {
            if let Some(t) = state.thread(ch.id, tid) {
                rows.push(forum_row(state, ch, false));
                rows.push(thread_row(state, ch, t));
            }
        }
        (ChannelKind::Forum, None) => rows.push(forum_row(state, ch, true)),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;

    pub(crate) struct Fixture {
        pub state: StoreState,
        pub cat_a: CategoryId,
        pub cat_b: CategoryId,
        pub general: ChannelId,
        pub random: ChannelId,
        pub forum: ChannelId,
        pub threads: Vec<ThreadId>,
        pub agent: AgentId,
    }

    pub(crate) fn fixture() -> Fixture {
        let mut s = StoreState::new();
        let cat = |name: &str, position: u32| Category {
            id: CategoryId::new(),
            name: name.into(),
            root: PathBuf::from(format!("/src/{name}")),
            position,
            created_ms: 1,
        };
        // Insert b first: ordering must come from `position`.
        let b = cat("beta", 1);
        let a = cat("alpha", 0);
        s.set_categories(vec![b.clone(), a.clone()]);
        let ch = |category: CategoryId, name: &str, kind: ChannelKind, position: u32| Channel {
            id: ChannelId::new(),
            category,
            name: name.into(),
            kind,
            topic: None,
            position,
            created_ms: 1,
        };
        let general = ch(a.id, "general", ChannelKind::Text, 0);
        let forum = ch(a.id, "tasks", ChannelKind::Forum, 1);
        let random = ch(a.id, "random", ChannelKind::Text, 2);
        s.set_channels(a.id, vec![random.clone(), general.clone(), forum.clone()]);
        let mut threads = Vec::new();
        let mut ts = Vec::new();
        for i in 0..8u64 {
            let t = ForumThread {
                id: ThreadId::new(),
                channel: forum.id,
                category: a.id,
                title: format!("task {i}"),
                tags: vec![],
                created_ms: 100 + i,
                updated_ms: 1_000 + i * 10,
            };
            threads.push(t.id);
            ts.push(t);
        }
        s.set_threads(forum.id, ts);
        let agent = AgentInfo {
            id: AgentId::new(),
            category: a.id,
            room: Room::channel(general.id),
            spec: AgentSpec {
                name: "Atlas".into(),
                provider: ProviderId::OpenAi,
                model: "gpt".into(),
                system_prompt: None,
                permission_mode: PermissionMode::WorkspaceWrite,
                reasoning_effort: None,
            },
            state: AgentState::Thinking,
            branch: "agent/atlas".into(),
            workdir: PathBuf::from("/tmp/w"),
            input_tokens: 0,
            output_tokens: 0,
            created_ms: 5,
        };
        s.set_agents(None, vec![agent.clone()]);
        Fixture { state: s, cat_a: a.id, cat_b: b.id, general: general.id, random: random.id, forum: forum.id, threads, agent: agent.id }
    }

    fn keys(rows: &[NavRow]) -> Vec<String> {
        rows.iter()
            .map(|r| match r {
                NavRow::Category { name, .. } => format!("C:{name}"),
                NavRow::Channel { name, .. } => format!("#{name}"),
                NavRow::Forum { name, .. } => format!("F:{name}"),
                NavRow::Thread { title, .. } => format!("T:{title}"),
                NavRow::MoreThreads { hidden, .. } => format!("+{hidden}"),
                NavRow::EmptyCategory { .. } => "empty".into(),
            })
            .collect()
    }

    #[test]
    fn order_and_truncation() {
        let f = fixture();
        let rows = flatten_tree(&f.state, &TreeOptions::default());
        assert_eq!(
            keys(&rows),
            vec![
                "C:alpha", "#general", "F:tasks", "T:task 7", "T:task 6", "T:task 5", "T:task 4", "T:task 3", "+3", "#random",
                "C:beta", "empty"
            ]
        );
        match &rows[0] {
            NavRow::Category { live_agents, attention, .. } => {
                assert_eq!(*live_agents, 1);
                assert!(!attention);
            }
            other => panic!("{other:?}"),
        }
        match &rows[1] {
            NavRow::Channel { flags, .. } => {
                let a = flags.agent.as_ref().unwrap();
                assert_eq!(a.name, "Atlas");
                assert_eq!(a.activity, AgentActivity::Busy);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(rows[1].room(), Some(Room::channel(f.general)));
    }

    #[test]
    fn expanded_and_collapsed_forums() {
        let f = fixture();
        let mut opts = TreeOptions::default();
        opts.expanded_forums.insert(f.forum);
        let rows = flatten_tree(&f.state, &opts);
        assert_eq!(rows.iter().filter(|r| matches!(r, NavRow::Thread { .. })).count(), 8);
        assert!(!rows.iter().any(|r| matches!(r, NavRow::MoreThreads { .. })));

        let mut opts = TreeOptions::default();
        opts.collapsed_forums.insert(f.forum);
        let rows = flatten_tree(&f.state, &opts);
        assert_eq!(keys(&rows), vec!["C:alpha", "#general", "F:tasks", "#random", "C:beta", "empty"]);
    }

    #[test]
    fn selected_thread_stays_visible() {
        let mut f = fixture();
        // Oldest thread (index 0) is beyond the limit.
        let room = Room::thread(f.forum, f.threads[0]);
        f.state.select_room(Some(room));
        let rows = flatten_tree(&f.state, &TreeOptions::default());
        let k = keys(&rows);
        assert!(k.contains(&"T:task 0".to_string()));
        assert!(k.contains(&"+2".to_string()));
        let sel: Vec<_> = rows.iter().filter(|r| matches!(r, NavRow::Thread { flags, .. } if flags.selected)).collect();
        assert_eq!(sel.len(), 1);
        assert!(rows.iter().any(|r| matches!(r, NavRow::Forum { contains_selection: true, .. })));

        // Collapsed category still shows the selection.
        let mut opts = TreeOptions::default();
        opts.collapsed_categories.insert(f.cat_a);
        let rows = flatten_tree(&f.state, &opts);
        assert_eq!(keys(&rows), vec!["C:alpha", "F:tasks", "T:task 0", "C:beta", "empty"]);

        let mut opts = TreeOptions::default();
        opts.collapsed_categories.insert(f.cat_b);
        let rows = flatten_tree(&f.state, &opts);
        assert_eq!(keys(&rows).last().unwrap(), "C:beta");
        let _ = (f.random, f.agent);
    }

    #[test]
    fn unread_marks() {
        let mut f = fixture();
        f.state.unread.insert(Room::thread(f.forum, f.threads[7]), 4);
        f.state.unread.insert(Room::channel(f.random), 2);
        let rows = flatten_tree(&f.state, &TreeOptions::default());
        assert!(rows.iter().any(|r| matches!(r, NavRow::Forum { unread: 4, .. })));
        assert!(rows.iter().any(|r| matches!(r, NavRow::Channel { name, flags, .. } if name == "random" && flags.unread == 2)));
    }
}
