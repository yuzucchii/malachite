# Malachite — architecture & crate specs

Malachite is a multi-agent coding harness: a headless Rust core (the daemon `mlcd`, the command line `mlc`, the supervisor
`subzero`) and a GPUI desktop app (`malachite`). It is organized like a simple Discord:

```
Category  = a project (root dir + version control + code index)
├── # text channel     one agent (or people) per channel
├── ▤ forum            each post (thread) is a room of its own; good for one agent per task
└── …                  every agent can READ every room of its own category, never of another one
```

What matters, in this order: **it works from end to end**, it is fast, it stays simple, and its layers do not depend on
each other.

What is built and what is not: `docs/ROADMAP.md`. Why something is as it is: `docs/DECISIONS.md`. One feature in depth:
`docs/specs/`.

## Processes and layers

```
 GPUI app (malachite)            CLI (mlc)            Claude Code (claude -p), Grok, ADK runner
      │ mlc-ui-state                │                       │ MCP stdio
      └──────── mlc-client ─────────┴──── mlc mcp ──────────┘
                     │  Unix socket, length-prefixed JSON (mlc-protocol::wire)
                     ▼
                mlcd (mlc-daemon) ── event bus (tokio broadcast<Event>)
   ┌───────┬────────┬──────────┬────────┬────────┬────────┬─────────┬────────┬────────┬────────┐
 store   auth    providers   claude-  policy   vcs      buildstore index    memory   skills   agent
 SQLite  OAuth,  OpenAI,xAI, code,    parser,  files,   packed     tree-    search   shelves, actors,
         keys    OpenRouter, adk      locks,   changes, builds     sitter,  over     scan     loops,
                 direct APIs          sandbox  merges              fuzzy    records           tools
                                                                 search: Brave, Firecrawl, guarded page fetch
```

| Crate | Depends on (of ours) | What it is |
|---|---|---|
| `mlc-when` | – | Times in English. Only `mlc-protocol` uses it and gives it on as `mlc_protocol::when` |
| `mlc-protocol` | when | The contract: domain model, requests, events, paths, and pure rules that several programs share |
| `mlc-jail` | – | The sandbox on Linux (bubblewrap, seccomp, Landlock). Empty on other systems |
| `mlc-llm` | protocol | Traits of the model backends, and `mock::ScriptedChat` |
| `mlc-client` | protocol | Socket client for mlcd and sub-zero |
| `mlc-store`, `mlc-policy`, `mlc-vcs`, `mlc-buildstore`, `mlc-index`, `mlc-search`, `mlc-skills`, `mlc-auth` | protocol | One library per part of the core |
| `mlc-memory` | protocol, index | Search over project memory |
| `mlc-providers` | protocol, llm, auth | Model APIs |
| `mlc-mcp` | — | The client for MCP servers the owner adds |
| `mlc-lsp` | — | The client for language servers |
| `mlc-claude-code` | protocol, llm, client | The `claude` CLI as a backend, and the MCP server behind `mlc mcp` |
| `mlc-adk`, `mlc-grok`, `mlc-agent` | protocol, llm | Google ADK agents; the `grok` CLI as a backend; the runtime of an agent |
| `mlc-release` | protocol | Signed releases. With the feature `fetch` it has network code |
| `mlc-daemon` | all of the above | `mlcd`. The only crate that puts the core together |
| `mlc-cli` | protocol, client, claude-code, release (`fetch`) | `mlc` |
| `mlc-subzero` | protocol, release (without `fetch`) | `subzero`. No network code in the supervisor |
| `mlc-engine` | protocol, vcs | The server behind a hub. Not part of an installation |
| `mlc-ui-*` | see "UI crates" | The desktop app |

`crates/mlc-sim` is no crate: it holds only data about iOS devices for a widget that is not built.

Rules:
* **`mlc-protocol`, `mlc-llm` and `mlc-client` are contracts.** They change only by adding. A new feature adds a string to
  `build::caps`; `API_LEVEL` goes up only when older programs could not understand the wire any more.
* Core library crates do not depend on each other. The exceptions are in the table: `providers → auth`,
  `claude-code → client`, `memory → index`, and on Linux `policy, claude-code, adk, grok → jail`.
* `mlc-agent` reaches the outside world only through its `AgentEnv` trait. The daemon implements it (`env.rs`).
* The core runs on Tokio. GPUI code never blocks its foreground thread: the app has one Tokio thread for `mlc-client` and
  passes messages over channels.

Updates (docs/specs/updates.md): `mlcd` and `mlc` fetch, verify and stage signed releases into `$MLC_HOME/releases/`. Only
sub-zero switches `releases/current` and restarts things:
```
 feed (https:// or file:///) ──► mlcd update service ─┐                    ┌─► mlcd (restart, health check)
                              ──► mlc update ─────────┴─► releases/<id> ─►│ subzero: ActivateRelease / RollbackRelease
 GUI: Settings, banner, status chip ◄── Event::UpdateChanged             └─► malachite-ui (UI policy: default vs custom)
```

### Process supervision (sub-zero)
```
launchd ── subzero (LaunchAgent dev.malachite.subzero, KeepAlive; on Linux: systemd, malachite.service)
            ├── daemons/mlcd.bash ─ mlcd ─┬─ claude -p … (agent, lease) ─ mlc mcp, Bash tools, LSPs…
            │                             └─ sandbox-exec bash -lc … (bounded, per tool call; on Linux bwrap)
            ├── other enabled daemons/*.bash
            └── malachite-ui (ui/builds/current; hot swap + rollback)
```
Every process carries `MLC_SZ=<run>/<owner>` (and its lifetime, deadline and signature). Children inherit it, so sub-zero
knows whose a process is even when it left its parent. Nothing that Malachite starts is left without an end.
In installed mode (`releases/current` exists) the daemons get `MLC_BIN_DIR=$MLC_HOME/releases/current/bin`, resolved at every
start, and the UI is the release's `malachite-ui`. Without it the programs next to `subzero` are used (dev mode).

## On-disk layout
The data dir is `~/Library/Application Support/malachite`, or `$MLC_HOME`. Tests MUST set `MLC_HOME` to a temp dir. The paths
are in `crates/mlc-protocol/src/paths.rs` and `mlc-daemon/src/config.rs`.
```
mlcd.sock, mlcd.lock, mlcd.log, malachite.db
auth/                         tokens and API keys (0600)
policy.toml, routing.toml     the owner's rules for commands and for messages that name no agent
agents/chordinator.md         the Chordinator's prompt
categories/<project>/
  vcs/                        versions: objects, refs, waiting merges
  index/                      the code index of the project folder
  work/<agent>/               the agent's working copy
  target/<agent>/             its cargo target dir
  inbox/<agent>/              files that were sent to it
builds/                       packed builds of all agents            languages/   presets of the owner, and learned ones
cache/fp/                     file contents that working copies share   cache/storage/   the last look at the disk space
sandbox/                      private caches and temp dirs of sandboxed commands
claude/                       Linux, with MLC_CLAUDE_ACCOUNT_DIR: Claude Code's own state and settings, without the login
grok/agents/<agent>/          the Grok CLI's state and sessions of an agent, without the sign-in
skills/<agent>/<name>/        the agent's shelf, read-only
attachments/, perceive/cache/ files of the chat, and what helpers read in them
memory/                       weights.toml, aliases.toml
catalog/                      the refreshed list of OpenRouter models
subzero/, daemons/            state of sub-zero, scripts of its daemons
ui/{builds,widgets}/          staged UI builds, live KDL widgets
```
Agents, rooms, messages, approvals, permissions, memory records and settings are in the database (`mlc-store`).

The update system adds (docs/specs/updates.md §4.1):
```
releases/
  .lock                       flock for stage / activate / rollback / prune
  current -> <id>             relative symlinks, switched with rename(2)      (installed mode = current exists)
  previous -> <id>
  <version>+<commit12>/       release.json, release.json.sig, meta.json, bin/{mlcd,mlc,malachite,malachite-ui,subzero},
                              assets/…   (read-only after verification; a local import is <version>+dev<digest12>)
  .staging-<id>-<pid>/        in-progress download
  activation.json             an activation in flight (a restarted sub-zero takes it over)
  last-activation.json        how the last activation ended; read once by the mlcd that comes up
updates/                      state.json (anti-rollback floor, last check, staged), trusted-keys.json (a rotated
                              key set), applying.json, lock files
backups/                      malachite-v<N>-<ms>.db snapshots (newest 3) and last-migration.json
defaults-base/                the last shipped version of each managed file
ui/builds/                    shipped imports and staged custom UI builds (origin, built_against, release)
```

`cache/storage/` keeps the last look at the data folder (`index`: folders and
sizes, no contents; `result`), and can be removed at any time; `.removing/` holds what a cleaning is removing (swept at
the start of mlcd). `.checking/<project>.<agent>` is a working copy that is looked through once more before it goes; found
at the start of mlcd it is moved back, because nobody finished the check. Never remove that one by hand.
`auth/` holds tokens and API keys (`<provider>.json` is key slot `default`, more slots under
`auth/keys/<provider>/`; 0600), and `catalog/openrouter-models.json` is the refreshed list of OpenRouter models.

---

## Crate specs

### mlc-store — persistence
`Store::open(path) -> Result<Store>`. `Store` is `Clone + Send + Sync` (Arc inside).
* SQLite via rusqlite (bundled) with `journal_mode=WAL`, `synchronous=NORMAL`, and a foreign_keys pragma.
  It uses one writer connection behind a mutex plus a small pool of read connections.
* Tables: categories, channels, threads, messages (parts as JSON text, read by room and `seq`), `message_cuts` (which
  running turns reach into a page of a room, docs/specs/live-turn.md), the memory tables, agents (AgentInfo JSON +
  `backend_session` text + `last_active_ms`, the LRU key of the online cap, written by `set_agent_active` and read by
  `agents_last_active`), approvals (scope, category nullable, signature, created), permissions (PermissionRequest JSON),
  settings (key → JSON).
* API (sync fns; callers use `spawn_blocking` if needed): CRUD for every entity in
  `mlc_protocol::model`, plus `history(room, before, limit)` (newest-last), `upsert_message`,
  `list_agents(category?)`, `add_approval/list_approvals/remove_approval`,
  `get_setting/set_setting`, and `delete_category` (cascades).
* Schema migrations go through `PRAGMA user_version`. Version 4 added `channels.icon` and `channels.icon_color`
  (names from `mlc_protocol::appearance`, NULL = the default `#` / no color; `set_channel_icon`). Like every
  migration it is one way: an mlcd built before it refuses the database (`SchemaTooNew`).
