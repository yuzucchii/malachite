//! # mlc-skills
//!
//! The library behind the per-agent skill shelves (docs/specs/skills.md, package L1). It depends only on
//! `mlc-protocol`; the daemon wires it to the shell analysis of `mlc-policy` through [`ShellAnalyzer`].
//!
//! It owns, and nothing else does:
//! * parsing `SKILL.md` (a strict frontmatter subset + body) and validating it ([`parse_skill_md`], spec section 2),
//! * deriving the commands of a skill ([`derive_commands`], spec section 9.1),
//! * the shelf's on-disk layout, safe removal and placement ([`shelf`]) and the tree copy with limits ([`copy_tree`]),
//! * the content hash and its check ([`hash_tree`], [`verify_pin`], spec section 3.3),
//! * the static scanner and its rule ids ([`scan_tree`], spec section 5). It never executes, imports or follows
//!   anything,
//! * the hardened clone plan and skill discovery ([`plan_clone`], [`find_skills`], spec section 6),
//! * the loaded-skills prompt block ([`loaded_skills_prompt`]) and the quoting of `skill_run` command lines ([`quote`]).
//!
//! The wire and storage types (`SkillEntry`, `SkillScan`, `SkillRecord`, the hold texts, the source and git URL
//! rules) live in `mlc_protocol::skills`; use them, do not duplicate them.
//!
//! The usual flow of an install, for the daemon: [`find_skills`] on the cloned or copied source, then
//! [`prepare_skill`] for each skill into a staging directory, then [`shelf::install_dir`] to place it.

pub mod commands;
pub mod copy;
pub mod error;
pub mod git;
pub mod meta;
pub mod pin;
pub mod prepare;
pub mod prompt;
pub mod quote;
pub mod rules;
pub mod scan;
pub mod shelf;
pub mod text;
pub mod walk;
pub mod yaml;

pub use commands::{derive_commands, resolve_regular_file, Derived};
pub use copy::{copy_tree, seal, CopyReport, Limits};
pub use error::SkillError;
pub use git::{clone_error, find_skills, plan_clone, FoundSkill, ClonePlan, GitStep};
pub use meta::{parse_skill_md, requested_grants, DeclaredCommand, DeclaredKind, ParsedSkill, Requested, SkillMeta};
pub use pin::{hash_tree, short_pin, verify_pin, PinCheck, TreeSummary};
pub use prepare::{detail_body, inspect_tree, prepare_skill, read_parsed, PrepareOptions, Prepared};
pub use prompt::{combined_pin, loaded_skills_prompt, PromptSkill};
pub use quote::{command_line_from_text, interpreter_for, script_command_line, shell_quote};
pub use scan::{scan_tree, ScanOptions, Scanned};

use mlc_protocol::SkillFinding;

/// Reads a shell script and says what in it is risky, using the command policy's parser and lists. Implemented by the
/// daemon over `mlc_policy` (this crate may not depend on it). Findings use the `shell.*` rule ids of the spec's table;
/// `file` and `line` are filled in by the scanner from where the text came from (`line`, when given, is relative to
/// `script`, 1-based). The scanner's own built-in shell rules always run as well; this adds to them.
pub trait ShellAnalyzer: Send + Sync {
    /// `script` is the text of one shell file (or a fenced shell block of a markdown file).
    fn analyze(&self, script: &str) -> Vec<SkillFinding>;
}
