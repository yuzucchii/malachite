//! `OpenAiCompatChat`: generic `/chat/completions` streaming (xAI, custom endpoints).
//!
//! The body builder is shared by OpenRouter and the hosted `open_ai_chat` rows. Input media (images, PDFs, audio;
//! docs/specs/capabilities.md §5) go out as content parts of the user message; a request without media is the plain
//! string body it always was.

use crate::errors;
use crate::hosted::{ERROR_BODY_CAP, MODELS_BODY_CAP, read_capped};
use crate::media_out::{MediaCollector, sniff_image};
use crate::models;
use crate::sse::{EventMapper, STREAM_IDLE_TIMEOUT, SseEvent, event_stream};
use futures::stream::BoxStream;
use mlc_auth::{AuthManager, Credential, consts};
use mlc_llm::{ChatBackend, ChatEvent, ChatRequest, Content, LlmError, LlmResult, MediaInput, Role, StopReason, Turn, Usage};
use mlc_protocol::attachment::human_size;
use mlc_protocol::media::{InputKind, MAX_INPUT_IMAGE_BYTES, MAX_INPUT_MEDIA_BYTES_PER_REQUEST, MAX_INPUT_MEDIA_PER_REQUEST, input_kind, sniff_media};
use mlc_protocol::{ModelInfo, ProviderId, ReasoningCaps};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

/// An answer that comes in one piece (images in base64).
const WHOLE_ANSWER_CAP: usize = 128 * 1024 * 1024;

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
    /// Models whose listing says they write images (asked for them with `modalities`), from the last `/models`.
    image_writers: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
}

/// What a richer `/models` entry says (Vercel AI Gateway; fields other endpoints leave out stay as they were): the
/// name, context window, output limit, what it reads and writes, tool use, reasoning and the per-token prices.
fn listed_facts(mut info: ModelInfo, entry: &Value) -> ModelInfo {
    let strs = |v: Option<&Value>| -> Vec<String> { v.and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default() };
    if let Some(name) = entry.get("name").and_then(Value::as_str).filter(|n| !n.trim().is_empty()) {
        info.display_name = name.trim().to_string();
    }
    if let Some(n) = entry.get("context_window").and_then(Value::as_u64).filter(|n| *n > 0) {
        info.context_window = u32::try_from(n).unwrap_or(u32::MAX);
    }
    if let Some(n) = entry.get("max_tokens").and_then(Value::as_u64).filter(|n| *n > 0) {
        info.caps.max_output = Some(u32::try_from(n).unwrap_or(u32::MAX));
    }
    let input = strs(entry.get("modalities").and_then(|m| m.get("input")));
    let output = strs(entry.get("modalities").and_then(|m| m.get("output")));
    let tags = strs(entry.get("tags"));
    let tag = |t: &str| tags.iter().any(|x| x == t);
    if !input.is_empty() {
        info.caps.vision = input.iter().any(|i| i == "image");
        info.caps.input_modalities = input;
    } else if tag("vision") {
        info.caps.vision = true;
    }
    if !output.is_empty() {
        info.caps.output_modalities = output;
    }
    // Requesty: `supports_*` flags, flat per-token prices and `max_output_tokens`.
    let flag = |k: &str| entry.get(k).and_then(Value::as_bool);
    if let Some(v) = flag("supports_vision") {
        info.caps.vision = v;
    }
    if flag("supports_image_generation") == Some(true) && info.caps.output_modalities.is_empty() {
        info.caps.output_modalities = vec!["text".into(), "image".into()];
    }
    if let Some(t) = flag("supports_tool_calling") {
        info.caps.tools = Some(t);
    }
    if flag("supports_reasoning") == Some(true) {
        info.supports_reasoning = true;
        info.caps.reasoning.supported = true;
    }
    if let Some(n) = entry.get("max_output_tokens").and_then(Value::as_u64).filter(|n| *n > 0) {
        info.caps.max_output = Some(u32::try_from(n).unwrap_or(u32::MAX));
    }
    if !tags.is_empty() || entry.get("supported_parameters").is_some() {
        let params = strs(entry.get("supported_parameters"));
        info.caps.tools = Some(tag("tool-use") || params.iter().any(|p| p == "tools"));
    }
    if tag("reasoning") {
        info.supports_reasoning = true;
        info.caps.reasoning.supported = true;
    }
    let flat = |k: &str| entry.get(k).and_then(Value::as_f64).filter(|f| f.is_finite() && *f >= 0.0).map(|f| (f * 1_000_000.0 * 1e6).round() / 1e6);
    if flat("input_price").is_some() || flat("output_price").is_some() {
        info.caps.price = Some(mlc_protocol::reasoning::ModelPrice { input: flat("input_price"), output: flat("output_price"), cache_read: None });
    }
    if let Some(p) = entry.get("pricing").filter(|p| p.is_object()) {
        let per_m = |k: &str| -> Option<f64> {
            let f = match p.get(k)? {
                Value::String(s) => s.trim().parse::<f64>().ok()?,
                Value::Number(n) => n.as_f64()?,
                _ => return None,
            };
            (f.is_finite() && f >= 0.0).then(|| (f * 1_000_000.0 * 1e6).round() / 1e6)
        };
        let price = mlc_protocol::reasoning::ModelPrice { input: per_m("input"), output: per_m("output"), cache_read: per_m("input_cache_read") };
        if price.input.is_some() || price.output.is_some() {
            info.caps.price = Some(price);
        }
    }
    info
}

