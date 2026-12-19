//! The mock's skills, cards and media (`mock/skills.rs`) behave like mlcd's: the state machine, the card rules, the
//! restarts-free parts of the hold, and the showcase's `#skills-lab`.

use futures::StreamExt;
use futures::channel::mpsc::UnboundedReceiver;
use mlc_protocol::decision::*;
use mlc_protocol::skills::*;
use mlc_protocol::*;
use mlc_ui_state::*;
use std::time::Duration;

fn fast(seed: MockSeed) -> MockSource { MockSource::with_seed(MockOptions { word_delay: Duration::ZERO, seed_demo: true, permission_every: 0 }, seed) }

async fn call(src: &MockSource, req: Request) -> Response { src.call(req).await.expect("request failed") }

async fn fails(src: &MockSource, req: Request) -> String { src.call(req).await.expect_err("the request should be refused") }

async fn until(rx: &mut UnboundedReceiver<SourceEvent>, mut stop: impl FnMut(&Event) -> bool) -> Vec<Event> {
    let mut out = Vec::new();
    let fut = async {
        while let Some(ev) = rx.next().await {
            if let SourceEvent::Event(ev) = ev {
                let done = stop(&ev);
                out.push(ev);
                if done {
                    return;
                }
            }
        }
        panic!("event stream ended");
    };
    tokio::time::timeout(Duration::from_secs(10), fut).await.expect("timed out waiting for event");
    out
}

async fn sage(src: &MockSource) -> AgentInfo {
    let Response::Agents(list) = call(src, Request::ListAgents { category: None }).await else { panic!() };
    list.into_iter().find(|a| a.spec.name == "Sage").expect("Sage is in the showcase")
}

async fn shelf(src: &MockSource, agent: AgentId) -> Vec<SkillEntry> {
    let Response::Skills(s) = call(src, Request::SkillList { agent }).await else { panic!() };
    s
}

async fn cards(src: &MockSource, agent: AgentId, pending_only: bool) -> Vec<Decision> {
    let Response::OwnerDecisions(d) = call(src, Request::ListDecisions { category: None, agent: Some(agent), pending_only }).await else { panic!() };
    d
}

#[tokio::test]
async fn the_showcase_shelf_has_every_state_and_the_cards_match() {
    let src = fast(MockSeed::Showcase);
    let sage = sage(&src).await;
    let list = shelf(&src, sage.id).await;
    let state = |n: &str| list.iter().find(|e| e.name == n).unwrap_or_else(|| panic!("{n}")).state;
    assert_eq!(state("pdf-tools"), SkillState::Loaded);
    assert_eq!(state("git-helpers"), SkillState::Scanned);
    assert_eq!(state("web-research"), SkillState::Held);
    assert_eq!(state("changelog-writer"), SkillState::Proposed);
    assert_eq!(state("quick-setup"), SkillState::Blocked);
    assert_eq!(state("old-notes"), SkillState::Denied);
    assert_eq!(state("data-viz"), SkillState::Installed);
    assert_eq!(list.iter().find(|e| e.name == "quick-setup").unwrap().risk, SkillRisk::Harmful);
    assert!(list.windows(2).all(|w| w[0].name < w[1].name), "name order");

    // The held skill points at a pending grant card that agrees with the entry.
    let held = list.iter().find(|e| e.name == "web-research").unwrap();
    let pending = cards(&src, sage.id, true).await;
    assert_eq!(pending.len(), 3, "a skill grant, a plan and a form");
    let grant = pending.iter().find(|d| Some(d.id) == held.decision).expect("the held skill's card is pending");
    let DecisionKind::SkillGrant { card } = &grant.kind else { panic!() };
    assert_eq!((card.skill.as_str(), card.requested.clone()), ("web-research", held.requested.clone()));
    assert!(card.requested.network && !card.plan.steps.is_empty());
    assert!(pending.iter().any(|d| matches!(d.kind, DecisionKind::Plan { .. })) && pending.iter().any(|d| matches!(d.kind, DecisionKind::Form { .. })));

    // Only the loaded skill's commands are offered to the composer.
    let Response::SkillCommands(cmds) = call(&src, Request::SkillCommands { agent: sage.id }).await else { panic!() };
    assert!(cmds.iter().all(|c| c.skill == "pdf-tools") && cmds.iter().any(|c| c.slash() == "/pdf-tools:extract"), "{cmds:?}");

    // Other agents have their own (empty) shelf.
    let Response::Agents(all) = call(&src, Request::ListAgents { category: None }).await else { panic!() };
    let other = all.iter().find(|a| a.id != sage.id).unwrap();
    assert!(shelf(&src, other.id).await.is_empty());
}

