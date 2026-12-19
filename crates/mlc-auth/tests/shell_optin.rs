//! A key that merely sits in a shell file or the environment is not a sign-in and is not used behind the person's
//! back: it is listed as detected (off), used only when switched on, and never makes a provider "signed in". The
//! providers the owner asked for by name (OpenRouter, Brave Search, Firecrawl) start on. Keys the person stored, and
//! a custom endpoint's own variable, work whatever the shell says.

use mlc_auth::{AuthError, AuthManager, CredentialKind, FileTokenStore, ProviderAuthConfig};
use mlc_protocol::{AuthState, KeySource, ProviderId};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

const DEEPSEEK: &str = "sk-deepseek-0123456789abcdef-DSEK";
const OPENROUTER: &str = "sk-or-v1-0123456789abcdef0123-ORKY";
const STORED: &str = "sk-stored-0123456789abcdef-STOR";

fn deepseek() -> ProviderId { ProviderId::Hosted("deepseek".into()) }

fn zshrc(home: &Path) {
    std::fs::create_dir_all(home).unwrap();
    std::fs::write(home.join(".zshrc"), format!("export PATH=\"$PATH:/x\"\nexport DEEPSEEK_API_KEY=\"{DEEPSEEK}\"\nexport OPEN_ROUTER_API_KEY='{OPENROUTER}'\n")).unwrap();
}

/// A manager over a fake home, with providers configured the way the daemon configures them.
fn manager(tmp: &Path) -> AuthManager {
    let home = tmp.join("home");
    zshrc(&home);
    let m = AuthManager::new(
        vec![
            ProviderAuthConfig::api_key_only(deepseek(), Some("DEEPSEEK_API_KEY")),
            ProviderAuthConfig::api_key_only(ProviderId::OpenRouter, Some("OPEN_ROUTER_API_KEY")),
        ],
        Arc::new(FileTokenStore::new(tmp.join("auth"))),
    );
    m.set_shell_home(Some(home));
    // The machine running the tests may export these very variables: only the fake .zshrc counts here.
    m.set_process_env_keys(false);
    m
}

fn cred(m: &AuthManager, p: &ProviderId) -> Result<(String, CredentialKind), AuthError> {
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    rt.block_on(m.credential_slot(p, None)).map(|c| (c.token.clone(), c.kind))
}

/// What the daemon's settings table is for the hook: a map the test can change while the manager lives.
fn settings() -> (Arc<Mutex<HashMap<String, bool>>>, mlc_auth::keys::ShellKeyPolicy) {
    let map: Arc<Mutex<HashMap<String, bool>>> = Default::default();
    let m = map.clone();
    (map, Arc::new(move |name: &str| m.lock().unwrap().get(name).copied()))
}

#[test]
fn a_shell_file_key_is_listed_but_off_and_never_a_sign_in() {
    let tmp = tempfile::tempdir().unwrap();
    let m = manager(tmp.path());
    let home = tmp.path().join("home");

    // DeepSeek: seen, off, not a slot, not usable, signed out with no account text.
    let k = m.key_slots(&deepseek());
    assert_eq!(k.detected.len(), 1);
    assert!(!k.detected[0].enabled && !k.detected[0].saved);
    assert_eq!(k.detected[0].source, KeySource::ShellRc { var: "DEEPSEEK_API_KEY".into(), file: "~/.zshrc".into() });
    assert!(k.slots.is_empty() && !k.has_key() && k.active.is_none(), "{k:?}");
    assert!(!m.detected_keys(&deepseek(), &home)[0].enabled);
    assert!(matches!(cred(&m, &deepseek()), Err(AuthError::NotSignedIn(_))));
    assert_eq!(m.status_of(&deepseek()).state, AuthState::SignedOut);

    // OpenRouter is one of the providers the owner named: on, usable, and still not a sign-in.
    let k = m.key_slots(&ProviderId::OpenRouter);
    assert!(k.detected[0].enabled && k.has_key());
    assert_eq!(cred(&m, &ProviderId::OpenRouter).unwrap(), (OPENROUTER.to_string(), CredentialKind::ShellKey));
    assert_eq!(m.status_of(&ProviderId::OpenRouter).state, AuthState::SignedOut);

    // No value in anything meant for people.
    let said = format!("{:?}{:?}{:?}{:?}", m.key_slots(&deepseek()), m.key_slots(&ProviderId::OpenRouter), m.status(), cred(&m, &deepseek()).unwrap_err().to_string());
    assert!(!said.contains(DEEPSEEK) && !said.contains(OPENROUTER) && !said.contains("0123456789abcdef"), "{said}");
}

