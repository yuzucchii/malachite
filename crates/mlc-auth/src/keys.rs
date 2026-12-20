//! Several named API keys per provider (docs/specs/providers.md §6). **Owner: package A1 (`key-store`).**
//!
//! Layout under `paths::auth_dir()`: the legacy `<provider>.json` is slot `default`; further slots live in
//! `keys/<provider>/<slot>.json` (mode 0600, directory 0700) next to `keys/<provider>/index.json` (labels, the
//! active slot, creation times). Resolution of the key for a request: the slot pinned by the agent, else the
//! active slot, else the first stored slot, else the provider's environment variables, else a key detected in the
//! user's shell files. Values never appear in `Debug` output, logs or errors; a slot's hint is
//! [`mlc_protocol::keys::mask_hint`].
//!
//! Crash safety: a slot exists when its file exists. The index only carries labels, times and the active slot, so
//! a crash between the two writes leaves a slot with a default label (never a key that cannot be found), and a
//! removal deletes the file first (a key never comes back after being removed). A missing or damaged index is
//! rebuilt from the files.
//!
//! A key that merely sits in the environment or in a shell file is not a sign-in and is not used behind the person's
//! back: it is listed (`DetectedKey`, `enabled` false) and used only when it is switched on, by the setting
//! `providers.<slug>.use_shell_key` (see [`AuthManager::set_shell_key_policy`]) or because the provider is one of
//! [`AUTO_SHELL_KEYS`]. A custom endpoint's own `api_key_env` and xAI's environment variable are named by the person
//! or by the built-in provider itself and keep working without a switch. A stored key or an OAuth sign-in is the only
//! thing [`AuthManager::status_of`] calls signed in.
//!
//! Shell files are read from `$HOME`. They are not read for ephemeral stores ([`crate::MemoryTokenStore`]) nor when
//! `MLC_HOME` is set to anything but the user's own data directory (tests and sandboxes), unless a home is given with [`AuthManager::set_shell_home`] or
//! `MLC_SHELL_HOME`.

use crate::manager::{AuthManager, Credential, CredentialKind};
use crate::shellenv::{self, Found};
use crate::store::TokenSet;
use crate::{AuthError, ProviderAuthConfig};
use mlc_protocol::keys::{AUTO_SHELL_KEYS, DEFAULT_KEY, SHAPED_KEY_PROVIDERS, key_fits, key_home, key_id_from_label, mask_hint, valid_key_id};
use mlc_protocol::providers::{catalog, entry_of};
use mlc_protocol::{DetectedKey, KeyId, KeySlot, KeySource, ProviderId, ProviderKeys, now_ms};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Is `dir` the data directory Malachite uses when `MLC_HOME` is not set (macOS: `~/Library/Application Support/malachite`)?
pub fn is_default_data_dir(dir: &Path) -> bool {
    let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from) else { return false };
    let default = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/malachite")
    } else {
        std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home.join(".local/share")).join("malachite")
    };
    let norm = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.components().collect());
    norm(dir) == norm(&default)
}

/// Slot ids that name something else: environment and shell keys, and the index file.
const ENV_SLOT: &str = "env";
const SHELL_SLOT: &str = "shell";
const INDEX_STEM: &str = "index";
/// A key longer than this is not a key.
const MAX_KEY_LEN: usize = 4096;
const MAX_LABEL_CHARS: usize = 64;
/// Files bigger than this are not read (a slot file is a few hundred bytes).
const MAX_FILE_BYTES: u64 = 1 << 20;
/// `last_used_ms` is persisted at most this often.
const LAST_USED_GRANULARITY_MS: u64 = 60_000;
/// How long the result of reading the shell files is reused (a request must not read six files).
const SHELL_CACHE_TTL: Duration = Duration::from_secs(5);

fn reserved(id: &str) -> bool { matches!(id, ENV_SLOT | SHELL_SLOT | INDEX_STEM) }

