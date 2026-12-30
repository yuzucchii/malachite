//! The stable Malachite tool set (also exported over MCP to Claude Code).

use crate::env::{new_permission_request, AgentCtx, AgentEnv, CodeQuery, DelegateRequest, ExecRequest, PermissionPeek, ReplyState, ToolReply};
use mlc_protocol::plural;
use mlc_protocol::skills::hold;
use mlc_protocol::{
    Attachment, Author, ChangesetInfo, ChannelId, ChannelKind, Event, FileChangeKind, Message, MessageStatus, Part,
    PermissionMode, PermissionRequest, PermissionResolution, PermissionSubject, PolicyDecision, Room, ThreadId,
    ToolDef, ToolOutput,
};
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

/// The tools answered by a language server.
pub const LSP_TOOLS: &[&str] = &["code_diagnostics", "code_definition", "code_references", "code_hover"];

/// Every tool name, in a stable order.
pub const ALL_TOOLS: &[&str] = &[
    "read_file", "write_file", "edit_file", "delete_file", "list_dir", "bash", "run_code", "stop_process", "search_symbols", "grep", "repo_map",
    "outline", "list_channels", "read_channel", "post_message", "send_files", "commit", "vcs_status", "vcs_diff", "stage_ui_build",
    "finish_task", "delegate",
    // memory (docs/specs/memory-retrieval.md)
    "memory_search", "memory_get", "memory_write",
    // merging and settling what waits (`merge::MERGE_TOOLS`)
    "merge_branch", "merge_conflicts", "show_version", "resolve_conflict", "finish_merge",
    // agents that spawn agents (`spawn::SPAWN_TOOLS`) and the web (`web::WEB_TOOLS`)
    "spawn_agent", "ask_child", "list_children", "fire_child", "web_search", "web_fetch",
    // workflows: phases of focused agents (`workflow::WORKFLOW_TOOLS`)
    "run_workflow", "steer_workflow", "workflow_status", "cancel_workflow",
    // skills, plans and questions, media out (docs/specs/skills.md; `crate::SKILL_TOOLS` / `DECISION_TOOLS` / `MEDIA_TOOLS`)
    "skill_install", "skill_list", "skill_load", "skill_run", "submit_plan", "ask_user", "send_media", "convert_media",
    "remove_background",
    // goals (docs/specs/autonomy.md §3.3; `goal::GOAL_TOOLS`), offered only to an agent with an active goal
    "goal_done",
    // language servers (docs/specs/lsp.md), offered only in a Rust or Swift project
    "code_diagnostics", "code_definition", "code_references", "code_hover",
];

/// The memory tools, offered only when [`AgentEnv::has_memory`].
pub const MEMORY_TOOLS: &[&str] = &["memory_search", "memory_get", "memory_write"];

/// Tools offered to external agents (Claude Code has its own file/shell tools,
/// but `rm` is locked so `delete_file` is included). `delegate` is not
/// offered: Claude Code has its own sub-agents. `read_file` is there for what
/// its own Read cannot open (attachment handles, audio, office files): a helper
/// reads those ([`EXTERNAL_READ_FILE`]).
pub const EXTERNAL_TOOLS: &[&str] = &[
    "read_file", "delete_file", "run_code", "stop_process", "search_symbols", "grep", "repo_map", "outline", "list_channels", "read_channel", "post_message", "send_files",
    "commit", "vcs_status", "vcs_diff", "stage_ui_build", "finish_task",
    "memory_search", "memory_get", "memory_write",
    "merge_branch", "merge_conflicts", "show_version", "resolve_conflict", "finish_merge",
    "spawn_agent", "ask_child", "list_children", "fire_child", "web_search", "web_fetch",
    "run_workflow", "steer_workflow", "workflow_status", "cancel_workflow",
    "skill_install", "skill_list", "skill_load", "skill_run", "submit_plan", "ask_user", "send_media", "convert_media",
    "remove_background",
    "goal_done",
    "code_diagnostics", "code_definition", "code_references", "code_hover",
];

/// `run_code`: programs in a scratchpad.
mod code;
pub use code::{SCRATCH_CODE_DIR, SCRATCH_DIR};
/// `stop_process`: programs the agent left running.
mod process;
/// `send_files`: files and folders for another agent (docs/specs/agentic-ui.md).
mod send_files;
/// Merging tools (`docs/VCS_FINGERPRINT_PLAN.md` §6).
mod merge;

/// Agents that spawn agents (docs/specs/providers.md §8).
mod spawn;
/// Web search and page reading (docs/specs/providers.md §10).
mod web;
/// Phases of focused agents (`mlc_protocol::workflow`).
mod workflow;
/// `finish_task` of a workflow's agent: findings, answers and lists as data.
mod finish;
/// Skills of the agent's own shelf (docs/specs/skills.md).
mod skills;
pub use skills::untrusted_skill_content;
/// `submit_plan` and `ask_user`: plans and questions for the owner (docs/specs/skills.md section 8).
mod plan;
/// `send_media`, `convert_media` (docs/specs/skills.md section 11) and `remove_background`.
mod media;
/// `goal_done`: the worker closes its goal (docs/specs/autonomy.md §3.3).
mod goal;
pub use goal::GOAL_TOOLS;
/// Images, PDFs, audio and attachments for the model: native, through a helper, or plainly not
/// (docs/specs/capabilities.md section 5).
pub(crate) mod perceive;

/// The Chordinator's tools (docs/specs/agentic-ui.md, Part 2).
mod coordinator;
pub use coordinator::COORDINATOR_TOOLS;
use coordinator::COORDINATOR_OFFERED;

/// The name Claude Code gives `finish_task` (MCP server `malachite`).
pub(crate) const EXTERNAL_FINISH_TASK: &str = "mcp__malachite__finish_task";

/// `read_file` as Claude Code is told about it: its own Read opens text (and images and PDFs when its model takes
/// them), so this one is for the rest.
const EXTERNAL_READ_FILE: &str = "Read an attachment by its handle (attachment:att_…), or a file your own Read cannot open for you (audio, office documents; images or PDFs when your Can line names this tool for them): a helper describes, extracts or transcribes it and says so. For text files, use your own Read.";

/// Max characters of a single tool result fed back to the model.
pub const MAX_TOOL_OUTPUT: usize = 30_000;
const DEFAULT_BASH_TIMEOUT_S: u64 = 120;
const MAX_BASH_TIMEOUT_S: u64 = 600;
/// Default / maximum `delegate` timeout (seconds).
pub(crate) const DEFAULT_DELEGATE_TIMEOUT_S: u64 = 600;
pub(crate) const MAX_DELEGATE_TIMEOUT_S: u64 = 1800;
const DEFAULT_READ_LINES: usize = 2000;
const MAX_LINE_CHARS: usize = 2000;

fn def(name: &str, description: &str, schema: Value) -> ToolDef {
    ToolDef { name: name.into(), description: description.into(), input_schema: schema }
}

fn obj(props: Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": props, "required": required, "additionalProperties": false })
}

