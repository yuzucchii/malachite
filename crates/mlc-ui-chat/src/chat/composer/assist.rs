//! `#` references and `/` prompts typed in the composer, the prompt library
//! popover (saved prompts, next steps for the last reply, templates; it also
//! hosts the delivery panel) and the next-step strip above the card.
use super::*;
use gpui::{Global, MouseDownEvent, Task};
use mlc_ui_state::{ConnectionState, DataSource};

/// Settings that keep the library across sessions.
pub(super) const SAVED_PROMPTS_SETTING: &str = "ui.saved_prompts";
pub(super) const SHOW_NEXT_STEPS_SETTING: &str = "ui.show_next_steps";

/// What the popover above the card shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Panel {
    Prompts,
    Queue,
}

/// The popover above the card (prompt library or delivery).
#[derive(Default)]
pub(super) struct Popover {
    /// Bounds of the prompt button (it toggles its own panel).
    pub(super) trigger: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Top-left of the composer card: popovers open above it.
    pub(super) origin: Rc<Cell<Option<Point<Pixels>>>>,
    pub(super) panel: Option<Panel>,
    cursor: usize,
    scroll: ScrollHandle,
}

impl Popover {
    pub(super) fn close(&mut self) {
        self.panel = None;
        self.reset_cursor();
    }

    pub(super) fn reset_cursor(&mut self) {
        self.cursor = 0;
        self.scroll = ScrollHandle::new();
    }
}

/// Saved prompts and the "show next steps" switch, shared by every chat and
/// kept in the settings ([`SAVED_PROMPTS_SETTING`], [`SHOW_NEXT_STEPS_SETTING`]).
///
/// Nothing is written before both settings were read: until then an edit is
/// shown at once and kept in `pending`, then replayed on what the settings
/// hold (a failed read is retried on the next edit, chat widget or
/// reconnect), so a session that started without its library never
/// overwrites the stored one.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Library {
    pub(super) saved: Vec<String>,
    pub(super) show_next: bool,
}

/// Whether the [`Library`] was read, and the edits waiting for it. A global
/// of its own: the chats observe only the library's content.
#[derive(Default)]
struct LibrarySync {
    load: LibraryLoad,
    /// Edits made before the settings were read, oldest first.
    pending: Vec<LibraryEdit>,
}

impl Global for LibrarySync {}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum LibraryLoad {
    /// Not read yet, or the last read failed.
    #[default]
    Unread,
    Reading,
    Loaded,
}

/// One change to the [`Library`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum LibraryEdit {
    /// Save a prompt (listed first).
    Save(String),
    Unsave(String),
    ShowNext(bool),
}

impl Library {
    fn apply(&mut self, edit: &LibraryEdit) {
        match edit {
            LibraryEdit::Save(text) => {
                if !text.trim().is_empty() && !self.saved.contains(text) {
                    self.saved.insert(0, text.clone());
                }
            }
            LibraryEdit::Unsave(text) => self.saved.retain(|s| s != text),
            LibraryEdit::ShowNext(on) => self.show_next = *on,
        }
    }
}

/// Whether the library's settings were read (edits are written).
pub(super) fn library_loaded(cx: &App) -> bool { cx.try_global::<LibrarySync>().is_some_and(|l| l.load == LibraryLoad::Loaded) }

fn set_library(lib: Library, cx: &mut App) {
    if cx.try_global::<Library>() != Some(&lib) {
        cx.set_global(lib);
    }
}

impl Global for Library {}

pub(super) fn library(cx: &App) -> Library { cx.try_global::<Library>().cloned().unwrap_or_default() }

/// Read a setting quietly: `Ok(None)` when unset, `Err` when it can't be read.
async fn read_setting(source: &Arc<dyn DataSource>, key: &str) -> Result<Option<Value>, String> {
    match source.call(Request::GetSetting { key: key.into() }).await? {
        Response::Setting(v) => Ok(v),
        other => Err(format!("unexpected response: {other:?}")),
    }
}

/// Write a setting, returning its error.
async fn write_setting(source: &Arc<dyn DataSource>, key: &str, value: Value) -> Result<(), String> {
    source.call(Request::SetSetting { key: key.into(), value }).await.map(|_| ())
}

