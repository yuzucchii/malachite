//! Brave Search API client (docs/specs/providers.md §10).
//!
//! `GET {base}/web/search?q=…&count=…&freshness=…&country=…` with `X-Subscription-Token: <key>`. Results are in
//! `web.results[]` (`title`, `url`, `description`, `age`). Freshness maps `day|week|month|year` to Brave's
//! `pd|pw|pm|py`. Docs: the row in `data/providers/extra.json`.
//!
//! Every call spends the user's quota: nothing here retries, and redirects are not followed (a redirect would
//! carry the key header to wherever it points).

use crate::{Result, SearchError};
use mlc_protocol::{SearchHit, SearchQuery, SearchResults, WebSource};
use serde_json::Value;

pub struct Brave {
    key: String,
    base: String,
    client: reqwest::Client,
}

/// Brave's documented limit on `q`.
const MAX_QUERY_CHARS: usize = 400;

impl Brave {
    pub fn new(key: impl Into<String>, base_url: Option<String>) -> Self {
        Self {
            key: key.into(),
            base: base_url.unwrap_or_else(|| "https://api.search.brave.com/res/v1".into()),
            client: util::client(),
        }
    }

    pub async fn search(&self, q: &SearchQuery) -> Result<SearchResults> {
        let query = util::clean_query(&q.query, MAX_QUERY_CHARS)?;
        let count = util::clamp_count(q.count);
        let mut params: Vec<(&str, String)> = vec![
            ("q", query.clone()),
            ("count", count.to_string()),
            // Without this Brave wraps matched words in <strong> tags.
            ("text_decorations", "false".into()),
        ];
        if let Some(f) = q.freshness.as_deref().and_then(freshness_code) {
            params.push(("freshness", f.into()));
        }
        if let Some(c) = util::country(q.country.as_deref()) {
            params.push(("country", c));
        }
        let body = self.get(&params).await?;
        Ok(SearchResults { source: WebSource::Brave, query, hits: parse_hits(&body, count)? })
    }

    /// Cheap authenticated call for `Request::TestKey`: a one-result search. Returns a line for the user.
    pub async fn check(&self) -> Result<String> {
        let body = self.get(&[("q", "test".to_string()), ("count", "1".to_string())]).await?;
        // The key is good if the answer is a JSON object; an empty result list is fine.
        match serde_json::from_slice::<Value>(&body) {
            Ok(Value::Object(_)) => Ok("Brave key accepted".into()),
            _ => Err(SearchError::Protocol("Brave answered with something that is not a JSON object".into())),
        }
    }

    async fn get(&self, params: &[(&str, String)]) -> Result<Vec<u8>> {
        let key = self.key.trim();
        if key.is_empty() {
            return Err(SearchError::Unauthorized("no Brave Search key is set".into()));
        }
        let token = util::secret_header(key, "Brave Search")?;
        let url = util::endpoint(&self.base, "web/search")?;
        let req = self
            .client
            .get(url)
            .query(params)
            .header("X-Subscription-Token", token)
            .header(reqwest::header::ACCEPT, "application/json");
        util::send(req, "Brave Search").await
    }
}

fn freshness_code(f: &str) -> Option<&'static str> {
    match f.trim().to_ascii_lowercase().as_str() {
        "day" => Some("pd"),
        "week" => Some("pw"),
        "month" => Some("pm"),
        "year" => Some("py"),
        _ => None,
    }
}

