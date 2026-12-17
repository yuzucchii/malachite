//! `OpenAiChat`: ChatGPT-subscription Responses API (`/backend-api/codex/responses`) over SSE.

use crate::errors;
use crate::models;
use crate::sse::{EventMapper, STREAM_IDLE_TIMEOUT, SseEvent, event_stream};
use futures::stream::BoxStream;
use mlc_auth::{AuthManager, Credential, consts};
use mlc_llm::{ChatBackend, ChatEvent, ChatRequest, Content, LlmError, LlmResult, Role, StopReason, Usage};
use mlc_protocol::{ModelInfo, ProviderId};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::time::Duration;

/// Where Malachite's system prompt goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum InstructionsMode {
    /// A leading `developer` message and no top-level `instructions` (what
    /// codex-rs main does with its base instructions).
    #[default]
    DeveloperMessage,
    /// The top-level `instructions` field.
    TopLevel,
}

#[derive(Clone)]
pub struct OpenAiChat {
    auth: AuthManager,
    http: reqwest::Client,
    base_url: String,
    instructions_mode: InstructionsMode,
    idle_timeout: Duration,
}

impl OpenAiChat {
    pub fn new(auth: AuthManager) -> Self {
        Self {
            auth,
            http: crate::http_client(),
            base_url: consts::openai::CODEX_BASE_URL.to_string(),
            instructions_mode: InstructionsMode::default(),
            idle_timeout: STREAM_IDLE_TIMEOUT,
        }
    }

    /// Overrides `https://chatgpt.com/backend-api/codex` (tests, proxies).
    pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = url.into().trim_end_matches('/').to_string();
        self
    }

    pub fn with_instructions_mode(mut self, mode: InstructionsMode) -> Self {
        self.instructions_mode = mode;
        self
    }

    pub fn with_idle_timeout(mut self, d: Duration) -> Self {
        self.idle_timeout = d;
        self
    }

    async fn send(&self, cred: &Credential, body: &Value, session: Option<&str>) -> LlmResult<reqwest::Response> {
        let mut rb = self
            .http
            .post(format!("{}/responses", self.base_url))
            .bearer_auth(&cred.token)
            .header("OpenAI-Beta", "responses=experimental")
            .header("originator", consts::openai::ORIGINATOR)
            .header("Accept", "text/event-stream")
            .json(body);
        if let Some(acc) = &cred.account_id {
            rb = rb.header("chatgpt-account-id", acc);
        }
        if let Some(s) = session {
            // codex-rs main sends `session-id`; older releases sent `session_id`.
            rb = rb.header("session_id", s).header("session-id", s);
        }
        rb.send().await.map_err(|e| LlmError::Transport(e.to_string()))
    }
}

/// Builds the Responses API request body.
pub fn build_request_body(req: &ChatRequest, mode: InstructionsMode) -> Value {
    let mut input: Vec<Value> = Vec::new();
    if mode == InstructionsMode::DeveloperMessage && !req.system.is_empty() {
        input.push(json!({"type":"message","role":"developer","content":[{"type":"input_text","text": req.system}]}));
    }
    for turn in &req.turns {
        for c in &turn.content {
            match c {
                Content::Text { text } => match turn.role {
                    Role::User => input.push(json!({"type":"message","role":"user","content":[{"type":"input_text","text": text}]})),
                    Role::Assistant => input.push(json!({"type":"message","role":"assistant","content":[{"type":"output_text","text": text}]})),
                },
                Content::Reasoning { text, encrypted, .. } => {
                    // With store=false only encrypted reasoning can be replayed; ids are not sent.
                    if let Some(enc) = encrypted {
                        let summary: Vec<Value> = if text.is_empty() { vec![] } else { vec![json!({"type":"summary_text","text": text})] };
                        input.push(json!({"type":"reasoning","summary": summary,"encrypted_content": enc}));
                    }
                }
                Content::ToolCall { call_id, name, arguments } => {
                    input.push(json!({"type":"function_call","call_id": call_id,"name": name,"arguments": arguments}))
                }
                Content::ToolResult { call_id, output, .. } => input.push(json!({"type":"function_call_output","call_id": call_id,"output": output})),
            }
        }
    }
    let tools: Vec<Value> = req
        .tools
        .iter()
        .map(|t| json!({"type":"function","name": t.name,"description": t.description,"parameters": t.input_schema,"strict": false}))
        .collect();
    let mut reasoning = json!({"summary":"auto"});
    if let Some(e) = &req.reasoning_effort {
        reasoning["effort"] = json!(e);
    }
    let mut body = json!({
        "model": req.model,
        "input": input,
        "tools": tools,
        "tool_choice": "auto",
        "parallel_tool_calls": false,
        "reasoning": reasoning,
        "store": false,
        "stream": true,
        "include": ["reasoning.encrypted_content"],
    });
    if mode == InstructionsMode::TopLevel {
        body["instructions"] = json!(req.system);
    }
    if let Some(k) = &req.session_key {
        body["prompt_cache_key"] = json!(k);
    }
    // `max_output_tokens` is not accepted by the ChatGPT backend, so it is not sent.
    body
}

