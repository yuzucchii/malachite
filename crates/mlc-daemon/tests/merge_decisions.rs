//! Merge decisions through the daemon (docs/VCS_FINGERPRINT_PLAN.md §6, F2):
//! the porcelain requests and their events, a file conflict by conflict, "show
//! code", and an agent settling the race of its own commit. (Agents that bring
//! branches in and land: `landing.rs`.)

use mlc_client::Client;
use mlc_daemon::{Daemon, DaemonConfig};
use mlc_protocol::*;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;

const WAIT: Duration = Duration::from_secs(20);

async fn call(c: &Client, req: Request) -> Response { c.call(req).await.unwrap_or_else(|e| panic!("{e}")) }

async fn call_err(c: &Client, req: Request) -> RpcError {
    match c.call(req).await {
        Err(mlc_client::ClientError::Rpc(e)) => e,
        other => panic!("expected an error, got {other:?}"),
    }
}

async fn read(c: &Client, category: CategoryId, branch: &str, path: &str) -> String {
    let Response::Log(l) = call(c, Request::Log { category, branch: Some(branch.into()), limit: 1 }).await else { panic!("log") };
    let Response::Diff(d) = call(c, Request::Diff { category, changeset: l[0].id }).await else { panic!("diff") };
    d.into_iter().find(|f| f.path == path).and_then(|f| f.diff).unwrap_or_default()
}

async fn tool(c: &Client, agent: AgentId, name: &str, input: serde_json::Value) -> ToolOutput {
    match call(c, Request::InvokeTool { agent, name: name.into(), input }).await {
        Response::ToolOutput(o) => o,
        other => panic!("{other:?}"),
    }
}

