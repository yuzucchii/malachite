//! Command handlers.

use crate::cli::*;
use crate::format::*;
use crate::lifetime::{self, Clock};
use crate::room::*;
use crate::style::*;
use crate::{chat, daemon, hub, mcp, out, out_json, outln, subzero, update, version};
use anyhow::{Context, Result, anyhow, bail};
use mlc_client::subzero::SzClient;
use mlc_client::{Client, ClientError};
use mlc_protocol::plural;
use mlc_protocol::subzero::{SzRequest, SzResponse};
use mlc_protocol::*;
use serde_json::json;
use std::collections::HashMap;
use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::time::Duration;

// `mlc vcs status` and `mlc vcs commit`. A path attribute because `lib.rs` is not this package's to edit.
#[path = "vcs.rs"]
pub(crate) mod vcs;

// `mlc usage`, and the waiting state in `mlc agent ls|status` and `mlc status`. A path attribute for the same reason.
#[path = "usage.rs"]
pub mod usage;

/// Global options shared by all commands.
#[derive(Clone, Debug)]
pub struct Ctx {
    pub json: bool,
    pub verbose: bool,
    pub socket: PathBuf,
    /// Pass `--socket` to an unsupervised foreground mlcd (the user chose a non-default socket).
    pub pass_socket: bool,
    pub autostart: bool,
    /// Deadline / idle / `--for` of this run.
    pub clock: Clock,
}

/// What the CLI says about itself when it connects: it follows running turns (`Event::MessageCut`)
/// and a look at the disk (`Event::StorageChanged`). Not part of
/// `mlc version`'s own list, so an older mlcd is not called degraded for lacking it.
fn hello_build() -> BuildInfo {
    let mut b = version::this_build();
    for cap in [build::caps::LIVE_TURN_V1, build::caps::STORAGE_V1] {
        if !b.wants.iter().any(|w| w == cap) {
            b.wants.push(cap.to_string());
        }
    }
    b
}

impl Ctx {
    pub fn from_cli(cli: &Cli) -> Self {
        let socket = cli.socket.clone().unwrap_or_else(paths::socket_path);
        let env_off = std::env::var("MLC_NO_AUTOSTART")
            .map(|v| !v.is_empty() && v != "0")
            .unwrap_or(false);
        Ctx {
            json: cli.json,
            verbose: cli.verbose,
            pass_socket: cli.socket.is_some(),
            socket,
            autostart: !cli.no_autostart && !env_off,
            clock: Clock::new(cli.for_),
        }
    }

    /// Connect to mlcd. When it doesn't answer (and autostart is allowed), ask
    /// sub-zero to enable or restart the `mlcd` daemon and wait for it. The
    /// sub-zero connection is released as soon as mlcd answers.
    pub async fn client(&self, sz: SzClient) -> Result<Client> {
        match Client::connect_as(&self.socket, daemon::CLIENT_NAME, Some(hello_build())).await {
            Ok(c) => {
                version::warn_compat(&c);
                Ok(c)
            }
            Err(e @ ClientError::Connect { .. }) => {
                if !self.autostart {
                    return Err(e.into());
                }
                eprintln!(
                    "{}",
                    dim("mlcd is not running; asking sub-zero to start it…")
                );
                let (c, how) = daemon::ensure_mlcd(&sz, &self.socket).await?;
                drop(sz);
                eprintln!("{}", dim(&format!("mlcd {}", how.describe())));
                version::warn_compat(&c);
                Ok(c)
            }
            Err(e) => Err(e.into()),
        }
    }
}

/// Run a parsed command line. Returns the process exit code.
///
/// Everything that needs mlcd first requires sub-zero and refuses to run
/// without it. Exempt: `mlc subzero …` (installs it), `mlc mcp` (spawned by
/// mlcd itself, already supervised) and the debugging-only
/// `mlc daemon --foreground`, which checks `--unsupervised` / inproc mode.
///
/// Every command runs under its [`lifetime::Kind`]: one-shot commands get a
/// deadline (exit [`lifetime::EXIT_TIMED_OUT`] when it passes), follow modes
/// bound their setup the same way and then end on idle or `--for`.
pub async fn run(cli: Cli) -> Result<i32> {
    set_color(!cli.json && detect_color(cli.no_color));
    let ctx = Ctx::from_cli(&cli);
    let kind = match &cli.cmd {
        // Downloading a release or waiting for a probation takes longer than a one-shot command may.
        Cmd::Update { cmd } => update::kind(cmd),
        Cmd::Adk { cmd } => crate::adk::kind(cmd),
        Cmd::Merge(a) => crate::merge::kind(a, cli.json),
        Cmd::Storage(a) => crate::storage::kind(a),
        other => lifetime::kind_of(other),
    };
    ctx.clock.arm(kind);
    if let Cmd::Mcp { agent } = &cli.cmd {
        let id: AgentId = agent
            .parse()
            .map_err(|_| anyhow!("invalid agent id `{agent}`"))?;
        return mcp::run(&ctx.socket, id, &ctx.clock).await;
    }
    match ctx.clock.bound(run_cmd(&ctx, cli.cmd)).await {
        Ok(r) => r,
        Err(t) => {
            eprintln!("{} {t}", red("error:"));
            Ok(lifetime::EXIT_TIMED_OUT)
        }
    }
}

async fn run_cmd(ctx: &Ctx, cmd: Cmd) -> Result<i32> {
    match cmd {
        Cmd::Subzero { cmd } => subzero::cmd_subzero(ctx, cmd).await,
        // Neither needs mlcd or sub-zero to be up: they say what they can reach.
        Cmd::Version => version::cmd_version(ctx).await,
        Cmd::Update { cmd } => update::cmd_update(ctx, cmd).await,
        Cmd::Adk { cmd } => crate::adk::run(ctx, cmd).await,
        // Names only: nothing to ask mlcd.
        Cmd::Ch {
            cmd: ChCmd::Icon { list: true, .. },
        } => Ok(list_channel_looks(ctx)),
        Cmd::Daemon(a) if a.foreground => cmd_daemon_foreground(ctx, a).await,
        // The owner's command: refused inside an agent before anything is asked of mlcd.
        Cmd::Providers {
            cmd: ProvidersCmd::EnableApi { .. },
        } if crate::adk::in_agent() => {
            eprintln!(
                "{} `mlc providers enable-api` is for a person to run, not an agent. Tell the person the Vertex AI API is off.",
                red("error:")
            );
            Ok(2)
        }
        Cmd::Storage(a) if crate::storage::owners(&a) && crate::adk::in_agent() => {
            eprintln!("{} this is for a person to decide, not an agent. Tell the person what `mlc storage` shows.", red("error:"));
            Ok(2)
        }
        cmd => {
            let sz = match subzero::require().await {
                Ok(sz) => sz,
                Err(code) => return Ok(code),
            };
            match cmd {
                Cmd::Sz { cmd } => subzero::cmd_sz(ctx, &sz, cmd).await,
                Cmd::Daemon(a) => cmd_daemon(ctx, &sz, a).await,
                Cmd::Status => cmd_status(ctx, sz).await,
                cmd => {
                    let client = ctx.client(sz).await?;
                    dispatch(ctx, &client, cmd).await
                }
            }
        }
    }
}