/// SSE → [`ChatEvent`] state machine for the Responses API.
#[derive(Default, Debug)]
pub struct ResponsesMapper {
    saw_tool_call: bool,
    /// Message items that streamed text deltas (their `done` text is not re-emitted).
    streamed_items: HashSet<String>,
    any_text_delta: bool,
    done: bool,
}

impl ResponsesMapper {
    pub fn new() -> Self { Self::default() }
}

fn usage_of(resp: Option<&Value>) -> Option<Usage> {
    let u = resp?.get("usage")?;
    if u.is_null() {
        return None;
    }
    Some(Usage {
        input_tokens: u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
        output_tokens: u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
        cached_tokens: u.pointer("/input_tokens_details/cached_tokens").and_then(Value::as_u64).unwrap_or(0),
    })
}

fn error_of(err: Option<&Value>) -> LlmError {
    let Some(err) = err.filter(|e| !e.is_null()) else {
        return LlmError::Other("response failed".into());
    };
    let code = err.get("code").and_then(Value::as_str).or_else(|| err.get("type").and_then(Value::as_str));
    let message = err.get("message").and_then(Value::as_str).unwrap_or("");
    let resets = err.get("resets_in_seconds").and_then(Value::as_f64).map(|s| (s * 1000.0) as u64);
    errors::from_api_error(code, message, resets)
}

