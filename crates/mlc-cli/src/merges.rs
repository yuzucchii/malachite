//! `mlc vcs conflicts|pick|show|finish|abort`: merges waiting for decisions
//! (docs/VCS_FINGERPRINT_PLAN.md §6). `mlc merge` ([`crate::merge`]) is the tool to use; these are its single steps by name.
//!
//! A merge is addressed by `--merge <id or prefix>`, or found from the file
//! named (the one merge waiting on it), or is the only one waiting. Versions
//! are named by side (`target`, `incoming`, `ancestor`) or by the change that
//! made them. Listing never prints file contents; `show` does, on request.

use crate::cli::VcsCmd;
use crate::commands::Ctx;
use crate::format::*;
use crate::room::{Directory, resolve_category, unexpected};
use crate::style::*;
use crate::{out, out_json, outln};
use anyhow::{Context, Result, bail};
use mlc_client::Client;
use mlc_protocol::*;
use serde_json::json;

/// Run one of the merge-decision commands of `mlc vcs`.
pub async fn cmd(ctx: &Ctx, c: &Client, cmd: VcsCmd) -> Result<i32> {
    match cmd {
        VcsCmd::Conflicts { project, merge } => {
            let cat = resolve_category(c, &project).await?;
            let mut list = pending(c, cat.id).await?;
            if let Some(q) = &merge {
                let m = choose(&list, Some(q), None)?.clone();
                list = vec![m];
            }
            if ctx.json {
                out_json(&list);
                return Ok(0);
            }
            if list.is_empty() {
                outln(&dim("no merge is waiting for a decision"));
                return Ok(0);
            }
            let names = Names::new(&c.agents(Some(cat.id)).await.unwrap_or_default());
            let now = now_ms();
            let mut s = String::new();
            for m in &list {
                s.push_str(&render(m, &names, now));
                s.push('\n');
            }
            out(&s);
            let addr = if list.len() > 1 { " --merge <id>" } else { "" };
            outln(&dim(&format!(
                "decide with: mlc vcs pick {project} <file> <target|incoming|change id|combined --from <path>> --why \"...\"{addr}\n\
                 see a version with: mlc vcs show {project} <file> <version>{addr}"
            )));
        }
        VcsCmd::Pick { project, file, version, why, from, merge } => {
            let cat = resolve_category(c, &project).await?;
            let list = pending(c, cat.id).await?;
            let m = choose(&list, merge.as_deref(), Some(&file))?;
            let pick = parse_choice(&version, from.as_deref())?;
            let undo = pick == ConflictChoice::Undecided;
            let m = decide(c, cat.id, &m.id, &file, pick, why).await?;
            if ctx.json {
                out_json(&m);
                return Ok(0);
            }
            let names = Names::new(&c.agents(Some(cat.id)).await.unwrap_or_default());
            match (undo, m.file(&file).and_then(|f| f.decision.as_ref())) {
                (false, Some(d)) => outln(&format!("{} keeps {}", bold(&file), decision_text(m.file(&file).unwrap(), d, &names))),
                _ => outln(&format!("{} waits for a decision again", bold(&file))),
            }
            let waiting = m.undecided().count();
            if waiting == 0 {
                outln(&dim(&format!("every file is decided; land it with: mlc vcs finish {project}{}", merge_flag(&list, &m))));
            } else {
                outln(&dim(&format!("{} for a decision", if waiting == 1 { "1 file still waits".into() } else { format!("{waiting} files still wait") })));
            }
        }
        VcsCmd::Show { project, file, version, merge } => {
            let cat = resolve_category(c, &project).await?;
            let list = pending(c, cat.id).await?;
            let m = choose(&list, merge.as_deref(), Some(&file))?;
            let candidate = parse_version(&version)?;
            let r = c
                .call(Request::ShowVersion { category: cat.id, merge: m.id.clone(), path: file.clone(), candidate: candidate.clone() })
                .await?;
            let Response::VersionContents(v) = r else { return Err(unexpected(&r)) };
            if ctx.json {
                out_json(&v);
                return Ok(0);
            }
            // A long file comes in pieces: all of it is printed.
            let (mut more, mut at) = (v.truncated, v.text.as_ref().map_or(0, String::len) as u64);
            match (&v.kind, &v.text) {
                (CandidateKind::Missing, _) => outln(&dim(&format!("{file} does not exist in this version"))),
                (CandidateKind::Folder, _) => outln(&dim(&format!("{file} is a folder in this version"))),
                (CandidateKind::File, None) => outln(&dim(&format!("{file} is not text ({})", bytes(v.size)))),
                (CandidateKind::File, Some(text)) => {
                    out(text);
                    while more {
                        let next = version_from(c, cat.id, &m.id, &file, candidate.clone(), at).await?;
                        let text = next.text.unwrap_or_default();
                        out(&text);
                        at += text.len() as u64;
                        more = next.truncated && !text.is_empty();
                    }
                }
            }
        }
        VcsCmd::Finish { project, merge } => {
            let cat = resolve_category(c, &project).await?;
            let list = pending(c, cat.id).await?;
            let m = choose(&list, merge.as_deref(), None)?;
            let r = c.call(Request::FinishMerge { category: cat.id, merge: m.id.clone() }).await?;
            let Response::Merged { head, conflicts, merge: again } = r else { return Err(unexpected(&r)) };
            if ctx.json {
                out_json(&json!({ "head": head, "conflicts": conflicts, "merge": again }));
                return Ok(if again.is_some() { 2 } else { 0 });
            }
            match again {
                None => outln(&format!("landed the merge into {} → {}", bold(&m.into), yellow(&head.short()))),
                Some(id) => {
                    outln(&yellow(&format!(
                        "{} changed meanwhile; the merge waits again ({}) for a decision on:",
                        bold(&m.into),
                        bold(&id)
                    )));
                    for f in &conflicts {
                        outln(&format!("  {} {f}", paint("1;31", "C")));
                    }
                    outln(&dim(&format!("see them with: mlc vcs conflicts {project}")));
                    return Ok(2);
                }
            }
        }
        VcsCmd::Abort { project, merge } => {
            let cat = resolve_category(c, &project).await?;
            let list = pending(c, cat.id).await?;
            let m = choose(&list, merge.as_deref(), None)?;
            c.call_ok(Request::AbortMerge { category: cat.id, merge: m.id.clone() }).await?;
            if ctx.json {
                out_json(&json!({ "abandoned": m.id }));
            } else {
                outln(&format!("abandoned the merge into {}; it is unchanged", bold(&m.into)));
            }
        }
        other => bail!("not a merge decision command: {other:?}"),
    }
    Ok(0)
}

