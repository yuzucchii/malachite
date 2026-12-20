//! `mlc usage`, and the waiting state in `mlc agent ls|status` and `mlc status`, against a fake mlcd on a temp
//! socket (docs/specs/usage.md §5). The fake keeps the usage the way mlcd does: holds on the agents, caps and
//! pause-on-warning, and records every usage request it gets.

use mlc_cli::commands::usage::{Zone, clock_text};
use mlc_protocol::lifecycle::AgentStatusEntry;
use mlc_protocol::usage::{SUBSCRIPTION, cap_notice};
use mlc_protocol::wire::{read_frame, write_frame};
use mlc_protocol::*;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};

const HOUR: u64 = 3_600_000;

struct World {
    agents: Mutex<Vec<AgentInfo>>,
    caps: Mutex<SpendCaps>,
    pause: Mutex<(bool, Option<u8>)>,
    reports: Vec<UsageReport>,
    /// Every usage request, in order.
    usage_requests: Mutex<Vec<Request>>,
    /// Predates usage: no `usage.v1` in its `Hello`, and the usage requests are unknown to it.
    old: bool,
    /// When the Claude limit resets.
    until: u64,
}

impl World {
    fn status(&self, only: Option<AgentId>) -> UsageStatus {
        let caps = self.caps.lock().unwrap().clone();
        let agents = self.agents.lock().unwrap();
        let (pause_on_warning, pause_at_pct) = *self.pause.lock().unwrap();
        UsageStatus {
            providers: self.reports.clone(),
            agents: agents
                .iter()
                .filter(|a| only.is_none_or(|id| id == a.id))
                .map(|a| AgentUsage { agent: a.id, spend: a.meta.spend, hold: a.meta.hold.clone(), cap_micro_usd: caps.agent_cap(&a.id) })
                .collect(),
            caps,
            pause_on_warning,
            pause_at_pct,
        }
    }

    fn agent(&self, name: &str) -> AgentInfo { self.agents.lock().unwrap().iter().find(|a| a.spec.name == name).unwrap().clone() }

    fn requests(&self) -> Vec<Request> { self.usage_requests.lock().unwrap().clone() }

    /// The usage requests that change something.
    fn changes(&self) -> Vec<Request> {
        self.requests().into_iter().filter(|r| !matches!(r, Request::UsageStatus { .. } | Request::RefreshUsage { .. })).collect()
    }
}

