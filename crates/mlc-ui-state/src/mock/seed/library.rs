//! The showcase's library: 224 more projects (16 products × 14 components)
//! after the demo's two, each with `#general`, a focus channel and a forum,
//! an agent (and in some posts a reviewer) with linked commits, history and
//! index stats. The archive's data, on HEAD's mock:
//!
//! * no agent thread starts (workers are lazy);
//! * only as many library agents are online as the online cap leaves after
//!   the demo's (`agents.max_online`, default 8), each with its backend
//!   process; the others are offline (a message or mention reaches them only
//!   after `AgentOn`, which turns the least recently active one off).

use super::{Db, MIN, MockInner, agent_spec, backend_lease, push, text};
use mlc_protocol::lifecycle::DEFAULT_MAX_ONLINE;
use mlc_protocol::*;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;

// A product and the records its team works with.
const PRODUCTS: &[(&str, &str)] = &[
    ("transit", "bus arrivals"),
    ("orchard", "harvest reports"),
    ("observatory", "sky surveys"),
    ("bookshop", "book orders"),
    ("studio", "audio tracks"),
    ("courier", "parcel scans"),
    ("classroom", "lesson plans"),
    ("fieldnotes", "trail maps"),
    ("harbor", "vessel positions"),
    ("pantry", "recipe cards"),
    ("weather", "rainfall readings"),
    ("gallery", "exhibit labels"),
    ("tickets", "seat reservations"),
    ("workshop", "repair requests"),
    ("stadium", "match results"),
    ("newsroom", "draft articles"),
];

// Component, owner, discussion channel, regression, opt-in fix in the preview profile.
const COMPONENTS: &[(&str, &str, &str, &str, &str)] = &[
    (
        "api",
        "Mira",
        "contracts",
        "Page two repeats the last row",
        "exclusive_cursor",
    ),
    ("web", "Theo", "accessibility", "Tab skips the filter menu", "focus_filters"),
    (
        "mobile",
        "Nora",
        "offline",
        "Drafts disappear in airplane mode",
        "persist_drafts",
    ),
    (
        "search",
        "Finn",
        "ranking",
        "Exact matches rank below suggestions",
        "boost_exact",
    ),
    (
        "sync",
        "Juno",
        "replication",
        "Retries duplicate local edits",
        "deduplicate_writes",
    ),
    ("cli", "Pax", "terminal", "Piped output includes ANSI colors", "detect_tty"),
    (
        "analytics",
        "Luz",
        "dashboards",
        "Midnight rows land in the wrong week",
        "local_calendar",
    ),
    (
        "importer",
        "Cleo",
        "data-quality",
        "Quoted commas split a column",
        "quoted_fields",
    ),
    (
        "desktop",
        "Ren",
        "shortcuts",
        "Escape closes the whole window",
        "modal_shortcuts",
    ),
    (
        "exporter",
        "Sol",
        "reports",
        "Spreadsheet previews garble accents",
        "utf8_bom",
    ),
    (
        "gateway",
        "Rio",
        "traffic",
        "Clients retry at the same instant",
        "retry_jitter",
    ),
    ("worker", "Ivy", "queues", "A slow job blocks urgent work", "priority_queue"),
    (
        "sdk",
        "Kai",
        "compatibility",
        "Unknown fields break older clients",
        "allow_extra_fields",
    ),
    (
        "admin",
        "Uma",
        "permissions",
        "Viewers see disabled edit controls",
        "hide_unavailable_actions",
    ),
];

/// The icon and color a showcase discussion channel was given, so the sidebar of `malachite --mock`
/// shows chosen icons beside the default `#`.
fn showcase_look(channel: &str) -> Option<(&'static str, &'static str)> {
    Some(match channel {
        "contracts" => ("check-square", "blue"),
        "accessibility" => ("heart", "pink"),
        "offline" => ("cloud", "sky"),
        "ranking" => ("chart-bar", "orange"),
        "replication" => ("database", "teal"),
        "terminal" => ("terminal-window", "green"),
        "dashboards" => ("chart-bar", "purple"),
        "data-quality" => ("flask", "yellow"),
        "shortcuts" => ("lightning", "yellow"),
        "reports" => ("book-open", "red"),
        "traffic" => ("globe", "sky"),
        "queues" => ("package", "orange"),
        "compatibility" => ("puzzle-piece", "purple"),
        "permissions" => ("shield-check", "green"),
        _ => return None,
    })
}

