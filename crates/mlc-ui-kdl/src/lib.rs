//! # mlc-ui-kdl — declarative, live-reloading widgets
//!
//! Agents (task agents in the system category's `#ui` channel) write `*.kdl`
//! files; the daemon materializes the system category's `main` into
//! `paths::ui_widgets_dir()`; this crate watches that directory and registers
//! each file as a widget kind `kdl:<file stem>` in the `WidgetRegistry`.
//! A file that fails to parse keeps the last good version and shows the error.
//! KDL widgets can't crash the app: the interpreter only builds GPUI elements
//! from a fixed node set, bound to read-only AppStore data and a fixed action set.
//!
//! Layering: theme ← kit ← kdl; reads/writes only through `mlc_ui_state::AppStore`.
//! Never imports `mlc-ui-nav`, `mlc-ui-chat` or `mlc-ui-system`.
//!
//! # Writing a widget
//!
//! A widget is one file, `widgets/<name>.kdl`, in [KDL v2](https://kdl.dev)
//! syntax (strings in `"…"`, booleans `#true` / `#false`, `//` comments). It
//! shows up as the widget kind `kdl:<name>` a moment after it is saved (the
//! directory is watched; reloads are debounced by 150 ms). If the file has an
//! error, the widget keeps showing the last version that worked, with a red
//! banner naming the line. Deleting the file shows "widget removed".
//!
//! ```kdl
//! widget "Agents ({agents|len})" icon="◉" {
//!     list bind="agents" empty="No agents yet" {
//!         row gap="sm" {
//!             dot color="{status}"
//!             text "{name}" weight="semibold" grow=#true truncate=#true
//!             badge "{status}" color="{status}"
//!             button "Open" on-click="select_room {room}" variant="ghost"
//!             if bind="active" {
//!                 button "Stop" on-click="stop_agent {id}" variant="danger"
//!             }
//!         }
//!     }
//! }
//! ```
//!
//! The optional top-level `widget` node (it must then be the only top-level
//! node) gives the tab title (argument or `title=`, may be a template) and
//! `icon=` (a unicode glyph such as `"◉"`, or a Phosphor code point; without
//! it the tab shows the generic layout glyph); it also accepts `gap`,
//! `padding`, `scroll` (default `#true`), `bg`, `color`. Without it, the
//! top-level nodes form the body and the title is the file name. Unless the
//! `widget` node sets `padding`, the body gets the standard panel insets.
//!
//! ## Nodes
//!
//! | node | content / children | properties |
//! |------|--------------------|------------|
//! | `col` | children stacked vertically | layout + style |
//! | `row` | children side by side, vertically centered | layout + style |
//! | `text` | argument, `value=` or `bind=` | `color` `bg` `size` `weight` `mono` `truncate` `grow` `padding` `width` `tooltip` |
//! | `badge` | argument, `value=` or `bind=` | `color` `tooltip` |
//! | `dot` | — | `color=` (token, state name or template) or `bind=` (path to a status), `size` (px), `tooltip` |
//! | `button` | label: argument, `label=` or `bind=` | `on-click` `variant` (primary, subtle (default), ghost, danger, outline) `tooltip` `grow` `width` |
//! | `list` | children repeated per item | `bind` (or argument; path to an array or object), `as` (item name), `limit`, `empty` (text when empty) |
//! | `if` | children shown when true; an optional last child `else { … }` | `bind="path"` (truthy) or `not="path"` (falsy), optional `eq="value"` / `ne="value"` |
//! | `divider` | — | `color` |
//! | `spacer` | — | `size` (px; default: takes the free space) |
//!
//! `list` and `if` add their children directly to the enclosing `col`/`row`.
//!
//! Layout properties (`col`, `row`): `gap` and `padding` (px number or `xs`
//! `sm` `md` `lg`), `align` (start, center, end, stretch), `justify` (start,
//! center, end, between), `wrap=#true`, `scroll=#true` (vertical), `grow=#true`
//! (take the free space), `width` / `height` (px).
//!
//! The widget scrolls as a whole. A box that scrolls inside it needs a
//! `height` (or `scroll=#false` on the `widget` node and `grow=#true` on the
//! box): without one it gets only the room the rest of the widget leaves. The
//! wheel moves one of them at a time, the box until it is at its end, then the
//! widget.
//!
//! Style properties: `color` (text), `bg`, `border` (1 px border), `rounded=#true`,
//! `size` (`xs` `sm` `base` `lg` `xl` or px), `weight` (normal, medium,
//! semibold, bold), `mono=#true`, `truncate=#true` (one line with "…"),
//! `tooltip="…"`.
//!
//! Colors are theme tokens: `text` `muted` `faint` `accent` `accent-hover`
//! `accent-text` `accent-subtle` `success` `warning` `danger` `info`
//! `background` `surface` `elevated` `sidebar` `border` `border-strong`
//! `selected` `hover` `code` `code-text` `added` `removed` `scrollbar`
//! `idle` `busy` `waiting` `error`; state names (`thinking` `running_tool`
//! `awaiting_permission` `failed` `stopped` `finished` `running` `overdue`
//! `deprioritized` `terminating` `exited` `connected` `disconnected`
//! `good` `bad` `candidate`…); or `#rrggbb`. Any color property may be a
//! template such as `color="{status}"`.
//!
//! Unknown nodes, unknown properties and bad values are errors (with the line),
//! so typos never pass silently.
//!
//! ## Bindings
//!
//! Text, labels, tooltips, colors and action arguments are templates:
//! `"{path}"` holes inside literal text, `{{` / `}}` for literal braces.
//! `bind="path"` is the same as `"{path}"`.
//!
//! * Paths are dotted: `selection.room_title`, `agents.0.name`, `budget.hardware.cores`.
//!   `len` gives the length of an array/object/string (`{agents.len}`).
//! * Inside a `list`, paths look in the current item first, then in enclosing
//!   items, then at the root. `as="agent"` names the item (`{agent.name}`),
//!   `.` is the item itself (lists of strings), `$index` its 0-based index,
//!   `$.path` always starts at the root.
//! * Filters: `{mem_bytes|bytes}` → "1.5 GiB", `|cores` → "1.5", `|len`,
//!   `|upper`, `|lower`, `|round`, `|pct` (0.42 → "42%"), `|dur` (ms → "5m 3s"),
//!   `|short` (first 8 chars), `|default:text` (when empty), `|json`.
//! * Missing values render as empty text and are falsy. Falsy: null, false,
//!   0, "", [] and {}.
//!
//! ### Snapshot fields
//!
//! The snapshot is rebuilt whenever the AppStore changes (messages are not in it).
//!
//! * `connection` ("connecting" | "connected" | "disconnected"), `connected`, `connection_error`, `source`.
//! * `selection`: `room` (room id), `room_title`, `category`, `category_name`, `agent` (an agent object or null).
//! * `categories[]`: `id` `name` `root` `channels` `agents` `selected`.
//! * `channels[]`: `id` `category` `category_name` `name` `kind` ("text" | "forum") `topic` `room` (text channels) `unread` `selected`.
//! * `threads[]` (forum posts): `id` `channel` `channel_name` `category` `title` `tags` `room` `updated_ms` `unread` `selected`.
//! * `rooms[]` (every text channel and forum post, sidebar order): `id` `channel` `thread` `kind` `title`
//!   `category` `category_name` `unread` `attention` (pending permission) `selected` `agent` `agent_name` `agent_status`.
//! * `agents[]` (oldest first): `id` `name` `category` `category_name` `room` `room_title` `status` (= `state`:
//!   idle, thinking, running_tool, awaiting_permission, stopped, failed, finished) `detail` (tool name /
//!   error / summary) `busy` `waiting` `active` `provider` `model` `mode` `branch` `input_tokens`
//!   `output_tokens` `tokens` `created_ms` `pending_permissions` `selected`.
//! * `permissions[]` (pending): `id` `agent` `agent_name` `room` `category` `kind` (command, write_outside,
//!   network, tool) `summary` `reason` `signature` `created_ms`.
//! * `subzero`: `connected` `link` ("unknown" | "connected" | "unavailable") `reason`.
//! * `procs[]` (supervised processes, oldest first): `pid` `start_us` `ppid` `owner` (tag, e.g. `agent:<id>`)
//!   `owner_name` `agent` `argv` `command` `signature` `lifetime` (bounded, lease, unbounded, daemon)
//!   `state` (running, deprioritized, overdue, terminating) `started_ms` `deadline_ms` `mem_bytes`
//!   `cpu_cores` `overdue` `unbounded` `needs_attention` `attention` (overdue, unbounded, flagged).
//! * `attention[]`: the processes that need you (same fields), overdue first.
//! * `budget` (or null): `hardware` {`cpu_model` `cores` `mem_bytes` …}, `budget` {`cpu_cores` `mem_bytes`
//!   `gpu_mem_bytes` `disk_bytes`}, `cpu_cores`, `mem_bytes`, `cpu_frac`, `mem_frac`, `per_owner[]`
//!   {`owner` `owner_name` `share` `cpu_cores` `mem_bytes` `procs` `cpu_frac` `mem_frac`}.
//! * `daemons[]`: `name` `path` `enabled` `status` (running, starting, stopped) `running_pid` `restarts`
//!   `description` `header` `last_exit`.
//! * `ui_builds[]` (newest first): `id` `path` `created_ms` `status` (candidate, good, bad) `current` `previous` `note`.
//! * `counts`: `categories` `agents` `active_agents` `busy_agents` `permissions` `procs` `attention` `unread`.
//!
//! Room ids are `<channel id>` or `<channel id>/<thread id>`.
//!
//! ## Actions
//!
//! `on-click="action arg…"`; arguments are templates, split on spaces
//! (quote with `'…'` to keep spaces in one argument).
//!
//! | action | does |
//! |--------|------|
//! | `select_room <room-id>` | open a room (`select_room {room}`) |
//! | `send_message <text…>` | send the rest of the line to the selected room |
//! | `stop_agent <agent-id>` | stop an agent |
//! | `open_widget <kind>` | open a widget (`processes`, `daemons`, `kdl:<name>`, …) |
//! | `sz_kill <pid>` | kill a supervised process (graceful TERM, then KILL) |
//! | `sz_extend <pid> <duration>` | extend its deadline (`10m`, `90s`, `1h`) |
//! | `sz_ack <pid>` | acknowledge an unbounded/overdue process (keep it running) |
//!
//! An unknown action or a wrong argument count renders a disabled button whose
//! tooltip explains the problem; failures at click time show a line above the
//! widget.
//!
//! ## Limits
//!
//! Files over 256 KiB are refused; a `list` renders at most 500 items; a
//! widget renders at most 5000 nodes; nesting is limited to 32 levels.
//!
//! # Integration
//!
//! [`register`] (called by the app after `mlc_ui_workspace::init` and
//! `AppStore::init`) creates the widgets dir if missing, loads every file,
//! registers the kinds (with their tab glyph and [`kind_traits`], kept in step
//! with each reload) and starts the watcher. The watcher thread ends when
//! the app quits. `open_widget` calls the handler installed with
//! [`set_open_widget_handler`], else dispatches the [`OpenWidget`] action.

