//! Demo data for [`super::MockSource`] ([`super::MockSeed`]):
//!
//! * [`seed`] — the default demo the tests rely on (exact names and counts):
//!   `malachite` and `website`, Atlas / Quill / Bolt / Iris, one pending
//!   permission, and supervised processes.
//! * [`showcase`] — the demo plus the archive's preview data: `#code-review`,
//!   224 library projects (`seed/library.rs`), the favorite models and, in
//!   [`super::MockInner`], the symbol catalog (`symbol_catalog.in`) and the
//!   extra models. No agent thread starts (workers are lazy).

use super::{Db, MIB, MockInner, ProcSpec};
use mlc_protocol::reasoning::{ModelCaps, ModelPrice};
use mlc_protocol::subzero::{EstimateSource, LifetimeKind, ProcOwner};
use mlc_protocol::*;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;

mod library;

const MIN: u64 = 60_000;

pub(in crate::mock) fn agent_spec(name: &str, provider: ProviderId, model: &str) -> AgentSpec {
    AgentSpec {
        name: name.into(),
        provider,
        model: model.into(),
        system_prompt: None,
        permission_mode: PermissionMode::WorkspaceWrite,
        reasoning_effort: Some("medium".into()),
        tuning: Default::default(),
    }
}

fn push(db: &mut Db, category: CategoryId, room: Room, author: Author, minutes_ago: u64, parts: Vec<Part>, status: MessageStatus) -> MessageId {
    let created_ms = now_ms().saturating_sub(minutes_ago * MIN);
    let id = MessageId::new();
    db.push_message(Message { id, category, room, author, created_ms, parts, status, place: Default::default() });
    if let Some(t) = room.thread.and_then(|t| db.threads.iter_mut().rev().find(|x| x.id == t)) {
        t.updated_ms = t.updated_ms.max(created_ms);
    }
    id
}

fn text(s: &str) -> Part { Part::Text { text: s.into() } }

/// The default demo ([`super::MockSeed::Demo`]).
pub(super) fn seed(inner: &Arc<MockInner>) {
    let mut guard = inner.db.lock();
    demo(inner, &mut guard);
}

/// The showcase ([`super::MockSeed::Showcase`]): the demo, `#code-review`,
/// the library projects and the favorite models.
pub(super) fn showcase(inner: &Arc<MockInner>) {
    let mut guard = inner.db.lock();
    let db = &mut *guard;
    let demo = demo(inner, db);
    code_review(inner, db, &demo);
    // Threads created by the seed would otherwise look newer than their messages.
    for thread in &mut db.threads {
        if let Some(rows) = db.messages.get(&Room::thread(thread.channel, thread.id))
            && let (Some(first), Some(last)) = (rows.first(), rows.last())
        {
            thread.created_ms = first.created_ms;
            thread.updated_ms = last.created_ms;
        }
    }
    super::skills::seed_lab(inner, db, demo.malachite);
    library::populate(inner, db);
    super::watches::seed_showcase(db, demo.quill, demo.atlas, demo.bolt);
    db.settings.insert(crate::FAVORITE_MODELS_SETTING.into(), json!(["opus-5.5", "gpt-6.3-astra"]));
}

/// What the showcase adds to the demo's `malachite`.
struct Demo {
    malachite: CategoryId,
    atlas: AgentId,
    quill: AgentId,
    bolt: AgentId,
}

