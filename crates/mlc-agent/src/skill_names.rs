//! Tool names of the skills, plan and media features (docs/specs/skills.md section 6). Only names live here: the
//! definitions, validation and the `run_tool` arms belong to the tools module, which adds these to `ALL_TOOLS` and
//! `EXTERNAL_TOOLS` and offers each group only when the matching `AgentEnv::*_enabled()` says so.

/// Offered when `AgentEnv::skills_enabled()`.
pub const SKILL_TOOLS: &[&str] = &["skill_install", "skill_list", "skill_load", "skill_run"];
/// Offered when `AgentEnv::decisions_enabled()`.
pub const DECISION_TOOLS: &[&str] = &["submit_plan", "ask_user"];
/// Offered when `AgentEnv::media_enabled()`.
pub const MEDIA_TOOLS: &[&str] = &["send_media", "convert_media", "remove_background"];
