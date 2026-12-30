//! Context menus: one popup for every [`Surface`] (opened through the
//! `ContextMenu` / `ControlMenu` globals, the dock's tab menu, the titlebar
//! and Shift+F10), its keyboard handling, and the commands its rows run.
//! Every row acts through `AppStore` (and nav dialogs); rows the source
//! cannot do are not offered (`can_rename`, `can_remove`, `can_replicate`, …).
//!
//! Keyboard-opened menus (Shift+F10, the Menu key) are anchored to the focused
//! element, never to the pointer: rows anchor under themselves (like the nav
//! lists), and the root fallback anchors in the focused region
//! ([`MalachiteRoot::keyboard_anchor`]). Mouse-opened menus open at the pointer.
use std::cell::Cell;
use std::rc::Rc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Action, Anchor, AnchoredPositionMode, AnyElement, App, Bounds, ClipboardItem, Context, FocusHandle,
    InteractiveElement as _, IntoElement, KeyDownEvent, MouseMoveEvent, ParentElement as _, Pixels, Point,
    ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _, Window, anchored, deferred, div, point, px, size,
};
use mlc_protocol::{AgentId, AgentState, CategoryId, ChannelKind, Room};
use mlc_ui_kit::{ScrollExt as _, icons as ic, input};
use mlc_ui_nav::{DialogRequest, open_dialog, open_palette};
use mlc_ui_state::{ManageAction, Surface};
use mlc_ui_theme::{ActiveTheme as _, keys};
use mlc_ui_workspace::{Axis, Direction, Node, PaneId, TabId, WidgetSnapshot};

use super::{MalachiteRoot, settings::Page};

// Declared here (not in `app.rs`) so the transparency settings stay inside this package; the file is
// `app/blur_settings.rs`. `app.rs` calls `chrome::blur_settings::load` once per root.
#[path = "blur_settings.rs"]
pub(super) mod blur_settings;

/// Shift+F10 or the Menu key, without other modifiers: open the focused
/// element's context menu (the same keys as `mlc-ui-nav`'s lists and
/// `mlc-ui-kit`'s text input).
pub(super) fn context_key(ev: &KeyDownEvent) -> bool {
    let m = ev.keystroke.modifiers;
    !m.alt
        && !m.control
        && !m.platform
        && !m.function
        && matches!((m.shift, ev.keystroke.key.as_str()), (true, "f10") | (false, "contextmenu" | "menu"))
}

/// Bounds captured while the root lays out, for anchoring keyboard-opened
/// menus (`on_children_prepainted`, like the chat composer's anchors).
#[derive(Default)]
pub(super) struct MenuAnchors {
    /// The dock's area (between the titlebar and the status bar).
    pub dock: Rc<Cell<Option<Bounds<Pixels>>>>,
}

/// How far into the focused region a keyboard-opened root menu opens.
const ANCHOR_INSET: f32 = 16.;

/// Window bounds of `pane` in a dock laid out in `area`, from the split
/// fractions. Dividers (5 px) and panes held at their minimum size are
/// ignored: close enough to anchor a menu inside the pane.
fn pane_bounds<T>(node: &Node<T>, area: Bounds<Pixels>, pane: PaneId) -> Option<Bounds<Pixels>> {
    match node {
        Node::Tabs(tabs) => (tabs.id == pane).then_some(area),
        Node::Split(split) => {
            let horizontal = split.axis == Axis::Horizontal;
            let mut start = if horizontal { area.left() } else { area.top() };
            for (child, fraction) in split.children.iter().zip(&split.sizes) {
                let rect = if horizontal {
                    let width = area.size.width * *fraction;
                    Bounds::new(point(start, area.top()), size(width, area.size.height))
                } else {
                    let height = area.size.height * *fraction;
                    Bounds::new(point(area.left(), start), size(area.size.width, height))
                };
                if let Some(found) = pane_bounds(child, rect, pane) {
                    return Some(found);
                }
                start += if horizontal { rect.size.width } else { rect.size.height };
            }
            None
        }
    }
}

