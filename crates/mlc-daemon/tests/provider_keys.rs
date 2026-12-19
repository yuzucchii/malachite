//! The provider and key requests end to end (docs/specs/providers.md §3, §6): list shape and order, the key
//! lifecycle with its events, the refusals, base URL validation, key tests against a local fake server, and that
//! no key ever comes back in anything the daemon says.

mod provider_common;

use mlc_protocol::keys::DEFAULT_KEY;
use mlc_protocol::providers::catalog;
use mlc_protocol::*;
use provider_common::{Fake, Harness, isolate};
use std::collections::BTreeSet;

const OR_KEY: &str = "sk-or-v1-0123456789abcdef0123456789ab-wxyz";
const OR_KEY_2: &str = "sk-or-v1-fedcba9876543210fedcba987654-mnop";

fn or() -> ProviderId { ProviderId::OpenRouter }

fn setup() { isolate(None); }

/// A chat provider of the catalog with no API of its own known: reached through OpenRouter only.
fn gateway_only() -> ProviderId {
    let e = catalog().iter().find(|e| e.kind == ProviderKind::Chat && e.direct.is_none() && ProviderId::from_slug(&e.slug) == ProviderId::Hosted(e.slug.clone())).expect("some provider has no direct API");
    ProviderId::from_slug(&e.slug)
}

#[tokio::test]
async fn the_list_has_every_provider_once_with_the_gateway_first() {
    setup();
    let h = Harness::start().await;
    let list = h.providers(false).await;

    assert_eq!(list[0].id, or(), "OpenRouter comes first");
    let ids: Vec<&ProviderId> = list.iter().map(|p| &p.id).collect();
    let unique: BTreeSet<String> = ids.iter().map(|i| i.to_string()).collect();
    assert_eq!(unique.len(), ids.len(), "no provider is listed twice");

    let mut expect: BTreeSet<String> = ["openrouter", "openai", "claude-code", "custom:mock"].iter().map(|s| s.to_string()).collect();
    for e in catalog().iter().filter(|e| matches!(e.kind, ProviderKind::Chat | ProviderKind::Gateway | ProviderKind::Search)) {
        expect.insert(ProviderId::from_slug(&e.slug).to_string());
    }
    assert_eq!(unique, expect);

    let by = |id: ProviderId| list.iter().find(|p| p.id == id).unwrap();
    let chatgpt = by(ProviderId::OpenAi);
    assert_eq!((chatgpt.reach, chatgpt.entry.is_none()), (Reach::Subscription, true));
    assert_eq!(by(ProviderId::ClaudeCode).reach, Reach::Cli);
    assert_eq!(by(ProviderId::Custom("mock".into())).reach, Reach::Custom);
    assert_eq!(by(ProviderId::Xai).entry.as_ref().map(|e| e.slug.as_str()), Some("xai"));
    assert!(list.iter().all(|p| p.note.as_ref().is_some_and(|n| !n.trim().is_empty())), "every provider has its one line");

    // Without keys nothing is reached: not even through the gateway.
    let quiet = by(gateway_only());
    assert_eq!(quiet.reach, Reach::Unavailable);
    assert!(quiet.note.as_deref().unwrap().contains("OpenRouter"));

    // Media and embedding providers only on request.
    let all = h.providers(true).await;
    let non_chat = catalog().iter().filter(|e| !matches!(e.kind, ProviderKind::Chat | ProviderKind::Gateway | ProviderKind::Search)).count();
    assert_eq!(all.len(), list.len() + non_chat);
}