/// JSON-schema tool definitions. `for_external`: only the collaboration,
/// index and VCS tools (for Claude Code agents).
pub fn tool_defs(for_external: bool) -> Vec<ToolDef> {
    let all = vec![
        def("read_file",
            "Read a file from your workspace, or an attachment by its handle (attachment:att_…). Text comes back as lines prefixed with their 1-based line number and a tab (the prefix is not part of the file); use offset/limit for large files. Images, PDFs, audio and office files are shown to you when your model takes them, else a helper describes, extracts or transcribes them and says so.",
            obj(json!({
                "path": {"type": "string", "description": "Path relative to your workspace root (absolute paths are allowed too), or an attachment handle like attachment:att_3f9a12bc45de."},
                "offset": {"type": "integer", "minimum": 1, "description": "First line to return (1-based). Default 1."},
                "limit": {"type": "integer", "minimum": 1, "description": "Max lines to return. Default 2000."},
                "question": {"type": "string", "description": "Image or audio read by a helper: what to look or listen for (\"the error text in the dialog\"). Default: a full description."},
                "pages": {"type": "string", "description": "PDF: the pages to read, like \"3\", \"1-5\" or \"1-3, 8\". Default: from the start."}
            }), &["path"])),
        def("write_file",
            "Create or overwrite a file in your workspace with the given full content. Parent directories are created. Prefer edit_file for small changes to existing files.",
            obj(json!({
                "path": {"type": "string", "description": "Path relative to your workspace root."},
                "content": {"type": "string", "description": "Complete new file content."}
            }), &["path", "content"])),
        def("edit_file",
            "Replace an exact snippet in a file. old_string must match the file exactly (whitespace included, no line-number prefixes) and be unique unless replace_all is true. Read the file first.",
            obj(json!({
                "path": {"type": "string"},
                "old_string": {"type": "string", "description": "Exact text to replace."},
                "new_string": {"type": "string", "description": "Replacement text."},
                "replace_all": {"type": "boolean", "description": "Replace every occurrence. Default false."}
            }), &["path", "old_string", "new_string"])),
        def("delete_file",
            "Delete a file from your workspace through the VCS (undoable). This is the only way to delete files: rm and similar commands are blocked.",
            obj(json!({ "path": {"type": "string", "description": "Path relative to your workspace root."} }), &["path"])),
        def("list_dir",
            "List a directory of your workspace (non-recursive). Directories end with '/'. Use repo_map for a project overview.",
            obj(json!({ "path": {"type": "string", "description": "Directory relative to the workspace root. Default '.'."} }), &[])),
        def("bash",
            "Run a shell command (bash -lc) in your workspace, sandboxed and checked by policy. Risky commands wait for the user's approval; blocked ones (rm, sudo, kill, …) are always refused, with what to do instead. Scripts go through run_code: here, inline code (`python -c`, here-docs), `eval` and a program the policy cannot name (`\"$X\"`, with `X` not set in the same command) may wait for approval. Returns stdout, stderr and the exit code; long output is cut, so filter it (`| tail -n 40`, `grep`). A background process whose output is not redirected to a file stops when the command ends: start a dev server and use it in the same command, or stop it later with stop_process.",
            obj(json!({
                "command": {"type": "string", "description": "The command line."},
                "cwd": {"type": "string", "description": "Working directory relative to the workspace root. Default '.'."},
                "timeout_secs": {"type": "integer", "minimum": 1, "maximum": MAX_BASH_TIMEOUT_S, "description": "Timeout in seconds. Default 120."}
            }), &["command"])),
        code::def_run_code(),
        process::def_stop_process(),
        def("search_symbols",
            "Fuzzy-search code symbols (functions, types, methods…) in the project index. Returns path:line, kind and signature.",
            obj(json!({
                "query": {"type": "string"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 200, "description": "Default 30."}
            }), &["query"])),
        def("grep",
            "Regex search over the project's file contents. Returns path:line: text.",
            obj(json!({
                "pattern": {"type": "string", "description": "Regular expression (Rust regex syntax)."},
                "limit": {"type": "integer", "minimum": 1, "maximum": 500, "description": "Default 100."}
            }), &["pattern"])),
        def("repo_map",
            "Compact outline of the project (directory tree + top-level signatures), ranked by relevance to an optional focus query.",
            obj(json!({
                "focus": {"type": "string", "description": "What you are working on, to rank relevant files first."},
                "budget_tokens": {"type": "integer", "minimum": 200, "maximum": 16000, "description": "Default 2000."}
            }), &[])),
        def("outline",
            "List the symbols defined in one file (path relative to the project root) with their line numbers.",
            obj(json!({ "path": {"type": "string"} }), &["path"])),
        def("list_channels",
            "List the channels and forum posts of your category (project) and which agent lives in each. Use this to find sibling agents and coordinate.",
            obj(json!({}), &[])),
        def("read_channel",
            "Read recent messages of a channel or forum post in your category, for example to see what other agents are doing before you touch shared code.",
            obj(json!({
                "channel": {"type": "string", "description": "Channel name (with or without '#') or id. Omit for your own room."},
                "thread": {"type": "string", "description": "Forum post title or id (forum channels only)."},
                "limit": {"type": "integer", "minimum": 1, "maximum": 200, "description": "Default 30."},
                "ids": {"type": "boolean", "description": "Show message ids (e.g. to point a memory_write at them). Default false."}
            }), &[])),
        def("post_message",
            "Post a message to a channel or forum post of your category: announce a change, ask a sibling agent something concrete, hand off a result.",
            obj(json!({
                "channel": {"type": "string", "description": "Channel name or id. Omit for your own room."},
                "thread": {"type": "string", "description": "Forum post title or id (forum channels only)."},
                "text": {"type": "string", "description": "Markdown text."}
            }), &["text"])),
        def(send_files::SEND_FILES,
            "Send files or whole folders of your workspace to any agent of your project, with a line of text. It gets its own copy at once, without a commit or merge, and is told where; one that is busy or off finds them when it goes on.",
            obj(json!({
                "to": {"type": "string", "description": "The agent, as @name (list_channels shows who is there)."},
                "paths": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": mlc_protocol::files_sent::MAX_PATHS, "description": "Files and folders of your workspace. A folder goes whole."},
                "text": {"type": "string", "description": "What they are and what you want done with them."}
            }), &["to", "paths", "text"])),
        def("commit",
            "Commit all current changes of your workspace to your branch. Use a clear message: a short imperative summary line, then details if useful.",
            obj(json!({ "message": {"type": "string"} }), &["message"])),
        def("vcs_status",
            "Show uncommitted changes in your workspace (added/modified/removed files).",
            obj(json!({}), &[])),
        def("vcs_diff",
            "Show the unified diff of uncommitted changes, optionally for a single path.",
            obj(json!({ "path": {"type": "string"} }), &[])),
        def("stage_ui_build",
            "Hand a freshly built Malachite desktop UI binary (`malachite-ui`) to the human as a candidate build. Only for changes to Malachite's own UI: build it in your workspace, run the UI tests, then call this. The human sees an \"Apply new UI\" card and decides; nothing goes live without that click. Never launch, install or apply a UI build yourself.",
            obj(json!({
                "binary": {"type": "string", "description": "Path of the built binary: relative to your workspace root, or absolute inside your workspace or its cargo target dir ($CARGO_TARGET_DIR)."},
                "note": {"type": "string", "description": "One or two lines for the human: what changed and how you tested it."}
            }), &["binary"])),
        def("finish_task",
            "Call this once your current task is done: it commits any uncommitted work (using the summary as the commit message), posts the summary to your room and frees the task's temp files. You stay online for the next request; your workspace, branch and conversation stay. Do not call it while you are waiting for an answer from the human.",
            obj(json!({
                "summary": {"type": "string", "description": "What you did, how you verified it, and anything left to do (a few lines of markdown)."}
            }), &["summary"])),
        def("delegate",
            "Run a self-contained sub-task on a subscription CLI (e.g. claude) and return its final answer. The prompt must contain everything the sub-task needs (it does not see this conversation); the CLI works in your workspace. Never use it for code search: use search_symbols, grep, outline or repo_map instead.",
            obj(json!({
                "task": {"type": "string", "description": "The complete, self-contained task prompt."},
                "cli": {"type": "string", "description": "Which CLI to use. Default: the first available."},
                "timeout_s": {"type": "integer", "minimum": 1, "maximum": MAX_DELEGATE_TIMEOUT_S, "description": "Timeout in seconds. Default 600."}
            }), &["task"])),
        // ── memory (docs/specs/memory-retrieval.md) ──
        def("memory_search",
            "Search the project's memory (decisions, constraints, session summaries) plus the global tier. Fuzzy, ranked, at most 10 hits per query, each with a short snippet, where it came from, and whether the files it was pinned to changed since (stale). Pass several specific queries at once in `queries`. Records you already received this session come back as ids only; memory_get shows one in full.",
            obj(json!({
                "query": {"type": "string", "description": "What you are looking for: a few words, a tag or a path."},
                "queries": {"type": "array", "items": {"type": "string"}, "maxItems": 8, "description": "Several queries at once; results are grouped per query."},
                "limit": {"type": "integer", "minimum": 1, "maximum": 10, "description": "Hits per query. Default 10."},
                "current": {"type": "string", "description": "Id of the record you are working from (records linked to it rank higher). Default: the one you last fetched or wrote."}
            }), &[])),
        def("memory_get",
            "Read one memory record in full (body, pins, links, provenance, and the room messages it points at), for the hits of memory_search you need.",
            obj(json!({ "id": {"type": "string", "description": "Record id (mem_…)."} }), &["id"])),
        def("memory_write",
            "Record a decision, constraint or one-line session summary for later agents. Keep it short: a title and a few lines. It is saved with where it came from (you, this room, your current change, and the versions of the `paths` it is about, so readers can tell when it goes stale), and a human reviews it. For longer material use tier `unindexed`: a title plus the ids of existing room messages (`messages`; read_channel with ids=true shows them). It is never searched, only reached by id or through links, and needs no review.",
            obj(json!({
                "title": {"type": "string", "description": "One line."},
                "body": {"type": "string", "description": "A few lines: what and why."},
                "kind": {"type": "string", "enum": ["decision", "constraint", "session", "other"], "description": "Default other."},
                "tags": {"type": "array", "items": {"type": "string"}},
                "paths": {"type": "array", "items": {"type": "string"}, "description": "Project files this is about (relative paths, committed on your branch)."},
                "derived_from": {"type": "array", "items": {"type": "string"}, "description": "Ids of records this one refines or replaces."},
                "depends_on": {"type": "array", "items": {"type": "string"}, "description": "Ids of records this one relies on."},
                "messages": {"type": "array", "items": {"type": "string"}, "maxItems": 64, "description": "Ids (msg_…) of messages in this project's rooms the record points at. Required for tier unindexed."},
                "scope": {"type": "string", "enum": ["project", "global"], "description": "global = useful across projects: other projects see it once a human accepted it. A global record pins no paths and links only to global records. Default project."},
                "tier": {"type": "string", "enum": ["searchable", "unindexed"], "description": "Default searchable."}
            }), &["title"])),
    ];
    let mut all = all;
    all.extend(merge::defs());
    all.extend(spawn::defs());
    all.extend(web::defs());
    all.extend(workflow::defs());
    all.extend(skills::defs());
    all.extend(plan::defs());
    all.extend(media::defs());
    all.extend(goal::defs());
    let file = json!({"type": "string", "description": "A .rs or .swift file of your workspace."});
    all.push(def("code_diagnostics",
        "Errors and warnings of one Rust or Swift file, from its language server (rust-analyzer with cargo check, or sourcekit-lsp). Use it after editing, before a full build. The first call in a project can take minutes.",
        obj(json!({ "path": file.clone() }), &["path"])));
    let at = |name: &str, what: &str| {
        def(name, what, obj(json!({
            "path": file.clone(),
            "line": {"type": "integer", "minimum": 1, "description": "The line the symbol is on (1-based)."},
            "symbol": {"type": "string", "description": "The name as written on that line."},
        }), &["path", "line", "symbol"]))
    };
    all.push(at("code_definition", "Where a symbol used in a Rust or Swift file is defined (resolved by the language server, unlike a text search)."));
    all.push(at("code_references", "Every use of a symbol in the project, resolved by the language server."));
    all.push(at("code_hover", "The type, signature and documentation of a symbol, from the language server."));
    if for_external {
        all.into_iter()
            .filter(|d| EXTERNAL_TOOLS.contains(&d.name.as_str()))
            .map(|mut d| {
                if d.name == "read_file" {
                    d.description = EXTERNAL_READ_FILE.into();
                }
                d
            })
            .collect()
    } else {
        all
    }
}

/// [`tool_defs`] for one agent: `delegate` is only listed when the env has
/// subscription CLIs ([`AgentEnv::delegates`]), and then names them.
pub fn agent_tool_defs(env: &dyn AgentEnv, for_external: bool) -> Vec<ToolDef> {
    let clis = env.delegates();
    tool_defs(for_external)
        .into_iter()
        .filter(|d| env.has_memory() || !MEMORY_TOOLS.contains(&d.name.as_str()))
        .filter(|d| env.spawn_enabled() || !(spawn::SPAWN_TOOLS.contains(&d.name.as_str()) || workflow::WORKFLOW_TOOLS.contains(&d.name.as_str())))
        .filter(|d| web_offered(env, &d.name))
        .filter(|d| env.skills_enabled() || !crate::SKILL_TOOLS.contains(&d.name.as_str()))
        .filter(|d| env.decisions_enabled() || !crate::DECISION_TOOLS.contains(&d.name.as_str()))
        .filter(|d| env.media_enabled() || !crate::MEDIA_TOOLS.contains(&d.name.as_str()))
        .filter_map(|mut d| {
            if d.name == "ask_user" {
                plan::narrow_ask_user(&mut d, env.form_tier());
                return Some(d);
            }
            if d.name != "delegate" {
                return Some(d);
            }
            if clis.is_empty() {
                return None;
            }
            d.input_schema["properties"]["cli"]["enum"] = json!(clis);
            d.description.push_str(&format!(" Available: {}.", clis.join(", ")));
            Some(d)
        })
        .collect()
}

