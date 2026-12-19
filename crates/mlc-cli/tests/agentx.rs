//! `mlc agent set|fire|rehire|summarize`, `mlc models --detail`, `mlc capabilities` and `mlc helpers` against a fake
//! mlcd on a temp socket.

use mlc_protocol::capability::{self, Capability, HelperChoice, HelperModel};
use mlc_protocol::reasoning::{FastCaps, FastKind, ModelPrice, ReasoningCaps};
use mlc_protocol::tuning::{AgentTuning, CompactTuning, GuardrailPreset, Speed, StoredSummary, settings};
use mlc_protocol::wire::{read_frame, write_frame};
use mlc_protocol::*;
use serde_json::{Value, json};
use std::collections::HashMap;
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
    /// Predates `capabilities.v1` (and version reporting): the capability requests are not answered.
    old: bool,
    /// Every other setting.
    settings: Mutex<HashMap<String, Value>>,
    /// `ResolveCapabilities` requests, in order.
    resolves: Mutex<Vec<(ProviderId, String, Option<AgentId>)>>,
}

impl World {
    /// What Malachite provides, the way mlcd works it out: Auto picks `switchy` to look at images and nothing to
    /// listen; a chosen helper is used as chosen.
    fn services(&self) -> HarnessServices {
        let s = self.settings.lock().unwrap();
        let mock = || ProviderId::Custom("mock".into());
        let helper = |key: &str, auto: Option<HelperModel>| match HelperChoice::from_setting(s.get(key)) {
            HelperChoice::Auto => auto,
            HelperChoice::Off => None,
            HelperChoice::Model(m) => {
                let label = format!("Picked {}", m.model);
                Some(m.with_label(label))
            }
        };
        HarnessServices {
            web_search: Some("Brave Search".into()),
            web_fetch: true,
            vision_helper: helper(settings::VISION_HELPER, Some(HelperModel::new(mock(), "switchy").with_label("Name of switchy (Mock)"))),
            audio_helper: helper(settings::AUDIO_HELPER, None),
            file_text: capability::file_text_from_setting(s.get(settings::FILE_TEXT)),
            image_maker: Some(HelperModel::new(mock(), "painter").with_label("Name of painter (Mock)")),
            browser: true,
            spawn: s.get(settings::SPAWN_ENABLED) != Some(&Value::Bool(false)),
        }
    }
}

fn model(id: &str, caps: ModelCaps) -> ModelInfo {
    ModelInfo { provider: ProviderId::Custom("mock".into()), id: id.into(), display_name: format!("Name of {id}"), context_window: 200_000, supports_reasoning: caps.reasoning.supported, caps }
}

