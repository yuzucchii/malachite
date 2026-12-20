# Roadmap (2026-12-17)

Four workstreams. Each has its own agent, owns disjoint crates, and lands as its own PR. Shared contracts
(`mlc-protocol`, `mlc-client`, `mlc-llm`) are changed additively, by the orchestrator, before the workstream
starts (contract-first, as for sub-zero).

| # | Workstream | Spec | Owns | Depends on |
|---|---|---|---|---|
| 0 | GC porcelain (in review) | `VCS_GC_PLAN.md` | mlc-vcs, daemon gc | — |
| A | VCS fingerprints, depot, conflict engine | `VCS_FINGERPRINT_PLAN.md` | mlc-vcs, new mlc-depot | 0 |
| B | Memory retrieval layer | `specs/memory-retrieval.md` | new `mlc-memory` crate, mlc-store table, agent tools | — (staleness gets cheaper after A·F3) |
| C | Agentic UI: lifecycle, Chordinator, mentions, schedules, files | `specs/agentic-ui.md` | mlc-agent lifecycle, daemon routing, mlc-subzero schedules, ui-chat composer/render | B (Chordinator uses memory_search) |
| D | Ops + Memory panels | `specs/ops-and-memory-views.md` | usage events, rates/budgets, souls, new ui crates | B, C |

**Order:**
1. Finish 0.
2. A and B start in parallel; they share no crates.
3. C starts on its B-independent parts right away (lifecycle, mentions, schedules, files). The Chordinator's
   memory hand-off waits for B's tools.
4. D comes last.

Workstreams C and D form the "different agent" line. Each part is still split into short single-task agents, each
owning disjoint files.

Since then (2026-12-19): round 3 (`specs/round3-plan.md`, drafted with the owner 2026-12-18) built usage
(`specs/usage.md`: limit windows, holds until the reset, dollar caps, usage events) and capabilities per model
(`specs/capabilities.md`). That covers the usage-event and budget part of D. For subscriptions it shows limit windows
and offers pause on warning, not the token budgets of owner decision 3 below; tokens stay in a tooltip.

## Cross-cutting rules

- **No embeddings and no pre-scan, anywhere** (B, C, D). Each spec has a "no-index guard" test.
- **Storage words never reach people** (`VCS_GC_PLAN.md` §0). Merges, memory provenance and staleness are shown as
  change / author / why.
- **Every new process is supervised by sub-zero.** That covers the depot daemon, fired schedules and anything
  agents start.
- **All new config is plain files under `$MLC_HOME`** (weights, aliases, routing, Chordinator prompt, rates,
  budgets, souls), edited by people and never regenerated silently.

## Owner decisions (2026-12-17)

1. **Online agents release their process when idle.** An online-idle agent keeps its record, working copy and
   branch. Sub-zero stops its process after 10 idle minutes, and the next mention resumes it with `--resume`. The
   online cap (LRU over idle agents) still applies.
2. **One Chordinator per project.** Every category gets its own `@chordinator`, scoped like other agents.
3. **Subscription usage counts as tokens.** Its cost is shown as "subscription", never a dollar figure; budgets on
   those agents are token budgets.
4. **Memory is per project, plus a global tier** for cross-project records. A search covers the current project
   and the global tier.
