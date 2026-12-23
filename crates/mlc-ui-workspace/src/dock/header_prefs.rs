//! The customizable pane header: which buttons it shows and in which order. A pure,
//! serde-friendly model (no GPUI): the dock renders from it ([`crate::Dock::set_header_prefs`]),
//! the app persists it under the setting `ui.pane_header` and edits it from Settings > Layout, and
//! the dock's own editor ("Customize header") edits the same value.
//!
//! One global configuration serves the header of every widget. Per-kind overrides are a follow-up.
//!
//! The saved JSON looks like
//! `{"buttons":[{"id":"drag_grip","visible":true},{"id":"move_left","visible":true},…,
//! {"id":"close","visible":true}],"double_click_fullscreen":false}`
//! and is read leniently ([`PaneHeaderPrefs::from_value`]): an unknown id is ignored, a button the
//! saved value does not list is appended with its default visibility (a button added by a newer
//! build shows up for everybody), and anything that is not an object falls back to the defaults.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value, json};

use crate::layout::Direction;

/// A button of the pane header the person can show, hide and (except the grip) reorder.
///
/// The four direction arrows are four ids and not one group: somebody who wants only up and down
/// (or none) can have that, and the editor stays one uniform row per button. They still collapse
/// together when the pane is narrow (see the header's collapse order).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeaderButton {
    /// The six dots at the left edge ("this bar moves the widget"). Fixed at the left: not reorderable.
    DragGrip,
    /// The direction arrows: pull the widget one step in that direction of the layout.
    MoveLeft,
    MoveUp,
    MoveDown,
    MoveRight,
    /// The widget's own toolbar (the terminal's stop and copy buttons, the chat's status chips, …).
    WidgetTools,
    /// The caret next to a tab strip that opens the view launcher.
    OpenView,
    /// Fills the dock with this widget, or puts it back.
    Fullscreen,
    /// Closes the active view.
    Close,
}

impl HeaderButton {
    /// Every button in the default order: the grip, then the right-hand group left to right.
    pub const ALL: [HeaderButton; 9] = [
        HeaderButton::DragGrip,
        HeaderButton::MoveLeft,
        HeaderButton::MoveUp,
        HeaderButton::MoveDown,
        HeaderButton::MoveRight,
        HeaderButton::WidgetTools,
        HeaderButton::OpenView,
        HeaderButton::Fullscreen,
        HeaderButton::Close,
    ];

