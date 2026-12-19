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
//! * `rate_limit_event`      → [`AgentEvent::Meter`] with the subscription's windows ([`limits_meter`])
//! * `result`                → [`AgentEvent::Usage`] (+ [`AgentEvent::Meter`] with dollars on an API key) +
//!   [`AgentEvent::TurnDone`]
//! * `control_request`       → surfaced as [`Mapped::control_request`] so the caller can answer
//!
//! Messages from sub-agents (`parent_tool_use_id != null`) are skipped: the
//! parent's `Task` tool call/result already summarizes them.
//!
//! Usage (docs/specs/usage.md §2): the CLI sends `rate_limit_event` only when a window moves, so the mapper keeps the
//! latest windows and sends them again before an error `result` while they still say "limit reached": the turn that
//! failed on the limit then always carries it. Dollars come only from a session on an API key (`apiKeySource` other
//! than `none`); a subscription's `total_cost_usd` is a list price nobody pays. Session ids, `uuid`,
//! `credential_expires_at` and the opaque `usageScopes` ids are never read into a meter, kept or logged.

use mlc_llm::{AgentEvent, Usage};
use mlc_protocol::usage::{pct_from_fraction, window_label, CostSource, LimitStatus, UsageMeter, UsageWindow};
use serde_json::Value;
use std::collections::HashSet;

