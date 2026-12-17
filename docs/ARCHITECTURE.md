# Malachite — architecture & crate specs

Malachite is a multi-agent coding harness. It has a headless Rust core (`mlcd`
daemon + `mlc` CLI) and a GPUI desktop client (`malachite`). It is organized
like a simplified Discord:

```
Category  = a project (root dir + VCS repo + code index)
├── # text channel     one agent (or humans) per channel
├── ▤ forum            each post (ForumThread) is its own room; good for "one agent per task"
└── …                  every agent can READ every room of its own category, never other categories
```

Goals, in priority order: **it works end-to-end**, it is fast, it stays simple,
and its layers are independent of each other.

## Process & layer map

```
 GPUI app (malachite)            CLI (mlc)            Claude Code (claude -p)
      │ mlc-ui-state                │                       │ MCP stdio
      └──────── mlc-client ─────────┴──── mlc mcp ──────────┘
                     │  Unix socket, length-prefixed JSON (mlc-protocol::wire)
                     ▼
                mlcd (mlc-daemon) ── event bus (tokio broadcast<Event>)
   ┌───────┬────────┬────────┬────────┬─────────┬───────────┬──────────────┐
 store   auth   providers  claude-   policy     vcs        index         agent
 SQLite  OAuth  OpenAI,xAI  code     tree-sitter actor VCS  tree-sitter   runtime
 (WAL)   PKCE   ChatBackend Agent-   bash +      blake3/    symbols,      (actors,
                            Backend  Seatbelt    zstd packs fuzzy, map    loops, tools)
```

Hard rules:
* **`mlc-protocol` is the contract.** Only the orchestrator edits it, and only additively.
* `mlc-llm` holds the backend traits. `mlc-client` holds the socket client. Both are fixed contracts.
* Core library crates (store, auth, providers, claude-code, policy, vcs, index, memory, agent) **do not
  depend on each other**, except `providers → auth`, `claude-code → client` and `memory → index`
  (DECISIONS 48). Only
  `mlc-daemon` wires them together. `mlc-agent` gets its capabilities through
  an `AgentEnv` trait that it defines and the daemon implements.
* UI layering: `theme ← kit ← {nav, chat}`; `workspace` depends only on theme; `state`
  has no views, only entities; `nav` and `chat` never depend on each other; `ui-app` is
  the only crate that knows every crate.
* Everything async runs on Tokio in the core. GPUI code never blocks its foreground thread.
  The UI owns one dedicated Tokio thread for `mlc-client` and bridges to GPUI over channels.

### Process supervision (sub-zero)
```
launchd ── subzero (LaunchAgent dev.malachite.subzero, KeepAlive)
            ├── daemons/mlcd.bash ─ mlcd ─┬─ claude -p … (agent, lease) ─ mlc mcp, Bash tools, LSPs…
            │                             └─ sandbox-exec bash -lc … (bounded, per tool call)
            ├── other enabled daemons/*.bash
            └── malachite-ui (ui/builds/current; hot swap + rollback)
```
Every process carries `MLC_SZ=<run>/<owner>` (+ lifetime / deadline / signature), inherited by descendants,
so sub-zero attributes even setsid'd, reparented children. Nothing Malachite starts is left without an end.

## On-disk layout
See `crates/mlc-protocol/src/paths.rs`. Tests MUST set `MLC_HOME` to a temp dir.

---

## Crate specs

### mlc-store — persistence
`Store::open(path) -> Result<Store>`. `Store` is `Clone + Send + Sync` (Arc inside).
* SQLite via rusqlite (bundled) with `journal_mode=WAL`, `synchronous=NORMAL`, and a foreign_keys pragma.
  It uses one writer connection behind a mutex plus a small pool of read connections.
* Tables: categories, channels, threads, messages (parts as JSON text, indexed by
  `(channel, thread, id)`), agents (AgentInfo JSON + `backend_session` text + `last_active_ms`, the LRU key of
  the online cap, written by `set_agent_active` and read by `agents_last_active`), approvals
  (scope, category nullable, signature, created), permissions (PermissionRequest JSON),
  settings (key → JSON).
* API (sync fns; callers use `spawn_blocking` if needed): CRUD for every entity in
  `mlc_protocol::model`, plus `history(room, before, limit)` (newest-last), `upsert_message`,
  `list_agents(category?)`, `add_approval/list_approvals/remove_approval`,
  `get_setting/set_setting`, and `delete_category` (cascades).
* Schema migrations go through `PRAGMA user_version`.

### mlc-auth — OAuth 2.0 + token store
* `OAuthConfig { provider, authorize_url, token_url, client_id, scopes, redirect_port,
  redirect_path, extra_authorize_params }`.
* `begin_login(cfg) -> LoginFlow { url, fut }`. It binds `127.0.0.1:<redirect_port>`, serves one
  callback with a tiny HTML "you can close this tab" page, verifies `state`, and exchanges the code
  using the PKCE S256 verifier.
* `TokenSet { access_token, refresh_token, id_token, expires_at_ms, account_id, extra }`.
* `TokenStore` trait. The default is `FileTokenStore` (`paths::auth_dir()/<provider>.json`, mode 0600).
  `KeychainTokenStore` is behind a flag; unsigned dev builds would otherwise trigger Keychain prompts.
* `AuthManager { configs, store }`. `access_token(provider)` refreshes automatically 120s before
  expiry and single-flights each provider. Also `status()`, `logout()`, and `set_api_key()` (an API key is a
  fallback only for providers with no subscription OAuth, such as xAI; env `XAI_API_KEY`).
* The OpenAI (ChatGPT subscription, "Sign in with ChatGPT") config mirrors the open-source
  `openai/codex` CLI login. Issuer `https://auth.openai.com`, public client id
  `app_EMoamEEZ73f0CkXaXp7hrann`, redirect `http://localhost:1455/auth/callback`,
  scopes `openid profile email offline_access`, plus extra params
  `id_token_add_organizations=true&codex_cli_simplified_flow=true&originator=codex_cli_rs`.
  `account_id` comes from the id_token JWT claim `https://api.openai.com/auth` → `chatgpt_account_id`.
  **Verify these against `openai/codex` (codex-rs/login) if web access is available.** Keep
  them in one `consts` table.

