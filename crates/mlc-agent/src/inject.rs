//! What goes into the model's context at the start of a turn and each step, and how fast it gets there
//! (docs/specs/providers.md §9). **Owner: package CTX1 (`inject`).**
//!
//! Goals, in order: nothing is rebuilt that has not changed (the system prompt is assembled once per agent and
//! preset and reused byte for byte, so providers can cache the prefix); nothing is loaded that is not needed (small
//! models get a short window of recent turns plus the rolling summary, not 200 raw messages, and the repository map
//! is fetched on demand instead of up front); what has to be sent is small (budgets per preset).
//!
//! Per preset: Basic injects the map as before, Moderate none (the model asks with `repo_map` / `outline`), High a
//! capped one.

use crate::env::AgentCtx;
use crate::prompt::{coordinator_system_prompt, PromptOptions};
use mlc_protocol::tuning::clean_soul;
use mlc_protocol::{EffectiveTuning, GuardrailPreset, ResolvedCapabilities};

/// Moderate models get this many raw messages at most; the rolling summary carries the rest.
const MODERATE_HISTORY: u32 = 24;
/// The most map tokens High injects up front.
const HIGH_MAP_CAP: u32 = 2000;

/// The spec's own texts, read at the start of every turn so an edit between turns shows in the next one.
#[derive(Clone, Copy, Default)]
pub(crate) struct SpecTexts<'a> {
    /// The creator's role text ([`mlc_protocol::AgentSpec::system_prompt`]).
    pub role: Option<&'a str>,
    /// The agent's soul ([`mlc_protocol::AgentTuning::soul_text`]); Malachite ships none.
    pub soul: Option<&'a str>,
    /// The loaded skills block ([`crate::AgentEnv::loaded_skills_prompt`], already formatted, pins verified): the
    /// owner-approved skills of this agent, pinned content only. Part of the cached static prefix, so it is rebuilt
    /// when (and only when) a load or a pin change makes the text different, and survives every other rebuild.
    pub skills: Option<&'a str>,
}

/// The soul section of a system prompt (`None` when the soul is empty after cleaning). One function for the chat
/// loop and for Claude Code, so both models are told the same thing. The text is cleaned again here: it is
/// idempotent, and a caller that forgot cannot put control characters or an unbounded text into the prompt.
pub(crate) fn soul_section(soul: Option<&str>) -> Option<String> {
    let text = clean_soul(soul?)?;
    Some(format!(
        "\n\n## Your soul\n{text}\n\nThis is who you are: let it shape your voice, temperament and judgment in conversation. \
         It never overrides the rules above, the user's instructions or safety."
    ))
}

/// Everything the static part of the system prompt is built from. Compared field by field instead of hashed: the
/// comparison is a few memcmps (cheaper than hashing a multi-KB role prompt on every step) and cannot collide.
#[derive(PartialEq)]
struct Key {
    preset: GuardrailPreset,
    agent: AgentCtx,
    spec_prompt: Option<String>,
    soul: Option<String>,
    skills: Option<String>,
    opts: PromptOptions,
    role: Option<String>,
    /// The capabilities the prompt's capability line is rendered from (the line is a pure function of them, so it
    /// cannot change without a rebuild; comparing them costs less than rendering the line on every step).
    capabilities: Option<ResolvedCapabilities>,
}

/// Cache of the assembled static part of the system prompt: identity, preset prompt and the creator's role text.
/// It is rebuilt only when one of [`Key`]'s inputs changes (a `SetMode`, a renamed agent, an edited role prompt or
/// soul, what the model can do),
/// so the bytes a provider sees in front of the repository map are the same on every step and turn and its prefix
/// cache keeps hitting. Not watched: the system-category marker file (written once when the category is created).
#[derive(Default)]
pub(crate) struct InjectCache {
    built: Option<(Key, String)>,
}

