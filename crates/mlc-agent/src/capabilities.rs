//! What the agent's model can do, as its tool list and its prompt see it (docs/specs/capabilities.md §4, §8).
//!
//! The daemon resolves the capabilities ([`EffectiveTuning::capabilities`](mlc_protocol::EffectiveTuning)); this
//! module only follows them. `None` (an older daemon, a test env) filters nothing and adds no line.
//!
//! * [`offered_tools`]: the tool list after the preset's subset. Native wins: no `web_search` / `web_fetch` for a model
//!   that searches and reads pages itself. A model that cannot call tools is offered none.
//! * [`prompt_line`]: the one line of the prompt that says what the model can and cannot do, with every tool named
//!   the way this loop calls it.

use mlc_protocol::capability::{Capability, Resolution, ResolvedCapabilities};
use mlc_protocol::ToolDef;

/// The chat loop's shell tool. The resolver names the sandbox browser's tool `run_command`; in the chat loop that is
/// `bash` (Claude Code's own `Bash` is named by the resolver itself).
const CHAT_SHELL: &str = "bash";

/// The tools to offer once the preset has chosen: none for a model that cannot call tools, and without the Malachite
/// tools whose capability the model has natively (`ResolvedCapabilities::suppressed_tools`). `caps` `None`: all of
/// `defs`.
pub(crate) fn offered_tools(caps: Option<&ResolvedCapabilities>, defs: Vec<ToolDef>) -> Vec<ToolDef> {
    let Some(caps) = caps else { return defs };
    if caps.no_tools() {
        return Vec::new();
    }
    let suppressed = caps.suppressed_tools();
    if suppressed.is_empty() {
        return defs;
    }
    defs.into_iter().filter(|d| !suppressed.contains(&d.name.as_str())).collect()
}

/// The capability line of the prompt (§4): `- Can: …. Cannot: ….`, at most `PROMPT_LINE_MAX` characters, the same
/// bytes for the same input (it is part of the cached prefix). Empty when there is nothing to say.
///
/// The line only names tools the agent is offered: in the chat loop the browser's tool is `bash`; Claude Code
/// (`external`) reaches Malachite's tools over MCP, so a Malachite route through a tool it is not given (such as
/// `read_file`) counts as unavailable to it. `browser_note`: the prompt has its own Browser line on how to use the
/// sandbox's headless Chrome, so this line leaves the browser to it instead of saying it twice.
pub(crate) fn prompt_line(caps: &ResolvedCapabilities, external: bool, browser_note: bool) -> String {
    let mut caps = caps.clone();
    if browser_note {
        caps.items.retain(|i| i.cap != Capability::Browser);
    }
    for item in &mut caps.items {
        let Resolution::Malachite { tool, .. } = &mut item.resolution else { continue };
        if !external && tool == "run_command" {
            *tool = CHAT_SHELL.to_string();
        }
        if !offered(tool, external) {
            item.resolution = Resolution::Unavailable { fix: None };
        }
    }
    caps.prompt_line(external)
}

/// The loop has a tool of this name (before the per-agent switches: the daemon resolves spawning, the web and the
/// helpers from the same settings that switch those tools on).
fn offered(tool: &str, external: bool) -> bool {
    if external {
        // Claude Code runs commands with its own Bash.
        tool == "run_command" || crate::tools::EXTERNAL_TOOLS.contains(&tool)
    } else {
        crate::tools::ALL_TOOLS.contains(&tool)
    }
}

/// Capability sets for tests here and in the preset prompts.
#[cfg(test)]
pub(crate) mod fixtures {
    use mlc_protocol::capability::{Capability, Resolution, ResolvedCap, ResolvedCapabilities};

    pub fn native(via: Option<&str>) -> Resolution { Resolution::Native { via: via.map(str::to_string) } }
    pub fn malachite(tool: &str, via: Option<&str>) -> Resolution { Resolution::Malachite { tool: tool.into(), via: via.map(str::to_string) } }
    pub fn unavailable() -> Resolution { Resolution::Unavailable { fix: None } }

