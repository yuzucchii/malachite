//! Plain page fetch behind an address guard. **Owner: package S2 (`safe-fetch`).**
//!
//! Rules (docs/specs/providers.md §10.3): https only (http is refused), no credentials in the URL, port 443 or
//! 8443 unless the caller allows others; the host is resolved here and every address must be public (not loopback,
//! private, link-local, unique-local, multicast, unspecified, CGNAT, or a cloud metadata address such as
//! 169.254.169.254); the connection goes to the checked address; redirects are followed by hand (at most 4) and
//! each hop is checked again; at most 2 MiB are read and 20 s spent; only text-like content types are converted.
//!
//! This is the boundary between a model (or a page that talks to it) and the user's own machine and network, so
//! the order matters: the URL is checked, then the name is resolved by us, then every resolved address is checked,
//! and only then does a client connect, pinned to exactly the addresses that were checked (the client never
//! resolves the name again, so DNS cannot answer differently between the check and the connection). The client has
//! no proxy (an environment proxy would connect somewhere else), follows no redirects by itself and keeps no
//! cookies.

use crate::{html, Result, SearchError};
use mlc_protocol::{FetchRequest, FetchedPage, WebSource};
use reqwest::header::{ACCEPT, CONTENT_ENCODING, CONTENT_TYPE, LOCATION, RETRY_AFTER};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;
use url::{Host, Url};

/// Ports a page may be fetched from unless the caller is a test.
const ALLOWED_PORTS: [u16; 2] = [443, 8443];
const DEFAULT_CHARS: usize = 20_000;
const MAX_CHARS: usize = 100_000;
const MAX_URL_LEN: usize = 8192;
/// Content types that are converted; everything else is refused before the body is read.
const TEXT_TYPES: [&str; 7] =
    ["text/html", "text/plain", "application/xhtml+xml", "application/json", "text/markdown", "application/xml", "text/xml"];

/// Limits of one fetch.
#[derive(Clone, Debug)]
pub struct FetchOptions {
    pub max_bytes: usize,
    pub max_redirects: u8,
    pub timeout_secs: u64,
    /// Tests only: allow loopback addresses and plain http (never set in the daemon).
    pub allow_loopback_for_tests: bool,
}

impl Default for FetchOptions {
    fn default() -> Self { Self { max_bytes: 2 * 1024 * 1024, max_redirects: 4, timeout_secs: 20, allow_loopback_for_tests: false } }
}

/// May a connection be made to this address?
pub fn address_allowed(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v4_allowed(v),
        IpAddr::V6(v) => v6_allowed(v),
    }
}

fn v4_allowed(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    let blocked = a == 0 // "this network"
        || a == 10
        || a == 127
        || (a == 100 && (b & 0xc0) == 64) // CGNAT 100.64/10
        || (a == 169 && b == 254) // link-local, cloud metadata
        || (a == 172 && (b & 0xf0) == 16)
        || (a == 192 && b == 0 && c == 0) // IETF protocol assignments
        || (a == 192 && b == 0 && c == 2) // documentation
        || (a == 192 && b == 88 && c == 99) // 6to4 relay anycast
        || (a == 192 && b == 168)
        || (a == 198 && (b & 0xfe) == 18) // benchmarking
        || (a == 198 && b == 51 && c == 100) // documentation
        || (a == 203 && b == 0 && c == 113) // documentation
        || a >= 224; // multicast, reserved 240/4, broadcast
    !blocked
}

fn embedded_v4(hi: u16, lo: u16) -> Ipv4Addr {
    let [a, b] = hi.to_be_bytes();
    let [c, d] = lo.to_be_bytes();
    Ipv4Addr::new(a, b, c, d)
}

