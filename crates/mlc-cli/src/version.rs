//! `mlc version`, `mlc --version`, `mlc --build-info` and the one-line compatibility warning
//! (docs/specs/updates.md §3, §9).
//!
//! What is guaranteed:
//!
//! * `--version` and `--build-info` are answered before anything else happens (no clap, no socket, no
//!   sub-zero): they only look at the leading options, so `mlc send room -- --version` still sends text.
//! * `mlc version` never needs sub-zero or mlcd. It asks each of them directly and, when one does not
//!   answer, says so and shows what it can. A hung peer costs at most [`PEER_TIMEOUT`].
//! * [`warn_compat`] prints at most one line on stderr and never fails a command: a daemon that does not fit
//!   this build is a thing to tell a person, not a reason to refuse.

use crate::commands::Ctx;
use crate::format::tilde;
use crate::style::*;
use crate::{out_json, outln};
use anyhow::Result;
use mlc_client::Client;
use mlc_protocol::build::{self, BuildInfo, Compat};
use mlc_protocol::subzero::{
    SUBZERO_PROTOCOL_VERSION, SzClientFrame, SzRequest, SzResponse, SzServerFrame,
};
use mlc_protocol::{PROTOCOL_VERSION, Request, Response, paths, wire};
use serde_json::json;
use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

/// The component name of this binary in every `BuildInfo`.
pub const COMPONENT: &str = "mlc";
/// How long `mlc version` waits for mlcd or sub-zero to answer.
pub const PEER_TIMEOUT: Duration = Duration::from_secs(5);

/// This build's identity.
pub fn this_build() -> BuildInfo {
    build::current(COMPONENT)
}

/// A flag handled before argument parsing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Early {
    /// `--build-info`: pretty JSON.
    BuildInfo,
    /// `--version` / `-V`: one line.
    Version,
}

/// Global options that take their value as the next argument (`--socket PATH`, `--for DURATION`): that value is
/// not a word.
const OPTIONS_WITH_A_VALUE: [&str; 2] = ["--socket", "--for"];

/// Is one of the leading options `--version`, `-V` or `--build-info`? `args` excludes the program name.
/// Only options before the first word or `--` count, so text sent to a room is never taken for a flag. The value
/// of a global option (`mlc --socket X --build-info`) is skipped, not taken for the first word.
pub fn early_flag<I: IntoIterator<Item = OsString>>(args: I) -> Option<Early> {
    let mut args = args.into_iter();
    while let Some(a) = args.next() {
        match a.to_str()? {
            "--build-info" => return Some(Early::BuildInfo),
            "--version" | "-V" => return Some(Early::Version),
            "--" => return None,
            s if OPTIONS_WITH_A_VALUE.contains(&s) => {
                args.next();
            }
            s if s.starts_with('-') => {}
            _ => return None,
        }
    }
    None
}

/// What `mlc --version` prints: the same line every Malachite binary prints.
pub fn version_line(info: &BuildInfo) -> String {
    format!("{} {} ({})", info.component, info.version, info.commit)
}

/// Answer an early flag. Returns the exit code.
pub fn answer_early(flag: Early) -> i32 {
    let info = this_build();
    match flag {
        Early::Version => {
            println!("{}", version_line(&info));
            0
        }
        Early::BuildInfo => match serde_json::to_string_pretty(&info) {
            Ok(s) => {
                println!("{s}");
                0
            }
            Err(e) => {
                eprintln!("mlc: cannot print the build info: {e}");
                1
            }
        },
    }
}

/// [`early_flag`] on the process arguments, answered. `Some(exit code)` when a flag was handled.
pub fn early() -> Option<i32> {
    early_flag(std::env::args_os().skip(1)).map(answer_early)
}

/// The sentence for a daemon that does not fit this build, or `None` when everything fits.
pub fn compat_warning(peer: Option<&BuildInfo>) -> Option<String> {
    build::compat_with(&this_build(), peer).summary("mlcd")
}

/// One line on stderr when `client`'s mlcd does not fit this build (missing features, too old, too new, or
/// older than version reporting). Silent when it fits.
pub fn warn_compat(client: &Client) {
    if let Some(w) = compat_warning(client.daemon_build().as_ref()) {
        eprintln!("{} {w}", yellow("warning:"));
    }
}

/// What sub-zero said in its `Hello`.
#[derive(Clone, Debug, PartialEq)]
pub struct SzHello {
    pub version: String,
    pub build: Option<BuildInfo>,
}

