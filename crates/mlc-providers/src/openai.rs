//! `OpenAiChat`: ChatGPT-subscription Responses API (`/backend-api/codex/responses`) over SSE.
//!
//! The account's limit windows (the response's `x-codex-*` headers, first in the stream, and any `codex.rate_limits`
//! event, and the answer of `/wham/usage`) become `ChatEvent::Meter` ([`crate::limits`]); a 429 for a used-up window waits for the window's reset.

use crate::errors;
use crate::limits;
use crate::models;
use crate::sse::{EventMapper, STREAM_IDLE_TIMEOUT, SseEvent, event_stream};
use futures::StreamExt;
use futures::stream::BoxStream;
use mlc_auth::{AuthError, AuthManager, Credential, consts};
use mlc_llm::{ChatBackend, ChatEvent, ChatRequest, Content, LlmError, LlmResult, MediaInput, Role, StopReason, Turn, Usage};
use mlc_protocol::media::{self, InputKind, MAX_INPUT_MEDIA_BYTES_PER_REQUEST, MAX_INPUT_MEDIA_PER_REQUEST};
use mlc_protocol::usage::UsageMeter;
use mlc_protocol::{FastKind, ModelInfo, ProviderId, ReasoningCaps, Speed};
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

    /// `GET /wham/usage`, beside the `codex` folder of the backend: what the Codex CLI asks for its `/status`.
    async fn ask_usage(&self, cred: &Credential) -> LlmResult<reqwest::Response> {
        let root = self.base_url.strip_suffix("/codex").unwrap_or(&self.base_url);
        let mut rb = self
            .http
            .get(format!("{root}/wham/usage"))
            .timeout(USAGE_TIMEOUT)
            .bearer_auth(&cred.token)
            .header("originator", consts::openai::ORIGINATOR)
            .header("Accept", "application/json");
        if let Some(acc) = &cred.account_id {
            rb = rb.header("chatgpt-account-id", acc);
        }
        rb.send().await.map_err(|e| LlmError::Transport(e.without_url().to_string()))
    }
}

/// How long the backend may take to say what is used.
const USAGE_TIMEOUT: Duration = Duration::from_secs(20);

/// The `reasoning` object for a request, or `None` when the model must not get one: a model that cannot reason, or
/// one whose default is "off" and nobody asked for thinking.
fn reasoning_field(caps: &ReasoningCaps, requested: Option<&str>) -> Option<Value> {
    if !caps.supported {
        return None;
    }
    let resolved = caps.resolve(requested);
    if !resolved.enabled {
        // `resolve` only reaches "off" with an explicit request for a model that can be switched off, or
        // for a model whose own default is off.
        let asked = requested.map(str::trim).is_some_and(|r| !r.is_empty());
        return (asked && caps.can_disable).then(|| json!({"effort":"none"}));
    }
    let mut r = json!({"summary":"auto"});
    if let Some(e) = resolved.effort {
        r["effort"] = json!(e);
    }
    Some(r)
}

// ─────────────────────────────── input media ────────────────────────────────

/// How one input file goes on the wire (docs/specs/capabilities.md §5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MediaWire {
    /// `input_image`, with this mime in its data URL.
    Image(&'static str),
    /// `input_file` (a PDF).
    Pdf,
}

/// The image formats the Responses API takes, from the first bytes. Other images (HEIC, TIFF, BMP, AVIF) are
/// converted by the daemon before they reach a turn; one that was not would only fail the whole request.
fn sniff_image(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if b.len() >= 12 && b.starts_with(b"RIFF") && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// How `m` is sent on this route, or why it is not (the end of a short note to the model). The bytes decide when
/// they are recognised, so a wrong or missing mime does not fail the request.
fn media_wire(m: &MediaInput) -> Result<MediaWire, &'static str> {
    let b = m.data.as_bytes();
    if b.is_empty() {
        return Err("the file is empty");
    }
    if let Some(mime) = sniff_image(b) {
        return Ok(MediaWire::Image(mime));
    }
    if b.starts_with(b"%PDF-") {
        return Ok(MediaWire::Pdf);
    }
    match media::input_kind(&m.mime, &m.name) {
        InputKind::Pdf => Ok(MediaWire::Pdf),
        InputKind::Image => Err("this model takes only PNG, JPEG, WebP or GIF images"),
        // The agent never routes audio here (`capability::carries`): ChatGPT sign-in takes no audio.
        InputKind::Audio => Err("this model takes no audio here"),
        InputKind::Office | InputKind::Text | InputKind::Other => Err("this model takes only images and PDFs here"),
    }
}

