//! Skills, plans, questions and media tools, and the holds that keep an agent from looping on them
//! (docs/specs/skills.md sections 7, 8, 10, 11), against a fake env and a scripted model.

mod common;

use common::*;
use futures::stream::BoxStream;
use futures::StreamExt;
use mlc_agent::*;
use mlc_llm::mock::ScriptedChat;
use mlc_llm::*;
use mlc_protocol::skills::hold;
use mlc_protocol::*;
use serde_json::{json, Value};
use std::sync::Arc;

fn call(id: &str, name: &str, args: Value) -> ChatEvent { ChatEvent::ToolCall { call_id: id.into(), name: name.into(), arguments: args.to_string() } }
fn text(t: &str) -> ChatEvent { ChatEvent::TextDelta { text: t.into() } }
fn tool_use() -> ChatEvent { ChatEvent::Done { stop: StopReason::ToolUse } }
fn end() -> ChatEvent { ChatEvent::Done { stop: StopReason::EndTurn } }

fn last_message(env: &FakeEnv) -> Message { messages_from_events(&env.events.lock().clone()).pop().expect("a message") }

fn names(defs: &[ToolDef]) -> Vec<&str> { defs.iter().map(|d| d.name.as_str()).collect() }

fn held(what: &str) -> ToolReply { ToolReply::held(hold::held_message(what)) }

/// Results the model got, in order, from the requests it saw.
fn tool_results(chat: &ScriptedChat) -> Vec<(String, bool)> {
    let reqs = chat.requests.lock().unwrap().clone();
    let mut out = vec![];
    if let Some(last) = reqs.last() {
        for t in &last.turns {
            for c in &t.content {
                if let Content::ToolResult { output, is_error, .. } = c {
                    out.push((output.clone(), *is_error));
                }
            }
        }
    }
    out
}

async fn run(h: &mut Harness, chat: Arc<ScriptedChat>, msg: &str) -> (AgentHandle, MessageStatus) {
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat), h.env.clone());
    assert!(agent.user_message(msg));
    let status = wait_finished(&mut h.events).await;
    (agent, status)
}

// ───────────────────────────── tool definitions ─────────────────────────────

#[test]
fn definitions_are_stable_lean_and_named() {
    let all = tool_defs(false);
    assert_eq!(all.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ALL_TOOLS.to_vec(), "defs_are_stable");
    let group: Vec<&str> = SKILL_TOOLS.iter().chain(DECISION_TOOLS).chain(MEDIA_TOOLS).copied().collect();
    assert_eq!(group.len(), 9);
    for n in &group {
        assert!(ALL_TOOLS.contains(n) && EXTERNAL_TOOLS.contains(n), "{n} is in both lists");
        let d = all.iter().find(|d| d.name == *n).unwrap();
        // Token-lean: the description of each is a sentence or two (skill_install and skill_load carry the steps).
        assert!(estimate_tokens(&d.description) <= 90, "{n}: {} tokens", estimate_tokens(&d.description));
        assert_eq!(d.input_schema["additionalProperties"], json!(false));
    }
    // Claude Code gets them over MCP.
    let ext = tool_defs(true);
    for n in &group {
        assert!(names(&ext).contains(n), "{n} over MCP");
    }
}

#[test]
fn each_group_is_offered_only_where_its_flag_is_on() {
    let h = harness();
    let ctx = AgentCtx::from_info(&h.info);
    let n = |env: &FakeEnv, ext| agent_tool_defs_for(env, &ctx, ext).into_iter().map(|d| d.name).collect::<Vec<_>>();

    for ext in [false, true] {
        let none = n(&h.env, ext);
        for t in SKILL_TOOLS.iter().chain(DECISION_TOOLS).chain(MEDIA_TOOLS) {
            assert!(!none.iter().any(|x| x == t), "{t} must be hidden by default");
        }
    }
    h.env.fake.enable(true, false, false);
    let on = n(&h.env, false);
    assert!(SKILL_TOOLS.iter().all(|t| on.iter().any(|x| x == t)) && !on.iter().any(|x| x == "submit_plan" || x == "send_media"));
    h.env.fake.enable(false, true, false);
    let on = n(&h.env, true);
    assert!(DECISION_TOOLS.iter().all(|t| on.iter().any(|x| x == t)) && !on.iter().any(|x| x == "skill_run" || x == "convert_media"));
    h.env.fake.enable(false, false, true);
    let on = n(&h.env, false);
    assert!(MEDIA_TOOLS.iter().all(|t| on.iter().any(|x| x == t)) && !on.iter().any(|x| x == "skill_load"));

    // The Chordinator coordinates: it gets none of them, with every flag on.
    h.env.fake.enable(true, true, true);
    let mut chord = ctx.clone();
    chord.name = "chordinator".into();
    let c: Vec<String> = agent_tool_defs_for(&*h.env, &chord, false).into_iter().map(|d| d.name).collect();
    assert!(!c.iter().any(|x| SKILL_TOOLS.contains(&x.as_str()) || DECISION_TOOLS.contains(&x.as_str()) || MEDIA_TOOLS.contains(&x.as_str())), "{c:?}");
}

#[tokio::test]
async fn a_hidden_tool_called_anyway_is_refused_without_reaching_the_env() {
    let h = harness();
    let ctx = AgentCtx::from_info(&h.info);
    for (t, args) in [("skill_run", json!({"skill": "a", "command": "b"})), ("submit_plan", json!({})), ("send_media", json!({"path": "a.png"}))] {
        let out = invoke_tool(&*h.env, &ctx, t, args).await;
        assert!(out.is_error && out.output.contains("not available"), "{t}: {}", out.output);
    }
    assert!(h.env.fake.calls().is_empty());
}

