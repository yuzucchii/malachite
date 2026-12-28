# The rule for everything a person sees of the version control

Holds for every part of `mlc-vcs`, `mlcd`, `mlc` and the app that has to do with versions.

## The rule

Git calls the commands for people **porcelain** and its inner parts **plumbing**.

> **People only touch porcelain. They never change plumbing by hand.**

A person must be able to work without knowing how versions are stored. What cannot be reached does not have to be learned.

## Plumbing

- the object store, its segments and packs
- the op log and `refs.json`
- the record of a working copy (dirstate)
- the cruft area (objects that wait for deletion)
- garbage collection, in every phase

## Porcelain

| What a person wants | Command |
|---|---|
| See what I changed in the project folder | `mlc vcs status` |
| Commit it | `mlc vcs commit -m "what you changed"`, all of it or the paths I name |
| See what happened | `mlc vcs log <project>`, `mlc vcs branches <project>` |
| See what changed | `mlc vcs diff <project> <change or branch>` |
| Combine work and settle conflicts | `mlc merge` |
| Take back the last change, or one change | `mlc vcs undo <project>`, `… --change <id>` |
| Bring back a deleted branch | `mlc vcs deleted <project>`, `mlc vcs recover <project> <branch>` |
| Have it in git | Nothing: `main` and my git branch stay the same. `mlc vcs sync` does it now and says where they stand |
| Look at another branch in git | `mlc vcs export <project> -b <branch>` |
| Work on it with others | `mlc vcs push`, `mlc vcs pull`; `mlc cat clone <address>` gets a project of theirs |

`undo` steps the branch back and can be repeated to go further back. `undo --change` works on any change and keeps what came
later: it adds a new change that reverses the old one, and undoing that new change brings the old one back. Both say in
words what they undid.

## What follows from it

1. **No way to the plumbing.** No command, no button and no request of the protocol reads, edits or deletes a part of the
   storage directly.
2. **Cleaning is automatic.** It runs in the daemon. Nobody has a command, an option or a setting for it, and agents have no
   tool for it either.
3. **Its words never reach a person.** "epoch", "segment", "pack", "cruft", "unreachable", "mark", "sweep", "refs", "gc",
   "garbage", "object", "blob" and "tree" do not appear in help, output, the app or an error message. In logs they may.
4. **Cleaning never stops or slows a command.** When it fails, it writes to the log and tries again later.
5. **Getting something back is porcelain.** People see "undo" and "recover", not what makes them possible.
6. **Diagnosis is for developers.** The storage check is in the tests and in `mlc-vcs-dev`, a program of its own that is not
   installed.
7. **Git appears only where the work is handed over**: in `sync` and `export`. Their answers name the git branch
   `malachite/<branch>`.

A change is named by the start of its id (`mlc vcs log` prints it). A branch can be named by `@agent` in `mlc merge`.

## How it is kept

- `crates/mlc-cli/tests/porcelain_terms.rs` reads the help of every command and the names of all requests and fails on a
  word of point 3 or a command that looks like cleaning.
- `vcs_err` in `mlcd` turns every error of `mlc-vcs` into a sentence for people. A unit test goes through all of them.

The storage of builds has the same rule: people read "compressed" and "restored" (`specs/build-store.md`).
