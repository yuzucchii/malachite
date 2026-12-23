//! Reading the output of `claude` line by line with a limit: a line without an end must not fill the daemon's memory,
//! and bytes that are not UTF-8 must not end the reading.

use tokio::io::{AsyncBufRead, AsyncBufReadExt};

/// One stdout line: large enough for a tool result with a big image or PDF in it.
pub(crate) const MAX_STDOUT_LINE: usize = 64 * 1024 * 1024;
/// One stderr line: it is logged, and the last ones are shown when `claude` dies.
pub(crate) const MAX_STDERR_LINE: usize = 4 * 1024;

pub(crate) struct Line {
    pub text: String,
    /// The line was longer than the limit; `text` is its beginning.
    pub cut: bool,
}

/// The next line without its end, at most `max` bytes of it (the rest is read and dropped); `None` at the end.
pub(crate) async fn next_line<R: AsyncBufRead + Unpin>(r: &mut R, max: usize) -> std::io::Result<Option<Line>> {
    let mut buf: Vec<u8> = Vec::new();
    let (mut cut, mut any) = (false, false);
    loop {
        let chunk = r.fill_buf().await?;
        if chunk.is_empty() {
            if !any {
                return Ok(None);
            }
            break;
        }
        any = true;
        let end = chunk.iter().position(|b| *b == b'\n');
        let line = &chunk[..end.unwrap_or(chunk.len())];
        let room = max - buf.len();
        cut |= line.len() > room;
        buf.extend_from_slice(&line[..line.len().min(room)]);
        let used = line.len() + usize::from(end.is_some());
        r.consume(used);
        if end.is_some() {
            break;
        }
    }
    if buf.last() == Some(&b'\r') && !cut {
        buf.pop();
    }
    Ok(Some(Line { text: String::from_utf8_lossy(&buf).into_owned(), cut }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    async fn all(data: &[u8], max: usize) -> Vec<(String, bool)> {
        let mut r = BufReader::with_capacity(4, data);
        let mut out = vec![];
        while let Some(l) = next_line(&mut r, max).await.unwrap() {
            out.push((l.text, l.cut));
        }
        out
    }

    #[tokio::test]
    async fn a_line_over_the_limit_is_cut_and_the_next_one_is_whole() {
        let got = all(b"short\n0123456789abc\n\nafter\r\nlast", 10).await;
        let want = [("short", false), ("0123456789", true), ("", false), ("after", false), ("last", false)];
        assert_eq!(got, want.map(|(t, c)| (t.to_string(), c)));
    }

    #[tokio::test]
    async fn bytes_that_are_no_text_do_not_end_the_reading() {
        let got = all(b"a\xff\nb\n", 100).await;
        assert_eq!(got.len(), 2);
        assert_eq!(got[1].0, "b");
    }
}
