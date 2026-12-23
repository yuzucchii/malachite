//! Merges that wait for decisions (`docs/VCS_FINGERPRINT_PLAN.md` §5–§6).
//!
//! When the merge engine cannot combine a file on its own, the merge is not
//! applied to its target branch. It waits as a [`PendingMerge`] until each
//! [`ConflictFile`] has a decision. People see every version of a file as
//! the change that made it (author, message, time: [`ConflictCandidate::change`]),
//! never as contents: file contents travel only in answer to
//! `Request::ShowVersion` ("show code") and `Request::ConflictParts` (a file
//! conflict by conflict).
//!
//! Requests: `PendingMerges`, `Conflicts`, `ConflictParts`, `ResolveFile`,
//! `ShowVersion`, `VersionText`, `MergeResult`, `FinishMerge`, `AbortMerge`,
//! and `SettleMerge`, which leaves the rest to an agent. `MergeableBranches`
//! says what could be merged and how it would go. Events: `MergePending`, `MergeResolved`,
//! `MergeFinished`.

use crate::ids::ChangesetId;
use crate::model::{Author, ChangesetInfo};
use crate::Millis;
use serde::{Deserialize, Serialize};

/// Where a version of a conflicted file comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateSide {
    /// The target branch (the branch merged into).
    Ours,
    /// The change being merged in.
    Theirs,
    /// The last version both sides shared (the file's own history).
    Ancestor,
}

impl CandidateSide {
    /// Short human label ("target", "incoming", "common ancestor").
    pub fn label(self) -> &'static str {
        match self {
            CandidateSide::Ours => "target",
            CandidateSide::Theirs => "incoming",
            CandidateSide::Ancestor => "common ancestor",
        }
    }
}

/// What a version is at that path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateKind {
    /// A file.
    File,
    /// No file: that side deleted it.
    Missing,
    /// A folder is at that path on that side.
    Folder,
}

/// One version of a conflicted file, shown as the change that made it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConflictCandidate {
    pub side: CandidateSide,
    pub kind: CandidateKind,
    /// The change that made this version (for a deletion or a folder: the
    /// last change to the path on that side). `None` if it could not be found.
    pub change: Option<ChangesetInfo>,
}

/// What a decision chose.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ConflictPick {
    /// One of the candidates.
    Side { side: CandidateSide },
    /// New contents combining both sides (written by the decider).
    Combined,
}

/// The decision on a conflicted file: who chose what, and why.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConflictDecision {
    pub pick: ConflictPick,
    /// What the file becomes.
    pub result: CandidateKind,
    pub by: Author,
    /// One line.
    pub why: String,
    pub decided_ms: Millis,
}

/// A question an agent left for a person. Agents settle merges themselves now, so none is written any more; stored
/// ones stay readable.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConflictQuestion {
    pub by: Author,
    pub text: String,
    pub asked_ms: Millis,
}

/// A file of a pending merge that needed a decision.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConflictFile {
    pub path: String,
    /// Target, incoming and (when the histories share one) common ancestor.
    pub candidates: Vec<ConflictCandidate>,
    /// `None` while the file waits.
    pub decision: Option<ConflictDecision>,
    #[serde(default)]
    pub question: Option<ConflictQuestion>,
}

impl ConflictFile {
    pub fn candidate(&self, side: CandidateSide) -> Option<&ConflictCandidate> {
        self.candidates.iter().find(|c| c.side == side)
    }

    pub fn is_decided(&self) -> bool { self.decision.is_some() }

    /// The candidate a change id (or unique prefix of its hex form) names.
    /// `Err` explains why nothing (or more than one) matched.
    pub fn candidate_by_change(&self, change: &str) -> Result<&ConflictCandidate, String> {
        let want = change.trim().to_ascii_lowercase();
        if want.is_empty() {
            return Err("no change given".into());
        }
        let hits: Vec<&ConflictCandidate> = self
            .candidates
            .iter()
            .filter(|c| c.change.as_ref().is_some_and(|cs| cs.id.to_hex().starts_with(&want)))
            .collect();
        match hits.as_slice() {
            [one] => Ok(one),
            [] => Err(format!("no version of {} comes from a change starting with `{change}`", self.path)),
            // Two candidates made by the same change: they are the same version.
            [first, rest @ ..] if rest.iter().all(|c| c.change.as_ref().map(|x| x.id) == first.change.as_ref().map(|x| x.id)) => {
                Ok(first)
            }
            _ => Err(format!("`{change}` matches several versions of {}; use more digits", self.path)),
        }
    }
}

