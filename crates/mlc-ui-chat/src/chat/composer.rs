//! The composer's agentic helpers (docs/specs/agentic-ui.md Parts 2, 3 and 5):
//!
//! * `/` suggestions; a line starting with `/` is parsed with
//!   [`mlc_protocol::slash`] and sent as its request through
//!   [`AppStore::run_slash`]. The answer (or error) is shown above the
//!   composer; `/agent off` on a busy agent asks before sending
//!   `confirm_busy`.
//! * `@` autocomplete: online agents first, then offline ones; `@chordinator`
//!   is always offered ([`StoreState::mention_candidates`]).
//! * Mention outcomes of a posted message: an offline agent gets a one-click
//!   "Bring online" (`AgentOn` delivering that message); an unknown name an
//!   inline error. The message itself is kept either way.
//! * Attachments: the attach button (file picker), files dropped on the
//!   composer and pasted images / files. Each is stored by mlcd right away
//!   (`AddAttachment`) and shown as a chip; the next message carries the
//!   ready ones. Files over the size limit are refused before uploading.
//!
//! Keyboard: while suggestions are shown, up / down move, enter or tab
//! accept and escape hides them (captured before the text area sees them).

use std::path::PathBuf;

use gpui::{
    AnyElement, App, ClipboardEntry, Context, ExternalPaths, IntoElement, KeyDownEvent, PathPromptOptions, SharedString, div,
    prelude::*, px,
};
use mlc_protocol::attachment::{self as att, Attachment, AttachmentKind, AttachmentSource};
use mlc_protocol::lifecycle::Lifecycle;
use mlc_protocol::slash::{self, SlashCommand, SlashError};
use mlc_protocol::*;
use mlc_ui_kit::input::{Down, Paste, Submit, Up};
use mlc_ui_kit::{Button, ButtonSize, DotStatus, IconButton, Label, LabelColor, StatusDot, icons};
use mlc_ui_state::agentic::{
    self as agentic, CommandReply, ComposerToken, MentionCandidate, PostNotice, SlashSuggestion, complete_mention, composer_token,
    error_text, post_notices, slash_suggestions,
};
use mlc_ui_theme::ActiveTheme;

use super::ChatWidget;

/// Pasted content larger than this goes to mlcd as a temporary file rather
/// than inline bytes (requests are JSON frames; bytes inflate ~3.5×).
pub const PASTE_INLINE_MAX: usize = 8 << 20;
/// At most this many `@` suggestions are listed.
pub const MAX_MENTION_SUGGESTIONS: usize = 8;

/// What the suggestion list above the composer shows.
#[derive(Clone, Debug, PartialEq)]
pub enum Suggestions {
    /// `/` commands matching what is typed.
    Slash(Vec<SlashSuggestion>),
    /// Agents for the `@` token starting at byte `start`.
    Mention { start: usize, query: String, items: Vec<MentionCandidate> },
}

impl Suggestions {
    pub fn len(&self) -> usize {
        match self {
            Suggestions::Slash(v) => v.len(),
            Suggestions::Mention { items, .. } => items.len(),
        }
    }
    pub fn is_empty(&self) -> bool { self.len() == 0 }
}

/// A slash command typed in the composer and what came of it.
#[derive(Clone, Debug, PartialEq)]
pub struct CommandOutcome {
    /// The line as typed.
    pub line: String,
    pub status: CommandStatus,
}

#[derive(Clone, Debug, PartialEq)]
pub enum CommandStatus {
    Running,
    Done(CommandReply),
    Failed(String),
}

/// A mention outcome shown under the composer after posting.
#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    pub notice: PostNotice,
    /// "Bring online" was clicked and the answer is pending.
    pub busy: bool,
    /// Why bringing the agent online failed.
    pub error: Option<String>,
}

/// A file or paste waiting to go out with the next message.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingAttachment {
    /// Stable key for removal while the upload runs.
    pub key: u64,
    pub name: String,
    pub size: Option<u64>,
    pub state: AttachmentState,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AttachmentState {
    Uploading,
    Ready(Attachment),
    Failed(String),
}