/// Read the library from the settings unless it was read or is being read.
/// Quiet: a failed read leaves the library as it is (with its pending edits)
/// and is retried by the next call. Once read, the pending edits are replayed
/// on what the settings hold and the settings that differ are written; the
/// task resolves to that write's error. Through the store's [`DataSource`],
/// like the store's own settings (`AppStore::get_setting` would toast).
pub(super) fn load_library(store: &Entity<AppStore>, cx: &mut App) -> Task<Result<(), String>> {
    let sync = cx.default_global::<LibrarySync>();
    if sync.load != LibraryLoad::Unread {
        return Task::ready(Ok(()));
    }
    sync.load = LibraryLoad::Reading;
    let source = store.read(cx).source().clone();
    cx.spawn(async move |cx| {
        let saved = read_setting(&source, SAVED_PROMPTS_SETTING).await;
        let next = read_setting(&source, SHOW_NEXT_STEPS_SETTING).await;
        let (Ok(saved), Ok(next)) = (saved, next) else {
            cx.update(|cx| cx.default_global::<LibrarySync>().load = LibraryLoad::Unread);
            return Ok(());
        };
        let mut stored = Library::default();
        for text in saved.and_then(|v| serde_json::from_value::<Vec<String>>(v).ok()).into_iter().flatten() {
            if !text.trim().is_empty() && !stored.saved.contains(&text) {
                stored.saved.push(text);
            }
        }
        stored.show_next = next.and_then(|v| v.as_bool()).unwrap_or(false);
        let merged = cx.update(|cx| {
            let sync = cx.default_global::<LibrarySync>();
            sync.load = LibraryLoad::Loaded;
            let pending = std::mem::take(&mut sync.pending);
            let mut merged = stored.clone();
            for edit in &pending {
                merged.apply(edit);
            }
            set_library(merged.clone(), cx);
            merged
        });
        let mut result = Ok(());
        if merged.saved != stored.saved {
            result = result.and(write_setting(&source, SAVED_PROMPTS_SETTING, json!(merged.saved)).await);
        }
        if merged.show_next != stored.show_next {
            result = result.and(write_setting(&source, SHOW_NEXT_STEPS_SETTING, json!(merged.show_next)).await);
        }
        result
    })
}

/// Change the library: shown at once (observed by every chat) and written
/// when the settings were read; before that the edit waits for the read
/// (started again here if the last one failed). Resolves to the write's error.
fn update_library(store: &Entity<AppStore>, edit: LibraryEdit, cx: &mut App) -> Task<Result<(), String>> {
    let before = library(cx);
    let mut lib = before.clone();
    lib.apply(&edit);
    if lib.saved == before.saved && lib.show_next == before.show_next {
        return Task::ready(Ok(()));
    }
    set_library(lib.clone(), cx);
    if !library_loaded(cx) {
        cx.default_global::<LibrarySync>().pending.push(edit);
        return load_library(store, cx);
    }
    let source = store.read(cx).source().clone();
    let (saved, next) = (lib.saved != before.saved, lib.show_next != before.show_next);
    cx.background_spawn(async move {
        let mut result = Ok(());
        if saved {
            result = result.and(write_setting(&source, SAVED_PROMPTS_SETTING, json!(lib.saved)).await);
        }
        if next {
            result = result.and(write_setting(&source, SHOW_NEXT_STEPS_SETTING, json!(lib.show_next)).await);
        }
        result
    })
}

impl ChatWidget {
    /// Read the prompt library if it isn't (first widget, retry after a
    /// failed read); a failed write of edits made meanwhile is shown here.
    pub(super) fn ensure_library(&mut self, cx: &mut Context<Self>) {
        let task = load_library(&self.store, cx);
        self.report_library_write(task, cx);
    }

    /// Follow the store's connection: a reconnect retries reading the prompt
    /// library when it wasn't read.
    pub(in crate::chat) fn sync_connection(&mut self, cx: &mut Context<Self>) {
        let connected = matches!(self.store.read(cx).connection(), ConnectionState::Connected);
        let reconnected = connected && !self.compose.connected;
        self.compose.connected = connected;
        if reconnected && !library_loaded(cx) {
            self.ensure_library(cx);
        }
    }

    /// Change the prompt library; a failed write is shown above the composer
    /// (the change stays for this session).
    fn edit_library(&mut self, edit: LibraryEdit, cx: &mut Context<Self>) {
        let task = update_library(&self.store, edit, cx);
        self.report_library_write(task, cx);
    }

