//! `hosted:grok-cli` in the daemon: agents on the owner's Grok subscription, run by the official Grok CLI (docs/specs/grok.md).
//!
//! The process side is `mlc_grok::GrokBackend`. The daemon hands it the sandbox: the one of an ADK agent, with the file of the
//! Grok sign-in writable, because the program renews it. Tools reach it through the `mlc mcp` bridge and run in mlcd under
//! `mlc-policy`.

use crate::config::DaemonConfig;
use mlc_grok::{GrokBackend, Login, SandboxPlan, SandboxWrapper};
use mlc_llm::{AgentSessionConfig, Backend, LlmError};
use mlc_protocol::AuthState;
use std::path::Path;
use std::sync::Arc;

pub(crate) use mlc_grok::provider;

/// Why `SetKey` on the row is refused (the words of `mlc keys set`).
pub(crate) const SET_KEY_REFUSED: &str =
    "Grok uses your own `grok login`, not a key: run `grok login` in a terminal. An xAI API key goes to the provider `xai`.";

/// Signed in once the program and its sign-in are both there, else External with what to do. Nothing is opened or asked.
pub(crate) fn auth_state() -> AuthState {
    if mlc_grok::locate().is_none() {
        return AuthState::External { detail: mlc_grok::INSTALL_HINT.into() };
    }
    match Login::find().is_some_and(|l| l.is_there()) {
        true => AuthState::SignedIn { account: Some("grok CLI login".into()), expires_ms: None },
        false => AuthState::External { detail: mlc_grok::SIGN_IN_HINT.into() },
    }
}

pub(crate) fn usable() -> bool { matches!(auth_state(), AuthState::SignedIn { .. }) }

/// The row's line on the provider page.
pub(crate) fn note() -> String {
    match auth_state() {
        AuthState::External { detail } => detail,
        _ => "Signed in with `grok login`. Agents run through the official Grok CLI, with Malachite's tools only. An xAI API key is a separate provider (xai).".into(),
    }
}

/// The profile of an ADK runner, and what the program makes next to its sign-in while it renews it.
#[cfg_attr(target_os = "linux", allow(dead_code))] // its text is still tested there
fn sandbox_profile(cfg: &DaemonConfig, session: &AgentSessionConfig, state_dir: &Path, bridge_dir: &Path, login: Option<&Login>) -> String {
    let mut profile = crate::adk::sandbox_profile(cfg, session, state_dir, bridge_dir, None);
    if let Some(login) = login.filter(|l| l.dir.is_absolute()) {
        profile.push_str("(allow file-read* file-write*");
        for f in crate::adk::forms(&login.file()) {
            profile.push_str(&format!(" (literal {0}) (prefix {1})", crate::adk::sbpl_str(&f), crate::adk::sbpl_str(&f.with_extension("json."))));
        }
        profile.push_str(")\n");
    }
    profile
}

fn sandbox_wrapper(cfg: &DaemonConfig) -> SandboxWrapper {
    let cfg = cfg.clone();
    Arc::new(move |session: &AgentSessionConfig, binary: &Path, state_dir: &Path| {
        let login = Login::find();
        // The process that only asks what the account used has no socket to reach.
        let proxy = mlc_claude_code::BridgeProxy::start(session.daemon_socket.clone(), session.agent_id.clone())
            .map_err(|e| LlmError::Other(format!("starting the MCP bridge proxy: {e}")))?;
        #[cfg(target_os = "linux")]
        return Ok(SandboxPlan {
            jail: Some(crate::jail::grok(&cfg, session, binary, state_dir, proxy.dir(), login.as_ref())),
            daemon_socket: Some(proxy.socket_path_inside()),
            auth_path: Some(Path::new(crate::jail::GROK_LOGIN).join("auth.json")),
            guard: Some(Box::new(proxy)),
            ..SandboxPlan::default()
        });
        #[cfg(not(target_os = "linux"))]
        {
            let _ = binary;
            let profile = sandbox_profile(&cfg, session, state_dir, proxy.dir(), login.as_ref());
            Ok(SandboxPlan {
                prefix: vec![mlc_claude_code::sandbox::SANDBOX_EXEC.to_string(), "-p".into(), profile],
                daemon_socket: Some(proxy.socket_path().to_path_buf()),
                auth_path: None,
                guard: Some(Box::new(proxy)),
            })
        }
    })
}

/// Registered whether or not the program is installed or signed in: a start then fails with what to do.
pub(crate) fn backend(cfg: &DaemonConfig) -> Backend {
    let mut b = GrokBackend::new(&cfg.data_dir);
    if cfg.enclosed() {
        b = b.sandbox(sandbox_wrapper(cfg));
    }
    Backend::Agent(Arc::new(b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn the_profile_opens_the_sign_in_and_nothing_else_of_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig::with_data_dir(dir.path().join("h"));
        let session = AgentSessionConfig {
            model: "grok-4.6".into(),
            cwd: dir.path().join("work"),
            system_prompt_append: String::new(),
            resume_session: None,
            agent_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
            daemon_socket: cfg.socket.clone(),
            mlc_binary: PathBuf::from("/usr/local/bin/mlc"),
            reasoning_effort: None,
            env: vec![],
            extra_write_paths: vec![],
            disallowed_tools: vec![],
            tuning: Default::default(),
            extra_read_dirs: vec![],
            project_dirs: vec![],
        };
        let login = Login { dir: "/Users/x/.grok".into() };
        let p = sandbox_profile(&cfg, &session, &dir.path().join("h/grok/agents/x"), &dir.path().join("bridge"), Some(&login));
        let last = p.lines().last().unwrap();
        assert_eq!(last, r#"(allow file-read* file-write* (literal "/Users/x/.grok/auth.json") (prefix "/Users/x/.grok/auth.json."))"#);
        let relative = Login { dir: "x".into() };
        assert!(!sandbox_profile(&cfg, &session, dir.path(), dir.path(), Some(&relative)).contains("auth.json."));
    }
}
