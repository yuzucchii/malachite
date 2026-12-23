//! API keys per provider (docs/specs/providers.md §6): several named keys per provider, one of them active,
//! detected keys from the environment and the user's shell files, and the state the Providers page shows.
//!
//! A key's value never appears in any of these types: only a [`mask_hint`] (the last four characters) does.
//! Keys travel in exactly one direction, client to daemon, in [`crate::Request::SetKey`].

use crate::Millis;
use crate::model::ProviderId;
use crate::providers::{ProviderEntry, ProviderKind};
use serde::{Deserialize, Serialize};

/// Name of a key slot of one provider: `[a-z0-9][a-z0-9-]{0,31}`. The first key of a provider is [`DEFAULT_KEY`].
pub type KeyId = String;

pub const DEFAULT_KEY: &str = "default";

pub fn valid_key_id(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 32
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// Does an environment variable of this name usually hold a credential? The one rule for what the commands and programs
/// agents start do not inherit; each caller adds its own exceptions (Claude Code keeps `ANTHROPIC_…`).
pub fn is_credential_env(name: &str) -> bool {
    const WHOLE: [&str; 9] =
        ["TOKEN", "API_KEY", "APIKEY", "SECRET", "PASSWORD", "PASSWD", "PASSPHRASE", "PGPASSWORD", "MYSQL_PWD"];
    const ENDS: [&str; 15] = [
        "_TOKEN", "_AUTHTOKEN", "__AUTH", "_API_KEY", "_APIKEY", "_SECRET", "_SECRET_KEY", "_ACCESS_KEY", "_ACCESS_KEY_ID",
        "_PRIVATE_KEY", "_PASSWORD", "_PASSWD", "_PASSPHRASE", "_CREDENTIALS", "_PAT",
    ];
    let n = name.to_ascii_uppercase();
    WHOLE.contains(&n.as_str()) || ENDS.iter().any(|e| n.ends_with(e))
}

/// A slot name derived from a label ("Work account" -> "work-account"); `None` when nothing usable is left.
pub fn key_id_from_label(label: &str) -> Option<KeyId> {
    let mut out = String::new();
    for ch in label.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-');
    let out: String = out.chars().take(32).collect();
    valid_key_id(&out).then_some(out)
}

/// The last four characters of a key, for recognising it ("…3f9a"). Keys shorter than 12 characters show nothing
/// of themselves: a short secret is mostly its own suffix.
pub fn mask_hint(key: &str) -> String {
    let k = key.trim();
    let n = k.chars().count();
    if n < 12 {
        return "…".into();
    }
    let tail: String = k.chars().skip(n - 4).collect();
    format!("…{tail}")
}

/// Where a key comes from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum KeySource {
    /// Stored by Malachite (a file under the data directory, mode 0600).
    Stored,
    /// The daemon's own environment variable.
    Env { var: String },
    /// A literal `export VAR="..."` line in one of the user's shell files, found by [`crate::Request::ListProviders`].
    ShellRc { var: String, file: String },
}

/// Result of testing a key against its provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyCheck {
    pub ok: bool,
    /// One line for the user ("Key accepted", "401: the provider rejected this key").
    pub message: String,
    pub checked_ms: Millis,
    /// Extra facts when the provider gives them ("$4.10 of credit left", "1,482 credits left").
    #[serde(default)]
    pub detail: Option<String>,
}

/// How "Turn on the Vertex AI API" ended (`Request::EnableProviderApi`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiEnableOutcome {
    /// Turned on now.
    Done,
    /// It was on already.
    AlreadyOn,
    /// The account may not turn APIs on in the project (it needs `roles/serviceusage.serviceUsageAdmin`).
    PermissionDenied,
    /// The project has no billing account; `link` opens the billing page.
    BillingNeeded,
    /// No Google sign-in (or it was refused).
    NotSignedIn,
    /// Google was still working on it when Malachite stopped waiting.
    StillWorking,
    /// Anything else, in `message`.
    Failed,
}

/// The answer to `Request::EnableProviderApi`: a sentence for the owner and, when there is a next step on Google's
/// side, the page that takes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiEnable {
    pub outcome: ApiEnableOutcome,
    pub message: String,
    /// The service (`aiplatform.googleapis.com`) and the project it was asked for.
    pub service: String,
    pub project: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

impl ApiEnable {
    /// The API is on (now or already).
    pub fn is_on(&self) -> bool { matches!(self.outcome, ApiEnableOutcome::Done | ApiEnableOutcome::AlreadyOn) }
}

/// The service and project of an "API is off" sentence (the providers' 403 text carries the console link
/// `https://console.cloud.google.com/apis/library/<service>?project=<project>`), so a surface can offer "Turn it on".
/// `None` for any other text.
pub fn disabled_api_in(message: &str) -> Option<(String, String)> {
    if !message.contains(" is off in project ") {
        return None;
    }
    let rest = message.split("https://console.cloud.google.com/apis/library/").nth(1)?;
    let (service, query) = rest.split_once("?project=")?;
    let project: String = query.chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | ':' | '%')).collect();
    let project = project.replace("%3A", ":").replace("%3a", ":");
    let ok = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | ':'));
    (ok(service) && ok(&project)).then(|| (service.to_string(), project.trim_end_matches('.').to_string()))
}