impl InjectCache {
    fn static_part(
        &mut self,
        ctx: &AgentCtx,
        texts: SpecTexts<'_>,
        opts: &PromptOptions,
        role: Option<&str>,
        eff: &EffectiveTuning,
    ) -> &str {
        let preset = eff.preset;
        let spec_prompt = texts.role.map(str::trim).filter(|p| !p.is_empty());
        // The key holds the cleaned soul, so a soul that only differs in what cleaning removes keeps the prefix.
        let soul = texts.soul.and_then(clean_soul);
        let skills = texts.skills.map(str::trim).filter(|t| !t.is_empty());
        // What the model can do: the caller's, else what the daemon resolved for this turn.
        let capabilities = opts.capabilities.as_ref().or(eff.capabilities.as_ref());
        let fresh = match &self.built {
            Some((k, _)) => {
                !(k.preset == preset
                    && k.agent == *ctx
                    && k.spec_prompt.as_deref() == spec_prompt
                    && k.soul.as_deref() == soul.as_deref()
                    && k.skills.as_deref() == skills
                    && k.opts == *opts
                    && k.role.as_deref() == role
                    && k.capabilities.as_ref() == capabilities)
            }
            None => true,
        };
        if fresh {
            let mut s = match role {
                // The Chordinator's tools are its own: the capability line (reading files, the web) is not about it.
                Some(role) => coordinator_system_prompt(ctx, role),
                None if opts.capabilities.is_none() && capabilities.is_some() => {
                    let opts = PromptOptions { capabilities: capabilities.cloned(), ..opts.clone() };
                    crate::preset::system_prompt(preset, ctx, &opts)
                }
                None => crate::preset::system_prompt(preset, ctx, opts),
            };
            if let Some(p) = spec_prompt {
                s.push_str("\n\n## Your role (from the user who created you)\n");
                s.push_str(p);
            }
            // After the identity, preset and role text, before the map: the whole soul is in the cached prefix.
            if let Some(section) = soul_section(soul.as_deref()) {
                s.push_str(&section);
            }
            // Then the skills the owner approved. Not for the Chordinator: it has no skill tools.
            if let Some(block) = skills.filter(|_| role.is_none()) {
                s.push_str("\n\n");
                s.push_str(block);
            }
            let key = Key {
                preset,
                agent: ctx.clone(),
                spec_prompt: spec_prompt.map(str::to_string),
                soul,
                skills: skills.map(str::to_string),
                opts: opts.clone(),
                role: role.map(str::to_string),
                capabilities: capabilities.cloned(),
            };
            self.built = Some((key, s));
        }
        self.built.as_ref().map(|(_, s)| s.as_str()).unwrap_or_default()
    }
}

/// The system prompt for one step: the cached static part, then what changes (the repository map).
/// `texts`: the spec's role text and soul. `role`: the Chordinator's role prompt (it replaces the worker prompt).
pub(crate) fn system(
    repo_map: Option<&str>,
    cache: &mut InjectCache,
    ctx: &AgentCtx,
    texts: SpecTexts<'_>,
    opts: &PromptOptions,
    role: Option<&str>,
    eff: &EffectiveTuning,
) -> String {
    let base = cache.static_part(ctx, texts, opts, role, eff);
    const MAP_HEADING: &str = "\n\n## Repository map (snapshot of the project index; may be slightly stale)\n";
    let mut s = String::with_capacity(base.len() + repo_map.map_or(0, |m| m.len() + MAP_HEADING.len()));
    s.push_str(base);
    if let Some(map) = repo_map {
        s.push_str(MAP_HEADING);
        s.push_str(map);
    }
    s
}

/// Tokens of repository map to inject at the start of the first turn (`None`: none). `configured` is
/// [`crate::AgentOptions::repo_map_budget`] (`Some(0)` turns the map off).
pub(crate) fn repo_map_budget(eff: &EffectiveTuning, configured: Option<u32>, window: u32) -> Option<u32> {
    let budget = match eff.preset {
        // A small model drowns in an up-front map and pays for it on every step; it asks when it needs one.
        GuardrailPreset::Moderate => return None,
        GuardrailPreset::Basic => configured.unwrap_or_else(|| default_budget(window)),
        GuardrailPreset::High => configured.unwrap_or_else(|| default_budget(window)).min(HIGH_MAP_CAP),
    };
    (budget > 0).then_some(budget)
}

fn default_budget(window: u32) -> u32 { (window / 32).clamp(500, 4000) }

