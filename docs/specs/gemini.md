# Gemini without API keys: Google sign-in and ADK agents

**Built and in use:** the sign-in provider `google-cloud` (Part 1), ADK agents `google-adk` (Part 2), turning the Vertex AI API on (§17).

**Tests** use a fake sign-in, fake servers and a fake runner; they never call Google.

**Planned, no code yet:** §12.

The code cites the section numbers and the decisions G1 to G24.

## 0. What it is

Gemini with the Google sign-in of this Mac instead of an API key. `agents-cli login -i` or `gcloud auth application-default login` write
Application Default Credentials (ADC), and Malachite uses them. Two providers:

1. **`hosted:google-cloud`**, "Google Cloud (signed in)": Vertex AI with the person's OAuth credentials, a project and a location. Same wire format
   as the key rows `google-ai-studio` (key `AIza…`) and `google-vertex` (Vertex AI Express, key `AQ.…`), which stay.
2. **`hosted:google-adk`**: the agent is run by Google's Agent Development Kit, the way `mlc-claude-code` runs one with the `claude` CLI.
   Same rooms, same tools, same policy.

```sh
mlc keys ls                                       # is a sign-in there
mlc providers show google-cloud                   # sign-in, project, location
mlc providers set google-cloud location global
mlc adk status                                    # is the ADK runtime installed
```

`mlc adk install` installs the runtime. Only a person runs it.

## 1. Facts about Google's side

* 429 on pay-as-you-go: "Resource exhausted, please try again later". Google asks for truncated exponential backoff and the global
  endpoint. https://docs.cloud.google.com/vertex-ai/generative-ai/docs/provisioned-throughput/error-code-429
* Model list: `GET https://{host}/v1beta1/publishers/google/models` (v1 has only `get`), `pageSize`, `nextPageToken`,
  `publisherModels[]`; needs the user project header.
  https://docs.cloud.google.com/vertex-ai/docs/reference/rest/v1beta1/publishers.models/list
* ADK API server: `POST /apps/{app}/users/{user}/sessions`, `POST /run_sse` with `appName, userId, sessionId,
  newMessage{role, parts}, streaming`; events are `data:` lines with `content.parts` (`text`, `functionCall`,
  `functionResponse`), `author`, `invocationId`, `actions`. Cancelling a run is not documented.
  https://adk.dev/runtime/api-server/index.md
* ADK on Google Cloud: `GOOGLE_CLOUD_PROJECT`, `GOOGLE_CLOUD_LOCATION`, `GOOGLE_GENAI_USE_ENTERPRISE=True` (older releases read
  `GOOGLE_GENAI_USE_VERTEXAI`). https://adk.dev/agents/models/google-gemini/index.md

Google's docs moved to `docs.cloud.google.com`; some pages are titled "Gemini Enterprise Agent Platform". The API host
is still `aiplatform.googleapis.com`.

## Part 1: the Google sign-in provider

### 2. Provider id and catalog row

* `ProviderId::Hosted("google-cloud")`, shown "Google Cloud (signed in)". No new `ProviderId` variant (G1).
* A row in `crates/mlc-protocol/data/providers/extra.json`:
  `slug: google-cloud`, kind `chat`, `logo: google`, `vendor_ids: ["google"]`, `key_env: []`,
  `direct: {base_url: "https://aiplatform.googleapis.com/v1", api: gemini_generate_content, auth: bearer,
  chat_path: "/projects/{project}/locations/{location}/publishers/google/models/{model}:streamGenerateContent?alt=sse",
  dialect: gemini_thinking, docs_url: <locations page>}`, and a new optional field `credentials: "google_adc"`.
* `ProviderEntry::credentials: Option<String>` says "this row signs in with Google ADC, not a key".
* The row has no key slots. `SetKey` on it is refused: "Google Cloud uses your Google sign-in, not a key. Run
  `agents-cli login -i` or `gcloud auth application-default login`."
* `ProviderKeys` for it: no slots, `signin_available: true`. `Reach::Subscription` (the existing "a sign-in" value),
  so old UIs still parse it (G2).

### 3. Credentials (`crates/mlc-auth/src/google_adc.rs`)