    /// The id stored in the saved value (`snake_case`).
    pub fn key(self) -> &'static str {
        match self {
            HeaderButton::DragGrip => "drag_grip",
            HeaderButton::MoveLeft => "move_left",
            HeaderButton::MoveUp => "move_up",
            HeaderButton::MoveDown => "move_down",
            HeaderButton::MoveRight => "move_right",
            HeaderButton::WidgetTools => "widget_tools",
            HeaderButton::OpenView => "open_view",
            HeaderButton::Fullscreen => "fullscreen",
            HeaderButton::Close => "close",
        }
    }

    /// The button saved as `key`; `None` for an id this build does not know.
    pub fn from_key(key: &str) -> Option<HeaderButton> {
        Self::ALL.into_iter().find(|b| b.key() == key)
    }

    /// Name in the editors and the screen reader labels.
    pub fn label(self) -> &'static str {
        match self {
            HeaderButton::DragGrip => "Drag grip",
            HeaderButton::MoveLeft => "Move left",
            HeaderButton::MoveUp => "Move up",
            HeaderButton::MoveDown => "Move down",
            HeaderButton::MoveRight => "Move right",
            HeaderButton::WidgetTools => "Widget tools",
            HeaderButton::OpenView => "Open view",
            HeaderButton::Fullscreen => "Fullscreen",
            HeaderButton::Close => "Close",
        }
    }

    /// One sentence for the settings page and the editor's tooltips.
    pub fn description(self) -> &'static str {
        match self {
            HeaderButton::DragGrip => "The dots at the left. The whole header moves the widget; the dots only say so.",
            HeaderButton::MoveLeft => "Pulls the widget one step to the left in the layout. Hold Shift to join the neighbour.",
            HeaderButton::MoveUp => "Pulls the widget one step up in the layout. Hold Shift to join the neighbour.",
            HeaderButton::MoveDown => "Pulls the widget one step down in the layout. Hold Shift to join the neighbour.",
            HeaderButton::MoveRight => "Pulls the widget one step to the right in the layout. Hold Shift to join the neighbour.",
            HeaderButton::WidgetTools => "The buttons the widget itself puts in its header, such as the terminal's stop and copy.",
            HeaderButton::OpenView => "The caret next to a tab strip that opens or switches views.",
            HeaderButton::Fullscreen => "Fills the whole dock with this widget. The way back always shows while a widget is fullscreen.",
            HeaderButton::Close => "Closes the view. It stays in the tab menu and on the keyboard shortcut when hidden here.",
        }
    }

    /// Everything shows by default but the four arrows: dragging the header and the shortcuts already move a widget.
    pub fn default_visible(self) -> bool {
        !self.is_arrow()
    }

    /// The grip sits at the left edge of the header; every other button belongs to the right-hand group.
    pub fn is_grip(self) -> bool {
        self == HeaderButton::DragGrip
    }

    /// One of the four direction arrows.
    pub fn is_arrow(self) -> bool {
        self.arrow().is_some()
    }

    /// The direction an arrow pulls in.
    pub fn arrow(self) -> Option<Direction> {
        match self {
            HeaderButton::MoveLeft => Some(Direction::Left),
            HeaderButton::MoveUp => Some(Direction::Up),
            HeaderButton::MoveDown => Some(Direction::Down),
            HeaderButton::MoveRight => Some(Direction::Right),
            _ => None,
        }
    }
}

/// How the header of every widget looks: its buttons (order and visibility) and what a double-click
/// on its empty part does. See the module docs for the saved shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneHeaderPrefs {
    /// Every button once, in order: the grip first, then the right-hand group left to right. The
    /// flag is whether it is shown. [`PaneHeaderPrefs::normalized`] restores that shape.
    pub buttons: Vec<(HeaderButton, bool)>,
    /// Double-click the empty part of a header to toggle fullscreen (the old behaviour). Off by default.
    pub double_click_fullscreen: bool,
}

impl Default for PaneHeaderPrefs {
    /// Everything as it was before this was customizable, plus the fullscreen button.
    fn default() -> Self {
        Self { buttons: HeaderButton::ALL.into_iter().map(|b| (b, b.default_visible())).collect(), double_click_fullscreen: false }
    }
}

/// One saved entry: `{"id": …, "visible": …}`, the pair `["id", visible]`, or just `"id"` (shown).
fn parse_entry(entry: &Value) -> Option<(HeaderButton, Option<bool>)> {
    match entry {
        Value::Object(fields) => {
            let id = HeaderButton::from_key(fields.get("id")?.as_str()?)?;
            Some((id, fields.get("visible").and_then(Value::as_bool)))
        }
        Value::Array(pair) => {
            let id = HeaderButton::from_key(pair.first()?.as_str()?)?;
            Some((id, pair.get(1).and_then(Value::as_bool)))
        }
        Value::String(key) => Some((HeaderButton::from_key(key)?, None)),
        _ => None,
    }
}

impl PaneHeaderPrefs {
    /// Reads a saved value. Never fails: an unknown id is dropped, a repeated id keeps its first entry,
    /// a visibility that is not a boolean means the button's default, ids the value does not list are
    /// appended in the default order with their default visibility, and a value that is not an object
    /// is the defaults.
    pub fn from_value(value: &Value) -> Self {
        let Some(fields) = value.as_object() else { return Self::default() };
        let mut buttons: Vec<(HeaderButton, bool)> = Vec::new();
        if let Some(list) = fields.get("buttons").and_then(Value::as_array) {
            for (id, visible) in list.iter().filter_map(parse_entry) {
                if buttons.iter().all(|(b, _)| *b != id) {
                    buttons.push((id, visible.unwrap_or(id.default_visible())));
                }
            }
        }
        let double_click_fullscreen = fields.get("double_click_fullscreen").and_then(Value::as_bool).unwrap_or(false);
        Self { buttons, double_click_fullscreen }.normalized()
    }