fn demo(inner: &Arc<MockInner>, db: &mut Db) -> Demo {
    // ── project 1: malachite ──
    let mal = inner.add_category(db, "malachite", PathBuf::from("/Users/demo/src/malachite"));
    let general = inner.add_channel(db, mal.id, "general", ChannelKind::Text, Some("Project-wide chat".into()));
    let parser = inner.add_channel(db, mal.id, "parser-rewrite", ChannelKind::Text, Some("Quill rewrites the policy parser".into()));
    let tasks = inner.add_channel(db, mal.id, "tasks", ChannelKind::Forum, Some("One agent per task".into()));
    let flaky = inner.add_thread(db, &tasks, "Fix flaky socket reconnect test", vec!["bug".into(), "agent".into()]);
    let port = inner.add_thread(db, &tasks, "Port index to tree-sitter 0.25", vec!["chore".into()]);
    let speed = inner.add_thread(db, &tasks, "Speed up cold indexing", vec!["perf".into()]);

    let general_room = Room::channel(general.id);
    let atlas = inner
        .spawn_agent(inner, db, mal.id, agent_spec("Atlas", ProviderId::OpenAi, "gpt-5-codex"), AgentPlacement::Existing { room: general_room })
        .expect("seed agent");
    let quill = inner
        .spawn_agent(
            inner,
            db,
            mal.id,
            agent_spec("Quill", ProviderId::ClaudeCode, "sonnet"),
            AgentPlacement::Existing { room: Room::channel(parser.id) },
        )
        .expect("seed agent");
    let flaky_room = Room::thread(tasks.id, flaky.id);
    let bolt = inner
        .spawn_agent(
            inner,
            db,
            mal.id,
            agent_spec("Bolt", ProviderId::Xai, "grok-code-fast-1"),
            AgentPlacement::Existing { room: flaky_room },
        )
        .expect("seed agent");

    // #general: long history (exercises paging) then a rich exchange.
    let topics = ["the store schema", "WAL checkpoints", "the event bus", "socket framing", "the repo map budget", "branch actors"];
    for i in 0..48u64 {
        let minutes_ago = 600 - i * 10;
        let topic = topics[(i as usize) % topics.len()];
        if i % 2 == 0 {
            push(db, mal.id, general_room, Author::Human, minutes_ago, vec![text(&format!("Can you double-check {topic}? (#{i})"))], MessageStatus::Complete);
        } else {
            push(
                db,
                mal.id,
                general_room,
                Author::Agent(atlas.id),
                minutes_ago,
                vec![text(&format!("Checked {topic}: looks fine. No changes needed (#{i})."))],
                MessageStatus::Complete,
            );
        }
    }
    push(db, mal.id, general_room, Author::Human, 12, vec![text("Add a `--json` flag to `mlc status` please.")], MessageStatus::Complete);
    let cs = inner.commit(db, mal.id, &atlas.branch, Author::Agent(atlas.id), "Atlas: add --json to mlc status", 2, None);
    push(
        db,
        mal.id,
        general_room,
        Author::Agent(atlas.id),
        11,
        vec![
            Part::ContextInjected { summary: "Repo map (214 files, focus: mlc status) + #general digest".into(), tokens: 1834 },
            Part::Reasoning { text: "The status command lives in mlc-cli. I need to find where it prints and add a serde path.".into() },
            Part::ToolCall { call_id: "call_s1".into(), name: "search_symbols".into(), input: json!({"query": "status", "limit": 5}) },
            Part::ToolResult { call_id: "call_s1".into(), output: "crates/mlc-cli/src/main.rs:88 fn cmd_status(client: &Client, json: bool)".into(), is_error: false },
            Part::ToolCall { call_id: "call_s2".into(), name: "edit_file".into(), input: json!({"path": "crates/mlc-cli/src/main.rs", "old": "fn cmd_status(client: &Client)", "new": "fn cmd_status(client: &Client, json: bool)"}) },
            Part::ToolResult { call_id: "call_s2".into(), output: "ok: 1 replacement".into(), is_error: false },
            text("Done. `mlc status --json` now prints:\n\n```json\n{ \"daemon\": \"running\", \"categories\": 2, \"agents\": 4 }\n```\n\nI also added a test in `tests/cli.rs`."),
            Part::Commit { changeset: cs.id, summary: cs.message.clone(), files_changed: 2 },
            Part::Usage { input_tokens: 5120, output_tokens: 412, cached_tokens: 3900 },
        ],
        MessageStatus::Complete,
    );
    push(db, mal.id, general_room, Author::Human, 5, vec![text("Now benchmark the cached policy check.")], MessageStatus::Complete);
    push(
        db,
        mal.id,
        general_room,
        Author::Agent(atlas.id),
        4,
        vec![Part::Reasoning { text: "I'll run the policy bench.".into() }],
        MessageStatus::Failed { error: "rate limited by provider (429); retry in 20s".into() },
    );

    // #parser-rewrite
    let pr = Room::channel(parser.id);
    push(db, mal.id, pr, Author::Human, 90, vec![text("Quill, rewrite the bash parser walk so `xargs` wrappers are handled.")], MessageStatus::Complete);
    push(
        db,
        mal.id,
        pr,
        Author::Agent(quill.id),
        88,
        vec![
            Part::Reasoning { text: "xargs takes the command as trailing argv; normalize after flags.".into() },
            Part::ToolCall { call_id: "toolu_1".into(), name: "Read".into(), input: json!({"file_path": "crates/mlc-policy/src/parse.rs"}) },
            Part::ToolResult { call_id: "toolu_1".into(), output: "fn walk(node: Node, out: &mut Vec<SimpleCommand>) { … }".into(), is_error: false },
            text("Handled `xargs [-0] [-n N] cmd args…` as a wrapper. 12 new parser tests pass."),
        ],
        MessageStatus::Complete,
    );
    push(db, mal.id, Room::channel(parser.id), Author::System, 60, vec![text("Quill was restarted (daemon upgrade).")], MessageStatus::Complete);

    // ▤ tasks / flaky: Bolt is waiting on a permission.
    push(db, mal.id, flaky_room, Author::Human, 30, vec![text("The reconnect test fails ~1/20 runs on CI. Find out why.")], MessageStatus::Complete);
    let perm = PermissionRequest {
        id: PermissionId::new(),
        agent: bolt.id,
        category: mal.id,
        subject: PermissionSubject::Command { command: "cargo test -p mlc-client reconnect -- --test-threads=1".into(), cwd: bolt.workdir.clone() },
        reason: "unknown flag combination; not on the allow list".into(),
        signature: "cargo test --test-threads".into(),
        resolution: PermissionResolution::Pending,
        created_ms: now_ms().saturating_sub(28 * MIN),
        deadline_ms: None,
        decided_by_timeout: false,
        recommended: None,
    };
    push(
        db,
        mal.id,
        flaky_room,
        Author::Agent(bolt.id),
        28,
        vec![
            Part::ContextInjected { summary: "Repo map (focus: reconnect) + thread digest".into(), tokens: 1210 },
            Part::Reasoning { text: "Likely a race between the reader task closing and pending requests. Run the test single-threaded first.".into() },
            text("I want to run the test in isolation to reproduce."),
            Part::Permission { request: perm.clone() },
        ],
        MessageStatus::Complete,
    );
    db.permissions.push(perm.clone());
    if let Some(a) = db.agents.iter_mut().find(|a| a.id == bolt.id) {
        a.state = AgentState::AwaitingPermission { request: perm.id };
        a.input_tokens = 18_220;
        a.output_tokens = 2_310;
    }
    if let Some(a) = db.agents.iter_mut().find(|a| a.id == atlas.id) {
        a.input_tokens = 412_000;
        a.output_tokens = 21_400;
    }

    push(db, mal.id, Room::thread(tasks.id, port.id), Author::Human, 300, vec![text("Bump tree-sitter grammars to 0.25 and fix the queries.")], MessageStatus::Complete);
    push(db, mal.id, Room::thread(tasks.id, speed.id), Author::Human, 200, vec![text("Cold indexing of a 10k-file repo takes 5s; target is <3s.")], MessageStatus::Complete);

    // ── project 2: website ──
    let web = inner.add_category(db, "website", PathBuf::from("/Users/demo/src/website"));
    let wgen = inner.add_channel(db, web.id, "general", ChannelKind::Text, None);
    let design = inner.add_channel(db, web.id, "design", ChannelKind::Text, Some("Landing page work".into()));
    let ideas = inner.add_channel(db, web.id, "ideas", ChannelKind::Forum, None);
    let dark = inner.add_thread(db, &ideas, "Dark mode toggle", vec!["ui".into()]);
    let iris = inner
        .spawn_agent(
            inner,
            db,
            web.id,
            agent_spec("Iris", ProviderId::Custom("mock".into()), "echo"),
            AgentPlacement::Existing { room: Room::channel(design.id) },
        )
        .expect("seed agent");
    push(db, web.id, Room::channel(wgen.id), Author::Human, 1440, vec![text("Welcome to the website project.")], MessageStatus::Complete);
    push(db, web.id, Room::channel(design.id), Author::Human, 45, vec![text("Make the hero section less busy.")], MessageStatus::Complete);
    push(
        db,
        web.id,
        Room::channel(design.id),
        Author::Agent(iris.id),
        44,
        vec![text("Removed the background video and tightened the headline to one line.")],
        MessageStatus::Complete,
    );
    push(db, web.id, Room::thread(ideas.id, dark.id), Author::Human, 2000, vec![text("Respect `prefers-color-scheme` and add a toggle.")], MessageStatus::Complete);

    db.settings.insert("ui.demo".into(), json!(true));

    // Work that landed, and work that is still on Quill's branch.
    inner.commit(db, mal.id, "main", Author::Agent(atlas.id), "Atlas: match `env` wrappers before flags", 1, None);
    inner.commit(db, mal.id, &quill.branch, Author::Agent(quill.id), "Quill: handle xargs wrappers", 2, None);

    seed_processes(db, &[&atlas, &quill, &bolt, &iris]);
    Demo { malachite: mal.id, atlas: atlas.id, quill: quill.id, bolt: bolt.id }
}

