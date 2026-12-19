//! Where manifests and artifacts come from (docs/specs/updates.md §5.1, §6). **Owner: work package H
//! (`rel-feed`).** Feature `fetch`.
//!
//! A [`Feed`] only *fetches*: it never decides whether bytes are good. What it does guarantee, for both
//! implementations:
//!
//! * **Bounded.** A manifest is read up to 1 MiB, a signature file up to 16 KiB, a key statement up to 256 KiB,
//!   an artifact up to exactly the size the (already verified) manifest declares. Bytes beyond that are never
//!   written or buffered: the transfer is cut off. Nothing is ever read whole into memory except those small
//!   documents.
//! * **Built from validated pieces.** Every path or URL is assembled from the channel, platform, version and
//!   artifact path after they passed the same rules the manifest is held to; nothing from the network is ever
//!   joined into a path.
//! * **One new file, owner-only.** An artifact lands in a file the feed creates itself (`create_new`, mode
//!   0600, never through a symlink); it is removed again if the transfer fails. The caller verifies the file
//!   (`verify_artifact_file`) and the feed does not trust it either way.
//!
//! [`HttpFeed`] adds the network rules of §6: `https` only (plain `http` for `127.0.0.1` / `localhost` solely
//! with `MLC_UPDATE_ALLOW_LOCALHOST_HTTP=1`), at most [`MAX_REDIRECTS`] redirects that never leave https, GET
//! only, no cookies, no `Referer`, and the one identifying header is `User-Agent: malachite-updater/<version>`.
//! Timeouts are public fields so tests (and a patient user) can change them.

use crate::error::{ReleaseError, Result};
use crate::keys::MAX_KEYS_BYTES;
use crate::manifest::{Artifact, MAX_ARTIFACT_BYTES, MAX_MANIFEST_BYTES, MAX_SIGNATURE_BYTES, Manifest, check_artifact_path, len64, plain};
use reqwest::Url;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The two files that make a manifest, exactly as published.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawManifest {
    pub manifest: Vec<u8>,
    pub signature: Vec<u8>,
}

/// Download progress: bytes done of total for the current artifact, and the artifact's name.
pub type ProgressFn<'a> = &'a (dyn Fn(&str, u64, u64) + Send + Sync);

#[async_trait::async_trait]
pub trait Feed: Send + Sync {
    /// `release.json` + `release.json.sig` of `channel`/`platform`.
    async fn manifest(&self, channel: &str, platform: &str) -> Result<RawManifest>;
    /// `keys.json` + `keys.json.sig`, when the feed has a rotation statement.
    async fn key_statement(&self) -> Result<Option<RawManifest>>;
    /// Write the bytes of `art` to `dest` (a new file; the caller verifies it). At most `art.size` bytes are
    /// accepted; more is an error.
    async fn download(&self, manifest: &Manifest, art: &Artifact, dest: &Path, progress: ProgressFn<'_>) -> Result<()>;
}

/// Environment switch that lets [`HttpFeed::new`] accept `http://127.0.0.1` and `http://localhost` (tests).
pub const ENV_ALLOW_LOCALHOST_HTTP: &str = "MLC_UPDATE_ALLOW_LOCALHOST_HTTP";
/// Redirects followed before a request is given up (§6).
pub const MAX_REDIRECTS: usize = 3;
/// Default [`HttpFeed::connect_timeout`] (§6).
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Default [`HttpFeed::request_timeout`] (§6): the whole request, body included.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(600);
/// Default [`HttpFeed::idle_timeout`]: a transfer that delivers nothing for this long is dead.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// `User-Agent` of every request: the product and its version, nothing about the machine or the user.
const USER_AGENT: &str = concat!("malachite-updater/", env!("CARGO_PKG_VERSION"));

const MANIFEST_FILE: &str = "release.json";
const SIGNATURE_FILE: &str = "release.json.sig";
const KEYS_FILE: &str = "keys.json";
const KEYS_SIGNATURE_FILE: &str = "keys.json.sig";
/// Progress is reported at most this often (in bytes) while an artifact comes in.
const PROGRESS_STEP: u64 = 256 << 10;
/// Buffer size of artifact copies.
const COPY_CHUNK: usize = 256 << 10;
/// Longest text from the outside world echoed into an error message.
const MESSAGE_CHARS: usize = 300;

// ───────────────────────────────────── shared helpers ─────────────────────────────────────

fn net(msg: impl Into<String>) -> ReleaseError {
    ReleaseError::Network(msg.into())
}

/// Text that came from outside (an error chain, a header): no control characters, bounded.
fn scrub(s: &str) -> String {
    let mut out: String = s.chars().take(MESSAGE_CHARS).map(|c| if c.is_control() { '?' } else { c }).collect();
    if s.chars().nth(MESSAGE_CHARS).is_some() {
        out.push('…');
    }
    out
}

/// `channel` and `platform` as one path or URL segment: a short plain word that starts with a letter or digit.
/// (So never `.` or `..`, and nothing with a separator, a percent sign or a space.)
fn check_segment(what: &str, s: &str) -> Result<()> {
    let ok = !s.is_empty()
        && s.len() <= 64
        && s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if ok { Ok(()) } else { Err(ReleaseError::Other(format!("the {what} {} cannot be used in a feed location (a short word of letters, digits, '.', '_' and '-' is needed)", scrub(s)))) }
}

/// A version as a path or URL segment: canonical semver without build metadata (`+` has no place in a path).
fn check_version_segment(s: &str) -> Result<()> {
    let canonical = semver::Version::parse(s).is_ok_and(|v| v.build.is_empty() && v.to_string() == s);
    if canonical { Ok(()) } else { Err(ReleaseError::Other(format!("the version {} cannot be used in a feed location", scrub(s)))) }
}

/// The path pieces below `<channel>/<platform>/files/<version>/` for `art`, validated.
fn artifact_segments<'a>(manifest: &'a Manifest, art: &'a Artifact) -> Result<Vec<&'a str>> {
    check_segment("channel", &manifest.channel)?;
    check_segment("platform", &manifest.platform)?;
    check_version_segment(&manifest.version)?;
    check_artifact_path(&art.path)?;
    let mut parts = vec![manifest.channel.as_str(), manifest.platform.as_str(), "files", manifest.version.as_str()];
    parts.extend(art.path.split('/'));
    Ok(parts)
}

fn mismatch(art: &Artifact, reason: impl Into<String>) -> ReleaseError {
    ReleaseError::ArtifactMismatch { name: plain(&art.name), reason: reason.into() }
}

fn join_error(e: tokio::task::JoinError) -> ReleaseError {
    ReleaseError::Other(format!("a background task failed: {e}"))
}

/// The statement is on the feed but its signature is not: it can never be trusted, and says so.
fn unsigned_statement() -> ReleaseError {
    ReleaseError::BadSignature(format!("the feed publishes {KEYS_FILE} but no {KEYS_SIGNATURE_FILE}, so the key statement cannot be trusted"))
}

/// Read `path` completely, refusing more than `cap` bytes. `Ok(None)` if it does not exist. The last path
/// component is opened without following a symlink and without blocking on a FIFO; only regular files are read.
fn read_capped(path: &Path, what: &str, cap: usize) -> Result<Option<Vec<u8>>> {
    let file = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(net(format!("{what}: {} is a symbolic link; the feed must hold regular files", path.display()))),
        Err(e) => return Err(net(format!("{what}: cannot open {}: {e}", path.display()))),
    };
    let meta = file.metadata().map_err(|e| net(format!("{what}: cannot inspect {}: {e}", path.display())))?;
    if !meta.is_file() {
        return Err(net(format!("{what}: {} is not a regular file", path.display())));
    }
    let limit = len64(cap);
    if meta.len() > limit {
        return Err(ReleaseError::TooLarge { what: what.into(), size: meta.len(), limit });
    }
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    // `take` bounds the read even if the file grows after the stat.
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes).map_err(|e| net(format!("{what}: cannot read {}: {e}", path.display())))?;
    if len64(bytes.len()) > limit {
        return Err(ReleaseError::TooLarge { what: what.into(), size: len64(bytes.len()), limit });
    }
    Ok(Some(bytes))
}

