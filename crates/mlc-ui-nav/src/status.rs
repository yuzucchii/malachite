//! Agent presence: map [`AgentState`] (and the hold in its meta) to a coarse activity + labels (pure),
//! plus small provider/permission-mode helpers shared by the widgets.

use mlc_protocol::usage::{HoldReason, UsageHold};
use mlc_protocol::{AgentInfo, AgentMeta, AgentState, PermissionMode, ProviderId};
use mlc_ui_kit::DotStatus;

/// Coarse agent activity used for presence dots.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AgentActivity {
    Idle,
    Busy,
    /// Waiting for a human (permission prompt), or on hold: for a usage limit's reset, the owner or a raised cap
    /// (docs/specs/usage.md §5; only [`AgentActivity::with_meta`] and [`AgentActivity::of_agent`] see holds).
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

    /// [`Self::of`], except that an agent on hold is [`AgentActivity::Waiting`], not idle, failed or stopped: it
    /// continues when the limit resets or the owner resumes it, and what is sent to it meanwhile waits too. A busy
    /// agent stays busy, a finished or fired one stays stopped (its work is over).
    pub fn with_meta(state: &AgentState, meta: &AgentMeta) -> Self {
        let base = Self::of(state);
        if holds(state, meta) && base != AgentActivity::Busy { AgentActivity::Waiting } else { base }
    }

    /// [`Self::with_meta`] of an agent.
    pub fn of_agent(a: &AgentInfo) -> Self { Self::with_meta(&a.state, &a.meta) }

    /// This activity, or [`AgentActivity::Waiting`] when `a` is on hold and not busy. For an activity worked out
    /// from more than the state (a permission request that has not reached the state yet).
    pub fn held(self, a: &AgentInfo) -> Self {
        if holds(&a.state, &a.meta) && self != AgentActivity::Busy { AgentActivity::Waiting } else { self }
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

/// The hold an activity shows: an agent on hold that has not finished and was not fired.
fn holds(state: &AgentState, meta: &AgentMeta) -> bool {
    meta.hold.is_some() && meta.fired.is_none() && !matches!(state, AgentState::Finished { .. })
}

/// The hold a label names: not while the agent works or asks for a permission (that says more).
pub(crate) fn shown_hold(a: &AgentInfo) -> Option<&UsageHold> {
    let plain = matches!(AgentActivity::of(&a.state), AgentActivity::Idle | AgentActivity::Error | AgentActivity::Stopped);
    a.meta.hold.as_ref().filter(|_| plain && holds(&a.state, &a.meta))
}

/// [`agent_state_short`], or what an agent on hold waits for: `waiting`, `paused`, `at its cap`. The store's
/// `hold_label` says when it resumes; this needs only the agent.
pub fn agent_label_short(a: &AgentInfo) -> String {
    match shown_hold(a) {
        Some(h) => match h.reason {
            HoldReason::SpendCap => "at its cap".into(),
            HoldReason::PauseOnWarning => "paused".into(),
            HoldReason::LimitReached | HoldReason::Other => "waiting".into(),
        },
        _ => agent_state_short(&a.state),
    }
}

/// [`agent_state_long`], or what an agent on hold waits for: `Waiting for its usage limit to reset`, `Paused near
/// its usage limit`, `Stopped at its $5.00 cap: $5.03 spent`. The store's `hold_status` says more (the window and
/// the time); this needs only the agent.
pub fn agent_label_long(a: &AgentInfo) -> String {
    match shown_hold(a) {
        Some(h) => {
            let note = h.note.as_deref().map(str::trim).filter(|n| !n.is_empty());
            match h.reason {
                HoldReason::SpendCap => note.unwrap_or("Stopped at its spending cap").to_string(),
                HoldReason::PauseOnWarning => "Paused near its usage limit".into(),
                HoldReason::LimitReached if h.auto_resumes() => "Waiting for its usage limit to reset".into(),
                HoldReason::LimitReached => "Waiting for you to resume it".into(),
                HoldReason::Other => "Waiting".into(),
            }
        }
        None => agent_state_long(&a.state),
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

    fn agent(state: AgentState, hold: Option<UsageHold>) -> AgentInfo {
        use mlc_protocol::{AgentId, AgentSpec, CategoryId, ChannelId, Room};
        AgentInfo {
            id: AgentId::new(),
            category: CategoryId::new(),
            room: Room::channel(ChannelId::new()),
            spec: AgentSpec {
                name: "Quill".into(),
                provider: ProviderId::ClaudeCode,
                model: "sonnet".into(),
                system_prompt: None,
                permission_mode: PermissionMode::WorkspaceWrite,
                reasoning_effort: None,
                tuning: Default::default(),
            },
            state,
            branch: "agent/quill".into(),
            workdir: "/tmp/w".into(),
            input_tokens: 0,
            output_tokens: 0,
            created_ms: 1,
            meta: AgentMeta { hold, ..Default::default() },
        }
    }

    fn limit() -> UsageHold {
        let mut h = UsageHold::new(ProviderId::ClaudeCode, "me@example.com", HoldReason::LimitReached, 1_000);
        h.until_ms = Some(9_000);
        h
    }

    #[test]
    fn a_held_agent_waits() {
        // Idle, failed or stopped on hold: the Waiting dot, not Online, Error or Offline.
        for state in [AgentState::Idle, AgentState::Failed { error: "limit".into() }, AgentState::Stopped] {
            let a = agent(state.clone(), Some(limit()));
            assert_eq!(AgentActivity::of_agent(&a), AgentActivity::Waiting, "{state:?}");
            assert_eq!(AgentActivity::of_agent(&a).dot(), DotStatus::Waiting);
            assert_eq!(AgentActivity::of(&state), AgentActivity::with_meta(&state, &AgentMeta::default()), "no hold: the state alone");
            assert_eq!(agent_label_short(&a), "waiting");
            assert_eq!(agent_label_long(&a), "Waiting for its usage limit to reset");
        }
        // Working, asking or done: that says more.
        let busy = agent(AgentState::Thinking, Some(limit()));
        assert_eq!(AgentActivity::of_agent(&busy), AgentActivity::Busy);
        assert_eq!(agent_label_short(&busy), "thinking");
        let asking = agent(AgentState::AwaitingPermission { request: PermissionId::new() }, Some(limit()));
        assert_eq!(AgentActivity::of_agent(&asking), AgentActivity::Waiting);
        assert_eq!(agent_label_long(&asking), "Needs approval");
        let done = agent(AgentState::Finished { summary: "done".into() }, Some(limit()));
        assert_eq!(AgentActivity::of_agent(&done), AgentActivity::Stopped);
        assert_eq!(agent_label_short(&done), "finished");
        let mut fired = agent(AgentState::Stopped, Some(limit()));
        fired.meta.fired = Some(mlc_protocol::Fired { reason: "idle".into(), by: None, ms: 2 });
        assert_eq!(AgentActivity::of_agent(&fired), AgentActivity::Stopped);
        assert_eq!(agent_label_long(&fired), "Stopped");
        // `held` keeps what a permission request says and a busy agent's work.
        let idle = agent(AgentState::Idle, Some(limit()));
        assert_eq!(AgentActivity::Idle.held(&idle), AgentActivity::Waiting);
        assert_eq!(AgentActivity::Busy.held(&idle), AgentActivity::Busy);
        assert_eq!(AgentActivity::Idle.held(&agent(AgentState::Idle, None)), AgentActivity::Idle);
    }

    #[test]
    fn hold_labels_name_the_reason() {
        let mut cap = UsageHold::new(ProviderId::OpenRouter, "key", HoldReason::SpendCap, 1);
        assert_eq!(agent_label_short(&agent(AgentState::Idle, Some(cap.clone()))), "at its cap");
        assert_eq!(agent_label_long(&agent(AgentState::Idle, Some(cap.clone()))), "Stopped at its spending cap");
        cap.note = Some("Stopped at its $5.00 cap: $5.03 spent".into());
        assert_eq!(agent_label_long(&agent(AgentState::Idle, Some(cap))), "Stopped at its $5.00 cap: $5.03 spent");
        let pause = UsageHold::new(ProviderId::ClaudeCode, "me", HoldReason::PauseOnWarning, 1);
        assert_eq!(agent_label_short(&agent(AgentState::Idle, Some(pause.clone()))), "paused");
        assert_eq!(agent_label_long(&agent(AgentState::Idle, Some(pause))), "Paused near its usage limit");
        // No reset time (or held again too often): it waits for the owner.
        let owner = UsageHold::new(ProviderId::ClaudeCode, "me", HoldReason::LimitReached, 1);
        assert_eq!(agent_label_long(&agent(AgentState::Idle, Some(owner))), "Waiting for you to resume it");
        let other = UsageHold::new(ProviderId::ClaudeCode, "me", HoldReason::Other, 1);
        assert_eq!(agent_label_short(&agent(AgentState::Idle, Some(other.clone()))), "waiting");
        assert_eq!(agent_label_long(&agent(AgentState::Idle, Some(other))), "Waiting");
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