pub(super) fn populate(inner: &Arc<MockInner>, db: &mut Db) {
    let now = now_ms();
    let count = PRODUCTS.len() * COMPONENTS.len();
    db.categories.reserve(count);
    db.channels.reserve(count * 3);
    db.threads.reserve(count * 3 + count / 4);
    db.agents.reserve(count + count / 4);
    db.messages.reserve(count * 5 + count / 4);
    // Online slots the demo's agents leave under the cap.
    let online_now = db.agents.iter().filter(|a| a.state.lifecycle().is_online()).count();
    let mut online_slots = (DEFAULT_MAX_ONLINE as usize).saturating_sub(online_now);

    // Rotate components so adjacent projects exercise different views and providers.
    for i in 0..count {
        let product = i % PRODUCTS.len();
        let rotation = product + i / PRODUCTS.len();
        let (team, records) = PRODUCTS[product];
        let (module, owner, channel, issue, flag) = COMPONENTS[rotation % COMPONENTS.len()];
        let name = format!("{team}-{module}");
        let age = 4 + (i as u64 * 137) % (7 * 1440);
        let created_ms = now.saturating_sub((age + 7 * 1440 + i as u64 * 31) * MIN);
        let category = CategoryId::new();
        db.categories.push(Category {
            id: category,
            root: PathBuf::from(format!("/Users/demo/src/{team}/{module}")),
            name: name.clone(),
            position: db.categories.len() as u32,
            created_ms,
        });

        // Insert in display order without recounting all preceding projects' channels.
        let mut add = |position, kind, label: &str, topic, look: Option<(&str, &str)>| {
            let id = ChannelId::new();
            db.channels.push(Channel {
                id,
                category,
                name: label.into(),
                kind,
                topic: Some(topic),
                position,
                created_ms,
                icon: look.map(|(icon, _)| icon.into()),
                icon_color: look.map(|(_, color)| color.into()),
            });
            id
        };
        // `#general` keeps the default look, the discussion channel has its own.
        let general = Room::channel(add(0, ChannelKind::Text, "general", format!("{name} · {records}"), None));
        let focus = Room::channel(add(
            1,
            ChannelKind::Text,
            channel,
            format!("Review {flag} for {records}"),
            showcase_look(channel),
        ));
        let forum = add(
            2,
            ChannelKind::Forum,
            ["tasks", "triage", "roadmap"][i % 3],
            format!("{name} backlog"),
            None,
        );

        let files = 48 + (i as u64 * 73) % 1600;
        db.index.insert(
            category,
            IndexStats {
                files,
                symbols: files * (7 + i as u64 % 19),
                bytes: files * (3500 + i as u64 * 29),
                last_indexed_ms: now.saturating_sub(age * MIN),
            },
        );

        let path = format!("config/{module}.toml");
        let setting = format!("{flag} = false");
        let base = FileChange {
            path: path.clone(),
            kind: FileChangeKind::Added,
            diff: Some(format!(
                "--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,2 @@\n+[preview]\n+{setting}\n"
            )),
        };
        inner.commit(
            db,
            category,
            "main",
            Author::System,
            &format!("Set up {name} preview"),
            1,
            Some(vec![base]),
        );
        let online = online_slots > 0;
        online_slots = online_slots.saturating_sub(1);
        let agent = register(inner, db, category, general, &format!("{owner} · {team}"), i, created_ms, online);
        let patch = format!("@@ -1,2 +1,2 @@\n [preview]\n-{setting}\n+{flag} = true\n");
        let change = FileChange {
            path: path.clone(),
            kind: FileChangeKind::Modified,
            diff: Some(format!("--- a/{path}\n+++ b/{path}\n{patch}")),
        };
        let author = Author::Agent(agent.id);
        let commit = inner.commit(
            db,
            category,
            &agent.branch,
            author,
            &format!("Enable {flag} in preview"),
            1,
            Some(vec![change]),
        );
        let log = db.log.get_mut(&category).expect("seed commits");
        log[0].created_ms = now.saturating_sub(age * MIN);
        log[1].created_ms = created_ms;

        let mut say = |room, who, ago: u64, parts| {
            push(db, category, room, who, age + ago, parts, MessageStatus::Complete);
        };
        let request = match i % 3 {
            0 => format!("{issue}. Can you reproduce this with the latest {records} and patch preview?"),
            1 => format!("Review the {records} fixture for `{name}`. {issue}. Keep production unchanged."),
            _ => format!("Release blocker for **{name}**\n\n- {issue}.\n- Check the {records} sample.\n- Show the diff."),
        };
        say(general, Author::Human, 22, vec![text(&request)]);
        let checks = 12 + i % 83;
        let call_id = format!("check-{name}");
        let mut reply = vec![
            Part::ContextInjected {
                summary: format!("{files} files · #{channel}"),
                tokens: files as u32 + 320,
            },
            Part::ToolCall {
                call_id: call_id.clone(),
                name: "run_tests".into(),
                input: json!({"suite": module, "fixture": team, "profile": "preview"}),
            },
            Part::ToolResult {
                call_id,
                output: format!("{checks} passed · 0 failed · {records}"),
                is_error: false,
            },
        ];
        let result = match i % 3 {
            0 => format!("Reproduced with {records}. All {checks} checks pass with `{flag}` enabled."),
            1 => format!(
                "The fix is ready in `{path}`. Production still uses the original defaults.\n\n**{checks} tests passed.**"
            ),
            _ => format!("Preview passes all {checks} checks.\n\n```diff:{path}\n{patch}```"),
        };
        reply.extend([
            text(&result),
            Part::Commit {
                changeset: commit.id,
                summary: commit.message,
                files_changed: commit.files_changed,
            },
            usage(&agent),
        ]);
        say(general, author, 0, reply);

        // One larger history for exercising the chat's "load older" boundary.
        if i == 0 {
            for run in 1..=60 {
                let elapsed = 140 + run * 23 % 91;
                let report = format!("Replay #{run} · {} {records} · p95 {elapsed} ms", run * 250);
                say(focus, Author::System, 180 + (60 - run) * 15, vec![text(&report)]);
            }
        }
        let regression = format!("**{issue}**\n\nPlease add {records} to the regression suite.");
        let preview = format!("`{name}` · preview ready · {checks} checks passed");
        say(focus, Author::Human, 90, vec![text(&regression)]);
        say(focus, Author::System, 1, vec![text(&preview)]);

        // A few forums exceed the sidebar's default five-post preview.
        let post_count = if rotation.is_multiple_of(16) { 7 } else { 2 + i % 3 };
        for n in 0..post_count {
            let (tag, title, body) = match n {
                0 => (
                    "review",
                    format!("Verify {flag}"),
                    format!("Review `{path}` and confirm the change only affects preview."),
                ),
                1 => (
                    "bug",
                    issue.into(),
                    format!("Use the smallest set of {records} that reproduces this. Attach the failing case."),
                ),
                2 => (
                    "docs",
                    format!("Document {records}"),
                    format!("Add a worked example to the {module} quickstart."),
                ),
                3 => (
                    "perf",
                    format!("Benchmark {name}"),
                    format!("Compare 100, 1,000 and 10,000 {records}. Record peak memory."),
                ),
                4 => (
                    "qa",
                    "Test an empty workspace".into(),
                    format!("Start {name} with no {records}. Check the first-run experience."),
                ),
                5 => (
                    "data",
                    "Refresh sample data".into(),
                    format!("Include {records} with accents, long names and missing dates."),
                ),
                _ => (
                    "release",
                    "Write migration notes".into(),
                    format!("Describe how to roll back `{flag}` without losing {records}."),
                ),
            };
            let id = ThreadId::new();
            let room = Room::thread(forum, id);
            let ago = age + 15 + n as u64 * 360;
            let opened = now.saturating_sub(ago * MIN);
            db.threads.push(ForumThread {
                id,
                channel: forum,
                category,
                title,
                tags: vec![tag.into(), module.into()],
                created_ms: opened,
                updated_ms: opened,
            });
            push(
                db,
                category,
                room,
                Author::Human,
                ago,
                vec![text(&body)],
                MessageStatus::Complete,
            );
            if n == 0 && rotation.is_multiple_of(4) {
                let review = register(inner, db, category, room, &format!("Review · {name}"), i + 1, opened, false);
                let verdict = format!("Confirmed. `{flag}` is scoped to `[preview]`. No production keys changed.");
                push(
                    db,
                    category,
                    room,
                    Author::Agent(review.id),
                    age.saturating_sub(2),
                    vec![text(&verdict), usage(&review)],
                    MessageStatus::Complete,
                );
            }
        }
    }
}

