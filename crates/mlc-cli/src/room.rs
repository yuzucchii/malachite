//! Addressing projects, channels, forum posts and agents from the command line.
//!
//! Accepted room forms:
//! * `project/#channel` (or `project/channel`) — a text channel
//! * `project/forum/<post title or id>` — a post in a forum (titles may contain `/`)
//! * `ch_<id>`, `th_<id>`, `<channel-id>/<thread-id>`, or a bare id
//! * `@agent-name` / `ag_<id>` — the room an agent lives in
//!
//! Names match exactly first, then case-insensitively, then by unique
//! case-insensitive prefix.

use anyhow::{Result, anyhow, bail};
use mlc_protocol::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoomAddr {
    /// `category/channel[/thread]` by names (or ids in any position).
    Path {
        category: String,
        channel: String,
        thread: Option<String>,
    },
    /// A bare id of unknown kind (channel, thread or agent).
    Id(String),
    Channel(ChannelId),
    Thread(ThreadId),
    ChannelThread(ChannelId, ThreadId),
    /// `@name`, `ag_<id>`.
    Agent(String),
}

const ROOM_HELP: &str = "use project/#channel, project/forum/<post>, @agent or an id";

/// Parse a room address (no daemon access).
pub fn parse_room(s: &str) -> Result<RoomAddr, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err(format!("empty room address ({ROOM_HELP})"));
    }
    if let Some(name) = s.strip_prefix('@') {
        if name.is_empty() {
            return Err("empty agent name after `@`".into());
        }
        return Ok(RoomAddr::Agent(name.to_string()));
    }
    if s.starts_with("ag_") && s.parse::<AgentId>().is_ok() {
        return Ok(RoomAddr::Agent(s.to_string()));
    }
    if !s.contains('/') {
        if s.starts_with("ch_") {
            return s
                .parse()
                .map(RoomAddr::Channel)
                .map_err(|_| format!("invalid channel id `{s}`"));
        }
        if s.starts_with("th_") {
            return s
                .parse()
                .map(RoomAddr::Thread)
                .map_err(|_| format!("invalid thread id `{s}`"));
        }
        if is_bare_ulid(s) {
            return Ok(RoomAddr::Id(s.to_string()));
        }
        return Err(format!("`{s}` is not a room ({ROOM_HELP})"));
    }
    let mut it = s.splitn(3, '/');
    let category = it.next().unwrap_or("").trim();
    let channel = it.next().unwrap_or("").trim();
    let thread = it.next().map(str::trim).filter(|t| !t.is_empty());
    // `<channel-id>/<thread-id>` is a pure id pair; anything else is a path.
    if thread.is_none()
        && is_id_like(category, "ch_")
        && is_id_like(channel, "th_")
        && let (Ok(c), Ok(t)) = (category.parse::<ChannelId>(), channel.parse::<ThreadId>())
    {
        return Ok(RoomAddr::ChannelThread(c, t));
    }
    let channel = channel.strip_prefix('#').unwrap_or(channel);
    if category.is_empty() {
        return Err(format!("missing project name in `{s}` ({ROOM_HELP})"));
    }
    if channel.is_empty() {
        return Err(format!("missing channel name in `{s}` ({ROOM_HELP})"));
    }
    Ok(RoomAddr::Path {
        category: category.to_string(),
        channel: channel.to_string(),
        thread: thread.map(str::to_string),
    })
}

fn is_bare_ulid(s: &str) -> bool {
    s.len() == 26 && s.parse::<ChannelId>().is_ok()
}

fn is_id_like(s: &str, prefix: &str) -> bool {
    is_bare_ulid(s) || (s.starts_with(prefix) && is_bare_ulid(&s[prefix.len()..]))
}

/// Strip a known id prefix (`cat_`, `ch_`…) and upper-case, for id comparison.
fn norm_id(query: &str, prefix: &str) -> String {
    let q = query
        .strip_prefix(prefix)
        .and_then(|q| q.strip_prefix('_'))
        .unwrap_or(query);
    q.to_ascii_uppercase()
}

