# The documents of Malachite

One line each. Every document in `specs/` says at its top what is built and what is planned. The code cites the section numbers of the specs, so
they stay when a text changes.

## Start here

| Document | What it is |
|---|---|
| [GUIDE.md](GUIDE.md) | How to use Malachite: the app and the command `mlc`, step by step |
| [ARCHITECTURE.md](ARCHITECTURE.md) | The programs, the crates, how they fit together, and the limits of today |
| [BUILDING.md](BUILDING.md) | How to build for Linux, Windows and macOS, and the daemon of the Windows app |
| [ROADMAP.md](ROADMAP.md) | One line per piece of work: built or not |
| [DECISIONS.md](DECISIONS.md) | The log of decisions with their reasons; other texts cite the numbers |

## Widgets and the app

| Document | What it is |
|---|---|
| [specs/widgets.md](specs/widgets.md) | What a widget can do today, how one is written, tested and installed (KDL or Rust), and what is missing |
| [specs/simulator.md](specs/simulator.md) | The widget for the iOS Simulator: a first version is built; the rest of the design is not |
| [../crates/mlc-sim/data/README.md](../crates/mlc-sim/data/README.md) | Those numbers: where they come from and how they are made again |
| [specs/agentic-ui.md](specs/agentic-ui.md) | Agents in rooms: spawning, mentions, schedules, files between agents, the category "Malachite" |
| [specs/skills-shelf.md](specs/skills-shelf.md) | How the shelf of skills looks and is drawn ([pictures and drawing program](specs/skills-shelf-proto/)) |
| [specs/live-turn.md](specs/live-turn.md) | A running turn stays the newest entry of its room |
| [specs/scroll.md](specs/scroll.md) | One turn of the wheel moves one scroll area; how to write one |
| [GPUI-PITFALLS.md](GPUI-PITFALLS.md) | One page: nested scrolling and overlap on resize, for any GPUI project |
| [perf.md](perf.md) | What was measured, and what could still be faster |

## Agents

| Document | What it is |
|---|---|
| [specs/mcp.md](specs/mcp.md) | MCP servers you add: their tools for agents, asking, sandbox, secrets |
| [specs/lsp.md](specs/lsp.md) | rust-analyzer and sourcekit-lsp for agents, and the sandbox |
| [specs/autonomy.md](specs/autonomy.md) | Goals, nudges, schedules in plain English, watches, blocked commands, approvals |
| [specs/pragma.md](specs/pragma.md) | The effort level "pragma": an agent that runs others in phases |
| [specs/pragma-engine.md](specs/pragma-engine.md) | The workflow engine under it |
| [specs/skills.md](specs/skills.md) | Skills per agent and their scan, plans and questions as cards, refused calls, files and pictures in the chat |
| [specs/memory-retrieval.md](specs/memory-retrieval.md) | Records that agents and people search |
| [specs/capabilities.md](specs/capabilities.md) | What a model can do itself, what Malachite adds, what is not available |
| [../crates/mlc-agent/prompts/high/](../crates/mlc-agent/prompts/high/) | The guide that agents on the preset High get in their prompt; changes there change agents |

## Models, accounts, costs

| Document | What it is |
|---|---|
| [specs/providers.md](specs/providers.md) | Providers, keys, sign-in, models, spawning, web search, summaries |
| [specs/gemini.md](specs/gemini.md) | Google's models: keys, Google Cloud, ADK agents |
| [specs/usage.md](specs/usage.md) | Limits of subscriptions, dollar caps, waiting for a limit to reset |

## Versions and storage

| Document | What it is |
|---|---|
| [VCS_EXPERIENCE_SPEC.md](VCS_EXPERIENCE_SPEC.md) | What a person and an agent can do with versions |
| [VCS_PORCELAIN_RULE.md](VCS_PORCELAIN_RULE.md) | The rule: a person never touches the inner parts of the storage |
| [VCS_FINGERPRINT_PLAN.md](VCS_FINGERPRINT_PLAN.md) | File history, merging, working copies (built); storage in a process of its own, CI (planned) |
| [VCS_GC_PLAN.md](VCS_GC_PLAN.md) | How the storage cleans up after itself |
| [specs/git-sync.md](specs/git-sync.md) | `main` and a branch of the project's git repository stay the same |
| [specs/remotes.md](specs/remotes.md) | A project on a hub: clone, push, pull, signing, the protocol, running a hub |
| [specs/build-store.md](specs/build-store.md) | Builds of agents are packed and come back when needed |

## Releases

| Document | What it is |
|---|---|
| [specs/updates.md](specs/updates.md) | Versions that fit together, activating and rolling back; updates from the network are built but off |
| [RELEASING.md](RELEASING.md) | The maintainer's steps for a signed release; none has been made yet |

## Planned only

| Document | What it is |
|---|---|
| [LINUX.md](LINUX.md) | The daemon side on Linux: what stands in the way, what was tried, and the work in steps |
| [specs/round3-plan.md](specs/round3-plan.md) | Answers read aloud, a browser for agents, voice calls |
| [specs/ops-and-memory-views.md](specs/ops-and-memory-views.md) | A panel for calls and costs, a panel for memory; what exists instead |

`cargo test -p <crate>` runs one crate's tests; the rules for working on the code are in [../CLAUDE.md](../CLAUDE.md).
