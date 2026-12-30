# Widgets: what they can do, how to build, test and install one

**Built and in use:** the dock with splits, tabs, direction arrows, drag and drop, fullscreen and placement styles; the
customizable header; saved layouts; 16 native widget kinds, the terminal among them; live widgets from KDL files.

**Planned, no code yet:** everything in §6 (slim header, smaller minimum sizes, sidebar rail, "tile everything", a real
PTY terminal, more abilities for KDL widgets) and the iOS Simulator widget (`docs/specs/simulator.md`).

Paths are relative to the root of the repository. Commands run in that folder. Where this text and the code disagree, the
code is right: correct this text.

## 1. What a widget is today

Everything in the window is a widget in the **dock**, except the titlebar, the status bar, the settings, the dialogs and
the cards above the status bar. The dock is a tree of splits and panes; a pane holds one or more tabs; a tab holds one
widget.

There are two ways to make a widget:

| | KDL widget | Native widget (Rust) |
|---|---|---|
| What it is | one text file `widgets/<name>.kdl` | an entity that implements `Render` and `Widget` |
| Kind | `kdl:<name>` | a name of its own, like `processes` |
| Can do | text, badges, dots, buttons, lists, conditions over a fixed set of data; 7 actions | everything GPUI and `AppStore` can do |
| Goes live | when the commit is on `main` of the Malachite system category; no build, no restart | when the owner clicks **Apply** on a staged UI build |
| Can it break the app | no: a bad file shows the last good version and a red banner | yes: a build that crashes within 30 s is rolled back |

Use KDL when its data and actions are enough. Otherwise change the Rust code.

### 1.1 The contract of a native widget

`crates/mlc-ui-workspace/src/widget.rs`. A widget is a GPUI view that also implements `Widget`:

