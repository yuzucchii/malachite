# Linux: what to know before the work starts

Malachite was made for macOS. This file is for the person, or the coding agent, who brings the daemon side to a
powerful Linux machine. It says what is there, what is missing, in which order to work, and what the owner wants.

Of the steps in section 7, 1 to 5 are built (compiling, processes, the sandbox, the service); the tables of section 5 say "Done" there.
The statements come from the code and from runs in Linux containers
(section 10 lists what was run and what was not). Line numbers are from 2026-12-23. Read `CLAUDE.md`
too: its rules hold on Linux as well.

## 1. The one rule that comes first

**An agent never runs on Linux without a sandbox as strict as the one on macOS. If the machine cannot give that sandbox,
no agent starts there, and Malachite says why.**

This is built (section 6 says how). Until 2026-12-27 the code did not keep it: where `/usr/bin/sandbox-exec` was missing,
`claude`, ADK agents and `delegate` started open. Now:

| Way to run something | On Linux | Where |
|---|---|---|
| `bash`, `run_code`, skill scripts and media tools of a chat agent | In the sandbox, or refused | `mlc-policy/src/enclosed.rs` |
| Claude Code (`claude`), also for one question and for `delegate` | In the sandbox, or refused | `mlc-claude-code/src/jail.rs` |
| ADK and Grok agents | In the sandbox, or refused | `mlc-daemon/src/jail.rs`, `adk` and `grok` |
| `delegate` to `codex` and `gemini` | In the sandbox, or refused. The working copy is read-only for them. (On macOS `gemini` still has none, and `codex` its own.) | `mlc-daemon/src/jail.rs`, `delegate` |
| The readers of files (`perceive`) | In a narrow sandbox, or "not available" | `mlc-daemon/src/jail.rs`, `narrow` |
| Language servers, and the owner's MCP servers on this computer | In the sandbox of the commands, or refused. An MCP server the owner added with `--no-sandbox` runs open, as on macOS | `mlc-policy/src/enclosed.rs`, `program` |

* Without a sandbox `mlcd` itself runs, so that the owner can read why. Making an agent is refused with the reason, and agents
  that were on read as failed with it. `Jail::command` in `mlc-jail` asks again before every start, so no caller can forget.
* `mlcd --no-sandbox` and `MLC_CLAUDE_SANDBOX=0` have no effect, and the log says so.
* At its start the daemon tries the sandbox for real (`mlc_jail::prove`): it runs itself inside as a small program that tries what
  is forbidden, once with network and once without. The answer counts until the next start.

**Tests of the sandbox fail on Linux where there is none.** `there_for_a_test()` of `mlc-policy` skips only on macOS. In a
container they need the options that `script/build.sh test` passes. `mlc-daemon/tests/linux_no_sandbox.rs` checks the refusals and
`linux_sandbox.rs` a real `mlcd`.

## 2. What the harness is made of

Four programs:

| Program | Crate | Job |
|---|---|---|
| `mlcd` | `mlc-daemon` | The daemon. Owns all state: database, version history, index, agents. Listens on a Unix socket. |
| `mlc` | `mlc-cli` | The command line. Also the bridge through which Claude Code reaches the daemon's tools. |
| `subzero` | `mlc-subzero` | Starts `mlcd`, watches every process Malachite starts, ends what is left over, keeps the budget. |
| `malachite`, `malachite-ui` | `mlc-ui-*` | The desktop app. It stays on the Mac. |

The library crates under them:

| Crates | Job |
|---|---|
| `mlc-protocol`, `mlc-llm`, `mlc-client`, `mlc-when` | Shared types, requests, paths, settings, times |
| `mlc-policy` | Decides which command is allowed, asked or denied. Runs commands in the sandbox. |
| `mlc-agent` | The loop of a chat agent and its tools |
| `mlc-claude-code`, `mlc-adk`, `mlc-grok`, `mlc-providers` | Ways to reach models |
| `mlc-store`, `mlc-vcs`, `mlc-buildstore`, `mlc-index`, `mlc-memory` | Database, version history, packed build folders, code index, memory |
| `mlc-auth`, `mlc-release`, `mlc-search`, `mlc-skills` | Logins and keys, signed releases, web search, skills |

Only `mlc-daemon` joins them. `docs/ARCHITECTURE.md` has a section for each crate; read it before you change the crate.

All data is in one folder: `$MLC_HOME`, or else `$XDG_DATA_HOME/malachite` (`~/.local/share/malachite`) on Linux. The top
of `mlc-protocol/src/paths.rs` lists what is in it. Each agent works in its own copy of the project in that folder, never
in the project folder itself.

