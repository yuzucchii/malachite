//! Capabilities per model on the command line (docs/specs/capabilities.md §1, §2.4, §6, §7). **Owner: package
//! cli-caps.**
//!
//! * `mlc models --detail`: the CAPS column ([`compact`]): each model's facts with what Malachite provides right now
//!   (`HarnessServices`), resolved here the way the app resolves its chips ([`resolve_listed`]).
//! * `mlc capabilities <provider:model> [--agent @name]`: every capability in full ("Native (via Read)",
//!   "Malachite: web_search (Brave Search)", "Unavailable: <fix>", "Unknown"). `--json` prints the
//!   `ResolvedCapabilities`. With `--agent` mlcd resolves it (`ResolveCapabilities`): it knows the agent's route.
//! * `mlc helpers`: the helper settings of §6 (vision, audio, PDF text), what Auto picked, and what else Malachite
//!   provides; `mlc helpers vision|audio auto|off|<provider:model>` and `mlc helpers pdf-text on|off` change them.
//!
//! "Unknown" is never shown as "no": a capability nobody states and nobody provides reads "Unknown" (`word?` in the
//! column). An mlcd without `capabilities.v1` gets "mlcd is too old for capabilities"; `--detail` then shows the
//! older TOOLS and VISION columns.

use crate::agentx::{Usage, list_models, split_model};
use crate::cli::HelpersCmd;
use crate::commands::Ctx;
use crate::room::{resolve_agent, unexpected};
use crate::style::{bold, cyan, dim, green, red, yellow};
use crate::{out, out_json, outln};
use anyhow::{Result, anyhow};
use mlc_client::Client;
use mlc_protocol::build::caps::CAPABILITIES_V1;
use mlc_protocol::capability::{
    self, CapGroup, Capability, Carries, FactSource, HarnessServices, HelperChoice, HelperModel, NativeFact, Resolution, ResolvedCap, ResolvedCapabilities,
    fixes,
};
use mlc_protocol::tuning::settings;
use mlc_protocol::{ModelCaps, ModelInfo, ProviderId, Request, Response};
use serde::Deserialize;
use serde_json::{Value, json};

// ───────────────────────────────── the daemon ─────────────────────────────────

/// Does this mlcd answer the capability requests?
pub fn daemon_has_caps(c: &Client) -> bool { c.daemon_build().is_some_and(|b| b.provides(CAPABILITIES_V1)) }

fn too_old() -> anyhow::Error {
    anyhow!("mlcd is too old for capabilities (it lacks {CAPABILITIES_V1}): update Malachite, or restart mlcd so it runs the current build (`mlc daemon --restart`)")
}

/// What Malachite provides now, for the `--detail` table. `None` (with a note on stderr) when mlcd is too old or
/// does not answer: the table then shows the older TOOLS and VISION columns.
pub async fn table_services(c: &Client) -> Option<HarnessServices> {
    if !daemon_has_caps(c) {
        eprintln!(
            "{}",
            dim("mlcd is too old for capabilities, so CAPS is left out (TOOLS and VISION instead): update Malachite or restart mlcd (`mlc daemon --restart`)")
        );
        return None;
    }
    match c.harness_services().await {
        Ok(s) => Some(s),
        Err(e) => {
            eprintln!("{}", dim(&format!("mlcd did not say what Malachite provides ({e}), so CAPS is left out")));
            None
        }
    }
}

async fn setting(c: &Client, key: &str) -> Result<Option<Value>> {
    match c.call(Request::GetSetting { key: key.into() }).await? {
        Response::Setting(v) => Ok(v.filter(|v| !v.is_null())),
        other => Err(unexpected(&other)),
    }
}

/// A mistake in what the user asked for: on stderr, exit code 2, nothing changed.
fn refuse(msg: impl std::fmt::Display) -> Result<i32> {
    eprintln!("{} {msg}", red("error:"));
    Ok(2)
}

// ───────────────────────────────── resolving ──────────────────────────────────

/// Claude Code's own tools that do a capability (§3, source Backend), for a listed model whose entry does not say so
/// itself. mlcd adds the same when it resolves for an agent or for `ResolveCapabilities`.
const CLAUDE_CODE_TOOLS: [(Capability, &str); 4] =
    [(Capability::ImageIn, "Read"), (Capability::FileIn, "Read"), (Capability::WebSearch, "WebSearch"), (Capability::WebFetch, "WebFetch")];

