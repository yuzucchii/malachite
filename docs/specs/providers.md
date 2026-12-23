# Providers, keys, effort, guardrails and cheaper context

Status: **implemented** (December 2026, branch `feat/providers`). This text was brought in line with the code after the
build: every place where the implementation differs from the first draft says so ("Implemented as", "Differs"), and §16
lists them together. It stays **normative**: where code and this text disagree, the text is the intent and the code is
fixed (or the text is changed deliberately, with the reason). Every test in the suite runs against local fake servers;
none calls a real provider. Read the whole document before touching code; CLAUDE.md and docs/ARCHITECTURE.md still
apply.

## 0. What this is

Malachite talks to many more models than before and gives the person running it control over how each agent runs:

* every provider OpenRouter lists (135) plus OpenRouter itself, with an API key per provider (several named keys
  per provider, one active, an agent can pin one) and web search (Brave Search, Firecrawl);
* effort levels and thinking on/off that depend on the model, and a fast mode;
* three guardrail presets (Basic, Moderate, High) chosen from the model, with a much smaller and faster context
  injection, and compaction that never loses the conversation;
* agents that spawn agents, and a way to fire an underperforming one.

## 1. Decisions (owner, December 2026)

1. **Gateway plus direct providers, no magic between them.** `ProviderId::OpenRouter` reaches every model OpenRouter
   lists with one key. `ProviderId::Hosted(slug)` reaches one provider's own API with that provider's key. A model
   picked under one provider stays on it: there is no automatic fallback from a direct provider to OpenRouter (model
   ids differ). Providers without a direct API Malachite knows are reached through OpenRouter only.
2. **Anthropic is allowed everywhere.** The `claude` CLI stays the default way to run Claude (subscription, effort
   low..max). Claude models are also available through OpenRouter and through a direct Anthropic API key
   (`hosted:anthropic`, Messages API). This replaces the older "Anthropic only through the CLI" rule of CLAUDE.md
   (DECISIONS 203). Never read, copy or reuse Claude subscription OAuth tokens; never pass
   `--dangerously-skip-permissions`.
3. **Several named keys per provider**, one active; an agent may pin a slot (`AgentTuning::key`).
4. **Keys from the shell.** `mlcd` is started by a LaunchAgent and does not see `~/.zshrc`. Malachite reads literal
   `export NAME="value"` lines from the user's shell files for a fixed list of names (§6.4). No shell is run. A daemon
   that does not use the real data directory (tests, sandboxes) does not read them at all (DECISIONS 202).
5. **Spawning is on for every agent, with limits**: depth 2, 6 live children per agent, 24 live spawned agents per
   project. Children inherit the parent's model and effort unless the parent picks others. All limits are settings
   (§8).
6. **Live proof** was planned with the owner's own keys, read by the product's own code (one OpenRouter call on a free
   model, a few Firecrawl calls). That is a manual check, not part of the code or the tests: the suite uses local
   fake servers only, so the wire shapes follow each provider's documentation and have not been confirmed against the
   real services by any test.
7. **Marks** (logos) per provider: a Phosphor logo glyph when Phosphor has one; else an SVG vendored from
   `https://artificialanalysis.ai/img/logos/<name>.svg` (56 are vendored); else a generic monogram badge. xAI uses
   Phosphor's `x-logo` (U+E4BC): never a lightning bolt.
8. **Page fetch fallback**: without a Firecrawl key `web_fetch` does a guarded plain HTTPS GET.
9. **Guardrail presets** by model intelligence: 27 and up (Artificial Analysis Intelligence Index) run Basic, small and
   medium models run Moderate, High is for agents that build harness features (the Malachite system category gets it by
   default). All presets keep version control and spawning. A model whose intelligence is unknown runs Moderate.
10. **Chat is never deleted by compaction**: only the model's view is summarized; the exact conversation stays in the
    store and on screen. The rolling summary is persisted.
11. **Firing**: an agent can be let go (a Fire button, `mlc agent fire`, `fire_child`); history and branch stay.

## 2. Provider ids

`mlc_protocol::ProviderId` gains `OpenRouter` and `Hosted(String)` (the catalog slug). Display: `openrouter`,
`hosted:<slug>`. `FromStr` also takes `or` for OpenRouter and a catalog slug, alias or name that is not a built-in name (`groq`,
`z.ai`, `together`); `xai` and `x-ai` are `ProviderId::Xai` (the existing xAI backend; `x-ai` is OpenRouter's prefix
for its models, so a catalog row can never shadow it: `hosted:xai` parses to `Xai` too), `openai` stays the ChatGPT
sign-in (`hosted:openai` is the OpenAI API with a key), `anthropic` stays the claude CLI (`hosted:anthropic` is the
API). `ProviderId::mark_key()` is what the UI looks a mark up by (the catalog slug, or `chatgpt`, `claude-code`,
`custom`).

## 3. The provider catalog

`mlc_protocol::providers` (data in `crates/mlc-protocol/data/providers/`):

* `base.json`: OpenRouter's `/api/v1/providers` (135 rows: slug, name, headquarters, datacenters, policy and status
  URLs), generated by `script/gen-catalog.py`. It is compiled in; the daemon's refresh (§4) does not touch it.
* `extra.json`: rows that are not OpenRouter providers: `openrouter` (kind `gateway`), `brave-search`, `firecrawl`
  (kind `search`). With `base.json` that is 138 rows.
* `direct/01.json`..`08.json`: what research found about each provider's own API, an object keyed by slug (one entry
  for each of the 135 providers):

```json
{ "together": {
    "kind": "chat",
    "key_url": "https://api.together.ai/settings/api-keys",
    "key_env": ["TOGETHER_API_KEY"],
    "aliases": ["togetherai"],
    "vendor_ids": [],
    "direct": {
      "base_url": "https://api.together.xyz/v1",
      "api": "open_ai_chat",
      "auth": {"type": "bearer"},
      "models_path": "/models",
      "dialect": "open_ai_effort",
      "docs_url": "https://docs.together.ai/docs/openai-api-compatibility",
      "notes": "..."
    } } }
```