/// The tools one agent is offered: [`agent_tool_defs`] for workers; for the
/// built-in Chordinator ([`crate::prompt::is_coordinator`]) its coordination
/// tools plus rooms and memory, and no worker tools (same set for the chat
/// loop and over MCP).
pub fn agent_tool_defs_for(env: &dyn AgentEnv, ctx: &AgentCtx, for_external: bool) -> Vec<ToolDef> {
    if !crate::prompt::is_coordinator(ctx) {
        // `goal_done` only while the agent has an active goal (docs/specs/autonomy.md §3.3). The env answers that
        // without waiting; one that would wait is taken as "has a goal" (running it without one says so).
        let has_goal = futures::FutureExt::now_or_never(goal::offered(env, ctx)).unwrap_or(true);
        // The workflow tools only where they work: an agent on Pragma (docs/specs/pragma.md §3).
        let workflows = env.workflows_offered(ctx);
        let languages = env.language_servers(ctx);
        // An agent of a workflow reports findings, answers and lists as data.
        let form = env.task_form(ctx);
        let mut defs: Vec<ToolDef> = agent_tool_defs(env, for_external)
            .into_iter()
            .filter(|d| has_goal || !GOAL_TOOLS.contains(&d.name.as_str()))
            .filter(|d| workflows || !workflow::WORKFLOW_TOOLS.contains(&d.name.as_str()))
            .filter(|d| languages || !LSP_TOOLS.contains(&d.name.as_str()))
            .map(|d| match &form {
                Some(f) if d.name == "finish_task" => finish::def_for(f),
                _ => d,
            })
            .collect();
        defs.extend(env.external_tools(ctx));
        return defs;
    }
    let mut defs: Vec<ToolDef> = tool_defs(false)
        .into_iter()
        .filter(|d| COORDINATOR_OFFERED.contains(&d.name.as_str()))
        .filter(|d| env.has_memory() || !MEMORY_TOOLS.contains(&d.name.as_str()))
        .filter(|d| env.spawn_enabled() || !spawn::SPAWN_TOOLS.contains(&d.name.as_str()))
        .collect();
    defs.extend(coordinator::defs());
    defs
}

/// `web_search` / `web_fetch` are listed only when the env has something to answer them.
fn web_offered(env: &dyn AgentEnv, name: &str) -> bool {
    let w = env.web_tools();
    match name {
        "web_search" => w.search,
        "web_fetch" => w.fetch,
        _ => true,
    }
}

/// Hooks so the agent actor can show permission prompts inside its message.
pub(crate) trait PermissionUi: Send {
    fn requested(&mut self, req: &PermissionRequest);
    fn resolved(&mut self, req: &PermissionRequest);
}

/// Reborrow an optional UI hook for a nested call (shortens the object lifetime).
fn reborrow<'b>(ui: &'b mut Option<&mut dyn PermissionUi>) -> Option<&'b mut dyn PermissionUi> {
    match ui {
        Some(u) => Some(&mut **u),
        None => None,
    }
}

/// Result of one tool execution.
pub(crate) struct ToolRun {
    pub output: ToolOutput,
    /// Set when the tool created a changeset.
    pub commit: Option<ChangesetInfo>,
    /// Set by a successful `finish_task`: the agent's summary.
    pub finish: Option<String>,
    /// How a skill, plan, ask or media tool ended (`Done` for every other tool). `Held` and `Denied` count toward the
    /// retry stop (docs/specs/skills.md section 7.4).
    pub state: ReplyState,
    /// Files the tool stored for the chat (`send_media`, `convert_media`).
    pub attachments: Vec<Attachment>,
    /// Parts for the turn's message, in order, pushed right after the result: the caption and the attachments, and
    /// the `Part::Decision` of a card the call created.
    pub parts: Vec<Part>,
    /// Files the model reads itself (`read_file` of an image or PDF on a model that takes them): the chat loop puts
    /// them in the request right after the result (docs/specs/capabilities.md section 5).
    pub media: Vec<mlc_llm::MediaInput>,
}

impl ToolRun {
    fn new(output: String, is_error: bool) -> ToolRun {
        let state = if is_error { ReplyState::Error } else { ReplyState::Done };
        ToolRun { output: ToolOutput { output: truncate(output), is_error }, commit: None, finish: None, state, attachments: vec![], parts: vec![], media: vec![] }
    }

    /// A reply of the skill, plan, ask or media methods as a tool result. A held reply always starts with `HELD:` and a
    /// denied one with `DENIED:` (the env should use `hold::held_message` / `denied_message`; this makes it certain, so
    /// the retry counter and the owner-facing text never depend on the env's wording).
    pub(crate) fn from_reply(r: ToolReply) -> ToolRun {
        let text = match r.state {
            ReplyState::Held if !r.text.trim_start().starts_with(hold::HELD_PREFIX) => format!("{} {}", hold::HELD_PREFIX, r.text.trim_start()),
            ReplyState::Denied if !r.text.trim_start().starts_with(hold::DENIED_PREFIX) => format!("{} {}", hold::DENIED_PREFIX, r.text.trim_start()),
            _ => r.text,
        };
        let is_error = matches!(r.state, ReplyState::Error | ReplyState::Denied);
        let mut run = ToolRun::new(text, is_error);
        run.state = r.state;
        run.attachments = r.attachments;
        run.parts = r.parts;
        run.media = r.media;
        run
    }
}

fn ok(s: impl Into<String>) -> ToolRun { ToolRun::new(s.into(), false) }
fn err(s: impl Into<String>) -> ToolRun { ToolRun::new(s.into(), true) }

/// Keep head and tail of an over-long output.
pub fn truncate(s: String) -> String {
    if s.len() <= MAX_TOOL_OUTPUT { return s; }
    let half = MAX_TOOL_OUTPUT / 2;
    let mut head_end = half;
    while !s.is_char_boundary(head_end) { head_end -= 1; }
    let mut tail_start = s.len() - half;
    while !s.is_char_boundary(tail_start) { tail_start += 1; }
    format!("{}\n\n… [{} bytes omitted] …\n\n{}", &s[..head_end], tail_start - head_end, &s[tail_start..])
}

/// Execute a tool for an agent and return its output.
///
/// This is what the daemon calls for `Request::InvokeTool` (Claude Code
/// agents over MCP). Permission prompts go straight to
/// [`AgentEnv::request_permission`]; a successful `commit` emits
/// `Event::Committed`.
///
/// `finish_task` commits and answers here, but ending the agent is the
/// actor's job: the external loop sees the (successful) call in the
/// backend's event stream and finishes the agent once the turn is over.
pub async fn invoke_tool(env: &dyn AgentEnv, ctx: &AgentCtx, name: &str, input: Value) -> ToolOutput {
    run_tool(env, ctx, name, input, None).await.output
}

/// Everything one tool call produced, for callers that need more than the text (the daemon's `InvokeTool` handler
/// for Claude Code agents, which posts `parts` itself because no writer of this crate owns their message).
#[derive(Clone, Debug)]
pub struct ToolInvocation {
    pub output: ToolOutput,
    /// How the call ended (`Held` and `Denied` are not errors of the tool, the owner has to decide).
    pub state: ReplyState,
    /// Files stored for the chat (`send_media`, `convert_media`).
    pub attachments: Vec<Attachment>,
    /// Parts for a message of the agent, in order: caption, attachments, `Part::Decision` of a card.
    pub parts: Vec<Part>,
}

/// [`invoke_tool`] with the state, attachments and message parts of the call.
pub async fn invoke_tool_full(env: &dyn AgentEnv, ctx: &AgentCtx, name: &str, input: Value) -> ToolInvocation {
    let r = run_tool(env, ctx, name, input, None).await;
    ToolInvocation { output: r.output, state: r.state, attachments: r.attachments, parts: r.parts }
}

pub(crate) async fn run_tool(
    env: &dyn AgentEnv,
    ctx: &AgentCtx,
    name: &str,
    input: Value,
    ui: Option<&mut dyn PermissionUi>,
) -> ToolRun {
    let input = if input.is_null() { json!({}) } else { input };
    let coordinator = crate::prompt::is_coordinator(ctx);
    if coordinator && !COORDINATOR_OFFERED.contains(&name) {
        return err(format!("`{name}` is a worker tool: @chordinator coordinates. Hand the work to an agent with assign_task."));
    }
    if !coordinator && COORDINATOR_TOOLS.contains(&name) {
        return err(format!("`{name}` is only available to @chordinator"));
    }
    let group_off = (crate::SKILL_TOOLS.contains(&name) && !env.skills_enabled())
        || (crate::DECISION_TOOLS.contains(&name) && !env.decisions_enabled())
        || (crate::MEDIA_TOOLS.contains(&name) && !env.media_enabled());
    if group_off {
        return err(format!("`{name}` is not available here"));
    }
    let r = match name {
        "read_file" => read_file(env, ctx, &input).await,
        "write_file" => write_file(env, ctx, &input, ui).await,
        "edit_file" => edit_file(env, ctx, &input, ui).await,
        "delete_file" => delete_file(env, ctx, &input, ui).await,
        "list_dir" => list_dir(env, ctx, &input).await,
        "bash" => bash(env, ctx, &input, ui).await,
        code::RUN_CODE => code::run_code(env, ctx, &input, ui).await,
        "search_symbols" => search_symbols(env, ctx, &input).await,
        "grep" => grep(env, ctx, &input).await,
        "repo_map" => repo_map(env, ctx, &input).await,
        "outline" => outline(env, ctx, &input).await,
        n if LSP_TOOLS.contains(&n) => code_query(env, ctx, n, &input).await,
        "list_channels" => list_channels(env, ctx).await,
        "read_channel" => read_channel(env, ctx, &input).await,
        "post_message" => post_message(env, ctx, &input).await,
        "stop_process" => process::run(env, ctx, &input).await,
        send_files::SEND_FILES => send_files::run(env, ctx, &input).await,
        "commit" => commit(env, ctx, &input).await,
        "vcs_status" => vcs_status(env, ctx).await,
        "vcs_diff" => vcs_diff(env, ctx, &input).await,
        "stage_ui_build" => stage_ui_build(env, ctx, &input, ui).await,
        "finish_task" => finish_task(env, ctx, &input).await,
        "delegate" => delegate(env, ctx, &input, ui).await,
        "memory_search" => memory_search(env, ctx, &input).await,
        "memory_get" => memory_get(env, ctx, &input).await,
        "memory_write" => memory_write(env, ctx, &input).await,
        other if COORDINATOR_TOOLS.contains(&other) => coordinator::run(env, ctx, other, &input, ui).await,
        other if spawn::SPAWN_TOOLS.contains(&other) => spawn::run(env, ctx, other, &input).await,
        other if web::WEB_TOOLS.contains(&other) => web::run(env, ctx, other, &input).await,
        other if workflow::WORKFLOW_TOOLS.contains(&other) => workflow::run(env, ctx, other, &input).await,
        other if crate::SKILL_TOOLS.contains(&other) => skills::run(env, ctx, other, &input).await,
        other if crate::DECISION_TOOLS.contains(&other) => plan::run(env, ctx, other, &input).await,
        other if crate::MEDIA_TOOLS.contains(&other) => media::run(env, ctx, other, &input).await,
        other if GOAL_TOOLS.contains(&other) => goal::run(env, ctx, other, &input).await,
        other if merge::MERGE_TOOLS.contains(&other) => match merge::run(env, ctx, other, &input, ui).await {
            Some(r) => r,
            None => Err(format!("unknown tool `{other}`")),
        },
        // No built-in name has `__`: these are the tools of the owner's MCP servers.
        other if other.contains("__") && !coordinator => external(env, ctx, other, &input, ui).await,
        other => Err(format!("unknown tool `{other}`. Available: {}", ALL_TOOLS.join(", "))),
    };
    match r {
        Ok(run) => run,
        Err(e) => err(e),
    }
}

type TResult = Result<ToolRun, String>;

// ───────────────────────────── input helpers ────────────────────────────────