The provider `custom:mock` needs no account and no network. Use it for tests.

## 3. Build and test

You need Rust (1.100.1 was used), a C compiler, and for the tests `python3` and `ps`. The repository has a submodule,
`gpui/`. You need it for the daemon too: Cargo reads the manifests of all crates, also those of the app. Without it, Cargo
stops with `no matching package named gpui found`.

```sh
git submodule update --init
```

Check the daemon side only. The app crates do not belong to this work.

```sh
cargo check --locked --keep-going -p mlc-daemon -p mlc-cli -p mlc-subzero
```

Test:

```sh
cargo test --locked --no-fail-fast -j 2 \
  -p mlc-protocol -p mlc-when -p mlc-llm -p mlc-client -p mlc-store -p mlc-auth -p mlc-providers \
  -p mlc-claude-code -p mlc-adk -p mlc-grok -p mlc-policy -p mlc-vcs -p mlc-buildstore -p mlc-index -p mlc-memory \
  -p mlc-agent -p mlc-release -p mlc-search -p mlc-skills -p mlc-subzero -p mlc-cli -p mlc-daemon
```

`-j 2` is for a machine with 4 GB: with more, the linker ran out of memory. Leave it away on a large machine.

The same from any machine with Docker, in the main folder of the repository:

```sh
docker run --rm --init --memory 4g \
  --user 1000:1000 --tmpfs /home/dev:uid=1000 -e HOME=/home/dev \
  -e CARGO_HOME=/tmp/cargo -e CARGO_TARGET_DIR=/tmp/target -e MLC_HOME=/tmp/mlc \
  -v "$PWD":/src:ro -w /src rust:1.100.1-bookworm \
  cargo check --locked --keep-going -p mlc-daemon -p mlc-cli -p mlc-subzero
```

* `--init` matters. Without it nobody collects ended processes, and three tests fail ("grandchild survived").
* Do not test as root: root may write everywhere. The home folder must not lie in `/tmp`, or tests of the policy fail.
* The sandbox needs `bwrap` and, in a container, the `--security-opt` options of section 6. `script/build.sh test <crate>` has both.

Rules for tests: set `MLC_HOME` to an empty folder, never use the real data folder, never print a key.

## 4. Where it stands

**Compile.** Everything on the daemon side checks without an error.

**Run.** `subzero`, `mlcd` and `mlc` work together: sub-zero starts `mlcd`, watches what it starts and ends what is left over.
systemd starts sub-zero (`mlc subzero install`, or `subzero install --system` for a machine set up by an installer). Without
systemd, start `subzero run` and leave it running; `mlc` accepts that on Linux.

**Tests.** On 2026-12-23, without a sandbox and before `mlc-daemon` and `mlc-subzero` compiled, the other crates of section 3 gave
2,014 passed, 14 failed.

| Failed | Why |
|---|---|
| 7 in `mlc-buildstore/tests/store.rs` | They compare the time a file was created, which cannot be set on Linux |
| 3 in `mlc-buildstore/src/learn.rs` | Not looked into. Likely: Linux gives files a time that can be a few ms behind the clock, so a file seems older than the command that wrote it. If so, the learning of build folders is wrong too, not only the test. |
| `mlc-policy` `granted_paths_are_validated` | Expects that `/Users` is refused as a parent of the home folder; on Linux that is `/home` |
| `mlc-policy` `what_bash_or_zsh_runs_is_seen` | Needs `zsh`. With `zsh` installed it did not end; one `cat` waited for more than 9 minutes |
| `mlc-vcs` `concurrent_puts_during_seal_lose_nothing` | Not always; needs another thread to run in time |
| `mlc-vcs` `abort_leaves_the_target_untouched` | Not always (passed in an earlier run); not looked into |

## 5. Every place that is made for macOS

"Fallback" means: this is what the code does on Linux now.

### mlc-subzero

| File | What it does on macOS | On Linux | Fallback |
|---|---|---|---|
| `src/proc/` | `darwin.rs`: list of processes, parents, start time, arguments and environment, memory, CPU, disk use | `linux.rs`: the same functions from `/proc/<pid>/` | Done |
| same, `ProcWatcher` | `kqueue` reports exit and fork at once | `pidfd` for exits; new processes are looked for every 25 ms, and by the scan every 500 ms | Done. No cgroup per agent |
| same, `set_background` | `PRIO_DARWIN_BG` | `nice` 10 and idle disk priority, for every thread | Done |
| same, `hardware` | `sysctl` for cores, memory, name | `/proc/cpuinfo`, `/proc/meminfo`, limits of the cgroup | Done |
| `src/daemons.rs`, `src/schedules.rs` | An ended process and its group | Shared code in `src/proc/common.rs`; the trap below | Done |
| `src/launchd.rs`, `src/systemd.rs` | Installs a LaunchAgent, asks `launchctl` | A systemd service, of the user or of the system | Done |
| `src/ui.rs` | Starts and watches the app | `run_ui` is off unless the app is there and there is a display | Done |