**Where the file comes from** (`AdcSource::resolve`, the one place that decides; G3):

1. `MLC_GOOGLE_ADC=<path>`: an explicit file. Honored always. Tests use it with a fake file.
2. If `MLC_HOME` is set and `MLC_SHELL_HOME` is not: nothing more. The provider is signed out. A test never reads
   the developer's real Google sign-in.
3. `GOOGLE_APPLICATION_CREDENTIALS` from the daemon's environment, then the same name as a literal `export` in the
   shell files (`shellenv::scan`, so a launchd-started mlcd still sees it).
4. `<shell home>/.config/gcloud/application_default_credentials.json`, where shell home is
   `AuthManager::shell_home()`.

**What is read.** Only `type: authorized_user` (G4). `service_account`, `external_account` and
`impersonated_service_account` are refused with a sentence: "Malachite signs in with a user account. This file is
a <type>; run `gcloud auth application-default login` or `agents-cli login -i`." Fields used: `client_id`,
`client_secret`, `refresh_token`, `quota_project_id`, `account`, `universe_domain` (only `googleapis.com` accepted). The file must be a regular file, at most 64 KiB, not a symlink out of the home directory, UTF-8 JSON.

**Secrets.** `AdcFile` and `AccessToken` implement `Debug` as `<redacted>` for every secret. No secret is logged,
put in an error, written to disk or sent to the UI. Errors from the token endpoint go through `redact` with the
refresh token, client secret and access token. Malachite never writes the ADC file (G5).

**Refresh.** `POST https://oauth2.googleapis.com/token`, form body `grant_type=refresh_token`, `client_id`,
`client_secret`, `refresh_token`. No redirects followed. 15 s timeout. The answer gives `access_token`,
`expires_in`, maybe `id_token` and `scope`.

* The access token is cached in memory only, refreshed 120 s before expiry, single-flight (same rule as
  `AuthManager::access_token`).
* Before a refresh the file's (mtime, size, inode) is compared with the cached read. A changed file is re-read. So a
  new login works without restarting mlcd.
* `invalid_grant` (revoked or expired refresh token): re-read the file once; if it is unchanged, the state is
  "Signed out: your Google sign-in expired."
* `force_refresh(rejected_token)` (already on `AuthManager`) drops a token that Vertex answered with 401.
* Token URL override `MLC_GOOGLE_TOKEN_URL`: honored only when `MLC_HOME` is set, and only `http://127.0.0.1` /
  `localhost` or https. Tests run a fake token endpoint with it (G6).

**Who is signed in.** The label is "signed in as <email> · project <p>". The email comes from the `email` claim of
the `id_token` in the refresh answer (decoded, not verified: display only, it came over TLS from Google), else the
file's `account` when not empty, else "Google account". The email is kept in memory only.

