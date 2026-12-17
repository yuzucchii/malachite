//! Command line definition (clap derive).

use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "mlc",
    version,
    about = "Malachite: a multi-agent coding harness (command line client for mlcd)",
    after_help = "Rooms: project/#channel, project/forum/<post title or id>, @agent, or raw ids (ch_…, th_…, ag_…).\n\
                  Projects and channels match by name (exact, case-insensitive, then unique prefix) or id."
)]
pub struct Cli {
    /// Machine-readable JSON output.
    #[arg(long, global = true)]
    pub json: bool,
    /// Daemon socket (default: $MLC_SOCKET or <data dir>/mlcd.sock).
    #[arg(long, global = true, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// Disable colours (also honours NO_COLOR).
    #[arg(long, global = true)]
    pub no_color: bool,
    /// Don't start mlcd automatically when it is not running (also MLC_NO_AUTOSTART=1).
    #[arg(long, global = true)]
    pub no_autostart: bool,
    /// Show more detail (full reasoning, token usage).
    #[arg(short, long, global = true)]
    pub verbose: bool,
    #[command(subcommand)]
    pub cmd: Cmd,
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Start mlcd in the background (or --foreground, --stop, --restart).
    Daemon(DaemonArgs),
    /// Daemon, projects, agents, permissions and sign-in at a glance.
    Status,
    /// Sign in to a provider (opens the browser for OAuth).
    Login {
        /// openai | xai | claude-code | custom:<name>
        provider: String,
        /// Print the URL instead of opening a browser.
        #[arg(long)]
        no_browser: bool,
        /// Return right after printing the URL.
        #[arg(long)]
        no_wait: bool,
        /// Store an API key instead of signing in with OAuth (for providers without
        /// subscription sign-in, e.g. xai or custom:<name>). "-" reads it from stdin; "" removes it.
        #[arg(long, value_name = "KEY")]
        api_key: Option<String>,
    },
    /// Sign out of a provider.
    Logout { provider: String },
    /// Sign-in state of every provider.
    Auth,
    /// Read or write a daemon setting (value is JSON, or a plain string).
    Setting { key: String, value: Option<String> },
    /// List models (of one provider, or all).
    Models { provider: Option<String> },
    /// Show projects with their channels, posts and agents.
    Ls { project: Option<String> },
    /// Projects (categories).
    #[command(name = "cat", visible_alias = "project")]
    Cat {
        #[command(subcommand)]
        cmd: CatCmd,
    },
    /// Text channels and forums.
    #[command(name = "ch", visible_alias = "channel")]
    Ch {
        #[command(subcommand)]
        cmd: ChCmd,
    },
    /// Forum posts.
    #[command(visible_alias = "post")]
    Thread {
        #[command(subcommand)]
        cmd: ThreadCmd,
    },
    /// Post a message to a room (the agent living there receives it).
    Send {
        room: String,
        /// Message text, words are joined with spaces ("-" reads stdin; use `--` before text starting with -).
        #[arg(required = true)]
        text: Vec<String>,
        /// Stream the agent's reply and return when it is done.
        #[arg(short, long)]
        wait: bool,
        /// Max seconds to wait with --wait.
        #[arg(long, default_value_t = 900)]
        timeout: u64,
    },
    /// Print a room's recent messages.
    Tail {
        room: String,
        /// Keep following new messages.
        #[arg(short, long)]
        follow: bool,
        /// Number of messages.
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: u32,
    },
    /// Interactive chat in a room, with streamed replies and inline permission prompts.
    Chat {
        room: String,
        /// Messages of history to show first.
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: u32,
    },
    /// Agents.
    Agent {
        #[command(subcommand)]
        cmd: AgentCmd,
    },
    /// Permission requests.
    Perm {
        #[command(subcommand)]
        cmd: PermCmd,
    },
    /// Command policy.
    Policy {
        #[command(subcommand)]
        cmd: PolicyCmd,
    },
    /// Fuzzy symbol search in a project's code index.
    Search {
        project: String,
        #[arg(required = true, trailing_var_arg = true)]
        query: Vec<String>,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: u32,
    },
    /// Regex search over a project's files.
    Grep {
        project: String,
        pattern: String,
        #[arg(short = 'n', long, default_value_t = 50)]
        limit: u32,
    },
    /// Token-budgeted repo map of a project.
    Map {
        project: String,
        #[arg(short, long, default_value_t = 2000)]
        budget: u32,
        /// Rank files relevant to this query first.
        #[arg(short, long)]
        focus: Option<String>,
    },
    /// Code index stats (or --refresh to reindex).
    Index {
        project: String,
        #[arg(long)]
        refresh: bool,
    },
    /// Malachite VCS.
    Vcs {
        #[command(subcommand)]
        cmd: VcsCmd,
    },
    /// MCP stdio server for a Claude Code agent (spawned by mlcd).
    Mcp {
        #[arg(long)]
        agent: String,
    },
}

#[derive(Args, Debug)]
pub struct DaemonArgs {
    /// Run in the foreground (exec mlcd).
    #[arg(long, conflicts_with_all = ["stop"])]
    pub foreground: bool,
    /// Stop the running daemon.
    #[arg(long, conflicts_with = "restart")]
    pub stop: bool,
    /// Stop, then start again.
    #[arg(long)]
    pub restart: bool,
}

#[derive(Subcommand, Debug)]
pub enum CatCmd {
    /// List projects.
    Ls,
    /// Create a project from a directory (imported into the VCS and indexed).
    New { name: String, path: PathBuf },
    /// Delete a project (Malachite's data only; your directory is untouched).
    Rm {
        project: String,
        #[arg(short, long)]
        yes: bool,
    },
    /// Rename a project.
    Rename { project: String, name: String },
}