fn v6_allowed(ip: Ipv6Addr) -> bool {
    if ip.is_unspecified() || ip.is_loopback() {
        return false;
    }
    let s = ip.segments();
    let zero_prefix = |n: usize| s.iter().take(n).all(|x| *x == 0);
    // IPv4-mapped (::ffff:a.b.c.d) and IPv4-compatible (::a.b.c.d): the IPv4 address decides.
    if (zero_prefix(5) && s[5] == 0xffff) || zero_prefix(6) {
        return v4_allowed(embedded_v4(s[6], s[7]));
    }
    // NAT64 64:ff9b::/96 translates to the embedded IPv4 address; the local-use block 64:ff9b:1::/48 is not public.
    if s[0] == 0x64 && s[1] == 0xff9b {
        return s[2..6].iter().all(|x| *x == 0) && v4_allowed(embedded_v4(s[6], s[7]));
    }
    // 6to4 2002::/16 embeds the IPv4 address in the next 32 bits.
    if s[0] == 0x2002 {
        return v4_allowed(embedded_v4(s[1], s[2]));
    }
    // Only global unicast 2000::/3 is public; that drops unique-local, link-local, site-local, multicast, discard.
    if (s[0] & 0xe000) != 0x2000 {
        return false;
    }
    let blocked = (s[0] == 0x2001 && s[1] < 0x200) // 2001::/23: protocol assignments, Teredo, benchmarking, ORCHID
        || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation
        || (s[0] == 0x3fff && s[1] < 0x1000); // documentation (RFC 9637)
    !blocked
}

fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_loopback(),
        IpAddr::V6(v) => v.is_loopback(),
    }
}

fn permitted(ip: IpAddr, opts: &FetchOptions) -> bool { address_allowed(ip) || (opts.allow_loopback_for_tests && is_loopback(ip)) }

/// The part of the URL rules that needs no network.
fn check_url(url: &Url, opts: &FetchOptions) -> Result<()> {
    match url.scheme() {
        "https" => {}
        // Plain http exists for the tests' local server only (and `connect` then insists on loopback).
        "http" if opts.allow_loopback_for_tests => {}
        "http" => return Err(SearchError::Refused("only https addresses are fetched".into())),
        other => return Err(SearchError::Refused(format!("the scheme {other} is not allowed; only https is fetched"))),
    }
    match url.host() {
        None => return Err(SearchError::Refused("the address has no host".into())),
        // Test-only http goes to the local server; refusing other names here keeps the tests off the network.
        Some(Host::Domain(d)) if url.scheme() == "http" && d != "localhost" => return Err(SearchError::Refused("only https addresses are fetched".into())),
        Some(_) => {}
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(SearchError::Refused("addresses with a user name or password are not fetched".into()));
    }
    if !opts.allow_loopback_for_tests {
        let port = url.port_or_known_default().unwrap_or(0);
        if !ALLOWED_PORTS.contains(&port) {
            return Err(SearchError::Refused(format!("port {port} is not allowed; only 443 and 8443 are fetched")));
        }
    }
    Ok(())
}

/// Resolve and check the host. For a name, returns what the client must be pinned to.
async fn resolve_checked(url: &Url, opts: &FetchOptions) -> Result<Option<(String, Vec<SocketAddr>)>> {
    let refuse_addr = || SearchError::Refused("the address points at a private or local network".into());
    let host = url.host().ok_or_else(|| SearchError::Refused("the address has no host".into()))?;
    let port = url.port_or_known_default().ok_or_else(|| SearchError::Refused("the address has no port".into()))?;
    let (ips, pin): (Vec<IpAddr>, Option<(String, Vec<SocketAddr>)>) = match host {
        Host::Ipv4(ip) => (vec![IpAddr::V4(ip)], None),
        Host::Ipv6(ip) => (vec![IpAddr::V6(ip)], None),
        Host::Domain(name) => {
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((name, port)).await.map_err(|_| SearchError::Transport(format!("could not resolve {name}")))?.collect();
            if addrs.is_empty() {
                return Err(SearchError::Transport(format!("could not resolve {name}")));
            }
            (addrs.iter().map(SocketAddr::ip).collect(), Some((name.to_string(), addrs)))
        }
    };
    // Every address, not just the first: a name that also resolves to a private address is refused.
    if !ips.iter().all(|ip| permitted(*ip, opts)) {
        return Err(refuse_addr());
    }
    if url.scheme() == "http" && !ips.iter().all(|ip| is_loopback(*ip)) {
        return Err(SearchError::Refused("only https addresses are fetched".into()));
    }
    Ok(pin)
}

