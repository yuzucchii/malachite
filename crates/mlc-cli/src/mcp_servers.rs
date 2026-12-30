//! `mlc mcp-servers`: the MCP servers agents get tools from (docs/specs/mcp.md). (`mlc mcp` is the other direction.)

use crate::commands::Ctx;
use crate::room::{resolve_category, unexpected};
use crate::style::{bold, dim, green, red, yellow};
use crate::{out_json, outln};
use anyhow::{Result, anyhow, bail};
use clap::{Args, Subcommand};
use mlc_client::Client;
use mlc_protocol::build::caps::MCP_V1;
use mlc_protocol::rpc::{Request, Response};
use mlc_protocol::{McpServer, McpServerStatus, McpState, McpTransport};
use std::collections::BTreeMap;

#[derive(Subcommand, Debug)]
pub enum McpServersCmd {
    /// The servers, their state and their tools.
    Ls,
    /// Add a server (or replace the one of that name) and connect to it.
    Add(AddArgs),
    /// Remove a server.
    Rm { name: String },
    /// Switch a server on.
    Enable { name: String },
    /// Switch a server off; its setup stays.
    Disable { name: String },
    /// Let its tools run without asking.
    Trust { name: String },
    /// Ask again before its tools change something.
    Untrust { name: String },
    /// Connect again and read its tools anew.
    Restart { name: String },
}

#[derive(Args, Debug)]
pub struct AddArgs {
    /// A short name: a lowercase letter, then letters, digits or `-`.
    pub name: String,
    /// The address of a remote server.
    #[arg(long, conflicts_with = "command")]
    pub url: Option<String>,
    /// A variable for a local server: KEY takes the value from your environment, KEY=VALUE sets it.
    #[arg(long = "env", value_name = "KEY[=VALUE]")]
    pub env: Vec<String>,
    /// A header for a remote server: "Name: value".
    #[arg(long = "header", value_name = "NAME: VALUE")]
    pub headers: Vec<String>,
    /// Send `Authorization: Bearer <value of this variable of your environment>`.
    #[arg(long, value_name = "VAR")]
    pub bearer_env: Option<String>,
    /// Only agents of this project get the tools (may be given more than once).
    #[arg(long = "project")]
    pub projects: Vec<String>,
    /// Let its tools run without asking.
    #[arg(long)]
    pub trust: bool,
    /// Run a local server outside the sandbox.
    #[arg(long)]
    pub no_sandbox: bool,
    /// The program of a local server and its arguments, after `--`.
    #[arg(last = true)]
    pub command: Vec<String>,
}

fn from_env(name: &str) -> Result<String> { std::env::var(name).map_err(|_| anyhow!("{name} is not set in your environment")) }

fn pairs(env: &[String], headers: &[String], bearer: Option<&str>) -> Result<(BTreeMap<String, String>, BTreeMap<String, String>)> {
    let mut vars = BTreeMap::new();
    for e in env {
        match e.split_once('=') {
            Some((k, v)) => vars.insert(k.to_string(), v.to_string()),
            None => vars.insert(e.clone(), from_env(e)?),
        };
    }
    let mut heads = BTreeMap::new();
    for h in headers {
        // The text is not repeated in the message: it may hold a token.
        let (k, v) = h.split_once(':').ok_or_else(|| anyhow!("a --header is written \"Name: value\""))?;
        heads.insert(k.trim().to_string(), v.trim().to_string());
    }
    if let Some(var) = bearer {
        heads.insert("Authorization".into(), format!("Bearer {}", from_env(var)?));
    }
    Ok((vars, heads))
}

pub async fn run(ctx: &Ctx, c: &Client, cmd: McpServersCmd) -> Result<i32> {
    if !c.daemon_build().is_some_and(|b| b.provides(MCP_V1)) {
        bail!("mlcd is too old for MCP servers: update Malachite, or restart mlcd so it runs the current build (`mlc daemon --restart`)");
    }
    let mut shown = None;
    let request = match cmd {
        McpServersCmd::Ls => Request::McpServers,
        McpServersCmd::Add(a) => {
            let transport = match (a.url, a.command.split_first()) {
                (Some(url), None) => McpTransport::Http { url },
                (None, Some((command, args))) => McpTransport::Stdio { command: command.clone(), args: args.to_vec() },
                _ => bail!("give either --url <address> or a command after `--`"),
            };
            let (env, headers) = pairs(&a.env, &a.headers, a.bearer_env.as_deref())?;
            let mut projects = Vec::new();
            for p in &a.projects {
                projects.push(resolve_category(c, p).await?.id);
            }
            shown = Some(a.name.clone());
            Request::McpAdd { server: McpServer { name: a.name, transport, env, headers, projects, enabled: true, trust: a.trust, sandbox: !a.no_sandbox } }
        }
        McpServersCmd::Rm { name } => Request::McpRemove { name },
        McpServersCmd::Enable { name } => Request::McpSet { name, enabled: Some(true), trust: None },
        McpServersCmd::Disable { name } => Request::McpSet { name, enabled: Some(false), trust: None },
        McpServersCmd::Trust { name } => Request::McpSet { name, enabled: None, trust: Some(true) },
        McpServersCmd::Untrust { name } => Request::McpSet { name, enabled: None, trust: Some(false) },
        McpServersCmd::Restart { name } => {
            shown = Some(name.clone());
            Request::McpRestart { name }
        }
    };
    let servers = match c.call(request).await? {
        Response::McpServers(s) => s,
        other => return Err(unexpected(&other)),
    };
    if ctx.json {
        out_json(&servers);
    } else {
        render(&servers);
    }
    // A server that was just added or restarted and did not connect is a failure of the command.
    let failed = shown.and_then(|n| servers.iter().find(|s| s.name == n)).is_some_and(|s| matches!(s.state, McpState::Failed { .. }));
    Ok(i32::from(failed))
}

fn render(servers: &[McpServerStatus]) {
    if servers.is_empty() {
        outln("No MCP servers. Add one with `mlc mcp-servers add <name> -- <command>` or `--url <address>`.");
    }
    for s in servers {
        let state = match &s.state {
            McpState::Off => dim("off"),
            McpState::Connecting => yellow("connecting"),
            McpState::Ready => green(&format!("ready, {} tools", s.tools.len())),
            McpState::Failed { .. } => red("failed"),
        };
        let at = match &s.transport {
            McpTransport::Stdio { command, args } => std::iter::once(command).chain(args).cloned().collect::<Vec<_>>().join(" "),
            McpTransport::Http { url } => url.clone(),
        };
        let mut marks = String::new();
        if s.trust {
            marks.push_str(" · trusted");
        }
        if !s.sandbox && matches!(s.transport, McpTransport::Stdio { .. }) {
            marks.push_str(" · not sandboxed");
        }
        if !s.projects.is_empty() {
            marks.push_str(&format!(" · {} project(s)", s.projects.len()));
        }
        outln(&format!("{}  {state}{}", bold(&s.name), dim(&marks)));
        outln(&format!("  {}", dim(&at)));
        if let McpState::Failed { error } = &s.state {
            for line in error.lines() {
                outln(&format!("  {line}"));
            }
        }
        for t in &s.tools {
            let first = t.description.lines().next().unwrap_or("").chars().take(70).collect::<String>();
            outln(&format!("    {}{}  {}", t.name, if t.read_only { " (reads)" } else { "" }, dim(&first)));
        }
    }
}