/// Untrusted JSON in, at most `count` clean hits out. A body without `web.results` is "no results".
fn parse_hits(body: &[u8], count: usize) -> Result<Vec<SearchHit>> {
    let v: Value = serde_json::from_slice(body).map_err(|_| SearchError::Protocol("Brave answered with invalid JSON".into()))?;
    if !v.is_object() {
        return Err(SearchError::Protocol("Brave answered with something that is not a JSON object".into()));
    }
    let Some(results) = v.get("web").and_then(|w| w.get("results")).and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut hits = Vec::new();
    for r in results {
        if hits.len() >= count {
            break;
        }
        let Some(url) = r.get("url").and_then(Value::as_str).and_then(util::http_url) else { continue };
        let text = |k: &str, max: usize| r.get(k).and_then(Value::as_str).map(|s| util::clean_text(s, max)).unwrap_or_default();
        let age = r
            .get("age")
            .and_then(Value::as_str)
            .or_else(|| r.get("page_age").and_then(Value::as_str))
            .map(|a| util::clean_text(a, 60))
            .filter(|a| !a.is_empty());
        hits.push(SearchHit { title: text("title", util::MAX_TITLE_CHARS), url, snippet: text("description", util::MAX_SNIPPET_CHARS), age });
    }
    Ok(hits)
}

/// Helpers shared with `firecrawl.rs` (this crate's `lib.rs` is not ours to extend with a new module).
pub(crate) mod util {
    use super::*;
    use reqwest::header::{HeaderValue, RETRY_AFTER};
    use std::time::Duration;

    pub const MAX_BODY: usize = 4 * 1024 * 1024;
    pub const MAX_TITLE_CHARS: usize = 200;
    pub const MAX_SNIPPET_CHARS: usize = 600;
    const MAX_ERROR_BODY: usize = 64 * 1024;
    const MAX_URL_LEN: usize = 2048;

