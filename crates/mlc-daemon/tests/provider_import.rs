//! Keys found in the user's shell files: shown as detected, usable, and copied into Malachite's store on request
//! (docs/specs/providers.md §6.4). The shell home is a temp directory with a fake `.zshrc`; nothing of the real home
//! is read.

mod provider_common;

use mlc_protocol::*;
use provider_common::{Fake, Harness, isolate};

const OR_A: &str = "sk-or-v1-aaaaaaaaaaaaaaaaaaaaaaaa1111";
const OR_B: &str = "sk-or-v1-bbbbbbbbbbbbbbbbbbbbbbbb2222";
const XAI: &str = "xai-cccccccccccccccccccccccc3333";
const BRAVE: &str = "BSA-dddddddddddddddddddd4444";

fn zshrc() -> String {
    format!(
        "# my shell\n\
         export OPEN_ROUTER_API_KEY=\"{OR_A}\"\n\
         export OPENROUTER_API_KEY='{OR_B}'\n\
         export XAI_API_KEY={XAI}\n\
         export BRAVE_SEARCH_API_KEY=\"{BRAVE}\"\n\
         export BRAVE_API_KEY=\"{BRAVE}\"\n\
         export FIRECRAWL_API_KEY=\"$(pass show firecrawl)\"\n\
         source ~/.secrets\n"
    )
}

fn setup() { isolate(Some(&zshrc())); }

fn or() -> ProviderId { ProviderId::OpenRouter }
fn brave() -> ProviderId { ProviderId::Hosted("brave-search".into()) }
fn firecrawl() -> ProviderId { ProviderId::Hosted("firecrawl".into()) }

fn imported(r: &ImportReport, p: &ProviderId) -> Vec<String> { r.imported.iter().filter(|(id, _)| id == p).map(|(_, s)| s.clone()).collect() }

