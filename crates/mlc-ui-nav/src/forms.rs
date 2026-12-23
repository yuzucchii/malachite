//! Pure form logic behind the create dialogs: validation, normalization and
//! defaults. Kept gpui-free so it is unit tested.

use crate::status::fallback_model;
use mlc_protocol::keys::valid_key_id;
use mlc_protocol::pragma::{Block, PRAGMA, is_pragma};
use mlc_protocol::reasoning::{FastCaps, effort_label};
use mlc_protocol::tuning::{AgentTuning, CompactTuning, CompactionPolicy, GuardrailPreset, SOUL_MAX_CHARS, Speed, clean_soul};
use mlc_protocol::*;
use mlc_ui_kit::{fuzzy_match, icons};
use mlc_ui_state::Surface;
use std::path::{Path, PathBuf};

/// What a dialog should be opened for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DialogRequest {
    /// New category (= project): name + absolute root path.
    NewCategory,
    /// New text channel or forum in a category.
    NewChannel { category: CategoryId, kind: ChannelKind },
    /// New post (thread) in a forum.
    NewPost { forum: ChannelId },
    /// Spawn an agent. `category` preselects the project (else the selected
    /// one); `forum` preselects "new forum post" placement in that forum.
    SpawnAgent {
        category: Option<CategoryId>,
        forum: Option<ChannelId>,
    },
    /// Confirm deleting a category (cascades).
    DeleteCategory(CategoryId),
    /// Confirm deleting a channel or forum.
    DeleteChannel(ChannelId),
    /// Confirm stopping an agent.
    StopAgent(AgentId),
    /// Rename a project, channel, forum, post or agent (`AppStore::rename`).
    Rename(Surface),
    /// Pick the icon of a text channel and its color (`AppStore::set_channel_icon`).
    ChannelIcon(ChannelId),
    /// Edit an agent's model, effort and tuning (`UpdateAgent`).
    EditAgent(AgentId),
    /// Ask to let an agent go ("Let @name go?"), drawn by the overlay so it works without an agents panel.
    FireAgent(AgentId),
    /// Clear a conversation without removing the room or its agents.
    ClearRoom(Room),
    /// Confirm removing a post, agent or individual message.
    Remove(Surface),
}

pub(crate) fn validate_rename(target: &Surface, raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.chars().any(char::is_control) {
        return Err("Use a single line without control characters.".into());
    }
    match target {
        Surface::Forum(_) | Surface::Room(Room { thread: None, .. }) => validate_channel(name, "").map(|v| v.0),
        Surface::Room(_) => validate_post(name, "").map(|v| v.0),
        Surface::Project(_) | Surface::Agent(_) => {
            if name.is_empty() {
                return Err("Enter a name.".into());
            }
            // mlcd refuses an agent name with nothing left to @-mention.
            if matches!(target, Surface::Agent(_)) && mention::handle(name).is_empty() {
                return Err("Use letters or digits in the name, so the agent can be @-mentioned.".into());
            }
            Ok(name.to_owned())
        }
        _ => Err("This item cannot be renamed.".into()),
    }
}

/// Expand a leading `~` to the home directory.
pub fn expand_home(path: &str) -> PathBuf {
    let path = path.trim();
    if (path == "~" || path.starts_with("~/"))
        && let Some(home) = std::env::var_os("HOME")
    {
        let rest = path.trim_start_matches('~').trim_start_matches('/');
        let mut p = PathBuf::from(home);
        if !rest.is_empty() {
            p.push(rest);
        }
        return p;
    }
    PathBuf::from(path)
}

/// Validate the new-category form. The name defaults to the directory name.
pub fn validate_category(name: &str, path: &str) -> Result<(String, PathBuf), String> {
    let path = path.trim();
    if path.is_empty() {
        return Err("Enter the project's root directory.".into());
    }
    let root = expand_home(path);
    if !root.is_absolute() {
        return Err("Enter the full path to the project folder.".into());
    }
    let name = name.trim();
    let name = if name.is_empty() {
        dir_name(&root).ok_or_else(|| "Enter a name.".to_string())?
    } else {
        name.to_string()
    };
    Ok((name, root))
}

/// Last component of a path, if any.
pub fn dir_name(path: &Path) -> Option<String> {
    path.file_name()
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
}