    /// Same user agent and timeouts as `crate::http_client`, but without redirects: these requests carry a key
    /// in a header that reqwest would not strip on a cross-host redirect.
    pub fn client() -> reqwest::Client {
        let b = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("malachite/", env!("CARGO_PKG_VERSION")));
        // A developer's proxy settings must not capture the local fake servers of the tests.
        #[cfg(test)]
        let b = b.no_proxy();
        b.build().unwrap_or_default()
    }

    /// `value` as a header that logs and debug output hide. A key with line breaks is refused, not sent.
    pub fn secret_header(value: &str, who: &str) -> Result<HeaderValue> {
        let mut h = HeaderValue::from_str(value).map_err(|_| SearchError::Unauthorized(format!("the {who} key contains characters that cannot be sent")))?;
        h.set_sensitive(true);
        Ok(h)
    }

    pub fn endpoint(base: &str, path: &str) -> Result<String> {
        let base = base.trim().trim_end_matches('/');
        let ok = url::Url::parse(base).map(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some()).unwrap_or(false);
        if !ok {
            return Err(SearchError::Other("the base URL must be an http or https URL".into()));
        }
        Ok(format!("{base}/{path}"))
    }

    pub fn clean_query(q: &str, max: usize) -> Result<String> {
        let q = clean_text(q, max);
        if q.is_empty() {
            return Err(SearchError::Other("the search query is empty".into()));
        }
        Ok(q)
    }

    /// Results wanted: 1..=20, default 10.
    pub fn clamp_count(count: Option<u8>) -> usize {
        usize::from(count.unwrap_or(10).clamp(1, 20))
    }

    /// A two-letter country code, upper-cased; anything else is dropped rather than sent.
    pub fn country(c: Option<&str>) -> Option<String> {
        let c = c?.trim();
        (c.len() == 2 && c.bytes().all(|b| b.is_ascii_alphabetic())).then(|| c.to_ascii_uppercase())
    }

    /// An http(s) URL with a host, bounded in size; anything else (javascript:, data:, relative) is not a hit.
    pub fn http_url(s: &str) -> Option<String> {
        let s = s.trim();
        if s.is_empty() || s.len() > MAX_URL_LEN {
            return None;
        }
        let u = url::Url::parse(s).ok()?;
        (matches!(u.scheme(), "http" | "https") && u.host_str().is_some()).then(|| u.to_string())
    }

    /// At most `max` characters; a cut ends in an ellipsis that counts toward the limit.
    pub fn truncate_chars(s: &str, max: usize) -> String {
        match s.char_indices().nth(max) {
            None => s.to_string(),
            Some(_) if max == 0 => String::new(),
            Some(_) => {
                let end = s.char_indices().nth(max - 1).map_or(s.len(), |(i, _)| i);
                format!("{}…", &s[..end])
            }
        }
    }

    /// Single-line plain text for a snippet or title: simple markup tags removed, common entities decoded,
    /// control characters and runs of whitespace collapsed, then truncated.
    pub fn clean_text(s: &str, max: usize) -> String {
        // Work on a bounded prefix: nothing longer than a few times the limit can survive anyway.
        let cut = s.char_indices().nth(max.saturating_mul(4).saturating_add(64)).map_or(s.len(), |(i, _)| i);
        let decoded = decode_entities(&strip_simple_tags(&s[..cut]));
        let mut out = String::with_capacity(decoded.len());
        for word in decoded.split(|c: char| c.is_whitespace() || c.is_control()).filter(|w| !w.is_empty()) {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(word);
        }
        truncate_chars(&out, max)
    }

    /// Removes `<strong>`, `</b>` and the like (a bare tag name, no attributes); a `<` in prose stays.
    fn strip_simple_tags(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut rest = s;
        while let Some(i) = rest.find('<') {
            out.push_str(&rest[..i]);
            let after = &rest[i + 1..];
            let tag_len = after.find('>').filter(|&j| {
                let name = after[..j].strip_prefix('/').unwrap_or(&after[..j]);
                (1..=10).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric())
            });
            match tag_len {
                Some(j) => rest = &after[j + 1..],
                None => {
                    out.push('<');
                    rest = after;
                }
            }
        }
        out.push_str(rest);
        out
    }

    fn decode_entities(s: &str) -> String {
        // `&amp;` last, so "&amp;lt;" ends up as "&lt;" and not "<".
        s.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&#x27;", "'")
            .replace("&#39;", "'")
            .replace("&nbsp;", " ")
            .replace("&amp;", "&")
    }

    /// Thousands separators: 1482 -> "1,482".
    pub fn thousands(n: u64) -> String {
        let digits = n.to_string();
        let mut out = String::with_capacity(digits.len() + digits.len() / 3);
        for (i, c) in digits.chars().enumerate() {
            if i > 0 && (digits.len() - i).is_multiple_of(3) {
                out.push(',');
            }
            out.push(c);
        }
        out
    }

    /// Send one request (never retried: calls spend credits) and return the body of a 2xx answer, capped.
    pub async fn send(req: reqwest::RequestBuilder, who: &str) -> Result<Vec<u8>> {
        let resp = req.send().await.map_err(transport)?;
        let status = resp.status();
        if status.is_success() {
            let (body, exceeded) = read_capped(resp, MAX_BODY).await?;
            if exceeded {
                return Err(SearchError::Protocol(format!("{who} answered with more than 4 MiB")));
            }
            return Ok(body);
        }
        let retry_after = resp.headers().get(RETRY_AFTER).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<u64>().ok());
        // The error text is a courtesy: a body that cannot be read does not change the verdict.
        let body = read_capped(resp, MAX_ERROR_BODY).await.map(|(b, _)| b).unwrap_or_default();
        Err(map_status(status.as_u16(), retry_after, &body, who))
    }

    fn transport(e: reqwest::Error) -> SearchError {
        if e.is_timeout() {
            SearchError::Transport("the request timed out".into())
        } else if e.is_connect() {
            SearchError::Transport(format!("could not connect: {}", e.without_url()))
        } else {
            SearchError::Transport(e.without_url().to_string())
        }
    }

    /// Reads at most `cap` bytes; the flag says the body was longer (the rest is not read).
    async fn read_capped(mut resp: reqwest::Response, cap: usize) -> Result<(Vec<u8>, bool)> {
        if resp.content_length().is_some_and(|n| n > cap as u64) {
            return Ok((Vec::new(), true));
        }
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(transport)? {
            if body.len().saturating_add(chunk.len()) > cap {
                return Ok((body, true));
            }
            body.extend_from_slice(&chunk);
        }
        Ok((body, false))
    }

    /// The error a non-2xx answer stands for. A quota message wins over the status (some providers say 429 or
    /// 403 for an empty account), except for 401, which is always the key.
    pub fn map_status(status: u16, retry_after: Option<u64>, body: &[u8], who: &str) -> SearchError {
        let msg = error_message(body);
        if status == 401 {
            return SearchError::Unauthorized(format!("{who} rejected the key ({status}){}", suffix(&msg)));
        }
        if status == 402 || (status < 500 && mentions_quota(body)) {
            return SearchError::Quota(if msg.is_empty() { format!("{who} reports no credits or quota left") } else { msg });
        }
        match status {
            403 => SearchError::Unauthorized(format!("{who} refused the key ({status}){}", suffix(&msg))),
            429 => SearchError::RateLimited { retry_after },
            _ => SearchError::Http { status, body: msg },
        }
    }

    /// A 2xx answer whose own body says `success: false`.
    pub fn map_failure_message(msg: &str, who: &str) -> SearchError {
        if mentions_quota(msg.as_bytes()) {
            SearchError::Quota(clean_text(msg, 300))
        } else {
            SearchError::Protocol(format!("{who} reported a failure: {}", clean_text(msg, 300)))
        }
    }

    fn suffix(msg: &str) -> String {
        if msg.is_empty() { String::new() } else { format!(": {msg}") }
    }

    fn mentions_quota(body: &[u8]) -> bool {
        let lower = String::from_utf8_lossy(body).to_ascii_lowercase();
        ["quota", "credit", "insufficient", "usage limit"].iter().any(|k| lower.contains(k))
    }

    /// The human part of an error body: `error`, `error.detail`, `error.message`, `message` or `detail`, else the
    /// raw text. Short and single-line.
    pub fn error_message(body: &[u8]) -> String {
        if let Ok(v) = serde_json::from_slice::<Value>(body) {
            let err = v.get("error");
            let found = [
                err.and_then(Value::as_str),
                err.and_then(|e| e.get("detail")).and_then(Value::as_str),
                err.and_then(|e| e.get("message")).and_then(Value::as_str),
                v.get("message").and_then(Value::as_str),
                v.get("detail").and_then(Value::as_str),
                err.and_then(|e| e.get("code")).and_then(Value::as_str),
            ]
            .into_iter()
            .flatten()
            .map(|s| clean_text(s, 300))
            .find(|s| !s.is_empty());
            if let Some(m) = found {
                return m;
            }
        }
        clean_text(&String::from_utf8_lossy(&body[..body.len().min(2048)]), 300)
    }
}