fn build_client(pin: Option<&(String, Vec<SocketAddr>)>) -> Result<reqwest::Client> {
    let mut b = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(Duration::from_secs(15))
        .user_agent(concat!("malachite/", env!("CARGO_PKG_VERSION")))
        .pool_max_idle_per_host(0);
    if let Some((name, addrs)) = pin {
        b = b.resolve_to_addrs(name, addrs);
    }
    b.build().map_err(|e| SearchError::Other(format!("could not build the HTTP client: {e}")))
}

fn transport(e: reqwest::Error) -> SearchError { SearchError::Transport(e.without_url().to_string()) }

/// `type/subtype` of a Content-Type header, lowercased, and its charset.
fn parse_content_type(v: &str) -> (String, Option<String>) {
    let mut parts = v.split(';');
    let ty = parts.next().unwrap_or("").trim().to_ascii_lowercase();
    let charset = parts.find_map(|p| {
        let (k, val) = p.split_once('=')?;
        k.trim().eq_ignore_ascii_case("charset").then(|| val.trim().trim_matches('"').to_ascii_lowercase())
    });
    (ty, charset)
}

fn decode_body(bytes: &[u8], charset: Option<&str>) -> String {
    match charset {
        Some("iso-8859-1" | "latin1" | "windows-1252" | "us-ascii" | "ascii") => bytes.iter().map(|b| char::from(*b)).collect(),
        _ => String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)).into_owned(),
    }
}

/// Fetch `req.url` and return its text.
pub async fn fetch(req: &FetchRequest, opts: &FetchOptions) -> Result<FetchedPage> {
    let max_chars = req.max_chars.map_or(DEFAULT_CHARS, |n| usize::try_from(n).unwrap_or(MAX_CHARS).clamp(1, MAX_CHARS));
    let raw = req.url.trim();
    if raw.len() > MAX_URL_LEN {
        return Err(SearchError::Refused("the address is too long".into()));
    }
    let url = Url::parse(raw).map_err(|e| SearchError::Refused(format!("not a valid address: {e}")))?;
    let secs = opts.timeout_secs.max(1);
    match tokio::time::timeout(Duration::from_secs(secs), fetch_inner(url, &req.url, max_chars, opts)).await {
        Ok(r) => r,
        Err(_) => Err(SearchError::Transport(format!("timed out after {secs}s"))),
    }
}

/// The address rules of [`fetch`] without fetching, for a fetcher that runs on the user's own machine or network (a
/// self-hosted Firecrawl) and must not be pointed at what the plain fetch refuses. The name is resolved and every
/// address checked. The other fetcher resolves again and follows its own redirects; this cannot pin it.
pub async fn check_target(raw: &str, opts: &FetchOptions) -> Result<()> {
    let raw = raw.trim();
    if raw.len() > MAX_URL_LEN {
        return Err(SearchError::Refused("the address is too long".into()));
    }
    let url = Url::parse(raw).map_err(|e| SearchError::Refused(format!("not a valid address: {e}")))?;
    check_url(&url, opts)?;
    let secs = opts.timeout_secs.max(1);
    match tokio::time::timeout(Duration::from_secs(secs), resolve_checked(&url, opts)).await {
        Ok(r) => r.map(|_| ()),
        Err(_) => Err(SearchError::Transport(format!("timed out after {secs}s"))),
    }
}

