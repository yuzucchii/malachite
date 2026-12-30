# How people and agents use the version control

What a person and an agent can do, how it behaves, and what is not built. The rule behind it is in
`VCS_PORCELAIN_RULE.md`, the merge engine in `VCS_FINGERPRINT_PLAN.md`, the cleaning in `VCS_GC_PLAN.md`.

## 1. Decisions of the owner

1. **`commit -m` exists, `add` does not.** There is no staging. A commit takes every outstanding change, or the paths that
   are named.
2. **When in doubt, copy Mercurial.** When still in doubt, build what agents need.
3. **A person works with commands and commit messages, not with files of the storage.** Ideally a person edits nothing.

## 2. Principles

1. **Only porcelain** in output, help and errors.
2. **Whole sentences, with the next step.** After a landing: "`mlc vcs undo <project> --change <id>` takes it back".
3. **Nothing opens an editor.** Text comes as an argument. The one exception is the key `e` in `mlc merge`, which opens the
   file in `$VISUAL` or `$EDITOR` because the person asks for it.
4. **The same words, another reach.** A person may act on every branch. An agent changes only its own branch, and `main`
   through a landing. It reads everything.
5. **Agents cannot write to the person's git repository.** mlcd keeps one branch of it and `main` the same
   ([specs/git-sync.md](specs/git-sync.md)).
6. **What undo and recover promise holds after the cleaning too.**

## 3. What there is

| Command | What it does |
|---|---|
| `mlc vcs status` | The files of the project folder that differ from what the person committed last |
| `mlc vcs commit -m "…" [paths]` | Commits them (§4.2) |
| `mlc vcs log <project> [-b branch] [-n number]` | The changes of a branch, newest first |
| `mlc vcs branches <project>` | Branches with their last change |
| `mlc vcs diff <project> <change or branch> [--stat]` | What a change did |
| `mlc merge [branch, @agent or waiting merge]` | Lists what is not on `main`, merges it, settles conflicts (`VCS_FINGERPRINT_PLAN.md` §6.1) |
| `mlc vcs merge`, `conflicts`, `pick`, `show`, `finish`, `abort` | The single steps of a merge |
| `mlc vcs undo <project> [branch]` | Takes back the last change of a branch (default `main`); again: one further back |
| `mlc vcs undo <project> [branch] --change <id>` | Takes back one change, also when more came since |
| `mlc vcs deleted <project>`, `mlc vcs recover <project> <branch>` | Deleted branches, and bringing one back |
| `mlc vcs sync [project] [--branch name] [--off]` | Brings `main` and the person's git branch to the same state now ([specs/git-sync.md](specs/git-sync.md)) |
| `mlc vcs export <project> [-b branch]` | Writes the branch as a commit on `malachite/<branch>` of the project's git repository |
| `mlc vcs push [project] [-b branch] [--force]` | Sends a branch to the hub that the project is on ([specs/remotes.md](specs/remotes.md)) |
| `mlc vcs pull [project] [-b branch] [--force]` | Gets the branch from there and merges it into ours |
| `mlc vcs remote <project> [address]` | Which project on a hub this is |
| `mlc cat clone <address> [folder]` | Makes a project from one on a hub |

`status`, `commit`, `sync`, `push` and `pull` find the project from the current folder; the others take its name.

Agents have the tools `vcs_status`, `vcs_diff`, `commit`, `delete_file`, `merge_branch`, `merge_conflicts`, `show_version`,
`resolve_conflict` and `finish_merge`. What an agent changed is committed at the end of
its turn, so nothing is lost when it forgets.

## 4. How it behaves

### 4.1 How far back it goes

A person can undo and recover for 30 days, and on a branch that exists always for its last 50 steps
(`DEFAULT_OPLOG_RETENTION`, `DEFAULT_OPLOG_KEEP_PER_BRANCH`). After that `undo` says "nothing more to undo on X" and `recover`
says "X can no longer be recovered".

### 4.2 `commit -m`

- **What is outstanding** is the project folder compared with what was last taken from it. The branch `human` holds that
  state. What agents landed on `main` and nobody copied into the folder is therefore not shown as a deletion.
- The commit goes to `human` and is merged into `main` (or `--branch`). A file that an agent changed too is combined line by
  line. When that is not possible, the merge waits, nothing is written over, and the answer names the files.
- The folder is only read. Its git branch gets the commit afterwards ([specs/git-sync.md](specs/git-sync.md)).
- Without `-m` the command refuses and says how to write it.

### 4.3 `undo`

- Without `--change` the branch goes back one step. When the step was a landing, the work is still on the agent's branch and
  comes back with its next landing.
- With `--change` a new change is added that reverses the one named. Everything after it stays, and the work does not come
  back by itself. When later changes build on the same lines, nothing happens and the files are named.
- There is no command `backout`; `--change` does this.

### 4.4 What agents see

An agent can bring any branch into its own, settle the conflicts and land its work on `main` (`VCS_FINGERPRINT_PLAN.md`
§6.1). It has no tool for `log` and `undo`. When its landing is taken back, it is told.

## 5. Not built

| What | Note |
|---|---|
| A change knows the turn and the message it came from | A message knows its change (`Part::Commit`), not the other way round. `annotate` and `log` by turn need it. |
| `commit --amend`, a command that writes the message | |
| `log` with `-r -u -k -d -G -p`, `log <file>` | `-b` and `-n` exist. |
| `annotate`, `cat`, `summary`, `parents`, `heads`, `tip`, `grep` through history, `bisect` | |
| Tools for agents to read the log and to undo on their own branch | |
| A browser for changes in the terminal | The app has the changes view. |

Not wanted: `add`, `forget`, `rename`, `copy` (moves are found), `init`, `shelve` (a branch costs nothing).

## 6. Tests

`crates/mlc-cli/tests/porcelain_terms.rs` (words), `crates/mlc-cli/tests/vcs_commit.rs` and
`crates/mlc-daemon/tests/vcs_commit.rs` (commit), `crates/mlc-daemon/tests/vcs_recovery.rs` (undo and recover),
`crates/mlc-vcs/tests/oplog_compaction.rs` (after the cleaning), `crates/mlc-cli/tests/merge.rs` (`mlc merge`),
`crates/mlc-cli/tests/remote.rs` (push, pull and clone).
