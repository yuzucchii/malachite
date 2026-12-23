//! The fields a person or a model may write in a plan. One the contract does not have is almost always a misspelt one
//! (`acceptence`, `passResults`): dropped without a word, the plan would run without it.

use super::shown;
use serde_json::{Map, Value};

pub const WORKFLOW: &[&str] = &["name", "goal", "requirements", "context", "phases", "review", "on_failure", "max_parallel"];
pub const PHASE: &[&str] = &["name", "goal", "tasks", "review", "pass_results"];
/// Without what the engine writes (`role`, `of`, `item`, `round`).
pub const TASK: &[&str] = &["name", "goal", "task", "acceptance", "writes", "check", "effort", "each", "each_from", "needs", "model", "guardrails"];
pub const REVIEW: &[&str] = &["angles", "rounds", "effort"];

/// The first field of `o` that is not in `fields`, as an error that says where it is and which there are.
pub fn check(o: &Map<String, Value>, fields: &[&str], at: &str) -> Result<(), String> {
    match o.keys().find(|k| !fields.contains(&k.as_str())) {
        None => Ok(()),
        Some(k) => Err(format!("{at}: unknown field `{}`. The fields are: {}.", shown(k), fields.iter().map(|a| format!("`{a}`")).collect::<Vec<_>>().join(", "))),
    }
}

/// [`check`] for a whole plan written as JSON: what is wrong in it, place by place. (What is no plan at all is said by
/// reading it as a [`super::WorkflowSpec`].)
pub fn unknown(plan: &Value) -> Vec<String> {
    let mut wrong = Vec::new();
    let mut look = |v: &Value, fields: &[&str], at: &str| {
        if let Some(o) = v.as_object() {
            wrong.extend(check(o, fields, at).err());
            if let Some(r) = o.get("review").and_then(Value::as_object) {
                wrong.extend(check(r, REVIEW, &format!("{at}, `review`")).err());
            }
        }
    };
    let list = |v: &Value, key: &str| v.get(key).and_then(Value::as_array).cloned().unwrap_or_default();
    let place = |what: &str, i: usize, v: &Value| match v.get("name").and_then(Value::as_str) {
        Some(n) => format!("{what} {} (\"{}\")", i + 1, shown(n)),
        None => format!("{what} {}", i + 1),
    };
    look(plan, WORKFLOW, "the workflow");
    for (i, p) in list(plan, "phases").iter().enumerate() {
        let at = place("phase", i, p);
        look(p, PHASE, &at);
        for (j, t) in list(p, "tasks").iter().enumerate() {
            look(t, TASK, &format!("{at}, {}", place("task", j, t)));
        }
    }
    wrong
}

#[cfg(test)]
mod tests {
    use super::super::{PhaseSpec, ReviewSpec, TaskRole, TaskSpec, WorkflowSpec};
    use super::*;

    /// Every field of the contract, and no other: a plan with all of them set is written with exactly these.
    #[test]
    fn the_lists_are_the_contract() {
        let some = |s: &str| Some(s.to_string());
        let review = ReviewSpec { angles: vec!["a".into()], rounds: 1, effort: some("high") };
        let task = TaskSpec {
            name: "t".into(),
            goal: "g".into(),
            task: "t".into(),
            acceptance: "a".into(),
            model: some("p:m"),
            effort: some("low"),
            guardrails: Some(crate::tuning::GuardrailPreset::Basic),
            needs: Some(vec![]),
            each: vec!["x".into()],
            each_from: some("y"),
            writes: Some(vec![]),
            check: some("true"),
            role: TaskRole::Checker,
            of: some("t"),
            item: some("x"),
            round: 1,
        };
        let phase = PhaseSpec { name: "p".into(), goal: "g".into(), tasks: vec![task], pass_results: true, review: Some(review.clone()) };
        let plan = WorkflowSpec {
            name: "w".into(),
            goal: "g".into(),
            requirements: vec!["r".into()],
            context: "c".into(),
            phases: vec![phase],
            on_failure: Default::default(),
            max_parallel: Some(1),
            review: Some(review),
        };
        let plan = serde_json::to_value(plan).unwrap();
        let (phase, engine) = (&plan["phases"][0], ["role", "of", "item", "round"]);
        for (written, fields, more) in [(&plan, WORKFLOW, &[][..]), (phase, PHASE, &[]), (&phase["tasks"][0], TASK, &engine), (&plan["review"], REVIEW, &[])] {
            let mut keys: Vec<&str> = written.as_object().unwrap().keys().map(String::as_str).collect();
            let mut want: Vec<&str> = fields.iter().chain(more).copied().collect();
            keys.sort();
            want.sort();
            assert_eq!(keys, want);
        }
    }

    #[test]
    fn a_misspelt_field_is_named_with_its_place() {
        let plan = serde_json::json!({
            "name": "w", "max_paralel": 3, "review": {"round": 2},
            "phases": [{"name": "p", "tasks": [{"name": "t", "acceptence": "x"}, {"role": "checker"}]}, "nothing"]
        });
        let wrong = unknown(&plan);
        assert_eq!(wrong.len(), 4, "{wrong:#?}");
        assert!(wrong[0].starts_with("the workflow: unknown field `max_paralel`. The fields are: `name`, "), "{wrong:#?}");
        assert!(wrong[1].starts_with("the workflow, `review`: unknown field `round`."));
        assert!(wrong[2].starts_with("phase 1 (\"p\"), task 1 (\"t\"): unknown field `acceptence`."));
        assert!(wrong[3].starts_with("phase 1 (\"p\"), task 2: unknown field `role`."));
    }
}
