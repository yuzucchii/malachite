//! `OpenAiCompatChat`: generic `/chat/completions` streaming (xAI, custom endpoints).

use crate::errors;
use crate::media_out::MediaCollector;
use crate::models;
use crate::sse::{EventMapper, STREAM_IDLE_TIMEOUT, SseEvent, event_stream};
use futures::stream::BoxStream;
use mlc_auth::{AuthManager, Credential, consts};
use mlc_llm::{ChatBackend, ChatEvent, ChatRequest, Content, LlmError, LlmResult, Role, StopReason, Usage};
use mlc_protocol::{ModelInfo, ProviderId, ReasoningCaps};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;

#[derive(Clone)]
pub struct OpenAiCompatChat {
    provider: ProviderId,
    auth: AuthManager,
    http: reqwest::Client,
    base_url: String,
    models: Vec<ModelInfo>,
    send_reasoning_effort: bool,
    /// Send the level resolved against the model's own capabilities (xAI), instead of the raw request.
    effort_from_caps: bool,
    extra_headers: Vec<(String, String)>,
    fetch_models: bool,
    idle_timeout: Duration,
}

impl OpenAiCompatChat {
    /// `base_url` is the API root that contains `/chat/completions` (e.g. `https://api.x.ai/v1`).
    /// The bearer comes from `auth.credential(provider)` (OAuth token, stored key or env key).
    pub fn new(provider: ProviderId, base_url: impl Into<String>, auth: AuthManager) -> Self {
        Self {
            provider,
            auth,
            http: crate::http_client(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            models: vec![],
            send_reasoning_effort: false,
            effort_from_caps: false,
            extra_headers: vec![],
            fetch_models: true,
            idle_timeout: STREAM_IDLE_TIMEOUT,
        }
    }

    /// xAI at `https://api.x.ai/v1` with the built-in model table.
    pub fn xai(auth: AuthManager) -> Self {
        let mut c = Self::new(ProviderId::Xai, consts::xai::API_BASE, auth).with_models(models::xai_models());
        // grok-4 style models reject `reasoning_effort`, so a level goes out only for models whose caps list levels.
        c.effort_from_caps = true;
        c
    }

    /// Static model list (also used when `/models` cannot be fetched).
    pub fn with_models(mut self, models: Vec<ModelInfo>) -> Self {
        self.models = models;
        self
    }

    /// Send `reasoning_effort` as requested, unchecked, for models without known capabilities (off by default:
    /// some models reject the parameter). Models whose capabilities list levels get the resolved level on
    /// providers that opt in (xAI); a custom endpoint stays behind this switch.
    pub fn with_reasoning_effort(mut self, on: bool) -> Self {
        self.send_reasoning_effort = on;
        self
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }

    /// Whether `models()` queries `GET {base}/models` (default true).
    pub fn with_model_fetch(mut self, on: bool) -> Self {
        self.fetch_models = on;
        self
    }

    pub fn with_idle_timeout(mut self, d: Duration) -> Self {
        self.idle_timeout = d;
        self
    }

    pub fn base_url(&self) -> &str { &self.base_url }

    /// The request body as this backend sends it.
    fn request_body(&self, req: &ChatRequest) -> Value { build_request_body_with_effort(req, self.effort_to_send(req).as_deref()) }

    /// The `reasoning_effort` value for this request, if any.
    fn effort_to_send(&self, req: &ChatRequest) -> Option<String> {
        if self.effort_from_caps {
            let info = self.models.iter().find(|m| m.id == req.model).cloned().unwrap_or_else(|| models::lookup(&self.provider, &[], &req.model));
            if !info.caps.reasoning.efforts.is_empty() {
                return level_to_send(&info.caps.reasoning, req.reasoning_effort.as_deref());
            }
            // A model with no listed levels would reject the parameter.
            return None;
        }
        if self.send_reasoning_effort { req.reasoning_effort.clone() } else { None }
    }

    async fn send(&self, cred: &Credential, body: &Value) -> LlmResult<reqwest::Response> {
        let mut rb = self
            .http
            .post(format!("{}/chat/completions", self.base_url))
            .bearer_auth(&cred.token)
            .header("Accept", "text/event-stream")
            .json(body);
        for (k, v) in &self.extra_headers {
            rb = rb.header(k, v);
        }
        rb.send().await.map_err(|e| LlmError::Transport(e.to_string()))
    }

    async fn fetch_model_list(&self) -> LlmResult<Vec<ModelInfo>> {
        let cred = self.auth.credential(&self.provider).await.map_err(errors::from_auth)?;
        let resp = self
            .http
            .get(format!("{}/models", self.base_url))
            .bearer_auth(&cred.token)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| LlmError::Transport(e.to_string()))?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| LlmError::Transport(e.to_string()))?;
        if !status.is_success() {
            return Err(errors::from_http(status.as_u16(), None, &crate::hosted::scrub(&text, &cred.token)));
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| LlmError::Protocol(e.to_string()))?;
        let mut out: Vec<ModelInfo> = v
            .get("data")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|m| m.get("id").and_then(Value::as_str))
                    .map(|id| self.models.iter().find(|m| m.id == id).cloned().unwrap_or_else(|| models::lookup(&self.provider, &[], id)))
                    .collect()
            })
            .unwrap_or_default();
        // Known models first, in table order.
        out.sort_by_key(|m| self.models.iter().position(|k| k.id == m.id).unwrap_or(usize::MAX));
        Ok(out)
    }
}

