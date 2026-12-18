//! Default dock layout and validation of persisted layouts (pure, no GPUI).

use mlc_ui_workspace::{Axis, LayoutSnapshot, TreeSnapshot, WidgetSnapshot};
use serde_json::Value;

/// Setting key the layout is persisted under.
pub const LAYOUT_SETTING: &str = "ui.layout";

/// `Sidebar | Chat | Tabs[Agents, Diff, Symbols, Files, Orchestration]`, chat
/// pane active. Only the first tab of each pane is built; the rest are hidden
/// (dormant) tabs that cost nothing until shown.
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
                    WidgetSnapshot::kind("files"),
                    WidgetSnapshot::kind("orchestration"),
                ]),
            ),
        ],
    ))
    .with_active_pane(1)
}

/// Parse a persisted layout. Tabs whose kind `is_known` rejects (an old
/// build's widget, a deleted KDL widget) are dropped, and panes left empty
/// close; the rest of the layout survives. Returns `None` (use the default)
/// when the value is not a layout, comes from a newer version, or has no
/// widgets left.
pub fn parse_saved_layout(value: Value, is_known: impl Fn(&str) -> bool) -> Option<LayoutSnapshot> {
    let snap = LayoutSnapshot::from_json(value).ok()?;
    if snap.version > LayoutSnapshot::VERSION {
        return None;
    }
    if snap.widget_kinds().iter().all(|k| is_known(k)) {
        let snap = snap.normalized();
        return (!snap.widget_kinds().is_empty()).then_some(snap);
    }
    let mut layout = snap.to_layout();
    while let Some((pane, index)) = layout.find(|w| !is_known(&w.kind)) {
        layout.remove_item(pane, index)?;
    }
    let (root, active) = layout.to_snapshot(Clone::clone);
    let snap = LayoutSnapshot::new(root).with_active_pane(active).normalized();
    (!snap.widget_kinds().is_empty()).then_some(snap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const KNOWN: [&str; 9] = ["sidebar", "chat", "agents", "diff", "symbols", "files", "orchestration", "forum", "palette"];

    fn known(k: &str) -> bool {
        KNOWN.contains(&k)
    }

    #[test]
    fn default_layout_shape() {
        let l = default_layout();
        assert_eq!(l.widget_kinds(), vec!["sidebar", "chat", "agents", "diff", "symbols", "files", "orchestration"]);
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
        let only_unknown = LayoutSnapshot::new(TreeSnapshot::split(
            Axis::Horizontal,
            vec![
                (0.5, TreeSnapshot::tabs(vec![WidgetSnapshot::kind("gone")])),
                (0.5, TreeSnapshot::tabs(vec![WidgetSnapshot::kind("terminal"), WidgetSnapshot::kind("gone")])),
            ],
        ));
        assert!(parse_saved_layout(only_unknown.to_json(), known).is_none());
    }

    #[test]
    fn drops_unknown_kinds_but_keeps_the_rest() {
        // An older build's layout: a `terminal` tab and a pane holding only a removed kind.
        let old = LayoutSnapshot::new(TreeSnapshot::split(
            Axis::Horizontal,
            vec![
                (0.2, TreeSnapshot::tabs(vec![WidgetSnapshot::kind("sidebar")])),
                (0.3, TreeSnapshot::tabs(vec![WidgetSnapshot::kind("gone")])),
                (
                    0.5,
                    TreeSnapshot::tabs(vec![
                        WidgetSnapshot::kind("terminal"),
                        WidgetSnapshot::new("chat", json!({"room": {"channel": "c", "thread": null}})),
                        WidgetSnapshot::kind("diff"),
                    ]),
                ),
            ],
        ))
        .with_active_pane(2);
        let back = parse_saved_layout(old.to_json(), known).expect("the known tabs survive");
        assert_eq!(back.widget_kinds(), vec!["sidebar", "chat", "diff"]);
        let layout = back.to_layout();
        assert_eq!(layout.pane_ids().len(), 2, "the pane left empty closes");
        // Saved state of the surviving tabs is kept.
        assert!(back.root.items().iter().any(|w| w.kind == "chat" && w.state["room"]["channel"] == "c"));
    }

    #[test]
    fn keeps_palette() {
        let docked = LayoutSnapshot::new(TreeSnapshot::split(
            Axis::Horizontal,
            vec![
                (0.5, TreeSnapshot::tabs(vec![WidgetSnapshot::kind("chat")])),
                (0.5, TreeSnapshot::tabs(vec![WidgetSnapshot::kind("palette"), WidgetSnapshot::kind("gone")])),
            ],
        ));
        let back = parse_saved_layout(docked.to_json(), known).expect("valid");
        assert_eq!(back.widget_kinds(), vec!["chat", "palette"]);
    }
}