/// Decide a file of a waiting merge.
pub(crate) async fn decide(c: &Client, category: CategoryId, merge: &str, path: &str, pick: ConflictChoice, why: String) -> Result<PendingMerge> {
    match c.call(Request::ResolveFile { category, merge: merge.into(), path: path.into(), pick, why }).await? {
        Response::PendingMerge(m) => Ok(m),
        other => Err(unexpected(&other)),
    }
}

/// One version of a file from byte `offset` on.
pub(crate) async fn version_from(c: &Client, category: CategoryId, merge: &str, path: &str, candidate: CandidateRef, offset: u64) -> Result<VersionContents> {
    match c.call(Request::VersionText { category, merge: merge.into(), path: path.into(), candidate, offset }).await? {
        Response::VersionContents(v) => Ok(v),
        other => Err(unexpected(&other)),
    }
}

pub(crate) async fn pending(c: &Client, category: CategoryId) -> Result<Vec<PendingMerge>> {
    match c.call(Request::PendingMerges { category }).await? {
        Response::PendingMerges(v) => Ok(v),
        other => Err(unexpected(&other)),
    }
}

fn merge_flag(list: &[PendingMerge], m: &PendingMerge) -> String {
    if list.len() > 1 { format!(" --merge {}", m.id) } else { String::new() }
}

