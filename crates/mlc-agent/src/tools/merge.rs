//! Tools for merges that wait for decisions (`docs/VCS_FINGERPRINT_PLAN.md`
//! §6): the agent whose branch a merge involves proposes a decision per file.
//! Versions are presented as the change that made them (id, author, message);
//! contents only through `show_version`. A combined version is written with
//! the normal (policy-checked) edit tools first, then picked from the
//! workspace: at the file's own path for a merge into the agent's branch, in
//! a new scratch file (removed once decided) for a merge into another branch,
//! so the agent's own branch is not changed by a merge that lands elsewhere.

use super::{def, err, is_secret_path, obj, ok, opt_s, resolve_path, s_arg, TResult};
use crate::env::{AgentCtx, AgentEnv};
use mlc_protocol::{
    Author, CandidateKind, CandidateRef, CandidateSide, ConflictChoice, ConflictFile, ConflictPick, FileChangeKind, PendingMerge,
    ToolDef,
};
use serde_json::{json, Value};

/// Tool names, in their stable order (appended to `ALL_TOOLS`).
pub(crate) const MERGE_TOOLS: [&str; 5] = ["merge_conflicts", "show_version", "resolve_conflict", "ask_about_conflict", "finish_merge"];

pub(crate) fn defs() -> Vec<ToolDef> {
    vec![
        def("merge_conflicts",
            "List merges involving your branch that wait for decisions: per file, each version (target = the branch merged into, incoming = the change merged in, common ancestor) as the change that made it (id, author, message), and its decision so far (who, why). Contents are not shown; use show_version if the messages are not enough.",
            obj(json!({ "merge": {"type": "string", "description": "A merge id; omit for all of them."} }), &[])),
        def("show_version",
            "Show the contents of one version of a file of a waiting merge (\"show code\").",
            obj(json!({
                "merge": {"type": "string"},
                "path": {"type": "string", "description": "The file, as listed by merge_conflicts."},
                "version": {"type": "string", "description": "target, incoming, ancestor, decided (the version chosen so far), or the id (prefix) of the change that made it."}
            }), &["merge", "path", "version"])),
        def("resolve_conflict",
            "Decide a file of a waiting merge, with a one-line why (a person sees it and can change it). pick = target, incoming, ancestor or a change id keeps that version; pick = combined takes a file you wrote in your workspace with your edit tools first: a new version with both sides as parents. For a merge into your own branch write it at the file's path; for a merge into another branch (e.g. main) write it to a new scratch file and pass it as combined_from (it is removed once decided; your own copy stays as it is). pick = undecided takes your decision back.",
            obj(json!({
                "merge": {"type": "string"},
                "path": {"type": "string"},
                "pick": {"type": "string", "description": "target | incoming | ancestor | <change id> | combined | undecided"},
                "why": {"type": "string", "description": "One line: why this version (e.g. \"incoming reverts the target's change\")."},
                "combined_from": {"type": "string", "description": "pick = combined only: the workspace file holding the combined version. Default: the conflicted path itself (merges into your own branch only)."}
            }), &["merge", "path", "pick", "why"])),
        def("ask_about_conflict",
            "Leave a file of a waiting merge undecided and ask the person a question (when the two changes' intents contradict). The question shows on the merge card and in your room.",
            obj(json!({
                "merge": {"type": "string"},
                "path": {"type": "string"},
                "question": {"type": "string", "description": "What the person must decide, naming both options."}
            }), &["merge", "path", "question"])),
        def("finish_merge",
            "Land a waiting merge into your own branch once every file is decided. Merges into another branch (e.g. main) are finished by a person after reviewing your decisions.",
            obj(json!({ "merge": {"type": "string"} }), &["merge"])),
    ]
}

pub(crate) async fn run(env: &dyn AgentEnv, ctx: &AgentCtx, name: &str, input: &Value) -> Option<TResult> {
    Some(match name {
        "merge_conflicts" => merge_conflicts(env, ctx, input).await,
        "show_version" => show_version(env, ctx, input).await,
        "resolve_conflict" => resolve_conflict(env, ctx, input).await,
        "ask_about_conflict" => ask_about_conflict(env, ctx, input).await,
        "finish_merge" => finish_merge(env, ctx, input).await,
        _ => return None,
    })
}

fn side_word(s: CandidateSide) -> &'static str { s.label() }