#[test]
fn the_persons_switch_wins_over_the_default_either_way_and_takes_effect_at_once() {
    let tmp = tempfile::tempdir().unwrap();
    let m = manager(tmp.path());
    let (map, policy) = settings();
    m.set_shell_key_policy(policy);

    map.lock().unwrap().insert("deepseek".into(), true);
    let k = m.key_slots(&deepseek());
    assert!(k.detected[0].enabled && k.has_key());
    assert_eq!(k.slots[0].source, KeySource::ShellRc { var: "DEEPSEEK_API_KEY".into(), file: "~/.zshrc".into() });
    assert_eq!(cred(&m, &deepseek()).unwrap().0, DEEPSEEK);
    assert_eq!(m.status_of(&deepseek()).state, AuthState::SignedOut, "switched on is still not a sign-in");

    // The owner's three can be switched off.
    map.lock().unwrap().insert("openrouter".into(), false);
    let k = m.key_slots(&ProviderId::OpenRouter);
    assert!(!k.detected[0].enabled && k.slots.is_empty());
    assert!(cred(&m, &ProviderId::OpenRouter).is_err());

    // And off again for DeepSeek.
    map.lock().unwrap().insert("deepseek".into(), false);
    assert!(m.key_slots(&deepseek()).slots.is_empty());
    assert!(cred(&m, &deepseek()).is_err());
}

#[test]
fn a_stored_key_works_whatever_the_shell_says_and_is_the_only_thing_that_signs_in() {
    let tmp = tempfile::tempdir().unwrap();
    let m = manager(tmp.path());
    let (map, policy) = settings();
    m.set_shell_key_policy(policy);
    map.lock().unwrap().insert("deepseek".into(), false);

    m.set_key(&deepseek(), None, Some("Mine"), STORED, false).unwrap();
    assert_eq!(m.status_of(&deepseek()).state, AuthState::SignedIn { account: Some("API key".into()), expires_ms: None });
    assert_eq!(cred(&m, &deepseek()).unwrap(), (STORED.to_string(), CredentialKind::ApiKey));
    // Saving a detected key is the person's act: it works for a key that is off, and enables nothing.
    assert!(!m.key_slots(&deepseek()).detected[0].enabled);
    m.set_key(&deepseek(), None, Some("From zshrc"), DEEPSEEK, false).unwrap();
    let k = m.key_slots(&deepseek());
    assert!(k.detected[0].saved && !k.detected[0].enabled);
    assert_eq!(k.slots.iter().filter(|s| s.source == KeySource::Stored).count(), 2);
    assert_eq!(k.slots.len(), 2, "the shell key still adds no slot of its own");
}

#[test]
fn a_custom_endpoints_own_variable_keeps_working_without_a_switch() {
    let tmp = tempfile::tempdir().unwrap();
    let var = "MLC_K1_TEST_CUSTOM_KEY_3C71";
    let p = ProviderId::Custom("k1-mine".into());
    let m = AuthManager::new(vec![ProviderAuthConfig::api_key_only(p.clone(), Some(var))], Arc::new(FileTokenStore::new(tmp.path())));
    m.set_shell_home(None);
    // Even where catalog keys of the environment are not looked at (a sandbox daemon).
    m.set_process_env_keys(false);
    // SAFETY: only this test uses this variable.
    unsafe { std::env::set_var(var, "custom-env-key-0123456789-CUST") };
    let k = m.key_slots(&p);
    assert!(k.detected[0].enabled && k.has_key());
    assert_eq!(cred(&m, &p).unwrap(), ("custom-env-key-0123456789-CUST".to_string(), CredentialKind::EnvApiKey));
    assert_eq!(m.status_of(&p).state, AuthState::SignedOut);
    // The person can still switch it off.
    m.set_shell_key_policy(Arc::new(|n| (n == "custom:k1-mine").then_some(false)));
    assert!(m.key_slots(&p).slots.is_empty() && !m.key_slots(&p).detected[0].enabled);
    unsafe { std::env::remove_var(var) };
}

#[test]
fn catalog_keys_in_the_process_environment_follow_the_same_rule_and_a_sandbox_ignores_them() {
    let tmp = tempfile::tempdir().unwrap();
    // A catalog variable no other test of this binary touches.
    let var = "CEREBRAS_API_KEY";
    let p = ProviderId::Hosted("cerebras".into());
    let m = AuthManager::new(vec![], Arc::new(FileTokenStore::new(tmp.path())));
    m.set_shell_home(None);
    // SAFETY: only this test uses this variable.
    let before = std::env::var_os(var);
    unsafe { std::env::set_var(var, "csk-env-0123456789abcdef-ENVK") };

    let k = m.key_slots(&p);
    assert_eq!(k.detected.len(), 1, "{k:?}");
    assert!(!k.detected[0].enabled && k.slots.is_empty(), "an exported variable is not switched on by existing");
    assert!(cred(&m, &p).is_err());
    assert_eq!(m.status_of(&p).state, AuthState::SignedOut);

    m.set_shell_key_policy(Arc::new(|n| (n == "cerebras").then_some(true)));
    assert_eq!(cred(&m, &p).unwrap().1, CredentialKind::EnvApiKey);

    // A sandbox does not look at the environment, switched on or not.
    m.set_process_env_keys(false);
    assert!(m.key_slots(&p).detected.is_empty() && cred(&m, &p).is_err());

    unsafe {
        match before {
            Some(v) => std::env::set_var(var, v),
            None => std::env::remove_var(var),
        }
    }
}
