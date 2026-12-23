//! `mlc vcs status` and `mlc vcs commit -m`: the real `mlc` binary against a fake `mlcd` and a fake sub-zero on
//! temp Unix sockets (the way `cli.rs` does it). What the daemon does with a commit is tested in
//! `mlc-daemon/tests/vcs_commit.rs`; here: what `mlc` sends, what it says, and its exit codes.
//!
//! Every `mlc` runs with `MLC_HOME` and `HOME` in a temp dir and `MLC_SUBZERO=inproc`; each child has a timeout
//! and is killed on drop.

use mlc_protocol::subzero::*;
use mlc_protocol::wire::{read_frame, write_frame};
use mlc_protocol::*;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};

const MLC_TIMEOUT: Duration = Duration::from_secs(60);

struct World {
    cat: Category,
    status: Mutex<FolderChanges>,
    commit: Mutex<PersonCommit>,
    /// Every status and commit request received, in order.
    seen: Mutex<Vec<Request>>,
}

fn changeset(message: &str) -> ChangesetInfo {
    ChangesetInfo {
        id: ChangesetId::from_hex(&"ab".repeat(32)).unwrap(),
        parents: vec![],
        author: Author::Human,
        branch: "main".into(),
        message: message.into(),
        created_ms: now_ms(),
        files_changed: 3,
    }
}

async fn serve(stream: UnixStream, w: Arc<World>) {
    let (mut rd, mut wr) = stream.into_split();
    while let Ok(Some(frame)) = read_frame::<_, ClientFrame>(&mut rd).await {
        let r: Result<Response, RpcError> = match frame.request {
            Request::Hello { .. } => Ok(Response::Hello {
                protocol_version: PROTOCOL_VERSION,
                daemon_version: "fake".into(),
                build: None,
            }),
            Request::ListCategories => Ok(Response::Categories(vec![w.cat.clone()])),
            req @ Request::VcsStatus { .. } => {
                w.seen.lock().unwrap().push(req);
                Ok(Response::FolderChanges(w.status.lock().unwrap().clone()))
            }
            req @ Request::VcsCommit { .. } => {
                w.seen.lock().unwrap().push(req);
                Ok(Response::PersonCommitted(w.commit.lock().unwrap().clone()))
            }
            _ => Err(RpcError::bad_request("not in the fake")),
        };
        if write_frame(
            &mut wr,
            &ServerFrame::Response {
                id: frame.id,
                result: r,
            },
        )
        .await
        .is_err()
        {
            break;
        }
    }
}

/// A sub-zero that only says hello: `mlc` insists on one being there.
fn start_sz(dir: &Path) {
    let listener = UnixListener::bind(dir.join("sz.sock")).unwrap();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut rd, mut wr) = s.into_split();
                while let Ok(Some(f)) = read_frame::<_, SzClientFrame>(&mut rd).await {
                    let result = match f.request {
                        SzRequest::Hello { .. } => Ok(SzResponse::Hello {
                            protocol_version: SUBZERO_PROTOCOL_VERSION,
                            version: "fake".into(),
                            build: None,
                        }),
                        _ => Ok(SzResponse::Ok),
                    };
                    if write_frame(&mut wr, &SzServerFrame::Response { id: f.id, result })
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
        }
    });
}

/// A project `demo` whose folder is `<dir>/demo` (it exists, so `mlc` can be run from inside it).
fn start(dir: &Path) -> (Arc<World>, PathBuf) {
    start_sz(dir);
    let root = dir.join("demo");
    std::fs::create_dir_all(root.join("src")).unwrap();
    let cat = Category {
        id: CategoryId::new(),
        name: "demo".into(),
        root: root.clone(),
        position: 0,
        created_ms: now_ms(),
    };
    let w = Arc::new(World {
        cat,
        status: Mutex::new(FolderChanges {
            branch: "main".into(),
            ..Default::default()
        }),
        commit: Mutex::new(PersonCommit {
            branch: "main".into(),
            ..Default::default()
        }),
        seen: Mutex::new(vec![]),
    });
    let listener = UnixListener::bind(dir.join("mlcd.sock")).unwrap();
    let w2 = w.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(serve(s, w2.clone()));
        }
    });
    (w, root)
}

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

