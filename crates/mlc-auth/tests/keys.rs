//! Key slots (docs/specs/providers.md §6): lifecycle, resolution order, layout and permissions on disk, crash
//! leftovers, concurrency and the rule that a key value never shows up in output meant for people.

use mlc_auth::keys::provider_dir_name;
use mlc_auth::{AuthError, AuthManager, CredentialKind, FileTokenStore, MemoryTokenStore, ProviderAuthConfig, TokenStore};
use mlc_protocol::{AuthState, KeySource, ProviderId};
use std::path::Path;
use std::sync::Arc;

const K1: &str = "sk-first-0123456789abcdef-AAAA";
const K2: &str = "sk-second-0123456789abcdef-BBBB";
const K3: &str = "sk-third-0123456789abcdef-CCCC";

fn groq() -> ProviderId { ProviderId::Hosted("groq".into()) }

fn file_manager(dir: &Path) -> AuthManager {
    let m = AuthManager::new(vec![ProviderAuthConfig::openai()], Arc::new(FileTokenStore::new(dir)));
    // Never read the real shell files from a test.
    m.set_shell_home(None);
    m
}

fn ids(m: &AuthManager, p: &ProviderId) -> Vec<String> { m.key_slots(p).slots.into_iter().map(|s| s.id).collect() }

fn token(m: &AuthManager, p: &ProviderId, slot: Option<&str>) -> Result<String, AuthError> {
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    rt.block_on(m.credential_slot(p, slot)).map(|c| c.token)
}

#[test]
fn slots_are_added_replaced_activated_and_removed() {
    let tmp = tempfile::tempdir().unwrap();
    let m = file_manager(tmp.path());
    let p = groq();

    assert_eq!(m.set_key(&p, None, Some("Personal"), K1, false).unwrap(), "default", "the first key is `default`");
    let k = m.key_slots(&p);
    assert_eq!(k.active.as_deref(), Some("default"), "the first key becomes active");
    assert_eq!(k.slots[0].label, "Personal");

    assert_eq!(m.set_key(&p, None, Some("Work account"), K2, false).unwrap(), "work-account");
    assert_eq!(m.key_slots(&p).active.as_deref(), Some("default"), "a later key does not take over");
    assert_eq!(token(&m, &p, None).unwrap(), K1);

    // Replacing a slot keeps its place and label, swaps the key.
    assert_eq!(m.set_key(&p, Some("work-account"), None, K3, false).unwrap(), "work-account");
    let k = m.key_slots(&p);
    assert_eq!(k.slots.iter().map(|s| (s.id.as_str(), s.label.as_str())).collect::<Vec<_>>(), [("default", "Personal"), ("work-account", "Work account")]);
    assert_eq!(token(&m, &p, Some("work-account")).unwrap(), K3);

    m.use_key(&p, "work-account").unwrap();
    assert_eq!(token(&m, &p, None).unwrap(), K3);
    assert_eq!(token(&m, &p, Some("default")).unwrap(), K1, "a pinned slot beats the active one");
    assert!(m.use_key(&p, "nope").is_err(), "an unknown slot is refused");
    assert_eq!(m.key_slots(&p).active.as_deref(), Some("work-account"));

    // Removing the active slot activates the first remaining one.
    m.remove_key(&p, "work-account").unwrap();
    assert_eq!(m.key_slots(&p).active.as_deref(), Some("default"));
    assert_eq!(token(&m, &p, None).unwrap(), K1);
    assert!(token(&m, &p, Some("work-account")).is_err(), "a pinned slot that is gone is an error, not another account");
    m.remove_key(&p, "work-account").unwrap();

    m.remove_key(&p, "default").unwrap();
    assert!(ids(&m, &p).is_empty());
    assert!(matches!(token(&m, &p, None), Err(AuthError::NotSignedIn(_))));
    assert_eq!(m.key_slots(&p).active, None);

    // `activate` makes a new key the active one.
    m.set_key(&p, None, None, K1, false).unwrap();
    assert_eq!(m.set_key(&p, None, Some("B"), K2, true).unwrap(), "b");
    assert_eq!(token(&m, &p, None).unwrap(), K2);
}