/// Generic name/id matcher used for categories, channels, threads and agents.
pub fn pick<'a, T>(
    items: &'a [T],
    query: &str,
    what: &str,
    id_prefix: &str,
    id_of: impl Fn(&T) -> String,
    name_of: impl Fn(&T) -> String,
) -> Result<&'a T> {
    let q = query.trim();
    let qid = norm_id(q, id_prefix);
    if let Some(x) = items.iter().find(|x| id_of(x) == qid) {
        return Ok(x);
    }
    let exact: Vec<&T> = items.iter().filter(|x| name_of(x) == q).collect();
    if exact.len() == 1 {
        return Ok(exact[0]);
    }
    let lower = q.to_lowercase();
    let ci: Vec<&T> = items
        .iter()
        .filter(|x| name_of(x).to_lowercase() == lower)
        .collect();
    if ci.len() == 1 {
        return Ok(ci[0]);
    }
    let candidates = if !exact.is_empty() {
        exact
    } else if !ci.is_empty() {
        ci
    } else {
        let pre: Vec<&T> = items
            .iter()
            .filter(|x| name_of(x).to_lowercase().starts_with(&lower))
            .collect();
        if pre.len() == 1 {
            return Ok(pre[0]);
        }
        pre
    };
    if candidates.is_empty() {
        let names: Vec<String> = items.iter().take(12).map(&name_of).collect();
        if names.is_empty() {
            bail!("no {what} named `{q}` (there are none)");
        }
        bail!("no {what} named `{q}` (have: {})", names.join(", "));
    }
    let list: Vec<String> = candidates
        .iter()
        .take(8)
        .map(|x| format!("{} ({}_{})", name_of(x), id_prefix, id_of(x)))
        .collect();
    bail!(
        "`{q}` matches several {what}s: {} — use an id",
        list.join(", ")
    )
}

// ───────────────────────────── resolution ─────────────────────────────

/// What resolution needs from the daemon. Implemented for `mlc_client::Client`
/// and by in-memory fakes in tests.
#[allow(async_fn_in_trait)]
pub trait Directory {
    async fn categories(&self) -> Result<Vec<Category>>;
    async fn channels(&self, category: CategoryId) -> Result<Vec<Channel>>;
    async fn threads(&self, forum: ChannelId) -> Result<Vec<ForumThread>>;
    async fn agents(&self, category: Option<CategoryId>) -> Result<Vec<AgentInfo>>;
}

impl Directory for mlc_client::Client {
    async fn categories(&self) -> Result<Vec<Category>> {
        match self.call(Request::ListCategories).await? {
            Response::Categories(v) => Ok(v),
            other => Err(unexpected(&other)),
        }
    }
    async fn channels(&self, category: CategoryId) -> Result<Vec<Channel>> {
        match self.call(Request::ListChannels { category }).await? {
            Response::Channels(v) => Ok(v),
            other => Err(unexpected(&other)),
        }
    }
    async fn threads(&self, forum: ChannelId) -> Result<Vec<ForumThread>> {
        match self.call(Request::ListThreads { forum }).await? {
            Response::Threads(v) => Ok(v),
            other => Err(unexpected(&other)),
        }
    }
    async fn agents(&self, category: Option<CategoryId>) -> Result<Vec<AgentInfo>> {
        match self.call(Request::ListAgents { category }).await? {
            Response::Agents(v) => Ok(v),
            other => Err(unexpected(&other)),
        }
    }
}

pub fn unexpected(r: &Response) -> anyhow::Error {
    anyhow!(
        "unexpected response from mlcd: {}",
        crate::format::response_kind(r)
    )
}

/// A fully resolved room.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedRoom {
    pub category: Category,
    pub channel: Channel,
    pub thread: Option<ForumThread>,
}

impl ResolvedRoom {
    pub fn room(&self) -> Room {
        Room {
            channel: self.channel.id,
            thread: self.thread.as_ref().map(|t| t.id),
        }
    }
    pub fn label(&self) -> String {
        room_label(&self.category, &self.channel, self.thread.as_ref())
    }
}

/// `project/#channel` or `project/forum/title`.
pub fn room_label(cat: &Category, ch: &Channel, th: Option<&ForumThread>) -> String {
    match th {
        Some(t) => format!("{}/{}/{}", cat.name, ch.name, t.title),
        None if ch.kind == ChannelKind::Forum => format!("{}/{}", cat.name, ch.name),
        None => format!("{}/#{}", cat.name, ch.name),
    }
}

pub fn find_category<'a>(cats: &'a [Category], q: &str) -> Result<&'a Category> {
    pick(
        cats,
        q,
        "project",
        "cat",
        |c| c.id.to_string(),
        |c| c.name.clone(),
    )
}

