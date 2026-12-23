//! Disk space of Malachite's data folder: how much of what, where the largest things are, and cleaning
//! (capability `storage.v1`; `mlc storage`, Settings > Storage).
//!
//! **Sizes** are blocks on disk, and always answer one question: how much becomes free when this is gone? A hard link
//! counts once. Blocks that files share (APFS clones) belong to the smallest place that holds all of the files: to the
//! agent when only its own files share them, to the project when several agents do. So the parts add up to the total.
//! A clone that was written to since shares the rest of its blocks, and those count the same way.
//! Blocks shared with a file outside the data folder are free only when that file goes too: they are not counted, and
//! named in [`StorageStatus::shared_outside`].

use crate::Millis;
use crate::ids::{AgentId, CategoryId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

/// What a file is. The order is the order of the page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageKind {
    Images,
    Video,
    Audio,
    Documents,
    Code,
    /// Build output, installed packages, environments.
    Builds,
    /// Every version of the projects' files.
    History,
    /// Rooms, messages, memory and the files attached to them.
    Chats,
    /// Caches, installed tools, releases of Malachite.
    Caches,
    Other,
}

impl StorageKind {
    pub const ALL: [StorageKind; 10] = [
        StorageKind::Images,
        StorageKind::Video,
        StorageKind::Audio,
        StorageKind::Documents,
        StorageKind::Code,
        StorageKind::Builds,
        StorageKind::History,
        StorageKind::Chats,
        StorageKind::Caches,
        StorageKind::Other,
    ];

    pub fn label(self) -> &'static str {
        match self {
            StorageKind::Images => "Images",
            StorageKind::Video => "Video",
            StorageKind::Audio => "Audio",
            StorageKind::Documents => "Documents",
            StorageKind::Code => "Code",
            StorageKind::Builds => "Builds and dependencies",
            StorageKind::History => "Version history",
            StorageKind::Chats => "Chats and memory",
            StorageKind::Caches => "Caches and tools",
            StorageKind::Other => "Other",
        }
    }
}

/// The disk the data folder is on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskSpace {
    /// As the Finder names it ("Macintosh HD").
    pub name: String,
    pub total: u64,
    pub free: u64,
}

impl DiskSpace {
    pub fn used(&self) -> u64 { self.total.saturating_sub(self.free) }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KindSize {
    pub kind: StorageKind,
    pub bytes: u64,
    pub files: u64,
    /// There is no number yet. While the first look runs ([`StorageStatus::counting`]) it grows ("Calculating…").
    #[serde(default)]
    pub counting: bool,
}

/// One project, or Malachite itself (`category: None`: chats, tools, caches of everybody).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageProject {
    pub category: Option<CategoryId>,
    pub name: String,
    pub bytes: u64,
    /// Largest first, without empty ones.
    pub kinds: Vec<KindSize>,
}

/// A look at the disk that runs now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageCounting {
    pub since_ms: Millis,
    /// Files looked at so far.
    pub files: u64,
}

/// Answer to `Request::Storage`, and what `Event::StorageChanged` carries.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StorageStatus {
    pub disk: Option<DiskSpace>,
    pub data_dir: PathBuf,
    /// The numbers below are from then. `None`: nothing was counted to the end yet.
    pub counted_ms: Option<Millis>,
    pub counting: Option<StorageCounting>,
    /// Why the last look failed.
    #[serde(default)]
    pub error: Option<String>,
    pub bytes: u64,
    pub files: u64,
    /// Used by files here and by a file outside the data folder: not in `bytes`, nothing here can free it alone.
    #[serde(default)]
    pub shared_outside: u64,
    /// Folders that could not be read: what is in them is missing in the numbers, or is from an earlier look.
    #[serde(default)]
    pub unread: u64,
    /// One of those.
    #[serde(default)]
    pub unread_path: Option<PathBuf>,
    /// Every kind, in the order of [`StorageKind::ALL`].
    pub kinds: Vec<KindSize>,
    /// Largest first.
    pub projects: Vec<StorageProject>,
    /// What could be done about it, most space first.
    #[serde(default)]
    pub advice: Vec<StorageAdvice>,
    pub auto: AutoClean,
    #[serde(default)]
    pub last_clean: Option<CleanReport>,
}

/// A recommendation: a title, one or two sentences, one button. The sentences name no size; `bytes` is it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageAdvice {
    pub action: AdviceAction,
    pub title: String,
    pub text: String,
    /// What it frees (for `Look`: how much is there; for `CleanByItself`: what it would free now).
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdviceAction {
    /// Show the list of what would go (`Request::PlanCleaning`), then clean.
    Clean { what: CleanWhat },
    /// Turn on [`settings::AUTO`].
    CleanByItself,
    /// Files that are saved nowhere else: only a person can decide. Show the folder.
    Look { path: PathBuf, agent: Option<AgentId> },
}

/// Who holds how much of a kind (answer to `Request::StorageDetail`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageShare {
    pub category: Option<CategoryId>,
    /// `None`: the project's own, or shared by its agents.
    pub agent: Option<AgentId>,
    /// The project ("Malachite itself" for what belongs to none).
    pub project: String,
    /// The agent, or in words what else it is ("Shared by its agents").
    pub name: String,
    pub bytes: u64,
    pub files: u64,
    /// The largest folders and files, largest first.
    pub items: Vec<StorageItem>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageItem {
    pub path: PathBuf,
    /// The path inside the agent's or project's folder.
    pub name: String,
    pub folder: bool,
    pub bytes: u64,
    pub files: u64,
}