fn s_arg<'a>(input: &'a Value, key: &str) -> Result<&'a str, String> {
    input.get(key).and_then(Value::as_str).ok_or_else(|| format!("missing required string argument `{key}`"))
}
fn opt_s<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty())
}
fn opt_u(input: &Value, key: &str) -> Option<u64> {
    input.get(key).and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.max(0.0) as u64)).or_else(|| v.as_str().and_then(|s| s.parse().ok())))
}

/// A path resolved against the workdir.
pub(crate) struct Resolved {
    pub abs: PathBuf,
    /// Workdir-relative path with `/` separators, if inside the workdir.
    pub rel: Option<String>,
}

/// Lexically resolve `p` against `workdir` (no filesystem access).
pub(crate) fn resolve_path(workdir: &Path, p: &str) -> Result<Resolved, String> {
    let p = p.trim();
    let joined = if p.is_empty() { workdir.to_path_buf() } else if Path::new(p).is_absolute() { PathBuf::from(p) } else { workdir.join(p) };
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::ParentDir => {
                if !out.pop() { return Err(format!("invalid path `{p}`")); }
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    let rel = out.strip_prefix(workdir).ok().map(|r| {
        r.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/")
    });
    Ok(Resolved { abs: out, rel })
}

/// Credential locations, checked on both the lexical and the symlink-resolved path.
fn is_secret_path(p: &Path) -> bool {
    is_secret_lexical(p) || is_secret_lexical(&crate::env::fs::real_path(p))
}

fn is_secret_lexical(p: &Path) -> bool {
    let s = p.to_string_lossy();
    [".ssh", ".aws", ".gnupg"].iter().any(|d| p.components().any(|c| c.as_os_str() == *d)) || s.contains("Library/Keychains")
}

/// Allow / deny / ask the human. `Ok(())` means go ahead.
async fn authorize(
    env: &dyn AgentEnv,
    ctx: &AgentCtx,
    decision: PolicyDecision,
    subject: PermissionSubject,
    ui: Option<&mut dyn PermissionUi>,
) -> Result<(), String> {
    match decision {
        PolicyDecision::Allow => Ok(()),
        PolicyDecision::Deny { reason } => Err(deny_text(&subject, &reason)),
        PolicyDecision::Ask { reason, signature } => {
            // The owner already said no to this exact request: answer at once, no second card (anti-loop,
            // docs/specs/skills.md section 7). The same request already waiting on a card is joined, not repeated.
            let peek = env.peek_permission(ctx, &signature, &subject).await;
            if let PermissionPeek::Denied(why) = &peek {
                return Err(hold::denied_message(&describe_subject(&subject, &signature), why.as_deref()));
            }
            let joined = matches!(peek, PermissionPeek::Pending(_));
            let mut req = new_permission_request(ctx, subject, reason, signature);
            let mut ui = ui;
            if !joined && let Some(ui) = reborrow(&mut ui) { ui.requested(&req); }
            let resolution = env.request_permission(req.clone()).await;
            req.resolution = resolution.clone();
            if !joined && let Some(ui) = reborrow(&mut ui) { ui.resolved(&req); }
            match resolution {
                PermissionResolution::Allowed { .. } => Ok(()),
                PermissionResolution::Denied { reason } => Err(match reason {
                    // Still waiting after `approvals.detach_after` (HELD), or decided by the approval timeout: the
                    // daemon's text is the whole answer (docs/specs/autonomy.md §5.3, §5.4).
                    Some(r) if r.trim_start().starts_with(hold::HELD_PREFIX) || r.starts_with(TIMEOUT_PREFIX) => r,
                    Some(r) if !r.trim().is_empty() => format!("The user denied this action: {r}"),
                    _ => "The user denied this action. Do not retry it; choose another approach or ask the user.".to_string(),
                }),
                PermissionResolution::Pending => Err("Permission request was not answered.".into()),
            }
        }
    }
}

/// How an approval decided by the timeout starts (`mlc_protocol::decision::timeout_text::decided`).
const TIMEOUT_PREFIX: &str = "The owner didn't answer within ";

/// What the agent is told for a hard deny: one line, "`kill` is blocked here. Instead: …" (docs/specs/autonomy.md
/// §4.3). The policy folds that line into the reason; a reason without it about a default-blocked program gets it
/// here from the shared table; any other reason is said as it is.
fn deny_text(subject: &PermissionSubject, reason: &str) -> String {
    if reason.contains(" is blocked here") {
        return reason.to_string();
    }
    if let PermissionSubject::Command { command, .. } = subject
        && let Some(program) = command.split_whitespace().find(|w| !w.contains('='))
        && let Some(lock) = mlc_protocol::locks::default_lock(mlc_protocol::locks::program_name(program))
    {
        return mlc_protocol::locks::deny_line(program, lock.instead);
    }
    format!("Blocked by policy (this can't be approved): {reason}")
}

/// A short phrase for what a permission request is about, for the `DENIED:` text.
fn describe_subject(subject: &PermissionSubject, signature: &str) -> String {
    let cut = |s: &str| -> String { s.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(80).collect() };
    match subject {
        PermissionSubject::Command { command, .. } if !command.trim().is_empty() => format!("the command `{}`", cut(command)),
        PermissionSubject::WriteOutside { path } => format!("writing `{}`", cut(&path.to_string_lossy())),
        PermissionSubject::Network { host } => format!("network access to `{}`", cut(host)),
        PermissionSubject::Tool { name, .. } if !name.trim().is_empty() => format!("the tool `{}`", cut(name)),
        _ => format!("`{}`", cut(signature)),
    }
}

/// Write gate: read-only mode asks, then the path policy. Answers the place that was judged and shown, without links in it:
/// that is where the file is written, whatever `abs` leads to by then.
async fn authorize_write(
    env: &dyn AgentEnv,
    ctx: &AgentCtx,
    tool: &str,
    input: &Value,
    abs: &Path,
    mut ui: Option<&mut dyn PermissionUi>,
) -> Result<PathBuf, String> {
    if ctx.mode == PermissionMode::ReadOnly {
        authorize(
            env,
            ctx,
            PolicyDecision::Ask { reason: "agent is in read-only mode".into(), signature: tool.to_string() },
            PermissionSubject::Tool { name: tool.to_string(), input: input.clone() },
            reborrow(&mut ui),
        )
        .await?;
    }
    authorize_place(env, ctx, abs, ui).await
}

/// The path policy of [`authorize_write`].
async fn authorize_place(env: &dyn AgentEnv, ctx: &AgentCtx, abs: &Path, ui: Option<&mut dyn PermissionUi>) -> Result<PathBuf, String> {
    // Show the human where the write really lands (through symlinks).
    let real = crate::env::fs::real_path(abs);
    let mut decision = env.check_write(ctx, abs).await;
    // A link may be put elsewhere between the two looks at it: the place itself has to pass too.
    if real != abs && !matches!(decision, PolicyDecision::Deny { .. }) {
        match env.check_write(ctx, &real).await {
            PolicyDecision::Allow => {}
            stricter => decision = stricter,
        }
    }
    authorize(env, ctx, decision, PermissionSubject::WriteOutside { path: real.clone() }, ui).await?;
    Ok(real)
}

// ──────────────────────────────── file tools ────────────────────────────────

/// `read_file` of a file that is not text. An image says so, and how to get it looked at: the tool answers text only,
/// and text-only models were seen "reading" their screenshots and guessing. `delegate` runs a CLI (claude) whose own
/// file reader shows it images.
fn binary_answer(bytes: &[u8], path: &str, delegates: &[String]) -> String {
    let kind = match bytes {
        [0x89, b'P', b'N', b'G', ..] => "PNG",
        [0xFF, 0xD8, 0xFF, ..] => "JPEG",
        [b'G', b'I', b'F', b'8', ..] => "GIF",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "WebP",
        _ => return format!("(binary file, {} bytes)", bytes.len()),
    };
    let size = match bytes.get(12..24) {
        Some([b'I', b'H', b'D', b'R', w @ .., h0, h1, h2, h3]) if kind == "PNG" => {
            format!(", {}x{}", u32::from_be_bytes([w[0], w[1], w[2], w[3]]), u32::from_be_bytes([*h0, *h1, *h2, *h3]))
        }
        _ => String::new(),
    };
    let look = match delegates.first() {
        Some(cli) => format!("if you have the `delegate` tool, have {cli} describe it (give the path `{path}` and what to check); else "),
        None => String::new(),
    };
    format!(
        "({kind} image{size}, {} bytes. read_file returns text only, so you cannot see this image. To learn what it shows: {look}check pixels with a script, or `send_media` it and ask the owner.)",
        bytes.len()
    )
}

async fn read_file(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let path = s_arg(input, "path")?;
    if let Some(run) = perceive::read_attachment(env, ctx, path, input).await {
        return run;
    }
    let r = resolve_path(&ctx.workdir, path)?;
    if is_secret_path(&r.abs) { return Err(format!("reading {} is not allowed", r.abs.display())); }
    // A file nothing here reads whole is refused before its bytes are read.
    if let Some(size) = env.fs_size(ctx, &r.abs).await
        && let Some(why) = perceive::too_big(path, size)
    {
        return Err(why);
    }
    let bytes = env.fs_read(ctx, &r.abs).await.map_err(|e| format!("{e:#}"))?;
    let name = r.abs.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.to_string());
    perceive::read_bytes(env, ctx, path, &name, None, bytes, input).await
}

/// A text file as numbered lines, from `offset` (1-based), at most `limit` lines.
fn text_answer(text: &str, input: &Value) -> TResult {
    if text.is_empty() { return Ok(ok("(empty file)")); }
    let offset = opt_u(input, "offset").unwrap_or(1).max(1) as usize;
    let limit = opt_u(input, "limit").map(|l| l as usize).unwrap_or(DEFAULT_READ_LINES).max(1);
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    if offset > total { return Err(format!("offset {offset} is past the end of the file ({})", plural(total, "line"))); }
    let end = (offset - 1 + limit).min(total);
    let mut out = String::with_capacity(text.len().min(MAX_TOOL_OUTPUT) + 64);
    for (i, line) in lines[offset - 1..end].iter().enumerate() {
        let line = if line.len() > MAX_LINE_CHARS {
            let mut cut = MAX_LINE_CHARS;
            while !line.is_char_boundary(cut) { cut -= 1; }
            format!("{}… [line truncated]", &line[..cut])
        } else {
            line.to_string()
        };
        out.push_str(&format!("{:>6}\t{}\n", offset + i, line));
    }
    if end < total {
        out.push_str(&format!("… ({} more lines; continue with offset={})\n", total - end, end + 1));
    }
    Ok(ok(out))
}

async fn write_file(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value, ui: Option<&mut dyn PermissionUi>) -> TResult {
    let path = s_arg(input, "path")?;
    let content = s_arg(input, "content")?;
    let r = resolve_path(&ctx.workdir, path)?;
    let real = authorize_write(env, ctx, "write_file", input, &r.abs, ui).await?;
    let existed = env.fs_read(ctx, &real).await.is_ok();
    env.fs_write(ctx, &real, content.as_bytes()).await.map_err(|e| format!("{e:#}"))?;
    let shown = r.rel.clone().unwrap_or_else(|| r.abs.display().to_string());
    let unrecorded = unrecorded_note(env, ctx, r.rel.as_deref()).await;
    Ok(ok(format!("{} {} ({}, {}){unrecorded}", if existed { "Overwrote" } else { "Created" }, shown, plural(content.len(), "byte"), plural(content.lines().count(), "line"))))
}

