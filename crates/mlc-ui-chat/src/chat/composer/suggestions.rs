//! Drafts offered by the composer. No network calls or implicit submissions.
use mlc_protocol::{Author, Message, MessageStatus, Part, PermissionResolution};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Prompt {
    pub title: String,
    pub text: String,
    pub category: String,
}

fn prompt(category: &str, title: &str, text: impl Into<String>) -> Prompt {
    Prompt {
        title: title.into(),
        text: text.into(),
        category: category.into(),
    }
}

pub(super) fn templates() -> Vec<Prompt> {
    vec![
        prompt(
            "Planning",
            "Make a plan",
            "Break the request into small steps. Identify the files involved, dependencies and a way to verify each step.",
        ),
        prompt(
            "Planning",
            "Map the code",
            "Trace the main flow from its entry point to the result. Link the key functions and explain where state changes.",
        ),
        prompt(
            "Planning",
            "Compare options",
            "Compare two approaches to this task. Describe the trade-offs, recommend one and explain what could change your choice.",
        ),
        prompt(
            "Review",
            "Review changes",
            "Review the current diff for regressions. Rank findings by impact, cite file locations and suggest a test for each issue.",
        ),
        prompt(
            "Review",
            "Check API impact",
            "Find affected callers and check compatibility with existing inputs, outputs and stored data. Flag any migration needs.",
        ),
        prompt(
            "Review",
            "Simplify code",
            "Find the smallest refactor that makes this code easier to follow. Preserve its behavior and verify it with focused tests.",
        ),
        prompt(
            "Testing",
            "Add a regression",
            "Reproduce the reported behavior in a focused test. Show it failing before the fix and passing afterward.",
        ),
        prompt(
            "Testing",
            "Check edge cases",
            "Identify the three most likely boundary cases. Test them and compare expected results with actual behavior.",
        ),
        prompt(
            "Testing",
            "Trace a failure",
            "Find the first failure in the latest run. Isolate the smallest reproduction and show the evidence for its cause.",
        ),
        prompt(
            "Performance",
            "Profile a path",
            "Measure the slow path with representative data. Report the baseline, the main bottleneck and a way to verify an improvement.",
        ),
        prompt(
            "Design",
            "Polish layout",
            "Inspect the layout at narrow and wide widths. Fix alignment, spacing and clipped content while preserving the visual hierarchy.",
        ),
        prompt(
            "Design",
            "Audit keyboard",
            "Walk through the main flow using only the keyboard. Check focus order, visible focus, shortcuts and dismissal with Escape.",
        ),
        prompt(
            "Design",
            "Check UI states",
            "Review loading, empty, error and success states. Make the next action clear in each state and check text contrast.",
        ),
        prompt(
            "Delivery",
            "Write docs",
            "Document the changed behavior with a working example, expected output and a common pitfall. Verify the example.",
        ),
        prompt(
            "Delivery",
            "Draft PR",
            "Draft a pull request title and description covering the problem, approach, tests run and remaining risks. Leave it unpublished.",
        ),
        prompt(
            "Delivery",
            "Hand off work",
            "Summarize what changed, what you verified and what remains. Include the relevant file paths and the next concrete step.",
        ),
    ]
}

// Only carry a short repository-relative path into the draft. Tool output,
// command strings, exception details and reasoning can contain private data.
fn source_path(input: &serde_json::Value) -> Option<&str> {
    let path = input.get("path").or_else(|| input.get("file_path"))?.as_str()?;
    (path.len() <= 160
        && path.chars().all(|c| c.is_alphanumeric() || "_-./\\".contains(c))
        && path.split(['/', '\\']).all(|part| !part.is_empty() && !part.starts_with('.')))
    .then_some(path)
}