/// A hand-rolled HTTP server for the tests of both clients: no real network.
#[cfg(test)]
pub(crate) mod fake {
    use std::collections::BTreeMap;
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[derive(Clone, Debug, Default)]
    pub struct Captured {
        pub request_line: String,
        pub headers: BTreeMap<String, String>,
        pub body: Vec<u8>,
    }

    pub struct Server {
        pub addr: SocketAddr,
        pub seen: Arc<Mutex<Vec<Captured>>>,
    }

    impl Server {
        pub fn base(&self) -> String { format!("http://{}", self.addr) }
        pub fn requests(&self) -> Vec<Captured> { self.seen.lock().unwrap().clone() }
        pub fn json_body(&self) -> serde_json::Value { serde_json::from_slice(&self.requests()[0].body).unwrap() }
    }

    /// A complete response with a Content-Length.
    pub fn reply(status: u16, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
        let mut out = format!("HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
        for (k, v) in headers {
            out.push_str(&format!("{k}: {v}\r\n"));
        }
        out.push_str("\r\n");
        let mut bytes = out.into_bytes();
        bytes.extend_from_slice(body);
        bytes
    }

    pub fn json(status: u16, body: &str) -> Vec<u8> { reply(status, &[("Content-Type", "application/json")], body.as_bytes()) }

    /// A response whose end is the closing of the connection (no length announced).
    pub fn reply_unsized(body: &[u8]) -> Vec<u8> {
        let mut bytes = b"HTTP/1.1 200 X\r\nConnection: close\r\nContent-Type: application/json\r\n\r\n".to_vec();
        bytes.extend_from_slice(body);
        bytes
    }

    /// Answers the n-th connection with `replies[n]` (the last one repeats) and records every request.
    pub async fn serve(replies: Vec<Vec<u8>>) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            let mut n = 0usize;
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let reply = replies[n.min(replies.len() - 1)].clone();
                n += 1;
                let log = log.clone();
                tokio::spawn(async move {
                    let cap = read_request(&mut sock).await;
                    log.lock().unwrap().push(cap);
                    // The client may hang up early (the body cap): not an error here.
                    let _ = sock.write_all(&reply).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        Server { addr, seen }
    }

    async fn read_request(sock: &mut tokio::net::TcpStream) -> Captured {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let head_end = loop {
            if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break p + 4;
            }
            match sock.read(&mut tmp).await {
                Ok(0) | Err(_) => break buf.len(),
                Ok(k) => buf.extend_from_slice(&tmp[..k]),
            }
        };
        let head = String::from_utf8_lossy(&buf[..head_end.min(buf.len())]).to_string();
        let mut lines = head.split("\r\n");
        let request_line = lines.next().unwrap_or("").to_string();
        let headers: BTreeMap<String, String> = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
            .collect();
        let want: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
        let mut body = buf[head_end.min(buf.len())..].to_vec();
        while body.len() < want {
            match sock.read(&mut tmp).await {
                Ok(0) | Err(_) => break,
                Ok(k) => body.extend_from_slice(&tmp[..k]),
            }
        }
        Captured { request_line, headers, body }
    }

    /// Header names a client may send: the key's own header and the shared identification, nothing else.
    pub fn assert_only_expected_headers(c: &Captured, key_header: Option<&str>) {
        let allowed = ["host", "accept", "user-agent", "content-type", "content-length"];
        for name in c.headers.keys() {
            assert!(allowed.contains(&name.as_str()) || Some(name.as_str()) == key_header, "unexpected header {name}");
        }
        assert!(c.headers["user-agent"].starts_with("malachite/"));
    }
}

#[cfg(test)]
mod tests {
    use super::fake::*;
    use super::util::*;
    use super::*;

