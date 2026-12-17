# Spec: Ops panel and Memory panel (Parts 6–7)

Owner's spec (2026-12-17), verbatim below the mapping. It extends `agentic-ui.md` and is built by the same UI agent,
after the memory layer (`memory-retrieval.md`) lands.

## Mapping onto Malachite

- **Usage source:**
  - Per-turn `Part::Usage { input_tokens, output_tokens, cached_tokens }` exists today.
  - The append-only usage log is new: a `usage_events` table in `mlc-store`, written once per model call by mlcd.
    It's idempotent by (message id, call index).
  - It carries provider, model, agent, soul, channel, an optional schedule id, and duration.
- **Cost** = events × the rate table `$MLC_HOME/ops/rates.toml`. A missing rate is "unknown", never $0.
  Aggregates are cached and invalidated by new events or rate edits.
- **Subscription CLIs:** Claude Code runs on the user's subscription, so its tokens have no per-token price.
  They are shown as tokens with cost "subscription", never a dollar figure, and budgets on those agents are token
  budgets (owner decision).
- **Budgets:**
  - Configured in `$MLC_HOME/ops/budgets.toml`. Breaching one pauses the agent or blocks the provider, per
    config.
  - These are dollar and token caps, separate from sub-zero's CPU/RAM budget.
- **Providers / Models:** reuse `AuthStatus` and `Models`, adding health checks and enable/disable. Secrets stay
  in the existing token store and are never rendered.
- **Souls:**
  - They are new: a versioned record (prompt, default model/provider, tags) with provenance (who, when, why).
  - `AgentSpec.system_prompt` becomes the active soul's version.
  - The prompts live in editable files under `$MLC_HOME/souls/`.
- **Memory panel:**
  - It calls the same mlcd handlers as the agent tools, so results match an agent's (tested).
  - The DAG canvas is a new GPUI widget in its own crate, `mlc-ui-memory`, alongside `nav`/`chat`. It clusters
    past a node threshold.

## Spec (verbatim)

TASK (extension): Add two visualization surfaces to the harness UI.
Same constraints as the previous change set: no upfront embedding index,
no new infrastructure, config-driven where noted.

----------------------------------------------------------------------
PART 6 — OBSERVABILITY VIEW: providers, models, usage, costs, souls

Layout: a top-level "Ops" panel with tabs: Providers | Models | Usage |
Costs | Souls.

Providers:
- List every configured provider: name, status (reachable/unreachable/
  no-credentials), masked credential indicator, base URL if custom.
- Health check on demand and on an interval; show last-checked time.
- Enable/disable a provider (persisted).
- Never render secret values; show only a masked indicator + "rotate" hint.

Models:
- Per provider: model list, context window, capability tags
  (tools/vision/etc.), whether it is currently selectable.
- Per model: a rate table (input $/1k, output $/1k, cached $/1k) that is
  editable config. Costs elsewhere are computed from this table.
- Mark which models are pinned/required vs. optional.

Usage:
- Append-only usage log is the source of truth. If the harness does not
  already emit one, add a minimal event: {ts, provider, model, agent,
  soul, channel, tokens_in, tokens_out, cached_tokens, schedule_id?,
  cost_usd, duration_ms}.
- Views: time series (hour/day/week), breakdown by model, provider, agent,
  soul, channel, and schedule. Filter by any of those dimensions.
- Show token totals and cost totals side by side; both are first-class.
- Live-ish refresh; do not recompute history on every render (cache
  aggregates, invalidate on new events).

Costs:
- Cost = usage events × model rate table. Recompute when rates change and
  flag historical cost as "recomputed under current rates" so users are not
  misled.
- Budgets: per-agent, per-channel, and global daily/monthly caps in config.
  On breach: warn in UI, and (configurable) pause the agent or block the
  provider. Never silently continue past a hard cap.
- Cost attribution is the point: every dollar must be traceable to an
  agent, a soul, a channel, and optionally a schedule. Unexplained cost is
  a bug, not a rounding error.

Souls:
- A Soul is an agent identity/persona record. If a Soul record already
  exists in the harness, surface it; if not, define the minimum record:
    id, name, description, system_prompt (editable config), default_model,
    default_provider, tags, created_by, created_at, last_used.
