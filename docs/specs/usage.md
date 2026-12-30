# Usage: limits of subscriptions, dollars on API keys

**Built and in use:** everything here. **Not checked against the real providers, and what is missing:** §6.

The code cites the section numbers. Where a paragraph "As built" says something else than the text before it, "As built" is right.

```sh
mlc usage
mlc usage cap set --agent @wid 5
mlc usage pause on --at 80
mlc usage resume @wid
mlc usage cancel @wid
mlc usage refresh
```

## 1. What the owner gets

* **Subscriptions** (Claude Code through the `claude` CLI, the ChatGPT sign-in, Grok through the `grok` CLI) show **windows**: "Claude · 5-hour 42%
  · resets 2:00 pm", "weekly 90% · resets Fri 2:00 pm". **API keys** show tokens and dollars ("$1.24 of $5.00").
  Without any data: "N turns in the last 5 h (estimate)". Tokens stay in a tooltip.
* **Wait for the reset.** When a provider says "limit reached, resets at T", the agent goes to **Waiting until T**
  (a visible state, not an error), messages sent to it queue, and at T it resumes by itself. **Resume now** and
  **Cancel** are one click away (hold bar above the composer, `mlc usage resume|cancel`).
* **Dollar caps** for API-metered agents: per agent, per swarm (a spawn tree), and a default. Reaching one stops the
  agent with a notice saying why ("Stopped at its $5.00 cap: $5.03 spent"); raising the cap and Resume continues.
* **Pause on warning** for subscription agents (off by default): new work for that account waits for the window's
  reset once it reaches the warning level or a set percentage.

## 2. What the providers say (seen with claude 2.1.353)

* `claude -p --output-format stream-json --verbose` emits `{"type":"rate_limit_event", ...}` between `assistant`
  and `result`. Fields: `status` (seen: `allowed`; expected `allowed_warning`, `rejected`), `rateLimitType`
  (`five_hour`, `seven_day`, maybe `seven_day_opus`/`seven_day_sonnet`), `resetsAt` (unix seconds), and
  `unifiedWindows.{five_hour,seven_day}` each with `utilization` (0..1), `status`, `resetsAt`. A real percentage
  exists. `result` has `total_cost_usd` (list price; meaningless for a subscription); `system/init` has
  `apiKeySource` (`none` = subscription login). Parse leniently: missing or unknown fields give `Unknown`.
* ChatGPT backend: `x-codex-primary-used-percent`, `-window-minutes`, `-reset-at` (and `secondary-`) response
  headers, and a `codex.rate_limits` SSE event (window 300 min = 5-hour, 10080 = weekly). Undocumented: lenient.
* OpenRouter: `usage.cost` in the final chunk (dollars, provider-reported); `X-RateLimit-Reset` (epoch ms) on 429.
* Never parse, keep or log session ids, `uuid`, `credential_expires_at`, OAuth tokens, or key values.

As built (the Claude items come from the CLI SDK documentation read while building, not from a live run):
* Only the top-level `status` means requests are refused. A window that says `rejected` while the top level allows
  is covered by extra usage and reads as Warning. `overageStatus` is not read.
* `utilization` can pass 1; the percentage is clamped to 100.
* `unifiedWindows` is absent for an API key, Bedrock and Vertex.
* `rate_limit_event` is sent only when a window moves, so the mapper keeps the latest windows and sends them again
  before an error `result` while they still say "limit reached".
* `total_cost_usd` and `modelUsage` are running totals per process; `model_usage_since_last_result` is the share of
  one result. Dollars are taken only from a session on an API key (`apiKeySource` other than `none`).
* A refusal's text is never parsed for a limit: only the meters and the error kinds decide.
* ChatGPT: the backend sends no status, so a window at 90 % or more is Warning (`CODEX_WARNING_PCT`) and a served
  response is never Rejected (bought credits carry on past 100 %; a refusal is a 429 with the reset). Only the
  account's own `x-codex-*` header family is read: a model with a limit of its own sends a second family that would
  otherwise pause every ChatGPT agent. A reset more than 8 days ahead is not believed.
* OpenRouter: on a BYOK request `usage.cost` is only OpenRouter's fee, so `cost_details.upstream_inference_cost` is
  added.

## 3. Contract: `mlc_protocol::usage`

