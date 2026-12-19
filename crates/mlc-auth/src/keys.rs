//! Several named API keys per provider (docs/specs/providers.md §6). **Owner: package A1 (`key-store`).**
//!
//! Layout under `paths::auth_dir()`: the legacy `<provider>.json` is slot `default`; further slots live in
//! `keys/<provider>/<slot>.json` (mode 0600, directory 0700) next to `keys/<provider>/index.json` (labels, the
//! active slot, creation times). Resolution of the key for a request: the slot pinned by the agent, else the
//! active slot, else the first stored slot, else the provider's environment variables, else a key detected in the
//! user's shell files. Values never appear in `Debug` output, logs or errors; a slot's hint is
//! [`mlc_protocol::keys::mask_hint`].

use crate::manager::{AuthManager, Credential};
use crate::AuthError;
use mlc_protocol::{DetectedKey, KeyId, ProviderId, ProviderKeys};
use std::path::Path;

impl AuthManager {
    /// The slots of `provider` (stored and from the environment), the active one marked.
    pub fn key_slots(&self, _provider: &ProviderId) -> ProviderKeys { ProviderKeys::default() }

    /// Store a key. `slot` `None`: a new slot named from `label` (the first key is `default`). An existing slot is
    /// replaced. `activate` (or the provider's first key) makes it the active slot. Returns the slot.
    pub fn set_key(&self, _provider: &ProviderId, _slot: Option<&str>, _label: Option<&str>, _key: &str, _activate: bool) -> Result<KeyId, AuthError> {
        Err(AuthError::Other("multiple keys are not implemented yet".into()))
    }

    pub fn remove_key(&self, _provider: &ProviderId, _slot: &str) -> Result<(), AuthError> { Err(AuthError::Other("not implemented yet".into())) }

    pub fn use_key(&self, _provider: &ProviderId, _slot: &str) -> Result<(), AuthError> { Err(AuthError::Other("not implemented yet".into())) }

    /// The credential to use for a request, honouring a pinned slot (`None`: the active one).
    pub async fn credential_slot(&self, provider: &ProviderId, _slot: Option<&str>) -> Result<Credential, AuthError> { self.credential(provider).await }

    /// Keys of `provider` found in the process environment and in the shell files under `home` that are not stored yet.
    pub fn detected_keys(&self, _provider: &ProviderId, _home: &Path) -> Vec<DetectedKey> { Vec::new() }
}
