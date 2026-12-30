# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is
Malachite is a multi-agent coding harness. It has a headless Rust core (the daemon `mlcd`, the command line `mlc`,
the supervisor `subzero`) and a GPUI desktop client (`malachite`). Projects are "categories" that hold text channels
and forums. Each agent lives in its own channel or forum thread and can read every room in its category.

`docs/ARCHITECTURE.md` describes every crate. Read the section of a crate before you change it. `docs/specs/` has one
document per feature. Decisions taken without the owner are in `docs/DECISIONS.md`. `docs/ROADMAP.md` says what is
built and what is not.

## Commands
```sh
cargo check --workspace                 # type-check everything
cargo clippy --workspace --all-targets
cargo test -p mlc-vcs                   # the tests of one crate
cargo test -p mlc-policy parse::        # tests that match a filter
cargo test -p mlc-daemon --test e2e -- --nocapture   # one test file, with its output
cargo run -p mlc-cli --bin mlc -- version            # also: <binary> --build-info
cargo run -p mlc-vcs --bin mlc-vcs-dev -- fsck <repo-dir>   # storage check for developers; stop mlcd first
cargo run -p mlc-release --features sign --bin mlc-release -- --help   # the maintainer's tool: keygen, manifest, sign, verify
```

To try the program without touching the owner's data, start all three parts with a temporary data dir. `mlcd` and `mlc`
refuse to work without sub-zero.

```sh
cargo build -p mlc-subzero -p mlc-daemon -p mlc-cli
export MLC_HOME=$(mktemp -d /tmp/mlc.XXXX) MLC_SUBZERO=inproc
D=${CARGO_TARGET_DIR:-target}/debug
$D/subzero run &                        # then, when $MLC_HOME/subzero.sock is there:
$D/mlcd &                               # then, when $MLC_HOME/mlcd.sock is there:
$D/mlc cat new demo <a folder>
$D/mlc agent spawn demo -p mock --name ann   # the mock provider: no account, no network
$D/mlc send demo/#ann "hello"
$D/mlc status
```

More to look at: `mlc tail demo/#ann`, `mlc merge -p demo`, `mlc vcs log demo`, `mlc storage`, `mlc usage`,
`mlc workflow ls`, `mlc policy blocks`, `mlc keys ls`, `mlc providers ls`, `mlc models --detail`, `mlc adk status`.
End with `kill %2 %1`.

Only the owner starts these, never an agent: `subzero install` (installs the LaunchAgent, on Linux the systemd service), `mlc adk install`, and the
desktop app (`malachite` asks sub-zero to run it, `malachite-ui` runs it unsupervised, `--mock` uses data in memory).

* Tests must set `MLC_HOME` to a temp dir; never touch the real data dir (`~/Library/Application Support/malachite`).
  With it set, API keys are not read from the user's shell files (`MLC_SHELL_HOME` turns that on on purpose). Never
  print or log a key value.
* `MLC_SUBZERO=inproc` is sub-zero's in-process test mode. It counts only when `MLC_HOME` is set.
* Every spawned process must have an end: tag it (`mlc_protocol::subzero::tag_env_here`), give it its own process
  group, and report it (`report_spawn`).
* Google sign-in (`hosted:google-cloud`, ADK agents): tests use a fake ADC file (`MLC_GOOGLE_ADC`) and fake token and
  Vertex servers (`MLC_GOOGLE_TOKEN_URL`, under `MLC_HOME` only). Never open the real `~/.config/gcloud`.
* The provider `custom:mock` (`ProviderId::Custom("mock")`) is always there. Use it to run agents from end to end.

## Layout & contracts
* `gpui/` is a git submodule of zed-industries/gpui (`git submodule update --init`), outside the Cargo workspace and
  used through path deps. The Metal Toolchain is not installed, so `gpui_platform` uses the feature
  `runtime_shaders`. Don't guess GPUI APIs; read `gpui/crates/gpui/examples/` and `gpui/docs/`. GPUI 0.3 starts with
  `gpui_platform::application().run(…)`; `cx.open_window(…)` returns a Task (`.detach_and_log_err(cx)`).
* The shared contracts are `mlc-protocol` (domain model, RPC, framing, paths), `mlc-llm` (backend traits and
  `mock::ScriptedChat`) and `mlc-client` (socket client). Change them only by adding; every other crate builds on them.
