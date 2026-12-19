//! Errors of the skills library. Findings (things a scan reports about a skill that parses) are not errors: these
//! are the cases where the directory is not a skill at all, or the disk failed.

use std::fmt;

#[derive(Debug)]
pub enum SkillError {
    /// `SKILL.md` frontmatter does not follow the supported YAML subset or breaks a rule of the format. `line` is the
    /// 1-based line of the file.
    Frontmatter { line: usize, msg: String },
    /// Any other refusal with a plain sentence (a bad name, a missing file, a limit).
    Invalid(String),
    Io(std::io::Error),
}

impl SkillError {
    pub(crate) fn fm(line: usize, msg: impl Into<String>) -> SkillError { SkillError::Frontmatter { line, msg: msg.into() } }
    pub(crate) fn invalid(msg: impl Into<String>) -> SkillError { SkillError::Invalid(msg.into()) }
}

impl fmt::Display for SkillError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SkillError::Frontmatter { line, msg } => write!(f, "SKILL.md line {line}: {msg}"),
            SkillError::Invalid(m) => f.write_str(m),
            SkillError::Io(e) => write!(f, "disk error: {e}"),
        }
    }
}

impl std::error::Error for SkillError {}

impl From<std::io::Error> for SkillError {
    fn from(e: std::io::Error) -> Self { SkillError::Io(e) }
}