```rust
#[serde(rename_all = "snake_case")] pub enum LimitStatus { Allowed, Warning, Rejected, #[serde(other)] Unknown }
pub struct UsageWindow {
    pub id: String,              // "five_hour" | "seven_day" | "seven_day_opus" | "primary" | "secondary" | …
    pub label: String,           // "5-hour", "weekly"
    #[serde(default)] pub used_pct: Option<f32>,   // 0..=100, normalised in ONE helper (`pct_from_fraction`, `pct_from_percent`)
    pub status: LimitStatus,
    #[serde(default)] pub resets_at_ms: Option<u64>,
    #[serde(default)] pub window_minutes: Option<u32>,
    #[serde(default)] pub binding: bool,           // the window the provider says is the limiting one
}
#[serde(rename_all = "snake_case")] pub enum CostSource { Provider, Estimate, None }
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UsageMeter {
    Metered { input_tokens: u64, output_tokens: u64, cached_tokens: u64,
              #[serde(default)] spent_micro_usd: Option<u64>, cost_source: CostSource,
              #[serde(default)] credits_left_micro_usd: Option<u64>, #[serde(default)] credit_limit_micro_usd: Option<u64> },
    Windows { windows: Vec<UsageWindow> },
    Unknown { turns_5h: u32, #[serde(default)] note: Option<String> },
}
#[serde(rename_all = "snake_case")] pub enum MeterSource { Stream, Headers, Endpoint, Estimate }
pub struct UsageReport { pub provider: ProviderId, pub account: String /* "subscription" or key slot */,
                         pub meter: UsageMeter, pub source: MeterSource, pub observed_ms: u64 }
/// Money is micro-dollars (u64) everywhere; no floats in AgentMeta (it derives Eq).
pub struct AgentSpend { pub micro_usd: u64, pub estimated: bool, pub turns: u32 }
#[serde(rename_all = "snake_case")] pub enum HoldReason { LimitReached, PauseOnWarning, SpendCap, Other }
pub struct UsageHold {
    pub provider: ProviderId, pub account: String, pub reason: HoldReason,
    #[serde(default)] pub window: Option<String>,      // window label ("5-hour")
    pub since_ms: u64,
    #[serde(default)] pub until_ms: Option<u64>,       // None: no reset time (a cap): only Resume/raise continues
    #[serde(default)] pub queued: Vec<MessageId>,      // bounded (64)
    #[serde(default)] pub rehold_count: u8,
    #[serde(default)] pub note: Option<String>,        // "Stopped at its $5.00 cap: $5.03 spent"
}
#[serde(rename_all = "snake_case")] pub enum CapScope { Default, Agent(AgentId), Swarm(AgentId) }
pub struct SpendCaps { pub default_micro_usd: Option<u64>, pub agents: BTreeMap<AgentId, u64>, pub swarms: BTreeMap<AgentId, u64> }
pub struct AgentUsage { pub agent: AgentId, pub spend: AgentSpend, #[serde(default)] pub hold: Option<UsageHold>,
                        #[serde(default)] pub cap_micro_usd: Option<u64> }
pub struct UsageStatus { pub providers: Vec<UsageReport>, pub agents: Vec<AgentUsage>, pub caps: SpendCaps,
                         pub pause_on_warning: bool, pub pause_at_pct: Option<u8> }
pub fn format_usd(micro: u64) -> String;   // "$1.24", "$0.003"
pub fn parse_usd(s: &str) -> Option<u64>;  // "$5", "5.00", "0.5" → micro-dollars
```

* `AgentMeta` has `#[serde(default, skip_serializing_if = "Option::is_none")] hold: Option<UsageHold>` and
  `#[serde(default, skip_serializing_if = "AgentSpend::is_zero")] spend: AgentSpend`. Every `AgentUpserted`
  carries `AgentMeta`.
* `mlc_llm::ChatEvent::Meter(UsageMeter)` and `mlc_llm::AgentEvent::Meter(UsageMeter)`.
* Requests: `UsageStatus { #[serde(default)] agent: Option<AgentId> }`,
  `RefreshUsage { #[serde(default)] provider: Option<ProviderId> }`, `ResumeHold { agent: Option<AgentId>, provider:
  Option<ProviderId> }`, `CancelHold { agent, provider }` (same shape), `SetSpendCap { scope: CapScope, micro_usd:
  Option<u64> }` (None clears), `SetPauseOnWarning { on: bool, at_pct: Option<u8> }`. Answers: `Response::Usage(UsageStatus)`
  (UsageStatus, RefreshUsage) or `Ok`.
* `Event::UsageChanged(UsageReport)`, `category()` None. **Sent only to connections whose Hello caps include
  `usage.v1`** (an older client would disconnect on an unknown variant).
* `caps::USAGE_V1 = "usage.v1"` in `DAEMON`, `UI_WANTS`, `CLI_WANTS`, with `describe()`.
* Settings keys (`usage::settings`): `usage.caps` (JSON SpendCaps), `usage.pause_on_warning` (bool),
  `usage.pause_at_pct` (u8), `usage.hold.<provider>.<account>` (JSON UsageHold for provider-wide holds).
* `mlc-agent` `AgentEnv`: `record_meter(ctx, UsageMeter)`, `limit_reached(ctx, HoldRequest{provider,
  until_ms, window, reason}) `, `spend_check(ctx) -> Option<String>`.

