//! Searchable model picker: provider accounts and keyed providers, favorites,
//! models (vendor groups for OpenRouter's long list), the reasoning effort,
//! thinking and fast mode of the model, and the permissions of the agent a
//! message from this room goes to. Changes go through the store
//! (`configure_agent`, `update_agent`, `set_permission_mode`, the UI preferences).
//!
//! What a model offers comes from its data (`ModelInfo::caps`, docs/specs/providers.md
//! §4, §5, §12): the effort rows are `ReasoningCaps::choices()`, the Thinking
//! switch exists where a model can be switched off and has no levels, the Fast
//! switch where `caps.fast` is set. Nothing here lists levels per provider.
use super::*;
use gpui::{ClickEvent, Hsla, MouseButton, ScrollStrategy, UniformListScrollHandle, relative, uniform_list};
use mlc_protocol::providers as providers_catalog;
use mlc_protocol::reasoning::{ReasoningCaps, effort_label};
use mlc_protocol::{ModelInfo, ModelPrice, PermissionMode, ProviderState};
use mlc_ui_kit::Switch;
use mlc_ui_state::{ManageAction, ModelAccount, StoreState, is_unsupported};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

/// Height of every row of the list (a uniform list lays out only the visible ones).
const ROW_H: f32 = 42.;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Group {
    Favorites,
    Account(usize),
    /// A provider reached with an API key (Together, Z.AI, OpenRouter).
    Provider(ProviderId),
    All,
}

/// Scroll position of the model list. `scroll_to_item` keeps the signature the composer
/// calls (it resets the list when the query changes).
#[derive(Clone)]
pub(super) struct ListScroll(UniformListScrollHandle);

impl ListScroll {
    fn new() -> Self { Self(UniformListScrollHandle::new()) }
    pub(super) fn scroll_to_item(&self, ix: usize) { self.0.scroll_to_item(ix, ScrollStrategy::Nearest) }
}

/// What a listing was built from: the same key, the same rows.
#[derive(Clone, Debug, PartialEq)]
struct ListKey {
    query: String,
    group: Group,
    /// `StoreState::meta_revision`: models, favorites, accounts.
    meta: u64,
    /// Bumped when a vendor section is opened or closed.
    sections: u64,
}

pub(super) struct Picker {
    /// The pointer of the click that opened the picker; `None` from the
    /// keyboard (⌘⇧M, or Enter / Space on the trigger). Used only until the
    /// model trigger is laid out; a keyboard-opened picker then hangs from
    /// the composer, never from the pointer.
    pos: Option<Point<Pixels>>,
    group: Group,
    /// Index into the listing's entries (headers included).
    pub(super) cursor: usize,
    pub(super) scroll: ListScroll,
    permissions: bool,
    /// Vendor sections that are open (`vendor:<slug>`); the rest are collapsed.
    expanded: HashSet<String>,
    sections: u64,
    /// The last listing: filtering 477 models happens once per query, not once per frame.
    cache: RefCell<Option<(ListKey, Rc<Listing>)>>,
}

// ───────────────────────────── the data of the list ─────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Entry {
    Model(ModelInfo),
    /// A vendor section of the gateway's models.
    Header { key: String, slug: String, label: String, count: usize, open: bool },
}

/// The rows of the list: favorites first, then the direct models, then OpenRouter's by vendor.
#[derive(Debug)]
pub(super) struct Listing {
    pub(super) entries: Vec<Entry>,
    /// A query is typed: every section is open and the headers are labels, not stops.
    pub(super) searching: bool,
}

impl Listing {
    /// Models are stops; headers are stops unless a query keeps every section open.
    fn selectable(&self, i: usize) -> bool {
        match self.entries.get(i) {
            Some(Entry::Model(_)) => true,
            Some(Entry::Header { .. }) => !self.searching,
            None => false,
        }
    }

    /// `cursor` moved onto a stop: clamped to the list, then to the next stop (else the previous one).
    pub(super) fn settle(&self, cursor: usize) -> usize {
        let len = self.entries.len();
        if len == 0 {
            return 0;
        }
        let at = cursor.min(len - 1);
        (at..len).find(|i| self.selectable(*i)).or_else(|| (0..at).rev().find(|i| self.selectable(*i))).unwrap_or(0)
    }

    /// The next stop after `from` (wrapping), forward or backward.
    pub(super) fn step(&self, from: usize, forward: bool) -> usize {
        let len = self.entries.len();
        let at = self.settle(from);
        for k in 1..=len {
            let i = if forward { (at + k) % len } else { (at + len - k) % len };
            if self.selectable(i) {
                return i;
            }
        }
        at
    }

    pub(super) fn first(&self) -> usize { (0..self.entries.len()).find(|i| self.selectable(*i)).unwrap_or(0) }

    pub(super) fn last(&self) -> usize { (0..self.entries.len()).rev().find(|i| self.selectable(*i)).unwrap_or(0) }

    /// The row of a model (when its section is open).
    pub(super) fn position(&self, provider: &ProviderId, id: &str) -> Option<usize> {
        self.entries.iter().position(|e| matches!(e, Entry::Model(m) if &m.provider == provider && m.id == id))
    }
}

/// The company behind a gateway model: `caps.vendor`, else the id's prefix (`z-ai/glm-5.2`).
fn vendor_slug(m: &ModelInfo) -> String {
    let from_caps = m.caps.vendor.as_deref().map(str::trim).filter(|v| !v.is_empty());
    let from_id = m.id.split_once('/').map(|(v, _)| v.trim()).filter(|v| !v.is_empty());
    from_caps.or(from_id).unwrap_or("other").to_lowercase()
}