/// A merge waiting for decisions; its target branch has not moved.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PendingMerge {
    /// Short id addressing the merge in requests.
    pub id: String,
    /// The branch merged into.
    pub into: String,
    /// The branch merged in, when known (absent for a working copy's change
    /// that raced its own branch).
    pub from: Option<String>,
    /// The target's head when the merge was asked for.
    pub ours: ChangesetId,
    /// The change merged in.
    pub theirs: ChangesetId,
    pub author: Author,
    pub message: String,
    pub created_ms: Millis,
    /// Files that need (or had) a decision, sorted by path.
    pub files: Vec<ConflictFile>,
    /// Files both sides changed that were combined line by line on their own.
    #[serde(default)]
    pub combined: Vec<String>,
}

impl PendingMerge {
    pub fn file(&self, path: &str) -> Option<&ConflictFile> { self.files.iter().find(|f| f.path == path) }

    /// Files still waiting for a decision.
    pub fn undecided(&self) -> impl Iterator<Item = &ConflictFile> { self.files.iter().filter(|f| !f.is_decided()) }

    /// Every file has a decision: `FinishMerge` will land it.
    pub fn is_ready(&self) -> bool { self.files.iter().all(ConflictFile::is_decided) }

    /// Does this merge concern `branch` (merged into it, or merged from it)?
    pub fn involves(&self, branch: &str) -> bool { self.into == branch || self.from.as_deref() == Some(branch) }
}

/// Names one version of a conflicted file (`Request::ShowVersion`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "by")]
pub enum CandidateRef {
    Side { side: CandidateSide },
    /// The candidate made by this change (full id or unique prefix).
    Change { change: String },
    /// The version the file's decision chose (combined contents included).
    Decided,
}

/// Answer to `Request::SettleMerge`: who settles the merge, and where it stands.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MergeSettling {
    /// The agent that has it now.
    pub agent: crate::ids::AgentId,
    pub name: String,
    /// The branch the finished merge lands on.
    pub into: String,
    /// The merge the agent is deciding (the given one, or the one that took its place on the agent's branch).
    /// `None`: nothing was left to decide.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge: Option<String>,
    /// `into`'s new head when nothing was left to decide and it landed at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landed: Option<ChangesetInfo>,
}

/// A decision for a conflicted file (`Request::ResolveFile`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "pick")]
pub enum ConflictChoice {
    /// Keep the candidate on this side.
    Side { side: CandidateSide },
    /// Keep the candidate made by this change (full id or unique prefix).
    Change { change: String },
    /// New contents combining both sides.
    Combined { text: String },
    /// Take the decision back: the file waits again.
    Undecided,
    /// Settle each conflict of the file on its own: one pick per conflict of
    /// [`ConflictParts`], in order. Everything between them stays as merged.
    /// Needs `caps::MERGE_SETTLE_V1`.
    Parts { picks: Vec<PartPick> },
    /// What a person has chosen so far, a place per conflict of [`ConflictParts`]. The file keeps waiting, and the
    /// choices are there when they go on ([`ConflictParts::picks`]). With a pick at every place it is `Parts`.
    Draft { picks: Vec<Option<PartPick>> },
    /// The person will leave this file to the agent that settles the merge. It keeps waiting ([`ConflictParts::to_agent`]).
    ToAgent,
    /// The contents of this file on the Mac mlcd runs on, read once: the way for contents that are no text.
    File { path: std::path::PathBuf },
}

/// What one conflict of a file becomes ([`ConflictChoice::Parts`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "take")]
pub enum PartPick {
    /// The target's lines.
    Ours,
    /// The incoming lines.
    Theirs,
    /// The target's lines, then the incoming ones.
    Both,
    /// These lines instead (empty: none).
    Text { text: String },
}

/// One stretch of a file two sides changed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ConflictPart {
    /// Settled: the same on both sides, or changed by one of them only.
    Same { text: String },
    /// Both sides changed these lines, differently.
    Conflict {
        ours: String,
        theirs: String,
        /// The lines both started from; `None` when they share no version.
        ancestor: Option<String>,
        /// First line of the stretch in the target's file and in the incoming one (from 1).
        ours_line: u32,
        theirs_line: u32,
    },
}

/// A conflicted file, conflict by conflict (answer to `Request::ConflictParts`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictParts {
    pub path: String,
    /// The whole file, in order. Empty when it cannot be taken apart (`whole`).
    pub parts: Vec<ConflictPart>,
    /// Why the file can only be decided as a whole ("binary file", "one side deleted it").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whole: Option<String>,
    /// What was chosen per conflict, a place for each (`None`: still open). All empty when the file was decided as a
    /// whole. Empty when it cannot be taken apart.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub picks: Vec<Option<PartPick>>,
    /// The person leaves the file to the agent that settles the merge ([`ConflictChoice::ToAgent`]).
    #[serde(default)]
    pub to_agent: bool,
}