pub fn find_channel<'a>(chans: &'a [Channel], q: &str) -> Result<&'a Channel> {
    let q = q.trim();
    let q = q.strip_prefix('#').unwrap_or(q);
    pick(
        chans,
        q,
        "channel",
        "ch",
        |c| c.id.to_string(),
        |c| c.name.clone(),
    )
}

pub fn find_thread<'a>(threads: &'a [ForumThread], q: &str) -> Result<&'a ForumThread> {
    pick(
        threads,
        q,
        "post",
        "th",
        |t| t.id.to_string(),
        |t| t.title.clone(),
    )
}

pub async fn resolve_category<D: Directory>(d: &D, q: &str) -> Result<Category> {
    let cats = d.categories().await?;
    Ok(find_category(&cats, q)?.clone())
}

/// Resolve a channel address: `project/#channel`, `ch_<id>`, or a bare channel id.
pub async fn resolve_channel<D: Directory>(d: &D, q: &str) -> Result<(Category, Channel)> {
    match parse_room(q).map_err(|e| anyhow!(e))? {
        RoomAddr::Path {
            category,
            channel,
            thread: None,
        } => {
            let cat = resolve_category(d, &category).await?;
            let chans = d.channels(cat.id).await?;
            let ch = find_channel(&chans, &channel)?.clone();
            Ok((cat, ch))
        }
        RoomAddr::Channel(id) => locate_channel(d, id).await,
        RoomAddr::Id(s) => {
            locate_channel(d, s.parse().map_err(|_| anyhow!("invalid id `{s}`"))?).await
        }
        _ => bail!("`{q}` is not a channel (use project/#channel or a channel id)"),
    }
}

/// Resolve a channel name within a known category, or a full channel address.
pub async fn resolve_channel_in<D: Directory>(d: &D, cat: &Category, q: &str) -> Result<Channel> {
    if q.contains('/') || q.starts_with("ch_") || is_bare_ulid(q) {
        let (c, ch) = resolve_channel(d, q).await?;
        if c.id != cat.id {
            bail!(
                "channel `{q}` belongs to project {}, not {}",
                c.name,
                cat.name
            );
        }
        return Ok(ch);
    }
    let chans = d.channels(cat.id).await?;
    Ok(find_channel(&chans, q)?.clone())
}

async fn locate_channel<D: Directory>(d: &D, id: ChannelId) -> Result<(Category, Channel)> {
    for cat in d.categories().await? {
        if let Some(ch) = d.channels(cat.id).await?.into_iter().find(|c| c.id == id) {
            return Ok((cat, ch));
        }
    }
    bail!("channel {id} not found")
}

async fn locate_thread<D: Directory>(d: &D, id: ThreadId) -> Result<Option<ResolvedRoom>> {
    for cat in d.categories().await? {
        for ch in d.channels(cat.id).await? {
            if ch.kind != ChannelKind::Forum {
                continue;
            }
            if let Some(t) = d.threads(ch.id).await?.into_iter().find(|t| t.id == id) {
                return Ok(Some(ResolvedRoom {
                    category: cat,
                    channel: ch,
                    thread: Some(t),
                }));
            }
        }
    }
    Ok(None)
}

/// Resolve a [`Room`] (ids) to names.
pub async fn locate_room<D: Directory>(d: &D, room: Room) -> Result<ResolvedRoom> {
    let (category, channel) = locate_channel(d, room.channel).await?;
    let thread = match room.thread {
        Some(tid) => Some(
            d.threads(channel.id)
                .await?
                .into_iter()
                .find(|t| t.id == tid)
                .ok_or_else(|| anyhow!("post {tid} not found"))?,
        ),
        None => None,
    };
    Ok(ResolvedRoom {
        category,
        channel,
        thread,
    })
}

/// Resolve an agent by `@name`, name, `ag_<id>` or bare id.
pub async fn resolve_agent<D: Directory>(d: &D, q: &str) -> Result<AgentInfo> {
    let q = q.trim();
    let q = q.strip_prefix('@').unwrap_or(q);
    let agents = d.agents(None).await?;
    // Prefer live agents when several share a name.
    let live: Vec<AgentInfo> = agents
        .iter()
        .filter(|a| a.state != AgentState::Stopped)
        .cloned()
        .collect();
    let by = |list: &[AgentInfo]| {
        pick(
            list,
            q,
            "agent",
            "ag",
            |a| a.id.to_string(),
            |a| a.spec.name.clone(),
        )
        .cloned()
    };
    match by(&agents) {
        Ok(a) => Ok(a),
        Err(e) => by(&live).map_err(|_| e),
    }
}

