//! # mlc-skills
//!
//! The library behind the per-agent skill shelves (docs/specs/skills.md, package L1). It depends only on
//! `mlc-protocol`; the daemon wires it to the shell analysis of `mlc-policy` through [`ShellAnalyzer`].
//!
//! It owns, and nothing else does:
//! * parsing `SKILL.md` (frontmatter subset + body) and validating it (spec section 2),
//! * deriving the commands of a skill (spec section 6),
//! * the shelf's on-disk layout, tree copy with limits and the content hash (spec section 3),
//! * the static scanner and its rule ids (spec section 5). It never executes, imports or follows anything.
//!
//! The wire and storage types (`SkillEntry`, `SkillScan`, `SkillRecord`, the hold texts, the source and git URL
//! rules) live in `mlc_protocol::skills`; use them, do not duplicate them.

use mlc_protocol::SkillFinding;

/// Reads a shell script and says what in it is risky, using the command policy's parser and lists. Implemented by the
/// daemon over `mlc_policy` (this crate may not depend on it). Findings use the `shell.*` rule ids of the spec's table;
/// `file` and `line` are filled in by the scanner from where the text came from.
pub trait ShellAnalyzer: Send + Sync {
    /// `script` is the text of one shell file (or a fenced shell block of a markdown file).
    fn analyze(&self, script: &str) -> Vec<SkillFinding>;
}