/// The `reasoning_effort` a model with listed levels gets: the requested level mapped onto what it accepts, `"none"`
/// when thinking was asked off and the model can be switched off, nothing when the model's own default is wanted.
pub fn level_to_send(caps: &ReasoningCaps, requested: Option<&str>) -> Option<String> {
    if !caps.supported || caps.efforts.is_empty() {
        return None;
    }
    let r = caps.resolve(requested);
    if r.enabled {
        return r.effort;
    }
    let asked = requested.map(str::trim).is_some_and(|r| !r.is_empty());
    (asked && caps.can_disable).then(|| "none".to_string())
}

/// Builds the chat/completions request body; `send_reasoning_effort` passes the request's level through as is.
pub fn build_request_body(req: &ChatRequest, send_reasoning_effort: bool) -> Value {
    build_request_body_with_effort(req, if send_reasoning_effort { req.reasoning_effort.as_deref() } else { None })
}

/// Like [`build_request_body`] with the `reasoning_effort` value already decided (see [`level_to_send`]).
pub fn build_request_body_with_effort(req: &ChatRequest, effort: Option<&str>) -> Value {
    let mut messages: Vec<Value> = Vec::new();
    if !req.system.is_empty() {
        messages.push(json!({"role":"system","content": req.system}));
    }
    for turn in &req.turns {
        match turn.role {
            Role::User => {
                // Tool results must directly follow the assistant message with the calls.
                for c in &turn.content {
                    if let Content::ToolResult { call_id, output, .. } = c {
                        messages.push(json!({"role":"tool","tool_call_id": call_id,"content": output}));
                    }
                }
                let text: Vec<&str> = turn.content.iter().filter_map(|c| if let Content::Text { text } = c { Some(text.as_str()) } else { None }).collect();
                if !text.is_empty() {
                    messages.push(json!({"role":"user","content": text.join("\n\n")}));
                }
            }
            Role::Assistant => {
                let text: String = turn.content.iter().filter_map(|c| if let Content::Text { text } = c { Some(text.as_str()) } else { None }).collect();
                let calls: Vec<Value> = turn
                    .content
                    .iter()
                    .filter_map(|c| match c {
                        Content::ToolCall { call_id, name, arguments } => {
                            Some(json!({"id": call_id,"type":"function","function":{"name": name,"arguments": arguments}}))
                        }
                        _ => None,
                    })
                    .collect();
                if text.is_empty() && calls.is_empty() {
                    // Reasoning-only turn: nothing to replay.
                } else {
                    let mut m = json!({"role":"assistant","content": if text.is_empty() { Value::Null } else { json!(text) }});
                    if !calls.is_empty() {
                        m["tool_calls"] = json!(calls);
                    }
                    messages.push(m);
                }
                // Tool results placed in an assistant turn are emitted after it.
                for c in &turn.content {
                    if let Content::ToolResult { call_id, output, .. } = c {
                        messages.push(json!({"role":"tool","tool_call_id": call_id,"content": output}));
                    }
                }
            }
        }
    }
    let mut body = json!({
        "model": req.model,
        "messages": messages,
        "stream": true,
        "stream_options": {"include_usage": true},
    });
    if !req.tools.is_empty() {
        body["tools"] = json!(
            req.tools
                .iter()
                .map(|t| json!({"type":"function","function":{"name": t.name,"description": t.description,"parameters": t.input_schema}}))
                .collect::<Vec<_>>()
        );
        body["tool_choice"] = json!("auto");
    }
    if let Some(n) = req.max_output_tokens {
        body["max_tokens"] = json!(n);
    }
    if let Some(e) = effort {
        body["reasoning_effort"] = json!(e);
    }
    body
}