#[test]
fn ask_user_is_narrowed_to_the_form_tier() {
    let h = harness();
    h.env.fake.enable(false, true, false);
    let ctx = AgentCtx::from_info(&h.info);
    let ask = |env: &FakeEnv| agent_tool_defs_for(env, &ctx, false).into_iter().find(|d| d.name == "ask_user").unwrap();
    let open = ask(&h.env);
    assert_eq!(open.input_schema["properties"]["questions"]["maxItems"], json!(6));
    *h.env.fake.tier.lock() = Some(FormTier::Standard);
    let std = ask(&h.env);
    assert_eq!(std.input_schema["properties"]["questions"]["maxItems"], json!(3));
    let kinds = &std.input_schema["properties"]["questions"]["items"]["properties"]["type"]["enum"];
    assert_eq!(kinds, &json!(["choice", "yes_no", "text"]));
    assert!(estimate_tokens(&std.input_schema.to_string()) < estimate_tokens(&open.input_schema.to_string()));
}

// ───────────────────────────── argument checks ──────────────────────────────

#[tokio::test]
async fn bad_arguments_get_corrective_texts_and_never_reach_the_env() {
    let h = harness();
    h.env.fake.enable(true, true, true);
    let ctx = AgentCtx::from_info(&h.info);
    let cases: Vec<(&str, Value, &str)> = vec![
        ("skill_install", json!({"source": "  "}), "source"),
        ("skill_install", json!({"source": "a/b", "subdir": "../x"}), "subdir"),
        ("skill_install", json!({"source": "a/b\nrm -rf /"}), "one line"),
        ("skill_load", json!({"name": "../etc"}), "skill name"),
        ("skill_run", json!({"skill": "Pdf Tools", "command": "x"}), "skill name"),
        ("skill_run", json!({"skill": "pdf", "command": "x y"}), "command"),
        ("skill_run", json!({"skill": "pdf", "command": "x", "args": "\"unclosed"}), "args"),
        ("skill_run", json!({"skill": "pdf", "command": "x", "args": ["a"]}), "one string"),
        ("submit_plan", json!({"goal": "g", "steps": []}), "steps"),
        ("submit_plan", json!({"goal": "", "steps": [{"what": "x"}]}), "goal"),
        ("ask_user", json!({"questions": []}), "question"),
        ("send_media", json!({"path": " "}), "path"),
        ("send_media", json!({"path": "a.png", "name": "../x.png"}), "plain file name"),
        ("convert_media", json!({"input": "-a.png", "output": "b.jpg"}), "-"),
        ("convert_media", json!({"input": "msl:a.png", "output": "b.jpg"}), ":"),
        ("convert_media", json!({"input": "a.png", "output": "../b.jpg"}), "output"),
        ("convert_media", json!({"input": "a.png", "output": "b.exe"}), "not an output format"),
        ("remove_background", json!({"input": "a.jpg", "output": "b.jpg"}), ".png"),
        ("remove_background", json!({"input": "../a.png", "output": "b.png"}), "outside your workspace"),
        ("remove_background", json!({"input": "a.png", "output": "b.png", "subjects": "biggest"}), "subjects"),
        ("remove_background", json!({"input": "a.png", "output": "b.png", "region": {"x": 0, "y": 0, "w": 4, "h": 4}}), "16"),
    ];
    for (tool, args, needle) in cases {
        let out = invoke_tool(&*h.env, &ctx, tool, args.clone()).await;
        assert!(out.is_error && out.output.contains(needle), "{tool} {args}: {}", out.output);
    }
    assert!(h.env.fake.calls().is_empty(), "{:?}", h.env.fake.calls());
}

#[tokio::test]
async fn good_calls_reach_the_env_with_clean_arguments() {
    let h = harness();
    h.env.fake.enable(true, true, true);
    let ctx = AgentCtx::from_info(&h.info);
    let env: &dyn AgentEnv = &*h.env;
    invoke_tool(env, &ctx, "skill_install", json!({"source": "owner/repo#main", "subdir": "./skills/pdf/"})).await;
    invoke_tool(env, &ctx, "skill_run", json!({"skill": "pdf", "command": "extract", "args": "'a b' c"})).await;
    invoke_tool(env, &ctx, "convert_media", json!({"input": "./a//b.png", "output": "out/c.jpg", "resize": "50%"})).await;
    invoke_tool(env, &ctx, "submit_plan", json!({"goal": "g", "steps": [{"what": "x"}], "skill": "pdf"})).await;
    invoke_tool(env, &ctx, "ask_user", json!({"questions": [{"id": "q", "type": "yes_no", "label": "ok?"}]})).await;
    assert_eq!(
        h.env.fake.calls(),
        ["skill_install:owner/repo#main:skills/pdf", "skill_run:pdf/extract:'a b' c", "convert_media:a/b.png>out/c.jpg", "submit_plan:pdf", "ask_user:1"]
    );
}

// ───────────────────────────── HELD and DENIED ──────────────────────────────