#[tokio::test]
async fn providers_with_keys_come_after_the_gateway_and_before_the_rest_and_reach_follows_the_keys() {
    setup();
    let h = Harness::start().await;
    let brave = ProviderId::Hosted("brave-search".into());
    let firecrawl = ProviderId::Hosted("firecrawl".into());
    h.set_key(&firecrawl, None, "fc-key-1111111111111111", false).await.unwrap();
    h.set_key(&brave, None, "BSA-key-222222222222222222", false).await.unwrap();

    let list = h.providers(false).await;
    let pos = |id: &ProviderId| list.iter().position(|p| &p.id == id).unwrap();
    assert_eq!(pos(&or()), 0);
    assert_eq!(list[pos(&brave)].reach, Reach::Direct);
    assert_eq!(list[pos(&firecrawl)].reach, Reach::Direct);
    // Set up (key, CLI, custom endpoint) before not set up; by name inside each group.
    let first_idle = list.iter().position(|p| p.id != or() && matches!(p.reach, Reach::Unavailable | Reach::Gateway)).unwrap();
    for id in [&brave, &firecrawl, &ProviderId::ClaudeCode, &ProviderId::Custom("mock".into())] {
        assert!(pos(id) < first_idle, "{id} is set up and listed before the idle ones");
    }
    assert!(pos(&brave) < pos(&firecrawl), "Brave Search sorts before Firecrawl by name");
    let idle: Vec<String> = list[first_idle..].iter().map(|p| p.name.to_lowercase()).collect();
    let mut sorted = idle.clone();
    sorted.sort();
    assert_eq!(idle, sorted, "the rest is by name");

    // An OpenRouter key opens every chat provider that has no key of its own.
    h.set_key(&or(), None, OR_KEY, false).await.unwrap();
    let list = h.providers(false).await;
    let quiet = list.iter().find(|p| p.id == gateway_only()).unwrap();
    assert_eq!(quiet.reach, Reach::Gateway);
    assert!(quiet.note.as_deref().unwrap().contains("OpenRouter: no public API"), "{:?}", quiet.note);
    assert_eq!(list[0].id, or());
    assert_eq!(list[0].reach, Reach::Direct);
    assert!(list[0].models.is_some_and(|n| n > 100), "OpenRouter lists its catalog: {:?}", list[0].models);
    // Search providers are not models: they are never routed through OpenRouter.
    let tavily_like = list.iter().filter(|p| p.kind == ProviderKind::Search && p.keys.slots.is_empty());
    assert!(tavily_like.into_iter().all(|p| p.reach == Reach::Unavailable));
}

#[tokio::test]
async fn keys_are_added_activated_used_and_removed_and_the_value_is_never_sent_back() {
    setup();
    let h = Harness::start().await;

    h.ok(Request::SetKey { provider: or(), slot: None, label: None, key: format!("  {OR_KEY}\n"), activate: false }).await;
    let s = h.wait_changes(&or(), 1).await;
    assert_eq!(s.keys.slots.len(), 1);
    assert_eq!(s.keys.slots[0].id, DEFAULT_KEY);
    assert_eq!(s.keys.active.as_deref(), Some(DEFAULT_KEY), "the first key is active");
    assert_eq!(s.keys.slots[0].hint, "…wxyz");
    assert_eq!(s.reach, Reach::Direct);

    h.set_key(&or(), Some("Work account"), OR_KEY_2, false).await.unwrap();
    let s = h.wait_changes(&or(), 2).await;
    let ids: Vec<&str> = s.keys.slots.iter().map(|k| k.id.as_str()).collect();
    assert_eq!(ids, [DEFAULT_KEY, "work-account"]);
    assert_eq!(s.keys.slots[1].label, "Work account");
    assert_eq!(s.keys.active.as_deref(), Some(DEFAULT_KEY), "a second key does not take over unless asked");

    h.ok(Request::UseKey { provider: or(), slot: "work-account".into() }).await;
    assert_eq!(h.wait_changes(&or(), 3).await.keys.active.as_deref(), Some("work-account"));
    // The list says the same as the event.
    assert_eq!(h.provider(&or()).await.keys.active.as_deref(), Some("work-account"));

    // Replacing a slot keeps one slot; activating it from SetKey works too.
    h.ok(Request::SetKey { provider: or(), slot: Some(DEFAULT_KEY.into()), label: None, key: OR_KEY.into(), activate: true }).await;
    let s = h.wait_changes(&or(), 4).await;
    assert_eq!((s.keys.slots.len(), s.keys.active.as_deref()), (2, Some(DEFAULT_KEY)));

    h.ok(Request::RemoveKey { provider: or(), slot: DEFAULT_KEY.into() }).await;
    let s = h.wait_changes(&or(), 5).await;
    assert_eq!(s.keys.slots.len(), 1);
    assert_eq!(s.keys.active.as_deref(), Some("work-account"));

    assert_eq!(h.err(Request::RemoveKey { provider: or(), slot: "nope".into() }).await.code, ErrorCode::NotFound);
    assert_eq!(h.err(Request::UseKey { provider: or(), slot: "nope".into() }).await.code, ErrorCode::NotFound);

    h.ok(Request::RemoveKey { provider: or(), slot: "work-account".into() }).await;
    let s = h.wait_changes(&or(), 6).await;
    assert!(s.keys.slots.is_empty() && s.reach == Reach::Unavailable);

    // xAI keeps the older sign-in page in step.
    h.set_key(&ProviderId::Xai, None, "xai-0123456789abcdefghij", false).await.unwrap();
    h.wait_changes(&ProviderId::Xai, 1).await;
    let signed_in = h.log.events.lock().unwrap().iter().any(|e| matches!(e, Event::AuthChanged(a) if a.provider == ProviderId::Xai && matches!(a.state, AuthState::SignedIn { .. })));
    assert!(signed_in);

    h.assert_never_said(&[OR_KEY, OR_KEY_2, "xai-0123456789abcdefghij"]);
}