/// A gateway's account refusal in one plain line (Vercel AI Gateway's free tier and card check), so the agent and the
/// coordinator see what to do instead of a JSON body. `None`: the usual mapping.
fn gateway_refusal(body: &str) -> Option<String> {
    if body.contains("Free tier users do not have access to this model") {
        return Some("The gateway's free credit does not cover this model: buy gateway credit (for Vercel: AI Gateway → Top up) or pick another model.".into());
    }
    if body.contains("customer_verification_required") {
        return Some("The gateway wants a credit card on the account before its free credit can be used (for Vercel: AI Gateway → add a card).".into());
    }
    None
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
            image_writers: Default::default(),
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
    fn request_body(&self, req: &ChatRequest) -> Value {
        let mut body = build_request_body_with_effort(req, self.effort_to_send(req).as_deref());
        let listed = self.image_writers.lock().unwrap().contains(&req.model);
        let known = self.models.iter().any(|m| m.id == req.model && mlc_protocol::media::wants_modality(&m.caps.output_modalities, "image"));
        if listed || known {
            // A model that writes images does so only when asked (Vercel AI Gateway, OpenRouter-style endpoints).
            body["modalities"] = json!(["text", "image"]);
        }
        body
    }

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
        if self.send_reasoning_effort { plain_level(req).map(str::to_string) } else { None }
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
        let text = read_capped(resp, MODELS_BODY_CAP, &cred.token).await?;
        if !status.is_success() {
            return Err(errors::from_http(status.as_u16(), None, &text));
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| LlmError::Protocol(e.to_string()))?;
        let mut out: Vec<ModelInfo> = v
            .get("data")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    // Only chat models: a listing that types its entries (Vercel: `language`, `image`, `embedding`, …).
                    .filter(|m| m.get("type").and_then(Value::as_str).is_none_or(|t| t == "language" || t == "chat"))
                    .filter(|m| m.get("api").and_then(Value::as_str).is_none_or(|a| a == "chat"))
                    .filter_map(|m| Some((m.get("id").and_then(Value::as_str)?, m)))
                    .map(|(id, entry)| match self.models.iter().find(|m| m.id == id) {
                        Some(known) => known.clone(),
                        None => listed_facts(models::lookup(&self.provider, &[], id), entry),
                    })
                    .collect()
            })
            .unwrap_or_default();
        *self.image_writers.lock().unwrap() =
            out.iter().filter(|m| mlc_protocol::media::wants_modality(&m.caps.output_modalities, "image")).map(|m| m.id.clone()).collect();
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

/// The request's level for an endpoint we know nothing about. `"on"` is Malachite's word for a model that thinks but
/// has no levels, not a level: Requesty answered 400 to it, so such a model gets no parameter and thinks as it does
/// by default. `"off"` is `"none"` on the wire.
fn plain_level(req: &ChatRequest) -> Option<&str> {
    match mlc_protocol::reasoning::request_effort(req.reasoning_effort.as_deref()) {
        Some("on" | "") => None,
        Some("off") => Some("none"),
        level => level,
    }
}

/// Builds the chat/completions request body; `send_reasoning_effort` passes the request's level through as is.
pub fn build_request_body(req: &ChatRequest, send_reasoning_effort: bool) -> Value {
    build_request_body_with_effort(req, if send_reasoning_effort { plain_level(req) } else { None })
}

