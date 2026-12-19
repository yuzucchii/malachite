//! Token sets and where they are persisted.

use crate::AuthError;
use mlc_protocol::ProviderId;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Credentials for one provider. An API key is stored as a `TokenSet` whose
/// `extra.kind == "api_key"` (see [`TokenSet::api_key`]).
#[derive(Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TokenSet {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub id_token: Option<String>,
    /// Absolute expiry of `access_token` (ms since epoch), if known.
    #[serde(default)]
    pub expires_at_ms: Option<u64>,
    /// Provider account id (OpenAI: `chatgpt_account_id`).
    #[serde(default)]
    pub account_id: Option<String>,
    /// Free-form extras (`email`, `plan`, `kind`, …).
    #[serde(default)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl std::fmt::Debug for TokenSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenSet")
            .field("access_token", &"<redacted>")
            .field("refresh_token", &self.refresh_token.as_ref().map(|_| "<redacted>"))
            .field("id_token", &self.id_token.as_ref().map(|_| "<redacted>"))
            .field("expires_at_ms", &self.expires_at_ms)
            .field("account_id", &self.account_id)
            .field("extra", &self.extra)
            .finish()
    }
}

impl TokenSet {
    /// A static API key credential.
    pub fn api_key(key: impl Into<String>) -> Self {
        let mut extra = serde_json::Map::new();
        extra.insert("kind".into(), "api_key".into());
        Self { access_token: key.into(), extra, ..Default::default() }
    }

    pub fn is_api_key(&self) -> bool { self.extra.get("kind").and_then(|v| v.as_str()) == Some("api_key") }

    pub fn email(&self) -> Option<&str> { self.extra.get("email").and_then(|v| v.as_str()) }

    /// True if the token expires within `skew_ms` of `now_ms`.
    pub fn needs_refresh(&self, now_ms: u64, skew_ms: u64) -> bool {
        match self.expires_at_ms {
            Some(exp) => now_ms.saturating_add(skew_ms) >= exp,
            None => false,
        }
    }
}

/// Persistent storage of [`TokenSet`]s, keyed by provider.
pub trait TokenStore: Send + Sync + 'static {
    fn load(&self, provider: &ProviderId) -> Result<Option<TokenSet>, AuthError>;
    fn save(&self, provider: &ProviderId, tokens: &TokenSet) -> Result<(), AuthError>;
    fn delete(&self, provider: &ProviderId) -> Result<(), AuthError>;

    /// Directory the named key slots of [`crate::keys`] live in (`keys/<provider>/<slot>.json` below it).
    /// `None`: keep them in memory (ephemeral stores).
    fn keys_dir(&self) -> Option<PathBuf> { Some(mlc_protocol::paths::auth_dir()) }
}

/// File-safe key for a provider: `openai`, `xai`, `claude-code`, `custom_<name>`.
pub fn provider_key(provider: &ProviderId) -> String {
    provider
        .to_string()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' { c } else { '_' })
        .collect()
}

/// `<dir>/<provider>.json`, files 0600, dir 0700. Writes are atomic (tmp + rename).
#[derive(Clone, Debug)]
pub struct FileTokenStore {
    dir: PathBuf,
}

impl FileTokenStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self { Self { dir: dir.into() } }

    /// `paths::auth_dir()` (honours `MLC_HOME`).
    pub fn default_location() -> Self { Self::new(mlc_protocol::paths::auth_dir()) }

    pub fn dir(&self) -> &Path { &self.dir }

    pub fn path_for(&self, provider: &ProviderId) -> PathBuf { self.dir.join(format!("{}.json", provider_key(provider))) }

    fn ensure_dir(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }
}

impl TokenStore for FileTokenStore {
    fn keys_dir(&self) -> Option<PathBuf> { Some(self.dir.clone()) }

    fn load(&self, provider: &ProviderId) -> Result<Option<TokenSet>, AuthError> {
        match std::fs::read(self.path_for(provider)) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes).map_err(|e| AuthError::Store(format!("corrupt token file (line {}, column {})", e.line(), e.column())))?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(AuthError::Store(e.to_string())),
        }
    }

    fn save(&self, provider: &ProviderId, tokens: &TokenSet) -> Result<(), AuthError> {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};
        // One temp name per call (pid + counter): two saves of one provider in one process must not
        // share a file, or one would truncate what the other is still writing and rename a torn file.
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        self.ensure_dir().map_err(|e| AuthError::Store(e.to_string()))?;
        let path = self.path_for(provider);
        let tmp = path.with_extension(format!("json.tmp{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
        let body = serde_json::to_vec_pretty(tokens).map_err(|e| AuthError::Store(e.to_string()))?;
        let write = || -> std::io::Result<()> {
            let mut opts = std::fs::OpenOptions::new();
            // create_new: never write through a leftover or planted file of the same name.
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&tmp)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
            f.write_all(&body)?;
            f.sync_all()?;
            std::fs::rename(&tmp, &path)?;
            // The rename is only durable once the directory entry is: fsync the directory.
            std::fs::File::open(&self.dir)?.sync_all()
        };
        write().map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            AuthError::Store(e.to_string())
        })
    }

    fn delete(&self, provider: &ProviderId) -> Result<(), AuthError> {
        match std::fs::remove_file(self.path_for(provider)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(AuthError::Store(e.to_string())),
        }
    }
}