#[tokio::test]
async fn keys_are_refused_with_a_reason_that_never_repeats_them() {
    setup();
    let h = Harness::start().await;
    let key = "sk-refused-0123456789abcdef";

    let e = h.set_key(&ProviderId::OpenAi, None, key, false).await.unwrap_err();
    assert!(e.code == ErrorCode::BadRequest && e.message.contains("sign-in") && e.message.contains("hosted:openai"), "{e}");
    let e = h.set_key(&ProviderId::ClaudeCode, None, key, false).await.unwrap_err();
    assert!(e.code == ErrorCode::BadRequest && e.message.contains("claude") && e.message.contains("hosted:anthropic"), "{e}");
    assert_eq!(h.set_key(&ProviderId::Custom("mock".into()), None, key, false).await.unwrap_err().code, ErrorCode::BadRequest);
    assert_eq!(h.set_key(&ProviderId::Hosted("no-such-provider".into()), None, key, false).await.unwrap_err().code, ErrorCode::NotFound);
    assert_eq!(h.set_key(&ProviderId::Custom("not-defined".into()), None, key, false).await.unwrap_err().code, ErrorCode::NotFound);

    let long = "k".repeat(4096);
    for bad in ["", "   ", "has a space", "line\nbreak", "caf\u{e9}-key-0123456789", long.as_str()] {
        let e = h.set_key(&or(), None, bad, false).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::BadRequest);
        assert!(bad.trim().is_empty() || !e.message.contains(bad.trim()), "the refusal repeats the key");
    }
    let e = h.set_key(&or(), Some(&"x".repeat(40)), key, false).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BadRequest);
    let e = h.call(Request::SetKey { provider: or(), slot: Some("Not A Slot".into()), label: None, key: key.into(), activate: false }).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::BadRequest);
    let e = h.call(Request::SetKey { provider: or(), slot: Some("env".into()), label: None, key: key.into(), activate: false }).await.unwrap_err();
    assert!(!e.message.contains(key), "{e}");

    // Nothing was stored by all of that.
    assert!(h.provider(&or()).await.keys.slots.is_empty());
    assert!(h.changes(&or()).is_empty() && h.changes(&ProviderId::OpenAi).is_empty());
    h.assert_never_said(&[key]);
}