#[test]
fn reserved_and_invalid_slot_names_are_not_taken() {
    let tmp = tempfile::tempdir().unwrap();
    let m = file_manager(tmp.path());
    let p = groq();
    m.set_key(&p, None, None, K1, false).unwrap();
    for bad in ["env", "shell", "index", "Upper", "../x", "", "a/b"] {
        assert!(m.set_key(&p, Some(bad), None, K2, false).is_err(), "{bad}");
    }
    // A label that would name a reserved slot gets a different id; unnamed keys are numbered.
    assert_eq!(m.set_key(&p, None, Some("Index"), K2, false).unwrap(), "index-key");
    assert_eq!(m.set_key(&p, None, Some("¡¡¡"), K3, false).unwrap(), "key-2");
    assert_eq!(m.set_key(&p, None, None, K3, false).unwrap(), "key-3");
    // Keys are headers: nothing but one token.
    for bad in ["", "  ", "two words", "line\nbreak", "tab\tbed"] {
        assert!(m.set_key(&p, None, None, bad, false).is_err(), "{bad:?}");
    }
    assert!(m.set_key(&p, None, None, &"k".repeat(5000), false).is_err());
    // The subscription providers take no keys.
    assert!(m.set_key(&ProviderId::OpenAi, None, None, K1, false).is_err());
    assert!(m.set_key(&ProviderId::ClaudeCode, None, None, K1, false).is_err());
    assert!(m.remove_key(&p, "env").is_err() && m.remove_key(&p, "shell").is_err());
}

#[test]
fn the_legacy_file_is_slot_default() {
    let tmp = tempfile::tempdir().unwrap();
    let p = ProviderId::Xai;
    // A single-key user of the old version: a TokenSet file, no index, nothing else.
    let store = FileTokenStore::new(tmp.path());
    store.save(&p, &mlc_auth::TokenSet::api_key(K1)).unwrap();
    let m = AuthManager::new(vec![ProviderAuthConfig::xai()], Arc::new(FileTokenStore::new(tmp.path())));
    m.set_shell_home(None);

    let k = m.key_slots(&p);
    assert_eq!(k.slots.len(), 1);
    assert_eq!((k.slots[0].id.as_str(), k.slots[0].label.as_str(), &k.slots[0].source), ("default", "Default", &KeySource::Stored));
    assert_eq!(k.active.as_deref(), Some("default"));
    assert_eq!(token(&m, &p, None).unwrap(), K1);
    assert_eq!(m.status_of(&p).state, AuthState::SignedIn { account: Some("API key".into()), expires_ms: None });

    // Further keys live beside it, the legacy file is untouched.
    m.set_key(&p, None, Some("Other"), K2, false).unwrap();
    assert_eq!(store.load(&p).unwrap().unwrap().access_token, K1);
    assert_eq!(ids(&m, &p), ["default", "other"]);

    // The old API still means slot default.
    m.set_api_key(&p, K3).unwrap();
    assert_eq!(token(&m, &p, Some("default")).unwrap(), K3);
    assert_eq!(token(&m, &p, Some("other")).unwrap(), K2);
    m.set_api_key(&p, "").unwrap();
    assert_eq!(ids(&m, &p), ["other"]);
    assert_eq!(m.key_slots(&p).active.as_deref(), Some("other"));
}

#[cfg(unix)]
#[test]
fn files_are_private_and_laid_out_per_provider() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let auth = tmp.path().join("auth");
    let m = file_manager(&auth);
    let p = groq();
    m.set_key(&p, None, None, K1, false).unwrap();
    m.set_key(&p, None, Some("Work"), K2, false).unwrap();

    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let dir = auth.join("keys").join("hosted_3agroq");
    assert_eq!(provider_dir_name(&p), "hosted_3agroq");
    assert_eq!(mode(&auth.join("hosted_groq.json")), 0o600, "legacy file, written by the token store");
    for d in [&auth, &auth.join("keys"), &dir] {
        assert_eq!(mode(d), 0o700, "{}", d.display());
    }
    for f in ["work.json", "index.json"] {
        assert_eq!(mode(&dir.join(f)), 0o600, "{f}");
    }
    let mut names: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["index.json", "work.json"], "no temp file is left behind");
    let index: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("index.json")).unwrap()).unwrap();
    assert_eq!(index["active"], "default");
    assert_eq!(index["slots"]["work"]["label"], "Work");
    assert!(index["slots"]["work"]["created_ms"].as_u64().unwrap() > 0);
    assert!(!std::fs::read_to_string(dir.join("index.json")).unwrap().contains("sk-"), "the index holds no key");
}

