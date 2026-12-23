//! What Malachite knows about programming languages and their tools (`mlc storage languages`, docs/specs/build-store.md
//! §1): which folders are builds and how they come back, which settings make a tool frugal, where its caches are.

use crate::ids::AgentId;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// What [`crate::Request::Languages`] asks. Every one is answered with [`crate::Response::Languages`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "what")]
pub enum LanguagesRequest {
    /// All of them. `measure`: also how large the caches are, which can take a minute.
    List { measure: bool },
    /// One, by its name or something it covers (`Kotlin`): its file is the answer's `text`.
    Show { name: String },
    /// Is this a preset? `folder`: and what of this project would it call what?
    Check { text: String, folder: Option<PathBuf>, agent: Option<AgentId> },
    /// Put it into the owner's folder; it holds from now on. For an `agent` only one that names folders.
    Add { text: String, agent: Option<AgentId> },
    /// Remove a file of the owner's folder. A shipped preset of that name holds again.
    Remove { name: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresetOrigin {
    Shipped,
    /// A file in the owner's folder.
    Own,
    /// Written from what commands did.
    Learned,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LanguagePreset {
    /// What rules per language go by.
    pub name: String,
    pub title: String,
    pub covers: Vec<String>,
    pub origin: PresetOrigin,
    /// How it was checked, in words.
    pub checked: String,
    pub note: Option<String>,
    pub folders: Vec<LanguageFolder>,
    pub caches: Vec<LanguageCache>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LanguageFolder {
    /// A name or a path; in the answer to a check: the folder that was found.
    pub path: String,
    /// `build`, `dependencies`, `cache` or `result`.
    pub is: String,
    /// How it comes back. Without it, it is never deleted.
    pub again: Option<String>,
}

/// A cache outside of projects. The user's own is shown and never touched.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LanguageCache {
    pub name: String,
    /// The user's folders that are there.
    pub places: Vec<PathBuf>,
    /// Their bytes, when they were measured.
    pub bytes: Option<u64>,
    /// The bytes of the one that agents share instead.
    pub agents_bytes: Option<u64>,
    /// The tool's own command that clears it.
    pub clean: Option<String>,
}

/// Answer to [`LanguagesRequest`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Languages {
    pub languages: Vec<LanguagePreset>,
    /// The owner's folder.
    pub folder: PathBuf,
    /// Files in it that cannot be used, and why.
    pub problems: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// What a checked preset found.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub found: Vec<LanguageFolder>,
}
