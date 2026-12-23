//! The terminal with a live shell (daemon mode): when a shell starts and ends, what it says about itself, and what the
//! keyboard and the mouse send it. The process is [`pty`], the bytes of a key [`wire`], the drawing [`screen`].
use std::time::Duration;

use alacritty_terminal::event::Event;
use alacritty_terminal::grid::{Dimensions as _, Scroll};
use alacritty_terminal::index::{Column, Line, Point as GridPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::{TermMode, viewport_to_point};
use gpui::{ClipboardItem, EntityInputHandler, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ScrollEvent, UTF16Selection};

use super::pty::{Pty, Size};
use super::screen::{self, View};
use super::wire::{self, Mouse};
use super::*;

/// A project only passed by, on the way to another one, starts no shell.
const PASSING: Duration = Duration::from_millis(250);
/// A program's title in the toolbar.
const TITLE_CHARS: usize = 60;

/// What the pointer is moving with its button down.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Drag {
    Select,
    /// The scrollbar's thumb, held this far from its top.
    Thumb(gpui::Pixels),
    /// The program gets the moves of this button.
    Program(u8),
}

impl Terminal {
    /// The screen has this much room: the shell is told, and one is started if there is none.
    pub(super) fn fit(&mut self, view: View, cx: &mut Context<Self>) {
        self.view = Some(view);
        let scale = |v: gpui::Pixels| f32::from(v).round() as u16;
        let across = (view.bounds.size.width - screen::BAR).max(px(0.));
        let size = Size::new((view.bounds.size.height / view.cell.height) as usize, (across / view.cell.width) as usize, (scale(view.cell.width), scale(view.cell.height)));
        let Some(id) = self.active else { return };
        let settled = self.settled;
        let Some(shell) = self.shells.get_mut(&id) else { return };
        if let Some(live) = &mut shell.live {
            live.resize(size);
        } else if shell.starting.is_none() && shell.ended.is_none() && settled {
            self.start(id, size, cx);
        }
    }

    fn start(&mut self, id: CategoryId, size: Size, cx: &mut Context<Self>) {
        let Mode::Process { shell: program } = &self.mode else { return };
        let (program, root, project) = (program.clone(), self.root.clone(), self.project.clone());
        let wait = std::mem::take(&mut self.switched).then(|| cx.background_executor().timer(PASSING));
        let shell = self.shell(id);
        let mut cwd = PathBuf::from(&shell.session.cwd);
        let owner = new_owner(&project);
        let tags = if TRACKED { tag_env_here(&owner, LifetimeKind::Unbounded, None, Some("terminal")) } else { Vec::new() };
        let starting = cx.spawn(async move |this, cx| {
            if let Some(wait) = wait {
                wait.await;
            }
            let name = program.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let opened = cx
                .background_spawn(async move {
                    // The folder it was in may be gone; the project's own is where a shell belongs then. Nowhere else.
                    if cwd != root && !matches!(probe(&cwd), Probe::Dir) {
                        cwd = root;
                    }
                    if let Some(problem) = cannot_open(&cwd) {
                        return Err(problem);
                    }
                    let (live, events) = Pty::spawn(&program, &cwd, size, tags).map_err(|e| format!("Could not start {name}: {e}"))?;
                    Ok((live, events, cwd))
                })
                .await;
            let mut events = match opened {
                Ok((live, events, cwd)) => {
                    if this.update(cx, |this, cx| this.started(id, live, cwd, owner, cx)).is_err() {
                        return;
                    }
                    events
                }
                Err(problem) => {
                    let _ = this.update(cx, |this, cx| this.ended(id, problem, cx));
                    return;
                }
            };
            while let Some(first) = events.next().await {
                let mut batch = vec![first];
                while let Ok(event) = events.try_recv() {
                    batch.push(event);
                }
                if !this.update(cx, |this, cx| this.heard(id, batch, cx)).unwrap_or(false) {
                    return;
                }
            }
        });
        self.shell(id).starting = Some(starting);
    }

