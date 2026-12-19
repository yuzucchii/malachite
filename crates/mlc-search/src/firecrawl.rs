//! Firecrawl API client (docs/specs/providers.md §10).
//!
//! `POST {base}/search` (`query`, `limit`, `sources`, `tbs` for freshness, `country`) and `POST {base}/scrape`
//! (`url`, `formats: ["markdown"]`, `onlyMainContent: true`) with `Authorization: Bearer <key>`; `GET
//! {base}/team/credit-usage` proves the key. Answers carry `success` and `data`. Credits are spent per call: never
//! retry a 402, never loop. A self-hosted Firecrawl is reached with a base URL override (no key needed there).

use crate::brave::util;
use crate::{Result, SearchError};
use mlc_protocol::{FetchRequest, FetchedPage, SearchHit, SearchQuery, SearchResults, WebSource};
use serde_json::{json, Value};

pub struct Firecrawl {
    key: String,
    base: String,
    client: reqwest::Client,
}

const CLOUD_HOST: &str = "api.firecrawl.dev";
/// Firecrawl's documented limit on `query`.
const MAX_QUERY_CHARS: usize = 500;
const DEFAULT_MAX_CHARS: u32 = 20_000;
const HARD_MAX_CHARS: u32 = 100_000;
const WHO: &str = "Firecrawl";

impl Firecrawl {
    pub fn new(key: impl Into<String>, base_url: Option<String>) -> Self {
        Self { key: key.into(), base: base_url.unwrap_or_else(|| format!("https://{CLOUD_HOST}/v2")), client: util::client() }
    }

    pub async fn search(&self, q: &SearchQuery) -> Result<SearchResults> {
        let query = util::clean_query(&q.query, MAX_QUERY_CHARS)?;
        let count = util::clamp_count(q.count);
        let mut body = json!({ "query": query, "limit": count, "sources": [{"type": "web"}] });
        if let Some(tbs) = q.freshness.as_deref().and_then(tbs_code) {
            body["tbs"] = tbs.into();
        }
        if let Some(c) = util::country(q.country.as_deref()) {
            body["country"] = c.into();
        }
        let answer = self.send(self.post("search", &body)?).await?;
        let v = parse_object(&answer)?;
        Ok(SearchResults { source: WebSource::Firecrawl, query, hits: parse_hits(&v, count) })
    }

    pub async fn scrape(&self, req: &FetchRequest) -> Result<FetchedPage> {
        let url = scrape_target(&req.url)?;
        let max_chars = req.max_chars.unwrap_or(DEFAULT_MAX_CHARS).clamp(1, HARD_MAX_CHARS) as usize;
        let body = json!({ "url": url, "formats": ["markdown"], "onlyMainContent": true });
        let answer = self.send(self.post("scrape", &body)?).await?;
        let bytes = answer.len() as u64;
        let v = parse_object(&answer)?;
        let data = v.get("data").filter(|d| d.is_object()).ok_or_else(|| SearchError::Protocol("Firecrawl answered without page data".into()))?;
        let markdown = data
            .get("markdown")
            .and_then(Value::as_str)
            .ok_or_else(|| SearchError::Protocol("Firecrawl answered without markdown for the page".into()))?;
        let (content, truncated) = match markdown.char_indices().nth(max_chars) {
            Some((i, _)) => (markdown[..i].to_string(), true),
            None => (markdown.to_string(), false),
        };
        let meta = data.get("metadata");
        // `title` is a string, or a list of strings when the page has several `<title>` elements.
        let title = meta
            .and_then(|m| m.get("title"))
            .and_then(|t| t.as_str().or_else(|| t.as_array().and_then(|a| a.iter().find_map(Value::as_str))))
            .map(|t| util::clean_text(t, util::MAX_TITLE_CHARS))
            .filter(|t| !t.is_empty());
        let final_url = meta.and_then(|m| m.get("url")).and_then(Value::as_str).and_then(util::http_url).unwrap_or_else(|| url.clone());
        Ok(FetchedPage { source: WebSource::Firecrawl, url, final_url, title, content, truncated, bytes })
    }