// ───────────────────────────────────── the artifact sink ─────────────────────────────────────

/// The file an artifact is written to: created new (0600, no symlink), capped at the manifest's size, with
/// throttled progress. Whoever creates a sink finishes it with [`Sink::finish_with`], which also removes the
/// file when the transfer failed.
struct Sink<'a> {
    writer: tokio::io::BufWriter<tokio::fs::File>,
    dest: PathBuf,
    name: String,
    size: u64,
    written: u64,
    reported: u64,
    progress: ProgressFn<'a>,
}

impl<'a> Sink<'a> {
    fn create(dest: &Path, art: &Artifact, progress: ProgressFn<'a>) -> Result<Self> {
        if art.size > MAX_ARTIFACT_BYTES {
            return Err(mismatch(art, format!("the manifest's size {} is over the {MAX_ARTIFACT_BYTES} byte limit", art.size)));
        }
        let file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(dest)?;
        progress(&art.name, 0, art.size);
        Ok(Self {
            writer: tokio::io::BufWriter::with_capacity(COPY_CHUNK, tokio::fs::File::from_std(file)),
            dest: dest.to_path_buf(),
            name: art.name.clone(),
            size: art.size,
            written: 0,
            reported: 0,
            progress,
        })
    }

    /// Append `bytes`, unless that would exceed the declared size: then nothing is written and the transfer fails.
    async fn write(&mut self, bytes: &[u8]) -> Result<()> {
        if self.written.saturating_add(len64(bytes.len())) > self.size {
            return Err(ReleaseError::ArtifactMismatch {
                name: plain(&self.name),
                reason: format!("the source sent more than the {} bytes the manifest declares; the transfer was cut off", self.size),
            });
        }
        // In steps, so progress moves smoothly however large the pieces the transport hands over are.
        for piece in bytes.chunks(usize::try_from(PROGRESS_STEP).unwrap_or(usize::MAX)) {
            self.writer.write_all(piece).await?;
            self.written = self.written.saturating_add(len64(piece.len()));
            if self.written.saturating_sub(self.reported) >= PROGRESS_STEP {
                self.reported = self.written;
                (self.progress)(&self.name, self.written, self.size);
            }
        }
        Ok(())
    }

