# Spec: a VCS experience that works for agents and humans

Audience: the agent implementing this (Claude or another coding agent).
Status: revised after the project owner's decisions. Author: Courtesy, from reading the code and from feedback by poison-ivy and Moirelya.

Read first: `docs/VCS_PORCELAIN_RULE.md` (the rule this spec obeys) and `docs/VCS_GC_PLAN.md` (the GC plan this spec must not break).

## 0. Verify before you build

This spec was written from a workspace snapshot, and `main` has moved on. As of the last pasted help, `mlc vcs` already has `log`, `branches`, `diff`, `merge`, `export`, `undo`, `deleted`, `recover`, `conflicts`, `pick`, `show`, `finish` and `abort`. **Before starting, read the current `crates/mlc-cli/src/cli.rs`, `crates/mlc-protocol/src/{rpc,model}.rs` and the `crates/mlc-agent` tool definitions on `main`.** Skip anything that already exists.

Not verified when this was written:
- how `mlc vcs log` formats its columns (`crates/mlc-cli/src/format.rs`)
- how agent tools reach the daemon, and what the sandbox allows
- what `undo` does on `main` today, and what window `deleted` / `recover` use today
- **Mercurial's exact behavior.** The decision below is "copy Mercurial". I wrote from memory of it. **Check Mercurial's documentation for each command and for phases before copying**, and note any difference you choose.

## 1. Decisions from the project owner (binding)

1. **`commit -m` exists. `add` does not.** A commit snapshots all outstanding changes, like Mercurial. No path list, no staging.
2. **Work merged into `main` is final, copying Mercurial's phase model.** Merged work is "public", unmerged agent work is "draft". Where this spec is unsure, copy Mercurial.
3. **A "turn" is undefined by the owner ("I don't know").** Default proposed in section 4.1. The owner may change it.
4. **Retention for `undo` and `recover` is 24 hours, as today.** This **overrides the 30 days plus last 50 entries suggested in `docs/VCS_GC_PLAN.md`**. Update that plan. After the window, `undo` and `recover` must refuse with a plain sentence, never a plumbing term.
5. **Copy Mercurial's changeset navigation commands.**

Two rules for anything not covered:
- **When in doubt, copy Mercurial.**
- **When more in doubt, build what agents want.**

## 2. The owner's goal

Humans touch as little of the codebase as possible. They touch **only porcelain and commit messages**. They never edit by hand in an editor. The target is close to zero edits, and as few problems with commit messages as possible.

Hard rules that follow:
- **Never open an editor** (`$EDITOR`, vim, anything). Every command that needs text takes it as an argument or generates it.
- **No interactive prompts that need typing**, except a plain yes/no confirmation where Mercurial itself asks one.
- **Humans must not need to learn how the store works.** See `docs/VCS_PORCELAIN_RULE.md`.

## 3. Principles (all hard)

1. **Porcelain only.** No plumbing word (segment, pack, epoch, cruft, unreachable, mark, sweep, refs, op log) in output, help or errors. Logs may use them.
2. **Plain sentences, with the next step.** Example: `Behind main by 3 changes. Run "mlc vcs sync" to pick them up.` (Name of that command: see 6.)
3. **Name things by intent.** Humans say "poison-ivy's last turn" or "the last merge", not `f1c022fe3004`. Raw ids stay as a fallback, never the only handle.
4. **Same verbs, different reach.** Humans may act on anything. Agents act only on their own branch and read everything.
5. **Export stays human-only.** Agents are correctly blocked from writing to the user's real git repo. Document it so nobody files it as a bug.
6. **Promises survive cleanup.** What `undo` and `recover` promise must still be true after GC, inside the 24-hour window.
7. **Add a verb only if Mercurial has it or intent cannot be said another way.**

## 4. Work items, in priority order

### 4.1 Link each change to the turn that caused it (foundation)
A chat message can already point at a change (`Part::Commit { changeset, summary, files_changed }`), but a change carries no pointer back. Add the reverse link: the room, message or turn that produced it, and the agent.