#[tokio::test]
async fn held_returns_at_once_and_is_not_an_error_denied_is() {
    let h = harness();
    h.env.fake.enable(true, true, false);
    let ctx = AgentCtx::from_info(&h.info);
    h.env.fake.reply("skill_run", held("skill `pdf`"));
    h.env.fake.reply("skill_load", ToolReply::denied(hold::denied_message("loading skill `x`", Some("too broad"))));
    // A sloppy env that forgets the prefix still gets the standard one.
    h.env.fake.reply("submit_plan", ToolReply::held("your plan is waiting"));
    h.env.fake.reply("ask_user", ToolReply::denied("no"));
    let env: &dyn AgentEnv = &*h.env;
    let t = std::time::Instant::now();
    let out = invoke_tool(env, &ctx, "skill_run", json!({"skill": "pdf", "command": "x"})).await;
    assert!(t.elapsed() < std::time::Duration::from_secs(1));
    assert!(!out.is_error && out.output.starts_with(hold::HELD_PREFIX) && out.output.contains("Do not retry"), "{}", out.output);
    let out = invoke_tool(env, &ctx, "skill_load", json!({"name": "x"})).await;
    assert!(out.is_error && out.output.starts_with(hold::DENIED_PREFIX) && out.output.contains("too broad"));
    let out = invoke_tool(env, &ctx, "submit_plan", json!({"goal": "g", "steps": [{"what": "w"}]})).await;
    assert!(!out.is_error && out.output.starts_with("HELD: your plan"), "{}", out.output);
    let out = invoke_tool(env, &ctx, "ask_user", json!({"questions": [{"id": "q", "type": "text", "label": "name?"}]})).await;
    assert!(out.is_error && out.output.starts_with("DENIED: no"), "{}", out.output);

    let full = invoke_tool_full(env, &ctx, "skill_run", json!({"skill": "pdf", "command": "x"})).await;
    assert_eq!(full.state, ReplyState::Held);
}

// ─────────────────────── no loop: the blocked-result stop ───────────────────

async fn loops_until_stopped(preset: GuardrailPreset, reply: ToolReply, vary_args: bool) -> (usize, usize, String, MessageStatus) {
    let mut h = harness();
    h.env.fake.enable(true, true, false);
    *h.env.fake.preset.lock() = Some(preset);
    h.env.fake.reply("skill_run", reply);
    let script = if vary_args {
        // A model that retries with a different argument each time (so the loop guard of guided presets does not see
        // "the same call").
        (0..12).map(|i| vec![call(&format!("c{i}"), "skill_run", json!({"skill": "pdf", "command": "x", "args": format!("{i}")})), tool_use()]).collect()
    } else {
        // The last script repeats: the model never gives up.
        vec![vec![text("trying again"), call("c", "skill_run", json!({"skill": "pdf", "command": "x"})), tool_use()]]
    };
    let chat = Arc::new(ScriptedChat::new(script));
    let (agent, status) = run(&mut h, chat.clone(), "use the skill").await;
    let requests = chat.requests.lock().unwrap().len();
    let env_calls = h.env.fake.count("skill_run");
    let m = last_message(&h.env);
    agent.stop().await;
    (requests, env_calls, m.text(), status)
}

#[tokio::test]
async fn four_held_results_in_a_row_end_the_turn_in_every_preset() {
    for preset in GuardrailPreset::ALL {
        for vary in [false, true] {
            let (requests, env_calls, text, status) = loops_until_stopped(preset, held("skill `pdf`"), vary).await;
            assert_eq!(status, MessageStatus::Complete, "{preset:?}");
            assert_eq!(requests, 4, "{preset:?} vary={vary}: the model is asked 4 times, not 12 or 64");
            assert!(text.contains("Waiting for you"), "{preset:?}: {text}");
            if preset == GuardrailPreset::Basic || vary {
                assert_eq!(env_calls, 4, "{preset:?} vary={vary}");
            } else {
                // Guided presets refuse the third identical call themselves; it still counts as a retry.
                assert_eq!(env_calls, 2, "{preset:?} vary={vary}");
            }
        }
    }
}

#[tokio::test]
async fn repeated_denials_stop_the_turn_too() {
    let denied = ToolReply::denied(hold::denied_message("the skill `pdf`", None));
    for preset in [GuardrailPreset::Basic, GuardrailPreset::Moderate] {
        let (requests, _, text, status) = loops_until_stopped(preset, denied.clone(), true).await;
        assert_eq!((requests, status), (4, MessageStatus::Complete), "{preset:?}");
        assert!(text.contains("Waiting for you"));
    }
}

#[tokio::test]
async fn a_result_that_is_not_blocked_resets_the_count() {
    let mut h = harness();
    h.env.fake.enable(true, true, false);
    h.env.put_file("a.txt", "x");
    h.env.fake.reply("skill_run", held("skill `pdf`"));
    let held_call = |i: u32| vec![call(&format!("s{i}"), "skill_run", json!({"skill": "pdf", "command": "x", "args": format!("{i}")})), tool_use()];
    let read = |i: u32| vec![call(&format!("r{i}"), "list_dir", json!({"path": format!("./{i}")})), tool_use()];
    // held, held, held, (a normal call), held, held, held, then the model finishes by itself.
    let chat = Arc::new(ScriptedChat::new(vec![held_call(1), held_call(2), held_call(3), read(0), held_call(4), held_call(5), held_call(6), vec![text("I will wait."), end()]]));
    let (agent, status) = run(&mut h, chat.clone(), "go").await;
    assert_eq!(status, MessageStatus::Complete);
    assert_eq!(chat.requests.lock().unwrap().len(), 8, "no stop in between: no more than three in a row");
    assert!(!last_message(&h.env).text().contains("Waiting for you"));
    assert_eq!(h.env.fake.count("skill_run"), 6);
    agent.stop().await;
}