    /// Everything arrived: exactly `size` bytes, flushed and on disk.
    async fn finish(mut self) -> Result<()> {
        if self.written != self.size {
            return Err(ReleaseError::ArtifactMismatch {
                name: plain(&self.name),
                reason: format!("only {} of the {} bytes the manifest declares arrived", self.written, self.size),
            });
        }
        self.writer.flush().await?;
        self.writer.get_ref().sync_all().await?;
        if self.reported != self.written {
            (self.progress)(&self.name, self.written, self.size);
        }
        Ok(())
    }

    /// Complete the sink after a transfer: `Ok` finishes the file, an error removes it (it is ours, it was created
    /// by [`Sink::create`]) and is passed on.
    async fn finish_with(self, transfer: Result<()>) -> Result<()> {
        let dest = self.dest.clone();
        let result = match transfer {
            Ok(()) => self.finish().await,
            Err(e) => {
                drop(self);
                Err(e)
            }
        };
        if result.is_err() {
            let _ = tokio::fs::remove_file(&dest).await;
        }
        result
    }
}

// ───────────────────────────────────── FileFeed ─────────────────────────────────────

/// A feed on the local disk (a mirror, a USB stick, tests): the same layout as the HTTP feed.
///
/// An artifact's `url` is ignored: a directory is its own mirror and serves `files/<version>/<path>`. The
/// files must be regular files (a symlink in place of one is refused); the root itself may be a link.
#[derive(Clone, Debug)]
pub struct FileFeed {
    pub root: PathBuf,
}

impl FileFeed {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn platform_dir(&self, channel: &str, platform: &str) -> Result<PathBuf> {
        check_segment("channel", channel)?;
        check_segment("platform", platform)?;
        Ok(self.root.join(channel).join(platform))
    }

    async fn read_doc(&self, path: PathBuf, what: &'static str, cap: usize) -> Result<Option<Vec<u8>>> {
        tokio::task::spawn_blocking(move || read_capped(&path, what, cap)).await.map_err(join_error)?
    }

    async fn read_required(&self, path: PathBuf, what: &'static str, cap: usize) -> Result<Vec<u8>> {
        let shown = path.display().to_string();
        self.read_doc(path, what, cap).await?.ok_or_else(|| net(format!("{what} is missing from the feed: {shown} does not exist")))
    }
}

#[async_trait::async_trait]
impl Feed for FileFeed {
    async fn manifest(&self, channel: &str, platform: &str) -> Result<RawManifest> {
        let dir = self.platform_dir(channel, platform)?;
        let manifest = self.read_required(dir.join(MANIFEST_FILE), "the manifest", MAX_MANIFEST_BYTES).await?;
        let signature = self.read_required(dir.join(SIGNATURE_FILE), "the manifest's signature file", MAX_SIGNATURE_BYTES).await?;
        Ok(RawManifest { manifest, signature })
    }

    async fn key_statement(&self) -> Result<Option<RawManifest>> {
        let Some(manifest) = self.read_doc(self.root.join(KEYS_FILE), "the key statement", MAX_KEYS_BYTES).await? else {
            return Ok(None);
        };
        let signature = self.read_doc(self.root.join(KEYS_SIGNATURE_FILE), "the key statement's signature file", MAX_SIGNATURE_BYTES).await?.ok_or_else(unsigned_statement)?;
        Ok(Some(RawManifest { manifest, signature }))
    }

    async fn download(&self, manifest: &Manifest, art: &Artifact, dest: &Path, progress: ProgressFn<'_>) -> Result<()> {
        let mut src = self.root.clone();
        src.extend(artifact_segments(manifest, art)?);
        let file = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&src) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(net(format!("the feed has no file for {}: {} does not exist", plain(&art.name), src.display()))),
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(mismatch(art, format!("{} is a symbolic link; the feed must hold regular files", src.display()))),
            Err(e) => return Err(net(format!("cannot open {}: {e}", src.display()))),
        };
        let meta = file.metadata().map_err(|e| net(format!("cannot inspect {}: {e}", src.display())))?;
        if !meta.is_file() {
            return Err(mismatch(art, format!("{} is not a regular file", src.display())));
        }
        if meta.len() != art.size {
            return Err(mismatch(art, format!("the feed's file is {} bytes, the manifest says {}", meta.len(), art.size)));
        }
        let mut sink = Sink::create(dest, art, progress)?;
        let transfer: Result<()> = async {
            // One byte more than declared is enough to notice a file that grew since the stat above.
            let mut from = tokio::fs::File::from_std(file).take(art.size.saturating_add(1));
            let mut buf = vec![0u8; COPY_CHUNK];
            loop {
                let n = from.read(&mut buf).await?;
                if n == 0 {
                    return Ok(());
                }
                sink.write(buf.get(..n).unwrap_or_default()).await?;
            }
        }
        .await;
        sink.finish_with(transfer).await
    }
}

// ───────────────────────────────────── HttpFeed ─────────────────────────────────────

/// HTTPS feed (§6 network rules).
///
/// The fields are public so the timeouts can be changed (tests use milliseconds); the base is checked again on
/// every request, so editing `base` afterwards cannot get around the https rule.
#[derive(Clone, Debug)]
pub struct HttpFeed {
    /// `https://host/prefix`, without credentials, query or fragment.
    pub base: String,
    /// Time allowed to open a connection.
    pub connect_timeout: Duration,
    /// Time allowed for one request, from sending it to the last byte of the body.
    pub request_timeout: Duration,
    /// Longest silence tolerated while a body is coming in.
    pub idle_timeout: Duration,
    /// Accept `http` for `127.0.0.1` / `localhost`. Set from [`ENV_ALLOW_LOCALHOST_HTTP`] by [`HttpFeed::new`].
    pub allow_localhost_http: bool,
}

