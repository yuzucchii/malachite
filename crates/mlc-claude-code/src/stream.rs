//! Mapping of `claude -p --output-format stream-json` lines to [`AgentEvent`]s.
//!
//! The mapper is pure (no I/O) so it can be unit-tested with canned lines.
//!
//! Message kinds handled:
//! * `system` / `init`       → [`AgentEvent::SessionStarted`] (once per session id)
//! * `stream_event`          → text / thinking deltas (with `--include-partial-messages`)
//! * `assistant`             → `tool_use` blocks → [`AgentEvent::ToolCall`]; text / thinking
//!   blocks only when they were not already streamed as partial deltas
//! * `user`                  → `tool_result` blocks → [`AgentEvent::ToolResult`]
//! * `result`                → [`AgentEvent::Usage`] + [`AgentEvent::TurnDone`]
//! * `control_request`       → surfaced as [`Mapped::control_request`] so the caller can answer
//!
//! Messages from sub-agents (`parent_tool_use_id != null`) are skipped: the
//! parent's `Task` tool call/result already summarizes them.

use mlc_llm::{AgentEvent, Usage};
use serde_json::Value;
use std::collections::HashSet;

/// Result of mapping one stdout line.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Mapped {
    pub events: Vec<AgentEvent>,
    /// A `control_request` sent *by the CLI* that needs an answer:
    /// `(request_id, subtype)`.
    pub control_request: Option<(String, String)>,
    /// A `control_response` to one of our requests: `request_id`.
    pub control_response: Option<String>,
}

/// Stateful stream-json → [`AgentEvent`] mapper (one per CLI process).
#[derive(Debug, Default)]
pub struct StreamMapper {
    session_id: Option<String>,
    /// Message ids whose text/thinking was already delivered via `stream_event` deltas.
    streamed_msgs: HashSet<String>,
    /// Id of the message currently being streamed (from `message_start`).
    current_msg: Option<String>,
    /// Partial deltas were seen for a message whose id is unknown.
    anon_partial: bool,
}

impl StreamMapper {
    pub fn new() -> Self { Self::default() }

    /// Session id reported by the CLI so far.
    pub fn session_id(&self) -> Option<&str> { self.session_id.as_deref() }

    /// Map one line of stdout. Blank and non-JSON lines map to nothing.
    pub fn map_line(&mut self, line: &str) -> Mapped {
        let line = line.trim();
        if line.is_empty() {
            return Mapped::default();
        }
        match serde_json::from_str::<Value>(line) {
            Ok(v) => self.map_value(&v),
            Err(_) => {
                tracing::debug!(target: "mlc_claude_code", "non-JSON stdout line: {line}");
                Mapped::default()
            }
        }
    }