    fn report_library_write(&mut self, task: Task<Result<(), String>>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            if let Err(e) = task.await {
                let _ = this.update(cx, |this, cx| {
                    this.error = Some(format!("Couldn't save the prompt library: {}", error_text(&e)));
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

// The prefix must begin a word. Never hijack mail addresses or filesystem paths.
pub(super) fn token(text: &str, cursor: usize) -> Option<(char, Range<usize>, String)> {
    let before = text.get(..cursor)?;
    let start = before.rfind(char::is_whitespace).map_or(0, |i| i + before[i..].chars().next().unwrap().len_utf8());
    let trigger = before[start..].chars().next()?;
    if !matches!(trigger, '/' | '#' | '@') {
        return None;
    }
    let valid = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_' | '.');
    let query = &before[start + 1..];
    if !query.chars().all(valid) {
        return None;
    }
    let end = cursor + text[cursor..].find(|c| !valid(c)).unwrap_or(text.len() - cursor);
    if text[end..].starts_with(['/', '\\']) {
        return None;
    }
    Some((trigger, start..end, query.to_lowercase()))
}

// The library shortcut over a `/word` replaces that word, just like Tab.
// Explicit selections always take precedence over token detection.
fn prompt_range(text: &str, selection: Range<usize>) -> Range<usize> {
    if selection.is_empty()
        && let Some(('/', range, _)) = token(text, selection.start)
    {
        return range;
    }
    selection
}

pub(super) fn completion_text(original: &str, range: Range<usize>, text: &str) -> Option<String> {
    original.get(range.clone())?;
    let prefix = if original[..range.start].ends_with(|c: char| !c.is_whitespace()) { "\n" } else { "" };
    let after = &original[range.end..];
    let tail = if after.is_empty() || after.starts_with(char::is_alphanumeric) { " " } else { "" };
    Some(format!("{prefix}{text}{tail}"))
}

/// Keep items matching `query` (title or detail), those whose title starts with it first.
fn filter<T>(items: &mut Vec<T>, query: &str, fields: impl Fn(&T) -> (&str, &str)) {
    if query.is_empty() {
        return;
    }
    items.retain(|i| {
        let (title, detail) = fields(i);
        title.to_lowercase().contains(query) || detail.to_lowercase().contains(query)
    });
    items.sort_by_key(|i| !fields(i).0.trim_start_matches(['@', '#']).to_lowercase().starts_with(query));
}

fn category_glyph(category: &str) -> &'static str {
    match category {
        "Testing" => ic::TERMINAL,
        "Review" => ic::DIFF,
        "Design" => ic::LAYOUT,
        "Delivery" => ic::BRANCH,
        "Planning" => ic::BRAIN,
        _ => ic::SPARK,
    }
}

impl ChatWidget {
    /// `#` references and `/` prompts for the token at the caret.
    pub(super) fn token_suggestions(&self, text: &str, cursor: usize, cx: &App) -> Option<Suggestions> {
        let room = self.room?;
        let (trigger, range, query) = token(text, cursor)?;
        let s = match trigger {
            '#' => Suggestions::Reference { start: range.start, end: range.end, items: self.room_refs(room, &query, cx), query },
            '/' => Suggestions::Prompt { start: range.start, end: range.end, items: self.prompt_choices(room, &query, cx), query },
            // `@` is HEAD's mention list (handles, not display names).
            _ => return None,
        };
        (!s.is_empty()).then_some(s)
    }

    /// The project's channels and loaded forum posts matching `query`.
    fn room_refs(&self, room: Room, query: &str, cx: &App) -> Vec<RoomRef> {
        let store = self.store.read(cx);
        let Some(category) = store.category_of_room(room) else { return Vec::new() };
        let mut items = Vec::new();
        for ch in store.channels_of(category) {
            let forum = ch.kind == ChannelKind::Forum;
            let label = if forum {
                "Forum"
            } else if room.channel == ch.id {
                "Current channel"
            } else {
                "Channel"
            };
            items.push(RoomRef {
                label: ch.name.clone().into(),
                detail: ch.topic.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| label.into()).into(),
                insert: format!("#{}", ch.name),
                glyph: if forum { ic::FORUM } else { ic::channel_icon(ch.icon.as_deref()) },
                tint: if forum { None } else { ch.icon_color.clone() },
            });
            for post in store.threads_of(ch.id) {
                items.push(RoomRef {
                    label: post.title.clone().into(),
                    detail: format!("#{} · Post", ch.name).into(),
                    insert: format!("#{} › {}", ch.name, post.title),
                    glyph: ic::THREAD,
                    tint: None,
                });
            }
        }
        filter(&mut items, query, |i| (i.label.as_ref(), i.detail.as_ref()));
        items
    }

    /// Saved prompts, next steps for the last reply and the templates, matching `query`.
    pub(super) fn prompt_choices(&self, room: Room, query: &str, cx: &App) -> Vec<PromptChoice> {
        let mut items: Vec<PromptChoice> = library(cx)
            .saved
            .into_iter()
            .map(|text| PromptChoice {
                title: text.lines().next().unwrap_or("").chars().take(64).collect::<String>().into(),
                detail: "Saved".into(),
                text,
                saved: true,
                glyph: ic::STAR,
            })
            .collect();
        for p in self.next_steps_for(room, cx).into_iter().chain(suggestions::templates()) {
            items.push(PromptChoice { title: p.title.into(), glyph: category_glyph(&p.category), detail: p.category.into(), text: p.text, saved: false });
        }
        filter(&mut items, query, |i| (i.title.as_ref(), i.detail.as_ref()));
        items
    }

    /// Next steps for the latest reply: of the last delivery from this room
    /// when its route isn't Serial, else of the room's last message. The
    /// delivery's reply when it is loaded (unless this room has a newer
    /// message); when its room isn't loaded, that room's preview stands for
    /// it (no steps without one): this room's own last message isn't the reply.
    fn next_steps_for(&self, room: Room, cx: &App) -> Vec<suggestions::Prompt> {
        let s = self.store.read(cx);
        let latest = self.latest_message(room, cx);
        if self.compose.route(room).mode != QueueMode::Serial
            && let Some(d) = s.latest_delivery(room)
        {
            match s.message(d.room, d.message) {
                Some(reply) if latest.is_none_or(|m| reply.created_ms >= m.created_ms) => return suggestions::next_steps(reply),
                Some(_) => {}
                None => {
                    let Some(preview) = s.room_preview(d.room).filter(|p| !p.trim().is_empty()) else { return Vec::new() };
                    let stand_in = Message {
                        id: d.message,
                        category: s.category_of_room(d.room).or_else(|| s.agents.get(&d.agent).map(|a| a.category)).unwrap_or_default(),
                        room: d.room,
                        author: Author::Agent(d.agent),
                        created_ms: s.room_last_activity(d.room).unwrap_or_default(),
                        parts: vec![Part::Text { text: preview.to_owned() }],
                        status: if d.failed { MessageStatus::Failed { error: String::new() } } else { MessageStatus::Complete },
                        place: Default::default(),
                    };
                    return suggestions::next_steps(&stand_in);
                }
            }
        }
        latest.map(suggestions::next_steps).unwrap_or_default()
    }

    /// Open `panel` (or close it when it is open). The composer keeps the focus.
    pub(super) fn toggle_popover(&mut self, panel: Panel, w: &mut Window, cx: &mut Context<Self>) {
        let p = &mut self.compose.popover;
        let close = p.panel == Some(panel);
        p.close();
        if !close {
            p.panel = Some(panel);
            self.compose.picker = None;
            self.compose.effort.close();
        }
        w.focus(&self.composer.focus_handle(cx), cx);
        cx.notify();
    }

    /// Open or close the prompt library (⌘/).
    pub fn toggle_prompt_library(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.room.is_some() {
            self.toggle_popover(Panel::Prompts, window, cx);
        }
    }

    /// Whether the prompt library popover is open.
    pub fn is_prompt_library_open(&self) -> bool { self.compose.popover.panel == Some(Panel::Prompts) }

    /// What the prompt library lists and the range of the composer a choice replaces.
    fn library_matches(&self, cx: &App) -> Option<(Range<usize>, Vec<PromptChoice>)> {
        let room = self.room?;
        if self.compose.popover.panel != Some(Panel::Prompts) || self.compose.picker.is_some() {
            return None;
        }
        let input = self.composer.read(cx);
        if input.buffer().marked_range().is_some() {
            return None;
        }
        let items = self.prompt_choices(room, "", cx);
        (!items.is_empty()).then(|| (prompt_range(input.text(), input.buffer().selection()), items))
    }

    /// Insert `text` at `range` of the composer and close the popover.
    pub(super) fn insert_choice(&mut self, range: Range<usize>, text: &str, w: &mut Window, cx: &mut Context<Self>) {
        self.composer.update(cx, |i, cx| {
            if let Some(replacement) = completion_text(i.text(), range.clone(), text) {
                i.replace_range(range, &replacement, cx);
            }
        });
        self.compose.popover.close();
        w.focus(&self.composer.focus_handle(cx), cx);
        cx.notify();
    }

    /// Up / Down / Enter / Tab in the prompt library (`delta` 0 inserts the
    /// highlighted prompt). Returns whether the library took the key.
    pub(super) fn pick_completion(&mut self, delta: isize, w: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.composer.read(cx).is_focused(w) {
            return false;
        }
        let Some((range, items)) = self.library_matches(cx) else { return false };
        let p = &mut self.compose.popover;
        p.cursor = (p.cursor as isize + delta).rem_euclid(items.len() as isize) as usize;
        if delta == 0 {
            let text = items[p.cursor].text.clone();
            self.insert_choice(range, &text, w, cx);
        } else {
            p.scroll.scroll_to_item(p.cursor);
        }
        cx.notify();
        true
    }

    /// The SPARK button: prompt library (and the delivery panel when it was the last one open).
    pub(super) fn assist_button(&self, show_tips: bool, next: Option<&suggestions::Prompt>, cx: &Context<Self>) -> Stateful<Div> {
        let c = &cx.theme().colors;
        let active = self.compose.popover.panel.is_some();
        let shortcut = keys::label(LIBRARY_KEYS);
        let label = match next {
            Some(next) => format!("Next step · {} · {shortcut}", next.title),
            None => format!("Prompts and delivery · {shortcut}"),
        };
        control("prompt-button", label.clone(), cx)
            .w(px(PROMPT_BUTTON))
            .child(icon(ic::SPARK).text_size(px(18.)))
            .when(next.is_some(), |d| d.text_color(c.accent))
            .when(active, |d| d.bg(c.accent_subtle).text_color(c.text))
            .when(show_tips, |d| d.tooltip(Tooltip::text(label)))
            .when(self.room.is_none(), |d| d.opacity(0.5))
            .when(self.room.is_some(), |d| {
                d.on_click(cx.listener(|this, _, w, cx| {
                    let panel = this.compose.popover.panel.unwrap_or(Panel::Prompts);
                    this.toggle_popover(panel, w, cx);
                }))
            })
    }

    /// Next steps offered above an empty composer at the end of the transcript.
    pub(super) fn inline_suggestions(&self, cx: &App) -> Vec<suggestions::Prompt> {
        let Some(room) = self.room else { return Vec::new() };
        let q = self.queue_snapshot();
        if !self.composer.read(cx).is_empty()
            || !self.assist.attachments.is_empty()
            || self.tab != ChatTab::Chat
            || q.is_some_and(|q| q.paused || !q.jobs.is_empty())
            || !self.following_tail
        {
            return Vec::new();
        }
        self.next_steps_for(room, cx)
    }

    /// The strip above the card: a chip for each of the `next` steps, and the queue summary (when the queue is in use).
    pub(super) fn assist_strip(&self, next: Vec<suggestions::Prompt>, cx: &Context<Self>) -> Option<AnyElement> {
        let room = self.room?;
        let route = self.compose.route(room);
        let queue = self.queue_snapshot().filter(|q| q.paused || !q.jobs.is_empty() || route.mode != QueueMode::Serial);
        let summary = queue.map(|q| self.queue_summary(q, &route, cx));
        if next.is_empty() {
            return summary;
        }
        let t = cx.theme();
        let c = &t.colors;
        let mut bar = row()
            .w_full()
            .h(px(STEPS_ROW))
            .gap(px(6.))
            .mb(px(STEPS_GAP))
            .px(px(3.))
            .text_size(t.metrics.text_xs)
            .child(icon(ic::SPARK).text_color(c.accent).text_size(px(16.)).mr(px(2.)));
        for (ix, p) in next.into_iter().take(if self.compact_header { 2 } else { 3 }).enumerate() {
            bar = bar.child(
                control(("next-step", ix), p.title.clone(), cx)
                    .min_w_0()
                    .flex_shrink_1()
                    .h(px(STEPS_ROW))
                    .px(px(7.))
                    .rounded(t.metrics.radius_sm)
                    .child(div().min_w_0().truncate().child(p.title))
                    .tooltip(Tooltip::text(p.text.clone()))
                    .on_click(cx.listener(move |this, _, w, cx| this.insert_choice(0..0, &p.text, w, cx))),
            );
        }
        Some(column().flex_none().w_full().child(bar).children(summary).into_any_element())
    }

    /// The prompt library or the delivery panel, above the card. (Built once the card is laid out: see `render_popups`.)
    pub(super) fn assist_panel(&self, w: &Window, cx: &Context<Self>) -> Option<AnyElement> {
        let p = &self.compose.popover;
        let panel_kind = p.panel?;
        if self.compose.picker.is_some() {
            return None;
        }
        let origin = p.origin.get()?;
        let t = cx.theme();
        let c = &t.colors;
        let is_queue = panel_kind == Panel::Queue;
        let width = px(if is_queue { 510. } else { 458. }).min(w.viewport_size().width - px(24.));
        let height = (origin.y - px(16.)).max(px(212.)).min(px(448.)).min(w.viewport_size().height - px(24.));
        let mut panel = column()
            .id("composer-popover")
            .debug_selector(|| "composer-popover".into())
            .occlude()
            .w(width)
            .max_h(height)
            .rounded(px(18.))
            .bg(c.surface)
            .border_1()
            .border_color(c.border_strong)
            .shadow_lg()
            .overflow_hidden()
            .text_size(t.metrics.text_sm)
            .text_color(c.text)
            .on_mouse_down_out(cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                // Leave the prompt button to toggle its own panel.
                if this.compose.popover.trigger.get().is_some_and(|b| b.contains(&ev.position)) {
                    return;
                }
                this.compose.popover.close();
                cx.notify();
            }))
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, w, cx| {
                if ev.keystroke.key == "escape" {
                    this.compose.popover.close();
                    w.focus(&this.composer.focus_handle(cx), cx);
                    cx.stop_propagation();
                    cx.notify()
                }
            }));
        if is_queue {
            panel = panel.child(self.queue_panel(self.queue_snapshot()?, height, cx));
        } else {
            let (replace, items) = self.library_matches(cx)?;
            let cursor = p.cursor.min(items.len() - 1);
            let lib = library(cx);
            let mut head = row()
                .flex_none()
                .h(px(44.))
                .px(px(14.))
                .gap(px(9.))
                .child(icon(ic::SPARK).text_color(c.accent))
                .child(div().font_weight(FontWeight::SEMIBOLD).child("Prompt library"))
                .child(space())
                .text_size(t.metrics.text_sm);
            let show_next = lib.show_next;
            head = head.child(
                control("auto-prompts", "Toggle next steps after replies", cx)
                    .text_size(t.metrics.text_xs)
                    .child(icon(if show_next { ic::CHECK_BOX } else { ic::BOX }).text_color(if show_next { c.accent } else { c.text_muted }))
                    .child("Show in chat")
                    .tooltip(Tooltip::text("Show next steps above the composer"))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.edit_library(LibraryEdit::ShowNext(!show_next), cx);
                        w.focus(&this.composer.focus_handle(cx), cx);
                    })),
            );
            let draft = self.composer.read(cx).text().trim();
            if !draft.is_empty() && !lib.saved.iter().any(|s| s == draft) {
                head = head.child(
                    control("save-prompt", "Save draft to the prompt library", cx)
                        .text_size(t.metrics.text_xs)
                        .child(icon(ic::STAR))
                        .child("Save draft")
                        .on_click(cx.listener(|this, _, w, cx| {
                            let text = this.composer.read(cx).text().trim().to_owned();
                            this.edit_library(LibraryEdit::Save(text), cx);
                            this.compose.popover.reset_cursor();
                            w.focus(&this.composer.focus_handle(cx), cx);
                            cx.notify();
                        })),
                );
            }
            let mut list = column()
                .max_h((height - px(134.)).max(px(58.)).min(px(235.)))
                .scroll_y("completions")
                .track_scroll(&p.scroll)
                .mx(px(7.))
                .gap(px(2.));
            let footer = column()
                .flex_none()
                .px(px(15.))
                .py(px(10.))
                .gap(px(5.))
                .mt(px(6.))
                .bg(c.background)
                .text_color(c.text_muted)
                .text_size(t.metrics.text_xs)
                .child(div().line_height(px(18.)).truncate().child(items[cursor].text.clone()))
                .child(
                    row()
                        .gap(px(6.))
                        .child(icon(ic::UP).text_size(px(13.)))
                        .child(icon(ic::DOWN).text_size(px(13.)))
                        .child("Navigate")
                        .child(space())
                        .child(format!("{} to insert", keys::label("enter")))
                        .child(space())
                        .child(
                            control("prompt-delivery", "Delivery and queue", cx)
                                .h(px(26.))
                                .child(icon(ic::PROCESS_TREE))
                                .child("Delivery")
                                .tooltip(Tooltip::with_meta("Delivery and queue", keys::label(DELIVERY_KEYS)))
                                .on_click(cx.listener(|this, _, w, cx| this.toggle_popover(Panel::Queue, w, cx))),
                        ),
                );
            for (i, item) in items.into_iter().enumerate() {
                let replace = replace.clone();
                let mut line = row().flex_none().min_w_0().rounded(px(10.)).when(i == cursor, |d| d.bg(c.accent_subtle));
                if item.saved {
                    let value = item.text.clone();
                    line = line.child(
                        control(("unsave", i), "Remove saved prompt", cx).child(icon(ic::TRASH)).tooltip(Tooltip::text("Remove saved prompt")).on_click(
                            cx.listener(move |this, _, w, cx| {
                                this.edit_library(LibraryEdit::Unsave(value.clone()), cx);
                                this.compose.popover.reset_cursor();
                                w.focus(&this.composer.focus_handle(cx), cx);
                                cx.notify();
                            }),
                        ),
                    );
                }
                let text = item.text.clone();
                list = list.child(
                    line.child(
                        control(("completion", i), item.title.clone(), cx)
                            .flex_1()
                            .min_w_0()
                            .h(px(38.))
                            .px(px(10.))
                            .gap(px(10.))
                            .child(icon(item.glyph).text_color(if i == cursor { c.text } else { c.text_muted }))
                            .child(div().min_w_0().flex_1().truncate().text_color(c.text).font_weight(FontWeight::MEDIUM).child(item.title))
                            .child(div().max_w(px(155.)).truncate().text_size(t.metrics.text_xs).child(item.detail))
                            .when(i == cursor, |d| d.child(icon(ic::CARET_RIGHT).text_color(c.text_muted)))
                            .on_hover(cx.listener(move |this, hover, _, cx| {
                                if *hover && this.compose.popover.cursor != i {
                                    this.compose.popover.cursor = i;
                                    cx.notify()
                                }
                            }))
                            .on_click(cx.listener(move |this, _, w, cx| this.insert_choice(replace.clone(), &text, w, cx))),
                    ),
                );
            }
            panel = panel.child(head).child(list).child(footer);
        }
        Some(popover(origin, Anchor::BottomLeft, Some(origin.y), panel))
    }
}

