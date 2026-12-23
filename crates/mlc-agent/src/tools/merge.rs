//! Merging, as the agent does it (`docs/VCS_FINGERPRINT_PLAN.md` §6):
//! `merge_branch` brings any branch of the project into the agent's own one
//! and lands its own branch on `main`; the other tools settle the files the
//! merge engine could not combine. That always happens on the agent's own
//! branch, where it can run what it decided. Versions are presented as the
//! change that made them (id, author, message); contents come conflict by
//! conflict, or whole through `show_version`. A combined version is given per
//! conflict, or written with the normal (policy-checked) edit tools and then
//! picked from the workspace.

use super::{authorize, def, err, is_secret_path, obj, ok, opt_s, opt_u, resolve_path, s_arg, PermissionUi, TResult};
use crate::env::{AgentCtx, AgentEnv, BroughtIn, Landed, Landing, LandingPlan};
use mlc_protocol::{
    AgentId, Author, CandidateKind, CandidateRef, CandidateSide, ConflictChoice, ConflictFile, ConflictPart, ConflictParts, ConflictPick, PartPick,
    PendingMerge, PermissionSubject, ToolDef,
};
use serde_json::{json, Value};
use std::collections::HashMap;

/// Tool names, in their stable order (appended to `ALL_TOOLS`).
pub(crate) const MERGE_TOOLS: [&str; 5] = ["merge_branch", "merge_conflicts", "show_version", "resolve_conflict", "finish_merge"];

pub(crate) fn defs() -> Vec<ToolDef> {
    vec![
        def("merge_branch",
            "Merge between branches of this project. With `branch`: bring that branch (another agent's work, or `main`) into yours; your working copy has it at once, and uncommitted edits of yours are committed first. With `into` = \"main\": land your own branch on main (commit first; main is brought into yours before, so what lands is what you have here). Files that cannot be combined automatically are listed for you to decide.",
            obj(json!({
                "branch": {"type": "string", "description": "What to bring into your branch: a branch name, `main`, or `@agent` for that agent's branch."},
                "into": {"type": "string", "description": "`main`: land your own branch there. Leave `branch` out."}
            }), &[])),
        def("merge_conflicts",
            "The merges into your branch that wait for decisions: per file, each version (target = your branch, incoming = the branch merged in, common ancestor) as the change that made it (id, author, message), and its decision so far. With `path`: that file conflict by conflict, both sides of each.",
            obj(json!({
                "merge": {"type": "string", "description": "A merge id; omit when only one waits, or to list them all."},
                "path": {"type": "string", "description": "Show this file's conflicts, numbered."},
                "from": {"type": "integer", "description": "With path: the first conflict to show, when a file has more than fit in one answer."}
            }), &[])),
        def("show_version",
            "Show the whole contents of one version of a file of a waiting merge.",
            obj(json!({
                "path": {"type": "string", "description": "The file, as listed by merge_conflicts."},
                "version": {"type": "string", "description": "target, incoming, ancestor, decided (the version chosen so far), or the id (prefix) of the change that made it."},
                "merge": {"type": "string", "description": "The merge id; omit when only one waits."}
            }), &["path", "version"])),
        def("resolve_conflict",
            "Decide a file of a waiting merge, with a one-line why. Either `conflicts`: one entry per conflict that merge_conflicts shows for the path, in order (everything between them is already combined). Or `pick`: target, incoming, ancestor or a change id takes that version whole; combined takes the file as you wrote it at its path in your workspace; undecided takes your decision back.",
            obj(json!({
                "path": {"type": "string"},
                "conflicts": {
                    "type": "array",
                    "description": "What each conflict becomes, in order.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "take": {"type": "string", "enum": ["target", "incoming", "both", "text"], "description": "both = the target's lines, then the incoming ones."},
                            "text": {"type": "string", "description": "take = text: the lines to put there."}
                        },
                        "required": ["take"]
                    }
                },
                "pick": {"type": "string", "description": "target | incoming | ancestor | <change id> | combined | undecided"},
                "why": {"type": "string", "description": "One line: why (e.g. \"incoming reverts the target's change\")."},
                "combined_from": {"type": "string", "description": "pick = combined only: another workspace file that holds the combined version."},
                "merge": {"type": "string", "description": "The merge id; omit when only one waits."}
            }), &["path", "why"])),
        def("finish_merge",
            "Complete a merge into your branch once every file is decided. Your working copy has the result at once.",
            obj(json!({ "merge": {"type": "string", "description": "The merge id; omit when only one waits."} }), &[])),
    ]
}

