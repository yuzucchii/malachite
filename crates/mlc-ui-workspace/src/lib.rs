//! # mlc-ui-workspace — widget framework
//!
//! * [`Widget`] trait (`kind`, `title`, `save_state`, `controls`, …) and its type-erased handle
//!   [`AnyWidget`].
//! * [`WidgetRegistry`] Global: kind → factory `(serde_json::Value, &mut Window, &mut App) -> AnyWidget`.
//!   Unknown kinds become a [`PlaceholderWidget`] that keeps kind + state. Each kind can declare
//!   [`KindTraits`] (minimum pane size, tool/frameless, launcher visibility, search words) and a
//!   tab glyph, so the dock never hard-codes kind names.
//! * [`Dock`] entity rendering a layout tree (`Split` with draggable dividers, `Tabs` with a
//!   tab strip that collapses into a view switcher; drag tabs between panes, within the strip
//!   or onto pane edges to split), driven by [`dock`] actions. The one row of the header has all of
//!   the active widget's [`WidgetControls`] ([`Widget::controls`]): a quiet context beside the title, up to two buttons, and one
//!   menu behind "⋯", which a secondary click on the header or a tab opens too. (A widget with controls of another sort can
//!   still give a [`Widget::toolbar`].)
//! * View launcher (Cmd+T, `actions::OpenWidgetPicker`): open or focus a view by kind, drill down
//!   into its instances and the app's [`WidgetTargets`] (pinned scopes, "Follow selection"), plus
//!   app-supplied [`LauncherCommands`]. It is modal, like the view switcher and the header editor: what a popup of the
//!   dock dims takes neither the wheel nor the pointer, and the press that closes the popup does nothing else.
//! * Sizing: every kind has a minimum size (inactive tabs included); dividers stop at the
//!   minimums, a split that wouldn't fit becomes a tab instead, and the dock scrolls when the
//!   window is smaller than the whole tree's minimum.
//! * Scrolling (`docs/specs/scroll.md`): the dock is then the outermost scroll container of every widget. It is made with
//!   `mlc_ui_scroll`, the crate the widgets take from the kit, so one wheel event moves one container: the widget under the
//!   pointer first, and the dock when that has nothing left to scroll. A row of tabs that does not fit pans.
//! * [`WidgetDrag::View`] lets other widgets (the sidebar, forum posts, agent rows) drag a
//!   destination into the dock: it focuses a matching tab or opens a new one there.
//! * Resource discipline: only the active tab of each pane holds a live widget. Hidden tabs
//!   are a [`Tab`] with just `{kind, saved state, title/icon}`; the widget is rebuilt
//!   through the registry when shown. Shown widgets render via `AnyView::cached`.
//! * [`LayoutSnapshot`] (serde) save/restore through the registry.
//! * Placement ([`PlacementStyle`], `Dock::set_placement`): where a NEW widget lands (split,
//!   Fibonacci, master and stack, columns, rows, carousel, tabbed); existing widgets never move
//!   because of it. (Layouts saved with the removed whole-dock arrangement field still load:
//!   the field is ignored.) The whole pane header (grip, title, empty part) is a drag handle for the
//!   widget (`WidgetDrag::Pane`; a ghost of its real size follows the cursor, the original stays
//!   dimmed). A drag over a pane has exactly four targets, its left, right, upper and lower half;
//!   strips along the dock's edge dock it as a full-length strip. A fullscreen button in the header
//!   fills the dock with a pane (a double click on the empty header does too, when the person asks
//!   for it), four arrows pull the widget one step (`Layout::pull`), and every divider has a 12 px
//!   grab area, keyboard resizing and double-click equalize.
//! * The pane header is customizable ([`PaneHeaderPrefs`]: which buttons, in which order, what a
//!   double click does; `Dock::set_header_prefs`, the "Customize header" editor and
//!   [`DockEvent::HeaderPrefsChanged`]) and collapses by priority (arrows, the widget's toolbar, its
//!   buttons, which go into the "⋯" menu, grip, open view, fullscreen) so no control ever overlaps another or leaves the header at any width.
//! * [`layout`]: the pure tree logic (no GPUI), unit-tested.
//!
//! ```ignore
//! mlc_ui_theme::init(cx);
//! mlc_ui_workspace::init(cx);
//! mlc_ui_workspace::register_widget(cx, "chat", "Chat", |state, window, cx| {
//!     AnyWidget::new(cx.new(|cx| ChatWidget::new(state, window, cx)))
//! });
//! cx.default_global::<WidgetRegistry>()
//!     .set_icon("chat", icons::CHAT)
//!     .set_traits("chat", KindTraits { min_size: Some((352., 320.)), ..Default::default() });
//! let dock = cx.new(|cx| Dock::from_snapshot(snapshot, window, cx));
//! cx.subscribe(&dock, |dock, ev: &DockEvent, cx| if let DockEvent::LayoutChanged = ev { /* persist */ });
//! ```