/// `/compact` is a composer-level command: the slash table in `mlc-protocol` is frozen and `slash::parse`
/// leaves the word alone, so without this check the text would be posted as a message.
pub(super) fn is_compact_command(text: &str) -> bool {
    text.trim().eq_ignore_ascii_case("/compact")
}

/// The `/compact` row of the command list.
pub(super) fn compact_suggestion() -> SlashSuggestion {
    SlashSuggestion {
        command: "/compact",
        help: slash::SlashHelp { usage: "/compact", about: "Summarize this agent's earlier conversation to save tokens (nothing is deleted)" },
    }
}

/// `items` (what `slash_suggestions` found for `input`) plus `/compact` where it matches under the same
/// rules: a prefix of the word while typing it, alone once it is complete and followed by a space.
pub(super) fn with_compact(input: &str, mut items: Vec<SlashSuggestion>) -> Vec<SlashSuggestion> {
    let typed = input.trim_start();
    if !typed.starts_with('/') || typed.contains('\n') {
        return items;
    }
    let lower = typed.to_lowercase();
    let squeezed = lower.split_whitespace().collect::<Vec<_>>().join(" ");
    let word = compact_suggestion();
    if squeezed == word.command && lower.ends_with(' ') {
        return vec![word];
    }
    if word.command.starts_with(squeezed.as_str()) && !items.iter().any(|s| s.command == word.command) {
        items.push(word);
    }
    items
}

