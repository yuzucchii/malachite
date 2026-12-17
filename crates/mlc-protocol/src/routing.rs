//! Routing rule for messages that name no agent (docs/specs/agentic-ui.md, Part 2).
//!
//! The rule lives in `$MLC_HOME/routing.toml` ([`crate::paths::routing_path`]),
//! edited by people and never rewritten by Malachite. mlcd reads it with the
//! `toml` crate into [`RoutingConfig`] and calls [`RoutingConfig::route`]:
//!
//! 1. the channel has a default agent → that agent;
//! 2. else the message looks like a request (imperative) → the project's `@chordinator`;
//! 3. else it stays chat.
//!
//! ```toml
//! # A default agent per channel. `project` is optional (any project).
//! [[default_agent]]
//! project = "malachite"
//! channel = "#build"
//! agent = "builder"
//!
//! [requests]
//! to_chordinator = true            # false: unaddressed requests stay chat
//! verbs = ["fix", "add", "run"]    # replaces the built-in list
//! openers = ["please", "can you"]  # replaces the built-in list
//! ```

use crate::ids::AgentId;
use serde::{Deserialize, Serialize};

/// `routing.toml`. Missing keys take the defaults; an empty file is valid.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RoutingConfig {
    #[serde(default, rename = "default_agent")]
    pub default_agents: Vec<DefaultAgent>,
    #[serde(default)]
    pub requests: RequestRule,
}

/// `[[default_agent]]`: messages in this channel that name no agent go to `agent`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DefaultAgent {
    /// Project (category) name; `None` = any project.
    #[serde(default)]
    pub project: Option<String>,
    /// Channel name, with or without `#`.
    pub channel: String,
    /// Agent name (matched by [`crate::mention::handle`]).
    pub agent: String,
}

/// `[requests]`: the imperative heuristic.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RequestRule {
    /// Hand unaddressed requests to the Chordinator (default true).
    #[serde(default = "yes")]
    pub to_chordinator: bool,
    /// A message whose first word is one of these is a request.
    #[serde(default = "default_verbs")]
    pub verbs: Vec<String>,
    /// A message starting with one of these phrases is a request.
    #[serde(default = "default_openers")]
    pub openers: Vec<String>,
}

impl Default for RequestRule {
    fn default() -> Self { Self { to_chordinator: true, verbs: default_verbs(), openers: default_openers() } }
}

fn yes() -> bool { true }

/// Built-in request verbs.
pub const DEFAULT_VERBS: &[&str] = &[
    "add", "build", "bump", "change", "check", "clean", "configure", "create", "debug", "delete", "deploy",
    "document", "explain", "find", "fix", "generate", "implement", "improve", "install", "investigate", "list",
    "look", "make", "merge", "migrate", "move", "optimize", "port", "refactor", "remove", "rename", "review",
    "revert", "rewrite", "run", "schedule", "set", "show", "spawn", "start", "stop", "summarize", "tell", "test",
    "turn", "update", "upgrade", "write",
];

/// Built-in request openers.
pub const DEFAULT_OPENERS: &[&str] = &[
    "please", "pls", "kindly", "can you", "could you", "would you", "will you", "can someone", "i need you to",
    "i want you to", "go ahead and", "let's",
];

fn default_verbs() -> Vec<String> { DEFAULT_VERBS.iter().map(|s| s.to_string()).collect() }
fn default_openers() -> Vec<String> { DEFAULT_OPENERS.iter().map(|s| s.to_string()).collect() }

/// Where an unaddressed message is posted.
#[derive(Clone, Copy, Debug)]
pub struct RouteInput<'a> {
    pub project: &'a str,
    pub channel: &'a str,
    /// The message text (no mentions: addressed messages are not routed).
    pub text: &'a str,
}

/// What [`RoutingConfig::route`] decided (names; mlcd resolves them).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RouteDecision {
    DefaultAgent { agent: String },
    Chordinator,
    Chat,
}

fn same_name(a: &str, b: &str) -> bool {
    a.trim().trim_start_matches('#').eq_ignore_ascii_case(b.trim().trim_start_matches('#'))
}

impl RoutingConfig {
    /// Apply the rule (see the module docs). Pure.
    pub fn route(&self, input: RouteInput<'_>) -> RouteDecision {
        let default = self.default_agents.iter().find(|d| {
            same_name(&d.channel, input.channel) && d.project.as_deref().is_none_or(|p| same_name(p, input.project))
        });
        if let Some(d) = default {
            return RouteDecision::DefaultAgent { agent: d.agent.clone() };
        }
        if self.requests.to_chordinator && self.looks_like_request(input.text) {
            return RouteDecision::Chordinator;
        }
        RouteDecision::Chat
    }

