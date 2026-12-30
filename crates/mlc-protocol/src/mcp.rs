//! MCP servers the owner connects (docs/specs/mcp.md).

use crate::CategoryId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// How a server is reached.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum McpTransport {
    /// A program on this computer, spoken to over its pipes.
    Stdio { command: String, #[serde(default)] args: Vec<String> },
    /// A server at an address (streamable HTTP).
    Http { url: String },
}

fn yes() -> bool { true }

/// One server as the owner set it up. `env` and `headers` carry secrets: they are written to the daemon's credential
/// folder, never sent back to a client and never printed.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServer {
    pub name: String,
    pub transport: McpTransport,
    /// Variables of a local server's process.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Headers sent to a remote server.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// The projects whose agents get its tools; empty = all.
    #[serde(default)]
    pub projects: Vec<CategoryId>,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Its tools run without asking.
    #[serde(default)]
    pub trust: bool,
    /// A local server runs in the sandbox.
    #[serde(default = "yes")]
    pub sandbox: bool,
}

impl std::fmt::Debug for McpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpServer")
            .field("name", &self.name)
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum McpState {
    /// Switched off by the owner.
    Off,
    Connecting,
    Ready,
    Failed { error: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolInfo {
    /// The name agents see (`<server>__<tool>`).
    pub name: String,
    pub description: String,
    /// The server says it changes nothing.
    pub read_only: bool,
}

/// A server as clients see it: no secret value in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerStatus {
    pub name: String,
    pub transport: McpTransport,
    pub env_names: Vec<String>,
    pub header_names: Vec<String>,
    pub projects: Vec<CategoryId>,
    pub enabled: bool,
    pub trust: bool,
    pub sandbox: bool,
    pub state: McpState,
    pub tools: Vec<McpToolInfo>,
}

/// Server names: a lowercase letter, then letters, digits or `-`, at most 20. No `_`, so `__` splits a tool name.
pub fn valid_mcp_name(name: &str) -> bool {
    name.len() <= 20
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}
