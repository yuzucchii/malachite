## 5. Build, test, stage, and what the human sees

### Build and test
Work in your own workspace (a working copy of the Malachite source category). Your shell tool sets `CARGO_TARGET_DIR` to your private per-task target dir (deleted when `finish_task` runs or you go offline). Build and test only what you touch; never `--workspace`.
```sh
cargo check -p mlc-ui-nav                     # type-check one UI crate
cargo test  -p mlc-ui-nav                     # headless GPUI tests on the MockSource, no window
cargo test  -p mlc-ui-state management::      # a filter
cargo clippy -p mlc-ui-nav --all-targets      # keep it warning-free
cargo build -p mlc-ui-app --bin malachite-ui  # the GUI: $CARGO_TARGET_DIR/debug/malachite-ui
```
* GPUI is the submodule `gpui/` (outside the workspace, path dependencies). The Metal Toolchain is not installed, so `gpui_platform` uses `runtime_shaders`; leave those features alone.
* UI tests use `#[gpui::test]` with `gpui = { workspace = true, features = ["test-support"] }` as a dev-dependency, a temp `MLC_HOME` (`test_home()` in `crates/mlc-ui-app/tests/app.rs`; `mlc_ui_app::init` reads it for the KDL library), and never the real data dir, `mlcd` or sub-zero sockets.
* The binary embeds its identity (`mlc_protocol::embed_build_info!`; `malachite-ui --build-info` prints it without a window). Sub-zero reads it from the file to check compatibility with the installed release, so build from the release's source line.

### Running on mock data
`malachite-ui --mock` (or `MLC_UI_MOCK=1`; `--mock --empty` for no projects) runs the GUI on `MockSource::showcase()` with no daemon (`malachite --mock`: in-process, no sub-zero). That opens a real window on the human's desktop, which you cannot see and must not launch ("never launch, install or apply a UI build yourself"). Your loop is the headless tests (`crates/mlc-ui-app/tests/app.rs` runs the real `mlc_ui_app::init` + `MalachiteRoot` on a mock) and the offscreen render of section 6.

### `stage_ui_build`
After the build and the tests pass:
```
stage_ui_build { "binary": "target-or-workspace path of malachite-ui", "note": "what changed and how you tested it" }
```
* `binary`: relative to your workspace root, or absolute inside your workspace or `$CARGO_TARGET_DIR` (symlinks are resolved; a credential location is refused). It must be a regular, executable Mach-O file; anything else is refused with the reason.
* Do it before `finish_task`: finishing deletes the target dir. Staging copies the file into `ui/builds/<id>/malachite-ui` as a candidate (a ULID id; sub-zero keeps the newest five builds plus current and previous).
* Your note reaches the human prefixed with `agent <name> (<id>):`. Write it for them: one or two lines, what the screen looks like now and which tests passed. Then say the same in your room.
* Never apply, launch or install the build: the human decides.

### What the human sees
* mlc-ui-system draws an **"Apply new UI"** card above the status bar for each candidate build. **Apply** makes it `current` (the old one becomes `previous`) and sub-zero restarts the UI; UI state lives in `mlcd`, so nothing is lost and agents keep running. **Dismiss** hides the card locally.
* The first 30 seconds after an apply are a probation: a crash inside it marks the build bad and rolls back to `previous` automatically; the UI then shows a "UI rolled back to <id>" line. A build that survives becomes good. Settings -> Updates & About says which UI is current (default or custom, and whether the custom one is behind the release).
* When a new release no longer fits a custom build, the shipped UI takes over and the custom build is kept as stale (the human can still pick it).

### KDL and system-category work
KDL widgets need no build or staging: write `widgets/<name>.kdl`, `commit`; once your branch is on `main` (`merge_branch`) the UI reloads it. A typo keeps the previous version plus an error banner, so check the syntax twice.
