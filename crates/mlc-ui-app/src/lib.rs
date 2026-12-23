//! # mlc-ui-app — the `malachite` desktop app
//!
//! [`init`] wires every UI crate together (theme, kit, workspace, the
//! [`AppStore`] on a [`DataSource`], nav + chat + system widgets, the app's
//! own widget kinds, the context-menu globals, app-level actions, key
//! bindings and menus). [`open_main_window`] opens the 1440×900 window whose
//! root is [`MalachiteRoot`]: a titlebar, a [`mlc_ui_workspace::Dock`] with
//! the default layout `Sidebar | Chat | Tabs[Agents, Diff, Symbols, Files,
//! Orchestration]` (persisted under the `ui.layout` setting), the terminal
//! drawer, a status bar, the nav overlay (dialogs, cmd-k palette), the system
//! overlay, settings and context menus. [`quit_on_termination_signals`] turns
//! SIGTERM / SIGHUP (sub-zero restarting the UI, logout) into a normal quit.

pub mod app;
pub mod layout;

/// The Unix process control the app uses, on Windows (the players of the chat's media): there are no groups, so nothing
/// is signalled, and a program opens no console window.
#[cfg(windows)]
#[allow(non_camel_case_types, dead_code, clippy::missing_safety_doc)]
pub(crate) mod winshim {
    pub type c_int = i32;
    pub type pid_t = i32;
    pub const SIGHUP: c_int = 1;
    pub const SIGINT: c_int = 2;
    pub const SIGKILL: c_int = 9;
    pub const SIGTERM: c_int = 15;
    pub const ESRCH: c_int = 3;

    pub unsafe fn killpg(_: pid_t, _: c_int) -> c_int { -1 }
    pub unsafe fn kill(_: pid_t, _: c_int) -> c_int { -1 }
    pub trait CommandExt {
        fn process_group(&mut self, _: i32) -> &mut Self;
    }
    impl CommandExt for std::process::Command {
        fn process_group(&mut self, _: i32) -> &mut Self {
            // CREATE_NO_WINDOW
            std::os::windows::process::CommandExt::creation_flags(self, 0x0800_0000)
        }
    }
    pub trait ExitStatusExt {
        fn signal(&self) -> Option<i32>;
    }
    impl ExitStatusExt for std::process::ExitStatus {
        fn signal(&self) -> Option<i32> { None }
    }
}

use std::sync::Arc;
use std::time::Duration;

use gpui::{
    App, AppContext as _, Bounds, Entity, KeyBinding, Menu, MenuItem, OsAction, SharedString, Task, TitlebarOptions,
    WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowOptions, px, size,
};
use mlc_ui_state::{AppStore, ContextMenu, DataSource, MockSource, Surface};
use mlc_ui_theme::{ActiveTheme as _, Control, ControlMenu};

pub use app::{
    APPEARANCE_SETTING, Appearance, DismissError, LAYOUT_POLL, MalachiteRoot, NavigateBack, NavigateForward, OpenCommands,
    OpenSettings, OpenViewPicker, QuickCreate, Quit, ResetLayout, SettingsPage, ShowApprovals, ShowDaemons, ShowDeliveryQueue,
    ShowFiles, ShowProcesses, NewTerminal, ShowTerminal, ToggleTerminal, ZoomIn, ZoomOut, ZoomReset,
};
pub use layout::{LAYOUT_SETTING, default_layout, parse_saved_layout};

/// The data source of `malachite-ui --mock`: the showcase seed (226 demo
/// projects: the default demo's two plus a 224-project library), or no
/// projects at all with `--empty`. The showcase's demo workflow plays by itself. Tests build their own `MockSource::new()` /
/// `with_options` instead.
pub fn mock_source(empty: bool) -> MockSource {
    if empty {
        return MockSource::empty();
    }
    let showcase = MockSource::showcase();
    showcase.play_demo();
    showcase
}