#[derive(Subcommand, Debug)]
pub enum ChCmd {
    /// List channels, forum posts and agents of a project.
    Ls { project: String },
    /// Create a text channel (or a forum with --forum).
    New {
        project: String,
        name: String,
        #[arg(long)]
        forum: bool,
        #[arg(long)]
        topic: Option<String>,
    },
    /// Delete a channel (and its messages, posts and agents).
    Rm {
        channel: String,
        #[arg(short, long)]
        yes: bool,
    },
    /// Rename a channel.
    Rename { channel: String, name: String },
}

#[derive(Subcommand, Debug)]
pub enum ThreadCmd {
    /// List posts of a forum (project/forum).
    Ls { forum: String },
    /// Create a post in a forum.
    New {
        /// project/forum
        forum: String,
        title: String,
        #[arg(long = "tag")]
        tags: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum AgentCmd {
    /// Start an agent in a project.
    Spawn(Box<SpawnArgs>),
    /// List agents (of one project, or all).
    Ls {
        project: Option<String>,
        /// Include stopped agents.
        #[arg(short, long)]
        all: bool,
    },
    /// Stop an agent (by @name or id).
    Stop { agent: String },
    /// Change an agent's permission mode.
    Mode {
        agent: String,
        /// read-only | workspace-write | full-auto
        mode: String,
    },
}

#[derive(Args, Debug)]
pub struct SpawnArgs {
    pub project: String,
    /// openai | xai | claude-code | mock | custom:<name>
    #[arg(short, long)]
    pub provider: String,
    /// Model id (default: the provider's first model).
    #[arg(short, long)]
    pub model: Option<String>,
    /// Agent name (default: derived from the provider).
    #[arg(long)]
    pub name: Option<String>,
    /// First message for the agent.
    #[arg(long)]
    pub prompt: Option<String>,
    /// Extra system prompt.
    #[arg(long)]
    pub system: Option<String>,
    /// read-only | workspace-write | full-auto
    #[arg(long, default_value = "workspace-write")]
    pub mode: String,
    /// Reasoning effort: low | medium | high.
    #[arg(long)]
    pub effort: Option<String>,
    /// Live in a new post of this forum (name or project/forum).
    #[arg(long, conflicts_with = "room")]
    pub forum: Option<String>,
    /// Title of the new forum post (default: the agent name).
    #[arg(long, requires = "forum")]
    pub title: Option<String>,
    /// Live in an existing room.
    #[arg(long)]
    pub room: Option<String>,
    /// Open an interactive chat with the agent afterwards.
    #[arg(long)]
    pub chat: bool,
}

#[derive(Subcommand, Debug)]
pub enum PermCmd {
    /// List pending permission requests.
    Ls {
        project: Option<String>,
        /// Include resolved requests.
        #[arg(short, long)]
        all: bool,
    },
    /// Allow a request.
    Allow {
        id: String,
        /// once | agent | category | global
        #[arg(short, long, default_value = "once")]
        scope: String,
        /// Shorthand for --scope category.
        #[arg(long, conflicts_with = "scope")]
        always: bool,
    },
    /// Deny a request.
    Deny {
        id: String,
        #[arg(short, long)]
        reason: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum PolicyCmd {
    /// Dry-run the command policy for a command line.
    Check {
        project: String,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum VcsCmd {
    /// Changesets of a branch (default main).
    Log {
        project: String,
        #[arg(short, long)]
        branch: Option<String>,
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: u32,
    },
    /// Branches and their heads.
    Branches { project: String },
    /// Diff of a changeset (full id, unique prefix, or branch name = its head).
    Diff {
        project: String,
        rev: String,
        /// Only list changed files.
        #[arg(long)]
        stat: bool,
    },
    /// Merge a branch into another (default main).
    Merge {
        project: String,
        branch: String,
        #[arg(long)]
        into: Option<String>,
    },
    /// Export a branch as a git commit on malachite/<branch> in the project's git repo.
    Export {
        project: String,
        #[arg(short, long)]
        branch: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_common_forms() {
        let c = Cli::parse_from([
            "mlc",
            "send",
            "demo/#general",
            "hello",
            "world",
            "--wait",
            "--",
            "-x",
        ]);
        match c.cmd {
            Cmd::Send {
                room, text, wait, ..
            } => {
                assert_eq!(room, "demo/#general");
                assert_eq!(text, vec!["hello", "world", "-x"]);
                assert!(wait);
            }
            other => panic!("{other:?}"),
        }
        let c = Cli::parse_from(["mlc", "--json", "policy", "check", "demo", "rm", "-rf", "/"]);
        assert!(c.json);
        match c.cmd {
            Cmd::Policy {
                cmd: PolicyCmd::Check { project, command },
            } => {
                assert_eq!(project, "demo");
                assert_eq!(command.join(" "), "rm -rf /");
            }
            other => panic!("{other:?}"),
        }
        let c = Cli::parse_from(["mlc", "mcp", "--agent", "ag_x", "--socket", "/tmp/s"]);
        assert_eq!(c.socket.as_deref(), Some(std::path::Path::new("/tmp/s")));
        let c = Cli::parse_from([
            "mlc", "agent", "spawn", "demo", "-p", "mock", "--forum", "tasks", "--title", "t",
        ]);
        assert!(matches!(
            c.cmd,
            Cmd::Agent {
                cmd: AgentCmd::Spawn(_)
            }
        ));
        let c = Cli::parse_from(["mlc", "tail", "demo/#g", "-f", "-n", "5"]);
        assert!(matches!(
            c.cmd,
            Cmd::Tail {
                follow: true,
                limit: 5,
                ..
            }
        ));
    }
}
