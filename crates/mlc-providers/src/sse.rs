//! Incremental Server-Sent Events parser and the byte-stream → `ChatEvent`
//! stream adapter shared by both providers.

use bytes::Bytes;
use futures::stream::{BoxStream, Stream, StreamExt};
use mlc_llm::{ChatEvent, LlmError, LlmResult};
use std::collections::VecDeque;
use std::time::Duration;

/// One dispatched SSE event.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SseEvent {
    /// `event:` field (empty if absent).
    pub event: String,
    /// `data:` lines joined with `\n`.
    pub data: String,
}

/// Longest line, and longest event (all `data:` lines together), the parser accepts. A generated image arrives as
/// one base64 `data:` line of several MB (an item is at most 20 MiB, which is about 27 MB of base64), so the limit
/// leaves room for that and for the JSON around it, and still ends a server that never sends a newline.
pub const MAX_SSE_BYTES: usize = 32 * 1024 * 1024;

/// Feed arbitrary byte chunks; complete events come out in order.
/// Handles `\n`, `\r\n` and `\r` line endings, comments and multi-line data.
#[derive(Debug)]
pub struct SseParser {
    buf: Vec<u8>,
    /// Bytes of `buf` already searched for a line end (a long line arrives in many chunks; searching it again from
    /// its start each time would be quadratic).
    scanned: usize,
    event: String,
    data: Vec<String>,
    data_bytes: usize,
    has_data: bool,
    limit: usize,
    overflowed: bool,
}

impl Default for SseParser {
    fn default() -> Self { Self::with_limit(MAX_SSE_BYTES) }
}

impl SseParser {
    pub fn new() -> Self { Self::default() }

    /// A parser that gives up (see [`overflowed`](Self::overflowed)) when one line or one event exceeds `limit` bytes.
    pub fn with_limit(limit: usize) -> Self {
        Self { buf: Vec::new(), scanned: 0, event: String::new(), data: Vec::new(), data_bytes: 0, has_data: false, limit, overflowed: false }
    }

    /// True once a line or an event was longer than the limit. The parser then drops its input and yields nothing more:
    /// the caller ends the stream with an error rather than showing half of an event.
    pub fn overflowed(&self) -> bool { self.overflowed }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        let mut out = Vec::new();
        if self.overflowed {
            return out;
        }
        self.buf.extend_from_slice(chunk);
        loop {
            let from = self.scanned.min(self.buf.len());
            let Some(rel) = self.buf[from..].iter().position(|&b| b == b'\n' || b == b'\r') else {
                self.scanned = self.buf.len();
                break;
            };
            let pos = from + rel;
            // A lone '\r' at the end of the buffer might be the first half of "\r\n".
            if self.buf[pos] == b'\r' && pos + 1 == self.buf.len() {
                self.scanned = pos;
                break;
            }
            let skip = if self.buf[pos] == b'\r' && self.buf.get(pos + 1) == Some(&b'\n') { 2 } else { 1 };
            let line: Vec<u8> = self.buf.drain(..pos + skip).take(pos).collect();
            self.scanned = 0;
            let line = String::from_utf8_lossy(&line);
            self.line(&line, &mut out);
            if self.overflowed {
                return out;
            }
        }
        if self.buf.len() > self.limit {
            self.overflow();
        }
        out
    }

    fn overflow(&mut self) {
        self.overflowed = true;
        self.buf = Vec::new();
        self.scanned = 0;
        self.data = Vec::new();
        self.data_bytes = 0;
        self.has_data = false;
    }

    /// Flushes a trailing event that was not terminated by a blank line.
    pub fn finish(&mut self) -> Vec<SseEvent> {
        let mut out = Vec::new();
        if self.overflowed {
            return out;
        }
        if !self.buf.is_empty() {
            let rest = std::mem::take(&mut self.buf);
            let line = String::from_utf8_lossy(&rest).trim_end_matches('\r').to_string();
            self.line(&line, &mut out);
        }
        self.line("", &mut out);
        out
    }

    fn line(&mut self, line: &str, out: &mut Vec<SseEvent>) {
        if line.is_empty() {
            if self.has_data {
                out.push(SseEvent { event: std::mem::take(&mut self.event), data: self.data.join("\n") });
            }
            self.event.clear();
            self.data.clear();
            self.data_bytes = 0;
            self.has_data = false;
            return;
        }
        if line.starts_with(':') {
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => self.event = value.to_string(),
            "data" => {
                self.data_bytes = self.data_bytes.saturating_add(value.len() + 1);
                if value.len() > self.limit || self.data_bytes > self.limit {
                    self.overflow();
                    return;
                }
                self.data.push(value.to_string());
                self.has_data = true;
            }
            _ => {}
        }
    }
}

