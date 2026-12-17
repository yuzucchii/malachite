//! The nav overlay: one global entity that owns the open create dialog and
//! the command palette and renders them (both draw as full-window deferred
//! overlays, so where it sits in the tree does not matter).
//!
//! The app should render [`overlay`] once in its root view. If it does not,
//! the first [`crate::SidebarWidget`] renders it as a fallback.

use crate::dialogs::{CategoryDialog, ChannelDialog, ConfirmDialog, PostDialog, SpawnAgentDialog};
use crate::forms::DialogRequest;
use crate::palette::CommandPalette;
use mlc_protocol::ChannelId;
use gpui::{AnyView, App, AppContext as _, Context, Entity, EntityId, FocusHandle, Focusable as _, Global, IntoElement, Render, Window, div};

/// The dialog currently shown by the overlay.
#[derive(Clone)]
pub enum ActiveDialog {
    Category(Entity<CategoryDialog>),
    Channel(Entity<ChannelDialog>),
    Post(Entity<PostDialog>),
    Spawn(Entity<SpawnAgentDialog>),
    Confirm(Entity<ConfirmDialog>),
}

impl ActiveDialog {
    fn view(&self) -> AnyView {
        match self {
            ActiveDialog::Category(e) => e.clone().into(),
            ActiveDialog::Channel(e) => e.clone().into(),
            ActiveDialog::Post(e) => e.clone().into(),
            ActiveDialog::Spawn(e) => e.clone().into(),
            ActiveDialog::Confirm(e) => e.clone().into(),
        }
    }

    fn focus(&self, cx: &App) -> FocusHandle {
        match self {
            ActiveDialog::Category(e) => e.read(cx).initial_focus(cx),
            ActiveDialog::Channel(e) => e.read(cx).initial_focus(cx),
            ActiveDialog::Post(e) => e.read(cx).initial_focus(cx),
            ActiveDialog::Spawn(e) => e.read(cx).initial_focus(cx),
            ActiveDialog::Confirm(e) => e.read(cx).focus_handle(cx),
        }
    }
}

/// Global overlay state (see module docs).
pub struct NavOverlay {
    dialog: Option<ActiveDialog>,
    palette: Option<Entity<CommandPalette>>,
    pending_focus: Option<FocusHandle>,
    root_hosted: bool,
    fallback_host: Option<EntityId>,
    /// Forum shown by `ForumWidget`s that follow the navigation (set when a
    /// forum row is clicked in the sidebar).
    focused_forum: Option<ChannelId>,
}

struct GlobalNavOverlay(Entity<NavOverlay>);
impl Global for GlobalNavOverlay {}

impl NavOverlay {
    pub fn dialog(&self) -> Option<&ActiveDialog> { self.dialog.as_ref() }
    pub fn palette(&self) -> Option<&Entity<CommandPalette>> { self.palette.as_ref() }
    pub fn is_open(&self) -> bool { self.dialog.is_some() || self.palette.is_some() }
    pub fn focused_forum(&self) -> Option<ChannelId> { self.focused_forum }

    /// Whether the sidebar `host` should render the overlay itself.
    pub(crate) fn claim_fallback(&mut self, host: EntityId) -> bool {
        if self.root_hosted {
            return false;
        }
        match self.fallback_host {
            None => {
                self.fallback_host = Some(host);
                true
            }
            Some(h) => h == host,
        }
    }

    pub(crate) fn release_fallback(&mut self, host: EntityId) {
        if self.fallback_host == Some(host) {
            self.fallback_host = None;
        }
    }
}

impl Render for NavOverlay {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(focus) = self.pending_focus.take() {
            window.defer(cx, move |window, cx| focus.focus(window, cx));
        }
        div()
            .when_some(self.dialog.as_ref().map(ActiveDialog::view), |d, v| d.child(v))
            .when_some(self.palette.clone(), |d, p| d.child(p))
    }
}

use gpui::prelude::FluentBuilder as _;
use gpui::ParentElement as _;

