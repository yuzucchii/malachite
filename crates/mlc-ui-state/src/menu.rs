//! Context menus: [`Surface`] names what was right-clicked and
//! [`show_menu`] asks the app's [`ContextMenu`] handler to open a menu for it.
//!
//! It lives in the state crate because nav and chat never import each other:
//! both raise menus here and `mlc-ui-app` installs the one handler.

use gpui::{App, Pixels, Point, Window};
use mlc_protocol::{AgentId, CategoryId, ChannelId, MessageId, Room};

/// What a context menu was opened on (the thing actually hit, even when
/// another room is selected).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Surface {
    Workspace,
    Create,
    Tab,
    Editor,
    Layout,
    Providers,
    /// Settings, on the page named by its tab slug or name, any case ("models", "Keys", "agents"); a page the app
    /// does not have opens the first one. Not a menu: chat and nav cannot name the app's pages otherwise.
    Settings(gpui::SharedString),
    /// A code view: (the code or patch text, whether it is a unified diff).
    Code(gpui::SharedString, bool),
    /// Selected text that has no menu of its own.
    Text,
    Project(CategoryId),
    /// A text channel (`thread: None`) or a forum post.
    Room(Room),
    Forum(ChannelId),
    Agent(AgentId),
    Message(Room, MessageId),
    /// A symbol: (name, location `path:line`).
    Symbol(String, String),
    /// A change in the diff inspector's history (the changeset id).
    Change(String),
}

/// Opens the menu for a [`Surface`] at a window position.
pub type MenuHandler = dyn Fn(Surface, Point<Pixels>, &mut Window, &mut App);

/// The app's context-menu handler (a global set by `mlc-ui-app`).
pub struct ContextMenu(pub std::rc::Rc<MenuHandler>);

impl gpui::Global for ContextMenu {}

/// Open the context menu for `target` at `position` (window coordinates).
/// Without an installed [`ContextMenu`] nothing happens and the event keeps
/// propagating.
pub fn show_menu(target: Surface, position: Point<Pixels>, window: &mut Window, cx: &mut App) {
    if let Some(handler) = cx.try_global::<ContextMenu>().map(|menu| menu.0.clone()) {
        cx.stop_propagation();
        handler(target, position, window, cx);
    }
}
