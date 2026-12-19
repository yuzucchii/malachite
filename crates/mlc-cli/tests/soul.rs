//! `mlc agent set --soul` and the soul snippet in `mlc agent ls`, against a fake mlcd on a temp socket.

use mlc_protocol::tuning::AgentTuning;
use mlc_protocol::wire::{read_frame, write_frame};
use mlc_protocol::*;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::{UnixListener, UnixStream};

struct World {
    agent: Mutex<AgentInfo>,
    patches: Mutex<Vec<AgentPatch>>,
}

fn agent(soul: Option<&str>) -> AgentInfo {
    AgentInfo {
        id: AgentId::new(),
        category: CategoryId::new(),
        room: Room::channel(ChannelId::new()),
        spec: AgentSpec {
            name: "coder".into(),
            provider: ProviderId::Custom("mock".into()),
            model: "m".into(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: AgentTuning { soul: soul.map(str::to_string), ..Default::default() },
        },
        state: AgentState::Idle,
        branch: "agent/coder".into(),
        workdir: PathBuf::from("/tmp/w"),
        input_tokens: 0,
        output_tokens: 0,
        created_ms: now_ms(),
        meta: Default::default(),
    }
}

async fn serve(stream: UnixStream, w: Arc<World>) {
    let (mut rd, mut wr) = stream.into_split();
    while let Ok(Some(frame)) = read_frame::<_, ClientFrame>(&mut rd).await {
        let r: Result<Response, RpcError> = match frame.request {
            Request::Hello { .. } => Ok(Response::Hello { protocol_version: PROTOCOL_VERSION, daemon_version: "fake".into(), build: None }),
            Request::ListAgents { .. } => Ok(Response::Agents(vec![w.agent.lock().unwrap().clone()])),
            Request::ListModels { .. } => Ok(Response::Models(vec![])),
            Request::ListCategories => Ok(Response::Categories(vec![])),
            Request::UpdateAgent { patch, .. } => {
                w.patches.lock().unwrap().push(patch.clone());
                let mut a = w.agent.lock().unwrap();
                if let Some(t) = patch.tuning {
                    a.spec.tuning = t;
                }
                Ok(Response::Agent(a.clone()))
            }
            _ => Err(RpcError::bad_request("not in the fake")),
        };
        if write_frame(&mut wr, &ServerFrame::Response { id: frame.id, result: r }).await.is_err() {
            break;
        }
    }
}

/// A sub-zero that only says hello: `mlc` insists on one being there.
fn start_sz(dir: &Path) {
    use mlc_protocol::subzero::*;
    let listener = UnixListener::bind(dir.join("sz.sock")).unwrap();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut rd, mut wr) = s.into_split();
                while let Ok(Some(f)) = read_frame::<_, SzClientFrame>(&mut rd).await {
                    let result = match f.request {
                        SzRequest::Hello { .. } => Ok(SzResponse::Hello { protocol_version: SUBZERO_PROTOCOL_VERSION, version: "fake".into(), build: None }),
                        _ => Ok(SzResponse::Ok),
                    };
                    if write_frame(&mut wr, &SzServerFrame::Response { id: f.id, result }).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
}

fn start(dir: &Path, soul: Option<&str>) -> Arc<World> {
    start_sz(dir);
    let listener = UnixListener::bind(dir.join("mlcd.sock")).unwrap();
    let w = Arc::new(World { agent: Mutex::new(agent(soul)), patches: Mutex::new(vec![]) });
    let w2 = w.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(serve(s, w2.clone()));
        }
    });
    w
}

async fn mlc(dir: &Path, args: &[&str], stdin: Option<&str>) -> (i32, String, String) {
    let mut c = tokio::process::Command::new(env!("CARGO_BIN_EXE_mlc"));
    c.env("MLC_HOME", dir).env("HOME", dir).env("NO_COLOR", "1").env("MLC_SUBZERO", "inproc").env("MLC_SUBZERO_SOCKET", dir.join("sz.sock")).env_remove("MLC_SOCKET").arg("--socket").arg(dir.join("mlcd.sock")).arg("--no-autostart").args(args).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).kill_on_drop(true);
    let mut child = c.spawn().unwrap();
    let mut si = child.stdin.take().unwrap();
    if let Some(t) = stdin {
        si.write_all(t.as_bytes()).await.unwrap();
    }
    drop(si);
    let o = tokio::time::timeout(Duration::from_secs(60), child.wait_with_output()).await.expect("mlc timed out").unwrap();
    (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_reads_the_soul_from_an_argument_or_stdin_and_clears_it() {
    let dir = tempfile::tempdir().unwrap();
    let w = start(dir.path(), None);
    let (code, out, err) = mlc(dir.path(), &["agent", "set", "@coder", "--soul", "Dry wit. Never flatters."], None).await;
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("soul: Dry wit."), "{out}");
    assert_eq!(w.patches.lock().unwrap()[0].tuning.as_ref().unwrap().soul.as_deref(), Some("Dry wit. Never flatters."));

    let (code, out, err) = mlc(dir.path(), &["agent", "set", "@coder", "--soul", "-"], Some("  From stdin.\nSecond line.\n")).await;
    assert_eq!(code, 0, "{out}{err}");
    assert_eq!(w.agent.lock().unwrap().spec.tuning.soul.as_deref(), Some("From stdin.\nSecond line."));

    let (code, ..) = mlc(dir.path(), &["agent", "set", "@coder", "--soul", "none"], None).await;
    assert_eq!(code, 0);
    assert_eq!(w.agent.lock().unwrap().spec.tuning.soul, None);

    // An empty text clears too (here: already clear, so nothing is sent).
    let n = w.patches.lock().unwrap().len();
    let (code, ..) = mlc(dir.path(), &["agent", "set", "@coder", "--soul", ""], None).await;
    assert_eq!(code, 0);
    assert_eq!(w.patches.lock().unwrap().len(), n);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listing_shows_a_soul_snippet_only_when_there_is_one() {
    let dir = tempfile::tempdir().unwrap();
    let long = format!("Patient and exact. {}", "word ".repeat(40));
    start(dir.path(), Some(&long));
    let (code, out, err) = mlc(dir.path(), &["agent", "ls"], None).await;
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("SOUL") && out.contains("Patient and exact."), "{out}");
    assert!(!out.contains(&long), "cut at 60 characters: {out}");

    let dir = tempfile::tempdir().unwrap();
    start(dir.path(), None);
    let (code, out, err) = mlc(dir.path(), &["agent", "ls"], None).await;
    assert_eq!(code, 0, "{out}{err}");
    assert!(!out.contains("SOUL"), "{out}");
}