/// The directory of `file:///dir` (`rest` is what follows `file://`): absolute, no host, no `.`/`..` components, and
/// `%`-escapes that decode to UTF-8 without a NUL. Shared by mlcd (`updates.url`) and `mlc update`.
pub fn file_url_path(rest: &str) -> std::result::Result<PathBuf, String> {
    if !rest.starts_with('/') {
        return Err("a file URL must be absolute and have no host: file:///dir".into());
    }
    let decoded = percent_decode(rest).ok_or("the file URL contains a bad %-escape")?;
    // On the text: `Path::components` would silently drop a `.` in the middle.
    if decoded.split('/').any(|part| part == "." || part == "..") {
        return Err("a file URL must not contain . or .. components".into());
    }
    Ok(PathBuf::from(decoded))
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        if b == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b);
            i += 1;
        }
    }
    let text = String::from_utf8(out).ok()?;
    (!text.contains('\0')).then_some(text)
}

/// Is `url` acceptable as the place to GET something from? `https`; or `http` for `127.0.0.1` / `localhost`
/// when `allow_localhost_http`. Never credentials in the URL (`https://trusted@evil.example` shows the wrong host).
fn check_url(url: &Url, allow_localhost_http: bool) -> std::result::Result<(), String> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err("it carries credentials".into());
    }
    match url.scheme() {
        "https" if url.host_str().is_some_and(|h| !h.is_empty()) => match url.host() {
            // The localhost switch is the developer's way to point the updater at this machine; it covers loopback only.
            Some(host) if host_is_loopback(&host) && allow_localhost_http => Ok(()),
            Some(host) if host_is_internal(&host) => Err("it names this machine or an internal network".into()),
            _ => Ok(()),
        },
        "https" => Err("it has no host".into()),
        "http" if !allow_localhost_http => Err("only https is accepted".into()),
        // `Url` normalises `127.1`, `0x7f.1` and friends to `127.0.0.1`; a host like `127.0.0.1.evil.example` stays a name.
        "http" if matches!(url.host_str(), Some("127.0.0.1" | "localhost")) => Ok(()),
        "http" => Err("plain http is only accepted for 127.0.0.1 and localhost".into()),
        other => Err(format!("the scheme {} is not accepted (https only)", scrub(other))),
    }
}

fn host_is_loopback(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Domain(d) => {
            let d = d.trim_end_matches('.').to_ascii_lowercase();
            d == "localhost" || d.ends_with(".localhost")
        }
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
    }
}

/// Does `host` name this machine or a network that is not the public internet: loopback, private, link-local,
/// carrier-grade NAT, unspecified and unique-local addresses, `localhost`, `*.local` and `*.internal`? Lexical only
/// (the URL parser has already turned `2130706433` or `0x7f.1` into `127.0.0.1`); a public name that resolves to an
/// internal address is not caught. It keeps a feed host that redirects to `https://169.254.169.254/` (or a hijacked CDN)
/// from making the updater probe services inside the user's machine or network.
fn host_is_internal(host: &url::Host<&str>) -> bool {
    use std::net::{Ipv4Addr, Ipv6Addr};
    let v4 = |ip: &Ipv4Addr| {
        let o = ip.octets();
        ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified() || ip.is_broadcast() || o[0] == 0 || (o[0] == 100 && (64..128).contains(&o[1]))
    };
    let v6 = |ip: &Ipv6Addr| {
        let first = ip.segments()[0];
        ip.is_loopback() || ip.is_unspecified() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80 || ip.to_ipv4_mapped().is_some_and(|m| v4(&m))
    };
    match host {
        url::Host::Domain(d) => {
            let d = d.trim_end_matches('.').to_ascii_lowercase();
            d == "localhost" || d.ends_with(".localhost") || d.ends_with(".local") || d.ends_with(".internal")
        }
        url::Host::Ipv4(ip) => v4(ip),
        url::Host::Ipv6(ip) => v6(ip),
    }
}

/// The redirect rule: at most [`MAX_REDIRECTS`] of them, each to an acceptable URL, and never from https back to http.
/// `previous` is every URL requested so far in the chain, the original one included.
fn redirect_allowed(previous: &[Url], next: &Url, allow_localhost_http: bool) -> std::result::Result<(), String> {
    if previous.len() > MAX_REDIRECTS {
        return Err(format!("more than {MAX_REDIRECTS} redirects"));
    }
    check_url(next, allow_localhost_http).map_err(|why| format!("the redirect to {next} is refused: {why}"))?;
    if next.scheme() == "http" && previous.iter().any(|p| p.scheme() == "https") {
        return Err(format!("the redirect to {next} is refused: it would leave https"));
    }
    Ok(())
}

