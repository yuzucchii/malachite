//! Searchable model picker: provider accounts and keyed providers, favorites,
//! models (vendor groups for OpenRouter's long list), the reasoning effort,
//! thinking and fast mode of the model, and the permissions of the agent a
//! message from this room goes to. Changes go through the store
//! (`configure_agent`, `update_agent`, `set_permission_mode`, the UI preferences).
//!
//! What a model offers comes from its data (`ModelInfo::caps`, docs/specs/providers.md
//! §4, §5, §12): the effort rows are `ReasoningCaps::choices()`, the Thinking
//! switch exists where a model can be switched off and has no levels, the Fast
//! switch where `caps.fast` is set. Nothing here lists levels per provider. Where an agent can go to Pragma, the rows are
//! the stops of the composer's slider (`composer/effort.rs`), and choosing one is the same act.
//!
//! What a model can do (docs/specs/capabilities.md §1, §7): each row shows compact capability badges from
//! `AppStore::resolve_local` (cached, and only for the rows in view): what the model does itself in full colour, what
//! Malachite provides dimmer. A row shows as many as fit beside its words (at most four in the narrow layout), the
//! native ones first, and counts the rest ("+3"); its tooltip lists every capability. Filter chips under the search field (Vision, Files, …, Free) keep the models that do all of them
//! natively; like a query they look through every model and open every section. Search terms also match what a model
//! does ("vision", "pdf", "web", "free").
use super::*;
use gpui::{AnyView, ClickEvent, Hsla, MouseButton, ScrollStrategy, UniformListScrollHandle, relative, uniform_list};
use mlc_protocol::capability::{Capability, ResolvedCapabilities};
use mlc_protocol::pragma::{PRAGMA, is_pragma};
use mlc_protocol::providers as providers_catalog;
use mlc_protocol::reasoning::{ReasoningCaps, effort_label};
use mlc_protocol::{ModelInfo, ModelPrice, PermissionMode, ProviderState};
use mlc_ui_kit::{CapBadge, Chip, Switch, UniformListScrollExt, cap_glyph};
use mlc_ui_state::{CapChip, CapFilter, CapState, ManageAction, ModelAccount, StoreState, capability_words, is_unsupported, matches_capability_word, picker_chips, summary};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

/// Height of every row of the list (a uniform list lays out only the visible ones).
const ROW_H: f32 = 42.;

/// Capability badges a row shows in the narrow layout; the rest are counted ("+2").
const NARROW_CAPS: usize = 4;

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
    /// The capability filters that are on, in `CapFilter::ALL` order.
    filters: Vec<CapFilter>,
    /// `StoreState::meta_revision`: models, favorites, accounts.
    meta: u64,
    /// `AppStore::capability_revision`: what Malachite provides (filters and capability words look at it).
    caps: u64,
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
    /// Capability filters that are on, in `CapFilter::ALL` order (all must match). Each opening starts without.
    filters: Vec<CapFilter>,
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
    /// A query is typed or a filter is on: every section is open and the headers are labels, not stops.
    pub(super) searching: bool,
    /// Models listed (those of closed sections too).
    pub(super) models: usize,
    /// Per `CapFilter::ALL`: how many models would be listed with that filter on too (with the query and the filters
    /// on now; a filter that is on counts what is listed).
    pub(super) filter_counts: [usize; CapFilter::ALL.len()],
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

/// The search word for models that cost nothing.
const FREE_WORD: &str = "free";

/// A search term that names something a model can do ("vision", "pdf", "web", "free"): it also matches the models that
/// do it themselves. Terms shorter than three letters never do (they would match every model).
fn names_a_capability(term: &str) -> bool {
    term.chars().count() >= 3
        && (FREE_WORD.starts_with(term) || Capability::ALL.into_iter().any(|c| capability_words(c).iter().any(|w| w.starts_with(term))))
}

/// One lowercase search term against a model: its names (`hay`), else (for a capability word) what it does natively,
/// else "free" for a model that costs nothing.
fn term_matches(term: &str, by_capability: bool, hay: &str, m: &ModelInfo, caps: &ResolvedCapabilities) -> bool {
    hay.contains(term) || (by_capability && (matches_capability_word(caps, term) || (FREE_WORD.starts_with(term) && CapFilter::Free.matches(m, caps))))
}

/// Build the list from the store's models (in their own order). One pass over the models per query: `resolve` says
/// what each model can do (`AppStore::resolve_local`, cached) for the filters, the capability words and the counts.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_listing(
    models: &[ModelInfo],
    accounts: &[ModelAccount],
    favorites: &[String],
    group: &Group,
    query: &str,
    filters: &[CapFilter],
    expanded: &HashSet<String>,
    resolve: &dyn Fn(&ModelInfo) -> ResolvedCapabilities,
) -> Listing {
    let q = query.trim().to_lowercase();
    let terms: Vec<&str> = q.split_whitespace().collect();
    let by_capability: Vec<bool> = terms.iter().map(|t| names_a_capability(t)).collect();
    // A query or a filter looks through every model: past the favorites, into every section.
    let searching = !terms.is_empty() || !filters.is_empty();
    let mut provider_names: Vec<(&ProviderId, String)> = Vec::new();
    let mut vendor_names: HashMap<String, String> = HashMap::new();
    let mut favs: Vec<(usize, &ModelInfo)> = Vec::new();
    let mut rest: Vec<&ModelInfo> = Vec::new();
    let mut filter_counts = [0; CapFilter::ALL.len()];
    for m in models {
        // Favorites count every model: turning a filter on looks past them.
        let visible = match group {
            Group::Favorites | Group::All => true,
            Group::Account(id) => accounts.iter().any(|a| a.id == *id && a.provider == m.provider),
            Group::Provider(p) => m.provider == *p,
        };
        if !visible {
            continue;
        }
        let caps = resolve(m);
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
            if !terms.iter().zip(&by_capability).all(|(t, by)| term_matches(t, *by, &hay, m, &caps)) {
                continue;
            }
        }
        if !CapFilter::matches_all(filters, m, &caps) {
            continue;
        }
        for (n, f) in filter_counts.iter_mut().zip(CapFilter::ALL) {
            if f.matches(m, &caps) {
                *n += 1;
            }
        }
        if *group == Group::Favorites && !searching && !favorites.contains(&m.id) {
            continue;
        }
        match favorites.iter().position(|id| id == &m.id) {
            Some(n) => favs.push((n, m)),
            None => rest.push(m),
        }
    }
    favs.sort_by_key(|(n, _)| *n);
    let listed = favs.len() + rest.len();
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
    Listing { entries, searching, models: listed, filter_counts }
}