/// Spawn a library agent in `room`; offline unless `online` (then with its backend process).
#[allow(clippy::too_many_arguments)]
fn register(
    inner: &Arc<MockInner>,
    db: &mut Db,
    category: CategoryId,
    room: Room,
    name: &str,
    index: usize,
    created_ms: Millis,
    online: bool,
) -> AgentInfo {
    let mut spec = match index % 5 {
        0 => agent_spec(name, ProviderId::OpenAi, "gpt-6.3-astra"),
        1 => agent_spec(name, ProviderId::ClaudeCode, "sonnet"),
        2 => agent_spec(name, ProviderId::Xai, "grok-code-fast-1"),
        3 => agent_spec(name, ProviderId::ClaudeCode, "opus-5.5"),
        _ => agent_spec(name, ProviderId::OpenAi, "gpt-5-codex"),
    };
    if room.thread.is_some() {
        spec.permission_mode = PermissionMode::ReadOnly;
    }
    inner
        .spawn_agent(inner, db, category, spec, AgentPlacement::Existing { room })
        .expect("demo agent");
    let agent = db.agents.last_mut().expect("new demo agent");
    agent.created_ms = created_ms;
    agent.input_tokens = 2400 + index as u64 * 73;
    agent.output_tokens = 150 + index as u64 * 11 % 900;
    if !online {
        agent.state = AgentState::Stopped;
    }
    let agent = agent.clone();
    if online {
        backend_lease(db, &agent, index);
    }
    agent
}

