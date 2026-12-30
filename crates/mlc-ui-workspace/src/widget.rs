//! The `Widget` trait, its type-erased handle `AnyWidget`, the `WidgetRegistry`
//! Global and the placeholder used for unknown kinds.

use std::collections::HashMap;
use std::rc::Rc;

use gpui::{
    AnyView, App, AppContext as _, Context, Entity, EntityId, FocusHandle, Global, IntoElement, ParentElement, Render,
    SharedString, Styled, Window, div,
};
use mlc_ui_theme::ActiveTheme;
use serde_json::Value;

use crate::{WidgetControls, WidgetSnapshot};

/// A dockable view. Implementors are ordinary GPUI views (`Render`) living in an `Entity`.
///
/// Widgets never reference each other; they talk to shared state (e.g. `AppStore`)
/// instead. Everything needed to recreate a widget must be in `save_state`, which is fed
/// back to the factory registered for `kind` on restore.
pub trait Widget: Render {
    /// Stable kind id used as the registry key (e.g. `"chat"`, `"sidebar"`).
    fn kind(&self) -> SharedString;
    /// Tab title. Read on every dock render, so it can change freely.
    fn title(&self, cx: &App) -> SharedString;
    /// Optional unicode glyph shown before the title.
    fn icon(&self, _cx: &App) -> Option<SharedString> {
        None
    }
    /// Serializable state passed to the factory on restore. Default: `null`.
    fn save_state(&self, _cx: &App) -> Value {
        Value::Null
    }
    /// Focus handle to focus when the widget is activated. Default: none (the dock keeps focus).
    fn focus_handle(&self, _cx: &App) -> Option<FocusHandle> {
        None
    }
    /// Whether the tab shows a close button / can be closed by commands. Default: true.
    fn closable(&self, _cx: &App) -> bool {
        true
    }
    /// What the widget puts in the pane header: its context, up to two buttons and its one menu (`controls.rs` says what goes
    /// where). Read on every dock render; a widget that changes it notifies the dock as it does for its title. Default: nothing.
    fn controls(_this: &Entity<Self>, _cx: &App) -> WidgetControls
    where
        Self: Sized,
    {
        WidgetControls::default()
    }
    /// Compact, independently reactive controls beside the active tab. The dock fetches it
    /// from the live widget on every render (it never keeps the view), so hidden tabs have
    /// none. Default: none.
    fn toolbar(&self) -> Option<AnyView> {
        None
    }
    /// A light view the dock draws over the widget, on the same area. The dock caches the widget, and a view that notifies
    /// wakes only the views around it: an animation here moves without the widget being built again for each frame. It
    /// must let events through. Default: none.
    fn overlay(&self) -> Option<AnyView> {
        None
    }
}

#[derive(Clone, Copy)]
struct WidgetVTable {
    kind: fn(&AnyView, &App) -> SharedString,
    title: fn(&AnyView, &App) -> SharedString,
    icon: fn(&AnyView, &App) -> Option<SharedString>,
    save_state: fn(&AnyView, &App) -> Value,
    focus_handle: fn(&AnyView, &App) -> Option<FocusHandle>,
    closable: fn(&AnyView, &App) -> bool,
    controls: fn(&AnyView, &App) -> WidgetControls,
    toolbar: fn(&AnyView, &App) -> Option<AnyView>,
    overlay: fn(&AnyView, &App) -> Option<AnyView>,
}

fn entity<W: Widget>(view: &AnyView) -> Entity<W> {
    match view.clone().downcast::<W>() {
        Ok(entity) => entity,
        Err(_) => unreachable!("AnyWidget vtable always matches its view type"),
    }
}

