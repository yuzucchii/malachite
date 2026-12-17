//! # mlc-ui-app — the `malachite` desktop app
//!
//! [`init`] wires every UI crate together (theme, kit, workspace, the
//! [`AppStore`] on a [`DataSource`], nav + chat widgets, app-level actions,
//! key bindings and menus). [`open_main_window`] opens the 1440×900 window
//! whose root is [`MalachiteRoot`]: a [`mlc_ui_workspace::Dock`] with the
//! default layout `Sidebar | Chat | Tabs[Agents, Diff, Symbols]` (persisted
//! under the `ui.layout` setting), the nav overlay (dialogs, cmd-k palette)
//! and a status bar.

pub mod app;
pub mod layout;

use std::sync::Arc;
use std::time::Duration;

use gpui::{
    App, AppContext as _, Bounds, Entity, KeyBinding, Menu, MenuItem, OsAction, Task, TitlebarOptions, WindowBounds,
    WindowHandle, WindowOptions, px, size,
};
use mlc_ui_state::{AppStore, DataSource};

pub use app::{DismissError, LAYOUT_POLL, MalachiteRoot, Quit, ResetLayout, ShowDaemons, ShowProcesses};
pub use layout::{LAYOUT_SETTING, default_layout, parse_saved_layout};

/// Initialise all UI globals on `source`: theme, kit, workspace, the global
/// [`AppStore`], the nav and chat widget kinds, the Quit action (cmd-q) and
/// the app menu. Nav's own bindings (cmd-k palette, cmd-n new agent,
/// cmd-shift-n new project) come from `mlc_ui_nav::register`.
pub fn init(source: Arc<dyn DataSource>, cx: &mut App) -> Entity<AppStore> {
    mlc_ui_theme::init(cx);
    mlc_ui_kit::init(cx);
    mlc_ui_workspace::init(cx);
    let store = AppStore::init(source, cx);
    mlc_ui_nav::register(cx);
    mlc_ui_chat::register(cx);
    mlc_ui_system::register(cx);
    // The widget-dir watcher is started separately ([`start_watchers`]): GPUI's
    // deterministic test scheduler rejects the FSEvents thread.
    mlc_ui_kdl::register_with_dir(cx, mlc_protocol::paths::ui_widgets_dir(), false);
    mlc_ui_kdl::set_open_widget_handler(cx, |kind, _window, cx| {
        let kind = kind.to_string();
        for_main_window(cx, move |root, window, cx| root.show_kind(&kind, window, cx));
    });
    cx.on_action(|_: &ShowProcesses, cx| {
        for_main_window(cx, |root, window, cx| root.show_kind("processes", window, cx));
    });
    cx.on_action(|_: &ShowDaemons, cx| {
        for_main_window(cx, |root, window, cx| root.show_kind("daemons", window, cx));
    });

    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.on_action(|_: &ResetLayout, cx| {
        for_main_window(cx, |root, window, cx| root.reset_layout(window, cx));
    });
    cx.on_action(|_: &DismissError, cx| {
        for_main_window(cx, |root, _, cx| root.dismiss_error(cx));
    });
    let quit = if cfg!(target_os = "macos") { "cmd-q" } else { "ctrl-q" };
    cx.bind_keys([KeyBinding::new(quit, Quit, None)]);
    set_menus(cx);
    store
}

/// Start the live watchers (KDL widget directory). Real app only, after [`init`].
pub fn start_watchers(cx: &mut App) {
    if let Some(lib) = mlc_ui_kdl::KdlLibrary::try_global(cx) {
        lib.update(cx, |l, cx| l.start_watching(cx));
    }
}

/// Run `f` on the active Malachite window (or the first one if none is active).
///
/// Deferred: global action handlers run while the dispatching window is being
/// updated, so updating that window synchronously would fail.
fn for_main_window(
    cx: &mut App,
    f: impl FnOnce(&mut MalachiteRoot, &mut gpui::Window, &mut gpui::Context<MalachiteRoot>) + 'static,
) {
    let target = cx
        .active_window()
        .and_then(|w| w.downcast::<MalachiteRoot>())
        .or_else(|| cx.windows().into_iter().find_map(|w| w.downcast::<MalachiteRoot>()));
    if let Some(handle) = target {
        cx.defer(move |cx| {
            if let Err(e) = handle.update(cx, f) {
                tracing::warn!("window action failed: {e}");
            }
        });
    }
}

/// The app menu bar (Malachite / File / Edit / View).
pub fn set_menus(cx: &mut App) {
    use mlc_ui_kit::input::{Copy, Cut, Paste, Redo, SelectAll, Undo};
    use mlc_ui_nav::{NewAgent, NewProject, ToggleCommandPalette};
    cx.set_menus([
        Menu::new("Malachite").items([MenuItem::action("Quit Malachite", Quit)]),
        Menu::new("File").items([
            MenuItem::action("New Agent…", NewAgent),
            MenuItem::action("New Project…", NewProject),
            MenuItem::separator(),
            MenuItem::action("Go to…", ToggleCommandPalette),
        ]),
        Menu::new("Edit").items([
            MenuItem::os_action("Undo", Undo, OsAction::Undo),
            MenuItem::os_action("Redo", Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", Cut, OsAction::Cut),
            MenuItem::os_action("Copy", Copy, OsAction::Copy),
            MenuItem::os_action("Paste", Paste, OsAction::Paste),
            MenuItem::os_action("Select All", SelectAll, OsAction::SelectAll),
        ]),
        Menu::new("View").items([
            MenuItem::action("Processes", ShowProcesses),
            MenuItem::action("Daemons", ShowDaemons),
            MenuItem::separator(),
            MenuItem::action("Reset Layout", ResetLayout),
        ]),
    ]);
}

/// Open the main window (call after [`init`]). The app quits when its last
/// window closes, and the layout is flushed to `ui.layout` on quit.
pub fn open_main_window(cx: &mut App) -> Task<anyhow::Result<WindowHandle<MalachiteRoot>>> {
    cx.on_window_closed(|cx, _| {
        if cx.windows().is_empty() {
            cx.quit();
        }
    })
    .detach();

    let bounds = Bounds::centered(None, size(px(1440.), px(900.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions { title: Some("Malachite".into()), ..Default::default() }),
        ..Default::default()
    };
    cx.open_window(options, |window, cx| {
        let root = cx.new(|cx| MalachiteRoot::new(window, cx));
        let weak = root.downgrade();
        cx.on_app_quit(move |cx| {
            // cmd-q: the window still exists. (Closing the last window saves
            // from `MalachiteRoot`'s should-close / release hooks instead.)
            let _ = weak.update(cx, |root, cx| root.save_now(cx));
            // Give the request a moment to leave the process.
            cx.background_executor().timer(Duration::from_millis(50))
        })
        .detach();
        root
    })
}
