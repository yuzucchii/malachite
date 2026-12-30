//! `hosted:google-adk` in the daemon: agents run by Google's Agent Development Kit (docs/specs/gemini.md Part 2).
//!
//! The process side (spawn, line protocol, interrupt, idle stop, resume) is `mlc_adk::AdkBackend`, which depends on
//! nothing but the contract crates (G20). The daemon hands it what it knows:
//!
//! * the Google side of every start ([`google_env`]): the ADC file of the sign-in, the project and the location, read
//!   without network from `mlc_auth::google_adc`. Signed out or a broken sign-in refuses the start with its sentence.
//! * the sandbox (G14): the same Seatbelt profile and MCP bridge proxy as `claude` ([`sandbox_wrapper`]), with the
//!   agent's ADK state dir writable and the ADC file readable (the child refreshes its own tokens with google-auth;
//!   the rest of `~/.config/gcloud` stays denied).
//! * the model list: the chat models of `hosted:google-cloud` (the backend registered next to it), without image
//!   models ([`DaemonAdk`]).
//!
//! The agent loop, leases, idle stop and resume are the generic external-agent machinery (`mlc_agent::external`,
//! `crate::subzero`), as for `claude`. Tools reach the runner through the `mlc mcp` bridge and run in mlcd under
//! `mlc-policy` (`Request::InvokeTool`; an ADK agent gets the internal tool set, `bash` and `delete_file` included).

use crate::config::DaemonConfig;
use crate::core::Core;
use mlc_adk::{AdkBackend, AdkPaths, GoogleEnv, SandboxPlan, SandboxWrapper};
use mlc_auth::{AuthManager, google_adc::GoogleAdc};
use mlc_llm::{AgentBackend, AgentSession, AgentSessionConfig, Backend, ChatBackend, LlmError, LlmResult};
use mlc_protocol::{AuthState, ModelInfo, ProviderId};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// The slug of the ADK agent row.
pub(crate) const SLUG: &str = mlc_protocol::providers::GOOGLE_ADK;

/// How long the model list waits for the Google Cloud backend's list.
const MODELS_TIMEOUT: Duration = Duration::from_secs(4);

/// `hosted:google-adk`.
pub(crate) fn provider() -> ProviderId { ProviderId::Hosted(SLUG.into()) }

pub(crate) fn is_adk(p: &ProviderId) -> bool { matches!(p, ProviderId::Hosted(s) if s == SLUG) }

/// Where ADK lives under this daemon's data dir (`<data>/adk/{venv,runner,agents}`).
pub(crate) fn paths(cfg: &DaemonConfig) -> AdkPaths { AdkPaths::from_data_dir(&cfg.data_dir) }

/// The runtime is installed (`mlc adk install` made `<data>/adk/venv/bin/python`).
pub(crate) fn installed(cfg: &DaemonConfig) -> bool { paths(cfg).python().is_file() }

/// Why `SetKey` on the row is refused (the words of `mlc keys set`).
pub(crate) const SET_KEY_REFUSED: &str =
    "Google ADK agent uses your Google sign-in, not a key. Run `agents-cli login -i` or `gcloud auth application-default login`.";

/// What a signed-out ADK row says.
pub(crate) fn signed_out_line() -> String { format!("ADK agents use your Google sign-in. {}", crate::google::SIGN_IN_HINT) }

/// The project of a signed-in status ("you@x · project p"). The label is built by `mlc_auth::google_adc`; the
/// project is its last part.
fn project_of(account: &str) -> Option<String> {
    account.rsplit_once(" · project ").map(|(_, p)| p.trim().to_string()).filter(|p| !p.is_empty())
}

/// The Google side of an ADK start, without network: the ADC file, the project and the location of the sign-in.
pub(crate) fn google_env(adc: &GoogleAdc) -> LlmResult<GoogleEnv> {
    match adc.status() {
        AuthState::SignedIn { account, .. } => {
            let project = account.as_deref().and_then(project_of).ok_or_else(|| LlmError::Unauthorized(mlc_auth::google_adc::NO_PROJECT.into()))?;
            let adc_path = adc.source_path();
            if adc_path.is_none() {
                return Err(LlmError::Unauthorized(signed_out_line()));
            }
            Ok(GoogleEnv { adc_path, project, location: mlc_providers::gemini::vertex::location(adc) })
        }
        AuthState::Error { message } => Err(LlmError::Unauthorized(message)),
        _ => Err(LlmError::Unauthorized(signed_out_line())),
    }
}