async fn dispatch(ctx: &Ctx, c: &Client, cmd: Cmd) -> Result<i32> {
    match cmd {
        Cmd::Login { provider, api_key, .. } if hub::is_address(&provider) => hub::login(ctx, c, &provider, api_key).await,
        Cmd::Logout { provider } if hub::is_address(&provider) => hub::login(ctx, c, &provider, Some(String::new())).await,
        Cmd::Login {
            provider,
            api_key: Some(key),
            ..
        } => cmd_api_key(ctx, c, &provider, &key).await,
        Cmd::Login {
            provider,
            no_browser,
            no_wait,
            api_key: None,
        } => cmd_login(ctx, c, &provider, no_browser, no_wait).await,
        Cmd::Setting { key, value } => {
            match value {
                None => {
                    let v = match c.call(Request::GetSetting { key: key.clone() }).await? {
                        Response::Setting(v) => v,
                        other => return Err(unexpected(&other)),
                    };
                    match v {
                        Some(v) if ctx.json => out_json(&v),
                        Some(serde_json::Value::String(s)) => outln(&s),
                        Some(v) => out_json(&v),
                        None if ctx.json => outln("null"),
                        None => {
                            eprintln!("{}", dim(&format!("{key} is not set")));
                            return Ok(1);
                        }
                    }
                }
                Some(raw) => {
                    // The id of a gpg key can look like a number (`12345E67`).
                    let value = if key == hub::SIGNING_KEY { json!(raw) } else { parse_setting_value(&raw) };
                    c.call(Request::SetSetting {
                        key: key.clone(),
                        value,
                    })
                    .await?;
                    if ctx.json {
                        out_json(&json!({ "key": key, "ok": true }));
                    } else {
                        outln(&format!("set {key}"));
                    }
                }
            }
            Ok(0)
        }
        Cmd::Logout { provider } => {
            let p = parse_provider(&provider).map_err(|e| anyhow!(e))?;
            let r = c
                .call(Request::Logout {
                    provider: p.clone(),
                })
                .await?;
            if ctx.json {
                out_json(&r);
            } else {
                outln(&format!("signed out of {p}"));
            }
            Ok(0)
        }
        Cmd::Auth => {
            let v = auth_status(c).await?;
            if ctx.json {
                out_json(&v);
            } else {
                auth_lines(&v).iter().for_each(|l| outln(l));
            }
            Ok(0)
        }
        Cmd::Keys { cmd } => crate::keys::run(ctx, c, cmd).await,
        Cmd::Import { cmd } => crate::import::run(ctx, c, cmd).await,
        Cmd::McpServers { cmd } => crate::mcp_servers::run(ctx, c, cmd).await,
        Cmd::Providers { cmd } => crate::providers::run(ctx, c, cmd).await,
        Cmd::Workflow { cmd } => crate::workflow::run(ctx, c, cmd).await,
        Cmd::Models { provider, search, detail } => {
            let provider = provider
                .map(|p| parse_provider(&p))
                .transpose()
                .map_err(|e| anyhow!(e))?;
            if search.is_some() || detail {
                return crate::agentx::models(ctx, c, provider, search, detail).await;
            }
            let models = models(c, provider).await?;
            if ctx.json {
                out_json(&models);
            } else {
                let rows: Vec<Vec<String>> = models
                    .iter()
                    .map(|m| {
                        vec![
                            m.provider.to_string(),
                            bold(&m.id),
                            m.display_name.clone(),
                            tokens(m.context_window as u64),
                            if m.supports_reasoning {
                                "yes".into()
                            } else {
                                dim("no")
                            },
                        ]
                    })
                    .collect();
                out(&table(
                    &["PROVIDER", "MODEL", "NAME", "CONTEXT", "REASONING"],
                    &rows,
                ));
            }
            Ok(0)
        }
        Cmd::Capabilities { model, agent } => crate::agentx::caps::capabilities(ctx, c, model, agent).await,
        Cmd::Helpers { cmd } => crate::agentx::caps::helpers(ctx, c, cmd).await,
        Cmd::Usage { cmd } => usage::run(ctx, c, cmd).await,
        Cmd::Ls { project } => cmd_tree(ctx, c, project.as_deref()).await,
        Cmd::Cat { cmd } => cmd_cat(ctx, c, cmd).await,
        Cmd::Ch { cmd } => cmd_ch(ctx, c, cmd).await,
        Cmd::Thread { cmd } => cmd_thread(ctx, c, cmd).await,
        Cmd::Send { room, text, wait } => chat::send(ctx, c, &room, text, wait).await,
        Cmd::Tail {
            room,
            follow,
            limit,
        } => chat::tail(ctx, c, &room, follow, limit).await,
        Cmd::Chat { room, limit } => {
            let rr = resolve_room(c, &room).await?;
            chat::chat(ctx, c, rr, limit).await
        }
        Cmd::Agent { cmd } => cmd_agent(ctx, c, cmd).await,
        Cmd::Perm { cmd } => cmd_perm(ctx, c, cmd).await,
        Cmd::Policy { cmd } => crate::policy::run(ctx, c, cmd).await,
        Cmd::Goal { cmd } => crate::goal::run(ctx, c, cmd).await,
        Cmd::Nudge { cmd } => crate::nudge::run(ctx, c, cmd).await,
        Cmd::Storage(a) => crate::storage::run(ctx, c, a).await,
        Cmd::Watch { cmd } => crate::watch::run(ctx, c, cmd).await,
        Cmd::Merge(a) => crate::merge::run(ctx, c, a).await,
        Cmd::Search {
            project,
            query,
            limit,
        } => {
            let cat = resolve_category(c, &project).await?;
            let hits = match c
                .call(Request::SearchSymbols {
                    category: cat.id,
                    query: query.join(" "),
                    limit,
                })
                .await?
            {
                Response::Symbols(v) => v,
                other => return Err(unexpected(&other)),
            };
            if ctx.json {
                out_json(&hits);
            } else if hits.is_empty() {
                eprintln!("{}", dim("no symbols found"));
            } else {
                out(&symbols_table(&hits));
            }
            Ok(0)
        }
        Cmd::Grep {
            project,
            pattern,
            limit,
        } => {
            let cat = resolve_category(c, &project).await?;
            let hits = match c
                .call(Request::Grep {
                    category: cat.id,
                    pattern,
                    limit,
                })
                .await?
            {
                Response::GrepHits(v) => v,
                other => return Err(unexpected(&other)),
            };
            if ctx.json {
                out_json(&hits);
            } else {
                let mut s = String::new();
                for h in &hits {
                    s.push_str(&format!(
                        "{}:{}: {}\n",
                        magenta(&h.path),
                        green(&h.line.to_string()),
                        h.text.trim_end()
                    ));
                }
                out(&s);
                if hits.is_empty() {
                    eprintln!("{}", dim("no matches"));
                }
            }
            Ok(0)
        }
        Cmd::Map {
            project,
            budget,
            focus,
        } => {
            let cat = resolve_category(c, &project).await?;
            let (text, toks) = match c
                .call(Request::RepoMap {
                    category: cat.id,
                    budget_tokens: budget,
                    focus,
                })
                .await?
            {
                Response::RepoMap { text, tokens } => (text, tokens),
                other => return Err(unexpected(&other)),
            };
            if ctx.json {
                out_json(&json!({ "text": text, "tokens": toks }));
            } else {
                outln(text.trim_end());
                eprintln!("{}", dim(&format!("~{} tokens", tokens(toks as u64))));
            }
            Ok(0)
        }
        Cmd::Index { project, refresh } => {
            let cat = resolve_category(c, &project).await?;
            let req = if refresh {
                Request::Reindex { category: cat.id }
            } else {
                Request::IndexStats { category: cat.id }
            };
            let mut resp = c.call(req).await?;
            if refresh && !matches!(resp, Response::IndexStats(_)) {
                resp = c.call(Request::IndexStats { category: cat.id }).await?;
            }
            let s = match resp {
                Response::IndexStats(s) => s,
                other => return Err(unexpected(&other)),
            };
            if ctx.json {
                out_json(&s);
            } else {
                outln(&format!(
                    "{}  {} · {} · {} · indexed {}{}",
                    bold(&cat.name),
                    plural(s.files as usize, "file"),
                    plural(s.symbols as usize, "symbol"),
                    bytes(s.bytes),
                    ago(s.last_indexed_ms, now_ms()),
                    if refresh {
                        dim(" (refresh requested)")
                    } else {
                        String::new()
                    }
                ));
            }
            Ok(0)
        }
        Cmd::Vcs { cmd } => cmd_vcs(ctx, c, cmd).await,
        Cmd::Memory { cmd } => crate::memory::run(ctx, c, cmd).await,
        Cmd::Schedule { cmd } => crate::schedule::run(ctx, c, cmd).await, // C3
        Cmd::Skills { cmd } => crate::skills::run(ctx, c, cmd).await, // D2
        Cmd::Decision { cmd } => crate::skills::decide(ctx, c, cmd).await,
        Cmd::Media { cmd: crate::cli::MediaCmd::Tools } => crate::skills::media_tools(ctx, c).await,
        Cmd::Daemon(_)
        | Cmd::Status
        | Cmd::Mcp { .. }
        | Cmd::Subzero { .. }
        | Cmd::Sz { .. }
        | Cmd::Version
        | Cmd::Update { .. }
        | Cmd::Adk { .. } => {
            unreachable!("handled in run")
        }
    }
}

// ───────────────────────────── shared lookups ─────────────────────────────

async fn auth_status(c: &Client) -> Result<Vec<AuthStatus>> {
    match c.call(Request::AuthStatus).await? {
        Response::AuthStatus(v) => Ok(v),
        other => Err(unexpected(&other)),
    }
}

async fn models(c: &Client, provider: Option<ProviderId>) -> Result<Vec<ModelInfo>> {
    match c.call(Request::ListModels { provider }).await? {
        Response::Models(v) => Ok(v),
        other => Err(unexpected(&other)),
    }
}

async fn permissions(c: &Client, category: Option<CategoryId>) -> Result<Vec<PermissionRequest>> {
    match c.call(Request::ListPermissions { category }).await? {
        Response::Permissions(v) => Ok(v),
        other => Err(unexpected(&other)),
    }
}

