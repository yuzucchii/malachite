//! The Agent Client Protocol as `grok agent stdio` speaks it (checked against Grok CLI 1.0.106), and the mapping of a turn
//! to [`AgentEvent`]s. Everything here is a pure function of the messages.
//!
//! A tool of Malachite reaches the model through Grok's own `use_tool` (`{tool_name: "malachite__bash", tool_input}`), after a
//! look into `search_tool`. The call is shown under the tool's own name, and the look is not shown.

use mlc_llm::{AgentEvent, MediaInput, Usage};
use mlc_protocol::media::{input_kind, InputKind, MAX_INPUT_MEDIA_BYTES_PER_REQUEST, MAX_INPUT_MEDIA_PER_REQUEST};
use mlc_protocol::usage::{pct_from_percent, window_label, LimitStatus, UsageWindow};
use mlc_protocol::ModelInfo;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;

/// Longest line accepted from the program.
pub const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

/// The name under which the bridge is given to the session.
pub const SERVER: &str = "malachite";
const PREFIX: &str = "malachite__";
const USE_TOOL: &str = "use_tool";
const SEARCH_TOOL: &str = "search_tool";

/// JSON-RPC codes of the program: nobody is signed in, and the account's limit.
const AUTHENTICATION: i64 = -32000;
const RATE_LIMITED: i64 = -32003;

/// One line from the program.
#[derive(Clone, Debug, PartialEq)]
pub enum Incoming {
    Answer { id: u64, result: Result<Value, Failure> },
    /// The program asks something; it waits for an answer under the same id.
    Request { id: Value, method: String, params: Value },
    Notice { method: String, params: Value },
}

/// The `error` of an answer.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Failure {
    pub code: i64,
    pub message: String,
    pub http_status: Option<u64>,
}

impl Failure {
    fn read(e: &Value) -> Self {
        let text = |v: &Value| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let data = &e["data"];
        // The message is often only "Internal error"; what happened is in `data`.
        let said = text(data).or_else(|| text(&data["message"])).or_else(|| text(&data["detail"])).or_else(|| text(&e["message"]));
        Self { code: e["code"].as_i64().unwrap_or(0), message: said.unwrap_or_else(|| "unknown error".into()), http_status: data["http_status"].as_u64() }
    }

    pub fn is_signed_out(&self) -> bool { self.code == AUTHENTICATION || self.http_status == Some(401) }

    pub fn is_rate_limited(&self) -> bool { self.code == RATE_LIMITED || self.http_status == Some(429) }

    /// For a person: the first line, without the program's own details below it.
    pub fn plain(&self) -> String {
        if self.is_signed_out() {
            return format!("The Grok sign-in was refused. {}", crate::SIGN_IN_HINT);
        }
        let first = self.message.lines().next().unwrap_or_default().trim();
        if self.is_rate_limited() { format!("Grok's limit is reached: {first}") } else { format!("Grok stopped: {first}") }
    }
}

/// `None`: a line that is no message of the protocol.
pub fn read(line: &[u8]) -> Option<Incoming> {
    let mut v: Value = serde_json::from_slice(line).ok()?;
    let method = v.get("method").and_then(Value::as_str).map(str::to_string);
    let id = v.get("id").filter(|i| !i.is_null()).cloned();
    match (method, id) {
        (Some(method), Some(id)) => Some(Incoming::Request { id, method, params: v["params"].take() }),
        (Some(method), None) => Some(Incoming::Notice { method, params: v["params"].take() }),
        (None, Some(id)) => {
            let result = match v.get("error").filter(|e| !e.is_null()) {
                Some(e) => Err(Failure::read(e)),
                None => Ok(v["result"].take()),
            };
            Some(Incoming::Answer { id: id.as_u64()?, result })
        }
        (None, None) => None,
    }
}

pub fn request(id: u64, method: &str, params: Value) -> String { json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string() }

pub fn notice(method: &str, params: Value) -> String { json!({"jsonrpc": "2.0", "method": method, "params": params}).to_string() }

/// The client offers nothing: no files, no terminal.
pub fn initialize() -> Value {
    json!({"protocolVersion": 1, "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
           "clientInfo": {"name": "malachite", "version": env!("CARGO_PKG_VERSION")}})
}

/// What the program said about itself when it started.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct About {
    pub version: Option<String>,
    pub signed_in: bool,
    pub models: Vec<ModelInfo>,
}

