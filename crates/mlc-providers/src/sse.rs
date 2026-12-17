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

/// Feed arbitrary byte chunks; complete events come out in order.
/// Handles `\n`, `\r\n` and `\r` line endings, comments and multi-line data.
#[derive(Default, Debug)]
pub struct SseParser {
    buf: Vec<u8>,
    event: String,
    data: Vec<String>,
    has_data: bool,
}

impl SseParser {
    pub fn new() -> Self { Self::default() }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n' || b == b'\r') {
            // A lone '\r' at the end of the buffer might be the first half of "\r\n".
            if self.buf[pos] == b'\r' && pos + 1 == self.buf.len() {
                break;
            }
            let skip = if self.buf[pos] == b'\r' && self.buf.get(pos + 1) == Some(&b'\n') { 2 } else { 1 };
            let line: Vec<u8> = self.buf.drain(..pos + skip).take(pos).collect();
            let line = String::from_utf8_lossy(&line);
            self.line(&line, &mut out);
        }
        out
    }

    /// Flushes a trailing event that was not terminated by a blank line.
    pub fn finish(&mut self) -> Vec<SseEvent> {
        let mut out = Vec::new();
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
    for ev in parser.push(bytes).into_iter().chain(parser.finish()) {
        mapper.on_event(&ev, &mut out);
        if ends(&out) {
            return truncate_after_end(out);
        }
    }
    mapper.on_eof(&mut out);
    truncate_after_end(out)
}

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
                }
                Ok(None) => {
                    for ev in st.parser.finish() {
                        st.mapper.on_event(&ev, &mut out);
                        if ends(&out) {
                            break;
                        }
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
}