/// A listed model as Malachite's route to it sees it when no agent is named (what mlcd's `ResolveCapabilities` does
/// without one): Claude Code reads images and PDFs and goes on the web with its own tools, and its Bash has no sandbox
/// browser. Every other route takes the model as listed.
fn route_view(m: &ModelInfo, services: &HarnessServices) -> Option<(ModelCaps, HarnessServices)> {
    if m.provider != ProviderId::ClaudeCode {
        return None;
    }
    let mut caps = m.caps.clone();
    for (cap, tool) in CLAUDE_CODE_TOOLS {
        if caps.native.get(cap).is_none() {
            caps.native.set(cap, NativeFact::yes(FactSource::Backend).with_via(tool));
        }
    }
    Some((caps, HarnessServices { browser: false, ..services.clone() }))
}

/// The capabilities of a listed model with what Malachite provides now (§2.4), as an agent on it would get them
/// before its own settings apply.
pub fn resolve_listed(m: &ModelInfo, services: &HarnessServices) -> ResolvedCapabilities {
    match route_view(m, services) {
        Some((caps, services)) => capability::resolve(&m.provider, &caps, &services),
        None => capability::resolve(&m.provider, &m.caps, services),
    }
}

/// Does `m` itself read `cap` on its own route (the fact and the request encoder of its provider)?
fn reads_natively(m: &ModelInfo, cap: Capability) -> Option<bool> {
    let caps = route_view(m, &HarnessServices::default()).map_or_else(|| m.caps.clone(), |(c, _)| c);
    let has = capability::model_facts(&m.provider, &caps).has(cap)?;
    Some(has && capability::carries(&m.provider).takes(cap))
}

/// Answers in text (an empty list is unknown, taken as text).
fn writes_text(m: &ModelInfo) -> bool {
    m.caps.output_modalities.is_empty() || m.caps.output_modalities.iter().any(|o| o.trim().eq_ignore_ascii_case("text"))
}

/// How a resolved capability reads here: the three states of the resolution, with "nobody says" kept apart from "no".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shown {
    Native,
    /// Native because nobody says otherwise (tools of a model whose list entry is silent, rule 2).
    Assumed,
    Malachite,
    /// Nobody states what the model reads, makes or does here and Malachite cannot provide it: it may well work,
    /// Malachite cannot tell.
    Unknown,
    Unavailable,
}

/// Can a missing fact about `c` be a gap in what the lists say, on a route that carries `route`? No for the web: it
/// is native only where a backend or Malachite's table says so (§3; provider-side search is not wired, §9), so
/// without such a fact Malachite's route has none. No for an input the route never carries (audio to the `claude`
/// CLI): it cannot reach the model, whatever the model reads.
fn may_be_unknown(c: Capability, route: Carries) -> bool {
    match c.group() {
        CapGroup::Web => false,
        CapGroup::Reads => route.takes(c),
        CapGroup::Makes | CapGroup::Does => true,
    }
}

fn shown(item: &ResolvedCap, route: Carries) -> Shown {
    match &item.resolution {
        Resolution::Native { .. } if item.assumed => Shown::Assumed,
        Resolution::Native { .. } => Shown::Native,
        Resolution::Malachite { .. } => Shown::Malachite,
        // A model without tools cannot use Malachite's: that is a fact about the model, not a gap in the facts.
        Resolution::Unavailable { fix } if item.source.is_none() && may_be_unknown(item.cap, route) && fix.as_deref() != Some(fixes::NO_TOOLS) => {
            Shown::Unknown
        }
        Resolution::Unavailable { .. } => Shown::Unavailable,
    }
}

// ───────────────────────────────── the CAPS column ──────────────────────────────

/// The word of a capability in the CAPS column. Reasoning has none: the THINKING column beside it says that.
fn short(c: Capability) -> Option<&'static str> {
    Some(match c {
        Capability::ImageIn => "see",
        Capability::FileIn => "pdf",
        Capability::AudioIn => "hear",
        Capability::ImageOut => "draw",
        Capability::AudioOut => "speak",
        Capability::Tools => "tools",
        Capability::Reasoning => return None,
        Capability::StructuredOutput => "json",
        Capability::WebSearch => "search",
        Capability::WebFetch => "fetch",
        Capability::Browser => "browse",
    })
}

/// One model's CAPS cell, in display order: `see` the model does it, `see*` Malachite provides it, `see?` nobody says;
/// left out: unavailable, except `no-tools` (a model that cannot use tools cannot work as an agent). `provider`: the
/// model's, whose route decides what can reach it.
pub fn compact(provider: &ProviderId, r: &ResolvedCapabilities) -> String {
    let route = capability::carries(provider);
    let mut parts = Vec::new();
    for c in Capability::ALL {
        let Some(word) = short(c) else { continue };
        // A capability the answer does not carry is unknown, never "no".
        let state = r.get(c).map_or(Shown::Unknown, |i| shown(i, route));
        parts.push(match state {
            Shown::Native => green(word),
            Shown::Malachite => cyan(&format!("{word}*")),
            Shown::Assumed | Shown::Unknown => dim(&format!("{word}?")),
            Shown::Unavailable if c == Capability::Tools => red("no-tools"),
            Shown::Unavailable => continue,
        });
    }
    if parts.is_empty() { dim("-") } else { parts.join(" ") }
}