impl About {
    pub fn read(v: &Value) -> Self {
        let methods = v["authMethods"].as_array().map(Vec::as_slice).unwrap_or_default();
        Self {
            version: v.pointer("/_meta/agentVersion").and_then(Value::as_str).map(str::to_string),
            signed_in: methods.iter().any(|m| m["id"] == "cached_token"),
            models: models(&v["_meta"]["modelState"]),
        }
    }
}

fn models(state: &Value) -> Vec<ModelInfo> {
    let rows = state["availableModels"].as_array().map(Vec::as_slice).unwrap_or_default();
    rows.iter()
        .filter_map(|m| {
            let id = m["modelId"].as_str().filter(|s| !s.is_empty())?;
            let meta = &m["_meta"];
            let window = meta["totalContextTokens"].as_u64().and_then(|n| u32::try_from(n).ok()).unwrap_or(0);
            let levels = meta["reasoningEfforts"].as_array().map(Vec::as_slice).unwrap_or_default();
            let efforts: Vec<&str> = levels.iter().filter_map(|e| e["id"].as_str()).collect();
            let default = levels.iter().find(|e| e["default"] == true).and_then(|e| e["id"].as_str());
            Some(crate::model(id, m["name"].as_str().unwrap_or(id), window, &efforts, default))
        })
        .collect()
}

/// `session/new` or, with `resume`, `session/load`. The profile leaves the model two tools: the ones that reach Malachite's.
pub fn session(cwd: &Path, bridge: &Path, agent_id: &str, socket: &Path, instructions: &str, resume: Option<&str>) -> Value {
    let mut v = json!({
        "cwd": cwd,
        "mcpServers": [{"name": SERVER, "command": bridge, "args": ["mcp", "--agent", agent_id, "--socket", socket], "env": []}],
        "_meta": {
            "rules": format!("{TOOLS_NOTE}\n\n{instructions}"),
            "agentProfile": {"name": SERVER, "description": "An agent of Malachite", "tools": [SEARCH_TOOL, USE_TOOL]},
        },
    });
    if let Some(id) = resume {
        v["sessionId"] = json!(id);
    }
    v
}

const TOOLS_NOTE: &str = "Your tools are those of the MCP server `malachite`. Call them with `use_tool`: the tool `bash` is `malachite__bash`. \
Read the input schema of a tool with `search_tool` before you use it for the first time.";

/// The prompt of a turn. Images go along; other files are named after the text.
pub fn prompt(session_id: &str, text: &str, media: &[MediaInput]) -> Value {
    let (mut images, mut left_out, mut bytes) = (Vec::new(), Vec::new(), 0usize);
    for m in media {
        if input_kind(&m.mime, &m.name) != InputKind::Image {
            left_out.push(format!("{} (not an image)", m.name));
        } else if images.len() >= MAX_INPUT_MEDIA_PER_REQUEST || bytes + m.data.len() > MAX_INPUT_MEDIA_BYTES_PER_REQUEST {
            left_out.push(format!("{} (over the request limit)", m.name));
        } else {
            bytes += m.data.len();
            images.push(json!({"type": "image", "mimeType": m.mime, "data": m.data.base64()}));
        }
    }
    let note = if left_out.is_empty() { String::new() } else { format!("\n\n[Not attached: {}.]", left_out.join("; ")) };
    let mut blocks = vec![json!({"type": "text", "text": format!("{text}{note}")})];
    blocks.append(&mut images);
    json!({"sessionId": session_id, "prompt": blocks})
}

/// The answer to a request of the program, as a line. Only a tool of Malachite is allowed (its rules are applied where it
/// runs), and only this once.
pub fn answer(id: &Value, method: &str, params: &Value) -> String {
    if method != "session/request_permission" {
        return json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}}).to_string();
    }
    let kind = if is_ours(&params["toolCall"]) { "allow_once" } else { "reject_once" };
    let options = params["options"].as_array().map(Vec::as_slice).unwrap_or_default();
    let outcome = match options.iter().find(|o| o["kind"] == kind).map(|o| &o["optionId"]) {
        Some(option) => json!({"outcome": "selected", "optionId": option}),
        None => json!({"outcome": "cancelled"}),
    };
    json!({"jsonrpc": "2.0", "id": id, "result": {"outcome": outcome}}).to_string()
}