pub(crate) async fn run(env: &dyn AgentEnv, ctx: &AgentCtx, name: &str, input: &Value, ui: Option<&mut dyn PermissionUi>) -> Option<TResult> {
    Some(match name {
        "merge_branch" => merge_branch(env, ctx, input, ui).await,
        "merge_conflicts" => merge_conflicts(env, ctx, input).await,
        "show_version" => show_version(env, ctx, input).await,
        "resolve_conflict" => resolve_conflict(env, ctx, input).await,
        "finish_merge" => finish_merge(env, ctx, input).await,
        _ => return None,
    })
}

// ───────────────────────────── bringing in and landing ─────────────────────────────

/// Most names of files (and changes) an answer lists; the rest is counted.
const NAMES: usize = 20;

pub(super) fn files(n: usize) -> String { mlc_protocol::plural(n, "file") }

fn names(list: &[String]) -> String {
    let more = list.len().saturating_sub(NAMES);
    let mut out = list.iter().take(NAMES).cloned().collect::<Vec<_>>().join(", ");
    if more > 0 {
        out.push_str(&format!(" and {more} more"));
    }
    out
}

/// `e`, and what to do when the agent's working copy still waits for a merge.
pub(super) fn hint(e: String) -> String {
    if e.contains("waiting for a merge decision") { format!("{e}. Use merge_conflicts to see the files and decide them, then finish_merge.") } else { e }
}

async fn merge_branch(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value, ui: Option<&mut dyn PermissionUi>) -> TResult {
    let given = |key: &str| opt_s(input, key).map(str::trim).filter(|s| !s.is_empty());
    match (given("branch"), given("into")) {
        (None, None) => Err("say what to merge: `branch` to bring one into yours, or `into` = \"main\" to land your own".into()),
        (Some(branch), None) => bring(env, ctx, branch).await,
        // Naming the own branch as the target is the same thing said in full.
        (Some(branch), Some(into)) if into == ctx.branch => bring(env, ctx, branch).await,
        (branch, Some(into)) => {
            if let Some(b) = branch.filter(|b| *b != ctx.branch) {
                return Err(format!("only your own branch can land on `{into}`: bring `{b}` into yours first (merge_branch with branch = \"{b}\"), check the result, then land yours"));
            }
            land(env, ctx, into, ui).await
        }
    }
}

async fn bring(env: &dyn AgentEnv, ctx: &AgentCtx, branch: &str) -> TResult {
    let b = env.bring_branch(ctx, branch).await.map_err(|e| hint(format!("{e:#}")))?;
    let mut run = ok(brought(&b, &People::of(env, ctx).await));
    run.commit = b.saved;
    Ok(run)
}

/// What a branch that was brought in did, as the agent reads it.
fn brought(b: &BroughtIn, people: &People) -> String {
    let mut out = String::new();
    if let Some(s) = &b.saved {
        out.push_str(&format!("Your uncommitted edits are committed first ({}).\n", s.id.short()));
    }
    if let Some(m) = &b.waiting {
        out.push_str(&format!(
            "{} and your branch changed the same lines. Nothing has moved yet: decide {}, then finish_merge.\n\n{}",
            b.from,
            files(m.undecided().count()),
            render(m, people)
        ));
    } else if b.up_to_date {
        out.push_str(&format!("Your branch already has everything {} has.", b.from));
    } else {
        out.push_str(&format!("{} is in your branch and working copy now: {} changed", b.from, files(b.files.len())));
        if !b.files.is_empty() {
            out.push_str(&format!(" ({})", names(&b.files)));
        }
        if !b.removed.is_empty() {
            out.push_str(&format!(", {} removed ({})", b.removed.len(), names(&b.removed)));
        }
        out.push('.');
        if !b.changes.is_empty() {
            out.push_str("\nWhat came with it, newest first:");
            for c in &b.changes {
                out.push_str(&format!("\n- {} by {}: {}", c.id.short(), people.who(&c.author), super::first_line(&c.message)));
            }
        }
        if !b.combined.is_empty() {
            out.push_str(&format!("\nChanged on both sides and combined line by line: {}. Run your check on them.", names(&b.combined)));
        }
    }
    if let Some(n) = &b.note {
        out.push_str(&format!("\n{n}"));
    }
    out
}