/// "1 model", "12 models".
fn plural(n: usize, word: &str) -> String { if n == 1 { format!("1 {word}") } else { format!("{n} {word}s") } }

/// "Vision", "Vision and Tools", "Vision, Tools and Free".
fn and_list(words: &[&str]) -> String {
    match words {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

/// What an empty list says when filters are on.
fn no_match_text(query: &str, filters: &[CapFilter]) -> String {
    let names: Vec<&str> = filters.iter().map(|f| f.label()).collect();
    let query = query.trim();
    if query.is_empty() {
        format!("No models match {}.", and_list(&names))
    } else {
        format!("No models match “{query}” with {}.", and_list(&names))
    }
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
    // Pragma is the agent's level, not the model's: it stays, unless the new model cannot run a swarm.
    if is_pragma(current) {
        return m.caps.can_drive_agent().then(|| PRAGMA.to_owned());
    }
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
    if is_pragma(effort) {
        return effort_label(PRAGMA).to_owned();
    }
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

/// "$3 / $15 per M" for a million tokens in and out; `short`: "$3/$15" (the narrow picker's rows).
fn fmt_price(p: &ModelPrice, short: bool) -> Option<(String, Tone)> {
    if p.is_free() {
        return Some(("Free".into(), Tone::Accent));
    }
    let (input, output) = (usd(p.input?), usd(p.output?));
    Some((if short { format!("{input}/{output}") } else { format!("{input} / {output} per M") }, Tone::Muted))
}

/// The words on the line under a model's name: context, price and IQ (what it can do are badges, [`row_caps`]).
/// `narrow`: the short price, leaving room for the badges.
pub(super) fn badges(m: &ModelInfo, narrow: bool) -> Vec<(String, Tone)> {
    let mut out = Vec::new();
    if m.caps.tools == Some(false) {
        out.push(("Cannot run agents".to_owned(), Tone::Warn));
    }
    if m.context_window > 0 {
        out.push((fmt_context(m.context_window), Tone::Muted));
    }
    out.extend(m.caps.price.as_ref().and_then(|p| fmt_price(p, narrow)));
    if let Some(i) = m.caps.intelligence.filter(|i| i.is_finite()) {
        out.push((format!("IQ {i:.0}"), Tone::Muted));
    }
    out
}

/// The capability badges of a row with room for `room` of them, and how many more there are: what the model does
/// itself and what Malachite provides (reads, makes, web, does). When some do not fit, the native ones go first.
pub(super) fn row_caps(mut chips: Vec<CapChip>, room: usize) -> (Vec<CapChip>, usize) {
    if chips.len() <= room {
        return (chips, 0);
    }
    chips.sort_by_key(|c| c.state != CapState::Native);
    let more = chips.len() - room;
    chips.truncate(room);
    (chips, more)
}

/// How many of a row's `total` badges it has room for: at most `cap`, and no more than fit in `room` (the second
/// line's width left after the words), beside the "+n" (`more_w` wide) that counts the rest. Each badge is `side`
/// wide with `gap` before the next. `None`: the list has no width yet (its first row is measured), so only `cap`.
pub(super) fn badges_shown(total: usize, cap: usize, room: Option<Pixels>, side: Pixels, gap: Pixels, more_w: Pixels) -> usize {
    let Some(room) = room else { return total.min(cap) };
    if total <= cap && (side + gap) * total as f32 <= room + gap {
        return total;
    }
    let fit = ((room - more_w) / (side + gap)).floor().max(0.) as usize;
    fit.min(cap).min(total)
}

/// The kit's look for a state of the store's view-model (the same three).
fn badge_state(s: CapState) -> mlc_ui_kit::CapState {
    match s {
        CapState::Native => mlc_ui_kit::CapState::Native,
        CapState::Provided => mlc_ui_kit::CapState::Provided,
        CapState::Unavailable => mlc_ui_kit::CapState::Unavailable,
    }
}

/// One compact badge of row `row`, `side` pixels square; what Malachite provides is dimmer than what the model does
/// itself. Selector `model-cap-<row>-<slug>-<native|provided>` (tests).
fn cap_icon(row: usize, chip: CapChip, side: Pixels) -> Div {
    let (slug, state) = (chip.slug, chip.state);
    let mut badge = CapBadge::new(slug, badge_state(state)).label(chip.label).compact(true).size(side);
    if let Some(tool) = chip.tool {
        badge = badge.tool(tool);
    }
    if let Some(note) = chip.note {
        badge = badge.note(note);
    }
    div()
        .flex_none()
        .flex()
        .debug_selector(move || format!("model-cap-{row}-{slug}-{}", state.slug()))
        .when(state == CapState::Provided, |d| d.opacity(0.7))
        .child(badge)
}

/// What a row's tooltip says: the model, its numbers, then every capability by who does it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct ModelTip {
    pub(super) title: String,
    /// "1M context · $3 / $15 per M · IQ 55 · 3 reasoning levels".
    pub(super) facts: Option<String>,
    /// "Native: images, tools", "Malachite: web search (Brave Search)", "Unavailable: audio".
    pub(super) caps: Vec<String>,
    /// Muted lines at the end (an estimate, a model that cannot be changed).
    pub(super) notes: Vec<String>,
}

pub(super) fn model_tip(m: &ModelInfo, r: &ResolvedCapabilities) -> ModelTip {
    let mut facts = Vec::new();
    if m.caps.tools == Some(false) {
        facts.push("Cannot run agents".to_owned());
    }
    if m.context_window > 0 {
        facts.push(format!("{} context", fmt_context(m.context_window)));
    }
    facts.extend(m.caps.price.as_ref().and_then(|p| fmt_price(p, false)).map(|(t, _)| t));
    if let Some(i) = m.caps.intelligence.filter(|i| i.is_finite()) {
        facts.push(format!("IQ {i:.0}"));
    }
    let reasoning = reasoning_of(m);
    match reasoning.efforts.len() {
        _ if !reasoning.supported => {}
        0 => {}
        n => facts.push(plural(n, "reasoning level")),
    }
    ModelTip {
        title: format!("{} · {}", m.display_name, m.id),
        facts: (!facts.is_empty()).then(|| facts.join(" · ")),
        caps: summary(r).split(" · ").map(str::to_owned).collect(),
        notes: Vec::new(),
    }
}

impl ModelTip {
    fn build(self) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
        move |_, cx| {
            let tip = self.clone();
            cx.new(|_| tip).into()
        }
    }
}

impl Render for ModelTip {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // A delayed hover tip must not cover menu actions (as in the kit's `Tooltip`).
        if window.context_stack().iter().any(|key| key.contains("ContextMenu")) {
            return div();
        }
        let t = cx.theme();
        let c = &t.colors;
        let line = |text: &str| -> Div {
            match text.split_once(": ") {
                Some((state, list)) => row()
                    .items_start()
                    .gap(px(4.))
                    .child(div().flex_none().font_weight(FontWeight::MEDIUM).text_color(c.text).child(format!("{state}:")))
                    .child(div().min_w_0().text_color(c.text_muted).child(list.to_owned())),
                None => div().text_color(c.text_muted).child(text.to_owned()),
            }
        };
        div().pl(px(8.)).pt(px(6.)).child(
            column()
                .debug_selector(|| "model-tip".into())
                .max_w(px(420.))
                .gap(px(2.))
                .px(px(10.))
                .py(px(6.))
                .rounded(t.metrics.radius_sm + px(2.))
                .bg(c.elevated)
                .border_1()
                .border_color(c.border_strong)
                .shadow_md()
                .text_size(t.metrics.text_sm)
                .text_color(c.text)
                .font(t.ui_font())
                .child(div().font_weight(FontWeight::MEDIUM).child(self.title.clone()))
                .when_some(self.facts.clone(), |d, f| d.child(div().text_size(t.metrics.text_xs).text_color(c.text_muted).child(f)))
                .child(column().pt(px(3.)).gap(px(1.)).text_size(t.metrics.text_xs).children(self.caps.iter().map(|l| line(l))))
                .children(self.notes.iter().map(|n| div().pt(px(3.)).text_size(t.metrics.text_xs).text_color(c.text_faint).child(n.clone()))),
        )
    }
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

/// The width of [`account_icon`], and with the badge of an account.
const MARK: f32 = 22.;
const ACCOUNT_MARK: f32 = 28.;

/// The provider's mark; with several accounts of it (mock only) a badge names the selected one.
pub(super) fn account_icon(provider: &ProviderId, selected: Option<&ModelAccount>, accounts: &[ModelAccount], mock: bool, cx: &App) -> Div {
    let c = &cx.theme().colors;
    let multi = multi_account(provider, accounts, mock);
    row()
        .relative()
        .flex_none()
        .size(px(if multi { ACCOUNT_MARK } else { MARK }))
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

/// Several accounts of `provider` (mock only): its mark is wider and carries a badge.
fn multi_account(provider: &ProviderId, accounts: &[ModelAccount], mock: bool) -> bool {
    mock && accounts.iter().filter(|acc| &acc.provider == provider).nth(1).is_some()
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
    /// The rows of the open picker, rebuilt only when the query, the group, the filters, the store's models,
    /// favorites and accounts, what Malachite provides or an opened section changed.
    pub(super) fn listing(&self, cx: &App) -> Option<Rc<Listing>> {
        let p = self.compose.picker.as_ref()?;
        let s = self.store.read(cx);
        let query = self.compose.search.read(cx).text().trim().to_owned();
        let key = ListKey {
            query,
            group: p.group.clone(),
            filters: p.filters.clone(),
            meta: s.meta_revision,
            caps: s.capability_revision(),
            sections: p.sections,
        };
        let hit = p.cache.borrow().as_ref().filter(|(k, _)| *k == key).map(|(_, l)| l.clone());
        if hit.is_some() {
            return hit;
        }
        let resolve = |m: &ModelInfo| s.resolve_local(m);
        let listing =
            Rc::new(build_listing(&s.models, &accounts(s), &s.prefs.favorite_models, &key.group, &key.query, &key.filters, &p.expanded, &resolve));
        *p.cache.borrow_mut() = Some((key, listing.clone()));
        Some(listing)
    }

    /// Turn capability filter `f` on or off. The list starts over at the top; a click (not the keyboard) gives the
    /// search field its focus back.
    fn toggle_filter(&mut self, f: CapFilter, keyboard: bool, w: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = &mut self.compose.picker else { return };
        match p.filters.iter().position(|x| *x == f) {
            Some(i) => {
                p.filters.remove(i);
            }
            None => {
                p.filters.push(f);
                p.filters.sort();
            }
        }
        p.cursor = 0;
        p.scroll.scroll_to_item(0);
        if !keyboard {
            w.focus(&self.compose.search.focus_handle(cx), cx);
        }
        cx.notify();
    }

    /// Turn every capability filter off.
    fn clear_filters(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = &mut self.compose.picker else { return };
        p.filters.clear();
        p.cursor = 0;
        p.scroll.scroll_to_item(0);
        w.focus(&self.compose.search.focus_handle(cx), cx);
        cx.notify();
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
        self.compose.effort.close();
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
        self.compose.picker = Some(Picker {
            pos: pointer,
            scroll: ListScroll::new(),
            group,
            cursor: 0,
            permissions: false,
            expanded,
            sections: 0,
            filters: Vec::new(),
            cache: RefCell::new(None),
        });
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
        let effort = if same { agent.spec.reasoning_effort.clone() } else { carried_effort(&m, self.effort_of(&agent)) };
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

    /// The trigger in the card: provider mark, model, effort (`with_effort`: nothing beside it says it) and account; the
    /// least width that shows them, with the start of the model's name (narrower, its end is cut off: it never covers what
    /// is beside it); and what the rest of the name wants, up to a middling one.
    pub(super) fn model_trigger(&self, a: &AgentInfo, with_effort: bool, show_tips: bool, w: &Window, cx: &Context<Self>) -> (Stateful<Div>, Pixels, Pixels) {
        let t = cx.theme();
        let c = &t.colors;
        let s = self.store.read(cx);
        let mock = s.source_name() == "mock";
        let compact = self.compact_header;
        let list = accounts(s);
        let info = s.models.iter().find(|m| m.provider == a.spec.provider && m.id == a.spec.model);
        let name = info.map(|m| m.display_name.as_str()).unwrap_or(&a.spec.model);
        let account = account(&list, &a.spec.provider, s.prefs.agent_accounts.get(&a.id).copied());
        let effort = effort_text(info, self.effort_of(a));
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
        let effort = (with_effort && !effort.is_empty()).then(|| if compact && effort == "Extra high" { "XHigh".to_owned() } else { effort });
        let icon_of_account = account_icon(&a.spec.provider, account, &list, mock, cx);
        let account = account.filter(|_| !compact);
        let (side, gap) = (px(if compact { 3. } else { 7. }), px(5.));
        let text_size = if compact { t.metrics.text_sm } else { t.metrics.text_base };
        // The name and the account give way first, then the effort; the first letters of the name stay.
        let letters = (text_size * 2.).min(text_width(name, text_size, FontWeight::SEMIBOLD, w));
        let least = [
            Some(px(2.) + side * 2. + px(if multi_account(&a.spec.provider, &list, mock) { ACCOUNT_MARK } else { MARK })),
            Some(gap + letters),
            effort.as_ref().map(|effort| gap + text_width(effort, text_size, FontWeight::MEDIUM, w)),
            fast.then(|| gap + px(14.)),
            // The rule before the account, and the first letter of its name.
            account.map(|_| gap + px(7.) + gap + t.metrics.text_sm),
        ];
        let least = least.into_iter().flatten().fold(px(0.), |sum, part| sum + part);
        let more = (text_width(name, text_size, FontWeight::SEMIBOLD, w) - text_size * 2.).clamp(px(0.), px(110.));
        let button = control("model-picker", format!("Choose model and reasoning · {detail}"), cx)
            .min_w_0()
            .flex_shrink_1()
            .h(px(34.))
            .px(side)
            .gap(gap)
            .text_size(text_size)
            .when(show_tips, |d| {
                // The agent's branch is shown here and in the tab strip's room info.
                let tip = if a.branch.is_empty() { detail } else { format!("{} on branch {} · {detail}", a.spec.name, a.branch) };
                d.tooltip(Tooltip::with_meta(tip, keys::label(PICKER_KEYS)))
            })
            .aria_expanded(open)
            .when(open, |d| d.bg(c.selected))
            .child(icon_of_account.debug_selector(|| "model-icon".into()))
            .child(
                div()
                    .debug_selector(|| "model-name".into())
                    .flex_shrink(budget::GIVES_WAY)
                    .min_w(letters)
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c.text)
                    .child(name.to_owned()),
            )
            .when_some(effort, |d, effort| {
                d.child(div().debug_selector(|| "model-effort".into()).min_w_0().truncate().font_weight(FontWeight::MEDIUM).text_color(c.text_muted).child(effort))
            })
            .when(fast, |d| d.child(icon(ic::BOLT).text_color(c.warning).text_size(px(14.))))
            .when_some(account, |d, account| {
                d.child(div().flex_none().w(px(1.)).h(px(13.)).mx(px(3.)).bg(c.border_strong))
                    .child(div().debug_selector(|| "model-account".into()).flex_shrink(budget::GIVES_WAY).min_w_0().max_w(px(96.)).truncate().text_size(t.metrics.text_sm).text_color(c.text_muted).child(account.label.clone()))
            })
            .on_click(cx.listener(|this, ev: &ClickEvent, w, cx| {
                let pointer = match ev {
                    ClickEvent::Keyboard(_) => None,
                    _ => Some(ev.position()),
                };
                this.toggle_picker(pointer, w, cx)
            }));
        (button, least, more)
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
        // A query or a filter looks past the favorites.
        let favorites_only = p.group == Group::Favorites && query.trim().is_empty() && p.filters.is_empty();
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
        let mut rail_accounts = column().flex_1().min_h_0().scroll_y("picker-accounts").gap(px(3.));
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
            let message = if favorites_only {
                "Select a provider or search all models.".to_owned()
            } else if !p.filters.is_empty() {
                no_match_text(query, &p.filters)
            } else {
                "No matching models".to_owned()
            };
            column().flex_1().min_h_0().pt(px(6.)).child(div().p(px(9.)).text_color(c.text_faint).child(message)).when(!p.filters.is_empty(), |d| {
                d.child(
                    row().px(px(9.)).child(
                        div().flex_none().debug_selector(|| "no-match-clear".into()).child(
                            Button::subtle("no-match-clear", "Clear filters")
                                .size(ButtonSize::Sm)
                                .icon(ic::CLOSE)
                                .on_click(cx.listener(|this, _, w, cx| this.clear_filters(w, cx))),
                        ),
                    ),
                )
            })
        } else {
            let list = uniform_list("model-rows", listing.entries.len(), cx.processor(move |this, range, w, cx| this.model_rows(range, narrow, w, cx)))
                .guard_scroll(&p.scroll.0)
                .h_full();
            column().flex_1().min_h_0().pt(px(4.)).child(list)
        };
        let scope = match (browsing, browsing_provider) {
            (Some(acc), _) => acc.label.clone(),
            (_, Some(k)) => k.name.clone(),
            _ if favorites_only => "Favorites".into(),
            _ => "All models".into(),
        };
        // With filters on, the label counts what they leave.
        let (scope, scope_tip) = if p.filters.is_empty() {
            (scope, None)
        } else {
            let names: Vec<&str> = p.filters.iter().map(|f| f.label()).collect();
            let tip = format!("{} {} {}", plural(listing.models, "model"), if listing.models == 1 { "matches" } else { "match" }, and_list(&names));
            (format!("{scope} · {}", plural(listing.models, "model")), Some(tip))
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
                            .id("picker-scope")
                            .debug_selector(|| "picker-scope".into())
                            .max_w(relative(0.4))
                            .truncate()
                            .text_color(if browsing.is_some() || browsing_provider.is_some() || !p.filters.is_empty() { c.accent } else { c.text_muted })
                            .text_size(t.metrics.text_xs)
                            .when_some(scope_tip, |d, tip| d.tooltip(Tooltip::text(tip)))
                            .child(scope),
                    ),
            )
            .child(self.filter_strip(p, &listing, cx))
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
            .debug_selector(|| "model-panel".into())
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
            // Also on the trigger: it is behind the picker's dim, like the rest of the window.
            .on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, w, cx| this.close_picker(w, cx)))
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .child(div().flex().flex_1().min_h_0().child(rail).child(center).child(self.reasoning(a, p, current, narrow, cx)))
            .child(footer);
        let (origin, corner) = picker_origin(self.compose.anchor.get(), p.pos, self.compose.popover.origin.get(), w.viewport_size());
        Some(popover(origin, corner, None, panel, w))
    }

    /// The filter chips under the search field: one per `CapFilter`, the glyph alone until it is on (the row badges
    /// use the same glyphs; the tooltip names it and counts what it would leave), then "Clear" while any is on. A
    /// filter that would leave nothing is dimmed. Wraps to a second line rather than hiding a chip.
    fn filter_strip(&self, p: &Picker, listing: &Listing, cx: &Context<Self>) -> Stateful<Div> {
        let t = cx.theme();
        let c = &t.colors;
        let chip_h = t.metrics.text_xs + px(10.);
        let (ring, focus) = (c.border_strong, c.accent);
        let chips = CapFilter::ALL.into_iter().zip(listing.filter_counts).map(|(f, count)| {
            let on = p.filters.contains(&f);
            let chip = match f.capability().map(|cap| cap_glyph(cap.slug())) {
                Some(glyph) if on => Chip::new(f.label()).icon(glyph),
                Some(glyph) => Chip::new(glyph),
                None => Chip::new(f.label()),
            };
            let models = plural(count, "model");
            let id = format!("cap-filter-{}", f.slug());
            let selector = id.clone();
            div()
                .debug_selector(move || selector)
                .id(SharedString::from(id))
                .flex_none()
                .role(Role::Button)
                .aria_label(f.label())
                .aria_toggled(on.into())
                .aria_description(format!("{} · {models}", f.hint()))
                .focusable()
                .tab_stop(true)
                .cursor_pointer()
                .rounded(t.metrics.radius_sm + px(1.))
                .border_1()
                .border_color(transparent_black())
                .hover(move |s| s.border_color(ring))
                .focus_visible(move |s| s.border_color(focus))
                .when(count == 0 && !on, |d| d.opacity(0.5))
                .tooltip(Tooltip::with_meta(f.hint(), if on { format!("On · {models}") } else { models }))
                .child(chip.selected(on))
                .on_click(cx.listener(move |this, ev: &ClickEvent, w, cx| this.toggle_filter(f, matches!(ev, ClickEvent::Keyboard(_)), w, cx)))
        });
        row()
            .id("cap-filters")
            .flex_none()
            .flex_wrap()
            .gap(px(3.))
            .px(px(2.))
            .pt(px(6.))
            .role(Role::Group)
            .aria_label("Filter models by what they can do")
            .children(chips)
            .when(!p.filters.is_empty(), |d| {
                d.child(
                    control("clear-filters", "Clear filters", cx)
                        .h(chip_h + px(2.))
                        .px(px(6.))
                        .gap(px(3.))
                        .rounded(t.metrics.radius_sm + px(1.))
                        .text_size(t.metrics.text_xs)
                        .child(div().font_family(icons::FONT).child(ic::CLOSE))
                        .child("Clear")
                        .tooltip(Tooltip::text("Turn every filter off"))
                        .on_click(cx.listener(|this, _, w, cx| this.clear_filters(w, cx))),
                )
            })
    }

    /// The rows `range` of the list. Called by the uniform list for the rows in view only.
    fn model_rows(&self, range: Range<usize>, narrow: bool, w: &Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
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
        let estimated = s.capabilities_estimated();
        // The badges fit the second line's text height: the row does not grow.
        let cap_side = t.metrics.text_xs + px(4.);
        let (cap_gap, word_gap, xs) = (px(3.), px(7.), t.metrics.text_xs);
        // The list's width this frame: set before the rows in view are built (unknown while the first is measured).
        let list_w = p.scroll.0.0.borrow().last_item_size.map(|size| size.item.width);
        let style = w.text_style();
        let width_of = |text: &str, size: Pixels, family: Option<&'static str>| -> Pixels {
            let mut run = style.to_run(text.len());
            if let Some(family) = family {
                run.font.family = family.into();
            }
            w.text_system().shape_line(SharedString::from(text.to_owned()), size, &[run], None).width
        };
        let mut out = Vec::new();
        for i in range {
            let Some(entry) = listing.entries.get(i) else { break };
            let frame = row().id(("model-row", i)).flex_none().w_full().h(height).gap(px(2.)).rounded(px(7.)).when(i == cursor, |d| d.bg(c.elevated)).hover(move |s| s.bg(bg));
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
                    let words = badges(m, narrow);
                    let marked = !browsing && target.is_some();
                    let hint = fav.filter(|n| !narrow && *n < 9).map(|n| keys::label(&format!("secondary-{}", n + 1)));
                    // The second line's room: the row less what sits beside it (the same numbers draw it below) and
                    // the words before the badges.
                    let room = list_w.map(|list_w| {
                        let mark_w = px(if marked && multi_account(&m.provider, &list, mock) { 28. } else { 22. });
                        let check_w = if active { width_of(ic::CHECK, px(14.), Some(icons::FONT)) + px(8.) } else { px(0.) };
                        let hint_w = hint.as_deref().map_or(px(0.), |h| width_of(h, xs, None) + px(10. + 2.));
                        let beside = px(7. + 2. + 28. + 10. + 8.) + mark_w + check_w + hint_w;
                        let words_w: Pixels = words.iter().map(|(text, _)| width_of(text, xs, None) + word_gap).sum();
                        list_w - beside - words_w
                    });
                    // Resolved once per services revision (cached); only rows in view get here.
                    let caps = s.resolve_local(m);
                    let chips = picker_chips(&caps);
                    let more_w = width_of(&format!("+{}", chips.len()), xs, None);
                    let room = badges_shown(chips.len(), if narrow { NARROW_CAPS } else { usize::MAX }, room, cap_side, cap_gap, more_w);
                    let (shown, more) = row_caps(chips, room);
                    let words = words.into_iter().map(|(text, t)| div().flex_none().text_color(tone(t)).child(text));
                    let mut tip = model_tip(m, &caps);
                    if estimated {
                        tip.notes.push("Estimated: this mlcd cannot say what Malachite provides".into());
                    }
                    if !can {
                        tip.notes.push("Changing the model isn't available yet".into());
                    }
                    let described = summary(&caps);
                    let badges_line = row()
                        .flex_none()
                        .gap(cap_gap)
                        .children(shown.into_iter().map(|chip| cap_icon(i, chip, cap_side)))
                        .when(more > 0, |d| {
                            d.child(
                                div()
                                    .flex_none()
                                    .debug_selector(move || format!("model-caps-more-{i}"))
                                    .text_color(c.text_faint)
                                    .child(format!("+{more}")),
                            )
                        });
                    frame
                        .pr(px(7.))
                        .child(
                            control(("choose-model", i), label.clone(), cx)
                                .h(height - px(4.))
                                .px(px(5.))
                                .aria_description(described)
                                .tooltip(tip.build())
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
                                        .child(row().min_w_0().overflow_hidden().gap(word_gap).text_size(xs).children(words).child(badges_line)),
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
                        .when_some(hint, |d, hint| {
                            d.child(div().flex_none().text_size(xs).px(px(5.)).py(px(2.)).bg(c.selected).rounded(px(4.)).text_color(c.text_muted).child(hint))
                        })
                        .into_any_element()
                }
            });
        }
        out
    }

    /// The effort rows: the stops of the slider, with Pragma apart from the model's own levels.
    fn effort_rows(&self, id: AgentId, options: Vec<effort::EffortOption>, can: bool, narrow: bool, cx: &Context<Self>) -> Vec<AnyElement> {
        let c = &cx.theme().colors;
        let metrics = &cx.theme().metrics;
        let mut rows = Vec::with_capacity(options.len() + 1);
        for (i, o) in options.into_iter().enumerate() {
            let (name, fire) = (o.label, o.is_pragma());
            if fire {
                rows.push(div().flex_none().h(px(1.)).mx(px(2.)).my(px(5.)).bg(c.border).into_any_element());
            }
            let refused = if can { o.blocked } else { Some("Changing the reasoning effort isn't available yet") };
            rows.push(
                control(("effort", i), if o.selected { format!("{name} · Selected") } else { name.to_owned() }, cx)
                    .text_color(c.text)
                    .h(metrics.control_height() - px(1.))
                    .aria_selected(o.selected)
                    .aria_disabled(refused.is_some())
                    .when(fire, |v| v.child(effort::flame().text_size(px(15.)).text_color(c.warning)))
                    .child(name)
                    .child(space())
                    .when(o.default && !o.selected && !narrow, |v| v.child(div().text_color(c.text_faint).text_size(metrics.text_xs).child("Default")))
                    .when(o.selected, |v| v.bg(c.hover).font_weight(FontWeight::MEDIUM).child(icon(ic::CHECK).text_size(px(15.)).text_color(c.accent)))
                    .when_some(refused, |v, why| v.opacity(0.6).tooltip(Tooltip::text(why)))
                    .when(refused.is_none() && !o.selected, |v| {
                        v.on_click(cx.listener(move |this, _, w, cx| this.choose_effort(id, o.stored.clone(), w, cx)))
                    })
                    .into_any_element(),
            );
        }
        rows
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
        let mut body = column().flex_1().min_h_0().scroll_y("reasoning").py(px(4.));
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
            // With Pragma among them the choices are rows for every model, so that there is always a way back from it.
            let options = self.effort_options(a, cx);
            let pragma = options.iter().any(|o| o.is_pragma());
            match model {
                None if pragma => {}
                None => body = body.child(faint("No options for this model.")),
                Some(m) => {
                    let id = a.id;
                    match effort_section(&reasoning_of(m), self.effort_of(a)) {
                        EffortSection::None => body = body.child(faint("This model doesn't reason.")),
                        EffortSection::Always => body = body.child(faint("Always thinking.")),
                        // A switch-only model: Off and On are one row.
                        EffortSection::Thinking { on, stored } if !pragma => {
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
                                    .when(can, |v| v.on_click(cx.listener(move |this, _, w, cx| this.choose_effort(id, stored.clone(), w, cx)))),
                            );
                        }
                        EffortSection::Levels(rows) if !pragma => {
                            let rows = rows
                                .into_iter()
                                .map(|r| effort::EffortOption { label: r.label, selected: r.selected, default: r.default, stored: r.stored, blocked: None })
                                .collect();
                            body = body.children(self.effort_rows(id, rows, can, narrow, cx));
                        }
                        EffortSection::Thinking { .. } | EffortSection::Levels(_) => {}
                    }
                }
            }
            if pragma {
                body = body.children(self.effort_rows(a.id, options, can, narrow, cx));
            }
            if let Some(m) = model
                && let Some(fast) = &m.caps.fast
            {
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
    use mlc_protocol::capability::{FactSource, HarnessServices, HelperModel, NativeFact, resolve};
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

    /// What Malachite provides in these tests: Brave Search, reading pages, a vision helper and PDF text.
    fn services() -> HarnessServices {
        HarnessServices {
            web_search: Some("Brave Search".into()),
            web_fetch: true,
            vision_helper: Some(HelperModel::new(ProviderId::Hosted("google-vertex".into()), "gemini-3.5-flash").with_label("Gemini 3.5 Flash (Google Vertex)")),
            file_text: true,
            ..HarnessServices::default()
        }
    }

    fn resolved(m: &ModelInfo) -> ResolvedCapabilities { resolve(&m.provider, &m.caps, &services()) }

    /// `build_listing` with the test services.
    fn listing(models: &[ModelInfo], accounts: &[ModelAccount], favorites: &[String], group: &Group, query: &str, filters: &[CapFilter], expanded: &HashSet<String>) -> Listing {
        build_listing(models, accounts, favorites, group, query, filters, expanded, &resolved)
    }

    fn counts(l: &Listing) -> HashMap<CapFilter, usize> { CapFilter::ALL.into_iter().zip(l.filter_counts).collect() }

    /// Filters keep what the models do natively, all of them together; like a query they open every section, turn
    /// headers into labels and look past the favorites, which still come first. The counts say what each would leave.
    #[test]
    fn build_listing_filters_by_capability() {
        let mut eye = model(ProviderId::OpenAi, "eye", "Eye");
        (eye.caps.vision, eye.caps.tools) = (true, Some(true));
        let mut blind = model(ProviderId::OpenAi, "blind", "Blind");
        blind.caps.tools = Some(true);
        let mut painter = model(ProviderId::OpenAi, "painter", "Painter");
        (painter.caps.vision, painter.caps.tools) = (true, Some(false));
        painter.caps.output_modalities = vec!["text".into(), "image".into()];
        let mut free_eye = gateway("v/free-eye:free", "Free Eye", Some("v"));
        (free_eye.caps.vision, free_eye.caps.tools) = (true, Some(true));
        let mut cheap = gateway("w/cheap", "Cheap", Some("w"));
        cheap.caps.price = Some(ModelPrice { input: Some(0.0), output: Some(0.0), cache_read: None });
        let models = [eye, blind, painter, free_eye, cheap];
        let none = HashSet::new();
        let run = |group: &Group, filters: &[CapFilter], favorites: &[String]| listing(&models, &[], favorites, group, "", filters, &none);

        let all = run(&Group::All, &[], &[]);
        assert_eq!(ids(&all), ["eye", "blind", "painter", "[vendor:v closed]", "[vendor:w closed]"]);
        assert!(!all.searching && all.models == 5);
        let c = counts(&all);
        assert_eq!(
            (c[&CapFilter::Vision], c[&CapFilter::Tools], c[&CapFilter::Free], c[&CapFilter::Images], c[&CapFilter::Audio], c[&CapFilter::Search]),
            (3, 4, 2, 1, 0, 0),
            "unknown tools count as tools (assumed); a helper or Brave is not the model's own"
        );

        let vision = run(&Group::All, &[CapFilter::Vision], &[]);
        assert_eq!(ids(&vision), ["eye", "painter", "[vendor:v]", "v/free-eye:free"], "sections open");
        assert_eq!(vision.models, 3);
        assert!(vision.searching && !vision.selectable(2), "a header is a label while a filter is on");
        assert_eq!((vision.step(1, true), vision.step(3, false), vision.first(), vision.last()), (3, 1, 0, 3), "the keyboard skips it");
        let c = counts(&vision);
        assert_eq!((c[&CapFilter::Vision], c[&CapFilter::Tools], c[&CapFilter::Free]), (3, 2, 1), "what each would leave with Vision on");

        assert_eq!(ids(&run(&Group::All, &[CapFilter::Vision, CapFilter::Tools], &[])), ["eye", "[vendor:v]", "v/free-eye:free"], "filters AND together");
        assert_eq!(ids(&run(&Group::All, &[CapFilter::Free], &[])), ["[vendor:v]", "v/free-eye:free", "[vendor:w]", "w/cheap"], "by price or the :free id");
        assert_eq!(ids(&run(&Group::All, &[CapFilter::Images], &[])), ["painter"]);
        assert_eq!(ids(&run(&Group::Provider(ProviderId::OpenRouter), &[CapFilter::Vision], &[])), ["[vendor:v]", "v/free-eye:free"], "within the group");

        // Favorites first; a filter looks past them, as a query does.
        let favorites = ["v/free-eye:free".to_owned(), "blind".to_owned()];
        assert_eq!(ids(&run(&Group::Favorites, &[CapFilter::Vision], &favorites)), ["v/free-eye:free", "eye", "painter"]);
        let only = run(&Group::Favorites, &[], &favorites);
        assert_eq!(ids(&only), ["v/free-eye:free", "blind"]);
        assert_eq!(counts(&only)[&CapFilter::Vision], 3, "turning Vision on would look past the favorites");

        // Nothing left: an empty list, the picker says so and offers to clear the filters.
        let empty = run(&Group::All, &[CapFilter::Audio, CapFilter::Vision], &[]);
        assert!(empty.entries.is_empty() && empty.models == 0);
        assert_eq!((empty.first(), empty.settle(3), empty.step(0, true)), (0, 0, 0));
        assert_eq!(no_match_text("", &[CapFilter::Vision, CapFilter::Audio, CapFilter::Free]), "No models match Vision, Audio and Free.");
        assert_eq!(no_match_text(" glm ", &[CapFilter::Images]), "No models match “glm” with Makes images.");
        assert_eq!((plural(1, "model"), plural(0, "model"), and_list(&["A", "B"])), ("1 model".into(), "0 models".into(), "A and B".into()));
    }

    /// A search term that names a capability ("vision", "pdf", "search", "free") also finds the models that have it
    /// natively; every term must still match, by name or by capability.
    #[test]
    fn search_matches_capability_words() {
        let mut eye = model(ProviderId::OpenAi, "gpt-eye", "Eye");
        (eye.caps.vision, eye.caps.tools) = (true, Some(true));
        let mut opus = model(ProviderId::ClaudeCode, "opus", "Opus");
        opus.caps.vision = true;
        opus.caps.input_modalities = vec!["text".into(), "image".into(), "file".into()];
        opus.caps.native.set(Capability::WebSearch, NativeFact::yes(FactSource::Backend).with_via("WebSearch"));
        let mut plain = model(ProviderId::Custom("lab".into()), "plain", "Plain");
        plain.caps.input_modalities = vec!["text".into()];
        plain.caps.price = Some(ModelPrice { input: Some(0.0), output: Some(0.0), cache_read: None });
        let qwen = gateway("q/qwen:free", "Qwen", Some("q"));
        let models = [eye, opus, plain, qwen];
        let none = HashSet::new();
        let found = |q: &str| ids(&listing(&models, &[], &[], &Group::All, q, &[], &none));
        assert_eq!(found("vision"), ["gpt-eye", "opus"], "a vision helper does not make a model see");
        assert_eq!(found("ima"), ["gpt-eye", "opus"], "a word's start is enough");
        assert_eq!(found("pdf"), ["opus"]);
        assert_eq!(found("search"), ["opus"], "Brave through Malachite is not the model's own search");
        assert_eq!(found("Vision gpt"), ["gpt-eye"], "every term matches, by name or by capability");
        assert_eq!(found("free"), ["plain", "[vendor:q]", "q/qwen:free"], "a zero price or the :free id");
        assert!(found("im").is_empty(), "two letters name no capability");
        assert!(names_a_capability("json") && names_a_capability("fre") && !names_a_capability("gpt") && !names_a_capability("we"));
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
        let results = |group: Group, query: &str| ids(&listing(&models, &plans, &favorites, &group, query, &[], &none));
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
            listing(&models, &[], favorites, &Group::All, query, &[], &open.iter().map(|k| k.to_string()).collect())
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
        let closed = listing(&models, &[], &[], &Group::All, "", &[], &HashSet::new());
        assert_eq!(ids(&closed), ["[vendor:a closed]", "[vendor:b closed]"]);
        assert_eq!((closed.first(), closed.last(), closed.step(0, true), closed.step(1, true), closed.step(0, false)), (0, 1, 1, 0, 1));
        let found = listing(&models, &[], &[], &Group::All, "x", &[], &HashSet::new());
        assert_eq!(ids(&found), ["[vendor:a]", "a/x"]);
        assert_eq!((found.settle(0), found.first(), found.last(), found.step(1, true), found.settle(9)), (1, 1, 1, 1, 1));
        let empty = listing(&models, &[], &[], &Group::All, "nothing", &[], &HashSet::new());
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
        m.caps.input_modalities = vec!["text".into(), "image".into()];
        let texts = |m: &ModelInfo| badges(m, false).into_iter().map(|(t, _)| t).collect::<Vec<_>>();
        // Words for the numbers; what it can do is badges.
        assert_eq!(texts(&m), ["1M", "$3 / $15 per M", "IQ 55"]);
        assert_eq!(badges(&m, true)[1].0, "$3/$15", "narrow: the short price");
        let r = resolved(&m);
        let (wide, more) = row_caps(picker_chips(&r), usize::MAX);
        let shown = |chips: &[CapChip]| chips.iter().map(|c| (c.slug, c.state)).collect::<Vec<_>>();
        assert_eq!(
            (shown(&wide), more),
            (
                vec![
                    ("image_in", CapState::Native),
                    ("file_in", CapState::Provided),
                    ("web_search", CapState::Provided),
                    ("web_fetch", CapState::Provided),
                    ("tools", CapState::Native),
                    ("reasoning", CapState::Native),
                ],
                0
            ),
            "reads, makes, web, does; nothing nobody can do"
        );
        let (narrow, more) = row_caps(picker_chips(&r), NARROW_CAPS);
        assert_eq!(
            (narrow.iter().map(|c| c.slug).collect::<Vec<_>>(), more),
            (vec!["image_in", "tools", "reasoning", "file_in"], 2),
            "narrow: what the model does itself first, four at most"
        );
        assert_eq!(row_caps(picker_chips(&r), 6).1, 0, "all of them fit: the usual order");
        // Room on the second line: 16 px badges, 3 px apart, "+n" 14 px wide.
        let fits = |total, cap, room: Option<f32>| badges_shown(total, cap, room.map(px), px(16.), px(3.), px(14.));
        assert_eq!(fits(6, usize::MAX, None), 6, "no width yet: all of them");
        assert_eq!(fits(6, NARROW_CAPS, None), 4);
        assert_eq!(fits(6, usize::MAX, Some(111.)), 6, "6 × 16 + 5 × 3");
        assert_eq!(fits(6, usize::MAX, Some(110.)), 5, "five and the +1: 5 × 19 + 14");
        assert_eq!(fits(6, NARROW_CAPS, Some(400.)), 4);
        assert_eq!(fits(3, NARROW_CAPS, Some(55.)), 3);
        assert_eq!(fits(6, usize::MAX, Some(20.)), 0, "only the count");
        assert_eq!(fits(6, usize::MAX, Some(-40.)), 0, "words that overflow already");
        assert_eq!(fits(0, usize::MAX, Some(0.)), 0);
        // The tooltip lists every capability in full.
        let tip = model_tip(&m, &r);
        assert_eq!(tip.title, "M · v/m");
        assert_eq!(tip.facts.as_deref(), Some("1M context · $3 / $15 per M · IQ 55 · 3 reasoning levels"));
        assert_eq!(
            tip.caps,
            [
                "Native: images, tools, reasoning",
                "Malachite: PDFs, web search (Brave Search), web pages",
                "Unavailable: audio, making images, making audio, structured output, browser"
            ]
        );
        m.caps.tools = Some(false);
        m.caps.price = Some(ModelPrice { input: Some(0.0), output: Some(0.0), cache_read: None });
        m.caps.reasoning = ReasoningCaps::from_levels(true, false, None, &[], None, false);
        assert_eq!(badges(&m, false)[0], ("Cannot run agents".to_owned(), Tone::Warn));
        assert_eq!(texts(&m), ["Cannot run agents", "1M", "Free", "IQ 55"]);
        // A model without tools gets nothing from Malachite: only what it does itself is shown.
        let (wide, _) = row_caps(picker_chips(&resolved(&m)), usize::MAX);
        assert_eq!(shown(&wide), [("image_in", CapState::Native), ("reasoning", CapState::Native)]);
        assert_eq!(model_tip(&m, &resolved(&m)).facts.as_deref(), Some("Cannot run agents · 1M context · Free · IQ 55"));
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
