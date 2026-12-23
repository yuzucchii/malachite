//! Approval timeouts, recommended options, detach and approving ahead (docs/specs/autonomy.md §5) on a `Core`
//! without actors. `sweep(core, now)` is the manual clock: it is called with a time in the future.

use super::*;
use crate::skills::with_state;
use mlc_agent::{AgentCtx, ReplyState};
use serde_json::json;

const MIN: u64 = 60_000;

struct Fx {
    _dir: tempfile::TempDir,
    core: Arc<Core>,
    info: AgentInfo,
    ctx: AgentCtx,
}

fn fx() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let store = mlc_store::Store::open(base.join("t.db")).unwrap();
    let cat = Category { id: CategoryId::new(), name: "p".into(), root: base.clone(), position: 0, created_ms: 1 };
    store.insert_category(&cat).unwrap();
    let ch = Channel { id: ChannelId::new(), category: cat.id, name: "general".into(), kind: ChannelKind::Text, topic: None, position: 0, created_ms: 1, icon: None, icon_color: None };
    store.insert_channel(&ch).unwrap();
    let id = AgentId::new();
    let workdir = base.join("work").join(id.to_string());
    std::fs::create_dir_all(&workdir).unwrap();
    let info = AgentInfo {
        id,
        category: cat.id,
        room: Room::channel(ch.id),
        spec: AgentSpec {
            name: "alpha".into(),
            provider: ProviderId::Custom("mock".into()),
            model: "echo".into(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: Default::default(),
        },
        state: AgentState::Idle,
        branch: "agent/alpha-0001".into(),
        workdir,
        input_tokens: 0,
        output_tokens: 0,
        created_ms: 1,
        meta: Default::default(),
    };
    store.insert_agent(&info).unwrap();
    let auth = mlc_auth::AuthManager::new(vec![], Arc::new(mlc_auth::MemoryTokenStore::new()));
    let cfg = crate::config::DaemonConfig::with_data_dir(&base);
    let core = Arc::new(Core::new(cfg, store, mlc_policy::Policy::new(), auth, Default::default()));
    let ctx = AgentCtx::from_info(&info);
    Fx { _dir: dir, core, info, ctx }
}

