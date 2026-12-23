//! What the owner always allows an orchestrator, its agents may too (docs/specs/pragma-engine.md §4): after a restart of mlcd
//! as before it, for the `check` of a task as well, and only as long as he allows it.

mod workflow_swarm;

use mlc_policy::{CommandCtx, Policy, PolicyDecision, RuleSet};
use mlc_protocol::locks::ApprovalEntry;
use mlc_protocol::*;
use std::time::Duration;
use workflow_swarm::*;

/// Every `grep` is asked about here, whatever the mode of the agent.
const RULES: &str = "[[rule]]\nmatch = \"grep *\"\ndecision = \"ask\"\nreason = \"the owner wants to know\"\n";
const LOOK: &str = "grep -q right api.txt";

/// A project whose owner always allows the orchestrator [`LOOK`]: that approval.
async fn allowed(team: std::sync::Arc<Team>) -> (Fx, ApprovalEntry) {
    TWEAK.get_or_init(|| {
        |cfg| {
            std::fs::create_dir_all(&cfg.data_dir).unwrap();
            std::fs::write(cfg.policy_path(), RULES).unwrap();
        }
    });
    let fx = project(team, &[]).await;
    let ctx = CommandCtx::new(fx.boss.id, fx.cat, fx.boss.workdir.clone(), PermissionMode::FullAuto);
    let PolicyDecision::Ask { signature, .. } = Policy::with_rules(RuleSet::from_toml_str(RULES).unwrap()).check_command(&ctx, LOOK) else { panic!("nobody is asked about it") };
    let Response::Approvals(all) = fx.c.call(Request::AddApproval { scope: PermissionScope::Agent, agent: Some(AgentRef::Id { id: fx.boss.id }), category: None, signature }).await.unwrap() else { panic!() };
    let one = all.into_iter().find(|a| a.agent == Some(fx.boss.id)).unwrap();
    (fx, one)
}

/// One phase, and nobody looks at the result.
fn job(tasks: Vec<TaskSpec>) -> WorkflowSpec { WorkflowSpec { review: Some(workflow::ReviewSpec { rounds: 0, ..Default::default() }), ..plan(vec![phase("p1", tasks)]) } }

async fn asked(fx: &Fx) -> usize {
    match fx.c.call(Request::ListPermissions { category: Some(fx.cat) }).await.unwrap() {
        Response::Permissions(l) => l.len(),
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_restart_the_workers_are_not_asked_about_again() {
    let steps = |n: &str| vec![write(&format!("{n}.txt"), "x\n"), bash(LOOK).after("restarted"), finish("Done.")];
    let (fx, _) = allowed(Team::new(vec![("a", steps("a")), ("b", steps("b"))], vec![])).await;
    fx.start(job(vec![task("a"), task("b")])).await.unwrap();
    fx.when("both are in the middle", |t| t.thinking() == 2 && !t.results("a").is_empty() && !t.results("b").is_empty()).await;
    let fx = fx.restart(|_| {}).await;
    fx.team.open("restarted");
    let (w, report) = fx.ended().await;
    assert_eq!((w.state, w.progress()), (WorkflowState::Done, (2, 2)), "{report}");
    fx.daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_a_restart_the_check_still_runs() {
    let steps = vec![write("api.txt", "wrong\n"), finish("Wrote api.txt.").after("restarted"), put("api.txt", "right"), finish("Put it right.")];
    let (fx, _) = allowed(Team::new(vec![("api", steps)], vec![])).await;
    fx.start(job(vec![TaskSpec { check: Some(LOOK.into()), ..task("api") }])).await.unwrap();
    fx.when("it is about to report", |t| !t.results("api").is_empty() && t.thinking() == 1).await;
    let fx = fx.restart(|_| {}).await;
    fx.team.open("restarted");
    let (w, report) = fx.ended().await;
    assert_eq!((w.state, fx.on("boss", "api.txt").await.as_deref()), (WorkflowState::Done, Some("right\n")), "{report}");
    assert!(w.notes.is_empty(), "{:?}", w.notes);
    fx.daemon.shutdown().await;
}

/// He takes the approval back while an agent works: it asks from then on. That of the orchestrator is the only one there is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_approval_that_is_taken_back_is_gone_for_the_workers_too() {
    let steps = vec![write("api.txt", "right\n"), bash(LOOK), bash(LOOK).after("revoked"), finish("Done.")];
    let (fx, approval) = allowed(Team::new(vec![("api", steps)], vec![])).await;
    fx.start(job(vec![task("api")])).await.unwrap();
    fx.when("it ran it once", |t| t.results("api").len() == 2 && t.thinking() == 1).await;
    assert_eq!(asked(&fx).await, 0);
    let Response::Approvals(left) = fx.c.call(Request::RevokeApproval { approval }).await.unwrap() else { panic!() };
    assert!(left.is_empty(), "copies of it are left: {left:?}");
    fx.team.open("revoked");
    fx.until("it asks", |w| w.waiting.as_ref().is_some_and(|w| w.kind == WaitKind::Owner)).await;
    assert_eq!(asked(&fx).await, 1);
    fx.daemon.shutdown().await;
}

/// The owner turns the orchestrator off while its agents work: what he allows it holds for them all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_orchestrator_that_is_off_still_covers_its_workers() {
    let steps = vec![write("api.txt", "right\n"), bash(LOOK).after("off"), finish("Done.")];
    let (fx, _) = allowed(Team::new(vec![("api", steps)], vec![])).await;
    fx.start(job(vec![task("api")])).await.unwrap();
    fx.when("it is in the middle", |t| t.results("api").len() == 1 && t.thinking() == 1).await;
    fx.c.call(Request::AgentOff { agent: AgentRef::Id { id: fx.boss.id }, confirm_busy: true }).await.unwrap();
    fx.team.open("off");
    fx.when("it went on", |t| t.results("api").len() >= 2).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(asked(&fx).await, 0);
    fx.daemon.shutdown().await;
}