/// The directory name of a provider below `keys/`. Injective: lowercase letters, digits and `-` stay, every other
/// byte (`:`, `_`, `.`, uppercase, non-ASCII) becomes `_` plus two hex digits, so `hosted:groq` and `custom:groq`
/// differ, `..` cannot occur and case-insensitive file systems cannot merge two providers. Names whose escaped form
/// exceeds 100 bytes keep a readable prefix and end in `_h<sha256>` (`h` is not a hex digit, so no escape looks
/// like it).
pub fn provider_dir_name(provider: &ProviderId) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    let name = provider.to_string();
    let mut out = String::with_capacity(name.len());
    for b in name.bytes() {
        if b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' {
            out.push(b as char);
        } else {
            let _ = write!(out, "_{b:02x}");
        }
    }
    if out.len() <= 100 {
        return out;
    }
    let mut hex = String::new();
    for b in Sha256::digest(name.as_bytes()).iter().take(16) {
        let _ = write!(hex, "{b:02x}");
    }
    // `out` is ASCII, so any cut is a character boundary.
    format!("{}_h{hex}", &out[..60])
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Meta {
    #[serde(default)]
    label: String,
    #[serde(default)]
    created_ms: u64,
    #[serde(default)]
    last_used_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Index {
    #[serde(default)]
    active: Option<String>,
    #[serde(default)]
    slots: BTreeMap<String, Meta>,
}

/// One provider's keys in memory (ephemeral stores).
#[derive(Default)]
struct MemProvider {
    index: Index,
    slots: BTreeMap<String, TokenSet>,
}

enum Backend {
    Dir(PathBuf),
    Mem(Mutex<HashMap<String, MemProvider>>),
}

struct ShellCache {
    at: Instant,
    home: PathBuf,
    wanted: Vec<String>,
    found: Vec<Found>,
}

/// The named-slot store of one [`AuthManager`].
pub(crate) struct KeyBook {
    backend: Backend,
    /// Serialises every read-modify-write of an index and the files next to it.
    write_lock: Mutex<()>,
    /// `Some(x)`: `x` is the shell home chosen by [`AuthManager::set_shell_home`] (`None` inside: do not scan).
    shell_home: Mutex<Option<Option<PathBuf>>>,
    shell_cache: Mutex<Option<ShellCache>>,
    tmp_counter: AtomicU64,
    /// The person's switch for a detected key, by provider name (`None`: no setting, the default applies).
    policy: Mutex<Option<ShellKeyPolicy>>,
    /// Keys of catalog providers in the process environment are looked at (a sandbox daemon turns this off).
    env_keys: AtomicBool,
}

/// `name -> Some(true | false)` when the person switched the use of a detected key of provider `name` on or off.
pub type ShellKeyPolicy = Arc<dyn Fn(&str) -> Option<bool> + Send + Sync>;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

impl KeyBook {
    pub(crate) fn new(dir: Option<PathBuf>) -> Self {
        Self {
            backend: match dir {
                Some(d) => Backend::Dir(d),
                None => Backend::Mem(Mutex::new(HashMap::new())),
            },
            write_lock: Mutex::new(()),
            shell_home: Mutex::new(None),
            shell_cache: Mutex::new(None),
            tmp_counter: AtomicU64::new(0),
            policy: Mutex::new(None),
            env_keys: AtomicBool::new(true),
        }
    }

    pub(crate) fn forget_shell_scan(&self) { *lock(&self.shell_cache) = None; }

    fn effective_shell_home(&self) -> Option<PathBuf> {
        if let Some(chosen) = lock(&self.shell_home).clone() {
            return chosen;
        }
        if let Some(h) = std::env::var_os("MLC_SHELL_HOME").filter(|h| !h.is_empty()) {
            return Some(PathBuf::from(h));
        }
        if matches!(self.backend, Backend::Mem(_)) {
            return None;
        }
        // `MLC_HOME` marks a sandbox (tests, a scratch daemon) unless it names the user's own data directory: the
        // LaunchAgent sets it to exactly that, and that daemon is the one that has to find the keys in `~/.zshrc`.
        if let Some(h) = std::env::var_os("MLC_HOME")
            && !is_default_data_dir(Path::new(&h))
        {
            return None;
        }
        std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from)
    }

    // ---- storage ---------------------------------------------------------------------------------------------

    fn provider_dir(&self, provider: &ProviderId) -> Option<PathBuf> {
        match &self.backend {
            Backend::Dir(root) => Some(root.join("keys").join(provider_dir_name(provider))),
            Backend::Mem(_) => None,
        }
    }

    fn mem<R>(&self, provider: &ProviderId, f: impl FnOnce(&mut MemProvider) -> R) -> Option<R> {
        match &self.backend {
            Backend::Mem(m) => Some(f(lock(m).entry(provider_dir_name(provider)).or_default())),
            Backend::Dir(_) => None,
        }
    }

    fn read_index(&self, provider: &ProviderId) -> Index {
        if let Some(i) = self.mem(provider, |p| p.index.clone()) {
            return i;
        }
        let Some(dir) = self.provider_dir(provider) else { return Index::default() };
        match read_small(&dir.join("index.json")) {
            Ok(Some(bytes)) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                tracing::warn!(%provider, "key index is damaged and is rebuilt from the key files");
                Index::default()
            }),
            Ok(None) | Err(_) => Index::default(),
        }
    }

    fn write_index(&self, provider: &ProviderId, index: &Index) -> Result<(), AuthError> {
        if self.mem(provider, |p| p.index = index.clone()).is_some() {
            return Ok(());
        }
        let dir = self.ensure_provider_dir(provider)?;
        let body = serde_json::to_vec_pretty(index).map_err(|_| AuthError::Store("cannot encode the key index".into()))?;
        self.write_atomic(&dir.join("index.json"), &body)
    }

    /// Slot files, as `(id, mtime_ms)`. Symlinks, temp files and anything not named `<valid id>.json` are ignored.
    fn list_slot_files(&self, provider: &ProviderId) -> Vec<(String, u64)> {
        if let Some(v) = self.mem(provider, |p| p.slots.keys().map(|k| (k.clone(), 0)).collect::<Vec<_>>()) {
            return v;
        }
        let Some(dir) = self.provider_dir(provider) else { return Vec::new() };
        let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
        let mut out = Vec::new();
        for ent in rd.flatten() {
            let name = ent.file_name();
            let Some(stem) = name.to_str().and_then(|n| n.strip_suffix(".json")) else { continue };
            if !valid_key_id(stem) || reserved(stem) || stem == DEFAULT_KEY {
                continue;
            }
            if !ent.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            let mtime = ent
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(0));
            out.push((stem.to_string(), mtime));
        }
        out
    }

    fn read_slot(&self, provider: &ProviderId, id: &str) -> Result<Option<TokenSet>, AuthError> {
        if let Some(t) = self.mem(provider, |p| p.slots.get(id).cloned()) {
            return Ok(t);
        }
        let Some(dir) = self.provider_dir(provider) else { return Ok(None) };
        match read_small(&dir.join(format!("{id}.json")))? {
            // The parse error is dropped on purpose: serde quotes the offending value, and this value is a key.
            Some(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|_| AuthError::Store(format!("corrupt key file of slot {id}"))),
            None => Ok(None),
        }
    }

    fn write_slot(&self, provider: &ProviderId, id: &str, token: &TokenSet) -> Result<(), AuthError> {
        if self.mem(provider, |p| p.slots.insert(id.to_string(), token.clone())).is_some() {
            return Ok(());
        }
        let dir = self.ensure_provider_dir(provider)?;
        let body = serde_json::to_vec_pretty(token).map_err(|_| AuthError::Store("cannot encode the key".into()))?;
        self.write_atomic(&dir.join(format!("{id}.json")), &body)
    }

    fn delete_slot(&self, provider: &ProviderId, id: &str) -> Result<(), AuthError> {
        if self.mem(provider, |p| p.slots.remove(id)).is_some() {
            return Ok(());
        }
        let Some(dir) = self.provider_dir(provider) else { return Ok(()) };
        match std::fs::remove_file(dir.join(format!("{id}.json"))) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(AuthError::Store(format!("cannot remove the key file: {}", e.kind()))),
        }
    }

    /// Delete every named slot of `provider` (sign-out), leftovers of interrupted writes included. The legacy slot
    /// is the token store's.
    pub(crate) fn remove_all(&self, provider: &ProviderId) -> Result<(), AuthError> {
        let _g = lock(&self.write_lock);
        if self.mem(provider, |p| *p = MemProvider::default()).is_some() {
            return Ok(());
        }
        let Some(dir) = self.provider_dir(provider) else { return Ok(()) };
        let Ok(rd) = std::fs::read_dir(&dir) else { return Ok(()) };
        for ent in rd.flatten() {
            if ent.file_type().is_ok_and(|t| t.is_file()) {
                match std::fs::remove_file(ent.path()) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(AuthError::Store(format!("cannot remove the key file: {}", e.kind()))),
                }
            }
        }
        let _ = std::fs::remove_dir(&dir);
        Ok(())
    }

    /// The auth directory, `keys/` and `keys/<provider>/` with mode 0700.
    fn ensure_provider_dir(&self, provider: &ProviderId) -> Result<PathBuf, AuthError> {
        let (Backend::Dir(root), Some(dir)) = (&self.backend, self.provider_dir(provider)) else {
            return Err(AuthError::Store("no key directory".into()));
        };
        let io = |e: std::io::Error| AuthError::Store(format!("cannot prepare the key directory: {}", e.kind()));
        std::fs::create_dir_all(&dir).map_err(io)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let keys = root.join("keys");
            for d in [root.as_path(), keys.as_path(), dir.as_path()] {
                std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700)).map_err(io)?;
            }
        }
        #[cfg(not(unix))]
        let _ = root;
        Ok(dir)
    }

    /// Temp file + fsync + rename, mode 0600 from the first byte.
    fn write_atomic(&self, path: &Path, body: &[u8]) -> Result<(), AuthError> {
        use std::io::Write;
        let n = self.tmp_counter.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_extension(format!("tmp-{}-{n}", std::process::id()));
        let write = || -> std::io::Result<()> {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&tmp)?;
            f.write_all(body)?;
            f.sync_all()?;
            std::fs::rename(&tmp, path)?;
            if let Some(parent) = path.parent()
                && let Ok(d) = std::fs::File::open(parent)
            {
                let _ = d.sync_all();
            }
            Ok(())
        };
        write().map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            AuthError::Store(format!("cannot write the key file: {}", e.kind()))
        })
    }

    // ---- shell files -----------------------------------------------------------------------------------------

    /// The assignments of `vars` in the shell files under `home`. One read answers every provider: the scan asks for
    /// every name the catalog knows, and the result is reused for a few seconds.
    fn shell_found(&self, home: &Path, vars: &[String]) -> Vec<Found> {
        let mut cache = lock(&self.shell_cache);
        if let Some(c) = cache.as_ref()
            && c.home == home
            && c.at.elapsed() < SHELL_CACHE_TTL
            && vars.iter().all(|v| c.wanted.contains(v))
        {
            return c.found.clone();
        }
        let mut wanted: Vec<String> = catalog().iter().flat_map(|e| e.key_env.iter().cloned()).collect();
        wanted.extend(vars.iter().cloned());
        wanted.sort();
        wanted.dedup();
        let found = shellenv::scan(home, &wanted);
        *cache = Some(ShellCache { at: Instant::now(), home: home.to_path_buf(), wanted, found: found.clone() });
        found
    }

    /// The first of `vars` assigned in the shell files to a value `fits` accepts: `(var, file, value)`.
    fn shell_lookup(&self, home: &Path, vars: &[String], fits: impl Fn(&str) -> bool) -> Option<(String, String, String)> {
        let found = self.shell_found(home, vars);
        vars.iter().find_map(|v| {
            let f = found.iter().find(|f| &f.var == v)?;
            let value = f.value().trim();
            (!value.is_empty() && fits(value)).then(|| (f.var.clone(), f.file.clone(), value.to_string()))
        })
    }
}