/// What a write to a file no commit records has to say: the agent would take it for part of its result.
async fn unrecorded_note(env: &dyn AgentEnv, ctx: &AgentCtx, rel: Option<&str>) -> &'static str {
    match rel {
        Some(rel) if env.is_unrecorded(ctx, rel).await => {
            ". Note: the project's ignore files leave this path out, so no commit records it and nobody else gets it. If it is part of your result, write it to a path that is not ignored"
        }
        _ => "",
    }
}

async fn edit_file(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value, ui: Option<&mut dyn PermissionUi>) -> TResult {
    let path = s_arg(input, "path")?;
    let old = s_arg(input, "old_string")?;
    let new = s_arg(input, "new_string")?;
    let all = input.get("replace_all").and_then(Value::as_bool).unwrap_or(false);
    if old.is_empty() { return Err("old_string must not be empty (use write_file to create files)".into()); }
    if old == new { return Err("old_string and new_string are identical".into()); }
    let r = resolve_path(&ctx.workdir, path)?;
    let bytes = env.fs_read(ctx, &r.abs).await.map_err(|e| format!("{e:#}"))?;
    let text = String::from_utf8(bytes).map_err(|_| "cannot edit a binary file".to_string())?;
    let count = text.matches(old).count();
    if count == 0 {
        return Err("old_string was not found in the file. Re-read the file and copy the exact text (without line-number prefixes).".into());
    }
    if count > 1 && !all {
        return Err(format!("old_string occurs {count} times; add surrounding context to make it unique or set replace_all=true"));
    }
    let real = authorize_write(env, ctx, "edit_file", input, &r.abs, ui).await?;
    let updated = if all { text.replace(old, new) } else { text.replacen(old, new, 1) };
    env.fs_write(ctx, &real, updated.as_bytes()).await.map_err(|e| format!("{e:#}"))?;
    let shown = r.rel.clone().unwrap_or_else(|| r.abs.display().to_string());
    let unrecorded = unrecorded_note(env, ctx, r.rel.as_deref()).await;
    Ok(ok(format!("Edited {shown}: replaced {} occurrence{}{unrecorded}", if all { count } else { 1 }, if all && count != 1 { "s" } else { "" })))
}

async fn delete_file(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value, ui: Option<&mut dyn PermissionUi>) -> TResult {
    let path = s_arg(input, "path")?;
    let r = resolve_path(&ctx.workdir, path)?;
    let rel = match r.rel {
        Some(rel) if !rel.is_empty() => rel,
        _ => return Err("delete_file only works on files inside your workspace".into()),
    };
    if ctx.mode == PermissionMode::ReadOnly {
        authorize(
            env,
            ctx,
            PolicyDecision::Ask { reason: "agent is in read-only mode".into(), signature: "delete_file".into() },
            PermissionSubject::Tool { name: "delete_file".into(), input: input.clone() },
            ui,
        )
        .await?;
    }
    env.delete_file(ctx, &rel).await.map_err(|e| format!("{e:#}"))?;
    Ok(ok(format!("Deleted {rel} (recorded in the VCS; it can be restored)")))
}

async fn list_dir(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let path = opt_s(input, "path").unwrap_or(".");
    let r = resolve_path(&ctx.workdir, path)?;
    if is_secret_path(&r.abs) { return Err(format!("listing {} is not allowed", r.abs.display())); }
    let entries = env.fs_list(ctx, &r.abs).await.map_err(|e| format!("{e:#}"))?;
    if entries.is_empty() { return Ok(ok("(empty directory)")); }
    let mut out = String::new();
    for e in entries {
        if e.is_dir {
            out.push_str(&format!("{}/\n", e.name));
        } else {
            out.push_str(&format!("{}  ({})\n", e.name, human_size(e.size)));
        }
    }
    Ok(ok(out))
}

fn human_size(n: u64) -> String {
    if n < 1024 { format!("{n} B") } else if n < 1024 * 1024 { format!("{:.1} KB", n as f64 / 1024.0) } else { format!("{:.1} MB", n as f64 / 1048576.0) }
}

// ──────────────────────────────────── bash ───────────────────────────────────

async fn bash(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value, ui: Option<&mut dyn PermissionUi>) -> TResult {
    let command = s_arg(input, "command")?.trim().to_string();
    if command.is_empty() { return Err("empty command".into()); }
    let cwd = resolve_path(&ctx.workdir, opt_s(input, "cwd").unwrap_or("."))?.abs;
    // Judged in the directory it runs in (`cd ..`-free escapes like `touch ../x`).
    let decision = env.check_command_in(ctx, &cwd, &command).await;
    if let PolicyDecision::Ask { signature, .. } = &decision
        && let Some(tool) = tool_as_program(signature)
    {
        return Err(format!("Not run: `{tool}` is one of your tools, not a shell command. Call the tool."));
    }
    authorize(env, ctx, decision, PermissionSubject::Command { command: command.clone(), cwd: cwd.clone() }, ui).await?;
    execute(env, ctx, command, cwd, timeout_of(input)).await
}

/// A tool of the harness written as a shell command (`vcs_status`): the owner would be asked about a program that does
/// not exist. (`commit` or `outline` may be a real program; a name with `_` is ours.)
fn tool_as_program(signature: &str) -> Option<&str> {
    let programs = signature.split(" && ").filter_map(|s| s.split_whitespace().next());
    programs.map(|p| p.trim_start_matches("mcp__malachite__")).find(|p| p.contains('_') && ALL_TOOLS.contains(p))
}

fn timeout_of(input: &Value) -> u64 { opt_u(input, "timeout_secs").unwrap_or(DEFAULT_BASH_TIMEOUT_S).clamp(1, MAX_BASH_TIMEOUT_S) }

/// Run an authorized command and put its output, errors and exit code into one text.
async fn execute(env: &dyn AgentEnv, ctx: &AgentCtx, command: String, cwd: PathBuf, timeout: u64) -> TResult {
    let out = env
        .exec(ctx, ExecRequest { command: command.clone(), cwd, timeout: Duration::from_secs(timeout) })
        .await
        .map_err(|e| format!("failed to run command: {e:#}"))?;
    let mut s = String::new();
    if !out.stdout.is_empty() {
        s.push_str(&out.stdout);
        if !out.stdout.ends_with('\n') { s.push('\n'); }
    }
    if !out.stderr.is_empty() {
        s.push_str("--- stderr ---\n");
        s.push_str(&out.stderr);
        if !out.stderr.ends_with('\n') { s.push('\n'); }
    }
    if out.truncated { s.push_str("[output truncated; showing the tail]\n"); }
    if out.timed_out { s.push_str(&format!("[timed out after {timeout}s]\n")); }
    s.push_str(&format!("[exit code {}]", out.exit_code));
    let run = if out.exit_code == 0 && !out.timed_out { ok(s) } else { err(s) };
    Ok(run)
}

// ──────────────────────────────── index tools ────────────────────────────────

async fn search_symbols(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let q = s_arg(input, "query")?;
    let limit = opt_u(input, "limit").unwrap_or(30).clamp(1, 200) as u32;
    let hits = env.search_symbols(ctx, q, limit).await.map_err(|e| format!("{e:#}"))?;
    if hits.is_empty() { return Ok(ok(format!("no symbols match `{q}`"))); }
    let mut out = String::new();
    for h in hits {
        let name = match &h.scope { Some(s) => format!("{s}::{}", h.name), None => h.name.clone() };
        out.push_str(&format!("{}:{}  {}  {}  — {}\n", h.path, h.line, kind_str(h.kind), name, h.signature));
    }
    Ok(ok(out))
}

fn kind_str(k: mlc_protocol::SymbolKind) -> String {
    serde_json::to_value(k).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_else(|| format!("{k:?}"))
}

async fn grep(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let pattern = s_arg(input, "pattern")?;
    let limit = opt_u(input, "limit").unwrap_or(100).clamp(1, 500) as u32;
    let hits = env.grep(ctx, pattern, limit).await.map_err(|e| format!("{e:#}"))?;
    if hits.is_empty() { return Ok(ok(format!("no matches for `{pattern}`"))); }
    let n = hits.len();
    let mut out = String::new();
    for h in hits {
        out.push_str(&format!("{}:{}: {}\n", h.path, h.line, h.text.trim_end()));
    }
    if n as u32 >= limit { out.push_str(&format!("[limit of {limit} matches reached]\n")); }
    Ok(ok(out))
}

async fn repo_map(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let budget = opt_u(input, "budget_tokens").unwrap_or(2000).clamp(200, 16000) as u32;
    let (text, _tokens) = env.repo_map(ctx, budget, opt_s(input, "focus")).await.map_err(|e| format!("{e:#}"))?;
    if text.trim().is_empty() { return Ok(ok("(the index is empty or still building)")); }
    Ok(ok(text))
}

async fn outline(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let path = s_arg(input, "path")?;
    let rel = match resolve_path(&ctx.workdir, path)?.rel {
        Some(rel) => rel,
        None => path.trim_start_matches("./").to_string(),
    };
    let syms = env.outline(ctx, &rel).await.map_err(|e| format!("{e:#}"))?;
    if syms.is_empty() { return Ok(ok(format!("no symbols found in {rel}"))); }
    let mut out = String::new();
    for s in syms {
        let indent = if s.scope.is_some() { "  " } else { "" };
        out.push_str(&format!("{indent}{:>5}  {}  {}\n", s.line, kind_str(s.kind), s.signature));
    }
    Ok(ok(out))
}

// ─────────────────────────────── collaboration ───────────────────────────────

async fn list_channels(env: &dyn AgentEnv, ctx: &AgentCtx) -> TResult {
    let listing = env.list_channels(ctx).await.map_err(|e| format!("{e:#}"))?;
    let agents = env.list_agents(ctx).await.unwrap_or_default();
    let who = |room: Room| -> String {
        let names: Vec<String> = agents
            .iter()
            .filter(|a| a.room == room)
            .map(|a| if a.id == ctx.agent { format!("{} (you)", a.spec.name) } else { format!("{} [{}]", a.spec.name, state_word(&a.state)) })
            .collect();
        if names.is_empty() { String::new() } else { format!(" — agents: {}", names.join(", ")) }
    };
    let mut out = String::new();
    for l in listing {
        let c = &l.channel;
        let topic = c.topic.as_deref().map(|t| format!(" — {t}")).unwrap_or_default();
        let here = if ctx.room == Room::channel(c.id) { " (your room)" } else { "" };
        match c.kind {
            ChannelKind::Text => out.push_str(&format!("#{}{here}{topic}{}\n", c.name, who(Room::channel(c.id)))),
            ChannelKind::Forum => {
                out.push_str(&format!("▤ {} (forum, {} posts){topic}\n", c.name, l.threads.len()));
                for t in &l.threads {
                    let room = Room::thread(c.id, t.id);
                    let here = if ctx.room == room { " (your room)" } else { "" };
                    out.push_str(&format!("    - \"{}\"{here}{}\n", t.title, who(room)));
                }
            }
        }
    }
    if out.is_empty() { out.push_str("(no channels)"); }
    Ok(ok(out))
}