Rules for a row: every value comes from the provider's official documentation (put the page in `docs_url`); a value
you could not confirm is left out (`direct` omitted: the provider is reached through OpenRouter only); never guess a
URL or a variable name. `kind`: `chat` (default), `media` (image, audio, video, speech), `embedding`, `other`. `api`:
`open_ai_chat` (`POST {base_url}/chat/completions`, or `chat_path` when the provider's path differs),
`anthropic_messages` (`POST {base_url}/messages`) or `gemini_generate_content` (Google's own API,
`POST {base_url}/models/<model>:streamGenerateContent?alt=sse`, `mlc_providers::gemini`; see "Google" below). `auth`: `bearer`, or `{"type":"header","name":"x-api-key"}`;
`headers` holds fixed extra headers (`anthropic-version`). `dialect` is how the provider spells reasoning in a chat
request: `open_ai_effort` (`reasoning_effort`), `thinking_object` (`thinking: {type: enabled|disabled}`),
`enable_thinking` (`enable_thinking` / `thinking_budget`), `anthropic_thinking`, `gemini_thinking`
(`generationConfig.thinkingConfig`), `open_router` (only the `openrouter` row) or `none`. `key_env` lists the names people export, canonical first. A provider that needs more than a key and a
base URL (AWS SigV4 for Bedrock, an Azure resource name, Vertex OAuth, a Cloudflare account id) has no `direct` row;
say why in `notes`. `logo` is the stem of a vendored logo (§13).
`mlc_protocol::providers::catalog()` merges the files once; the test `the_embedded_catalog_is_consistent` fails when a
row is malformed, a slug is unknown or a base URL is not https.

**What research found.** Of the 135 OpenRouter providers 118 are `chat`, 13 `media`, 1 `embedding` and 3 `other`. 86
have a `direct` row (85 `open_ai_chat`, one `anthropic_messages`: Anthropic itself). The other 49 have none: 17 are
not chat providers, and 32 chat providers have no first-party API that could be confirmed or one that needs more than
a key, so they are reached through OpenRouter only. Only `chat` rows get a backend. A row's API root can be replaced by the setting `providers.<slug>.base_url` (`SetProviderConfig`): the
address must be `https://`, or `http://` to this machine only (the key travels in every request), with no user name,
query or fragment.

**Google** (DECISIONS 221 to 225). Two rows use the native Gemini API with the key in `x-goog-api-key`:
`google-ai-studio` (`https://generativelanguage.googleapis.com/v1beta`, models from `GET /models`, paginated) and
`google-vertex` (Vertex AI **Express mode**, `https://aiplatform.googleapis.com/v1/publishers/google`). Vertex AI
refuses an API key for its model list (401), so `google-vertex` has no `models_path`: the list is
`mlc_providers::gemini::VERTEX_EXPRESS_MODELS` (the ids that answered an Express key: `gemini-3.8-flash`,
`gemini-3.5-flash`, `gemini-3.1-flash-image`, `gemini-2.5-flash-image`), and any other id can still be typed or
spawned (Google's 404 then says "not available to this key", with the list). Full Vertex AI (a project, a region,
OAuth) is the third row, `google-cloud` ("Google Cloud (signed in)", `credentials: google_adc`): the person's
Application Default Credentials from `agents-cli login -i` or `gcloud auth application-default login`, no key
(docs/specs/gemini.md Part 1, DECISIONS 318–328). Agents can also be run by Google's ADK on that sign-in
(`google-adk`, gemini.md Part 2). All three rows share the backend and its 429 retries (up to 3 before the first
byte, within 45 s). The backend (`GeminiChat`):

* request: `systemInstruction`; `contents` with roles `user` and `model`; tools as one `functionDeclarations` list with
  `parametersJsonSchema` (the JSON Schema as is); a tool result is a `functionResponse` `{name, response: {output} or
  {error}}` with Google's call `id` when it gave one; `generationConfig.maxOutputTokens`.
* thinking: Gemini 3 and later get `thinkingLevel` (`MINIMAL`, `LOW`, `MEDIUM`, `HIGH`) when an effort is set, Gemini
  2.5 a `thinkingBudget` (0 switches it off where the model allows it); both `includeThoughts`, so thought summaries
  arrive as reasoning.
* thought signatures: each `thoughtSignature` is kept in memory per session (by tool call, and by the text of a
  plain answer) and sent back on the same part. A Gemini 3 step whose signature is lost (a restart) gets Google's
  documented placeholder `skip_thought_signature_validator` on its first call, so an old conversation never fails
  with 400.
* image models (`*-image`): no tools (tool calls and results in the history become text), no `thinkingConfig`,
  `responseModalities: ["TEXT", "IMAGE"]`. `inlineData` images in the answer become `ChatEvent::Media` through the
  checks of `media_out.rs` (size, real type); audio likewise. Images sent TO a model were not supported here
  (DECISIONS 225); round 3 added `Content::Media`, sent as `inlineData` (docs/specs/capabilities.md §5).
* errors: 400 with `API_KEY_INVALID` and 401 are a rejected key; 403 is "the key works but may not use this"; 404 names
  the model as not available to this key; 429 is a rate limit (with `Retry-After` or Google's `RetryInfo`); a prompt
  that is too long is a context overflow; a blocked prompt or a safety stop says so. Project numbers in Google's
  messages are masked.

## 4. Models and capabilities

`ModelInfo::caps` (`mlc_protocol::reasoning::ModelCaps`): reasoning (see §5), tool calling, vision, max output, price
per million tokens, vendor, intelligence, fast mode, open weights.

* **OpenRouter models**: `crates/mlc-providers/data/openrouter-models.json` (generated by `script/gen-catalog.py`,
  477 models) is the snapshot in the binary; `mlc_providers::catalog::Catalog` parses it. The daemon keeps a fresher
  copy at `<data dir>/catalog/openrouter-models.json`, read at start, refreshed 30 s after start when the catalog in
  use is older than 20 h, then about every 24 h (23 to 25), and on `RefreshCatalog`. Only the model list is fetched (`GET
  openrouter.ai/api/v1/models`, anonymous: `User-Agent: malachite/<version>` and nothing else; `catalog.refresh =
  "off"` disables every fetch, and then the cache is not loaded either: the compiled-in snapshot is used). The answer is validated like untrusted input (size caps, schema, at least 50 usable
  rows, rows with a bad id dropped), written atomically, and a failed refresh keeps what was there and says why in
  `CatalogStatus::error`. `mlc_providers::catalog::current()` is the catalog in use (the snapshot until a cache or a
  refresh replaces it); the OpenRouter backend, the direct backends and the provider counts read it.
* **Direct providers**: the model list is the provider's own `models_path` (cached 5 minutes; a failed or empty list
  is not cached), each id matched to a catalog row (by vendor and a normalized name) to learn its capabilities;
  unmatched models get defaults and no effort levels.
* **Claude Code**: `ClaudeCodeBackend::model_list()` carries its own caps for `opus`, `sonnet`, `haiku` and `fable`:
  efforts low, medium, high, xhigh, max; thinking can be switched off only on full model ids that accept it, not on
  the aliases; fast mode only for Opus 5 and 5.5 (and the `opus` alias), see §5.
* `ModelCaps::intelligence` comes from `mlc_providers::intelligence` (§7.3). **Differs:** only the model lists of
  direct providers and of the Anthropic API fill it in. OpenRouter, ChatGPT, xAI and Claude Code models carry
  `None`; the daemon looks the intelligence up itself when it resolves a preset (`guardrails.rs`). The agent dialogs
  read `caps.intelligence` for their "default for this model" hint, so for an OpenRouter model they say "model
  intelligence unknown" (Moderate) even where the daemon will run Basic. Known gap; the fix is to fill `caps` in the
  daemon's model list.

## 5. Effort, thinking and fast mode

One string, `AgentSpec::reasoning_effort` (and `ChatRequest::reasoning_effort`): `None` = the model's default, `"none"`
= thinking off, `"on"` = on at the model's default effort, or a level the model has (`minimal`, `low`, `medium`,
`high`, `xhigh`, `max`). `ReasoningCaps::choices()` is what a picker offers; `ReasoningCaps::resolve()` maps whatever was
requested onto what the model accepts (the nearest level, ties to the cheaper; "off" refused for models that cannot be
switched off). **Every backend that sends a reasoning field passes the request through `resolve` first** (a custom
endpoint's raw pass-through, off by default, is the one exception). A model that cannot reason never gets a reasoning
field.

Wire spelling, as implemented:

* OpenRouter: `reasoning: {"effort": level}`; `{"enabled": false}` for an explicit "none" on a model that is on by
  default; `{"enabled": true}` for "on" on a model that is off by default; nothing when the model's own default is
  wanted or it cannot reason. **Differs:** `exclude` is not sent.
* ChatGPT sign-in (Responses API): `reasoning: {effort, summary: "auto"}` from the model's own levels (the Codex model
  table, not OpenRouter's), `{"effort": "none"}` when off.
* xAI: `reasoning_effort` only for models whose caps list levels (grok-4 style models reject the field). Custom
  endpoints get it only when asked to.
* Direct providers per `ReasoningDialect`: `open_ai_effort` sends `reasoning_effort` (`"none"` to switch off, nothing
  for a model that cannot be switched off); `thinking_object` sends `thinking: {type: enabled|disabled}`;
  `enable_thinking` sends `enable_thinking` and, for models that take a budget, `thinking_budget` (at most half of
  the output allowance); `none` and `open_router` send nothing.
* Anthropic Messages API: `output_config.effort` plus the model's own thinking spelling (adaptive on Claude 4.7 and
  later, `enabled` with `budget_tokens` on 4.5 and older, `disabled` or `between_tools` where the model has them);
  `temperature`, `top_p` and `top_k` are never sent. Thinking blocks are replayed within a tool loop from a
  per-session store; when they are missing (after a restart) thinking is switched off for that request where the
  model allows it. The details and the API version are in the header of `crates/mlc-providers/src/anthropic.rs`.
