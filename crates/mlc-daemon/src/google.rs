//! `hosted:google-cloud` in the daemon: Gemini on Vertex AI with the person's Google sign-in (docs/specs/gemini.md §5).
//!
//! The sign-in itself (finding the ADC file, refreshing tokens) is `mlc_auth::google_adc`; the requests are
//! `mlc_providers::gemini`. What lives here:
//!
//! * the row's settings (`providers.google-cloud.project|location|fallback_location|base_url`) handed to the auth
//!   manager, and their shape checked when they are set;
//! * whether the backend should exist (signed in, no network), and the re-check: on every registry rebuild (a
//!   `ProviderChanged`), on `ListProviders`, and every 5 minutes, since the ADC file can appear after a login;
//! * the words shown for the row (status line, refusal of keys);
//! * "Turn on the Vertex AI API for me" (`EnableProviderApi`, gemini.md §17), run only when the owner asks.

use crate::core::Core;
use mlc_auth::AuthManager;
use mlc_protocol::tuning::settings;
use mlc_protocol::{AuthState, ProviderId};
use std::sync::{Arc, Weak};
use std::time::Duration;

/// The slug of the signed-in Google row.
pub(crate) const SLUG: &str = mlc_protocol::providers::GOOGLE_CLOUD;

/// How often the daemon looks whether the sign-in appeared or went away.
pub(crate) const RECHECK_EVERY: Duration = Duration::from_secs(5 * 60);

/// What a signed-out row says to do.
pub(crate) const SIGN_IN_HINT: &str = "Sign in with `agents-cli login -i` or `gcloud auth application-default login`.";

/// `hosted:google-cloud`.
pub(crate) fn provider() -> ProviderId { ProviderId::Hosted(SLUG.into()) }

pub(crate) fn is_google_cloud(p: &ProviderId) -> bool { matches!(p, ProviderId::Hosted(s) if s == SLUG) }

/// Signed in now (a readable `authorized_user` file and a project). No network.
pub(crate) fn signed_in(auth: &AuthManager) -> bool { matches!(auth.google_adc().status(), AuthState::SignedIn { .. }) }

/// The setting's short name (`project`) when `key` is one of the row's settings other than `base_url` (which the
/// generic base-URL handling already covers).
fn short_name(key: &str) -> Option<&str> {
    let rest = key.strip_prefix("providers.")?.strip_prefix(SLUG)?.strip_prefix('.')?;
    settings::GOOGLE_CLOUD_KEYS.contains(&rest).then_some(rest)
}

/// Is `key` a setting of the Google row whose change must rebuild the registry and be announced?
pub(crate) fn is_setting(key: &str) -> bool { short_name(key).is_some() }

/// The auth manager reads the row's settings (`project`, `location`, …) through the settings table.
pub(crate) fn install_settings(auth: &AuthManager, store: &mlc_store::Store) {
    let store = store.clone();
    auth.google_adc().set_settings(Some(Arc::new(move |name: &str| {
        match store.get_setting(&settings::provider_config(SLUG, name)) {
            Ok(Some(serde_json::Value::String(s))) => Some(s),
            _ => None,
        }
    })));
}

/// A Google Cloud project id: 6 to 30 lowercase letters, digits and hyphens, starting with a letter, not ending with a
/// hyphen; an older domain-scoped id (`example.com:proj`) is accepted too.
fn valid_project(p: &str) -> bool {
    let id = p.rsplit_once(':').map_or(p, |(domain, id)| if domain.is_empty() || !domain.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '.')) { "" } else { id });
    (6..=30).contains(&id.len())
        && id.starts_with(|c: char| c.is_ascii_lowercase())
        && !id.ends_with('-')
        && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// `global` or a region such as `us-central1` / `europe-west4`.
