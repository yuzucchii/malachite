# Malachite VCS: the porcelain rule

Status: proposal, requirement from the start. Applies to every VCS feature, including garbage collection.

## The rule

Malachite follows git's own split between **porcelain** (what a human touches) and **plumbing** (the internals).

> **Users only touch porcelain. They never change plumbing by hand.**

That is the whole requirement. Everything below is a consequence of it.

## Why

The "gitology" critique of git (Jordi, 2011; Bennett, 2012) comes down to one failure: git exposes its internals (index, refs, blobs and trees, reset modes, detached HEAD) and then forces users to learn them to get work done. Malachite should never ask a human to learn how the VCS works inside. If the plumbing is not reachable, it cannot become something users have to learn.

## What counts as plumbing

Anything that is an implementation detail of the store:

- the object store, segments and packs
- the op log and `refs.json`
- the dirstate / working-copy index
- the cruft area (objects awaiting deletion)
- garbage collection, in every phase
- object ids as a handle (hex, prefixes)

## What counts as porcelain (the human-facing set)

Operations expressed as intent:

| Intent | Today |
|---|---|
| See what happened | `log`, `branches` |
| See what changed | `diff` |
| Combine work | `merge` (default into `main`) |
| Share with git | `export` |
| Take back a change | **missing**: `mlc vcs undo` (Mercurial-style, see below) |
| Get back something deleted | **missing**: `recover` |

### `mlc vcs undo`

The one new command humans get. It moves a branch head back one step using the op log, so it is backed by data the store already keeps. Open details to settle in the plan:

- Default target is the current project's `main`, with `--branch <name>` to pick another, matching `merge`'s `--into main` default.
- It can be repeated to step back further, and the step it takes is itself recorded, so an undo can be undone.
- It must say in plain words what it undid ("undid merge of agent/x into main"), never print op-log ids.
- The exact semantics should be modelled on Mercurial's undo/rollback behaviour. Check what Mercurial actually does before copying it, because its single-step `rollback` and its history-aware undo differ.

## Hard constraints

1. **No user-reachable plumbing.** No CLI command, UI action or protocol request available to a human may read, edit, delete or address segments, the op log, the index, refs or cruft directly.
2. **GC is automatic for humans, and commandable by agents.** It runs inside the daemon on its own. Users get no GC command, no flags and no tuning knobs. Agents may get GC-facing tools (exposed over MCP like the other agent tools), because agents are the ones who generate the load and can reason about it. These tools are not part of the human CLI, UI or help text.
3. **Plumbing words never reach the user.** Terms such as "epoch", "segment", "pack", "cruft", "unreachable", "mark", "sweep" and "refs" must not appear in CLI help or output, in the UI or in error messages. They may appear in logs.
4. **GC never fails or blocks a user operation.** On trouble it logs, backs off and retries. A user never gets an error caused by GC.
5. **Recovery is porcelain.** "Undo my last change" and "recover what I deleted" are the human features. Cruft and the op log are the mechanism, not something a user browses.
6. **Diagnostics are developer-only or agent-only.** Consistency checks and dry-run reports belong in tests, a developer binary or the agent tool set, not in `mlc` help.

## Current state against the rule

| Item | Status |
|---|---|
| Staging area | Met. The dirstate is internal and agents auto-commit. (Unchecked: whether `commit` accepts a path subset, which would be staging by another name.) |
| Blobs, trees, refs exposed | Met. Wire types are `ChangesetInfo`, `BranchInfo` and `FileChange` only. |
| Refspecs, detached HEAD, remotes, bare repos, pull targets | Met. None exist. |
| Reset modes | Met at the human surface. `reset_branch` exists only in the library. |
| Undo | **Gap.** `Repo::undo` and the op log exist, but no protocol, daemon or CLI path reaches them. |
| Hex ids as the handle | **Gap, minor.** `diff <rev>` takes a full id or unique prefix. A human-facing handle would be better. |
| GC | **Risk.** The draft spec (epochs, roots, safepoints) is fine internally. It breaks the rule if any of it becomes a user-visible command or term. |

## Consequences for the GC plan (`docs/VCS_GC_PLAN.md`)

- **M0:** keep the consistency check and dry-run report, as developer or agent tools.
- **M1 to M3:** unchanged. All internal.
- **M4:** daemon scheduling, plus GC-facing commands for agents only. Remove any GC command from the human CLI (`mlc`).
- **New:** porcelain `mlc vcs undo` and `recover` for humans. The plan already keeps old heads alive for undo, so users should be able to reach it. The protocol is a fixed contract edited only by the orchestrator and only additively, so adding these requests needs the orchestrator's sign-off.
- **Open:** if agent GC tools and human `undo` share one protocol surface, an agent could run GC in a way that shortens what `undo` can reach. The retention window must therefore be enforced inside the store, not left to whichever caller asks.
- **Enforcement:** add a test that fails if CLI help text or protocol request names contain banned plumbing terms, or if a GC-shaped command appears.
- **Wording:** the spec's `Roots.index` must mean the working-copy dirstate, not the code index.

## Out of scope

Retention length, chat-commit handling, cruft lifetime and scale are internal defaults for the GC plan. They are decisions for the project owner, and under this rule none of them is a user setting.

## Open questions

- Is the name "malachite" itself part of the rule (a polished surface over raw material)? If so, say so here.
- Should `export` be the only point where git concepts are allowed to surface, and should that be stated as a rule?
- Should the human handle for a change be something other than a hex id?
