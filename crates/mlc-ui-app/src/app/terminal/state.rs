//! What a terminal widget saves with the layout (`Widget::save_state`) and how it reads it back.
//!
//! ```json
//! { "v": 1, "category": "<id>",                       // optional: pinned project
//!   "sessions": [ { "category": "<id>", "cwd": "/abs/dir", "history": ["ls"], "draft": "git sta" } ] }
//! ```
//! Never saved: the transcript (it can hold secrets and the layout poll would re-serialize up to
//! 5000 rows every 2 s), running processes and sub-zero owners. The saved text is untrusted when
//! read back (the setting is a plain file): every field is bounded and a wrong type falls back
//! to its default instead of failing.
use std::path::{Component, Path};

use mlc_protocol::CategoryId;
use serde_json::{Value, json};

/// Sessions kept per terminal, most recently used first.
pub(super) const MAX_SESSIONS: usize = 6;
/// History lines kept per session (newest last) and their length.
pub(super) const MAX_HISTORY: usize = 64;
const HISTORY_CHARS: usize = 400;
/// The unsent line of a session.
pub(super) const DRAFT_CHARS: usize = 2000;
const CWD_CHARS: usize = 4096;
const VERSION: u64 = 1;

/// One session as saved.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Saved {
    pub category: Option<CategoryId>,
    /// Process mode: an absolute folder. Simulated: a folder relative to the project root.
    pub cwd: String,
    pub history: Vec<String>,
    pub draft: String,
}

/// A saved terminal, bounded.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Restored {
    pub pinned: Option<CategoryId>,
    pub sessions: Vec<Saved>,
}

fn cut(text: &str, chars: usize) -> String { text.chars().take(chars).collect() }

/// A history line that probably holds a credential is not saved (best effort, not a guarantee):
/// an `Authorization:` header, a `Bearer ` token, or an assignment `NAME=value` whose name
/// mentions a key, token, secret, password or auth.
pub(super) fn sensitive(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    if lower.contains("authorization:") || lower.contains("bearer ") {
        return true;
    }
    line.split_whitespace().any(|word| {
        let Some((name, _)) = word.split_once('=') else { return false };
        let name = name.trim_start_matches('-');
        !name.is_empty()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            && ["KEY", "TOKEN", "SECRET", "PASSWORD", "PASSWD", "AUTH"].iter().any(|word| name.to_ascii_uppercase().contains(word))
    })
}

/// Keeps a saved folder only when it is plausible for the mode; `""` means "the project root".
fn clean_cwd(cwd: &str, process: bool) -> String {
    if cwd.is_empty() || cwd.len() > CWD_CHARS || cwd.contains('\0') {
        return String::new();
    }
    let path = Path::new(cwd);
    if process {
        // Absolute, as the runner needs it; anything else falls back to the root.
        return if path.is_absolute() { cwd.to_owned() } else { String::new() };
    }
    // Simulated: project-relative, never leaving the project.
    if path.components().all(|c| matches!(c, Component::Normal(_))) { cwd.to_owned() } else { String::new() }
}

fn category(value: Option<&Value>) -> Option<CategoryId> { value?.as_str()?.parse().ok() }

/// Reads a saved state. Never fails and never panics.
pub(super) fn parse(state: &Value, process: bool) -> Restored {
    let pinned = category(state.get("category"));
    let mut sessions: Vec<Saved> = Vec::new();
    for entry in state.get("sessions").and_then(Value::as_array).into_iter().flatten() {
        if sessions.len() == MAX_SESSIONS {
            break;
        }
        // A session without a project has nowhere to live; two of one project keep the newest.
        let Some(id) = category(entry.get("category")) else { continue };
        if sessions.iter().any(|s| s.category == Some(id)) {
            continue;
        }
        let history: Vec<String> = entry
            .get("history")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|line| cut(line, HISTORY_CHARS))
            .filter(|line| !line.trim().is_empty())
            .collect();
        let skip = history.len().saturating_sub(MAX_HISTORY);
        sessions.push(Saved {
            category: Some(id),
            cwd: clean_cwd(entry.get("cwd").and_then(Value::as_str).unwrap_or_default(), process),
            history: history.into_iter().skip(skip).collect(),
            draft: cut(entry.get("draft").and_then(Value::as_str).unwrap_or_default(), DRAFT_CHARS),
        });
    }
    Restored { pinned, sessions }
}

