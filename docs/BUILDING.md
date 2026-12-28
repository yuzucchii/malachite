# Building Malachite for Linux, Windows and macOS

One command per platform. The results go to `dist/<platform>/` with a `SHA256SUMS`; nothing is installed, nothing is published, and there is no CI
yet.

A new clone needs `git submodule update --init` first: `gpui/` is a submodule.

| Command | Makes | Where it runs |
|---|---|---|
| `script/build.sh linux` | `mlcd`, `mlc`, `malachite` | anywhere with Docker |
| `script/build.sh windows` | `malachite.exe` | anywhere with Docker |
| `script/build.sh linux windows` | both, at the same time | anywhere with Docker |
| `script/build.sh mac` | `mlcd`, `mlc`, `subzero`, `malachite`, `malachite-ui`, signed by `script/sign-dev.sh` | only on a Mac |
| `script/build.sh check` | nothing: `cargo check` of everything, tests included | anywhere with Docker |
| `script/build.sh test [crate…]` | nothing: the tests that run on Linux, the app's crates by default | anywhere with Docker |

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

## The Windows app and its daemon

`malachite.exe` is the window and its terminal. `mlcd` and the agents run in the container `malachite`; the app talks to it with
`docker exec -i malachite socat …`. The terminal runs on the computer itself, in the Bash of Git for Windows when `git` is on the search path. When nothing answers,
the app starts that container once; it never creates one.

```sh
script/build.sh linux
MLC_PROJECTS=/path/to/projects docker compose -f script/build/compose.yaml up -d
```

The git in the container does not know the settings of yours. If `git config core.autocrlf` says `true`, start it with
`MLC_AUTOCRLF=true` before you keep a project and its git branch the same (`mlc vcs sync <project>`, [specs/git-sync.md](specs/git-sync.md)).

The conversations are in the volume `malachite_data`: never delete it. The container is the only wall around the agents (LINUX.md §1), so do not
start the Linux `mlcd` directly on a machine whose files matter.
