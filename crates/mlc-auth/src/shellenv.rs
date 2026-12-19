//! Keys that live in the user's shell files (docs/specs/providers.md §6.4). **Owner: package A2 (`shell-env`).**
//!
//! `mlcd` is started by a LaunchAgent, which does not see what `~/.zshrc` exports. This module reads the files
//! themselves: only literal assignments (`export NAME="value"`, `NAME=value`, `export NAME='value'`), only for the
//! variable names it is asked about (the catalog's `key_env` names), never executing anything (no command
//! substitution, no `source`, no expansion). Values are secrets: they are returned to the caller and never logged,
//! printed or put in an error message.

use std::path::{Path, PathBuf};

/// A literal assignment found in a shell file.
#[derive(Clone, PartialEq, Eq)]
pub struct Found {
    pub var: String,
    /// The file it was found in, as `~/.zshrc`.
    pub file: String,
    pub line: usize,
    value: String,
}

impl Found {
    /// The secret. Handle with care.
    pub fn value(&self) -> &str { &self.value }
}

impl std::fmt::Debug for Found {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Found").field("var", &self.var).field("file", &self.file).field("line", &self.line).field("value", &"<redacted>").finish()
    }
}

/// The files searched, in the order a shell reads them, later ones winning.
pub fn rc_files(home: &Path) -> Vec<PathBuf> {
    [".zshenv", ".zprofile", ".zshrc", ".bash_profile", ".bashrc", ".profile"].iter().map(|f| home.join(f)).collect()
}

/// The literal assignments of `wanted` variables in `text`. Pure, so it can be tested without files.
pub fn parse_exports(_text: &str, _wanted: &[String]) -> Vec<(String, String, usize)> { Vec::new() }

/// Scan the user's shell files for `wanted` variables. A variable set in several files yields the last
/// assignment of the last file. Files that are missing, unreadable, symlinks to elsewhere or over 1 MiB are skipped.
pub fn scan(_home: &Path, _wanted: &[String]) -> Vec<Found> { Vec::new() }