/// The archive's `#code-review` channel in `malachite` (showcase only).
fn code_review(inner: &Arc<MockInner>, db: &mut Db, demo: &Demo) {
    let review = inner.add_channel(db, demo.malachite, "code-review", ChannelKind::Text, Some("Release checks and review notes".into()));
    let room = Room::channel(review.id);
    push(db, demo.malachite, room, Author::Human, 93, vec![text("Can we ship the new status output without breaking existing scripts?")], MessageStatus::Complete);
    push(
        db,
        demo.malachite,
        room,
        Author::Agent(demo.atlas),
        90,
        vec![text(
            "**Review notes**\n\nThe text formatter is unchanged. Before merging, check two cases in `crates/mlc-cli/tests/status.rs`.\n\n- Pipe `mlc status --json` into a JSON parser and check the exit code.\n- Run without the flag and compare stdout against the existing snapshot.\n\nKeep connection errors on stderr so a failed command never produces partial JSON.",
        )],
        MessageStatus::Complete,
    );
}

/// Fake supervised processes: each agent has its backend (a lease) and a
/// bounded tool call; Iris runs an unbounded `vite dev` and Bolt an overdue
/// `cargo test` (both show up under "Needs you").
fn seed_processes(db: &mut Db, agents: &[&AgentInfo]) {
    const SEC: u64 = 1000;
    for (i, a) in agents.iter().enumerate() {
        let owner = ProcOwner::Agent(a.id);
        backend_lease(db, a, i);
        let (cmd, rule, budget_s, ago_s, mem, cpu) = match i {
            0 => ("cargo check -p mlc-cli --message-format=json", "cargo check*", 240, 35, 610 * MIB, 3.1),
            1 => ("cargo test -p mlc-policy parse::", "cargo test*", 300, 12, 480 * MIB, 1.8),
            2 => ("rg -n reconnect crates/mlc-client", "rg *", 30, 1, 12 * MIB, 0.4),
            _ => ("npm run lint", "npm run *", 120, 20, 190 * MIB, 0.7),
        };
        db.sz_add(ProcSpec {
            estimate: EstimateSource::Rule { pattern: rule.into() },
            budget_ms: Some(budget_s * SEC),
            started_ago_ms: ago_s * SEC,
            mem_bytes: mem,
            cpu_cores: cpu,
            ..ProcSpec::new(owner, &["/usr/bin/sandbox-exec", "-f", "agent.sb", "bash", "-lc", cmd], LifetimeKind::Bounded)
        });
    }
    if let Some(iris) = agents.get(3) {
        db.sz_add(ProcSpec {
            started_ago_ms: 25 * MIN,
            mem_bytes: 410 * MIB,
            cpu_cores: 0.6,
            tracked_via: subzero::TrackedVia::Ancestry,
            ..ProcSpec::new(ProcOwner::Agent(iris.id), &["node", "node_modules/.bin/vite", "dev", "--port", "5173"], LifetimeKind::Unbounded)
        });
    }
    if let Some(bolt) = agents.get(2) {
        db.sz_add(ProcSpec {
            estimate: EstimateSource::History { p95_ms: 90 * SEC, samples: 14 },
            budget_ms: Some(180 * SEC),
            started_ago_ms: 9 * MIN,
            mem_bytes: 920 * MIB,
            cpu_cores: 1.0,
            ..ProcSpec::new(
                ProcOwner::Agent(bolt.id),
                &["cargo", "test", "-p", "mlc-client", "reconnect", "--", "--test-threads=1"],
                LifetimeKind::Bounded,
            )
        });
    }
}