/// Read a small regular file (not a symlink); `Ok(None)` when it does not exist.
fn read_small(path: &Path) -> Result<Option<Vec<u8>>, AuthError> {
    use std::io::Read;
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(AuthError::Store(format!("cannot read the key file: {}", e.kind()))),
    };
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return Err(AuthError::Store("the key file is not a regular file of sane size".into()));
    }
    let mut buf = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX_FILE_BYTES).read_to_end(&mut buf))
        .map_err(|e| AuthError::Store(format!("cannot read the key file: {}", e.kind())))?;
    Ok(Some(buf))
}

fn clean_label(label: &str) -> String {
    label.chars().filter(|c| !c.is_control()).collect::<String>().trim().chars().take(MAX_LABEL_CHARS).collect()
}

fn check_key(key: &str) -> Result<&str, AuthError> {
    let key = key.trim();
    if key.is_empty() {
        return Err(AuthError::Config("the key is empty".into()));
    }
    if key.len() > MAX_KEY_LEN {
        return Err(AuthError::Config("the key is too long".into()));
    }
    // Keys end up in an HTTP header: whitespace or control characters inside would be a pasted mistake or an attack.
    if key.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(AuthError::Config("the key contains whitespace or control characters".into()));
    }
    Ok(key)
}

fn no_slot(provider: &ProviderId, id: &str) -> AuthError { AuthError::Config(format!("{provider} has no key slot named {}", clean_label(id))) }

