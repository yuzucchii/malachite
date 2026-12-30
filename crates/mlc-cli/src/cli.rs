//! Command line definition (clap derive).

use clap::{ArgGroup, Args, Parser, Subcommand};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Parser, Debug)]
#[command(
    name = "mlc",
    version,
    about = "Malachite: a multi-agent coding harness (command line client for mlcd)",
    after_help = "Rooms: project/#channel, project/forum/<post title or id>, @agent, or raw ids (ch_…, th_…, ag_…).\n\
                  Projects and channels match by name (exact, case-insensitive, then unique prefix) or id.\n\n\
                  Every command ends on its own:\n\
                  \x20 • one-shot commands give up after 30s (exit code 124);\n\
                  \x20 • follow modes (tail -f, chat, send --wait, login waiting for the browser) leave after\n\
                  \x20   10 minutes without activity (no event shown, no line typed);\n\
                  \x20 • --for <duration> (e.g. 30s, 5m, 2h; at most 24h, no \"forever\") replaces both: the\n\
                  \x20   command then runs for at most that long in total."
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
    /// Don't ask sub-zero to start mlcd when it is not running (also MLC_NO_AUTOSTART=1).
    #[arg(long, global = true)]
    pub no_autostart: bool,
    /// Show more detail (full reasoning, token usage).
    #[arg(short, long, global = true)]
    pub verbose: bool,
    /// Run for at most this long in total (e.g. 30s, 5m, 2h; max 24h). Replaces the 30s
    /// one-shot deadline and the 10-minute idle exit of follow modes.
    #[arg(long = "for", global = true, value_name = "DURATION", value_parser = crate::lifetime::parse_for)]
    pub for_: Option<Duration>,
    #[command(subcommand)]
    pub cmd: Cmd,
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Make sure mlcd is running under sub-zero (or --stop, --restart).
    Daemon(DaemonArgs),
    /// Install, remove or inspect sub-zero, Malachite's init system (a launchd LaunchAgent, a systemd service on Linux).
    Subzero {
        #[command(subcommand)]
        cmd: SubzeroCmd,
    },
    /// Talk to sub-zero: supervised processes, budget, daemons, UI builds.
    Sz {
        #[command(subcommand)]
        cmd: SzCmd,
    },
    /// Daemon, projects, agents, permissions and sign-in at a glance.
    Status,
    /// Versions of this mlc, the running mlcd and sub-zero, and whether they fit together.
    Version,
    /// Releases: status, check, download, apply, rollback, install-local, verify, keys.
    Update {
        #[command(subcommand)]
        cmd: crate::update::UpdateCmd,
    },
    /// Google's ADK runtime for agents on hosted:google-adk: install (a person's command) and status.
    Adk {
        #[command(subcommand)]
        cmd: crate::adk::AdkCmd,
    },
    /// Sign in to a provider (opens the browser for OAuth) or to a hub (asks for an access token).
    Login {
        /// openai | xai | claude-code | custom:<name> | https://<hub>
        provider: String,
        /// Print the URL instead of opening a browser.
        #[arg(long)]
        no_browser: bool,
        /// Return right after printing the URL (otherwise wait for the sign-in, at most
        /// 10 minutes or --for).
        #[arg(long)]
        no_wait: bool,
        /// Store an API key instead of signing in with OAuth (for providers without
        /// subscription sign-in, e.g. xai or custom:<name>), or the access token for a hub.
        /// "-" reads it from stdin; "" removes it.
        #[arg(long, value_name = "KEY")]
        api_key: Option<String>,
    },
    /// Sign out of a provider or a hub.
    Logout { provider: String },
    /// Sign-in state of every provider.
    Auth,
    /// Read or write a daemon setting (value is JSON, or a plain string).
    Setting { key: String, value: Option<String> },
    /// List models (of one provider, or all).
    Models {
        provider: Option<String>,
        /// Only models whose id, name or provider contains this text.
        #[arg(long)]
        search: Option<String>,
        /// Show what each model offers: effort levels, thinking switch, capabilities (CAPS: what it reads, makes
        /// and does, by itself or through Malachite), price, intelligence, fast mode.
        #[arg(long)]
        detail: bool,
    },
    /// What a model can read, make and do, and who does each.
    ///
    /// Each capability is Native (the model or its backend does it), provided by Malachite (a tool or a helper
    /// model), Unavailable (with the fix when there is one) or Unknown (nobody says). -v adds where each fact comes
    /// from and the line an agent's prompt gets.
    #[command(visible_alias = "caps")]
    Capabilities {
        /// provider:model, e.g. claude-code:opus or openrouter:google/gemini-3.5-flash (with --agent: default the
        /// agent's own model).
        #[arg(required_unless_present = "agent", value_name = "PROVIDER:MODEL")]
        model: Option<String>,
        /// As this agent gets them (@name or id): its backend's own tools, the browser and spawning as they apply.
        #[arg(long)]
        agent: Option<String>,
    },
    /// Helper models for models that cannot see images or hear audio, and PDF text.
    ///
    /// Without a subcommand: what each is set to, what Auto picked, and what else Malachite provides (web search,
    /// pages, image making, the browser, spawning).
    Helpers {
        #[command(subcommand)]
        cmd: Option<HelpersCmd>,
    },
    /// Usage limits, spend and dollar caps: how full each subscription window is, what agents on API keys spent, and
    /// which agents wait for a limit to reset.
    ///
    /// Without a subcommand: every provider account (its windows with use and reset time, or its dollars and credits),
    /// the agents that spent something, wait or have a cap, the caps, and pause-on-warning.
    Usage {
        #[command(subcommand)]
        cmd: Option<UsageCmd>,
    },
    /// API keys per provider: list, set, choose the active one, test, import from your shell files.
    Keys {
        #[command(subcommand)]
        cmd: KeysCmd,
    },
    /// Providers Malachite can use: every OpenRouter provider, the gateway itself and the search providers.
    Providers {
        #[command(subcommand)]
        cmd: ProvidersCmd,
    },
    /// Workflows: phases (waves) of focused agents, each with one clear goal; the next phase starts when the last one is done.
    #[command(visible_alias = "wf")]
    Workflow {
        #[command(subcommand)]
        cmd: WorkflowCmd,
    },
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
    ///
    /// Exit code 3: the message is in the room, but an agent it was for did not get it (it is off, or nobody has
    /// that name). It is not handed over later.
    Send {
        room: String,
        /// Message text, words are joined with spaces ("-" reads stdin; use `--` before text starting with -).
        #[arg(required = true)]
        text: Vec<String>,
        /// Stream the agent's reply and return when it is done (gives up after 10 minutes
        /// without activity, or after --for).
        #[arg(short, long)]
        wait: bool,
    },
    /// Print a room's recent messages.
    Tail {
        room: String,
        /// Keep following new messages (until 10 minutes pass without one, or --for).
        #[arg(short, long)]
        follow: bool,
        /// Number of messages.
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: u32,
    },
    /// Interactive chat in a room, with streamed replies and inline permission prompts.
    /// Leaves after 10 minutes without activity (or after --for).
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
    /// Command policy: blocked commands and what agents are told instead, approvals ahead of time, approval timeouts.
    Policy {
        #[command(subcommand)]
        cmd: PolicyCmd,
    },
    /// Goals: what an agent keeps working toward; @chordinator nudges it each time it stops before the goal is met.
    Goal {
        #[command(subcommand)]
        cmd: crate::goal::GoalCmd,
    },
    /// Nudges: a check-in with an agent on a timetable in plain English ("every 10 minutes").
    Nudge {
        #[command(subcommand)]
        cmd: crate::nudge::NudgeCmd,
    },
    /// Watches: when something happens to an agent (idle, quiet, waiting, failed, …), nudge it or tell someone.
    Watch {
        #[command(subcommand)]
        cmd: crate::watch::WatchCmd,
    },
    /// Disk space: how much Malachite uses and what for, who holds it, and cleaning.
    Storage(crate::storage::StorageArgs),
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
    /// The MCP servers agents get tools from.
    McpServers {
        #[command(subcommand)]
        cmd: crate::mcp_servers::McpServersCmd,
    },
    /// Bring in history from another harness: `mlc import t3 <statev2.sqlite>`.
    Import {
        #[command(subcommand)]
        cmd: ImportCmd,
    },
    /// Code index stats (or --refresh to reindex).
    Index {
        project: String,
        #[arg(long)]
        refresh: bool,
    },
    Merge(crate::merge::MergeArgs),
    /// Malachite VCS.
    Vcs {
        #[command(subcommand)]
        cmd: VcsCmd,
    },
    /// Project memory: decisions, constraints and notes agents and you can search.
    Memory {
        #[command(subcommand)]
        cmd: crate::memory::MemoryCmd,
    },
    // D2 skills, cards and media (docs/specs/skills.md section 14).
    /// Skills on an agent's own shelf: add, inspect, load (permanent for that agent), plans and permission cards.
    #[command(visible_alias = "skill")]
    Skills {
        #[command(subcommand)]
        cmd: crate::skills::SkillsCmd,
    },
    /// Cards waiting for you: plans, questions and skill permission requests (the same as `skills plan|approve|deny|answer`).
    Decision {
        #[command(subcommand)]
        cmd: crate::skills::DecisionCmd,
    },
    /// Files agents put in the chat: which converters this Mac has.
    Media {
        #[command(subcommand)]
        cmd: MediaCmd,
    },
    // C3 schedules (docs/specs/agentic-ui.md Part 4).
    /// Run shell commands on a timetable and post what they print to a channel or agent.
    Schedule {
        #[command(subcommand)]
        cmd: crate::schedule::ScheduleCmd,
    },
    /// MCP stdio server for a Claude Code agent (spawned by `claude` for mlcd). Ends on
    /// stdin EOF, when its parent process exits, or when the mlcd connection closes.
    Mcp {
        #[arg(long)]
        agent: String,
    },
}

