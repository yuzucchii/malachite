# Widget overhaul: the terminal as a widget, resizing, direction arrows, density and responsiveness

Status: design (nothing of it is built or committed; no contracts or stubs exist yet). **Normative** once the owner
accepts it: where code and this text disagree, the text is the intent and the code is fixed (or the text is changed
deliberately, with the reason). Read the whole document before touching code; CLAUDE.md and docs/ARCHITECTURE.md still
apply. The iOS Simulator widget has its own spec, `docs/specs/simulator.md` (another agent writes it; it did not exist
when this was written). This document only says what the dock gives it (§3.7).

Line numbers below are as read on 2026-12-18 in the worktree `malachite-providers.nosync` (branch `feat/providers`).
Other work is editing `app.rs`, `status.rs`, `picker.rs`, `composer.rs` and `settings.rs` at the same time, so
**re-grep before you edit**. Everything marked *hypothesis* is a reading of the code that nobody has measured yet.

## 0. What this is

The owner's words (dictated, not a programmer, wants to be proud of the result): the UI must be "10x more responsive and
10x more widgety", very easy to use and minimal. Every part of the UI is a widget. The terminal is a scratchpad today and
must be a widget. Every widget is resizable and has arrows to pull it into another direction. As many widgets as possible
fit on screen. An iOS Simulator widget exists for people working on iOS apps.

This document turns that into testable requirements (§1), maps what exists (§2), designs the change (§3), lists the
concrete reasons the UI can feel slow and how to measure them (§4), splits the work into single-role packages (§5) and
lists what the owner must decide (§6).

## 1. What the owner asked for, as testable requirements

| # | Requirement | How it is tested |
|---|---|---|
| R1 | The terminal is a widget kind `terminal`: in the registry, the launcher, the palette, saved layouts, tab menu. There is no drawer: no `terminal_visible`, no `terminal_height`, no bottom strip, no `Collapse` event. | `crates/mlc-ui-app/tests/app.rs` (the drawer test is rewritten): `ShowTerminal` puts a `terminal` tab in the dock; `MalachiteRoot::is_terminal_open` no longer exists; a saved layout with a `terminal` tab restores one. |
| R2 | Any number of terminals, each with its own session (folder, history, draft, running command, sub-zero owner), saved with the widget. | T1 tests (§5.4): two instances run different commands in different folders and register different sub-zero owners; state round-trips. |
| R3 | Every widget kind is resizable: every divider has a hit area of at least 12 px, can be moved with the keyboard, double-click equalizes, every size is remembered (including the height the terminal used to forget). | `dock_resize.rs`-style headless tests (§5.4, D2); layout migration tests (A1). |
| R4 | Every pane header has four direction arrows (left, up, down, right) with the behaviour of §3.3 in each situation, plus keyboard equivalents; they are pure layout-tree operations. | Property tests in `layout.rs`/`layout/pull.rs` (L1); headless header tests (D1). |
| R5 | As many widgets fit as possible: smaller minimum sizes (§3.2.3), slimmer chrome (§3.4), a "tile everything" command and an auto-placement for new widgets. At a 1440x900 window the minimum-size grid holds 20 tool panes (8 today); at the smallest window (1050x630) 6 (3 today). | Arithmetic of §2.2 re-checked by a unit test over the registered kinds (MS1); `tile` property tests (L2). |
| R6 | Minimal chrome at default zoom: pane header 28 px (50 today), titlebar 42 px (52), status bar 26 px (37), no title shown twice, the sidebar collapses to a 56 px icon rail. | Metric tests in `mlc-ui-theme` (A2); sidebar rail test (N1). |
| R7 | The UI is measurably more responsive: the targets of §4.2 hold on an idle machine, reported before and after with the protocol of §4.2. | The bench package (B0) and the report (B1). |
| R8 | An iOS Simulator widget can be a first-class widget: a registered kind that uses the dock's header and toolbar slot, declares its own minimum and preferred size, letterboxes its device frame, and keeps the default "hidden means free" rule. | `simulator.md`; the dock hooks of §3.7 (W0) are tested here. |
| R9 | Nothing the owner has is lost: saved layouts load, the terminal keeps its safety rules (mock never touches the machine, real commands run only when the person acts, in the real project root, never moved to another folder, groups killed when the session ends). | A1 migration tests; T1 tests ported from `app/terminal/tests.rs`. |
| R10 | Everything operable by mouse is operable by keyboard and labelled for screen readers (arrows, dividers, tile, equalize, rail). | Headless tests dispatch the actions; aria labels asserted through `debug_selector` / accessibility nodes where the dock tests already do. |

## 2. Current state

### 2.1 The dock and the layout tree

* `crates/mlc-ui-workspace/src/layout.rs` (1188 lines, pure, no GPUI): `Layout<T>` = `Node::Split{id, axis, children,
  sizes}` | `Node::Tabs{id, items, active}` + `active_pane` + an id allocator (`:253-300`). `sizes` are fractions that
  sum to 1. `normalize()` (`:634`) keeps: no split with fewer than 2 children, no same-axis nested splits (so axes
  alternate), only the root pane may be empty. Operations: `add_item`, `insert_item`, `remove_item`, `close_pane`,
  `split` (new pane takes half of its neighbour, `:446`), `move_item`, `move_item_to_split` (`:515`), `neighbor`
  (`:549`), `drag_divider` (pixel based, delegates to `sizing::resize`, `:597`), `set_split_position` / `resize_by`
  (fraction based, `:605`, `:624`: **tested but never called by the dock**: there is no keyboard resizing today),
  `to_snapshot` / `from_snapshot` (repairs bad sizes, active indexes, degenerate splits, `:693`, `:710`).
  Tests: 16, including a deterministic xorshift random-operation test that checks the invariants after every step
  (`many_random_ops_keep_invariants`, `:1131`).
* `crates/mlc-ui-workspace/src/dock.rs` (1568 lines) holds everything else in one file: the `Dock` entity (state,
  tree mutations that all end in `commit`, `:726`), sizing glue (`widget_minimum` `:782`, `fits_beside` `:794`), drag
  and drop (`:842-900`, zones from fractions with a 25 % edge, `:53`), rendering (`render_node` `:902`,
  `render_divider` `:957`, `render_pane` `:978`, `render_tab` `:1255`, `Render for Dock` `:1461`) and the action
  handlers (`:746-780`). `dock/launcher.rs` (898 lines) is the view launcher.