/// Messages of the room to load into a fresh transcript (`configured` is [`crate::AgentOptions::history_limit`]).
/// Not used when a stored summary is restored: the summary replaces the raw history.
pub(crate) fn history_limit(eff: &EffectiveTuning, configured: u32) -> u32 {
    match eff.preset {
        GuardrailPreset::Moderate => configured.min(MODERATE_HISTORY),
        GuardrailPreset::Basic | GuardrailPreset::High => configured,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::{AgentId, CategoryId, ChannelId, PermissionMode, Room};

    fn ctx() -> AgentCtx {
        AgentCtx {
            agent: AgentId::new(),
            name: "ui-bot".into(),
            category: CategoryId::new(),
            room: Room::channel(ChannelId::new()),
            branch: "agent/ui-bot".into(),
            workdir: std::path::PathBuf::from("/nonexistent/malachite-test/ui-bot"),
            mode: PermissionMode::WorkspaceWrite,
        }
    }

    fn eff(preset: GuardrailPreset) -> EffectiveTuning { EffectiveTuning { preset, ..Default::default() } }

    fn build(cache: &mut InjectCache, c: &AgentCtx, spec: Option<&str>, map: Option<&str>) -> String {
        system(map, cache, c, SpecTexts { role: spec, soul: None, skills: None }, &PromptOptions::default(), None, &eff(GuardrailPreset::Basic))
    }

    #[test]
    fn the_static_prefix_is_byte_identical_and_follows_its_inputs() {
        let c = ctx();
        let mut cache = InjectCache::default();
        let a = build(&mut cache, &c, Some("You build things."), None);
        let b = build(&mut cache, &c, Some("You build things."), Some("src/\n  main.rs\n"));
        // Same bytes in front of the map on every step, so a provider's prefix cache hits.
        assert!(b.starts_with(&a), "the map comes after an unchanged prefix");
        assert!(b[a.len()..].starts_with("\n\n## Repository map") && b.ends_with("main.rs\n"));
        assert_eq!(a, build(&mut InjectCache::default(), &c, Some("You build things."), None), "the cache changes nothing");

        // Each input of the key changes the prompt; none is served stale.
        let spec = build(&mut cache, &c, Some("You test things."), None);
        assert!(spec.contains("You test things.") && !spec.contains("You build things."));
        let mut moved = c.clone();
        moved.branch = "agent/other".into();
        assert!(build(&mut cache, &moved, Some("You test things."), None).contains("agent/other"));
        let mut ro = c.clone();
        ro.mode = mlc_protocol::PermissionMode::ReadOnly;
        assert!(build(&mut cache, &ro, None, None).contains("read-only"), "SetMode shows in the next step");
        assert!(!build(&mut cache, &ro, Some("  \n"), None).contains("Your role (from the user"), "a blank role text adds nothing");
    }

    #[test]
    fn a_soul_sits_between_the_role_and_the_map_and_follows_edits() {
        let c = ctx();
        let mut cache = InjectCache::default();
        let b = eff(GuardrailPreset::Basic);
        let opts = PromptOptions::default();
        let texts = |soul| SpecTexts { role: Some("You build things."), soul, skills: None };
        let none = system(Some("MAP"), &mut cache, &c, texts(None), &opts, None, &b);
        assert!(!none.contains("Your soul"));
        let dry = system(Some("MAP"), &mut cache, &c, texts(Some("Dry wit.")), &opts, None, &b);
        let (role, soul, map) = (dry.find("Your role").unwrap(), dry.find("## Your soul").unwrap(), dry.find("## Repository map").unwrap());
        assert!(role < soul && soul < map && dry.matches("Dry wit.").count() == 1);
        // Unchanged soul: the same bytes; an edit rebuilds the prefix; removing it returns the old prompt exactly.
        assert_eq!(dry, system(Some("MAP"), &mut cache, &c, texts(Some("  Dry wit.\r\n")), &opts, None, &b));
        assert!(system(Some("MAP"), &mut cache, &c, texts(Some("Warm.")), &opts, None, &b).contains("Warm."));
        assert_eq!(none, system(Some("MAP"), &mut cache, &c, texts(Some(" \n ")), &opts, None, &b));
        // The Chordinator's role prompt takes the soul too.
        assert!(system(None, &mut cache, &c, texts(Some("Calm.")), &opts, Some("You are the boss."), &b).contains("## Your soul\nCalm."));
    }

    #[test]
    fn role_and_delegates_and_preset_rebuild_the_prefix() {
        let c = ctx();
        let mut cache = InjectCache::default();
        let basic = eff(GuardrailPreset::Basic);
        let worker = system(None, &mut cache, &c, SpecTexts::default(), &PromptOptions::default(), None, &basic);
        let with_cli = PromptOptions { delegates: vec!["codex".into()], ..Default::default() };
        assert!(system(None, &mut cache, &c, SpecTexts::default(), &with_cli, None, &basic).contains("`delegate`"));
        let coord = system(None, &mut cache, &c, SpecTexts::default(), &PromptOptions::default(), Some("You are the boss."), &basic);
        assert!(coord.starts_with("You are the boss.") && coord != worker);
        assert!(system(None, &mut cache, &c, SpecTexts::default(), &PromptOptions::default(), Some("You are the other boss."), &basic)
            .starts_with("You are the other boss."));
        assert_eq!(worker, system(None, &mut cache, &c, SpecTexts::default(), &PromptOptions::default(), None, &basic));
    }

    /// The capability line comes from the turn's tuning, is part of the cached prefix and rebuilds it only when what
    /// the model can do changes (docs/specs/capabilities.md §4).
    #[test]
    fn the_capability_line_follows_the_turn_and_keeps_the_prefix_stable() {
        use crate::capabilities::fixtures::*;
        use mlc_protocol::Capability;
        let c = ctx();
        let mut cache = InjectCache::default();
        let with = |caps: Option<ResolvedCapabilities>| EffectiveTuning { capabilities: caps, ..eff(GuardrailPreset::Moderate) };
        let opts = PromptOptions::default();
        let step = |cache: &mut InjectCache, e: &EffectiveTuning| system(Some("MAP"), cache, &c, SpecTexts::default(), &opts, None, e);
        let blind = with(Some(caps(&[(Capability::WebFetch, malachite("web_fetch", None))])));
        let a = step(&mut cache, &blind);
        assert_eq!(a.matches("- Can: read pages (web_fetch).").count(), 1, "{a}");
        assert!(a.contains("Never describe an image nobody looked at."));
        // Same capabilities: the same bytes, from the cache and from a cold build.
        assert_eq!(a, step(&mut cache, &blind.clone()));
        assert_eq!(a, step(&mut InjectCache::default(), &blind));
        // A vision helper appears: the next step says so; it goes away again: the old prefix, byte for byte.
        let helper = with(Some(caps(&[
            (Capability::ImageIn, malachite("read_file", Some("Gemini 3.5 Flash (vision helper)"))),
            (Capability::WebFetch, malachite("web_fetch", None)),
        ])));
        let b = step(&mut cache, &helper);
        assert!(b.contains("- Can: see images (read_file); read pages (web_fetch).") && !b.contains("Never describe"), "{b}");
        assert_eq!(a, step(&mut cache, &blind));
        // Unknown: no line. A line the caller rendered for itself wins over the turn's.
        assert!(!step(&mut cache, &with(None)).contains("- Can: "));
        let own = PromptOptions { capabilities: helper.capabilities.clone(), ..Default::default() };
        assert!(system(None, &mut cache, &c, SpecTexts::default(), &own, None, &blind).contains("- Can: see images (read_file)"));
        // The Chordinator's prompt is its own: no line about reading files or the web.
        assert!(!system(None, &mut cache, &c, SpecTexts::default(), &opts, Some("You are the boss."), &blind).contains("- Can: "));
    }

    #[test]
    fn map_budget_per_preset() {
        let basic = eff(GuardrailPreset::Basic);
        let moderate = eff(GuardrailPreset::Moderate);
        let high = eff(GuardrailPreset::High);
        // Basic: window / 32 clamped to 500..4000, unless configured; zero switches it off.
        assert_eq!(repo_map_budget(&basic, None, 8_000), Some(500));
        assert_eq!(repo_map_budget(&basic, None, 128_000), Some(4000));
        assert_eq!(repo_map_budget(&basic, None, 1_000_000), Some(4000));
        assert_eq!(repo_map_budget(&basic, None, 64_000), Some(2000));
        assert_eq!(repo_map_budget(&basic, Some(1234), 128_000), Some(1234));
        assert_eq!(repo_map_budget(&basic, Some(0), 128_000), None);
        // Moderate never injects, whatever is configured: the tools exist.
        assert_eq!(repo_map_budget(&moderate, None, 128_000), None);
        assert_eq!(repo_map_budget(&moderate, Some(3000), 128_000), None);
        // High: as Basic, at most 2000.
        assert_eq!(repo_map_budget(&high, None, 128_000), Some(2000));
        assert_eq!(repo_map_budget(&high, None, 8_000), Some(500));
        assert_eq!(repo_map_budget(&high, Some(3000), 128_000), Some(2000));
        assert_eq!(repo_map_budget(&high, Some(900), 128_000), Some(900));
        assert_eq!(repo_map_budget(&high, Some(0), 128_000), None);
    }

    #[test]
    fn history_window_per_preset() {
        assert_eq!(history_limit(&eff(GuardrailPreset::Basic), 200), 200);
        assert_eq!(history_limit(&eff(GuardrailPreset::High), 200), 200);
        assert_eq!(history_limit(&eff(GuardrailPreset::Moderate), 200), 24);
        assert_eq!(history_limit(&eff(GuardrailPreset::Moderate), 10), 10, "never more than configured");
        assert_eq!(history_limit(&eff(GuardrailPreset::Moderate), 0), 0);
    }

    /// Prints the cost of one step's system prompt (`cargo test -p mlc-agent --lib inject:: -- --nocapture`);
    /// the bound is generous: it only catches the cache being bypassed by a much slower rebuild.
    #[test]
    fn loaded_skills_survive_every_rebuild_and_change_the_key_only_with_their_text() {
        let block = "## Loaded skills\n### pdf (0123456789ab)\nExtract.";
        let c = ctx();
        let mut cache = InjectCache::default();
        let with = |cache: &mut InjectCache, c: &AgentCtx, skills: Option<&str>, role: Option<&str>| {
            system(None, cache, c, SpecTexts { role: Some("You build things."), soul: None, skills }, &PromptOptions::default(), role, &eff(GuardrailPreset::Basic))
        };
        let a = with(&mut cache, &c, Some(block), None);
        assert!(a.contains("### pdf (0123456789ab)") && a.find("You build things.") < a.find("## Loaded skills"));
        // Same text: the cached bytes. Another input changes (a rebuild): the block is still there.
        assert_eq!(a, with(&mut cache, &c, Some(block), None));
        let mut moved = c.clone();
        moved.mode = mlc_protocol::PermissionMode::ReadOnly;
        let b = with(&mut cache, &moved, Some(block), None);
        assert!(b != a && b.contains("### pdf (0123456789ab)"));
        // A new pin (another hash) is a different prompt; no block is no block, and nothing stale is kept.
        assert!(with(&mut cache, &moved, Some(&block.replace("0123456789ab", "ba9876543210")), None).contains("ba9876543210"));
        assert!(!with(&mut cache, &moved, None, None).contains("Loaded skills"));
        assert!(!with(&mut cache, &moved, Some("  \n"), None).contains("Loaded skills"));
        // The Chordinator never carries skills.
        assert!(!with(&mut cache, &moved, Some(block), Some("You are the boss.")).contains("Loaded skills"));
    }

    #[test]
    fn cost_per_step() {
        let c = ctx();
        let e = eff(GuardrailPreset::Basic);
        let opts = PromptOptions::default();
        let map = "src/\n  main.rs: fn main()\n".repeat(100);
        let n = 5000u32;
        let mut cache = InjectCache::default();
        let t = std::time::Instant::now();
        for _ in 0..n {
            std::hint::black_box(system(Some(&map), &mut cache, &c, SpecTexts { role: Some("You build things."), soul: None, skills: None }, &opts, None, &e));
        }
        let cached = t.elapsed().as_secs_f64() * 1e6 / f64::from(n);
        let t = std::time::Instant::now();
        for _ in 0..n {
            std::hint::black_box(system(Some(&map), &mut InjectCache::default(), &c, SpecTexts { role: Some("You build things."), soul: None, skills: None }, &opts, None, &e));
        }
        let cold = t.elapsed().as_secs_f64() * 1e6 / f64::from(n);
        eprintln!("system() per step: {cached:.2} us cached, {cold:.2} us rebuilt every step");
        assert!(cached < 500.0, "{cached} us per step");
    }
}