/// What a menu row does.
#[derive(Clone, Debug)]
pub(super) enum Command {
    Dialog(DialogRequest),
    /// Open the palette.
    Jump,
    /// Open the dock's view launcher.
    Catalog,
    Navigate(bool),
    PinProject(CategoryId),
    Copy(String),
    /// A text-editing action on the focused input (`Undo`, `Cut`, …).
    Edit(&'static str),
    /// Reveal a widget kind.
    Show(&'static str),
    /// Show a project view pinned to a project.
    Inspect(&'static str, CategoryId),
    /// Open the terminal in a project.
    Terminal(CategoryId),
    /// Show a project's gallery, filtered to one agent's images when given.
    Images(CategoryId, Option<AgentId>),
    /// Show an agent's skills shelf.
    Skills(mlc_protocol::AgentId),
    Select(Room),
    /// Copy the menu's target next to it (`AppStore::replicate`).
    Replicate { history: bool },
    /// Copy a project into another folder (asks for the folder).
    CloneProject { id: CategoryId, history: bool },
    Duplicate(TabId),
    OpenBeside(TabId),
    /// Open a chat pinned to a room, split to the right.
    Pinned(Room),
    Reset,
    /// Open the dock's header editor under the header of the tab's pane.
    CustomizeHeader(TabId),
    CloseTab(TabId),
    CloseGroup(PaneId),
    Parallel,
    Settings,
    /// Show the KDL widget folder in the file manager.
    WidgetFolder,
    /// Hire a fired agent back.
    Rehire(AgentId),
}

/// A menu row: icon, label, shortcut label, command.
#[derive(Clone)]
struct Entry(&'static str, &'static str, String, Command);

impl Entry {
    fn new(icon: &'static str, label: &'static str, command: Command) -> Self {
        Entry(icon, label, String::new(), command)
    }
    fn key(mut self, spec: &str) -> Self {
        self.2 = keys::label(spec);
        self
    }
    fn is_destructive(&self) -> bool {
        self.0 == ic::TRASH
    }
    /// Its section in the menu of a project, channel, post or agent: go somewhere, make something, copy, change, end.
    fn section(&self) -> u8 {
        use DialogRequest as D;
        match &self.3 {
            _ if self.is_destructive() => 4,
            Command::Dialog(D::StopAgent(_) | D::FireAgent(_) | D::ClearRoom(_)) => 4,
            Command::Dialog(D::Rename(_) | D::EditAgent(_) | D::ChannelIcon(_)) | Command::PinProject(_) | Command::Rehire(_) => 3,
            Command::Copy(_) | Command::Replicate { .. } | Command::CloneProject { .. } => 2,
            Command::Dialog(_) => 1,
            _ => 0,
        }
    }
}

/// Whether the menu of `target` is ordered by [`Entry::section`]: these have the most commands.
fn has_sections(target: &Surface) -> bool {
    matches!(target, Surface::Project(_) | Surface::Room(_) | Surface::Forum(_) | Surface::Agent(_))
}

/// The open context menu.
pub(super) struct Popup {
    target: Surface,
    /// The tab a tab menu was opened on.
    tab: Option<TabId>,
    position: Point<Pixels>,
    previous: Option<FocusHandle>,
    title: String,
    rows: Vec<Entry>,
    cursor: usize,
    scroll: ScrollHandle,
}

const BACK_KEY: &str = if cfg!(target_os = "macos") { "cmd-[" } else { "alt-left" };
const FORWARD_KEY: &str = if cfg!(target_os = "macos") { "cmd-]" } else { "alt-right" };

impl MalachiteRoot {
    /// Open the context menu for `target` at `pos` (window coordinates).
    pub(super) fn popup(&mut self, target: Surface, pos: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let tab = matches!(target, Surface::Tab).then(|| self.dock.read(cx).active_tab()).flatten();
        self.popup_for(target, tab, pos, window, cx);
    }

    /// Where a root menu opened from the keyboard goes (Shift+F10 / the Menu
    /// key that no widget took): just inside the focused region's top-left
    /// corner, i.e. the dock's active pane (the whole dock before its first
    /// layout; a focused terminal is a pane like any other). Never the
    /// pointer, which may be anywhere.
    pub(super) fn keyboard_anchor(&self, window: &Window, cx: &App) -> Point<Pixels> {
        let inset = |b: Bounds<Pixels>| point(b.left() + px(ANCHOR_INSET), b.top() + px(ANCHOR_INSET));
        if let Some(area) = self.anchors.dock.get() {
            let layout = self.dock.read(cx).layout();
            return inset(pane_bounds(layout.root(), area, layout.active_pane()).unwrap_or(area));
        }
        let viewport = window.viewport_size();
        point(viewport.width / 2., viewport.height / 3.)
    }

    /// The dock's tab menu (right-click on a tab; the tab is already active).
    pub(super) fn open_tab_menu(&mut self, tab: TabId, pos: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        self.popup_for(Surface::Tab, Some(tab), pos, window, cx);
    }

    fn popup_for(&mut self, target: Surface, tab: Option<TabId>, pos: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        match target {
            Surface::Providers => return self.open_settings(Page::Providers, window, cx),
            Surface::Layout => return self.open_settings(Page::Layout, window, cx),
            Surface::Settings(page) => return self.open_settings(Page::named(&page), window, cx),
            _ => {}
        }
        let (title, mut rows) = self.menu_rows(&target, tab, cx);
        if matches!(target, Surface::Message(..) | Surface::Code(..) | Surface::Text) && mlc_ui_kit::select::has_selection(window, cx) {
            rows.insert(0, Entry::new(ic::COPY, "Copy", Command::Edit("Copy")).key("secondary-c"));
        }
        if rows.is_empty() {
            return;
        }
        let previous = self.popup.take().and_then(|menu| menu.previous).or_else(|| window.focused(cx));
        let pos = match target {
            Surface::Create => {
                let t = cx.theme();
                point(window.viewport_size().width - px(20.) - t.metrics.control_height(), t.metrics.caption_height() + px(3.))
            }
            _ => pos,
        };
        self.popup = Some(Popup { target, tab, title, position: pos, rows, cursor: 0, scroll: ScrollHandle::new(), previous });
        window.focus(&self.menu_focus, cx);
        self.chrome_changed(cx);
        cx.notify();
    }

    fn menu_rows(&self, target: &Surface, tab: Option<TabId>, cx: &Context<Self>) -> (String, Vec<Entry>) {
        use Command::*;
        let store = self.store.read(cx);
        let s = &**store;
        let category = match target {
            Surface::Project(id) => Some(*id),
            Surface::Room(r) | Surface::Message(r, _) => s.category_of_room(*r),
            Surface::Agent(id) => s.agents.get(id).map(|a| a.category),
            Surface::Forum(id) => s.channel(*id).map(|ch| ch.category),
            _ => s.selected_category.or_else(|| s.categories.first().map(|c| c.id)),
        };
        let new_agent =
            Entry::new(ic::SPARK, "New agent…", Dialog(DialogRequest::SpawnAgent { category, forum: None })).key("secondary-n");
        let new_project = Entry::new(ic::ADD_FOLDER, "Add project…", Dialog(DialogRequest::NewCategory)).key("secondary-shift-n");
        let mut rows = Vec::new();
        let mut title = "Workspace".to_owned();
        let mut subject = None;
        match target {
            Surface::Project(id) => {
                let Some(cat) = s.category(*id) else { return (title, rows) };
                title = cat.name.clone();
                // An mlcd without the file calls offers no "Browse files" here;
                // the Files view itself (View menu, palette, launcher) says why.
                if s.can(ManageAction::ListFiles) {
                    rows.push(Entry::new(ic::FOLDER_OPEN, "Browse files", Inspect("files", *id)));
                }
                rows.push(Entry::new(ic::TERMINAL, "Open terminal", Terminal(*id)));
                rows.push(Entry::new(ic::PROCESS_TREE, "Orchestrate agents", Inspect("orchestration", *id)));
                rows.push(Entry::new(ic::SYMBOL, "Browse symbols", Inspect("symbols", *id)));
                rows.push(Entry::new(ic::IMAGE, "Show images", Images(*id, None)));
                rows.push(Entry::new(ic::ROBOT, "Project agents", Inspect("agents", *id)));
                if let Some(sidebar) =
                    self.dock.read(cx).find_widget_by_kind("sidebar", cx).and_then(|v| v.downcast::<mlc_ui_nav::SidebarWidget>())
                {
                    let pinned = sidebar.read(cx).is_pinned(*id);
                    rows.push(Entry::new(
                        if pinned { ic::UNPIN } else { ic::PIN },
                        if pinned { "Unpin project" } else { "Pin project" },
                        PinProject(*id),
                    ));
                }
                if store.can_clone_project(false) {
                    rows.push(Entry::new(ic::COPY, "Clone project…", CloneProject { id: *id, history: false }));
                }
                if store.can_clone_project(true) {
                    rows.push(Entry::new(ic::FORK, "Fork project with history…", CloneProject { id: *id, history: true }));
                }
                rows.push(Entry::new(ic::FOLDER, "Copy project path", Copy(mlc_ui_state::local_path(&cat.root).display().to_string())));
            }
            Surface::Room(r) => {
                if s.channel(r.channel).is_none() {
                    return (title, rows);
                }
                title = s.room_title(*r);
                subject = Some(*r);
                if store.can_replicate(target, false) {
                    rows.push(Entry::new(ic::COPY, if r.thread.is_some() { "Clone post" } else { "Clone channel" }, Replicate { history: false }));
                }
                if store.can_replicate(target, true) {
                    rows.push(Entry::new(ic::FORK, "Fork conversation", Replicate { history: true }));
                }
            }
            Surface::Agent(id) => {
                let Some(a) = s.agents.get(id) else { return (title, rows) };
                title = a.spec.name.clone();
                if store.can_replicate(target, false) {
                    rows.push(Entry::new(ic::COPY, "Clone agent", Replicate { history: false }));
                }
                if store.can_replicate(target, true) {
                    rows.push(Entry::new(ic::FORK, "Fork with conversation", Replicate { history: true }));
                }
                if !a.branch.is_empty() {
                    rows.push(Entry::new(ic::BRANCH, "Copy branch", Copy(a.branch.clone())));
                }
                if store.skills_available() {
                    rows.push(Entry::new(super::skills::ICON, "Skills…", Skills(*id)));
                }
                rows.push(Entry::new(ic::IMAGE, "Show images", Images(a.category, Some(*id))));
                if a.meta.fired.is_some() {
                    rows.push(Entry::new(ic::UNDO, "Rehire", Rehire(*id)));
                } else {
                    rows.push(Entry::new(ic::SLIDERS, "Model and tuning…", Dialog(DialogRequest::EditAgent(*id))));
                    rows.push(Entry::new(ic::FIRE_AGENT, "Let go…", Dialog(DialogRequest::FireAgent(*id))));
                }
                subject = Some(a.room);
            }
            Surface::Message(r, id) => {
                title = "Message".into();
                if let Some(m) = s.message(*r, *id) {
                    let text = m.text();
                    if !text.is_empty() {
                        rows.push(Entry::new(ic::COPY, "Copy message", Copy(text)));
                    }
                }
                if store.can_replicate(target, true) {
                    rows.push(Entry::new(ic::FORK, "Fork from here", Replicate { history: true }));
                }
                subject = Some(*r);
            }
            Surface::Forum(id) => {
                let Some(ch) = s.channel(*id) else { return (title, rows) };
                title = ch.name.clone();
                rows.push(Entry::new(ic::PLUS, "New post…", Dialog(DialogRequest::NewPost { forum: *id })));
                rows.push(Entry::new(ic::AGENT, "New agent in post…", Dialog(DialogRequest::SpawnAgent { category, forum: Some(*id) })));
                if store.can_replicate(target, false) {
                    rows.push(Entry::new(ic::COPY, "Clone forum", Replicate { history: false }));
                }
                if store.can_replicate(target, true) {
                    rows.push(Entry::new(ic::FORK, "Fork with posts", Replicate { history: true }));
                }
            }
            Surface::Code(text, diff) => {
                title = if *diff { "Patch" } else { "Code" }.into();
                rows.push(Entry::new(ic::COPY, if *diff { "Copy patch" } else { "Copy code" }, Copy(text.to_string())));
                if *diff {
                    let added = added_lines(text);
                    if !added.is_empty() {
                        rows.push(Entry::new(ic::PLUS, "Copy added lines", Copy(added)));
                    }
                    rows.push(Entry::new(ic::DIFF, "Show changes", Show("diff")));
                }
                rows.push(Entry::new(ic::SYMBOL, "Find symbol", Show("symbols")));
            }
            Surface::Text => {
                title = "Text".into();
                rows.push(Entry::new(ic::SELECT, "Select all", Edit("Select all")).key("secondary-a"));
            }
            Surface::Editor => {
                title = "Edit".into();
                for (icon, name, key) in [
                    (ic::UNDO, "Undo", "secondary-z"),
                    (ic::REDO, "Redo", "secondary-shift-z"),
                    (ic::CUT, "Cut", "secondary-x"),
                    (ic::COPY, "Copy", "secondary-c"),
                    (ic::PASTE, "Paste", "secondary-v"),
                    (ic::SELECT, "Select all", "secondary-a"),
                ] {
                    rows.push(Entry::new(icon, name, Edit(name)).key(key));
                }
            }
            Surface::Symbol(name, path) => {
                title = name.clone();
                rows.push(Entry::new(ic::SYMBOL, "Copy symbol", Copy(name.clone())));
                rows.push(Entry::new(ic::FILE, "Copy location", Copy(path.clone())));
                rows.push(Entry::new(ic::DIFF, "Show changes", Show("diff")));
            }
            Surface::Change(id) => {
                // The diff inspector's history rows carry the changeset id.
                title = "Changes".into();
                rows.push(Entry::new(ic::COMMIT, "Copy revision", Copy(id.clone())));
                rows.push(Entry::new(ic::SYMBOL, "Find symbol", Show("symbols")));
            }
            Surface::Create => title = "Quick create".into(),
            Surface::Tab => title = "View".into(),
            Surface::Providers | Surface::Layout | Surface::Settings(_) => {}
            Surface::Workspace => {
                rows.push(Entry::new(ic::SEARCH, "Jump to…", Jump).key("secondary-k"));
                for (forward, icon, label, key) in
                    [(false, ic::CHEVRON_LEFT, "Back", BACK_KEY), (true, ic::CHEVRON_RIGHT, "Forward", FORWARD_KEY)]
                {
                    if self.destination(forward, cx).is_some() {
                        rows.push(Entry::new(icon, label, Navigate(forward)).key(key));
                    }
                }
                if let Some(r) = s.selected_room {
                    rows.push(Entry::new(ic::SPLIT_H, "Open chat beside", Pinned(r)));
                }
                rows.push(Entry::new(ic::PROCESSES, "Processes", Show("processes")));
                rows.push(Entry::new(ic::DAEMON, "Daemons", Show("daemons")));
                if mlc_ui_kdl::KdlLibrary::try_global(cx).is_some() {
                    rows.push(Entry::new(ic::FOLDER_OPEN, "Open widget folder", WidgetFolder));
                }
            }
        }
        if let Some(r) = subject {
            rows.push(Entry::new(ic::CHAT, "Open conversation", Select(r)));
            rows.push(Entry::new(ic::SPLIT_H, "Open beside", Pinned(r)));
            rows.push(Entry::new(ic::HASH, "Copy room name", Copy(s.room_title(r))));
        }
        if matches!(target, Surface::Project(_) | Surface::Room(_) | Surface::Forum(_) | Surface::Agent(_)) && store.can_rename(target) {
            rows.push(Entry::new(ic::PENCIL, "Rename…", Dialog(DialogRequest::Rename(target.clone()))).key("f2"));
        }
        // Text channels only (forums keep their icon); hidden when this mlcd can't change it.
        if let Surface::Room(room) = target
            && room.thread.is_none()
            && store.can_set_channel_icon(room.channel)
        {
            rows.push(Entry::new(ic::SHAPES, "Change icon…", Dialog(DialogRequest::ChannelIcon(room.channel))));
        }
        if matches!(target, Surface::Create | Surface::Workspace | Surface::Project(_) | Surface::Room(_)) {
            rows.push(new_agent);
        }
        if matches!(target, Surface::Create | Surface::Workspace | Surface::Project(_)) {
            if let Some(cat) = category {
                rows.push(Entry::new(ic::HASH, "New channel…", Dialog(DialogRequest::NewChannel { category: cat, kind: ChannelKind::Text })));
                rows.push(Entry::new(ic::FORUM, "New forum…", Dialog(DialogRequest::NewChannel { category: cat, kind: ChannelKind::Forum })));
            }
            if !matches!(target, Surface::Project(_)) {
                rows.push(new_project);
            }
        }
        if matches!(target, Surface::Create | Surface::Workspace | Surface::Tab) {
            rows.push(Entry::new(ic::LAYOUT, "Open view…", Catalog).key("secondary-t"));
        }
        if let Surface::Room(room) = target
            && s.can(ManageAction::ClearRoom)
        {
            rows.push(Entry::new(ic::UNDO, "Clear conversation…", Dialog(DialogRequest::ClearRoom(*room))));
        }
        let can_remove = store.can_remove(target);
        let remove = |label| Entry::new(ic::TRASH, label, Dialog(DialogRequest::Remove(target.clone())));
        match target {
            Surface::Message(..) if can_remove => rows.push(remove("Delete message…")),
            Surface::Room(r) if r.thread.is_some() && can_remove => rows.push(remove("Delete post…")),
            Surface::Room(r) if can_remove => {
                rows.push(Entry::new(ic::TRASH, "Delete channel…", Dialog(DialogRequest::DeleteChannel(r.channel))))
            }
            Surface::Agent(id) => {
                if s.agents.get(id).is_some_and(|a| a.state != AgentState::Stopped) {
                    rows.push(Entry::new(ic::STOP, "Stop agent…", Dialog(DialogRequest::StopAgent(*id))));
                }
                if can_remove {
                    rows.push(remove("Remove agent…"));
                }
            }
            Surface::Project(id) if can_remove => {
                rows.push(Entry::new(ic::TRASH, "Delete project…", Dialog(DialogRequest::DeleteCategory(*id))))
            }
            Surface::Forum(id) if can_remove => rows.push(Entry::new(ic::TRASH, "Delete forum…", Dialog(DialogRequest::DeleteChannel(*id)))),
            _ => {}
        }
        if let (Surface::Tab, Some(tab)) = (target, tab) {
            let dock = self.dock.read(cx);
            rows.push(Entry::new(ic::COPY, "Duplicate view", Duplicate(tab)));
            rows.push(Entry::new(ic::SPLIT_H, "Open beside", OpenBeside(tab)));
            rows.push(Entry::new(ic::LAYOUT, "Parallel chats", Parallel));
            rows.push(Entry::new(ic::REFRESH, "Reset layout", Reset));
            rows.push(Entry::new(ic::SLIDERS, "Customize header…", CustomizeHeader(tab)));
            if dock.tab(tab).is_some_and(|t| t.closable(cx)) {
                rows.push(Entry::new(ic::CLOSE, "Close view", CloseTab(tab)).key("secondary-w"));
            }
            if let Some((pane, _)) = dock.locate_tab(tab)
                && dock.layout().pane(pane).is_some_and(|tabs| tabs.items.len() > 1 && tabs.items.iter().all(|t| t.closable(cx)))
            {
                rows.push(Entry::new(ic::LAYOUT, "Close group", CloseGroup(pane)));
            }
        }
        if matches!(target, Surface::Workspace) {
            rows.push(Entry::new(ic::GEAR, "Settings…", Settings).key("secondary-,"));
        }
        if has_sections(target) {
            rows.sort_by_key(Entry::section);
        }
        (title, rows)
    }

    /// Close the context menu (focus returns where it was).
    pub(super) fn dismiss_popup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(menu) = self.popup.take() {
            if let Some(prev) = menu.previous {
                window.focus(&prev, cx);
            }
            self.chrome_changed(cx);
            cx.notify();
        }
    }

    fn execute(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = &self.popup else { return };
        let target = menu.target.clone();
        let Some(Entry(_, _, _, cmd)) = menu.rows.get(ix).cloned() else { return };
        self.dismiss_popup(window, cx);
        self.run_command(cmd, target, window, cx);
    }

    pub(super) fn run_command(&mut self, cmd: Command, target: Surface, window: &mut Window, cx: &mut Context<Self>) {
        use Command::*;
        match cmd {
            Dialog(request) => open_dialog(request, cx),
            Rehire(agent) => mlc_ui_nav::rehire(agent, cx),
            Jump => open_palette(cx),
            PinProject(id) => {
                if let Some(sidebar) =
                    self.dock.read(cx).find_widget_by_kind("sidebar", cx).and_then(|v| v.downcast::<mlc_ui_nav::SidebarWidget>())
                {
                    sidebar.update(cx, |s, cx| s.toggle_pin(id, cx));
                }
            }
            Copy(text) => cx.write_to_clipboard(ClipboardItem::new_string(text)),
            Edit(name) => {
                let action: Box<dyn Action> = match name {
                    "Copy" => Box::new(input::Copy),
                    "Cut" => Box::new(input::Cut),
                    "Paste" => Box::new(input::Paste),
                    "Undo" => Box::new(input::Undo),
                    "Redo" => Box::new(input::Redo),
                    _ => Box::new(input::SelectAll),
                };
                window.dispatch_action(action, cx);
            }
            // Rows are built when the menu opens; the source's capabilities can
            // change while it is open (the connect-time probe answering), so
            // fork rows check again before they run.
            Replicate { history } if !self.store.read(cx).can_replicate(&target, history) => {
                tracing::debug!("not copying {target:?}: the source cannot (history: {history})");
            }
            CloneProject { history, .. } if !self.store.read(cx).can_clone_project(history) => {
                tracing::debug!("not cloning the project: the source cannot (history: {history})");
            }
            Replicate { history } => {
                // Selecting the copy reveals it; request errors show in the status bar.
                let task = self.store.update(cx, |s, cx| s.replicate(&target, history, cx));
                cx.spawn(async move |_, _| {
                    if let Err(e) = task.await {
                        tracing::warn!("copy failed: {e}");
                    }
                })
                .detach();
            }
            CloneProject { id, history } => self.open_clone_dialog(id, history, window, cx),
            Select(room) => self.store.update(cx, |s, cx| s.select_room(Some(room), cx)),
            Terminal(category) => self.open_terminal(Some((category, String::new())), window, cx),
            Skills(agent) => self.open_skills(agent, window, cx),
            Inspect(kind, category) => self.inspect(kind, category, window, cx),
            Images(category, agent) => self.show_images(category, agent, window, cx),
            Catalog => self.dock.update(cx, |d, cx| d.open_launcher(window, cx)),
            Navigate(forward) => self.navigate(forward, window, cx),
            Show(kind) => self.focus_kind(kind, window, cx),
            Duplicate(tab) => {
                self.dock.update(cx, |d, cx| d.duplicate_tab(tab, None, window, cx));
            }
            OpenBeside(tab) => {
                self.dock.update(cx, |d, cx| d.duplicate_tab(tab, Some(Direction::Right), window, cx));
            }
            Pinned(room) => {
                let snapshot = WidgetSnapshot::new(mlc_ui_chat::CHAT_KIND, serde_json::json!({ "room": room }));
                self.dock.update(cx, |d, cx| d.open_snapshot_placed(snapshot, None, Some(Direction::Right), window, cx));
            }
            Reset => self.reset_layout(window, cx),
            CustomizeHeader(tab) => self.customize_header(tab, window, cx),
            CloseTab(tab) => {
                self.dock.update(cx, |d, cx| d.close_tab(tab, window, cx));
            }
            CloseGroup(pane) => self.dock.update(cx, |d, cx| d.close_pane(pane, window, cx)),
            Parallel => self.parallel(window, cx),
            Settings => self.open_settings(Page::Layout, window, cx),
            WidgetFolder => {
                if let Some(library) = mlc_ui_kdl::KdlLibrary::try_global(cx) {
                    let dir = library.read(cx).dir().to_path_buf();
                    if let Err(e) = std::fs::create_dir_all(&dir) {
                        tracing::warn!("could not create {}: {e}", dir.display());
                    }
                    cx.open_with_system(&dir);
                }
            }
        }
    }

    /// Keys while the context menu has focus.
    fn menu_key(&mut self, ev: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.popup.as_mut() else { return };
        let key = ev.keystroke.key.as_str();
        let mods = ev.keystroke.modifiers;
        let n = menu.rows.len();
        let ix = menu.cursor;
        match key {
            "down" | "tab" if !mods.shift => menu.cursor = (ix + 1) % n,
            "up" | "tab" => menu.cursor = (ix + n - 1) % n,
            "home" => menu.cursor = 0,
            "end" => menu.cursor = n - 1,
            "enter" | "space" => self.execute(ix, w, cx),
            "escape" => self.dismiss_popup(w, cx),
            "f2" => {
                if let Some(i) = menu.rows.iter().position(|r| matches!(r.3, Command::Dialog(DialogRequest::Rename(_)))) {
                    self.execute(i, w, cx);
                }
            }
            "delete" | "backspace" => {
                if let Some(i) = menu.rows.iter().position(Entry::is_destructive) {
                    self.execute(i, w, cx);
                }
            }
            k if k.chars().count() == 1 && !mods.platform && !mods.control => {
                if let Some(i) = (1..=n).map(|offset| (ix + offset) % n).find(|&i| menu.rows[i].1.to_lowercase().starts_with(k)) {
                    menu.cursor = i;
                }
            }
            _ => return,
        }
        if let Some(menu) = &self.popup {
            menu.scroll.scroll_to_item(menu.cursor);
        }
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn menu_view(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let m = self.popup.as_ref()?;
        let sectioned = has_sections(&m.target);
        let t = cx.theme();
        let metrics = t.metrics.clone();
        let c = t.colors.clone();
        let row_height = metrics.row_height - px(6.);
        let starts_section = |ix: usize| {
            let entry = &m.rows[ix];
            ix > 0
                && if sectioned {
                    entry.section() != m.rows[ix - 1].section()
                } else {
                    (entry.is_destructive() && !m.rows[ix - 1].is_destructive())
                        || (matches!(entry.3, Command::Dialog(DialogRequest::SpawnAgent { forum: None, .. })) && !matches!(m.target, Surface::Create))
                        || matches!(entry.3, Command::Select(_))
                }
        };
        // What the window has room for, less the title, the padding and the margin to its edges.
        let room = (window.viewport_size().height - px(60.)).max(row_height * 3.);
        let sections = (0..m.rows.len()).filter(|&ix| starts_section(ix)).count();
        let scrolls = row_height * m.rows.len() as f32 + px(9. * sections as f32) > room;
        let rows = m.rows.iter().enumerate().map(|(ix, entry)| {
            let Entry(icon, label, key, _) = entry;
            let danger = entry.is_destructive();
            let section = starts_section(ix);
            div()
                .id(("quick-row", ix))
                .flex_none()
                .role(gpui::Role::MenuItem)
                .aria_label(SharedString::from(*label))
                .when(section, |d| d.mt(px(4.)).pt(px(4.)).border_t_1().border_color(c.border))
                .cursor_pointer()
                .on_mouse_move(cx.listener(move |this, _: &MouseMoveEvent, _, cx| {
                    if let Some(menu) = &mut this.popup
                        && menu.cursor != ix
                    {
                        menu.cursor = ix;
                        cx.notify()
                    }
                }))
                .on_click(cx.listener(move |this, _, w, cx| {
                    cx.stop_propagation();
                    this.execute(ix, w, cx)
                }))
                .child(
                    // The separator above a section is the row's own, so the highlight is a box inside it.
                    div()
                        .h(row_height)
                        .flex()
                        .items_center()
                        .px(px(8.))
                        .gap(px(8.))
                        .rounded(px(6.))
                        .when(ix == m.cursor, |d| d.bg(if danger { c.danger.opacity(0.12) } else { c.selected }))
                        .when(danger, |d| d.text_color(c.danger))
                        .child(
                            div()
                                .flex_none()
                                .w(px(18.))
                                .text_center()
                                .font_family(mlc_ui_theme::icons::FONT)
                                .text_size(metrics.text_base + px(1.))
                                .text_color(if danger { c.danger } else { c.text_faint })
                                .child(*icon),
                        )
                        .child(div().flex_1().min_w_0().truncate().child(*label))
                        .child(div().flex_none().text_size(metrics.text_xs).text_color(c.text_faint.opacity(0.75)).child(key.clone())),
                )
        });
        let menu = div()
            .id("quick-menu")
            .key_context("ContextMenu")
            .occlude()
            .role(gpui::Role::Menu)
            .aria_label(SharedString::from(m.title.clone()))
            .track_focus(&self.menu_focus)
            .on_key_down(cx.listener(Self::menu_key))
            .on_mouse_down_out(cx.listener(|this, _, w, cx| this.dismiss_popup(w, cx)))
            // Not a click on what is behind it: selected text stays selected for "Copy".
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .flex()
            .flex_col()
            .p(px(5.))
            .w(px(248.) + px(18. * self.appearance.zoom.max(0) as f32))
            .rounded(metrics.radius)
            .border_1()
            .border_color(c.border_strong)
            .bg(c.surface.alpha(1.))
            .shadow_lg()
            .text_size(metrics.text_sm)
            .text_color(c.text)
            .child(div().flex_none().px(px(8.)).pt(px(3.)).pb(px(5.)).text_size(metrics.text_xs).text_color(c.text_faint).truncate().child(m.title.clone()))
            .child(
                div()
                    .max_h(room)
                    .when(scrolls, |d| d.pr(px(mlc_ui_kit::scroll::RAIL)))
                    .scroll_y("quick-rows")
                    .scrollbar(c.scrollbar)
                    .track_scroll(&m.scroll)
                    .children(rows),
            );
        Some(
            div()
                .absolute()
                .child(mlc_ui_theme::backdrop(19, None))
                .child(
                    deferred(
                        anchored()
                            .position_mode(AnchoredPositionMode::Window)
                            .anchor(if matches!(m.target, Surface::Create) { Anchor::TopRight } else { Anchor::TopLeft })
                            .position(m.position)
                            .snap_to_window_with_margin(px(7.))
                            .child(menu),
                    )
                    .priority(20),
                )
                .into_any_element(),
        )
    }

    /// Replace the layout with projects | selected chat | two more agents' chats.
    fn parallel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use mlc_ui_workspace::{Axis, LayoutSnapshot, TreeSnapshot as T, WidgetSnapshot as W};
        let s = self.store.read(cx);
        let mut rooms = s.agents_sorted(s.selected_category).into_iter().map(|a| a.room).filter(|r| Some(*r) != s.selected_room);
        let mut secondary = |fallback| {
            T::tabs(vec![
                rooms.next().map(|r| W::new("chat", serde_json::json!({ "room": r }))).unwrap_or_else(|| W::kind(fallback)),
            ])
        };
        let layout = LayoutSnapshot::new(T::split(
            Axis::Horizontal,
            vec![
                (0.2, T::tabs(vec![W::kind("sidebar")])),
                (0.4, T::tabs(vec![W::kind("chat")])),
                (0.4, T::split(Axis::Vertical, vec![(0.5, secondary("agents")), (0.5, secondary("diff"))])),
            ],
        ))
        .with_active_pane(1);
        self.apply_layout(layout, window, cx);
        self.user_changed_layout = true;
        self.schedule_save(cx);
    }

    // ── Test / scripting accessors ───────────────────────────────────────

    /// Open the context menu for `target` (what a right-click on it does).
    pub fn open_menu(&mut self, target: Surface, pos: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        self.popup(target, pos, window, cx);
    }

    /// Close the context menu, if any.
    pub fn close_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_popup(window, cx);
    }

    /// Labels of the open context menu's rows (empty when none is open).
    pub fn menu_labels(&self) -> Vec<&'static str> {
        self.popup.as_ref().map(|m| m.rows.iter().map(|r| r.1).collect()).unwrap_or_default()
    }

