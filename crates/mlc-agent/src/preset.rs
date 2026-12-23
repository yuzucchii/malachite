//! The system prompt per guardrail preset (docs/specs/providers.md §7). **Owner: package GR1 (`preset-prompts`);
//! the harness guide of the High preset is written by GR2 as `prompts/high/*.md`.**
//!
//! * Every preset, chat loop and Claude Code: the owner's core rule (`@@core` of `prompts/method.md`: no hacky
//!   solutions), right after the identity and before everything else.
//! * Every preset: the working method of `prompts/method.md` next (understand, look first, plan,
//!   small checked steps, debug from evidence, claim only what was seen, stop at the right time; habits; how to talk
//!   to people). The owner asked for the sharpest agents a model allows, so even Basic is told how to work.
//! * Basic: lean otherwise. Who you are, where you work, the facts about the harness that cannot be guessed, the tool
//!   list.
//! * Moderate: terse and imperative, numbered rules a small model can follow without reasoning about them.
//! * High: Moderate plus the harness guide for building widgets and the GUI, as one stable (cacheable) block.
//! * Every preset, chat loop and Claude Code: one line on what the model can and cannot do (see images, read PDFs,
//!   search the web, …) under "This agent", from [`PromptOptions::capabilities`] (docs/specs/capabilities.md
//!   §4). A model that cannot call tools gets no tool list.
//!
//! Every preset carries the orchestration guidance (clear purpose, phases, targeted tasks for spawned agents), sized
//! to its audience: one paragraph for Basic, six numbered rules for Moderate, worked examples in the High guide.
//!
//! The words live in `prompts/{method,basic,moderate}.md` (`include_str!`), split into `@@name` segments; this module
//! fills the few per-agent values in and joins the segments. Providers cache the prefix of a request, so the result
//! is a pure function of its inputs: no clock, no randomness, no map iteration. What differs from agent to agent (name,
//! branch, mode, workspace, what the model can do) comes at the end, under "This agent": all agents of a preset share
//! the prefix before it, so the tenth agent of a swarm does not pay for the text again, and a changed mode costs its own
//! line only.

use crate::env::AgentCtx;
use crate::prompt::{is_system_workspace, PromptOptions, MERGE_GUIDELINE, SYSTEM_CATEGORY_PROMPT};
use mlc_protocol::{Capability, GuardrailPreset, PermissionMode, ResolvedCapabilities};

const BASIC: &str = include_str!("../prompts/basic.md");
const MODERATE: &str = include_str!("../prompts/moderate.md");
/// How to work (understand, look, plan, small checked steps, evidence, honest reports) and how to talk to people:
/// the same for every preset, right after the identity.
const METHOD: &str = include_str!("../prompts/method.md");
/// The swarming instructions of an agent on Pragma (docs/specs/pragma.md §3): the same for every preset, the last block.
const PRAGMA: &str = include_str!("../prompts/pragma.md");

/// Prefix of Malachite's tools as Claude Code sees them over MCP.
const MCP_PREFIX: &str = "mcp__malachite__";

/// Heading of the harness guide block of the High preset.
const GUIDE_HEADER: &str = "## Malachite harness guide";

/// System prompt of a chat-loop agent.
pub fn system_prompt(preset: GuardrailPreset, ctx: &AgentCtx, opts: &PromptOptions) -> String { assemble(preset, false, ctx, opts) }

/// Text appended to the system prompt of an external (Claude Code) agent.
pub fn external_prompt(preset: GuardrailPreset, ctx: &AgentCtx, opts: &PromptOptions) -> String { assemble(preset, true, ctx, opts) }