/// The row's state for status lists (gemini.md §9): signed in once the Google sign-in and the runtime are both
/// there; else External with what to do: the install line, or the sign-in's own sentence (signed out, a missing or
/// refused file, no project). The row has no sign-in of its own, so its problems are the Google Cloud row's.
pub(crate) fn auth_state(cfg: &DaemonConfig, auth: &AuthManager) -> AuthState {
    match auth.google_adc().status() {
        AuthState::SignedIn { account, .. } if installed(cfg) => AuthState::SignedIn { account, expires_ms: None },
        AuthState::SignedIn { .. } => AuthState::External { detail: mlc_adk::INSTALL_HINT.into() },
        AuthState::Error { message } => AuthState::External { detail: message },
        _ => AuthState::External { detail: signed_out_line() },
    }
}

/// The row's line on the provider page.
pub(crate) fn note(core: &Core) -> String {
    match auth_state(&core.cfg, &core.auth) {
        AuthState::SignedIn { account: Some(a), .. } => format!(
            "Signed in as {a}. Agents run with Google's ADK on the Gemini models of Google Cloud, with Malachite's tools only."
        ),
        AuthState::SignedIn { .. } => "Signed in with Google. Agents run with Google's ADK on the Gemini models of Google Cloud, with Malachite's tools only.".into(),
        AuthState::External { detail } => detail,
        AuthState::Error { message } => message,
        _ => signed_out_line(),
    }
}

