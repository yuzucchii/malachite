//! The runner's line protocol (gemini.md §8) and the mapping of ADK events to [`AgentEvent`]s.
//!
//! In (stdin, one JSON object per line): `{"type":"user","text":…,"media":[{"mime":…,"data":<base64>}]}` and
//! `{"type":"interrupt"}`. Out (stdout): `ready`, `event` (an ADK `Event` as `/run_sse` sends it: camelCase, no
//! nulls), `turn_done`, `fatal`.
//!
//! Mapping: `partial` text parts are [`AgentEvent::TextDelta`], `thought` parts [`AgentEvent::ReasoningDelta`]; the
//! final event of a model response repeats its text and is dropped when partials were seen. `functionCall` →
//! [`AgentEvent::ToolCall`], `functionResponse` → [`AgentEvent::ToolResult`] (each once per id). `usageMetadata` of
//! the final events is summed and sent once before [`AgentEvent::TurnDone`]; `errorCode`/`errorMessage` end the
//! turn with that error. Unknown fields are ignored.

use mlc_llm::{AgentEvent, MediaInput, Usage};
use mlc_protocol::media::{input_kind, InputKind, MAX_INPUT_MEDIA_BYTES_PER_REQUEST, MAX_INPUT_MEDIA_PER_REQUEST};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;

/// Longest stdout line accepted from the runner; a longer one ends the turn and stops the process.
pub const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

/// One line from the runner.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Incoming {
    Ready {
        session_id: String,
        #[serde(default)]
        adk_version: Option<String>,
    },
    Event {
        event: Value,
    },
    TurnDone {
        #[serde(default)]
        error: Option<String>,
    },
    Fatal {
        message: String,
    },
    #[serde(other)]
    Unknown,
}

/// What one line became.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Mapped {
    pub events: Vec<AgentEvent>,
    /// The runner said it cannot go on (`fatal`): the process is about to exit.
    pub fatal: Option<String>,
    /// The line broke the protocol: the turn has ended with an error and the process must be stopped.
    pub stop: bool,
    /// `ready` named the ADK version.
    pub adk_version: Option<String>,
}

/// Maps runner lines to agent events; holds the state of the current turn.
#[derive(Debug, Default)]
pub struct StreamMapper {
    partial_text: bool,
    partial_thought: bool,
    calls: HashSet<String>,
    results: HashSet<String>,
    usage: Option<Usage>,
    error: Option<String>,
    unnamed: u64,
}

impl StreamMapper {
    pub fn new() -> Self { Self::default() }

    /// Forget the current turn (a new one starts, or the process was restarted).
    pub fn reset(&mut self) {
        let unnamed = self.unnamed;
        *self = Self { unnamed, ..Self::default() };
    }

    /// A line longer than [`MAX_LINE_BYTES`] came: the turn ends with an error, the process stops.
    pub fn oversize(&mut self) -> Mapped {
        self.reset();
        Mapped {
            events: vec![AgentEvent::TurnDone { error: Some(format!("The ADK runner sent a line over {} MiB.", MAX_LINE_BYTES >> 20)) }],
            stop: true,
            ..Default::default()
        }
    }