    /// The imperative heuristic: the text starts with an opener phrase, or its
    /// first word is a request verb. Case-insensitive; leading punctuation,
    /// markdown markers and a trailing `,`/`:` on the first word are ignored.
    pub fn looks_like_request(&self, text: &str) -> bool {
        let t = text.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '>' | '-' | '*' | '#' | '_' | '"' | '\''));
        let lower = t.to_lowercase();
        let words: Vec<&str> = lower.split_whitespace().collect();
        if words.is_empty() {
            return false;
        }
        let starts_with_phrase = |p: &str| {
            let pw: Vec<&str> = p.split_whitespace().collect();
            !pw.is_empty()
                && pw.len() <= words.len()
                && pw.iter().zip(&words).all(|(a, b)| *a == b.trim_end_matches([',', ':', '!', '.']))
        };
        if self.requests.openers.iter().any(|o| starts_with_phrase(&o.to_lowercase())) {
            return true;
        }
        let first = words[0].trim_end_matches([',', ':', '!', '.', '?']);
        self.requests.verbs.iter().any(|v| v.eq_ignore_ascii_case(first))
    }
}

/// What mlcd did with a posted message (in [`crate::mention::PostResult`]).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum RouteOutcome {
    /// The message named agents: see `PostResult::mentions`. The rule is not applied.
    Addressed,
    /// The channel's default agent got it.
    DefaultAgent { agent: AgentId, name: String },
    /// The project's `@chordinator` got it.
    Chordinator { agent: AgentId },
    /// Left as chat (nobody was sent it).
    Chat,
    /// The rule chose an agent that can't take it (offline, unknown name in
    /// `routing.toml`): kept as chat, with the reason shown inline.
    Unavailable { reason: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input<'a>(channel: &'a str, text: &'a str) -> RouteInput<'a> { RouteInput { project: "Malachite", channel, text } }

    #[test]
    fn default_agent_wins_then_requests_then_chat() {
        let cfg = RoutingConfig {
            default_agents: vec![
                DefaultAgent { project: Some("malachite".into()), channel: "#build".into(), agent: "builder".into() },
                DefaultAgent { project: None, channel: "docs".into(), agent: "writer".into() },
            ],
            requests: RequestRule::default(),
        };
        assert_eq!(cfg.route(input("build", "hello there")), RouteDecision::DefaultAgent { agent: "builder".into() });
        assert_eq!(cfg.route(input("#Docs", "fix typo")), RouteDecision::DefaultAgent { agent: "writer".into() });
        let other = RouteInput { project: "other", channel: "build", text: "hello" };
        assert_eq!(cfg.route(other), RouteDecision::Chat);
        assert_eq!(cfg.route(input("general", "Fix the flaky test")), RouteDecision::Chordinator);
        assert_eq!(cfg.route(input("general", "the build is green now")), RouteDecision::Chat);
    }

    #[test]
    fn imperative_heuristic() {
        let cfg = RoutingConfig::default();
        for t in [
            "fix the parser",
            "Run: cargo test",
            "please look at this",
            "Can you, maybe, add a test?",
            "> - review my change",
            "let's refactor the store",
            "Explain why the index is slow",
        ] {
            assert!(cfg.looks_like_request(t), "{t}");
        }
        for t in ["", "   ", "the tests pass", "lgtm", "why is it slow?", "fixing it now", "canyou"] {
            assert!(!cfg.looks_like_request(t), "{t}");
        }
        let off = RoutingConfig { requests: RequestRule { to_chordinator: false, ..RequestRule::default() }, ..Default::default() };
        assert_eq!(off.route(input("general", "fix it")), RouteDecision::Chat);
    }

    #[test]
    fn routing_toml_parses_with_defaults() {
        let cfg: RoutingConfig = toml::from_str("").unwrap();
        assert_eq!(cfg, RoutingConfig::default());
        let cfg: RoutingConfig = toml::from_str(
            "[[default_agent]]\nchannel = \"#build\"\nagent = \"builder\"\n\n[requests]\nverbs = [\"ship\"]\n",
        )
        .unwrap();
        assert_eq!(cfg.default_agents[0].project, None);
        assert!(cfg.requests.to_chordinator);
        assert_eq!(cfg.requests.openers, default_openers());
        assert!(cfg.looks_like_request("ship it"));
        assert!(!cfg.looks_like_request("fix it"));
        let back: RoutingConfig = toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(back, cfg);
    }
}