#[derive(Args, Debug)]
pub struct DaemonArgs {
    /// Debugging only: exec mlcd in the foreground. Needs --unsupervised (or MLC_SUBZERO=inproc).
    #[arg(long, conflicts_with_all = ["stop", "restart"])]
    pub foreground: bool,
    /// With --foreground: run mlcd outside sub-zero (no budgets, timeouts or orphan reaping).
    #[arg(long, requires = "foreground")]
    pub unsupervised: bool,
    /// Stop mlcd and disable its sub-zero daemon until the next `mlc daemon`.
    #[arg(long, conflicts_with = "restart")]
    pub stop: bool,
    /// Ask sub-zero to restart mlcd.
    #[arg(long)]
    pub restart: bool,
}

#[derive(Subcommand, Debug)]
pub enum SubzeroCmd {
    /// Install the LaunchAgent (~/Library/LaunchAgents/dev.malachite.subzero.plist), on Linux the systemd service, and start sub-zero.
    Install {
        /// Don't ask for confirmation.
        #[arg(short, long)]
        yes: bool,
    },
    /// Stop sub-zero (and everything it supervises) and remove the LaunchAgent or systemd service.
    Uninstall {
        /// Don't ask for confirmation.
        #[arg(short, long)]
        yes: bool,
    },
    /// Is the LaunchAgent or systemd service installed and sub-zero answering?
    Status,
}