/// Initialise all UI globals on `source`: theme, kit, workspace, the global
/// [`AppStore`], the nav / chat / system / app widget kinds, the context-menu
/// and launcher globals, the app actions with their key bindings and the
/// menu bar. Nav's own bindings (cmd-k palette, cmd-n new agent, cmd-shift-n
/// new project) come from `mlc_ui_nav::register`.
pub fn init(source: Arc<dyn DataSource>, cx: &mut App) -> Entity<AppStore> {
    mlc_ui_theme::init(cx);
    mlc_ui_kit::init(cx);
    mlc_ui_workspace::init(cx);
    let store = AppStore::init(source, cx);
    mlc_ui_nav::register(cx);
    mlc_ui_chat::register(cx);
    // Audio playback and posters for the chat's rich files (afplay, afinfo, ffmpeg, Quick Look).
    mlc_ui_chat::chat::install_media_backend(cx, app::media_backend::system());
    mlc_ui_system::register(cx);
    app::register_widgets(cx);
    install_globals(cx);
    // The widget-dir watcher is started separately ([`start_watchers`]): GPUI's
    // deterministic test scheduler rejects the FSEvents thread.
    mlc_ui_kdl::register_with_dir(cx, mlc_protocol::paths::ui_widgets_dir(), false);
    mlc_ui_kdl::set_open_widget_handler(cx, |kind, _window, cx| {
        let kind = kind.to_string();
        for_main_window(cx, move |root, window, cx| root.show_kind(&kind, window, cx));
    });
    register_actions(cx);
    bind_keys(cx);
    set_menus(cx);
    store
}

/// Context menus, launcher targets and commands, and the palette's panel
/// hooks. Installed before any window (or palette) is built.
fn install_globals(cx: &mut App) {
    cx.set_global(mlc_ui_workspace::WidgetTargets(app::widget_targets));
    cx.set_global(ContextMenu(std::rc::Rc::new(app::show_context_menu)));
    cx.set_global(ControlMenu(std::rc::Rc::new(|control, position, window, cx| match control {
        Control::Editor => app::show_context_menu(Surface::Editor, position, window, cx),
        Control::Code(text, diff) => app::show_context_menu(Surface::Code(text, diff), position, window, cx),
        Control::Text => app::show_context_menu(Surface::Text, position, window, cx),
        // Raised while the dock is being updated: open the menu afterwards.
        Control::Tab => window.defer(cx, move |window, cx| app::show_context_menu(Surface::Tab, position, window, cx)),
    })));
    use mlc_ui_kit::icons;
    cx.set_global(mlc_ui_workspace::LauncherCommands(vec![
        mlc_ui_workspace::LauncherCommand {
            label: "New terminal".into(),
            icon: icons::TERMINAL.into(),
            keywords: "shell console another".into(),
            action: Box::new(NewTerminal),
        },
        mlc_ui_workspace::LauncherCommand {
            label: "Commands".into(),
            icon: icons::SEARCH.into(),
            keywords: "actions palette search".into(),
            action: Box::new(OpenCommands),
        },
    ]));
    cx.set_global(mlc_ui_nav::ExternalPanels(vec!["terminal".into()]));
    let shortcuts: Vec<(SharedString, Box<dyn gpui::Action>)> = vec![
        ("terminal".into(), Box::new(ToggleTerminal)),
        ("files".into(), Box::new(ShowFiles)),
        ("approvals".into(), Box::new(ShowApprovals)),
        ("outbox".into(), Box::new(ShowDeliveryQueue)),
        ("processes".into(), Box::new(ShowProcesses)),
        ("daemons".into(), Box::new(ShowDaemons)),
    ];
    cx.set_global(mlc_ui_nav::PanelShortcuts(shortcuts));
}

/// App actions. View-changing ones act only while nothing modal (palette,
/// dialog, launcher, settings, menu) is open.
fn register_actions(cx: &mut App) {
    fn reveal(kind: &'static str) -> impl Fn(&mut App) {
        move |cx| for_main_window(cx, move |root, window, cx| root.when_idle(window, cx, |root, window, cx| root.show_kind(kind, window, cx)))
    }
    let processes = reveal("processes");
    cx.on_action(move |_: &ShowProcesses, cx| processes(cx));
    let daemons = reveal("daemons");
    cx.on_action(move |_: &ShowDaemons, cx| daemons(cx));
    let files = reveal("files");
    cx.on_action(move |_: &ShowFiles, cx| files(cx));
    let approvals = reveal("approvals");
    cx.on_action(move |_: &ShowApprovals, cx| approvals(cx));
    let outbox = reveal("outbox");
    cx.on_action(move |_: &ShowDeliveryQueue, cx| outbox(cx));

    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.on_action(|_: &ResetLayout, cx| {
        for_main_window(cx, |root, window, cx| root.reset_layout(window, cx));
    });
    cx.on_action(|_: &DismissError, cx| {
        for_main_window(cx, |root, _, cx| root.dismiss_error(cx));
    });
    cx.on_action(|_: &ToggleTerminal, cx| {
        for_main_window(cx, |root, window, cx| root.when_idle(window, cx, |root, window, cx| root.toggle_terminal_drawer(window, cx)));
    });
    cx.on_action(|_: &ShowTerminal, cx| {
        for_main_window(cx, |root, window, cx| root.show_terminal(window, cx));
    });
    cx.on_action(|_: &OpenSettings, cx| {
        for_main_window(cx, |root, window, cx| root.toggle_settings(window, cx));
    });
    cx.on_action(|_: &QuickCreate, cx| {
        for_main_window(cx, |root, window, cx| {
            root.when_idle(window, cx, |root, window, cx| root.open_menu(Surface::Create, Default::default(), window, cx))
        });
    });
    cx.on_action(|_: &OpenCommands, cx| mlc_ui_nav::open_commands(cx));
    cx.on_action(|_: &OpenViewPicker, cx| {
        for_main_window(cx, |root, window, cx| {
            root.when_idle(window, cx, |root, window, cx| root.dock().clone().update(cx, |d, cx| d.open_launcher(window, cx)))
        });
    });
    cx.on_action(|_: &ZoomIn, cx| for_main_window(cx, |root, window, cx| root.zoom(1, window, cx)));
    cx.on_action(|_: &ZoomOut, cx| for_main_window(cx, |root, window, cx| root.zoom(-1, window, cx)));
    cx.on_action(|_: &ZoomReset, cx| for_main_window(cx, |root, window, cx| root.zoom(0, window, cx)));
    cx.on_action(|_: &NavigateBack, cx| {
        for_main_window(cx, |root, window, cx| root.when_idle(window, cx, |root, window, cx| root.navigate(false, window, cx)));
    });
    cx.on_action(|_: &NavigateForward, cx| {
        for_main_window(cx, |root, window, cx| root.when_idle(window, cx, |root, window, cx| root.navigate(true, window, cx)));
    });
}