/// What the CAPS column's words mean, printed under the table.
pub fn legend() -> String {
    [
        "CAPS: see pdf hear = reads images, PDFs, audio · draw speak = makes images, audio · json = structured output ·",
        "      search fetch browse = searches the web, reads pages, a browser. word: the model does it; word*: Malachite",
        "      provides it; word?: nobody says; left out: unavailable. One model in full: mlc capabilities <provider:model>",
    ]
    .map(dim)
    .join("\n")
}

// ───────────────────────────────── one model in full ─────────────────────────────

/// A backend tool name ("Read", "WebSearch"), not a phrase ("always on").
fn is_tool_name(s: &str) -> bool { !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') }

/// Spawning for every agent (Settings → Agents).
const SPAWN_ON: &str = "mlc setting agents.spawn.enabled true";

/// What the full view of one model needs besides the answer.
struct View {
    /// What the model's route carries.
    route: Carries,
    /// What lets this agent spawn: [`SPAWN_ON`] when no agent is named.
    spawn_fix: String,
}

impl View {
    fn of(provider: &ProviderId) -> View { View { route: capability::carries(provider), spawn_fix: SPAWN_ON.into() } }

    /// Spawning is off for this agent: its own switch, the one for every agent, or both. With both on, the agent is
    /// at the maximum depth (spawned by a spawned agent …).
    fn spawn_fix_for(name: &str, own_off: bool, all_on: bool) -> String {
        let own = format!("mlc agent set @{name} --spawn on");
        match (own_off, all_on) {
            (true, true) => own,
            (true, false) => format!("{SPAWN_ON}, and {own}"),
            (false, false) => SPAWN_ON.into(),
            (false, true) => format!("@{name} is at the maximum spawn depth: mlc setting {} <n>", settings::SPAWN_MAX_DEPTH),
        }
    }

    /// The same fix on the command line, for the fixes that have one.
    fn cli_fix(&self, fix: &str) -> Option<&str> {
        Some(match fix {
            fixes::VISION_HELPER => "mlc helpers vision <provider:model>",
            fixes::AUDIO_HELPER => "mlc helpers audio <provider:model>",
            fixes::FILE_TEXT => "mlc helpers pdf-text on",
            fixes::SEARCH_KEY => "mlc keys set brave-search -",
            fixes::ALLOW_SPAWNING => &self.spawn_fix,
            _ => return None,
        })
    }

    fn with_fix(&self, head: String, fix: Option<&str>) -> String {
        match fix {
            None => head,
            Some(f) => match self.cli_fix(f) {
                Some(cmd) => format!("{head}: {f} {}", dim(&format!("({cmd})"))),
                None => format!("{head}: {f}"),
            },
        }
    }
}

/// One capability in words: "Native (via Read)", "Malachite: web_search (Brave Search)", "Unavailable: <fix>",
/// "Unknown (nobody says)".
fn how(item: &ResolvedCap, view: &View) -> String {
    match (shown(item, view.route), &item.resolution) {
        (Shown::Assumed, _) => format!("{} {}", green("Native"), dim("(assumed: nobody says otherwise)")),
        (_, Resolution::Native { via: Some(v) }) if is_tool_name(v) => format!("{} (via {v})", green("Native")),
        (_, Resolution::Native { via: Some(v) }) => format!("{} ({v})", green("Native")),
        (_, Resolution::Native { via: None }) => green("Native"),
        (_, Resolution::Malachite { tool, via }) => {
            let via = via.as_deref().map(|v| format!(" ({v})")).unwrap_or_default();
            format!("{} {tool}{via}", cyan("Malachite:"))
        }
        (Shown::Unknown, r) => view.with_fix(format!("{} (nobody says)", yellow("Unknown")), r.fix()),
        (_, r) => view.with_fix(dim("Unavailable"), r.fix()),
    }
}

/// Every capability by group, one line each, for a model of `provider`.
fn render(title: &str, note: Option<&str>, provider: &ProviderId, view: &View, r: &ResolvedCapabilities, verbose: bool) -> String {
    let mut s = format!("{title}\n");
    if let Some(n) = note {
        s.push_str(&dim(n));
        s.push('\n');
    }
    let gw = CapGroup::ALL.iter().map(|g| g.label().chars().count()).max().unwrap_or(0);
    let lw = Capability::ALL.iter().map(|c| c.label().chars().count()).max().unwrap_or(0);
    for g in CapGroup::ALL {
        for (i, c) in Capability::ALL.into_iter().filter(|c| c.group() == g).enumerate() {
            let group = if i == 0 { g.label() } else { "" };
            let text = match r.get(c) {
                Some(item) => {
                    let from = item.source.filter(|_| verbose).map(|f| dim(&format!(" · from {}", f.label()))).unwrap_or_default();
                    format!("{}{from}", how(item, view))
                }
                None => format!("{} (mlcd did not say)", yellow("Unknown")),
            };
            s.push_str(&format!("  {}  {:<lw$}  {text}\n", dim(&format!("{group:<gw$}")), c.label()));
        }
    }
    let gone = r.suppressed_tools();
    if !gone.is_empty() {
        s.push_str(&dim(&format!("Malachite's {} not offered: the model does that itself.", gone.join(" and "))));
        s.push('\n');
    }
    if verbose {
        // Claude Code calls Malachite's tools through its MCP server: the line names them as it sees them.
        let line = r.prompt_line(*provider == ProviderId::ClaudeCode);
        if !line.is_empty() {
            s.push_str(&format!("{} {line}\n", dim("Prompt line:")));
        }
    }
    s
}

/// The model of `provider` with this id (exact, then any case).
fn find<'a>(list: &'a [ModelInfo], provider: &ProviderId, id: &str) -> Option<&'a ModelInfo> {
    let own = || list.iter().filter(move |m| m.provider == *provider);
    own().find(|m| m.id == id).or_else(|| own().find(|m| m.id.eq_ignore_ascii_case(id)))
}