/// Like [`build_request_body`] with the `reasoning_effort` value already decided (see [`level_to_send`]).
pub fn build_request_body_with_effort(req: &ChatRequest, effort: Option<&str>) -> Value {
    let plan = plan_media(&req.turns, chat_wire);
    let mut messages: Vec<Value> = Vec::new();
    if !req.system.is_empty() {
        messages.push(json!({"role":"system","content": req.system}));
    }
    for (ti, turn) in req.turns.iter().enumerate() {
        match turn.role {
            Role::User => {
                // Tool results must directly follow the assistant message with the calls.
                for c in &turn.content {
                    if let Content::ToolResult { call_id, output, .. } = c {
                        messages.push(json!({"role":"tool","tool_call_id": call_id,"content": output}));
                    }
                }
                if turn.content.iter().any(|c| matches!(c, Content::Media(_))) {
                    // Tool messages take only strings: a file a tool returned rides in this user message.
                    if let Some(content) = media_content(ti, turn, &plan) {
                        messages.push(json!({"role":"user","content": content}));
                    }
                } else {
                    let text: Vec<&str> = turn.content.iter().filter_map(|c| if let Content::Text { text } = c { Some(text.as_str()) } else { None }).collect();
                    if !text.is_empty() {
                        messages.push(json!({"role":"user","content": text.join("\n\n")}));
                    }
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

// ───────────────────────── input media (docs/specs/capabilities.md §5) ─────────────────────────

/// What happens to each media item of a request: sent (`Ok`, with what the encoder needs to send it) or replaced by
/// a note (`Err`, the reason, for [`media_note`]). Covers every `Content::Media` of a user turn.
#[derive(Debug)]
pub struct MediaPlan<T> {
    items: HashMap<(usize, usize), Result<T, String>>,
}

impl<T> MediaPlan<T> {
    /// The plan for content item `content` of turn `turn`; `None` when that is not media in a user turn.
    pub fn get(&self, turn: usize, content: usize) -> Option<&Result<T, String>> { self.items.get(&(turn, content)) }

    /// How many items are sent.
    pub fn sent(&self) -> usize { self.items.values().filter(|r| r.is_ok()).count() }

    /// How many items become notes.
    pub fn noted(&self) -> usize { self.items.len() - self.sent() }
}

/// Plans the media of a request within [`MAX_INPUT_MEDIA_PER_REQUEST`], [`MAX_INPUT_MEDIA_BYTES_PER_REQUEST`] and,
/// for images, [`MAX_INPUT_IMAGE_BYTES`]. `wire` says how the encoder sends one item, or why it cannot (that item
/// costs nothing). The newest turn is served first (the latest attachment or screenshot is the one that matters),
/// the items of one turn in order. What does not fit becomes a note: the request itself always goes out.
pub fn plan_media<T>(turns: &[Turn], wire: impl Fn(&MediaInput) -> Result<T, String>) -> MediaPlan<T> {
    let mut items = HashMap::new();
    let (mut count, mut bytes) = (0usize, 0usize);
    let request_cap = human_size(MAX_INPUT_MEDIA_BYTES_PER_REQUEST as u64);
    for (ti, turn) in turns.iter().enumerate().rev() {
        if turn.role != Role::User {
            continue;
        }
        for (ci, c) in turn.content.iter().enumerate() {
            let Content::Media(m) = c else { continue };
            let len = m.data.len();
            let size = human_size(len as u64);
            let planned = wire(m).and_then(|w| {
                // Rounded sizes can look equal to the limit: these two say "larger" instead.
                if len > MAX_INPUT_IMAGE_BYTES && is_image(m) {
                    Err(format!("an image can be at most {} and this one is larger", human_size(MAX_INPUT_IMAGE_BYTES as u64)))
                } else if len > MAX_INPUT_MEDIA_BYTES_PER_REQUEST {
                    Err(format!("one request carries at most {request_cap} of files and this one is larger"))
                } else if count >= MAX_INPUT_MEDIA_PER_REQUEST {
                    Err(format!("this request already carries {MAX_INPUT_MEDIA_PER_REQUEST} files; open it again in a later step if you need it"))
                } else if bytes + len > MAX_INPUT_MEDIA_BYTES_PER_REQUEST {
                    Err(format!("it is {size} and this request already carries {} of the {request_cap} it can; open it again in a later step if you need it", human_size(bytes as u64)))
                } else {
                    count += 1;
                    bytes += len;
                    Ok(w)
                }
            });
            items.insert((ti, ci), planned);
        }
    }
    MediaPlan { items }
}

/// The text that stands in for a media item that is not sent. `call_id`: the tool call that returned it.
pub fn media_note(name: &str, why: &str, call_id: Option<&str>) -> String {
    let name = shown_name(name, "file");
    match call_id {
        Some(id) => format!("(file returned by tool call {id}: {name}, not sent: {why})"),
        None => format!("({name} not sent: {why})"),
    }
}

/// The line that introduces a file a tool call returned, right before the file itself.
fn returned_by(call_id: &str, name: &str) -> String { format!("(file returned by tool call {call_id}: {})", shown_name(name, "file")) }

/// A file name as a note shows it: one line, at most 120 characters, never empty.
fn shown_name(name: &str, fallback: &str) -> String {
    let one: String = name.split_whitespace().collect::<Vec<_>>().join(" ").chars().filter(|c| !c.is_control()).take(120).collect();
    if one.is_empty() { fallback.to_string() } else { one }
}

fn is_image(m: &MediaInput) -> bool { sniff_image(head(m)).is_some() || input_kind(&m.mime, &m.name) == InputKind::Image }

/// The first KiB of a media item: enough for every signature checked here.
fn head(m: &MediaInput) -> &[u8] {
    let b = m.data.as_bytes();
    &b[..b.len().min(1024)]
}

/// How a media item goes into a Chat Completions message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatWire {
    /// An `image_url` part with a data URL of this type.
    Image(&'static str),
    /// A `file` part with a PDF data URL.
    Pdf,
    /// An `input_audio` part in this format (`wav` or `mp3`).
    Audio(&'static str),
}

/// What a media item is on the Chat Completions wire, or why it cannot go (the reason a note gives). The bytes decide
/// when their signature is unambiguous (so a data URL never claims a type its bytes are not), the declared type
/// otherwise. Providers take PNG, JPEG, WebP and GIF images, PDFs, and WAV or MP3 audio; anything else would fail
/// the whole request.
pub fn chat_wire(m: &MediaInput) -> Result<ChatWire, String> {
    if m.data.is_empty() {
        return Err("the file is empty".into());
    }
    let head = head(m);
    if let Some(mime) = sniff_image(head) {
        return match mime {
            "image/png" | "image/jpeg" | "image/webp" | "image/gif" => Ok(ChatWire::Image(mime)),
            other => Err(format!("{} images cannot be sent; PNG, JPEG, WebP and GIF can", format_label(other))),
        };
    }
    // A PDF's header may sit anywhere in its first KiB.
    if head.windows(5).any(|w| w == b"%PDF-") {
        return Ok(ChatWire::Pdf);
    }
    if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WAVE") {
        return Ok(ChatWire::Audio("wav"));
    }
    if head.starts_with(b"ID3") {
        return Ok(ChatWire::Audio("mp3"));
    }
    match input_kind(&m.mime, &m.name) {
        InputKind::Image => Err("it is not a PNG, JPEG, WebP or GIF image".into()),
        InputKind::Pdf => Err("it is not a valid PDF".into()),
        InputKind::Audio => match sniff_media(head) {
            // An MP3 without a tag starts with a frame; one with junk before its first frame still plays.
            Some("audio/mpeg") => Ok(ChatWire::Audio("mp3")),
            None if declared_mp3(m) => Ok(ChatWire::Audio("mp3")),
            Some(a) if a.starts_with("audio/") => Err(format!("{} audio cannot be sent; WAV and MP3 can", format_label(a))),
            _ => Err("its audio format is unknown; WAV and MP3 can be sent".into()),
        },
        InputKind::Office | InputKind::Text | InputKind::Other => Err("only images, PDFs and audio can be sent to the model as files".into()),
    }
}

fn declared_mp3(m: &MediaInput) -> bool {
    let mime = m.mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    matches!(mime.as_str(), "audio/mpeg" | "audio/mp3" | "audio/mpeg3" | "audio/x-mpeg-3") || m.name.to_ascii_lowercase().ends_with(".mp3")
}

/// `image/heic` → `HEIC`, `audio/mp4` → `M4A`.
fn format_label(mime: &str) -> String {
    match mime {
        "audio/mp4" => "M4A".into(),
        _ => mime.rsplit('/').next().unwrap_or(mime).trim_start_matches("x-").to_ascii_uppercase(),
    }
}

/// The content part of a media item.
fn media_part(m: &MediaInput, wire: ChatWire) -> Value {
    match wire {
        ChatWire::Image(mime) => json!({"type": "image_url", "image_url": {"url": m.data.data_url(mime)}}),
        ChatWire::Pdf => json!({"type": "file", "file": {"filename": pdf_filename(&m.name), "file_data": m.data.data_url("application/pdf")}}),
        ChatWire::Audio(format) => json!({"type": "input_audio", "input_audio": {"data": m.data.base64(), "format": format}}),
    }
}

/// The name a `file` part carries: the base name, ending in `.pdf` (APIs tell the type by it).
fn pdf_filename(name: &str) -> String {
    let base = shown_name(name.rsplit(['/', '\\']).next().unwrap_or(name), "document");
    if base.to_ascii_lowercase().ends_with(".pdf") { base } else { format!("{base}.pdf") }
}

/// Text joined the way plain user messages join it.
fn add_text(buf: &mut String, t: &str) {
    if t.is_empty() {
        return;
    }
    if !buf.is_empty() {
        buf.push_str("\n\n");
    }
    buf.push_str(t);
}

fn flush_text(parts: &mut Vec<Value>, buf: &mut String) {
    if !buf.is_empty() {
        parts.push(json!({"type": "text", "text": std::mem::take(buf)}));
    }
}

/// The content of the user message of turn `ti`, which has media: text and media parts in turn order, a file that
/// follows a tool result introduced by the call that returned it. A plain string when no media part is left (every
/// item became a note), so a text-only provider never sees an array; `None` when there is nothing to say.
fn media_content(ti: usize, turn: &Turn, plan: &MediaPlan<ChatWire>) -> Option<Value> {
    let mut parts: Vec<Value> = Vec::new();
    let mut text = String::new();
    let mut from_call: Option<&str> = None;
    for (ci, c) in turn.content.iter().enumerate() {
        match c {
            Content::ToolResult { call_id, .. } => from_call = Some(call_id.as_str()),
            Content::Text { text: t } => {
                from_call = None;
                add_text(&mut text, t);
            }
            Content::Media(m) => match plan.get(ti, ci) {
                Some(Ok(wire)) => {
                    if let Some(id) = from_call {
                        add_text(&mut text, &returned_by(id, &m.name));
                    }
                    flush_text(&mut parts, &mut text);
                    parts.push(media_part(m, *wire));
                }
                other => {
                    let why = other.and_then(|r| r.as_ref().err()).map_or("it could not be prepared", String::as_str);
                    add_text(&mut text, &media_note(&m.name, why, from_call));
                }
            },
            Content::Reasoning { .. } | Content::ToolCall { .. } => {}
        }
    }
    if parts.is_empty() {
        return (!text.is_empty()).then(|| json!(text));
    }
    flush_text(&mut parts, &mut text);
    Some(json!(parts))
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
        for c in std::mem::take(&mut self.calls).into_values() {
            let call_id = if c.id.is_empty() { crate::own_call_id("call_") } else { c.id };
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
        let mut body = self.request_body(&req);
        // An image writer is asked for one whole answer: some gateways (Requesty) return images only outside a stream.
        let whole = body.get("modalities").is_some();
        if whole {
            body["stream"] = json!(false);
            if let Some(o) = body.as_object_mut() {
                o.remove("stream_options");
            }
        }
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
            let text = read_capped(resp, ERROR_BODY_CAP, &cred.token).await.unwrap_or_default();
            if let Some(plain) = gateway_refusal(&text) {
                return Err(LlmError::Http { status: status.as_u16(), body: plain });
            }
            return Err(errors::from_http(status.as_u16(), retry.as_deref(), &text));
        }
        let sse = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).is_some_and(|t| t.contains("event-stream"));
        if whole && !sse {
            // One JSON answer: read it as a stream of one event (the mapper takes a whole `message` and its images).
            let text = read_capped(resp, WHOLE_ANSWER_CAP, &cred.token).await?;
            let one: Value = serde_json::from_str(&text).map_err(|e| LlmError::Protocol(format!("the answer is not JSON: {e}")))?;
            let framed = format!("data: {}\n\ndata: [DONE]\n\n", one);
            let bytes = futures::stream::once(async move { Ok::<_, std::convert::Infallible>(bytes::Bytes::from(framed)) });
            return Ok(event_stream(bytes, ChatCompletionsMapper::new(), self.idle_timeout));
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
    fn an_unknown_endpoint_gets_real_levels_only() {
        let auth = mlc_auth::AuthManager::new(vec![], std::sync::Arc::new(mlc_auth::MemoryTokenStore::new()));
        let gw = OpenAiCompatChat::new(ProviderId::Custom("requesty".into()), "http://127.0.0.1:9/v1", auth).with_reasoning_effort(true);
        let m = "google/gemini-nano-banana-3";
        assert_eq!(sent(&gw, m, Some("on")), None, "`on` is no level: Requesty refuses the whole request");
        assert_eq!(sent(&gw, m, None), None);
        assert_eq!(sent(&gw, m, Some("off")).as_deref(), Some("none"));
        for level in ["none", "low", "high", "max"] {
            assert_eq!(sent(&gw, m, Some(level)).as_deref(), Some(level));
        }
        assert!(build_request_body(&req(m, Some("on")), true).get("reasoning_effort").is_none());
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

    #[test]
    fn gateway_refusals_read_plainly() {
        let free = r#"{"error":{"message":"Free tier users do not have access to this model. Buy AI Gateway Credit at https://vercel.com/...","type":"forbidden"}}"#;
        assert!(gateway_refusal(free).unwrap().contains("free credit does not cover this model"));
        let card = r#"{"error":{"message":"To use free AI Gateway credit, add a credit card","type":"customer_verification_required"}}"#;
        assert!(gateway_refusal(card).unwrap().contains("credit card"));
        assert_eq!(gateway_refusal(r#"{"error":{"message":"bad request"}}"#), None);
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

    // ───────────── input media (docs/specs/capabilities.md §5) ─────────────

    /// The builder as it was before input media (commit 44ca377), word for word: a request without media must still
    /// produce exactly this.
    fn legacy_body(req: &ChatRequest, effort: Option<&str>) -> Value {
        let mut messages: Vec<Value> = Vec::new();
        if !req.system.is_empty() {
            messages.push(json!({"role":"system","content": req.system}));
        }
        for turn in &req.turns {
            match turn.role {
                Role::User => {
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
                    } else {
                        let mut m = json!({"role":"assistant","content": if text.is_empty() { Value::Null } else { json!(text) }});
                        if !calls.is_empty() {
                            m["tool_calls"] = json!(calls);
                        }
                        messages.push(m);
                    }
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

    fn b64(b: &[u8]) -> String {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(b)
    }

    /// A 1×1 PNG header (signature and IHDR), `tag` making each one distinct.
    fn png_bytes(tag: u8) -> Vec<u8> { vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, b'I', b'H', b'D', b'R', 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, tag] }

    fn png(name: &str) -> MediaInput { MediaInput::new("image/png", name, png_bytes(0)) }

    fn pdf(name: &str, len: usize) -> MediaInput {
        let mut b = b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n".to_vec();
        b.resize(len.max(b.len()), b' ');
        MediaInput::new("application/pdf", name, b)
    }

    fn wav() -> MediaInput {
        let mut b = b"RIFF\x24\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0data\0\0\0\0".to_vec();
        b.extend_from_slice(&[0, 0, 1, 0]);
        MediaInput::new("audio/wav", "note.wav", b)
    }

    fn media_req(turns: Vec<Turn>) -> ChatRequest { ChatRequest { turns, system: "sys".into(), ..req("m", None) } }

    fn last_user(body: &Value) -> Value { body["messages"].as_array().and_then(|m| m.iter().rev().find(|m| m["role"] == "user")).cloned().unwrap_or(Value::Null) }

    fn tool_def() -> mlc_protocol::ToolDef { mlc_protocol::ToolDef { name: "read_file".into(), description: "Read a file".into(), input_schema: json!({"type": "object"}) } }

    #[test]
    fn a_request_without_media_is_byte_identical_to_before() {
        let calls = Turn {
            role: Role::Assistant,
            content: vec![
                Content::Reasoning { text: "hm".into(), encrypted: Some("E".into()), id: Some("r1".into()) },
                Content::Text { text: "Looking.".into() },
                Content::ToolCall { call_id: "c1".into(), name: "read_file".into(), arguments: "{\"path\":\"a\"}".into() },
                Content::ToolCall { call_id: "c2".into(), name: "ls".into(), arguments: "{}".into() },
            ],
        };
        let results = Turn {
            role: Role::User,
            content: vec![
                Content::ToolResult { call_id: "c1".into(), output: "fn main(){}".into(), is_error: false },
                Content::ToolResult { call_id: "c2".into(), output: "boom".into(), is_error: true },
            ],
        };
        let reasoning_only = Turn { role: Role::Assistant, content: vec![Content::Reasoning { text: "x".into(), encrypted: None, id: None }] };
        let results_in_assistant = Turn {
            role: Role::Assistant,
            content: vec![
                Content::ToolCall { call_id: "c3".into(), name: "ls".into(), arguments: "".into() },
                Content::ToolResult { call_id: "c3".into(), output: "ok".into(), is_error: false },
            ],
        };
        let several_texts = Turn { role: Role::User, content: vec![Content::Text { text: "a".into() }, Content::Text { text: "".into() }, Content::Text { text: "b".into() }] };
        let empty_user = Turn { role: Role::User, content: vec![] };
        let conversations = vec![
            vec![Turn::user("hi")],
            vec![Turn::user("")],
            vec![Turn::user("fix it"), calls.clone(), results.clone(), Turn::assistant("Done."), Turn::user("thanks")],
            vec![Turn::user("x"), reasoning_only, results_in_assistant, several_texts, empty_user, Turn::assistant("")],
            vec![],
        ];
        for (i, turns) in conversations.into_iter().enumerate() {
            for system in ["", "You are Malachite."] {
                for effort in [None, Some("high")] {
                    let mut r = ChatRequest { turns: turns.clone(), system: system.into(), ..req("model-x", effort) };
                    for (tools, max) in [(vec![], None), (vec![tool_def()], Some(4096))] {
                        r.tools = tools;
                        r.max_output_tokens = max;
                        let now = serde_json::to_string(&build_request_body_with_effort(&r, effort)).unwrap();
                        let before = serde_json::to_string(&legacy_body(&r, effort)).unwrap();
                        assert_eq!(now, before, "conversation {i}, system {system:?}, effort {effort:?}");
                        assert!(!now.contains("\"image_url\"") && !now.contains("\"type\":\"text\""), "never an array: {now}");
                    }
                }
            }
        }
    }

    #[test]
    fn an_image_is_a_text_part_then_an_image_url_part() {
        let bytes = png_bytes(0);
        let body = build_request_body(&media_req(vec![Turn::user_with_media("What is on it?", vec![png("shot.png")])]), false);
        assert_eq!(
            body["messages"],
            json!([
                {"role": "system", "content": "sys"},
                {"role": "user", "content": [
                    {"type": "text", "text": "What is on it?"},
                    {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{}", b64(&bytes))}},
                ]},
            ])
        );
    }

    #[test]
    fn a_pdf_is_a_file_part_named_like_a_pdf() {
        let doc = pdf("specs/Plan.PDF", 64);
        let url = format!("data:application/pdf;base64,{}", b64(doc.data.as_bytes()));
        let body = build_request_body(&media_req(vec![Turn::user_with_media("Summarize", vec![doc])]), false);
        assert_eq!(
            last_user(&body)["content"],
            json!([{"type": "text", "text": "Summarize"}, {"type": "file", "file": {"filename": "Plan.PDF", "file_data": url}}])
        );
        // A name without the extension gets one; no name at all still names a PDF.
        for (name, want) in [("quarterly report", "quarterly report.pdf"), ("", "document.pdf"), ("a\nb.pdf", "a b.pdf")] {
            let body = build_request_body(&media_req(vec![Turn::user_with_media("x", vec![pdf(name, 32)])]), false);
            assert_eq!(last_user(&body)["content"][1]["file"]["filename"], want, "{name:?}");
        }
    }

    #[test]
    fn audio_is_input_audio_in_wav_or_mp3() {
        let w = wav();
        let tagged = MediaInput::new("audio/mpeg", "talk.mp3", b"ID3\x04\0\0\0\0\0\0\xFF\xFB\x90\x00".to_vec());
        // An untagged MP3 starts with a frame header; one the sniffer cannot place is taken at its word.
        let framed = MediaInput::new("audio/mpeg", "raw.mp3", vec![0xFF, 0xFB, 0x90, 0x64, 0, 0, 0, 0]);
        let junk_first = MediaInput::new("audio/mpeg", "odd.mp3", vec![0, 0, 0xFF, 0xFB, 0x90]);
        let body = build_request_body(&media_req(vec![Turn::user_with_media("Transcribe", vec![w.clone(), tagged.clone(), framed.clone(), junk_first.clone()])]), false);
        assert_eq!(
            last_user(&body)["content"],
            json!([
                {"type": "text", "text": "Transcribe"},
                {"type": "input_audio", "input_audio": {"data": b64(w.data.as_bytes()), "format": "wav"}},
                {"type": "input_audio", "input_audio": {"data": b64(tagged.data.as_bytes()), "format": "mp3"}},
                {"type": "input_audio", "input_audio": {"data": b64(framed.data.as_bytes()), "format": "mp3"}},
                {"type": "input_audio", "input_audio": {"data": b64(junk_first.data.as_bytes()), "format": "mp3"}},
            ])
        );
    }

    #[test]
    fn the_data_url_names_the_type_the_bytes_are() {
        let jpeg = MediaInput::new("image/png", "photo.png", vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 0x10, b'J', b'F', b'I', b'F']);
        let body = build_request_body(&media_req(vec![Turn::user_with_media("", vec![jpeg])]), false);
        let content = &last_user(&body)["content"];
        assert_eq!(content.as_array().map(Vec::len), Some(1), "an empty text sends no empty text part: {content}");
        assert!(content[0]["image_url"]["url"].as_str().unwrap().starts_with("data:image/jpeg;base64,/9j/"), "{content}");
        // Bytes that are plainly a PDF go as one whatever the declared type.
        let mislabeled = MediaInput { mime: "application/octet-stream".into(), ..pdf("blob", 40) };
        assert_eq!(chat_wire(&mislabeled), Ok(ChatWire::Pdf));
    }

    #[test]
    fn files_a_tool_returned_follow_the_tool_messages() {
        let calls = Turn {
            role: Role::Assistant,
            content: vec![
                Content::ToolCall { call_id: "c1".into(), name: "read_file".into(), arguments: "{\"path\":\"shot.png\"}".into() },
                Content::ToolCall { call_id: "c2".into(), name: "read_file".into(), arguments: "{\"path\":\"spec.pdf\"}".into() },
                Content::ToolCall { call_id: "c3".into(), name: "ls".into(), arguments: "{}".into() },
            ],
        };
        let doc = pdf("spec.pdf", 40);
        let results = Turn {
            role: Role::User,
            content: vec![
                Content::ToolResult { call_id: "c1".into(), output: "(image shown below)".into(), is_error: false },
                Content::Media(png("shot.png")),
                Content::ToolResult { call_id: "c2".into(), output: "(PDF shown below)".into(), is_error: false },
                Content::Media(doc.clone()),
                Content::ToolResult { call_id: "c3".into(), output: "a b".into(), is_error: false },
            ],
        };
        let body = build_request_body(&media_req(vec![Turn::user("look"), calls, results]), false);
        let msgs = body["messages"].as_array().unwrap();
        let roles: Vec<&str> = msgs.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["system", "user", "assistant", "tool", "tool", "tool", "user"]);
        assert_eq!(msgs[3], json!({"role": "tool", "tool_call_id": "c1", "content": "(image shown below)"}), "tool messages stay strings");
        assert_eq!(
            msgs[6]["content"],
            json!([
                {"type": "text", "text": "(file returned by tool call c1: shot.png)"},
                {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{}", b64(&png_bytes(0)))}},
                {"type": "text", "text": "(file returned by tool call c2: spec.pdf)"},
                {"type": "file", "file": {"filename": "spec.pdf", "file_data": format!("data:application/pdf;base64,{}", b64(doc.data.as_bytes()))}},
            ])
        );
        // Text after the results is the user's own again: a file after it is not attributed to a call.
        let mixed = Turn {
            role: Role::User,
            content: vec![
                Content::ToolResult { call_id: "c1".into(), output: "ok".into(), is_error: false },
                Content::Text { text: "And this one:".into() },
                Content::Media(png("mine.png")),
            ],
        };
        let content = last_user(&build_request_body(&media_req(vec![mixed]), false))["content"].clone();
        assert_eq!(content[0], json!({"type": "text", "text": "And this one:"}));
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(content.as_array().map(Vec::len), Some(2));
    }

    #[test]
    fn what_cannot_be_sent_is_a_note_and_a_message_of_notes_stays_a_string() {
        let heic = MediaInput::new("image/heic", "IMG_1.heic", b"\0\0\0\x18ftypheic\0\0\0\0".to_vec());
        let ogg = MediaInput::new("audio/ogg", "memo.ogg", b"OggS\0\x02\0\0".to_vec());
        let m4a = MediaInput::new("audio/mp4", "memo.m4a", b"\0\0\0\x20ftypM4A \0\0\0\0".to_vec());
        let video = MediaInput::new("video/mp4", "clip.mp4", b"\0\0\0\x20ftypisom\0\0\0\0".to_vec());
        let text = MediaInput::new("text/plain", "notes.txt", b"hello".to_vec());
        let empty = MediaInput::new("image/png", "blank.png", Vec::<u8>::new());
        let fake = MediaInput::new("image/png", "fake.png", b"\x89PNG not really".to_vec());
        let not_pdf = MediaInput::new("application/pdf", "broken.pdf", b"<html>".to_vec());
        let unknown_audio = MediaInput::new("audio/x-wav", "bad.wav", b"\0\0\0\0".to_vec());
        let body = build_request_body(&media_req(vec![Turn::user_with_media("See these", vec![heic, ogg, m4a, video, text, empty, fake, not_pdf, unknown_audio])]), false);
        let want = [
            "See these",
            "(IMG_1.heic not sent: HEIC images cannot be sent; PNG, JPEG, WebP and GIF can)",
            "(memo.ogg not sent: OGG audio cannot be sent; WAV and MP3 can)",
            "(memo.m4a not sent: M4A audio cannot be sent; WAV and MP3 can)",
            "(clip.mp4 not sent: only images, PDFs and audio can be sent to the model as files)",
            "(notes.txt not sent: only images, PDFs and audio can be sent to the model as files)",
            "(blank.png not sent: the file is empty)",
            "(fake.png not sent: it is not a PNG, JPEG, WebP or GIF image)",
            "(broken.pdf not sent: it is not a valid PDF)",
            "(bad.wav not sent: its audio format is unknown; WAV and MP3 can be sent)",
        ]
        .join("\n\n");
        assert_eq!(last_user(&body)["content"], json!(want), "a plain string: nothing but text is left");
        // A file a tool returned that cannot go says which call it came from.
        let results = Turn {
            role: Role::User,
            content: vec![Content::ToolResult { call_id: "c9".into(), output: "here".into(), is_error: false }, Content::Media(MediaInput::new("audio/ogg", "a.ogg", b"OggS\0".to_vec()))],
        };
        let body = build_request_body(&media_req(vec![results]), false);
        assert_eq!(body["messages"][1], json!({"role": "tool", "tool_call_id": "c9", "content": "here"}));
        assert_eq!(body["messages"][2], json!({"role": "user", "content": "(file returned by tool call c9: a.ogg, not sent: OGG audio cannot be sent; WAV and MP3 can)"}));
    }

    #[test]
    fn at_most_eight_files_go_and_the_newest_turn_comes_first() {
        let shots = |prefix: &str, n: u8| (0..n).map(|i| MediaInput::new("image/png", format!("{prefix}{i}.png"), png_bytes(i))).collect::<Vec<_>>();
        // One turn of ten: the first eight in order, then notes.
        let body = build_request_body(&media_req(vec![Turn::user_with_media("ten", shots("s", 10))]), false);
        let content = last_user(&body)["content"].as_array().cloned().unwrap();
        assert_eq!(content.iter().filter(|p| p["type"] == "image_url").count(), 8);
        assert_eq!(
            content.last().unwrap()["text"],
            "(s8.png not sent: this request already carries 8 files; open it again in a later step if you need it)\n\n(s9.png not sent: this request already carries 8 files; open it again in a later step if you need it)"
        );
        // Two turns of five: the later turn keeps all five, the earlier one its first three.
        let turns = vec![Turn::user_with_media("old", shots("old", 5)), Turn::assistant("ok"), Turn::user_with_media("new", shots("new", 5))];
        let r = media_req(turns);
        let plan = plan_media(&r.turns, chat_wire);
        assert_eq!((plan.sent(), plan.noted()), (8, 2));
        let body = build_request_body(&r, false);
        let count = |m: &Value| m["content"].as_array().map_or(0, |c| c.iter().filter(|p| p["type"] == "image_url").count());
        assert_eq!((count(&body["messages"][1]), count(&body["messages"][3])), (3, 5));
        assert!(body["messages"][1]["content"].as_array().unwrap().last().unwrap()["text"].as_str().unwrap().starts_with("(old3.png not sent"));
    }

    #[test]
    fn the_byte_limits_leave_notes_and_smaller_files_still_fit() {
        const MIB: usize = 1024 * 1024;
        // 10 MiB + 3 MiB passes the 12 MiB of a request: the 3 MiB file is a note, the small image after it still goes.
        let r = media_req(vec![Turn::user_with_media("docs", vec![pdf("big.pdf", 10 * MIB), pdf("mid.pdf", 3 * MIB), png("small.png")])]);
        let content = last_user(&build_request_body(&r, false))["content"].clone();
        let kinds: Vec<&str> = content.as_array().unwrap().iter().map(|p| p["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["text", "file", "text", "image_url"]);
        assert_eq!(content[2]["text"], "(mid.pdf not sent: it is 3.0 MB and this request already carries 10 MB of the 12 MB it can; open it again in a later step if you need it)");
        // One file over the request limit, one image over the image limit.
        let huge = pdf("huge.pdf", 13 * MIB);
        let mut big = png_bytes(1);
        big.resize(MAX_INPUT_IMAGE_BYTES + 1, 0);
        let r = media_req(vec![Turn::user_with_media("", vec![huge, MediaInput::new("image/png", "big.png", big)])]);
        assert_eq!(
            last_user(&build_request_body(&r, false))["content"],
            "(huge.pdf not sent: one request carries at most 12 MB of files and this one is larger)\n\n(big.png not sent: an image can be at most 3.6 MB and this one is larger)"
        );
        // Exactly at the limits is fine.
        let mut edge = png_bytes(2);
        edge.resize(MAX_INPUT_IMAGE_BYTES, 0);
        let r = media_req(vec![Turn::user_with_media("", vec![MediaInput::new("image/png", "edge.png", edge), pdf("rest.pdf", MAX_INPUT_MEDIA_BYTES_PER_REQUEST - MAX_INPUT_IMAGE_BYTES)])]);
        assert_eq!(plan_media(&r.turns, chat_wire).sent(), 2);
    }

    #[test]
    fn notes_cost_nothing_and_assistant_media_is_left_out() {
        // Eight files that cannot go do not use up the eight a request carries.
        let mut items: Vec<MediaInput> = (0..8).map(|i| MediaInput::new("audio/ogg", format!("m{i}.ogg"), b"OggS".to_vec())).collect();
        items.push(png("real.png"));
        let plan = plan_media(&[Turn::user_with_media("x", items)], chat_wire);
        assert_eq!((plan.sent(), plan.noted()), (1, 8));
        // Media is for user turns: an assistant turn that somehow has some is replayed as before.
        let with = Turn { role: Role::Assistant, content: vec![Content::Text { text: "Here.".into() }, Content::Media(png("x.png"))] };
        let r = media_req(vec![Turn::user("hi"), with]);
        assert_eq!(build_request_body(&r, false), legacy_body(&r, None));
        assert!(plan_media(&r.turns, chat_wire).get(1, 1).is_none());
    }

    #[test]
    fn xai_and_custom_endpoints_send_the_same_parts() {
        let r = ChatRequest { turns: vec![Turn::user_with_media("look", vec![png("a.png")])], ..req("grok-4.7", Some("high")) };
        let xai = OpenAiCompatChat::xai(auth()).request_body(&r);
        assert_eq!(xai["messages"][0]["content"][1]["type"], "image_url");
        assert_eq!(xai["reasoning_effort"], "high", "the reasoning level is untouched");
        let custom = OpenAiCompatChat::new(ProviderId::Custom("local".into()), "http://127.0.0.1:1/v1", auth()).request_body(&r);
        assert_eq!(custom["messages"], xai["messages"]);
    }

    #[test]
    fn hostile_names_and_bytes_never_panic() {
        let names = ["", "\n\n", "../../etc/passwd", &"x".repeat(10_000), "名前.pdf", "a\u{0}b.png"];
        let datas: [&[u8]; 8] = [b"", b"\x89", b"%PDF", b"%PDF-", b"RIFF", b"RIFF\0\0\0\0WAVE", b"ID3", &[0xFF; 3]];
        for name in names {
            for data in datas {
                for mime in ["", "image/png", "application/pdf", "audio/mpeg", "audio/wav", "video/mp4", "x/y;z"] {
                    let m = MediaInput::new(mime, name, data);
                    let _ = chat_wire(&m);
                    let body = build_request_body(&media_req(vec![Turn::user_with_media("t", vec![m])]), false);
                    assert_eq!(body["messages"][1]["role"], "user");
                }
            }
        }
        assert_eq!(media_note(&"y".repeat(500), "why", None).chars().count(), 120 + "( not sent: why)".len());
    }
}