/// The agent-backend process (a lease) of an online agent; `i` staggers start
/// times and load.
pub(in crate::mock) fn backend_lease(db: &mut Db, a: &AgentInfo, i: usize) {
    let backend: &[&str] = if a.spec.provider == ProviderId::ClaudeCode {
        &["claude", "-p", "--output-format", "stream-json", "--input-format", "stream-json", "--permission-prompt-tool", "mcp__mlc__authorize"]
    } else {
        &["mlc", "mcp", "--stdio"]
    };
    db.sz_add(ProcSpec {
        started_ago_ms: (40 + 7 * i as u64) * MIN,
        mem_bytes: if a.spec.provider == ProviderId::ClaudeCode { 262 * MIB } else { 24 * MIB },
        cpu_cores: 0.1 + 0.05 * i as f32,
        ..ProcSpec::new(ProcOwner::Agent(a.id), backend, LifetimeKind::Lease)
    });
}

// ─────────────────────────────── fake code index ───────────────────────────────

/// (name, kind, path, line, signature, scope)
type SymbolRow = (&'static str, SymbolKind, &'static str, u32, &'static str, Option<&'static str>);

const SYMBOLS: &[SymbolRow] = &[
    ("Store", SymbolKind::Struct, "crates/mlc-store/src/lib.rs", 31, "pub struct Store {", None),
    ("open", SymbolKind::Method, "crates/mlc-store/src/lib.rs", 48, "pub fn open(path: &Path) -> Result<Store>", Some("impl Store")),
    ("history", SymbolKind::Method, "crates/mlc-store/src/lib.rs", 212, "pub fn history(&self, room: Room, before: Option<MessageId>, limit: u32) -> Result<Vec<Message>>", Some("impl Store")),
    ("Client", SymbolKind::Struct, "crates/mlc-client/src/lib.rs", 49, "pub struct Client {", None),
    ("connect", SymbolKind::Method, "crates/mlc-client/src/lib.rs", 67, "pub async fn connect(path: &Path, client_name: &str) -> Result<Client>", Some("impl Client")),
    ("call", SymbolKind::Method, "crates/mlc-client/src/lib.rs", 124, "pub async fn call(&self, request: Request) -> Result<Response>", Some("impl Client")),
    ("Message", SymbolKind::Struct, "crates/mlc-protocol/src/model.rs", 92, "pub struct Message {", None),
    ("apply", SymbolKind::Method, "crates/mlc-protocol/src/model.rs", 151, "pub fn apply(&mut self, delta: &PartDelta)", Some("impl Message")),
    ("Policy", SymbolKind::Struct, "crates/mlc-policy/src/lib.rs", 40, "pub struct Policy {", None),
    ("check_command", SymbolKind::Method, "crates/mlc-policy/src/lib.rs", 77, "pub fn check_command(&self, ctx: &CommandCtx, command: &str) -> PolicyDecision", Some("impl Policy")),
    ("parse", SymbolKind::Function, "crates/mlc-policy/src/parse.rs", 12, "pub fn parse(command: &str) -> Result<Vec<SimpleCommand>>", None),
    ("BranchActor", SymbolKind::Struct, "crates/mlc-vcs/src/actor.rs", 22, "struct BranchActor {", None),
    ("Repo", SymbolKind::Struct, "crates/mlc-vcs/src/lib.rs", 35, "pub struct Repo {", None),
    ("CodeIndex", SymbolKind::Struct, "crates/mlc-index/src/lib.rs", 29, "pub struct CodeIndex {", None),
    ("repo_map", SymbolKind::Method, "crates/mlc-index/src/map.rs", 14, "pub fn repo_map(&self, budget_tokens: u32, focus: Option<&str>) -> String", Some("impl CodeIndex")),
    ("spawn_agent", SymbolKind::Function, "crates/mlc-agent/src/lib.rs", 88, "pub fn spawn_agent(info: AgentInfo, backend: Backend, env: Arc<dyn AgentEnv>) -> AgentHandle", None),
    ("AgentEnv", SymbolKind::Trait, "crates/mlc-agent/src/env.rs", 10, "pub trait AgentEnv: Send + Sync {", None),
    ("Daemon", SymbolKind::Struct, "crates/mlc-daemon/src/lib.rs", 50, "pub struct Daemon {", None),
    ("MAX_FRAME", SymbolKind::Constant, "crates/mlc-protocol/src/wire.rs", 7, "pub const MAX_FRAME: usize = 64 * 1024 * 1024;", None),
    ("AppStore", SymbolKind::Struct, "crates/mlc-ui-state/src/store.rs", 40, "pub struct AppStore {", None),
];