/// An error of the HTTP client as one sentence: what was being fetched, what kind of failure, and the cause chain.
fn client_error(what: &str, e: &reqwest::Error) -> ReleaseError {
    let kind = if e.is_timeout() {
        "timed out"
    } else if e.is_connect() {
        "could not connect"
    } else if e.is_redirect() {
        "redirect refused"
    } else if e.is_body() || e.is_decode() {
        "the body did not arrive"
    } else {
        "the request failed"
    };
    let mut causes: Vec<String> = Vec::new();
    let mut source = std::error::Error::source(e);
    while let Some(cause) = source {
        causes.push(cause.to_string());
        source = cause.source();
    }
    let detail = if causes.is_empty() { String::new() } else { format!(": {}", causes.join(": ")) };
    net(format!("{what}: {kind}{}", scrub(&detail)))
}

impl HttpFeed {
    /// `base` must be `https` (or `http://127.0.0.1|localhost` when `MLC_UPDATE_ALLOW_LOCALHOST_HTTP=1`).
    /// An empty base is [`ReleaseError::NoFeed`]: remote updates are off.
    pub fn new(base: &str) -> Result<Self> {
        Self::new_with(base, std::env::var(ENV_ALLOW_LOCALHOST_HTTP).is_ok_and(|v| v == "1"))
    }

    /// [`HttpFeed::new`] with the localhost switch given instead of read from the environment.
    pub fn new_with(base: &str, allow_localhost_http: bool) -> Result<Self> {
        let feed = Self {
            base: base.to_owned(),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            allow_localhost_http,
        };
        feed.base_url()?;
        Ok(feed)
    }

    /// `base` parsed and held to the rules; a fresh check on every call because the fields are public.
    fn base_url(&self) -> Result<Url> {
        if self.base.trim().is_empty() {
            return Err(ReleaseError::NoFeed);
        }
        let bad = |why: String| net(format!("the update feed URL {} cannot be used: {why}", scrub(&self.base)));
        let url = Url::parse(self.base.trim()).map_err(|e| bad(format!("it is not a URL ({e})")))?;
        check_url(&url, self.allow_localhost_http).map_err(&bad)?;
        if url.query().is_some() || url.fragment().is_some() {
            return Err(bad("it must not have a query or a fragment".into()));
        }
        if url.cannot_be_a_base() {
            return Err(bad("it is not a base URL".into()));
        }
        Ok(url)
    }

    /// `<base>/<segments…>`, each segment percent-encoded as one path segment.
    fn url_for(&self, segments: &[&str]) -> Result<Url> {
        let mut url = self.base_url()?;
        {
            let mut path = url.path_segments_mut().map_err(|()| net("the update feed URL cannot carry a path"))?;
            path.pop_if_empty();
            for segment in segments {
                path.push(segment);
            }
        }
        Ok(url)
    }

    fn manifest_url(&self, channel: &str, platform: &str, file: &str) -> Result<Url> {
        check_segment("channel", channel)?;
        check_segment("platform", platform)?;
        self.url_for(&[channel, platform, file])
    }

    /// Where `art` comes from: its own absolute `url` (the manifest guarantees https), otherwise
    /// `<base>/<channel>/<platform>/files/<version>/<path>`.
    fn artifact_url(&self, manifest: &Manifest, art: &Artifact) -> Result<Url> {
        if let Some(own) = &art.url {
            let url = Url::parse(own).map_err(|e| mismatch(art, format!("its url {} is not a URL ({e})", scrub(own))))?;
            check_url(&url, self.allow_localhost_http).map_err(|why| mismatch(art, format!("its url {} cannot be used: {why}", scrub(own))))?;
            return Ok(url);
        }
        self.url_for(&artifact_segments(manifest, art)?)
    }

    fn client(&self) -> Result<reqwest::Client> {
        let allow = self.allow_localhost_http;
        let mut builder = reqwest::Client::builder()
            .use_rustls_tls()
            .user_agent(USER_AGENT)
            .connect_timeout(self.connect_timeout)
            .timeout(self.request_timeout)
            .read_timeout(self.idle_timeout)
            // The cookie store is a feature this crate does not enable; the Referer would tell the next host where we came from.
            .referer(false)
            .redirect(reqwest::redirect::Policy::custom(move |attempt| match redirect_allowed(attempt.previous(), attempt.url(), allow) {
                Ok(()) => attempt.follow(),
                Err(why) => attempt.error(why),
            }));
        if allow {
            // Only reachable for the localhost switch (tests): an environment proxy must not intercept 127.0.0.1.
            builder = builder.no_proxy();
        }
        builder.build().map_err(|e| net(format!("cannot set up the HTTP client: {}", scrub(&e.to_string()))))
    }

    /// GET `url`. The status is the caller's to judge; a `Content-Encoding` other than `identity` is refused
    /// here (the signed hashes are over the published bytes, and a transformed body would defeat the size caps).
    async fn get(&self, client: &reqwest::Client, url: Url) -> Result<reqwest::Response> {
        check_url(&url, self.allow_localhost_http).map_err(|why| net(format!("{url} cannot be fetched: {why}")))?;
        let what = format!("GET {url}");
        let resp = client.get(url).send().await.map_err(|e| client_error(&what, &e))?;
        if let Some(encoding) = resp.headers().get(reqwest::header::CONTENT_ENCODING) {
            let encoding = encoding.to_str().unwrap_or("?");
            if !encoding.eq_ignore_ascii_case("identity") {
                return Err(net(format!("{what}: the server applied a Content-Encoding ({}); only the published bytes are accepted", scrub(encoding))));
            }
        }
        Ok(resp)
    }

