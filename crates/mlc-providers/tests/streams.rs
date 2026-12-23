//! Canned SSE byte streams → ChatEvents (no network).

use bytes::Bytes;
use futures::StreamExt;
use mlc_llm::{ChatEvent, ChatRequest, Content, LlmError, LlmResult, Role, StopReason, Turn, Usage};
use mlc_protocol::ToolDef;
use mlc_providers::compat::{self, ChatCompletionsMapper};
use mlc_providers::openai::{self, InstructionsMode, ResponsesMapper};
use mlc_providers::sse::{event_stream, map_all};
use std::time::Duration;

fn sse(events: &[serde_json::Value]) -> String {
    events.iter().map(|e| format!("event: {}\ndata: {}\n\n", e["type"].as_str().unwrap_or("message"), e)).collect()
}

fn ok(v: Vec<LlmResult<ChatEvent>>) -> Vec<ChatEvent> { v.into_iter().map(|e| e.unwrap()).collect() }

fn responses_fixture() -> String {
    use serde_json::json;
    sse(&[
        json!({"type":"response.created","response":{"id":"resp_1"}}),
        json!({"type":"response.output_item.added","item":{"type":"reasoning","id":"rs_1"}}),
        json!({"type":"response.reasoning_summary_part.added","item_id":"rs_1","summary_index":0}),
        json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_1","summary_index":0,"delta":"Thinking"}),
        json!({"type":"response.reasoning_summary_part.added","item_id":"rs_1","summary_index":1}),
        json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_1","summary_index":1,"delta":"More"}),
        json!({"type":"response.output_item.done","item":{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"Thinking"},{"type":"summary_text","text":"More"}],"encrypted_content":"ENC"}}),
        json!({"type":"response.output_text.delta","item_id":"msg_1","delta":"Hel"}),
        json!({"type":"response.output_text.delta","item_id":"msg_1","delta":"lo"}),
        json!({"type":"response.output_item.done","item":{"type":"message","id":"msg_1","role":"assistant","content":[{"type":"output_text","text":"Hello"}]}}),
        json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"pa"}),
        json!({"type":"response.output_item.done","item":{"type":"function_call","id":"fc_1","call_id":"call_9","name":"read_file","arguments":"{\"path\":\"a.rs\"}"}}),
        json!({"type":"response.completed","response":{"id":"resp_1","usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":40},"output_tokens":20}}}),
    ])
}

#[test]
fn responses_full_turn() {
    let evs = ok(map_all(ResponsesMapper::new(), responses_fixture().as_bytes()));
    assert_eq!(
        evs,
        vec![
            ChatEvent::ReasoningDelta { text: "Thinking".into() },
            ChatEvent::ReasoningDelta { text: "\n\n".into() },
            ChatEvent::ReasoningDelta { text: "More".into() },
            ChatEvent::ReasoningItem { id: Some("rs_1".into()), encrypted: Some("ENC".into()), summary: "Thinking\n\nMore".into() },
            ChatEvent::TextDelta { text: "Hel".into() },
            ChatEvent::TextDelta { text: "lo".into() },
            ChatEvent::ToolCall { call_id: "call_9".into(), name: "read_file".into(), arguments: "{\"path\":\"a.rs\"}".into() },
            ChatEvent::Usage(Usage { input_tokens: 100, output_tokens: 20, cached_tokens: 40 }),
            ChatEvent::Done { stop: StopReason::ToolUse },
        ]
    );
}

#[test]
fn responses_message_without_deltas_and_end_turn() {
    use serde_json::json;
    let s = sse(&[
        json!({"type":"response.output_item.done","item":{"type":"message","id":"m","content":[{"type":"output_text","text":"Whole"}]}}),
        json!({"type":"response.completed","response":{"usage":null}}),
    ]);
    assert_eq!(ok(map_all(ResponsesMapper::new(), s.as_bytes())), vec![ChatEvent::TextDelta { text: "Whole".into() }, ChatEvent::Done { stop: StopReason::EndTurn }]);
}