    fn started(&mut self, id: CategoryId, live: Pty, cwd: PathBuf, owner: ProcOwner, cx: &mut Context<Self>) {
        let source = self.store.read(cx).source().clone();
        let Some(shell) = self.shells.get_mut(&id) else { return };
        shell.session.cwd = cwd.display().to_string();
        if TRACKED {
            shell.owner = Some(owner.clone());
            // Registered right away: macOS hides a platform shell's environment from sub-zero's scan.
            let pid = live.pid;
            let register = source.call(Request::Subzero {
                request: SzRequest::Register { pid, owner, lifetime: LifetimeKind::Unbounded, deadline_ms: None, signature: Some("terminal".into()) },
            });
            cx.background_spawn(async move {
                if let Err(e) = register.await {
                    tracing::warn!("terminal: sub-zero did not register pid {pid}: {e}");
                }
            })
            .detach();
        }
        if !shell.queued.is_empty() {
            live.send(std::mem::take(&mut shell.queued));
        }
        shell.live = Some(live);
        cx.notify();
    }

    /// The shell of `id` is gone, or never came: `why` is shown under what it left on the screen.
    fn ended(&mut self, id: CategoryId, why: String, cx: &mut Context<Self>) {
        let source = self.store.read(cx).source().clone();
        let Some(shell) = self.shells.get_mut(&id) else { return };
        shell.composing.clear();
        shell.ended = Some(why);
        shell.busy_command = false;
        shell.title = None;
        shell.queued.clear();
        release(shell, &source, cx);
        cx.notify();
    }

    /// What the shell of `id` said since the last time. False once it is over.
    fn heard(&mut self, id: CategoryId, batch: Vec<Event>, cx: &mut Context<Self>) -> bool {
        let Some(shell) = self.shells.get_mut(&id) else { return false };
        let (mut changed, mut end) = (false, None);
        for event in batch {
            let Some(live) = &shell.live else { return false };
            match event {
                Event::Wakeup | Event::MouseCursorDirty | Event::CursorBlinkingChange => changed = true,
                Event::Title(title) => {
                    shell.titled(&title);
                    changed = true;
                }
                Event::ResetTitle => shell.title = None,
                Event::PtyWrite(text) => live.send(text.into_bytes()),
                Event::ColorRequest(ix, answer) => {
                    let color = palette::answer(ix, cx.theme(), live.screen().colors());
                    if let Some(color) = color {
                        live.send(answer(color).into_bytes());
                    }
                }
                Event::TextAreaSizeRequest(answer) => live.send(answer(live.window()).into_bytes()),
                Event::ChildExit(status) => end = Some(status.code()),
                Event::Exit => end = end.or(Some(None)),
                // The clipboard is the person's, and a bell in an office is nobody's.
                Event::ClipboardStore(..) | Event::ClipboardLoad(..) | Event::Bell => {}
            }
        }
        // Asked while it lives: once it has ended nobody knows, and the next one starts here.
        if changed && let Some(folder) = shell.live.as_ref().and_then(|live| super::pty::folder_of(live.pid)) {
            shell.session.cwd = folder.display().to_string();
        }
        if let Some(code) = end {
            let why = match code {
                Some(0) | None => "The shell was closed.".to_owned(),
                Some(code) => format!("The shell ended with code {code}."),
            };
            self.ended(id, why, cx);
            return false;
        }
        if changed && !shell.used && let Some(live) = &shell.live {
            // A pseudoconsole begins by clearing the screen, which leaves an empty line above it.
            let mut screen = live.screen();
            let above = screen.history_size() as i32;
            if above > 0 && (1..=above).all(|n| screen.grid()[Line(-n)].is_clear()) {
                screen.grid_mut().clear_history();
            }
        }
        if changed && self.active == Some(id) {
            cx.notify();
        }
        true
    }

    /// End the shell on screen and start a new one in the same folder.
    pub(super) fn restart(&mut self, cx: &mut Context<Self>) {
        let source = self.store.read(cx).source().clone();
        let Some(shell) = self.active.and_then(|id| self.shells.get_mut(&id)) else { return };
        release(shell, &source, cx);
        let cwd = shell.folder();
        *shell = Shell::default();
        shell.session.cwd = cwd;
        self.copied = false;
        cx.notify();
    }