// ───────────────────────────────── cleaning ─────────────────────────────────

/// What may be cleaned: only what can be made again or is saved in the version history.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanWhat {
    /// Builds and dependencies of agents that are not working.
    Builds,
    /// Caches of tools, and copies nobody uses.
    Caches,
    /// Releases and builds of Malachite that are neither running nor the way back.
    Releases,
    /// Files of stopped agents when every change is committed.
    WorkingCopies,
}

impl CleanWhat {
    pub const ALL: [CleanWhat; 4] = [CleanWhat::Builds, CleanWhat::Caches, CleanWhat::Releases, CleanWhat::WorkingCopies];
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanItem {
    /// Names it in `Request::CleanStorage`.
    pub id: u32,
    pub what: CleanWhat,
    pub category: Option<CategoryId>,
    pub agent: Option<AgentId>,
    /// Whose it is: "@painter in Demo", "Malachite itself".
    pub owner: String,
    pub path: PathBuf,
    /// The path inside the owner's folder.
    pub name: String,
    pub bytes: u64,
    pub files: u64,
    /// How it comes back, as a sentence.
    pub again: String,
    /// When its agent last worked.
    #[serde(default)]
    pub last_active_ms: Option<Millis>,
}

/// Something that stays, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptItem {
    pub owner: String,
    pub agent: Option<AgentId>,
    pub path: PathBuf,
    pub bytes: u64,
    pub reason: String,
}

/// What would go: shown before anything does.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanPlan {
    /// Good for one `Request::CleanStorage`, for an hour.
    pub id: String,
    pub made_ms: Millis,
    /// Freed when all of it goes. More than the sum of the items when they share blocks with each other.
    pub bytes: u64,
    /// Largest first.
    pub items: Vec<CleanItem>,
    pub kept: Vec<KeptItem>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanReport {
    pub finished_ms: Millis,
    pub bytes: u64,
    pub removed: u32,
    /// What was on the list and stayed after all (an agent started to work, a file changed).
    #[serde(default)]
    pub kept: Vec<KeptItem>,
    /// It was the setting, not a person.
    #[serde(default)]
    pub by_itself: bool,
}

/// Cleaning by itself: builds of agents that have not worked for `after_days` when less than `below_gb` GB are free.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoClean {
    pub on: bool,
    pub after_days: u32,
    pub below_gb: u32,
}

impl Default for AutoClean {
    fn default() -> Self { Self { on: false, after_days: 3, below_gb: 20 } }
}

impl AutoClean {
    pub fn sentence(&self) -> String {
        let days = if self.after_days == 1 { "a day".to_string() } else { format!("{} days", self.after_days) };
        format!("Clean builds of agents that have not worked for {days} when less than {} GB are free", self.below_gb)
    }

    /// The settings as stored; what is missing or unreadable is the default.
    pub fn read(get: impl Fn(&str) -> Option<Value>) -> Self {
        let d = Self::default();
        let number = |key: &str, default: u32| get(key).and_then(|v| v.as_u64()).and_then(|n| u32::try_from(n).ok()).unwrap_or(default);
        Self {
            on: get(settings::AUTO).and_then(|v| v.as_bool()).unwrap_or(d.on),
            after_days: number(settings::AFTER_DAYS, d.after_days),
            below_gb: number(settings::BELOW_GB, d.below_gb),
        }
    }
}

/// Settings (`Request::SetSetting`).
pub mod settings {
    /// `true`: clean by itself. Off by default.
    pub const AUTO: &str = "storage.clean.auto";
    /// Days an agent has not worked, 1 to 365.
    pub const AFTER_DAYS: &str = "storage.clean.after_days";
    /// Free space in GB below which it cleans, 1 to 10,000.
    pub const BELOW_GB: &str = "storage.clean.below_gb";
}

/// `null` brings the default back.
pub fn check_setting(key: &str, value: &Value) -> Result<(), String> {
    let whole = |max: u64| match value.as_u64() {
        Some(n) if (1..=max).contains(&n) => Ok(()),
        _ => Err(format!("{key} must be a whole number from 1 to {max}")),
    };
    match key {
        _ if value.is_null() => Ok(()),
        settings::AUTO if !value.is_boolean() => Err(format!("{key} must be true or false")),
        settings::AFTER_DAYS => whole(365),
        settings::BELOW_GB => whole(10_000),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_settings_are_checked_and_read() {
        assert!(check_setting(settings::AUTO, &json!(true)).is_ok() && check_setting(settings::AUTO, &json!("yes")).is_err());
        assert!(check_setting(settings::AFTER_DAYS, &json!(0)).is_err() && check_setting(settings::AFTER_DAYS, &json!(null)).is_ok());
        assert!(check_setting(settings::BELOW_GB, &json!(50)).is_ok() && check_setting(settings::BELOW_GB, &json!(-1)).is_err());
        assert_eq!(AutoClean::read(|_| None), AutoClean { on: false, after_days: 3, below_gb: 20 });
        let a = AutoClean::read(|k| (k != settings::BELOW_GB).then(|| if k == settings::AUTO { json!(true) } else { json!(1) }));
        assert_eq!(a.sentence(), "Clean builds of agents that have not worked for a day when less than 20 GB are free");
        assert!(a.on);
    }

    #[test]
    fn every_kind_has_its_place() {
        let mut sorted = StorageKind::ALL;
        sorted.sort();
        assert_eq!(sorted, StorageKind::ALL);
        assert!(StorageKind::ALL.iter().enumerate().all(|(i, k)| *k as usize == i));
    }
}
