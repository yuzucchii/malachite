## 1. Overview: the UI and who may import whom

The desktop client is `malachite-ui` (GPUI 0.3, Rust). Everything on screen is a **widget** in a **dock** (a tree of splits and tab panes), except the chrome around it (titlebar, status bar, dialogs, settings). Widgets read data only from one shared entity, `AppStore`, which is fed by a `DataSource` (the real `mlcd` daemon, or an in-memory mock).

Crates (all under `crates/`), lowest layer first:

* `mlc-ui-theme`: `Theme` global (`cx.theme()`), colors, metrics, fonts, Phosphor `icons`, `keys::label`, embedded assets.
* `mlc-ui-scroll`: one wheel event moves one scroll container; depends on gpui only. Widgets use it as `mlc_ui_kit::scroll`.
* `mlc-ui-kit`: components (Button, TextInput, Modal, Select, Tabs, CodeBlock, Markdown, `panel` helpers).
* `mlc-ui-workspace`: `Widget` trait, `WidgetRegistry`, `Dock`, `LayoutSnapshot`, view launcher.
* `mlc-ui-state`: `AppStore`, `StoreState`, `DataSource`, `DaemonSource`, `MockSource`; entities, no views.
* `mlc-ui-nav` (sidebar, forum, agents, palette, dialogs), `mlc-ui-chat` (chat, diff, symbols, gallery), `mlc-ui-system` (processes, daemons, "Apply new UI"), `mlc-ui-kdl` (`kdl:<name>` widgets from files).
* `mlc-ui-app`: the `malachite` launcher and `malachite-ui` GUI: window, titlebar, settings pages, status bar, the files / orchestration / approvals / outbox / skills / terminal widgets, key bindings, default layout.

Import rules, checked against the Cargo.toml files:
* `theme <- kit <- {nav, chat, system, kdl}`; `workspace` depends only on theme and `mlc-ui-scroll` (scroll arbitration, a leaf on gpui that the kit re-exports as `scroll`); `state` depends on `mlc-protocol` and `mlc-client`, not on any UI crate (it holds entities, never views).
* `nav`, `chat`, `system` and `kdl` never import each other. Two widgets that must cooperate talk through `AppStore` (shared state, `StoreEvent`s) or through a global the app installs (`WidgetTargets`, `ContextMenu`, `ExternalPanels`, `PanelShortcuts`, `LauncherCommands`, all wired in `crates/mlc-ui-app/src/lib.rs` `install_globals`).
* `mlc-ui-app` is the only crate that knows them all. A new widget crate depends on theme, kit, workspace, state, protocol and nothing else of the UI.
* UI crates never import core crates (`mlc-agent`, `mlc-store`, ...). The wire contract is `mlc-protocol` (additive changes only); only `mlc-ui-state` (and the launcher, for sub-zero) uses `mlc-client`.
* GPUI code never blocks its foreground thread: async work goes through `cx.spawn` and `AppStore` actions.

Data flow: daemon -> `Event` -> `StoreState::apply` (a pure reducer) -> `AppStore` notifies -> observing widgets re-render. Back: widget -> `AppStore` action (`store.update(cx, |s, cx| s.stop_agent(id, cx))`) -> `DataSource::call(Request)` -> `Response` -> the store applies it.

Two ways to add UI: a **KDL widget** (declarative, live, cannot crash the app: `widgets/<name>.kdl` in the Malachite system category, section 2) or a **Rust change** (native widget, kit component, store action: in the Malachite source category, build, test, `stage_ui_build`, section 5; nothing goes live without the human's click).

Preview-only features (plans, quota windows, dollar estimates, simulated sign-in) show only when `store.source_name() == "mock"`; every other feature must work on both the mock and `mlcd`, or be gated by a capability (`StoreState::can`).

Read before changing a crate: `docs/specs/widgets.md` (what a widget can do today, how to build, test and install one, what is missing), `docs/ARCHITECTURE.md` ("UI crates") and, for GPUI itself, `gpui/docs/src/concepts/` and `gpui/crates/gpui/examples/`; never guess a GPUI API.