fn who(a: &Author, ctx: &AgentCtx) -> String {
    match a {
        Author::Human => "a person".into(),
        Author::System => "Malachite".into(),
        Author::Agent(id) if *id == ctx.agent => "you".into(),
        Author::Agent(id) => format!("agent {id}"),
    }
}

/// One merge as the agent reads it (no contents).
pub(crate) fn render(m: &PendingMerge, ctx: &AgentCtx) -> String {
    let what = match &m.from {
        Some(from) => format!("{from} into {}", m.into),
        None => format!("your change {} into {}", m.theirs.short(), m.into),
    };
    let left = m.undecided().count();
    let mut out = format!("merge {} — {what}: {} file(s), {left} undecided", m.id, m.files.len());
    if m.into != ctx.branch {
        out.push_str(" (a person finishes it)");
    } else if left == 0 {
        out.push_str(" (ready: call finish_merge)");
    }
    out.push('\n');
    for f in &m.files {
        render_file(&mut out, f, ctx);
    }
    if !m.combined.is_empty() {
        out.push_str(&format!("  combined line by line automatically: {}\n", m.combined.join(", ")));
    }
    out
}

fn render_file(out: &mut String, f: &ConflictFile, ctx: &AgentCtx) {
    let status = match &f.decision {
        None => "UNDECIDED".to_string(),
        Some(d) => {
            let pick = match d.pick {
                ConflictPick::Side { side } => side_word(side).to_string(),
                ConflictPick::Combined => "combined".to_string(),
            };
            format!("decided: {pick} by {} — {}", who(&d.by, ctx), d.why)
        }
    };
    out.push_str(&format!("  {} [{status}]\n", f.path));
    for c in &f.candidates {
        let kind = match c.kind {
            CandidateKind::File => "",
            CandidateKind::Missing => " (deleted)",
            CandidateKind::Folder => " (a folder)",
        };
        let change = match &c.change {
            Some(cs) => format!(
                "{} by {}: {}",
                cs.id.short(),
                who(&cs.author, ctx),
                super::first_line(&cs.message)
            ),
            None => "change unknown".to_string(),
        };
        out.push_str(&format!("    {:<16} {change}{kind}\n", side_word(c.side)));
    }
    if f.decision.is_none()
        && let Some(q) = &f.question
    {
        out.push_str(&format!("    asked by {}: {}\n", who(&q.by, ctx), q.text));
    }
}

fn side_arg(s: &str) -> Option<CandidateSide> {
    match s.trim().to_ascii_lowercase().as_str() {
        "target" | "ours" => Some(CandidateSide::Ours),
        "incoming" | "theirs" => Some(CandidateSide::Theirs),
        "ancestor" | "common" | "common ancestor" | "base" => Some(CandidateSide::Ancestor),
        _ => None,
    }
}

fn change_arg(s: &str) -> Result<String, String> {
    let s = s.trim();
    if s.len() >= 4 && s.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(s.to_string())
    } else {
        Err(format!("`{s}` is not a version: use target, incoming, ancestor, or the id of the change that made it (at least 4 hex digits)"))
    }
}

async fn merge_conflicts(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let all = env.pending_merges(ctx).await.map_err(|e| format!("{e:#}"))?;
    let want = opt_s(input, "merge").map(str::trim);
    let list: Vec<&PendingMerge> = all.iter().filter(|m| want.is_none_or(|w| m.id == w)).collect();
    if list.is_empty() {
        return Ok(ok(match want {
            Some(w) => format!("No merge `{w}` involving your branch waits for decisions."),
            None => "No merge involving your branch waits for decisions.".into(),
        }));
    }
    Ok(ok(list.iter().map(|m| render(m, ctx)).collect::<Vec<_>>().join("\n")))
}

async fn show_version(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let merge = s_arg(input, "merge")?.trim();
    let path = s_arg(input, "path")?.trim();
    let version = s_arg(input, "version")?.trim();
    let candidate = match side_arg(version) {
        Some(side) => CandidateRef::Side { side },
        None if version.eq_ignore_ascii_case("decided") => CandidateRef::Decided,
        None => CandidateRef::Change { change: change_arg(version)? },
    };
    let v = env.show_version(ctx, merge, path, candidate).await.map_err(|e| format!("{e:#}"))?;
    let label = v.side.map(side_word).unwrap_or("decided");
    let made_by = v
        .change
        .as_ref()
        .map(|cs| format!(" from {} ({})", cs.id.short(), super::first_line(&cs.message)))
        .unwrap_or_default();
    let head = format!("--- {} ({label}{made_by}) ---\n", v.path);
    Ok(ok(match (v.kind, v.text) {
        (CandidateKind::Missing, _) => format!("{head}(no file: this version deletes it)"),
        (CandidateKind::Folder, _) => format!("{head}(a folder is at this path in this version)"),
        (CandidateKind::File, None) => format!("{head}(binary file, {} bytes)", v.size),
        (CandidateKind::File, Some(t)) => {
            let cut = if v.truncated { "\n[cut: the file is larger]" } else { "" };
            format!("{head}{t}{cut}")
        }
    }))
}