/// The target had moved; what came from it is the agent's to look at before anything lands.
fn first(b: &BroughtIn, people: &People, into: &str) -> String {
    let next = if b.waiting.is_some() { "decide the files, finish_merge, run your check" } else { "run your check on the combined files" };
    format!("Not landed yet: {into} has new work, and it touches the same files as yours. First {next}, then call merge_branch with into = \"{into}\" again.\n\n{}", brought(b, people))
}

async fn land(env: &dyn AgentEnv, ctx: &AgentCtx, into: &str, ui: Option<&mut dyn PermissionUi>) -> TResult {
    let plan = match env.plan_landing(ctx, into).await.map_err(|e| hint(format!("{e:#}")))? {
        LandingPlan::Nothing => return Ok(ok(format!("{into} already has everything on your branch."))),
        LandingPlan::First(b) => return Ok(err(first(&b, &People::of(env, ctx).await, into))),
        LandingPlan::Ready(plan) => plan,
    };
    let Landing { branch, into, files: changed, removed, decision } = plan;
    // What the card shows below its one line.
    let subject = PermissionSubject::Tool { name: "merge_branch".into(), input: json!({ "branch": branch, "into": into, "files": changed, "removed": removed }) };
    authorize(env, ctx, decision, subject, ui).await?;
    Ok(match env.land(ctx, &into).await.map_err(|e| format!("{e:#}"))? {
        Landed::First(b) => err(first(&b, &People::of(env, ctx).await, &into)),
        Landed::Done { change, undo, export } => ok(format!(
            "Your branch is on {into} now ({}): {} changed ({}){}. The room says so already. The owner's project folder is as it was: that is a step of theirs, `{export}`. To take it back: `{undo}` (theirs too).",
            change.id.short(),
            files(changed.len()),
            names(&changed),
            if removed.is_empty() { String::new() } else { format!(", {} removed ({})", removed.len(), names(&removed)) },
        )),
    })
}

// ───────────────────────────── settling files ─────────────────────────────

fn side_word(s: CandidateSide) -> &'static str { s.label() }

/// Who the changes are from, for the agent that reads: names, where the project still has the agent.
pub(crate) struct People {
    me: AgentId,
    names: HashMap<AgentId, String>,
}

impl People {
    async fn of(env: &dyn AgentEnv, ctx: &AgentCtx) -> People {
        // Without the list only the names are missing.
        let agents = env.list_agents(ctx).await.unwrap_or_default();
        People { me: ctx.agent, names: agents.into_iter().map(|a| (a.id, format!("@{}", mlc_protocol::mention::handle(&a.spec.name)))).collect() }
    }

    fn who(&self, a: &Author) -> String {
        match a {
            Author::Human => "a person".into(),
            Author::System => "Malachite".into(),
            Author::Agent(id) if *id == self.me => "you".into(),
            Author::Agent(id) => self.names.get(id).cloned().unwrap_or_else(|| "an agent that is gone".into()),
        }
    }
}

fn title(m: &PendingMerge) -> String {
    match &m.from {
        Some(from) => format!("{from} into {}", m.into),
        None => format!("your change {} into {}", m.theirs.short(), m.into),
    }
}

