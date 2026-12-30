## 2. Widgets: the model, registration, opening, data

### The model (`crates/mlc-ui-workspace/src/widget.rs`)
A widget is a GPUI view (`impl Render`) in an `Entity<W>` that also implements `Widget`: `kind()` (stable registry key), `title(cx)`, optional `icon(cx)`, `save_state(cx) -> serde_json::Value`, `focus_handle(cx)`, `closable(cx)`, `controls(this, cx) -> WidgetControls` (all it puts in the pane header: `context`, at most two `actions` drawn as buttons, and the groups of the one ⋯ menu, in the order View, Show, Sort by, own groups, acts; no menu inside a menu and no second bar under the header, `crates/mlc-ui-workspace/src/controls.rs`), `toolbar() -> Option<AnyView>` (live content that `controls` cannot express: only the chat has one), `overlay()` (a light view drawn over the widget; must let the mouse through). `AnyWidget::new(entity)` type-erases it. `WidgetRegistry` (a global) maps `kind` to a factory `Fn(Value, &mut Window, &mut App) -> AnyWidget` plus a label, a tab glyph (`set_icon`) and `KindTraits`:
`min_size: Option<(f32, f32)>` (px with the 50 px header; default 200x160), `tool` (two tools in one pane collapse into a switcher), `frameless` (no pane card, like the sidebar), `hidden_from_launcher`, `keywords`, `keep_alive` (lives on while its tab is hidden: `terminal`, `gallery`).

How the dock works (`crates/mlc-ui-workspace/src/dock.rs`):
* Only the active tab of a pane is a live widget (except `keep_alive` kinds). A hidden tab keeps just `{kind, saved state, title, icon}` and is rebuilt through the factory when shown. So `save_state` must contain everything needed to rebuild, and the factory must accept `Value::Null` and any older or malformed state without panicking.
* Shown widgets render through `AnyView::cached`: the widget repaints only when it calls `cx.notify()`. A widget that shows store data must observe the store and notify.
* Unknown kinds become a `PlaceholderWidget` that keeps kind and state, so layouts survive builds that lack a kind (`parse_saved_layout` in `crates/mlc-ui-app/src/layout.rs` drops unknown kinds instead).
* The layout is saved under the setting `ui.layout` 800 ms after it changes; widget state is polled every `LAYOUT_POLL` (2 s), as widgets have no "state changed" signal.

