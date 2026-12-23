//! `run_code`: the command it builds, what it refuses, and what the owner sees when the policy asks.

mod common;
use common::*;
use mlc_agent::*;
use mlc_protocol::*;
use serde_json::json;

fn ctx(h: &Harness) -> AgentCtx { AgentCtx::from_info(&h.info) }

#[tokio::test]
async fn the_command_is_written_out_and_the_scratchpad_ignores_itself() {
    let h = harness();
    let input = json!({"title": "t", "language": "python", "code": "print(1)\n", "args": ["a b", 3]});
    let out = invoke_tool(h.env.as_ref(), &ctx(&h), "run_code", input).await;
    assert!(!out.is_error, "{out:?}");
    let command = h.env.exec_log.lock().last().unwrap().clone();
    let script = command.strip_prefix("PYTHONDONTWRITEBYTECODE=1 python3 ").unwrap().strip_suffix(" 'a b' 3").unwrap().to_string();
    assert_eq!(h.env.file(&script).as_deref(), Some("print(1)\n"));
    assert!(h.env.file(".scratch/code/.gitignore").unwrap().contains("\n*\n"));
    assert!(out.output.ends_with(&format!("[script: {script}]")), "{out:?}");
}

#[tokio::test]
async fn what_makes_no_sense_is_refused_with_the_way_out() {
    let h = harness();
    for (input, says) in [
        (json!({"language": "bash", "code": "ls"}), "shell tool"),
        (json!({"language": "python"}), "`code`"),
        (json!({"language": "python", "code": "x", "file": "a.py"}), "not both"),
        (json!({"language": "python", "file": "../other/a.py"}), "outside your workspace"),
        (json!({"language": "python", "code": "x", "interpreter": "/bin/sh"}), "not an interpreter"),
        (json!({"language": "python", "code": "x", "interpreter": "$M/bin/python"}), "written out"),
        (json!({"language": "python", "code": "x", "args": "a"}), "list"),
    ] {
        let out = invoke_tool(h.env.as_ref(), &ctx(&h), "run_code", input.clone()).await;
        assert!(out.is_error && out.output.contains(says), "{input}: {out:?}");
    }
    assert!(h.env.exec_log.lock().is_empty());
}

#[tokio::test]
async fn when_the_policy_asks_the_owner_sees_the_program_and_a_no_saves_nothing() {
    let mut h = harness();
    h.env.decide("python3", PolicyDecision::Ask { reason: "read-only mode".into(), signature: "python3 x".into() });
    let (env, c) = (h.env.clone(), ctx(&h));
    let call = tokio::spawn(async move { invoke_tool(env.as_ref(), &c, "run_code", json!({"title": "t", "language": "python", "code": "print(7)"})).await });
    let (req, answer) = h.perms.recv().await.unwrap();
    let PermissionSubject::Tool { name, input } = &req.subject else { panic!("{req:?}") };
    assert_eq!((name.as_str(), input["code"].as_str()), ("run_code", Some("print(7)")));
    answer.send(PermissionResolution::Denied { reason: None }).unwrap();
    assert!(call.await.unwrap().is_error);
    assert!(h.env.exec_log.lock().is_empty() && h.env.file(".scratch/code/.gitignore").is_none());
}