fn is_ours(call: &Value) -> bool {
    match call.pointer("/_meta/x.ai~1tool/name").and_then(Value::as_str) {
        Some(SEARCH_TOOL) => true,
        Some(USE_TOOL) => call.pointer("/rawInput/tool_name").and_then(Value::as_str).is_some_and(|n| n.starts_with(PREFIX)),
        _ => false,
    }
}

/// Is the bridge connected? Before that the model is told that it has no tools yet.
pub fn bridge_ready(method: &str, params: &Value) -> bool { method == "_x.ai/mcp/server_status" && params["name"] == SERVER && params["status"] == "ready" }

/// The tool calls of a turn that were not answered yet.
#[derive(Debug, Default)]
pub struct Turn {
    calls: HashMap<String, Call>,
}

#[derive(Debug, PartialEq)]
enum Call {
    /// Grok's own look into the list of tools.
    Hidden,
    Shown,
    Done,
}

impl Turn {
    /// One `session/update`.
    pub fn update(&mut self, params: &Value) -> Vec<AgentEvent> {
        let u = &params["update"];
        let text = || u.pointer("/content/text").and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_string);
        match u["sessionUpdate"].as_str() {
            Some("agent_message_chunk") => text().map(|text| AgentEvent::TextDelta { text }).into_iter().collect(),
            Some("agent_thought_chunk") => text().map(|text| AgentEvent::ReasoningDelta { text }).into_iter().collect(),
            Some("tool_call" | "tool_call_update") => self.call(u),
            _ => Vec::new(),
        }
    }

    fn call(&mut self, u: &Value) -> Vec<AgentEvent> {
        let Some(id) = u["toolCallId"].as_str() else { return Vec::new() };
        let status = u["status"].as_str();
        let ended = matches!(status, Some("completed" | "failed"));
        let mut out = Vec::new();
        if !self.calls.contains_key(id) {
            let own = u.pointer("/_meta/x.ai~1tool/name").and_then(Value::as_str).or_else(|| u["title"].as_str()).unwrap_or_default();
            let used = u.pointer("/rawInput/tool_name").and_then(Value::as_str);
            let name = match (own, used) {
                (SEARCH_TOOL, _) => None,
                // Its input is still coming.
                (USE_TOOL, None) if !ended => return out,
                (_, Some(used)) => Some(used.strip_prefix(PREFIX).unwrap_or(used)),
                (own, None) => Some(own),
            };
            self.calls.insert(id.into(), if name.is_some() { Call::Shown } else { Call::Hidden });
            if let Some(name) = name {
                let input = u.pointer("/rawInput/tool_input").or_else(|| u.get("rawInput")).filter(|i| !i.is_null()).cloned();
                out.push(AgentEvent::ToolCall { call_id: id.into(), name: name.into(), input: input.unwrap_or_else(|| json!({})) });
            }
        }
        if ended && self.calls.insert(id.into(), Call::Done) == Some(Call::Shown) {
            let (output, refused) = output(u);
            out.push(AgentEvent::ToolResult { call_id: id.into(), output, is_error: refused || status == Some("failed") });
        }
        out
    }
}

/// The text of a finished call, and whether the tool said that it failed.
fn output(u: &Value) -> (String, bool) {
    if let Some((kind, said)) = u.pointer("/rawOutput/output").and_then(Value::as_object).and_then(|o| o.iter().next()) {
        return (said.as_str().map_or_else(|| said.to_string(), str::to_string), kind != "OkayOutput");
    }
    let blocks = u["content"].as_array().map(Vec::as_slice).unwrap_or_default();
    let texts: Vec<&str> = blocks.iter().filter_map(|b| b.pointer("/content/text").and_then(Value::as_str)).collect();
    (texts.join("\n"), false)
}

/// The tokens of the turn that `session/prompt` answered.
pub fn turn_usage(result: &Value) -> Option<Usage> {
    let u = result.pointer("/_meta/usage").or_else(|| result.get("_meta"))?;
    let n = |k: &str| u[k].as_u64().unwrap_or(0);
    let usage = Usage { input_tokens: n("inputTokens"), output_tokens: n("outputTokens"), cached_tokens: n("cachedReadTokens") };
    (usage != Usage::default()).then_some(usage)
}