/// Why a model is not in the list.
fn missing(list: &[ModelInfo], provider: &ProviderId, id: &str) -> String {
    if list.iter().all(|m| m.provider != *provider) {
        format!("{provider} lists no models right now (no key or sign-in?): see `mlc providers ls`")
    } else {
        format!("{provider} has no model `{id}` (see `mlc models --search {id}`)")
    }
}

fn title_of(provider: &ProviderId, id: &str, info: Option<&ModelInfo>) -> String {
    let name = info.map(|m| m.display_name.trim()).filter(|n| !n.is_empty()).unwrap_or(id);
    format!("{}  {}", bold(name), dim(&format!("{provider}:{id}")))
}

/// `mlc capabilities [<provider:model>] [--agent <agent>]`.
pub async fn capabilities(ctx: &Ctx, c: &Client, model: Option<String>, agent: Option<String>) -> Result<i32> {
    if !daemon_has_caps(c) {
        return Err(too_old());
    }
    let asked = match model.as_deref().map(split_model).transpose() {
        Ok(a) => a,
        Err(Usage(m)) => return refuse(m),
    };
    let (title, note, provider, view, resolved) = match (agent, asked) {
        (Some(q), asked) => {
            let a = resolve_agent(c, &q).await?;
            let named = asked.is_some();
            let (provider, id) = asked.unwrap_or_else(|| (a.spec.provider.clone(), a.spec.model.clone()));
            let list = list_models(c, Some(provider.clone())).await?;
            let info = find(&list, &provider, &id);
            // The agent's own model is resolved even when the list no longer carries it; one named here must exist.
            if named && info.is_none() {
                return refuse(missing(&list, &provider, &id));
            }
            let id = info.map_or(id, |m| m.id.clone());
            let resolved = c.resolve_capabilities(provider.clone(), id.clone(), Some(a.id)).await?;
            let title = format!("{} on {}", bold(&format!("@{}", a.spec.name)), title_of(&provider, &id, info));
            let mut view = View::of(&provider);
            if resolved.get(Capability::ImageOut).and_then(|i| i.resolution.fix()) == Some(fixes::ALLOW_SPAWNING) {
                // Which switch is off decides the fix; the global one is in what Malachite provides.
                let all_on = match c.harness_services().await {
                    Ok(s) => s.spawn,
                    Err(_) => a.spec.tuning.spawn != Some(false),
                };
                view.spawn_fix = View::spawn_fix_for(&a.spec.name, a.spec.tuning.spawn == Some(false), all_on);
            }
            (title, Some("as this agent gets them: its backend's own tools, the browser and spawning as they apply to it"), provider, view, resolved)
        }
        (None, Some((provider, id))) => {
            let (list, services) = tokio::join!(list_models(c, Some(provider.clone())), c.harness_services());
            let (list, services) = (list?, services?);
            let Some(info) = find(&list, &provider, &id) else { return refuse(missing(&list, &provider, &id)) };
            let view = View::of(&provider);
            (title_of(&provider, &info.id, Some(info)), None, provider, view, resolve_listed(info, &services))
        }
        (None, None) => return refuse("name a model (provider:model, e.g. claude-code:opus) or an agent (--agent @name)"),
    };
    if ctx.json {
        out_json(&resolved);
        return Ok(0);
    }
    out(&render(&title, note, &provider, &view, &resolved, ctx.verbose));
    Ok(0)
}

