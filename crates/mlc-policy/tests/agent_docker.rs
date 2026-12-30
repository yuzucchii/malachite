//! `MLC_AGENT_DOCKER`: the one more socket an owner can give to agents. Alone in its file, because it is a variable of the
//! whole process.
#![cfg(target_os = "linux")]

mod common;

use mlc_policy::sandbox::{self, there_for_a_test, ExecRequest};
use mlc_policy::{Policy, PermissionMode, PolicyDecision};
use std::os::unix::net::UnixListener;

#[tokio::test]
async fn the_docker_of_the_agents() {
    common::env();
    assert!(there_for_a_test());
    let base = tempfile::Builder::new().prefix("mlcd").tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let work = base.path().join("work");
    std::fs::create_dir(&work).unwrap();
    let (docker, other) = (base.path().join("agents.sock"), base.path().join("other.sock"));
    let _l = UnixListener::bind(&docker).unwrap();
    let _o = UnixListener::bind(&other).unwrap();
    let code = format!(
        "python3 - <<'E'\nimport os, socket\nfor a in [os.environ.get('DOCKER_HOST','none')[7:], '/run/docker.sock', '{}', '{}']:\n  s = socket.socket(socket.AF_UNIX)\n  try:\n    s.connect(a); print('reached', a)\n  except OSError as e: print('no', a)\nE\necho host=$DOCKER_HOST",
        docker.display(), other.display()
    );
    let run = || sandbox::exec(ExecRequest::new(&code, &work));
    let asks = || Policy::new().check_command(&common::ctx(PermissionMode::WorkspaceWrite), "docker compose up");

    let out = run().await.unwrap();
    assert!(!out.stdout.contains("reached") && out.stdout.contains("host=\n"), "{out:?}");
    assert!(matches!(asks(), PolicyDecision::Ask { .. }), "{:?}", asks());

    // SAFETY: the only test of this process.
    unsafe { std::env::set_var("MLC_AGENT_DOCKER", &docker) };
    let out = run().await.unwrap();
    assert!(out.stdout.contains("reached /run/malachite-docker.sock\nno /run/docker.sock\nno "), "{out:?}");
    assert_eq!(out.stdout.matches("reached").count(), 1, "{out:?}");
    assert!(out.stdout.contains("host=unix:///run/malachite-docker.sock"), "{out:?}");
    assert_eq!(asks(), PolicyDecision::Allow);

    // Not a socket: as if it were not set.
    unsafe { std::env::set_var("MLC_AGENT_DOCKER", base.path()) };
    assert!(!run().await.unwrap().stdout.contains("reached"));
    assert!(matches!(asks(), PolicyDecision::Ask { .. }));
}
