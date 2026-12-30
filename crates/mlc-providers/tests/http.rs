//! End-to-end against a fake local HTTP server (127.0.0.1, no internet):
//! headers, auth, 401 → refresh → retry, error mapping, SSE body.

use futures::StreamExt;
use mlc_auth::{AuthManager, MemoryTokenStore, ProviderAuthConfig, TokenSet};
use mlc_llm::{ChatBackend, ChatEvent, ChatRequest, LlmError, StopReason, Turn};
use mlc_protocol::ProviderId;
use mlc_providers::{OpenAiChat, OpenAiCompatChat};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone, Debug)]
struct Req {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

/// (status, content-type, body)
type Handler = Arc<dyn Fn(&Req, usize) -> (u16, &'static str, String) + Send + Sync>;

async fn read_req(sock: &mut TcpStream) -> Option<Req> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let end = loop {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..end]).to_string();
    let mut lines = head.lines();
    let mut first = lines.next()?.split_whitespace();
    let (method, path) = (first.next()?.to_string(), first.next()?.to_string());
    let headers: HashMap<String, String> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
    let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    while buf.len() < end + len {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Some(Req { method, path, headers, body: String::from_utf8_lossy(&buf[end..]).to_string() })
}

async fn serve(handler: Handler) -> (String, Arc<Mutex<Vec<Req>>>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s2 = seen.clone();
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = l.accept().await.unwrap();
            let (seen, handler) = (s2.clone(), handler.clone());
            tokio::spawn(async move {
                let Some(req) = read_req(&mut sock).await else { return };
                let n = {
                    let mut s = seen.lock().unwrap();
                    s.push(req.clone());
                    s.iter().filter(|r| r.path == req.path).count()
                };
                let (status, ctype, body) = handler(&req, n);
                let resp = format!("HTTP/1.1 {status} X\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    (url, seen)
}

fn req(model: &str) -> ChatRequest {
    ChatRequest {
        model: model.into(),
        system: "sys".into(),
        turns: vec![Turn::user("hi")],
        tools: vec![],
        reasoning_effort: Some("low".into()),
        max_output_tokens: None,
        session_key: Some("s-1".into()),
        extras: Default::default(),
    }
}

const RESPONSES_OK: &str = "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"item_id\":\"m\",\"delta\":\"Hi!\"}\n\n\
event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\n";

#[tokio::test]
async fn openai_401_refreshes_and_retries() {
    let (url, seen) = serve(Arc::new(|r: &Req, n: usize| match r.path.as_str() {
        "/oauth/token" => (200, "application/json", r#"{"access_token":"fresh","expires_in":3600}"#.to_string()),
        "/codex/responses" if n == 1 => (401, "application/json", r#"{"detail":"token expired"}"#.to_string()),
        "/codex/responses" => (200, "text/event-stream", RESPONSES_OK.to_string()),
        "/wham/usage" => (200, "application/json", r#"{"rate_limit":{"allowed":true,"primary_window":{"used_percent":7,"limit_window_seconds":604800}}}"#.to_string()),
        _ => (404, "text/plain", String::new()),
    }))
    .await;
    let mut oauth = mlc_auth::openai_config();
    oauth.token_url = format!("{url}/oauth/token");
    let auth = AuthManager::with_options(
        vec![ProviderAuthConfig { provider: ProviderId::OpenAi, oauth: Some(oauth), api_key_env: None }],
        Arc::new(MemoryTokenStore::new()),
        reqwest::Client::new(),
        120_000,
    );
    auth.store_tokens(
        &ProviderId::OpenAi,
        TokenSet {
            access_token: "stale".into(),
            refresh_token: Some("rt".into()),
            expires_at_ms: Some(mlc_protocol::now_ms() + 3_600_000),
            account_id: Some("acc-7".into()),
            ..Default::default()
        },
    )
    .unwrap();
    let chat = OpenAiChat::new(auth.clone()).with_base_url(format!("{url}/codex"));
    let used = chat.usage().await.unwrap().expect("signed in: the windows");
    assert_eq!((used.windows()[0].label.as_str(), used.windows()[0].used_pct), ("weekly", Some(7.0)));
    assert_eq!(seen.lock().unwrap().iter().find(|r| r.path == "/wham/usage").map(|r| r.headers["chatgpt-account-id"].clone()).as_deref(), Some("acc-7"));
    let evs: Vec<_> = chat.stream(req("gpt-5.5")).await.unwrap().collect().await;
    let evs: Vec<ChatEvent> = evs.into_iter().map(Result::unwrap).collect();
    assert_eq!(evs.first(), Some(&ChatEvent::TextDelta { text: "Hi!".into() }));
    assert_eq!(evs.last(), Some(&ChatEvent::Done { stop: StopReason::EndTurn }));

    let seen = seen.lock().unwrap().clone();
    let calls: Vec<&Req> = seen.iter().filter(|r| r.path == "/codex/responses").collect();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].headers["authorization"], "Bearer stale");
    let h = &calls[1].headers;
    assert_eq!(calls[1].method, "POST");
    assert_eq!(h["authorization"], "Bearer fresh");
    assert_eq!(h["chatgpt-account-id"], "acc-7");
    assert_eq!(h["originator"], "codex_cli_rs");
    assert_eq!(h["openai-beta"], "responses=experimental");
    assert_eq!(h["session_id"], "s-1");
    assert_eq!(h["accept"], "text/event-stream");
    let body: serde_json::Value = serde_json::from_str(&calls[1].body).unwrap();
    assert_eq!(body["model"], "gpt-5.5");
    assert_eq!(body["input"][0]["role"], "developer");
    let refresh: serde_json::Value = serde_json::from_str(&seen.iter().find(|r| r.path == "/oauth/token").unwrap().body).unwrap();
    assert_eq!(refresh["refresh_token"], "rt");
    assert_eq!(auth.access_token(&ProviderId::OpenAi).await.unwrap(), "fresh");
}

#[tokio::test]
async fn openai_http_errors_and_signed_out() {
    let (url, _) = serve(Arc::new(|_: &Req, _| (429, "application/json", r#"{"error":{"type":"usage_limit_reached","message":"limit hit","resets_in_seconds":60}}"#.to_string()))).await;
    let auth = AuthManager::with_options(vec![ProviderAuthConfig::openai()], Arc::new(MemoryTokenStore::new()), reqwest::Client::new(), 120_000);
    let chat = OpenAiChat::new(auth.clone()).with_base_url(format!("{url}/codex"));
    assert!(matches!(chat.stream(req("gpt-5.5")).await.err(), Some(LlmError::Unauthorized(_))));
    assert!(matches!(chat.usage().await, Ok(None)), "signed out: nothing is asked");
    auth.store_tokens(&ProviderId::OpenAi, TokenSet { access_token: "t".into(), ..Default::default() }).unwrap();
    match chat.stream(req("gpt-5.5")).await.err() {
        Some(LlmError::RateLimited { message, retry_after_ms }) => {
            assert_eq!(message, "limit hit");
            assert_eq!(retry_after_ms, Some(60_000));
        }
        other => panic!("{other:?}"),
    }
    assert!(!chat.models().await.unwrap().is_empty());
}

/// An endless error page is cut, and the token a server repeats in it never reaches the room.
#[tokio::test]
async fn an_error_body_is_cut_and_shows_no_token() {
    let (url, _) = serve(Arc::new(|_: &Req, _| (400, "text/plain", format!("bad key secret-token-1 {}", "x".repeat(3_000_000))))).await;
    let auth = AuthManager::with_options(vec![ProviderAuthConfig::openai(), ProviderAuthConfig::xai()], Arc::new(MemoryTokenStore::new()), reqwest::Client::new(), 120_000);
    auth.store_tokens(&ProviderId::OpenAi, TokenSet { access_token: "secret-token-1".into(), ..Default::default() }).unwrap();
    auth.set_api_key(&ProviderId::Xai, "secret-token-1").unwrap();
    let openai = OpenAiChat::new(auth.clone()).with_base_url(format!("{url}/codex")).stream(req("gpt-5.5")).await.err();
    let xai = OpenAiCompatChat::new(ProviderId::Xai, format!("{url}/v1"), auth).stream(req("grok-4.7")).await.err();
    for e in [openai, xai] {
        let e = e.expect("refused").to_string();
        assert!(e.contains("bad key ***") && !e.contains("secret-token"), "{}", &e[..e.len().min(200)]);
        assert!(e.len() < 100_000, "{} bytes", e.len());
    }
}

#[tokio::test]
async fn compat_stream_and_models() {
    let (url, seen) = serve(Arc::new(|r: &Req, _| match r.path.as_str() {
        "/v1/chat/completions" => (
            200,
            "text/event-stream",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"yo\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_string(),
        ),
        "/v1/models" => (200, "application/json", r#"{"data":[{"id":"grok-new"},{"id":"grok-4.7"}]}"#.to_string()),
        _ => (404, "text/plain", String::new()),
    }))
    .await;
    let auth = AuthManager::with_options(vec![ProviderAuthConfig::xai()], Arc::new(MemoryTokenStore::new()), reqwest::Client::new(), 120_000);
    auth.set_api_key(&ProviderId::Xai, "xai-key").unwrap();
    let chat = OpenAiCompatChat::new(ProviderId::Xai, format!("{url}/v1"), auth).with_models(mlc_providers::models::xai_models());
    let evs: Vec<ChatEvent> = chat.stream(req("grok-4.7")).await.unwrap().map(Result::unwrap).collect().await;
    assert_eq!(evs, vec![ChatEvent::TextDelta { text: "yo".into() }, ChatEvent::Done { stop: StopReason::EndTurn }]);
    let models = chat.models().await.unwrap();
    assert_eq!(models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["grok-4.7", "grok-new"]);
    assert_eq!(models[0].context_window, 500_000);
    let seen = seen.lock().unwrap();
    let c = seen.iter().find(|r| r.path == "/v1/chat/completions").unwrap();
    assert_eq!(c.headers["authorization"], "Bearer xai-key");
    let body: serde_json::Value = serde_json::from_str(&c.body).unwrap();
    assert_eq!(body["messages"][0]["role"], "system");
    assert!(body.get("reasoning_effort").is_none());
}

#[tokio::test]
async fn a_gateway_listing_gives_names_context_vision_prices_and_image_output() {
    // A Vercel AI Gateway style `/models`: typed entries, modalities, tags and per-token prices.
    let listing = r#"{"data":[
        {"id":"google/gemini-nano-banana-3","name":"Gemini Nano Banana 3","context_window":131072,"max_tokens":65536,"type":"language",
         "tags":["image-generation","reasoning","vision"],"modalities":{"input":["text","image"],"output":["text","image"]},
         "supported_parameters":["max_tokens","reasoning"],"pricing":{"input":"0.0000015","output":"0.0000075"}},
        {"id":"anthropic/claude-opus-5","name":"Claude Opus 5","context_window":1000000,"type":"language","tags":["tool-use","vision"],
         "modalities":{"input":["text","image","pdf"],"output":["text"]},"supported_parameters":["tools"]},
        {"id":"openai/text-embedding-3","type":"embedding"},
        {"api":"chat","id":"rq/banana","context_window":131072,"max_output_tokens":65536,"supports_vision":true,"supports_image_generation":true,
         "supports_tool_calling":false,"supports_reasoning":true,"input_price":1.5e-06,"output_price":7.5e-06,"pricing":[{"input_price":1.5e-06}]},
        {"api":"embeddings","id":"rq/embed"}
    ]}"#;
    let (url, seen) = serve(Arc::new(move |r: &Req, _| match r.path.as_str() {
        // Asked for one whole answer (an image writer): JSON with the image in `message.images`, as Requesty answers.
        "/v1/chat/completions" if r.body.contains("\"stream\":false") => (200, "application/json", format!(
            r#"{{"choices":[{{"index":0,"message":{{"role":"assistant","content":"Here.","images":[{{"type":"image_url","image_url":{{"url":"data:image/png;base64,{}"}}}}]}},"finish_reason":"stop"}}],"usage":{{"prompt_tokens":5,"completion_tokens":7}}}}"#,
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b"\x89PNG\r\n\x1a\nfake")
        )),
        "/v1/chat/completions" => (200, "text/event-stream", "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_string()),
        "/v1/models" => (200, "application/json", listing.to_string()),
        _ => (404, "text/plain", String::new()),
    }))
    .await;
    let gw = ProviderId::Custom("gw".into());
    let auth = AuthManager::with_options(vec![ProviderAuthConfig::api_key_only(gw.clone(), None)], Arc::new(MemoryTokenStore::new()), reqwest::Client::new(), 120_000);
    auth.set_api_key(&gw, "gw-key").unwrap();
    let chat = OpenAiCompatChat::new(gw, format!("{url}/v1"), auth);
    let models = chat.models().await.unwrap();
    assert_eq!(models.len(), 3, "no embedding model: {models:?}");
    // A Requesty-style entry: flags and flat prices.
    let rq = models.iter().find(|m| m.id == "rq/banana").unwrap();
    assert!(rq.caps.vision && rq.supports_reasoning);
    assert_eq!((rq.caps.tools, rq.caps.max_output), (Some(false), Some(65_536)));
    assert_eq!(rq.caps.output_modalities, ["text", "image"]);
    assert_eq!(rq.caps.price.as_ref().and_then(|p| p.output), Some(7.5));
    let nb = &models[0];
    assert_eq!((nb.display_name.as_str(), nb.context_window, nb.caps.max_output), ("Gemini Nano Banana 3", 131_072, Some(65_536)));
    assert!(nb.caps.vision && nb.supports_reasoning);
    assert_eq!(nb.caps.output_modalities, ["text", "image"]);
    assert_eq!(nb.caps.tools, Some(false));
    assert_eq!(nb.caps.price.as_ref().and_then(|p| p.input), Some(1.5));
    assert_eq!(models[1].caps.tools, Some(true));

    // An image writer is asked for images; a text model is not.
    for (model, wants) in [("google/gemini-nano-banana-3", true), ("anthropic/claude-opus-5", false)] {
        let evs: Vec<ChatEvent> = chat.stream(req(model)).await.unwrap().map(Result::unwrap).collect().await;
        if wants {
            assert!(evs.iter().any(|e| matches!(e, ChatEvent::Media { mime, data, .. } if mime == "image/png" && data.starts_with(b"\x89PNG"))), "{evs:?}");
            assert!(evs.contains(&ChatEvent::TextDelta { text: "Here.".into() }), "{evs:?}");
        }
        let seen = seen.lock().unwrap();
        let body: serde_json::Value = serde_json::from_str(&seen.iter().rev().find(|r| r.path == "/v1/chat/completions").unwrap().body).unwrap();
        assert_eq!(body.get("modalities").is_some(), wants, "{model}: {body}");
    }
}

#[test]
fn registry_lists_openai_xai_and_openrouter() {
    let auth = AuthManager::with_options(vec![ProviderAuthConfig::openai(), ProviderAuthConfig::xai()], Arc::new(MemoryTokenStore::new()), reqwest::Client::new(), 120_000);
    let ids: Vec<ProviderId> = mlc_providers::registry(&auth).iter().map(|b| b.provider()).collect();
    assert_eq!(ids, [ProviderId::OpenAi, ProviderId::Xai, ProviderId::OpenRouter]);
    let custom = mlc_providers::CustomProviderConfig {
        name: "local".into(),
        base_url: "http://127.0.0.1:1/v1".into(),
        api_key_env: Some("MLC_TEST_LOCAL_KEY".into()),
        models: vec!["llama".into()],
        send_reasoning_effort: false,
    };
    let all = mlc_providers::registry_with_custom(&auth, &[custom]);
    assert_eq!(all.len(), 4);
    assert_eq!(all[3].provider(), ProviderId::Custom("local".into()));
    assert!(auth.config(&ProviderId::Custom("local".into())).is_some());
}