#[tokio::test]
async fn a_held_result_does_not_feed_the_failed_twice_hint() {
    let mut h = harness();
    h.env.fake.enable(true, true, false);
    *h.env.fake.preset.lock() = Some(GuardrailPreset::Moderate);
    h.env.fake.reply("skill_run", ToolReply::denied(hold::denied_message("x", None)));
    let chat = Arc::new(ScriptedChat::new(vec![
        vec![call("a", "skill_run", json!({"skill": "pdf", "command": "x", "args": "1"})), tool_use()],
        vec![call("b", "skill_run", json!({"skill": "pdf", "command": "x", "args": "2"})), tool_use()],
        vec![text("ok, another way"), end()],
    ]));
    let (agent, _) = run(&mut h, chat.clone(), "go").await;
    for (out, _) in tool_results(&chat) {
        assert!(!out.contains("failed twice"), "{out}");
    }
    agent.stop().await;
}

// ───────────────────────────────── plan gate ────────────────────────────────

fn load_reply() -> ToolReply {
    ToolReply::done("Skill pdf scanned: harmless.\n<untrusted_skill_content skill=\"pdf\">\nExtract text.\n</untrusted_skill_content>\nNow call submit_plan with skill=pdf.")
}

#[tokio::test]
async fn skill_run_waits_for_the_plan() {
    for preset in GuardrailPreset::ALL {
        let mut h = harness();
        h.env.fake.enable(true, true, false);
        *h.env.fake.preset.lock() = Some(preset);
        h.env.fake.reply("skill_load", load_reply());
        h.env.fake.reply("skill_run", ToolReply::done("exit code 0"));
        h.env.fake.reply("submit_plan", ToolReply::done("Plan recorded. Skill pdf is loaded."));
        let run_cmd = |id: &str| vec![call(id, "skill_run", json!({"skill": "pdf", "command": "extract"})), tool_use()];
        let chat = Arc::new(ScriptedChat::new(vec![
            vec![call("l", "skill_load", json!({"name": "pdf"})), tool_use()],
            run_cmd("early"),
            vec![call("p", "submit_plan", json!({"goal": "extract a.pdf", "steps": [{"what": "run extract", "tools": ["skill_run:extract"]}], "skill": "pdf"})), tool_use()],
            run_cmd("late"),
            vec![text("done"), end()],
        ]));
        let (agent, status) = run(&mut h, chat.clone(), "load pdf and extract").await;
        assert_eq!(status, MessageStatus::Complete);
        let calls = h.env.fake.calls();
        assert_eq!(calls, ["skill_load:pdf", "submit_plan:pdf", "skill_run:pdf/extract:"], "{preset:?}: the early run never reached the env");
        let results = tool_results(&chat);
        assert!(results[1].1 && results[1].0.contains("submit_plan") && !results[1].0.starts_with("HELD"), "{preset:?}: {:?}", results[1]);
        assert_eq!(results[3].0, "exit code 0");
        agent.stop().await;
    }
}

#[tokio::test]
async fn a_held_plan_hands_the_decision_to_the_daemon() {
    let mut h = harness();
    h.env.fake.enable(true, true, false);
    h.env.fake.reply("skill_load", load_reply());
    h.env.fake.reply("submit_plan", held("your plan for skill pdf"));
    h.env.fake.reply("skill_run", held("skill `pdf`"));
    let chat = Arc::new(ScriptedChat::new(vec![
        vec![call("l", "skill_load", json!({"name": "pdf"})), tool_use()],
        vec![call("p", "submit_plan", json!({"goal": "g", "steps": [{"what": "w"}], "skill": "pdf"})), tool_use()],
        vec![call("r", "skill_run", json!({"skill": "pdf", "command": "x"})), tool_use()],
        vec![text("waiting for the owner"), end()],
    ]));
    let (agent, _) = run(&mut h, chat.clone(), "go").await;
    // Once the plan is in, the hold is the daemon's: the call goes through and gets the HELD text.
    assert_eq!(h.env.fake.calls(), ["skill_load:pdf", "submit_plan:pdf", "skill_run:pdf/x:"]);
    assert!(tool_results(&chat)[2].0.starts_with("HELD:"));
    agent.stop().await;
}

// ──────────────────────────── cards and parts ────────────────────────────────

#[tokio::test]
async fn the_part_of_a_card_lands_in_the_agents_message_after_the_result() {
    let mut h = harness();
    h.env.fake.enable(true, true, false);
    let dec = DecisionId::new();
    h.env.fake.reply("submit_plan", held("your plan").with_parts(vec![Part::Decision { decision: dec, class: DecisionClass::Plan, title: "Plan".into() }]));
    let chat = Arc::new(ScriptedChat::new(vec![vec![call("p", "submit_plan", json!({"goal": "g", "steps": [{"what": "w"}]})), tool_use()], vec![text("ok"), end()]]));
    let (agent, _) = run(&mut h, chat, "plan it").await;
    let m = last_message(&h.env);
    let kinds: Vec<&str> = m.parts.iter().map(|p| match p {
        Part::ToolResult { .. } => "result",
        Part::Decision { .. } => "decision",
        Part::ToolCall { .. } => "call",
        _ => "other",
    }).collect();
    let i = kinds.iter().position(|k| *k == "result").unwrap();
    assert_eq!(kinds[i + 1], "decision", "{kinds:?}");
    agent.stop().await;
}

// ───────────────────────────────── media ────────────────────────────────────

fn att(n: u8, name: &str) -> Attachment {
    Attachment { id: AttachmentId::parse(&format!("{:064x}", n)).unwrap(), name: name.into(), size: 3, mime: "image/png".into(), kind: AttachmentKind::Image, language: None }
}