* Backup before migration (`backup.rs`, docs/specs/updates.md §7.5, DECISIONS 192): before the first migration step
  of an existing database, `VACUUM INTO backups/malachite-v<old>-<ms>.db` (0600; the newest 3 kept), and
  `backups/last-migration.json` `{from, to, backup, ms}` is written before that step with `pending: true` and again
  when the migration committed. A migration that keeps failing reuses one snapshot (a pending marker younger than an
  hour); openers serialise on a lock file in `backups/`. A fresh or up-to-date database takes no snapshot. A failed
  snapshot fails the open before the database is written. `MLC_SKIP_MIGRATION_BACKUP=1` skips it (tests). sub-zero
  reads the marker to restore the snapshot on rollback; `mlc-store` itself never restores.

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
  expiry and single-flights each provider. Also `status()`, `logout()`, and `set_api_key()` (writes the key slot
  `default`; an API key is for providers with no subscription OAuth: xAI, OpenRouter, every catalog provider, custom
  endpoints; env `XAI_API_KEY` and the catalog's `key_env` names).
* **Key slots** (`keys.rs`, DECISIONS 201): several named keys per provider, one active. Files below
  `<auth dir>/keys/<provider dir>/<slot>.json` (+ `index.json` with labels, times, the active slot; mode 0600,
  directories 0700; the legacy `<provider>.json` is slot `default`; the provider directory name escapes every byte but
  `a-z0-9-`). API: `key_slots(provider) -> ProviderKeys` (slots with `mask_hint`s and the keys detected in the
  environment and shell files), `set_key`, `remove_key`, `use_key`, `credential_slot(provider, slot)`. Resolution:
  pinned slot (an unknown one is an error), the active slot, the first stored slot, the environment variable, a shell
  key (slots `env` and `shell` are not Malachite's to remove). Values never reach `Debug`, logs or errors.
  `MLC_TOKEN_STORE=keychain` moves only the `default` slot to the Keychain.
* **Shell files** (`shellenv.rs`, DECISION 202): `scan(home, names)` and the pure `parse_exports(text, names)` read
  literal `export NAME=value` lines (and `readonly`, `typeset -x`, `declare -x`, bare assignments) of `~/.zshenv`,
  `~/.zprofile`, `~/.zshrc`, `~/.bash_profile`, `~/.bashrc`, `~/.profile`; a line with anything that is not a literal
  drops whole; nothing is executed. `AuthManager::shell_home()` says whose files are read: `$HOME`, `MLC_SHELL_HOME`,
  nothing for an in-memory store or when `MLC_HOME` is set (the daemon also turns it off for a data directory that is
  not the real one).
* **Google sign-in** (`google_adc.rs`, docs/specs/gemini.md §3, DECISIONS 318–323): `hosted:google-cloud` uses the
  person's Application Default Credentials, never a key. `AdcSource::resolve` is the one place that finds the file:
  `MLC_GOOGLE_ADC`; then, unless in a sandbox (`MLC_HOME` set to something other than the real data dir and no
  `MLC_SHELL_HOME`), `GOOGLE_APPLICATION_CREDENTIALS` (environment, then shell files) and
  `<shell home>/.config/gcloud/application_default_credentials.json`. Only `authorized_user` files (regular, ≤ 64 KiB,
  UTF-8 JSON, `universe_domain` googleapis.com, a symlink only inside home). `AuthManager::google_adc() -> GoogleAdc`:
  `credential()` (refresh against `oauth2.googleapis.com/token`, 15 s, no redirects; in memory only, 120 s margin,
  single-flight; a changed file (mtime, size, inode) is re-read; `invalid_grant` on an unchanged file is "Signed out:
  your Google sign-in expired." without further calls), `force_refresh`, `status()` (no network; "you@x · project p"),
  `source_path()` (for the ADK child), `setting(name)` (the daemon's `providers.google-cloud.*` lookup). Project: setting,
  `GOOGLE_CLOUD_PROJECT`, the file's `quota_project_id`; the quota project (`x-goog-user-project`) is
  `quota_project_id`, else the project. `MLC_GOOGLE_TOKEN_URL` only under `MLC_HOME` (https or loopback http).
  `key_slots` gives no slots, `signin_available`, `signed_in`; `SetKey` is refused. Malachite never writes the file.
* The OpenAI (ChatGPT subscription, "Sign in with ChatGPT") config mirrors the open-source
  `openai/codex` CLI login. Issuer `https://auth.openai.com`, public client id
  `app_EMoamEEZ73f0CkXaXp7hrann`, redirect `http://localhost:1455/auth/callback`,
  scopes `openid profile email offline_access`, plus extra params
  `id_token_add_organizations=true&codex_cli_simplified_flow=true&originator=codex_cli_rs`.
  `account_id` comes from the id_token JWT claim `https://api.openai.com/auth` → `chatgpt_account_id`.
  They are in one table, `consts.rs`.

### mlc-providers — ChatBackend implementations
* `OpenAiChat`: a ChatGPT-subscription Responses API endpoint
  (`https://chatgpt.com/backend-api/codex/responses`). Headers: `Authorization: Bearer`,
  `chatgpt-account-id`, `OpenAI-Beta: responses=experimental`, `originator: codex_cli_rs`,
  `session_id`. Body: `model, instructions, input[], tools[{type:"function",name,description,
  parameters,strict:false}], tool_choice:"auto", parallel_tool_calls:false,
  reasoning:{effort,summary:"auto"}, store:false, stream:true,
  include:["reasoning.encrypted_content"]`, plus `prompt_cache_key` (the agent id) and, in fast mode where the model's
  Codex entry lists the tier, `service_tier:"priority"`. The effort comes from the model's own levels (Codex
  `models.json`) through `ReasoningCaps::resolve`. Parse the SSE events `response.output_text.delta`,
  `response.reasoning_summary_text.delta`, `response.output_item.done` (function_call and
  reasoning items), `response.completed` (usage), and `response.failed`/`error`. Map HTTP
  401→`Unauthorized`, 429→`RateLimited`, and context errors→`ContextOverflow`. The backend may require
  Codex's official `instructions`; if so, send those as `instructions` and put Malachite's
  system prompt in a leading `developer` message. The model list is one table; a person can type any id.
* `OpenAiCompatChat`: generic `/v1/chat/completions` streaming. Used for xAI
  (`https://api.x.ai/v1`, bearer = OAuth token if configured, else API key; `reasoning_effort` only for models whose
  caps list levels) and `Custom` (effort pass-through is off by default).
* `OpenRouterChat` (`openrouter.rs`): `POST https://openrouter.ai/api/v1/chat/completions`, streaming, the key of
  `ProviderId::OpenRouter` (slot pinned by `ChatRequest::extras.key`). Reasoning goes in the unified `reasoning` object
  after `resolve`; fast mode is `provider.sort = "throughput"`, routing pins `provider.only/order/allow_fallbacks`
  (`extras.route`), `usage.include`, and with `extras.cache` an ephemeral `cache_control` marker on the system message
  of Anthropic and Google models (the other vendors cache by prefix). `with_base` replaces the API root (https, or http
  to this machine only). Mid-stream errors inside a `200` stream map to `LlmError`s; one that stands for an HTTP status
  (a numeric code, `server_error`, `overloaded_error`, …) is that status (`errors.rs`). `models()` is the catalog.
* `HostedChat` (`hosted.rs`): one backend for every catalog row with a `direct` API of style `open_ai_chat`. Base URL,
  chat and model-list paths, auth header (bearer, or a named header such as `x-api-key`) and reasoning dialect
  (`open_ai_effort`, `thinking_object`, `enable_thinking`, none) come from the row; the body is the compat body plus the
  dialect's fields. `models()` is the provider's own list (5 minutes; failures not cached) with capabilities and
  intelligence matched from the catalog. No redirect is followed, so a key header never leaves the provider's host.
* `AnthropicChat` (`anthropic.rs`): the Messages API for the row `anthropic` (`hosted:anthropic`): `x-api-key` and the
  row's `anthropic-version`, streaming SSE, text, thinking (signatures kept and replayed within a tool loop from an
  in-memory store; nothing persisted) and `tool_use` blocks, `output_config.effort`, per-model thinking spelling, `speed:
  "fast"`, cache breakpoints, no `temperature`/`top_p`/`top_k`. The header of the file lists the API rules it follows.
* `GeminiChat` (`gemini.rs`): Google's native `streamGenerateContent?alt=sse` for the rows of style
  `gemini_generate_content` (`google-ai-studio`, and `google-vertex` in Vertex AI Express mode), key in
  `x-goog-api-key`. `systemInstruction`, `contents` (user/model), tools as `functionDeclarations` with
  `parametersJsonSchema`, `functionCall`/`functionResponse`, `thoughtSignature`s kept in memory per session and sent
  back on the same part (Google's placeholder when one is lost), `thinkingLevel` (Gemini 3+) or `thinkingBudget` (2.5)
  with `includeThoughts`. Image models get no tools and `responseModalities` text+image; `inlineData` answers become
  `ChatEvent::Media` through `media_out.rs`. `models()`: AI Studio's `GET /models`, Vertex's curated
  `VERTEX_EXPRESS_MODELS` (Vertex refuses a key for its list; any id may still be used). docs/specs/providers.md §3.
  **Full Vertex AI with the Google sign-in** (`gemini/vertex.rs`, `hosted:google-cloud`, docs/specs/gemini.md §4,
  DECISIONS 324–328): `Target::Vertex` when the row has `credentials: google_adc`; same encoding and decoding.
  URL `{base}/projects/{p}/locations/{loc}/publishers/google/models/{m}:streamGenerateContent?alt=sse`, host
  `aiplatform.googleapis.com` for `global`, `{r}-aiplatform.googleapis.com` for a region; bearer,
  `x-goog-user-project`. Location: setting, `GOOGLE_CLOUD_LOCATION`, `global`; a 404 in `global` retries once at the
  fallback region (`us-central1`) and remembers the model for an hour. 401: refresh and one retry. 403/404 bodies become
  sentences (`map_vertex_error`: API off, billing off, may not bill the project, missing Vertex AI User role, model not
  available). Model list: `v1beta1/publishers/google/models` (≤ 10 pages, `gemini-*` only, no tts/embedding/live/
  imagen/veo), else the curated `VERTEX_MODELS`; cached 5 min. `test_sign_in` is one `countTokens`. **429 retries for
  every Gemini row**: up to 3 before the first byte, Google's `Retry-After`/`RetryInfo` or 2/4/8 s ±25 %, never past
  45 s in all, then `RateLimited`.
* `catalog.rs`: `Catalog` parses `data/openrouter-models.json` (487 models, `script/gen-catalog.py`); `current()` /
  `set_current()` is the catalog in use (the embedded snapshot until a validated cache or refresh replaces it);
  `load_cache`, `refresh` (anonymous `GET /api/v1/models`, validated, written atomically; pages through
  `links.next` / `offset` and fails rather than keep a short list) and `Matcher` (maps a provider's own model id to a
  catalog row for capabilities). `CatalogModel::caps()` turns a row into `ModelCaps`, with `params` (the
  `KEPT_PARAMS` of `supported_parameters`) and the StructuredOutput fact they give (docs/specs/capabilities.md §3).
* **Input media** (docs/specs/capabilities.md §5): every encoder turns `Content::Media` of user turns into its own
  parts, newest first within `mlc_protocol::media`'s per-request limits (`compat::plan_media`; older media becomes a
  note), with the type taken from the bytes. Chat Completions: `image_url` / `file` / `input_audio` parts (a text-only
  message stays a string); OpenRouter adds the `file-parser` plugin with the `native` PDF engine only when a file part
  is sent. Responses (ChatGPT): `input_image` / `input_file`, never audio. Anthropic: `image` / `document` blocks
  (`text/*` as a text document). Gemini: `inlineData`, at most 15 MB per file, no GIF.
* `capabilities.rs`: the override table `data/capabilities.json` (`{"about", "rows"}`; each row a match on provider,
  vendor and id / id_prefix / id_contains, the facts it sets, `docs_url` and `checked`). `apply_overrides` lays the
  matching rows over `caps.native` with source Override (never over ProviderApi or Backend); the daemon applies it
  once in `merge_models`. `table_problems()` names rows left out; `matching_rows()` says which rows touched a model.
  Provider APIs add their own facts: the Anthropic Models API `capabilities` (ProviderApi), Gemini's modalities, the
  ChatGPT and xAI tables.
* `limits.rs` (docs/specs/usage.md §2): usage meters from what responses already carry, and the one place units are
  normalised (percent, epoch ms, waits, micro-dollars). ChatGPT: the `x-codex-*` headers of the account's own family,
  the `codex.rate_limits` event and the reset of a `usage_limit_reached` 429 (90 % is Warning; a served response is
  never Rejected; a reset over 8 days ahead is ignored). OpenRouter: `usage.cost` of the last chunk (plus
  `upstream_inference_cost` on BYOK), the `X-RateLimit-*` headers of a 429, and `GET /key` on `RefreshUsage`. The
  backends send them as `ChatEvent::Meter`; nothing reads, keeps or logs account ids or keys.
* `intelligence.rs`: `data/intelligence.json` (Artificial Analysis Intelligence Index, 38 models under 80 ids,
  snapshot 2026-12-18) and `guess(name, price, open weights)`, which is conservative: one sign of "small" keeps a model
  under 27, nothing at all is unknown.
* `registry(auth)` registers ChatGPT, xAI and OpenRouter; the daemon adds `hosted::backend(auth, row)` for each catalog
  row that has a direct API and a usable key (`AnthropicChat` for the Anthropic row).
* Tests use canned SSE byte streams and local fake servers (no network).

### mlc-search — web search and a guarded page fetch
Depends only on `mlc-protocol` (`web` types: `SearchQuery`, `SearchResults`, `FetchRequest`, `FetchedPage`,
`WebSource`). Every request carries the user's key and `User-Agent: malachite/<version>`; nothing here retries and no
key-carrying request follows a redirect.
* `Brave` (`GET {base}/web/search`, `X-Subscription-Token`; freshness `pd|pw|pm|py`; `check()`), `Firecrawl` (v2
  `POST /search`, `POST /scrape` as markdown, `GET /team/credit-usage` for `check()`; a self-hosted base URL needs no
  key).
* `fetch::fetch(request, FetchOptions)`: https only, ports 443 and 8443, no credentials; the host is resolved by us and
  every address must pass `address_allowed` (public unicast only; IPv4-mapped, NAT64 and 6to4 judged by the IPv4 inside;
  IPv6 only 2000::/3); the connection is pinned to the checked addresses (no second resolution, no proxy, no cookies);
  redirects by hand, at most 4, each re-checked; 2 MiB and 20 s; only text content types. `html` converts HTML to text
  with a bounded parser.
* `SearchError` (`Unauthorized`, `RateLimited`, `Quota`, `Refused`, `Http`, `Transport`, `Protocol`, `Other`);
  `http_client()` and `http_client_no_redirect()`.
* Tests run against hand-rolled local TCP servers.

### mlc-mcp — the client for the owner's MCP servers
Spec: `docs/specs/mcp.md`. `Connection` over `Stdio` (a process the caller prepared) or `Http` (streamable HTTP):
`initialize`, `list_tools`, `call_tool`. No policy and no knowledge of agents. mlcd's side is `mcp_servers.rs`.

### mlc-lsp — the client for language servers
Spec: `docs/specs/lsp.md`. `Server`: framing, handshake, documents, and `settle` (the server has nothing left to do).
mlcd's side is `lsp.rs`: one rust-analyzer or sourcekit-lsp per agent and project folder.

### mlc-claude-code — Claude Code backend + MCP bridge
* `ClaudeCodeBackend: AgentBackend`. It locates `claude` (`which`, then `~/.local/bin/claude`).
  `start(cfg)` spawns **one long-lived process per agent**:
  `claude -p --input-format stream-json --output-format stream-json --verbose
  --include-partial-messages --model <m> --append-system-prompt <s>
  --mcp-config <json: {"mcpServers":{"malachite":{"command":<mlc>,"args":["mcp","--agent",<id>,"--socket",<sock>]}}}>
  --permission-prompt-tool mcp__malachite__authorize [--resume <session>]` with `cwd = workdir`.
  **Never** use `--dangerously-skip-permissions`. Malachite never reads Claude credentials; the user's own
  `claude` login is used as-is.
* **The sandbox** (`sandbox.rs`; on Linux `jail.rs`): `claude` and all it starts write in the working copy and in the state folders of
  `~/.claude`, never in its settings, hooks, agents, skills or `CLAUDE.md`. It reaches the daemon through a socket of its own
  (`bridge.rs`) that passes only this agent's requests. On Linux the login is shown in a second folder
  (`CLAUDE_SECURESTORAGE_CONFIG_DIR`), so that Claude can replace it by a rename while everything else is covered, and
  `MLC_CLAUDE_ACCOUNT_DIR` can name the folder whose login is used. `login_there()` says whether there is one, without reading it.
  docs/LINUX.md §6.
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
* Capabilities and media (docs/specs/capabilities.md §3, §5): `NATIVE_TOOLS` / `native_facts` give the Backend
  facts (Read for images and PDFs, WebSearch, WebFetch; output text only). `send_with_media` sends images as
  stream-json image blocks (media type sniffed; over 8000 px on a side refused) in the user line
  (`user_message_line_with_media`); attachment folders go to `--add-dir` (`read_dirs`: absolute, existing) with
  `CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD` removed. Verified live with claude 2.1.353 (`tests/live_claude.rs`).
* Usage (docs/specs/usage.md §2): `rate_limit_event` becomes `AgentEvent::Meter` with the windows (`limits_meter`:
  `unifiedWindows` utilization as a percentage, only the top-level `rejected` refuses); the latest windows are sent
  again before an error `result` while they still say "limit reached". Dollars only for a session on an API key
  (`apiKeySource` not `none`), from `model_usage_since_last_result`, else the growth of the running `total_cost_usd`.
  Session ids, `uuid` and `credential_expires_at` are never kept or logged (nor written to its logs).
* Tuning (DECISIONS 204–208): `model_list()` carries the caps of `opus`, `sonnet`, `haiku` and `fable` (efforts low to
  max; thinking off only for ids that accept it, not the aliases; fast mode only for Opus 5 and 5.5). From the agent's
  `AgentSessionConfig` (`reasoning_effort`, `tuning: EffectiveTuning`): `--effort <level>`; thinking off is
  `MAX_THINKING_TOKENS=0`; fast mode is `"fastMode"` in the session's `--settings` (always written, so the user's own
  settings cannot turn it on); the CLI's auto-compaction follows the policy (`CLAUDE_AUTOCOMPACT_PCT_OVERRIDE`, or
  `DISABLE_AUTO_COMPACT=1`); variables in the daemon's environment that would override those (`CLAUDE_CODE_EFFORT_LEVEL`,
  a stray `MAX_THINKING_TOKENS`) are removed from the process. Requests that cannot be honoured are mapped, never
  errors. Also the Anthropic rule of CLAUDE.md: the CLI is the default way to run Claude, an API key
  (`hosted:anthropic`) or OpenRouter may run it too, subscription tokens are never read.
* Tests use a fake `claude` script that emits canned stream-json, plus an MCP round-trip test
  over an in-memory pipe.

### mlc-adk — agents run by Google's ADK (docs/specs/gemini.md Part 2)
* `AdkBackend: AgentBackend` for `hosted:google-adk` (catalog row with `agent_backend: adk`). One long-lived process per
  agent: `[sandbox] <data>/adk/venv/bin/python -I <data>/adk/runner/malachite_adk_runner.py`, cwd = the working
  copy, own process group, sub-zero lease tag (signature `adk`), `report_spawn`. The runner is embedded
  (`include_str!`) and written atomically when its hash changes.