**Trap: `killpg(group, 0)`.** If the only process left in a group has ended but nobody has collected it yet, macOS answers
"not permitted" and Linux answers "success" (tried on both). The code reads success as "still alive". On Linux an ended
daemon would look alive until it is collected. So never ask with `killpg` yourself: `mlc_protocol::process::group_alive`
reads the state of the members from `/proc` (`Z` is ended), and all callers use it.

**A process that leaves its group.** When only the leader of a daemon is killed, sub-zero ends the daemon's process group. A
child with a session of its own (`setsid`) stays, in sub-zero's list, until sub-zero itself ends. macOS does the same.

**The service.** There are two, and only one at a time (`mlc-protocol/src/service.rs` finds out which):

| | Of the user | Of the system |
|---|---|---|
| Set up with | `mlc subzero install`, as that user | `subzero install --system --user <name> [--env-file <file>]`, as root |
| File | `~/.config/systemd/user/malachite.service` | `/etc/systemd/system/malachite.service` |
| Runs | while the user is logged in, or always after `loginctl enable-linger` | from boot, as that user, never as root |
| Settings | `MLC_HOME` is in the unit | `<file>`, and `<file>.local` if it is there; everything the daemon starts inherits them |
| Set up again | leaves a running service with the same unit alone | always starts it again, so new programs take over |

* Both restart sub-zero whenever it ends. Stopping the service ends everything in its cgroup, also what left its process group,
  after at most 30 seconds. Containers that agents started belong to Docker's service, not to this one.
* If `subzero` lies in a versioned folder and `current` beside it is a link to that folder, the unit names the path through
  `current`.
* On Linux a sub-zero that somebody started by hand counts too: `mlc` asks the socket, not only for the file of the service.

**Open: two sub-zeros of one user.** The runner of an ADK agent carries sub-zero's tag but not `MLC_HOME`
(`mlc-adk/src/backend.rs` empties its environment). Another sub-zero of the same user, with another data folder, takes it into
its list and ends it when it shuts down itself (`terminate_all` in `mlc-subzero/src/supervisor.rs`). The code is the same on
macOS. So do not run the tests of `mlc-adk` next to those of `mlc-subzero`.

### mlc-daemon

| File | What it does on macOS | On Linux | Fallback |
|---|---|---|---|
| `src/mac.rs` | Free memory, memory pressure, RAM, cores, free disk. Trait `Mac`; tests use another implementation. | `MemAvailable`, `/proc/pressure/memory` and the limits of the cgroup (`mlc-protocol/src/machine.rs`) | Done |
| `src/adk.rs`, `src/grok.rs` | Sandbox profiles for ADK and Grok agents | `src/jail.rs` | Done |
| `src/storage/changes.rs` | FSEvents: which folders changed | `fanotify` or `inotify` | Reads every folder at each look |
| `src/storage/disk.rs` | Sizes with `getattrlistbulk`, shared copies, locked files | `statx`, `FIEMAP` for shared parts, `FS_IOC_GETFLAGS` | Reads folder by folder. Shared files count twice, locked files are not seen |
| `src/send_files.rs` | Copies with `fclonefileat` | `FICLONE` | Normal copy |
| `src/media.rs` | Path of an open file (`F_GETPATH`) | `/proc/self/fd` | Done |
| `src/open_files.rs` | Raises the limit of open files to 10,240 | Same call | Done |
| `src/perceive.rs`, `src/perceive/image.rs` | Images with `sips` | ImageMagick or libvips | PNG and JPEG within the limits go through; others: "not on this Mac" |
| `src/perceive/pdf.rs` | PDF text and pages with PDFKit (`osascript`) | `pdftotext`, `pdftoppm` | Not available |
| `src/perceive/office.rs` | Office files with `textutil` | LibreOffice or pandoc | Not available |
| `src/perceive/audio.rs` | `afconvert`, `afinfo` | `ffmpeg` | WAV and MP3 go through |
| `src/perceive/cutout.rs`, `src/cutout_tool.rs` | Cuts out figures with Apple Vision | A model of your choice, or say "not available" | Not available |