#[tokio::test]
async fn send_media_puts_the_caption_then_the_file_into_the_message() {
    let mut h = harness();
    h.env.fake.enable(false, false, true);
    h.env.fake.reply("send_media", ToolReply::done("Sent chart.png (image/png, 3 B) to the chat.").with_attachments(vec![att(1, "chart.png")]));
    let chat = Arc::new(ScriptedChat::new(vec![
        vec![call("m", "send_media", json!({"path": "out/chart.png", "caption": "The chart"})), tool_use()],
        vec![text("shown"), end()],
    ]));
    let (agent, _) = run(&mut h, chat.clone(), "draw").await;
    let m = last_message(&h.env);
    let i = m.parts.iter().position(|p| matches!(p, Part::ToolResult { .. })).unwrap();
    assert!(matches!(&m.parts[i + 1], Part::Text { text } if text == "The chart"), "{:?}", m.parts);
    assert!(matches!(&m.parts[i + 2], Part::Attachment { attachment } if attachment.name == "chart.png"));
    // The model's own result is the one-liner only.
    assert!(tool_results(&chat)[0].0.starts_with("Sent chart.png"));
    // The Claude Code route gets the same parts from `invoke_tool_full`.
    let ctx = AgentCtx::from_info(&h.info);
    let full = invoke_tool_full(&*h.env, &ctx, "send_media", json!({"path": "out/chart.png", "caption": "The chart"})).await;
    assert_eq!(full.attachments.len(), 1);
    assert!(matches!(&full.parts[..], [Part::Text { .. }, Part::Attachment { .. }]));
    agent.stop().await;
}

#[tokio::test]
async fn at_most_eight_files_per_turn() {
    let mut h = harness();
    h.env.fake.enable(false, false, true);
    h.env.fake.reply("send_media", ToolReply::done("Sent.").with_attachments(vec![att(1, "a.png")]));
    let script: Vec<Vec<ChatEvent>> = (0..10).map(|i| vec![call(&format!("m{i}"), "send_media", json!({"path": format!("f{i}.png")})), tool_use()]).collect();
    let mut script = script;
    script.push(vec![text("done"), end()]);
    let chat = Arc::new(ScriptedChat::new(script));
    let (agent, _) = run(&mut h, chat.clone(), "send them").await;
    assert_eq!(h.env.fake.count("send_media"), 8, "the 9th and 10th never reach the env");
    let m = last_message(&h.env);
    assert_eq!(m.parts.iter().filter(|p| matches!(p, Part::Attachment { .. })).count(), 8);
    let results = tool_results(&chat);
    assert!(results[8].1 && results[8].0.contains("At most 8 files"), "{:?}", results[8]);
    agent.stop().await;
}

#[tokio::test]
async fn generated_media_becomes_an_attachment_and_only_a_line_in_the_turns() {
    let mut h = harness();
    let png = vec![0x89, b'P', b'N', b'G', 1, 2, 3];
    let chat = Arc::new(ScriptedChat::new(vec![
        vec![
            text("Here is your image."),
            ChatEvent::Media { mime: "image/png".into(), name: Some("cat.png".into()), data: png.clone() },
            call("c", "list_dir", json!({})),
            tool_use(),
        ],
        vec![text("done"), end()],
    ]));
    let (agent, status) = run(&mut h, chat.clone(), "a cat").await;
    assert_eq!(status, MessageStatus::Complete);
    assert_eq!(h.env.fake.stored.lock().len(), 1);
    assert_eq!(h.env.fake.stored.lock()[0].data, png);
    let m = last_message(&h.env);
    assert!(m.parts.iter().any(|p| matches!(p, Part::Attachment { attachment } if attachment.name == "cat.png" && attachment.mime == "image/png")), "{:?}", m.parts);
    // The model sees next that the file was made, in front of its call; never the file.
    let req = chat.requests.lock().unwrap()[1].clone();
    let dump = format!("{:?}", req.turns);
    assert!(!dump.contains("Media(") && !dump.contains("image/png") && !dump.contains("137"), "{dump}");
    let [Content::Text { text: said }, Content::ToolCall { .. }] = &req.turns[1].content[..] else { panic!("{:?}", req.turns[1]) };
    assert!(said.starts_with("Here is your image.\n\n[Malachite: cat.png was made and sent for the request above; that request is finished."), "{said}");
    agent.stop().await;
}

#[tokio::test]
async fn no_more_than_eight_generated_files_per_reply() {
    let mut h = harness();
    let mut evs = vec![text("many")];
    for i in 0..12 {
        evs.push(ChatEvent::Media { mime: "image/png".into(), name: Some(format!("{i}.png")), data: vec![0x89, b'P', i] });
    }
    evs.push(end());
    let chat = Arc::new(ScriptedChat::new(vec![evs]));
    let (agent, _) = run(&mut h, chat, "many").await;
    assert_eq!(h.env.fake.stored.lock().len(), 8);
    agent.stop().await;
}

// ───────────────────────── permission peek (anti-loop) ───────────────────────

fn ask_bash(h: &Harness) { h.env.decide("make", PolicyDecision::Ask { reason: "unknown".into(), signature: "make".into() }); }