/// A key and where it came from.
struct Picked {
    token: String,
    kind: CredentialKind,
    /// The stored slot it came from, for `last_used_ms`.
    slot: Option<String>,
}

enum Resolved {
    /// The provider's subscription tokens (refreshed by the caller).
    OAuth,
    Key(Picked),
}

impl AuthManager {
    /// Environment variable names that may hold a key of `provider`: its configured one, then the catalog's.
    fn env_names(&self, provider: &ProviderId) -> Vec<String> {
        let mut names: Vec<String> = self.config(provider).and_then(|c| c.api_key_env).into_iter().collect();
        if let Some(e) = entry_of(provider) {
            for v in &e.key_env {
                if !names.contains(v) {
                    names.push(v.clone());
                }
            }
        }
        names
    }

    /// Is the process environment a place keys of `provider` are read from? A custom endpoint's own variable and
    /// xAI's are; those of the catalog providers only unless a sandbox daemon turned the environment off.
    pub fn process_env_allowed(&self, provider: &ProviderId) -> bool { matches!(provider, ProviderId::Custom(_) | ProviderId::Xai) || self.inner.keys.env_keys.load(Ordering::Relaxed) }

    /// The first variable of `provider` set in the process environment, whether or not it is switched on.
    fn env_found(&self, provider: &ProviderId) -> Option<(String, String)> {
        if !self.process_env_allowed(provider) {
            return None;
        }
        self.env_names(provider).into_iter().find_map(|var| {
            let v = std::env::var(&var).ok()?;
            let v = v.trim().to_string();
            (!v.is_empty() && fits(provider, &v)).then_some((var, v))
        })
    }

    /// The environment key requests may use: found and switched on.
    pub(crate) fn env_key(&self, provider: &ProviderId) -> Option<(String, String)> {
        if !self.detected_key_enabled(provider, true) {
            return None;
        }
        self.env_found(provider)
    }

    fn shell_found_key(&self, provider: &ProviderId) -> Option<(String, String, String)> {
        let names = self.env_names(provider);
        if names.is_empty() {
            return None;
        }
        let home = self.inner.keys.effective_shell_home()?;
        self.inner.keys.shell_lookup(&home, &names, |v| fits(provider, v))
    }

    /// The shell-file key requests may use: found and switched on.
    fn shell_key(&self, provider: &ProviderId) -> Option<(String, String, String)> {
        if !self.detected_key_enabled(provider, false) {
            return None;
        }
        self.shell_found_key(provider)
    }

