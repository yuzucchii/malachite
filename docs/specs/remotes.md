# A project on a hub

**Built:** everything here. The website of a hub is a repository of its own, `malachite-hub`. **Not built:** a button in the
app, tools for agents.

```sh
mlc login https://hub.example.com                          # asks for an access token, which you make on the website
mlc vcs remote myproj https://hub.example.com/ann/myproj   # this project is there from now on
mlc vcs push myproj                                        # send what main has
mlc vcs pull myproj                                        # merge what others have pushed
mlc vcs push myproj --branch agent/ann-dfvm                # another branch, for a pull request
mlc cat clone https://hub.example.com/ann/myproj           # get a project from there, into ./myproj
```

## 1. The parts

```
mlc ──socket──▶ mlcd ──https, access token──▶ hub (website) ──loopback, shared secret──▶ mlc-engine
```

- **mlcd** talks to the hub, checks what comes and moves the branches here.
- **The hub** knows people, projects and pull requests, and decides who may do what.
- **`mlc-engine`** keeps one repository per project, with the same `mlc-vcs` that mlcd uses. It knows no people and is
  reachable from its own machine only.

## 2. What happens

- **push** sends the changes and files that the hub does not have, then moves the branch there. If the hub has changes that
  the branch does not have, it says to pull first.
- **pull** puts what the hub has on the branch `hub/<name>` here, and merges that like every other branch. When both sides
  changed the same lines the merge waits: `mlc merge hub/main`.
- **clone** makes a project whose `main` is that of the hub, in a new or empty folder. The folder becomes a git repository,
  gets the files and stays the same as `main` ([git-sync.md](git-sync.md)). After a `pull` the files follow in every project
  whose folder is a git repository; any other folder stays as it is.
- **Dropped history stays dropped.** `push --force` replaces the branch on the hub. For everybody who still has the old
  changes, `push` and `pull` then stop and name both ways out, also when an older branch would bring them back. For that mlcd
  remembers where each branch of the hub was.
- **`pull --force`** makes the branch what the hub has. For `main` git goes first: its branch gets a commit that takes the
  dropped changes back, and only then `main` moves. If a file that is not committed is in the way, neither does.
- **Signing**: `mlc setting vcs.signing_key ~/.ssh/id_ed25519`, or the id of a gpg key. `push` then signs the newest change,
  which covers all before it, because its id does. Pushing again signs what is there already.

## 3. What makes it safe

- **What comes is hostile until it is checked.** Every piece: size, hash, encoding, file names. A branch only moves to history
  that is complete, safe and on disk, and only from where it was expected. A transfer that breaks off changes nothing.
- **Work has a limit, not only size.** A few kilobytes can describe files, folders or merges that never end. The engine counts
  what a request reads and compares, so it gives the same answer on a busy machine.
- **A token goes to its hub and nowhere else**: only over https, except to this machine, where no proxy gets it, and to no
  other address that the hub names. It is kept like an API key and cannot be read back.
- **mlcd never sees a signing key.** `mlc` runs the person's own `ssh-keygen` or `gpg`, which may ask for a passphrase.
- **What a hub says cannot steer a terminal**, and neither can the name or content of a file that came from it.
- **A working copy never follows a symlink** when it reads, writes or deletes, whoever made it.

## 4. The protocol

`<project>` is `https://<hub>/<owner>/<project>`, with `Authorization: Bearer <token>`. The hub checks who may do that and
passes it on to `/repos/<id>/…` of the engine. Ids are 64 hex digits; 64 zeros are "no branch".

| Request | Body | Answer |
|---|---|---|
| `GET <project>/vcs/refs` | | `{"branches":{"main":"<id>"}}` |
| `POST <project>/vcs/fetch` | `{"want":[id],"have":[id]}` | a pack: what `want` has and `have` does not |
| `POST <project>/vcs/objects` | a pack | `{"received":n}`. No branch moves |
| `POST <project>/vcs/push` | `{"updates":[{"branch","old","new","force"}],"signatures":[{"changeset","format","signature"}]}` | `{"ok":true,"unverified":[id]}`. All branches move or none |

A pack (`application/x-malachite-pack`) is `MLCPACK1`, the number of records (u64, little endian), then the records as the
storage keeps them ([ARCHITECTURE.md](../ARCHITECTURE.md), mlc-vcs), each after all that it needs. So nothing is packed again
to be sent.

Signed is `malachite-changeset <id>` and a line break; `format` is `ssh` (namespace `malachite`) or `openpgp`.

Refusals are `{"error":{"code","message"}}`, with words for people. 409 `stale`: somebody else pushed at that moment.
422 `incomplete`: the hub lacks something that this builds on, so mlcd sends everything that no branch there has.

The engine has more for the website: `inspect`, `merge`, `log`, `tree`, `blob`, `changeset`, `compare`.

## 5. Running a hub

```sh
cargo build --release -p mlc-engine
MLC_ENGINE_SECRET=… target/release/mlc-engine --data /srv/malachite --port 7420    # on 127.0.0.1 only
```

The secret has 32 characters or more (`openssl rand -hex 32`) and the website needs the same; its own README says the rest. One engine per data folder, on a local disk. Copy the folder
from a snapshot of the disk or while the engine is stopped: a copy made while somebody pushes is broken.

## 6. Limits

- A change says "a person" or which agent, not which person: `mlc vcs log` and the app show the changes of others as "you",
  too. The hub knows who pushed.
- The git repository of a clone is a new one: git's own history does not travel.
- 256 MB per file, 1 MB per message, 20 branches per push.
- The engine does not clean up. What was dropped stays on its disk, but nobody can download it.
- Nobody has run the engine on Linux yet.

## 7. Code

`mlc-vcs/src/remote.rs` (what travels and its checks), `mlc-daemon/src/remote.rs` (talking to a hub), `mlc-cli/src/hub.rs` (the
commands, signing), `mlc-engine`. Tests: `mlc-vcs/tests/{remote,input,symlinks,disk_full}.rs`; `mlc-engine/tests/`, where one
kills the engine again and again; `mlc-cli/tests/remote.rs` with two people, a hub that lies and breaks off, and all that they
read in `remote.txt`.