/// Maps SSE events to chat events. Pushing an `Err` or a `Done` ends the stream.
pub trait EventMapper: Send + 'static {
    fn on_event(&mut self, ev: &SseEvent, out: &mut Vec<LlmResult<ChatEvent>>);
    /// Called at end of input if the mapper has not finished yet.
    fn on_eof(&mut self, out: &mut Vec<LlmResult<ChatEvent>>);
}

/// Runs all of `bytes` through a mapper at once (tests, debugging).
pub fn map_all<M: EventMapper>(mut mapper: M, bytes: &[u8]) -> Vec<LlmResult<ChatEvent>> {
    let mut parser = SseParser::new();
    let mut out = Vec::new();
    let mut events = parser.push(bytes);
    events.extend(parser.finish());
    for ev in events {
        mapper.on_event(&ev, &mut out);
        if ends(&out) {
            return truncate_after_end(out);
        }
    }
    if parser.overflowed() {
        out.push(Err(too_long()));
        return truncate_after_end(out);
    }
    mapper.on_eof(&mut out);
    truncate_after_end(out)
}

fn too_long() -> LlmError { LlmError::Protocol(format!("a stream event is larger than {} MiB", MAX_SSE_BYTES / (1024 * 1024))) }

fn is_terminal(e: &LlmResult<ChatEvent>) -> bool { matches!(e, Err(_) | Ok(ChatEvent::Done { .. })) }

fn ends(out: &[LlmResult<ChatEvent>]) -> bool { out.iter().any(is_terminal) }

fn truncate_after_end(mut out: Vec<LlmResult<ChatEvent>>) -> Vec<LlmResult<ChatEvent>> {
    if let Some(i) = out.iter().position(is_terminal) {
        out.truncate(i + 1);
    }
    out
}