    fn live(&self) -> Option<&Pty> { self.active.and_then(|id| self.shells.get(&id)).filter(|s| s.ended.is_none())?.live.as_ref() }

    fn mode_now(&self) -> TermMode { self.live().map_or(TermMode::empty(), |live| *live.screen().mode()) }

    /// Something the person typed or pasted goes to the shell, and the view back to its last line.
    fn send(&mut self, bytes: impl Into<std::borrow::Cow<'static, [u8]>>, cx: &mut Context<Self>) {
        let Some(shell) = self.active.and_then(|id| self.shells.get_mut(&id)).filter(|s| s.ended.is_none()) else { return };
        shell.used = true;
        shell.notice = None;
        let bytes = bytes.into();
        match &shell.live {
            Some(live) => {
                {
                    let mut screen = live.screen();
                    screen.selection = None;
                    screen.scroll_display(Scroll::Bottom);
                }
                live.send(bytes);
            }
            // Typed while the shell starts.
            None => shell.queued.extend_from_slice(&bytes),
        }
        self.copied = false;
        cx.notify();
    }

    /// `cd` to a folder of the project in its shell; a program that is running there is not typed into.
    pub(super) fn go_to(&mut self, id: CategoryId, folder: &str, cx: &mut Context<Self>) {
        let path = if folder.is_empty() { self.root.clone() } else { normalize(&self.root.join(folder)) };
        let root = self.root.clone();
        let powershell = matches!(&self.mode, Mode::Process { shell } if shell.file_stem().is_some_and(|n| n.eq_ignore_ascii_case("powershell")));
        let shell = self.shell(id);
        if shell.ended.is_none() && Path::new(&shell.folder()) == path {
            return;
        }
        let problem = match probe(&path) {
            Probe::Dir if shell.busy() => Some(format!("A program is running here. Open another terminal for {folder}.")),
            Probe::Dir => None,
            Probe::Missing if path != root => Some(format!("{folder} is not in {}: only Malachite's copy of the project has it.", root.display())),
            _ => cannot_open(&path),
        };
        if problem.is_some() {
            shell.notice = problem;
        } else if shell.live.is_some() && shell.ended.is_none() {
            let quote = if powershell { "''" } else { r"'\''" };
            let text = path.display().to_string();
            let text = if cfg!(windows) && !powershell { text.replace('\\', "/") } else { text };
            // Ctrl+U first: what was typed and not sent is not part of the command.
            let line = format!("{}cd '{}'\r", if powershell { "\x1b" } else { "\x15" }, text.replace('\'', quote));
            self.send(line.into_bytes(), cx);
        } else {
            shell.session.cwd = path.display().to_string();
            shell.ended = None;
        }
        cx.notify();
    }

    /// The selected text, if there is any.
    fn selected(&self) -> Option<String> {
        let shell = self.active.and_then(|id| self.shells.get(&id))?;
        let text = shell.live.as_ref()?.screen().selection_to_string()?;
        (!text.is_empty()).then_some(text)
    }

    fn unselect(&mut self, cx: &mut Context<Self>) {
        if let Some(live) = self.active.and_then(|id| self.shells.get(&id)).and_then(|s| s.live.as_ref()) {
            live.screen().selection = None;
            cx.notify();
        }
    }

