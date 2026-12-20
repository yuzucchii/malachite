# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is
Malachite is a multi-agent coding harness. It has a headless Rust core (`mlcd` daemon + `mlc` CLI)
and a GPUI desktop client (`malachite`). Projects are "categories" that hold text channels and forums.
Each agent lives in its own channel or forum thread and can read every room in its category. The full
design and per-crate specs are in `docs/ARCHITECTURE.md`. Read the section for a crate before
changing it. Decisions taken without the owner present are logged in `docs/DECISIONS.md`.

## Commands
```sh
cargo check --workspace                 # fast type-check of everything
cargo test -p mlc-vcs                   # one crate's tests
cargo test -p mlc-policy parse::        # tests matching a filter
cargo test -p mlc-daemon --test e2e -- --nocapture
cargo run -p mlc-subzero --bin subzero -- install  # LaunchAgent (the user runs this; Malachite refuses to run without it)
cargo run -p mlc-cli --bin mlc -- status
cargo run -p mlc-cli --bin mlc -- version          # also: <binary> --build-info; mlc update status|check|apply|…
cargo build --release -p mlc-release --features sign  # the maintainer's `mlc-release` tool (keygen/manifest/sign/verify)
cargo run -p mlc-cli --bin mlc -- keys ls          # API keys per provider (`keys set <provider> -` reads stdin); `providers ls`, `models --detail`
cargo run -p mlc-cli --bin mlc -- adk status       # ADK runtime for hosted:google-adk agents; `adk install` (uv, pinned google-adk) is the user's to run
cargo run -p mlc-ui-app --bin malachite            # launcher: asks sub-zero to run malachite-ui
cargo run -p mlc-ui-app --bin malachite-ui         # the GUI itself, unsupervised
cargo run -p mlc-ui-app --bin malachite -- --mock  # desktop app on in-memory mock data
cargo run -p mlc-daemon --bin mlcd      # daemon by hand (socket: ~/Library/Application Support/malachite/mlcd.sock)
cargo clippy --workspace --all-targets
cargo run -p mlc-vcs --bin mlc-vcs-dev -- fsck <repo-dir>  # dev-only storage diagnostics (stop mlcd first); never in `mlc`
```
* Tests must set `MLC_HOME` to a temp dir; never touch the real data dir. With it set, API keys are not read from the
  user's shell files (`MLC_SHELL_HOME` turns that on on purpose); never print or log a key value.
* Sub-zero has an in-process test mode (`MLC_SUBZERO=inproc`), honoured only when `MLC_HOME` is set. Every
  spawned process must have an end: tag it (`mlc_protocol::subzero::tag_env_here`), give it its own process
  group, and report it (`report_spawn`).
* Google sign-in (`hosted:google-cloud`, ADK agents): tests use a fake ADC file (`MLC_GOOGLE_ADC`) and fake token
  and Vertex servers (`MLC_GOOGLE_TOKEN_URL`, under `MLC_HOME` only); never open the real `~/.config/gcloud`.
* The `custom:mock` provider (`ProviderId::Custom("mock")`) is always available. Use it to
  exercise agents end-to-end without accounts or network.

## Layout & contracts
* `gpui/` is a git submodule of zed-industries/gpui (excluded from the Cargo workspace; `git submodule update --init`)
  that is consumed through path deps. The Metal Toolchain is not installed, so `gpui_platform` uses the
  `runtime_shaders` feature. Don't guess GPUI APIs; read `gpui/crates/gpui/examples/` and
  `gpui/docs/`. GPUI 0.3 entry point: `gpui_platform::application().run(…)`;
  `cx.open_window(…)` returns a Task (`.detach_and_log_err(cx)`).
* `crates/mlc-protocol` (domain model, RPC, wire framing, paths), `crates/mlc-llm` (backend
  traits + `mock::ScriptedChat`) and `crates/mlc-client` (socket client) are the shared
  contracts. Change them only additively; every other crate builds against them.
* Core library crates don't depend on each other (exceptions: `providers → auth`,
  `claude-code → client`, `memory → index`). Only `mlc-daemon` wires them (`mlc-search`, the web search and guarded
  fetch, depends only on `mlc-protocol`). `mlc-adk` (ADK agents) depends only on `mlc-protocol` and `mlc-llm`. `mlc-agent` reaches the outside world only through its `AgentEnv` trait. `mlc-release` (signed releases, `docs/specs/updates.md`) depends only on
  `mlc-protocol`; `mlc-daemon`, `mlc-cli` (feature `fetch`) and `mlc-subzero` (no `fetch`: no network code in the
  supervisor) depend on it.
* Build identity: the commit comes only from `MLC_GIT_COMMIT` at compile time (no build script), else `dev`. Bump
  `API_LEVEL` only for a breaking wire change; an additive feature adds a `caps` string instead. Only sub-zero
  switches `releases/current`; mlcd and `mlc` fetch, verify and stage.
* UI layering: `theme ← kit ← {nav, chat}`. `workspace` depends only on theme. `state` holds entities
  (no views). `nav` and `chat` never import each other. `mlc-ui-app` is the only crate that knows them all.
  Widgets communicate only through `mlc-ui-state`'s `AppStore`.
* Shared dependency versions live in the root `[workspace.dependencies]`. Crates use `dep.workspace = true`.

## Non-negotiables
* The official `claude` CLI (`mlc-claude-code`) is the default way to run Claude; an Anthropic API key
  (`hosted:anthropic`) or OpenRouter may run it too. Never read or reuse Claude subscription OAuth tokens, and
  never pass `--dangerously-skip-permissions`.
* Agents never run hard-locked commands (rm, kill/xkill, sudo, dd, …; see `mlc-policy`). File
  deletion goes through the VCS `delete_file` tool so it can be undone.
* Agent work happens in per-agent working copies under the data dir (macOS TCC does not protect
  it), never directly in the user's project root. Only the daemon imports from and exports to the root.