    pub fn map_line(&mut self, line: &str) -> Mapped {
        let line = line.trim();
        if line.is_empty() {
            return Mapped::default();
        }
        let incoming: Incoming = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                self.reset();
                return Mapped {
                    events: vec![AgentEvent::TurnDone { error: Some("The ADK runner sent a line that is not JSON.".into()) }],
                    stop: true,
                    ..Default::default()
                };
            }
        };
        match incoming {
            Incoming::Ready { session_id, adk_version } => Mapped {
                events: vec![AgentEvent::SessionStarted { session_id }],
                adk_version,
                ..Default::default()
            },
            Incoming::Event { event } => Mapped { events: self.map_event(&event), ..Default::default() },
            Incoming::TurnDone { error } => {
                let mut events = Vec::new();
                if let Some(u) = self.usage.take() {
                    events.push(AgentEvent::Usage(u));
                }
                let error = error.filter(|e| !e.trim().is_empty()).or_else(|| self.error.take()).map(plain_error);
                events.push(AgentEvent::TurnDone { error });
                self.reset();
                Mapped { events, ..Default::default() }
            }
            Incoming::Fatal { message } => Mapped { fatal: Some(message), ..Default::default() },
            Incoming::Unknown => Mapped::default(),
        }
    }

    fn map_event(&mut self, ev: &Value) -> Vec<AgentEvent> {
        let mut out = Vec::new();
        if ev.get("author").and_then(Value::as_str) == Some("user") {
            return out;
        }
        let partial = ev.get("partial").and_then(Value::as_bool) == Some(true);
        let parts = ev.pointer("/content/parts").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
        for part in parts {
            if let Some(text) = part.get("text").and_then(Value::as_str)
                && !text.is_empty()
            {
                let thought = part.get("thought").and_then(Value::as_bool) == Some(true);
                match (thought, partial) {
                    (true, true) => {
                        self.partial_thought = true;
                        out.push(AgentEvent::ReasoningDelta { text: text.into() });
                    }
                    (false, true) => {
                        self.partial_text = true;
                        out.push(AgentEvent::TextDelta { text: text.into() });
                    }
                    (true, false) if !self.partial_thought => out.push(AgentEvent::ReasoningDelta { text: text.into() }),
                    (false, false) if !self.partial_text => out.push(AgentEvent::TextDelta { text: text.into() }),
                    _ => {}
                }
            }
            if let Some(fc) = part.get("functionCall") {
                let id = self.id_of(fc);
                if self.calls.insert(id.clone()) {
                    let name = fc.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
                    let input = fc.get("args").cloned().filter(|a| !a.is_null()).unwrap_or_else(|| json!({}));
                    out.push(AgentEvent::ToolCall { call_id: id, name, input });
                }
            }
            if let Some(fr) = part.get("functionResponse") {
                let id = self.id_of(fr);
                if self.results.insert(id.clone()) {
                    let (output, is_error) = response_text(fr.get("response").unwrap_or(&Value::Null));
                    out.push(AgentEvent::ToolResult { call_id: id, output, is_error });
                }
            }
        }
        if !partial {
            // The final event closes one model response; the next response streams its own partials.
            self.partial_text = false;
            self.partial_thought = false;
            if let Some(u) = ev.get("usageMetadata") {
                let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
                let acc = self.usage.get_or_insert_with(Usage::default);
                acc.input_tokens += n("promptTokenCount") + n("toolUsePromptTokenCount");
                acc.output_tokens += n("candidatesTokenCount") + n("thoughtsTokenCount");
                acc.cached_tokens += n("cachedContentTokenCount");
            }
        }
        let code = ev.get("errorCode").and_then(Value::as_str).filter(|s| !s.is_empty());
        let message = ev.get("errorMessage").and_then(Value::as_str).filter(|s| !s.is_empty());
        if self.error.is_none() && (code.is_some() || message.is_some()) {
            self.error = Some(match (message, code) {
                (Some(m), Some(c)) => format!("{m} ({c})"),
                (Some(m), None) => m.to_string(),
                (None, Some(c)) => format!("The model stopped: {c}"),
                (None, None) => unreachable!(),
            });
        }
        out
    }

    fn id_of(&mut self, v: &Value) -> String {
        match v.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            Some(id) => id.to_string(),
            None => {
                self.unnamed += 1;
                format!("adk-call-{}", self.unnamed)
            }
        }
    }
}

/// What the owner reads when Google rate-limits the project and google-genai's retries in the runner ran out.
pub const RATE_LIMITED: &str = "Google is rate-limiting this project (429); it will retry on the next message.";

/// A turn's error in plain words: a 429 / `RESOURCE_EXHAUSTED` (an `errorCode`, or the raw Python exception of an
/// older runner) becomes [`RATE_LIMITED`]; anything else is kept.
pub fn plain_error(error: String) -> String {
    if error.contains("RESOURCE_EXHAUSTED") || error.contains("_ResourceExhaustedError") || error.starts_with("ClientError: 429") {
        RATE_LIMITED.to_string()
    } else {
        error
    }
}

