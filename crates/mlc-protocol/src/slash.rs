//! Slash commands typed in the composer (docs/specs/agentic-ui.md).
//!
//! ```text
//! /agent on @name              bring an agent online
//! /agent off @name [--confirm] take it offline (--confirm: even while busy)
//! /agent status                every agent with state and current task
//! /schedule add "<cron>" "<command>" [#channel | @agent] "<label>"
//! /schedule list
//! /schedule remove <id> | pause <id> | resume <id>
//! ```
//!
//! [`parse`] turns a line into a [`SlashCommand`]; it returns `None` for text
//! that is not one of these commands (so `/usr/bin is slow` stays a message).
//! Arguments are split on whitespace; `"…"` (with `\"` and `\\` escapes) and
//! `'…'` (literal) group words. The cron expression is validated here.
//! [`SlashCommand::into_request`] maps a command onto the request the UI and
//! the CLI send.

use crate::cron::CronExpr;
use crate::ids::{CategoryId, ChannelId};
use crate::lifecycle::AgentRef;
use crate::rpc::Request;
use crate::schedule::{NewSchedule, ScheduleId, ScheduleTarget};
use crate::subzero::SzRequest;

/// `/skill:command args`: a command of a loaded skill (docs/specs/skills.md). [`parse`] does not know it (it answers
/// `None`, so the line stays a message); the daemon expands it for the agent. The same function as
/// [`crate::skills::parse_invocation`].
pub fn parse_skill_invocation(line: &str) -> Option<crate::skills::SkillInvocation> { crate::skills::parse_invocation(line) }

/// A parsed slash command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlashCommand {
    AgentOn { name: String },
    AgentOff { name: String, confirm: bool },
    AgentStatus,
    ScheduleAdd { cron: String, command: String, target: SlashTarget, label: String },
    ScheduleList,
    ScheduleRemove { id: ScheduleId },
    SchedulePause { id: ScheduleId },
    ScheduleResume { id: ScheduleId },
}

/// `[#channel | @agent]` of `/schedule add`, by name (resolved by [`SlashCommand::into_request`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlashTarget {
    None,
    Channel(String),
    Agent(String),
}

/// Why a line could not be parsed. The message is meant to be shown as is.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SlashError(pub String);

/// One line of the composer's command list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlashHelp {
    pub usage: &'static str,
    pub about: &'static str,
}

/// Every command, for the composer's suggestions and `/help`-style listings.
pub const COMMANDS: &[SlashHelp] = &[
    SlashHelp { usage: "/agent on @name", about: "Bring an agent online" },
    SlashHelp { usage: "/agent off @name", about: "Take an agent offline (its history stays)" },
    SlashHelp { usage: "/agent status", about: "Every agent with its state and current task" },
    SlashHelp { usage: "/schedule add \"<cron>\" \"<command>\" [#channel | @agent] \"<label>\"", about: "Run a bash command on a schedule" },
    SlashHelp { usage: "/schedule list", about: "Every schedule with its last run" },
    SlashHelp { usage: "/schedule remove <id>", about: "Delete a schedule" },
    SlashHelp { usage: "/schedule pause <id>", about: "Stop a schedule from firing" },
    SlashHelp { usage: "/schedule resume <id>", about: "Let a paused schedule fire again" },
];

const AGENT_USAGE: &str = "usage: /agent on @name | /agent off @name [--confirm] | /agent status";
const SCHEDULE_USAGE: &str =
    "usage: /schedule add \"<cron>\" \"<command>\" [#channel | @agent] \"<label>\" | /schedule list | /schedule remove|pause|resume <id>";

#[derive(Clone, Debug, PartialEq, Eq)]
struct Arg {
    text: String,
    quoted: bool,
}

fn split_args(s: &str) -> Result<Vec<Arg>, SlashError> {
    let mut out = Vec::new();
    let mut chars = s.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        let Some(&c) = chars.peek() else { break };
        let mut text = String::new();
        let mut quoted = false;
        if c == '"' || c == '\'' {
            chars.next();
            quoted = true;
            let mut closed = false;
            while let Some(ch) = chars.next() {
                if ch == c {
                    closed = true;
                    break;
                }
                if c == '"' && ch == '\\' && matches!(chars.peek(), Some('"' | '\\')) {
                    text.push(chars.next().unwrap_or('\\'));
                    continue;
                }
                text.push(ch);
            }
            if !closed {
                return Err(SlashError(format!("missing closing {c} quote")));
            }
            if chars.peek().is_some_and(|c| !c.is_whitespace()) {
                return Err(SlashError(format!("put a space after the closing {c} quote")));
            }
        } else {
            while let Some(&ch) = chars.peek() {
                if ch.is_whitespace() {
                    break;
                }
                text.push(ch);
                chars.next();
            }
        }
        out.push(Arg { text, quoted });
    }
    Ok(out)
}