/// Resolve any room address.
pub async fn resolve_room<D: Directory>(d: &D, q: &str) -> Result<ResolvedRoom> {
    match parse_room(q).map_err(|e| anyhow!(e))? {
        RoomAddr::Path {
            category,
            channel,
            thread,
        } => {
            let cat = resolve_category(d, &category).await?;
            let chans = d.channels(cat.id).await?;
            let ch = find_channel(&chans, &channel)?.clone();
            match (ch.kind, thread) {
                (ChannelKind::Text, None) => Ok(ResolvedRoom {
                    category: cat,
                    channel: ch,
                    thread: None,
                }),
                (ChannelKind::Text, Some(_)) => {
                    bail!(
                        "#{} is a text channel and has no posts; use {}/#{}",
                        ch.name,
                        cat.name,
                        ch.name
                    )
                }
                (ChannelKind::Forum, None) => {
                    let threads = d.threads(ch.id).await?;
                    let titles: Vec<String> =
                        threads.iter().take(5).map(|t| t.title.clone()).collect();
                    if titles.is_empty() {
                        bail!(
                            "{}/{} is a forum with no posts yet (create one with `mlc thread new`)",
                            cat.name,
                            ch.name
                        )
                    }
                    bail!(
                        "{}/{} is a forum; pick a post: {}/{}/<post> (e.g. {})",
                        cat.name,
                        ch.name,
                        cat.name,
                        ch.name,
                        titles.join(", ")
                    )
                }
                (ChannelKind::Forum, Some(t)) => {
                    let threads = d.threads(ch.id).await?;
                    let th = find_thread(&threads, &t)?.clone();
                    Ok(ResolvedRoom {
                        category: cat,
                        channel: ch,
                        thread: Some(th),
                    })
                }
            }
        }
        RoomAddr::Channel(id) => text_only(locate_channel(d, id).await?),
        RoomAddr::Thread(id) => locate_thread(d, id)
            .await?
            .ok_or_else(|| anyhow!("post {id} not found")),
        RoomAddr::ChannelThread(c, t) => locate_room(d, Room::thread(c, t)).await,
        RoomAddr::Agent(q) => {
            let a = resolve_agent(d, &q).await?;
            locate_room(d, a.room).await
        }
        RoomAddr::Id(s) => {
            if let Ok(id) = s.parse::<ChannelId>()
                && let Ok(found) = locate_channel(d, id).await
            {
                return text_only(found);
            }
            if let Ok(id) = s.parse::<ThreadId>()
                && let Some(r) = locate_thread(d, id).await?
            {
                return Ok(r);
            }
            if let Ok(id) = s.parse::<AgentId>()
                && let Some(a) = d.agents(None).await?.into_iter().find(|a| a.id == id)
            {
                return locate_room(d, a.room).await;
            }
            bail!("no channel, post or agent with id {s}")
        }
    }
}

