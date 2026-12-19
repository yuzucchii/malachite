//! Which guardrail preset an agent runs with (docs/specs/providers.md §7.3).
//!
//! Order: the agent's own choice, then the global default setting (`agents.guardrails.default`), then the system
//! category (agents that build Malachite's own features get High), then the model's intelligence
//! ([`GuardrailPreset::for_intelligence`]: 27 and up run free, the rest are guarded), and for a model with no known
//! intelligence a guess from its name, size and price ([`mlc_providers::intelligence`]).
//!
//! Called once per turn, so it does one settings read and a stat of the workspace marker, nothing more.

use crate::core::Core;
use mlc_protocol::*;

/// What the Claude Code CLI's models count as when nothing else says: they are capable, and the table has no row for
/// them under the CLI's own aliases (`sonnet`, `opus`).
const CLAUDE_CODE_INTELLIGENCE: f32 = 60.0;

pub(crate) fn resolve(core: &Core, info: &AgentInfo, model: Option<&ModelInfo>) -> (GuardrailPreset, PresetSource) {
    if let Some(p) = info.spec.tuning.guardrails {
        return (p, PresetSource::Agent);
    }
    if let Some(p) = default_setting(core) {
        return (p, PresetSource::Setting);
    }
    if is_system_agent(core, info) {
        return (GuardrailPreset::High, PresetSource::SystemCategory);
    }
    (GuardrailPreset::for_intelligence(intelligence(info, model)), PresetSource::Model)
}

/// The global default; a value that is not a preset name (hand-edited settings, a newer client) counts as unset, so a
/// typo falls back to the model's own default instead of silently freeing or locking every agent.
fn default_setting(core: &Core) -> Option<GuardrailPreset> {
    let v = core.store.get_setting(mlc_protocol::tuning::settings::GUARDRAILS_DEFAULT).ok().flatten()?;
    v.as_str()?.trim().parse().ok()
}

fn is_system_agent(core: &Core, info: &AgentInfo) -> bool {
    mlc_agent::prompt::is_system_workspace(&info.workdir) || crate::system::category_id(core) == Some(info.category)
}