fn agent_name(arg: Option<&Arg>, verb: &str) -> Result<String, SlashError> {
    let a = arg.ok_or_else(|| SlashError(format!("which agent? /agent {verb} @name")))?;
    let name = a.text.trim();
    let name = name.strip_prefix('@').unwrap_or(name).trim();
    if name.is_empty() {
        return Err(SlashError(format!("which agent? /agent {verb} @name")));
    }
    Ok(name.to_string())
}

fn schedule_id(args: &[Arg], verb: &str) -> Result<ScheduleId, SlashError> {
    match args {
        [] => Err(SlashError(format!("which schedule? /schedule {verb} <id> (see /schedule list)"))),
        [id] => id.text.parse().map_err(SlashError),
        _ => Err(SlashError(format!("/schedule {verb} takes one id"))),
    }
}

fn parse_agent(args: &[Arg]) -> Result<SlashCommand, SlashError> {
    let sub = args.first().map(|a| a.text.to_lowercase());
    match sub.as_deref() {
        Some("on") => {
            let name = agent_name(args.get(1), "on")?;
            if args.len() > 2 {
                return Err(SlashError("/agent on takes one agent".into()));
            }
            Ok(SlashCommand::AgentOn { name })
        }
        Some("off") => {
            let name = agent_name(args.get(1), "off")?;
            let mut confirm = false;
            for a in &args[2..] {
                match a.text.as_str() {
                    "--confirm" | "--yes" | "-y" => confirm = true,
                    other => return Err(SlashError(format!("unexpected `{other}` ({AGENT_USAGE})"))),
                }
            }
            Ok(SlashCommand::AgentOff { name, confirm })
        }
        Some("status") if args.len() == 1 => Ok(SlashCommand::AgentStatus),
        Some("status") => Err(SlashError("/agent status takes no arguments".into())),
        Some(other) => Err(SlashError(format!("unknown /agent command `{other}` ({AGENT_USAGE})"))),
        None => Err(SlashError(AGENT_USAGE.into())),
    }
}

fn parse_schedule(args: &[Arg]) -> Result<SlashCommand, SlashError> {
    let sub = args.first().map(|a| a.text.to_lowercase());
    let rest = args.get(1..).unwrap_or(&[]);
    match sub.as_deref() {
        Some("add") => parse_add(rest),
        Some("list" | "ls") if rest.is_empty() => Ok(SlashCommand::ScheduleList),
        Some("list" | "ls") => Err(SlashError("/schedule list takes no arguments".into())),
        Some("remove" | "rm" | "delete") => Ok(SlashCommand::ScheduleRemove { id: schedule_id(rest, "remove")? }),
        Some("pause") => Ok(SlashCommand::SchedulePause { id: schedule_id(rest, "pause")? }),
        Some("resume") => Ok(SlashCommand::ScheduleResume { id: schedule_id(rest, "resume")? }),
        Some(other) => Err(SlashError(format!("unknown /schedule command `{other}` ({SCHEDULE_USAGE})"))),
        None => Err(SlashError(SCHEDULE_USAGE.into())),
    }
}

fn parse_add(args: &[Arg]) -> Result<SlashCommand, SlashError> {
    const ADD: &str = "usage: /schedule add \"<cron>\" \"<command>\" [#channel | @agent] \"<label>\"";
    let Some(cron) = args.first() else { return Err(SlashError(ADD.into())) };
    if !cron.quoted && args.len() > 4 {
        return Err(SlashError(format!(
            "put the cron expression in quotes, e.g. \"{}\" ({ADD})",
            args.iter().take(5).map(|a| a.text.as_str()).collect::<Vec<_>>().join(" ")
        )));
    }
    let expr = CronExpr::parse(&cron.text).map_err(|e| SlashError(format!("invalid schedule: {e}")))?;
    let Some(command) = args.get(1) else { return Err(SlashError(format!("missing the command ({ADD})"))) };
    if command.text.trim().is_empty() {
        return Err(SlashError("the command is empty".into()));
    }
    let mut i = 2;
    let mut target = SlashTarget::None;
    if let Some(a) = args.get(i).filter(|a| !a.quoted) {
        if let Some(ch) = a.text.strip_prefix('#') {
            if ch.is_empty() {
                return Err(SlashError("empty channel name after `#`".into()));
            }
            target = SlashTarget::Channel(ch.to_string());
            i += 1;
        } else if let Some(ag) = a.text.strip_prefix('@') {
            if ag.is_empty() {
                return Err(SlashError("empty agent name after `@`".into()));
            }
            target = SlashTarget::Agent(ag.to_string());
            i += 1;
        }
    }
    let Some(label) = args.get(i) else { return Err(SlashError(format!("missing the label ({ADD})"))) };
    if label.text.trim().is_empty() {
        return Err(SlashError("the label is empty".into()));
    }
    if args.len() > i + 1 {
        return Err(SlashError(format!("too many arguments after the label; put the label in quotes ({ADD})")));
    }
    Ok(SlashCommand::ScheduleAdd {
        cron: expr.as_str().to_string(),
        command: command.text.clone(),
        target,
        label: label.text.trim().to_string(),
    })
}

