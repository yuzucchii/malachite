//! Google sign-in through Application Default Credentials (docs/specs/gemini.md §3). **Owner: package P2 (auth).**
//!
//! The person signs in with `agents-cli login -i` or `gcloud auth application-default login`, which writes an
//! `authorized_user` ADC file. This module finds that file ([`AdcSource::resolve`], the one place that decides),
//! reads it, and trades its refresh token for short-lived access tokens at Google's token endpoint. Tokens live in
//! memory only. Malachite never writes, copies or logs the file or anything secret from it (G5): [`AdcFile`],
//! [`AccessToken`] and [`GoogleCredential`] print `<redacted>` for every secret, and every error from the token
//! endpoint is passed through [`redact`] with the refresh token, the client secret and the access token.
//!
//! Tests never see the developer's real sign-in: with `MLC_HOME` set (to anything but the user's own data
//! directory) and `MLC_SHELL_HOME` unset, only `MLC_GOOGLE_ADC` is honoured, and the token URL can be pointed at a
//! fake endpoint with `MLC_GOOGLE_TOKEN_URL` (honoured only under `MLC_HOME`, G6).

use crate::manager::AuthManager;
use crate::shellenv::{self, Found};
use crate::{AuthError, pkce};
use mlc_protocol::{AuthState, Millis, ProviderId, now_ms};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The catalog slug of the signed-in Google row (`hosted:google-cloud`).
pub const GOOGLE_CLOUD: &str = "google-cloud";
/// Google's OAuth token endpoint.
pub const DEFAULT_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
/// The only universe Malachite talks to in v1.
pub const UNIVERSE_DOMAIN: &str = "googleapis.com";
/// Where gcloud and agents-cli write the sign-in, below the home directory.
pub const WELL_KNOWN_FILE: &str = ".config/gcloud/application_default_credentials.json";
/// Explicit ADC file (always honoured; tests use it with a fake file).
pub const ENV_ADC_OVERRIDE: &str = "MLC_GOOGLE_ADC";
/// Token endpoint override (only under `MLC_HOME`).
pub const ENV_TOKEN_URL: &str = "MLC_GOOGLE_TOKEN_URL";
/// Google's Service Usage API (turning the Vertex AI API on for the owner).
pub const DEFAULT_SERVICE_USAGE_URL: &str = "https://serviceusage.googleapis.com/v1";
/// Test override of the Service Usage root, honoured only under `MLC_HOME` (like [`ENV_TOKEN_URL`]).
pub const ENV_SERVICE_USAGE_URL: &str = "MLC_GOOGLE_SERVICE_USAGE_URL";
pub const ENV_CREDENTIALS: &str = "GOOGLE_APPLICATION_CREDENTIALS";
pub const ENV_PROJECT: &str = "GOOGLE_CLOUD_PROJECT";
pub const ENV_LOCATION: &str = "GOOGLE_CLOUD_LOCATION";

/// The command that signs a person in, shown to copy.
pub const SIGN_IN_COMMAND: &str = "agents-cli login -i";
/// Why `SetKey` on the row is refused.
pub const SET_KEY_REFUSED: &str =
    "Google Cloud uses your Google sign-in, not a key. Run `agents-cli login -i` or `gcloud auth application-default login`.";
/// The state after Google refused the refresh token and the file did not change.
pub const EXPIRED: &str = "Signed out: your Google sign-in expired. Run `agents-cli login -i` again.";
/// The state when no project can be found.
pub const NO_PROJECT: &str = "No Google Cloud project. Set one with `mlc providers set google-cloud project <id>`, or run `gcloud auth application-default set-quota-project <id>`.";

/// The ADC file may be at most this big.
const MAX_ADC_BYTES: u64 = 64 * 1024;
const TOKEN_TIMEOUT: Duration = Duration::from_secs(15);
/// Access tokens without `expires_in` are assumed to live this long (Google's default).
const DEFAULT_EXPIRES_SECS: u64 = 3600;
/// How long one read of the shell files is reused.
const SHELL_CACHE_TTL: Duration = Duration::from_secs(5);
/// Variables looked up in the shell files.
const SHELL_VARS: [&str; 3] = [ENV_CREDENTIALS, ENV_PROJECT, ENV_LOCATION];

/// Is `provider` the signed-in Google row?
pub fn is_google_cloud(provider: &ProviderId) -> bool { matches!(provider, ProviderId::Hosted(s) if s == GOOGLE_CLOUD) }