#[test]
fn provider_directory_names_cannot_collide_or_escape() {
    let names: Vec<ProviderId> = [
        "hosted:groq", "custom:groq", "custom:a_b", "custom:a:b", "custom:a.b", "custom:A", "custom:a", "custom:..", "custom:../x", "custom:é", "custom:e",
        "custom:a b", "custom:a-b",
    ]
    .iter()
    .map(|s| s.parse().unwrap_or_else(|_| ProviderId::Custom(s.trim_start_matches("custom:").into())))
    .collect();
    let dirs: Vec<String> = names.iter().map(provider_dir_name).collect();
    let mut sorted = dirs.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), dirs.len(), "{dirs:?}");
    for d in &dirs {
        assert!(d.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_') && !d.starts_with('.') && !d.is_empty(), "{d}");
    }
    // Long names stay distinct and inside the file name limit.
    let a = provider_dir_name(&ProviderId::Custom("x".repeat(300)));
    let b = provider_dir_name(&ProviderId::Custom(format!("{}y", "x".repeat(299))));
    assert!(a != b && a.len() < 128 && b.len() < 128);
}

#[test]
fn resolution_prefers_stored_keys_and_shows_the_environment_read_only() {
    let tmp = tempfile::tempdir().unwrap();
    let var = "MLC_AUTH_A1_TEST_ENV_KEY_91C2";
    let p = ProviderId::Custom("a1-env".into());
    let m = AuthManager::new(vec![ProviderAuthConfig::api_key_only(p.clone(), Some(var))], Arc::new(FileTokenStore::new(tmp.path())));
    m.set_shell_home(None);
    // SAFETY: only this test uses this variable.
    unsafe { std::env::set_var(var, "  env-key-0123456789abcdef-ENVX \n") };

    // Nothing stored: the environment key is the only slot, active, and cannot be removed.
    let k = m.key_slots(&p);
    assert_eq!(k.slots.len(), 1);
    assert_eq!((k.slots[0].id.as_str(), k.slots[0].hint.as_str()), ("env", "…ENVX"));
    assert_eq!(k.slots[0].source, KeySource::Env { var: var.into() });
    assert_eq!(k.active.as_deref(), Some("env"));
    let c = tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(m.credential_slot(&p, None)).unwrap();
    assert_eq!((c.token.as_str(), c.kind), ("env-key-0123456789abcdef-ENVX", CredentialKind::EnvApiKey));
    assert!(m.remove_key(&p, "env").is_err());

    // A stored key wins; the environment one stays listed and can be pinned or chosen.
    m.set_key(&p, None, Some("Mine"), K1, false).unwrap();
    assert_eq!(ids(&m, &p), ["default", "env"]);
    assert_eq!(m.key_slots(&p).active.as_deref(), Some("default"));
    assert_eq!(token(&m, &p, None).unwrap(), K1);
    assert_eq!(token(&m, &p, Some("env")).unwrap(), "env-key-0123456789abcdef-ENVX");
    m.use_key(&p, "env").unwrap();
    assert_eq!(token(&m, &p, None).unwrap(), "env-key-0123456789abcdef-ENVX");
    assert_eq!(token(&m, &p, Some("default")).unwrap(), K1);

    // The environment key was never copied to disk.
    assert!(!dir_contains(tmp.path(), "ENVX"));
    m.use_key(&p, "default").unwrap();

    // Without the variable the slot disappears, and so does the ability to choose it.
    unsafe { std::env::remove_var(var) };
    assert_eq!(ids(&m, &p), ["default"]);
    assert!(m.use_key(&p, "env").is_err());
    assert!(token(&m, &p, Some("env")).is_err());
}

