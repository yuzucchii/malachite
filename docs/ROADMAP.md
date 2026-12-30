# What is built and what is not

One line per piece of work, checked against the code on 2026-12-23. How a piece works is in its own document.

## Built

| Piece | Where | Document |
|---|---|---|
| Version control: file history, merge engine, pending merges, shared file cache, cleaning by itself | `mlc-vcs`, `mlc-daemon/src/gc.rs` | `VCS_FINGERPRINT_PLAN.md` (F0 to F3), `VCS_GC_PLAN.md` |
| Commands a person uses on it: status, commit, log, diff, undo, recover, export, `mlc merge` | `mlc-cli`, `mlc-daemon/src/vcs_human.rs` | `VCS_EXPERIENCE_SPEC.md` |
| Agents merge and land their own work, and settle its conflicts | `mlc-daemon/src/{merges,landing}.rs` | `VCS_FINGERPRINT_PLAN.md` §6 |
| `main` and the project's git branch stay the same | `git_sync.rs` of `mlc-vcs` and `mlc-daemon` | `specs/git-sync.md` |
| A project on a hub: clone, push, pull, signing, and the server behind the website | `remote.rs` of `mlc-vcs` and `mlc-daemon`, `mlc-cli/src/hub.rs`, `mlc-engine` | `specs/remotes.md` |
| Project memory: records, search, links between records | `mlc-memory`, `mlc memory` | `specs/memory-retrieval.md` |
| Agents that stay, mentions, one Chordinator per project, schedules | `mlc-daemon`, `mlc-subzero` | `specs/agentic-ui.md` |
| Goals, nudges, watches, replaced commands, time limits of approvals | `mlc-daemon`, `mlc-policy` | `specs/autonomy.md` |
| Usage: limit windows, waiting for the reset, dollar caps | `mlc-daemon/src/usage` | `specs/usage.md` |
| What each model can do, and helpers for what it cannot | `mlc-daemon/src/capabilities.rs` | `specs/capabilities.md` |
| Skills on an agent's shelf, plans and questions as cards, files in the chat | `mlc-skills`, `mlc-daemon/src/skills` | `specs/skills.md` |
| Pragma: workflows of many agents in phases, with reviews | `mlc-daemon/src/workflow` | `specs/pragma.md`, `specs/pragma-engine.md` |
| Disk space: what is used, cleaning, packed builds | `mlc-daemon/src/storage`, `mlc-buildstore` | `specs/build-store.md` |
| Providers, keys, effort; Gemini by Google sign-in and ADK | `mlc-providers`, `mlc-adk` | `specs/providers.md`, `specs/gemini.md` |
| Agents on a Grok subscription | `mlc-grok` | `specs/grok.md` (lists what is not checked) |
| Signed releases and updates | `mlc-release`, `mlc-subzero` | `specs/updates.md` (lists what is missing) |
| The desktop app: dock, chat, terminal as a widget, scrolling, layout by size | `mlc-ui-*` | `ARCHITECTURE.md` "UI crates", `specs/scroll.md` |
| iPhone and iPad Simulator widget (macOS only) | `mlc-sim`, `mlc-ui-sim` | `ARCHITECTURE.md`, `specs/simulator.md` (lists what is missing) |

## Not built

| Piece | Document | State |
|---|---|---|
| The depot: storage in a process of its own (F4), a file service for CI (F5) | `VCS_FINGERPRINT_PLAN.md` §3, §7 | Plan. mlcd owns the storage. |
| Ops panel and Memory panel in the app | `specs/ops-and-memory-views.md` | Usage is in the app's Settings, memory is reached by `mlc memory` and the agents' tools. There are no panels, no table of usage events and no rates file. A "soul" is one text per agent (`mlc agent spawn --soul`), not a record with versions. |
| Agents on the Simulator (`sim_*` tools), rotation, H.264, Xcode's device artwork | `specs/simulator.md` | The widget exists for a person. The daemon has no simulator service. |
| Speech, voice rooms, a browser that agents drive | `specs/round3-plan.md` V, W, B | Plan. |
| Changes linked to the turn that made them, a changeset browser, more of Mercurial's commands | `VCS_EXPERIENCE_SPEC.md` §5 | Plan. |
| Linux, and more agents than one Mac can run | `LINUX.md` | Not started; the document hands the work over. |

## Rules for every piece

- **No embeddings anywhere.** Memory is searched as it is; nothing is prepared in advance.
- **Words of the storage never reach a person** (`VCS_PORCELAIN_RULE.md`).
- **Sub-zero supervises every new process:** daemons, schedules and everything agents start.
- **What a person configures is either a setting (`mlc setting`, the Settings dialog) or a plain file in the data dir**
  (`policy.toml`, `routing.toml`, `agents/chordinator.md`).

## Decisions of the owner that hold

1. **An idle agent releases its process.** It keeps its record, its working copy and its branch. Mlcd stops the process
   after 10 idle minutes; the next message brings the session back. When too many agents are online, the one that has been
   idle longest goes off.
2. **One Chordinator per project.** Every project has its own `@chordinator`.
3. **A subscription has no price.** Its limit windows are shown, never a dollar figure. Dollar caps are for agents on API
   keys.
4. **Memory belongs to a project, and there is a global part** for records that hold everywhere. A search reads the
   project and the global part.