#[derive(Default, Debug)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

/// SSE → [`ChatEvent`] state machine for chat/completions streams.
#[derive(Default, Debug)]
pub struct ChatCompletionsMapper {
    calls: BTreeMap<u64, PartialCall>,
    finish_reason: Option<String>,
    usage: Option<Usage>,
    done: bool,
    /// Images and audio the model produced (docs/specs/skills.md section 11.3).
    media: MediaCollector,
}

impl ChatCompletionsMapper {
    pub fn new() -> Self { Self::default() }

    fn finalize(&mut self, out: &mut Vec<LlmResult<ChatEvent>>) {
        let has_calls = !self.calls.is_empty();
        for (i, c) in std::mem::take(&mut self.calls) {
            let call_id = if c.id.is_empty() { format!("call_{i}") } else { c.id };
            let arguments = if c.arguments.trim().is_empty() { "{}".to_string() } else { c.arguments };
            out.push(Ok(ChatEvent::ToolCall { call_id, name: c.name, arguments }));
        }
        // Media comes before Usage and Done; the audio clip is complete only now.
        self.media.finish(out);
        if let Some(u) = self.usage.take() {
            out.push(Ok(ChatEvent::Usage(u)));
        }
        let stop = match self.finish_reason.as_deref() {
            _ if has_calls => StopReason::ToolUse,
            Some("stop") | Some("end_turn") | None => StopReason::EndTurn,
            Some("length") => StopReason::MaxTokens,
            Some("tool_calls") | Some("function_call") => StopReason::ToolUse,
            Some(_) => StopReason::Other,
        };
        out.push(Ok(ChatEvent::Done { stop }));
        self.done = true;
    }
}

impl EventMapper for ChatCompletionsMapper {
    fn on_event(&mut self, ev: &SseEvent, out: &mut Vec<LlmResult<ChatEvent>>) {
        if self.done {
            return;
        }
        if ev.data.trim() == "[DONE]" {
            self.finalize(out);
            return;
        }
        let v: Value = match serde_json::from_str(&ev.data) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(error = %e, "unparseable SSE data");
                return;
            }
        };
        if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
            let (code, message, resets) = errors::parse_error_body(&json!({"error": err}).to_string());
            out.push(Err(errors::from_api_error(code.as_deref(), &message, resets)));
            self.done = true;
            return;
        }
        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
            self.usage = Some(Usage {
                input_tokens: u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0),
                output_tokens: u.get("completion_tokens").and_then(Value::as_u64).unwrap_or(0),
                cached_tokens: u.pointer("/prompt_tokens_details/cached_tokens").and_then(Value::as_u64).unwrap_or(0),
            });
        }
        let Some(choices) = v.get("choices").and_then(Value::as_array) else { return };
        for ch in choices {
            if ch.get("index").and_then(Value::as_u64).unwrap_or(0) != 0 {
                continue;
            }
            if let Some(delta) = ch.get("delta") {
                for key in ["reasoning_content", "reasoning"] {
                    if let Some(t) = delta.get(key).and_then(Value::as_str)
                        && !t.is_empty()
                    {
                        out.push(Ok(ChatEvent::ReasoningDelta { text: t.to_string() }));
                        break;
                    }
                }
                if let Some(t) = delta.get("content").and_then(Value::as_str)
                    && !t.is_empty()
                {
                    self.media.note_text();
                    out.push(Ok(ChatEvent::TextDelta { text: t.to_string() }));
                }
                if let Some(images) = delta.get("images") {
                    self.media.images(images, out);
                }
                if let Some(audio) = delta.get("audio") {
                    self.media.audio(audio, true, out);
                }
                if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                    for (pos, tc) in calls.iter().enumerate() {
                        let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(pos as u64);
                        let slot = self.calls.entry(idx).or_default();
                        if let Some(id) = tc.get("id").and_then(Value::as_str)
                            && !id.is_empty()
                        {
                            slot.id = id.to_string();
                        }
                        if let Some(f) = tc.get("function") {
                            if let Some(n) = f.get("name").and_then(Value::as_str)
                                && !n.is_empty()
                            {
                                slot.name = n.to_string();
                            }
                            match f.get("arguments") {
                                Some(Value::String(a)) => slot.arguments.push_str(a),
                                Some(o @ Value::Object(_)) => slot.arguments = o.to_string(),
                                _ => {}
                            }
                        }
                    }
                }
            }
            // Some gateways close with a whole `message` object, repeating (or only carrying) what was streamed.
            if let Some(msg) = ch.get("message").filter(|m| m.is_object()) {
                if !self.media.saw_text()
                    && let Some(t) = msg.get("content").and_then(Value::as_str)
                    && !t.is_empty()
                {
                    self.media.note_text();
                    out.push(Ok(ChatEvent::TextDelta { text: t.to_string() }));
                }
                if let Some(images) = msg.get("images") {
                    self.media.images(images, out);
                }
                if let Some(audio) = msg.get("audio") {
                    self.media.audio(audio, false, out);
                }
            }
            if let Some(fr) = ch.get("finish_reason").and_then(Value::as_str) {
                self.finish_reason = Some(fr.to_string());
            }
        }
    }

    fn on_eof(&mut self, out: &mut Vec<LlmResult<ChatEvent>>) {
        if self.done {
            return;
        }
        if self.finish_reason.is_some() {
            self.finalize(out);
        } else {
            out.push(Err(LlmError::Protocol("stream ended before the response finished".into())));
            self.done = true;
        }
    }
}