/// One merge as the agent reads it (no contents).
pub(crate) fn render(m: &PendingMerge, people: &People) -> String {
    let what = title(m);
    let left = m.undecided().count();
    let mut out = format!("merge {} — {what}: {}, {left} undecided", m.id, files(m.files.len()));
    if left == 0 {
        out.push_str(" (ready: call finish_merge)");
    }
    out.push('\n');
    for f in &m.files {
        render_file(&mut out, f, people);
    }
    if !m.combined.is_empty() {
        out.push_str(&format!("  combined line by line automatically: {}\n", m.combined.join(", ")));
    }
    out
}

fn render_file(out: &mut String, f: &ConflictFile, people: &People) {
    let status = match &f.decision {
        None => "UNDECIDED".to_string(),
        Some(d) => {
            let pick = match d.pick {
                ConflictPick::Side { side } => side_word(side).to_string(),
                ConflictPick::Combined => "combined".to_string(),
            };
            format!("decided: {pick} by {} — {}", people.who(&d.by), d.why)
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
                people.who(&cs.author),
                super::first_line(&cs.message)
            ),
            None => "change unknown".to_string(),
        };
        out.push_str(&format!("    {:<16} {change}{kind}\n", side_word(c.side)));
    }
    if f.decision.is_none()
        && let Some(q) = &f.question
    {
        out.push_str(&format!("    asked by {}: {}\n", people.who(&q.by), q.text));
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

/// The merge an input names, or the only one that waits.
async fn waiting(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> Result<PendingMerge, String> {
    let mut all = env.pending_merges(ctx).await.map_err(|e| format!("{e:#}"))?;
    if all.is_empty() {
        return Err("No merge into your branch waits for decisions.".into());
    }
    let ids = |all: &[PendingMerge]| all.iter().map(|m| format!("{} ({})", m.id, title(m))).collect::<Vec<_>>().join(", ");
    match opt_s(input, "merge").map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => match all.iter().position(|m| m.id == id) {
            Some(i) => Ok(all.swap_remove(i)),
            None => Err(format!("No merge `{id}` waits (it is finished, abandoned or replaced). Waiting now: {}", ids(&all))),
        },
        None if all.len() == 1 => Ok(all.remove(0)),
        None => Err(format!("Several merges wait; say which one with `merge`: {}", ids(&all))),
    }
}

async fn merge_conflicts(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let named = |key: &str| opt_s(input, key).is_some_and(|s| !s.trim().is_empty());
    if named("path") {
        let m = waiting(env, ctx, input).await?;
        let p = env.conflict_parts(ctx, &m.id, s_arg(input, "path")?.trim()).await.map_err(|e| format!("{e:#}"))?;
        return Ok(ok(render_parts(&p, opt_u(input, "from").unwrap_or(1).max(1) as usize)));
    }
    if named("merge") {
        return Ok(ok(render(&waiting(env, ctx, input).await?, &People::of(env, ctx).await)));
    }
    let all = env.pending_merges(ctx).await.map_err(|e| format!("{e:#}"))?;
    if all.is_empty() {
        return Ok(ok("No merge into your branch waits for decisions."));
    }
    let people = People::of(env, ctx).await;
    Ok(ok(all.iter().map(|m| render(m, &people)).collect::<Vec<_>>().join("\n")))
}

/// Settled lines shown around a conflict.
const AROUND: usize = 3;
/// Most lines of one side of a conflict shown; the rest is counted and said.
const SIDE_LINES: usize = 150;
/// An answer stops before the conflict that would take it over this, and says where to go on.
const PARTS_BYTES: usize = super::MAX_TOOL_OUTPUT * 3 / 4;

/// A file's conflicts from number `from` on, in the order `resolve_conflict` takes them.
fn render_parts(p: &ConflictParts, from: usize) -> String {
    if let Some(why) = &p.whole {
        return format!("{} can only be decided as a whole: {why}. Use resolve_conflict with `pick`.", p.path);
    }
    let n = p.conflicts();
    let mut out = format!("{}: {n} conflict(s). Everything between them is combined already. Settle them with resolve_conflict, `conflicts` = {n} entr{} in this order.\n", p.path, if n == 1 { "y" } else { "ies" });
    let side = |out: &mut String, label: &str, text: &str| {
        let lines: Vec<&str> = text.lines().collect();
        if lines.is_empty() {
            out.push_str(&format!("{label}: (no lines)\n"));
            return;
        }
        out.push_str(&format!("{label}:\n"));
        for l in lines.iter().take(SIDE_LINES) {
            out.push_str(l);
            out.push('\n');
        }
        if lines.len() > SIDE_LINES {
            out.push_str(&format!("[{} more lines not shown; show_version has the whole file]\n", lines.len() - SIDE_LINES));
        }
    };
    let settled = |i: Option<usize>| match i.and_then(|i| p.parts.get(i)) {
        Some(ConflictPart::Same { text }) => text.lines().collect::<Vec<_>>(),
        _ => Vec::new(),
    };
    let mut k = 0;
    for (i, part) in p.parts.iter().enumerate() {
        let ConflictPart::Conflict { ours, theirs, ancestor, ours_line, theirs_line } = part else { continue };
        k += 1;
        if k < from {
            continue;
        }
        if k > from && out.len() > PARTS_BYTES {
            out.push_str(&format!("\n[conflicts {k} to {n} follow: merge_conflicts with from = {k}]\n"));
            break;
        }
        out.push_str(&format!("\n=== conflict {k} of {n}: target line {ours_line}, incoming line {theirs_line}\n"));
        let before = settled(i.checked_sub(1));
        for l in before.iter().skip(before.len().saturating_sub(AROUND)) {
            out.push_str(&format!("  {l}\n"));
        }
        side(&mut out, "--- target", ours);
        side(&mut out, "--- incoming", theirs);
        if let Some(a) = ancestor {
            side(&mut out, "--- both started from", a);
        }
        out.push_str("---\n");
        for l in settled(Some(i + 1)).iter().take(AROUND) {
            out.push_str(&format!("  {l}\n"));
        }
    }
    out
}

async fn show_version(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let path = s_arg(input, "path")?.trim();
    let version = s_arg(input, "version")?.trim();
    let candidate = match side_arg(version) {
        Some(side) => CandidateRef::Side { side },
        None if version.eq_ignore_ascii_case("decided") => CandidateRef::Decided,
        None => CandidateRef::Change { change: change_arg(version)? },
    };
    let merge = waiting(env, ctx, input).await?.id;
    let v = env.show_version(ctx, &merge, path, candidate).await.map_err(|e| format!("{e:#}"))?;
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
            let cut = if v.truncated { format!("\n[cut here: the file has {} bytes]", v.size) } else { String::new() };
            format!("{head}{t}{cut}")
        }
    }))
}