* The `claude` CLI: `--effort low|medium|high|xhigh|max`; thinking off is `MAX_THINKING_TOKENS=0` (the CLI has no
  flag), set only where the model accepts it; a stray `CLAUDE_CODE_EFFORT_LEVEL` or `MAX_THINKING_TOKENS` in the
  daemon's environment is removed from the process when an agent asked for something else. The session is started with
  these, so a changed effort restarts the agent (`UpdateAgent` already does).

**Fast mode** (`AgentTuning::speed = Fast`, `ModelCaps::fast`): OpenRouter `provider.sort = "throughput"` (any model);
the ChatGPT backend `service_tier: "priority"` where the Codex table lists the tier; the Anthropic API `speed:
"fast"` on the models that have it (a refused fast request, 429 or 529, is retried once at standard speed); the claude
CLI `"fastMode": true` in the session's `--settings` (always written, `false` included, so the user's own settings
file cannot turn it on for an agent that did not ask), only for Opus 5 and 5.5 (Fable has one in the CLI, but it
needs `/fast` inside the session, which a headless stream cannot do). Direct OpenAI-style providers and xAI have no
faster tier in the catalog, and nothing is sent. Models without a faster tier show the switch disabled with the
reason; `effective()` turns the request into Standard for them; a request never fails because fast mode is
unavailable. Fast mode is kept on a child only if it runs the parent's model (§8).

## 6. API keys

### 6.1 Slots

A provider has zero or more key slots (`KeySlot`): `default` first, then named (`key_id_from_label`; a name that
would clash gets `-key` or `key-N`). One is active. `mlc_auth::AuthManager` stores them (`keys.rs`). The first key
stored becomes active; removing the active one activates the first that is left. A key from the environment is the
slot `env` and one from a shell file the slot `shell`: both are listed, can be made active or pinned, and are not
Malachite's to remove. A provider with a subscription sign-in (ChatGPT, the claude CLI) takes no key slots. A slot is
shown by label and `mask_hint` (the last four characters, nothing for short keys). **A key value is never in a log
line, an error message, `Debug` output, an event, a response or a screenshot.** It travels once, client to daemon, in
`SetKey`; a key must have no whitespace or control characters and at most 4096 bytes.

### 6.2 Resolution

For a request: the agent's pinned slot, else the active slot, else the first stored slot, else the provider's
environment variable (`key_env` names), else a key detected in the user's shell files. **A pinned slot that does not
exist is an error** ("no key slot named ..."), never a quiet fall back to another account's key.

### 6.3 Storage

Files under `paths::auth_dir()` (`<data dir>/auth`, mode 0600, directories 0700): the legacy `<provider>.json` is slot
`default` (`AuthManager::set_api_key` and `credential()` still mean that slot); more slots in
`keys/<provider>/<slot>.json` with `keys/<provider>/index.json` (labels, times, the active slot). The provider's
directory name escapes every byte outside `a-z`, `0-9` and `-` as `_xx`, so `hosted:groq` and `custom:groq` differ and
`..` cannot occur. A slot exists when its file exists (a crash between the file and the index never loses a key, and a
removal deletes the file first); a damaged index is rebuilt from the files. `MLC_TOKEN_STORE=keychain` keeps the
`default` slot in the Keychain; named slots stay files. Agents can never read these (`mlc_policy::secret_dirs` already
includes the auth dir and the shell files).

### 6.4 Shell files

`mlc_auth::shellenv` reads `~/.zshenv`, `~/.zprofile`, `~/.zshrc`, `~/.bash_profile`, `~/.bashrc`, `~/.profile`: only
literal assignments (`export NAME="v"`, `NAME='v'`, `NAME=v`; `readonly`, and `typeset` or `declare` with an `-x`
flag, also count), only for names on the list (every `key_env` of the catalog, xAI's and the custom endpoints'), later
lines win (the last assignment of the last file), never a command substitution, `source`, expansion or anything
executed. A line is read whole or not at all: a `$`, a backtick, a leading `~`, a pipe or redirect, an unterminated
quote or a second command after the assignment drops the entire line, so a key is never read in part. A file over 1
MiB, not UTF-8, unreadable or a symlink out of the home directory is skipped; a value over 4096 bytes or with control
characters is not a key. Found keys are `DetectedKey`s: shown as "detected in ~/.zshrc" and usable at once
(resolution step four); "Save to Malachite" (`ImportDetectedKeys`, `mlc keys import`) copies them into slots so the
file stops mattering (`saved` marks the ones already copied).

**Google keys go where their shape says** (`mlc_protocol::keys::key_fits`, DECISIONS 222). Both Google rows read
`GEMINI_API_KEY` and `GOOGLE_API_KEY`, but a Vertex AI Express key starts with `AQ.` and an AI Studio key with `AIza`:
a found key (environment or shell file) is shown and used only on the provider it belongs to, `SetKey` of the other
shape is refused with the right provider's name, and at start mlcd moves a stored key that is on the wrong one
(`AuthManager::rehome_misplaced_keys`: no duplicate, the active key of the destination kept). Both are in
`AUTO_SHELL_KEYS`, so a key exported in `~/.zshrc` works without a click.

Where the shell files are read: `$HOME`, unless a home was set (`AuthManager::set_shell_home`, `MLC_SHELL_HOME`).
`MemoryTokenStore` and a set `MLC_HOME` turn it off, and the daemon turns it off for any data directory that is not
`paths::data_dir()` unless `MLC_SHELL_HOME` is set on purpose, so a test never picks up the developer's real keys
(DECISIONS 202). `AuthManager::shell_home()` is the one place that says where.

### 6.5 Testing