- List view: all souls, which agents currently use each, last used.
- Detail view: edit system prompt, default model/provider, tags.
  Assign a soul to an agent; an agent has exactly one active soul.
- Cost and usage must be attributable per soul (see Usage above).
- Changing a soul is versioned with provenance (who/when/why) so it does
  not silently rewrite historical agent behavior.

----------------------------------------------------------------------
PART 7 — MEMORY VISUALIZATION

Principle: this view is a window into the same fuzzy-first retrieval the
agents use. It must call memory_search / memory_get; it must NOT build a
separate index or a separate copy of the store.

Layout: a "Memory" panel, split view: DAG canvas on the left, detail pane
on the right, search bar on top.

Search bar:
- Wired to memory_search (same function, same ranking, same caps). The
  user sees exactly what an agent would see for a given query, including
  the narrow-query hint and the triage snippets.
- Toggle: "show ranking signals" to display the per-hit score breakdown
  (string score, DAG distance, recency, fan-in/out, ancestry bonus) so the
  weights are debuggable from the UI.

DAG canvas:
- Nodes = memory records; edges = ancestry and dependency edges from the
  memory layer. Distinguish edge types visually.
- Node visual encoding: color by type (decision / constraint / session /
  other), border or badge for staleness, size or halo for fan-in/out,
  opacity for age.
- Filter by type, tag, author (agent vs human), staleness.
- Highlight the set returned by the current search.
- Highlight nodes already retrieved in the current agent session (the
  session-local dedupe set) so users can see what an agent has "read."
- Click a node to open the detail pane; do not auto-fetch full payloads
  for every node on screen (that would reintroduce the token problem in
  the UI).

Detail pane:
- Full record content, provenance (source file/changeset, pinned version,
  author, parent session), staleness flag with a link to the current
  version of the source, tags, and the list of dependents/dependencies.
- "Used by" list: agents/sessions that retrieved this record recently.
- Edit affordance respects the write tiers: authoritative records
  (context.md, decisions, constraints) require review; episodic records
  are editable with provenance.
- Show the record's DAG neighborhood (immediate ancestors/descendants).

Staleness overlay:
- A dedicated view listing all records whose pinned version is older than
  the current source version, with a one-click "review" action.
- This is the single most valuable screen in the panel: stale memory is
  the failure mode that silently degrades agent quality.

----------------------------------------------------------------------
EDGE CASES (both parts):
- Empty usage log: show an empty state, not a zero-filled chart that looks
  like real data.
- Provider down: status tab shows it; usage/cost views still render from
  the log without blocking.
- Soul deleted while assigned: block deletion until reassigned, or reassign
  to a default soul with a recorded provenance event.
- Rate table missing a model: cost shows "unknown rate" and is flagged,
  never silently counted as $0.
- Memory DAG too large to render fully: cluster/aggregate beyond a node
  threshold, expand on demand. Never freeze the UI by drawing everything.
- Stale record fetched by an agent: UI and agent both see the flag; the
  agent is expected to verify, the UI must not hide it.
- Search in Memory panel and agent memory_search must return identical
  results for identical input (test this — divergence means the UI grew a
  second retrieval path).

TESTS:
- Ops: provider list masks secrets; model rate edit recomputes cost and
  flags historical recompute; usage event writes once and is idempotent;
  budget breach pauses/blocks per config; cost attribution reconciles to
  the sum of usage events (no unexplained dollars).
- Souls: assign/change soul writes a provenance event; deletion blocked
  while assigned.
- Memory viz: panel search equals agent memory_search output for a fixed
  query; DAG filter and search highlight agree; detail pane calls
  memory_get only on click; large-DAG threshold aggregates instead of
  rendering all nodes; stale overlay lists exactly the stale set.
- No-index guard: neither panel builds an embedding index or pre-scans
  files before rendering.

DELIVERABLE:
Ops panel (Providers/Models/Usage/Costs/Souls tabs) with editable rate
table, budgets, and soul records; Memory panel (search + DAG + detail +
staleness overlay) wired to the existing memory_search/memory_get; the
minimal usage-event emitter if the harness lacks one; tests above. All
config (rates, budgets, soul prompts, ranking weights display) in editable
files.