fn assemble(preset: GuardrailPreset, external: bool, ctx: &AgentCtx, opts: &PromptOptions) -> String {
    let file = match preset {
        GuardrailPreset::Basic => BASIC,
        GuardrailPreset::Moderate | GuardrailPreset::High => MODERATE,
    };
    let p = if external { MCP_PREFIX } else { "" };
    let extra = tools_extra(preset, external, opts);
    let workdir = ctx.workdir.display().to_string();
    let mode = mode_text(preset, ctx.mode);
    let caps = opts.capabilities.as_ref();
    let note = workspace_note(&workdir, opts.project_root.as_deref(), external, caps);
    // A model that cannot call tools is offered none (`guard::tools_for`): no list of them either.
    let tools = !caps.is_some_and(|c| c.no_tools());
    let environment = render(segment(METHOD, "environment"), &[("p", p)]);
    let vars: [(&str, &str); 8] = [
        ("name", &ctx.name),
        ("branch", &ctx.branch),
        ("mode", mode),
        ("p", p),
        ("merge_guideline", MERGE_GUIDELINE),
        ("tools_extra", &extra),
        ("workspace_note", &note),
        ("environment", &environment),
    ];
    let pick = |name: &str| render(segment(file, name), &vars);
    let sfx = if external { "_external" } else { "" };

    let mut parts = vec![pick("identity")];
    parts.push(segment(METHOD, "core").to_string());
    parts.push(render(segment(METHOD, &format!("method{sfx}")), &vars));
    if preset != GuardrailPreset::Basic {
        parts.push(pick(&format!("rules{sfx}")));
    }
    parts.push(pick("facts"));
    parts.push(pick("orchestration"));
    // Workers fan out (docs/specs/autonomy.md §8.3).
    parts.push(render(crate::prompt::FANOUT, &vars));
    // Moderate and High: a few lines for the tools they are actually offered. Basic gets none (the tool
    // descriptions carry it), so its prompt does not grow.
    if preset != GuardrailPreset::Basic && tools {
        let lines: Vec<String> = [(opts.decisions, "plan"), (opts.skills, "skills"), (opts.media, "media")]
            .into_iter()
            .filter(|(on, _)| *on)
            .map(|(_, name)| pick(name))
            .collect();
        parts.push(lines.join("\n"));
    }
    parts.push(pick("merges"));
    if tools {
        parts.push(pick(&format!("tools{sfx}")));
    }
    if is_system_workspace(&ctx.workdir) {
        parts.push(SYSTEM_CATEGORY_PROMPT.to_string());
    }
    if preset == GuardrailPreset::High {
        parts.push(guide_block());
    }
    parts.push(pick(&format!("agent{sfx}")));
    // Last, so that everything before it is the prompt without Pragma and stays cached when it is turned on or off.
    if let Some(turn) = &opts.pragma {
        parts.push(pragma_block(turn, external));
    }
    parts.retain(|s| !s.is_empty());
    parts.join("\n\n")
}

/// The Pragma block (also what a resumed Claude Code session is told when it was started without it).
pub(crate) fn pragma_block(turn: &mlc_protocol::PragmaTurn, external: bool) -> String {
    let max = turn.max_parallel.to_string();
    let vars = [("p", if external { MCP_PREFIX } else { "" }), ("max_parallel", max.as_str())];
    let mut s = render(segment(PRAGMA, "pragma"), &vars);
    if external {
        s.push('\n');
        s.push_str(&render(segment(PRAGMA, "pragma_external"), &vars));
    }
    s
}

/// The harness guide as one block after a fixed heading; empty while there is no guide.
pub(crate) fn guide_block() -> String {
    let guide = crate::guide::harness_guide();
    let guide = guide.trim();
    if guide.is_empty() { String::new() } else { format!("{GUIDE_HEADER}\n{guide}") }
}

/// Tools of a preset that belong at the end of its tool list. Moderate's curated subset has neither `delegate` nor
/// `stage_ui_build` (`guard::tools_for`); High adds them back for agents that build Malachite itself.
fn tools_extra(preset: GuardrailPreset, external: bool, opts: &PromptOptions) -> String {
    let mut s = String::new();
    if preset == GuardrailPreset::High {
        let (open, close) = if external { ("`mcp__malachite__stage_ui_build`", "") } else { ("`stage_ui_build`", "") };
        s.push_str(&format!("\n- {open}: hand a built Malachite UI binary to the human for review (when asked to change Malachite's own UI).{close}"));
    }
    if preset == GuardrailPreset::Basic && opts.skills {
        let p = if external { "mcp__malachite__" } else { "" };
        s.push_str(&format!(
            "\n- Skills: when asked to load one, call `{p}skill_install` (source: a workspace folder such as `.agents/skills/<name>`, or a git URL), then `{p}skill_load`, then `{p}submit_plan` with skill=<name>; the owner approves on a card (HELD: end your turn). `{p}skill_run` runs a loaded skill's commands."
        ));
    }
    // Claude Code has its own sub-agents and is not offered `delegate`.
    if !external && !opts.delegates.is_empty() && preset != GuardrailPreset::Moderate {
        s.push_str(&format!(
            "\n- `delegate` hands a self-contained sub-task (a complete prompt; it does not see this conversation) to a subscription CLI ({}) and returns its answer. Never use it for code search.",
            opts.delegates.join(", ")
        ));
    }
    s
}