### mlc-providers — ChatBackend implementations
* `OpenAiChat`: a ChatGPT-subscription Responses API endpoint
  (`https://chatgpt.com/backend-api/codex/responses`). Headers: `Authorization: Bearer`,
  `chatgpt-account-id`, `OpenAI-Beta: responses=experimental`, `originator: codex_cli_rs`,
  `session_id`. Body: `model, instructions, input[], tools[{type:"function",name,description,
  parameters,strict:false}], tool_choice:"auto", parallel_tool_calls:false,
  reasoning:{effort,summary:"auto"}, store:false, stream:true,
  include:["reasoning.encrypted_content"]`. Parse the SSE events `response.output_text.delta`,
  `response.reasoning_summary_text.delta`, `response.output_item.done` (function_call and
  reasoning items), `response.completed` (usage), and `response.failed`/`error`. Map HTTP
  401→`Unauthorized`, 429→`RateLimited`, and context errors→`ContextOverflow`. The backend may require
  Codex's official `instructions`; if so, send those as `instructions` and put Malachite's
  system prompt in a leading `developer` message. Check codex-rs / opencode for the current
  behaviour and model slugs. Keep the model list in one table; users can type any id.
* `OpenAiCompatChat`: generic `/v1/chat/completions` streaming. Used for xAI
  (`https://api.x.ai/v1`, bearer = OAuth token if configured, else API key) and `Custom`.
* A `registry(auth) -> Vec<Backend>` helper.
* Tests use canned SSE byte streams (no network).

### mlc-claude-code — Claude Code backend + MCP bridge
* `ClaudeCodeBackend: AgentBackend`. It locates `claude` (`which`, then `~/.local/bin/claude`).
  `start(cfg)` spawns **one long-lived process per agent**:
  `claude -p --input-format stream-json --output-format stream-json --verbose
  --include-partial-messages --model <m> --append-system-prompt <s>
  --mcp-config <json: {"mcpServers":{"malachite":{"command":<mlc>,"args":["mcp","--agent",<id>,"--socket",<sock>]}}}>
  --permission-prompt-tool mcp__malachite__authorize [--resume <session>]` with `cwd = workdir`.
  Check flags with `claude --help`; the installed version is 2.1.x. **Never** use
  `--dangerously-skip-permissions`. Malachite never reads Claude credentials; the user's own
  `claude` login is used as-is.
* stdin takes one JSON line per user turn:
  `{"type":"user","message":{"role":"user","content":[{"type":"text","text":…}]}}`.
* stdout is JSON lines. `system/init` gives the session_id. `stream_event` gives partial deltas. `assistant`
  gives text/thinking/tool_use blocks. `user` gives tool_result blocks. `result` marks the end of the turn (usage, is_error).
  Map these to `AgentEvent`. Interrupt with a `control_request` interrupt or SIGINT.
* `mcp::serve_stdio(client: mlc_client::Client, agent: AgentId) -> anyhow::Result<()>` is a
  JSON-RPC 2.0, newline-delimited MCP server (protocol `2025-06-18`). It handles `initialize`,
  `notifications/initialized`, `tools/list` (= `Request::ListTools` + the `authorize` tool),
  `tools/call` (`authorize` → `Request::AuthorizeTool` → returns a text content
  `{"behavior":"allow","updatedInput":…}` or `{"behavior":"deny","message":…}`; anything else →
  `Request::InvokeTool`), and `ping`.
* Tests use a fake `claude` script that emits canned stream-json, plus an MCP round-trip test
  over an in-memory pipe.

### mlc-policy — permissions without the nagging
* `parse(command) -> Vec<SimpleCommand { argv, redirects, env }>` uses **tree-sitter-bash**.
  It walks pipelines, lists, subshells, `$(…)`, backticks, `sh|bash|zsh -c '…'` (recursively),
  `env`/`nohup`/`time`/`nice`/`command`/`exec`/`xargs`/`timeout` wrappers, and `find -exec`/`-delete`.
  argv0 is normalized by basename (`/bin/rm` → `rm`). A dynamic command name (`$X`) or a parse error → Ask.