#[derive(Subcommand, Debug)]
pub enum KeysCmd {
    /// Keys of every provider that has one (or of one provider). Values are never shown, only their last four characters.
    Ls { provider: Option<String> },
    /// Store a key for a provider. "-" reads it from stdin (so it stays out of your shell history).
    Set {
        provider: String,
        key: String,
        /// A name for this key ("work"); the first key of a provider is called "default".
        #[arg(long)]
        label: Option<String>,
        /// Replace this slot instead of adding one.
        #[arg(long)]
        slot: Option<String>,
        /// Make it the active key.
        #[arg(long)]
        activate: bool,
    },
    /// Delete a stored key.
    Rm { provider: String, slot: String },
    /// Choose which key requests to a provider use.
    Use { provider: String, slot: String },
    /// Ask the provider whether a key works (OpenRouter also reports credit).
    Test { provider: String, slot: Option<String> },
    /// Copy keys found in the environment and in your shell files (~/.zshrc, ~/.zprofile, ...) into Malachite.
    Import {
        /// Only these variables (OPEN_ROUTER_API_KEY, ...); none: every key found.
        vars: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum HelpersCmd {
    /// The model that describes images for models that cannot see them.
    Vision {
        /// auto (the cheapest signed-in model that sees images, Google Flash first) | off | provider:model.
        choice: String,
    },
    /// The model that transcribes audio for models that cannot hear it.
    Audio {
        /// auto (the cheapest signed-in model that hears audio, Google Flash first) | off | provider:model.
        choice: String,
    },
    /// Text extracted from PDFs and documents (macOS PDFKit, textutil) for models that cannot read them.
    PdfText {
        /// on | off.
        state: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum UsageCmd {
    /// Continue now: an agent waiting for a limit to reset or stopped at its cap, or every agent waiting on a provider.
    ///
    /// Without an agent or --provider: whatever waits, when that is one agent or one provider's agents. A provider that
    /// still refuses puts the agent back to waiting.
    Resume(HoldTarget),
    /// Stop waiting without continuing: the messages sent meanwhile stay in the room but are not delivered.
    Cancel(HoldTarget),
    /// Dollar caps for agents on API keys. Without a subcommand: the caps that are set.
    Cap {
        #[command(subcommand)]
        cmd: Option<CapCmd>,
    },
    /// Ask the providers that can be asked for fresh numbers now (OpenRouter's credits); the rest report with each
    /// turn.
    Refresh {
        /// Only this provider (claude-code, openai, openrouter, ...).
        provider: Option<String>,
    },
    /// Pause subscription agents when a window nears its limit, until it resets (off unless you turn it on).
    /// Without a subcommand: whether it is on.
    Pause {
        #[command(subcommand)]
        cmd: Option<PauseCmd>,
    },
}

/// Which hold `mlc usage resume|cancel` ends.
#[derive(Args, Debug)]
pub struct HoldTarget {
    /// The agent (@name or id).
    #[arg(conflicts_with = "provider")]
    pub agent: Option<String>,
    /// Every agent waiting on this provider's account (claude-code, openai, openrouter, ...).
    #[arg(long, value_name = "PROVIDER")]
    pub provider: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum CapCmd {
    /// Set a cap in dollars, or remove it with `none`: mlc usage cap set --agent @coder 5.
    ///
    /// An agent that reaches its cap stops with a notice saying why; raise the cap and `mlc usage resume` continues
    /// it. Agents on a subscription (Claude Code, the ChatGPT sign-in) spend no dollars and never reach one.
    Set(CapSetArgs),
}

#[derive(Args, Debug)]
#[command(group(ArgGroup::new("scope").required(true).args(["default", "agent", "swarm"])))]
pub struct CapSetArgs {
    /// The cap of every agent on an API key that has none of its own.
    #[arg(long)]
    pub default: bool,
    /// One agent's own cap (@name or id).
    #[arg(long, value_name = "AGENT")]
    pub agent: Option<String>,
    /// One cap for an agent and every agent it spawned, together (@name or id of any of them).
    #[arg(long, value_name = "AGENT")]
    pub swarm: Option<String>,
    /// Dollars (5, 12.50, 1,000) or none. Quote a leading $ ('$5'): the shell reads $5 as a variable.
    #[arg(allow_hyphen_values = true, value_name = "DOLLARS|none")]
    pub amount: String,
}

#[derive(Subcommand, Debug)]
pub enum PauseCmd {
    /// Pause at the provider's own warning, or at --at percent of a window.
    On {
        /// Pause when a window is this full (1-100) instead of at the provider's warning.
        #[arg(long, value_name = "PERCENT", value_parser = clap::value_parser!(u8).range(1..=100))]
        at: Option<u8>,
    },
    /// Keep working up to the limit.
    Off,
}

#[derive(Subcommand, Debug)]
pub enum WorkflowCmd {
    /// Start a workflow from a JSON file ("-" reads stdin): phases of tasks, one agent per task, each with a goal,
    /// a complete instruction and an acceptance line. A vague spec is refused with what to fix. An agent on Pragma
    /// runs it: the work is merged into its branch and the report arrives in its room.
    Start {
        file: String,
        /// The project (default: the agent's, else the one the current directory belongs to).
        project: Option<String>,
        /// The agent on Pragma that runs it, @name or id (default: the only one of the project).
        #[arg(long)]
        agent: Option<String>,
    },
    /// Workflows with their phase and progress (of one project, or all).
    Ls { project: Option<String> },
    /// One workflow: what waits for you, why it pauses or runs fewer agents, its phases and tasks, what reviews found.
    Show {
        id: String,
        /// Every agent of a long list, and the agents that checked each task.
        #[arg(long)]
        all: bool,
    },
    /// Hold a workflow: every agent stops where it is, nothing new starts, nothing is lost.
    Pause { id: String },
    /// Let a paused workflow go on where it stopped.
    Resume { id: String },
    /// Change how many agents run at once, or what the workflow may cost before it pauses.
    #[command(group(clap::ArgGroup::new("limit").required(true).multiple(true).args(["at_once", "budget"])))]
    Limit {
        id: String,
        /// Agents at once, at most. Lowered while more work: they finish their turn, then those above it wait, with their
        /// conversation kept, and go on as places get free.
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u8).range(1..))]
        at_once: Option<u8>,
        /// Dollars it may cost on API keys ("50", "$12.50"), or "none".
        #[arg(long, value_name = "USD|none")]
        budget: Option<String>,
    },
    /// Say what becomes of a task that failed: `retry` with a fresh agent, `accept` its work as it is, or `skip` it.
    Decide {
        id: String,
        /// The task, as `mlc workflow show` names it.
        task: String,
        #[arg(value_parser = ["retry", "accept", "skip"])]
        answer: String,
        /// What the next agent has to know, or why.
        #[arg(long, default_value = "")]
        note: String,
        /// With `retry`: the effort of the next agent.
        #[arg(long)]
        effort: Option<String>,
    },
    /// Stop a running workflow: running agents are cancelled and later phases never start.
    Cancel { id: String },
}

#[derive(Subcommand, Debug)]
pub enum ProvidersCmd {
    /// Providers with how they are reached (own key, through OpenRouter, sign-in) and whether a key is set.
    Ls {
        /// Include providers that only make images, audio or video.
        #[arg(long)]
        all: bool,
        /// Only providers whose name or slug contains this text.
        search: Option<String>,
    },
    /// One provider: links, key variable names, models, routing.
    Show { provider: String },
    /// Fetch OpenRouter's provider and model lists now.
    Refresh,
    /// Set one provider setting: `base_url` for any provider; `project`, `location`, `fallback_location` for
    /// google-cloud (the Google sign-in). Example: `mlc providers set google-cloud project my-project`.
    Set {
        provider: String,
        /// base_url | project | location | fallback_location.
        key: String,
        /// The new value. Leave it out and pass --clear to go back to the default.
        value: Option<String>,
        /// Remove the setting (the default applies again).
        #[arg(long, conflicts_with = "value")]
        clear: bool,
    },
    /// Turn the Vertex AI API on in the signed-in project with your own Google sign-in (the fix for "the Vertex AI
    /// API is off"). Only google-cloud (and google-adk, which uses it). For a person: refused inside an agent.
    #[command(name = "enable-api")]
    EnableApi {
        provider: String,
        /// Don't ask for confirmation.
        #[arg(long, short = 'y')]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum SzCmd {
    /// sub-zero itself: version, run, supervised process counts.
    Status,
    /// Supervised processes (overdue and unbounded ones are highlighted).
    Ps {
        /// Only this owner: mlcd | ui | cli | subzero | daemon:<name> | agent:<id> | ag_<id> | other:<name>.
        #[arg(long)]
        owner: Option<String>,
        /// Only processes that need a decision (overdue, past their deadline, or unbounded).
        #[arg(short, long)]
        attention: bool,
    },
    /// Resource budget and per-owner usage.
    Budget,
    /// Terminate a supervised process group (TERM, then KILL).
    Kill { pid: u32 },
    /// Push a supervised process's deadline out.
    Extend {
        pid: u32,
        /// How much longer, e.g. 90s, 10m, 1h30m.
        #[arg(long, default_value = "10m", value_parser = parse_duration_ms)]
        by: u64,
    },
    /// Acknowledge an overdue or unbounded process so it stops being flagged.
    Ack { pid: u32 },
    /// Bash daemons ($MLC_HOME/daemons/*.bash).
    Daemons,
    /// Enable (and start) a daemon.
    Enable { name: String },
    /// Disable (and stop) a daemon.
    Disable { name: String },
    /// Restart a daemon.
    Restart { name: String },
    /// Write daemons/<name>.bash running this process's command line (not enabled).
    Promote { pid: u32, name: String },
    /// Desktop UI builds (hot swap and rollback).
    Ui {
        #[command(subcommand)]
        cmd: SzUiCmd,
    },
}

#[derive(Subcommand, Debug)]
pub enum SzUiCmd {
    /// List staged UI builds.
    Builds,
    /// Make a build current and restart the UI (rolls back automatically on a crash within 30 s).
    Apply { id: String },
    /// Switch back to the previous build.
    Rollback,
}

/// `90`, `90s`, `10m`, `2h`, `1h30m`, `500ms` → milliseconds. A bare number is seconds.
pub fn parse_duration_ms(s: &str) -> Result<u64, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty duration".into());
    }
    if let Ok(n) = s.parse::<u64>() {
        return n
            .checked_mul(1000)
            .ok_or_else(|| "duration too large".into());
    }
    let mut total: u64 = 0;
    let mut rest = s;
    while !rest.is_empty() {
        let digits = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if digits == 0 {
            return Err(format!("invalid duration `{s}` (use e.g. 90s, 10m, 1h30m)"));
        }
        let n: u64 = rest[..digits]
            .parse()
            .map_err(|_| format!("invalid duration `{s}`"))?;
        rest = &rest[digits..];
        let unit_len = rest
            .find(|c: char| c.is_ascii_digit())
            .unwrap_or(rest.len());
        let mult = match &rest[..unit_len] {
            "ms" => 1,
            "s" => 1000,
            "m" => 60_000,
            "h" => 3_600_000,
            "d" => 86_400_000,
            _ => return Err(format!("invalid duration `{s}` (units: ms, s, m, h, d)")),
        };
        rest = &rest[unit_len..];
        total = n
            .checked_mul(mult)
            .and_then(|v| total.checked_add(v))
            .ok_or_else(|| "duration too large".to_string())?;
    }
    Ok(total)
}

#[derive(Subcommand, Debug)]
pub enum CatCmd {
    /// List projects.
    Ls,
    /// Create a project from a directory (imported into the VCS and indexed).
    New { name: String, path: PathBuf },
    /// Get a project from a hub into a new directory, which is a git repository, too.
    Clone {
        /// https://<hub>/<owner>/<project>, or a page of it.
        url: String,
        /// A new or empty directory (default: one here with the project's name).
        directory: Option<PathBuf>,
    },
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
    /// Choose a text channel's icon and the icon's color, by name (`--list` shows them).
    /// A name left out keeps what the channel has; `default` brings back the `#` / no color.
    Icon {
        /// project/#channel
        #[arg(required_unless_present = "list")]
        channel: Option<String>,
        /// Icon name, e.g. `rocket-launch`.
        icon: Option<String>,
        /// Color name, e.g. `teal`.
        #[arg(long)]
        color: Option<String>,
        /// Back to the `#` icon with no color.
        #[arg(long, conflicts_with_all = ["icon", "color"])]
        reset: bool,
        /// List the icon and color names (needs no daemon).
        #[arg(long, conflicts_with_all = ["channel", "icon", "color", "reset"])]
        list: bool,
    },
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
pub enum MediaCmd {
    /// Which of ImageMagick, sips and ffmpeg are installed (agents convert files with them).
    Tools,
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
    /// Take an agent offline (by @name or id), even when busy; same as
    /// `agent off --confirm`.
    Stop { agent: String },
    // ── persistent agents (docs/specs/agentic-ui.md, Part 1) ──
    /// Bring an agent online (start it if offline, retry it after an error).
    /// Beyond the online limit (setting agents.max_online) the least recently
    /// active idle agent is turned off.
    On { agent: String },
    /// Take an agent offline; its work, branch and history stay.
    Off {
        agent: String,
        /// Also when it is busy (its current turn is cancelled).
        #[arg(long)]
        confirm: bool,
    },
    /// Every agent (of one project, or all) with its state and current task.
    Status { project: Option<String> },
    /// Change an agent's permission mode.
    Mode {
        agent: String,
        /// read-only | workspace-write | full-auto
        mode: String,
    },
    /// Change how an agent runs: model, effort, thinking, fast mode, guardrails, compaction, key, spawning.
    Set(Box<AgentSetArgs>),
    /// Let an agent go: it stops, its room, history and branch stay, and it is not started again until rehired.
    Fire {
        agent: String,
        #[arg(short, long)]
        reason: Option<String>,
    },
    /// Take a fired agent back.
    Rehire { agent: String },
    /// Summarize an agent's earlier conversation now (the conversation itself is never deleted).
    Summarize { agent: String },
}

#[derive(Args, Debug)]
pub struct AgentSetArgs {
    /// @name or id.
    pub agent: String,
    /// provider:model, e.g. z-ai:glm-5.2 or openrouter:deepseek/deepseek-v4.1-flash.
    #[arg(long)]
    pub model: Option<String>,
    /// none | on | minimal | low | medium | high | xhigh | max, as the model offers (see `mlc models --detail`); "default" clears it.
    /// pragma: the agent plans in phases and starts a swarm of agents for each one; uses much more.
    #[arg(long)]
    pub effort: Option<String>,
    /// on | off | default.
    #[arg(long)]
    pub thinking: Option<String>,
    /// Fast mode: on | off | default.
    #[arg(long)]
    pub fast: Option<String>,
    /// basic | moderate | high | default.
    #[arg(long)]
    pub guardrails: Option<String>,
    /// Automatic summaries of the earlier conversation: on | off | default.
    #[arg(long)]
    pub summaries: Option<String>,
    /// Summarize when the prompt reaches this percentage of the window (10-95).
    #[arg(long, value_name = "PERCENT")]
    pub summarize_at: Option<u8>,
    /// Key slot of the agent's provider to use ("default" clears the pin).
    #[arg(long)]
    pub key: Option<String>,
    /// May this agent spawn agents: on | off | default.
    #[arg(long)]
    pub spawn: Option<String>,
    /// The agent's soul: a short text of your own that shapes its personality. "-" reads it from stdin
    /// (a long soul stays out of shell history); "" or "none" clears it.
    #[arg(long, allow_hyphen_values = true)]
    pub soul: Option<String>,
}

#[derive(Args, Debug)]
pub struct SpawnArgs {
    pub project: String,
    /// openai | xai | claude-code | openrouter | <provider with a key, e.g. deepseek> | custom:<name> | mock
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
    /// Reasoning effort: low | medium | high | xhigh | max, as the model offers, or pragma (the agent runs swarms of
    /// agents in phases; uses much more).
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
    /// Open an interactive chat with the agent afterwards (follow mode: 10 minutes idle, or --for).
    #[arg(long)]
    pub chat: bool,
    /// The agent's soul: a short text of your own that shapes its personality ("-" reads stdin). There is no default.
    #[arg(long, allow_hyphen_values = true)]
    pub soul: Option<String>,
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
    /// The commands agents can't run, and what each agent is told to do instead.
    Blocks,
    /// Stop agents from running a command (a program name, or a pattern like "git push --force*").
    Block {
        #[arg(required = true, num_args = 1.., value_name = "COMMAND")]
        pattern: Vec<String>,
        /// What agents are told to do instead.
        #[arg(long)]
        instead: Option<String>,
    },
    /// Let agents run a command again (critical ones, like rm or sudo, can't be unblocked).
    Unblock { name: String },
    /// Change what agents are told when they try a blocked command.
    Instead {
        name: String,
        #[arg(required = true, num_args = 1.., value_name = "TEXT")]
        text: Vec<String>,
    },
    /// Put a blocked command back to its built-in setting (or remove your own block).
    Reset { name: String },
    /// Commands agents may run without asking: list, add, revoke.
    Approvals {
        #[command(subcommand)]
        cmd: ApprovalsCmd,
    },
    /// How long a prompt waits for you before the harness takes its recommended option.
    #[command(after_help = "\
Without a value: the current timeouts. Examples:
  mlc policy timeout 30 minutes              every prompt
  mlc policy timeout 2 hours --kind plan     plans only
  mlc policy timeout none                    wait for you (the default)
  mlc policy timeout default --kind question questions follow the general timeout
The shortest timeout is 5 minutes. Skill permission requests and merges never time out.")]
    Timeout {
        /// A length of time ("30 minutes", "1 hour"), "none", or (with --kind) "default".
        #[arg(num_args = 0.., value_name = "DURATION")]
        value: Vec<String>,
        /// Set it for one kind of prompt only.
        #[arg(long, value_enum)]
        kind: Option<PromptKind>,
    },
    /// Approve an agent's plans ahead of time: ask (the default), next (the next one only) or always.
    Plans {
        agent: String,
        #[arg(value_parser = ["ask", "next", "always"])]
        mode: Option<String>,
    },
}

/// `mlc policy approvals …`.
#[derive(Subcommand, Debug)]
pub enum ApprovalsCmd {
    /// What agents may run without asking, numbered.
    #[command(alias = "list")]
    Ls,
    /// Approve a command ahead of time, for a project, one agent, or everywhere.
    #[command(group(ArgGroup::new("where").required(true).args(["project", "agent", "everywhere"])))]
    Add {
        #[arg(required = true, num_args = 1.., value_name = "COMMAND")]
        command: Vec<String>,
        #[arg(long)]
        project: Option<String>,
        /// @name or id.
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        everywhere: bool,
    },
    /// Take an approval back: its number from `ls`, or the command.
    #[command(alias = "rm")]
    Revoke {
        #[arg(required = true, num_args = 1.., value_name = "NUMBER|COMMAND")]
        which: Vec<String>,
    },
}

/// The kinds of prompt with their own timeout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum PromptKind {
    Command,
    Plan,
    Question,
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
    /// Merge a branch into another (default main). `mlc merge <branch>` does the same and helps with conflicts.
    Merge {
        project: String,
        branch: String,
        #[arg(long)]
        into: Option<String>,
    },
    /// Bring main and your git branch to the same state now, and say where they stand.
    ///
    /// It happens by itself, a moment after one of them moved: what lands on main goes into your git branch, and what
    /// you commit with git comes to main.
    Sync {
        /// The project (default: the one the current directory belongs to).
        project: Option<String>,
        /// This git branch goes with main from now on (default: the one the project began with).
        #[arg(long, value_name = "NAME")]
        branch: Option<String>,
        /// Keep them apart from now on. `mlc vcs sync` turns it on again.
        #[arg(long, conflicts_with = "branch")]
        off: bool,
    },

