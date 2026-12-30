//! Settings → *Permissions* (cmd-6): the commands agents never run, what they are told instead, commands approved
//! ahead of time, the read-only rules of `policy.toml` and the approval timeout (docs/specs/autonomy.md §4.4, §5).
//!
//! * **Blocked commands**: one row per default group, then the owner's own blocks. A critical row (deleting, killing,
//!   admin, disks, persistence, security) shows a lock and its switch can't be turned off; every row's "Instead" text
//!   can be edited (Enter or Save), and a changed default text can be reset. "Add blocked command" opens a small
//!   form under the list. Every change is one `SetBlocks` built from what the daemon last answered
//!   ([`blocks_with_instead`], [`unblocked_with`], …); the page shows only what the daemon answers.
//! * **Pre-approved**: the stored "allow always" signatures with their scope, each revocable, and a box that approves
//!   a command ahead of time everywhere or in the open project (`AddApproval`; the daemon refuses a blocked command).
//! * **Advanced rules**: the `[[rule]]` tables in English, read-only, with "Edit policy.toml".
//! * **Approval timeout**: off by default; switching it on suggests 30 minutes (`approvals.timeout`, at least 5).
//!   When it runs out the harness takes each card's recommended option. Commands, plans and questions can each have
//!   their own (`approvals.timeout.command|plan|question`: a duration, "never", or empty for the general one; §5.1).
//!
//! The page is its own entity ([`PermissionsPage`]), like Models. It talks to the source quietly (an error is one
//! line under the section, not the status bar), and an mlcd without `policy.edit.v1` gets the controls off and a
//! line saying to update it.

use std::collections::{HashMap, HashSet};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, Div, Entity, Focusable as _, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Render, Role,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px, relative,
};
use mlc_protocol::locks::{self, ApprovalEntry, Block, LockRow, PolicyView};
use mlc_protocol::tuning::settings::{APPROVALS_TIMEOUT, APPROVALS_TIMEOUT_COMMAND, APPROVALS_TIMEOUT_PLAN, APPROVALS_TIMEOUT_QUESTION};
use mlc_protocol::tuning::{MIN_TIMEOUT_MINUTES, SUGGESTED_TIMEOUT_MINUTES, TimeoutSetting};
use mlc_protocol::{CategoryId, PermissionScope, Request, Response};
use mlc_ui_kit::{Button, ButtonSize, ButtonVariant, InputEvent, Switch, TabItem, Tabs, TabsVariant, TextInput, icons as ic};
use mlc_ui_state::{AppStore, StoreEvent, is_unsupported};
use mlc_ui_theme::ActiveTheme as _;
use serde_json::Value;

use super::super::MalachiteRoot;
use super::{ROW_INSET, SECTION_GAP, SECTION_INNER, Settings, glyph, line, page_heading, page_scroll, stack, table};

/// The suggested timeout as the box shows it.
fn suggested() -> String { TimeoutSetting::Minutes(SUGGESTED_TIMEOUT_MINUTES).describe() }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Load {
    Loading,
    Ready,
    /// The daemon did not answer, or does not know the requests.
    Failed,
}

/// Where an approval made on this page applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reach {
    Everywhere,
    Project,
}

/// The kinds of prompt with their own timeout: setting key, the row's words, its element id.
const KINDS: [(&str, &str, &str); 3] = [
    (APPROVALS_TIMEOUT_COMMAND, "Commands", "permissions-timeout-command"),
    (APPROVALS_TIMEOUT_PLAN, "Plans", "permissions-timeout-plan"),
    (APPROVALS_TIMEOUT_QUESTION, "Questions", "permissions-timeout-question"),
];

/// One kind's timeout box (`approvals.timeout.<kind>`).
struct KindBox {
    key: &'static str,
    label: &'static str,
    id: &'static str,
    /// What the daemon holds.
    saved: TimeoutSetting,
    input: Entity<TextInput>,
}

/// The open Permissions page (kept in the dialog's `Settings`).
pub(super) struct Permissions {
    page: Entity<PermissionsPage>,
}

/// One row's "Instead" box.
struct InsteadBox {
    input: Entity<TextInput>,
    _sub: Subscription,
}

/// Settings → Permissions.
pub(super) struct PermissionsPage {
    store: Entity<AppStore>,
    load: Load,
    loads: u64,
    timeout_loads: u64,
    /// What the daemon last answered.
    view: PolicyView,
    /// The daemon predates `policy.edit.v1`.
    outdated: bool,
    /// Per row (keyed by its first name).
    boxes: HashMap<String, InsteadBox>,
    /// The groups shown with all their names and their text.
    open: HashSet<String>,
    /// Finds a command, or a group, in the table.
    filter: Entity<TextInput>,
    /// The add form is open.
    adding: bool,
    add_pattern: Entity<TextInput>,
    add_instead: Entity<TextInput>,
    approve: Entity<TextInput>,
    reach: Reach,
    /// Writes not answered yet (the controls wait).
    busy: u32,
    /// One line under the blocked commands / the approvals / the timeout: what went wrong.
    note: Option<SharedString>,
    approvals_note: Option<SharedString>,
    timeout_note: Option<SharedString>,
    /// `approvals.timeout` as the daemon holds it, and whether the switch shows it on.
    timeout: TimeoutSetting,
    timeout_on: bool,
    timeout_input: Entity<TextInput>,
    /// Commands, plans, questions.
    kinds: Vec<KindBox>,
    _subs: Vec<Subscription>,
}

impl MalachiteRoot {
    /// The Permissions page was opened (or switched to, or refreshed): make it, or ask the daemon again.
    pub(super) fn permissions_opened(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self.settings.as_mut() else { return };
        if let Some(p) = &d.permissions {
            p.page.update(cx, |p, cx| p.reload(cx));
            return;
        }
        let store = self.store.clone();
        let page = cx.new(|cx| PermissionsPage::new(store, w, cx));
        if let Some(d) = self.settings.as_mut() {
            d.permissions = Some(Permissions { page });
        }
    }

    pub(super) fn permissions_view(&self, d: &Settings, inset: f32, cx: &Context<Self>) -> AnyElement {
        page_scroll("permissions-body", inset, cx)
            .debug_selector(|| "settings-page:permissions".into())
            .child(page_heading("Permissions", "What agents may never run, what they do instead, and what you approve ahead of time.", cx))
            .children(d.permissions.as_ref().map(|p| p.page.clone()))
            .into_any_element()
    }
}