/// The merge a command means: `--merge` (id or unique prefix), else the one
/// waiting on `file`, else the only one.
pub fn choose<'a>(list: &'a [PendingMerge], merge: Option<&str>, file: Option<&str>) -> Result<&'a PendingMerge> {
    if list.is_empty() {
        bail!("no merge is waiting for a decision");
    }
    if let Some(q) = merge {
        let q = q.trim().to_ascii_lowercase();
        let hits: Vec<_> = list.iter().filter(|m| m.id.starts_with(&q)).collect();
        return match hits.as_slice() {
            [m] => Ok(m),
            [] => bail!("no waiting merge `{q}` (see mlc vcs conflicts)"),
            _ => bail!("`{q}` names several waiting merges; give more of the id"),
        };
    }
    let candidates: Vec<_> = match file {
        Some(f) => list.iter().filter(|m| m.file(f).is_some()).collect(),
        None => list.iter().collect(),
    };
    match (candidates.as_slice(), file) {
        ([m], _) => Ok(m),
        ([], Some(f)) => bail!("no waiting merge has a decision to take on {f} (see mlc vcs conflicts)"),
        (_, Some(f)) => bail!("several merges wait on {f}; pass --merge <id> (see mlc vcs conflicts)"),
        (_, None) => bail!("{} merges are waiting; pass --merge <id> (see mlc vcs conflicts)", candidates.len()),
    }
}

fn side_word(s: &str) -> Option<CandidateSide> {
    match s.to_ascii_lowercase().as_str() {
        "target" | "ours" => Some(CandidateSide::Ours),
        "incoming" | "theirs" => Some(CandidateSide::Theirs),
        "ancestor" | "base" | "common" => Some(CandidateSide::Ancestor),
        _ => None,
    }
}

fn change_word(s: &str) -> Result<String> {
    let h = s.trim().trim_start_matches("cs_").to_ascii_lowercase();
    if h.len() < 4 || !h.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("`{s}` is not a version: use target, incoming, ancestor or a change id (at least 4 hex digits)");
    }
    Ok(h)
}

/// `pick`'s version argument.
pub fn parse_choice(version: &str, from: Option<&std::path::Path>) -> Result<ConflictChoice> {
    let v = version.trim();
    if v.eq_ignore_ascii_case("combined") {
        let Some(path) = from else { bail!("a combined version needs --from <file holding it>") };
        let text = std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
        return Ok(ConflictChoice::Combined { text });
    }
    if from.is_some() {
        bail!("--from goes with the version `combined`");
    }
    if v.eq_ignore_ascii_case("none") || v.eq_ignore_ascii_case("undecided") {
        return Ok(ConflictChoice::Undecided);
    }
    if let Some(side) = side_word(v) {
        return Ok(ConflictChoice::Side { side });
    }
    Ok(ConflictChoice::Change { change: change_word(v)? })
}

/// `show`'s version argument.
pub fn parse_version(version: &str) -> Result<CandidateRef> {
    let v = version.trim();
    if v.eq_ignore_ascii_case("chosen") || v.eq_ignore_ascii_case("decided") {
        return Ok(CandidateRef::Decided);
    }
    if let Some(side) = side_word(v) {
        return Ok(CandidateRef::Side { side });
    }
    Ok(CandidateRef::Change { change: change_word(v)? })
}

fn side_name(s: CandidateSide) -> &'static str {
    match s {
        CandidateSide::Ours => "target",
        CandidateSide::Theirs => "incoming",
        CandidateSide::Ancestor => "ancestor",
    }
}

fn candidate_text(c: &ConflictCandidate, names: &Names, now: Millis) -> String {
    let what = match c.kind {
        CandidateKind::File => String::new(),
        CandidateKind::Missing => dim(" (deleted)"),
        CandidateKind::Folder => dim(" (a folder)"),
    };
    match &c.change {
        Some(cs) => format!(
            "{:<9} {}  {}  {}{}  {}",
            side_name(c.side),
            yellow(&cs.id.short()),
            names.author(&cs.author),
            headline(&cs.message, 60),
            what,
            dim(&ago(cs.created_ms, now)),
        ),
        None => format!("{:<9} {}{}", side_name(c.side), dim("(no change found)"), what),
    }
}