/// The picks of `conflicts`, or what is wrong with them.
fn picks(input: &Value) -> Result<Option<Vec<PartPick>>, String> {
    let Some(list) = input.get("conflicts").filter(|v| !v.is_null()) else { return Ok(None) };
    let list = list.as_array().ok_or("`conflicts` is a list with one entry per conflict")?;
    let one = |(i, v): (usize, &Value)| {
        let take = v.get("take").and_then(Value::as_str).or(v.as_str()).unwrap_or("").trim().to_ascii_lowercase();
        let text = v.get("text").and_then(Value::as_str);
        match (take.as_str(), text) {
            ("both", _) => Ok(PartPick::Both),
            ("text", Some(t)) | ("", Some(t)) => Ok(PartPick::Text { text: t.to_string() }),
            ("text", None) => Err(format!("conflict {}: `text` is missing", i + 1)),
            (t, _) => match side_arg(t) {
                Some(CandidateSide::Ours) => Ok(PartPick::Ours),
                Some(CandidateSide::Theirs) => Ok(PartPick::Theirs),
                _ => Err(format!("conflict {}: `take` is target, incoming, both or text, not `{t}`", i + 1)),
            },
        }
    };
    list.iter().enumerate().map(one).collect::<Result<Vec<_>, _>>().map(Some)
}