#[test]
fn responses_errors() {
    use serde_json::json;
    let failed = sse(&[
        json!({"type":"response.output_text.delta","delta":"x"}),
        json!({"type":"response.failed","response":{"error":{"code":"context_length_exceeded","message":"Your input exceeds the context window of this model."}}}),
        json!({"type":"response.output_text.delta","delta":"ignored"}),
    ]);
    let evs = map_all(ResponsesMapper::new(), failed.as_bytes());
    assert_eq!(evs.len(), 2);
    assert!(matches!(&evs[1], Err(LlmError::ContextOverflow(_))));

    let rl = sse(&[json!({"type":"response.failed","response":{"error":{"code":"rate_limit_exceeded","message":"Please try again in 1.5s."}}})]);
    match &map_all(ResponsesMapper::new(), rl.as_bytes())[0] {
        Err(LlmError::RateLimited { retry_after_ms, .. }) => assert_eq!(*retry_after_ms, Some(1500)),
        e => panic!("{e:?}"),
    }

    // The connection behind the provider dropped: no refusal of the request.
    let gone = sse(&[json!({"type":"response.failed","response":{"error":{"code":"server_error","message":"The server had an error"}}})]);
    assert!(matches!(&map_all(ResponsesMapper::new(), gone.as_bytes())[0], Err(LlmError::Http { status: 500, body }) if body == "The server had an error"));
    let gone = sse(&[json!({"error":{"code":502,"type":"upstream_error","message":"Provider disconnected"}})]);
    assert!(matches!(&map_all(ChatCompletionsMapper::new(), gone.as_bytes())[0], Err(LlmError::Http { status: 502, body }) if body == "Provider disconnected"));

    let err = "event: error\ndata: {\"type\":\"error\",\"code\":\"usage_limit_reached\",\"message\":\"You've hit your usage limit\"}\n\n";
    assert!(matches!(&map_all(ResponsesMapper::new(), err.as_bytes())[0], Err(LlmError::RateLimited { .. })));

    let inc = sse(&[json!({"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"},"usage":{"input_tokens":1,"output_tokens":2}}})]);
    assert_eq!(
        ok(map_all(ResponsesMapper::new(), inc.as_bytes())),
        vec![ChatEvent::Usage(Usage { input_tokens: 1, output_tokens: 2, cached_tokens: 0 }), ChatEvent::Done { stop: StopReason::MaxTokens }]
    );

    let truncated = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"x\"}\n\n";
    let evs = map_all(ResponsesMapper::new(), truncated.as_bytes());
    assert!(matches!(evs.last(), Some(Err(LlmError::Protocol(_)))));
}

#[tokio::test]
async fn responses_over_chunked_stream() {
    // Split the fixture into awkward 7-byte chunks to exercise the incremental parser.
    let bytes = responses_fixture().into_bytes();
    let chunks: Vec<Result<Bytes, std::io::Error>> = bytes.chunks(7).map(|c| Ok(Bytes::copy_from_slice(c))).collect();
    let evs: Vec<_> = event_stream(futures::stream::iter(chunks), ResponsesMapper::new(), Duration::from_secs(5)).collect().await;
    let evs = ok(evs);
    assert_eq!(evs.len(), 9);
    assert_eq!(evs.last(), Some(&ChatEvent::Done { stop: StopReason::ToolUse }));

    // Transport error mid-stream ends it with an error.
    let chunks: Vec<Result<Bytes, std::io::Error>> = vec![Ok(Bytes::from_static(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"a\"}\n\n")), Err(std::io::Error::other("reset"))];
    let evs: Vec<_> = event_stream(futures::stream::iter(chunks), ResponsesMapper::new(), Duration::from_secs(5)).collect().await;
    assert_eq!(evs.len(), 2);
    assert!(matches!(evs[1], Err(LlmError::Transport(_))));
}

#[tokio::test]
async fn idle_timeout() {
    let s = futures::stream::pending::<Result<Bytes, std::io::Error>>();
    let evs: Vec<_> = event_stream(s, ResponsesMapper::new(), Duration::from_millis(50)).collect().await;
    assert!(matches!(evs.as_slice(), [Err(LlmError::Transport(_))]));
}

fn sample_request() -> ChatRequest {
    ChatRequest {
        model: "gpt-5.5".into(),
        system: "You are Malachite.".into(),
        turns: vec![
            Turn::user("read a.rs"),
            Turn {
                role: Role::Assistant,
                content: vec![
                    Content::Reasoning { text: "plan".into(), encrypted: Some("ENC".into()), id: Some("rs_1".into()) },
                    Content::Reasoning { text: "unreplayable".into(), encrypted: None, id: None },
                    Content::Text { text: "Sure.".into() },
                    Content::ToolCall { call_id: "c1".into(), name: "read_file".into(), arguments: "{\"path\":\"a.rs\"}".into() },
                ],
            },
            Turn { role: Role::User, content: vec![Content::ToolResult { call_id: "c1".into(), output: "fn main(){}".into(), is_error: false }, Content::Text { text: "thanks".into() }] },
        ],
        tools: vec![ToolDef { name: "read_file".into(), description: "Read a file".into(), input_schema: serde_json::json!({"type":"object"}) }],
        reasoning_effort: Some("high".into()),
        max_output_tokens: Some(1000),
        session_key: Some("sess-1".into()),
        extras: Default::default(),
    }
}

