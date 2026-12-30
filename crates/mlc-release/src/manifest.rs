//! The release manifest and its parts (docs/specs/updates.md §5.2). **Owner: work package A (`rel-core`).**
//!
//! What is guaranteed: a [`Manifest`] that came out of [`Manifest::parse`] satisfies every rule of §5.2, so the
//! code that installs it (which joins `path`s onto a directory it owns) can rely on:
//!
//! * every `path` is relative, made only of `[A-Za-z0-9._+/-]`, has no empty, `.` or `..` component, is at
//!   most 200 bytes, and is unique after ASCII case folding (APFS folds case, so two spellings would be one
//!   file);
//! * no path is also a *directory* of another path (`bin/x` and `bin/x/y` cannot both be installed), and none
//!   can overwrite the release's own bookkeeping files (`release.json`, `release.json.sig`, `meta.json`);
//! * hashes are 64 lowercase hex, sizes and the total are capped, modes are `0o644` or `0o755`;
//! * the five binaries are present, as `kind: binary` at `bin/<name>`;
//! * `url`s are absolute `https` URLs without credentials.
//!
//! Parsing never panics: the input is size-capped, parsed by `serde_json` (which bounds nesting), and every
//! later step uses checked or saturating arithmetic. Text taken from the input is truncated and escaped
//! before it goes into an error message.
//!
//! The data types here are final (other packages build on them).