async fn wait_for(rx: &mut broadcast::Receiver<Event>, what: &str, mut f: impl FnMut(&Event) -> bool) -> Event {
    let fut = async {
        loop {
            match rx.recv().await {
                Ok(ev) if f(&ev) => return ev,
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("event stream closed: {e}"),
            }
        }
    };
    tokio::time::timeout(WAIT, fut).await.unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

/// The agent's turn on a message in its room is over (so its end-of-turn
/// commit does not race the test).
async fn turn_done(rx: &mut broadcast::Receiver<Event>, room: Room) {
    wait_for(rx, "the agent's reply", |e| matches!(e, Event::MessageFinished { room: r, .. } if *r == room)).await;
}

/// `req` (a merge into `agent`'s branch) while the agent is offline: an online, idle agent's working copy would follow
/// the merge at once and the agent would take a turn on the notice, so there would be no race to test.
async fn behind_her_back(c: &Client, agent: &AgentInfo, req: Request) -> Response {
    call(c, Request::AgentOff { agent: AgentRef::Id { id: agent.id }, confirm_busy: true }).await;
    let r = call(c, req).await;
    call(c, Request::AgentOn { agent: AgentRef::Id { id: agent.id }, deliver: None }).await;
    r
}

fn plumbing_free(text: &str) {
    for w in ["object", "blob", "tree", "segment", "refs", "gc ", "fingerprint"] {
        assert!(!text.to_lowercase().contains(w), "`{w}` in {text}");
    }
}

#[tokio::test]
async fn merge_decisions() {
    let home = tempfile::Builder::new().prefix("mlcdecide").tempdir().unwrap();
    // SAFETY: single-test binary; set before the daemon starts.
    unsafe { std::env::set_var("MLC_HOME", home.path()) };
    let mut cfg = DaemonConfig::with_data_dir(home.path().join("h"));
    cfg.token_store = Some(Arc::new(mlc_auth::MemoryTokenStore::new()));
    cfg.index_watch = false;
    cfg.sandbox = false;
    cfg.allow_network = false;
    cfg.claude_binary = Some(home.path().join("no-claude-here"));
    let d = Daemon::start(cfg).await.expect("daemon starts");
    let c = Client::connect(d.socket_path(), "decide-test").await.unwrap();
    c.call(Request::Subscribe { category: None }).await.unwrap();

    decide_show_finish_and_abort(&c, &project(home.path(), "decide")).await;
    an_agent_decides_and_finishes_a_merge_into_its_own_branch(&c, &project(home.path(), "race")).await;
    bit_by_bit_with_a_look_before_and_after(&c, &project(home.path(), "bits")).await;
    d.shutdown().await;
}

/// What `mlc merge` stands on: how a merge would go before it is made, choices kept while a file is only half decided,
/// a file left to the agent, contents from disk, long versions in pieces, and the result before it lands.
async fn bit_by_bit_with_a_look_before_and_after(c: &Client, project: &std::path::Path) {
    std::fs::write(project.join("two.txt"), "1\n2\n3\n4\n5\n6\n7\n8\n9\n").unwrap();
    std::fs::write(project.join("long.txt"), "base\n").unwrap();
    let Response::Category(cat) = call(c, Request::CreateCategory { name: "bits".into(), root: project.into() }).await else { panic!("category") };
    let long = |who: &str| (0..300_000).map(|i| format!("{who} {i} \u{e9}\n")).collect::<String>();
    let mut agents = Vec::new();
    for name in ["Ann", "Bob"] {
        let spec = AgentSpec {
            name: name.into(),
            provider: "custom:mock".parse().unwrap(),
            model: String::new(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: Default::default(),
        };
        let spawn = Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None };
        let Response::Agent(a) = call(c, spawn).await else { panic!("agent") };
        std::fs::write(a.workdir.join("two.txt"), format!("1\n{name} two\n3\n4\n5\n6\n7\n{name} eight\n9\n")).unwrap();
        std::fs::write(a.workdir.join("long.txt"), long(name)).unwrap();
        std::fs::write(a.workdir.join(format!("{name}.txt")), "own\n").unwrap();
        let o = tool(c, a.id, "commit", json!({"message": format!("{name}'s")})).await;
        assert!(!o.is_error, "{o:?}");
        agents.push(a);
    }
    let [ann, bob] = agents.as_slice() else { unreachable!() };
    let look = async |branch: Option<String>| match call(c, Request::MergeableBranches { category: cat.id, into: None, branch }).await {
        Response::MergeableBranches(v) => v,
        other => panic!("{other:?}"),
    };
    let v = look(None).await;
    assert_eq!(v.iter().map(|b| (b.agent, b.files.len(), b.conflicts.len())).collect::<Vec<_>>(), [(Some(bob.id), 3, 0), (Some(ann.id), 3, 0)], "newest first");
    call(c, Request::Merge { category: cat.id, branch: bob.branch.clone(), into: None }).await;
    // Work that is in no commit is said, not left out silently.
    std::fs::write(ann.workdir.join("later.txt"), "not committed\n").unwrap();
    let v = look(Some(ann.branch.clone())).await;
    assert_eq!((v.len(), v[0].conflicts.as_slice()), (1, &["long.txt".to_string(), "two.txt".into()][..]));
    assert!(v[0].note.as_ref().is_some_and(|n| n.contains("`later.txt`")), "{v:?}");
    assert_eq!(look(None).await.len(), 1, "Bob has nothing left to bring");

    let Response::Merged { merge: Some(id), head, .. } = call(c, Request::Merge { category: cat.id, branch: ann.branch.clone(), into: None }).await else {
        panic!("waits")
    };
    let resolve = |path: &str, pick| Request::ResolveFile { category: cat.id, merge: id.clone(), path: path.into(), pick, why: String::new() };
    let parts = async |path: &str| match call(c, Request::ConflictParts { category: cat.id, merge: id.clone(), path: path.into() }).await {
        Response::ConflictParts(p) => p,
        other => panic!("{other:?}"),
    };
    let decided = |r: Response, path: &str| match r {
        Response::PendingMerge(m) => m.file(path).unwrap().is_decided(),
        other => panic!("{other:?}"),
    };
    // Half a file: kept, and still open. The rest: decided.
    let half = vec![Some(PartPick::Theirs), None];
    assert!(!decided(call(c, resolve("two.txt", ConflictChoice::Draft { picks: half.clone() })).await, "two.txt"));
    assert_eq!(parts("two.txt").await.picks, half);
    let e = call_err(c, resolve("two.txt", ConflictChoice::Draft { picks: vec![None] })).await;
    assert!(e.code == ErrorCode::BadRequest && e.message.contains("2 conflict(s)"), "{e:?}");
    assert!(!decided(call(c, resolve("two.txt", ConflictChoice::ToAgent)).await, "two.txt"));
    assert!(parts("two.txt").await.to_agent);
    let whole = ConflictChoice::Draft { picks: vec![Some(PartPick::Theirs), Some(PartPick::Both)] };
    assert!(decided(call(c, resolve("two.txt", whole)).await, "two.txt"));

    // A version longer than one answer, piece by piece.
    let piece = async |offset| match call(c, Request::VersionText { category: cat.id, merge: id.clone(), path: "long.txt".into(), candidate: CandidateRef::Side { side: CandidateSide::Theirs }, offset }).await {
        Response::VersionContents(v) => v,
        other => panic!("{other:?}"),
    };
    let first = Request::ShowVersion { category: cat.id, merge: id.clone(), path: "long.txt".into(), candidate: CandidateRef::Side { side: CandidateSide::Theirs } };
    let Response::VersionContents(first) = call(c, first).await else { panic!("show") };
    let start = first.text.clone().unwrap();
    assert!(first.truncated && start.len() <= MAX_VERSION_TEXT);
    let rest = piece(start.len() as u64).await;
    assert!(!rest.truncated && start + rest.text.as_deref().unwrap() == long("Ann"));
    let e = call_err(c, Request::VersionText { category: cat.id, merge: id.clone(), path: "long.txt".into(), candidate: CandidateRef::Side { side: CandidateSide::Theirs }, offset: 7 }).await;
    assert!(e.message.contains("inside a character"), "{e:?}");

    // Contents from a file on disk, which need not be text.
    let e = call_err(c, resolve("long.txt", ConflictChoice::File { path: project.join("nowhere") })).await;
    assert!(e.code == ErrorCode::BadRequest && e.message.contains("no such file"), "{e:?}");
    std::fs::write(project.join("mine.bin"), b"\0\xffmine").unwrap();
    assert!(decided(call(c, resolve("long.txt", ConflictChoice::File { path: project.join("mine.bin") })).await, "long.txt"));

    // The result, before anything has moved.
    let Response::Diff(d) = call(c, Request::MergeResult { category: cat.id, merge: id.clone() }).await else { panic!("result") };
    assert_eq!(d.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), ["long.txt", "two.txt"]);
    let two = d[1].diff.as_deref().unwrap();
    assert!(two.contains("-Bob two\n+Ann two\n") && two.contains(" Bob eight\n+Ann eight\n"), "{two}");
    let Response::Log(l) = call(c, Request::Log { category: cat.id, branch: Some("main".into()), limit: 1 }).await else { panic!("log") };
    assert_eq!(l[0].id, head);
    let Response::Merged { merge: None, .. } = call(c, Request::FinishMerge { category: cat.id, merge: id.clone() }).await else { panic!("lands") };
    // Only what is not committed is left of Ann's work. That is nothing to merge, and it is said to who asks for her branch.
    let v = look(Some(ann.branch.clone())).await;
    assert!(v[0].files.is_empty() && v[0].note.as_ref().is_some_and(|n| n.contains("`later.txt`")), "{v:?}");
    assert!(look(None).await.is_empty());
}