/// Where the agent is, where the project is and what the model can do: the things agents were seen hunting for (their own
/// workspace, a browser) or guessing at (whether they can see an image). How the shell behaves is the same for everyone
/// (`@@environment` of `prompts/method.md`).
///
/// The capability line (docs/specs/capabilities.md §4) comes from `caps`; `None` says nothing. The Browser line is
/// about the harness's own `bash` (mlc-policy `browsers.rs`), so Claude Code agents, whose Bash runs elsewhere, do
/// not get it, and neither does a chat-loop agent the resolved capabilities give no sandbox browser. When it is
/// there, the capability line leaves the browser to it.
fn workspace_note(workdir: &str, root: Option<&str>, external: bool, caps: Option<&ResolvedCapabilities>) -> String {
    let mut s = match root {
        Some(root) => format!("- Your workspace `{workdir}` is a private copy of the owner's project (`{root}`): a path under `{root}/` is the same relative path here. Use relative paths; do not look for the project elsewhere on the disk."),
        None => format!("- Your workspace is `{workdir}`; your shell starts there and relative paths resolve there."),
    };
    let browser = !external && caps.is_none_or(sandbox_browser);
    if let Some(caps) = caps {
        let line = crate::capabilities::prompt_line(caps, external, browser);
        if !line.is_empty() {
            s.push('\n');
            s.push_str(&line);
        }
    }
    if browser {
        s.push_str("\n- Browser: `chrome-headless-shell` (headless Chromium, GPU WebGL; `CHROME_PATH` for scripts and Playwright `executablePath`). Browser apps cannot start here. One command: `npx vite preview & sleep 2; chrome-headless-shell --screenshot=s.png http://localhost:4173`.");
    }
    s
}

/// The resolved Browser is the sandbox's headless Chrome (provided by Malachite through the shell). A set without a
/// Browser row (a newer daemon's answer this build cannot read) keeps the line as before.
fn sandbox_browser(caps: &ResolvedCapabilities) -> bool {
    caps.get(Capability::Browser).is_none_or(|i| i.resolution.is_malachite())
}

fn mode_text(preset: GuardrailPreset, mode: PermissionMode) -> &'static str {
    match (preset == GuardrailPreset::Basic, mode) {
        (true, PermissionMode::ReadOnly) => "read-only: read, search and talk in channels; any write or command needs the user's approval, so propose changes unless asked.",
        (true, PermissionMode::WorkspaceWrite) => "workspace-write: edit files in your workspace and run common dev commands; risky commands wait for the user's approval.",
        (true, PermissionMode::FullAuto) => "full-auto: everything not blocked runs without asking (still sandboxed). Be careful.",
        (false, PermissionMode::ReadOnly) => "read-only. Read and search only; propose changes, do not make them unless asked.",
        (false, PermissionMode::WorkspaceWrite) => "workspace-write. Edit files here; risky commands wait for approval.",
        (false, PermissionMode::FullAuto) => "full-auto. Everything that is not locked runs without asking. Be careful.",
    }
}

/// The text of segment `name` of a prompt file (between its `@@name` line and the next `@@` line, trimmed);
/// empty when there is no such segment.
pub(crate) fn segment<'a>(file: &'a str, name: &str) -> &'a str {
    let mut found: Option<usize> = None;
    let mut at = 0usize;
    for line in file.split_inclusive('\n') {
        let end = at.saturating_add(line.len());
        if let Some(marker) = line.strip_prefix("@@") {
            if let Some(start) = found {
                return file.get(start..at).unwrap_or_default().trim();
            }
            if marker.trim() == name {
                found = Some(end);
            }
        }
        at = end;
    }
    found.and_then(|start| file.get(start..)).unwrap_or_default().trim()
}

