//! The Capabilities block of an agent's inspector (docs/specs/capabilities.md §1): what the agent's model reads,
//! makes and does on the route Malachite uses, and who does each one: the model itself, Malachite with a tool, or
//! nobody (with what would change that).
//!
//! Folded (the default), it is one strip of badges by group (Reads, Makes, Does, Web), each with its sentence as a
//! tooltip. Open, it is one row per capability (name, who does it, one line of reason, and a way to Settings for a
//! gap a setting can close) and the line the agent is told.
//!
//! The daemon resolves it for the agent ([`AppStore::resolve_for_agent`]), asked again when the agent's model or its
//! spawn switch changes, when what Malachite provides changes ([`AppStore::capability_revision`]) and after a
//! reconnect. An mlcd without `capabilities.v1` gets the store's estimate, captioned "estimated".

use std::cell::Cell;

use gpui::{AnyElement, App, ClickEvent, Context, ElementId, FontWeight, Role, SharedString, Subscription, Window, div, prelude::*, px};
use mlc_protocol::capability::{CapGroup, Capability, Resolution, ResolvedCap, ResolvedCapabilities};
use mlc_protocol::{AgentId, AgentInfo, ProviderId};
use mlc_ui_kit::{Button, ButtonSize, CapBadge, Tooltip, icons};
use mlc_ui_state::{AgentCapabilities, AppStore, CapChip, CapState, Surface, show_menu, summary};
use mlc_ui_theme::ActiveTheme;

use super::{column, row};

thread_local! {
    /// Whether the last panel was open: the next agent's panel starts the same way. Per thread, as views live on the
    /// thread of their app (parallel tests must not see each other's choice).
    static OPEN: Cell<bool> = const { Cell::new(false) };
}

/// Side of a row's badge.
const ROW_BADGE: f32 = 18.;
/// Gap between a row's badge and its words (the reason line starts under the name).
const ROW_GAP: f32 = 8.;

/// The kit's look of a state (the same three, one to one).
pub(crate) fn kit_state(s: CapState) -> mlc_ui_kit::CapState {
    match s {
        CapState::Native => mlc_ui_kit::CapState::Native,
        CapState::Provided => mlc_ui_kit::CapState::Provided,
        CapState::Unavailable => mlc_ui_kit::CapState::Unavailable,
    }
}

/// A backend tool name ("Read", "WebSearch"), not a phrase ("always on").
fn is_tool_name(s: &str) -> bool { !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') }

/// The tool named in a badge's sentence: Malachite's for a provided one, the backend's own for a native one.
fn badge_tool(item: &ResolvedCap) -> Option<&str> {
    match &item.resolution {
        Resolution::Malachite { tool, .. } => Some(tool.as_str()),
        Resolution::Native { via: Some(v) } if is_tool_name(v.trim()) => Some(v.trim()),
        _ => None,
    }
}

/// What a row says after the name: "Native", "Malachite · web_search", "Unavailable".
pub(crate) fn state_text(chip: &CapChip) -> String {
    match (chip.state, chip.tool.as_deref().map(str::trim).filter(|t| !t.is_empty())) {
        (CapState::Provided, Some(tool)) => format!("{} · {tool}", chip.state.word()),
        _ => chip.state.word().to_string(),
    }
}

/// A row's one line of reason: who does the work, or what would turn it on, else what the state means.
pub(crate) fn reason(chip: &CapChip) -> String {
    if let Some(note) = chip.note.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        return note.to_string();
    }
    match chip.state {
        CapState::Native => "The model does it itself",
        CapState::Provided => "Malachite fills the gap with a tool",
        CapState::Unavailable => "Neither the model nor Malachite does it",
    }
    .to_string()
}

