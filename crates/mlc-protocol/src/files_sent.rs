//! Files one agent sends another (`send_files`, docs/specs/agentic-ui.md; capability `files.send.v1`): copied into the
//! receiver's inbox, told to the receiver, and shown as one quiet line in both chats.

use crate::attachment::{Attachment, human_size};
use crate::ids::AgentId;
use crate::mention::handle;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Paths one call may name (each a file or a folder).
pub const MAX_PATHS: usize = 64;
/// Files one call may send, the ones in folders counted.
pub const MAX_FILES: usize = 10_000;
/// Characters of the line that goes with them.
pub const MAX_TEXT: usize = 2_000;
/// File names a [`SentFiles`] keeps.
pub const MAX_NAMES: usize = 20;

/// The arguments of `send_files`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendFilesInput {
    /// The receiver, as `@name`.
    pub to: String,
    /// Files and folders of the sender's workspace (or of its own inbox).
    pub paths: Vec<String>,
    /// What they are for.
    pub text: String,
}

/// What was sent, by whom, to whom, and where it is.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SentFiles {
    pub from: AgentId,
    pub from_name: String,
    pub to: AgentId,
    pub to_name: String,
    /// The folder of the receiver's inbox that holds them.
    pub dir: PathBuf,
    pub files: u32,
    pub bytes: u64,
    /// Their paths in `dir`, at most [`MAX_NAMES`].
    pub names: Vec<String>,
    /// The files themselves, for a receiver that cannot open paths (a model that only makes images). Only in the message
    /// the receiver got.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
}

impl SentFiles {
    fn count(&self) -> String { if self.files == 1 { "1 file".into() } else { format!("{} files", self.files) } }

    /// The line both chats show: "rigger sent 12 files to painter".
    pub fn line(&self) -> String { format!("{} sent {} to {}", self.from_name, self.count(), self.to_name) }

    /// What opens them: the file itself when there is one, else the folder.
    pub fn target(&self) -> PathBuf {
        match self.names.as_slice() {
            [one] if self.files == 1 => self.dir.join(one),
            _ => self.dir.clone(),
        }
    }

    /// What the receiver's model is told.
    pub fn note(&self) -> String {
        let head = format!("[@{} sent you {} ({})", handle(&self.from_name), self.count(), human_size(self.bytes));
        if !self.attachments.is_empty() {
            return format!("{head}, attached: {}]", self.names.join(", "));
        }
        let more = (self.files as usize).saturating_sub(self.names.len());
        let more = if more > 0 { format!("\n- and {more} more") } else { String::new() };
        format!(
            "{head}. They are yours, in {}\n- {}{more}\nCopy into your workspace what you want to change or commit.]",
            self.dir.display(),
            self.names.join("\n- ")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_the_note_and_what_opens() {
        let mut s = SentFiles {
            from: AgentId::new(),
            from_name: "Rigger".into(),
            to: AgentId::new(),
            to_name: "painter".into(),
            dir: "/data/inbox/from-rigger".into(),
            files: 12,
            bytes: 2048,
            names: vec!["rig/a.png".into(), "rig/b.png".into()],
            attachments: vec![],
        };
        assert_eq!(s.line(), "Rigger sent 12 files to painter");
        assert_eq!(s.target(), PathBuf::from("/data/inbox/from-rigger"));
        let note = s.note();
        assert!(note.contains("@rigger sent you 12 files (2.0 KB)") && note.contains("/data/inbox/from-rigger\n- rig/a.png\n- rig/b.png\n- and 10 more"), "{note}");
        (s.files, s.names) = (1, vec!["a.png".into()]);
        assert_eq!((s.line(), s.target()), ("Rigger sent 1 file to painter".into(), PathBuf::from("/data/inbox/from-rigger/a.png")));
        assert_eq!(serde_json::from_value::<SentFiles>(serde_json::to_value(&s).unwrap()).unwrap(), s);
    }
}