pub(crate) fn overlay_entity(cx: &mut App) -> Entity<NavOverlay> {
    if let Some(g) = cx.try_global::<GlobalNavOverlay>() {
        return g.0.clone();
    }
    let e = cx.new(|_| NavOverlay { dialog: None, palette: None, pending_focus: None, root_hosted: false, fallback_host: None, focused_forum: None });
    cx.set_global(GlobalNavOverlay(e.clone()));
    e
}

/// The overlay entity for the app's root view: render it once
/// (`.child(mlc_ui_nav::overlay(cx))`). Calling this marks the overlay as
/// root-hosted, which turns off the sidebar fallback.
pub fn overlay(cx: &mut App) -> Entity<NavOverlay> {
    let e = overlay_entity(cx);
    e.update(cx, |o, _| o.root_hosted = true);
    e
}

/// Open a create/confirm dialog (replacing any open dialog; closes the palette).
pub fn open_dialog(request: DialogRequest, cx: &mut App) {
    let dialog = match request {
        DialogRequest::NewCategory => ActiveDialog::Category(cx.new(CategoryDialog::new)),
        DialogRequest::NewChannel { category, kind } => ActiveDialog::Channel(cx.new(|cx| ChannelDialog::new(category, kind, cx))),
        DialogRequest::NewPost { forum } => ActiveDialog::Post(cx.new(|cx| PostDialog::new(forum, cx))),
        DialogRequest::SpawnAgent { category, forum } => ActiveDialog::Spawn(cx.new(|cx| SpawnAgentDialog::new(category, forum, cx))),
        DialogRequest::DeleteCategory(_) | DialogRequest::DeleteChannel(_) | DialogRequest::StopAgent(_) => {
            ActiveDialog::Confirm(cx.new(|cx| ConfirmDialog::new(request.clone(), cx)))
        }
    };
    let focus = dialog.focus(cx);
    let ov = overlay_entity(cx);
    ov.update(cx, |o, cx| {
        o.palette = None;
        o.dialog = Some(dialog);
        o.pending_focus = Some(focus);
        cx.notify();
    });
}

/// Close the open dialog, if any.
pub fn close_dialog(cx: &mut App) {
    let ov = overlay_entity(cx);
    ov.update(cx, |o, cx| {
        if o.dialog.take().is_some() {
            cx.notify();
        }
    });
}

/// The open dialog, if any.
pub fn active_dialog(cx: &App) -> Option<ActiveDialog> {
    cx.try_global::<GlobalNavOverlay>().and_then(|g| g.0.read(cx).dialog.clone())
}

/// Open the command palette (fresh query), closing any dialog.
pub fn open_palette(cx: &mut App) {
    let palette = cx.new(|cx| CommandPalette::new(false, cx));
    let focus = palette.read(cx).focus_handle(cx);
    let ov = overlay_entity(cx);
    ov.update(cx, |o, cx| {
        o.dialog = None;
        o.palette = Some(palette);
        o.pending_focus = Some(focus);
        cx.notify();
    });
}

pub fn close_palette(cx: &mut App) {
    let ov = overlay_entity(cx);
    ov.update(cx, |o, cx| {
        if o.palette.take().is_some() {
            cx.notify();
        }
    });
}

/// cmd-k behaviour: open when closed, close when open.
pub fn toggle_palette(cx: &mut App) {
    if is_palette_open(cx) { close_palette(cx) } else { open_palette(cx) }
}

pub fn is_palette_open(cx: &App) -> bool {
    cx.try_global::<GlobalNavOverlay>().is_some_and(|g| g.0.read(cx).palette.is_some())
}

/// Make `forum` the forum shown by following `ForumWidget`s.
pub fn focus_forum(forum: Option<ChannelId>, cx: &mut App) {
    let ov = overlay_entity(cx);
    ov.update(cx, |o, cx| {
        if o.focused_forum != forum {
            o.focused_forum = forum;
            cx.notify();
        }
    });
}

pub fn focused_forum(cx: &App) -> Option<ChannelId> {
    cx.try_global::<GlobalNavOverlay>().and_then(|g| g.0.read(cx).focused_forum)
}