/// Ask sub-zero who it is over a throwaway connection (the shared client keeps only the handshake's
/// verdict). `None` when nothing answers within [`PEER_TIMEOUT`].
pub async fn sz_hello(socket: &Path) -> Option<SzHello> {
    let attempt = async {
        let mut stream = tokio::net::UnixStream::connect(socket).await.ok()?;
        let frame = SzClientFrame {
            id: 1,
            request: SzRequest::Hello {
                protocol_version: SUBZERO_PROTOCOL_VERSION,
                client: crate::daemon::CLIENT_NAME.into(),
            },
        };
        wire::write_frame(&mut stream, &frame).await.ok()?;
        loop {
            match wire::read_frame::<_, SzServerFrame>(&mut stream)
                .await
                .ok()??
            {
                SzServerFrame::Response {
                    id: 1,
                    result: Ok(SzResponse::Hello { version, build, .. }),
                } => {
                    return Some(SzHello { version, build });
                }
                SzServerFrame::Response { id: 1, .. } => return None,
                _ => {}
            }
        }
    };
    tokio::time::timeout(PEER_TIMEOUT, attempt)
        .await
        .ok()
        .flatten()
}

/// What mlcd said, if it answered.
#[derive(Clone, Debug)]
pub struct MlcdHello {
    pub version: Option<String>,
    pub build: Option<BuildInfo>,
}

/// Connect to mlcd on `socket` without starting it. `None` when nothing answers within [`PEER_TIMEOUT`].
pub async fn mlcd_hello(socket: &Path) -> Option<MlcdHello> {
    let attempt = async {
        let client = Client::connect_as(socket, crate::daemon::CLIENT_NAME, Some(this_build()))
            .await
            .ok()?;
        // The shared client keeps only the build; the plain daemon version (what an old mlcd sends) comes from a
        // second Hello.
        let version = match client
            .call(Request::Hello {
                protocol_version: PROTOCOL_VERSION,
                client: crate::daemon::CLIENT_NAME.into(),
                build: Some(this_build()),
            })
            .await
        {
            Ok(Response::Hello { daemon_version, .. }) => Some(daemon_version),
            _ => None,
        };
        Some(MlcdHello {
            version,
            build: client.daemon_build(),
        })
    };
    tokio::time::timeout(PEER_TIMEOUT, attempt)
        .await
        .ok()
        .flatten()
}

fn describe(b: &BuildInfo) -> String {
    let schema = if b.store_schema > 0 {
        format!(", schema {}", b.store_schema)
    } else {
        String::new()
    };
    format!(
        "{} (commit {}, channel {}, api {}{schema})",
        b.version, b.commit, b.channel, b.api
    )
}

fn compat_json(c: &Compat) -> serde_json::Value {
    serde_json::to_value(c).unwrap_or(serde_json::Value::Null)
}

/// `mlc version [--json]`.
pub async fn cmd_version(ctx: &Ctx) -> Result<i32> {
    let me = this_build();
    let sz_socket = paths::subzero_socket();
    let (mlcd, sz) = tokio::join!(mlcd_hello(&ctx.socket), sz_hello(&sz_socket));

    // How each peer fits this build. mlcd without a build predates the handshake.
    let mlcd_compat = mlcd
        .as_ref()
        .map(|m| build::compat_with(&me, m.build.as_ref()));
    // sub-zero provides no capabilities: only the api windows decide whether it fits.
    let me_for_sz = BuildInfo {
        wants: Vec::new(),
        ..me.clone()
    };
    let sz_compat = sz
        .as_ref()
        .and_then(|s| s.build.as_ref())
        .map(|b| build::compat(&me_for_sz, b));

    if ctx.json {
        out_json(&json!({
            "mlc": me,
            "mlcd": {
                "running": mlcd.is_some(),
                "version": mlcd.as_ref().and_then(|m| m.version.clone()),
                "build": mlcd.as_ref().and_then(|m| m.build.clone()),
                "compat": mlcd_compat.as_ref().map(compat_json),
                "summary": mlcd_compat.as_ref().and_then(|c| c.summary("mlcd")),
                "socket": ctx.socket,
            },
            "subzero": {
                "running": sz.is_some(),
                "version": sz.as_ref().map(|s| s.version.clone()),
                "build": sz.as_ref().and_then(|s| s.build.clone()),
                "compat": sz_compat.as_ref().map(compat_json),
                "summary": sz_compat.as_ref().and_then(|c| c.summary("sub-zero")),
            },
        }));
        return Ok(0);
    }

    outln(&format!("{}  {}", bold("mlc     "), describe(&me)));
    match (&mlcd, &mlcd_compat) {
        (Some(m), Some(c)) => {
            let what = match &m.build {
                Some(b) => describe(b),
                None => format!(
                    "{} (no build information)",
                    m.version.as_deref().unwrap_or("unknown version")
                ),
            };
            outln(&format!(
                "{}  {what}  {}",
                bold("mlcd    "),
                compat_label(c)
            ));
        }
        _ => outln(&format!(
            "{}  {}",
            bold("mlcd    "),
            dim(&format!("not running ({})", tilde(&ctx.socket)))
        )),
    }
    match &sz {
        Some(s) => {
            let what = match &s.build {
                Some(b) => describe(b),
                None => format!("{} (no build information)", s.version),
            };
            let label = sz_compat.as_ref().map(compat_label).unwrap_or_default();
            outln(&format!("{}  {what}  {label}", bold("sub-zero")));
        }
        None => outln(&format!("{}  {}", bold("sub-zero"), dim("not running"))),
    }
    if let Some(w) = mlcd_compat.as_ref().and_then(|c| c.summary("mlcd")) {
        outln(&format!("{} {w}", yellow("warning:")));
    }
    if let Some(w) = sz_compat.as_ref().and_then(|c| c.summary("sub-zero")) {
        outln(&format!("{} {w}", yellow("warning:")));
    }
    Ok(0)
}