/// Why a turn that was answered did not end well.
pub fn turn_error(result: &Value, interrupted: bool) -> Option<String> {
    match result["stopReason"].as_str() {
        _ if interrupted => Some("interrupted".into()),
        Some("cancelled") if result.pointer("/_meta/cancellationCategory").is_some_and(|c| c == "PermissionRejected") => {
            Some("Grok asked for a tool that is not one of Malachite's, and the turn ended.".into())
        }
        Some("cancelled") => Some("Grok ended the turn early.".into()),
        Some("refusal") => Some("The model refused to answer.".into()),
        Some("max_tokens") => Some("The answer was cut off at the model's output limit.".into()),
        Some("max_turn_requests") => Some("Grok reached its number of steps for one turn.".into()),
        _ => None,
    }
}

/// The windows of the account from `_x.ai/billing`: `{config: {creditUsagePercent, currentPeriod {type, start, end}, used {val},
/// monthlyLimit {val}, billingPeriodStart, billingPeriodEnd}}`. The first two describe the shared credits of a plan, the rest
/// an older one that is counted by month. `refused`: a request was just refused, so a full window is why.
pub fn billing(result: &Value, refused: bool) -> Vec<UsageWindow> {
    let c = &result["config"];
    let time = |v: &Value| v.as_str().and_then(epoch_ms);
    let number = |v: &Value| v.as_f64().or_else(|| v["val"].as_f64());
    let share = || Some(number(&c["used"])? / number(&c["monthlyLimit"]).filter(|l| *l > 0.0)? * 100.0);
    let Some(percent) = c["creditUsagePercent"].as_f64().or_else(share) else { return Vec::new() };
    let period = &c["currentPeriod"];
    let (start, end) = if period.is_object() { (time(&period["start"]), time(&period["end"])) } else { (time(&c["billingPeriodStart"]), time(&c["billingPeriodEnd"])) };
    let minutes = start.zip(end).and_then(|(s, e)| u32::try_from(e.checked_sub(s)? / 60_000).ok()).filter(|m| *m > 0);
    let kind = period["type"].as_str().unwrap_or(if period.is_object() { "" } else { "MONTHLY" });
    let id = if kind.contains("WEEK") {
        "weekly"
    } else if kind.contains("MONTH") {
        "monthly"
    } else {
        "plan"
    };
    let used_pct = pct_from_percent(percent);
    let full = used_pct.is_some_and(|p| p >= 100.0);
    let status = if refused && full { LimitStatus::Rejected } else { LimitStatus::default() };
    vec![UsageWindow { label: window_label(id, minutes), used_pct, resets_at_ms: end, window_minutes: minutes, binding: true, ..UsageWindow::new(id, status) }]
}