    /// The saved value (what [`PaneHeaderPrefs::from_value`] reads back).
    pub fn to_value(&self) -> Value {
        let buttons: Vec<Value> = self.buttons.iter().map(|(b, visible)| json!({ "id": b.key(), "visible": visible })).collect();
        let mut fields = Map::new();
        fields.insert("buttons".into(), Value::Array(buttons));
        fields.insert("double_click_fullscreen".into(), Value::Bool(self.double_click_fullscreen));
        Value::Object(fields)
    }

    /// The same preferences with every button listed exactly once (repeats dropped, missing ones appended
    /// with their default visibility in the default order) and the grip first.
    pub fn normalized(mut self) -> Self {
        let mut seen: Vec<HeaderButton> = Vec::new();
        self.buttons.retain(|(b, _)| {
            let new = !seen.contains(b);
            seen.push(*b);
            new
        });
        for b in HeaderButton::ALL {
            if !seen.contains(&b) {
                self.buttons.push((b, b.default_visible()));
            }
        }
        if let Some(at) = self.buttons.iter().position(|(b, _)| b.is_grip()) {
            let grip = self.buttons.remove(at);
            self.buttons.insert(0, grip);
        }
        self
    }

    /// These preferences with the changes that turned `before` into `after`: what a person changed before the saved ones were
    /// read. An order that was changed is taken whole.
    pub fn with_changes(mut self, before: &Self, after: &Self) -> Self {
        let order = |prefs: &Self| prefs.buttons.iter().map(|(b, _)| *b).collect::<Vec<_>>();
        if order(before) != order(after) {
            self.buttons = after.buttons.iter().map(|(b, _)| (*b, self.is_visible(*b))).collect();
        }
        for (button, visible) in &after.buttons {
            if before.is_visible(*button) != *visible {
                self.set_visible(*button, *visible);
            }
        }
        if before.double_click_fullscreen != after.double_click_fullscreen {
            self.double_click_fullscreen = after.double_click_fullscreen;
        }
        self
    }

    /// Whether `button` is shown (a button the list does not mention counts as shown).
    pub fn is_visible(&self, button: HeaderButton) -> bool {
        self.buttons.iter().find(|(b, _)| *b == button).map_or(button.default_visible(), |(_, visible)| *visible)
    }

    /// Shows or hides `button`. Returns whether anything changed.
    pub fn set_visible(&mut self, button: HeaderButton, visible: bool) -> bool {
        match self.buttons.iter_mut().find(|(b, _)| *b == button) {
            Some((_, now)) if *now == visible => false,
            Some((_, now)) => {
                *now = visible;
                true
            }
            None => {
                self.buttons.push((button, visible));
                true
            }
        }
    }

    /// Flips `button`. Returns whether it is shown now.
    pub fn toggle(&mut self, button: HeaderButton) -> bool {
        let visible = !self.is_visible(button);
        self.set_visible(button, visible);
        visible
    }