/// The text of a `functionResponse.response` and whether it is an error. An MCP tool's response is its
/// `CallToolResult` (`content[]`, `is_error` in ADK 2.x, `isError` before); a function tool's is a dict.
fn response_text(resp: &Value) -> (String, bool) {
    let is_error = resp.get("error").is_some_and(|e| !e.is_null())
        || resp.get("is_error").and_then(Value::as_bool) == Some(true)
        || resp.get("isError").and_then(Value::as_bool) == Some(true);
    let text = if let Some(items) = resp.get("content").and_then(Value::as_array) {
        items
            .iter()
            .map(|i| match i.get("text").and_then(Value::as_str) {
                Some(t) => t.to_string(),
                None => format!("[{}]", i.get("type").and_then(Value::as_str).unwrap_or("content")),
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else if let Some(s) = resp.get("result").and_then(Value::as_str) {
        s.to_string()
    } else if let Some(e) = resp.get("error") {
        e.as_str().map(str::to_string).unwrap_or_else(|| e.to_string())
    } else if let Some(s) = resp.as_str() {
        s.to_string()
    } else {
        resp.to_string()
    };
    (text, is_error)
}

/// The stdin line of a user turn. Images, PDFs and audio go inline (Gemini reads them natively); other files and
/// anything past the request limits are named in a note after the text.
pub fn user_line(text: &str, media: &[MediaInput]) -> String {
    let mut items = Vec::new();
    let mut left_out = Vec::new();
    let mut bytes = 0usize;
    for m in media {
        let kind = input_kind(&m.mime, &m.name);
        if !matches!(kind, InputKind::Image | InputKind::Pdf | InputKind::Audio) {
            left_out.push(format!("{} (not an image, PDF or audio)", m.name));
        } else if items.len() >= MAX_INPUT_MEDIA_PER_REQUEST || bytes + m.data.len() > MAX_INPUT_MEDIA_BYTES_PER_REQUEST {
            left_out.push(format!("{} (over the request limit)", m.name));
        } else {
            bytes += m.data.len();
            items.push(json!({"mime": m.mime, "data": m.data.base64()}));
        }
    }
    let mut text = text.to_string();
    if !left_out.is_empty() {
        text.push_str(&format!("\n\n[Not attached: {}.]", left_out.join("; ")));
    }
    let mut line = json!({"type": "user", "text": text});
    if !items.is_empty() {
        line["media"] = Value::Array(items);
    }
    line.to_string()
}

/// The stdin line that interrupts the running turn.
pub fn interrupt_line() -> String { json!({"type": "interrupt"}).to_string() }

#[cfg(test)]
mod tests {
    use super::*;

    fn map_all(lines: &[Value]) -> Vec<AgentEvent> {
        let mut m = StreamMapper::new();
        lines.iter().flat_map(|l| m.map_line(&l.to_string()).events).collect()
    }

    fn ev(e: Value) -> Value { json!({"type": "event", "event": e}) }

    #[test]
    fn partial_text_and_thoughts_stream_and_the_final_repeat_is_dropped() {
        let got = map_all(&[
            json!({"type":"ready","session_id":"s1","adk_version":"2.11.0"}),
            ev(json!({"author":"malachite","partial":true,"content":{"role":"model","parts":[{"text":"plan","thought":true}]}})),
            ev(json!({"author":"malachite","partial":true,"content":{"role":"model","parts":[{"text":"Hi "}]}})),
            ev(json!({"author":"malachite","partial":true,"content":{"role":"model","parts":[{"text":"there"}]}})),
            ev(json!({"author":"malachite","content":{"role":"model","parts":[{"text":"plan","thought":true},{"text":"Hi there"}]},
                      "usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":4,"thoughtsTokenCount":2,"cachedContentTokenCount":6},
                      "someNewField":{"x":1}})),
            json!({"type":"turn_done","error":null}),
        ]);
        assert_eq!(got, vec![
            AgentEvent::SessionStarted { session_id: "s1".into() },
            AgentEvent::ReasoningDelta { text: "plan".into() },
            AgentEvent::TextDelta { text: "Hi ".into() },
            AgentEvent::TextDelta { text: "there".into() },
            AgentEvent::Usage(Usage { input_tokens: 10, output_tokens: 6, cached_tokens: 6 }),
            AgentEvent::TurnDone { error: None },
        ]);
    }

    #[test]
    fn a_final_event_without_partials_carries_its_text() {
        let got = map_all(&[
            ev(json!({"content":{"parts":[{"text":"why","thought":true},{"text":"whole answer"}]}})),
            json!({"type":"turn_done"}),
        ]);
        assert_eq!(got, vec![
            AgentEvent::ReasoningDelta { text: "why".into() },
            AgentEvent::TextDelta { text: "whole answer".into() },
            AgentEvent::TurnDone { error: None },
        ]);
    }

    #[test]
    fn tool_calls_and_results_map_once_per_id_and_usage_sums_over_responses() {
        let got = map_all(&[
            ev(json!({"partial":true,"content":{"parts":[{"text":"Let me look."}]}})),
            ev(json!({"content":{"parts":[{"text":"Let me look."},{"functionCall":{"id":"c1","name":"bash","args":{"command":"ls"}}}]},
                      "usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":1}})),
            ev(json!({"author":"malachite","content":{"role":"user","parts":[{"functionResponse":{"id":"c1","name":"bash",
                      "response":{"content":[{"type":"text","text":"a.txt"},{"type":"image"}],"is_error":false}}}]}})),
            ev(json!({"content":{"parts":[{"functionCall":{"id":"c2","name":"read_file","args":null}}]}})),
            ev(json!({"content":{"parts":[{"functionCall":{"id":"c2","name":"read_file","args":null}}]}})),
            ev(json!({"content":{"parts":[{"functionResponse":{"id":"c2","name":"read_file","response":{"error":"denied by policy"}}}]}})),
            ev(json!({"content":{"parts":[{"functionResponse":{"name":"x","response":{"result":"ok","isError":true}}}]}})),
            ev(json!({"partial":true,"content":{"parts":[{"text":"Done"}]}})),
            ev(json!({"content":{"parts":[{"text":"Done"}]},"usageMetadata":{"promptTokenCount":9,"candidatesTokenCount":2}})),
            json!({"type":"turn_done","error":null}),
        ]);
        assert_eq!(got, vec![
            AgentEvent::TextDelta { text: "Let me look.".into() },
            AgentEvent::ToolCall { call_id: "c1".into(), name: "bash".into(), input: json!({"command":"ls"}) },
            AgentEvent::ToolResult { call_id: "c1".into(), output: "a.txt\n[image]".into(), is_error: false },
            AgentEvent::ToolCall { call_id: "c2".into(), name: "read_file".into(), input: json!({}) },
            AgentEvent::ToolResult { call_id: "c2".into(), output: "denied by policy".into(), is_error: true },
            AgentEvent::ToolResult { call_id: "adk-call-1".into(), output: "ok".into(), is_error: true },
            AgentEvent::TextDelta { text: "Done".into() },
            AgentEvent::Usage(Usage { input_tokens: 14, output_tokens: 3, cached_tokens: 0 }),
            AgentEvent::TurnDone { error: None },
        ]);
    }

    #[test]
    fn an_error_event_ends_the_turn_with_its_message() {
        let got = map_all(&[
            ev(json!({"errorCode":"RESOURCE_EXHAUSTED","errorMessage":"Resource exhausted, please try again later."})),
            json!({"type":"turn_done","error":null}),
            ev(json!({"errorCode":"SAFETY"})),
            json!({"type":"turn_done","error":"runner said so"}),
        ]);
        assert_eq!(got, vec![
            AgentEvent::TurnDone { error: Some(RATE_LIMITED.into()) },
            AgentEvent::TurnDone { error: Some("runner said so".into()) },
        ]);
        let got = map_all(&[ev(json!({"errorCode":"SAFETY"})), json!({"type":"turn_done"})]);
        assert_eq!(got, vec![AgentEvent::TurnDone { error: Some("The model stopped: SAFETY".into()) }]);
    }

    #[test]
    fn bad_lines_stop_and_unknown_ones_are_ignored() {
        let mut m = StreamMapper::new();
        assert_eq!(m.map_line(r#"{"type":"something_new","x":1}"#), Mapped::default());
        assert_eq!(m.map_line("   "), Mapped::default());
        let bad = m.map_line("Traceback (most recent call last):");
        assert!(bad.stop);
        assert!(matches!(&bad.events[..], [AgentEvent::TurnDone { error: Some(e) }] if e.contains("not JSON")));
        let big = m.oversize();
        assert!(big.stop);
        let f = m.map_line(r#"{"type":"fatal","message":"No module named 'google.adk'"}"#);
        assert_eq!(f.fatal.as_deref(), Some("No module named 'google.adk'"));
        assert!(f.events.is_empty());
    }

    #[test]
    fn the_user_line_inlines_images_and_names_the_rest() {
        let png = MediaInput::new("image/png", "a.png", b"\x89PNG....".to_vec());
        let zip = MediaInput::new("application/zip", "b.zip", b"PK".to_vec());
        let line: Value = serde_json::from_str(&user_line("look {here}", &[png.clone(), zip])).unwrap();
        assert_eq!(line["type"], "user");
        assert_eq!(line["text"], "look {here}\n\n[Not attached: b.zip (not an image, PDF or audio).]");
        assert_eq!(line["media"], json!([{"mime":"image/png","data":png.data.base64()}]));
        let plain: Value = serde_json::from_str(&user_line("hi", &[])).unwrap();
        assert_eq!(plain, json!({"type":"user","text":"hi"}));
        assert_eq!(interrupt_line(), r#"{"type":"interrupt"}"#);
    }
}
