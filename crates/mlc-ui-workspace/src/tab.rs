//! A dock tab: a live widget while it is shown, only `{kind, saved state, tab-strip data}`
//! while it is hidden.
//!
//! Resource discipline: a widget that isn't rendered is discarded entirely (its entity,
//! and with it every subscription and task it owns, is dropped). The [`crate::Dock`]
//! rebuilds it through the [`WidgetRegistry`] from its kind and saved state when the tab
//! is shown again. [`TabId`] is the tab's identity across those rebuilds; the widget's
//! `EntityId` changes every time.

use gpui::{AnyView, App, EntityId, FocusHandle, SharedString, Window};
use serde_json::Value;

use crate::{WidgetControls, WidgetSnapshot};
use crate::widget::{AnyWidget, WidgetRegistry};

/// Stable id of a tab within its dock. Survives the widget being discarded and rebuilt,
/// moves between panes and splits; not persisted (a restored layout gets fresh ids).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TabId(pub u64);

/// Tab-strip data remembered for a discarded widget.
#[derive(Clone, Debug, PartialEq)]
pub struct TabMeta {
    pub title: SharedString,
    pub icon: Option<SharedString>,
    pub closable: bool,
}

#[derive(Debug)]
enum Slot {
    Live(AnyWidget),
    /// `meta` is `None` for a tab that was never shown (restored from a snapshot).
    Dormant { state: Value, meta: Option<TabMeta> },
}

/// One tab of a pane. See the module docs.
#[derive(Debug)]
pub struct Tab {
    id: TabId,
    kind: SharedString,
    slot: Slot,
}

impl Tab {
    pub(crate) fn live(id: TabId, widget: AnyWidget, cx: &App) -> Self {
        Self { id, kind: widget.kind(cx), slot: Slot::Live(widget) }
    }

    pub(crate) fn dormant(id: TabId, snapshot: WidgetSnapshot) -> Self {
        Self { id, kind: snapshot.kind.into(), slot: Slot::Dormant { state: snapshot.state, meta: None } }
    }

    pub fn id(&self) -> TabId {
        self.id
    }

    /// The widget kind (registry key). Same signature as [`AnyWidget::kind`].
    pub fn kind(&self, _cx: &App) -> SharedString {
        self.kind.clone()
    }

    pub fn kind_str(&self) -> &str {
        &self.kind
    }

    /// Whether the widget is alive (true exactly for the active tab of each pane).
    pub fn is_live(&self) -> bool {
        matches!(self.slot, Slot::Live(_))
    }

    /// The live widget, if the tab is shown.
    pub fn widget(&self) -> Option<&AnyWidget> {
        match &self.slot {
            Slot::Live(w) => Some(w),
            Slot::Dormant { .. } => None,
        }
    }

    /// Entity id of the live widget.
    pub fn entity_id(&self) -> Option<EntityId> {
        self.widget().map(|w| w.entity_id())
    }

    fn meta(&self) -> Option<&TabMeta> {
        match &self.slot {
            Slot::Dormant { meta, .. } => meta.as_ref(),
            Slot::Live(_) => None,
        }
    }

    /// Live title, else the title remembered when the widget was discarded, else the
    /// kind's registry label.
    pub fn title(&self, cx: &App) -> SharedString {
        match &self.slot {
            Slot::Live(w) => w.title(cx),
            Slot::Dormant { meta: Some(m), .. } => m.title.clone(),
            Slot::Dormant { meta: None, .. } => cx
                .try_global::<WidgetRegistry>()
                .and_then(|r| r.label(&self.kind))
                .unwrap_or_else(|| self.kind.clone()),
        }
    }

    pub fn icon(&self, cx: &App) -> Option<SharedString> {
        match &self.slot {
            Slot::Live(w) => w.icon(cx),
            Slot::Dormant { meta: Some(m), .. } => m.icon.clone(),
            Slot::Dormant { meta: None, .. } => cx.try_global::<WidgetRegistry>().and_then(|r| r.icon(&self.kind)),
        }
    }

    pub fn closable(&self, cx: &App) -> bool {
        match &self.slot {
            Slot::Live(w) => w.closable(cx),
            Slot::Dormant { .. } => self.meta().is_none_or(|m| m.closable),
        }
    }

    /// The live widget's `save_state`, or the state saved when it was discarded.
    pub fn save_state(&self, cx: &App) -> Value {
        match &self.slot {
            Slot::Live(w) => w.save_state(cx),
            Slot::Dormant { state, .. } => state.clone(),
        }
    }

    pub fn snapshot(&self, cx: &App) -> WidgetSnapshot {
        WidgetSnapshot { kind: self.kind.to_string(), state: self.save_state(cx) }
    }

    pub fn focus_handle(&self, cx: &App) -> Option<FocusHandle> {
        self.widget().and_then(|w| w.focus_handle(cx))
    }

    /// What the live widget puts in the pane header (hidden tabs have nothing there).
    pub fn controls(&self, cx: &App) -> WidgetControls {
        self.widget().map(|w| w.controls(cx)).unwrap_or_default()
    }

    /// The live widget's toolbar (hidden tabs have none; the active tab is always live).
    pub fn toolbar(&self, cx: &App) -> Option<AnyView> {
        self.widget().and_then(|w| w.toolbar(cx))
    }

    /// Drops the widget, keeping its saved state and tab-strip data. Returns the dropped
    /// widget's entity id.
    pub(crate) fn discard(&mut self, cx: &mut App) -> Option<EntityId> {
        let Slot::Live(w) = &self.slot else { return None };
        let id = w.entity_id();
        let meta = TabMeta { title: w.title(cx), icon: w.icon(cx), closable: w.closable(cx) };
        let state = w.save_state(cx);
        if cx.has_global::<WidgetRegistry>() {
            cx.global_mut::<WidgetRegistry>().learn_icon(&self.kind, meta.icon.clone());
        }
        // Replacing the slot drops the last handle the dock holds on the entity.
        self.slot = Slot::Dormant { state, meta: Some(meta) };
        Some(id)
    }

    /// Rebuilds the widget through the registry. Returns true if it was dormant.
    pub(crate) fn materialize(&mut self, window: &mut Window, cx: &mut App) -> bool {
        let Slot::Dormant { state, .. } = &mut self.slot else { return false };
        let state = std::mem::take(state);
        let widget = WidgetRegistry::build(&self.kind, state, window, cx);
        if cx.has_global::<WidgetRegistry>() {
            let icon = widget.icon(cx);
            cx.global_mut::<WidgetRegistry>().learn_icon(&self.kind, icon);
        }
        self.slot = Slot::Live(widget);
        true
    }
}