/// `None` is an unknown model, which [`GuardrailPreset::for_intelligence`] guards.
fn intelligence(info: &AgentInfo, model: Option<&ModelInfo>) -> Option<f32> {
    let caps = model.map(|m| &m.caps);
    if let Some(i) = caps.and_then(|c| c.intelligence) {
        return Some(i);
    }
    let provider = model.map(|m| &m.provider).unwrap_or(&info.spec.provider);
    if *provider == ProviderId::ClaudeCode {
        return Some(CLAUDE_CODE_INTELLIGENCE);
    }
    let id = model.map(|m| m.id.as_str()).unwrap_or(info.spec.model.as_str());
    let price = caps.and_then(|c| c.price.as_ref()).and_then(|p| p.input);
    mlc_providers::intelligence::of(id, price, caps.is_some_and(|c| c.open_weight))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_auth::{AuthManager, MemoryTokenStore};
    use std::path::Path;
    use std::sync::Arc;

    fn core(dir: &Path) -> Core {
        let cfg = crate::config::DaemonConfig::with_data_dir(dir);
        let store = mlc_store::Store::open(cfg.db_path()).unwrap();
        let auth = AuthManager::new(vec![], Arc::new(MemoryTokenStore::new()));
        Core::new(cfg, store, mlc_policy::Policy::new(), auth, Default::default())
    }

    fn agent(provider: ProviderId, model: &str, workdir: &Path) -> AgentInfo {
        AgentInfo {
            id: AgentId::new(),
            category: CategoryId::new(),
            room: Room::channel(ChannelId::new()),
            spec: AgentSpec {
                name: "a".into(),
                provider,
                model: model.into(),
                system_prompt: None,
                permission_mode: PermissionMode::WorkspaceWrite,
                reasoning_effort: None,
                tuning: Default::default(),
            },
            state: AgentState::Idle,
            branch: "agent/a".into(),
            workdir: workdir.to_path_buf(),
            input_tokens: 0,
            output_tokens: 0,
            created_ms: 1,
            meta: Default::default(),
        }
    }

    fn model(provider: ProviderId, id: &str, intelligence: Option<f32>) -> ModelInfo {
        let mut m = ModelInfo { provider, id: id.into(), display_name: id.into(), context_window: 100_000, supports_reasoning: false, caps: Default::default() };
        m.caps.intelligence = intelligence;
        m
    }

    fn set(core: &Core, v: serde_json::Value) { core.store.set_setting(mlc_protocol::tuning::settings::GUARDRAILS_DEFAULT, &v).unwrap(); }

    fn mock() -> ProviderId { ProviderId::Custom("mock".into()) }

    #[test]
    fn the_agents_own_choice_beats_everything() {
        let d = tempfile::tempdir().unwrap();
        let c = core(d.path());
        set(&c, "high".into());
        std::fs::write(d.path().join(mlc_agent::prompt::SYSTEM_MARKER), "").unwrap();
        let mut a = agent(mock(), "x", d.path());
        a.spec.tuning.guardrails = Some(GuardrailPreset::Basic);
        assert_eq!(resolve(&c, &a, Some(&model(mock(), "x", Some(1.0)))), (GuardrailPreset::Basic, PresetSource::Agent));
    }

    #[test]
    fn the_setting_beats_the_system_category_and_the_model() {
        let d = tempfile::tempdir().unwrap();
        let c = core(d.path());
        set(&c, " Moderate ".into());
        std::fs::write(d.path().join(mlc_agent::prompt::SYSTEM_MARKER), "").unwrap();
        let a = agent(mock(), "x", d.path());
        assert_eq!(resolve(&c, &a, Some(&model(mock(), "x", Some(90.0)))), (GuardrailPreset::Moderate, PresetSource::Setting));
    }

    #[test]
    fn a_bad_setting_is_ignored() {
        let d = tempfile::tempdir().unwrap();
        let c = core(d.path());
        let a = agent(mock(), "x", d.path());
        let m = model(mock(), "x", Some(50.0));
        for bad in [serde_json::json!("turbo"), serde_json::json!(3), serde_json::json!(null), serde_json::json!({"p": "high"}), serde_json::json!("")] {
            set(&c, bad.clone());
            assert_eq!(resolve(&c, &a, Some(&m)), (GuardrailPreset::Basic, PresetSource::Model), "{bad}");
        }
    }

    #[test]
    fn a_system_workspace_runs_high() {
        let d = tempfile::tempdir().unwrap();
        let c = core(d.path());
        let work = d.path().join("work");
        std::fs::create_dir(&work).unwrap();
        let a = agent(mock(), "x", &work);
        assert_eq!(resolve(&c, &a, Some(&model(mock(), "x", Some(90.0)))).1, PresetSource::Model);
        std::fs::write(work.join(mlc_agent::prompt::SYSTEM_MARKER), "").unwrap();
        assert_eq!(resolve(&c, &a, Some(&model(mock(), "x", Some(90.0)))), (GuardrailPreset::High, PresetSource::SystemCategory));
    }

    #[test]
    fn an_agent_of_the_system_category_runs_high() {
        let d = tempfile::tempdir().unwrap();
        let c = core(d.path());
        let cat = Category { id: CategoryId::new(), name: "Malachite".into(), root: d.path().join("root"), position: 0, created_ms: 1 };
        c.store.insert_category(&cat).unwrap();
        c.store.set_setting(crate::system::CATEGORY_SETTING, &serde_json::to_value(cat.id).unwrap()).unwrap();
        let mut a = agent(mock(), "x", &d.path().join("nowhere"));
        assert_eq!(resolve(&c, &a, None).1, PresetSource::Model);
        a.category = cat.id;
        assert_eq!(resolve(&c, &a, None), (GuardrailPreset::High, PresetSource::SystemCategory));
    }

    #[test]
    fn intelligence_27_is_the_boundary() {
        let d = tempfile::tempdir().unwrap();
        let c = core(d.path());
        let a = agent(mock(), "x", d.path());
        for (i, want) in [(27.0, GuardrailPreset::Basic), (26.99, GuardrailPreset::Moderate), (27.01, GuardrailPreset::Basic), (0.0, GuardrailPreset::Moderate), (f32::NAN, GuardrailPreset::Moderate)] {
            assert_eq!(resolve(&c, &a, Some(&model(mock(), "x", Some(i)))), (want, PresetSource::Model), "{i}");
        }
    }

    #[test]
    fn a_model_with_no_intelligence_and_no_guess_is_moderate() {
        let d = tempfile::tempdir().unwrap();
        let c = core(d.path());
        let a = agent(mock(), "zz-no-such-model-9000", d.path());
        assert_eq!(resolve(&c, &a, None), (GuardrailPreset::Moderate, PresetSource::Model));
        assert_eq!(resolve(&c, &a, Some(&model(mock(), "zz-no-such-model-9000", None))), (GuardrailPreset::Moderate, PresetSource::Model));
    }

    #[test]
    fn claude_code_models_are_capable_unless_the_catalog_says_otherwise() {
        let d = tempfile::tempdir().unwrap();
        let c = core(d.path());
        let a = agent(ProviderId::ClaudeCode, "sonnet", d.path());
        assert_eq!(resolve(&c, &a, None), (GuardrailPreset::Basic, PresetSource::Model));
        assert_eq!(resolve(&c, &a, Some(&model(ProviderId::ClaudeCode, "haiku", None))).0, GuardrailPreset::Basic);
        assert_eq!(resolve(&c, &a, Some(&model(ProviderId::ClaudeCode, "haiku", Some(20.0)))).0, GuardrailPreset::Moderate);
    }

    #[test]
    fn without_a_model_info_the_spec_id_goes_through_the_table() {
        let d = tempfile::tempdir().unwrap();
        let c = core(d.path());
        // Whatever the table says about this id must be what the preset follows.
        let id = "openai/gpt-4o-mini";
        let a = agent(mock(), id, d.path());
        let want = GuardrailPreset::for_intelligence(mlc_providers::intelligence::of(id, None, false));
        assert_eq!(resolve(&c, &a, None), (want, PresetSource::Model));
    }
}