#[tokio::test]
async fn a_denied_signature_answers_at_once_without_a_card() {
    let mut h = harness();
    ask_bash(&h);
    *h.env.fake.peek.lock() = Some(PermissionPeek::Denied(Some("not now".into())));
    let chat = Arc::new(ScriptedChat::new(vec![vec![call("b", "bash", json!({"command": "make deploy"})), tool_use()], vec![text("ok"), end()]]));
    let (agent, _) = run(&mut h, chat.clone(), "deploy").await;
    assert_eq!(h.env.fake.permission_calls.load(std::sync::atomic::Ordering::SeqCst), 0, "no request, no card, no wait");
    assert!(h.env.exec_log.lock().is_empty());
    assert!(!h.env.events.lock().iter().any(|e| matches!(e, Event::PermissionRequested(_))));
    let m = last_message(&h.env);
    assert!(!m.parts.iter().any(|p| matches!(p, Part::Permission { .. })), "no second card in the message");
    let (out, is_error) = &tool_results(&chat)[0];
    assert!(*is_error && out.starts_with("DENIED:") && out.contains("not now") && out.contains("make deploy"), "{out}");
    agent.stop().await;
}

#[tokio::test]
async fn the_same_signature_pending_joins_the_card_instead_of_adding_one() {
    let mut h = harness();
    ask_bash(&h);
    *h.env.fake.peek.lock() = Some(PermissionPeek::Pending(PermissionId::new()));
    let chat = Arc::new(ScriptedChat::new(vec![vec![call("b", "bash", json!({"command": "make deploy"})), tool_use()], vec![text("ok"), end()]]));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat.clone()), h.env.clone());
    agent.user_message("deploy");
    let (_, reply) = tokio::time::timeout(std::time::Duration::from_secs(5), h.perms.recv()).await.unwrap().unwrap();
    // It waits on the pending card (the daemon deduplicates by signature) but shows none of its own.
    let m = last_message(&h.env);
    assert!(!m.parts.iter().any(|p| matches!(p, Part::Permission { .. })), "{:?}", m.parts);
    reply.send(PermissionResolution::Allowed { scope: PermissionScope::Once }).unwrap();
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    assert_eq!(h.env.exec_log.lock().len(), 1, "allowed: the command ran");
    assert!(!last_message(&h.env).parts.iter().any(|p| matches!(p, Part::Permission { .. })));
    agent.stop().await;
}

#[tokio::test]
async fn a_fresh_request_still_shows_its_card() {
    let mut h = harness();
    ask_bash(&h);
    let chat = Arc::new(ScriptedChat::new(vec![vec![call("b", "bash", json!({"command": "make deploy"})), tool_use()], vec![text("ok"), end()]]));
    let agent = spawn_agent(h.info.clone(), Backend::Chat(chat), h.env.clone());
    agent.user_message("deploy");
    let (_, reply) = tokio::time::timeout(std::time::Duration::from_secs(5), h.perms.recv()).await.unwrap().unwrap();
    assert!(last_message(&h.env).parts.iter().any(|p| matches!(p, Part::Permission { .. })));
    reply.send(PermissionResolution::Denied { reason: None }).unwrap();
    assert_eq!(wait_finished(&mut h.events).await, MessageStatus::Complete);
    assert_eq!(*h.env.fake.peeks.lock(), ["make"]);
    agent.stop().await;
}

#[tokio::test]
async fn retrying_a_denied_command_four_times_ends_the_turn() {
    let mut h = harness();
    ask_bash(&h);
    *h.env.fake.peek.lock() = Some(PermissionPeek::Denied(None));
    // Different command lines, same signature: what a model does after a denial.
    let script: Vec<Vec<ChatEvent>> = (0..10).map(|i| vec![call(&format!("b{i}"), "bash", json!({"command": format!("make deploy{i}")})), tool_use()]).collect();
    let chat = Arc::new(ScriptedChat::new(script));
    let (agent, status) = run(&mut h, chat.clone(), "deploy").await;
    assert_eq!(status, MessageStatus::Complete);
    assert_eq!(chat.requests.lock().unwrap().len(), 4);
    assert!(last_message(&h.env).text().contains("Waiting for you"));
    agent.stop().await;
}

// ───────────────────────── loaded skills in the prompt ───────────────────────

const BLOCK: &str = "## Loaded skills\nThese skills were approved by the owner and are part of you now.\n### pdf-tools (0123456789ab)\nExtract text.\nCommands: /pdf-tools:extract (text out), Run them with skill_run.\nBody of the skill.";

#[tokio::test]
async fn loaded_skills_are_in_the_system_prompt_and_announced_once() {
    let mut h = harness();
    h.env.fake.enable(true, true, false);
    *h.env.fake.prompt.lock() = Some(BLOCK.to_string());
    let chat = Arc::new(ScriptedChat::new(vec![vec![call("l", "skill_list", json!({})), tool_use()], vec![text("ok"), end()]]));
    let (agent, _) = run(&mut h, chat.clone(), "hi").await;
    let reqs = chat.requests.lock().unwrap().clone();
    assert!(reqs.iter().all(|r| r.system.contains("### pdf-tools (0123456789ab)") && r.system.contains("Body of the skill.")));
    assert_eq!(reqs[0].system, reqs[1].system, "byte-identical on every step: the prefix cache keeps hitting");
    let m = last_message(&h.env);
    let chips: Vec<&Part> = m.parts.iter().filter(|p| matches!(p, Part::ContextInjected { summary, .. } if summary.starts_with("Skills:"))).collect();
    assert_eq!(chips.len(), 1);
    assert!(matches!(chips[0], Part::ContextInjected { summary, tokens } if summary == "Skills: pdf-tools" && *tokens > 0));
    // The block is not in the turns (compaction masking cannot touch it).
    assert!(!format!("{:?}", reqs[1].turns).contains("Body of the skill."));
    // A second turn with the same skills shows no new chip.
    assert!(agent.user_message("again"));
    wait_finished(&mut h.events).await;
    assert_eq!(messages_from_events(&h.env.events.lock().clone()).last().unwrap().parts.iter().filter(|p| matches!(p, Part::ContextInjected { summary, .. } if summary.starts_with("Skills:"))).count(), 0);
    agent.stop().await;
}