    /// Install how the person's switch for detected keys is read (the daemon reads its settings table:
    /// `providers.<slug>.use_shell_key`). The function gets the provider's name (`openrouter`, `deepseek`,
    /// `custom:mine`) and answers `None` when nothing was set. Without one, only the defaults apply.
    pub fn set_shell_key_policy(&self, policy: ShellKeyPolicy) { *lock(&self.inner.keys.policy) = Some(policy); }

    /// Look at keys of catalog providers in the process environment (default), or not (a sandbox daemon).
    pub fn set_process_env_keys(&self, allowed: bool) { self.inner.keys.env_keys.store(allowed, Ordering::Relaxed); }

    /// Is a key of `provider` found in the process environment (`from_env`) or in a shell file in use? The person's
    /// setting decides; without one only [`AUTO_SHELL_KEYS`], custom endpoints and xAI's environment variable are.
    pub fn detected_key_enabled(&self, provider: &ProviderId, from_env: bool) -> bool {
        let name = provider.catalog_slug().map_or_else(|| provider.to_string(), str::to_string);
        let policy = lock(&self.inner.keys.policy).clone();
        if let Some(on) = policy.and_then(|f| f(&name)) {
            return on;
        }
        match provider {
            ProviderId::Custom(_) => true,
            ProviderId::Xai => from_env,
            other => other.catalog_slug().is_some_and(|s| AUTO_SHELL_KEYS.contains(&s)),
        }
    }

    /// The directory whose shell files are read for keys, by the rule detection itself uses (`None`: detection is off).
    pub fn shell_home(&self) -> Option<PathBuf> { self.inner.keys.effective_shell_home() }

    /// Shell home for detection; `None` switches the detection off. By default `$HOME` (see the module docs).
    pub fn set_shell_home(&self, home: Option<PathBuf>) {
        *lock(&self.inner.keys.shell_home) = Some(home);
        self.inner.keys.forget_shell_scan();
    }

    /// Ids of the stored slots in display order: `default` first, then by creation time.
    fn stored_ids(&self, provider: &ProviderId, index: &Index) -> Result<Vec<String>, AuthError> {
        let mut ids = Vec::new();
        if self.cached(provider)?.is_some_and(|t| t.is_api_key()) {
            ids.push(DEFAULT_KEY.to_string());
        }
        let mut files = self.inner.keys.list_slot_files(provider);
        files.sort_by(|a, b| {
            let ca = index.slots.get(&a.0).map_or(a.1, |m| m.created_ms);
            let cb = index.slots.get(&b.0).map_or(b.1, |m| m.created_ms);
            ca.cmp(&cb).then_with(|| a.0.cmp(&b.0))
        });
        ids.extend(files.into_iter().map(|(id, _)| id));
        Ok(ids)
    }

    fn load_slot(&self, provider: &ProviderId, id: &str) -> Result<Option<TokenSet>, AuthError> {
        if id == DEFAULT_KEY {
            return Ok(self.cached(provider)?.filter(|t| t.is_api_key()));
        }
        self.inner.keys.read_slot(provider, id)
    }

    /// The slots of `provider` (stored and from the environment), the active one marked.
    pub fn key_slots(&self, provider: &ProviderId) -> ProviderKeys {
        if crate::google_adc::is_google_cloud(provider) {
            // A Google sign-in, never a key (docs/specs/gemini.md §2).
            let signed_in = match self.google_adc().status() {
                mlc_protocol::AuthState::SignedIn { account, expires_ms } => Some(mlc_protocol::keys::SignIn { account, expires_ms }),
                _ => None,
            };
            return ProviderKeys { signin_available: true, signed_in, ..ProviderKeys::default() };
        }
        let index = self.inner.keys.read_index(provider);
        let ids = self.stored_ids(provider, &index).unwrap_or_default();
        let mut slots = Vec::new();
        for id in &ids {
            let token = match self.load_slot(provider, id) {
                Ok(Some(t)) => t,
                Ok(None) => continue,
                Err(_) => {
                    tracing::warn!(%provider, slot = %id, "a stored key could not be read");
                    continue;
                }
            };
            let meta = index.slots.get(id);
            let fallback_label = if id == DEFAULT_KEY { "Default".to_string() } else { id.clone() };
            slots.push(KeySlot {
                id: id.clone(),
                label: meta.map(|m| m.label.clone()).filter(|l| !l.is_empty()).unwrap_or(fallback_label),
                source: KeySource::Stored,
                hint: mask_hint(&token.access_token),
                created_ms: meta.map_or(0, |m| m.created_ms),
                last_used_ms: meta.and_then(|m| m.last_used_ms),
                last_check: None,
            });
        }
        let env = self.env_key(provider);
        let shell = self.shell_key(provider);
        if let Some((var, value)) = &env {
            slots.push(KeySlot {
                id: ENV_SLOT.into(),
                label: format!("${var}"),
                source: KeySource::Env { var: var.clone() },
                hint: mask_hint(value),
                created_ms: 0,
                last_used_ms: None,
                last_check: None,
            });
        }
        if let Some((var, file, value)) = &shell {
            slots.push(KeySlot {
                id: SHELL_SLOT.into(),
                label: file.clone(),
                source: KeySource::ShellRc { var: var.clone(), file: file.clone() },
                hint: mask_hint(value),
                created_ms: 0,
                last_used_ms: None,
                last_check: None,
            });
        }
        let active = effective_active(&index, &ids, env.is_some(), shell.is_some());
        let home = self.inner.keys.effective_shell_home();
        let detected = self.detect(provider, home.as_deref());
        ProviderKeys { slots, active, base_url: None, detected, signin_available: false, signed_in: None }
    }