/// `hosted:google-cloud`.
pub fn provider() -> ProviderId { ProviderId::Hosted(GOOGLE_CLOUD.into()) }

/// How environment variables are looked up (the process environment by default; tests pass a map).
pub type EnvLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
/// The daemon's settings for the row, by short name (`project`). `None`: not set.
pub type SettingLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Replaces every non-empty secret in `text` with `…`.
pub fn redact(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for s in secrets {
        if !s.is_empty() {
            out = out.replace(s, "…");
        }
    }
    out
}

// ───────────────────────────── where the file is ─────────────────────────────

/// Which rule found the ADC file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdcOrigin {
    /// `MLC_GOOGLE_ADC`.
    Override,
    /// `GOOGLE_APPLICATION_CREDENTIALS` in the daemon's environment.
    Env,
    /// `GOOGLE_APPLICATION_CREDENTIALS` as a literal export in a shell file (`~/.zshrc`).
    ShellFile(String),
    /// `<home>/.config/gcloud/application_default_credentials.json`.
    WellKnown,
}

/// The ADC file to use and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdcSource {
    pub path: PathBuf,
    pub origin: AdcOrigin,
}

impl AdcSource {
    /// The one place that decides where the sign-in comes from (G3): `MLC_GOOGLE_ADC`; nothing more in a sandbox
    /// (`MLC_HOME` set to a non-default data dir and `MLC_SHELL_HOME` unset); `GOOGLE_APPLICATION_CREDENTIALS` from
    /// the environment, then from the shell files under `shell_home`; then the gcloud well-known file under
    /// `shell_home` when it exists.
    pub fn resolve(env: &dyn Fn(&str) -> Option<String>, shell_home: Option<&Path>) -> Option<AdcSource> {
        Self::resolve_with(env, shell_home, &|home: &Path| shellenv::scan(home, &[ENV_CREDENTIALS.to_string()]))
    }

    fn resolve_with(env: &dyn Fn(&str) -> Option<String>, shell_home: Option<&Path>, scan: &dyn Fn(&Path) -> Vec<Found>) -> Option<AdcSource> {
        let get = |k: &str| env(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        if let Some(p) = get(ENV_ADC_OVERRIDE) {
            return Some(AdcSource { path: expand_home(&p, shell_home), origin: AdcOrigin::Override });
        }
        if is_sandbox(env) {
            return None;
        }
        if let Some(p) = get(ENV_CREDENTIALS) {
            return Some(AdcSource { path: expand_home(&p, shell_home), origin: AdcOrigin::Env });
        }
        let home = shell_home?;
        if let Some(f) = scan(home).into_iter().find(|f| f.var == ENV_CREDENTIALS && !f.value().trim().is_empty()) {
            return Some(AdcSource { path: expand_home(f.value().trim(), Some(home)), origin: AdcOrigin::ShellFile(f.file.clone()) });
        }
        let well_known = home.join(WELL_KNOWN_FILE);
        std::fs::symlink_metadata(&well_known).is_ok().then_some(AdcSource { path: well_known, origin: AdcOrigin::WellKnown })
    }
}

/// `~/x` and `$HOME/x` against the home directory; other paths unchanged.
fn expand_home(p: &str, home: Option<&Path>) -> PathBuf {
    if let Some(home) = home {
        for prefix in ["~/", "$HOME/", "${HOME}/"] {
            if let Some(rest) = p.strip_prefix(prefix) {
                return home.join(rest);
            }
        }
    }
    PathBuf::from(p)
}

/// A test or scratch daemon: `MLC_HOME` names something other than the user's own data dir and no
/// `MLC_SHELL_HOME` opts in. Mirrors the shell-file rule of DECISIONS 202.
fn is_sandbox(env: &dyn Fn(&str) -> Option<String>) -> bool {
    let set = |k: &str| env(k).is_some_and(|v| !v.is_empty());
    if set("MLC_SHELL_HOME") {
        return false;
    }
    let Some(mlc_home) = env("MLC_HOME").filter(|v| !v.is_empty()) else { return false };
    !is_default_data_dir(Path::new(&mlc_home), env("HOME").filter(|h| !h.is_empty()).map(PathBuf::from).as_deref())
}

fn is_default_data_dir(dir: &Path, home: Option<&Path>) -> bool {
    let Some(home) = home else { return false };
    let default = if cfg!(target_os = "macos") { home.join("Library/Application Support/malachite") } else { home.join(".local/share/malachite") };
    let norm = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.components().collect());
    norm(dir) == norm(&default)
}