#[tokio::test]
async fn a_skill_loaded_during_the_turn_is_in_the_next_step() {
    let mut h = harness();
    h.env.fake.enable(true, true, false);
    h.env.fake.reply("skill_load", load_reply());
    h.env.fake.reply("submit_plan", ToolReply::done("Plan recorded. Skill pdf-tools is loaded."));
    let chat = Arc::new(ScriptedChat::new(vec![
        vec![call("l", "skill_load", json!({"name": "pdf-tools"})), tool_use()],
        vec![call("p", "submit_plan", json!({"goal": "g", "steps": [{"what": "w"}], "skill": "pdf-tools"})), tool_use()],
        vec![text("loaded"), end()],
    ]));
    *h.env.fake.block_after_plan.lock() = Some(BLOCK.to_string());
    let (agent, _) = run(&mut h, chat.clone(), "load it").await;
    let reqs = chat.requests.lock().unwrap().clone();
    assert!(!reqs[0].system.contains("## Loaded skills") && !reqs[1].system.contains("## Loaded skills"));
    assert!(reqs[2].system.contains("### pdf-tools (0123456789ab)"), "the step after the plan has the skill");
    assert!(last_message(&h.env).parts.iter().any(|p| matches!(p, Part::ContextInjected { summary, .. } if summary == "Skills: pdf-tools")));
    agent.stop().await;
}

#[tokio::test]
async fn no_skills_block_without_the_skill_tools_or_for_the_chordinator() {
    // Flag off: the env is not even asked, a stray block never reaches the prompt.
    let mut h = harness();
    *h.env.fake.prompt.lock() = Some(BLOCK.to_string());
    let chat = Arc::new(ScriptedChat::new(vec![vec![text("hi"), end()]]));
    let (agent, _) = run(&mut h, chat.clone(), "hi").await;
    assert!(!chat.requests.lock().unwrap()[0].system.contains("Loaded skills"));
    agent.stop().await;
}

// ───────────────────────────── prompt budgets ────────────────────────────────

#[test]
fn prompt_additions_stay_inside_their_budgets() {
    let h = harness();
    let ctx = AgentCtx::from_info(&h.info);
    let all = prompt::PromptOptions { decisions: true, skills: true, media: true, ..Default::default() };
    let none = prompt::PromptOptions::default();
    for external in [false, true] {
        let build = |p: GuardrailPreset, o: &prompt::PromptOptions| {
            if external { preset::external_prompt(p, &ctx, o) } else { preset::system_prompt(p, &ctx, o) }
        };
        let extra = |p| estimate_tokens(&build(p, &all)) as i64 - estimate_tokens(&build(p, &none)) as i64;
        // Basic gets one line on the three steps of a skill load (agents were seen not knowing how), nothing else.
        let basic = estimate_tokens(&build(GuardrailPreset::Basic, &all)) as i64 - estimate_tokens(&build(GuardrailPreset::Basic, &none)) as i64;
        assert!(basic > 0 && basic <= 110, "Basic +{basic} (external: {external})");
        // The Claude Code names carry the `mcp__malachite__` prefix five times over; allow for it.
        let slack = if external { 25 } else { 0 };
        assert!(extra(GuardrailPreset::Moderate) <= 360 + slack, "Moderate +{} (external: {external})", extra(GuardrailPreset::Moderate));
        assert!(extra(GuardrailPreset::High) <= 450, "High +{} (external: {external})", extra(GuardrailPreset::High));
        assert!(extra(GuardrailPreset::Moderate) > 0);
    }
    // Each paragraph is there only when its tools are offered.
    let only_media = prompt::PromptOptions { media: true, ..Default::default() };
    let p = preset::system_prompt(GuardrailPreset::Moderate, &ctx, &only_media);
    assert!(p.contains("`send_media`") && !p.contains("submit_plan") && !p.contains("skill_install"));
    let p = preset::system_prompt(GuardrailPreset::Moderate, &ctx, &none);
    assert!(!p.contains("send_media") && !p.contains("submit_plan") && !p.contains("skill_install"));
    let p = preset::external_prompt(GuardrailPreset::High, &ctx, &all);
    assert!(p.contains("`mcp__malachite__submit_plan`") && p.contains("HELD"));
}

// ───────────────────────────── Claude Code route ─────────────────────────────

struct Session {
    script: Arc<parking_lot::Mutex<Vec<Vec<AgentEvent>>>>,
    sent: Arc<parking_lot::Mutex<Vec<String>>>,
    interrupts: Arc<std::sync::atomic::AtomicU32>,
}

#[async_trait::async_trait]
impl AgentSession for Session {
    async fn send(&self, text: String) -> LlmResult<BoxStream<'static, LlmResult<AgentEvent>>> {
        self.sent.lock().push(text);
        let evs = {
            let mut s = self.script.lock();
            if s.len() > 1 { s.remove(0) } else { s[0].clone() }
        };
        Ok(futures::stream::iter(evs.into_iter().map(Ok)).boxed())
    }
    async fn interrupt(&self) -> LlmResult<()> {
        self.interrupts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    async fn shutdown(&self) -> LlmResult<()> { Ok(()) }
}

#[derive(Default)]
struct Backend1 {
    cfgs: parking_lot::Mutex<Vec<AgentSessionConfig>>,
    script: Arc<parking_lot::Mutex<Vec<Vec<AgentEvent>>>>,
    sent: Arc<parking_lot::Mutex<Vec<String>>>,
    interrupts: Arc<std::sync::atomic::AtomicU32>,
}