async fn resolve_conflict(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let merge = s_arg(input, "merge")?.trim();
    let path = s_arg(input, "path")?.trim();
    let pick = s_arg(input, "pick")?.trim();
    let why = s_arg(input, "why")?.trim();
    if why.is_empty() {
        return Err("`why` is empty: say in one line why this version".into());
    }
    let mut scratch: Option<String> = None;
    let choice = if let Some(side) = side_arg(pick) {
        ConflictChoice::Side { side }
    } else if pick.eq_ignore_ascii_case("undecided") {
        ConflictChoice::Undecided
    } else if pick.eq_ignore_ascii_case("combined") {
        // The combined version comes from the workspace, written with the
        // normal (policy-checked, sandboxed) edit tools.
        let from = opt_s(input, "combined_from").map(str::trim).filter(|f| !f.is_empty()).unwrap_or(path);
        let r = resolve_path(&ctx.workdir, from)?;
        let Some(rel) = r.rel.clone().filter(|r| !r.is_empty()) else {
            return Err("combined_from must be a file inside your workspace".into());
        };
        if is_secret_path(&r.abs) {
            return Err(format!("reading {} is not allowed", r.abs.display()));
        }
        // A merge into another branch does not land on this workspace's
        // branch: the combined version must not be left in its copy of the
        // file (it would be committed to the agent's branch).
        let merges = env.pending_merges(ctx).await.unwrap_or_default();
        let elsewhere = merges.into_iter().find(|m| m.id == merge).map(|m| m.into).filter(|into| *into != ctx.branch);
        if let Some(into) = &elsewhere
            && rel == path.trim_start_matches("./").trim_matches('/')
        {
            return Err(format!(
                "merge {merge} goes into `{into}`, not your branch: write the combined version to a new scratch file (e.g. `{path}.combined`) and pass it as `combined_from`, and keep your own copy of {path} as it is"
            ));
        }
        let bytes = env.fs_read(ctx, &r.abs).await.map_err(|e| format!("cannot read the combined version: {e:#}"))?;
        let text = String::from_utf8(bytes).map_err(|_| "the combined version must be text".to_string())?;
        scratch = elsewhere.map(|_| rel);
        ConflictChoice::Combined { text }
    } else {
        ConflictChoice::Change { change: change_arg(pick)? }
    };
    let m = env.resolve_conflict(ctx, merge, path, choice, why).await.map_err(|e| format!("{e:#}"))?;
    let cleanup = match scratch {
        Some(rel) => remove_scratch(env, ctx, &rel).await,
        None => String::new(),
    };
    let left = m.undecided().count();
    let next = if left > 0 {
        format!("{left} file(s) still undecided.")
    } else if m.into == ctx.branch {
        "Every file is decided: call finish_merge to land it.".into()
    } else {
        "Every file is decided; a person reviews and finishes the merge.".into()
    };
    Ok(ok(format!("Decided {path} in merge {}. {next}{cleanup}", m.id)))
}

/// Remove the scratch file a combined version was written to (for a merge
/// into another branch), if it is new in the workspace; otherwise say that
/// it is still changed.
async fn remove_scratch(env: &dyn AgentEnv, ctx: &AgentCtx, rel: &str) -> String {
    let status = env.vcs_status(ctx).await.unwrap_or_default();
    match status.iter().find(|c| c.path == rel).map(|c| c.kind) {
        Some(FileChangeKind::Added) => match env.delete_file(ctx, rel).await {
            Ok(()) => format!(" Removed the scratch file {rel}."),
            Err(e) => format!(" Could not remove the scratch file {rel} ({e:#}): delete it with delete_file."),
        },
        Some(_) => format!(" {rel} is still changed in your workspace; restore it unless your branch needs that change."),
        None => String::new(),
    }
}