#[test]
fn a_shell_file_key_is_usable_listed_read_only_and_saved_on_request() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join(".zshrc"), "export PATH=\"$PATH:/x\"\nexport MLC_AUTH_A1_TEST_SHELL_KEY_5E1=\"gsk-shell-0123456789abcdef-SHEL\"\n").unwrap();
    let auth = tmp.path().join("auth");
    // The variable name comes from the provider's config here; catalog providers get theirs from `key_env`.
    let var = "MLC_AUTH_A1_TEST_SHELL_KEY_5E1";
    let p = ProviderId::Custom("a1-shell".into());
    let m = AuthManager::new(vec![ProviderAuthConfig::api_key_only(p.clone(), Some(var))], Arc::new(FileTokenStore::new(&auth)));
    // Without a home to look at, nothing is found.
    m.set_shell_home(None);
    assert!(m.key_slots(&p).slots.is_empty());
    assert!(m.detected_keys(&p, Path::new("")).is_empty());

    m.set_shell_home(Some(home.clone()));
    let k = m.key_slots(&p);
    assert_eq!(k.slots.len(), 1, "{k:?}");
    assert_eq!((k.slots[0].id.as_str(), k.slots[0].hint.as_str()), ("shell", "…SHEL"));
    assert_eq!(k.slots[0].source, KeySource::ShellRc { var: var.into(), file: "~/.zshrc".into() });
    assert_eq!(k.active.as_deref(), Some("shell"));
    let c = tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(m.credential_slot(&p, None)).unwrap();
    assert_eq!((c.token.as_str(), c.kind), ("gsk-shell-0123456789abcdef-SHEL", CredentialKind::ShellKey));
    // A key that merely sits in a shell file is used here (a custom endpoint named the variable) but is not a sign-in.
    assert_eq!(m.status_of(&p).state, AuthState::SignedOut);
    assert!(m.remove_key(&p, "shell").is_err());
    assert!(!auth.exists() || !dir_contains(&auth, "SHEL"), "a shell key is never written by a read");

    let d = m.detected_keys(&p, &home);
    assert_eq!(d.len(), 1);
    assert_eq!((d[0].var.as_str(), d[0].hint.as_str(), d[0].saved), (var, "…SHEL", false));

    // Saving it (what ImportDetectedKeys does) marks it saved, and the stored copy now wins.
    m.set_key(&p, None, Some("From zshrc"), "gsk-shell-0123456789abcdef-SHEL", false).unwrap();
    assert!(m.detected_keys(&p, &home)[0].saved);
    assert_eq!(m.key_slots(&p).active.as_deref(), Some("default"));
}

#[test]
fn memory_stores_keep_slots_in_memory_and_do_not_read_shell_files() {
    let m = AuthManager::new(vec![], Arc::new(MemoryTokenStore::new()));
    let p = groq();
    assert!(m.key_slots(&p).slots.is_empty());
    m.set_key(&p, None, None, K1, false).unwrap();
    m.set_key(&p, None, Some("Two"), K2, true).unwrap();
    assert_eq!(ids(&m, &p), ["default", "two"]);
    assert_eq!(token(&m, &p, None).unwrap(), K2);
    m.remove_key(&p, "two").unwrap();
    assert_eq!(token(&m, &p, None).unwrap(), K1);
    assert_eq!(m.config(&p).map(|c| c.provider), Some(p.clone()), "a provider with a key is a configured provider");
    // Sign-out forgets every stored key of the provider.
    m.set_key(&p, None, Some("Three"), K3, false).unwrap();
    assert_eq!(m.logout(&p).unwrap().state, AuthState::SignedOut);
    assert!(ids(&m, &p).is_empty());
}

#[test]
fn sign_out_removes_every_slot_file() {
    let tmp = tempfile::tempdir().unwrap();
    let m = file_manager(tmp.path());
    let p = groq();
    m.set_key(&p, None, None, K1, false).unwrap();
    m.set_key(&p, None, Some("Work"), K2, false).unwrap();
    assert_eq!(m.logout(&p).unwrap().state, AuthState::SignedOut);
    assert!(!dir_contains(tmp.path(), "sk-"), "no key text is left on disk");
    assert!(ids(&m, &p).is_empty());
}