// ───────────────────────────── the file ─────────────────────────────

/// The fields of an `authorized_user` ADC file that Malachite uses.
#[derive(Clone, PartialEq, Eq)]
pub struct AdcFile {
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
    pub quota_project_id: Option<String>,
    pub account: Option<String>,
    pub universe_domain: Option<String>,
}

impl std::fmt::Debug for AdcFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdcFile")
            .field("client_id", &"<redacted>")
            .field("client_secret", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("quota_project_id", &self.quota_project_id)
            .field("account", &self.account)
            .field("universe_domain", &self.universe_domain)
            .finish()
    }
}

#[derive(serde::Deserialize)]
struct RawAdc {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    client_secret: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    quota_project_id: Option<String>,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    universe_domain: Option<String>,
}

impl AdcFile {
    /// Parses the text of an ADC file. Errors never quote the file.
    pub fn parse(text: &str) -> Result<AdcFile, AuthError> {
        let raw: RawAdc = serde_json::from_str(text)
            .map_err(|e| AuthError::Config(format!("Your Google sign-in file is not valid JSON (line {}, column {}).", e.line(), e.column())))?;
        let kind = raw.kind.unwrap_or_default();
        if kind != "authorized_user" {
            let kind = if kind.is_empty() { "file without a type".to_string() } else { kind_name(&kind) };
            return Err(AuthError::Config(format!(
                "Malachite signs in with a user account. This file is a {kind}; run `gcloud auth application-default login` or `agents-cli login -i`."
            )));
        }
        let need = |v: Option<String>, name: &str| {
            v.map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AuthError::Config(format!("Your Google sign-in file has no {name}. Run `agents-cli login -i` again.")))
        };
        let universe = raw.universe_domain.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        if let Some(u) = &universe
            && u != UNIVERSE_DOMAIN
        {
            return Err(AuthError::Config(format!("Your Google sign-in is for the universe {u}; Malachite supports only {UNIVERSE_DOMAIN}.")));
        }
        Ok(AdcFile {
            client_id: need(raw.client_id, "client_id")?,
            client_secret: need(raw.client_secret, "client_secret")?,
            refresh_token: need(raw.refresh_token, "refresh_token")?,
            quota_project_id: raw.quota_project_id.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
            account: raw.account.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
            universe_domain: universe,
        })
    }
}

/// A known credential type in words; anything else as itself, cut short.
fn kind_name(kind: &str) -> String {
    match kind {
        "service_account" => "service_account (a service account key)".into(),
        "external_account" => "external_account (workload identity federation)".into(),
        "impersonated_service_account" => "impersonated_service_account".into(),
        other => {
            let clean: String = other.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').take(40).collect();
            if clean.is_empty() { "file of an unknown type".into() } else { clean }
        }
    }
}

/// Identity of a file version: (mtime ns, size, inode). A new login changes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    mtime_ns: i128,
    len: u64,
    ino: u64,
}

fn stamp_of(meta: &std::fs::Metadata) -> Stamp {
    let mtime_ns = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos() as i128);
    #[cfg(unix)]
    let ino = std::os::unix::fs::MetadataExt::ino(meta);
    #[cfg(not(unix))]
    let ino = 0;
    Stamp { mtime_ns, len: meta.len(), ino }
}

fn not_found(path: &Path) -> AuthError {
    AuthError::Config(format!("The Google sign-in file {} does not exist. Run `agents-cli login -i` or `gcloud auth application-default login`.", path.display()))
}

/// The file's stamp, following a link only when it stays inside `home`.
fn checked_stamp(path: &Path, home: Option<&Path>) -> Result<Stamp, AuthError> {
    let link = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(not_found(path)),
        Err(e) => return Err(AuthError::Io(format!("cannot read the Google sign-in file {}: {}", path.display(), e.kind()))),
    };
    if link.file_type().is_symlink() {
        let target = std::fs::canonicalize(path).map_err(|_| not_found(path))?;
        let inside = home.and_then(|h| std::fs::canonicalize(h).ok()).is_some_and(|h| target.starts_with(h));
        if !inside {
            return Err(AuthError::Config(format!("The Google sign-in file {} is a link to outside your home folder; Malachite does not follow it.", path.display())));
        }
    }
    let meta = std::fs::metadata(path).map_err(|_| not_found(path))?;
    if !meta.is_file() {
        return Err(AuthError::Config(format!("The Google sign-in file {} is not a regular file.", path.display())));
    }
    if meta.len() > MAX_ADC_BYTES {
        return Err(AuthError::Config(format!("The Google sign-in file {} is too big to be one (over 64 KiB).", path.display())));
    }
    Ok(stamp_of(&meta))
}

