# Linux: what to know before the work starts

Malachite runs on macOS only. This file is for the person, or the coding agent, who brings the daemon side to a
powerful Linux machine. It says what is there, what is missing, in which order to work, and what the owner wants.

Nothing described as Linux work here is built. The statements come from the code and from runs in a Linux container
(section 10 lists what was run and what was not). Line numbers are from 2026-12-23. Read `CLAUDE.md`
too: its rules hold on Linux as well.

## 1. The one rule that comes first

**An agent never runs on Linux without a sandbox as strict as the one on macOS. If the machine cannot give that sandbox,
no agent starts there, and Malachite says why.**

The code does not keep this rule today. It was written for a system where `/usr/bin/sandbox-exec` always exists. Where
that file is missing:

| Way to run something | What happens without `sandbox-exec` | Where |
|---|---|---|
| `bash`, `run_code`, skill scripts and media tools of a chat agent | Refused (`SandboxUnavailable`). Good. | `mlc-policy/src/sandbox.rs`, `exec_guarded` |
| Claude Code (`claude`) | **Starts with no sandbox**, and gets the daemon's own socket | `mlc-claude-code/src/sandbox.rs` `sandbox_default`; `mlc-daemon/src/backends.rs:41` |
| ADK agents | **Start with no sandbox** | `mlc-daemon/src/adk.rs:212` |
| `delegate` to `claude` | **Starts with no sandbox** (same backend) | `mlc-daemon/src/delegate.rs` |
| `delegate` to `codex` | Only the sandbox of `codex` itself (`--sandbox read-only`), on macOS too | `mlc-daemon/src/delegate.rs`, `cli_args` |
| `delegate` to `gemini` | **No sandbox at all, on macOS too** | same place |

The open cases come from `DaemonConfig::enclosed()` (`mlc-daemon/src/config.rs:212`). It answers "no" when the sandbox is
missing, and the callers then start the agent open.

This was tried: `mlcd` on Linux (with one function replaced so that it compiles) started a test program in the place of
`claude`. That program could read a key file in `~/.ssh`, write outside its folder, and connect to the daemon's socket.
Through that socket an agent can approve its own requests.

So the first change is not a sandbox. It is a refusal:

* On Linux, no sandbox means no agent: not Claude Code, not ADK, not a chat agent, not a `delegate` program.
* `mlcd --no-sandbox` and `MLC_CLAUDE_SANDBOX=0` must not open a way around it there.
* At its start the daemon tries the sandbox for real: it runs a small program inside, which tries what is forbidden. A
  check like "the file exists" or "the kernel is new enough" is not enough.

**Green tests prove nothing about this.** Tests for the sandbox print "skipping" and pass when `sandbox-exec` is missing.
In the container 16 of the 17 tests in `mlc-policy/tests/sandbox.rs` passed that way, and `claude_runs_confined` in
`mlc-claude-code` too. Other tests switch the sandbox off where it is missing (`cfg.sandbox = sandbox_available()` in the
`mlc-daemon` tests `builds.rs`, `run_code.rs`, `media_out.rs`, `media_e2e.rs`, `cutout.rs`, `perceive.rs`). On Linux both
must fail instead. Find them with:

```sh
grep -rn "sandbox_available()\|sandbox-exec" crates --include='*.rs'
```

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
| `mlc-claude-code`, `mlc-adk`, `mlc-providers` | Ways to reach models |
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

Test the crates that compile today:

