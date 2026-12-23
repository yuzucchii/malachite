//! The Gemini backend against a local fake server: streaming text, thoughts, a tool call whose thought signature
//! comes back on the next request, an image answer, usage, and each error status. Keys here are made up.

use super::*;
use crate::sse::map_all;
use base64::Engine;
use mlc_auth::MemoryTokenStore;
use mlc_llm::Turn;
use mlc_protocol::ToolDef;
use mlc_protocol::providers::{ProviderKind, ReasoningDialect};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const VERTEX_KEY: &str = "AQ.Ab8RN6made-up-vertex-key-for-the-tests";
const STUDIO_KEY: &str = "AIzaSyMadeUpStudioKeyForTheTests012345";

fn row(slug: &str, base: &str, models_path: Option<&str>) -> &'static ProviderEntry {
    Box::leak(Box::new(ProviderEntry {
        slug: slug.into(),
        name: if slug == "google-vertex" { "Google Vertex".into() } else { "Google AI Studio".into() },
        kind: ProviderKind::Chat,
        vendor_ids: vec!["google".into()],
        direct: Some(DirectApi {
            base_url: base.into(),
            api: ApiStyle::GeminiGenerateContent,
            auth: AuthStyle::Header { name: "x-goog-api-key".into() },
            models_path: models_path.map(str::to_string),
            chat_path: None,
            dialect: ReasoningDialect::GeminiThinking,
            headers: vec![],
            docs_url: None,
            notes: None,
        }),
        ..Default::default()
    }))
}

fn auth_with_key(slug: &str, key: &str) -> AuthManager {
    let a = AuthManager::new(vec![], Arc::new(MemoryTokenStore::new()));
    a.set_api_key(&ProviderId::from_slug(slug), key).unwrap();
    a
}