/// One stored or detected key, without its value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeySlot {
    pub id: KeyId,
    pub label: String,
    pub source: KeySource,
    /// [`mask_hint`] of the value.
    pub hint: String,
    #[serde(default)]
    pub created_ms: Millis,
    #[serde(default)]
    pub last_used_ms: Option<Millis>,
    #[serde(default)]
    pub last_check: Option<KeyCheck>,
}

/// A key found outside Malachite's own store that could be used or saved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedKey {
    /// The variable it was found in (`OPEN_ROUTER_API_KEY`).
    pub var: String,
    pub provider: ProviderId,
    pub source: KeySource,
    pub hint: String,
    /// Already copied into the store (a slot with this value exists).
    #[serde(default)]
    pub saved: bool,
    /// Requests use it right now. Off for a provider the person did not switch on (only [`AUTO_SHELL_KEYS`] start on):
    /// a key that happens to be exported in a shell file is not a sign-in and is not used behind the person's back.
    #[serde(default)]
    pub enabled: bool,
}

/// Providers whose shell-file key is used without being switched on: the ones the owner asked for (Google: DECISIONS
/// 222; a Google key is only ever shown on the provider its shape names, [`key_fits`]).
pub const AUTO_SHELL_KEYS: &[&str] = &["openrouter", "brave-search", "firecrawl", "google-vertex", "google-ai-studio"];

/// Providers that share key variables (`GEMINI_API_KEY`, `GOOGLE_API_KEY`) but take different keys: a Vertex AI
/// Express key starts with `AQ.`, a Gemini API (AI Studio) key with `AIza`.
const VERTEX: &str = "google-vertex";
const AI_STUDIO: &str = "google-ai-studio";

/// Does `key` belong to the catalog provider `slug`? Only a few providers share variable names with another one whose
/// keys look different; for every other provider any key fits. A key found in the environment or a shell file is
/// shown and used only on the provider it fits (DECISIONS 222). Looks at the first characters only.
pub fn key_fits(slug: &str, key: &str) -> bool {
    let vertex_key = key.trim_start().starts_with("AQ.");
    match slug {
        VERTEX => vertex_key,
        AI_STUDIO => !vertex_key,
        _ => true,
    }
}

/// The provider a stored key of `slug` belongs to instead, when its shape says it is another one's (`None`: it is
/// where it belongs). Used once at start to move a Vertex key that was saved under AI Studio.
pub fn key_home(slug: &str, key: &str) -> Option<&'static str> {
    match slug {
        VERTEX if !key_fits(VERTEX, key) => Some(AI_STUDIO),
        AI_STUDIO if !key_fits(AI_STUDIO, key) => Some(VERTEX),
        _ => None,
    }
}

/// Catalog providers with a key-shape rule ([`key_fits`]).
pub const SHAPED_KEY_PROVIDERS: &[&str] = &[AI_STUDIO, VERTEX];

/// A signed-in account (OAuth), as opposed to a key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignIn {
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub expires_ms: Option<Millis>,
}

/// Everything about one provider's keys.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderKeys {
    /// Stored slots plus environment-backed ones, in the order shown.
    #[serde(default)]
    pub slots: Vec<KeySlot>,
    /// The slot requests use unless an agent pins another.
    #[serde(default)]
    pub active: Option<KeyId>,
    /// Another API root (self-hosted Firecrawl, an Azure resource, a proxy).
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub detected: Vec<DetectedKey>,
    /// The provider documents a sign-in Malachite can do (`ProviderEntry::oauth`): the page offers "Sign in" first.
    #[serde(default)]
    pub signin_available: bool,
    /// Signed in (preferred over every key).
    #[serde(default)]
    pub signed_in: Option<SignIn>,
}

impl ProviderKeys {
    pub fn has_key(&self) -> bool { !self.slots.is_empty() }
    pub fn active_slot(&self) -> Option<&KeySlot> {
        let id = self.active.as_deref()?;
        self.slots.iter().find(|s| s.id == id).or_else(|| self.slots.first())
    }
}

/// How requests to a provider flow right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reach {
    /// Straight to the provider's own API with its key.
    Direct,
    /// Through OpenRouter only (no key of its own, or no direct API).
    Gateway,
    /// ChatGPT sign-in.
    Subscription,
    /// The `claude` CLI.
    Cli,
    /// A user-defined endpoint.
    Custom,
    /// Nothing is configured.
    Unavailable,
}

/// What the Providers page shows for one provider.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderState {
    pub id: ProviderId,
    pub name: String,
    pub kind: ProviderKind,
    /// The catalog row; `None` for the ChatGPT sign-in, the claude CLI and custom endpoints.
    #[serde(default)]
    pub entry: Option<ProviderEntry>,
    #[serde(default)]
    pub keys: ProviderKeys,
    pub reach: Reach,
    /// Models known for it (live list when a key is set, the OpenRouter catalog otherwise).
    #[serde(default)]
    pub models: Option<u32>,
    /// One line of context ("Reached through OpenRouter: this provider has no API of its own that we know of").
    #[serde(default)]
    pub note: Option<String>,
}