| Method | What it gives the dock | Default |
|---|---|---|
| `kind()` | the name in the registry and in saved layouts; never change it later | required |
| `title(cx)` | the title of the tab; read on every render of the dock | required |
| `icon(cx)` | a Phosphor glyph before the title | none |
| `save_state(cx)` | JSON with everything needed to build the widget again | `null` |
| `focus_handle(cx)` | what gets the focus when the tab is activated | the dock keeps it |
| `closable(cx)` | whether the tab can be closed | yes |
| `controls(this, cx)` | what it puts in the header (below); read on every render of the dock | nothing |
| `toolbar()` | a small view of its own in the header, for what `controls` cannot say (the chat's status); one of the two is enough | none |
| `overlay()` | a light view drawn over the widget, for animations; it must let mouse events through | none |

**A widget has no bar of its own under the header.** `WidgetControls` (`crates/mlc-ui-workspace/src/controls.rs`) says what
goes into the one row, at the same place for every widget:

* `context`: quiet, beside the title: the project shown and the filter that is on ("malachite · Live").
* `actions`: at most two are buttons (search, and the one thing people come to do). In a narrow header they are the first
  entries of the menu; the menu's button stays.
* `menu`: everything else, in groups with a title: "View", "Show", "Sort by", a group of the widget's own, then what acts,
  without a title. A choice has a check mark. No entry opens another menu.

The dock adds its own entries at the end: fullscreen, duplicate, "Header buttons…", close. `WidgetControls::problems()` is
for the test of a widget: it lists what breaks these rules.

What the dock must know without a live widget is declared once per kind, in `KindTraits`:

| Field | Meaning | Default |
|---|---|---|
| `min_size` | smallest size of the pane in px, header included; it grows by 6 px of width and 8 px of height for each px of text size above 15 | 200x160 |
| `tool` | a tool view: two tools in one pane collapse into a switcher | no |
| `frameless` | drawn without the card around it (the sidebar) | no |
| `hidden_from_launcher` | not offered by Cmd+T | no |
| `keywords` | more words the launcher's search finds | none |
| `keep_alive` | the widget stays alive while its tab is hidden (terminal, gallery) | no |

Rules that follow from how the dock works:

* **A hidden tab has no widget.** The dock keeps kind, saved state, title and icon, drops the entity, and builds it again
  when the tab is shown. So `save_state` must hold all the person would miss, and the factory must accept `null`, older
  states and nonsense. Only `keep_alive` kinds are exempt.
* **A widget repaints only after `cx.notify()`.** The dock draws it through a cache. Observe the store, compare, and
  notify only when what you draw changed.
* **Widgets do not know each other.** They work together through `AppStore`.
* **An unknown kind** in a snapshot becomes a placeholder that keeps its state. When the app loads a saved layout it
  drops tabs of unknown kinds instead (`parse_saved_layout` in `crates/mlc-ui-app/src/layout.rs`).
* **"State changed" is not announced.** The app compares the layout and all states every 2 s and saves 800 ms after a
  change. Keep `save_state` cheap and small.

### 1.2 The kinds that exist

| Kind | Title | Minimum | Notes | Registered in |
|---|---|---|---|---|
| `sidebar` | Projects | 248x300 | frameless, not in the launcher | `crates/mlc-ui-nav/src/lib.rs` |
| `forum` | Forum | 340x264 | not in the launcher | same |
| `agents` | Agents | 360x300 | tool | same |
| `palette` | Jump to | 200x160 | not in the launcher | same |
| `chat` | the room's name | 352x320 | | `crates/mlc-ui-chat/src/lib.rs` |
| `diff` | Diff | 336x248 | tool | same |
| `symbols` | Symbols | 280x212 | tool | same |
| `gallery` | Gallery | 300x280 | tool, stays alive while hidden | same |
| `processes` | Processes | 320x280 | tool | `crates/mlc-ui-system/src/lib.rs` |
| `daemons` | Daemons | 300x240 | tool | same |
| `files` | Files | 260x260 | tool | `crates/mlc-ui-app/src/app.rs`, `APP_KINDS` |
| `orchestration` | Orchestration | 340x320 | tool | same |
| `approvals`, `outbox` | Approvals, Delivery queue | 302x276 | tools, not in the launcher | same |
| `skills` | Skills | 300x280 | tool | same |
| `terminal` | Terminal and the folder | 220x96 | tool, stays alive while hidden | `crates/mlc-ui-app/src/app/terminal.rs` |
| `kdl:<name>` | from the file | 200x160 | tool | `crates/mlc-ui-kdl/src/library.rs` |

The first layout is `Projects 19 % | Chat 53 % | Agents, Diff, Symbols, Files, Orchestration 28 %` (`default_layout()` in
`crates/mlc-ui-app/src/layout.rs`). The window is at least 1050x630. When the panes do not fit any more, the dock scrolls.

### 1.3 Opening a widget

* **Cmd+T** (Ctrl+T elsewhere) opens the launcher. It lists every kind that is not hidden from it. Kinds with targets
  offer "Follow selection" and one entry per project, room, forum or agent (`crates/mlc-ui-app/src/app/widgets.rs`). The
  target is simply the state the widget starts with, for example `{"category": "<id>"}`.
* **In code:** `Dock::open_kind(kind, state, pane, window, cx)` opens a tab, `activate_or_open_kind(..)` reuses an open one.
  In the app use `MalachiteRoot::show_kind(kind, window, cx)`.
* **From a KDL widget:** `on-click="open_widget processes"`.
* Where a new widget lands is the person's choice: Settings > Layout & appearance > "New widgets open as": Split (default),
  Fibonacci, Master and stack, Columns, Rows, Carousel, Tabbed (`crates/mlc-ui-workspace/src/layout/place.rs`). Widgets that are
  already open are never moved by it.

## 2. How to build one

### 2.1 A KDL widget

One file, `widgets/<name>.kdl`, in the workspace of the **Malachite system category** (the project "Malachite" that the
daemon makes by itself; its channel is `#ui`, its folder is `ui/system-root` in the data folder). Only files directly in
`widgets/` count.

```kdl
widget "Agents ({counts.active_agents} active)" icon="◉" {
    list bind="agents" as="agent" empty="No agents yet" {
        row gap="sm" {
            dot color="{agent.status}"
            text "{agent.name}" weight="semibold" grow=#true truncate=#true
            button "Open" on-click="select_room {agent.room}" variant="ghost"
            if bind="agent.active" {
                button "Stop" on-click="stop_agent {agent.id}" variant="danger"
            }
        }
    }
}
```

* **Nodes:** `widget` (the root, optional), `col`, `row`, `text`, `badge`, `dot`, `button`, `list`, `if` with `else`, `divider`,
  `spacer`.
* **Data:** a read-only copy of the store: `connection`, `selection`, `categories`, `channels`, `threads`, `rooms`, `agents`,
  `permissions`, `subzero`, `procs`, `attention`, `budget`, `daemons`, `ui_builds`, `counts`. No messages.
* **Filters:** `bytes cores len upper lower round pct dur short default json`, as in `{mem_bytes|bytes}`.
* **Actions:** `select_room <room>`, `send_message <text>` (to the selected room), `stop_agent <id>`, `open_widget <kind>`,
  `sz_kill <pid>`, `sz_extend <pid> <time>`, `sz_ack <pid>`.
* **Limits:** 256 KiB per file, 500 items per list, 5000 nodes, 32 levels.
* **Errors:** an unknown node or property and a bad value are errors with the line. An unknown action or a wrong number of
  arguments is not an error of the file: the button is disabled and its tooltip says why.

The full reference (every property, every field) is the module documentation at the top of
`crates/mlc-ui-kdl/src/lib.rs`. A bigger example is `crates/mlc-ui-kdl/examples/agents.kdl`.

### 2.2 A native widget

1. **Choose the crate.** `mlc-ui-nav`, `mlc-ui-chat` or `mlc-ui-system` when it fits there; `crates/mlc-ui-app/src/app/` when it
   needs the app itself; a new crate when it is big. A new widget crate depends on `mlc-ui-theme`, `mlc-ui-kit`,
   `mlc-ui-workspace`, `mlc-ui-state` and `mlc-protocol`, on no other UI crate.
2. **Write the widget.** This one compiles and passes the tests of §4.2 as it stands:

```rust
use gpui::{App, Context, Entity, FocusHandle, Render, ScrollHandle, SharedString, Subscription, Window, prelude::*};
use mlc_protocol::Lifecycle;
use mlc_ui_kit::{ScrollExt as _, icons, panel};
use mlc_ui_state::AppStore;
use mlc_ui_workspace::{AnyWidget, KindTraits, MenuChoice, MenuGroup, PlaceholderWidget, Widget, WidgetControls, WidgetRegistry};
use serde_json::{Value, json};

pub const KIND: &str = "busy";

pub struct BusyWidget {
    store: Entity<AppStore>,
    all: bool,                 // saved
    names: Vec<SharedString>,  // what is drawn
    focus: FocusHandle,
    scroll: ScrollHandle,      // in the struct: one made in `render` jumps to the top on every redraw
    _sub: Subscription,
}

impl BusyWidget {
    pub fn new(state: Value, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let sub = cx.observe(&store, |this, _, cx| this.refresh(cx));
        // Any state must be accepted: null, an older one, garbage.
        let all = state.get("all").and_then(Value::as_bool).unwrap_or(false);
        let mut this = Self { store, all, names: vec![], focus: cx.focus_handle(), scroll: ScrollHandle::new(), _sub: sub };
        this.refresh(cx);
        this
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let names: Vec<SharedString> =
            self.store.read(cx).agents_sorted(None).iter().filter(|a| self.all || a.state.lifecycle() == Lifecycle::Busy).map(|a| a.spec.name.clone().into()).collect();
        if names != self.names {
            self.names = names;
            cx.notify(); // only when what is drawn changed
        }
    }
}

impl Render for BusyWidget {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        panel::body(cx)
            .debug_selector(|| "busy".into())
            .track_focus(&self.focus)
            .scroll_y("busy")
            .track_scroll(&self.scroll)
            .children(self.names.iter().enumerate().map(|(ix, name)| {
                gpui::div().debug_selector(move || format!("busy-row-{ix}")).flex_none().truncate().child(name.clone())
            }))
    }
}

impl Widget for BusyWidget {
    fn kind(&self) -> SharedString { KIND.into() }
    fn title(&self, _: &gpui::App) -> SharedString { "Busy agents".into() }
    fn icon(&self, _: &gpui::App) -> Option<SharedString> { Some(icons::AGENT.into()) }
    fn controls(this: &Entity<Self>, cx: &App) -> WidgetControls {
        let me = this.read(cx);
        let show = |id: &'static str, label: &'static str, all: bool| {
            MenuChoice::choose(id, label, me.all == all, WidgetControls::on(this, move |w, _, cx| {
                w.all = all;
                w.refresh(cx);
                cx.notify();
            }))
        };
        let menu = vec![MenuGroup::new("Show", vec![show("busy-working", "At work", false), show("busy-all", "All agents", true)])];
        WidgetControls { context: Some(format!("{} agents", me.names.len()).into()), menu, ..Default::default() }
    }
    fn save_state(&self, _: &gpui::App) -> Value { json!({ "all": self.all }) }
    fn focus_handle(&self, _: &gpui::App) -> Option<FocusHandle> { Some(self.focus.clone()) }
}

pub fn register(cx: &mut gpui::App) {
    let traits = KindTraits { min_size: Some((240., 200.)), tool: true, keywords: "working running".into(), ..Default::default() };
    cx.default_global::<WidgetRegistry>()
        .register_with(KIND, "Busy agents", traits, |state, window, cx| match AppStore::try_global(cx) {
            Some(_) => AnyWidget::new(cx.new(|cx| BusyWidget::new(state, window, cx))),
            None => PlaceholderWidget::build(KIND, state, cx),
        })
        .set_icon(KIND, icons::AGENT);
}
```

3. **Register it.** Call `register` from `init` in `crates/mlc-ui-app/src/lib.rs`, after `mlc_ui_workspace::init` and
   `AppStore::init` (a kind inside the app: from `register_widgets` in `crates/mlc-ui-app/src/app.rs`, with a row in `APP_KINDS`).
4. **Targets, shortcut, first layout: only when needed.** Pinned targets go into `crates/mlc-ui-app/src/app/widgets.rs`, a global
   action and its key into `register_actions` and `bind_keys` of `crates/mlc-ui-app/src/lib.rs`, a place in the first layout into
   `default_layout()`.
5. **New data or a new action** goes through the store: a request in `mlc-protocol`, the handler in `mlc-daemon`, the same
   request in the mock, an action on `AppStore`. A widget never talks to the daemon itself.

Use what is there: `panel::{body, search, empty, row_actions}` for the content, the components of `mlc-ui-kit`, colours and
sizes from `cx.theme()`, scrolling only through `ScrollExt` (`docs/specs/scroll.md`), layout by size only through
`mlc_ui_kit::layout::responsive` (`docs/GPUI-PITFALLS.md`). Text that people may want to copy is `mlc_ui_kit::select::words(id, text)`
or a `Label` with `.selectable(id)`.

Work that takes time (files, programs, decoding) runs in a background task; never on the thread that draws.

## 3. The dock

### 3.1 The terminal

Kind `terminal`, `crates/mlc-ui-app/src/app/terminal.rs` and the folder beside it. It is a widget like any other: several at
once, in any pane, saved with the layout.

* **Opening.** Cmd+Shift+T or Ctrl+` opens one, goes to the open one, and from there back to the pane before.
  Cmd+Alt+T opens another. A new one opens below the chat, or as a tab when there is no room. It is not in the first layout.
* **Sessions.** One per project: folder, history, draft, running command. A terminal follows the selected project or is
  pinned to one with `{"category": "<id>"}`.
* **Commands.** One line at a time: `$SHELL -lc <line>` in the project's real folder, in a process group of its own, tagged and
  reported to sub-zero, at most 30 minutes. There is no PTY: no vim, no ssh, no password question, no colours. Stop sends
  SIGINT, after 2 s SIGTERM, after 5 s SIGKILL.
* **Bounds.** 5000 rows of 2000 characters. The output is never saved. Saved are up to 6 sessions with folder, draft (2000
  characters) and 64 lines of history (400 characters each). Lines that look like credentials are left out; that is a best
  effort, not a promise.
* **Hidden tabs keep running.** Closing the tab, resetting the layout or quitting ends the commands, without a question.
* **The file system** is touched only when the person acts, never by restoring or drawing.
* On the mock the shell is simulated and nothing runs on the machine.

Some names still say "drawer" (`toggle_terminal_drawer`, `SystemOverlay::set_bottom_inset`). There is no drawer.

### 3.2 Resizing

* The line between two panes is 5 px wide and can be caught on 12 px. Drag it, or focus it with Tab and use the arrow keys
  (2 % of the split per press, 8 % with Shift). A double click gives every pane of that split the same share.
* A pane never gets smaller than the largest minimum of its tabs, and never below 120 px.
* Sizes are shares of the split, not pixels. When the window grows, every pane grows.

### 3.3 Direction arrows

Every header has four arrows. An arrow pulls the widget one step in that direction. The same on the keyboard:
Cmd+Ctrl+Alt+arrow; with Shift added it joins the neighbour as a tab. The tree logic is pure
(`crates/mlc-ui-workspace/src/layout/pull.rs`: `pull_plan`, `pull`, `split_out`, `join`), the check for room and the buttons are in
`crates/mlc-ui-workspace/src/dock/arrange_ui.rs`.

**The widget is alone in its pane.** `d` is the direction. Look for the nearest split along `d` in which the pane, or the
group it is in, has a neighbour on side `d`:

* **Swap:** the pane is a direct child of that split. It changes places with the neighbour; both keep their sizes. The
  opposite arrow undoes it exactly.
* **Hop:** the pane is inside a group. It leaves the group, stands beside it and takes half of the group's size.
* **Dock to the edge:** there is no such split, the pane is already at the edge of the window. It becomes a strip along
  the whole edge with 30 % of the space. If it is that strip already, the arrow is off.

**The pane has several tabs.** The arrow takes the active tab out into a pane of its own on side `d`.

**Join** (Shift and click, or the keys with Shift): the active tab moves into the neighbouring pane as a tab.

An arrow that would push some pane below its minimum is dimmed, and its tooltip says "No room to move down". Example, for
`Sidebar | (Chat above Terminal) | Agents`: Terminal right gives `Sidebar | Chat | Terminal | Agents`; Terminal down gives the
terminal under all three.

### 3.4 The header

#### 3.4.1 What is in it

50 px high (`TAB_BAR_HEIGHT` in `crates/mlc-ui-workspace/src/dock.rs`), at every text size. The whole header is the handle for
dragging the pane. Two or more tabs show as chips; more tabs than fit collapse into a switcher.

#### 3.4.1.1 The customizable header

The person chooses which buttons a header has and in which order. One choice serves the headers of all widgets.

**Row.** `crates/mlc-ui-workspace/src/dock/header.rs`. One row of 50 px: `[grip] [tab strip or title + empty part] [buttons in the person's order]`.
The whole header is the drag handle of the pane.
The row is laid out by a small custom element (`HeaderRow`): in `prepaint`, when its final width is known, it measures
every control at its natural width (the widget's toolbar is whatever size the widget made it), decides what fits
(`plan`, a pure function with unit tests) and places those; the title gets the rest. No frame is drawn with a stale
decision and no measurement of the previous frame is involved.

| Button (`HeaderButton`, saved id) | What | Shown when | Dropped when narrow |
|---|---|---|---|
| `drag_grip` | six dots, left edge; fixed place, not reorderable | always | 3rd |
| `move_left`, `move_up`, `move_down`, `move_right` | the four arrows of §3.3 (24 px; dimmed when nothing can move) | no drag is out, pane >= 300 px | 1st, together |
| `widget_tools` | the widget's `toolbar` view, its buttons (`controls().actions`), then "⋯", the menu of the pane | the pane has a view | the toolbar 2nd, then the buttons (they go into the menu); "⋯" only when the widget has nothing in it |
| `open_view` | the caret that opens the launcher | a real tab strip (two or more views not collapsed into the switcher; also in the tabbed placement style with any number) | 4th |
| `fullscreen` | enter / exit fullscreen of this pane | the pane has a view, or is fullscreen | 5th |
| `close` | closes the active view (the header's close button of a single view or a collapsed group; the close button inside the active chip of a strip) | the view can be closed | never, but for the way back from fullscreen (below) |

**Collapse order** (first to go first): the four arrows together, the widget's toolbar, its buttons, "⋯" when the widget has
nothing in it, the grip, the caret, fullscreen. The context beside the title has what is left over: it is cut off before the
title is. "⋯" has a dot, and says so in its tooltip, while the menu's "Show" is not on its first choice, so that a filter is
never silent in a header without room for the context. Hiding the widget tools hides the buttons; "⋯" stays when the widget
has entries in it.

**The menu of the pane** (`dock/pane_menu.rs`). "⋯", a secondary click on the header or a tab, and Shift+F10 or the Menu key
on the focused tab open the same one: the buttons that have no place in the header, the widget's groups, then the pane's own
entries (fullscreen, duplicate, duplicate beside, "Header buttons…", close, close all views here). It is a dropdown over the
page under its button (or at the pointer), stays inside the window and scrolls when it is tall. Arrows, Home, End and Tab
move, Enter and Space choose, Escape closes it; the focus goes back where it was before an entry acts.

The title of a single view opens the view switcher ("Show another view here").

The title or tab strip keeps 96 px (`TITLE_MIN`) while anything but fullscreen and close can still be given up, then 56 px
(`TITLE_FLOOR`) before fullscreen goes; the close button does not go for width. A single view's header at 120 px, the
narrowest the dock allows, shows the title and close; fullscreen joins at 130 px (a strip has no header close button, so it
keeps fullscreen down to 120). Row padding is 4 px left and 6 px right.
**One exception:** while a pane fills the dock its exit button always shows. Below 130 px there is no room for both, so the
close button goes instead (`plan_maximized`); it is back when the pane is wider or no longer fullscreen.
Hiding Close in the preferences never removes the way to close a widget: the pane's menu ("Close view"), middle click on a
tab, Delete on a focused tab and the shortcut stay. Arrows are four ids, not one group, so somebody who wants only up and
down (or none) has that and the editor is one uniform row per button; they collapse together so the pane never shows a
partial d-pad.

**Fullscreen.** `Dock::toggle_maximize`. The pane with the focus is always in sight: a view that is opened, activated or moved
to another pane while one fills the dock puts the layout back (`show_active_pane`); one that opens as a tab of the fullscreen
pane is seen there. The button is 28 px with a `corners-out` / `corners-in`
glyph (the enter and exit states), the tooltip "Fullscreen · ⌘⌥M" / "Exit fullscreen · ⌘⌥M" (the label is read from the live
key binding), `aria_toggled` for the state, `aria_keyshortcuts`, and it is focusable and activates with Enter and Space.
While a pane fills the dock its header always shows the exit button, even when the person hid the fullscreen button
(the pane may have been entered by the shortcut, the palette or a double-click). A keyboard activation keeps focus on the button (its
focus handle lives in the pane's tab-strip state, not in the element, because the pane is drawn in another place of the
tree when it fills the dock); a mouse click hands focus back to the widget. There is **no** new Escape binding: terminals
and editors need it. `cmd-alt-m` (`ToggleMaximizePane`) stays.

**Double-click.** A double-click on the empty part of a header does nothing, unless the option "Double-click the header to toggle
fullscreen" is on (off by default).

**Preferences** (`dock/header_prefs.rs`, pure, serde-friendly):

```rust
pub struct PaneHeaderPrefs { pub buttons: Vec<(HeaderButton, bool)>, pub double_click_fullscreen: bool }
```

Saved as JSON under the setting **`ui.pane_header`**:
`{"buttons":[{"id":"drag_grip","visible":true},{"id":"move_left","visible":true},{"id":"move_up","visible":true},
{"id":"move_down","visible":true},{"id":"move_right","visible":true},{"id":"widget_tools","visible":true},
{"id":"open_view","visible":true},{"id":"fullscreen","visible":true},{"id":"close","visible":true}],
"double_click_fullscreen":false}` (this is also the default). The list
is the order of the right-hand group; the grip is first and stays at the left edge. Parsing is lenient
(`PaneHeaderPrefs::from_value`, never fails): an unknown id is ignored, a repeated id keeps its first entry, a visibility
that is not a boolean means the default, ids the saved value does not list are appended with their default visibility
(a button added by a newer build shows up for everybody), and anything that is not an object is the default. The entries
may also be `["id", visible]` or a bare `"id"`. It is not part of a saved layout.

**Wiring.** The dock cannot read the store (layering): the app pushes the value in (`Dock::set_header_prefs`, no event)
and hears about the dock's own editor through `DockEvent::HeaderPrefsChanged(PaneHeaderPrefs)`. `mlc-ui-app`
(`app/header_settings.rs`) loads `ui.pane_header` when a window opens and on every (re)connect, unless the person already
changed the buttons in this run (then a connection writes their choice again, which heals a write that failed while mlcd
was away), and saves on every change from either editor. Until the saved value was read once nothing is written: a change
made before that goes onto the saved buttons when they arrive (`PaneHeaderPrefs::with_changes`). The mock keeps arbitrary settings, so `--mock` works unchanged.

**Editing.** Three entry points, one value, live: (1) the pane's menu has
"Header buttons…" (a secondary click on the header of an empty pane opens the editor directly); (2) the dock's editor (`dock/header_editor.rs`), a popover under that header: one row per
button with a switch and move up / move down (the grip has no move buttons), the double-click switch, "Reset to default",
Done, a preview strip, Escape, "close view" or "close pane" (which then close only this) or a click outside closes it and focus
returns where it was; (3) Settings > Layout & appearance >
"Widget header" (the same rows, with a sentence per button, the preview, the switch and the reset). The preview is
`mlc_ui_workspace::header_preview`, shared by both. Every edit applies to all headers at once. All controls are labelled,
operable by keyboard, and have a focus ring.

The launcher, the view switcher and the header editor are modal over the window they dim: the wheel and the pointer do not
reach it, and the press that closes a popup does nothing else.

The glyphs are in `mlc-ui-theme` (`CORNERS_OUT`, `CORNERS_IN`, `WRENCH`, `DOTS_SIX_VERTICAL`). The tab strip and the
editor's rows are arbitrated scrollers from `mlc-ui-scroll` (docs/specs/scroll.md); a vertical wheel pans a strip that does
not fit.

### 3.5 Dragging and fullscreen

* Drag a header to move the pane, a chip to move one tab, a row of the sidebar to open that room. Over a pane there are four
  targets: its left, right, upper and lower half. The outer 32 px of the dock are targets for a strip along that edge
  (not for a room from the sidebar). There is no "drop in the middle": joining as a tab is Shift and an arrow. Escape cancels.
* Fullscreen is Cmd+Alt+M or the button. Opening or focusing a view in another pane ends it.
* A right click on a header opens the pane's menu, the one behind "⋯": the widget's options, fullscreen, duplicate, "Header
  buttons…", close.

### 3.6 Saved layouts

`LayoutSnapshot` (tree, sizes, per tab kind and state) is saved as JSON under the setting `ui.layout`. A layout of a newer
version is refused; damaged sizes and indexes are repaired. "Reset layout" in Settings > Layout & appearance puts the first
layout back and closes everything else. The placement style and the header buttons are separate settings.

### 3.7 Keys of the dock

| Keys (macOS) | What |
|---|---|
| Cmd+T | open the launcher |
| Cmd+W, Cmd+Alt+W | close the tab, close the pane |
| Cmd+\\, Cmd+Shift+\\ | split right, split down |
| Ctrl+Tab, Ctrl+Shift+Tab, Cmd+Shift+] and [ | next and previous tab |
| Cmd+Alt+arrow | focus the neighbour |
| Cmd+Ctrl+Alt+arrow, with Shift | pull, join |
| Cmd+Alt+M | fullscreen |

## 4. How to test one

No test needs the daemon or a window on the screen, and none may touch the real data folder. The mock (`MockSource`) answers
every request of the UI from memory.

### 4.1 Run the tests that exist

```sh
cargo test -p mlc-ui-kdl                          # parser, bindings, live reload
cargo test -p mlc-ui-workspace                    # layout tree, dock, header, launcher
cargo test -p mlc-ui-nav --test ui                # sidebar, forum, agents, palette
cargo test -p mlc-ui-app --test terminal_widget   # the terminal in the real app root
cargo test -p mlc-daemon --test system            # system category, KDL to the live folder, staging a build
```

### 4.2 Test a new native widget

Two things break most often: the saved state, and the layout in a small pane. This is the test of the widget of §2.2. It needs
`gpui` and `mlc-ui-kit` with the feature `test-support` as dev-dependencies.

```rust
use std::{sync::Arc, time::Duration};

use busy::{BusyWidget, KIND};
use gpui::{AppContext as _, TestAppContext, WindowHandle};
use mlc_ui_kit::sweep::{Findings, mount_pane, sizes};
use mlc_ui_state::{AppStore, MockOptions, MockSource};
use mlc_ui_workspace::{Dock, WidgetRegistry};
use serde_json::{Value, json};

fn setup(cx: &mut TestAppContext) {
    let src = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
    let store = cx.update(|cx| {
        mlc_ui_kit::init(cx);
        mlc_ui_workspace::init(cx);
        let store = AppStore::init(Arc::new(src), cx);
        busy::register(cx);
        store
    });
    for _ in 0..400 {
        cx.run_until_parked();
        if store.read_with(cx, |s, _| !s.agents.is_empty()) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5)); // the mock answers from its own threads
    }
    panic!("the mock never answered");
}

#[gpui::test]
fn the_state_goes_round_and_garbage_is_accepted(cx: &mut TestAppContext) {
    setup(cx);
    let window: WindowHandle<Dock> = cx.add_window(Dock::new);
    for (given, saved) in [(Value::Null, false), (json!({"all": true}), true), (json!({"all": "x"}), false), (json!([1]), false)] {
        let state = window.update(cx, |dock, window, cx| dock.open_kind(KIND, given, None, window, cx).save_state(cx)).unwrap();
        assert_eq!(state, json!({"all": saved}));
    }
}

#[gpui::test]
fn it_fits_at_every_size(cx: &mut TestAppContext) {
    setup(cx);
    let min = cx.update(|cx| cx.global::<WidgetRegistry>().traits(KIND).min_size.unwrap());
    let mut found = Findings::default();
    for (w, h) in sizes(&[900., min.0], &[600., min.1]) {
        // The first frame after a resize, in a new pane each time: that is where late layouts show.
        let (mut rig, _) = mount_pane(cx, true, |window, cx| cx.new(|cx| BusyWidget::new(json!({"all": true}), window, cx)));
        rig.resize_first_frame(w, h);
        let pane = rig.region("busy").expect("the widget is drawn");
        let rows = rig.indexed("busy-row-", 50);
        assert!(!rows.is_empty(), "the demo has agents");
        found.stacked(&format!("{w}x{h}"), &rows);
        for row in &rows {
            found.check("wide", row.right() <= pane.right() + 0.5, || format!("{w}x{h}: {}", row.describe()));
        }
    }
    found.assert_clean("the busy widget");
}
```

`mlc_ui_kit::sweep` also checks parts that stand side by side (`beside`), inside each other (`inside`) and apart (`disjoint`).
Tag the parts with `.debug_selector(..)`; that costs nothing in a release build.

### 4.3 Look at it

Never capture the owner's screen. Render offscreen with `HeadlessAppContext` in a scratch crate outside the repository;
`crates/mlc-agent/prompts/high/06-checking-layout.md` has the whole recipe. Look at the smallest size, the largest text, light and
dark, and at the empty state.

`malachite --mock` and `malachite-ui --mock` open a real window on demo data, without a daemon. They are for the owner; an agent
must not start them.

### 4.4 Test a KDL widget

There is no command that checks a KDL file. The first check is the UI itself: a file with an error shows a red banner with
the line, and the last good version stays. In the repository a file can be checked by a test that calls
`mlc_ui_kdl::parse_widget(text)` (`crates/mlc-ui-kdl/tests/parse.rs`).

## 5. How to install one

### 5.1 A KDL widget

* **An agent** in the system category writes `widgets/<name>.kdl`, commits, and lands it with `merge_branch {"into": "main"}`.
* **The owner** writes the file into the project's folder and commits it to `main`:

```sh
mlc vcs status Malachite                          # A widgets/agents.kdl
mlc vcs commit Malachite -m "Add the agents widget"
```

With every commit on `main` the daemon copies `widgets/*.kdl` to the live folder (`ui/widgets` in the data folder) and deletes there what
was deleted on `main`. The UI sees the change after 150 ms. Then it is in the launcher under its file name. Deleting the file
and committing removes the widget; an open tab says "widget removed".

### 5.2 A native widget

1. Build in the working copy of the project that holds Malachite's source:

```sh
cargo build -p mlc-ui-app --bin malachite-ui      # the program is $CARGO_TARGET_DIR/debug/malachite-ui
```

2. An agent hands it over with the tool `stage_ui_build {"binary": "<path>", "note": "<what changed, which tests passed>"}`. The file must be an
   executable Mach-O program inside the working copy or the build folder. Agents on the preset Moderate do not have this tool:
   use Basic or High.
3. Sub-zero stores it as a candidate, and the UI shows the card "Apply new UI". The same list in a terminal:

```sh
mlc sz ui builds
```

4. The owner clicks **Apply** (or uses `mlc sz ui apply`). The UI restarts; agents go on working. If the new build crashes in its first
   30 seconds, sub-zero goes back to the one before. `mlc sz ui rollback` does that by hand. The newest five builds are kept.

An agent never applies, starts or installs a build. There is no command for staging a build by hand: only agents can.

## 6. What is missing

Nothing in this section exists. The names are proposals.

### 6.1 KDL widgets

* No state of their own: nothing is saved, two tabs of one widget show the same.
* No text input, no pictures, no drawing, no table with columns.
* No messages of a room, and no data beyond the fixed snapshot.
* No action to start an agent, run a schedule or answer an approval.
* No minimum size of their own (always 200x160) and no search words; the launcher shows the file name, not the title.
* They cannot be pinned to a project.
* No way to check a file before it is live (a command or a tool for agents).
* No widgets come with Malachite, although a release can carry some (`docs/specs/updates.md` §11).

### 6.2 Native widgets

* A widget cannot ask before it closes (`confirm_close`). Closing a terminal ends its commands without a question.
* It cannot say that its state changed (`state_revision`); the app compares all states every 2 s.
* It cannot name a preferred size or shape (`preferred`), only a minimum.
* Its layout cannot be locked to an aspect ratio. A widget with a fixed shape must fit itself into its pane.
* A widget cannot be added to a running UI: every native change is a new build of the whole program.

### 6.3 The dock

* **Tile everything** and **equalize all**: today only one split can be made equal. Idea for tiling: try every number of rows, keep
  those where all minimums fit, take the one whose cells come closest to the wanted shape, put what does not fit as tabs into
  the last cell, and move the live tabs instead of building them again.
* **Best place for a new widget**: split the largest pane along its longer side when both halves keep their minimum, else a tab.
* **Grow a pane with a key** without going to the line between the panes.
* **Fixed widths**: the sidebar gets wider with the window, because sizes are shares.
* **Home and End** on a focused line, and its position for screen readers.
* **More room for content**: a header of 28 px instead of 50 px, a titlebar of 42 px instead of 52 px, a status bar of 26 px instead of 37 px,
  a sidebar that folds to a rail of 56 px, and smaller minimum sizes. At 1440x900 about 8 tool panes fit today.
* **Settings, the palette's dialogs and the approval cards** are not widgets.

### 6.4 A real terminal

What is missing is a PTY and an emulator: vim, ssh, REPLs, password questions, colours. It needs a crate of its own: a shell on a PTY
with its own process group and tag, an emulator (`alacritty_terminal` or an own grid on `vte`; neither is in `Cargo.lock`), a GPUI
element that draws a grid of cells, key and mouse encoding, a filter for dangerous escape sequences, and a text mirror for screen
readers. Sub-zero would have to treat it as a process without an end. Without a PTY two things are possible at once: colours
from escape sequences, and sending typed lines to a running command.

### 6.5 Speed

Known places that do more work than they must, read from the code and not measured:

| Place | What happens |
|---|---|
| Chat composer | every key press redraws the whole chat widget (`composer_changed` in `crates/mlc-ui-chat/src/chat/composer.rs`) |
| Streaming text | the rows and the trajectory of all loaded messages are built again for each batch (`sync` in `crates/mlc-ui-chat/src/chat.rs`) |
| Dragging a divider | every pointer move draws the dock again, with all headers; each pane whose size changed draws its widget |
| `Dock::render` | the theme is copied and the key labels are looked up on every draw |
| Terminal output | the widest of up to 5000 rows is searched again after every chunk |
| Saved layout | every 2 s all states are turned into JSON and compared |

There is no benchmark for the UI (`mlc-ui-bench` does not exist). Measure before changing one of these; what has been measured is in
`docs/perf.md`. A fix needs a test that counts work (rows built, notifications), not time.