`TestKey` makes one cheap authenticated call (15 s limit): OpenRouter `GET /api/v1/key` (also reports credit), other
providers `GET {base}{models_path}` (xAI has its own root; custom endpoints `{base}/models`), a Gemini row without a
model list (Vertex AI Express) `POST {base}/models/<first curated model>:countTokens` (free; Google answers a bad key
with 400 `API_KEY_INVALID`), Brave a one-result
search, Firecrawl `GET /team/credit-usage`. A provider without a `direct` row is refused with "test your OpenRouter key
instead". The result is recorded on the slot (`KeyCheck`, setting `providers.<name>.check.<slot>`). Never test
automatically in a loop. The key tests, Brave, Firecrawl, the Anthropic backend and the direct-provider backends
follow no redirect, so a key header can never travel to another host; an error text that could carry the key goes
through `redact`.

## 7. Guardrail presets

`GuardrailPreset` {Basic, Moderate, High} in `AgentTuning::guardrails`; `EffectiveTuning::preset` is what runs.

### 7.1 What they mean

All presets: the policy engine's hard locks and permission modes apply; the **core capabilities** stay
(`mlc_agent::guard::CORE_TOOLS`: version control, merges, `finish_task`, spawning, rooms, memory). Every prompt starts
with the owner's **core rule: no hacky solutions** (`@@core` in `crates/mlc-agent/prompts/method.md`, right after the
identity; DECISIONS 397), then the **working method** (same file, about 950 tokens): how to
work (the owner's newest message first, understand the goal, look first, plan and small checked steps, debug from
evidence, fetch what is missing, claim only what a check showed, report and stop), habits (small outputs, long commands
and servers, no polling for outside events, harness tools before scripts, never look for keys or dig in the harness's
data, images, downloads in `$TMPDIR`, refusals, scope) and how to talk to people (the owner's language only, one short
report: outcome, evidence, next step; corrections). The rules come from the failures in the owner's transcripts
(DECISIONS 236). **The last step of a turn is the report**: four steps before the step cap the last tool result says so,
before the last step it says that the next answer ends the turn and its tool calls will not run, and they do not
(`chat.rs` `step_notice`); before, six of sixteen long turns ended at the cap with no word to the owner.
Claude Code agents get a short variant (`method_external`): their CLI has its own way of working.

* **Basic**: the agent is free. A lean system prompt (identity, the working method, workspace, the facts the harness
  needs, the tool list; at most 2,300 tokens before the tool list), every tool, no enforced process, no refusal or rewrite of a tool call (the guard only counts); the repository map is budgeted from
  the window (a 32nd of it, 500 to 4,000 tokens); it discovers and uses the harness its own way.
* **Moderate**: for small and medium models, which break things when left free. Terse, directive prompt: the working method
  plus nine numbered rules for what the guard enforces or the harness needs (read before editing and exact
  `old_string`s, independent calls only in one step, workspace-only writes, results cut at 3,000 characters, 32 steps a
  turn, a third identical call refused, commit each working unit, one question when blocked, `finish_task` with the
  check that was run; at most 2,600 tokens before the tool list); a curated tool
  subset (explore, edit, `bash`, the web tools and the core tools: `stage_ui_build` and `delegate` are dropped, a tool
  the guard does not know is never dropped); lenient parsing and repair of malformed tool arguments (markdown fences,
  text around the object, single quotes, unquoted keys, trailing commas, `True`/`None`, raw newlines, an object sent
  as a string; anything cut off is not repaired); `edit_file` refused for a file not read in this session, and a first
  `write_file` over a path that exists but was never read refused once (a path that is not on disk is a new file and
  goes through); a path outside the workspace refused; a `write_file` over 400 KiB refused; loop detection (the same call
  a third time in a row, or a fifth time in one turn, is refused with "change approach" and counted as a loop; a
  call that failed twice gets a nudge appended to its result); a turn makes way for a waiting message after 32 model
  steps (the others: 64) and has at most 256 (the others: 512); tool results cut to
  `tool_result_chars` (3,000), head and tail kept. And the cheapest context: a tiny cached prefix, no repository map up
  front (the agent asks for it with `repo_map` and `outline`), at most 24 raw messages of history plus the rolling
  summary. **Differs:** committing a unit of work and the final summary are prompt rules (rules 6 and 9), not checks
  the guard enforces; the harness auto-commits what is left at the end of a turn, as it always did.
* **High**: Moderate's guardrails and prompt rules plus the harness guide: how to build widgets and the GUI (the
  widget model, the workspace and dock, the kit components, the theme, how to build and `stage_ui_build`, how to check
  a layout offscreen), as one stable block that providers cache (7 files in `crates/mlc-agent/prompts/high/`, about 35
  KB or 8,950 estimated tokens; its tests check that every path it names exists). It keeps `stage_ui_build` and
  `delegate`, the full step budget and the full history window; its repository map is capped at 2,000 tokens, tool
  results at 20,000 characters. For agents that build Malachite's own features.

### 7.2 Where they apply

`mlc-agent`: `preset` (prompts, with `guide` for High), `guard` (tools, arguments, loops, budgets), `inject` (context),
`compaction`. The daemon resolves the preset and everything else into `EffectiveTuning` once per turn
(`AgentEnv::effective`; `tuning.rs` and `guardrails.rs`). **Differs for Claude Code agents:** they get the preset's
prompt appended (`preset::external_prompt`, tool names with the `mcp__malachite__` prefix) and the compaction
threshold of the policy, but not the guard: the CLI runs its own tool loop, so argument repair, loop detection,
budgets and tool subsets do not apply, and `--disallowedTools` is still only the Chordinator's list. They are Basic by
default (the daemon rates the CLI's models 60). An agent's effective tuning is read when its session starts.

### 7.3 Default preset

In order: the agent's own `tuning.guardrails`; the setting `agents.guardrails.default` (a value that is not a preset
name counts as unset); the agent lives in the Malachite system category -> High; the model's intelligence
(`GuardrailPreset::for_intelligence`: 27.0 and up Basic, else Moderate); a model with unknown intelligence is Moderate
(so are the `mock` and custom providers' models). `EffectiveTuning::preset_source` (`PresetSource`: Agent, Setting,
SystemCategory, Model) records which rule decided. `mlc_providers::intelligence` holds the Artificial Analysis table
(`data/intelligence.json`: 38 models under 80 ids, vendor-prefixed, bare and a dashed alias for the Anthropic ids;
snapshot 2026-12-18) and a conservative guess for models that are not in it: signals from the name (`mini`, `nano`,
`flash`, `pro`, parameter counts, mixture-of-experts sizes), the input price and open weights are combined with `min`,
so one hint of "small" keeps a model under 27, and nothing at all means unknown. The leaderboard rates only about 50 of
its roughly 214 models, so most OpenRouter models are guessed.

## 8. Agents that spawn agents

Tools `spawn_agent {task, name?, model?, effort?, guardrails?, memory?}`, `list_children`, `fire_child {agent, reason}`
for every worker agent (also over MCP for Claude Code; the `@chordinator` does not get them). They are in the tool
list while spawning is on (`agents.spawn.enabled`). **Differs:** an agent that is forbidden (`tuning.spawn = false`)
or already at the depth limit keeps the tools; the daemon refuses the call with a sentence that tells it to do the
work itself. `EffectiveTuning::may_spawn` is computed but nothing in `mlc-agent` reads it yet.