    /// Cheap authenticated call for `Request::TestKey` (the credit-usage endpoint): a line for the user, e.g.
    /// "Firecrawl key accepted: 1,482 credits left".
    pub async fn check(&self) -> Result<String> {
        let req = self.authorized(self.client.get(util::endpoint(&self.base, "team/credit-usage")?))?;
        let answer = match self.send(req).await {
            Ok(a) => a,
            // Self-hosted servers may not have the billing endpoint; they answered, which is all there is to check.
            Err(SearchError::Http { status: 404, .. }) if !self.is_cloud() => return Ok("Firecrawl server reachable (it reports no credits)".into()),
            Err(e) => return Err(e),
        };
        let v = parse_object(&answer)?;
        let left = v.get("data").and_then(|d| d.get("remainingCredits")).and_then(|n| n.as_u64().or_else(|| n.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64)));
        Ok(match left {
            Some(n) => format!("Firecrawl key accepted: {} credits left", util::thousands(n)),
            None => "Firecrawl key accepted".into(),
        })
    }

    fn post(&self, path: &str, body: &Value) -> Result<reqwest::RequestBuilder> {
        let req = self.client.post(util::endpoint(&self.base, path)?).json(body);
        self.authorized(req)
    }

    /// Adds the bearer key. Without one: refused for the cloud service, no header for a self-hosted server.
    fn authorized(&self, req: reqwest::RequestBuilder) -> Result<reqwest::RequestBuilder> {
        let key = self.key.trim();
        if key.is_empty() {
            return if self.is_cloud() { Err(SearchError::Unauthorized("no Firecrawl key is set".into())) } else { Ok(req) };
        }
        let value = util::secret_header(&format!("Bearer {key}"), WHO)?;
        Ok(req.header(reqwest::header::AUTHORIZATION, value))
    }

    fn is_cloud(&self) -> bool {
        url::Url::parse(self.base.trim()).ok().and_then(|u| u.host_str().map(|h| h.eq_ignore_ascii_case(CLOUD_HOST))).unwrap_or(false)
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<Vec<u8>> { util::send(req, WHO).await }
}

fn tbs_code(f: &str) -> Option<&'static str> {
    match f.trim().to_ascii_lowercase().as_str() {
        "day" => Some("qdr:d"),
        "week" => Some("qdr:w"),
        "month" => Some("qdr:m"),
        "year" => Some("qdr:y"),
        _ => None,
    }
}

/// The page address as sent to Firecrawl: http(s) only, no credentials in it.
fn scrape_target(raw: &str) -> Result<String> {
    let u = url::Url::parse(raw.trim()).map_err(|_| SearchError::Refused("not a valid URL".into()))?;
    if !matches!(u.scheme(), "http" | "https") || u.host_str().is_none() {
        return Err(SearchError::Refused("only http and https addresses can be read".into()));
    }
    if !u.username().is_empty() || u.password().is_some() {
        return Err(SearchError::Refused("addresses with credentials in them are not read".into()));
    }
    util::http_url(u.as_str()).ok_or_else(|| SearchError::Refused("the address is too long".into()))
}

/// A 2xx body as a JSON object whose `success` is not false.
fn parse_object(body: &[u8]) -> Result<Value> {
    let v: Value = serde_json::from_slice(body).map_err(|_| SearchError::Protocol("Firecrawl answered with invalid JSON".into()))?;
    if !v.is_object() {
        return Err(SearchError::Protocol("Firecrawl answered with something that is not a JSON object".into()));
    }
    if v.get("success").and_then(Value::as_bool) == Some(false) {
        return Err(util::map_failure_message(&util::error_message(body), WHO));
    }
    Ok(v)
}