fn text_only((category, channel): (Category, Channel)) -> Result<ResolvedRoom> {
    if channel.kind == ChannelKind::Forum {
        bail!(
            "{}/{} is a forum; address one of its posts ({}/{}/<post>)",
            category.name,
            channel.name,
            category.name,
            channel.name
        );
    }
    Ok(ResolvedRoom {
        category,
        channel,
        thread: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn parse_paths() {
        assert_eq!(
            parse_room("demo/#general").unwrap(),
            RoomAddr::Path {
                category: "demo".into(),
                channel: "general".into(),
                thread: None
            }
        );
        assert_eq!(
            parse_room("demo/general").unwrap(),
            RoomAddr::Path {
                category: "demo".into(),
                channel: "general".into(),
                thread: None
            }
        );
        assert_eq!(
            parse_room("demo/tasks/fix a/b bug").unwrap(),
            RoomAddr::Path {
                category: "demo".into(),
                channel: "tasks".into(),
                thread: Some("fix a/b bug".into())
            }
        );
        assert_eq!(
            parse_room(" demo/#tasks/ ").unwrap(),
            RoomAddr::Path {
                category: "demo".into(),
                channel: "tasks".into(),
                thread: None
            }
        );
        assert!(parse_room("demo").is_err());
        assert!(parse_room("/#x").is_err());
        assert!(parse_room("demo/").is_err());
        assert!(parse_room("demo/#").is_err());
        assert!(parse_room("").is_err());
        assert!(parse_room("@").is_err());
    }

    #[test]
    fn parse_ids() {
        let ch = ChannelId::new();
        let th = ThreadId::new();
        let ag = AgentId::new();
        assert_eq!(
            parse_room(&format!("ch_{ch}")).unwrap(),
            RoomAddr::Channel(ch)
        );
        assert_eq!(
            parse_room(&format!("th_{th}")).unwrap(),
            RoomAddr::Thread(th)
        );
        assert_eq!(
            parse_room(&ch.to_string()).unwrap(),
            RoomAddr::Id(ch.to_string())
        );
        assert_eq!(
            parse_room(&format!("{ch}/{th}")).unwrap(),
            RoomAddr::ChannelThread(ch, th)
        );
        assert_eq!(
            parse_room(&format!("ch_{ch}/th_{th}")).unwrap(),
            RoomAddr::ChannelThread(ch, th)
        );
        assert_eq!(
            parse_room(&format!("ag_{ag}")).unwrap(),
            RoomAddr::Agent(format!("ag_{ag}"))
        );
        assert_eq!(
            parse_room("@coder").unwrap(),
            RoomAddr::Agent("coder".into())
        );
        assert!(parse_room("ch_nope").is_err());
        // a project literally called like a channel id prefix is still a path when it has a name part
        assert!(matches!(
            parse_room(&format!("{ch}/general")).unwrap(),
            RoomAddr::Path { .. }
        ));
    }

    // ── in-memory directory ──

    struct Fake {
        cats: Vec<Category>,
        chans: Vec<Channel>,
        threads: Vec<ForumThread>,
        agents: Vec<AgentInfo>,
    }

    impl Directory for Fake {
        async fn categories(&self) -> Result<Vec<Category>> {
            Ok(self.cats.clone())
        }
        async fn channels(&self, category: CategoryId) -> Result<Vec<Channel>> {
            Ok(self
                .chans
                .iter()
                .filter(|c| c.category == category)
                .cloned()
                .collect())
        }
        async fn threads(&self, forum: ChannelId) -> Result<Vec<ForumThread>> {
            Ok(self
                .threads
                .iter()
                .filter(|t| t.channel == forum)
                .cloned()
                .collect())
        }
        async fn agents(&self, category: Option<CategoryId>) -> Result<Vec<AgentInfo>> {
            Ok(self
                .agents
                .iter()
                .filter(|a| category.is_none_or(|c| a.category == c))
                .cloned()
                .collect())
        }
    }

    fn cat(name: &str) -> Category {
        Category {
            id: CategoryId::new(),
            name: name.into(),
            root: PathBuf::from("/tmp"),
            position: 0,
            created_ms: 0,
        }
    }
    fn chan(cat: &Category, name: &str, kind: ChannelKind) -> Channel {
        Channel {
            id: ChannelId::new(),
            category: cat.id,
            name: name.into(),
            kind,
            topic: None,
            position: 0,
            created_ms: 0,
            icon: None,
            icon_color: None,
        }
    }
    fn thread(ch: &Channel, title: &str) -> ForumThread {
        ForumThread {
            id: ThreadId::new(),
            channel: ch.id,
            category: ch.category,
            title: title.into(),
            tags: vec![],
            created_ms: 0,
            updated_ms: 0,
        }
    }
    fn agent(cat: &Category, room: Room, name: &str, state: AgentState) -> AgentInfo {
        AgentInfo {
            id: AgentId::new(),
            category: cat.id,
            room,
            spec: AgentSpec {
                name: name.into(),
                provider: ProviderId::Custom("mock".into()),
                model: "echo".into(),
                system_prompt: None,
                permission_mode: PermissionMode::WorkspaceWrite,
                reasoning_effort: None,
                tuning: Default::default(),
            },
            state,
            branch: "agent/x".into(),
            workdir: PathBuf::from("/tmp/w"),
            input_tokens: 0,
            output_tokens: 0,
            created_ms: 0,
            meta: Default::default(),
        }
    }

    fn fixture() -> Fake {
        let demo = cat("demo");
        let other = cat("Other");
        let general = chan(&demo, "general", ChannelKind::Text);
        let gen2 = chan(&demo, "general-2", ChannelKind::Text);
        let tasks = chan(&demo, "tasks", ChannelKind::Forum);
        let og = chan(&other, "general", ChannelKind::Text);
        let t1 = thread(&tasks, "fix flaky test");
        let t2 = thread(&tasks, "port parser");
        let a1 = agent(&demo, Room::channel(general.id), "coder", AgentState::Idle);
        let a2 = agent(
            &demo,
            Room::thread(tasks.id, t2.id),
            "porter",
            AgentState::Idle,
        );
        let a3 = agent(&other, Room::channel(og.id), "coder", AgentState::Stopped);
        Fake {
            cats: vec![demo, other],
            chans: vec![general, gen2, tasks, og],
            threads: vec![t1, t2],
            agents: vec![a1, a2, a3],
        }
    }

    fn block<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[test]
    fn resolve_names() {
        let d = fixture();
        block(async {
            let r = resolve_room(&d, "demo/#general").await.unwrap();
            assert_eq!(r.label(), "demo/#general");
            assert_eq!(r.room(), Room::channel(d.chans[0].id));

            // case-insensitive project, prefix thread title
            let r = resolve_room(&d, "DEMO/tasks/fix").await.unwrap();
            assert_eq!(r.label(), "demo/tasks/fix flaky test");
            assert_eq!(r.room(), Room::thread(d.chans[2].id, d.threads[0].id));

            // ambiguous prefix "general" vs "general-2": exact wins
            let r = resolve_room(&d, "demo/gen").await;
            assert!(r.unwrap_err().to_string().contains("matches several"));

            let e = resolve_room(&d, "demo/#tasks")
                .await
                .unwrap_err()
                .to_string();
            assert!(e.contains("is a forum"), "{e}");
            let e = resolve_room(&d, "demo/#general/x")
                .await
                .unwrap_err()
                .to_string();
            assert!(e.contains("text channel"), "{e}");
            let e = resolve_room(&d, "nope/#general")
                .await
                .unwrap_err()
                .to_string();
            assert!(e.contains("no project named `nope`"), "{e}");

            // other project, same channel name
            let r = resolve_room(&d, "other/#general").await.unwrap();
            assert_eq!(r.category.name, "Other");
        });
    }

    #[test]
    fn resolve_ids_and_agents() {
        let d = fixture();
        block(async {
            let th = d.threads[1].id;
            let r = resolve_room(&d, &format!("th_{th}")).await.unwrap();
            assert_eq!(r.label(), "demo/tasks/port parser");
            let r = resolve_room(&d, &th.to_string()).await.unwrap();
            assert_eq!(r.thread.unwrap().id, th);
            let ch = d.chans[3].id;
            let r = resolve_room(&d, &format!("ch_{ch}")).await.unwrap();
            assert_eq!(r.label(), "Other/#general");
            let r = resolve_room(&d, &format!("{}/{}", d.chans[2].id, th))
                .await
                .unwrap();
            assert_eq!(r.label(), "demo/tasks/port parser");
            // thread title by id inside a path
            let r = resolve_room(&d, &format!("demo/tasks/th_{th}"))
                .await
                .unwrap();
            assert_eq!(r.thread.unwrap().title, "port parser");

            // agents: "coder" exists twice but only one is live
            let r = resolve_room(&d, "@coder").await.unwrap();
            assert_eq!(r.label(), "demo/#general");
            let r = resolve_room(&d, "@porter").await.unwrap();
            assert_eq!(r.label(), "demo/tasks/port parser");
            let a = resolve_agent(&d, &format!("ag_{}", d.agents[2].id))
                .await
                .unwrap();
            assert_eq!(a.id, d.agents[2].id);
            let r = resolve_room(&d, &d.agents[1].id.to_string()).await.unwrap();
            assert_eq!(r.label(), "demo/tasks/port parser");

            let (c, ch) = resolve_channel(&d, "demo/#tasks").await.unwrap();
            assert_eq!((c.name.as_str(), ch.kind), ("demo", ChannelKind::Forum));
            let ch = resolve_channel_in(&d, &d.cats[0], "#tasks").await.unwrap();
            assert_eq!(ch.id, d.chans[2].id);
            assert!(
                resolve_channel_in(&d, &d.cats[0], "Other/#general")
                    .await
                    .is_err()
            );
        });
    }
}