/// Discord-style channel name: lowercase, whitespace → `-`, no leading `#`,
/// only letters, digits, `-` and `_`, no repeated/edge dashes.
pub fn normalize_channel_name(raw: &str) -> String {
    let mut out = String::new();
    for c in raw.trim().trim_start_matches('#').chars() {
        let c = if c.is_whitespace() || c == '-' { '-' } else { c };
        if c == '-' {
            if !out.is_empty() && !out.ends_with('-') {
                out.push('-');
            }
        } else if c.is_alphanumeric() || c == '_' {
            out.extend(c.to_lowercase());
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

pub fn validate_channel(name: &str, topic: &str) -> Result<(String, Option<String>), String> {
    let name = normalize_channel_name(name);
    if name.is_empty() {
        return Err("Enter a channel name.".into());
    }
    if name.chars().count() > 100 {
        return Err("Channel names are at most 100 characters.".into());
    }
    let topic = topic.trim();
    Ok((name, (!topic.is_empty()).then(|| topic.to_string())))
}

/// Comma/whitespace separated tags → unique, lowercase, without `#`.
pub fn parse_tags(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in raw.split([',', ' ']) {
        let t = t.trim().trim_start_matches('#').to_lowercase();
        if !t.is_empty() && !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

pub fn validate_post(title: &str, tags: &str) -> Result<(String, Vec<String>), String> {
    let title = title.trim();
    if title.is_empty() {
        return Err("Enter a title for the post.".into());
    }
    Ok((title.to_string(), parse_tags(tags)))
}

/// Default model for `provider`: the first entry in the store's model list for
/// that provider, else a built-in fallback.
pub fn default_model_for(provider: &ProviderId, models: &[ModelInfo]) -> String {
    models
        .iter()
        .find(|m| &m.provider == provider)
        .map(|m| m.id.clone())
        .unwrap_or_else(|| fallback_model(provider).to_string())
}

/// Agent names handed out by the spawn dialog.
pub const AGENT_NAMES: &[&str] = &[
    "Atlas", "Bolt", "Quill", "Nova", "Orion", "Pixel", "Rune", "Sage", "Vega", "Wren", "Juno", "Kite", "Lumen", "Moss", "Echo",
    "Flint",
];

/// First name of [`AGENT_NAMES`] not in `taken` (case-insensitive), else `Agent N`.
pub fn suggest_agent_name<S: AsRef<str>>(taken: &[S]) -> String {
    let is_taken = |n: &str| taken.iter().any(|t| t.as_ref().eq_ignore_ascii_case(n));
    if let Some(n) = AGENT_NAMES.iter().find(|n| !is_taken(n)) {
        return n.to_string();
    }
    (2..).map(|i| format!("Agent {i}")).find(|n| !is_taken(n)).expect("infinite")
}

/// Title for an agent's forum post: the first line of the prompt (≤ 60 chars)
/// or "<name>'s task".
pub fn derive_post_title(prompt: &str, agent_name: &str) -> String {
    let line = prompt.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    if line.is_empty() {
        return format!("{agent_name}'s task");
    }
    truncate_chars(line, 60)
}

/// Truncate to `max` chars, appending `…` when cut.
pub fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out = out.trim_end().to_string();
    out.push('…');
    out
}

/// Raw values of the spawn-agent form.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct SpawnForm {
    pub category: Option<CategoryId>,
    pub name: String,
    /// `openai` | `xai` | `claude-code` | `custom:<name>`.
    pub provider: String,
    pub model: String,
    /// true → new forum post in `forum`; false → new text channel.
    pub in_forum: bool,
    pub forum: Option<ChannelId>,
    pub post_title: String,
    pub prompt: String,
    pub mode: PermissionMode,
    /// Effort, speed, guardrails, summaries, key and spawning choices.
    pub tuning: TuningForm,
    /// What the chosen model can do (`None`: the model is not in the store's list, so nothing about it is known).
    pub caps: Option<ModelCaps>,
}

/// Everything `AppStore::spawn_agent` needs.
#[derive(Clone, Debug, PartialEq)]
pub struct SpawnRequest {
    pub category: CategoryId,
    pub spec: AgentSpec,
    pub placement: AgentPlacement,
    pub initial_prompt: Option<String>,
}

pub fn build_spawn(form: &SpawnForm) -> Result<SpawnRequest, String> {
    let category = form.category.ok_or("Pick a project first (create one with “Add project”).")?;
    let name = form.name.trim();
    if name.is_empty() {
        return Err("Enter a name for the agent.".into());
    }
    let provider: ProviderId = form.provider.trim().parse()?;
    let model = form.model.trim();
    if model.is_empty() {
        return Err("Enter a model id.".into());
    }
    let prompt = form.prompt.trim();
    form.tuning.validate()?;
    let placement = if form.in_forum {
        let forum = form
            .forum
            .ok_or("Pick a forum for the post (or place the agent in a new channel).")?;
        let title = form.post_title.trim();
        let title = if title.is_empty() {
            derive_post_title(prompt, name)
        } else {
            title.to_string()
        };
        AgentPlacement::NewForumThread { forum, title }
    } else {
        AgentPlacement::NewChannel
    };
    Ok(SpawnRequest {
        category,
        spec: AgentSpec {
            name: name.to_string(),
            provider,
            model: model.to_string(),
            system_prompt: None,
            permission_mode: form.mode,
            reasoning_effort: form.tuning.resolved_effort(form.caps.as_ref()),
            tuning: form.tuning.tuning(&AgentTuning::default(), form.caps.as_ref()),
        },
        placement,
        initial_prompt: (!prompt.is_empty()).then(|| prompt.to_string()),
    })
}

// ───────────────────────── providers, models and keys ─────────────────────────

/// One entry of the provider list: what the select shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderChoice {
    /// `ProviderId`'s text form (`openrouter`, `hosted:deepseek`, `custom:mock`).
    pub value: String,
    pub label: String,
    /// What the keys of the provider say ("key …9c2e", "2 keys", "no key"); `None` when nothing is known.
    pub detail: Option<String>,
}

fn key_summary(p: &ProviderState) -> String {
    match p.keys.slots.len() {
        0 => "no key".to_owned(),
        1 => format!("key {}", p.keys.slots[0].hint),
        n => format!("{n} keys"),
    }
}

/// The providers a person can start an agent on: the built-in list (`builtin`, status.rs's `PROVIDERS`, which is all
/// there is until the daemon has answered `ListProviders`), OpenRouter, then every provider with a key of its own and
/// an API of its own, then custom endpoints. A provider without a key is reached through OpenRouter, so it is a model
/// vendor there, not a provider of its own (docs/specs/providers.md §1).
pub fn provider_choices(providers: &[ProviderState], builtin: &[(&str, &str)]) -> Vec<ProviderChoice> {
    let state_of = |id: &ProviderId| providers.iter().find(|p| &p.id == id);
    let choice = |value: &str, label: &str| {
        let detail = value.parse::<ProviderId>().ok().and_then(|id| state_of(&id).filter(|p| p.id.uses_api_keys()).map(key_summary));
        ProviderChoice { value: value.to_owned(), label: label.to_owned(), detail }
    };
    let is_custom = |v: &str| v.starts_with("custom:");
    let mut out: Vec<ProviderChoice> = builtin.iter().filter(|(v, _)| !is_custom(v)).map(|(v, l)| choice(v, l)).collect();
    let gateway = ProviderId::OpenRouter.to_string();
    if !out.iter().any(|c| c.value == gateway) {
        out.push(choice(&gateway, "OpenRouter"));
    }
    let mut keyed: Vec<&ProviderState> = providers
        .iter()
        .filter(|p| matches!(p.id, ProviderId::Hosted(_)) && p.kind.has_agent_models() && p.reach == Reach::Direct && p.keys.has_key())
        .collect();
    keyed.sort_by_key(|p| p.name.to_lowercase());
    for p in keyed {
        let value = p.id.to_string();
        if !out.iter().any(|c| c.value == value) {
            out.push(ProviderChoice { value, label: p.name.clone(), detail: Some(key_summary(p)) });
        }
    }
    out.extend(builtin.iter().filter(|(v, _)| is_custom(v)).map(|(v, l)| choice(v, l)));
    out
}

/// What the store knows about `model` of `provider` (exact id; `None` for a model typed by hand).
pub fn model_caps<'a>(models: &'a [ModelInfo], provider: &ProviderId, model: &str) -> Option<&'a ModelCaps> {
    let model = model.trim();
    models.iter().find(|m| &m.provider == provider && m.id == model).map(|m| &m.caps)
}

/// Models to offer under the model field: the provider's first ones, or, once something is typed, the best fuzzy
/// matches on id and name (OpenRouter has hundreds, so typing is the way to find one).
pub fn model_matches<'a>(models: &'a [ModelInfo], provider: &ProviderId, query: &str, limit: usize) -> Vec<&'a ModelInfo> {
    let of_provider = models.iter().filter(|m| &m.provider == provider);
    let query = query.trim();
    if query.is_empty() || models.iter().any(|m| &m.provider == provider && m.id == query) {
        return of_provider.take(limit).collect();
    }
    let mut scored: Vec<(i64, &ModelInfo)> = of_provider
        .filter_map(|m| {
            let by_id = fuzzy_match(query, &m.id).map(|f| f.score);
            let by_name = fuzzy_match(query, &m.display_name).map(|f| f.score);
            by_id.max(by_name).map(|score| (score, m))
        })
        .collect();
    scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    scored.into_iter().take(limit).map(|(_, m)| m).collect()
}

/// One key slot of a provider as the key select shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyChoice {
    /// The slot id; empty for "the active key".
    pub value: String,
    pub label: String,
    pub detail: String,
}

/// The key select of a provider. `None`: nothing to choose (fewer than two keys), so the select stays hidden. A pinned
/// slot that is no longer stored is listed as such rather than dropped without a word.
pub fn key_choices(provider: Option<&ProviderState>, pinned: Option<&str>) -> Option<Vec<KeyChoice>> {
    let p = provider?;
    let missing = pinned.filter(|pin| !p.keys.slots.iter().any(|s| s.id == *pin));
    if p.keys.slots.len() < 2 && missing.is_none() {
        return None;
    }
    let active = p.keys.active_slot().map(|s| s.id.clone());
    let mut out = vec![KeyChoice {
        value: String::new(),
        label: "Active key".to_owned(),
        detail: p.keys.active_slot().map(|s| s.label.clone()).unwrap_or_default(),
    }];
    for s in &p.keys.slots {
        let source = match &s.source {
            KeySource::Stored => String::new(),
            KeySource::Env { .. } => " · environment".to_owned(),
            KeySource::ShellRc { file, .. } => format!(" · {file}"),
        };
        let current = if active.as_deref() == Some(s.id.as_str()) { " · active" } else { "" };
        out.push(KeyChoice { value: s.id.clone(), label: s.label.clone(), detail: format!("{}{source}{current}", s.hint) });
    }
    if let Some(pin) = missing {
        out.push(KeyChoice { value: pin.to_owned(), label: format!("{pin} (not stored any more)"), detail: String::new() });
    }
    Some(out)
}