/// The name a note gives `m`.
fn media_label(m: &MediaInput) -> &str {
    let name = m.name.trim();
    if name.is_empty() { "a file" } else { name }
}

/// `input_file.filename`: the file's own name, ending in `.pdf` (the API tells file types apart by it).
fn pdf_filename(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name).trim();
    if base.is_empty() {
        "document.pdf".to_string()
    } else if base.to_ascii_lowercase().ends_with(".pdf") {
        base.to_string()
    } else {
        format!("{base}.pdf")
    }
}

/// The media items of `turns` that are sent, as (turn, content) indexes: the newest first, within
/// `MAX_INPUT_MEDIA_PER_REQUEST` items and `MAX_INPUT_MEDIA_BYTES_PER_REQUEST` bytes. The others become a note.
fn media_sent(turns: &[Turn]) -> HashSet<(usize, usize)> {
    let mut sent = HashSet::new();
    let mut bytes = 0usize;
    'turns: for (ti, turn) in turns.iter().enumerate().rev() {
        if turn.role != Role::User {
            continue;
        }
        for (ci, c) in turn.content.iter().enumerate().rev() {
            if sent.len() == MAX_INPUT_MEDIA_PER_REQUEST {
                break 'turns;
            }
            let Content::Media(m) = c else { continue };
            // A file that is not sent anyway costs nothing; one over the bytes left may let a smaller older one in.
            if media_wire(m).is_err() || bytes.saturating_add(m.data.len()) > MAX_INPUT_MEDIA_BYTES_PER_REQUEST {
                continue;
            }
            bytes += m.data.len();
            sent.insert((ti, ci));
        }
    }
    sent
}

/// The content part for `m`: `input_image` or `input_file`, else a short note saying why the model does not get it.
fn media_part(m: &MediaInput, within_caps: bool) -> Value {
    let note = |why: &str| json!({"type":"input_text","text": format!("({} was not sent: {why})", media_label(m))});
    match media_wire(m) {
        Err(why) => note(why),
        Ok(_) if !within_caps => note(&format!(
            "over the limit of {MAX_INPUT_MEDIA_PER_REQUEST} files and {} MB per request; newer files were sent instead",
            MAX_INPUT_MEDIA_BYTES_PER_REQUEST >> 20
        )),
        Ok(MediaWire::Image(mime)) => json!({"type":"input_image","image_url": m.data.data_url(mime),"detail":"auto"}),
        Ok(MediaWire::Pdf) => json!({"type":"input_file","filename": pdf_filename(&m.name),"file_data": m.data.data_url("application/pdf")}),
    }
}

/// Media returned by tool calls goes in one user message after the turn's `function_call_output` items (whose
/// output is text only here).
fn flush_tool_media(input: &mut Vec<Value>, parts: &mut Vec<Value>) {
    if !parts.is_empty() {
        input.push(json!({"type":"message","role":"user","content": std::mem::take(parts)}));
    }
}