/// Labels (`project/#chan`) for the rooms the given agents live in.
pub async fn room_labels<D: Directory>(
    d: &D,
    agents: &[AgentInfo],
) -> Result<HashMap<Room, String>> {
    let cats: HashMap<CategoryId, Category> = d
        .categories()
        .await?
        .into_iter()
        .map(|c| (c.id, c))
        .collect();
    let mut chans: HashMap<ChannelId, Channel> = HashMap::new();
    let mut threads: HashMap<ThreadId, ForumThread> = HashMap::new();
    let mut seen_cats = std::collections::HashSet::new();
    let mut seen_forums = std::collections::HashSet::new();
    let mut labels = HashMap::new();
    for a in agents {
        if seen_cats.insert(a.category) && cats.contains_key(&a.category) {
            for ch in d.channels(a.category).await? {
                chans.insert(ch.id, ch);
            }
        }
        if a.room.thread.is_some() && seen_forums.insert(a.room.channel) {
            for t in d.threads(a.room.channel).await.unwrap_or_default() {
                threads.insert(t.id, t);
            }
        }
        let label = match (cats.get(&a.category), chans.get(&a.room.channel)) {
            (Some(cat), Some(ch)) => {
                room_label(cat, ch, a.room.thread.and_then(|t| threads.get(&t)))
            }
            _ => format!("ch_{}", a.room.channel),
        };
        labels.insert(a.room, label);
    }
    Ok(labels)
}

fn symbols_table(hits: &[SymbolHit]) -> String {
    let rows: Vec<Vec<String>> = hits
        .iter()
        .map(|h| {
            let name = match &h.scope {
                Some(s) => format!("{} {}", dim(&format!("{s} ›")), bold(&h.name)),
                None => bold(&h.name),
            };
            vec![
                cyan(kind_name(h.kind)),
                name,
                format!("{}:{}", magenta(&h.path), h.line),
                dim(&truncate(&one_line(&h.signature), 80)),
            ]
        })
        .collect();
    table(&["KIND", "NAME", "LOCATION", "SIGNATURE"], &rows)
}

/// Ask on the terminal. The one-shot deadline is paused while we wait for the
/// answer, which itself waits at most the idle limit.
pub(crate) async fn confirm(ctx: &Ctx, question: &str, yes: bool) -> Result<bool> {
    if yes {
        return Ok(true);
    }
    if !std::io::stdin().is_terminal() {
        bail!("refusing to {question} without --yes (stdin is not a terminal)");
    }
    eprint!("{question}? [y/N] ");
    let line = ctx
        .clock
        .prompt(|| {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).map(|_| line)
        })
        .await??;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// Read all of stdin (for `send room -`, `login --api-key -`). Like a prompt,
/// this pauses the one-shot deadline and waits at most the idle limit.
pub async fn read_stdin(ctx: &Ctx) -> Result<String> {
    ctx.clock
        .prompt(|| {
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s).map(|_| s)
        })
        .await?
        .context("reading stdin")
}

// ───────────────────────────── daemon / status / auth ─────────────────────────────

/// `mlc daemon --foreground`: exec mlcd outside sub-zero, for debugging only.
async fn cmd_daemon_foreground(ctx: &Ctx, a: DaemonArgs) -> Result<i32> {
    let inproc = mlc_client::subzero::inproc_mode();
    if !a.unsupervised && !inproc {
        bail!(
            "mlcd runs under sub-zero: use `mlc daemon` (or `mlc sz restart mlcd`).\n  \
             For debugging only: `mlc daemon --foreground --unsupervised`"
        );
    }
    if !inproc {
        eprintln!(
            "{} running mlcd unsupervised: sub-zero does not track it or anything its agents start \
             (no budget, no timeouts, no orphan reaping). Debugging only.",
            yellow("warning:")
        );
    }
    if let Some(c) = daemon::try_connect(&ctx.socket).await? {
        let v = daemon::daemon_version(&c)
            .await
            .unwrap_or_else(|| "?".into());
        bail!("mlcd {v} is already running on {}", ctx.socket.display());
    }
    daemon::exec_foreground(&ctx.socket, ctx.pass_socket)?;
    Ok(0)
}

async fn cmd_daemon(ctx: &Ctx, sz: &SzClient, a: DaemonArgs) -> Result<i32> {
    if a.stop {
        let was = daemon::stop_mlcd(sz, &ctx.socket).await?;
        if ctx.json {
            out_json(&json!({ "stopped": was, "disabled": true }));
        } else if was {
            outln("mlcd stopped (its sub-zero daemon is disabled until the next `mlc daemon`)");
        } else {
            outln(&dim(
                "mlcd is not running (its sub-zero daemon is disabled)",
            ));
        }
        return Ok(0);
    }
    let (c, how) = if a.restart {
        (daemon::restart_mlcd(sz, &ctx.socket).await?, None)
    } else {
        let (c, how) = daemon::ensure_mlcd(sz, &ctx.socket).await?;
        (c, Some(how))
    };
    let v = daemon::daemon_version(&c).await;
    // A restarted mlcd that still does not fit this build is worth a line.
    version::warn_compat(&c);
    let started = how.is_none_or(|h| h.started());
    let what = match how {
        None => "restarted by sub-zero",
        Some(h) => h.describe(),
    };
    if ctx.json {
        out_json(&json!({
            "running": true,
            "started": started,
            "how": what,
            "version": v,
            "build": c.daemon_build(),
            "socket": ctx.socket,
            "log": paths::log_path(),
        }));
    } else if started {
        outln(&format!(
            "mlcd {} {what} · socket {} · log {}",
            v.unwrap_or_default(),
            tilde(&ctx.socket),
            tilde(&paths::log_path())
        ));
    } else {
        outln(&format!(
            "mlcd {} already running on {}",
            v.unwrap_or_default(),
            tilde(&ctx.socket)
        ));
    }
    Ok(0)
}

async fn cmd_status(ctx: &Ctx, sz: SzClient) -> Result<i32> {
    let sz_status = match daemon::sz_call(&sz, SzRequest::Status).await {
        Ok(SzResponse::Status(s)) => Some(s),
        _ => None,
    };
    drop(sz);
    let sz_line = match &sz_status {
        Some(s) => subzero::status_text(s, now_ms()),
        None => format!(
            "{} sub-zero is connected but did not report its status\n",
            yellow("●")
        ),
    };
    let Some(c) = daemon::try_connect(&ctx.socket).await? else {
        if ctx.json {
            out_json(&json!({ "running": false, "socket": ctx.socket, "subzero": sz_status }));
        } else {
            out(&sz_line);
            outln(&format!(
                "{} mlcd is not running ({}) — start it with `mlc daemon`",
                red("●"),
                tilde(&ctx.socket)
            ));
        }
        return Ok(1);
    };
    let version = daemon::daemon_version(&c).await;
    version::warn_compat(&c);
    let cats = c.categories().await?;
    let agents = c.agents(None).await?;
    let perms: Vec<PermissionRequest> = permissions(&c, None)
        .await?
        .into_iter()
        .filter(|p| p.resolution == PermissionResolution::Pending)
        .collect();
    let auth = auth_status(&c).await.unwrap_or_default();
    // Usage is extra here: an mlcd without it, or one that fails to answer, still gets a status.
    let usage_status = if c.provides_usage() { c.usage_status(None).await.ok() } else { None };
    if ctx.json {
        out_json(&json!({
            "running": true,
            "version": version,
            "socket": ctx.socket,
            "categories": cats,
            "agents": agents,
            "pending_permissions": perms,
            "auth": auth,
            "usage": usage_status,
            "subzero": sz_status,
        }));
        return Ok(0);
    }
    let live = agents
        .iter()
        .filter(|a| a.state != AgentState::Stopped)
        .count();
    let busy = agents
        .iter()
        .filter(|a| {
            matches!(
                a.state,
                AgentState::Thinking
                    | AgentState::RunningTool { .. }
                    | AgentState::AwaitingPermission { .. }
            )
        })
        .count();
    let mut s = sz_line;
    s.push_str(&format!(
        "{} mlcd {} · {}\n",
        green("●"),
        version.unwrap_or_default(),
        tilde(&ctx.socket)
    ));
    s.push_str(&format!(
        "{} project{} · {} agent{} running ({} busy) · {}\n",
        cats.len(),
        if cats.len() == 1 { "" } else { "s" },
        live,
        if live == 1 { "" } else { "s" },
        busy,
        if perms.is_empty() {
            dim("no pending permissions")
        } else {
            yellow(&format!(
                "{} pending permission{} (mlc perm ls)",
                perms.len(),
                if perms.len() == 1 { "" } else { "s" }
            ))
        }
    ));
    for l in auth_lines(&auth) {
        s.push_str(&l);
        s.push('\n');
    }
    for l in usage::status_lines(usage_status.as_ref(), &agents, now_ms(), usage::Zone::Local) {
        s.push_str(&l);
        s.push('\n');
    }
    out(&s);
    Ok(0)
}

async fn open_browser(url: &str) -> bool {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let child = tokio::process::Command::new(opener)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .status();
    // `open` hands the URL to the browser and returns at once.
    matches!(
        tokio::time::timeout(OPENER_TIMEOUT, child).await,
        Ok(Ok(s)) if s.success()
    )
}

/// How long `open <url>` may take.
const OPENER_TIMEOUT: Duration = Duration::from_secs(10);

/// Daemon setting key prefix for API keys (write-only on the daemon side).
/// Superseded by `Request::SetApiKey`; kept for scripts that use `mlc setting`.
pub const API_KEY_SETTING_PREFIX: &str = "auth.api_key.";

/// A setting value typed on the command line: JSON if it parses, else a string.
pub fn parse_setting_value(raw: &str) -> serde_json::Value {
    serde_json::from_str(raw).unwrap_or_else(|_| serde_json::Value::String(raw.to_string()))
}

