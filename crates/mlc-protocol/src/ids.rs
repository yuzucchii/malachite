//! Strongly typed identifiers. All entity ids are ULIDs (sortable by creation
//! time) serialized as 26-char Crockford base32 strings.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

macro_rules! ulid_id {
    ($(#[$doc:meta])* $name:ident, $prefix:literal) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub ulid::Ulid);

        impl $name {
            /// Short human prefix used in `Debug` output and CLI listings.
            pub const PREFIX: &'static str = $prefix;
            pub fn new() -> Self { Self(ulid::Ulid::new()) }
            pub fn nil() -> Self { Self(ulid::Ulid::nil()) }
            pub fn timestamp_ms(&self) -> u64 { self.0.timestamp_ms() }
        }
        impl Default for $name { fn default() -> Self { Self::new() } }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{}", self.0) }
        }
        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{}_{}", $prefix, self.0) }
        }
        impl FromStr for $name {
            type Err = ulid::DecodeError;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                let s = s.strip_prefix(concat!($prefix, "_")).unwrap_or(s);
                ulid::Ulid::from_string(s).map(Self)
            }
        }
    };
}

ulid_id!(/// A category is a project: a root directory + its channels.
    CategoryId, "cat");
ulid_id!(/// A text channel or a forum inside a category.
    ChannelId, "ch");
ulid_id!(/// A post (sub-thread) inside a forum channel.
    ThreadId, "th");
ulid_id!(/// A single chat message.
    MessageId, "msg");
ulid_id!(/// A running (or stopped) agent instance.
    AgentId, "ag");
ulid_id!(/// A pending permission request raised by an agent.
    PermissionId, "perm");
// ── skills, plans and forms (docs/specs/skills.md; additive) ──
ulid_id!(/// A card waiting for the owner: a plan, a form or a skill grant (`crate::decision`).
    DecisionId, "dec");
// ── memory (additive) ──
ulid_id!(/// A memory record (docs/specs/memory-retrieval.md).
    MemoryId, "mem");

/// Content hash of a VCS changeset (BLAKE3, 32 bytes), hex in JSON.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChangesetId(pub [u8; 32]);

impl ChangesetId {
    pub const NULL: ChangesetId = ChangesetId([0; 32]);
    pub fn to_hex(&self) -> String {
        let mut s = String::with_capacity(64);
        for b in self.0 {
            use std::fmt::Write;
            let _ = write!(s, "{b:02x}");
        }
        s
    }
    pub fn short(&self) -> String { self.to_hex()[..12].to_string() }
    pub fn from_hex(s: &str) -> Option<Self> {
        if s.len() != 64 { return None; }
        let mut out = [0u8; 32];
        for (i, chunk) in s.as_bytes().chunks(2).enumerate() {
            let hi = (chunk[0] as char).to_digit(16)?;
            let lo = (chunk[1] as char).to_digit(16)?;
            out[i] = (hi * 16 + lo) as u8;
        }
        Some(Self(out))
    }
}
impl fmt::Display for ChangesetId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(&self.to_hex()) }
}
impl fmt::Debug for ChangesetId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "cs_{}", self.short()) }
}
impl Serialize for ChangesetId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> { s.serialize_str(&self.to_hex()) }
}
impl<'de> Deserialize<'de> for ChangesetId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        ChangesetId::from_hex(&s).ok_or_else(|| serde::de::Error::custom("invalid changeset id"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn id_roundtrip() {
        let id = AgentId::new();
        let s = id.to_string();
        assert_eq!(s.parse::<AgentId>().unwrap(), id);
        assert_eq!(format!("ag_{s}").parse::<AgentId>().unwrap(), id);
        let cs = ChangesetId([7; 32]);
        assert_eq!(ChangesetId::from_hex(&cs.to_hex()), Some(cs));
        let j = serde_json::to_string(&cs).unwrap();
        assert_eq!(serde_json::from_str::<ChangesetId>(&j).unwrap(), cs);
    }
}