mod controls;
pub mod dock;
pub mod layout;
mod sizing;
mod tab;
mod widget;

use gpui::{App, KeyBinding};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use dock::{
    Dock, DockEvent, DropZone, HeaderButton, LauncherCommand, LauncherCommands, PaneHeaderPrefs, TabGhost, WidgetDrag, WidgetTarget,
    WidgetTargets, header_preview, matches_target,
};
pub use layout::{
    Axis, Direction, Layout, Node, PaneId, PlacementStyle, Pull, SplitId, SplitNode, TabsNode, TreeSnapshot,
};
pub use controls::{MenuChoice, MenuGroup, Run, WidgetAction, WidgetControls};
pub use tab::{Tab, TabId, TabMeta};
pub use widget::{
    AnyWidget, KindTraits, PlaceholderWidget, Widget, WidgetFactory, WidgetKindInfo, WidgetRegistry, register_widget,
};

/// Dock actions (key context `"Dock"`). Dispatch them from anywhere inside the dock, or
/// call the equivalent `Dock` methods directly.
pub mod actions {
    gpui::actions!(
        dock,
        [
            /// Duplicate the active widget (via the registry) into a new pane on the right.
            SplitRight,
            SplitLeft,
            SplitUp,
            SplitDown,
            /// Close the active tab of the active pane.
            CloseActiveTab,
            /// Close the active pane and all its tabs.
            ClosePane,
            ActivateNextTab,
            ActivatePrevTab,
            /// Focus the neighbouring pane.
            FocusPaneLeft,
            FocusPaneRight,
            FocusPaneUp,
            FocusPaneDown,
            /// Move the active tab into a new split in that direction (or, if it is the
            /// pane's only tab, into the neighbouring pane).
            MoveTabLeft,
            MoveTabRight,
            MoveTabUp,
            MoveTabDown,
            /// Like `MoveTab*`, but the widget becomes a tab of the neighbouring pane.
            JoinTabLeft,
            JoinTabRight,
            JoinTabUp,
            JoinTabDown,
            /// Open the view launcher for the active pane (or close it).
            OpenWidgetPicker,
            /// Fill the dock with the active pane, or put it back.
            ToggleMaximizePane,
        ]
    );
}