pub mod action;
pub mod ast;
pub mod bind;
pub mod library;
pub mod resolve;
pub mod snapshot;
pub mod widget;

use std::path::PathBuf;

use gpui::{AppContext as _, Entity};

pub use action::{ACTIONS, Action, ActionKind, ActionSpec, parse_action, parse_duration, parse_room_id, room_id};
pub use ast::{ParseError, WidgetDoc, parse_widget};
pub use bind::{Path, Scope, Template};
pub use library::{DEBOUNCE, GlobalKdlLibrary, KIND_PREFIX, KdlFile, KdlLibrary, icon_of, kind_of, kind_traits};
pub use resolve::{RNode, Resolved, resolve};
pub use snapshot::{build_snapshot, snapshot_hash};
pub use widget::{KdlWidget, OpenWidget, set_open_widget_handler, theme_color};

/// Register the KDL widget loader (watcher + registry entries) on
/// `paths::ui_widgets_dir()`. Call once after `mlc_ui_workspace::init` and
/// `AppStore::init`; later calls are no-ops.
pub fn register(cx: &mut gpui::App) {
    if cx.has_global::<GlobalKdlLibrary>() {
        return;
    }
    register_with_dir(cx, mlc_protocol::paths::ui_widgets_dir(), true);
}

/// Like [`register`] on an explicit dir (tests, embedders). `watch` starts the
/// file watcher. Replaces a previously registered library.
pub fn register_with_dir(cx: &mut gpui::App, dir: PathBuf, watch: bool) -> Entity<KdlLibrary> {
    if let Some(old) = KdlLibrary::try_global(cx) {
        old.update(cx, |l, _| l.stop_watching());
    }
    let lib = cx.new(|cx| KdlLibrary::new(dir, watch, cx));
    cx.set_global(GlobalKdlLibrary(lib.clone()));
    lib
}