    /// Store a key. `slot` `None`: a new slot named from `label` (the first key is `default`). An existing slot is
    /// replaced. `activate` (or the provider's first key) makes it the active slot. Returns the slot.
    pub fn set_key(&self, provider: &ProviderId, slot: Option<&str>, label: Option<&str>, key: &str, activate: bool) -> Result<KeyId, AuthError> {
        let key = check_key(key)?;
        if !provider.uses_api_keys() {
            return Err(AuthError::Config(format!("{provider} takes no API keys")));
        }
        if let Some(home) = provider.catalog_slug().and_then(|s| key_home(s, key)) {
            return Err(AuthError::Config(format!("this key is one of {home} (its first characters say so); save it under {home}")));
        }
        self.reject_oauth(provider)?;
        let label = label.map(clean_label).filter(|l| !l.is_empty());
        let _g = lock(&self.inner.keys.write_lock);
        let mut index = self.inner.keys.read_index(provider);
        let ids = self.stored_ids(provider, &index)?;
        let id = match slot {
            Some(s) if s == DEFAULT_KEY || (valid_key_id(s) && !reserved(s)) => s.to_string(),
            Some(_) => return Err(AuthError::Config("that is not a usable key slot name".into())),
            None if ids.is_empty() => DEFAULT_KEY.to_string(),
            None => match label.as_deref().and_then(key_id_from_label) {
                Some(id) if reserved(&id) => format!("{id}-key"),
                Some(id) => id,
                None => (2..).map(|n| format!("key-{n}")).find(|c| !ids.contains(c)).unwrap_or_else(|| "key".into()),
            },
        };
        if self.config(provider).is_none() {
            self.add_config(ProviderAuthConfig::api_key_only(provider.clone(), None));
        }
        self.clear_error(provider);
        let token = TokenSet::api_key(key);
        if id == DEFAULT_KEY {
            self.put(provider, Some(token))?;
        } else {
            self.inner.keys.write_slot(provider, &id, &token)?;
        }
        let previous = index.slots.get(&id).cloned();
        let default_label = if id == DEFAULT_KEY { "Default".to_string() } else { id.clone() };
        index.slots.insert(
            id.clone(),
            Meta {
                label: label.or_else(|| previous.as_ref().map(|m| m.label.clone()).filter(|l| !l.is_empty())).unwrap_or(default_label),
                created_ms: previous.map_or_else(now_ms, |m| m.created_ms),
                last_used_ms: None,
            },
        );
        let active_ok = index.active.as_deref().is_some_and(|a| ids.iter().any(|i| i == a) || a == ENV_SLOT || a == SHELL_SLOT);
        if activate || ids.is_empty() || !active_ok {
            index.active = Some(id.clone());
        }
        let alive = self.stored_ids(provider, &index)?;
        index.slots.retain(|k, _| alive.contains(k));
        self.inner.keys.write_index(provider, &index)?;
        Ok(id)
    }

    /// Remove a stored slot. Environment and shell slots are not Malachite's to delete. Removing a slot that does
    /// not exist is not an error. Removing the active slot activates the first remaining one.
    pub fn remove_key(&self, provider: &ProviderId, slot: &str) -> Result<(), AuthError> {
        if slot == ENV_SLOT || slot == SHELL_SLOT {
            return Err(AuthError::Config("this key comes from the environment or a shell file; remove it there".into()));
        }
        let _g = lock(&self.inner.keys.write_lock);
        let mut index = self.inner.keys.read_index(provider);
        // The file goes first: a crash afterwards leaves a stale index entry, never a key that comes back.
        if slot == DEFAULT_KEY {
            self.put(provider, None)?;
        } else if valid_key_id(slot) {
            self.inner.keys.delete_slot(provider, slot)?;
        } else {
            return Ok(());
        }
        self.clear_error(provider);
        index.slots.remove(slot);
        let ids = self.stored_ids(provider, &index)?;
        let active_gone = index.active.as_deref().is_some_and(|a| a == slot || (!ids.iter().any(|i| i == a) && a != ENV_SLOT && a != SHELL_SLOT));
        if active_gone {
            index.active = ids.first().cloned();
        }
        index.slots.retain(|k, _| ids.contains(k));
        self.inner.keys.write_index(provider, &index)
    }