async fn cmd_api_key(ctx: &Ctx, c: &Client, provider: &str, key: &str) -> Result<i32> {
    let p = parse_provider(provider).map_err(|e| anyhow!(e))?;
    let key = if key == "-" {
        read_stdin(ctx).await?.trim().to_string()
    } else {
        key.trim().to_string()
    };
    c.call(Request::SetApiKey {
        provider: p.clone(),
        key: key.clone(),
    })
    .await?;
    let status = auth_status(c)
        .await
        .ok()
        .and_then(|v| v.into_iter().find(|a| a.provider == p));
    if ctx.json {
        out_json(&json!({ "provider": p, "api_key_set": !key.is_empty(), "status": status }));
    } else {
        match status {
            Some(s) => outln(&auth_line(&s)),
            None if key.is_empty() => outln(&format!("removed the API key for {p}")),
            None => outln(&format!("stored an API key for {p}")),
        }
    }
    Ok(0)
}

async fn cmd_login(
    ctx: &Ctx,
    c: &Client,
    provider: &str,
    no_browser: bool,
    no_wait: bool,
) -> Result<i32> {
    let p = parse_provider(provider).map_err(|e| anyhow!(e))?;
    let elsewhere = match &p {
        ProviderId::ClaudeCode => Some("Claude Code uses your own `claude` login: run `claude` and sign in with /login. Malachite never handles Claude credentials."),
        p if p.is_grok_cli() => Some("Grok uses your own `grok login`: run it in a terminal (`grok login --device-auth` without a browser). Malachite never handles Grok credentials."),
        _ => None,
    };
    if let Some(msg) = elsewhere {
        if ctx.json {
            out_json(&json!({ "provider": p, "external": true, "detail": msg }));
        } else {
            outln(msg);
        }
        return Ok(0);
    }
    let mut events = c.events();
    if !no_wait {
        c.call(Request::Subscribe { category: None }).await?;
    }
    let url = match c
        .call(Request::Login {
            provider: p.clone(),
        })
        .await?
    {
        Response::AuthUrl { url } => url,
        Response::AuthStatus(v) => {
            // Already signed in / nothing to do.
            if ctx.json {
                out_json(&v)
            } else {
                auth_lines(&v).iter().for_each(|l| outln(l))
            }
            return Ok(0);
        }
        Response::Ok => {
            outln(&format!("signed in to {p}"));
            return Ok(0);
        }
        other => return Err(unexpected(&other)),
    };
    let opened = !no_browser && open_browser(&url).await;
    if ctx.json {
        out_json(&json!({ "provider": p, "url": url, "browser_opened": opened }));
    } else {
        outln(&format!(
            "Sign in to {p}{}:",
            if opened {
                " (opened in your browser)"
            } else {
                ""
            }
        ));
        outln(&format!("  {}", cyan(&url)));
    }
    if no_wait {
        return Ok(0);
    }
    // Only the sign-in result counts as activity: this waits at most the idle
    // limit (or --for).
    let life = ctx.clock.enter_follow();
    if !ctx.json {
        eprintln!(
            "{}",
            dim(&format!(
                "waiting for the sign-in to complete… ({}; Ctrl-C to stop waiting)",
                life.ends_hint()
            ))
        );
    }
    loop {
        tokio::select! {
            ev = events.recv() => match ev {
                Ok(Event::AuthChanged(st)) if st.provider == p => match &st.state {
                    AuthState::SignedIn { .. } => {
                        if ctx.json { out_json(&st) } else { outln(&auth_line(&st)) }
                        return Ok(0);
                    }
                    AuthState::Error { message } => bail!("sign-in to {p} failed: {message}"),
                    _ => {}
                },
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => bail!("connection to mlcd closed"),
            },
            _ = c.closed() => bail!("connection to mlcd closed"),
            _ = life.expired() => {
                eprintln!(
                    "{} stopped waiting for the {p} sign-in: {} (it can still complete in the browser)",
                    red("error:"),
                    life.reason()
                );
                return Ok(lifetime::EXIT_TIMED_OUT);
            }
            _ = tokio::signal::ctrl_c() => {
                eprintln!("{}", dim("stopped waiting; the sign-in can still complete in the browser"));
                return Ok(130);
            }
        }
    }
}

// ───────────────────────────── tree / projects / channels / threads ─────────────────────────────

async fn cmd_tree(ctx: &Ctx, c: &Client, project: Option<&str>) -> Result<i32> {
    let cats = match project {
        Some(p) => vec![resolve_category(c, p).await?],
        None => c.categories().await?,
    };
    let agents = c.agents(None).await?;
    let agents: Vec<AgentInfo> = agents
        .into_iter()
        .filter(|a| ctx.verbose || ctx.json || a.state != AgentState::Stopped)
        .collect();
    let mut json_out = Vec::new();
    let mut s = String::new();
    if cats.is_empty() && !ctx.json {
        outln(&dim(
            "no projects yet — create one with `mlc cat new <name> <path>`",
        ));
        return Ok(0);
    }
    let now = now_ms();
    for cat in &cats {
        let chans = c.channels(cat.id).await?;
        let mut jchans = Vec::new();
        s.push_str(&format!(
            "{}  {}  {}\n",
            bold(&cat.name),
            dim(&tilde(&cat.root)),
            dim(&format!("cat_{}", cat.id))
        ));
        let in_room = |room: Room| -> String {
            agents
                .iter()
                .filter(|a| a.room == room)
                .map(|a| {
                    format!(
                        "{} {} {}",
                        state_dot(&a.state),
                        a.spec.name,
                        dim(&state_name(&a.state))
                    )
                })
                .collect::<Vec<_>>()
                .join("  ")
        };
        for ch in &chans {
            match ch.kind {
                ChannelKind::Text => {
                    let ag = in_room(Room::channel(ch.id));
                    let topic = ch
                        .topic
                        .as_deref()
                        .map(|t| dim(&format!(" — {}", truncate(t, 50))))
                        .unwrap_or_default();
                    // A terminal can't draw the icon: name it when somebody chose one.
                    let look = match (ch.icon.as_deref(), ch.icon_color.as_deref()) {
                        (None, None) => String::new(),
                        (icon, color) => dim(&format!(
                            " [{}]",
                            [icon, color].into_iter().flatten().collect::<Vec<_>>().join(" · ")
                        )),
                    };
                    s.push_str(&format!(
                        "  {} {}{}{}{}\n",
                        dim("#"),
                        ch.name,
                        look,
                        topic,
                        if ag.is_empty() {
                            String::new()
                        } else {
                            format!("   {ag}")
                        }
                    ));
                    jchans.push(json!({ "channel": ch, "threads": [] }));
                }
                ChannelKind::Forum => {
                    let threads = c.threads(ch.id).await?;
                    s.push_str(&format!("  {} {}\n", dim("▤"), ch.name));
                    for t in &threads {
                        let ag = in_room(Room::thread(ch.id, t.id));
                        s.push_str(&format!(
                            "      {}  {}{}\n",
                            t.title,
                            dim(&ago(t.updated_ms, now)),
                            if ag.is_empty() {
                                String::new()
                            } else {
                                format!("   {ag}")
                            }
                        ));
                    }
                    jchans.push(json!({ "channel": ch, "threads": threads }));
                }
            }
        }
        if chans.is_empty() {
            s.push_str(&format!("  {}\n", dim("(no channels)")));
        }
        let cat_agents: Vec<&AgentInfo> = agents.iter().filter(|a| a.category == cat.id).collect();
        json_out.push(json!({ "category": cat, "channels": jchans, "agents": cat_agents }));
    }
    if ctx.json {
        out_json(&json_out)
    } else {
        out(&s)
    }
    Ok(0)
}