    /// Copy the selection; false when nothing is selected.
    pub(super) fn copy_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(text) = self.selected() else { return false };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.unselect(cx);
        true
    }

    /// The toolbar's copy: the selection, else everything there is.
    pub(super) fn copy_output(&mut self, cx: &mut Context<Self>) {
        if !self.copy_selection(cx)
            && let Some(live) = self.active.and_then(|id| self.shells.get(&id)).and_then(|s| s.live.as_ref())
        {
            cx.write_to_clipboard(ClipboardItem::new_string(live.text()));
        }
        self.copied = true;
        cx.notify();
    }

    pub(super) fn paste(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else { return };
        let bytes = wire::paste(&text, self.mode_now());
        self.send(bytes, cx);
    }

    /// Forget the lines above the screen and let the shell clear it.
    pub(super) fn clear_screen(&mut self, cx: &mut Context<Self>) {
        if let Some(live) = self.live() {
            live.screen().grid_mut().clear_history();
            self.send(&b"\x0c"[..], cx);
        }
    }

    pub(super) fn key_down(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        // A character that takes AltGr or a dead key: it comes as text.
        if ev.prefer_character_input {
            return;
        }
        let key = ev.keystroke.key.as_str();
        let m = ev.keystroke.modifiers;
        let (mac, ctrl) = (cfg!(target_os = "macos"), m.control && !m.alt && !m.platform);
        // The clipboard's keys: Cmd on a Mac; Ctrl elsewhere, where Ctrl+C with nothing selected is the shell's.
        let clipboard = if mac { m.platform && !m.control && !m.alt } else { ctrl };
        let over = self.active.and_then(|id| self.shells.get(&id)).is_some_and(|s| s.ended.is_some());
        match key {
            "c" if clipboard && self.copy_selection(cx) => {}
            "c" if clipboard && (mac || m.shift) => {}
            "v" if clipboard => self.paste(cx),
            "insert" if m.shift && !m.control => self.paste(cx),
            "insert" if ctrl && !m.shift => _ = self.copy_selection(cx),
            "enter" if over => self.restart(cx),
            _ if over => return,
            "pageup" | "pagedown" | "home" | "end" if m.shift && !m.control && !m.alt && !self.mode_now().contains(TermMode::ALT_SCREEN) => {
                self.scroll(
                    match key {
                        "pageup" => Scroll::PageUp,
                        "pagedown" => Scroll::PageDown,
                        "home" => Scroll::Top,
                        _ => Scroll::Bottom,
                    },
                    cx,
                );
            }
            _ => match wire::encode(&ev.keystroke, self.mode_now()) {
                Some(bytes) => self.send(bytes, cx),
                None => return,
            },
        }
        cx.stop_propagation();
    }

    fn scroll(&mut self, by: Scroll, cx: &mut Context<Self>) {
        if let Some(live) = self.active.and_then(|id| self.shells.get(&id)).and_then(|s| s.live.as_ref()) {
            live.screen().scroll_display(by);
            cx.notify();
        }
    }

    pub(super) fn dragging(&self) -> bool { self.drag.is_some() }

    /// The cell under the pointer on the screen (column, line) and the same place in the grid.
    fn under(&self, position: gpui::Point<gpui::Pixels>) -> Option<((usize, usize), GridPoint, Side)> {
        let view = self.view?;
        let shell = self.active.and_then(|id| self.shells.get(&id))?;
        let screen = shell.live.as_ref()?.screen();
        let (column, line, right) = view.cell_at(position, screen.columns(), screen.screen_lines());
        let at = viewport_to_point(screen.grid().display_offset(), GridPoint::new(line, Column(column)));
        Some(((column, line), at, if right { Side::Right } else { Side::Left }))
    }

    /// Hand the mouse to the program when it asked for it. Shift keeps it for the terminal.
    fn report(&self, what: Mouse, button: u8, position: gpui::Point<gpui::Pixels>, m: gpui::Modifiers) -> bool {
        if m.shift {
            return false;
        }
        let Some((cell, ..)) = self.under(position) else { return false };
        let Some(bytes) = wire::mouse(what, button, cell, m, self.mode_now()) else { return false };
        if let Some(live) = self.live() {
            live.send(bytes);
        }
        true
    }

    pub(super) fn mouse_down(&mut self, e: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        cx.notify();
        let button = match e.button {
            MouseButton::Left => wire::LEFT,
            MouseButton::Middle => wire::MIDDLE,
            MouseButton::Right => wire::RIGHT,
            MouseButton::Navigate(_) => return,
        };
        if button == wire::LEFT && self.grab_thumb(e.position, cx) {
            return;
        }
        if self.report(Mouse::Press, button, e.position, e.modifiers) {
            self.drag = Some(Drag::Program(button));
            return;
        }
        match button {
            wire::LEFT => {}
            // As in the Windows terminal: the right button copies what is selected, else it pastes.
            wire::RIGHT => {
                if !self.copy_selection(cx) {
                    self.paste(cx);
                }
                return;
            }
            _ => return,
        }
        let Some((_, at, side)) = self.under(e.position) else { return };
        let Some(live) = self.active.and_then(|id| self.shells.get(&id)).and_then(|s| s.live.as_ref()) else { return };
        if e.modifiers.secondary(cx) {
            if let Some(url) = link_at(live, at) {
                cx.open_url(&url);
            }
            return;
        }
        let kind = match e.click_count {
            2 => SelectionType::Semantic,
            n if n >= 3 => SelectionType::Lines,
            _ if e.modifiers.alt => SelectionType::Block,
            _ => SelectionType::Simple,
        };
        let mut screen = live.screen();
        match &mut screen.selection {
            Some(selection) if e.modifiers.shift => selection.update(at, side),
            selection => *selection = Some(Selection::new(kind, at, side)),
        }
        drop(screen);
        self.copied = false;
        self.drag = Some(Drag::Select);
    }

    pub(super) fn mouse_move(&mut self, e: &MouseMoveEvent, cx: &mut Context<Self>) {
        // The button was let go outside the window.
        if e.pressed_button.is_none() {
            self.drag = None;
        }
        match self.drag {
            Some(Drag::Thumb(held)) => self.drag_thumb(e.position, held, cx),
            Some(Drag::Program(button)) => _ = self.report(Mouse::Move, button, e.position, e.modifiers),
            None => _ = self.report(Mouse::Move, wire::NONE, e.position, e.modifiers),
            Some(Drag::Select) => {
                // Past an edge, the lines beyond it come in.
                if let Some(view) = self.view {
                    if e.position.y < view.bounds.top() {
                        self.scroll(Scroll::Delta(1), cx);
                    } else if e.position.y > view.bounds.bottom() {
                        self.scroll(Scroll::Delta(-1), cx);
                    }
                }
                let Some((_, at, side)) = self.under(e.position) else { return };
                if let Some(live) = self.active.and_then(|id| self.shells.get(&id)).and_then(|s| s.live.as_ref())
                    && let Some(selection) = &mut live.screen().selection
                {
                    selection.update(at, side);
                }
                cx.notify();
            }
        }
    }

    pub(super) fn mouse_up(&mut self, e: &MouseUpEvent, cx: &mut Context<Self>) {
        if let Some(Drag::Program(button)) = self.drag.take() {
            self.report(Mouse::Release, button, e.position, e.modifiers);
        }
        if self.selected().is_none() {
            self.unselect(cx);
        }
    }

    pub(super) fn wheel(&mut self, e: &ScrollEvent, cx: &mut Context<Self>) {
        let Some(view) = self.view else { return };
        self.wheeled += e.delta.pixel_delta(view.cell.height).y / view.cell.height;
        let lines = self.wheeled.trunc() as i32;
        self.wheeled -= lines as f32;
        if lines == 0 {
            return;
        }
        let mode = self.mode_now();
        let button = if lines > 0 { wire::WHEEL_UP } else { wire::WHEEL_DOWN };
        if mode.intersects(TermMode::MOUSE_MODE) && !e.modifiers.shift {
            for _ in 0..lines.unsigned_abs() {
                self.report(Mouse::Press, button, e.position, e.modifiers);
            }
        } else if mode.contains(TermMode::ALT_SCREEN) {
            // A pager or an editor without the mouse: the wheel is its arrows.
            if let (true, Some(live)) = (mode.contains(TermMode::ALTERNATE_SCROLL), self.live()) {
                let arrow = match (lines > 0, mode.contains(TermMode::APP_CURSOR)) {
                    (true, true) => "\x1bOA",
                    (true, false) => "\x1b[A",
                    (false, true) => "\x1bOB",
                    (false, false) => "\x1b[B",
                };
                live.send(arrow.repeat(lines.unsigned_abs() as usize).into_bytes());
            }
        } else {
            self.scroll(Scroll::Delta(lines), cx);
        }
    }

    /// Lines of the screen, above it, and scrolled back.
    fn extent(&self) -> Option<(usize, usize, usize)> {
        let screen = self.active.and_then(|id| self.shells.get(&id))?.live.as_ref()?.screen();
        Some((screen.screen_lines(), screen.history_size(), screen.grid().display_offset()))
    }

    /// The end of the output is out of sight, below: new lines do not move what is read.
    pub(super) fn scrolled_back(&self) -> bool { self.extent().is_some_and(|(_, _, offset)| offset > 0) }

    pub(super) fn to_end(&mut self, cx: &mut Context<Self>) { self.scroll(Scroll::Bottom, cx); }

    fn grab_thumb(&mut self, position: gpui::Point<gpui::Pixels>, cx: &mut Context<Self>) -> bool {
        let (Some(view), Some((lines, history, offset))) = (self.view, self.extent()) else { return false };
        let track = view.track();
        let Some(thumb) = screen::thumb(track, lines, history, offset).filter(|_| position.x >= track.right() - screen::BAR) else { return false };
        let held = if position.y >= thumb.top() && position.y <= thumb.bottom() { position.y - thumb.top() } else { thumb.size.height / 2. };
        self.drag = Some(Drag::Thumb(held));
        self.drag_thumb(position, held, cx);
        true
    }

    fn drag_thumb(&mut self, position: gpui::Point<gpui::Pixels>, held: gpui::Pixels, cx: &mut Context<Self>) {
        let (Some(view), Some((lines, history, offset))) = (self.view, self.extent()) else { return };
        let track = view.track();
        let Some(thumb) = screen::thumb(track, lines, history, offset) else { return };
        let way = (track.size.height - thumb.size.height).max(px(1.));
        let down = ((position.y - held - track.top()) / way).clamp(0., 1.);
        let target = ((1. - down) * history as f32).round() as i32;
        self.scroll(Scroll::Delta(target - offset as i32), cx);
    }
}

