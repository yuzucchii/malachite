//! Room and agent management beyond create / rename / delete of projects and
//! channels: forum posts, single messages, clearing a conversation, editing or
//! removing an agent and forking a conversation (`RenameThread`,
//! `DeleteThread`, `DeleteMessage`, `ClearRoom`, `UpdateAgent`, `RemoveAgent`,
//! `ForkRoom`).

use crate::ids::AgentId;
use crate::model::{ProviderId, Room};
use serde::{Deserialize, Serialize};

/// Fields of an agent to change (`None` = keep). See [`crate::Request::UpdateAgent`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// `Some(None)` clears the effort (the provider's default); `None` keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "double_option")]
    pub reasoning_effort: Option<Option<String>>,
    /// Replaces the agent's whole tuning (guardrails, speed, compaction, key, routing, spawning).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tuning: Option<crate::tuning::AgentTuning>,
}

impl AgentPatch {
    /// Nothing to change.
    pub fn is_empty(&self) -> bool {
        self.name.is_none() && self.provider.is_none() && self.model.is_none() && self.reasoning_effort.is_none() && self.tuning.is_none()
    }
}

/// What [`crate::Request::ForkRoom`] created.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkResult {
    /// The room holding the copy.
    pub room: Room,
    /// Each copied agent: (original, copy).
    #[serde(default)]
    pub agents: Vec<(AgentId, AgentId)>,
    /// Messages copied.
    pub copied: u32,
}

/// `Option<Option<T>>` that keeps `Some(None)` (JSON `null`) apart from a missing field.
pub(crate) mod double_option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer, T: Serialize>(v: &Option<Option<T>>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            Some(inner) => inner.serialize(s),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<Option<T>>, D::Error> {
        Option::<T>::deserialize(d).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_keeps_clear_apart_from_keep() {
        let keep = AgentPatch { model: Some("m".into()), ..Default::default() };
        let v = serde_json::to_value(&keep).unwrap();
        assert!(v.get("reasoning_effort").is_none());
        assert_eq!(serde_json::from_value::<AgentPatch>(v).unwrap(), keep);

        let clear = AgentPatch { reasoning_effort: Some(None), ..Default::default() };
        let v = serde_json::to_value(&clear).unwrap();
        assert!(v.get("reasoning_effort").is_some_and(|e| e.is_null()));
        assert_eq!(serde_json::from_value::<AgentPatch>(v).unwrap(), clear);

        let set = AgentPatch { reasoning_effort: Some(Some("high".into())), ..Default::default() };
        let v = serde_json::to_value(&set).unwrap();
        assert_eq!(serde_json::from_value::<AgentPatch>(v).unwrap(), set);
        assert!(AgentPatch::default().is_empty());
        assert!(!set.is_empty());
    }
}