async fn fetch_inner(mut url: Url, asked: &str, max_chars: usize, opts: &FetchOptions) -> Result<FetchedPage> {
    let mut hops: u8 = 0;
    let resp = loop {
        // The whole check runs again for every hop: a redirect is a new request to a new, untrusted address.
        check_url(&url, opts)?;
        let pin = resolve_checked(&url, opts).await?;
        let client = build_client(pin.as_ref())?;
        let resp = client
            .get(url.clone())
            .header(ACCEPT, "text/html,application/xhtml+xml,text/plain,text/markdown,application/json;q=0.9")
            .header("accept-encoding", "identity")
            .send()
            .await
            .map_err(transport)?;
        let status = resp.status();
        if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
            if hops >= opts.max_redirects {
                return Err(SearchError::Refused(format!("more than {} redirects", opts.max_redirects)));
            }
            hops += 1;
            let location = resp
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| SearchError::Protocol("a redirect without a location".into()))?;
            if location.len() > MAX_URL_LEN {
                return Err(SearchError::Refused("the redirect address is too long".into()));
            }
            url = url.join(location).map_err(|e| SearchError::Refused(format!("the redirect address is not valid: {e}")))?;
            continue;
        }
        if status.as_u16() == 429 {
            let retry_after = resp.headers().get(RETRY_AFTER).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse().ok());
            return Err(SearchError::RateLimited { retry_after });
        }
        if !status.is_success() {
            return Err(SearchError::Http { status: status.as_u16(), body: status.canonical_reason().unwrap_or("").to_string() });
        }
        break resp;
    };

    let content_type = resp.headers().get(CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let (ty, charset) = parse_content_type(content_type.as_deref().unwrap_or(""));
    if !TEXT_TYPES.contains(&ty.as_str()) {
        let shown: String = if ty.is_empty() { "none".into() } else { ty.chars().filter(|c| !c.is_control()).take(64).collect() };
        return Err(SearchError::Refused(format!("content type {shown} is not text this tool reads (html, plain text, markdown, json, xml)")));
    }
    if let Some(enc) = resp.headers().get(CONTENT_ENCODING).and_then(|v| v.to_str().ok())
        && !enc.trim().eq_ignore_ascii_case("identity")
    {
        return Err(SearchError::Protocol("the server compressed the page although it was not asked to".into()));
    }
    let final_url = url.to_string();

    // Read at most `max_bytes`; the rest of the body is never downloaded.
    let mut resp = resp;
    let mut buf: Vec<u8> = Vec::with_capacity(opts.max_bytes.min(64 * 1024));
    let mut cut = false;
    while let Some(chunk) = resp.chunk().await.map_err(transport)? {
        let room = opts.max_bytes.saturating_sub(buf.len());
        match chunk.get(..room) {
            Some(head) if room < chunk.len() => {
                buf.extend_from_slice(head);
                cut = true;
                break;
            }
            _ => buf.extend_from_slice(&chunk),
        }
    }
    drop(resp);

    let body = decode_body(&buf, charset.as_deref());
    let (title, text) = if ty == "text/html" || ty == "application/xhtml+xml" {
        let page = html::extract(&body);
        (page.title, page.text)
    } else {
        (None, body)
    };
    let (content, chars_cut) = match text.char_indices().nth(max_chars) {
        Some((at, _)) => (text.get(..at).unwrap_or("").to_string(), true),
        None => (text, false),
    };
    Ok(FetchedPage {
        source: WebSource::Plain,
        url: asked.to_string(),
        final_url,
        title,
        content,
        truncated: cut || chars_cut,
        bytes: u64::try_from(buf.len()).unwrap_or(u64::MAX),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn ip(s: &str) -> IpAddr { s.parse().unwrap() }

    #[test]
    fn address_table() {
        let blocked = [
            // IPv4
            "0.0.0.0", "0.1.2.3", "10.0.0.1", "10.255.255.255", "127.0.0.1", "127.255.255.254", "100.64.0.1", "100.127.255.255", "169.254.169.254", "169.254.0.1",
            "172.16.0.1", "172.31.255.255", "192.0.0.1", "192.0.2.7", "192.168.1.1", "192.88.99.1", "198.18.0.1", "198.19.255.255", "198.51.100.9", "203.0.113.5",
            "224.0.0.1", "239.255.255.250", "240.0.0.1", "255.255.255.254", "255.255.255.255",
            // IPv6
            "::", "::1", "fc00::1", "fd12:3456::1", "fdff::1", "fe80::1", "febf::1", "fec0::1", "ff02::1", "ff00::", "2001:db8::1", "2001:db8:ffff::1", "3fff::1", "2001::1",
            "2001:2::1", "2001:10::1", "100::1", "64:ff9b:1::1",
            // IPv4-mapped, IPv4-compatible, NAT64 and 6to4 judge the IPv4 address inside
            "::ffff:127.0.0.1", "::ffff:10.1.2.3", "::ffff:169.254.169.254", "::ffff:192.168.0.1", "::127.0.0.1", "::10.0.0.1", "64:ff9b::7f00:1", "64:ff9b::a9fe:a9fe", "64:ff9b::c0a8:1",
            "2002:7f00:1::", "2002:a9fe:a9fe::1", "2002:c0a8:101::", "2002:0a00:1::",
        ];
        for s in blocked {
            assert!(!address_allowed(ip(s)), "{s} must be refused");
        }
        let public = [
            "1.1.1.1", "8.8.8.8", "93.184.216.34", "100.63.255.255", "100.128.0.1", "172.15.255.255", "172.32.0.1", "169.253.1.1", "192.0.1.1", "192.169.0.1", "198.17.0.1", "198.20.0.1",
            "223.255.255.254", "2606:4700:4700::1111", "2001:4860:4860::8888", "2a00:1450:4001::200e", "2400:cb00::1", "::ffff:8.8.8.8", "64:ff9b::808:808", "2002:0808:0808::1",
            "2001:200::1",
        ];
        for s in public {
            assert!(address_allowed(ip(s)), "{s} is public and must be allowed");
        }
    }

    fn opts() -> FetchOptions { FetchOptions::default() }
    fn local_opts() -> FetchOptions { FetchOptions { allow_loopback_for_tests: true, ..FetchOptions::default() } }
    fn req(url: &str) -> FetchRequest { FetchRequest { url: url.into(), max_chars: None, source: None } }

    fn refused(r: Result<FetchedPage>) -> String {
        match r {
            Err(SearchError::Refused(m)) => m,
            Err(e) => panic!("expected a refusal, got {e:?}"),
            Ok(p) => panic!("expected a refusal, got a page from {}", p.final_url),
        }
    }

    #[tokio::test]
    async fn url_rules_are_checked_before_any_network_use() {
        for (url, why) in [
            ("http://example.com/", "https"),
            ("ftp://example.com/", "scheme"),
            ("file:///etc/passwd", "scheme"),
            ("javascript:alert(1)", "scheme"),
            ("data:text/html,hi", "scheme"),
            ("https://user@example.com/", "user name"),
            ("https://user:pw@example.com/", "user name"),
            ("https://:pw@example.com/", "user name"),
            ("https://example.com:8080/", "port"),
            ("https://example.com:80/", "port"),
            ("https://example.com:22/", "port"),
            ("not a url", "valid"),
            ("", "valid"),
        ] {
            let m = refused(fetch(&req(url), &opts()).await);
            assert!(m.contains(why), "{url}: {m}");
        }
        assert!(check_url(&Url::parse("https://example.com/").unwrap(), &opts()).is_ok());
        assert!(check_url(&Url::parse("https://example.com:443/").unwrap(), &opts()).is_ok());
        assert!(check_url(&Url::parse("https://example.com:8443/x").unwrap(), &opts()).is_ok());
        assert!(check_url(&Url::parse("https://example.com:8444/x").unwrap(), &opts()).is_err());
        let long = format!("https://example.com/{}", "a".repeat(MAX_URL_LEN));
        refused(fetch(&req(&long), &opts()).await);
    }

    #[tokio::test]
    async fn private_hosts_are_refused_however_they_are_written() {
        for url in [
            "https://127.0.0.1/",
            "https://127.1/",
            "https://0x7f.0.0.1/",
            "https://2130706433/",
            "https://017700000001/",
            "https://[::1]/",
            "https://[::ffff:127.0.0.1]/",
            "https://[::ffff:7f00:1]/",
            "https://169.254.169.254/latest/meta-data/",
            "https://10.0.0.1:8443/",
            "https://192.168.1.1/",
            "https://[fd00::1]/",
            "https://[fe80::1]/",
            "https://0.0.0.0/",
            "https://100.64.0.1/",
            "https://[64:ff9b::7f00:1]/",
            "https://localhost/",
        ] {
            let m = refused(fetch(&req(url), &opts()).await);
            assert!(m.contains("private or local"), "{url}: {m}");
        }
    }

    #[tokio::test]
    async fn check_target_applies_the_same_rules_without_fetching() {
        for (url, why) in [
            ("https://127.0.0.1:8443/", "private or local"),
            ("https://[::ffff:127.0.0.1]/", "private or local"),
            ("https://2130706433/", "private or local"),
            ("https://169.254.169.254/latest/meta-data/", "private or local"),
            ("https://192.168.1.1/", "private or local"),
            ("https://localhost/", "private or local"),
            ("http://example.com/", "https"),
            ("https://user@1.1.1.1/", "user name"),
            ("https://1.1.1.1:2375/", "port"),
            ("not a url", "valid"),
        ] {
            match check_target(url, &opts()).await {
                Err(SearchError::Refused(m)) => assert!(m.contains(why), "{url}: {m}"),
                other => panic!("{url}: expected a refusal, got {other:?}"),
            }
        }
        // Literal public addresses need no lookup, so this stays off the network.
        for url in ["https://1.1.1.1/", "https://[2606:4700:4700::1111]:8443/x?q=1"] {
            assert!(check_target(url, &opts()).await.is_ok(), "{url}");
        }
    }

    enum Reply {
        Raw(Vec<u8>),
        /// Accept and say nothing.
        Stall,
        /// Send the headers of a long body, then nothing.
        StallBody,
        /// Send a text body for as long as the client reads.
        Endless,
    }

    fn response(status: &str, headers: &[(&str, &str)], body: &[u8]) -> Reply {
        let mut out = format!("HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n", body.len());
        for (k, v) in headers {
            out.push_str(&format!("{k}: {v}\r\n"));
        }
        out.push_str("\r\n");
        let mut bytes = out.into_bytes();
        bytes.extend_from_slice(body);
        Reply::Raw(bytes)
    }

    fn page(ctype: &str, body: &[u8]) -> Reply { response("200 OK", &[("content-type", ctype)], body) }
    fn redirect(to: &str) -> Reply { response("302 Found", &[("location", to)], b"") }

    async fn serve(handler: impl Fn(&str) -> Reply + Send + Sync + 'static) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let handler = handler.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < 16 * 1024 {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                    let text = String::from_utf8_lossy(&head).into_owned();
                    let path = text.split_whitespace().nth(1).unwrap_or("/").to_string();
                    match handler(&path) {
                        Reply::Raw(bytes) => {
                            let _ = sock.write_all(&bytes).await;
                            let _ = sock.shutdown().await;
                        }
                        Reply::Stall => tokio::time::sleep(Duration::from_secs(30)).await,
                        Reply::StallBody => {
                            let _ = sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: 1000000\r\n\r\nstart").await;
                            tokio::time::sleep(Duration::from_secs(30)).await;
                        }
                        Reply::Endless => {
                            if sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\nconnection: close\r\n\r\n").await.is_ok() {
                                let chunk = vec![b'x'; 16 * 1024];
                                for _ in 0..10_000 {
                                    if sock.write_all(&chunk).await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                });
            }
        });
        port
    }

    #[tokio::test]
    async fn fetches_and_converts_a_page() {
        let port = serve(|path| match path {
            "/a" => page("text/html; charset=utf-8", b"<html><head><title>Hello &amp; welcome</title><script>SECRET()</script></head><body><h1>Hi</h1><p>text <a href=\"https://x.example/\">link</a></p></body></html>"),
            "/data.json" => page("application/json", br#"{"a": "<b>not html</b>"}"#),
            "/notes.txt" => page("TEXT/Plain; Charset=ISO-8859-1", b"caf\xe9"),
            "/missing" => response("404 Not Found", &[("content-type", "text/html")], b"<h1>gone</h1>"),
            "/busy" => response("429 Too Many Requests", &[("retry-after", "7")], b""),
            _ => Reply::Raw(b"HTTP/1.1 500 X\r\ncontent-length: 0\r\n\r\n".to_vec()),
        })
        .await;
        let base = format!("http://127.0.0.1:{port}");
        let p = fetch(&req(&format!("{base}/a#frag")), &local_opts()).await.unwrap();
        assert_eq!(p.source, WebSource::Plain);
        assert_eq!(p.url, format!("{base}/a#frag"));
        assert_eq!(p.final_url, format!("{base}/a#frag"));
        assert_eq!(p.title.as_deref(), Some("Hello & welcome"));
        assert_eq!(p.content, "# Hello & welcome\n\n# Hi\n\ntext link (https://x.example/)");
        assert!(!p.truncated && p.bytes > 50);
        assert!(!p.content.contains("SECRET"));

        let j = fetch(&req(&format!("{base}/data.json")), &local_opts()).await.unwrap();
        assert_eq!(j.content, r#"{"a": "<b>not html</b>"}"#);
        assert_eq!(j.title, None);
        let t = fetch(&req(&format!("{base}/notes.txt")), &local_opts()).await.unwrap();
        assert_eq!(t.content, "caf\u{e9}");

        match fetch(&req(&format!("{base}/missing")), &local_opts()).await {
            Err(SearchError::Http { status: 404, .. }) => {}
            other => panic!("{other:?}"),
        }
        match fetch(&req(&format!("{base}/busy")), &local_opts()).await {
            Err(SearchError::RateLimited { retry_after: Some(7) }) => {}
            other => panic!("{other:?}"),
        }
        // The name is resolved by us and the client is pinned to the checked address.
        let by_name = fetch(&req(&format!("http://localhost:{port}/notes.txt")), &local_opts()).await.unwrap();
        assert_eq!(by_name.content, "caf\u{e9}");
    }

    #[tokio::test]
    async fn only_text_content_types_are_read() {
        let port = serve(|path| match path {
            "/pdf" => page("application/pdf", b"%PDF-1.7"),
            "/png" => page("image/png", b"\x89PNG"),
            "/zip" => page("application/octet-stream", b"PK"),
            "/css" => page("text/css", b"a{}"),
            "/none" => response("200 OK", &[], b"<p>no type</p>"),
            "/gz" => response("200 OK", &[("content-type", "text/html"), ("content-encoding", "gzip")], b"\x1f\x8b"),
            "/xml" => page("application/xml", b"<a>x</a>"),
            "/md" => page("text/markdown", b"# md"),
            "/xhtml" => page("application/xhtml+xml", b"<html><body><p>x</p><script>S</script></body></html>"),
            _ => Reply::Stall,
        })
        .await;
        let base = format!("http://127.0.0.1:{port}");
        for (path, named) in [("pdf", "application/pdf"), ("png", "image/png"), ("zip", "application/octet-stream"), ("css", "text/css"), ("none", "none")] {
            let m = refused(fetch(&req(&format!("{base}/{path}")), &local_opts()).await);
            assert!(m.contains(named), "{path}: {m}");
        }
        assert!(matches!(fetch(&req(&format!("{base}/gz")), &local_opts()).await, Err(SearchError::Protocol(_))));
        for (path, want) in [("xml", "<a>x</a>"), ("md", "# md"), ("xhtml", "x")] {
            assert_eq!(fetch(&req(&format!("{base}/{path}")), &local_opts()).await.unwrap().content, want);
        }
    }

    #[tokio::test]
    async fn redirects_are_checked_at_every_hop() {
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let port = serve(move |path| {
            counter.fetch_add(1, Ordering::SeqCst);
            match path {
                "/to-metadata" => redirect("http://169.254.169.254/latest/meta-data/"),
                "/to-lan" => redirect("http://192.168.1.1/admin"),
                "/to-lan-v6" => redirect("http://[fd00::1]/"),
                "/to-mapped" => redirect("http://[::ffff:10.0.0.1]/"),
                "/to-public-http" => redirect("http://93.184.216.34/"),
                "/to-name-http" => redirect("http://example.com/"),
                "/to-file" => redirect("file:///etc/passwd"),
                "/to-userinfo" => redirect("http://user:pw@127.0.0.1/"),
                "/loop" => redirect("/loop"),
                "/rel" => redirect("/final"),
                "/final" => page("text/plain", b"arrived"),
                "/nowhere" => response("302 Found", &[], b""),
                _ => Reply::Stall,
            }
        })
        .await;
        let base = format!("http://127.0.0.1:{port}");
        for (path, why) in [
            ("to-metadata", "private or local"),
            ("to-lan", "private or local"),
            ("to-lan-v6", "private or local"),
            ("to-mapped", "private or local"),
            ("to-public-http", "https"),
            ("to-name-http", "https"),
            ("to-file", "scheme"),
            ("to-userinfo", "user name"),
        ] {
            let m = refused(fetch(&req(&format!("{base}/{path}")), &local_opts()).await);
            assert!(m.contains(why), "{path}: {m}");
        }
        // Only the first request of each refused chain reached the server.
        assert_eq!(hits.load(Ordering::SeqCst), 8);

        let p = fetch(&req(&format!("{base}/rel")), &local_opts()).await.unwrap();
        assert_eq!((p.content.as_str(), p.final_url.as_str()), ("arrived", format!("{base}/final").as_str()));
        assert_eq!(p.url, format!("{base}/rel"));
        assert!(matches!(fetch(&req(&format!("{base}/nowhere")), &local_opts()).await, Err(SearchError::Protocol(_))));

        hits.store(0, Ordering::SeqCst);
        let m = refused(fetch(&req(&format!("{base}/loop")), &FetchOptions { max_redirects: 3, ..local_opts() }).await);
        assert!(m.contains("redirects"), "{m}");
        assert_eq!(hits.load(Ordering::SeqCst), 4, "the first request and three redirects");
    }

    #[tokio::test]
    async fn the_body_is_capped() {
        let port = serve(|_| Reply::Endless).await;
        let o = FetchOptions { max_bytes: 100_000, ..local_opts() };
        let p = fetch(&req(&format!("http://127.0.0.1:{port}/")), &o).await.unwrap();
        assert_eq!(p.bytes, 100_000);
        assert!(p.truncated);
        assert_eq!(p.content.len(), 20_000, "and the text is cut to the default length");

        // A body of exactly the cap is complete, not truncated.
        let port = serve(|_| page("text/plain", &[b'y'; 1000])).await;
        let o = FetchOptions { max_bytes: 1000, ..local_opts() };
        let p = fetch(&req(&format!("http://127.0.0.1:{port}/")), &o).await.unwrap();
        assert_eq!((p.bytes, p.truncated), (1000, false));
        let o = FetchOptions { max_bytes: 999, ..local_opts() };
        let p = fetch(&req(&format!("http://127.0.0.1:{port}/")), &o).await.unwrap();
        assert_eq!((p.bytes, p.truncated), (999, true));
    }

    #[tokio::test]
    async fn the_text_is_cut_to_max_chars() {
        let body = "\u{e9}".repeat(150_000);
        let port = serve(move |_| page("text/plain; charset=utf-8", body.as_bytes())).await;
        let url = format!("http://127.0.0.1:{port}/");
        let r = |n: Option<u32>| FetchRequest { url: url.clone(), max_chars: n, source: None };
        let p = fetch(&r(Some(10)), &local_opts()).await.unwrap();
        assert_eq!((p.content.chars().count(), p.truncated), (10, true));
        let p = fetch(&r(None), &local_opts()).await.unwrap();
        assert_eq!(p.content.chars().count(), 20_000);
        let p = fetch(&r(Some(5_000_000)), &local_opts()).await.unwrap();
        assert_eq!(p.content.chars().count(), 100_000, "capped at 100000");
        let p = fetch(&r(Some(0)), &local_opts()).await.unwrap();
        assert_eq!(p.content.chars().count(), 1);
        let p = fetch(&r(Some(150_000)), &FetchOptions { max_bytes: 400_000, ..local_opts() }).await.unwrap();
        assert_eq!(p.content.chars().count(), 100_000);
    }

    #[tokio::test]
    async fn a_slow_server_is_given_up_on() {
        let port = serve(|path| if path == "/body" { Reply::StallBody } else { Reply::Stall }).await;
        let o = FetchOptions { timeout_secs: 1, ..local_opts() };
        for path in ["", "body"] {
            let started = std::time::Instant::now();
            match fetch(&req(&format!("http://127.0.0.1:{port}/{path}")), &o).await {
                Err(SearchError::Transport(m)) => assert!(m.contains("timed out"), "{m}"),
                other => panic!("{other:?}"),
            }
            assert!(started.elapsed() < Duration::from_secs(10));
        }
    }
}