/// The id of a window made from the top-level fields of a `rate_limit_event` that names none ("limit").
pub const UNNAMED_WINDOW: &str = "limit";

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
    /// From `system/init`'s `apiKeySource`: `Some(true)` on an API key, `Some(false)` on a subscription login
    /// (`none`), `None` before the CLI said. Only this bit is kept, never the value.
    api_key: Option<bool>,
    /// The latest windows from `rate_limit_event` (the CLI sends them only when they move).
    limits: Option<UsageMeter>,
    /// The last windows meter sent in this turn: an identical one is not sent twice.
    limits_sent: Option<UsageMeter>,
    /// A meter with a window at its limit was sent in this turn.
    rejected_sent: bool,
    /// `total_cost_usd` of the last `result`, in micro-dollars (it is a running total of the process).
    cost_total_micro: Option<u64>,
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
                    if let Some(source) = v.get("apiKeySource").and_then(Value::as_str).map(str::trim)
                        && !source.is_empty() {
                            self.api_key = Some(!source.eq_ignore_ascii_case("none"));
                        }
                }
            }
            "rate_limit_event" => {
                if let Some(meter) = v.get("rate_limit_info").and_then(limits_meter) {
                    self.send_limits(meter, &mut out);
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
                if let Some(meter) = self.cost_meter(v) {
                    out.events.push(AgentEvent::Meter(meter));
                }
                let error = result_error(v);
                // A turn that failed while the windows say "limit reached" carries them, even when the CLI did
                // not send them again (it sends them only when they move).
                if error.is_some() && !self.rejected_sent
                    && let Some(limits) = self.still_rejected(now_ms()) {
                        out.events.push(AgentEvent::Meter(limits));
                    }
                out.events.push(AgentEvent::TurnDone { error });
                self.streamed_msgs.clear();
                self.current_msg = None;
                self.anon_partial = false;
                self.limits_sent = None;
                self.rejected_sent = false;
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

    /// The session runs on an API key (`apiKeySource` other than `none`); `None` until the CLI said.
    pub fn on_api_key(&self) -> Option<bool> { self.api_key }

    /// The latest windows the CLI reported.
    pub fn limits(&self) -> Option<&UsageMeter> { self.limits.as_ref() }

    fn send_limits(&mut self, meter: UsageMeter, out: &mut Mapped) {
        self.limits = Some(meter.clone());
        if self.limits_sent.as_ref() == Some(&meter) {
            return;
        }
        self.rejected_sent |= meter.is_rejected();
        self.limits_sent = Some(meter.clone());
        out.events.push(AgentEvent::Meter(meter));
    }

    /// The latest windows while one of them is at its limit and its reset (if it has one) is still ahead.
    fn still_rejected(&self, now_ms: u64) -> Option<UsageMeter> {
        let limits = self.limits.as_ref().filter(|m| m.is_rejected())?;
        match limits.rejected_until_ms() {
            Some(at) if at <= now_ms => None,
            _ => Some(limits.clone()),
        }
    }

    /// The dollars of the calls since the previous `result`, on an API key only. They come from
    /// `model_usage_since_last_result` (the CLI's own per-result share), else from the growth of `total_cost_usd`
    /// (a running total of the process). `None` on a subscription, before `apiKeySource` is known, without a cost,
    /// or when nothing was spent.
    fn cost_meter(&mut self, v: &Value) -> Option<UsageMeter> {
        let total = v.get("total_cost_usd").and_then(number).and_then(usd_to_micro);
        let grown = total.map(|t| match self.cost_total_micro {
            Some(previous) if t >= previous => t - previous,
            // A first result, or a total that started again (`/clear`).
            _ => t,
        });
        if total.is_some() {
            self.cost_total_micro = total;
        }
        if self.api_key != Some(true) {
            return None;
        }
        let since = v.get("model_usage_since_last_result").and_then(Value::as_object).filter(|m| !m.is_empty());
        let (spent, usage) = match since {
            Some(models) => {
                let costs: Vec<f64> = models.values().filter_map(|m| m.get("costUSD").and_then(number)).collect();
                let spent = if costs.is_empty() { grown } else { usd_to_micro(costs.iter().sum()) };
                (spent, model_usage(models.values()))
            }
            None => (grown, v.get("usage").map(parse_usage).unwrap_or_default()),
        };
        let spent = spent?;
        if spent == 0 && usage.input_tokens == 0 && usage.output_tokens == 0 {
            return None;
        }
        Some(UsageMeter::Metered {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cached_tokens: usage.cached_tokens,
            spent_micro_usd: Some(spent),
            cost_source: CostSource::Provider,
            credits_left_micro_usd: None,
            credit_limit_micro_usd: None,
        })
    }
}

/// The windows of a `rate_limit_event`'s `rate_limit_info` as one meter (docs/specs/usage.md §2):
/// * each `unifiedWindows` entry is a window: `utilization` (a fraction) becomes a percentage, `resetsAt` (unix
///   seconds) milliseconds, `status` `allowed` / `allowed_warning` / `rejected` Allowed / Warning / Rejected (else
///   Unknown);
/// * the top-level fields describe the limiting window, named by `rateLimitType` (else the window that resets at the
///   same time): it is marked `binding` and takes the top-level status when that is worse; a window it names that is
///   not listed is added, as is one called [`UNNAMED_WINDOW`] when nothing else can carry the top-level status;
/// * only the top-level `rejected` means requests are refused: a window at its limit while the top level allows
///   (extra usage covers it) reads as Warning.
///
/// Every field may be missing or of an unexpected type. `None` when the event says nothing usable.
pub fn limits_meter(info: &Value) -> Option<UsageMeter> {
    let info = info.as_object()?;
    let top = info.get("status").and_then(Value::as_str).map(LimitStatus::from_provider).unwrap_or_default();
    let top_reset = info.get("resetsAt").and_then(number).and_then(epoch_ms);
    let top_pct = info.get("utilization").and_then(number).and_then(pct_from_fraction);
    let named = info.get("rateLimitType").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());

    let mut windows: Vec<UsageWindow> = info
        .get("unifiedWindows")
        .and_then(Value::as_object)
        .map(|ws| ws.iter().filter_map(|(id, w)| claude_window(id, w)).collect())
        .unwrap_or_default();
    if !matches!(top, LimitStatus::Unknown | LimitStatus::Rejected) {
        for w in windows.iter_mut().filter(|w| w.status == LimitStatus::Rejected) {
            w.status = LimitStatus::Warning;
        }
    }

    let found = match named {
        Some(id) => windows.iter().position(|w| w.id == id),
        None => top_reset.and_then(|t| windows.iter().position(|w| w.resets_at_ms == Some(t))),
    };
    let says_something = top != LimitStatus::Unknown || top_reset.is_some() || top_pct.is_some() || named.is_some();
    let unshown_refusal = top == LimitStatus::Rejected && !windows.iter().any(|w| w.status == LimitStatus::Rejected);
    let binding = found.or_else(|| {
        (says_something && (named.is_some() || windows.is_empty() || unshown_refusal)).then(|| {
            let id = named.unwrap_or(UNNAMED_WINDOW);
            let minutes = window_minutes(id);
            windows.push(UsageWindow { window_minutes: minutes, label: window_label(id, minutes), ..UsageWindow::new(id, LimitStatus::Unknown) });
            windows.len() - 1
        })
    });
    if let Some(i) = binding {
        let w = &mut windows[i];
        w.binding = true;
        if top.severity() > w.status.severity() {
            w.status = top;
        }
        w.resets_at_ms = w.resets_at_ms.or(top_reset);
        w.used_pct = w.used_pct.or(top_pct);
    }
    if windows.is_empty() {
        return None;
    }
    // Shortest first ("5-hour", then "weekly"), the unnamed one last.
    windows.sort_by(|a, b| a.window_minutes.unwrap_or(u32::MAX).cmp(&b.window_minutes.unwrap_or(u32::MAX)).then_with(|| a.id.cmp(&b.id)));
    Some(UsageMeter::Windows { windows })
}