/// Default idle timeout between two chunks of a streaming response.
pub const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// Adapts an HTTP body byte stream into a `ChatEvent` stream.
pub fn event_stream<S, E, M>(bytes: S, mapper: M, idle: Duration) -> BoxStream<'static, LlmResult<ChatEvent>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::fmt::Display + Send + 'static,
    M: EventMapper,
{
    struct St<S, M> {
        bytes: std::pin::Pin<Box<S>>,
        parser: SseParser,
        mapper: M,
        queue: VecDeque<LlmResult<ChatEvent>>,
        finished: bool,
    }
    let st = St { bytes: Box::pin(bytes), parser: SseParser::new(), mapper, queue: VecDeque::new(), finished: false };
    futures::stream::unfold(st, move |mut st| async move {
        loop {
            if let Some(ev) = st.queue.pop_front() {
                if is_terminal(&ev) {
                    st.queue.clear();
                    st.finished = true;
                }
                return Some((ev, st));
            }
            if st.finished {
                return None;
            }
            let mut out = Vec::new();
            match tokio::time::timeout(idle, st.bytes.next()).await {
                Err(_) => out.push(Err(LlmError::Transport(format!("stream idle for {}s", idle.as_secs())))),
                Ok(Some(Err(e))) => out.push(Err(LlmError::Transport(e.to_string()))),
                Ok(Some(Ok(chunk))) => {
                    for ev in st.parser.push(&chunk) {
                        st.mapper.on_event(&ev, &mut out);
                        if ends(&out) {
                            break;
                        }
                    }
                    if st.parser.overflowed() && !ends(&out) {
                        out.push(Err(too_long()));
                    }
                }
                Ok(None) => {
                    for ev in st.parser.finish() {
                        st.mapper.on_event(&ev, &mut out);
                        if ends(&out) {
                            break;
                        }
                    }
                    if st.parser.overflowed() && !ends(&out) {
                        out.push(Err(too_long()));
                    }
                    if !ends(&out) {
                        st.mapper.on_eof(&mut out);
                    }
                    st.finished = true;
                }
            }
            st.queue.extend(truncate_after_end(out));
        }
    })
    .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_split_chunks_and_line_endings() {
        let mut p = SseParser::new();
        let mut evs = p.push(b"event: a\r\ndata: {\"x\"");
        assert!(evs.is_empty());
        evs.extend(p.push(b":1}\r"));
        evs.extend(p.push(b"\n\r\n: comment\n\ndata: l1\ndata: l2\n\n"));
        evs.extend(p.push(b"data:nospace\r\r"));
        evs.extend(p.push(b"data: tail"));
        evs.extend(p.finish());
        assert_eq!(
            evs,
            vec![
                SseEvent { event: "a".into(), data: "{\"x\":1}".into() },
                SseEvent { event: "".into(), data: "l1\nl2".into() },
                SseEvent { event: "".into(), data: "nospace".into() },
                SseEvent { event: "".into(), data: "tail".into() },
            ]
        );
    }

    #[test]
    fn byte_at_a_time() {
        let input = b"event: e\ndata: hello\n\ndata: [DONE]\n\n";
        let mut p = SseParser::new();
        let mut evs = Vec::new();
        for b in input {
            evs.extend(p.push(&[*b]));
        }
        evs.extend(p.finish());
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].data, "hello");
        assert_eq!(evs[1].data, "[DONE]");
    }

    #[test]
    fn a_long_line_in_small_chunks_is_parsed_in_linear_time_and_intact() {
        let payload = "x".repeat(8 * 1024 * 1024);
        let input = format!("data: {payload}\n\n");
        let mut p = SseParser::new();
        let mut evs = Vec::new();
        let start = std::time::Instant::now();
        for chunk in input.as_bytes().chunks(4096) {
            evs.extend(p.push(chunk));
        }
        assert!(start.elapsed().as_secs() < 5, "re-scanning the buffer on every chunk is quadratic");
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].data.len(), payload.len());
        assert!(!p.overflowed());
    }

    #[test]
    fn a_line_or_event_over_the_limit_overflows_and_stops_the_parser() {
        // One endless line, no newline.
        let mut p = SseParser::with_limit(1000);
        assert!(p.push(&[b'a'; 600]).is_empty() && !p.overflowed());
        assert!(p.push(&[b'a'; 600]).is_empty());
        assert!(p.overflowed());
        assert!(p.push(b"data: late\n\n").is_empty(), "nothing after an overflow");
        assert!(p.finish().is_empty());
        // Many short data lines of one event add up.
        let mut p = SseParser::with_limit(1000);
        let mut evs = p.push(b"data: ok\n\n");
        for _ in 0..200 {
            evs.extend(p.push(b"data: 0123456789\n"));
        }
        assert_eq!(evs.len(), 1, "the event before the flood was delivered");
        assert!(p.overflowed());
        // A line exactly at the limit is fine.
        let mut p = SseParser::with_limit(1000);
        let mut line = b"data: ".to_vec();
        line.extend(std::iter::repeat_n(b'a', 994));
        line.extend_from_slice(b"\n\n");
        assert_eq!(p.push(&line).len(), 1);
        assert!(!p.overflowed());
    }

    #[test]
    fn a_lone_cr_at_a_chunk_edge_still_pairs_with_the_following_lf() {
        let mut p = SseParser::new();
        let mut evs = p.push(b"data: a\r");
        evs.extend(p.push(b"\n\r"));
        evs.extend(p.push(b"\ndata: b\r\n\r\n"));
        assert_eq!(evs.iter().map(|e| e.data.as_str()).collect::<Vec<_>>(), ["a", "b"]);
    }
}
