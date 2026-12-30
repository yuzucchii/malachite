# Building Malachite for Linux, Windows and macOS

One command per platform. The results go to `dist/<platform>/` with a `SHA256SUMS`; nothing is installed, nothing is published, and there is no CI
yet.

A new clone needs `git submodule update --init` first: `gpui/` is a submodule.

| Command | Makes | Where it runs |
|---|---|---|
| `script/build.sh linux` | `mlcd`, `mlc`, `subzero`, `malachite` | anywhere with Docker |
| `script/build.sh windows` | `malachite.exe`, and beside it the Linux it brings: `malachite-linux.tar`, `malachite-engine.tar` and its checksum | anywhere with Docker |
| `script/build.sh windows-quick` | `dist/windows-quick/malachite.exe` alone, to look at a change in the app: a small one takes seconds, not a minute. It uses the Linux that is installed. **Never what gets released**: it is larger and less optimized | anywhere with Docker |
| `script/build.sh linux windows` | both, at the same time | anywhere with Docker |
| `script/build.sh mac` | `mlcd`, `mlc`, `subzero`, `malachite`, `malachite-ui`, signed by `script/sign-dev.sh` | only on a Mac |
| `script/build.sh check [crate…]` | nothing: `cargo check` of these crates and their tests, of everything by default | anywhere with Docker |
| `script/build.sh test [crate…]` | nothing: the tests that run on Linux, the app's crates by default. The container may make namespaces, for the tests of the sandbox | anywhere with Docker |
| `script/build.sh test-build`, `test-run`, `test-doc` | the three parts of `test`, one by one: build the test programs, run the ones that were built last, run the examples in the documentation | anywhere with Docker |

`check changed` and `test changed` take the crates that differ from HEAD, new files too, and say which ones. `check` also takes every crate that uses
one of them. A change of `Cargo.toml`, `Cargo.lock` or `gpui/` counts for all crates.

On Windows, run it from Git Bash, or `script\build.ps1 windows` from PowerShell. `CARGO_BUILD_JOBS=8` limits the compiler's jobs. The mac step has not
been run yet since this script exists.

## How it works

* `script/build/Dockerfile` has the tools; the machine needs only Docker and Git. `script/build/container.sh` is what runs inside.
* The sources (what Git tracks, and new files it does not ignore) are copied into the volume `malachite_work` by content, so an unchanged file is not
  compiled again. The volumes `malachite_cargo_registry` and `malachite_cargo_git` keep the dependencies. Deleting the three costs only time.
* Release builds here have no debug information and no symbols.
* **Windows** is compiled with mingw. Direct3D's shaders can only be compiled on Windows, so the results are in `script/build/shaders/`, with the hash
  of the `shaders.hlsl` they came from. When that file changes, `build.sh` runs `compile-shaders.ps1` on Windows, and stops with a message elsewhere.
* The tests run as an ordinary user, because root opens folders that a test has locked. Tests that need macOS programs are left out.
* The test programs of all crates wait in one queue, the longest first, by the times of the last run. Together they have as many threads as the machine
  has cores, because some tests have a time limit; a program counts with its number of tests, at most 6. `mlc-subzero` runs last and alone. The
  output of a program that failed is shown, then a line for each crate, the name of each test that failed, and how long each step took.
* `test-run` refuses when the sources changed after the programs were built.
* **Room.** Every choice of crates gives the dependencies other features, so cargo builds them again and takes none away. Above 150 GB
  (`MLC_BUILD_MAX_GB`) a build first takes away what was not used for the longest time, until 100 GB are left (`MLC_BUILD_KEEP_GB`), but never what
  was used in the last quarter of an hour (`script/build/make-room.py`). Cargo builds a missing part again. While another build runs, nothing is
  taken away. Only when it is not enough, all of our own crates go.
* `malachite-linux.tar` and `malachite-engine.tar` are made only when something in them changed. What they were made of is in `dist/*.made`; delete
  these files to have both made again.

## The Windows app and its daemon

`mlcd` needs Unix, and an agent never runs without a sandbox. So the Windows app brings a Linux: a WSL 2 distribution of its own, called
`Malachite`. Nothing has to be installed or started by hand except WSL itself (`wsl --install --no-distribution`); Docker is only needed to build.

`dist/windows/` is the whole app. Put its files in one folder and open `malachite.exe` (`crates/mlc-client/src/linux.rs`):

1. The first time it creates the distribution from `malachite-linux.tar`. Its disk is `linux/ext4.vhdx` beside the app.
2. When the checksum in `malachite-engine.sha256` is not the installed one, it unpacks `malachite-engine.tar` (`mlcd`, `mlc`, `subzero`) to
   `/opt/malachite/v-<checksum>` and runs `script/build/wsl/install.sh` as root. Agents that are working are stopped by this.
3. It reaches the daemon with `wsl.exe -d Malachite --exec socat …`. A hidden `wsl.exe` keeps the distribution running after the window is closed.

| In the distribution | |
|---|---|
| `/data` | `MLC_HOME`: the conversations and the agents' copies. **`wsl --unregister Malachite` deletes them.** |
| `/mnt/<drive>` | The drives of Windows, for `mlcd` only. A sandbox shows an agent the folder of its project and no other. |
| `/etc/malachite/env` | Written at each installation. `env.local` beside it is for this computer, and stays. |
| `agents-docker.service` | A Docker without root for the agents. It sees `/data/categories` and nothing else of the computer. |

* Programs of Windows cannot be started from in there (`interop` is off): they would be outside every sandbox.
* Claude Code is not part of the package. Its Linux version goes in once: `wsl -d Malachite -u malachite --cd ~ -- bash -lc "curl -fsSL
  https://claude.ai/install.sh | bash"`. It uses the login of the Windows user (`%USERPROFILE%\.claude`). Malachite never reads that login.
* Folders that no agent may ever read go into `/data/policy.toml` (`[defaults] never_read`, docs/LINUX.md §6).
* The terminal of the app runs on Windows itself, in the Bash of Git for Windows when `git` is on the search path.
* `MLC_WSL_DISTRO` names another distribution, for tests.
* The git in there reads `/etc/malachite/gitconfig`: line endings, name, e-mail and whether you sign, as your git on Windows had them when
  this version was installed. `main` and your git branch are kept the same only after `mlc vcs sync <project>`
  ([specs/git-sync.md](specs/git-sync.md)).