    /// One item per capability: `set` decides, the rest are unavailable (Tools: native).
    pub fn caps(set: &[(Capability, Resolution)]) -> ResolvedCapabilities {
        let items = Capability::ALL
            .into_iter()
            .map(|cap| {
                let resolution = set.iter().find(|(c, _)| *c == cap).map(|(_, r)| r.clone()).unwrap_or_else(|| {
                    if cap == Capability::Tools { native(None) } else { unavailable() }
                });
                ResolvedCap { cap, resolution, source: None, assumed: false }
            })
            .collect();
        ResolvedCapabilities { items }
    }

    /// The seven capabilities the prompt line speaks of.
    pub const LINE_CAPS: [Capability; 7] =
        [Capability::ImageIn, Capability::FileIn, Capability::AudioIn, Capability::ImageOut, Capability::WebSearch, Capability::WebFetch, Capability::Browser];

    /// Every set the line can show: each of [`LINE_CAPS`] native (through a backend tool with a long name), provided
    /// by Malachite (through its real tool, a long name for who does it) or unavailable; 3^7 sets.
    pub fn every_line_set() -> Vec<ResolvedCapabilities> {
        let states = |cap: Capability| -> [Resolution; 3] {
            let tool = match cap {
                Capability::ImageIn | Capability::FileIn | Capability::AudioIn => "read_file",
                Capability::ImageOut => "spawn_agent",
                Capability::WebSearch => "web_search",
                Capability::WebFetch => "web_fetch",
                _ => "run_command",
            };
            [native(Some("A_very_long_backend_tool_name_for_this_capability")), malachite(tool, Some("Brave Search (self-hosted Firecrawl)")), unavailable()]
        };
        let n = LINE_CAPS.len() as u32;
        (0..3u32.pow(n))
            .map(|k| {
                let set: Vec<(Capability, Resolution)> =
                    LINE_CAPS.iter().enumerate().map(|(i, c)| (*c, states(*c)[(k / 3u32.pow(i as u32) % 3) as usize].clone())).collect();
                caps(&set)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;
    use mlc_protocol::capability::{BROWSER_VIA, FILE_TEXT_VIA, PROMPT_LINE_MAX};

    fn def(name: &str) -> ToolDef { ToolDef { name: name.into(), description: String::new(), input_schema: serde_json::json!({}) } }

    fn names(defs: &[ToolDef]) -> Vec<&str> { defs.iter().map(|d| d.name.as_str()).collect() }

    /// What the daemon resolves for a Claude Code agent with a vision and audio helper set up.
    fn claude_code() -> ResolvedCapabilities {
        caps(&[
            (Capability::ImageIn, native(Some("Read"))),
            (Capability::FileIn, native(Some("Read"))),
            (Capability::AudioIn, malachite("read_file", Some("Gemini 3.5 Flash (audio helper)"))),
            (Capability::WebSearch, native(Some("WebSearch"))),
            (Capability::WebFetch, native(Some("WebFetch"))),
        ])
    }

    #[test]
    fn native_web_drops_the_malachite_web_tools_and_nothing_else() {
        let defs: Vec<ToolDef> = ["read_file", "web_search", "web_fetch", "finish_task", "agent_status"].map(def).into();
        assert_eq!(names(&offered_tools(None, defs.clone())), names(&defs), "unknown capabilities filter nothing");
        assert_eq!(names(&offered_tools(Some(&claude_code()), defs.clone())), ["read_file", "finish_task", "agent_status"]);
        let only_search = caps(&[(Capability::WebSearch, native(Some("always on"))), (Capability::WebFetch, malachite("web_fetch", None))]);
        assert_eq!(names(&offered_tools(Some(&only_search), defs.clone())), ["read_file", "web_fetch", "finish_task", "agent_status"]);
        // Provided by Malachite or unavailable: the env's own switches decide, as before.
        let brave = caps(&[(Capability::WebSearch, malachite("web_search", Some("Brave Search")))]);
        assert_eq!(names(&offered_tools(Some(&brave), defs.clone())), names(&defs));
        // An answer from a newer daemon this build cannot read at all filters nothing.
        assert_eq!(names(&offered_tools(Some(&ResolvedCapabilities::default()), defs.clone())), names(&defs));
    }

    #[test]
    fn a_model_that_cannot_call_tools_is_offered_none() {
        let defs: Vec<ToolDef> = ["read_file", "finish_task", "spawn_agent"].map(def).into();
        let media = caps(&[(Capability::Tools, unavailable()), (Capability::ImageOut, native(None))]);
        assert!(offered_tools(Some(&media), defs).is_empty());
    }

    #[test]
    fn the_line_names_tools_the_way_each_loop_calls_them() {
        let chat = caps(&[
            (Capability::ImageIn, malachite("read_file", Some("Gemini 3.5 Flash (vision helper)"))),
            (Capability::FileIn, malachite("read_file", Some(FILE_TEXT_VIA))),
            (Capability::WebSearch, malachite("web_search", Some("Brave Search"))),
            (Capability::WebFetch, malachite("web_fetch", None)),
            (Capability::Browser, malachite("run_command", Some(BROWSER_VIA))),
        ]);
        let line = prompt_line(&chat, false, false);
        assert_eq!(line, "- Can: see images, read PDFs (read_file); search the web (web_search, Brave Search); read pages (web_fetch); use a browser (bash). Cannot: hear audio, make images.");
        // With the Browser line in the prompt the browser is left to it.
        let line = prompt_line(&chat, false, true);
        assert!(!line.contains("browser") && line.ends_with("Cannot: hear audio, make images."), "{line}");

        // Claude Code: its own tools, and Malachite's under their MCP names (the audio helper behind `read_file`).
        let line = prompt_line(&claude_code(), true, false);
        assert_eq!(line, "- Can: see images, read PDFs (Read); hear audio (mcp__malachite__read_file); search the web (WebSearch); read pages (WebFetch). Cannot: make images, use a browser.");
        // A helper behind a tool it is not given over MCP is no route for it.
        let shell_only = caps(&[(Capability::ImageIn, native(Some("Read"))), (Capability::AudioIn, malachite("bash", Some("whisper")))]);
        assert!(prompt_line(&shell_only, true, false).contains("Cannot: read PDFs, hear audio,"), "{}", prompt_line(&shell_only, true, false));
        let maker = caps(&[(Capability::ImageIn, native(Some("Read"))), (Capability::ImageOut, malachite("spawn_agent", Some("Nano Banana")))]);
        assert!(prompt_line(&maker, true, false).contains("make images (mcp__malachite__spawn_agent)"));
        assert!(prompt_line(&maker, false, false).contains("make images (spawn_agent)"));
    }

    #[test]
    fn a_blind_model_is_told_never_to_describe_an_image() {
        let line = prompt_line(&caps(&[(Capability::WebFetch, malachite("web_fetch", None))]), false, false);
        assert!(line.contains("Cannot: see images,") && line.ends_with("Never describe an image nobody looked at."), "{line}");
        let media = caps(&[(Capability::Tools, unavailable()), (Capability::ImageIn, native(None)), (Capability::ImageOut, native(None))]);
        assert_eq!(prompt_line(&media, false, true), "- You have no tools: answer with text or the file you make.");
        assert_eq!(prompt_line(&ResolvedCapabilities::default(), false, false), "", "nothing known, nothing said");
    }

    #[test]
    fn the_line_is_short_and_byte_stable_in_every_combination() {
        let mut longest = 0;
        for c in every_line_set() {
            for external in [false, true] {
                for note in [false, true] {
                    let line = prompt_line(&c, external, note);
                    assert!(line.len() <= PROMPT_LINE_MAX && line.is_ascii(), "{line}");
                    assert_eq!(line, prompt_line(&c.clone(), external, note));
                    assert!(!line.contains("run_command"), "{line}");
                    assert!(external || !line.contains("mcp__"), "{line}");
                    longest = longest.max(line.len());
                }
            }
        }
        assert!(longest > 180, "the combinations reach the longest lines ({longest})");
    }
}