    /// The right-hand group in display order, with visibility: everything but the grip.
    pub fn right(&self) -> impl Iterator<Item = (HeaderButton, bool)> + '_ {
        self.buttons.iter().copied().filter(|(b, _)| !b.is_grip())
    }

    /// The shown buttons of the right-hand group in display order.
    pub fn visible_right(&self) -> Vec<HeaderButton> {
        self.right().filter(|(_, visible)| *visible).map(|(b, _)| b).collect()
    }

    fn index_of(&self, button: HeaderButton) -> Option<usize> {
        self.buttons.iter().position(|(b, _)| *b == button)
    }

    fn neighbour(&self, button: HeaderButton, down: bool) -> Option<(usize, usize)> {
        if button.is_grip() {
            return None;
        }
        let at = self.index_of(button)?;
        let other = if down {
            (at + 1..self.buttons.len()).find(|&j| !self.buttons[j].0.is_grip())
        } else {
            (0..at).rev().find(|&j| !self.buttons[j].0.is_grip())
        };
        other.map(|j| (at, j))
    }

    /// Whether `button` has a right-hand neighbour before it (the grip never moves).
    pub fn can_move_up(&self, button: HeaderButton) -> bool {
        self.neighbour(button, false).is_some()
    }

    /// Whether `button` has a right-hand neighbour after it.
    pub fn can_move_down(&self, button: HeaderButton) -> bool {
        self.neighbour(button, true).is_some()
    }

    /// Moves `button` one place towards the left end of the right-hand group. Returns whether it moved.
    pub fn move_up(&mut self, button: HeaderButton) -> bool {
        match self.neighbour(button, false) {
            Some((at, other)) => {
                self.buttons.swap(at, other);
                true
            }
            None => false,
        }
    }

    /// Moves `button` one place towards the right end of the right-hand group. Returns whether it moved.
    pub fn move_down(&mut self, button: HeaderButton) -> bool {
        match self.neighbour(button, true) {
            Some((at, other)) => {
                self.buttons.swap(at, other);
                true
            }
            None => false,
        }
    }

    /// Sets the double-click option. Returns whether it changed.
    pub fn set_double_click_fullscreen(&mut self, on: bool) -> bool {
        let changed = self.double_click_fullscreen != on;
        self.double_click_fullscreen = on;
        changed
    }

    /// Whether this is exactly the default configuration.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Back to the defaults. Returns whether anything changed.
    pub fn reset(&mut self) -> bool {
        let changed = !self.is_default();
        *self = Self::default();
        changed
    }
}

impl Serialize for PaneHeaderPrefs {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_value().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for PaneHeaderPrefs {
    /// Lenient like [`PaneHeaderPrefs::from_value`]: any value deserializes.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Value::deserialize(deserializer).map(|value| Self::from_value(&value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(prefs: &PaneHeaderPrefs) -> Vec<&'static str> {
        prefs.buttons.iter().map(|(b, _)| b.key()).collect()
    }

    #[test]
    fn the_defaults_show_all_but_the_arrows_and_leave_double_click_off() {
        let d = PaneHeaderPrefs::default();
        assert_eq!(
            keys(&d),
            ["drag_grip", "move_left", "move_up", "move_down", "move_right", "widget_tools", "open_view", "fullscreen", "close"]
        );
        assert!(d.buttons.iter().all(|(b, visible)| *visible != b.is_arrow()), "a header is dragged; the arrows are there to turn on");
        assert!(!d.double_click_fullscreen, "a double-click no longer fills the dock by default");
        assert!(d.is_default());
        assert_eq!(d.visible_right().len(), 4);
        assert_eq!(d.visible_right()[0], HeaderButton::WidgetTools, "the grip is not part of the right-hand group");
    }

    #[test]
    fn ids_round_trip_and_are_snake_case() {
        for b in HeaderButton::ALL {
            assert_eq!(HeaderButton::from_key(b.key()), Some(b));
            assert_eq!(serde_json::to_value(b).unwrap(), json!(b.key()), "the serde name is the saved id");
            assert!(!b.label().is_empty() && !b.description().is_empty());
        }
        assert_eq!(HeaderButton::from_key("teleport"), None);
        let arrows: Vec<_> = HeaderButton::ALL.into_iter().filter(|b| b.is_arrow()).collect();
        assert_eq!(arrows.len(), 4);
        assert_eq!(HeaderButton::MoveDown.arrow(), Some(Direction::Down));
        assert_eq!(HeaderButton::Close.arrow(), None);
    }