#[tokio::test]
async fn held_then_approved_loads_for_good_and_narrowing_is_enforced() {
    let src = fast(MockSeed::Showcase);
    let sage = sage(&src).await;
    let pending = cards(&src, sage.id, true).await;
    let grant = pending.iter().find(|d| matches!(d.kind, DecisionKind::SkillGrant { .. })).unwrap();
    let mut events = src.events();

    // A grant can only narrow: asking for more is refused and nothing changes.
    let wider = SkillGrants { network: true, tools: vec!["web_fetch".into(), "bash".into()], paths: vec![] };
    let e = fails(&src, Request::AnswerDecision { id: grant.id, answer: DecisionAnswer::Approve { edited_plan: None, grants: Some(wider), note: None } }).await;
    assert!(e.contains("narrow"), "{e}");
    assert_eq!(cards(&src, sage.id, true).await.len(), 3);

    // Narrowed: no network, one tool.
    let narrow = SkillGrants { network: false, tools: vec!["web_fetch".into()], paths: vec![] };
    let Response::OwnerDecision(d) = call(&src, Request::AnswerDecision { id: grant.id, answer: DecisionAnswer::Approve { edited_plan: None, grants: Some(narrow.clone()), note: None } }).await else { panic!() };
    assert!(matches!(&d.state, DecisionState::Approved { grants: Some(g), .. } if *g == narrow));
    let evs = until(&mut events, |e| matches!(e, Event::SkillsChanged { .. })).await;
    assert!(evs.iter().any(|e| matches!(e, Event::DecisionChanged(x) if x.id == grant.id)), "the card change is published");
    let entry = shelf(&src, sage.id).await.into_iter().find(|e| e.name == "web-research").unwrap();
    assert_eq!((entry.state, entry.granted.clone(), entry.decision), (SkillState::Loaded, narrow, None));
    assert!(entry.loaded_ms.is_some());

    // A card answers once; a loaded skill never leaves the shelf.
    let e = fails(&src, Request::AnswerDecision { id: grant.id, answer: DecisionAnswer::Reject { reason: None } }).await;
    assert!(e.contains("already answered"), "{e}");
    let e = fails(&src, Request::SkillRemove { agent: sage.id, name: "web-research".into() }).await;
    assert!(e.contains("new agent"), "{e}");
    let e = fails(&src, Request::SkillLoad { agent: sage.id, name: "web-research".into() }).await;
    assert!(e.contains("cannot be loaded"), "{e}");
}

#[tokio::test]
async fn rejecting_a_grant_denies_the_skill_and_it_can_be_asked_again() {
    let src = fast(MockSeed::Showcase);
    let sage = sage(&src).await;
    let pending = cards(&src, sage.id, true).await;
    let grant = pending.iter().find(|d| matches!(d.kind, DecisionKind::SkillGrant { .. })).unwrap();
    call(&src, Request::AnswerDecision { id: grant.id, answer: DecisionAnswer::Reject { reason: Some("not now".into()) } }).await;
    let e = shelf(&src, sage.id).await.into_iter().find(|e| e.name == "web-research").unwrap();
    assert_eq!(e.state, SkillState::Denied);
    assert_eq!(e.reason.as_deref(), Some("not now"));
    // Denied -> Proposed (and, with no delay in the mock, straight on to a new card).
    let Response::Skill(again) = call(&src, Request::SkillLoad { agent: sage.id, name: "web-research".into() }).await else { panic!() };
    assert_eq!(again.state, SkillState::Proposed);
    let after = shelf(&src, sage.id).await.into_iter().find(|e| e.name == "web-research").unwrap();
    assert_eq!(after.state, SkillState::Held);
    assert!(after.decision.is_some_and(|id| id != grant.id), "a new card, not the old one");
}