#[test]
fn responses_request_body() {
    let b = openai::build_request_body(&sample_request(), InstructionsMode::DeveloperMessage);
    assert_eq!(b["model"], "gpt-5.5");
    assert!(b.get("instructions").is_none());
    assert!(b.get("max_output_tokens").is_none());
    assert_eq!(b["store"], false);
    assert_eq!(b["stream"], true);
    assert_eq!(b["parallel_tool_calls"], false);
    assert_eq!(b["tool_choice"], "auto");
    assert_eq!(b["include"][0], "reasoning.encrypted_content");
    assert_eq!(b["reasoning"], serde_json::json!({"effort":"high","summary":"auto"}));
    assert_eq!(b["prompt_cache_key"], "sess-1");
    assert_eq!(b["tools"][0], serde_json::json!({"type":"function","name":"read_file","description":"Read a file","parameters":{"type":"object"},"strict":false}));
    let input = b["input"].as_array().unwrap();
    let types: Vec<String> = input.iter().map(|i| format!("{}:{}", i["type"].as_str().unwrap(), i["role"].as_str().unwrap_or(""))).collect();
    assert_eq!(
        types,
        ["message:developer", "message:user", "reasoning:", "message:assistant", "function_call:", "function_call_output:", "message:user"]
    );
    assert_eq!(input[0]["content"][0]["text"], "You are Malachite.");
    assert_eq!(input[2]["encrypted_content"], "ENC");
    assert!(input[2].get("id").is_none());
    assert_eq!(input[3]["content"][0]["type"], "output_text");
    assert_eq!(input[5]["output"], "fn main(){}");

    let b = openai::build_request_body(&sample_request(), InstructionsMode::TopLevel);
    assert_eq!(b["instructions"], "You are Malachite.");
    assert_eq!(b["input"][0]["role"], "user");
}

#[test]
fn compat_request_body() {
    let b = compat::build_request_body(&sample_request(), false);
    assert!(b.get("reasoning_effort").is_none());
    assert_eq!(b["max_tokens"], 1000);
    assert_eq!(b["stream_options"]["include_usage"], true);
    assert_eq!(b["tools"][0]["function"]["name"], "read_file");
    let msgs = b["messages"].as_array().unwrap();
    let roles: Vec<&str> = msgs.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["system", "user", "assistant", "tool", "user"]);
    assert_eq!(msgs[2]["content"], "Sure.");
    assert_eq!(msgs[2]["tool_calls"][0]["id"], "c1");
    assert_eq!(msgs[3]["tool_call_id"], "c1");
    assert_eq!(compat::build_request_body(&sample_request(), true)["reasoning_effort"], "high");
}

#[test]
fn compat_stream_with_tool_calls() {
    let s = r#"data: {"id":"1","choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":"hmm"}}]}

data: {"id":"1","choices":[{"index":0,"delta":{"content":"Let me "}}]}

data: {"id":"1","choices":[{"index":0,"delta":{"content":"look."}}]}

data: {"id":"1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"grep","arguments":""}}]}}]}

data: {"id":"1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"pattern\":"}}]}}]}

data: {"id":"1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"fn\"}"}},{"index":1,"id":"call_b","function":{"name":"list_dir","arguments":"{}"}}]}}]}

data: {"id":"1","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}

data: {"id":"1","choices":[],"usage":{"prompt_tokens":50,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":10}}}

data: [DONE]

"#;
    assert_eq!(
        ok(map_all(ChatCompletionsMapper::new(), s.as_bytes())),
        vec![
            ChatEvent::ReasoningDelta { text: "hmm".into() },
            ChatEvent::TextDelta { text: "Let me ".into() },
            ChatEvent::TextDelta { text: "look.".into() },
            ChatEvent::ToolCall { call_id: "call_a".into(), name: "grep".into(), arguments: "{\"pattern\":\"fn\"}".into() },
            ChatEvent::ToolCall { call_id: "call_b".into(), name: "list_dir".into(), arguments: "{}".into() },
            ChatEvent::Usage(Usage { input_tokens: 50, output_tokens: 7, cached_tokens: 10 }),
            ChatEvent::Done { stop: StopReason::ToolUse },
        ]
    );
}

/// Some gateways and local servers give a call no id. The turn finds the result of a call by its id, over all its responses.
#[test]
fn calls_without_an_id_never_share_one() {
    let s = r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"ls","arguments":"{}"}},{"index":1,"id":"","function":{"name":"ls","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}

data: [DONE]

"#;
    let mut seen = std::collections::HashSet::new();
    for _ in 0..3 {
        for e in ok(map_all(ChatCompletionsMapper::new(), s.as_bytes())) {
            if let ChatEvent::ToolCall { call_id, .. } = e {
                assert!(!call_id.is_empty() && seen.insert(call_id), "{seen:?}");
            }
        }
    }
    assert_eq!(seen.len(), 6);
}

#[test]
fn compat_stream_variants() {
    // No [DONE] but a finish_reason: finalized at EOF.
    let s = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"length\"}]}\n\n";
    assert_eq!(ok(map_all(ChatCompletionsMapper::new(), s.as_bytes())), vec![ChatEvent::TextDelta { text: "hi".into() }, ChatEvent::Done { stop: StopReason::MaxTokens }]);
    // Error object mid-stream.
    let s = "data: {\"error\":{\"code\":\"context_length_exceeded\",\"message\":\"This model's maximum context length is 8192 tokens\"}}\n\n";
    assert!(matches!(&map_all(ChatCompletionsMapper::new(), s.as_bytes())[0], Err(LlmError::ContextOverflow(_))));
    // Truncated stream.
    let s = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n";
    assert!(matches!(map_all(ChatCompletionsMapper::new(), s.as_bytes()).last(), Some(Err(LlmError::Protocol(_)))));
    // Plain stop.
    let s = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    assert_eq!(ok(map_all(ChatCompletionsMapper::new(), s.as_bytes())).last(), Some(&ChatEvent::Done { stop: StopReason::EndTurn }));
}