    fn expect_ok(resp: &reqwest::Response) -> Result<()> {
        if resp.status() == reqwest::StatusCode::OK {
            return Ok(());
        }
        let hint = if resp.status() == reqwest::StatusCode::NOT_FOUND {
            " (is this channel and platform published on this feed?)"
        } else if resp.status().is_redirection() {
            // A redirect the policy does not handle (a scheme other than http or https, or no Location at all).
            " (a redirect that cannot be followed)"
        } else {
            ""
        };
        Err(net(format!("GET {}: HTTP {}{hint}", resp.url(), resp.status())))
    }

    async fn fetch_required(&self, client: &reqwest::Client, url: Url, what: &str, cap: usize) -> Result<Vec<u8>> {
        let shown = url.to_string();
        self.fetch_small(client, url, what, cap, false).await?.ok_or_else(|| net(format!("GET {shown}: the document is missing")))
    }

    /// A small document, at most `cap` bytes. `Ok(None)` when it is not there and `missing_ok` (404, 403 and
    /// 410: object stores answer 403 for a key that does not exist).
    async fn fetch_small(&self, client: &reqwest::Client, url: Url, what: &str, cap: usize, missing_ok: bool) -> Result<Option<Vec<u8>>> {
        let mut resp = self.get(client, url).await?;
        let absent = matches!(resp.status(), reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::FORBIDDEN | reqwest::StatusCode::GONE);
        if absent && missing_ok {
            return Ok(None);
        }
        Self::expect_ok(&resp)?;
        let limit = len64(cap);
        if let Some(declared) = resp.content_length()
            && declared > limit
        {
            return Err(ReleaseError::TooLarge { what: what.into(), size: declared, limit });
        }
        let mut body: Vec<u8> = Vec::new();
        let context = format!("GET {}", resp.url());
        while let Some(chunk) = resp.chunk().await.map_err(|e| client_error(&context, &e))? {
            let total = len64(body.len()).saturating_add(len64(chunk.len()));
            if total > limit {
                return Err(ReleaseError::TooLarge { what: what.into(), size: total, limit });
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Some(body))
    }
}

#[async_trait::async_trait]
impl Feed for HttpFeed {
    async fn manifest(&self, channel: &str, platform: &str) -> Result<RawManifest> {
        let client = self.client()?;
        let manifest_url = self.manifest_url(channel, platform, MANIFEST_FILE)?;
        let signature_url = self.manifest_url(channel, platform, SIGNATURE_FILE)?;
        let manifest = self.fetch_required(&client, manifest_url, "the manifest", MAX_MANIFEST_BYTES).await?;
        let signature = self.fetch_required(&client, signature_url, "the manifest's signature file", MAX_SIGNATURE_BYTES).await?;
        Ok(RawManifest { manifest, signature })
    }

    async fn key_statement(&self) -> Result<Option<RawManifest>> {
        let client = self.client()?;
        let Some(manifest) = self.fetch_small(&client, self.url_for(&[KEYS_FILE])?, "the key statement", MAX_KEYS_BYTES, true).await? else {
            return Ok(None);
        };
        let signature = self
            .fetch_small(&client, self.url_for(&[KEYS_SIGNATURE_FILE])?, "the key statement's signature file", MAX_SIGNATURE_BYTES, true)
            .await?
            .ok_or_else(unsigned_statement)?;
        Ok(Some(RawManifest { manifest, signature }))
    }