/// Builds the Responses API request body.
pub fn build_request_body(req: &ChatRequest, mode: InstructionsMode) -> Value {
    let mut input: Vec<Value> = Vec::new();
    if mode == InstructionsMode::DeveloperMessage && !req.system.is_empty() {
        input.push(json!({"type":"message","role":"developer","content":[{"type":"input_text","text": req.system}]}));
    }
    let sent = media_sent(&req.turns);
    for (ti, turn) in req.turns.iter().enumerate() {
        // `open`: the user message of this turn that media joins (the one just written). `after_tool`: the call
        // whose result came last, when nothing but media followed it. Media in a turn with tool results waits in
        // `tool_media` until the turn's function_call_output items are all written, so no message sits between a
        // call and its output.
        let has_results = turn.content.iter().any(|c| matches!(c, Content::ToolResult { .. }));
        let mut open: Option<usize> = None;
        let mut after_tool: Option<&str> = None;
        let mut tool_media: Vec<Value> = Vec::new();
        for (ci, c) in turn.content.iter().enumerate() {
            let waits = match c {
                Content::ToolResult { .. } => true,
                Content::Media(_) => turn.role == Role::User && open.is_none() && has_results,
                _ => false,
            };
            if !waits {
                flush_tool_media(&mut input, &mut tool_media);
                after_tool = None;
            }
            match c {
                Content::Text { text } => match turn.role {
                    Role::User => {
                        input.push(json!({"type":"message","role":"user","content":[{"type":"input_text","text": text}]}));
                        open = Some(input.len() - 1);
                    }
                    Role::Assistant => {
                        input.push(json!({"type":"message","role":"assistant","content":[{"type":"output_text","text": text}]}));
                        open = None;
                    }
                },
                Content::Reasoning { text, encrypted, .. } => {
                    open = None;
                    // With store=false only encrypted reasoning can be replayed; ids are not sent.
                    if let Some(enc) = encrypted {
                        let summary: Vec<Value> = if text.is_empty() { vec![] } else { vec![json!({"type":"summary_text","text": text})] };
                        input.push(json!({"type":"reasoning","summary": summary,"encrypted_content": enc}));
                    }
                }
                Content::ToolCall { call_id, name, arguments } => {
                    open = None;
                    input.push(json!({"type":"function_call","call_id": call_id,"name": name,"arguments": arguments}))
                }
                Content::ToolResult { call_id, output, .. } => {
                    open = None;
                    after_tool = Some(call_id);
                    input.push(json!({"type":"function_call_output","call_id": call_id,"output": output}))
                }
                Content::Media(m) => {
                    // User turns only (§5): an assistant message carries no input media.
                    if turn.role != Role::User {
                        continue;
                    }
                    let part = media_part(m, sent.contains(&(ti, ci)));
                    if waits {
                        if let Some(call) = after_tool {
                            tool_media.push(json!({"type":"input_text","text": format!("(file returned by tool call {call}: {})", media_label(m))}));
                        }
                        tool_media.push(part);
                    } else if let Some(parts) = open.and_then(|i| input[i]["content"].as_array_mut()) {
                        parts.push(part);
                    } else {
                        input.push(json!({"type":"message","role":"user","content":[part]}));
                        open = Some(input.len() - 1);
                    }
                }
            }
        }
        flush_tool_media(&mut input, &mut tool_media);
    }
    let tools: Vec<Value> = req
        .tools
        .iter()
        .map(|t| json!({"type":"function","name": t.name,"description": t.description,"parameters": t.input_schema,"strict": false}))
        .collect();
    let mut body = json!({
        "model": req.model,
        "input": input,
        "tools": tools,
        "tool_choice": "auto",
        "parallel_tool_calls": false,
        "store": false,
        "stream": true,
        "include": ["reasoning.encrypted_content"],
    });
    if mode == InstructionsMode::TopLevel {
        body["instructions"] = json!(req.system);
    }
    let caps = models::openai_caps(&req.model);
    if let Some(r) = reasoning_field(&caps.reasoning, req.reasoning_effort.as_deref()) {
        body["reasoning"] = r;
    }
    // Same wire field Codex sends for its "Fast" setting (`service_tier: "priority"`); only for models whose
    // Codex entry lists the tier, and silently left out for the rest: fast mode never fails a request.
    if req.extras.speed == Speed::Fast && caps.fast.as_ref().is_some_and(|f| f.kind == FastKind::ServiceTier) {
        body["service_tier"] = json!("priority");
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
    // A used-up window says when it resets (`resets_in_seconds`, or `resets_at`): the agent waits for that.
    let now = mlc_protocol::now_ms();
    let resets = limits::codex_error_reset_at_ms(err, now).and_then(|t| limits::wait_until_ms(t, now));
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
            // The account's limit windows (docs/specs/usage.md §2); not content.
            "codex.rate_limits" => {
                if let Some(m) = limits::codex_from_event(&v, mlc_protocol::now_ms()).meter() {
                    out.push(Ok(ChatEvent::Meter(m)));
                }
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

    async fn usage(&self) -> LlmResult<Option<UsageMeter>> {
        let provider = ProviderId::OpenAi;
        let mut cred = match self.auth.credential(&provider).await {
            Ok(c) => c,
            Err(AuthError::NotSignedIn(_) | AuthError::NotConfigured(_)) => return Ok(None),
            Err(e) => return Err(errors::from_auth(e)),
        };
        let mut resp = self.ask_usage(&cred).await?;
        if resp.status().as_u16() == 401 {
            cred = self.auth.force_refresh(&provider, &cred.token).await.map_err(errors::from_auth)?;
            resp = self.ask_usage(&cred).await?;
        }
        let status = resp.status();
        let text = crate::hosted::read_capped(resp, crate::hosted::ERROR_BODY_CAP, &cred.token).await.unwrap_or_default();
        if !status.is_success() {
            return Err(errors::from_http(status.as_u16(), None, &text));
        }
        let body: Value = serde_json::from_str(&text).map_err(|_| LlmError::Other("ChatGPT's answer about the usage was not understood".into()))?;
        Ok(limits::codex_from_usage(&body, mlc_protocol::now_ms()).meter())
    }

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
            let headers = resp.headers().clone();
            let text = crate::hosted::read_capped(resp, crate::hosted::ERROR_BODY_CAP, &cred.token).await.unwrap_or_default();
            let mut err = errors::from_http(status.as_u16(), retry.as_deref(), &text);
            if let LlmError::RateLimited { retry_after_ms, .. } = &mut err {
                *retry_after_ms = limits::codex_retry_after_ms(*retry_after_ms, &text, &headers, mlc_protocol::now_ms());
            }
            return Err(err);
        }
        // The account's windows from the headers go first (a meter is not content: the answer has not started).
        let meter = limits::codex_from_headers(resp.headers(), mlc_protocol::now_ms()).meter();
        let events = event_stream(resp.bytes_stream(), ResponsesMapper::new(), self.idle_timeout);
        Ok(match meter {
            Some(m) => futures::stream::once(futures::future::ready(Ok(ChatEvent::Meter(m)))).chain(events).boxed(),
            None => events,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_llm::Turn;

    fn req(model: &str, effort: Option<&str>, speed: Speed) -> ChatRequest {
        let mut r = ChatRequest {
            model: model.into(),
            system: "sys".into(),
            turns: vec![Turn::user("hi")],
            tools: vec![],
            reasoning_effort: effort.map(str::to_string),
            max_output_tokens: None,
            session_key: Some("agent-7".into()),
            extras: Default::default(),
        };
        r.extras.speed = speed;
        r
    }

    fn body(model: &str, effort: Option<&str>, speed: Speed) -> Value { build_request_body(&req(model, effort, speed), InstructionsMode::DeveloperMessage) }

    #[test]
    fn golden_body_for_a_model_with_levels() {
        let expected = json!({
            "model": "gpt-6.3-astra",
            "input": [
                {"type":"message","role":"developer","content":[{"type":"input_text","text":"sys"}]},
                {"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]},
            ],
            "tools": [],
            "tool_choice": "auto",
            "parallel_tool_calls": false,
            "reasoning": {"effort":"xhigh","summary":"auto"},
            "store": false,
            "stream": true,
            "include": ["reasoning.encrypted_content"],
            "prompt_cache_key": "agent-7",
        });
        assert_eq!(body("gpt-6.3-astra", Some("xhigh"), Speed::Standard), expected);
    }

    #[test]
    fn effort_is_mapped_onto_the_levels_of_the_model() {
        let effort = |model: &str, e: Option<&str>| body(model, e, Speed::Standard)["reasoning"].clone();
        // gpt-5.5 stops at xhigh, gpt-6.3-astra goes to max.
        assert_eq!(effort("gpt-5.5", Some("max")), json!({"effort":"xhigh","summary":"auto"}));
        assert_eq!(effort("gpt-6.3-astra", Some("max")), json!({"effort":"max","summary":"auto"}));
        assert_eq!(effort("gpt-5.5", Some("minimal")), json!({"effort":"low","summary":"auto"}));
        // No request: the model's own default, so no effort on the wire.
        assert_eq!(effort("gpt-5.5", None), json!({"summary":"auto"}));
    }

    #[test]
    fn off_is_not_sent_to_models_the_backend_cannot_switch_off() {
        // The ChatGPT backend lists no "none" level: asking for off runs the default and never sends "none".
        let r = body("gpt-6.1-sol", Some("none"), Speed::Standard)["reasoning"].clone();
        assert_eq!(r, json!({"summary":"auto"}));
    }

    #[test]
    fn off_is_sent_where_caps_allow_it_and_a_model_that_cannot_reason_gets_no_field() {
        let can_off = ReasoningCaps::from_levels(true, false, Some(true), &["high".into(), "low".into(), "none".into()], Some("low"), false);
        assert_eq!(reasoning_field(&can_off, Some("none")), Some(json!({"effort":"none"})));
        assert_eq!(reasoning_field(&can_off, Some("high")), Some(json!({"effort":"high","summary":"auto"})));
        // A model whose default is off and nobody asked for thinking: nothing at all.
        let default_off = ReasoningCaps::from_levels(true, false, Some(false), &["high".into(), "none".into()], None, false);
        assert_eq!(reasoning_field(&default_off, None), None);
        assert_eq!(reasoning_field(&ReasoningCaps::none(), Some("high")), None);
    }

    #[test]
    fn an_unlisted_model_id_gets_only_the_levels_every_openai_model_takes() {
        let r = body("gpt-9-future", Some("xhigh"), Speed::Standard)["reasoning"].clone();
        assert_eq!(r, json!({"effort":"high","summary":"auto"}));
        assert!(body("gpt-9-future", Some("xhigh"), Speed::Fast).get("service_tier").is_none(), "no priority tier is promised for a model we know nothing about");
    }

    #[test]
    fn fast_mode_is_the_priority_service_tier() {
        assert_eq!(body("gpt-5.5", Some("high"), Speed::Fast)["service_tier"], "priority");
        assert!(body("gpt-5.5", Some("high"), Speed::Standard).get("service_tier").is_none(), "standard leaves the tier to the server");
    }

    #[test]
    fn every_chatgpt_row_has_tools_levels_and_a_fast_tier() {
        for m in models::openai_models() {
            assert_eq!(m.caps.tools, Some(true), "{}", m.id);
            assert!(m.caps.reasoning.efforts.len() >= 4 && !m.caps.reasoning.can_disable, "{}", m.id);
            assert!(m.caps.reasoning.default_effort.as_ref().is_some_and(|d| m.caps.reasoning.efforts.contains(d)), "{}", m.id);
            assert_eq!(m.caps.fast.as_ref().map(|f| f.kind), Some(FastKind::ServiceTier), "{}", m.id);
            assert!(m.caps.price.is_some(), "{}", m.id);
        }
    }

    #[test]
    fn the_session_key_is_the_prompt_cache_key() {
        let mut r = req("gpt-5.5", None, Speed::Standard);
        assert_eq!(build_request_body(&r, InstructionsMode::TopLevel)["prompt_cache_key"], "agent-7");
        r.session_key = None;
        assert!(build_request_body(&r, InstructionsMode::TopLevel).get("prompt_cache_key").is_none());
    }

    // ───────────────────────────── input media ─────────────────────────────

    const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";

    fn png(name: &str, size: usize) -> MediaInput {
        let mut b = PNG_MAGIC.to_vec();
        b.resize(size.max(PNG_MAGIC.len()), 7);
        MediaInput::new("image/png", name, b)
    }

    fn pdf(name: &str, size: usize) -> MediaInput {
        let mut b = b"%PDF-1.7\n".to_vec();
        b.resize(size.max(9), b' ');
        MediaInput::new("application/pdf", name, b)
    }

    fn wav() -> MediaInput { MediaInput::new("audio/wav", "voice.wav", b"RIFF\x24\0\0\0WAVEfmt \x10\0\0\0".to_vec()) }

    fn image_part(m: &MediaInput, mime: &str) -> Value { json!({"type":"input_image","image_url": m.data.data_url(mime),"detail":"auto"}) }

    fn text_part(t: &str) -> Value { json!({"type":"input_text","text": t}) }

    fn input_of(turns: Vec<Turn>) -> Vec<Value> {
        let r = ChatRequest { turns, ..req("gpt-5.5", None, Speed::Standard) };
        build_request_body(&r, InstructionsMode::TopLevel)["input"].as_array().unwrap().clone()
    }

    fn count(input: &[Value], kind: &str) -> usize {
        input.iter().filter_map(|i| i["content"].as_array()).flatten().filter(|p| p["type"] == kind).count()
    }

    #[test]
    fn a_text_only_request_is_what_it_was_before_media() {
        let r = ChatRequest {
            turns: vec![
                Turn::user("read a.rs"),
                Turn {
                    role: Role::Assistant,
                    content: vec![
                        Content::Reasoning { text: "plan".into(), encrypted: Some("ENC".into()), id: Some("rs_1".into()) },
                        Content::Reasoning { text: "lost".into(), encrypted: None, id: None },
                        Content::Text { text: "Sure.".into() },
                        Content::ToolCall { call_id: "c1".into(), name: "read_file".into(), arguments: "{\"path\":\"a.rs\"}".into() },
                    ],
                },
                Turn {
                    role: Role::User,
                    content: vec![
                        Content::ToolResult { call_id: "c1".into(), output: "fn main(){}".into(), is_error: false },
                        Content::Text { text: "thanks".into() },
                        Content::Text { text: "and b.rs".into() },
                    ],
                },
            ],
            ..req("gpt-5.5", None, Speed::Standard)
        };
        let expected = json!([
            {"type":"message","role":"developer","content":[{"type":"input_text","text":"sys"}]},
            {"type":"message","role":"user","content":[{"type":"input_text","text":"read a.rs"}]},
            {"type":"reasoning","summary":[{"type":"summary_text","text":"plan"}],"encrypted_content":"ENC"},
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"Sure."}]},
            {"type":"function_call","call_id":"c1","name":"read_file","arguments":"{\"path\":\"a.rs\"}"},
            {"type":"function_call_output","call_id":"c1","output":"fn main(){}"},
            {"type":"message","role":"user","content":[{"type":"input_text","text":"thanks"}]},
            {"type":"message","role":"user","content":[{"type":"input_text","text":"and b.rs"}]},
        ]);
        assert_eq!(build_request_body(&r, InstructionsMode::DeveloperMessage)["input"], expected);
    }

    #[test]
    fn user_images_and_pdfs_join_the_user_message() {
        let (shot, spec) = (png("shot.png", 40), pdf("spec.pdf", 30));
        let input = input_of(vec![Turn::user_with_media("what is this?", vec![shot.clone(), spec.clone()])]);
        assert_eq!(
            input,
            vec![json!({"type":"message","role":"user","content":[
                {"type":"input_text","text":"what is this?"},
                {"type":"input_image","image_url": shot.data.data_url("image/png"),"detail":"auto"},
                {"type":"input_file","filename":"spec.pdf","file_data": spec.data.data_url("application/pdf")},
            ]})]
        );
        assert!(input[0]["content"][1]["image_url"].as_str().unwrap().starts_with("data:image/png;base64,iVBORw0KGgo"));
        assert!(input[0]["content"][2]["file_data"].as_str().unwrap().starts_with("data:application/pdf;base64,JVBERi0"));
    }

    #[test]
    fn audio_is_never_sent_on_this_route() {
        let body = build_request_body(
            &ChatRequest { turns: vec![Turn::user_with_media("listen", vec![wav()])], ..req("gpt-6.3-astra", None, Speed::Standard) },
            InstructionsMode::TopLevel,
        );
        assert_eq!(body["input"][0]["content"], json!([text_part("listen"), text_part("(voice.wav was not sent: this model takes no audio here)")]));
        let wire = body.to_string();
        assert!(!wire.contains("input_audio") && !wire.contains(&wav().data.base64()), "{wire}");
    }

    #[test]
    fn tool_media_comes_in_a_user_message_after_the_function_call_outputs() {
        let (a, b) = (png("a.png", 20), pdf("b.pdf", 20));
        let call = |id: &str| Content::ToolCall { call_id: id.into(), name: "read_file".into(), arguments: "{}".into() };
        let result = |id: &str| Content::ToolResult { call_id: id.into(), output: "(shown below)".into(), is_error: false };
        let input = input_of(vec![
            Turn::user("look at both"),
            Turn { role: Role::Assistant, content: vec![call("c1"), call("c2")] },
            Turn {
                role: Role::User,
                content: vec![
                    result("c1"),
                    Content::Media(a.clone()),
                    result("c2"),
                    Content::Media(b.clone()),
                    Content::Text { text: "[Malachite: 3 more steps]".into() },
                ],
            },
        ]);
        let kinds: Vec<String> = input.iter().map(|i| format!("{}:{}", i["type"].as_str().unwrap(), i["role"].as_str().unwrap_or(""))).collect();
        assert_eq!(kinds, ["message:user", "function_call:", "function_call:", "function_call_output:", "function_call_output:", "message:user", "message:user"]);
        assert_eq!(input[3]["output"], "(shown below)");
        assert_eq!(
            input[5]["content"],
            json!([
                text_part("(file returned by tool call c1: a.png)"),
                image_part(&a, "image/png"),
                text_part("(file returned by tool call c2: b.pdf)"),
                {"type":"input_file","filename":"b.pdf","file_data": b.data.data_url("application/pdf")},
            ])
        );
        assert_eq!(input[6]["content"], json!([text_part("[Malachite: 3 more steps]")]));
        // A tool's media that the route cannot carry is a note under the same label.
        let input = input_of(vec![Turn { role: Role::User, content: vec![result("c9"), Content::Media(wav())] }]);
        assert_eq!(
            input[1]["content"],
            json!([text_part("(file returned by tool call c9: voice.wav)"), text_part("(voice.wav was not sent: this model takes no audio here)")])
        );
        // Media placed before a result still comes after it: no message between a call and its output.
        let input = input_of(vec![
            Turn { role: Role::Assistant, content: vec![call("c1")] },
            Turn { role: Role::User, content: vec![Content::Media(b.clone()), result("c1"), Content::Media(a.clone())] },
        ]);
        let kinds: Vec<&str> = input.iter().map(|i| i["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["function_call", "function_call_output", "message"]);
        assert_eq!(
            input[2]["content"],
            json!([
                {"type":"input_file","filename":"b.pdf","file_data": b.data.data_url("application/pdf")},
                text_part("(file returned by tool call c1: a.png)"),
                image_part(&a, "image/png"),
            ])
        );
    }

    #[test]
    fn at_most_eight_files_go_in_one_request_and_the_newest_win() {
        let old: Vec<MediaInput> = (0..4).map(|i| png(&format!("old{i}.png"), 64)).collect();
        let new: Vec<MediaInput> = (0..6).map(|i| png(&format!("new{i}.png"), 64)).collect();
        let input = input_of(vec![Turn::user_with_media("first", old.clone()), Turn::assistant("ok"), Turn::user_with_media("second", new.clone())]);
        assert_eq!(count(&input, "input_image"), MAX_INPUT_MEDIA_PER_REQUEST);
        let first = &input[0]["content"];
        let over = |n: &str| text_part(&format!("({n} was not sent: over the limit of 8 files and 12 MB per request; newer files were sent instead)"));
        assert_eq!(first, &json!([text_part("first"), over("old0.png"), over("old1.png"), image_part(&old[2], "image/png"), image_part(&old[3], "image/png")]));
        assert_eq!(count(&input[2..], "input_image"), 6);
    }

    #[test]
    fn at_most_twelve_megabytes_go_in_one_request_and_a_smaller_older_file_still_fits() {
        let mb = 1024 * 1024;
        let (small, big_old, big_new) = (png("small.png", 1000), pdf("old.pdf", 7 * mb), pdf("new.pdf", 7 * mb));
        let input = input_of(vec![Turn::user_with_media("a", vec![small.clone(), big_old]), Turn::assistant("ok"), Turn::user_with_media("b", vec![big_new])]);
        assert_eq!(input[0]["content"][1], image_part(&small, "image/png"));
        assert_eq!(input[0]["content"][2]["text"], "(old.pdf was not sent: over the limit of 8 files and 12 MB per request; newer files were sent instead)");
        assert_eq!(input[2]["content"][1]["type"], "input_file");
        assert_eq!(input[2]["content"][1]["filename"], "new.pdf");
        // Notes cost nothing: files that are not sent anyway do not use up the eight places.
        let mut many: Vec<MediaInput> = (0..8).map(|i| png(&format!("p{i}.png"), 16)).collect();
        many.extend((0..5).map(|_| wav()));
        assert_eq!(count(&input_of(vec![Turn::user_with_media("x", many)]), "input_image"), 8);
    }

    #[test]
    fn the_bytes_decide_how_a_file_is_sent() {
        let jpeg = MediaInput::new("application/octet-stream", "blob", vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 16]);
        let webp = MediaInput::new("", "", b"RIFF\x10\0\0\0WEBPVP8 ".to_vec());
        let gif = MediaInput::new("image/png", "really.gif", b"GIF89a\x01\0\x01\0".to_vec());
        let heic = MediaInput::new("image/heic", "photo.heic", b"\0\0\0\x18ftypheic".to_vec());
        let named = MediaInput::new("application/pdf", "Report", b"%PDF-1.4".to_vec());
        let unmarked = MediaInput::new("application/pdf", "", b"\n%PDF-1.4".to_vec());
        let empty = MediaInput::new("image/png", "empty.png", Vec::<u8>::new());
        let docx = MediaInput::new("application/vnd.openxmlformats-officedocument.wordprocessingml.document", "notes.docx", b"PK\x03\x04".to_vec());
        let all = vec![jpeg.clone(), webp.clone(), gif.clone(), heic, named.clone(), unmarked.clone(), empty, docx];
        let input = input_of(vec![Turn { role: Role::User, content: all.into_iter().map(Content::Media).collect() }]);
        assert_eq!(input.len(), 1, "media with no text is still one user message");
        assert_eq!(
            input[0]["content"],
            json!([
                image_part(&jpeg, "image/jpeg"),
                image_part(&webp, "image/webp"),
                image_part(&gif, "image/gif"),
                text_part("(photo.heic was not sent: this model takes only PNG, JPEG, WebP or GIF images)"),
                {"type":"input_file","filename":"Report.pdf","file_data": named.data.data_url("application/pdf")},
                {"type":"input_file","filename":"document.pdf","file_data": unmarked.data.data_url("application/pdf")},
                text_part("(empty.png was not sent: the file is empty)"),
                text_part("(notes.docx was not sent: this model takes only images and PDFs here)"),
            ])
        );
        assert_eq!(pdf_filename("dir/sub/a.PDF"), "a.PDF");
        assert_eq!(media_label(&MediaInput::new("audio/mpeg", "  ", b"ID3".to_vec())), "a file");
    }

    #[test]
    fn media_in_an_assistant_turn_is_left_out() {
        let input = input_of(vec![Turn { role: Role::Assistant, content: vec![Content::Text { text: "here".into() }, Content::Media(png("x.png", 20))] }]);
        assert_eq!(input, vec![json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"here"}]})]);
    }
}
