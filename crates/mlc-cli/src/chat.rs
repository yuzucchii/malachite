//! `send`, `tail` and the interactive `chat` REPL.
//!
//! `send --wait`, `tail -f` and `chat` are follow modes: their setup runs under
//! the one-shot deadline, then they end after the idle limit without activity
//! (an event shown, a line typed) or after `--for` (see [`crate::lifetime`]).

use crate::commands::{Ctx, read_stdin};
use crate::daemon::CALL_TIMEOUT;
use crate::format::*;
use crate::lifetime::{self, human};
use crate::live::LiveRenderer;
use crate::room::*;
use crate::style::*;
use crate::{out, out_json, outln};
use anyhow::{Result, bail};
use mlc_client::Client;
use mlc_protocol::timeline::project;
use mlc_protocol::*;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;

/// Quiet period after the last agent message finished before `send --wait` returns.
const WAIT_GRACE: Duration = Duration::from_millis(1500);

/// A request made from inside a follow loop, bounded by the one-shot deadline.
async fn call_bounded(c: &Client, req: Request) -> Result<Response> {
    match tokio::time::timeout(CALL_TIMEOUT, c.call(req)).await {
        Ok(r) => Ok(r?),
        Err(_) => bail!("mlcd did not answer within {}", human(CALL_TIMEOUT)),
    }
}

/// The newest part of a room: its messages in order (turns that reach in from earlier included) and the floor for
/// [`project`]. An mlcd without `live-turn.v1` gives plain history, which draws as it always did.
struct Page {
    msgs: Vec<Message>,
    floor: u64,
}

async fn history(c: &Client, room: Room, limit: u32) -> Result<Page> {
    let live_turn = c.daemon_build().is_some_and(|b| b.provides(build::caps::LIVE_TURN_V1));
    let req = if live_turn {
        Request::RoomPage { room, before: None, limit }
    } else {
        Request::History { room, before: None, limit }
    };
    match call_bounded(c, req).await? {
        Response::RoomPage(p) => {
            let floor = p.floor();
            Ok(Page { msgs: p.into_messages(), floor })
        }
        Response::Messages(msgs) => Ok(Page { msgs, floor: 0 }),
        other => Err(unexpected(&other)),
    }
}

/// JSON: whole messages. Text: the room as it reads, a turn divided where others spoke, running turns last.
fn print_history(ctx: &Ctx, page: &Page, names: &Names) {
    let mut s = String::new();
    if ctx.json {
        for m in &page.msgs {
            s.push_str(&serde_json::to_string(m).unwrap_or_default());
            s.push('\n');
        }
    } else {
        for seg in project(&page.msgs, page.floor) {
            s.push_str(&segment_block(&page.msgs, &seg, names, ctx.verbose));
        }
    }
    out(&s);
}

/// What a line typed into `chat` means.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChatInput {
    Empty,
    /// Answer to the oldest pending permission prompt.
    Answer {
        allow: bool,
        scope: PermissionScope,
    },
    Quit,
    Help,
    Cancel,
    Mode(String),
    Perms,
    History(u32),
    Agents,
    Unknown(String),
    Send(String),
}

/// Parse a typed line. `has_pending` enables the y/a/g/n permission answers.
pub fn parse_chat_input(line: &str, has_pending: bool) -> ChatInput {
    let t = line.trim();
    if t.is_empty() {
        return ChatInput::Empty;
    }
    if has_pending {
        match t.to_ascii_lowercase().as_str() {
            "y" | "yes" | "once" => {
                return ChatInput::Answer {
                    allow: true,
                    scope: PermissionScope::Once,
                };
            }
            "a" | "always" => {
                return ChatInput::Answer {
                    allow: true,
                    scope: PermissionScope::Category,
                };
            }
            "g" | "global" => {
                return ChatInput::Answer {
                    allow: true,
                    scope: PermissionScope::Global,
                };
            }
            "n" | "no" | "deny" => {
                return ChatInput::Answer {
                    allow: false,
                    scope: PermissionScope::Once,
                };
            }
            _ => {}
        }
    }
    if let Some(rest) = t.strip_prefix("//") {
        return ChatInput::Send(format!("/{rest}"));
    }
    let Some(cmd) = t.strip_prefix('/') else {
        return ChatInput::Send(t.to_string());
    };
    let mut it = cmd.split_whitespace();
    let name = it.next().unwrap_or("");
    let arg = it.collect::<Vec<_>>().join(" ");
    match name {
        "q" | "quit" | "exit" => ChatInput::Quit,
        "h" | "help" | "?" => ChatInput::Help,
        "c" | "cancel" | "stop" => ChatInput::Cancel,
        "mode" => ChatInput::Mode(arg),
        "perms" | "permissions" => ChatInput::Perms,
        "history" => ChatInput::History(arg.parse().unwrap_or(20)),
        "agents" | "who" => ChatInput::Agents,
        other => ChatInput::Unknown(other.to_string()),
    }
}

