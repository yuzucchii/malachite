//! A key that merely sits in a shell file or the environment is not a sign-in and is not used behind the person's
//! back (the owner's complaint about DeepSeek): listed as detected and off, switched on with `UseDetectedKey`,
//! OpenRouter / Brave / Firecrawl on by themselves. A sandbox daemon ignores the process environment as well.

mod provider_common;

use mlc_protocol::*;
use provider_common::{Fake, Harness, isolate};

const DEEPSEEK: &str = "sk-deepseek-0123456789abcdef-DSEK";
const OPENROUTER: &str = "sk-or-v1-0123456789abcdef0123-ORKY";
const STORED: &str = "sk-stored-0123456789abcdef-STOR";

fn deepseek() -> ProviderId { ProviderId::Hosted("deepseek".into()) }

fn setup() {
    isolate(Some(&format!("export DEEPSEEK_API_KEY=\"{DEEPSEEK}\"\nexport OPEN_ROUTER_API_KEY='{OPENROUTER}'\n")));
}

const MODELS: &str = r#"{"data":[{"id":"deepseek-chat"}]}"#;

/// DeepSeek's API root is the fake server's: asking its models shows whether a backend exists and with which key.
async fn point_deepseek_at(h: &Harness, fake: &Fake) {
    h.ok(Request::SetProviderConfig { provider: deepseek(), base_url: Some(Some(format!("{}/v1", fake.url))) }).await;
}

async fn models_of_deepseek(h: &Harness) -> usize {
    match h.ok(Request::ListModels { provider: Some(deepseek()) }).await {
        Response::Models(m) => m.len(),
        other => panic!("unexpected {other:?}"),
    }
}

