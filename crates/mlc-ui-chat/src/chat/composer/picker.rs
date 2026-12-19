//! Searchable model picker: provider accounts, favorites, models, reasoning
//! effort and permissions of the agent a message from this room goes to.
//! Changes go through the store (`configure_agent`, `set_permission_mode`,
//! the UI preferences); per decision G6 subscription badges and the "fast"
//! speed mode exist only with the mock source.
use super::*;
use gpui::{ClickEvent, Hsla, MouseButton, relative};
use mlc_protocol::{ModelInfo, PermissionMode};
use mlc_ui_state::{ManageAction, ModelAccount, StoreState, is_unsupported};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Group {
    Favorites,
    Account(usize),
    All,
}

pub(super) struct Picker {
    /// The pointer of the click that opened the picker; `None` from the
    /// keyboard (⌘⇧M, or Enter / Space on the trigger). Used only until the
    /// model trigger is laid out; a keyboard-opened picker then hangs from
    /// the composer, never from the pointer.
    pos: Option<Point<Pixels>>,
    group: Group,
    pub(super) cursor: usize,
    pub(super) scroll: ScrollHandle,
    permissions: bool,
}

const LEVELS: [(&str, &str); 7] = [
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("xhigh", "Extra High"),
    ("max", "Max"),
    ("ultra", "Ultra"),
    ("persistent", "Persistent"),
];

/// Reasoning levels offered for `provider`: what the `claude` CLI accepts
/// (low…max) for Claude Code, low / medium / high for the other daemon
/// providers, every level on the mock.
pub(super) fn effort_levels(provider: &ProviderId, mock: bool) -> &'static [(&'static str, &'static str)] {
    match provider {
        ProviderId::ClaudeCode => &LEVELS[..5],
        _ if mock => &LEVELS,
        _ => &LEVELS[..3],
    }
}

pub(super) fn effort_name(value: Option<&str>) -> &'static str { LEVELS.iter().find(|(id, _)| Some(*id) == value).map(|(_, name)| *name).unwrap_or("") }

fn matches_query(m: &ModelInfo, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    let fields = format!("{} {} {}", m.provider, m.display_name, m.id).to_lowercase();
    query.split_whitespace().all(|term| fields.contains(term))
}

/// The accounts models run on: the app's list, else one per signed-in provider.
pub(super) fn accounts(s: &StoreState) -> Vec<ModelAccount> {
    if s.prefs.model_accounts.is_empty() { ModelAccount::from_auth(&s.auth) } else { s.prefs.model_accounts.clone() }
}

fn filtered(s: &StoreState, accounts: &[ModelAccount], group: Group, query: &str) -> Vec<ModelInfo> {
    filter_models(&s.models, accounts, &s.prefs.favorite_models, group, query)
}

fn filter_models(catalog: &[ModelInfo], accounts: &[ModelAccount], favorites: &[String], group: Group, query: &str) -> Vec<ModelInfo> {
    let q = query.trim().to_lowercase();
    let mut models = catalog
        .iter()
        .filter(|m| {
            let visible = match group {
                Group::Favorites => !q.is_empty() || favorites.contains(&m.id),
                Group::Account(id) => accounts.iter().any(|a| a.id == id && a.provider == m.provider),
                Group::All => true,
            };
            visible && matches_query(m, &q)
        })
        .cloned()
        .collect::<Vec<_>>();
    models.sort_by_key(|m| favorites.iter().position(|id| id == &m.id).unwrap_or(usize::MAX));
    models
}

fn brand(provider: &ProviderId, cx: &App) -> Hsla {
    match provider {
        ProviderId::OpenAi => cx.theme().colors.text,
        ProviderId::ClaudeCode => mlc_ui_theme::color_for("Quill"),
        ProviderId::Xai => mlc_ui_theme::color_for("Bolt"),
        _ => cx.theme().colors.accent,
    }
}

/// Resolve only accounts belonging to the chosen provider, including after
/// removing a plan or switching the model through a favorite shortcut.
pub(super) fn account<'a>(accounts: &'a [ModelAccount], provider: &ProviderId, preferred: Option<usize>) -> Option<&'a ModelAccount> {
    accounts.iter().filter(|acc| &acc.provider == provider).min_by_key(|acc| Some(acc.id) != preferred)
}