/// The saved form of a terminal: `sessions` most recently used first.
pub(super) fn encode(pinned: Option<CategoryId>, sessions: &[Saved]) -> Value {
    let mut state = json!({ "v": VERSION });
    if let Some(id) = pinned {
        state["category"] = json!(id.to_string());
    }
    let sessions: Vec<Value> = sessions
        .iter()
        .take(MAX_SESSIONS)
        .filter_map(|s| {
            let id = s.category?;
            let history: Vec<&str> = s.history.iter().map(String::as_str).filter(|line| !sensitive(line)).collect();
            let skip = history.len().saturating_sub(MAX_HISTORY);
            Some(json!({
                "category": id.to_string(),
                "cwd": s.cwd,
                "history": &history[skip..],
                "draft": if sensitive(&s.draft) { "" } else { &s.draft },
            }))
        })
        .collect();
    if !sessions.is_empty() {
        state["sessions"] = Value::Array(sessions);
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_do_not_reach_the_saved_history() {
        for line in [
            "curl -H 'Authorization: Basic abc' x",
            "curl -H \"authorization: x\" x",
            "echo Bearer abc",
            "OPENAI_API_KEY=sk-1 cargo run",
            "export GITHUB_TOKEN=x",
            "my_password=hunter2 ./login",
            "tool --api-key=abc",
        ] {
            assert!(sensitive(line), "{line}");
        }
        for line in ["cargo test", "ls -la", "echo keyboard", "FOO=bar make", "git log --oneline=5"] {
            assert!(!sensitive(line), "{line}");
        }
    }

    #[test]
    fn untrusted_state_is_bounded_and_never_panics() {
        let id = CategoryId::new().to_string();
        let long = "x".repeat(10_000);
        let many: Vec<Value> = (0..200).map(|n| json!(format!("cmd {n}"))).collect();
        let sessions: Vec<Value> = (0..20).map(|_| json!({ "category": CategoryId::new().to_string(), "cwd": "/a" })).collect();
        let state = json!({
            "category": "not an id",
            "sessions": [
                { "category": id, "cwd": "relative/dir", "history": many, "draft": long },
                { "category": id, "cwd": "/dup" },
                { "category": 7, "cwd": "/x" },
                "junk",
                { "category": id },
            ],
            "extra": [1, 2],
        });
        let restored = parse(&state, true);
        assert_eq!(restored.pinned, None);
        let [only] = &restored.sessions[..] else { panic!("{restored:?}") };
        assert_eq!(only.cwd, "", "a relative folder is not a process folder");
        assert_eq!(only.history.len(), MAX_HISTORY);
        assert_eq!(only.history.last().unwrap(), "cmd 199");
        assert_eq!(only.draft.chars().count(), DRAFT_CHARS);
        assert_eq!(parse(&json!({ "sessions": sessions }), true).sessions.len(), MAX_SESSIONS);
        for state in [Value::Null, json!(5), json!([]), json!({ "sessions": 3 }), json!({ "sessions": [null] })] {
            assert_eq!(parse(&state, false), Restored::default());
        }
        // Simulated folders stay inside the project.
        let simulated = parse(&json!({ "sessions": [{ "category": id, "cwd": "../../etc" }] }), false);
        assert_eq!(simulated.sessions[0].cwd, "");
        let inside = parse(&json!({ "sessions": [{ "category": id, "cwd": "crates/x" }] }), false);
        assert_eq!(inside.sessions[0].cwd, "crates/x");
    }

    #[test]
    fn saved_state_round_trips_without_secrets() {
        let (a, b) = (CategoryId::new(), CategoryId::new());
        let sessions = vec![
            Saved { category: Some(a), cwd: "/p/a".into(), history: vec!["ls".into(), "TOKEN=1 run".into(), "cargo test".into()], draft: "git sta".into() },
            Saved { category: Some(b), cwd: String::new(), history: vec![], draft: "API_KEY=abc".into() },
        ];
        let state = encode(Some(a), &sessions);
        let back = parse(&state, true);
        assert_eq!(back.pinned, Some(a));
        assert_eq!(back.sessions[0], Saved { category: Some(a), cwd: "/p/a".into(), history: vec!["ls".into(), "cargo test".into()], draft: "git sta".into() });
        assert_eq!(back.sessions[1].draft, "");
        assert_eq!(encode(None, &[]), json!({ "v": 1 }));
    }
}