    pub fn map_value(&mut self, v: &Value) -> Mapped {
        let mut out = Mapped::default();
        let ty = v.get("type").and_then(Value::as_str).unwrap_or("");
        let is_subagent = v.get("parent_tool_use_id").is_some_and(|p| !p.is_null());
        match ty {
            "system" => {
                if v.get("subtype").and_then(Value::as_str) == Some("init") {
                    self.note_session(v, &mut out);
                }
            }
            "stream_event" if !is_subagent => {
                let Some(ev) = v.get("event") else { return out };
                match ev.get("type").and_then(Value::as_str).unwrap_or("") {
                    "message_start" => {
                        self.current_msg = ev.pointer("/message/id").and_then(Value::as_str).map(str::to_string);
                    }
                    "content_block_delta" => {
                        let Some(delta) = ev.get("delta") else { return out };
                        match delta.get("type").and_then(Value::as_str).unwrap_or("") {
                            "text_delta" => {
                                if let Some(t) = delta.get("text").and_then(Value::as_str)
                                    && !t.is_empty() {
                                        self.mark_streamed();
                                        out.events.push(AgentEvent::TextDelta { text: t.to_string() });
                                    }
                            }
                            "thinking_delta" => {
                                if let Some(t) = delta.get("thinking").and_then(Value::as_str)
                                    && !t.is_empty() {
                                        self.mark_streamed();
                                        out.events.push(AgentEvent::ReasoningDelta { text: t.to_string() });
                                    }
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
            "assistant" if !is_subagent => {
                let msg = v.get("message");
                let id = msg.and_then(|m| m.get("id")).and_then(Value::as_str);
                let streamed = match id {
                    Some(id) => self.streamed_msgs.contains(id) || (self.anon_partial && self.current_msg.is_none()),
                    None => self.anon_partial,
                };
                let blocks = msg.and_then(|m| m.get("content")).and_then(Value::as_array);
                for b in blocks.into_iter().flatten() {
                    match b.get("type").and_then(Value::as_str).unwrap_or("") {
                        "text" if !streamed => {
                            if let Some(t) = b.get("text").and_then(Value::as_str)
                                && !t.is_empty() {
                                    out.events.push(AgentEvent::TextDelta { text: t.to_string() });
                                }
                        }
                        "thinking" if !streamed => {
                            if let Some(t) = b.get("thinking").and_then(Value::as_str)
                                && !t.is_empty() {
                                    out.events.push(AgentEvent::ReasoningDelta { text: t.to_string() });
                                }
                        }
                        "tool_use" | "server_tool_use" => {
                            out.events.push(AgentEvent::ToolCall {
                                call_id: b.get("id").and_then(Value::as_str).unwrap_or_default().to_string(),
                                name: b.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
                                input: b.get("input").cloned().unwrap_or(Value::Object(Default::default())),
                            });
                        }
                        _ => {}
                    }
                }
            }
            "user" if !is_subagent => {
                let blocks = v.pointer("/message/content").and_then(Value::as_array);
                for b in blocks.into_iter().flatten() {
                    if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                        out.events.push(AgentEvent::ToolResult {
                            call_id: b.get("tool_use_id").and_then(Value::as_str).unwrap_or_default().to_string(),
                            output: tool_result_text(b.get("content")),
                            is_error: b.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                        });
                    }
                }
            }
            "result" => {
                // A resumed session may only report its id here.
                if self.session_id.is_none() {
                    self.note_session(v, &mut out);
                }
                if let Some(u) = v.get("usage") {
                    out.events.push(AgentEvent::Usage(parse_usage(u)));
                }
                out.events.push(AgentEvent::TurnDone { error: result_error(v) });
                self.streamed_msgs.clear();
                self.current_msg = None;
                self.anon_partial = false;
            }
            "control_request" => {
                let id = v.get("request_id").and_then(Value::as_str).unwrap_or_default().to_string();
                let subtype = v.pointer("/request/subtype").and_then(Value::as_str).unwrap_or_default().to_string();
                out.control_request = Some((id, subtype));
            }
            "control_response" => {
                out.control_response =
                    v.pointer("/response/request_id").and_then(Value::as_str).map(str::to_string);
            }
            _ => {}
        }
        out
    }

    fn note_session(&mut self, v: &Value, out: &mut Mapped) {
        if let Some(sid) = v.get("session_id").and_then(Value::as_str)
            && !sid.is_empty() && self.session_id.as_deref() != Some(sid) {
                self.session_id = Some(sid.to_string());
                out.events.push(AgentEvent::SessionStarted { session_id: sid.to_string() });
            }
    }

    fn mark_streamed(&mut self) {
        match &self.current_msg {
            Some(id) => {
                self.streamed_msgs.insert(id.clone());
            }
            None => self.anon_partial = true,
        }
    }
}

fn parse_usage(u: &Value) -> Usage {
    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    let cache_read = n("cache_read_input_tokens");
    Usage {
        input_tokens: n("input_tokens") + n("cache_creation_input_tokens") + cache_read,
        output_tokens: n("output_tokens"),
        cached_tokens: cache_read,
    }
}

/// Error text of a `result` message, `None` on success.
fn result_error(v: &Value) -> Option<String> {
    let subtype = v.get("subtype").and_then(Value::as_str).unwrap_or("success");
    let is_error = v.get("is_error").and_then(Value::as_bool).unwrap_or(false) || subtype.starts_with("error");
    if !is_error {
        return None;
    }
    if let Some(r) = v.get("result").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
        return Some(r.to_string());
    }
    if let Some(errs) = v.get("errors").and_then(Value::as_array) {
        let joined: Vec<String> = errs
            .iter()
            .map(|e| e.as_str().map(str::to_string).unwrap_or_else(|| e.to_string()))
            .collect();
        if !joined.is_empty() {
            return Some(joined.join("; "));
        }
    }
    Some(subtype.to_string())
}

/// Flatten a `tool_result.content` (string or array of blocks) to text.
fn tool_result_text(c: Option<&Value>) -> String {
    match c {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .map(|b| match b.get("type").and_then(Value::as_str) {
                Some("text") => b.get("text").and_then(Value::as_str).unwrap_or_default().to_string(),
                Some("image") => "[image]".to_string(),
                _ => b.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map_all(m: &mut StreamMapper, lines: &[Value]) -> Vec<AgentEvent> {
        lines.iter().flat_map(|l| m.map_line(&l.to_string()).events).collect()
    }

    #[test]
    fn full_turn_with_partials() {
        let mut m = StreamMapper::new();
        let ev = map_all(&mut m, &[
            json!({"type":"system","subtype":"init","session_id":"s1","tools":[],"model":"opus"}),
            json!({"type":"stream_event","event":{"type":"message_start","message":{"id":"m1"}},"parent_tool_use_id":null}),
            json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}},"parent_tool_use_id":null}),
            json!({"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Hel"}},"parent_tool_use_id":null}),
            json!({"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"lo"}},"parent_tool_use_id":null}),
            json!({"type":"assistant","message":{"id":"m1","content":[{"type":"thinking","thinking":"hmm"},{"type":"text","text":"Hello"},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]},"parent_tool_use_id":null}),
            json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"a\nb"}],"is_error":false}]},"parent_tool_use_id":null}),
            json!({"type":"assistant","message":{"id":"m2","content":[{"type":"text","text":"Done."}]},"parent_tool_use_id":null}),
            json!({"type":"result","subtype":"success","is_error":false,"result":"Done.","session_id":"s1","usage":{"input_tokens":10,"cache_creation_input_tokens":5,"cache_read_input_tokens":100,"output_tokens":7}}),
        ]);
        assert_eq!(ev, vec![
            AgentEvent::SessionStarted { session_id: "s1".into() },
            AgentEvent::ReasoningDelta { text: "hmm".into() },
            AgentEvent::TextDelta { text: "Hel".into() },
            AgentEvent::TextDelta { text: "lo".into() },
            AgentEvent::ToolCall { call_id: "t1".into(), name: "Bash".into(), input: json!({"command":"ls"}) },
            AgentEvent::ToolResult { call_id: "t1".into(), output: "a\nb".into(), is_error: false },
            AgentEvent::TextDelta { text: "Done.".into() },
            AgentEvent::Usage(Usage { input_tokens: 115, output_tokens: 7, cached_tokens: 100 }),
            AgentEvent::TurnDone { error: None },
        ]);
    }

    #[test]
    fn errors_subagents_and_control() {
        let mut m = StreamMapper::new();
        let ev = map_all(&mut m, &[
            json!({"type":"assistant","message":{"id":"x","content":[{"type":"text","text":"sub"}]},"parent_tool_use_id":"t9"}),
            json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t2","content":"boom","is_error":true}]}}),
            json!({"type":"result","subtype":"error_during_execution","is_error":true,"errors":["bad"]}),
        ]);
        assert_eq!(ev, vec![
            AgentEvent::ToolResult { call_id: "t2".into(), output: "boom".into(), is_error: true },
            AgentEvent::TurnDone { error: Some("bad".into()) },
        ]);
        let c = m.map_line(r#"{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool"}}"#);
        assert_eq!(c.control_request, Some(("r1".into(), "can_use_tool".into())));
        let c = m.map_line(r#"{"type":"control_response","response":{"subtype":"success","request_id":"r2"}}"#);
        assert_eq!(c.control_response, Some("r2".into()));
        assert!(m.map_line("not json").events.is_empty());
        // Same session id twice → only one SessionStarted.
        assert_eq!(m.map_line(r#"{"type":"system","subtype":"init","session_id":"a"}"#).events.len(), 1);
        assert!(m.map_line(r#"{"type":"system","subtype":"init","session_id":"a"}"#).events.is_empty());
    }
}
