## 4. State and data: `mlc-ui-state`, the mock, adding a request end to end

### Pieces (`crates/mlc-ui-state/src/`)
* `DataSource` (`source.rs`): `call(Request) -> BoxFuture<Result<Response, String>>`, `events()` (a receiver; the first item is the current `ConnectionState`), `connection_state()`, `name()` ("daemon" / "mock"), `daemon_build()`. Futures are executor agnostic and `Send`. Implementations: `DaemonSource` (`daemon.rs`: one std thread with Tokio and an `mlc_client::Client`, starts `mlcd`, reconnects) and `MockSource` (`mock.rs`).
* `StoreState` (`state.rs`): plain data plus the reducer `apply(&Event) -> Followup` (no GPUI, unit tested). Fields: `categories`, `channels`, `threads`, `agents`, `permissions`, per-room `RoomHistory`, `auth`, `models`, `selected_room`, `prefs`, `subzero`, `merges`, `update`; lookups `category(id)`, `channels_of`, `threads_of`, `messages(room)`, `agent_in_room`, `room_title`, ...
* `AppStore` (`store.rs`): the entity. `AppStore::init(source, cx)` installs it, `AppStore::global(cx)` / `try_global(cx)` fetch it. It folds source events into the state, notifies only when `state.revision` moved, emits `StoreEvent` (`SelectionChanged`, `Error`, ...), and exposes actions returning `Task<Result<T, String>>` (`select_room`, `send_message`, `spawn_agent`, `stop_agent`, `update_agent`, `set_setting`, `list_files`, `grep`, `diff`, `sz_*`, `ui_apply`, ...); the escape hatch is `store.call(Request, cx)`.
* `UiPrefs` (`prefs.rs`): client-side preferences with `AppStore` setters; settings that persist use `set_setting` (`ui.layout`, `ui.appearance`).
* Capability gating (`compat.rs`, `StoreState::can(ManageAction)`): `mlcd` announces capabilities (`mlc_protocol::build::caps`) in its handshake; an action it lacks turns off and menus hide it (`is_unsupported` recognises the "older daemon" errors).

Rules for views: derived data lives in the store or the widget, never a global; compare revisions before `notify`; never call `source.call` from a view, only `AppStore` actions; request errors reach the status bar via `report_error` (`StoreState::error`), except the quiet actions (`list_files`, the file reader, `outline`, probes) whose caller shows the error in place.

### The mock
`MockSource` (`mock.rs`, `mock/*.rs`) is an in-memory implementation of the whole protocol: projects, channels, forums, agents that stream a fake turn (reasoning, a tool call, a permission request, text, a commit), sub-zero (processes, daemons, a staged UI build), settings, file trees. Seeds: `MockSource::new()` is the small demo the tests use (`malachite`, `website`, four agents); `MockSource::showcase()` is what `malachite-ui --mock` shows (226 projects); `MockSource::empty()` has nothing. `MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 })` makes tests fast and deterministic. The mock must answer every request the UI sends with the shape and error rules of `mlcd`.

### Add a request end to end (the pattern of `SetChannelIcon`)
1. `mlc-protocol` (additive only): a `Request` variant (`crates/mlc-protocol/src/rpc.rs`), its `Response`, an `Event` if others must learn of it, `#[serde(default)]` on new fields, a round-trip test, a capability string in `crates/mlc-protocol/src/build.rs` `caps` (`DAEMON`, `UI_WANTS`) so old daemons are detected.
2. Daemon: the handler in `crates/mlc-daemon/src/handlers.rs` (validate, change, `core.publish(Event::..)`, answer) and an end-to-end test in `crates/mlc-daemon/tests/`.
3. Mock: the same request in `MockInner::handle` (`mock.rs`), same validation, same event.
4. Reducer: a new `Event` that carries state gets an arm in `StoreState::apply` (`state.rs`) and a test in `crates/mlc-ui-state/tests/state_reducer.rs`.
5. Store action in `store.rs`, through the helper that maps the response and applies it:
```rust
pub fn set_channel_icon(&mut self, id: ChannelId, icon: Option<Option<String>>, color: Option<Option<String>>, cx: &mut Context<Self>) -> Task<Result<(), String>> {
    let t = self.request(Request::SetChannelIcon { id, icon, color }, cx, expect!(Response::Channel(c) => c), |s, c, _| s.state.upsert_channel(c.clone()));
    cx.spawn(async move |_, _| t.await.map(|_| ()))
}
```
6. Gating: if an older daemon can lack it, add a `ManageAction` variant (`state.rs`: `ALL`, `of`) and its capability (`compat.rs`), and expose `can_<action>()`; the UI hides or disables the control when false.
7. UI: the widget or dialog calls the action and shows the source's error in place; context-menu rows (`crates/mlc-ui-app/src/app/chrome.rs`) appear only when `can_..` is true.
8. Tests: `crates/mlc-ui-state/tests/` (store + mock, e.g. `management.rs`), the widget test (`crates/mlc-ui-nav/tests/ui.rs` has the `setup` and `pump` helpers), and the CLI if it needs a verb. Tests use a temp `MLC_HOME`.