impl PermissionsPage {
    fn new(store: Entity<AppStore>, w: &mut Window, cx: &mut Context<Self>) -> Self {
        let add_pattern =
            cx.new(|cx| TextInput::single_line(cx).field("Command to block").placeholder("git push --force*  or a program name").mono(true));
        let add_instead = cx.new(|cx| TextInput::single_line(cx).field("What agents do instead").placeholder("Push normally; ask the owner with ask_user if history must change."));
        let approve = cx.new(|cx| TextInput::single_line(cx).field("Command to approve ahead of time").placeholder("cargo publish").mono(true));
        let timeout_input = cx.new(|cx| TextInput::single_line(cx).field("Approval timeout").placeholder(suggested()).with_text(suggested()));
        let kinds: Vec<KindBox> = KINDS
            .iter()
            .map(|&(key, label, id)| KindBox {
                key,
                label,
                id,
                saved: TimeoutSetting::Default,
                input: cx.new(|cx| TextInput::single_line(cx).field(format!("Timeout for {}", label.to_lowercase())).placeholder("Same as above")),
            })
            .collect();
        let filter = cx.new(|cx| TextInput::single_line(cx).field("Find a blocked command").placeholder("Find a command, such as nmap").clear_on_submit(false));
        let mut subs = vec![
            cx.subscribe(&filter, |_, _, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Changed) {
                    cx.notify();
                }
            }),
            cx.subscribe_in(&add_pattern, w, |p, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Submit(_)) {
                    p.add_block(cx)
                }
            }),
            cx.subscribe_in(&add_instead, w, |p, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Submit(_)) {
                    p.add_block(cx)
                }
            }),
            cx.subscribe_in(&approve, w, |p, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Submit(_)) {
                    p.add_approval(cx)
                }
            }),
            cx.subscribe_in(&timeout_input, w, |p, _, ev: &InputEvent, _, cx| match ev {
                InputEvent::Submit(_) => p.save_timeout(cx),
                InputEvent::Changed => cx.notify(),
            }),
        ];
        subs.push(cx.subscribe(&store, |p, _, ev: &StoreEvent, cx| {
            // While one of this page's own writes is out its answer says the same.
            if matches!(ev, StoreEvent::SettingChanged(key) if key == APPROVALS_TIMEOUT || KINDS.iter().any(|(k, _, _)| k == key)) && p.busy == 0 {
                p.read_timeouts(cx);
            }
        }));
        for k in &kinds {
            let key = k.key;
            subs.push(cx.subscribe_in(&k.input, w, move |p, _, ev: &InputEvent, _, cx| match ev {
                InputEvent::Submit(_) => p.save_kind(key, cx),
                InputEvent::Changed => cx.notify(),
            }));
        }
        let mut page = Self {
            store,
            load: Load::Loading,
            loads: 0,
            timeout_loads: 0,
            view: PolicyView::default(),
            outdated: false,
            boxes: HashMap::new(),
            open: HashSet::new(),
            filter,
            adding: false,
            add_pattern,
            add_instead,
            approve,
            reach: Reach::Everywhere,
            busy: 0,
            note: None,
            approvals_note: None,
            timeout_note: None,
            timeout: TimeoutSetting::None,
            timeout_on: false,
            timeout_input,
            kinds,
            _subs: subs,
        };
        page.reload(cx);
        page
    }

    /// Ask the daemon for the policy and the timeout. What is shown stays until it answers.
    fn reload(&mut self, cx: &mut Context<Self>) {
        self.loads += 1;
        let load = self.loads;
        self.note = None;
        self.approvals_note = None;
        let source = self.store.read(cx).source().clone();
        let policy = source.call(Request::GetPolicy);
        self.read_timeouts(cx);
        cx.spawn(async move |this, cx| {
            let policy = policy.await;
            let _ = this.update(cx, |p, cx| {
                if p.loads != load {
                    return;
                }
                match policy {
                    Ok(Response::Policy(view)) => {
                        p.outdated = false;
                        p.load = Load::Ready;
                        p.show(view, cx);
                    }
                    Ok(other) => {
                        p.load = Load::Failed;
                        p.note = Some(format!("The daemon answered something unexpected ({}).", kind_of(&other)).into());
                    }
                    Err(e) => {
                        p.load = Load::Failed;
                        p.outdated = unsupported(&e);
                        if !p.outdated {
                            p.note = Some(format!("Could not read the blocked commands: {}", plain(&e)).into());
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Ask the daemon for the timeouts: with the page, and when somebody wrote one.
    fn read_timeouts(&mut self, cx: &mut Context<Self>) {
        self.timeout_loads += 1;
        let load = self.timeout_loads;
        self.timeout_note = None;
        let source = self.store.read(cx).source().clone();
        let timeout = source.call(Request::GetSetting { key: APPROVALS_TIMEOUT.into() });
        let kinds = futures::future::join_all(KINDS.iter().map(|(key, _, _)| source.call(Request::GetSetting { key: (*key).into() })));
        cx.spawn(async move |this, cx| {
            let (timeout, kinds) = futures::join!(timeout, kinds);
            let _ = this.update(cx, |p, cx| {
                if p.timeout_loads != load {
                    return;
                }
                match timeout {
                    Ok(Response::Setting(v)) => p.show_timeout(v.as_ref(), cx),
                    Ok(_) => {}
                    Err(e) => p.timeout_note = Some(format!("Could not read the approval timeout: {}", plain(&e)).into()),
                }
                for (i, answer) in kinds.into_iter().enumerate() {
                    if let Ok(Response::Setting(v)) = answer {
                        p.show_kind(i, v.as_ref(), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Show the daemon's answer: the rows' boxes follow it, except a box being edited (its text differs from what
    /// the row said before).
    fn show(&mut self, view: PolicyView, cx: &mut Context<Self>) {
        let before: HashMap<String, String> = self.view.locks.iter().map(|r| (key(r).to_string(), r.instead.clone())).collect();
        let mut boxes = std::mem::take(&mut self.boxes);
        for row in &view.locks {
            let k = key(row).to_string();
            match boxes.remove(&k) {
                Some(b) => {
                    let typed = b.input.read(cx).text().to_string();
                    let edited = before.get(&k).is_some_and(|old| *old != typed);
                    if !edited && typed != row.instead {
                        let text = row.instead.clone();
                        b.input.update(cx, |i, cx| i.set_text(text, cx));
                    }
                    self.boxes.insert(k, b);
                }
                None => {
                    let b = self.instead_box(row, cx);
                    self.boxes.insert(k, b);
                }
            }
        }
        self.view = view;
    }

    fn instead_box(&self, row: &LockRow, cx: &mut Context<Self>) -> InsteadBox {
        let name = key(row).to_string();
        let text = row.instead.clone();
        let label = format!("What agents are told instead of {name}");
        let input = cx.new(|cx| {
            TextInput::multi_line(cx).field(label).placeholder("Say what to do instead").with_text(text).rows(1, 4).clear_on_submit(false)
        });
        let sub = cx.subscribe(&input, move |p: &mut Self, _, ev: &InputEvent, cx| match ev {
            InputEvent::Submit(_) => p.save_instead(&name, cx),
            InputEvent::Changed => cx.notify(),
        });
        InsteadBox { input, _sub: sub }
    }

    /// A box being edited (its text differs from what was stored before) keeps its text.
    fn show_timeout(&mut self, value: Option<&Value>, cx: &mut Context<Self>) {
        let setting = TimeoutSetting::parse(value.unwrap_or(&Value::Null), false).unwrap_or(TimeoutSetting::None);
        let before = std::mem::replace(&mut self.timeout, setting);
        if !self.timeout_on || self.timeout_input.read(cx).text() == timeout_text(before) {
            self.timeout_on = matches!(setting, TimeoutSetting::Minutes(_));
            self.timeout_input.update(cx, |i, cx| i.set_text(timeout_text(setting), cx));
        }
    }

    fn show_kind(&mut self, i: usize, value: Option<&Value>, cx: &mut Context<Self>) {
        let Some(k) = self.kinds.get_mut(i) else { return };
        let before = std::mem::replace(&mut k.saved, TimeoutSetting::parse(value.unwrap_or(&Value::Null), true).unwrap_or(TimeoutSetting::Default));
        if k.input.read(cx).text() == kind_text(before) {
            let text = kind_text(k.saved);
            k.input.update(cx, |i, cx| i.set_text(text, cx));
        }
    }

    fn disabled(&self) -> bool { self.load != Load::Ready || self.busy > 0 }

    fn row(&self, name: &str) -> Option<&LockRow> { self.view.locks.iter().find(|r| key(r) == name) }

    // ── writes ──

    /// Send `SetBlocks`; the answer is shown, a refusal is one line under the list.
    fn set_blocks(&mut self, blocks: Vec<Block>, unblocked: Vec<String>, after: impl FnOnce(&mut Self, &mut Context<Self>) + 'static, cx: &mut Context<Self>) {
        self.note = None;
        self.busy += 1;
        let call = self.store.read(cx).source().call(Request::SetBlocks { blocks, unblocked });
        cx.spawn(async move |this, cx| {
            let result = call.await;
            let _ = this.update(cx, |p, cx| {
                p.busy = p.busy.saturating_sub(1);
                match result {
                    Ok(Response::Policy(view)) => {
                        p.show(view, cx);
                        after(p, cx);
                    }
                    Ok(other) => p.note = Some(format!("The daemon answered something unexpected ({}).", kind_of(&other)).into()),
                    Err(e) => p.note = Some(format!("Not changed: {}", plain(&e)).into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn save_instead(&mut self, name: &str, cx: &mut Context<Self>) {
        if self.disabled() {
            return;
        }
        let Some(row) = self.row(name).cloned() else { return };
        let Some(b) = self.boxes.get(name) else { return };
        let text = one_line(b.input.read(cx).text());
        if text == row.instead {
            return;
        }
        let blocks = blocks_with_instead(&self.view, &row, &text);
        let unblocked = self.view.unblocked.clone();
        let name = name.to_string();
        // The box shows what the daemon kept (it trims), not what was typed.
        self.set_blocks(
            blocks,
            unblocked,
            move |p, cx| {
                if let (Some(row), Some(b)) = (p.row(&name).cloned(), p.boxes.get(&name)) {
                    b.input.update(cx, |i, cx| i.set_text(row.instead, cx));
                }
            },
            cx,
        );
    }

    fn reset_instead(&mut self, name: &str, cx: &mut Context<Self>) {
        if let (Some(row), Some(b)) = (self.row(name).cloned(), self.boxes.get(name)) {
            let text = row.default_instead.clone();
            b.input.update(cx, |i, cx| i.set_text(text, cx));
            self.save_instead(name, cx);
        }
    }

    /// A default row's switch: on = blocked.
    fn toggle(&mut self, name: &str, blocked: bool, cx: &mut Context<Self>) {
        if self.disabled() {
            return;
        }
        let Some(row) = self.row(name).cloned() else { return };
        match unblocked_with(&self.view, &row, blocked) {
            Ok(unblocked) => {
                let blocks = self.view.blocks.clone();
                self.set_blocks(blocks, unblocked, |_, _| {}, cx);
            }
            Err(e) => {
                self.note = Some(e.into());
                cx.notify();
            }
        }
    }

    fn remove_block(&mut self, name: &str, cx: &mut Context<Self>) {
        if self.disabled() {
            return;
        }
        let blocks = blocks_without(&self.view, name);
        let unblocked = self.view.unblocked.clone();
        self.set_blocks(blocks, unblocked, |_, _| {}, cx);
    }

    fn open_add(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.adding = true;
        let focus = self.add_pattern.read(cx).focus_handle(cx);
        w.focus(&focus, cx);
        cx.notify();
    }

    fn cancel_add(&mut self, cx: &mut Context<Self>) {
        self.adding = false;
        self.add_pattern.update(cx, |i, cx| i.clear(cx));
        self.add_instead.update(cx, |i, cx| i.clear(cx));
        cx.notify();
    }

    fn add_block(&mut self, cx: &mut Context<Self>) {
        if self.disabled() {
            return;
        }
        let pattern = self.add_pattern.read(cx).text().to_string();
        let instead = one_line(self.add_instead.read(cx).text());
        match blocks_with_added(&self.view, &pattern, &instead) {
            Ok(blocks) => {
                let unblocked = self.view.unblocked.clone();
                self.set_blocks(blocks, unblocked, |p, cx| p.cancel_add(cx), cx);
            }
            Err(e) => {
                self.note = Some(e.into());
                cx.notify();
            }
        }
    }

    /// The project "This project" means: the one open in the window.
    fn project(&self, cx: &App) -> Option<CategoryId> { self.store.read(cx).selected_category }

    fn add_approval(&mut self, cx: &mut Context<Self>) {
        if self.disabled() {
            return;
        }
        let signature = self.approve.read(cx).text().split_whitespace().collect::<Vec<_>>().join(" ");
        if signature.is_empty() {
            self.approvals_note = Some("Type the command to approve, like cargo publish.".into());
            return cx.notify();
        }
        let (scope, category) = match self.reach {
            Reach::Everywhere => (PermissionScope::Global, None),
            Reach::Project => match self.project(cx) {
                Some(c) => (PermissionScope::Category, Some(c)),
                None => {
                    self.approvals_note = Some("Open a project first, or approve it everywhere.".into());
                    return cx.notify();
                }
            },
        };
        self.approvals_call(Request::AddApproval { scope, agent: None, category, signature }, true, cx);
    }

    fn revoke(&mut self, entry: ApprovalEntry, cx: &mut Context<Self>) {
        if self.disabled() {
            return;
        }
        self.approvals_call(Request::RevokeApproval { approval: entry }, false, cx);
    }

    fn approvals_call(&mut self, req: Request, clear: bool, cx: &mut Context<Self>) {
        self.approvals_note = None;
        self.busy += 1;
        let call = self.store.read(cx).source().call(req);
        cx.spawn(async move |this, cx| {
            let result = call.await;
            let _ = this.update(cx, |p, cx| {
                p.busy = p.busy.saturating_sub(1);
                match result {
                    Ok(Response::Approvals(list)) => {
                        p.view.approvals = list;
                        if clear {
                            p.approve.update(cx, |i, cx| i.clear(cx));
                        }
                    }
                    Ok(other) => p.approvals_note = Some(format!("The daemon answered something unexpected ({}).", kind_of(&other)).into()),
                    Err(e) => p.approvals_note = Some(format!("Not changed: {}", plain(&e)).into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn switch_timeout(&mut self, on: bool, cx: &mut Context<Self>) {
        self.timeout_note = None;
        if on {
            self.timeout_on = true;
            // The box suggests 30 minutes; nothing is decided until it is saved.
            if !matches!(self.timeout, TimeoutSetting::Minutes(_)) {
                self.timeout_input.update(cx, |i, cx| i.set_text(suggested(), cx));
            }
            self.save_timeout(cx);
        } else {
            self.timeout_on = false;
            self.write_timeout(Value::String("none".into()), TimeoutSetting::None, cx);
        }
        cx.notify();
    }

    fn save_timeout(&mut self, cx: &mut Context<Self>) {
        if !self.timeout_on {
            return;
        }
        let text = self.timeout_input.read(cx).text().trim().to_string();
        match timeout_minutes(&text) {
            Ok(setting) => {
                let value = Value::String(setting.describe());
                self.write_timeout(value, setting, cx);
            }
            Err(e) => {
                self.timeout_note = Some(e.into());
                cx.notify();
            }
        }
    }

    fn write_timeout(&mut self, value: Value, setting: TimeoutSetting, cx: &mut Context<Self>) {
        if setting == self.timeout {
            return;
        }
        self.busy += 1;
        let call = self.store.read(cx).source().call(Request::SetSetting { key: APPROVALS_TIMEOUT.into(), value });
        cx.spawn(async move |this, cx| {
            let result = call.await;
            let _ = this.update(cx, |p, cx| {
                p.busy = p.busy.saturating_sub(1);
                match result {
                    Ok(_) => {
                        p.timeout = setting;
                        if let TimeoutSetting::Minutes(_) = setting {
                            p.timeout_input.update(cx, |i, cx| i.set_text(setting.describe(), cx));
                        }
                    }
                    Err(e) => {
                        p.timeout_on = matches!(p.timeout, TimeoutSetting::Minutes(_));
                        p.timeout_note = Some(format!("Not changed: {}", plain(&e)).into());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Save one kind's box: empty is the general timeout, "never" waits forever, else a duration.
    fn save_kind(&mut self, key: &'static str, cx: &mut Context<Self>) {
        let Some(i) = self.kinds.iter().position(|k| k.key == key) else { return };
        self.timeout_note = None;
        let text = self.kinds[i].input.read(cx).text().to_string();
        let setting = match kind_timeout(&text) {
            Ok(s) => s,
            Err(e) => {
                self.timeout_note = Some(format!("{}: {e}", self.kinds[i].label).into());
                cx.notify();
                return;
            }
        };
        if setting == self.kinds[i].saved {
            let text = kind_text(setting);
            self.kinds[i].input.update(cx, |inp, cx| inp.set_text(text, cx));
            cx.notify();
            return;
        }
        self.busy += 1;
        let call = self.store.read(cx).source().call(Request::SetSetting { key: key.into(), value: kind_value(setting) });
        cx.spawn(async move |this, cx| {
            let result = call.await;
            let _ = this.update(cx, |p, cx| {
                p.busy = p.busy.saturating_sub(1);
                let Some(k) = p.kinds.get_mut(i) else { return };
                match result {
                    Ok(_) => {
                        k.saved = setting;
                        let text = kind_text(setting);
                        k.input.update(cx, |inp, cx| inp.set_text(text, cx));
                    }
                    Err(e) => p.timeout_note = Some(format!("{} not changed: {}", k.label, plain(&e)).into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn edit_file(&self, cx: &mut Context<Self>) {
        if let Some(path) = self.view.path.clone() {
            cx.open_with_system(&path);
        }
    }
}

impl Render for PermissionsPage {
    fn render(&mut self, w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        stack()
            .w_full()
            .flex_none()
            .gap(px(SECTION_GAP))
            .when(self.outdated, |d| {
                d.child(notice("permissions-outdated", "permissions:outdated", "This mlcd can't edit permissions yet. Update mlcd to use this page.", cx))
            })
            .child(section("Blocked commands", self.blocks_card(w, cx), cx).children(note("permissions-note", "permissions:note", self.note.clone(), cx)))
            .child(section("Pre-approved", self.approvals_card(cx), cx).children(note("permissions-approvals-note", "permissions:approvals-note", self.approvals_note.clone(), cx)))
            .child(section("Approval timeout", self.timeout_card(cx), cx).children(note("permissions-timeout-note", "permissions:timeout-note", self.timeout_note.clone(), cx)))
            .child(section("Advanced rules", self.rules_card(cx), cx))
    }
}

// ── rendering ──

impl PermissionsPage {
    fn blocks_card(&self, w: &Window, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let mut card = table(c);
        if self.load == Load::Loading && self.view.locks.is_empty() {
            return card.child(div().px(px(ROW_INSET)).py(px(14.)).text_color(c.text_muted).child("Loading…"));
        }
        let query = self.filter.read(cx).text().trim().to_lowercase();
        let found: Vec<&LockRow> = self.view.locks.iter().filter(|row| matches(row, &query)).collect();
        card = card.child(div().px(px(ROW_INSET)).py(px(10.)).debug_selector(|| "permissions:filter".into()).child(self.filter.clone()));
        if found.is_empty() && !query.is_empty() {
            card = card.child(
                div()
                    .debug_selector(|| "permissions:none".into())
                    .px(px(ROW_INSET))
                    .py(px(14.))
                    .border_t_1()
                    .border_color(c.border)
                    .text_size(t.metrics.text_sm)
                    .text_color(c.text_muted)
                    .child(format!("“{query}” is not blocked.")),
            );
        }
        for row in found {
            card = card.child(self.lock_row(row, &query, cx));
        }
        let disabled = self.disabled();
        if self.adding {
            card = card.child(self.add_form(w, cx));
        } else {
            card = card.child(
                line().px(px(ROW_INSET)).py(px(10.)).border_t_1().border_color(c.border).child(
                    div().debug_selector(|| "permissions:add".into()).child(
                        Button::new("permissions-add", "Add blocked command")
                            .variant(ButtonVariant::Outline)
                            .size(ButtonSize::Sm)
                            .icon(ic::PLUS)
                            .disabled(disabled)
                            .on_click(cx.listener(|p, _, w, cx| p.open_add(w, cx))),
                    ),
                ),
            );
        }
        card
    }

    /// A group: its title, its first commands and its switch. Open, all of its commands and what agents are told instead.
    fn lock_row(&self, row: &LockRow, query: &str, cx: &Context<Self>) -> gpui::Stateful<Div> {
        let t = cx.theme();
        let c = &t.colors;
        let name = key(row).to_string();
        let disabled = self.disabled();
        let blocked = !row.unblocked;
        let names = shown_names(row, query);
        let heading = if row.title.is_empty() { names.clone() } else { row.title.clone() };
        let open = self.open.contains(&name);
        let typed = self.boxes.get(&name).map(|b| b.input.read(cx).text().to_string()).unwrap_or_default();
        let dirty = one_line(&typed) != row.instead;
        let changed = !row.custom && row.instead != row.default_instead;
        let n = name.clone();
        let control: AnyElement = if row.custom {
            let n = name.clone();
            div()
                .flex_none()
                .debug_selector({
                    let n = name.clone();
                    move || format!("permissions:remove:{n}")
                })
                .child(
                    Button::new(gpui::ElementId::Name(format!("permissions-remove-{name}").into()), "Remove")
                        .variant(ButtonVariant::Ghost)
                        .size(ButtonSize::Sm)
                        .icon(ic::TRASH)
                        .disabled(disabled)
                        .tooltip(format!("Stop blocking {name}"))
                        .on_click(cx.listener(move |p, _, _, cx| p.remove_block(&n, cx))),
                )
                .into_any_element()
        } else {
            let label = if row.critical {
                format!("{heading}: always blocked")
            } else if blocked {
                format!("{heading}: blocked")
            } else {
                format!("{heading}: allowed")
            };
            div()
                .flex_none()
                .debug_selector({
                    let n = name.clone();
                    move || format!("permissions:toggle:{n}")
                })
                .child(
                    Switch::new(gpui::ElementId::Name(format!("permissions-toggle-{name}").into()), blocked)
                        .aria_label(label)
                        .disabled(disabled || row.critical)
                        .on_change(cx.listener(move |p, on: &bool, _, cx| p.toggle(&n, *on, cx))),
                )
                .into_any_element()
        };
        let title = line()
            .gap(px(8.))
            .min_w_0()
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::MEDIUM)
                    .when(row.title.is_empty(), |d| d.font_family(t.fonts.mono.clone()))
                    .child(heading.clone()),
            )
            .when(row.critical, |d| {
                d.child(
                    line()
                        .id(gpui::ElementId::Name(format!("permissions-lock-{name}").into()))
                        .debug_selector({
                            let n = name.clone();
                            move || format!("permissions:lock:{n}")
                        })
                        .flex_none()
                        .gap(px(4.))
                        .text_size(t.metrics.text_xs)
                        .text_color(c.text_muted)
                        .child(glyph(ic::LOCK).text_size(px(13.)))
                        .child("Always blocked"),
                )
            })
            .when(row.custom, |d| d.child(div().flex_none().text_size(t.metrics.text_xs).text_color(c.text_muted).child("Added by you")))
            .when(!row.custom && !blocked, |d| d.child(div().flex_none().text_size(t.metrics.text_xs).text_color(c.warning).child("Allowed")));
        let input = self.boxes.get(&name).map(|b| {
            div()
                .flex_1()
                .min_w_0()
                .debug_selector({
                    let n = name.clone();
                    move || format!("permissions:instead:{n}")
                })
                .child(b.input.clone())
        });
        let save = dirty.then(|| {
            let n = name.clone();
            div()
                .flex_none()
                .debug_selector({
                    let n = name.clone();
                    move || format!("permissions:save:{n}")
                })
                .child(
                    Button::new(gpui::ElementId::Name(format!("permissions-save-{name}").into()), "Save")
                        .variant(ButtonVariant::Outline)
                        .size(ButtonSize::Sm)
                        .icon(ic::CHECK)
                        .disabled(disabled)
                        .on_click(cx.listener(move |p, _, _, cx| p.save_instead(&n, cx))),
                )
        });
        let reset = (changed && !dirty).then(|| {
            let n = name.clone();
            div()
                .flex_none()
                .debug_selector({
                    let n = name.clone();
                    move || format!("permissions:reset:{n}")
                })
                .child(
                    Button::new(gpui::ElementId::Name(format!("permissions-reset-{name}").into()), "Reset")
                        .variant(ButtonVariant::Ghost)
                        .size(ButtonSize::Sm)
                        .icon(ic::REFRESH)
                        .disabled(disabled)
                        .tooltip("Go back to the built-in text")
                        .on_click(cx.listener(move |p, _, _, cx| p.reset_instead(&n, cx))),
                )
        });
        let (hover, focus) = (c.hover, c.focus);
        let header = line()
            .id(gpui::ElementId::Name(format!("permissions-open-{name}").into()))
            .debug_selector({
                let n = name.clone();
                move || format!("permissions:open:{n}")
            })
            .role(Role::Button)
            .aria_expanded(open)
            .aria_label(heading.clone())
            .focusable()
            .tab_stop(true)
            .cursor_pointer()
            .flex_1()
            .min_w_0()
            .gap(px(10.))
            .pl(px(ROW_INSET))
            .py(px(11.))
            .border_1()
            .border_color(gpui::transparent_black())
            .hover(move |s| s.bg(hover))
            .focus_visible(move |s| s.border_color(focus))
            .child(glyph(if open { ic::CHEVRON_DOWN } else { ic::CHEVRON_RIGHT }).text_size(px(14.)).text_color(c.text_muted))
            .child(stack().flex_1().min_w_0().gap(px(3.)).child(title).when(!open && !row.title.is_empty(), |d| {
                d.child(div().min_w_0().truncate().font_family(t.fonts.mono.clone()).text_size(t.metrics.text_xs).text_color(c.text_muted).child(names.clone()))
            }))
            .on_click({
                let n = name.clone();
                cx.listener(move |p, _, _, cx| {
                    if !p.open.remove(&n) {
                        p.open.insert(n.clone());
                    }
                    cx.notify();
                })
            });
        stack()
            .id(gpui::ElementId::Name(format!("permissions-row-{name}").into()))
            .debug_selector({
                let n = name.clone();
                move || format!("permissions:row:{n}")
            })
            .border_t_1()
            .border_color(c.border)
            .child(line().pr(px(ROW_INSET)).gap(px(12.)).child(header).child(control))
            .when(open, |d| {
                d.child(
                    stack()
                        .gap(px(10.))
                        .pl(px(ROW_INSET + 26.))
                        .pr(px(ROW_INSET))
                        .pb(px(14.))
                        .when(!row.title.is_empty(), |d| {
                            d.child(
                                div()
                                    .debug_selector({
                                        let n = name.clone();
                                        move || format!("permissions:names:{n}")
                                    })
                                    .font_family(t.fonts.mono.clone())
                                    .text_size(t.metrics.text_sm)
                                    .text_color(c.text_muted)
                                    .child(row.names.join(", ")),
                            )
                        })
                        .child(
                            stack()
                                .gap(px(6.))
                                .child(div().text_size(t.metrics.text_sm).font_weight(FontWeight::MEDIUM).child("What agents are told instead"))
                                .child(line().items_start().gap(px(8.)).children(input).children(save).children(reset)),
                        ),
                )
            })
    }

    fn add_form(&self, _w: &Window, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let disabled = self.disabled();
        stack()
            .gap(px(8.))
            .p(px(12.))
            .bg(c.code_bg)
            .border_t_1()
            .border_color(c.border_strong)
            .child(div().text_size(t.metrics.text_sm).text_color(c.text_muted).child(
                "A program name blocks it everywhere; a pattern with spaces blocks matching command lines (* is a wildcard). Agents can't get approval for it, even in Full auto.",
            ))
            .child(div().debug_selector(|| "permissions:add-pattern".into()).child(self.add_pattern.clone()))
            .child(div().debug_selector(|| "permissions:add-instead".into()).child(self.add_instead.clone()))
            .child(
                line()
                    .gap(px(8.))
                    .child(div().flex_1())
                    .child(
                        Button::new("permissions-add-cancel", "Cancel")
                            .variant(ButtonVariant::Ghost)
                            .size(ButtonSize::Sm)
                            .on_click(cx.listener(|p, _, _, cx| p.cancel_add(cx))),
                    )
                    .child(
                        div().debug_selector(|| "permissions:add-save".into()).child(
                            Button::primary("permissions-add-save", "Block it")
                                .size(ButtonSize::Sm)
                                .icon(ic::LOCK)
                                .disabled(disabled)
                                .on_click(cx.listener(|p, _, _, cx| p.add_block(cx))),
                        ),
                    ),
            )
    }

    fn approvals_card(&self, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let s = self.store.read(cx);
        let disabled = self.disabled();
        let mut card = table(c);
        if self.view.approvals.is_empty() {
            card = card.child(
                div()
                    .debug_selector(|| "permissions:approvals-empty".into())
                    .px(px(ROW_INSET))
                    .py(px(12.))
                    .text_size(t.metrics.text_sm)
                    .text_color(c.text_muted)
                    .child("Nothing is approved ahead of time. \"Always allow\" on a card, or the box below, adds commands here."),
            );
        }
        for (i, a) in self.view.approvals.iter().enumerate() {
            let entry = a.clone();
            card = card.child(
                line()
                    .id(("permissions-approval", i))
                    .debug_selector(move || format!("permissions:approval:{i}"))
                    .gap(px(12.))
                    .py(px(10.))
                    .px(px(ROW_INSET))
                    .when(i > 0, |r| r.border_t_1().border_color(c.border))
                    .child(glyph(ic::CHECK).text_color(c.success))
                    .child(div().flex_1().min_w_0().truncate().font_family(t.fonts.mono.clone()).child(a.signature.clone()))
                    .child(div().flex_none().text_size(t.metrics.text_sm).text_color(c.text_muted).child(scope_label(a, s)))
                    .child(
                        div().flex_none().debug_selector(move || format!("permissions:revoke:{i}")).child(
                            Button::new(("permissions-revoke", i), "Revoke")
                                .variant(ButtonVariant::Ghost)
                                .size(ButtonSize::Sm)
                                .disabled(disabled)
                                .on_click(cx.listener(move |p, _, _, cx| p.revoke(entry.clone(), cx))),
                        ),
                    ),
            );
        }
        let has_project = self.project(cx).is_some();
        let reach = Tabs::new("permissions-reach")
            .label("Where the approval applies")
            .variant(TabsVariant::Segmented)
            .item(TabItem::new("Everywhere"))
            .item(TabItem::new("This project"))
            .selected(if self.reach == Reach::Everywhere { 0 } else { 1 })
            .on_select(cx.listener(|p, ix: &usize, _, cx| {
                p.reach = if *ix == 0 { Reach::Everywhere } else { Reach::Project };
                cx.notify();
            }));
        card.child(
            line()
                .gap(px(8.))
                .py(px(10.))
                .px(px(ROW_INSET))
                .border_t_1()
                .border_color(c.border)
                .child(div().flex_1().min_w_0().debug_selector(|| "permissions:approve-input".into()).child(self.approve.clone()))
                .child(div().flex_none().when(!has_project, |d| d.opacity(0.7)).child(reach))
                .child(
                    div().flex_none().debug_selector(|| "permissions:approve-add".into()).child(
                        Button::new("permissions-approve-add", "Approve ahead")
                            .variant(ButtonVariant::Outline)
                            .size(ButtonSize::Sm)
                            .icon(ic::PLUS)
                            .disabled(disabled)
                            .on_click(cx.listener(|p, _, _, cx| p.add_approval(cx))),
                    ),
                ),
        )
    }

    fn timeout_card(&self, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let on = self.timeout_on;
        let waiting = self.load == Load::Loading || self.busy > 0;
        let typed = self.timeout_input.read(cx).text().trim().to_string();
        let shown = match self.timeout {
            TimeoutSetting::Minutes(_) => self.timeout.describe(),
            _ => String::new(),
        };
        let dirty = on && typed != shown;
        let detail = if on {
            format!(
                "If you don't answer a card within this time, the harness takes its recommended option (each card shows it). At least {MIN_TIMEOUT_MINUTES} minutes. Skill loads are never decided for you."
            )
        } else {
            "Cards wait for you as long as it takes. An agent waiting on one is told after 2 minutes to keep working on other parts.".to_string()
        };
        let switch = line()
            .min_h(px(64.))
            .gap(px(16.))
            .py(px(12.))
            .px(px(ROW_INSET))
            .child(glyph(ic::CLOCK).text_size(px(20.)).text_color(c.text_muted))
            .child(
                stack()
                    .flex_1()
                    .min_w_0()
                    .gap(px(3.))
                    .child(div().font_weight(FontWeight::MEDIUM).child("Decide for me when I don't answer"))
                    .child(div().debug_selector(|| "permissions:timeout-detail".into()).text_size(t.metrics.text_sm).text_color(c.text_muted).child(detail)),
            )
            .child(
                div().flex_none().debug_selector(|| "permissions:timeout-switch".into()).child(
                    Switch::new("permissions-timeout", on)
                        .aria_label("Decide for me when I don't answer")
                        .disabled(waiting)
                        .on_change(cx.listener(|p, on: &bool, _, cx| p.switch_timeout(*on, cx))),
                ),
            );
        let general = match self.timeout {
            TimeoutSetting::Minutes(_) => self.timeout.describe(),
            _ => "wait forever".to_string(),
        };
        let kinds = self.kinds.iter().map(|k| {
            let typed = k.input.read(cx).text().trim().to_string();
            let dirty = kind_timeout(&typed).ok() != Some(k.saved);
            let key = k.key;
            let effective = match k.saved {
                TimeoutSetting::Default => format!("Same as above ({general})"),
                TimeoutSetting::None => "Waits for you as long as it takes".to_string(),
                TimeoutSetting::Minutes(_) => format!("Decided after {}", k.saved.describe()),
            };
            line()
                .gap(px(12.))
                .py(px(8.))
                .px(px(ROW_INSET))
                .border_t_1()
                .border_color(c.border)
                .child(div().w(px(80.)).flex_none().text_size(t.metrics.text_sm).child(k.label))
                .child(div().w(px(200.)).max_w(relative(0.5)).debug_selector(move || format!("permissions:timeout-{key}")).child(k.input.clone()))
                .child(div().flex_1().min_w_0().truncate().text_size(t.metrics.text_sm).text_color(c.text_muted).child(effective))
                .when(dirty, |d| {
                    d.child(
                        div().flex_none().child(
                            Button::new(SharedString::from(format!("{}-save", k.id)), "Save")
                                .variant(ButtonVariant::Outline)
                                .size(ButtonSize::Sm)
                                .icon(ic::CHECK)
                                .disabled(waiting)
                                .on_click(cx.listener(move |p, _, _, cx| p.save_kind(key, cx))),
                        ),
                    )
                })
        });
        let kinds_head = line()
            .py(px(8.))
            .px(px(ROW_INSET))
            .border_t_1()
            .border_color(c.border)
            .text_size(t.metrics.text_sm)
            .text_color(c.text_muted)
            .child("Per kind of card: a length like 2 hours, \"never\", or empty for the setting above.");
        table(c).child(switch).when(on, |card| {
            card.child(
                line()
                    .gap(px(12.))
                    .py(px(10.))
                    .px(px(ROW_INSET))
                    .border_t_1()
                    .border_color(c.border)
                    .child(div().flex_none().text_size(t.metrics.text_sm).text_color(c.text_muted).child("Wait"))
                    .child(div().w(px(200.)).max_w(relative(0.5)).debug_selector(|| "permissions:timeout-input".into()).child(self.timeout_input.clone()))
                    .child(div().flex_1().text_size(t.metrics.text_sm).text_color(c.text_muted).child(format!("Suggested: {}", suggested())))
                    .when(dirty, |d| {
                        d.child(
                            div().flex_none().debug_selector(|| "permissions:timeout-save".into()).child(
                                Button::new("permissions-timeout-save", "Save")
                                    .variant(ButtonVariant::Outline)
                                    .size(ButtonSize::Sm)
                                    .icon(ic::CHECK)
                                    .disabled(waiting)
                                    .on_click(cx.listener(|p, _, _, cx| p.save_timeout(cx))),
                            ),
                        )
                    }),
            )
        })
        .child(kinds_head)
        .children(kinds)
    }

    fn rules_card(&self, cx: &Context<Self>) -> Div {
        let t = cx.theme();
        let c = &t.colors;
        let mut card = table(c);
        if self.view.rules.is_empty() {
            card = card.child(
                div()
                    .px(px(ROW_INSET))
                    .py(px(12.))
                    .text_size(t.metrics.text_sm)
                    .text_color(c.text_muted)
                    .child("policy.toml has no rules of its own."),
            );
        }
        for (i, rule) in self.view.rules.iter().enumerate() {
            card = card.child(
                div()
                    .debug_selector(move || format!("permissions:rule:{i}"))
                    .px(px(ROW_INSET))
                    .py(px(8.))
                    .when(i > 0, |r| r.border_t_1().border_color(c.border))
                    .text_size(t.metrics.text_sm)
                    .child(rule.clone()),
            );
        }
        let path = self.view.path.as_ref().map(|p| p.display().to_string());
        card.child(
            line()
                .gap(px(12.))
                .py(px(10.))
                .px(px(ROW_INSET))
                .border_t_1()
                .border_color(c.border)
                .child(div().flex_1().min_w_0().truncate().text_size(t.metrics.text_xs).text_color(c.text_muted).child(path.clone().unwrap_or_default()))
                .child(
                    div().flex_none().debug_selector(|| "permissions:edit-file".into()).child(
                        Button::new("permissions-edit-file", "Edit policy.toml")
                            .variant(ButtonVariant::Outline)
                            .size(ButtonSize::Sm)
                            .icon(ic::FILE)
                            .disabled(path.is_none())
                            .tooltip("Open the file in your editor; changes apply when mlcd restarts")
                            .on_click(cx.listener(|p, _, _, cx| p.edit_file(cx))),
                    ),
                ),
        )
    }
}

fn section(title: &'static str, content: impl IntoElement, cx: &App) -> Div {
    let t = cx.theme();
    stack()
        .flex_none()
        .gap(px(SECTION_INNER))
        .child(line().h(px(32.)).font_weight(FontWeight::SEMIBOLD).text_size(t.metrics.text_lg).child(title))
        .child(content)
}

fn note(id: &'static str, selector: &'static str, text: Option<SharedString>, cx: &App) -> Option<impl IntoElement> {
    let t = cx.theme();
    text.map(|text| {
        line()
            .id(id)
            .debug_selector(move || selector.into())
            .role(Role::Alert)
            .aria_label(text.clone())
            .gap(px(8.))
            .text_size(t.metrics.text_sm)
            .text_color(t.colors.warning)
            .child(glyph(ic::WARNING))
            .child(div().flex_1().min_w_0().child(text))
    })
}

fn notice(id: &'static str, selector: &'static str, text: &'static str, cx: &App) -> impl IntoElement {
    let t = cx.theme();
    line()
        .id(id)
        .debug_selector(move || selector.into())
        .role(Role::Status)
        .gap(px(8.))
        .text_size(t.metrics.text_sm)
        .text_color(t.colors.warning)
        .child(glyph(ic::INFO))
        .child(div().flex_1().min_w_0().child(text))
}

// ── pure parts ──

/// Whether `query` (lower case) finds the row: one of its commands, or its title. Nothing typed finds every row.
fn matches(row: &LockRow, query: &str) -> bool { query.is_empty() || row.title.to_lowercase().contains(query) || row.names.iter().any(|n| n.to_lowercase().contains(query)) }

/// The commands of a closed row, the ones that were looked for first.
fn shown_names(row: &LockRow, query: &str) -> String {
    let (mut names, rest): (Vec<&str>, Vec<&str>) = row.names.iter().map(String::as_str).partition(|n| !query.is_empty() && n.to_lowercase().contains(query));
    names.extend(rest);
    names.join(", ")
}

/// A row's key: its first name (what a `[[block]]` override matches).
fn key(row: &LockRow) -> &str { row.names.first().map(String::as_str).unwrap_or("") }

/// The text on one line, trimmed (an "Instead" line is one line).
fn one_line(text: &str) -> String { text.split_whitespace().collect::<Vec<_>>().join(" ") }

/// The owner's blocks with `row`'s text set to `text`: a custom block's own text, or for a default an override
/// (`match` = its first name) that exists only while it differs from the built-in text.
pub(crate) fn blocks_with_instead(view: &PolicyView, row: &LockRow, text: &str) -> Vec<Block> {
    let name = key(row);
    let mut blocks = view.blocks.clone();
    if row.custom {
        if let Some(b) = blocks.iter_mut().find(|b| b.pattern.trim() == name) {
            b.instead = text.to_string();
        }
        return blocks;
    }
    blocks.retain(|b| b.pattern.trim() != name);
    if text.trim() != row.default_instead.trim() {
        blocks.push(Block { pattern: name.to_string(), instead: text.to_string() });
    }
    blocks
}

/// `[defaults] unblocked` with a default row switched to `blocked`. A critical row can't be unblocked (the daemon's
/// own sentence).
pub(crate) fn unblocked_with(view: &PolicyView, row: &LockRow, blocked: bool) -> Result<Vec<String>, String> {
    let name = key(row);
    if row.custom {
        return Ok(view.unblocked.clone());
    }
    if row.critical && !blocked {
        return Err(locks::cant_unblock(name));
    }
    let mut out: Vec<String> = view.unblocked.iter().filter(|u| !row.names.iter().any(|n| n == u.trim())).cloned().collect();
    if !blocked {
        out.push(name.to_string());
    }
    Ok(out)
}

/// The owner's blocks without `pattern`.
pub(crate) fn blocks_without(view: &PolicyView, pattern: &str) -> Vec<Block> {
    view.blocks.iter().filter(|b| b.pattern.trim() != pattern.trim()).cloned().collect()
}

/// The owner's blocks with a new one. Errors are one sentence.
pub(crate) fn blocks_with_added(view: &PolicyView, pattern: &str, instead: &str) -> Result<Vec<Block>, String> {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return Err("Type the command to block, like git push --force*.".into());
    }
    let bare = !pattern.contains(char::is_whitespace);
    if bare && locks::is_default_locked(pattern) {
        return Err(format!("`{pattern}` is already blocked; change what agents are told in its row."));
    }
    if view.locks.iter().any(|r| r.custom && key(r) == pattern) {
        return Err(format!("`{pattern}` is already in the list."));
    }
    let mut blocks = view.blocks.clone();
    blocks.push(Block { pattern: pattern.to_string(), instead: instead.trim().to_string() });
    Ok(blocks)
}

/// "Everywhere", "In Malachite", "For @kitsune".
fn scope_label(a: &ApprovalEntry, s: &AppStore) -> String {
    match a.scope {
        PermissionScope::Global => "Everywhere".into(),
        PermissionScope::Category => match a.category.and_then(|c| s.category(c)) {
            Some(p) => format!("In {}", p.name),
            None => "In one project".into(),
        },
        PermissionScope::Agent => match a.agent.and_then(|id| s.agents.get(&id)) {
            Some(agent) => format!("For @{}", agent.spec.name),
            None => "For one agent".into(),
        },
        PermissionScope::Once => "Once".into(),
    }
}

/// What the timeout box holds, read like the daemon reads it; "none" is the switch's job.
pub(crate) fn timeout_minutes(text: &str) -> Result<TimeoutSetting, String> {
    let text = if text.trim().is_empty() { suggested() } else { text.trim().to_string() };
    match TimeoutSetting::parse(&Value::String(text), false).map_err(|e| sentence(&e))? {
        TimeoutSetting::Minutes(m) => Ok(TimeoutSetting::Minutes(m)),
        _ => Err("Type how long to wait, like 30 minutes; switch it off to wait forever.".into()),
    }
}

/// What a kind's box holds, read like the daemon reads it: empty or "default" is the general timeout.
pub(crate) fn kind_timeout(text: &str) -> Result<TimeoutSetting, String> {
    let text = text.trim();
    if text.is_empty() || text.eq_ignore_ascii_case("same") || text.eq_ignore_ascii_case("same as above") {
        return Ok(TimeoutSetting::Default);
    }
    TimeoutSetting::parse(&Value::String(text.to_string()), true).map_err(|e| sentence(&e))
}

/// The box's text for a kind's setting.
/// What the box of the general timeout says: without one, the suggestion.
fn timeout_text(s: TimeoutSetting) -> String { if matches!(s, TimeoutSetting::Minutes(_)) { s.describe() } else { suggested() } }

fn kind_text(s: TimeoutSetting) -> String {
    match s {
        TimeoutSetting::Default => String::new(),
        TimeoutSetting::None => "never".into(),
        TimeoutSetting::Minutes(_) => s.describe(),
    }
}

/// The value written for a kind's setting.
fn kind_value(s: TimeoutSetting) -> Value {
    Value::String(match s {
        TimeoutSetting::Default => "default".into(),
        TimeoutSetting::None => "none".into(),
        TimeoutSetting::Minutes(_) => s.describe(),
    })
}

fn kind_of(r: &Response) -> String {
    serde_json::to_value(r).ok().and_then(|v| v.get("type").and_then(Value::as_str).map(str::to_string)).unwrap_or_else(|| "?".into())
}

/// The daemon does not know the request (an mlcd from before `policy.edit.v1`, or the mock before it learns them).
fn unsupported(error: &str) -> bool { is_unsupported(error) || error.contains("not in the mock yet") || error.contains("unknown variant") }

/// An error for people: no `Code: ` prefix, a full sentence.
fn plain(error: &str) -> String {
    const CODES: [&str; 6] = ["BadRequest: ", "NotFound: ", "Conflict: ", "Unauthorized: ", "Unavailable: ", "Internal: "];
    if is_unsupported(error) {
        return "this version of mlcd does not support it, update mlcd.".into();
    }
    sentence(CODES.iter().find_map(|c| error.strip_prefix(c)).unwrap_or(error))
}

fn sentence(text: &str) -> String {
    let text = text.trim();
    let mut chars = text.chars();
    let mut out: String = match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => return "Something went wrong.".into(),
    };
    if !out.ends_with(['.', '!', '?']) {
        out.push('.');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view() -> PolicyView {
        PolicyView {
            locks: locks::DEFAULT_LOCKS
                .iter()
                .map(|l| LockRow {
                    title: l.title.to_string(),
                    names: l.names.iter().map(|n| n.to_string()).collect(),
                    critical: l.critical,
                    instead: l.instead.into(),
                    default_instead: l.instead.into(),
                    unblocked: false,
                    custom: false,
                })
                .collect(),
            ..Default::default()
        }
    }

    fn row<'a>(v: &'a PolicyView, name: &str) -> &'a LockRow { v.locks.iter().find(|r| key(r) == name).unwrap() }

    #[test]
    fn a_critical_row_cant_be_unblocked() {
        let v = view();
        let e = unblocked_with(&v, row(&v, "rm"), false).unwrap_err();
        assert_eq!(e, "`rm` can't be unblocked (deleting must stay undoable); you can change what agents are told instead.");
        assert_eq!(unblocked_with(&v, row(&v, "kill"), true).unwrap(), Vec::<String>::new());
        assert_eq!(unblocked_with(&v, row(&v, "defaults"), false).unwrap(), vec!["defaults".to_string()]);
        let mut v2 = v.clone();
        v2.unblocked = vec!["defaults".into(), "osascript".into()];
        assert_eq!(unblocked_with(&v2, row(&v2, "defaults"), true).unwrap(), vec!["osascript".to_string()]);
    }

    #[test]
    fn an_instead_text_is_an_override_only_while_it_differs() {
        let v = view();
        let b = blocks_with_instead(&v, row(&v, "rm"), "Use delete_file, always.");
        assert_eq!(b, vec![Block { pattern: "rm".into(), instead: "Use delete_file, always.".into() }]);
        let mut v2 = v.clone();
        v2.blocks = b;
        let back = blocks_with_instead(&v2, row(&v2, "rm"), row(&v2, "rm").default_instead.clone().as_str());
        assert!(back.is_empty(), "the built-in text needs no override: {back:?}");
    }

    #[test]
    fn custom_blocks_are_added_edited_and_removed() {
        let mut v = view();
        assert!(blocks_with_added(&v, "  ", "").unwrap_err().contains("Type the command"));
        assert!(blocks_with_added(&v, "rm", "").unwrap_err().contains("already blocked"));
        let b = blocks_with_added(&v, "git push --force*", " Push normally. ").unwrap();
        assert_eq!(b, vec![Block { pattern: "git push --force*".into(), instead: "Push normally.".into() }]);
        v.blocks = b;
        v.locks.push(LockRow {
            title: String::new(),
            names: vec!["git push --force*".into()],
            critical: false,
            instead: "Push normally.".into(),
            default_instead: String::new(),
            unblocked: false,
            custom: true,
        });
        assert!(blocks_with_added(&v, "git push --force*", "").unwrap_err().contains("already in the list"));
        let edited = blocks_with_instead(&v, row(&v, "git push --force*"), "Never force.");
        assert_eq!(edited[0].instead, "Never force.");
        assert!(blocks_without(&v, "git push --force*").is_empty());
    }

    #[test]
    fn the_timeout_box() {
        assert_eq!(suggested(), "30 minutes");
        assert_eq!(timeout_minutes(""), Ok(TimeoutSetting::Minutes(30)));
        assert_eq!(timeout_minutes("1h"), Ok(TimeoutSetting::Minutes(60)));
        assert!(timeout_minutes("2 minutes").unwrap_err().contains("5 minutes"));
        assert!(timeout_minutes("none").unwrap_err().contains("switch it off"));
        assert_eq!(one_line("  a\n b  "), "a b");
        // Per kind: empty is the general one, "never" waits forever, else a duration of at least 5 minutes.
        assert_eq!(kind_timeout(""), Ok(TimeoutSetting::Default));
        assert_eq!(kind_timeout("default"), Ok(TimeoutSetting::Default));
        assert_eq!(kind_timeout("never"), Ok(TimeoutSetting::None));
        assert_eq!(kind_timeout("2 hours"), Ok(TimeoutSetting::Minutes(120)));
        assert!(kind_timeout("1 minute").unwrap_err().contains("5 minutes"));
        for s in [TimeoutSetting::Default, TimeoutSetting::None, TimeoutSetting::Minutes(45)] {
            assert_eq!(kind_timeout(&kind_text(s)), Ok(s));
            assert_eq!(TimeoutSetting::parse(&kind_value(s), true), Ok(s));
        }
        assert_eq!(plain("BadRequest: `rm` can't"), "`rm` can't.");
    }
}