/// Installs the (empty) [`WidgetRegistry`] if absent and the default key bindings
/// (all scoped to the `"Dock"` key context). Call once after `mlc_ui_theme::init`.
pub fn init(cx: &mut App) {
    use actions::*;
    cx.default_global::<WidgetRegistry>();
    let ctx = Some("Dock");
    cx.bind_keys([
        KeyBinding::new("cmd-\\", SplitRight, ctx),
        KeyBinding::new("cmd-shift-\\", SplitDown, ctx),
        KeyBinding::new("cmd-w", CloseActiveTab, ctx),
        KeyBinding::new("cmd-alt-w", ClosePane, ctx),
        KeyBinding::new("ctrl-tab", ActivateNextTab, ctx),
        KeyBinding::new("ctrl-shift-tab", ActivatePrevTab, ctx),
        KeyBinding::new("cmd-shift-]", ActivateNextTab, ctx),
        KeyBinding::new("cmd-shift-[", ActivatePrevTab, ctx),
        KeyBinding::new("cmd-alt-left", FocusPaneLeft, ctx),
        KeyBinding::new("cmd-alt-right", FocusPaneRight, ctx),
        KeyBinding::new("cmd-alt-up", FocusPaneUp, ctx),
        KeyBinding::new("cmd-alt-down", FocusPaneDown, ctx),
        KeyBinding::new("cmd-ctrl-alt-left", MoveTabLeft, ctx),
        KeyBinding::new("cmd-ctrl-alt-right", MoveTabRight, ctx),
        KeyBinding::new("cmd-ctrl-alt-up", MoveTabUp, ctx),
        KeyBinding::new("cmd-ctrl-alt-down", MoveTabDown, ctx),
        KeyBinding::new("cmd-ctrl-alt-shift-left", JoinTabLeft, ctx),
        KeyBinding::new("cmd-ctrl-alt-shift-right", JoinTabRight, ctx),
        KeyBinding::new("cmd-ctrl-alt-shift-up", JoinTabUp, ctx),
        KeyBinding::new("cmd-ctrl-alt-shift-down", JoinTabDown, ctx),
        KeyBinding::new("cmd-alt-m", ToggleMaximizePane, ctx),
    ]);
    let picker = if cfg!(target_os = "macos") { "cmd-t" } else { "ctrl-t" };
    cx.bind_keys([KeyBinding::new(picker, OpenWidgetPicker, ctx)]);
    if !cfg!(target_os = "macos") {
        // On macOS ctrl-w is not a close shortcut (cmd-w above is). Bound last so labels
        // (the highest-precedence binding) show it.
        cx.bind_keys([KeyBinding::new("ctrl-w", CloseActiveTab, ctx)]);
        // The others too: `cmd-` above is the Windows / Super key there, which the system keeps for itself.
        cx.bind_keys([
            KeyBinding::new("ctrl-\\", SplitRight, ctx),
            KeyBinding::new("ctrl-shift-\\", SplitDown, ctx),
            KeyBinding::new("ctrl-alt-w", ClosePane, ctx),
            KeyBinding::new("ctrl-alt-left", FocusPaneLeft, ctx),
            KeyBinding::new("ctrl-alt-right", FocusPaneRight, ctx),
            KeyBinding::new("ctrl-alt-up", FocusPaneUp, ctx),
            KeyBinding::new("ctrl-alt-down", FocusPaneDown, ctx),
            KeyBinding::new("ctrl-alt-shift-left", MoveTabLeft, ctx),
            KeyBinding::new("ctrl-alt-shift-right", MoveTabRight, ctx),
            KeyBinding::new("ctrl-alt-shift-up", MoveTabUp, ctx),
            KeyBinding::new("ctrl-alt-shift-down", MoveTabDown, ctx),
            KeyBinding::new("ctrl-alt-m", ToggleMaximizePane, ctx),
        ]);
    }
}

/// A persisted widget: its registry kind plus whatever `Widget::save_state` returned.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WidgetSnapshot {
    pub kind: String,
    #[serde(default)]
    pub state: Value,
}

impl WidgetSnapshot {
    pub fn new(kind: impl Into<String>, state: Value) -> Self {
        Self { kind: kind.into(), state }
    }

    /// A widget with `null` state (the factory's default).
    pub fn kind(kind: impl Into<String>) -> Self {
        Self::new(kind, Value::Null)
    }
}

/// The whole dock layout, serializable. Shape (JSON):
/// `{"version":1,"active_pane":0,"root":{"type":"split","axis":"horizontal","sizes":[0.2,0.8],
///   "children":[{"type":"tabs","active":0,"widgets":[{"kind":"sidebar","state":null}]}, …]}}`
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LayoutSnapshot {
    #[serde(default = "LayoutSnapshot::current_version")]
    pub version: u32,
    pub root: TreeSnapshot<WidgetSnapshot>,
    /// Depth-first index of the active pane.
    #[serde(default)]
    pub active_pane: usize,
    // Layouts written while the whole-dock arrangement modes existed carry an `arrangement`
    // field; serde ignores it (the widgets load, the mode is dropped).
}

impl Default for LayoutSnapshot {
    fn default() -> Self {
        Self::new(TreeSnapshot::tabs(Vec::new()))
    }
}

impl LayoutSnapshot {
    pub const VERSION: u32 = 1;

    fn current_version() -> u32 {
        Self::VERSION
    }