// ───────────────────────────────── helpers (§6) ──────────────────────────────────

/// The two helper models.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Helper {
    Vision,
    Audio,
}

impl Helper {
    fn key(self) -> &'static str {
        match self {
            Helper::Vision => settings::VISION_HELPER,
            Helper::Audio => settings::AUDIO_HELPER,
        }
    }

    fn cap(self) -> Capability {
        match self {
            Helper::Vision => Capability::ImageIn,
            Helper::Audio => Capability::AudioIn,
        }
    }

    fn word(self) -> &'static str {
        match self {
            Helper::Vision => "vision",
            Helper::Audio => "audio",
        }
    }

    /// "see images" / "hear audio".
    fn sense(self) -> &'static str {
        match self {
            Helper::Vision => "see images",
            Helper::Audio => "hear audio",
        }
    }

    /// What the helper does for the others.
    fn job(self) -> &'static str {
        match self {
            Helper::Vision => "describe images",
            Helper::Audio => "transcribe audio",
        }
    }

    fn in_use(self, s: &HarnessServices) -> Option<&HelperModel> {
        match self {
            Helper::Vision => s.vision_helper.as_ref(),
            Helper::Audio => s.audio_helper.as_ref(),
        }
    }
}

fn model_ref(m: &HelperModel) -> String { format!("{}:{}", m.provider, m.model) }

/// The helper as set and as in use: "auto → Gemini 3.5 Flash (Google Vertex)", "off", a model, or why nothing helps.
fn helper_text(h: Helper, choice: &HelperChoice, in_use: Option<&HelperModel>) -> String {
    match (choice, in_use) {
        (HelperChoice::Off, _) => format!("off {}", dim(&format!("(models that cannot {} get no help with it)", h.sense()))),
        (HelperChoice::Auto, Some(m)) => format!("auto → {}  {}", m.name(), dim(&model_ref(m))),
        (HelperChoice::Auto, None) => {
            format!("auto → {} {}", yellow("none available"), dim(&format!("(no signed-in model can {} itself)", h.sense())))
        }
        (HelperChoice::Model(_), Some(m)) => format!("{}  {}", m.name(), dim(&model_ref(m))),
        (HelperChoice::Model(m), None) => format!(
            "{} {}",
            model_ref(m),
            yellow("(cannot be used now: sign in to its provider or add its key; until then nothing helps)")
        ),
    }
}

fn file_text_text(on: bool, works: bool) -> String {
    match (on, works) {
        (false, _) => format!("off {}", dim("(models that cannot read PDFs get no text from them)")),
        (true, true) => format!("on {}", dim(&format!("({})", capability::FILE_TEXT_VIA))),
        (true, false) => format!("on, {}", yellow("but mlcd cannot extract text on this Mac now")),
    }
}

/// `mlc helpers` with no subcommand: what each helper is set to, what Auto picked, and what else Malachite provides.
async fn show(ctx: &Ctx, c: &Client) -> Result<i32> {
    let (vision, audio, file_text, services) =
        tokio::join!(setting(c, settings::VISION_HELPER), setting(c, settings::AUDIO_HELPER), setting(c, settings::FILE_TEXT), c.harness_services());
    let (vision, audio, file_text, services) = (vision?, audio?, file_text?, services?);
    let choice = |v: &Option<Value>| HelperChoice::from_setting(v.as_ref());
    let on = capability::file_text_from_setting(file_text.as_ref());
    if ctx.json {
        out_json(&json!({
            "vision_helper": choice(&vision),
            "audio_helper": choice(&audio),
            "file_text": if on { "extract" } else { "off" },
            "services": services,
        }));
        return Ok(0);
    }
    let mut rows: Vec<(&str, String)> = vec![
        ("Vision helper", helper_text(Helper::Vision, &choice(&vision), services.vision_helper.as_ref())),
        ("Audio helper", helper_text(Helper::Audio, &choice(&audio), services.audio_helper.as_ref())),
        ("PDF text", file_text_text(on, services.file_text)),
    ];
    // A stored value this build cannot read counts as auto; say so instead of hiding it.
    for (name, v) in [("vision", &vision), ("audio", &audio)] {
        if let Some(v) = v
            && HelperChoice::deserialize(v).is_err()
        {
            eprintln!("{}", yellow(&format!("the {name} helper setting `{v}` cannot be read, so it counts as auto: set it again (mlc helpers {name} auto)")));
        }
    }
    rows.push(("", String::new()));
    rows.push(("Web search", match &services.web_search {
        Some(name) => format!("web_search ({name})"),
        None => format!("{} {}", dim("none:"), dim(&format!("{} (mlc keys set brave-search -)", fixes::SEARCH_KEY))),
    }));
    rows.push(("Web pages", if services.web_fetch { "web_fetch".into() } else { dim("unavailable") }));
    rows.push(("Makes images", match &services.image_maker {
        Some(m) => format!("{}, by spawning an agent on it  {}", m.name(), dim(&model_ref(m))),
        None => dim(&format!("none: {}", fixes::IMAGE_MODEL_KEY)),
    }));
    rows.push(("Browser", if services.browser { format!("{} {}", capability::BROWSER_VIA, dim("(not for Claude Code agents)")) } else { dim("unavailable") }));
    rows.push(("Spawning", if services.spawn { "allowed".into() } else { dim(&format!("off ({SPAWN_ON})")) }));
    let w = rows.iter().map(|(k, _)| k.chars().count()).max().unwrap_or(0);
    for (k, v) in rows {
        if k.is_empty() {
            outln("");
        } else {
            outln(&format!("{}  {v}", bold(&format!("{k:<w$}"))));
        }
    }
    outln("");
    outln(&dim("Change: mlc helpers vision|audio auto|off|<provider:model>, mlc helpers pdf-text on|off"));
    Ok(0)
}