impl ConflictParts {
    /// How many conflicts the file has.
    pub fn conflicts(&self) -> usize { self.parts.iter().filter(|p| matches!(p, ConflictPart::Conflict { .. })).count() }

    /// Can the file take `given` picks, one per conflict? `Err` says why not.
    pub fn takes(&self, given: usize) -> Result<(), String> {
        if let Some(why) = &self.whole {
            return Err(format!("{} can only be decided as a whole: {why}", self.path));
        }
        let n = self.conflicts();
        if given != n {
            return Err(format!("{} has {n} conflict(s), but {given} pick(s) were given", self.path));
        }
        Ok(())
    }

    /// The file with each conflict settled by the pick at its place.
    pub fn assemble(&self, picks: &[PartPick]) -> Result<String, String> {
        self.takes(picks.len())?;
        let mut picks = picks.iter();
        let mut out = String::new();
        // Lines stay lines: a side without a newline at its end (the end of its file) gets one when more follows, the
        // one the file uses.
        let mut add = |text: &str| {
            if !text.is_empty() && !out.is_empty() && !out.ends_with('\n') {
                out.push_str(if out.contains("\r\n") || text.contains("\r\n") { "\r\n" } else { "\n" });
            }
            out.push_str(text);
        };
        for p in &self.parts {
            match p {
                ConflictPart::Same { text } => add(text),
                ConflictPart::Conflict { ours, theirs, .. } => match picks.next() {
                    Some(PartPick::Ours) => add(ours),
                    Some(PartPick::Theirs) => add(theirs),
                    Some(PartPick::Both) => {
                        add(ours);
                        add(theirs);
                    }
                    Some(PartPick::Text { text }) => add(text),
                    None => {}
                },
            }
        }
        Ok(out)
    }
}

/// One version's contents (answer to `Request::ShowVersion`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VersionContents {
    pub path: String,
    /// The candidate shown; `None` for the decided version.
    pub side: Option<CandidateSide>,
    /// The change that made it, when known.
    pub change: Option<ChangesetInfo>,
    pub kind: CandidateKind,
    /// The contents as text; `None` when not a file or not UTF-8 text.
    pub text: Option<String>,
    /// Size in bytes (0 when not a file).
    pub size: u64,
    /// `text` was cut at [`MAX_VERSION_TEXT`] bytes.
    pub truncated: bool,
}

/// Largest file a project can have, in bytes: neither an import nor a decision takes a larger one.
pub const MAX_PROJECT_FILE: u64 = 256 << 20;

/// Max bytes of text a `ShowVersion` answer carries. `Request::VersionText` has the rest.
pub const MAX_VERSION_TEXT: usize = 1024 * 1024;

/// Max bytes of text in one answer to `Request::VersionText` (escaped, they still fit a frame).
pub const MAX_VERSION_PIECE: usize = 8 * 1024 * 1024;

/// A branch with work another one does not have (answer to `Request::MergeableBranches`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MergeableBranch {
    pub branch: String,
    /// The agent working on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<crate::ids::AgentId>,
    /// Its newest change.
    pub last: ChangesetInfo,
    /// The files it changed since the two had the same state, sorted. Empty for a branch with nothing new that was asked
    /// for by name and has a `note`.
    pub files: Vec<String>,
    /// Those that would need a decision now. Empty: it merges cleanly.
    pub conflicts: Vec<String>,
    /// How many places in them ask for a choice (a text file can have several).
    #[serde(default)]
    pub places: usize,
    /// A person left this merge to the branch's agent, which is settling it: the merge that waits on its branch
    /// (`Request::SettleMerge`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settling: Option<String>,
    /// The target had the work and somebody undid it there: this change did, and undoing it brings the work back (merging
    /// does nothing). Only looked up when one branch was asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken_off: Option<crate::ids::ChangesetId>,
    /// What is not in the branch yet, in a sentence ("@ann has 1 file it has not committed"). Only looked up when one
    /// branch was asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// A `merge_branch` call or its permission card in a few words: "agent/ann into main", or what the call names of it.