fn valid_location(l: &str) -> bool {
    l == "global"
        || (l.len() <= 40
            && l.starts_with(|c: char| c.is_ascii_lowercase())
            && l.ends_with(|c: char| c.is_ascii_digit())
            && l.contains('-')
            && l.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'))
}

/// Refuses a value of the row's settings that would not be read as meant. A null or empty string clears it.
pub(crate) fn check_setting(key: &str, value: &serde_json::Value) -> Result<(), String> {
    let Some(name) = short_name(key) else { return Ok(()) };
    let s = match value {
        serde_json::Value::Null => return Ok(()),
        serde_json::Value::String(s) if s.trim().is_empty() => return Ok(()),
        serde_json::Value::String(s) => s.trim(),
        _ => return Err(format!("{key} is a string")),
    };
    match name {
        "project" if !valid_project(s) => Err(format!("`{}` is not a Google Cloud project id (lowercase letters, digits and hyphens).", clip(s))),
        "location" if !valid_location(s) => Err(format!("`{}` is not a Vertex AI location: use `global` or a region such as `us-central1`.", clip(s))),
        "fallback_location" if s == "global" || !valid_location(s) => {
            Err(format!("`{}` is not a region: the fallback is a region such as `us-central1`.", clip(s)))
        }
        // The base URL is checked where every provider's is (https, or http to this machine).
        _ => Ok(()),
    }
}

fn clip(s: &str) -> String { s.chars().take(64).collect() }

/// The row's line for status lists: signed in as "you@x · project p", the way to sign in, or what is wrong.
pub(crate) fn note(auth: &AuthManager) -> String {
    match auth.google_adc().status() {
        AuthState::SignedIn { account: Some(a), .. } => format!("Signed in as {a}. Requests go to Vertex AI with your Google sign-in, no key."),
        AuthState::SignedIn { .. } => "Signed in with Google. Requests go to Vertex AI with your Google sign-in, no key.".into(),
        AuthState::Error { message } => message,
        _ => format!("Gemini on Vertex AI with your Google sign-in, no key. {SIGN_IN_HINT}"),
    }
}

/// Longest wait for "test sign-in" (a token refresh and one `countTokens` call).
const TEST_TIMEOUT: Duration = Duration::from_secs(40);

/// "Test sign-in" for `TestKey` on the row: a token, then a free `countTokens` call (gemini.md §4). Never a secret in
/// the answer: the sign-in and provider code redact them.
pub(crate) async fn test_sign_in(core: &Core) -> mlc_protocol::keys::KeyCheck {
    let checked_ms = mlc_protocol::now_ms();
    let Some(entry) = mlc_protocol::providers::find(SLUG) else {
        return mlc_protocol::keys::KeyCheck { ok: false, message: "The Google Cloud row is missing from the catalog.".into(), checked_ms, detail: None };
    };
    let (ok, message) = match tokio::time::timeout(TEST_TIMEOUT, mlc_providers::gemini::test_sign_in(&core.auth, entry)).await {
        Ok(Ok(line)) => (true, line),
        Ok(Err(e)) => (false, plain(&e)),
        Err(_) => (false, "Google did not answer within 40 seconds.".into()),
    };
    mlc_protocol::keys::KeyCheck { ok, message, checked_ms, detail: None }
}

/// An error's own sentence, without the variant's prefix where it has one.
fn plain(e: &mlc_llm::LlmError) -> String {
    use mlc_llm::LlmError as E;
    match e {
        E::Unauthorized(m) | E::Other(m) | E::RateLimited { message: m, .. } => m.clone(),
        other => other.to_string(),
    }
}

/// `EnableProviderApi`: the owner asked to turn the Vertex AI API on with their own sign-in (gemini.md §17). Not a
/// tool: no agent can reach it (the CLI refuses inside an agent and `mlc-policy` denies the command). When the API is
/// on, the row is rebuilt and announced so its model list and status follow.
pub(crate) async fn enable_api(core: &Arc<Core>, which: ProviderId) -> crate::core::RpcResult<mlc_protocol::Response> {
    if !is_google_cloud(&which) && !crate::adk::is_adk(&which) {
        return Err(mlc_protocol::RpcError::bad_request(format!(
            "{which} has no Google API to turn on: only {SLUG} (the Google sign-in) and the ADK agents that use it do."
        )));
    }
    // Vertex itself answers first: when it does, the API is on, whatever Service Usage would say (that API can be
    // off, or not readable by the owner's account, in a project where Vertex AI is on).
    let probe = test_sign_in(core).await;
    let answer = if probe.ok {
        let project = core.auth.google_adc().credential().await.map(|c| c.project).unwrap_or_default();
        mlc_protocol::keys::ApiEnable {
            outcome: mlc_protocol::keys::ApiEnableOutcome::AlreadyOn,
            message: format!("The Vertex AI API is already on in project {project}: Vertex answered."),
            service: "aiplatform.googleapis.com".into(),
            project,
            link: None,
        }
    } else {
        mlc_providers::gemini::service_usage::enable_vertex_api(&core.auth, Default::default()).await
    };
    tracing::info!(outcome = ?answer.outcome, project = %answer.project, "the owner asked to turn the Vertex AI API on");
    if answer.is_on() {
        crate::providers::changed(core, &provider()).await;
    }
    Ok(mlc_protocol::Response::ApiEnabled(answer))
}

/// Does the registry disagree with the sign-in (a backend while signed out, or none while signed in)?
pub(crate) fn out_of_date(core: &Core) -> bool { core.backends.read().contains_key(&provider()) != signed_in(&core.auth) }

/// Rebuilds the registry when it disagrees with the sign-in. `true` when it did.
pub(crate) fn recheck(core: &Core) -> bool {
    if !out_of_date(core) {
        return false;
    }
    crate::backends::reload_backends(core);
    true
}

/// Every [`RECHECK_EVERY`]: a sign-in that appeared (or went away) registers (or drops) the backend and the row is
/// announced. Called once at daemon start.
pub(crate) fn start(core: &Arc<Core>) {
    let weak = Arc::downgrade(core);
    tokio::spawn(async move { watch(weak, RECHECK_EVERY).await });
}

async fn watch(weak: Weak<Core>, every: Duration) {
    loop {
        tokio::time::sleep(every).await;
        let Some(core) = weak.upgrade() else { return };
        if core.is_shutting_down() {
            return;
        }
        if out_of_date(&core) {
            tracing::info!("the Google sign-in changed: the provider list is updated");
            crate::providers::changed(&core, &provider()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_the_rows_own_settings_are_recognised() {
        assert_eq!(short_name("providers.google-cloud.project"), Some("project"));
        assert_eq!(short_name("providers.google-cloud.fallback_location"), Some("fallback_location"));
        assert!(is_setting("providers.google-cloud.location") && is_setting("providers.google-cloud.base_url"));
        for no in ["providers.google-cloud.check.x", "providers.google-vertex.project", "providers.google-cloudx.project", "project"] {
            assert!(!is_setting(no), "{no}");
        }
    }

    #[test]
    fn settings_values_are_checked() {
        let ok = |k: &str, v: serde_json::Value| check_setting(&format!("providers.google-cloud.{k}"), &v);
        for p in ["yuzucchii-ai-12", "my-project", "example.com:my-proj"] {
            assert!(ok("project", json!(p)).is_ok(), "{p}");
        }
        for p in ["My-Project", "a b", "x", "proj-", "1project", "a;rm"] {
            assert!(ok("project", json!(p)).is_err(), "{p}");
        }
        assert!(ok("location", json!("global")).is_ok() && ok("location", json!("us-central1")).is_ok() && ok("location", json!("europe-west4")).is_ok());
        assert!(ok("location", json!("US")).is_err() && ok("location", json!("us/central1")).is_err());
        assert!(ok("fallback_location", json!("global")).is_err() && ok("fallback_location", json!("us-east5")).is_ok());
        assert!(ok("project", json!(3)).is_err());
        assert!(ok("project", serde_json::Value::Null).is_ok() && ok("project", json!("")).is_ok(), "clearing is fine");
        assert!(check_setting("providers.google-vertex.project", &json!("NOPE")).is_ok(), "not ours");
    }

    /// The watcher (every 5 minutes in mlcd; a short interval here) registers the backend when a sign-in appears,
    /// drops it when it goes away, and announces the row each time; nothing is announced while nothing changes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_watcher_follows_the_sign_in_and_announces_the_row() {
        use crate::{Daemon, DaemonConfig};
        use mlc_protocol::Event;
        let dir = tempfile::Builder::new().prefix("mlc-gwatch").tempdir().unwrap();
        let mut cfg = DaemonConfig::with_data_dir(dir.path().join("h"));
        cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
        cfg.index_watch = false;
        cfg.sandbox = false;
        cfg.allow_network = false;
        cfg.subzero = false;
        cfg.claude_binary = Some(dir.path().join("no-claude-here"));
        let daemon = Daemon::start(cfg).await.expect("daemon starts");
        let core = daemon.core.clone();
        let adc = dir.path().join("fake-adc.json");
        std::fs::write(
            &adc,
            json!({"type": "authorized_user", "client_id": "fake.apps.googleusercontent.com", "client_secret": "fake-secret-WATCH",
                   "refresh_token": "1//fake-refresh-WATCH", "quota_project_id": "demo-project-1"})
            .to_string(),
        )
        .unwrap();
        let home = dir.path().join("mlc-home").display().to_string();
        let sign_in = |file: Option<std::path::PathBuf>| {
            let home = home.clone();
            core.auth.google_adc().set_env(Some(Arc::new(move |k: &str| match k {
                "MLC_HOME" => Some(home.clone()),
                // Nothing listens there: a token refresh fails at once, nothing goes to Google.
                "MLC_GOOGLE_TOKEN_URL" => Some("http://127.0.0.1:9/token".into()),
                "MLC_GOOGLE_ADC" => file.as_ref().map(|p| p.display().to_string()),
                _ => None,
            })));
        };
        sign_in(None);
        crate::backends::reload_backends(&core);
        assert!(!core.backends.read().contains_key(&provider()) && !out_of_date(&core));

        let mut events = core.bus.subscribe();
        tokio::spawn(watch(Arc::downgrade(&core), Duration::from_millis(40)));
        // The row's ProviderChanged events within `wait` (building the row's state may take a moment).
        async fn announced(events: &mut tokio::sync::broadcast::Receiver<Event>, wait: Duration) -> usize {
            let mut n = 0;
            let end = tokio::time::Instant::now() + wait;
            while let Ok(Ok(e)) = tokio::time::timeout_at(end, events.recv()).await {
                if matches!(&e, Event::ProviderChanged(st) if is_google_cloud(&st.id)) {
                    n += 1;
                }
            }
            n
        }
        let until = |want: bool| {
            let core = core.clone();
            async move {
                let started = std::time::Instant::now();
                while core.backends.read().contains_key(&provider()) != want {
                    assert!(started.elapsed() < Duration::from_secs(10), "the watcher did not follow the sign-in (want {want})");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        };

        // Nothing changes: nothing is announced.
        assert_eq!(announced(&mut events, Duration::from_millis(200)).await, 0);
        // A sign-in appears (`agents-cli login` wrote the file): registered and announced.
        sign_in(Some(adc.clone()));
        until(true).await;
        assert_eq!(announced(&mut events, Duration::from_secs(4)).await, 1, "announced once");
        // It goes away: dropped and announced again.
        sign_in(None);
        until(false).await;
        assert_eq!(announced(&mut events, Duration::from_secs(4)).await, 1);
        drop(daemon);
    }
}