#[tokio::test]
async fn a_blocked_skill_needs_its_exact_name_and_a_new_load() {
    let src = fast(MockSeed::Showcase);
    let sage = sage(&src).await;
    let e = fails(&src, Request::SkillLoad { agent: sage.id, name: "quick-setup".into() }).await;
    assert!(e.contains("blocked"), "{e}");
    for typed in ["", "quick", "Quick-Setup", "quick-setup "] {
        let e = fails(&src, Request::SkillOverride { agent: sage.id, name: "quick-setup".into(), typed: typed.into() }).await;
        assert!(e.contains("exactly"), "{typed:?}: {e}");
    }
    assert_eq!(shelf(&src, sage.id).await.iter().find(|e| e.name == "quick-setup").unwrap().state, SkillState::Blocked);
    let Response::Skill(e) = call(&src, Request::SkillOverride { agent: sage.id, name: "quick-setup".into(), typed: "quick-setup".into() }).await else { panic!() };
    assert_eq!(e.state, SkillState::Scanned, "the override unblocks, it does not load");
    let Response::SkillDetail(d) = call(&src, Request::SkillShow { agent: sage.id, name: "quick-setup".into() }).await else { panic!() };
    assert!(d.history.iter().any(|h| h.note.contains("override")), "the override is logged");
    // The scan itself is unchanged: the card will say Harmful.
    assert_eq!(d.scan.risk, SkillRisk::Harmful);
    call(&src, Request::SkillLoad { agent: sage.id, name: "quick-setup".into() }).await;
    let held = shelf(&src, sage.id).await.into_iter().find(|e| e.name == "quick-setup").unwrap();
    assert_eq!(held.state, SkillState::Held);
    let card = cards(&src, sage.id, true).await.into_iter().find(|d| Some(d.id) == held.decision).unwrap();
    let DecisionKind::SkillGrant { card } = card.kind else { panic!() };
    assert!(card.overridden && card.risk == SkillRisk::Harmful);
}

#[tokio::test]
async fn install_rates_by_source_and_a_harmless_skill_loads_by_itself() {
    let src = fast(MockSeed::Showcase);
    let sage = sage(&src).await;
    let install = |s: &str| Request::SkillInstall { agent: sage.id, source: s.into(), subdir: None, load: false };
    let Response::Skills(list) = call(&src, install("example/pdf-notes")).await else { panic!() };
    assert_eq!((list[0].name.as_str(), list[0].state, list[0].risk), ("pdf-notes", SkillState::Scanned, SkillRisk::Harmless));
    let Response::Skills(list) = call(&src, install("https://github.com/someone/evil-installer")).await else { panic!() };
    assert_eq!((list[0].state, list[0].risk), (SkillState::Blocked, SkillRisk::Harmful));
    let Response::Skills(list) = call(&src, install("someone/web-scraper")).await else { panic!() };
    assert_eq!((list[0].state, list[0].risk), (SkillState::Scanned, SkillRisk::Caution));
    assert!(list[0].requested.network);

    // Same source again, bad sources.
    assert!(fails(&src, install("example/pdf-notes")).await.contains("already on the shelf"));
    assert!(fails(&src, install("not a source")).await.contains("BadRequest"));
    assert!(fails(&src, install("http://insecure.example/x")).await.contains("BadRequest"));

    // Harmless with nothing requested: the plan is recorded and it loads without a card.
    let before = cards(&src, sage.id, false).await.len();
    call(&src, Request::SkillLoad { agent: sage.id, name: "pdf-notes".into() }).await;
    let e = shelf(&src, sage.id).await.into_iter().find(|e| e.name == "pdf-notes").unwrap();
    assert_eq!(e.state, SkillState::Loaded);
    assert_eq!(cards(&src, sage.id, false).await.len(), before, "no card for a harmless skill");
    let Response::SkillDetail(d) = call(&src, Request::SkillShow { agent: sage.id, name: "pdf-notes".into() }).await else { panic!() };
    assert!(d.plan.is_some(), "the plan is recorded");
    // Install with load: a cautious skill ends up held behind a card.
    let Response::Skills(list) = call(&src, Request::SkillInstall { agent: sage.id, source: "someone/net-tools".into(), subdir: None, load: true }).await else { panic!() };
    assert_eq!(list[0].state, SkillState::Proposed);
    assert_eq!(shelf(&src, sage.id).await.iter().find(|e| e.name == "net-tools").unwrap().state, SkillState::Held);
}

#[tokio::test]
async fn removing_a_held_skill_expires_its_card() {
    let src = fast(MockSeed::Showcase);
    let sage = sage(&src).await;
    let held = shelf(&src, sage.id).await.into_iter().find(|e| e.name == "web-research").unwrap();
    call(&src, Request::SkillRemove { agent: sage.id, name: "web-research".into() }).await;
    assert!(shelf(&src, sage.id).await.iter().all(|e| e.name != "web-research"));
    let card = cards(&src, sage.id, false).await.into_iter().find(|d| Some(d.id) == held.decision).unwrap();
    assert!(matches!(card.state, DecisionState::Expired { .. }), "{:?}", card.state);
    assert!(fails(&src, Request::SkillRemove { agent: sage.id, name: "web-research".into() }).await.contains("NotFound"));
}