// ───────────────────── effort, speed, guardrails, summaries ─────────────────────

pub const THRESHOLD_MIN: u8 = 10;
pub const THRESHOLD_MAX: u8 = 95;

/// A choice that can also be left to the defaults.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tri {
    #[default]
    Auto,
    Yes,
    No,
}

impl Tri {
    pub const ALL: [Tri; 3] = [Tri::Auto, Tri::Yes, Tri::No];

    pub fn from_option(v: Option<bool>) -> Self {
        match v {
            None => Tri::Auto,
            Some(true) => Tri::Yes,
            Some(false) => Tri::No,
        }
    }
    pub fn option(self) -> Option<bool> {
        match self {
            Tri::Auto => None,
            Tri::Yes => Some(true),
            Tri::No => Some(false),
        }
    }
    pub fn index(self) -> usize {
        self as usize
    }
}

/// Whether the effort picker is usable and what the Thinking switch does for a model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThinkingControl {
    Switch,
    /// On and fixed; the text says why.
    Locked(&'static str),
    Unavailable(&'static str),
}

/// What the effort controls show for a model (`caps` is `None` for a model that is not in the list).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffortView {
    /// `(value, label)` of each level the model has, weakest first. Not "Off": that is the Thinking switch.
    pub levels: Vec<(String, &'static str)>,
    /// The level the model uses when none is chosen.
    pub default_level: Option<&'static str>,
    /// Picker value in force: `""` is the model's default.
    pub selected: String,
    pub thinking_on: bool,
    pub thinking: ThinkingControl,
    /// Why the picker cannot be used, when it cannot.
    pub picker_note: Option<&'static str>,
}

pub fn effort_view(caps: Option<&ModelCaps>, effort: Option<&str>) -> EffortView {
    const UNKNOWN: &str = "Pick a model from the list to choose its effort.";
    // Pragma is the agent's level, whatever the model has (or whether anything is known about it).
    let pragma = if is_pragma(effort) { PRAGMA.to_owned() } else { String::new() };
    let Some(caps) = caps else {
        return EffortView {
            levels: Vec::new(),
            default_level: None,
            selected: pragma,
            thinking_on: false,
            thinking: ThinkingControl::Unavailable(UNKNOWN),
            picker_note: Some(UNKNOWN),
        };
    };
    let r = &caps.reasoning;
    if !r.supported {
        return EffortView {
            levels: Vec::new(),
            default_level: None,
            selected: pragma,
            thinking_on: false,
            thinking: ThinkingControl::Unavailable("This model does not reason."),
            picker_note: Some("This model does not reason."),
        };
    }
    let levels: Vec<(String, &'static str)> = r.efforts.iter().map(|e| (e.clone(), effort_label(e))).collect();
    let thinking_on = r.resolve(effort).enabled;
    let selected = effort.filter(|e| levels.iter().any(|(v, _)| v == e)).map_or(pragma, str::to_owned);
    let picker_note = if levels.is_empty() {
        Some("This model only has an on/off switch for thinking.")
    } else if !thinking_on {
        Some("Thinking is off.")
    } else {
        None
    };
    EffortView {
        default_level: r.default_effort.as_deref().map(effort_label).filter(|l| !l.is_empty()),
        levels,
        selected,
        thinking_on,
        thinking: if r.can_disable { ThinkingControl::Switch } else { ThinkingControl::Locked("This model cannot be switched off.") },
        picker_note,
    }
}

/// What the picker says under Pragma.
pub const PRAGMA_HINT: &str = "Plans in phases and runs a swarm of agents for each one, at the model's strongest level.";

/// What the effort picker lists, as `(value, label, detail)`, and the value it shows. `pragma`: `None` when Pragma is not
/// offered at all (an older mlcd), else what keeps this agent off it, which is the row's detail.
pub fn effort_choices(view: &EffortView, pragma: Option<Option<Block>>) -> (Vec<(String, &'static str, Option<&'static str>)>, String) {
    let Some(block) = pragma else {
        if view.picker_note.is_some() {
            return (Vec::new(), String::new());
        }
        let mut rows = vec![(String::new(), "Model default", view.default_level)];
        rows.extend(view.levels.iter().map(|(v, l)| (v.clone(), *l, None)));
        return (rows, view.selected.clone());
    };
    // Thinking switched off is a state of its own here, because the picker stays usable for Pragma.
    let off = !view.thinking_on && view.thinking == ThinkingControl::Switch;
    let mut rows = if off {
        vec![("none".to_owned(), effort_label("none"), None)]
    } else {
        let mut rows = vec![(String::new(), "Model default", view.default_level)];
        rows.extend(view.levels.iter().map(|(v, l)| (v.clone(), *l, None)));
        rows
    };
    rows.push((PRAGMA.to_owned(), effort_label(PRAGMA), block.map(Block::reason)));
    (rows, if off { "none".to_owned() } else { view.selected.clone() })
}

/// Map an effort chosen for one model onto another: a level it has stays, one it lacks becomes the nearest, "off"
/// stays only where the model can be switched off, and a model that does not reason has none. Pragma is not a level of
/// the model, so it always stays.
pub fn retarget_effort(caps: &ModelCaps, effort: Option<&str>) -> Option<String> {
    let r = &caps.reasoning;
    let e = effort.map(str::trim).filter(|e| !e.is_empty())?;
    if is_pragma(Some(e)) {
        return Some(PRAGMA.to_owned());
    }
    if !r.supported {
        return None;
    }
    match e {
        "none" | "off" => r.can_disable.then(|| "none".to_owned()),
        "on" => Some("on".to_owned()),
        level if r.efforts.iter().any(|x| x == level) => Some(level.to_owned()),
        _ if r.efforts.is_empty() => Some("on".to_owned()),
        level => r.resolve(Some(level)).effort,
    }
}

/// The fast tier of a model, when it has one: the Fast switch exists only then.
pub fn fast_of(caps: Option<&ModelCaps>) -> Option<&FastCaps> {
    caps.and_then(|c| c.fast.as_ref())
}

/// The preset an agent on this model gets when none is chosen (`GuardrailPreset::for_intelligence`).
pub fn default_preset(caps: Option<&ModelCaps>) -> GuardrailPreset {
    GuardrailPreset::for_intelligence(caps.and_then(|c| c.intelligence))
}

/// "Default for this model: Moderate (model intelligence 21)".
pub fn default_preset_hint(caps: Option<&ModelCaps>) -> String {
    let preset = default_preset(caps);
    let how = match caps.and_then(|c| c.intelligence).filter(|i| i.is_finite()) {
        Some(i) if i.fract() == 0.0 => format!("model intelligence {i:.0}"),
        Some(i) => format!("model intelligence {i:.1}"),
        None => "model intelligence unknown".to_owned(),
    };
    format!("Default for this model: {} ({how})", preset.label())
}

pub fn preset_icon(preset: GuardrailPreset) -> &'static str {
    match preset {
        GuardrailPreset::Basic => icons::PRESET_BASIC,
        GuardrailPreset::Moderate => icons::PRESET_MODERATE,
        GuardrailPreset::High => icons::PRESET_HIGH,
    }
}

/// Position in the guardrail control: 0 is "Automatic", then Basic, Moderate, High.
pub fn guardrail_index(preset: Option<GuardrailPreset>) -> usize {
    preset.map_or(0, |p| 1 + GuardrailPreset::ALL.iter().position(|x| *x == p).unwrap_or(0))
}

pub fn guardrail_at(index: usize) -> Option<GuardrailPreset> {
    index.checked_sub(1).and_then(|i| GuardrailPreset::ALL.get(i).copied())
}

/// The choices of the dialogs that create and edit agents.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TuningForm {
    /// `AgentSpec::reasoning_effort`: `None` the model's default, `"none"` thinking off, `"on"`, a level, or `"pragma"`.
    pub effort: Option<String>,
    /// What `effort` was before Thinking was switched off, so switching it on goes back to it.
    pub effort_before_off: Option<String>,
    pub fast: bool,
    /// `None`: automatic (the model decides).
    pub guardrails: Option<GuardrailPreset>,
    pub summaries: Tri,
    /// Compact at this share of the window; `None`: the preset's.
    pub threshold: Option<u8>,
    /// Key slot to pin; `None`: the active key.
    pub key: Option<String>,
    pub spawn: Tri,
    /// The soul as typed (raw: trimming and control characters are `clean_soul`'s job when it is stored). Empty by
    /// default; Malachite ships no default soul.
    pub soul: String,
}