/// What `mlc helpers vision|audio <choice>` asked for, checked against the model list: a model that cannot do the job
/// itself is refused (it would fail at the first image or recording).
async fn helper_choice(c: &Client, h: Helper, raw: &str) -> Result<Result<HelperChoice, String>> {
    let raw = raw.trim();
    match raw.to_ascii_lowercase().as_str() {
        "auto" => return Ok(Ok(HelperChoice::Auto)),
        "off" | "none" => return Ok(Ok(HelperChoice::Off)),
        _ => {}
    }
    let (provider, id) = match split_model(raw) {
        Ok(p) => p,
        Err(Usage(m)) => return Ok(Err(format!("{m}; a helper is auto, off or provider:model"))),
    };
    let list = list_models(c, Some(provider.clone())).await?;
    let Some(m) = find(&list, &provider, &id) else { return Ok(Err(missing(&list, &provider, &id))) };
    let name = format!("{} ({provider}:{})", m.display_name.trim(), m.id);
    match reads_natively(m, h.cap()) {
        Some(true) => {}
        Some(false) => return Ok(Err(format!("{name} cannot {} on Malachite's route, so it cannot {} for other models", h.sense(), h.job()))),
        None => {
            return Ok(Err(format!(
                "nobody says whether {name} can {}, so it cannot be the {} helper: choose a model that can (`mlc models --detail` shows `{}`, without * or ?, for those)",
                h.sense(),
                h.word(),
                short(h.cap()).unwrap_or_default()
            )));
        }
    }
    if !writes_text(m) {
        return Ok(Err(format!("{name} does not answer in text, so it cannot {} for other models", h.job())));
    }
    Ok(Ok(HelperChoice::Model(HelperModel::new(provider, m.id.clone()))))
}

async fn set_helper(ctx: &Ctx, c: &Client, h: Helper, raw: &str) -> Result<i32> {
    let choice = match helper_choice(c, h, raw).await? {
        Ok(ch) => ch,
        Err(m) => return refuse(m),
    };
    let value = serde_json::to_value(&choice)?;
    match c.call(Request::SetSetting { key: h.key().into(), value: value.clone() }).await? {
        Response::Ok | Response::Setting(_) => {}
        other => return Err(unexpected(&other)),
    }
    let services = c.harness_services().await?;
    if ctx.json {
        out_json(&json!({ "key": h.key(), "value": value, "in_use": h.in_use(&services) }));
    } else {
        outln(&format!("{} {}", bold(&format!("{} helper:", h.word())), helper_text(h, &choice, h.in_use(&services))));
    }
    Ok(0)
}

async fn set_file_text(ctx: &Ctx, c: &Client, raw: &str) -> Result<i32> {
    let on = match raw.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "extract" => true,
        "off" | "false" | "no" => false,
        other => return refuse(format!("pdf-text takes on or off, not `{other}`")),
    };
    let value = json!(if on { "extract" } else { "off" });
    match c.call(Request::SetSetting { key: settings::FILE_TEXT.into(), value: value.clone() }).await? {
        Response::Ok | Response::Setting(_) => {}
        other => return Err(unexpected(&other)),
    }
    let services = c.harness_services().await?;
    if ctx.json {
        out_json(&json!({ "key": settings::FILE_TEXT, "value": value, "in_use": services.file_text }));
    } else {
        outln(&format!("{} {}", bold("PDF text:"), file_text_text(on, services.file_text)));
    }
    Ok(0)
}