impl WidgetVTable {
    fn of<W: Widget>() -> Self {
        Self {
            kind: |v, cx| entity::<W>(v).read(cx).kind(),
            title: |v, cx| entity::<W>(v).read(cx).title(cx),
            icon: |v, cx| entity::<W>(v).read(cx).icon(cx),
            save_state: |v, cx| entity::<W>(v).read(cx).save_state(cx),
            focus_handle: |v, cx| entity::<W>(v).read(cx).focus_handle(cx),
            closable: |v, cx| entity::<W>(v).read(cx).closable(cx),
            controls: |v, cx| W::controls(&entity::<W>(v), cx),
            toolbar: |v, cx| entity::<W>(v).read(cx).toolbar(),
            overlay: |v, cx| entity::<W>(v).read(cx).overlay(),
        }
    }
}

/// A type-erased widget: an `AnyView` plus a vtable for the `Widget` methods.
/// Cheap to clone (it's a handle); equality is entity identity.
#[derive(Clone)]
pub struct AnyWidget {
    view: AnyView,
    vtable: WidgetVTable,
}

impl std::fmt::Debug for AnyWidget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnyWidget").field("entity_id", &self.view.entity_id()).finish()
    }
}

impl PartialEq for AnyWidget {
    fn eq(&self, other: &Self) -> bool {
        self.entity_id() == other.entity_id()
    }
}

impl AnyWidget {
    pub fn new<W: Widget>(entity: Entity<W>) -> Self {
        Self { view: entity.into(), vtable: WidgetVTable::of::<W>() }
    }

    pub fn entity_id(&self) -> EntityId {
        self.view.entity_id()
    }

    /// The view to render.
    pub fn view(&self) -> AnyView {
        self.view.clone()
    }

    pub fn kind(&self, cx: &App) -> SharedString {
        (self.vtable.kind)(&self.view, cx)
    }

    pub fn title(&self, cx: &App) -> SharedString {
        (self.vtable.title)(&self.view, cx)
    }

    pub fn icon(&self, cx: &App) -> Option<SharedString> {
        (self.vtable.icon)(&self.view, cx)
    }

    pub fn save_state(&self, cx: &App) -> Value {
        (self.vtable.save_state)(&self.view, cx)
    }

    pub fn focus_handle(&self, cx: &App) -> Option<FocusHandle> {
        (self.vtable.focus_handle)(&self.view, cx)
    }

    pub fn closable(&self, cx: &App) -> bool {
        (self.vtable.closable)(&self.view, cx)
    }

    /// What it puts in the pane header (see [`Widget::controls`]).
    pub fn controls(&self, cx: &App) -> WidgetControls { (self.vtable.controls)(&self.view, cx) }

    /// The widget's tab-strip toolbar (see [`Widget::toolbar`]).
    pub fn toolbar(&self, cx: &App) -> Option<AnyView> {
        (self.vtable.toolbar)(&self.view, cx)
    }

    /// The view drawn over the widget (see [`Widget::overlay`]).
    pub fn overlay(&self, cx: &App) -> Option<AnyView> {
        (self.vtable.overlay)(&self.view, cx)
    }

    /// `{kind, state}` for persistence.
    pub fn snapshot(&self, cx: &App) -> WidgetSnapshot {
        WidgetSnapshot { kind: self.kind(cx).to_string(), state: self.save_state(cx) }
    }

    /// Recover the concrete entity.
    pub fn downcast<W: Widget>(&self) -> Option<Entity<W>> {
        self.view.clone().downcast::<W>().ok()
    }
}

impl<W: Widget> From<Entity<W>> for AnyWidget {
    fn from(entity: Entity<W>) -> Self {
        AnyWidget::new(entity)
    }
}

/// Builds a widget from its saved state (`Value::Null` when opened fresh).
pub type WidgetFactory = Rc<dyn Fn(Value, &mut Window, &mut App) -> AnyWidget>;

/// A registered kind, for "open widget" menus.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WidgetKindInfo {
    pub kind: SharedString,
    pub label: SharedString,
}