fn compat_label(c: &Compat) -> String {
    match c {
        Compat::Ok => green("compatible"),
        Compat::Degraded { .. } => yellow("degraded"),
        Compat::PeerTooOld { .. } => red("too old"),
        Compat::SelfTooOld { .. } => red("this mlc is too old"),
        Compat::PeerUnknown => yellow("predates version reporting"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<OsString> {
        a.iter().map(OsString::from).collect()
    }

    #[test]
    fn early_flags_only_count_before_the_first_word() {
        assert_eq!(early_flag(args(&["--version"])), Some(Early::Version));
        assert_eq!(early_flag(args(&["-V"])), Some(Early::Version));
        assert_eq!(early_flag(args(&["--build-info"])), Some(Early::BuildInfo));
        assert_eq!(
            early_flag(args(&["--json", "--no-color", "--build-info"])),
            Some(Early::BuildInfo)
        );
        // A word, or `--`, ends the options: this is text for a room.
        assert_eq!(early_flag(args(&["send", "room", "--version"])), None);
        assert_eq!(early_flag(args(&["--", "--version"])), None);
        assert_eq!(early_flag(args(&["version"])), None);
        assert_eq!(early_flag(args(&[])), None);
    }

    #[test]
    fn the_value_of_a_global_option_is_not_a_word() {
        assert_eq!(early_flag(args(&["--socket", "/tmp/x.sock", "--build-info"])), Some(Early::BuildInfo));
        assert_eq!(early_flag(args(&["--for", "5m", "--json", "--version"])), Some(Early::Version));
        assert_eq!(early_flag(args(&["--socket=/tmp/x.sock", "-V"])), Some(Early::Version));
        // Still a word after the value; and a value that is the last argument ends the scan.
        assert_eq!(early_flag(args(&["--socket", "/tmp/x.sock", "send", "--version"])), None);
        assert_eq!(early_flag(args(&["--socket"])), None);
    }

    #[test]
    fn a_non_utf8_argument_is_not_a_flag() {
        use std::os::unix::ffi::OsStringExt;
        assert_eq!(early_flag(vec![OsString::from_vec(vec![0xff, 0xfe])]), None);
    }

    #[test]
    fn the_version_line_names_component_version_and_commit() {
        let line = version_line(&this_build());
        assert!(line.starts_with("mlc "), "{line}");
        assert!(line.contains(env!("CARGO_PKG_VERSION")), "{line}");
    }

    #[test]
    fn only_a_daemon_that_does_not_fit_is_warned_about() {
        let mut fits = build::current("mlcd");
        fits.store_schema = 4;
        assert_eq!(compat_warning(Some(&fits)), None);
        // No build: predates the handshake.
        assert!(compat_warning(None).is_some_and(|w| w.contains("predates")));
        let mut degraded = fits.clone();
        degraded.caps.clear();
        assert!(compat_warning(Some(&degraded)).is_some_and(|w| w.contains("lacks features")));
        let mut old = fits.clone();
        old.api = 0;
        assert!(compat_warning(Some(&old)).is_some_and(|w| w.contains("too old")));
        let mut newer = fits;
        newer.min_peer_api = this_build().api + 1;
        newer.api = newer.min_peer_api;
        assert!(compat_warning(Some(&newer)).is_some_and(|w| w.contains("This build is too old")));
    }
}
