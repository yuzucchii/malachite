//! `mlc goal|nudge|watch` and `mlc policy blocks|block|unblock|instead|reset|approvals|timeout|plans` against a fake mlcd
//! on a temp socket (docs/specs/autonomy.md §3.5, §4.4, §5). Output is checked as a person reads it: English, no cron.

use mlc_protocol::locks::{self, ApprovalEntry, Block, LockRow, PolicyView};
use mlc_protocol::tuning::{AgentTuning, settings};
use mlc_protocol::watch::*;
use mlc_protocol::wire::{read_frame, write_frame};
use mlc_protocol::*;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};

struct World {
    cat: Category,
    agent: AgentInfo,
    watches: Mutex<Vec<Watch>>,
    next: Mutex<u64>,
    blocks: Mutex<(Vec<Block>, Vec<String>)>,
    approvals: Mutex<Vec<ApprovalEntry>>,
    settings: Mutex<HashMap<String, Value>>,
    /// Every request but `Hello` and the lookups, by its debug name.
    sent: Mutex<Vec<String>>,
}

impl World {
    fn watch(&self, kind: WatchKind, on: WatchOn, action: WatchDo, goal: Option<String>, until: Option<String>) -> Watch {
        let mut n = self.next.lock().unwrap();
        *n += 1;
        let until_ms = until.and_then(|u| match when::parse_local(&u, now_ms()) {
            Ok(when::When::Once { at_ms }) => Some(at_ms as Millis),
            _ => None,
        });
        let w = Watch {
            id: WatchId(*n),
            kind,
            agent: self.agent.id,
            category: self.cat.id,
            next_ms: matches!(on, WatchOn::Timetable { .. }).then(|| now_ms() + 10 * 60_000),
            on,
            action,
            goal,
            until_ms,
            made_by: Author::Human,
            created_ms: now_ms(),
            fires: 0,
            last_fired_ms: None,
            stalls: 0,
            state: WatchState::Active,
            by_coordinator: false,
            tied_to: None,
            waited_on: vec![],
        };
        let mut all = self.watches.lock().unwrap();
        if matches!(kind, WatchKind::Goal | WatchKind::Nudge) {
            for o in all.iter_mut().filter(|o| o.kind == kind && o.state.is_live()) {
                o.state = WatchState::Ended { why: "replaced".into() };
            }
        }
        all.push(w.clone());
        w
    }

    fn view(&self) -> PolicyView {
        let (blocks, unblocked) = self.blocks.lock().unwrap().clone();
        let mut rows: Vec<LockRow> = locks::DEFAULT_LOCKS
            .iter()
            .map(|l| LockRow {
                title: l.title.to_string(),
                names: l.names.iter().map(|n| n.to_string()).collect(),
                critical: l.critical,
                instead: blocks.iter().find(|b| b.pattern == l.name()).map(|b| b.instead.clone()).unwrap_or_else(|| l.instead.to_string()),
                default_instead: l.instead.to_string(),
                unblocked: !l.critical && unblocked.iter().any(|u| u == l.name()),
                custom: false,
            })
            .collect();
        rows.extend(blocks.iter().filter(|b| locks::default_lock(&b.pattern).is_none()).map(|b| LockRow {
            title: String::new(),
            names: vec![b.pattern.clone()],
            critical: false,
            instead: b.instead.clone(),
            default_instead: String::new(),
            unblocked: false,
            custom: true,
        }));
        PolicyView { locks: rows, blocks, unblocked, rules: vec![], approvals: self.approvals.lock().unwrap().clone(), path: None }
    }
}

