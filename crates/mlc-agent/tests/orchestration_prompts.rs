//! The orchestration guidance (docs/specs/providers.md §8): every preset's prompt, the Chordinator's prompt and the
//! `spawn_agent` description tell agents to give spawned agents a clear purpose and goal, and to work in phases.

use mlc_agent::preset::{external_prompt, system_prompt};
use mlc_agent::prompt::{coordinator_system_prompt, DEFAULT_COORDINATOR_PROMPT};
use mlc_agent::{prompt::PromptOptions, AgentCtx};
use mlc_protocol::{AgentId, CategoryId, ChannelId, GuardrailPreset, PermissionMode, Room};

const ALL: [GuardrailPreset; 3] = [GuardrailPreset::Basic, GuardrailPreset::Moderate, GuardrailPreset::High];

fn ctx(name: &str) -> AgentCtx {
    AgentCtx {
        agent: AgentId::new(),
        name: name.into(),
        category: CategoryId::new(),
        room: Room::channel(ChannelId::new()),
        branch: "agent/x".into(),
        workdir: "/work".into(),
        mode: PermissionMode::WorkspaceWrite,
    }
}

/// The text of the "Spawning agents" section.
fn spawning(p: &str) -> &str {
    let s = p.split("## Spawning agents\n").nth(1).expect("a spawning section");
    s.split("\n## ").next().unwrap_or(s)
}

#[test]
fn every_preset_teaches_phases_and_targeted_tasks() {
    let c = ctx("worker");
    let opts = PromptOptions::default();
    for preset in ALL {
        for external in [false, true] {
            let p = if external { external_prompt(preset, &c, &opts) } else { system_prompt(preset, &c, &opts) };
            let what = format!("{preset:?} external={external}\n{p}");
            let section = spawning(&p);
            let lower = section.to_lowercase();
            for needle in ["phase", "goal", "self-contained", "acceptance", "end your turn", "only it may edit", "work on the backend"] {
                assert!(lower.contains(needle), "{needle:?} missing from the spawning section: {what}");
            }
            let list_children = if external { "mcp__malachite__list_children" } else { "`list_children`" };
            assert!(section.contains(list_children) && section.contains("fire_child"), "{what}");
            let words = section.split_whitespace().count();
            if preset == GuardrailPreset::Basic {
                assert!(!section.contains("\n1. ") && !section.contains("\n\n"), "Basic gets one paragraph: {what}");
                assert!((90..=160).contains(&words), "Basic's paragraph is {words} words");
            } else {
                for n in 1..=6 {
                    assert!(section.contains(&format!("\n{n}. ")), "rule {n} missing: {what}");
                }
                assert!(!section.contains("\n7. "), "Moderate gets five or six short rules: {what}");
            }
        }
    }
}

#[test]
fn the_high_guide_has_the_two_worked_examples_and_only_high() {
    let c = ctx("worker");
    let opts = PromptOptions::default();
    let high = system_prompt(GuardrailPreset::High, &c, &opts);
    for needle in ["## 8. Orchestration", "Example A", "3 phases", "Example B", "2 phases", "Phase 3", "Anti-patterns"] {
        assert!(high.contains(needle), "{needle:?} missing from High");
    }
    for preset in [GuardrailPreset::Basic, GuardrailPreset::Moderate] {
        assert!(!system_prompt(preset, &c, &opts).contains("Example A"), "{preset:?}");
    }
}

#[test]
fn the_chordinator_hands_out_one_goal_per_agent_with_acceptance_criteria() {
    for text in [DEFAULT_COORDINATOR_PROMPT.to_string(), coordinator_system_prompt(&ctx("chordinator"), "")] {
        let lower = text.to_lowercase();
        for needle in ["goal", "acceptance criteria", "phases", "assign_task", "agent_status"] {
            assert!(lower.contains(needle), "{needle:?} missing from the Chordinator prompt");
        }
    }
    // A user-edited role replaces the default text; the generated part around it stays.
    assert!(coordinator_system_prompt(&ctx("chordinator"), "My own role.").starts_with("My own role."));
}

#[test]
fn the_spawn_tool_asks_for_a_targeted_task() {
    let spawn = mlc_agent::tool_defs(false).into_iter().find(|d| d.name == "spawn_agent").expect("spawn_agent");
    let d = spawn.description.to_lowercase();
    for needle in ["one targeted task", "goal", "acceptance criteria", "phase", "self-contained"] {
        assert!(d.contains(needle), "{needle:?} missing from the spawn_agent description");
    }
    // The schema is unchanged: one required field.
    assert_eq!(spawn.input_schema["required"], serde_json::json!(["task"]));
}

#[test]
fn prompts_are_deterministic() {
    let c = ctx("worker");
    let opts = PromptOptions::default();
    for preset in ALL {
        assert_eq!(system_prompt(preset, &c, &opts), system_prompt(preset, &c, &opts));
        assert_eq!(external_prompt(preset, &c, &opts), external_prompt(preset, &c, &opts));
    }
}