* `crates/mlc-ui-workspace/src/sizing.rs`: `DIVIDER = 5.0` px (`:8`); `Minimum::of(base, floor, text_size)` (`:21`):
  per-kind base, never below `floor` (the dock's `min_pane_size`, 120 px, never changed by the app), growing 6 px of
  width and 8 px of height per text step above 15 px; `minimum()` of a subtree counts **every tab** of a pane and the
  dividers; `resize()` reconstructs the rendered lengths (water-filling the minima) before moving a divider.
* Only the active tab of each pane is a live widget (`sync_tabs`, `dock.rs:328`; `Tab` in `tab.rs`): hidden tabs keep
  `{kind, saved state, title, icon}` and are rebuilt through the registry when shown (`Slot::Dormant`).
  `WidgetRegistry` + `KindTraits {min_size, tool, frameless, hidden_from_launcher, keywords}` are in `widget.rs`.
* The app root renders the dock inside `.cached(...)` (`app.rs:~690`), and the dock renders each pane's widget through
  `AnyView::cached` (`dock.rs:1126`).
* Keyboard today (key context `Dock`, `lib.rs:96-125`): `cmd-\` split right, `cmd-shift-\` split down, `cmd-w` close
  tab, `cmd-alt-w` close pane, `ctrl-tab` / `cmd-shift-[ ]` cycle tabs, `cmd-alt-arrows` focus pane,
  `cmd-ctrl-alt-arrows` = `MoveTabLeft/Right/Up/Down`: with several tabs the active tab splits out to that side
  (`move_tab_to_split`), with one tab it joins the neighbouring pane as a **tab** (`Dock::move_active_tab`,
  `dock.rs:746`). `cmd-t` opens the launcher. No keyboard resizing.

### 2.2 What the dock costs in pixels (default zoom: `text_base` 14 px)

| Chrome | Pixels | Where |
|---|---|---|
| Pane tab strip (always, even for one widget and even for the frameless sidebar) | **50** high (constant, ignores zoom) | `dock.rs:176` `TAB_BAR_HEIGHT` |
| Tab chip / close button / "open view" button | 36 / 28 / 32 wide, 6 gutter | `dock.rs:1255-` (`h(px(36.))`), `:177-179` |
| Divider | 5 px wide, 1 px visible line, hit area = the same 5 px | `sizing.rs:8`, `dock.rs:957-976` |
| Pane card | radius 18 px (`radius_lg`), no outer padding | `dock.rs:1205` |
| Content padding of a tool panel | 16 px sides, 4 top, 16 bottom, 12 gap; context row 32; search field 38 | `mlc-ui-kit/src/panel.rs:8-70` |
| Titlebar | `caption_height` = `text_base + 38` = **52** | `mlc-ui-theme/src/lib.rs:305` |
| Status bar | `control_height + 5` = **37** | `mlc-ui-system/src/overlay.rs:32` |
| Terminal drawer | 6 px handle + 40 px header + 32 px input row + 8 px bottom; **224 px default, 132 px minimum**; maximum `(window − 448)` clamped to 132..55 % of the window | `app/terminal.rs:981` (`drawer_height`), `app.rs:115` |

Consequences: three stacked widgets lose 150 px to tab strips alone. The default drawer shows
`224 − 6 − 40 − 32 − 8 = 138 px` of output = **about 7 lines** (rows are `text_sm + 7` = 20 px); at its 132 px minimum,
2 lines. At the smallest supported window (1050x630) the drawer can be at most 182 px.

Capacity arithmetic (not measured; `n = floor((extent + d) / (min + d))` per axis, `d` = divider): a typical tool pane
today is about 340x300 (agents 360x300, forum 340x264, orchestration 340x320, diff 336x248). Dock area at 1440x900 today
= 900 − 52 − 37 = 811 high: 4 columns x 2 rows = **8 panes**; at 1050x630: 541 high, 3 x 1 = **3 panes**.
With the new minimum 280x200 (§3.2.3), `d` = 4, titlebar 42, status 26: area 1440x832: 5 x 4 = **20 panes**; at
1050x630 (562 high): 3 x 2 = **6 panes**.

### 2.3 Minimum sizes today (width x height, inclusive of the 50 px strip)

| Kind | Min | Declared in |
|---|---|---|
| `sidebar` (frameless, hidden from launcher) | 248x300 | `mlc-ui-nav/src/lib.rs:127-134` |
| `chat` | 352x320 | `mlc-ui-chat/src/lib.rs:66-70` |
| `forum` (hidden from launcher) | 340x264 | `mlc-ui-nav/src/lib.rs:135-142` |
| `agents` | 360x300 | `mlc-ui-nav/src/lib.rs:143-155` |
| `diff` | 336x248 | `mlc-ui-chat/src/diff.rs:48` |
| `symbols` | 280x212 | `mlc-ui-chat/src/symbols.rs:42` |
| `files` | 260x260 | `mlc-ui-app/src/app.rs:122` `APP_KINDS` |
| `orchestration` | 340x320 | same |
| `approvals`, `outbox` (hidden from launcher) | 302x276 | same |
| `processes` / `daemons` | 320x280 / 300x240 | `mlc-ui-system/src/lib.rs:50-67` |
| `palette` (docked, hidden) | default 200x160 | `mlc-ui-nav/src/lib.rs:156-162` |
| `kdl:<stem>` (tool) | default 200x160 | `mlc-ui-kdl/src/library.rs:43` |
| unknown / unregistered | 200x160 | `sizing.rs:20` |

The window minimum is 1050x630 (`mlc-ui-app/src/lib.rs:494`, `window_min_size`). Three default panes (sidebar + chat +
agents) need 248 + 352 + 360 + 2 x 5 = 970 px; a test keeps that under 1024 at every text size
(`sizing.rs:desktop_fits_at_every_text_size`).

### 2.4 What is resizable today

* Every split divider (5 px, mouse only): drag clamps at the neighbours' minima, hover tint, one `LayoutChanged` when the
  drag ends, also when released outside the dock (`dock_resize.rs`). Sizes are fractions and are saved with the layout.
* The terminal drawer's height (6 px handle, mouse only, whole window width). **Not saved** (`terminal_height` is a field
  of the root, `app.rs:169`) and not available to any other widget.
* The window (minimum 1050x630). Below the tree's minimum the dock scrolls.
* Not resizable / not possible today: keyboard resizing, double-click to equalize, a bigger hit area, per-widget pixel
  sizes that survive a window resize, any resizing of the drawer's width.

### 2.5 The terminal drawer today

All in `crates/mlc-ui-app/src/app/terminal.rs` (1040 lines) and `terminal/{session,runner,shell}.rs`, `terminal/tests.rs`
(490 lines).

* **One `Terminal` entity per window** (`app.rs:201`), shown in a drawer under the dock when `terminal_visible`
  (`app.rs:651`, `:702`). It has **one session per project** (`shells: HashMap<CategoryId, Shell>`), follows the
  selected project (`sync`, `:171`) unless a folder was opened for another project (`target`), keeps one shared input
  (`TextInput`, draft swapped per project) and a `uniform_list` transcript.
* **Shell model: line mode, no PTY** (DECISIONS 107, 162). On the mock source (`Mode::Simulated`) a tiny interpreter
  (`shell.rs`: `ls cd pwd cat find grep echo history clear help`) works on the project's files as the store lists them;
  nothing reaches the machine; the badge says "Simulated". On mlcd (`Mode::Process`) each submitted line runs as
  `$SHELL -lc <line>` (`runner.rs:~140`) in the session's folder, own process group, `stdin` = `/dev/null`,
  `TERM=dumb`, pagers off, `MALACHITE_TERMINAL=1`, tagged with `tag_env_here`, registered with sub-zero (Bounded, 30
  minutes) under one owner per session (`other:terminal:<project>:<app pid>-<n>`). One foreground command at a time
  (background jobs allowed; the waiter watches the group until empty). Stop = SIGINT, SIGTERM after 2 s, SIGKILL after
  5 s to the group. "End session", removing the project, closing the window and quitting kill the groups and release
  the owner (`end_shells`, `terminal.rs:598`); `sweep_orphans` releases the owners of dead app processes once per start.
  Builtins answered in the UI: `clear`, `history`, `cd` (one plain argument; bare `cd` = project root; `~` = home).
  Editors, REPLs, `ssh`, `sudo` password prompts do not work (stdin is closed, no tty).
* **Transcript**: `Session` (`session.rs`): at most 5000 rows (`LINE_LIMIT`), lines cut at 2000 chars, escape
  sequences and control characters dropped (so **no colours**), `\r` rewrites the open line (progress bars). **History**:
  128 entries, Up/Down recall with the unsent text kept. **Output is not saved anywhere**; neither is the history
  (`Session` lives in memory until the app quits). The draft is swapped per project while the app runs.
* **TCC rule** (DECISIONS 9, 163, ARCHITECTURE "macOS TCC"): agents never touch the project root; the human terminal is
  "the one place the GUI touches the project root directly". The terminal touches the file system **only when the
  person acts**: `submit` probes the folder first (`cannot_run_in`, `terminal.rs:771`), `cd` and "Open in terminal"
  probe the target; following the selection, rendering and restoring never do. A missing or unreadable folder refuses
  the command (the line stays in the input); a command is never moved to another folder. Writes reach Malachite as human
  changes when mlcd imports them. The terminal is a human's, so `mlc-policy` does not apply.
* **The mock is exercised by the same code**: `Terminal::new` picks `Mode::Simulated` when
  `store.source_name() == "mock"`; `malachite --mock` therefore never spawns a process.

### 2.6 Every place that assumes the terminal is a drawer

| Where | What |
|---|---|
| `mlc-ui-app/src/app.rs` | module docs `:1-30`; actions `ToggleTerminal` / `ShowTerminal` (`:77-80`); `TERMINAL_HEIGHT` `:115`; root fields `terminal`, `terminal_visible`, `terminal_height` (`:166-169`, built at `:201`, `:286-287`); `OpenPanel("terminal")` handler `:241-246`; `Collapse` subscription `:249-253`; `reset_layout` closes the drawer `:423`; `shutdown` ends sessions `:453-456`; `is_terminal_open` / `toggle_terminal_drawer` / `show_terminal` `:589-601`; `sync_bottom_inset` (tells `SystemOverlay` to stay above the drawer) `:603-613`; `.children(drawer)` `:651`, `:702`. |
| `app/terminal.rs` | `impl MalachiteRoot { open_terminal, toggle_terminal, terminal_drawer }`, `drawer_height`, the `Resize` handle, `Collapse`, Escape = hide. |
| `app/chrome.rs` | `MenuAnchors.drawer` (`:47`), `keyboard_anchor` prefers the drawer when it has focus (`:163-170`), `Command::Terminal` (`:98`, `:234` "Open terminal" in the project menu, `:509`). |
| `app/status.rs` | the status-bar "Terminal" toggle with `aria_expanded(self.terminal_visible)` (`:~600-608`) and its doc line (`:3`). |
| `app/explorer.rs` | "Open in terminal" (`:788-789`, `:1066-1080`) calls `root.open_terminal(Some((category, folder)))`. |
| `mlc-ui-app/src/lib.rs` | `ShowTerminal` / `ToggleTerminal` re-exports `:30`; launcher command "Terminal" `:82-90`; `ExternalPanels(["terminal"])` `:96`; `PanelShortcuts` `:98`; actions `:132-137`; bindings `cmd-shift-t` and ``ctrl-` `` `:178-179`; View menu item `:451`; crate docs. |
| `mlc-ui-nav` | `palette.rs:26-35` (`ExternalPanels`, `PanelShortcuts` docs), `palette_model.rs:175` ("Open terminal" panel command), `:354` (its test). |
| `mlc-ui-system/src/overlay.rs` | `set_bottom_inset` exists only for the drawer (`:8`, `:81-92`). |
| tests | `mlc-ui-app/tests/app.rs:529-545` (`terminal_drawer_toggles`); `app/terminal/tests.rs`. |
| docs | ARCHITECTURE.md ("Terminal drawer (`app/terminal`, 107, 162, 163)", the status bar and actions lists), DECISIONS 107, 162, 163. |
| saved state | **None.** Neither visibility nor height nor sessions are saved (`LayoutSnapshot` has no terminal field). An older build registered a `terminal` widget kind: `crates/mlc-ui-app/src/layout.rs` tests use a `terminal` tab as "an old build's unknown kind" (`:98`, `:115`). Registering the kind again makes such a tab live again with `null` state. |

### 2.7 Saved layouts today

`ui.layout` setting (`layout.rs:5`), written by `MalachiteRoot::write_layout` (`app.rs:467`) 800 ms after a change
(`SAVE_DEBOUNCE`, `:109`) and on close/quit/release. A change is detected by `check_layout` (`:430`), which runs on every
`DockEvent::LayoutChanged` **and every 2 s** (`LAYOUT_POLL`, `:113`) and compares `dock.snapshot(cx).to_json()` with the
last value: that is a `save_state` of every tab plus a JSON build and a deep compare every 2 s (widgets have no
"changed" signal). `LayoutSnapshot::VERSION` is 1 (`lib.rs:166`); `parse_saved_layout` (`crates/mlc-ui-app/src/layout.rs:38`) rejects a
newer version and drops tabs whose kind is unknown. The default layout is `Sidebar 19 % | Chat 53 % | Tabs[Agents, Diff,
Symbols, Files, Orchestration] 28 %` (`layout.rs:12`).

## 3. Design

### 3.1 The terminal as a widget (kind `terminal`)

#### 3.1.1 Shape

`TerminalWidget` (kind `terminal`, label "Terminal", tab glyph `icons::TERMINAL`) is today's `Terminal` entity moved into
the dock: **one entity per tab instead of one per window**. Same code, same safety rules, same per-project sessions
(`shells: HashMap<CategoryId, Shell>`), so the 490 lines of tests move with it. What changes:

* It lives in `crates/mlc-ui-app/src/app/terminal.rs` + `terminal/*` (it needs `mlc_ui_chat::effective_category`,
  `AppStore`, nav dialogs: only `mlc-ui-app` knows all of them; the layering rules stay).
* Registered with `KindTraits { min_size: Some((220., 96.)), tool: true, keep_alive: true, multi: true,
  keywords: "shell console command line", preferred: Some((520., 260.)) }`, glyph `icons::TERMINAL`.
* **Pinned or following.** State `{"category": "<id>"}` pins the instance to a project (same key the other project
  kinds use: `PROJECT_KINDS` in `app/widgets.rs:9` gets `terminal`, so the launcher offers "Follow selection" and one
  entry per project, and `matching_tab` works). No `category` = follows the selected project like chat does. A
  following instance keeps one session per project it has visited (as today); a pinned one only has its project's.
* **No own header.** The old 40 px header (`terminal.rs:846`) goes: its title is the pane header, its buttons
  (Stop while running, Copy transcript, Clear, End session) become `Widget::toolbar` (a small cached entity, the
  chat's pattern, `chat/toolbar.rs`) and the location text becomes the tab title (`Widget::title`):
  `Terminal · project/rel/dir` (`display_dir`). The content is the output list and the input row (28 px).
  "Hide terminal" is gone (it is a pane: close it with the tab's close button).
* **Escape** clears the draft when there is one, else moves focus back to the previously focused pane
  (`FocusPreviousPane`, §3.2.5). It never hides anything.
* **Header badge** keeps "Simulated" (mock) or the shell's file name; a running command shows a spinner dot in the
  tab (the widget's `icon` changes to a running glyph).

#### 3.1.2 Instances, working directory, history, saved state

Each instance saves (`Widget::save_state`):

```json
{
  "v": 1,
  "category": "<CategoryId>",                      // optional: pinned project
  "sessions": [                                    // at most 6, most recently used first
    { "category": "<CategoryId>",
      "cwd": "/abs/dir",                           // process mode: absolute; mock: path relative to the project root ("" = root)
      "history": ["cargo test", "ls"],             // newest last, at most 64 entries of at most 400 chars
      "draft": "git sta" }                         // at most 2000 chars
  ]
}
```

Rules (T1 implements, tests assert):

* **Never saved**: the transcript (up to 5000 rows can hold secrets and would be re-serialized every 2 s by the
  layout poll), running processes, sub-zero owners. A restored session opens with one `Note` row "Restored in
  `<display_dir>`" (the scrollback is gone; this is stated, not hidden).
* **History filter** (best effort, documented as such): a line is not saved when it contains `Authorization:`,
  `Bearer `, or an assignment `NAME=value` whose name matches `(?i)(KEY|TOKEN|SECRET|PASSWORD|PASSWD|AUTH)`.
* **Bounds on load** (untrusted input, never panics): unknown keys ignored, wrong types fall back per field, arrays and
  strings cut to the limits above, `cwd` must be absolute in process mode (otherwise dropped to the project root).
* **No file-system access on restore or render.** A saved `cwd` that no longer exists is found when the person submits:
  the existing refusal text appears and the line stays in the input (`cannot_run_in`). Test: restore with a
  non-existent folder, assert no `probe` happened and no row was added before the first submit.
* `Widget::save_state` returns a cached `Value` rebuilt only when a revision counter changes, and the widget implements
  `Widget::state_revision` (§5.2) so the 2 s poll skips it when nothing changed.
* `Duplicate` / "Open beside" in the tab menu copy kind + saved state (`Dock::duplicate_tab`): the copy has its own
  independent session, same folder and history, no running command.

#### 3.1.3 Lifetime: hidden tabs must not kill commands

The dock discards a hidden tab's widget (`Tab::discard`, `dock.rs:328`), and the terminal ends its sessions when the
entity is released (`cx.on_release(|this, cx| this.end_all(cx))`, `terminal.rs:133`). As a tab that would kill a running
`cargo build` the moment the person looks at another tab in the same pane. Decision: **`KindTraits::keep_alive`**: the
dock does not discard a hidden live widget of such a kind. The widget stays alive but unrendered (cost: its transcript,
at most 5000 short rows, and one `observe(&store)`, which is gated, §4.1 item 8). The widget is released only when its
tab is closed or the layout is replaced, which is exactly when sessions must end. (The alternative, a window-level hub
that owns the sessions and ends them from a new `TabRemoved` event, is more code and was rejected; if keep-alive proves
hard in `sync_tabs`, D5 may fall back to it and says so in its report.)

Closing a tab with a running command: v1 behaves like today's "End session" (kills the group, releases the owner), with
no prompt. Optional follow-up (§6, decision 3): `Widget::confirm_close` + `DockEvent::CloseRequested` so the app shows a
modal. `Reset Layout` closes terminals the same way.

#### 3.1.4 The drawer, its toggle and shortcut

The drawer is deleted (§2.6 lists every place). Behaviours:

| Action | New behaviour |
|---|---|
| `ShowTerminal` (launcher/palette "Terminal", status-bar chip, View menu) | Focus the most recently focused terminal (activating its tab if hidden); none open: open one (below). |
| `ToggleTerminal` (`cmd-shift-t`, ``ctrl-` ``, kept) | No terminal: open one and focus it. A terminal exists, focus elsewhere: focus it. The focused widget is a terminal: `FocusPreviousPane` (focus goes back to where you were; nothing closes). |
| Launcher row "Terminal" | Drill-down lists existing terminals, then "Follow selection"/projects not open yet, then **"New terminal"** (row appended for kinds with `KindTraits::multi`). |
| Project menu "Open terminal", explorer "Open in terminal" | `root.open_terminal(Some((category, folder)))` keeps its signature: reuse the first terminal pinned to `category` (or following the selection when it is the selected project), `enter_folder`, focus; none: open a pinned one. |
| Where a new terminal opens | `Dock::open_smart` (§3.3.5): split the chat's pane downward at 30 % when both parts keep their minimum (chat 300x220, terminal 220x96); else the best fitting split anywhere; else a tab in the chat's pane. It never opens beside a pane in a way that violates a minimum. |
| Status-bar "Terminal" item | Stays, as an "open or focus" chip like the agents and sub-zero chips (it loses its `aria_expanded` toggle state; accent colour while a terminal has focus). |
| `Reset Layout` | Replaces the layout (terminals close). Not in the default layout (§6, decision 4). |
| `SystemOverlay::set_bottom_inset` | Stops being called (the API stays; A1 removes the call). `status_bar_height` follows the new status bar (§3.4). |

#### 3.1.5 Migration of saved state

There is nothing to migrate: the drawer saved nothing (§2.6). A saved layout from before has no `terminal` tab, and one
from an older build that did have `terminal` tabs gets a live terminal following the selection (state `null` is valid).
A layout written by this build and read by an older build drops the `terminal` tabs (unknown kind, `parse_saved_layout`)
and keeps the rest. No `LayoutSnapshot::VERSION` bump is needed for the terminal (the version rises only if §3.6 adds
fields).

#### 3.1.6 The mock

Unchanged behaviour: each instance is `Mode::Simulated`, never spawns anything, lists the project's files per instance
(`refresh_files`; N instances = N `ListFiles` calls, acceptable, a shared cache is not worth it). `malachite --mock`
and every test on `MockSource` therefore stay free of processes. A test asserts that a mock terminal's `shell` type is
never `Mode::Process` (the existing `the_mock_runs_the_simulated_shell_over_its_files` test, ported).

#### 3.1.7 Real PTY and a terminal emulator versus the line model: evaluation and recommendation

| | Line model (today) | Real PTY + emulator |
|---|---|---|
| What runs | `$SHELL -lc <line>`, stdin closed, `TERM=dumb` | an interactive login shell on a pseudo-terminal, `TERM=xterm-256color` |
| Works | builds, tests, git, scripts, `ls`, anything non-interactive; safe: nothing can wait on a password or an editor forever | everything: vim, htop, ssh, sudo, REPLs, `git add -p`, readline, colours, progress bars, job control |
| Fails | editors, REPLs, prompts, colours (escapes are stripped), anything that checks `isatty` | nothing a normal terminal can do |
| Code today | shipped, about 2650 lines incl. 490 of tests, bounded memory (5000 rows), rows are plain text: copy, select and screen readers work | none; needs a cell-grid renderer GPUI does not have |
| Sub-zero fit | Bounded, 30 minute deadline per command, owner per session | an interactive shell lives indefinitely: `LifetimeKind::Unbounded` (`mlc-protocol/src/subzero.rs:130`) and a different kill ladder (SIGHUP on pty close) |
| New dependencies | none | see below |

What the PTY route takes (estimate, not measured: about 3000-4000 lines of Rust plus tests, its own spec and package
family): a crate `mlc-ui-term`: (1) spawn: `$SHELL -l -i` on a pty with its own session and controlling terminal,
sub-zero tag and process group kept, `TIOCSWINSZ` on every pane resize (coalesced: the widgets here are resizable, so a
divider drag would otherwise send a resize per frame); (2) emulation: `alacritty_terminal` 0.26.0 (Apache-2.0, rust
1.85+, crates.io API on 2026-12-18; depends on `vte` 0.15, `rustix-openpty`, `polling`, `signal-hook`, `regex-automata`,
`parking_lot`, `libc`, `base64`, `bitflags`, `home`, `log`, `piper`, `unicode-width`, plus `miow` and `windows-sys` for
Windows; **none of `vte`, `alacritty_terminal`, `portable-pty` is in `Cargo.lock` today**, so `Cargo.toml` and
`Cargo.lock` change). `portable-pty` 0.9.0 (MIT, last released 2025-02-11) only spawns, it has no emulator; `vte`
alone is a parser, the grid would be ours; a direct `libc::openpty` is possible (`libc` is already a dependency) but
the emulator is the real cost either way; (3) a GPUI element that paints a cell grid: batched text runs per style,
background rectangles, cursor, selection, wide characters, an ANSI palette in `Theme` (16 + 256 + truecolour); (4) key
encoding (modifiers, application cursor, bracketed paste), mouse reporting, scrollback and copy, IME; (5) filtering
hostile escape sequences (OSC 52 clipboard, OSC 8 links, title changes); (6) a line-based accessibility mirror
(a cell grid is invisible to screen readers).

**Recommendation: keep the line model for this build.** The goal of this phase is the layout (terminal as a resizable,
multiple, saved widget). The line model is correct, safe and tested; a PTY is a separate product-sized feature and
would delay everything else. Cheap, line-model-compatible upgrades that can follow without a new dependency (not in
this phase): ANSI colours as styled spans (parse SGR in `session::clean`, set `FORCE_COLOR=1`/`CLICOLOR_FORCE=1`),
forwarding typed lines to a running command's stdin (instead of `/dev/null`) for prompts such as `[y/N]`, wrapping.
The owner should hear plainly that vim, ssh and sudo will not work in this terminal yet (§6, decision 2).

### 3.2 Resizing

#### 3.2.1 Hit area, cursor, gutter

Visible gutter between panes: 4 px (was 5). The hit area is an absolutely positioned child of the divider, **12 px wide
(across the divider), centred**, full length, that occludes the neighbours' content (`.occlude()`), with the col/row
resize cursor and `on_drag`. Layout maths (`DIVIDER` in `sizing.rs`, the `minimum()` sums) keep using the 4 px gutter;
the extra 4 px per side only catches the mouse. Test (D2, `dock_resize.rs` style): `simulate_mouse_down` at the
divider's centre ± 5 px starts a drag; at ± 7 px does not.

#### 3.2.2 Keyboard and double-click

* Every divider is focusable (`tab_stop`), `Role::Splitter` (accesskit 0.25.2 has it) with `aria_orientation` and
  `aria_value` = the first child's size in percent, a visible focus ring. With the divider focused: arrows move it
  16 px (Shift: 64 px), Home/End move it to the smallest/largest position the minima allow, Escape returns focus to
  the pane before it. Each key press is one `LayoutChanged` (debounced by the app's 800 ms save).
* Active-pane actions (new, `lib.rs`): `GrowPaneLeft/Right/Up/Down` (`cmd-alt-shift-arrows`): the divider on that side
  of the active pane moves 32 px outwards (the pane grows toward `d`); no divider there: no-op. Shrinking is the
  opposite arrow on the neighbour or the divider keys. Implemented with `Layout::resize_by` (exists) after converting
  pixels to a fraction by the split's extent.
* **Double-click a divider = `Layout::equalize`**: every child of that split gets its minimum plus an equal share of
  the slack (so the sidebar stays narrow when equalized with the chat); never below a minimum; if the extent is below
  the sum of minima nothing changes. `EqualizePanes` (`cmd-alt-0`) equalizes every split of the tree. Both are pure
  functions with pixel inputs (§5.2).

#### 3.2.3 Smaller minimum sizes

New minima include the 28 px pane header (§3.4); "was" includes the 50 px strip. They shrink the **content** area less
than the numbers suggest: chat 352x320 left 352x270 of body, the new 300x220 leaves 300x192. Each number is a
**proposal that its owner must confirm** by looking at the widget at that size in a headless render (the gate of
package MS1, §5): if it overflows or a control is unusable the owner raises the number to the smallest value that
works and says so in the report. Floor `min_pane_size`: 120 -> 96.

| Kind | Was | New | Reason (to confirm at that size) |
|---|---|---|---|
| `sidebar` | 248x300 | **56x160 rail, 200x160 full** | rows are one line with ellipsis; below 140 px wide it renders as an icon rail (§3.4.3) |
| `chat` | 352x320 | 300x220 | the composer already compacts below 530x410 (`chat.rs:57-59`); one composer row is ~48 px, transcript keeps 100+ px |
| `forum` | 340x264 | 280x200 | post cards are 1 column, pager at the bottom |
| `agents` | 360x300 | 280x200 | list + inspector; the inspector scrolls |
| `diff` | 336x248 | 280x180 | commit list scrolls |
| `symbols` | 280x212 | 240x160 | one result column |
| `files` | 260x260 | 220x180 | tree |
| `orchestration` | 340x320 | 300x240 | form widget, scrolls |
| `approvals` / `outbox` | 302x276 | 260x200 | cards stack |
| `processes` / `daemons` | 320x280 / 300x240 | 280x200 / 260x180 | the table already drops columns when narrow |
| `terminal` | drawer 132 high | 220x96 | header 28 + two rows 40 + input 28 |
| `palette` (docked) | 200x160 | 240x160 | search field + list |
| `kdl:*` | 200x160 | 160x120 | generic; authors can declare more |
| `simulator` | (`simulator.md`) | declared there | device frame scales to fit (§3.7) |
| unknown / default | 200x160 | 160x120 | `sizing.rs:20` |

Zoom keeps its growth rule (`+6` px width, `+8` px height per text step above 15). The window minimum stays 1050x630.

#### 3.2.4 Remember sizes

Fractions are saved with the layout today and keep being saved: this already covers every divider and, now that the
terminal is a pane, its height too. Not in this phase (§6, decision 5): per-pane **pixel pins** (so a window resize
does not distort the sidebar's width); the design for it is a `px` array per split node in `LayoutSnapshot` v2,
`flex_basis(px)` for pinned children in `render_node`.

### 3.3 Direction arrows

#### 3.3.1 What an arrow means

Each pane header has four arrows. An arrow **pulls the pane's active widget one step in that direction** in the
layout; the widget keeps its size where it makes sense. It is always a pure operation on the layout tree, and the same
operation is reachable from the keyboard (`MoveTab*` = `cmd-ctrl-alt-arrows`, rebinding of the existing actions;
`JoinTab*` with `-shift`). Disabled arrows are drawn dimmed (stable positions) and do nothing.

Notation: `P` is the pane, `d` the direction, `a(Q)` the axis of split `Q`. Because `normalize()` alternates axes, a
pane's parent split is either along `d` or across it.

**Situation A: the widget is alone in its pane (the pane has one tab).** Find the nearest ancestor split `R` with
`a(R) == d.axis` in which the branch `c` that contains `P` has a sibling `s` on the `d` side.

* A1 `c == P` (P is a direct child of `R`): **swap `P` and `s`**, children and sizes both (each keeps its own size;
  `s` may be a whole group of panes and moves as one). Applying the opposite arrow undoes it exactly.
* A2 `c != P` (P is nested in a group `c` that is stacked across `d`): **hop out**: remove `P` from its group (the group
  collapses if it falls below two children) and insert `P` into `R` right after (before, for Left/Up) `c`, taking
  **half of `c`'s size**. A second press is then A1.
* A3 no such `R` exists (P is at the window edge in direction `d`): **dock to the edge**: if `P` is not already a
  full-length strip on that edge, wrap the tree so `P` becomes a root-level child spanning the whole edge, size 30 % (or
  its `preferred` size clamped to the minima); if `P` already is that strip the arrow is **disabled**. "Full-length
  strip on edge `d`" = `P` is the root, or a direct child of the root split whose axis is `d.axis`, at the `d` end.

**Situation B: the widget is one of several tabs.** The arrow takes the **active tab out of the group**: it becomes a
new pane on side `d` of `P` (`Layout::split_out` = today's `move_item_to_split` with `from == target`). If that would
break a minimum size the arrow is disabled. After a split-out the widget is alone and situation A applies to the next press.

**Situation C: next to a pane that can take it.** With **Shift held** (or the header menu, or `JoinTab*` keys) the arrow
**joins**: the active tab moves into the neighbouring pane in direction `d` as a tab (`Layout::join`; the source pane
closes if it is left empty). Enabled only when `neighbor(P, d)` exists and the merged pane's minimum (every tab counts,
`sizing::minimum`) still fits. This is what the old single-tab `MoveTab*` did; plain arrows no longer merge, because the
owner wants more widgets visible, not fewer.

Worked example, `H(Sidebar, V(Chat, Terminal), Agents)`: Terminal `Right` = A2: `H(Sidebar, Chat, Terminal, Agents)`;
Terminal `Down` (from the original) = A3: `V(H(Sidebar, Chat, Agents), Terminal)`; Terminal `Up` = A1: Terminal above Chat;
Sidebar `Left` = disabled (already a full-length strip on that edge); Sidebar `Right` = A1: swaps with Chat's column.

#### 3.3.2 Pure functions (crates/mlc-ui-workspace/src/layout.rs and layout/*.rs, package L1)

```rust
pub type Size = (f32, f32);                        // (width, height) in px
#[derive(Clone, Copy, Debug, PartialEq)] pub struct Rect { pub x: f32, pub y: f32, pub w: f32, pub h: f32 }

#[derive(Clone, Debug, PartialEq)]
pub enum Pull {
    Swap { split: SplitId, a: usize, b: usize },             // children indexes inside `split`
    Hop { pane: PaneId, into: SplitId, at: usize },          // new child index in `into`
    DockEdge { pane: PaneId, edge: Direction },
}

impl<T> Layout<T> {
    pub fn map_items<U>(&self, f: impl FnMut(&T) -> U) -> Layout<U>;           // same shape, same ids
    pub fn into_items(self) -> Vec<T>;                                          // depth first; for Tile
    pub fn parent_axis(&self, pane: PaneId) -> Option<Axis>;                    // None: root pane
    pub fn spans_edge(&self, pane: PaneId, edge: Direction) -> bool;
    pub fn pull_plan(&self, pane: PaneId, d: Direction) -> Option<Pull>;        // pure; None = arrow disabled
    pub fn pull(&mut self, pane: PaneId, d: Direction) -> Option<Pull>;         // applies pull_plan; pane stays active
    pub fn split_out(&mut self, pane: PaneId, index: usize, d: Direction) -> Option<PaneId>;
    pub fn join(&mut self, pane: PaneId, index: usize, d: Direction) -> Option<PaneId>;  // new home of the item
    pub fn split_sized(&mut self, pane: PaneId, d: Direction, item: T, fraction: f32) -> Option<PaneId>;
    pub fn rects(&self, area: Rect, divider: f32) -> Vec<(PaneId, Rect)>;       // depth-first, dividers excluded
    pub fn best_split(&self, area: Rect, divider: f32, min_of: &dyn Fn(&T) -> Size, new_min: Size)
        -> Option<(PaneId, Direction)>;                                         // §3.3.5
    pub fn equalize(&mut self, split: SplitId, minima: &[f32], extent: f32) -> bool;   // equal slack, §3.2.2
    pub fn equalize_all(&mut self, area: Rect, divider: f32, min_of: &dyn Fn(&T) -> Size) -> usize; // splits changed
}
```

Rules every function keeps (the existing module invariants, `layout.rs:1-14`, plus): the multiset of items is
preserved (nothing lost, nothing duplicated); sizes stay positive and sum to 1 per split; the pulled pane stays the
active one; ids of untouched panes and splits are stable; a `None` from `pull_plan` means `pull` changes nothing (the
snapshot before and after are equal). `Dock` wraps them with the pixel check (§3.3.4).

#### 3.3.3 How the arrows look

In the 28 px header, right side, after the widget's toolbar: a **single 20x20 "move" grip** that is always visible at
40 % opacity; on hover of the header or focus inside the pane it expands to the four arrows (glyphs `CHEVRON_LEFT`,
`CARET_UP`, `CARET_DOWN`/`CHEVRON_DOWN`, `CHEVRON_RIGHT` already in `mlc-ui-theme/src/icons.rs`; no new glyphs), 20 px
targets, 14 px glyphs, tooltips "Move left · ⌘⌃⌥←" built from the live bindings (the dock's `ShortcutLabels` mechanism),
Shift swaps the tooltips and behaviour to "Join". Panes narrower than 260 px show only the grip, whose click opens a
tiny 3x3 pad popover with the same four arrows. Arrows are not shown while a tab drag is active
(`cx.has_active_drag()`). Roles: `Button`, `aria_label` "Move <widget> left"; `aria_keyshortcuts` set.

#### 3.3.4 Interaction with drag and drop

Drag and drop stays as it is (`WidgetDrag::Tab`/`View`, drop zones, `drop_drag`). Additions: (1) a drop on the **outer
24 px of the dock** (window edge zones, shown only during a drag) = situation A3 as a strip: `DropZone::WindowEdge(Direction)`;
(2) the same fit check as the arrows: `Dock::can_pull` / `Dock::pull_active` simulate on `Layout::map_items(|t| widget
minimum)`, compute `sizing::minimum` of the result and compare with the dock viewport (`fits_beside` is the template,
`dock.rs:794`); an arrow whose result would not fit is dimmed and says so in its tooltip ("No room to move down"); it is
built after the dock is laid out (`container_query`), so a resize shows it in the same frame. (3) Arrow clicks and drops go through the same `commit()` so focus, dormant tabs, `LayoutChanged` and
`keep_alive` behave identically.

#### 3.3.5 Placement of new widgets and "tile everything"

* `Layout::best_split` picks where a new widget of minimum `new_min` goes: among panes whose `rects()` can be split
  along their **longer side** so both halves keep their minima (the new one gets `preferred` or half), choose the one
  with the largest area; ties go to the chat's pane; the new pane is placed right/below. `None` = nothing fits, the
  caller opens a tab in the active pane. `Dock::open_smart(kind, state, prefer: Option<(PaneId, Direction, f32)>)` tries
  `prefer` first (the terminal: chat pane, Down, 0.3), then `best_split`, then a tab.
* **Tile everything** (`TileWidgets`, `cmd-alt-t`, status-bar button, Layout settings page): crates/mlc-ui-workspace/src/tile.rs

```rust
pub struct TileItem<T> { pub item: T, pub min: Size, pub weight: f32 }   // weight: chat 2.0, others 1.0 or KindTraits::weight
pub struct Tiled<T> { pub tree: TreeSnapshot<T>, pub overflow: usize }   // overflow = items placed as tabs in the last pane
pub fn tile<T>(items: Vec<TileItem<T>>, area: Size, divider: f32) -> Option<Tiled<T>>;   // None: no items
pub fn row_shapes(n: usize) -> Vec<Vec<usize>>;                                           // row lengths summing to n
```

  Algorithm (deterministic, no randomness): 1. order = depth-first order of the current layout, the sidebar first.
  2. For `rows` in `1..=n` and each way to split `n` into that many rows whose lengths differ by at most one (longer rows
  first): a shape is **feasible** when every row's sum of minimum widths + dividers <= `area.0` and the sum over rows of
  the row's largest minimum height + dividers <= `area.1`. 3. Score each feasible shape by the sum over cells of
  `(cell_w/cell_h - ideal_aspect)^2`, where the cell sizes come from step 4 and `ideal_aspect` is the item's `preferred`
  aspect (default 1.4); the lowest score wins, ties go to fewer rows. 4. Sizes: within a row, widths are
  proportional to `weight` clamped to the minima by water-filling (the same loop as `sizing::resize`); row heights are
  proportional to the largest `weight` in the row, clamped likewise. 5. If **no** shape is feasible, fill the largest
  feasible `k < n` cells and put the remaining `n - k` items as tabs into the last cell (`overflow = n - k`); an item is
  never dropped. 6. The tree is `V(rows)` of `H(cells)`; single-cell rows and one-row trees collapse through
  `normalize`. The dock applies it as `into_items()` -> `tile()` -> `Layout::from_snapshot` so live `Tab`s are **moved,
  not rebuilt** (a terminal with a running command survives); every hidden tab becomes live (that is what tiling means).

### 3.4 Density, minimalism

#### 3.4.1 Slim header

*Status (2026-12-21): the 28 px header below was not built. The header is still 50 px (`TAB_BAR_HEIGHT`); what changed
is its content and how it collapses, described in §3.4.1.1 (as built). The plan that follows is kept as the intent for
the density work.*

28 px (`Metrics::pane_header_height() = text_base + 14`, grows with zoom). Contents, left to right: glyph (16 px),
title (truncates; this is the **only** place the widget's title is shown), the widget's `toolbar` view, flexible space,
arrows grip, `⋯` (the existing tab menu, `DockEvent::TabMenu`), `×` (close). A pane with one tab shows no chip; several
tabs show chips 22 px high (was 36).

Tab mode is a pure function `tab_mode(widths: &[f32], icon_only_width: f32, available: f32) -> TabMode` in
`dock/header.rs` with tests: **Full** (every tab shows glyph + title) when it fits; **IconOnly** (the active tab keeps its
title, the others are 28 px glyph chips with the title in a tooltip) when the titles do not fit but the chips do;
**Switcher** (today's "Switch view" popup, `launcher.rs:246`) when even the chips do not fit. Today anything over two tabs
or two long titles uses the switcher regardless of width (`dock.rs:984-991`).

#### 3.4.1.1 The customizable header (as built, 2026-12-21)

The owner: the header has "a lot of useless buttons, and they are good buttons"; a double-click fullscreening the widget
surprised them and they want "a specific button to full screen that thing"; people should be able to remove buttons and
have "a GUI that is a little bit more customizable". One global configuration serves the header of every widget (a
per-widget-kind override is a follow-up, nothing in the model prevents it).

**Row.** `dock/header.rs`. One row of 50 px: `[grip] [tab strip or title + empty part] [buttons in the person's order]`.
The empty part (`dock-header:<pane>`) is part of the drag handle of the pane as before; the whole header is the handle.
The row is laid out by a small custom element (`HeaderRow`): in `prepaint`, when its final width is known, it measures
every control at its natural width (the widget's toolbar is whatever size the widget made it), decides what fits
(`plan`, a pure function with unit tests) and places those; the title gets the rest. No frame is drawn with a stale
decision and no measurement of the previous frame is involved.

| Button (`HeaderButton`, saved id) | What | Shown when | Dropped when narrow |
|---|---|---|---|
| `drag_grip` | six dots, left edge; fixed place, not reorderable | always | 3rd |
| `move_left`, `move_up`, `move_down`, `move_right` | the four arrows of §3.3 (24 px; dimmed when nothing can move) | no drag is out, pane >= 300 px | 1st, together |
| `widget_tools` | the widget's own `toolbar` view | the active widget has one | 2nd |
| `open_view` | the caret that opens the launcher | a real tab strip (two or more views not collapsed into the switcher; also in the tabbed placement style with any number) | 4th |
| `fullscreen` | enter / exit fullscreen of this pane | the pane has a view, or is fullscreen | 5th |
| `close` | closes the active view (the header's close button of a single view or a collapsed group; the close button inside the active chip of a strip) | the view can be closed | never, but for the way back from fullscreen (below) |

**Collapse order** (first to go first): the four arrows together, the widget tools, the grip, the caret, fullscreen.
The title or tab strip keeps 96 px (`TITLE_MIN`) while anything but fullscreen and close can still be given up, then 56 px
(`TITLE_FLOOR`) before fullscreen goes; the close button does not go for width. A single view's header at 120 px, the
narrowest the dock allows, shows the title and close; fullscreen joins at 130 px (a strip has no header close button, so it
keeps fullscreen down to 120). Row padding is 4 px left and 6 px right.
**One exception:** while a pane fills the dock its exit button always shows. Below 130 px there is no room for both, so the
close button goes instead (`plan_maximized`); it is back when the pane is wider or no longer fullscreen.
Hiding Close in the preferences never removes the way to close a widget: the tab menu ("Close view"), middle click on a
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

**Double-click.** A double-click on the empty part of a header no longer fills the dock. The old behaviour is an option,
"Double-click the header to toggle fullscreen", off by default.

**Preferences** (`dock/header_prefs.rs`, pure, serde-friendly):

```rust
pub struct PaneHeaderPrefs { pub buttons: Vec<(HeaderButton, bool)>, pub double_click_fullscreen: bool }
```

Saved as JSON under the setting **`ui.pane_header`**:
`{"buttons":[{"id":"drag_grip","visible":true},{"id":"move_left","visible":true},{"id":"move_up","visible":true},
{"id":"move_down","visible":true},{"id":"move_right","visible":true},{"id":"widget_tools","visible":true},
{"id":"open_view","visible":true},{"id":"fullscreen","visible":true},{"id":"close","visible":true}],
"double_click_fullscreen":false}` (this is also the default: every button as it was before, plus fullscreen). The list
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

**Editing.** Three entry points, one value, live: (1) a secondary click on a header (not on a tab chip) asks for the
view's tab menu (`DockEvent::TabMenu`, as a click on a chip does; an empty pane opens the editor directly), and the tab
menu has "Customize header…" (Shift+F10 or the Menu key on the focused tab opens the same menu under the header); (2) the dock's editor (`dock/header_editor.rs`), a popover under that header: one row per
button with a switch and move up / move down (the grip has no move buttons), the double-click switch, "Reset to default",
Done, a preview strip, Escape, "close view" or "close pane" (which then close only this) or a click outside closes it and focus
returns where it was; (3) Settings > Layout >
"Widget header" (the same rows, with a sentence per button, the preview, the switch and the reset). The preview is
`mlc_ui_workspace::header_preview`, shared by both. Every edit applies to all headers at once. All controls are labelled,
operable by keyboard, and have a focus ring.

The launcher, the view switcher and the header editor are modal over the window they dim: the wheel and the pointer do not
reach it, and the press that closes a popup does nothing else.

The glyphs are in `mlc-ui-theme` (`CORNERS_OUT`, `CORNERS_IN`, `WRENCH`, `DOTS_SIX_VERTICAL`). The tab strip and the
editor's rows are arbitrated scrollers from `mlc-ui-scroll` (docs/specs/scroll.md); a vertical wheel pans a strip that does
not fit.

**Not done / follow-ups.** Per-widget-kind overrides.

#### 3.4.2 Chrome numbers

| | Now | New | Files |
|---|---|---|---|
| Pane header | 50 | 28 | `dock.rs`/`dock/header.rs` |
| Gutter | 5 | 4 (hit area 12) | `sizing.rs`, `dock/divider.rs` |
| Card radius | 18 | 12 | `dock/render.rs` (uses `radius_lg`; the theme value changes in A2 to 12) |
| Panel inset | 16 / 4 / 16, gap 12 | 12 / 2 / 12, gap 10 | `mlc-ui-kit/src/panel.rs` |
| Titlebar | 52 (`text_base + 38`) | 42 (`text_base + 28`; the theme test `caption >= control + 10` keeps this the floor) | `mlc-ui-theme/src/lib.rs:305` |
| Status bar | 37 (`control_height + 5`) | 26 (`text_xs + 14`) | `mlc-ui-theme` new `Metrics::status_bar_height()`; `mlc-ui-system/src/overlay.rs:32` delegates |

#### 3.4.3 Sidebar icon rail

`KindTraits::rail: Option<f32>` (sidebar: `Some(56.)`). The dock lets such a pane be as narrow as the rail width (its
minimum becomes `rail` instead of `min_size.0`), snaps a divider release below 120 px to the rail width, and adds a
header button / `ToggleRail` action that toggles between the rail and the width it had (remembered in memory, not
saved). The **widget** decides how to draw: `SidebarWidget` renders the rail (project initials/dots with attention
badges, "+" and search icons, tooltips) when its width is below 140 px: the tree is built in a
container query (`mlc_ui_kit::layout::responsive` in `SidebarWidget::render`), so the rail can be decided from the width in
the same frame and no new state is saved.

#### 3.4.4 Minimalism list: chrome to remove or merge

| Change | File |
|---|---|
| The 50 px strip becomes the 28 px header; no "Projects ▾"-style caret heading for single widgets (the title is plain) | `dock/header.rs` |
| The titlebar's second crumb (the open room's name) repeats the pane header's title (`titlebar.rs:~143-152` vs `Widget::title` of chat, `chat.rs:1080`): drop it, keep the project crumb | `app/titlebar.rs` |
| Telemetry (memory, disk, process tree, clock) always visible at the right of the status bar becomes one chip "System" that opens a small popover; the chip shows only a problem (low disk) | `app/status.rs` |
| Status-bar "Terminal" toggle becomes an open/focus chip (§3.1.4); add "Tile" and "+" chips | `app/status.rs` |
| The drawer's own header, resize handle and "hide" button | removed with the drawer (`app/terminal.rs`) |
| Settings "Layout" page copy ("Drag tabs between panes…") and buttons: Tile everything, Equalize, Reset layout | `app/settings.rs` (`layout_view` only) |
| `pane_bounds` in `chrome.rs:57` duplicates the geometry that `Layout::rects` now provides: replace | `app/chrome.rs` |

Not touched (a read-only judgement): the sidebar, forum and agents internals; their owners may slim them later.

### 3.5 Resizing of the window itself and zoom

Unchanged. `Minimum::of` still grows with text size. `window_min_size` stays 1050x630 (§6 decision 6 asks whether
to lower it).

### 3.6 Persistence and migration of saved layouts

* **Format.** `LayoutSnapshot` (`lib.rs:166`) is unchanged for everything in this document: terminals are ordinary
  `WidgetSnapshot {kind: "terminal", state}`; tile/pull produce ordinary trees; sizes remain fractions. So
  `VERSION` stays 1 and an older build can still read what this build writes (it drops `terminal` tabs).
  If a later phase adds pixel pins it bumps to 2 and `parse_saved_layout` keeps refusing newer versions.
* **Tests that protect it** (A1, `crates/mlc-ui-app/src/layout.rs` tests, same style as the existing ones):
  the saved default layout of this build restores to the same kinds and sizes; a version-1 layout with a `terminal` tab
  and `null` state restores one terminal; a terminal state with wrong types, a 10 000-entry history, a 1 MB draft, a
  relative `cwd` in process mode loads repaired and bounded, without panic; unknown kinds are still dropped and the
  rest survives; a layout from a newer version is still rejected; the doubled-size JSON (`sessions` with 50 entries)
  loads at most 6.
* **Limit.** `parse_saved_layout` gets a size guard (a layout JSON over 1 MiB is ignored with a warning), because
  widget states (terminal history, chat drafts) now make it a real document.
* **Reset Layout** applies `default_layout()` through `Dock::restore` (all old widgets are dropped).

### 3.7 What the Simulator widget needs from the dock (`simulator.md` owns the rest)

* A normal kind. `simulator.md` §5.1 declares `KindTraits { min_size: (300, 460), not frameless, not a tool }`,
  saved state `{"device", "overlay", "fit"}`, several instances allowed (each shows its own device). It may also set the
  new `preferred` hint (§5.2) so `tile`/`best_split` give a phone a tall narrow cell; it does not need `keep_alive`.
* **No aspect-locked panes.** The layout stores fractions; locking an aspect ratio on a split child is not
  expressible. The widget draws its bezel and screen **scaled to fit and centred** in whatever rectangle it gets
  (letterboxed); `preferred` only steers `tile` and `best_split` toward a tall, narrow cell for phones and a wide one for
  tablets.
* The header (arrows, grip, menu) is the dock's; the device picker is the widget's `toolbar`.
* **Hidden means free** (`simulator.md` §3.4, R11): the simulator relies on the dock **discarding** a widget that is not
  rendered (its `Drop` closes the media socket; the daemon stops the stream 1.5 s later). That is the default and this
  document keeps it: only kinds that set `keep_alive` (the terminal) are exempt. Tiling or `keep_alive`-less tab
  switches therefore never leave a simulator streaming in the background.
* The simulator's toolbar (`Widget::toolbar`, ten icon buttons that fold into a "..." menu when narrow) sits in the
  28 px header's toolbar slot; D1 gives the slot the same flexible width the 50 px strip gave it and keeps the
  widget-controlled folding. Its own frame-rate and CPU targets are in `simulator.md` §5.6; the benchmarks of §4.2 do
  not duplicate them.
* The simulator widget must not block the UI thread (all `simctl`/`idb` work in background tasks) and must obey §4's
  event-burst rule (coalesce frames).

## 4. Responsiveness

### 4.1 Reasons the UI can feel slow, ranked by expected win

"Expected win" is a judgement from reading the code; rule 6 of §5.7 says a fix is merged only with a measurement that
shows the problem first (the gpui-bench rule: reproduce on the baseline, then fix). Items were found by reading the
paths named; none has been profiled.

| # | Cause (hypothesis) | Evidence | Fix | Package |
|---|---|---|---|---|
| 1 | **Every keystroke in the chat composer re-renders the whole chat widget.** `composer_changed` calls `cx.notify()` on `ChatWidget` for any change (`mlc-ui-chat/src/chat/composer.rs:440-446`), and `ChatWidget::render` rebuilds the transcript list element, merges, permissions and the composer (`chat.rs:977-1067`). GPUI's `list` calls `render_item` for each visible row while it lays the items out (`gpui/crates/gpui/src/elements/list.rs:1067-1190`; it keeps measured heights, not built rows), so each key rebuilds the visible transcript. | code | Notify the chat only when the assist state really changed (suggestion list open/close/selection); put the composer area in its own cached entity so the transcript view is reused (`AnyView::cached`) while typing; the `TextArea` is its own entity (`TextArea::multi_line`, `chat.rs:161`): C1 verifies it repaints itself without the parent. | C1 |
| 2 | **A divider drag re-renders everything on every pointer move.** Each move calls `layout.drag_divider` then `cx.notify()` (`dock.rs:919-940`): `Dock::render` rebuilds the whole tree, including per-pane tab strips, and the cached widget views of the panes whose bounds changed are re-rendered because GPUI's view cache key includes the bounds (`gpui/crates/gpui/src/window/replay.rs:84-105`, `ViewCacheKey { bounds, … }`). In addition every observer of the dock runs: `TitleBar` (`titlebar.rs:74` → `compute`, which calls `save_state` of the active tool widget) and `Usage` (`status.rs:348` → `compute`, iterates the agents). | code | While `Dock::is_resizing()`, observers skip (they re-read once at drag end); apply at most one divider update per frame; avoid per-render allocations in the dock (item 6). If the chat is still over budget during a drag after that, give widgets a `Widget::resizing(bool)` hint so they may reuse measured line layouts. | D2, D5, A2 |
| 3 | **The model picker builds all rows every render and clones the catalog.** `picker_view` loops over `filtered(...)` for every model (`chat/composer/picker.rs:462-464`, a `column` with a row, two controls, tooltips and icons per model: 600 models = thousands of elements per frame); `filter_models` clones every matching `ModelInfo` and `matches_query` builds and lowercases a `String` per model per render (`:53-81`); typing in the search re-renders the whole chat (item 1). | code | `uniform_list` (rows are fixed height, `control_height + 2`), a cached `Vec<usize>` of matches keyed by `(query, group, models revision)`, a precomputed lowercase haystack per model, no clones. | C2 |
| 4 | **Per streamed delta, the transcript is rebuilt from scratch.** `sync` runs `reindex_finished_parts`, `model::build_rows` (two hash maps, one `Row` per part) and `extract_trajectory` over **all loaded messages** and then compares full row and trajectory vectors (`chat.rs:372-409`, `model.rs:200`, `:315`): O(messages) per batch of events, in a room with 2000 messages thousands of rows allocated per frame while streaming. | code | A store-side `History::dirty_from` (index of the first message touched since the last read) and an incremental `build_rows_from(start)`; a property test that the incremental result equals the full rebuild for random message streams. | C1 |
| 5 | **Terminal output flood.** `render` recomputes `widest_row()` (`chars().count()` over up to 5000 rows) whenever the session revision changes (`terminal.rs:829`, `session.rs:64`), i.e. once per drained chunk; each chunk also notifies. With several terminal widgets visible this multiplies. | code | Track the widest row incrementally in `Session::push_line` (recompute only when the widest row is evicted); coalesce notifications to one per frame; only the visible widgets render. | T1 |
| 6 | **`Dock::render` per-notify overhead.** `cx.theme().clone()` (`dock.rs:1463`), `ShortcutLabels::new` = two keymap lookups plus string building on every render (`:1464`, `:~250`), `self.minimum(child)` re-walks each subtree for every split child (`:910`), tab titles and `chars().count()` per tab (`:984-991`). Small per render but it multiplies with items 2 and with the new header. | code | Borrow the theme, refresh the labels on keymap change only, compute minima once per layout revision, cache tab titles per render pass. | D5 |
| 7 | **The 2-second layout poll** serializes every tab and deep-compares JSON (`app.rs:113`, `:430`, §2.7): a periodic hitch that grows with saved widget state (terminal history, chat drafts). | code | `Widget::state_revision`; the dock caches each tab's JSON per revision; the poll compares revisions first. | W0, D5, A1 |
| 8 | **Store observers that recompute without a gate.** `StatusSnapshot::of` allocates (a `Vec` of pending permissions, two passes over the agents, `compat_banner`, `Chip::of`) on **every** store notify (`status.rs:71-86`, `app.rs:256-262`), i.e. every streamed batch; `Terminal::sync` scans the commit list on every notify (`terminal.rs:177-215`, `:132`); the titlebar and `Usage` recompute on every **dock** notify. Nav widgets already gate on `meta_revision` (`mlc-ui-nav/src/lib.rs:70-85`). | code | Gate on `meta_revision` and the sub-zero revision like nav does; compare cheap revisions before building the snapshot. | A2, T1 |
| 9 | `Theme` is cloned per render in the dock, sidebar, terminal and titlebar (`dock.rs:1463`, `sidebar.rs:1345`, `titlebar.rs:~165`). | code | Borrow `cx.theme()` where the borrow allows, or make `Theme` an `Arc` global. | D5, A2 |

**Checked and found fine** (so nobody re-does it): the store applies source events in batches of up to 1024 and notifies
once per batch (`mlc-ui-state/src/store.rs:173-183`, `:262-285`); the sidebar is virtualized with a cached flattened
tree (`sidebar.rs:492-504`, `:1371`); the root view is cached and re-renders only for status changes (test
`root_rerenders_only_for_status_changes`, `app.rs:740`); the telemetry sampler is its own entity (DECISIONS 164); the
chat's markdown is parsed once per text version (`chat.rs:457-466`); `Select` and the palette use `uniform_list`. No
synchronous lock or file-system call per frame was found on the UI thread (`rg` for `lock()`, `block_on`, `std::fs` in
`mlc-ui-{state,chat,nav,app}`): the remaining `std::fs` calls run on a user action (`composer.rs:1003`, the terminal
probes). The forum widget pages its cards (`forum.rs:~590`), not measured.

**Not examined** (say so in the report if a benchmark points there): text shaping and wrapping cost (beyond item 2's
re-wrap on width change), the markdown element's per-frame layout, image decoding, the `TextArea`/`TextInput` internals,
the KDL widgets' per-frame cost, GPU time.

### 4.2 Measurement protocol (for the build phase)

**What** (each has a fixed workload, a fixed machine state and a target; fps budget 120 = 8.33 ms, 60 = 16.67 ms):

| # | Scenario | Workload (fixture from M0/B0) | Metrics | Target (p95 unless stated) |
|---|---|---|---|---|
| M1 | **Typing in the composer** | chat open on the 2000-message room, 120 keystrokes of one character | input dispatch to presented frame: dirty-to-draw, foreground time per key, allocations per key | <= 4 ms dirty-to-draw p95, <= 8.3 ms p99, zero transcript rows rebuilt per key |
| M2 | **Divider drag** | default 3-pane layout, chat with 500 messages, a divider moved 400 px over 120 steps | frame time (draw interval), invalidations per frame, overruns of the 8.33 ms budget | p95 <= 8.3 ms, p99 <= 16.7 ms, overruns <= 5 % |
| M3 | **Open a room with 2000 messages** | select the big room from another room, mixed text/code/tool rows | wall time from `select_room` to the frame that paints the last row, longest single foreground poll | <= 100 ms; no foreground poll over 16.7 ms |
| M4 | **Model picker, 600 rows** | open the picker, scroll top to bottom in 60 steps, then type a 3-letter query | first frame after open, scroll frame time, per-key time | open <= 16 ms; scroll p95 <= 8.3 ms; typing p95 <= 8.3 ms; built elements <= visible + overscan |
| M5 | **Daemon event burst** | 5000 `Event::MessageDelta` over 1 s across 3 rooms (one visible) via `MockSource::emit` | longest foreground poll, overruns, final state equals the sum of the deltas | no poll over 16.7 ms; overruns <= 5 %; no event lost or reordered |
| M6 | **Terminal flood** (after T1) | feed 20 MB of lines into a session through the production `Session::stream` seam while a second widget is dragged | frame time, memory (rows <= 5000), scan cost per frame | p95 <= 8.3 ms; row count bounded |
| M7 | **Idle** | app on the showcase seed, nothing happening, 30 s | frames drawn, notifications per entity | 0 frames after the first second (a test like `root_rerenders_only_for_status_changes` extended to the dock) |

**How.** A new package `crates/mlc-ui-bench` (B0; it must be a **separate package** so its feature graph can exclude
`test-support`, as the gpui-bench skill requires: `gpui/.claude/skills/gpui-bench/SKILL.md`): a `[[bench]] harness =
false` target per scenario using `#[gpui::bench]` / `BenchAppContext` (`gpui/crates/gpui/src/app/bench_context.rs`) with
`gpui_platform` feature `bench-support` (exists: `gpui/crates/gpui_platform/Cargo.toml:28`). Production constructors
(`ChatWidget::new`, `Dock::from_snapshot`, `AppStore::init`), the real `bench_renderer` path (draw + present through
the headless Metal renderer), **no `TestAppContext`**. A script `script/bench-ui.sh` runs `cargo tree -p mlc-ui-bench -e
normal,build,dev,features` and fails when the output contains `feature "test-support"`, refuses to start when the machine
is busy (below), runs smoke then quick then measured modes, one bench process at a time, each under `timeout 300`.
Fixtures: `MockSeed::Stress` (M0, `mlc-ui-state/src/mock/stress.rs`): one project with a 2000-message room (text with
code fences, reasoning, tool calls, permissions), 600 models over 20 providers with realistic capabilities, 300
projects, plus `MockSource::emit` for events (`mlc-ui-state/src/mock.rs:241`). Seams that benches need (opening the
picker, feeding terminal output, moving a divider by pixels) are public methods or `bench-support` features of the
crate under test, never `test-support`.

Where the Metal headless renderer cannot run on this machine (CLAUDE.md: the Metal Toolchain is not installed and
`gpui_platform` uses `runtime_shaders`; **whether `bench-support` works with runtime shaders is unverified**), B0's first
task is to prove one benchmark runs and, if not, to fall back to a CPU-side frame loop with `HeadlessAppContext`
(`gpui/crates/gpui/src/app/headless_app_context.rs`, example `gpui/crates/gpui_visual_tests/src/render.rs`): build
layout, prepaint and paint scenes per iteration and time them with `Instant`, saying in the report that GPU time is
excluded.

**Machine state required.** An idle machine: `pgrep -x cargo rustc rust-analyzer mlcd` empty, `uptime` 1-minute load
< 1.0 at start, on AC power, Low Power Mode off, no other benchmark, no Spotlight reindex (`mdworker` quiet), >= 10 GB
free disk for the benchmark's own `CARGO_TARGET_DIR`, thermal state nominal. The script records `sw_vers`, the chip,
`pmset -g` power mode and the load at start in the report. Never run measured benchmarks concurrently; a result taken on
a busy machine is discarded, not reported.

**Report.** B1 writes `docs/perf/widgets.md` (new): per scenario a table row `scenario | workload size | before
p50/p95/p99 | after p50/p95/p99 | change % | target met`, both from the **same benchmark code** run on the baseline
commit and the candidate (Criterion `--save-baseline before` / `after`; wall time primary, `foreground-instructions` and
allocations as secondaries via `BENCH_MEASUREMENT`; never instructions alone for a latency claim), the commit hashes, the
machine facts, and for each scenario the `BenchReport` frame-budget overruns. Frame-budget overruns are a synthetic
proxy (no display vsync), say so. No timing is ever written down that was not measured. A fix package's own tests assert
**work bounds** (rows built, notifications counted), not wall-clock times.

## 5. Work packages for the build phase

### 5.1 Rules, frozen files and waves

Frozen for everyone except the integrator: every `Cargo.toml`, `Cargo.lock`, `mlc-protocol`, this document. The only
`Cargo.toml` edits allowed, all done by I0 in wave 0 (so C1, C2 and T1 only write `#[cfg(feature = "bench-support")]`
code): add `crates/mlc-ui-bench` to the root workspace members; add an empty `bench-support = []` feature to
`mlc-ui-chat` and `mlc-ui-app`. B0 owns `crates/mlc-ui-bench/Cargo.toml` (its dependencies: the UI crates with their
`bench-support` features, `gpui_platform` with `bench-support`, never `test-support`). `Cargo.lock` is regenerated by I0. The Simulator spec's Phase 0 (`simulator.md` §7.1) also edits the root `Cargo.toml`
(members `mlc-sim`, `mlc-ui-sim`) and adds a `mod sim;` line and an `init` call in `mlc-ui-app` (`app.rs`, `lib.rs`):
whichever lands second merges the other's lines, and A1 keeps them.

Waves (a package starts when its dependencies are integrated):

* **Wave 0**: W0, I0, M0 (contracts, workspace member, fixtures).
* **Wave 1**: L1, L2, D0 (pure layout, tiling, and the mechanical split of `dock.rs`), B0, B1-baseline (measure the
  unmodified build: baseline numbers must exist before any fix).
* **Wave 2** (all parallel, after W0 and L1; D1-D4 also after D0): D1, D2, D3, D4, D5, T1, A1, A2, N1, MS1, C1, C2.
* **Wave 3**: B1-after, Z1, Z2.

The providers and updates specs edit `app.rs`, `status.rs`, `settings.rs`, `picker.rs`, `composer.rs`, `forms.rs` and
`inspector.rs` in the same tree: **wave 2 starts only after those packages are integrated** (their Z1), otherwise the
packages below that own those files (A1, A2, C1, C2) will conflict.

### 5.2 Contracts (W0 lands them first; every package builds against them)

`crates/mlc-ui-workspace`, additive only:

```rust
// widget.rs
pub struct KindTraits {                       // existing fields stay; new ones default to false/None
    pub keep_alive: bool,                     // not discarded while hidden (terminal, simulator)
    pub multi: bool,                          // the launcher always offers "New <label>"
    pub rail: Option<f32>,                    // pane may collapse to this width (sidebar: 56.)
    pub preferred: Option<(f32, f32)>,        // natural size hint for tile / best_split
    pub weight: Option<f32>,                  // share when tiled (chat 2.0)
}
pub trait Widget: Render {                    // existing methods stay
    fn state_revision(&self, _cx: &App) -> Option<u64> { None }       // Some(n): save_state unchanged while n unchanged
    fn confirm_close(&self, _cx: &App) -> Option<SharedString> { None } // Some(message): ask before closing
}
// lib.rs: new actions (names fixed here, handlers are D4's)
// JoinTabLeft/Right/Up/Down, GrowPaneLeft/Right/Up/Down, EqualizePanes, TileWidgets, ToggleRail, FocusPreviousPane
// bindings (context "Dock"): MoveTab* cmd-ctrl-alt-arrows (kept), JoinTab* cmd-ctrl-alt-shift-arrows,
// GrowPane* cmd-alt-shift-arrows, EqualizePanes cmd-alt-0, TileWidgets cmd-alt-t, ToggleRail cmd-alt-b.
// A unit test enumerates every dock + app binding and fails on a duplicate keystroke in the same context.
```

Stub files W0 creates so later packages own whole files: `layout/{pull,rects,equalize}.rs`, `tile.rs`, with `pub mod`
lines in `lib.rs`/`layout.rs`; stubs compile and return `None`/no-op (Phase-0 stubs; owners replace them, rule 6).

`DockEvent` gains (D5 adds, listed here as the contract): `TabRemoved { tab: TabId, kind: SharedString, state: Value }`
(emitted next to `TabClosed`, with the tab's last saved state) and `CloseRequested { tab: TabId, message: SharedString }`.
`Dock` gains (public, D4/D5): `is_resizing()`, `can_pull(pane, d)`, `pull_active(d, window, cx)`, `join_active(d, …)`,
`grow_pane(pane, d, px, …)`, `equalize_all(…)`, `tile_all(…)`, `open_smart(kind, state, prefer, …)`,
`move_divider(split, handle, px, …)` (the bench seam and keyboard path), `set_rail(pane, bool, …)`.

### 5.3 The table

Every package has one role and owns exactly the files listed (new files in **bold**); nothing else may be edited
(rule 1). Tests live in the owned files or new test files the package creates.

| id | role | owns |
|---|---|---|
| W0 | workspace contracts: traits, actions, bindings, stubs | `crates/mlc-ui-workspace/src/{widget.rs,lib.rs,tab.rs}`, **`layout/{pull,rects,equalize}.rs` (stubs), `tile.rs` (stub)** |
| I0 | integrator, wave 0: workspace member, `bench-support` feature lines | root `Cargo.toml` (members), `crates/mlc-ui-chat/Cargo.toml`, `crates/mlc-ui-app/Cargo.toml`, `Cargo.lock` |
| M0 | stress fixtures: `MockSeed::Stress`, burst helper | `crates/mlc-ui-state/src/mock/stress.rs` (**new**), the enum variant + dispatch lines in `mock.rs` and `mock/seed.rs` |
| L1 | pure layout operations of §3.3.2 | `crates/mlc-ui-workspace/src/layout.rs`, `layout/{pull,rects,equalize}.rs` |
| L2 | pure tiling | `crates/mlc-ui-workspace/src/tile.rs` |
| D0 | mechanical split of `dock.rs` into modules, no behaviour change: `dock.rs` (state, tree API, `commit`), `dock/render.rs`, `dock/header.rs`, `dock/divider.rs`, `dock/drop.rs`, `dock/actions.rs` | `crates/mlc-ui-workspace/src/dock.rs` and the new `dock/{render,header,divider,drop,actions}.rs` (then hands ownership to D1-D5) |
| D1 | slim header, tab modes, arrows UI | `dock/header.rs`, **`dock/arrows.rs`** |
| D2 | dividers: hit area, keyboard, double-click, `move_divider`, no-observers-while-resizing flag, sizing numbers | `dock/divider.rs`, `sizing.rs` |
| D3 | drop zones incl. window-edge zones | `dock/drop.rs` |
| D4 | action handlers (`pull`, `join`, `grow`, `equalize`, `tile`, `rail`, `FocusPreviousPane`), `open_smart`, launcher "New <kind>" row | `dock/actions.rs`, `dock/launcher.rs` |
| D5 | dock core and render: `keep_alive` in `sync_tabs`, `TabRemoved` / `CloseRequested`, state-revision cache, per-render overhead (§4.1 item 6), card chrome | `dock.rs`, `dock/render.rs` |
| T1 | terminal widget (§3.1) incl. its tests and perf items 5 and 8 (terminal part) | `crates/mlc-ui-app/src/app/terminal.rs`, `app/terminal/{session,runner,shell,tests}.rs`, **`app/terminal/{state,toolbar}.rs`** |
| A1 | app root: drawer removal, actions/bindings/menu/launcher/palette glue, layout migration, `open_terminal` routing, Reset Layout, poll by revision | `crates/mlc-ui-app/src/{app.rs,lib.rs,layout.rs}`, `app/{chrome.rs,widgets.rs}`, the terminal spots in `app/explorer.rs` (`:5`, `:788-789`, `:1066-1080`), `mlc-ui-app/tests/app.rs` (the drawer test); also the `APP_KINDS` minimum sizes of §3.2.3 and the call to `terminal::register` in `register_widgets` |
| A2 | chrome diet: titlebar, status bar, theme metrics, kit panel insets, layout settings page, gating of status observers | `app/{titlebar.rs,status.rs}`, `settings.rs` (`layout_view` only), `crates/mlc-ui-theme/src/lib.rs` (`Metrics`), `crates/mlc-ui-kit/src/panel.rs` |
| N1 | sidebar icon rail, palette terminal cleanup | `crates/mlc-ui-nav/src/sidebar.rs`, `palette.rs`, `palette_model.rs` |
| MS1 | minimum sizes (§3.2.3), `status_bar_height` delegation, the headless "renders at its minimum" gate | trait/size lines only in `mlc-ui-nav/src/lib.rs`, `mlc-ui-system/src/{lib.rs,overlay.rs}`, `mlc-ui-kdl/src/library.rs` (`kind_traits`), `mlc-ui-chat/src/{lib.rs,diff.rs,symbols.rs}` (`kind_traits` fns only), **`crates/mlc-ui-app/tests/min_sizes.rs`** |
| C1 | chat responsiveness: composer isolation, incremental rows, `History::dirty_from` | `crates/mlc-ui-chat/src/{chat.rs,model.rs}`, `chat/{composer.rs,transcript.rs}`, `crates/mlc-ui-state/src/{state.rs,store.rs}` (the `dirty_from` field and its updates only) |
| C2 | model picker | `crates/mlc-ui-chat/src/chat/composer/picker.rs` |
| B0 | bench package, scripts, seams' tests | `crates/mlc-ui-bench/` (**new**: `Cargo.toml`, `benches/{typing,divider,open_room,picker,burst,terminal}.rs`, `src/lib.rs`), `script/bench-ui.sh` |
| B1 | measurer: baseline (wave 1) and after (wave 3) runs and the report | `docs/perf/widgets.md` (**new**) |
| Z1 | integrate: build, clippy, tests per crate, visual check of the final layout via `HeadlessAppContext`, live check on the owner's instruction | anything, last |
| Z2 | docs: ARCHITECTURE.md (workspace, app, terminal, status bar, actions), DECISIONS (from 240: widget terminal, keep_alive, arrows, minimum sizes, density), README/CLAUDE.md commands if the bench script is added, this file | `docs/ARCHITECTURE.md`, `docs/DECISIONS.md`, `README.md`, `CLAUDE.md`, `docs/specs/widgets.md` |

(Count: 17 build packages, I0, B1 and the two closing roles; the Simulator packages are in `simulator.md`.)

### 5.4 Test expectations (what protects real risk)

* **L1** (property style, in the style of `many_random_ops_keep_invariants`, deterministic xorshift, thousands of steps
  mixing add/split/move/pull/join/split_out/split_sized/equalize/close, `check_invariants` after each, snapshot round
  trip every 100 steps): (1) the multiset of items is unchanged by `pull`, `join`, `split_out`, `equalize`,
  `into_items`; (2) `pull_plan == None` implies `pull` leaves the snapshot byte-equal; (3) `Swap` followed by the
  opposite arrow restores shape and sizes exactly; (4) after `DockEdge` the pane `spans_edge`; applying the same arrow
  again is disabled; (5) the worked example of §3.3.1 as an explicit case; (6) `rects` tile the area exactly (areas sum
  to `area - dividers`, no overlaps, widths follow the fractions); (7) `best_split` never returns a split that leaves
  any pane below its minimum, and returns `None` when no pane can be split; (8) `equalize` gives every child at least
  its minimum, equal slack, and does nothing when the extent is below the sum of minima; (9) `map_items` keeps ids;
  (10) root pane alone, empty root, a split of two, deep nesting (6 levels) as edge cases; (11) non-finite inputs never
  panic.
* **L2**: for `n` in 1..=24 with random minima and areas: the result either has every cell at or above its minimum or
  reports `overflow > 0`, never drops an item (count equals input), is deterministic, `n = 1` is one pane, no feasible
  shape puts `n - k` items into one tab group; sizes follow weights when slack exists; `row_shapes(n)` rows sum to `n`.
* **D0**: the whole existing suite (`tests/dock_*.rs`, `dock.rs`/`layout.rs`/`sizing.rs` tests, `launcher.rs` tests)
  passes unchanged; the diff is moves only.
* **D1**: headless tests: header height is `pane_header_height`; the arrows' enabled state equals `Dock::can_pull`;
  click performs the operation and emits exactly one `LayoutChanged`; arrows hidden while dragging; keyboard actions
  and clicks give the same layout; `tab_mode` unit tests (boundaries, one tab, zero width).
* **D2**: hit area (±5 px starts a drag, ±7 px does not); keyboard step and clamp at the minima; Home/End; double-click
  equalizes; release outside the dock still ends the drag (the existing test stays); nothing observes during a drag.
* **D3**: edge-zone drop creates a spanning strip; a drop that does not fit falls back to a tab (as `fits_beside`).
* **D4**: every new action changes the layout as the pure function says and does nothing when disabled; `FocusPreviousPane`;
  `open_smart` order (preferred, best split, tab); launcher shows "New terminal" for `multi` kinds only.
* **D5**: a `keep_alive` hidden widget keeps its entity id across tab switches while other kinds are still discarded
  (`dock_discard.rs` stays green); `TabRemoved` carries kind and last state; `state_revision` caches (a counting widget
  sees one `save_state` per change); rendering does not allocate the label strings when nothing changed (count test).
* **T1**: the 490 lines of `terminal/tests.rs` ported; two instances on one project have different sub-zero owners and
  independent transcripts; save/restore round trip; garbage state repaired and bounded; history secret filter;
  restore touches no file system until a submit; a hidden tab keeps its command running and closing the tab kills the
  group and releases the owner; mock never takes `Mode::Process`; `widest_row` incremental equals recompute (property
  test over random push/evict sequences).
* **A1**: the layout migration tests of §3.6; `ShowTerminal` opens below the chat and focuses it; `ToggleTerminal`
  semantics of §3.1.4; Reset Layout; the root still re-renders only for status changes; a count test that the poll
  does not call `save_state` when no revision changed.
* **A2/N1/MS1**: metric tests (header 28, titlebar 42, status 26 at zoom 0; zoom grows them); the sidebar renders its
  rail below 140 px and the full tree above; every registered kind's declared minimum is at or below the §3.2.3 table
  and renders without panic at that size (a screenshot is looked at, not asserted).
* **C1/C2**: a keystroke that does not change suggestions does not notify `ChatWidget` (observer count); incremental
  `build_rows` equals the full rebuild for random message streams (property test); the picker builds at most
  visible + overscan rows for 600 models (element count through `debug_selector`).
* No test asserts a wall-clock time. Timing lives in B0.

### 5.5 Integrator

Z1 runs, per crate (never `--workspace`): `cargo check`, `cargo clippy --all-targets`, `cargo test` for
`mlc-ui-workspace`, `mlc-ui-state`, `mlc-ui-kit`, `mlc-ui-theme`, `mlc-ui-nav`, `mlc-ui-chat`, `mlc-ui-system`,
`mlc-ui-kdl`, `mlc-ui-app`, then B1's after-run, then renders the final default layout, a tiled layout of 12 widgets
and the terminal at its minimum size offscreen with `HeadlessAppContext` and looks at the images (never the user's
screen).

### 5.6 What the packages must not do

* Do not move terminal code into another crate (layering), do not add a dependency to `mlc-ui-workspace` besides the theme.
* Do not change `mlc-protocol` or the daemon; this is a UI-only change.
* Do not make the terminal touch the real project root at construction, restore or render.

### 5.7 Rules for agents

1. Edit only the files your package owns. Everything else is read-only: put the exact diff and the reason into
   `contract_requests` and design around it.
2. No state-changing git commands. `cargo check|test|clippy -p <crate>` only; never `--workspace`, never `cargo clean`.
   Use the `CARGO_TARGET_DIR` your brief gives you.
3. Tests use a temp `MLC_HOME`; never touch the real data directory, real sockets or running processes; terminal tests
   that spawn processes spawn only in temp folders and end them.
4. Untrusted input (saved layouts, widget state, terminal output) never panics; sizes are bounded.
5. Write the tests that protect real risk (§5.4); no tests that restate the code.
6. A performance fix is merged only with the benchmark or work-bound test that reproduces its problem on the baseline.
   No invented numbers.
7. Replace every stub of your package; leave no `todo!()`; remove `#[allow(dead_code)]` you no longer need.
8. Keep `cargo clippy -p <your crates> --all-targets` free of warnings.
9. Never take a screenshot of the screen; render offscreen with `HeadlessAppContext`.
10. Final message: the JSON report required by the schema; say what is real and what is not.

## 6. Risks and decisions for the owner

1. **Terminal capabilities (decide).** The terminal stays a line terminal (no vim, ssh, sudo prompts, colours). A real
   PTY terminal is a separate, larger project (§3.1.7). Recommendation: ship the widgets first, then spec the PTY.
2. **Hidden terminal tabs keep running** (a new `keep_alive` rule). Closing the tab or Reset Layout kills a running
   command without asking. Recommendation: add the confirm (`confirm_close`) right after this phase.
3. **Default layout.** Recommendation: the terminal is not in the default layout (three clean panes on first launch);
   `cmd-shift-t` opens it under the chat. Alternative: ship it in the default layout.
4. **Pixel pins** ("the sidebar keeps its width when the window grows") are not in this phase; sizes are fractions.
5. **Minimum sizes are proposals.** Each owner checks their widget at the new size and may raise the number; the
   capacity claim (20 panes at 1440x900) holds only if most stay near the proposal.
6. **Window minimum** stays 1050x630; lowering it needs the titlebar and status bar compact modes re-checked.
7. **Settings is still a modal, not a widget**, and so are the palette and dialogs; only dock widgets resize and move.
   Making Settings a widget is a possible later phase.
8. **Concurrent edits.** The providers and updates specs edit the same app files (§5.1); this build starts after they
   integrate.
9. **Performance numbers are targets, not promises**: nothing has been measured. The first deliverable of the build is the
   baseline; if a target is out of reach the report says by how much.
10. **Secrets in saved terminal history**: the filter of §3.1.2 is best effort. If that is not acceptable, history is
    kept in memory only (one line in T1).
