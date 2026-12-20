//! Blocked commands and pre-approvals over the wire (docs/specs/autonomy.md §4.4, caps `policy.edit.v1`), on an
//! in-process daemon: `GetPolicy` lists the defaults with their texts; `SetBlocks` writes `policy.toml`, keeps the
//! owner's comments and takes effect at once; a critical default can't be unblocked; approvals ahead of time are
//! added, listed and revoked, and a blocked command can't be approved.

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig};
use mlc_protocol::locks::{ApprovalEntry, Block, DEFAULT_LOCKS};
use mlc_protocol::*;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

fn home() -> &'static Path {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::Builder::new().prefix("mlcpolicyedit").tempdir().unwrap().keep();
        // SAFETY: set once, before any daemon starts, in this test binary only.
        unsafe { std::env::set_var("MLC_HOME", &dir) };
        unsafe { std::env::set_var("MLC_SUBZERO", "inproc") };
        dir.canonicalize().unwrap()
    })
}

fn config(dir: &Path) -> DaemonConfig {
    let mut cfg = DaemonConfig::with_data_dir(dir.join("h"));
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = false;
    cfg.allow_network = false;
    cfg.subzero = false;
    cfg.chordinator = false;
    cfg.checkpoint_interval = Duration::from_millis(200);
    cfg.claude_binary = Some(dir.join("no-claude-here"));
    cfg
}

async fn policy(c: &Client, req: Request) -> locks::PolicyView {
    match c.call(req).await.unwrap() {
        Response::Policy(v) => v,
        other => panic!("{other:?}"),
    }
}

async fn approvals(c: &Client, req: Request) -> Vec<ApprovalEntry> {
    match c.call(req).await.unwrap() {
        Response::Approvals(v) => v,
        other => panic!("{other:?}"),
    }
}

async fn check(c: &Client, category: CategoryId, command: &str) -> PolicyDecision {
    match c.call(Request::CheckCommand { category, command: command.into() }).await.unwrap() {
        Response::Decision(d) => d,
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blocks_and_approvals_over_the_wire() {
    let dir = tempfile::Builder::new().prefix("t").tempdir_in(home()).unwrap().keep();
    let project = dir.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let cfg = config(&dir);
    let policy_path = cfg.policy_path();
    std::fs::create_dir_all(policy_path.parent().unwrap()).unwrap();
    std::fs::write(&policy_path, "# Owner notes: keep me.\n[[rule]]\nmatch = \"docker *\" # ask first\ndecision = \"ask\"\n").unwrap();
    let d = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(d.socket_path(), "policy-edit").await.unwrap();
    let Response::Category(cat) = c.call(Request::CreateCategory { name: "p".into(), root: project.clone() }).await.unwrap() else { panic!() };

    // The defaults, each with its text; the rule in English; where the file is.
    let v = policy(&c, Request::GetPolicy).await;
    assert_eq!(v.locks.len(), DEFAULT_LOCKS.len());
    assert!(v.locks.iter().all(|r| !r.instead.is_empty() && !r.custom));
    assert!(v.locks[0].critical && v.locks[0].names.contains(&"rm".to_string()));
    assert_eq!(v.rules, ["Ask before `docker *`"]);
    assert_eq!(v.path.as_deref(), Some(policy_path.as_path()));

    // Unblocking a critical default is refused with the plain sentence, and nothing is written.
    let err = c.call(Request::SetBlocks { blocks: vec![], unblocked: vec!["rm".into()] }).await.unwrap_err();
    assert!(err.to_string().contains("`rm` can't be unblocked (deleting must stay undoable)"), "{err}");
    assert!(!std::fs::read_to_string(&policy_path).unwrap().contains("unblocked"));

    // A block of the owner's, a new text for `rm`, `defaults` unblocked: written, comments kept, in effect at once.
    assert!(matches!(check(&c, cat.id, "terraform apply").await, PolicyDecision::Ask { .. }));
    let v = policy(
        &c,
        Request::SetBlocks {
            blocks: vec![
                Block { pattern: "terraform".into(), instead: "Infrastructure changes go through the owner.".into() },
                Block { pattern: "rm".into(), instead: "Use delete_file, one file at a time.".into() },
            ],
            unblocked: vec!["defaults".into()],
        },
    )
    .await;
    let text = std::fs::read_to_string(&policy_path).unwrap();
    assert!(text.contains("# Owner notes: keep me.") && text.contains("# ask first"), "{text}");
    assert!(text.contains("[[block]]") && text.contains("unblocked = [\"defaults\"]"), "{text}");
    assert_eq!(v.unblocked, ["defaults"]);
    assert!(v.locks.iter().any(|r| r.custom && r.names == ["terraform"]));
    assert_eq!(v.locks[0].instead, "Use delete_file, one file at a time.");
    assert_eq!(
        check(&c, cat.id, "terraform apply").await,
        PolicyDecision::Deny { reason: "`terraform` is blocked here. Instead: Infrastructure changes go through the owner.".into() }
    );
    assert_eq!(
        check(&c, cat.id, "rm a.txt").await,
        PolicyDecision::Deny { reason: "`rm` is blocked here. Instead: Use delete_file, one file at a time.".into() }
    );
    assert!(!matches!(check(&c, cat.id, "defaults read com.apple.dock").await, PolicyDecision::Deny { .. }));

    // Approvals ahead of time.
    let list = approvals(
        &c,
        Request::AddApproval { scope: PermissionScope::Category, agent: None, category: Some(cat.id), signature: "cargo   publish".into() },
    )
    .await;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].signature, "cargo publish");
    assert_eq!(list[0].category, Some(cat.id));
    assert_eq!(check(&c, cat.id, "cargo publish").await, PolicyDecision::Allow);
    assert_eq!(approvals(&c, Request::ListApprovals).await, list);
    assert!(d.store().list_approvals().unwrap().iter().any(|a| a.signature == "cargo publish"), "persisted");
    let err = c
        .call(Request::AddApproval { scope: PermissionScope::Global, agent: None, category: None, signature: "terraform apply".into() })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("`terraform` is blocked here."), "{err}");
    assert!(c.call(Request::AddApproval { scope: PermissionScope::Once, agent: None, category: None, signature: "ls".into() }).await.is_err());
    assert!(approvals(&c, Request::RevokeApproval { approval: list[0].clone() }).await.is_empty());
    assert!(d.store().list_approvals().unwrap().is_empty());
    assert!(c.call(Request::RevokeApproval { approval: list[0].clone() }).await.is_err());
    d.shutdown().await;

    // A restart reads the same file: the block still holds.
    let d = Daemon::start(config(&dir)).await.expect("daemon restarts");
    let c = Client::connect(d.socket_path(), "policy-edit").await.unwrap();
    assert!(matches!(check(&c, cat.id, "terraform plan").await, PolicyDecision::Deny { .. }));
    d.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
