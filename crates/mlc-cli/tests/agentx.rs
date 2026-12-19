//! `mlc agent set|fire|rehire|summarize` and `mlc models --detail` against a fake mlcd on a temp socket.

use mlc_protocol::reasoning::{FastCaps, FastKind, ModelPrice, ReasoningCaps};
use mlc_protocol::tuning::{AgentTuning, CompactTuning, GuardrailPreset, Speed, StoredSummary};
use mlc_protocol::wire::{read_frame, write_frame};
use mlc_protocol::*;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};

struct World {
    agent: Mutex<AgentInfo>,
    patches: Mutex<Vec<AgentPatch>>,
    fired: Mutex<Vec<(AgentId, Option<String>)>>,
    /// The agent's summary setting; `SummarizeAgent` writes one a moment later, like the agent's next turn does.
    summary: Mutex<Option<serde_json::Value>>,
}

fn model(id: &str, caps: ModelCaps) -> ModelInfo {
    ModelInfo { provider: ProviderId::Custom("mock".into()), id: id.into(), display_name: format!("Name of {id}"), context_window: 200_000, supports_reasoning: caps.reasoning.supported, caps }
}

fn models() -> Vec<ModelInfo> {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    // Cannot be switched off, three levels.
    let always = ModelCaps { reasoning: ReasoningCaps::from_levels(true, true, None, &s(&["low", "medium", "high"]), Some("medium"), false), tools: Some(true), ..Default::default() };
    // Can be switched off, five levels, fast mode, priced.
    let switchy = ModelCaps {
        reasoning: ReasoningCaps::from_levels(true, false, None, &s(&["none", "low", "medium", "high", "xhigh", "max"]), Some("high"), false),
        tools: Some(true),
        vision: true,
        price: Some(ModelPrice { input: Some(1.25), output: Some(10.0), cache_read: None }),
        intelligence: Some(41.0),
        fast: Some(FastCaps { kind: FastKind::ServiceTier, note: None }),
        ..Default::default()
    };
    // Always thinks and has no levels to pick from (24 OpenRouter models are like this).
    let always_on = ModelCaps { reasoning: ReasoningCaps::from_levels(true, true, None, &[], None, false), ..Default::default() };
    vec![model("always-thinks", always), model("switchy", switchy), model("plain", ModelCaps::default()), model("always-on", always_on)]
}

fn agent() -> AgentInfo {
    let cat = CategoryId::new();
    AgentInfo {
        id: AgentId::new(),
        category: cat,
        room: Room::channel(ChannelId::new()),
        spec: AgentSpec {
            name: "coder".into(),
            provider: ProviderId::Custom("mock".into()),
            model: "switchy".into(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: AgentTuning { key: Some("work".into()), ..Default::default() },
        },
        state: AgentState::Idle,
        branch: "agent/coder-abcd".into(),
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
            Request::ListModels { provider } => Ok(Response::Models(models().into_iter().filter(|m| provider.as_ref().is_none_or(|p| *p == m.provider)).collect())),
            Request::UpdateAgent { patch, .. } => {
                w.patches.lock().unwrap().push(patch.clone());
                let mut a = w.agent.lock().unwrap();
                if let Some(m) = patch.model {
                    a.spec.model = m;
                }
                if let Some(e) = patch.reasoning_effort {
                    a.spec.reasoning_effort = e;
                }
                if let Some(t) = patch.tuning {
                    a.spec.tuning = t;
                }
                Ok(Response::Agent(a.clone()))
            }
            Request::FireAgent { agent, reason } => {
                w.fired.lock().unwrap().push((agent, reason));
                Ok(Response::Ok)
            }
            Request::GetSetting { key } if key.ends_with(".summary") => Ok(Response::Setting(w.summary.lock().unwrap().clone())),
            Request::SummarizeAgent { .. } => {
                // The daemon only sets a flag and starts a turn: the summary is stored after the answer, then the turn ends.
                let w2 = w.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    let s = StoredSummary { upto: None, text: "- the user asked for a parser".into(), tokens: 9, replaced_tokens: 7000, created_ms: now_ms(), generation: 1 };
                    *w2.summary.lock().unwrap() = Some(serde_json::to_value(s).unwrap());
                    w2.agent.lock().unwrap().meta.stats.turns += 1;
                });
                Ok(Response::Ok)
            }
            _ => Err(RpcError::bad_request("not in the fake")),
        };
        let out = ServerFrame::Response { id: frame.id, result: r };
        if write_frame(&mut wr, &out).await.is_err() {
            break;
        }
    }
}