/// App key bindings: Cmd on macOS, Ctrl elsewhere (`secondary`). Global
/// bindings have the lowest precedence, so text fields keep their own keys.
/// Tab / Shift+Tab and Shift+F10 are deliberately not bound (bindings run
/// before raw key handlers and would steal them from the composer, forms and
/// lists): the root handles them when nobody else did.
fn bind_keys(cx: &mut App) {
    let mac = cfg!(target_os = "macos");
    // `KeyBinding::new` does not resolve `secondary-`: spell the modifier out.
    macro_rules! sec {
        ($rest:literal) => {
            if mac { concat!("cmd-", $rest) } else { concat!("ctrl-", $rest) }
        };
    }
    let mut bindings = vec![
        KeyBinding::new(sec!("q"), Quit, None),
        KeyBinding::new(sec!("shift-t"), ToggleTerminal, None),
        KeyBinding::new("ctrl-`", ToggleTerminal, None),
        KeyBinding::new(sec!("shift-e"), ShowFiles, None),
        KeyBinding::new(sec!("shift-a"), ShowApprovals, None),
        KeyBinding::new(sec!(","), OpenSettings, None),
        KeyBinding::new(sec!("shift-p"), QuickCreate, None),
        KeyBinding::new(sec!("="), ZoomIn, None),
        KeyBinding::new(sec!("+"), ZoomIn, None),
        KeyBinding::new(sec!("-"), ZoomOut, None),
        KeyBinding::new(sec!("0"), ZoomReset, None),
        // Outside the dock (which binds it itself), e.g. in the terminal widget.
        KeyBinding::new(sec!("t"), OpenViewPicker, Some("Malachite")),
    ];
    if mac {
        bindings.extend([
            KeyBinding::new("cmd-shift-o", ShowDeliveryQueue, None),
            KeyBinding::new("cmd-[", NavigateBack, None),
            KeyBinding::new("cmd-]", NavigateForward, None),
        ]);
    } else {
        bindings.extend([
            KeyBinding::new("ctrl-shift-q", ShowDeliveryQueue, None),
            KeyBinding::new("alt-left", NavigateBack, None),
            KeyBinding::new("alt-right", NavigateForward, None),
        ]);
    }
    cx.bind_keys(bindings);
    app::terminal_keys(cx);
}

/// SIGTERM and SIGHUP quit the app the way Quit (cmd-q) does, so the
/// `on_app_quit` hook of [`open_main_window`] still saves the layout and ends
/// the terminal sessions (killing their process groups, releasing their
/// sub-zero owners). sub-zero restarts the UI with SIGTERM and waits 5 s
/// before SIGKILL; the quit takes a fraction of that. A second signal ends the
/// process at once (in case the quit hangs). Real app only, after [`init`].
#[cfg(unix)]
pub fn quit_on_termination_signals(cx: &mut App) { termination::on_signal(cx, |cx| cx.quit()); }
#[cfg(windows)]
pub fn quit_on_termination_signals(cx: &mut App) { let _ = cx; }