/// `mlc` from `cwd` (the temp dir when `None`).
async fn mlc(dir: &Path, cwd: Option<&Path>, args: &[&str]) -> Out {
    let mut c = tokio::process::Command::new(env!("CARGO_BIN_EXE_mlc"));
    c.env("MLC_HOME", dir)
        .env("HOME", dir)
        .env("NO_COLOR", "1")
        .env("MLC_SUBZERO", "inproc")
        .env("MLC_SUBZERO_SOCKET", dir.join("sz.sock"))
        .env_remove("MLC_SOCKET")
        // A commit never opens an editor: if one were started, this would fail the run.
        .env("EDITOR", "/usr/bin/false")
        .env("VISUAL", "/usr/bin/false")
        .arg("--socket")
        .arg(dir.join("mlcd.sock"))
        .arg("--no-autostart")
        .args(args)
        .current_dir(cwd.unwrap_or(dir))
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let o = tokio::time::timeout(MLC_TIMEOUT, c.output())
        .await
        .expect("mlc timed out")
        .unwrap();
    Out {
        code: o.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
}

fn commit_request(w: &World) -> (Option<String>, String, Vec<String>) {
    let seen = w.seen.lock().unwrap();
    let Some(Request::VcsCommit {
        branch,
        message,
        paths,
        ..
    }) = seen.last().cloned()
    else {
        panic!("no commit was sent: {seen:?}")
    };
    (branch, message, paths)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commit_sends_the_message_and_paths_and_says_what_landed() {
    let dir = tempfile::tempdir().unwrap();
    let (w, _) = start(dir.path());
    *w.commit.lock().unwrap() = PersonCommit {
        branch: "main".into(),
        committed: true,
        landed: Some(changeset("Fix the login")),
        added: 1,
        modified: 1,
        deleted: 1,
        ..Default::default()
    };
    let o = mlc(
        dir.path(),
        None,
        &[
            "vcs",
            "commit",
            "-m",
            "Fix the login",
            "-m",
            "The redirect looped.",
            "demo",
            "src/a.rs",
            "docs/",
            "-b",
            "main",
        ],
    )
    .await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let (branch, message, paths) = commit_request(&w);
    assert_eq!(
        (branch.as_deref(), message.as_str(), paths),
        (
            Some("main"),
            "Fix the login\n\nThe redirect looped.",
            vec!["src/a.rs".to_string(), "docs".into()]
        )
    );
    assert!(
        o.stdout.contains("Committed 3 files on main")
            && o.stdout.contains("abababababab")
            && o.stdout.contains("Fix the login"),
        "{}",
        o.stdout
    );
    assert!(
        o.stdout.contains("1 added, 1 modified, 1 deleted"),
        "{}",
        o.stdout
    );

    let o = mlc(
        dir.path(),
        None,
        &["--json", "vcs", "commit", "-m", "x", "demo", "--all"],
    )
    .await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(
        (
            v["committed"].as_bool(),
            v["landed"]["message"].as_str(),
            v["added"].as_u64()
        ),
        (Some(true), Some("Fix the login"), Some(1))
    );
    assert!(commit_request(&w).2.is_empty(), "--all sends no paths");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_message_is_refused_with_the_way_to_give_one_and_nothing_is_sent() {
    let dir = tempfile::tempdir().unwrap();
    let (w, _) = start(dir.path());
    let o = mlc(dir.path(), None, &["vcs", "commit", "demo"]).await;
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stderr.contains("-m \"what you changed\"") && o.stderr.contains("never opens an editor"),
        "{}",
        o.stderr
    );
    let o = mlc(dir.path(), None, &["vcs", "commit", "-m", "   ", "demo"]).await;
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(o.stderr.contains("empty"), "{}", o.stderr);
    assert!(
        w.seen.lock().unwrap().is_empty(),
        "the daemon was never asked"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_project_and_the_paths_come_from_where_you_are() {
    let dir = tempfile::tempdir().unwrap();
    let (w, root) = start(dir.path());
    // From inside the project: no project named, a path first, taken from the current directory.
    let o = mlc(
        dir.path(),
        Some(&root.join("src")),
        &["vcs", "commit", "-m", "x", "lib.rs", "../README.md"],
    )
    .await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(commit_request(&w).2, ["src/lib.rs", "README.md"]);
    // Naming the project as well.
    let o = mlc(
        dir.path(),
        Some(&root.join("src")),
        &["vcs", "commit", "-m", "x", "demo", "lib.rs"],
    )
    .await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(commit_request(&w).2, ["src/lib.rs"]);
    // Outside the project and no project named: asked to name one. A path outside it is refused.
    let o = mlc(dir.path(), None, &["vcs", "status"]).await;
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(o.stderr.contains("not inside a project"), "{}", o.stderr);
    let n = w.seen.lock().unwrap().len();
    let o = mlc(
        dir.path(),
        Some(&root),
        &["vcs", "commit", "-m", "x", "/etc/passwd"],
    )
    .await;
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stderr.contains("outside the project folder"),
        "{}",
        o.stderr
    );
    assert_eq!(w.seen.lock().unwrap().len(), n);
    // The folder itself is everything.
    let o = mlc(dir.path(), Some(&root), &["vcs", "commit", "-m", "x", "."]).await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(commit_request(&w).2.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_waiting_for_a_decision_exit_with_2_and_are_named() {
    let dir = tempfile::tempdir().unwrap();
    let (w, _) = start(dir.path());
    *w.commit.lock().unwrap() = PersonCommit {
        branch: "main".into(),
        committed: true,
        added: 0,
        modified: 2,
        deleted: 0,
        waiting: vec!["notes.txt".into()],
        merge: Some("m1".into()),
        ..Default::default()
    };
    let o = mlc(dir.path(), None, &["vcs", "commit", "-m", "Reword", "demo"]).await;
    assert_eq!(o.code, 2, "{}{}", o.stdout, o.stderr);
    assert!(
        o.stdout.contains("notes.txt")
            && o.stdout.contains("main is unchanged")
            && o.stdout.contains("settle it with: mlc merge m1 --project demo"),
        "{}",
        o.stdout
    );
    let o = mlc(
        dir.path(),
        None,
        &["--json", "vcs", "commit", "-m", "Reword", "demo"],
    )
    .await;
    assert_eq!(o.code, 2, "{}{}", o.stdout, o.stderr);
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(
        (v["waiting"][0].as_str(), v["merge"].as_str()),
        (Some("notes.txt"), Some("m1"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_lists_the_changes_by_kind_or_says_there_are_none() {
    let dir = tempfile::tempdir().unwrap();
    let (w, _) = start(dir.path());
    let o = mlc(dir.path(), None, &["vcs", "status", "demo"]).await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(o.stdout.contains("Nothing to commit"), "{}", o.stdout);
    let o = mlc(dir.path(), None, &["vcs", "commit", "-m", "x", "demo"]).await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(o.stdout.contains("Nothing to commit"), "{}", o.stdout);

    *w.status.lock().unwrap() = FolderChanges {
        branch: "main".into(),
        added: vec!["new.txt".into()],
        modified: vec!["a.txt".into(), "b.txt".into()],
        deleted: vec!["old.txt".into()],
        added_count: 1,
        modified_count: 2,
        deleted_count: 1,
        shared: vec!["b.txt".into()],
        earlier_missing: true,
        waiting_merge: Some("m1".into()),
        skipped: 2,
        ..Default::default()
    };
    let o = mlc(
        dir.path(),
        None,
        &["vcs", "status", "demo", "--branch", "main"],
    )
    .await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    for want in [
        "A new.txt",
        "M a.txt",
        "M b.txt",
        "D old.txt",
        "also changed on the branch",
        "1 added, 2 modified, 1 deleted (4 files)",
        "waiting for a decision",
        "2 files too large",
    ] {
        assert!(o.stdout.contains(want), "`{want}` in {}", o.stdout);
    }
    let Some(Request::VcsStatus { branch, .. }) = w.seen.lock().unwrap().last().cloned() else {
        panic!("status request")
    };
    assert_eq!(branch.as_deref(), Some("main"));
    let o = mlc(dir.path(), None, &["--json", "vcs", "status", "demo"]).await;
    let v: serde_json::Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(
        (v["modified_count"].as_u64(), v["shared"][0].as_str()),
        (Some(2), Some("b.txt"))
    );
}
