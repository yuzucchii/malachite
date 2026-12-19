//! Google's two providers read the same variables (`GEMINI_API_KEY`, `GOOGLE_API_KEY`) but take different keys: a
//! Vertex AI Express key starts with `AQ.`, a Gemini API (AI Studio) key with `AIza`. A key is shown, used and stored
//! only on the provider its shape names, and a key stored under the wrong one moves at start (DECISIONS 222).
//! The values here are made up.

use mlc_auth::{AuthManager, FileTokenStore};
use mlc_protocol::{KeySource, ProviderId};
use std::path::Path;
use std::sync::Arc;

const VERTEX_KEY: &str = "AQ.Ab8RN6made-up-vertex-express-key-for-tests";
const STUDIO_KEY: &str = "AIzaSyMadeUpStudioKeyForTests0123456789";

fn vertex() -> ProviderId { ProviderId::Hosted("google-vertex".into()) }
fn studio() -> ProviderId { ProviderId::Hosted("google-ai-studio".into()) }

fn manager(tmp: &Path, zshrc: &str) -> AuthManager {
    let home = tmp.join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join(".zshrc"), zshrc).unwrap();
    let m = AuthManager::new(vec![], Arc::new(FileTokenStore::new(tmp.join("auth"))));
    m.set_shell_home(Some(home));
    // The machine running the tests may export these very variables: only the fake .zshrc counts here.
    m.set_process_env_keys(false);
    m
}

fn token(m: &AuthManager, p: &ProviderId) -> Option<String> {
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    rt.block_on(m.credential_slot(p, None)).ok().map(|c| c.token)
}

#[test]
fn a_vertex_key_in_gemini_api_key_shows_and_works_on_vertex_only() {
    let tmp = tempfile::tempdir().unwrap();
    let m = manager(tmp.path(), &format!("export GEMINI_API_KEY=\"{VERTEX_KEY}\"\n"));

    let v = m.key_slots(&vertex());
    assert_eq!(v.detected.len(), 1, "{v:?}");
    assert!(v.detected[0].enabled, "Google's shell keys are used without a switch");
    assert_eq!(v.detected[0].source, KeySource::ShellRc { var: "GEMINI_API_KEY".into(), file: "~/.zshrc".into() });
    assert!(v.has_key());
    assert_eq!(token(&m, &vertex()).as_deref(), Some(VERTEX_KEY));

    let s = m.key_slots(&studio());
    assert!(s.detected.is_empty() && !s.has_key(), "an AQ. key is not AI Studio's: {s:?}");
    assert_eq!(token(&m, &studio()), None);
}

#[test]
fn two_shapes_in_two_variables_go_to_their_own_providers() {
    let tmp = tempfile::tempdir().unwrap();
    let m = manager(tmp.path(), &format!("export GEMINI_API_KEY='{VERTEX_KEY}'\nexport GOOGLE_API_KEY='{STUDIO_KEY}'\n"));
    assert_eq!(token(&m, &vertex()).as_deref(), Some(VERTEX_KEY));
    assert_eq!(token(&m, &studio()).as_deref(), Some(STUDIO_KEY));
    let s = m.key_slots(&studio());
    assert_eq!(s.detected.len(), 1);
    assert_eq!(s.detected[0].var, "GOOGLE_API_KEY");
}

#[test]
fn a_key_of_the_other_shape_is_refused_with_where_it_belongs() {
    let tmp = tempfile::tempdir().unwrap();
    let m = manager(tmp.path(), "");
    let e = m.set_key(&studio(), None, None, VERTEX_KEY, true).unwrap_err().to_string();
    assert!(e.contains("google-vertex"), "{e}");
    assert!(!e.contains(VERTEX_KEY), "the message never repeats the key");
    let e = m.set_key(&vertex(), None, None, STUDIO_KEY, true).unwrap_err().to_string();
    assert!(e.contains("google-ai-studio"), "{e}");
    assert!(m.set_key(&vertex(), None, None, VERTEX_KEY, true).is_ok());
    assert!(m.set_key(&studio(), None, None, STUDIO_KEY, true).is_ok());
}

#[test]
fn a_vertex_key_stored_under_ai_studio_moves_once() {
    let tmp = tempfile::tempdir().unwrap();
    // How the owner's key got there: an earlier import stored it under AI Studio before shapes were checked.
    let store = FileTokenStore::new(tmp.path().join("auth"));
    {
        use mlc_auth::TokenStore;
        store.save(&studio(), &mlc_auth::TokenSet::api_key(VERTEX_KEY)).unwrap();
    }
    let m = manager(tmp.path(), "");
    assert!(m.key_slots(&studio()).has_key(), "the misplaced key is there before the move");

    assert_eq!(m.rehome_misplaced_keys(), 1);
    let s = m.key_slots(&studio());
    assert!(!s.has_key() && s.slots.is_empty(), "{s:?}");
    let v = m.key_slots(&vertex());
    assert_eq!(v.slots.len(), 1, "{v:?}");
    assert_eq!(v.active.as_deref(), Some("default"));
    assert_eq!(token(&m, &vertex()).as_deref(), Some(VERTEX_KEY));

    assert_eq!(m.rehome_misplaced_keys(), 0, "nothing left to move");
    assert_eq!(m.key_slots(&vertex()).slots.len(), 1);
}

#[test]
fn moving_a_key_the_destination_already_has_only_removes_the_copy_and_keeps_its_active_key() {
    let tmp = tempfile::tempdir().unwrap();
    let m = manager(tmp.path(), "");
    m.set_key(&vertex(), None, Some("Work"), VERTEX_KEY, true).unwrap();
    let other = "AQ.Ab8RN6another-made-up-vertex-key-for-tests";
    m.set_key(&vertex(), None, Some("Second"), other, true).unwrap();
    {
        use mlc_auth::TokenStore;
        FileTokenStore::new(tmp.path().join("auth")).save(&studio(), &mlc_auth::TokenSet::api_key(VERTEX_KEY)).unwrap();
    }
    let m = manager(tmp.path(), "");
    assert_eq!(m.rehome_misplaced_keys(), 1);
    let v = m.key_slots(&vertex());
    assert_eq!(v.slots.len(), 2, "no duplicate: {v:?}");
    assert_eq!(v.active.as_deref(), Some("second"));
    assert!(!m.key_slots(&studio()).has_key());
}