- **Additive** field on the change metadata and on `ChangesetInfo`. The protocol is a fixed contract edited only by the orchestrator, and only additively. **Get the orchestrator's sign-off before coding.**
- Old changes without a link still display correctly.
- **Default definition of a turn (the owner did not decide):** everything an agent commits between receiving a user message and ending its reply, including the auto-commit at the end. For a human `commit -m`, the turn is that single commit. Write the definition in the docs and make it one constant so it is easy to change.

Done when: for any change made after this lands, the system can answer "which agent, in which turn, because of which message".

### 4.2 `commit -m`
- Snapshots all outstanding changes with the given message, like `hg commit -m`.
- Optional. Auto-commit still runs, so forgetting it loses nothing. A human commit names a point, it doesn't save one.
- Without `-m`, **do not open an editor**. Print the suggested message from 4.3 and ask yes/no, or fail with a plain instruction, but never drop into an editor.
- Reword by `commit --amend -m "..."`, as Mercurial does, and **only on draft changes** (decision 2). On public changes, refuse and say to use `backout` (4.7).
- **Open implementation question the implementer must answer first:** agents work in private clones and only the daemon touches the user's project directory. Decide what a human's "outstanding changes" are (the project directory, or a human workspace). Pick the option that adds the fewest new concepts, and say so in the PR. Section 2 forbids making the human edit by hand, so no solution may require that.

### 4.3 A command that generates commit messages
Idea from the owner: a separate command generates commit messages, like GitHub does.

- Proposed name: `mlc vcs message`. Mercurial has no equivalent, so this is an agent-side judgment. If a better name fits, use it and update the docs.
- It reads the outstanding changes (or a given change with `-r`) and prints a suggested message to stdout. It never writes anything.
- Typical use: `mlc vcs commit -m "$(mlc vcs message)"`. Also allow `commit --generate` as shorthand.
- It uses the daemon's configured model backend. If no backend is available, fall back to a deterministic summary, for example `Update 3 files in crates/mlc-vcs`, so the command never fails because of a missing backend.
- For agent-made changes, use the message that triggered the turn (from 4.1) as context.
- The message must follow the plain-language principle: say what changed and why, no ids.

Done when: running it on an uncommitted change prints one plain-language message, and `commit` with that message never opens an editor.

### 4.4 `log` by milestone, plus Mercurial's flags
Group `log` so each line is a milestone: an agent's turn, a merge, an import, or a human commit. Expand a milestone to see its individual changes. Nothing is rewritten, so `undo` keeps full detail.

- Show the agent name and a one-line reason, not just `system` or an id.
- **Copy Mercurial's `log` flags**: `-r` (revision), `-b` (branch), `-u` (user, which here means agent or human), `-k` (keyword), `-d` (date), `-l` (limit), `-G` (graph), `-p` (patch). Verify the exact flags against Mercurial.
- `log <file>` for the history of one file.

### 4.5 Copy Mercurial's changeset navigation commands
Add these, each mirroring Mercurial's behavior and flags (verify first):

| Command | Purpose | Note |
|---|---|---|
| `annotate` | Which agent, in which turn, wrote each line | Needs 4.1. Highest value. |
| `cat <file> -r <rev>` | Read an old version without checking anything out | |
| `diff` | Already exists. Add `-r` ranges and `--stat` parity | |
| `status` | What is outstanding | |
| `summary` | Branch, how far behind `main`, uncommitted work, merges waiting | Also feeds agent `vcs_status`. |
| `parents`, `heads`, `tip`, `identify` | Navigation helpers | |
| `grep` | Search file contents across history | |
| `bisect` | Later. Needs 4.1 | "Which agent's change broke the build." |

Name clash to resolve: **Mercurial's `export` prints a patch, but Malachite's `export` writes a commit into the user's git repo.** Keep Malachite's `export` as it is. Provide the patch form under another name, such as `diff --git`, and document the difference. Do not silently change what `export` means.