fn read_adc(path: &Path, home: Option<&Path>) -> Result<(Stamp, AdcFile), AuthError> {
    let stamp = checked_stamp(path, home)?;
    let mut buf = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX_ADC_BYTES + 1).read_to_end(&mut buf))
        .map_err(|e| AuthError::Io(format!("cannot read the Google sign-in file {}: {}", path.display(), e.kind())))?;
    if buf.len() as u64 > MAX_ADC_BYTES {
        return Err(AuthError::Config(format!("The Google sign-in file {} is too big to be one (over 64 KiB).", path.display())));
    }
    let text = String::from_utf8(buf).map_err(|_| AuthError::Config(format!("The Google sign-in file {} is not UTF-8 text.", path.display())))?;
    Ok((stamp, AdcFile::parse(&text)?))
}

// ───────────────────────────── tokens ─────────────────────────────

/// A short-lived access token (memory only).
#[derive(Clone, PartialEq, Eq)]
pub struct AccessToken {
    pub token: String,
    pub expires_at_ms: Millis,
}

impl std::fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccessToken").field("token", &"<redacted>").field("expires_at_ms", &self.expires_at_ms).finish()
    }
}

/// What a Vertex AI request needs.
#[derive(Clone, PartialEq, Eq)]
pub struct GoogleCredential {
    /// Bearer access token.
    pub token: String,
    /// The project in the URL.
    pub project: String,
    /// Sent as `x-goog-user-project`: the file's `quota_project_id`, else `project`.
    pub quota_project: String,
    /// Who is signed in: the email, the file's account, or "Google account".
    pub account: String,
    pub expires_at_ms: Millis,
}

impl std::fmt::Debug for GoogleCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GoogleCredential")
            .field("token", &"<redacted>")
            .field("project", &self.project)
            .field("quota_project", &self.quota_project)
            .field("account", &self.account)
            .field("expires_at_ms", &self.expires_at_ms)
            .finish()
    }
}

enum RefreshError {
    /// `invalid_grant`: the refresh token was revoked or expired.
    Grant,
    Other(AuthError),
}

#[derive(serde::Deserialize)]
struct TokenAnswer {
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    id_token: Option<String>,
}