/// `2027-01-04T00:00:00.5Z` or with an offset, as milliseconds since 1970.
fn epoch_ms(s: &str) -> Option<u64> {
    let (date, rest) = s.split_once(['T', ' '])?;
    let mut d = date.splitn(3, '-').map(|p| p.parse::<i64>().ok());
    let (year, month, day) = (d.next()??, d.next()??, d.next()??);
    if !(1970..10_000).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let at = rest.find(['Z', 'z', '+', '-']).unwrap_or(rest.len());
    let (clock, zone) = rest.split_at(at);
    let mut t = clock.split('.').next()?.splitn(3, ':').map(|p| p.parse::<i64>().ok());
    let (h, m, sec) = (t.next()??, t.next()??, t.next().flatten().unwrap_or(0));
    let offset = match zone.as_bytes().first() {
        Some(sign @ (b'+' | b'-')) => {
            let (oh, om) = zone[1..].split_once(':')?;
            let minutes = oh.parse::<i64>().ok()? * 60 + om.parse::<i64>().ok()?;
            if *sign == b'-' { -minutes } else { minutes }
        }
        _ => 0,
    };
    // Days since 1970 of a proleptic Gregorian date (Howard Hinnant's `days_from_civil`).
    let y = if month <= 2 { year - 1 } else { year };
    let (era, year_of_era) = (y / 400, y % 400);
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let days = era * 146_097 + year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year - 719_468;
    u64::try_from((days * 86_400 + h * 3_600 + (m - offset) * 60 + sec) * 1_000).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(u: Value) -> Value { json!({"sessionId": "s", "update": u}) }

    #[test]
    fn a_turn_shows_the_tools_of_malachite_under_their_own_names() {
        let mut t = Turn::default();
        let own = |name: &str| json!({"x.ai/tool": {"name": name}});
        let got: Vec<AgentEvent> = [
            update(json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "hmm"}})),
            update(json!({"sessionUpdate": "tool_call", "toolCallId": "c0", "title": "search_tool", "rawInput": {"query": "bash"}, "_meta": own("search_tool")})),
            update(json!({"sessionUpdate": "tool_call_update", "toolCallId": "c0", "status": "completed", "content": []})),
            update(json!({"sessionUpdate": "tool_call", "toolCallId": "c1", "title": "use_tool", "_meta": own("use_tool")})),
            update(json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "title": "malachite__bash", "_meta": own("use_tool"),
                          "rawInput": {"variant": "UseTool", "tool_name": "malachite__bash", "tool_input": {"command": "ls"}}})),
            update(json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed",
                          "rawOutput": {"type": "MCP", "tool_name": "bash", "server_name": "malachite", "output": {"OkayOutput": "a.txt"}}})),
            update(json!({"sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed"})),
            update(json!({"sessionUpdate": "tool_call", "toolCallId": "c2", "title": "use_tool", "_meta": own("use_tool"),
                          "rawInput": {"tool_name": "malachite__read_file", "tool_input": {}}})),
            update(json!({"sessionUpdate": "tool_call_update", "toolCallId": "c2", "status": "failed",
                          "content": [{"type": "content", "content": {"type": "text", "text": "denied"}}]})),
            update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "done"}})),
            update(json!({"sessionUpdate": "session_info_update", "title": "x"})),
        ]
        .iter()
        .flat_map(|p| t.update(p))
        .collect();
        assert_eq!(got, vec![
            AgentEvent::ReasoningDelta { text: "hmm".into() },
            AgentEvent::ToolCall { call_id: "c1".into(), name: "bash".into(), input: json!({"command": "ls"}) },
            AgentEvent::ToolResult { call_id: "c1".into(), output: "a.txt".into(), is_error: false },
            AgentEvent::ToolCall { call_id: "c2".into(), name: "read_file".into(), input: json!({}) },
            AgentEvent::ToolResult { call_id: "c2".into(), output: "denied".into(), is_error: true },
            AgentEvent::TextDelta { text: "done".into() },
        ]);
    }

    #[test]
    fn only_the_tools_of_malachite_are_allowed_and_only_once() {
        let options = json!([{"optionId": "always-allow", "kind": "allow_always"}, {"optionId": "allow-once", "kind": "allow_once"}, {"optionId": "reject-once", "kind": "reject_once"}]);
        let ask = |own: &str, input: Value| {
            let params = json!({"toolCall": {"toolCallId": "c", "title": "malachite__bash", "rawInput": input, "_meta": {"x.ai/tool": {"name": own}}}, "options": options});
            let v: Value = serde_json::from_str(&answer(&json!(0), "session/request_permission", &params)).unwrap();
            assert_eq!(v["id"], 0);
            v["result"]["outcome"]["optionId"].as_str().unwrap().to_string()
        };
        assert_eq!(ask("use_tool", json!({"tool_name": "malachite__bash"})), "allow-once");
        assert_eq!(ask("search_tool", json!({"query": "x"})), "allow-once");
        assert_eq!(ask("use_tool", json!({"tool_name": "other__bash"})), "reject-once");
        assert_eq!(ask("use_tool", json!({})), "reject-once");
        assert_eq!(ask("run_terminal_command", json!({"tool_name": "malachite__bash"})), "reject-once", "the title and the input are the model's words");
        let other: Value = serde_json::from_str(&answer(&json!("a"), "fs/read_text_file", &json!({}))).unwrap();
        assert_eq!(other["error"]["code"], -32601);
        let bare: Value = serde_json::from_str(&answer(&json!(1), "session/request_permission", &json!({}))).unwrap();
        assert_eq!(bare["result"]["outcome"]["outcome"], "cancelled");
    }

    #[test]
    fn the_billing_answer_gives_the_window_of_the_plan() {
        let weekly = json!({"config": {"creditUsagePercent": 12.5, "currentPeriod": {"type": "USAGE_PERIOD_TYPE_WEEKLY", "start": "2026-12-28T00:00:00Z", "end": "2027-01-04T00:00:00Z"},
                                       "used": {"val": 125}, "monthlyLimit": {"val": 1000}, "billingPeriodEnd": "2027-01-01T00:00:00Z"}});
        let w = &billing(&weekly, true)[0];
        assert_eq!((w.id.as_str(), w.label.as_str(), w.used_pct, w.window_minutes), ("weekly", "weekly", Some(12.5), Some(10_080)));
        assert_eq!((w.resets_at_ms, w.status), (Some(1_799_020_800_000), LimitStatus::default()));
        let monthly = json!({"config": {"used": {"val": 1000}, "monthlyLimit": {"val": 1000}, "billingPeriodStart": "2026-12-01T00:00:00Z", "billingPeriodEnd": "2027-01-01T00:00:00+00:00"}});
        let w = &billing(&monthly, true)[0];
        assert_eq!((w.id.as_str(), w.used_pct, w.status), ("monthly", Some(100.0), LimitStatus::Rejected));
        assert_eq!(billing(&monthly, false)[0].status, LimitStatus::default(), "full, but nothing was refused");
        for none in [json!({"config": null}), json!({}), json!({"config": {"used": {"val": 1}, "monthlyLimit": {"val": 0}}})] {
            assert!(billing(&none, true).is_empty(), "{none}");
        }
    }

    #[test]
    fn times_are_read_with_their_offset() {
        assert_eq!(epoch_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(epoch_ms("2024-02-29T12:30:15.250Z"), Some(1_709_209_815_000));
        assert_eq!(epoch_ms("2024-02-29T07:30:15-05:00"), Some(1_709_209_815_000));
        assert_eq!(epoch_ms("tomorrow"), None);
        assert_eq!(epoch_ms("2024-13-01T00:00:00Z"), None);
    }

    #[test]
    fn a_failure_says_what_happened() {
        let read = |e: Value| match read(json!({"jsonrpc": "2.0", "id": 5, "error": e}).to_string().as_bytes()) {
            Some(Incoming::Answer { id: 5, result: Err(f) }) => f,
            other => panic!("{other:?}"),
        };
        let limit = read(json!({"code": -32003, "message": "Rate limited", "data": "API error (status 429 Too Many Requests): You have reached your weekly limit"}));
        assert!(limit.is_rate_limited() && limit.plain().ends_with("You have reached your weekly limit"));
        let out = read(json!({"code": -32603, "message": "Internal error", "data": {"message": "Unauthorized (401) from https://x\n\n  Model: y", "http_status": 401}}));
        assert!(out.is_signed_out() && out.plain().contains("grok login"));
        let path = read(json!({"code": -32603, "message": "Path not found.", "data": {"detail": "No such file", "code": "FS_NOT_FOUND"}}));
        assert_eq!(path.plain(), "Grok stopped: No such file");
    }

    #[test]
    fn the_start_answer_names_the_models_and_the_sign_in() {
        let v = json!({"authMethods": [{"id": "xai.api_key"}, {"id": "cached_token"}, {"id": "grok.com"}], "_meta": {"agentVersion": "1.0.106", "modelState": {"availableModels": [
            {"modelId": "grok-4.6", "name": "Grok 4.6", "_meta": {"totalContextTokens": 500000, "reasoningEfforts": [{"id": "xhigh"}, {"id": "high", "default": true}, {"id": "medium"}, {"id": "low"}]}},
            {"name": "no id"}]}}});
        let a = About::read(&v);
        assert!(a.signed_in && a.version.as_deref() == Some("1.0.106"));
        assert_eq!(a.models, crate::known_models()[..1]);
        assert!(!About::read(&json!({"authMethods": [{"id": "xai.api_key"}, {"id": "grok.com"}]})).signed_in);
    }

    #[test]
    fn the_prompt_carries_images_and_names_the_rest() {
        let png = MediaInput::new("image/png", "a.png", b"\x89PNG....".to_vec());
        let pdf = MediaInput::new("application/pdf", "b.pdf", b"%PDF".to_vec());
        let v = prompt("s", "look", &[png.clone(), pdf]);
        assert_eq!(v["prompt"][0]["text"], "look\n\n[Not attached: b.pdf (not an image).]");
        assert_eq!(v["prompt"][1], json!({"type": "image", "mimeType": "image/png", "data": png.data.base64()}));
        assert_eq!(v["prompt"].as_array().unwrap().len(), 2);
    }
}