async fn cmd_cat(ctx: &Ctx, c: &Client, cmd: CatCmd) -> Result<i32> {
    match cmd {
        CatCmd::Ls => {
            let cats = c.categories().await?;
            if ctx.json {
                out_json(&cats);
            } else if cats.is_empty() {
                outln(&dim(
                    "no projects yet — create one with `mlc cat new <name> <path>`",
                ));
            } else {
                let now = now_ms();
                let rows: Vec<Vec<String>> = cats
                    .iter()
                    .map(|k| {
                        vec![
                            bold(&k.name),
                            tilde(&k.root),
                            dim(&format!("cat_{}", k.id)),
                            dim(&ago(k.created_ms, now)),
                        ]
                    })
                    .collect();
                out(&table(&["NAME", "ROOT", "ID", "CREATED"], &rows));
            }
        }
        CatCmd::New { name, path } => {
            let root = std::fs::canonicalize(&path)
                .with_context(|| format!("project directory {}", path.display()))?;
            if !root.is_dir() {
                bail!("{} is not a directory", root.display());
            }
            let cat = match c.call(Request::CreateCategory { name, root }).await? {
                Response::Category(k) => k,
                other => return Err(unexpected(&other)),
            };
            if ctx.json {
                out_json(&cat);
            } else {
                outln(&format!(
                    "created project {} ({}) from {}",
                    bold(&cat.name),
                    dim(&format!("cat_{}", cat.id)),
                    tilde(&cat.root)
                ));
                outln(&dim(&format!(
                    "next: mlc ls {}   ·   mlc agent spawn {} -p claude-code --chat",
                    cat.name, cat.name
                )));
            }
        }
        CatCmd::Clone { url, directory } => return hub::clone(ctx, c, &url, directory).await,
        CatCmd::Rm { project, yes } => {
            let cat = resolve_category(c, &project).await?;
            if !confirm(
                ctx,
                &format!(
                    "delete project {} (its channels, messages, agents and VCS history; {} is untouched)",
                    cat.name,
                    tilde(&cat.root)
                ),
                yes,
            )
            .await?
            {
                return Ok(1);
            }
            c.call(Request::DeleteCategory { id: cat.id }).await?;
            if ctx.json {
                out_json(&json!({ "deleted": cat.id }))
            } else {
                outln(&format!("deleted project {}", cat.name))
            }
        }
        CatCmd::Rename { project, name } => {
            let cat = resolve_category(c, &project).await?;
            let r = c
                .call(Request::RenameCategory {
                    id: cat.id,
                    name: name.clone(),
                })
                .await?;
            if ctx.json {
                out_json(&r);
            } else {
                outln(&format!("renamed project {} → {}", cat.name, bold(&name)));
            }
        }
    }
    Ok(0)
}

async fn cmd_ch(ctx: &Ctx, c: &Client, cmd: ChCmd) -> Result<i32> {
    match cmd {
        ChCmd::Ls { project } => return cmd_tree(ctx, c, Some(&project)).await,
        ChCmd::New {
            project,
            name,
            forum,
            topic,
        } => {
            let cat = resolve_category(c, &project).await?;
            let kind = if forum {
                ChannelKind::Forum
            } else {
                ChannelKind::Text
            };
            let name = name.trim_start_matches('#').to_string();
            let ch = match c
                .call(Request::CreateChannel {
                    category: cat.id,
                    name,
                    kind,
                    topic,
                })
                .await?
            {
                Response::Channel(ch) => ch,
                other => return Err(unexpected(&other)),
            };
            if ctx.json {
                out_json(&ch);
            } else {
                outln(&format!(
                    "created {} {} ({})",
                    if forum { "forum" } else { "channel" },
                    bold(&room_label(&cat, &ch, None)),
                    dim(&format!("ch_{}", ch.id))
                ));
            }
        }
        ChCmd::Rm { channel, yes } => {
            let (cat, ch) = resolve_channel(c, &channel).await?;
            let label = room_label(&cat, &ch, None);
            if !confirm(
                ctx,
                &format!("delete {label} with its messages, posts and agents"),
                yes,
            )
            .await?
            {
                return Ok(1);
            }
            c.call(Request::DeleteChannel { id: ch.id }).await?;
            if ctx.json {
                out_json(&json!({ "deleted": ch.id }))
            } else {
                outln(&format!("deleted {label}"))
            }
        }
        ChCmd::Icon {
            channel,
            icon,
            color,
            reset,
            list: _,
        } => {
            let channel = channel.ok_or_else(|| anyhow!("name a channel, or use --list"))?;
            let (cat, ch) = resolve_channel(c, &channel).await?;
            let label = room_label(&cat, &ch, None);
            if ch.kind != ChannelKind::Text {
                bail!("{label} is a forum: only text channels have an icon to change");
            }
            // What to send is what was asked for: a name sets that part, `default` clears it, a part
            // left out is not sent at all, so it stays whatever it is by the time mlcd gets the request.
            let part = |given: Option<String>, check: fn(Option<&str>) -> Result<Option<String>, String>| {
                match given.as_deref().map(str::trim) {
                    None => Ok(None),
                    Some(name) if name.is_empty() || ["default", "none"].contains(&name.to_lowercase().as_str()) => Ok(Some(None)),
                    Some(name) => check(Some(name))
                        .map(Some)
                        .map_err(|e| anyhow!("{e} (names: `mlc ch icon --list`)")),
                }
            };
            let (icon, color) = if reset {
                (Some(None), Some(None))
            } else {
                (part(icon, appearance::check_icon)?, part(color, appearance::check_color)?)
            };
            if icon.is_none() && color.is_none() {
                bail!("nothing to change: give an icon, --color or --reset (`mlc ch icon --list` has the names)");
            }
            let new = match c
                .call(Request::SetChannelIcon {
                    id: ch.id,
                    icon,
                    color,
                })
                .await?
            {
                Response::Channel(ch) => ch,
                other => return Err(unexpected(&other)),
            };
            if ctx.json {
                out_json(&new);
            } else {
                outln(&format!(
                    "{} now shows {} in {}",
                    bold(&label),
                    new.icon.as_deref().unwrap_or("the default # icon"),
                    new.icon_color.as_deref().unwrap_or("the default color"),
                ));
            }
        }
        ChCmd::Rename { channel, name } => {
            let (cat, ch) = resolve_channel(c, &channel).await?;
            let name = name.trim_start_matches('#').to_string();
            let r = c
                .call(Request::RenameChannel {
                    id: ch.id,
                    name: name.clone(),
                })
                .await?;
            if ctx.json {
                out_json(&r);
            } else {
                let new = Channel { name, ..ch.clone() };
                outln(&format!(
                    "renamed {} → {}",
                    room_label(&cat, &ch, None),
                    bold(&room_label(&cat, &new, None))
                ));
            }
        }
    }
    Ok(0)
}

/// `mlc ch icon --list`: the names a channel's icon and color can take.
fn list_channel_looks(ctx: &Ctx) -> i32 {
    if ctx.json {
        out_json(&json!({
            "icons": &appearance::CHANNEL_ICONS[..],
            "colors": &appearance::CHANNEL_COLORS[..],
        }));
        return 0;
    }
    outln(&format!(
        "{}  {}",
        bold("icons"),
        dim("(`default` is the # every channel starts with)")
    ));
    outln(&format!("  {}", appearance::CHANNEL_ICONS.join("  ")));
    outln(&format!(
        "{}  {}",
        bold("colors"),
        dim("(`default` is no color)")
    ));
    outln(&format!("  {}", appearance::CHANNEL_COLORS.join("  ")));
    0
}

async fn resolve_forum(c: &Client, q: &str) -> Result<(Category, Channel)> {
    let (cat, ch) = resolve_channel(c, q).await?;
    if ch.kind != ChannelKind::Forum {
        bail!(
            "{} is a text channel, not a forum",
            room_label(&cat, &ch, None)
        );
    }
    Ok((cat, ch))
}

async fn cmd_thread(ctx: &Ctx, c: &Client, cmd: ThreadCmd) -> Result<i32> {
    match cmd {
        ThreadCmd::Ls { forum } => {
            let (_cat, ch) = resolve_forum(c, &forum).await?;
            let threads = c.threads(ch.id).await?;
            if ctx.json {
                out_json(&threads);
            } else if threads.is_empty() {
                outln(&dim("no posts yet"));
            } else {
                let now = now_ms();
                let rows: Vec<Vec<String>> = threads
                    .iter()
                    .map(|t| {
                        vec![
                            bold(&t.title),
                            dim(&format!("th_{}", t.id)),
                            dim(&ago(t.updated_ms, now)),
                            t.tags.join(", "),
                        ]
                    })
                    .collect();
                out(&table(&["TITLE", "ID", "ACTIVE", "TAGS"], &rows));
            }
        }
        ThreadCmd::New { forum, title, tags } => {
            let (cat, ch) = resolve_forum(c, &forum).await?;
            let t = match c
                .call(Request::CreateThread {
                    forum: ch.id,
                    title,
                    tags,
                })
                .await?
            {
                Response::Thread(t) => t,
                other => return Err(unexpected(&other)),
            };
            if ctx.json {
                out_json(&t);
            } else {
                outln(&format!(
                    "created post {} ({})",
                    bold(&room_label(&cat, &ch, Some(&t))),
                    dim(&format!("th_{}", t.id))
                ));
            }
        }
    }
    Ok(0)
}

// ───────────────────────────── agents ─────────────────────────────

fn default_agent_name(p: &ProviderId) -> String {
    match p {
        ProviderId::OpenAi => "codex".into(),
        ProviderId::Xai => "grok".into(),
        ProviderId::ClaudeCode => "claude".into(),
        p if p.is_grok_cli() => "grok".into(),
        ProviderId::Custom(n) => n.clone(),
        ProviderId::OpenRouter => "router".into(),
        ProviderId::Hosted(s) => s.clone(),
    }
}

