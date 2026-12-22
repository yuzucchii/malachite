//! Flatten the store's category → channel → thread hierarchy into the rows the
//! sidebar renders (pure, unit tested).

use crate::status::AgentActivity;
use mlc_protocol::*;
use mlc_ui_state::StoreState;
use std::collections::{HashMap, HashSet};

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
    /// Local order per parent. Moving a row never changes its project or forum.
    pub order: HashMap<String, Vec<String>>,
}

impl Default for TreeOptions {
    fn default() -> Self {
        Self {
            collapsed_categories: HashSet::new(),
            collapsed_forums: HashSet::new(),
            expanded_forums: HashSet::new(),
            thread_limit: DEFAULT_THREAD_LIMIT,
            order: HashMap::new(),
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
            // An agent on hold waits (for a limit's reset, the owner or a raised cap): never idle, failed or stopped.
            activity: AgentActivity::of_agent(a),
            state_label: if mlc_protocol::is_pragma(a.spec.reasoning_effort.as_deref()) {
                format!("{} · Pragma", crate::status::agent_label_short(a))
            } else {
                crate::status::agent_label_short(a)
            },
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
    Category {
        id: CategoryId,
        name: String,
        collapsed: bool,
        attention: bool,
        live_agents: usize,
    },
    Channel {
        id: ChannelId,
        category: CategoryId,
        name: String,
        /// The icon shown instead of `#` and its color, as names (`None` = the defaults).
        icon: Option<String>,
        icon_color: Option<String>,
        flags: RoomFlags,
    },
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
    Thread {
        id: ThreadId,
        forum: ChannelId,
        category: CategoryId,
        title: String,
        updated_ms: Millis,
        flags: RoomFlags,
    },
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

    pub(crate) fn group(&self) -> Option<String> {
        match self {
            Self::Category { .. } => Some("projects".into()),
            Self::Channel { category, .. } | Self::Forum { category, .. } => Some(format!("cat-{category}")),
            Self::Thread { forum, .. } => Some(format!("forum-{forum}")),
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

impl TreeOptions {
    /// Apply the group's saved order to `items` (given in their natural order).
    /// Items the saved order doesn't know keep their natural order among
    /// themselves: new posts lead (they arrive in activity order, so a new or
    /// unseen post is on top, as without a saved order), new projects and
    /// channels follow the saved ones (they arrive in store order).
    pub(crate) fn sort<T>(&self, group: &str, items: &mut [T], key: impl Fn(&T) -> String) {
        if let Some(order) = self.order.get(group) {
            let ranks: HashMap<_, _> = order.iter().enumerate().map(|(i, k)| (k, i)).collect();
            let unknown = if group.starts_with("forum-") { None } else { Some(usize::MAX) };
            // Stable: `None` (a new post) sorts first, `Some(usize::MAX)` last.
            items.sort_by_cached_key(|item| ranks.get(&key(item)).copied().map(Some).unwrap_or(unknown));
        }
    }

    /// Drop saved order the store proves stale: groups whose project or forum
    /// is gone, and keys that are no longer among their group's children. Only
    /// lists the store has loaded count, so a sidebar saved before the store
    /// lists anything (or before a forum's posts load) keeps its order.
    /// With no projects at all nothing is dropped: the store can't tell "none
    /// yet" from "none".
    pub(crate) fn prune_order(&mut self, state: &StoreState) {
        if state.categories.is_empty() {
            return;
        }
        let all_channels_loaded = state.categories.iter().all(|c| state.channels.contains_key(&c.id));
        self.order.retain(|group, keys| {
            let children: HashSet<String> = if group == "projects" {
                state.categories.iter().map(|cat| format!("cat-{}", cat.id)).collect()
            } else if let Some(id) = group.strip_prefix("cat-").and_then(|s| s.parse::<CategoryId>().ok()) {
                if state.category(id).is_none() {
                    return false;
                }
                if !state.channels.contains_key(&id) {
                    return true;
                }
                state.channels_of(id).iter().map(channel_key).collect()
            } else if let Some(id) = group.strip_prefix("forum-").and_then(|s| s.parse::<ChannelId>().ok()) {
                if state.channel(id).is_none() {
                    return !all_channels_loaded;
                }
                if !state.threads.contains_key(&id) {
                    return true;
                }
                state.threads_of(id).iter().map(|t| format!("th-{}", t.id)).collect()
            } else {
                // Not a group this build writes: leave it alone.
                return true;
            };
            keys.retain(|k| children.contains(k));
            !keys.is_empty()
        });
    }

    pub(crate) fn reposition(&mut self, state: &StoreState, group: &str, source: &str, target: &str) -> bool {
        if source == target {
            return false;
        }
        // Rank only siblings, including hidden threads, without rebuilding the entire tree.
        let mut keys: Vec<_> = if group == "projects" {
            state.categories.iter().map(|cat| format!("cat-{}", cat.id)).collect()
        } else if let Some(id) = group.strip_prefix("cat-").and_then(|s| s.parse().ok()) {
            state.channels_of(id).iter().map(channel_key).collect()
        } else if let Some(id) = group.strip_prefix("forum-").and_then(|s| s.parse().ok()) {
            sorted_threads(state, id).iter().map(|t| format!("th-{}", t.id)).collect()
        } else {
            return false;
        };
        self.sort(group, &mut keys, String::clone);
        let Some(from) = keys.iter().position(|k| k == source) else {
            return false;
        };
        let Some(to) = keys.iter().position(|k| k == target) else {
            return false;
        };
        let key = keys.remove(from);
        keys.insert(to, key);
        self.order.insert(group.to_owned(), keys);
        true
    }
}

fn channel_key(ch: &Channel) -> String {
    match ch.kind {
        ChannelKind::Text => format!("ch-{}", ch.id),
        ChannelKind::Forum => format!("forum-{}", ch.id),
    }
}

/// Use local ordering when set. Otherwise use the default store order.
/// Channels keep their store order (position, created); forum threads are
/// sorted by recent activity and truncated to `thread_limit` unless expanded,
/// but the selected thread, threads needing attention and threads with unread
/// messages are always shown.
pub fn flatten_tree(state: &StoreState, opts: &TreeOptions) -> Vec<NavRow> {
    let mut projects = state.categories.iter().collect::<Vec<_>>();
    opts.sort("projects", &mut projects, |cat| format!("cat-{}", cat.id));
    flatten_projects(state, opts, &projects)
}

/// Expand only the visible project page. Presence counts do not need sorted lists
/// of agents or room histories for each project.
pub(crate) fn flatten_projects(state: &StoreState, opts: &TreeOptions, projects: &[&Category]) -> Vec<NavRow> {
    let mut rows = Vec::new();
    let mut counts = HashMap::<CategoryId, usize>::new();
    for agent in state.agents.values().filter(|a| AgentActivity::of(&a.state).is_live()) {
        *counts.entry(agent.category).or_default() += 1;
    }
    let pending: HashSet<_> = state.permissions.values().map(|p| p.category).collect();
    for cat in projects {
        let collapsed = opts.collapsed_categories.contains(&cat.id);
        let attention = pending.contains(&cat.id);
        let live_agents = counts.get(&cat.id).copied().unwrap_or_default();
        rows.push(NavRow::Category {
            id: cat.id,
            name: cat.name.clone(),
            collapsed,
            attention,
            live_agents,
        });
        let channels = state.channels_of(cat.id);
        if collapsed {
            // Keep the selected room reachable even when its category is folded.
            if let Some(sel) = state.selected_room
                && let Some(ch) = channels.iter().find(|c| c.id == sel.channel)
            {
                push_selected_only(state, ch, sel, &mut rows);
            }
            continue;
        }
        if channels.is_empty() {
            rows.push(NavRow::EmptyCategory { category: cat.id });
            continue;
        }
        let mut channels = channels.iter().collect::<Vec<_>>();
        opts.sort(&format!("cat-{}", cat.id), &mut channels, |ch| channel_key(ch));
        for ch in channels {
            match ch.kind {
                ChannelKind::Text => rows.push(NavRow::Channel {
                    id: ch.id,
                    category: cat.id,
                    name: ch.name.clone(),
                    icon: ch.icon.clone(),
                    icon_color: ch.icon_color.clone(),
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
    let mut threads = sorted_threads(state, ch.id);
    opts.sort(&format!("forum-{}", ch.id), &mut threads, |t| format!("th-{}", t.id));
    if collapsed {
        if let Some(sel) = state.selected_room.filter(|r| r.channel == ch.id)
            && let Some(t) = sel.thread.and_then(|tid| threads.iter().find(|t| t.id == tid))
        {
            rows.push(thread_row(state, ch, t));
        }
        return;
    }
    let limit = if opts.expanded_forums.contains(&ch.id) {
        usize::MAX
    } else {
        opts.thread_limit
    };
    let mut hidden = 0;
    for (i, t) in threads.iter().enumerate() {
        let room = Room::thread(ch.id, t.id);
        // Never hide what needs the person behind "Show N more".
        let pinned = state.selected_room == Some(room)
            || state.room_needs_attention(room)
            || state.unread.get(&room).is_some_and(|n| *n > 0);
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
            icon: ch.icon.clone(),
            icon_color: ch.icon_color.clone(),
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
            icon: None,
            icon_color: None,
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
                tuning: Default::default(),
            },
            state: AgentState::Thinking,
            branch: "agent/atlas".into(),
            workdir: PathBuf::from("/tmp/w"),
            input_tokens: 0,
            output_tokens: 0,
            created_ms: 5,
            meta: Default::default(),
        };
        s.set_agents(None, vec![agent.clone()]);
        Fixture {
            state: s,
            cat_a: a.id,
            cat_b: b.id,
            general: general.id,
            random: random.id,
            forum: forum.id,
            threads,
            agent: agent.id,
        }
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
    fn manual_order_keeps_children_and_rejects_other_parents() {
        let f = fixture();
        let mut opts = TreeOptions::default();
        let cat = format!("cat-{}", f.cat_a);
        let forum = format!("forum-{}", f.forum);
        let random = format!("ch-{}", f.random);
        assert!(opts.reposition(&f.state, &cat, &random, &forum));
        assert!(!opts.reposition(&f.state, &cat, &random, &format!("th-{}", f.threads[0])));
        assert!(opts.reposition(
            &f.state,
            &forum,
            &format!("th-{}", f.threads[7]),
            &format!("th-{}", f.threads[6])
        ));
        assert_eq!(
            &keys(&flatten_tree(&f.state, &opts))[..6],
            &["C:alpha", "#general", "#random", "F:tasks", "T:task 6", "T:task 7"]
        );
        assert_eq!(opts.order[&forum].len(), 8);
        assert!(opts.reposition(&f.state, "projects", &format!("cat-{}", f.cat_b), &cat));
        assert_eq!(&keys(&flatten_tree(&f.state, &opts))[..3], &["C:beta", "empty", "C:alpha"]);
    }

    /// A text channel's chosen icon and color reach its row, also when its project is folded and
    /// only the selected channel is kept in view; rows of unchosen channels carry the defaults.
    #[test]
    fn channel_rows_carry_the_chosen_icon_and_color() {
        let mut f = fixture();
        let mut general = f.state.channel(f.general).unwrap().clone();
        general.icon = Some("rocket-launch".into());
        general.icon_color = Some("teal".into());
        f.state.upsert_channel(general);
        let look = |rows: &[NavRow], id: ChannelId| {
            rows.iter().find_map(|r| match r {
                NavRow::Channel { id: row, icon, icon_color, .. } if *row == id => Some((icon.clone(), icon_color.clone())),
                _ => None,
            })
        };
        let rows = flatten_tree(&f.state, &TreeOptions::default());
        assert_eq!(look(&rows, f.general), Some((Some("rocket-launch".into()), Some("teal".into()))));
        assert_eq!(look(&rows, f.random), Some((None, None)), "an unchosen channel keeps the defaults");
        // A forum row has no icon of its own to change.
        assert!(rows.iter().any(|r| matches!(r, NavRow::Forum { id, .. } if *id == f.forum)));

        f.state.select_room(Some(Room::channel(f.general)));
        let mut opts = TreeOptions::default();
        opts.collapsed_categories.insert(f.cat_a);
        let rows = flatten_tree(&f.state, &opts);
        assert_eq!(look(&rows, f.general), Some((Some("rocket-launch".into()), Some("teal".into()))), "the kept row looks the same");
        assert_eq!(look(&rows, f.random), None, "the folded project hides its other channels");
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
            NavRow::Category {
                live_agents, attention, ..
            } => {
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
    fn a_held_agent_shows_waiting_in_its_row() {
        let mut f = fixture();
        let mut atlas = f.state.agents[&f.agent].clone();
        atlas.state = AgentState::Idle;
        atlas.meta.hold = Some(mlc_protocol::usage::UsageHold::new(
            ProviderId::ClaudeCode,
            mlc_protocol::usage::SUBSCRIPTION,
            mlc_protocol::usage::HoldReason::LimitReached,
            1,
        ));
        f.state.upsert_agent(atlas.clone());
        let rows = flatten_tree(&f.state, &TreeOptions::default());
        let brief = |rows: &[NavRow]| match &rows[1] {
            NavRow::Channel { flags, .. } => flags.agent.clone().unwrap(),
            other => panic!("{other:?}"),
        };
        let a = brief(&rows);
        assert_eq!((a.activity, a.state_label.as_str()), (AgentActivity::Waiting, "waiting"), "not idle: it waits for its limit");
        // A failed one on hold waits too; at its cap it says so.
        atlas.state = AgentState::Failed { error: "x".into() };
        atlas.meta.hold.as_mut().unwrap().reason = mlc_protocol::usage::HoldReason::SpendCap;
        f.state.upsert_agent(atlas);
        let a = brief(&flatten_tree(&f.state, &TreeOptions::default()));
        assert_eq!((a.activity, a.state_label.as_str()), (AgentActivity::Waiting, "at its cap"));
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
        assert_eq!(
            keys(&rows),
            vec!["C:alpha", "#general", "F:tasks", "#random", "C:beta", "empty"]
        );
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
        let sel: Vec<_> = rows
            .iter()
            .filter(|r| matches!(r, NavRow::Thread { flags, .. } if flags.selected))
            .collect();
        assert_eq!(sel.len(), 1);
        assert!(rows.iter().any(|r| matches!(
            r,
            NavRow::Forum {
                contains_selection: true,
                ..
            }
        )));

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

    fn thread(f: &Fixture, title: &str, created_ms: Millis, updated_ms: Millis) -> ForumThread {
        ForumThread {
            id: ThreadId::new(),
            channel: f.forum,
            category: f.cat_a,
            title: title.into(),
            tags: vec![],
            created_ms,
            updated_ms,
        }
    }

    #[test]
    fn new_and_unread_posts_stay_visible_under_a_manual_order() {
        let mut f = fixture();
        let mut opts = TreeOptions::default();
        let forum = format!("forum-{}", f.forum);
        let th = |i: usize| format!("th-{}", f.threads[i]);
        // One drag saves all 8 posts: task 7 (newest) after task 6.
        assert!(opts.reposition(&f.state, &forum, &th(7), &th(6)));
        assert_eq!(opts.order[&forum].len(), 8);
        // A worker opens two posts later: they lead in activity order, ahead of
        // the saved order, instead of hiding behind "Show N more".
        let mut threads = f.state.threads_of(f.forum).to_vec();
        threads.push(thread(&f, "new a", 200, 5_000));
        threads.push(thread(&f, "new b", 201, 6_000));
        f.state.set_threads(f.forum, threads);
        let rows = keys(&flatten_tree(&f.state, &opts));
        assert_eq!(
            &rows[..10],
            &["C:alpha", "#general", "F:tasks", "T:new b", "T:new a", "T:task 6", "T:task 7", "T:task 5", "+5", "#random"]
        );
        // An old post with unread replies is shown wherever its rank puts it.
        f.state.unread.insert(Room::thread(f.forum, f.threads[0]), 2);
        let rows = keys(&flatten_tree(&f.state, &opts));
        assert_eq!(
            &rows[3..10],
            &["T:new b", "T:new a", "T:task 6", "T:task 7", "T:task 5", "T:task 0", "+4"]
        );
        // The next drag saves the new posts where they were shown.
        assert!(opts.reposition(&f.state, &forum, &th(5), &th(6)));
        let saved: Vec<_> = opts.order[&forum].iter().take(4).cloned().collect();
        let new_b = f.state.threads_of(f.forum).iter().find(|t| t.title == "new b").unwrap().id;
        assert_eq!(saved[0], format!("th-{new_b}"));
        assert_eq!(&saved[2..], &[th(5), th(6)]);
    }

    #[test]
    fn new_projects_and_channels_follow_the_manual_order() {
        let mut f = fixture();
        let mut opts = TreeOptions::default();
        let cat = format!("cat-{}", f.cat_a);
        assert!(opts.reposition(&f.state, &cat, &format!("ch-{}", f.random), &format!("ch-{}", f.general)));
        assert!(opts.reposition(&f.state, "projects", &format!("cat-{}", f.cat_b), &format!("cat-{}", f.cat_a)));
        // A new channel (position 0, so first in store order) and a new project
        // (position 0) still go after the saved ones.
        let mut channels = f.state.channels_of(f.cat_a).to_vec();
        let mut extra = channels[0].clone();
        extra.id = ChannelId::new();
        extra.name = "added".into();
        extra.kind = ChannelKind::Text;
        extra.position = 0;
        channels.push(extra);
        f.state.set_channels(f.cat_a, channels);
        let mut cats = f.state.categories.clone();
        let mut gamma = cats[0].clone();
        gamma.id = CategoryId::new();
        gamma.name = "gamma".into();
        gamma.position = 0;
        cats.push(gamma);
        f.state.set_categories(cats);
        let rows = keys(&flatten_tree(&f.state, &opts));
        let at = |name: &str| rows.iter().position(|r| r == name).unwrap();
        assert!(at("C:beta") < at("C:alpha") && at("C:alpha") < at("C:gamma"), "{rows:?}");
        assert!(at("#random") < at("#general") && at("#general") < at("F:tasks") && at("F:tasks") < at("#added"), "{rows:?}");
    }

    #[test]
    fn stale_order_is_pruned_only_from_loaded_lists() {
        let mut f = fixture();
        // Every project's channels are listed (beta has none).
        f.state.set_channels(f.cat_b, vec![]);
        let gone_cat = CategoryId::new();
        let gone_forum = ChannelId::new();
        let mut opts = TreeOptions::default();
        let projects = vec![format!("cat-{}", f.cat_b), format!("cat-{gone_cat}"), format!("cat-{}", f.cat_a)];
        let channels = vec![format!("ch-{}", f.random), format!("ch-{}", ChannelId::new()), format!("forum-{}", f.forum)];
        let mut posts: Vec<_> = f.threads.iter().rev().map(|t| format!("th-{t}")).collect();
        posts.insert(1, format!("th-{}", ThreadId::new()));
        opts.order.insert("projects".into(), projects.clone());
        opts.order.insert(format!("cat-{}", f.cat_a), channels.clone());
        opts.order.insert(format!("cat-{gone_cat}"), vec![format!("ch-{}", ChannelId::new())]);
        opts.order.insert(format!("forum-{}", f.forum), posts.clone());
        opts.order.insert(format!("forum-{gone_forum}"), vec![format!("th-{}", ThreadId::new())]);
        let saved = opts.clone();

        // Before the store lists any project nothing can be judged.
        let mut before = saved.clone();
        before.prune_order(&StoreState::new());
        assert_eq!(before, saved);

        // A forum whose posts haven't loaded keeps its saved posts, and a
        // forum the store doesn't list stays while some project's channels
        // haven't loaded (it may be there).
        let mut partial = f.state.clone();
        partial.threads.remove(&f.forum);
        partial.channels.remove(&f.cat_b);
        let mut pruned = saved.clone();
        pruned.prune_order(&partial);
        assert_eq!(pruned.order[&format!("forum-{}", f.forum)], posts);
        assert!(pruned.order.contains_key(&format!("forum-{gone_forum}")));
        assert!(!pruned.order.contains_key(&format!("cat-{gone_cat}")));

        // Everything loaded: deleted projects, channels, forums and posts go.
        let mut pruned = saved.clone();
        pruned.prune_order(&f.state);
        assert_eq!(pruned.order["projects"], [projects[0].clone(), projects[2].clone()]);
        assert_eq!(pruned.order[&format!("cat-{}", f.cat_a)], [channels[0].clone(), channels[2].clone()]);
        posts.remove(1);
        assert_eq!(pruned.order[&format!("forum-{}", f.forum)], posts);
        assert!(!pruned.order.contains_key(&format!("cat-{gone_cat}")));
        assert!(!pruned.order.contains_key(&format!("forum-{gone_forum}")));
        // The visible order is the same with or without the stale keys.
        assert_eq!(flatten_tree(&f.state, &pruned), flatten_tree(&f.state, &saved));

        // A group left with no keys is dropped.
        f.state.set_threads(f.forum, vec![]);
        pruned.prune_order(&f.state);
        assert!(!pruned.order.contains_key(&format!("forum-{}", f.forum)));
    }

    #[test]
    fn unread_marks() {
        let mut f = fixture();
        f.state.unread.insert(Room::thread(f.forum, f.threads[7]), 4);
        f.state.unread.insert(Room::channel(f.random), 2);
        let rows = flatten_tree(&f.state, &TreeOptions::default());
        assert!(rows.iter().any(|r| matches!(r, NavRow::Forum { unread: 4, .. })));
        assert!(
            rows.iter()
                .any(|r| matches!(r, NavRow::Channel { name, flags, .. } if name == "random" && flags.unread == 2))
        );
    }
}