    // ── a project on a hub (crate::hub) ──
    /// The project on a hub that this one belongs to: `push` and `pull` talk to it.
    Remote {
        project: String,
        /// From now on this one: https://<hub>/<owner>/<project>. "" is none.
        url: Option<String>,
    },
    /// Bring a branch to the hub, signed if the setting vcs.signing_key is set.
    Push {
        /// The project (default: the one the current directory belongs to).
        project: Option<String>,
        #[arg(short, long, default_value = "main")]
        branch: String,
        /// Drop what only the hub has.
        #[arg(long)]
        force: bool,
    },
    /// Get a branch from the hub and merge it into yours. Conflicts wait for you, see `mlc merge`.
    Pull {
        /// The project (default: the one the current directory belongs to).
        project: Option<String>,
        #[arg(short, long, default_value = "main")]
        branch: String,
        /// Drop what only yours has, instead of merging.
        #[arg(long)]
        force: bool,
    },
    /// Export a branch as a git commit on malachite/<branch> in the project's git repo.
    Export {
        project: String,
        #[arg(short, long)]
        branch: Option<String>,
    },
    /// Undo the last change on a branch (default main). Repeat to go further back.
    Undo {
        project: String,
        /// Branch to undo on (default main).
        branch: Option<String>,
        /// Undo this change instead of the last one, also when more came since (its id, from `mlc vcs log`).
        #[arg(long, value_name = "ID")]
        change: Option<String>,
    },
    /// Branches deleted recently enough to be recovered.
    Deleted { project: String },
    /// Bring back a deleted branch as it was when it was deleted (see `mlc vcs deleted`).
    Recover { project: String, branch: String },