/// A sub-zero that only says hello: `mlc` insists on one being there (`MLC_SUBZERO=inproc` points it here).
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

fn start(sock: &Path) -> Arc<World> {
    if let Some(dir) = sock.parent() {
        start_sz(dir);
    }
    let listener = UnixListener::bind(sock).unwrap();
    let w = Arc::new(World { agent: Mutex::new(agent()), patches: Mutex::new(vec![]), fired: Mutex::new(vec![]), summary: Mutex::new(None) });
    let w2 = w.clone();
    tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            tokio::spawn(serve(s, w2.clone()));
        }
    });
    w
}

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

async fn mlc(dir: &Path, args: &[&str]) -> Out {
    let mut c = tokio::process::Command::new(env!("CARGO_BIN_EXE_mlc"));
    c.env("MLC_HOME", dir).env("HOME", dir).env("NO_COLOR", "1").env("MLC_SUBZERO", "inproc").env("MLC_SUBZERO_SOCKET", dir.join("sz.sock")).env_remove("MLC_SOCKET").arg("--socket").arg(dir.join("mlcd.sock")).arg("--no-autostart").args(args).stdin(std::process::Stdio::null()).kill_on_drop(true);
    let o = tokio::time::timeout(Duration::from_secs(60), c.output()).await.expect("mlc timed out").unwrap();
    Out { code: o.status.code().unwrap_or(-1), stdout: String::from_utf8_lossy(&o.stdout).into_owned(), stderr: String::from_utf8_lossy(&o.stderr).into_owned() }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invalid_effort_lists_the_levels_of_that_model_and_sends_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let w = start(&dir.path().join("mlcd.sock"));
    let o = mlc(dir.path(), &["agent", "set", "@coder", "--effort", "turbo"]).await;
    assert_eq!(o.code, 2, "{}{}", o.stdout, o.stderr);
    for want in ["turbo", "none (Off)", "low (Low)", "xhigh (Extra high)", "max (Max)", "default"] {
        assert!(o.stderr.contains(want), "{want} in {}", o.stderr);
    }
    assert!(w.patches.lock().unwrap().is_empty());

    // The same mistake against the other model lists that model's levels, not the first one's.
    let o = mlc(dir.path(), &["agent", "set", "@coder", "--model", "custom:mock:always-thinks", "--effort", "max"]).await;
    assert_eq!(o.code, 2);
    assert!(o.stderr.contains("high (High)") && !o.stderr.contains("xhigh") && !o.stderr.contains("none (Off)"), "{}", o.stderr);
    assert!(w.patches.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thinking_off_is_refused_for_a_model_that_cannot_be_switched_off() {
    let dir = tempfile::tempdir().unwrap();
    let w = start(&dir.path().join("mlcd.sock"));
    let o = mlc(dir.path(), &["agent", "set", "@coder", "--model", "custom:mock:always-thinks", "--thinking", "off"]).await;
    assert_eq!(o.code, 2, "{}", o.stderr);
    assert!(o.stderr.contains("cannot be switched off"), "{}", o.stderr);
    let o = mlc(dir.path(), &["agent", "set", "@coder", "--model", "custom:mock:plain", "--fast", "on"]).await;
    assert_eq!(o.code, 2);
    assert!(o.stderr.contains("no fast mode"), "{}", o.stderr);
    assert!(w.patches.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_valid_combination_is_one_patch_that_keeps_the_rest_of_the_tuning() {
    let dir = tempfile::tempdir().unwrap();
    let w = start(&dir.path().join("mlcd.sock"));
    let o = mlc(dir.path(), &["agent", "set", "@coder", "--effort", "xhigh", "--fast", "on", "--guardrails", "high", "--summaries", "off", "--summarize-at", "60", "--spawn", "off"]).await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let patches = w.patches.lock().unwrap().clone();
    assert_eq!(patches.len(), 1, "one UpdateAgent");
    let p = &patches[0];
    assert_eq!(p.reasoning_effort, Some(Some("xhigh".into())));
    assert_eq!((p.model.clone(), p.provider.clone()), (None, None));
    assert_eq!(
        p.tuning,
        Some(AgentTuning {
            guardrails: Some(GuardrailPreset::High),
            speed: Some(Speed::Fast),
            compact: Some(CompactTuning { enabled: Some(false), threshold_pct: Some(60), model: None }),
            key: Some("work".into()),
            route: None,
            spawn: Some(false),
            soul: None,
        })
    );
    for want in ["effort: xhigh", "guardrails: high", "fast: on", "summaries: off, at 60%", "spawn: off"] {
        assert!(o.stdout.contains(want), "{want} in {}", o.stdout);
    }

    // Clearing goes back to defaults, and thinking maps onto the effort string.
    let o = mlc(dir.path(), &["agent", "set", "@coder", "--thinking", "off", "--fast", "default", "--key", "default"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let p = w.patches.lock().unwrap()[1].clone();
    assert_eq!(p.reasoning_effort, Some(Some("none".into())));
    let t = p.tuning.unwrap();
    assert_eq!((t.speed, t.key), (None, None));
    assert_eq!(t.guardrails, Some(GuardrailPreset::High), "untouched settings stay");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switching_model_drops_an_effort_the_new_model_lacks() {
    let dir = tempfile::tempdir().unwrap();
    let w = start(&dir.path().join("mlcd.sock"));
    w.agent.lock().unwrap().spec.reasoning_effort = Some("max".into());
    let o = mlc(dir.path(), &["agent", "set", "coder", "--model", "custom:mock:always-thinks"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let p = w.patches.lock().unwrap()[0].clone();
    assert_eq!((p.provider, p.model.as_deref()), (Some(ProviderId::Custom("mock".into())), Some("always-thinks")));
    assert_eq!(p.reasoning_effort, Some(None));
    assert!(o.stdout.contains("effort: default (medium)"), "{}", o.stdout);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fire_sends_the_reason_and_models_detail_shows_what_each_model_can_do() {
    let dir = tempfile::tempdir().unwrap();
    let w = start(&dir.path().join("mlcd.sock"));
    let o = mlc(dir.path(), &["agent", "fire", "@coder", "--reason", "keeps looping"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(w.fired.lock().unwrap()[0].1.as_deref(), Some("keeps looping"));

    let o = mlc(dir.path(), &["models", "--detail", "--search", "SWITCH"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("low medium high xhigh max, off ok") && o.stdout.contains("$1.25 / $10") && o.stdout.contains("41"), "{}", o.stdout);
    assert!(!o.stdout.contains("always-thinks"), "search filters");
    let o = mlc(dir.path(), &["models", "--detail"]).await;
    assert!(o.stdout.contains("mandatory") && o.stdout.contains("switch"), "{}", o.stdout);
    let o = mlc(dir.path(), &["--json", "models", "--search", "plain"]).await;
    let v: Vec<ModelInfo> = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_model_that_always_thinks_without_levels_is_not_offered_as_a_switch() {
    let dir = tempfile::tempdir().unwrap();
    let _w = start(&dir.path().join("mlcd.sock"));
    let o = mlc(dir.path(), &["models", "--detail", "--search", "always-on"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let row = o.stdout.lines().find(|l| l.contains("always-on")).unwrap_or_else(|| panic!("{}", o.stdout));
    let cells: Vec<&str> = row.split("  ").map(str::trim).filter(|c| !c.is_empty()).collect();
    assert!(cells.contains(&"on") && cells.contains(&"mandatory"), "{row}");
    assert!(!row.contains("on/off"), "it cannot be switched off: {row}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn summarize_waits_for_the_turn_that_writes_the_summary() {
    let dir = tempfile::tempdir().unwrap();
    let _w = start(&dir.path().join("mlcd.sock"));
    let o = mlc(dir.path(), &["agent", "summarize", "@coder"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("the user asked for a parser") && o.stdout.contains("summary 1"), "{}", o.stdout);
    assert!(!o.stdout.contains("nothing to summarize"), "{}", o.stdout);
}