**Project.** In order: the setting `providers.google-cloud.project`, `GOOGLE_CLOUD_PROJECT` (environment, then shell
files), the file's `quota_project_id`. None: state Error "No Google Cloud project. Set one with `mlc providers set
google-cloud project <id>`, or run `gcloud auth application-default set-quota-project <id>`." The quota project sent
in `x-goog-user-project` is `quota_project_id` when present, else the chosen project.

**API on `AuthManager`**: `google_adc() -> GoogleAdc` (cheap clone), with
`GoogleAdc::credential() -> Result<GoogleCredential, AuthError>` (`token`, `project`, `quota_project`, `account`
label; `Debug` redacted), `status() -> AuthState` (no network: `SignedIn { account: Some("you@x · project p"),
expires_ms }`, `SignedOut`, or `Error { message }`), `source_path() -> Option<PathBuf>` (for the ADK child, §9).
`credential_slot(&Hosted("google-cloud"), _)` returns `Credential { token, account_id: Some(project), kind: OAuth }`
so existing call sites work unchanged.

### 4. Calling Vertex AI (mlc-providers)

`crates/mlc-providers/src/gemini/vertex.rs`, with hooks in `gemini.rs`.

* `GeminiChat` has a target: `Target::ApiKey` or `Target::Vertex { location, fallback_location }` chosen
  by `entry.credentials == Some("google_adc")`. All encoding and decoding stays shared: `build_body`, `GeminiMapper`,
  `SigStore`, `MediaCollector`, thinking, image models (G7).
* URL: `{base}` from the row, or the setting `providers.google-cloud.base_url` (https, or http to this machine).
  For location `global` the host is `aiplatform.googleapis.com`; for a region `r` it is `r-aiplatform.googleapis.com`.
  `{project}` and `{location}` are filled in `chat_path`. Headers: `Authorization: Bearer <token>`,
  `x-goog-user-project: <quota project>`, `Accept: text/event-stream`.
* Location: the setting `providers.google-cloud.location`, else `GOOGLE_CLOUD_LOCATION`, else `global` (G8).
  Fallback location: setting `providers.google-cloud.fallback_location`, default `us-central1`. A 404 whose message
  says the model is not found or not served in `global` is retried once at the fallback, and the model id is
  remembered for 1 hour as "regional" so later calls go there directly.
* **429 retries** (G9). For this target, and also the two key rows (they share the code): up to 3 retries before
  the first byte of the stream. Wait = `Retry-After` or Google's `RetryInfo.retryDelay` when given, else truncated
  exponential backoff 2 s, 4 s, 8 s with ±25 % jitter. If the next wait would pass 45 s in total, stop and return
  `LlmError::RateLimited { retry_after_ms }`, so the agent loop's own retries (`RATE_RETRIES`, usage holds) take over.
  A stream that already sent text is never retried. Each retry is a `tracing::debug!` with the model and the wait,
  never the token.
* **401**: `force_refresh` and one retry. A second 401 is `Unauthorized` "Your Google sign-in was refused. Run
  `agents-cli login -i` again."
* **Errors in plain English** (`vertex.rs::map_vertex_error`, before the shared mapper):
  * 403 `SERVICE_DISABLED` / "has not been used in project … or it is disabled": "The Vertex AI API is off in
    project <p>. Turn it on: https://console.cloud.google.com/apis/library/aiplatform.googleapis.com?project=<p>".
    Use the service name Google gives in `ErrorInfo.metadata.service` when present.
  * 403 `USER_PROJECT_DENIED` or a missing `serviceusage.services.use`: "Your account may not bill project <p>.
    Ask for the Service Usage Consumer role, or pick another project."
  * 403 `IAM_PERMISSION_DENIED` / `aiplatform.endpoints.predict`: "Your account lacks the Vertex AI User role
    (roles/aiplatform.user) in project <p>."
  * 403 billing disabled: "Billing is off for project <p>."
  * 404 model: "`<m>` is not available in <location> for project <p>." plus the known list.
  * 429: as above; the final message says "Google's shared capacity is busy (429). Malachite retried N times."
  * Project numbers stay masked; the project id chosen by the owner is shown.
* **Model list** (G10): `GET https://aiplatform.googleapis.com/v1beta1/publishers/google/models?pageSize=200`
  with the bearer and `x-goog-user-project`, pages followed (≤ 10). If the global host refuses, the fallback region's
  host. Keep ids that start with `gemini-` (strip `publishers/google/models/`); drop `-tts`, embedding and live-only
  ids; `imagen-*` and `veo-*` are left out (they use `:predict`, not `generateContent`). Caps and intelligence from the
  catalog `Matcher` as for the key rows; image models (`*-image*`, including newer Nano Banana ids) get output
  modalities text+image, no tools. On failure: the curated `VERTEX_MODELS` (in `vertex.rs`), never an empty list for a signed-in provider. Cached 5 minutes; failures not cached.
* `TestKey` on this row becomes "test sign-in": one refresh plus `POST …/models/<first model>:countTokens` (free).
  The result is shown, not stored on a slot.

### 5. Daemon wiring (mlc-daemon)

* `backends.rs`: register `GeminiChat` for `hosted:google-cloud` when `google_adc().status()` is `SignedIn`, not when
  a key exists. Re-check on `ProviderChanged`, on `ListProviders`, and every 5 minutes (the file may appear after a
  login). Registering is cheap; no network at registration.