/// One `unifiedWindows` entry; `None` for a blank id or an entry that is not an object.
fn claude_window(id: &str, w: &Value) -> Option<UsageWindow> {
    let w = w.as_object()?;
    let id = id.trim();
    if id.is_empty() {
        return None;
    }
    let minutes = window_minutes(id);
    Some(UsageWindow {
        id: id.to_string(),
        label: window_label(id, minutes),
        used_pct: w.get("utilization").and_then(number).and_then(pct_from_fraction),
        status: w.get("status").and_then(Value::as_str).map(LimitStatus::from_provider).unwrap_or_default(),
        resets_at_ms: w.get("resetsAt").and_then(number).and_then(epoch_ms),
        window_minutes: minutes,
        binding: false,
    })
}

/// The length of a window the CLI names: `five_hour` 300 minutes, `seven_day` (and its per-model kin) a week.
fn window_minutes(id: &str) -> Option<u32> {
    match id {
        "five_hour" => Some(300),
        id if id == "seven_day" || id.starts_with("seven_day_") => Some(10_080),
        _ => None,
    }
}

/// A JSON number, or a number in a string; finite only.
fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
    .filter(|n| n.is_finite())
}

/// A point in time as epoch milliseconds, given in epoch seconds (the CLI's `resetsAt`) or already in milliseconds.
/// `None` for zero, negative, or too small to be either.
fn epoch_ms(value: f64) -> Option<u64> {
    // 1e11 seconds is the year 5138 and 1e11 milliseconds is 1973: the size tells the unit.
    let ms = if value >= 1e11 { value } else if value >= 1e9 { value * 1000.0 } else { return None };
    (ms < u64::MAX as f64).then_some(ms as u64)
}

