# Usage that matches how the owner pays (round 3, workstream U)

Status: being built (2026-12-19). Contract for every package. Section numbers are stable.

## 1. What the owner gets

* **Subscriptions** (Claude Code through the `claude` CLI, the ChatGPT sign-in) show **windows**: "Claude · 5-hour 42%
  · resets 2:00 pm", "weekly 90% · resets Fri 2:00 pm". **API keys** show tokens and dollars ("$1.24 of $5.00").
  Without any data: "N turns in the last 5 h (estimate)". Tokens stay in a tooltip.
* **Wait for the reset.** When a provider says "limit reached, resets at T", the agent goes to **Waiting until T**
  (a visible state, not an error), messages sent to it queue, and at T it resumes by itself. **Resume now** and
  **Cancel** are one click away (hold bar above the composer, `mlc usage resume|cancel`).
* **Dollar caps** for API-metered agents: per agent, per swarm (a spawn tree), and a default. Reaching one stops the
  agent with a notice saying why ("Stopped at its $5.00 cap: $5.03 spent"); raising the cap and Resume continues.
* **Pause on warning** for subscription agents (off by default): new work for that account waits for the window's
  reset once it reaches the warning level or a set percentage.

## 2. Facts (spike U0, claude 2.1.353, 2026-12-19)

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

## 3. Contract: `mlc_protocol::usage` (new module, additive; no API_LEVEL bump)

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

* `AgentMeta` gains `#[serde(default, skip_serializing_if = "Option::is_none")] hold: Option<UsageHold>` and
  `#[serde(default, skip_serializing_if = "AgentSpend::is_zero")] spend: AgentSpend`. Every `AgentUpserted` already
  carries `AgentMeta`, so no new AgentState and older clients are unaffected.
* `mlc_llm::ChatEvent::Meter(UsageMeter)` and `mlc_llm::AgentEvent::Meter(UsageMeter)`.
* Requests (append at the end of `Request`): `UsageStatus { #[serde(default)] agent: Option<AgentId> }`,
  `RefreshUsage { #[serde(default)] provider: Option<ProviderId> }`, `ResumeHold { agent: Option<AgentId>, provider:
  Option<ProviderId> }`, `CancelHold { agent, provider }` (same shape), `SetSpendCap { scope: CapScope, micro_usd:
  Option<u64> }` (None clears), `SetPauseOnWarning { on: bool, at_pct: Option<u8> }`. Answers: `Response::Usage(UsageStatus)`
  (UsageStatus, RefreshUsage) or `Ok`.
* `Event::UsageChanged(UsageReport)`, `category()` None. **Sent only to connections whose Hello caps include
  `usage.v1`** (an older client would disconnect on an unknown variant).
* `caps::USAGE_V1 = "usage.v1"` in `DAEMON`, `UI_WANTS`, `CLI_WANTS`, with `describe()`.
* Settings keys (`usage::settings`): `usage.caps` (JSON SpendCaps), `usage.pause_on_warning` (bool),
  `usage.pause_at_pct` (u8), `usage.hold.<provider>.<account>` (JSON UsageHold for provider-wide holds).
* `mlc-agent` `AgentEnv` gains defaults: `record_meter(ctx, UsageMeter)`, `limit_reached(ctx, HoldRequest{provider,
  until_ms, window, reason}) `, `spend_check(ctx) -> Option<String>`.

## 4. Behaviour

* **Long limit = hold.** In the chat loop a `RateLimited` whose `retry_after_ms` is over 120 s, or a `Rejected` meter
  seen this turn, ends the turn Complete with a notice ("Paused: Claude's 5-hour limit. Resumes at 2:00 pm.") and calls
  `limit_reached`; no retries are burned. Short hints keep the round-2 retry policy. Claude Code: `TurnDone{error}`
  after a `Rejected` meter in the same turn becomes a hold, not Failed. Partial output is kept.
* **Holds live in the daemon.** A limit hold is per provider+account (all subscription agents on that login pause
  together) and is mirrored on each affected agent's `AgentMeta.hold`; a cap hold is per agent. A held agent's
  deliveries are parked (`queued`, bounded 64) with one system notice; nothing fails.
* **Timer.** One task polls the wall clock at least every 30 s (macOS monotonic time stops during sleep: never one
  long sleep until T). At `until + 60 s` holds resume, staggered 2 s per agent, posting "The limit reset; continuing."
  and redelivering queued messages in order. Holds are re-armed at mlcd start and resume at once if T passed. A
  provider that rejects again re-holds; after 3 automatic re-holds the agent waits for the owner. Quiesce wins over
  resume (resume is deferred while quiesced). A 7-day reset still resumes by itself (owner decision 3).
* **ResumeHold** clears and resumes now (re-holds if the provider still rejects). **CancelHold** clears the hold and
  the auto-continue; queued messages stay posted but are not delivered.
* **Spend.** Per agent: provider cost when reported, else catalog `ModelPrice` × tokens (`estimated = true`).
  Subscription sessions record no dollars (the CLI's `total_cost_usd` is list price; not shown). `spend_check` runs
  before each model step; over the cap → a SpendCap hold with no T. Swarm = the spawn-tree root plus descendants.
* **Unknown meter**: a ring of turn timestamps per provider+account gives `turns_5h`; Claude Code turns count too.
* No calls to undocumented usage endpoints (`/wham/usage`, CLI control requests); meters come only from what turns
  already return, plus OpenRouter `/key` on RefreshUsage.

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