    #[test]
    fn serializing_and_parsing_are_inverse() {
        let mut p = PaneHeaderPrefs::default();
        p.set_visible(HeaderButton::MoveUp, false);
        p.move_up(HeaderButton::Close);
        p.set_double_click_fullscreen(true);
        let value = p.to_value();
        assert_eq!(value["double_click_fullscreen"], true);
        assert_eq!(value["buttons"][0], json!({"id": "drag_grip", "visible": true}));
        assert_eq!(value["buttons"][2], json!({"id": "move_up", "visible": false}));
        assert_eq!(PaneHeaderPrefs::from_value(&value), p);
        // Through serde too (the text a settings store keeps).
        let text = serde_json::to_string(&p).unwrap();
        assert_eq!(serde_json::from_str::<PaneHeaderPrefs>(&text).unwrap(), p);
    }

    #[test]
    fn unknown_ids_are_ignored_and_missing_ones_are_appended_with_their_defaults() {
        // A value from an older build: no fullscreen, no close; and one from a newer build: an id we don't know.
        let saved = json!({
            "buttons": [
                {"id": "close", "visible": false},
                {"id": "hologram", "visible": true},
                {"id": "move_left", "visible": false},
            ],
        });
        let p = PaneHeaderPrefs::from_value(&saved);
        assert_eq!(
            keys(&p),
            ["drag_grip", "close", "move_left", "move_up", "move_down", "move_right", "widget_tools", "open_view", "fullscreen"],
            "the saved order stays, the grip is first, the rest follow in the default order"
        );
        assert!(!p.is_visible(HeaderButton::Close) && !p.is_visible(HeaderButton::MoveLeft));
        assert!(p.is_visible(HeaderButton::Fullscreen), "a button the saved value never heard of shows");
        assert!(p.is_visible(HeaderButton::DragGrip));
        assert!(!p.double_click_fullscreen);
    }

    #[test]
    fn repeats_keep_the_first_entry_and_odd_entry_shapes_are_read() {
        let saved = json!({
            "buttons": [
                ["fullscreen", false],
                "open_view",
                {"id": "fullscreen", "visible": true},
                {"id": "close", "visible": "yes"},
                {"id": 7, "visible": true},
                {"visible": true},
                null,
                12,
            ],
            "double_click_fullscreen": true,
        });
        let p = PaneHeaderPrefs::from_value(&saved);
        assert_eq!(p.buttons[1], (HeaderButton::Fullscreen, false), "the first entry of an id wins");
        assert_eq!(p.buttons[2], (HeaderButton::OpenView, true), "a bare id is shown");
        assert_eq!(p.buttons[3], (HeaderButton::Close, true), "a visibility that is not a bool is the default");
        assert!(p.double_click_fullscreen);
        assert_eq!(p.buttons.len(), HeaderButton::ALL.len());
    }

    #[test]
    fn garbage_falls_back_to_the_defaults() {
        for garbage in [json!(null), json!("close"), json!(12), json!(true), json!([]), json!(["close", false])] {
            assert_eq!(PaneHeaderPrefs::from_value(&garbage), PaneHeaderPrefs::default(), "{garbage}");
        }
        // An object with nonsense inside keeps what it can.
        let p = PaneHeaderPrefs::from_value(&json!({"buttons": "many", "double_click_fullscreen": "sure"}));
        assert_eq!(p, PaneHeaderPrefs::default());
        let p = PaneHeaderPrefs::from_value(&json!({"buttons": 5, "double_click_fullscreen": true}));
        assert!(p.double_click_fullscreen && p.buttons == PaneHeaderPrefs::default().buttons);
        // The Deserialize impl never fails either.
        assert_eq!(serde_json::from_value::<PaneHeaderPrefs>(json!(["x"])).unwrap(), PaneHeaderPrefs::default());
    }

    #[test]
    fn the_grip_stays_first_wherever_the_saved_value_put_it() {
        let p = PaneHeaderPrefs::from_value(&json!({"buttons": [{"id": "close"}, {"id": "drag_grip", "visible": false}]}));
        assert_eq!(p.buttons[0], (HeaderButton::DragGrip, false));
        assert_eq!(p.buttons[1].0, HeaderButton::Close);
        assert!(p.buttons[1].1, "a missing visibility is the default");
    }