/// Dollars as micro-dollars, rounded. `None` for a negative amount.
fn usd_to_micro(usd: f64) -> Option<u64> {
    if !usd.is_finite() || usd < 0.0 {
        return None;
    }
    let micro = (usd * 1_000_000.0).round();
    (micro < u64::MAX as f64).then_some(micro as u64)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Tokens of the models in `model_usage_since_last_result`, folded like [`parse_usage`] (cache reads and writes
/// count as input).
fn model_usage<'a>(models: impl Iterator<Item = &'a Value>) -> Usage {
    let mut usage = Usage::default();
    for m in models {
        let n = |k: &str| m.get(k).and_then(number).filter(|n| *n >= 0.0).map(|n| n as u64).unwrap_or(0);
        let cache_read = n("cacheReadInputTokens");
        usage.input_tokens += n("inputTokens") + n("cacheCreationInputTokens") + cache_read;
        usage.output_tokens += n("outputTokens");
        usage.cached_tokens += cache_read;
    }
    usage
}

/// Keep a meter that found no turn to go with, for the next turn: the latest windows (or estimate) replace the
/// earlier ones, dollars and tokens add up. At most one meter of each kind is kept.
pub fn keep_meter(kept: &mut Vec<UsageMeter>, meter: UsageMeter) {
    let same_kind = kept.iter().position(|k| std::mem::discriminant(k) == std::mem::discriminant(&meter));
    let Some(i) = same_kind else {
        kept.push(meter);
        return;
    };
    match (&mut kept[i], meter) {
        (
            UsageMeter::Metered { input_tokens, output_tokens, cached_tokens, spent_micro_usd, cost_source, credits_left_micro_usd, credit_limit_micro_usd },
            UsageMeter::Metered {
                input_tokens: i2,
                output_tokens: o2,
                cached_tokens: c2,
                spent_micro_usd: s2,
                cost_source: cs2,
                credits_left_micro_usd: left2,
                credit_limit_micro_usd: limit2,
            },
        ) => {
            *input_tokens = input_tokens.saturating_add(i2);
            *output_tokens = output_tokens.saturating_add(o2);
            *cached_tokens = cached_tokens.saturating_add(c2);
            *spent_micro_usd = match (*spent_micro_usd, s2) {
                (Some(a), Some(b)) => Some(a.saturating_add(b)),
                (a, b) => a.or(b),
            };
            if *cost_source == CostSource::None {
                *cost_source = cs2;
            }
            *credits_left_micro_usd = left2.or(*credits_left_micro_usd);
            *credit_limit_micro_usd = limit2.or(*credit_limit_micro_usd);
        }
        (slot, newer) => *slot = newer,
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

    // ── usage (docs/specs/usage.md §2) ──

    const SID: &str = "00000000-0000-4000-8000-00000000aaaa";
    const UUID: &str = "00000000-0000-4000-8000-00000000bbbb";
    const SCOPE: &str = "scope-0000cccc";
    const CRED: &str = "2099-01-01T00:00:00.000Z";
    const HOUR_S: u64 = 3600;

    fn now_s() -> u64 { now_ms() / 1000 }

    /// A `rate_limit_event` in the shape claude 2.1.353 sends (ids replaced, numbers changed).
    fn rate_limit_event(info: Value) -> Value {
        json!({"type":"rate_limit_event","rate_limit_info":info,"session_id":SID,"uuid":UUID,"written_at":"2026-12-19T10:00:00.000Z"})
    }

    /// The observed event: allowed, the 5-hour window binding, overage refused by the organisation.
    fn observed_info(five_reset: u64, week_reset: u64) -> Value {
        json!({
            "status":"allowed","resetsAt":five_reset,"rateLimitType":"five_hour",
            "overageStatus":"rejected","overageDisabledReason":"org_level_disabled","isUsingOverage":false,
            "unifiedWindows":{
                "five_hour":{"utilization":0.22,"resetsAt":five_reset,"status":"allowed"},
                "seven_day":{"utilization":0.03,"resetsAt":week_reset,"status":"allowed"}
            },
            "usageScopes":{"others":{SCOPE:{"utilization":0.1,"resets_at":five_reset,"at_limit":false}}}
        })
    }

    fn windows(m: &UsageMeter) -> &[UsageWindow] {
        match m {
            UsageMeter::Windows { windows } => windows,
            other => panic!("not windows: {other:?}"),
        }
    }

    fn meters(ev: &[AgentEvent]) -> Vec<UsageMeter> {
        ev.iter().filter_map(|e| if let AgentEvent::Meter(m) = e { Some(m.clone()) } else { None }).collect()
    }

    fn init(source: Option<&str>) -> Value {
        let mut v = json!({"type":"system","subtype":"init","session_id":SID,"tools":[],"model":"opus"});
        if let Some(s) = source {
            v["apiKeySource"] = json!(s);
        }
        v
    }

    fn result(error: bool, cost: Option<f64>, since: Option<Value>) -> Value {
        let mut v = json!({
            "type":"result","subtype": if error { "error_during_execution" } else { "success" },"is_error":error,
            "result": if error { "You've hit your limit" } else { "ok" },"session_id":SID,"uuid":UUID,
            "credential_expires_at":CRED,
            "usage":{"input_tokens":10,"cache_creation_input_tokens":5,"cache_read_input_tokens":100,"output_tokens":7}
        });
        if let Some(c) = cost {
            v["total_cost_usd"] = json!(c);
        }
        if let Some(s) = since {
            v["model_usage_since_last_result"] = s;
        }
        v
    }

    #[test]
    fn the_observed_event_gives_an_allowed_5_hour_window_with_its_percentage_and_reset() {
        let (five, week) = (1_766_170_800, 1_766_700_000);
        let mut m = StreamMapper::new();
        let ev = map_all(&mut m, &[rate_limit_event(observed_info(five, week))]);
        assert_eq!(ev, vec![AgentEvent::Meter(UsageMeter::Windows { windows: vec![
            UsageWindow { id: "five_hour".into(), label: "5-hour".into(), used_pct: pct_from_fraction(0.22),
                          status: LimitStatus::Allowed, resets_at_ms: Some(five * 1000), window_minutes: Some(300), binding: true },
            UsageWindow { id: "seven_day".into(), label: "weekly".into(), used_pct: pct_from_fraction(0.03),
                          status: LimitStatus::Allowed, resets_at_ms: Some(week * 1000), window_minutes: Some(10_080), binding: false },
        ] })]);
        let AgentEvent::Meter(meter) = &ev[0] else { unreachable!() };
        assert_eq!(windows(meter)[0].used_pct, Some(22.0));
        // `overageStatus: rejected` is about extra usage, not the limit.
        assert!(!meter.is_rejected());
        assert_eq!(meter.binding_window().map(|w| w.id.as_str()), Some("five_hour"));
        assert_eq!(m.limits(), Some(meter));
    }

    #[test]
    fn a_warning_marks_the_named_window_and_a_rejection_carries_its_7_day_reset() {
        let reset = now_s() + 6 * 24 * HOUR_S;
        let warning = limits_meter(&json!({
            "status":"allowed_warning","resetsAt":reset,"rateLimitType":"seven_day","utilization":0.91,
            "unifiedWindows":{"five_hour":{"utilization":0.4,"status":"allowed"},"seven_day":{"utilization":0.91,"resetsAt":reset,"status":"allowed_warning"}}
        }))
        .unwrap();
        let w = windows(&warning);
        assert_eq!((w[0].id.as_str(), w[0].status, w[0].binding), ("five_hour", LimitStatus::Allowed, false));
        assert_eq!((w[1].id.as_str(), w[1].status, w[1].binding), ("seven_day", LimitStatus::Warning, true));
        assert!(!warning.is_rejected());

        let rejected = limits_meter(&json!({
            "status":"rejected","resetsAt":reset,"rateLimitType":"seven_day",
            "unifiedWindows":{"five_hour":{"utilization":0.3,"status":"allowed"},"seven_day":{"utilization":1.04,"resetsAt":reset,"status":"rejected"}}
        }))
        .unwrap();
        let w = windows(&rejected);
        assert_eq!((w[1].label.as_str(), w[1].status, w[1].binding, w[1].used_pct), ("weekly", LimitStatus::Rejected, true, Some(100.0)));
        assert_eq!(w[0].status, LimitStatus::Allowed);
        assert!(rejected.is_rejected());
        assert_eq!(rejected.rejected_until_ms(), Some(reset * 1000));

        // The top level is the truth: a window the event does not list as rejected still is when it is the named one.
        let named_only = limits_meter(&json!({
            "status":"rejected","resetsAt":reset,"rateLimitType":"five_hour",
            "unifiedWindows":{"five_hour":{"utilization":1.0,"status":"allowed_warning"}}
        }))
        .unwrap();
        assert_eq!(windows(&named_only)[0].status, LimitStatus::Rejected);
        assert_eq!(named_only.rejected_until_ms(), Some(reset * 1000), "the top-level reset fills the window's");
    }

    #[test]
    fn unknown_or_missing_statuses_read_as_unknown() {
        let m = limits_meter(&json!({
            "status":"throttled_somehow",
            "unifiedWindows":{"five_hour":{"utilization":0.5,"status":"mystery"},"seven_day":{"utilization":0.1}}
        }))
        .unwrap();
        let w = windows(&m);
        assert_eq!(w.len(), 2, "an unknown top level with no reset or name adds no window: {w:?}");
        assert!(w.iter().all(|w| w.status == LimitStatus::Unknown && !w.binding), "{w:?}");
        assert_eq!(w[0].used_pct, Some(50.0));
    }

    #[test]
    fn a_full_window_that_extra_usage_covers_is_a_warning_not_a_refusal() {
        let reset = now_s() + 2 * HOUR_S;
        let m = limits_meter(&json!({
            "status":"allowed","rateLimitType":"five_hour","isUsingOverage":true,"overageStatus":"allowed",
            "unifiedWindows":{"five_hour":{"utilization":1.0,"resetsAt":reset,"status":"rejected"}}
        }))
        .unwrap();
        assert_eq!(windows(&m)[0].status, LimitStatus::Warning);
        assert!(!m.is_rejected());
    }

    #[test]
    fn top_level_fields_alone_still_make_a_window() {
        let reset = now_s() + HOUR_S;
        // Rejected, nothing named, nothing listed: one unnamed window carries it.
        let m = limits_meter(&json!({"status":"rejected","resetsAt":reset})).unwrap();
        assert_eq!(windows(&m), &[UsageWindow {
            id: UNNAMED_WINDOW.into(), label: "limit".into(), used_pct: None, status: LimitStatus::Rejected,
            resets_at_ms: Some(reset * 1000), window_minutes: None, binding: true,
        }]);
        // A named window that is not listed is added with the top-level fields.
        let m = limits_meter(&json!({
            "status":"allowed_warning","rateLimitType":"seven_day_opus","resetsAt":reset,"utilization":"0.95",
            "unifiedWindows":{"five_hour":{"utilization":0.2,"status":"allowed"}}
        }))
        .unwrap();
        let w = windows(&m);
        assert_eq!(w.len(), 2);
        assert_eq!((w[1].id.as_str(), w[1].label.as_str(), w[1].status, w[1].binding), ("seven_day_opus", "weekly (Opus)", LimitStatus::Warning, true));
        assert_eq!((w[1].used_pct, w[1].window_minutes), (Some(95.0), Some(10_080)));
        // No name: the window that resets with the top level is the binding one.
        let m = limits_meter(&json!({
            "status":"allowed","resetsAt":reset,
            "unifiedWindows":{"five_hour":{"utilization":0.2,"resetsAt":reset - 10},"seven_day":{"utilization":0.1,"resetsAt":reset}}
        }))
        .unwrap();
        assert_eq!(windows(&m).iter().map(|w| w.binding).collect::<Vec<_>>(), vec![false, true]);
    }

    #[test]
    fn junk_is_skipped_and_an_empty_event_says_nothing() {
        let mut m = StreamMapper::new();
        for line in [
            json!({"type":"rate_limit_event"}),
            json!({"type":"rate_limit_event","rate_limit_info":null}),
            json!({"type":"rate_limit_event","rate_limit_info":"allowed"}),
            json!({"type":"rate_limit_event","rate_limit_info":{}}),
            json!({"type":"rate_limit_event","rate_limit_info":{"unifiedWindows":{"five_hour":3,"":{"status":"allowed"}}}}),
        ] {
            assert!(m.map_line(&line.to_string()).events.is_empty(), "{line}");
        }
        let ms = (now_s() + HOUR_S) * 1000;
        let meter = limits_meter(&json!({"unifiedWindows":{
            "five_hour":{"utilization":7.5,"resetsAt":ms,"status":"allowed"},
            "seven_day":{"utilization":-1,"resetsAt":12,"status":7},
            "seven_day_sonnet":{"utilization":"x","resetsAt":"soon"}
        }}))
        .unwrap();
        let w = windows(&meter);
        assert_eq!((w[0].used_pct, w[0].resets_at_ms), (Some(100.0), Some(ms)), "over 1 is clamped, a reset in ms is kept");
        assert_eq!((w[1].used_pct, w[1].resets_at_ms, w[1].status), (Some(0.0), None, LimitStatus::Unknown));
        assert_eq!((w[2].label.as_str(), w[2].used_pct, w[2].resets_at_ms), ("weekly (Sonnet)", None, None));
    }

    #[test]
    fn a_turn_sends_each_picture_once_and_a_failed_turn_on_the_limit_carries_it() {
        let reset = now_s() + 6 * 24 * HOUR_S;
        let allowed = rate_limit_event(observed_info(now_s() + HOUR_S, reset));
        let rejected = rate_limit_event(json!({
            "status":"rejected","resetsAt":reset,"rateLimitType":"seven_day",
            "unifiedWindows":{"five_hour":{"utilization":0.3,"status":"allowed"},"seven_day":{"utilization":1.0,"resetsAt":reset,"status":"rejected"}}
        }));
        let mut m = StreamMapper::new();
        // Twice the same picture in a turn: sent once; the next turn sends it again.
        let ev = map_all(&mut m, &[allowed.clone(), allowed.clone(), result(false, None, None), allowed.clone()]);
        assert_eq!(meters(&ev).len(), 2, "{ev:?}");

        // The refusal, then the failed result: the meter comes once, before TurnDone.
        let ev = map_all(&mut m, &[rejected.clone(), result(true, None, None)]);
        let n = ev.len();
        assert!(matches!(&ev[0], AgentEvent::Meter(r) if r.is_rejected()), "{ev:?}");
        assert_eq!(meters(&ev).len(), 1);
        assert!(matches!(&ev[n - 1], AgentEvent::TurnDone { error: Some(_) }));

        // The CLI does not repeat an unchanged picture: the next failed turn still carries it, before TurnDone.
        let ev = map_all(&mut m, &[result(true, None, None)]);
        let n = ev.len();
        assert!(matches!(&ev[n - 2], AgentEvent::Meter(r) if r.is_rejected() && r.rejected_until_ms() == Some(reset * 1000)), "{ev:?}");
        // A turn that succeeds does not.
        assert!(meters(&map_all(&mut m, &[result(false, None, None)])).is_empty());

        // Once the reset has passed, or the windows moved on, a failure is not blamed on the limit.
        let mut past = StreamMapper::new();
        let gone = now_s() - 60;
        map_all(&mut past, &[rate_limit_event(json!({"status":"rejected","resetsAt":gone,"rateLimitType":"five_hour"})), result(true, None, None)]);
        assert!(meters(&map_all(&mut past, &[result(true, None, None)])).is_empty());
        map_all(&mut m, &[allowed]);
        assert!(meters(&map_all(&mut m, &[result(true, None, None)])).is_empty());
    }

    #[test]
    fn dollars_come_only_from_an_api_key_session() {
        let since = json!({"claude-opus-5-5":{"inputTokens":10,"outputTokens":7,"cacheReadInputTokens":100,"cacheCreationInputTokens":5,"costUSD":0.0412,"costBasis":"list"},
                           "claude-haiku-4-5":{"inputTokens":3,"outputTokens":2,"costUSD":0.0001}});
        // A subscription login: the CLI's list price is not money spent.
        let mut sub = StreamMapper::new();
        let ev = map_all(&mut sub, &[init(Some("none")), result(false, Some(0.0413), Some(since.clone()))]);
        assert_eq!(sub.on_api_key(), Some(false));
        assert!(meters(&ev).is_empty(), "{ev:?}");
        // Not said yet: no dollars either.
        let mut unknown = StreamMapper::new();
        assert!(meters(&map_all(&mut unknown, &[result(false, Some(0.0413), Some(since.clone()))])).is_empty());

        let mut key = StreamMapper::new();
        let ev = map_all(&mut key, &[init(Some("ANTHROPIC_API_KEY")), result(false, Some(0.0413), Some(since))]);
        assert_eq!(key.on_api_key(), Some(true));
        let metered = UsageMeter::Metered {
            input_tokens: 118, output_tokens: 9, cached_tokens: 100, spent_micro_usd: Some(41_300),
            cost_source: CostSource::Provider, credits_left_micro_usd: None, credit_limit_micro_usd: None,
        };
        let n = ev.len();
        assert_eq!(ev[n - 2], AgentEvent::Meter(metered), "{ev:?}");
        assert!(matches!(ev[n - 1], AgentEvent::TurnDone { error: None }));

        // An older CLI without the per-result share: the growth of the running total, with the result's tokens.
        let ev = map_all(&mut key, &[result(false, Some(0.0500), None)]);
        assert_eq!(meters(&ev), vec![UsageMeter::Metered {
            input_tokens: 115, output_tokens: 7, cached_tokens: 100, spent_micro_usd: Some(8_700),
            cost_source: CostSource::Provider, credits_left_micro_usd: None, credit_limit_micro_usd: None,
        }]);
        // A total that started again (`/clear`) counts from zero; nothing spent and no cost send nothing.
        let ev = map_all(&mut key, &[result(false, Some(0.0020), None)]);
        assert!(matches!(meters(&ev)[..], [UsageMeter::Metered { spent_micro_usd: Some(2_000), .. }]));
        let mut quiet = StreamMapper::new();
        map_all(&mut quiet, &[init(Some("apiKeyHelper"))]);
        let empty = json!({"type":"result","subtype":"success","is_error":false,"total_cost_usd":0.0,"model_usage_since_last_result":{}});
        assert!(meters(&map_all(&mut quiet, &[empty, result(false, None, None)])).is_empty());
    }

    #[test]
    fn no_meter_carries_a_session_id_a_uuid_a_scope_or_a_credential_time() {
        let reset = now_s() + HOUR_S;
        let mut m = StreamMapper::new();
        let ev = map_all(&mut m, &[
            init(Some("ANTHROPIC_API_KEY")),
            rate_limit_event(observed_info(reset, reset + 24 * HOUR_S)),
            rate_limit_event(json!({"status":"rejected","resetsAt":reset,"rateLimitType":"five_hour"})),
            result(true, Some(0.01), None),
            result(true, Some(0.02), None),
        ]);
        let ms = meters(&ev);
        assert!(ms.len() >= 4, "{ev:?}");
        for e in ev.iter().filter(|e| !matches!(e, AgentEvent::SessionStarted { .. })) {
            let text = serde_json::to_string(e).unwrap();
            for secret in [SID, UUID, SCOPE, CRED] {
                assert!(!text.contains(secret), "{secret} in {text}");
            }
        }
    }

    #[test]
    fn kept_meters_keep_the_latest_windows_and_add_up_dollars() {
        let five = |pct: f64| UsageMeter::Windows { windows: vec![UsageWindow { used_pct: pct_from_fraction(pct), ..UsageWindow::new("five_hour", LimitStatus::Allowed) }] };
        let cost = |micro: u64, tokens: u64| UsageMeter::Metered {
            input_tokens: tokens, output_tokens: 1, cached_tokens: 0, spent_micro_usd: Some(micro),
            cost_source: CostSource::Provider, credits_left_micro_usd: None, credit_limit_micro_usd: None,
        };
        let mut kept = Vec::new();
        keep_meter(&mut kept, five(0.1));
        keep_meter(&mut kept, cost(500, 10));
        keep_meter(&mut kept, five(0.2));
        keep_meter(&mut kept, cost(250, 5));
        keep_meter(&mut kept, UsageMeter::Unknown { turns_5h: 3, note: None });
        assert_eq!(kept, vec![five(0.2), UsageMeter::Metered {
            input_tokens: 15, output_tokens: 2, cached_tokens: 0, spent_micro_usd: Some(750),
            cost_source: CostSource::Provider, credits_left_micro_usd: None, credit_limit_micro_usd: None,
        }, UsageMeter::Unknown { turns_5h: 3, note: None }]);
    }
}