/// Composer state beyond its text.
#[derive(Default)]
pub(super) struct Assist {
    selected: usize,
    /// Escape hid the suggestions; typing shows them again.
    dismissed: bool,
    command: Option<CommandOutcome>,
    /// Bumped per command so a late answer doesn't overwrite a newer one.
    command_seq: u64,
    notices: Vec<Notice>,
    attachments: Vec<PendingAttachment>,
    next_key: u64,
    /// `attachments.max_bytes` (fetched when the widget is built).
    max_bytes: Option<u64>,
    /// The project the chips were attached in (attachments belong to one).
    category: Option<CategoryId>,
}

impl Assist {
    /// The widget shows another room (of `category`): what was said about the
    /// last room goes (suggestion state, the command answer, mention notices,
    /// with any late answers ignored); chips stay only within the same project.
    pub(super) fn room_changed(&mut self, category: Option<CategoryId>) {
        self.selected = 0;
        self.dismissed = false;
        self.command = None;
        self.command_seq += 1;
        self.notices.clear();
        if category != self.category {
            self.attachments.clear();
            self.category = category;
        }
    }
}

fn squeeze(s: &str) -> String { s.trim_start().to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ") }

fn dot(l: Lifecycle) -> DotStatus {
    match l {
        Lifecycle::OnlineIdle => DotStatus::Online,
        Lifecycle::Busy => DotStatus::Busy,
        Lifecycle::Error => DotStatus::Error,
        Lifecycle::Offline => DotStatus::Offline,
    }
}

fn lifecycle_word(l: Lifecycle) -> &'static str {
    match l {
        Lifecycle::OnlineIdle => "online",
        Lifecycle::Busy => "busy",
        Lifecycle::Error => "error",
        Lifecycle::Offline => "offline",
    }
}

/// `image/png` → `png`, `image/svg+xml` → `svg`, `image/jpeg` → `jpg`.
fn image_extension(mime: &str) -> &str {
    match mime.rsplit('/').next().unwrap_or("png") {
        "jpeg" => "jpg",
        "svg+xml" => "svg",
        other => other,
    }
}

fn kind_glyph(kind: Option<AttachmentKind>) -> &'static str {
    match kind {
        Some(AttachmentKind::Image) => icons::IMAGE,
        Some(AttachmentKind::Text) => icons::FILE,
        Some(AttachmentKind::Pdf | AttachmentKind::Html) => icons::DOCUMENT,
        _ => icons::FILE,
    }
}

impl ChatWidget {
    pub(super) fn init_assist(&mut self, cx: &mut Context<Self>) {
        let task = self.store.update(cx, |s, cx| s.attachment_max_bytes(cx));
        cx.spawn(async move |this, cx| {
            let max = task.await;
            let _ = this.update(cx, |this, _| this.assist.max_bytes = Some(max));
        })
        .detach();
    }

    /// The composer's text changed: show suggestions again from the top.
    pub(super) fn composer_changed(&mut self, cx: &mut Context<Self>) {
        self.assist.selected = 0;
        self.assist.dismissed = false;
        cx.notify();
    }

    fn category(&self, cx: &App) -> Option<CategoryId> { self.store.read(cx).category_of_room(self.room?) }

    // ───────────────────────────── suggestions ─────────────────────────────

    /// What the suggestion list shows for the composer's text and caret
    /// (`None` when hidden).
    pub fn suggestions(&self, cx: &App) -> Option<Suggestions> {
        if self.assist.dismissed || self.room.is_none() {
            return None;
        }
        let c = self.composer.read(cx);
        let (text, cursor) = (c.text(), c.cursor_offset());
        let s = match composer_token(text, cursor)? {
            ComposerToken::Slash => Suggestions::Slash(slash_suggestions(text)),
            ComposerToken::Mention { start, query } => {
                let mut items = self.store.read(cx).mention_candidates(self.category(cx)?, &query);
                items.truncate(MAX_MENTION_SUGGESTIONS);
                Suggestions::Mention { start, query, items }
            }
        };
        (!s.is_empty()).then_some(s)
    }