As built:
* Constants in `mlc_protocol::usage`: `SUBSCRIPTION` ("subscription"), `HOLD_AFTER_MS` 120 s, `RESUME_SLACK_MS` 60 s,
  `RESUME_STAGGER_MS` 2 s, `CLOCK_POLL_MS` 30 s, `MAX_AUTO_REHOLDS` 3, `MAX_QUEUED` 64, `TURNS_WINDOW_MS` 5 h,
  `RESUMED_NOTICE`. Helpers: `window_label`, `pct_from_fraction` / `pct_from_percent`, `LimitStatus::from_provider`
  (lenient words), `severity` and `label`, `UsageMeter::windows` / `binding_window` / `rejected_until_ms`,
  `AgentSpend::label`, `UsageHold::new` / `queue` / `auto_resumes` / `resume_at_ms` / `is_due`, `cap_notice`,
  `SpendCaps::from_setting` / `get` / `set` / `agent_cap`.
* Decoding is lenient: an unknown hold reason is `Other`, an unknown cost source `None`, an unknown status `Unknown`.
* `Event::UsageChanged` goes to a connection whose Hello lists `usage.v1` in its caps or its wants.
* `mlc-client`: `provides_usage()`, `USAGE_TOO_OLD` (the "daemon too old" text) and `usage_status`,
  `refresh_usage`, `resume_hold`, `cancel_hold`, `set_spend_cap`, `set_pause_on_warning`.
* Daemon-internal settings: `usage.parked.<agent>` (the parked deliveries) and `usage.continue.<agent>` (a turn
  owed at the resume). The account of a Claude Code session on an API key is `api-key`; its dollars count there.

## 4. Behaviour

* **Long limit = hold.** In the chat loop a `RateLimited` whose `retry_after_ms` is over 120 s, or a `Rejected` meter
  seen this turn, ends the turn Complete with a notice ("Paused: Claude's 5-hour limit. Resumes at 2:00 pm.") and calls
  `limit_reached`; no retries are burned. After a short hint it tries again. Claude Code: `TurnDone{error}`
  after a `Rejected` meter in the same turn becomes a hold, not Failed. Partial output is kept.
* **Holds live in the daemon.** A limit hold is per provider+account (all subscription agents on that login pause
  together) and is mirrored on each affected agent's `AgentMeta.hold`; a cap hold is per agent. A held agent's
  deliveries are parked (`queued`, bounded 64) with one system notice; nothing fails.
* **Timer.** One task polls the wall clock at least every 30 s (macOS monotonic time stops during sleep: never one
  long sleep until T). At `until + 60 s` (at `until` when mlcd chose the time itself, `HoldReason::Other`) holds resume, staggered 2 s per agent, posting "The limit reset; continuing."
  and redelivering queued messages in order. Holds are re-armed at mlcd start and resume at once if T passed. A
  provider that rejects again re-holds; after 3 automatic re-holds the agent waits for the owner. Quiesce wins over
  resume (resume is deferred while quiesced; messages kept meanwhile are handed over at `Resume`). A 7-day reset still resumes by itself.
* **ResumeHold** clears and resumes now (re-holds if the provider still rejects). **CancelHold** clears the hold and
  the auto-continue; queued messages stay posted but are not delivered.
* **ClearRoom** of a held agent keeps the hold, but the stopped turn is not continued and the erased messages are no
  longer queued; what waits from another room is still delivered.
* **Spend.** Per agent: provider cost when reported, else catalog `ModelPrice` × tokens (`estimated = true`).
  Subscription sessions record no dollars (the CLI's `total_cost_usd` is list price; not shown). `spend_check` runs
  before each model step; over the cap → a SpendCap hold with no T. Swarm = the spawn-tree root plus descendants.
* **Unknown meter**: a ring of turn timestamps per provider+account gives `turns_5h`; Claude Code turns count too.
* **Asking.** Meters come with the turns. A subscription that can say what is used without spending any of it is asked as well
  (`Backend::usage`, `mlc-daemon/src/usage/ask.rs`): every 10 minutes, after a sign-in and on RefreshUsage. ChatGPT: `/wham/usage`, the one
  `codex` asks for its `/status`. Grok: `_x.ai/billing` of its CLI (`specs/grok.md` §5). Claude is not asked: its numbers come with every turn, and no documented way asks for them.
  One question at a time per subscription: two programs that renew the same sign-in at once can lose it.
  OpenRouter's `/key` is asked on RefreshUsage.

As built:
* A `Rejected` meter alone does not end a turn: it makes the next refusal of a request (a `RateLimited` with any hint,
  or an HTTP 429) a hold until the latest reset of the windows at their limit. A hint of exactly 120 s is still
  retried; only a longer one holds. Claude Code: an error `TurnDone` after a `Rejected` meter becomes the hold.
* Claude Code's `spend_check` runs once per turn, before the session is started (the CLI's steps are its own).
* A re-hold is a limit hold placed within 30 minutes of a hold resuming by itself; the count resets after that.
* An agent that is offline at the resume keeps its owed turn and parked messages and continues when it comes online
  ("Back online; continuing where the limit stopped it.").