/// The Settings page a fix sends people to: the words after "Settings → " ("Keys", "Models", "Agents"); a key to add
/// is on Keys. `None`: no setting closes the gap ("This model cannot use tools").
pub(crate) fn fix_page(fix: &str) -> Option<String> {
    if let Some((_, rest)) = fix.split_once("Settings →") {
        let page = rest.split(['.', ',', ';', ':', '(', '\n']).next().unwrap_or_default().trim();
        return (!page.is_empty()).then(|| page.to_string());
    }
    let words: Vec<String> = fix.split(|c: char| !c.is_alphanumeric()).map(str::to_lowercase).collect();
    words.iter().any(|w| w == "key" || w == "keys").then(|| "Keys".to_string())
}

/// The start of the chat loop's own Browser line (mlc-agent `preset.rs`), shown in place of the browser in the
/// capability line.
const BROWSER_LINE: &str = "Browser: `chrome-headless-shell` …";

/// The lines the agent's prompt carries about its model (§4), without their list dashes; `None` when it says nothing.
///
/// The same adjustments as mlc-agent's `capabilities::prompt_line` (chat cannot import it): the chat loop runs the
/// sandbox browser with `bash` and has a Browser line of its own instead of the browser in this one; Claude Code is
/// not given Malachite's `read_file` (it reads with its own Read), so a route through it is a gap to it.
pub(crate) fn told(caps: &ResolvedCapabilities, provider: &ProviderId) -> Option<String> {
    let external = *provider == ProviderId::ClaudeCode;
    let browser_line = !external && caps.get(Capability::Browser).is_none_or(|i| i.resolution.is_malachite());
    let mut caps = caps.clone();
    if browser_line {
        caps.items.retain(|i| i.cap != Capability::Browser);
    }
    for item in &mut caps.items {
        let Resolution::Malachite { tool, .. } = &mut item.resolution else { continue };
        if !external && tool == "run_command" {
            *tool = "bash".to_string();
        }
        if external && tool == "read_file" {
            item.resolution = Resolution::Unavailable { fix: None };
        }
    }
    let line = caps.prompt_line(external);
    let line = line.trim().trim_start_matches('-').trim();
    let lines: Vec<&str> = [line, if browser_line { BROWSER_LINE } else { "" }].into_iter().filter(|l| !l.is_empty()).collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// What an answer was asked for: when any of it changes, the daemon is asked again.
#[derive(Clone, Debug, PartialEq)]
struct Asked {
    provider: ProviderId,
    model: String,
    /// The agent's own spawn switch (the daemon resolves spawning per agent).
    spawn: Option<bool>,
    revision: u64,
    estimated: bool,
}

impl Asked {
    fn of(a: &AgentInfo, s: &AppStore) -> Asked {
        Asked {
            provider: a.spec.provider.clone(),
            model: a.spec.model.clone(),
            spawn: a.spec.tuning.spawn,
            revision: s.capability_revision(),
            estimated: s.capabilities_estimated(),
        }
    }

    /// [`Asked::of`] would be equal (without allocating: the store notifies often).
    fn matches(&self, a: &AgentInfo, s: &AppStore) -> bool {
        self.provider == a.spec.provider
            && self.model == a.spec.model
            && self.spawn == a.spec.tuning.spawn
            && self.revision == s.capability_revision()
            && self.estimated == s.capabilities_estimated()
    }
}

/// The Capabilities block of one agent's inspector (between Soul and Performance).
pub struct CapabilitiesPanel {
    agent: AgentId,
    /// What the shown answer (or the one on its way) was asked for; `None`: ask at the next chance.
    asked: Option<Asked>,
    /// Bumped per question: an answer to an older one is dropped.
    ask: u64,
    loading: bool,
    answer: Option<AgentCapabilities>,
    open: bool,
    _watch: Subscription,
}

impl CapabilitiesPanel {
    pub fn new(agent: AgentId, cx: &mut Context<Self>) -> Self {
        let store = AppStore::global(cx);
        let watch = cx.observe(&store, |this, _, cx| this.refresh(cx));
        let mut this = Self { agent, asked: None, ask: 0, loading: false, answer: None, open: OPEN.get(), _watch: watch };
        this.refresh(cx);
        this
    }

    /// The last answer: the daemon's, or the store's estimate (`estimated`). `None` before the first one.
    pub fn answer(&self) -> Option<&AgentCapabilities> { self.answer.as_ref() }

    /// A question is out.
    pub fn is_loading(&self) -> bool { self.loading }

    /// One row per capability is shown (else the strip of badges).
    pub fn is_open(&self) -> bool { self.open }

    /// Show the rows (`true`) or the strip. The next agent's panel opens the same way.
    pub fn set_open(&mut self, open: bool, cx: &mut Context<Self>) {
        OPEN.set(open);
        if self.open != open {
            self.open = open;
            cx.notify();
        }
    }

    /// What the agent is told about its model, as shown: the prompt line, or why there is none.
    pub fn told_text(&self, cx: &App) -> Option<String> {
        let answer = self.answer.as_ref()?;
        let s = AppStore::global(cx).read(cx);
        let a = s.agents.get(&self.agent)?;
        if answer.estimated && s.capabilities_estimated() {
            return Some("Nothing: this mlcd does not tell agents what their model can do. Update mlcd.".into());
        }
        told(answer, &a.spec.provider)
    }

    /// Ask the daemon again when what the answer depends on changed. Cheap when nothing did.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        let store = AppStore::global(cx);
        let key = {
            let s = store.read(cx);
            let Some(a) = s.agents.get(&self.agent) else { return };
            if !s.connection.is_connected() && self.answer.is_some() {
                // Keep the last answer while mlcd is away; ask again once it is back.
                self.asked = None;
                return;
            }
            if self.asked.as_ref().is_some_and(|k| k.matches(a, s)) {
                return;
            }
            Asked::of(a, s)
        };
        self.asked = Some(key);
        self.ask = self.ask.wrapping_add(1);
        let ask = self.ask;
        self.loading = true;
        let agent = self.agent;
        let task = store.update(cx, |s, cx| s.resolve_for_agent(agent, cx));
        cx.spawn(async move |this, cx| {
            let answer = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.ask != ask {
                    return;
                }
                this.loading = false;
                this.answer = answer;
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The compact square (strip) or row badge of one capability.
    fn badge(item: &ResolvedCap, chip: &CapChip) -> CapBadge {
        let mut b = CapBadge::new(chip.slug, kit_state(chip.state)).label(chip.label);
        if let Some(tool) = badge_tool(item) {
            b = b.tool(tool.to_string());
        }
        if let Some(note) = &chip.note {
            b = b.note(note.clone());
        }
        b
    }

    /// Folded: the badges by group, the summary as their accessible name.
    fn strip(caps: &ResolvedCapabilities, cx: &App) -> AnyElement {
        let t = cx.theme();
        let groups = CapGroup::ALL.into_iter().filter_map(|g| {
            let items: Vec<&ResolvedCap> = Capability::ALL.into_iter().filter(|c| c.group() == g).filter_map(|c| caps.get(c)).collect();
            (!items.is_empty()).then(|| {
                row()
                    .flex_none()
                    .gap(px(4.))
                    .child(div().mr(px(2.)).text_color(t.colors.text_muted).child(g.label()))
                    .children(items.into_iter().map(|item| Self::badge(item, &CapChip::of(item)).compact(true)))
            })
        });
        div()
            .id("caps-strip")
            .role(Role::Group)
            .aria_label(format!("Capabilities. {}", summary(caps)))
            .debug_selector(|| "caps-strip".into())
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(px(14.))
            .gap_y(px(6.))
            .children(groups)
            .into_any_element()
    }

    /// Open: one row per capability. A gap a setting closes gets a way to Settings.
    fn rows(caps: &ResolvedCapabilities, cx: &App) -> AnyElement {
        let t = cx.theme();
        let c = &t.colors;
        let items = Capability::ALL.into_iter().filter_map(|cap| caps.get(cap)).enumerate().map(|(ix, item)| {
            let chip = CapChip::of(item);
            let slug = chip.slug;
            let state = chip.state;
            let color = match state {
                CapState::Unavailable => c.text_muted,
                s => kit_state(s).color(cx),
            };
            let page = chip.fix.as_deref().and_then(fix_page);
            let fix = page.map(|page| {
                div().flex_none().debug_selector(move || format!("cap-fix-{slug}")).child(
                    Button::ghost(ElementId::NamedInteger("cap-fix".into(), ix as u64), "Open Settings")
                        .size(ButtonSize::Xs)
                        .icon(icons::GEAR)
                        .tooltip(format!("Open Settings, then {page}"))
                        .on_click(|ev: &ClickEvent, w, cx| open_settings(ev, w, cx)),
                )
            });
            div()
                .id(ElementId::NamedInteger("cap-row".into(), ix as u64))
                .role(Role::ListItem)
                .aria_label(chip.detail.clone())
                .debug_selector(move || format!("cap-row-{slug}"))
                .flex()
                .flex_col()
                .min_w_0()
                .gap(px(1.))
                .py(px(3.))
                .child(
                    row()
                        .gap(px(ROW_GAP))
                        .child(Self::badge(item, &chip).compact(true).size(px(ROW_BADGE)).tooltip(false))
                        .child(div().flex_1().min_w_0().truncate().text_color(c.text).child(chip.label))
                        .child(
                            div()
                                .flex_none()
                                .text_color(color)
                                .font_weight(FontWeight::MEDIUM)
                                .debug_selector(move || format!("cap-state-{slug}-{}", state.slug()))
                                .child(state_text(&chip)),
                        ),
                )
                .child(
                    row()
                        .items_start()
                        .gap(px(6.))
                        .pl(px(ROW_BADGE + ROW_GAP))
                        .child(div().flex_1().min_w_0().text_color(c.text_muted).line_height(t.metrics.text_xs + px(6.)).child(reason(&chip)))
                        .children(fix),
                )
        });
        div()
            .id("caps-rows")
            .role(Role::List)
            .aria_label("Capabilities")
            .debug_selector(|| "caps-rows".into())
            .flex()
            .flex_col()
            .min_w_0()
            .children(items)
            .into_any_element()
    }
}

/// Open Settings where a fix is. Chat cannot name the app's pages: the store's one route into Settings is the
/// Providers surface (Settings opens on Providers & subscriptions, a click away from the page the fix names).
fn open_settings(ev: &ClickEvent, window: &mut Window, cx: &mut App) { show_menu(Surface::Providers, ev.position(), window, cx) }

impl Render for CapabilitiesPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = AppStore::global(cx);
        let (daemon_cannot, exists) = {
            let s = store.read(cx);
            (s.capabilities_estimated(), s.agents.contains_key(&self.agent))
        };
        if !exists {
            return div().into_any_element();
        }
        let t = cx.theme();
        let c = &t.colors;
        let id = self.agent;
        let has_items = self.answer.as_ref().is_some_and(|a| !a.items.is_empty());
        let estimated = self.answer.as_ref().is_some_and(|a| a.estimated).then(|| {
            let why: SharedString = if daemon_cannot {
                "This mlcd cannot say what the agent can do: worked out here from the model's facts. Update mlcd for the exact answer."
            } else {
                "mlcd did not answer: worked out here from the model's facts."
            }
            .into();
            div()
                .id("caps-estimated")
                .debug_selector(|| "caps-estimated".into())
                .flex_none()
                .px(px(6.))
                .rounded(t.metrics.radius_sm)
                .border_1()
                .border_color(c.border)
                .text_color(c.text_muted)
                .child("estimated")
                .tooltip(Tooltip::text(why))
        });
        let open = self.open;
        let heading = row()
            .gap(px(8.))
            .child(div().flex_none().font_weight(FontWeight::SEMIBOLD).text_color(c.text).child("Capabilities"))
            .children(estimated)
            .child(div().flex_1())
            .when(has_items, |d| {
                d.child(
                    div().flex_none().debug_selector(|| "caps-toggle".into()).child(
                        Button::ghost(SharedString::from(format!("caps-toggle-{id}")), if open { "Less" } else { "Details" })
                            .size(ButtonSize::Sm)
                            .icon_end(if open { icons::CARET_UP } else { icons::CARET_DOWN })
                            .tooltip(if open { "Show the badges only" } else { "Show who does each one and what the agent is told" })
                            .on_click(cx.listener(|this, _, _, cx| {
                                let open = !this.open;
                                this.set_open(open, cx);
                            })),
                    ),
                )
            });
        let quiet = |text: &'static str, selector: &'static str| div().text_color(c.text_muted).debug_selector(move || selector.into()).child(text);
        let body: AnyElement = match &self.answer {
            None if self.loading => quiet("Checking what it can do…", "caps-loading").into_any_element(),
            None => quiet("Not known: mlcd did not say", "caps-unknown").into_any_element(),
            Some(a) if a.items.is_empty() => quiet("Nothing is known about this model yet", "caps-unknown").into_any_element(),
            Some(a) if !open => Self::strip(a, cx),
            Some(a) => {
                let told = self.told_text(cx);
                column()
                    .gap(px(8.))
                    .child(Self::rows(a, cx))
                    .when_some(told, |d, told| {
                        d.child(
                            column()
                                .gap(px(2.))
                                .debug_selector(|| "caps-told".into())
                                .child(div().text_color(c.text_muted).child("What the agent is told"))
                                .children(told.lines().map(|line| {
                                    div()
                                        .min_w_0()
                                        .font_family(t.fonts.mono.clone())
                                        .text_color(c.text_muted)
                                        .line_height(t.metrics.text_xs + px(6.))
                                        .child(line.to_string())
                                })),
                        )
                    })
                    .into_any_element()
            }
        };
        column()
            .gap(px(8.))
            .text_size(t.metrics.text_xs)
            .debug_selector(|| "caps-panel".into())
            .child(heading)
            .child(body)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::capability::{FactSource, HarnessServices, HelperModel, NativeFact, fixes, resolve};
    use mlc_protocol::reasoning::ModelCaps;

    fn services() -> HarnessServices {
        HarnessServices {
            web_search: Some("Brave Search".into()),
            web_fetch: true,
            vision_helper: Some(HelperModel::new(ProviderId::Hosted("google-vertex".into()), "gemini-3.5-flash").with_label("Gemini 3.5 Flash (Google Vertex)")),
            file_text: true,
            ..HarnessServices::default()
        }
    }

    fn text_only() -> ModelCaps {
        ModelCaps { tools: Some(true), input_modalities: vec!["text".into()], output_modalities: vec!["text".into()], ..Default::default() }
    }

    fn chip(r: &ResolvedCapabilities, c: Capability) -> CapChip { CapChip::of(r.get(c).unwrap()) }

    #[test]
    fn rows_say_who_does_it_and_why() {
        let r = resolve(&ProviderId::OpenRouter, &text_only(), &services());
        let search = chip(&r, Capability::WebSearch);
        assert_eq!((state_text(&search), reason(&search)), ("Malachite · web_search".to_string(), "Brave Search".to_string()));
        let image = chip(&r, Capability::ImageIn);
        assert_eq!(state_text(&image), "Malachite · read_file");
        assert_eq!(reason(&image), "Gemini 3.5 Flash (Google Vertex) (vision helper)");
        let fetch = chip(&r, Capability::WebFetch);
        assert_eq!(reason(&fetch), "Malachite fills the gap with a tool", "no via: what the state means");
        let audio = chip(&r, Capability::AudioIn);
        assert_eq!((state_text(&audio), reason(&audio)), ("Unavailable".to_string(), fixes::AUDIO_HELPER.to_string()));
        let speech = chip(&r, Capability::AudioOut);
        assert_eq!(reason(&speech), "Neither the model nor Malachite does it");
        let tools = chip(&r, Capability::Tools);
        assert_eq!((state_text(&tools), reason(&tools)), ("Native".to_string(), "The model does it itself".to_string()));

        let mut cc = ModelCaps { vision: true, ..Default::default() };
        cc.native.set(Capability::WebSearch, NativeFact::yes(FactSource::Backend).with_via("WebSearch"));
        let r = resolve(&ProviderId::ClaudeCode, &cc, &services());
        let item = r.get(Capability::WebSearch).unwrap();
        assert_eq!(badge_tool(item), Some("WebSearch"), "a native backend tool is named in the badge");
        assert_eq!(reason(&CapChip::of(item)), "Uses its own WebSearch tool");
        assert_eq!(badge_tool(r.get(Capability::ImageIn).unwrap()), None);
        assert_eq!(badge_tool(r.get(Capability::FileIn).unwrap()), Some("read_file"));
    }

    #[test]
    fn fixes_point_at_their_settings_page() {
        assert_eq!(fix_page(fixes::SEARCH_KEY).as_deref(), Some("Keys"));
        assert_eq!(fix_page(fixes::VISION_HELPER).as_deref(), Some("Models"));
        assert_eq!(fix_page(fixes::AUDIO_HELPER).as_deref(), Some("Models"));
        assert_eq!(fix_page(fixes::FILE_TEXT).as_deref(), Some("Models"));
        assert_eq!(fix_page(fixes::ALLOW_SPAWNING).as_deref(), Some("Agents"));
        assert_eq!(fix_page(fixes::IMAGE_MODEL_KEY).as_deref(), Some("Keys"));
        assert_eq!(fix_page(fixes::NO_TOOLS), None, "no setting gives a model tools");
        assert_eq!(fix_page("Turn it on in Settings → Layout."), Some("Layout".into()));
        assert_eq!(fix_page("Settings → "), None);
        assert_eq!(fix_page("Ask the keyholder"), None, "a word that only starts with key is not a key");
        assert_eq!(fix_page(""), None);
    }

    #[test]
    fn the_told_line_drops_its_dash_and_names_claude_codes_own_tools() {
        let browsing = HarnessServices { browser: true, ..services() };
        let r = resolve(&ProviderId::OpenRouter, &text_only(), &browsing);
        let told_chat = told(&r, &ProviderId::OpenRouter).unwrap();
        let lines: Vec<&str> = told_chat.lines().collect();
        assert!(lines[0].starts_with("Can: see images, read PDFs (read_file)"), "{told_chat}");
        assert!(lines[0].contains("web_search, Brave Search"), "{told_chat}");
        assert!(!lines[0].contains("browser"), "the chat loop has a Browser line of its own: {told_chat}");
        assert_eq!(lines[1..], [BROWSER_LINE]);
        assert_eq!(told(&ResolvedCapabilities::default(), &ProviderId::OpenRouter).as_deref(), Some(BROWSER_LINE), "nothing known: only the Browser line");
        let mut no_tools = text_only();
        no_tools.tools = Some(false);
        let line = told(&resolve(&ProviderId::OpenRouter, &no_tools, &services()), &ProviderId::OpenRouter).unwrap();
        assert!(line.starts_with("You have no tools"), "{line}");

        // Claude Code: its own Read and Bash, Malachite's tools over MCP, and no Malachite `read_file`.
        let mut cc = text_only();
        cc.native.set(Capability::FileIn, NativeFact::yes(FactSource::Backend).with_via("Read"));
        let r = resolve(&ProviderId::ClaudeCode, &cc, &browsing);
        assert!(r.get(Capability::ImageIn).unwrap().resolution.is_malachite(), "the resolver routes images through read_file");
        let line = told(&r, &ProviderId::ClaudeCode).unwrap();
        assert!(!line.contains('\n'), "no Browser line for Claude Code: {line}");
        assert!(line.contains("read PDFs (Read)"), "{line}");
        assert!(line.contains("search the web"), "{line}");
        assert!(line.contains("use a browser (Bash)"), "{line}");
        assert!(line.contains("Cannot: see images"), "it is not given read_file: {line}");
        assert!(!line.contains("read_file"), "{line}");
    }

    #[test]
    fn states_map_one_to_one() {
        for (s, k) in CapState::ALL.into_iter().zip(mlc_ui_kit::CapState::ALL) {
            assert_eq!(kit_state(s), k);
            assert_eq!((s.word(), s.slug()), (k.word(), k.slug()));
        }
    }
}