These tools read files that agents or strangers made. Each runs in a very narrow sandbox on macOS (`own_profile` in
`src/perceive.rs`: no network, no other program). `narrow` in `src/jail.rs` is the same for Linux, and `exec_narrow` starts a program in it;
the Linux versions of the tools have to use that.

### mlc-policy

| File | What it does on macOS | On Linux | Fallback |
|---|---|---|---|
| `src/sandbox.rs` | The sandbox for commands: a Seatbelt profile for `sandbox-exec` | `src/enclosed.rs`, section 6 | Done |
| `src/browsers.rs` | Headless Chromium with `--use-angle=metal`, the owner's browsers in `~/Library/Caches/ms-playwright` | `--use-angle=swiftshader`, `~/.cache/ms-playwright` | Done, not tried with a real browser |
| `src/media.rs` | Finds `magick`, `sips`, `ffmpeg` | `magick` and `ffmpeg` | Done; no `sips` |
| `src/pathutil.rs`, `HOME_SECRETS` | Secret places in the home folder | `LINUX_HOME_SECRETS`, `linux_secrets` | Done |
| `src/pathutil.rs`, `is_protected_path` | System folders | Those of Linux too | Done |
| `mlc-protocol/src/locks.rs` | Programs that are always blocked | Those of Linux too, see below | Done |

**The secrets of Linux** are closed in the sandbox, and the policy refuses a command that names one. Among them:

```
cat /proc/1/environ
cat /etc/shadow
cat /run/secrets/x
cat ~/.mozilla/firefox/x/cookies.sqlite
cat ~/.config/google-chrome/Default/Cookies
cat ~/.local/share/keyrings/login.keyring
```

Also the other Chromium browsers, Thunderbird, Slack, Discord, Signal, `/run/user/<uid>`, the data of Flatpak and Snap programs, and the
keys in `/etc/ssh`. Of `/proc` a program sees only its own processes.

**Programs that lead out of a sandbox** are blocked: `systemd-run`, `systemctl`, `loginctl`, `machinectl`, `at`, `batch`, `nsenter`,
`unshare`, `bwrap`, `chroot`, `pkexec`, `run0`, `setcap`, `chattr`, `dbus-send`, `gdbus`, `busctl`, and `cmd.exe`, `powershell.exe`,
`pwsh.exe`, `wsl.exe`. `docker` and `podman` are asked: they find no socket unless the owner gives one (section 6, Settings).

### mlc-claude-code

| File | What it does on macOS | On Linux | Fallback |
|---|---|---|---|
| `src/sandbox.rs` | The sandbox for `claude` and all it starts | `src/jail.rs`, section 6 | Done |
| `src/bridge.rs` | A socket per agent that passes only that agent's requests | Its folder is shown below `/run/malachite` | Done |
| `src/backend.rs`, `src/oneshot.rs` | Is the process group alive? | The trap above | Done |

Never read the login data of Claude yourself, and never pass `--dangerously-skip-permissions`.

### mlc-auth

| File | What it does on macOS | On Linux | Fallback |
|---|---|---|---|
| `src/store.rs` | Logins in files with mode 0600. The Keychain only with `MLC_TOKEN_STORE=keychain`. | Files are enough; Secret Service if you want | Files. The setting is ignored without a word: say so instead |
| `src/keys.rs`, `src/google_adc.rs` | "Is this the real data folder?" | Both must give the same answer | `google_adc.rs:159` ignores `XDG_DATA_HOME`, `keys.rs:41` follows it |

### mlc-vcs

| File | What it does on macOS | On Linux | Fallback |
|---|---|---|---|
| `src/fsutil.rs` `clone_file` | A copy that takes no space (APFS) | `FICLONE` on btrfs, or XFS with reflinks | Full copy: every agent's working copy takes its full size |
| `src/fsutil.rs` `has_own_xattrs` | Files with extra attributes are not shared | Must be real as soon as `FICLONE` is there | Always "no" |
| `tests/fp_cache.rs` | Tests of the shared copies | Run them on a file system with reflinks | macOS only |

### mlc-buildstore

Most of `src/sys.rs` and `src/in_use.rs` has a Linux version already (attributes, `renameat2`, `syncfs`, `/proc`). Missing:
the flags "immutable" and "append only", and the space a file has for itself (`private_size`). The time a file was created
cannot be set on Linux. The tests compare it and fail; decide what they should compare there.

### mlc-release