    // ── your own changes in the project folder (crate::vcs) ──
    /// What a commit would contain: the files of the project folder that differ from what you last committed.
    Status {
        /// The project (default: the one the current directory belongs to).
        project: Option<String>,
        /// The branch a commit would go on (default main).
        #[arg(short, long)]
        branch: Option<String>,
    },
    /// Commit your own changes in the project folder: mlc vcs commit -m "what you changed".
    ///
    /// Only what you changed is committed. Whatever agents merged into the branch meanwhile is kept, and a file you
    /// both changed waits for your decision instead of being overwritten (see `mlc merge`). Without
    /// paths every change is committed; `mlc vcs status` lists them first.
    Commit {
        /// What you changed. Repeat for a longer message (each -m is a paragraph). Nothing is ever opened to
        /// write it for you.
        #[arg(short, long, allow_hyphen_values = true, value_name = "MESSAGE")]
        message: Vec<String>,
        /// The branch to commit onto (default main).
        #[arg(short, long)]
        branch: Option<String>,
        /// Commit every change (what happens anyway without paths).
        #[arg(short, long, conflicts_with = "paths")]
        all: bool,
        /// The project (default: the one the current directory belongs to).
        project: Option<String>,
        /// Commit only these files or folders (relative to where you are, or absolute).
        paths: Vec<String>,
    },

