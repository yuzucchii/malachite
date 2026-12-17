//! Default dock layout and validation of persisted layouts (pure, no GPUI).

use mlc_ui_workspace::{Axis, LayoutSnapshot, TreeSnapshot, WidgetSnapshot};
use serde_json::Value;

/// Setting key the layout is persisted under.
pub const LAYOUT_SETTING: &str = "ui.layout";

/// `Sidebar | Chat | Tabs[Agents, Diff, Symbols]`, chat pane active.
pub fn default_layout() -> LayoutSnapshot {
    LayoutSnapshot::new(TreeSnapshot::split(
        Axis::Horizontal,
        vec![
            (0.19, TreeSnapshot::tabs(vec![WidgetSnapshot::kind("sidebar")])),
            (0.53, TreeSnapshot::tabs(vec![WidgetSnapshot::kind("chat")])),
            (
                0.28,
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

/// Parse a persisted layout. Returns `None` (use the default) when the value
/// is not a layout, comes from a newer version, has no widgets, or contains
/// a kind that `is_known` rejects (an old build's widget that no longer exists).
pub fn parse_saved_layout(value: Value, is_known: impl Fn(&str) -> bool) -> Option<LayoutSnapshot> {
    let snap = LayoutSnapshot::from_json(value).ok()?;
    if snap.version > LayoutSnapshot::VERSION {
        return None;
    }
    let kinds = snap.widget_kinds();
    if kinds.is_empty() || !kinds.iter().all(|k| is_known(k)) {
        return None;
    }
    Some(snap.normalized())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const KNOWN: [&str; 7] = ["sidebar", "chat", "agents", "diff", "symbols", "forum", "palette"];

    fn known(k: &str) -> bool {
        KNOWN.contains(&k)
    }

    #[test]
    fn default_layout_shape() {
        let l = default_layout();
        assert_eq!(l.widget_kinds(), vec!["sidebar", "chat", "agents", "diff", "symbols"]);
        let layout = l.to_layout();
        assert_eq!(layout.active_item().map(|w| w.kind.as_str()), Some("chat"));
        assert_eq!(layout.pane_ids().len(), 3);
    }

    #[test]
    fn saved_layout_round_trip() {
        let l = default_layout();
        let back = parse_saved_layout(l.to_json(), known).expect("valid");
        assert_eq!(back.widget_kinds(), l.widget_kinds());
        assert_eq!(back.active_pane, 1);
    }

    #[test]
    fn rejects_bad_layouts() {
        assert!(parse_saved_layout(json!(null), known).is_none());
        assert!(parse_saved_layout(json!("nope"), known).is_none());
        assert!(parse_saved_layout(LayoutSnapshot::default().to_json(), known).is_none());
        let mut v = default_layout().to_json();
        v["version"] = json!(LayoutSnapshot::VERSION + 1);
        assert!(parse_saved_layout(v, known).is_none());
        let unknown = LayoutSnapshot::new(TreeSnapshot::tabs(vec![WidgetSnapshot::kind("gone")]));
        assert!(parse_saved_layout(unknown.to_json(), known).is_none());
    }
}
