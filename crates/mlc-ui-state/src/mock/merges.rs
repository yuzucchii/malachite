//! Merges waiting for decisions in [`super::MockSource`]
//! (docs/VCS_FINGERPRINT_PLAN.md §6): a seeded demo merge and the six requests.

use super::{Db, MockInner, not_found, rpc_err};
use mlc_protocol::*;
use std::collections::HashMap;

/// A waiting merge plus the contents its versions show.
pub(super) struct MockMerge {
    pub merge: PendingMerge,
    /// Per path: (target, incoming, common ancestor) text.
    pub texts: HashMap<String, [String; 3]>,
    /// Per path: combined text picked by someone.
    pub combined: HashMap<String, String>,
}

fn slot(side: CandidateSide) -> usize {
    match side {
        CandidateSide::Ours => 0,
        CandidateSide::Theirs => 1,
        CandidateSide::Ancestor => 2,
    }
}

impl MockInner {
    /// Answer one of the merge-decision requests.
    pub(super) fn handle_merge(&self, db: &mut Db, request: Request) -> Result<Response, String> {
        let missing = |id: &str| not_found(format!("a merge `{id}` waiting for decisions"));
        Ok(match request {
            Request::PendingMerges { category } => {
                Response::PendingMerges(db.merges.get(&category).map(|v| v.iter().map(|m| m.merge.clone()).collect()).unwrap_or_default())
            }
            Request::Conflicts { category, merge } => {
                Response::PendingMerge(Self::find_merge(db, category, &merge).ok_or_else(|| missing(&merge))?.merge.clone())
            }
            Request::ResolveFile { category, merge, path, pick, why } => {
                let m = Self::find_merge(db, category, &merge).ok_or_else(|| missing(&merge))?;
                let f = m.merge.files.iter_mut().find(|f| f.path == path).ok_or_else(|| not_found(format!("{path} among the files of this merge")))?;
                let decided = |pick| ConflictDecision { pick, result: CandidateKind::File, by: Author::Human, why: why.trim().to_string(), decided_ms: now_ms() };
                f.decision = match pick {
                    ConflictChoice::Undecided => None,
                    ConflictChoice::Side { side } => Some(decided(ConflictPick::Side { side })),
                    ConflictChoice::Change { change } => {
                        let side = f.candidate_by_change(&change).map_err(|e| rpc_err(ErrorCode::BadRequest, e))?.side;
                        Some(decided(ConflictPick::Side { side }))
                    }
                    ConflictChoice::Parts { .. } | ConflictChoice::Draft { .. } | ConflictChoice::ToAgent | ConflictChoice::File { .. } => return Err(rpc_err(ErrorCode::Unavailable, "not in the mock data")),
                    ConflictChoice::Combined { text } => {
                        m.combined.insert(path.clone(), text);
                        Some(decided(ConflictPick::Combined))
                    }
                };
                let merge = m.merge.clone();
                self.emit(Event::MergeResolved { category, merge: merge.clone(), path });
                Response::PendingMerge(merge)
            }
            Request::ShowVersion { category, merge, path, candidate } => {
                let m = Self::find_merge(db, category, &merge).ok_or_else(|| missing(&merge))?;
                let f = m.merge.file(&path).ok_or_else(|| not_found(format!("{path} among the files of this merge")))?;
                let texts = m.texts.get(&path);
                let (side, text) = match candidate {
                    CandidateRef::Side { side } => (Some(side), texts.map(|t| t[slot(side)].clone())),
                    CandidateRef::Change { change } => {
                        let side = f.candidate_by_change(&change).map_err(|e| rpc_err(ErrorCode::BadRequest, e))?.side;
                        (Some(side), texts.map(|t| t[slot(side)].clone()))
                    }
                    CandidateRef::Decided => match f.decision.as_ref().map(|d| &d.pick) {
                        Some(ConflictPick::Side { side }) => (None, texts.map(|t| t[slot(*side)].clone())),
                        Some(ConflictPick::Combined) => (None, m.combined.get(&path).cloned()),
                        None => return Err(rpc_err(ErrorCode::Conflict, format!("{path} has no decision yet"))),
                    },
                };
                let change = side.and_then(|s| f.candidate(s)).and_then(|c| c.change.clone());
                let text = text.unwrap_or_default();
                Response::VersionContents(VersionContents {
                    path,
                    side,
                    change,
                    kind: CandidateKind::File,
                    size: text.len() as u64,
                    text: Some(text),
                    truncated: false,
                })
            }
            Request::FinishMerge { category, merge } => {
                let m = Self::find_merge(db, category, &merge).ok_or_else(|| missing(&merge))?;
                let waiting: Vec<String> = m.merge.undecided().map(|f| f.path.clone()).collect();
                if !waiting.is_empty() {
                    return Err(rpc_err(ErrorCode::Conflict, format!("the merge still waits for a decision on {}", waiting.join(", "))));
                }
                let (into, message, files) = (m.merge.into.clone(), m.merge.message.clone(), m.merge.files.len() as u32);
                Self::take_merge(db, category, &merge);
                let info = self.commit(db, category, &into, Author::Human, &message, files, None);
                self.emit(Event::MergeFinished { category, merge, into, landed: Some(info.clone()) });
                Response::Merged { head: info.id, conflicts: vec![], merge: None }
            }
            Request::AbortMerge { category, merge } => {
                let m = Self::take_merge(db, category, &merge).ok_or_else(|| missing(&merge))?;
                self.emit(Event::MergeFinished { category, merge, into: m.merge.into, landed: None });
                Response::Ok
            }
            other => return Err(rpc_err(ErrorCode::BadRequest, format!("not a merge request: {other:?}"))),
        })
    }