async fn cmd_agent(ctx: &Ctx, c: &Client, cmd: AgentCmd) -> Result<i32> {
    match cmd {
        AgentCmd::Set(a) => return crate::agentx::set(ctx, c, *a).await,
        AgentCmd::Fire { agent, reason } => return crate::agentx::fire(ctx, c, &agent, reason).await,
        AgentCmd::Rehire { agent } => return crate::agentx::rehire(ctx, c, &agent).await,
        AgentCmd::Summarize { agent } => return crate::agentx::summarize(ctx, c, &agent).await,
        AgentCmd::Spawn(a) => {
            let cat = resolve_category(c, &a.project).await?;
            let provider = parse_provider(&a.provider).map_err(|e| anyhow!(e))?;
            let mode = parse_mode(&a.mode).map_err(|e| anyhow!(e))?;
            let pragma = is_pragma(a.effort.as_deref());
            if pragma {
                crate::watch::need(c, build::caps::PRAGMA_V1)?;
            }
            let model = match a.model {
                Some(m) => m,
                None => models(c, Some(provider.clone()))
                    .await?
                    .into_iter()
                    .find(|m| m.provider == provider)
                    .map(|m| m.id)
                    .ok_or_else(|| anyhow!("no models listed for {provider}; pass --model"))?,
            };
            let name = a.name.unwrap_or_else(|| default_agent_name(&provider));
            let placement = if let Some(room) = &a.room {
                let rr = resolve_room(c, room).await?;
                if rr.category.id != cat.id {
                    bail!(
                        "room {} is in project {}, not {}",
                        rr.label(),
                        rr.category.name,
                        cat.name
                    );
                }
                AgentPlacement::Existing { room: rr.room() }
            } else if let Some(forum) = &a.forum {
                let ch = resolve_channel_in(c, &cat, forum).await?;
                if ch.kind != ChannelKind::Forum {
                    bail!(
                        "{} is a text channel, not a forum",
                        room_label(&cat, &ch, None)
                    );
                }
                AgentPlacement::NewForumThread {
                    forum: ch.id,
                    title: a.title.clone().unwrap_or_else(|| name.clone()),
                }
            } else {
                AgentPlacement::NewChannel
            };
            let mut tuning = mlc_protocol::tuning::AgentTuning::default();
            if let Some(raw) = &a.soul {
                tuning.soul = crate::agentx::soul_arg(raw)?;
            }
            let spec = AgentSpec {
                name,
                provider,
                model,
                system_prompt: a.system,
                permission_mode: mode,
                reasoning_effort: if pragma { Some(PRAGMA.into()) } else { a.effort },
                tuning,
            };
            let info = match c
                .call(Request::SpawnAgent {
                    category: cat.id,
                    spec,
                    placement,
                    initial_prompt: a.prompt,
                })
                .await?
            {
                Response::Agent(i) => i,
                other => return Err(unexpected(&other)),
            };
            if pragma {
                crate::agentx::pragma_notice();
            }
            let rr = locate_room(c, info.room).await.ok();
            if ctx.json {
                out_json(&info);
            } else {
                outln(&format!(
                    "spawned {} ({}) · {} · {} · in {} · branch {}",
                    name_color(&info.spec.name),
                    dim(&format!("ag_{}", info.id)),
                    agent_model(&info.spec),
                    mode_name(info.spec.permission_mode),
                    bold(
                        &rr.as_ref()
                            .map(|r| r.label())
                            .unwrap_or_else(|| format!("ch_{}", info.room.channel))
                    ),
                    info.branch
                ));
            }
            if a.chat {
                let rr = match rr {
                    Some(r) => r,
                    None => locate_room(c, info.room).await?,
                };
                return chat::chat(ctx, c, rr, 20).await;
            }
        }
        AgentCmd::Ls { project, all } => {
            let cat = match project {
                Some(p) => Some(resolve_category(c, &p).await?.id),
                None => None,
            };
            let agents: Vec<AgentInfo> = c
                .agents(cat)
                .await?
                .into_iter()
                .filter(|a| all || a.state != AgentState::Stopped)
                .collect();
            if ctx.json {
                out_json(&agents);
                return Ok(0);
            }
            if agents.is_empty() {
                outln(&dim(
                    "no agents running — start one with `mlc agent spawn <project> -p <provider>`",
                ));
                return Ok(0);
            }
            let labels = room_labels(c, &agents).await?;
            // A SOUL column only when some agent has one: no soul, nothing printed about souls.
            let souls = agents.iter().any(|a| a.spec.tuning.soul_text().is_some());
            let now = now_ms();
            let rows: Vec<Vec<String>> = agents
                .iter()
                .map(|a| {
                    // An agent waiting for a limit's reset shows when it goes on ("waiting until 14:00").
                    let mut row = vec![
                        format!("{} {}", usage::agent_dot(a), name_color(&a.spec.name)),
                        dim(&format!("ag_{}", a.id)),
                        agent_model(&a.spec),
                        usage::agent_state(a, now, usage::Zone::Local),
                        mode_name(a.spec.permission_mode).to_string(),
                        labels.get(&a.room).cloned().unwrap_or_default(),
                        dim(&format!(
                            "{}/{}",
                            tokens(a.input_tokens),
                            tokens(a.output_tokens)
                        )),
                    ];
                    if souls {
                        row.push(dim(&crate::agentx::soul_snippet(&a.spec.tuning).unwrap_or_default()));
                    }
                    row
                })
                .collect();
            let mut heads = vec!["AGENT", "ID", "MODEL", "STATE", "MODE", "ROOM", "TOKENS in/out"];
            if souls {
                heads.push("SOUL");
            }
            out(&table(&heads, &rows));
        }
        AgentCmd::Stop { agent } => {
            let a = resolve_agent(c, &agent).await?;
            let r = c.call(Request::StopAgent { id: a.id }).await?;
            if ctx.json {
                out_json(&r)
            } else {
                outln(&format!("stopped {}", a.spec.name))
            }
        }
        AgentCmd::On { agent } => {
            let a = resolve_agent(c, &agent).await?;
            let sw = c.agent_on(a.id, None).await?;
            return Ok(print_switch(ctx, &sw, "online"));
        }
        AgentCmd::Off { agent, confirm } => {
            let a = resolve_agent(c, &agent).await?;
            let sw = c.agent_off(a.id, confirm).await?;
            return Ok(print_switch(ctx, &sw, "offline"));
        }
        AgentCmd::Status { project } => {
            let cat = match project {
                Some(p) => Some(resolve_category(c, &p).await?.id),
                None => None,
            };
            let entries = c.agent_status(cat).await?;
            if ctx.json {
                out_json(&entries);
                return Ok(0);
            }
            if entries.is_empty() {
                outln(&dim(
                    "no agents yet — start one with `mlc agent spawn <project> -p <provider>`",
                ));
                return Ok(0);
            }
            let agents: Vec<AgentInfo> = entries.iter().map(|e| e.agent.clone()).collect();
            let labels = room_labels(c, &agents).await?;
            let now = now_ms();
            let rows: Vec<Vec<String>> = entries
                .iter()
                .map(|e| {
                    let name = if e.builtin {
                        format!("{} {}", name_color(&e.agent.spec.name), dim("(built-in)"))
                    } else {
                        name_color(&e.agent.spec.name)
                    };
                    let name = if is_pragma(e.agent.spec.reasoning_effort.as_deref()) { format!("{name} {}", dim("· Pragma")) } else { name };
                    let state = lifecycle_colored(e);
                    let state = usage::lifecycle_state(e, &state, now, usage::Zone::Local).unwrap_or(state);
                    let task = usage::hold_task(e, now, usage::Zone::Local).map(|t| yellow(&t)).unwrap_or_else(|| status_task(e));
                    vec![
                        name,
                        dim(&format!("ag_{}", e.agent.id)),
                        state,
                        task,
                        dim(&ago(e.last_active_ms, now)),
                        labels.get(&e.agent.room).cloned().unwrap_or_default(),
                    ]
                })
                .collect();
            out(&table(
                &["AGENT", "ID", "STATE", "TASK", "ACTIVE", "ROOM"],
                &rows,
            ));
        }
        AgentCmd::Mode { agent, mode } => {
            let a = resolve_agent(c, &agent).await?;
            let mode = parse_mode(&mode).map_err(|e| anyhow!(e))?;
            let r = c
                .call(Request::SetPermissionMode { agent: a.id, mode })
                .await?;
            if ctx.json {
                out_json(&r)
            } else {
                outln(&format!("{} is now {}", a.spec.name, bold(mode_name(mode))))
            }
        }
    }
    Ok(0)
}

/// Print what `agent on|off` did; exit code 1 when it needs confirmation or
/// was refused.
fn print_switch(ctx: &Ctx, sw: &lifecycle::AgentSwitch, wanted: &str) -> i32 {
    use lifecycle::SwitchOutcome;
    if ctx.json {
        out_json(sw);
        return match sw.outcome {
            SwitchOutcome::Done { .. } | SwitchOutcome::Unchanged => 0,
            _ => 1,
        };
    }
    let name = name_color(&sw.status.agent.spec.name);
    match &sw.outcome {
        SwitchOutcome::Done { evicted } => {
            outln(&format!("{name} is now {}", lifecycle_colored(&sw.status)));
            if !evicted.is_empty() {
                let ids: Vec<String> = evicted.iter().map(|id| format!("ag_{id}")).collect();
                outln(&dim(&format!(
                    "turned off to stay within the online limit: {}",
                    ids.join(", ")
                )));
            }
            0
        }
        SwitchOutcome::Unchanged => {
            outln(&format!("{name} is already {wanted}"));
            0
        }
        SwitchOutcome::NeedsConfirm { reason } => {
            outln(&yellow(reason));
            outln(&dim("run it again with --confirm to turn it off anyway"));
            1
        }
        SwitchOutcome::Refused { reason } => {
            outln(&red(reason));
            1
        }
    }
}