* Wire: one JSON line per message over stdin/stdout. In: `{"type":"user","text","media"}`, `{"type":"interrupt"}`. Out:
  `ready{session_id, adk_version}`, `event{<ADK Event as /run_sse sends it>}`, `turn_done{error}`, `fatal{message}`.
  `stream.rs` maps them: partial text and thoughts as deltas (the final event's repeat dropped), `functionCall` /
  `functionResponse` as tool call/result, `usageMetadata` summed into one `Usage`. Not JSON or over 8 MiB ends the
  turn and kills the process. stderr is kept as a 16 KiB tail.
* Environment cleared to `PATH`, `HOME`, `LANG`, `TMPDIR`, plus `MLC_AGENT_ID`, `MLC_DAEMON_SOCKET`, `MLC_BIN`,
  `MLC_ADK_{MODEL,SESSION,DB,THINKING,INSTRUCTION}`, `GOOGLE_GENAI_USE_ENTERPRISE`/`_VERTEXAI`, `GOOGLE_CLOUD_PROJECT`,
  `GOOGLE_CLOUD_LOCATION`, `GOOGLE_APPLICATION_CREDENTIALS` (the ADC path). No key variable ever. The child refreshes
  its own tokens through google-auth.
* The runner (google-adk 2.11.0, `ADK_VERSION`): one `LlmAgent`, `SqliteSessionService` at
  `<data>/adk/agents/<agent id>/`, `McpToolset` over stdio to `mlc mcp --agent … --socket …` with `authorize` filtered
  out, a callable instruction (no `{key}` templating), `thinking_level` (Gemini 3+) or `thinking_budget` (2.x).
  No native ADK tools, no code executor.
* Lifecycle: interrupt line, SIGINT to the group after 3 s; shutdown closes stdin, SIGTERM after 5 s, SIGKILL after
  10 s; the next start resumes with `MLC_ADK_SESSION`. A crash ends the turn with "The ADK runner stopped: …"; three in
  10 minutes stop the session.
* `install.rs`: `install_plan` (`uv venv --python 3.12`, `uv pip install google-adk[mcp]==<pin>`), `locate_uv`,
  `run_step` (Bounded, tagged, own group, killed at the deadline), `adk_status` (no process started).
  `mlc adk install|status` (mlc-cli `adk.rs`) runs the same plan with its own copy of the pin.
* The daemon (`mlc-daemon/src/adk.rs`) supplies the Google env (ADC path, project, location; no network), the Seatbelt
  wrapper (the `claude` profile with the ADK state dir writable and only the ADC file readable among the secrets, and a
  `BridgeProxy` socket), and the model list (google-cloud's chat models, image models dropped). Row state: SignedIn when
  signed in and installed, else External with the install or sign-in line; reach `Cli`. On Linux `mlc-daemon/src/jail.rs` (`adk`)
  says the same to `mlc-jail`.

### mlc-grok — agents run by the Grok CLI (docs/specs/grok.md)
* `GrokBackend: AgentBackend` for `hosted:grok-cli` (catalog row with `agent_backend: grok`), on the owner's own `grok login`. One long-lived
  `[sandbox] grok agent --no-leader stdio` per agent, spoken to in the Agent Client Protocol. `acp.rs` has the messages and their mapping as
  pure functions, `backend.rs` the process: start, session, turn, stop, crash limit, and `usage()`.
* The model gets only Malachite's tools, through `mlc mcp`. The file with the sign-in is never opened, only looked for (`Login::is_there`).
* The daemon (`mlc-daemon/src/grok.rs`) adds the provider's row and the sandbox. Tests use a fake `grok` script.

### mlc-jail — the sandbox on Linux (docs/LINUX.md §6)
A leaf crate, empty on other systems. It knows nothing of agents: `mlc-policy` (`enclosed.rs`), `mlc-claude-code` (`jail.rs`),
`mlc-adk`, `mlc-grok` and the daemon (`jail.rs`: ADK, Grok, the programs of `delegate`, the readers of `perceive`) fill in a `Jail` (what may be written,
hidden, lent, reached) and get a `Command` back.
* `plan` turns it into the mounts of `bwrap`: the machine read-only, the writable folders, secrets covered on top. It looks at the
  machine each time (`host`: mounts, sockets that exist, drives of Windows). A socket or file that vanishes in between makes `bwrap`
  fail before the program starts; `spawn` and `never_started` recognise that, and a new plan is made.
* `seccomp` builds the filter by hand, for x86_64 and aarch64. Landlock (ABI 6) shuts abstract Unix sockets.
* The child leads a new session and so a new process group: callers must not set `process_group(0)`. The process they see is `bwrap`.
  SIGKILL to the group ends everything inside; another signal is passed on by `signal_inside`.
* `prove(exe)` runs `exe --try-the-sandbox` inside, which tries what is forbidden. `ready()` gives the remembered answer, and
  `Jail::command` asks it first: without a sandbox there is no command, only `Refused` with one sentence for the owner.

### mlc-policy — permissions without the nagging
* `parse(command) -> Vec<SimpleCommand { argv, redirects, env }>` uses **tree-sitter-bash**.
  It walks pipelines, lists, subshells, `$(…)`, backticks, `sh|bash|zsh -c '…'` (recursively),
  `env`/`nohup`/`time`/`nice`/`command`/`exec`/`xargs`/`timeout` wrappers, and `find -exec`/`-delete`.
  argv0 is normalized by basename (`/bin/rm` → `rm`). A dynamic command name (`$X`) or a parse error → Ask, unless the
  name is certain: a variable set in the same command or by mlcd for it (`vars.rs`; `$CARGO_TARGET_DIR/debug/x`), unless
  the command may change it, a program in an unknown folder (`"$D/bin/python"`),
  `"$(command -v python3)"`, the harness's own `"$CHROME_PATH"`. The locks go by the same name (`"$D/rm"` is denied), in
  any letter case (`/bin/RM` is `rm` on this disk).
  Here-docs are cut out before the grammar sees the text (`heredoc.rs`, by the shell's rule: only a line that *is* the
  delimiter ends one, and one opened in `<(…)` ends with it). A body is data unless a shell reads it (`bash <<'E'`,
  `cat <<'E' | sh`, `{ bash; } <<'E'`); of an unquoted one the `$(…)` count as commands. Everything a shell gets as stdin
  is read, since zsh runs all of it and Claude Code's commands run in the owner's shell. Where the lexer is not sure it
  says so, which is a parse error. `tests/heredocs.rs` runs such texts in bash and zsh and compares.
* `Policy` (Arc, Send+Sync): `check_command(&CommandCtx, &str) -> PolicyDecision`, `check_write` and
  `check_read(&CommandCtx, &Path)`. `CommandCtx { agent, category, workdir, mode, env, own_dirs }`.
  `env` and `own_dirs` are what the command starts with and may write to beside the workdir; the daemon fills them from
  the same functions that start it (`env.rs`: `exec_ctx`, and `session_ctx` for what Claude Code runs itself).
  * **Blocked commands (Deny, can't be approved; docs/specs/autonomy.md §4):** one table, `mlc_protocol::locks::
    DEFAULT_LOCKS`, shared with `mlc-skills`. Each of the 33 groups has a title and an "Instead" line (all names:
    autonomy.md §4.2; (L) = built on Linux only).
    **Critical**, never unblockable, only their text changes: deleting files, stopping processes, admin rights,
    restarting, disks and partitions, encryption and backups, how it starts, timetables and services, Mac security,
    users and passwords, attack tools, mining, services and timetables of Linux, sandboxes (L), admin rights of Linux,
    firewall and protection (L), keyring (L), kernel (L), Windows programs (L). Can be unblocked: mounting, disk
    images and drives, controlling other apps, Mac settings, owner of files, system and network settings, watching the
    computer, tunnels to the internet, software of the system, message bus (L), settings of the desktop (L), settings
    of the system (L), mouse, keys and screen (L), attributes of files (L).
    `find -delete` uses the `rm` row's text; piping into a shell (`curl … | sh`) and credential paths are
    denied with their own Instead line. The agent sees one line, `locks::deny_line`: "`rm` is blocked here. Instead:
    Use delete_file: it removes the file and can be undone." (the Claude Code route renames tools with
    `for_claude_code` to `mcp__malachite__*`). `policy.toml` adds `[[block]] match = "git push --force*" instead =
    "…"` (a bare word or a line pattern; a block named after a default only replaces its text) and `[defaults]
    unblocked = ["osascript"]`; `unlock = true` or `unblocked` on a critical name is ignored with a warning. Critical
    and custom blocks are `Class::Locked`: no rule relaxes them, they can't be approved, and they deny in FullAuto.
    Copying or linking a blocked binary is denied too. `RuleSet::{blocked, blocked_line, validate_blocks, lock_rows}`,
    `Policy::{is_blocked, set_rules}` (takes effect at once).
  * Read-only tools, common dev tools (cargo, npm/pnpm/yarn/bun, node, python/uv/pip, go, make, sips, ffmpeg,
    git (non-destructive subcommands), rg, ls, cat, sed, …) and writes inside `workdir` → Allow in
    `WorkspaceWrite`/`FullAuto`. In `ReadOnly`, only read-only commands are allowed. Destructive git
    (`push --force`, `reset --hard`, `clean -f`), writes outside workdir, and unknown binaries → Ask.
    In `FullAuto`, Ask becomes Allow, except a *strict* one; Deny stays Deny.
  * **An uncertain place is no question, an uncertain program is** (DECISIONS 402). While the sandbox encloses the
    commands (`Policy::set_enclosed`, set by the daemon from `DaemonConfig::enclosed`), a `cd` or path that cannot be
    resolved, a link to another working copy of the project and a dev tool run in one pass in `WorkspaceWrite` and
    `FullAuto`: the sandbox bounds writes by the real path (`tests/places.rs` runs them). Still asked: a certain place
    outside the workspace, `.git/hooks`, `.mcp.json` and `.claude/` after an unknown `cd` (also when the unknown folder is
    itself `.git` or `.claude`) or through a link, and a link or copy whose file name is unknown (it could be a blocked
    program). Without a sandbox, and in `ReadOnly`, nothing of this passes; `ReadOnly` also asks for every program in an
    unknown folder. Claude Code's profile has to leave some secrets readable (`OPEN_TO_CLAUDE`: `~/.zshrc`, `~/.claude*`,
    the keychains), so a command that names one of them in an unknown place is asked in every mode.
  * **Approvals.** A question has a *signature*: `argv0 [subcommand] [sorted flags]`, e.g. `cargo test`, `git commit -m`. Flags
    that change nothing about the question are left out. An approval is kept by signature and scope (`Agent`, `Category`,
    `Global`), so "always" means no second question. An approval of a long text (a program on the command line) covers that
    text only: its signature has a hash of it. `approve()`, `revoke()`, `load_approvals(iter)`; the daemon stores them.
  * An agent of a workflow may do what its orchestrator is always allowed (`Policy::act_for`). This is looked up at the
    question, not copied, so taking the approval back takes it from the workers too.
  * The decision cache is a `DashMap` keyed on (mode, category, command hash) and is cleared when
    rules change. Target: a cached check under 20µs; a parse under 1ms.
  * Rules can be overridden in TOML (`policy.toml`: `[[rule]] match = "docker *" decision = "ask"`).
* `sandbox::exec(ExecRequest { command, cwd, workdir, allow_network, timeout, max_output })
  -> ExecOutput { exit_code, stdout, stderr, timed_out, truncated }` runs
  `/usr/bin/sandbox-exec -p <SBPL>` `/bin/bash -lc …`. The SBPL profile allows reads everywhere except
  credentials (`HOME_SECRETS` in `pathutil.rs`: `~/.ssh`, `~/.aws`, keychains, browsers, mail, shell histories, zsh startup
  files, …; the `auth/` folder and the database), and writes only to `workdir`, the temp folders, a few caches of Xcode and
  Swift that cannot be moved, and the sandbox's private state (`<data dir>/sandbox/cache/<tool>`, where `tool_env` points
  cargo, npm, pip, …; `sandbox/tmp/<hash>` is the command's `$TMPDIR`). It runs in its own process group and kills the
  group on timeout, and also 300 ms after the shell exits if a background job still holds the output pipes (a dev server
  whose output goes to a file outlives the command until the task ends). Output keeps the tail up to `max_output`.
  LaunchServices (`launchservicesd`, `lsd`) is denied, so nothing can launch an app outside the sandbox. The control
  socket of mlcd is denied too, so an agent cannot approve itself. Variables that look like credentials (`*_API_KEY`,
  `*_TOKEN`, …) are not passed on. On Linux `enclosed.rs` says the same to `mlc-jail`; differences: `/tmp` is the working copy's
  own, `localhost` without the network permission is the command's own, and there is no way to switch it off (docs/LINUX.md §6).
* **`[defaults] never_read`** in `policy.toml`: folders no agent reads, above every grant (`DefaultsTable::closed_folders`, handed to
  `pathutil::never_read` once at the start of the daemon). Under WSL `mlc-jail` also hides the drives of Windows, and `on_windows_drive`
  tells the daemon's file tools (`env.rs`).
* **Browsers** (`browsers.rs`, DECISIONS 226-229): only Playwright's `chrome-headless-shell` starts inside the
  profile, and only with `--no-sandbox` (Chromium's own Seatbelt cannot nest). Browser apps (Chrome, Chrome for
  Testing, Brave, Edge, Playwright's WebKit) abort at start because LaunchServices is denied. Before every sandboxed
  command the daemon links the owner's complete headless shells and ffmpeg from `~/Library/Caches/ms-playwright` into
  the private registry `sandbox/cache/ms-playwright` (`PLAYWRIGHT_BROWSERS_PATH`). The links are symlinks: Seatbelt
  checks writes on the resolved path, so the owner's copies stay read-only. An install (`npx playwright install
  chromium-headless-shell`) goes into the private registry. The daemon also writes the launcher
  `sandbox/browsers/chrome-headless-shell` (read-only inside the sandbox). It runs the newest shell as
  `--no-sandbox --use-angle=metal --enable-unsafe-swiftshader <caller's flags>`, or says how to install one. The
  launcher is on `PATH` and is `CHROME_PATH` and `PUPPETEER_EXECUTABLE_PATH`, and the policy treats it as a dev tool.
  Agents run the dev server and the capture in one command.
* **macOS TCC:** agents work in `paths::workdir` under Application Support, which TCC does
  not protect, and the sandboxed child is the daemon's child. Only the daemon touches the
  user's project root (import/export), so you get at most one prompt per signed daemon
  binary. The one exception is the app's terminal widget: the person's own commands run in the real project root
  as children of the app. `script/sign-dev.sh` signs with a stable identity so approvals survive
  rebuilds.

* **For skills and media:** `skill_scan` (static analysis of a skill's shell text), `skill_run` (the check of one skill
  command), `git_clone` (the plan of a safe clone), `media` (arguments of the converters). All of them are pure.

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
  `undo` stops there. The undo of one change names it in its entry (`undo of <id>`), so an undone merge is known as one
  (`Repo::taken_off`), and undoing it twice is refused (`AlreadyUndone`).
* **Actors (Erlang-style):** `Repo::workspace(branch, workdir) -> WorkspaceHandle`. The handle spawns a
  `BranchActor` (tokio task + mpsc mailbox) that owns the working copy and its dirstate
  (`path → (mtime, size, ino, hash)`). Messages: `status`, `diff`, `commit`, `delete_file`,
  `restore`, `sync_from(branch)` (merge), `close`. A supervisor restarts a crashed actor from the
  op log. Working copies are cloned file by file (APFS `clonefile(2)`, else copied) from one shared cache of
  file contents, `$MLC_HOME/cache/fp`. Moving a working copy to another change re-links only the changed files
  (`docs/VCS_FINGERPRINT_PLAN.md` §4.1). A large file an agent commits becomes the cache's entry by a clone of it, so
  the agent's own file, the entry and every later copy are on disk once.
  `put_away(to, unsaved)` moves a saved working copy out of the way (`PutAway::{Gone, Uncommitted, NotOnBranch,
  Unsaved}`): only when nothing is uncommitted, its base is on its branch and `unsaved` finds nothing else, looked at
  again after the move; the next `workspace(..)` lays it out from the branch, with its trash. Interrupted, it goes on
  the next time: until a working copy is laid out, a file missing in it is not a deleted one.
* **Per-file history:** every file in a tree carries a file version `{contents, parents, change}`, so each file
  has its own history (Mercurial filelog style) and its own common ancestor. Explicit moves
  (`commit_changes(.., moves, ..)`, `WorkspaceHandle::move_file`) and exact-content renames carry history.
* **Merge:** per file, Mercurial style (§5): same contents → only one side changed since the file's own
  ancestor → descendant wins → line merge (`lines.rs`) → otherwise the file *waits for a decision*. No conflict
  markers are ever written. A waiting merge is a durable record (`merges/<id>.merge`, a GC root) with, per file,
  the candidate versions shown as the change that introduced them (author, message), and a pick with who and
  why. `resolve_merge_file`, `merge_file_parts` (conflict by conflict), `finish_merge` (refuses while anything waits),
  `turn_merge`, `land` and `abort_merge`. Agents bring branches into their own, settle both sides there and land on
  `main` with `merge_branch` (`mlc-daemon/src/landing.rs`, §6.1); a merge a person starts is the person's.
* **API:** `Repo::init_or_open(dir)`, `import_dir(root, branch, author, msg)` (respects
  .gitignore and skips `.git`), `branches`, `head`, `create_branch(name, from, owner)`,
  `log(branch, limit) -> Vec<ChangesetInfo>`, `diff(cs) -> Vec<FileChange>`, `read_file(cs, path)`,
  `merge(branch, into)`, `export_git(branch, git_root) -> sha` (a commit in the person's name on branch
  `malachite/<branch>` without touching the user's checked-out branch or worktree; it continues the git history from the
  commit that was checked out when Malachite took the folder), `sync_git(git_root)` (`main` and the git branch that goes
  with it get the same files, docs/specs/git-sync.md).
* **Exchange (`remote.rs`, docs/specs/remotes.md):** `range(want, have)` walks history from the newest changeset down to
  what both sides have; push, pull and all checks use it. `objects(range)` lists what those changesets add, each after all
  that it needs, and fails if something is missing or unsafe. `send_pack` streams the store's own records from the mapped
  segments; `receive_pack` spools to a nameless file, then checks each record (size, hash, canonical encoding, safe names)
  and stores it. `push(updates)` moves branches, all or none, compare-and-swap, and only to history that is complete and on
  disk; `inspect` tells what it would do. For a hub's website there are `compare`, `merge_clean`, `log_page`, `list_dir`
  and `open_file`.
* Tests: round-trips, a concurrency test (64 actors × 200 commits on separate branches, then merges),
  and an `#[ignore]` stress test of 1M blob writes reporting throughput.

### mlc-engine — the repositories behind a hub (docs/specs/remotes.md)
* `mlc-engine --data DIR [--port 7420]`, secret in `MLC_ENGINE_SECRET`: a thin HTTP server (axum) over `mlc-vcs`, one repository
  per project in `DIR/<uuid>`. It listens on loopback only, and the hub is its only client.
* Routes under `/repos/<uuid>`: `PUT|DELETE /`, `refs`, `fetch`, `objects`, `inspect`, `push`, `merge`, `log`, `tree`, `blob`,
  `changeset/<id>`, `compare`. Answers about full ids never change. Internal errors say nothing but "see the log".
* It keeps the 64 projects used last open. A slow client costs neither a thread nor memory. Four requests and two uploads of
  one project work at the same time, so no project holds up the rest.
* What an upload may unpack to and what a push, diff, merge or comparison may cost has a fixed limit.

### mlc-buildstore — builds take little space (docs/specs/build-store.md)
A leaf crate (depends only on `mlc-protocol`; only `mlc-daemon` uses it) that packs build folders and brings them back.
* `Store::pack` cuts files into pieces by content (`cut.rs`), keeps each once for all agents and projects, compresses about
  1 MB of new ones together (zstd), reads everything back, compares it, and only then records the pack. `Store::swap` takes
  the folder away; `Store::unpack` makes it again: contents, times, permissions, links, attributes, access lists, holes.
* A crash leaves the folder or its pack whole; what somebody put in the place of a packed folder stays, and the packed files
  come in beside it. A folder that is written to on its way out goes back. Only what is damaged is lost: `repair.rs` saves
  what can be read of a damaged index, `Store::lost` names the rest. `settle` and `tidy` win space back.
* `presets/*.toml` (one file per language, read by `presets.rs`; the owner's and learned ones in `<data>/languages`) say which
  folders are builds and how they come back, `learn.rs` learns the ones nobody wrote down, `in_use.rs` whether a program uses
  one, `estimate.rs` what a level would save.
* Tests: `tests/store.rs` (exactness, sharing, a kill at every step, damage), `tests/cargo.rs` (cargo compiles nothing).
  `examples/measure.rs` makes the numbers of the spec.

### mlc-skills — skills on an agent's shelf (docs/specs/skills.md)
A leaf crate. It reads and checks skills and never runs anything in them; the daemon does that (`mlc-daemon/src/skills.rs`).
* `parse_skill_md` reads `SKILL.md` strictly (a small part of YAML, then the text). `derive_commands` lists its commands.
* `copy_tree` copies with limits on number, size and links. `hash_tree` / `verify_pin` give and check the BLAKE3 hash of a
  skill, so a changed file is noticed before it runs.
* `scan_tree` looks for risky things and names the rule. The shell part comes from `mlc-policy` through `ShellAnalyzer`.
* `plan_clone` and `find_skills` for a git address, `loaded_skills_prompt` for the block in the agent's prompt.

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
* **Which files it sees.** The index of a project is made from the owner's project folder. `mlc search`, `mlc grep`, `mlc map` and
  the app read it, so work that landed on Malachite's `main` is not found there before it is exported to the folder. An agent's
  own searches read an index of its working copy.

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
  `check_command` and `check_write` (the policy), `request_permission` (a card for the owner), index queries,
  channel listing/reading/posting within the category, and VCS commit/status/diff/delete. Methods with defaults
  (an env without them behaves as before) carry media (`attachment_media`, `prepare_media`, `perceive`,
  `attachment_by_handle`, `attachment_file`, `read_dirs`, `fs_size`) and usage (`record_meter`, `limit_reached`
  with a `HoldRequest`, `spend_check`).
* `spawn_agent(info, backend: mlc_llm::Backend, env) -> AgentHandle` (mailbox:
  `UserMessage`, `Deliver { delivery, room_label }`, `Cancel`, `Stop`, `SetMode`). One tokio task per agent.
  A `Deliver` (mention, routed message, hand-off) becomes a `UserInput` with `mentioned_by`.
  `UserInput::turn_text` adds a one-line header (who, where, why, other agents, memory ids) unless a person wrote
  in the agent's own room. `AgentHandle::current_input()` and `turn()` let mlcd check what a turn answers.
* **Chat loop** (every backend but the CLI: ChatGPT, xAI, OpenRouter, direct providers, Anthropic API, mock): once
  per turn `AgentEnv::effective` gives the `EffectiveTuning` (preset, speed, compaction policy, spawn limits, web
  availability, window, key slot, routing pin). Build `ChatRequest` = the cached static system prompt of the preset
  + spec prompt + (after it) the repo map the preset allows (announced as `Part::ContextInjected`) + transcript + the
  preset's tools, with `extras` (speed, key slot, route, cache markers) and `session_key` = the agent id. Stream into a
  `Streaming` assistant message (deltas → `Event::MessageDelta`). Every tool call goes through the guard
  (`before_call`, `after_call`, `clip_result`), then `ToolCall`/`ToolResult` parts; loop until `EndTurn`. After 64
  steps (Moderate: 32) a turn makes way for a waiting message; while none waits it goes on, up to 512 (256). What changed is
  committed after the turn (`Part::Commit`). The turn's numbers go to `AgentEnv::record_stats` (`AgentStats`).
* **Guardrails, context and compaction** (docs/specs/providers.md §7–§9, DECISIONS 205–209):
  * `preset.rs`: the system prompt per `GuardrailPreset` from `prompts/{basic,moderate}.md` (`@@name` segments, chat
    and `_external` variants for Claude Code); High adds `guide::harness_guide()` (`prompts/high/*.md`, one stable
    block). A pure function of its inputs, so providers can cache it.
  * `guard.rs`: `CORE_TOOLS` (always offered), `tools_for(eff, defs)`, `steps`, `repair_arguments` (lenient JSON
    for small models), `before_call` / `after_call` (read before edit, workspace bounds, 400 KiB write limit, loop
    refusal, nudges), `clip_result`. Basic only counts. Not used for Claude Code agents.
  * `inject.rs`: `InjectCache` (the static prompt, rebuilt only when its inputs change), `repo_map_budget` and
    `history_limit` per preset.
  * `compaction.rs`: `due`, `compact` (summarize the older exchanges with the agent's own model, never cutting a tool
    call from its results, persist a `StoredSummary` through `AgentEnv::save_summary`), `mask_old_tool_results` (stubs,
    no model call), `restore` (a stored summary plus the turns after it instead of the raw history), `end_of_turn`. The
    stored messages are never touched.
  * `tools/spawn.rs` (`spawn_agent`, `ask_child`, `list_children`, `fire_child` → `AgentEnv::spawn_child`,
    `ask_child`, `children`, `fire_child`; `ask_child` and `spawn_agent` take files, save_as, variants, wait and
    remove_background, and show up to 4 saved images inline, docs/specs/providers.md §8.1), `tools/media.rs`
    `remove_background` (→ `AgentEnv::remove_background`, capabilities.md §12) and `tools/web.rs` (`web_search`, `web_fetch` →
    `AgentEnv::web_search`, `web_fetch`; results wrapped in `<untrusted_web_content>`). Both are in `EXTERNAL_TOOLS` too,
    so Claude Code gets them over MCP unless its own WebSearch / WebFetch make them redundant (below); the Chordinator
    gets neither.
  * `capabilities.rs` (docs/specs/capabilities.md §4, §8): follows `EffectiveTuning::capabilities` (None filters
    nothing). `offered_tools` drops `suppressed_tools()` (native wins) and offers nothing to a model that cannot call
    tools; a call to a tool not offered this step is refused with the route to use ("Not run: `web_search` is not
    offered to you. …"). `prompt_line(caps, external, browser_note)` is the one capability line in "## The harness"
    (`bash` for the sandbox browser in the chat loop, Malachite routes through tools the loop lacks as "Cannot", the
    browser left to its own line). No line for the Chordinator.
  * `tools/perceive.rs` (§5): `read_file` of an image, PDF, audio or office file, or of `attachment:att_<12hex>`,
    goes native first (`ToolRun::media`, put right after the tool result as `Content::Media`), else through the
    helper (`AgentEnv::perceive`: a description, extracted text or a transcript, naming who made it), else says that
    nobody can look at it. `question` and `pages` parameters; over 200 MB refused by size (`fs_size`). A delivered
    message's attachments go the same way for both loops (`attachments_for_turn`); text attachments share 24,000
    characters; files the request has no bytes left for go to the helper. Old media becomes a note
    (`history_note`) and is never re-sent; within a turn older media makes room for newer (`make_room`); compaction counts
    media by its `tokens`.
  * `tools/process.rs`: `stop_process` ends (or lists) programs the agent left running, through sub-zero
    (`mlc-daemon/src/processes.rs`; DECISIONS 406). `kill` stays locked and its refusal names this tool.
  * `limits.rs` (docs/specs/usage.md §4): meters (`ChatEvent::Meter`) go to `AgentEnv::record_meter`. A rate limit
    with a hint over 120 s, or any refusal after this turn's windows said `rejected`, ends the turn Complete with
    a notice ("Paused: Claude's 5-hour limit. Resumes at 2:00 pm.") and calls `AgentEnv::limit_reached`; no retries
    are spent. `AgentEnv::spend_check` runs before each model step and stops the turn with the daemon's notice.
  * Claude Code agents (`external.rs`) get `preset::external_prompt` and the policy (the CLI's own compaction
    threshold); the guard does not run for them.
* **Agent loop** (Claude Code): forward the user text to `AgentSession::send` (`send_with_media` when attachments go
  natively, with their folders in `extra_read_dirs`) and map events to parts. Auto-commit after `TurnDone`. Its
  capability line is in `external_prompt`; when the line changes the session restarts with `--resume` and the next
  message opens with "What you can do changed: …" (chip "Capabilities updated"). `AgentEvent::Meter` goes to
  `record_meter`; an error `TurnDone` after a `rejected` meter is a hold, not Failed; `spend_check` runs once per
  turn before the session starts.
* **Tools.** The names are stable because they are also offered over MCP (`tools.rs`: `ALL_TOOLS`). `agent_tool_defs_for` decides
  which of them an agent gets. mlcd offers all but those with a condition here; what a model can do by itself is not offered
  twice.

  | Group | Tools | Offered |
  |---|---|---|
  | Files | `read_file, write_file, edit_file, delete_file, list_dir` | Claude Code has its own; it gets `read_file` (for attachments, audio and office files) and `delete_file` |
  | Running | `bash, run_code, stop_process` | Claude Code has its own shell and gets the other two |
  | Finding | `search_symbols, grep, repo_map, outline` | always |
  | Rooms | `list_channels, read_channel, post_message, send_files` | always |
  | Versions | `commit, vcs_status, vcs_diff, merge_branch, merge_conflicts, show_version, resolve_conflict, finish_merge` | always |
  | Memory | `memory_search, memory_get, memory_write` | always |
  | Other agents | `spawn_agent, ask_child, list_children, fire_child` | when it may spawn (`agents.spawn.*`) |
  | Workflows | `run_workflow, steer_workflow, workflow_status, cancel_workflow` | only to an agent on Pragma |
  | Web | `web_search, web_fetch` | `web_search` with a key for a search service, `web_fetch` always (setting `search.fetch`) |
  | Skills | `skill_install, skill_list, skill_load, skill_run` | always |
  | Cards | `submit_plan, ask_user` | always |
  | Media | `send_media, convert_media, remove_background` | always |
  | Ending | `finish_task`, `goal_done` | `goal_done` only while the agent has a goal |
  | Rest | `stage_ui_build`, `delegate` | not on the preset Moderate; `delegate` when another CLI is installed, never to Claude Code |

  `run_code` runs a program from a scratch folder that the version history ignores, so a throw-away script never lands in the
  project (`tools/code.rs`). `stop_process` ends what the agent itself started; `kill` stays locked.
  `EXTERNAL_TOOLS` is the list for Claude Code. `invoke_tool(name, input) -> ToolOutput` is also used by the daemon for
  `Request::InvokeTool`. `finish_task { summary }` ends the task, not the agent, and frees its temp files through
  `AgentEnv::release_task`.
* **Coordinator** (the built-in `@chordinator`, `prompt::is_coordinator`): `agent_tool_defs_for(env, ctx,
  external)` offers it only `COORDINATOR_TOOLS` (`tools/coordinator.rs`: agent status and online, `assign_task`, schedules, goals,
  nudges and watches, carried out by `AgentEnv::coordinate(CoordinatorAction)`) plus rooms and memory tools. Workers never get
  those tools, and calls across the line are refused. Its system prompt is
  `AgentEnv::coordinator_prompt` (the user's file) plus `prompt::coordinator_system_prompt`'s context (which also
  says its posts never reach agents: `@name` in a post is for people, `assign_task` hands work over). It gets no
  repo map and no `ContextInjected`; `tests/coordinator.rs` checks this with a counting env (no index, file or
  repo-map call, and `memory_search` before the hand-off). A Claude Code Chordinator is started with
  `--disallowedTools` (`prompt::COORDINATOR_DISALLOWED_CLAUDE_TOOLS`, through
  `AgentSessionConfig::disallowed_tools`): no Read/Grep/Glob, Bash, edits or Task/Agent sub-agents.
* `AgentHandle` reports the current task (the first line of the message that started the turn), last activity,
  whether the backend process is resident and whether an input is waiting (`has_pending_input`: sent, no turn
  has taken it yet). Before starting a queued input the actor reads its whole mailbox, so a `Stop` sent after an
  input wins. When it stops, the inputs no turn took (queue and mailbox) go to `AgentEnv::inputs_dropped`. An idle Claude Code
  process is stopped after `idle_stop` (10 min) and `AgentEnv::process_released` is called; the actor stays and resumes
  the session on the next message.
* Tests use `mlc_llm::mock::ScriptedChat` and a fake in-memory `AgentEnv`.

### mlc-release — signed releases
Spec: `docs/specs/updates.md`; the maintainer's procedure: `docs/RELEASING.md`. Depends only on `mlc-protocol`.
* **Features.** None (default): the pure core, which is all sub-zero uses. `fetch`: the network and file feeds and
  the updater (`reqwest`, `tokio`, `url`; enabled by `mlc-daemon` and `mlc-cli`). `sign`: the maintainer tooling and
  the `mlc-release` binary (`required-features = ["sign"]`). Never enabled in anything that ships inside the app.
* **Core modules.**
  * `manifest`: `Manifest` / `Artifact` (`kind: binary|asset|source`), `ReleaseId`, `BINARIES`, and every validity
    rule (size caps, path rules, unique names, the five binaries at `bin/<name>`).
  * `keys`: `TrustedKeys` (embedded from `release/trusted-keys.json`, which ships empty), `SignatureFile`,
    `KeyStatement`; effective set = the higher `serial` of embedded and stored.
  * `verify`: `verify_signature`, `verify_manifest` (the §5.6 order), `verify_key_statement`, `verify_artifact_file`
    (no symlinks, exact size, constant-time SHA-256 compare, embedded identity matches the manifest).
  * `state`: `updates/state.json`, the anti-rollback floor (`highest_seen`, `highest_published_ms`, `keys_serial`),
    never reset silently, never lowered by a concurrent writer.
  * `layout`: `Releases` over `$MLC_HOME/releases` (staging, `commit`, `import_local`, `switch_current`, `rollback`,
    `reverify`, `prune`, `remove`; the caller takes `Releases::lock`). Links are relative symlinks swapped with
    `rename(2)`; every read opens without following symlinks and is bounded.
  * `managed`: `Managed::sync_file`, the 3-way merge of shipped files the user may edit (`defaults-base/`).
* **`fetch`.** `feed` (`Feed` trait: `HttpFeed`, `FileFeed`; https only, localhost http behind
  `MLC_UPDATE_ALLOW_LOCALHOST_HTTP`, redirect and address rules, bounded streaming, `file_url_path`) and `updater`
  (`Updater::check` / `stage`, `Available`, `CheckOutcome`, `effective_keys`; key rotation is processed before the
  manifest; staging reuses identical files from installed releases).
* **`sign`.** `sign` module (key generation, `build_manifest`, `sign_with`, atomic writes) and the `mlc-release`
  binary: `keygen | manifest | sign | verify | rotate | fingerprint`. `script/release.sh` drives it.
* Open item for the owner: with threshold 1 a stolen day-to-day key can take over the key rotation (DECISIONS 184). The test for
  it in `tests/review_1.rs` is ignored until that is decided.

### mlc-daemon — `mlcd`
The modules, by what they are about. Each begins with a description of itself.

| About | Modules |
|---|---|
| Start and wiring | `main`, `lib` (`Daemon::start`), `config`, `core` (shared state), `server`, `handlers` (one request → one answer), `hello`, `subzero`, `open_files` (raises the limit of open files), `resume` (turns that a restart cut short go on) |
| Projects | `ops` (projects, channels, threads, index), `files`, `system` and `defaults` (the "Malachite" project and its widgets), `gc` |
| Agents | `agents`, `lifecycle`, `env` (`AgentEnv`), `spawn`, `fire`, `fork`, `manage`, `routing`, `chordinator`, `watch`, `schedules`, `delegate`, `send_files`, `processes` |
| Permissions | `authorize` (Claude Code's tools), `gate` (every request passes here), `approvals` (timeouts), `policy_edit`, `plans` (plans, questions, skill cards), `jail` (Linux: the sandbox of ADK, Grok, `delegate` and the readers, and the proof at the start) |
| Versions | `vcs_human` (a person's commits), `merges`, `landing`, `git_sync` (`main` and the folder's git branch stay the same), `remote` (projects on a hub) |
| Models | `providers`, `backends`, `catalog`, `google`, `adk`, `grok`, `tuning`, `guardrails`, `compaction`, `capabilities`, `pragma`, `usage` |
| Media, web, skills, memory | `attachments`, `media`, `perceive`, `cutout_tool`, `search`, `skills`, `memory` |
| Workflows | `workflow`, `build_slots`, `mac` |
| Disk | `storage`, `builds`, `languages` |
| Updates | `updates`, `quiesce` |

* Wires everything: `Daemon::start(config) -> DaemonHandle`, which is usable in-process from tests.
  It serves the Unix socket at `paths::socket_path()` (replacing a stale socket, and refusing to start if
  another daemon answers `Hello`). One task per connection with subscription filtering.
  It has a global `broadcast<Event>` bus, and a lagging client gets `Event::Lagged`.
* `ImportT3` (`import_t3.rs`, DECISIONS 454): T3 Code history, read only: the main conversation into an empty
  `#general`, the rest into the forums `#t3` and `#t3-subagents` per project, signed by an offline `@t3` agent;
  ids derived from the T3 ids so a second run skips what it wrote.
* Implements every `Request`. CreateCategory = store + `vcs import_dir(root)` into `main`
  + index open/refresh in the background (`IndexUpdated`). SpawnAgent = create a room per placement,
  create branch `agent/<slug>-<4 chars>` from `main`, materialize the workdir, and start the agent actor
  with its backend. SendMessage to a room with a live agent forwards to it. `AuthorizeTool` maps
  Claude Code tool names: `Bash` → `check_command`; `Edit|Write|MultiEdit|NotebookEdit` → path
  inside workdir; `Read|Grep|Glob|LS` → allow except secret dirs; `mcp__malachite__*` (external and
  coordinator tools; `InvokeTool` checks the agent's own offer) → allow, any other `mcp__malachite__*` → deny;
  `WebSearch` → allow; `WebFetch` → allow for a public `https` address (a strict reading of the text, `example.*`
  asks, then a 2 s lookup that asks when the name points at a private or local address), else Ask with the signature
  `WebFetch` (no card in Full auto or once approved); others → Ask (docs/specs/capabilities.md §8). For
  `@chordinator` every Claude Code tool but the todo list is denied, WebSearch and WebFetch included. Approvals are stored
  and loaded at the start. A question that was open when mlcd stopped is answered "expired" at the next start; the agent asks
  again when it goes on.
* **One gate for every question** (`gate.rs`, `Core::request_permission`; docs/specs/skills.md §7). The same question of the same
  agent joins the card that is already there. The same means the exact command, or the tool with its input: another command of
  that signature gets a card of its own, and only a yes for longer than once answers both. What the owner denied is remembered for 30 minutes and answered without a card;
  the third repeat stops the turn. A question that waits longer than `approvals.detach_after` (2 minutes) answers the tool
  with `HELD: …` and the card stays: when the owner answers, the agent is told, and a yes gives it a ticket for one use within
  an hour.
* **Cards** (`plans.rs`). `submit_plan` and `ask_user` make a card and answer at once with `HELD:`; nothing blocks. The owner's
  answer reaches the agent as a message of the system, also after a restart, or when the agent comes online.
* **Restarts** (`resume.rs`). Agents that were in the middle of a turn are told to go on. What an agent was told, asked and what
  waits for it is kept per agent (`agent.<id>.told|asks|waiting|withdrawn`), so nothing is said twice or lost.
* **Running turns** (`mlc_protocol::timeline`, docs/specs/live-turn.md). A turn is one message. When somebody writes while it
  runs, what it had shown stays where it is and the rest goes on below the newcomer. mlcd writes these places
  (`Message::place`, `Event::MessageCut`), and `Request::RoomPage` gives a page of a room with the turns that reach into it.
* Lifecycle (`lifecycle.rs`): `AgentOn` / `AgentOff` / `AgentStatus`, `StopAgent` (= off with confirm), the
  online cap and LRU eviction (`Activity`, persisted as `agents.last_active_ms`), and restore of online agents on
  start. Spawn, on and off are serialized by `core.lifecycle`. Setting `agents.max_online` applies at once (idle
  agents only). Every running actor counts against the cap, an agent in error included; one with an input
  waiting or an open request of its parent counts as busy. Spawn checks the cap first (`room_check`) and evicts only after its
  branch, working copy and room exist (a failed spawn turns nobody off).
* Mentions and routing (`routing.rs`, DECISIONS 85–86, 89): `post_human` keeps the message, parses its mentions
  and delivers to each named agent that is online or in error (the message is the retry; `lifecycle::revive`
  starts its actor when none runs). Offline and unknown names give `MentionOutcome`s. A message that names
  no agent follows the rule (`routing.toml` default agent → the room's agents → request → `@chordinator` → chat).
  `Dispatched` is the (message, agent) ledger that makes every path deliver at most once; an entry is released
  when the delivery can't be handed to the actor and when an actor stops before a turn took it
  (`DaemonEnv::inputs_dropped`). `@words` that name no agent at all (`@types/node`) don't address the message:
  they are `Unknown` and the rule routes it as written. `@chordinator` gets `Coordinator` only when a named
  worker actually got the message. After a failed turn the Chordinator still takes deliveries while its actor
  runs (`can_take`). `PostMessage` answers `PostResult`; `SendMessage` routes the same and adds system notices.
  `AgentOn { deliver }` uses `deliver_existing`.
* Chordinator (`chordinator.rs`, DECISIONS 87–88): `write_defaults` (`routing.toml`, `agents/chordinator.md`,
  written if missing, kept current by `Managed::sync_file`: edits are merged, a conflict leaves `<file>.new`). `ensure_all` on
  start and `ensure` on `CreateCategory` (config flag `chordinator`, default true; tests that count agents turn it off).
  Also `default_provider`, and `coordinate(CoordinatorAction)`: status text, `agent_on`, `assign_task` (memory search this
  turn, readable ids, not already delivered, online, rate-limited; claims the message for the worker before posting the
  hand-off, so parallel calls hand it over once; delivers `Delegated`), and schedules through `subzero::proxy`. The agent
  mlcd created is recorded in the setting `agents.chordinator_of.<category>`; another agent called `chordinator` is
  renamed aside (`chordinator-2`) by `ensure`. On the `claude` CLI a new Chordinator uses `haiku` when no model is chosen
  (`coordinator_model`). Its tools add `goal_set`, `goal_clear`, `nudge_set`, `nudge_off`, `nudge_agent`, `watch_add`,
  `watch_rm` and `watch_list` (all through `watch::coordinate`); `schedule_add` takes `when` in English. `DeleteChannel`
  refuses the Chordinator's channel. `DaemonEnv::memory_search` records the turn for that check. Tests:
  `tests/mentions.rs`.
* Channel icons (DECISION 182): `SetChannelIcon { id, icon, color }` is a patch of a text channel's icon and its
  color: a part left out is kept, `null` is the default, a name sets it. It answers `NotFound` for an unknown
  channel, `BadRequest` for a forum (it keeps its own icon) and for a sent name outside `appearance::CHANNEL_ICONS` /
  `CHANNEL_COLORS` (names are trimmed and lower-cased, blank = default; a request with a bad part changes nothing).
  The store merges the patch with the stored look in one transaction, so changes of different parts made at once
  both land. The result is published as `ChannelUpserted`. Tests: `tests/channel_icons.rs`.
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
  * Schedules are written in English (docs/specs/autonomy.md §1.6): `check_add` turns English in `cron` into the
    five fields (`when::parse_at`, local zone) before it reaches sub-zero and keeps the words in `when_text`. A one-time
    schedule (`once_at_ms`) is sent only to a sub-zero whose `Hello` lists `schedule.once.v1`; it fires once (a missed
    one at wake-up, as catch-up) and is removed after mlcd acknowledges it. People only ever see
    `Schedule::describe` / `next_line` ("every weekday at 9:30 am", "next: tomorrow at 9:30 am (in 7h 40m)").
* Watches, goals and nudges (`watch.rs` + `watch/eval.rs`, docs/specs/autonomy.md §2, §3, §8.1; caps `watch.v1`).
  Each `Watch` (`mlc_protocol::watch`) is the setting `watch.<id>`; watches of agents that no longer exist are dropped
  on load and `forget_agent` removes an agent's. The evaluator listens to the event bus (a quick pass for settles,
  owed nudges and the digest) and ticks every 30 s (timetables, silence, waiting cards, `until`, the hourly cap).
  * `/goal`: an idle agent is nudged after a 3 s settle with a template posted as @chordinator ("Step done" after a
    `finish_task`); a pending card gets the waiting text once per card; cooldown 60 s (5 min for coordinator-made);
    the coordinator is told after 3 nudges without progress and the goal pauses after 6; 20 nudges an hour per agent;
    out of credit or failure pauses it until the hold lifts or the agent is online again; `until` ends it;
    `goal_done{evidence}` meets it. `/nudge` is a timetable (default every 10 minutes, at least 5 minutes apart).
  * Coordinator subscriptions: `assign_task`, the coordinator's own spawns (seen on the bus) and `goal_set` subscribe
    it to the worker's finished / failed / out-of-credit / waiting-10-min events until the task or goal ends; events
    within 20 s are merged into one "Since <time>: …; …" digest in its room. Events `WatchChanged`, `WatchRemoved`,
    `WatchFired` go only to clients whose Hello wants `watch.v1`. Tests: `tests/watches.rs`.
* Policy editing (`policy_edit.rs`, caps `policy.edit.v1`): `GetPolicy` (rows, blocks, unblocked, rules in English,
  approvals, the file path); `SetBlocks` validates, edits `policy.toml` with `toml_edit` (comments kept), checks the
  new file loads, writes it atomically and calls `Policy::set_rules`; `ListApprovals`, `AddApproval` (Agent, Category
  or Global; a blocked command is refused), `RevokeApproval`. Tests: `tests/policy_edit.rs`.
* Approval timeouts (`approvals.rs`, docs/specs/autonomy.md §5, caps `approvals.timeout.v1`). Every permission, plan
  and question carries a `recommended` option (Allow once for an asked command; Deny for strict, outside the
  workspace, network and unknown tools; Approve a plan unless `if_no_answer: "reject"`; a question's recommended
  answer; nothing for a skill grant). Settings `approvals.timeout[.command|.plan|.question]` (off by default, at least
  5 minutes) give `deadline_ms`; changing them measures pending prompts from the change. A 15 s sweeper takes the
  recommended option (`resolve_permission_by_timeout`, `plans::answer_by_timeout`, `decided_by_timeout`, never in the
  deny memo). `WaitForMe` clears one prompt's deadline. `gate.rs`: a call still waiting after
  `approvals.detach_after` (2 min) answers `HELD: …` and a later allow sends the whole call with a one-use ticket (1 h).
  `agent.<id>.plans` = `ask|next|always` approves plans ahead (still posted as cards).
* Attachments (`attachments.rs`, C4): `AddAttachment` stores a picked file or pasted bytes under
  `<data>/attachments/<2 hex>/<id>`, where the id is BLAKE3 (derive-key mode) of the name and the content
  (`attachments::content_id`), with a `<id>.json` sidecar (name, mime, kind, language). One id is one name and one
  content, so an id never changes what it resolves to; the same name and content is stored once. It refuses
  anything over setting `attachments.max_bytes` (default 25 MiB) with "x is 30 MB; attachments can be at most 25 MB
  (setting `attachments.max_bytes`)", folders, special files and secret paths. A stored copy whose bytes differ is
  replaced on upload. `ReadAttachment` answers the stored path after checking size and hash (a damaged copy is
  refused). `attachments::resolve(ids)` gives the `Part::Attachment`s for `PostMessage` (C1), with the same check.
  Nothing is deleted yet. For agents (docs/specs/capabilities.md §5): an attachment is marked for its category
  (`<data>/attachments/categories/<cat>/<64hex>`), so an agent reaches only its category's by handle
  (`attachment:att_<12hex>`); Claude Code gets copies `<12hex>-<name>` in
  `<data>/categories/<cat>/inbox/<agent>/` (mode 0700, swept after 30 days), passed with `--add-dir`.
* Media out (`media.rs`, docs/specs/skills.md §11): `send_media` puts a file of the working copy into the chat; its type comes
  from the content. `convert_media` runs an installed converter in the sandbox.
* Skills (`skills.rs`, `skills/install.rs`, `skills/run.rs`): the shelf of an agent is `<data>/skills/<agent>/<name>` and its
  records are a setting. Installing copies, scans and pins; it runs nothing. Only `skill_run` runs a script, only of a loaded
  skill, in the sandbox with the shelf read-only. A loaded skill cannot be unloaded: the way out is another agent.
* Files between agents (`send_files.rs`, docs/specs/agentic-ui.md): checks the paths, clones the files into a folder of
  the receiver's inbox, posts `Part::FilesSent` in its room and delivers it like any message.
* Google sign-in (`google.rs`, docs/specs/gemini.md §5): hands the `providers.google-cloud.{project,location,
  fallback_location,base_url}` settings to `GoogleAdc::set_settings` and checks them on `SetSetting`; the
  `hosted:google-cloud` backend is registered only while `google_adc().status()` is SignedIn (no network), re-checked
  on `ListProviders`, on a settings change and every 5 minutes (`ProviderChanged` when it flips); reach Subscription;
  `SetKey` refused; `TestKey` is "test sign-in" (`countTokens`, 40 s, shown, not stored). `adk.rs` is the
  `hosted:google-adk` side (see mlc-adk); its state dir goes when the agent is deleted. `google::enable_api` answers
  `EnableProviderApi` (gemini.md §17, DECISIONS 347–350): turns the Vertex AI API on with the owner's sign-in
  (`mlc_providers::gemini::service_usage`; `MLC_GOOGLE_SERVICE_USAGE_URL` only under `MLC_HOME`), only when the owner
  asks (`mlc providers enable-api`, the "Turn it on" button); agents are refused by the CLI and by `mlc-policy`.
* Capabilities (`capabilities.rs`, docs/specs/capabilities.md §2, §6, §7): `services()` (`HarnessServices`: search
  and fetch from `search::avail`, `file_text` from the setting and `osascript`, the helpers, the image maker,
  spawning; model lists waited on at most 2 s), the Auto helper choice (tiers, then price; Google Flash on the
  Google sign-in, then on the two Google key rows, then through OpenRouter, DECISIONS 328; the image maker in the same
  order; `hosted:google-adk` is never picked), `chosen_unfit` and the
  `SetSetting` check that refuses an unfit helper, `for_agent` / `resolve_request` with the route adjustments
  (Claude Code Backend facts filled where its list is silent, disallowed backend tools dropped, browser off for
  Claude Code and the Chordinator, spawning per agent, the Chordinator's Malachite rows unavailable but its input
  rows). `tuning::effective` fills `EffectiveTuning::capabilities`. `providers.rs` applies the override table once in
  `merge_models`.
* Perception (`perceive.rs` + `perceive/`, docs/specs/capabilities.md §5): the `AgentEnv` media methods.
  `image` (`sips`: resize to the input limits, convert), `pdf` (PDFKit through `osascript -l JavaScript` under its
  own narrow Seatbelt profile (on Linux `exec_narrow`): page count, text per page, page images for scanned pages), `office` (`textutil`),
  `audio` (`afconvert`; `ffmpeg` only when installed and afconvert cannot read it), `cutout` (Apple Vision subject
  masks through JXA under the narrow profile, one at a time, 180 s, 100 MP; capabilities.md §12). Image-making models
  get 2048 px / 4 MP input images (`image_limits`), others 1568 px / 1.15 MP. Every tool goes through
  `mlc_policy::exec`: tagged, its own process group, reported to sub-zero, 30 s, fixed `PATH`, no network,
  arguments quoted. `service` answers native preparation and the helpers (describe 700 tokens, transcribe 4,000; a
  helper times out after 45 s, the `claude` CLI after 90 s). `cache`: `<data>/perceive/cache`, keyed by the bytes,
  route, model, question and pages; answer text only; 256 MB (least recently used go first), 30 days.
* Usage (`usage.rs` + `usage/`, docs/specs/usage.md §3–§5): the book (each provider account's latest
  `UsageReport`, turn times for the estimate; in memory), spend per agent on `AgentMeta.spend` (provider cost, else
  catalog price × tokens, estimated; a Claude Code session on an API key books on account `api-key`), holds
  (`holds.rs`: an account's limit hold in `usage.hold.<provider>.<account>`, mirrored on each agent's
  `AgentMeta.hold`; parked deliveries in `usage.parked.<agent>`, the owed turn in `usage.continue.<agent>`), caps
  (`caps.rs`: default, agent, swarm in `usage.caps`) and pause on warning. One timer task (started with the socket
  server) looks at the wall clock every 30 s. A wait for a provider's reset ends 60 s after that time, a pause whose end mlcd
  chose itself ends at the time shown; agents go on 2 s apart; quiesce defers it. A limit that comes back within 30 minutes
  counts, and after three such waits only the owner lets the agent go on. `early.rs`: a provider may give a window back
  early. Any reading that shows room ends the wait, and every 15 minutes a subscription that waits gets one tiny request to
  find out. At most 64 messages are kept for a waiting agent; a request that was taken back is removed from them. Requests:
  `UsageStatus`, `RefreshUsage`, `ResumeHold`, `CancelHold`, `SetSpendCap`, `SetPauseOnWarning`.
  `Event::UsageChanged` goes only to connections whose Hello names `usage.v1` (`server.rs`).
* Room and agent management (`manage.rs`, DECISIONS 122–125): `RenameThread`; `DeleteThread` (stops the post's
  agents, commits their working copies to their branches, removes records and working copies, keeps branches;
  `AgentRemoved` before `ThreadDeleted`); `DeleteMessage` (a streaming message's turn is cancelled first and the
  message deleted once it finished; its pending permissions are denied; `MessageDeleted`); `ClearRoom` (deletes the
  room's messages, denies its agents' permissions, stops their actors, resets backend sessions, restarts those that
  ran; `RoomCleared`); `UpdateAgent { patch }` (refused while busy; unique handle per project; the Chordinator can't
  be renamed; a running agent restarts on the new spec, a new provider starts a new session; a notice says what
  changed); `RemoveAgent` (keeps the branch, the room and its messages; refuses the Chordinator). Tests:
  `tests/manage.rs`.
* Project files (`files.rs`, DECISION 126): `ListFiles` / `ReadFile` read the category's VCS (`main`, or a named
  branch's head), never the project root: `.gitignore`d files never appear, credential locations are hidden and
  refused (`PermissionDenied`), sizes come from blob headers, contents go through `files::contents_from_bytes`
  (binary detection, byte cap, `max_bytes: Some(0)` = default). `Outline` answers one file's symbols from the code
  index. Blocking work runs off the runtime.
* Fork (`fork.rs`, DECISION 127): `ForkRoom { room, through, into, agents, only_agent }` copies messages (new ids,
  remapped authors; reasoning and pending cards dropped, streaming made complete, commit cards kept only within a
  project) into an empty room or a new sibling (`<name>-fork`, `<title> (fork)`), respawns the room's agents but
  the Chordinator through the normal spawn path (`-copy`, `-copy-2` names) with branches at the fork point, in one
  transaction (a failure removes everything again), and answers `Forked(ForkResult)`. Claude Code copies get the
  conversation once as a `<malachite-context>` block (setting `fork.context.<agent>` until handed over). Tests:
  `tests/fork_files.rs`.
* Updates (docs/specs/updates.md §8; DECISIONS 185, 191, 195):
  * `hello.rs`: `build_info()` (`mlc_protocol::build::current("mlcd")` with `store_schema`), put in every `Hello`
    answer. `note_client` only logs a client's build at debug; a client is never refused.
  * `updates.rs`: the update service, one state machine in `Core::updates`, persisted through
    `mlc_release::state` and pushed as `Event::UpdateChanged`. It handles `UpdateStatus | UpdateCheck |
    UpdateDownload | UpdateApply { Now | WhenIdle } | UpdateRollback | UpdateCancel`, all answered with
    `Response::Update(UpdateStatus)`. A scheduler checks 10 s after start and about every 6 h (±10 %) when a feed
    (`updates.url`: `https://` or `file:///`), an installed release and a trusted key exist; it **stages** what it
    finds and never switches. Apply forwards `SzRequest::ActivateRelease` over the sub-zero link and answers
    `Applying`; the next mlcd reports the outcome from `releases/last-activation.json` and the marker
    `updates/applying.json`. Settings (`updates.url|channel|check|apply|drain_minutes`) are read when used.
  * `quiesce.rs`: `Quiesce { deadline_ms }` / `Resume`. While quiesced, new human sends, agent turns and
    hand-offs are refused with `Unavailable` ("mlcd is restarting for an update"); an agent's room message is posted
    but its forwarding is held until `Resume`, as are due versions of image requests and kept messages; merge proposal
    requests and schedule runs wait. In memory only: a restarted mlcd starts un-quiesced. Reads, `Hello`, `Subscribe` and
    `Shutdown` are never gated.
  * `defaults.rs`: the system category's widgets as managed defaults: release assets under `assets/defaults` are the
    `upstream` branch of its VCS, merged into `main` (fast-forward or a pending merge), one notice in `Malachite/#ui`,
    `defaults.synced_release` for idempotence; runs at start, never blocks it.
  * `chordinator.rs` keeps `routing.toml` and `agents/chordinator.md` current with `Managed::sync_file`.
* Providers, keys and tuning (docs/specs/providers.md; DECISIONS 200–215). Modules:
  * `providers.rs`: `ListProviders { include_non_chat }` (OpenRouter first, then the ones set up, then the rest; a
    `ProviderState` per provider: reach `Direct|Gateway|Subscription|Cli|Custom|Unavailable`, key slots with hints and
    the last check, detected keys, model count from the provider's own list within 2 s, else the catalog's, a one-line
    note), `SetKey`, `RemoveKey`, `UseKey`, `TestKey` (one cheap authenticated call, recorded as
    `providers.<name>.check.<slot>`), `SetProviderConfig` (base URL: https, or http to this machine; setting
    `providers.<name>.base_url`), `ImportDetectedKeys` (copies environment and shell keys into slots). After every
    change it publishes `Event::ProviderChanged` and rebuilds the backends. A key value is in this module only for the
    request on its way in, one test call and the import comparison; error texts go through `redact`.
  * `backends.rs`: the registry (`reload_backends`): the built-ins (ChatGPT, xAI, OpenRouter, the claude CLI, the mock,
    custom endpoints) plus one `HostedChat` (or `AnthropicChat`) per catalog row that has a direct API, an agent-model
    kind and a usable key (stored, environment or shell file); base-URL overrides are applied here. `list_models`
    merges the backends' lists (5 s each; OpenRouter's is the catalog).
  * `catalog.rs`: loads `<data dir>/catalog/openrouter-models.json`, refreshes the OpenRouter model list (start, daily,
    `RefreshCatalog`), keeps `CatalogStatus`, publishes `Event::CatalogChanged`.
  * `tuning.rs`: `effective(core, ctx) -> EffectiveTuning` once per turn (preset from `guardrails.rs`, fast only where
    the model has it, compaction policy from the preset + `agents.compaction.*` + the agent's override, spawn limits,
    `web` availability, the window, key slot, routing pin); effort normalization when a model is chosen (`clamp_spec`,
    `UpdateAgent`); `AgentMeta` (parent, depth, fired, stats) under the setting `agent.<id>.meta`; `record_stats`
    (called by the chat loop only, so Claude Code agents keep zero statistics). A new agent is noted as `making.<id>`
    before its branch, copy and room exist, and the note goes when it is stored: `unmake_left` removes at the start
    what a crash in between left.
    `AgentTuning` is part of `AgentSpec`, so it is persisted with the agent.
  * `guardrails.rs`: `resolve` → the preset and where it came from (the agent, `agents.guardrails.default`, the system
    category, the model's intelligence from the table or the guess; Claude Code counts as 60).
  * `compaction.rs`: `SummarizeAgent` (a one-shot flag `agent.<id>.summarize_next` that the next turn's `effective`
    consumes; refused for Claude Code and offline agents), `load_summary` / `save_summary` (`agent.<id>.summary`, at
    most 64 KiB).
  * `spawn.rs`: `spawn_child` (limits, parent and depth, the `spawned` forum, the child's inheritance, the task hand-off)
    and `children`; a watcher relays a child's `finish_task` summary to its parent's room. `ask_child` and the
    request ledger of image children (queue per child, request numbers stored, `generated/<child>/<NNN>[-vK].<ext>`
    or `save_as`, never overwritten, variants as sequential turns with one `ChildReport`, waits up to 1800 s,
    "Prompt: " on relays, reports to unwaited requests capped at 10 wakes per child and parent in 10 minutes, a
    second same-model spawn reusing the live image child; providers.md §8.1). `cutout_tool.rs`: the
    `remove_background` tool on `perceive::cutout` and `cut_saved` for `remove_background: true` (`<stem>-raw.<ext>`
    kept, the cut as `<stem>.png`; capabilities.md §12). `merges.rs`: when a person's `Merge` lands in an agent's
    branch, each idle online agent on it has its clean working copy follow at once (a busy one or one with edits
    follows at its next VCS step) and gets one line naming up to 8 arrived files (DECISIONS 275). `fire.rs`: `FireAgent`,
    `RehireAgent`, `fire_child`, `refuse_if_fired` (checked in `Core::agent_on`).
  * `search.rs`: `web_search` and `web_fetch` on `mlc-search` (Brave, else Firecrawl; Firecrawl, else the guarded plain
    fetch; one move to the other backend on Quota or Unauthorized; 20 calls a minute per agent, 120 an hour per project;
    one log line per call with the host only) and `avail` for `WebAvail`.
  * Settings the daemon reads: `agents.guardrails.default`, `agents.compaction.{enabled,threshold,model}`,
    `agents.spawn.{enabled,max_depth,max_children,max_live}`, `catalog.refresh`, `search.provider`, `search.fetch`,
    `providers.<slug>.base_url`, `capabilities.{vision_helper,audio_helper,file_text}`,
    `usage.{caps,pause_on_warning,pause_at_pct}`.
* The workflow engine (`workflow.rs` + `workflow/`, docs/specs/pragma-engine.md; DECISIONS 380-393): the swarms an agent
  on Pragma starts with `run_workflow`, or a person with `mlc workflow start`. The rules (what waits for what, who
  reviews, what a failure does) are pure functions in `mlc_protocol::workflow`, the words are written by
  `mlc_agent::swarm`; the engine carries them out. One loop per workflow looks at the record, the agents and the
  repository, does the next thing and looks again. It never decides from the event that woke it, so doing a look twice
  changes nothing and a restart goes on where it was.

  A workflow is a list of phases, a phase a list of tasks, and each task has one agent, a goal, an instruction and an acceptance
  line. When a task reports, its `check` runs, others review what changed, and only then its branch is merged into the
  orchestrator's branch. The next phase begins when the last one is done. At the end the orchestrator gets the report as a
  message and lands the result.

  | file | holds |
  |---|---|
  | `workflow.rs` | entry points, registry of running workflows, the record, starting and steering |
  | `workflow/run.rs` | the loop, starting tasks, the end, the report's delivery |
  | `workflow/hands.rs` | running agents watched: states, clocks, nudges, faults and what comes next, release |
  | `workflow/judge.rs` | a report judged: what changed, the task's `check` (3 at once) |
  | `workflow/changes.rs` | what a branch changed: files, counts, a diff as a file |
  | `workflow/reviews.rs` | glue of `mlc_protocol::workflow::review`; the form and the check of `finish_task` |
  | `workflow/land.rs` | merges into the orchestrator's branch, one at a time |
  | `workflow/ask.rs` | questions to the orchestrator, reminders, then the owner |
  | `workflow/room.rs` | room for another agent, the ramp, a provider that does not answer |
  | `workflow/pause.rs` | pause and resume, budget, full disk |

  * The record is the setting `workflow.<id>`, written before every action that must not happen twice; the living plan has
    its own key, `workflow_spec.<id>`, written only when it changed, before the record. `Event::WorkflowChanged` tells
    clients at most every 250 ms.
  * **Limits.** `run::start` is the only place that gives a task an agent, so the number of agents at once is never above the
    limit; a task that has none says "Waiting". A new workflow starts with 40 agents at once, 300 in all, $50 and 3 rounds
    of review (`mlc_protocol::pragma`). The number grows step by step and shrinks when memory or the provider says so
    (`room.rs`). Agents of a workflow do not count against `agents.max_online`. With little free disk everything waits and
    goes on by itself.
  * **When something fails** the task gets a nudge, then a fresh agent, and then the owner or the orchestrator decides: retry,
    accept or skip (`mlc workflow decide`). A provider that does not answer holds everybody; one agent tries, and when it is
    answered the others follow.
  * A message to an agent that waits is answered and counts as work. An orchestrator that only waits for its workflow does not
    take one of the default places of `agents.max_online`.
  * `build_slots.rs`: heavy commands (cargo, xcodebuild, npm builds…) of workflow agents and their checks take turns,
    first come first served; `agents.pragma.builds`, else a number from cores and memory. A chat agent waits in
    `DaemonEnv::exec` before the command's timeout begins, Claude Code in the answer to its permission request. An agent
    has at most one slot. Other agents of the owner never wait.
  * `mac.rs`: what this Mac has left (memory, disk, cores, RAM) behind the trait `Mac`, readings kept 2 s; one that
    cannot be taken holds nothing up. `DaemonConfig::with_data_dir` (tests) uses `RoomyMac`, which always has room; a test
    about room sets `DaemonConfig::mac`, and the engine's clocks with `DaemonConfig::swarm`.
  * Settings: `agents.pragma.{max_parallel,max_agents,budget_usd,review_rounds,builds}`. Tests: `tests/workflow_*.rs`.
* Disk space (`storage.rs` + `storage/`, capability `storage.v1`):
  * `disk.rs` reads folders with `getattrlistbulk`: blocks, blocks no other file has, clone id and count. `kind.rs` says
    from names what a file or folder is (pure); which folders are builds the presets of the build store say
    (`builds::Known`, `Presets::what_is`), and a folder nobody knows is what its files are. `index.rs` keeps the folders with
    one record per file; `changes.rs` asks FSEvents which folders changed
    since the last look, also over a restart. For a file with several names macOS may record another name's folder, so
    folders with such files are asked for their time (a file that had two names only between two looks escapes that
    until its folder changes again; a cleaning checks for itself). `sum.rs` adds up: each block once, at the smallest folder
    that holds everybody who shares it; a file that is also in `cache/fp` belongs to the project. A clone that was written
    to where it is has a clone id of its own and shares the rest: only for those (`Rec::partly`), and then for one file of
    each set of clones, the places of the blocks are asked (`F_LOG2PHYS_EXT`), and what overlaps is counted once. Folders
    that cannot be read are named in the status (`unread`). `clean.rs` lists and removes.
  * One look at a time, on a thread of its own with low CPU and disk priority. Its index is on disk
    (`cache/storage`), in memory only while it runs; the result stays. Everything is read again after 7 days, when the
    record of changes is lost, when `FORMAT` (bump it with `kind.rs`) differs, or
    when a preset changed (`Kept::says`).
  * A build goes through the build store (`builds::delete_one`), and only when no file in it is one that a commit would
    record (`mlc_vcs::recorded_in`: neither committed nor merely not ignored). Finished results in it stay, and neither the
    list nor a recommendation promises their space (`Tool::frees`). Of the tools' folders in `sandbox/cache` only the parts in
    `kind::refills` go; a new one in `tool_env` needs a line there (a test says so). Whether a stopped agent's files can
    be put away is found out after a look, once until something in them changes (`review_copies`), so a recommendation
    names only what the list will hold.
  * A cleaning needs a list (`PlanCleaning`, good once, for an hour) and `CleanStorage`. Each item is checked again when
    its turn comes: what kind of folder it is, files of the project in it, the agent's state (before and after the move),
    something locked in the Finder, a program that runs there or in the agent's files. What goes is renamed into
    `.removing` first; a working copy is looked through where it is and again in `.checking`.
    `storage.clean.{auto,after_days,below_gb}`:
    hourly, only builds, off by default.

### mlc-cli — `mlc`
Every command has `--help`, `--json` for programs, and `--for <duration>` for the longest time it may run. `mlc` needs mlcd and
sub-zero; the exceptions are named. Rooms are written `project/#channel` or `project/forum/<post title or id>`, or as a raw id.

| Commands | What they do |
|---|---|
| `subzero install\|uninstall\|status` | The LaunchAgent, on Linux the systemd service of the user. Only a person runs it |
| `sz …`, `daemon [--stop\|--restart\|--foreground]` | Processes, budget, daemons and UI builds; start, stop or restart mlcd. `--foreground` runs it without supervision, for debugging |
| `status`, `version` | Everything at a glance; the versions of `mlc`, mlcd and sub-zero and whether they fit. `version` needs neither up |
| `login\|logout <provider or address of a hub>`, `auth`, `keys ls\|set\|rm\|use\|test\|import` | Sign-in and API keys. `keys set <provider> -` reads the key from stdin; a key is never printed |
| `providers ls\|show\|refresh\|set\|enable-api`, `models [--detail]`, `caps`, `helpers`, `adk install\|status` | What there is to run agents on: reach, settings, effort levels, price, what each model can do, helpers for what it cannot |
| `cat new <name> <path>\|clone <address>\|ls\|rm`, `ch …`, `thread new`, `ls` | Projects, channels (`ch icon` gives one a look), posts |
| `send <room> <text>`, `tail <room> [-f]`, `chat <room>` | Talk to agents. `send` says who did not get the message and exits with 3 then; it also says when an agent of another room got it, and `--wait` waits only for agents of this room |
| `agent spawn\|ls\|on\|off\|stop\|status\|mode\|set\|fire\|rehire\|summarize` | Agents. `off` asks for `--confirm` when the agent is busy; `set` changes model, effort, thinking, speed, guardrails, summaries, key, spawning and soul |
| `perm ls\|allow\|deny`, `policy check\|blocks\|block\|unblock\|instead\|reset\|approvals\|timeout\|plans` | Questions that wait, blocked commands, approvals ahead of time, time limits |
| `skills …`, `decision …`, `media` | Skills on an agent's shelf; cards (plans, questions, skill requests) with `approve\|deny\|answer`; converters of this Mac |
| `goal`, `nudge`, `watch`, `schedule` | Goals, check-ins, watches and shell commands on a timetable, all in English: `schedule add every weekday at 9:30 "<command>" --to @ann` |
| `workflow start\|ls\|show\|pause\|resume\|limit\|decide\|cancel` | Workflows. `start` takes a JSON file; the others take the id that `ls` prints, not the name |
| `usage [resume\|cancel\|cap\|refresh\|pause]` | Limits, money, who waits, dollar caps |
| `merge [<branch>\|@agent\|<merge id>]` | What is not on `main`; merging it; settling conflicts one by one, or with flags in a script. Exits with 2 when files wait (VCS_FINGERPRINT_PLAN.md §6.1) |
| `vcs …` | `docs/VCS_EXPERIENCE_SPEC.md` §3 |
| `storage [of\|clean\|auto\|builds\|languages]` | Disk space, cleaning, packed builds, language presets. What changes something is refused inside an agent |
| `search`, `grep`, `map`, `index`, `memory …` | The code index of the project folder, and project memory |
| `setting <key> [value]` | Read or write a setting of mlcd. A setting that was never written has no value; the default is not shown |
| `update status\|check\|download\|apply\|rollback\|install-local\|verify\|keys` | Releases. Checking, downloading and verifying happen in `mlc` itself, so they work when mlcd is down or too old. The feed comes from `MLC_UPDATE_FEED_DIR`, `MLC_UPDATE_URL`, then the setting `updates.url` |
| `mcp --agent <id>` | The MCP server that Claude Code starts (`mlc_claude_code::mcp::serve_stdio`) |
| `import t3 <statev2.sqlite> [--map FROM=TO] [--create-projects] [--only TITLE] [--dry-run]` | T3 Code history into a `#t3` forum per project (DECISIONS 454) |

When mlcd does not fit this build, every command says so in one line on stderr. `mlc --version` and `mlc --build-info` answer
before anything is read or connected.

### mlc-subzero — `subzero`, the init system
The contract is `mlc_protocol::subzero`, the client `mlc_client::subzero::SzClient`.
* **Scope:** only Malachite's processes (everything it spawns and their descendants). It never monitors or touches
  the user's other processes.
* **Boot:** LaunchAgent `dev.malachite.subzero` (RunAtLoad, KeepAlive) runs `subzero run`.
  * `mlc subzero install` is an explicit user action; agents can't run `launchctl`.
  * **Without the LaunchAgent, Malachite refuses to run** (CLI and UI).
  * On Linux systemd runs it: `malachite.service` of the user, or of the system (`subzero install --system --user <name>
    --env-file <file>`, for installers). There a sub-zero started by hand counts as well. LINUX.md §5 has the details.
  * Tests set `MLC_SUBZERO=inproc` together with `MLC_HOME` and run `SubZero::start` in-process.
* **Daemons:** `$MLC_HOME/daemons/<name>.bash`.
  * Settings go in a header: `# mlc: description=… mem=2G cpu=2 restart=always|on-failure|never`.
  * Enabled = a symlink in `daemons/enabled/`.
  * They run as `/bin/bash <script>` with `MLC_HOME`, `MLC_BIN_DIR`, `MLC_SZ_RUN` and the tag.
  * Only enabled daemons may run without an end. `mlcd.bash` ships with Malachite and is enabled at install.
* **Tracking:** a 500 ms scan of `proc_listallpids` → `PROC_PIDTBSDINFO` → `KERN_PROCARGS2` env, which finds
  `MLC_SZ`. On top of that:
  * kqueue `EVFILT_PROC` reports exits and forks right away.
  * On Linux: `/proc` for the scan, a `pidfd` per process for exits, and a look for new processes every 25 ms.
  * Ancestry memory: a child seen under a tracked parent stays tracked after it is reparented.
  * Identity is (pid, start time).
  * Processes tagged by a previous run are reaped at start.
* **Budget:** CPU = all cores; RAM = total − 4 GiB headroom; GPU memory = 12 GiB assumed (unified memory, so it is
  counted in `ri_phys_footprint`).
  * mlcd and the UI get a reserve; every live agent gets an equal share of the rest, covering its whole subtree.
  * Overrides go in `subzero/config.toml`.
* **Enforcement (graduated):**
  * `PRIO_DARWIN_BG` (efficiency cores, throttled I/O; on Linux `nice` 10 and idle disk priority), then SIGTERM to the
    group after a grace period, then SIGKILL.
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
  * With an active release the UI follows the release instead of file mtimes (policy in `ui.rs`, docs/specs/updates.md
    §10.2, DECISIONS 193): a shipped import follows `releases/current/bin/malachite-ui`; a staged (custom) build
    whose embedded `api` numbers fit the release is kept (`UiBuild::behind_release` says when the release is newer);
    one that does not fit (or is unreadable) is replaced as `current` by the shipped UI and kept as `previous` with
    status `Stale` (`SzEvent::UiFellBack`). Identities are read from the file with `read_embedded`, never by running
    the build. `SzRequest::RestartUi` re-runs the policy without recording an acceptance.
* **Releases** (`releases.rs`, `daemons.rs`; docs/specs/updates.md §7, DECISIONS 191–192). sub-zero depends on
  `mlc-release` without `fetch`.
  * `ActivateRelease { id, drain_ms }`: refuse first (release is `Staged|Good` and intact, `reverify`; the database
    schema is not lowered; the lock is free), write `activation.json`, quiesce mlcd (up to `drain_ms`, ≤ 30 min),
    switch `current`, restart mlcd, health check (45 s: `Hello` with the release's version and commit, then stays up
    10 s), apply the UI policy, probation 120 s, `Good`. The request answers when the switch is committed or after 5 s;
    the rest runs on a thread that outlives its caller. Any failure (or two crashes in probation) rolls back:
    `current` back, the release `Bad`, the database snapshot restored **only** if a migration ran during this
    activation (mlcd stopped and kept down meanwhile, the migrated file kept aside), mlcd and UI restarted,
    `SzEvent::ReleaseRolledBack`. A sub-zero that starts with an `activation.json` takes the activation over
    (`reconcile`).
  * `RollbackRelease` (manual): back to `previous`, refused when `previous` is `Bad`, damaged, or cannot open the
    database; restores a snapshot only during the probation of the release being left. `ListReleases` answers
    `ReleaseInfo` (status, signed_by, `subzero_differs`). Timings are `ReleaseTuning` (tests shorten them).
  * `MLC_BIN_DIR` is resolved at every daemon start (`releases/current/bin` in installed mode, else next to
    `subzero`). `DaemonInfo::stale` / `SzEvent::DaemonStale`: the running daemon's binary is newer than the process
    or `current` moved. `DaemonRunner::pause` keeps mlcd down for a database restore.
  * `mlc subzero install` run from a release directory writes the stable `releases/current/bin/subzero` into the
    LaunchAgent. `subzero` itself is **not** replaced by an update (`subzero_differs` says when it should be).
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
* **Modules:** `proc::{darwin, linux, common, table}`, `budget`, `estimate`, `enforce`, `daemons`, `launchd`, `systemd`,
  `tools`, `ui`, `supervisor`, `server`, `schedules`, `releases`. The library depends on `mlc-protocol` and `mlc-release`
  (without `fetch`).

### mlc-protocol / mlc-llm — provider, effort and tuning contracts (docs/specs/providers.md)
Additive modules of `mlc-protocol`: `providers` (the catalog: `ProviderEntry`, `DirectApi`, `ApiStyle`, `AuthStyle`,
`ReasoningDialect`, `catalog()`, `find`), `keys` (`KeySlot`, `DetectedKey`, `ProviderKeys`, `ProviderState`, `Reach`,
`KeyCheck`, `CatalogStatus`, `mask_hint`), `reasoning` (`ReasoningCaps` with `choices()` and `resolve()`, `ModelCaps`,
`FastCaps`, `ModelPrice`), `tuning` (`GuardrailPreset`, `Speed`, `AgentTuning`, `CompactionPolicy`, `StoredSummary`,
`SpawnLimits`, `SpawnChild`, `ChildInfo`, `EffectiveTuning`, `AgentStats`, `AgentMeta`, the `settings` key names) and
`web` (`SearchQuery`, `FetchRequest`, ...). `ProviderId` gains `OpenRouter` and `Hosted(slug)`; `ModelInfo` gains
`caps`; `AgentSpec` gains `tuning` and `AgentInfo` gains `meta`. Requests `ListProviders`, `SetKey`, `RemoveKey`,
`UseKey`, `TestKey`, `SetProviderConfig`, `ImportDetectedKeys`, `RefreshCatalog`, `FireAgent`, `RehireAgent`,
`SummarizeAgent`; events `ProviderChanged`, `CatalogChanged`. `mlc-llm`: `ChatExtras` (speed, key slot, routing pin,
cache markers) on `ChatRequest`.

### mlc-protocol / mlc-llm / mlc-client — capabilities, usage and media input (docs/specs/capabilities.md, usage.md)
All additive; no `API_LEVEL` bump. Caps strings `capabilities.v1` and `usage.v1` (in `DAEMON`, `UI_WANTS`,
`CLI_WANTS`).
* `capability`: `Capability` (11, `ALL` is the display order; slugs `image_in` … `browser`), `CapGroup`,
  `FactSource` (Backend > ProviderApi > Override > Catalog > Heuristic), `NativeFact(s)` (`ModelCaps.native`),
  `model_facts`, `HarnessServices` / `HelperModel` / `HelperChoice`, `carries` (what each route's encoder sends),
  `resolve` (pure, 11 rules) → `ResolvedCapabilities` (`Native | Malachite{tool, via} | Unavailable{fix}`,
  `suppressed_tools`, `prompt_line` of at most 200 characters), the `fixes` texts. Unknown slugs and kinds are
  skipped when decoding. Requests `HarnessServices`, `ResolveCapabilities { provider, model, agent }`;
  `EffectiveTuning.capabilities`; settings `capabilities.{vision_helper,audio_helper,file_text}`.
* `media`: per-request input limits (image edge 1568 and 1.15 MP, 3.75 MB per image, 8 items and 12 MiB per
  request, 100 PDF pages, 420 s of audio, 30,000 characters of PDF text inline; `HARD_MAX_BYTES` 200 MiB),
  `input_kind` (SVG is text), `image_dims`, `estimate_input_tokens`.
* `usage`: `UsageMeter` (`Metered` tokens and micro-dollars | `Windows` | `Unknown` turns in 5 h), `UsageWindow`,
  `LimitStatus`, `UsageReport`, `AgentSpend` and `UsageHold` on `AgentMeta` (`spend`, `hold`), `HoldReason`,
  `SpendCaps` / `CapScope`, `UsageStatus`, `format_usd` / `parse_usd`, the timing constants (hold after 120 s,
  resume 60 s after a provider's reset, 2 s stagger, 30 s clock, 3 re-holds, 64 parked). Requests `UsageStatus`, `RefreshUsage`,
  `ResumeHold`, `CancelHold`, `SetSpendCap`, `SetPauseOnWarning`; `Event::UsageChanged` (only to clients that name
  `usage.v1`); settings `usage.{caps,pause_on_warning,pause_at_pct,hold.<provider>.<account>}`.
* `mlc-llm`: `Content::Media(MediaInput { mime, name, data: MediaData, tokens })` (user turns; base64 on the wire,
  `Debug` shows only the size; 1,600 tokens when unknown), `Turn::user_with_media`, `ChatEvent::Meter` and
  `AgentEvent::Meter(UsageMeter)` (not content), `AgentSession::send_with_media` (default: `send`),
  `AgentSessionConfig.extra_read_dirs`. The mock echoes media as `[media: <mime> <name>]`.
* `mlc-client`: `harness_services()`, `resolve_capabilities()`, `provides_usage()`, `usage_status`,
  `refresh_usage`, `resume_hold`, `cancel_hold`, `set_spend_cap`, `set_pause_on_warning`, `USAGE_TOO_OLD`.

### mlc-protocol — disk space (`storage.rs`)
Additive, capability `storage.v1`. `Request::Storage{refresh}` answers `StorageStatus` at once with what is known (disk,
sizes by `StorageKind` and by project, recommendations with one `AdviceAction` each, the setting, the last cleaning) and
starts a look; `Event::StorageChanged` carries the same, at most every 500 ms, only to clients whose Hello names the
capability (the app does, in `UI_WANTS`). `KindSize::counting` is true while the first look
runs. `StorageDetail{kind, category}` → `StorageShare`s (agent, project or Malachite, with the largest `StorageItem`s
and their paths). `PlanCleaning{what, agents}` → `CleanPlan`; `CleanStorage{plan, items}` → `CleanReport`. `AutoClean`
and `storage::settings`.

### mlc-protocol — settings
`Event::SettingChanged{key}` (capability `setting-changed.v1`, sent only to clients whose Hello names it) says that somebody
wrote a setting, in the app, the terminal or another window. It does not say the value, and an API key is never one.
`AppStore` asks again for what it keeps (what Malachite provides, the helpers, Pragma) and emits
`StoreEvent::SettingChanged` for a page that shows others.

### mlc-protocol — what else is in it
`workflow` (the plan, the record and the pure rules of the workflow engine) and `pragma` (its settings), `timeline` (running
turns), `merge` (waiting merges and picks), `skills`, `decision` (cards), `files_sent`, `buildstore` and `languages`. Agents
get the names of the daemon's abilities as `caps` strings; `build::caps` has the full list with what each one means.

### mlc-when / mlc-protocol — autonomy contracts (docs/specs/autonomy.md)
`mlc-when` (leaf crate): `When { Every(Span), Calendar{cron}, Once{at_ms} }`, `parse(text, &Zoned)` (its own parser
for the spec's forms, then hron for repeating times and interim for one-time ones; refuses `in <zone>`, "every 0",
past times and gibberish with one sentence), `to_cron`, `describe` / `describe_cron` (English, 12-hour times, never
cron), `relative`, `parse_duration`. Additive modules of `mlc-protocol`: `when` (re-export plus local-zone helpers
`parse_at`, `describe_cron_local`, `next_line`, `relative_local`), `cron::CronExpr::next_fire_with` (the DST-safe
next fire, moved from sub-zero), `watch` (`Watch`, `WatchOn`, `WatchDo`, `WatchKind`, `WatchState`, `WatchTie`,
`AgentEvent`, storm limits, `watch::text::*` templates), `locks` (`DEFAULT_LOCKS`, `deny_line`, `for_claude_code`,
`Block`, `LockRow`, `PolicyView`), `decision` additions (`Recommended`, `IfNoAnswer`, `PromptRef`, `deadline_ms`,
`recommended`, `decided_by_timeout`, `timeout_text`), `schedule` (`when_text`, `once_at_ms`, `describe`,
`next_line`). Requests `WatchAdd|List|Remove|Pause|Resume`, `GoalSet|Clear`, `NudgeSet|Off`, `GetPolicy`,
`SetBlocks`, `ListApprovals`, `AddApproval`, `RevokeApproval`, `WaitForMe`; events `WatchChanged`, `WatchRemoved`,
`WatchFired`. Slash `/goal`, `/goals`, `/nudge`, `/nudges`. Caps `watch.v1`, `policy.edit.v1`,
`approvals.timeout.v1` (mlcd) and `schedule.once.v1` (sub-zero). Agent tools: `goal_done` (only while the agent has
a goal), `submit_plan{if_no_answer}`; the coordinator's goal/nudge/watch tools. UI: goal and nudge chips in the agent
header, nudge rows, deadline chips with Wait for me on cards and in the inbox, the status bar's "next decides in",
Settings → Permissions, the inspector's Autonomy block.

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
* Channel looks (DECISION 182): `appearance` lists the icons (`CHANNEL_ICONS`, 39 Phosphor names) and colors
  (`CHANNEL_COLORS`, 9 names) a text channel can take instead of `#`, and `check_icon` / `check_color` check and
  normalize one name. `Channel` has `icon` / `icon_color` (`None` = the default; absent on the wire from older
  daemons) and `Request::SetChannelIcon` is a patch of the two (`Option<Option<String>>` like `AgentPatch`: left out
  keeps, `null` resets). The catalogs may only grow: a name this build doesn't know is drawn as the default, and
  stays stored when only the other part is changed.
* Build identity and updates (docs/specs/updates.md §3, §8; DECISIONS 185, 186): `build` (`BuildInfo`, `caps`,
  `compat`, `embed_build_info!`, `read_embedded`; `API_LEVEL` and `MIN_PEER_API` are 1; the commit and channel come
  from `MLC_GIT_COMMIT` / `MLC_CHANNEL` at compile time, else `dev`) and `update` (`UpdateStatus`, `UpdatePhase`,
  `UpdateOutcome`, `ReleaseSummary`, `UpdateSettings`, `ApplyWhen`). `Hello` carries a `BuildInfo` each way. Requests
  `UpdateStatus | UpdateCheck | UpdateDownload | UpdateApply | UpdateRollback | UpdateCancel`, `Quiesce | Resume`;
  responses `Update`, `Quiesced`; event `UpdateChanged`. Sub-zero: `ActivateRelease`, `RollbackRelease`,
  `ListReleases`, `RestartUi`; `ReleaseInfo`, `ReleaseStatus` (`Staged | Active | Good | Bad`); events
  `ReleaseChanged`, `ReleaseRolledBack`, `DaemonStale`, `UiFellBack`; `DaemonInfo::stale`, `UiBuild::{origin,
  built_against, release, behind_release}`. All additive.
* GUI port (DECISION 105): `manage` (`AgentPatch` — a `null` effort means the provider default, a missing one
  "unchanged" — and `ForkResult`) and `files` (`FileEntry`, `FileContents`, `normalize_rel_path`,
  `contents_from_bytes`, `MAX_READ_FILE_TEXT` 1 MiB, `MAX_READ_FILE_LIMIT` 8 MiB). Requests `RenameThread`,
  `DeleteThread`, `DeleteMessage`, `ClearRoom`, `UpdateAgent`, `RemoveAgent`, `ForkRoom`, `ListFiles`, `ReadFile`,
  `Outline`; events `ThreadDeleted`, `MessageDeleted`, `RoomCleared`.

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
    sandbox tmp dir. The working copy, branch, session and history stay, what it built comes to rest in the build store,
    and the agent is online-idle for the next message. (A workflow's agent: its target dir goes too.)
  * At most `agents.max_online` (default 8, and one more for each orchestrator that waits for its workflow) agents are online.
    Coming online turns off the least recently active
    *idle* agents (never a busy one, never `@chordinator`); if busy agents alone fill the cap, it is refused. Going
    offline (`/agent off`, eviction) stops the actor and does the same.
  * An idle Claude Code process is stopped after 10 minutes (`IDLE_RELEASE_MS`) and sub-zero is asked to end what
    it left (`AgentEnv::process_released` → `ReleaseOwner`); the agent stays online and resumes with `--resume`.
  * After an mlcd restart the agents that were online come back, most recently active first, up to the cap.
  * Builds nobody uses are packed (`mlc-daemon/src/builds.rs`, `docs/specs/build-store.md`): whatever may use a build
    calls `builds::enter` (a command) or `builds::reach` (a file; `reach_glob` for a pattern) first, and stops on its error.
  * Every exec, and the Claude Code process, gets `CARGO_TARGET_DIR=paths::target_dir(cat, agent)`, plus
    `RUSTC_WRAPPER=sccache` with a per-agent server when sccache is installed.
  * Orchestrators still prefer a separate agent per task over one ever-growing task.
* **Artifacts:**
  * Reasoning streams to the UI and is never kept: not persisted, not re-sent (encrypted items included), dropped
    at the end of the turn. (One exception in memory only: the Anthropic API backend holds the thinking blocks of a
    tool loop, because the API wants them back unchanged; nothing is persisted.)
  * Temp files are released when their consumer finishes; shared-cache entries no head or live working copy needs are released
    by GC. VCS GC collects the rest (`docs/VCS_GC_PLAN.md`).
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
  only reach `tracing` logs. Recovery is porcelain: `mlc vcs undo <project> [branch] [--change <id>]`, `mlc vcs deleted <project>`
  and `mlc vcs recover <project> <branch>` (`VcsUndo`, `DeletedBranches`, `RecoverBranch`). Chat is not a root: an
  old commit card whose change was released says "This change is no longer available." Diagnostics (`fsck`,
  dry-run reports) live in the developer-only `mlc-vcs-dev` binary.

### System category (agentized UI)
* mlcd creates the **"Malachite"** system category once. It has a `#ui` channel where you ask for widgets.
* KDL widgets live in that category's VCS. Its root is a daemon-owned dir, and `main` is materialized to
  `paths::ui_widgets_dir()` after every merge into `main`.
* Rust UI changes: an agent works on the Malachite source category, builds `malachite-ui`, runs the UI tests, then
  calls `stage_ui_build`. That puts a card in front of the human, and nothing goes live without a click. A release
  does not touch that build unless it no longer fits (it then falls back to the shipped UI and is kept as `Stale`);
  merging a new default into a custom Rust UI is not built.
* Shipped widgets are managed defaults (`mlc-daemon::defaults`): release assets under `assets/defaults` are the
  `upstream` branch and are merged into `main`; a conflict waits as a pending merge and the widgets keep running.

### mlc-sim and mlc-ui-sim — the Simulator widget (macOS only; docs/specs/simulator.md)
On any other system both crates are empty, have no dependencies and are not in the app's dependency graph.

`mlc-sim` is headless and depends on `mlc-protocol` only. `Session` runs a thread with its own tokio runtime: the UI sends
`Command`s and watches two channels, the `State` and the newest `Frame`. `simctl` lists, boots and shuts down devices. For
the watched device it starts one `idb_companion` on a private Unix socket (tagged for sub-zero, its own process group,
ended when the watch ends) and speaks gRPC to it with hand-written messages (`proto/idb.proto`, MIT): `describe`,
`video_stream` (MINICAP: one JPEG per changed picture) and `hid`. A finger that is down keeps one `hid` call open, so the
device sees it move. The companion here (1.7.8) refuses the text event, so text is typed as key strokes from a table for the
device's keyboard layout (`keys.rs`). `examples/drive.rs` drives a simulator of your own without the app.

`mlc-ui-sim` is the widget `simulator`. It owns one session, so a hidden widget (dropped by the dock) costs nothing and
devices stay booted. The wheel is a finger too (`geometry.rs`): down only after 12 points, lifted after it was still.

Until the daemon has a simulator service, `mlc-ui-sim` uses `mlc-sim` directly and agents do not see the widget.

### UI crates (GPUI, `gpui/` local checkout)
GPUI 0.3 API notes: the entry point is `gpui_platform::application().run(|cx: &mut App| …)`.
`cx.open_window(opts, |window, cx| cx.new(|cx| View::new(window, cx)))` returns a Task; call
`.detach_and_log_err(cx)`. Views implement `Render`. Read `gpui/crates/gpui/examples/`
(input.rs for text input, uniform_list.rs/list_example.rs for virtual lists,
data_table.rs, popover.rs, drag_drop.rs, tree.rs) and `gpui/docs/`; don't guess APIs.

Layers. A crate depends only on crates to its left, and the crates in one pair of braces never import each other:

```
{theme, scroll} ← kit ← {nav, chat, system, kdl} ← app
{theme, scroll} ← workspace (the dock) ← {nav, chat, system, kdl}
protocol, client ← state (entities, no views) ← {nav, chat, system, kdl}
```

* The crates reach data only through `AppStore` → `DataSource::call`, so every feature works on the mock and on mlcd, or is off.
  Things that exist only as a demo (plans, environments, dollar estimates, a simulated sign-in) show only when
  `store.source_name() == "mock"`.
* Scrolling, layout by size and text that can be selected have one way each. The rules are in `CLAUDE.md` ("Rules for UI code"),
  the reasons in `docs/GPUI-PITFALLS.md` and `docs/specs/scroll.md`.

The crates and what is in them:

* **mlc-ui-theme**: `Theme` Global, `cx.theme()`, `color_for(name)` (named agents, else a 10-swatch palette).
  Charcoal + mint dark palette, Geist / Geist Mono. The crate owns the fonts and brand assets (`assets/`: Geist
  400/500/600, Geist Mono, Phosphor, licenses, marks), embedded with `include_bytes!`; `init` loads them once per App
  (`assets::load_fonts`), and `assets::Assets` serves `mark.svg` and the brand files. Every render root sets
  `Theme::ui_font()` (UI font + Phosphor fallback; `mono_font()` likewise), or icons in plain text draw as tofu.
  `Theme::desktop_for(appearance, zoom, contrast)` (zoom −1..4; light and dark high contrast) replaces `set_appearance`
  for runtime changes. `keys::label(spec)` turns a gpui keystroke spec into the platform label
  ("secondary-shift-p" → "⌘⇧P", "Ctrl+Shift+P" elsewhere); `keys::SECONDARY`. `frost(priority, bottom)` is the
  shade behind popups; the scene-readback blur compiles only with the default-off `frost-blur` feature, and
  `ReduceEffects` turns it off. `icons` holds the Phosphor code points (`icons::FONT = "Phosphor"`, plus the
  attachment icons) and the channel icons (`CHANNEL_ICONS`: name → glyph, `channel_icon(name)` falls back to `#`).
  `Theme::channel_palette()` / `channel_color(name)` give the nine icon colors for the active appearance (soft
  accents on dark, darker shades on light; a test keeps each at 3:1 against every surface and overlay). `Control` /
  `ControlMenu` / `control_menu` let the kit raise editor, tab and code menus.
  `dialog_bounds` sizes the 640×512 dialogs.
* **Providers and agent tuning in the UI** (docs/specs/providers.md §12, §13): `mlc-ui-theme` vendors 56 provider logos
  (`assets/providers/`, `provider_logos.rs`, generated by `script/fetch-provider-logos.py`, served through `Assets`);
  `mlc-ui-kit::provider_mark` draws every provider mark (Phosphor glyph, then vendored SVG, then monogram; xAI is the
  `x-logo`) and `Slider` is the new control behind the compaction setting; `mlc-ui-state` has `providers.rs`
  (`ProvidersState`, the key, catalog, fire, rehire and summarize actions, all quiet: refusals come back as text for
  the control to show) and `agent_settings.rs` (global compaction settings), and the mock serves a believable catalog;
  `mlc-ui-app` has the Settings pages Providers (cmd-2, `app/providers.rs`: what is connected, and a dropdown for the
  others) and Context (cmd-5); `mlc-ui-chat` has the
  model picker driven by `ModelInfo::caps`, `/compact`, the summary notice and the inspector's Performance block;
  `mlc-ui-nav` has the shared model and tuning form of the spawn and edit dialogs, children under parents, the Fire
  dialog and the Fired filter.
* **Capabilities and usage in the UI** (docs/specs/capabilities.md §10, usage.md §5):
  * kit: `CapBadge` by slug (no protocol dependency; Native filled, Malachite an info-coloured outline, Unavailable
    dashed and struck through; word, tooltip and accessible sentence so the state never rests on colour) and
    `CapLegend`; Phosphor glyphs per capability, a puzzle piece for an unknown slug.
  * state: `capabilities.rs` (`AppStore::resolve_local` for picker rows, with `CapRoute` mirroring mlcd's route
    adjustments; `resolve_for_agent` / `resolve_model` ask mlcd; `AgentCapabilities.estimated` when the answer is the
    store's own; `capability_revision` bumps on provider, catalog and helper-setting changes) and `usage.rs`
    (`UsageState` from `UsageStatus` plus `UsageChanged`; holds and spend ride on `AgentInfo.meta`; the words for the
    status bar, hold bar, agent header and Settings; `next_usage_change` for countdowns; nothing is asked of an mlcd
    without `usage.v1`). The mock implements both (`mock/capabilities.rs`, `mock/usage.rs`). `Surface::Settings(page)`
    opens a Settings page by name.
  * chat: picker badges and capability filter chips (Vision, Files, …, Free); the inspector's Capabilities block
    (badges by group; open, one row per capability with a link to the page that closes a gap, and the line the agent
    is told); the composer's attach hint (who will open a file the model cannot); the hold bar in the busy line's
    place (Resume now / Cancel, or Raise cap… / Cancel with a small editor).
  * nav: the dialogs' Capabilities block (follows "May spawn agents" before saving), an agent card's badge line, and
    held agents shown as Waiting in the sidebar, the agents list and forum posts.
  * app: Settings → Models (cmd-4: helpers, PDF text, web search, every model's badges) and Settings → Usage (Limits;
    Cost & caps), the status bar's usage item.
* **Disk space** (Settings → Storage, cmd-8): `storage.rs` in the state crate (`AppStore::storage`, `refresh_storage`,
  `storage_shares`, `plan_cleaning`, `clean_storage`, `set_auto_clean`) asks only once a page asks, because asking makes
  mlcd count; then `StorageChanged` keeps it current, and an answer overtaken by an event is dropped. The page is
  `mlc-ui-app/src/app/settings/storage.rs`: the disk as one bar to scale, recommendations, one row per type or project,
  the space of builds (`mlc_ui_nav::BuildSpace`, only when the daemon has a build store), the cleaning by itself.
  `storage/lists.rs` takes the overview's place: who holds a row, or the list of a cleaning with
  its one yes; Back and Escape return to the row. `mlc_ui_kit::Stop` scrolls a control into view when Tab reaches it (GPUI
  does not). The mock (`mock/storage.rs`) derives every number from one list of folders, so they add up.
* **mlc-ui-scroll**: scroll arbitration, one wheel event moves one scroll container (docs/specs/scroll.md): `ScrollExt`
  (`div().scroll_y(id)`, `scroll_x`, `scroll_xy`, `scroll_axes`), `ScrollArea`, `guard_scroll` for `uniform_list` and
  `gpui::list`, `ScrollGuard`, `ScrollProbe`, `ScrollLatch`; `Edits` and `keep_top_row` keep what a reader sees in place when
  the rows of a list change. Depends only on gpui; re-exported by the kit, used directly by
  the dock. Never write `overflow_*_scroll` or a bare list. Test helpers `scene` and `lint` behind `test-support`. Why these
  bugs repeat, and a checklist: docs/GPUI-PITFALLS.md.
* **mlc-ui-kit**: `scroll` (re-export of `mlc-ui-scroll`); `layout` (`row`, `column`, `section`, and `responsive`, the one
  way to switch a layout by size, in the frame being drawn); `sweep` and `test_scene` (layout and scroll test helpers)
  behind `test-support`. `SegmentBar` (parts of a whole to scale, with the rest labelled in its end) and `region`
  (`size`, `count`: the number marks of this Mac's region, the Finder's units); `Theme::series()` has the nine chart
  colors, chosen to stay apart for color-blind eyes next to each other. `checker.rs`: `Backdrop` (Checker / Black / White) and
  the `Checkerboard` element put behind images so transparency shows (squares grow on huge areas, at most 12,000 per
  paint). Button (primary/ghost/subtle/danger), IconButton, Chip, Badge, Avatar (initials, colored by `color_for`),
  StatusDot, Kbd, Spinner, Label, SectionHeader, HighlightedLabel, TextInput (single-line, based on examples/input.rs;
  `field(label)`, context menu and Shift+F10 through `ControlMenu`), TextArea composer (multi-line, Enter submits,
  Shift-Enter adds a newline), Collapsible (`embedded`), Tabs bar, Field / Checkbox / Switch / ListRow, `Select` (keyboard
  navigation and type-ahead), Modal (overlay + card) and Menu, Tooltip (`ui_font` root), Divider, and a small fuzzy filter
  helper. Icons are Phosphor glyphs: `mlc_ui_kit::icons` re-exports `mlc_ui_theme::icons`. Modal is the fixed 640×512
  dialog (clamped, compact under 560 px high or 480 px wide, Tab trapped, secondary+Enter confirms; `icon`, `destructive`,
  `error`). `panel::{body, context, search}` and `panel::INSET` / `GAP` are the shared tool-pane helpers; `ListScrollbar`
  decorates a `uniform_list`. Scroll rails and Select notify their own view, never `window.refresh()`. Components carry
  a11y roles, labels and focus rings. `CopyButton` (copies a fixed text exactly, check mark for 1.5 s) is used by
  `CodeBlock` and the chat's message rows. `highlight` is a small lexical highlighter (comments, strings, numbers,
  keywords, constants, types, attributes; diff / markdown / XML line rules) with theme colors, linear in its input
  (unclosed constructs included); `fence_language` maps fence labels and paths to languages (`src/main.rs` → rs).
  `CodeBlock` has a 36 px header (icon, file name / dir, +N/−N), `embedded()`, a line-number gutter, a diff gutter,
  `nowrap`, and a right-click `Control::Code(copy text, diff)` menu; `CodeBlock::syntax(lang)` highlights while rendering,
  `CodeBlock::spans(..)` takes spans computed ahead, and in line-number mode each row draws its clip of those spans (diff
  mode is colored by line kind, not highlighted). `MarkdownDoc::parse` highlights fenced blocks once (`MarkdownDoc::code`,
  tabs expanded); the Markdown element draws those spans and never highlights while rendering. Fences of 4..=200 lines get
  line numbers, `diff` / `diff:path` fences render as diffs, and copy and the code menu copy the code as written. `select`
  is the one way text to read is selected and copied (GPUI has none). A `SelectText` draws a text; an `area` is what one
  selection runs across: it keeps what its last frame drew (rows, texts, their `TextLayout`), hears the mouse and paints
  between background and letters. The selection itself lives per window and is anchored to content (row key, which text of
  the row, byte), never to pixels, so rows may leave the screen, move or grow under it. Around a list, each row is a
  `unit` and `Rows` answers for the rows that are not on screen; those whose texts are only known by building them are
  asked for their layout (not measured, not drawn) in the next frame, and the copy is written then. A move notifies the
  one view that shows the area, and only when the end lands on another character. `auto_area` is an area only where none
  is around: a `CodeBlock` or `Markdown` is selectable anywhere. The chat, diffs, the file preview and the terminal are
  areas of rows. `ground` is room that belongs to texts (a gutter, between paragraphs), `solid` a control over text,
  `scroller` an inner scroll container that follows a drag. Text to read outside of these: `select::words(id, text)` or
  `Label::selectable(id)`, not a bare string. cmd-C and cmd-A mean the text if the owner was there last, else the input
  with the focus (`select::leave`). Tests point at words with `select::probe`.
* **mlc-ui-workspace**: the `Widget` trait (`kind`, `title`, `controls`, `save_state`, `toolbar`). `WidgetRegistry` Global maps a
  kind to a factory `(serde_json::Value, &mut Window, &mut App) -> AnyWidget`, a tab glyph (`set_icon`) and
  `KindTraits` (`min_size`, `tool`, `frameless`, `hidden_from_launcher`, `keywords`; `register_with` /
  `set_traits`), so the dock names no kinds; undeclared kinds get 200×160 and the layout glyph. `Dock` entity:
  a layout tree `Split{axis, children, sizes}` | `Tabs{widgets, active}` and `LayoutSnapshot` (serde) save/load.
  Only each pane's active tab is a live widget; hidden tabs are a `Tab` (`TabId`, kind, saved state, title, icon)
  rebuilt through the registry when shown, every structural change ends in `commit`, and shown widgets render via
  `AnyView::cached`. It draws card panes (none for frameless kinds), hover dividers, a tab
  strip with insertion markers that becomes a heading for one tab and a "Switch view" popup when compact, the
  active widget's `Widget::controls` in the same row (its context beside the title, at most two buttons, and the one menu
  behind "⋯"; docs/specs/widgets.md §1.1), a `Widget::toolbar` for the few that draw their own, "No views open" panes, and
  edge drop overlays. The strip has no split or close-pane buttons; the actions and bindings stay. Keyboard:
  Left/Right/Home/End, Delete, Enter; middle-click closes; a secondary click (ctrl-click on macOS) or Shift+F10 shows the
  tab and opens the same menu as "⋯" (`dock/pane_menu.rs`). Drag: `WidgetDrag::Tab` moves tabs within the
  strip, between panes or onto an edge; `WidgetDrag::View { snapshot, title, row }` lets other widgets drag a
  destination in (a matching tab is focused or moved, else one is opened; `matches_target`). Sizing: per-kind
  minimums (plus `min_pane_size`, growing with text size) count inactive tabs and dividers, dividers stop at them,
  a split that would not fit opens as a tab, and a window smaller than the tree's minimum scrolls. The dock is
  then the outermost scroll container of every widget, so one wheel event moves what is under the pointer first
  (docs/specs/scroll.md). Dividers let the wheel through; the dock's popups are modal over the window they dim. The header
  (`dock/header.rs`) has a fullscreen button and buttons a person can hide and reorder (`PaneHeaderPrefs`, setting
  `ui.pane_header`, docs/specs/widgets.md §3.4.1.1). The view
  launcher (`actions::OpenWidgetPicker`, Cmd+T; Ctrl+T elsewhere, where Ctrl+W also closes) lists the launcher
  kinds, drills into their tabs (dormant ones too) and the app's `WidgetTargets` ("Follow selection" for unpinned
  tabs), then the app's `LauncherCommands` (label, icon, keywords, action dispatched from the restored focus).
  Labels come from the live bindings. Widgets never reference each other.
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
  * Lookups use slot indexes with a verifying fallback; `RoomCleared` / `MessageDeleted` / `ThreadDeleted` have real
    reducers, a removed agent keeps its name (`former_author`), and a batch that drops the selected room emits
    `SelectionChanged(None)`.
  * Management: `rename` / `remove` by `Surface`, `rename_thread`, `delete_thread`, `delete_message`, `clear_room`,
    `update_agent` / `configure_agent`, `remove_agent`, `fork_room`, `set_channel_icon` (`can_set_channel_icon`: a
    text channel and a source that implements it; it came after the ten, so an mlcd that has those can still refuse
    it, which turns only that action off), and quiet `list_files` / `read_file` / `outline`
    (errors go to the caller, not the toast). `can(ManageAction)` starts true; on every (re)connect the store sends one
    probe (`ListFiles` of the nil project id), and only mlcd's own "older than the client" decode error turns every
    action off (all eleven: `SetChannelIcon` came after the first ten, which came together); later "not available yet" /
    "unsupported request" answers disable one action until the next connection. Menus gate on `can_rename`, `can_remove`,
    `can_replicate`, `can_clone_project`.
  * Copies (`replicate.rs`): `replicate(&Surface, history)` for a channel, post, agent, message or forum, and
    `clone_project(id, root, history)`, composed from `Create*` / `SpawnAgent` (structure only) or `ForkRoom` per room
    (with history); the Chordinator is never copied.
  * Delivery queue (`queue.rs`): `QueueMode` Serial / Parallel / Route / ByAgent jobs per conversation,
    session-only (`enqueue`, `pause_queue`, `move_job`, `remove_job`, `take_job`, `queue`, `active_queues`,
    `latest_delivery`), sent with `post_message` and followed through events; `queue_revision()` /
    `StoreEvent::QueueChanged` signal changes.
  * Image feed (`media_feed.rs`, DECISIONS 274): a hook at the top of `StoreState::apply` indexes image attachments of
    every room of a project, loaded or not, newest first, 500 per project; a relayed copy shares the attachment id
    and is one `MediaItem`; the caption is a `Prompt: ` line, else the message text (500 characters).
    `AppStore::load_media(category)` backfills up to 3 history pages of the 48 most recent rooms. `media_owner` picks
    the agent of the room it was relayed into, else the image child's parent, else the room's agent. `send_verdict`:
    a reject goes at once (`QueueMode::ByAgent`, the image attached, the note); approvals wait for the next reject or
    `send_approvals`. Verdicts are session-only.
  * `UiPrefs` in `StoreState::prefs` (preferred provider `ui.spawn.default_provider`, favourite models
    `ui.models.favorites`, model accounts, per-agent accounts, fast flags), changed only through setters.
  * `Surface` + `show_menu(target, position)`: nav, chat and the kit raise context menus through the app's
    `ContextMenu` global (no-op without it).
  * Mock: `MockSeed::Demo` (`MockSource::new()`, the tests' seed), `Showcase` (`MockSource::showcase()`,
    `malachite --mock`: 226 projects, the symbol catalog, extra models; only `agents.max_online` agents online), and
    `Empty` (`MockSource::empty()`). Workers are lazy, one thread per busy agent. `mock/manage.rs`
    answers the management requests like mlcd; `mock/files.rs` serves a fixture tree per project with its commits
    replayed, under mlcd's `ListFiles` / `ReadFile` / `Outline` / `Grep` rules.
* **mlc-ui-nav**: `SidebarWidget` (kind `sidebar`, label "Projects", frameless): collapsible project headers with a
  + menu, `#` channels (or the icon and color a person gave them), forums with nested posts and relative times, agent presence
  dots plus state, and an attention highlight for pending approvals. Search, filters (All / Pinned / Live / Attention /
  Unread), sort (manual / name / newest), pins and drag reorder are saved with the widget. None of the lists has a bar of its
  own: search, filters and sort are in the pane header (`Widget::controls`), and the search field is over the list only while
  somebody searches. A new sidebar collapses every
  project but the first once; new posts lead a manually ordered forum, and unread or waiting posts never hide behind "Show
  N more". No account row: sign-in lives in Settings, the connection in the status bar. `ForumWidget` (post cards, search,
  views All / Unread / Review / Unassigned, sort active / newest / title, "New post"), `AgentsWidget` (scope, search,
  filter, sort, list / grid / cards; a row says name, room and state, a click opens the room, at most two buttons come with
  the pointer or the keyboard cursor and the rest is in its context menu; "Details" on its left opens an inspector with
  model, account, permission mode and tokens; pending requests are always shown)
  and `CommandPalette` (⌘K overlay, or docked as kind `palette`): fuzzy jump to rooms and agents, create commands and
  panels, with scopes `#` rooms, `@` agents, `>` commands, `!` needs you. Panel commands are offered only for registered
  kinds or the app's `ExternalPanels` (opening one emits `OpenPanel`), and show the live binding of the app's
  `PanelShortcuts` action. Dialogs (new project, channel/forum, post, spawn agent with the preferred provider, rename,
  change icon, confirms) are opened with `open_dialog` and drawn by `NavOverlay`; rename and remove go through
  `AppStore::rename` / `remove` / `clear_room`, show the source's error in place, and explain up front when `can_rename` /
  `can_remove` is false. The "Change icon…" dialog (`DialogRequest::ChannelIcon`, `icon_dialog.rs`) has a large preview,
  the icon grid (the default `#` first, then the catalog, ten to a row) and a row of swatches ("no color" first). Each is
  a radio group with one Tab stop, the chosen cell: arrows, Home and End move the choice and the focus. Save sends
  `set_channel_icon` with only the parts changed since the dialog opened (a change made elsewhere to the other part, or an
  icon this build can't draw, is left alone); nothing changed sends nothing. An older mlcd's refusal is shown as "the
  running mlcd does not support it". The icon and color show in the sidebar row, the palette row (its leading `#` is
  dropped from the name whatever the icon), the titlebar breadcrumb and the composer's `#` suggestions; a chosen color
  replaces the selected row's accent, while "needs approval" still turns the icon to the warning color. Right-click and
  Shift+F10 / the Menu key raise `show_menu` (keyboard menus open under the selected row). Widgets re-render on
  `meta_revision` only and keep their view state across rebuilds. macOS keys: ⌘F find, ⌥1–4 / ⌥S view keys, ctrl-click is
  a right click.
* **mlc-ui-chat**: `ChatWidget` (kind `chat`): no header; a centered prose column (`prose_measure`) with a
  virtualized transcript (author, time, markdown text, collapsible reasoning, compact tool frames, "Context
  injected · N tokens", commit rows, permission cards with Allow once / Allow always / Deny, a red "This turn failed"
  status, and a streaming indicator; human prompts are right-aligned bubbles with the pencil (`chat/composer/edit.rs`: it edits the last message, and copies the text of an earlier one into the draft), "Copy message" and, under them, whom they reached (`chat/notify.rs`))
  and a "Jump to latest" pill derived after layout. Its `Widget::toolbar` in the tab strip shows the topic
  (tooltip "{topic} · {agent} on branch {branch}"), the agent's status and the Chat / Trajectory toggle, and
  re-renders only when its key changes. Trajectory = the activity view: filter chips (All / Tools / Commits /
  Review), folding turns with totals; a transcript turn can be inspected there. Empty states teach the first
  project when connected; a pinned room unpins when it is deleted, and a restored pin to a missing room says
  "This conversation was deleted". `DiffWidget` (`diff`: commit history with search, file summary,
  folding, colored diff highlighted per row lazily by extension) and `SymbolSearchWidget` (`symbols`: empty query
  sends nothing, up to 1024 hits, a pinned file lists its `Outline`) share `inspector.rs`. The app has no merging
  (408): where one waits, and for a branch in the changes view, there is one line with `mlc merge <branch>` to copy.
  The composer (`chat/composer.rs`, C4): `/` suggestions and commands with inline answers (a busy `/agent off`
  asks, then sends `confirm_busy`), the `@` list (up/down, enter/tab, escape), "Bring online" / unknown-name
  notices after posting, and attachments from the + button (file picker), drag-and-drop and paste (images, file
  references) shown as chips and sent with the next message. Keys are captured on the composer box before the
  text area sees them. Pastes over 8 MiB go to mlcd as a file under their own name in a staging folder of their
  own (removed after the answer). Showing another room drops the suggestion state, the command answer and the
  notices (late answers about the old room are ignored); chips stay only within their project.
  It also has: `#` room references and `/` saved prompts, next steps and templates as suggestions; unsent
  text kept per room and saved with the widget (`"drafts"`, `"draft_room"`); the prompt library (⌘/, settings
  `ui.saved_prompts` / `ui.show_next_steps`, never written before read); the model picker (⌘⇧M, favourites
  with ⌘1–⌘9, accounts, effort; changes go through `UpdateAgent`); and the delivery panel (⌘⇧D: routes Serial
  "One by one" / Parallel / Route / By agent, recipients, pause, reorder, "Return to editor", recent replies).
  The store's queue is used only when the route is not Serial or the room's queue is paused or holds jobs; slash
  commands, messages naming an agent and plain messages to a busy agent post at once. Routes are saved per
  room (`"routes"`); finished agents are not targets. Ready image chips show thumbnails decoded locally
  and released with `cx.drop_image`. Shortcuts use Ctrl off macOS and never fire while an IME composes.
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
  (`prompt_for_new_path`, Downloads first) and copies the stored file there. A transparent image gets the kit's
  checkerboard behind its preview and in the lightbox and a "Transparent · N%" / "Opaque" badge (`Alpha::label`);
  two or more consecutive images of one message are one `PartRow::ImageGrid` (wrapped 168 px cells with View, Save
  and Copy).
  `GalleryWidget` (kind `gallery`, `gallery/`, project-scoped, DECISIONS 274): a live grid of the project's images
  from the ui-state feed, newest first, tab "Gallery · N new", filters by verdict and agent (and an owner filter for
  "Show images" on an agent) in the menu of its header; thumbnails decoded in the background, 384 px, 48 MB budget; a viewer with fit / 100 %,
  checkerboard / black / white backdrop (`B`), the badge, the prompt caption, arrows, `A` approve and `R` reject with
  a note, "Send N approvals", "Open in <room>". Saved state `{category, backdrop, status}`.
  Layout and scrolling: the chat, the inspectors and the gallery build their page in a container query (`responsive`), so the
  first frame after a resize is right, and `chat/budget.rs` hands out the height of a short pane. Every `gpui::list` is made
  with `scroll_list` (`scroll_list.rs`), and a popup over a dimmed area occludes it (`composer.rs`, `popover`). The
  `scroll_tests` modules mount the widgets in the real dock through `test_stage.rs`.
* **mlc-ui-kdl**: live KDL widgets (kind `kdl:<stem>`) from `paths::ui_widgets_dir()`.
  * Nodes: `widget` (the root), `col`, `row`, `text`, `badge`, `dot`, `button`, `list`, `if` with `else`, `divider`, `spacer`.
  * `bind="path"` reads from an AppStore snapshot (`rooms`, `agents`, `procs`, `budget`, `selection`, …).
  * `on-click="action arg…"` uses a fixed set of actions: `select_room <room>`, `send_message <text>`, `stop_agent <id>`,
    `open_widget <kind>`, `sz_kill <pid>`, `sz_extend <pid> <time>`, `sz_ack <pid>`.
  * The widget scrolls as a whole. A `col` or `row` with `scroll=#true` inside it needs a `height` (px), or `scroll=#false`
    on the `widget` node and `grow=#true` on the box; without one it gets only the room the rest leaves. The wheel moves the
    box until it is at its end, then the widget. All properties: `crates/mlc-ui-kdl/src/lib.rs`.
  * A parse error keeps the last good version and shows the error inline.
  * The root `widget` node's `icon=` (the tab glyph) is a unicode glyph, or a Phosphor code point.
* **mlc-ui-system**: `ProcessesWidget` (`processes`), `DaemonsWidget` (`daemons`), and the "Apply new UI" overlay card. The
  counts are in the pane header, "Refresh" and closing all groups in its menu; a row shows its kill button under the pointer.
  Both kinds declare glyphs and traits (tools, 320×280 / 300×240). The processes table drops
  lifetime, then state, memory and CPU when the pane is narrow (row tooltips keep every field), and its meter when it is low. The overlay card
  sits 12 px above the status bar (`status_bar_height`), with no frost behind it.
* **Updates in the GUI** (docs/specs/updates.md §9). `mlc-ui-state`: `compat.rs` (the daemon's `BuildInfo` from
  `Hello`, `compat_banner` → `Banner`, capability gating from `caps`; only a daemon that sent no `BuildInfo` is
  probed) and `updates.rs` (`StoreState::update`, the releases and notices sub-zero reports, `update_*` actions,
  `can_update`, `daemon_is_stale`); the mock has a fake update service (`mock/updates.rs`). `mlc-ui-app`:
  `app/compat_banner.rs` (a row under the titlebar), `app/updates.rs` (status-bar chip and Settings → Updates,
  cmd-9), `app/about.rs` (Settings → About: what runs, "Copy details" for a bug report, the data folder, credits), `AppStore::restart_daemon` and `restart_ui`.
* **mlc-ui-app** (`malachite` launcher, `malachite-ui` GUI): `malachite-ui --mock` (or `MLC_UI_MOCK=1`) runs on the
  showcase seed, `--mock --empty` on no projects (`mlc_ui_app::mock_source(empty)`); `malachite --mock` runs the
  GUI in-process without sub-zero. `init` wires theme, kit, workspace, `AppStore`, nav, chat, system, the app kinds,
  the menu and launcher globals, KDL, actions, bindings and menus. The Gallery: `gallery` is in `PROJECT_KINDS`, the
  palette has "Review generated images", project and agent menus have "Show images"
  (`MalachiteRoot::show_images`), and a project's first new image offers "Open Gallery" once in the titlebar when
  no gallery shows that project. SIGTERM and SIGHUP quit like Quit
  (`quit_on_termination_signals`: the layout is saved and terminal sessions end; a second signal kills).
  * Window: 1440×900, minimum 1050×630, blurred background (opaque with contrast or reduce transparency), native
    traffic lights over a transparent titlebar. `TitleBar` is its own cached entity (brand, breadcrumb, Search pill,
    Create, Settings); the app owns the titlebar drag. The root sets `ui_font()` and paints
    `Theme::frame` behind the cached dock.
  * Actions (Cmd on macOS, Ctrl elsewhere): ⌘K palette, ⌘N new agent, ⌘⇧N new project (nav), ⌘T view launcher,
    ⌘⇧T / ctrl-` terminal, ⌘⇧E files, ⌘⇧A approvals, ⌘⇧O delivery queue (Ctrl+Shift+Q elsewhere), ⌘⇧P create menu,
    ⌘, settings, ⌘= / ⌘- / ⌘0 zoom, ⌘[ / ⌘] back / forward between rooms, ⌘Q; plus `ShowProcesses`, `ShowDaemons`,
    `ResetLayout`. Menu bar: Malachite / File / Edit / View / Go. View actions act only while nothing modal is open,
    and nav's shortcuts never open under Settings or the clone dialog. Tab / Shift+Tab and Shift+F10 / the Menu key
    are root fallbacks, not bindings. Launcher commands: Terminal, Commands.
  * Context menus (`app/chrome.rs`): one popup for every `Surface`, acting through `AppStore` and nav dialogs and
    offering a row only when the source can do it (a text channel's "Change icon…" among them; the breadcrumb in the
    titlebar draws the open channel's own icon and color); `DockEvent::TabMenu` gives Duplicate, Open beside, Close, Close
    group; `ControlMenu` handles editor, tab and code menus; keyboard menus open at the focus.
    "Clone project…" / "Fork project with history…" ask for a folder.
  * Appearance (`ui.appearance`: zoom, contrast, reduce transparency) is applied with `Theme::desktop_for`,
    `ReduceEffects` and the window background. Settings (Usage, Providers, Models, Context, Permissions,
    MCP servers, Appearance, Storage, Updates, About; ⌘1–⌘9 without ⌘3, and MCP servers and About have no digit;
    `Page::named` opens one by slug, name or a name it had before; in a dialog narrower than about 1,520 px the tabs not shown keep only their
    icon) is the only sign-in surface (OpenAI in the browser, API keys for providers without one, Claude Code external)
    and follows 106. The account book (`app::accounts`) feeds `prefs.model_accounts`.
  * Status bar: connection, usage of the active chat (with `usage.v1`: a hold, else the binding window with a small
    bar, dollars, or the turn estimate; every meter in the tooltip; a click opens Settings → Usage; otherwise
    tokens), queue count, pending approvals (opens the oldest), agents online, sub-zero processes, the terminal
    button, and a telemetry entity (memory, disk, process tree, clock; sampled every 5 s on macOS) that never
    re-renders the root.
  * Terminal (`app/terminal`, kind `terminal`): a widget like any other, any number of them. Each has a session per project and
    follows the selected project or is pinned to one. On the mock it is a simulated shell. On mlcd it is a live shell per project on
    a pseudoconsole (`pty`, over `alacritty_terminal`), started when the project is shown; `screen` draws its grid as wide as the
    panel, `wire` turns keys and the mouse into what programs expect, `palette` has the colours, `live` ties them together. It is
    registered with sub-zero (Unbounded, one owner per shell; not on Windows). Closing the tab, "New session", removing the project
    and quitting close the pseudoconsole and release the owner; a hidden tab goes on (`keep_alive`). A missing or blocked folder is
    said, and no shell starts elsewhere. It is a person's terminal, so `mlc-policy` does not apply. On Windows our Bash reads
    `bashrc.sh`, which says in the window title where the shell is and whether it runs something (DECISIONS 460–463).
  * App kinds: `files` (explorer over `ListFiles` / `ReadFile` / `Outline` and a quiet `Grep`, `main` or a branch;
    "Open in terminal", copy contents up to 8 MiB), `terminal`, `skills` (an agent's shelf, drawn by `mlc_ui_kit::shelf`),
    `orchestration` (delegates only through the delivery queue), `approvals` and `outbox` (cross-project inboxes). None has a
    bar of its own: `Widget::controls` puts the project and the filter, at most two buttons and one menu in the pane header
    (`mlc-ui-workspace/src/controls.rs`), and a search field is in the body only while somebody searches. Default layout
    `Sidebar | Chat | Tabs[Agents, Diff, Symbols, Files, Orchestration]`, persisted under setting `ui.layout`; unknown
    kinds in a saved layout are dropped.