#[tokio::test]
async fn a_base_url_is_validated_stored_shown_and_can_be_cleared() {
    setup();
    let h = Harness::start().await;
    let set = |url: Option<&str>| Request::SetProviderConfig { provider: or(), base_url: Some(url.map(str::to_string)) };

    for bad in ["http://openrouter.example/api/v1", "https://user:secret@proxy.example/v1", "https://proxy.example/v1?x=1", "proxy.example", ""] {
        let e = h.err(set(Some(bad))).await;
        assert_eq!(e.code, ErrorCode::BadRequest, "{bad}");
        assert!(!e.message.contains("secret"), "the refusal repeats the credentials: {e}");
    }
    assert!(h.changes(&or()).is_empty());

    h.ok(set(Some("https://proxy.example/api/v1/"))).await;
    let s = h.wait_changes(&or(), 1).await;
    assert_eq!(s.keys.base_url.as_deref(), Some("https://proxy.example/api/v1"));
    assert_eq!(h.provider(&or()).await.keys.base_url.as_deref(), Some("https://proxy.example/api/v1"));
    // The backend registry reads the same setting (by catalog slug).
    let stored = h.ok(Request::GetSetting { key: "providers.openrouter.base_url".into() }).await;
    assert_eq!(stored, Response::Setting(Some(serde_json::json!("https://proxy.example/api/v1"))));

    h.ok(Request::SetProviderConfig { provider: or(), base_url: None }).await;
    assert_eq!(h.changes(&or()).len(), 1, "no field given, nothing changes");
    h.ok(set(None)).await;
    assert_eq!(h.wait_changes(&or(), 2).await.keys.base_url, None);

    // Loopback http is allowed (a local proxy); a provider with no API key of its own is not configurable.
    h.ok(set(Some("http://127.0.0.1:8787/v1"))).await;
    assert_eq!(h.err(Request::SetProviderConfig { provider: ProviderId::OpenAi, base_url: Some(Some("https://x.example".into())) }).await.code, ErrorCode::BadRequest);
    assert_eq!(h.err(Request::SetProviderConfig { provider: ProviderId::Hosted("nope".into()), base_url: Some(None) }).await.code, ErrorCode::NotFound);
}

