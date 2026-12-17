//! `OpenAiCompatChat`: generic `/chat/completions` streaming (xAI, custom endpoints).

use crate::errors;
use crate::models;
use crate::sse::{EventMapper, STREAM_IDLE_TIMEOUT, SseEvent, event_stream};
use futures::stream::BoxStream;
use mlc_auth::{AuthManager, Credential, consts};
use mlc_llm::{ChatBackend, ChatEvent, ChatRequest, Content, LlmError, LlmResult, Role, StopReason, Usage};
use mlc_protocol::{ModelInfo, ProviderId};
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
            extra_headers: vec![],
            fetch_models: true,
            idle_timeout: STREAM_IDLE_TIMEOUT,
        }
    }

    /// xAI at `https://api.x.ai/v1` with the built-in model table.
    pub fn xai(auth: AuthManager) -> Self { Self::new(ProviderId::Xai, consts::xai::API_BASE, auth).with_models(models::xai_models()) }

    /// Static model list (also used when `/models` cannot be fetched).
    pub fn with_models(mut self, models: Vec<ModelInfo>) -> Self {
        self.models = models;
        self
    }

    /// Send `reasoning_effort` when the request has one (off by default: some
    /// models, e.g. grok-4, reject the parameter).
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
            return Err(errors::from_http(status.as_u16(), None, &text));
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

/// Builds the chat/completions request body.
pub fn build_request_body(req: &ChatRequest, send_reasoning_effort: bool) -> Value {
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
    if send_reasoning_effort && let Some(e) = &req.reasoning_effort {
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
                    out.push(Ok(ChatEvent::TextDelta { text: t.to_string() }));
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
        let body = build_request_body(&req, self.send_reasoning_effort);
        let mut cred = self.auth.credential(&self.provider).await.map_err(errors::from_auth)?;
        let mut resp = self.send(&cred, &body).await?;
        if resp.status().as_u16() == 401 && cred.kind == mlc_auth::CredentialKind::OAuth {
            cred = self.auth.force_refresh(&self.provider, &cred.token).await.map_err(errors::from_auth)?;
            resp = self.send(&cred, &body).await?;
        }
        let status = resp.status();
        if !status.is_success() {
            let retry = resp.headers().get("retry-after").and_then(|h| h.to_str().ok()).map(str::to_string);
            let text = resp.text().await.unwrap_or_default();
            return Err(errors::from_http(status.as_u16(), retry.as_deref(), &text));
        }
        Ok(event_stream(resp.bytes_stream(), ChatCompletionsMapper::new(), self.idle_timeout))
    }
}