    /// Move stored keys saved under the wrong one of two providers that share key variables (a Vertex AI Express key,
    /// `AQ.`, saved under google-ai-studio: DECISIONS 222). The daemon runs it once at start; returns how many keys
    /// moved. A moved key keeps its label unless that names a slot the destination already has; it becomes active
    /// there only when the destination had no usable key. Never logs a value.
    pub fn rehome_misplaced_keys(&self) -> usize {
        let mut moved = 0;
        for slug in SHAPED_KEY_PROVIDERS {
            let from = ProviderId::from_slug(slug);
            let index = self.inner.keys.read_index(&from);
            let Ok(ids) = self.stored_ids(&from, &index) else { continue };
            for id in ids {
                let Ok(Some(token)) = self.load_slot(&from, &id) else { continue };
                let Some(home) = key_home(slug, &token.access_token) else { continue };
                let to = ProviderId::from_slug(home);
                let to_index = self.inner.keys.read_index(&to);
                let to_ids = self.stored_ids(&to, &to_index).unwrap_or_default();
                let there = to_ids.iter().any(|i| self.load_slot(&to, i).ok().flatten().is_some_and(|t| t.access_token == token.access_token));
                if !there {
                    let label = index
                        .slots
                        .get(&id)
                        .map(|m| m.label.clone())
                        .filter(|l| l != "Default" && key_id_from_label(l).is_none_or(|i| !to_ids.contains(&i) && i != DEFAULT_KEY));
                    if let Err(e) = self.set_key(&to, None, label.as_deref(), &token.access_token, false) {
                        tracing::warn!(from = %from, to = %to, slot = %id, "a misplaced key could not be moved: {e}");
                        continue;
                    }
                }
                if let Err(e) = self.remove_key(&from, &id) {
                    tracing::warn!(from = %from, slot = %id, "a moved key could not be removed from its old place: {e}");
                    continue;
                }
                tracing::info!(from = %from, to = %to, slot = %id, "moved a stored key to the provider it belongs to");
                moved += 1;
            }
        }
        moved
    }

    /// Make `slot` the one requests use. Refuses a slot that does not exist.
    pub fn use_key(&self, provider: &ProviderId, slot: &str) -> Result<(), AuthError> {
        let _g = lock(&self.inner.keys.write_lock);
        let mut index = self.inner.keys.read_index(provider);
        let ids = self.stored_ids(provider, &index)?;
        let known = ids.iter().any(|i| i == slot)
            || (slot == ENV_SLOT && self.env_key(provider).is_some())
            || (slot == SHELL_SLOT && self.shell_key(provider).is_some());
        if !known {
            return Err(no_slot(provider, slot));
        }
        index.active = Some(slot.to_string());
        self.inner.keys.write_index(provider, &index)
    }

    /// The credential to use for a request, honouring a pinned slot (`None`: the active one).
    pub async fn credential_slot(&self, provider: &ProviderId, slot: Option<&str>) -> Result<Credential, AuthError> {
        if crate::google_adc::is_google_cloud(provider) {
            return self.google_adc().credential().await.map(Self::google_credential);
        }
        match self.resolve(provider, slot)? {
            Some(Resolved::OAuth) => self.oauth_credential(provider).await,
            Some(Resolved::Key(p)) => {
                if let Some(id) = &p.slot {
                    self.touch_last_used(provider, id);
                }
                Ok(Credential { token: p.token, account_id: None, kind: p.kind })
            }
            None => Err(AuthError::NotSignedIn(provider.clone())),
        }
    }

    /// A pinned slot that does not exist is an error, not a silent fall back to another account's key.
    fn resolve(&self, provider: &ProviderId, pinned: Option<&str>) -> Result<Option<Resolved>, AuthError> {
        let legacy = self.cached(provider)?;
        if legacy.as_ref().is_some_and(|t| !t.is_api_key()) {
            // A subscription sign-in owns the provider: there are no key slots to choose from.
            return match pinned {
                None | Some(DEFAULT_KEY) => Ok(Some(Resolved::OAuth)),
                Some(other) => Err(no_slot(provider, other)),
            };
        }
        let index = self.inner.keys.read_index(provider);
        let ids = self.stored_ids(provider, &index)?;
        let stored = |id: &str| -> Result<Option<Resolved>, AuthError> {
            Ok(self.load_slot(provider, id)?.map(|t| Resolved::Key(Picked { token: t.access_token, kind: CredentialKind::ApiKey, slot: Some(id.to_string()) })))
        };
        let from_env = || self.env_key(provider).map(|(_, v)| Resolved::Key(Picked { token: v, kind: CredentialKind::EnvApiKey, slot: None }));
        let from_shell = || self.shell_key(provider).map(|(_, _, v)| Resolved::Key(Picked { token: v, kind: CredentialKind::ShellKey, slot: None }));
        let named = |id: &str| -> Result<Option<Resolved>, AuthError> {
            match id {
                ENV_SLOT => Ok(from_env()),
                SHELL_SLOT => Ok(from_shell()),
                _ if ids.iter().any(|i| i == id) => stored(id),
                _ => Ok(None),
            }
        };

        if let Some(id) = pinned {
            return named(id)?.map(Some).ok_or_else(|| no_slot(provider, id));
        }
        if let Some(active) = index.active.as_deref()
            && let Some(r) = named(active)?
        {
            return Ok(Some(r));
        }
        for id in &ids {
            if let Some(r) = stored(id)? {
                return Ok(Some(r));
            }
        }
        Ok(from_env().or_else(from_shell))
    }