* `ResumeHold` naming an agent whose hold is the account's acts on the whole account. Resuming an agent that is still
  over its cap is refused ("… is still over its cap (…): raise the cap first, then resume it"). The owner's resume posts
  "Resumed; continuing.".
* Turns for the estimate are counted when an agent goes from not busy to busy.
* The book of reports is in memory (asked again after a start, or rebuilt from the next turns); holds, caps, spend and parked messages are stored.
* Spend: pricing waits at most 3 s for the model's price; tokens × price is used only when no `Metered` meter came
  that turn.
* The timer task starts with the socket server (`server::accept_loop`).
* Pause on warning: for subscription accounts, a window whose reset is ahead pauses new work when it reaches the set
  percentage (when the window has one) or else its Warning status. A pause the owner resumed is not placed again
  before that window's reset. Turning the setting off resumes the paused accounts. `SetPauseOnWarning` refuses a
  threshold outside 1..=100.
* `SetSpendCap` in mlcd accepts $0; the UI and the CLI refuse it before sending. Setting or removing a cap checks
  every agent that pays per token at once (removing one can bring a lower default or swarm cap into force).

## 5. Surfaces

* Status bar: the active chat's provider meter (binding window, held state, dollars, or the estimate); click opens
  Settings → Usage. Settings → Usage: live limits per account, cost per provider and per agent (provider vs estimate),
  caps editor, pause-on-warning toggle and threshold.
* Agent header: "<name> · waiting for Claude's 5-hour limit · resumes at 2:00 pm". Hold bar in the BusyLine slot (never
  both at once) with Resume now / Cancel, or "Stopped at its $5.00 cap" with Raise cap… / Cancel. Sidebar: held
  agents show the Waiting dot, not Error.
* CLI: `mlc usage`, `mlc usage resume|cancel [<agent>|--provider P]`, `mlc usage cap set (--default|--agent A|--swarm
  A) <$|none>`, `mlc usage refresh [P]`, `mlc usage pause (on [--at N]|off)`; `mlc agent ls` shows "waiting until
  14:00". A daemon without `usage.v1` gets a clear "daemon too old" message.

As built:
* Status bar: the active chat's provider and agent, first a hold ("Claude: limit reached · resumes 2:00 pm"), then the
  binding window with a small bar ("Claude · weekly 90% · resets Fri 2:00 pm"), dollars ("xAI · $1.24 of $5.00
  (est.)"), else the estimate; every meter and the tokens in its tooltip. Without `usage.v1` it shows tokens as before.
* Hold bar: "Waiting for Claude's 5-hour limit · resumes at 2:00 pm (in 1 h 12 m)" with Resume now / Cancel; at a cap
  Raise cap… / Cancel, with a small editor whose suggestion is the largest of 2 × the cap, spent + $1 and $5. Its
  words redraw when they change (a countdown's minute), not every frame. Held agents show as Waiting in the sidebar
  and on forum posts.
* Settings → Usage has two halves: Limits (agents that wait, each account's meter with bars and local reset times,
  pause on warning) and Cost & caps (dollars per provider and per agent, provider figure or estimate; the default,
  agent and swarm caps typed in dollars, empty removes). A click on the status bar's usage item opens it.
* CLI times are 24-hour local times. `mlc status` has one usage line per subscription account ("● Claude: 5-hour 42%
  (resets 14:00), weekly 90% near the limit (resets Fri 09:00)") with the agents waiting on it, and one for the other
  waiting agents; `mlc agent status` shows a hold as the agent's task.

## 6. Not checked, and missing

Tested only with canned answers, not with the real provider:
* Claude's `allowed_warning` and `rejected` events, and the error text of the `result` at a real limit.
* ChatGPT's `x-codex-*` headers and `codex.rate_limits` event against the live backend.
* ChatGPT's `/wham/usage` and Grok's `_x.ai/billing` with every plan: the shapes are those their own programs read.
* OpenRouter's `is_byok` / `upstream_inference_cost` on a real BYOK request.
* A 7-day hold resuming by itself across a Mac sleep (the timer is tested with a moved clock).

Missing or wrong today:
* A Claude Code agent on an API key that hits a limit is held on the subscription account, which also holds the
  subscription's agents; its dollars already go to `api-key`.
* mlcd accepts a $0 cap (§4).