```sh
cargo test --locked --no-fail-fast -j 2 \
  -p mlc-protocol -p mlc-when -p mlc-llm -p mlc-client -p mlc-store -p mlc-auth -p mlc-providers \
  -p mlc-claude-code -p mlc-adk -p mlc-policy -p mlc-vcs -p mlc-buildstore -p mlc-index -p mlc-memory \
  -p mlc-agent -p mlc-release -p mlc-search -p mlc-skills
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
* A container is good for compiling. It is a bad place for the sandbox: with Docker's default settings,
  `unshare -Ur true` answers "Operation not permitted".

Rules for tests: set `MLC_HOME` to an empty folder, never use the real data folder, never print a key.

## 4. Where it stands

**Compile.** All library crates and `mlc-cli` check without an error. Two crates do not (48 errors):

* `mlc-daemon`, 1 error: `cannot find function sysctlbyname in crate libc`, `src/mac.rs:54`.
* `mlc-subzero`, 47 errors: 37 in `src/proc/darwin.rs`, 7 in `src/daemons.rs`, 3 in `src/schedules.rs`. They are Apple's
  process functions (`proc_pidinfo`, `proc_listallpids`, `proc_pid_rusage`), `kqueue`, `sysctlbyname`, and
  `info.si_pid` / `info.si_status`, which are functions on Linux (`si_pid()`).

The tests of `mlc-daemon` use `mlc-subzero`, and the tests of `mlc-cli` use `mlc-daemon`. So they compile only when both
crates do.

**Run.** With `sysctl` in `mac.rs` replaced by a reader of `/proc/meminfo`, `mlcd` and `mlc` build. `mlcd` starts, creates
its data folder, answers requests, creates a project and agents, and stops cleanly. `mlc` refuses every command:

```
error: Malachite refuses to run without sub-zero.
```

It looks for a LaunchAgent file of macOS.

**Tests.** The test command of section 3: 2,014 passed, 14 failed. (The sandbox tests are among the passed ones, see
section 1.)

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
| `src/proc/darwin.rs` | List of processes, parents, start time, arguments and environment, memory, CPU, disk use | `/proc/<pid>/` `stat`, `cmdline`, `environ`, `io`, `smaps_rollup`; start time is field 22 of `stat` | None, does not compile |
| same, `ProcWatcher` | `kqueue` reports exit and fork at once | `pidfd` for exits; the scan every 500 ms finds new ones; a cgroup per agent finds all | None |
| same, `set_background` | `PRIO_DARWIN_BG` | `nice` and `ionice`, or the weight of a cgroup | None |
| same, `hardware` | `sysctl` for cores, memory, name | `/proc/cpuinfo`, `/proc/meminfo`, limits of the cgroup | None |
| `src/enforce.rs`, `src/supervisor.rs` | Call the module by its name `darwin` | One module per system behind the same functions | None |
| `src/daemons.rs`, `src/schedules.rs` | `waitid` fields, start time of a process | The functions `si_pid()`, `si_status()`; start time as above | None |
| `src/daemons.rs` `group_alive`, `src/schedules.rs:1068` | Asks "does this group still live?" with `killpg(group, 0)` | See the trap below | **Compiles, but answers wrong** |
| `src/launchd.rs`, `src/main.rs` | Installs a LaunchAgent, asks `launchctl` | A systemd user service with `Restart=always`; `loginctl enable-linger` so that it runs without a login | None; there is a trait, `Launchctl` |
| `src/ui.rs` | Starts and watches the app | Off when there is no app (`run_ui`) | Setting exists, is on by default |

**Trap: `killpg(group, 0)`.** If the only process left in a group has ended but nobody has collected it yet, macOS answers
"not permitted" and Linux answers "success" (tried on both). The code reads success as "still alive". On Linux an ended
daemon would look alive until it is collected. The same test is in `mlc-claude-code/src/backend.rs:776` and
`mlc-adk/src/backend.rs:405`. Read the state of the members from `/proc` instead (`Z` is ended).

**`mlc` and the LaunchAgent file.** `require()` in `mlc-client/src/subzero.rs` refuses if the plist file is missing
(`launch_agent_plist()` in `mlc-protocol/src/paths.rs`). `mlc-cli/src/subzero.rs` has the texts.

### mlc-daemon

| File | What it does on macOS | On Linux | Fallback |
|---|---|---|---|
| `src/mac.rs` | Free memory, memory pressure, RAM, cores, free disk. Trait `Mac`; tests use another implementation. | `MemAvailable`, `/proc/pressure/*`, `cpu.max` and `memory.max` of the cgroup | None, does not compile |
| `src/adk.rs` | Sandbox profile for ADK agents | The Linux sandbox | **Runs open** |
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
`src/perceive.rs`: no network, no other program). Their Linux versions need the same.

### mlc-policy

| File | What it does on macOS | On Linux | Fallback |
|---|---|---|---|
| `src/sandbox.rs` | The sandbox for commands: a Seatbelt profile for `sandbox-exec` | Section 6 | Refuses. Good. |
| `src/browsers.rs` | Headless Chromium with `--use-angle=metal`, the owner's browsers in `~/Library/Caches/ms-playwright` | Other flag, `~/.cache/ms-playwright` | None |
| `src/media.rs` | Finds `magick`, `sips`, `ffmpeg` | `magick` and `ffmpeg` | Done; no `sips` |
| `src/pathutil.rs`, `HOME_SECRETS` | Secret places in the home folder | Add the Linux ones, see below | Only the shared ones (`.ssh`, `.aws`, …) |
| `src/pathutil.rs`, `is_protected_path` | System folders | Add `/boot /lib /lib64 /root /run /srv /sys /proc /dev` | Outside the workspace is still asked |
| `mlc-protocol/src/locks.rs` | Programs that are always blocked | Add the Linux ones, see below | Unknown programs are asked |

**Secrets of Linux are not known yet.** The policy allows these today without a question (asked of
`mlcd` with its request `check_command`, with and without `--no-sandbox`). Only the sandbox could stop them:

```
cat /proc/1/environ
cat /etc/shadow
cat /run/secrets/x
cat ~/.mozilla/firefox/x/cookies.sqlite
cat ~/.config/google-chrome/Default/Cookies
cat ~/.local/share/keyrings/login.keyring
```

(File rights protect some of them.) Add also: `.config/chromium`, `.config/BraveSoftware`, `.thunderbird`,
`.config/Slack`, `.config/discord`, `.config/Signal`, `/run/user/<uid>`, and `/proc/<pid>` of all other processes.

**Programs that lead out of a sandbox** are asked today, because they are unknown, and not blocked: `systemd-run`,
`systemctl`, `loginctl`, `at`, `docker`, `podman`, `nsenter`, `unshare`, `bwrap`, `pkexec`, `setcap`, `chattr`, `dbus-send`,
`busctl`. A person can approve them by mistake. Block those that act outside the sandbox. `docker` means root.

### mlc-claude-code

| File | What it does on macOS | On Linux | Fallback |
|---|---|---|---|
| `src/sandbox.rs` | The sandbox for `claude` and all it starts | Section 6 | **Runs open** |
| `src/bridge.rs` | A socket per agent that passes only that agent's requests | Works; its folder must be visible inside the sandbox | Folder in the temp folder. Used only with a sandbox |
| `src/backend.rs:776` | Is the process group alive? | The trap above | Compiles, answers wrong |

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
| `src/manifest.rs:175` | Name of the platform: `macos-aarch64`, `macos-x86_64` | Add `linux-x86_64`, `linux-aarch64` | `unsupported-…`: no release fits |
| `src/bin/mlc-release.rs`, `script/release.sh` | Build and sign a release | Same for Linux files | Refuses |
| `src/layout.rs`, `src/updater.rs` | Remove the quarantine mark | Not needed | Harmless |

Until this is done: build from the repository, no `mlc update`.

## 6. The sandbox

What the macOS sandbox guarantees, and what Linux needs for the same. The right column is a proposal to prove, not a
decision. The profiles are `profile_guarded` in `mlc-policy/src/sandbox.rs`, `claude_profile` in
`mlc-claude-code/src/sandbox.rs`, `sandbox_profile` in `mlc-daemon/src/adk.rs` and `own_profile` in
`mlc-daemon/src/perceive.rs`.

| Guarantee on macOS | On Linux |
|---|---|
| Writes only in the working copy, the temp folders, the sandbox caches, and folders the owner approved | A mount namespace: everything read-only, these folders writable |
| `.git/hooks` in the working copy is never writable; skill folders are read-only | Read-only mounts on top |
| Everything may be read, except secrets: keys, browsers, the daemon's logins and database. Secrets win over every other rule. | Empty mounts over these places |
| Unix sockets only in the working copy, the private temp folder and approved folders. Never the daemon's socket. | Hide `/run`, `/run/user/<uid>`, `/tmp/.X11-unix`, the Docker socket. Abstract sockets need a network namespace or Landlock. |
| Signals only to processes in the same sandbox | A process namespace |
| Terminals of other programs cannot be read or written | A new `/dev/pts`, a new session |
| No way to ask another program to act outside (`open`, AppleScript) | No D-Bus, no systemd, no `at`, no Docker |
| Without network permission: only `localhost` | A network namespace. Its `localhost` is its own, not the machine's: a difference to decide on. |
| Secret variables are removed; tools get their own caches | `tool_env` and `is_secret_env` work as they are |
| On a time limit the whole process group ends | A cgroup, or the process namespace |
| The home folder and `/` are never a working folder | Checked in code already |
| For `claude`: it may write its own state in `~/.claude`, but not its settings, hooks, agents, skills or `CLAUDE.md` | Mount the state folders one by one. Claude replaces some files by renaming; a mount on a single file breaks that. |

What to know about the parts:

* **Landlock alone is not enough.** It can only allow. "Read all, but not `~/.ssh`" and "write here, but not in
  `.git/hooks`" cannot be said in it. Its network rules know ports, not addresses, and not UDP.
* **A mount namespace does most of it.** Bubblewrap (`bwrap`) builds one without root. It needs user namespaces, which
  some distributions switch off for normal users. Then: say so and start no agent.
* **A read-only mount does not stop a socket.** A program can still connect to a socket it can see. Hide it.
* **`/proc` shows secrets.** `/proc/<pid>/environ` of a process of the same user holds its keys. Use a process namespace
  with its own `/proc`.
* Set `no_new_privs`, so that `sudo` and other setuid programs gain nothing. Use seccomp for `ptrace`, `mount`, new
  namespaces, `bpf`, keyrings, `io_uring`, and `TIOCSTI` on terminals.
* GPUs: give `/dev/nvidia*` only to a command that got a GPU, and only its own devices.

**How to prove it.** Port the tests of `mlc-policy/tests/sandbox.rs`, `mlc-policy/tests/places.rs` and
`mlc-claude-code/tests/sandbox.rs`. Add the ways out that exist only on Linux: `systemd-run --user`, D-Bus, the Docker
socket, `/proc/<pid>/environ` and `mem`, `ptrace`, abstract sockets, `TIOCSTI`, a symlink or a hard link to a secret, a new
user namespace inside. Each test must fail when you take its rule away. Run them on the real machine, as a normal user.

## 7. The order of the work

Each step can be tested alone. Do not start the next one before the tests of this one are green.

1. **Refuse without a sandbox** (section 1). Test: with no sandbox, Claude Code, ADK, chat agents and all `delegate`
   programs refuse with a clear sentence, also with `--no-sandbox`. Tests that skipped now fail.
2. **Compile.** `mac.rs` and the process module of sub-zero get one version per system; `si_pid()`, `si_status()`; the
   `killpg` trap. Test: the check command of section 3 has no error, and the macOS build has the same behaviour as before.
3. **Processes.** Tests: `mlc-subzero` `proc`, `daemons`, `schedules`, `e2e`. Kill a parent and see that nothing is left
   over. Look at an ended process that nobody collected.
4. **The sandbox**, behind one interface with one version per system; all four profiles; the lists of secrets and blocked
   programs. Tests: section 6. Only now may a real agent start.
5. **The service.** A systemd user service, `subzero install`, `require()`, the texts. Test: `mlc status` works after a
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

Run, in the official Rust container (Debian 12, aarch64, 4 GB of memory, on a Mac): the commands of section 3; `mlcd` with
the one replaced function and a test program instead of `claude`; the tests of the sandbox with their "skipping" taken
out, which then fail with `SandboxUnavailable`; the `killpg` trap, on both systems. The policy answers in section 5 come
from `mlcd` on macOS.

Not run: anything on a real Linux machine, on x86_64, or on a machine with a GPU. No sandbox of any kind. No systemd, no
btrfs or XFS, no `mlc-subzero` and no test of `mlc-daemon` or `mlc-cli`, because they do not compile. The right column of
the table in section 6 is from the documentation of these systems, not from a test.