| File | What it does on macOS | On Linux | Fallback |
|---|---|---|---|
| `src/manifest.rs` | Name of the platform: `macos-aarch64`, `macos-x86_64` | `linux-x86_64`, `linux-aarch64` | Done |
| `src/bin/mlc-release.rs` | Signs a release and makes its manifest | Knows both platforms | Done |
| `script/release.sh` | Builds a release | Same for Linux files | Refuses |
| `src/layout.rs`, `src/updater.rs` | Remove the quarantine mark | Not needed | Harmless |

Until this is done: build from the repository, no `mlc update`.

## 6. The sandbox

The guarantees are those of the macOS profiles: `profile_guarded` in `mlc-policy/src/sandbox.rs`, `claude_profile` in
`mlc-claude-code/src/sandbox.rs`, `sandbox_profile` in `mlc-daemon/src/adk.rs` and `own_profile` in
`mlc-daemon/src/perceive.rs`. On Linux the crate `mlc-jail` gives them. Its users fill in a `Jail`; it alone knows how.

| Guarantee on macOS | On Linux |
|---|---|
| Writes only in the working copy, the temp folders, the sandbox caches, and folders the owner approved | A mount namespace: everything read-only, these folders writable. `/tmp` is a folder of the working copy's own. |
| `.git/hooks` in the working copy is never writable; skill folders are read-only | Read-only mounts on top |
| Everything may be read, except secrets. Secrets win over every other rule. | Empty mounts with no rights over these places. The folder around a single secret file is built anew from its other entries, because a mount on a file falls off when somebody replaces the file. |
| Unix sockets only in the working copy, the private temp folder and approved folders. Never the daemon's socket. | `/run` is empty but for what programs need, `/tmp` is private, and every other socket that exists is covered. Landlock keeps out abstract sockets. |
| Signals only to processes in the same sandbox | A process namespace with its own `/proc` |
| Terminals of other programs cannot be read or written | A new `/dev/pts`, a new session, `TIOCSTI` refused |
| No way to ask another program to act outside (`open`, AppleScript) | No D-Bus, no systemd, no Docker, no `at`; under Windows no `/init`, no `/run/WSL`, no `AF_VSOCK` |
| Without network permission: only `localhost` | A network namespace. Its `localhost` is its own. |
| Secret variables are removed; tools get their own caches | The same code, and the names of ways out (`DBUS_SESSION_BUS_ADDRESS`, `SSH_AUTH_SOCK`, `WSL_INTEROP`, …) are removed |
| On a time limit the whole process group ends | SIGKILL to the group ends bubblewrap, and with it the whole process namespace |
| The home folder and `/` are never a working folder | Checked in code, as before |
| For `claude`: it may write its own state in `~/.claude`, but not its settings, hooks, agents, skills or `CLAUDE.md` | The state folders are writable mounts. The login is in a folder shown a second time (`CLAUDE_SECURESTORAGE_CONFIG_DIR`), where everything else is covered. |

Also: `no_new_privs`, no capabilities, and a seccomp filter that refuses `ptrace`, `mount` and its relatives, new user namespaces,
`bpf`, keyrings, `io_uring`, `TIOCSTI` and unusual kinds of sockets.

**What the machine needs.** `bwrap` (the package `bubblewrap`), user namespaces for it, seccomp, and Linux 6.12 or newer (Landlock ABI
6). Ubuntu keeps user namespaces from programs without an AppArmor profile: give `/usr/bin/bwrap` one. In Docker the container needs
`--security-opt seccomp=unconfined --security-opt apparmor=unconfined --security-opt systempaths=unconfined`; with Docker's defaults
no agent starts, and `mlcd.log` says why.

### Inside WSL

The daemon knows WSL by `/proc/sys/fs/binfmt_misc/WSLInterop*` or by "microsoft" in the name of the kernel. Then:

* Every drive of Windows is hidden, wherever it is mounted: all mounts of the types 9p, drvfs and virtiofs, and bind mounts of
  them. Shown, read-only, are the root folder of the agent's project and folders the owner granted, with the right that was granted.
  The daemon's file tools keep to the same rule.
* Windows programs cannot be started, and the `PATH` of `mlcd` loses the folders of Windows.

### Settings

| Setting | What it does |
|---|---|
| `[defaults] never_read = ["/projects/general"]` in `policy.toml` | Folders no agent ever reads, whatever else is granted. Counts from the next start of `mlcd`. An entry that is no full path stops the start. |
| `MLC_GROK_ACCOUNT_DIR=/mnt/c/Users/me/.grok` | The Grok CLI uses the sign-in of this folder and nothing else in it (`specs/grok.md`). |
| `MLC_CLAUDE_ACCOUNT_DIR=/mnt/c/Users/me/.claude` | Claude Code uses the login of this folder and nothing else in it. Its own state, settings and history are in `$MLC_HOME/claude`. Malachite never opens the login; `mlc_claude_code::login_there()` says whether the file exists. |
| `CLAUDE_CONFIG_DIR` | Where it is set, it takes the place of `~/.claude`, also outside the home folder |
| `MLC_AGENT_DOCKER=/path/docker.sock` | The socket of a Docker for agents: separate, rootless, seeing only the agents' folders. It is shown inside, `DOCKER_HOST` points to it, and `docker` runs without a question. The machine's own Docker is refused. |