/// A path as an SBPL string literal.
pub(crate) fn sbpl_str(p: &Path) -> String {
    let s = p.to_string_lossy();
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// `p`, its canonical form and the `/private` alias (Seatbelt matches resolved paths).
pub(crate) fn forms(p: &Path) -> Vec<PathBuf> {
    let mut v = vec![p.to_path_buf()];
    if let Ok(c) = std::fs::canonicalize(p)
        && !v.contains(&c)
    {
        v.push(c);
    }
    let s = p.to_string_lossy().to_string();
    for (a, b) in [("/var/", "/private/var/"), ("/tmp/", "/private/tmp/")] {
        if let Some(rest) = s.strip_prefix(a) {
            let alt = PathBuf::from(format!("{b}{rest}"));
            if !v.contains(&alt) {
                v.push(alt);
            }
        }
    }
    v
}

/// The `claude` profile (G14) for an ADK runner: the working copy, the per-task dirs and the agent's ADK state dir
/// writable; credentials, the auth dir, the database and the daemon socket denied; the MCP bridge goes through a
/// filtering proxy. Appended last (so it wins): read access to the ADC file itself, which google-auth in the child
/// reads to refresh its tokens.
#[cfg_attr(target_os = "linux", allow(dead_code))] // its text is still tested there
pub(crate) fn sandbox_profile(cfg: &DaemonConfig, session: &AgentSessionConfig, state_dir: &Path, bridge_dir: &Path, adc: Option<&Path>) -> String {
    let mut deny_paths = mlc_policy::secret_dirs();
    deny_paths.push(cfg.auth_dir());
    deny_paths.push(cfg.db_path());
    deny_paths.push(cfg.skills_dir());
    let deny_sockets = vec![session.daemon_socket.clone(), cfg.socket.clone(), mlc_protocol::paths::socket_path()];
    let mut extra_write = session.extra_write_paths.clone();
    extra_write.push(state_dir.to_path_buf());
    let sb = mlc_claude_code::ClaudeSandbox {
        workdir: session.cwd.clone(),
        home: std::env::var_os("HOME").map(PathBuf::from),
        bridge_dir: Some(bridge_dir.to_path_buf()),
        deny_paths,
        deny_sockets,
        extra_write,
        read: vec![],
    };
    let mut profile = mlc_claude_code::claude_profile(&sb);
    if let Some(adc) = adc.filter(|p| p.is_absolute()) {
        profile.push_str("(allow file-read*");
        for f in forms(adc) {
            profile.push_str(&format!(" (literal {})", sbpl_str(&f)));
        }
        profile.push_str(")\n");
    }
    profile
}

/// The daemon's wrapper for every ADK session: `sandbox-exec -p <profile>` before the interpreter (on Linux
/// `crate::jail::adk`), the bridge proxy's socket as the daemon socket of the `mlc mcp` child, and the proxy kept alive by
/// the session.
fn sandbox_wrapper(cfg: &DaemonConfig, adc: GoogleAdc) -> SandboxWrapper {
    let cfg = cfg.clone();
    Arc::new(move |session: &AgentSessionConfig, state_dir: &Path| {
        let proxy = mlc_claude_code::BridgeProxy::start(session.daemon_socket.clone(), session.agent_id.clone())
            .map_err(|e| LlmError::Other(format!("starting the MCP bridge proxy: {e}")))?;
        #[cfg(target_os = "linux")]
        return Ok(SandboxPlan {
            jail: Some(crate::jail::adk(&cfg, session, state_dir, proxy.dir(), adc.source_path().as_deref())),
            daemon_socket: Some(proxy.socket_path_inside()),
            guard: Some(Box::new(proxy)),
            ..SandboxPlan::default()
        });
        #[cfg(not(target_os = "linux"))]
        let profile = sandbox_profile(&cfg, session, state_dir, proxy.dir(), adc.source_path().as_deref());
        #[cfg(not(target_os = "linux"))]
        Ok(SandboxPlan {
            prefix: vec![mlc_claude_code::sandbox::SANDBOX_EXEC.to_string(), "-p".into(), profile],
            daemon_socket: Some(proxy.socket_path().to_path_buf()),
            guard: Some(Box::new(proxy)),
        })
    })
}

/// [`AdkBackend`] with the model list of the Google Cloud backend registered next to it.
pub(crate) struct DaemonAdk {
    inner: AdkBackend,
    cloud: Option<Arc<dyn ChatBackend>>,
}

#[async_trait::async_trait]
impl AgentBackend for DaemonAdk {
    fn provider(&self) -> ProviderId { self.inner.provider() }

    /// The chat models of `google-cloud` (its own list, cached there, or its curated one), image models left out.
    async fn models(&self) -> LlmResult<Vec<ModelInfo>> {
        if let Some(cloud) = &self.cloud {
            match tokio::time::timeout(MODELS_TIMEOUT, cloud.models()).await {
                Ok(Ok(m)) if !m.is_empty() => self.inner.set_models(m),
                Ok(Err(e)) => tracing::debug!(target: "mlc_adk", "Google Cloud model list unavailable: {e}"),
                _ => {}
            }
        }
        self.inner.models().await
    }

    async fn start(&self, cfg: AgentSessionConfig) -> LlmResult<Box<dyn AgentSession>> { self.inner.start(cfg).await }
}

/// The ADK backend of this daemon. Registered whether or not the person is signed in or the runtime is installed: a
/// start then fails with the sentence that says what to do, and the row's status says it too. No network here.
pub(crate) fn backend(cfg: &DaemonConfig, auth: &AuthManager, cloud: Option<&Backend>) -> Backend {
    let adc = auth.google_adc();
    let source = adc.clone();
    let mut inner = AdkBackend::new(paths(cfg), move || google_env(&source));
    if cfg.enclosed() {
        inner = inner.sandbox(sandbox_wrapper(cfg, adc));
    }
    let cloud = match cloud {
        Some(Backend::Chat(c)) => Some(c.clone()),
        _ => None,
    };
    Backend::Agent(Arc::new(DaemonAdk { inner, cloud }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_project_is_the_last_part_of_the_status_label() {
        assert_eq!(project_of("you@example.com · project demo-1").as_deref(), Some("demo-1"));
        assert_eq!(project_of("Google account · project a-b-c").as_deref(), Some("a-b-c"));
        assert_eq!(project_of("you@example.com"), None);
        assert_eq!(project_of("x · project "), None);
    }

    #[test]
    fn the_profile_keeps_credentials_denied_but_lets_the_runner_read_its_adc_file() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig::with_data_dir(dir.path().join("h"));
        let session = AgentSessionConfig {
            model: "gemini-3.5-flash".into(),
            cwd: dir.path().join("work"),
            system_prompt_append: String::new(),
            resume_session: None,
            agent_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
            daemon_socket: cfg.socket.clone(),
            mlc_binary: PathBuf::from("/usr/local/bin/mlc"),
            reasoning_effort: None,
            env: vec![],
            extra_write_paths: vec![dir.path().join("target")],
            disallowed_tools: vec![],
            tuning: Default::default(),
            extra_read_dirs: vec![],
            project_dirs: vec![],
        };
        let state = dir.path().join("h/adk/agents/x");
        let adc = dir.path().join("adc.json");
        let p = sandbox_profile(&cfg, &session, &state, &dir.path().join("bridge"), Some(&adc));
        let has = |s: &Path| p.contains(&sbpl_str(s));
        assert!(has(&session.cwd) && has(&state) && has(&dir.path().join("target")), "{p}");
        assert!(has(&cfg.auth_dir()) && has(&cfg.db_path()), "the auth dir and the database stay denied");
        // The ADC allowance comes after every deny, so it wins for that one file.
        let allow = p.rfind("(allow file-read*").unwrap();
        assert!(p[allow..].contains(&sbpl_str(&adc)));
        assert!(p.rfind("(deny file-read*").unwrap() < allow);
        assert!(!p.contains("(allow file-read* (literal \"relative"));
        let none = sandbox_profile(&cfg, &session, &state, &dir.path().join("bridge"), Some(Path::new("relative.json")));
        assert!(!none.contains("relative.json"), "only an absolute path is allowed");
    }
}