fn usage(agent: &AgentInfo) -> Part {
    Part::Usage {
        input_tokens: agent.input_tokens,
        output_tokens: agent.output_tokens,
        cached_tokens: agent.input_tokens / 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{MockOptions, MockSeed, MockSource};
    use crate::{FAVORITE_MODELS_SETTING, HISTORY_PAGE};
    use mlc_protocol::subzero::ProcOwner;
    use std::collections::{HashMap, HashSet};
    use std::time::Duration;

    /// Every discussion channel of the showcase has a look mlcd would accept.
    #[test]
    fn every_showcase_look_is_a_valid_name() {
        for (module, _, channel, _, _) in COMPONENTS {
            let (icon, color) = showcase_look(channel).unwrap_or_else(|| panic!("#{channel} of {module} has no look"));
            use mlc_protocol::appearance::{check_color, check_icon};
            assert_eq!(check_icon(Some(icon)), Ok(Some(icon.to_owned())), "#{channel}");
            assert_eq!(check_color(Some(color)), Ok(Some(color.to_owned())), "#{channel}");
        }
        assert_eq!(showcase_look("general"), None, "#general keeps the default");
    }

    fn source(seed: MockSeed) -> MockSource {
        MockSource::with_seed(MockOptions { word_delay: Duration::ZERO, ..MockOptions::default() }, seed)
    }

    #[test]
    fn showcase_projects_have_linked_history_without_starting_workers() {
        let source = source(MockSeed::Showcase);
        let db = source.inner.db.lock();
        assert!(db.workers.is_empty());
        // The demo's 2 projects / 6 channels / 4 posts / 4 agents / 63 messages,
        // #code-review (2 messages), #skills-lab (1 channel, Sage, 10 messages), Quill's goal nudge (1 message) and the
        // library (224 / 672 / 728 / 280 / 1740).
        assert_eq!((db.categories.len(), db.channels.len(), db.threads.len(), db.agents.len()), (226, 680, 732, 285));
        assert_eq!(db.messages.values().map(Vec::len).sum::<usize>(), 1816);
        assert_eq!(db.categories[0].name, "malachite");
        assert_eq!(db.categories[1].name, "website");
        let names: HashSet<_> = db.categories.iter().map(|c| &c.name).collect();
        assert_eq!(names.len(), db.categories.len());
        assert!(db.channels.iter().any(|c| c.category == db.categories[0].id && c.name == "code-review"));

        let channels: HashMap<_, _> = db.channels.iter().map(|c| (c.id, c)).collect();
        let mut projects = HashSet::new();
        let mut forums = HashSet::new();
        for post in &db.threads {
            let forum = channels[&post.channel];
            assert_eq!(forum.kind, ChannelKind::Forum);
            assert_eq!(forum.category, post.category);
            let history = &db.messages[&Room::thread(forum.id, post.id)];
            assert!(history.iter().all(|m| m.category == forum.category));
            assert!(post.updated_ms >= history.last().unwrap().created_ms);
            assert!(post.created_ms <= history.first().unwrap().created_ms, "a post is not newer than its messages");
            forums.insert(forum.category);
        }
        for agent in &db.agents {
            let category = agent.category;
            assert_eq!(channels[&agent.room.channel].category, category);
            assert!(db.messages[&agent.room].iter().any(|m| m.author == Author::Agent(agent.id)));
            assert!(db.branches[&category].iter().any(|b| b.owner == Some(agent.id) && b.name == agent.branch));
            projects.insert(category);
        }
        assert!(db.messages.values().any(|history| history.len() > HISTORY_PAGE as usize));
        assert!(db.categories.iter().all(|c| projects.contains(&c.id) && forums.contains(&c.id)));
        for project in &db.categories[2..] {
            assert!(db.index[&project.id].files > 0);
            for commit in &db.log[&project.id] {
                assert_eq!(commit.files_changed as usize, db.diffs[&commit.id].len());
            }
        }

        // The online cap holds; online agents (only) have their backend process.
        let online: Vec<&AgentInfo> = db.agents.iter().filter(|a| a.state.lifecycle().is_online()).collect();
        assert_eq!(online.len(), DEFAULT_MAX_ONLINE as usize);
        assert_eq!(db.permissions.len(), 4, "the demo's pending permission and the three asks of Sage");
        for a in &db.agents[4..] {
            let lease = db.sz.procs.iter().any(|p| p.owner == ProcOwner::Agent(a.id));
            assert_eq!(lease, a.state.lifecycle().is_online(), "{}", a.spec.name);
        }
        assert_eq!(db.settings.get(FAVORITE_MODELS_SETTING), Some(&serde_json::json!(["opus-5.5", "gpt-6.3-astra"])));
    }

    #[test]
    fn showcase_answers_with_the_catalog_and_the_extra_models() {
        let showcase = source(MockSeed::Showcase);
        let demo = source(MockSeed::Demo);
        let symbols = |src: &MockSource, query: &str| match src.handle(Request::SearchSymbols { category: CategoryId::new(), query: query.into(), limit: 10 }).unwrap() {
            Response::Symbols(hits) => hits,
            other => panic!("{other:?}"),
        };
        assert_eq!(symbols(&showcase, "store")[0].name, "Store");
        assert_eq!(symbols(&demo, "store")[0].name, "Store");
        let registry = symbols(&showcase, "WidgetRegistry::build");
        assert_eq!((registry[0].name.as_str(), registry[0].score), ("build", 900), "qualified names rank high");
        assert!(symbols(&showcase, "PlaceholderWidget").iter().any(|h| h.name == "PlaceholderWidget"));
        assert!(!symbols(&demo, "PlaceholderWidget").iter().any(|h| h.name == "PlaceholderWidget"), "the catalog is showcase only");
        let models = |src: &MockSource| match src.handle(Request::ListModels { provider: None }).unwrap() {
            Response::Models(m) => m.into_iter().map(|m| m.id).collect::<Vec<_>>(),
            other => panic!("{other:?}"),
        };
        let (extra, plain) = (models(&showcase), models(&demo));
        assert!(extra.contains(&"gpt-6.3-astra".to_string()) && extra.contains(&"opus-5.5".to_string()));
        assert!(!plain.contains(&"gpt-6.3-astra".to_string()) && !plain.contains(&"opus-5.5".to_string()));
        assert_eq!(extra.len(), plain.len() + 2);
        // Every library agent's model is listed.
        let db = showcase.inner.db.lock();
        assert!(db.agents.iter().all(|a| extra.contains(&a.spec.model)));
    }

    #[test]
    fn demo_and_empty_skip_the_library() {
        let demo = source(MockSeed::Demo);
        {
            let db = demo.inner.db.lock();
            assert_eq!((db.categories.len(), db.agents.len()), (2, 4));
            assert!(!db.channels.iter().any(|c| c.name == "code-review"));
            assert!(!db.settings.contains_key(FAVORITE_MODELS_SETTING));
        }
        for empty in [
            source(MockSeed::Empty),
            MockSource::with_options(MockOptions { seed_demo: false, ..MockOptions::default() }),
            // `with_seed` ignores `seed_demo`.
            MockSource::with_seed(MockOptions { seed_demo: true, ..MockOptions::default() }, MockSeed::Empty),
        ] {
            assert_eq!(empty.seed(), MockSeed::Empty);
            let db = empty.inner.db.lock();
            assert!(db.categories.is_empty() && db.channels.is_empty() && db.threads.is_empty());
            assert!(db.agents.is_empty() && db.workers.is_empty() && db.messages.is_empty());
            assert!(!db.settings.contains_key("ui.demo"));
        }
        assert_eq!(MockSource::new().seed(), MockSeed::Demo);
        assert_eq!(MockSource::showcase().seed(), MockSeed::Showcase);
    }
}