const CHAT_HELP: &str = "\
  type a message and press Enter to send it to the room
  y / a / g / n   answer the pending permission (once / always for this project / global / deny)
  /cancel         cancel the agent's running turn (also Ctrl-C)
  /mode <m>       set the agent's permission mode (read-only | workspace-write | full-auto)
  /perms          list pending permission prompts
  /history [n]    show the last n messages
  /agents         who lives in this room
  /quit           leave (also Ctrl-D)
  //text          send a message starting with /";

// ───────────────────────────── send ─────────────────────────────

/// Exit code of `send` when the message is in the room but an agent it was for did not get it.
pub const EXIT_NOT_DELIVERED: i32 = 3;

/// Who did not get a message that was for them, and what to do: one line each. Empty when it arrived, or was for nobody.
fn missed(sent: &mention::PostResult, agents: &[AgentInfo]) -> Vec<String> {
    let mut lines = Vec::new();
    for m in &sent.mentions {
        match m {
            mention::MentionOutcome::Offline { agent, name, .. } => lines.push(match agents.iter().find(|a| a.id == *agent) {
                Some(a) => mention::not_reached(a),
                None => format!("{name} did not get this message."),
            }),
            mention::MentionOutcome::Unknown { error, .. } if !sent.reached() => lines.push(error.clone()),
            _ => {}
        }
    }
    if let routing::RouteOutcome::Unavailable { reason } = &sent.route {
        lines.extend(reason.lines().map(str::to_string));
    }
    lines
}

/// Who got a message somewhere else than where it was written: agents answer in their own room, and a message that names
/// agents goes to them alone.
struct Elsewhere {
    lines: Vec<String>,
    /// Nobody who lives in the room has it, so no answer comes there.
    all: bool,
}

fn elsewhere(sent: &mention::PostResult, agents: &[AgentInfo], room: Room) -> Elsewhere {
    let named = sent.mentions.iter().filter_map(|m| match m {
        mention::MentionOutcome::Routed { agent, .. } => Some(*agent),
        _ => None,
    });
    let ruled = match &sent.route {
        routing::RouteOutcome::DefaultAgent { agent, .. } | routing::RouteOutcome::Chordinator { agent } => Some(*agent),
        _ => None,
    };
    let got: Vec<AgentId> = named.chain(ruled).collect();
    let (here, away): (Vec<&AgentInfo>, Vec<&AgentInfo>) = agents.iter().filter(|a| got.contains(&a.id)).partition(|a| a.room == room);
    let at = |a: &AgentInfo| format!("@{}", mention::handle(&a.spec.name));
    let mut lines: Vec<String> =
        away.iter().map(|a| format!("{} got this message and answers in its own room: mlc tail -f {}", a.spec.name, at(a))).collect();
    if !away.is_empty() && matches!(sent.route, routing::RouteOutcome::Addressed) {
        let passed = agents.iter().filter(|a| a.room == room && a.state.lifecycle().is_online() && !got.contains(&a.id));
        lines.extend(passed.map(|a| {
            format!("{} did not: a message with @names goes to those agents alone. Name {} too, or write the other name without the @.", a.spec.name, at(a))
        }));
    }
    Elsewhere { all: here.is_empty() && !away.is_empty(), lines }
}