fn agent(name: &str, provider: ProviderId, model: &str) -> AgentInfo {
    AgentInfo {
        id: AgentId::new(),
        category: CategoryId::new(),
        room: Room::channel(ChannelId::new()),
        spec: AgentSpec {
            name: name.into(),
            provider,
            model: model.into(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: Default::default(),
        },
        state: AgentState::Idle,
        branch: format!("agent/{name}"),
        workdir: PathBuf::from("/tmp/w"),
        input_tokens: 0,
        output_tokens: 0,
        created_ms: now_ms(),
        meta: Default::default(),
    }
}

/// `coder` waits for Claude's 5-hour limit with a message queued, `api` (OpenRouter) is stopped at its $5.00 cap,
/// `lead` spawned `child`, and `idle` waits for nothing.
fn world(old: bool) -> World {
    let now = now_ms();
    let until = now + 2 * HOUR;
    let mut coder = agent("coder", ProviderId::ClaudeCode, "opus");
    let mut hold = UsageHold::new(ProviderId::ClaudeCode, SUBSCRIPTION, HoldReason::LimitReached, now - 10 * 60_000);
    hold.until_ms = Some(until);
    hold.window = Some("5-hour".into());
    hold.queue(MessageId::new());
    coder.meta.hold = Some(hold);
    let mut api = agent("api", ProviderId::OpenRouter, "z-ai/glm-5.2");
    api.meta.spend = AgentSpend { micro_usd: 5_030_000, estimated: false, turns: 14 };
    let mut cap = UsageHold::new(ProviderId::OpenRouter, "default", HoldReason::SpendCap, now - 5 * 60_000);
    cap.note = Some(cap_notice(5_000_000, 5_030_000));
    api.meta.hold = Some(cap);
    let mut lead = agent("lead", ProviderId::OpenRouter, "z-ai/glm-5.2");
    lead.meta.spend = AgentSpend { micro_usd: 1_200_000, estimated: true, turns: 3 };
    let mut child = agent("child", ProviderId::OpenRouter, "z-ai/glm-5.2");
    child.meta.parent = Some(lead.id);
    child.meta.depth = 1;
    let idle = agent("idle", ProviderId::ClaudeCode, "sonnet");
    let mut caps = SpendCaps::default();
    caps.agents.insert(api.id, 5_000_000);
    let mut five = UsageWindow::new("five_hour", LimitStatus::Rejected);
    five.resets_at_ms = Some(until);
    five.binding = true;
    let mut weekly = UsageWindow::new("seven_day", LimitStatus::Warning);
    weekly.used_pct = Some(91.0);
    weekly.resets_at_ms = Some(now + 3 * 24 * HOUR);
    let reports = vec![
        UsageReport { provider: ProviderId::ClaudeCode, account: SUBSCRIPTION.into(), meter: UsageMeter::Windows { windows: vec![five, weekly] }, source: MeterSource::Stream, observed_ms: now - 10 * 60_000 },
        UsageReport {
            provider: ProviderId::OpenRouter,
            account: "default".into(),
            meter: UsageMeter::Metered {
                input_tokens: 120_000,
                output_tokens: 9_000,
                cached_tokens: 0,
                spent_micro_usd: Some(6_230_000),
                cost_source: CostSource::Provider,
                credits_left_micro_usd: Some(3_770_000),
                credit_limit_micro_usd: Some(10_000_000),
            },
            source: MeterSource::Endpoint,
            observed_ms: now - 60_000,
        },
    ];
    World {
        agents: Mutex::new(vec![coder, api, lead, child, idle]),
        caps: Mutex::new(caps),
        pause: Mutex::new((false, None)),
        reports,
        usage_requests: Mutex::new(vec![]),
        old,
        until,
    }
}

fn is_usage(r: &Request) -> bool {
    matches!(
        r,
        Request::UsageStatus { .. }
            | Request::RefreshUsage { .. }
            | Request::ResumeHold { .. }
            | Request::CancelHold { .. }
            | Request::SetSpendCap { .. }
            | Request::SetPauseOnWarning { .. }
    )
}

/// Ends holds the way mlcd does: one agent's, or every hold of a provider's account.
fn end_holds(w: &World, agent: Option<AgentId>, provider: Option<ProviderId>) {
    for a in w.agents.lock().unwrap().iter_mut() {
        let hit = match (&agent, &provider, &a.meta.hold) {
            (Some(id), _, Some(_)) => *id == a.id,
            (None, Some(p), Some(h)) => h.provider == *p && h.reason != HoldReason::SpendCap,
            _ => false,
        };
        if hit {
            a.meta.hold = None;
        }
    }
}

async fn serve(stream: UnixStream, w: Arc<World>) {
    let (mut rd, mut wr) = stream.into_split();
    while let Ok(Some(frame)) = read_frame::<_, ClientFrame>(&mut rd).await {
        if is_usage(&frame.request) {
            w.usage_requests.lock().unwrap().push(frame.request.clone());
        }
        let r: Result<Response, RpcError> = match frame.request {
            Request::Hello { .. } => {
                let mut build = build::current("mlcd");
                if w.old {
                    build.caps.retain(|c| c != build::caps::USAGE_V1);
                }
                Ok(Response::Hello { protocol_version: PROTOCOL_VERSION, daemon_version: "fake".into(), build: Some(build) })
            }
            Request::ListAgents { .. } => Ok(Response::Agents(w.agents.lock().unwrap().clone())),
            Request::ListCategories => Ok(Response::Categories(vec![])),
            Request::ListPermissions { .. } => Ok(Response::Permissions(vec![])),
            Request::AuthStatus => Ok(Response::AuthStatus(vec![])),
            Request::AgentStatus { .. } => Ok(Response::AgentStatuses(
                w.agents
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|a| AgentStatusEntry { lifecycle: a.state.lifecycle(), agent: a.clone(), current_task: None, last_active_ms: now_ms(), resident: false, builtin: false })
                    .collect(),
            )),
            r if is_usage(&r) && w.old => Err(RpcError::bad_request("unknown request")),
            Request::UsageStatus { agent } => Ok(Response::Usage(w.status(agent))),
            Request::RefreshUsage { .. } => Ok(Response::Usage(w.status(None))),
            Request::ResumeHold { agent, provider } | Request::CancelHold { agent, provider } => {
                end_holds(&w, agent, provider);
                Ok(Response::Ok)
            }
            Request::SetSpendCap { scope, micro_usd } => {
                w.caps.lock().unwrap().set(&scope, micro_usd);
                Ok(Response::Ok)
            }
            Request::SetPauseOnWarning { on, at_pct } => {
                *w.pause.lock().unwrap() = (on, at_pct);
                Ok(Response::Ok)
            }
            _ => Err(RpcError::bad_request("not in the fake")),
        };
        if write_frame(&mut wr, &ServerFrame::Response { id: frame.id, result: r }).await.is_err() {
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

fn start(dir: &Path, old: bool) -> Arc<World> {
    start_sz(dir);
    let listener = UnixListener::bind(dir.join("mlcd.sock")).unwrap();
    let w = Arc::new(world(old));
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

/// The real `mlc`, confined to the temp dir, in UTC so times read the same everywhere.
async fn mlc(dir: &Path, args: &[&str]) -> Out {
    let mut c = tokio::process::Command::new(env!("CARGO_BIN_EXE_mlc"));
    c.env("MLC_HOME", dir)
        .env("HOME", dir)
        .env("NO_COLOR", "1")
        .env("TZ", "UTC")
        .env("MLC_SUBZERO", "inproc")
        .env("MLC_SUBZERO_SOCKET", dir.join("sz.sock"))
        .env_remove("MLC_SOCKET")
        .arg("--socket")
        .arg(dir.join("mlcd.sock"))
        .arg("--no-autostart")
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let o = tokio::time::timeout(Duration::from_secs(60), c.output()).await.expect("mlc timed out").unwrap();
    Out { code: o.status.code().unwrap_or(-1), stdout: String::from_utf8_lossy(&o.stdout).into_owned(), stderr: String::from_utf8_lossy(&o.stderr).into_owned() }
}

fn line_with<'a>(text: &'a str, needle: &str) -> &'a str {
    text.lines().find(|l| l.contains(needle)).unwrap_or_else(|| panic!("no line with {needle:?} in\n{text}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_shows_windows_dollars_waiting_agents_caps_and_pause() {
    let dir = tempfile::tempdir().unwrap();
    let w = start(dir.path(), false);
    let o = mlc(dir.path(), &["usage"]).await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let reset = clock_text(w.until, now_ms(), Zone::Fixed(0));
    let five = line_with(&o.stdout, "5-hour");
    assert!(five.contains("limit reached") && five.contains(&format!("resets {reset}")), "{five}");
    assert!(line_with(&o.stdout, "weekly").contains("91% used, near the limit"), "{}", o.stdout);
    assert!(o.stdout.contains("OpenRouter · key default") && o.stdout.contains("$6.23 spent (the provider's figure)"), "{}", o.stdout);
    assert!(o.stdout.contains("$3.77 of $10.00 credits left"), "{}", o.stdout);
    let coder = line_with(&o.stdout, "coder");
    assert!(coder.contains("waiting for Claude's 5-hour limit") && coder.contains("1 message queued"), "{coder}");
    let api = line_with(&o.stdout, " api ");
    assert!(api.contains("$5.03") && api.contains("stopped at its $5.00 cap ($5.03 spent)"), "{api}");
    assert!(line_with(&o.stdout, " lead ").contains("$1.20 (est.)"), "{}", o.stdout);
    assert!(!o.stdout.contains(" idle  "), "an agent that spends nothing and waits for nothing has no row: {}", o.stdout);
    assert!(o.stdout.contains("Pause on warning: off"), "{}", o.stdout);
    assert!(o.stdout.contains("mlc usage resume <agent>"), "{}", o.stdout);

    let o = mlc(dir.path(), &["--json", "usage"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let s: UsageStatus = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(s, w.status(None));
    assert!(w.changes().is_empty(), "looking changes nothing");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_and_cancel_act_on_what_waits_and_refuse_what_cannot_go_on() {
    let dir = tempfile::tempdir().unwrap();
    let w = start(dir.path(), false);
    let (coder, api) = (w.agent("coder"), w.agent("api"));

    // Two different things wait: name one.
    let o = mlc(dir.path(), &["usage", "resume"]).await;
    assert_eq!(o.code, 2, "{}{}", o.stdout, o.stderr);
    for want in ["2 agents wait for different things", "@coder", "waiting for Claude's 5-hour limit", "mlc usage resume @api", "mlc usage resume --provider claude-code"] {
        assert!(o.stderr.contains(want), "{want} in {}", o.stderr);
    }
    // Still over its cap: resuming would stop it again at once.
    let o = mlc(dir.path(), &["usage", "resume", "@api"]).await;
    assert_eq!(o.code, 2, "{}", o.stdout);
    assert!(o.stderr.contains("@api is still over its $5.00 cap ($5.03 spent)") && o.stderr.contains("mlc usage cap set --agent @api"), "{}", o.stderr);
    assert!(w.changes().is_empty(), "nothing sent: {:?}", w.changes());

    // Raise the cap, then resume.
    let o = mlc(dir.path(), &["usage", "cap", "set", "--agent", "@api", "10"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("@api's cap: $10.00") && o.stdout.contains("Stopped at a cap: @api"), "{}", o.stdout);
    let o = mlc(dir.path(), &["usage", "resume", "api"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("@api continues now") && o.stdout.contains("its cap is $10.00"), "{}", o.stdout);
    assert_eq!(
        w.changes(),
        vec![Request::SetSpendCap { scope: CapScope::Agent(api.id), micro_usd: Some(10_000_000) }, Request::ResumeHold { agent: Some(api.id), provider: None }]
    );

    // Only Claude's limit is left: a bare cancel ends the account's hold.
    let o = mlc(dir.path(), &["usage", "cancel"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("1 agent on Claude no longer waits: @coder") && o.stdout.contains("not delivered"), "{}", o.stdout);
    assert_eq!(w.changes().last(), Some(&Request::CancelHold { agent: None, provider: Some(ProviderId::ClaudeCode) }));
    assert!(w.agent("coder").meta.hold.is_none());

    // Nothing waits now.
    let sent = w.changes().len();
    let o = mlc(dir.path(), &["usage", "resume", "@coder"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("@coder is not waiting: nothing to resume"), "{}", o.stdout);
    let o = mlc(dir.path(), &["usage", "resume"]).await;
    assert!(o.stdout.contains("No agent is waiting"), "{}", o.stdout);
    assert_eq!(w.changes().len(), sent, "nothing sent");

    // A provider is sent as asked; a typo is refused.
    let o = mlc(dir.path(), &["--json", "usage", "resume", "--provider", "claude"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let v: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["action"], "resume");
    assert_eq!(w.changes().last(), Some(&Request::ResumeHold { agent: None, provider: Some(ProviderId::ClaudeCode) }));
    let o = mlc(dir.path(), &["usage", "cancel", "--provider", "nope-nope"]).await;
    assert_eq!(o.code, 2);
    assert!(o.stderr.contains("unknown provider"), "{}", o.stderr);
    let _ = coder;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn caps_in_dollars_swarms_by_their_root_pause_and_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let w = start(dir.path(), false);
    let (lead, api) = (w.agent("lead"), w.agent("api"));

    let o = mlc(dir.path(), &["usage", "cap", "set", "--default", "$1,250.75"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("default cap: $1,250.75"), "{}", o.stdout);
    // A swarm is named by any of its agents and kept under its root.
    let o = mlc(dir.path(), &["usage", "cap", "set", "--swarm", "@child", "20"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("cap of @lead's swarm: $20.00") && o.stdout.contains("@child was spawned within @lead's swarm"), "{}", o.stdout);
    let o = mlc(dir.path(), &["usage", "cap", "set", "--agent", "@api", "none"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("removed @api's own cap (the default $1,250.75 applies)"), "{}", o.stdout);
    // A cap on a subscription agent says what it can count.
    let o = mlc(dir.path(), &["usage", "cap", "set", "--agent", "@idle", "3"]).await;
    assert!(o.stdout.contains("runs on Claude's subscription"), "{}", o.stdout);
    assert_eq!(
        w.changes(),
        vec![
            Request::SetSpendCap { scope: CapScope::Default, micro_usd: Some(1_250_750_000) },
            Request::SetSpendCap { scope: CapScope::Swarm(lead.id), micro_usd: Some(20_000_000) },
            Request::SetSpendCap { scope: CapScope::Agent(api.id), micro_usd: None },
            Request::SetSpendCap { scope: CapScope::Agent(w.agent("idle").id), micro_usd: Some(3_000_000) },
        ]
    );
    // Mistakes are refused before anything is sent.
    for (amount, why) in [("0", "$0.00 cap"), ("five", "not an amount of dollars"), ("-5", "positive"), ("", "quote it")] {
        let o = mlc(dir.path(), &["usage", "cap", "set", "--default", amount]).await;
        assert_eq!(o.code, 2, "{amount}: {}", o.stdout);
        assert!(o.stderr.contains(why), "{amount}: {}", o.stderr);
    }
    assert_eq!(w.changes().len(), 4);

    let o = mlc(dir.path(), &["usage", "cap"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(line_with(&o.stdout, "swarm @lead").contains("$20.00") && line_with(&o.stdout, "swarm @lead").contains("$1.20 (est.) spent"), "{}", o.stdout);
    let o = mlc(dir.path(), &["--json", "usage", "cap"]).await;
    let caps: SpendCaps = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(caps.swarms.get(&lead.id), Some(&20_000_000));

    let o = mlc(dir.path(), &["usage", "pause", "on", "--at", "90"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("pause on warning: on at 90%"), "{}", o.stdout);
    let o = mlc(dir.path(), &["usage", "pause"]).await;
    assert!(o.stdout.contains("on at 90%"), "{}", o.stdout);
    let o = mlc(dir.path(), &["--json", "usage", "pause", "off"]).await;
    let v: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!((v["pause_on_warning"].clone(), v["pause_at_pct"].clone()), (Value::Bool(false), Value::Null));
    assert_eq!(&w.changes()[4..], [Request::SetPauseOnWarning { on: true, at_pct: Some(90) }, Request::SetPauseOnWarning { on: false, at_pct: None }]);

    let o = mlc(dir.path(), &["usage", "refresh", "openrouter"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stdout.contains("$3.77 of $10.00 credits left") && !o.stdout.contains("5-hour"), "only that provider: {}", o.stdout);
    assert_eq!(w.requests().last(), Some(&Request::RefreshUsage { provider: Some(ProviderId::OpenRouter) }));
    let o = mlc(dir.path(), &["usage", "refresh", "claude-code"]).await;
    assert!(o.stdout.contains("cannot be asked in between"), "{}", o.stdout);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_lists_and_status_show_who_waits_until_when() {
    let dir = tempfile::tempdir().unwrap();
    let w = start(dir.path(), false);
    let reset = clock_text(w.until, now_ms(), Zone::Fixed(0));

    let o = mlc(dir.path(), &["agent", "ls"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(line_with(&o.stdout, "coder").contains(&format!("waiting until {reset}")), "{}", o.stdout);
    assert!(line_with(&o.stdout, " api ").contains("stopped at its cap"), "{}", o.stdout);
    assert!(line_with(&o.stdout, " idle ").contains("idle"), "{}", o.stdout);

    let o = mlc(dir.path(), &["agent", "status"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    let coder = line_with(&o.stdout, "coder");
    assert!(coder.contains(&format!("waiting until {reset}")) && coder.contains("waiting for Claude's 5-hour limit"), "{coder}");

    let o = mlc(dir.path(), &["status"]).await;
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    let claude = line_with(&o.stdout, "Claude:");
    assert!(claude.contains(&format!("5-hour limit reached (resets {reset})")) && claude.contains("weekly 91% near the limit"), "{claude}");
    assert!(claude.contains(&format!("1 agent waiting until {reset}")), "{claude}");
    assert!(line_with(&o.stdout, "1 agent waiting:").contains("@api stopped at its cap"), "{}", o.stdout);
    let o = mlc(dir.path(), &["--json", "status"]).await;
    let v: Value = serde_json::from_str(&o.stdout).unwrap();
    assert!(v["usage"]["providers"].as_array().is_some_and(|p| p.len() == 2), "{}", o.stdout);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_daemon_is_told_it_is_too_old_and_the_rest_still_works() {
    let dir = tempfile::tempdir().unwrap();
    let w = start(dir.path(), true);
    for args in [&["usage"][..], &["usage", "resume", "@coder"], &["usage", "cap", "set", "--default", "5"], &["usage", "pause", "on"], &["usage", "refresh"]] {
        let o = mlc(dir.path(), args).await;
        assert_eq!(o.code, 1, "{args:?}: {}", o.stdout);
        assert!(o.stderr.contains("mlcd is too old for usage limits, spend and caps") && o.stderr.contains("mlc daemon --restart"), "{args:?}: {}", o.stderr);
    }
    assert!(w.requests().is_empty(), "nothing reaches a daemon that would not understand it: {:?}", w.requests());
    // `mlc status` and `mlc agent ls` do not need it: the holds travel on the agents.
    let o = mlc(dir.path(), &["status"]).await;
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(line_with(&o.stdout, "Claude:").contains("no limits seen yet · 1 agent waiting until"), "{}", o.stdout);
    let o = mlc(dir.path(), &["agent", "ls"]).await;
    assert!(line_with(&o.stdout, "coder").contains("waiting until"), "{}", o.stdout);
    assert!(w.requests().is_empty());
}
