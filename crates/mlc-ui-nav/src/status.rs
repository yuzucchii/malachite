//! Agent presence: map [`AgentState`] to a coarse activity + labels (pure),
//! plus small provider/permission-mode helpers shared by the widgets.

use mlc_protocol::{AgentState, PermissionMode, ProviderId};
use mlc_ui_kit::DotStatus;

/// Coarse agent activity used for presence dots.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AgentActivity {
    Idle,
    Busy,
    /// Waiting for a human (permission prompt).
    Waiting,
    Error,
    Stopped,
}

impl AgentActivity {
    pub fn of(state: &AgentState) -> Self {
        match state {
            AgentState::Idle => AgentActivity::Idle,
            AgentState::Thinking | AgentState::RunningTool { .. } => AgentActivity::Busy,
            AgentState::AwaitingPermission { .. } => AgentActivity::Waiting,
            AgentState::Failed { .. } => AgentActivity::Error,
            AgentState::Stopped | AgentState::Finished { .. } => AgentActivity::Stopped,
        }
    }

    pub fn dot(self) -> DotStatus {
        match self {
            AgentActivity::Idle => DotStatus::Online,
            AgentActivity::Busy => DotStatus::Busy,
            AgentActivity::Waiting => DotStatus::Waiting,
            AgentActivity::Error => DotStatus::Error,
            AgentActivity::Stopped => DotStatus::Offline,
        }
    }

    /// Whether the dot should pulse.
    pub fn animated(self) -> bool {
        matches!(self, AgentActivity::Busy | AgentActivity::Waiting)
    }

    pub fn is_live(self) -> bool {
        !matches!(self, AgentActivity::Stopped)
    }
}

/// Short label for dense rows: `idle`, `thinking`, `bash`, `needs you`, `stopped`, `finished`, `failed`.
pub fn agent_state_short(state: &AgentState) -> String {
    match state {
        AgentState::Idle => "idle".into(),
        AgentState::Thinking => "thinking".into(),
        AgentState::RunningTool { name } => name.clone(),
        AgentState::AwaitingPermission { .. } => "needs you".into(),
        AgentState::Stopped => "stopped".into(),
        AgentState::Finished { .. } => "finished".into(),
        AgentState::Failed { .. } => "failed".into(),
    }
}

/// Longer label for cards: `Idle`, `Thinking…`, `Running bash…`, `Needs approval`, `Stopped`, `Finished: …`, `Failed: …`.
pub fn agent_state_long(state: &AgentState) -> String {
    match state {
        AgentState::Idle => "Idle".into(),
        AgentState::Thinking => "Thinking…".into(),
        AgentState::RunningTool { name } => format!("Running {name}…"),
        AgentState::AwaitingPermission { .. } => "Needs approval".into(),
        AgentState::Stopped => "Stopped".into(),
        AgentState::Finished { summary } => format!("Finished: {summary}"),
        AgentState::Failed { error } => format!("Failed: {error}"),
    }
}

/// Providers offered by the spawn dialog, in display order: (value, label).
pub const PROVIDERS: &[(&str, &str)] = &[
    ("openai", "OpenAI (ChatGPT)"),
    ("xai", "xAI (Grok)"),
    ("claude-code", "Claude Code"),
    ("custom:mock", "Mock (echo)"),
];

/// Fallback default model when the store has no model list for a provider.
pub fn fallback_model(provider: &ProviderId) -> &'static str {
    match provider {
        ProviderId::OpenAi => "gpt-6.3-astra",
        ProviderId::Xai => "grok-4.7",
        ProviderId::ClaudeCode => "opus",
        ProviderId::Custom(name) if name == "mock" => "echo",
        ProviderId::Custom(_) | ProviderId::Hosted(_) => "default",
        ProviderId::OpenRouter => "openrouter/auto",
    }
}

/// Human label of a provider (`OpenAI`, `xAI`, `Claude Code`, `mock`).
pub fn provider_label(provider: &ProviderId) -> String {
    match provider {
        // The sign-in's long display name ("OpenAI (ChatGPT sign-in)") is too long for chips and rows.
        ProviderId::OpenAi => "OpenAI".into(),
        // xAI, Claude Code and the catalog providers carry their own names (`display_name`).
        other => other.display_name(),
    }
}

pub const PERMISSION_MODES: [PermissionMode; 3] = [
    PermissionMode::ReadOnly,
    PermissionMode::WorkspaceWrite,
    PermissionMode::FullAuto,
];

pub fn permission_mode_label(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::ReadOnly => "Read only",
        PermissionMode::WorkspaceWrite => "Workspace",
        PermissionMode::FullAuto => "Full auto",
    }
}

pub fn permission_mode_index(mode: PermissionMode) -> usize {
    PERMISSION_MODES.iter().position(|m| *m == mode).unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::PermissionId;

    #[test]
    fn activity_mapping() {
        assert_eq!(AgentActivity::of(&AgentState::Idle), AgentActivity::Idle);
        assert_eq!(AgentActivity::of(&AgentState::Thinking), AgentActivity::Busy);
        assert_eq!(
            AgentActivity::of(&AgentState::RunningTool { name: "bash".into() }),
            AgentActivity::Busy
        );
        assert_eq!(
            AgentActivity::of(&AgentState::AwaitingPermission {
                request: PermissionId::new()
            }),
            AgentActivity::Waiting
        );
        assert_eq!(
            AgentActivity::of(&AgentState::Failed { error: "x".into() }),
            AgentActivity::Error
        );
        assert_eq!(AgentActivity::of(&AgentState::Stopped), AgentActivity::Stopped);
        assert!(AgentActivity::Busy.animated());
        assert!(!AgentActivity::Stopped.is_live());
        assert_eq!(AgentActivity::Waiting.dot(), DotStatus::Waiting);
    }

    #[test]
    fn labels() {
        assert_eq!(agent_state_short(&AgentState::RunningTool { name: "bash".into() }), "bash");
        assert_eq!(
            agent_state_long(&AgentState::RunningTool { name: "bash".into() }),
            "Running bash…"
        );
        assert_eq!(agent_state_long(&AgentState::Failed { error: "boom".into() }), "Failed: boom");
    }

    #[test]
    fn finished_reads_as_stopped() {
        assert_eq!(AgentActivity::of(&AgentState::Finished { summary: "done".into() }), AgentActivity::Stopped);
        assert_eq!(agent_state_short(&AgentState::Finished { summary: "x".into() }), "finished");
        assert_eq!(agent_state_long(&AgentState::Finished { summary: "done".into() }), "Finished: done");
    }

    #[test]
    fn providers_parse_and_default() {
        for (value, _) in PROVIDERS {
            let p: ProviderId = value.parse().unwrap();
            assert_eq!(p.to_string(), *value);
            assert!(!fallback_model(&p).is_empty());
        }
        assert_eq!(fallback_model(&ProviderId::Custom("mock".into())), "echo");
        assert_eq!(permission_mode_index(PermissionMode::FullAuto), 2);
    }
}