/// Static facts about a kind that the dock needs without a live widget (hidden tabs have
/// none). Declared by the crate that registers the kind ([`WidgetRegistry::set_traits`] or
/// [`WidgetRegistry::register_with`]); undeclared kinds get the defaults.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct KindTraits {
    /// Minimum pane size (logical px, tab strip included) at text size ≤ 15; it grows with
    /// larger text. `None`: 200×160.
    pub min_size: Option<(f32, f32)>,
    /// A tool view: two tools sharing a pane collapse into the compact switcher.
    pub tool: bool,
    /// Drawn without the pane card (e.g. the sidebar). It also handles its own tree-row
    /// drops, so `WidgetDrag::View { row: Some(..) }` is not dropped onto it.
    pub frameless: bool,
    /// Not offered by the view launcher (contextual views: sidebar, forum, palette, …).
    pub hidden_from_launcher: bool,
    /// Extra launcher search words.
    pub keywords: SharedString,
    /// The dock keeps a hidden tab's live widget instead of discarding it (the terminal:
    /// discarding it would kill a running command). Such a widget is released only when its
    /// tab is closed or the layout replaced; it stays alive but is not rendered.
    pub keep_alive: bool,
}

/// Global map from widget kind to factory. Install with [`crate::init`]; register with
/// [`register_widget`] or `cx.default_global::<WidgetRegistry>().register(..)`.
#[derive(Default)]
pub struct WidgetRegistry {
    factories: HashMap<SharedString, (SharedString, WidgetFactory)>,
    /// Registration order (for menus).
    order: Vec<SharedString>,
    /// Tab-strip glyph per kind, for tabs whose widget isn't alive (declared with
    /// [`WidgetRegistry::set_icon`] or learned from the first live widget of the kind).
    icons: HashMap<SharedString, SharedString>,
    /// Dock facts per kind (see [`KindTraits`]).
    traits: HashMap<SharedString, KindTraits>,
}

impl Global for WidgetRegistry {}

impl WidgetRegistry {
    /// Registers (or replaces) the factory for `kind`. `label` is shown in menus.
    pub fn register(
        &mut self,
        kind: impl Into<SharedString>,
        label: impl Into<SharedString>,
        factory: impl Fn(Value, &mut Window, &mut App) -> AnyWidget + 'static,
    ) -> &mut Self {
        let kind = kind.into();
        if !self.factories.contains_key(&kind) {
            self.order.push(kind.clone());
        }
        self.factories.insert(kind, (label.into(), Rc::new(factory)));
        self
    }

    /// [`WidgetRegistry::register`] plus [`WidgetRegistry::set_traits`].
    pub fn register_with(
        &mut self,
        kind: impl Into<SharedString>,
        label: impl Into<SharedString>,
        traits: KindTraits,
        factory: impl Fn(Value, &mut Window, &mut App) -> AnyWidget + 'static,
    ) -> &mut Self {
        let kind = kind.into();
        self.register(kind.clone(), label, factory);
        self.set_traits(kind, traits)
    }

    pub fn contains(&self, kind: &str) -> bool {
        self.factories.contains_key(kind)
    }

    pub fn factory(&self, kind: &str) -> Option<WidgetFactory> {
        self.factories.get(kind).map(|(_, f)| f.clone())
    }

    pub fn label(&self, kind: &str) -> Option<SharedString> {
        self.factories.get(kind).map(|(l, _)| l.clone())
    }

    /// Declares the tab glyph shown for `kind` while none of its widgets is alive
    /// (e.g. a hidden tab restored from a saved layout). Optional: the dock also learns it
    /// from the first live widget of the kind.
    pub fn set_icon(&mut self, kind: impl Into<SharedString>, icon: impl Into<SharedString>) -> &mut Self {
        self.icons.insert(kind.into(), icon.into());
        self
    }

    /// Tab glyph for `kind` (see [`WidgetRegistry::set_icon`]).
    pub fn icon(&self, kind: &str) -> Option<SharedString> {
        self.icons.get(kind).cloned()
    }