/// The archive's catalog of public declarations (showcase only).
const CATALOG: &[SymbolRow] = include!("symbol_catalog.in");

/// `SearchSymbols`: the demo's symbols, plus the catalog when `catalog` (the showcase).
pub(super) fn search_symbols(query: &str, limit: usize, catalog: bool) -> Vec<SymbolHit> {
    if catalog { catalog_symbols(query, limit) } else { demo_symbols(query, limit) }
}

/// Case-insensitive subsequence match with exact/prefix boosts.
fn demo_symbols(query: &str, limit: usize) -> Vec<SymbolHit> {
    let q = query.to_lowercase();
    let mut hits: Vec<SymbolHit> = SYMBOLS
        .iter()
        .filter_map(|(name, kind, path, line, sig, scope)| {
            let full = match scope {
                Some(s) => format!("{s}::{name}").to_lowercase(),
                None => name.to_lowercase(),
            };
            let lname = name.to_lowercase();
            let score = if q.is_empty() {
                1
            } else if lname == q {
                1000
            } else if lname.starts_with(&q) {
                500
            } else if lname.contains(&q) || full.contains(&q) {
                200
            } else {
                let mut it = full.chars();
                if q.chars().all(|c| it.any(|x| x == c)) { 50 } else { return None }
            };
            Some(SymbolHit {
                name: name.to_string(),
                kind: *kind,
                path: path.to_string(),
                line: *line,
                signature: sig.to_string(),
                scope: scope.map(str::to_string),
                score,
            })
        })
        .collect();
    hits.sort_by(|a, b| b.score.cmp(&a.score).then(a.name.cmp(&b.name)));
    hits.truncate(limit);
    hits
}