/// The provider's mark; with several accounts of it (mock only) a badge names the selected one.
pub(super) fn account_icon(provider: &ProviderId, selected: Option<&ModelAccount>, accounts: &[ModelAccount], mock: bool, cx: &App) -> Div {
    let c = &cx.theme().colors;
    let multi = mock && accounts.iter().filter(|acc| &acc.provider == provider).nth(1).is_some();
    row()
        .relative()
        .flex_none()
        .size(px(if multi { 28. } else { 22. }))
        .justify_center()
        .child(icon(provider_icon(provider)).text_size(px(20.)).text_color(brand(provider, cx)).when(multi, |i| i.mr(px(5.)).mb(px(4.))))
        .when_some(selected.filter(|_| multi), |r, acc| {
            r.child(
                row()
                    .absolute()
                    .bottom_0()
                    .right_0()
                    .justify_center()
                    .min_w(px(18.))
                    .h(px(14.))
                    .px(px(2.))
                    .rounded(px(5.))
                    .bg(c.background)
                    .border_1()
                    .border_color(c.border_strong)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(10.))
                    .line_height(px(10.))
                    .text_color(c.text)
                    .child(badge(provider, &acc.label)),
            )
        })
}

fn badge(provider: &ProviderId, label: &str) -> String {
    let prefix = match provider {
        ProviderId::OpenAi => "O",
        ProviderId::ClaudeCode => "C",
        ProviderId::Xai => "X",
        _ => "M",
    };
    format!("{prefix}{}", label.trim().chars().next().unwrap_or('·')).to_uppercase()
}

/// Where the picker hangs: from the model trigger once it is laid out;
/// before that, from the pointer of the click that opened it, else (opened
/// from the keyboard) from the composer's top-left corner, else from the
/// window's middle. Never from a pointer the user didn't click with.
pub(super) fn picker_origin(
    trigger: Option<Bounds<Pixels>>,
    pointer: Option<Point<Pixels>>,
    composer: Option<Point<Pixels>>,
    viewport: gpui::Size<Pixels>,
) -> (Point<Pixels>, Anchor) {
    match (trigger, pointer, composer) {
        (Some(b), _, _) => (b.top_right() - point(px(0.), px(7.)), Anchor::BottomRight),
        (None, Some(pointer), _) => (pointer, Anchor::BottomRight),
        (None, None, Some(composer)) => (composer, Anchor::BottomLeft),
        (None, None, None) => (point(viewport.width / 2., viewport.height / 2.), Anchor::BottomLeft),
    }
}

fn update_error(e: &str) -> String {
    if is_unsupported(e) { "Changing the model isn't available yet".into() } else { format!("Could not change the model: {}", error_text(e)) }
}

impl ChatWidget {
    /// Open the model picker (or close it). Focus goes to its search field.
    /// `pointer`: where the click that opens it happened (`None` from the keyboard).
    pub(super) fn toggle_picker(&mut self, pointer: Option<Point<Pixels>>, w: &mut Window, cx: &mut Context<Self>) {
        if self.compose.picker.is_some() {
            self.close_picker(w, cx);
            return;
        }
        let Some(a) = self.delivery_agent(cx).cloned() else { return };
        self.compose.popover.close();
        self.assist.dismissed = true;
        let s = self.store.read(cx);
        let list = accounts(s);
        let group = if s.prefs.favorite_models.contains(&a.spec.model) {
            Group::Favorites
        } else {
            account(&list, &a.spec.provider, s.prefs.agent_accounts.get(&a.id).copied()).map_or(Group::All, |acc| Group::Account(acc.id))
        };
        let cursor = filtered(s, &list, group, "").iter().position(|m| m.id == a.spec.model).unwrap_or(0);
        self.compose.search.update(cx, |input, cx| input.clear(cx));
        let scroll = ScrollHandle::new();
        scroll.scroll_to_item(cursor);
        self.compose.picker = Some(Picker { pos: pointer, scroll, group, cursor, permissions: false });
        w.focus(&self.compose.search.focus_handle(cx), cx);
        cx.notify()
    }