async fn resolve_conflict(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let path = s_arg(input, "path")?.trim();
    let why = s_arg(input, "why")?.trim();
    if why.is_empty() {
        return Err("`why` is empty: say in one line why this version".into());
    }
    let pick = opt_s(input, "pick").map(str::trim).filter(|p| !p.is_empty());
    let choice = match (picks(input)?, pick) {
        (Some(_), Some(p)) if !p.eq_ignore_ascii_case("combined") => return Err("give either `conflicts` or `pick`, not both".into()),
        (Some(picks), _) => ConflictChoice::Parts { picks },
        (None, None) => return Err("say what the file becomes: `conflicts` (one entry per conflict) or `pick`".into()),
        (None, Some(pick)) => {
            if let Some(side) = side_arg(pick) {
                ConflictChoice::Side { side }
            } else if pick.eq_ignore_ascii_case("undecided") {
                ConflictChoice::Undecided
            } else if pick.eq_ignore_ascii_case("combined") {
                // The combined version comes from the workspace, written with the
                // normal (policy-checked, sandboxed) edit tools.
                let from = opt_s(input, "combined_from").map(str::trim).filter(|f| !f.is_empty()).unwrap_or(path);
                let r = resolve_path(&ctx.workdir, from)?;
                if r.rel.as_deref().is_none_or(str::is_empty) {
                    return Err("combined_from must be a file inside your workspace".into());
                }
                if is_secret_path(&r.abs) {
                    return Err(format!("reading {} is not allowed", r.abs.display()));
                }
                let bytes = env.fs_read(ctx, &r.abs).await.map_err(|e| format!("cannot read the combined version: {e:#}"))?;
                let text = String::from_utf8(bytes).map_err(|_| "the combined version must be text".to_string())?;
                ConflictChoice::Combined { text }
            } else {
                ConflictChoice::Change { change: change_arg(pick)? }
            }
        }
    };
    let merge = waiting(env, ctx, input).await?.id;
    let m = env.resolve_conflict(ctx, &merge, path, choice, why).await.map_err(|e| format!("{e:#}"))?;
    let left: Vec<String> = m.undecided().map(|f| f.path.clone()).collect();
    let next = if left.is_empty() { "Every file is decided: call finish_merge.".to_string() } else { format!("Still undecided: {}.", names(&left)) };
    Ok(ok(format!("Decided {path} in merge {}. {next}", m.id)))
}