/// Why a shell cannot start in `folder`.
pub(super) fn cannot_open(folder: &Path) -> Option<String> {
    let folder_name = folder.display();
    match probe(folder) {
        Probe::Dir => None,
        Probe::Missing => Some(format!("The folder {folder_name} is missing.")),
        Probe::Denied => Some(format!("No permission to open {folder_name}{}.", if cfg!(target_os = "macos") { " (macOS privacy settings)" } else { "" })),
        Probe::Failed(e) => Some(format!("Cannot open {folder_name}: {e}")),
    }
}

/// The web address at `at`, also when it goes on in the next row.
fn link_at(live: &Pty, at: GridPoint) -> Option<String> {
    use alacritty_terminal::term::cell::Flags;
    let screen = live.screen();
    let grid = screen.grid();
    if let Some(link) = grid[at.line][at.column].hyperlink() {
        return Some(link.uri().to_owned()).filter(|uri| is_web(uri));
    }
    let wraps = |line: Line| grid[line][screen.last_column()].flags.contains(Flags::WRAPLINE);
    let (mut first, mut last) = (at.line, at.line);
    while first > screen.topmost_line() && wraps(first - 1) {
        first -= 1;
    }
    while last < screen.bottommost_line() && wraps(last) {
        last += 1;
    }
    let mut text: Vec<char> = Vec::new();
    let mut here = 0;
    for line in first.0..=last.0 {
        for column in 0..screen.columns() {
            if (Line(line), Column(column)) == (at.line, at.column) {
                here = text.len();
            }
            text.push(grid[Line(line)][Column(column)].c);
        }
    }
    let part = |c: char| !c.is_whitespace() && !c.is_control() && !"\"'<>`│".contains(c);
    if !part(*text.get(here)?) {
        return None;
    }
    let from = text[..here].iter().rposition(|c| !part(*c)).map_or(0, |ix| ix + 1);
    let to = text[here..].iter().position(|c| !part(*c)).map_or(text.len(), |ix| here + ix);
    let word: String = text[from..to].iter().collect();
    let start = word.find("https://").or_else(|| word.find("http://"))?;
    let url = word[start..].trim_end_matches(['.', ',', ';', ':', ')', ']', '}', '!', '?']);
    is_web(url).then(|| url.to_owned())
}