/// macOS Keychain generic passwords (service `dev.malachite.auth`, account =
/// provider key). Unsigned dev builds trigger a Keychain prompt after every
/// rebuild, so this is opt-in (`MLC_TOKEN_STORE=keychain`).
#[cfg(target_os = "macos")]
#[derive(Clone, Debug)]
pub struct KeychainTokenStore {
    service: String,
}

#[cfg(target_os = "macos")]
impl KeychainTokenStore {
    pub const DEFAULT_SERVICE: &'static str = "dev.malachite.auth";
    pub fn new() -> Self { Self { service: Self::DEFAULT_SERVICE.into() } }
    pub fn with_service(service: impl Into<String>) -> Self { Self { service: service.into() } }
}

#[cfg(target_os = "macos")]
impl Default for KeychainTokenStore {
    fn default() -> Self { Self::new() }
}

#[cfg(target_os = "macos")]
const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

#[cfg(target_os = "macos")]
impl TokenStore for KeychainTokenStore {
    fn load(&self, provider: &ProviderId) -> Result<Option<TokenSet>, AuthError> {
        use security_framework::passwords::get_generic_password;
        match get_generic_password(&self.service, &provider_key(provider)) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes).map_err(|_| AuthError::Store("corrupt keychain item".into()))?)),
            Err(e) if e.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(None),
            Err(e) => Err(AuthError::Store(format!("keychain: {e}"))),
        }
    }

    fn save(&self, provider: &ProviderId, tokens: &TokenSet) -> Result<(), AuthError> {
        use security_framework::passwords::set_generic_password;
        let body = serde_json::to_vec(tokens).map_err(|e| AuthError::Store(e.to_string()))?;
        set_generic_password(&self.service, &provider_key(provider), &body).map_err(|e| AuthError::Store(format!("keychain: {e}")))
    }

    fn delete(&self, provider: &ProviderId) -> Result<(), AuthError> {
        use security_framework::passwords::delete_generic_password;
        match delete_generic_password(&self.service, &provider_key(provider)) {
            Ok(()) => Ok(()),
            Err(e) if e.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(()),
            Err(e) => Err(AuthError::Store(format!("keychain: {e}"))),
        }
    }
}

/// In-memory store (tests, ephemeral sessions).
#[derive(Default)]
pub struct MemoryTokenStore {
    map: std::sync::Mutex<std::collections::HashMap<ProviderId, TokenSet>>,
}

impl MemoryTokenStore {
    pub fn new() -> Self { Self::default() }
}

impl TokenStore for MemoryTokenStore {
    fn keys_dir(&self) -> Option<PathBuf> { None }

    fn load(&self, provider: &ProviderId) -> Result<Option<TokenSet>, AuthError> { Ok(self.map.lock().unwrap().get(provider).cloned()) }
    fn save(&self, provider: &ProviderId, tokens: &TokenSet) -> Result<(), AuthError> {
        self.map.lock().unwrap().insert(provider.clone(), tokens.clone());
        Ok(())
    }
    fn delete(&self, provider: &ProviderId) -> Result<(), AuthError> {
        self.map.lock().unwrap().remove(provider);
        Ok(())
    }
}

/// The store selected by `MLC_TOKEN_STORE` (`keychain` on macOS), else the
/// 0600 [`FileTokenStore`] under `paths::auth_dir()`.
pub fn default_store() -> Arc<dyn TokenStore> {
    #[cfg(target_os = "macos")]
    if std::env::var("MLC_TOKEN_STORE").map(|v| v.eq_ignore_ascii_case("keychain")).unwrap_or(false) {
        return Arc::new(KeychainTokenStore::new());
    }
    Arc::new(FileTokenStore::default_location())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_store_roundtrip_and_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let store = FileTokenStore::new(tmp.path().join("auth"));
        let p = ProviderId::Custom("my co".into());
        assert!(store.load(&p).unwrap().is_none());
        let mut t = TokenSet { access_token: "a".into(), refresh_token: Some("r".into()), expires_at_ms: Some(5), ..Default::default() };
        t.extra.insert("email".into(), "x@y".into());
        store.save(&p, &t).unwrap();
        assert_eq!(store.load(&p).unwrap().unwrap(), t);
        let path = store.path_for(&p);
        assert!(path.ends_with("custom_my_co.json"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(std::fs::metadata(store.dir()).unwrap().permissions().mode() & 0o777, 0o700);
        }
        store.delete(&p).unwrap();
        store.delete(&p).unwrap();
        assert!(store.load(&p).unwrap().is_none());
    }

    #[test]
    fn api_key_tokens() {
        let t = TokenSet::api_key("sk");
        assert!(t.is_api_key());
        assert!(!t.needs_refresh(u64::MAX - 1, 0));
        let t2 = TokenSet { expires_at_ms: Some(1000), ..Default::default() };
        assert!(t2.needs_refresh(900, 200));
        assert!(!t2.needs_refresh(700, 200));
        assert!(!format!("{t:?}").contains("sk\""));
    }
}