#[tokio::test]
async fn forms_are_checked_and_plans_can_be_edited() {
    let src = fast(MockSeed::Showcase);
    let sage = sage(&src).await;
    let pending = cards(&src, sage.id, true).await;
    let form = pending.iter().find(|d| matches!(d.kind, DecisionKind::Form { .. })).unwrap();
    let plan = pending.iter().find(|d| matches!(d.kind, DecisionKind::Plan { .. })).unwrap();
    let text = |id: &str, v: &str| FormAnswer { id: id.into(), value: AnswerValue::Text(v.into()) };

    // A required answer is missing, a choice is not an option, a number is out of range: nothing is stored.
    for bad in [
        vec![],
        vec![text("scope", "Everything"), FormAnswer { id: "limit".into(), value: AnswerValue::Num(5.0) }],
        vec![text("scope", "PDFs and the web"), FormAnswer { id: "limit".into(), value: AnswerValue::Num(500.0) }],
        vec![text("nope", "x")],
    ] {
        assert!(fails(&src, Request::AnswerDecision { id: form.id, answer: DecisionAnswer::Answers { answers: bad } }).await.contains("BadRequest"));
    }
    assert!(cards(&src, sage.id, true).await.iter().any(|d| d.id == form.id));
    // A form is not approved, a plan takes no answers.
    assert!(fails(&src, Request::AnswerDecision { id: form.id, answer: DecisionAnswer::Approve { edited_plan: None, grants: None, note: None } }).await.contains("BadRequest"));
    assert!(fails(&src, Request::AnswerDecision { id: plan.id, answer: DecisionAnswer::Answers { answers: vec![] } }).await.contains("BadRequest"));

    let good = vec![text("scope", "PDFs and the web"), FormAnswer { id: "limit".into(), value: AnswerValue::Num(12.0) }];
    let Response::OwnerDecision(d) = call(&src, Request::AnswerDecision { id: form.id, answer: DecisionAnswer::Answers { answers: good } }).await else { panic!() };
    let DecisionState::Answered { answers } = d.state else { panic!() };
    assert!(answers.iter().any(|a| a.id == "tests"), "the default of an unanswered question is kept");

    // An edited plan is validated, and stored.
    let DecisionKind::Plan { plan: original } = &plan.kind else { panic!() };
    let mut empty = original.clone();
    empty.steps.clear();
    assert!(fails(&src, Request::AnswerDecision { id: plan.id, answer: DecisionAnswer::Approve { edited_plan: Some(empty), grants: None, note: None } }).await.contains("BadRequest"));
    let mut edited = original.clone();
    edited.steps.remove(2);
    let Response::OwnerDecision(d) = call(&src, Request::AnswerDecision { id: plan.id, answer: DecisionAnswer::Approve { edited_plan: Some(edited.clone()), grants: None, note: None } }).await else { panic!() };
    assert!(matches!(d.state, DecisionState::Approved { edited: true, .. }));
    assert!(matches!(&d.kind, DecisionKind::Plan { plan } if *plan == edited));
}