fn decision_text(f: &ConflictFile, d: &ConflictDecision, names: &Names) -> String {
    let what = match &d.pick {
        ConflictPick::Side { side } => {
            let change = f.candidate(*side).and_then(|c| c.change.as_ref()).map(|cs| format!(" {}", yellow(&cs.id.short())));
            format!("the {} version{}", side_name(*side), change.unwrap_or_default())
        }
        ConflictPick::Combined => "a combined version".to_string(),
    };
    let why = if d.why.is_empty() { String::new() } else { format!(": \"{}\"", one_line(&d.why)) };
    format!("{what} (chosen by {}{why})", names.author_plain(&d.by))
}

/// One merge, one block per file: its versions as changes, the decision, the question.
pub fn render(m: &PendingMerge, names: &Names, now: Millis) -> String {
    let from = m.from.as_deref().map(|b| format!("{b} into ")).unwrap_or_else(|| "concurrent changes into ".into());
    let decided = m.files.len() - m.undecided().count();
    let mut s = format!(
        "{} {}{}  {}\n",
        bold(&format!("merge {}", m.id)),
        from,
        bold(&m.into),
        dim(&format!("{decided}/{} decided, started {}", m.files.len(), ago(m.created_ms, now))),
    );
    for f in &m.files {
        let state = match &f.decision {
            Some(d) => green(&format!("keeps {}", decision_text(f, d, names))),
            None => paint("1;31", "UNDECIDED"),
        };
        s.push_str(&format!("  {}  {}\n", bold(&f.path), state));
        for c in &f.candidates {
            s.push_str(&format!("      {}\n", candidate_text(c, names, now)));
        }
        if let Some(q) = &f.question {
            s.push_str(&format!("      {} {} asks: {}\n", cyan("?"), names.author_plain(&q.by), q.text));
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pm(id: &str, files: &[&str]) -> PendingMerge {
        PendingMerge {
            id: id.into(),
            into: "main".into(),
            from: Some("agent/a".into()),
            ours: ChangesetId([1; 32]),
            theirs: ChangesetId([2; 32]),
            author: Author::Human,
            message: "merge".into(),
            created_ms: 0,
            files: files
                .iter()
                .map(|p| ConflictFile { path: (*p).into(), candidates: vec![], decision: None, question: None })
                .collect(),
            combined: vec![],
        }
    }

    #[test]
    fn addressing() {
        let list = vec![pm("aaaa1111", &["a.rs", "both.rs"]), pm("bbbb2222", &["b.rs", "both.rs"])];
        assert_eq!(choose(&list, None, Some("a.rs")).unwrap().id, "aaaa1111");
        assert_eq!(choose(&list, Some("bb"), Some("both.rs")).unwrap().id, "bbbb2222");
        assert!(choose(&list, None, Some("both.rs")).unwrap_err().to_string().contains("--merge"));
        assert!(choose(&list, None, None).is_err());
        assert!(choose(&list, None, Some("c.rs")).is_err());
        assert!(choose(&[], None, None).unwrap_err().to_string().contains("no merge"));
        assert_eq!(choose(&list[..1], None, None).unwrap().id, "aaaa1111");
    }

    #[test]
    fn versions() {
        assert_eq!(parse_choice("target", None).unwrap(), ConflictChoice::Side { side: CandidateSide::Ours });
        assert_eq!(parse_choice("Incoming", None).unwrap(), ConflictChoice::Side { side: CandidateSide::Theirs });
        assert_eq!(parse_choice("cs_ABCD12", None).unwrap(), ConflictChoice::Change { change: "abcd12".into() });
        assert_eq!(parse_choice("none", None).unwrap(), ConflictChoice::Undecided);
        assert!(parse_choice("abc", None).is_err());
        assert!(parse_choice("combined", None).is_err());
        assert!(parse_choice("target", Some(std::path::Path::new("/x"))).is_err());
        assert_eq!(parse_version("chosen").unwrap(), CandidateRef::Decided);
        assert_eq!(parse_version("ancestor").unwrap(), CandidateRef::Side { side: CandidateSide::Ancestor });
    }
}