#[async_trait::async_trait]
impl AgentBackend for Backend1 {
    fn provider(&self) -> ProviderId { ProviderId::ClaudeCode }
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(vec![]) }
    async fn start(&self, cfg: AgentSessionConfig) -> LlmResult<Box<dyn AgentSession>> {
        self.cfgs.lock().push(cfg);
        Ok(Box::new(Session { script: self.script.clone(), sent: self.sent.clone(), interrupts: self.interrupts.clone() }))
    }
}

fn simple_turn() -> Vec<AgentEvent> { vec![AgentEvent::TextDelta { text: "done".into() }, AgentEvent::TurnDone { error: None }] }

#[tokio::test]
async fn claude_code_never_gets_claudes_own_skill_tools() {
    let mut h = harness();
    h.env.fake.enable(true, true, true);
    *h.env.fake.preset.lock() = Some(GuardrailPreset::Moderate);
    let backend = Arc::new(Backend1::default());
    *backend.script.lock() = vec![simple_turn()];
    let agent = spawn_agent(h.info.clone(), Backend::Agent(backend.clone()), h.env.clone());
    agent.user_message("hi");
    wait_finished(&mut h.events).await;
    let cfg = backend.cfgs.lock()[0].clone();
    assert!(cfg.disallowed_tools.iter().any(|t| t == "Skill") && cfg.disallowed_tools.iter().any(|t| t == "SlashCommand"), "{:?}", cfg.disallowed_tools);
    // The prompt names the MCP tools it is offered.
    assert!(cfg.system_prompt_append.contains("mcp__malachite__skill_install"), "{}", cfg.system_prompt_append);
    agent.stop().await;
}

#[tokio::test]
async fn a_load_restarts_the_claude_code_session_with_the_new_block() {
    let mut h = harness();
    h.env.fake.enable(true, true, false);
    let backend = Arc::new(Backend1::default());
    *backend.script.lock() = vec![simple_turn()];
    let agent = spawn_agent(h.info.clone(), Backend::Agent(backend.clone()), h.env.clone());
    agent.user_message("one");
    wait_finished(&mut h.events).await;
    agent.user_message("two");
    wait_finished(&mut h.events).await;
    assert_eq!(backend.cfgs.lock().len(), 1, "nothing changed: the session is reused");

    // The owner approves a skill between turns: the next send restarts the session with the block in its prompt.
    *h.env.fake.prompt.lock() = Some(BLOCK.to_string());
    *h.env.saved_session.lock() = Some("sess-1".into());
    agent.user_message("three");
    wait_finished(&mut h.events).await;
    let cfgs = backend.cfgs.lock().clone();
    assert_eq!(cfgs.len(), 2, "restarted once");
    assert!(cfgs[1].system_prompt_append.contains("### pdf-tools (0123456789ab)") && !cfgs[0].system_prompt_append.contains("pdf-tools"));
    assert!(cfgs[1].system_prompt_append.starts_with(&cfgs[0].system_prompt_append[..200]), "the rest of the prompt is the same");
    let sent = backend.sent.lock().clone();
    assert!(sent[2].contains("<malachite-context>") && sent[2].contains("Body of the skill.") && sent[2].ends_with("three"), "{}", sent[2]);

    // Same block again: reused, not restarted.
    agent.user_message("four");
    wait_finished(&mut h.events).await;
    assert_eq!(backend.cfgs.lock().len(), 2);
    assert_eq!(backend.sent.lock()[3], "four");
    agent.stop().await;
}

#[tokio::test]
async fn four_held_results_end_a_claude_code_turn() {
    let mut h = harness();
    h.env.fake.enable(true, true, false);
    let backend = Arc::new(Backend1::default());
    let mut evs = vec![];
    for i in 0..8 {
        evs.push(AgentEvent::ToolCall { call_id: format!("t{i}"), name: "mcp__malachite__skill_run".into(), input: json!({"skill": "pdf", "command": "x"}) });
        evs.push(AgentEvent::ToolResult { call_id: format!("t{i}"), output: hold::held_message("skill `pdf`"), is_error: false });
    }
    evs.push(AgentEvent::TurnDone { error: None });
    *backend.script.lock() = vec![evs];
    let agent = spawn_agent(h.info.clone(), Backend::Agent(backend.clone()), h.env.clone());
    agent.user_message("go");
    let status = wait_finished(&mut h.events).await;
    assert_eq!(status, MessageStatus::Complete);
    assert_eq!(backend.interrupts.load(std::sync::atomic::Ordering::SeqCst), 1);
    let m = last_message(&h.env);
    assert!(m.text().contains("Waiting for you"), "{:?}", m.parts);
    agent.stop().await;
}

#[tokio::test]
async fn remove_background_where_nothing_can_cut_says_so_and_is_hidden_with_media_off() {
    let h = harness();
    let ctx = AgentCtx::from_info(&h.info);
    let out = invoke_tool(&*h.env, &ctx, "remove_background", json!({"input": "a.png", "output": "b.png"})).await;
    assert!(out.is_error && out.output.contains("not available"), "media off: {}", out.output);
    h.env.fake.enable(false, false, true);
    let out = invoke_tool(&*h.env, &ctx, "remove_background", json!({"input": "a.png", "output": "b.png"})).await;
    assert!(out.is_error && out.output.contains("background removal is not available here") && out.output.contains("no regenerating"), "{}", out.output);
}