#[async_trait::async_trait]
impl ChatBackend for OpenAiCompatChat {
    fn provider(&self) -> ProviderId { self.provider.clone() }

    async fn models(&self) -> LlmResult<Vec<ModelInfo>> {
        if self.fetch_models {
            match self.fetch_model_list().await {
                Ok(list) if !list.is_empty() => return Ok(list),
                Ok(_) => {}
                Err(e) => tracing::debug!(provider = %self.provider, error = %e, "model list fetch failed; using the built-in table"),
            }
        }
        Ok(self.models.clone())
    }

    async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
        let body = self.request_body(&req);
        let mut cred = self.auth.credential(&self.provider).await.map_err(errors::from_auth)?;
        let mut resp = self.send(&cred, &body).await?;
        if resp.status().as_u16() == 401 && cred.kind == mlc_auth::CredentialKind::OAuth {
            cred = self.auth.force_refresh(&self.provider, &cred.token).await.map_err(errors::from_auth)?;
            resp = self.send(&cred, &body).await?;
        }
        let status = resp.status();
        if !status.is_success() {
            let retry = resp.headers().get("retry-after").and_then(|h| h.to_str().ok()).map(str::to_string);
            // Some providers echo the key they rejected; the error ends up in the room and its history.
            let text = crate::hosted::scrub(&resp.text().await.unwrap_or_default(), &cred.token);
            return Err(errors::from_http(status.as_u16(), retry.as_deref(), &text));
        }
        Ok(event_stream(resp.bytes_stream(), ChatCompletionsMapper::new(), self.idle_timeout))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_auth::{MemoryTokenStore, ProviderAuthConfig};
    use mlc_llm::Turn;
    use std::sync::Arc;

    fn auth() -> AuthManager { AuthManager::with_options(vec![ProviderAuthConfig::xai()], Arc::new(MemoryTokenStore::new()), reqwest::Client::new(), 120_000) }

    fn req(model: &str, effort: Option<&str>) -> ChatRequest {
        ChatRequest {
            model: model.into(),
            system: String::new(),
            turns: vec![Turn::user("hi")],
            tools: vec![],
            reasoning_effort: effort.map(str::to_string),
            max_output_tokens: None,
            session_key: None,
            extras: Default::default(),
        }
    }

    fn sent(chat: &OpenAiCompatChat, model: &str, effort: Option<&str>) -> Option<String> {
        chat.request_body(&req(model, effort)).get("reasoning_effort").map(|v| v.as_str().unwrap_or("<not a string>").to_string())
    }