async fn import(h: &Harness, vars: &[&str]) -> ImportReport {
    match h.ok(Request::ImportDetectedKeys { vars: vars.iter().map(|v| v.to_string()).collect() }).await {
        Response::Imported(r) => r,
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn a_key_exported_in_a_shell_file_is_listed_as_detected_and_counts_as_a_key() {
    setup();
    let h = Harness::start().await;
    let s = h.provider(&or()).await;
    let vars: Vec<&str> = s.keys.detected.iter().map(|d| d.var.as_str()).collect();
    assert_eq!(vars, ["OPEN_ROUTER_API_KEY", "OPENROUTER_API_KEY"]);
    assert!(matches!(&s.keys.detected[0].source, KeySource::ShellRc { file, .. } if file == "~/.zshrc"), "{:?}", s.keys.detected[0].source);
    assert_eq!(s.keys.detected[0].hint, "…1111");
    assert!(s.keys.detected.iter().all(|d| !d.saved));
    assert_eq!(s.reach, Reach::Direct, "a detected key is usable at once");
    assert!(s.keys.slots.iter().any(|k| matches!(k.source, KeySource::ShellRc { .. })), "and shows as a slot with its source");

    // A line that needs a shell to know its value is not a key.
    let fc = h.provider(&firecrawl()).await;
    assert!(fc.keys.detected.is_empty() && fc.reach == Reach::Unavailable, "{:?}", fc.keys.detected);

    // Providers reached through OpenRouter see the detected key too.
    let quiet = h.providers(false).await.into_iter().find(|p| matches!(p.id, ProviderId::Hosted(_)) && p.entry.as_ref().is_some_and(|e| e.kind == ProviderKind::Chat && e.direct.is_none() && !e.uses_google_adc() && !e.is_grok_backend())).unwrap();
    assert_eq!(quiet.reach, Reach::Gateway);

    // Shell-backed keys are not Malachite's to delete.
    let slot = s.keys.slots.iter().find(|k| matches!(k.source, KeySource::ShellRc { .. })).unwrap().id.clone();
    let e = h.err(Request::RemoveKey { provider: or(), slot }).await;
    assert!(e.message.contains(".zshrc") && !e.message.contains(OR_A), "{e}");
    h.assert_never_said(&[OR_A, OR_B, XAI, BRAVE]);
}

#[tokio::test]
async fn importing_copies_each_distinct_key_once_and_skips_what_is_already_saved() {
    setup();
    let h = Harness::start().await;
    let r = import(&h, &[]).await;

    // OpenRouter has two different keys under its two names: both are kept, in slots of their own.
    let or_slots = imported(&r, &or());
    assert_eq!(or_slots.len(), 2, "{r:?}");
    assert_ne!(or_slots[0], or_slots[1], "the second key must not replace the first");
    assert_eq!(imported(&r, &ProviderId::Xai).len(), 1);
    // Brave has one key under two names: saved once, and the second name says why it was skipped.
    assert_eq!(imported(&r, &brave()).len(), 1);
    let dup = r.skipped.iter().find(|(v, _)| v == "BRAVE_API_KEY").unwrap_or_else(|| panic!("{r:?}"));
    assert!(dup.1.contains("already saved"), "{dup:?}");
    assert!(r.imported.iter().all(|(p, _)| *p != firecrawl()), "the command substitution was not run: {r:?}");

    // Stored now, labelled with where they came from, active is the first; the detected entries say saved.
    let s = h.wait_changes(&or(), 1).await;
    let stored: Vec<&KeySlot> = s.keys.slots.iter().filter(|k| k.source == KeySource::Stored).collect();
    assert_eq!(stored.len(), 2);
    assert_eq!(stored[0].label, "from ~/.zshrc");
    assert_eq!(s.keys.active.as_deref(), Some(stored[0].id.as_str()));
    let listed = h.provider(&or()).await;
    assert!(listed.keys.detected.iter().all(|d| d.saved));
    h.wait_changes(&ProviderId::Xai, 1).await;
    h.wait_changes(&brave(), 1).await;

    // Running it again changes nothing.
    let again = import(&h, &[]).await;
    assert!(again.imported.is_empty(), "{again:?}");
    assert!(again.skipped.iter().any(|(v, why)| v == "OPEN_ROUTER_API_KEY" && why.contains("already saved")), "{again:?}");
    assert_eq!(h.provider(&or()).await.keys.slots.iter().filter(|k| k.source == KeySource::Stored).count(), 2);

    // The stored copy is the key from the file: the fake provider sees exactly that value.
    let fake = Fake::start(200, r#"{"data":{"limit_remaining":1.5}}"#).await;
    h.ok(Request::SetProviderConfig { provider: or(), base_url: Some(Some(format!("{}/api/v1", fake.url))) }).await;
    for (slot, key) in [(&or_slots[0], OR_A), (&or_slots[1], OR_B)] {
        let Response::KeyChecked(c) = h.ok(Request::TestKey { provider: or(), slot: Some(slot.clone()) }).await else { panic!() };
        assert!(c.ok, "{c:?}");
        let req = fake.requests().pop().unwrap();
        assert!(req.contains(&format!("authorization: bearer {}", key.to_lowercase())), "slot {slot} should hold {}", &key[..8]);
    }
    h.assert_never_said(&[OR_A, OR_B, XAI, BRAVE]);
}

#[tokio::test]
async fn an_import_can_be_limited_to_named_variables_and_unknown_names_are_reported() {
    setup();
    let h = Harness::start().await;
    let r = import(&h, &["XAI_API_KEY", "NOPE_API_KEY"]).await;
    assert_eq!(r.imported.len(), 1, "{r:?}");
    assert_eq!(r.imported[0].0, ProviderId::Xai);
    assert!(r.skipped.iter().any(|(v, why)| v == "NOPE_API_KEY" && why.contains("no key with this name")), "{r:?}");
    assert!(h.provider(&or()).await.keys.slots.iter().all(|k| k.source != KeySource::Stored), "OpenRouter was not asked for");
    assert!(h.changes(&or()).is_empty());
    h.assert_never_said(&[XAI]);
}