pub async fn send(ctx: &Ctx, c: &Client, room: &str, text: Vec<String>, wait: bool) -> Result<i32> {
    let text = if text.len() == 1 && text[0] == "-" {
        read_stdin(ctx).await?
    } else {
        text.join(" ")
    };
    let text = text.trim_end().to_string();
    if text.trim().is_empty() {
        bail!("refusing to send an empty message");
    }
    let rr = resolve_room(c, room).await?;
    let mut events = c.events();
    let mut renderer = None;
    let agents = c.agents(Some(rr.category.id)).await?;
    if wait {
        c.call(Request::Subscribe {
            category: Some(rr.category.id),
        })
        .await?;
        let mut r =
            LiveRenderer::new(Some(rr.room()), Some(rr.category.id), &agents).json(ctx.json);
        r.expect_own(&text);
        renderer = Some(r);
    }
    let sent = c.post_message(rr.room(), text, vec![]).await?;
    let missed = missed(&sent, &agents);
    let code = if missed.is_empty() { 0 } else { EXIT_NOT_DELIVERED };
    let elsewhere = elsewhere(&sent, &agents, rr.room());
    // Without anybody here who has it there is no reply to wait for.
    let renderer = renderer.filter(|_| (code == 0 || sent.reached()) && !elsewhere.all);
    if renderer.is_none() {
        if ctx.json {
            out_json(&serde_json::json!({
                "room": rr.room(), "label": rr.label(), "message": sent.message,
                "delivered": code == 0, "mentions": sent.mentions, "route": sent.route,
            }));
        } else {
            let what = if code == 0 || sent.reached() { "sent to" } else { "not delivered, only kept in" };
            let id = dim(&format!("msg_{}", sent.message.id));
            outln(&format!("{what} {} ({id})", bold(&rr.label())));
        }
    }
    for line in &missed {
        eprintln!("{}", yellow(line));
    }
    for line in &elsewhere.lines {
        eprintln!("{}", dim(line));
    }
    if code != 0 {
        eprintln!("{}", dim("It is not handed over later: send it again after that."));
    }
    let Some(mut r) = renderer else { return Ok(code) };
    if r.answering_agents().is_empty() {
        eprintln!(
            "{}",
            dim(&format!(
                "no agent lives in {}; not waiting for a reply",
                rr.label()
            ))
        );
        return Ok(code);
    }
    let mut life = ctx.clock.enter_follow();
    loop {
        let (seen, finished) = r.agent_message_counts();
        let done = seen > 0
            && finished >= seen
            && r.streaming().is_empty()
            && r.pending_permission().is_none();
        tokio::select! {
            ev = events.recv() => match ev {
                Ok(e) => life.show(&r.on_event(&e)),
                Err(RecvError::Lagged(n)) => life.show(&r.on_event(&Event::Lagged { skipped: n })),
                Err(RecvError::Closed) => bail!("connection to mlcd closed"),
            },
            _ = c.closed() => {
                out(&r.flush_line());
                bail!("connection to mlcd closed");
            }
            _ = tokio::time::sleep(WAIT_GRACE), if done => break,
            _ = life.expired() => {
                out(&r.flush_line());
                eprintln!("{} stopped waiting for the reply: {}", red("error:"), life.reason());
                return Ok(lifetime::EXIT_TIMED_OUT);
            }
            _ = tokio::signal::ctrl_c() => {
                out(&r.flush_line());
                for id in r.streaming() {
                    let _ = call_bounded(c, Request::CancelMessage { id }).await;
                }
                eprintln!("{}", dim("cancelled"));
                return Ok(130);
            }
        }
    }
    out(&r.flush_line());
    Ok(code)
}

// ───────────────────────────── tail ─────────────────────────────

pub async fn tail(ctx: &Ctx, c: &Client, room: &str, follow: bool, limit: u32) -> Result<i32> {
    let rr = resolve_room(c, room).await?;
    let mut events = c.events();
    if follow {
        c.call(Request::Subscribe {
            category: Some(rr.category.id),
        })
        .await?;
    }
    let agents = c.agents(Some(rr.category.id)).await?;
    let names = Names::new(&agents);
    let page = history(c, rr.room(), limit).await?;
    if !follow {
        if ctx.json {
            out_json(&page.msgs);
        } else {
            if page.msgs.is_empty() {
                eprintln!("{}", dim(&format!("{} has no messages yet", rr.label())));
            }
            print_history(ctx, &page, &names);
        }
        return Ok(0);
    }
    print_history(ctx, &page, &names);
    let mut r = LiveRenderer::new(Some(rr.room()), Some(rr.category.id), &agents).json(ctx.json);
    for m in &page.msgs {
        r.adopt(m);
    }
    let mut life = ctx.clock.enter_follow();
    if !ctx.json {
        eprintln!(
            "{}",
            dim(&format!(
                "following {} — Ctrl-C to stop ({})",
                rr.label(),
                life.ends_hint()
            ))
        );
    }
    loop {
        tokio::select! {
            ev = events.recv() => match ev {
                Ok(e) => life.show(&r.on_event(&e)),
                Err(RecvError::Lagged(n)) => life.show(&r.on_event(&Event::Lagged { skipped: n })),
                Err(RecvError::Closed) => {
                    out(&r.flush_line());
                    bail!("connection to mlcd closed");
                }
            },
            _ = c.closed() => {
                out(&r.flush_line());
                bail!("connection to mlcd closed");
            }
            _ = life.expired() => {
                out(&r.flush_line());
                eprintln!("{}", dim(&format!("stopped following {}: {}", rr.label(), life.reason())));
                return Ok(0);
            }
            _ = tokio::signal::ctrl_c() => {
                out(&r.flush_line());
                return Ok(0);
            }
        }
    }
}