    /// Open or close the model picker (⌘⇧M); nothing without an agent to configure.
    pub fn toggle_model_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) { self.toggle_picker(None, window, cx) }

    /// Whether the model picker is open.
    pub fn is_model_picker_open(&self) -> bool { self.compose.picker.is_some() }

    pub(super) fn close_picker(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.compose.picker = None;
        w.focus(&self.composer.focus_handle(cx), cx);
        cx.notify();
    }

    /// Switch the agent of this room to `m` (on the account the picker shows,
    /// else its current one). The effort stays when the provider accepts it,
    /// else it becomes medium (`None` for models without reasoning).
    pub(super) fn choose_model(&mut self, m: ModelInfo, cx: &mut Context<Self>) {
        let Some(agent) = self.delivery_agent(cx).cloned() else { return };
        let group = self.compose.picker.as_ref().map(|v| v.group);
        let s = self.store.read(cx);
        let mock = s.source_name() == "mock";
        let can = s.can(ManageAction::UpdateAgent);
        let list = accounts(s);
        let preferred = match group {
            Some(Group::Account(id)) => Some(id),
            _ => s.prefs.agent_accounts.get(&agent.id).copied(),
        };
        let acc = account(&list, &m.provider, preferred).map(|a| a.id);
        let same = m.provider == agent.spec.provider && m.id == agent.spec.model;
        let effort = if same {
            agent.spec.reasoning_effort.clone()
        } else if m.supports_reasoning {
            let levels = effort_levels(&m.provider, mock);
            agent.spec.reasoning_effort.clone().filter(|e| levels.iter().any(|(id, _)| id == e)).or_else(|| Some("medium".into()))
        } else {
            None
        };
        if same {
            // Only the account changes (a local preference).
            self.store.update(cx, |s, cx| s.assign_account(agent.id, acc, cx));
            cx.notify();
            return;
        }
        if !can {
            // A refused change leaves the agent's preferences as they are.
            self.error = Some(update_error("not available yet"));
            cx.notify();
            return;
        }
        self.configure(agent.id, m.provider, m.id, effort, Some(acc), cx);
    }

    /// `configure_agent`; a failure is shown above the composer. `account`:
    /// the account to assign once the change is accepted (`Some(None)`
    /// clears it; never assigned for a refused change).
    fn configure(
        &mut self,
        id: AgentId,
        provider: ProviderId,
        model: String,
        effort: Option<String>,
        account: Option<Option<usize>>,
        cx: &mut Context<Self>,
    ) {
        let task = self.store.update(cx, |s, cx| s.configure_agent(id, provider, model, effort, cx));
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| match res {
                Ok(_) => {
                    if let Some(acc) = account {
                        this.store.update(cx, |s, cx| s.assign_account(id, acc, cx));
                    }
                }
                Err(e) => {
                    this.error = Some(update_error(&e));
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// ⌘1…⌘9: switch to favorite `index`. Returns whether there is one.
    pub(super) fn favorite(&mut self, index: usize, cx: &mut Context<Self>) -> bool {
        if self.delivery_agent(cx).is_none() {
            return false;
        }
        let s = self.store.read(cx);
        let Some(model) = s.prefs.favorite_models.get(index).and_then(|id| s.models.iter().find(|m| m.id == *id)).cloned() else {
            return false;
        };
        if let Some(p) = self.compose.picker.as_mut() {
            p.group = Group::Favorites;
        }
        self.choose_model(model, cx);
        true
    }

    /// Enter in the search field: choose the highlighted model.
    pub(super) fn submit_search(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = &self.compose.picker else { return };
        let s = self.store.read(cx);
        if let Some(model) = filtered(s, &accounts(s), p.group, self.compose.search.read(cx).text()).get(p.cursor).cloned() {
            self.choose_model(model, cx);
            self.close_picker(w, cx);
        }
    }

    fn picker_keys(&mut self, ev: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        if self.compose.search.read(cx).buffer().marked_range().is_some() {
            return;
        }
        let key = ev.keystroke.key.as_str();
        let m = &ev.keystroke.modifiers;
        let search_focused = self.compose.search.read(cx).is_focused(w);
        let s = self.store.read(cx);
        let count = self.compose.picker.as_ref().map_or(1, |p| filtered(s, &accounts(s), p.group, self.compose.search.read(cx).text()).len().max(1));
        let secondary = is_secondary_only(m, cx);
        let Some(p) = &mut self.compose.picker else { return };
        match key {
            "escape" if p.permissions => p.permissions = false,
            "escape" => self.close_picker(w, cx),
            "m" if secondary && m.shift => self.close_picker(w, cx),
            "down" if !m.modified() => p.cursor = (p.cursor + 1) % count,
            "up" if !m.modified() => p.cursor = (p.cursor + count - 1) % count,
            "home" if !search_focused => p.cursor = 0,
            "end" if !search_focused => p.cursor = count - 1,
            _ if secondary && !m.shift && key.parse::<usize>().is_ok_and(|v| (1..=9).contains(&v)) => {
                if self.favorite(key.parse::<usize>().unwrap_or(1) - 1, cx) {
                    self.close_picker(w, cx)
                }
            }
            _ => return,
        }
        if let Some(p) = &self.compose.picker {
            p.scroll.scroll_to_item(p.cursor);
        }
        cx.stop_propagation();
        cx.notify()
    }

    /// The trigger in the card: provider mark, model, effort and account.
    pub(super) fn model_trigger(&self, a: &AgentInfo, show_tips: bool, cx: &Context<Self>) -> Stateful<Div> {
        let t = cx.theme();
        let c = &t.colors;
        let s = self.store.read(cx);
        let mock = s.source_name() == "mock";
        let compact = self.compact_header;
        let list = accounts(s);
        let name = s.models.iter().find(|m| m.provider == a.spec.provider && m.id == a.spec.model).map(|m| m.display_name.as_str()).unwrap_or(&a.spec.model);
        let account = account(&list, &a.spec.provider, s.prefs.agent_accounts.get(&a.id).copied());
        let effort = effort_name(a.spec.reasoning_effort.as_deref());
        let fast = mock && s.prefs.fast_agents.contains(&a.id);
        let mut detail = name.to_owned();
        if !effort.is_empty() {
            detail.push_str(&format!(" · {effort}"));
        }
        if fast {
            detail.push_str(" · Fast");
        }
        if let Some(account) = account {
            detail.push_str(&format!(" · {}", account.label));
        }
        let open = self.compose.picker.is_some();
        control("model-picker", format!("Choose model and reasoning · {detail}"), cx)
            .min_w_0()
            .flex_shrink_1()
            .h(px(34.))
            .px(px(if compact { 3. } else { 7. }))
            .gap(px(5.))
            .text_size(if compact { t.metrics.text_sm } else { t.metrics.text_base })
            .when(show_tips, |d| {
                // The agent's branch is shown here and in the tab strip's room info.
                let tip = if a.branch.is_empty() { detail } else { format!("{} on branch {} · {detail}", a.spec.name, a.branch) };
                d.tooltip(Tooltip::with_meta(tip, keys::label(PICKER_KEYS)))
            })
            .aria_expanded(open)
            .when(open, |d| d.bg(c.selected))
            .child(account_icon(&a.spec.provider, account, &list, mock, cx))
            .child(div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).text_color(c.text).child(name.to_owned()))
            .when(!effort.is_empty(), |d| {
                d.child(div().flex_none().font_weight(FontWeight::MEDIUM).text_color(c.text_muted).child(if compact && effort == "Extra High" {
                    "XHigh"
                } else {
                    effort
                }))
            })
            .when(fast, |d| d.child(icon(ic::BOLT).text_color(c.warning).text_size(px(14.))))
            .when_some(account.filter(|_| !compact), |d, account| {
                d.child(div().flex_none().w(px(1.)).h(px(13.)).mx(px(3.)).bg(c.border_strong))
                    .child(div().min_w_0().max_w(px(96.)).truncate().text_size(t.metrics.text_sm).text_color(c.text_muted).child(account.label.clone()))
            })
            .on_click(cx.listener(|this, ev: &ClickEvent, w, cx| {
                let pointer = match ev {
                    ClickEvent::Keyboard(_) => None,
                    _ => Some(ev.position()),
                };
                this.toggle_picker(pointer, w, cx)
            }))
    }

    pub(super) fn picker_view(&self, a: &AgentInfo, w: &Window, cx: &Context<Self>) -> Option<AnyElement> {
        let p = self.compose.picker.as_ref()?;
        let t = cx.theme();
        let c = &t.colors;
        let s = self.store.read(cx);
        let mock = s.source_name() == "mock";
        let can = s.can(ManageAction::UpdateAgent);
        let list = accounts(s);
        let current = account(&list, &a.spec.provider, s.prefs.agent_accounts.get(&a.id).copied());
        let preferred = match p.group {
            Group::Account(id) => Some(id),
            _ => current.map(|acc| acc.id),
        };
        let viewport = w.viewport_size();
        let zoom = (t.metrics.text_base - px(14.)).max(px(0.));
        let width = (viewport.width - px(20.)).min(px(584.) + zoom * 24.);
        let height = (viewport.height - px(20.)).min(px(360.) + zoom * 12.);
        let narrow = width < px(535.);
        let query = self.compose.search.read(cx).text();
        let browsing = list.iter().find(|acc| p.group == Group::Account(acc.id));
        let favorites_only = p.group == Group::Favorites && query.trim().is_empty();
        let mut rail = column().flex_none().w(px(46.)).border_r_1().border_color(c.border).py(px(6.)).items_center().gap(px(3.));
        let choose_group = |g| {
            cx.listener(move |this, _: &ClickEvent, w, cx| {
                if let Some(p) = &mut this.compose.picker {
                    let already_open = if g == Group::Favorites { favorites_only } else { p.group == g };
                    p.group = if already_open { Group::All } else { g };
                    p.cursor = 0;
                    p.scroll.scroll_to_item(0);
                    p.permissions = false;
                }
                this.compose.search.update(cx, |q, cx| q.clear(cx));
                w.focus(&this.compose.search.focus_handle(cx), cx);
                cx.notify()
            })
        };
        rail = rail.child(
            control("favorites", "Favorite models", cx)
                .w(px(36.))
                .h(px(36.))
                .aria_selected(favorites_only)
                .when(favorites_only, |d| d.bg(c.accent_subtle).text_color(c.accent))
                .child(icon(ic::STAR).text_size(px(19.)))
                .tooltip(Tooltip::text("Favorites · click again for all models"))
                .on_click(choose_group(Group::Favorites)),
        );
        let mut rail_accounts = column().id("picker-accounts").flex_1().min_h_0().overflow_y_scroll().gap(px(3.));
        for acc in &list {
            let g = Group::Account(acc.id);
            let selected = current.is_some_and(|selected| selected.id == acc.id);
            let mut tip = format!("{} · {}", acc.provider, acc.label);
            if selected {
                tip.push_str(" · Active account");
            }
            rail_accounts = rail_accounts.child(
                control(("model-account", acc.id), tip.clone(), cx)
                    .w(px(36.))
                    .px_0()
                    .h(px(36.))
                    .aria_selected(p.group == g)
                    .when(p.group == g, |d| d.bg(c.accent_subtle))
                    .child(account_icon(&acc.provider, Some(acc), &list, mock, cx))
                    .tooltip(Tooltip::text(if p.group == g { format!("{tip} · Click again for all models") } else { tip }))
                    .on_click(choose_group(g)),
            );
        }
        let manage = if mock { "Manage providers and subscriptions" } else { "Manage providers" };
        rail = rail.child(rail_accounts).child(
            control("add-account", manage, cx).child(icon(ic::PLUS).text_size(px(19.))).tooltip(Tooltip::text(manage)).on_click(cx.listener(
                |this, e: &ClickEvent, w, cx| {
                    this.close_picker(w, cx);
                    show_menu(Surface::Providers, e.position(), w, cx);
                },
            )),
        );
        let models = filtered(s, &list, p.group, query);
        let mut rows = column().id("model-rows").track_scroll(&p.scroll).flex_1().min_h_0().overflow_y_scroll().gap(px(2.)).pt(px(6.));
        for (i, m) in models.iter().enumerate() {
            let target = account(&list, &m.provider, preferred);
            let active = m.id == a.spec.model && m.provider == a.spec.provider && current.map(|acc| acc.id) == target.map(|acc| acc.id);
            let mut label = m.display_name.clone();
            if let Some(acc) = target {
                label.push_str(&format!(" · {}", acc.label));
            }
            if active {
                label.push_str(" · Selected");
            }
            let fav = s.prefs.favorite_models.iter().position(|id| id == &m.id);
            let model = m.clone();
            let id = m.id.clone();
            let bg = c.hover;
            let star = if fav.is_some() { c.warning } else { c.text_faint };
            rows = rows.child(
                row()
                    .id(("model-row", i))
                    .flex_none()
                    .h(t.metrics.control_height() + px(2.))
                    .gap(px(2.))
                    .rounded(px(7.))
                    .pr(px(7.))
                    .when(i == p.cursor, |d| d.bg(c.elevated))
                    .hover(move |s| s.bg(bg))
                    .child(
                        control(("choose-model", i), label.clone(), cx)
                            .h(t.metrics.control_height())
                            .px(px(5.))
                            .tooltip(Tooltip::text(if can { label } else { "Changing the model isn't available yet".into() }))
                            .flex_1()
                            .min_w_0()
                            .justify_start()
                            .gap(px(7.))
                            .aria_selected(active)
                            .text_color(c.text)
                            .when(!can && !active, |d| d.opacity(0.6))
                            .child(if browsing.is_some() {
                                icon(provider_icon(&model.provider)).w(px(20.)).text_color(brand(&model.provider, cx))
                            } else {
                                account_icon(&model.provider, target, &list, mock, cx)
                            })
                            .child(div().min_w_0().truncate().font_weight(FontWeight::MEDIUM).child(model.display_name.clone()))
                            .when(active, |d| d.child(icon(ic::CHECK).text_size(px(14.)).text_color(c.accent)))
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.choose_model(model.clone(), cx);
                                this.close_picker(w, cx)
                            })),
                    )
                    .child(
                        control(("star", i), format!("{} {}", if fav.is_some() { "Remove favorite" } else { "Favorite" }, m.display_name), cx)
                            .w(px(28.))
                            .px_0()
                            .aria_selected(fav.is_some())
                            .text_color(star)
                            .tooltip(Tooltip::text(if fav.is_some() { "Remove from favorites" } else { "Add to favorites" }))
                            .child(icon(ic::STAR).text_size(px(15.)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.store.update(cx, |s, cx| s.toggle_favorite_model(&id, cx));
                                if let Some(p) = &mut this.compose.picker {
                                    p.cursor = 0;
                                    p.scroll.scroll_to_item(0);
                                }
                                cx.notify();
                            })),
                    )
                    .when_some(fav.filter(|n| !narrow && *n < 9), |d, n| {
                        d.child(
                            div()
                                .flex_none()
                                .text_size(t.metrics.text_xs)
                                .px(px(5.))
                                .py(px(2.))
                                .bg(c.selected)
                                .rounded(px(4.))
                                .text_color(c.text_muted)
                                .child(keys::label(&format!("secondary-{}", n + 1))),
                        )
                    }),
            );
        }
        if models.is_empty() {
            rows = rows.child(div().p(px(9.)).text_color(c.text_faint).child(if favorites_only {
                "Select a provider or search all models."
            } else {
                "No matching models"
            }));
        }
        let center = column()
            .flex_1()
            .min_w_0()
            .h_full()
            .px(px(10.))
            .pb(px(6.))
            .child(
                row()
                    .flex_none()
                    .h(t.metrics.control_height() + px(12.))
                    .gap(px(6.))
                    .px(px(4.))
                    .border_b_1()
                    .border_color(if self.compose.search.read(cx).is_focused(w) { c.accent.opacity(0.65) } else { c.border })
                    .child(icon(ic::SEARCH).text_color(c.text_faint))
                    .child(space().child(self.compose.search.clone()))
                    .child(
                        div()
                            .max_w(relative(0.4))
                            .truncate()
                            .text_color(if browsing.is_some() { c.accent } else { c.text_muted })
                            .text_size(t.metrics.text_xs)
                            .child(match browsing {
                                Some(acc) => acc.label.clone(),
                                None if favorites_only => "Favorites".into(),
                                None => "All models".into(),
                            }),
                    ),
            )
            .child(rows);
        let mut footer = row().flex_none().h(t.metrics.control_height() + px(10.)).px(px(10.)).border_t_1().border_color(c.border).bg(c.code_bg);
        if mock {
            let fast = s.prefs.fast_agents.contains(&a.id);
            let agent_id = a.id;
            let mut modes = row().p(px(2.)).rounded(px(8.)).bg(c.selected);
            for (idx, (label, enable)) in [("Standard", false), ("Fast", true)].into_iter().enumerate() {
                modes = modes.child(
                    control(("speed", idx), label, cx)
                        .h(px(25.))
                        .rounded(px(6.))
                        .text_size(t.metrics.text_xs)
                        .aria_selected(enable == fast)
                        .when(enable == fast, |d| d.bg(c.border_strong).text_color(c.text))
                        .when(enable, |d| d.child(icon(ic::BOLT).text_size(px(14.))))
                        .child(label)
                        .on_click(cx.listener(move |this, _, _, cx| this.store.update(cx, |store, cx| store.set_fast(agent_id, enable, cx)))),
                );
            }
            footer = footer.child(modes);
        }
        let footer = footer.child(space()).child(
            control("access", "Change permissions", cx)
                .aria_expanded(p.permissions)
                .child(icon(if a.spec.permission_mode == PermissionMode::FullAuto { ic::SHIELD_SLASH } else { ic::SHIELD }))
                .child(crate::model::mode_label(a.spec.permission_mode))
                .child(icon(if p.permissions { ic::CARET_DOWN } else { ic::CARET_UP }).text_size(t.metrics.text_xs))
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Some(p) = &mut this.compose.picker {
                        p.permissions = !p.permissions;
                        cx.notify()
                    }
                })),
        );
        let panel = column()
            .id("model-panel")
            .tab_group()
            .role(Role::Dialog)
            .aria_label("Models and reasoning")
            .occlude()
            .w(width)
            .h(height)
            .rounded(t.metrics.radius_lg)
            .bg(c.surface)
            .border_1()
            .border_color(c.border)
            .shadow_lg()
            .overflow_hidden()
            .text_color(c.text)
            .text_size(t.metrics.text_sm)
            .capture_key_down(cx.listener(Self::picker_keys))
            .on_mouse_down_out(cx.listener(|this, ev: &MouseDownEvent, w, cx| {
                // The trigger toggles the picker itself.
                if ev.button == MouseButton::Left && this.compose.anchor.get().is_some_and(|b| b.contains(&ev.position)) {
                    return;
                }
                this.close_picker(w, cx)
            }))
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .child(div().flex().flex_1().min_h_0().child(rail).child(center).child(self.reasoning(a, p, current, narrow, cx)))
            .child(footer);
        let (origin, corner) = picker_origin(self.compose.anchor.get(), p.pos, self.compose.popover.origin.get(), w.viewport_size());
        Some(popover(origin, corner, None, panel))
    }

    fn reasoning(&self, a: &AgentInfo, p: &Picker, current: Option<&ModelAccount>, narrow: bool, cx: &Context<Self>) -> AnyElement {
        let c = &cx.theme().colors;
        let s = self.store.read(cx);
        let mock = s.source_name() == "mock";
        let can = s.can(ManageAction::UpdateAgent);
        let model = s.models.iter().find(|m| m.id == a.spec.model && m.provider == a.spec.provider);
        let metrics = &cx.theme().metrics;
        let active = model.map(|m| m.display_name.clone()).unwrap_or_else(|| a.spec.model.clone());
        let active_label = current.map_or_else(|| "Active".to_owned(), |acc| format!("Active · {}", acc.label));
        let header = row()
            .flex_none()
            .h(metrics.control_height() + px(12.))
            .px(px(7.))
            .gap(px(6.))
            .border_b_1()
            .border_color(c.border)
            .child(div().flex_none().font_weight(FontWeight::MEDIUM).child(if p.permissions { "Permissions" } else { "Reasoning" }))
            .child(space())
            .when_some(model.filter(|_| !p.permissions), |r, m| {
                let context = format!("{}k", m.context_window / 1000);
                r.child(div().truncate().text_size(metrics.text_xs).text_color(c.text_faint).child(if narrow { context } else { format!("{context} context") }))
            });
        let mut body = column().id("reasoning").flex_1().min_h_0().overflow_y_scroll().py(px(4.));
        if p.permissions {
            for (i, mode) in [PermissionMode::ReadOnly, PermissionMode::WorkspaceWrite, PermissionMode::FullAuto].into_iter().enumerate() {
                let label = crate::model::mode_label(mode);
                let id = a.id;
                let selected = a.spec.permission_mode == mode;
                body = body.child(
                    control(("permission", i), if selected { format!("{label} · Selected") } else { label.to_owned() }, cx)
                        .h(metrics.control_height())
                        .aria_selected(selected)
                        .child(label)
                        .child(space())
                        .when(selected, |r| r.child(icon(ic::CHECK)))
                        .on_click(cx.listener(move |this, _, w, cx| {
                            if !selected {
                                let task = this.store.update(cx, |s, cx| s.set_permission_mode(id, mode, cx));
                                cx.spawn(async move |this, cx| {
                                    if let Err(e) = task.await {
                                        let _ = this.update(cx, |this, cx| {
                                            this.error = Some(format!("Could not change the permission mode: {}", error_text(&e)));
                                            cx.notify();
                                        });
                                    }
                                })
                                .detach();
                            }
                            if let Some(p) = &mut this.compose.picker {
                                p.permissions = false
                            }
                            // The rows go away: keep the picker's keys (Esc) working.
                            w.focus(&this.compose.search.focus_handle(cx), cx);
                            cx.notify();
                        })),
                );
            }
        } else if model.is_none_or(|m| m.supports_reasoning) {
            let current_effort = a.spec.reasoning_effort.as_deref().unwrap_or("medium");
            for (i, (value, name)) in effort_levels(&a.spec.provider, mock).iter().enumerate() {
                let id = a.id;
                let provider = a.spec.provider.clone();
                let model = a.spec.model.clone();
                let selected = current_effort == *value;
                body = body.child(
                    control(("effort", i), if selected { format!("{name} · Selected") } else { (*name).to_owned() }, cx)
                        .text_color(c.text)
                        .h(metrics.control_height() - px(1.))
                        .aria_selected(selected)
                        .aria_disabled(!can)
                        .child(*name)
                        .child(space())
                        .when(*value == "medium" && !selected && !narrow, |v| v.child(div().text_color(c.text_faint).text_size(metrics.text_xs).child("Default")))
                        .when(selected, |v| v.bg(c.hover).font_weight(FontWeight::MEDIUM).child(icon(ic::CHECK).text_size(px(15.)).text_color(c.accent)))
                        .when(!can, |v| v.opacity(0.6).tooltip(Tooltip::text("Changing the reasoning effort isn't available yet")))
                        .when(can && !selected, |v| {
                            v.on_click(cx.listener(move |this, _, _, cx| this.configure(id, provider.clone(), model.clone(), Some((*value).into()), None, cx)))
                        }),
                );
            }
        } else {
            body = body.child(div().p(px(8.)).text_color(c.text_muted).child("Unavailable for this model."));
        }
        let summary = row()
            .id("active-model")
            .flex_none()
            .h(metrics.control_height() + metrics.text_xs)
            .border_t_1()
            .border_color(c.border)
            .px(px(7.))
            .gap(px(7.))
            .tooltip(Tooltip::text(format!("{active} · {active_label}")))
            .child(icon(provider_icon(&a.spec.provider)).text_color(brand(&a.spec.provider, cx)))
            .child(
                column()
                    .flex_1()
                    .min_w_0()
                    .line_height(metrics.text_sm + px(4.))
                    .child(div().truncate().font_weight(FontWeight::MEDIUM).child(active))
                    .child(div().truncate().text_size(metrics.text_xs).text_color(c.text_muted).child(active_label)),
            );
        column()
            .flex_none()
            .w(px(if narrow { 154. } else { 196. }) + (metrics.text_sm - px(13.)).max(px(0.)) * 12.)
            .px(px(8.))
            .border_l_1()
            .border_color(c.border)
            .child(header)
            .child(body)
            .child(summary)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{Group, LEVELS, ModelAccount, ModelInfo, ProviderId, account, badge, effort_levels, filter_models, picker_origin};
    use gpui::{Anchor, Bounds, point, px, size};

    /// The picker hangs from its trigger; before the trigger is laid out, a
    /// keyboard-opened picker (no pointer) hangs from the composer, never
    /// from wherever the mouse happens to be.
    #[test]
    fn keyboard_opened_picker_never_hangs_from_the_pointer() {
        let trigger = Bounds::new(point(px(500.), px(600.)), size(px(120.), px(34.)));
        let pointer = point(px(30.), px(40.));
        let composer = point(px(200.), px(560.));
        let viewport = size(px(1000.), px(800.));
        assert_eq!(picker_origin(Some(trigger), Some(pointer), Some(composer), viewport), (point(px(620.), px(593.)), Anchor::BottomRight));
        assert_eq!(picker_origin(Some(trigger), None, Some(composer), viewport), (point(px(620.), px(593.)), Anchor::BottomRight));
        assert_eq!(picker_origin(None, Some(pointer), Some(composer), viewport), (pointer, Anchor::BottomRight), "a click: its pointer");
        assert_eq!(picker_origin(None, None, Some(composer), viewport), (composer, Anchor::BottomLeft), "the keyboard: the composer");
        assert_eq!(picker_origin(None, None, None, viewport), (point(px(500.), px(400.)), Anchor::BottomLeft));
    }

    #[test]
    fn search_uses_name_and_id_and_only_expands_favorites_for_nonempty_queries() {
        let model = ModelInfo { provider: ProviderId::OpenAi, id: "gpt-6.3".into(), display_name: "6.3 Astra".into(), context_window: 100_000, supports_reasoning: true, caps: Default::default() };
        let other = ModelInfo { provider: ProviderId::ClaudeCode, id: "opus".into(), display_name: "Claude Opus".into(), ..model.clone() };
        let models = [model, other];
        let favorites = ["opus".to_owned()];
        let plans = [ModelAccount { id: 7, provider: ProviderId::ClaudeCode, label: "Work".into() }];
        let results = |group, query: &str| filter_models(&models, &plans, &favorites, group, query).into_iter().map(|m| m.id).collect::<Vec<_>>();
        assert_eq!(results(Group::All, ""), ["opus", "gpt-6.3"]);
        assert_eq!(results(Group::Favorites, "  "), ["opus"]);
        assert_eq!(results(Group::Favorites, "Astra  GPT"), ["gpt-6.3"]);
        assert_eq!(results(Group::All, "gpt astra"), ["gpt-6.3"]);
        assert!(results(Group::All, "astra opus").is_empty());
        assert!(results(Group::Account(7), "gpt").is_empty());
        assert_eq!(results(Group::Account(7), "opus"), ["opus"]);
    }

    #[test]
    fn account_selection_respects_provider_and_falls_back_after_removal() {
        let plans = [
            ModelAccount { id: 0, provider: ProviderId::OpenAi, label: "Pro".into() },
            ModelAccount { id: 7, provider: ProviderId::ClaudeCode, label: "Work".into() },
            ModelAccount { id: 8, provider: ProviderId::ClaudeCode, label: "Personal".into() },
        ];
        let provider = &ProviderId::ClaudeCode;
        assert_eq!(account(&plans, provider, Some(8)).unwrap().label, "Personal");
        assert_eq!(account(&plans, provider, Some(0)).unwrap().label, "Work");
        assert_eq!(account(&plans[..2], provider, Some(8)).unwrap().label, "Work");
        assert!(account(&plans, &ProviderId::Xai, None).is_none());
        assert_eq!(badge(provider, &plans[1].label), "CW");
        assert_eq!(badge(provider, &plans[2].label), "CP");
        assert_eq!(badge(provider, "  Personal "), "CP");
    }

    #[test]
    fn effort_levels_follow_what_the_backend_accepts() {
        let ids = |p: &ProviderId, mock| effort_levels(p, mock).iter().map(|(id, _)| *id).collect::<Vec<_>>();
        // `claude` CLI: low, medium, high, xhigh, max (mlc-claude-code).
        assert_eq!(ids(&ProviderId::ClaudeCode, false), ["low", "medium", "high", "xhigh", "max"]);
        assert_eq!(ids(&ProviderId::ClaudeCode, true), ids(&ProviderId::ClaudeCode, false));
        assert_eq!(ids(&ProviderId::OpenAi, false), ["low", "medium", "high"]);
        assert_eq!(effort_levels(&ProviderId::Xai, true).len(), LEVELS.len());
    }
}