    async fn download(&self, manifest: &Manifest, art: &Artifact, dest: &Path, progress: ProgressFn<'_>) -> Result<()> {
        let url = self.artifact_url(manifest, art)?;
        let client = self.client()?;
        let mut resp = self.get(&client, url).await?;
        Self::expect_ok(&resp)?;
        let context = format!("GET {}", resp.url());
        // A server that announces a different length than the signed manifest is wrong or hostile: stop before a byte is stored.
        if let Some(declared) = resp.content_length()
            && declared != art.size
        {
            return Err(mismatch(art, format!("the server announces {declared} bytes, the manifest says {}", art.size)));
        }
        let mut sink = Sink::create(dest, art, progress)?;
        let transfer: Result<()> = async {
            while let Some(chunk) = resp.chunk().await.map_err(|e| client_error(&context, &e))? {
                sink.write(&chunk).await?;
            }
            Ok(())
        }
        .await;
        sink.finish_with(transfer).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::ArtifactKind;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn art(path: &str) -> Artifact {
        Artifact { name: "x".into(), kind: ArtifactKind::Asset, path: path.into(), size: 3, sha256: "0".repeat(64), mode: 0o644, url: None }
    }

    fn manifest(channel: &str, platform: &str, version: &str) -> Manifest {
        Manifest {
            format: 1,
            product: "malachite".into(),
            channel: channel.into(),
            platform: platform.into(),
            version: version.into(),
            commit: "a1b2c3d4e5f6".into(),
            published_ms: 0,
            expires_ms: 0,
            api: 1,
            min_peer_api: 1,
            store_schema: 0,
            min_updater: None,
            notes: String::new(),
            artifacts: Vec::new(),
        }
    }

    #[test]
    fn urls_need_https_or_the_localhost_switch() {
        assert!(check_url(&url("https://updates.example.com/feed"), false).is_ok());
        assert!(check_url(&url("http://updates.example.com/feed"), false).is_err());
        assert!(check_url(&url("http://updates.example.com/feed"), true).is_err());
        assert!(check_url(&url("http://127.0.0.1:8080/"), false).is_err());
        assert!(check_url(&url("http://127.0.0.1:8080/"), true).is_ok());
        assert!(check_url(&url("http://localhost/"), true).is_ok());
        assert!(check_url(&url("http://LOCALHOST/"), true).is_ok());
        // Spellings of the loopback address that the URL parser normalises are still loopback.
        assert!(check_url(&url("http://127.1/"), true).is_ok());
        // Look-alikes and other loopbacks are not.
        assert!(check_url(&url("http://127.0.0.1.evil.example/"), true).is_err());
        assert!(check_url(&url("http://localhost.evil.example/"), true).is_err());
        assert!(check_url(&url("http://[::1]/"), true).is_err());
        assert!(check_url(&url("http://127.0.0.2/"), true).is_err());
        assert!(check_url(&url("http://0.0.0.0/"), true).is_err());
        // Credentials, other schemes.
        assert!(check_url(&url("https://trusted@evil.example/"), false).is_err());
        assert!(check_url(&url("https://user:pw@evil.example/"), false).is_err());
        assert!(check_url(&url("ftp://updates.example.com/"), true).is_err());
        assert!(check_url(&url("file:///etc/passwd"), true).is_err());
        assert!(check_url(&url("data:text/plain,hi"), true).is_err());
    }

    #[test]
    fn a_redirect_never_leaves_https_and_stops_after_three() {
        let a = url("https://a.example/feed/release.json");
        let b = url("https://b.example/x");
        // https -> https, however many hosts, within the limit.
        assert!(redirect_allowed(std::slice::from_ref(&a), &b, false).is_ok());
        assert!(redirect_allowed(&[a.clone(), b.clone(), a.clone()], &b, false).is_ok());
        // The fourth redirect (four URLs already requested) is one too many.
        assert!(redirect_allowed(&[a.clone(), b.clone(), a.clone(), b.clone()], &a, false).unwrap_err().contains("more than 3 redirects"));
        // https -> http is refused, even to localhost with the switch on, and even later in a chain.
        let local = url("http://127.0.0.1:9/x");
        assert!(redirect_allowed(std::slice::from_ref(&a), &local, true).unwrap_err().contains("leave https"));
        assert!(redirect_allowed(std::slice::from_ref(&a), &url("http://plain.example/x"), false).is_err());
        assert!(redirect_allowed(&[a.clone(), b.clone()], &local, true).is_err());
        // http (localhost, switch on) -> http (localhost) is the test setup and is allowed; to anywhere else it is not.
        assert!(redirect_allowed(std::slice::from_ref(&local), &url("http://localhost:9/y"), true).is_ok());
        assert!(redirect_allowed(std::slice::from_ref(&local), &url("http://plain.example/y"), true).is_err());
        assert!(redirect_allowed(std::slice::from_ref(&local), &url("http://localhost:9/y"), false).is_err());
        // http (localhost) -> https is an upgrade and fine.
        assert!(redirect_allowed(std::slice::from_ref(&local), &b, true).is_ok());
        // Credentials and other schemes in the Location header.
        assert!(redirect_allowed(std::slice::from_ref(&a), &url("https://me:pw@b.example/"), false).is_err());
        assert!(redirect_allowed(std::slice::from_ref(&a), &url("file:///etc/passwd"), false).is_err());
    }

    #[test]
    fn a_feed_base_is_checked_when_it_is_made_and_again_when_used() {
        assert!(HttpFeed::new_with("https://updates.example.com/malachite/", false).is_ok());
        assert!(HttpFeed::new_with("https://updates.example.com", false).is_ok());
        assert!(matches!(HttpFeed::new_with("", false), Err(ReleaseError::NoFeed)));
        assert!(matches!(HttpFeed::new_with("   ", true), Err(ReleaseError::NoFeed)));
        for bad in [
            "http://updates.example.com",
            "http://127.0.0.1:1",
            "ftp://updates.example.com",
            "updates.example.com/feed",
            "https://",
            "https://user:pw@updates.example.com",
            "https://updates.example.com/feed?token=1",
            "https://updates.example.com/feed#top",
            "file:///tmp/feed",
            "mailto:me@example.com",
        ] {
            assert!(matches!(HttpFeed::new_with(bad, false), Err(ReleaseError::Network(_))), "{bad} must be refused");
        }
        assert!(HttpFeed::new_with("http://127.0.0.1:8080/feed", true).is_ok());
        assert!(HttpFeed::new_with("http://localhost:8080", true).is_ok());
        assert!(HttpFeed::new_with("http://example.com", true).is_err());
        assert!(HttpFeed::new_with("http://127.0.0.1.example.com", true).is_err());

        // The base is a public field: changing it later does not skip the rules.
        let mut feed = HttpFeed::new_with("https://updates.example.com", false).unwrap();
        feed.base = "http://updates.example.com".into();
        assert!(feed.url_for(&["x"]).is_err());
    }

    #[test]
    fn urls_are_built_from_validated_pieces() {
        let feed = HttpFeed::new_with("https://updates.example.com/malachite/", false).unwrap();
        let m = manifest("stable", "macos-aarch64", "0.3.0");
        assert_eq!(feed.manifest_url("stable", "macos-aarch64", MANIFEST_FILE).unwrap().as_str(), "https://updates.example.com/malachite/stable/macos-aarch64/release.json");
        assert_eq!(feed.url_for(&[KEYS_FILE]).unwrap().as_str(), "https://updates.example.com/malachite/keys.json");
        assert_eq!(
            feed.artifact_url(&m, &art("assets/defaults/widgets/hello.kdl")).unwrap().as_str(),
            "https://updates.example.com/malachite/stable/macos-aarch64/files/0.3.0/assets/defaults/widgets/hello.kdl"
        );
        // Without a trailing slash and without a prefix.
        let bare = HttpFeed::new_with("https://updates.example.com", false).unwrap();
        assert_eq!(bare.artifact_url(&m, &art("bin/mlcd")).unwrap().as_str(), "https://updates.example.com/stable/macos-aarch64/files/0.3.0/bin/mlcd");

        // Nothing that could climb out of or reshape the path gets through.
        for channel in ["", ".", "..", "../x", "a/b", "a b", "a%2fb", "a?x", "a#x", ".hidden", "stable\n", "ünï"] {
            assert!(feed.manifest_url(channel, "macos-aarch64", MANIFEST_FILE).is_err(), "channel {channel:?}");
            assert!(feed.manifest_url("stable", channel, MANIFEST_FILE).is_err(), "platform {channel:?}");
            assert!(feed.artifact_url(&manifest(channel, "macos-aarch64", "0.3.0"), &art("bin/mlcd")).is_err(), "manifest channel {channel:?}");
        }
        for version in ["", "1", "1.2", "../1.0.0", "1.0.0/x", "1.0.0+build5", "01.0.0", "1.0.0 ", "v1.0.0"] {
            assert!(feed.artifact_url(&manifest("stable", "macos-aarch64", version), &art("bin/mlcd")).is_err(), "version {version:?}");
        }
        assert!(feed.artifact_url(&manifest("stable", "macos-aarch64", "1.0.0-rc.1"), &art("bin/mlcd")).is_ok());
        for path in ["", "/bin/mlcd", "../mlcd", "bin/../../x", "bin//mlcd", "bin/./mlcd", "bin/mlcd/", "bin\\mlcd", "bin/ml cd", "bin/mlcd%00", "bin/ml?cd"] {
            assert!(feed.artifact_url(&m, &art(path)).is_err(), "path {path:?}");
        }
    }

    #[test]
    fn an_artifact_url_is_held_to_the_same_rules() {
        let feed = HttpFeed::new_with("https://updates.example.com", false).unwrap();
        let m = manifest("stable", "macos-aarch64", "0.3.0");
        let mut a = art("bin/mlcd");
        a.url = Some("https://cdn.example.com/blob/mlcd".into());
        assert_eq!(feed.artifact_url(&m, &a).unwrap().as_str(), "https://cdn.example.com/blob/mlcd");
        for bad in ["http://cdn.example.com/x", "http://127.0.0.1/x", "ftp://cdn.example.com/x", "https://me@cdn.example.com/x", "not a url", "file:///etc/passwd"] {
            a.url = Some(bad.into());
            assert!(matches!(feed.artifact_url(&m, &a), Err(ReleaseError::ArtifactMismatch { .. })), "{bad}");
        }
        // The localhost switch makes a localhost http url usable (only a hand-built manifest has one: the parser demands https).
        let local = HttpFeed::new_with("http://127.0.0.1:9", true).unwrap();
        a.url = Some("http://127.0.0.1:9/x".into());
        assert!(local.artifact_url(&m, &a).is_ok());
    }

    #[test]
    fn scrub_bounds_and_cleans_outside_text() {
        assert_eq!(scrub("a\u{1b}[31mb\n"), "a?[31mb?");
        let long = "x".repeat(MESSAGE_CHARS + 50);
        assert_eq!(scrub(&long).chars().count(), MESSAGE_CHARS + 1);
        assert!(scrub(&long).ends_with('…'));
    }

    #[test]
    fn read_capped_reads_regular_files_within_the_cap_only() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        std::fs::write(&file, b"12345").unwrap();
        assert_eq!(read_capped(&file, "doc", 5).unwrap().unwrap(), b"12345");
        assert_eq!(read_capped(&file, "doc", 100).unwrap().unwrap(), b"12345");
        assert!(matches!(read_capped(&file, "doc", 4), Err(ReleaseError::TooLarge { size: 5, limit: 4, .. })));
        assert!(read_capped(&dir.path().join("missing"), "doc", 5).unwrap().is_none());
        // A directory, a symlink and a FIFO are refused (the FIFO without blocking).
        assert!(matches!(read_capped(dir.path(), "doc", 5), Err(ReleaseError::Network(_))));
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(read_capped(&link, "doc", 100).unwrap_err().to_string().contains("symbolic link"));
        let fifo = dir.path().join("fifo");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: `c` is a valid NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(read_capped(&fifo, "doc", 100).unwrap_err().to_string().contains("not a regular file"));
    }
}