fn agent(cat: CategoryId) -> AgentInfo {
    AgentInfo {
        id: AgentId::new(),
        category: cat,
        room: Room::channel(ChannelId::new()),
        spec: AgentSpec {
            name: "kitsune".into(),
            provider: ProviderId::Custom("mock".into()),
            model: "m".into(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: AgentTuning::default(),
        },
        state: AgentState::Idle,
        branch: "agent/kitsune".into(),
        workdir: PathBuf::from("/tmp/w"),
        input_tokens: 0,
        output_tokens: 0,
        created_ms: now_ms(),
        meta: Default::default(),
    }
}

fn answer(w: &World, req: Request) -> Result<Response, RpcError> {
    match &req {
        Request::ListAgents { .. } | Request::ListCategories | Request::GetSetting { .. } | Request::GetPolicy | Request::ListApprovals | Request::WatchList { .. } => {}
        other => w.sent.lock().unwrap().push(format!("{other:?}").split([' ', '{']).next().unwrap_or("").to_string()),
    }
    Ok(match req {
        Request::ListAgents { .. } => Response::Agents(vec![w.agent.clone()]),
        Request::ListCategories => Response::Categories(vec![w.cat.clone()]),
        Request::GoalSet { text, until, .. } => Response::Watch(w.watch(WatchKind::Goal, WatchOn::AgentIdle, WatchDo::Nudge { text: None }, Some(text), until)),
        Request::GoalClear { .. } => {
            for o in w.watches.lock().unwrap().iter_mut().filter(|o| o.kind == WatchKind::Goal && o.state.is_live()) {
                o.state = WatchState::Ended { why: text::CLEARED.into() };
            }
            Response::Ok
        }
        Request::NudgeSet { every, message, .. } => {
            let on = WatchOn::Timetable { when: every.unwrap_or_else(|| "every 10 minutes".into()) };
            Response::Watch(w.watch(WatchKind::Nudge, on, WatchDo::Nudge { text: message }, None, None))
        }
        Request::NudgeOff { .. } => {
            w.watches.lock().unwrap().retain(|o| o.kind != WatchKind::Nudge);
            Response::Ok
        }
        Request::WatchAdd { on, action, kind, goal, until, .. } => Response::Watch(w.watch(kind, on, action, goal, until)),
        Request::WatchList { category, .. } => {
            Response::Watches(w.watches.lock().unwrap().iter().filter(|o| category.is_none_or(|c| c == o.category)).cloned().collect())
        }
        Request::WatchRemove { id } => {
            let mut all = w.watches.lock().unwrap();
            let n = all.len();
            all.retain(|o| o.id != id);
            if all.len() == n {
                return Err(RpcError::not_found(format!("watch #{id}")));
            }
            Response::Ok
        }
        Request::WatchPause { id } | Request::WatchResume { id } => {
            let pause = w.sent.lock().unwrap().last().is_some_and(|s| s == "WatchPause");
            let mut all = w.watches.lock().unwrap();
            let o = all.iter_mut().find(|o| o.id == id).ok_or_else(|| RpcError::not_found("watch"))?;
            o.state = if pause { WatchState::Paused { why: "paused by the owner".into() } } else { WatchState::Active };
            Response::Watch(o.clone())
        }
        Request::GetPolicy => Response::Policy(w.view()),
        Request::SetBlocks { blocks, unblocked } => {
            if let Some(u) = unblocked.iter().find(|u| locks::is_critical(u)) {
                return Err(RpcError::bad_request(locks::cant_unblock(u)));
            }
            *w.blocks.lock().unwrap() = (blocks, unblocked);
            Response::Policy(w.view())
        }
        Request::ListApprovals => Response::Approvals(w.approvals.lock().unwrap().clone()),
        Request::AddApproval { scope, agent, category, signature } => {
            let agent = agent.map(|_| w.agent.id);
            w.approvals.lock().unwrap().push(ApprovalEntry { scope, agent, category, signature });
            Response::Approvals(w.approvals.lock().unwrap().clone())
        }
        Request::RevokeApproval { approval } => {
            w.approvals.lock().unwrap().retain(|a| *a != approval);
            Response::Approvals(w.approvals.lock().unwrap().clone())
        }
        Request::GetSetting { key } => Response::Setting(w.settings.lock().unwrap().get(&key).cloned()),
        Request::SetSetting { key, value } => {
            w.settings.lock().unwrap().insert(key, value);
            Response::Ok
        }
        _ => return Err(RpcError::bad_request("not in the fake")),
    })
}

async fn serve(stream: UnixStream, w: Arc<World>) {
    let (mut rd, mut wr) = stream.into_split();
    while let Ok(Some(frame)) = read_frame::<_, ClientFrame>(&mut rd).await {
        let r = match frame.request {
            Request::Hello { .. } => Ok(Response::Hello { protocol_version: PROTOCOL_VERSION, daemon_version: "fake".into(), build: Some(build::current("mlcd")) }),
            req => answer(&w, req),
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

fn start(dir: &Path) -> Arc<World> {
    start_sz(dir);
    let listener = UnixListener::bind(dir.join("mlcd.sock")).unwrap();
    let cat = Category { id: CategoryId::new(), name: "demo".into(), root: PathBuf::from("/tmp/demo"), position: 0, created_ms: now_ms() };
    let w = Arc::new(World {
        agent: agent(cat.id),
        cat,
        watches: Mutex::new(vec![]),
        next: Mutex::new(0),
        blocks: Mutex::new((vec![], vec![])),
        approvals: Mutex::new(vec![]),
        settings: Mutex::new(HashMap::new()),
        sent: Mutex::new(vec![]),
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
    c.env("MLC_HOME", dir)
        .env("HOME", dir)
        .env("NO_COLOR", "1")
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

fn ok(o: &Out) -> &str {
    assert_eq!(o.code, 0, "stdout: {}\nstderr: {}", o.stdout, o.stderr);
    &o.stdout
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn goals_nudges_and_watches_read_in_english() {
    let dir = tempfile::tempdir().unwrap();
    let w = start(dir.path());
    let d = dir.path();

    let s = mlc(d, &["goal", "set", "@kitsune", "finish", "the", "rig", "--until", "in 3 hours"]).await;
    assert!(ok(&s).starts_with("#1  @kitsune  Goal: finish the rig · 0 nudges\n    goal, set by you "), "{}", s.stdout);
    assert!(s.stdout.contains("· until ") && s.stdout.contains("(in 3 hours)"), "{}", s.stdout);
    let s = mlc(d, &["goal", "show", "kitsune"]).await;
    assert!(ok(&s).ends_with("    Goal: finish the rig\n"), "{}", s.stdout);
    // A typo in --until is explained before anything is sent.
    let s = mlc(d, &["goal", "set", "@kitsune", "x", "--until", "every day"]).await;
    assert!(s.code != 0 && s.stderr.contains("one moment"), "{}", s.stderr);

    let s = mlc(d, &["nudge", "set", "@kitsune", "every", "weekday", "at", "9:30", "--message", "post your plan"]).await;
    assert!(ok(&s).starts_with("#2  @kitsune  Nudged every weekday at 9:30 am · next in 10 min\n"), "{}", s.stdout);
    let s = mlc(d, &["nudge", "set", "@kitsune", "every", "2", "minutes"]).await;
    assert!(s.code != 0 && s.stderr.contains("every 5 minutes"), "{}", s.stderr);
    let s = mlc(d, &["nudge", "ls"]).await;
    assert!(ok(&s).starts_with("#2  @kitsune  Nudged every weekday at 9:30 am"), "{}", s.stdout);

    let s = mlc(d, &["watch", "add", "@kitsune", "--on", "silent:30", "--do", "notify", "kitsune went quiet"]).await;
    assert!(ok(&s).starts_with("#3  @kitsune  When it is quiet for 30 minutes: tell you: \"kitsune went quiet\"\n    watch, set by you"), "{}", s.stdout);
    let s = mlc(d, &["watch", "add", "@kitsune", "--on", "whenever"]).await;
    assert!(s.code != 0 && s.stderr.contains("I couldn't read"), "{}", s.stderr);
    let s = mlc(d, &["watch", "pause", "3"]).await;
    assert!(ok(&s).contains("· Paused: paused by the owner"), "{}", s.stdout);
    let s = mlc(d, &["watch", "ls", "--project", "demo"]).await;
    let out = ok(&s);
    assert!(out.contains("#1  @kitsune  Goal: finish the rig") && out.contains("#2  @kitsune  Nudged") && out.contains("#3  @kitsune  When it is quiet"), "{out}");
    assert!(!out.contains('*'), "no cron: {out}");
    let s = mlc(d, &["watch", "rm", "#3"]).await;
    assert_eq!(ok(&s), "removed watch #3\n");

    let s = mlc(d, &["goal", "clear", "@kitsune"]).await;
    assert_eq!(ok(&s), "cleared @kitsune's goal\n");
    let s = mlc(d, &["goal", "ls"]).await;
    assert_eq!(ok(&s), "No goals. Set one with `mlc goal set @agent \"…\"`.\n");
    let s = mlc(d, &["goal", "ls", "--all"]).await;
    assert!(ok(&s).contains("Ended: cleared by the owner"), "{}", s.stdout);
    let s = mlc(d, &["nudge", "off", "@kitsune"]).await;
    assert_eq!(ok(&s), "stopped nudging @kitsune\n");
    let s = mlc(d, &["--json", "watch", "ls"]).await;
    assert_eq!(serde_json::from_str::<Vec<Watch>>(ok(&s)).unwrap().len(), 0);

    let sent = w.sent.lock().unwrap().clone();
    assert_eq!(sent, ["GoalSet", "NudgeSet", "WatchAdd", "WatchPause", "WatchRemove", "GoalClear", "NudgeOff"], "{sent:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocked_commands_and_approvals() {
    let dir = tempfile::tempdir().unwrap();
    let w = start(dir.path());
    let d = dir.path();

    let s = mlc(d, &["policy", "blocks"]).await;
    let out = ok(&s);
    assert!(out.contains("Deleting files  blocked · critical\n    rm, unlink, rmdir, shred, srm, ") && out.contains("\n    Instead: Use delete_file"), "{out}");
    assert_eq!(out.matches("    Instead: ").count(), locks::DEFAULT_LOCKS.len());

    // rm can't be unblocked: refused before anything is sent.
    let s = mlc(d, &["policy", "unblock", "rm"]).await;
    assert!(s.code != 0 && s.stderr.contains("`rm` can't be unblocked (deleting must stay undoable)"), "{}", s.stderr);
    let s = mlc(d, &["policy", "unblock", "osascript"]).await;
    assert!(ok(&s).contains(" again.\nControlling other apps  unblocked\n    osascript"), "{}", s.stdout);
    let s = mlc(d, &["policy", "block", "git push --force*", "--instead", "Push normally."]).await;
    assert_eq!(ok(&s), "Agents can no longer run `git push --force*`.\ngit push --force*  blocked · yours\n    Instead: Push normally.\n");
    let s = mlc(d, &["policy", "instead", "kill", "Ask", "@chordinator", "to", "stop", "it."]).await;
    assert!(ok(&s).contains("Stopping processes  blocked · critical · your text\n    kill, killall, pkill, xkill") && s.stdout.ends_with("    Instead: Ask @chordinator to stop it.\n"), "{}", s.stdout);
    let s = mlc(d, &["policy", "reset", "kill"]).await;
    assert!(ok(&s).contains("Instead: You can't signal processes."), "{}", s.stdout);
    assert_eq!(w.blocks.lock().unwrap().clone(), (vec![Block { pattern: "git push --force*".into(), instead: "Push normally.".into() }], vec!["osascript".to_string()]));

    let s = mlc(d, &["policy", "approvals", "add", "cargo", "publish", "--project", "demo"]).await;
    assert_eq!(ok(&s), "Commands agents may run without asking:\n1  cargo publish  in project demo\n");
    let s = mlc(d, &["policy", "approvals", "add", "npm publish", "--agent", "@kitsune"]).await;
    assert!(ok(&s).ends_with("2  npm publish    for @kitsune\n"), "{}", s.stdout);
    let s = mlc(d, &["policy", "approvals", "add", "make release"]).await;
    assert!(s.code != 0, "a place is required: {}", s.stdout);
    let s = mlc(d, &["policy", "approvals", "revoke", "1"]).await;
    assert_eq!(ok(&s), "Commands agents may run without asking:\n1  npm publish  for @kitsune\n");
    let s = mlc(d, &["policy", "approvals", "revoke", "npm", "publish"]).await;
    assert!(ok(&s).starts_with("Nothing is approved ahead of time."), "{}", s.stdout);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeouts_and_plan_preapproval() {
    let dir = tempfile::tempdir().unwrap();
    let w = start(dir.path());
    let d = dir.path();

    let s = mlc(d, &["policy", "timeout"]).await;
    assert!(ok(&s).starts_with("Approval timeout: no timeout: prompts wait for you\n"), "{}", s.stdout);
    let s = mlc(d, &["policy", "timeout", "2", "minutes"]).await;
    assert!(s.code != 0 && s.stderr.contains("The shortest timeout is 5 minutes."), "{}", s.stderr);
    let s = mlc(d, &["policy", "timeout", "30", "minutes"]).await;
    assert!(ok(&s).starts_with("Approval timeout: 30 minutes\n  Commands: same as above\n"), "{}", s.stdout);
    let s = mlc(d, &["policy", "timeout", "none", "--kind", "plan"]).await;
    assert!(ok(&s).contains("  Plans: no timeout: prompts wait for you\n"), "{}", s.stdout);
    assert_eq!(w.settings.lock().unwrap().get(settings::APPROVALS_TIMEOUT), Some(&Value::String("30 minutes".into())));

    let s = mlc(d, &["policy", "plans", "@kitsune"]).await;
    assert_eq!(ok(&s), "Plans from @kitsune: ask me first\n");
    let s = mlc(d, &["policy", "plans", "@kitsune", "next"]).await;
    assert_eq!(ok(&s), "Plans from @kitsune: approve the next one, then ask again\n");
    assert_eq!(w.settings.lock().unwrap().get(&settings::agent_plans(&w.agent.id)), Some(&Value::String("next".into())));
}