pub(super) fn next_steps(message: &Message) -> Vec<Prompt> {
    if !matches!(message.author, Author::Agent(_))
        || matches!(message.status, MessageStatus::Streaming | MessageStatus::Cancelled)
    {
        return vec![];
    }

    let mut commit = None;
    let mut path = None;
    let mut denied = false;
    let mut has_text = false;
    let mut result = None;
    for part in &message.parts {
        match part {
            Part::Permission { request } => match request.resolution {
                PermissionResolution::Pending => return vec![],
                PermissionResolution::Denied { .. } => denied = true,
                PermissionResolution::Allowed { .. } => {}
            },
            Part::Text { text } if !text.trim().is_empty() => has_text = true,
            Part::ToolCall { input, .. } => path = source_path(input).or(path),
            Part::ToolResult { is_error, .. } => result = Some(*is_error),
            Part::Commit { changeset, .. } => commit = Some(changeset),
            _ => {}
        }
    }

    if denied {
        return vec![
            prompt(
                "Access",
                "Check progress",
                "List what you verified and what remains unverified after the permission denial.",
            ),
            prompt(
                "Access",
                "Review offline",
                "Use the existing diff and logs to identify risks. Keep the denied action blocked.",
            ),
            prompt(
                "Access",
                "Plan checks",
                "Describe how I can verify the skipped step manually. Do not run it.",
            ),
        ];
    }
    let scope = path.map(|p| format!(" in `{p}`")).unwrap_or_default();
    if matches!(message.status, MessageStatus::Failed { .. }) || result == Some(true) {
        return vec![
            prompt(
                "Recovery",
                "Diagnose error",
                format!("Trace the latest failure{scope} to its first cause. Explain the evidence before changing code."),
            ),
            prompt(
                "Recovery",
                "Reproduce",
                "Reduce the failure to a minimal example. Include the expected and actual results.",
            ),
            prompt(
                "Recovery",
                "Plan recovery",
                "Check what completed before the failure. Explain how to resume safely without repeating earlier side effects.",
            ),
        ];
    }
    if let Some(changeset) = commit {
        let id = changeset.short();
        return vec![
            prompt(
                "Review",
                "Review diff",
                format!("Review commit `{id}` for regressions{scope}. Cite the relevant lines and rank issues by impact."),
            ),
            if result == Some(false) {
                prompt(
                    "Testing",
                    "Find gaps",
                    format!("Compare the checks already run with the changes in `{id}`. Test the most important uncovered case."),
                )
            } else {
                prompt(
                    "Testing",
                    "Test changes",
                    format!(
                        "Run the smallest relevant test suite for `{id}`. Report what passed, what failed and what remains untested."
                    ),
                )
            },
            prompt(
                "Delivery",
                "Draft PR",
                format!(
                    "Draft a pull request for `{id}`. Cover the behavior change, verification and risks. Leave it unpublished."
                ),
            ),
        ];
    }
    if let Some(path) = path {
        return vec![
            prompt(
                "Review",
                "Trace callers",
                format!("Trace the callers of `{path}` and identify which behaviors depend on it."),
            ),
            prompt(
                "Testing",
                "Check coverage",
                format!("Find the tests for `{path}` and point out the highest-impact missing case."),
            ),
            prompt(
                "Planning",
                "Plan a patch",
                format!("Propose a minimal patch for `{path}`. Explain its expected impact and how to verify it."),
            ),
        ];
    }
    if has_text || result.is_some() {
        return vec![
            prompt(
                "Planning",
                "Next action",
                "Turn the previous answer into one concrete next step with a clear success criterion.",
            ),
            prompt(
                "Review",
                "Check assumptions",
                "Identify the most consequential assumption in the previous answer and check it against the code.",
            ),
            prompt(
                "Delivery",
                "Show an example",
                "Show a small working example of the proposed behavior, including the expected result.",
            ),
        ];
    }
    vec![]
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::{
        AgentId, CategoryId, ChangesetId, ChannelId, MessageId, PermissionId, PermissionRequest, PermissionSubject, Room,
    };
    use serde_json::json;

    fn reply(parts: Vec<Part>) -> Message {
        Message {
            id: MessageId::new(),
            category: CategoryId::new(),
            room: Room::channel(ChannelId::new()),
            author: Author::Agent(AgentId::new()),
            created_ms: 1,
            parts,
            status: MessageStatus::Complete,
            place: Default::default(),
        }
    }

    #[test]
    fn templates_have_distinct_compact_titles() {
        let mut titles = std::collections::HashSet::new();
        for p in templates() {
            assert!(!p.category.is_empty() && !p.text.is_empty());
            assert!((1..=18).contains(&p.title.len()));
            assert!(titles.insert(p.title));
        }
        assert!(titles.len() >= 12);
    }

    #[test]
    fn waits_for_a_final_agent_answer() {
        let mut m = reply(vec![Part::Reasoning { text: "private".into() }]);
        assert!(next_steps(&m).is_empty());
        m.parts.push(Part::Text { text: "Done".into() });
        assert_eq!(next_steps(&m).len(), 3);
        for status in [MessageStatus::Streaming, MessageStatus::Cancelled] {
            m.status = status;
            assert!(next_steps(&m).is_empty());
        }
        m.status = MessageStatus::Complete;
        for author in [Author::Human, Author::System] {
            m.author = author;
            assert!(next_steps(&m).is_empty());
        }
    }

    #[test]
    fn distinguishes_paths_commits_and_failures() {
        let mut m = reply(vec![Part::ToolCall {
            call_id: "read".into(),
            name: "Read".into(),
            input: json!({"file_path":"src/café.rs"}),
        }]);
        assert!(next_steps(&m).iter().all(|p| p.text.contains("src/café.rs")));
        let id = ChangesetId([0xab; 32]);
        m.parts.push(Part::Commit {
            changeset: id,
            summary: "A change".into(),
            files_changed: 1,
        });
        let prompts = next_steps(&m);
        assert_eq!(prompts.len(), 3);
        assert!(prompts.iter().all(|p| p.text.contains(&id.short())));
        m.parts.push(Part::ToolResult {
            call_id: "read".into(),
            output: "secret".into(),
            is_error: true,
        });
        assert!(
            next_steps(&m)
                .iter()
                .all(|p| p.category == "Recovery" && !p.text.contains("secret"))
        );
        m.parts.pop();
        m.status = MessageStatus::Failed { error: "secret".into() };
        assert!(
            next_steps(&m)
                .iter()
                .all(|p| p.category == "Recovery" && !p.text.contains("secret"))
        );
    }

    #[test]
    fn does_not_suggest_retrying_blocked_actions() {
        let mut m = reply(vec![]);
        let request = PermissionRequest {
            id: PermissionId::new(),
            agent: AgentId::new(),
            category: m.category,
            subject: PermissionSubject::Network {
                host: "example.com".into(),
            },
            reason: String::new(),
            signature: String::new(),
            resolution: PermissionResolution::Pending,
            created_ms: 1,
            deadline_ms: None,
            decided_by_timeout: false,
            recommended: None,
        };
        m.parts.push(Part::Permission { request });
        assert!(next_steps(&m).is_empty());
        if let Part::Permission { request } = &mut m.parts[0] {
            request.resolution = PermissionResolution::Denied { reason: None };
        }
        let prompts = next_steps(&m);
        assert_eq!(prompts.len(), 3);
        assert!(prompts.iter().all(|p| p.category == "Access"));
    }

    #[test]
    fn excludes_private_and_malformed_paths() {
        for path in ["../secret", ".env", "C:\\Users\\me", "/etc/config", "a\nb", "foo\u{202e}bar"] {
            assert_eq!(source_path(&json!({"path":path})), None);
        }
    }
}
