//! `finish_task` of a workflow's agent (docs/specs/pragma-engine.md §7, §9): the one ending tool every agent has, with the
//! fields its place in the workflow needs ([`TaskForm`]).
//!
//! What an agent found, answers and lists arrives as data, never as prose somebody has to read: mlcd checks it while the
//! call runs ([`TaskForm::check`] with what the agent was given) and refuses a report without evidence with words the
//! agent can act on in the same turn.

use super::{def, obj};
use mlc_protocol::workflow::review::{Answer, Finding, Severity, Verdict, MAX_FINDINGS};
use mlc_protocol::{TaskForm, TaskReport, TaskRole, ToolDef};
use serde_json::{json, Map, Value};

const FINISH: &str = "Call this once your task is done, or cannot be done: it commits what is not committed yet and reports. The first line of `summary` is the outcome in one sentence, because most others read only that. A summary that starts with \"FAILED:\" says that the task cannot be done, and why. An incomplete report is refused with what is missing: complete it and call again.";

/// The definition for an agent with this form. It never changes while the agent lives.
pub(crate) fn def_for(form: &TaskForm) -> ToolDef {
    let look = form.role.looks();
    let mut props = Map::new();
    let mut required = vec!["summary"];
    let summary = if look {
        "What you ran and what it showed, and doubts you could not prove."
    } else {
        "The outcome in the first line. Then what you changed, what you ran and what it printed, what is open or uncertain."
    };
    props.insert("summary".into(), json!({"type": "string", "description": summary}));
    if look {
        props.insert(
            "findings".into(),
            json!({
                "type": "array", "maxItems": MAX_FINDINGS,
                "description": "Every defect you showed; [] when you looked and found none.",
                "items": {
                    "type": "object",
                    "properties": {
                        "title": {"type": "string", "description": "One sentence: what is wrong."},
                        "where": {"type": "string", "description": "path:line of the place to change, or the command."},
                        "evidence": {"type": "string", "description": "The command and what it printed, or the lines and the input that breaks them."},
                        "severity": {"type": "string", "enum": ["blocker", "minor"], "description": "blocker: the task, its acceptance or a requirement is not met, something that worked is broken, data or security is at risk. minor: everything else."}
                    },
                    "required": ["title", "where", "evidence", "severity"],
                    "additionalProperties": false
                }
            }),
        );
        required.push("findings");
    }
    let answers = match form.role {
        TaskRole::Checker | TaskRole::Reviewer => "One entry for each finding (F1, ...) and requirement (R1, ...) you were given. fixed: it is gone; a requirement: it is met, and you saw it. refuted: it is not real. open: it is still there; a requirement: what is missing.",
        TaskRole::Fixer => "One entry for each finding you were given. fixed: what you changed, and the check that failed before and passes now. refuted: what shows that it is not real. open: it is real and not fixed, and what stops you.",
        _ => "Only when you were given findings (F1, ...): one entry for each. fixed: what you changed, and the check that failed before and passes now. refuted: what shows that it is not real. open: it is real and not fixed, and what stops you.",
    };
    props.insert(
        "answers".into(),
        json!({
            "type": "array", "description": answers,
            "items": {
                "type": "object",
                "properties": {
                    "id": {"type": "string"},
                    "status": {"type": "string", "enum": ["fixed", "refuted", "open"]},
                    "evidence": {"type": "string"}
                },
                "required": ["id", "status", "evidence"],
                "additionalProperties": false
            }
        }),
    );
    if form.role == TaskRole::Fixer {
        required.push("answers");
    }
    if form.items {
        props.insert("items".into(), json!({"type": "array", "items": {"type": "string"}, "description": "One agent is started per entry: each a complete line of its own, the same thing only once. [] when there is nothing."}));
        required.push("items");
    }
    if form.role == TaskRole::Worker {
        props.insert("replan".into(), json!({"type": "string", "description": "Only when you found that the plan of the OTHER agents is wrong (an interface that cannot work, work nobody has): what has to change. Leave it out otherwise."}));
    }
    def("finish_task", FINISH, obj(Value::Object(props), &required))
}

/// The arguments as a report. Errors name the entry and the field; what is missing or thin is [`TaskForm::check`]'s.
pub(crate) fn parse(form: &TaskForm, input: &Value) -> Result<TaskReport, String> {
    let text = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(|s| s.trim().to_string()).unwrap_or_default();
    let mut r = TaskReport { summary: text(input, "summary"), ..Default::default() };
    if form.role.looks() {
        r.findings = match array(input, "findings")? {
            None => None,
            Some(all) => {
                let mut out = Vec::with_capacity(all.len());
                for (i, f) in all.iter().enumerate() {
                    if !f.is_object() {
                        return Err(format!("finding {} must be an object with `title`, `where`, `evidence` and `severity`", i + 1));
                    }
                    let severity = text(f, "severity");
                    let severity = if severity.is_empty() { Severity::default() } else { Severity::read(&severity).ok_or_else(|| format!("finding {}: `severity` must be blocker or minor, got `{severity}`", i + 1))? };
                    out.push(Finding { title: text(f, "title"), place: text(f, "where"), evidence: text(f, "evidence"), severity });
                }
                Some(out)
            }
        };
    }
    for (i, a) in array(input, "answers")?.unwrap_or_default().iter().enumerate() {
        let id = text(a, "id").to_ascii_uppercase();
        if id.is_empty() {
            return Err(format!("answer {}: missing `id` (F1, R2, ...)", i + 1));
        }
        let status = text(a, "status");
        let status = Verdict::read(&status).ok_or_else(|| format!("{id}: `status` must be fixed, refuted or open, got `{status}`"))?;
        r.answers.push(Answer { id, status, evidence: text(a, "evidence") });
    }
    if form.items {
        r.items = match array(input, "items")? {
            None => None,
            Some(all) => Some(all.iter().enumerate().map(|(i, v)| v.as_str().map(|s| s.trim().to_string()).ok_or_else(|| format!("entry {} of `items` must be a string", i + 1))).collect::<Result<_, _>>()?),
        };
    }
    // Models fill in fields they are shown: no reason is no reason.
    let replan = text(input, "replan");
    let says_nothing = ["", "none", "no", "n/a", "na", "-", "nothing", "null", "not needed", "no change", "no changes"].contains(&replan.trim_end_matches('.').to_lowercase().as_str());
    if form.role == TaskRole::Worker && !says_nothing {
        r.replan = Some(replan);
    }
    Ok(r)
}

/// An array, also when it was sent as a JSON string.
fn array(input: &Value, key: &str) -> Result<Option<Vec<Value>>, String> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(a)) => Ok(Some(a.clone())),
        Some(Value::String(s)) if s.trim_start().starts_with('[') => serde_json::from_str(s).map(Some).map_err(|_| format!("`{key}` is a string that is not a complete JSON array: give the array itself")),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(Some(Vec::new())),
        Some(_) => Err(format!("`{key}` must be an array")),
    }
}