/// A vendor slug for people: the catalog's name for it (`z-ai` -> "Z.AI"), else the slug in title case.
fn vendor_label(slug: &str) -> String {
    let known = providers_catalog::catalog().iter().find(|e| e.slug == slug || e.vendor_ids.iter().any(|v| v == slug));
    match known {
        Some(e) => e.name.clone(),
        None => slug
            .split(['-', '_'])
            .filter(|w| !w.is_empty())
            .map(|w| {
                let mut chars = w.chars();
                chars.next().map(|first| first.to_uppercase().chain(chars).collect::<String>()).unwrap_or_default()
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// The mark key of a vendor slug: the catalog row that publishes under it (`x-ai` -> `xai`, `qwen` -> `alibaba`,
/// `meta-llama` -> `meta`), else the slug. OpenRouter's author prefixes are not mark keys (§13).
fn vendor_mark_key(slug: &str) -> String {
    let c = providers_catalog::catalog();
    let row = c.iter().find(|e| e.slug == slug).or_else(|| c.iter().find(|e| e.vendor_ids.iter().any(|v| v == slug)));
    row.map(|e| ProviderId::from_slug(&e.slug).mark_key()).unwrap_or_else(|| slug.to_string())
}

fn vendor_key(slug: &str) -> String { format!("vendor:{slug}") }

/// Build the list from the store's models (in their own order). One pass over the models per query.
pub(super) fn build_listing(
    models: &[ModelInfo],
    accounts: &[ModelAccount],
    favorites: &[String],
    group: &Group,
    query: &str,
    expanded: &HashSet<String>,
) -> Listing {
    let q = query.trim().to_lowercase();
    let searching = !q.is_empty();
    let terms: Vec<&str> = q.split_whitespace().collect();
    let mut provider_names: Vec<(&ProviderId, String)> = Vec::new();
    let mut vendor_names: HashMap<String, String> = HashMap::new();
    let mut favs: Vec<(usize, &ModelInfo)> = Vec::new();
    let mut rest: Vec<&ModelInfo> = Vec::new();
    for m in models {
        let visible = match group {
            Group::Favorites => searching || favorites.contains(&m.id),
            Group::Account(id) => accounts.iter().any(|a| a.id == *id && a.provider == m.provider),
            Group::Provider(p) => m.provider == *p,
            Group::All => true,
        };
        if !visible {
            continue;
        }
        if !terms.is_empty() {
            let name = match provider_names.iter().find(|(p, _)| **p == m.provider) {
                Some((_, n)) => n.clone(),
                None => {
                    let n = m.provider.display_name();
                    provider_names.push((&m.provider, n.clone()));
                    n
                }
            };
            let slug = vendor_slug(m);
            let vendor = vendor_names.entry(slug.clone()).or_insert_with(|| vendor_label(&slug));
            let hay = format!("{name} {} {} {} {slug} {vendor}", m.provider, m.display_name, m.id).to_lowercase();
            if !terms.iter().all(|t| hay.contains(t)) {
                continue;
            }
        }
        match favorites.iter().position(|id| id == &m.id) {
            Some(n) => favs.push((n, m)),
            None => rest.push(m),
        }
    }
    favs.sort_by_key(|(n, _)| *n);
    let mut entries: Vec<Entry> = favs.into_iter().map(|(_, m)| Entry::Model(m.clone())).collect();
    let mut by_vendor: Vec<(String, Vec<&ModelInfo>)> = Vec::new();
    let mut vendor_at: HashMap<String, usize> = HashMap::new();
    for m in rest {
        if m.provider != ProviderId::OpenRouter {
            entries.push(Entry::Model(m.clone()));
            continue;
        }
        let slug = vendor_slug(m);
        match vendor_at.get(&slug) {
            Some(i) => by_vendor[*i].1.push(m),
            None => {
                vendor_at.insert(slug.clone(), by_vendor.len());
                by_vendor.push((slug, vec![m]));
            }
        }
    }
    let mut sections: Vec<(String, String, Vec<&ModelInfo>)> =
        by_vendor.into_iter().map(|(slug, list)| (vendor_names.get(&slug).cloned().unwrap_or_else(|| vendor_label(&slug)), slug, list)).collect();
    sections.sort_by_key(|(label, ..)| label.to_lowercase());
    for (label, slug, list) in sections {
        let key = vendor_key(&slug);
        let open = searching || expanded.contains(&key);
        entries.push(Entry::Header { key, slug, label, count: list.len(), open });
        if open {
            entries.extend(list.into_iter().map(|m| Entry::Model(m.clone())));
        }
    }
    Listing { entries, searching }
}

// ───────────────────────────── reasoning and fast ─────────────────────────────

/// What the picker offers for `m`. A daemon older than `ModelInfo::caps` reports only
/// `supports_reasoning`; such a model keeps the levels its backend accepted then (the `claude`
/// CLI low to max, the others low to high, none of them switched off).
pub(super) fn reasoning_of(m: &ModelInfo) -> ReasoningCaps {
    if m.caps.reasoning.supported || !m.supports_reasoning {
        return m.caps.reasoning.clone();
    }
    let levels: &[&str] = if m.provider == ProviderId::ClaudeCode { &["low", "medium", "high", "xhigh", "max"] } else { &["low", "medium", "high"] };
    ReasoningCaps {
        supported: true,
        mandatory: true,
        default_enabled: true,
        efforts: levels.iter().map(|l| (*l).to_owned()).collect(),
        default_effort: Some("medium".into()),
        budget_tokens: false,
        can_disable: false,
    }
}

/// The value to store for the choice `target`: `None` (the model's default) when it is what the model
/// does on its own, else the canonical value.
fn stored_choice(caps: &ReasoningCaps, target: &str) -> Option<String> {
    if caps.current(None).as_deref() == Some(target) { None } else { Some(target.to_owned()) }
}

/// One row of the effort list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct EffortRow {
    pub(super) label: &'static str,
    /// What the model does now.
    pub(super) selected: bool,
    /// What the model does when nothing is asked.
    pub(super) default: bool,
    /// What choosing the row stores (`None`: the model's default).
    pub(super) stored: Option<String>,
}

/// What the effort part of the picker shows for a model and the effort the agent asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum EffortSection {
    /// The model does not reason: no section.
    None,
    /// It reasons and cannot be switched off, and has no levels.
    Always,
    /// It only has a switch (Off / On).
    Thinking { on: bool, stored: Option<String> },
    /// `ReasoningCaps::choices()`: Off first when the model can be switched off, then its levels.
    Levels(Vec<EffortRow>),
}

pub(super) fn effort_section(caps: &ReasoningCaps, requested: Option<&str>) -> EffortSection {
    if !caps.supported {
        return EffortSection::None;
    }
    let in_force = caps.current(requested);
    if caps.efforts.is_empty() {
        if !caps.can_disable {
            return EffortSection::Always;
        }
        let on = in_force.as_deref() != Some("none");
        return EffortSection::Thinking { on, stored: stored_choice(caps, if on { "none" } else { "on" }) };
    }
    let default = caps.current(None);
    EffortSection::Levels(
        caps.choices()
            .into_iter()
            .map(|c| EffortRow {
                label: c.label,
                selected: in_force.as_deref() == Some(c.value.as_str()),
                default: default.as_deref() == Some(c.value.as_str()),
                stored: stored_choice(caps, &c.value),
            })
            .collect(),
    )
}

/// The effort an agent takes along to model `m`: what the new model resolves its current choice to.
fn carried_effort(m: &ModelInfo, current: Option<&str>) -> Option<String> {
    let caps = reasoning_of(m);
    if !caps.supported {
        return None;
    }
    match current {
        // A model whose data says nothing keeps the old default of the picker.
        None if !m.caps.reasoning.supported => caps.default_effort.clone(),
        None => None,
        Some(e) => caps.current(Some(e)).filter(|v| !(v == "on" && !caps.efforts.is_empty())),
    }
}

/// The effort shown on the trigger; empty when the agent runs the model's default.
fn effort_text(m: Option<&ModelInfo>, effort: Option<&str>) -> String {
    let Some(e) = effort else { return String::new() };
    let value = match m {
        Some(m) => {
            let caps = reasoning_of(m);
            if !caps.supported {
                return String::new();
            }
            caps.current(Some(e)).unwrap_or_default()
        }
        None => e.to_owned(),
    };
    match value.as_str() {
        "none" => "Thinking off",
        "on" => "Thinking",
        v => effort_label(v),
    }
    .to_owned()
}

/// Fast mode is on for an agent that asked for it on a model that has a faster tier (the daemon ignores
/// the request elsewhere, so the trigger must not claim it).
fn fast_on(t: &AgentTuning, m: Option<&ModelInfo>) -> bool { t.speed == Some(Speed::Fast) && m.is_some_and(|m| m.caps.fast.is_some()) }

// ───────────────────────────── badges ─────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tone {
    Muted,
    Warn,
    Accent,
}

/// Context size: `1M`, `203k`, `900`.
pub(super) fn fmt_context(n: u32) -> String {
    if n >= 1_000_000 {
        let tenths = n / 100_000;
        if tenths.is_multiple_of(10) { format!("{}M", tenths / 10) } else { format!("{}.{}M", tenths / 10, tenths % 10) }
    } else if n >= 1000 {
        format!("{}k", n / 1000 + u32::from(n % 1000 >= 500))
    } else {
        n.to_string()
    }
}

/// A price per million tokens: `$3`, `$0.15`, `$0.075`.
fn usd(v: f64) -> String {
    if !v.is_finite() || v < 0. {
        return "?".into();
    }
    let text = if v < 0.1 {
        format!("{v:.3}")
    } else if v < 10. {
        format!("{v:.2}")
    } else {
        format!("{v:.0}")
    };
    let text = if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.').to_owned() } else { text };
    format!("${text}")
}

fn fmt_price(p: &ModelPrice) -> Option<(String, Tone)> {
    if p.is_free() {
        return Some(("Free".into(), Tone::Accent));
    }
    Some((format!("{} / {} per M", usd(p.input?), usd(p.output?)), Tone::Muted))
}

/// The line under a model's name.
pub(super) fn badges(m: &ModelInfo) -> Vec<(String, Tone)> {
    let mut out = Vec::new();
    if m.caps.tools == Some(false) {
        out.push(("Cannot run agents".to_owned(), Tone::Warn));
    }
    if m.context_window > 0 {
        out.push((fmt_context(m.context_window), Tone::Muted));
    }
    out.extend(m.caps.price.as_ref().and_then(fmt_price));
    if m.caps.tools == Some(true) {
        out.push(("Tools".into(), Tone::Muted));
    }
    if m.caps.vision {
        out.push(("Vision".into(), Tone::Muted));
    }
    let reasoning = reasoning_of(m);
    match reasoning.efforts.len() {
        _ if !reasoning.supported => {}
        0 => out.push(("Thinking".into(), Tone::Muted)),
        1 => out.push(("1 level".into(), Tone::Muted)),
        n => out.push((format!("{n} levels"), Tone::Muted)),
    }
    if let Some(i) = m.caps.intelligence.filter(|i| i.is_finite()) {
        out.push((format!("IQ {i:.0}"), Tone::Muted));
    }
    out
}

fn model_tip(m: &ModelInfo) -> String {
    let mut parts = vec![format!("{} · {}", m.display_name, m.id)];
    parts.extend(badges(m).into_iter().map(|(t, _)| t));
    parts.join(" · ")
}

// ───────────────────────────── accounts and providers ─────────────────────────────

/// The accounts models run on: the app's list, else one per signed-in provider.
pub(super) fn accounts(s: &StoreState) -> Vec<ModelAccount> {
    if s.prefs.model_accounts.is_empty() { ModelAccount::from_auth(&s.auth) } else { s.prefs.model_accounts.clone() }
}

/// Providers reached with a key of the user's own: OpenRouter first, then by name. A provider that is
/// already an account (the xAI sign-in) is not listed twice.
fn keyed_providers<'a>(s: &'a StoreState, accounts: &[ModelAccount]) -> Vec<&'a ProviderState> {
    let mut list: Vec<&ProviderState> = s
        .providers
        .list
        .iter()
        .filter(|p| p.keys.has_key() && p.kind.has_agent_models() && p.id.uses_api_keys() && !accounts.iter().any(|a| a.provider == p.id))
        .collect();
    list.sort_by_key(|p| (p.id != ProviderId::OpenRouter, p.name.to_lowercase()));
    list
}