// ───────────────────────────── chat ─────────────────────────────

fn spawn_stdin_reader() -> mpsc::UnboundedReceiver<String> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("mlc-stdin".into())
        .spawn(move || {
            use std::io::BufRead;
            let stdin = std::io::stdin();
            for line in stdin.lock().lines() {
                match line {
                    Ok(l) => {
                        if tx.send(l).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        })
        .ok();
    rx
}

pub async fn chat(ctx: &Ctx, c: &Client, rr: ResolvedRoom, limit: u32) -> Result<i32> {
    let room = rr.room();
    let mut events = c.events();
    c.call(Request::Subscribe {
        category: Some(rr.category.id),
    })
    .await?;
    let agents = c.agents(Some(rr.category.id)).await?;
    let names = Names::new(&agents);
    let page = history(c, room, limit).await?;
    print_history(ctx, &page, &names);
    let mut r = LiveRenderer::new(Some(room), Some(rr.category.id), &agents)
        .interactive(true)
        .json(ctx.json);
    for m in &page.msgs {
        r.adopt(m);
    }
    // Permissions raised before we attached.
    if let Ok(Response::Permissions(perms)) = call_bounded(
        c,
        Request::ListPermissions {
            category: Some(rr.category.id),
        },
    )
    .await
    {
        for p in perms
            .into_iter()
            .filter(|p| p.resolution == PermissionResolution::Pending)
        {
            out(&r.on_event(&Event::PermissionRequested(p)));
        }
    }
    let mut life = ctx.clock.enter_follow();
    if !ctx.json {
        let who: Vec<String> = agents
            .iter()
            .filter(|a| a.room == room && a.state != AgentState::Stopped)
            .map(|a| {
                format!(
                    "{} ({}, {})",
                    a.spec.name,
                    agent_model(&a.spec),
                    mode_name(a.spec.permission_mode)
                )
            })
            .collect();
        let with = if who.is_empty() {
            "no agent here".to_string()
        } else {
            format!("with {}", who.join(", "))
        };
        eprintln!(
            "{}",
            dim(&format!(
                "chatting in {} {with} — /help for commands, Ctrl-D to leave ({})",
                rr.label(),
                life.ends_hint()
            ))
        );
    }

    let mut lines = spawn_stdin_reader();
    let (err_tx, mut err_rx) = mpsc::unbounded_channel::<String>();
    loop {
        tokio::select! {
            ev = events.recv() => match ev {
                Ok(e) => life.show(&r.on_event(&e)),
                Err(RecvError::Lagged(n)) => life.show(&r.on_event(&Event::Lagged { skipped: n })),
                Err(RecvError::Closed) => {
                    out(&r.flush_line());
                    bail!("connection to mlcd closed");
                }
            },
            _ = c.closed() => {
                out(&r.flush_line());
                bail!("connection to mlcd closed");
            }
            _ = life.expired() => {
                out(&r.flush_line());
                eprintln!("{}", dim(&format!("left {}: {}", rr.label(), life.reason())));
                break;
            }
            Some(e) = err_rx.recv() => {
                life.touch();
                out(&r.flush_line());
                eprintln!("{} {e}", red("error:"));
            }
            line = lines.recv() => {
                let Some(line) = line else { break };
                life.touch();
                match parse_chat_input(&line, r.pending_permission().is_some()) {
                    ChatInput::Empty => {}
                    ChatInput::Quit => break,
                    ChatInput::Help => outln(&dim(&format!(
                        "{CHAT_HELP}\n  this chat {}",
                        life.ends_hint()
                    ))),
                    ChatInput::Answer { allow, scope } => {
                        if let Some(p) = r.pending_permission().cloned() {
                            r.forget_permission(p.id);
                            let reason = if allow { None } else { Some("denied from mlc chat".to_string()) };
                            spawn_call(c, &err_tx, Request::ResolvePermission { id: p.id, allow, scope, reason });
                        }
                    }
                    ChatInput::Cancel => {
                        let ids = r.streaming();
                        if ids.is_empty() {
                            outln(&dim("nothing is running"));
                        }
                        for id in ids {
                            spawn_call(c, &err_tx, Request::CancelMessage { id });
                        }
                    }
                    ChatInput::Mode(m) => match parse_mode(&m) {
                        Ok(mode) => {
                            let ids = r.room_agents();
                            if ids.is_empty() {
                                outln(&dim("no agent lives in this room"));
                            }
                            for agent in ids {
                                spawn_call(c, &err_tx, Request::SetPermissionMode { agent, mode });
                            }
                            if !r.room_agents().is_empty() {
                                outln(&dim(&format!("· mode → {}", mode_name(mode))));
                            }
                        }
                        Err(e) => eprintln!("{} {e}", red("error:")),
                    },
                    ChatInput::Perms => {
                        let pend: Vec<String> = r
                            .pending_permissions()
                            .map(|p| format!("  {} {} wants to {}", dim(&format!("perm_{}", p.id)), r.names.agent(p.agent), subject_summary(&p.subject)))
                            .collect();
                        if pend.is_empty() { outln(&dim("no pending permissions")) } else { outln(&pend.join("\n")) }
                    }
                    ChatInput::History(n) => match history(c, room, n).await {
                        Ok(page) => {
                            out(&r.flush_line());
                            print_history(ctx, &page, &r.names);
                        }
                        Err(e) => eprintln!("{} {e:#}", red("error:")),
                    },
                    ChatInput::Agents => {
                        let mut s = String::new();
                        if let Ok(Ok(all)) = tokio::time::timeout(CALL_TIMEOUT, c.agents(Some(rr.category.id))).await {
                            for a in all.iter().filter(|a| a.room == room) {
                                s.push_str(&format!(
                                    "  {} {} {} · {} · {}\n",
                                    state_dot(&a.state),
                                    name_color(&a.spec.name),
                                    state_colored(&a.state),
                                    agent_model(&a.spec),
                                    mode_name(a.spec.permission_mode)
                                ));
                            }
                        }
                        if s.is_empty() { outln(&dim("no agent lives in this room")) } else { out(&s) }
                    }
                    ChatInput::Unknown(cmd) => {
                        eprintln!("{} unknown command /{cmd} (try /help; use //text to send a message starting with /)", red("error:"));
                    }
                    ChatInput::Send(text) => {
                        r.expect_own(&text);
                        spawn_call(c, &err_tx, Request::SendMessage { room, text });
                    }
                }
            }
            _ = tokio::signal::ctrl_c() => {
                life.touch();
                let ids = r.streaming();
                if ids.is_empty() {
                    break;
                }
                out(&r.flush_line());
                outln(&dim("· cancelling (Ctrl-C again to leave)"));
                for id in ids {
                    spawn_call(c, &err_tx, Request::CancelMessage { id });
                }
            }
        }
    }
    out(&r.flush_line());
    Ok(0)
}

/// Fire a request without blocking the REPL; errors come back on `err_tx`.
fn spawn_call(c: &Client, err_tx: &mpsc::UnboundedSender<String>, req: Request) {
    let c = c.clone();
    let err_tx = err_tx.clone();
    tokio::spawn(async move {
        if let Err(e) = call_bounded(&c, req).await {
            let _ = err_tx.send(format!("{e:#}"));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_input_parsing() {
        assert_eq!(parse_chat_input("  ", false), ChatInput::Empty);
        assert_eq!(parse_chat_input("y", false), ChatInput::Send("y".into()));
        assert_eq!(
            parse_chat_input("Y", true),
            ChatInput::Answer {
                allow: true,
                scope: PermissionScope::Once
            }
        );
        assert_eq!(
            parse_chat_input("a", true),
            ChatInput::Answer {
                allow: true,
                scope: PermissionScope::Category
            }
        );
        assert_eq!(
            parse_chat_input("g", true),
            ChatInput::Answer {
                allow: true,
                scope: PermissionScope::Global
            }
        );
        assert_eq!(
            parse_chat_input("no", true),
            ChatInput::Answer {
                allow: false,
                scope: PermissionScope::Once
            }
        );
        assert_eq!(
            parse_chat_input("yes please do", true),
            ChatInput::Send("yes please do".into())
        );
        assert_eq!(parse_chat_input("/quit", false), ChatInput::Quit);
        assert_eq!(
            parse_chat_input("/mode full-auto", false),
            ChatInput::Mode("full-auto".into())
        );
        assert_eq!(parse_chat_input("/history 5", false), ChatInput::History(5));
        assert_eq!(parse_chat_input("/history", false), ChatInput::History(20));
        assert_eq!(
            parse_chat_input("//etc/hosts?", false),
            ChatInput::Send("/etc/hosts?".into())
        );
        assert_eq!(
            parse_chat_input("/frob", false),
            ChatInput::Unknown("frob".into())
        );
        assert_eq!(
            parse_chat_input("  hello  ", false),
            ChatInput::Send("hello".into())
        );
    }
}