fn state_word(s: &mlc_protocol::AgentState) -> &'static str {
    use mlc_protocol::AgentState::*;
    match s {
        Idle => "idle",
        Thinking => "thinking",
        RunningTool { .. } => "working",
        AwaitingPermission { .. } => "waiting for approval",
        Stopped => "offline",
        Failed { .. } => "failed",
        Finished { .. } => "offline",
    }
}

/// Resolve `channel` / `thread` arguments to a room of the category.
async fn resolve_room(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> Result<(Room, String), String> {
    let ch_arg = opt_s(input, "channel");
    let th_arg = opt_s(input, "thread");
    if ch_arg.is_none() && th_arg.is_none() { return Ok((ctx.room, "your room".into())); }
    let listing = env.list_channels(ctx).await.map_err(|e| format!("{e:#}"))?;
    // A forum post given as the channel: the rooms of a forum are known by their titles.
    if let (Some(arg), None) = (ch_arg, th_arg) {
        let a = arg.trim().trim_start_matches('#');
        let by_id = a.parse::<ThreadId>().ok();
        let mut posts = listing.iter().flat_map(|l| l.threads.iter().map(move |t| (l, t))).filter(|(_, t)| Some(t.id) == by_id || t.title.eq_ignore_ascii_case(a));
        if !listing.iter().any(|l| l.channel.name.eq_ignore_ascii_case(a))
            && let (Some((l, t)), None) = (posts.next(), posts.next())
        {
            return Ok((Room::thread(l.channel.id, t.id), format!("{} / \"{}\"", l.channel.name, t.title)));
        }
    }
    let chan = match ch_arg {
        Some(arg) => {
            let a = arg.trim().trim_start_matches('#');
            let by_id = a.parse::<ChannelId>().ok();
            listing
                .iter()
                .find(|l| Some(l.channel.id) == by_id || l.channel.name.eq_ignore_ascii_case(a))
                .ok_or_else(|| {
                    let names: Vec<_> = listing.iter().map(|l| l.channel.name.as_str()).collect();
                    format!("no channel `{arg}` in this category. Channels: {}", names.join(", "))
                })?
        }
        None => listing
            .iter()
            .find(|l| l.channel.id == ctx.room.channel)
            .ok_or_else(|| "your room's channel was not found".to_string())?,
    };
    match chan.channel.kind {
        ChannelKind::Text => Ok((Room::channel(chan.channel.id), format!("#{}", chan.channel.name))),
        ChannelKind::Forum => {
            let Some(t) = th_arg else {
                let titles: Vec<_> = chan.threads.iter().map(|t| format!("\"{}\"", t.title)).collect();
                return Err(format!("`{}` is a forum; pass `thread` (one of: {})", chan.channel.name, titles.join(", ")));
            };
            let by_id = t.parse::<ThreadId>().ok();
            let tl = t.to_lowercase();
            let th = chan
                .threads
                .iter()
                .find(|x| Some(x.id) == by_id || x.title.eq_ignore_ascii_case(t))
                .or_else(|| chan.threads.iter().find(|x| x.title.to_lowercase().contains(&tl)))
                .ok_or_else(|| format!("no post `{t}` in forum `{}`", chan.channel.name))?;
            Ok((Room::thread(chan.channel.id, th.id), format!("{} / \"{}\"", chan.channel.name, th.title)))
        }
    }
}

/// `continued`: `m` is only what a turn did after others' messages interrupted it.
fn render_message(m: &Message, ctx: &AgentCtx, names: &std::collections::HashMap<mlc_protocol::AgentId, String>, now: u64, continued: bool) -> String {
    let who = match m.author {
        Author::Human => "human".to_string(),
        Author::System => "system".to_string(),
        Author::Agent(id) if id == ctx.agent => "you".to_string(),
        Author::Agent(id) => names.get(&id).cloned().unwrap_or_else(|| format!("agent {id}")),
    };
    let mut body = String::new();
    for p in &m.parts {
        match p {
            Part::Text { text } => {
                if !body.is_empty() { body.push('\n'); }
                body.push_str(text.trim());
            }
            Part::ToolCall { name, .. } => {
                if !body.is_empty() { body.push('\n'); }
                body.push_str(&format!("[used {name}]"));
            }
            Part::Commit { changeset, summary, files_changed } => {
                if !body.is_empty() { body.push('\n'); }
                body.push_str(&format!("[committed {} — {summary} ({})]", changeset.short(), merge::files(*files_changed as usize)));
            }
            Part::FilesSent { sent } => {
                if !body.is_empty() { body.push('\n'); }
                body.push_str(&format!("[{}, in {}: {}]", sent.line(), sent.dir.display(), sent.names.join(", ")));
            }
            _ => {}
        }
    }
    if body.len() > 4000 {
        let mut cut = 4000;
        while !body.is_char_boundary(cut) { cut -= 1; }
        body.truncate(cut);
        body.push_str(" …");
    }
    let status = match &m.status {
        MessageStatus::Streaming => " (in progress)",
        MessageStatus::Failed { .. } => " (failed)",
        MessageStatus::Cancelled => " (cancelled)",
        MessageStatus::Complete => "",
    };
    let continued = if continued { " (continued)" } else { "" };
    format!("[{}] {who}{continued}{status}: {body}\n", ago(now, m.created_ms))
}

/// [`render_message`], optionally prefixed with the message id.
fn render_message_with_id(m: &Message, ctx: &AgentCtx, names: &std::collections::HashMap<mlc_protocol::AgentId, String>, now: u64, ids: bool, continued: bool) -> String {
    let line = render_message(m, ctx, names, now, continued);
    if ids { format!("{:?} {line}", m.id) } else { line }
}

fn ago(now: u64, t: u64) -> String {
    let s = now.saturating_sub(t) / 1000;
    if s < 60 { format!("{s}s ago") } else if s < 3600 { format!("{}m ago", s / 60) } else if s < 86400 { format!("{}h ago", s / 3600) } else { format!("{}d ago", s / 86400) }
}

async fn read_channel(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let (room, label) = resolve_room(env, ctx, input).await?;
    let limit = opt_u(input, "limit").unwrap_or(30).clamp(1, 200) as u32;
    let ids = input.get("ids").and_then(Value::as_bool).unwrap_or(false);
    let page = env.room_page(ctx, room, limit).await.map_err(|e| format!("{e:#}"))?;
    let names = env.list_agents(ctx).await.unwrap_or_default().into_iter().map(|a| (a.id, a.spec.name)).collect();
    let now = mlc_protocol::now_ms();
    let mut out = format!("--- {label}: last {} message(s) ---\n", page.messages.len());
    let floor = page.floor();
    let msgs = page.into_messages();
    for s in mlc_protocol::timeline::project(&msgs, floor) {
        out.push_str(&render_message_with_id(&s.excerpt(&msgs), ctx, &names, now, ids, s.continued()));
    }
    Ok(ok(out))
}

async fn post_message(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let text = s_arg(input, "text")?;
    if text.trim().is_empty() { return Err("text is empty".into()); }
    let (room, label) = resolve_room(env, ctx, input).await?;
    let m = env.post_message(ctx, room, text).await.map_err(|e| format!("{e:#}"))?;
    Ok(ok(format!("Posted to {label} ({:?}).", m.id)))
}

// ─────────────────────────────────── VCS ─────────────────────────────────────

fn kind_letter(k: FileChangeKind) -> &'static str {
    match k {
        FileChangeKind::Added => "A",
        FileChangeKind::Modified => "M",
        FileChangeKind::Removed => "D",
        FileChangeKind::Conflicted => "C",
    }
}

/// Commit the agent's workspace and emit `Event::Committed`.
pub(crate) async fn do_commit(env: &dyn AgentEnv, ctx: &AgentCtx, message: &str) -> anyhow::Result<Option<ChangesetInfo>> {
    let cs = env.commit(ctx, message).await?;
    if let Some(cs) = &cs {
        env.emit(Event::Committed { category: ctx.category, changeset: cs.clone() });
    }
    Ok(cs)
}

async fn commit(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let message = s_arg(input, "message")?.trim();
    if message.is_empty() { return Err("commit message is empty".into()); }
    let committed = do_commit(env, ctx, message).await.map_err(|e| merge::hint(format!("{e:#}")))?;
    match committed {
        None => Ok(ok("Nothing to commit: the workspace has no changes.")),
        Some(cs) => {
            let mut run = ok(format!("Committed {} on {} ({} changed): {}", cs.id.short(), cs.branch, merge::files(cs.files_changed as usize), first_line(&cs.message)));
            run.commit = Some(cs);
            Ok(run)
        }
    }
}

pub(crate) fn first_line(s: &str) -> &str { s.lines().next().unwrap_or("").trim() }

async fn vcs_status(env: &dyn AgentEnv, ctx: &AgentCtx) -> TResult {
    let changes = env.vcs_status(ctx).await.map_err(|e| format!("{e:#}"))?;
    if changes.is_empty() { return Ok(ok(format!("Clean: no uncommitted changes on {}.", ctx.branch))); }
    let mut out = format!("{} uncommitted change(s) on {}:\n", changes.len(), ctx.branch);
    for c in changes {
        out.push_str(&format!("{} {}\n", kind_letter(c.kind), c.path));
    }
    Ok(ok(out))
}

async fn vcs_diff(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let path = opt_s(input, "path").map(|p| resolve_path(&ctx.workdir, p).ok().and_then(|r| r.rel).unwrap_or_else(|| p.to_string()));
    let changes = env.vcs_diff(ctx, path.as_deref()).await.map_err(|e| format!("{e:#}"))?;
    if changes.is_empty() { return Ok(ok("No uncommitted changes.")); }
    let mut out = String::new();
    for c in changes {
        match &c.diff {
            Some(d) if !d.is_empty() => {
                out.push_str(d);
                if !d.ends_with('\n') { out.push('\n'); }
            }
            _ => out.push_str(&format!("{} {} (no textual diff)\n", kind_letter(c.kind), c.path)),
        }
    }
    Ok(ok(out))
}

// ──────────────────────────────── Malachite UI ───────────────────────────────

async fn stage_ui_build(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value, ui: Option<&mut dyn PermissionUi>) -> TResult {
    let binary = s_arg(input, "binary")?.trim();
    if binary.is_empty() { return Err("`binary` is empty: pass the path of the built UI binary".into()); }
    let r = resolve_path(&ctx.workdir, binary)?;
    if is_secret_path(&r.abs) { return Err(format!("{} is not allowed (credential location)", r.abs.display())); }
    if ctx.mode == PermissionMode::ReadOnly {
        authorize(
            env,
            ctx,
            PolicyDecision::Ask { reason: "agent is in read-only mode".into(), signature: "stage_ui_build".into() },
            PermissionSubject::Tool { name: "stage_ui_build".into(), input: input.clone() },
            ui,
        )
        .await?;
    }
    let build = env.stage_ui_build(ctx, &r.abs, opt_s(input, "note")).await.map_err(|e| format!("{e:#}"))?;
    Ok(ok(format!(
        "Staged UI build {} as a candidate. The human now sees an \"Apply new UI\" card and decides when to switch; do not try to apply, launch or install it yourself. If the new UI crashes within 30 s of being applied, sub-zero rolls back to the previous build.",
        build.id
    )))
}