    #[test]
    fn xai_sends_the_level_the_model_accepts() {
        let xai = OpenAiCompatChat::xai(auth());
        // grok-4.7 has low..xhigh and cannot be switched off.
        assert_eq!(sent(&xai, "grok-4.7", Some("xhigh")).as_deref(), Some("xhigh"));
        assert_eq!(sent(&xai, "grok-4.7", Some("max")).as_deref(), Some("xhigh"), "a level the model lacks maps to the nearest");
        assert_eq!(sent(&xai, "grok-4.7", Some("minimal")).as_deref(), Some("low"));
        assert_eq!(sent(&xai, "grok-4.7", Some("none")), None, "off is refused for a mandatory model, which then runs at its default");
        // No request: the model's own default, nothing on the wire.
        assert_eq!(sent(&xai, "grok-4.7", None), None);
        // grok-4.5 tops out at high.
        assert_eq!(sent(&xai, "grok-4.5", Some("xhigh")).as_deref(), Some("high"));
    }

    #[test]
    fn xai_switches_thinking_off_only_where_the_model_can_be() {
        let xai = OpenAiCompatChat::xai(auth());
        assert_eq!(sent(&xai, "grok-4.3", Some("none")).as_deref(), Some("none"));
        assert_eq!(sent(&xai, "grok-4.3", Some("medium")).as_deref(), Some("medium"));
        assert_eq!(sent(&xai, "grok-4.3", None), None);
    }

    #[test]
    fn xai_models_without_levels_never_get_the_parameter() {
        let xai = OpenAiCompatChat::xai(auth());
        for model in ["grok-4.20-0309-reasoning", "grok-4.20-0309-non-reasoning", "grok-not-in-any-table"] {
            for effort in [Some("high"), Some("none"), Some("on"), None] {
                assert_eq!(sent(&xai, model, effort), None, "{model} {effort:?}");
            }
        }
    }

    #[test]
    fn a_custom_endpoint_stays_behind_its_switch_and_passes_the_level_through() {
        let custom = |on| OpenAiCompatChat::new(ProviderId::Custom("local".into()), "http://127.0.0.1:1/v1", auth()).with_reasoning_effort(on);
        assert_eq!(sent(&custom(false), "llama", Some("high")), None);
        assert_eq!(sent(&custom(true), "llama", Some("high")).as_deref(), Some("high"));
        assert_eq!(sent(&custom(true), "llama", None), None);
    }

    /// A local server that answers every request with 400 and, in the body, the `Authorization` header it got.
    async fn echoing_server() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf: Vec<u8> = Vec::new();
                    let mut chunk = [0u8; 4096];
                    // The head, then as much body as it announces (answering early could reset the connection).
                    let (head, want) = loop {
                        match sock.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buf[..end]).to_string();
                            let len = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap_or(0))).unwrap_or(0);
                            break (head, end + 4 + len);
                        }
                    };
                    while buf.len() < want {
                        match sock.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let auth = head.lines().find(|l| l.to_ascii_lowercase().starts_with("authorization:")).map(|l| l["authorization:".len()..].trim()).unwrap_or("");
                    let body = json!({"error": {"message": format!("Invalid key: {auth}")}}).to_string();
                    let reply = format!("HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}/v1")
    }

    #[tokio::test]
    async fn an_error_body_that_echoes_the_key_never_carries_it_on() {
        const KEY: &str = "sk-custom-echoed-secret-0123456789";
        let provider = ProviderId::Custom("local".into());
        let auth = AuthManager::with_options(vec![ProviderAuthConfig::api_key_only(provider.clone(), None)], Arc::new(MemoryTokenStore::new()), reqwest::Client::new(), 120_000);
        auth.set_api_key(&provider, KEY).expect("store key");
        let chat = OpenAiCompatChat::new(provider, echoing_server().await, auth);
        let err = chat.stream(req("m", None)).await.err().expect("an error");
        let text = format!("{err} {err:?}");
        assert!(!text.contains(KEY) && text.contains("Bearer ***"), "chat: {text}");
        let err = chat.fetch_model_list().await.expect_err("an error");
        let text = format!("{err} {err:?}");
        assert!(!text.contains(KEY) && text.contains("Bearer ***"), "models: {text}");
    }

    #[test]
    fn the_public_builder_keeps_its_old_contract() {
        let r = req("whatever", Some("medium"));
        assert!(build_request_body(&r, false).get("reasoning_effort").is_none());
        assert_eq!(build_request_body(&r, true)["reasoning_effort"], "medium");
    }
}