* Core library crates depend only on `mlc-protocol` (and `mlc-llm` for `mlc-agent`, `mlc-adk`, `mlc-providers`,
  `mlc-claude-code`). Exceptions: `providers → auth`, `claude-code → client`, `memory → index`, and on Linux `policy, claude-code, adk → jail`. Only `mlc-daemon`
  wires them together. `mlc-agent` reaches the outside world only through its `AgentEnv` trait.
* `mlc-engine`, the server behind a hub (`docs/specs/remotes.md`), uses `mlc-vcs` alone. What a hub or a client sends is
  hostile until `mlc-vcs/src/remote.rs` has checked it.
* `mlc-release` (signed releases, `docs/specs/updates.md`) depends only on `mlc-protocol`. `mlc-daemon` and `mlc-cli`
  use it with the feature `fetch`, `mlc-subzero` without: the supervisor has no network code. Only sub-zero switches
  `releases/current`; mlcd and `mlc` fetch, verify and stage.
* Build identity: the commit comes only from `MLC_GIT_COMMIT` at compile time (no build script), else `dev`. Raise
  `API_LEVEL` only for a breaking wire change. A new feature adds a string to `caps` instead.
* UI layers, each depends only on what is left of it: `{theme, scroll} ← kit ← {nav, chat, system, kdl} ← app`.
  `workspace` (the dock) depends on `theme` and `scroll`, not on the kit. `state` holds entities and no views. `nav`,
  `chat`, `system` and `kdl` never import each other; only `mlc-ui-app` knows them all. Widgets talk to each other only
  through the `AppStore` of `mlc-ui-state`.
* The Simulator widget is macOS only: `mlc-sim` and `mlc-ui-sim` are empty elsewhere, and every dependency on them is
  under `[target.'cfg(target_os = "macos")'.dependencies]`. For now `mlc-ui-sim` uses `mlc-sim` directly.
* Versions of shared dependencies are in the root `[workspace.dependencies]`. Crates write `dep.workspace = true`.

## Rules for UI code
Read `docs/GPUI-PITFALLS.md` first; its checklist is short. The details are in `docs/specs/scroll.md`.
* **Scrolling.** Never write `overflow_y_scroll()`, `overflow_x_scroll()` or `overflow_scroll()`, and never show a bare
  `uniform_list` or `list`: GPUI moves every scroller under the pointer. Use `.scroll_y("id")`, `.scroll_x("id")` or
  `.scroll_xy("id")`, and `.guard_scroll(…)` on the two lists. They come from `mlc_ui_kit`, in the dock from
  `mlc_ui_scroll`. A test in each UI crate looks for raw scrollers in the source (`mlc_ui_scroll::lint`).
* **Layout by size.** Use `mlc_ui_kit::layout::responsive`, which has the size of the frame being drawn. Never measure in
  one frame and use the number in the next. Build rows and columns with `layout::{row, column, section}`.
* **Text people read** can be selected: `mlc_ui_kit::select::words(id, text)` or `Label::selectable(id)`.
* **Tests** (feature `test-support`): `mlc_ui_kit::sweep` resizes a view through many sizes and checks order, overlap and
  the first frame; `mlc_ui_scroll::scene` sends real wheel events. Never take a picture of the screen.

## Non-negotiables
* The official `claude` CLI (`mlc-claude-code`) is the default way to run Claude. An Anthropic API key
  (`hosted:anthropic`) or OpenRouter may run it too. Never read or reuse the OAuth tokens of a Claude subscription, and
  never pass `--dangerously-skip-permissions`.
* Agents never run the locked commands (rm, kill/xkill, sudo, dd, …; see `mlc-policy`). They delete files with the VCS
  tool `delete_file`, so that it can be undone.
* Agents work in their own working copies under the data dir (macOS TCC does not protect it), never in the user's
  project folder. Only the daemon imports from that folder, and keeps its git branch and `main` the same
  (`docs/specs/git-sync.md`).
* Words of the storage (segment, pack, refs, garbage collection, …) never reach a person
  (`docs/VCS_PORCELAIN_RULE.md`). A test reads the help texts and the protocol (`mlc-cli/tests/porcelain_terms.rs`).