// ────────────────────────────── language servers ─────────────────────────────

async fn code_query(env: &dyn AgentEnv, ctx: &AgentCtx, name: &str, input: &Value) -> TResult {
    let r = resolve_path(&ctx.workdir, s_arg(input, "path")?)?;
    if r.rel.is_none() || is_secret_path(&r.abs) {
        return Err("`path` must be a file of your working copy".into());
    }
    let query = if name == "code_diagnostics" {
        CodeQuery::Diagnostics
    } else {
        let line = opt_u(input, "line").filter(|n| (1..=u64::from(u32::MAX)).contains(n)).ok_or("`line` (1-based) is required")? as u32;
        let symbol = s_arg(input, "symbol")?.to_string();
        match name {
            "code_definition" => CodeQuery::Definition { line, symbol },
            "code_references" => CodeQuery::References { line, symbol },
            _ => CodeQuery::Hover { line, symbol },
        }
    };
    Ok(ok(env.code_query(ctx, &r.abs, query).await.map_err(|e| format!("{e:#}"))?))
}

// ────────────────────────────── MCP servers ──────────────────────────────────

async fn external(env: &dyn AgentEnv, ctx: &AgentCtx, name: &str, input: &Value, ui: Option<&mut dyn PermissionUi>) -> TResult {
    let decision = env.check_external_tool(ctx, name);
    authorize(env, ctx, decision, PermissionSubject::Tool { name: name.into(), input: input.clone() }, ui).await?;
    let out = env.call_external_tool(ctx, name, input.clone()).await.map_err(|e| format!("{e:#}"))?;
    Ok(ToolRun::new(out.output, out.is_error))
}

// ────────────────────────────── task lifecycle ───────────────────────────────

/// Commit message for `finish_task`: the summary, with a subject line short
/// enough for a log.
pub(crate) fn finish_commit_message(summary: &str) -> String {
    let summary = summary.trim();
    let first = first_line(summary);
    if first.chars().count() <= 72 {
        return summary.to_string();
    }
    let subject: String = first.chars().take(71).collect();
    format!("{}…\n\n{summary}", subject.trim_end())
}

async fn finish_task(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let summary = s_arg(input, "summary")?.trim();
    if summary.is_empty() { return Err("summary is empty: say what you did and how you verified it".into()); }
    // Before anything is committed: an incomplete report is refused, and the agent can still look.
    if let Some(form) = env.task_form(ctx) {
        let report = finish::parse(&form, input)?;
        env.task_report(ctx, &report).await.map_err(|e| format!("{e:#}"))?;
    }
    let cs = do_commit(env, ctx, &finish_commit_message(summary)).await.map_err(|e| format!("commit failed, the task is not finished: {e:#}"))?;
    let committed = match &cs {
        Some(cs) => format!("Committed {} on {} ({} changed).", cs.id.short(), cs.branch, merge::files(cs.files_changed as usize)),
        None => "Nothing to commit.".to_string(),
    };
    let mut run = ok(format!(
        "{committed} Task finished: the summary is posted to your room and the task's temp files are freed after this turn. You stay online for the next request. Do not call any more tools; end your turn now."
    ));
    run.commit = cs;
    run.finish = Some(summary.to_string());
    Ok(run)
}

async fn delegate(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value, ui: Option<&mut dyn PermissionUi>) -> TResult {
    let task = s_arg(input, "task")?.trim();
    if task.is_empty() { return Err("task is empty: pass a complete, self-contained prompt".into()); }
    let clis = env.delegates();
    if clis.is_empty() { return Err("delegation is not available here (no subscription CLI installed)".into()); }
    let cli = match opt_s(input, "cli").map(str::trim) {
        None => clis[0].clone(),
        Some(c) => clis
            .iter()
            .find(|x| x.eq_ignore_ascii_case(c))
            .cloned()
            .ok_or_else(|| format!("unknown CLI `{c}`. Available: {}", clis.join(", ")))?,
    };
    let timeout = opt_u(input, "timeout_s").unwrap_or(DEFAULT_DELEGATE_TIMEOUT_S).clamp(1, MAX_DELEGATE_TIMEOUT_S);
    // Gated like a network-using command (`delegate <cli>`) in the agent's
    // mode: policy decides, approvals apply, hard locks stay hard.
    let command = format!("delegate {cli}");
    let decision = match env.check_command_in(ctx, &ctx.workdir, &command).await {
        PolicyDecision::Ask { reason, signature } => PolicyDecision::Ask {
            reason: format!("network access: hands a sub-task to the `{cli}` subscription CLI ({reason})"),
            signature,
        },
        d => d,
    };
    authorize(env, ctx, decision, PermissionSubject::Command { command, cwd: ctx.workdir.clone() }, ui).await?;
    let req = DelegateRequest { cli: Some(cli.clone()), prompt: task.to_string(), cwd: ctx.workdir.clone(), timeout: Duration::from_secs(timeout) };
    let out = env.delegate(ctx, req).await.map_err(|e| format!("delegate to {cli} failed: {e:#}"))?;
    let mut s = out.text.trim_end().to_string();
    if s.is_empty() { s.push_str("(no answer)"); }
    s.push('\n');
    if out.timed_out { s.push_str(&format!("[timed out after {timeout}s]\n")); }
    let who = if out.cli.is_empty() { cli } else { out.cli };
    s.push_str(&format!("[delegate {who}: exit code {}]", out.exit_code));
    Ok(if out.exit_code == 0 && !out.timed_out { ok(s) } else { err(s) })
}

// ────────────────── memory (docs/specs/memory-retrieval.md) ──────────────────

fn memory_id(s: &str) -> Result<mlc_protocol::MemoryId, String> {
    s.trim().parse().map_err(|_| format!("`{s}` is not a memory record id (mem_…)"))
}

fn memory_ids(input: &Value, key: &str) -> Result<Vec<mlc_protocol::MemoryId>, String> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::String(s)) => Ok(vec![memory_id(s)?]),
        Some(Value::Array(a)) => a.iter().map(|v| v.as_str().ok_or_else(|| format!("`{key}` must list ids")).and_then(memory_id)).collect(),
        Some(_) => Err(format!("`{key}` must be a list of ids")),
    }
}

fn strings(input: &Value, key: &str) -> Vec<String> {
    match input.get(key) {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
        _ => vec![],
    }
}

fn author_word(a: &Author) -> String {
    match a {
        Author::Human => "human".into(),
        Author::Agent(id) => format!("agent {id:?}"),
        Author::System => "system".into(),
    }
}

async fn memory_search(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let mut queries = strings(input, "queries");
    if let Some(q) = opt_s(input, "query") {
        queries.insert(0, q.to_string());
    }
    let limit = opt_u(input, "limit").unwrap_or(0).min(10) as u32;
    let current = opt_s(input, "current").map(memory_id).transpose()?;
    let r = env.memory_search(ctx, queries, limit, current).await.map_err(|e| format!("{e:#}"))?;
    Ok(ok(render_memory_results(&r, mlc_protocol::now_ms())))
}

/// Compact text of a search result for the model: exactly what the
/// `memory_search` tool returns for `r` (the daemon's `MemorySearch` request
/// gives the same `r`; tests compare the two).
pub fn render_memory_results(r: &mlc_protocol::MemorySearchResult, now: u64) -> String {
    let mut out = String::new();
    for w in &r.warnings {
        out.push_str(&format!("[config] {w}\n"));
    }
    if let Some(h) = &r.hint {
        out.push_str(&format!("{h}\n"));
    }
    for g in &r.groups {
        out.push_str(&format!("## `{}`", g.query));
        if !g.expanded.is_empty() {
            out.push_str(&format!(" (also: {})", g.expanded.join("; ")));
        }
        out.push('\n');
        for (i, h) in g.hits.iter().enumerate() {
            let mut flags = Vec::new();
            if h.low_confidence { flags.push("low confidence".to_string()); }
            if h.stale { flags.push(format!("STALE: {} changed since", h.stale_paths.join(", "))); }
            if h.needs_review { flags.push("unreviewed".to_string()); }
            let scope = if h.category.is_none() { " global" } else { "" };
            out.push_str(&format!("{}. {:?} [{}{scope}] {}", i + 1, h.id, h.kind.as_str(), h.title));
            if !flags.is_empty() { out.push_str(&format!("  ({})", flags.join("; "))); }
            out.push('\n');
            if !h.snippet.is_empty() { out.push_str(&format!("   {}\n", h.snippet)); }
            let p = &h.provenance;
            let mut from = vec![author_word(&p.author), ago(now, p.created_ms)];
            if let Some(cs) = p.changeset { from.push(format!("change {}", cs.short())); }
            if !p.pins.is_empty() { from.push(format!("about {}", p.pins.iter().map(|x| x.path.as_str()).collect::<Vec<_>>().join(", "))); }
            out.push_str(&format!("   by {}\n", from.join(" · ")));
        }
        if !g.already_seen.is_empty() {
            let ids: Vec<String> = g.already_seen.iter().map(|i| format!("{i:?}")).collect();
            out.push_str(&format!("already sent this session: {}", ids.join(", ")));
            if g.already_seen_omitted > 0 { out.push_str(&format!(" (and {} more)", g.already_seen_omitted)); }
            out.push('\n');
        }
        if let Some(h) = &g.hint { out.push_str(&format!("{h}\n")); }
        if g.hits.is_empty() && g.already_seen.is_empty() && g.hint.is_none() { out.push_str("no matches\n"); }
    }
    out
}

async fn memory_get(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let id = memory_id(s_arg(input, "id")?)?;
    let r = env.memory_get(ctx, id).await.map_err(|e| format!("{e:#}"))?;
    let now = mlc_protocol::now_ms();
    let mut out = render_memory_record(&r, now);
    if !r.messages.is_empty() {
        let msgs = env.memory_messages(ctx, r.messages.clone()).await.map_err(|e| format!("{e:#}"))?;
        let names = env.list_agents(ctx).await.unwrap_or_default().into_iter().map(|a| (a.id, a.spec.name)).collect();
        out.push_str(&format!("\n--- {} message(s) it points at ---\n", r.messages.len()));
        for id in &r.messages {
            match msgs.iter().find(|m| m.id == *id) {
                Some(m) => out.push_str(&render_message_with_id(m, ctx, &names, now, true, false)),
                None => out.push_str(&format!("{id:?} (gone, or in another project)\n")),
            }
        }
    }
    Ok(ok(out))
}