    /// Index of the highlighted suggestion.
    pub fn selected_suggestion(&self, cx: &App) -> usize {
        let n = self.suggestions(cx).map_or(0, |s| s.len());
        self.assist.selected.min(n.saturating_sub(1))
    }

    /// Move the highlight (wrapping). Returns `false` when no list is shown.
    pub fn move_suggestion(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        let Some(s) = self.suggestions(cx) else { return false };
        let n = s.len() as isize;
        let cur = self.selected_suggestion(cx) as isize;
        self.assist.selected = (cur + delta).rem_euclid(n) as usize;
        cx.notify();
        true
    }

    /// Hide the list until the text changes. Returns whether one was shown.
    pub fn dismiss_suggestions(&mut self, cx: &mut Context<Self>) -> bool {
        if self.suggestions(cx).is_none() {
            return false;
        }
        self.assist.dismissed = true;
        cx.notify();
        true
    }

    /// Put suggestion `ix` (default: the highlighted one) into the composer.
    /// Returns `false` (so enter sends) when there is nothing to complete:
    /// no list, or the command / name is already typed in full.
    pub fn accept_suggestion(&mut self, ix: Option<usize>, cx: &mut Context<Self>) -> bool {
        let Some(s) = self.suggestions(cx) else { return false };
        let ix = ix.unwrap_or_else(|| self.selected_suggestion(cx)).min(s.len() - 1);
        let (text, cursor) = {
            let c = self.composer.read(cx);
            (c.text().to_string(), c.cursor_offset())
        };
        let (new_text, new_cursor) = match &s {
            Suggestions::Slash(items) => {
                let item = items[ix];
                let takes_args = item.help.usage.len() > item.command.len();
                let typed = squeeze(&text);
                if typed.starts_with(&format!("{} ", item.command)) || (typed == item.command && !takes_args) {
                    return false;
                }
                let completion = if takes_args { format!("{} ", item.command) } else { item.command.to_string() };
                let len = completion.len();
                (completion, len)
            }
            // Typed in full: enter sends.
            Suggestions::Mention { query, items, .. } if query.to_lowercase() == items[ix].handle => return false,
            Suggestions::Mention { start, items, .. } => complete_mention(&text, *start, cursor, &items[ix].handle),
        };
        self.composer.update(cx, |c, cx| {
            c.set_text(new_text, cx);
            c.set_cursor(new_cursor, cx);
        });
        self.assist.selected = 0;
        cx.notify();
        true
    }

    // ───────────────────────────── sending ─────────────────────────────