fn is_web(uri: &str) -> bool { uri.starts_with("https://") || uri.starts_with("http://") }

impl Shell {
    /// Our Bash says in the title where it is and when it runs something; the title of a program is shown.
    pub(super) fn titled(&mut self, title: &str) {
        match title.strip_prefix("malachite:") {
            Some("run") => self.busy_command = true,
            Some(place) => {
                self.busy_command = false;
                self.title = None;
                // Any program can set a title, so only a folder on a drive counts, never one on the network.
                if let Some(cwd) = place.strip_prefix("cwd:").and_then(host::shell_path) {
                    self.session.cwd = cwd;
                }
            }
            None => {
                let title: String = title.chars().filter(|c| !c.is_control()).take(TITLE_CHARS).collect();
                self.title = Some(title.trim().to_owned()).filter(|t| !t.is_empty());
            }
        }
    }

    /// The folder of the shell now.
    pub(super) fn folder(&self) -> String {
        let live = self.live.as_ref().filter(|_| self.ended.is_none());
        live.and_then(|live| pty::folder_of(live.pid)).map_or_else(|| self.session.cwd.clone(), |cwd| cwd.display().to_string())
    }

    /// A program has the terminal, as far as one can tell.
    pub(super) fn busy(&self) -> bool {
        self.busy_command || self.ended.is_none() && self.live.as_ref().is_some_and(|live| live.screen().mode().contains(TermMode::ALT_SCREEN))
    }
}

