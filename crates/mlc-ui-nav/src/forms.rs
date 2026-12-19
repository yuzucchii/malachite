//! Pure form logic behind the create dialogs: validation, normalization and
//! defaults. Kept gpui-free so it is unit tested.

use crate::status::fallback_model;
use mlc_protocol::*;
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
            reasoning_effort: None,
            tuning: Default::default(),
        },
        placement,
        initial_prompt: (!prompt.is_empty()).then(|| prompt.to_string()),
    })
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
}