async fn auth_of(h: &Harness, p: &ProviderId) -> Option<AuthState> {
    match h.ok(Request::AuthStatus).await {
        Response::AuthStatus(v) => v.into_iter().find(|s| &s.provider == p).map(|s| s.state),
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn a_key_in_the_shell_file_is_detected_but_off_and_the_switch_turns_the_backend_on_and_off() {
    setup();
    let h = Harness::start().await;
    let fake = Fake::start(200, MODELS).await;
    point_deepseek_at(&h, &fake).await;

    // Detected, off, not a slot, not a reach, no backend, signed out.
    let s = h.provider(&deepseek()).await;
    assert_eq!(s.keys.detected.len(), 1);
    assert!(!s.keys.detected[0].enabled && !s.keys.detected[0].saved);
    assert!(s.keys.slots.is_empty() && !s.keys.has_key(), "{:?}", s.keys);
    assert_ne!(s.reach, Reach::Direct, "a key that sits in a shell file is not used until it is switched on");
    assert!(s.note.as_deref().unwrap().contains("switch it on"), "{:?}", s.note);
    assert_eq!(models_of_deepseek(&h).await, 0);
    assert!(fake.requests().is_empty(), "no request carried a key nobody switched on");
    assert_eq!(auth_of(&h, &deepseek()).await, None, "a provider without a backend or a sign-in is not an account");

    // OpenRouter is one of the three that start on.
    let or = h.provider(&ProviderId::OpenRouter).await;
    assert!(!or.keys.detected.is_empty() && or.keys.detected.iter().all(|d| d.enabled), "{:?}", or.keys.detected);
    assert_eq!(or.reach, Reach::Direct);

    // Switch on: the pushed state says so, the backend exists and sends the key.
    h.ok(Request::UseDetectedKey { provider: deepseek(), enabled: true }).await;
    let pushed = h.wait_changes(&deepseek(), 1).await;
    assert!(pushed.keys.detected[0].enabled && pushed.reach == Reach::Direct, "{pushed:?}");
    assert_eq!(models_of_deepseek(&h).await, 1);
    let req = fake.requests().remove(0);
    assert!(req.contains(&format!("authorization: bearer {}", DEEPSEEK.to_lowercase())), "{req}");
    // Switched on is still not a sign-in.
    assert!(!matches!(auth_of(&h, &deepseek()).await, Some(AuthState::SignedIn { .. })));
    // The switch is a setting: it survives in the table the next start reads.
    assert_eq!(h.daemon.store().get_setting("providers.deepseek.use_shell_key").unwrap(), Some(serde_json::json!(true)));

    // Off again: no backend, no request.
    let before = fake.requests().len();
    h.ok(Request::UseDetectedKey { provider: deepseek(), enabled: false }).await;
    let pushed = h.wait_changes(&deepseek(), 2).await;
    assert!(!pushed.keys.detected[0].enabled && pushed.reach != Reach::Direct);
    assert_eq!(models_of_deepseek(&h).await, 0);
    assert_eq!(fake.requests().len(), before);

    h.assert_never_said(&[DEEPSEEK, OPENROUTER]);
}

#[tokio::test]
async fn the_switch_refuses_what_it_cannot_switch() {
    setup();
    let h = Harness::start().await;
    let nobody = h.err(Request::UseDetectedKey { provider: ProviderId::Hosted("no-such-provider".into()), enabled: true }).await;
    assert_eq!(nobody.code, ErrorCode::NotFound);
    // Known, but nothing of it was found in the environment or the shell files.
    let groq = ProviderId::Hosted("groq".into());
    let none = h.err(Request::UseDetectedKey { provider: groq.clone(), enabled: true }).await;
    assert_eq!(none.code, ErrorCode::BadRequest);
    assert!(none.message.contains("no key") && none.message.contains("shell"), "{none}");
    assert!(h.daemon.store().get_setting("providers.groq.use_shell_key").unwrap().is_none(), "a refused switch writes nothing");
}

#[tokio::test]
async fn a_stored_key_works_whatever_the_shell_says_and_importing_a_detected_key_enables_nothing() {
    setup();
    let h = Harness::start().await;
    let fake = Fake::start(200, MODELS).await;
    point_deepseek_at(&h, &fake).await;

    h.set_key(&deepseek(), Some("Mine"), STORED, false).await.unwrap();
    assert_eq!(models_of_deepseek(&h).await, 1);
    let req = fake.requests().remove(0);
    assert!(req.contains(&format!("authorization: bearer {}", STORED.to_lowercase())), "the stored key goes out, not the shell's: {req}");
    assert!(matches!(auth_of(&h, &deepseek()).await, Some(AuthState::SignedIn { .. })));

    // Saving the detected key is the person's act and works while it is off; it switches nothing on.
    let Response::Imported(r) = h.ok(Request::ImportDetectedKeys { vars: vec!["DEEPSEEK_API_KEY".into()] }).await else { panic!() };
    assert_eq!(r.imported.len(), 1, "{r:?}");
    let s = h.provider(&deepseek()).await;
    assert!(s.keys.detected[0].saved && !s.keys.detected[0].enabled);
    assert!(h.daemon.store().get_setting("providers.deepseek.use_shell_key").unwrap().is_none());
    assert_eq!(s.keys.slots.iter().filter(|k| k.source == KeySource::Stored).count(), 2);
    h.assert_never_said(&[DEEPSEEK, STORED, OPENROUTER]);
}

#[tokio::test]
async fn a_custom_endpoints_own_variable_still_works_in_a_sandbox_daemon() {
    setup();
    let var = "MLC_K1_DAEMON_CUSTOM_KEY_58D2";
    let key = "custom-env-key-0123456789abcdef-CUST";
    // SAFETY: only this test uses this variable.
    unsafe { std::env::set_var(var, key) };
    let h = Harness::start().await;
    let fake = Fake::start(200, r#"{"data":[{"id":"m1"}]}"#).await;
    let custom = serde_json::json!([{ "name": "acme", "base_url": format!("{}/v1", fake.url), "api_key_env": var }]);
    h.ok(Request::SetSetting { key: "providers.custom".into(), value: custom }).await;
    let Response::Models(m) = h.ok(Request::ListModels { provider: Some(ProviderId::Custom("acme".into())) }).await else { panic!() };
    assert!(!m.is_empty());
    let req = fake.requests().remove(0);
    assert!(req.contains(&format!("authorization: bearer {}", key.to_lowercase())), "{req}");
    h.assert_never_said(&[key]);
    unsafe { std::env::remove_var(var) };
}

#[tokio::test]
async fn a_sandbox_daemon_ignores_provider_keys_in_the_process_environment_unless_told_not_to() {
    setup();
    // A catalog variable no other test of this binary reads.
    let (var, p) = ("MISTRAL_API_KEY", ProviderId::Hosted("mistral".into()));
    let key = "mistral-env-0123456789abcdef-ENVK";
    // SAFETY: nothing else in this binary reads this variable or MLC_ENV_KEYS while this test runs the two starts.
    unsafe { std::env::set_var(var, key) };
    {
        let h = Harness::start().await;
        let s = h.provider(&p).await;
        assert!(s.keys.detected.is_empty() && s.keys.slots.is_empty(), "a sandbox does not see the machine's environment: {:?}", s.keys);
        assert_ne!(s.reach, Reach::Direct);
    }
    unsafe { std::env::set_var("MLC_ENV_KEYS", "1") };
    {
        let h = Harness::start().await;
        let s = h.provider(&p).await;
        assert_eq!(s.keys.detected.len(), 1);
        assert!(matches!(s.keys.detected[0].source, KeySource::Env { .. }) && !s.keys.detected[0].enabled, "seen, but still off: {:?}", s.keys.detected);
        assert_ne!(s.reach, Reach::Direct);
        h.assert_never_said(&[key]);
    }
    unsafe {
        std::env::remove_var("MLC_ENV_KEYS");
        std::env::remove_var(var);
    }
}

#[tokio::test]
async fn a_provider_with_a_usable_key_has_its_auth_config_from_the_start_and_a_disabled_one_registers_nothing() {
    setup();
    let h = Harness::start().await;
    // Right after start, before any key request: OpenRouter (key found in the shell file, on by default) is there and
    // says where its key comes from; it is not "signed in". DeepSeek's key is off: nothing is registered for it.
    match auth_of(&h, &ProviderId::OpenRouter).await {
        Some(AuthState::External { detail }) => assert!(detail.contains("OPEN_ROUTER_API_KEY") && !detail.contains(OPENROUTER), "{detail}"),
        other => panic!("OpenRouter's key is not a sign-in and not nothing: {other:?}"),
    }
    assert_eq!(auth_of(&h, &deepseek()).await, None);
}