    // ── merges waiting for decisions (docs/VCS_FINGERPRINT_PLAN.md §6) ──
    /// Merges waiting for a decision, one line per file and version. `mlc merge` shows and settles them conflict by
    /// conflict.
    Conflicts {
        project: String,
        /// Only this merge (its id or a unique prefix).
        #[arg(long)]
        merge: Option<String>,
    },
    /// Choose the version of a file a waiting merge keeps. Easier: `mlc merge <branch>`.
    Pick {
        project: String,
        file: String,
        /// `target`, `incoming`, `ancestor`, a change id (unique prefix),
        /// `combined` (with --from) or `none` to take the decision back.
        version: String,
        /// Why this version (one line; shown to everyone).
        #[arg(long, default_value = "")]
        why: String,
        /// With `combined`: a local file holding the combined contents.
        #[arg(long)]
        from: Option<PathBuf>,
        #[arg(long)]
        merge: Option<String>,
    },
    /// Print one version of a file in a waiting merge (default: the chosen one). `mlc merge <branch>` shows both sides.
    Show {
        project: String,
        file: String,
        /// `chosen`, `target`, `incoming`, `ancestor` or a change id.
        #[arg(default_value = "chosen")]
        version: String,
        #[arg(long)]
        merge: Option<String>,
    },
    /// Land a merge once every file has a decision. The same: `mlc merge <branch> --continue`.
    Finish {
        project: String,
        #[arg(long)]
        merge: Option<String>,
    },
    /// Abandon a waiting merge; its target stays as it is. The same: `mlc merge <branch> --abort`.
    Abort {
        project: String,
        #[arg(long)]
        merge: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn durations() {
        assert_eq!(parse_duration_ms("90"), Ok(90_000));
        assert_eq!(parse_duration_ms("90s"), Ok(90_000));
        assert_eq!(parse_duration_ms("10m"), Ok(600_000));
        assert_eq!(parse_duration_ms("1h30m"), Ok(5_400_000));
        assert_eq!(parse_duration_ms("250ms"), Ok(250));
        assert!(parse_duration_ms("").is_err());
        assert!(parse_duration_ms("m").is_err());
        assert!(parse_duration_ms("5x").is_err());
    }

    #[test]
    fn cli_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn capabilities_and_helpers() {
        let c = Cli::parse_from(["mlc", "caps", "claude-code:opus"]);
        assert!(matches!(c.cmd, Cmd::Capabilities { model: Some(ref m), agent: None } if m == "claude-code:opus"));
        let c = Cli::parse_from(["mlc", "capabilities", "--agent", "@coder"]);
        assert!(matches!(c.cmd, Cmd::Capabilities { model: None, agent: Some(ref a) } if a == "@coder"));
        assert!(Cli::try_parse_from(["mlc", "capabilities"]).is_err(), "a model or an agent");
        assert!(matches!(Cli::parse_from(["mlc", "helpers"]).cmd, Cmd::Helpers { cmd: None }));
        let c = Cli::parse_from(["mlc", "helpers", "vision", "hosted:google-vertex:gemini-3.5-flash"]);
        assert!(matches!(c.cmd, Cmd::Helpers { cmd: Some(HelpersCmd::Vision { ref choice }) } if choice == "hosted:google-vertex:gemini-3.5-flash"));
        let c = Cli::parse_from(["mlc", "helpers", "pdf-text", "off"]);
        assert!(matches!(c.cmd, Cmd::Helpers { cmd: Some(HelpersCmd::PdfText { ref state }) } if state == "off"));
        assert!(Cli::try_parse_from(["mlc", "helpers", "audio"]).is_err(), "a choice is needed");
    }

    #[test]
    fn hub_commands() {
        let c = Cli::parse_from(["mlc", "vcs", "push"]);
        assert!(matches!(c.cmd, Cmd::Vcs { cmd: VcsCmd::Push { project: None, ref branch, force: false } } if branch == "main"));
        let c = Cli::parse_from(["mlc", "vcs", "remote", "demo", ""]);
        assert!(matches!(c.cmd, Cmd::Vcs { cmd: VcsCmd::Remote { url: Some(ref url), .. } } if url.is_empty()), "that takes it off its hub");
    }

    #[test]
    fn usage_commands() {
        assert!(matches!(Cli::parse_from(["mlc", "usage"]).cmd, Cmd::Usage { cmd: None }));
        let c = Cli::parse_from(["mlc", "usage", "resume", "@coder"]);
        assert!(matches!(c.cmd, Cmd::Usage { cmd: Some(UsageCmd::Resume(HoldTarget { agent: Some(ref a), provider: None })) } if a == "@coder"));
        let c = Cli::parse_from(["mlc", "usage", "cancel", "--provider", "claude-code"]);
        assert!(matches!(c.cmd, Cmd::Usage { cmd: Some(UsageCmd::Cancel(HoldTarget { agent: None, provider: Some(ref p) })) } if p == "claude-code"));
        assert!(matches!(Cli::parse_from(["mlc", "usage", "resume"]).cmd, Cmd::Usage { cmd: Some(UsageCmd::Resume(HoldTarget { agent: None, provider: None })) }));
        assert!(Cli::try_parse_from(["mlc", "usage", "resume", "@coder", "--provider", "openai"]).is_err(), "one or the other");

        let c = Cli::parse_from(["mlc", "usage", "cap", "set", "--agent", "@coder", "5"]);
        assert!(matches!(c.cmd, Cmd::Usage { cmd: Some(UsageCmd::Cap { cmd: Some(CapCmd::Set(ref a)) }) } if a.agent.as_deref() == Some("@coder") && a.amount == "5" && !a.default));
        let c = Cli::parse_from(["mlc", "usage", "cap", "set", "--default", "none"]);
        assert!(matches!(c.cmd, Cmd::Usage { cmd: Some(UsageCmd::Cap { cmd: Some(CapCmd::Set(ref a)) }) } if a.default && a.amount == "none"));
        let c = Cli::parse_from(["mlc", "usage", "cap", "set", "--swarm", "lead", "-5"]);
        assert!(matches!(c.cmd, Cmd::Usage { cmd: Some(UsageCmd::Cap { cmd: Some(CapCmd::Set(ref a)) }) } if a.amount == "-5"), "a negative amount reaches the check that explains it");
        assert!(Cli::try_parse_from(["mlc", "usage", "cap", "set", "5"]).is_err(), "a scope is needed");
        assert!(Cli::try_parse_from(["mlc", "usage", "cap", "set", "--default", "--agent", "a", "5"]).is_err(), "only one scope");
        assert!(Cli::try_parse_from(["mlc", "usage", "cap", "set", "--default"]).is_err(), "an amount is needed");
        assert!(matches!(Cli::parse_from(["mlc", "usage", "cap"]).cmd, Cmd::Usage { cmd: Some(UsageCmd::Cap { cmd: None }) }));

        let c = Cli::parse_from(["mlc", "usage", "refresh", "openrouter"]);
        assert!(matches!(c.cmd, Cmd::Usage { cmd: Some(UsageCmd::Refresh { provider: Some(ref p) }) } if p == "openrouter"));
        assert!(matches!(Cli::parse_from(["mlc", "usage", "pause", "on", "--at", "90"]).cmd, Cmd::Usage { cmd: Some(UsageCmd::Pause { cmd: Some(PauseCmd::On { at: Some(90) }) }) }));
        assert!(matches!(Cli::parse_from(["mlc", "usage", "pause", "off"]).cmd, Cmd::Usage { cmd: Some(UsageCmd::Pause { cmd: Some(PauseCmd::Off) }) }));
        for bad in ["0", "101", "ninety"] {
            assert!(Cli::try_parse_from(["mlc", "usage", "pause", "on", "--at", bad]).is_err(), "{bad}");
        }
        assert!(Cli::try_parse_from(["mlc", "usage", "pause", "off", "--at", "90"]).is_err(), "--at goes with on");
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
        let c = Cli::parse_from(["mlc", "sz", "extend", "42", "--by", "1h30m"]);
        assert!(matches!(
            c.cmd,
            Cmd::Sz {
                cmd: SzCmd::Extend {
                    pid: 42,
                    by: 5_400_000
                }
            }
        ));
        let c = Cli::parse_from(["mlc", "sz", "ps", "--owner", "mlcd", "-a"]);
        assert!(matches!(
            c.cmd,
            Cmd::Sz {
                cmd: SzCmd::Ps {
                    attention: true,
                    ..
                }
            }
        ));
        assert!(Cli::try_parse_from(["mlc", "daemon", "--unsupervised"]).is_err());
        assert!(Cli::try_parse_from(["mlc", "daemon", "--foreground", "--unsupervised"]).is_ok());
        let c = Cli::parse_from(["mlc", "tail", "demo/#g", "-f", "--for", "2h"]);
        assert_eq!(c.for_, Some(Duration::from_secs(7200)));
        let c = Cli::parse_from(["mlc", "--for", "30s", "chat", "demo/#g"]);
        assert_eq!(c.for_, Some(Duration::from_secs(30)));
        assert!(Cli::try_parse_from(["mlc", "tail", "r", "-f", "--for", "forever"]).is_err());
        assert!(Cli::try_parse_from(["mlc", "tail", "r", "-f", "--for", "25h"]).is_err());
        assert!(Cli::try_parse_from(["mlc", "send", "r", "x", "--timeout", "5"]).is_err());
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

#[derive(Subcommand, Debug)]
pub enum ImportCmd {
    /// Copy T3 Code's projects, threads and turns into a #t3 forum per project (its database is only read).
    #[command(after_help = "Run it with --dry-run first. A second run skips the threads it already imported.\n\
                            Example (T3 on Windows, mlcd on Linux):\n\
                            \x20 mlc import t3 /t3/statev2.sqlite --map 'D:\\projects=/projects' --create-projects --for 2h")]
    T3 {
        /// T3's database (`statev2.sqlite`), at a path mlcd can open.
        db: PathBuf,
        /// Rewrite the start of T3's project roots, e.g. 'D:\projects=/projects' (repeatable).
        #[arg(long = "map", value_name = "FROM=TO", value_parser = mlc_protocol::history::PathMap::parse)]
        map: Vec<mlc_protocol::history::PathMap>,
        /// Create a project for a T3 root that exists here and no project has yet.
        #[arg(long)]
        create_projects: bool,
        /// Only this T3 project, by title (repeatable).
        #[arg(long = "only", value_name = "TITLE")]
        only: Vec<String>,
        /// Show what would be imported without writing anything.
        #[arg(long)]
        dry_run: bool,
    },
}