impl EventMapper for ResponsesMapper {
    fn on_event(&mut self, ev: &SseEvent, out: &mut Vec<LlmResult<ChatEvent>>) {
        if self.done || ev.data.trim() == "[DONE]" {
            return;
        }
        let v: Value = match serde_json::from_str(&ev.data) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(error = %e, "unparseable SSE data");
                return;
            }
        };
        let kind = v.get("type").and_then(Value::as_str).unwrap_or(ev.event.as_str());
        match kind {
            "response.output_text.delta" => {
                if let Some(d) = v.get("delta").and_then(Value::as_str) {
                    if let Some(id) = v.get("item_id").and_then(Value::as_str) {
                        self.streamed_items.insert(id.to_string());
                    }
                    self.any_text_delta = true;
                    out.push(Ok(ChatEvent::TextDelta { text: d.to_string() }));
                }
            }
            "response.reasoning_summary_text.delta" => {
                if let Some(d) = v.get("delta").and_then(Value::as_str) {
                    out.push(Ok(ChatEvent::ReasoningDelta { text: d.to_string() }));
                }
            }
            "response.reasoning_summary_part.added" => {
                if v.get("summary_index").and_then(Value::as_u64).unwrap_or(0) > 0 {
                    out.push(Ok(ChatEvent::ReasoningDelta { text: "\n\n".into() }));
                }
            }
            "response.output_item.done" => {
                let Some(item) = v.get("item") else { return };
                match item.get("type").and_then(Value::as_str) {
                    Some("function_call") => {
                        self.saw_tool_call = true;
                        let s = |k: &str| item.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                        let call_id = item.get("call_id").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| s("id"));
                        out.push(Ok(ChatEvent::ToolCall { call_id, name: s("name"), arguments: s("arguments") }));
                    }
                    Some("reasoning") => {
                        let summary = item
                            .get("summary")
                            .and_then(Value::as_array)
                            .map(|a| a.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n\n"))
                            .unwrap_or_default();
                        out.push(Ok(ChatEvent::ReasoningItem {
                            id: item.get("id").and_then(Value::as_str).map(str::to_string),
                            encrypted: item.get("encrypted_content").and_then(Value::as_str).map(str::to_string),
                            summary,
                        }));
                    }
                    Some("message") => {
                        let id = item.get("id").and_then(Value::as_str).unwrap_or("");
                        let streamed = if id.is_empty() { self.any_text_delta } else { self.streamed_items.contains(id) };
                        if !streamed {
                            let text: String = item
                                .get("content")
                                .and_then(Value::as_array)
                                .map(|a| a.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect())
                                .unwrap_or_default();
                            if !text.is_empty() {
                                out.push(Ok(ChatEvent::TextDelta { text }));
                            }
                        }
                    }
                    _ => {}
                }
            }
            "response.completed" => {
                if let Some(u) = usage_of(v.get("response")) {
                    out.push(Ok(ChatEvent::Usage(u)));
                }
                let stop = if self.saw_tool_call { StopReason::ToolUse } else { StopReason::EndTurn };
                out.push(Ok(ChatEvent::Done { stop }));
                self.done = true;
            }
            "response.incomplete" => {
                let resp = v.get("response");
                let reason = resp.and_then(|r| r.pointer("/incomplete_details/reason")).and_then(Value::as_str).unwrap_or("unknown");
                if reason == "content_filter" {
                    out.push(Err(LlmError::Other("response blocked by the content filter".into())));
                } else {
                    if let Some(u) = usage_of(resp) {
                        out.push(Ok(ChatEvent::Usage(u)));
                    }
                    let stop = match reason {
                        "max_output_tokens" => StopReason::MaxTokens,
                        _ if self.saw_tool_call => StopReason::ToolUse,
                        _ => StopReason::Other,
                    };
                    out.push(Ok(ChatEvent::Done { stop }));
                }
                self.done = true;
            }
            "response.failed" => {
                out.push(Err(error_of(v.pointer("/response/error"))));
                self.done = true;
            }
            "error" => {
                let err = v.get("error").filter(|e| e.is_object()).unwrap_or(&v);
                out.push(Err(error_of(Some(err))));
                self.done = true;
            }
            _ => {}
        }
    }

    fn on_eof(&mut self, out: &mut Vec<LlmResult<ChatEvent>>) {
        if !self.done {
            out.push(Err(LlmError::Protocol("stream ended before response.completed".into())));
            self.done = true;
        }
    }
}

#[async_trait::async_trait]
impl ChatBackend for OpenAiChat {
    fn provider(&self) -> ProviderId { ProviderId::OpenAi }

    async fn models(&self) -> LlmResult<Vec<ModelInfo>> { Ok(models::openai_models()) }

    async fn stream(&self, req: ChatRequest) -> LlmResult<BoxStream<'static, LlmResult<ChatEvent>>> {
        let provider = ProviderId::OpenAi;
        let body = build_request_body(&req, self.instructions_mode);
        let session = req.session_key.as_deref();
        let mut cred = self.auth.credential(&provider).await.map_err(errors::from_auth)?;
        let mut resp = self.send(&cred, &body, session).await?;
        if resp.status().as_u16() == 401 {
            cred = self.auth.force_refresh(&provider, &cred.token).await.map_err(errors::from_auth)?;
            resp = self.send(&cred, &body, session).await?;
        }
        let status = resp.status();
        if !status.is_success() {
            let retry = resp.headers().get("retry-after").and_then(|h| h.to_str().ok()).map(str::to_string);
            let text = resp.text().await.unwrap_or_default();
            return Err(errors::from_http(status.as_u16(), retry.as_deref(), &text));
        }
        Ok(event_stream(resp.bytes_stream(), ResponsesMapper::new(), self.idle_timeout))
    }
}