impl Fx {
    async fn set(&self, key: &str, value: Value) -> RpcResult<Response> {
        crate::handlers::handle(&self.core, Request::SetSetting { key: key.into(), value }).await
    }
    fn request(&self, command: &str) -> PermissionRequest {
        PermissionRequest {
            id: PermissionId::new(),
            agent: self.info.id,
            category: self.info.category,
            subject: PermissionSubject::Command { command: command.into(), cwd: self.info.workdir.clone() },
            reason: "asked".into(),
            signature: command.into(),
            resolution: PermissionResolution::Pending,
            created_ms: now_ms(),
            deadline_ms: None,
            recommended: None,
            decided_by_timeout: false,
        }
    }
    /// Ask in the background; answers the resolution when it comes.
    fn ask(&self, command: &str) -> tokio::task::JoinHandle<(PermissionResolution, bool)> {
        let (core, req) = (self.core.clone(), self.request(command));
        tokio::spawn(async move { core.request_permission_ex(req).await })
    }
    async fn pending_card(&self, signature: &str) -> PermissionRequest {
        for _ in 0..200 {
            if let Some(p) = self.core.store.list_pending_permissions(None).unwrap().into_iter().find(|p| p.signature == signature) {
                return p;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no card for {signature}");
    }
    fn decisions(&self) -> Vec<Decision> { crate::skills::read_decisions(&self.core, self.info.id).unwrap() }
    fn room_text(&self) -> Vec<String> { self.core.history(self.ctx.room, None, 200).unwrap().iter().map(|m| m.text()).collect() }
    fn notices(&self) -> Vec<String> { crate::skills::notices_take(&self.core, self.info.id) }
}

fn plan_input() -> PlanInput { PlanInput { goal: "tidy the repo".into(), steps: vec![PlanStep { what: "list files".into(), ..Default::default() }], ..Default::default() } }

fn form() -> Form {
    Form::from_tool_input(
        &json!({"questions":[
            {"id":"db","type":"choice","label":"Which database?","options":["postgres","sqlite"]},
            {"id":"name","type":"text","label":"Name?"},
            {"id":"port","type":"number","label":"Port?","recommended":8080},
            {"id":"sure","type":"yes_no","label":"Sure?","required":false}
        ]}),
        FormTier::Open,
    )
    .unwrap()
}

#[test]
fn every_prompt_recommends_an_option() {
    let f = fx();
    let rec = |subject: PermissionSubject| {
        let mut r = f.request("x");
        r.subject = subject;
        recommend_permission(&f.core, &r)
    };
    let cmd = |c: &str| PermissionSubject::Command { command: c.into(), cwd: f.info.workdir.clone() };
    // Asked in Workspace-write, allowed in Full-auto: Allow once.
    assert_eq!(rec(cmd("docker ps")), Recommended::AllowOnce);
    // Strict (asked even in Full-auto): Deny.
    assert!(matches!(rec(cmd("ln -s \"$X\" z")), Recommended::Deny { .. }));
    assert!(matches!(rec(PermissionSubject::WriteOutside { path: "/etc/hosts".into() }), Recommended::Deny { .. }));
    assert!(matches!(rec(PermissionSubject::Network { host: "example.com".into() }), Recommended::Deny { .. }));
    assert!(matches!(rec(PermissionSubject::Tool { name: "schedule_add".into(), input: json!({}) }), Recommended::Deny { .. }));
    assert_eq!(recommend_plan(IfNoAnswer::Approve), Recommended::Approve);
    assert_eq!(recommend_plan(IfNoAnswer::Reject), Recommended::Reject);
    let Recommended::Answers { answers } = recommend_form(&form()) else { panic!() };
    let get = |id: &str| answers.iter().find(|a| a.id == id).map(|a| a.value.clone());
    assert_eq!(get("db"), Some(AnswerValue::Text("postgres".into())), "a choice without one: the first option");
    assert_eq!(get("name"), Some(AnswerValue::Text(NO_ANSWER_TEXT.into())));
    assert_eq!(get("port"), Some(AnswerValue::Num(8080.0)), "the question's own recommended answer");
    assert_eq!(get("sure"), None);
}

#[tokio::test]
async fn settings_are_checked() {
    let f = fx();
    assert!(f.set(settings::APPROVALS_TIMEOUT, json!("2 minutes")).await.unwrap_err().message.contains("5 minutes"));
    assert!(f.set(settings::APPROVALS_TIMEOUT, json!("whenever")).await.is_err());
    f.set(settings::APPROVALS_TIMEOUT, json!("30 minutes")).await.unwrap();
    f.set(settings::APPROVALS_TIMEOUT_PLAN, json!("default")).await.unwrap();
    assert!(f.set(settings::APPROVALS_TIMEOUT, json!("default")).await.is_err());
    f.set(settings::APPROVALS_DETACH_AFTER, json!("never")).await.unwrap();
    assert!(f.set(settings::APPROVALS_DETACH_AFTER, json!("0 seconds")).await.is_err());
    assert!(f.set(&settings::agent_plans(&f.info.id), json!("maybe")).await.is_err());
    f.set(&settings::agent_plans(&f.info.id), json!("always")).await.unwrap();
    assert_eq!(timeout_ms(&f.core, Kind::Plan), Some(30 * MIN));
    f.set(settings::APPROVALS_TIMEOUT_QUESTION, json!("none")).await.unwrap();
    assert_eq!(timeout_ms(&f.core, Kind::Question), None);
}

#[tokio::test]
async fn without_a_timeout_nothing_is_decided_even_after_hours() {
    let f = fx();
    f.set(settings::APPROVALS_DETACH_AFTER, json!("never")).await.unwrap();
    let waiter = f.ask("docker ps");
    let card = f.pending_card("docker ps").await;
    assert_eq!((card.deadline_ms, card.recommended.clone()), (None, Some(Recommended::AllowOnce)), "recommended even without a timeout");
    crate::plans::submit_plan(&f.core, &f.ctx, plan_input()).await.unwrap();
    crate::plans::ask_user(&f.core, &f.ctx, form()).unwrap();
    assert!(f.decisions().iter().all(|d| d.deadline_ms.is_none() && d.recommended.is_some()));
    assert_eq!(sweep(&f.core, now_ms() + 3 * 60 * MIN).await, 0, "no timeout: wait forever");
    assert!(!waiter.is_finished());
    assert!(f.decisions().iter().all(|d| d.state.is_pending()));
    f.core.resolve_permission(card.id, PermissionResolution::Allowed { scope: PermissionScope::Once }).unwrap();
    assert!(matches!(waiter.await.unwrap().0, PermissionResolution::Allowed { .. }));
}

#[tokio::test]
async fn a_timeout_takes_the_recommended_option() {
    let f = fx();
    f.set(settings::APPROVALS_DETACH_AFTER, json!("never")).await.unwrap();
    f.set(settings::APPROVALS_TIMEOUT, json!("30 minutes")).await.unwrap();
    let ask = f.ask("docker ps");
    let strict = f.ask("ln -s \"$X\" z");
    let a = f.pending_card("docker ps").await;
    let s = f.pending_card("ln -s \"$X\" z").await;
    assert!(a.deadline_ms.is_some_and(|d| d >= now_ms() + 29 * MIN));
    crate::plans::ask_user(&f.core, &f.ctx, form()).unwrap();
    let plan = crate::plans::submit_plan(&f.core, &f.ctx, plan_input()).await.unwrap();
    assert_eq!(plan.state, ReplyState::Held);
    assert_eq!(sweep(&f.core, now_ms() + 10 * MIN).await, 0, "not yet");
    assert_eq!(sweep(&f.core, now_ms() + 31 * MIN).await, 4);

    assert!(matches!(ask.await.unwrap().0, PermissionResolution::Allowed { scope: PermissionScope::Once }));
    let (res, _) = strict.await.unwrap();
    let PermissionResolution::Denied { reason: Some(r) } = res else { panic!("{res:?}") };
    assert!(r.starts_with("The owner didn't answer within 30 minutes, so the harness chose: **Deny**."), "{r}");
    let stored = f.core.store.get_permission(a.id).unwrap().unwrap();
    assert!(stored.decided_by_timeout && matches!(stored.resolution, PermissionResolution::Allowed { .. }));
    assert!(f.core.store.get_permission(s.id).unwrap().unwrap().decided_by_timeout);
    // A timeout's denial is never remembered: the same request makes a new card.
    let again = f.ask("ln -s \"$X\" z");
    f.pending_card("ln -s \"$X\" z").await;
    again.abort();

    let ds = f.decisions();
    let p = ds.iter().find(|d| matches!(d.kind, DecisionKind::Plan { .. })).unwrap();
    assert!(p.decided_by_timeout && matches!(p.state, DecisionState::Approved { edited: false, .. }));
    let q = ds.iter().find(|d| matches!(d.kind, DecisionKind::Form { .. })).unwrap();
    let DecisionState::Answered { answers } = &q.state else { panic!("{:?}", q.state) };
    assert_eq!(answers.len(), 3, "yes/no without a recommended answer stays open");
    let room = f.room_text().join("\n");
    assert!(room.contains("The owner didn't answer within 30 minutes, so the harness chose: **Approve as written**. Go ahead"), "{room}");
    assert!(room.contains("so the harness chose: **Recommended answers**.") && room.contains("postgres"), "{room}");
}

#[tokio::test]
async fn a_risky_plan_is_rejected_and_a_skill_grant_never_times_out() {
    let f = fx();
    f.set(settings::APPROVALS_TIMEOUT, json!("30 minutes")).await.unwrap();
    crate::plans::submit_plan_with(&f.core, &f.ctx, plan_input(), IfNoAnswer::Reject).await.unwrap();
    // A skill grant card (as a skill load makes it): no recommended option, no deadline, not even after a rearm.
    let mut grant = f.decisions()[0].clone();
    grant.id = DecisionId::new();
    grant.kind = DecisionKind::SkillGrant {
        card: Box::new(SkillGrantCard {
            skill: "s".into(),
            hash: "abc".into(),
            description: "d".into(),
            risk: mlc_protocol::skills::SkillRisk::Caution,
            findings: vec![],
            total_findings: 0,
            requested: Default::default(),
            commands: vec![],
            plan: plan_input(),
            overridden: false,
        }),
    };
    grant.recommended = None;
    grant.deadline_ms = None;
    let gid = grant.id;
    with_state(&f.core, f.info.id, move |_, decs| {
        decs.push(grant);
        Ok(())
    })
    .unwrap();
    rearm(&f.core, now_ms());
    assert_eq!(sweep(&f.core, now_ms() + 24 * 60 * MIN).await, 1);
    let ds = f.decisions();
    let plan = ds.iter().find(|d| d.id != gid).unwrap();
    assert!(matches!(plan.state, DecisionState::Rejected { .. }) && plan.decided_by_timeout, "{:?}", plan.state);
    let g = ds.iter().find(|d| d.id == gid).unwrap();
    assert!(g.state.is_pending() && g.deadline_ms.is_none());
    assert!(f.room_text().join("\n").contains("so the harness chose: **Reject**. Don't carry out the plan"));
}

#[tokio::test]
async fn turning_the_timeout_on_decides_nothing_at_once() {
    let f = fx();
    f.set(settings::APPROVALS_DETACH_AFTER, json!("never")).await.unwrap();
    let waiter = f.ask("docker ps");
    let card = f.pending_card("docker ps").await;
    crate::plans::submit_plan(&f.core, &f.ctx, plan_input()).await.unwrap();
    // The prompts are hours old when the owner turns the timeout on.
    let mut old = card.clone();
    old.created_ms = now_ms() - 5 * 60 * MIN;
    f.core.store.upsert_permission(&old).unwrap();
    with_state(&f.core, f.info.id, |_, decs| {
        decs[0].created_ms = now_ms() - 5 * 60 * MIN;
        Ok(())
    })
    .unwrap();
    f.set(settings::APPROVALS_TIMEOUT, json!("30 minutes")).await.unwrap();
    assert_eq!(sweep(&f.core, now_ms() + MIN).await, 0, "measured from the change, not from when they were made");
    let p = f.core.store.get_permission(card.id).unwrap().unwrap();
    assert!(p.deadline_ms.is_some_and(|d| d >= now_ms() + 29 * MIN));
    assert!(f.decisions()[0].deadline_ms.is_some_and(|d| d >= now_ms() + 29 * MIN));
    // Off again: no deadline.
    f.set(settings::APPROVALS_TIMEOUT, json!("none")).await.unwrap();
    assert_eq!(f.core.store.get_permission(card.id).unwrap().unwrap().deadline_ms, None);
    assert_eq!(f.decisions()[0].deadline_ms, None);
    waiter.abort();
}

#[tokio::test]
async fn wait_for_me_removes_the_deadline_for_good() {
    let f = fx();
    f.set(settings::APPROVALS_DETACH_AFTER, json!("never")).await.unwrap();
    f.set(settings::APPROVALS_TIMEOUT, json!("30 minutes")).await.unwrap();
    let waiter = f.ask("docker ps");
    let card = f.pending_card("docker ps").await;
    crate::plans::submit_plan(&f.core, &f.ctx, plan_input()).await.unwrap();
    let plan = f.decisions()[0].clone();
    assert!(card.deadline_ms.is_some() && plan.deadline_ms.is_some());
    for prompt in [PromptRef::Permission(card.id), PromptRef::Decision(plan.id)] {
        crate::handlers::handle(&f.core, Request::WaitForMe { prompt }).await.unwrap();
    }
    assert_eq!(f.core.store.get_permission(card.id).unwrap().unwrap().deadline_ms, None);
    assert_eq!(f.decisions()[0].deadline_ms, None);
    f.set(settings::APPROVALS_TIMEOUT, json!("1 hour")).await.unwrap();
    assert_eq!(f.decisions()[0].deadline_ms, None, "a later setting change leaves it alone");
    assert_eq!(sweep(&f.core, now_ms() + 24 * 60 * MIN).await, 0);
    assert!(!waiter.is_finished());
    waiter.abort();
}

#[tokio::test]
async fn a_call_still_waiting_detaches_and_a_later_allow_runs_it_once() {
    let f = fx();
    f.set(settings::APPROVALS_DETACH_AFTER, json!("1 second")).await.unwrap();
    let (res, memo) = f.ask("docker ps").await.unwrap();
    assert!(!memo);
    let PermissionResolution::Denied { reason: Some(r) } = res else { panic!("{res:?}") };
    assert!(r.starts_with("HELD: waiting for the owner to approve `docker ps` (card #") && r.contains("Keep working on other parts."), "{r}");
    assert!(crate::gate::is_held(Some(&r)));
    // The card stays open with nobody waiting.
    let card = f.pending_card("docker ps").await;
    f.core.resolve_permission(card.id, PermissionResolution::Allowed { scope: PermissionScope::Once }).unwrap();
    assert!(f.room_text().iter().any(|t| t == "The owner allowed `docker ps`; the agent runs it if its task still needs it."), "{:?}", f.room_text());
    let told = "The owner allowed a call you were waiting for. If your task still needs it, run it now exactly as it was; if not, do nothing and do not repeat finished work.";
    assert_eq!(f.notices(), vec![format!("{told}\n```\ndocker ps\n```")], "kept for the agent (offline here)");
    // One use: the same call passes at once, without a card; the next one asks again.
    let (res, _) = f.ask("docker ps").await.unwrap();
    assert!(matches!(res, PermissionResolution::Allowed { scope: PermissionScope::Once }));
    assert!(f.core.store.list_pending_permissions(None).unwrap().is_empty());
    let third = f.ask("docker ps");
    f.pending_card("docker ps").await;
    third.abort();
}

#[tokio::test]
async fn a_held_call_the_owner_denies_is_told_and_the_timeout_says_so() {
    let f = fx();
    f.set(settings::APPROVALS_DETACH_AFTER, json!("1 second")).await.unwrap();
    let (res, _) = f.ask("docker ps").await.unwrap();
    assert!(matches!(res, PermissionResolution::Denied { reason: Some(ref r) } if r.starts_with("HELD:")));
    let card = f.pending_card("docker ps").await;
    f.core.resolve_permission(card.id, PermissionResolution::Denied { reason: Some("not now".into()) }).unwrap();
    assert!(f.notices()[0].starts_with("DENIED: the owner denied `docker ps` (not now)."));
    // Held and then decided by the timeout: the agent reads why.
    f.set(settings::APPROVALS_TIMEOUT, json!("30 minutes")).await.unwrap();
    let (res, _) = f.ask("docker images").await.unwrap();
    assert!(matches!(res, PermissionResolution::Denied { reason: Some(ref r) } if r.starts_with("HELD:")));
    assert_eq!(sweep(&f.core, now_ms() + 31 * MIN).await, 1);
    assert_eq!(f.notices(), vec!["The owner didn't answer within 30 minutes, so the harness chose: **Allow once**. The owner allowed a call you were waiting for. If your task still needs it, run it now exactly as it was; if not, do nothing and do not repeat finished work.\n```\ndocker images\n```".to_string()]);
}

/// The answer may come hours later: the agent reads the whole call, not the first 80 characters of it, and two cards of
/// one minute have two numbers.
#[tokio::test]
async fn a_late_answer_names_the_whole_call_and_every_card_has_its_own_number() {
    let f = fx();
    f.set(settings::APPROVALS_DETACH_AFTER, json!("1 second")).await.unwrap();
    let long = format!("docker run --rm {} image:latest build", "-v /a/long/path:/work ".repeat(8).trim());
    let (one, two) = tokio::join!(f.ask(&long), f.ask("docker images"));
    let card_of = |r: PermissionResolution| match r {
        PermissionResolution::Denied { reason: Some(r) } => r.split("(card #").nth(1).unwrap().split(')').next().unwrap().to_string(),
        other => panic!("{other:?}"),
    };
    let numbers = [card_of(one.unwrap().0), card_of(two.unwrap().0)];
    assert_ne!(numbers[0], numbers[1]);
    let card = f.pending_card(&long).await;
    assert!(card.id.to_string().to_lowercase().ends_with(&numbers[0]), "{numbers:?} {}", card.id);
    f.core.resolve_permission(card.id, PermissionResolution::Allowed { scope: PermissionScope::Once }).unwrap();
    assert!(f.notices()[0].contains(&long), "{:?}", f.room_text());
}

#[tokio::test]
async fn approving_the_next_plan_ahead_is_used_once() {
    let f = fx();
    let key = settings::agent_plans(&f.info.id);
    f.set(&key, json!("next")).await.unwrap();
    let r = crate::plans::submit_plan(&f.core, &f.ctx, plan_input()).await.unwrap();
    assert_eq!((r.state, r.text.as_str()), (ReplyState::Done, crate::plans::PRE_APPROVED_TEXT));
    assert_eq!(r.parts.len(), 1, "still posted as a card");
    let d = &f.decisions()[0];
    assert!(matches!(d.state, DecisionState::Approved { .. }) && d.resolved_ms == Some(d.created_ms) && d.delivered);
    assert_eq!(f.core.store.get_setting(&key).unwrap(), Some(json!("ask")), "back to ask after one use");
    let r = crate::plans::submit_plan(&f.core, &f.ctx, plan_input()).await.unwrap();
    assert_eq!(r.state, ReplyState::Held);
    // Always: every plan.
    f.set(&key, json!("always")).await.unwrap();
    for _ in 0..2 {
        assert_eq!(crate::plans::submit_plan(&f.core, &f.ctx, plan_input()).await.unwrap().state, ReplyState::Done);
    }
    assert_eq!(f.core.store.get_setting(&key).unwrap(), Some(json!("always")));
}

/// Whoever shows a setting hears that somebody wrote it; a refused one is no change, and a value is not said.
#[tokio::test]
async fn a_written_setting_is_told() {
    let f = fx();
    let mut bus = f.core.bus.subscribe();
    f.set("agents.spawn.enabled", json!(false)).await.unwrap();
    assert!(f.set("agents.pragma.max_parallel", json!("many")).await.is_err());
    let mut told = Vec::new();
    while let Ok(ev) = bus.try_recv() {
        if let Event::SettingChanged { key } = ev {
            told.push(key);
        }
    }
    assert_eq!(told, ["agents.spawn.enabled"]);
}