/// The self-pipe behind [`quit_on_termination_signals`]: the handler only
/// writes the signal number to a pipe; a thread forwards it to the app.
#[cfg(unix)]
mod termination {
    use std::io::Read as _;
    use std::os::fd::FromRawFd as _;
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
    use std::sync::{Mutex, OnceLock};

    use futures::StreamExt as _;
    use futures::channel::mpsc;
    use gpui::App;

    const SIGNALS: [libc::c_int; 2] = [libc::SIGTERM, libc::SIGHUP];

    static WRITE_FD: AtomicI32 = AtomicI32::new(-1);
    static CAUGHT: AtomicBool = AtomicBool::new(false);
    static SUBSCRIBERS: Mutex<Vec<mpsc::UnboundedSender<libc::c_int>>> = Mutex::new(Vec::new());
    static INSTALLED: OnceLock<Result<(), String>> = OnceLock::new();

    /// Run `f` on the app's main thread when the process gets SIGTERM or SIGHUP.
    pub(super) fn on_signal(cx: &mut App, f: impl FnOnce(&mut App) + 'static) {
        if let Err(e) = INSTALLED.get_or_init(install) {
            tracing::warn!("SIGTERM / SIGHUP will end the app without a clean quit: {e}");
            return;
        }
        let (tx, mut rx) = mpsc::unbounded();
        SUBSCRIBERS.lock().unwrap_or_else(|e| e.into_inner()).push(tx);
        cx.spawn(async move |cx| {
            if let Some(signal) = rx.next().await {
                tracing::info!("signal {signal}: quitting");
                cx.update(f);
            }
        })
        .detach();
    }

    extern "C" fn handle(signal: libc::c_int) {
        // Async-signal-safe calls only: atomics, write, signal, raise.
        if CAUGHT.swap(true, Ordering::AcqRel) {
            // SAFETY: back to the default action, then deliver it again.
            unsafe {
                libc::signal(signal, libc::SIG_DFL);
                libc::raise(signal);
            }
            return;
        }
        let errno = Errno::save();
        let byte = signal as u8;
        // SAFETY: one byte from a live local to the pipe's non-blocking write end.
        unsafe { libc::write(WRITE_FD.load(Ordering::Acquire), (&raw const byte).cast(), 1) };
        errno.restore();
    }