    #[test]
    fn reordering_moves_within_the_right_hand_group_and_never_the_grip() {
        let mut p = PaneHeaderPrefs::default();
        assert!(!p.can_move_up(HeaderButton::MoveLeft), "the first of the group");
        assert!(!p.can_move_down(HeaderButton::Close), "the last of the group");
        assert!(!p.can_move_up(HeaderButton::DragGrip) && !p.can_move_down(HeaderButton::DragGrip));
        assert!(!p.move_up(HeaderButton::DragGrip) && !p.move_down(HeaderButton::DragGrip));
        assert!(!p.move_up(HeaderButton::MoveLeft), "nothing is before it: the grip is not a neighbour");
        assert!(p.move_up(HeaderButton::Close));
        assert_eq!(keys(&p)[6..], ["open_view", "close", "fullscreen"]);
        assert!(p.move_down(HeaderButton::Close));
        assert!(p.is_default(), "down undoes up");
        assert!(!p.move_down(HeaderButton::Close));
        for _ in 0..20 {
            p.move_up(HeaderButton::Fullscreen);
        }
        assert_eq!(p.visible_right()[0], HeaderButton::Fullscreen);
        assert_eq!(p.buttons[0].0, HeaderButton::DragGrip);
        assert_eq!(p.buttons.len(), 9);
    }

    #[test]
    fn hidden_buttons_keep_their_place_and_leave_the_visible_list() {
        let mut p = PaneHeaderPrefs::default();
        assert!(p.set_visible(HeaderButton::WidgetTools, false));
        assert!(!p.set_visible(HeaderButton::WidgetTools, false), "no change");
        assert_eq!(p.visible_right().len(), 3);
        assert!(!p.visible_right().contains(&HeaderButton::WidgetTools));
        assert_eq!(p.right().count(), 8, "it is still listed, hidden");
        assert!(p.toggle(HeaderButton::WidgetTools), "shown again");
        assert!(p.is_default());
        assert!(!p.toggle(HeaderButton::WidgetTools), "hidden again");
        assert!(p.reset(), "reset brings it back");
        assert!(!p.reset(), "nothing left to reset");
        assert!(p.is_default());
    }

    #[test]
    fn changes_go_onto_other_preferences_and_leave_the_rest_alone() {
        let before = PaneHeaderPrefs::default();
        let mut saved = PaneHeaderPrefs::default();
        saved.set_visible(HeaderButton::MoveUp, false);
        saved.move_up(HeaderButton::Close);
        saved.set_double_click_fullscreen(true);
        assert_eq!(saved.clone().with_changes(&before, &before), saved, "no change, nothing new");

        let mut after = before.clone();
        after.set_visible(HeaderButton::Fullscreen, false);
        let mut want = saved.clone();
        want.set_visible(HeaderButton::Fullscreen, false);
        assert_eq!(saved.clone().with_changes(&before, &after), want);

        // A new order is the person's; what is hidden stays hidden.
        after.move_down(HeaderButton::MoveLeft);
        let got = saved.with_changes(&before, &after);
        assert!(got.buttons.iter().map(|(b, _)| b).eq(after.buttons.iter().map(|(b, _)| b)));
        assert!(!got.is_visible(HeaderButton::MoveUp) && !got.is_visible(HeaderButton::Fullscreen) && got.double_click_fullscreen);
    }

    #[test]
    fn normalizing_fixes_a_hand_made_value() {
        let p = PaneHeaderPrefs {
            buttons: vec![(HeaderButton::Close, false), (HeaderButton::Close, true), (HeaderButton::DragGrip, true)],
            double_click_fullscreen: false,
        }
        .normalized();
        assert_eq!(p.buttons.len(), 9);
        assert_eq!(p.buttons[0].0, HeaderButton::DragGrip);
        assert_eq!(p.buttons[1], (HeaderButton::Close, false), "the first entry wins");
        assert_eq!(p.clone().normalized(), p, "idempotent");
        assert!(p.is_visible(HeaderButton::Fullscreen));
    }
}