/// A `claude` CLI model as its backend lists it: it sees, its list entry says nothing about PDFs or the web.
fn claude() -> ModelInfo {
    let caps = ModelCaps { reasoning: ReasoningCaps::from_levels(true, false, None, &["low".into(), "high".into()], None, false), tools: Some(true), vision: true, ..Default::default() };
    ModelInfo { provider: ProviderId::ClaudeCode, id: "opus".into(), display_name: "Claude Opus".into(), context_window: 200_000, supports_reasoning: true, caps }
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
    // Makes images, reads text only, cannot call tools.
    let painter = ModelCaps { tools: Some(false), input_modalities: vec!["text".into()], output_modalities: vec!["image".into()], ..Default::default() };
    vec![model("always-thinks", always), model("switchy", switchy), model("plain", ModelCaps::default()), model("always-on", always_on), model("painter", painter), claude()]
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
            Request::Hello { .. } => {
                let build = (!w.old).then(|| build::current("mlcd"));
                Ok(Response::Hello { protocol_version: PROTOCOL_VERSION, daemon_version: "fake".into(), build })
            }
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
            Request::GetSetting { key } => Ok(Response::Setting(w.settings.lock().unwrap().get(&key).cloned())),
            Request::SetSetting { key, value } => {
                w.settings.lock().unwrap().insert(key, value);
                Ok(Response::Ok)
            }
            Request::HarnessServices if !w.old => Ok(Response::HarnessServices(w.services())),
            Request::ResolveCapabilities { provider, model, agent } if !w.old => {
                w.resolves.lock().unwrap().push((provider.clone(), model.clone(), agent));
                let caps = models().into_iter().find(|m| m.provider == provider && m.id == model).map(|m| m.caps).unwrap_or_default();
                // The agent has no browser and spawns only when both switches allow it: its answer differs from the
                // listed model's.
                let all = w.services();
                let s = HarnessServices { browser: false, spawn: all.spawn && w.agent.lock().unwrap().spec.tuning.spawn != Some(false), ..all };
                Ok(Response::Capabilities(capability::resolve(&provider, &caps, &s)))
            }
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

fn start(sock: &Path) -> Arc<World> { start_as(sock, false) }

/// `old`: an mlcd from before capabilities (no `capabilities.v1`, no build report).
fn start_as(sock: &Path, old: bool) -> Arc<World> {
    if let Some(dir) = sock.parent() {
        start_sz(dir);
    }
    let listener = UnixListener::bind(sock).unwrap();
    let w = Arc::new(World {
        agent: Mutex::new(agent()),
        patches: Mutex::new(vec![]),
        fired: Mutex::new(vec![]),
        summary: Mutex::new(None),
        old,
        settings: Mutex::new(HashMap::new()),
        resolves: Mutex::new(vec![]),
    });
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

/// The cells of the table row of `id`.
fn row_of<'a>(stdout: &'a str, id: &str) -> &'a str {
    stdout.lines().find(|l| l.split_whitespace().nth(1) == Some(id)).unwrap_or_else(|| panic!("no row {id} in {stdout}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn models_detail_shows_who_does_each_capability_and_unknown_as_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let _w = start(&dir.path().join("mlcd.sock"));
    let o = mlc(dir.path(), &["models", "--detail"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let header = o.stdout.lines().next().unwrap();
    assert!(header.contains("CAPS") && !header.contains("TOOLS") && !header.contains("VISION"), "{header}");
    // Claude Code reads and goes on the web with its own tools: no `*`, and no sandbox browser.
    let opus = row_of(&o.stdout, "opus");
    // Audio never reaches the `claude` CLI and no helper hears it: left out, not unknown.
    assert!(opus.contains("see pdf draw* ") && opus.contains(" search fetch ") && !opus.contains("search*") && !opus.contains("browse") && !opus.contains("hear"), "{opus}");
    // A model nobody says anything about: what Malachite provides has `*`, the rest is unknown, never left out.
    let plain = row_of(&o.stdout, "plain");
    for w in ["see*", "pdf*", "hear?", "draw*", "speak?", "tools?", "json?", "search*", "fetch*", "browse*"] {
        assert!(plain.split_whitespace().any(|t| t == w), "{w} in {plain}");
    }
    // A model that makes images and cannot call tools gets nothing Malachite does through a tool.
    let painter = row_of(&o.stdout, "painter");
    assert!(painter.contains("draw") && painter.contains("no-tools") && !painter.contains('*'), "{painter}");
    assert!(o.stdout.contains("word?: nobody says") && o.stdout.contains("mlc capabilities <provider:model>"), "{}", o.stdout);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capabilities_in_full_for_a_model_and_as_an_agent_gets_them() {
    let dir = tempfile::tempdir().unwrap();
    let w = start(&dir.path().join("mlcd.sock"));
    let o = mlc(dir.path(), &["capabilities", "claude-code:opus"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.starts_with("Claude Opus  claude-code:opus\n"), "{}", o.stdout);
    for want in ["Native (via Read)", "Native (via WebSearch)", "Native (via WebFetch)", "Malachite: spawn_agent (Name of painter (Mock))", "Malachite's web_fetch and web_search not offered"] {
        assert!(o.stdout.contains(want), "{want} in {}", o.stdout);
    }
    assert!(w.resolves.lock().unwrap().is_empty(), "a model alone is resolved here, like the app's chips");

    let o = mlc(dir.path(), &["caps", "custom:mock:plain"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let line = |label: &str| o.stdout.lines().find(|l| l.contains(label)).unwrap_or_else(|| panic!("{label} in {}", o.stdout)).to_string();
    assert!(line("Images").contains("Malachite: read_file (Name of switchy (Mock) (vision helper))"), "{}", o.stdout);
    assert!(line("Audio").contains("Unknown (nobody says): Choose an audio helper in Settings → Models (mlc helpers audio <provider:model>)"), "{}", o.stdout);
    assert!(line("Structured output").contains("Unknown (nobody says)") && line("Tools").contains("Native (assumed"), "{}", o.stdout);
    assert!(line("Web search").contains("Malachite: web_search (Brave Search)"), "{}", o.stdout);
    assert!(!o.stdout.contains("Unavailable"), "nothing here is known to be missing: {}", o.stdout);

    let o = mlc(dir.path(), &["--json", "capabilities", "custom:mock:PLAIN"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let r: ResolvedCapabilities = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(r.items.len(), Capability::ALL.len());
    assert_eq!(r.get(Capability::WebSearch).unwrap().resolution.tool(), Some("web_search"));

    // As the agent gets them: mlcd answers, with the agent's own model. Its own switch keeps it from spawning, so
    // that switch is the fix; with spawning off for every agent too, both are.
    w.agent.lock().unwrap().spec.tuning.spawn = Some(false);
    let o = mlc(dir.path(), &["capabilities", "--agent", "@coder"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let id = w.agent.lock().unwrap().id;
    assert_eq!(w.resolves.lock().unwrap().clone(), vec![(ProviderId::Custom("mock".into()), "switchy".to_string(), Some(id))]);
    assert!(o.stdout.starts_with("@coder on Name of switchy  custom:mock:switchy\n"), "{}", o.stdout);
    assert!(o.stdout.contains("Allow spawning in Settings → Agents (mlc agent set @coder --spawn on)"), "{}", o.stdout);
    assert!(o.stdout.lines().any(|l| l.contains("Browser") && l.trim_end().ends_with("Unavailable")), "{}", o.stdout);
    w.settings.lock().unwrap().insert(settings::SPAWN_ENABLED.into(), json!(false));
    let o = mlc(dir.path(), &["capabilities", "--agent", "@coder"]).await;
    assert!(o.stdout.contains("(mlc setting agents.spawn.enabled true, and mlc agent set @coder --spawn on)"), "{}", o.stdout);
    w.agent.lock().unwrap().spec.tuning.spawn = None;
    let o = mlc(dir.path(), &["capabilities", "--agent", "@coder"]).await;
    assert!(o.stdout.contains("Allow spawning in Settings → Agents (mlc setting agents.spawn.enabled true)"), "{}", o.stdout);
    w.settings.lock().unwrap().remove(settings::SPAWN_ENABLED);
    w.resolves.lock().unwrap().truncate(1);
    let o = mlc(dir.path(), &["--json", "capabilities", "--agent", "coder", "claude-code:opus"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(serde_json::from_str::<ResolvedCapabilities>(&o.stdout).is_ok(), "{}", o.stdout);
    assert_eq!(w.resolves.lock().unwrap()[1], (ProviderId::ClaudeCode, "opus".to_string(), Some(id)));

    // Mistakes are refused before anything is asked.
    let o = mlc(dir.path(), &["capabilities", "custom:mock:nope"]).await;
    assert_eq!(o.code, 2);
    assert!(o.stderr.contains("custom:mock has no model `nope`"), "{}", o.stderr);
    let o = mlc(dir.path(), &["capabilities", "--agent", "@coder", "openrouter:x/y"]).await;
    assert_eq!(o.code, 2);
    assert!(o.stderr.contains("openrouter lists no models right now"), "{}", o.stderr);
    let o = mlc(dir.path(), &["capabilities", "opus"]).await;
    assert_eq!(o.code, 2);
    assert!(o.stderr.contains("is not provider:model"), "{}", o.stderr);
    assert_eq!(w.resolves.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_daemon_is_told_it_is_too_old_for_capabilities() {
    let dir = tempfile::tempdir().unwrap();
    let w = start_as(&dir.path().join("mlcd.sock"), true);
    let o = mlc(dir.path(), &["models", "--detail"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let header = o.stdout.lines().next().unwrap();
    assert!(header.contains("TOOLS") && header.contains("VISION") && !header.contains("CAPS"), "{header}");
    assert!(o.stderr.contains("too old for capabilities"), "{}", o.stderr);
    for args in [&["capabilities", "custom:mock:plain"][..], &["helpers"], &["helpers", "vision", "auto"], &["caps", "--agent", "@coder"]] {
        let o = mlc(dir.path(), args).await;
        assert_eq!(o.code, 1, "{args:?}: {}", o.stdout);
        assert!(o.stderr.contains("mlcd is too old for capabilities") && o.stderr.contains("mlc daemon --restart"), "{args:?}: {}", o.stderr);
    }
    assert!(w.settings.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn helpers_show_what_auto_picked_and_take_only_a_model_that_does_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let w = start(&dir.path().join("mlcd.sock"));
    let o = mlc(dir.path(), &["helpers"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let line = |label: &str| o.stdout.lines().find(|l| l.starts_with(label)).unwrap_or_else(|| panic!("{label} in {}", o.stdout)).to_string();
    assert!(line("Vision helper").contains("auto → Name of switchy (Mock)  custom:mock:switchy"), "{}", o.stdout);
    assert!(line("Audio helper").contains("auto → none available"), "{}", o.stdout);
    assert!(line("PDF text").contains("on (text extracted by Malachite)"), "{}", o.stdout);
    assert!(line("Web search").contains("web_search (Brave Search)") && line("Makes images").contains("Name of painter (Mock)"), "{}", o.stdout);
    let o = mlc(dir.path(), &["--json", "helpers"]).await;
    let v: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!((v["vision_helper"].clone(), v["file_text"].clone()), (json!("auto"), json!("extract")));
    assert_eq!(v["services"]["vision_helper"]["model"], json!("switchy"));

    let o = mlc(dir.path(), &["helpers", "vision", "custom:mock:SWITCHY"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout.trim(), "vision helper: Picked switchy  custom:mock:switchy");
    let stored = w.settings.lock().unwrap().get(settings::VISION_HELPER).cloned().unwrap();
    assert_eq!(HelperChoice::from_setting(Some(&stored)), HelperChoice::Model(HelperModel::new(ProviderId::Custom("mock".into()), "switchy")));

    // A model that cannot look at images itself, or that nobody says can, is refused and nothing changes.
    for (model, why) in [
        ("custom:mock:plain", "nobody says whether Name of plain (custom:mock:plain) can see images"),
        ("custom:mock:painter", "cannot see images on Malachite's route"),
        ("custom:mock:nope", "custom:mock has no model `nope`"),
        ("switchy", "is not provider:model"),
    ] {
        let o = mlc(dir.path(), &["helpers", "vision", model]).await;
        assert_eq!(o.code, 2, "{model}: {}", o.stdout);
        assert!(o.stderr.contains(why), "{model}: {}", o.stderr);
    }
    assert_eq!(w.settings.lock().unwrap().get(settings::VISION_HELPER), Some(&stored));
    let o = mlc(dir.path(), &["helpers", "audio", "custom:mock:switchy"]).await;
    assert_eq!(o.code, 2);
    assert!(o.stderr.contains("can hear audio"), "{}", o.stderr);

    let o = mlc(dir.path(), &["helpers", "audio", "OFF"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.starts_with("audio helper: off"), "{}", o.stdout);
    assert_eq!(w.settings.lock().unwrap().get(settings::AUDIO_HELPER), Some(&json!("off")));
    let o = mlc(dir.path(), &["helpers", "vision", "auto"]).await;
    assert!(o.stdout.starts_with("vision helper: auto → Name of switchy (Mock)"), "{}", o.stdout);
    assert_eq!(w.settings.lock().unwrap().get(settings::VISION_HELPER), Some(&json!("auto")));

    let o = mlc(dir.path(), &["helpers", "pdf-text", "off"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.starts_with("PDF text: off"), "{}", o.stdout);
    assert_eq!(w.settings.lock().unwrap().get(settings::FILE_TEXT), Some(&json!("off")));
    let o = mlc(dir.path(), &["--json", "helpers", "pdf-text", "on"]).await;
    let v: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!((v["value"].clone(), v["in_use"].clone()), (json!("extract"), json!(true)));
    let o = mlc(dir.path(), &["helpers", "pdf-text", "maybe"]).await;
    assert_eq!(o.code, 2);
    assert!(o.stderr.contains("pdf-text takes on or off, not `maybe`"), "{}", o.stderr);
    assert_eq!(w.settings.lock().unwrap().get(settings::FILE_TEXT), Some(&json!("extract")));
}