/// Resolve only accounts belonging to the chosen provider, including after
/// removing a plan or switching the model through a favorite shortcut.
pub(super) fn account<'a>(accounts: &'a [ModelAccount], provider: &ProviderId, preferred: Option<usize>) -> Option<&'a ModelAccount> {
    accounts.iter().filter(|acc| &acc.provider == provider).min_by_key(|acc| Some(acc.id) != preferred)
}

fn mark(p: &ProviderId, size: f32, cx: &App) -> AnyElement { mlc_ui_kit::provider_mark::provider_mark(&p.mark_key(), &p.display_name(), px(size), cx) }

/// The provider's mark; with several accounts of it (mock only) a badge names the selected one.
pub(super) fn account_icon(provider: &ProviderId, selected: Option<&ModelAccount>, accounts: &[ModelAccount], mock: bool, cx: &App) -> Div {
    let c = &cx.theme().colors;
    let multi = mock && accounts.iter().filter(|acc| &acc.provider == provider).nth(1).is_some();
    row()
        .relative()
        .flex_none()
        .size(px(if multi { 28. } else { 22. }))
        .justify_center()
        .child(row().flex_none().when(multi, |i| i.mr(px(5.)).mb(px(4.))).child(provider_icon(provider, 20., cx)))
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
    /// The rows of the open picker, rebuilt only when the query, the group, the store's models, favorites
    /// and accounts or an opened section changed.
    pub(super) fn listing(&self, cx: &App) -> Option<Rc<Listing>> {
        let p = self.compose.picker.as_ref()?;
        let s = self.store.read(cx);
        let query = self.compose.search.read(cx).text().trim().to_owned();
        let key = ListKey { query, group: p.group.clone(), meta: s.meta_revision, sections: p.sections };
        let hit = p.cache.borrow().as_ref().filter(|(k, _)| *k == key).map(|(_, l)| l.clone());
        if hit.is_some() {
            return hit;
        }
        let listing = Rc::new(build_listing(&s.models, &accounts(s), &s.prefs.favorite_models, &key.group, &key.query, &p.expanded));
        *p.cache.borrow_mut() = Some((key, listing.clone()));
        Some(listing)
    }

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
        } else if let Some(acc) = account(&list, &a.spec.provider, s.prefs.agent_accounts.get(&a.id).copied()) {
            Group::Account(acc.id)
        } else if keyed_providers(s, &list).iter().any(|k| k.id == a.spec.provider) {
            Group::Provider(a.spec.provider.clone())
        } else {
            Group::All
        };
        // The vendor of the current model starts open: it is where the person looks first.
        let expanded: HashSet<String> = s
            .models
            .iter()
            .find(|m| m.provider == a.spec.provider && m.id == a.spec.model)
            .filter(|m| m.provider == ProviderId::OpenRouter)
            .map(|m| vendor_key(&vendor_slug(m)))
            .into_iter()
            .collect();
        self.compose.search.update(cx, |input, cx| input.clear(cx));
        self.compose.picker =
            Some(Picker { pos: pointer, scroll: ListScroll::new(), group, cursor: 0, permissions: false, expanded, sections: 0, cache: RefCell::new(None) });
        let cursor = self
            .listing(cx)
            .map(|l| l.position(&a.spec.provider, &a.spec.model).map_or_else(|| l.first(), |i| l.settle(i)))
            .unwrap_or(0);
        if let Some(p) = &mut self.compose.picker {
            p.cursor = cursor;
            p.scroll.scroll_to_item(cursor);
        }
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

    /// Open or close the vendor section `key`, whose header is entry `index`.
    fn toggle_section(&mut self, key: String, index: usize, w: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = &mut self.compose.picker {
            if !p.expanded.remove(&key) {
                p.expanded.insert(key);
            }
            p.sections = p.sections.wrapping_add(1);
            // The rows before a header don't change when its section opens or closes.
            p.cursor = index;
        }
        w.focus(&self.compose.search.focus_handle(cx), cx);
        cx.notify();
    }

    /// Switch the agent of this room to `m` (on the account the picker shows,
    /// else its current one). The effort goes along as far as the new model has it
    /// (`carried_effort`).
    pub(super) fn choose_model(&mut self, m: ModelInfo, cx: &mut Context<Self>) {
        let Some(agent) = self.delivery_agent(cx).cloned() else { return };
        let group = self.compose.picker.as_ref().map(|v| v.group.clone());
        let s = self.store.read(cx);
        let can = s.can(ManageAction::UpdateAgent);
        let list = accounts(s);
        let preferred = match group {
            Some(Group::Account(id)) => Some(id),
            _ => s.prefs.agent_accounts.get(&agent.id).copied(),
        };
        let acc = account(&list, &m.provider, preferred).map(|a| a.id);
        let same = m.provider == agent.spec.provider && m.id == agent.spec.model;
        let effort = if same { agent.spec.reasoning_effort.clone() } else { carried_effort(&m, agent.spec.reasoning_effort.as_deref()) };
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
        self.watch(task, account.map(|a| (id, a)), cx);
    }

    /// Fast mode of the agent: its whole tuning goes along with the new speed (the patch replaces it).
    fn set_speed(&mut self, agent: &AgentInfo, fast: bool, cx: &mut Context<Self>) {
        let mut tuning = agent.spec.tuning.clone();
        tuning.speed = fast.then_some(Speed::Fast);
        let id = agent.id;
        let task = self.store.update(cx, |s, cx| s.update_agent(id, AgentPatch { tuning: Some(tuning), ..Default::default() }, cx));
        self.watch(task, None, cx);
    }

    /// Wait for a change of the agent; show a refusal above the composer, assign `account` on success.
    fn watch(&mut self, task: gpui::Task<Result<AgentInfo, String>>, account: Option<(AgentId, Option<usize>)>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |this, cx| match res {
                Ok(_) => {
                    if let Some((id, acc)) = account {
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

    /// Enter in the search field: choose the highlighted model, or open / close the highlighted section.
    pub(super) fn submit_search(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(cursor) = self.compose.picker.as_ref().map(|p| p.cursor) else { return };
        let Some(listing) = self.listing(cx) else { return };
        let at = listing.settle(cursor);
        match listing.entries.get(at) {
            Some(Entry::Model(model)) => {
                self.choose_model(model.clone(), cx);
                self.close_picker(w, cx);
            }
            Some(Entry::Header { key, .. }) if !listing.searching => self.toggle_section(key.clone(), at, w, cx),
            _ => {}
        }
    }

    fn picker_keys(&mut self, ev: &KeyDownEvent, w: &mut Window, cx: &mut Context<Self>) {
        if self.compose.search.read(cx).buffer().marked_range().is_some() {
            return;
        }
        let key = ev.keystroke.key.as_str();
        let m = &ev.keystroke.modifiers;
        let search_focused = self.compose.search.read(cx).is_focused(w);
        let listing = self.listing(cx);
        let next = |from: usize, forward: bool| listing.as_ref().map_or(from, |l| l.step(from, forward));
        let (first, last) = listing.as_ref().map_or((0, 0), |l| (l.first(), l.last()));
        let secondary = is_secondary_only(m, cx);
        let Some(p) = &mut self.compose.picker else { return };
        match key {
            "escape" if p.permissions => p.permissions = false,
            "escape" => self.close_picker(w, cx),
            "m" if secondary && m.shift => self.close_picker(w, cx),
            "down" if !m.modified() => p.cursor = next(p.cursor, true),
            "up" if !m.modified() => p.cursor = next(p.cursor, false),
            "home" if !search_focused => p.cursor = first,
            "end" if !search_focused => p.cursor = last,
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
        let info = s.models.iter().find(|m| m.provider == a.spec.provider && m.id == a.spec.model);
        let name = info.map(|m| m.display_name.as_str()).unwrap_or(&a.spec.model);
        let account = account(&list, &a.spec.provider, s.prefs.agent_accounts.get(&a.id).copied());
        let effort = effort_text(info, a.spec.reasoning_effort.as_deref());
        let fast = fast_on(&a.spec.tuning, info);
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
                let shown = if compact && effort == "Extra high" { "XHigh".to_owned() } else { effort.clone() };
                d.child(div().flex_none().font_weight(FontWeight::MEDIUM).text_color(c.text_muted).child(shown))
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
        let list = accounts(s);
        let keyed = keyed_providers(s, &list);
        let current = account(&list, &a.spec.provider, s.prefs.agent_accounts.get(&a.id).copied());
        let viewport = w.viewport_size();
        let zoom = (t.metrics.text_base - px(14.)).max(px(0.));
        let width = (viewport.width - px(20.)).min(px(640.) + zoom * 24.);
        let height = (viewport.height - px(20.)).min(px(380.) + zoom * 12.);
        let narrow = width < px(580.);
        let query = self.compose.search.read(cx).text();
        let browsing = list.iter().find(|acc| p.group == Group::Account(acc.id));
        let browsing_provider = keyed.iter().find(|k| p.group == Group::Provider(k.id.clone()));
        let favorites_only = p.group == Group::Favorites && query.trim().is_empty();
        let mut rail = column().flex_none().w(px(46.)).border_r_1().border_color(c.border).py(px(6.)).items_center().gap(px(3.));
        let choose_group = |g: Group| {
            cx.listener(move |this, _: &ClickEvent, w, cx| {
                if let Some(p) = &mut this.compose.picker {
                    let already_open = if g == Group::Favorites { favorites_only } else { p.group == g };
                    p.group = if already_open { Group::All } else { g.clone() };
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
        for (i, k) in keyed.iter().enumerate() {
            let g = Group::Provider(k.id.clone());
            let tip = format!("{} · API key", k.name);
            rail_accounts = rail_accounts.child(
                control(("model-provider", i), tip.clone(), cx)
                    .w(px(36.))
                    .px_0()
                    .h(px(36.))
                    .aria_selected(p.group == g)
                    .when(p.group == g, |d| d.bg(c.accent_subtle))
                    .child(mark(&k.id, 20., cx))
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
        let listing = self.listing(cx)?;
        let rows = if listing.entries.is_empty() {
            column().flex_1().min_h_0().pt(px(6.)).child(div().p(px(9.)).text_color(c.text_faint).child(if favorites_only {
                "Select a provider or search all models."
            } else {
                "No matching models"
            }))
        } else {
            let list = uniform_list("model-rows", listing.entries.len(), cx.processor(move |this, range, _w, cx| this.model_rows(range, narrow, cx)))
                .track_scroll(&p.scroll.0)
                .h_full();
            column().flex_1().min_h_0().pt(px(6.)).child(list)
        };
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
                            .text_color(if browsing.is_some() || browsing_provider.is_some() { c.accent } else { c.text_muted })
                            .text_size(t.metrics.text_xs)
                            .child(match (browsing, browsing_provider) {
                                (Some(acc), _) => acc.label.clone(),
                                (_, Some(k)) => k.name.clone(),
                                _ if favorites_only => "Favorites".into(),
                                _ => "All models".into(),
                            }),
                    ),
            )
            .child(rows);
        let footer = row().flex_none().h(t.metrics.control_height() + px(10.)).px(px(10.)).border_t_1().border_color(c.border).bg(c.code_bg).child(space()).child(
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

    /// The rows `range` of the list. Called by the uniform list for the rows in view only.
    fn model_rows(&self, range: Range<usize>, narrow: bool, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let (Some(a), Some(p), Some(listing)) = (self.delivery_agent(cx).cloned(), self.compose.picker.as_ref(), self.listing(cx)) else {
            return Vec::new();
        };
        let t = cx.theme();
        let c = &t.colors;
        let s = self.store.read(cx);
        let can = s.can(ManageAction::UpdateAgent);
        let mock = s.source_name() == "mock";
        let list = accounts(s);
        let current = account(&list, &a.spec.provider, s.prefs.agent_accounts.get(&a.id).copied());
        let preferred = match p.group {
            Group::Account(id) => Some(id),
            _ => current.map(|acc| acc.id),
        };
        let browsing = list.iter().any(|acc| p.group == Group::Account(acc.id));
        let cursor = listing.settle(p.cursor);
        let height = px(ROW_H);
        let bg = c.hover;
        let mut out = Vec::new();
        for i in range {
            let Some(entry) = listing.entries.get(i) else { break };
            let frame = row().id(("model-row", i)).flex_none().h(height).gap(px(2.)).rounded(px(7.)).when(i == cursor, |d| d.bg(c.elevated)).hover(move |s| s.bg(bg));
            out.push(match entry {
                Entry::Header { key, slug, label, count, open } => {
                    let key = key.clone();
                    let state = if *open { "Expanded" } else { "Collapsed" };
                    let searching = listing.searching;
                    frame
                        .child(
                            control(("model-group", i), format!("{label} · {count} models · {state}"), cx)
                                .h(height - px(4.))
                                .px(px(5.))
                                .flex_1()
                                .min_w_0()
                                .justify_start()
                                .gap(px(7.))
                                .text_color(c.text)
                                .aria_expanded(*open)
                                .child(icon(if *open { ic::CARET_DOWN } else { ic::CARET_RIGHT }).text_size(px(13.)).text_color(c.text_faint))
                                .child(mlc_ui_kit::provider_mark::provider_mark(&vendor_mark_key(slug), label, px(18.), cx))
                                .child(div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(label.clone()))
                                .child(div().flex_none().text_size(t.metrics.text_xs).text_color(c.text_faint).child(format!("{count}")))
                                .child(space())
                                .child(div().flex_none().text_size(t.metrics.text_xs).text_color(c.text_faint).child("OpenRouter"))
                                .when(!searching, |d| d.on_click(cx.listener(move |this, _, w, cx| this.toggle_section(key.clone(), i, w, cx)))),
                        )
                        .into_any_element()
                }
                Entry::Model(m) => {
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
                    let star = if fav.is_some() { c.warning } else { c.text_faint };
                    let tone = |tone: Tone| -> Hsla {
                        match tone {
                            Tone::Muted => c.text_muted,
                            Tone::Warn => c.warning,
                            Tone::Accent => c.accent,
                        }
                    };
                    let chips = badges(m).into_iter().map(|(text, t)| div().flex_none().text_color(tone(t)).child(text));
                    frame
                        .pr(px(7.))
                        .child(
                            control(("choose-model", i), label.clone(), cx)
                                .h(height - px(4.))
                                .px(px(5.))
                                .tooltip(Tooltip::text(if can { model_tip(m) } else { "Changing the model isn't available yet".into() }))
                                .flex_1()
                                .min_w_0()
                                .justify_start()
                                .gap(px(8.))
                                .aria_selected(active)
                                .text_color(c.text)
                                .when(!can && !active, |d| d.opacity(0.6))
                                .child(if browsing || target.is_none() {
                                    row().flex_none().w(px(22.)).justify_center().child(mark(&m.provider, 20., cx))
                                } else {
                                    account_icon(&m.provider, target, &list, mock, cx)
                                })
                                .child(
                                    column()
                                        .flex_1()
                                        .min_w_0()
                                        .gap(px(1.))
                                        .child(div().min_w_0().truncate().font_weight(FontWeight::MEDIUM).child(m.display_name.clone()))
                                        .child(row().min_w_0().overflow_hidden().gap(px(7.)).text_size(t.metrics.text_xs).children(chips)),
                                )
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
                        })
                        .into_any_element()
                }
            });
        }
        out
    }

    fn reasoning(&self, a: &AgentInfo, p: &Picker, current: Option<&ModelAccount>, narrow: bool, cx: &Context<Self>) -> AnyElement {
        let c = &cx.theme().colors;
        let s = self.store.read(cx);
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
            .when_some(model.filter(|m| !p.permissions && m.context_window > 0), |r, m| {
                let context = fmt_context(m.context_window);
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
        } else {
            let faint = |text: &'static str| div().p(px(8.)).text_color(c.text_muted).child(text);
            let note = |text: String| div().px(px(8.)).pb(px(6.)).text_size(metrics.text_xs).text_color(c.text_faint).child(text);
            match model {
                None => body = body.child(faint("No options for this model.")),
                Some(m) => {
                    let id = a.id;
                    let (provider, model_id) = (a.spec.provider.clone(), a.spec.model.clone());
                    match effort_section(&reasoning_of(m), a.spec.reasoning_effort.as_deref()) {
                        EffortSection::None => body = body.child(faint("This model doesn't reason.")),
                        EffortSection::Always => body = body.child(faint("Always thinking.")),
                        // A switch-only model: Off and On are one row.
                        EffortSection::Thinking { on, stored } => {
                            body = body.child(
                                control("thinking", if on { "Thinking · On" } else { "Thinking · Off" }, cx)
                                    .role(Role::Switch)
                                    .aria_toggled(on.into())
                                    .aria_disabled(!can)
                                    .h(metrics.control_height())
                                    .gap(px(8.))
                                    .text_color(c.text)
                                    .child(icon(ic::BRAIN).text_size(px(15.)).text_color(c.text_muted))
                                    .child("Thinking")
                                    .child(space())
                                    .child(Switch::new("thinking-switch", on))
                                    .when(!can, |v| v.opacity(0.6).tooltip(Tooltip::text("Changing the reasoning effort isn't available yet")))
                                    .when(can, |v| {
                                        v.on_click(cx.listener(move |this, _, _, cx| {
                                            this.configure(id, provider.clone(), model_id.clone(), stored.clone(), None, cx)
                                        }))
                                    }),
                            );
                        }
                        EffortSection::Levels(rows) => {
                            for (i, r) in rows.into_iter().enumerate() {
                                let (provider, model_id, name) = (provider.clone(), model_id.clone(), r.label);
                                body = body.child(
                                    control(("effort", i), if r.selected { format!("{name} · Selected") } else { name.to_owned() }, cx)
                                        .text_color(c.text)
                                        .h(metrics.control_height() - px(1.))
                                        .aria_selected(r.selected)
                                        .aria_disabled(!can)
                                        .child(name)
                                        .child(space())
                                        .when(r.default && !r.selected && !narrow, |v| v.child(div().text_color(c.text_faint).text_size(metrics.text_xs).child("Default")))
                                        .when(r.selected, |v| v.bg(c.hover).font_weight(FontWeight::MEDIUM).child(icon(ic::CHECK).text_size(px(15.)).text_color(c.accent)))
                                        .when(!can, |v| v.opacity(0.6).tooltip(Tooltip::text("Changing the reasoning effort isn't available yet")))
                                        .when(can && !r.selected, |v| {
                                            v.on_click(cx.listener(move |this, _, _, cx| {
                                                this.configure(id, provider.clone(), model_id.clone(), r.stored.clone(), None, cx)
                                            }))
                                        }),
                                );
                            }
                        }
                    }
                    if let Some(fast) = &m.caps.fast {
                        let on = fast_on(&a.spec.tuning, Some(m));
                        let agent = a.clone();
                        body = body
                            .child(div().flex_none().h(px(1.)).mx(px(2.)).my(px(5.)).bg(c.border))
                            .child(
                                control("fast", if on { "Fast · On" } else { "Fast · Off" }, cx)
                                    .role(Role::Switch)
                                    .aria_toggled(on.into())
                                    .aria_disabled(!can)
                                    .h(metrics.control_height())
                                    .gap(px(8.))
                                    .text_color(c.text)
                                    .child(icon(ic::BOLT).text_size(px(15.)).text_color(if on { c.warning } else { c.text_muted }))
                                    .child("Fast")
                                    .child(space())
                                    .child(Switch::new("fast-switch", on))
                                    .when(!can, |v| v.opacity(0.6).tooltip(Tooltip::text("Changing the speed isn't available yet")))
                                    .when(can, |v| v.on_click(cx.listener(move |this, _, _, cx| this.set_speed(&agent, !on, cx)))),
                            )
                            .when_some(fast.note.clone().filter(|n| !n.trim().is_empty()), |b, n| b.child(note(n)));
                    }
                }
            }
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
            .child(row().flex_none().justify_center().child(provider_icon(&a.spec.provider, 18., cx)))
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
    use super::*;
    use gpui::{Anchor, Bounds, point, px, size};
    use mlc_protocol::reasoning::FastKind;
    use mlc_protocol::{FastCaps, ModelCaps};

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

    fn model(provider: ProviderId, id: &str, name: &str) -> ModelInfo {
        ModelInfo { provider, id: id.into(), display_name: name.into(), context_window: 100_000, supports_reasoning: false, caps: Default::default() }
    }

    fn gateway(id: &str, name: &str, vendor: Option<&str>) -> ModelInfo {
        let mut m = model(ProviderId::OpenRouter, id, name);
        m.caps.vendor = vendor.map(str::to_owned);
        m
    }

    fn ids(l: &Listing) -> Vec<String> {
        l.entries
            .iter()
            .map(|e| match e {
                Entry::Model(m) => m.id.clone(),
                Entry::Header { key, open, .. } => format!("[{key}{}]", if *open { "" } else { " closed" }),
            })
            .collect()
    }

    #[test]
    fn search_uses_name_id_vendor_and_provider_and_only_expands_favorites_for_nonempty_queries() {
        let models = [
            model(ProviderId::OpenAi, "gpt-6.3", "6.3 Astra"),
            model(ProviderId::ClaudeCode, "opus", "Claude Opus"),
            gateway("z-ai/glm-5.2", "GLM 5.2", Some("z-ai")),
            gateway("qwen/qwen3.5-9b", "Qwen3.5 9B", None),
        ];
        let favorites = ["opus".to_owned()];
        let plans = [ModelAccount { id: 7, provider: ProviderId::ClaudeCode, label: "Work".into() }];
        let none = HashSet::new();
        let results = |group: Group, query: &str| ids(&build_listing(&models, &plans, &favorites, &group, query, &none));
        assert_eq!(results(Group::All, "")[..2], ["opus", "gpt-6.3"], "favorites first, then the source order");
        assert_eq!(results(Group::Favorites, "  "), ["opus"]);
        assert_eq!(results(Group::Favorites, "Astra  GPT"), ["gpt-6.3"]);
        assert_eq!(results(Group::All, "gpt astra"), ["gpt-6.3"]);
        assert!(results(Group::All, "astra opus").is_empty());
        assert!(results(Group::Account(7), "gpt").is_empty());
        assert_eq!(results(Group::Account(7), "opus"), ["opus"]);
        // The vendor (caps or id prefix), its catalog name and the provider all match.
        assert_eq!(results(Group::All, "z-ai"), ["[vendor:z-ai]", "z-ai/glm-5.2"]);
        assert_eq!(results(Group::All, "z.ai glm"), ["[vendor:z-ai]", "z-ai/glm-5.2"]);
        assert_eq!(results(Group::All, "openrouter qwen"), ["[vendor:qwen]", "qwen/qwen3.5-9b"]);
        assert_eq!(results(Group::All, "claude code"), ["opus"], "the provider's name");
        assert_eq!(results(Group::Provider(ProviderId::OpenAi), ""), ["gpt-6.3"]);
    }

    #[test]
    fn gateway_models_group_by_vendor_collapsed_unless_opened_or_searched() {
        let models = [
            model(ProviderId::Xai, "grok-4", "Grok 4"),
            gateway("z-ai/glm-5.2", "GLM 5.2", None),
            gateway("anthropic/claude-sonnet-5", "Claude Sonnet 5", Some("anthropic")),
            gateway("z-ai/glm-5.2-air", "GLM 5.2 Air", None),
        ];
        let build = |query: &str, open: &[&str], favorites: &[String]| {
            build_listing(&models, &[], favorites, &Group::All, query, &open.iter().map(|k| k.to_string()).collect())
        };
        // Direct models stay flat; the gateway's vendors are sections in name order, closed by default.
        assert_eq!(ids(&build("", &[], &[])), ["grok-4", "[vendor:anthropic closed]", "[vendor:z-ai closed]"]);
        assert_eq!(ids(&build("", &["vendor:z-ai"], &[])), ["grok-4", "[vendor:anthropic closed]", "[vendor:z-ai]", "z-ai/glm-5.2", "z-ai/glm-5.2-air"]);
        let l = build("glm", &[], &[]);
        assert!(l.searching && ids(&l) == ["[vendor:z-ai]", "z-ai/glm-5.2", "z-ai/glm-5.2-air"], "a query opens every section with a match: {:?}", ids(&l));
        // A favorite leaves its section and goes first.
        let l = build("", &["vendor:z-ai"], &["z-ai/glm-5.2-air".to_owned()]);
        assert_eq!(ids(&l)[0], "z-ai/glm-5.2-air");
        assert_eq!(ids(&l).iter().filter(|i| i.ends_with("glm-5.2-air")).count(), 1);
        let Some(Entry::Header { label, count, .. }) = l.entries.iter().find(|e| matches!(e, Entry::Header { slug, .. } if slug == "z-ai")) else {
            panic!("no header")
        };
        assert_eq!((label.as_str(), *count), ("Z.AI", 1), "the catalog's name for the vendor");
    }

    /// A vendor section draws the mark of the catalog row behind the author prefix: xAI's X logo for `x-ai`, not a monogram.
    #[test]
    fn vendor_sections_use_the_catalog_rows_mark() {
        for (vendor, key) in [("x-ai", "xai"), ("qwen", "alibaba"), ("meta-llama", "meta"), ("mistralai", "mistral"), ("anthropic", "anthropic")] {
            assert_eq!(vendor_mark_key(vendor), key, "{vendor}");
        }
        assert_eq!(vendor_mark_key("z-ai"), "z-ai");
        assert_eq!(vendor_mark_key("no-such-vendor-zz"), "no-such-vendor-zz");
    }

    /// The cursor moves between stops; a closed section is a stop (Enter opens it) and a query turns
    /// headers into labels the cursor skips.
    #[test]
    fn the_cursor_stops_on_headers_unless_a_query_is_typed() {
        let models = [gateway("a/x", "X", None), gateway("b/y", "Y", None)];
        let closed = build_listing(&models, &[], &[], &Group::All, "", &HashSet::new());
        assert_eq!(ids(&closed), ["[vendor:a closed]", "[vendor:b closed]"]);
        assert_eq!((closed.first(), closed.last(), closed.step(0, true), closed.step(1, true), closed.step(0, false)), (0, 1, 1, 0, 1));
        let found = build_listing(&models, &[], &[], &Group::All, "x", &HashSet::new());
        assert_eq!(ids(&found), ["[vendor:a]", "a/x"]);
        assert_eq!((found.settle(0), found.first(), found.last(), found.step(1, true), found.settle(9)), (1, 1, 1, 1, 1));
        let empty = build_listing(&models, &[], &[], &Group::All, "nothing", &HashSet::new());
        assert_eq!((empty.settle(5), empty.step(0, true), empty.first(), empty.last()), (0, 0, 0, 0));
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

    fn reasoner(efforts: &[&str], can_disable: bool, default_effort: Option<&str>) -> ModelInfo {
        let mut m = model(ProviderId::OpenRouter, "v/m", "M");
        let levels: Vec<String> = efforts.iter().map(|e| e.to_string()).collect();
        m.caps.reasoning = ReasoningCaps::from_levels(true, !can_disable, None, &levels, default_effort, false);
        m
    }

    #[test]
    fn a_model_the_daemon_sent_without_caps_keeps_the_levels_it_had() {
        let mut old = model(ProviderId::ClaudeCode, "opus", "Opus");
        old.supports_reasoning = true;
        let caps = reasoning_of(&old);
        assert_eq!(caps.choices().iter().map(|c| c.value.as_str()).collect::<Vec<_>>(), ["low", "medium", "high", "xhigh", "max"]);
        old.provider = ProviderId::OpenAi;
        assert_eq!(reasoning_of(&old).efforts, ["low", "medium", "high"]);
        assert_eq!(carried_effort(&old, None).as_deref(), Some("medium"), "an agent without an effort gets medium on a model that says nothing");
        // A model with data and no reasoning: nothing to show, nothing to carry.
        let plain = model(ProviderId::OpenRouter, "v/plain", "Plain");
        assert!(!reasoning_of(&plain).supported && carried_effort(&plain, Some("high")).is_none());
    }

    #[test]
    fn the_effort_follows_the_agent_to_a_model_that_has_other_levels() {
        let three = reasoner(&["low", "high", "max"], true, Some("high"));
        let switch = reasoner(&[], true, None);
        let mandatory = reasoner(&["low", "medium"], false, Some("medium"));
        assert_eq!(carried_effort(&three, Some("xhigh")).as_deref(), Some("high"), "the nearest level, the cheaper on a tie");
        assert_eq!(carried_effort(&three, Some("none")).as_deref(), Some("none"));
        assert_eq!(carried_effort(&three, None), None, "the default stays the default");
        assert_eq!(carried_effort(&switch, Some("high")).as_deref(), Some("on"), "a level on a switch-only model is on");
        assert_eq!(carried_effort(&mandatory, Some("none")).as_deref(), Some("medium"), "cannot be switched off");
        // `on` on a model with levels is not a choice of that model: its default applies.
        assert_eq!(carried_effort(&mandatory, Some("on")).as_deref(), Some("medium"));
        assert_eq!(effort_text(Some(&three), Some("xhigh")), "High");
        assert_eq!(effort_text(Some(&three), Some("none")), "Thinking off");
        assert_eq!(effort_text(Some(&switch), Some("on")), "Thinking");
        assert_eq!(effort_text(Some(&three), None), "");
    }

    #[test]
    fn the_model_default_is_stored_as_none() {
        let five = reasoner(&["low", "medium", "high", "xhigh", "max"], true, Some("high"));
        let caps = five.caps.reasoning;
        assert_eq!(stored_choice(&caps, "high"), None);
        assert_eq!(stored_choice(&caps, "low").as_deref(), Some("low"));
        assert_eq!(stored_choice(&caps, "none").as_deref(), Some("none"));
    }

    #[test]
    fn badges_say_what_a_model_can_do() {
        let mut m = reasoner(&["low", "medium", "high"], true, None);
        m.context_window = 1_048_576;
        m.caps.tools = Some(true);
        m.caps.vision = true;
        m.caps.intelligence = Some(54.6);
        m.caps.price = Some(ModelPrice { input: Some(3.0), output: Some(15.0), cache_read: None });
        let texts = |m: &ModelInfo| badges(m).into_iter().map(|(t, _)| t).collect::<Vec<_>>();
        assert_eq!(texts(&m), ["1M", "$3 / $15 per M", "Tools", "Vision", "3 levels", "IQ 55"]);
        m.caps.tools = Some(false);
        m.caps.price = Some(ModelPrice { input: Some(0.0), output: Some(0.0), cache_read: None });
        m.caps.reasoning = ReasoningCaps::from_levels(true, false, None, &[], None, false);
        assert_eq!(badges(&m)[0], ("Cannot run agents".to_owned(), Tone::Warn));
        assert_eq!(texts(&m), ["Cannot run agents", "1M", "Free", "Vision", "Thinking", "IQ 55"]);
        // Odd numbers from a daemon never panic or print nonsense.
        m.caps.price = Some(ModelPrice { input: Some(f64::NAN), output: Some(-1.0), cache_read: None });
        m.caps.intelligence = Some(f32::INFINITY);
        assert!(!texts(&m).iter().any(|t| t.contains("NaN") || t.contains("inf")));
        assert_eq!((usd(0.075), usd(0.15), usd(12.5), usd(3.0), usd(f64::NAN)), ("$0.075".into(), "$0.15".into(), "$12".into(), "$3".into(), "?".into()));
        assert_eq!(
            (fmt_context(202_752), fmt_context(131_072), fmt_context(2_000_000), fmt_context(900), fmt_context(u32::MAX)),
            ("203k".into(), "131k".into(), "2M".into(), "900".into(), "4294.9M".into())
        );
    }

    #[test]
    fn fast_shows_only_for_a_model_that_has_a_faster_tier() {
        let mut m = model(ProviderId::OpenRouter, "v/m", "M");
        let mut tuning = AgentTuning { speed: Some(Speed::Fast), ..Default::default() };
        assert!(!fast_on(&tuning, Some(&m)), "no faster tier: the request is ignored, the trigger doesn't claim it");
        m.caps = ModelCaps { fast: Some(FastCaps { kind: FastKind::Throughput, note: None }), ..Default::default() };
        assert!(fast_on(&tuning, Some(&m)));
        tuning.speed = None;
        assert!(!fast_on(&tuning, Some(&m)));
    }

    fn rows(s: &EffortSection) -> Vec<(&'static str, bool, bool)> {
        match s {
            EffortSection::Levels(r) => r.iter().map(|r| (r.label, r.selected, r.default)).collect(),
            other => panic!("not a list: {other:?}"),
        }
    }

    /// The effort section is `ReasoningCaps::choices()` with what is in force marked, whatever the model.
    #[test]
    fn the_effort_section_follows_the_models_levels() {
        // Five levels, can be switched off, default high.
        let five = reasoner(&["low", "medium", "high", "xhigh", "max"], true, Some("high")).caps.reasoning;
        assert_eq!(
            rows(&effort_section(&five, Some("medium"))),
            [("Off", false, false), ("Low", false, false), ("Medium", true, false), ("High", false, true), ("Extra high", false, false), ("Max", false, false)]
        );
        assert!(rows(&effort_section(&five, None))[3].1, "no request: the model's default is the one in force");
        assert!(rows(&effort_section(&five, Some("none")))[0].1);
        // Three levels, mandatory: no Off; a level it lacks shows the nearest.
        let three = reasoner(&["low", "high", "max"], false, Some("high")).caps.reasoning;
        assert_eq!(rows(&effort_section(&three, Some("xhigh"))), [("Low", false, false), ("High", true, true), ("Max", false, false)]);
        assert!(!rows(&effort_section(&three, Some("none"))).iter().any(|r| r.0 == "Off"), "a model that cannot be switched off shows no Off");
        // Switch-only: a Thinking switch whose click stores the opposite; this model thinks only when
        // asked to, so "off" is its default and is stored as nothing.
        let switch = reasoner(&[], true, None).caps.reasoning;
        assert_eq!(effort_section(&switch, Some("on")), EffortSection::Thinking { on: true, stored: None });
        assert_eq!(effort_section(&switch, Some("none")), EffortSection::Thinking { on: false, stored: Some("on".into()) });
        assert_eq!(effort_section(&switch, None), EffortSection::Thinking { on: false, stored: Some("on".into()) });
        // Switch-only and mandatory: nothing to choose.
        assert_eq!(effort_section(&reasoner(&[], false, None).caps.reasoning, None), EffortSection::Always);
        // Cannot reason: no section.
        assert_eq!(effort_section(&ReasoningCaps::none(), Some("high")), EffortSection::None);
    }
}