#[derive(serde::Deserialize)]
struct TokenErrorBody {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

// ───────────────────────────── shared state ─────────────────────────────

struct Loaded {
    path: PathBuf,
    stamp: Stamp,
    adc: AdcFile,
}

#[derive(Default)]
struct State {
    loaded: Option<Loaded>,
    token: Option<AccessToken>,
    email: Option<String>,
    /// Google refused this version of this file (`invalid_grant`).
    expired: Option<(PathBuf, Stamp)>,
}

struct ShellCache {
    at: Instant,
    home: PathBuf,
    found: Vec<Found>,
}

/// One per [`AuthManager`].
pub(crate) struct Shared {
    env: Mutex<Option<EnvLookup>>,
    settings: Mutex<Option<SettingLookup>>,
    state: Mutex<State>,
    flight: tokio::sync::Mutex<()>,
    shell: Mutex<Option<ShellCache>>,
    http: reqwest::Client,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }

impl Shared {
    pub(crate) fn new() -> Self {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(TOKEN_TIMEOUT)
            .timeout(TOKEN_TIMEOUT)
            .user_agent(concat!("malachite/", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_default();
        Self {
            env: Mutex::new(None),
            settings: Mutex::new(None),
            state: Mutex::new(State::default()),
            flight: tokio::sync::Mutex::new(()),
            shell: Mutex::new(None),
            http,
        }
    }
}

/// A consistent view of the sign-in at one moment.
struct Snap {
    path: PathBuf,
    stamp: Stamp,
    adc: AdcFile,
    project: String,
    quota_project: String,
    token: Option<AccessToken>,
}

// ───────────────────────────── the handle ─────────────────────────────

/// The Google sign-in of one [`AuthManager`]. Cheap to clone.
#[derive(Clone)]
pub struct GoogleAdc {
    mgr: AuthManager,
}

impl AuthManager {
    /// The Google ADC sign-in (`hosted:google-cloud`).
    pub fn google_adc(&self) -> GoogleAdc { GoogleAdc { mgr: self.clone() } }
}

impl GoogleAdc {
    fn shared(&self) -> &Shared { &self.mgr.inner.google }

    /// Look environment variables up in `env` instead of the process environment (tests, sandboxes). Forgets
    /// everything cached.
    pub fn set_env(&self, env: Option<EnvLookup>) {
        *lock(&self.shared().env) = env;
        *lock(&self.shared().state) = State::default();
        *lock(&self.shared().shell) = None;
    }

    /// Install how the daemon's settings for the row are read (`project`, by short name).
    pub fn set_settings(&self, settings: Option<SettingLookup>) { *lock(&self.shared().settings) = settings; }

    /// One of the row's settings by short name (`location`, `fallback_location`, `base_url`), trimmed; `None` when
    /// unset or empty. Read by `mlc-providers` for the Vertex AI URL (docs/specs/gemini.md §4).
    pub fn setting(&self, name: &str) -> Option<String> {
        lock(&self.shared().settings).clone().and_then(|f| f(name)).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    }

    fn env_var(&self, key: &str) -> Option<String> {
        let custom = lock(&self.shared().env).clone();
        let v = match custom {
            Some(f) => f(key),
            None => std::env::var(key).ok(),
        };
        v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    }

    fn sandboxed(&self) -> bool { is_sandbox(&|k: &str| self.env_var(k)) }

    /// The directory whose shell files and `.config/gcloud` are read; `None` in a sandbox.
    fn home(&self) -> Option<PathBuf> {
        if self.sandboxed() {
            return None;
        }
        if lock(&self.shared().env).is_none() {
            return self.mgr.shell_home();
        }
        self.env_var("MLC_SHELL_HOME").or_else(|| self.env_var("HOME")).map(PathBuf::from)
    }

    fn shell_found(&self, home: &Path) -> Vec<Found> {
        let mut cache = lock(&self.shared().shell);
        if let Some(c) = cache.as_ref()
            && c.home == home
            && c.at.elapsed() < SHELL_CACHE_TTL
        {
            return c.found.clone();
        }
        let wanted: Vec<String> = SHELL_VARS.iter().map(|s| s.to_string()).collect();
        let found = shellenv::scan(home, &wanted);
        *cache = Some(ShellCache { at: Instant::now(), home: home.to_path_buf(), found: found.clone() });
        found
    }

    /// A Google variable (`GOOGLE_CLOUD_PROJECT`, `GOOGLE_CLOUD_LOCATION`, …): the environment, then a literal
    /// export in the shell files (not in a sandbox). These are not secrets.
    pub fn google_env(&self, name: &str) -> Option<String> {
        if let Some(v) = self.env_var(name) {
            return Some(v);
        }
        if self.sandboxed() {
            return None;
        }
        let home = self.home()?;
        let found = if SHELL_VARS.contains(&name) { self.shell_found(&home) } else { shellenv::scan(&home, &[name.to_string()]) };
        found.into_iter().find(|f| f.var == name).map(|f| f.value().trim().to_string()).filter(|v| !v.is_empty())
    }

    /// Where the sign-in comes from now (G3), or `None` (signed out).
    pub fn source(&self) -> Option<AdcSource> {
        let home = self.home();
        let env = |k: &str| self.env_var(k);
        AdcSource::resolve_with(&env, home.as_deref(), &|h: &Path| self.shell_found(h))
    }

    /// The ADC file's path, for the ADK child's `GOOGLE_APPLICATION_CREDENTIALS` (§9).
    pub fn source_path(&self) -> Option<PathBuf> { self.source().map(|s| s.path) }

    /// The token endpoint: Google's, or `MLC_GOOGLE_TOKEN_URL` under `MLC_HOME` when it is https or http to this
    /// machine (G6).
    pub fn token_url(&self) -> String { self.url_override(ENV_TOKEN_URL, DEFAULT_TOKEN_URL) }

    /// The Service Usage root: Google's, or `MLC_GOOGLE_SERVICE_USAGE_URL` under `MLC_HOME` when it is https or http
    /// to this machine (tests).
    pub fn service_usage_url(&self) -> String { self.url_override(ENV_SERVICE_USAGE_URL, DEFAULT_SERVICE_USAGE_URL).trim_end_matches('/').to_string() }

    fn url_override(&self, var: &str, default: &str) -> String {
        if self.env_var("MLC_HOME").is_some()
            && let Some(u) = self.env_var(var)
        {
            if let Ok(url) = url::Url::parse(&u) {
                let local = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
                if url.scheme() == "https" || (url.scheme() == "http" && local) {
                    return u;
                }
            }
            tracing::warn!("{var} ignored: only https or http to this machine");
        }
        default.to_string()
    }

    /// The project for the URL and the quota project, by the order of §3.
    fn projects(&self, adc: &AdcFile) -> Result<(String, String), AuthError> {
        let setting = lock(&self.shared().settings).clone().and_then(|f| f("project")).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let project = setting.or_else(|| self.google_env(ENV_PROJECT)).or_else(|| adc.quota_project_id.clone()).ok_or_else(|| AuthError::Config(NO_PROJECT.into()))?;
        if !valid_project(&project) {
            return Err(AuthError::Config(format!("`{}` is not a Google Cloud project id.", project.chars().take(64).collect::<String>())));
        }
        let quota = adc.quota_project_id.clone().filter(|q| valid_project(q)).unwrap_or_else(|| project.clone());
        Ok((project, quota))
    }

    /// Reads the file when it is new or changed since the cached read; refuses a version Google already refused.
    fn snap(&self) -> Result<Snap, AuthError> {
        let src = self.source().ok_or_else(|| AuthError::NotSignedIn(provider()))?;
        let home = self.home();
        let stamp = checked_stamp(&src.path, home.as_deref())?;
        let adc = {
            let cached = {
                let st = lock(&self.shared().state);
                st.loaded.as_ref().filter(|l| l.path == src.path && l.stamp == stamp).map(|l| l.adc.clone())
            };
            match cached {
                Some(a) => a,
                None => {
                    let (stamp, adc) = read_adc(&src.path, home.as_deref())?;
                    let mut st = lock(&self.shared().state);
                    if st.loaded.as_ref().is_none_or(|l| l.adc.refresh_token != adc.refresh_token || l.adc.client_id != adc.client_id) {
                        st.token = None;
                        st.email = None;
                    }
                    st.loaded = Some(Loaded { path: src.path.clone(), stamp, adc: adc.clone() });
                    adc
                }
            }
        };
        let st = lock(&self.shared().state);
        let stamp = st.loaded.as_ref().map_or(stamp, |l| l.stamp);
        if st.expired.as_ref().is_some_and(|(p, s)| *p == src.path && *s == stamp) {
            return Err(AuthError::Unauthorized(EXPIRED.into()));
        }
        let token = st.token.clone();
        drop(st);
        let (project, quota_project) = self.projects(&adc)?;
        Ok(Snap { path: src.path, stamp, adc, project, quota_project, token })
    }

    fn label(&self, adc: &AdcFile) -> String {
        lock(&self.shared().state).email.clone().or_else(|| adc.account.clone()).unwrap_or_else(|| "Google account".into())
    }

    fn fresh(&self, t: &AccessToken) -> bool { t.expires_at_ms > now_ms().saturating_add(self.mgr.inner.skew_ms) }

    fn credential_of(&self, snap: &Snap, token: &AccessToken) -> GoogleCredential {
        GoogleCredential {
            token: token.token.clone(),
            project: snap.project.clone(),
            quota_project: snap.quota_project.clone(),
            account: self.label(&snap.adc),
            expires_at_ms: token.expires_at_ms,
        }
    }

    /// A valid access token with the project, refreshed 120 s before expiry; concurrent callers share one refresh.
    pub async fn credential(&self) -> Result<GoogleCredential, AuthError> { self.get(None).await }

    /// Drops `rejected` (Vertex answered 401 with it) and refreshes, unless another caller already replaced it.
    pub async fn force_refresh(&self, rejected: &str) -> Result<GoogleCredential, AuthError> { self.get(Some(rejected)).await }

    async fn get(&self, rejected: Option<&str>) -> Result<GoogleCredential, AuthError> {
        if rejected.is_none() {
            let snap = self.snap()?;
            if let Some(t) = snap.token.as_ref().filter(|t| self.fresh(t)) {
                return Ok(self.credential_of(&snap, t));
            }
        }
        let _flight = self.shared().flight.lock().await;
        // Re-check under the lock: another caller may have refreshed, or the file changed.
        let snap = self.snap()?;
        if let Some(t) = snap.token.as_ref().filter(|t| self.fresh(t) && rejected.is_none_or(|r| t.token != r)) {
            return Ok(self.credential_of(&snap, t));
        }
        let token = self.refresh_locked(&snap, rejected.is_some()).await?;
        let snap = Snap { token: Some(token.clone()), ..snap };
        Ok(self.credential_of(&snap, &token))
    }

    async fn refresh_locked(&self, snap: &Snap, forced: bool) -> Result<AccessToken, AuthError> {
        match self.post_refresh(&snap.adc).await {
            Ok(t) => Ok(t),
            Err(RefreshError::Grant) => {
                // A new login may have replaced the file since it was read: read it once more.
                let home = self.home();
                let reread = read_adc(&snap.path, home.as_deref());
                if let Ok((stamp, adc)) = reread
                    && (stamp != snap.stamp || adc != snap.adc)
                {
                    {
                        let mut st = lock(&self.shared().state);
                        st.loaded = Some(Loaded { path: snap.path.clone(), stamp, adc: adc.clone() });
                        st.token = None;
                        st.email = None;
                    }
                    return match self.post_refresh(&adc).await {
                        Ok(t) => Ok(t),
                        Err(RefreshError::Grant) => Err(self.mark_expired(&snap.path, stamp)),
                        Err(RefreshError::Other(e)) => Err(e),
                    };
                }
                Err(self.mark_expired(&snap.path, snap.stamp))
            }
            Err(RefreshError::Other(e)) => {
                tracing::warn!(error = %e, "Google token refresh failed");
                // Transient: keep using the old token while it is still valid (not after a 401 on it).
                match snap.token.as_ref().filter(|t| !forced && t.expires_at_ms > now_ms()) {
                    Some(t) => Ok(t.clone()),
                    None => Err(e),
                }
            }
        }
    }

    fn mark_expired(&self, path: &Path, stamp: Stamp) -> AuthError {
        let mut st = lock(&self.shared().state);
        st.expired = Some((path.to_path_buf(), stamp));
        st.token = None;
        st.email = None;
        AuthError::Unauthorized(EXPIRED.into())
    }

    /// One `refresh_token` grant at the token endpoint. Stores the answer in memory.
    async fn post_refresh(&self, adc: &AdcFile) -> Result<AccessToken, RefreshError> {
        let url = self.token_url();
        let form = [
            ("grant_type", "refresh_token"),
            ("client_id", adc.client_id.as_str()),
            ("client_secret", adc.client_secret.as_str()),
            ("refresh_token", adc.refresh_token.as_str()),
        ];
        let current = lock(&self.shared().state).token.as_ref().map(|t| t.token.clone()).unwrap_or_default();
        let secrets = [adc.refresh_token.as_str(), adc.client_secret.as_str(), current.as_str()];
        let resp = self
            .shared()
            .http
            .post(&url)
            .header("Accept", "application/json")
            .form(&form)
            .send()
            .await
            .map_err(|e| RefreshError::Other(AuthError::Transport(redact(&format!("Google token endpoint: {}", e.without_url()), &secrets))))?;
        let status = resp.status();
        let body = resp.text().await.map_err(|e| RefreshError::Other(AuthError::Transport(redact(&format!("Google token endpoint: {}", e.without_url()), &secrets))))?;
        if !status.is_success() {
            let parsed: Option<TokenErrorBody> = serde_json::from_str(&body).ok();
            if parsed.as_ref().and_then(|p| p.error.as_deref()) == Some("invalid_grant") {
                return Err(RefreshError::Grant);
            }
            let text = match parsed {
                Some(TokenErrorBody { error: Some(e), error_description }) => match error_description {
                    Some(d) => format!("{e}: {d}"),
                    None => e,
                },
                _ => body.chars().take(300).collect(),
            };
            let text = redact(&text, &secrets);
            if status.as_u16() == 401 {
                return Err(RefreshError::Other(AuthError::Unauthorized(format!("Google refused the sign-in ({text}). Run `agents-cli login -i` again."))));
            }
            return Err(RefreshError::Other(AuthError::Http { status: status.as_u16(), body: text }));
        }
        let answer: TokenAnswer = serde_json::from_str(&body).map_err(|_| RefreshError::Other(AuthError::Other("Google's token endpoint sent an answer Malachite cannot read.".into())))?;
        let token = answer.access_token.filter(|t| !t.is_empty()).ok_or_else(|| RefreshError::Other(AuthError::Other("Google's token endpoint sent no access token.".into())))?;
        let expires_at_ms = now_ms().saturating_add(answer.expires_in.unwrap_or(DEFAULT_EXPIRES_SECS).saturating_mul(1000));
        let email = answer.id_token.as_deref().and_then(pkce::jwt_claims).and_then(|c| c.get("email")?.as_str().map(str::to_string)).filter(|e| !e.is_empty());
        let access = AccessToken { token, expires_at_ms };
        {
            let mut st = lock(&self.shared().state);
            st.token = Some(access.clone());
            if email.is_some() {
                st.email = email;
            }
        }
        tracing::debug!("refreshed the Google access token");
        Ok(access)
    }

    /// The state for status lists, without network: signed in as "you@x · project p", signed out, or an error in
    /// plain words (a bad file, no project, an expired grant).
    pub fn status(&self) -> AuthState {
        match self.snap() {
            Ok(snap) => AuthState::SignedIn {
                account: Some(format!("{} · project {}", self.label(&snap.adc), snap.project)),
                expires_ms: snap.token.map(|t| t.expires_at_ms),
            },
            Err(AuthError::NotSignedIn(_)) => AuthState::SignedOut,
            Err(e) => AuthState::Error { message: status_message(&e) },
        }
    }
}

fn status_message(e: &AuthError) -> String {
    match e {
        AuthError::Config(m) | AuthError::Unauthorized(m) | AuthError::Other(m) => m.clone(),
        other => other.to_string(),
    }
}

/// Google project ids: lowercase letters, digits and hyphens, optionally `domain:` scoped.
fn valid_project(p: &str) -> bool {
    !p.is_empty() && p.len() <= 100 && p.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '.' | ':'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |k: &str| m.get(k).cloned()
    }

    #[test]
    fn resolution_order() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        std::fs::create_dir_all(home.join(".config/gcloud")).unwrap();
        std::fs::write(home.join(WELL_KNOWN_FILE), "{}").unwrap();
        let none = |_: &Path| Vec::new();

        let e = env_of(&[(ENV_ADC_OVERRIDE, "/x/adc.json"), (ENV_CREDENTIALS, "/y.json")]);
        assert_eq!(AdcSource::resolve_with(&e, Some(home), &none).unwrap().origin, AdcOrigin::Override);

        let e = env_of(&[("MLC_HOME", "/tmp/sandbox"), (ENV_CREDENTIALS, "/y.json")]);
        assert_eq!(AdcSource::resolve_with(&e, Some(home), &none), None);

        let e = env_of(&[(ENV_CREDENTIALS, "~/y.json")]);
        let s = AdcSource::resolve_with(&e, Some(home), &none).unwrap();
        assert_eq!((s.origin, s.path), (AdcOrigin::Env, home.join("y.json")));

        let e = env_of(&[]);
        assert_eq!(AdcSource::resolve_with(&e, Some(home), &none).unwrap().origin, AdcOrigin::WellKnown);
        assert_eq!(AdcSource::resolve_with(&e, None, &none), None);

        let e = env_of(&[("MLC_HOME", "/tmp/sandbox"), ("MLC_SHELL_HOME", "/h")]);
        assert_eq!(AdcSource::resolve_with(&e, Some(home), &none).unwrap().origin, AdcOrigin::WellKnown);
    }

    #[test]
    fn the_default_data_dir_is_not_a_sandbox() {
        let e = env_of(&[("MLC_HOME", "/Users/x/Library/Application Support/malachite"), ("HOME", "/Users/x")]);
        assert_eq!(is_sandbox(&e), cfg!(not(target_os = "macos")));
    }

    #[test]
    fn other_types_are_refused_without_quoting_the_file() {
        let e = AdcFile::parse(r#"{"type":"service_account","private_key":"SECRETKEY"}"#).unwrap_err().to_string();
        assert!(e.contains("Malachite signs in with a user account. This file is a service_account"), "{e}");
        assert!(!e.contains("SECRETKEY"));
        let e = AdcFile::parse(r#"{"type": "authorized_user", "refresh_token": 5 SECRET"#).unwrap_err().to_string();
        assert!(!e.contains("SECRET"), "{e}");
        let e = AdcFile::parse(r#"{"type":"authorized_user","client_id":"a","client_secret":"b","refresh_token":"c","universe_domain":"x.example"}"#).unwrap_err();
        assert!(e.to_string().contains("x.example"));
    }

    #[test]
    fn redaction() {
        assert_eq!(redact("a SECRET b TOK", &["SECRET", "", "TOK"]), "a … b …");
    }
}