/// The soul field's placeholder. Shown in the empty field only; it is never inserted as a value.
pub const SOUL_PLACEHOLDER: &str = "Optional. A few lines that shape this agent's personality, e.g. \"Dry, terse, allergic to hype. Asks one sharp question when something is unclear.\"";

/// The note under the soul field.
pub const SOUL_NOTE: &str = "No default soul: this is yours.";

/// The live counter under the soul field: `412 / 800`.
pub fn soul_counter(text: &str) -> String {
    format!("{} / {SOUL_MAX_CHARS}", text.chars().count())
}

/// The text cut to the soul limit, when it is over it (`None`: it fits). The field applies it as people type or
/// paste, so what they see is what is stored.
pub fn soul_cap(text: &str) -> Option<String> {
    let end = text.char_indices().nth(SOUL_MAX_CHARS).map(|(i, _)| i)?;
    Some(text[..end].to_owned())
}

impl TuningForm {
    /// The choices an agent already has.
    pub fn from_spec(spec: &AgentSpec) -> Self {
        let t = &spec.tuning;
        Self {
            effort: spec.reasoning_effort.clone(),
            effort_before_off: None,
            fast: t.speed == Some(Speed::Fast),
            guardrails: t.guardrails,
            summaries: Tri::from_option(t.compact.as_ref().and_then(|c| c.enabled)),
            threshold: t.compact.as_ref().and_then(|c| c.threshold_pct),
            key: t.key.clone(),
            spawn: Tri::from_option(t.spawn),
            soul: t.soul.clone().unwrap_or_default(),
        }
    }

    /// The model (or its provider) changed: keep what still applies and drop the rest.
    pub fn retarget(&mut self, caps: Option<&ModelCaps>) {
        match caps {
            Some(caps) => {
                self.effort = retarget_effort(caps, self.effort.as_deref());
                self.effort_before_off = retarget_effort(caps, self.effort_before_off.as_deref());
                self.fast &= caps.fast.is_some();
            }
            None => {
                self.effort = self.effort.take().filter(|e| is_pragma(Some(e)));
                self.effort_before_off = None;
                self.fast = false;
            }
        }
    }

    /// Pick a level from the picker (`""`: the model's default).
    pub fn set_effort(&mut self, level: &str) {
        self.effort = Some(level.trim().to_owned()).filter(|l| !l.is_empty());
    }

    /// The Thinking switch. Off needs a model that can be switched off; on goes back to the level it had.
    pub fn set_thinking(&mut self, caps: Option<&ModelCaps>, on: bool) {
        let Some(r) = caps.map(|c| &c.reasoning).filter(|r| r.supported) else { return };
        if r.resolve(self.effort.as_deref()).enabled == on {
            return;
        }
        if on {
            let back = self.effort_before_off.take();
            self.effort = if r.resolve(back.as_deref()).enabled { back } else { Some("on".to_owned()) };
        } else if r.can_disable {
            self.effort_before_off = self.effort.take();
            self.effort = Some("none".to_owned());
        }
    }

    pub fn set_threshold(&mut self, pct: f32) {
        self.threshold = pct.is_finite().then(|| pct.round().clamp(f32::from(THRESHOLD_MIN), f32::from(THRESHOLD_MAX)) as u8);
    }

    /// The share the preset in force compacts at, which "Automatic" means.
    pub fn automatic_threshold(&self, caps: Option<&ModelCaps>) -> u8 {
        CompactionPolicy::for_preset(self.guardrails.unwrap_or_else(|| default_preset(caps))).threshold_pct
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.key.as_deref().is_some_and(|k| !valid_key_id(k)) {
            return Err("Pick one of the provider's keys.".into());
        }
        Ok(())
    }

    /// The effort to store. Against a known model the choice is checked against its levels; for a model the store
    /// does not list nothing can be checked, so it is kept as it is.
    pub fn resolved_effort(&self, caps: Option<&ModelCaps>) -> Option<String> {
        match caps {
            Some(caps) => retarget_effort(caps, self.effort.as_deref()),
            None => self.effort.clone(),
        }
    }

    /// The agent's tuning: `base` with these choices on top. What the dialogs do not show (routing, the summary
    /// model) is kept from `base`; every automatic choice stores `None`, so an untouched form is `AgentTuning::default()`.
    pub fn tuning(&self, base: &AgentTuning, caps: Option<&ModelCaps>) -> AgentTuning {
        let mut t = base.clone();
        t.guardrails = self.guardrails;
        t.speed = match caps {
            None => base.speed,
            Some(c) if c.fast.is_some() => self.fast.then_some(Speed::Fast),
            // A model without a fast tier: a Fast left over from the form's start is kept as it was; a model
            // change has already cleared it (`retarget`).
            Some(_) => base.speed.filter(|_| self.fast),
        };
        let mut compact = base.compact.clone().unwrap_or_default();
        compact.enabled = self.summaries.option();
        compact.threshold_pct = self.threshold.map(|p| p.clamp(THRESHOLD_MIN, THRESHOLD_MAX));
        t.compact = (compact != CompactTuning::default()).then_some(compact);
        t.key = self.key.clone().filter(|k| !k.is_empty());
        t.spawn = self.spawn.option();
        // Same text as the agent has (after cleaning): keep what is stored byte for byte, so opening the editor and
        // saving never counts as a change.
        let soul = clean_soul(&self.soul);
        t.soul = if soul == base.soul_text() { base.soul.clone() } else { soul };
        t
    }

    /// Short text for the closed "Tuning" section: what is set there.
    pub fn advanced_summary(&self) -> String {
        let mut parts = Vec::new();
        if self.summaries != Tri::Auto || self.threshold.is_some() {
            parts.push("summaries");
        }
        if self.key.is_some() {
            parts.push("key");
        }
        if self.spawn != Tri::Auto {
            parts.push("spawning");
        }
        parts.join(", ")
    }
}

/// Values of the agent editor.
#[derive(Clone, Debug, PartialEq)]
pub struct EditForm {
    pub provider: String,
    pub model: String,
    pub tuning: TuningForm,
    pub caps: Option<ModelCaps>,
}

