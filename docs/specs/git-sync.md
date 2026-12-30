# `main` and your git branch stay the same

**Built:** everything here. **Not built:** a button in the app; pushing to a server, which stays with the person.

```sh
mlc vcs sync                     # do it now, and say where the two stand
mlc vcs sync --branch develop    # this git branch goes with main from now on
mlc vcs sync --off               # keep them apart; `mlc vcs sync` turns it on again
```

## 1. What happens

A project whose folder is a git repository has two lines of work: `main` in Malachite, where agents land, and a branch in
git, where the person commits. A moment after one of them moved (`DaemonConfig::git_look`, 2 seconds), mlcd brings both to
the same state:

1. **Git comes in first.** What is new there becomes one change of the person, with the words of the commits, on the branch
   `git`. That one is merged into `main` like every other branch.
2. **`main` goes out.** What it has besides becomes one commit on top of git's branch, with the words of the changes and
   in the person's name (§3). It is `malachite/main`, and git's branch moves forward to it. Where that branch is checked out,
   the files follow.

So git's branch only ever moves forward and loses nothing. Nothing is pushed.

It is the branch that was checked out when the project was made, as git's own log of the folder says, until the person
names another one. A renamed branch is found again.

A project from before meets its branch when mlcd starts. If that changed the branch, its first room says so, with the commit
it was at. The folder of a clone from a hub is a git repository from the start ([remotes.md](remotes.md)).

## 2. What waits

| What is in the way | What happens |
|---|---|
| The person and the agents changed the same lines | The merge waits in Malachite: `mlc merge git`, or an agent brings `git` into `main`. Git and the folder stay as they are. When the person commits in git what `main` has, or merges `malachite/main` there, that settles it, too. |
| A file that is not committed, not in git yet, or ignored (`.env`) would be replaced | Nothing moves. The project's first room says once which file it is. |
| Git is busy: a rebase, a merge, a lock | It is tried again every 30 seconds. |

The person may merge `malachite/main` with git too. What they decide in that merge is not asked again.

## 3. What makes it safe

- **By content.** `git.json` in the project's storage names the commit with the same files as the head of `git`. Only what
  differs since goes over. Somebody may rewrite git's history, mlcd may be killed at any step: the next time finds the same
  files on both sides, and nothing is made twice.
- **Git moves the files itself**: `git merge --ff-only --no-overwrite-ignore`. It refuses when something is in the way, before
  it touches a file. Line endings and Git LFS work as they do for the person.
- **No hook runs.** It may be a file of the project, which agents change, and mlcd has no sandbox around it.
- **The commits are the person's.** `git commit-tree` writes them with the name in their git settings, and signs them if they
  sign theirs (`commit.gpgsign`). `Malachite-Author` in the message says who did the work. Their git runs their `gpg` or
  `ssh-keygen`, which may ask them to unlock the key; mlcd never sees it. Without the signature nothing goes over: after
  60 seconds the question ends, the project's first room says it, and it is tried again. Without a name in git it is Malachite's.
- **Undo goes over as well**, as a commit that reverses the other one. A step that brought commits from git is not undone
  here, because it would come again: `git revert` takes it back on both sides. `mlc vcs pull --force` takes what it drops
  back in git first.
- `mlc vcs status` and `commit` compare with what was taken last, and that moves along. What is in a commit is not asked for
  again. What `mlc vcs commit` records goes to git, too.

## 4. Limits

- Agents have the files of a submodule. What they change there stays in Malachite: it belongs to another repository.
- Files over 256 MB and names that are not UTF-8 are left out, as in every import.
- A key that only a terminal can unlock (`pinentry-curses`, `pinentry-tty`) cannot sign here: mlcd has none.
- It needs the program `git`: the one that the person's shell finds. The folder has to be the top of the repository.
- Repositories with SHA-256 ids or in the reftable format, which git makes only when asked (`git init --object-format=sha256`,
  `--ref-format=reftable`), cannot be read yet: nothing goes over. Git 3 is going to make them by default.
- On Windows mlcd runs in the Linux of the app, and there it is off until `mlc vcs sync` turns it on (`MLC_GIT_SYNC=0`). The git in
  there gets line endings, name and e-mail from yours when the app installs a version ([BUILDING.md](../BUILDING.md)). It has no key of
  yours: who signs every commit gets none from it, and the project's first room says so.

## 5. Code

`mlc-vcs/src/git_sync.rs` (`Repo::sync_git`, `follow_git`, `git_state`), `git_run.rs` (what the git program does),
`mlc-daemon/src/git_sync.rs` (when, and what is said). Tests with real repositories: `mlc-vcs/tests/git_sync.rs`,
`mlc-daemon/tests/git_sync.rs`.