/// Parse a composer line. `None`: not a slash command (send it as a message).
pub fn parse(input: &str) -> Option<Result<SlashCommand, SlashError>> {
    let line = input.trim();
    let rest = line.strip_prefix('/')?;
    let (word, args) = match rest.find(char::is_whitespace) {
        Some(p) => (&rest[..p], &rest[p..]),
        None => (rest, ""),
    };
    let word = word.to_lowercase();
    if !matches!(word.as_str(), "agent" | "schedule") {
        return None;
    }
    let args = match split_args(args) {
        Ok(a) => a,
        Err(e) => return Some(Err(e)),
    };
    Some(if word == "agent" { parse_agent(&args) } else { parse_schedule(&args) })
}

impl SlashCommand {
    /// The request that carries out this command, typed in `category`.
    /// `channel` resolves a `#name` of that category to its id.
    pub fn into_request(self, category: CategoryId, channel: impl Fn(&str) -> Option<ChannelId>) -> Result<Request, SlashError> {
        let named = |name: String| AgentRef::Name { category, name };
        let sz = |request| Request::Subzero { request };
        Ok(match self {
            SlashCommand::AgentOn { name } => Request::AgentOn { agent: named(name), deliver: None },
            SlashCommand::AgentOff { name, confirm } => Request::AgentOff { agent: named(name), confirm_busy: confirm },
            SlashCommand::AgentStatus => Request::AgentStatus { category: Some(category) },
            SlashCommand::ScheduleAdd { cron, command, target, label } => {
                let target = match target {
                    SlashTarget::None => ScheduleTarget::None,
                    SlashTarget::Channel(name) => ScheduleTarget::Channel {
                        channel: channel(&name).ok_or_else(|| SlashError(format!("there is no channel #{name} in this project")))?,
                    },
                    SlashTarget::Agent(name) => ScheduleTarget::Agent { agent: named(name) },
                };
                sz(SzRequest::ScheduleAdd { schedule: NewSchedule { cron, command, target, label } })
            }
            SlashCommand::ScheduleList => sz(SzRequest::ScheduleList),
            SlashCommand::ScheduleRemove { id } => sz(SzRequest::ScheduleRemove { id }),
            SlashCommand::SchedulePause { id } => sz(SzRequest::SchedulePause { id }),
            SlashCommand::ScheduleResume { id } => sz(SzRequest::ScheduleResume { id }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(s: &str) -> SlashCommand { parse(s).expect("a command").unwrap_or_else(|e| panic!("{s}: {e}")) }
    fn err(s: &str) -> String { parse(s).expect("a command").unwrap_err().0 }

    #[test]
    fn not_commands_stay_messages() {
        assert_eq!(parse("hello"), None);
        assert_eq!(parse("/usr/bin is slow"), None);
        assert_eq!(parse("/agents"), None);
        assert_eq!(parse("/"), None);
        assert_eq!(parse("a /agent on @x"), None);
    }

    #[test]
    fn agent_forms() {
        assert_eq!(ok("/agent on @planner"), SlashCommand::AgentOn { name: "planner".into() });
        assert_eq!(ok("  /Agent ON planner "), SlashCommand::AgentOn { name: "planner".into() });
        assert_eq!(ok("/agent on \"@Fix flaky\""), SlashCommand::AgentOn { name: "Fix flaky".into() });
        assert_eq!(ok("/agent off @planner"), SlashCommand::AgentOff { name: "planner".into(), confirm: false });
        assert_eq!(ok("/agent off @planner --confirm"), SlashCommand::AgentOff { name: "planner".into(), confirm: true });
        assert_eq!(ok("/agent status"), SlashCommand::AgentStatus);
    }

    #[test]
    fn malformed_agent_commands() {
        assert!(err("/agent").starts_with("usage: /agent on"));
        assert_eq!(err("/agent on"), "which agent? /agent on @name");
        assert_eq!(err("/agent off @"), "which agent? /agent off @name");
        assert_eq!(err("/agent on @a @b"), "/agent on takes one agent");
        assert!(err("/agent off @a now").starts_with("unexpected `now`"));
        assert_eq!(err("/agent status @a"), "/agent status takes no arguments");
        assert!(err("/agent start @a").starts_with("unknown /agent command `start`"));
    }

    #[test]
    fn schedule_forms() {
        assert_eq!(
            ok(r#"/schedule add "*/5 * * * *" "cargo test" "tests""#),
            SlashCommand::ScheduleAdd { cron: "*/5 * * * *".into(), command: "cargo test".into(), target: SlashTarget::None, label: "tests".into() }
        );
        assert_eq!(
            ok(r#"/schedule add "0 9 * * mon-fri" 'echo "hi"' #general "morning hello""#),
            SlashCommand::ScheduleAdd {
                cron: "0 9 * * mon-fri".into(),
                command: "echo \"hi\"".into(),
                target: SlashTarget::Channel("general".into()),
                label: "morning hello".into()
            }
        );
        assert_eq!(
            ok(r#"/schedule add "0  0 * * *" "du -sh \"$HOME\"" @planner nightly"#),
            SlashCommand::ScheduleAdd {
                cron: "0 0 * * *".into(),
                command: "du -sh \"$HOME\"".into(),
                target: SlashTarget::Agent("planner".into()),
                label: "nightly".into()
            }
        );
        assert_eq!(ok("/schedule list"), SlashCommand::ScheduleList);
        assert_eq!(ok("/schedule remove 3"), SlashCommand::ScheduleRemove { id: ScheduleId(3) });
        assert_eq!(ok("/schedule pause #4"), SlashCommand::SchedulePause { id: ScheduleId(4) });
        assert_eq!(ok("/schedule resume 5"), SlashCommand::ScheduleResume { id: ScheduleId(5) });
    }

    #[test]
    fn malformed_schedule_commands() {
        assert!(err("/schedule").starts_with("usage: /schedule add"));
        assert!(err("/schedule add").starts_with("usage: /schedule add"));
        assert!(err(r#"/schedule add */5 * * * * "x" "y""#).starts_with("put the cron expression in quotes, e.g. \"*/5 * * * *\""));
        assert_eq!(err(r#"/schedule add "61 * * * *" "x" "y""#), "invalid schedule: minute: 61 is out of range 0–59");
        assert!(err(r#"/schedule add "* * *" "x" "y""#).contains("needs 5 fields"));
        assert!(err(r#"/schedule add "* * * * *""#).starts_with("missing the command"));
        assert!(err(r#"/schedule add "* * * * *" "x""#).starts_with("missing the label"));
        assert!(err(r#"/schedule add "* * * * *" "x" #general"#).starts_with("missing the label"));
        assert_eq!(err(r#"/schedule add "* * * * *" "" "y""#), "the command is empty");
        assert_eq!(err(r#"/schedule add "* * * * *" "x" # "y""#), "empty channel name after `#`");
        assert!(err(r#"/schedule add "* * * * *" "x" two words"#).starts_with("too many arguments after the label"));
        assert_eq!(err(r#"/schedule add "* * * * * "x" "y""#), "put a space after the closing \" quote");
        assert_eq!(err(r#"/schedule add "* * * * *" "x"#), "missing closing \" quote");
        assert_eq!(err("/schedule remove"), "which schedule? /schedule remove <id> (see /schedule list)");
        assert_eq!(err("/schedule pause x"), "`x` is not a schedule number (see /schedule list)");
        assert_eq!(err("/schedule resume 1 2"), "/schedule resume takes one id");
        assert_eq!(err("/schedule list all"), "/schedule list takes no arguments");
        assert!(err("/schedule run 1").starts_with("unknown /schedule command `run`"));
    }

    #[test]
    fn maps_onto_requests() {
        let cat = CategoryId::new();
        let ch = ChannelId::new();
        let find = |n: &str| (n == "general").then_some(ch);
        let r = ok("/agent off @planner --confirm").into_request(cat, find).unwrap();
        assert_eq!(r, Request::AgentOff { agent: AgentRef::Name { category: cat, name: "planner".into() }, confirm_busy: true });
        let r = ok(r#"/schedule add "* * * * *" "x" #general "y""#).into_request(cat, find).unwrap();
        let Request::Subzero { request: SzRequest::ScheduleAdd { schedule } } = r else { panic!("{r:?}") };
        assert_eq!(schedule.target, ScheduleTarget::Channel { channel: ch });
        assert!(schedule.validate().is_ok());
        let e = ok(r#"/schedule add "* * * * *" "x" #nope "y""#).into_request(cat, find).unwrap_err();
        assert_eq!(e.0, "there is no channel #nope in this project");
        assert_eq!(ok("/agent status").into_request(cat, find).unwrap(), Request::AgentStatus { category: Some(cat) });
        assert_eq!(
            ok("/schedule pause 2").into_request(cat, find).unwrap(),
            Request::Subzero { request: SzRequest::SchedulePause { id: ScheduleId(2) } }
        );
    }
}