/// What to send to change `original` into the form. Only what differs is in the patch (a busy agent refuses any
/// change, so an untouched dialog must send nothing); an empty patch means there is nothing to do.
pub fn build_patch(original: &AgentSpec, form: &EditForm) -> Result<AgentPatch, String> {
    let provider: ProviderId = form.provider.trim().parse()?;
    let model = form.model.trim();
    if model.is_empty() {
        return Err("Enter a model id.".into());
    }
    form.tuning.validate()?;
    let initial = TuningForm::from_spec(original);
    let provider_changed = provider != original.provider;
    let model_changed = provider_changed || model != original.model;
    let mut patch = AgentPatch::default();
    if provider_changed {
        patch.provider = Some(provider);
    }
    // A new provider without a model means "its default model" to mlcd, so the model is always named then.
    if model_changed {
        patch.model = Some(model.to_owned());
    }
    // A level that is stale for the model the agent already has is left alone: mlcd maps it when it runs.
    if model_changed || form.tuning.effort != initial.effort {
        let effort = form.tuning.resolved_effort(form.caps.as_ref());
        if effort != original.reasoning_effort {
            patch.reasoning_effort = Some(effort);
        }
    }
    let tuning = form.tuning.tuning(&original.tuning, form.caps.as_ref());
    if tuning != original.tuning {
        patch.tuning = Some(tuning);
    }
    Ok(patch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_uses_the_original_form_rules() {
        let channel = ChannelId::new();
        let post = Surface::Room(Room::thread(channel, ThreadId::new()));
        assert_eq!(validate_rename(&post, "  Release #2  ").unwrap(), "Release #2");
        assert!(validate_rename(&post, "  ").is_err());
        for target in [Surface::Forum(channel), Surface::Room(Room::channel(channel))] {
            assert_eq!(validate_rename(&target, " #Release Notes ").unwrap(), "release-notes");
            assert!(validate_rename(&target, "!!!").is_err());
        }
        for target in [Surface::Project(CategoryId::new()), Surface::Agent(AgentId::new())] {
            assert_eq!(validate_rename(&target, "  Río Sur ").unwrap(), "Río Sur");
            assert!(validate_rename(&target, " ").is_err());
            assert!(validate_rename(&target, "a\nb").is_err());
        }
        // An agent needs a name it can be @-mentioned by (mlcd refuses the
        // rest); a project name has no such rule.
        let agent = Surface::Agent(AgentId::new());
        for name in ["!!!", "@", " -.- ", "@'()"] {
            let err = validate_rename(&agent, name).unwrap_err();
            assert!(err.contains("@-mentioned"), "{name:?}: {err}");
        }
        assert_eq!(validate_rename(&agent, "@Ivy's helper").unwrap(), "@Ivy's helper");
        assert_eq!(validate_rename(&agent, "!!!a").unwrap(), "!!!a");
        assert_eq!(validate_rename(&Surface::Project(CategoryId::new()), "!!!").unwrap(), "!!!");
        assert!(validate_rename(&Surface::Workspace, "name").is_err());
    }

    #[test]
    fn category_validation() {
        assert!(validate_category("x", "").is_err());
        assert!(validate_category("x", "relative/dir").is_err());
        assert_eq!(
            validate_category(" Proj ", "/a/b").unwrap(),
            ("Proj".to_string(), PathBuf::from("/a/b"))
        );
        assert_eq!(validate_category("", "/a/my-app/").unwrap().0, "my-app");
        if let Some(home) = std::env::var_os("HOME") {
            let (_, p) = validate_category("h", "~/code").unwrap();
            assert_eq!(p, PathBuf::from(home).join("code"));
        }
    }

    #[test]
    fn channel_names() {
        assert_eq!(normalize_channel_name("  #Parser Rewrite!! "), "parser-rewrite");
        assert_eq!(normalize_channel_name("a  --  b"), "a-b");
        assert_eq!(normalize_channel_name("snake_case"), "snake_case");
        assert_eq!(normalize_channel_name("---"), "");
        assert!(validate_channel("!!!", "").is_err());
        assert_eq!(validate_channel("General", "  ").unwrap(), ("general".to_string(), None));
        assert_eq!(validate_channel("x", " topic ").unwrap().1.as_deref(), Some("topic"));
    }

    #[test]
    fn tags_and_posts() {
        assert_eq!(parse_tags("bug, #Perf  bug,,ui"), vec!["bug", "perf", "ui"]);
        assert!(validate_post("  ", "").is_err());
        assert_eq!(
            validate_post(" Fix it ", "a").unwrap(),
            ("Fix it".to_string(), vec!["a".to_string()])
        );
    }

    #[test]
    fn names_titles_models() {
        assert_eq!(suggest_agent_name::<&str>(&[]), "Atlas");
        assert_eq!(suggest_agent_name(&["atlas", "Bolt"]), "Quill");
        let all: Vec<String> = AGENT_NAMES
            .iter()
            .map(|s| s.to_string())
            .chain(["Agent 2".to_string()])
            .collect();
        assert_eq!(suggest_agent_name(&all), "Agent 3");
        assert_eq!(
            derive_post_title("\n  Fix the flaky test\nmore", "Bolt"),
            "Fix the flaky test"
        );
        assert_eq!(derive_post_title("", "Bolt"), "Bolt's task");
        let long = "x".repeat(100);
        let t = derive_post_title(&long, "B");
        assert_eq!(t.chars().count(), 60);
        assert!(t.ends_with('…'));
        let models = vec![ModelInfo {
            provider: ProviderId::Xai,
            id: "grok-x".into(),
            display_name: "Grok X".into(),
            context_window: 1,
            supports_reasoning: false,
            caps: Default::default(),
        }];
        assert_eq!(default_model_for(&ProviderId::Xai, &models), "grok-x");
        assert_eq!(
            default_model_for(&ProviderId::ClaudeCode, &models),
            fallback_model(&ProviderId::ClaudeCode)
        );
    }

    #[test]
    fn spawn_form() {
        let cat = CategoryId::new();
        let forum = ChannelId::new();
        let mut f = SpawnForm {
            category: Some(cat),
            name: " Nova ".into(),
            provider: "custom:mock".into(),
            model: "echo".into(),
            prompt: "  Port the parser\nplease ".into(),
            mode: PermissionMode::FullAuto,
            ..Default::default()
        };
        let r = build_spawn(&f).unwrap();
        assert_eq!(r.category, cat);
        assert_eq!(r.spec.name, "Nova");
        assert_eq!(r.spec.provider, ProviderId::Custom("mock".into()));
        assert_eq!(r.spec.permission_mode, PermissionMode::FullAuto);
        assert_eq!(r.placement, AgentPlacement::NewChannel);
        assert_eq!(r.initial_prompt.as_deref(), Some("Port the parser\nplease"));

        f.in_forum = true;
        assert!(build_spawn(&f).is_err(), "forum required");
        f.forum = Some(forum);
        let r = build_spawn(&f).unwrap();
        assert_eq!(
            r.placement,
            AgentPlacement::NewForumThread {
                forum,
                title: "Port the parser".into()
            }
        );
        f.post_title = "Custom".into();
        assert_eq!(
            build_spawn(&f).unwrap().placement,
            AgentPlacement::NewForumThread {
                forum,
                title: "Custom".into()
            }
        );

        f.provider = "bogus".into();
        assert!(build_spawn(&f).is_err());
        f.provider = "openai".into();
        f.model = " ".into();
        assert!(build_spawn(&f).is_err());
        f.model = "gpt".into();
        f.category = None;
        assert!(build_spawn(&f).is_err());
        f.category = Some(cat);
        f.prompt.clear();
        assert_eq!(build_spawn(&f).unwrap().initial_prompt, None);
    }

    // ───────────────────────────── soul ─────────────────────────────

    fn soul_spec(soul: Option<&str>) -> AgentSpec {
        AgentSpec {
            name: "Edith".into(),
            provider: ProviderId::OpenRouter,
            model: "m".into(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: Some("high".into()),
            tuning: AgentTuning { guardrails: Some(GuardrailPreset::Moderate), spawn: Some(false), soul: soul.map(str::to_owned), ..Default::default() },
        }
    }

    fn soul_patch_for(original: &AgentSpec, text: &str) -> AgentPatch {
        let mut tuning = TuningForm::from_spec(original);
        tuning.soul = text.to_owned();
        build_patch(original, &EditForm { provider: original.provider.to_string(), model: original.model.clone(), tuning, caps: None }).unwrap()
    }

    #[test]
    fn spawn_carries_no_soul_unless_one_is_typed() {
        let spawn = |soul: &str| {
            let form = SpawnForm {
                category: Some(CategoryId::new()),
                name: "a".into(),
                provider: "openai".into(),
                model: "m".into(),
                tuning: TuningForm { soul: soul.into(), ..Default::default() },
                ..Default::default()
            };
            build_spawn(&form).unwrap().spec.tuning
        };
        assert_eq!(spawn(""), AgentTuning::default(), "nothing is pre-filled and nothing is invented");
        assert_eq!(spawn("  \n\t "), AgentTuning::default(), "blank is no soul");
        assert_eq!(spawn("  Dry and terse.\r\nNo hype.  ").soul.as_deref(), Some("Dry and terse.\nNo hype."));
        assert!(TuningForm::default().soul.is_empty());
    }

    #[test]
    fn editing_sends_a_soul_patch_only_when_the_text_changed_and_keeps_the_rest() {
        // No soul and none typed, a soul left alone (even one stored with stray blanks): nothing to send.
        assert!(soul_patch_for(&soul_spec(None), "").is_empty());
        assert!(soul_patch_for(&soul_spec(Some("Dry.")), "Dry.").is_empty());
        assert!(soul_patch_for(&soul_spec(Some("  Dry.\n")), "  Dry.\n").is_empty());
        assert!(soul_patch_for(&soul_spec(Some("Dry.")), " Dry.\r\n").is_empty(), "only blanks differ");

        // A typed soul: the whole tuning goes, with the agent's other choices intact.
        let typed = soul_patch_for(&soul_spec(None), "Warm. Curious.");
        let t = typed.tuning.expect("a tuning patch");
        assert_eq!(t.soul.as_deref(), Some("Warm. Curious."));
        assert_eq!((t.guardrails, t.spawn), (Some(GuardrailPreset::Moderate), Some(false)));
        assert!(typed.model.is_none() && typed.provider.is_none() && typed.reasoning_effort.is_none());

        // Cleared: the soul is gone, the rest stays.
        let cleared = soul_patch_for(&soul_spec(Some("Dry.")), "  ").tuning.expect("a tuning patch");
        assert_eq!(cleared.soul, None);
        assert_eq!(cleared.guardrails, Some(GuardrailPreset::Moderate));
    }

    #[test]
    fn the_counter_counts_characters_and_the_cap_cuts_at_the_limit() {
        assert_eq!(soul_counter(""), "0 / 800");
        assert_eq!(soul_counter("héllo ✨"), "7 / 800", "characters, not bytes");
        assert_eq!(soul_cap(&"é".repeat(SOUL_MAX_CHARS)), None);
        let cut = soul_cap(&"é".repeat(SOUL_MAX_CHARS + 100)).unwrap();
        assert_eq!(cut.chars().count(), SOUL_MAX_CHARS, "cut on a character boundary");
        assert_eq!(soul_counter(&cut), "800 / 800");
    }

    // ───────────────────────────── tuning ─────────────────────────────

    fn caps(efforts: &[&str], mandatory: bool, can_off: bool, fast: bool, intelligence: Option<f32>) -> ModelCaps {
        let mut levels: Vec<String> = efforts.iter().map(|e| e.to_string()).collect();
        if can_off {
            levels.push("none".into());
        }
        ModelCaps {
            reasoning: ReasoningCaps::from_levels(true, mandatory, Some(true), &levels, efforts.iter().find(|e| **e == "medium").copied(), false),
            intelligence,
            fast: fast.then_some(FastCaps { kind: mlc_protocol::FastKind::Throughput, note: None }),
            ..ModelCaps::default()
        }
    }

    fn spawn_with(tuning: TuningForm, caps: Option<ModelCaps>) -> SpawnRequest {
        build_spawn(&SpawnForm {
            category: Some(CategoryId::new()),
            name: "Nova".into(),
            provider: "openrouter".into(),
            model: "z-ai/glm-5.2".into(),
            tuning,
            caps,
            ..Default::default()
        })
        .unwrap()
    }

    #[test]
    fn automatic_everything_is_the_default_tuning() {
        let model = caps(&["low", "medium", "high"], false, true, true, Some(45.0));
        let r = spawn_with(TuningForm::default(), Some(model));
        assert_eq!(r.spec.tuning, AgentTuning::default());
        assert_eq!(r.spec.reasoning_effort, None);
        // A model the store does not list changes nothing either.
        let r = spawn_with(TuningForm::default(), None);
        assert_eq!((r.spec.tuning, r.spec.reasoning_effort), (AgentTuning::default(), None));
    }

    #[test]
    fn high_preset_fast_and_a_threshold_reach_the_spec() {
        let model = caps(&["low", "medium", "high"], false, true, true, Some(45.0));
        let mut form = TuningForm { guardrails: Some(GuardrailPreset::High), fast: true, ..Default::default() };
        form.set_threshold(80.0);
        form.set_effort("high");
        let r = spawn_with(form, Some(model));
        assert_eq!(r.spec.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(
            r.spec.tuning,
            AgentTuning {
                guardrails: Some(GuardrailPreset::High),
                speed: Some(Speed::Fast),
                compact: Some(CompactTuning { enabled: None, threshold_pct: Some(80), model: None }),
                ..Default::default()
            }
        );
        // The slider range is 10..=95 whatever arrives.
        let mut form = TuningForm::default();
        for (pct, want) in [(3.0, 10), (200.0, 95), (54.6, 55)] {
            form.set_threshold(pct);
            assert_eq!(form.threshold, Some(want));
        }
        form.set_threshold(f32::NAN);
        assert_eq!(form.threshold, None);
    }

    #[test]
    fn a_key_pin_summaries_off_and_forbidden_spawning() {
        let form = TuningForm { key: Some("work".into()), summaries: Tri::No, spawn: Tri::No, ..Default::default() };
        let r = spawn_with(form, None);
        assert_eq!(r.spec.tuning.key.as_deref(), Some("work"));
        assert_eq!(r.spec.tuning.spawn, Some(false));
        assert_eq!(r.spec.tuning.compact, Some(CompactTuning { enabled: Some(false), threshold_pct: None, model: None }));
        // "Yes" is stored too: it is still bounded by the spawn limits in Settings.
        assert_eq!(spawn_with(TuningForm { spawn: Tri::Yes, ..Default::default() }, None).spec.tuning.spawn, Some(true));
        // A key id the daemon would refuse is caught before the request.
        let bad = SpawnForm { category: Some(CategoryId::new()), name: "a".into(), provider: "openai".into(), model: "m".into(), tuning: TuningForm { key: Some("Not A Slot".into()), ..Default::default() }, ..Default::default() };
        assert!(build_spawn(&bad).is_err());
    }

    #[test]
    fn effort_choices_follow_the_model() {
        let claude = caps(&["low", "medium", "high", "xhigh", "max"], false, true, false, None);
        let glm = caps(&[], false, true, false, None);
        let o4 = caps(&["low", "medium", "high"], true, false, false, None);
        let plain = ModelCaps::default();
        let levels = |c: &ModelCaps, e: Option<&str>| effort_view(Some(c), e).levels.into_iter().map(|(v, _)| v).collect::<Vec<_>>();
        assert_eq!(levels(&claude, None), ["low", "medium", "high", "xhigh", "max"]);
        assert_eq!(levels(&o4, None), ["low", "medium", "high"]);
        assert!(levels(&glm, None).is_empty());
        assert!(effort_view(Some(&glm), None).picker_note.is_some(), "a switch-only model has no picker");
        assert!(effort_view(Some(&plain), None).picker_note.is_some());
        assert!(effort_view(None, None).picker_note.is_some());

        // "Max" does not exist on a three-level model: it becomes the nearest, not an API error; the switch-only
        // model keeps just "on"; one that cannot reason keeps nothing.
        assert_eq!(retarget_effort(&o4, Some("max")).as_deref(), Some("high"));
        assert_eq!(retarget_effort(&glm, Some("high")).as_deref(), Some("on"));
        assert_eq!(retarget_effort(&plain, Some("high")), None);
        assert_eq!(retarget_effort(&claude, Some("xhigh")).as_deref(), Some("xhigh"));
        // "Off" survives only where the model can be switched off.
        assert_eq!(retarget_effort(&claude, Some("none")).as_deref(), Some("none"));
        assert_eq!(retarget_effort(&o4, Some("none")), None);

        let mut form = TuningForm::default();
        form.set_effort("max");
        form.retarget(Some(&o4));
        assert_eq!(form.effort.as_deref(), Some("high"));
        form.retarget(None);
        assert_eq!(form.effort, None);
    }

    #[test]
    fn thinking_switch_goes_back_to_the_level_it_had_and_respects_the_model() {
        let claude = caps(&["low", "medium", "high"], false, true, false, None);
        let o4 = caps(&["low", "medium", "high"], true, false, false, None);
        let mut form = TuningForm::default();
        form.set_effort("high");
        form.set_thinking(Some(&claude), false);
        assert_eq!(form.effort.as_deref(), Some("none"));
        assert!(!effort_view(Some(&claude), form.effort.as_deref()).thinking_on);
        assert!(effort_view(Some(&claude), form.effort.as_deref()).picker_note.is_some(), "no level while thinking is off");
        form.set_thinking(Some(&claude), true);
        assert_eq!(form.effort.as_deref(), Some("high"));
        // Switched off from the model's default and back on: the default again, not a made-up level.
        let mut form = TuningForm::default();
        form.set_thinking(Some(&claude), false);
        form.set_thinking(Some(&claude), true);
        assert_eq!(form.effort, None);

        // A model that cannot be switched off says why and ignores the request.
        let view = effort_view(Some(&o4), None);
        assert!(view.thinking_on);
        assert_eq!(view.thinking, ThinkingControl::Locked("This model cannot be switched off."));
        let mut form = TuningForm::default();
        form.set_thinking(Some(&o4), false);
        assert_eq!(form.effort, None);
        // Off, then a model that cannot be switched off: back to its default.
        let mut form = TuningForm { effort: Some("none".into()), ..Default::default() };
        form.retarget(Some(&o4));
        assert_eq!(form.effort, None);
    }

    #[test]
    fn fast_exists_only_for_models_that_have_it() {
        let fast = caps(&[], false, true, true, None);
        let slow = caps(&[], false, true, false, None);
        assert!(fast_of(Some(&fast)).is_some());
        assert!(fast_of(Some(&slow)).is_none() && fast_of(None).is_none());
        // The switch was on; the model changes to one without a fast tier: it is off, and stays off in the spec.
        let mut form = TuningForm { fast: true, ..Default::default() };
        form.retarget(Some(&slow));
        assert!(!form.fast);
        assert_eq!(spawn_with(form, Some(slow.clone())).spec.tuning.speed, None);
        // Back on a fast model the choice is the person's to make again.
        let mut form = TuningForm::default();
        form.retarget(Some(&fast));
        assert!(!form.fast);
        form.fast = true;
        assert_eq!(spawn_with(form, Some(fast)).spec.tuning.speed, Some(Speed::Fast));
    }

    #[test]
    fn default_guardrail_hint_comes_from_the_models_intelligence() {
        let hint = |i: Option<f32>| default_preset_hint(Some(&caps(&[], false, true, false, i)));
        assert_eq!(hint(Some(21.0)), "Default for this model: Moderate (model intelligence 21)");
        assert_eq!(hint(Some(27.0)), "Default for this model: Basic (model intelligence 27)");
        assert_eq!(hint(Some(31.4)), "Default for this model: Basic (model intelligence 31.4)");
        assert_eq!(hint(None), "Default for this model: Moderate (model intelligence unknown)");
        assert_eq!(default_preset_hint(None), "Default for this model: Moderate (model intelligence unknown)");
        assert_eq!((guardrail_index(None), guardrail_index(Some(GuardrailPreset::High))), (0, 3));
        assert_eq!((guardrail_at(0), guardrail_at(2), guardrail_at(9)), (None, Some(GuardrailPreset::Moderate), None));
        // "Automatic" follows the preset that would run: Moderate compacts earlier than Basic.
        let form = TuningForm::default();
        assert_eq!(form.automatic_threshold(Some(&caps(&[], false, true, false, Some(10.0)))), 50);
        assert_eq!(form.automatic_threshold(Some(&caps(&[], false, true, false, Some(40.0)))), 70);
        assert_eq!(TuningForm { guardrails: Some(GuardrailPreset::Moderate), ..Default::default() }.automatic_threshold(Some(&caps(&[], false, true, false, Some(40.0)))), 50);
    }

    fn slot(id: &str, label: &str, source: KeySource) -> KeySlot {
        KeySlot { id: id.into(), label: label.into(), source, hint: "…1234".into(), created_ms: 0, last_used_ms: None, last_check: None }
    }

    fn state(id: ProviderId, slots: Vec<KeySlot>, reach: Reach) -> ProviderState {
        let active = slots.first().map(|s| s.id.clone());
        ProviderState { name: id.display_name(), id, kind: ProviderKind::Chat, entry: None, keys: ProviderKeys { slots, active, ..Default::default() }, reach, models: None, note: None }
    }

    #[test]
    fn key_choices_are_hidden_with_one_key_and_keep_a_missing_pin_visible() {
        let one = state(ProviderId::OpenRouter, vec![slot("default", "Default", KeySource::Stored)], Reach::Direct);
        assert_eq!(key_choices(Some(&one), None), None);
        assert_eq!(key_choices(Some(&one), Some("default")), None, "a pin on the only key needs no select");
        assert_eq!(key_choices(None, None), None);
        let two = state(
            ProviderId::OpenRouter,
            vec![slot("personal", "Personal", KeySource::Stored), slot("openrouter-api-key", "OPENROUTER_API_KEY", KeySource::ShellRc { var: "OPENROUTER_API_KEY".into(), file: "~/.zshrc".into() })],
            Reach::Direct,
        );
        let choices = key_choices(Some(&two), None).unwrap();
        assert_eq!(choices.iter().map(|c| c.value.as_str()).collect::<Vec<_>>(), ["", "personal", "openrouter-api-key"]);
        assert_eq!(choices[0].detail, "Personal");
        assert_eq!(choices[1].detail, "…1234 · active");
        assert_eq!(choices[2].detail, "…1234 · ~/.zshrc");
        let gone = key_choices(Some(&one), Some("work")).unwrap();
        assert_eq!(gone.last().unwrap().label, "work (not stored any more)");
    }

    #[test]
    fn provider_choices_list_the_built_ins_the_gateway_and_keyed_providers() {
        let builtin = [("openai", "OpenAI (ChatGPT)"), ("xai", "xAI (Grok)"), ("claude-code", "Claude Code"), ("custom:mock", "Mock (echo)")];
        // Before the daemon has answered: the built-in list, plus the gateway.
        let values = |c: &[ProviderChoice]| c.iter().map(|c| c.value.clone()).collect::<Vec<_>>();
        assert_eq!(values(&provider_choices(&[], &builtin)), ["openai", "xai", "claude-code", "openrouter", "custom:mock"]);
        let deepseek = ProviderId::Hosted("deepseek".into());
        let groq = ProviderId::Hosted("groq".into());
        let list = vec![
            state(ProviderId::OpenRouter, vec![slot("default", "Default", KeySource::Stored)], Reach::Direct),
            state(deepseek.clone(), vec![slot("a", "A", KeySource::Stored), slot("b", "B", KeySource::Stored)], Reach::Direct),
            // No key: reached through OpenRouter, so a vendor there rather than a provider.
            state(groq, Vec::new(), Reach::Gateway),
        ];
        let choices = provider_choices(&list, &builtin);
        assert_eq!(values(&choices), ["openai", "xai", "claude-code", "openrouter", "hosted:deepseek", "custom:mock"]);
        let detail = |v: &str| choices.iter().find(|c| c.value == v).and_then(|c| c.detail.clone());
        assert_eq!(detail("openrouter").as_deref(), Some("key …1234"));
        assert_eq!(detail("hosted:deepseek").as_deref(), Some("2 keys"));
        assert_eq!(detail("claude-code"), None);
    }

    fn model(provider: &ProviderId, id: &str, name: &str) -> ModelInfo {
        ModelInfo { provider: provider.clone(), id: id.into(), display_name: name.into(), context_window: 1, supports_reasoning: false, caps: Default::default() }
    }

    #[test]
    fn typing_finds_a_model_among_hundreds_and_only_in_its_provider() {
        let or = ProviderId::OpenRouter;
        let mut models: Vec<ModelInfo> = (0..300).map(|i| model(&or, &format!("vendor{i}/model-{i}"), &format!("Model {i}"))).collect();
        models.push(model(&or, "z-ai/glm-5.2", "GLM 5.2"));
        models.push(model(&ProviderId::Xai, "glm-xai", "Not OpenRouter"));
        assert_eq!(model_matches(&models, &or, "", 8).len(), 8);
        let hits = model_matches(&models, &or, "glm 5", 8);
        assert_eq!(hits.first().map(|m| m.id.as_str()), Some("z-ai/glm-5.2"));
        assert!(hits.iter().all(|m| m.provider == or));
        // An exact id shows the provider's list again (the chip of the chosen model stays highlighted).
        assert_eq!(model_matches(&models, &or, "z-ai/glm-5.2", 8).len(), 8);
        assert!(model_caps(&models, &or, " z-ai/glm-5.2 ").is_some());
        assert!(model_caps(&models, &ProviderId::Xai, "z-ai/glm-5.2").is_none());
    }

    fn agent_spec(provider: ProviderId, model: &str, effort: Option<&str>, tuning: AgentTuning) -> AgentSpec {
        AgentSpec { name: "Nova".into(), provider, model: model.into(), system_prompt: None, permission_mode: PermissionMode::WorkspaceWrite, reasoning_effort: effort.map(str::to_owned), tuning }
    }

    fn edit_of(spec: &AgentSpec, caps: Option<ModelCaps>) -> EditForm {
        EditForm { provider: spec.provider.to_string(), model: spec.model.clone(), tuning: TuningForm::from_spec(spec), caps }
    }

    #[test]
    fn an_untouched_edit_sends_nothing_and_only_changes_are_sent() {
        let model = caps(&["low", "medium", "high"], false, true, true, Some(45.0));
        let tuning = AgentTuning {
            guardrails: Some(GuardrailPreset::Moderate),
            route: Some(RoutePin { only: vec!["fireworks".into()], ..Default::default() }),
            compact: Some(CompactTuning { enabled: None, threshold_pct: Some(60), model: Some("openrouter:qwen/qwen3.5-9b".into()) }),
            ..Default::default()
        };
        let spec = agent_spec(ProviderId::OpenRouter, "z-ai/glm-5.2", Some("high"), tuning.clone());
        let mut form = edit_of(&spec, Some(model.clone()));
        assert!(build_patch(&spec, &form).unwrap().is_empty());

        form.tuning.guardrails = Some(GuardrailPreset::High);
        form.tuning.fast = true;
        let patch = build_patch(&spec, &form).unwrap();
        assert_eq!((patch.provider, patch.model, patch.reasoning_effort), (None, None, None));
        let t = patch.tuning.unwrap();
        assert_eq!((t.guardrails, t.speed), (Some(GuardrailPreset::High), Some(Speed::Fast)));
        // What the dialog does not show is kept: routing, and the model that writes the summaries.
        assert_eq!(t.route, tuning.route);
        assert_eq!(t.compact, tuning.compact);

        // Back to automatic: the preset is cleared, not set to a value.
        let mut form = edit_of(&spec, Some(model));
        form.tuning.guardrails = None;
        assert_eq!(build_patch(&spec, &form).unwrap().tuning.unwrap().guardrails, None);
    }

    #[test]
    fn a_new_provider_always_names_its_model_and_a_stale_effort_is_left_alone_until_changed() {
        let spec = agent_spec(ProviderId::OpenRouter, "z-ai/glm-5.2", Some("max"), AgentTuning::default());
        // The agent's model does not have "max": mlcd maps it when it runs, so opening and saving changes nothing.
        let three = caps(&["low", "medium", "high"], false, true, false, None);
        assert!(build_patch(&spec, &edit_of(&spec, Some(three.clone()))).unwrap().is_empty());
        // The provider changes and the model text stays: the model is still sent (else mlcd picks its default).
        let mut form = edit_of(&spec, None);
        form.provider = "hosted:z-ai".into();
        form.tuning.retarget(None);
        let patch = build_patch(&spec, &form).unwrap();
        assert_eq!(patch.provider, Some(ProviderId::Hosted("z-ai".into())));
        assert_eq!(patch.model.as_deref(), Some("z-ai/glm-5.2"));
        assert_eq!(patch.reasoning_effort, Some(None), "a model that is not listed has no effort");
        // A new model: the effort is mapped onto it and sent.
        let mut form = edit_of(&spec, Some(three.clone()));
        form.model = "other".into();
        form.tuning.retarget(Some(&three));
        assert_eq!(build_patch(&spec, &form).unwrap().reasoning_effort, Some(Some("high".into())));
        // Refusals.
        let mut bad = edit_of(&spec, None);
        bad.model = "  ".into();
        assert!(build_patch(&spec, &bad).is_err());
        bad.model = "m".into();
        bad.provider = "nope:nope:nope".into();
        assert!(build_patch(&spec, &bad).is_err());
    }
}