/// `data.web[]` (v2), or `data[]` (the older shape); items without an http(s) URL are dropped.
fn parse_hits(v: &Value, count: usize) -> Vec<SearchHit> {
    let data = v.get("data");
    let items = data.and_then(|d| d.get("web")).or(data).and_then(Value::as_array);
    let mut hits = Vec::new();
    for r in items.map(|a| a.as_slice()).unwrap_or_default() {
        if hits.len() >= count {
            break;
        }
        let Some(url) = r.get("url").and_then(Value::as_str).and_then(util::http_url) else { continue };
        let text = |k: &str, max: usize| r.get(k).and_then(Value::as_str).map(|s| util::clean_text(s, max)).unwrap_or_default();
        let mut title = text("title", util::MAX_TITLE_CHARS);
        if title.is_empty() {
            title = r.get("metadata").and_then(|m| m.get("title")).and_then(Value::as_str).map(|s| util::clean_text(s, util::MAX_TITLE_CHARS)).unwrap_or_default();
        }
        hits.push(SearchHit { title, url, snippet: text("description", util::MAX_SNIPPET_CHARS), age: None });
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brave::fake::*;

    const KEY: &str = "fc-test-key-456";

    fn fc(server: &Server) -> Firecrawl { Firecrawl::new(KEY, Some(format!("{}/v2", server.base()))) }

    fn query(q: &str) -> SearchQuery { SearchQuery { query: q.into(), ..Default::default() } }

    fn page(url: &str, max: Option<u32>) -> FetchRequest { FetchRequest { url: url.into(), max_chars: max, source: None } }

    #[tokio::test]
    async fn search_request_shape_and_mapping() {
        let long = "d".repeat(2000);
        let answer = json!({"success": true, "data": {"web": [
            {"title": "One", "url": "https://one.example/", "description": "first"},
            {"title": "t".repeat(500), "url": "http://two.example/", "description": long},
            {"title": "bad", "url": "file:///etc/passwd", "description": "no"},
            {"title": "none", "description": "no"},
            {"title": "Three", "url": "https://three.example/", "description": "third"},
        ]}, "creditsUsed": 2})
        .to_string();
        let s = serve(vec![json(200, &answer)]).await;
        let q = SearchQuery { query: "rust".into(), count: Some(3), freshness: Some("month".into()), country: Some("fr".into()), source: None };
        let out = fc(&s).search(&q).await.unwrap();
        assert_eq!(out.source, WebSource::Firecrawl);
        assert_eq!(out.hits.len(), 3);
        assert_eq!(out.hits[0].snippet, "first");
        assert_eq!(out.hits[1].title.chars().count(), 200);
        assert_eq!(out.hits[1].snippet.chars().count(), 600);
        assert_eq!(out.hits[2].url, "https://three.example/");

        let r = &s.requests()[0];
        assert_eq!(r.request_line, "POST /v2/search HTTP/1.1");
        assert_eq!(r.headers["authorization"], format!("Bearer {KEY}"));
        assert_eq!(r.headers["content-type"], "application/json");
        assert_only_expected_headers(r, Some("authorization"));
        let b = s.json_body();
        assert_eq!(b["query"], "rust");
        assert_eq!(b["limit"], 3);
        assert_eq!(b["tbs"], "qdr:m");
        assert_eq!(b["country"], "FR");
        assert_eq!(b["sources"], json!([{"type": "web"}]));
        assert!(!String::from_utf8_lossy(&r.body).contains(KEY));
    }

    #[tokio::test]
    async fn search_accepts_the_older_array_shape_and_odd_data() {
        let s = serve(vec![json(200, r#"{"success":true,"data":[{"title":"A","url":"https://a.example/","description":"x"}]}"#)]).await;
        assert_eq!(fc(&s).search(&query("x")).await.unwrap().hits.len(), 1);
        for odd in [r#"{"success":true}"#, r#"{"data":null}"#, r#"{"data":{"web":"x"}}"#, r#"{"data":{"web":[1,null,{"url":3}]}}"#] {
            let s = serve(vec![json(200, odd)]).await;
            assert!(fc(&s).search(&query("x")).await.unwrap().hits.is_empty(), "{odd}");
        }
        for bad in ["null", "[]", "nope"] {
            let s = serve(vec![json(200, bad)]).await;
            assert!(matches!(fc(&s).search(&query("x")).await, Err(SearchError::Protocol(_))), "{bad}");
        }
    }

    #[tokio::test]
    async fn scrape_request_shape_and_mapping() {
        let answer = json!({"success": true, "data": {"markdown": "# Hello\n\nworld", "metadata": {
            "title": ["Hello page", "second"], "sourceURL": "https://x.example/a", "url": "https://x.example/b", "statusCode": 200}}})
        .to_string();
        let s = serve(vec![json(200, &answer)]).await;
        let p = fc(&s).scrape(&page("https://x.example/a", None)).await.unwrap();
        assert_eq!(p.source, WebSource::Firecrawl);
        assert_eq!(p.url, "https://x.example/a");
        assert_eq!(p.final_url, "https://x.example/b");
        assert_eq!(p.title.as_deref(), Some("Hello page"));
        assert_eq!(p.content, "# Hello\n\nworld");
        assert!(!p.truncated);
        assert_eq!(p.bytes, answer.len() as u64);

        let r = &s.requests()[0];
        assert_eq!(r.request_line, "POST /v2/scrape HTTP/1.1");
        assert_eq!(r.headers["authorization"], format!("Bearer {KEY}"));
        assert_eq!(s.json_body(), json!({"url": "https://x.example/a", "formats": ["markdown"], "onlyMainContent": true}));
    }

    #[tokio::test]
    async fn scrape_content_is_capped_by_characters() {
        let md = "é".repeat(150_000);
        let answer = json!({"success": true, "data": {"markdown": md}}).to_string();
        let s = serve(vec![json(200, &answer)]).await;
        let p = fc(&s).scrape(&page("https://x.example/", Some(10))).await.unwrap();
        assert_eq!(p.content.chars().count(), 10);
        assert!(p.truncated);
        assert_eq!(p.final_url, "https://x.example/", "no metadata: the requested address");
        assert_eq!(p.title, None);

        let p = fc(&s).scrape(&page("https://x.example/", None)).await.unwrap();
        assert_eq!(p.content.chars().count(), 20_000, "the default");
        let p = fc(&s).scrape(&page("https://x.example/", Some(u32::MAX))).await.unwrap();
        assert_eq!(p.content.chars().count(), 100_000, "the hard cap");
        assert!(p.truncated);
        let p = fc(&s).scrape(&page("https://x.example/", Some(0))).await.unwrap();
        assert_eq!(p.content.chars().count(), 1, "zero is read as the minimum");
    }

    #[tokio::test]
    async fn scrape_refuses_bad_addresses_without_a_request() {
        let s = serve(vec![json(200, r#"{"success":true,"data":{"markdown":"x"}}"#)]).await;
        for u in ["file:///etc/passwd", "ftp://x.example/", "javascript:alert(1)", "not a url", "https://user:pw@x.example/", ""] {
            assert!(matches!(fc(&s).scrape(&page(u, None)).await, Err(SearchError::Refused(_))), "{u}");
        }
        assert!(s.requests().is_empty());
    }

    #[tokio::test]
    async fn scrape_without_markdown_is_a_protocol_error() {
        for body in [r#"{"success":true}"#, r#"{"success":true,"data":{}}"#, r#"{"success":true,"data":{"markdown":5}}"#, r#"{"success":true,"data":"x"}"#] {
            let s = serve(vec![json(200, body)]).await;
            assert!(matches!(fc(&s).scrape(&page("https://x.example/", None)).await, Err(SearchError::Protocol(_))), "{body}");
        }
    }

    #[tokio::test]
    async fn statuses_map_and_nothing_is_retried() {
        let cases: Vec<(Vec<u8>, &str)> = vec![
            (json(401, r#"{"success":false,"error":"Unauthorized: Invalid token"}"#), "unauthorized"),
            (json(403, "{}"), "unauthorized"),
            (json(402, r#"{"success":false,"error":"Insufficient credits to perform this request."}"#), "quota"),
            (json(429, r#"{"error":"You have run out of credits"}"#), "quota"),
            (reply(429, &[("Retry-After", "30")], br#"{"success":false,"error":"Rate limit exceeded. Consumed (req/min): 5"}"#), "rate"),
            (json(500, r#"{"success":false,"code":"UNKNOWN_ERROR","error":"boom"}"#), "http"),
            (json(408, r#"{"success":false,"error":"timeout"}"#), "http"),
            (json(200, r#"{"success":false,"error":"Insufficient credits"}"#), "quota"),
            (json(200, r#"{"success":false,"error":"something else"}"#), "protocol"),
        ];
        for (answer, kind) in cases {
            for call in 0..2 {
                let s = serve(vec![answer.clone()]).await;
                let err = if call == 0 {
                    fc(&s).search(&query("x")).await.unwrap_err()
                } else {
                    fc(&s).scrape(&page("https://x.example/", None)).await.unwrap_err()
                };
                match (kind, &err) {
                    ("unauthorized", SearchError::Unauthorized(_)) | ("quota", SearchError::Quota(_)) | ("http", SearchError::Http { .. }) | ("protocol", SearchError::Protocol(_)) => {}
                    ("rate", SearchError::RateLimited { retry_after: Some(30) }) => {}
                    _ => panic!("{kind}: got {err:?}"),
                }
                assert_eq!(s.requests().len(), 1, "{kind}: calls spend credits, so no retry");
                assert!(!err.to_string().contains(KEY));
            }
        }
    }

    #[tokio::test]
    async fn a_body_over_4_mib_is_refused() {
        let md = "x".repeat(5 * 1024 * 1024);
        let answer = json!({"success": true, "data": {"markdown": md}}).to_string();
        for reply_bytes in [json(200, &answer), reply_unsized(answer.as_bytes())] {
            let s = serve(vec![reply_bytes]).await;
            let err = fc(&s).scrape(&page("https://x.example/", None)).await.unwrap_err();
            assert!(matches!(err, SearchError::Protocol(ref m) if m.contains("4 MiB")), "{err:?}");
        }
    }

    #[tokio::test]
    async fn self_hosted_without_a_key_sends_no_authorization() {
        let s = serve(vec![json(200, r#"{"success":true,"data":{"web":[]}}"#)]).await;
        Firecrawl::new("", Some(format!("{}/v2", s.base()))).search(&query("x")).await.unwrap();
        let r = &s.requests()[0];
        assert!(!r.headers.contains_key("authorization"));
        assert_only_expected_headers(r, None);
    }

    #[tokio::test]
    async fn the_cloud_service_without_a_key_makes_no_request() {
        // No server is involved: the default base is the real service, and nothing may leave the machine.
        let err = Firecrawl::new("   ", None).search(&query("x")).await.unwrap_err();
        assert!(matches!(err, SearchError::Unauthorized(_)));
        let err = Firecrawl::new("", None).check().await.unwrap_err();
        assert!(matches!(err, SearchError::Unauthorized(_)));
    }

    #[tokio::test]
    async fn a_key_that_is_not_a_valid_header_is_refused_unsent() {
        let s = serve(vec![json(200, "{}")]).await;
        let err = Firecrawl::new("abc\r\nX-Evil: 1", Some(s.base())).search(&query("x")).await.unwrap_err();
        assert!(matches!(err, SearchError::Unauthorized(_)));
        assert!(s.requests().is_empty());
    }

    #[tokio::test]
    async fn redirects_are_not_followed() {
        let target = serve(vec![json(200, "{}")]).await;
        let loc = format!("{}/steal", target.base());
        let s = serve(vec![reply(307, &[("Location", loc.as_str())], b"")]).await;
        let err = fc(&s).search(&query("x")).await.unwrap_err();
        assert!(matches!(err, SearchError::Http { status: 307, .. }), "{err:?}");
        assert!(target.requests().is_empty());
    }

    #[tokio::test]
    async fn check_reads_the_credit_usage() {
        let s = serve(vec![json(200, r#"{"success":true,"data":{"remainingCredits":1482,"planCredits":500000}}"#)]).await;
        assert_eq!(fc(&s).check().await.unwrap(), "Firecrawl key accepted: 1,482 credits left");
        let r = &s.requests()[0];
        assert_eq!(r.request_line, "GET /v2/team/credit-usage HTTP/1.1");
        assert_eq!(r.headers["authorization"], format!("Bearer {KEY}"));

        let s = serve(vec![json(200, r#"{"success":true,"data":{}}"#)]).await;
        assert_eq!(fc(&s).check().await.unwrap(), "Firecrawl key accepted");
        let s = serve(vec![json(401, r#"{"error":"Unauthorized"}"#)]).await;
        assert!(matches!(fc(&s).check().await, Err(SearchError::Unauthorized(_))));
    }

    #[tokio::test]
    async fn check_on_a_self_hosted_server_without_billing() {
        let s = serve(vec![json(404, "{}")]).await;
        assert!(Firecrawl::new("", Some(format!("{}/v2", s.base()))).check().await.unwrap().contains("reachable"));
    }
}