/// Replace every `{{key}}` of `template` by its value in one pass. A value is never scanned again (an agent
/// named `{{p}}` stays that), and an unknown key stays as written.
pub(crate) fn render(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len() + 256);
    let mut rest = template;
    while let Some(open) = rest.find("{{") {
        let (before, after) = rest.split_at(open);
        out.push_str(before);
        let body = after.get(2..).unwrap_or_default();
        match body.find("}}") {
            Some(close) => {
                let key = body.get(..close).unwrap_or_default();
                match vars.iter().find(|(k, _)| *k == key) {
                    Some((_, v)) => out.push_str(v),
                    None => {
                        out.push_str("{{");
                        out.push_str(key);
                        out.push_str("}}");
                    }
                }
                rest = body.get(close.saturating_add(2)..).unwrap_or_default();
            }
            None => {
                out.push_str(after);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_llm::estimate_tokens;
    use std::path::Path;

    const ALL: [GuardrailPreset; 3] = [GuardrailPreset::Basic, GuardrailPreset::Moderate, GuardrailPreset::High];

    fn ctx(workdir: &Path) -> AgentCtx {
        AgentCtx {
            agent: mlc_protocol::AgentId::new(),
            name: "ui-bot".into(),
            category: mlc_protocol::CategoryId::new(),
            room: mlc_protocol::Room::channel(mlc_protocol::ChannelId::new()),
            branch: "agent/ui-bot".into(),
            workdir: workdir.to_path_buf(),
            mode: PermissionMode::WorkspaceWrite,
        }
    }

    /// The part of a prompt a token budget applies to: everything but the tool list.
    fn without_tools(p: &str) -> String {
        let (before, rest) = p.split_once("\n## Tools\n").or_else(|| p.split_once("\n## Malachite tools")).unwrap_or((p, ""));
        format!("{before}{}", rest.find("\n## This agent").map_or("", |i| &rest[i..]))
    }

    #[test]
    fn every_preset_renders_with_the_facts_the_harness_needs() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let opts = PromptOptions { delegates: vec!["codex".into()], ..Default::default() };
        for preset in ALL {
            let chat = system_prompt(preset, &c, &opts);
            let ext = external_prompt(preset, &c, &opts);
            for (kind, p) in [("chat", &chat), ("external", &ext)] {
                let what = format!("{preset:?} {kind}\n{p}");
                assert!(p.contains("ui-bot") && p.contains("agent/ui-bot"), "{what}");
                assert!(p.contains(MERGE_GUIDELINE), "{what}");
                for t in ["delete_file", "spawn_agent", "fire_child", "finish_task", "resolve_conflict", "ask_child", "remove_background"] {
                    assert!(p.contains(t), "{t} missing: {what}");
                }
                // Image work: one image agent, references with every request, cut out instead of regenerating.
                for needle in ["spawn ONE image agent", "`files`", "`save_as`", "plain flat light background (not green)", "never regenerate an image", "never call model APIs or read keys"] {
                    assert!(p.contains(needle), "{needle} missing: {what}");
                }
                assert!(!p.contains("{{") && !p.contains("}}"), "unfilled placeholder: {what}");
            }
            assert!(chat.contains(&dir.path().display().to_string()) && chat.contains("workspace-write"), "{preset:?}");
            assert!(chat.contains("`finish_task`") && !chat.contains("mcp__malachite__"), "{preset:?}");
        }
    }

    /// The owner's core rule: the same words in every preset and both loops, once, before everything but the identity.
    #[test]
    fn every_preset_opens_with_the_core_rule() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let rule = segment(METHOD, "core");
        assert!(rule.starts_with("## Core rule: no hacky solutions\n") && rule.len() > 200);
        for preset in ALL {
            for p in [system_prompt(preset, &c, &PromptOptions::default()), external_prompt(preset, &c, &PromptOptions::default())] {
                assert_eq!(p.matches(rule).count(), 1, "{preset:?}\n{p}");
                assert_eq!(p.find("## "), p.find(rule), "{preset:?}: the first section\n{p}");
            }
        }
    }

    #[test]
    fn the_claude_code_variant_names_the_mcp_tools() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        for preset in ALL {
            let p = external_prompt(preset, &c, &PromptOptions::default());
            for t in ["mcp__malachite__finish_task", "mcp__malachite__commit", "mcp__malachite__delete_file", "mcp__malachite__spawn_agent", "mcp__malachite__ask_child", "mcp__malachite__remove_background"] {
                assert!(p.contains(t), "{preset:?}: {t}\n{p}");
            }
            // Claude Code edits with its own tools: the chat loop's tool names must not leak into its prompt as instructions.
            assert!(!p.contains("`edit_file`") && !p.contains("`read_file`") && !p.contains("`bash`"), "{preset:?}\n{p}");
        }
    }

    /// A path as long as the real data dir gives: ~/Library/Application Support/malachite/agents/<uuid>/work.
    fn long_ctx() -> AgentCtx {
        let mut c = ctx(Path::new("/x"));
        c.workdir = "/Users/someone/Library/Application Support/malachite/agents/0190a1b2-aaaa-7000-8000-123456789abc/work".into();
        c
    }

    /// Prompt tokens without the tool list, the per-step cost a provider caches. The method made them larger on
    /// purpose (the owner wants the sharpest agents a model allows); these ceilings (DECISIONS 236) keep them from
    /// creeping. They hold with the longest capability line any model can get, and with any line at all.
    #[test]
    fn every_preset_stays_inside_its_token_budget() {
        let c = long_ctx();
        let opts = PromptOptions { decisions: true, skills: true, media: true, ..Default::default() };
        let sets = crate::capabilities::fixtures::every_line_set();
        // Any line: at most PROMPT_LINE_MAX ASCII characters and its newline.
        let any_line = (mlc_protocol::capability::PROMPT_LINE_MAX as u32 + 1).div_ceil(4);
        for (preset, ceiling) in [(GuardrailPreset::Basic, 2590), (GuardrailPreset::Moderate, 2890)] {
            for external in [false, true] {
                let build = |opts: &PromptOptions| if external { external_prompt(preset, &c, opts) } else { system_prompt(preset, &c, opts) };
                let unknown = estimate_tokens(&without_tools(&build(&opts)));
                assert!(unknown + any_line <= ceiling, "{preset:?} (external: {external}) is {unknown} tokens without a capability line");
                let (mut most, mut worst) = (0, String::new());
                for set in &sets {
                    let p = build(&PromptOptions { capabilities: Some(set.clone()), ..opts.clone() });
                    let tokens = estimate_tokens(&without_tools(&p));
                    if tokens > most {
                        most = tokens;
                        worst = p;
                    }
                }
                assert!(most <= ceiling, "{preset:?} (external: {external}) is {most} tokens without the tool list:\n{worst}");
            }
        }
    }

    fn line_of(p: &str) -> Vec<&str> { p.lines().filter(|l| l.starts_with("- Can: ") || l.starts_with("- Cannot: ") || l.starts_with("- You have no tools")).collect() }

    /// docs/specs/capabilities.md §4: one line, next to the workspace, in every preset and both
    /// loops; nothing when nothing is known.
    #[test]
    fn the_capability_line_sits_with_the_workspace_facts_once() {
        use crate::capabilities::fixtures::*;
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let text_only = caps(&[
            (Capability::FileIn, malachite("read_file", Some(mlc_protocol::capability::FILE_TEXT_VIA))),
            (Capability::WebSearch, malachite("web_search", Some("Brave Search"))),
            (Capability::WebFetch, malachite("web_fetch", None)),
            (Capability::Browser, malachite("run_command", Some(mlc_protocol::capability::BROWSER_VIA))),
        ]);
        let opts = PromptOptions { capabilities: Some(text_only), ..Default::default() };
        for preset in ALL {
            let chat = system_prompt(preset, &c, &opts);
            assert_eq!(
                line_of(&chat),
                ["- Can: read PDFs (read_file); search the web (web_search, Brave Search); read pages (web_fetch). Cannot: see images, hear audio, make images. Never describe an image nobody looked at."],
                "{preset:?}"
            );
            let (facts, line, browser) = (chat.rfind("- Your workspace is").unwrap(), chat.find("- Can: ").unwrap(), chat.find("- Browser: ").unwrap());
            assert!(facts < line && line < browser, "{preset:?}: after the workspace facts, before the Browser line");
            assert!(chat.find("## This agent").is_some_and(|a| a < facts), "{preset:?}");
            assert!(!chat.contains("You cannot see images"), "{preset:?}: the line says it now");
            assert!(!system_prompt(preset, &c, &PromptOptions::default()).contains("- Can: "), "{preset:?}: unknown says nothing");
        }
    }

    /// The Browser line follows the resolved Browser: there when the sandbox's headless Chrome is the route (and then
    /// the capability line leaves the browser to it), gone when there is none.
    #[test]
    fn the_browser_line_follows_the_resolved_browser() {
        use crate::capabilities::fixtures::*;
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let with = |browser: mlc_protocol::capability::Resolution| PromptOptions {
            capabilities: Some(caps(&[(Capability::ImageIn, native(None)), (Capability::Browser, browser)])),
            ..Default::default()
        };
        for preset in ALL {
            let sandbox = system_prompt(preset, &c, &with(malachite("run_command", Some(mlc_protocol::capability::BROWSER_VIA))));
            assert!(sandbox.contains("- Browser: `chrome-headless-shell`") && !line_of(&sandbox)[0].contains("browser"), "{preset:?}\n{sandbox}");
            let none = system_prompt(preset, &c, &with(unavailable()));
            assert!(!none.contains("- Browser: ") && line_of(&none)[0].ends_with("Cannot: read PDFs, hear audio, make images, search the web, read pages, use a browser."), "{preset:?}\n{none}");
            let own = system_prompt(preset, &c, &with(native(None)));
            assert!(!own.contains("- Browser: ") && line_of(&own)[0].starts_with("- Can: see images, use a browser. Cannot: "), "{preset:?}\n{own}");
            assert!(system_prompt(preset, &c, &PromptOptions::default()).contains("- Browser: "), "{preset:?}: unknown keeps the line");
            // Claude Code's Bash runs elsewhere: never the sandbox's Browser line.
            assert!(!external_prompt(preset, &c, &with(malachite("run_command", None))).contains("- Browser: "), "{preset:?}");
        }
    }

    /// Claude Code is told about its own tools; a model without tools is told so and gets no tool list.
    #[test]
    fn claude_code_hears_its_own_tool_names_and_a_media_model_hears_it_has_none() {
        use crate::capabilities::fixtures::*;
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let claude = caps(&[
            (Capability::ImageIn, native(Some("Read"))),
            (Capability::FileIn, native(Some("Read"))),
            (Capability::WebSearch, native(Some("WebSearch"))),
            (Capability::WebFetch, native(Some("WebFetch"))),
            (Capability::ImageOut, malachite("spawn_agent", Some("Nano Banana"))),
        ]);
        let media = caps(&[(Capability::Tools, unavailable()), (Capability::ImageIn, native(None)), (Capability::ImageOut, native(None))]);
        for preset in ALL {
            let p = external_prompt(preset, &c, &PromptOptions { capabilities: Some(claude.clone()), ..Default::default() });
            assert_eq!(
                line_of(&p),
                ["- Can: see images, read PDFs (Read); make images (mcp__malachite__spawn_agent); search the web (WebSearch); read pages (WebFetch). Cannot: hear audio, use a browser."],
                "{preset:?}"
            );
            for external in [false, true] {
                let opts = PromptOptions { capabilities: Some(media.clone()), decisions: true, skills: true, media: true, ..Default::default() };
                let p = if external { external_prompt(preset, &c, &opts) } else { system_prompt(preset, &c, &opts) };
                assert_eq!(line_of(&p), ["- You have no tools: answer with text or the file you make."], "{preset:?} {external}");
                assert!(!p.contains("\n## Tools\n") && !p.contains("## Malachite tools") && !p.contains("skill_install"), "{preset:?} {external}:\n{p}");
                assert!(p.contains("## How you work") || p.contains("## Working in Malachite"), "{preset:?} {external}: the rest stays");
            }
        }
    }

    /// What a provider caches for one agent serves the next: up to "This agent" the prompt says nothing about who asks.
    #[test]
    fn agents_of_a_preset_share_the_prefix() {
        let (a, mut b) = (ctx(Path::new("/w/one")), ctx(Path::new("/w/two")));
        b.name = "other".into();
        b.branch = "agent/other".into();
        b.mode = PermissionMode::ReadOnly;
        let known = PromptOptions { capabilities: Some(crate::capabilities::fixtures::caps(&[])), project_root: Some("/p".into()), ..Default::default() };
        for preset in ALL {
            for external in [false, true] {
                let build = |c: &AgentCtx, o: &PromptOptions| if external { external_prompt(preset, c, o) } else { system_prompt(preset, c, o) };
                let (x, y) = (build(&a, &PromptOptions::default()), build(&b, &known));
                let (shared, own) = x.split_once("\n## This agent\n").unwrap();
                assert_eq!(Some(shared), y.split_once("\n## This agent\n").map(|(s, _)| s), "{preset:?} {external}");
                assert!(own.starts_with("You are ui-bot, on VCS branch `agent/ui-bot`.") && own.contains("/w/one"), "{own}");
                assert!(estimate_tokens(own) < 300 && estimate_tokens(shared) > 1_500, "{preset:?} {external}: {} and {}", estimate_tokens(shared), estimate_tokens(own));
            }
        }
    }

    /// Pragma adds one block at the very end and changes nothing before it (the cached prefix).
    #[test]
    fn pragma_is_one_block_after_an_unchanged_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let on = PromptOptions { pragma: Some(mlc_protocol::PragmaTurn { max_parallel: 5, worker: None }), ..Default::default() };
        for preset in ALL {
            for external in [false, true] {
                let build = |o: &PromptOptions| if external { external_prompt(preset, &c, o) } else { system_prompt(preset, &c, o) };
                let (without, with) = (build(&PromptOptions::default()), build(&on));
                assert!(!without.contains("Pragma") && !without.contains("run_workflow"), "{preset:?} {external}");
                let block = with.strip_prefix(&without).unwrap_or_else(|| panic!("{preset:?} {external}: the prompt before the block changed"));
                assert!(block.starts_with("\n\n## Pragma: you run swarms\n") && block.contains("Up to 5 run at once"), "{block}");
                assert_eq!(block.contains("`mcp__malachite__run_workflow`"), external);
                assert_eq!(block.contains("never your built-in sub-agents"), external);
                assert!(!block.contains("{{") && !block.contains("@@"), "{block}");
                // Judgement only: how the tools behave is said by the tools. Paid once per request, in the cached prefix, and
                // only by an agent on Pragma.
                assert!(estimate_tokens(block) <= 1_250, "{} tokens", estimate_tokens(block));
            }
        }
    }

    #[test]
    fn every_preset_is_told_how_to_work() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        for preset in ALL {
            let chat = system_prompt(preset, &c, &PromptOptions::default());
            let ext = external_prompt(preset, &c, &PromptOptions::default());
            for (kind, p) in [("chat", &chat), ("external", &ext)] {
                for must in ["Claim only what", "language of the owner's messages", "Never look for API keys", "Never delete or weaken a test"] {
                    assert!(p.contains(must), "{preset:?} {kind}: {must:?} missing");
                }
            }
            // The method comes right after the identity, before the harness facts.
            let (m, f) = (chat.find("## How you work").unwrap(), chat.find("## The harness").unwrap());
            assert!(m < f, "{preset:?}: the method comes first");
            for step in ["**The owner's newest message comes first.**", "**Understand.**", "**Look first.**", "**Plan, then small checked steps.**", "**Debug from evidence.**", "**Get what you need.**", "**Report, then stop.**"] {
                assert!(chat.contains(step), "{preset:?}: {step}");
            }
        }
        // Moderate adds the rules the guard enforces.
        let m = system_prompt(GuardrailPreset::Moderate, &c, &PromptOptions::default());
        assert!(m.contains("1. Read a file before you edit it") && m.contains("After 32 steps"));
        assert!(!system_prompt(GuardrailPreset::Basic, &c, &PromptOptions::default()).contains("After 32 steps"), "Basic has another limit");
    }

    /// `cargo test -p mlc-agent preset::tests::print_prompts -- --ignored --nocapture` shows what each preset sends.
    #[test]
    #[ignore]
    fn print_prompts() {
        use crate::capabilities::fixtures::*;
        let c = long_ctx();
        // A text-only model with Brave Search and PDF text, no vision helper.
        let text_only = caps(&[
            (Capability::FileIn, malachite("read_file", Some(mlc_protocol::capability::FILE_TEXT_VIA))),
            (Capability::WebSearch, malachite("web_search", Some("Brave Search"))),
            (Capability::WebFetch, malachite("web_fetch", None)),
            (Capability::Browser, malachite("run_command", Some(mlc_protocol::capability::BROWSER_VIA))),
        ]);
        let opts = PromptOptions {
            decisions: true,
            skills: true,
            media: true,
            project_root: Some("/Users/someone/code/app".into()),
            capabilities: Some(text_only),
            ..Default::default()
        };
        for preset in [GuardrailPreset::Basic, GuardrailPreset::Moderate] {
            for external in [false, true] {
                let p = if external { external_prompt(preset, &c, &opts) } else { system_prompt(preset, &c, &opts) };
                println!("===== {preset:?} external={external}: {} tokens without the tools\n{p}\n", estimate_tokens(&without_tools(&p)));
            }
        }
    }

    #[test]
    fn high_is_moderate_plus_the_guide() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let opts = PromptOptions::default();
        let high = system_prompt(GuardrailPreset::High, &c, &opts);
        let moderate = system_prompt(GuardrailPreset::Moderate, &c, &opts);
        assert!(high.contains("Read a file before you edit it") && high.contains("`stage_ui_build`"));
        assert!(!moderate.contains("`stage_ui_build`"), "Moderate's tool subset has no UI staging");
        let guide = crate::guide::harness_guide();
        if guide.trim().is_empty() {
            // GR2 has not written it yet: no empty heading.
            assert!(!high.contains(GUIDE_HEADER));
        } else {
            assert!(high.contains(GUIDE_HEADER) && high.contains(guide.trim()), "the guide is one block after its heading");
            assert!(high.find(guide.trim()) < high.find("## This agent"), "the guide is in the part all agents share");
        }
        assert!(!moderate.contains(GUIDE_HEADER));
    }

    #[test]
    fn rendering_is_byte_for_byte_stable() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let opts = PromptOptions { delegates: vec!["claude".into(), "codex".into()], ..Default::default() };
        for preset in ALL {
            assert_eq!(system_prompt(preset, &c, &opts), system_prompt(preset, &c, &opts));
            assert_eq!(external_prompt(preset, &c, &opts), external_prompt(preset, &c, &opts));
        }
    }

    #[test]
    fn the_system_category_section_follows_the_marker_in_every_preset() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let opts = PromptOptions::default();
        for preset in ALL {
            // The section itself, not a phrase from it: the High guide describes `widgets/<name>.kdl` for everyone.
            assert!(!system_prompt(preset, &c, &opts).contains(SYSTEM_CATEGORY_PROMPT), "{preset:?}");
        }
        std::fs::write(dir.path().join(crate::prompt::SYSTEM_MARKER), "").unwrap();
        for preset in ALL {
            for p in [system_prompt(preset, &c, &opts), external_prompt(preset, &c, &opts)] {
                assert!(p.contains(SYSTEM_CATEGORY_PROMPT), "{preset:?}");
            }
        }
    }

    #[test]
    fn delegate_is_described_only_where_the_tool_is_offered() {
        let dir = tempfile::tempdir().unwrap();
        let c = ctx(dir.path());
        let opts = PromptOptions { delegates: vec!["codex".into()], ..Default::default() };
        assert!(system_prompt(GuardrailPreset::Basic, &c, &opts).contains("`delegate`"));
        assert!(system_prompt(GuardrailPreset::High, &c, &opts).contains("`delegate`"));
        assert!(!system_prompt(GuardrailPreset::Moderate, &c, &opts).contains("`delegate`"));
        assert!(!external_prompt(GuardrailPreset::Basic, &c, &opts).contains("`delegate`"));
        assert!(!system_prompt(GuardrailPreset::Basic, &c, &PromptOptions::default()).contains("`delegate`"));
    }

    #[test]
    fn values_are_inserted_once_and_never_expanded() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = ctx(dir.path());
        // Names are user input: a name that looks like a placeholder must come out as typed.
        c.name = "{{branch}}{{p}}".into();
        c.branch = "b{{name}}".into();
        let p = system_prompt(GuardrailPreset::Basic, &c, &PromptOptions::default());
        assert!(p.contains("You are {{branch}}{{p}},") && p.contains("`b{{name}}`"), "{p}");
    }

    #[test]
    fn segments_are_found_and_missing_ones_are_empty() {
        for (file, names) in [
            (METHOD, &["core", "method", "method_external", "environment"][..]),
            (BASIC, &["identity", "facts", "orchestration", "merges", "tools", "tools_external", "agent", "agent_external"][..]),
            (MODERATE, &["identity", "agent", "agent_external", "rules", "rules_external", "facts", "orchestration", "merges", "tools", "tools_external"][..]),
        ] {
            for n in names {
                assert!(!segment(file, n).is_empty(), "segment {n} missing");
                assert!(!segment(file, n).contains("@@"), "segment {n} runs into the next one");
            }
            assert_eq!(segment(file, "nope"), "");
        }
        assert_eq!(segment("@@a\nx\n@@b\ny", "b"), "y");
        assert_eq!(segment("@@a\nx\n@@b\ny", "a"), "x");
    }
}