/// The archive's ranking over the demo symbols and the catalog: exact name
/// 1000, qualified name (`Scope::name`) 900, name prefix 500, name substring
/// 300, qualified substring 200, path or signature 100, subsequence 50; ties
/// by name, path and line.
fn catalog_symbols(query: &str, limit: usize) -> Vec<SymbolHit> {
    let q = query.trim().to_lowercase();
    // Rank borrowed rows first; allocate only the returned hits.
    let mut matches: Vec<(u32, &SymbolRow)> = SYMBOLS
        .iter()
        .chain(CATALOG)
        .filter_map(|row| {
            let (name, _, path, _, signature, scope) = *row;
            if q.is_empty() {
                return Some((1, row));
            }
            let name = name.to_lowercase();
            let score = if name == q {
                1000
            } else if name.starts_with(&q) {
                500
            } else if name.contains(&q) {
                300
            } else {
                let qualified = match scope {
                    Some(s) => format!("{}::{name}", s.to_lowercase()),
                    None => name,
                };
                if qualified.trim_start_matches("impl ") == q {
                    900
                } else if qualified.contains(&q) {
                    200
                } else if path.to_lowercase().contains(&q) || signature.to_lowercase().contains(&q) {
                    100
                } else {
                    let mut chars = qualified.chars();
                    if !q.chars().all(|c| chars.any(|x| x == c)) {
                        return None;
                    }
                    50
                }
            };
            Some((score, row))
        })
        .collect();
    matches.sort_by_key(|(score, row)| (std::cmp::Reverse(*score), row.0, row.2, row.3));
    matches
        .into_iter()
        .take(limit)
        .map(|(score, &(name, kind, path, line, signature, scope))| SymbolHit {
            name: name.into(),
            kind,
            path: path.into(),
            line,
            signature: signature.into(),
            scope: scope.map(str::to_owned),
            score,
        })
        .collect()
}