#[tokio::test]
async fn a_key_is_tested_with_one_authenticated_call_and_the_result_is_kept_on_the_slot() {
    setup();
    let h = Harness::start().await;
    let fake = Fake::start(200, r#"{"data":{"label":"x","limit":10,"limit_remaining":4.1,"usage":5.9}}"#).await;
    h.ok(Request::SetProviderConfig { provider: or(), base_url: Some(Some(format!("{}/api/v1", fake.url))) }).await;

    // No key yet: nothing to test, said once (not "a key of OpenRouter: add one first not found").
    let none = h.err(Request::TestKey { provider: or(), slot: None }).await;
    assert_eq!(none.code, ErrorCode::NotFound);
    assert_eq!(none.message, "OpenRouter has no key to test: add one first");
    assert!(fake.requests().is_empty());

    h.set_key(&or(), None, OR_KEY, false).await.unwrap();
    let Response::KeyChecked(check) = h.ok(Request::TestKey { provider: or(), slot: None }).await else { panic!("not a check") };
    assert!(check.ok, "{check:?}");
    assert_eq!(check.detail.as_deref(), Some("$4.10 left"));
    let reqs = fake.requests();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].starts_with("get /api/v1/key "), "{}", reqs[0]);
    assert!(reqs[0].contains(&format!("authorization: bearer {}", OR_KEY.to_lowercase())), "the key travels in the Authorization header");

    // The check is on the slot, in the list and in the pushed state.
    let slot = h.provider(&or()).await.keys.slots.remove(0);
    assert_eq!(slot.last_check.as_ref().map(|c| (c.ok, c.detail.clone())), Some((true, Some("$4.10 left".into()))));
    let pushed = h.changes(&or()).pop().unwrap();
    assert_eq!(pushed.keys.slots[0].last_check.as_ref().map(|c| c.ok), Some(true));

    // The provider rejects it: said plainly, kept, and without any text of the provider's own.
    fake.set(401, &format!(r#"{{"error":{{"message":"No auth credentials found for {OR_KEY}"}}}}"#));
    let Response::KeyChecked(check) = h.ok(Request::TestKey { provider: or(), slot: Some(DEFAULT_KEY.into()) }).await else { panic!() };
    assert!(!check.ok && check.message.contains("rejected") && check.detail.is_none(), "{check:?}");
    assert_eq!(h.provider(&or()).await.keys.slots[0].last_check.as_ref().map(|c| c.ok), Some(false));

    // A new value in the slot makes the old verdict stale.
    h.set_key(&or(), Some("Default"), OR_KEY_2, false).await.unwrap();
    h.ok(Request::SetKey { provider: or(), slot: Some(DEFAULT_KEY.into()), label: None, key: OR_KEY_2.into(), activate: false }).await;
    assert!(h.provider(&or()).await.keys.slots[0].last_check.is_none());

    // A slot that does not exist, and a server that is down.
    assert_eq!(h.err(Request::TestKey { provider: or(), slot: Some("ghost".into()) }).await.code, ErrorCode::NotFound);
    h.ok(Request::SetProviderConfig { provider: or(), base_url: Some(Some("http://127.0.0.1:1/api/v1".into())) }).await;
    let Response::KeyChecked(down) = h.ok(Request::TestKey { provider: or(), slot: None }).await else { panic!() };
    assert!(!down.ok && down.message == "Could not connect to the provider", "{down:?}");

    h.assert_never_said(&[OR_KEY, OR_KEY_2]);
}

#[tokio::test]
async fn other_providers_are_tested_against_their_model_list_and_gateway_only_ones_say_so() {
    setup();
    let h = Harness::start().await;
    let fake = Fake::start(200, r#"{"data":[]}"#).await;
    let xai = ProviderId::Xai;
    h.ok(Request::SetProviderConfig { provider: xai.clone(), base_url: Some(Some(format!("{}/v1", fake.url))) }).await;
    h.set_key(&xai, None, "xai-0123456789abcdefghij", false).await.unwrap();

    let Response::KeyChecked(c) = h.ok(Request::TestKey { provider: xai.clone(), slot: None }).await else { panic!() };
    assert!(c.ok, "{c:?}");
    let req = fake.requests().remove(0);
    assert!(req.starts_with("get /v1/models "), "{req}");
    assert!(req.contains("authorization: bearer xai-0123456789abcdefghij"));

    for (status, word) in [(403, "rejected"), (429, "rate limiting"), (500, "HTTP 500")] {
        fake.set(status, "no");
        let Response::KeyChecked(c) = h.ok(Request::TestKey { provider: xai.clone(), slot: None }).await else { panic!() };
        assert!(!c.ok && c.message.contains(word), "{status}: {c:?}");
    }

    // A provider Malachite knows no API of: testing its key is an error that points at OpenRouter.
    let quiet = gateway_only();
    h.set_key(&quiet, None, "quiet-key-0123456789abcdef", false).await.unwrap();
    let e = h.err(Request::TestKey { provider: quiet, slot: None }).await;
    assert!(e.message.contains("OpenRouter") && !e.message.contains("quiet-key"), "{e}");

    // The ChatGPT sign-in and the claude CLI have no key to test.
    assert_eq!(h.err(Request::TestKey { provider: ProviderId::OpenAi, slot: None }).await.code, ErrorCode::BadRequest);
    h.assert_never_said(&["xai-0123456789abcdefghij", "quiet-key-0123456789abcdef"]);
}

#[tokio::test]
async fn a_vertex_express_key_is_tested_with_count_tokens_and_a_studio_key_is_refused_there() {
    setup();
    let h = Harness::start().await;
    let fake = Fake::start(200, r#"{"totalTokens":1}"#).await;
    let vertex = ProviderId::from_slug("google-vertex");
    h.ok(Request::SetProviderConfig { provider: vertex.clone(), base_url: Some(Some(format!("{}/v1/publishers/google", fake.url))) }).await;
    // A Google AI Studio key (AIza...) is not one of Vertex AI's: the refusal says where it goes, without the key.
    let e = h.set_key(&vertex, None, "AIzaSyD-0123456789abcdefghijklmnopqrstu", false).await.expect_err("a misfit");
    assert!(e.message.contains("google-ai-studio") && !e.message.contains("AIzaSyD-0123"), "{e}");
    h.set_key(&vertex, None, "AQ.Ab8RN6-0123456789abcdefghijklmnop", false).await.unwrap();

    // No model list to read: countTokens of a model that works with Express keys, the key in its header.
    let Response::KeyChecked(c) = h.ok(Request::TestKey { provider: vertex.clone(), slot: None }).await else { panic!() };
    assert!(c.ok, "{c:?}");
    let req = fake.requests().remove(0);
    assert!(req.starts_with("post /v1/publishers/google/models/gemini-") && req.contains(":counttokens "), "{req}");
    assert!(req.contains("x-goog-api-key: aq.ab8rn6-0123456789abcdefghijklmnop") && !req.contains("authorization"), "{req}");

    // Google answers a bad key with 400; other statuses as for every provider.
    fake.set(400, r#"{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT","details":[{"reason":"API_KEY_INVALID"}]}}"#);
    let Response::KeyChecked(c) = h.ok(Request::TestKey { provider: vertex.clone(), slot: None }).await else { panic!() };
    assert!(!c.ok && c.message.contains("rejected"), "{c:?}");
    fake.set(429, "{}");
    let Response::KeyChecked(c) = h.ok(Request::TestKey { provider: vertex.clone(), slot: None }).await else { panic!() };
    assert!(!c.ok && c.message.contains("rate limiting"), "{c:?}");
    h.assert_never_said(&["AQ.Ab8RN6-0123456789abcdefghijklmnop", "AIzaSyD-0123456789abcdefghijklmnopqrstu"]);
}

#[tokio::test]
async fn the_search_providers_are_tested_through_their_own_clients() {
    setup();
    let h = Harness::start().await;
    let (brave, firecrawl) = (ProviderId::Hosted("brave-search".into()), ProviderId::Hosted("firecrawl".into()));

    let fake = Fake::start(200, r#"{"web":{"results":[]}}"#).await;
    h.ok(Request::SetProviderConfig { provider: brave.clone(), base_url: Some(Some(format!("{}/res/v1", fake.url))) }).await;
    h.set_key(&brave, None, "BSA-brave-key-0123456789", false).await.unwrap();
    let Response::KeyChecked(c) = h.ok(Request::TestKey { provider: brave.clone(), slot: None }).await else { panic!() };
    assert!(c.ok, "{c:?}");
    let req = fake.requests().remove(0);
    assert!(req.starts_with("get /res/v1/web/search?") && req.contains("x-subscription-token: bsa-brave-key-0123456789"), "{req}");

    fake.set(401, r#"{"error":"bad token BSA-brave-key-0123456789"}"#);
    let Response::KeyChecked(c) = h.ok(Request::TestKey { provider: brave.clone(), slot: None }).await else { panic!() };
    assert!(!c.ok && c.message.contains("rejected"), "{c:?}");

    let fc = Fake::start(200, r#"{"success":true,"data":{"remainingCredits":1482}}"#).await;
    h.ok(Request::SetProviderConfig { provider: firecrawl.clone(), base_url: Some(Some(format!("{}/v2", fc.url))) }).await;
    h.set_key(&firecrawl, None, "fc-key-0123456789abcdef", false).await.unwrap();
    let Response::KeyChecked(c) = h.ok(Request::TestKey { provider: firecrawl.clone(), slot: None }).await else { panic!() };
    assert!(c.ok && c.detail.as_deref() == Some("1,482 credits left"), "{c:?}");
    let req = fc.requests().remove(0);
    assert!(req.starts_with("get /v2/team/credit-usage ") && req.contains("authorization: bearer fc-key-0123456789abcdef"), "{req}");

    fc.set(402, r#"{"error":"Payment required, key fc-key-0123456789abcdef"}"#);
    let Response::KeyChecked(c) = h.ok(Request::TestKey { provider: firecrawl.clone(), slot: None }).await else { panic!() };
    assert!(!c.ok, "{c:?}");
    h.assert_never_said(&["BSA-brave-key-0123456789", "fc-key-0123456789abcdef"]);
}

/// A fresh daemon has OpenRouter's backend but no key for it: the auth status must say signed out (it used to say
/// "Built-in backend: no sign-in needed", also after a restart with a stored key), and the provider's own line must
/// not tell people to add "an OpenRouter key, or an OpenRouter key".
#[tokio::test]
async fn the_gateway_without_a_key_is_signed_out_and_says_what_to_add_once() {
    setup();
    let h = Harness::start().await;
    let status = |r: Response| match r {
        Response::AuthStatus(v) => v.into_iter().find(|s| s.provider == or()).map(|s| s.state).expect("OpenRouter is in the auth status"),
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(status(h.ok(Request::AuthStatus).await), AuthState::SignedOut);

    let note = h.provider(&or()).await.note.unwrap();
    assert_eq!(note.matches("OpenRouter key").count(), 1, "{note}");

    h.set_key(&or(), None, OR_KEY, false).await.unwrap();
    assert!(matches!(status(h.ok(Request::AuthStatus).await), AuthState::SignedIn { .. }));
    h.assert_never_said(&[OR_KEY]);
}