    fn find_merge<'a>(db: &'a mut Db, category: CategoryId, id: &str) -> Option<&'a mut MockMerge> {
        db.merges.get_mut(&category)?.iter_mut().find(|m| m.merge.id == id)
    }

    fn take_merge(db: &mut Db, category: CategoryId, id: &str) -> Option<MockMerge> {
        let list = db.merges.get_mut(&category)?;
        let i = list.iter().position(|m| m.merge.id == id)?;
        Some(list.remove(i))
    }
}

/// Seed: `agent_branch` merged into main waits on two files; the agent
/// proposed a combined version for one and asks about the other.
pub(super) fn seed_merge(inner: &MockInner, db: &mut Db, category: CategoryId, agent: &AgentInfo, other: &AgentInfo) {
    let target = inner.commit(db, category, "main", Author::Agent(other.id), "Atlas: match `env` wrappers before flags", 1, None);
    let incoming = inner.commit(db, category, &agent.branch, Author::Agent(agent.id), "Quill: handle xargs wrappers", 2, None);
    let ancestor = db
        .log
        .get(&category)
        .and_then(|l| l.iter().find(|c| c.branch == "main" && c.id != target.id))
        .cloned();
    let candidates = |kind_theirs: CandidateKind| {
        vec![
            ConflictCandidate { side: CandidateSide::Ours, kind: CandidateKind::File, change: Some(target.clone()) },
            ConflictCandidate { side: CandidateSide::Theirs, kind: kind_theirs, change: Some(incoming.clone()) },
            ConflictCandidate { side: CandidateSide::Ancestor, kind: CandidateKind::File, change: ancestor.clone() },
        ]
    };
    let created_ms = now_ms().saturating_sub(20 * 60_000);
    let merge = PendingMerge {
        id: "4d2c9a71e0b35f86".into(),
        into: "main".into(),
        from: Some(agent.branch.clone()),
        ours: target.id,
        theirs: incoming.id,
        author: Author::Human,
        message: format!("merge {} into main", agent.branch),
        created_ms,
        files: vec![
            ConflictFile {
                path: "crates/mlc-policy/src/parse.rs".into(),
                candidates: candidates(CandidateKind::File),
                decision: Some(ConflictDecision {
                    pick: ConflictPick::Combined,
                    result: CandidateKind::File,
                    by: Author::Agent(agent.id),
                    why: "both are needed: env is unwrapped first, then xargs".into(),
                    decided_ms: created_ms + 60_000,
                }),
                question: None,
            },
            ConflictFile {
                path: "crates/mlc-policy/tests/wrappers.rs".into(),
                candidates: candidates(CandidateKind::File),
                decision: None,
                question: Some(ConflictQuestion {
                    by: Author::Agent(agent.id),
                    text: "Both add a test named `wrapped_rm`. Keep Atlas's, mine, or both under new names?".into(),
                    asked_ms: created_ms + 90_000,
                }),
            },
        ],
        combined: vec!["crates/mlc-policy/src/parse.rs".into()],
    };
    let parse = [
        "fn unwrap(argv: &[String]) -> &[String] {\n    if argv[0] == \"env\" { return skip_assignments(&argv[1..]); }\n    argv\n}\n",
        "fn unwrap(argv: &[String]) -> &[String] {\n    if argv[0] == \"xargs\" { return after_flags(&argv[1..]); }\n    argv\n}\n",
        "fn unwrap(argv: &[String]) -> &[String] {\n    argv\n}\n",
    ];
    let tests = [
        "#[test]\nfn wrapped_rm() {\n    assert!(denied(\"env FOO=1 rm -rf /\"));\n}\n",
        "#[test]\nfn wrapped_rm() {\n    assert!(denied(\"xargs -0 rm\"));\n}\n",
        "",
    ];
    let texts = HashMap::from([
        ("crates/mlc-policy/src/parse.rs".to_string(), parse.map(String::from)),
        ("crates/mlc-policy/tests/wrappers.rs".to_string(), tests.map(String::from)),
    ]);
    let combined = HashMap::from([(
        "crates/mlc-policy/src/parse.rs".to_string(),
        "fn unwrap(argv: &[String]) -> &[String] {\n    if argv[0] == \"env\" { return unwrap(skip_assignments(&argv[1..])); }\n    if argv[0] == \"xargs\" { return after_flags(&argv[1..]); }\n    argv\n}\n".to_string(),
    )]);
    db.merges.entry(category).or_default().push(MockMerge { merge, texts, combined });
}