    fn install() -> Result<(), String> {
        let os_error = |what: &str| format!("{what}: {}", std::io::Error::last_os_error());
        let mut fds = [-1; 2];
        // SAFETY: `fds` has room for the two descriptors pipe(2) writes.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(os_error("pipe"));
        }
        // SAFETY: fcntl on the descriptors just created; commands the terminal
        // spawns must not inherit them, and the handler must never block.
        unsafe {
            libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(fds[1], libc::F_SETFL, libc::O_NONBLOCK);
        }
        // SAFETY: the read end is ours alone from here on.
        let mut read = unsafe { std::fs::File::from_raw_fd(fds[0]) };
        WRITE_FD.store(fds[1], Ordering::Release);
        std::thread::Builder::new()
            .name("termination-signals".into())
            .spawn(move || {
                let mut byte = [0u8; 1];
                loop {
                    match read.read(&mut byte) {
                        Ok(0) => return,
                        Ok(_) => SUBSCRIBERS
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .retain(|tx| tx.unbounded_send(libc::c_int::from(byte[0])).is_ok()),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => return,
                    }
                }
            })
            .map_err(|e| format!("signal thread: {e}"))?;
        for signal in SIGNALS {
            // SAFETY: a zeroed sigaction is valid; the handler is
            // async-signal-safe and SA_RESTART keeps interrupted calls going.
            unsafe {
                // An inherited "ignore" (`nohup`) stays: the starter asked for it.
                let mut old: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(signal, std::ptr::null(), &mut old) == 0 && old.sa_sigaction == libc::SIG_IGN {
                    continue;
                }
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = handle as extern "C" fn(libc::c_int) as libc::sighandler_t;
                action.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut action.sa_mask);
                if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                    return Err(os_error("sigaction"));
                }
            }
        }
        Ok(())
    }

    /// `errno` of the interrupted code, kept across the handler's write.
    struct Errno(libc::c_int);

    impl Errno {
        fn location() -> *mut libc::c_int {
            // SAFETY: returns this thread's errno slot.
            #[cfg(target_vendor = "apple")]
            unsafe {
                libc::__error()
            }
            #[cfg(not(target_vendor = "apple"))]
            unsafe {
                libc::__errno_location()
            }
        }
        fn save() -> Self {
            // SAFETY: this thread's errno slot is always valid.
            Errno(unsafe { *Self::location() })
        }
        fn restore(self) {
            // SAFETY: as in `save`.
            unsafe { *Self::location() = self.0 }
        }
    }

    #[cfg(test)]
    mod tests {
        use std::cell::Cell;
        use std::rc::Rc;
        use std::time::Duration;

        use gpui::TestAppContext;

        /// sub-zero restarts the UI with SIGTERM: the app quits normally, so
        /// its `on_app_quit` hooks (layout, terminal sessions) run.
        #[gpui::test]
        fn sigterm_runs_the_quit_path(cx: &mut TestAppContext) {
            cx.executor().allow_parking();
            let quit = Rc::new(Cell::new(false));
            let seen = quit.clone();
            let disposition = |signal| {
                // SAFETY: only reads the current disposition.
                unsafe {
                    let mut old: libc::sigaction = std::mem::zeroed();
                    libc::sigaction(signal, std::ptr::null(), &mut old);
                    old.sa_sigaction
                }
            };
            // As under `nohup`. SAFETY: process-wide, restored below; no test here uses SIGHUP.
            unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
            cx.update(|cx| super::on_signal(cx, move |_| seen.set(true)));
            assert_eq!(super::INSTALLED.get(), Some(&Ok(())));
            assert_eq!(disposition(libc::SIGHUP), libc::SIG_IGN, "an inherited ignore stays");
            assert_ne!(disposition(libc::SIGTERM), libc::SIG_DFL);
            // SAFETY: back to the default set at process start.
            unsafe { libc::signal(libc::SIGHUP, libc::SIG_DFL) };
            // SAFETY: the handler installed above catches it (process-wide).
            unsafe { libc::raise(libc::SIGTERM) };
            for _ in 0..1000 {
                cx.run_until_parked();
                if quit.get() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("SIGTERM did not reach the app");
        }
    }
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

/// The app menu bar (Malachite / File / Edit / View / Go).
pub fn set_menus(cx: &mut App) {
    use mlc_ui_kit::input::{Copy, Cut, Paste, Redo, SelectAll, Undo};
    use mlc_ui_nav::{NewAgent, NewProject, ToggleCommandPalette};
    cx.set_menus([
        Menu::new("Malachite").items([
            MenuItem::action("Settings…", OpenSettings),
            MenuItem::separator(),
            MenuItem::action("Quit Malachite", Quit),
        ]),
        Menu::new("File").items([
            MenuItem::action("New Agent…", NewAgent),
            MenuItem::action("New Project…", NewProject),
            MenuItem::action("New Channel or Forum…", QuickCreate),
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
            MenuItem::action("Files", ShowFiles),
            MenuItem::action("Approvals", ShowApprovals),
            MenuItem::action("Delivery Queue", ShowDeliveryQueue),
            MenuItem::action("Terminal", ToggleTerminal),
            MenuItem::separator(),
            MenuItem::action("Processes", ShowProcesses),
            MenuItem::action("Daemons", ShowDaemons),
            MenuItem::separator(),
            MenuItem::action("Zoom In", ZoomIn),
            MenuItem::action("Zoom Out", ZoomOut),
            MenuItem::action("Actual Size", ZoomReset),
            MenuItem::separator(),
            MenuItem::action("Reset Layout", ResetLayout),
        ]),
        Menu::new("Go").items([
            MenuItem::action("Back", NavigateBack),
            MenuItem::action("Forward", NavigateForward),
            MenuItem::separator(),
            MenuItem::action("Go to…", ToggleCommandPalette),
            MenuItem::action("Open View…", OpenViewPicker),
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
    let caption = cx.theme().metrics.caption_height();
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some("Malachite".into()),
            // Native traffic lights over the app's own titlebar (G12).
            appears_transparent: true,
            traffic_light_position: Some(app::traffic_light_position(caption)),
        }),
        // The titlebar starts window moves and handles double clicks itself.
        app_owns_titlebar_drag: cfg!(target_os = "macos"),
        window_min_size: Some(size(px(1050.), px(630.))),
        // Applied appearance switches it to Opaque (reduce transparency / high contrast).
        window_background: WindowBackgroundAppearance::Blurred,
        ..Default::default()
    };
    cx.open_window(options, |window, cx| {
        let root = cx.new(|cx| MalachiteRoot::new(window, cx));
        let weak = root.downgrade();
        cx.on_app_quit(move |cx| {
            // cmd-q: the window still exists. (Closing the last window saves
            // from `MalachiteRoot`'s should-close / release hooks instead.)
            let _ = weak.update(cx, |root, cx| root.shutdown(cx));
            // Give the requests a moment to leave the process.
            cx.background_executor().timer(Duration::from_millis(50))
        })
        .detach();
        root
    })
}