    /// Record the use of a stored slot, at most once a minute (this runs on every request). Best effort.
    fn touch_last_used(&self, provider: &ProviderId, id: &str) {
        let now = now_ms();
        let recent = self.inner.keys.read_index(provider).slots.get(id).and_then(|m| m.last_used_ms).is_some_and(|t| now.saturating_sub(t) < LAST_USED_GRANULARITY_MS);
        if recent {
            return;
        }
        let _g = lock(&self.inner.keys.write_lock);
        let mut index = self.inner.keys.read_index(provider);
        let label = if id == DEFAULT_KEY { "Default".to_string() } else { id.to_string() };
        index.slots.entry(id.to_string()).or_insert_with(|| Meta { label, created_ms: now, last_used_ms: None }).last_used_ms = Some(now);
        if self.inner.keys.write_index(provider, &index).is_err() {
            tracing::warn!(%provider, slot = %id, "could not record the last use of a key");
        }
    }

    fn clear_error(&self, provider: &ProviderId) { self.inner.errors.lock().unwrap_or_else(|e| e.into_inner()).remove(provider); }

    /// Account line for `status_of` when the legacy file holds nothing: a stored named slot. A key in the environment
    /// or in a shell file is not a sign-in, switched on or not.
    pub(crate) fn key_status(&self, provider: &ProviderId) -> Option<String> {
        let index = self.inner.keys.read_index(provider);
        (!self.stored_ids(provider, &index).unwrap_or_default().is_empty()).then(|| "API key".into())
    }

    /// Keys of `provider` found in the process environment and in the shell files under `home`. A key whose value
    /// is already in a stored slot is reported with `saved: true`.
    pub fn detected_keys(&self, provider: &ProviderId, home: &Path) -> Vec<DetectedKey> { self.detect(provider, Some(home)) }

    fn detect(&self, provider: &ProviderId, home: Option<&Path>) -> Vec<DetectedKey> {
        let names = self.env_names(provider);
        if names.is_empty() {
            return Vec::new();
        }
        let index = self.inner.keys.read_index(provider);
        let stored: Vec<String> = self
            .stored_ids(provider, &index)
            .unwrap_or_default()
            .iter()
            .filter_map(|id| self.load_slot(provider, id).ok().flatten())
            .map(|t| t.access_token)
            .collect();
        let mut out = Vec::new();
        if self.process_env_allowed(provider) {
            let enabled = self.detected_key_enabled(provider, true);
            for var in &names {
                if let Some(v) = std::env::var(var).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty() && fits(provider, v)) {
                    out.push(DetectedKey { var: var.clone(), provider: provider.clone(), source: KeySource::Env { var: var.clone() }, hint: mask_hint(&v), saved: stored.contains(&v), enabled });
                }
            }
        }
        let shell_enabled = self.detected_key_enabled(provider, false);
        if let Some(home) = home.filter(|h| !h.as_os_str().is_empty()) {
            let found = self.inner.keys.shell_found(home, &names);
            for var in &names {
                let Some(f) = found.iter().find(|f| &f.var == var) else { continue };
                let v = f.value().trim();
                if v.is_empty() || !fits(provider, v) {
                    continue;
                }
                out.push(DetectedKey {
                    var: var.clone(),
                    provider: provider.clone(),
                    source: KeySource::ShellRc { var: var.clone(), file: f.file.clone() },
                    hint: mask_hint(v),
                    saved: stored.iter().any(|s| s == v),
                    enabled: shell_enabled,
                });
            }
        }
        out
    }
}

/// Does `key` belong to `provider` by its shape? Only Google's two providers share variables with different keys
/// ([`key_fits`]): a key found under a shared name is shown and used only where it fits.
fn fits(provider: &ProviderId, key: &str) -> bool { provider.catalog_slug().is_none_or(|s| key_fits(s, key)) }

/// The slot a request uses without a pin, for display.
fn effective_active(index: &Index, ids: &[String], env: bool, shell: bool) -> Option<KeyId> {
    if let Some(a) = index.active.as_deref() {
        let ok = ids.iter().any(|i| i == a) || (a == ENV_SLOT && env) || (a == SHELL_SLOT && shell);
        if ok {
            return Some(a.to_string());
        }
    }
    ids.first().cloned().or_else(|| env.then(|| ENV_SLOT.to_string())).or_else(|| shell.then(|| SHELL_SLOT.to_string()))
}