All are read when `mlcd` starts.

### Where it differs from macOS

Weaker:

* **A guarded file of `claude` that is replaced from outside** (the owner's own Claude Code writes `settings.json` anew) loses its cover. The
  daemon looks once a second and stops the agent. In that second the agent could write the new file. An entry that is new in the
  folder of the login (not one of the guarded ones) can be read until the agent's next turn.
* **A socket that a program of the machine makes later**, in a place that is shown, is not covered for a sandbox that already runs. Nor is
  one that was bound with a relative path. `/run`, `/tmp` and the daemon's own are not affected.
* **With `MLC_AGENT_DOCKER`** a container has the network and the folders of that Docker, whatever the command may do.
* **`codex` and `gemini`** have the network, and `codex` runs its commands without its own sandbox inside ours. They can write into the
  owner's login file, because they renew it.
* **A project whose root is itself a home folder of Windows** shows the secrets in it. Close them with `never_read`.
* Missing guarded files are made, empty, in the owner's `~/.claude`.

Stricter or only different:

* `/tmp` is private to a working copy. The daemon's file tools see the machine's, and `claude` has another than the commands.
* A command without network has a `localhost` of its own: a server and its client have to run in one command.
* Process numbers begin at 1 inside. No GPU devices: give `/dev/nvidia*` only to a command that got a GPU (step 10).
* Files that somebody makes later at the top of the home folder do not appear in a sandbox that already runs. In a folder with more
  than 1,500 entries a secret file gets a plain mount instead.
* A granted path that does not exist is made: a file if its name has an extension, else a folder.
* `.git/hooks` is made in every working copy, to be covered.

**How it is proved.** `mlc-policy/tests/sandbox.rs`, `places.rs` and `mlc-claude-code/tests/sandbox.rs` run on both systems.
`mlc-policy/tests/ways_out.rs`, `agent_docker.rs`, `mlc-claude-code/tests/enclosed.rs` and `mlc-jail` have the ways out that only
Linux has. `it_does_not_hold_without_any_of_its_rules` in `mlc-jail` takes the rules away one by one, and each time the proof must fail.

## 7. The order of the work

Each step can be tested alone. Do not start the next one before the tests of this one are green.

1. **Refuse without a sandbox** (section 1). Built.
2. **Compile** (built). `mac.rs` and the process module of sub-zero get one version per system; `si_pid()`, `si_status()`; the
   `killpg` trap. Test: the check command of section 3 has no error, and the macOS build has the same behaviour as before.
3. **Processes** (built). Tests: `mlc-subzero` `proc`, `daemons`, `schedules`, `e2e`. Kill a parent and see that nothing is left
   over. Look at an ended process that nobody collected.
4. **The sandbox** (section 6). Built; section 10 says what was not tried.
5. **The service** (built). A systemd service, `subzero install`, `require()`, the texts. Test: `mlc status` works after a
   reboot without a login. Then run all tests of `mlc-daemon` and `mlc-cli`.
6. **Disk.** `FICLONE`, sizes of shared files, changed folders. Test: 100 working copies of a large project on btrfs or XFS
   take little more space than one. On ext4 it works, but takes full size, and Malachite says so.
7. **Media tools**, each in its narrow sandbox, or a clear "not available on Linux".
8. **Releases** for Linux.
9. **The machine decides** (rulings 20 and 21): all numbers of section 8 come from one module. Test with simulated
   machines, then on the real one. Give numbers before and after.
10. **GPUs** (ruling 23). First with a fake `nvidia-smi`, then on the real cards.
11. **The Mac app with a daemon on the server** (ruling 22), through the owner's SSH.
12. **Several machines** (ruling 24).

The macOS side must stay as it is. The owner uses it every day.

## 8. The fixed numbers

These numbers were chosen for a Mac with 10 cores and 16 GB. A large machine stands idle behind them.

| Number | Value | Where | Setting |
|---|---|---|---|
| Agents online | 8 | `mlc-protocol/src/lifecycle.rs:38` | `agents.max_online` |
| Agents of one workflow at once | 40, at most 64 | `mlc-protocol/src/pragma.rs:27` | `agents.pragma.max_parallel` |
| Agents of all workflows at once | 64 | `mlc-daemon/src/workflow/room.rs:24` | none |
| More agents per step, and always allowed | 8, and 2 | `room.rs:26`, `:28` | none |
| Agents per workflow in all | 300, at most 1,000 | `pragma.rs:31` | `agents.pragma.max_agents` |
| Tasks and phases per workflow | 200 and 20 | `mlc-protocol/src/workflow.rs:43` | none |
| Memory counted per agent | 400 MB with a program such as `claude`, 40 MB with an API | `room.rs:36` | none |
| Memory kept free | 3 GB | `room.rs:34` | none |
| Free disk to start more agents | 15 GB, and 3 GB for one | `room.rs:30` | none |
| Builds at once | the smaller of cores / 4 and (memory − 4 GB) / 5 GB | `mlc-daemon/src/build_slots.rs:106` | `agents.pragma.builds`, at most 32 |
| Jobs of one build | cores / builds at once | `build_slots.rs`, `jobs_env` | none |
| Checks at once per workflow | 3 | `mlc-daemon/src/workflow/judge.rs:29` | none |
| PDF pages read at once | 3 | `mlc-daemon/src/perceive/service.rs:55` | none |
| Agents an agent may start | 2 levels, 6 each, 24 in all | `mlc-protocol/src/tuning.rs:254` | `agents.spawn.*` |
| Threads of the index | at most 12 | `mlc-index/src/index.rs:657` | none |
| Database | 4 readers, 1 writer | `mlc-store/src/lib.rs:47` | none |
| Threads that compress builds | half of the cores | `mlc-daemon/src/builds.rs`, `cores() / 2` | none |
| Open files | 10,240 | `mlc-daemon/src/open_files.rs:9` | none |
| Free disk that counts as little | 20 GB | `builds.rs`, `TIGHT` | none |
| Memory sub-zero keeps free | 4 GB | `mlc-subzero/src/budget.rs:34` | `[budget]` in `subzero/config.toml` |
| GPU memory | 12 GB, assumed | `budget.rs:35` | same |
| Kept for `mlcd` and the app | 1.5 GB and 1 core | `budget.rs:37` | none |

* `agents.max_online` (8) and `agents.pragma.max_parallel` (40) are separate limits. Look at both.
* The rule for builds is written twice: `automatic` in `build_slots.rs` has no upper limit, `automatic_builds` in
  `pragma.rs` stops at 32. Make it one.
* Two numbers are stored in small types: `max_parallel` in 8 bits, `max_agents` in 16 bits. A larger range changes the
  shared protocol; `CLAUDE.md` says how to do that.

These are not about capacity and stay: budgets in money, limits of the providers, sizes of files and texts.

## 9. What the owner wants

The owner's words: "Every core that the system is not using is a core wasted … This harness is future proof. Make that
happen."

The machines are a Mac with 10 cores and 16 GB today, and next NVIDIA B200 and B300 servers: Linux, hundreds of cores,
hundreds of GB of GPU memory. The five rulings follow word for word. **None of them is built.** They were written on the
Mac: "this Mac" and "here" mean that machine, "this phase" means this work.

20. **The machine decides, not a constant.** One module measures cores, memory, disk, GPUs and the pressure on each, live.
    Every limit about capacity (agents online, agents at once in a workflow, build turns, index and scan threads, judge
    and page workers, build jobs per command) comes from it. "Automatic" is the default; a number the owner chose stays
    as chosen; the old maxima (64 at once, 1,000 per workflow, 12 index threads) go or become a check against nonsense.
    Limits that protect money, a provider's rate limit or correctness are no capacity limits and stay.
21. **Work-conserving.** While work waits and there is memory for it, no core stays idle: start more until cores or
    memory are full, step back before the machine swaps, and let the owner's own programs and the app go first (low
    priority for agents' builds, not a reserve that lies idle). Never invent work to look busy. On this Mac memory runs
    out before cores do; the measure is finished work per hour. `mlc status` and the app say in one line what the limit is
    right now ("12 builds running, memory is the limit").
    Test with simulated machines through the same trait: 10 cores and 16 GB; 256 cores, 2 TB and 8 GPUs; 4,096 cores;
    1 core and 2 GB. Show with 1,000 mock agents that the daemon itself is not the bottleneck (locks, SQLite, events,
    memory per agent), and correct what is.
22. **The daemon side runs on Linux** (x86_64 and aarch64), headless: `mlcd`, `mlc` and sub-zero. The desktop app stays on
    the Mac. The parts that differ (process table, supervisor service, file cloning, trash, secrets, sandbox) stand behind
    traits with one implementation per system. The sandbox on Linux is as strict as on macOS (Landlock and seccomp or
    what proves right), and where the kernel cannot give that, agents do not run there: say so, never run them open.
    What was not run on a real Linux is reported as not run. Reaching a daemon on a server from the Mac's app goes
    through the owner's own SSH (a forwarded socket), no new network port; if that is more than this phase can do well,
    write the design and leave it.
23. **GPUs are a resource like build turns.** Found through the driver's own tool (`nvidia-smi`, on a Mac Metal), shown in
    `mlc status`; an agent's command asks for GPUs or GPU memory and gets devices of its own (`CUDA_VISIBLE_DEVICES`),
    waits in line otherwise, and gives them back however it ends. Models served on the machine itself (any
    OpenAI-compatible server) work as a custom provider with as many requests at once as the server takes; document it.
    Tested with a fake `nvidia-smi`; there is no NVIDIA card here, so no statement about speed on one.
24. **Both directions.** The owner: "every optimization has to be both horizontal and vertical."
    *Vertical*: one machine is used fully (20, 21), and the same work costs less: measure where time and memory go with
    many agents, correct the largest causes first, and give before and after numbers. No optimization without one.
    *Horizontal*: several machines work as one harness. Where an agent's working copy lives and its commands run becomes
    a "place" behind one trait; this machine is the first implementation, another machine reached through the owner's
    own SSH the second (no new network port, no key read or copied by Malachite). One `mlcd` stays the only owner of the
    state. Work goes to the place with room, and to the one that has what it needs (GPU, macOS, the project's files
    already there); files travel as the version history's missing pieces only. A place that goes away: its tasks wait or
    start again elsewhere, no saved work is lost, nothing runs twice. Commands: `mlc machines` (list, add, remove).
    A place without a sandbox as strict as here gets no agents. Off until the owner adds a machine.
    Tested with two Linux containers on this Mac if Docker's daemon runs; what was not run is reported as not run.

One more rule holds for all work here: no hacky solutions. Fix the cause. If the clean way is much larger than expected,
say so and ask.

## 10. What was run, and what was not

**The sandbox (2026-12-27)**, in a Debian container on x86_64, with the kernel 6.18 of WSL2 and bubblewrap 0.12.0, as an ordinary user:

* The tests of `mlc-jail`, `mlc-policy`, `mlc-claude-code`, `mlc-adk`, `mlc-daemon`, `mlc-protocol`, `mlc-agent` and `mlc-llm`; all passed.
  17 rules of `mlc-jail` and 6 of Claude Code were taken away one at a time, and each time a test failed.
* `mlcd` in a container with Docker's default settings: it starts, says in the log why no agent can run, and starts none.
* The real `claude` 2.1.358 in the sandbox, without network and with a made-up login: it starts a session, finds the login in its second
  folder with `MLC_CLAUDE_ACCOUNT_DIR`, and writes its state where it should.

Not run: a WSL distribution of its own (the drives of Windows were real 9p mounts in a container), any other Linux or a machine without
WSL, aarch64, Ubuntu's AppArmor rule. No answer of a real model through the sandbox, no renewal of a real login, on a drive of Windows or
elsewhere. `codex`, `gemini`, Google's ADK, a browser and a real rootless Docker were not tried; stand-ins were used. The macOS profiles
were not changed, and the crates of the sandbox and the daemon pass a type check for macOS (`cargo check` with a stand-in for the C compiler),
but nothing was built or run on a Mac.

**Before that (2026-12-23).** Run, in the official Rust container (Debian 12, aarch64, 4 GB of memory, on a Mac): the commands of section 3; `mlcd` with
the one replaced function and a test program instead of `claude`; the tests of the sandbox with their "skipping" taken
out, which then fail with `SandboxUnavailable`; the `killpg` trap, on both systems. The policy answers in section 5 come
from `mlcd` on macOS.

Run for steps 2, 3 and 5, on x86_64, in containers on Docker Desktop (kernel of WSL2, Debian 13): the tests of `mlc-subzero`,
`mlc-client`, `mlc-release`, `mlc-cli` and `mlc-daemon`; and with systemd 257 as the first process of the container both
services: set up, killed, stopped, removed, and after a restart of the container with nobody logged in. New programs were put
in place only under the service of the system.

Not run: anything on a real Linux machine, in a WSL distribution, on aarch64 (for steps 2, 3 and 5), or on a machine with a
GPU, and no btrfs or XFS.