/// Substring grep over the demo symbols' signatures: the fake agent turn's
/// `grep` tool output (`Request::Grep` searches the project files, see `files.rs`).
pub(super) fn signature_grep(pattern: &str, limit: usize) -> Vec<GrepHit> {
    let p = pattern.to_lowercase();
    SYMBOLS
        .iter()
        .filter(|(_, _, _, _, sig, _)| !p.is_empty() && sig.to_lowercase().contains(&p))
        .take(limit)
        .map(|(_, _, path, line, sig, _)| GrepHit { path: path.to_string(), line: *line, text: sig.to_string() })
        .collect()
}

pub(super) const REPO_MAP: &str = "\
crates/
  mlc-protocol/src/  model.rs rpc.rs wire.rs paths.rs ids.rs
    pub struct Message { id, category, room, author, parts, status }
    pub enum Request / Response / Event
  mlc-store/src/lib.rs
    pub struct Store; fn open(path) -> Result<Store>; fn history(room, before, limit)
  mlc-client/src/lib.rs
    pub struct Client; async fn connect(path, name); async fn call(Request) -> Response
  mlc-policy/src/  lib.rs parse.rs sandbox.rs
    pub fn parse(command) -> Vec<SimpleCommand>; Policy::check_command(ctx, cmd)
  mlc-vcs/src/  lib.rs actor.rs merge.rs
    pub struct Repo; struct BranchActor
  mlc-index/src/  lib.rs map.rs
    pub struct CodeIndex; fn repo_map(budget, focus)
  mlc-agent/src/  lib.rs env.rs tools.rs
    pub trait AgentEnv; pub fn spawn_agent(info, backend, env) -> AgentHandle
";

pub(super) fn sample_diff() -> Vec<FileChange> {
    vec![
        FileChange {
            path: "crates/mlc-cli/src/main.rs".into(),
            kind: FileChangeKind::Modified,
            diff: Some(
                "--- a/crates/mlc-cli/src/main.rs\n+++ b/crates/mlc-cli/src/main.rs\n@@ -85,7 +85,11 @@\n-fn cmd_status(client: &Client) -> Result<()> {\n+fn cmd_status(client: &Client, json: bool) -> Result<()> {\n     let status = client.status()?;\n-    println!(\"{status}\");\n+    if json {\n+        println!(\"{}\", serde_json::to_string(&status)?);\n+    } else {\n+        println!(\"{status}\");\n+    }\n     Ok(())\n }\n"
                    .into(),
            ),
        },
        FileChange {
            path: "crates/mlc-cli/tests/cli.rs".into(),
            kind: FileChangeKind::Added,
            diff: Some("--- /dev/null\n+++ b/crates/mlc-cli/tests/cli.rs\n@@ -0,0 +1,4 @@\n+#[test]\n+fn status_json() {\n+    // ...\n+}\n".into()),
        },
    ]
}

/// What a seed model reads and makes, whether it calls tools, and the facts its source states (docs/specs/
/// capabilities.md §3). A reasoning model without a stated Reasoning fact gets one from the catalog: the seed leaves
/// `ReasoningCaps` alone so the picker's effort rows stay as they were.
fn model_caps(input: &[&str], output: &[&str], tools: bool, reasoning: bool, facts: &[(Capability, NativeFact)]) -> ModelCaps {
    let mut native: NativeFacts = facts.iter().cloned().collect();
    if reasoning && native.get(Capability::Reasoning).is_none() {
        native.set(Capability::Reasoning, NativeFact::yes(FactSource::Catalog));
    }
    let list = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    ModelCaps {
        tools: Some(tools),
        vision: input.contains(&"image"),
        input_modalities: list(input),
        output_modalities: list(output),
        native,
        ..ModelCaps::default()
    }
}

const TEXT: &[&str] = &["text"];
const TEXT_IMAGE: &[&str] = &["text", "image"];
const TEXT_IMAGE_FILE: &[&str] = &["text", "image", "file"];
const EVERYTHING_IN: &[&str] = &["text", "image", "file", "audio"];