* Auth status (`mlc keys ls`, `mlc providers ls`, the UI provider page): `AuthState::SignedIn { account:
  "you@x · project p" }`; `SignedOut` with detail "Sign in with `agents-cli login -i` or `gcloud auth
  application-default login`"; `Error { message }` for a bad file, no project, or an expired grant.
* `capabilities.rs` preference (G11), `helper_tier`: 0 = a Google Flash model on `google-cloud`; 1 = on
  `google-vertex` or `google-ai-studio`; 2 = Google through OpenRouter; then the rest (`docs/specs/capabilities.md` §6). `image_maker` uses the
  same order, so image children go to the signed-in provider first.
* Spawning (`spawn.rs`): `spawn_agent {model: "hosted:google-cloud:gemini-3.1-flash-image"}` works like the key
  rows. A 429 that survived the retries reaches the image child's report as one plain line.
* `mlc providers set google-cloud project|location|fallback_location <value>` writes the settings
  (`SetProviderConfig`).

### 6. UI

* The provider page shows the Google row with the sign-in line and a "Copy sign-in command" button for
  `agents-cli login -i`. No key field. Sorted above the two key rows.
* `provider_mark` uses the existing `GOOGLE_LOGO`.
* Copy follows the rules: no "API key" words on this row.

## Part 2: ADK agents as an agent backend

### 7. What it is

A Malachite agent whose provider is `hosted:google-adk` runs as an ADK `LlmAgent` on a Gemini model through the
same Google sign-in. It lives in its room, sees its category, works in its own working copy, and uses Malachite's
tools only. It is the ADK equivalent of `ClaudeCodeBackend`: one long-lived process per agent, a lease, resume
after an idle stop.

What it is limited to (G12): Malachite's own ADK app, Python ADK, Gemini models of `google-cloud`, one
agent per process, no ADK sub-agents, no built-in Google tools, no code executor, no Live. The owner's own
agents-cli projects and deployed agents: §12.

### 8. Transport: ADK's event stream over stdio (G13)

Choice: the `/run_sse` event format, carried over the process's stdin/stdout by a small runner that drives ADK's
`Runner` directly. Not A2A, and not a TCP `adk api_server`.

Why:

* `/run_sse` events show each `functionCall`, `functionResponse`, text delta and thought. Malachite needs those to
  show tool calls in the room. A2A is task-level: it reports task status and artifacts and hides tool steps; it is
  for calling remote agents.
* `adk api_server` listens on a TCP port with no authentication. Any local process, including another agent's
  shell, could post to it and act as that agent. stdio has no port to reach.
* ADK documents no way to cancel a `/run_sse` run. In our runner, interrupt cancels the asyncio task.
* One process per agent, like `claude -p`. Same lifecycle code in the daemon.

The runner is `malachite_adk_runner.py`, embedded in the `mlc-adk` crate (`include_str!`) and written to
`<data>/adk/runner/` at start (atomic, replaced when its hash changes). It uses `google.adk.runners.Runner`,
`RunConfig(streaming_mode=SSE)` and a `DatabaseSessionService` on SQLite at `<agent dir>/adk/sessions.db`.

**Lines in** (stdin, one JSON object per line):

```json
{"type":"user","text":"…","media":[{"mime":"image/png","data":"<base64>"}]}
{"type":"interrupt"}
```

**Lines out** (stdout):

```json
{"type":"ready","session_id":"…","adk_version":"x.y.z"}
{"type":"event","event":{ /* an ADK Event, as /run_sse sends it */ }}
{"type":"turn_done","error":null}
{"type":"fatal","message":"…"}
```

stderr is ADK's log, kept as a 16 KiB tail for errors; it never reaches the room unfiltered (it can hold paths, not
secrets: ADK does not log tokens).

**Event mapping** (`mlc-adk/src/stream.rs`) to `AgentEvent`:

* `ready` → `SessionStarted { session_id }`.
* `partial: true` text parts → `TextDelta`; `thought: true` parts → `ReasoningDelta`. The final non-partial event
  repeats the text; it is dropped when partials were seen for that turn.
* `functionCall {id, name, args}` → `ToolCall`; `functionResponse {id, response}` → `ToolResult` (`is_error` when
  the response holds `error`).
* `usageMetadata` → `Usage`. `errorCode` / `errorMessage` → `TurnDone { error }`. `turn_done` ends the stream.
* Unknown fields are ignored. A line over 8 MiB or not JSON ends the turn with an error and stops the process.

### 9. Process lifecycle (mlc-adk + daemon)

* Command: `<data>/adk/venv/bin/python -I <data>/adk/runner/malachite_adk_runner.py`, wrapped in the same
  `sandbox-exec` profile as `claude` (write only to the working copy, `<agent dir>/adk/`, the per-task dirs and the
  temp dir). The daemon builds the wrapper argv with `mlc_claude_code::sandbox` and passes it in; `mlc-adk` does not
  depend on `mlc-claude-code` (G14).
* `cwd` = the agent's working copy (`AgentSessionConfig::cwd`). Never the project root.
* Own process group (`process_group(0)`), `tag_env_here(agent_owner, LifetimeKind::Lease, None, Some("adk"))`,
  `report_spawn`. The `mlc mcp` child the runner starts inherits the tag; sub-zero tracks it as a descendant.
* Lease renewed by mlcd while the agent works, as for `claude`. Idle 10 minutes: stop (close stdin, SIGTERM to the
  group after 5 s, SIGKILL after 10 s). The next message starts it again with `MLC_ADK_SESSION=<id>`, which reloads
  the session from SQLite.
* Environment: cleared to a short allow-list (`PATH`, `HOME`, `LANG`, `TMPDIR`), plus `MLC_AGENT_ID`,
  `MLC_DAEMON_SOCKET`, `MLC_BIN` (the `mlc` binary), `MLC_ADK_MODEL`, `MLC_ADK_SESSION`, `MLC_ADK_DB`,
  `MLC_ADK_THINKING` (from `reasoning_effort`), `GOOGLE_GENAI_USE_ENTERPRISE=True`, `GOOGLE_GENAI_USE_VERTEXAI=True`,
  `GOOGLE_CLOUD_PROJECT`, `GOOGLE_CLOUD_LOCATION`, `GOOGLE_APPLICATION_CREDENTIALS=<AdcSource path>`. No API key
  variable is ever passed; `GEMINI_API_KEY` and `GOOGLE_API_KEY` are removed (G15).
* The child reads the ADC file itself through google-auth and refreshes its own tokens. The model cannot read it:
  the agent has no file or shell tool inside the runner (§10), and Malachite's `read_file` is limited to the
  working copy.
* Interrupt: `{"type":"interrupt"}`; after 3 s without `turn_done`, SIGINT to the group.
* Crash: the turn ends with "The ADK runner stopped: <last stderr line>". Three crashes in 10 minutes put the agent
  in an error state with that line.

**Install** (G16). ADK is not bundled. `mlc adk install` (a person's command; agents cannot run it):
`uv venv <data>/adk/venv` and `uv pip install --python <venv> "google-adk[mcp]==<PIN>"`, spawned under sub-zero as
`Bounded` (10 min). `PIN` is one constant in `mlc-adk`. `mlc adk status` prints the venv, ADK version, the runner
hash and the sign-in state. Without the venv the provider state is External "Install the ADK runtime: `mlc adk
install`". The UI shows the same line with a copy button.

### 10. Tools and permissions

* The runner's agent has exactly one toolset: `McpToolset` over stdio, command `$MLC_BIN`, args `mcp --agent
  $MLC_AGENT_ID --socket $MLC_DAEMON_SOCKET`. This is the existing `mlc mcp` bridge (`mlc_claude_code::mcp`).
  `tool_filter` drops `authorize` (G17).
* `ListTools` for an ADK agent returns the internal set (`agent_tool_defs_for(…, external = false)`): rooms,
  messages, VCS tools including `delete_file`, `read_file`, `write_file`, `edit_file`, `bash`, spawn and the rest.
  Each runs inside mlcd through `mlc_agent::invoke_tool_full`, so `mlc-policy` decides every command and write:
  hard-locked commands are denied, Ask goes to the room, writes stay in the working copy. Nothing new to enforce.
* No ADK native tool can bypass that: no code executor, no `google_search`, no file tools in the runner (G12).
  The sandbox is the second wall.
* `capabilities::suppressed` applies as for any agent. Native facts of the ADK backend: none (vision comes from
  the Gemini model's caps, sent as `inlineData` in the user line).
* System prompt: `system_prompt_append` becomes the agent's instruction through a callable `InstructionProvider`,
  because ADK fills `{key}` in instruction strings from session state and Malachite prompts contain braces (G18).
* Effort: `generate_content_config.thinking_config` with `thinking_level` (Gemini 3+) or `thinking_budget` (2.5),
  per the model's caps. Image models are not offered as ADK agents (they have no tools); image work stays with image
  children on `google-cloud`.

### 11. Provider, models, wire

* `ProviderId::Hosted("google-adk")`, label "Google ADK agent". Catalog row in `extra.json`: kind `chat`, no
  `direct`, `credentials: "google_adc"`, and a new optional `agent_backend: "adk"` field on `ProviderEntry`
  (additive). The daemon maps that field to `mlc_adk::AdkBackend` (`Backend::Agent`). `Reach::Cli`.
* `models()` = the chat (non-image) models of `google-cloud`, ids unchanged. The daemon passes the list in; `mlc-adk`
  has no HTTP code.
* Capabilities (G19): `google-signin.v1` (the `google-cloud` row, its settings, the "test sign-in" answer) and
  `adk-agents.v1` (the `google-adk` row and `mlc adk` status).

### 12. Planned, not built

* Bring your own agents-cli project: run its `adk api_server` on a Unix socket or a loopback port with a per-run
  bearer (a small ASGI wrapper), talk `/run_sse`. Its own tools would bypass `mlc-policy`, so it needs an owner
  decision first.
* A2A to an agent deployed on Agent Runtime, as a read-only "consultant" agent in a room.
* ADK sub-agents shown as Malachite children; Live voice; service-account ADC (needs RS256 signing); Malachite's own
  Google OAuth login instead of agents-cli.

## 13. Where the code is

| Part | Crate |
|---|---|
| The two catalog rows, capabilities, setting names | `mlc-protocol` |
| Reading the sign-in, tokens | `mlc-auth` (`google_adc.rs`) |
| Calls, retries, model list, turning the API on | `mlc-providers` (`gemini/vertex.rs`, `gemini/service_usage.rs`) |
| `AdkBackend`, the runner script, the install plan | `mlc-adk` (depends only on `mlc-protocol` and `mlc-llm`) |
| Registration, status, helper order, the sandbox wrapper | `mlc-daemon` (`google.rs`, `adk.rs`, `backends.rs`, `capabilities.rs`) |
| `mlc adk …`, `mlc providers …` | `mlc-cli` |

## 14. Tests

| What | Where |
|---|---|
| Sign-in | `crates/mlc-auth/tests/google_adc.rs` |
| Vertex AI | `crates/mlc-providers/src/gemini/tests_vertex.rs` |
| The provider in mlcd | `crates/mlc-daemon/tests/google_cloud.rs` |
| ADK | `crates/mlc-adk/tests/fake_runner.rs`, `crates/mlc-daemon/tests/adk.rs`, `crates/mlc-cli/tests/adk.rs` |
| The runner itself | `crates/mlc-adk/tests/runner_python.rs`, only with `MLC_ADK_PYTHON_TESTS=1` |

A test uses a fake sign-in file (`MLC_GOOGLE_ADC`) and fake servers (`MLC_GOOGLE_TOKEN_URL`, only under `MLC_HOME`). It never opens the real
`~/.config/gcloud` and never calls Google. No secret is logged or committed; tests search for their fake ones.

## 15. Decisions

* **G1.** The sign-in provider is `Hosted("google-cloud")`; no new `ProviderId` variant (wire compatibility).
* **G2.** Its reach is the existing `Reach::Subscription` ("a sign-in"); old UIs keep working.
* **G3.** ADC is found by `AdcSource::resolve` only: `MLC_GOOGLE_ADC`, then (not under a test `MLC_HOME`)
  `GOOGLE_APPLICATION_CREDENTIALS`, then the gcloud well-known file under the shell home.
* **G4.** It reads `authorized_user` files only; other types are refused with a sentence.
* **G5.** Tokens live in memory only; Malachite never writes or copies the ADC file and never logs a secret from it.
* **G6.** The token URL can be overridden only under `MLC_HOME`, for tests.
* **G7.** One `GeminiChat` serves keys and sign-in; only URL, headers and errors differ.
* **G8.** Location defaults to `global`, with one regional fallback (`us-central1`) for models not served globally.
* **G9.** Gemini 429s are retried up to 3 times within 45 s before the first byte, honoring Google's delay; longer
  waits go to the agent loop's existing handling.
* **G10.** The model list is Vertex's `v1beta1` publisher list, filtered to `gemini-*` `generateContent` models,
  with a curated fallback.
* **G11.** Google models prefer the signed-in provider, then the key rows, then OpenRouter, for helpers and images.
* **G12.** It is Malachite's own ADK app: one `LlmAgent`, Malachite tools only, no native ADK tools.
* **G13.** Transport is ADK's `/run_sse` event format over stdio through a Malachite runner; no TCP server, no A2A.
* **G14.** The ADK process runs in the same `sandbox-exec` profile as `claude`; the daemon supplies the wrapper.
* **G15.** The ADK child gets the ADC path and Google project variables, never an API key variable.
* **G16.** ADK is installed by the person with `mlc adk install` into `<data>/adk/venv` at a pinned version.
* **G17.** Tools reach ADK through the existing `mlc mcp` bridge; `authorize` is filtered out.
* **G18.** The instruction is a callable, so Malachite prompts with braces are not templated by ADK.
* **G19.** Capabilities `google-signin.v1` and `adk-agents.v1`.
* **G20.** `mlc-adk` depends only on `mlc-protocol` and `mlc-llm`; the daemon passes it everything else.
* **G21.** No Malachite-run Google login; the page shows the `agents-cli login -i` command to copy.
* **G22.** The ADK runner's session store is SQLite in the agent's data dir, so an idle stop resumes the conversation.
* **G23.** Express (`google-vertex`) and AI Studio rows stay; nothing migrates automatically.
* **G24.** Bring-your-own ADK projects and A2A wait for an owner decision, because their tools would bypass
  `mlc-policy`.

## 17. Turning the Vertex AI API on for the owner

When a `hosted:google-cloud` call fails with the API-disabled 403 ("The Vertex AI API is off in project p. Turn it on:
<console link>"), the owner can fix it in one step with their own signed-in credential:

* `Request::EnableProviderApi { provider }` (capability `google-enable-api.v1`) answers `Response::ApiEnabled`
  (`keys::ApiEnable`: outcome `done | already_on | permission_denied | billing_needed | not_signed_in | still_working |
  failed`, a sentence, the service and project, and a page link when there is a next step). Only `google-cloud` and
  `google-adk`.
* mlcd (`google::enable_api`, built on `mlc_providers::gemini::service_usage`): `GET …/services/aiplatform.googleapis.com`
  (already `ENABLED` → done), else `POST …:enable` with `x-goog-user-project`, then the operation is read again every
  3 s for up to 2 minutes. 403 → "needs the Service Usage Admin role (`roles/serviceusage.serviceUsageAdmin`)"; billing
  → the billing page. When it is on, the row is rebuilt and announced.
* The Service Usage root is `https://serviceusage.googleapis.com/v1`; `MLC_GOOGLE_SERVICE_USAGE_URL` overrides it
  only under `MLC_HOME` and only to https or loopback http (tests), like the token URL (G6).
* Surfaces: `mlc providers enable-api google-cloud` (asks for confirmation unless `--yes`; 3-minute deadline) and a
  "Turn it on" button under the error on the Google sign-in row (shown when `keys::disabled_api_in` reads the error).
* Only the owner: it is not a tool; `mlc` refuses it when `MLC_AGENT_ID` is set, and `mlc-policy` denies
  `mlc providers enable-api` and `mlc adk install` for agents with an Instead line.