    /// Declares the dock facts for `kind` (minimum size, tool/frameless, launcher
    /// visibility, search words). Replaces earlier traits; independent of registration order.
    pub fn set_traits(&mut self, kind: impl Into<SharedString>, traits: KindTraits) -> &mut Self {
        self.traits.insert(kind.into(), traits);
        self
    }

    /// The traits declared for `kind`, or the defaults.
    pub fn traits(&self, kind: &str) -> KindTraits {
        self.traits.get(kind).cloned().unwrap_or_default()
    }

    pub(crate) fn traits_ref(&self, kind: &str) -> Option<&KindTraits> {
        self.traits.get(kind)
    }

    /// Records the icon of a live widget of `kind` unless one was declared.
    pub(crate) fn learn_icon(&mut self, kind: &SharedString, icon: Option<SharedString>) {
        if let Some(icon) = icon
            && !self.icons.contains_key(kind)
        {
            self.icons.insert(kind.clone(), icon);
        }
    }

    /// Registered kinds in registration order.
    pub fn kinds(&self) -> Vec<WidgetKindInfo> {
        self.order
            .iter()
            .filter_map(|k| self.factories.get(k).map(|(label, _)| WidgetKindInfo { kind: k.clone(), label: label.clone() }))
            .collect()
    }

    /// Builds a widget of `kind` through the global registry. Unknown kinds (or a missing
    /// registry) produce a [`PlaceholderWidget`] that preserves `kind` and `state`, so a
    /// layout saved by a newer build round-trips unchanged.
    pub fn build(kind: &str, state: Value, window: &mut Window, cx: &mut App) -> AnyWidget {
        let factory = cx.try_global::<WidgetRegistry>().and_then(|r| r.factory(kind));
        match factory {
            Some(f) => f(state, window, cx),
            None => PlaceholderWidget::build(kind, state, cx),
        }
    }

    /// Builds from a snapshot (see [`WidgetRegistry::build`]).
    pub fn build_snapshot(snapshot: WidgetSnapshot, window: &mut Window, cx: &mut App) -> AnyWidget {
        Self::build(&snapshot.kind, snapshot.state, window, cx)
    }
}

/// Registers a widget kind in the global registry (creating the registry if needed).
pub fn register_widget(
    cx: &mut App,
    kind: impl Into<SharedString>,
    label: impl Into<SharedString>,
    factory: impl Fn(Value, &mut Window, &mut App) -> AnyWidget + 'static,
) {
    cx.default_global::<WidgetRegistry>().register(kind, label, factory);
}

/// Stand-in for a widget whose kind isn't registered. Keeps the original kind and state
/// so saving the layout again loses nothing.
pub struct PlaceholderWidget {
    kind: SharedString,
    state: Value,
}

impl PlaceholderWidget {
    pub fn new(kind: impl Into<SharedString>, state: Value) -> Self {
        Self { kind: kind.into(), state }
    }

    pub fn build(kind: &str, state: Value, cx: &mut App) -> AnyWidget {
        let kind = SharedString::from(kind.to_string());
        AnyWidget::new(cx.new(|_| PlaceholderWidget::new(kind, state)))
    }
}

impl Widget for PlaceholderWidget {
    fn kind(&self) -> SharedString {
        self.kind.clone()
    }

    fn title(&self, _cx: &App) -> SharedString {
        format!("{} (unavailable)", self.kind).into()
    }

    fn icon(&self, _cx: &App) -> Option<SharedString> {
        Some("?".into())
    }

    fn save_state(&self, _cx: &App) -> Value {
        self.state.clone()
    }
}

impl Render for PlaceholderWidget {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(t.metrics.gap)
            .bg(t.colors.background)
            .text_color(t.colors.text_muted)
            .text_size(t.metrics.text_base)
            .child(format!("Unknown widget kind \u{201c}{}\u{201d}", self.kind))
            .child(
                div()
                    .text_size(t.metrics.text_sm)
                    .text_color(t.colors.text_faint)
                    .child("Its state is kept and will be restored once the kind is registered."),
            )
    }
}