pub fn render_memory_record(r: &mlc_protocol::MemoryRecord, now: u64) -> String {
    let mut out = format!("{:?} [{}] {}\n", r.id, r.kind.as_str(), r.title);
    let mut meta = vec![
        if r.category.is_some() { "project".to_string() } else { "global".to_string() },
        format!("by {}", author_word(&r.author)),
        ago(now, r.created_ms),
    ];
    if let Some(cs) = r.changeset { meta.push(format!("change {}", cs.short())); }
    if r.tier == mlc_protocol::MemoryTier::Unindexed { meta.push("unindexed".into()); }
    if r.needs_review { meta.push("unreviewed".into()); }
    out.push_str(&meta.join(" · "));
    out.push('\n');
    if !r.tags.is_empty() { out.push_str(&format!("tags: {}\n", r.tags.join(", "))); }
    for p in &r.pins { out.push_str(&format!("about: {} (version {})\n", p.path, p.version)); }
    let ids = |v: &[mlc_protocol::MemoryId]| v.iter().map(|i| format!("{i:?}")).collect::<Vec<_>>().join(", ");
    if !r.derived_from.is_empty() { out.push_str(&format!("derived from: {}\n", ids(&r.derived_from))); }
    if !r.depends_on.is_empty() { out.push_str(&format!("depends on: {}\n", ids(&r.depends_on))); }
    if let Some(room) = r.session {
        match room.thread {
            Some(t) => out.push_str(&format!("written in: channel {:?}, post {:?}\n", room.channel, t)),
            None => out.push_str(&format!("written in: channel {:?}\n", room.channel)),
        }
    }
    if !r.body.is_empty() {
        out.push('\n');
        out.push_str(&r.body);
        out.push('\n');
    }
    out
}

async fn memory_write(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let kind = match opt_s(input, "kind") {
        Some(k) => k.parse()?,
        None => mlc_protocol::MemoryKind::Other,
    };
    let tier = match opt_s(input, "tier").map(|t| t.trim().to_ascii_lowercase()) {
        None => mlc_protocol::MemoryTier::Searchable,
        Some(t) if t == "searchable" => mlc_protocol::MemoryTier::Searchable,
        Some(t) if t == "unindexed" => mlc_protocol::MemoryTier::Unindexed,
        Some(t) => return Err(format!("unknown tier `{t}` (searchable or unindexed)")),
    };
    let category = match opt_s(input, "scope").map(|t| t.trim().to_ascii_lowercase()) {
        None => Some(ctx.category),
        Some(t) if t == "project" => Some(ctx.category),
        Some(t) if t == "global" => None,
        Some(t) => return Err(format!("unknown scope `{t}` (project or global)")),
    };
    let new = mlc_protocol::NewMemory {
        category,
        tier,
        kind,
        title: s_arg(input, "title")?.to_string(),
        body: input.get("body").and_then(Value::as_str).unwrap_or("").to_string(),
        tags: strings(input, "tags"),
        paths: strings(input, "paths"),
        derived_from: memory_ids(input, "derived_from")?,
        depends_on: memory_ids(input, "depends_on")?,
        messages: strings(input, "messages")
            .iter()
            .map(|m| m.trim().parse().map_err(|_| format!("`{m}` is not a message id (msg_…)")))
            .collect::<Result<_, String>>()?,
    };
    let r = env.memory_write(ctx, new).await.map_err(|e| format!("{e:#}"))?;
    let review = if r.needs_review { "; a human will review it" } else { "" };
    Ok(ok(format!("Saved {:?} [{}] {}{review}.", r.id, r.kind.as_str(), r.title)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_file_names_an_image_and_where_to_get_it_seen() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend_from_slice(&1280u32.to_be_bytes());
        png.extend_from_slice(&800u32.to_be_bytes());
        png.extend_from_slice(&[0xff; 40]);
        let a = binary_answer(&png, "shot.png", &["claude".into()]);
        assert!(a.starts_with("(PNG image, 1280x800, 64 bytes."), "{a}");
        assert!(a.contains("have claude describe it (give the path `shot.png`"), "{a}");
        let a = binary_answer(&[0xFF, 0xD8, 0xFF, 0xE0, 0x80], "a.jpg", &[]);
        assert!(a.starts_with("(JPEG image, 5 bytes.") && !a.contains("delegate"), "{a}");
        assert_eq!(binary_answer(&[0, 0x80, 0xff], "x.bin", &[]), "(binary file, 3 bytes)");
    }

    #[test]
    fn resolve_paths() {
        let wd = Path::new("/w/agent");
        let r = resolve_path(wd, "src/../src/./main.rs").unwrap();
        assert_eq!(r.abs, PathBuf::from("/w/agent/src/main.rs"));
        assert_eq!(r.rel.as_deref(), Some("src/main.rs"));
        let r = resolve_path(wd, "../other/x").unwrap();
        assert_eq!(r.abs, PathBuf::from("/w/other/x"));
        assert!(r.rel.is_none());
        let r = resolve_path(wd, "").unwrap();
        assert_eq!(r.rel.as_deref(), Some(""));
        let r = resolve_path(wd, "/w/agent/a.txt").unwrap();
        assert_eq!(r.rel.as_deref(), Some("a.txt"));
        assert!(is_secret_path(Path::new("/Users/x/.ssh/id_rsa")));
    }

    #[test]
    fn defs_are_stable() {
        let all = tool_defs(false);
        assert_eq!(all.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ALL_TOOLS);
        let ext = tool_defs(true);
        assert_eq!(ext.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), EXTERNAL_TOOLS);
        for d in all {
            assert_eq!(d.input_schema["type"], "object");
        }
    }

    #[test]
    fn stage_ui_build_is_offered_to_every_agent() {
        assert!(tool_defs(false).iter().any(|d| d.name == "stage_ui_build"));
        let ext = tool_defs(true);
        let d = ext.iter().find(|d| d.name == "stage_ui_build").expect("external agents get it over MCP");
        assert_eq!(d.input_schema["required"], json!(["binary"]));
    }

    /// Minimal env recording `stage_ui_build` calls.
    struct StageEnv {
        staged: parking_lot::Mutex<Vec<(PathBuf, Option<String>)>>,
        supported: bool,
    }

    #[async_trait::async_trait]
    impl AgentEnv for StageEnv {
        fn emit(&self, _: Event) {}
        async fn history(&self, _: &AgentCtx, _: Room, _: u32) -> anyhow::Result<Vec<Message>> { Ok(vec![]) }
        async fn check_command(&self, _: &AgentCtx, _: &str) -> PolicyDecision { PolicyDecision::Allow }
        async fn request_permission(&self, _: PermissionRequest) -> PermissionResolution { PermissionResolution::Denied { reason: None } }
        async fn exec(&self, _: &AgentCtx, _: ExecRequest) -> anyhow::Result<crate::env::ExecOutput> { unreachable!() }
        async fn search_symbols(&self, _: &AgentCtx, _: &str, _: u32) -> anyhow::Result<Vec<mlc_protocol::SymbolHit>> { Ok(vec![]) }
        async fn grep(&self, _: &AgentCtx, _: &str, _: u32) -> anyhow::Result<Vec<mlc_protocol::GrepHit>> { Ok(vec![]) }
        async fn repo_map(&self, _: &AgentCtx, _: u32, _: Option<&str>) -> anyhow::Result<(String, u32)> { Ok((String::new(), 0)) }
        async fn outline(&self, _: &AgentCtx, _: &str) -> anyhow::Result<Vec<mlc_protocol::SymbolHit>> { Ok(vec![]) }
        async fn list_channels(&self, _: &AgentCtx) -> anyhow::Result<Vec<crate::env::ChannelListing>> { Ok(vec![]) }
        async fn post_message(&self, _: &AgentCtx, _: Room, _: &str) -> anyhow::Result<Message> { unreachable!() }
        async fn vcs_status(&self, _: &AgentCtx) -> anyhow::Result<Vec<mlc_protocol::FileChange>> { Ok(vec![]) }
        async fn vcs_diff(&self, _: &AgentCtx, _: Option<&str>) -> anyhow::Result<Vec<mlc_protocol::FileChange>> { Ok(vec![]) }
        async fn commit(&self, _: &AgentCtx, _: &str) -> anyhow::Result<Option<ChangesetInfo>> { Ok(None) }
        async fn delete_file(&self, _: &AgentCtx, _: &str) -> anyhow::Result<()> { Ok(()) }
        async fn stage_ui_build(&self, ctx: &AgentCtx, binary: &Path, note: Option<&str>) -> anyhow::Result<mlc_protocol::subzero::UiBuild> {
            if !self.supported {
                anyhow::bail!("no sub-zero");
            }
            self.staged.lock().push((binary.to_path_buf(), note.map(str::to_string)));
            Ok(mlc_protocol::subzero::UiBuild {
                id: "b42".into(),
                path: binary.to_path_buf(),
                created_ms: 0,
                status: mlc_protocol::subzero::UiBuildStatus::Candidate,
                current: false,
                previous: false,
                note: Some(format!("{}: {}", ctx.name, note.unwrap_or(""))),
                origin: Default::default(),
                built_against: None,
                release: None,
                behind_release: None,
            })
        }
    }

    fn test_ctx(mode: PermissionMode) -> AgentCtx {
        AgentCtx {
            agent: mlc_protocol::AgentId::new(),
            name: "ui".into(),
            category: mlc_protocol::CategoryId::new(),
            room: Room::channel(ChannelId::new()),
            branch: "agent/ui".into(),
            workdir: PathBuf::from("/w/agent"),
            mode,
        }
    }

    #[tokio::test]
    async fn stage_ui_build_resolves_the_binary_and_reports_the_build() {
        let env = StageEnv { staged: Default::default(), supported: true };
        let ctx = test_ctx(PermissionMode::WorkspaceWrite);
        let out = invoke_tool(&env, &ctx, "stage_ui_build", json!({"binary": "target/release/malachite-ui", "note": "new sidebar"})).await;
        assert!(!out.is_error, "{}", out.output);
        assert!(out.output.contains("b42") && out.output.contains("Apply new UI"), "{}", out.output);
        assert_eq!(*env.staged.lock(), vec![(PathBuf::from("/w/agent/target/release/malachite-ui"), Some("new sidebar".to_string()))]);

        // missing argument, unsupported env, read-only mode denied by the human
        assert!(invoke_tool(&env, &ctx, "stage_ui_build", json!({})).await.is_error);
        let ro = invoke_tool(&env, &test_ctx(PermissionMode::ReadOnly), "stage_ui_build", json!({"binary": "x"})).await;
        assert!(ro.is_error && ro.output.contains("denied"), "{}", ro.output);
        assert_eq!(env.staged.lock().len(), 1);
        let none = StageEnv { staged: Default::default(), supported: false };
        let out = invoke_tool(&none, &ctx, "stage_ui_build", json!({"binary": "x"})).await;
        assert!(out.is_error && out.output.contains("no sub-zero"), "{}", out.output);
    }

    #[test]
    fn truncation_keeps_head_and_tail() {
        let s = "a".repeat(MAX_TOOL_OUTPUT) + &"b".repeat(MAX_TOOL_OUTPUT);
        let t = truncate(s);
        assert!(t.starts_with('a') && t.ends_with('b') && t.len() < MAX_TOOL_OUTPUT + 100);
    }
}