/// The `claude` CLI's own tools (Backend facts): it reads images and PDFs with Read and searches and reads the web
/// itself.
fn claude_code_facts() -> Vec<(Capability, NativeFact)> {
    let backend = |via: &str| NativeFact::yes(FactSource::Backend).with_via(via);
    vec![
        (Capability::ImageIn, backend("Read")),
        (Capability::FileIn, backend("Read")),
        (Capability::WebSearch, backend("WebSearch")),
        (Capability::WebFetch, backend("WebFetch")),
        (Capability::Reasoning, NativeFact::yes(FactSource::Backend)),
    ]
}

/// The Google Vertex provider of the seed's Gemini models.
pub(in crate::mock) fn vertex() -> ProviderId { ProviderId::Hosted("google-vertex".into()) }

/// The Gemini Flash the mock's Auto picks to describe images and transcribe audio.
pub(in crate::mock) const GEMINI_FLASH: &str = "gemini-3.5-flash";
/// The image model the mock offers through `spawn_agent`.
pub(in crate::mock) const FLASH_IMAGE: &str = "gemini-3.1-flash-image";

/// `ListModels`; `extra` adds the showcase's models (the library agents use them). Capabilities as a daemon reports
/// them: Claude Code with its own Read, WebSearch and WebFetch; GPT-5 Codex reads images and PDFs; Gemini Flash
/// reads images, PDFs and audio and has structured output; the Flash Image model makes images and cannot use tools;
/// the mock's echo reads text only.
pub(super) fn models(extra: bool) -> Vec<ModelInfo> {
    let m = |provider: ProviderId, id: &str, name: &str, ctx: u32, reasoning: bool, caps: ModelCaps| ModelInfo {
        provider,
        id: id.into(),
        display_name: name.into(),
        context_window: ctx,
        supports_reasoning: reasoning,
        caps,
    };
    let chat = |input: &[&str], reasoning: bool| model_caps(input, TEXT, true, reasoning, &[]);
    let claude = || model_caps(TEXT_IMAGE_FILE, TEXT, true, true, &claude_code_facts());
    let price = |caps: ModelCaps, input: f64, output: f64| ModelCaps { price: Some(ModelPrice { input: Some(input), output: Some(output), cache_read: Some(input / 10.0) }), ..caps };
    let gemini = price(model_caps(EVERYTHING_IN, TEXT, true, true, &[(Capability::StructuredOutput, NativeFact::yes(FactSource::Override))]), 0.3, 2.5);
    let image = price(model_caps(TEXT_IMAGE, TEXT_IMAGE, false, false, &[]), 0.3, 30.0);
    let mut models = vec![
        m(ProviderId::OpenAi, "gpt-5-codex", "GPT-5 Codex", 272_000, true, chat(TEXT_IMAGE_FILE, true)),
        m(ProviderId::OpenAi, "gpt-5", "GPT-5", 272_000, true, chat(TEXT_IMAGE_FILE, true)),
        m(ProviderId::Xai, "grok-code-fast-1", "Grok Code Fast", 256_000, true, chat(TEXT, true)),
        m(ProviderId::Xai, "grok-4", "Grok 4", 256_000, true, chat(TEXT_IMAGE, true)),
        m(ProviderId::ClaudeCode, "sonnet", "Claude Sonnet (Claude Code)", 200_000, true, claude()),
        m(ProviderId::ClaudeCode, "opus", "Claude Opus (Claude Code)", 200_000, true, claude()),
        m(ProviderId::Custom("mock".into()), "echo", "Mock echo", 32_000, false, model_caps(TEXT, TEXT, true, false, &[])),
        m(vertex(), GEMINI_FLASH, "Gemini 3.5 Flash", 1_048_576, true, gemini),
        m(vertex(), FLASH_IMAGE, "Gemini 3.1 Flash Image", 65_536, false, image),
    ];
    if extra {
        models.insert(0, m(ProviderId::OpenAi, "gpt-6.3-astra", "GPT-6.3 Astra", 272_000, true, chat(TEXT_IMAGE_FILE, true)));
        let claude_at = models.iter().position(|m| m.provider == ProviderId::ClaudeCode).unwrap_or(models.len());
        models.insert(claude_at, m(ProviderId::ClaudeCode, "opus-5.5", "Claude Opus 5.5 (Claude Code)", 200_000, true, claude()));
    }
    models
}