    pub fn new(root: TreeSnapshot<WidgetSnapshot>) -> Self {
        Self { version: Self::VERSION, root, active_pane: 0 }
    }

    pub fn with_active_pane(mut self, index: usize) -> Self {
        self.active_pane = index;
        self
    }

    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).expect("layout snapshot serializes")
    }

    pub fn from_json(value: Value) -> Result<Self, serde_json::Error> {
        serde_json::from_value(value)
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(self).expect("layout snapshot serializes")
    }

    pub fn from_json_str(s: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(s)
    }

    /// Every widget kind in the layout, depth first (duplicates kept).
    pub fn widget_kinds(&self) -> Vec<&str> {
        self.root.items().into_iter().map(|w| w.kind.as_str()).collect()
    }

    /// The pure layout this snapshot describes, with ids assigned and repairs applied.
    pub fn to_layout(&self) -> Layout<WidgetSnapshot> {
        Layout::from_snapshot(self.root.clone(), self.active_pane)
    }

    /// Normalized copy (sizes summing to 1, degenerate splits collapsed, …).
    pub fn normalized(&self) -> Self {
        let (root, active_pane) = self.to_layout().to_snapshot(|w| w.clone());
        Self { version: Self::VERSION, root, active_pane }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn default_app_layout() -> LayoutSnapshot {
        LayoutSnapshot::new(TreeSnapshot::split(
            Axis::Horizontal,
            vec![
                (0.2, TreeSnapshot::tabs(vec![WidgetSnapshot::kind("sidebar")])),
                (0.55, TreeSnapshot::tabs(vec![WidgetSnapshot::new("chat", json!({"room": "abc"}))])),
                (
                    0.25,
                    TreeSnapshot::tabs(vec![
                        WidgetSnapshot::kind("agents"),
                        WidgetSnapshot::kind("diff"),
                        WidgetSnapshot::kind("symbols"),
                    ]),
                ),
            ],
        ))
        .with_active_pane(1)
    }

    #[test]
    fn layout_snapshot_json_round_trip() {
        let snap = default_app_layout();
        let s = snap.to_json_string();
        let back = LayoutSnapshot::from_json_str(&s).unwrap();
        assert_eq!(back, snap);
        let v = snap.to_json();
        assert_eq!(v["version"], 1);
        assert_eq!(v["active_pane"], 1);
        assert_eq!(v["root"]["children"][1]["widgets"][0]["kind"], "chat");
        assert_eq!(v["root"]["children"][1]["widgets"][0]["state"]["room"], "abc");
        assert_eq!(LayoutSnapshot::from_json(v).unwrap(), snap);
        assert_eq!(snap.widget_kinds(), vec!["sidebar", "chat", "agents", "diff", "symbols"]);
    }

    #[test]
    fn layout_snapshot_defaults_and_normalization() {
        // Missing version/active_pane/state fields default sensibly.
        let v = json!({"root": {"type": "split", "axis": "vertical", "sizes": [3, 1], "children": [
            {"type": "tabs", "widgets": [{"kind": "a"}]},
            {"type": "tabs", "widgets": [{"kind": "b"}, {"kind": "c"}], "active": 9}
        ]}});
        let snap = LayoutSnapshot::from_json(v).unwrap();
        assert_eq!(snap.version, LayoutSnapshot::VERSION);
        assert_eq!(snap.active_pane, 0);
        assert_eq!(snap.root.items()[0].state, Value::Null);
        let n = snap.normalized();
        match &n.root {
            TreeSnapshot::Split { sizes, children, .. } => {
                assert_eq!(sizes, &vec![0.75, 0.25]);
                assert!(matches!(&children[1], TreeSnapshot::Tabs { active: 1, .. }));
            }
            _ => panic!("expected split"),
        }
        // Normalizing is idempotent.
        assert_eq!(n.normalized(), n);
        assert_eq!(LayoutSnapshot::default().widget_kinds(), Vec::<&str>::new());
    }

    #[test]
    fn layout_snapshot_to_layout_preserves_active_pane() {
        let l = default_app_layout().to_layout();
        assert_eq!(l.active_item().map(|w| w.kind.as_str()), Some("chat"));
        assert_eq!(l.pane_ids().len(), 3);
        assert_eq!(l.item_count(), 5);
    }
}