#[test]
fn leftovers_of_a_crash_do_not_lose_or_resurrect_keys() {
    let tmp = tempfile::tempdir().unwrap();
    let m = file_manager(tmp.path());
    let p = groq();
    m.set_key(&p, None, None, K1, false).unwrap();
    let dir = tmp.path().join("keys").join("hosted_3agroq");

    // Crashed after the slot file, before the index: the key is there, labelled by its id.
    std::fs::write(dir.join("orphan.json"), serde_json::to_vec(&mlc_auth::TokenSet::api_key(K2)).unwrap()).unwrap();
    // Crashed during an atomic write: a temp file is not a slot.
    std::fs::write(dir.join("temp.tmp-1-1"), b"{}").unwrap();
    let k = m.key_slots(&p);
    assert_eq!(k.slots.iter().map(|s| (s.id.as_str(), s.label.as_str())).collect::<Vec<_>>(), [("default", "Default"), ("orphan", "orphan")]);
    assert_eq!(token(&m, &p, Some("orphan")).unwrap(), K2);

    // Crashed after deleting a file, before the index: the stale entry is ignored and pruned by the next write.
    m.set_key(&p, None, Some("Gone"), K3, true).unwrap();
    std::fs::remove_file(dir.join("gone.json")).unwrap();
    assert_eq!(ids(&m, &p), ["default", "orphan"]);
    assert_eq!(m.key_slots(&p).active.as_deref(), Some("default"), "an active slot that is gone falls back to the first");
    assert_eq!(token(&m, &p, None).unwrap(), K1);
    m.set_key(&p, Some("orphan"), None, K3, false).unwrap();
    let index = std::fs::read_to_string(dir.join("index.json")).unwrap();
    assert!(!index.contains("gone"), "{index}");

    // A damaged index loses labels, not keys.
    std::fs::write(dir.join("index.json"), b"{ this is not json").unwrap();
    assert_eq!(ids(&m, &p), ["default", "orphan"]);
    assert_eq!(token(&m, &p, None).unwrap(), K1);
    m.use_key(&p, "orphan").unwrap();
    assert_eq!(token(&m, &p, None).unwrap(), K3);
}

#[cfg(unix)]
#[test]
fn a_symlink_in_the_key_directory_is_not_a_slot() {
    let tmp = tempfile::tempdir().unwrap();
    let m = file_manager(tmp.path());
    let p = groq();
    m.set_key(&p, None, None, K1, false).unwrap();
    let dir = tmp.path().join("keys").join("hosted_3agroq");
    let elsewhere = tmp.path().join("elsewhere.json");
    std::fs::write(&elsewhere, serde_json::to_vec(&mlc_auth::TokenSet::api_key(K2)).unwrap()).unwrap();
    std::os::unix::fs::symlink(&elsewhere, dir.join("evil.json")).unwrap();
    assert_eq!(ids(&m, &p), ["default"]);
    assert!(token(&m, &p, Some("evil")).is_err());
}