/// Coloured lifecycle state of a status row (`online · process released`
/// when an idle agent's backend process was let go).
fn lifecycle_colored(e: &lifecycle::AgentStatusEntry) -> String {
    use lifecycle::Lifecycle;
    let label = e.lifecycle.label();
    match e.lifecycle {
        Lifecycle::Busy => cyan(label),
        Lifecycle::OnlineIdle if !e.resident => {
            format!("{} {}", green(label), dim("· process released"))
        }
        Lifecycle::OnlineIdle => green(label),
        Lifecycle::Error => red(label),
        Lifecycle::Offline => dim(label),
    }
}

/// TASK column: the current task, or the error.
fn status_task(e: &lifecycle::AgentStatusEntry) -> String {
    match (&e.current_task, &e.agent.state) {
        (Some(t), _) => t.clone(),
        (None, AgentState::Failed { error }) => red(&truncate_chars(error, 80)),
        _ => String::new(),
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    let line = s.lines().next().unwrap_or("");
    if line.chars().count() <= max {
        return line.to_string();
    }
    let mut t: String = line.chars().take(max - 1).collect();
    t.push('…');
    t
}

// ───────────────────────────── permissions ─────────────────────────────

/// Find a permission by full id or unique id prefix among `perms`.
pub fn find_permission<'a>(
    perms: &'a [PermissionRequest],
    q: &str,
) -> Result<&'a PermissionRequest> {
    let q = q.trim();
    let q = q.strip_prefix("perm_").unwrap_or(q).to_ascii_uppercase();
    if q.is_empty() {
        bail!("empty permission id");
    }
    let hits: Vec<&PermissionRequest> = perms
        .iter()
        .filter(|p| p.id.to_string().starts_with(&q))
        .collect();
    match hits.len() {
        1 => Ok(hits[0]),
        0 => bail!("no pending permission request matches `{q}` (see `mlc perm ls`)"),
        n => bail!("`{q}` matches {n} permission requests; use more characters"),
    }
}

async fn cmd_perm(ctx: &Ctx, c: &Client, cmd: PermCmd) -> Result<i32> {
    match cmd {
        PermCmd::Ls { project, all } => {
            let cat = match project {
                Some(p) => Some(resolve_category(c, &p).await?.id),
                None => None,
            };
            let perms: Vec<PermissionRequest> = permissions(c, cat)
                .await?
                .into_iter()
                .filter(|p| all || p.resolution == PermissionResolution::Pending)
                .collect();
            if ctx.json {
                out_json(&perms);
                return Ok(0);
            }
            if perms.is_empty() {
                outln(&dim("no pending permission requests"));
                return Ok(0);
            }
            let names = Names::new(&c.agents(cat).await.unwrap_or_default());
            let now = now_ms();
            let rows: Vec<Vec<String>> = perms
                .iter()
                .map(|p| {
                    vec![
                        dim(&format!("perm_{}", p.id)),
                        name_color(&names.agent(p.agent)),
                        subject_summary(&p.subject),
                        truncate(&one_line(&p.reason), 50),
                        resolution_text(&p.resolution),
                        dim(&ago(p.created_ms, now)),
                    ]
                })
                .collect();
            out(&table(
                &["ID", "AGENT", "WANTS TO", "WHY", "STATE", "ASKED"],
                &rows,
            ));
            for p in perms.iter().filter(|p| p.resolution == PermissionResolution::Pending) {
                let full = subject_in_full(&p.subject);
                if !full.is_empty() {
                    outln(&format!("\n{} in full:", dim(&format!("perm_{}", p.id))));
                    full.iter().for_each(|l| outln(&format!("  │ {l}")));
                }
            }
            if !all {
                outln(&dim(
                    "answer with `mlc perm allow <id> [--always]` or `mlc perm deny <id>`",
                ));
            }
        }
        PermCmd::Allow { id, scope, always } => {
            let scope = if always {
                PermissionScope::Category
            } else {
                parse_scope(&scope).map_err(|e| anyhow!(e))?
            };
            let p = lookup_permission(c, &id).await?;
            c.call(Request::ResolvePermission {
                id: p.id,
                allow: true,
                scope,
                reason: None,
            })
            .await?;
            if ctx.json {
                out_json(&json!({ "id": p.id, "allowed": true, "scope": scope }));
            } else {
                outln(&format!(
                    "{} allowed {} ({})",
                    green("✓"),
                    subject_summary(&p.subject),
                    scope_words(scope)
                ));
            }
        }
        PermCmd::Deny { id, reason } => {
            let p = lookup_permission(c, &id).await?;
            c.call(Request::ResolvePermission {
                id: p.id,
                allow: false,
                scope: PermissionScope::Once,
                reason: reason.clone(),
            })
            .await?;
            if ctx.json {
                out_json(&json!({ "id": p.id, "allowed": false, "reason": reason }));
            } else {
                outln(&format!(
                    "{} denied {}",
                    red("✗"),
                    subject_summary(&p.subject)
                ));
            }
        }
    }
    Ok(0)
}

async fn lookup_permission(c: &Client, q: &str) -> Result<PermissionRequest> {
    let pending: Vec<PermissionRequest> = permissions(c, None)
        .await?
        .into_iter()
        .filter(|p| p.resolution == PermissionResolution::Pending)
        .collect();
    Ok(find_permission(&pending, q)?.clone())
}

// ───────────────────────────── VCS ─────────────────────────────

pub(crate) async fn branches(c: &Client, category: CategoryId) -> Result<Vec<BranchInfo>> {
    match c.call(Request::Branches { category }).await? {
        Response::Branches(v) => Ok(v),
        other => Err(unexpected(&other)),
    }
}

async fn log(
    c: &Client,
    category: CategoryId,
    branch: Option<String>,
    limit: u32,
) -> Result<Vec<ChangesetInfo>> {
    match c
        .call(Request::Log {
            category,
            branch,
            limit,
        })
        .await?
    {
        Response::Log(v) => Ok(v),
        other => Err(unexpected(&other)),
    }
}

/// Full id, branch name (→ head), or unique hex prefix of a changeset on any branch.
async fn resolve_rev(c: &Client, category: CategoryId, rev: &str) -> Result<ChangesetId> {
    let rev = rev.trim().trim_start_matches("cs_");
    if let Some(id) = ChangesetId::from_hex(&rev.to_ascii_lowercase()) {
        return Ok(id);
    }
    let brs = branches(c, category).await?;
    if let Some(b) = brs.iter().find(|b| b.name == rev) {
        return Ok(b.head);
    }
    let prefix = rev.to_ascii_lowercase();
    if prefix.len() < 4 || !prefix.chars().all(|ch| ch.is_ascii_hexdigit()) {
        bail!("`{rev}` is neither a branch nor a changeset id (give at least 4 hex digits)");
    }
    let mut found: Vec<ChangesetId> = Vec::new();
    for b in &brs {
        if b.head.to_hex().starts_with(&prefix) && !found.contains(&b.head) {
            found.push(b.head);
        }
        for cs in log(c, category, Some(b.name.clone()), 500)
            .await
            .unwrap_or_default()
        {
            if cs.id.to_hex().starts_with(&prefix) && !found.contains(&cs.id) {
                found.push(cs.id);
            }
        }
    }
    match found.len() {
        1 => Ok(found[0]),
        0 => bail!("no changeset starts with `{rev}`"),
        n => bail!("`{rev}` matches {n} changesets; use more digits"),
    }
}