/// What a finished `/compact` shows under the composer.
fn compact_reply() -> CommandReply {
    CommandReply::Info {
        title: "Earlier turns summarized".into(),
        lines: vec!["The full conversation is kept; the model sees the summary instead".into()],
    }
}

impl ChatWidget {
    /// Run `/compact` for the room's agent: `AppStore::summarize_agent`, never a message. The line stays in the
    /// composer when there is nobody to summarize or the request fails.
    pub fn compact_command(&mut self, text: &str, cx: &mut Context<Self>) -> bool {
        let line = text.trim().to_string();
        let Some(agent) = self.agent(cx) else {
            self.assist.command = Some(CommandOutcome { line, status: CommandStatus::Failed("There is no agent in this room to summarize".into()) });
            cx.notify();
            return false;
        };
        self.error = None;
        self.composer.update(cx, |c, cx| c.clear(cx));
        let task = self.store.update(cx, |s, cx| s.summarize_agent(agent.id, cx));
        let task = cx.spawn(async move |_, _| task.await.map(|()| compact_reply()));
        self.track_command(line, true, task, cx);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{completion_text, prompt_range, token};
    #[test]
    fn prompt_shortcut_respects_selections_and_preserves_paths() {
        let draft = "Plan /review now";
        assert_eq!(prompt_range(draft, 8..8), 5..12);
        assert_eq!(prompt_range(draft, 6..8), 6..8);
        assert_eq!(prompt_range("/src/main.rs", 4..4), 4..4);
        assert_eq!(prompt_range("#general", 8..8), 8..8);
    }
    #[test]
    fn completion_preserves_punctuation_and_separates_following_words() {
        assert_eq!(completion_text("@At,", 0..3, "@Atlas").as_deref(), Some("@Atlas"));
        assert_eq!(completion_text("código", 0..0, "Review").as_deref(), Some("Review "));
        assert_eq!(completion_text("código", 7..7, "Review").as_deref(), Some("\nReview "));
        assert_eq!(completion_text("código", 2..2, "Review"), None);
    }
    #[test]
    fn cursor_aware_references() {
        let text = "Mira  #diseño ahora";
        let (trigger, range, q) = token(text, "Mira  #dis".len()).unwrap();
        assert_eq!((trigger, &text[range], q.as_str()), ('#', "#diseño", "dis"));
        assert_eq!(token("@é", 3).unwrap().2, "é");
        assert_eq!(token("/", 1).unwrap().2, "");
    }
    #[test]
    fn preserves_paths_and_addresses() {
        for s in ["foo@example", "docs/path", "#ok ", "/src/main", "https://example", "foo#id"] {
            assert!(token(s, s.len()).is_none());
        }
        assert!(token("é", 1).is_none());
    }
}

#[cfg(test)]
mod compact_tests {
    use super::*;
    use mlc_ui_state::agentic::slash_suggestions;