* `Policy` (Arc, Send+Sync): `check_command(&CommandCtx, &str) -> PolicyDecision` and
  `check_write(&CommandCtx, &Path)`. `CommandCtx { agent, category, workdir, mode }`.
  * **Hard-locked (Deny, can't be approved from chat):** `rm unlink shred srm rmdir xkill kill killall pkill
    sudo su doas shutdown reboot halt poweroff dd mkfs* fdisk diskutil launchctl csrutil nvram
    spctl tccutil security osascript defaults chflags crontab systemsetup networksetup scutil pfctl
    mount umount chown`, `find -delete`, and piping into a shell interpreter (`curl … | sh`). Deleting
    files is done with the VCS `delete_file` tool instead, which can be undone.
  * Read-only tools, common dev tools (cargo, npm/pnpm/yarn/bun, node, python/uv/pip, go, make,
    git (non-destructive subcommands), rg, ls, cat, sed, …) and writes inside `workdir` → Allow in
    `WorkspaceWrite`/`FullAuto`. In `ReadOnly`, only read-only commands are allowed. Destructive git
    (`push --force`, `reset --hard`, `clean -f`), writes outside workdir, and unknown binaries → Ask.
    In `FullAuto`, Ask becomes Allow; Deny stays Deny.
  * **Signatures:** `argv0 [subcommand] [sorted flags]`, e.g. `cargo test`, `git commit -m`.
    Approvals are keyed on the signature and the scope (`Agent`/`Category`/`Global`), so approving
    "always" means you are never asked again. `approve()`, `revoke()`, `load_approvals(iter)`.
    Persistence is the daemon's job.
  * The decision cache is a `DashMap` keyed on (mode, category, command hash) and is cleared when
    rules change. Target: a cached check under 20µs; a parse under 1ms.
  * Rules can be overridden in TOML (`policy.toml`: `[[rule]] match = "docker *" decision = "ask"`).
* `sandbox::exec(ExecRequest { command, cwd, workdir, allow_network, timeout, max_output })
  -> ExecOutput { exit_code, stdout, stderr, timed_out, truncated }` runs
  `/usr/bin/sandbox-exec -p <SBPL>` `/bin/bash -lc …`. The SBPL profile allows reads everywhere except
  `~/.ssh ~/.aws ~/.gnupg ~/Library/Keychains`, and writes only to `workdir`, `$TMPDIR`, `/dev/null`, and
  cache dirs (`~/.cargo/registry`, `~/.npm`, …). It runs in its own process group and kills the group
  on timeout. Output keeps the tail up to `max_output`.
* **macOS TCC:** agents work in `paths::workdir` under Application Support, which TCC does
  not protect, and the sandboxed child is the daemon's child. Only the daemon touches the
  user's project root (import/export), so you get at most one prompt per signed daemon
  binary. `script/sign-dev.sh` signs with a stable identity so approvals survive rebuilds.

### mlc-vcs — Mercurial-inspired, actor-based VCS
Design goals: millions of small concurrent changes, crash isolation, and cheap per-agent copies.
* **Object store:** content-addressed with BLAKE3, zstd-compressed. Each writer appends to its
  **own** segment file (`objects/seg-<writer>-<n>`), so writers never contend. Records are
  `[hash 32][len u32][flags u8][zstd bytes]`. An in-memory `DashMap<Hash, Loc>` index is rebuilt by
  scanning segments on open, with a checkpoint file for speed. Reads use mmap. Objects are immutable.
* **Model:** blobs, per-directory trees (sorted entries `name → (kind, hash, exec bit)`, so
  structural sharing makes snapshots O(changed dirs)), and changesets
  `{parents ≤2, tree, author, branch, message, time}`, all serialized with rmp. Ids are BLAKE3 of the encoding.
* **Branches & op log:** `refs.json` is replaced atomically (write tmp + rename). An append-only
  `oplog` records every head move `{op, branch, old, new, time, description}`, which gives undo
  and crash recovery. Branch moves use compare-and-swap per branch, so different branches never block each other.
  Deleted branches keep their changesets until op-log retention expires (30 days, with a floor of the last 50
  entries per live branch); compaction then replaces the dropped entries with a leading `snapshot` record, and
  `undo` stops there.
* **Actors (Erlang-style):** `Repo::workspace(branch, workdir) -> WorkspaceHandle`. The handle spawns a
  `BranchActor` (tokio task + mpsc mailbox) that owns the working copy and its dirstate
  (`path → (mtime, size, ino, hash)`). Messages: `status`, `diff`, `commit`, `delete_file`,
  `restore`, `sync_from(branch)` (merge), `close`. A supervisor restarts a crashed actor from the
  op log. Working copies are cloned file by file (APFS `clonefile(2)`, else copied) from one shared cache of
  file contents, `$MLC_HOME/cache/fp`. Moving a working copy to another change re-links only the changed files
  (`docs/VCS_FINGERPRINT_PLAN.md` §4.1).
* **Per-file history:** every file in a tree carries a file version `{contents, parents, change}`, so each file
  has its own history (Mercurial filelog style) and its own common ancestor. Explicit moves
  (`commit_changes(.., moves, ..)`, `WorkspaceHandle::move_file`) and exact-content renames carry history.
* **Merge:** per file, Mercurial style (§5): same contents → only one side changed since the file's own
  ancestor → descendant wins → line premerge (`diffy`) → otherwise the file *waits for a decision*. No conflict
  markers are ever written. A waiting merge is a durable record (`merges/<id>.merge`, a GC root) with, per file,
  the candidate versions shown as the change that introduced them (author, message), and a pick with who and
  why. `resolve_merge_file`, `ask_merge_file`, `finish_merge` (refuses while anything waits) and `abort_merge`.
  The agent whose branch is involved proposes picks; a person sees and can change them, and finishes merges into
  other branches (§6.1).
* **API:** `Repo::init_or_open(dir)`, `import_dir(root, branch, author, msg)` (respects
  .gitignore and skips `.git`), `branches`, `head`, `create_branch(name, from, owner)`,
  `log(branch, limit) -> Vec<ChangesetInfo>`, `diff(cs) -> Vec<FileChange>`, `read_file(cs, path)`,
  `merge(branch, into)`, `export_git(branch, git_root) -> sha` (gix: writes a commit on branch
  `malachite/<branch>` without touching the user's checked-out branch or worktree).
* Tests: round-trips, a concurrency test (64 actors × 200 commits on separate branches, then merges),
  and an `#[ignore]` stress test of 1M blob writes reporting throughput.

### mlc-index — the codebase index ("git index for LLMs")
* `CodeIndex::open(index_dir, root)`. `refresh() -> IndexStats` is incremental: a (mtime, size)
  fast path, then a BLAKE3 check, using the `ignore` parallel walker and rayon parsing.
* Symbols come from tree-sitter queries per language (Rust, TS/TSX, JS, Python, Go, C) written in
  this crate: definitions with kind, scope (impl/class), 1-based line, and signature (first line, trimmed).
* `search_symbols(query, limit)` is fuzzy with `nucleo-matcher` over `name` and `scope::name`,
  boosted for exact/prefix and definition kinds. `grep(regex, limit)` searches file contents with
  memchr/regex prefilters. `outline(path)`.
* `repo_map(budget_tokens, focus)` is a compact, token-budgeted project outline: a directory tree
  plus top-level signatures per file, ranked by focus-query relevance, then by symbol centrality
  (how often the name appears in other files), then by recency. This is what agents get injected
  instead of the whole codebase.
* The snapshot (`snapshot.bin`, rmp) is saved after refresh and loaded on open. `watch()` uses notify
  with a debounce to refresh changed paths.
* Targets: a 10k-file repo cold-indexes in under 3s, warm-opens in under 200ms, and searches in under 10ms.

### mlc-memory — fuzzy-first memory retrieval
Spec and current mapping: `docs/specs/memory-retrieval.md`.
* `search(cfg, source, pins, req, session)` is pure. `MemorySource` loads the scope's records (one project plus
  the global tier) once per call, and only after the queries are checked. `PinResolver` gives the current version
  of a pinned path (and whether a record's change is in that history), and is asked only for returned hits and
  for matches the session already received. Nothing is indexed or pre-scanned.
* It scores with `mlc_index::FuzzyMatcher` over title, tags and body, then ranks by a weighted sum of lexical
  score, graph proximity to the current record, recency, fan and ancestry. The weights are constants at the top of
  `retrieval.rs`, overridable in `$MLC_HOME/memory/weights.toml`. A missing signal counts as neutral. The
  non-lexical weights add up to half the lexical one. Queries are lowercased and stripped of edge punctuation
  before matching. Unindexed records take part in the graph but are never matched.
* Each query returns at most 10 hits, each with a bounded snippet, provenance and a stale flag. It also returns
  batches, the alias map (`aliases.toml`, applied before scoring), session dedupe, hints for short or empty
  queries, and low-confidence near-misses.
* `seed` builds `aliases.proposed.toml` from decision titles and change messages. It never writes `aliases.toml`.
* `check_write` bounds the record sizes and requires unindexed records to point at room messages. The records
  themselves live in `mlc-store` (`memory_records`, `memory_pins`, `memory_edges`, `memory_messages`).
* mlcd (`crates/mlc-daemon/src/memory.rs`) serves `MemorySearch` and the agents' `memory_search` tool through
  one function: same records, same ranking, same staleness (pins against each project's `main`; a record written
  on a change not yet on `main` is not stale). Only the session differs: an agent's lasts while it runs and is
  held for the whole of each search; a person's is the one call. Another project's unreviewed global records are
  not shown to a project.

### mlc-agent — agent runtime
* Defines `AgentEnv` (async trait, implemented by the daemon). It covers: emitting `Event`s and
  persisting messages, file ops inside the workdir, `exec` through policy and sandbox,
  `check_permission` → may raise a `PermissionRequest` and await the human, index queries,
  channel listing/reading/posting within the category, and VCS commit/status/diff/delete.
* `spawn_agent(info, backend: mlc_llm::Backend, env) -> AgentHandle` (mailbox:
  `UserMessage`, `Deliver { delivery, room_label }`, `Cancel`, `Stop`, `SetMode`). One tokio task per agent.
  A `Deliver` (mention, routed message, hand-off) becomes a `UserInput` with `mentioned_by`.
  `UserInput::turn_text` adds a one-line header (who, where, why, other agents, memory ids) unless a person wrote
  in the agent's own room. `AgentHandle::current_input()` and `turn()` let mlcd check what a turn answers.
* **Chat loop** (OpenAI/xAI/mock): build `ChatRequest` = harness system prompt + spec prompt
  + repo map (budgeted, announced as `Part::ContextInjected`) + transcript + tools. Stream into a
  `Streaming` assistant message (deltas → `Event::MessageDelta`). Execute tool calls → `ToolCall`/
  `ToolResult` parts, and loop until `EndTurn` (max 64 steps). Auto-commit after the turn if
  anything changed (`Part::Commit`). Compact when estimated tokens exceed 70% of the window by
  summarizing the older half into one turn.
* **Agent loop** (Claude Code): forward the user text to `AgentSession::send` and map events to parts.
  Auto-commit after `TurnDone`.
* Tools (names are stable because they are exported over MCP): `read_file, write_file,
  edit_file, delete_file, list_dir, bash, search_symbols, grep, repo_map, outline,
  list_channels, read_channel, post_message, commit, vcs_status, vcs_diff`, and `memory_search,
  memory_get, memory_write` (offered only when `AgentEnv::has_memory()`; `memory_get` shows the room
  messages a record points at, through `AgentEnv::memory_messages`).
  `tool_defs(for_external: bool)`: external (Claude Code) agents get only the collaboration,
  index and VCS tools, because they have their own file and shell tools.
  `invoke_tool(name, input) -> ToolOutput` is also used by the daemon for `Request::InvokeTool`.
  `finish_task { summary }` is always offered: it ends the task (not the agent) and frees its build dir and temp
  files through `AgentEnv::release_task`.
* **Coordinator** (the built-in `@chordinator`, `prompt::is_coordinator`): `agent_tool_defs_for(env, ctx,
  external)` offers it only `COORDINATOR_TOOLS` (`agent_status, agent_on, assign_task, schedule_add,
  schedule_list, schedule_remove`, carried out by `AgentEnv::coordinate(CoordinatorAction)`) plus rooms and memory
  tools. Workers never get those tools, and calls across the line are refused. Its system prompt is
  `AgentEnv::coordinator_prompt` (the user's file) plus `prompt::coordinator_system_prompt`'s context (which also
  says its posts never reach agents: `@name` in a post is for people, `assign_task` hands work over). It gets no
  repo map and no `ContextInjected`; `tests/coordinator.rs` checks this with a counting env (no index, file or
  repo-map call, and `memory_search` before the hand-off). A Claude Code Chordinator is started with
  `--disallowedTools` (`prompt::COORDINATOR_DISALLOWED_CLAUDE_TOOLS`, through
  `AgentSessionConfig::disallowed_tools`): no Read/Grep/Glob, Bash, edits or Task/Agent sub-agents.
* `AgentHandle` reports the current task (the first line of the message that started the turn), last activity,
  whether the backend process is resident and whether an input is waiting (`has_pending_input`: sent, no turn
  has taken it yet). Before starting a queued input the actor reads its whole mailbox, so a `Stop` sent after an
  input wins. When it stops, the inputs no turn took (queue and mailbox) go to `AgentEnv::inputs_dropped`. An idle Claude Code process is stopped after `idle_stop` (10 min)
  and `AgentEnv::process_released` is called; the actor stays and resumes the session on the next message.
* Tests use `mlc_llm::mock::ScriptedChat` and a fake in-memory `AgentEnv`.

### mlc-daemon — `mlcd`
* Wires everything: `Daemon::start(config) -> DaemonHandle`, which is usable in-process from tests.
  It serves the Unix socket at `paths::socket_path()` (replacing a stale socket, and refusing to start if
  another daemon answers `Hello`). One task per connection with subscription filtering.
  It has a global `broadcast<Event>` bus, and a lagging client gets `Event::Lagged`.
* Implements every `Request`. CreateCategory = store + `vcs import_dir(root)` into `main`
  + index open/refresh in the background (`IndexUpdated`). SpawnAgent = create a room per placement,
  create branch `agent/<slug>-<4 chars>` from `main`, materialize the workdir, and start the agent actor
  with its backend. SendMessage to a room with a live agent forwards to it. `AuthorizeTool` maps
  Claude Code tool names: `Bash` → `check_command`; `Edit|Write|MultiEdit|NotebookEdit` → path
  inside workdir; `Read|Grep|Glob|LS` → allow except secret dirs; `mcp__malachite__*` (external and
  coordinator tools; `InvokeTool` checks the agent's own offer) → allow;
  others → Ask. For `@chordinator` every Claude Code tool but the todo list is denied. Approvals and pending permissions are persisted through the store and reloaded on start.
* Lifecycle (`lifecycle.rs`): `AgentOn` / `AgentOff` / `AgentStatus`, `StopAgent` (= off with confirm), the
  online cap and LRU eviction (`Activity`, persisted as `agents.last_active_ms`), and restore of online agents on
  start. Spawn, on and off are serialized by `core.lifecycle`. Setting `agents.max_online` applies at once (idle
  agents only). Every running actor counts against the cap, an agent in error included; one with an input
  waiting counts as busy. Spawn checks the cap first (`room_check`) and evicts only after its branch, working
  copy and room exist (a failed spawn turns nobody off).
* Mentions and routing (`routing.rs`, DECISIONS 85–86, 89): `post_human` keeps the message, parses its mentions
  and delivers to each named online agent. Offline and unknown names give `MentionOutcome`s. A message that names
  no agent follows the rule (`routing.toml` default agent → the room's agents → request → `@chordinator` → chat).
  `Dispatched` is the (message, agent) ledger that makes every path deliver at most once; an entry is released
  when the delivery can't be handed to the actor and when an actor stops before a turn took it
  (`DaemonEnv::inputs_dropped`). `@words` that name no agent at all (`@types/node`) don't address the message:
  they are `Unknown` and the rule routes it as written. `@chordinator` gets `Coordinator` only when a named
  worker actually got the message. After a failed turn the Chordinator still takes deliveries while its actor
  runs (`can_take`). `PostMessage` answers `PostResult`; `SendMessage` routes the same and adds system notices.
  `AgentOn { deliver }` uses `deliver_existing`.
* Chordinator (`chordinator.rs`, DECISIONS 87–88): `write_defaults` (`routing.toml`, `agents/chordinator.md`,
  written once, never overwritten). `ensure_all` on start and `ensure` on `CreateCategory` (config flag
  `chordinator`, default true; tests that count agents turn it off). Also `default_provider`, and
  `coordinate(CoordinatorAction)`: status text, `agent_on`, `assign_task` (memory search this turn, readable ids,
  not already delivered, online, rate-limited; claims the message for the worker before posting the hand-off, so
  parallel calls hand it over once; delivers `Delegated`), and schedules through `subzero::proxy`. The agent mlcd
  created is recorded in the setting `agents.chordinator_of.<category>`; another agent called `chordinator` is
  renamed aside (`chordinator-2`) by `ensure`. `DeleteChannel` refuses the Chordinator's channel. `DaemonEnv::memory_search` records the turn for that check. Tests:
  `tests/mentions.rs`.
* Message persistence: insert on create, apply deltas in memory, upsert on finish plus a
  throttled checkpoint every 2s.
* `ProviderId::Custom("mock")` is always registered (`ScriptedChat::echo()`) so the whole stack
  can be demoed and tested without accounts.
* Binary `mlcd [--socket P]` logs to `paths::log_path()` and stderr.
* Integration tests start the daemon in-process on a temp `MLC_HOME`, then exercise category, channel, mock agent,
  streamed reply, history, permissions, VCS log and symbol search through `mlc-client`.
* Schedules (`schedules.rs`, DECISIONS 90 and 94). `ScheduleAdd` through the `Subzero` proxy has its target
  checked: a text channel, or an agent resolved to its id.
  * After each sub-zero (re)connection, `ScheduleUndelivered` is drained before events are pumped. Each
    `ScheduleFired` is posted as a System message (`ScheduleRun::render`) and then acknowledged
    (cumulatively). A `seq` that doesn't follow the last one posted, or a lagging event receiver, drains the
    outbox first, so the acknowledgement never passes a run that wasn't posted.
  * Channel target → that channel. Agent target → its room, plus handed to it if it is live (prefixed with
    a note that the output is data, not instructions). No target → `#schedules` (system category, else the
    oldest project).
  * `tests/schedules*.rs` run a real in-process sub-zero with a hand-driven clock.
* Attachments (`attachments.rs`, C4): `AddAttachment` stores a picked file or pasted bytes under
  `<data>/attachments/<2 hex>/<id>`, where the id is BLAKE3 (derive-key mode) of the name and the content
  (`attachments::content_id`), with a `<id>.json` sidecar (name, mime, kind, language). One id is one name and one
  content, so an id never changes what it resolves to; the same name and content is stored once. It refuses
  anything over setting `attachments.max_bytes` (default 25 MiB) with "x is 30 MB; attachments can be at most 25 MB
  (setting `attachments.max_bytes`)", folders, special files and secret paths. A stored copy whose bytes differ is
  replaced on upload. `ReadAttachment` answers the stored path after checking size and hash (a damaged copy is
  refused). `attachments::resolve(ids)` gives the `Part::Attachment`s for `PostMessage` (C1), with the same check.
  Nothing is deleted yet.

### mlc-cli — `mlc`
`mlc subzero install|uninstall|status` (the LaunchAgent; the user runs it), `mlc sz …` (processes, budget,
daemons, UI builds), `mlc daemon` (enables sub-zero's `mlcd` daemon and waits for its socket; `--stop`
disables it; `--foreground` execs mlcd unsupervised for debugging). Everything else refuses to run without
sub-zero. Also:
`status`, `login|logout <provider>`, `cat ls|new <name> <path>|rm`, `ch ls|new [--forum]`,
`thread new`, `send <room> <text>`, `tail <room> [-f]`, `chat <room>` (interactive REPL with
streamed output), `agent spawn|ls|stop|on|off|status|mode` (`off` asks for `--confirm` when the agent is busy),
`perm ls|allow|deny`, `policy check <cat> <cmd>`,
`search`, `grep`, `map`, `vcs log|branches|diff|merge|export|undo|deleted|recover|conflicts|pick|show|finish|abort`,
`memory search|get|add|review|seed-aliases <project|global> …`,
`schedule add "<cron>" "<command>" [--to project/#channel|@agent] [--label …]|list|remove|pause|resume <n>`
(through mlcd's sub-zero proxy), and `mcp --agent <id>` (→
`mlc_claude_code::mcp::serve_stdio`). Rooms are addressed as `project/#channel`,
`project/forum/<thread title or id>`, or by raw ids. `--json` prints machine-readable output.

### mlc-subzero — `subzero`, the init system
Owner decisions are recorded in DECISIONS 17–30. The contract is `mlc_protocol::subzero`, and the client is
`mlc_client::subzero::SzClient`.
* **Scope:** only Malachite's processes (everything it spawns and their descendants). It never monitors or touches
  the user's other processes.
* **Boot:** LaunchAgent `dev.malachite.subzero` (RunAtLoad, KeepAlive) runs `subzero run`.
  * `mlc subzero install` is an explicit user action; agents can't run `launchctl`.
  * **Without the LaunchAgent, Malachite refuses to run** (CLI and UI).
  * Tests set `MLC_SUBZERO=inproc` together with `MLC_HOME` and run `SubZero::start` in-process.
* **Daemons:** `$MLC_HOME/daemons/<name>.bash`.
  * Settings go in a header: `# mlc: description=… mem=2G cpu=2 restart=always|on-failure|never`.
  * Enabled = a symlink in `daemons/enabled/`.
  * They run as `/bin/bash <script>` with `MLC_HOME`, `MLC_BIN_DIR`, `MLC_SZ_RUN` and the tag.
  * Only enabled daemons may run without an end. `mlcd.bash` ships with Malachite and is enabled at install.
* **Tracking:** a 500 ms scan of `proc_listallpids` → `PROC_PIDTBSDINFO` → `KERN_PROCARGS2` env, which finds
  `MLC_SZ`. On top of that:
  * kqueue `EVFILT_PROC` reports exits and forks right away.
  * Ancestry memory: a child seen under a tracked parent stays tracked after it is reparented.
  * Identity is (pid, start time).
  * Processes tagged by a previous run are reaped at start.
* **Budget:** CPU = all cores; RAM = total − 4 GiB headroom; GPU memory = 12 GiB assumed (unified memory, so it is
  counted in `ri_phys_footprint`).
  * mlcd and the UI get a reserve; every live agent gets an equal share of the rest, covering its whole subtree.
  * Overrides go in `subzero/config.toml`.
* **Enforcement (graduated):**
  * `PRIO_DARWIN_BG` (efficiency cores, throttled I/O), then SIGTERM to the group after a grace period, then
    SIGKILL.
  * Every step is an `SzEvent::Enforced`, which mlcd posts as a system message into the agent's room.
  * CPU must stay over budget for 10 consecutive samples before enforcement starts.
* **Lifetimes:** every process has an effective timeout.
  * The spawner's deadline (`MLC_SZ_DEADLINE_MS`) wins. Otherwise the estimate = max(rule, p95 × 2), from
    `subzero/rules.toml` plus `history.json`.
  * Grace: up to 2× the estimate, then `Overdue` + `NeedsAttention`, and the GUI offers Extend / Kill / Make daemon.
  * **Unbounded** processes (no estimate) are shown in the GUI and **never auto-closed**. Budget enforcement still
    applies to them (the tar-pit / miner case).
  * Agent backend processes hold a **lease** that mlcd renews while the agent works. mlcd stops an idle
    `claude -p` after 10 minutes and resumes it with `--resume`.
* **UI ownership:** `malachite` is a thin launcher (`SzRequest::LaunchUi`). sub-zero runs
  `ui/builds/current/malachite-ui`.
  * A crash restarts the UI. A crash within 30 s of an apply rolls back to `previous` and marks the build Bad.
  * `StageUiBuild` → "Apply new UI" card → `ApplyUiBuild`. Agents in mlcd never stop.
* **Schedules** (`schedules`; agentic-ui Part 4; DECISIONS 77, 90–94). No external cron is involved.
  * Store: `subzero/schedules.toml`. One `[[schedule]]` per entry, run state included. It is human-editable,
    written atomically and in place (`toml_edit`: comments and unknown keys survive). It is re-read whenever
    it changed (mtime, size, inode) before the schedules are read or written, so no write covers an unseen
    edit. Ids given to entries without one are written back at once. A broken edit is never overwritten.
    `subzero/schedule-state.json` holds the outbox and counters.
  * Loop: the `subzero-schedules` thread, with 5-field cron in local time against a `ScheduleClock` (system,
    or `ManualClock` in tests, whose offset can change at given instants). Daylight-saving changes follow
    Vixie cron: fixed-time jobs run once for a skipped hour (at the change) and once for a repeated hour;
    wildcard jobs follow the clock.
  * A run is `/bin/bash -c` in `$HOME`. It is tagged `other:schedule:<id>`, has its own process group and is
    registered `Bounded` with its deadline (30 min, or a user rule × grace). TERM → KILL. Leftovers in the
    group are stopped and the owner is released.
  * stdout and stderr tails are capped at 16 KiB. Each run is recorded in the store, goes to the outbox
    (≤ 200) and is published as `ScheduleFired`.
  * Catch-up: a schedule more than a minute late runs once, marked `catch_up`. A failing command keeps its schedule.
  * Requests are served off the supervisor lock. Shutdown waits up to 3 s for running commands, which are then
    stopped.
* **Modules:** `proc::{darwin, table}`, `budget`, `estimate`, `enforce`, `daemons`, `launchd`, `ui`, `supervisor`,
  `server`, `schedules`. The library depends only on `mlc-protocol`.

### mlc-protocol / mlc-client — agentic-UI contracts
The contracts for persistent agents, mentions, routing, schedules, attachments and slash commands
(`docs/specs/agentic-ui.md`, "Contracts (C0)"). The modules are `lifecycle`, `mention`, `routing`, `cron`,
`schedule`, `attachment` and `slash`. The parsers (`mention::parse`, `cron::CronExpr`, `slash::parse`,
`attachment::detect`) are pure, so the composer, the CLI, mlcd and sub-zero share one behaviour. Each is
unit-tested there.
* `mention::handle` turns any agent name into a token `find` reads back as itself (runs of characters a mention
  can't hold become `-`), so `@` + a handle always reaches that agent.
* `attachment::sniff_mime` calls content HTML when its first tag, after a BOM, whitespace, comments and `<?…?>`
  prologs, is `<!doctype html` or an HTML tag (the WHATWG sniffing list plus document-level tags).
* Requests: `AgentOn` / `AgentOff` / `AgentStatus`, `PostMessage`, `AddAttachment` / `ReadAttachment`.
* Sub-zero requests: `SzRequest::Schedule*`. Events: `SzEvent::ScheduleFired` and friends.
* `mlc-client` adds typed helpers on `Client` (schedules go through the `Subzero` proxy) and on `SzClient`.

### Resource discipline (applies to every crate)
* **UI:**
  * The Dock drops the entity of any widget that isn't rendered (hidden tab, closed pane) and keeps only its
    `save_state`; it recreates the widget through the `WidgetRegistry` when it is shown again. Panes hold
    `Tab { id: TabId, slot: Live(AnyWidget) | Dormant { state, meta } }`. `TabId` is stable, while the entity id
    changes on every rebuild, so use the `*_tab` Dock methods (`find_tab_by_kind`, `activate_tab`,
    `is_tab_visible`, …) for hidden tabs. Anything a widget wants to keep across hiding must be in `save_state`.
  * Rendered widgets are memoized with `AnyView::cached`, and `cx.notify()` is called only on real change.
    AppStore notifies only on a revision change. `meta_revision` and per-room revisions let views re-render
    only for what they show.
  * AppStore drops a room's data (history, diffs, search results) as soon as nothing displays it. Views hold a
    `RoomInterest` (`AppStore::watch_room`), and the data is re-fetched when a room is watched again.
* **CLI create-wait-delete:**
  * Follow and REPL modes (`tail -f`, `chat`, `send --wait`) exit after 10 minutes of silence. The global
    `--for <dur>` (at most 24 h, no "forever") bounds the total time instead.
  * One-shot requests have a 30 s deadline, paused while a prompt waits for the user. A timeout exits with
    code 124.
  * `mlc mcp` ends on stdin EOF, when its parent dies, or when its mlcd connection closes.
* **Agents are persistent** (DECISIONS 45, 80–84; `docs/specs/agentic-ui.md` Part 1):
  * Lifecycle is derived from `AgentState` (`Lifecycle`: busy, online-idle, error, offline). `finish_task
    { summary }` ends a task, not the agent: it posts "Task finished.", and `AgentEnv::release_task` removes the
    per-task target dir and the sandbox tmp dir. The working copy, branch, session and history stay, and the agent
    is online-idle for the next message.
  * At most `agents.max_online` (default 8) agents are online. Coming online turns off the least recently active
    *idle* agents (never a busy one, never `@chordinator`); if busy agents alone fill the cap, it is refused. Going
    offline (`/agent off`, eviction) stops the actor and releases the same per-task dirs.
  * An idle Claude Code process is stopped after 10 minutes (`IDLE_RELEASE_MS`) and sub-zero is asked to end what
    it left (`AgentEnv::process_released` → `ReleaseOwner`); the agent stays online and resumes with `--resume`.
  * After an mlcd restart the agents that were online come back, most recently active first, up to the cap.
  * Every exec, and the Claude Code process, gets `CARGO_TARGET_DIR=paths::target_dir(cat, agent)`, plus
    `RUSTC_WRAPPER=sccache` with a per-agent server when sccache is installed.
  * Orchestrators still prefer a separate agent per task over one ever-growing task.
* **Artifacts:**
  * Reasoning streams to the UI and is never kept: not persisted, not re-sent (encrypted items included), dropped
    at the end of the turn.
  * Temp files are released when their consumer finishes; shared-cache entries no head or live working copy needs are released by GC. VCS GC collects the rest
    (`docs/VCS_GC_PLAN.md`).
* **Delegation:** a `delegate` tool runs a sub-task through an installed subscription CLI (claude now; codex/gemini
  auto-detected; `MLC_DELEGATE_PATH` overrides the lookup) as a supervised child that is created, awaited and
  deleted. It is offered only when a CLI exists, is gated like a network command (signature `delegate <cli>`), and
  is answer-only (DECISIONS 37). Code search always stays on mlc-index.
* **Spawn reports:** macOS hides the environment of platform binaries from other processes, so spawners call
  `mlc_protocol::subzero::report_spawn` and mlcd forwards it as `SzRequest::Register` (DECISIONS 31).
* **VCS GC (M4):** automatic and invisible (`docs/VCS_GC_PLAN.md` §0). mlcd collects a category when its agents
  are idle, no commit, merge or checkout is in flight, and the store has grown by more than 50k objects, holds more
  than 64 segments, or was last collected 6 h ago. Errors back off exponentially; a cycle that would hold up a
  writer longer than `GATE_BUDGET` gives up and retries. There is no GC request, command or setting, and reports
  only reach `tracing` logs. Recovery is porcelain: `mlc vcs undo <project> [branch]`, `mlc vcs deleted <project>`
  and `mlc vcs recover <project> <branch>` (`VcsUndo`, `DeletedBranches`, `RecoverBranch`). Chat is not a root: an
  old commit card whose change was released says "This change is no longer available." Diagnostics (`fsck`,
  dry-run reports) live in the developer-only `mlc-vcs-dev` binary.

### System category (agentized UI)
* mlcd creates the **"Malachite"** system category once. It has a `#ui` channel where you ask for widgets.
* KDL widgets live in that category's VCS. Its root is a daemon-owned dir, and `main` is materialized to
  `paths::ui_widgets_dir()` after every merge into `main`.
* Rust UI changes: an agent works on the Malachite source category, builds `malachite-ui`, runs the UI tests, then
  calls `stage_ui_build`. That puts a card in front of the human, and nothing goes live without a click.

### UI crates (GPUI, `gpui/` local checkout)
GPUI 0.3 API notes: the entry point is `gpui_platform::application().run(|cx: &mut App| …)`.
`cx.open_window(opts, |window, cx| cx.new(|cx| View::new(window, cx)))` returns a Task; call
`.detach_and_log_err(cx)`. Views implement `Render`. Read `gpui/crates/gpui/examples/`
(input.rs for text input, uniform_list.rs/list_example.rs for virtual lists,
data_table.rs, popover.rs, drag_drop.rs, tree.rs) and `gpui/docs/`; don't guess APIs.

* **mlc-ui-theme** (written): `Theme` Global, `cx.theme()`, `color_for(name)`.
* **mlc-ui-kit**: Button (primary/ghost/subtle/danger), IconButton, Chip, Badge, Avatar
  (initials, colored by `color_for`), StatusDot, TextInput (single-line, based on examples/input.rs),
  TextArea composer (multi-line, Enter submits, Shift-Enter adds a newline), Collapsible, Tabs bar,
  Markdown renderer (pulldown-cmark → elements: headings, paragraphs, lists, emphasis, inline
  code, fenced code blocks in mono on `code_bg`, links), CodeBlock, Modal (overlay + card) and
  simple Form helpers, Tooltip, Divider, and a small fuzzy filter helper. Icons are unicode glyphs.
  `CopyButton` (copies a fixed text exactly, check mark for 1.5 s) is used by `CodeBlock` and the chat's message
  rows. `highlight` is a small lexical highlighter (comments, strings, numbers, keywords, constants, types,
  attributes; diff / markdown / XML line rules) with theme colors, linear in its input (unclosed constructs
  included); `CodeBlock::syntax(lang)` highlights while rendering, `CodeBlock::spans(..)` takes spans computed
  ahead. `MarkdownDoc::parse` highlights fenced blocks once (`MarkdownDoc::code`, tabs expanded); the Markdown
  element draws those spans and never highlights while rendering.
* **mlc-ui-workspace**: the `Widget` trait (`kind`, `title`, `save_state`). `WidgetRegistry` Global
  maps a kind to a factory `(serde_json::Value, &mut Window, &mut App) -> AnyWidget`. `Dock` entity:
  a layout tree `Split{axis, children, sizes}` | `Tabs{widgets, active}` with draggable resize
  handles, a tab bar, close/split commands, and `LayoutSnapshot` (serde) save/load. Widgets never
  reference each other.
* **mlc-ui-state**: `DataSource` trait (`call(Request) -> BoxFuture<Result<Response,String>>`,
  `events() -> futures mpsc receiver`). `DaemonSource` runs one std thread with a Tokio runtime and an
  `mlc_client::Client`, auto-starts `mlcd` if needed, and reconnects. `MockSource` is an
  in-memory implementation of the protocol with a fake streaming agent (reasoning, a tool call,
  a permission request), so the UI runs with no daemon. `AppStore` (gpui Entity): categories,
  channels, threads, messages per room (lazy History), agents, permissions, auth, selection,
  and connection state. It applies `Event`s and exposes actions (select_room, send_message,
  create_*, spawn_agent, stop_agent, resolve_permission, set_mode, search_symbols, log/diff…).
  Agentic UI (`agentic.rs`, C4): actions `post_message` (PostMessage, `SendMessage` fallback), `agent_on/off/status`,
  `run_slash` (C0 `slash` command → request → `CommandReply`), `add_attachment` / `read_attachment`; pure helpers
  `mention_candidates` (online first, `@chordinator` always), `slash_suggestions`, `composer_token`,
  `complete_mention`, `describe_reply`, `post_notices`. The mock implements the lifecycle (busy confirmation,
  online cap), mention routing and in-memory attachments (`mock/agentic.rs`).
* **mlc-ui-nav**: `SidebarWidget` (app title, a big "New agent" button, collapsible
  uppercase category headers with a + menu, `#` channels, `▤` forums with nested threads and relative
  times, agent presence dots plus state, an attention highlight for pending permissions, and an auth/account
  row at the bottom), `ForumWidget` (post cards plus "New post"), `AgentsWidget`, and a `CommandPalette`
  (cmd-k: fuzzy jump to a room).
* **mlc-ui-chat**: `ChatWidget` (header: room name, model chip, permission-mode chip, Chat |
  Trajectory tabs. Virtualized timeline: author, time, markdown text, collapsible reasoning,
  compact tool call/result rows, "Context injected · N tokens", commit rows, permission cards with
  Allow once / Allow always / Deny, a red "This turn failed" status, and a streaming indicator.
  Composer card at the bottom with a mode chip; Enter sends). Trajectory tab = the chronological tool
  and commit timeline. `DiffWidget` (VCS log + colored diff). `SymbolSearchWidget`.
  The composer (`chat/composer.rs`, C4): `/` suggestions and commands with inline answers (a busy `/agent off`
  asks, then sends `confirm_busy`), the `@` list (up/down, enter/tab, escape), "Bring online" / unknown-name
  notices after posting, and attachments from the + button (file picker), drag-and-drop and paste (images, file
  references) shown as chips and sent with the next message. Keys are captured on the composer box before the
  text area sees them. Pastes over 8 MiB go to mlcd as a file under their own name in a staging folder of their
  own (removed after the answer). Showing another room drops the suggestion state, the command answer and the
  notices (late answers about the old room are ignored); chips stay only within their project.
  Copy and attachments (C5; `attachment.rs` decides, `chat/attachments.rs` fetches and draws): every text row
  has a "Copy message" button shown on hover (the message's text parts joined by a newline, exactly), fenced
  code blocks copy just their code; a message of attachments only has the button on its first attachment row
  (copies the names). `Part::Attachment` rows render by `attachment::effective_kind` (the
  carried kind checked again with `attachment::detect`; HTML by any signal, or a disagreement, is download
  only), one path for agents and people: images are decoded by the widget in the background
  (`chat::attachments::decode_image`: GPUI's raster decoder with limits, else the bytes as an SVG that can't read
  any file) and drawn with `ImageSource::Render`, so GPUI's path loader (which follows SVG file references and
  caches every image for the app's life) is never used; the decoded images are released (also from the sprite
  atlases) when the widget shows another room or is dropped. Click to expand. Text and code are read through
  `ReadAttachment` (at most 256 KiB / 5000 lines, lines over 2000 bytes cut for display),
  sanitized (ANSI sequences, control and bidi characters removed), highlighted, collapsed past
  `COLLAPSE_LINES` (40) or `COLLAPSE_BYTES` (6 KiB) with "Show all"; PDFs (GPUI has no PDF renderer), HTML and
  everything else are download links with a file-type icon and are never read to render. "Save…" asks where
  (`prompt_for_new_path`, Downloads first) and copies the stored file there.
* **mlc-ui-kdl**: live KDL widgets (kind `kdl:<stem>`) from `paths::ui_widgets_dir()`.
  * Nodes: `col`, `row`, `text`, `badge`, `dot`, `button`, `list`, `if`, `divider`, `spacer`.
  * `bind="path"` reads from an AppStore snapshot (`rooms`, `agents`, `procs`, `budget`, `selection`, …).
  * `on-click="action arg…"` uses a fixed action set (select_room, send_message, spawn_agent, stop_agent,
    open_widget, …).
  * A parse error keeps the last good version and shows the error inline.
* **mlc-ui-system**: `ProcessesWidget` (`processes`), `DaemonsWidget` (`daemons`), and the "Apply new UI" overlay card.
* **mlc-ui-app** (`malachite`): theme init, widget registration, a window (1440×900), and a default
  layout of `Sidebar | Chat | Tabs[Agents, Diff, Symbols]`, persisted under setting `ui.layout`.
  `--mock` / `MLC_UI_MOCK=1` uses MockSource. Keybindings: cmd-k palette, cmd-n new agent. Dialogs:
  new category (name + path), new channel/forum/post, spawn agent (provider, model, placement,
  prompt), login.