    const KEY: &str = "BSA-test-key-123";

    fn brave(server: &Server) -> Brave { Brave::new(KEY, Some(format!("{}/res/v1", server.base()))) }

    fn query(q: &str) -> SearchQuery { SearchQuery { query: q.into(), ..Default::default() } }

    #[tokio::test]
    async fn request_shape_follows_the_docs() {
        let s = serve(vec![json(200, r#"{"web":{"results":[]}}"#)]).await;
        let q = SearchQuery {
            query: "rust  async\n trait".into(),
            count: Some(200),
            freshness: Some("Week".into()),
            country: Some("de".into()),
            source: None,
        };
        let out = brave(&s).search(&q).await.unwrap();
        assert_eq!(out.source, WebSource::Brave);
        assert_eq!(out.query, "rust async trait");
        let reqs = s.requests();
        assert_eq!(reqs.len(), 1);
        let r = &reqs[0];
        let line = r.request_line.as_str();
        assert!(line.starts_with("GET /res/v1/web/search?"), "{line}");
        for part in ["q=rust+async+trait", "count=20", "freshness=pw", "country=DE", "text_decorations=false"] {
            assert!(line.contains(part), "{part} missing in {line}");
        }
        assert_eq!(r.headers["x-subscription-token"], KEY);
        assert_eq!(r.headers["accept"], "application/json");
        assert!(!line.contains(KEY), "the key must stay out of the URL");
        assert_only_expected_headers(r, Some("x-subscription-token"));
    }

    #[tokio::test]
    async fn unknown_freshness_and_bad_country_are_not_sent() {
        let s = serve(vec![json(200, "{}")]).await;
        let q = SearchQuery { query: "x".into(), freshness: Some("pd&evil=1".into()), country: Some("USA".into()), ..Default::default() };
        brave(&s).search(&q).await.unwrap();
        let line = &s.requests()[0].request_line;
        assert!(!line.contains("freshness") && !line.contains("country") && !line.contains("evil"), "{line}");
    }

    #[tokio::test]
    async fn hits_are_cleaned_bounded_and_filtered() {
        let long_desc = "d".repeat(5000);
        let long_title = "t".repeat(900);
        let body = serde_json::json!({"web": {"results": [
            {"title": "A <strong>bold</strong> &amp; fine", "url": "https://a.example/x", "description": "one &lt;two&gt;\n three", "age": "3 days ago"},
            {"title": "ftp", "url": "ftp://a.example/x", "description": "no"},
            {"title": "js", "url": "javascript:alert(1)", "description": "no"},
            {"title": "relative", "url": "/just/a/path", "description": "no"},
            {"title": "no url", "description": "no"},
            {"title": long_title, "url": "http://b.example/", "description": long_desc, "page_age": "2025-01-01T00:00:00"},
            {"title": "third", "url": "https://c.example/", "description": "c"},
            {"title": "fourth", "url": "https://d.example/", "description": "d"},
        ]}})
        .to_string();
        let s = serve(vec![json(200, &body)]).await;
        let q = SearchQuery { query: "x".into(), count: Some(3), ..Default::default() };
        let hits = brave(&s).search(&q).await.unwrap().hits;
        assert_eq!(hits.len(), 3, "at most count, invalid urls dropped");
        assert_eq!(hits[0].title, "A bold & fine");
        assert_eq!(hits[0].snippet, "one <two> three");
        assert_eq!(hits[0].age.as_deref(), Some("3 days ago"));
        assert_eq!(hits[1].url, "http://b.example/");
        assert_eq!(hits[1].title.chars().count(), 200);
        assert_eq!(hits[1].snippet.chars().count(), 600);
        assert!(hits[1].snippet.ends_with('…'));
        assert_eq!(hits[1].age.as_deref(), Some("2025-01-01T00:00:00"));
        assert_eq!(hits[2].url, "https://c.example/");
    }

    #[tokio::test]
    async fn hostile_json_never_panics() {
        for body in [
            "null", "[]", "42", r#""str""#, "{}", r#"{"web":null}"#, r#"{"web":{"results":"x"}}"#,
            r#"{"web":{"results":[null,1,"a",[],{"url":5,"title":{}}]}}"#,
        ] {
            let r = parse_hits(body.as_bytes(), 5);
            match body {
                "null" | "[]" | "42" | r#""str""# => assert!(matches!(r, Err(SearchError::Protocol(_))), "{body}"),
                _ => assert!(r.unwrap().is_empty(), "{body}"),
            }
        }
        assert!(matches!(parse_hits(b"\xff\xfe not json", 5), Err(SearchError::Protocol(_))));
    }

    #[tokio::test]
    async fn statuses_map_and_nothing_is_retried() {
        let cases: Vec<(Vec<u8>, &str)> = vec![
            (json(401, r#"{"error":{"code":"SUBSCRIPTION_TOKEN_INVALID","detail":"bad token"}}"#), "unauthorized"),
            (json(403, "{}"), "unauthorized"),
            (json(402, "{}"), "quota"),
            (json(429, r#"{"error":{"code":"QUOTA_LIMITED","detail":"Monthly quota reached"}}"#), "quota"),
            (reply(429, &[("Retry-After", "7")], br#"{"error":{"code":"RATE_LIMITED","detail":"Request rate limit exceeded for plan."}}"#), "rate"),
            (json(500, "oops"), "http"),
            (json(422, r#"{"error":{"detail":"bad freshness"}}"#), "http"),
        ];
        for (answer, kind) in cases {
            let s = serve(vec![answer]).await;
            let err = brave(&s).search(&query("x")).await.unwrap_err();
            match (kind, &err) {
                ("unauthorized", SearchError::Unauthorized(_)) | ("quota", SearchError::Quota(_)) | ("http", SearchError::Http { .. }) => {}
                ("rate", SearchError::RateLimited { retry_after: Some(7) }) => {}
                _ => panic!("{kind}: got {err:?}"),
            }
            assert_eq!(s.requests().len(), 1, "{kind}: calls spend quota, so no retry");
            assert!(!err.to_string().contains(KEY));
        }
    }

    #[tokio::test]
    async fn rate_limit_without_header_has_no_wait() {
        let s = serve(vec![json(429, "{}")]).await;
        assert!(matches!(brave(&s).search(&query("x")).await, Err(SearchError::RateLimited { retry_after: None })));
    }

    #[tokio::test]
    async fn a_body_over_4_mib_is_refused() {
        let big = vec![b' '; 5 * 1024 * 1024];
        for answer in [json(200, std::str::from_utf8(&big).unwrap()), reply_unsized(&big)] {
            let s = serve(vec![answer]).await;
            let err = brave(&s).search(&query("x")).await.unwrap_err();
            assert!(matches!(err, SearchError::Protocol(ref m) if m.contains("4 MiB")), "{err:?}");
        }
    }

    #[tokio::test]
    async fn missing_key_makes_no_request() {
        let s = serve(vec![json(200, "{}")]).await;
        let err = Brave::new("  ", Some(s.base())).search(&query("x")).await.unwrap_err();
        assert!(matches!(err, SearchError::Unauthorized(_)));
        assert!(s.requests().is_empty());
    }

    #[tokio::test]
    async fn a_key_that_is_not_a_valid_header_is_refused_unsent() {
        let s = serve(vec![json(200, "{}")]).await;
        let err = Brave::new("abc\r\nX-Evil: 1", Some(s.base())).search(&query("x")).await.unwrap_err();
        assert!(matches!(err, SearchError::Unauthorized(_)));
        assert!(s.requests().is_empty());
    }

    #[tokio::test]
    async fn redirects_are_not_followed() {
        let target = serve(vec![json(200, "{}")]).await;
        let loc = format!("{}/steal", target.base());
        let s = serve(vec![reply(302, &[("Location", loc.as_str())], b"")]).await;
        let err = brave(&s).search(&query("x")).await.unwrap_err();
        assert!(matches!(err, SearchError::Http { status: 302, .. }), "{err:?}");
        assert!(target.requests().is_empty(), "the key header must not follow a redirect");
    }

    #[tokio::test]
    async fn check_is_a_one_result_test_search() {
        let s = serve(vec![json(200, r#"{"type":"search"}"#)]).await;
        assert_eq!(brave(&s).check().await.unwrap(), "Brave key accepted");
        let line = s.requests()[0].request_line.clone();
        assert!(line.contains("q=test") && line.contains("count=1"), "{line}");

        let s = serve(vec![json(401, "{}")]).await;
        assert!(matches!(brave(&s).check().await, Err(SearchError::Unauthorized(_))));
        let s = serve(vec![json(200, "[]")]).await;
        assert!(matches!(brave(&s).check().await, Err(SearchError::Protocol(_))));
    }

    #[tokio::test]
    async fn a_dead_server_is_a_transport_error() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead = format!("http://{}", l.local_addr().unwrap());
        drop(l);
        let err = Brave::new(KEY, Some(dead)).search(&query("x")).await.unwrap_err();
        assert!(matches!(err, SearchError::Transport(_)), "{err:?}");
    }

    #[test]
    fn truncation_counts_characters_not_bytes() {
        assert_eq!(truncate_chars("héllo wörld", 5), "héll…");
        assert_eq!(truncate_chars("héllo", 5), "héllo");
        assert_eq!(truncate_chars("日本語日本語", 3), "日本…");
        assert_eq!(truncate_chars("abc", 0), "");
        assert_eq!(clean_text("a < b and c > d <b>x</b>", 100), "a < b and c > d x");
        assert_eq!(clean_text("&amp;lt;", 100), "&lt;");
    }

    #[test]
    fn thousands_separators() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1482), "1,482");
        assert_eq!(thousands(1_234_567), "1,234,567");
    }
}