use crate::error::{ReleaseError, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// `release.json` `format`.
pub const FORMAT: u32 = 1;
pub const PRODUCT: &str = "malachite";
pub const MAX_MANIFEST_BYTES: usize = 1 << 20;
pub const MAX_SIGNATURE_BYTES: usize = 16 << 10;
pub const MAX_ARTIFACT_BYTES: u64 = 2 << 30;
pub const MAX_TOTAL_BYTES: u64 = 4 << 30;
pub const MAX_ARTIFACTS: usize = 4096;
/// The five binaries every release carries (`kind: binary`, `path: bin/<name>`).
pub const BINARIES: [&str; 5] = ["mlcd", "mlc", "malachite", "malachite-ui", "subzero"];
/// Longest artifact `path`, in bytes (§5.2).
pub const MAX_PATH_BYTES: usize = 200;
/// Files of the release directory itself (§4.1); no artifact may be installed over them.
const RESERVED_TOP_LEVEL: [&str; 3] = ["release.json", "release.json.sig", "meta.json"];
const MAX_NAME_BYTES: usize = 200;
const MAX_URL_BYTES: usize = 2048;
/// The longest text of the input echoed into an error message.
const ECHO_CHARS: usize = 64;

/// Untrusted text for an error message: truncated and escaped (no control characters reach a terminal or log).
pub(crate) fn show(s: &str) -> String {
    let mut out: String = s.chars().take(ECHO_CHARS).collect();
    if s.chars().nth(ECHO_CHARS).is_some() {
        out.push('…');
    }
    format!("{out:?}")
}

/// Untrusted text that is shown as it is (a name in a typed error): truncated, control characters replaced.
pub(crate) fn plain(s: &str) -> String {
    let mut out: String = s.chars().take(ECHO_CHARS).map(|c| if c.is_control() { '?' } else { c }).collect();
    if s.chars().nth(ECHO_CHARS).is_some() {
        out.push('…');
    }
    out
}

/// Does the document (after JSON whitespace) start with `{`? serde's derive also accepts a JSON *array* for a
/// struct (fields by position); signed documents are objects, and nothing else is read as one.
pub(crate) fn is_json_object(bytes: &[u8]) -> bool {
    bytes.iter().find(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r')) == Some(&b'{')
}

/// A length as `u64` without a cast.
pub(crate) fn len64(len: usize) -> u64 {
    u64::try_from(len).unwrap_or(u64::MAX)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Binary,
    Asset,
    Source,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    /// Unique within the manifest.
    pub name: String,
    pub kind: ArtifactKind,
    /// Relative, normalised path under the release directory (and under the feed's `files/<version>/`).
    pub path: String,
    pub size: u64,
    /// 64 lowercase hex characters.
    pub sha256: String,
    /// `0o755` or `0o644` (as a decimal number in JSON).
    pub mode: u32,
    /// Absolute `https` URL; absent = `<base>/<channel>/<platform>/files/<version>/<path>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    pub product: String,
    pub channel: String,
    pub platform: String,
    pub version: String,
    pub commit: String,
    pub published_ms: u64,
    pub expires_ms: u64,
    pub api: u32,
    pub min_peer_api: u32,
    #[serde(default)]
    pub store_schema: u32,
    /// Oldest updater that may install this release.
    #[serde(default)]
    pub min_updater: Option<String>,
    #[serde(default)]
    pub notes: String,
    pub artifacts: Vec<Artifact>,
}

/// `<version>+<commit>`: names a release directory. Validated: it can never contain a path separator, be `.`
/// or `..`, or be empty.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ReleaseId(String);

impl ReleaseId {
    /// `version+commit`, validated.
    pub fn new(version: &str, commit: &str) -> Result<Self> {
        Self::parse(&format!("{version}+{commit}"))
    }

    /// Validate a release id read from disk or the wire: 1–100 bytes of `[A-Za-z0-9._+-]`, not `.`/`..`,
    /// not starting with `.` or `-`, and not one of the names the releases directory uses for its links
    /// (`current`, `previous`, in any case: APFS folds case), which an id could otherwise shadow.
    pub fn parse(s: &str) -> Result<Self> {
        let ok = !s.is_empty()
            && s.len() <= 100
            && !s.eq_ignore_ascii_case("current")
            && !s.eq_ignore_ascii_case("previous")
            && !s.starts_with(['.', '-'])
            && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'));
        if ok { Ok(Self(s.to_owned())) } else { Err(ReleaseError::BadPath(format!("not a release id: {s:?}"))) }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ReleaseId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for ReleaseId {
    type Error = ReleaseError;
    fn try_from(s: String) -> Result<Self> {
        Self::parse(&s)
    }
}

impl From<ReleaseId> for String {
    fn from(id: ReleaseId) -> String {
        id.0
    }
}

/// Semver precedence of two version strings (build metadata ignored), `None` if either is not a version.
pub fn compare_versions(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    Some(semver::Version::parse(a).ok()?.cmp_precedence(&semver::Version::parse(b).ok()?))
}

/// `macos-aarch64`, `macos-x86_64`, `linux-x86_64`, `linux-aarch64`, or `unsupported-<os>-<arch>`.
pub fn current_platform() -> String {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "macos-aarch64".into(),
        ("macos", "x86_64") => "macos-x86_64".into(),
        ("linux", "x86_64") => "linux-x86_64".into(),
        ("linux", "aarch64") => "linux-aarch64".into(),
        (os, arch) => format!("unsupported-{os}-{arch}"),
    }
}

/// Is `p` a safe artifact path (§5.2)? Relative, normalised, ≤ 200 bytes, `[A-Za-z0-9._+/-]`, no empty, `.` or
/// `..` component. Errors with [`ReleaseError::BadPath`].
pub fn check_artifact_path(p: &str) -> Result<()> {
    let bad = |why: String| ReleaseError::BadPath(format!("{}: {why}", show(p)));
    if p.is_empty() {
        return Err(bad("it is empty".into()));
    }
    if p.len() > MAX_PATH_BYTES {
        return Err(bad(format!("it is {} bytes long, the limit is {MAX_PATH_BYTES}", p.len())));
    }
    // ASCII only: no backslash, NUL, control character, space, or look-alike letter can get through.
    if let Some(c) = p.chars().find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-' | '/'))) {
        return Err(bad(format!("the character {c:?} is not allowed (only A-Z a-z 0-9 . _ + - /)")));
    }
    if p.starts_with('/') {
        return Err(bad("it is absolute".into()));
    }
    for component in p.split('/') {
        match component {
            "" => return Err(bad("it has an empty component (a double or trailing slash)".into())),
            "." | ".." => return Err(bad(format!("it has a {component:?} component"))),
            _ => {}
        }
    }
    Ok(())
}

/// Is `url` an absolute `https` URL fit to fetch an artifact from? Only plain host names (no IP addresses of any
/// spelling, no `localhost`/`.local`/`.internal`), an optional port, no credentials (`https://trusted@evil` shows the wrong host), only
/// printable ASCII (anything else must be percent-encoded) and no backslash (some parsers read it as `/`).
fn check_https_url(url: &str) -> std::result::Result<(), String> {
    if url.len() > MAX_URL_BYTES {
        return Err(format!("it is longer than {MAX_URL_BYTES} bytes"));
    }
    if !url.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err("it contains spaces, control or non-ASCII characters (percent-encode them)".into());
    }
    if url.contains('\\') {
        return Err("it contains a backslash".into());
    }
    let Some(rest) = url.strip_prefix("https://") else {
        return Err("it is not an absolute https URL".into());
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, _) = rest.split_at_checked(end).unwrap_or((rest, ""));
    if authority.contains('@') {
        return Err("it contains credentials (user@host)".into());
    }
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if let Some(port) = port {
        // `u16::from_str` also accepts a leading `+`, so the digits are checked first.
        let valid = port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok_and(|n| n != 0);
        if !valid {
            return Err("its port is not a number from 1 to 65535".into());
        }
    }
    if host.is_empty() || host.len() > 253 {
        return Err("its host name is empty or too long".into());
    }
    for label in host.split('.') {
        let ok = !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        if !ok {
            return Err(format!("{} is not a valid host name", show(host)));
        }
    }
    // A signed artifact comes from a named host on the public internet, never from an address: a URL parser reads a
    // host whose last label is a number (`2130706433`, `0x7f.1`, `0177.0.0.1`) as an IPv4 address, and loopback,
    // private and link-local addresses would make the updater probe the user's own machine and network.
    let last = host.rsplit('.').next().unwrap_or(host).to_ascii_lowercase();
    let numeric = last.bytes().all(|b| b.is_ascii_digit()) || last.strip_prefix("0x").is_some_and(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()));
    if numeric {
        return Err(format!("{} is an IP address; an artifact url must name a host", show(host)));
    }
    let lower = host.to_ascii_lowercase();
    if lower == "localhost" || ["localhost", "local", "internal"].iter().any(|tld| lower.ends_with(&format!(".{tld}"))) {
        return Err(format!("{} names this machine or an internal network", show(host)));
    }
    Ok(())
}

fn is_lower_hex(s: &str) -> bool {
    s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `channel` and `platform` are short plain words; they are echoed in messages and compared with the
/// caller's.
fn check_word(what: &str, s: &str) -> Result<()> {
    let ok = !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if ok { Ok(()) } else { Err(ReleaseError::BadManifest(format!("{what} {} is not a short plain word", show(s)))) }
}

impl Manifest {
    /// Parse `bytes` and run [`Manifest::validate`]. Never panics on any input.
    pub fn parse(bytes: &[u8]) -> Result<Manifest> {
        let manifest = Self::parse_json(bytes)?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Size cap and JSON only (no §5.2 rules).
    fn parse_json(bytes: &[u8]) -> Result<Manifest> {
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(ReleaseError::TooLarge { what: "the manifest".into(), size: len64(bytes.len()), limit: len64(MAX_MANIFEST_BYTES) });
        }
        if !is_json_object(bytes) {
            return Err(ReleaseError::BadManifest("not a release manifest: it is not a JSON object".into()));
        }
        serde_json::from_slice(bytes).map_err(|e| ReleaseError::BadManifest(format!("not a release manifest: {e}")))
    }

    /// [`Manifest::parse`] for `verify_manifest`: every rule except `product`, which §5.6 step 5 reports as
    /// `WrongTarget` (a perfectly good manifest of some other product is not *malformed*).
    pub(crate) fn parse_for_verify(bytes: &[u8]) -> Result<Manifest> {
        let manifest = Self::parse_json(bytes)?;
        manifest.validate_with(false)?;
        Ok(manifest)
    }

    /// Every rule of §5.2 (format, product, semver, commit, artifact count/names/paths/sizes/modes, the five
    /// binaries present, `url`s absolute https, case-folded path uniqueness). Path problems are reported as
    /// [`ReleaseError::BadManifest`] naming the artifact (the spec's step 4 error); [`check_artifact_path`]
    /// alone reports [`ReleaseError::BadPath`].
    pub fn validate(&self) -> Result<()> {
        self.validate_with(true)
    }

    fn validate_with(&self, check_product: bool) -> Result<()> {
        let bad = |why: String| ReleaseError::BadManifest(why);
        if self.format != FORMAT {
            return Err(bad(format!("format {} is not understood (this updater reads format {FORMAT})", self.format)));
        }
        if check_product && self.product != PRODUCT {
            return Err(bad(format!("the product is {}, expected {PRODUCT:?}", show(&self.product))));
        }
        check_word("channel", &self.channel)?;
        check_word("platform", &self.platform)?;
        let version = self.version()?;
        if !version.build.is_empty() {
            return Err(bad(format!("version {} carries build metadata; the commit field is for that", show(&self.version))));
        }
        if !(7..=40).contains(&self.commit.len()) || !is_lower_hex(&self.commit) {
            return Err(bad(format!("commit {} is not 7 to 40 lowercase hex characters", show(&self.commit))));
        }
        // The release directory is named after these two; the id has its own validation.
        self.id().map_err(|e| bad(format!("version and commit do not make a release id: {e}")))?;
        if let Some(min) = &self.min_updater {
            semver::Version::parse(min).map_err(|e| bad(format!("min_updater {} is not a version: {e}", show(min))))?;
        }
        if self.artifacts.is_empty() {
            return Err(bad("the manifest lists no artifacts".into()));
        }
        if self.artifacts.len() > MAX_ARTIFACTS {
            return Err(bad(format!("{} artifacts, the limit is {MAX_ARTIFACTS}", self.artifacts.len())));
        }

        let mut names: HashSet<&str> = HashSet::with_capacity(self.artifacts.len());
        let mut folded: HashSet<String> = HashSet::with_capacity(self.artifacts.len());
        let mut total = 0u64;
        for art in &self.artifacts {
            let name = show(&art.name);
            if art.name.is_empty() || art.name.len() > MAX_NAME_BYTES || art.name.chars().any(char::is_control) {
                return Err(bad(format!("artifact name {name} is empty, too long, or has control characters")));
            }
            if !names.insert(art.name.as_str()) {
                return Err(bad(format!("two artifacts are named {name}")));
            }
            check_artifact_path(&art.path).map_err(|e| bad(format!("artifact {name}: {e}")))?;
            let lower = art.path.to_ascii_lowercase();
            if !folded.insert(lower.clone()) {
                return Err(bad(format!("artifact {name}: the path {} is the same file as another artifact's, once case is ignored", show(&art.path))));
            }
            let first = lower.split('/').next().unwrap_or_default();
            if RESERVED_TOP_LEVEL.contains(&first) {
                return Err(bad(format!("artifact {name}: {first} is reserved for the release's own files")));
            }
            if art.sha256.len() != 64 || !is_lower_hex(&art.sha256) {
                return Err(bad(format!("artifact {name}: sha256 is not 64 lowercase hex characters")));
            }
            if art.size > MAX_ARTIFACT_BYTES {
                return Err(bad(format!("artifact {name} is {} bytes, the limit is {MAX_ARTIFACT_BYTES}", art.size)));
            }
            total = total.saturating_add(art.size);
            if total > MAX_TOTAL_BYTES {
                return Err(bad(format!("the artifacts add up to more than {MAX_TOTAL_BYTES} bytes")));
            }
            if art.mode != 0o644 && art.mode != 0o755 {
                return Err(bad(format!("artifact {name}: mode {:o} is not 644 or 755", art.mode)));
            }
            if let Some(url) = &art.url {
                check_https_url(url).map_err(|why| bad(format!("artifact {name}: url {}: {why}", show(url))))?;
            }
        }

        // A path that is a directory of another path cannot be installed (a file is in the way).
        for lower in &folded {
            for (at, _) in lower.match_indices('/') {
                if let Some(dir) = lower.get(..at)
                    && folded.contains(dir)
                {
                    return Err(bad(format!("{} is both a file and a directory of another artifact", show(dir))));
                }
            }
        }

        for binary in BINARIES {
            match self.artifact(binary) {
                Some(a) if a.kind == ArtifactKind::Binary && a.path == format!("bin/{binary}") => {}
                Some(_) => return Err(bad(format!("{binary} must be a binary at bin/{binary}"))),
                None => return Err(bad(format!("the binary {binary} is missing"))),
            }
        }
        Ok(())
    }

    pub fn id(&self) -> Result<ReleaseId> {
        ReleaseId::new(&self.version, &self.commit)
    }

    pub fn version(&self) -> Result<semver::Version> {
        semver::Version::parse(&self.version).map_err(|e| ReleaseError::BadManifest(format!("version {:?}: {e}", self.version)))
    }

    pub fn artifact(&self, name: &str) -> Option<&Artifact> {
        self.artifacts.iter().find(|a| a.name == name)
    }

    /// The `kind: binary` artifacts.
    pub fn binaries(&self) -> impl Iterator<Item = &Artifact> {
        self.artifacts.iter().filter(|a| a.kind == ArtifactKind::Binary)
    }

    pub fn total_size(&self) -> u64 {
        self.artifacts.iter().fold(0u64, |n, a| n.saturating_add(a.size))
    }
}