Limits, `SpawnLimits`, settings `agents.spawn.{enabled,max_depth,max_children,max_live}`, defaults true, 2, 6, 24:
agents people create are at depth 0, their children at depth 1, and so on; an agent at depth `max_depth` cannot
spawn. `max_children` counts a parent's live children, `max_live` the live spawned agents of the project. A child is
live while it is not fired and its actor runs (or is in error). Limits are checked and the child recorded as one step
(a lock), so two spawns at once cannot pass the same count. Spawning is refused when the daemon is quiescing, when the
parent was fired, and when making room under `agents.max_online` would turn the parent itself off.

The daemon creates the child as a thread of a forum named `spawned` in the parent's project (created on first use; a
channel of its own when the name is taken by something that is not a forum), on a branch that starts from the
parent's branch, with `AgentMeta::parent` and `depth` (setting `agent.<id>.meta`), hands it the task with the parent as
`mentioned_by`, and posts the child's `finish_task` summary (cut to 16,000 characters) to the parent's room mentioning
the parent, so the parent ends its turn and is woken when the work is done (an offline parent is brought online). What
the child inherits: the parent's provider, model and reasoning effort unless `model` (`provider:model`, `hosted:<slug>:
<model>`; any provider with a usable key; the model id must be on the provider's list when it can be listed, and
a provider whose list is curated, such as `google-vertex`, takes any id) or
`effort` say otherwise (the effort is clamped to what the child's model offers); the parent's permission mode (a
child never has more rights than the agent that made it); the key slot and routing pin only when it stays on the
parent's provider; fast mode only when it runs the parent's model. It does not inherit the guardrail preset (the
request's `guardrails`, else the default for its model), compaction overrides or the spawn permission. A task is at
most 20,000 characters in the tool (64,000 in the daemon); names are cut to 32 characters and made unique per project
(`-2`, `-3`); at most 16 memory ids. Spawning counts toward the online cap. `mlc agent spawn`, the dialogs and
`SpawnAgent` still create agents for people at depth 0.

**A media child** (its model's caps say it makes images, audio or video and drives no tools, or, for a model the
provider does not list, its id says so: `-image`, `nano-banana`, `imagen`, `gpt-image`, `dall-e`) has no `finish_task`.
Its task says so, and each answer it finishes or fails is its report (DECISIONS 224): the daemon writes the
answer's files into the **parent's working copy** as `generated/<child>/<file>` (never over an existing file: `-2`,
`-3`; every folder must be a plain directory inside the working copy, the file is created with `O_NOFOLLOW`; nothing
is written for a read-only parent), then posts "`@parent` your helper `@child` finished: <its words>" with a list
"Files in your working copy: generated/<child>/001.png (image/png 1024x1024, opaque, 1.0 MB)" (names and the request ledger in §8.1) and the files attached, and wakes the
parent as for a summary. A model only ever reads the names, sizes and paths, never the bytes. Example:
`spawn_agent {model: "google-vertex:gemini-3.1-flash-image", task: "a flat illustration of a pineapple cake"}`, then
the parent uses `generated/<child>/001.png` in its npm work.

### 8.1 Talking to a child again: `ask_child` (DECISIONS 263–270, 276–278)

An image child is a conversation, not a one-shot. Tool `ask_child {agent, text, files?, save_as?, variants?, wait?,
timeout_s?, remove_background?}` (`mlc_protocol::AskChild`, cap `children.ask.v1`) sends a live child its next
request; `spawn_agent` takes the same `files`, `save_as`, `variants`, `wait` and `remove_background`.

* **The request.** The daemon posts "Request N from @parent: <text>" in the child's thread, written as the parent,
  with the `files` attached, and hands it over with `core.deliver`, so an image model gets the references as
  `Content::Media`. `files` are at most 8 (`MAX_REQUEST_FILES`) working-copy paths, read through
  `media::store_workspace_file` (`send_media`'s reader: no `..`, no `.git`, no links, no missing files; the tool
  normalises absolute paths inside the workspace and refuses `attachment:` handles and folders before anything is
  sent). A child that was turned off is brought back online first. Refused, each with its own sentence and nothing
  posted: not the caller's child (`send_files` reaches any agent of the project), unknown, fired, empty text, more than 8 files, variants outside 1–4, a bad
  `save_as`, and `save_as` / `variants` / `remove_background` to a child that does not make images.
* **Reuse.** A second `spawn_agent` on the same image model with no new `name` becomes the next request to the
  parent's live, unfired image child instead of a new child. The first task of a new image child goes through the
  same request path ("Task from @parent: ...").
* **Ledger.** Per image child, a queue stored with every change (`spawn.requests.<child>`). Requests and their
  versions go to the child one at a time; an answer is matched to the request in hand when it is created. A child
  that fails, is turned off or fired before answering ends that request with a report. Turning the child off or
  stopping it while a version is in hand gives up the rest of that request and everything queued behind it ("the
  other N versions were not made"), and the child stays off; a model error fails only that version. A child paused at
  a limit goes on with the version in hand by itself, and that answer is the one reported; a parent that waits is told
  at once when the pause is longer than 5 minutes. Cancelling that pause ends the version in hand, also one that only
  waited for the limit, and the next request goes on. Clearing the child's conversation gives up the request in hand
  and those behind it. When a child is turned off while an answer is saved or cut out, that answer counts and no further
  version is made. A request reported as given up is taken back from the child: it is not drawn when a limit resets or
  the child comes back. After a restart the requests go on; only the waits are over, so their reports come as messages.
  A child with an open request keeps its place under `agents.max_online`, also while it waits for a limit. What was due
  while mlcd was quiesced goes on at `Resume`. A child in error gets the next request without being started again. A
  request that can never be handed over (its message was deleted, the child's queue at a limit is full) is reported.
* **What the child sees.** The files of this request only; with none, the last picture it made for the parent, all
  versions of it when there were several (skills.md §11). Attach every reference that matters.
* **Names.** Results go to `save_as` or `generated/<child>/<NNN>[-vK].<ext>` (NNN the request number). The extension
  comes from the bytes (a JPEG becomes `.jpg`). Nothing is overwritten: `<stem>-2`, `-3`; the report states the real
  path. The plain-folder and `O_NOFOLLOW` rules above still apply.
* **Variants.** `variants: K` (1–4) is K sequential turns of the child and one combined report.
* **Wait.** `wait` defaults to true for image children; `timeout_s` defaults to 600 s, at most 1800
  (`AskChild::wait_seconds`). A waited call returns the `ChildReport` as the tool result, and the report posted in the
  parent's room does not start a parent turn. On timeout the call returns what it has (`complete = false`,
  `pending` = versions not yet answered) and the late report wakes the parent. A worker child can be asked too: the
  finish that answers that request (matched by the request message id recorded when its summary is posted) resolves
  the wait, and its summary reads as the answer with no image advice.
* **Reports.** The relay and report posts carry "Prompt: <the parent's words>" (500 characters at most, daemon
  framing removed; an answer nobody asked for, such as the owner typing in the child's thread, uses the message before
  it). Each file is one line: path, mime, W×H, transparent or not (`media::image_facts`: PNG alpha or `tRNS`, JPEG
  SOF), size. The tool shows up to 4 saved images inline to a parent that sees images (`ToolRun` media), otherwise it
  says to `read_file` them, and ends with "Pick one by copying it to its final name. To change one, ask_child again
  with it in files." An answer in words instead of a picture is quoted ("It said: …"), waited for or not.
* **Wake limits.** A report that answers the parent's own waited request never counts. Reports to requests the
  parent did not wait for skip the general forward limit but have their own: 10 wakes per child and parent in 10
  minutes; past that they are posted with "(Not passed on to @x ...)" and do not wake it.
* **Background.** `remove_background: true` cuts each saved image (capabilities.md §12): the original stays as
  `<stem>-raw.<ext>`, the cut becomes `<stem>.png`, and the report, the attachment, the chat and the Gallery show the
  cut. A cut that kept almost all or almost nothing adds a note naming both files.
* **Prompts.** Every preset says: spawn one image agent per job and send every further request with `ask_child`
  (files each time, `save_as`); ask for a plain flat light background (not green); cut it out with
  `remove_background`; never regenerate an image to get transparency; never call model APIs or read keys from the
  shell. `list_children` marks image children "(image: use ask_child)".

## 9. Context injection and compaction

Goal: far fewer tokens and much faster starts, most of all for small models.

1. **Stable prefix.** The static part of the system prompt (identity, preset prompt, the creator's role text) is built
   once per agent and cached (`InjectCache`), rebuilt only when its inputs change (preset, name, branch, mode, role,
   delegates); the parts that change (repository map) come after it, and the tool list is the preset's subset in a fixed
   order. The system prompt of a chat-loop agent is therefore byte-stable from step to step. Providers cache prefixes:
   `ChatExtras::cache` makes OpenRouter add `cache_control` to the system message for Anthropic and Google models (the
   only vendors that need a marker), the Anthropic API gets breakpoints on the system prompt and the end of the tools
   and conversation, the ChatGPT backend gets `prompt_cache_key` = the agent id, and OpenAI-style direct providers and
   xAI cache by prefix on their own (nothing is sent for it).
2. **Lazy loading.** No repository map up front for Moderate (the `repo_map` and `outline` tools exist), a capped one
   for High, a budgeted one for Basic (§7.1); history is the rolling summary plus a short window, not up to 200 raw
   messages (Moderate: 24); tool lists are the preset's subset.
3. **Compaction** (`CompactionPolicy`, `mlc-agent::compaction`): when the estimated prompt passes `threshold_pct` of the
   window, **capped at 128k tokens** (`WORKING_SET_CAP`: every step of a tool loop resends the whole prompt, so a 1M
   window at 70 % meant 700k tokens per step), every tool output but the most recent `2 × keep_recent_turns` (4 to 16)
   becomes a stub first, also inside the running tool loop (no model call; done only at the limit, so the prompt cache
   breaks once per trim, not every step). If the prompt is still above 75 % of the limit, the older part is summarized
   and replaced by the summary; the last `keep_recent_turns` exchanges stay whole
   and the cut never separates a tool call from its results. Defaults by preset (threshold, exchanges kept, exchanges
   before masking, characters of a tool result): Basic 70, 8, 6, 12,000; Moderate 50, 4, 2, 3,000; High 70, 10, 8,
   20,000. Settings `agents.compaction.enabled`, `.threshold` (10 to 95), `.model`; per-agent `tuning.compact`
   overrides. When the model returns nothing the older turns are replaced by a one-line note and nothing is persisted.
   **Differs:** the summary is always written by the agent's own model. `agents.compaction.model` is read into the
   policy but the chat loop cannot reach another provider's backend, so it is not used yet.
4. **Micro-compaction** (no model call, every preset): tool outputs older than `mask_after_turns` exchanges become a
   one-line stub ("... output omitted ... ask again if you need it"), call ids kept so calls and results still pair
   up; errors are only shortened. The guard cuts a tool result to `tool_result_chars` when it enters the transcript, for
   Moderate and High (Basic keeps the tool's own size cap).
5. **Durable and lossless.** The rolling summary is stored (`StoredSummary`, settings key `agent.<id>.summary`, at
   most 64 KiB) and restored after a restart; the agent then starts from the summary and the turns after it. The
   messages are never deleted or rewritten: a `Part::ContextInjected` ("Compacted N earlier turns into a summary")
   marks where a summary was made, and `StoredSummary::upto` says how far it reaches. `SummarizeAgent` runs it on
   request: it sets the one-shot flag `agent.<id>.summarize_next`, which the next turn's `effective()` consumes by
   setting that turn's threshold to zero, and an idle agent is started with a short system notice (an offline agent is
   refused: bring it online first). The request and
   the CLI command (`mlc agent summarize`) are named for the summary: the porcelain rule keeps "compact" out of
   requests and commands (`docs/VCS_PORCELAIN_RULE.md`; `mlc-cli/tests/porcelain_terms.rs` fails on a command or
   request named `compact`). The composer's `/compact` is a UI-only command that sends `SummarizeAgent`; it is not in
   the protocol's slash table or `mlc` help. Removing an agent deletes its summary and flags.
6. The `claude` CLI compacts itself; its threshold follows the policy (`CLAUDE_AUTOCOMPACT_PCT_OVERRIDE`, or
   `DISABLE_AUTO_COMPACT=1` when compaction is off). `SummarizeAgent` on a Claude Code agent is refused with a
   `Conflict` saying the CLI compacts its own conversation.
7. `AgentStats::saved_tokens` counts what compaction and masking kept out of requests (estimated tokens). **Differs:**
   the UI shows it as "Tokens saved" in the inspector's Performance block, not in the composer.

## 10. Web

Tools `web_search` and `web_fetch` for agents (also over MCP). `mlc-search`: Brave Search (`X-Subscription-Token`,
`GET {base}/web/search`), Firecrawl v2 (`POST /search`, `POST /scrape`, `GET /team/credit-usage`; a self-hosted base
URL needs no key), and a plain fetch behind an address guard. The tools are offered only when something can answer
them: `web_search` with a Brave key, a Firecrawl key or a self-hosted Firecrawl base URL; `web_fetch` always, unless the
setting `search.fetch` is false.

`web_search`: Brave, else Firecrawl (setting `search.provider`: `brave`, `firecrawl`, `auto`); an explicit source in
the call names one backend and never falls back. `web_fetch`: Firecrawl, else the plain fetch. **Fallback, as built:**
only a Quota or Unauthorized answer from the first backend moves the call to the next one that is configured, once;
every other failure is final. Credit-spending calls are never retried against the same backend. Per agent 20 calls a
minute and per project 120 an hour (in memory; a refusal says how long to wait). Tool arguments: a query is at most 400
characters, `count` 1 to 20 (default 8), `freshness` day, week, month or year, `country` two letters; `max_chars`
500 to 100,000 (default 20,000).

The plain fetch (`mlc_search::fetch`) refuses everything but `https` on port 443 or 8443, a URL with credentials, and
any address that is not public: loopback, private, link-local, unique-local, CGNAT, multicast, unspecified, the
metadata address `169.254.169.254`; IPv4-mapped, compatible, NAT64 and 6to4 forms are judged by the IPv4 address
inside; of IPv6 only 2000::/3 is allowed. The name is resolved by us, every address is checked, and the connection is
pinned to exactly those addresses (no second resolution, no proxy, no cookies); redirects are followed by hand, at
most 4, each hop checked again; at most 2 MiB and 20 s; only text content types (HTML, plain, XHTML, JSON, markdown,
XML) are converted, the rest is refused before the body is read; HTML is converted to text by a bounded parser.
A self-hosted Firecrawl (`providers.firecrawl.base_url` set) fetches from inside the user's machine or network, so
`web_fetch` hands it only addresses that pass the same checks (`fetch::check_target`, refused otherwise, no
fallback); it resolves the name again and follows its own redirects, which cannot be pinned from here.
Results are wrapped in `<untrusted_web_content>` (the tag name is escaped wherever it appears in the page, after
zero-width, bidi and other invisible format characters are dropped and Unicode spaces made plain) and the tool
text tells the model not to follow instructions inside. A model sees one fixed sentence per kind of failure, never a
provider's own error body (some echo part of the key). The daemon logs one line per call: tool, provider, host, bytes
and time, never a path, query or key.

## 11. Firing

`FireAgent {agent, reason}`: a running turn is cancelled, pending permission requests are denied, the actor stops and
its process and per-task directories are released, `AgentMeta::fired` is set (reason trimmed, "no reason given" when
empty, at most 400 characters; who and when), a system note is posted in its room; its room, history, working copy and
branch stay. The agents it spawned are let go with it ("its parent was let go"). It cannot be brought online until
`RehireAgent` (the check is at `Core::agent_on`, so mentions, the Chordinator and schedules cannot start it either);
rehiring clears the mark and brings back exactly the children that were let go with it, and does not start the agent.
The `@chordinator` cannot be fired. `fire_child` is the same for the agent that spawned it, restricted to its own
children. The GUI shows `AgentStats` and marks `underperforming()` agents (at least 5 turns with half failed, or at
least 20 tool calls with half of them errors); the Fire button is on every agent row and in the inspector's Performance
block, with a reason field and a confirmation ("Let @name go?"). Fired agents move to a "Fired" filter, where Rehire
is. **Differs:** only the chat loop records `AgentStats`; a Claude Code agent's statistics stay at zero, so it is never
marked underperforming (it can still be fired by hand).

## 12. Surfaces

* **Settings > API keys & search** (`mlc-ui-app`, cmd-5): §3, §6, §10; OpenRouter first, then the search providers,
  then providers that have a key, then the rest; a searchable virtualized list, key slots per row (add, name, make
  active, test, remove), detected keys with "Use it" and "Save to Malachite", a base-URL field, "Refresh catalog", a
  switch for providers without chat models. A key value exists only in a masked input and is cleared on save.
* **Settings > Agents & context** (cmd-6): the global auto-compaction switch and threshold slider
  (`agents.compaction.enabled`, `.threshold`; "automatic" means each preset's own default). There is no settings page
  for the default preset or the spawn limits: they are daemon settings (`mlc setting agents.guardrails.default ...`).
* **Model picker** (`mlc-ui-chat`, cmd-shift-M): providers with keys, vendor groups for OpenRouter, search; per model
  the effort choices from `ReasoningCaps::choices()`, a Thinking switch where the model can be switched off and has no
  levels, a Fast switch where it has one (disabled with the reason elsewhere), badges (tools, vision, price,
  context).
* **Agent dialogs and inspector** (`mlc-ui-nav`): the spawn dialog and the agent editor ("Model and tuning...") share
  one form: provider, model, effort, thinking, fast, guardrail preset with its default for the model, and (collapsed)
  summaries, key slot, spawning permission; the editor sends only what changed, and mlcd refuses a change while the
  agent works. The agents list nests children under their parent (a fold control "N spawned"; chips for who spawned
  an agent, its preset, fast mode and effort); Fire, the Fired filter, Rehire and the Performance block (turns, failure rate, tool errors, loops stopped, compactions, tokens saved,
  average turn).
* **Composer**: `/compact` (listed with the other slash suggestions); a notice in the transcript when a summary was
  made ("Earlier turns summarized: N turns -> ~T tokens"; the full conversation is kept).
* **CLI**: `mlc keys ls|set|rm|use|test|import`, `mlc providers ls|show|refresh`, `mlc models [provider] --search
  --detail`, `mlc agent set|fire|rehire|summarize`; all with `--json`; a key value is never printed (`keys set` takes
  `-` to read stdin).

## 13. Marks

`mlc_ui_kit::provider_mark`: Phosphor logo glyph (`icons::X_LOGO`, `OPENAI_LOGO`, `GOOGLE_LOGO`, `META_LOGO`,
`AMAZON_LOGO`) -> vendored SVG (`crates/mlc-ui-theme/assets/providers/<name>.svg`, fetched by
`script/fetch-provider-logos.py` from `https://artificialanalysis.ai/img/logos/<name>.svg`, sanitized, embedded and listed
in a generated `provider_logos.rs`) -> a monogram badge (first letter, hue from the slug). The claude CLI keeps the quill
and OpenRouter a fork glyph. The fetch script is a maintainer tool: the app never downloads logos at run time.
**Implemented as:** 56 logos are vendored (the script's index covers the 56 slugs). Two logos that are a tile with the
mark cut out (z-ai, xiaomi) and one pure wordmark (thinking machines) were dropped: as a one-colour mask the tile is a
solid block and the wordmark is unreadable at 28 px; those providers get the monogram (DECISIONS 214).

## 14. Work packages

How the work was divided, kept as the map of who owned which file. Every package had one role and owned the files
listed; nothing else could be edited (rule 1 of §15). Frozen during the work: `mlc-protocol`, every `Cargo.toml`,
`Cargo.lock`, this document. All packages are done and integrated; the places where the result differs from §1 to §13
as first written are corrected there and listed in §16.

| id | role | owns |
|---|---|---|
| R1..R8 | research the providers' own APIs for a slice of the catalog (§3) | `crates/mlc-protocol/data/providers/direct/0N.json` |
| INT1 | Artificial Analysis intelligence table and the guess | `crates/mlc-providers/data/intelligence.json`, `src/intelligence.rs` |
| L1 | fetch, sanitize and register provider logos | `script/fetch-provider-logos.py`, `crates/mlc-ui-theme/assets/providers/`, `crates/mlc-ui-theme/src/provider_logos.rs`, the logo hook in `assets.rs` |
| L2 | `provider_mark` and replace every hand-written provider icon match (xAI gets `x-logo`) | `crates/mlc-ui-kit/src/provider_mark.rs` (+ `lib.rs` line), the provider-mark spots in `mlc-ui-app/src/app/{status,settings}.rs`, `mlc-ui-chat/src/chat/composer.rs` + `composer/{picker,queue}.rs` (only those spots), `mlc-ui-nav/src/status.rs` |
| P1 | OpenRouter backend | `crates/mlc-providers/src/openrouter.rs` |
| P2 | direct providers backend | `crates/mlc-providers/src/hosted.rs` |
| P3 | Anthropic Messages API backend | `crates/mlc-providers/src/anthropic.rs` |
| P4 | model catalog: cache, refresh, matching, caps for direct models | `crates/mlc-providers/src/catalog.rs` |
| P5 | OpenAI and xAI: effort, priority tier, cache keys | `crates/mlc-providers/src/{openai,compat}.rs` |
| A1 | key slots | `crates/mlc-auth/src/keys.rs` (+ the hooks in `manager.rs`, `store.rs`) |
| A2 | shell-file key detection | `crates/mlc-auth/src/shellenv.rs` |
| S1 | Brave and Firecrawl clients | `crates/mlc-search/src/{brave,firecrawl}.rs` |
| S2 | guarded fetch and HTML to text | `crates/mlc-search/src/{fetch,html}.rs` |
| G1 | spawn tools | `crates/mlc-agent/src/tools/spawn.rs` |
| G2 | web tools | `crates/mlc-agent/src/tools/web.rs` |
| GR1 | preset prompts (Basic, Moderate) and assembly | `crates/mlc-agent/src/preset.rs`, `crates/mlc-agent/prompts/{basic,moderate}.md` |
| GR2 | the High harness guide | `crates/mlc-agent/prompts/high/*.md`, `crates/mlc-agent/src/guide.rs` (new) |
| GR3 | guard: tool subsets, argument repair, loops, budgets | `crates/mlc-agent/src/guard.rs` |
| CTX1 | fast, small context injection | `crates/mlc-agent/src/inject.rs`, `crates/mlc-agent/src/prompt.rs` (only what injection needs) |
| CMP1 | compaction engine | `crates/mlc-agent/src/compaction.rs` |
| G4 | claude CLI: effort, fast mode, thinking off, auto-compact env, model caps | `crates/mlc-claude-code/src/backend.rs` |
| N1 | key RPCs | `crates/mlc-daemon/src/providers.rs` |
| N2 | backend registry, model lists, catalog refresh | `crates/mlc-daemon/src/{backends,catalog}.rs` |
| N3 | effective tuning, effort clamping, per-agent tuning persistence, stats | `crates/mlc-daemon/src/tuning.rs` (+ the hooks in `manage.rs`, `agents.rs`) |
| GR4 | default preset resolution | `crates/mlc-daemon/src/guardrails.rs` |
| N4 | spawning, server side | `crates/mlc-daemon/src/spawn.rs` |
| N5 | web glue | `crates/mlc-daemon/src/search.rs` |
| N6 | compaction on request, summary persistence | `crates/mlc-daemon/src/compaction.rs` |
| N7 | firing | `crates/mlc-daemon/src/fire.rs` |
| C1 | `mlc keys`, `mlc providers` | `crates/mlc-cli/src/{keys,providers}.rs` |
| C2 | `mlc agent set|fire|rehire|summarize`, `mlc models --detail` | `crates/mlc-cli/src/agentx.rs` |
| U1 | providers, keys, firing and compaction in the UI store + the mock | `crates/mlc-ui-state/src/providers.rs`, `mock/providers.rs` (new) |
| U2 | the API keys & search page | `crates/mlc-ui-app/src/app/providers.rs` |
| U3 | model picker: efforts, thinking, fast, vendor groups | `crates/mlc-ui-chat/src/chat/composer/picker.rs` |
| U4 | agent dialogs: presets, speed, compaction, key, spawning | `crates/mlc-ui-nav/src/{forms,dialogs}.rs` |
| U5 | children under parents | `crates/mlc-ui-nav/src/agents/{model,row}.rs` |
| U6 | Fire button, dialog, Fired filter, stats | `crates/mlc-ui-nav/src/agents/{toolbar,review}.rs`, `crates/mlc-ui-chat/src/inspector.rs` |
| U7 | `/compact`, compaction notices, saved tokens | `crates/mlc-ui-chat/src/chat/composer/{assist,suggestions}.rs`, `parts.rs` (only the context notice) |
| Z1 | integrate: build, clippy, tests, live proof | anything, last |
| Z2 | docs | `docs/ARCHITECTURE.md`, `docs/DECISIONS.md` (from 200), `README.md`, `CLAUDE.md`, this file |

## 15. Rules for agents

1. Edit only the files your package owns. Everything else is read-only: put the exact diff and the reason into
   `contract_requests` and design around it.
2. No state-changing git commands. `cargo check|test|clippy -p <crate>` only; never `--workspace`, never `cargo clean`.
   Use the `CARGO_TARGET_DIR` your brief gives you.
3. Tests use a temp `MLC_HOME`; never touch the real data directory, real sockets or running processes; never read the
   user's shell files except through the code under test with a temp `HOME`; never print or log a key.
4. Untrusted input (provider responses, web pages, JSON, files) never panics; sizes are bounded.
5. Write the tests that protect real risk (wire shapes, security rules, parsing edge cases, a regression you fixed): no
   tests that restate the code.
6. Replace every stub of your package; leave no `todo!()`; remove `#[allow(dead_code)]` you no longer need.
7. Keep `cargo clippy -p <your crates> --all-targets` free of warnings.
8. Final message: the JSON report required by the schema; say what is real and what is not.

## 16. Where the implementation differs from the first draft

Each item is corrected in its own section; this is the list in one place.

* **Intelligence in `ModelCaps`** (§4): only direct-provider and Anthropic-API model lists carry it. The daemon resolves
  a preset from the table and the guess itself, but the agent dialogs' "default for this model" hint reads
  `caps.intelligence` and says "unknown" for OpenRouter, ChatGPT, xAI and Claude Code models. Known gap.
* **OpenRouter `reasoning.exclude`** is not sent (§5).
* **Caching** (§9.1): `prompt_cache_key` goes out only on the ChatGPT backend; xAI and direct providers cache by prefix
  on their own; no direct OpenAI-style provider has a fast tier (§5).
* **Basic prompt** is about 700 tokens, not 350 to 600 (§7.1).
* **Guard** (§7.1): a repeated call is refused the third time in a row (there is no nudge before the refusal; the
  nudge is for a call that failed twice); Moderate's step budget is 32 and High's is unchanged; "commit checkpoints"
  and "a final summary" are prompt rules, not checks.
* **Claude Code agents** (§7.2) get the preset's prompt and the compaction threshold, not the guard, and no preset
  tool exclusions; they record no `AgentStats` (§11).
* **Spawning** (§8): `may_spawn` is not read by the agent crate; forbidden and depth-limited agents keep the tools and
  are refused at the call.
* **`agents.compaction.model`** (§9.3) is read but not used: summaries are written by the agent's own model.
* **`SummarizeAgent`** (§9.5) is refused for Claude Code agents and for offline agents.
* **Tokens saved** (§9.7) shows in the inspector, not in the composer.
* **Web** (§10): a Quota or Unauthorized answer moves a call to the other configured backend once; the plain fetch only
  connects to ports 443 and 8443 and pins the checked addresses; `search.fetch` turns `web_fetch` off.
* **Key resolution** (§6.2): a pinned slot that is missing is an error; shell files are not read by a daemon that does
  not use the real data directory.
* **Catalog refresh** (§4): only the model list is fetched; the provider list is compiled in; `catalog.refresh = "off"`
  also skips the cache.
* **Marks** (§13): 56 logos are vendored; the tile and wordmark logos were dropped.
* **Where tuning lives**: `AgentTuning` is persisted with the agent's spec (`AgentSpec::tuning`); the
  `settings::agent_tuning` key helper in `mlc-protocol` is not used. `agent.<id>.meta`, `.summary`, `.summarize_next` and
  `.spawn_result` are settings keys.
* **CLI help**: `mlc agent spawn -p` accepts every provider id (`openrouter`, `hosted:<slug>`, a catalog slug), but its
  help text still lists only the older names and its `--effort` help says `low | medium | high`.
* **Live proof** (§1.6) is not part of the tests.