fn project(home: &std::path::Path, name: &str) -> std::path::PathBuf {
    let p = home.join(name);
    std::fs::create_dir_all(&p).unwrap();
    std::fs::write(p.join("notes.txt"), "base\n").unwrap();
    p
}

/// A person merges an agent's branch into main and decides; no agent is woken for it.
async fn decide_show_finish_and_abort(c: &Client, project: &std::path::Path) {
    let c = c.clone();
    let mut ev = c.events();
    let project = project.to_path_buf();
    let Response::Category(cat) = call(&c, Request::CreateCategory { name: "decide".into(), root: project.clone() }).await else {
        panic!("category")
    };
    let mut agents = Vec::new();
    for (name, text) in [("Ann", "ann\n"), ("Bob", "bob\n")] {
        let spec = AgentSpec {
            name: name.into(),
            provider: "custom:mock".parse().unwrap(),
            model: String::new(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: Default::default(),
        };
        let Response::Agent(agent) =
            call(&c, Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None })
                .await
        else {
            panic!("agent")
        };
        let o = tool(&c, agent.id, "write_file", json!({"path": "notes.txt", "content": text})).await;
        assert!(!o.is_error, "{o:?}");
        let o = tool(&c, agent.id, "commit", json!({"message": format!("{name}'s note")})).await;
        assert!(!o.is_error, "{o:?}");
        agents.push(agent);
    }
    let (ann, bob) = (agents[0].clone(), agents[1].clone());

    let Response::Merged { merge: None, .. } = call(&c, Request::Merge { category: cat.id, branch: ann.branch.clone(), into: None }).await
    else {
        panic!("Ann's merge lands")
    };

    // ── Bob's merge waits: the answer names it, the UI hears of it, and the person has it.
    let Response::Merged { merge: Some(id), conflicts, .. } =
        call(&c, Request::Merge { category: cat.id, branch: bob.branch.clone(), into: None }).await
    else {
        panic!("Bob's merge waits")
    };
    assert_eq!(conflicts, ["notes.txt"]);
    let Event::MergePending { merge: announced, .. } =
        wait_for(&mut ev, "MergePending", |e| matches!(e, Event::MergePending { .. })).await
    else {
        unreachable!()
    };
    assert_eq!(announced.id, id);
    assert_eq!(announced.from.as_deref(), Some(bob.branch.as_str()));
    // ── The person's view: versions as changes, no contents.
    let Response::PendingMerges(list) = call(&c, Request::PendingMerges { category: cat.id }).await else { panic!("list") };
    assert_eq!(list.len(), 1);
    let Response::PendingMerge(m) = call(&c, Request::Conflicts { category: cat.id, merge: id.clone() }).await else { panic!("one") };
    let f = m.file("notes.txt").expect("the waiting file");
    let ours = f.candidate(CandidateSide::Ours).and_then(|c| c.change.clone()).expect("target change");
    let theirs = f.candidate(CandidateSide::Theirs).and_then(|c| c.change.clone()).expect("incoming change");
    assert_eq!(ours.message, "Ann's note");
    assert_eq!(theirs.message, "Bob's note");
    assert_eq!(theirs.author, Author::Agent(bob.id));
    let wire = serde_json::to_string(&m).unwrap();
    assert!(!wire.contains("ann\\n") && !wire.contains("bob\\n"), "no contents by default: {wire}");

    // ── Agents: nobody was woken, and what waits on main is not theirs.
    for a in [&ann, &bob] {
        let Response::Messages(m) = call(&c, Request::History { room: a.room, before: None, limit: 50 }).await else { panic!("history") };
        assert!(m.iter().all(|m| m.author != Author::System || !m.text().contains(&id)), "{m:#?}");
        let o = tool(&c, a.id, "merge_conflicts", json!({})).await;
        assert!(o.output.contains("No merge into your branch"), "{o:?}");
    }

    // ── Conflict by conflict: both notes.
    let Response::ConflictParts(p) = call(&c, Request::ConflictParts { category: cat.id, merge: id.clone(), path: "notes.txt".into() }).await else {
        panic!("parts")
    };
    assert_eq!(p.conflicts(), 1);
    assert!(matches!(&p.parts[0], ConflictPart::Conflict { ours, theirs, ancestor: Some(a), .. } if ours == "ann\n" && theirs == "bob\n" && a == "base\n"), "{p:?}");
    let by_parts = |picks: Vec<PartPick>| Request::ResolveFile {
        category: cat.id,
        merge: id.clone(),
        path: "notes.txt".into(),
        pick: ConflictChoice::Parts { picks },
        why: "both notes are needed".into(),
    };
    let e = call_err(&c, by_parts(vec![PartPick::Both, PartPick::Ours])).await;
    assert!(e.code == ErrorCode::BadRequest && e.message.contains("1 conflict"), "{e:?}");
    call(&c, by_parts(vec![PartPick::Both])).await;
    let Event::MergeResolved { merge: m, path, .. } = wait_for(&mut ev, "MergeResolved", |e| matches!(e, Event::MergeResolved { .. })).await
    else {
        unreachable!()
    };
    assert_eq!(path, "notes.txt");
    let dec = m.files[0].decision.clone().expect("decided");
    assert_eq!((dec.pick, dec.by, dec.why.as_str()), (ConflictPick::Combined, Author::Human, "both notes are needed"));

    // ── Show code: the decided version, and a candidate by change id.
    let Response::VersionContents(v) =
        call(&c, Request::ShowVersion { category: cat.id, merge: id.clone(), path: "notes.txt".into(), candidate: CandidateRef::Decided }).await
    else {
        panic!("show")
    };
    assert_eq!(v.text.as_deref(), Some("ann\nbob\n"));
    let prefix = ours.id.to_hex()[..8].to_string();
    let Response::VersionContents(v) = call(
        &c,
        Request::ShowVersion { category: cat.id, merge: id.clone(), path: "notes.txt".into(), candidate: CandidateRef::Change { change: prefix.clone() } },
    )
    .await
    else {
        panic!("show")
    };
    assert_eq!((v.side, v.text.as_deref()), (Some(CandidateSide::Ours), Some("ann\n")));
    let e = call_err(
        &c,
        Request::ShowVersion { category: cat.id, merge: id.clone(), path: "nope.txt".into(), candidate: CandidateRef::Decided },
    )
    .await;
    assert_eq!(e.code, ErrorCode::NotFound);
    plumbing_free(&e.message);

    // ── The person changes the pick ("choose another"), then finishes.
    let Response::PendingMerge(m) = call(
        &c,
        Request::ResolveFile {
            category: cat.id,
            merge: id.clone(),
            path: "notes.txt".into(),
            pick: ConflictChoice::Change { change: theirs.id.to_hex()[..10].to_string() },
            why: "Bob's note supersedes".into(),
        },
    )
    .await
    else {
        panic!("resolve")
    };
    let dec = m.files[0].decision.clone().unwrap();
    assert_eq!((dec.pick, dec.by), (ConflictPick::Side { side: CandidateSide::Theirs }, Author::Human));
    let Response::Merged { head, merge: None, conflicts } = call(&c, Request::FinishMerge { category: cat.id, merge: id.clone() }).await
    else {
        panic!("finish")
    };
    assert!(conflicts.is_empty());
    let Event::MergeFinished { landed, merge, .. } =
        wait_for(&mut ev, "MergeFinished", |e| matches!(e, Event::MergeFinished { .. })).await
    else {
        unreachable!()
    };
    assert_eq!((merge.as_str(), landed.map(|l| l.id)), (id.as_str(), Some(head)));
    assert!(read(&c, cat.id, "main", "notes.txt").await.contains("+bob"));
    let Response::PendingMerges(list) = call(&c, Request::PendingMerges { category: cat.id }).await else { panic!("list") };
    assert!(list.is_empty());
    let e = call_err(&c, Request::Conflicts { category: cat.id, merge: id.clone() }).await;
    assert_eq!(e.code, ErrorCode::NotFound);
    plumbing_free(&e.message);

    // ── Abort: Ann edits again against main's newer note; the merge waits, then is abandoned.
    let o = tool(&c, ann.id, "write_file", json!({"path": "notes.txt", "content": "ann, again\n"})).await;
    assert!(!o.is_error, "{o:?}");
    let o = tool(&c, ann.id, "commit", json!({"message": "Ann's second note"})).await;
    assert!(!o.is_error, "{o:?}");
    let Response::Merged { merge: Some(id2), head: before, .. } =
        call(&c, Request::Merge { category: cat.id, branch: ann.branch.clone(), into: None }).await
    else {
        panic!("Ann's second merge waits")
    };
    assert_eq!(before, head, "main did not move");
    let e = call_err(&c, Request::FinishMerge { category: cat.id, merge: id2.clone() }).await;
    assert_eq!(e.code, ErrorCode::Conflict);
    assert!(e.message.contains("notes.txt"), "{e:?}");
    // A decision can be taken back.
    let r = Request::ResolveFile { category: cat.id, merge: id2.clone(), path: "notes.txt".into(), pick: ConflictChoice::Side { side: CandidateSide::Ours }, why: String::new() };
    let Response::PendingMerge(m) = call(&c, r).await else { panic!() };
    assert!(m.is_ready());
    let r = Request::ResolveFile { category: cat.id, merge: id2.clone(), path: "notes.txt".into(), pick: ConflictChoice::Undecided, why: String::new() };
    let Response::PendingMerge(m) = call(&c, r).await else { panic!() };
    assert!(!m.is_ready());
    // Ann's branch moves on and is merged again: the newer merge replaces the
    // waiting one, which the UI hears is gone.
    let o = tool(&c, ann.id, "write_file", json!({"path": "notes.txt", "content": "ann, third\n"})).await;
    assert!(!o.is_error, "{o:?}");
    let o = tool(&c, ann.id, "commit", json!({"message": "Ann's third note"})).await;
    assert!(!o.is_error, "{o:?}");
    let Response::Merged { merge: Some(id3), .. } = call(&c, Request::Merge { category: cat.id, branch: ann.branch.clone(), into: None }).await
    else {
        panic!("Ann's third merge waits")
    };
    assert_ne!(id3, id2);
    wait_for(&mut ev, "MergeFinished (replaced)", |e| matches!(e, Event::MergeFinished { merge, landed: None, .. } if *merge == id2)).await;
    let Response::PendingMerges(list) = call(&c, Request::PendingMerges { category: cat.id }).await else { panic!("list") };
    assert_eq!(list.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), [id3.as_str()]);
    let Response::Ok = call(&c, Request::AbortMerge { category: cat.id, merge: id3.clone() }).await else { panic!("abort") };
    wait_for(&mut ev, "MergeFinished (abandoned)", |e| matches!(e, Event::MergeFinished { merge, landed: None, .. } if *merge == id3)).await;
    let Response::Log(l) = call(&c, Request::Log { category: cat.id, branch: Some("main".into()), limit: 1 }).await else { panic!() };
    assert_eq!(l[0].id, head, "abandoning leaves main alone");

}