    #[test]
    fn compact_is_suggested_for_its_prefix_only() {
        let words = |t: &str| with_compact(t, slash_suggestions(t)).iter().map(|s| s.command).collect::<Vec<_>>();
        assert_eq!(words("/co"), ["/compact"]);
        assert_eq!(words("/COMP"), ["/compact"]);
        assert_eq!(words("/ag"), ["/agent on", "/agent off", "/agent status"]);
        assert!(words("/").contains(&"/compact"));
        assert_eq!(words("/compact "), ["/compact"]);
        assert!(words("/compactx").is_empty());
        assert!(words("hello /co").is_empty());
        assert!(words("/co\nmore").is_empty());
        assert_eq!(words("/compact").len(), 1, "never listed twice");
    }

    #[test]
    fn only_the_bare_word_is_the_command() {
        assert!(is_compact_command("/compact"));
        assert!(is_compact_command("  /Compact \n"));
        assert!(!is_compact_command("/compact everything"));
        assert!(!is_compact_command("please /compact"));
    }
}

#[cfg(test)]
mod compact_widget_tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use gpui::{TestAppContext, VisualTestContext};
    use mlc_ui_state::{BoxFuture, ConnectionState, DataSource, MockOptions, MockSource, SourceEvent};

    use super::*;

    struct Recorder {
        mock: MockSource,
        seen: Mutex<Vec<Request>>,
    }