/// `mlc helpers [vision|audio|pdf-text …]`.
pub async fn helpers(ctx: &Ctx, c: &Client, cmd: Option<HelpersCmd>) -> Result<i32> {
    if !daemon_has_caps(c) {
        return Err(too_old());
    }
    match cmd {
        None => show(ctx, c).await,
        Some(HelpersCmd::Vision { choice }) => set_helper(ctx, c, Helper::Vision, &choice).await,
        Some(HelpersCmd::Audio { choice }) => set_helper(ctx, c, Helper::Audio, &choice).await,
        Some(HelpersCmd::PdfText { state }) => set_file_text(ctx, c, &state).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::reasoning::ReasoningCaps;

    fn model(provider: ProviderId, id: &str, caps: ModelCaps) -> ModelInfo {
        ModelInfo { provider, id: id.into(), display_name: id.into(), context_window: 1000, supports_reasoning: caps.reasoning.supported, caps }
    }

    fn services() -> HarnessServices {
        HarnessServices {
            web_search: Some("Brave Search".into()),
            web_fetch: true,
            vision_helper: None,
            audio_helper: Some(HelperModel::new(ProviderId::OpenRouter, "google/flash").with_label("Flash")),
            file_text: true,
            image_maker: None,
            browser: true,
            spawn: true,
        }
    }

    fn claude() -> ModelInfo {
        let caps = ModelCaps { reasoning: ReasoningCaps { supported: true, ..Default::default() }, tools: Some(true), vision: true, ..Default::default() };
        model(ProviderId::ClaudeCode, "opus", caps)
    }

    #[test]
    fn claude_code_searches_and_reads_with_its_own_tools_and_has_no_sandbox_browser() {
        let r = resolve_listed(&claude(), &services());
        for c in [Capability::ImageIn, Capability::FileIn, Capability::WebSearch, Capability::WebFetch] {
            assert!(r.is_native(c), "{c:?}: {:?}", r.get(c));
        }
        assert_eq!(r.get(Capability::WebSearch).unwrap().resolution.via(), Some("WebSearch"));
        assert!(!r.is_available(Capability::Browser));
        let cell = compact(&ProviderId::ClaudeCode, &r);
        assert!(cell.starts_with("see pdf hear* "), "{cell}");
        assert!(cell.ends_with(" json? search fetch") && !cell.contains("browse"), "{cell}");
        // A fact the list itself gives is kept.
        let mut c = claude();
        c.caps.native.set(Capability::WebSearch, NativeFact::no(FactSource::Backend));
        assert!(!resolve_listed(&c, &services()).is_native(Capability::WebSearch));
    }

    #[test]
    fn unknown_is_never_shown_as_no() {
        let silent = model(ProviderId::Custom("mock".into()), "plain", ModelCaps::default());
        let r = resolve_listed(&silent, &HarnessServices::default());
        let any = capability::carries(&silent.provider);
        let view = View::of(&silent.provider);
        let cell = compact(&silent.provider, &r);
        assert_eq!(cell, "see? pdf? hear? draw? speak? tools? json?");
        // The web is native only where someone says so: without a key it is simply not there.
        assert_eq!(shown(r.get(Capability::WebSearch).unwrap(), any), Shown::Unavailable);
        let image_in = r.get(Capability::ImageIn).unwrap();
        assert_eq!(shown(image_in, any), Shown::Unknown);
        assert!(how(image_in, &view).starts_with("Unknown (nobody says): Choose a vision helper"), "{}", how(image_in, &view));
        assert_eq!(how(r.get(Capability::StructuredOutput).unwrap(), &view), "Unknown (nobody says)");
        assert!(how(r.get(Capability::Tools).unwrap(), &view).starts_with("Native (assumed"));
        // Audio never reaches the `claude` CLI: a silent list does not make that unknown.
        let deaf = resolve_listed(&model(ProviderId::ClaudeCode, "x", ModelCaps::default()), &HarnessServices::default());
        assert_eq!(shown(deaf.get(Capability::AudioIn).unwrap(), capability::carries(&ProviderId::ClaudeCode)), Shown::Unavailable);
        assert!(!compact(&ProviderId::ClaudeCode, &deaf).contains("hear"));

        // Known facts: a text-only model without tools reads as such.
        let text = ModelCaps { tools: Some(false), input_modalities: vec!["text".into()], output_modalities: vec!["text".into()], ..Default::default() };
        let r = resolve_listed(&model(ProviderId::OpenRouter, "t", text), &services());
        let cell = compact(&ProviderId::OpenRouter, &r);
        assert_eq!(cell, "no-tools json?");
        assert_eq!(how(r.get(Capability::WebSearch).unwrap(), &View::of(&ProviderId::OpenRouter)), "Unavailable: This model cannot use tools");
    }

    #[test]
    fn the_full_view_says_who_does_what_and_how_to_fix_it() {
        let text = ModelCaps { tools: Some(true), input_modalities: vec!["text".into()], output_modalities: vec!["text".into()], ..Default::default() };
        let m = model(ProviderId::OpenRouter, "t", text);
        let r = resolve_listed(&m, &HarnessServices { web_fetch: true, ..Default::default() });
        let s = render("t", None, &m.provider, &View::of(&m.provider), &r, true);
        assert!(s.contains("Malachite: web_fetch\n"), "{s}");
        assert!(s.contains("Unavailable: Add a Brave Search or Firecrawl key in Settings → Providers (mlc keys set brave-search -)"), "{s}");
        assert!(s.contains("Unavailable: Choose a vision helper in Settings → Models (mlc helpers vision <provider:model>)"), "{s}");
        assert!(s.contains("from the catalog") && s.contains("Prompt line: - Can:"), "{s}");
        let cc = ProviderId::ClaudeCode;
        let s = render("opus", None, &cc, &View::of(&cc), &resolve_listed(&claude(), &services()), false);
        assert!(s.contains("Native (via Read)") && s.contains("Native (via WebSearch)"), "{s}");
        assert!(s.contains("Malachite: read_file (Flash (audio helper))"), "{s}");
        assert!(s.contains("Malachite's web_fetch and web_search not offered"), "{s}");
        assert!(!s.contains("from the"), "sources only with -v: {s}");
        let native = ResolvedCap { cap: Capability::WebSearch, resolution: Resolution::Native { via: Some("always on".into()) }, source: Some(FactSource::Override), assumed: false };
        assert_eq!(how(&native, &View::of(&ProviderId::OpenRouter)), "Native (always on)");
        // Spawning off for one agent is switched on for that agent.
        let off = ResolvedCap { cap: Capability::ImageOut, resolution: Resolution::Unavailable { fix: Some(fixes::ALLOW_SPAWNING.into()) }, source: Some(FactSource::Catalog), assumed: false };
        let view = View { spawn_fix: View::spawn_fix_for("coder", true, true), ..View::of(&ProviderId::OpenRouter) };
        assert_eq!(how(&off, &view), "Unavailable: Allow spawning in Settings → Agents (mlc agent set @coder --spawn on)");
        assert_eq!(View::spawn_fix_for("coder", true, false), "mlc setting agents.spawn.enabled true, and mlc agent set @coder --spawn on");
        assert_eq!(View::spawn_fix_for("coder", false, false), SPAWN_ON);
        assert!(View::spawn_fix_for("coder", false, true).contains("maximum spawn depth: mlc setting agents.spawn.max_depth"));
    }

    #[test]
    fn helpers_say_what_auto_picked_and_why_nothing_helps() {
        let flash = HelperModel::new(ProviderId::Hosted("google-vertex".into()), "gemini-3.5-flash").with_label("Gemini 3.5 Flash (Google Vertex)");
        let t = helper_text(Helper::Vision, &HelperChoice::Auto, Some(&flash));
        assert_eq!(t, "auto → Gemini 3.5 Flash (Google Vertex)  hosted:google-vertex:gemini-3.5-flash");
        assert!(helper_text(Helper::Audio, &HelperChoice::Auto, None).contains("none available"));
        assert!(helper_text(Helper::Vision, &HelperChoice::Off, Some(&flash)).starts_with("off"));
        let chosen = HelperChoice::Model(HelperModel::new(ProviderId::OpenRouter, "x/y"));
        assert!(helper_text(Helper::Vision, &chosen, None).contains("cannot be used now"));
        assert!(file_text_text(true, false).contains("cannot extract"));
    }

    #[test]
    fn a_helper_must_do_the_job_itself_on_its_route() {
        let seeing = model(ProviderId::OpenRouter, "v", ModelCaps { vision: true, ..Default::default() });
        assert_eq!(reads_natively(&seeing, Capability::ImageIn), Some(true));
        assert_eq!(reads_natively(&seeing, Capability::AudioIn), None);
        // Claude Code sees, but its route carries no audio.
        let hearing = ModelCaps { input_modalities: vec!["text".into(), "audio".into()], ..Default::default() };
        assert_eq!(reads_natively(&model(ProviderId::ClaudeCode, "h", hearing), Capability::AudioIn), Some(false));
        assert_eq!(reads_natively(&claude(), Capability::ImageIn), Some(true));
        let painter = model(ProviderId::OpenRouter, "p", ModelCaps { output_modalities: vec!["image".into()], ..Default::default() });
        assert!(!writes_text(&painter));
    }
}