### A real widget (trimmed from `crates/mlc-ui-system/src/daemons.rs`)
```rust
pub struct DaemonsWidget { store: Entity<AppStore>, daemons: Vec<DaemonInfo>, scroll: ScrollHandle, focus: FocusHandle, _sub: Subscription }

impl DaemonsWidget {
    pub fn new(_state: Value, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let daemons = store.read(cx).subzero.daemons.clone();
        // Notify only when what this widget shows changed.
        let sub = cx.observe(&store, |this, store, cx| {
            let s = store.read(cx);
            if s.subzero.daemons != this.daemons { this.daemons = s.subzero.daemons.clone(); cx.notify(); }
        });
        Self { store, daemons, scroll: ScrollHandle::new(), focus: cx.focus_handle(), _sub: sub }
    }
}
impl Render for DaemonsWidget {
    fn render(&mut self, _w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // `scroll_y` is `mlc_ui_kit::scroll::ScrollExt`; never `overflow_y_scroll()` (section 7)
        panel::body(cx).track_focus(&self.focus).scroll_y("sz-daemons").track_scroll(&self.scroll)
            .child(panel::context(format!("{} daemons", self.daemons.len()), cx))
            /* rows from self.daemons; handlers call store.update(cx, |s, cx| s.daemon_restart(..)) */
    }
}
impl Widget for DaemonsWidget {
    fn kind(&self) -> SharedString { "daemons".into() }
    fn title(&self, _cx: &App) -> SharedString { "Daemons".into() }
    fn icon(&self, _cx: &App) -> Option<SharedString> { Some(icons::GEAR.into()) }
    fn focus_handle(&self, _cx: &App) -> Option<FocusHandle> { Some(self.focus.clone()) }
}
```
Registration (same file's crate, `crates/mlc-ui-system/src/lib.rs`):
```rust
cx.default_global::<WidgetRegistry>()
    .register_with("daemons", "Daemons", daemons_traits(), |state, window, cx| {
        AnyWidget::new(cx.new(|cx| DaemonsWidget::new(state, window, cx)))
    })
    .set_icon("daemons", icons::GEAR);
```
A factory that may run before the store exists returns `PlaceholderWidget::build(kind, state, cx)` when `AppStore::try_global(cx)` is `None` (`mlc_ui_chat::register`).

### Where registration goes
* A widget crate exposes `pub fn register(cx: &mut App)` (`mlc_ui_nav::register`, `mlc_ui_chat::register`, `mlc_ui_system::register`); `mlc_ui_app::init` (`crates/mlc-ui-app/src/lib.rs`) calls it after `mlc_ui_workspace::init` and `AppStore::init`.
* Widgets that need app internals live in `crates/mlc-ui-app/src/app/` (`explorer.rs` = kind `files`, `orchestration.rs`, `tools/inbox.rs` = `approvals`, `outbox`, `skills.rs`, `terminal.rs`), registered from `register_widgets` in `crates/mlc-ui-app/src/app.rs`; their traits and icons are its `APP_KINDS` table (`terminal` registers itself).
* Always declare `KindTraits` and a tab icon with the kind.

### Opening a widget
* The view launcher (Cmd+T, Ctrl+T elsewhere) lists every kind that is not `hidden_from_launcher`; `keywords` feed its search. Per-kind pinned targets ("Follow selection", one project, one room) come from `WidgetTargets` (`crates/mlc-ui-app/src/app/widgets.rs`), keyed by the state the widget saves (`room`, `forum`, `category`, `scope`).
* In code: `Dock::open_kind(kind, state, pane, window, cx)` / `activate_or_open_kind(..)` (`crates/mlc-ui-workspace/src/dock.rs`); the app wraps them as `MalachiteRoot::show_kind(kind, window, cx)`. A global action per panel (`ShowFiles`, `ShowProcesses`, ...) calls it: add the action and binding in `register_actions` / `bind_keys` (`lib.rs`) and the palette's `PanelShortcuts`.
* The first-run layout is `default_layout()` in `crates/mlc-ui-app/src/layout.rs` (`Sidebar | Chat | Tabs[Agents, Diff, Symbols, Files, Orchestration]`); add a kind there only if every user should see it. Where a newly opened widget lands is the owner's setting ("New widgets open as").

### Getting data
Read `store.read(cx)` (derefs to `StoreState`); change things only through `AppStore` methods. Re-render on the cheapest revision that covers what you draw: `meta_revision` (projects, channels, agents, permissions, prefs; not message content), `RoomHistory::revision` (one room's messages), `subzero.revision` (processes, daemons, UI builds), `revision` (anything); compare before `cx.notify()`. Hold a `RoomInterest` from `store.watch_room(room, cx)` while you show a room's messages: history is evicted when the last guard drops.

### KDL widgets (system category, no rebuild)
One file per widget: `widgets/<name>.kdl` at the root of the workspace of the Malachite system category (only direct children; kind `kdl:<name>`). Commit it; once the commit is on `main` (`merge_branch {"into": "main"}`) the daemon copies it to the live widgets dir and the UI reloads it (150 ms debounce). A parse error keeps the last good version and shows a banner with the line. Reference: the module doc of `crates/mlc-ui-kdl/src/lib.rs` (nodes, properties, snapshot fields, filters). No tool checks a file before it is live.
```kdl
widget "Agents ({agents|len})" icon="◉" {
    list bind="agents" empty="No agents yet" {
        row gap="sm" {
            dot color="{status}"
            text "{name}" weight="semibold" grow=#true truncate=#true
            button "Open" on-click="select_room {room}"
        }
    }
}
```
Nodes: `col row text badge dot button list if divider spacer`. Data: a read-only snapshot of the store (`agents`, `rooms`, `procs`, `budget`, `selection`, ...). Actions: `select_room send_message stop_agent open_widget sz_kill sz_extend sz_ack`. Unknown nodes and properties are errors; a button with an unknown action is disabled and its tooltip says why. No state, text input, pictures or minimum size of its own. Limits: 256 KiB, 500 list items, 5000 nodes, depth 32. New data, a new action or custom drawing is a Rust change in the source category.