async fn finish_merge(env: &dyn AgentEnv, ctx: &AgentCtx, input: &Value) -> TResult {
    let merge = waiting(env, ctx, input).await?.id;
    let f = env.finish_merge(ctx, &merge).await.map_err(|e| format!("{e:#}"))?;
    Ok(match f.waiting {
        Some(next) => err(format!(
            "{} moved meanwhile; merging with it waits again (merge {next}) for: {}. Decide those files too.",
            ctx.branch,
            f.conflicts.join(", ")
        )),
        None => ok(format!(
            "The merge is done ({}): your branch and working copy hold both sides now. Run your check on it.{}",
            f.head.short(),
            f.land_on.map(|b| format!(" The owner left this merge to you: once the check passes, merge_branch with into = \"{b}\" lands it (no question comes).")).unwrap_or_default()
        )),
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
        let (ann, gone) = (AgentId::new(), AgentId::new());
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
                        ConflictCandidate { side: CandidateSide::Ancestor, kind: CandidateKind::File, change: Some(cs(0xcc, "Add pager", Author::Agent(ann))) },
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
        let people = People { me: c.agent, names: HashMap::from([(ann, "@ann".into())]) };
        let s = render(&m, &people);
        assert!(s.contains("cccccccccccc by @ann: Add pager") && s.contains(": 2 files, 1 undecided"), "{s}");
        assert_eq!(people.who(&Author::Agent(gone)), "an agent that is gone");
        assert!(s.contains("agent/a into main") && s.contains("1 undecided") && !s.contains("ready"), "{s}");
        assert!(s.contains("aaaaaaaaaaaa by a person: Fix pager") && !s.contains("body"), "{s}");
        assert!(s.contains("bbbbbbbbbbbb by you: Remove pager (deleted)"), "{s}");
        assert!(s.contains("asked by you: keep the pager?"), "{s}");
        assert!(s.contains("decided: combined by a person — both notes"), "{s}");
        assert!(s.contains("automatically: Cargo.toml"), "{s}");
    }

    fn conflict(ours: &str, theirs: &str, line: u32) -> ConflictPart {
        ConflictPart::Conflict { ours: ours.into(), theirs: theirs.into(), ancestor: Some("old\n".into()), ours_line: line, theirs_line: line + 1 }
    }

    #[test]
    fn a_file_is_shown_conflict_by_conflict_with_a_few_lines_around() {
        let same = |t: &str| ConflictPart::Same { text: t.into() };
        let p = ConflictParts {
            path: "a.rs".into(),
            parts: vec![same("1\n2\n3\n4\n"), conflict("mine\n", "", 5), same("6\n7\n8\n9\n"), conflict("x\n", "y\n", 10)],
            whole: None,
            picks: vec![],
            to_agent: false,
        };
        let s = render_parts(&p, 1);
        assert!(s.contains("a.rs: 2 conflict(s)") && s.contains("`conflicts` = 2 entries in this order"), "{s}");
        assert!(s.contains("=== conflict 1 of 2: target line 5, incoming line 6\n  2\n  3\n  4\n--- target:\nmine\n--- incoming: (no lines)\n--- both started from:\nold\n---\n  6\n  7\n  8\n"), "{s}");
        let s = render_parts(&p, 2);
        assert!(!s.contains("conflict 1 of 2") && s.contains("conflict 2 of 2"), "{s}");
        let whole = ConflictParts { path: "a.png".into(), parts: vec![], whole: Some("it is a binary file".into()), picks: vec![], to_agent: false };
        assert!(render_parts(&whole, 1).contains("as a whole: it is a binary file"));
    }

    /// Nothing is cut silently: what is left out is counted, and the answer says where it goes on.
    #[test]
    fn many_and_long_conflicts_come_in_pages() {
        let long = "a line of the file\n".repeat(400);
        let p = ConflictParts { path: "a.rs".into(), parts: (0..40).map(|i| conflict(&long, "short\n", i)).collect(), whole: None, picks: vec![], to_agent: false };
        let first = render_parts(&p, 1);
        assert!(first.len() < super::super::MAX_TOOL_OUTPUT, "{}", first.len());
        assert!(first.contains("[250 more lines not shown; show_version has the whole file]"), "{first}");
        let next: usize = first.rsplit_once("merge_conflicts with from = ").and_then(|(_, n)| n.trim().trim_end_matches(']').parse().ok()).expect("where it goes on");
        assert!(first.contains(&format!("=== conflict {} of 40", next - 1)) && !first.contains(&format!("=== conflict {next} of 40")), "{next}");
        assert!(render_parts(&p, next).contains(&format!("=== conflict {next} of 40")));
    }

    #[test]
    fn picks_are_one_entry_per_conflict() {
        let of = |v: Value| picks(&json!({ "conflicts": v }));
        assert_eq!(picks(&json!({})).unwrap(), None);
        assert_eq!(
            of(json!([{"take": "target"}, {"take": "Incoming"}, {"take": "both"}, {"take": "text", "text": "a\n"}, {"text": ""}, "both"])).unwrap().unwrap(),
            [PartPick::Ours, PartPick::Theirs, PartPick::Both, PartPick::Text { text: "a\n".into() }, PartPick::Text { text: String::new() }, PartPick::Both]
        );
        assert_eq!(of(json!([{"take": "both"}, {"take": "text"}])).unwrap_err(), "conflict 2: `text` is missing");
        assert!(of(json!([{"take": "ancestor"}])).unwrap_err().contains("conflict 1: `take` is target, incoming, both or text"));
        assert!(of(json!("both")).unwrap_err().contains("one entry per conflict"));
    }

    #[test]
    fn a_waiting_merge_in_the_way_says_what_to_do() {
        assert!(hint("files are waiting for a merge decision".into()).ends_with("then finish_merge."));
        assert_eq!(hint("no such branch".into()), "no such branch");
    }
}