#[test]
fn concurrent_writers_leave_a_consistent_index() {
    let tmp = tempfile::tempdir().unwrap();
    let m = file_manager(tmp.path());
    let p = groq();
    let handles: Vec<_> = (0..2)
        .map(|t| {
            let (m, p) = (m.clone(), p.clone());
            std::thread::spawn(move || {
                for i in 0..10 {
                    m.set_key(&p, None, Some(&format!("t{t} key {i}")), &format!("sk-thread{t}-number{i}-0123456789"), false).unwrap();
                    // The same slot from both threads, too.
                    m.set_key(&p, Some("shared"), Some("Shared"), &format!("sk-shared-{t}-{i}-0123456789"), false).unwrap();
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let k = m.key_slots(&p);
    // 20 distinct labels + `shared`; the very first key is `default` whoever won (its label is t0/t1's).
    assert_eq!(k.slots.len(), 21, "{:?}", k.slots.iter().map(|s| &s.id).collect::<Vec<_>>());
    assert!(k.active.is_some() && k.slots.iter().any(|s| Some(&s.id) == k.active.as_ref()));
    let dir = tmp.path().join("keys").join("hosted_3agroq");
    let index: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("index.json")).unwrap()).unwrap();
    let in_index: Vec<_> = index["slots"].as_object().unwrap().keys().cloned().collect();
    let mut on_disk = ids(&m, &p);
    on_disk.sort();
    let mut expect = in_index.clone();
    expect.sort();
    assert_eq!(on_disk, expect, "every slot has its metadata and vice versa");
    let tmp_files = std::fs::read_dir(&dir).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains("tmp")).count();
    assert_eq!(tmp_files, 0);
    // The shared slot holds one complete key, not a mix.
    assert!(token(&m, &p, Some("shared")).unwrap().starts_with("sk-shared-"));
}

#[test]
fn key_text_never_reaches_errors_debug_output_or_hints() {
    let tmp = tempfile::tempdir().unwrap();
    let m = file_manager(tmp.path());
    let p = groq();
    let secret = "sk-SECRETSECRET-0123456789abcdef-TAIL";
    m.set_key(&p, None, Some("Work"), secret, false).unwrap();
    m.set_key(&p, None, Some("Other"), K2, false).unwrap();

    let k = m.key_slots(&p);
    let mut shown = vec![format!("{k:?}"), serde_json::to_string(&k).unwrap()];
    for s in &k.slots {
        shown.push(format!("{s:?}"));
    }
    let c = tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(m.credential_slot(&p, None)).unwrap();
    assert_eq!(c.token, secret);
    shown.push(format!("{c:?}"));
    shown.push(format!("{:?}", m.status_of(&p)));

    // Errors: unknown slot, refused names, refused keys, a key file serde cannot parse (serde would quote it).
    let dir = tmp.path().join("keys").join("hosted_3agroq");
    std::fs::write(dir.join("broken.json"), format!("\"{secret}\"")).unwrap();
    std::fs::write(tmp.path().join("hosted_other.json"), format!("\"{secret}\"")).unwrap();
    let bad = ProviderId::Hosted("other".into());
    for e in [
        m.use_key(&p, "nope").unwrap_err(),
        m.set_key(&p, Some("env"), None, secret, false).unwrap_err(),
        m.set_key(&p, None, None, &format!("{secret} two"), false).unwrap_err(),
        m.set_key(&ProviderId::OpenAi, None, None, secret, false).unwrap_err(),
        m.remove_key(&p, "shell").unwrap_err(),
        token(&m, &p, Some("broken")).unwrap_err(),
        token(&m, &p, Some("missing")).unwrap_err(),
        token(&m, &bad, None).unwrap_err(),
    ] {
        shown.push(format!("{e}"));
        shown.push(format!("{e:?}"));
    }
    for text in &shown {
        assert!(!text.contains("SECRETSECRET"), "{text}");
        assert!(!text.contains("0123456789abcdef"), "{text}");
    }
    let hint = &k.slots[0].hint;
    assert_eq!(hint, "…TAIL");
    // The corrupt file is also skipped, not fatal, when listing.
    assert_eq!(ids(&m, &p), ["default", "other"]);
}

#[test]
fn a_provider_with_a_subscription_sign_in_takes_no_keys_and_keeps_its_tokens() {
    let tmp = tempfile::tempdir().unwrap();
    let m = file_manager(tmp.path());
    m.store_tokens(&ProviderId::OpenAi, mlc_auth::TokenSet { access_token: "oauth-access".into(), expires_at_ms: Some(u64::MAX / 2), ..Default::default() }).unwrap();
    assert_eq!(token(&m, &ProviderId::OpenAi, None).unwrap(), "oauth-access");
    assert!(m.key_slots(&ProviderId::OpenAi).slots.is_empty(), "a sign-in is not a key slot");
    assert!(token(&m, &ProviderId::OpenAi, Some("work")).is_err());
}

fn dir_contains(dir: &Path, needle: &str) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else { return false };
    rd.flatten().any(|e| {
        let p = e.path();
        if p.is_dir() { dir_contains(&p, needle) } else { std::fs::read_to_string(&p).is_ok_and(|s| s.contains(needle)) }
    })
}