/// What [`crate::Request::ImportDetectedKeys`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportReport {
    pub imported: Vec<(ProviderId, KeyId)>,
    /// Variables that were not imported, with the reason.
    pub skipped: Vec<(String, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogSource {
    /// The snapshot compiled into the binary.
    Snapshot,
    /// A file the daemon fetched earlier.
    Cache,
    /// Fetched just now.
    Live,
}

/// State of the provider/model catalog (the OpenRouter lists).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogStatus {
    pub providers: u32,
    pub models: u32,
    pub source: CatalogSource,
    #[serde(default)]
    pub fetched_ms: Option<Millis>,
    #[serde(default)]
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variables_that_hold_credentials_are_known_by_name() {
        for n in [
            "OPENAI_API_KEY", "GITHUB_TOKEN", "TOKEN", "api_key", "PASSWORD", "PGPASSWORD", "GITLAB_PAT", "DB_PASSWD", "DEPLOY_PRIVATE_KEY",
            "GOOGLE_APPLICATION_CREDENTIALS", "SIGNING_PASSPHRASE", "npm_config__authToken", "AWS_ACCESS_KEY_ID", "AWS_SESSION_TOKEN",
        ] {
            assert!(is_credential_env(n), "{n}");
        }
        for n in ["PATH", "HOME", "CARGO_HOME", "LANG", "TOKENIZERS_PARALLELISM", "XPAT", "GIT_AUTHOR_NAME", "MLC_HOME"] {
            assert!(!is_credential_env(n), "{n}");
        }
    }

    #[test]
    fn a_hint_never_shows_more_than_the_last_four_and_nothing_of_a_short_key() {
        assert_eq!(mask_hint("sk-or-v1-0123456789abcdef"), "…cdef");
        assert_eq!(mask_hint("short"), "…");
        assert_eq!(mask_hint("  sk-or-v1-0123456789abcdef \n"), "…cdef");
    }

    #[test]
    fn an_api_is_off_sentence_names_its_service_and_project() {
        let m = "The Vertex AI API is off in project my-proj-1. Turn it on: https://console.cloud.google.com/apis/library/aiplatform.googleapis.com?project=my-proj-1";
        assert_eq!(disabled_api_in(m), Some(("aiplatform.googleapis.com".into(), "my-proj-1".into())));
        let scoped = "The Vertex AI API is off in project example.com:p. Turn it on: https://console.cloud.google.com/apis/library/aiplatform.googleapis.com?project=example.com%3Ap";
        assert_eq!(disabled_api_in(scoped), Some(("aiplatform.googleapis.com".into(), "example.com:p".into())));
        assert_eq!(disabled_api_in("Billing is off for project p."), None);
        assert_eq!(disabled_api_in("x is off in project p. https://console.cloud.google.com/apis/library/a b?project=p"), None);
        let e = ApiEnable { outcome: ApiEnableOutcome::AlreadyOn, message: "on".into(), service: "s".into(), project: "p".into(), link: None };
        assert!(e.is_on());
        let v = serde_json::to_value(&e).unwrap();
        assert_eq!(v["outcome"], "already_on");
        assert!(v.get("link").is_none());
    }

    #[test]
    fn slot_names_come_from_labels_and_stay_valid() {
        assert_eq!(key_id_from_label("Work account").as_deref(), Some("work-account"));
        assert_eq!(key_id_from_label("  ¡¡¡ ").as_deref(), None);
        assert_eq!(key_id_from_label("A  b--c").as_deref(), Some("a-b-c"));
        assert!(valid_key_id(DEFAULT_KEY));
        assert!(!valid_key_id("Default") && !valid_key_id("-x") && !valid_key_id(""));
        assert!(key_id_from_label(&"x".repeat(80)).is_some_and(|k| k.len() == 32));
    }

    #[test]
    fn a_google_key_belongs_to_the_provider_its_shape_names() {
        // Made-up values of the two shapes (never a real key in a test).
        let (vertex, studio) = ("AQ.Ab8RN6_made_up_value_for_tests", "AIzaSyMadeUpValueForTests0123456789");
        assert!(key_fits("google-vertex", vertex) && !key_fits("google-vertex", studio));
        assert!(key_fits("google-ai-studio", studio) && !key_fits("google-ai-studio", vertex));
        assert!(key_fits("openrouter", vertex) && key_fits("groq", studio), "no rule elsewhere");
        assert_eq!(key_home("google-ai-studio", vertex), Some("google-vertex"));
        assert_eq!(key_home("google-vertex", studio), Some("google-ai-studio"));
        assert_eq!(key_home("google-vertex", vertex), None);
        assert_eq!(key_home("openrouter", vertex), None);
        for slug in SHAPED_KEY_PROVIDERS {
            assert!(AUTO_SHELL_KEYS.contains(slug), "{slug}: its shell key is used without a switch");
            assert!(crate::providers::find(slug).is_some(), "{slug} is a catalog row");
        }
    }
}