async fn ask_about_conflict(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let merge = s_arg(input, "merge")?.trim();
    let path = s_arg(input, "path")?.trim();
    let question = s_arg(input, "question")?.trim();
    if question.is_empty() {
        return Err("the question is empty".into());
    }
    let m = env.ask_about_conflict(ctx, merge, path, question).await.map_err(|e| format!("{e:#}"))?;
    Ok(ok(format!(
        "Asked about {path}; it stays undecided until the person answers ({} file(s) undecided in merge {}). Do not decide it yourself.",
        m.undecided().count(),
        m.id
    )))
}

async fn finish_merge(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let merge = s_arg(input, "merge")?.trim();
    let f = env.finish_merge(ctx, merge).await.map_err(|e| format!("{e:#}"))?;
    Ok(match f.waiting {
        Some(next) => err(format!(
            "{} moved meanwhile; merging with it waits again (merge {next}) for: {}. Decide those files too.",
            ctx.branch,
            f.conflicts.join(", ")
        )),
        None => ok(format!("Merge {merge} landed on {} → {}.", ctx.branch, f.head.short())),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::*;

    fn ctx() -> AgentCtx {
        AgentCtx {
            agent: AgentId::new(),
            name: "a".into(),
            category: CategoryId::new(),
            room: Room::channel(ChannelId::new()),
            branch: "agent/a".into(),
            workdir: "/w".into(),
            mode: PermissionMode::WorkspaceWrite,
        }
    }

    #[test]
    fn version_arguments() {
        assert_eq!(side_arg("Target"), Some(CandidateSide::Ours));
        assert_eq!(side_arg("theirs"), Some(CandidateSide::Theirs));
        assert_eq!(side_arg("ancestor"), Some(CandidateSide::Ancestor));
        assert_eq!(side_arg("abcd"), None);
        assert_eq!(change_arg("abcd12").unwrap(), "abcd12");
        assert!(change_arg("abc").is_err());
        assert!(change_arg("combined").is_err());
    }

    #[test]
    fn renders_changes_not_contents() {
        let c = ctx();
        let cs = |b: u8, msg: &str, author: Author| ChangesetInfo {
            id: ChangesetId([b; 32]),
            parents: vec![],
            author,
            branch: "main".into(),
            message: msg.into(),
            created_ms: 0,
            files_changed: 1,
        };
        let m = PendingMerge {
            id: "0123456789abcdef".into(),
            into: "main".into(),
            from: Some("agent/a".into()),
            ours: ChangesetId([1; 32]),
            theirs: ChangesetId([2; 32]),
            author: Author::Human,
            message: "merge agent/a into main".into(),
            created_ms: 0,
            files: vec![
                ConflictFile {
                    path: "src/lib.rs".into(),
                    candidates: vec![
                        ConflictCandidate { side: CandidateSide::Ours, kind: CandidateKind::File, change: Some(cs(0xaa, "Fix pager\n\nbody", Author::Human)) },
                        ConflictCandidate { side: CandidateSide::Theirs, kind: CandidateKind::Missing, change: Some(cs(0xbb, "Remove pager", Author::Agent(c.agent))) },
                    ],
                    decision: None,
                    question: Some(ConflictQuestion { by: Author::Agent(c.agent), text: "keep the pager?".into(), asked_ms: 0 }),
                },
                ConflictFile {
                    path: "README".into(),
                    candidates: vec![],
                    decision: Some(ConflictDecision {
                        pick: ConflictPick::Combined,
                        result: CandidateKind::File,
                        by: Author::Human,
                        why: "both notes".into(),
                        decided_ms: 0,
                    }),
                    question: None,
                },
            ],
            combined: vec!["Cargo.toml".into()],
        };
        let s = render(&m, &c);
        assert!(s.contains("agent/a into main") && s.contains("1 undecided") && s.contains("a person finishes it"), "{s}");
        assert!(s.contains("aaaaaaaaaaaa by a person: Fix pager") && !s.contains("body"), "{s}");
        assert!(s.contains("bbbbbbbbbbbb by you: Remove pager (deleted)"), "{s}");
        assert!(s.contains("asked by you: keep the pager?"), "{s}");
        assert!(s.contains("decided: combined by a person — both notes"), "{s}");
        assert!(s.contains("automatically: Cargo.toml"), "{s}");
    }
}