### 4.6 Agent reach
Through the MCP tool set, give agents:
- read-only `log`, `annotate`, `cat`, `summary`, `branches`, and "what changed on main since I branched";
- `undo` limited to **their own branch**;
- the same plain-sentence answers as humans.

`vcs_status` must say whether the agent is behind `main`, using the existing `merge_base` / `is_ancestor` helpers in `mlc-vcs`.

Done when: an agent can recover from its own bad commit with no human involved, and cannot touch another branch.

### 4.7 `undo` and `backout`, following Mercurial's phases
The owner chose to copy Mercurial. That **reverses my earlier suggestion** to fold `backout` into `undo`.

- `undo` steps back the last action. It applies to **draft** work (unmerged agent branches). It is repeatable.
- **Public (merged) work is changed only by `backout <change>`**, which adds a new change reversing an old one and keeps everything after it.
- **Conflict to resolve:** today `mlc vcs undo` defaults to `main`. Under the phase model, undoing merged work on `main` would break "merged is final". Decide with the owner whether `undo` on `main` becomes a refusal that points to `backout`. Check Mercurial's own behavior (`rollback`, `backout`, phases) before deciding.
- **Built (DECISIONS 434):** `mlc vcs undo` keeps working on `main`. With `--change <id>` it takes that change back with a new change that reverses it and keeps everything after it (what `backout` does), so it does not return with the agent's next landing. There is no second command.
- Make the refusal message plain and tell the user the next step.

### 4.8 A read-only terminal browser for changesets
The owner finds diff navigation complicated and suggests a TUI.

- Proposed command: `mlc vcs browse`.
- Layout: milestone list on the left, the selected change's diff on the right. Keys: up/down to move, enter to expand a milestone into its changes, `/` to search, `a` for annotate, `q` to quit.
- **Read-only first.** It never edits and never opens an editor. Actions such as `undo` stay plain commands. Adding actions to the browser is a later, separate decision.
- Build on 4.4 and 4.5 so it reuses the same queries as the CLI. Nothing in the browser may need a new daemon request.
- **Question to answer first:** the GPUI app has a diff view (`crates/mlc-ui-chat/src/diff.rs`). Check whether the app already has, or could easily get, a changeset navigator. A TUI is justified only if humans work in the terminal. Say which in the PR.

## 5. Do not build

`add`, `addremove`, `forget` (no staging), `rename` / `copy` (detect automatically), `init` / `clone`, `shelve` (branches are cheap), `root`, `manifest` (plumbing), `verify` (developer-only per the GC plan), `pull`, `push`, `incoming`, `outgoing`, `serve`, `bundle` (no remotes).

## 6. Open decisions that remain

1. The name of the "sync with main" command that principle 2 mentions. Mercurial's closest idea is `merge` / `update`. Check before choosing.
2. Whether `undo` on `main` is refused (see 4.7).
3. What a human's "outstanding changes" are (see 4.2).
4. Whether `mlc vcs message` is the right name.
5. Whether the TUI is needed if the app gets a navigator.

## 7. Tests required

1. A test that fails if CLI help, command output or protocol request names contain a banned plumbing word.
2. `undo` and `recover` work after a full GC cycle, inside 24 hours, and after the window they refuse in plain language.
3. No command in the CLI ever spawns an editor. Test by running commands with `EDITOR` set to a script that fails the test if it runs.
4. An agent calling `undo` on another agent's branch is refused plainly.
5. An agent trying to export is refused with a message that says export is a human step.
6. Attribution from 4.1 and 4.5 survives a merge and an `undo`.
7. `commit --amend` on a public change is refused and points to `backout`.
8. `mlc vcs message` works with no model backend available.

## 8. Order of work

4.1 first (needs orchestrator sign-off), then 4.2 and 4.3, then 4.4 and 4.5 in parallel, then 4.6 and 4.7, then 4.8. Ask the orchestrator for protocol sign-off at the start, because 4.1, 4.2, 4.3, 4.5 and 4.7 may all need additive protocol requests.