#[tokio::test]
async fn files_in_the_showcase_are_what_their_name_says() {
    let src = fast(MockSeed::Showcase);
    let sage = sage(&src).await;
    let Response::Messages(msgs) = call(&src, Request::History { room: sage.room, before: None, limit: 100 }).await else { panic!() };
    let files: Vec<Attachment> = msgs.iter().flat_map(|m| m.parts.iter()).filter_map(|p| if let Part::Attachment { attachment } = p { Some(attachment.clone()) } else { None }).collect();
    let mime = |n: &str| files.iter().find(|a| a.name == n).unwrap_or_else(|| panic!("{n}")).mime.clone();
    assert_eq!(mime("poster.png"), "image/png");
    assert_eq!(mime("scan-done.wav"), "audio/wav");
    assert_eq!(mime("walkthrough.mp4").split('/').next(), Some("video"));
    assert_eq!(mime("audit-report.pdf"), "application/pdf");
    assert_eq!(mime("scan-table.csv"), "text/csv");
    assert_eq!(mime("scan.json"), "application/json");
    assert!(mime("skills-pack.zip").contains("zip"));
    assert!(files.iter().filter(|a| a.mime == "image/png").count() >= 3, "several images to step through in the lightbox");
    // The bytes are readable.
    let png = files.iter().find(|a| a.name == "poster.png").unwrap();
    let Response::AttachmentFile { path, size } = call(&src, Request::ReadAttachment { id: png.id.clone() }).await else { panic!() };
    assert_eq!(std::fs::metadata(path).unwrap().len(), size);
    // Cards referenced by messages exist, and the held permission was asked three times with one signature.
    let ids: Vec<DecisionId> = msgs.iter().flat_map(|m| m.parts.iter()).filter_map(|p| if let Part::Decision { decision, .. } = p { Some(*decision) } else { None }).collect();
    let all = cards(&src, sage.id, false).await;
    assert!(ids.len() >= 4 && ids.iter().all(|id| all.iter().any(|d| d.id == *id)));
    let Response::Permissions(perms) = call(&src, Request::ListPermissions { category: None }).await else { panic!() };
    let mine: Vec<_> = perms.iter().filter(|p| p.agent == sage.id).collect();
    assert_eq!(mine.len(), 3);
    assert!(mine.iter().all(|p| p.signature == mine[0].signature));
    assert!(matches!(call(&src, Request::MediaTools).await, Response::MediaTools(t) if t.find(mlc_protocol::media::MediaEngine::Magick).is_none() && t.find(mlc_protocol::media::MediaEngine::Sips).is_some()));
}

/// Say `text` to `agent` and wait for the reply to finish.
async fn say(src: &MockSource, agent: &AgentInfo, text: &str) -> Message {
    let mut rx = src.events();
    call(src, Request::PostMessage { room: agent.room, text: text.into(), attachments: vec![] }).await;
    let evs = until(&mut rx, |e| matches!(e, Event::MessageFinished { room, .. } if *room == agent.room)).await;
    let id = evs.iter().rev().find_map(|e| if let Event::MessageFinished { id, .. } = e { Some(*id) } else { None }).unwrap();
    let Response::Messages(msgs) = call(src, Request::History { room: agent.room, before: None, limit: 100 }).await else { panic!() };
    msgs.into_iter().find(|m| m.id == id).unwrap()
}

#[tokio::test]
async fn prompts_trigger_scripted_turns() {
    let src = fast(MockSeed::Showcase);
    let sage = sage(&src).await;

    let m = say(&src, &sage, "please send an image and some audio").await;
    let kinds: Vec<_> = m.parts.iter().filter_map(|p| if let Part::Attachment { attachment } = p { Some(attachment.mime.clone()) } else { None }).collect();
    assert_eq!(kinds, ["image/png", "audio/wav"], "{:?}", m.parts);
    assert_eq!(m.status, MessageStatus::Complete);

    let before = cards(&src, sage.id, true).await.len();
    let m = say(&src, &sage, "write a plan first").await;
    assert!(m.parts.iter().any(|p| matches!(p, Part::Decision { class: DecisionClass::Plan, .. })));
    assert!(m.parts.iter().any(|p| matches!(p, Part::ToolResult { output, .. } if output.starts_with("HELD:"))), "the tool does not block");
    let m = say(&src, &sage, "ask me a question").await;
    assert!(m.parts.iter().any(|p| matches!(p, Part::Decision { class: DecisionClass::Form, .. })));
    assert_eq!(cards(&src, sage.id, true).await.len(), before + 2);

    // "install the skill X and load it": installed, planned, held behind one card; the card is in this reply.
    let m = say(&src, &sage, "install the skill someone/net-kit from github and load it").await;
    assert!(m.parts.iter().any(|p| matches!(p, Part::Decision { class: DecisionClass::SkillGrant, .. })), "{:?}", m.parts);
    assert_eq!(shelf(&src, sage.id).await.iter().find(|e| e.name == "net-kit").map(|e| e.state), Some(SkillState::Held));
    assert_eq!(cards(&src, sage.id, true).await.len(), before + 3, "one card, not two");
    // The same prompt again does not crash or duplicate: the second install is refused and says so.
    let m = say(&src, &sage, "install the skill someone/net-kit again").await;
    assert!(m.parts.iter().any(|p| matches!(p, Part::ToolResult { is_error: true, .. })));
    assert_eq!(cards(&src, sage.id, true).await.len(), before + 3);

    // Ordinary prompts keep the ordinary turn.
    let m = say(&src, &sage, "hello there").await;
    assert!(m.parts.iter().any(|p| matches!(p, Part::ToolCall { name, .. } if name == "grep")));
}