/// Text from the keyboard, with dead keys, AltGr and input methods.
impl EntityInputHandler for Terminal {
    fn text_for_range(&mut self, _: std::ops::Range<usize>, _: &mut Option<std::ops::Range<usize>>, _: &mut Window, _: &mut Context<Self>) -> Option<String> { None }

    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut Context<Self>) -> Option<UTF16Selection> { Some(UTF16Selection { range: 0..0, reversed: false }) }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<std::ops::Range<usize>> {
        let shell = self.active.and_then(|id| self.shells.get(&id))?;
        (!shell.composing.is_empty()).then(|| 0..shell.composing.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(shell) = self.active.and_then(|id| self.shells.get_mut(&id)) {
            shell.composing.clear();
            cx.notify();
        }
    }

    fn replace_text_in_range(&mut self, _: Option<std::ops::Range<usize>>, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.unmark_text(window, cx);
        let text: String = text.replace('\n', "\r");
        if !text.is_empty() {
            self.send(text.into_bytes(), cx);
        }
    }

    fn replace_and_mark_text_in_range(&mut self, _: Option<std::ops::Range<usize>>, text: &str, _: Option<std::ops::Range<usize>>, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(shell) = self.active.and_then(|id| self.shells.get_mut(&id)) {
            shell.composing = text.to_owned();
            cx.notify();
        }
    }

    /// The cursor's cell, where an input method shows its list.
    fn bounds_for_range(&mut self, _: std::ops::Range<usize>, bounds: gpui::Bounds<gpui::Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<gpui::Bounds<gpui::Pixels>> {
        let view = self.view?;
        let at = self.live()?.screen().grid().cursor.point;
        let origin = bounds.origin + gpui::point(view.cell.width * at.column.0 as f32, view.cell.height * at.line.0 as f32);
        Some(gpui::Bounds::new(origin, view.cell))
    }

    fn character_index_for_point(&mut self, _: gpui::Point<gpui::Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<usize> { None }

    fn accepts_text_input(&self, _: &mut Window, _: &mut Context<Self>) -> bool { self.active.and_then(|id| self.shells.get(&id)).is_some_and(|s| s.ended.is_none()) }
}