async fn cmd_vcs(ctx: &Ctx, c: &Client, cmd: VcsCmd) -> Result<i32> {
    match cmd {
        VcsCmd::Log {
            project,
            branch,
            limit,
        } => {
            let cat = resolve_category(c, &project).await?;
            let entries = log(c, cat.id, branch, limit).await?;
            if ctx.json {
                out_json(&entries);
                return Ok(0);
            }
            let names = Names::new(&c.agents(Some(cat.id)).await.unwrap_or_default());
            let now = now_ms();
            let mut s = String::new();
            for e in &entries {
                let merge = if e.parents.len() > 1 {
                    dim(" (merge)")
                } else {
                    String::new()
                };
                s.push_str(&format!(
                    "{}  {:>8}  {}  {}{}  {}\n",
                    yellow(&e.id.short()),
                    dim(&ago(e.created_ms, now)),
                    names.author(&e.author),
                    headline(&e.message, 72),
                    merge,
                    dim(&format!("[{}] {}", e.branch, plural(e.files_changed as usize, "file"))),
                ));
            }
            if entries.is_empty() {
                s.push_str(&dim("no changesets\n"));
            }
            out(&s);
        }
        VcsCmd::Branches { project } => {
            let cat = resolve_category(c, &project).await?;
            let brs = branches(c, cat.id).await?;
            if ctx.json {
                out_json(&brs);
                return Ok(0);
            }
            let names = Names::new(&c.agents(Some(cat.id)).await.unwrap_or_default());
            let rows: Vec<Vec<String>> = brs
                .iter()
                .map(|b| {
                    vec![
                        bold(&b.name),
                        yellow(&b.head.short()),
                        b.owner
                            .map(|o| name_color(&names.agent(o)))
                            .unwrap_or_else(|| dim("-")),
                    ]
                })
                .collect();
            out(&table(&["BRANCH", "HEAD", "OWNER"], &rows));
        }
        VcsCmd::Diff { project, rev, stat } => {
            let cat = resolve_category(c, &project).await?;
            let id = resolve_rev(c, cat.id, &rev).await?;
            let changes = match c
                .call(Request::Diff {
                    category: cat.id,
                    changeset: id,
                })
                .await?
            {
                Response::Diff(v) => v,
                other => return Err(unexpected(&other)),
            };
            if ctx.json {
                out_json(&changes);
                return Ok(0);
            }
            let mut s = String::new();
            for f in &changes {
                s.push_str(&format!("{} {}\n", change_letter(f.kind), bold(&printable(&f.path))));
                if !stat && let Some(d) = &f.diff {
                    s.push_str(&diff_colored(d));
                }
            }
            if changes.is_empty() {
                s.push_str(&dim("no changes\n"));
            }
            out(&s);
        }
        VcsCmd::Merge {
            project,
            branch,
            into,
        } => {
            let cat = resolve_category(c, &project).await?;
            let target = into.clone().unwrap_or_else(|| "main".into());
            let (head, conflicts, waiting) = match c
                .call(Request::Merge {
                    category: cat.id,
                    branch: branch.clone(),
                    into,
                })
                .await?
            {
                Response::Merged {
                    head,
                    conflicts,
                    merge,
                } => (head, conflicts, merge),
                other => return Err(unexpected(&other)),
            };
            if ctx.json {
                out_json(&json!({ "head": head, "conflicts": conflicts, "merge": waiting }));
            } else if waiting.is_none() {
                outln(&format!(
                    "merged {} into {} → {}",
                    bold(&branch),
                    bold(&target),
                    yellow(&head.short())
                ));
            } else {
                // The merge waits for a decision per file; `target` did not move.
                outln(&yellow(&format!(
                    "merging {} into {} waits for a decision on {}; {} is unchanged:",
                    bold(&branch),
                    bold(&target),
                    plural(conflicts.len(), "file"),
                    bold(&target)
                )));
                for f in &conflicts {
                    outln(&format!("  {} {}", paint("1;31", "C"), printable(f)));
                }
                outln(&dim(&format!(
                    "settle it with: mlc merge {}{} --project {}",
                    vcs::word(&branch),
                    if target == "main" { String::new() } else { format!(" --into {}", vcs::word(&target)) },
                    vcs::word(&project),
                )));
                return Ok(2);
            }
        }
        VcsCmd::Undo { project, branch, change } => {
            let cat = resolve_category(c, &project).await?;
            let b = branch.clone().unwrap_or_else(|| "main".into());
            let what = change.as_ref().map_or_else(|| "the last change".to_string(), |c| format!("change {c}"));
            let (category, project_name, named) = (cat.id, cat.name, change.is_some());
            let request = match change {
                Some(change) => Request::UndoChange { category, branch, change },
                None => Request::VcsUndo { category, branch },
            };
            let head = match c.call(request).await? {
                Response::Undone { head } => head,
                other => return Err(unexpected(&other)),
            };
            if ctx.json {
                out_json(&head);
            } else if head.id == ChangesetId::NULL {
                outln(&format!(
                    "undid {what} on {}; it has no changes now",
                    bold(&b)
                ));
            } else {
                outln(&format!(
                    "undid {what} on {} → {}  {}",
                    bold(&b),
                    yellow(&head.id.short()),
                    headline(&head.message, 72)
                ));
                if named {
                    outln(&dim(&format!("Bring it back: {}", vcs::undo_command(&project_name, &b, &head.id))));
                }
            }
        }
        VcsCmd::Deleted { project } => {
            let cat = resolve_category(c, &project).await?;
            let list = match c
                .call(Request::DeletedBranches { category: cat.id })
                .await?
            {
                Response::DeletedBranches(v) => v,
                other => return Err(unexpected(&other)),
            };
            if ctx.json {
                out_json(&list);
                return Ok(0);
            }
            if list.is_empty() {
                outln(&dim("no deleted branches to recover"));
                return Ok(0);
            }
            let now = now_ms();
            let rows: Vec<Vec<String>> = list
                .iter()
                .map(|d| {
                    let last = match &d.last_change {
                        Some(cs) => format!(
                            "{}  {}",
                            yellow(&cs.id.short()),
                            headline(&cs.message, 60)
                        ),
                        None => dim("no changes"),
                    };
                    vec![bold(&d.name), dim(&ago(d.deleted_ms, now)), last]
                })
                .collect();
            out(&table(&["BRANCH", "DELETED", "LAST CHANGE"], &rows));
            outln(&dim(&format!(
                "bring one back with: mlc vcs recover {project} <branch>"
            )));
        }
        VcsCmd::Recover { project, branch } => {
            let cat = resolve_category(c, &project).await?;
            let b = match c
                .call(Request::RecoverBranch {
                    category: cat.id,
                    name: branch,
                })
                .await?
            {
                Response::BranchRecovered(b) => b,
                other => return Err(unexpected(&other)),
            };
            if ctx.json {
                out_json(&b);
            } else if b.head == ChangesetId::NULL {
                outln(&format!("recovered {} (it has no changes)", bold(&b.name)));
            } else {
                outln(&format!(
                    "recovered {} at {}",
                    bold(&b.name),
                    yellow(&b.head.short())
                ));
            }
        }
        VcsCmd::Remote { project, url } => return hub::remote(ctx, c, &project, url).await,
        VcsCmd::Push { project, branch, force } => return hub::push(ctx, c, project, branch, force).await,
        VcsCmd::Pull { project, branch, force } => return hub::pull(ctx, c, project, branch, force).await,
        VcsCmd::Export { project, branch } => {
            let cat = resolve_category(c, &project).await?;
            let b = branch.clone().unwrap_or_else(|| "main".into());
            let r = c
                .call(Request::ExportGit {
                    category: cat.id,
                    branch,
                })
                .await?;
            if ctx.json {
                out_json(&r);
            } else {
                let detail = match &r {
                    Response::Exported { sha, .. } => format!(" → {}", &sha[..sha.len().min(12)]),
                    _ => String::new(),
                };
                outln(&format!(
                    "exported {} to git branch malachite/{} in {}{}",
                    bold(&b),
                    b,
                    tilde(&cat.root),
                    detail
                ));
            }
        }
        // ── your own changes in the project folder (vcs.rs) ──
        cmd @ (VcsCmd::Status { .. } | VcsCmd::Commit { .. } | VcsCmd::Sync { .. }) => return vcs::cmd(ctx, c, cmd).await,
        // ── merges waiting for decisions (crate::merges) ──
        cmd @ (VcsCmd::Conflicts { .. }
        | VcsCmd::Pick { .. }
        | VcsCmd::Show { .. }
        | VcsCmd::Finish { .. }
        | VcsCmd::Abort { .. }) => return crate::merges::cmd(ctx, c, cmd).await,
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn perm(id: PermissionId) -> PermissionRequest {
        PermissionRequest {
            id,
            agent: AgentId::new(),
            category: CategoryId::new(),
            subject: PermissionSubject::Network { host: "x".into() },
            reason: String::new(),
            signature: String::new(),
            resolution: PermissionResolution::Pending,
            created_ms: 0,
            deadline_ms: None,
            decided_by_timeout: false,
            recommended: None,
        }
    }

    #[test]
    fn permission_prefix_lookup() {
        let a: PermissionId = "01JAAAAAAAAAAAAAAAAAAAAAAA".parse().unwrap();
        let b: PermissionId = "01JBBBBBBBBBBBBBBBBBBBBBBB".parse().unwrap();
        let perms = vec![perm(a), perm(b)];
        assert_eq!(find_permission(&perms, "01ja").unwrap().id, a);
        assert_eq!(find_permission(&perms, &format!("perm_{b}")).unwrap().id, b);
        assert!(
            find_permission(&perms, "01J")
                .unwrap_err()
                .to_string()
                .contains("matches 2")
        );
        assert!(find_permission(&perms, "zz").is_err());
        assert!(find_permission(&perms, "").is_err());
    }

    #[test]
    fn setting_values() {
        assert_eq!(parse_setting_value("[1,2]"), json!([1, 2]));
        assert_eq!(parse_setting_value("hello"), json!("hello"));
        assert_eq!(parse_setting_value("\"x\""), json!("x"));
    }

    #[test]
    fn agent_names() {
        assert_eq!(default_agent_name(&ProviderId::ClaudeCode), "claude");
        assert_eq!(
            default_agent_name(&ProviderId::Custom("mock".into())),
            "mock"
        );
    }
}