/// An agent's commit races its branch; the agent asks, decides and finishes the merge itself.
async fn an_agent_decides_and_finishes_a_merge_into_its_own_branch(c: &Client, project: &std::path::Path) {
    let c = c.clone();
    let mut ev = c.events();
    let project = project.to_path_buf();
    let Response::Category(cat) = call(&c, Request::CreateCategory { name: "race".into(), root: project.clone() }).await else {
        panic!("category")
    };
    let mut agents = Vec::new();
    for name in ["Ann", "Bob"] {
        let spec = AgentSpec {
            name: name.into(),
            provider: "custom:mock".parse().unwrap(),
            model: String::new(),
            system_prompt: None,
            permission_mode: PermissionMode::WorkspaceWrite,
            reasoning_effort: None,
            tuning: Default::default(),
        };
        let Response::Agent(a) =
            call(&c, Request::SpawnAgent { category: cat.id, spec, placement: AgentPlacement::NewChannel, initial_prompt: None }).await
        else {
            panic!("agent")
        };
        agents.push(a);
    }
    let (ann, bob) = (agents[0].clone(), agents[1].clone());
    // Bob's note reaches main; then main is merged into Ann's branch behind her back.
    tool(&c, bob.id, "write_file", json!({"path": "notes.txt", "content": "bob\n"})).await;
    tool(&c, bob.id, "commit", json!({"message": "Bob's note"})).await;
    call(&c, Request::Merge { category: cat.id, branch: bob.branch.clone(), into: None }).await;
    // Ann, still on the old base, writes her own note; she is offline while main lands on her branch, so her working
    // copy does not follow it and nobody tells her: her commit races her branch.
    let o = tool(&c, ann.id, "write_file", json!({"path": "notes.txt", "content": "ann\n"})).await;
    assert!(!o.is_error, "{o:?}");
    behind_her_back(&c, &ann, Request::Merge { category: cat.id, branch: "main".into(), into: Some(ann.branch.clone()) }).await;
    let o = tool(&c, ann.id, "commit", json!({"message": "Ann's note"})).await;
    assert!(!o.is_error, "{o:?}");
    let Event::MergePending { merge: m, .. } = wait_for(&mut ev, "MergePending", |e| matches!(e, Event::MergePending { .. })).await else {
        unreachable!()
    };
    assert_eq!((m.into.as_str(), m.from.as_deref()), (ann.branch.as_str(), None));
    let notice = wait_for(&mut ev, "the notice to Ann", |e| {
        matches!(e, Event::MessageCreated(msg) if msg.room == ann.room && msg.author == Author::System)
    })
    .await;
    let Event::MessageCreated(notice) = notice else { unreachable!() };
    assert!(notice.text().contains("finish_merge"), "{}", notice.text());
    turn_done(&mut ev, ann.room).await;

    // Her next commit is refused until the merge is decided, with a hint.
    let o = tool(&c, ann.id, "commit", json!({"message": "more"})).await;
    assert!(o.is_error && o.output.contains("merge_conflicts"), "{o:?}");

    let o = tool(&c, ann.id, "finish_merge", json!({"merge": m.id})).await;
    assert!(o.is_error && o.output.contains("notes.txt"), "undecided: {o:?}");
    let change = m.files[0].candidate(CandidateSide::Theirs).and_then(|c| c.change.clone()).expect("Ann's change");
    assert_eq!(change.message, "Ann's note");
    let o = tool(
        &c,
        ann.id,
        "resolve_conflict",
        json!({"merge": m.id, "path": "notes.txt", "pick": change.id.to_hex()[..12], "why": "newer than Bob's"}),
    )
    .await;
    assert!(!o.is_error && o.output.contains("finish_merge"), "{o:?}");
    let o = tool(&c, ann.id, "finish_merge", json!({"merge": m.id})).await;
    assert!(!o.is_error && o.output.contains("Run your check"), "{o:?}");
    assert!(read(&c, cat.id, &ann.branch, "notes.txt").await.contains("+ann"));
    let o = tool(&c, ann.id, "merge_conflicts", json!({})).await;
    assert!(o.output.contains("No merge"), "{o:?}");

    // ── Another race, and this time a person abandons the merge: Ann is told
    // her change is back in her working copy, and the branch keeps its file.
    tool(&c, bob.id, "write_file", json!({"path": "other.txt", "content": "bob's other\n"})).await;
    tool(&c, bob.id, "commit", json!({"message": "Bob's other note"})).await;
    call(&c, Request::Merge { category: cat.id, branch: bob.branch.clone(), into: None }).await;
    let o = tool(&c, ann.id, "write_file", json!({"path": "other.txt", "content": "ann's other\n"})).await;
    assert!(!o.is_error, "{o:?}");
    let Response::Merged { merge: None, head: branch_head, .. } =
        behind_her_back(&c, &ann, Request::Merge { category: cat.id, branch: "main".into(), into: Some(ann.branch.clone()) }).await
    else {
        panic!("main lands on Ann's branch")
    };
    let o = tool(&c, ann.id, "commit", json!({"message": "Ann's other note"})).await;
    assert!(!o.is_error, "{o:?}");
    let Event::MergePending { merge: m, .. } =
        wait_for(&mut ev, "MergePending (race 2)", |e| matches!(e, Event::MergePending { merge, .. } if merge.from.is_none())).await
    else {
        unreachable!()
    };
    turn_done(&mut ev, ann.room).await;
    let Response::Ok = call(&c, Request::AbortMerge { category: cat.id, merge: m.id.clone() }).await else { panic!("abort") };
    let notice = wait_for(&mut ev, "the notice that the merge was abandoned", |e| {
        matches!(e, Event::MessageCreated(msg) if msg.room == ann.room && msg.author == Author::System && msg.text().contains("abandoned"))
    })
    .await;
    let Event::MessageCreated(notice) = notice else { unreachable!() };
    let text = notice.text();
    assert!(text.contains("uncommitted") && text.contains("other.txt") && text.contains("Ann's other note"), "{text}");
    plumbing_free(&text);
    turn_done(&mut ev, ann.room).await;
    let o = tool(&c, ann.id, "read_file", json!({"path": "other.txt"})).await;
    assert!(!o.is_error && o.output.contains("ann's other"), "the change is kept: {o:?}");
    let Response::Log(l) = call(&c, Request::Log { category: cat.id, branch: Some(ann.branch.clone()), limit: 1 }).await else { panic!() };
    assert_eq!(l[0].id, branch_head, "the branch's file is not overwritten");
}