fn req(model: &str, turns: Vec<Turn>) -> ChatRequest {
    ChatRequest {
        model: model.into(),
        system: "You are a test.".into(),
        turns,
        tools: vec![ToolDef { name: "read_file".into(), description: "Read a file".into(), input_schema: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"],"additionalProperties":false}) }],
        reasoning_effort: None,
        max_output_tokens: None,
        session_key: Some("s1".into()),
        extras: Default::default(),
    }
}

#[derive(Clone, Debug)]
struct Seen {
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

/// (status, content-type, body)
type Reply = (u16, &'static str, String);

async fn read_req(sock: &mut TcpStream) -> Option<Seen> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let end = loop {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(chunk.get(..n)?);
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p + 4;
        }
    };
    let head = String::from_utf8_lossy(buf.get(..end)?).to_string();
    let mut lines = head.lines();
    let mut first = lines.next()?.split_whitespace();
    let (_method, path) = (first.next()?.to_string(), first.next()?.to_string());
    let headers: HashMap<String, String> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
    let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    while buf.len() < end + len {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(chunk.get(..n)?);
    }
    Some(Seen { path, headers, body: String::from_utf8_lossy(buf.get(end..).unwrap_or_default()).to_string() })
}

async fn serve(handler: impl Fn(&Seen) -> Reply + Send + Sync + 'static) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (s2, handler) = (seen.clone(), Arc::new(handler));
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = l.accept().await else { return };
            let (seen, handler) = (s2.clone(), handler.clone());
            tokio::spawn(async move {
                let Some(req) = read_req(&mut sock).await else { return };
                seen.lock().unwrap().push(req.clone());
                let (status, ctype, body) = handler(&req);
                let resp = format!("HTTP/1.1 {status} X\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    (url, seen)
}

fn sse(chunks: &[Value]) -> String { chunks.iter().map(|c| format!("data: {c}\r\n\r\n")).collect() }

async fn run(chat: &GeminiChat, r: ChatRequest) -> Vec<ChatEvent> { chat.stream(r).await.unwrap().map(|e| e.unwrap()).collect().await }

async fn err(chat: &GeminiChat, r: ChatRequest) -> LlmError {
    match chat.stream(r).await {
        Err(e) => e,
        Ok(_) => panic!("expected an error"),
    }
}

fn png() -> Vec<u8> {
    let mut b = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    b.extend_from_slice(b"\0\0\0\rIHDR rest of a made-up image");
    b
}

#[tokio::test]
async fn text_thoughts_usage_and_the_request_shape() {
    let body = sse(&[
        json!({"candidates":[{"content":{"role":"model","parts":[{"text":"Let me think.","thought":true}]}}]}),
        json!({"candidates":[{"content":{"role":"model","parts":[{"text":"Hel"}]}}]}),
        json!({"candidates":[{"content":{"role":"model","parts":[{"text":"lo","thoughtSignature":"c2lnLXRleHQ="}]},"finishReason":"STOP"}],
               "usageMetadata":{"promptTokenCount":12,"candidatesTokenCount":3,"thoughtsTokenCount":5,"cachedContentTokenCount":4}}),
    ]);
    let (url, seen) = serve(move |_| (200, "text/event-stream", body.clone())).await;
    let chat = GeminiChat::new(row("google-vertex", &url, None), auth_with_key("google-vertex", VERTEX_KEY));
    let mut r = req("gemini-3.5-flash", vec![Turn::user("hi")]);
    r.reasoning_effort = Some("low".into());
    r.max_output_tokens = Some(1000);
    let evs = run(&chat, r).await;
    assert_eq!(
        evs,
        vec![
            ChatEvent::ReasoningDelta { text: "Let me think.".into() },
            ChatEvent::TextDelta { text: "Hel".into() },
            ChatEvent::TextDelta { text: "lo".into() },
            ChatEvent::Usage(Usage { input_tokens: 12, output_tokens: 8, cached_tokens: 4 }),
            ChatEvent::Done { stop: StopReason::EndTurn },
        ]
    );
    let s = seen.lock().unwrap()[0].clone();
    assert_eq!(s.path, "/models/gemini-3.5-flash:streamGenerateContent?alt=sse");
    assert_eq!(s.headers.get("x-goog-api-key").map(String::as_str), Some(VERTEX_KEY));
    assert!(!s.headers.contains_key("authorization"), "the key goes in one header only");
    let b: Value = serde_json::from_str(&s.body).unwrap();
    assert_eq!(b["systemInstruction"]["parts"][0]["text"], "You are a test.");
    assert_eq!(b["contents"], json!([{"role":"user","parts":[{"text":"hi"}]}]));
    let decl = &b["tools"][0]["functionDeclarations"][0];
    assert_eq!(decl["name"], "read_file");
    assert_eq!(decl["parametersJsonSchema"]["required"], json!(["path"]));
    assert_eq!(b["generationConfig"]["maxOutputTokens"], 1000);
    assert_eq!(b["generationConfig"]["thinkingConfig"], json!({"thinkingLevel":"LOW","includeThoughts":true}));
}

#[tokio::test]
async fn a_tool_call_carries_its_thought_signature_into_the_next_request() {
    let first = sse(&[json!({"candidates":[{"content":{"role":"model","parts":[
        {"functionCall":{"name":"read_file","args":{"path":"a.txt"}},"thoughtSignature":"U0lHLTE="},
        {"functionCall":{"name":"read_file","args":{"path":"b.txt"}}}
    ]},"finishReason":"STOP"}]})]);
    let second = sse(&[json!({"candidates":[{"content":{"role":"model","parts":[{"text":"Both read."}]},"finishReason":"STOP"}]})]);
    let n = Arc::new(AtomicU64::new(0));
    let (url, seen) = serve(move |_| {
        let i = n.fetch_add(1, Ordering::SeqCst);
        (200, "text/event-stream", if i == 0 { first.clone() } else { second.clone() })
    })
    .await;
    let chat = GeminiChat::new(row("google-vertex", &url, None), auth_with_key("google-vertex", VERTEX_KEY));
    let evs = run(&chat, req("gemini-3.8-flash", vec![Turn::user("read a and b")])).await;
    let calls: Vec<(String, String, String)> = evs.iter().filter_map(|e| if let ChatEvent::ToolCall { call_id, name, arguments } = e { Some((call_id.clone(), name.clone(), arguments.clone())) } else { None }).collect();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|(id, name, _)| id.starts_with(OWN_ID_PREFIX) && name == "read_file"), "{calls:?}");
    assert_eq!(calls[0].2, r#"{"path":"a.txt"}"#);
    assert_ne!(calls[0].0, calls[1].0);
    assert_eq!(evs.last(), Some(&ChatEvent::Done { stop: StopReason::ToolUse }));

    // The chat loop sends the calls back with their results (and nothing of the reasoning).
    let turns = vec![
        Turn::user("read a and b"),
        Turn { role: Role::Assistant, content: calls.iter().map(|(id, name, args)| Content::ToolCall { call_id: id.clone(), name: name.clone(), arguments: args.clone() }).collect() },
        Turn { role: Role::User, content: calls.iter().map(|(id, _, _)| Content::ToolResult { call_id: id.clone(), output: format!("contents of {id}"), is_error: false }).collect() },
    ];
    let evs = run(&chat, req("gemini-3.8-flash", turns)).await;
    assert_eq!(evs.first(), Some(&ChatEvent::TextDelta { text: "Both read.".into() }));
    let b: Value = serde_json::from_str(&seen.lock().unwrap()[1].body).unwrap();
    let model = &b["contents"][1];
    assert_eq!(model["role"], "model");
    assert_eq!(model["parts"][0]["thoughtSignature"], "U0lHLTE=", "the signature goes back on the same part");
    assert!(model["parts"][1].get("thoughtSignature").is_none(), "only the first parallel call had one");
    assert!(model["parts"][0]["functionCall"].get("id").is_none(), "ids Malachite made up are not sent");
    let user = &b["contents"][2];
    assert_eq!(user["role"], "user");
    assert_eq!(user["parts"][0]["functionResponse"]["name"], "read_file");
    assert_eq!(user["parts"][0]["functionResponse"]["response"]["output"], format!("contents of {}", calls[0].0));
}

#[test]
fn a_lost_signature_gets_the_placeholder_on_gemini_3_only_and_google_ids_go_back() {
    let mut store = SigStore::default();
    store.record("s", vec![CallSig { id: "g1".into(), sig: Some("S".into()), google_id: true }], None);
    let call = |id: &str| Turn { role: Role::Assistant, content: vec![Content::ToolCall { call_id: id.into(), name: "ls".into(), arguments: "{}".into() }] };
    let result = |id: &str| Turn { role: Role::User, content: vec![Content::ToolResult { call_id: id.into(), output: "x".into(), is_error: true }] };
    let mut r = req("gemini-3.5-flash", vec![Turn::user("go"), call("g1"), result("g1"), call("other"), result("other")]);
    r.session_key = Some("s".into());
    let b = build_body(&r, &facts_for(row("google-vertex", "https://x.test", None), "gemini-3.5-flash"), &store);
    let c = &b["contents"];
    assert_eq!(c[1]["parts"][0]["thoughtSignature"], "S");
    assert_eq!(c[1]["parts"][0]["functionCall"]["id"], "g1", "an id Google gave goes back");
    assert_eq!(c[2]["parts"][0]["functionResponse"]["id"], "g1");
    assert_eq!(c[2]["parts"][0]["functionResponse"]["response"]["error"], "x");
    assert_eq!(c[3]["parts"][0]["thoughtSignature"], PLACEHOLDER_SIGNATURE, "a call made by another model");
    let b = build_body(&r, &facts_for(row("google-vertex", "https://x.test", None), "gemini-2.5-flash"), &store);
    assert!(b["contents"][3]["parts"][0].get("thoughtSignature").is_none(), "2.5 does not check signatures");
}

#[test]
fn broken_tool_pairs_are_repaired() {
    let turns = vec![
        Turn::user("go"),
        Turn { role: Role::Assistant, content: vec![Content::ToolCall { call_id: "a".into(), name: "ls".into(), arguments: "not json".into() }] },
        Turn { role: Role::User, content: vec![Content::ToolResult { call_id: "zzz".into(), output: "orphan".into(), is_error: false }, Content::Text { text: "next".into() }] },
    ];
    let b = build_body(&req("gemini-3.5-flash", turns), &Facts::default(), &SigStore::default());
    let c = &b["contents"];
    assert_eq!(c[1]["parts"][0]["functionCall"]["args"]["_malformed_arguments"], "not json");
    assert_eq!(c[2]["parts"][0]["functionResponse"]["name"], "ls");
    assert!(c[2]["parts"][0]["functionResponse"]["response"]["error"].as_str().unwrap().contains("interrupted"));
    assert_eq!(c[2]["parts"][1]["text"], "next");
    assert_eq!(c[2]["parts"].as_array().unwrap().len(), 2, "the orphan result is gone");
}

#[tokio::test]
async fn an_image_model_gets_no_tools_and_its_image_becomes_media() {
    let img = base64::engine::general_purpose::STANDARD.encode(png());
    let body = sse(&[
        json!({"candidates":[{"content":{"role":"model","parts":[{"text":"draft","thought":true},{"inlineData":{"mimeType":"image/png","data":"ZHJhZnQ="}, "thought": true}]}}]}),
        json!({"candidates":[{"content":{"role":"model","parts":[{"text":"Here is the cake."}]}}]}),
        json!({"candidates":[{"content":{"role":"model","parts":[{"inlineData":{"mimeType":"image/jpeg","data":img},"thoughtSignature":"SU1H"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":1290}}),
    ]);
    let (url, seen) = serve(move |_| (200, "text/event-stream", body.clone())).await;
    let chat = GeminiChat::new(row("google-vertex", &url, None), auth_with_key("google-vertex", VERTEX_KEY));
    let earlier_call = Turn { role: Role::Assistant, content: vec![Content::ToolCall { call_id: "c".into(), name: "ls".into(), arguments: "{}".into() }] };
    let earlier_result = Turn { role: Role::User, content: vec![Content::ToolResult { call_id: "c".into(), output: "files".into(), is_error: false }, Content::Text { text: "draw a cake".into() }] };
    let mut r = req("gemini-3.1-flash-image", vec![Turn::user("hi"), earlier_call, earlier_result]);
    r.reasoning_effort = Some("high".into());
    let evs = run(&chat, r).await;
    let media: Vec<&ChatEvent> = evs.iter().filter(|e| matches!(e, ChatEvent::Media { .. })).collect();
    assert_eq!(media.len(), 1, "the draft inside the thoughts is not an answer: {evs:?}");
    assert!(matches!(media[0], ChatEvent::Media { mime, name, data } if mime == "image/png" && name.as_deref() == Some("image-1.png") && *data == png()), "sniffed, not believed");
    assert!(evs.contains(&ChatEvent::TextDelta { text: "Here is the cake.".into() }));
    let b: Value = serde_json::from_str(&seen.lock().unwrap()[0].body).unwrap();
    assert!(b.get("tools").is_none(), "an image model gets no tools");
    assert_eq!(b["generationConfig"]["responseModalities"], json!(["TEXT", "IMAGE"]));
    assert!(b["generationConfig"].get("thinkingConfig").is_none());
    let text = b["contents"].to_string();
    assert!(!text.contains("functionCall") && !text.contains("functionResponse") && text.contains("called the tool ls"), "{text}");
}

#[test]
fn bytes_that_are_not_an_image_are_refused_with_a_note() {
    let ev = |v: Value| format!("data: {v}\n\n");
    let html = base64::engine::general_purpose::STANDARD.encode(b"<html><script>alert(1)</script></html>");
    let out = map_all(
        GeminiMapper::new(Arc::default(), String::new()),
        ev(json!({"candidates":[{"content":{"parts":[{"inlineData":{"mimeType":"image/png","data":html}}]},"finishReason":"STOP"}]})).as_bytes(),
    );
    assert!(!out.iter().any(|e| matches!(e, Ok(ChatEvent::Media { .. }))));
    assert!(out.iter().any(|e| matches!(e, Ok(ChatEvent::TextDelta { text }) if text.contains("image skipped"))), "{out:?}");
}

#[test]
fn finish_reasons_a_blocked_prompt_a_stream_error_and_a_cut_stream() {
    let ev = |v: Value| format!("data: {v}\n\n");
    let run = |s: String| map_all(GeminiMapper::new(Arc::default(), String::new()), s.as_bytes());
    let out = run(ev(json!({"candidates":[{"content":{"parts":[{"text":"abc"}]},"finishReason":"MAX_TOKENS"}]})));
    assert!(matches!(out.last(), Some(Ok(ChatEvent::Done { stop: StopReason::MaxTokens }))));
    let out = run(ev(json!({"candidates":[{"finishReason":"SAFETY","finishMessage":"blocked for safety"}]})));
    assert!(out.iter().any(|e| matches!(e, Ok(ChatEvent::TextDelta { text }) if text.contains("SAFETY") && text.contains("blocked for safety"))));
    assert!(matches!(out.last(), Some(Ok(ChatEvent::Done { stop: StopReason::Other }))));
    let out = run(ev(json!({"promptFeedback":{"blockReason":"PROHIBITED_CONTENT"}})));
    assert!(matches!(out.last(), Some(Err(LlmError::Other(m))) if m.contains("PROHIBITED_CONTENT")));
    let out = run(ev(json!({"error":{"code":429,"message":"Resource exhausted","status":"RESOURCE_EXHAUSTED"}})));
    assert!(matches!(out.last(), Some(Err(LlmError::RateLimited { .. }))));
    let out = run(ev(json!({"candidates":[{"content":{"parts":[{"text":"half"}]}}]})));
    assert!(matches!(out.last(), Some(Err(LlmError::Transport(_)))), "no finishReason: the answer was cut");
}

#[tokio::test]
async fn each_error_status_maps_and_never_shows_the_key_or_the_project_number() {
    let (url, _) = serve(|r| {
        let model = r.path.split('/').nth(2).and_then(|m| m.split(':').next()).unwrap_or_default().to_string();
        let e = |code: u16, status: &str, msg: &str, details: Value| (code, "application/json", json!({"error":{"code":code,"message":msg,"status":status,"details":details}}).to_string());
        match model.as_str() {
            "m400key" => e(400, "INVALID_ARGUMENT", "API key not valid. Please pass a valid API key.", json!([{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"API_KEY_INVALID"}])),
            "m400ctx" => e(400, "INVALID_ARGUMENT", "The input token count (2000000) exceeds the maximum number of tokens allowed (1048576).", json!([])),
            "m400" => e(400, "INVALID_ARGUMENT", "Function call is missing a thought_signature in functionCall parts.", json!([])),
            "m401" => e(401, "UNAUTHENTICATED", &format!("API keys are not supported by this API. Key {VERTEX_KEY}"), json!([])),
            "m403" => e(403, "PERMISSION_DENIED", "Permission denied on resource projects/123456789012/locations/global (or it may not exist).", json!([])),
            "m404" => e(404, "NOT_FOUND", "Publisher model `projects/123456789012/locations/us-central1/publishers/google/models/m404` was not found or your project does not have access to it.", json!([])),
            "m429" => e(429, "RESOURCE_EXHAUSTED", "Resource exhausted. Please try again later.", json!([{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"13s"}])),
            _ => e(500, "INTERNAL", "boom", json!([])),
        }
    })
    .await;
    let chat = GeminiChat::new(row("google-vertex", &url, None), auth_with_key("google-vertex", VERTEX_KEY));
    let e = |m: &str| req(m, vec![Turn::user("hi")]);
    assert!(matches!(err(&chat, e("m400key")).await, LlmError::Unauthorized(m) if m.contains("rejected the API key")));
    assert!(matches!(err(&chat, e("m400ctx")).await, LlmError::ContextOverflow(_)));
    assert!(matches!(err(&chat, e("m400")).await, LlmError::Http { status: 400, body } if body.contains("thought_signature")));
    let e401 = err(&chat, e("m401")).await;
    assert!(matches!(&e401, LlmError::Unauthorized(m) if m.contains("OAuth") && !m.contains(VERTEX_KEY) && m.contains("***")), "{e401:?}");
    assert!(matches!(err(&chat, e("m403")).await, LlmError::Http { status: 403, body } if body.contains("refused") && !body.contains("123456789012")));
    let e404 = err(&chat, e("m404")).await;
    assert!(
        matches!(&e404, LlmError::Http { status: 404, body } if body.contains("Model `m404` is not available to this key") && body.contains("gemini-3.1-flash-image") && !body.contains("123456789012")),
        "{e404:?}"
    );
    assert!(matches!(err(&chat, e("m429")).await, LlmError::RateLimited { retry_after_ms: Some(13_000), .. }));
    assert!(matches!(err(&chat, e("m500")).await, LlmError::Http { status: 500, .. }));
    assert!(matches!(err(&chat, e("../evil?x=1")).await, LlmError::Other(m) if m.contains("not a Gemini model id")));

    // The other Google provider's key: the error says where it belongs.
    let ctx = ErrCtx { slug: "google-ai-studio", name: "Google AI Studio", model: "m", vertex_key: true };
    assert!(matches!(map_http_error(401, None, "{}", &ctx), LlmError::Unauthorized(m) if m.contains("google-vertex")));
}

#[tokio::test]
async fn vertex_lists_its_curated_models_and_ai_studio_pages_through_its_own() {
    let chat = GeminiChat::new(row("google-vertex", "https://unused.test", None), auth_with_key("google-vertex", VERTEX_KEY));
    let list = chat.models().await.unwrap();
    assert_eq!(list.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), VERTEX_EXPRESS_MODELS);
    let img = list.iter().find(|m| m.id == "gemini-3.1-flash-image").unwrap();
    assert!(img.caps.output_modalities.iter().any(|m| m == "image") && img.caps.tools == Some(false), "{:?}", img.caps);
    let text = list.iter().find(|m| m.id == "gemini-3.5-flash").unwrap();
    assert_eq!(text.caps.tools, Some(true));
    assert!(text.caps.reasoning.supported && text.context_window > 100_000);

    let (url, seen) = serve(|r| {
        if r.path.contains("pageToken=p2") {
            (200, "application/json", json!({"models":[{"name":"models/gemini-3.5-flash","displayName":"Gemini 3.5 Flash","inputTokenLimit":1048576,"outputTokenLimit":65536,"supportedGenerationMethods":["generateContent","countTokens"]}]}).to_string())
        } else {
            (
                200,
                "application/json",
                json!({"models":[
                    {"name":"models/gemini-2.5-flash-image","supportedGenerationMethods":["generateContent"]},
                    {"name":"models/text-embedding-004","supportedGenerationMethods":["embedContent"]},
                    {"name":"models/gemini-x-predict-only","supportedGenerationMethods":["predict"]}
                ],"nextPageToken":"p2"})
                .to_string(),
            )
        }
    })
    .await;
    let chat = GeminiChat::new(row("google-ai-studio", &url, Some("/models")), auth_with_key("google-ai-studio", STUDIO_KEY));
    let list = chat.models().await.unwrap();
    assert_eq!(list.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["gemini-2.5-flash-image", "gemini-3.5-flash"]);
    assert_eq!(list[1].display_name, "Gemini 3.5 Flash");
    assert_eq!(list[1].caps.max_output, Some(65536));
    assert_eq!(list[0].caps.tools, Some(false));
    let paths: Vec<String> = seen.lock().unwrap().iter().map(|s| s.path.clone()).collect();
    assert_eq!(paths, ["/models?pageSize=1000", "/models?pageSize=1000&pageToken=p2"]);
    assert_eq!(seen.lock().unwrap()[0].headers.get("x-goog-api-key").map(String::as_str), Some(STUDIO_KEY));
}

#[test]
fn thinking_follows_the_generation_and_the_caps() {
    let f = |id: &str| facts_for(row("google-vertex", "https://x.test", None), id);
    // Gemini 3: a level, never off.
    assert_eq!(thinking_config(&f("gemini-3.5-flash"), Some("xhigh"), None), Some(json!({"thinkingLevel":"HIGH","includeThoughts":true})));
    assert_eq!(thinking_config(&f("gemini-3.5-flash"), Some("none"), None), Some(json!({"includeThoughts":true})));
    assert_eq!(thinking_config(&f("gemini-3.8-flash"), None, None), Some(json!({"includeThoughts":true})));
    // 2.5 (not in the catalog): a budget, and 0 to switch it off.
    assert_eq!(thinking_config(&f("gemini-2.5-flash"), Some("low"), None), Some(json!({"thinkingBudget":2048,"includeThoughts":true})));
    assert_eq!(thinking_config(&f("gemini-2.5-flash"), Some("high"), Some(4000)), Some(json!({"thinkingBudget":2000,"includeThoughts":true})));
    assert_eq!(thinking_config(&f("gemini-2.5-flash"), Some("none"), None), Some(json!({"thinkingBudget":0})));
    // Image models and models that do not think: nothing.
    assert_eq!(thinking_config(&f("gemini-3.1-flash-image"), Some("high"), None), None);
    assert_eq!(thinking_config(&f("gemini-2.0-flash"), Some("high"), None), None);
    assert_eq!(generation("gemini-3-pro-image"), Some((3, 0)));
    assert_eq!(generation("gemma-3"), None);
}

#[test]
fn signatures_are_bounded_per_session_and_in_all() {
    let mut s = SigStore::default();
    for i in 0..(SIG_CALLS_PER_SESSION + 10) {
        s.record("a", vec![CallSig { id: format!("c{i}"), sig: Some("x".into()), google_id: false }], None);
    }
    assert!(s.call("a", "c0").is_none() && s.call("a", &format!("c{}", SIG_CALLS_PER_SESSION + 9)).is_some());
    for i in 0..(SIG_SESSIONS + 5) {
        s.record(&format!("s{i}"), vec![], Some((1, "sig".into())));
    }
    assert!(s.sessions.len() <= SIG_SESSIONS);
    s.record("big", vec![CallSig { id: "b".into(), sig: Some("x".repeat(SIG_MAX_BYTES + 1)), google_id: false }], None);
    assert!(s.call("big", "b").is_none(), "an oversized signature is not kept");
}

// ── input files ──

const PDF: &[u8] = b"%PDF-1.7\n1 0 obj << >> endobj\n%%EOF";
const WAV: &[u8] = b"RIFF\x24\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0";

fn file(mime: &str, name: &str, bytes: &[u8]) -> Content { Content::Media(MediaInput::new(mime, name, bytes)) }

fn inline(mime: &str, bytes: &[u8]) -> Value { json!({"inlineData": {"mimeType": mime, "data": base64::engine::general_purpose::STANDARD.encode(bytes)}}) }

fn body_for(model: &str, turns: Vec<Turn>) -> Value { build_body(&req(model, turns), &facts_for(row("google-vertex", "https://x.test", None), model), &SigStore::default()) }

fn user(content: Vec<Content>) -> Turn { Turn { role: Role::User, content } }

fn calls(ids: &[&str]) -> Turn { Turn { role: Role::Assistant, content: ids.iter().map(|id| Content::ToolCall { call_id: (*id).into(), name: "read_file".into(), arguments: "{}".into() }).collect() } }

fn result(id: &str, out: &str, is_error: bool) -> Content { Content::ToolResult { call_id: id.into(), output: out.into(), is_error } }

#[test]
fn input_files_become_inline_data_parts_where_they_stand() {
    let b = body_for(
        "gemini-3.5-flash",
        vec![user(vec![
            Content::Text { text: "What is in these?".into() },
            file("image/png", "shot.png", &png()),
            file("application/pdf", "spec.pdf", PDF),
            file("audio/x-wav", "memo.wav", WAV),
            file("application/octet-stream", "memo2", WAV),
            file("text/markdown; charset=utf-8", "notes.md", b"# Notes"),
        ])],
    );
    assert_eq!(
        b["contents"],
        json!([{"role": "user", "parts": [
            {"text": "What is in these?"},
            inline("image/png", &png()),
            inline("application/pdf", PDF),
            inline("audio/wav", WAV),
            inline("audio/wav", WAV),
            inline("text/plain", b"# Notes")
        ]}])
    );
    // A text-only request is what it was before files existed.
    let b = body_for("gemini-3.5-flash", vec![Turn::user("hi")]);
    assert_eq!(b["contents"], json!([{"role": "user", "parts": [{"text": "hi"}]}]));
}

#[test]
fn files_gemini_refuses_become_notes() {
    let gif = b"GIF89a\x01\0\x01\0made-up";
    let b = body_for(
        "gemini-3.5-flash",
        vec![
            user(vec![
                file("image/gif", "anim.gif", gif),
                file("image/png", "really-a-gif.png", gif),
                file("image/png", "not-an-image.png", b"hello"),
                file("application/zip", "src.zip", b"PK\x03\x04"),
                file("", "", b"\x00\x01"),
                file("image/png", "empty.png", b""),
                file("text/plain", "latin1.txt", b"caf\xe9"),
                file("application/pdf", "huge.pdf", &[PDF, &vec![b' '; INLINE_FILE_CAP]].concat()),
            ]),
            Turn::assistant("ok"),
            Turn { role: Role::Assistant, content: vec![file("image/png", "mine.png", &png())] },
        ],
    );
    let parts: Vec<&str> = b["contents"][0]["parts"].as_array().unwrap().iter().map(|p| p["text"].as_str().unwrap_or("<file>")).collect();
    assert_eq!(
        parts,
        [
            "[anim.gif left out: Gemini does not take image/gif files]",
            "[really-a-gif.png left out: Gemini does not take image/gif files]",
            "[not-an-image.png left out: its bytes are not the image its type says]",
            "[src.zip left out: Gemini does not take application/zip files]",
            "[a file left out: Gemini does not take files without a type]",
            "[empty.png left out: the file is empty]",
            "[latin1.txt left out: it is not UTF-8 text]",
            "[huge.pdf left out: 15 MB is over the 15 MB one inline file may have]",
        ]
    );
    assert!(!b["contents"].to_string().contains("inlineData"), "files in a model turn are never sent");
}

#[test]
fn files_a_tool_returned_follow_all_the_function_responses_of_the_turn() {
    let b = body_for(
        "gemini-3.5-flash",
        vec![
            Turn::user("look"),
            calls(&["a", "b", "c"]),
            user(vec![
                Content::Text { text: "and mine".into() },
                file("audio/wav", "mine.wav", WAV),
                result("a", "shot.png, shown below", false),
                file("image/png", "shot.png", &png()),
                result("b", "", false),
                file("application/pdf", "", PDF),
                file("image/gif", "anim.gif", b"GIF89a"),
                result("c", "could not render", true),
                file("image/png", "broken.png", &png()),
            ]),
        ],
    );
    let parts = b["contents"][2]["parts"].as_array().unwrap();
    let fr: Vec<&str> = parts.iter().take(3).map(|p| p["functionResponse"]["name"].as_str().unwrap()).collect();
    assert_eq!(fr, ["read_file"; 3], "{parts:?}");
    assert_eq!(parts[2]["functionResponse"]["response"], json!({"error": "could not render"}));
    assert_eq!(
        parts[3..].to_vec(),
        vec![
            json!({"text": "[shot.png, returned by read_file]"}),
            inline("image/png", &png()),
            json!({"text": "[a application/pdf file, returned by read_file]"}),
            inline("application/pdf", PDF),
            json!({"text": "[anim.gif left out: Gemini does not take image/gif files]"}),
            json!({"text": "[broken.png, returned by read_file]"}),
            inline("image/png", &png()),
            json!({"text": "and mine"}),
            inline("audio/wav", WAV),
        ]
    );
    // A turn of results alone ends with their files.
    let b = body_for("gemini-3.5-flash", vec![Turn::user("look"), calls(&["a"]), user(vec![result("a", "ok", false), file("image/png", "shot.png", &png())])]);
    let parts = b["contents"][2]["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 3);
    assert!(parts[0].get("functionResponse").is_some() && parts[2] == inline("image/png", &png()));
    // A call left without its result still gets one, and the orphan result goes with its file.
    let b = body_for("gemini-3.5-flash", vec![Turn::user("look"), calls(&["a"]), user(vec![result("zzz", "orphan", false), file("image/png", "orphan.png", &png())])]);
    let parts = b["contents"][2]["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 1);
    assert!(parts[0]["functionResponse"]["response"]["error"].as_str().unwrap().contains("interrupted"));
}

#[test]
fn an_image_model_gets_the_images_it_is_asked_to_edit() {
    let b = body_for(
        "gemini-3.1-flash-image",
        vec![
            Turn::user("hi"),
            calls(&["c"]),
            user(vec![result("c", "the logo", false), file("image/png", "logo.png", &png()), Content::Text { text: "make it blue".into() }, file("image/png", "ref.png", &png()), file("application/pdf", "brief.pdf", PDF)]),
        ],
    );
    assert!(b.get("tools").is_none());
    assert_eq!(
        b["contents"][2]["parts"],
        json!([
            {"text": "(tool result: the logo)"},
            inline("image/png", &png()),
            {"text": "make it blue"},
            inline("image/png", &png()),
            {"text": "[brief.pdf left out: this model does not read PDFs]"}
        ])
    );
}

#[test]
fn an_answered_request_stays_apart_from_the_next_one_for_an_image_model() {
    // Two requests with no answer between them would go out as one message. The chat loop's line about the file it
    // made keeps them apart, and the only picture is the one of the newest request.
    let b = body_for(
        "gemini-3-pro-image",
        vec![Turn::user("draw horns"), Turn::assistant("[made image-1.jpg]"), user(vec![Content::Text { text: "only the kimono".into() }, file("image/png", "ref.png", &png())])],
    );
    assert_eq!(
        b["contents"],
        json!([
            {"role": "user", "parts": [{"text": "draw horns"}]},
            {"role": "model", "parts": [{"text": "[made image-1.jpg]", "thoughtSignature": PLACEHOLDER_SIGNATURE}]},
            {"role": "user", "parts": [{"text": "only the kimono"}, inline("image/png", &png())]},
        ])
    );
}

#[test]
fn a_request_carries_the_newest_files_within_the_limits() {
    let n = MAX_INPUT_MEDIA_PER_REQUEST + 1;
    let mut turns = Vec::new();
    for i in 0..n {
        turns.push(user(vec![file("image/png", &format!("f{i}.png"), &png())]));
        turns.push(Turn::assistant("seen"));
    }
    let b = body_for("gemini-3.5-flash", turns);
    assert_eq!(b.to_string().matches("inlineData").count(), MAX_INPUT_MEDIA_PER_REQUEST);
    assert_eq!(b["contents"][0]["parts"][0]["text"], "[f0.png left out: too many files in one request; read it again if you still need it]");
    assert!(b["contents"][2]["parts"][0].get("inlineData").is_some());
}

#[test]
fn vision_and_the_input_list_always_agree() {
    let f = |id: &str| facts_for(row("google-vertex", "https://x.test", None), id).caps;
    let sees = |c: &ModelCaps| c.input_modalities.iter().any(|m| m == "image");
    for id in ["gemini-3.5-flash", "gemini-3.1-flash-image", "gemini-9.9-flash-unknown", "gemini-9.9-flash-image", "gemma-3", "gemini-1.0-pro"] {
        let c = f(id);
        assert_eq!(c.vision, sees(&c), "{id}: {c:?}");
    }
    let c = f("gemini-9.9-flash-unknown");
    assert!(c.vision);
    assert_eq!(c.input_modalities, ["text", "image", "file", "audio"]);
    let c = f("gemini-9.9-flash-image");
    assert!(c.vision && c.tools == Some(false));
    assert_eq!(c.input_modalities, ["text", "image"]);
    assert_eq!(f("gemma-3").input_modalities, ["text", "image"]);
    // An image model reads images even when its row says it does not.
    let mut caps = ModelCaps { input_modalities: vec!["text".into()], ..Default::default() };
    finish_caps(&mut caps, true, "gemini-3.1-flash-image");
    assert!(caps.vision && sees(&caps));
    // A text model whose row says "text" only stays blind, and says so twice.
    let mut caps = ModelCaps { input_modalities: vec!["text".into()], ..Default::default() };
    finish_caps(&mut caps, false, "gemini-3.5-flash");
    assert!(!caps.vision && !sees(&caps));
    // A `vision` flag with no image in the list gets the list fixed.
    let mut caps = ModelCaps { vision: true, input_modalities: vec!["text".into()], ..Default::default() };
    finish_caps(&mut caps, false, "gemini-3.5-flash");
    assert!(sees(&caps));
    // The listed models too.
    for m in VERTEX_EXPRESS_MODELS {
        let info = model_info(row("google-vertex", "https://x.test", None), m, None);
        assert_eq!(info.caps.vision, sees(&info.caps), "{m}");
    }
    let info = model_info(row("google-ai-studio", "https://x.test", Some("/models")), "gemini-2.5-flash-image", Some(&json!({"name": "models/gemini-2.5-flash-image"})));
    assert!(info.caps.vision && sees(&info.caps));
}

#[test]
fn model_ids_cannot_change_the_url() {
    assert_eq!(clean_model_id("models/gemini-3.5-flash").as_deref(), Some("gemini-3.5-flash"));
    assert_eq!(clean_model_id("google/gemini-3.5-flash").as_deref(), Some("gemini-3.5-flash"));
    for bad in ["", "../x", "a?b", "a/b", "a:streamGenerateContent", "a b", "a#b"] {
        assert!(clean_model_id(bad).is_none(), "{bad}");
    }
    assert_eq!(mask_project("projects/123/locations/x projects/abc"), "projects/…/locations/x projects/abc");
}

/// Live calls with the owner's key, read by Malachite's own shell-file scan (never printed). Run by hand:
/// `MLC_HOME=$(mktemp -d) cargo test -p mlc-providers gemini::tests::live -- --ignored --nocapture`
/// (`MLC_LIVE_ONLY_IMAGE=1`: the image call alone; `MLC_LIVE_SKIP_IMAGE=1`: the text calls alone).
#[tokio::test]
#[ignore = "calls Vertex AI with the owner's key"]
async fn live_vertex_tool_round_trip_and_one_image() {
    let auth = AuthManager::new(vec![], Arc::new(MemoryTokenStore::new()));
    auth.set_shell_home(std::env::var_os("HOME").map(std::path::PathBuf::from));
    auth.set_process_env_keys(false);
    let entry = mlc_protocol::providers::find("google-vertex").expect("catalog row");
    let chat = GeminiChat::new(entry, auth);
    let model = std::env::var("MLC_LIVE_TEXT_MODEL").unwrap_or_else(|_| "gemini-3.5-flash".into());
    let only_image = std::env::var_os("MLC_LIVE_ONLY_IMAGE").is_some();

    // 1. A tool call (with a thought signature), 2. its result back.
    if !only_image {
        live_text_round_trip(&chat, &model).await;
    }

    // 3. One image, with a system prompt as long as an agent's.
    if std::env::var_os("MLC_LIVE_SKIP_IMAGE").is_some() {
        return;
    }
    let mut r = req("gemini-3.1-flash-image", vec![Turn::user("Make a small flat illustration of a pineapple cake on a white plate.")]);
    r.system = "You are an image agent in a multi-agent coding harness. ".repeat(80);
    let evs: Vec<_> = chat.stream(r).await.unwrap_or_else(|e| panic!("image call failed: {e}")).collect().await;
    for e in &evs {
        match e {
            Ok(ChatEvent::Media { mime, name, data }) => println!("image: {mime} {name:?} {} bytes", data.len()),
            Ok(ChatEvent::TextDelta { text }) => println!("text: {}", truncate_chars(text, 200)),
            Ok(ChatEvent::Done { stop }) => println!("done: {stop:?}"),
            Ok(ChatEvent::Usage(u)) => println!("usage: {u:?}"),
            Err(e) => println!("error: {e}"),
            _ => {}
        }
    }
    assert!(evs.iter().any(|e| matches!(e, Ok(ChatEvent::Media { .. }))), "no image");
}

/// 1. A tool call (with a thought signature), 2. its result back.
async fn live_text_round_trip(chat: &GeminiChat, model: &str) {
    let mut r = req(model, vec![Turn::user("Use the read_file tool to read notes.txt, then tell me its first word.")]);
    r.reasoning_effort = Some("low".into());
    let evs = match chat.stream(r.clone()).await {
        Ok(s) => s.collect::<Vec<_>>().await,
        Err(e) => panic!("text call 1 failed: {e}"),
    };
    let calls: Vec<(String, String, String)> = evs.iter().filter_map(|e| if let Ok(ChatEvent::ToolCall { call_id, name, arguments }) = e { Some((call_id.clone(), name.clone(), arguments.clone())) } else { None }).collect();
    let reasoning = evs.iter().filter(|e| matches!(e, Ok(ChatEvent::ReasoningDelta { .. }))).count();
    let sig_kept = calls.first().is_some_and(|(id, _, _)| chat.sigs.lock().unwrap().call("s1", id).is_some_and(|c| c.sig.is_some()));
    println!("call 1: {} events, {} tool calls {:?}, {reasoning} reasoning deltas, signature kept: {sig_kept}, usage {:?}", evs.len(), calls.len(), calls.iter().map(|c| (&c.1, &c.2)).collect::<Vec<_>>(), evs.iter().find(|e| matches!(e, Ok(ChatEvent::Usage(_)))));
    assert!(!calls.is_empty(), "{evs:?}");
    r.turns.push(Turn { role: Role::Assistant, content: calls.iter().map(|(id, name, args)| Content::ToolCall { call_id: id.clone(), name: name.clone(), arguments: args.clone() }).collect() });
    // Vertex AI Express answered the second call with 429 when it came at once: `MLC_LIVE_PAUSE=<seconds>` waits.
    if let Some(secs) = std::env::var("MLC_LIVE_PAUSE").ok().and_then(|v| v.parse().ok()) {
        tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
    }
    r.turns.push(Turn { role: Role::User, content: calls.iter().map(|(id, _, _)| Content::ToolResult { call_id: id.clone(), output: "Pineapple cake recipe: flour, sugar, eggs.".into(), is_error: false }).collect() });
    let evs: Vec<_> = chat.stream(r).await.unwrap_or_else(|e| panic!("text call 2 failed: {e}")).collect().await;
    let text: String = evs.iter().filter_map(|e| if let Ok(ChatEvent::TextDelta { text }) = e { Some(text.as_str()) } else { None }).collect();
    println!("call 2: {} events, answer {:?}, last {:?}", evs.len(), truncate_chars(&text, 200), evs.last());
    assert!(text.to_lowercase().contains("pineapple"), "{evs:?}");
}