    /// Run the open menu's row labelled `label`, as a click would. False when
    /// no such row is shown.
    pub fn activate_menu_item(&mut self, label: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(ix) = self.popup.as_ref().and_then(|m| m.rows.iter().position(|r| r.1 == label)) else { return false };
        self.execute(ix, window, cx);
        true
    }

    /// Whether a context menu is open.
    pub fn is_menu_open(&self) -> bool {
        self.popup.is_some()
    }

    /// The tab a tab menu was opened on.
    pub fn menu_tab(&self) -> Option<TabId> {
        self.popup.as_ref().and_then(|m| m.tab)
    }

    /// Where the open context menu is anchored (window coordinates).
    pub fn menu_position(&self) -> Option<Point<Pixels>> {
        self.popup.as_ref().map(|m| m.position)
    }
}

/// The `+` lines of a unified diff (without the `+`), headers excluded.
fn added_lines(patch: &str) -> String {
    patch.lines().filter(|l| !l.starts_with("+++")).filter_map(|l| l.strip_prefix('+')).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::added_lines;
    #[test]
    fn added_lines_skip_headers() {
        assert_eq!(added_lines("+++ b/x\n@@\n-a\n+b\n c\n+d"), "b\nd");
        assert_eq!(added_lines("-a"), "");
    }
}