    impl DataSource for Recorder {
        fn call(&self, request: Request) -> BoxFuture<Result<Response, String>> {
            self.seen.lock().unwrap().push(request.clone());
            self.mock.call(request)
        }
        fn events(&self) -> futures::channel::mpsc::UnboundedReceiver<SourceEvent> { self.mock.events() }
        fn connection_state(&self) -> ConnectionState { self.mock.connection_state() }
        fn name(&self) -> &'static str { "recorder" }
    }

    #[gpui::test]
    fn typing_compact_summarizes_the_agent_and_posts_nothing(cx: &mut TestAppContext) {
        let home = std::env::temp_dir().join("mlc-ui-chat-compact-home");
        // SAFETY: only this test of the lib binary sets it, to the same value.
        unsafe { std::env::set_var("MLC_HOME", home) };
        let mock = MockSource::with_options(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 });
        let rec = Arc::new(Recorder { mock, seen: Mutex::new(Vec::new()) });
        let store = cx.update(|cx| {
            mlc_ui_theme::init(cx);
            mlc_ui_kit::init(cx);
            mlc_ui_workspace::init(cx);
            let store = AppStore::init(rec.clone(), cx);
            crate::register(cx);
            store
        });
        for _ in 0..500 {
            cx.run_until_parked();
            if store.read_with(cx, |s, _| s.agents.len() >= 4 && s.connection.is_connected()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let (atlas, room) = store.read_with(cx, |s, _| {
            let a = s.agents.values().find(|a| a.spec.name == "Atlas").unwrap();
            (a.id, a.room)
        });
        rec.seen.lock().unwrap().clear();
        let (chat, vcx): (_, &mut VisualTestContext) = cx.add_window_view(|w, cx| ChatWidget::for_room(room, w, cx));
        let composer = chat.read_with(vcx, |c, _| c.composer().clone());
        composer.update(vcx, |c, cx| c.set_text("/compact", cx));

        assert!(chat.update(vcx, |c, cx| c.compact_command("/compact", cx)), "the command was taken");
        vcx.run_until_parked();

        let seen = std::mem::take(&mut *rec.seen.lock().unwrap());
        assert!(seen.iter().any(|r| matches!(r, Request::SummarizeAgent { agent } if *agent == atlas)), "{seen:?}");
        assert!(!seen.iter().any(|r| matches!(r, Request::PostMessage { .. })), "no message is posted: {seen:?}");
        assert!(composer.read_with(vcx, |c, _| c.text().is_empty()));
    }
}
