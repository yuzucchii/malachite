//! # mlc-grok
//!
//! A Malachite agent run by the official Grok CLI, on the owner's own Grok sign-in (docs/specs/grok.md).
//!
//! * [`GrokBackend`]: an [`mlc_llm::AgentBackend`] for `hosted:grok-cli`: one long-lived `grok agent stdio` per agent, spoken
//!   to in the Agent Client Protocol (JSON-RPC, one message per line).
//! * [`acp`]: the messages, and their mapping to [`mlc_llm::AgentEvent`]s.
//!
//! The program gets no tool of its own: only those of Malachite, through the `mlc mcp` bridge. Malachite never opens the
//! file with the sign-in; it only asks whether it is there ([`Login::is_there`]).

pub mod acp;
pub mod backend;

pub use backend::{withheld, GrokBackend, GrokSession, SandboxPlan, SandboxWrapper, ENV_ALLOW};

use mlc_protocol::{ModelCaps, ModelInfo, ProviderId, ReasoningCaps};
use std::path::{Path, PathBuf};

/// Slug of the provider (`hosted:grok-cli`).
pub const SLUG: &str = mlc_protocol::providers::GROK_CLI;

/// The program to run, when it is not the one on the `PATH`.
pub const BINARY_ENV: &str = "MLC_GROK_BINARY";

/// The folder whose Grok sign-in is used, when it is not that of this user: in WSL `/mnt/c/Users/<name>/.grok`.
pub const ACCOUNT_DIR_ENV: &str = "MLC_GROK_ACCOUNT_DIR";

pub const INSTALL_HINT: &str = "The Grok CLI is not installed. Install it with `curl -fsSL https://x.ai/cli/install.sh | bash`, then run `grok login`.";
pub const SIGN_IN_HINT: &str = "Grok is not signed in. Run `grok login` in a terminal (`grok login --device-auth` without a browser).";

pub fn provider() -> ProviderId { ProviderId::Hosted(SLUG.into()) }

/// The folder with the sign-in of the Grok CLI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Login {
    pub dir: PathBuf,
}

impl Login {
    /// The sign-in, and what the Grok CLI makes next to it while it renews it: two locks and the new version.
    pub const NAMES: &'static str = "auth.json*";

    /// The first of `MLC_GROK_ACCOUNT_DIR`, `GROK_HOME` and `~/.grok` where somebody is signed in, else the first of them.
    pub fn find() -> Option<Self> {
        let dir = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from).filter(|p| p.is_absolute());
        Self::among([dir(ACCOUNT_DIR_ENV), dir("GROK_HOME"), dir("HOME").map(|h| h.join(".grok"))])
    }

    fn among(dirs: impl IntoIterator<Item = Option<PathBuf>>) -> Option<Self> {
        let all: Vec<Self> = dirs.into_iter().flatten().map(|dir| Self { dir }).collect();
        all.iter().find(|l| l.is_there()).or(all.first()).cloned()
    }

    pub fn file(&self) -> PathBuf { self.dir.join("auth.json") }

    /// Somebody signed in. The file stays closed; signing out leaves `{}`.
    pub fn is_there(&self) -> bool { std::fs::metadata(self.file()).is_ok_and(|m| m.is_file() && m.len() > 4) }
}

/// The installed Grok CLI: `MLC_GROK_BINARY`, the `PATH`, or where its installer puts it.
pub fn locate() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(BINARY_ENV).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(p)).filter(|p| p.is_file());
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    which::which("grok").ok().or_else(|| home.into_iter().flat_map(|h| [h.join(".grok/bin/grok"), h.join(".local/bin/grok")]).find(|p| p.is_file()))
}

/// Where the state of the agents lives: `<data>/grok/agents/<agent id>`.
pub fn agent_state(data_dir: &Path, agent_id: &str) -> PathBuf { data_dir.join("grok").join("agents").join(agent_id) }

/// The models of the sign-in as of Grok CLI 1.0.106. The list the program itself gives replaces them as soon as it ran.
pub fn known_models() -> Vec<ModelInfo> {
    vec![model("grok-4.6", "Grok 4.6", 500_000, &["low", "medium", "high", "xhigh"], Some("high")), model("grok-4.5", "Grok 4.5", 500_000, &["low", "medium", "high"], Some("high"))]
}

pub(crate) fn model(id: &str, name: &str, context_window: u32, efforts: &[&str], default: Option<&str>) -> ModelInfo {
    let levels: Vec<String> = efforts.iter().map(|e| e.to_string()).collect();
    ModelInfo {
        provider: provider(),
        id: id.into(),
        display_name: name.into(),
        context_window,
        supports_reasoning: true,
        caps: ModelCaps {
            reasoning: ReasoningCaps::from_levels(true, true, None, &levels, default, false),
            tools: Some(true),
            vision: true,
            vendor: Some("x-ai".into()),
            input_modalities: vec!["text".into(), "image".into()],
            output_modalities: vec!["text".into()],
            ..ModelCaps::default()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_emptied_sign_in_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let login = Login { dir: dir.path().into() };
        assert!(!login.is_there());
        std::fs::write(login.file(), "{}\n").unwrap();
        assert!(!login.is_there());
        std::fs::write(login.file(), r#"{"made":"up"}"#).unwrap();
        assert!(login.is_there());

        let other = dir.path().join("windows");
        let among = |dirs: [Option<PathBuf>; 3]| Login::among(dirs).unwrap().dir;
        assert_eq!(among([Some(other.clone()), None, Some(login.dir.clone())]), login.dir, "the one with a sign-in");
        assert_eq!(among([Some(other.clone()), None, Some("/nonexistent".into())]), other);
    }
}