    /// Send `text` (and, from the composer, the ready attachments). A
    /// composer line starting with `/` that names a command runs it instead.
    pub(super) fn send_text(&mut self, text: String, from_composer: bool, cx: &mut Context<Self>) -> bool {
        let Some(room) = self.room else { return false };
        let text = text.trim_end().to_string();
        let attaching = from_composer && !self.assist.attachments.is_empty();
        if text.trim().is_empty() && !attaching {
            return false;
        }
        if !self.store.read(cx).connection.is_connected() {
            // Fail fast instead of waiting for the source's reconnect timeout.
            self.error = Some("Not connected to mlcd: message not sent".into());
            cx.notify();
            return false;
        }
        if from_composer && let Some(parsed) = slash::parse(&text) {
            return self.run_command_line(text, parsed, cx);
        }
        if attaching {
            let waiting = |f: fn(&AttachmentState) -> bool| self.assist.attachments.iter().any(|a| f(&a.state));
            let problem = if waiting(|s| matches!(s, AttachmentState::Uploading)) {
                Some("Attachments are still uploading: message not sent")
            } else if waiting(|s| matches!(s, AttachmentState::Failed(_))) {
                Some("Remove the attachments that failed before sending")
            } else {
                None
            };
            if let Some(p) = problem {
                self.error = Some(p.into());
                cx.notify();
                return false;
            }
        }
        let sent = if from_composer { std::mem::take(&mut self.assist.attachments) } else { Vec::new() };
        let ids: Vec<AttachmentId> = sent
            .iter()
            .filter_map(|a| match &a.state {
                AttachmentState::Ready(a) => Some(a.id.clone()),
                _ => None,
            })
            .collect();
        self.error = None;
        self.assist.notices.clear();
        self.list.set_follow_mode(gpui::FollowMode::Tail);
        if from_composer {
            self.composer.update(cx, |c, cx| c.clear(cx));
        }
        cx.notify();
        let task = self.store.update(cx, |s, cx| s.post_message(room, text.clone(), ids, cx));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                // Answers about a room no longer shown stay there.
                let here = this.room == Some(room);
                match res {
                    Ok(posted) if here => {
                        this.assist.notices = post_notices(&posted).into_iter().map(|n| Notice { notice: n, busy: false, error: None }).collect()
                    }
                    Ok(_) => {}
                    Err(e) => {
                        this.error = Some(format!("Send failed: {}", error_text(&e)));
                        if from_composer && here {
                            this.restore_unsent(&text, cx);
                            let mut back = sent;
                            back.append(&mut this.assist.attachments);
                            this.assist.attachments = back;
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        true
    }

    fn run_command_line(&mut self, line: String, parsed: Result<SlashCommand, SlashError>, cx: &mut Context<Self>) -> bool {
        let command = match parsed {
            Ok(c) => c,
            Err(SlashError(e)) => {
                // Keep the line for fixing.
                self.assist.command = Some(CommandOutcome { line, status: CommandStatus::Failed(e) });
                cx.notify();
                return false;
            }
        };
        let Some(category) = self.category(cx) else { return false };
        self.error = None;
        self.composer.update(cx, |c, cx| c.clear(cx));
        let task = self.store.update(cx, |s, cx| s.run_slash(command, category, cx));
        self.track_command(line, true, task, cx);
        true
    }

    /// Show `task`'s answer as the current command outcome.
    fn track_command(&mut self, line: String, restore_on_error: bool, task: gpui::Task<Result<CommandReply, String>>, cx: &mut Context<Self>) {
        self.assist.command_seq += 1;
        let seq = self.assist.command_seq;
        self.assist.command = Some(CommandOutcome { line: line.clone(), status: CommandStatus::Running });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.assist.command_seq != seq {
                    return;
                }
                let status = match res {
                    Ok(r) => CommandStatus::Done(r),
                    Err(e) => {
                        if restore_on_error {
                            this.restore_unsent(&line, cx);
                        }
                        CommandStatus::Failed(error_text(&e).to_string())
                    }
                };
                this.assist.command = Some(CommandOutcome { line, status });
                cx.notify();
            });
        })
        .detach();
    }

    /// The last slash command and its answer.
    pub fn command_outcome(&self) -> Option<&CommandOutcome> { self.assist.command.as_ref() }

    pub fn dismiss_command(&mut self, cx: &mut Context<Self>) {
        self.assist.command = None;
        cx.notify();
    }

    /// Answer "Turn off anyway" to a `/agent off` that asked first.
    pub fn confirm_agent_off(&mut self, cx: &mut Context<Self>) {
        let Some(CommandOutcome { line, status: CommandStatus::Done(CommandReply::NeedsConfirm { agent, name, .. }) }) = self.assist.command.clone()
        else {
            return;
        };
        let task = self.store.update(cx, |s, cx| s.agent_off(agent, true, cx));
        let store = self.store.clone();
        let command = SlashCommand::AgentOff { name: name.trim_start_matches('@').to_string(), confirm: true };
        let described = cx.spawn(async move |_, cx| match task.await {
            Ok(sw) => store.read_with(cx, |s, _| agentic::describe_reply(s, &command, &Response::AgentSwitched(sw), now_ms())),
            Err(e) => Err(e),
        });
        self.track_command(line, false, described, cx);
    }

    // ───────────────────────────── mention notices ─────────────────────────────

    /// Mention outcomes of the last posted message that need attention.
    pub fn notices(&self) -> &[Notice] { &self.assist.notices }

    pub fn dismiss_notice(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.assist.notices.len() {
            self.assist.notices.remove(ix);
            cx.notify();
        }
    }

    /// "Bring online" on notice `ix`: `AgentOn` delivering the message that
    /// mentioned the agent. The notice goes away when it worked.
    pub fn bring_online(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(Notice { notice: PostNotice::BringOnline { agent, message, .. }, busy: false, .. }) = self.assist.notices.get(ix).cloned() else {
            return;
        };
        self.assist.notices[ix].busy = true;
        self.assist.notices[ix].error = None;
        cx.notify();
        let task = self.store.update(cx, |s, cx| s.agent_on(AgentRef::Id { id: agent }, Some(message), cx));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| {
                let pos = this.assist.notices.iter().position(|n| matches!(&n.notice, PostNotice::BringOnline { agent: a, .. } if *a == agent));
                if let Some(pos) = pos {
                    match res {
                        Ok(_) => {
                            this.assist.notices.remove(pos);
                        }
                        Err(e) => {
                            let n = &mut this.assist.notices[pos];
                            n.busy = false;
                            n.error = Some(error_text(&e).to_string());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    // ───────────────────────────── attachments ─────────────────────────────

    /// Files and pastes waiting to go out with the next message.
    pub fn pending_attachments(&self) -> &[PendingAttachment] { &self.assist.attachments }

    pub fn remove_attachment(&mut self, key: u64, cx: &mut Context<Self>) {
        self.assist.attachments.retain(|a| a.key != key);
        cx.notify();
    }

    fn push_attachment(&mut self, name: String, size: Option<u64>, state: AttachmentState) -> u64 {
        self.assist.next_key += 1;
        let key = self.assist.next_key;
        self.assist.attachments.push(PendingAttachment { key, name, size, state });
        key
    }

    fn check_size(&self, name: &str, size: u64) -> Option<String> {
        self.assist.max_bytes.filter(|max| size > *max).map(|max| att::too_large(name, size, max))
    }

    /// Attach files (picker, drop, pasted file references).
    pub fn attach_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        for path in paths {
            let name = att::clean_name(&path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), "file");
            let meta = std::fs::metadata(&path);
            let refused = match &meta {
                Ok(m) if m.is_dir() => Some(format!("{name} is a folder; attach files one by one")),
                Ok(m) => self.check_size(&name, m.len()),
                Err(e) => Some(format!("can't read {name}: {e}")),
            };
            let size = meta.ok().map(|m| m.len());
            if let Some(e) = refused {
                self.push_attachment(name, size, AttachmentState::Failed(e));
                continue;
            }
            let key = self.push_attachment(name, size, AttachmentState::Uploading);
            self.upload(key, AttachmentSource::Path { path }, None, cx);
        }
        cx.notify();
    }

    /// Attach pasted content as a file called `name`.
    pub fn attach_bytes(&mut self, name: String, data: Vec<u8>, cx: &mut Context<Self>) {
        let name = att::clean_name(&name, "pasted");
        let size = data.len() as u64;
        if let Some(e) = self.check_size(&name, size) {
            self.push_attachment(name, Some(size), AttachmentState::Failed(e));
            cx.notify();
            return;
        }
        let key = self.push_attachment(name.clone(), Some(size), AttachmentState::Uploading);
        if data.len() > PASTE_INLINE_MAX {
            // mlcd names a file by its file name, so the paste goes in a folder
            // of its own under its real name (`pasted.png`), removed afterwards.
            let dir = std::env::temp_dir().join(format!("malachite-paste-{}-{key}", std::process::id()));
            let tmp = dir.join(&name);
            match std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&tmp, &data)) {
                Ok(()) => self.upload(key, AttachmentSource::Path { path: tmp }, Some(dir), cx),
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&dir);
                    self.finish_upload(key, Err(format!("can't stage the paste: {e}")))
                }
            }
        } else {
            self.upload(key, AttachmentSource::Bytes { name, data }, None, cx);
        }
        cx.notify();
    }

    /// Upload `source` for chip `key`; `cleanup` (a staging folder) is removed
    /// once mlcd answered.
    fn upload(&mut self, key: u64, source: AttachmentSource, cleanup: Option<PathBuf>, cx: &mut Context<Self>) {
        let Some(category) = self.category(cx) else {
            if let Some(dir) = cleanup {
                let _ = std::fs::remove_dir_all(dir);
            }
            self.finish_upload(key, Err("open a channel of a project to attach files".into()));
            return;
        };
        self.assist.category = Some(category);
        let task = self.store.update(cx, |s, cx| s.add_attachment(category, source, cx));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            if let Some(dir) = cleanup {
                let _ = std::fs::remove_dir_all(dir);
            }
            let _ = this.update(cx, |this, cx| {
                this.finish_upload(key, res);
                cx.notify();
            });
        })
        .detach();
    }

    fn finish_upload(&mut self, key: u64, res: Result<Attachment, String>) {
        let Some(p) = self.assist.attachments.iter_mut().find(|a| a.key == key) else { return };
        p.state = match res {
            Ok(a) => {
                p.size = Some(a.size);
                p.name = a.name.clone();
                AttachmentState::Ready(a)
            }
            Err(e) => AttachmentState::Failed(error_text(&e).to_string()),
        };
    }

    /// Ask for files to attach (the platform's file picker).
    pub fn pick_files(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: true, prompt: Some("Attach".into()) });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                let _ = this.update(cx, |this, cx| this.attach_paths(paths, cx));
            }
        })
        .detach();
    }

    /// Paste images or file references from the clipboard as attachments.
    /// Returns `false` when the clipboard holds only text (the text area pastes it).
    pub fn paste_attachments(&mut self, cx: &mut Context<Self>) -> bool {
        if self.room.is_none() {
            return false;
        }
        let Some(item) = cx.read_from_clipboard() else { return false };
        let mut took = false;
        for entry in item.entries() {
            match entry {
                ClipboardEntry::Image(img) => {
                    self.attach_bytes(format!("pasted.{}", image_extension(img.format().mime_type())), img.bytes().to_vec(), cx);
                    took = true;
                }
                ClipboardEntry::ExternalPaths(p) if !p.paths().is_empty() => {
                    self.attach_paths(p.paths().to_vec(), cx);
                    took = true;
                }
                _ => {}
            }
        }
        took
    }

    // ───────────────────────────── rendering ─────────────────────────────

    /// Wrap the composer box with the suggestion keys, paste and drop handling.
    pub(super) fn composer_handlers(&self, el: gpui::Stateful<gpui::Div>, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let accent = cx.theme().colors.accent;
        el.capture_action(cx.listener(|this, _: &Up, _, cx| {
            if this.move_suggestion(-1, cx) {
                cx.stop_propagation();
            }
        }))
        .capture_action(cx.listener(|this, _: &Down, _, cx| {
            if this.move_suggestion(1, cx) {
                cx.stop_propagation();
            }
        }))
        .capture_action(cx.listener(|this, _: &Submit, _, cx| {
            if this.accept_suggestion(None, cx) {
                cx.stop_propagation();
            }
        }))
        .capture_action(cx.listener(|this, _: &Paste, _, cx| {
            if this.paste_attachments(cx) {
                cx.stop_propagation();
            }
        }))
        .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
            let m = &ev.keystroke.modifiers;
            if m.control || m.alt || m.platform || m.shift {
                return;
            }
            let handled = match ev.keystroke.key.as_str() {
                "tab" => this.accept_suggestion(None, cx),
                "escape" => this.dismiss_suggestions(cx),
                _ => false,
            };
            if handled {
                cx.stop_propagation();
            }
        }))
        .drag_over::<ExternalPaths>(move |style, _, _, _| style.border_color(accent))
        .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| this.attach_paths(paths.paths().to_vec(), cx)))
    }

    /// The attach button of the composer toolbar.
    pub(super) fn render_attach_button(&self, cx: &mut Context<Self>) -> AnyElement {
        IconButton::new("chat-attach", icons::PLUS)
            .disabled(self.room.is_none())
            .on_click(cx.listener(|this, _, _, cx| this.pick_files(cx)))
            .into_any_element()
    }

    /// Suggestions, shown inside the composer box above the text.
    pub(super) fn render_suggestions(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let s = self.suggestions(cx)?;
        let selected = self.selected_suggestion(cx);
        let t = cx.theme();
        let c = &t.colors;
        let mut col = div().id("chat-suggestions").flex().flex_col().max_h(px(240.)).overflow_y_scroll().pb(px(4.)).border_b_1().border_color(c.border);
        let row = |ix: usize| {
            div()
                .id(("chat-suggestion", ix))
                .flex()
                .items_center()
                .gap(px(8.))
                .px(px(8.))
                .py(px(3.))
                .rounded(t.metrics.radius)
                .cursor_pointer()
                .when(ix == selected, |d| d.bg(c.selected))
                .hover(|d| d.bg(c.hover))
        };
        match &s {
            Suggestions::Slash(items) => {
                for (ix, item) in items.iter().enumerate() {
                    col = col.child(
                        row(ix)
                            .child(Label::new(item.help.usage).mono().small())
                            .child(div().flex_1().min_w_0().child(Label::faint(item.help.about).small().truncate()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.accept_suggestion(Some(ix), cx);
                            })),
                    );
                }
            }
            Suggestions::Mention { items, .. } => {
                for (ix, item) in items.iter().enumerate() {
                    let same = item.handle == item.name.to_lowercase();
                    let state = if item.builtin { format!("{} · built-in", lifecycle_word(item.lifecycle)) } else { lifecycle_word(item.lifecycle).to_string() };
                    col = col.child(
                        row(ix)
                            .child(StatusDot::new(dot(item.lifecycle)))
                            .child(Label::new(format!("@{}", item.handle)).small())
                            .when(!same, |d| d.child(Label::faint(item.name.clone()).small()))
                            .child(div().flex_1())
                            .child(Label::faint(state).small())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.accept_suggestion(Some(ix), cx);
                            })),
                    );
                }
            }
        }
        Some(col.into_any_element())
    }

    /// Pending attachment chips, inside the composer box.
    pub(super) fn render_attachments(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.assist.attachments.is_empty() {
            return None;
        }
        let t = cx.theme();
        let c = &t.colors;
        let mut row = div().flex().flex_wrap().gap(px(6.));
        for a in &self.assist.attachments {
            let key = a.key;
            let (kind, detail, color) = match &a.state {
                AttachmentState::Uploading => (None, "uploading…".to_string(), LabelColor::Faint),
                AttachmentState::Ready(att) => (Some(att.kind), format!("{} · {}", att::human_size(att.size), att.mime), LabelColor::Faint),
                AttachmentState::Failed(e) => (None, e.clone(), LabelColor::Danger),
            };
            let failed = matches!(a.state, AttachmentState::Failed(_));
            row = row.child(
                div()
                    .id(("chat-attachment", key))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .max_w(px(420.))
                    .pl(px(8.))
                    .pr(px(2.))
                    .py(px(2.))
                    .rounded(t.metrics.radius)
                    .border_1()
                    .border_color(if failed { c.danger } else { c.border })
                    .bg(c.elevated)
                    .child(Label::muted(kind_glyph(kind)).small())
                    .child(Label::new(a.name.clone()).small().truncate())
                    .child(div().min_w_0().child(Label::new(detail).color(color).small().truncate()))
                    .child(IconButton::new(("chat-attachment-remove", key), icons::CLOSE).size(ButtonSize::Sm).on_click(cx.listener(move |this, _, _, cx| {
                        this.remove_attachment(key, cx)
                    }))),
            );
        }
        Some(row.into_any_element())
    }

    /// Slash command answer and mention notices, above the composer box.
    pub(super) fn render_assist_cards(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.assist.command.is_none() && self.assist.notices.is_empty() {
            return None;
        }
        let t = cx.theme();
        let c = &t.colors;
        let card = || div().flex().flex_col().gap(px(4.)).mb(px(6.)).px(px(10.)).py(px(6.)).rounded(t.metrics.radius).border_1().border_color(c.border).bg(c.surface);
        let mut col = div().flex().flex_col();
        if let Some(cmd) = &self.assist.command {
            let head = div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(div().flex_1().min_w_0().child(Label::faint(cmd.line.clone()).mono().small().truncate()))
                .child(IconButton::new("chat-command-dismiss", icons::CLOSE).on_click(cx.listener(|this, _, _, cx| this.dismiss_command(cx))));
            let mut body = card().id("chat-command").child(head);
            body = match &cmd.status {
                CommandStatus::Running => body.child(Label::faint("Running…").small()),
                CommandStatus::Failed(e) => body.child(Label::new(e.clone()).color(LabelColor::Danger).small()),
                CommandStatus::Done(CommandReply::Info { title, lines }) => {
                    body.child(Label::new(title.clone()).small().bold()).children(lines.iter().map(|l| Label::muted(l.clone()).small()))
                }
                CommandStatus::Done(CommandReply::Refused { reason }) => body.child(Label::new(reason.clone()).color(LabelColor::Warning).small()),
                CommandStatus::Done(CommandReply::NeedsConfirm { name, reason, .. }) => body.child(Label::new(reason.clone()).color(LabelColor::Warning).small()).child(
                    div()
                        .flex()
                        .gap(px(6.))
                        .child(Button::danger("chat-confirm-off", SharedString::from(format!("Turn {name} off anyway"))).size(ButtonSize::Sm).on_click(
                            cx.listener(|this, _, _, cx| this.confirm_agent_off(cx)),
                        ))
                        .child(Button::ghost("chat-confirm-cancel", "Cancel").size(ButtonSize::Sm).on_click(cx.listener(|this, _, _, cx| this.dismiss_command(cx)))),
                ),
            };
            col = col.child(body);
        }
        for (ix, n) in self.assist.notices.iter().enumerate() {
            let line = div().flex().items_center().gap(px(6.));
            let line = match &n.notice {
                PostNotice::BringOnline { name, lifecycle, .. } => {
                    let why = if *lifecycle == Lifecycle::Error { "stopped on an error" } else { "offline" };
                    line.child(StatusDot::new(dot(*lifecycle)))
                        .child(div().flex_1().min_w_0().child(Label::new(format!("@{} is {why}: not delivered yet", mlc_protocol::mention::handle(name))).small()))
                        .child(
                            Button::primary(("chat-bring-online", ix), if n.busy { "Starting…" } else { "Bring online" })
                                .size(ButtonSize::Sm)
                                .disabled(n.busy)
                                .on_click(cx.listener(move |this, _, _, cx| this.bring_online(ix, cx))),
                        )
                }
                PostNotice::Unknown { error, .. } => line.child(div().flex_1().min_w_0().child(Label::new(error.clone()).color(LabelColor::Danger).small())),
                PostNotice::NotRouted { reason } => line.child(div().flex_1().min_w_0().child(Label::new(reason.clone()).color(LabelColor::Warning).small())),
            };
            let line = line.child(IconButton::new(("chat-notice-dismiss", ix), icons::CLOSE).on_click(cx.listener(move |this, _, _, cx| this.dismiss_notice(ix, cx))));
            col = col.child(
                card()
                    .id(("chat-notice", ix))
                    .child(line)
                    .when_some(n.error.clone(), |d, e| d.child(Label::new(e).color(LabelColor::Danger).small())),
            );
        }
        Some(col.into_any_element())
    }
}