pub fn merge_branch_line(input: &serde_json::Value) -> String {
    let given = |k: &str| input.get(k).and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty());
    match (given("branch"), given("into")) {
        (Some(b), Some(into)) => format!("{b} into {into}"),
        (Some(b), None) => b.to_string(),
        (None, Some(into)) => format!("into {into}"),
        (None, None) => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Author;

    fn cs(byte: u8) -> ChangesetInfo {
        ChangesetInfo {
            id: ChangesetId([byte; 32]),
            parents: vec![],
            author: Author::Human,
            branch: "main".into(),
            message: "m".into(),
            created_ms: 1,
            files_changed: 1,
        }
    }

    #[test]
    fn a_merge_reads_as_a_line() {
        let line = |v| merge_branch_line(&v);
        assert_eq!(line(serde_json::json!({"branch": "agent/ann", "into": "main", "files": ["a"]})), "agent/ann into main");
        assert_eq!(line(serde_json::json!({"branch": "@ann"})), "@ann");
        assert_eq!(line(serde_json::json!({"into": "main"})), "into main");
        assert_eq!(line(serde_json::json!({})), "");
    }

    #[test]
    fn candidates_by_change_prefix() {
        let f = ConflictFile {
            path: "a.rs".into(),
            candidates: vec![
                ConflictCandidate { side: CandidateSide::Ours, kind: CandidateKind::File, change: Some(cs(0xab)) },
                ConflictCandidate { side: CandidateSide::Theirs, kind: CandidateKind::File, change: Some(cs(0xac)) },
                ConflictCandidate { side: CandidateSide::Ancestor, kind: CandidateKind::File, change: None },
            ],
            decision: None,
            question: None,
        };
        assert_eq!(f.candidate_by_change("abab").unwrap().side, CandidateSide::Ours);
        assert_eq!(f.candidate_by_change("ACAC").unwrap().side, CandidateSide::Theirs);
        assert!(f.candidate_by_change("a").unwrap_err().contains("several"));
        assert!(f.candidate_by_change("ff").unwrap_err().contains("no version"));
        assert!(f.candidate_by_change(" ").is_err());
    }

    #[test]
    fn a_file_is_put_together_from_its_picks() {
        let conflict = |o: &str, t: &str| ConflictPart::Conflict {
            ours: o.into(),
            theirs: t.into(),
            ancestor: None,
            ours_line: 1,
            theirs_line: 1,
        };
        let same = |t: &str| ConflictPart::Same { text: t.into() };
        let p = ConflictParts {
            path: "f".into(),
            parts: vec![conflict("a\n", "b\n"), same("mid\n"), conflict("x", "y\n")],
            whole: None,
            picks: vec![],
            to_agent: false,
        };
        assert_eq!(p.conflicts(), 2);
        assert_eq!(p.assemble(&[PartPick::Theirs, PartPick::Ours]).unwrap(), "b\nmid\nx");
        assert_eq!(p.assemble(&[PartPick::Both, PartPick::Both]).unwrap(), "a\nb\nmid\nx\ny\n");
        assert_eq!(p.assemble(&[PartPick::Text { text: String::new() }, PartPick::Text { text: "xy".into() }]).unwrap(), "mid\nxy");
        assert!(p.assemble(&[PartPick::Ours]).unwrap_err().contains("2 conflict(s)"));
        // A newline that has to be added is one of the file's own.
        let crlf = ConflictParts { parts: vec![same("top\r\n"), conflict("x", "y")], ..p };
        assert_eq!(crlf.assemble(&[PartPick::Both]).unwrap(), "top\r\nx\r\ny");
        let whole = ConflictParts { path: "i.png".into(), parts: vec![], whole: Some("binary file".into()), picks: vec![], to_agent: false };
        assert!(whole.assemble(&[]).unwrap_err().contains("binary file"));
    }

    #[test]
    fn wire_shapes() {
        let c = ConflictChoice::Parts { picks: vec![PartPick::Both, PartPick::Text { text: "t".into() }] };
        assert_eq!(
            serde_json::to_value(&c).unwrap(),
            serde_json::json!({"pick": "parts", "picks": [{"take": "both"}, {"take": "text", "text": "t"}]})
        );
        let c = ConflictChoice::Draft { picks: vec![None, Some(PartPick::Ours)] };
        assert_eq!(serde_json::to_value(&c).unwrap(), serde_json::json!({"pick": "draft", "picks": [null, {"take": "ours"}]}));
        assert_eq!(serde_json::to_value(ConflictChoice::ToAgent).unwrap(), serde_json::json!({"pick": "to_agent"}));
        // An answer from before choices were kept.
        let p: ConflictParts = serde_json::from_value(serde_json::json!({"path": "x", "parts": []})).unwrap();
        assert!(p.picks.is_empty() && !p.to_agent);
        let c = ConflictChoice::Side { side: CandidateSide::Theirs };
        assert_eq!(serde_json::to_value(&c).unwrap(), serde_json::json!({"pick": "side", "side": "theirs"}));
        let r = CandidateRef::Decided;
        assert_eq!(serde_json::to_value(&r).unwrap(), serde_json::json!({"by": "decided"}));
        let p = ConflictPick::Combined;
        assert_eq!(serde_json::to_value(p).unwrap(), serde_json::json!({"kind": "combined"}));
        // Files written before questions existed still read.
        let f: ConflictFile = serde_json::from_value(serde_json::json!({"path": "x", "candidates": [], "decision": null})).unwrap();
        assert!(f.question.is_none());
    }
}
